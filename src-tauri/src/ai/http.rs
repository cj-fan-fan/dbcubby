//! A small HTTP/1.1 client for the AI sources (1.9.0): one POST with a JSON body, the reply
//! read as it arrives (Server-Sent Events for streaming). Built on what the app already has —
//! tokio sockets and rustls (ring, Mozilla roots, `tls.rs`) — instead of adding reqwest /
//! hyper and their dependency tree to the bundle. Plain `http://` is for local models only
//! (Ollama, LM Studio); the Claude API is always `https://`.
//!
//! What it does not do: redirects, proxies, compression (it sends no Accept-Encoding),
//! keep-alive (every request has its own connection, `Connection: close`), HTTP/2.
//!
//! The update check (1.18.0, `update/fetch.rs`) opens its own connections (a GET, `https://`
//! only, redirects, the system's proxy) and reads the answer with [`exchange`].

use std::sync::Arc;
use std::time::Duration;

use rustls::pki_types::ServerName;
use rustls::ClientConfig;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWriteExt, BufReader};

use crate::error::{DbError, DbResult};

/// A parsed `http(s)://host[:port]/path` URL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Url {
    pub tls: bool,
    pub host: String,
    pub port: u16,
    /// Path and query, starting with `/`.
    pub path: String,
}

impl Url {
    pub fn parse(s: &str) -> DbResult<Url> {
        let s = s.trim();
        let (tls, rest) = if let Some(r) = s.strip_prefix("https://") {
            (true, r)
        } else if let Some(r) = s.strip_prefix("http://") {
            (false, r)
        } else {
            return Err(DbError::config(tr!(AI_ADDRESS_MUST_START_HTTP_HTTPS, s)));
        };
        let (authority, path) = match rest.find('/') {
            Some(i) => (&rest[..i], &rest[i..]),
            None => (rest, "/"),
        };
        if authority.is_empty() || authority.contains('@') {
            return Err(DbError::config(tr!(AI_ADDRESS_HAS_NO_HOST_NAME, s)));
        }
        let (host, port) = if let Some(h) = authority.strip_prefix('[') {
            // [::1]:11434
            let end = h
                .find(']')
                .ok_or_else(|| DbError::config(tr!(AI_INVALID_ADDRESS_S, s)))?;
            let port = h[end + 1..].strip_prefix(':');
            (h[..end].to_owned(), port)
        } else {
            match authority.rsplit_once(':') {
                Some((h, p)) => (h.to_owned(), Some(p)),
                None => (authority.to_owned(), None),
            }
        };
        let port = match port {
            Some(p) => p
                .parse::<u16>()
                .map_err(|_| DbError::config(tr!(AI_INVALID_PORT_S, s)))?,
            None if tls => 443,
            None => 80,
        };
        Ok(Url {
            tls,
            host,
            port,
            path: path.to_owned(),
        })
    }

    /// `base` + `/v1/chat/completions` without doubling the slash.
    pub fn join(base: &str, tail: &str) -> DbResult<Url> {
        let b = base.trim().trim_end_matches('/');
        Url::parse(&format!("{b}/{}", tail.trim_start_matches('/')))
    }

    pub fn host_header(&self) -> String {
        let h = if self.host.contains(':') {
            format!("[{}]", self.host)
        } else {
            self.host.clone()
        };
        if (self.tls && self.port == 443) || (!self.tls && self.port == 80) {
            h
        } else {
            format!("{h}:{}", self.port)
        }
    }

    /// Loopback or a private address: where a "local model" may live.
    /// This computer only: `localhost`, `*.localhost`, loopback addresses.
    pub fn is_loopback(&self) -> bool {
        let h = self.host.to_ascii_lowercase();
        let h = h.trim_start_matches('[').trim_end_matches(']');
        h == "localhost"
            || h.ends_with(".localhost")
            || h.parse::<std::net::IpAddr>()
                .is_ok_and(|ip| ip.is_loopback())
    }

    pub fn is_local(&self) -> bool {
        let h = self.host.to_ascii_lowercase();
        if h == "localhost" || h.ends_with(".local") || h.ends_with(".localhost") {
            return true;
        }
        match h.parse::<std::net::IpAddr>() {
            Ok(std::net::IpAddr::V4(ip)) => {
                ip.is_loopback() || ip.is_private() || ip.is_link_local()
            }
            Ok(std::net::IpAddr::V6(ip)) => {
                ip.is_loopback()
                    || (ip.segments()[0] & 0xfe00) == 0xfc00
                    || (ip.segments()[0] & 0xffc0) == 0xfe80
            }
            Err(_) => false,
        }
    }
}

pub trait Stream: AsyncRead + tokio::io::AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + tokio::io::AsyncWrite + Unpin + Send> Stream for T {}

