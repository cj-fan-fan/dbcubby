//! Redis integration test.
//!
//! Runs only when `TEST_REDIS_URL` is set, e.g.
//!
//! ```sh
//! docker compose up -d redis
//! TEST_REDIS_URL=redis://localhost:6379/15 cargo test --test redis
//! ```
//!
//! Works in the URL's database (default 0) with keys under `dbclient-test:<random>:`, which
//! are deleted at the end (also when an assertion fails). `rediss://` runs it over TLS.
// Tests start their own tasks and threads, outside any agent call (no language scope to keep).
#![allow(clippy::disallowed_methods)]

use std::collections::HashSet;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::time::{Duration, Instant};

use db_client_lib::drivers::keyvalue::{
    KvBytes, NewValue, ReadRequest, Resp, ScanRequest, ValuePage, WriteOp,
};
use db_client_lib::drivers::{
    driver_for, AnyConnection, ConnectParams, DbKind, KeyValueConnection,
};
use db_client_lib::error::ErrorKind;
use db_client_lib::store::config::{ConnectionConfig, Environment, SslMode};
use futures_util::FutureExt;
use redis::IntoConnectionInfo;

#[path = "common/stranger.rs"]
mod stranger;

fn base_config() -> ConnectionConfig {
    ConnectionConfig {
        id: String::new(),
        name: "redis test".into(),
        kind: DbKind::Redis,
        color: None,
        environment: Environment::Test,
        host: None,
        port: None,
        user: None,
        database: None,
        ssl_mode: Some(SslMode::Disable),
        save_password: false,
        show_system_databases: false,
        file_path: None,
        uri: None,
        auth_source: None,
        key_separator: None,
        ssh: None,
        tls: None,
        connect_timeout_secs: None,
        manual_commit: None,
        transaction_pool: None,
        redis: None,
    }
}

/// Builds a profile from `TEST_REDIS_URL`; `None` skips the test.
fn config_from_env() -> Option<(ConnectionConfig, Option<String>, u32)> {
    let url = std::env::var("TEST_REDIS_URL")
        .ok()
        .filter(|u| !u.is_empty())?;
    let info = url
        .as_str()
        .into_connection_info()
        .expect("TEST_REDIS_URL is not a Redis URL");
    let mut cfg = base_config();
    match info.addr() {
        redis::ConnectionAddr::Tcp(host, port) => {
            cfg.host = Some(host.clone());
            cfg.port = Some(*port);
        }
        redis::ConnectionAddr::TcpTls { host, port, .. } => {
            cfg.host = Some(host.clone());
            cfg.port = Some(*port);
            cfg.ssl_mode = Some(SslMode::Require);
        }
        other => panic!("unsupported address {other:?}"),
    }
    let settings = info.redis_settings();
    cfg.user = settings.username().map(str::to_owned);
    let db = settings.db() as u32;
    cfg.database = Some(db.to_string());
    Some((cfg, settings.password().map(str::to_owned), db))
}

async fn connect(cfg: &ConnectionConfig, password: Option<&str>) -> Arc<dyn KeyValueConnection> {
    match driver_for(DbKind::Redis)
        .connect(ConnectParams {
            config: cfg,
            password,
            database: None,
            endpoint: None,
            tls_passphrase: None,
            found_rows: false,
            sentinel_password: None,
        })
        .await
        .expect("connect")
    {
        AnyConnection::KeyValue(c) => c,
        _ => panic!("not a key-value connection"),
    }
}

fn text(s: &str) -> KvBytes {
    KvBytes::text(s)
}

#[tokio::test]
async fn unreachable_server_gives_readable_connection_error() {
    let mut cfg = base_config();
    cfg.host = Some("127.0.0.1".into());
    cfg.port = Some(1);
    let err = driver_for(DbKind::Redis)
        .test_connection(ConnectParams {
            config: &cfg,
            password: None,
            database: None,
            endpoint: None,
            tls_passphrase: None,
            found_rows: false,
            sentinel_password: None,
        })
        .await
        .expect_err("port 1 should refuse");
    assert_eq!(err.kind, ErrorKind::Connection);
    assert!(err.message.contains("127.0.0.1:1"), "{}", err.message);
}

