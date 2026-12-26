//! The system's HTTP proxy, for the update check (1.18.0). Many people reach GitHub only through
//! one. What travels through it is TLS to GitHub: a proxy can refuse it or cut it off, not read or
//! change it.
//!
//! A proxy's address can hold a user name and a password. They are used when the connection to
//! the proxy is opened and nowhere else: [`Login`] prints as `***`, errors and texts name the
//! proxy by host and port only ([`Proxy::at`]).
//!
//! Not read: automatic configuration (a PAC script, WPAD), SOCKS, environment variables, and a
//! proxy password macOS keeps in the keychain. [`Way::Unsupported`] lets the error say so.

use std::fmt;

use zeroize::Zeroizing;

/// The system's settings as they are written there. Not printable: `https` can hold a password.
#[derive(Default)]
pub struct Settings {
    /// The proxy for `https://`: `host:port`, maybe `http://` before, maybe `user:password@`.
    pub https: Option<Zeroizing<String>>,
    /// Hosts reached directly: `*.example.com`, `localhost`.
    pub bypass: Vec<String>,
    /// A script or a SOCKS proxy is set and no HTTP one.
    pub other: bool,
}

/// `user:password`.
pub struct Login(Zeroizing<String>);

impl Login {
    /// The value of `Proxy-Authorization`.
    pub fn basic(&self) -> Zeroizing<String> {
        Zeroizing::new(format!("Basic {}", data_encoding::BASE64.encode(self.0.as_bytes())))
    }
}

impl fmt::Debug for Login {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("***")
    }
}

#[derive(Debug)]
pub struct Proxy {
    pub host: String,
    pub port: u16,
    pub login: Option<Login>,
}

impl Proxy {
    /// `[scheme://][user:password@]host[:port]`. `None`: not an address.
    fn parse(s: &str) -> Option<Proxy> {
        let s = s.trim();
        // `https://` would be TLS to the proxy itself; the systems mean "the proxy for https".
        let s = s.split_once("://").map_or(s, |(_, rest)| rest).trim_end_matches('/');
        let (login, at) = match s.rsplit_once('@') {
            Some((l, at)) => (Some(Login(Zeroizing::new(percent_decoded(l)))), at),
            None => (None, s),
        };
        let (host, port) = match at.strip_prefix('[') {
            Some(v6) => {
                let (h, rest) = v6.split_once(']')?;
                (h, rest.strip_prefix(':'))
            }
            None => match at.rsplit_once(':') {
                Some((h, p)) => (h, Some(p)),
                None => (at, None),
            },
        };
        let port = match port {
            Some(p) => p.parse().ok()?,
            None => 80,
        };
        let ok = !host.is_empty() && port != 0 && !host.contains(|c: char| c.is_whitespace() || c.is_control() || matches!(c, '/' | '@'));
        ok.then(|| Proxy { host: host.to_owned(), port, login })
    }

    /// What texts and errors say: host and port, never the login.
    pub fn at(&self) -> String {
        if self.host.contains(':') {
            format!("[{}]:{}", self.host, self.port)
        } else {
            format!("{}:{}", self.host, self.port)
        }
    }
}

