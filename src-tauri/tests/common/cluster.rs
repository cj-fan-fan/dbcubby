//! Between the app and a Redis cluster: one line per node, which a test can watch, hold and cut.
//! The addresses in the nodes' answers lead back to the lines.
#![allow(dead_code, clippy::disallowed_methods)] // not every test file uses all of it; no words for the owner here

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;

pub type Step = Box<dyn Fn() -> Pin<Box<dyn Future<Output = ()> + Send>> + Send>;

/// What happens to a command that begins with a given text: `SET key` on any node, `7001 SET key`
/// on that one. Each only the first time.
#[derive(Default)]
pub struct Plan {
    /// Every command that came along here.
    pub sent: Vec<String>,
    /// Done before it goes on to the node.
    pub before: Option<(String, Step)>,
    /// The node does it, but the line is cut before the answer gets back.
    pub cut_after: Option<String>,
    /// Answered here; the node never sees it.
    pub answer: Option<(String, &'static str)>,
    /// Nodes nobody gets through to.
    pub away: HashSet<u16>,
}

pub struct Lines {
    pub plan: Arc<Mutex<Plan>>,
    /// The node's port → the line's.
    ports: HashMap<u16, u16>,
    cut: watch::Sender<u32>,
    doors: Vec<tokio::task::JoinHandle<()>>,
}

impl Lines {
    /// Lines to all nodes of the cluster that `url` belongs to.
    pub async fn to(url: &str) -> Lines {
        let mut c = redis::Client::open(url).unwrap().get_multiplexed_async_connection().await.unwrap();
        let nodes: String = redis::cmd("CLUSTER").arg("NODES").query_async(&mut c).await.unwrap();
        let (cut, cuts) = watch::channel(0);
        let plan = Arc::new(Mutex::new(Plan::default()));
        let mut found = Vec::new();
        for line in nodes.lines() {
            let addr = line.split_whitespace().nth(1).unwrap().split('@').next().unwrap();
            let port: u16 = addr.rsplit_once(':').unwrap().1.parse().unwrap();
            found.push((addr.to_owned(), port, TcpListener::bind("127.0.0.1:0").await.unwrap()));
        }
        let ports: HashMap<u16, u16> = found.iter().map(|(_, p, l)| (*p, l.local_addr().unwrap().port())).collect();
        let doors = found
            .into_iter()
            .map(|(addr, port, door)| {
                let (plan, cuts, ports) = (plan.clone(), cuts.clone(), ports.clone());
                tokio::spawn(async move {
                    loop {
                        let (a, _) = door.accept().await.unwrap();
                        if plan.lock().unwrap().away.contains(&port) {
                            continue;
                        }
                        let (addr, plan, mut cuts, ports) = (addr.clone(), plan.clone(), cuts.clone(), ports.clone());
                        cuts.borrow_and_update();
                        tokio::spawn(async move {
                            let b = TcpStream::connect(addr).await.unwrap();
                            tokio::select! {
                                _ = carry(a, b, port, &plan, &ports) => {}
                                _ = cuts.changed() => {}
                            }
                        });
                    }
                })
            })
            .collect();
        Lines { plan, ports, cut, doors }
    }

    /// The line's port for a node's.
    pub fn port(&self, node: u16) -> u16 {
        self.ports[&node]
    }

    /// The node behind `127.0.0.1:<line's port>`.
    pub fn node(&self, line: &str) -> u16 {
        let line: u16 = line.rsplit_once(':').unwrap().1.parse().unwrap();
        *self.ports.iter().find(|(_, l)| **l == line).unwrap().0
    }

    /// Every connection there is ends.
    pub fn cut(&self) {
        self.cut.send_modify(|n| *n += 1);
    }

    pub fn plan(&self) -> std::sync::MutexGuard<'_, Plan> {
        self.plan.lock().unwrap()
    }

    /// How many commands that begin with `text` came along since the last [`forget`](Self::forget).
    pub fn count(&self, text: &str) -> usize {
        self.plan().sent.iter().filter(|s| begins(s, text)).count()
    }

    /// A new, empty plan.
    pub fn forget(&self) {
        *self.plan() = Plan::default();
    }
}