/// Mozilla's root certificates, the ones in the app.
pub fn mozilla_roots() -> rustls::RootCertStore {
    let mut roots = rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    roots
}

pub fn tls_config(roots: rustls::RootCertStore) -> DbResult<Arc<ClientConfig>> {
    let config = ClientConfig::builder_with_provider(crate::tls::crypto())
        .with_safe_default_protocol_versions()
        .map_err(|e| DbError::internal(tr!(AI_TLS_SETUP_FAILED_E, e)))?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(Arc::new(config))
}

/// How the body ends.
enum Framing {
    Length(u64),
    Chunked,
    /// Until the server closes the connection.
    Close,
}

/// The most a line between two chunks may be, and how many may follow the last.
const LINE: u64 = 1024;
const TRAILERS: usize = 100;

pub struct Response {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    reader: BufReader<Box<dyn Stream>>,
    framing: Framing,
    /// Bytes left in the current chunk (chunked) / the body (length).
    left: u64,
    done: bool,
}

impl Response {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    /// The next piece of the body; `None` at the end.
    pub async fn chunk(&mut self) -> DbResult<Option<Vec<u8>>> {
        if self.done {
            return Ok(None);
        }
        let mut buf = vec![0u8; 16 * 1024];
        match self.framing {
            Framing::Length(_) => {
                if self.left == 0 {
                    self.done = true;
                    return Ok(None);
                }
                let want = buf.len().min(self.left as usize);
                let n = self.reader.read(&mut buf[..want]).await.map_err(io)?;
                if n == 0 {
                    return Err(DbError::connection(trs!(AI_SERVER_CLOSED_CONNECTION_EARLY)));
                }
                self.left -= n as u64;
                buf.truncate(n);
                Ok(Some(buf))
            }
            Framing::Close => {
                let n = self.reader.read(&mut buf).await.map_err(io)?;
                if n == 0 {
                    self.done = true;
                    return Ok(None);
                }
                buf.truncate(n);
                Ok(Some(buf))
            }
            Framing::Chunked => {
                if self.left == 0 {
                    let line = self.short_line().await?;
                    let size = line.trim().split(';').next().unwrap_or("");
                    let size = u64::from_str_radix(size.trim(), 16).map_err(|_| {
                        DbError::connection(trs!(AI_SERVER_RETURNED_MALFORMED_CHUNKED_RESPONSE))
                    })?;
                    if size == 0 {
                        // Trailers, up to the empty line.
                        let mut lines = 0;
                        while !self.short_line().await?.trim().is_empty() {
                            lines += 1;
                            if lines > TRAILERS {
                                return Err(DbError::connection(trs!(AI_SERVER_RETURNED_MALFORMED_CHUNKED_RESPONSE)));
                            }
                        }
                        self.done = true;
                        return Ok(None);
                    }
                    self.left = size;
                }
                let want = buf.len().min(self.left as usize);
                let n = self.reader.read(&mut buf[..want]).await.map_err(io)?;
                if n == 0 {
                    return Err(DbError::connection(trs!(AI_SERVER_CLOSED_CONNECTION_EARLY)));
                }
                self.left -= n as u64;
                if self.left == 0 {
                    self.short_line().await?;
                }
                buf.truncate(n);
                Ok(Some(buf))
            }
        }
    }

    /// A line between the chunks: a size, a trailer or nothing. One without an end would fill the
    /// memory (`read_line` has no limit); an empty one at the end of the connection.
    async fn short_line(&mut self) -> DbResult<String> {
        let mut line = Vec::new();
        (&mut self.reader).take(LINE).read_until(b'\n', &mut line).await.map_err(io)?;
        if line.len() as u64 == LINE {
            return Err(DbError::connection(trs!(AI_SERVER_RETURNED_MALFORMED_CHUNKED_RESPONSE)));
        }
        Ok(String::from_utf8_lossy(&line).into_owned())
    }

    /// The whole body (at most `limit` bytes).
    pub async fn body(&mut self, limit: usize) -> DbResult<Vec<u8>> {
        let mut all = Vec::new();
        while let Some(c) = self.chunk().await? {
            all.extend_from_slice(&c);
            if all.len() > limit {
                return Err(DbError::connection(trs!(AI_SERVERS_RESPONSE_TOO_LARGE)));
            }
        }
        Ok(all)
    }
}

fn io(e: std::io::Error) -> DbError {
    DbError::connection(tr!(AI_NETWORK_ERROR_E, e)).with_code("AI_NETWORK")
}

