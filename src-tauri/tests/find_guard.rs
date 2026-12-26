//! Find talks to Redis and MongoDB only through its list of reads
//! (`find::guard`); anything else is refused before it is sent.
//!
//! - Redis (`TEST_REDIS_OWN_URL`, a server of this test's own: `MONITOR` sees every command
//!   on it): find searches keys of every type; `MONITOR` shows that after signing in its
//!   connection sent only commands on the list. Then writes, a console `FLUSHDB` / `EVAL`, a
//!   key export and import are tried on find's own connection: each is refused, `MONITOR`
//!   never sees them, and the keys are as they were.
//! - Redis cluster (`TEST_REDIS_CLUSTER`): the same refusals on every node; keys of this test
//!   only (no `MONITOR`, no flush on a shared cluster).
//! - MongoDB (`TEST_MONGO_URL`): in a database of its own with the profiler on, find's
//!   commands are only `listCollections`, `find`, `aggregate` (a count) and the cursors'
//!   `getMore` / `killCursors`; inserting, updating, deleting, dropping, `$out`, `$merge` and
//!   `$where` through the guard are refused and the profiler never sees them.
//!
//! Without a variable the test prints `SKIPPED <test>: <variable> not set`.
#![allow(clippy::disallowed_methods)]

#[path = "backup_common/mod.rs"]
mod backup_common;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use backup_common::{config, short, skipped, Env};
use db_client_lib::drivers::keyvalue::{KvBytes, Resp, ScanRequest, WriteOp};
use db_client_lib::drivers::redis::dump::{Body, DumpMode, KeyRecord};
use db_client_lib::drivers::redis::NOT_ALLOWED;
use db_client_lib::drivers::{DbKind, KeyValueConnection};
use db_client_lib::find::{self, guard, Event, Hit, HitKind, Kind, Mode, Request};
use db_client_lib::store::config::{RedisMode, RedisTopology};
use futures_util::{FutureExt, StreamExt};

