//! Opening a TCP connection to a name that resolves to several addresses.
//!
//! `localhost` is `::1` and `127.0.0.1`; a server that only listens on IPv4 (Docker, most
//! local installs) refuses `::1`. Elsewhere the refusal is instant, but Windows retries a
//! refused connect for about 2 seconds before giving up. Trying the addresses one after the
//! other therefore cost 2 seconds per connection there. Like browsers ("Happy Eyeballs",
//! RFC 8305), the next address is started when the previous one fails or has not answered
//! within [`ATTEMPT_DELAY`], and the first one that connects wins.

use std::io;
use std::net::SocketAddr;
use std::time::Duration;

use futures_util::stream::{FuturesUnordered, StreamExt};
use tokio::net::{TcpSocket, TcpStream};

/// How long an address gets before the next one is tried as well (RFC 8305 suggests 250 ms).
pub const ATTEMPT_DELAY: Duration = Duration::from_millis(250);

/// Resolves `host` and connects to the first of its addresses that answers. TCP keepalive
/// on, no Nagle. `host` may be an IPv6 literal in brackets.
pub async fn connect(host: &str, port: u16) -> io::Result<TcpStream> {
    let host = host.trim_start_matches('[').trim_end_matches(']');
    let addrs: Vec<SocketAddr> = tokio::net::lookup_host((host, port)).await?.collect();
    if addrs.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            crate::tr!(DRIVERS_HOST_HOST_NOT_FOUND, host),
        ));
    }
    connect_any(&order(addrs)).await
}

/// The order to try `addrs` in: a name for this machine IPv4 first (there local servers listen,
/// and Windows takes [`ATTEMPT_DELAY`] to give up on `::1`), anything
/// else alternating the families.
fn order(mut addrs: Vec<SocketAddr>) -> Vec<SocketAddr> {
    if addrs.iter().all(|a| a.ip().is_loopback()) {
        addrs.sort_by_key(|a| a.is_ipv6());
        return addrs;
    }
    interleave(addrs)
}

/// The addresses of a name that only means this machine (`localhost`: `::1` and `127.0.0.1`),
/// IPv4 first, for a driver that can't be handed a connection (MySQL) to try one after the
/// other. Empty for anything else, also an address typed as such: the driver gets the name as
/// before, and no connection is opened to find out.
///
/// IPv4 first: local servers (Docker, most installs) listen there; on Windows a refused address
/// costs 2 s before the next one is tried.
pub async fn loopback_addrs(host: &str, port: u16) -> Vec<std::net::IpAddr> {
    let bare = host.trim_start_matches('[').trim_end_matches(']');
    if bare.parse::<std::net::IpAddr>().is_ok() {
        return Vec::new();
    }
    let Ok(found) = tokio::net::lookup_host((bare, port)).await else { return Vec::new() };
    let mut ips: Vec<std::net::IpAddr> = Vec::new();
    for a in found {
        if !ips.contains(&a.ip()) {
            ips.push(a.ip());
        }
    }
    if ips.len() < 2 || !ips.iter().all(|ip| ip.is_loopback()) {
        return Vec::new();
    }
    ips.sort_by_key(|ip| ip.is_ipv6());
    ips
}

/// Alternates the families, keeping the resolver's order within each and its first choice
/// first (RFC 8305 §4).
fn interleave(addrs: Vec<SocketAddr>) -> Vec<SocketAddr> {
    let first_v6 = addrs[0].is_ipv6();
    let (mut a, mut b): (Vec<_>, Vec<_>) = addrs.into_iter().partition(|x| x.is_ipv6() == first_v6);
    a.reverse();
    b.reverse();
    let mut out = Vec::with_capacity(a.len() + b.len());
    loop {
        match (a.pop(), b.pop()) {
            (None, None) => return out,
            (x, y) => out.extend(x.into_iter().chain(y)),
        }
    }
}

async fn attempt(addr: SocketAddr) -> io::Result<TcpStream> {
    let socket = if addr.is_ipv4() {
        TcpSocket::new_v4()?
    } else {
        TcpSocket::new_v6()?
    };
    socket.set_keepalive(true)?;
    let s = socket.connect(addr).await?;
    s.set_nodelay(true)?;
    Ok(s)
}

/// Connects to the first of `addrs` that answers: starts them in order, the next one when
/// the previous fails or after [`ATTEMPT_DELAY`]. All failing gives the last error.
pub async fn connect_any(addrs: &[SocketAddr]) -> io::Result<TcpStream> {
    race(addrs, attempt).await
}

/// [`connect_any`] with the single attempt given (tests stand in an address that hangs).
async fn race<T, F, Fut>(addrs: &[SocketAddr], attempt: F) -> io::Result<T>
where
    F: Fn(SocketAddr) -> Fut,
    Fut: std::future::Future<Output = io::Result<T>>,
{
    race_by(addrs, attempt).await.unwrap_or_else(|| Err(io::Error::new(io::ErrorKind::NotFound, "no address")))
}