/// Sends `POST url` with a JSON body and returns once the status line and headers are in.
/// `connect_timeout` covers the TCP and TLS handshakes and the time to the first header byte.
pub async fn post_json(
    url: &Url,
    headers: &[(&str, String)],
    body: &[u8],
    connect_timeout: Duration,
) -> DbResult<Response> {
    let start = async {
        let tcp = crate::net::connect(&url.host, url.port)
            .await
            .map_err(|e| {
                DbError::connection(tr!(
                    AI_CANT_CONNECT_HOST_PORT_E,
                    host = url.host,
                    port = url.port,
                    e
                ))
                .with_code("AI_UNREACHABLE")
            })?;
        let _ = tcp.set_nodelay(true);
        let stream: Box<dyn Stream> = if url.tls {
            let name = ServerName::try_from(url.host.clone())
                .map_err(|_| DbError::config(tr!(AI_HOST_ISNT_VALID_HOST_NAME, host = url.host)))?;
            let tls = tokio_rustls::TlsConnector::from(tls_config(mozilla_roots())?)
                .connect(name, tcp)
                .await
                .map_err(|e| DbError::connection(tr!(AI_TLS_HANDSHAKE_FAILED_E, e)).with_code("AI_UNREACHABLE"))?;
            Box::new(tls)
        } else {
            Box::new(tcp)
        };
        let mut head = format!(
            "POST {} HTTP/1.1\r\nHost: {}\r\nUser-Agent: db-client/{}\r\nAccept: application/json, text/event-stream\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n",
            url.path,
            url.host_header(),
            crate::VERSION,
            body.len()
        );
        for (k, v) in headers {
            if v.contains(['\r', '\n']) || k.contains(['\r', '\n', ':']) {
                return Err(DbError::config(trs!(AI_REQUEST_HEADERS_CANT_CONTAIN_LINE)));
            }
            head.push_str(k);
            head.push_str(": ");
            head.push_str(v);
            head.push_str("\r\n");
        }
        head.push_str("\r\n");
        exchange(stream, &head, body).await
    };
    tokio::time::timeout(connect_timeout, start).await.map_err(|_| {
        DbError::connection(tr!(
            AI_NO_RESPONSE_WITHIN_CONNECT_TIMEOUT,
            connect_timeout = connect_timeout.as_secs(),
            host = url.host
        ))
        .with_code("AI_NO_RESPONSE")
    })?
}

/// The most the status line and headers of an answer may be.
const HEAD_LIMIT: u64 = 64 * 1024;

/// Sends a request's `head` (up to the empty line) and `body` on `stream`, and returns once the
/// answer's status line and headers are in.
pub async fn exchange(mut stream: Box<dyn Stream>, head: &str, body: &[u8]) -> DbResult<Response> {
    stream.write_all(head.as_bytes()).await.map_err(io)?;
    stream.write_all(body).await.map_err(io)?;
    stream.flush().await.map_err(io)?;
    let mut reader = BufReader::new(stream);
    let mut status_line = String::new();
    let mut top = (&mut reader).take(HEAD_LIMIT);
    if top.read_line(&mut status_line).await.map_err(io)? == 0 {
        return Err(DbError::connection(trs!(
            AI_SERVER_CLOSED_CONNECTION_WITHOUT_RESPONDING
        ))
        .with_code("AI_NETWORK"));
    }
    let status = parse_status(&status_line)?;
    let mut headers = Vec::new();
    loop {
        let mut l = String::new();
        let n = top.read_line(&mut l).await.map_err(io)?;
        if n == 0 && top.limit() > 0 || l == "\r\n" || l == "\n" {
            break;
        }
        if let Some((k, v)) = l.split_once(':') {
            headers.push((k.trim().to_owned(), v.trim().to_owned()));
        }
        if headers.len() > 200 || top.limit() == 0 {
            return Err(DbError::connection(trs!(
                AI_SERVER_RETURNED_TOO_MANY_RESPONSE
            )));
        }
    }
    let get = |n: &str| {
        headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(n))
            .map(|(_, v)| v.clone())
    };
    let framing =
        if get("transfer-encoding").is_some_and(|v| v.to_ascii_lowercase().contains("chunked")) {
            Framing::Chunked
        } else if let Some(n) = get("content-length").and_then(|v| v.parse::<u64>().ok()) {
            Framing::Length(n)
        } else {
            Framing::Close
        };
    let left = match framing {
        Framing::Length(n) => n,
        _ => 0,
    };
    Ok(Response {
        status,
        headers,
        reader,
        framing,
        left,
        done: false,
    })
}

fn parse_status(line: &str) -> DbResult<u16> {
    let mut parts = line.split_whitespace();
    let proto = parts.next().unwrap_or("");
    if !proto.starts_with("HTTP/1.") {
        return Err(DbError::connection(tr!(
            AI_NOT_HTTP_RESPONSE_LINE,
            line = line.trim().chars().take(80).collect::<String>()
        )));
    }
    parts
        .next()
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| DbError::connection(trs!(AI_MALFORMED_RESPONSE_STATUS_LINE)))
}

/// Splits a Server-Sent Events byte stream into `(event, data)` pairs.
#[derive(Default)]
pub struct SseParser {
    buf: Vec<u8>,
    event: String,
    data: String,
}