fn var(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

fn req(conn_id: &str, database: Option<&str>, value: &str, mode: Mode, cs: bool) -> Request {
    Request {
        conn_id: conn_id.to_owned(),
        database: database.map(str::to_owned),
        schema: None,
        value: value.to_owned(),
        mode,
        case_sensitive: cs,
        only: String::new(),
        skip: String::new(),
        kinds: vec![Kind::Text, Kind::Number, Kind::Date, Kind::Id, Kind::Json],
    }
}

/// Hits of one search; panics on an error or a part left unsearched.
async fn search(env: &Env, r: Request) -> Vec<Hit> {
    let events = Arc::new(Mutex::new(Vec::new()));
    let ev = events.clone();
    let emit = move |e: Event| ev.lock().unwrap().push(e);
    find::run(&env.state, r, &AtomicBool::new(false), &emit).await;
    let mut hits = Vec::new();
    for e in std::mem::take(&mut *events.lock().unwrap()) {
        match e {
            Event::Done { hits: h, unsearched, table, .. } => {
                assert!(unsearched.is_none(), "{table}: {unsearched:?}");
                hits.extend(h);
            }
            Event::End { error, .. } => assert!(error.is_none(), "{:?}", error.map(|e| (e.code, e.message))),
            _ => {}
        }
    }
    hits
}

async fn with_cleanup<F, C>(body: F, cleanup: C)
where
    F: std::future::Future<Output = ()>,
    C: std::future::Future<Output = ()>,
{
    let result = std::panic::AssertUnwindSafe(body).catch_unwind().await;
    cleanup.await;
    if let Err(p) = result {
        std::panic::resume_unwind(p);
    }
}

fn refused<T: std::fmt::Debug>(what: &str, r: Result<T, db_client_lib::error::DbError>) {
    match r {
        Err(e) => assert_eq!(e.code.as_deref(), Some(NOT_ALLOWED), "{what}: {e:?}"),
        Ok(v) => panic!("{what} wasn't refused: {v:?}"),
    }
}

/// A console line: refused as an error, or answered with the refusal as an error reply.
async fn console_refused(kv: &Arc<dyn KeyValueConnection>, db: u32, line: &str) {
    match kv.command(db, line).await {
        Err(e) => assert_eq!(e.code.as_deref(), Some(NOT_ALLOWED), "{line}: {e:?}"),
        Ok(r) => match &r.reply {
            Resp::Error { v } => assert!(v.contains(NOT_ALLOWED), "{line}: {v}"),
            other => panic!("{line} wasn't refused: {other:?}"),
        },
    }
}

fn kb(s: &str) -> KvBytes {
    KvBytes::Text(s.to_owned())
}

// ---- Redis: MONITOR ----------------------------------------------------------------------

/// The arguments of one `MONITOR` line: `1700000000.1 [15 127.0.0.1:5000] "SCAN" "0" …`,
/// with the client's address.
fn monitor_line(line: &str) -> Option<(String, Vec<Vec<u8>>)> {
    let open = line.find('[')?;
    let close = open + line.get(open..)?.find(']')?;
    let client = line.get(open + 1..close)?.split(' ').nth(1)?.to_owned();
    let mut args = Vec::new();
    let mut cur: Option<Vec<u8>> = None;
    let mut it = line.get(close + 1..)?.bytes().peekable();
    while let Some(b) = it.next() {
        match (&mut cur, b) {
            (None, b'"') => cur = Some(Vec::new()),
            (None, _) => {}
            (Some(a), b'"') => {
                args.push(std::mem::take(a));
                cur = None;
            }
            (Some(a), b'\\') => match it.next() {
                Some(b'x') => {
                    let h: Vec<u8> = it.by_ref().take(2).collect();
                    a.push(u8::from_str_radix(std::str::from_utf8(&h).ok()?, 16).ok()?);
                }
                Some(b'n') => a.push(b'\n'),
                Some(b'r') => a.push(b'\r'),
                Some(b't') => a.push(b'\t'),
                Some(c) => a.push(c),
                None => return None,
            },
            (Some(a), c) => a.push(c),
        }
    }
    Some((client, args))
}

/// Commands a new connection of the app sends while signing in, before find restricts it.
const SETUP: &[&str] = &["HELLO", "AUTH", "CLIENT", "INFO", "CONFIG", "SELECT", "PING", "COMMAND"];

fn upper(b: &[u8]) -> String {
    String::from_utf8_lossy(b).to_ascii_uppercase()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn redis_find_sends_only_its_reads() {
    use redis::AsyncCommands;
    let Some(url) = var("TEST_REDIS_OWN_URL") else {
        return skipped("redis_find_sends_only_its_reads", "TEST_REDIS_OWN_URL not set");
    };
    use redis::IntoConnectionInfo;
    let info = url.as_str().into_connection_info().unwrap();
    let redis::ConnectionAddr::Tcp(host, port) = info.addr().clone() else { panic!("plain TCP expected") };
    let db = info.redis_settings().db() as u32;
    let client = redis::Client::open(url.as_str()).unwrap();
    let mut c = client.get_multiplexed_async_connection().await.unwrap();
    let p = format!("v117_guard:{}:", short());
    let names: Vec<String> = ["城市🏙", "长串🧵", "散列", "列表", "集合", "有序", "流🌊"].iter().map(|n| format!("{p}{n}")).collect();
    let env = Env::new();
    let keys = names.clone();
    with_cleanup(
        async {
            let k = |i: usize| names[i].clone();
            let _: () = c.set(k(0), "深圳").await.unwrap();
            // Longer than find reads of a string: `GETRANGE`.
            let long = format!("深圳{}", "x".repeat(200 * 1024));
            let _: () = c.set(k(1), long).await.unwrap();
            let _: () = c.hset(k(2), "city", "深圳").await.unwrap();
            let _: () = c.rpush(k(3), "深圳").await.unwrap();
            let _: () = c.sadd(k(4), "深圳").await.unwrap();
            let _: () = c.zadd(k(5), "深圳", 1).await.unwrap();
            let _: String = redis::cmd("XADD").arg(k(6)).arg("*").arg("f").arg("深圳").query_async(&mut c).await.unwrap();
            let before: u64 = redis::cmd("DBSIZE").query_async(&mut c).await.unwrap();
            let mut cfg = config(DbKind::Redis);
            cfg.host = Some(host.clone());
            cfg.port = Some(port);
            let id = env.add(cfg, info.redis_settings().password().map(str::to_owned)).await;
            let dbs = db.to_string();
            let d = Some(dbs.as_str());

            let mut monitor = client.get_async_monitor().await.unwrap();
            let lines = Arc::new(Mutex::new(Vec::<String>::new()));
            let sink = lines.clone();
            let watching = tokio::spawn(async move {
                let mut stream = monitor.on_message::<String>();
                while let Some(l) = stream.next().await {
                    sink.lock().unwrap().push(l);
                }
            });
            tokio::time::sleep(Duration::from_millis(200)).await;

            // Every value type, names, an exact name with case (one `TYPE`).
            let hits = search(&env, req(&id, d, "深圳", Mode::Contains, false)).await;
            for n in &names {
                assert!(hits.iter().any(|h| h.kind == HitKind::KeyValue && &h.table == n), "{n}: {hits:?}");
            }
            let hits = search(&env, req(&id, d, "城市", Mode::Contains, false)).await;
            assert!(hits.iter().any(|h| h.kind == HitKind::KeyName && h.table == names[0]), "{hits:?}");
            let hits = search(&env, req(&id, d, &names[6], Mode::Exact, true)).await;
            assert!(hits.iter().any(|h| h.kind == HitKind::KeyName && h.table == names[6]), "{hits:?}");

            // Find's own connection: reads work, anything else is refused before it is sent.
            let (conn, kv) = find::redis::open(&env.state, &id).await.unwrap();
            let page = kv.scan(&ScanRequest { db, pattern: Some(format!("{p}*")), cursor: None, count: 100 }).await.unwrap();
            assert_eq!(page.keys.len(), names.len());
            refused("SET", kv.write(db, &WriteOp::SetString { key: kb(&names[0]), value: kb("hunter2"), keep_ttl: false }).await);
            refused("UNLINK", kv.write(db, &WriteOp::Delete { keys: vec![kb(&names[1])] }).await);
            refused("EXPIRE", kv.write(db, &WriteOp::Expire { key: kb(&names[2]), seconds: Some(1) }).await);
            console_refused(&kv, db, "FLUSHDB").await;
            console_refused(&kv, db, &format!("DEL {}", names[3])).await;
            console_refused(&kv, db, "EVAL \"return 1\" 0").await;
            refused("DUMP", kv.dump_keys(db, &[names[4].as_bytes().to_vec()], DumpMode::Dump).await);
            let rec = KeyRecord { key: format!("{p}新🆕").into_bytes(), key_type: "string".into(), ttl_ms: -1, body: Body::String(b"x".to_vec()) };
            match kv.restore_keys(db, &[rec], true).await {
                Err(e) => assert_eq!(e.code.as_deref(), Some(NOT_ALLOWED), "{e:?}"),
                Ok(o) => assert!(o.iter().all(|o| matches!(o, db_client_lib::drivers::redis::dump::Outcome::Failed(_))), "{o:?}"),
            }
            assert!(kv.redis_conn().is_none(), "the raw connection would get around the check");
            let _ = conn.base().close().await;

            tokio::time::sleep(Duration::from_millis(300)).await;
            watching.abort();
            let lines = std::mem::take(&mut *lines.lock().unwrap());

            // By client: after signing in, only commands on the list.
            let mut by_client: BTreeMap<String, Vec<Vec<Vec<u8>>>> = BTreeMap::new();
            for l in &lines {
                if let Some((client, args)) = monitor_line(l) {
                    by_client.entry(client).or_default().push(args);
                }
            }
            assert!(by_client.len() >= 4, "one connection per search and the last one: {}", by_client.len());
            let mut seen = BTreeSet::new();
            let mut checked = 0;
            for (client, cmds) in &by_client {
                let start = cmds.iter().position(|a| !SETUP.contains(&upper(a.first().map(Vec::as_slice).unwrap_or_default()).as_str())).unwrap_or(cmds.len());
                for a in cmds.iter().skip(start) {
                    let refs: Vec<&[u8]> = a.iter().map(Vec::as_slice).collect();
                    let name = upper(refs.first().copied().unwrap_or_default());
                    assert!(guard::redis_allowed(&refs).is_ok(), "{client} sent {name} after signing in");
                    seen.insert(name);
                    checked += 1;
                }
            }
            for name in ["SCAN", "TYPE", "GETRANGE", "HSCAN", "LRANGE", "SSCAN", "ZRANGE", "XRANGE"] {
                assert!(seen.contains(name), "{name} not seen: {seen:?}");
            }
            // The refused ones never reached the server.
            for args in by_client.values().flatten() {
                let name = upper(args.first().map(Vec::as_slice).unwrap_or_default());
                let sub = args.get(1).map(|s| upper(s)).unwrap_or_default();
                assert!(!["SET", "UNLINK", "EXPIRE", "FLUSHDB", "DEL", "EVAL", "DUMP", "RESTORE"].contains(&name.as_str()), "{name} reached the server");
                assert!(!(name == "CONFIG" && sub == "SET"), "CONFIG SET reached the server");
            }
            println!("RESULT redis: {checked} commands after signing in, all on the list: {seen:?}");

            // Nothing written.
            let after: u64 = redis::cmd("DBSIZE").query_async(&mut c).await.unwrap();
            assert_eq!(after, before);
            let v: String = c.get(&names[0]).await.unwrap();
            assert_eq!(v, "深圳");
            let ttl: i64 = c.ttl(&names[2]).await.unwrap();
            assert_eq!(ttl, -1);
        },
        async {
            let mut c = client.get_multiplexed_async_connection().await.unwrap();
            let _: Result<(), _> = c.del(&keys[..]).await;
            let _: Result<(), _> = c.del(format!("{p}新🆕")).await;
        },
    )
    .await;
}

// ---- Redis cluster -----------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn redis_cluster_find_connection_refuses_writes() {
    use redis::IntoConnectionInfo;
    let Some(url) = var("TEST_REDIS_CLUSTER") else {
        return skipped("redis_cluster_find_connection_refuses_writes", "TEST_REDIS_CLUSTER not set");
    };
    let info = url.as_str().into_connection_info().unwrap();
    let redis::ConnectionAddr::Tcp(host, port) = info.addr().clone() else { panic!("plain TCP expected") };
    let mut cfg = config(DbKind::Redis);
    cfg.user = info.redis_settings().username().map(str::to_owned);
    cfg.redis = Some(RedisTopology { mode: RedisMode::Cluster, nodes: vec![format!("{host}:{port}")], master_name: None });
    let env = Env::new();
    let id = env.add(cfg, info.redis_settings().password().map(str::to_owned)).await;
    let p = format!("v117_guard:{}:", short());
    // Keys in different slots, so on different masters.
    let names: Vec<String> = (0..12).map(|i| format!("{p}键{i}🔑")).collect();
    let plain = env.state.open_dedicated(&id, None).await.unwrap();
    let all = plain.key_value().unwrap().clone();
    let keys = names.clone();
    let cleanup_kv = all.clone();
    with_cleanup(
        async {
            for n in &names {
                all.write(0, &WriteOp::SetString { key: kb(n), value: kb("广州"), keep_ttl: false }).await.unwrap();
            }
            let hits = search(&env, req(&id, None, "广州", Mode::Exact, false)).await;
            for n in &names {
                assert!(hits.iter().any(|h| h.kind == HitKind::KeyValue && &h.table == n), "{n}: {hits:?}");
            }
            let (conn, kv) = find::redis::open(&env.state, &id).await.unwrap();
            for n in &names {
                assert!(kv.key_info(0, &kb(n)).await.is_ok(), "{n}");
                refused("SET", kv.write(0, &WriteOp::SetString { key: kb(n), value: kb("hunter2"), keep_ttl: false }).await);
                refused("UNLINK", kv.write(0, &WriteOp::Delete { keys: vec![kb(n)] }).await);
            }
            console_refused(&kv, 0, &format!("SET {} x", names[0])).await;
            console_refused(&kv, 0, &format!("DEL {}", names[1])).await;
            assert!(kv.redis_conn().is_none());
            let _ = conn.base().close().await;
            for n in &names {
                let info = all.key_info(0, &kb(n)).await.unwrap();
                assert_eq!(info.key_type, "string", "{n}");
                let page = all.read(0, &kb(n), &db_client_lib::drivers::keyvalue::ReadRequest::String { max_bytes: None }).await.unwrap();
                let db_client_lib::drivers::keyvalue::ValuePage::String { value, .. } = page else { panic!("{n}") };
                assert_eq!(value, kb("广州"), "{n}");
            }
        },
        async {
            let _ = cleanup_kv.write(0, &WriteOp::Delete { keys: keys.iter().map(|n| kb(n)).collect() }).await;
            for n in &keys {
                let _ = cleanup_kv.write(0, &WriteOp::Delete { keys: vec![kb(n)] }).await;
            }
        },
    )
    .await;
    let _ = plain.base().close().await;
}

// ---- MongoDB -----------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mongo_find_runs_only_its_commands() {
    use futures_util::TryStreamExt;
    use mongodb::bson::{doc, Bson, Document};
    let Some(url) = var("TEST_MONGO_URL") else {
        return skipped("mongo_find_runs_only_its_commands", "TEST_MONGO_URL not set");
    };
    let (uri, password) = db_client_lib::drivers::mongodb::split_uri_password(&url);
    let dbname = format!("v117_guard_{}", short());
    let client = mongodb::Client::with_uri_str(&url).await.unwrap();
    let db = client.database(&dbname);
    let env = Env::new();
    with_cleanup(
        async {
            let c = db.collection::<Document>("客户🔑");
            c.insert_many(vec![doc! { "name": "张三", "city": "深圳", "n": 42 }, doc! { "name": "李四", "addr": { "city": "深圳市" } }]).await.unwrap();
            let big = db.collection::<Document>("big");
            big.insert_many((0..300).map(|i| doc! { "i": i, "s": format!("v{i}") }).collect::<Vec<_>>()).await.unwrap();
            db.run_command(doc! { "profile": 2 }).await.unwrap();

            let mut cfg = config(DbKind::Mongodb);
            cfg.uri = Some(uri.clone());
            cfg.database = Some(dbname.clone());
            let id = env.add(cfg, password.clone()).await;
            let d = Some(dbname.as_str());
            let hits = search(&env, req(&id, d, "深圳", Mode::Contains, false)).await;
            assert!(hits.iter().any(|h| h.table == "客户🔑" && h.column == "city"), "{hits:?}");
            assert!(hits.iter().any(|h| h.table == "客户🔑" && h.column == "addr.city"), "{hits:?}");
            let hits = search(&env, req(&id, d, "42", Mode::Exact, false)).await;
            assert!(hits.iter().any(|h| h.table == "客户🔑" && h.column == "n" && h.count == 1), "{hits:?}");

            // Through the guard, anything else is refused before it is sent.
            let tries = [
                doc! { "insert": "客户🔑", "documents": [{ "x": 1 }] },
                doc! { "update": "客户🔑", "updates": [{ "q": {}, "u": { "$set": { "x": 1 } }, "multi": true }] },
                doc! { "delete": "客户🔑", "deletes": [{ "q": {}, "limit": 0 }] },
                doc! { "findAndModify": "客户🔑", "query": {}, "remove": true },
                doc! { "drop": "big" },
                doc! { "aggregate": "big", "pipeline": [{ "$match": {} }, { "$out": "v117_out" }], "cursor": {}, "maxTimeMS": 5000 },
                doc! { "aggregate": "big", "pipeline": [{ "$match": {} }, { "$merge": "v117_merge" }], "cursor": {}, "maxTimeMS": 5000 },
                doc! { "find": "big", "filter": { "$where": "true" }, "limit": 1, "maxTimeMS": 5000 },
            ];
            for t in tries {
                let r = guard::mongo_cursor(&client, &dbname, t.clone(), None, None).await.map(|_| ());
                refused(&t.to_string(), r);
            }
            db.run_command(doc! { "profile": 0 }).await.unwrap();

            // What the server saw from the app (its clients are named "DBCubby …").
            let profile: Vec<Document> = db.collection::<Document>("system.profile").find(doc! {}).await.unwrap().try_collect().await.unwrap();
            let mut seen = BTreeSet::new();
            let mut checked = 0;
            for e in &profile {
                if !e.get_str("appName").is_ok_and(|a| a.starts_with("DBCubby")) {
                    continue;
                }
                let op = e.get_str("op").unwrap_or_default().to_owned();
                let cmd = e.get_document("command").cloned().unwrap_or_default();
                let name = cmd.keys().next().cloned().unwrap_or_default();
                assert!(["find", "aggregate", "listCollections", "getMore", "killCursors"].contains(&name.as_str()), "{op} {name}");
                assert!(!["insert", "update", "remove"].contains(&op.as_str()), "{op}");
                if name == "find" || name == "aggregate" {
                    assert!(matches!(cmd.get("comment"), Some(Bson::String(s)) if s.starts_with("dbcubby-find-")), "{name} without find's comment");
                    assert!(cmd.get("maxTimeMS").is_some(), "{name} without maxTimeMS");
                }
                seen.insert(name);
                checked += 1;
            }
            // (The profiler doesn't record `listCollections`.)
            for name in ["find", "aggregate"] {
                assert!(seen.contains(name), "{name} not seen: {seen:?}");
            }
            println!("RESULT mongo: {checked} commands from the app, all on the list: {seen:?}");

            // Nothing written.
            assert_eq!(c.count_documents(doc! {}).await.unwrap(), 2);
            assert_eq!(c.count_documents(doc! { "x": 1 }).await.unwrap(), 0);
            assert_eq!(big.count_documents(doc! {}).await.unwrap(), 300);
            let names = db.list_collection_names().await.unwrap();
            assert!(!names.iter().any(|n| n == "v117_out" || n == "v117_merge"), "{names:?}");
        },
        async {
            let _ = db.run_command(doc! { "profile": 0 }).await;
            let _ = db.drop().await;
        },
    )
    .await;
}
