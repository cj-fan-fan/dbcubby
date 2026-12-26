//! `--mcp` once it has looked for the app: the AI tool's stdin and stdout to the app, line by line.
//!
//! Up to 1.17.0 this was a plain pipe, and an app that quit left the AI tool with a connection
//! that had silently died. Since the app updates itself (1.18.0) that would be every update, so
//! this process outlives the app: it answers what was under way (that nobody knows how it ended),
//! and with the next request connects to the app that runs then, repeating the AI tool's own
//! first message to it. It never sends a request twice and never starts the app the owner quit.
//!
//! The same when there was no app to begin with (switched off, being updated, not answering): what
//! has to be answered meanwhile is answered here (`alone`), and every request looks for the app
//! again. What an agent may do is decided by the app alone; nothing is allowed here.

use std::borrow::Cow;
use std::cell::RefCell;
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::{json, Value};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader, DuplexStream};

use super::paths::product_name;
use crate::platform;

/// What a line has to say about itself. A line this can't read is passed on as it is.
#[derive(Deserialize)]
struct Head<'a> {
    #[serde(default)]
    id: Option<Value>,
    #[serde(borrow, default)]
    method: Option<Cow<'a, str>>,
}

fn head(line: &[u8]) -> Option<Head<'_>> {
    serde_json::from_slice(line).ok()
}

struct Waiting {
    id: Value,
    tool: bool,
}

#[derive(Default)]
struct Session {
    /// An app has had this session: the AI tool knows its tools.
    served: bool,
    /// The AI tool was given [`STATUS_TOOL`]: it may call it after the app is there.
    status_offered: bool,
    /// Answers made here while an app is connected, for the one place that writes to the AI tool.
    here: Vec<Vec<u8>>,
    /// The AI tool's `initialize` and `notifications/initialized`, for the next app.
    hello: Option<(Value, Vec<u8>)>,
    ready: Option<Vec<u8>>,
    /// The protocol both agreed on: another app has to agree on the same one.
    protocol: Option<Value>,
    waiting: Vec<Waiting>,
}

impl Session {
    fn sent(&mut self, line: &[u8]) {
        match head(line) {
            Some(Head { id: Some(id), method: Some(m) }) => {
                if m == "initialize" {
                    self.hello = Some((id.clone(), line.to_vec()));
                    self.protocol = None;
                }
                self.waiting.push(Waiting { id, tool: m == "tools/call" });
            }
            Some(Head { id: None, method: Some(m) }) if m == "notifications/initialized" => self.ready = Some(line.to_vec()),
            _ => {}
        }
    }

    fn answered(&mut self, line: &[u8]) {
        if let Some(Head { id: Some(id), method: None }) = head(line) {
            if self.protocol.is_none() && self.hello.as_ref().is_some_and(|(h, _)| *h == id) {
                self.protocol = protocol(line);
            }
            self.waiting.retain(|w| w.id != id);
        }
    }
}

fn protocol(answer: &[u8]) -> Option<Value> {
    serde_json::from_slice::<Value>(answer).ok()?.get("result")?.get("protocolVersion").cloned()
}

/// An answer that says `why`: for a tool as its result, which every client shows the model.
fn answer(id: &Value, tool: bool, why: &str) -> Vec<u8> {
    if tool {
        return tool_says(id, true, why);
    }
    format!("{}\n", json!({ "jsonrpc": "2.0", "id": id, "error": { "code": -32000, "message": why } })).into_bytes()
}

fn tool_says(id: &Value, error: bool, text: &str) -> Vec<u8> {
    format!("{}\n", json!({ "jsonrpc": "2.0", "id": id, "result": { "content": [{ "type": "text", "text": text }], "isError": error } })).into_bytes()
}

fn ended_meanwhile() -> String {
    let app = product_name();
    format!(
        "{app} 在回答之前退出了（可能正在更新）。这次操作做完没有，不知道：如果会改数据，先查一下现在的情况，再决定要不要重做。\n\n\
         {app} quit before it answered; it may be updating. Whether this was carried out isn’t known: if it changes data, check what is there now before doing it again."
    )
}