impl SseParser {
    pub fn push(&mut self, bytes: &[u8]) -> Vec<(String, String)> {
        self.buf.extend_from_slice(bytes);
        let mut out = Vec::new();
        while let Some(i) = self.buf.iter().position(|&b| b == b'\n') {
            let mut line: Vec<u8> = self.buf.drain(..=i).collect();
            line.pop();
            if line.last() == Some(&b'\r') {
                line.pop();
            }
            let line = String::from_utf8_lossy(&line).into_owned();
            if line.is_empty() {
                if !self.data.is_empty() || !self.event.is_empty() {
                    out.push((
                        std::mem::take(&mut self.event),
                        std::mem::take(&mut self.data),
                    ));
                }
            } else if let Some(v) = line.strip_prefix("data:") {
                if !self.data.is_empty() {
                    self.data.push('\n');
                }
                self.data.push_str(v.strip_prefix(' ').unwrap_or(v));
            } else if let Some(v) = line.strip_prefix("event:") {
                self.event = v.trim().to_owned();
            }
            // `id:`, `retry:` and comments (`:`) are ignored.
        }
        out
    }

    /// What is left when the stream ends without a final blank line.
    pub fn finish(&mut self) -> Option<(String, String)> {
        let rest = std::mem::take(&mut self.buf);
        if !rest.is_empty() {
            let mut tail = self.push(&rest);
            tail.extend(self.push(b"\n\n"));
            return tail.pop();
        }
        if self.data.is_empty() {
            None
        } else {
            Some((
                std::mem::take(&mut self.event),
                std::mem::take(&mut self.data),
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urls() {
        let u = Url::parse("https://api.anthropic.com/v1/messages").unwrap();
        assert_eq!(
            (u.tls, u.host.as_str(), u.port, u.path.as_str()),
            (true, "api.anthropic.com", 443, "/v1/messages")
        );
        let u = Url::parse("http://localhost:11434").unwrap();
        assert_eq!((u.tls, u.port, u.path.as_str()), (false, 11434, "/"));
        assert!(u.is_local());
        let u = Url::join("http://127.0.0.1:1234/v1/", "/chat/completions").unwrap();
        assert_eq!(u.path, "/v1/chat/completions");
        let u = Url::parse("http://[::1]:8080/x").unwrap();
        assert_eq!((u.host.as_str(), u.port), ("::1", 8080));
        assert!(u.is_local());
        assert_eq!(u.host_header(), "[::1]:8080");
        assert!(!Url::parse("https://api.anthropic.com").unwrap().is_local());
        assert!(Url::parse("http://192.168.1.5:11434").unwrap().is_local());
        assert!(Url::parse("ftp://x").is_err());
        assert!(Url::parse("http://user:pw@host/").is_err());
        assert!(Url::parse("http://host:99999/").is_err());
    }

    #[test]
    fn sse() {
        let mut p = SseParser::default();
        let mut got = p.push(
            b"event: message_start\ndata: {\"a\":1}\n\nevent: ping\r\ndata: {}\r\n\r\ndata: x",
        );
        assert_eq!(got.len(), 2);
        assert_eq!(got.remove(0), ("message_start".into(), "{\"a\":1}".into()));
        got = p.push(b"y\n\n: comment\ndata: [DONE]\n");
        assert_eq!(got, vec![(String::new(), "xy".into())]);
        assert_eq!(p.finish(), Some((String::new(), "[DONE]".into())));
    }

    #[tokio::test]
    async fn chunked_and_length() {
        use tokio::net::TcpListener;
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        crate::i18n::spawn(async move {
            for body in [
                "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n6\r\n world\r\n0\r\n\r\n".to_string(),
                "HTTP/1.1 400 Bad\r\nContent-Length: 3\r\n\r\nabc".to_string(),
            ] {
                let (mut s, _) = l.accept().await.unwrap();
                let mut buf = vec![0u8; 4096];
                let _ = s.read(&mut buf).await;
                s.write_all(body.as_bytes()).await.unwrap();
            }
        });
        let url = Url::parse(&format!("http://127.0.0.1:{port}/x")).unwrap();
        let mut r = post_json(&url, &[], b"{}", Duration::from_secs(5))
            .await
            .unwrap();
        assert_eq!(r.status, 200);
        assert_eq!(r.body(1000).await.unwrap(), b"hello world");
        let mut r = post_json(&url, &[("x-a", "1".into())], b"{}", Duration::from_secs(5))
            .await
            .unwrap();
        assert_eq!(r.status, 400);
        assert_eq!(r.body(1000).await.unwrap(), b"abc");
        assert!(
            post_json(&url, &[("x", "a\r\nb".into())], b"", Duration::from_secs(5))
                .await
                .is_err()
        );
    }
}