#[tokio::test]
async fn wrong_password_is_a_connection_error() {
    let Some((cfg, _, _)) = config_from_env() else {
        return;
    };
    let err = driver_for(DbKind::Redis)
        .test_connection(ConnectParams {
            config: &cfg,
            password: Some("definitely wrong"),
            database: None,
            endpoint: None,
            tls_passphrase: None,
            found_rows: false,
            sentinel_password: None,
        })
        .await
        .expect_err("bad password");
    assert_eq!(err.kind, ErrorKind::Connection, "{err:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn redis_end_to_end() {
    let Some((cfg, password, db)) = config_from_env() else {
        return;
    };
    let conn = connect(&cfg, password.as_deref()).await;
    let prefix = format!(
        "dbclient-test:{}:",
        &uuid::Uuid::new_v4().simple().to_string()[..8]
    );
    let result = AssertUnwindSafe(scenario(conn.clone(), db, &prefix))
        .catch_unwind()
        .await;
    // Clean up whatever the scenario left, even after a failed assertion. A fresh
    // connection: the scenario ends by stopping a command, which retires its connection.
    let conn = connect(&cfg, password.as_deref()).await;
    let mut cursor = "0".to_owned();
    loop {
        let page = conn
            .scan(&ScanRequest {
                db,
                pattern: Some(format!("{prefix}*")),
                cursor: Some(cursor),
                count: 1000,
            })
            .await
            .expect("cleanup scan");
        let keys: Vec<KvBytes> = page.keys.into_iter().map(|k| k.key).collect();
        conn.write(db, &WriteOp::Delete { keys })
            .await
            .expect("cleanup");
        if page.cursor == "0" {
            break;
        }
        cursor = page.cursor;
    }
    let left = conn
        .scan(&ScanRequest {
            db,
            pattern: Some(format!("{prefix}*")),
            cursor: None,
            count: 1000,
        })
        .await
        .unwrap();
    assert!(left.keys.is_empty(), "keys left behind: {:?}", left.keys);
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}

/// Told to stop while it was on its way to a console command (connecting again, looking for the
/// primary): the command doesn't go out, and that is what is said (1.18.0).
#[tokio::test(flavor = "multi_thread")]
async fn nothing_goes_out_after_the_owner_stopped_it() {
    let Some((cfg, password, db)) = config_from_env() else {
        return;
    };
    let (halted, other) = (connect(&cfg, password.as_deref()).await, connect(&cfg, password.as_deref()).await);
    let k = format!("dbclient-test:{}:halt", uuid::Uuid::new_v4().simple());
    console(&halted, db, &format!("SET {k} 1 EX 60")).await;
    halted.halt();
    let e = halted.command(db, &format!("INCR {k}")).await.unwrap_err();
    assert!(e.was_not_done() && e.code.as_deref() == Some("CANCELLED"), "{e:?}");
    let left = console(&other, db, &format!("GET {k}")).await;
    console(&other, db, &format!("DEL {k}")).await;
    assert!(format!("{left:?}").contains("\"1\""), "{left:?}");
}

/// One server: `@host:port` names a node only in a cluster's console. Here it is no part of the
/// app's to take off: the server gets it as the command's name and says it doesn't know it. The
/// error a script can end with when a key moved (MOVED / ASK, naming any server) isn't followed
/// either. No other server is connected to, so none gets the password.
#[tokio::test(flavor = "multi_thread")]
async fn console_reaches_no_other_server() {
    let Some((cfg, password, db)) = config_from_env() else {
        eprintln!("SKIPPED console_reaches_no_other_server: TEST_REDIS_URL is not set");
        return;
    };
    let conn = connect(&cfg, password.as_deref()).await;
    let there = stranger::Stranger::open().await;
    for line in [
        format!("@{} PING", there.addr),
        format!(r#"EVAL "return redis.error_reply('MOVED 1 {}')" 0"#, there.addr),
        format!(r#"EVAL_RO "return redis.error_reply('ASK 1 {}')" 0"#, there.addr),
    ] {
        let Resp::Error { v } = console(&conn, db, &line).await else { panic!("{line}") };
        assert!(v.contains("unknown command") || v.starts_with("MOVED") || v.starts_with("ASK"), "{line}: {v}");
        there.assert_unvisited(&line, password.as_deref().unwrap_or_default());
    }
    assert!(matches!(console(&conn, db, "PING").await, Resp::Status { .. }));
}

async fn console(conn: &Arc<dyn KeyValueConnection>, db: u32, line: &str) -> Resp {
    conn.command(db, line)
        .await
        .unwrap_or_else(|e| panic!("{line}: {e:?}"))
        .reply
}

async fn scenario(conn: Arc<dyn KeyValueConnection>, db: u32, p: &str) {
    let k = |name: &str| format!("{p}{name}");
    assert!(conn.server_version().await.unwrap().starts_with("Redis"));
    let names = conn.list_databases().await.unwrap();
    assert!(names.len() >= 16 && names[0] == "db0", "{names:?}");

    // --- Create through the console and the key viewer ---
    console(
        &conn,
        db,
        &format!(r#"SET {} "{{\"name\":\"Ann\",\"tags\":[1,2]}}""#, k("json")),
    )
    .await;
    console(
        &conn,
        db,
        &format!(r#"SET {} "\x89PNG\r\n\x1a\n\x00\xff""#, k("bin")),
    )
    .await;
    console(
        &conn,
        db,
        &format!(
            "EVAL \"for i=1,1200 do redis.call('HSET', KEYS[1], 'field:'..i, 'value '..i) end\" 1 {}",
            k("big:hash")
        ),
    )
    .await;
    console(
        &conn,
        db,
        &format!(
            "EVAL \"for i=1,250 do redis.call('RPUSH', KEYS[1], 'item '..i) end\" 1 {}",
            k("list")
        ),
    )
    .await;
    console(
        &conn,
        db,
        &format!(
            "EVAL \"for i=1,300 do redis.call('SADD', KEYS[1], 'm'..i) end\" 1 {}",
            k("set")
        ),
    )
    .await;
    console(
        &conn,
        db,
        &format!(
            "EVAL \"for i=1,150 do redis.call('ZADD', KEYS[1], i * 1.5, 'p'..i) end\" 1 {}",
            k("zset")
        ),
    )
    .await;
    console(
        &conn,
        db,
        &format!(
            "EVAL \"for i=1,30 do redis.call('XADD', KEYS[1], '*', 'n', i) end\" 1 {}",
            k("stream")
        ),
    )
    .await;
    conn.write(
        db,
        &WriteOp::Create {
            key: text(&k("session:a")),
            value: NewValue::String { value: text("x") },
            ttl: Some(3600),
        },
    )
    .await
    .unwrap();
    let err = conn
        .write(
            db,
            &WriteOp::Create {
                key: text(&k("session:a")),
                value: NewValue::Hash {
                    field: text("f"),
                    value: text("v"),
                },
                ttl: None,
            },
        )
        .await
        .expect_err("create over an existing key");
    assert!(err.message.contains("已经存在"), "{}", err.message);

    // --- Keyspace and SCAN paging ---
    let dbs = conn.databases().await.unwrap();
    assert!(dbs.iter().find(|d| d.index == db).unwrap().keys >= 8);
    let mut seen = HashSet::new();
    let mut types = std::collections::HashMap::new();
    let mut cursor = "0".to_owned();
    let mut pages = 0;
    loop {
        let page = conn
            .scan(&ScanRequest {
                db,
                pattern: Some(format!("{p}*")),
                cursor: Some(cursor),
                count: 3,
            })
            .await
            .unwrap();
        pages += 1;
        for key in page.keys {
            if let KvBytes::Text(s) = &key.key {
                types.insert(s.clone(), key.key_type.clone());
            }
            seen.insert(key.key);
        }
        if page.cursor == "0" {
            break;
        }
        cursor = page.cursor;
    }
    assert_eq!(seen.len(), 8, "{seen:?}");
    assert!(pages >= 1);
    assert_eq!(types[&k("big:hash")], "hash");
    assert_eq!(types[&k("zset")], "zset");
    assert_eq!(types[&k("stream")], "stream");

    // --- Key info ---
    let info = conn.key_info(db, &text(&k("big:hash"))).await.unwrap();
    assert_eq!(
        (info.key_type.as_str(), info.ttl, info.length),
        ("hash", -1, Some(1200))
    );
    assert_eq!(info.encoding.as_deref(), Some("hashtable"));
    assert!(info.memory.unwrap() > 10_000);
    let info = conn.key_info(db, &text(&k("session:a"))).await.unwrap();
    assert!(info.ttl > 3500 && info.ttl <= 3600, "{}", info.ttl);
    let info = conn.key_info(db, &text(&k("missing"))).await.unwrap();
    assert_eq!((info.key_type.as_str(), info.ttl), ("none", -2));

    // --- Reading values page by page ---
    match conn
        .read(
            db,
            &text(&k("json")),
            &ReadRequest::String { max_bytes: None },
        )
        .await
        .unwrap()
    {
        ValuePage::String {
            value,
            total,
            truncated,
        } => {
            assert_eq!(value, text(r#"{"name":"Ann","tags":[1,2]}"#));
            assert_eq!((total, truncated), (27, false));
        }
        other => panic!("{other:?}"),
    }
    match conn
        .read(
            db,
            &text(&k("bin")),
            &ReadRequest::String { max_bytes: None },
        )
        .await
        .unwrap()
    {
        ValuePage::String { value, .. } => assert_eq!(
            value,
            KvBytes::Binary {
                hex: "89504e470d0a1a0a00ff".into()
            }
        ),
        other => panic!("{other:?}"),
    }
    match conn
        .read(
            db,
            &text(&k("json")),
            &ReadRequest::String { max_bytes: Some(5) },
        )
        .await
        .unwrap()
    {
        ValuePage::String {
            value, truncated, ..
        } => {
            assert_eq!(value, text(r#"{"nam"#));
            assert!(truncated);
        }
        other => panic!("{other:?}"),
    }
    // HSCAN through all 1,200 fields.
    let mut fields = HashSet::new();
    let mut cursor: Option<String> = None;
    let mut calls = 0;
    loop {
        let ValuePage::Hash {
            entries,
            cursor: next,
        } = conn
            .read(
                db,
                &text(&k("big:hash")),
                &ReadRequest::Hash {
                    cursor: cursor.clone(),
                    count: 200,
                    pattern: None,
                },
            )
            .await
            .unwrap()
        else {
            panic!("not a hash page")
        };
        calls += 1;
        assert!(
            entries.len() < 1200,
            "one page must not read the whole hash"
        );
        for e in entries {
            fields.insert(e.field);
        }
        if next == "0" {
            break;
        }
        cursor = Some(next);
    }
    assert_eq!(fields.len(), 1200);
    assert!(calls > 3, "{calls} pages");
    let ValuePage::Hash { entries, .. } = conn
        .read(
            db,
            &text(&k("big:hash")),
            &ReadRequest::Hash {
                cursor: None,
                count: 2000,
                pattern: Some("field:12?".into()),
            },
        )
        .await
        .unwrap()
    else {
        panic!()
    };
    assert_eq!(entries.len(), 10, "MATCH field:12? → field:120…129");

    let ValuePage::List { items, offset } = conn
        .read(
            db,
            &text(&k("list")),
            &ReadRequest::List {
                offset: 100,
                count: 100,
            },
        )
        .await
        .unwrap()
    else {
        panic!()
    };
    assert_eq!((items.len(), offset), (100, 100));
    assert_eq!(items[0], text("item 101"));

    let ValuePage::Zset { members, .. } = conn
        .read(
            db,
            &text(&k("zset")),
            &ReadRequest::Zset {
                offset: 140,
                count: 50,
            },
        )
        .await
        .unwrap()
    else {
        panic!()
    };
    assert_eq!(members.len(), 10);
    assert_eq!(
        (members[0].member.clone(), members[0].score.as_str()),
        (text("p141"), "211.5")
    );

    let mut set_members = HashSet::new();
    let mut cursor: Option<String> = None;
    loop {
        let ValuePage::Set {
            members,
            cursor: next,
        } = conn
            .read(
                db,
                &text(&k("set")),
                &ReadRequest::Set {
                    cursor: cursor.clone(),
                    count: 50,
                    pattern: None,
                },
            )
            .await
            .unwrap()
        else {
            panic!()
        };
        set_members.extend(members);
        if next == "0" {
            break;
        }
        cursor = Some(next);
    }
    assert_eq!(set_members.len(), 300);

    let ValuePage::Stream { entries, next } = conn
        .read(
            db,
            &text(&k("stream")),
            &ReadRequest::Stream {
                after: None,
                count: 20,
            },
        )
        .await
        .unwrap()
    else {
        panic!()
    };
    assert_eq!(entries.len(), 20);
    assert_eq!(entries[0].fields[0].value, text("1"));
    let ValuePage::Stream {
        entries: rest,
        next: done,
    } = conn
        .read(
            db,
            &text(&k("stream")),
            &ReadRequest::Stream {
                after: next,
                count: 20,
            },
        )
        .await
        .unwrap()
    else {
        panic!()
    };
    assert_eq!((rest.len(), done), (10, None));
    assert_eq!(rest[0].fields[0].value, text("21"));

    // --- Edits ---
    let session = text(&k("session:a"));
    conn.write(
        db,
        &WriteOp::SetString {
            key: session.clone(),
            value: text("y"),
            keep_ttl: true,
        },
    )
    .await
    .unwrap();
    assert!(
        conn.key_info(db, &session).await.unwrap().ttl > 0,
        "KEEPTTL keeps the expiry"
    );
    conn.write(
        db,
        &WriteOp::Expire {
            key: session.clone(),
            seconds: None,
        },
    )
    .await
    .unwrap();
    assert_eq!(conn.key_info(db, &session).await.unwrap().ttl, -1);
    conn.write(
        db,
        &WriteOp::Expire {
            key: session.clone(),
            seconds: Some(60),
        },
    )
    .await
    .unwrap();
    assert!(conn.key_info(db, &session).await.unwrap().ttl > 50);
    let err = conn
        .write(
            db,
            &WriteOp::Rename {
                key: session.clone(),
                new_key: text(&k("json")),
            },
        )
        .await
        .expect_err("rename onto an existing key");
    assert!(err.message.contains("已经有"), "{}", err.message);
    conn.write(
        db,
        &WriteOp::Rename {
            key: session.clone(),
            new_key: text(&k("session:b")),
        },
    )
    .await
    .unwrap();
    assert_eq!(conn.key_info(db, &session).await.unwrap().key_type, "none");

    let hash = text(&k("big:hash"));
    conn.write(
        db,
        &WriteOp::HashSet {
            key: hash.clone(),
            field: text("renamed"),
            value: text("v"),
            old_field: Some(text("field:1")),
        },
    )
    .await
    .unwrap();
    conn.write(
        db,
        &WriteOp::HashDelete {
            key: hash.clone(),
            fields: vec![text("field:2"), text("field:3")],
        },
    )
    .await
    .unwrap();
    assert_eq!(conn.key_info(db, &hash).await.unwrap().length, Some(1198));
    assert!(
        matches!(console(&conn, db, &format!("HGET {} renamed", k("big:hash"))).await, Resp::Str { v } if v == text("v"))
    );

    let list = text(&k("list"));
    conn.write(
        db,
        &WriteOp::ListSet {
            key: list.clone(),
            index: 0,
            value: text("first"),
        },
    )
    .await
    .unwrap();
    conn.write(
        db,
        &WriteOp::ListRemoveAt {
            key: list.clone(),
            index: 1,
        },
    )
    .await
    .unwrap();
    conn.write(
        db,
        &WriteOp::ListPush {
            key: list.clone(),
            values: vec![text("head")],
            head: true,
        },
    )
    .await
    .unwrap();
    let ValuePage::List { items, .. } = conn
        .read(
            db,
            &list,
            &ReadRequest::List {
                offset: 0,
                count: 3,
            },
        )
        .await
        .unwrap()
    else {
        panic!()
    };
    assert_eq!(items, vec![text("head"), text("first"), text("item 3")]);

    let set = text(&k("set"));
    conn.write(
        db,
        &WriteOp::SetAdd {
            key: set.clone(),
            member: text("m1-edited"),
            old_member: Some(text("m1")),
        },
    )
    .await
    .unwrap();
    conn.write(
        db,
        &WriteOp::SetRemove {
            key: set.clone(),
            members: vec![text("m2")],
        },
    )
    .await
    .unwrap();
    assert!(
        matches!(console(&conn, db, &format!("SISMEMBER {} m1", k("set"))).await, Resp::Int { v } if v == "0")
    );
    assert_eq!(conn.key_info(db, &set).await.unwrap().length, Some(299));

    let zset = text(&k("zset"));
    conn.write(
        db,
        &WriteOp::ZsetAdd {
            key: zset.clone(),
            member: text("p1"),
            score: "-1".into(),
            old_member: None,
        },
    )
    .await
    .unwrap();
    conn.write(
        db,
        &WriteOp::ZsetRemove {
            key: zset.clone(),
            members: vec![text("p2")],
        },
    )
    .await
    .unwrap();
    let ValuePage::Zset { members, .. } = conn
        .read(
            db,
            &zset,
            &ReadRequest::Zset {
                offset: 0,
                count: 2,
            },
        )
        .await
        .unwrap()
    else {
        panic!()
    };
    assert_eq!(
        (members[0].member.clone(), members[0].score.as_str()),
        (text("p1"), "-1")
    );
    assert_eq!(members[1].member, text("p3"));
    assert!(conn
        .write(
            db,
            &WriteOp::ZsetAdd {
                key: zset.clone(),
                member: text("x"),
                score: "abc".into(),
                old_member: None
            }
        )
        .await
        .is_err());

    let stream = text(&k("stream"));
    conn.write(
        db,
        &WriteOp::StreamDelete {
            key: stream.clone(),
            ids: vec![entries[0].id.clone()],
        },
    )
    .await
    .unwrap();
    assert_eq!(conn.key_info(db, &stream).await.unwrap().length, Some(29));

    // Binary keys round-trip.
    let bin_key = KvBytes::Binary {
        hex: hex(&format!("{p}raw\u{0}")) + "ff",
    };
    conn.write(
        db,
        &WriteOp::Create {
            key: bin_key.clone(),
            value: NewValue::String { value: text("v") },
            ttl: None,
        },
    )
    .await
    .unwrap();
    assert_eq!(
        conn.key_info(db, &bin_key).await.unwrap().key_type,
        "string"
    );
    let page = conn
        .scan(&ScanRequest {
            db,
            pattern: Some(format!("{p}raw*")),
            cursor: None,
            count: 100,
        })
        .await
        .unwrap();
    assert_eq!(
        page.keys.first().map(|k| k.key.clone()),
        Some(bin_key.clone())
    );

    // --- Console ---
    assert!(
        matches!(console(&conn, db, &format!("SET {} 1", k("c"))).await, Resp::Status { v } if v == "OK")
    );
    assert!(
        matches!(console(&conn, db, &format!("INCRBY {} 41", k("c"))).await, Resp::Int { v } if v == "42")
    );
    assert!(matches!(
        console(&conn, db, &format!("GET {}", k("nothing"))).await,
        Resp::Nil
    ));
    match console(&conn, db, &format!("LRANGE {} 0 1", k("list"))).await {
        Resp::Array { items, omitted } => assert_eq!((items.len(), omitted), (2, 0)),
        other => panic!("{other:?}"),
    }
    match console(&conn, db, "NOSUCHCOMMAND").await {
        Resp::Error { v } => assert!(v.contains("unknown command"), "{v}"),
        other => panic!("{other:?}"),
    }
    match console(&conn, db, &format!("HGET {} x", k("list"))).await {
        Resp::Error { v } => assert!(v.starts_with("WRONGTYPE"), "{v}"),
        other => panic!("{other:?}"),
    }
    let other_db = if db == 0 { 1 } else { 0 };
    let r = conn
        .command(db, &format!("SELECT {other_db}"))
        .await
        .unwrap();
    assert_eq!(r.db, other_db, "SELECT follows the console");
    assert!(conn.command(db, "SUBSCRIBE x").await.is_err());

    let check = conn.check_command("FLUSHALL").await.unwrap();
    assert!(check.dangerous && check.write);
    let check = conn.check_command("get x").await.unwrap();
    assert!(!check.write && !check.dangerous);
    assert!(conn.check_command("SET x 1").await.unwrap().write);
    assert!(conn.check_command("hset x f v").await.unwrap().write);
    assert!(
        !conn
            .check_command("ZRANGEBYSCORE x 0 1")
            .await
            .unwrap()
            .write
    );
    let check = conn.check_command("config set maxmemory 1").await.unwrap();
    assert!(check.dangerous && check.write && check.name == "CONFIG SET");
    assert!(
        !conn
            .check_command("CONFIG GET maxmemory")
            .await
            .unwrap()
            .write
    );
    assert!(conn.check_command("KEYS *").await.unwrap().dangerous);
    // Redis reads a name up to the first `\x00`: `"FLUSHALL\x00…"` may be FLUSHALL to it, while the
    // window wouldn't ask first (until 1.18.0). Other modules' names and any value are left alone.
    for line in [r#""FLUSHALL\x007""#, r#""FLUSH\nALL""#, r#""CONFIG\x00" SET maxmemory 1"#, r#"config "set\x001" maxmemory 1"#, r#""\x7f" a"#] {
        for e in [conn.check_command(line).await.map(|_| ()).unwrap_err(), conn.command(db, line).await.map(|_| ()).unwrap_err()] {
            assert!(e.message.contains("看不见的字符") && e.hint.is_some(), "{line}: {e:?}");
        }
    }
    for line in [r#"GET "nokey\x00""#, r#"XGROUP HELP"#, "tair:other.command+1 a", r#""名字" a"#] {
        assert!(!conn.check_command(line).await.unwrap().dangerous, "{line}");
        console(&conn, db, line).await;
    }
    for cursor in ["127.0.0.1:1=0", "x", "1 2", "-1", ""] {
        let req = ScanRequest { db, pattern: None, cursor: Some(cursor.into()), count: 1 };
        let e = conn.scan(&req).await.map(|_| ()).unwrap_err();
        assert!(e.message.contains("请从头重新扫描"), "{cursor}: {e:?}");
    }
    assert!(
        conn.check_command("EVAL \"return 1\" 0")
            .await
            .unwrap()
            .write
    );

    // --- Stop a blocking command ---
    let blocked = {
        let conn = conn.clone();
        let key = k("never");
        tokio::spawn(async move { conn.command(db, &format!("BLPOP {key} 0")).await })
    };
    tokio::time::sleep(Duration::from_millis(300)).await;
    let started = Instant::now();
    assert!(conn.cancel().await.unwrap());
    let err = blocked.await.unwrap().expect_err("stopped");
    assert_eq!(err.code.as_deref(), Some("CANCELLED"));
    assert!(started.elapsed() < Duration::from_secs(2));
    // The stopped connection is not reused (the reply could still arrive on it).
    assert_eq!(
        conn.command(db, "PING").await.unwrap_err().kind,
        ErrorKind::Connection
    );
}

fn hex(s: &str) -> String {
    s.bytes().map(|b| format!("{b:02x}")).collect()
}
