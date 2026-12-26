//! Find's samples have a byte limit. Redis keys whose elements are
//! megabytes aren't read (said as too large), a server that won't say a key's size gets only a
//! few items read, and a search reads 64 MiB of values at most; MongoDB documents of megabytes
//! are read one at a time, 8 MiB of a collection at most. Each case runs in a process of its own
//! (a child of this test) so that its peak memory is its own; time and memory are printed.
//!
//! `TEST_REDIS_OWN_URL`: a Redis of the test's own (its database 15 is emptied, whatever database
//! the URL names, and an ACL user `v117_nomem` made); `TEST_MONGO_URL`: a database `v117_find_big_…` of its own, dropped.
//! SKIPPED when unset.
#![allow(clippy::disallowed_methods)]

mod backup_common;

use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use backup_common::{config, mongo_from_env, short, skipped, Env};
use db_client_lib::drivers::DbKind;
use db_client_lib::find::{self, Event, Kind, Mode, Request};

const MIB: usize = 1024 * 1024;

/// Peak memory of this process so far, MiB.
#[cfg(unix)]
fn peak_mib() -> f64 {
    let mut u: libc::rusage = unsafe { std::mem::zeroed() };
    unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut u) };
    // macOS: bytes; Linux: KiB.
    if cfg!(target_os = "macos") { u.ru_maxrss as f64 / MIB as f64 } else { u.ru_maxrss as f64 / 1024.0 }
}

/// Peak memory (the working set's) of this process so far, MiB.
#[cfg(windows)]
fn peak_mib() -> f64 {
    /// PROCESS_MEMORY_COUNTERS: `cb`, `PageFaultCount`, `PeakWorkingSetSize`, then seven sizes.
    #[repr(C)]
    #[derive(Default)]
    struct Counters {
        cb: u32,
        page_faults: u32,
        peak_working_set: usize,
        rest: [usize; 7],
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn GetCurrentProcess() -> isize;
        fn K32GetProcessMemoryInfo(process: isize, counters: *mut Counters, cb: u32) -> i32;
    }
    let mut c = Counters { cb: std::mem::size_of::<Counters>() as u32, ..Default::default() };
    let ok = unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut c, c.cb) };
    assert!(ok != 0, "K32GetProcessMemoryInfo failed");
    c.peak_working_set as f64 / MIB as f64
}

fn req(conn_id: &str, database: Option<&str>) -> Request {
    Request {
        conn_id: conn_id.into(),
        database: database.map(str::to_owned),
        schema: None,
        value: "v117-not-there".into(),
        mode: Mode::Contains,
        case_sensitive: false,
        only: String::new(),
        skip: String::new(),
        kinds: vec![Kind::Text, Kind::Json],
    }
}

/// Runs a search; the `Sampled` event as JSON, and the seconds it took.
async fn search(env: &Env, r: Request) -> (serde_json::Value, f64) {
    let sampled = Arc::new(Mutex::new(serde_json::Value::Null));
    let s = sampled.clone();
    let emit = move |e: Event| {
        if let Event::Sampled { sampled } = &e {
            *s.lock().unwrap() = serde_json::to_value(sampled).unwrap();
        }
    };
    let t = Instant::now();
    find::run(&env.state, r, &AtomicBool::new(false), &emit).await;
    let took = t.elapsed().as_secs_f64();
    let v = sampled.lock().unwrap().clone();
    (v, took)
}

fn redis_url() -> Option<String> {
    std::env::var("TEST_REDIS_OWN_URL").ok().filter(|u| !u.is_empty())
}

/// A connection to database 15 of `url`'s server, whatever database the URL names (written to
/// and emptied is 15, never the URL's own, `0` when it names none).
async fn redis_conn(url: &str) -> redis::aio::MultiplexedConnection {
    let info = redis::IntoConnectionInfo::into_connection_info(url).unwrap();
    let on15 = info.redis_settings().clone().set_db(15);
    let client = redis::Client::open(info.set_redis_settings(on15)).unwrap();
    let mut c = client.get_multiplexed_async_connection().await.unwrap();
    let db: i64 = redis::cmd("CLIENT").arg("INFO").query_async::<String>(&mut c).await.ok().and_then(|i| i.split(' ').find_map(|f| f.strip_prefix("db=")?.parse().ok())).unwrap_or(-1);
    assert_eq!(db, 15, "on database 15");
    c
}