fn no_answer() -> String {
    let app = product_name();
    format!("{app} 打开了，但是没有正常回答，这次请求没有交给它。请再试一次；还是这样的话，请主人把 {app} 退出再打开。这个 AI 工具不用重启。\n\n{app} is open but didn’t answer properly, and this request wasn’t given to it. Try again; if it stays like this, please ask the owner to quit {app} and open it again. This AI tool doesn’t need a restart.")
}

/// The one tool there is while the app was never reached. Calling it looks for the app again, like
/// any request; here is what it says when that worked.
pub const STATUS_TOOL: &str = "db_client_status";

fn connected_now() -> String {
    let app = product_name();
    format!("{app} 现在连上了，可以用了。请重新列出它的工具；要是看不到新的工具，重启这个 AI 工具一次。\n\n{app} is connected now and can be used. List its tools again; if the new ones don’t show up, restart this AI tool once.")
}

fn is_status_call(line: &[u8]) -> Option<Value> {
    let v: Value = serde_json::from_slice(line).ok()?;
    (v["method"] == "tools/call" && v["params"]["name"] == STATUS_TOOL).then(|| v.get("id").cloned()).flatten()
}

fn another_protocol() -> String {
    let app = product_name();
    format!("{app} 更新过了，和更新以前的连接接不上。请重启这个 AI 工具。\n\n{app} was updated, and the connection from before the update can’t go on. Restart this AI tool.")
}

/// The next whole line into `buf` (kept between calls, so that a call may be dropped half-way);
/// false at the end.
async fn line(from: &mut (impl AsyncBufRead + Unpin), buf: &mut Vec<u8>) -> bool {
    match from.read_until(b'\n', buf).await {
        Ok(_) => buf.ends_with(b"\n"),
        Err(_) => false,
    }
}

/// How a connection to the app ended.
enum End {
    App,
    Client,
}

/// How long the app has for the answers still on their way once the AI tool has closed its side:
/// a named pipe can't be closed in one direction, so the app doesn't see that.
const LAST_ANSWERS: Option<Duration> = if platform::WINDOWS { Some(Duration::from_secs(2)) } else { None };
const HANDSHAKE: Duration = Duration::from_secs(10);

/// For so long after a try that reached nobody, the next requests don't wait for the app as well:
/// several sent together would wait one after the other.
const FRESH: Duration = Duration::from_millis(if cfg!(test) { 700 } else { 5000 });
/// A request that couldn't be given to an app because that one ended first goes to the next, but
/// not for ever.
const TRIES: usize = 3;
const ANSWER_HERE: Duration = Duration::from_secs(5);

/// The last try that ended without an app to give a request to.
struct Failed {
    at: Instant,
    why: String,
    /// There was one, and it didn't answer as it should: no use in asking again right away.
    reached: bool,
}

