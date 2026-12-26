//! 大白话 (1.15.0): real errors from real databases, for the plain-language explanations.
//!
//! Each scenario makes the database fail in one known way (duplicate key, missing foreign
//! row, NOT NULL, bad value, permission, lock timeout, deadlock, syntax, missing table /
//! column, read-only transaction, Redis's WRONGTYPE…) through the app's own drivers, checks
//! that the error carries a code (the explanation goes by codes, never by the wording), and
//! records what the frontend receives — kind, code, data, message — in
//! `src/lib/plain/__fixtures__/live-<db>.json`. `src/lib/plain/classify.test.ts` reads those
//! files and checks that every scenario gets its expected explanation, and that the raw error
//! is kept.
//!
//! SQLite always; PostgreSQL `TEST_PG_URL`, MySQL `TEST_MYSQL_URL` (+ `TEST_MYSQL_ROOT_URL`
//! for the permission case), MongoDB `TEST_MONGO_URL`, Redis `TEST_REDIS_URL`; without one
//! the test prints `SKIPPED <test>: <variable> not set`. Everything created is named
//! `n115_plain…` and removed.
// Tests start their own tasks and threads, outside any agent call.
#![allow(clippy::disallowed_methods)]

use std::io::Write as _;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use db_client_lib::drivers::{driver_for, AnyConnection, ConnectParams, DbKind, RelationalConnection};
use db_client_lib::error::{DbError, DbResult};
use db_client_lib::store::config::{ConnectionConfig, Environment, SslMode};
use serde_json::{json, Value as Json};

fn skipped(test: &str, var: &str) {
    let _ = writeln!(std::io::stderr(), "SKIPPED {test}: {var} not set");
}

fn env(var: &str) -> Option<String> {
    std::env::var(var).ok().filter(|v| !v.is_empty())
}