/// Empties database 15 and writes `keys` keys made by `make`.
async fn redis_fill(url: &str, kind: &str) {
    let mut c = redis_conn(url).await;
    redis::cmd("FLUSHDB").query_async::<()>(&mut c).await.unwrap();
    match kind {
        // 4 lists of 100 elements of 1 MiB.
        "big_lists" => {
            for k in 0..4 {
                for i in 0..100u8 {
                    let mut e = vec![b'a'; MIB];
                    e[0] = i;
                    redis::cmd("RPUSH").arg(format!("v117:big:{k}")).arg(e).query_async::<()>(&mut c).await.unwrap();
                }
            }
        }
        // 100 hashes whose 100-field samples are about 0.8 MiB each: under the per-key limit,
        // 64 MiB in all after about 82.
        "many_hashes" => {
            for k in 0..100 {
                let mut cmd = redis::cmd("HSET");
                cmd.arg(format!("v117:h:{k}"));
                for f in 0..100 {
                    cmd.arg(format!("f{f}")).arg(vec![b'b'; 8 * 1024]);
                }
                cmd.query_async::<()>(&mut c).await.unwrap();
            }
        }
        // Lists of small items (1.6 KB) with 10 large ones
        // (8 MiB; `V117_LOPSIDED_MB`) at 25..34 and 5000 small ones after: `MEMORY USAGE` samples
        // only the first few, so the estimate is low and the key is read.
        "lopsided" => {
            let (mb, keys) = lopsided();
            let small = vec![b's'; 1600];
            for k in 0..keys {
                let key = format!("v117:lop:{k}");
                for i in 0..5035 {
                    let e = if (25..35).contains(&i) { vec![b'L'; mb * MIB] } else { small.clone() };
                    redis::cmd("RPUSH").arg(&key).arg(e).query_async::<()>(&mut c).await.unwrap();
                }
            }
        }
        _ => unreachable!(),
    }
}

/// The large items' size (MiB) and how many lists (`V117_LOPSIDED_MB`, `V117_LOPSIDED_KEYS`;
/// 8 and 4 by default; 50 and 1 is another case worth running).
fn lopsided() -> (usize, usize) {
    let n = |name: &str, or: usize| std::env::var(name).ok().and_then(|v| v.parse().ok()).unwrap_or(or);
    (n("V117_LOPSIDED_MB", 8), n("V117_LOPSIDED_KEYS", 4))
}

/// The child: one case, its peak memory before and after the search.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v117_find_big_child() {
    let Ok(case) = std::env::var("DBC_V117_FIND_BIG") else { return };
    let env = Env::new();
    let (r, label) = match case.as_str() {
        "redis_big_lists" | "redis_big_lists_nomem" | "redis_many_hashes" | "redis_lopsided" => {
            let url = redis_url().unwrap();
            let o: redis::ConnectionInfo = redis::IntoConnectionInfo::into_connection_info(url.as_str()).unwrap();
            let mut cfg = config(DbKind::Redis);
            if let redis::ConnectionAddr::Tcp(h, p) = o.addr() {
                cfg.host = Some(h.clone());
                cfg.port = Some(*p);
            }
            cfg.database = Some("15".into());
            let pw = if case.ends_with("nomem") {
                cfg.user = Some("v117_nomem".into());
                Some("hunter2".to_owned())
            } else {
                // The URL's own user and password, if it names them.
                cfg.user = o.redis_settings().username().map(str::to_owned);
                o.redis_settings().password().map(str::to_owned)
            };
            (req(&env.add(cfg, pw).await, Some("15")), case.clone())
        }
        "mongo_big_docs" => {
            let (cfg, pw, _) = mongo_from_env().unwrap();
            let db = std::env::var("DBC_V117_MONGO_DB").unwrap();
            (req(&env.add(cfg, pw).await, Some(&db)), case.clone())
        }
        _ => unreachable!(),
    };
    let before = peak_mib();
    let (sampled, took) = search(&env, r).await;
    let after = peak_mib();
    println!("RESULT {label} {took:.2} {before:.1} {after:.1} {sampled}");
}