/// Until the AI tool closes its side. `first`: the app, or why there is none. `again` connects to
/// the app that runs now, or says why not; when given true it waits for one. `alone` starts the
/// small MCP server that answers as long as no app was ever reached, with the reason it is given.
pub async fn run<S, F>(client: impl AsyncRead + Unpin, mut out: impl AsyncWrite + Unpin, first: Result<S, String>, mut again: impl FnMut(bool) -> F, alone: impl Fn(Arc<Mutex<String>>) -> DuplexStream)
where
    S: AsyncRead + AsyncWrite + Unpin,
    F: Future<Output = Result<S, String>>,
{
    let session = RefCell::new(Session::default());
    let mut client = BufReader::new(client);
    let mut pending = Vec::new();
    // A request that is to be given to the app next, and how many ended before they had it.
    let mut request: Option<Vec<u8>> = None;
    let mut tries = 0;
    let mut failed = None;
    let mut here: Option<(BufReader<DuplexStream>, Arc<Mutex<String>>)> = None;
    let mut app = match first {
        Ok(s) => Some(s),
        Err(why) => {
            failed = Some(Failed { at: Instant::now(), why, reached: false });
            None
        }
    };
    loop {
        if let Some(app) = app.take() {
            session.borrow_mut().served = true;
            match connected(&mut client, &mut pending, &mut out, app, &mut request, &session).await {
                End::Client => return,
                End::App => {}
            }
            let (unanswered, made_here) = {
                let mut s = session.borrow_mut();
                (std::mem::take(&mut s.waiting), std::mem::take(&mut s.here))
            };
            let why = ended_meanwhile();
            for l in made_here.into_iter().chain(unanswered.iter().map(|w| answer(&w.id, w.tool, &why))) {
                if out.write_all(&l).await.is_err() {
                    return;
                }
            }
            let _ = out.flush().await;
        }
        // Nobody there until the AI tool wants something.
        app = loop {
            let asked = match request.take() {
                Some(r) => r,
                None => {
                    if !line(&mut client, &mut pending).await {
                        return;
                    }
                    tries = 0;
                    std::mem::take(&mut pending)
                }
            };
            let served = session.borrow().served;
            let (id, tool) = match head(&asked) {
                Some(Head { id: Some(id), method: Some(m) }) => {
                    if m == "ping" {
                        let pong = format!("{}\n", json!({ "jsonrpc": "2.0", "id": id, "result": {} }));
                        if out.write_all(pong.as_bytes()).await.is_err() || out.flush().await.is_err() {
                            return;
                        }
                        continue;
                    }
                    (id, m == "tools/call")
                }
                _ => {
                    if !served {
                        // `notifications/initialized` is for the first app too.
                        session.borrow_mut().sent(&asked);
                        if let Some((s, _)) = &mut here {
                            let _ = s.write_all(&asked).await;
                        }
                    }
                    continue;
                }
            };
            tries += 1;
            let just_now = failed.take().filter(|f| f.at.elapsed() < FRESH);
            let (why, reached) = match just_now {
                _ if tries > TRIES => (no_answer(), true),
                Some(f) if f.reached => {
                    let why = f.why.clone();
                    failed = Some(f);
                    (why, true)
                }
                f => {
                    // Right after one that reached nobody: looked for, not waited for.
                    let quick = f.is_some();
                    match again(!quick).await {
                        Ok(s) => match tokio::time::timeout(HANDSHAKE, hello_again(s, &session, &asked)).await.unwrap_or_else(|_| Err(Hello::Said(no_answer()))) {
                            Ok(s) => {
                                // Another version may have other tools.
                                if session.borrow().ready.is_some() && out.write_all(b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/tools/list_changed\"}\n").await.is_err() {
                                    return;
                                }
                                request = Some(asked);
                                break Some(s);
                            }
                            Err(Hello::Ended) => {
                                request = Some(asked);
                                continue;
                            }
                            Err(Hello::Said(why)) => (why, true),
                        },
                        Err(why) => {
                            // (From the last one that was waited for: after a while one waits again.)
                            failed = f;
                            (why, false)
                        }
                    }
                }
            };
            if failed.is_none() {
                failed = Some(Failed { at: Instant::now(), why: why.clone(), reached });
            }
            let mut said = None;
            if !served {
                let (s, reason) = here.get_or_insert_with(|| {
                    let reason = Arc::new(Mutex::new(String::new()));
                    (BufReader::new(alone(reason.clone())), reason)
                });
                why.clone_into(&mut reason.lock().unwrap_or_else(|e| e.into_inner()));
                said = tokio::time::timeout(ANSWER_HERE, answered_here(s, &asked, &id)).await.ok().flatten();
                if let Some(a) = &said {
                    let mut s = session.borrow_mut();
                    s.status_offered = true;
                    s.sent(&asked);
                    s.answered(a);
                }
            }
            let said = said.unwrap_or_else(|| answer(&id, tool, &why));
            if out.write_all(&said).await.is_err() || out.flush().await.is_err() {
                return;
            }
        };
    }
}

/// What the small server says to a request.
async fn answered_here(here: &mut BufReader<DuplexStream>, asked: &[u8], id: &Value) -> Option<Vec<u8>> {
    here.write_all(asked).await.ok()?;
    loop {
        let mut l = Vec::new();
        if !line(here, &mut l).await {
            return None;
        }
        if head(&l).is_some_and(|h| h.method.is_none() && h.id.as_ref() == Some(id)) {
            return Some(l);
        }
    }
}

