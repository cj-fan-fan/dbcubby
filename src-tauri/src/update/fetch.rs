//! Getting a file of a release (1.18.0): `GET https://…`, following GitHub's redirects to where
//! it keeps the files, each step `https://` or nothing.
//!
//! What a request says: the path, the host, `Accept: */*`. No User-Agent, no version, language,
//! system or cookie. The body comes into memory and is worth nothing until `verify.rs` has
//! passed it.

use rustls::pki_types::ServerName;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use super::config::Source;
use super::proxy::{self, Proxy, Way};
use crate::ai::http::{self, Stream, Url};

/// GitHub needs two for `latest.json`.
const REDIRECTS: usize = 5;

/// Why a file didn't come. The hosts and ports named are ours, GitHub's or the proxy's.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Fail {
    /// The name can't be looked up: no network, mostly.
    NoName { host: String },
    /// Nothing answers there.
    Unreachable { host: String, why: String },
    Timeout { host: String },
    /// The system's proxy can't be reached, or doesn't let the connection through.
    Proxy { at: String, why: String },
    /// The proxy wants a name and a password.
    ProxyLogin { at: String },
    /// The server's certificate isn't one to trust (a company's own, a wrong clock).
    Certificate { host: String },
    /// The server answered something else than the file.
    Status { host: String, status: u16 },
    /// Sent on to an address that isn't `https://`, or on and on.
    Redirect,
    /// The connection ended early.
    Cut,
    /// More than it may be.
    TooLarge,
    /// Not HTTP.
    Garbled,
}

/// Whether no server of GitHub's was reached (then the day's check isn't used up).
impl Fail {
    pub fn is_network(&self) -> bool {
        matches!(self, Fail::NoName { .. } | Fail::Unreachable { .. } | Fail::Timeout { .. } | Fail::Proxy { .. } | Fail::ProxyLogin { .. } | Fail::Certificate { .. } | Fail::Cut)
    }
}

/// `source.base` + `/` + `path`, at most `limit` bytes. `progress` hears how many have come.
pub async fn get(source: &Source, settings: &proxy::Settings, path: &str, limit: usize, progress: &(dyn Fn(u64) + Send + Sync)) -> Result<Vec<u8>, Fail> {
    let mut at = https(&format!("{}/{path}", source.base)).ok_or(Fail::Redirect)?;
    for _ in 0..=REDIRECTS {
        let mut answer = tokio::time::timeout(source.waits.connect, ask(source, settings, &at)).await.map_err(|_| Fail::Timeout { host: at.host.clone() })??;
        match answer.status {
            200 => {
                let mut all = Vec::new();
                loop {
                    let piece = tokio::time::timeout(source.waits.stall, answer.chunk()).await.map_err(|_| Fail::Timeout { host: at.host.clone() })?;
                    let Some(piece) = piece.map_err(|_| Fail::Cut)? else { return Ok(all) };
                    if all.len() + piece.len() > limit {
                        return Err(Fail::TooLarge);
                    }
                    all.extend_from_slice(&piece);
                    progress(all.len() as u64);
                }
            }
            301 | 302 | 303 | 307 | 308 => {
                let to = answer.header("location").ok_or(Fail::Redirect)?;
                at = next(&at, to).ok_or(Fail::Redirect)?;
            }
            status => return Err(Fail::Status { host: at.host, status }),
        }
    }
    Err(Fail::Redirect)
}

/// [`get`] for a file of a few kilobytes, which has to be there within `source.waits.small`.
pub async fn small(source: &Source, settings: &proxy::Settings, path: &str, limit: usize) -> Result<Vec<u8>, Fail> {
    let host = https(&source.base).map(|u| u.host).unwrap_or_default();
    tokio::time::timeout(source.waits.small, get(source, settings, path, limit, &|_| {})).await.map_err(|_| Fail::Timeout { host })?
}

/// An `https://` address, or nothing.
fn https(s: &str) -> Option<Url> {
    let plain = s.bytes().all(|b| b.is_ascii_graphic());
    let s = s.split('#').next().unwrap_or(s);
    (plain && s.starts_with("https://")).then(|| Url::parse(s).ok()).flatten()
}