fn percent_decoded(s: &str) -> String {
    let b = s.as_bytes();
    let (mut out, mut i) = (Vec::with_capacity(b.len()), 0);
    while i < b.len() {
        let hex = (b[i] == b'%').then(|| b.get(i + 1..i + 3)).flatten().and_then(|h| std::str::from_utf8(h).ok()).and_then(|h| u8::from_str_radix(h, 16).ok());
        match hex {
            Some(v) => {
                out.push(v);
                i += 3;
            }
            None => {
                out.push(b[i]);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// How to reach a host.
#[derive(Debug)]
pub enum Way {
    Direct,
    Through(Proxy),
    /// Directly, though the system is set to use a proxy this app can't.
    Unsupported,
}

/// The way to `host` by `settings`.
pub fn way(settings: &Settings, host: &str) -> Way {
    let h = host.to_ascii_lowercase();
    if h == "localhost" || h.parse::<std::net::IpAddr>().is_ok_and(|ip| ip.is_loopback()) || settings.bypass.iter().any(|p| matches(p, &h)) {
        return Way::Direct;
    }
    match settings.https.as_ref().and_then(|p| Proxy::parse(p)) {
        Some(p) => Way::Through(p),
        None if settings.other || settings.https.is_some() => Way::Unsupported,
        None => Way::Direct,
    }
}

/// `*.example.com`, `*example*`, `example.com`; both systems write them this way. (`<local>` and
/// address ranges never fit a public host's name.)
fn matches(pattern: &str, host: &str) -> bool {
    let p = pattern.trim().to_ascii_lowercase();
    let p = p.split_once("://").map_or(p.as_str(), |(_, r)| r);
    if p.is_empty() {
        return false;
    }
    let mut parts = p.split('*');
    let first = parts.next().unwrap_or("");
    let Some(mut rest) = host.strip_prefix(first) else { return false };
    let parts: Vec<&str> = parts.collect();
    let Some((last, middle)) = parts.split_last() else { return rest.is_empty() };
    for m in middle {
        match rest.find(m) {
            Some(i) => rest = &rest[i + m.len()..],
            None => return false,
        }
    }
    rest.ends_with(last)
}

/// Windows' `ProxyServer`: `host:port` for everything, or `http=…;https=…;socks=…`. The part for
/// `https://`; the second value: there is only a SOCKS one.
pub fn windows_server(value: &str) -> (Option<Zeroizing<String>>, bool) {
    let mut socks = false;
    for part in value.split(';').map(str::trim).filter(|p| !p.is_empty()) {
        match part.split_once('=') {
            // (`user:pa=ss@host` isn't a protocol's name.)
            Some((what, at)) if what.bytes().all(|b| b.is_ascii_alphanumeric()) => match what.to_ascii_lowercase().as_str() {
                "https" => return (Some(Zeroizing::new(at.to_owned())), false),
                "socks" => socks = true,
                _ => {}
            },
            _ => return (Some(Zeroizing::new(part.to_owned())), false),
        }
    }
    (None, socks)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    fn set(https: &str, bypass: &[&str]) -> Settings {
        Settings { https: Some(Zeroizing::new(https.into())), bypass: bypass.iter().map(|s| s.to_string()).collect(), other: false }
    }

    fn at(w: Way) -> String {
        match w {
            Way::Direct => "direct".into(),
            Way::Unsupported => "unsupported".into(),
            Way::Through(p) => p.at(),
        }
    }

    #[test]
    fn the_way_to_a_host() {
        for (https, bypass, host, want) in [
            ("127.0.0.1:7890", &[][..], "github.com", "127.0.0.1:7890"),
            ("http://proxy.corp:8080/", &[], "github.com", "proxy.corp:8080"),
            ("proxy", &[], "github.com", "proxy:80"),
            ("[::1]:8080", &[], "github.com", "[::1]:8080"),
            ("proxy:1", &["*.local", "169.254/16"], "github.com", "proxy:1"),
            ("proxy:1", &["*.github.com"], "github.com", "proxy:1"),
            ("proxy:1", &["*.github.com"], "api.github.com", "direct"),
            ("proxy:1", &["*github*"], "github.com", "direct"),
            ("proxy:1", &["GitHub.com"], "github.com", "direct"),
            ("proxy:1", &["*"], "github.com", "direct"),
            ("proxy:1", &["git*.com"], "github.com", "direct"),
            ("proxy:1", &["hub.com", "github", ""], "github.com", "proxy:1"),
            ("proxy:1", &[], "localhost", "direct"),
            ("proxy:1", &[], "127.0.0.1", "direct"),
            ("proxy:x", &[], "github.com", "unsupported"),
        ] {
            assert_eq!(at(way(&set(https, bypass), host)), want, "{https} {bypass:?} {host}");
        }
        assert_eq!(at(way(&Settings::default(), "github.com")), "direct");
        assert_eq!(at(way(&Settings { other: true, ..Default::default() }, "github.com")), "unsupported");
    }

    #[test]
    fn windows_writes_them_two_ways() {
        let s = |v: &str| windows_server(v).0.map(|z| z.to_string());
        assert_eq!(s("proxy:8080").as_deref(), Some("proxy:8080"));
        assert_eq!(s("http=a:1;https=b:2;ftp=c:3").as_deref(), Some("b:2"));
        assert_eq!(s("http=a:1"), None);
        assert_eq!(windows_server("socks=a:1"), (None, true));
        assert!(!windows_server("socks=a:1;https=b:2").1);
        assert_eq!(s("user:pa=ss@proxy:1").as_deref(), Some("user:pa=ss@proxy:1"));
        assert_eq!(s(""), None);
    }

    /// 补 11: the login goes to the proxy and nowhere else: not into what is printed, not into
    /// what a text says.
    #[test]
    fn the_login_is_never_shown() {
        let Way::Through(p) = way(&set("http://ann:s3cr%40t:x@proxy:8080", &[]), "github.com") else { panic!() };
        let login = p.login.as_ref().unwrap();
        assert_eq!(data_encoding::BASE64.decode(login.basic().strip_prefix("Basic ").unwrap().as_bytes()).unwrap(), b"ann:s3cr@t:x");
        for shown in [format!("{p:?}"), format!("{login:?}"), p.at(), format!("{:?}", Way::Through(Proxy::parse("ann:s3cr%40t@proxy:1").unwrap()))] {
            assert!(!shown.contains("ann") && !shown.contains("s3cr"), "{shown}");
        }
    }
}
