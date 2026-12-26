//! A server on this computer that behaves like GitHub's, for the tests: `https://`, two
//! redirects before a file, and every way of going wrong. Its certificate is made by `openssl`
//! when the test starts.
#![allow(clippy::unwrap_used)]

use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rustls::pki_types::{pem::PemObject, CertificateDer, PrivateKeyDer};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::config::Source;

/// A certificate for `localhost` and the one that vouches for it.
pub struct Certificates {
    pub dir: PathBuf,
}

impl Certificates {
    pub fn make() -> Self {
        let dir = std::env::temp_dir().join(format!("v118-cert-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("ca.cnf"), "[req]\ndistinguished_name=dn\nx509_extensions=ca\nprompt=no\n[dn]\nCN=DBCubby update test\n[ca]\nbasicConstraints=critical,CA:TRUE\nkeyUsage=critical,keyCertSign\n").unwrap();
        std::fs::write(dir.join("leaf.cnf"), "subjectAltName=DNS:localhost\nbasicConstraints=critical,CA:FALSE\n").unwrap();
        let run = |args: &str| {
            let o = Command::new("openssl").args(args.split(' ')).current_dir(&dir).output().unwrap();
            assert!(o.status.success(), "openssl {args}: {}", String::from_utf8_lossy(&o.stderr));
        };
        run("req -x509 -newkey rsa:2048 -nodes -keyout ca.key -out ca.pem -days 30 -config ca.cnf");
        run("req -new -newkey rsa:2048 -nodes -keyout leaf.key -out leaf.csr -subj /CN=localhost -config ca.cnf");
        run("x509 -req -in leaf.csr -CA ca.pem -CAkey ca.key -CAcreateserial -out leaf.pem -days 30 -extfile leaf.cnf");
        run("pkcs8 -topk8 -nocrypt -in leaf.key -out leaf.p8");
        Certificates { dir }
    }
}

impl Drop for Certificates {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

#[derive(Clone)]
pub enum Reply {
    File(Vec<u8>),
    To(String),
    Status(u16),
    /// Says it is this long and closes the connection after the bytes given.
    Short(Vec<u8>, u64),
    /// Bytes without end.
    Endless,
    /// Accepts and says nothing.
    Silent,
    /// The first bytes, then nothing more, the connection open.
    Stalls(Vec<u8>, u64),
    /// One byte after the other, this long apart, without end: never silent, never done.
    Drips(Duration),
    /// The whole answer, headers and all; the connection stays open.
    Raw(Vec<u8>),
}

/// What was asked, as it arrived.
pub type Asked = Arc<Mutex<Vec<String>>>;

pub struct Server {
    pub port: u16,
    pub asked: Asked,
    routes: Arc<Mutex<HashMap<String, Reply>>>,
    certificates: Arc<Certificates>,
}

impl Server {
    pub async fn start(certificates: Arc<Certificates>) -> Self {
        crate::install_crypto_provider();
        let d = &certificates.dir;
        let chain: Vec<_> = CertificateDer::pem_file_iter(d.join("leaf.pem")).unwrap().map(|c| c.unwrap()).collect();
        let key = PrivateKeyDer::from_pem_file(d.join("leaf.p8")).unwrap();
        let config = rustls::ServerConfig::builder().with_no_client_auth().with_single_cert(chain, key).unwrap();
        let tls = tokio_rustls::TlsAcceptor::from(Arc::new(config));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (asked, routes) = (Asked::default(), Arc::new(Mutex::new(HashMap::<String, Reply>::new())));
        let (a, r) = (asked.clone(), routes.clone());
        crate::i18n::spawn(async move {
            while let Ok((tcp, _)) = listener.accept().await {
                let (tls, a, r) = (tls.clone(), a.clone(), r.clone());
                crate::i18n::spawn(async move {
                    let Ok(s) = tls.accept(tcp).await else { return };
                    let _ = serve(s, a, r).await;
                });
            }
        });
        Server { port, asked, routes, certificates }
    }

    pub fn put(&self, path: &str, reply: Reply) {
        self.routes.lock().unwrap().insert(path.to_owned(), reply);
    }

    /// `/owner/repo/<path>` answers as GitHub does: a redirect to the release, another to the
    /// place of the files, which is a name of its own.
    pub fn publish(&self, path: &str, reply: Reply) {
        let file = path.rsplit('/').next().unwrap();
        let store = format!("/store/{}?sig=abc%2Bdef&x=1", uuid::Uuid::new_v4().simple());
        if path.starts_with("releases/latest/") {
            self.put(&format!("/o/r/{path}"), Reply::To(format!("https://localhost:{}/o/r/releases/download/v-latest/{file}", self.port)));
            self.put(&format!("/o/r/releases/download/v-latest/{file}"), Reply::To(format!("https://localhost:{}{store}", self.port)));
        } else {
            self.put(&format!("/o/r/{path}"), Reply::To(format!("https://localhost:{}{store}", self.port)));
        }
        self.put(&store, reply);
    }

    pub fn source(&self, key: &str) -> Source {
        let mut roots = rustls::RootCertStore::empty();
        roots.add(CertificateDer::from_pem_file(self.certificates.dir.join("ca.pem")).unwrap()).unwrap();
        Source { base: format!("https://localhost:{}/o/r", self.port), key: key.to_owned(), roots, waits: super::config::Waits::NORMAL }
    }
}

async fn serve(mut s: impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin, asked: Asked, routes: Arc<Mutex<HashMap<String, Reply>>>) -> std::io::Result<()> {
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        let mut b = [0u8; 1];
        if s.read(&mut b).await? == 0 {
            return Ok(());
        }
        head.push(b[0]);
    }
    let head = String::from_utf8_lossy(&head).into_owned();
    let path = head.split(' ').nth(1).unwrap_or("").to_owned();
    asked.lock().unwrap().push(head);
    let reply = routes.lock().unwrap().get(&path).cloned().unwrap_or(Reply::Status(404));
    let plain = |status: &str, extra: &str, len: u64| format!("HTTP/1.1 {status}\r\n{extra}Content-Length: {len}\r\nConnection: close\r\n\r\n");
    match reply {
        Reply::File(b) => {
            s.write_all(plain("200 OK", "", b.len() as u64).as_bytes()).await?;
            s.write_all(&b).await?;
        }
        Reply::To(to) => s.write_all(plain("302 Found", &format!("Location: {to}\r\n"), 0).as_bytes()).await?,
        Reply::Status(n) => s.write_all(plain(&format!("{n} No"), "", 0).as_bytes()).await?,
        Reply::Short(b, says) => {
            s.write_all(plain("200 OK", "", says).as_bytes()).await?;
            s.write_all(&b).await?;
        }
        Reply::Endless => {
            s.write_all(b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n").await?;
            while s.write_all(&[b'x'; 16 * 1024]).await.is_ok() {}
        }
        Reply::Silent => tokio::time::sleep(Duration::from_secs(600)).await,
        Reply::Stalls(b, says) => {
            s.write_all(plain("200 OK", "", says).as_bytes()).await?;
            s.write_all(&b).await?;
            s.flush().await?;
            tokio::time::sleep(Duration::from_secs(600)).await;
        }
        Reply::Drips(every) => {
            s.write_all(b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n").await?;
            loop {
                s.write_all(b"x").await?;
                s.flush().await?;
                tokio::time::sleep(every).await;
            }
        }
        Reply::Raw(b) => {
            s.write_all(&b).await?;
            s.flush().await?;
            tokio::time::sleep(Duration::from_secs(600)).await;
        }
    }
    s.flush().await?;
    s.shutdown().await
}

/// A proxy that passes `CONNECT` on; `login`: what it wants in `Proxy-Authorization`. Returns its
/// port and what it was asked.
pub async fn proxy(login: Option<&'static str>, answer: Option<&'static str>) -> (u16, Asked) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let asked = Asked::default();
    let a = asked.clone();
    crate::i18n::spawn(async move {
        while let Ok((mut s, _)) = listener.accept().await {
            let a = a.clone();
            crate::i18n::spawn(async move {
                let mut head = Vec::new();
                while !head.ends_with(b"\r\n\r\n") {
                    let mut b = [0u8; 1];
                    if s.read(&mut b).await.unwrap_or(0) == 0 {
                        return;
                    }
                    head.push(b[0]);
                }
                let head = String::from_utf8_lossy(&head).into_owned();
                let ok = login.is_none_or(|l| head.contains(&format!("Proxy-Authorization: {l}\r\n")));
                a.lock().unwrap().push(head.clone());
                if let Some(answer) = answer {
                    let _ = s.write_all(answer.as_bytes()).await;
                    return;
                }
                if !ok {
                    let _ = s.write_all(b"HTTP/1.1 407 Proxy Authentication Required\r\nProxy-Authenticate: Basic\r\n\r\n").await;
                    return;
                }
                let to = head.split(' ').nth(1).unwrap_or("").to_owned();
                // The name in the request is the server's; it is on this computer.
                let to = to.replace("files.test", "127.0.0.1");
                let Ok(mut up) = tokio::net::TcpStream::connect(to).await else { return };
                let _ = s.write_all(b"HTTP/1.1 200 Connection established\r\n\r\n").await;
                let _ = tokio::io::copy_bidirectional(&mut s, &mut up).await;
            });
        }
    });
    (port, asked)
}