/// Starts `attempt` on each of `items` in order, the next one when the previous fails or after
/// [`ATTEMPT_DELAY`]; the first `Ok` wins and the others are dropped. All failing gives the
/// last error; `None` when there is nothing to try. An attempt that must end the race (the
/// server answered "no") returns `Ok` with that answer.
async fn race_by<A, T, E, F, Fut>(items: &[A], attempt: F) -> Option<Result<T, E>>
where
    A: Copy,
    F: Fn(A) -> Fut,
    Fut: std::future::Future<Output = Result<T, E>>,
{
    let mut pending = items.iter().copied();
    let mut running = FuturesUnordered::new();
    let mut last = None;
    if let Some(a) = pending.next() {
        running.push(attempt(a));
    }
    while !running.is_empty() {
        let next_start = tokio::time::sleep(ATTEMPT_DELAY);
        tokio::select! {
            done = running.next() => match done {
                Some(Ok(s)) => return Some(Ok(s)),
                Some(Err(e)) => {
                    last = Some(e);
                    if let Some(a) = pending.next() {
                        running.push(attempt(a));
                    }
                }
                None => {}
            },
            _ = next_start => {
                if let Some(a) = pending.next() {
                    running.push(attempt(a));
                }
            }
        }
    }
    last.map(Err)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    #[tokio::test]
    async fn an_address_that_does_not_answer_does_not_hold_up_the_next() {
        let good = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let good_addr = good.local_addr().unwrap();
        // Never answers within the test, like `::1` on Windows (2 s) when only IPv4 is
        // listened on; the other address connects for real.
        let bad: SocketAddr = "[::1]:9".parse().unwrap();
        let try_one = |a: SocketAddr| async move {
            if a == bad {
                tokio::time::sleep(Duration::from_secs(30)).await;
                return Err(io::ErrorKind::ConnectionRefused.into());
            }
            attempt(a).await
        };
        let t = Instant::now();
        let s = tokio::time::timeout(Duration::from_secs(5), race(&[bad, good_addr], try_one))
            .await
            .expect("waited on the address that does not answer")
            .unwrap();
        assert_eq!(s.peer_addr().unwrap(), good_addr);
        assert!(t.elapsed() < ATTEMPT_DELAY * 3, "{:?}", t.elapsed());
    }

    #[tokio::test]
    async fn a_refused_address_moves_on_at_once() {
        let good = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let good_addr = good.local_addr().unwrap();
        let closed = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap()
        };
        // Refused at once, as macOS and Linux do (Windows itself tries a closed port again for
        // about a second before it says so: the delay is the system's, not ours).
        let try_one = |a: SocketAddr| async move {
            if a == closed {
                return Err(io::ErrorKind::ConnectionRefused.into());
            }
            attempt(a).await
        };
        let t = Instant::now();
        let s = race(&[closed, good_addr], try_one).await.unwrap();
        assert_eq!(s.peer_addr().unwrap(), good_addr);
        assert!(t.elapsed() < ATTEMPT_DELAY, "{:?}", t.elapsed());
        let e = connect_any(&[closed]).await.unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::ConnectionRefused);
    }

    #[test]
    fn this_machine_ipv4_first() {
        let a = |s: &str| s.parse::<SocketAddr>().unwrap();
        assert_eq!(order(vec![a("[::1]:5"), a("127.0.0.1:5")]), [a("127.0.0.1:5"), a("[::1]:5")]);
        assert_eq!(order(vec![a("[2001:db8::1]:5"), a("192.0.2.1:5")]), [a("[2001:db8::1]:5"), a("192.0.2.1:5")]);
    }

    #[tokio::test]
    async fn only_a_name_for_this_machine_is_raced_ipv4_first() {
        let got = loopback_addrs("localhost", 3306).await;
        // (One address on a system without IPv6: nothing to race, the driver gets the name.)
        assert!(got.is_empty() || (got.len() >= 2 && got[0].is_ipv4() && got.iter().all(|ip| ip.is_loopback())), "{got:?}");
        assert!(loopback_addrs("127.0.0.1", 3306).await.is_empty());
        assert!(loopback_addrs("[::1]", 3306).await.is_empty());
    }

    #[tokio::test]
    async fn an_answer_ends_the_race() {
        let a: SocketAddr = "127.0.0.1:1".parse().unwrap();
        let b: SocketAddr = "127.0.0.1:2".parse().unwrap();
        let tried = std::sync::Mutex::new(Vec::new());
        // The first says "wrong password": that is the outcome, the second isn't asked.
        let r = race_by(&[a, b], |x| {
            tried.lock().unwrap().push(x);
            async move { if x == a { Ok(Err("denied")) } else { Ok(Ok(())) } }
        })
        .await;
        assert_eq!(r, Some(Ok::<_, ()>(Err("denied"))));
        assert_eq!(*tried.lock().unwrap(), [a]);
        assert_eq!(race_by(&[] as &[SocketAddr], |_| async { Ok::<(), ()>(()) }).await, None);
    }

    #[test]
    fn families_alternate_from_the_first_choice() {
        let a = |s: &str| s.parse::<SocketAddr>().unwrap();
        let got = interleave(vec![
            a("[::1]:1"),
            a("[::2]:1"),
            a("127.0.0.1:1"),
            a("10.0.0.1:1"),
        ]);
        assert_eq!(
            got,
            vec![
                a("[::1]:1"),
                a("127.0.0.1:1"),
                a("[::2]:1"),
                a("10.0.0.1:1")
            ]
        );
        let got = interleave(vec![a("127.0.0.1:1"), a("[::1]:1")]);
        assert_eq!(got, vec![a("127.0.0.1:1"), a("[::1]:1")]);
    }
}