/// Runs a case in a child; (seconds, peak MiB before, after, sampled).
fn child(case: &str, mongo_db: Option<&str>) -> (f64, f64, f64, serde_json::Value) {
    let mut cmd = std::process::Command::new(std::env::current_exe().unwrap());
    cmd.args(["v117_find_big_child", "--exact", "--nocapture", "--test-threads=1"]).env("DBC_V117_FIND_BIG", case);
    if let Some(db) = mongo_db {
        cmd.env("DBC_V117_MONGO_DB", db);
    }
    let out = cmd.output().unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    // With one test thread, libtest writes "test … ... " before what the test prints.
    let line = text.lines().find_map(|l| l.find("RESULT ").and_then(|i| l.get(i..))).unwrap_or_else(|| panic!("{case}: {text}\n{}", String::from_utf8_lossy(&out.stderr)));
    let mut parts = line.splitn(6, ' ');
    let _ = parts.next();
    let _ = parts.next();
    let took: f64 = parts.next().unwrap().parse().unwrap();
    let before: f64 = parts.next().unwrap().parse().unwrap();
    let after: f64 = parts.next().unwrap().parse().unwrap();
    let sampled: serde_json::Value = serde_json::from_str(parts.next().unwrap()).unwrap();
    eprintln!("{case}: {took:.2} s, peak memory {before:.1} → {after:.1} MiB; {sampled}");
    (took, before, after, sampled)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn samples_have_a_byte_limit() {
    match redis_url() {
        Some(url) => {
            // A user that may do everything but MEMORY (a server that won't say a key's size).
            let mut c = redis_conn(&url).await;
            redis::cmd("ACL").arg("SETUSER").arg("v117_nomem").arg("reset").arg("on").arg(">hunter2").arg("~*").arg("&*").arg("+@all").arg("-memory").query_async::<()>(&mut c).await.unwrap();

            redis_fill(&url, "big_lists").await;
            let (took, before, after, s) = child("redis_big_lists", None);
            assert_eq!(s["keysTooBig"], 4, "the four lists are too large to sample: {s}");
            assert!(after - before < 32.0, "peak memory grew {:.1} MiB", after - before);
            assert!(took < 10.0, "{took}");

            let (_, before, after, s) = child("redis_big_lists_nomem", None);
            assert_eq!(s["keysSampled"], 4, "{s}");
            assert!(s.get("keysTooBig").is_none(), "{s}");
            // 10 elements of 1 MiB per key, one key at a time.
            assert!(after - before < 48.0, "peak memory grew {:.1} MiB", after - before);

            redis_fill(&url, "many_hashes").await;
            let (_, _, _, s) = child("redis_many_hashes", None);
            assert_eq!(s["valuesCut"], true, "{s}");
            let n = s["keysSampled"].as_u64().unwrap();
            assert!((78..90).contains(&n), "stopped at 64 MiB: {n} keys");

            // Large items among small ones: read ten at a time, each list stops after 1 MiB.
            redis_fill(&url, "lopsided").await;
            let (mb, keys) = lopsided();
            let (took, before, after, s) = child("redis_lopsided", None);
            // Each list stops at the page that took it past 1 MiB (items 20..29, 5 of them
            // large), the search at 64 MiB; said either way. Every list read in part is in
            // `keysCut`, the one the search's 64 MiB stopped too (5 × mb never divides 64).
            assert!(s["keysCut"].as_u64().unwrap_or(0) >= 1 && s["keysSampled"].as_u64().unwrap_or(0) >= 1, "{s}");
            assert_eq!(s["keysCut"], (64 / (5 * mb) + 1).min(keys) as u64, "{s}");
            assert_eq!(s["valuesCut"] == true, 5 * mb * keys >= 64, "{s}");
            // At most a page (10 items, here 5 of them large) of one list at a time: before, the
            // first 100 items of each (all 10 large ones).
            let page = (5 * mb) as f64;
            assert!(after - before < 2.5 * page + 16.0, "peak memory grew {:.1} MiB", after - before);
            eprintln!("lopsided {keys} × 10 × {mb} MiB: {took:.2} s, peak +{:.1} MiB", after - before);

            redis::cmd("FLUSHDB").query_async::<()>(&mut c).await.unwrap();
            redis::cmd("ACL").arg("DELUSER").arg("v117_nomem").query_async::<()>(&mut c).await.unwrap();
        }
        None => skipped("find_big redis", "TEST_REDIS_OWN_URL not set"),
    }
    match mongo_from_env() {
        Some((_, _, url)) => {
            let db = format!("v117_find_big_{}", short());
            let client = mongodb::Client::with_uri_str(&url).await.unwrap();
            let coll = client.database(&db).collection::<mongodb::bson::Document>("big");
            for i in 0..120 {
                coll.insert_one(mongodb::bson::doc! { "_id": i, "name": format!("n{i}"), "blob": "c".repeat(MIB) }).await.unwrap();
            }
            client.database(&db).collection::<mongodb::bson::Document>("small").insert_one(mongodb::bson::doc! { "name": "x" }).await.unwrap();
            let r = std::panic::catch_unwind(|| {
                let (took, before, after, s) = child("mongo_big_docs", Some(&db));
                assert_eq!(s["valuesCut"], true, "{s}");
                // One batch of the server's (16 MiB at most) and the documents made of it; before:
                // 150 MiB here.
                assert!(after - before < 64.0, "peak memory grew {:.1} MiB", after - before);
                assert!(took < 20.0, "{took}");
            });
            client.database(&db).drop().await.unwrap();
            if let Err(p) = r {
                std::panic::resume_unwind(p);
            }
        }
        None => skipped("find_big mongodb", "TEST_MONGO_URL not set"),
    }
}
