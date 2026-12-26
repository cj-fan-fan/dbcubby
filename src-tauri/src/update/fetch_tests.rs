//! `fetch.rs` against a server on this computer: the redirects GitHub makes, and each way it can
//! go wrong.
#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use zeroize::Zeroizing;

use super::fetch::{get, small, Fail};
use super::proxy::Settings;
use super::test_server::{proxy, Certificates, Reply, Server};

const LATEST: &str = "releases/latest/download/latest.json";

async fn server() -> Server {
    Server::start(Arc::new(Certificates::make())).await
}

#[tokio::test]
async fn two_redirects_and_nothing_said_about_the_user() {
    let s = server().await;
    s.publish(LATEST, Reply::File(b"{}".to_vec()));
    let seen = std::sync::Mutex::new(Vec::new());
    let got = get(&s.source("k"), &Settings::default(), LATEST, 100, &|n| seen.lock().unwrap().push(n)).await.unwrap();
    assert_eq!(got, b"{}");
    assert_eq!(*seen.lock().unwrap(), [2]);
    let asked = s.asked.lock().unwrap().clone();
    assert_eq!(asked.len(), 3);
    for a in &asked {
        // The path, the host, and that it takes anything: no User-Agent, version, language, cookie.
        let lines: Vec<&str> = a.trim_end().split("\r\n").collect();
        assert_eq!(lines.len(), 4, "{a}");
        assert!(lines[0].starts_with("GET /") && lines[0].ends_with(" HTTP/1.1"));
        assert_eq!(lines[1..], [format!("Host: localhost:{}", s.port).as_str(), "Accept: */*", "Connection: close"]);
        assert!(!a.contains(crate::VERSION));
    }
}

#[tokio::test]
async fn only_https_and_not_for_ever() {
    let s = server().await;
    let none = Settings::default();
    let port = s.port;
    let ask = |path: &'static str| {
        let (src, none) = (s.source("k"), &none);
        async move { get(&src, none, path, 100, &|_| {}).await }
    };
    for (path, to) in [
        ("http", format!("http://localhost:{port}/store/x")),
        ("ftp", "ftp://localhost/x".to_owned()),
        ("scheme-less", format!("//localhost:{port}/x")),
        ("user", format!("https://user:pw@localhost:{port}/x")),
        ("space", format!("https://localhost:{port}/a b")),
        ("nothing", String::new()),
    ] {
        s.put(&format!("/o/r/{path}"), Reply::To(to));
        assert_eq!(ask(path).await, Err(Fail::Redirect), "{path}");
    }
    // The plain address was never asked: the store has it, and nobody came.
    s.put("/store/x", Reply::File(b"x".to_vec()));
    assert!(!s.asked.lock().unwrap().iter().any(|a| a.contains("/store/x")));
    // A path alone stays on the host.
    s.put("/o/r/relative", Reply::To("/store/x".into()));
    assert_eq!(ask("relative").await.unwrap(), b"x");
    s.put("/o/r/round", Reply::To(format!("https://localhost:{port}/o/r/round")));
    assert_eq!(ask("round").await, Err(Fail::Redirect));
    // An address that isn't https to begin with.
    let mut src = s.source("k");
    src.base = src.base.replace("https", "http");
    assert_eq!(get(&src, &none, "relative", 100, &|_| {}).await, Err(Fail::Redirect));
}

#[tokio::test]
async fn what_the_server_can_do_wrong() {
    let s = server().await;
    let none = Settings::default();
    let src = s.source("k");
    let ask = |path: &'static str| get(&src, &none, path, 1000, &|_| {});
    for n in [404, 403, 500, 503] {
        s.publish("a", Reply::Status(n));
        assert_eq!(ask("a").await, Err(Fail::Status { host: "localhost".into(), status: n }));
    }
    s.publish("cut", Reply::Short(vec![1; 500], 900));
    assert_eq!(ask("cut").await, Err(Fail::Cut));
    s.publish("big", Reply::File(vec![1; 1001]));
    assert_eq!(ask("big").await, Err(Fail::TooLarge));
    s.publish("endless", Reply::Endless);
    assert_eq!(ask("endless").await, Err(Fail::TooLarge));
}

#[tokio::test]
async fn silence_ends_it() {
    let s = server().await;
    let none = Settings::default();
    let mut src = s.source("k");
    let ms = std::time::Duration::from_millis;
    src.waits = super::config::Waits { connect: ms(1500), stall: ms(300), small: ms(60_000) };
    s.publish("silent", Reply::Silent);
    assert_eq!(get(&src, &none, "silent", 1000, &|_| {}).await, Err(Fail::Timeout { host: "localhost".into() }));
    s.publish("stalls", Reply::Stalls(vec![1; 10], 100));
    assert_eq!(get(&src, &none, "stalls", 1000, &|_| {}).await, Err(Fail::Timeout { host: "localhost".into() }));
}

/// A byte now and then isn't silence, but a small file has to be there after a while.
#[tokio::test]
async fn a_small_file_has_its_time() {
    let s = server().await;
    let none = Settings::default();
    let mut src = s.source("k");
    let ms = std::time::Duration::from_millis;
    src.waits = super::config::Waits { connect: ms(5000), stall: ms(1000), small: ms(1500) };
    s.publish("drips", Reply::Drips(ms(50)));
    let begun = std::time::Instant::now();
    assert_eq!(small(&src, &none, "drips", 256 * 1024).await, Err(Fail::Timeout { host: "localhost".into() }));
    assert!(begun.elapsed() < ms(4000), "{:?}", begun.elapsed());
    s.publish("a", Reply::File(vec![1; 10]));
    assert_eq!(small(&src, &none, "a", 10).await.unwrap(), [1; 10]);
    assert_eq!(small(&src, &none, "a", 9).await, Err(Fail::TooLarge));
}