/// Where a redirect leads: a whole address, or a path on the same host.
fn next(at: &Url, to: &str) -> Option<Url> {
    if to.starts_with('/') && !to.starts_with("//") {
        https(&format!("https://{}{to}", at.host_header()))
    } else {
        https(to)
    }
}

async fn ask(source: &Source, settings: &proxy::Settings, url: &Url) -> Result<http::Response, Fail> {
    let host = || url.host.clone();
    let tcp = match proxy::way(settings, &url.host) {
        Way::Direct | Way::Unsupported => connect(&url.host, url.port).await?,
        Way::Through(p) => through(&p, url).await?,
    };
    let _ = tcp.set_nodelay(true);
    let name = ServerName::try_from(url.host.clone()).map_err(|_| Fail::Redirect)?;
    let config = http::tls_config(source.roots.clone()).map_err(|e| Fail::Unreachable { host: host(), why: e.message })?;
    let tls = tokio_rustls::TlsConnector::from(config).connect(name, tcp).await.map_err(|e| {
        let certificate = e.get_ref().and_then(|e| e.downcast_ref::<rustls::Error>()).is_some_and(|e| matches!(e, rustls::Error::InvalidCertificate(_)));
        if certificate {
            Fail::Certificate { host: host() }
        } else {
            Fail::Unreachable { host: host(), why: e.to_string() }
        }
    })?;
    let stream: Box<dyn Stream> = Box::new(tls);
    let head = format!("GET {} HTTP/1.1\r\nHost: {}\r\nAccept: */*\r\nConnection: close\r\n\r\n", url.path, url.host_header());
    http::exchange(stream, &head, b"").await.map_err(|e| if e.code.as_deref() == Some("AI_NETWORK") { Fail::Cut } else { Fail::Garbled })
}

async fn connect(host: &str, port: u16) -> Result<TcpStream, Fail> {
    match crate::net::connect(host, port).await {
        Ok(s) => Ok(s),
        Err(e) => Err(match tokio::net::lookup_host((host, port)).await {
            Err(_) => Fail::NoName { host: host.to_owned() },
            Ok(_) => Fail::Unreachable { host: host.to_owned(), why: e.to_string() },
        }),
    }
}

/// A connection to `url`'s host made by the proxy (`CONNECT`).
async fn through(p: &Proxy, url: &Url) -> Result<TcpStream, Fail> {
    let refused = |why: String| Fail::Proxy { at: p.at(), why };
    let mut tcp = crate::net::connect(&p.host, p.port).await.map_err(|e| refused(e.to_string()))?;
    let to = if url.host.contains(':') { format!("[{}]:{}", url.host, url.port) } else { format!("{}:{}", url.host, url.port) };
    let mut head = zeroize::Zeroizing::new(format!("CONNECT {to} HTTP/1.1\r\nHost: {to}\r\n"));
    if let Some(l) = &p.login {
        head.push_str("Proxy-Authorization: ");
        head.push_str(&l.basic());
        head.push_str("\r\n");
    }
    head.push_str("\r\n");
    tcp.write_all(head.as_bytes()).await.map_err(|e| refused(e.to_string()))?;
    // Byte by byte up to the empty line: what follows belongs to TLS.
    let mut answer = Vec::new();
    while !answer.ends_with(b"\r\n\r\n") {
        let mut b = [0u8; 1];
        let n = tcp.read(&mut b).await.map_err(|e| refused(e.to_string()))?;
        if n == 0 || answer.len() > 16 * 1024 {
            return Err(refused("no answer".into()));
        }
        answer.push(b[0]);
    }
    let line = String::from_utf8_lossy(&answer);
    let mut words = line.split_whitespace();
    let status = words.next().filter(|w| w.starts_with("HTTP/1.")).and_then(|_| words.next()).and_then(|s| s.parse::<u16>().ok());
    match status {
        Some(200..=299) => Ok(tcp),
        Some(407) => Err(Fail::ProxyLogin { at: p.at() }),
        Some(s) => Err(refused(format!("HTTP {s}"))),
        None => Err(refused("not an HTTP proxy".into())),
    }
}