/// Why the start of a session didn't work with an app.
enum Hello {
    /// It ended meanwhile.
    Ended,
    Said(String),
}

/// The start of the session once more, for an app that wasn't there then; its answer isn't for
/// the AI tool, which had one.
async fn hello_again<S: AsyncRead + AsyncWrite + Unpin>(mut app: S, session: &RefCell<Session>, asked: &[u8]) -> Result<S, Hello> {
    if head(asked).is_some_and(|h| h.method.as_deref() == Some("initialize")) {
        return Ok(app);
    }
    let (hello, ready, agreed) = {
        let s = session.borrow();
        (s.hello.clone(), s.ready.clone(), s.protocol.clone())
    };
    let Some((id, hello)) = hello else { return Ok(app) };
    let failed = |_| Hello::Ended;
    app.write_all(&hello).await.map_err(failed)?;
    app.flush().await.map_err(failed)?;
    // Byte by byte, not buffered: what comes after this answer is for the AI tool.
    let mut got = Vec::new();
    loop {
        got.clear();
        while !got.ends_with(b"\n") {
            let mut b = [0u8];
            if tokio::io::AsyncReadExt::read(&mut app, &mut b).await.map_err(failed)? == 0 {
                return Err(Hello::Ended);
            }
            got.push(b[0]);
        }
        if head(&got).is_some_and(|h| h.method.is_none() && h.id.as_ref() == Some(&id)) {
            break;
        }
    }
    let now = protocol(&got).ok_or_else(|| Hello::Said(no_answer()))?;
    if agreed.is_some_and(|a| a != now) {
        return Err(Hello::Said(another_protocol()));
    }
    if let Some(ready) = ready {
        app.write_all(&ready).await.map_err(failed)?;
        app.flush().await.map_err(failed)?;
    }
    Ok(app)
}