/// The line that says how long the next piece is, without an end. It isn't kept in
/// memory until it ends, and nobody waits for that.
#[tokio::test]
async fn lines_between_the_pieces_are_short() {
    let s = server().await;
    let none = Settings::default();
    let mut src = s.source("k");
    src.waits.stall = std::time::Duration::from_secs(2);
    let chunked = |body: &[u8]| Reply::Raw([b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n".as_slice(), body].concat());
    s.publish("good", chunked(b"5;name=value\r\nhello\r\n0\r\nX-Trailer: 1\r\n\r\n"));
    assert_eq!(small(&src, &none, "good", 10).await.unwrap(), b"hello");
    let long = vec![b'1'; 3_000_000];
    for (what, body) in [("size", long.clone()), ("after a piece", [b"5\r\nhello".as_slice(), &long].concat()), ("trailer", [b"0\r\n".as_slice(), &long].concat()), ("trailers", [b"0\r\n".as_slice(), &b"a: b\r\n".repeat(100_000)].concat())] {
        s.publish("long", chunked(&body));
        assert_eq!(small(&src, &none, "long", 10_000_000).await, Err(Fail::Cut), "{what}");
    }
}

#[tokio::test]
async fn servers_that_cant_be_reached_or_trusted() {
    let s = server().await;
    let none = Settings::default();
    // Nobody listens there.
    let mut src = s.source("k");
    let free = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap().local_addr().unwrap().port();
    src.base = format!("https://localhost:{free}/o/r");
    assert!(matches!(get(&src, &none, "a", 10, &|_| {}).await, Err(Fail::Unreachable { host, .. }) if host == "localhost"));
    // No such name.
    src.base = "https://no-such-host.invalid/o/r".into();
    assert_eq!(get(&src, &none, "a", 10, &|_| {}).await, Err(Fail::NoName { host: "no-such-host.invalid".into() }));
    // A certificate nobody we trust vouches for, as from a server in between.
    let mut src = s.source("k");
    src.roots = crate::ai::http::mozilla_roots();
    assert_eq!(get(&src, &none, "a", 10, &|_| {}).await, Err(Fail::Certificate { host: "localhost".into() }));
    // Ours, for another name.
    let mut src = s.source("k");
    src.base = src.base.replace("localhost", "127.0.0.1");
    assert_eq!(get(&src, &none, "a", 10, &|_| {}).await, Err(Fail::Certificate { host: "127.0.0.1".into() }));
}

fn through(port: u16, login: &str) -> Settings {
    Settings { https: Some(Zeroizing::new(format!("http://{login}127.0.0.1:{port}"))), ..Default::default() }
}

/// 补 11 and the plan's 9: the system's proxy is used, and its password is in no error.
#[tokio::test]
async fn the_systems_proxy() {
    let s = server().await;
    // Not `localhost`, which no proxy is asked for. The certificate is for another name, so the
    // last word is that the server isn't the one asked for: the bytes did go through the proxy.
    let mut src = s.source("k");
    src.base = format!("https://files.test:{}/o/r", s.port);
    let (port, asked) = proxy(None, None).await;
    assert_eq!(get(&src, &through(port, ""), "a", 10, &|_| {}).await, Err(Fail::Certificate { host: "files.test".into() }));
    assert_eq!(asked.lock().unwrap()[0], format!("CONNECT files.test:{0} HTTP/1.1\r\nHost: files.test:{0}\r\n\r\n", s.port));

    // `YW5uOnBhc3M=` is `ann:pass`.
    let (port, asked) = proxy(Some("Basic YW5uOnBhc3M="), None).await;
    assert_eq!(get(&src, &through(port, "ann:pass@"), "a", 10, &|_| {}).await, Err(Fail::Certificate { host: "files.test".into() }));
    assert!(asked.lock().unwrap()[0].contains("Proxy-Authorization: Basic YW5uOnBhc3M=\r\n"));
    let e = get(&src, &through(port, "ann:wrong@"), "a", 10, &|_| {}).await.unwrap_err();
    assert_eq!(e, Fail::ProxyLogin { at: format!("127.0.0.1:{port}") });
    assert!(!format!("{e:?}").contains("wrong") && !format!("{e:?}").contains("ann"));

    for (answer, why) in [("HTTP/1.1 403 Forbidden\r\n\r\n", "HTTP 403"), ("SSH-2.0-x\r\n\r\n", "not an HTTP proxy"), ("", "no answer")] {
        let (port, _) = proxy(None, Some(answer)).await;
        assert_eq!(get(&src, &through(port, "ann:pass@"), "a", 10, &|_| {}).await, Err(Fail::Proxy { at: format!("127.0.0.1:{port}"), why: why.into() }));
    }
    let free = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap().local_addr().unwrap().port();
    let e = get(&src, &through(free, "ann:pass@"), "a", 10, &|_| {}).await.unwrap_err();
    assert!(matches!(&e, Fail::Proxy { at, .. } if *at == format!("127.0.0.1:{free}")));
    assert!(!format!("{e:?}").contains("pass"));
}