impl Drop for Lines {
    fn drop(&mut self) {
        self.doors.iter().for_each(|d| d.abort());
        self.cut();
    }
}

/// The first whole command in `buf`: how long it is, and its words.
fn command(buf: &[u8]) -> Option<(usize, String)> {
    let mut at = 0;
    let mut number = |mark: u8| {
        let end = buf.get(at..)?.windows(2).position(|w| w == b"\r\n")? + at;
        assert_eq!(buf[at], mark, "{:?}", String::from_utf8_lossy(&buf[at..]));
        let n: usize = std::str::from_utf8(&buf[at + 1..end]).unwrap().parse().unwrap();
        at = end + 2;
        let from = at;
        if mark == b'$' {
            at += n + 2;
        }
        Some((n, from))
    };
    let (n, _) = (!buf.is_empty()).then(|| number(b'*'))??;
    let mut words = Vec::new();
    for _ in 0..n {
        let (len, from) = number(b'$')?;
        words.push(String::from_utf8_lossy(buf.get(from..from + len)?).into_owned());
    }
    (at <= buf.len()).then(|| (at, words.join(" ")))
}

/// `sent`: `7001 SET key value`.
fn begins(sent: &str, text: &str) -> bool {
    sent.starts_with(text) || sent.split_once(' ').is_some_and(|(_, words)| words.starts_with(text))
}

fn take<T>(what: &mut Option<T>, text: impl Fn(&T) -> &str, sent: &str) -> Option<T> {
    match what {
        Some(w) if begins(sent, text(w)) => what.take(),
        _ => None,
    }
}

async fn carry(a: TcpStream, b: TcpStream, node: u16, plan: &Mutex<Plan>, ports: &HashMap<u16, u16>) {
    let ((mut ar, aw), (mut br, mut bw)) = (a.into_split(), b.into_split());
    let back = tokio::sync::Mutex::new(aw);
    // The next answer is the one that doesn't get back.
    let last = std::sync::atomic::AtomicBool::new(false);
    let up = async {
        let mut buf = Vec::new();
        while ar.read_buf(&mut buf).await.is_ok_and(|n| n > 0) {
            while let Some((len, words)) = command(&buf) {
                let one: Vec<u8> = buf.drain(..len).collect();
                let sent = format!("{node} {words}");
                let (before, answer) = {
                    let mut p = plan.lock().unwrap();
                    if !words.starts_with("AUTH") && !words.starts_with("HELLO") {
                        p.sent.push(sent.clone());
                    }
                    (take(&mut p.before, |b| &b.0, &sent), take(&mut p.answer, |a| &a.0, &sent))
                };
                if let Some((_, step)) = before {
                    step().await;
                }
                if let Some((_, answer)) = answer {
                    if back.lock().await.write_all(answer.as_bytes()).await.is_err() {
                        return;
                    }
                    continue;
                }
                if take(&mut plan.lock().unwrap().cut_after, |c| c, &sent).is_some() {
                    last.store(true, std::sync::atomic::Ordering::SeqCst);
                }
                if bw.write_all(&one).await.is_err() {
                    return;
                }
            }
        }
    };
    let down = async {
        let mut buf = vec![0; 1 << 16];
        while let Ok(n) = br.read(&mut buf).await {
            if n == 0 || last.load(std::sync::atomic::Ordering::SeqCst) {
                break;
            }
            let mut answer = buf[..n].to_vec();
            // As a number (CLUSTER SLOTS) and in MOVED and ASK; not in a text, whose length counts.
            for ((node, line), before) in ports.iter().flat_map(|p| [(p, "\r\n:"), (p, "127.0.0.1:")]) {
                let (from, to) = (format!("{before}{node}\r\n"), format!("{before}{line}\r\n"));
                while let Some(at) = answer.windows(from.len()).position(|w| w == from.as_bytes()) {
                    answer.splice(at..at + from.len(), to.bytes());
                }
            }
            if back.lock().await.write_all(&answer).await.is_err() {
                break;
            }
        }
    };
    tokio::select! {
        _ = up => {}
        _ = down => {}
    }
}