fn base_config(kind: DbKind) -> ConnectionConfig {
    ConnectionConfig {
        id: String::new(),
        name: "n115 plain".into(),
        kind,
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

async fn connect(cfg: &ConnectionConfig, password: Option<&str>) -> AnyConnection {
    driver_for(cfg.kind)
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
}

/// What the frontend gets for one scenario, and the explanation it must choose.
struct Seen {
    scenario: &'static str,
    expect: &'static str,
    err: DbError,
}

fn record(db: &str, seen: &[Seen]) {
    record_with(db, seen, &[]);
}

/// The same database's errors with its messages in another language (`live-<db>-<lang>.json`).
fn record_language(db: &str, lang: &str, seen: &[Seen]) {
    write_fixture(&format!("{db}-{lang}"), db, Some(lang), seen, &[]);
}

/// `replies`: Redis console error replies (scenario, expected explanation, text).
fn record_with(db: &str, seen: &[Seen], replies: &[(&str, &str, String)]) {
    write_fixture(db, db, None, seen, replies);
}

fn write_fixture(file: &str, db: &str, lang: Option<&str>, seen: &[Seen], replies: &[(&str, &str, String)]) {
    for s in seen {
        assert!(s.err.code.is_some() || s.err.data.is_some(), "{db}/{}: no code in {:?}", s.scenario, s.err);
        assert!(!s.err.message.is_empty(), "{db}/{}: empty message", s.scenario);
    }
    let list: Vec<Json> = seen
        .iter()
        .map(|s| {
            json!({
                "scenario": s.scenario,
                "expect": s.expect,
                "error": serde_json::to_value(&s.err).expect("error as JSON"),
            })
        })
        .collect();
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../src/lib/plain/__fixtures__");
    std::fs::create_dir_all(&dir).unwrap();
    let replies: Vec<Json> = replies.iter().map(|(s, e, v)| json!({ "scenario": s, "expect": e, "reply": v })).collect();
    let mut doc = json!({ "db": db, "scenarios": list, "replies": replies });
    if let Some(l) = lang {
        doc["language"] = json!(l);
    }
    let text = serde_json::to_string_pretty(&doc).unwrap() + "\n";
    // Process ids and transaction numbers in the messages change on every run: the file is
    // only rewritten when something else changed (a code, a kind, data, a scenario), so a test
    // run doesn't leave the tree dirty.
    let path = dir.join(format!("live-{file}.json"));
    let stable = |t: &str| serde_json::from_str::<Json>(t).ok().map(without_texts);
    let same = std::fs::read_to_string(&path).ok().and_then(|old| stable(&old)).is_some_and(|old| Some(old) == stable(&text));
    if !same {
        std::fs::write(&path, text).unwrap();
    }
}

/// The JSON without the database's own wording (`message`, `detail`, `hint`).
fn without_texts(v: Json) -> Json {
    match v {
        Json::Object(m) => Json::Object(m.into_iter().filter(|(k, _)| !matches!(k.as_str(), "message" | "detail" | "hint")).map(|(k, v)| (k, without_texts(v))).collect()),
        Json::Array(a) => Json::Array(a.into_iter().map(without_texts).collect()),
        other => other,
    }
}

async fn fail(conn: &dyn RelationalConnection, sql: &str) -> DbError {
    match conn.execute(sql, 10).await {
        Ok(r) => panic!("expected an error from {sql}, got {} result(s)", r.len()),
        Err(e) => e,
    }
}

async fn ok(conn: &dyn RelationalConnection, sql: &str) {
    if let Err(e) = conn.execute(sql, 10).await {
        panic!("{sql}: {e:?}");
    }
}

// ---- SQLite ------------------------------------------------------------------------------

#[tokio::test]
async fn sqlite_errors() {
    let dir = std::env::temp_dir().join(format!("n115-plain-{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("n115_plain.sqlite");
    std::fs::write(&path, b"").unwrap();
    let mut cfg = base_config(DbKind::Sqlite);
    cfg.file_path = Some(path.to_string_lossy().into_owned());
    let any = connect(&cfg, None).await;
    let c = any.relational().unwrap().as_ref();
    ok(c, "PRAGMA foreign_keys = ON").await;
    ok(c, "CREATE TABLE n115_plain_p (id INTEGER PRIMARY KEY, email TEXT UNIQUE NOT NULL, age INTEGER CHECK (age >= 0))").await;
    ok(c, "CREATE TABLE n115_plain_c (id INTEGER PRIMARY KEY, p_id INTEGER REFERENCES n115_plain_p(id))").await;
    ok(c, "CREATE TABLE n115_plain_s (n INTEGER) STRICT").await;
    ok(c, "INSERT INTO n115_plain_p (id, email, age) VALUES (1, 'a@example.com', 1)").await;
    ok(c, "INSERT INTO n115_plain_c (id, p_id) VALUES (1, 1)").await;
    let seen = vec![
        Seen { scenario: "unique", expect: "unique", err: fail(c, "INSERT INTO n115_plain_p (email) VALUES ('a@example.com')").await },
        Seen { scenario: "primaryKey", expect: "unique", err: fail(c, "INSERT INTO n115_plain_p (id, email) VALUES (1, 'b@example.com')").await },
        Seen { scenario: "notNull", expect: "notNull", err: fail(c, "INSERT INTO n115_plain_p (id) VALUES (5)").await },
        Seen { scenario: "check", expect: "check", err: fail(c, "INSERT INTO n115_plain_p (email, age) VALUES ('c@example.com', -1)").await },
        Seen { scenario: "fkMissing", expect: "foreignKey", err: fail(c, "INSERT INTO n115_plain_c (p_id) VALUES (999)").await },
        Seen { scenario: "fkInUse", expect: "foreignKey", err: fail(c, "DELETE FROM n115_plain_p WHERE id = 1").await },
        Seen { scenario: "badValue", expect: "badValue", err: fail(c, "INSERT INTO n115_plain_s (n) VALUES ('abc')").await },
        Seen { scenario: "noTable", expect: "noTable", err: fail(c, "SELECT * FROM n115_plain_nope").await },
        Seen { scenario: "noColumn", expect: "noColumn", err: fail(c, "SELECT nope FROM n115_plain_p").await },
        Seen { scenario: "syntax", expect: "syntax", err: fail(c, "SELEC 1").await },
    ];
    drop(any);
    record("sqlite", &seen);
    std::fs::remove_dir_all(&dir).unwrap();
}

// ---- PostgreSQL --------------------------------------------------------------------------

fn pg_from_env() -> Option<(ConnectionConfig, Option<String>)> {
    let url = env("TEST_PG_URL")?;
    let parsed: tokio_postgres::Config = url.parse().expect("TEST_PG_URL");
    let mut cfg = base_config(DbKind::Postgres);
    cfg.host = match parsed.get_hosts().first() {
        Some(tokio_postgres::config::Host::Tcp(h)) => Some(h.clone()),
        _ => Some("localhost".into()),
    };
    cfg.port = parsed.get_ports().first().copied();
    cfg.user = parsed.get_user().map(str::to_owned);
    cfg.database = parsed.get_dbname().map(str::to_owned);
    if !url.contains("sslmode=disable") {
        cfg.ssl_mode = None;
    }
    let pw = parsed.get_password().map(|p| String::from_utf8_lossy(p).into_owned());
    Some((cfg, pw))
}

#[tokio::test]
async fn postgres_errors() {
    let Some((cfg, pw)) = pg_from_env() else { return skipped("postgres_errors", "TEST_PG_URL") };
    let a = connect(&cfg, pw.as_deref()).await;
    let b = connect(&cfg, pw.as_deref()).await;
    let c = a.relational().unwrap().as_ref();
    let d = b.relational().unwrap().as_ref();
    let cleanup = "DROP TABLE IF EXISTS n115_plain_c, n115_plain_p";
    ok(c, cleanup).await;
    ok(c, "CREATE TABLE n115_plain_p (id int PRIMARY KEY, email text UNIQUE NOT NULL, age int CHECK (age >= 0), small smallint)").await;
    ok(c, "CREATE TABLE n115_plain_c (id int PRIMARY KEY, p_id int REFERENCES n115_plain_p(id))").await;
    ok(c, "INSERT INTO n115_plain_p (id, email, age) VALUES (1, 'a@example.com', 1), (2, 'b@example.com', 1)").await;
    ok(c, "INSERT INTO n115_plain_c (id, p_id) VALUES (1, 1)").await;
    let mut seen = vec![
        Seen { scenario: "unique", expect: "unique", err: fail(c, "INSERT INTO n115_plain_p (id, email) VALUES (3, 'a@example.com')").await },
        Seen { scenario: "notNull", expect: "notNull", err: fail(c, "INSERT INTO n115_plain_p (id) VALUES (4)").await },
        Seen { scenario: "check", expect: "check", err: fail(c, "INSERT INTO n115_plain_p (id, email, age) VALUES (5, 'c@example.com', -1)").await },
        Seen { scenario: "fkMissing", expect: "foreignKey", err: fail(c, "INSERT INTO n115_plain_c (id, p_id) VALUES (2, 999)").await },
        Seen { scenario: "fkInUse", expect: "foreignKey", err: fail(c, "DELETE FROM n115_plain_p WHERE id = 1").await },
        Seen { scenario: "badValue", expect: "badValue", err: fail(c, "SELECT 'abc'::int").await },
        Seen { scenario: "outOfRange", expect: "outOfRange", err: fail(c, "UPDATE n115_plain_p SET small = 100000 WHERE id = 1").await },
        Seen { scenario: "syntax", expect: "syntax", err: fail(c, "SELEC 1").await },
        Seen { scenario: "noTable", expect: "noTable", err: fail(c, "SELECT * FROM n115_plain_nope").await },
        Seen { scenario: "noColumn", expect: "noColumn", err: fail(c, "SELECT nope FROM n115_plain_p").await },
        Seen {
            scenario: "readOnlyTx",
            expect: "readOnlyTx",
            err: fail(c, "BEGIN READ ONLY; UPDATE n115_plain_p SET age = 2 WHERE id = 1").await,
        },
    ];
    ok(c, "ROLLBACK").await;
    seen.push(Seen {
        scenario: "timeout",
        expect: "timeout",
        err: fail(c, "BEGIN; SET LOCAL statement_timeout = 50; SELECT pg_sleep(2)").await,
    });
    ok(c, "ROLLBACK").await;
    seen.push(Seen { scenario: "permission", expect: "permission", err: fail(c, "BEGIN; SET LOCAL ROLE pg_read_all_data; CREATE TABLE n115_plain_denied (x int)").await });
    ok(c, "ROLLBACK").await;
    // Lock timeout: one session holds the row, the other gives up after 100 ms.
    ok(c, "BEGIN; UPDATE n115_plain_p SET age = 3 WHERE id = 1").await;
    seen.push(Seen {
        scenario: "lockTimeout",
        expect: "lockTimeout",
        err: fail(d, "BEGIN; SET LOCAL lock_timeout = 100; UPDATE n115_plain_p SET age = 4 WHERE id = 1").await,
    });
    ok(d, "ROLLBACK").await;
    ok(c, "ROLLBACK").await;
    // Deadlock: each session holds one row and wants the other's.
    ok(c, "BEGIN; UPDATE n115_plain_p SET age = 5 WHERE id = 1").await;
    ok(d, "BEGIN; UPDATE n115_plain_p SET age = 5 WHERE id = 2").await;
    let (r1, r2) = tokio::join!(
        c.execute("UPDATE n115_plain_p SET age = 6 WHERE id = 2", 10),
        async {
            tokio::time::sleep(Duration::from_millis(200)).await;
            d.execute("UPDATE n115_plain_p SET age = 6 WHERE id = 1", 10).await
        }
    );
    let dead = [r1, r2].into_iter().find_map(DbResult::err).expect("one side deadlocked");
    seen.push(Seen { scenario: "deadlock", expect: "deadlock", err: dead });
    ok(c, "ROLLBACK").await;
    ok(d, "ROLLBACK").await;
    ok(c, cleanup).await;
    record("postgres", &seen);
}

// ---- MySQL -------------------------------------------------------------------------------

fn mysql_from(url: &str) -> (ConnectionConfig, Option<String>) {
    let (base, _) = url.split_once('?').unwrap_or((url, ""));
    let opts = mysql_async::Opts::from_url(base).expect("MySQL URL");
    let mut cfg = base_config(DbKind::Mysql);
    cfg.host = Some(opts.ip_or_hostname().to_owned());
    cfg.port = Some(opts.tcp_port());
    cfg.user = opts.user().map(str::to_owned);
    cfg.database = Some(opts.db_name().unwrap_or("dbclient").to_owned());
    (cfg, opts.pass().map(str::to_owned))
}

#[tokio::test]
async fn mysql_errors() {
    let Some(url) = env("TEST_MYSQL_URL") else { return skipped("mysql_errors", "TEST_MYSQL_URL") };
    let (cfg, pw) = mysql_from(&url);
    let a = connect(&cfg, pw.as_deref()).await;
    let b = connect(&cfg, pw.as_deref()).await;
    let c = a.relational().unwrap().as_ref();
    let d = b.relational().unwrap().as_ref();
    let cleanup = "DROP TABLE IF EXISTS n115_plain_c, n115_plain_p";
    ok(c, cleanup).await;
    ok(c, "CREATE TABLE n115_plain_p (id int PRIMARY KEY, email varchar(100) UNIQUE NOT NULL, age int, small smallint) ENGINE=InnoDB").await;
    ok(c, "CREATE TABLE n115_plain_c (id int PRIMARY KEY, p_id int, FOREIGN KEY (p_id) REFERENCES n115_plain_p(id)) ENGINE=InnoDB").await;
    ok(c, "INSERT INTO n115_plain_p (id, email, age) VALUES (1, 'a@example.com', 1), (2, 'b@example.com', 1)").await;
    ok(c, "INSERT INTO n115_plain_c (id, p_id) VALUES (1, 1)").await;
    ok(c, "SET SESSION sql_mode = 'STRICT_TRANS_TABLES'").await;
    let mut seen = vec![
        Seen { scenario: "unique", expect: "unique", err: fail(c, "INSERT INTO n115_plain_p (id, email) VALUES (3, 'a@example.com')").await },
        Seen { scenario: "notNull", expect: "notNull", err: fail(c, "INSERT INTO n115_plain_p (id, email) VALUES (4, NULL)").await },
        Seen { scenario: "fkMissing", expect: "fkMissing", err: fail(c, "INSERT INTO n115_plain_c (id, p_id) VALUES (2, 999)").await },
        Seen { scenario: "fkInUse", expect: "fkInUse", err: fail(c, "DELETE FROM n115_plain_p WHERE id = 1").await },
        Seen { scenario: "badValue", expect: "badValue", err: fail(c, "UPDATE n115_plain_p SET age = 'abc' WHERE id = 1").await },
        Seen { scenario: "outOfRange", expect: "outOfRange", err: fail(c, "UPDATE n115_plain_p SET small = 100000 WHERE id = 1").await },
        Seen { scenario: "syntax", expect: "syntax", err: fail(c, "SELEC 1").await },
        Seen { scenario: "noTable", expect: "noTable", err: fail(c, "SELECT * FROM n115_plain_nope").await },
        Seen { scenario: "noColumn", expect: "noColumn", err: fail(c, "SELECT nope FROM n115_plain_p").await },
    ];
    ok(c, "START TRANSACTION READ ONLY").await;
    seen.push(Seen { scenario: "readOnlyTx", expect: "readOnlyTx", err: fail(c, "UPDATE n115_plain_p SET age = 2 WHERE id = 1").await });
    ok(c, "ROLLBACK").await;
    // Lock wait timeout (1 s): one session holds the row.
    ok(c, "START TRANSACTION").await;
    ok(c, "UPDATE n115_plain_p SET age = 3 WHERE id = 1").await;
    ok(d, "SET SESSION innodb_lock_wait_timeout = 1").await;
    seen.push(Seen { scenario: "lockTimeout", expect: "lockTimeout", err: fail(d, "UPDATE n115_plain_p SET age = 4 WHERE id = 1").await });
    ok(c, "ROLLBACK").await;
    // Deadlock.
    ok(c, "START TRANSACTION").await;
    ok(c, "UPDATE n115_plain_p SET age = 5 WHERE id = 1").await;
    ok(d, "START TRANSACTION").await;
    ok(d, "UPDATE n115_plain_p SET age = 5 WHERE id = 2").await;
    let (r1, r2) = tokio::join!(
        c.execute("UPDATE n115_plain_p SET age = 6 WHERE id = 2", 10),
        async {
            tokio::time::sleep(Duration::from_millis(300)).await;
            d.execute("UPDATE n115_plain_p SET age = 6 WHERE id = 1", 10).await
        }
    );
    let dead = [r1, r2].into_iter().find_map(DbResult::err).expect("one side deadlocked");
    seen.push(Seen { scenario: "deadlock", expect: "deadlock", err: dead });
    ok(c, "ROLLBACK").await;
    ok(d, "ROLLBACK").await;
    // Permission: an account with no privileges on the table (needs root to create it).
    if let Some(root_url) = env("TEST_MYSQL_ROOT_URL") {
        let (rcfg, rpw) = mysql_from(&root_url);
        let r = connect(&rcfg, rpw.as_deref()).await;
        let rc = r.relational().unwrap().as_ref();
        let pass = format!("n115-{}", &uuid::Uuid::new_v4().simple().to_string()[..12]);
        ok(rc, "DROP USER IF EXISTS 'n115_plain_ro'@'%'").await;
        ok(rc, &format!("CREATE USER 'n115_plain_ro'@'%' IDENTIFIED BY '{pass}'")).await;
        let db = cfg.database.clone().unwrap_or_default();
        let mut ucfg = cfg.clone();
        ucfg.user = Some("n115_plain_ro".into());
        ucfg.database = None;
        let u = connect(&ucfg, Some(&pass)).await;
        let uc = u.relational().unwrap().as_ref();
        seen.push(Seen { scenario: "permission", expect: "permission", err: fail(uc, &format!("SELECT * FROM `{db}`.n115_plain_p")).await });
        drop(u);
        ok(rc, "DROP USER IF EXISTS 'n115_plain_ro'@'%'").await;
    } else {
        skipped("mysql_errors (permission)", "TEST_MYSQL_ROOT_URL");
    }
    // The same statements with the server's messages in German: the codes
    // don't change, so neither does the explanation. Recorded as its own fixture, which the
    // frontend test classifies with the same expectations.
    ok(c, "SET SESSION lc_messages = 'de_DE'").await;
    ok(c, "SET SESSION sql_mode = 'STRICT_TRANS_TABLES'").await;
    let german = vec![
        Seen { scenario: "unique", expect: "unique", err: fail(c, "INSERT INTO n115_plain_p (id, email) VALUES (3, 'a@example.com')").await },
        Seen { scenario: "notNull", expect: "notNull", err: fail(c, "INSERT INTO n115_plain_p (id, email) VALUES (4, NULL)").await },
        Seen { scenario: "fkMissing", expect: "fkMissing", err: fail(c, "INSERT INTO n115_plain_c (id, p_id) VALUES (2, 999)").await },
        Seen { scenario: "fkInUse", expect: "fkInUse", err: fail(c, "DELETE FROM n115_plain_p WHERE id = 1").await },
        Seen { scenario: "badValue", expect: "badValue", err: fail(c, "UPDATE n115_plain_p SET age = 'abc' WHERE id = 1").await },
        Seen { scenario: "outOfRange", expect: "outOfRange", err: fail(c, "UPDATE n115_plain_p SET small = 100000 WHERE id = 1").await },
        Seen { scenario: "syntax", expect: "syntax", err: fail(c, "SELEC 1").await },
        Seen { scenario: "noTable", expect: "noTable", err: fail(c, "SELECT * FROM n115_plain_nope").await },
        Seen { scenario: "noColumn", expect: "noColumn", err: fail(c, "SELECT nope FROM n115_plain_p").await },
    ];
    for g in &german {
        let en = seen.iter().find(|s| s.scenario == g.scenario).expect("the English run has it");
        assert_eq!((&g.err.code, &g.err.kind), (&en.err.code, &en.err.kind), "{}: code or kind changed with the language", g.scenario);
    }
    assert!(german.iter().zip(&seen).filter(|(g, e)| g.err.message != e.err.message).count() >= 5, "the messages really are in another language");
    ok(c, "SET SESSION lc_messages = 'en_US'").await;
    ok(c, cleanup).await;
    record("mysql", &seen);
    record_language("mysql", "de", &german);
}

// ---- MongoDB -----------------------------------------------------------------------------

#[tokio::test]
async fn mongodb_errors() {
    let Some(url) = env("TEST_MONGO_URL") else { return skipped("mongodb_errors", "TEST_MONGO_URL") };
    let (uri, pw) = db_client_lib::drivers::mongodb::split_uri_password(&url);
    let mut cfg = base_config(DbKind::Mongodb);
    cfg.uri = Some(uri);
    let any = connect(&cfg, pw.as_deref()).await;
    let AnyConnection::Document(c) = &any else { panic!("not a document connection") };
    let db = "n115_plain";
    let _ = c.execute(db, "db.dropDatabase()", 10).await;
    c.execute(db, r#"db.runCommand({ create: "v", validator: { $jsonSchema: { required: ["name"] } } })"#, 10).await.expect("create");
    c.insert(db, "u", r#"{ "_id": 1, "name": "a" }"#).await.expect("insert");
    let dup = c.insert(db, "u", r#"{ "_id": 1, "name": "b" }"#).await.expect_err("duplicate");
    let invalid = c.insert(db, "v", r#"{ "_id": 1 }"#).await.expect_err("validation");
    let parse = c.execute(db, r#"db.u.find({ "$nope": 1 })"#, 10).await.expect_err("bad operator");
    let seen = vec![
        Seen { scenario: "unique", expect: "uniqueDoc", err: dup },
        Seen { scenario: "check", expect: "check", err: invalid },
        Seen { scenario: "badQuery", expect: "mongoBadValue", err: parse },
    ];
    let _ = c.execute(db, "db.dropDatabase()", 10).await;
    record("mongodb", &seen);
}

// ---- Redis -------------------------------------------------------------------------------

#[tokio::test]
async fn redis_errors() {
    use redis::IntoConnectionInfo as _;
    let Some(url) = env("TEST_REDIS_URL") else { return skipped("redis_errors", "TEST_REDIS_URL") };
    let info = url.as_str().into_connection_info().expect("TEST_REDIS_URL");
    let mut cfg = base_config(DbKind::Redis);
    if let redis::ConnectionAddr::Tcp(host, port) = info.addr() {
        cfg.host = Some(host.clone());
        cfg.port = Some(*port);
    }
    let settings = info.redis_settings();
    cfg.user = settings.username().map(str::to_owned);
    let dbn = settings.db() as u32;
    cfg.database = Some(dbn.to_string());
    let any = connect(&cfg, settings.password()).await;
    let AnyConnection::KeyValue(c) = &any else { panic!("not a key-value connection") };
    let c: &Arc<dyn db_client_lib::drivers::KeyValueConnection> = c;
    let key = format!("n115_plain:{}", uuid::Uuid::new_v4().simple());
    c.command(dbn, &format!("SET {key} x")).await.expect("set");
    // The console shows a refused command as an error reply; the frontend explains it by its
    // first word (src/lib/plain/classify.ts redisReplyError), as for a DbError's code.
    let reply = |r: db_client_lib::drivers::keyvalue::CommandReply| match r.reply {
        db_client_lib::drivers::keyvalue::Resp::Error { v } => v,
        other => panic!("expected an error reply, got {other:?}"),
    };
    let wrong = reply(c.command(dbn, &format!("LPUSH {key} y")).await.expect("reply"));
    let noscript = reply(c.command(dbn, "EVALSHA 0000000000000000000000000000000000000000 0").await.expect("reply"));
    let args = reply(c.command(dbn, &format!("GET {key} extra")).await.expect("reply"));
    // Through the app's own write path (a DbError with the code), as the key view sees it.
    let write = c
        .write(dbn, &db_client_lib::drivers::keyvalue::WriteOp::ListPush { key: db_client_lib::drivers::keyvalue::KvBytes::text(key.clone()), values: vec![db_client_lib::drivers::keyvalue::KvBytes::text("y")], head: false })
        .await
        .expect_err("wrongtype write");
    let _ = c.command(dbn, &format!("DEL {key}")).await;
    let seen = vec![Seen { scenario: "wrongTypeWrite", expect: "wrongType", err: write }];
    for s in &seen {
        assert!(s.err.code.is_some(), "redis/{}: no code in {:?}", s.scenario, s.err);
    }
    let replies = [("wrongType", "wrongType", wrong), ("noScript", "noScript", noscript), ("err", "redisError", args)];
    for (_, _, v) in &replies {
        assert!(v.split(' ').next().is_some_and(|w| !w.is_empty() && w.chars().all(|c| c.is_ascii_uppercase())), "reply without a code word: {v}");
    }
    record_with("redis", &seen, &replies);
}