/// `request` is taken when it is about to be written, not before: one that is still there afterwards
/// was never given to this app.
async fn connected<S: AsyncRead + AsyncWrite + Unpin>(
    client: &mut (impl AsyncBufRead + Unpin),
    pending: &mut Vec<u8>,
    out: &mut (impl AsyncWrite + Unpin),
    app: S,
    request: &mut Option<Vec<u8>>,
    session: &RefCell<Session>,
) -> End {
    let (from_app, mut to_app) = tokio::io::split(app);
    let made_here = tokio::sync::Notify::new();
    let up = async {
        loop {
            let one = match request.take() {
                Some(l) => l,
                None if line(client, pending).await => std::mem::take(pending),
                None => {
                    let _ = to_app.shutdown().await;
                    return End::Client;
                }
            };
            if session.borrow().status_offered {
                if let Some(id) = is_status_call(&one) {
                    session.borrow_mut().here.push(tool_says(&id, false, &connected_now()));
                    made_here.notify_one();
                    continue;
                }
            }
            session.borrow_mut().sent(&one);
            if to_app.write_all(&one).await.is_err() || to_app.flush().await.is_err() {
                return End::App;
            }
        }
    };
    // False: the AI tool doesn't read any more.
    let down = async {
        let mut from_app = BufReader::with_capacity(64 * 1024, from_app);
        let mut buf = Vec::new();
        loop {
            let more = tokio::select! {
                biased;
                _ = made_here.notified() => {
                    let made = std::mem::take(&mut session.borrow_mut().here).concat();
                    if out.write_all(&made).await.is_err() || out.flush().await.is_err() {
                        return false;
                    }
                    continue;
                }
                more = line(&mut from_app, &mut buf) => more,
            };
            if !more {
                return true;
            }
            session.borrow_mut().answered(&buf);
            if out.write_all(&buf).await.is_err() || out.flush().await.is_err() {
                return false;
            }
            buf.clear();
        }
    };
    tokio::pin!(up, down);
    let end = tokio::select! {
        // First whether the app is still there: a request that comes when it isn't any more is for
        // the next one, not something of which nobody knows whether it was done.
        biased;
        reading = &mut down => return if reading { End::App } else { End::Client },
        end = &mut up => end,
    };
    // What the app still has to say. When it is gone that is what lies in the pipe.
    let wait = if matches!(end, End::App) { Some(Duration::from_secs(2)) } else { LAST_ANSWERS };
    let reading = match wait {
        Some(d) => tokio::time::timeout(d, down).await.unwrap_or(true),
        None => down.await,
    };
    if reading { end } else { End::Client }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use std::collections::VecDeque;

    use tokio::io::{duplex, DuplexStream, ReadHalf, WriteHalf};

    use super::*;

    struct End2 {
        read: BufReader<ReadHalf<DuplexStream>>,
        write: WriteHalf<DuplexStream>,
    }

    impl End2 {
        fn new(s: DuplexStream) -> Self {
            let (r, w) = tokio::io::split(s);
            Self { read: BufReader::new(r), write: w }
        }

        async fn say(&mut self, v: Value) {
            self.write.write_all(format!("{v}\n").as_bytes()).await.unwrap();
        }

        async fn hear(&mut self) -> Value {
            let mut b = Vec::new();
            tokio::time::timeout(Duration::from_secs(5), self.read.read_until(b'\n', &mut b)).await.expect("nothing came").unwrap();
            serde_json::from_slice(&b).unwrap_or_else(|_| panic!("{:?}", String::from_utf8_lossy(&b)))
        }
    }

    /// A small server as `shim::alone` (that one is tested with the real `--mcp`, tests/agent.rs).
    fn small(why: Arc<Mutex<String>>) -> DuplexStream {
        let (ours, theirs) = duplex(4096);
        crate::i18n::spawn(async move {
            let mut s = End2::new(theirs);
            loop {
                let mut b = Vec::new();
                if s.read.read_until(b'\n', &mut b).await.unwrap() == 0 {
                    return;
                }
                let v: Value = serde_json::from_slice(&b).unwrap();
                match v["method"].as_str().unwrap() {
                    "initialize" => s.say(agreed(v["id"].as_u64().unwrap(), "P")).await,
                    "notifications/initialized" => {}
                    _ => s.say(json!({ "jsonrpc": "2.0", "id": v["id"], "result": { "here": why.lock().unwrap().clone() } })).await,
                }
            }
        });
        ours
    }

    /// Runs the relay with `apps` as what each connecting finds, next to `test`.
    async fn with<F: Future<Output = ()>>(apps: Vec<Result<DuplexStream, String>>, test: impl FnOnce(End2) -> F) {
        let (tool, ours) = duplex(1 << 16);
        let (input, output) = tokio::io::split(ours);
        let mut apps: VecDeque<_> = apps.into();
        let first = apps.pop_front().unwrap();
        let relay = run(input, output, first, move |_| std::future::ready(apps.pop_front().unwrap_or(Err("nobody".into()))), small);
        let both = async { tokio::join!(relay, test(End2::new(tool))) };
        tokio::time::timeout(Duration::from_secs(20), both).await.expect("the relay doesn't end");
    }

    fn init(id: u64) -> Value {
        json!({ "jsonrpc": "2.0", "id": id, "method": "initialize", "params": { "clientInfo": { "name": "Tool" }, "protocolVersion": "P" } })
    }
    fn inited() -> Value {
        json!({ "jsonrpc": "2.0", "method": "notifications/initialized" })
    }
    fn agreed(id: u64, version: &str) -> Value {
        json!({ "jsonrpc": "2.0", "id": id, "result": { "protocolVersion": version } })
    }
    fn call(id: u64) -> Value {
        json!({ "jsonrpc": "2.0", "id": id, "method": "tools/call", "params": { "name": "query" } })
    }
    fn done(id: u64) -> Value {
        json!({ "jsonrpc": "2.0", "id": id, "result": { "content": [] } })
    }

    async fn start(tool: &mut End2, app: &mut End2) {
        tool.say(init(0)).await;
        assert_eq!(app.hear().await, init(0));
        app.say(agreed(0, "P")).await;
        assert_eq!(tool.hear().await, agreed(0, "P"));
        tool.say(inited()).await;
        assert_eq!(app.hear().await, inited());
    }

    /// 补 5: the app is replaced under a running AI tool; the tool goes on.
    #[tokio::test]
    async fn goes_on_with_the_next_app() {
        let (a, a_app) = duplex(4096);
        let (b, b_app) = duplex(4096);
        with(vec![Ok(a), Ok(b)], |mut tool| async move {
            let (mut old, mut new) = (End2::new(a_app), End2::new(b_app));
            start(&mut tool, &mut old).await;
            tool.say(call(1)).await;
            assert_eq!(old.hear().await, call(1));
            old.say(done(1)).await;
            assert_eq!(tool.hear().await, done(1));
            // One is under way when the app quits: answered, not sent again.
            tool.say(call(2)).await;
            assert_eq!(old.hear().await, call(2));
            drop(old);
            let v = tool.hear().await;
            assert_eq!((&v["id"], &v["result"]["isError"]), (&json!(2), &json!(true)));
            let why = v["result"]["content"][0]["text"].as_str().unwrap();
            assert!(why.contains("做完没有，不知道") && why.contains("isn’t known"), "{why}");

            tool.say(call(3)).await;
            assert_eq!(new.hear().await, init(0));
            new.say(agreed(0, "P")).await;
            assert_eq!(new.hear().await, inited());
            assert_eq!(new.hear().await, call(3));
            new.say(done(3)).await;
            // The second answer to `initialize` stays here; the tools may be others.
            assert_eq!(tool.hear().await["method"], json!("notifications/tools/list_changed"));
            assert_eq!(tool.hear().await, done(3));
        })
        .await;
    }

    #[tokio::test]
    async fn says_why_when_nobody_is_there_and_tries_again_with_the_next_request() {
        let (a, a_app) = duplex(4096);
        let (b, b_app) = duplex(4096);
        with(vec![Ok(a), Err("请打开".into()), Ok(b)], |mut tool| async move {
            let (mut old, mut new) = (End2::new(a_app), End2::new(b_app));
            start(&mut tool, &mut old).await;
            drop(old);
            tool.say(json!({ "jsonrpc": "2.0", "id": "x", "method": "tools/list" })).await;
            let v = tool.hear().await;
            assert_eq!((&v["id"], &v["error"]["message"]), (&json!("x"), &json!("请打开")));
            // A ping isn't about the app; a notification has nobody to go to.
            tool.say(json!({ "jsonrpc": "2.0", "method": "notifications/cancelled" })).await;
            tool.say(json!({ "jsonrpc": "2.0", "id": 7, "method": "ping" })).await;
            assert_eq!(tool.hear().await, json!({ "jsonrpc": "2.0", "id": 7, "result": {} }));
            tool.say(call(8)).await;
            assert_eq!(new.hear().await, init(0));
            new.say(agreed(0, "P")).await;
            assert_eq!(new.hear().await, inited());
            assert_eq!(new.hear().await, call(8));
            new.say(done(8)).await;
            tool.hear().await;
            assert_eq!(tool.hear().await, done(8));
        })
        .await;
    }

    /// It had quit before the request came: that one was never sent, and never lost.
    #[tokio::test]
    async fn what_comes_after_it_quit_goes_to_the_next_one() {
        for _ in 0..50 {
            let (a, a_app) = duplex(4096);
            let (b, b_app) = duplex(4096);
            with(vec![Ok(a), Ok(b)], |mut tool| async move {
                let (mut old, mut new) = (End2::new(a_app), End2::new(b_app));
                start(&mut tool, &mut old).await;
                drop(old);
                tool.say(call(5)).await;
                assert_eq!(new.hear().await, init(0));
                new.say(agreed(0, "P")).await;
                assert_eq!(new.hear().await, inited());
                assert_eq!(new.hear().await, call(5));
                new.say(done(5)).await;
                tool.hear().await;
                assert_eq!(tool.hear().await, done(5));
            })
            .await;
        }
    }

    /// The next app shakes hands and ends. The request that made the connection was never
    /// given to it, so it goes to the one after that. (Without `initialized` the handshake is over
    /// with its answer, and the end is only seen afterwards.)
    #[tokio::test]
    async fn a_request_is_not_lost_with_an_app_that_ends_at_once() {
        for ready in [true, false] {
            let (a, a_app) = duplex(4096);
            let (b, b_app) = duplex(4096);
            let (c, c_app) = duplex(4096);
            with(vec![Ok(a), Ok(b), Ok(c)], |mut tool| async move {
                let (mut old, mut short, mut new) = (End2::new(a_app), End2::new(b_app), End2::new(c_app));
                if ready {
                    start(&mut tool, &mut old).await;
                } else {
                    tool.say(init(0)).await;
                    assert_eq!(old.hear().await, init(0));
                    old.say(agreed(0, "P")).await;
                    tool.hear().await;
                }
                drop(old);
                tool.say(call(5)).await;
                assert_eq!(short.hear().await, init(0));
                short.say(agreed(0, "P")).await;
                drop(short);
                assert_eq!(new.hear().await, init(0));
                new.say(agreed(0, "P")).await;
                if ready {
                    assert_eq!(new.hear().await, inited());
                }
                assert_eq!(new.hear().await, call(5));
                new.say(done(5)).await;
                loop {
                    let v = tool.hear().await;
                    if v["id"] == 5 {
                        assert_eq!(v, done(5));
                        break;
                    }
                }
            })
            .await;
        }
    }

    /// One app after the other that ends during the first words: said after a few, not for ever.
    #[tokio::test]
    async fn apps_that_all_end_at_once_are_said() {
        let (a, a_app) = duplex(4096);
        let mut apps = vec![Ok(a)];
        apps.extend((0..20).map(|_| Ok(duplex(4096).0)));
        with(apps, |mut tool| async move {
            let mut old = End2::new(a_app);
            start(&mut tool, &mut old).await;
            drop(old);
            tool.say(call(1)).await;
            let v = tool.hear().await;
            assert_eq!((&v["id"], &v["result"]["isError"]), (&json!(1), &json!(true)));
            assert!(v["result"]["content"][0]["text"].as_str().unwrap().contains("没有交给它"), "{v}");
        })
        .await;
    }

    /// Several requests sent together while there is no app are answered together, not each
    /// after a wait of its own; and an app that is there by then is found all the same.
    #[tokio::test]
    async fn requests_sent_together_wait_once() {
        let (a, a_app) = duplex(4096);
        let (b, b_app) = duplex(4096);
        let (tool, ours) = duplex(1 << 16);
        let (input, output) = tokio::io::split(ours);
        let asked = Arc::new(Mutex::new(Vec::new()));
        let mut next = Some(b);
        let relay = run(input, output, Ok(a), |wait| {
            let mut log = asked.lock().unwrap();
            log.push(wait);
            let r = if log.len() == 7 { Ok(next.take().unwrap()) } else { Err("nobody".to_owned()) };
            async move {
                if wait {
                    tokio::time::sleep(Duration::from_millis(400)).await;
                }
                r
            }
        }, small);
        let test = async {
            let (mut tool, mut old, mut new) = (End2::new(tool), End2::new(a_app), End2::new(b_app));
            start(&mut tool, &mut old).await;
            drop(old);
            let began = Instant::now();
            for id in 1..=5 {
                tool.say(call(id)).await;
            }
            for id in 1..=5 {
                assert_eq!(tool.hear().await["id"], json!(id));
            }
            assert!(began.elapsed() < Duration::from_millis(1100), "{:?}", began.elapsed());
            assert_eq!(*asked.lock().unwrap(), [true, false, false, false, false]);
            // A while later one waits again.
            tokio::time::sleep(FRESH).await;
            tool.say(call(6)).await;
            assert_eq!(tool.hear().await["id"], json!(6));
            tool.say(call(7)).await;
            assert_eq!(new.hear().await, init(0));
            new.say(agreed(0, "P")).await;
            assert_eq!(new.hear().await, inited());
            assert_eq!(new.hear().await, call(7));
            assert_eq!(*asked.lock().unwrap(), [true, false, false, false, false, true, false]);
        };
        tokio::select! { _ = relay => panic!("ended"), _ = test => {} }
    }

    /// Nobody was there when the AI tool started. It is served all the same, every
    /// request looks again, and once the app is there everything is its.
    #[tokio::test]
    async fn starts_without_an_app_and_goes_on_with_one() {
        let (b, b_app) = duplex(4096);
        let nobody = |s: &str| Err(s.to_owned());
        with(vec![nobody("正在更新"), nobody("正在更新"), nobody("总开关没开"), Ok(b)], |mut tool| async move {
            tool.say(init(0)).await;
            assert_eq!(tool.hear().await, agreed(0, "P"));
            tool.say(inited()).await;
            // The reason of now, not the first one for ever.
            tool.say(json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" })).await;
            assert_eq!(tool.hear().await["result"]["here"], json!("总开关没开"));
            let status = json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": { "name": STATUS_TOOL } });
            tool.say(status).await;
            let mut app = End2::new(b_app);
            // The app hears the AI tool's own first words, as if it had been there.
            assert_eq!(app.hear().await, init(0));
            app.say(agreed(0, "P")).await;
            assert_eq!(app.hear().await, inited());
            assert_eq!(tool.hear().await["method"], json!("notifications/tools/list_changed"));
            // The question whether it is there isn't one it knows.
            let v = tool.hear().await;
            assert_eq!((&v["id"], &v["result"]["isError"]), (&json!(2), &json!(false)));
            assert!(v["result"]["content"][0]["text"].as_str().unwrap().contains("现在连上了"), "{v}");
            tool.say(call(3)).await;
            assert_eq!(app.hear().await, call(3));
            app.say(done(3)).await;
            assert_eq!(tool.hear().await, done(3));
            // From here on as with any app that quits: its tools stay known.
            drop(app);
            tool.say(json!({ "jsonrpc": "2.0", "id": 4, "method": "tools/list" })).await;
            assert_eq!(tool.hear().await["error"]["message"], json!("nobody"));
        })
        .await;
    }

    #[tokio::test]
    async fn an_app_that_speaks_another_protocol_is_said() {
        let (a, a_app) = duplex(4096);
        let (b, b_app) = duplex(4096);
        with(vec![Ok(a), Ok(b)], |mut tool| async move {
            let (mut old, mut new) = (End2::new(a_app), End2::new(b_app));
            start(&mut tool, &mut old).await;
            drop(old);
            tool.say(call(1)).await;
            assert_eq!(new.hear().await, init(0));
            new.say(agreed(0, "Q")).await;
            let v = tool.hear().await;
            let why = v["result"]["content"][0]["text"].as_str().unwrap();
            assert!(why.contains("重启这个 AI 工具") && why.contains("Restart this AI tool"), "{why}");
        })
        .await;
    }

    /// As before: the answers on their way arrive after the AI tool closed its side.
    #[tokio::test]
    async fn the_last_answers_arrive() {
        let (tool, ours) = duplex(1 << 16);
        let (app, theirs) = duplex(4096);
        // The AI tool's stdin ends; its stdout stays.
        let (mut to_stdin, stdin) = duplex(4096);
        let (_, stdout) = tokio::io::split(ours);
        let relay = run(stdin, stdout, Ok(app), |_| std::future::ready(Err::<DuplexStream, _>(String::new())), small);
        let test = async {
            let mut app = End2::new(theirs);
            to_stdin.write_all(format!("{}\n", call(1)).as_bytes()).await.unwrap();
            assert_eq!(app.hear().await, call(1));
            drop(to_stdin);
            tokio::time::sleep(Duration::from_millis(50)).await;
            // Large, over the pipe's size, and not JSON this reads.
            app.write.write_all(format!("{}\n", "x".repeat(20_000)).as_bytes()).await.unwrap();
            app.say(done(1)).await;
            drop(app);
        };
        tokio::time::timeout(Duration::from_secs(10), async { tokio::join!(relay, test) }).await.unwrap();
        let mut tool = End2::new(tool);
        let mut b = Vec::new();
        tool.read.read_until(b'\n', &mut b).await.unwrap();
        assert_eq!(b.len(), 20_001);
        assert_eq!(tool.hear().await, done(1));
    }
}
