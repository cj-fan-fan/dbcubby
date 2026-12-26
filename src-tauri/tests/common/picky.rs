//! In front of a MongoDB server: refuses writes with a `comment`, as a service that only speaks
//! MongoDB's protocol may do, and remembers the writes that came.
#![allow(dead_code, clippy::disallowed_methods)] // not every test file uses all of it; no words for the owner here

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use mongodb::bson::{doc, Document};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

pub type Step = Box<dyn Fn() -> Pin<Box<dyn Future<Output = ()> + Send>> + Send>;

const WRITES: [&str; 7] = ["insert", "update", "delete", "createIndexes", "findAndModify", "bulkWrite", "mapReduce"];

/// What MongoDB says of a field it doesn't know, `{}` being the command.
pub const UNKNOWN: &str = "BSON field '{}.comment' is an unknown field.";

#[derive(Default)]
pub struct Plan {
    /// Each write that came: its command, and its `comment`.
    pub seen: Vec<(String, Option<String>)>,
    /// The collection each of them named (empty when it names none, `aggregate: 1`).
    pub targets: Vec<String>,
    /// What is said of a write with a comment, instead of doing it.
    pub says: Option<(i32, &'static str)>,
    /// So many writes with a comment get through first.
    pub lets: usize,
    /// Done before the refusal goes back.
    pub before: Option<Step>,
    /// `aggregate` is one of the writes: a pipeline can end in `$merge`.
    pub pipelines: bool,
    /// Said of so many documents that they are the most that one command may hold.
    pub batch: Option<i32>,
}

pub struct Picky {
    pub port: u16,
    pub plan: Arc<Mutex<Plan>>,
    door: tokio::task::JoinHandle<()>,
}

impl Picky {
    /// In front of the server `uri` names, and `uri` leading here.
    pub async fn before(uri: &str) -> (Picky, String) {
        let at = uri.split(['@', '/', '?']).find(|p| p.contains(':') && !p.ends_with(':')).unwrap().to_owned();
        let door = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = door.local_addr().unwrap().port();
        let plan = Arc::new(Mutex::new(Plan { says: Some((40415, UNKNOWN)), ..Plan::default() }));
        let (here, p) = (uri.replace(&at, &format!("127.0.0.1:{port}")), plan.clone());
        let door = tokio::spawn(async move {
            loop {
                let (a, _) = door.accept().await.unwrap();
                let (at, p) = (at.clone(), p.clone());
                tokio::spawn(async move {
                    let b = TcpStream::connect(at).await.unwrap();
                    carry(a, b, &p).await;
                });
            }
        });
        (Picky { port, plan, door }, here)
    }

    pub fn plan(&self) -> std::sync::MutexGuard<'_, Plan> {
        self.plan.lock().unwrap()
    }

    /// The writes that came since this was last asked: the command, and whether it had a comment.
    pub fn seen(&self) -> Vec<(String, bool)> {
        std::mem::take(&mut self.plan().seen).into_iter().map(|(name, c)| (name, c.is_some())).collect()
    }
}

impl Drop for Picky {
    fn drop(&mut self) {
        self.door.abort();
    }
}

/// One message of the protocol; `None` at the end.
async fn message(from: &mut (impl AsyncReadExt + Unpin)) -> Option<Vec<u8>> {
    let mut m = vec![0; 4];
    from.read_exact(&mut m).await.ok()?;
    let len = i32::from_le_bytes(m[..4].try_into().unwrap()) as usize;
    m.resize(len, 0);
    from.read_exact(&mut m[4..]).await.ok()?;
    Some(m)
}

const OP_MSG: i32 = 2013;

/// The command in an OP_MSG, without its lists of documents.
fn command(m: &[u8]) -> Option<Document> {
    let int = |at: usize| i32::from_le_bytes(m[at..at + 4].try_into().unwrap());
    let mut at = 20;
    while int(12) == OP_MSG && at < m.len() {
        match m[at] {
            0 => return Document::from_reader(&m[at + 1..]).ok(),
            _ => at += 1 + int(at + 1) as usize,
        }
    }
    None
}

fn answer(to: &[u8], d: &Document) -> Vec<u8> {
    let mut body = Vec::new();
    d.to_writer(&mut body).unwrap();
    let mut m = Vec::new();
    for n in [21 + body.len() as i32, 1, i32::from_le_bytes(to[4..8].try_into().unwrap()), OP_MSG, 0] {
        m.extend(n.to_le_bytes());
    }
    m.push(0);
    m.extend(body);
    m
}

async fn carry(a: TcpStream, b: TcpStream, plan: &Mutex<Plan>) {
    let ((mut ar, aw), (mut br, mut bw)) = (a.into_split(), b.into_split());
    let back = tokio::sync::Mutex::new(aw);
    let up = async {
        while let Some(m) = message(&mut ar).await {
            let name = command(&m).and_then(|d| {
                let name = d.keys().next()?.clone();
                let write = WRITES.contains(&name.as_str()) || (name == "aggregate" && plan.lock().unwrap().pipelines);
                let target = d.get_str(&name).unwrap_or_default().to_owned();
                write.then(|| (name, d.get("comment").map(ToString::to_string), target))
            });
            if let Some((name, comment, target)) = name {
                let (refusal, before) = {
                    let mut p = plan.lock().unwrap();
                    p.seen.push((name.clone(), comment.clone()));
                    p.targets.push(target);
                    let refuses = comment.is_some() && p.says.is_some() && p.lets == 0;
                    p.lets = p.lets.saturating_sub(usize::from(comment.is_some()));
                    (p.says.filter(|_| refuses), if refuses { p.before.take() } else { None })
                };
                if let Some(step) = before {
                    step().await;
                }
                if let Some((code, says)) = refusal {
                    let d = doc! {"ok": 0.0, "errmsg": says.replace("{}", &name), "code": code, "codeName": format!("Location{code}")};
                    if back.lock().await.write_all(&answer(&m, &d)).await.is_err() {
                        return;
                    }
                    continue;
                }
            }
            if bw.write_all(&m).await.is_err() {
                return;
            }
        }
    };
    let down = async {
        while let Some(mut m) = message(&mut br).await {
            let key = b"\x10maxWriteBatchSize\0";
            if let (Some(n), Some(at)) = (plan.lock().unwrap().batch, m.windows(key.len()).position(|w| w == key)) {
                m[at + key.len()..at + key.len() + 4].copy_from_slice(&n.to_le_bytes());
            }
            if back.lock().await.write_all(&m).await.is_err() {
                return;
            }
        }
    };
    tokio::select! {
        _ = up => {}
        _ = down => {}
    }
}
