//! Test data generation against real databases, through the functions the commands run
//! (`datagen::sql::{run, preview}`, `commands::datagen::{plan_in, preview_in, mongo_infer_in}`):
//!
//! - several related tables at once: parents first, foreign keys from the referenced rows,
//!   joint primary keys of link tables, unique columns never repeating (also against rows
//!   already in the table), CHECK lists and ranges, lengths, ENUM / PostgreSQL enum types,
//!   identity / auto-increment / generated columns left out;
//! - the same seed gives the same rows, and the preview is the first rows of the run;
//! - stopping rolls everything back (one transaction) or keeps the committed batches;
//! - a row the database rejects: "stop" names it and rolls back, "skip" leaves it out;
//! - too few distinct values for a unique column: a clear error before inserting;
//! - production connections are refused by the backend;
//! - MongoDB: a template inferred from sampled documents, nested documents and arrays, a
//!   failing insert deleting what the run inserted; Redis: every type, TTLs, and a cluster
//!   (keys spread over the masters by slot).
//!
//! SQLite always runs (temporary files). PostgreSQL with `TEST_PG_URL` (schema
//! `dg_test_<random>`), MySQL with `TEST_MYSQL_URL` (tables `dg_test_<random>_…`), MongoDB with
//! `TEST_MONGO_URL` (database `dbclient_datagen_<random>`), Redis with `TEST_REDIS_URL` /
//! `TEST_REDIS_CLUSTER` (keys `dbclient-test:<random>:…`). Everything is dropped at the end,
//! also when an assertion fails.
//!
//! `perf_*` (ignored) insert 1,000,000 rows into a 10-column table with a unique index and a
//! foreign key (SQLite always, PostgreSQL / MySQL with their variables), 100,000 MongoDB
//! documents and 100,000 Redis keys, printing the time and the peak memory:
//! `cargo test --release --test datagen perf -- --ignored --nocapture`.
// Tests start their own tasks and threads, outside any agent call (no language scope to keep).
#![allow(clippy::disallowed_methods)]

use std::panic::AssertUnwindSafe;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures_util::FutureExt;

use db_client_lib::commands::datagen::{mongo_infer_in, plan_in, preview_in};
use db_client_lib::datagen::gen::{Gen, Locale};
use db_client_lib::datagen::mongo::{self as mongo_gen, MongoRequest};
use db_client_lib::datagen::redis::{self as redis_gen, KeyType, RedisRequest};
use db_client_lib::datagen::rows::ColumnSpec;
use db_client_lib::datagen::sql::{self, Commit, OnError, SqlRequest, TableRequest};
use db_client_lib::drivers::keyvalue::Resp;
use db_client_lib::drivers::{
    AnyConnection, DbKind, KeyValueConnection, RelationalConnection, TableRef,
};
use db_client_lib::ssh::known_hosts::KnownHosts;
use db_client_lib::ssh::SshEnv;
use db_client_lib::state::AppState;
use db_client_lib::store::config::{
    ConfigStore, ConnectionConfig, Environment, RedisMode, RedisTopology, SslMode,
};
use db_client_lib::store::favorites::Favorites;
use db_client_lib::store::history::History;
use db_client_lib::store::secrets::Secrets;
use db_client_lib::store::settings::Settings;
use db_client_lib::transfer::job::Job;
use db_client_lib::value::Cell;

struct Env {
    state: AppState,
    dir: PathBuf,
}

impl Drop for Env {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn env() -> Env {
    let dir = std::env::temp_dir().join(format!("dbclient-dg-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let store = ConfigStore::load(&dir).unwrap();
    let secrets = Secrets::dev_file(dir.join("passwords.json"));
    let ssh = Arc::new(SshEnv::new(KnownHosts {
        read_only: vec![],
        app_file: dir.join("known_hosts"),
    }));
    let settings = Settings::load(&dir);
    let history = History::open(&dir, settings.clone()).unwrap();
    let favorites = Favorites::load(&dir);
    Env {
        state: AppState::new(store, secrets, ssh, history, favorites, settings),
        dir,
    }
}

fn config(kind: DbKind) -> ConnectionConfig {
    ConnectionConfig {
        id: String::new(),
        name: format!("{kind:?} datagen test"),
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

fn pg_from_env() -> Option<(ConnectionConfig, Option<String>)> {
    let url = std::env::var("TEST_PG_URL")
        .ok()
        .filter(|u| !u.is_empty())?;
    let parsed: tokio_postgres::Config = url.parse().expect("TEST_PG_URL");
    let mut cfg = config(DbKind::Postgres);
    cfg.host = Some(match parsed.get_hosts().first() {
        Some(tokio_postgres::config::Host::Tcp(h)) => h.clone(),
        _ => "localhost".into(),
    });
    cfg.port = parsed.get_ports().first().copied();
    cfg.user = parsed.get_user().map(str::to_owned);
    cfg.database = parsed.get_dbname().map(str::to_owned);
    cfg.ssl_mode = Some(SslMode::Prefer);
    Some((
        cfg,
        parsed
            .get_password()
            .map(|p| String::from_utf8_lossy(p).into_owned()),
    ))
}

fn mysql_from_env() -> Option<(ConnectionConfig, Option<String>)> {
    let url = std::env::var("TEST_MYSQL_URL")
        .ok()
        .filter(|u| !u.is_empty())?;
    let (base, _) = url.split_once('?').unwrap_or((&url, ""));
    let opts = mysql_async::Opts::from_url(base).expect("TEST_MYSQL_URL");
    let mut cfg = config(DbKind::Mysql);
    cfg.host = Some(opts.ip_or_hostname().to_owned());
    cfg.port = Some(opts.tcp_port());
    cfg.user = opts.user().map(str::to_owned);
    cfg.database = Some(opts.db_name().unwrap_or("dbclient").to_owned());
    Some((cfg, opts.pass().map(str::to_owned)))
}

fn mongo_from_env() -> Option<(ConnectionConfig, Option<String>)> {
    let url = std::env::var("TEST_MONGO_URL")
        .ok()
        .filter(|u| !u.is_empty())?;
    let (uri, password) = db_client_lib::drivers::mongodb::split_uri_password(&url);
    let mut cfg = config(DbKind::Mongodb);
    cfg.uri = Some(uri);
    Some((cfg, password))
}

fn redis_from_env(var: &str, cluster: bool) -> Option<(ConnectionConfig, Option<String>, u32)> {
    use redis::IntoConnectionInfo;
    let url = std::env::var(var).ok().filter(|u| !u.is_empty())?;
    let info = url.as_str().into_connection_info().expect(var);
    let (host, port) = match info.addr() {
        redis::ConnectionAddr::Tcp(h, p) => (h.clone(), *p),
        other => panic!("unsupported address {other:?}"),
    };
    let s = info.redis_settings();
    let mut cfg = config(DbKind::Redis);
    cfg.user = s.username().map(str::to_owned);
    if cluster {
        cfg.redis = Some(RedisTopology {
            mode: RedisMode::Cluster,
            nodes: vec![format!("{host}:{port}")],
            master_name: None,
        });
    } else {
        cfg.host = Some(host);
        cfg.port = Some(port);
        cfg.database = Some(s.db().to_string());
    }
    let db = if cluster { 0 } else { s.db() as u32 };
    Some((cfg, s.password().map(str::to_owned), db))
}

async fn add(env: &Env, cfg: ConnectionConfig, pw: Option<String>) -> String {
    let id = env.state.store.upsert(cfg).await.unwrap().id;
    if let Some(pw) = pw {
        env.state.remember_password(&id, pw).await;
    }
    id
}

fn suffix() -> String {
    uuid::Uuid::new_v4().simple().to_string()[..8].to_owned()
}

async fn guarded<F, C>(body: F, cleanup: C)
where
    F: std::future::Future<Output = ()>,
    C: std::future::Future<Output = ()>,
{
    let r = AssertUnwindSafe(body).catch_unwind().await;
    cleanup.await;
    if let Err(p) = r {
        std::panic::resume_unwind(p);
    }
}

type Conn = Arc<dyn RelationalConnection>;

async fn open(env: &Env, id: &str, db: Option<&str>) -> Conn {
    match env.state.open_dedicated(id, db).await.expect("connect") {
        AnyConnection::Relational(c) => c,
        _ => panic!("not relational"),
    }
}

async fn exec(c: &Conn, sql: &str) {
    if let Err(e) = c.execute(sql, 1000).await {
        panic!("{sql}\n→ {e:?}");
    }
}

async fn rows(c: &Conn, sql: &str) -> Vec<Vec<String>> {
    match c.execute(sql, 2_000_000).await {
        Ok(mut r) => r
            .pop()
            .map(|r| r.rows)
            .unwrap_or_default()
            .into_iter()
            .map(|row| {
                row.into_iter()
                    .map(|c| match c {
                        Cell::Text(s) => s,
                        Cell::Null => "NULL".into(),
                        other => format!("{other:?}"),
                    })
                    .collect()
            })
            .collect(),
        Err(e) => panic!("{sql}\n→ {e:?}"),
    }
}

async fn count(c: &Conn, sql: &str) -> u64 {
    rows(c, sql).await[0][0].parse().unwrap()
}

fn tref(database: &str, schema: Option<&str>, name: &str) -> TableRef {
    TableRef {
        database: database.into(),
        schema: schema.map(str::to_owned),
        name: name.into(),
    }
}

fn treq(table: TableRef, rows: u64, columns: Vec<ColumnSpec>) -> TableRequest {
    TableRequest {
        table,
        rows,
        columns,
    }
}

fn spec(name: &str, gen: Gen) -> ColumnSpec {
    ColumnSpec {
        name: name.into(),
        gen,
        null_ratio: 0.0,
    }
}

fn request(tables: Vec<TableRequest>, seed: u64) -> SqlRequest {
    SqlRequest {
        tables,
        locale: Locale::Zh,
        seed: Some(seed),
        commit: Commit::All,
        on_error: OnError::Stop,
        batch_size: None,
    }
}

/// Runs a generation to the end.
async fn run(
    conn: &Conn,
    dialect: DbKind,
    req: &SqlRequest,
) -> Result<db_client_lib::transfer::job::Summary, db_client_lib::error::DbError> {
    sql::run(conn.clone(), dialect, req, &Job::quiet()).await
}

/// Runs a generation and stops it once `after` rows were inserted.
async fn run_and_stop(
    conn: &Conn,
    dialect: DbKind,
    req: &SqlRequest,
    after: u64,
) -> db_client_lib::error::DbError {
    let job = Job::quiet();
    let watcher = {
        let job = job.clone();
        tokio::spawn(async move {
            while job.snapshot().rows < after {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            job.cancel();
        })
    };
    let r = sql::run(conn.clone(), dialect, req, &job).await;
    watcher.abort();
    r.expect_err("stopped")
}

// ---------------------------------------------------------------------------------------
// SQLite
// ---------------------------------------------------------------------------------------

const SQLITE_SCHEMA: &[&str] = &[
    "CREATE TABLE users (id INTEGER PRIMARY KEY, email VARCHAR(60) NOT NULL UNIQUE, name TEXT NOT NULL, \
     phone TEXT, age INTEGER CHECK (age BETWEEN 18 AND 60), status TEXT NOT NULL CHECK (status IN ('new', 'active', 'banned')), \
     created_at DATETIME DEFAULT CURRENT_TIMESTAMP, code VARCHAR(8) UNIQUE)",
    "CREATE TABLE products (id INTEGER PRIMARY KEY AUTOINCREMENT, sku TEXT NOT NULL UNIQUE, title TEXT NOT NULL, \
     price DECIMAL(8,2) NOT NULL CHECK (price > 0))",
    "CREATE TABLE orders (id INTEGER PRIMARY KEY, user_id INTEGER NOT NULL REFERENCES users(id), total DECIMAL(10,2), note TEXT)",
    "CREATE TABLE order_items (order_id INTEGER NOT NULL REFERENCES orders(id), product_id INTEGER NOT NULL REFERENCES products(id), \
     qty INTEGER NOT NULL CHECK (qty > 0), PRIMARY KEY (order_id, product_id))",
];

async fn sqlite_db(env: &Env, name: &str, prod: bool) -> (String, Conn) {
    let path = env.dir.join(format!("{name}.sqlite"));
    std::fs::File::create(&path).unwrap();
    let mut cfg = config(DbKind::Sqlite);
    cfg.name = name.into();
    cfg.file_path = Some(path.display().to_string());
    if prod {
        cfg.environment = Environment::Prod;
    }
    let id = add(env, cfg, None).await;
    let conn = open(env, &id, Some("main")).await;
    for s in SQLITE_SCHEMA {
        exec(&conn, s).await;
    }
    (id, conn)
}

fn shop_request(db: &str, seed: u64) -> SqlRequest {
    // Children first on purpose: the run orders them.
    request(
        vec![
            treq(tref(db, None, "order_items"), 3000, vec![]),
            treq(tref(db, None, "orders"), 2000, vec![]),
            treq(tref(db, None, "users"), 500, vec![]),
            treq(tref(db, None, "products"), 50, vec![]),
        ],
        seed,
    )
}

#[tokio::test]
async fn sqlite_related_tables() {
    let env = env();
    let (id, conn) = sqlite_db(&env, "shop", false).await;
    let d = DbKind::Sqlite;

    // What the dialog shows: the generator picked per column.
    let plans = plan_in(
        &env.state,
        &id,
        "main",
        &[
            tref("main", None, "users"),
            tref("main", None, "order_items"),
        ],
        Locale::Zh,
    )
    .await
    .unwrap();
    let users = &plans[0];
    let pick = |n: &str| users.columns.iter().find(|c| c.name == n).unwrap();
    assert_eq!(pick("id").suggested, Gen::Skip);
    assert_eq!(pick("id").auto.as_deref(), Some("rowid"));
    assert_eq!(pick("email").suggested, Gen::Email);
    assert_eq!(pick("age").suggested, Gen::Int { min: 18, max: 60 });
    assert_eq!(pick("status").values, ["new", "active", "banned"]);
    assert!(matches!(pick("created_at").suggested, Gen::DateTime { .. }));
    assert_eq!(pick("phone").suggested, Gen::Phone);
    assert!(pick("phone").suggested_null > 0.0);
    let items = &plans[1];
    assert!(items
        .columns
        .iter()
        .all(|c| c.name == "qty" || c.suggested == Gen::Foreign));
    assert_eq!(items.references, ["orders", "products"]);

    // Preview: parents first, 20 rows, placeholders where the parent is still empty.
    let req = shop_request("main", 42);
    let pv = preview_in(&env.state, &id, "main", &req).await.unwrap();
    let names: Vec<&str> = pv.iter().map(|p| p.table.name.as_str()).collect();
    let at = |n: &str| names.iter().position(|x| *x == n).unwrap();
    assert!(
        at("users") < at("orders")
            && at("orders") < at("order_items")
            && at("products") < at("order_items"),
        "{names:?}"
    );
    assert!(
        pv.iter().all(|p| p.error.is_none() && p.rows.len() == 20),
        "{pv:?}"
    );
    let oi = &pv[at("order_items")];
    assert!(
        oi.rows[0][0].as_deref().unwrap().contains("orders"),
        "{:?}",
        oi.rows[0]
    );

    let started = Instant::now();
    let summary = run(&conn, d, &req).await.unwrap();
    eprintln!("sqlite: {} rows in {:?}", summary.rows, started.elapsed());
    assert_eq!(summary.rows, 5550);
    assert!(summary.notes.iter().any(|n| n.contains("种子 42")));
    assert_eq!(count(&conn, "SELECT count(*) FROM users").await, 500);
    assert_eq!(count(&conn, "SELECT count(*) FROM order_items").await, 3000);
    assert_eq!(
        count(&conn, "SELECT count(DISTINCT email) FROM users").await,
        500
    );
    assert_eq!(
        count(&conn, "SELECT count(DISTINCT code) FROM users").await,
        count(&conn, "SELECT count(code) FROM users").await
    );
    assert_eq!(
        count(
            &conn,
            "SELECT count(*) FROM users WHERE length(code) > 8 OR length(email) > 60"
        )
        .await,
        0
    );
    assert_eq!(
        count(
            &conn,
            "SELECT count(*) FROM users WHERE age NOT BETWEEN 18 AND 60"
        )
        .await,
        0
    );
    assert_eq!(
        count(
            &conn,
            "SELECT count(*) FROM users WHERE status NOT IN ('new', 'active', 'banned')"
        )
        .await,
        0
    );
    assert_eq!(
        count(&conn, "SELECT count(*) FROM products WHERE price <= 0").await,
        0
    );
    assert!(rows(&conn, "PRAGMA foreign_key_check").await.is_empty());
    let nulls = count(&conn, "SELECT count(*) FROM users WHERE phone IS NULL").await;
    assert!((10..120).contains(&nulls), "{nulls}");
    // Chinese names and mobile numbers.
    let r = rows(
        &conn,
        "SELECT name, phone FROM users WHERE phone IS NOT NULL LIMIT 1",
    )
    .await;
    assert!(!r[0][0].is_ascii(), "{r:?}");
    assert_eq!(r[0][1].len(), 11);

    // The preview was the start of the run.
    let first = rows(&conn, "SELECT email, name FROM users ORDER BY id LIMIT 20").await;
    let pu = &pv[at("users")];
    let cols = &pv[at("users")].columns;
    let (e, n) = (
        cols.iter().position(|c| c == "email").unwrap(),
        cols.iter().position(|c| c == "name").unwrap(),
    );
    for (got, shown) in first.iter().zip(&pu.rows) {
        assert_eq!(&got[0], shown[e].as_ref().unwrap());
        assert_eq!(&got[1], shown[n].as_ref().unwrap());
    }

    // Same seed, same data, in another file.
    let (_, other) = sqlite_db(&env, "shop2", false).await;
    run(&other, d, &shop_request("main", 42)).await.unwrap();
    for t in ["users", "products", "orders", "order_items"] {
        let q = format!("SELECT * FROM {t} ORDER BY rowid");
        let (a, b) = (rows(&conn, &q).await, rows(&other, &q).await);
        // created_at is random too; everything must match.
        assert_eq!(a, b, "{t}");
    }

    // Again with the same seed into a table with rows: unique values skip the existing ones.
    let again = request(vec![treq(tref("main", None, "users"), 300, vec![])], 42);
    run(&conn, d, &again).await.unwrap();
    assert_eq!(
        count(&conn, "SELECT count(DISTINCT email) FROM users").await,
        800
    );
    assert_eq!(count(&conn, "SELECT max(id) FROM users").await, 800);

    // Stop: one transaction rolls everything back.
    let before = count(&conn, "SELECT count(*) FROM orders").await;
    let mut big = request(
        vec![treq(tref("main", None, "orders"), 2_000_000, vec![])],
        7,
    );
    big.batch_size = Some(2000);
    let e = run_and_stop(&conn, d, &big, 4000).await;
    assert_eq!(e.code.as_deref(), Some("CANCELLED"));
    assert_eq!(count(&conn, "SELECT count(*) FROM orders").await, before);
    // One transaction per batch: committed batches stay.
    big.commit = Commit::Batch;
    let e = run_and_stop(&conn, d, &big, 4000).await;
    assert!(e.message.contains("已提交"), "{e:?}");
    let after = count(&conn, "SELECT count(*) FROM orders").await;
    assert!(
        after >= before + 4000 && after % 2000 == before % 2000,
        "{before} → {after}"
    );
}

#[tokio::test]
async fn sqlite_rejected_rows_and_limits() {
    let env = env();
    let (id, conn) = sqlite_db(&env, "rules", false).await;
    let d = DbKind::Sqlite;
    exec(&conn, "CREATE TABLE even (id INTEGER PRIMARY KEY, n INTEGER NOT NULL CHECK (n % 2 = 0), label TEXT)").await;
    let t = tref("main", None, "even");
    let cols = vec![
        spec("n", Gen::Int { min: 1, max: 1000 }),
        spec("label", Gen::Fixed { value: "x".into() }),
    ];

    // Stop: the first rejected row is named, nothing stays.
    let e = run(
        &conn,
        d,
        &request(vec![treq(t.clone(), 200, cols.clone())], 3),
    )
    .await
    .unwrap_err();
    assert!(
        e.message.starts_with("第 ")
            && e.message.contains("行插入失败")
            && e.message.contains("CHECK"),
        "{e:?}"
    );
    assert!(e.detail.as_deref().unwrap().contains("n = "), "{e:?}");
    assert_eq!(count(&conn, "SELECT count(*) FROM even").await, 0);

    // Skip: the rest goes in, the reasons are in the summary.
    let mut req = request(vec![treq(t.clone(), 200, cols.clone())], 3);
    req.on_error = OnError::Skip;
    req.batch_size = Some(50);
    let s = run(&conn, d, &req).await.unwrap();
    assert_eq!(s.rows + s.skipped, 200);
    assert!(s.rows > 50 && s.skipped > 50, "{s:?}");
    assert!(s.notes.iter().any(|n| n.contains("CHECK")), "{:?}", s.notes);
    assert_eq!(count(&conn, "SELECT count(*) FROM even").await, s.rows);
    assert_eq!(
        count(&conn, "SELECT count(*) FROM even WHERE n % 2 <> 0").await,
        0
    );

    // Too few distinct values for a unique column: before anything is inserted.
    let codes = request(
        vec![treq(
            tref("main", None, "users"),
            6,
            vec![spec("code", Gen::Int { min: 1, max: 5 })],
        )],
        1,
    );
    let pv = preview_in(&env.state, &id, "main", &codes).await.unwrap();
    let err = pv[0].error.as_ref().expect("preview error");
    assert!(err.message.contains("最多只有 5 个不同的值"), "{err:?}");
    let e = run(&conn, d, &codes).await.unwrap_err();
    assert!(
        e.message.contains("code") && e.message.contains("生成不了 6 行"),
        "{e:?}"
    );
    assert_eq!(count(&conn, "SELECT count(*) FROM users").await, 0);
    // Referenced table empty: a clear error.
    let e = run(
        &conn,
        d,
        &request(vec![treq(tref("main", None, "orders"), 1, vec![])], 1),
    )
    .await
    .unwrap_err();
    assert!(e.message.contains("users 没有数据"), "{e:?}");
    // At most 10 million rows.
    let e = run(
        &conn,
        d,
        &request(vec![treq(t.clone(), 10_000_001, vec![])], 1),
    )
    .await
    .unwrap_err();
    assert!(e.message.contains("最多 1,000 万行"), "{e:?}");
    // NULL on a NOT NULL column.
    let e = run(
        &conn,
        d,
        &request(vec![treq(t, 1, vec![spec("n", Gen::Null)])], 1),
    )
    .await
    .unwrap_err();
    assert!(e.message.contains("不能为空"), "{e:?}");
}

#[tokio::test]
async fn production_connections_are_refused() {
    let env = env();
    let (id, _conn) = sqlite_db(&env, "prod", true).await;
    let t = tref("main", None, "users");
    let e = plan_in(
        &env.state,
        &id,
        "main",
        std::slice::from_ref(&t),
        Locale::Zh,
    )
    .await
    .unwrap_err();
    assert!(e.message.contains("生产连接不能生成测试数据"), "{e:?}");
    let e = preview_in(
        &env.state,
        &id,
        "main",
        &request(vec![treq(t, 1, vec![])], 1),
    )
    .await
    .unwrap_err();
    assert!(e.message.contains("生产连接"), "{e:?}");
    let e = mongo_infer_in(&env.state, &id, "x", "y", Locale::Zh)
        .await
        .unwrap_err();
    assert!(e.message.contains("生产连接"), "{e:?}");
    let e = db_client_lib::commands::datagen::guard(&env.state, &id)
        .await
        .unwrap_err();
    assert!(e.message.contains("生产连接"), "{e:?}");
}

// ---------------------------------------------------------------------------------------
// PostgreSQL
// ---------------------------------------------------------------------------------------

#[tokio::test]
async fn postgres_types_and_keys() {
    let Some((cfg, pw)) = pg_from_env() else {
        eprintln!("TEST_PG_URL not set; skipping");
        return;
    };
    let env = env();
    let db = cfg.database.clone().unwrap_or_else(|| "dbclient".into());
    let id = add(&env, cfg, pw).await;
    let conn = open(&env, &id, Some(&db)).await;
    let s = format!("dg_test_{}", suffix());
    let body = async {
        for sql in [
            format!("CREATE SCHEMA {s}"),
            format!("CREATE TYPE {s}.mood AS ENUM ('happy', 'sad', 'ok')"),
            format!(
                "CREATE TABLE {s}.users (id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY, email varchar(40) NOT NULL UNIQUE, \
                 name text NOT NULL, mood {s}.mood NOT NULL, vip boolean NOT NULL DEFAULT false, balance numeric(8,2) CHECK (balance >= 0), \
                 client_ip inet, uid uuid NOT NULL UNIQUE, meta jsonb, born date, seen_at timestamptz, tags text[], \
                 level smallint CHECK (level BETWEEN 1 AND 5), status varchar(10) CHECK (status IN ('a', 'b')), \
                 name_len int GENERATED ALWAYS AS (length(name)) STORED, avatar bytea)"
            ),
            format!(
                "CREATE TABLE {s}.orders (id serial PRIMARY KEY, user_id bigint NOT NULL REFERENCES {s}.users(id), \
                 amount numeric(10,2) NOT NULL, created_at timestamp NOT NULL DEFAULT now(), note varchar(12))"
            ),
            format!("CREATE TABLE {s}.labels (order_id int REFERENCES {s}.orders(id), tag varchar(12), PRIMARY KEY (order_id, tag))"),
        ] {
            exec(&conn, &sql).await;
        }
        let t = |n: &str| tref(&db, Some(&s), n);
        let plans = plan_in(&env.state, &id, &db, &[t("users")], Locale::En)
            .await
            .unwrap();
        let pick = |n: &str| {
            plans[0]
                .columns
                .iter()
                .find(|c| c.name == n)
                .unwrap()
                .clone()
        };
        assert_eq!(pick("id").suggested, Gen::Skip);
        assert!(pick("name_len").generated);
        assert_eq!(pick("mood").values, ["happy", "sad", "ok"]);
        assert_eq!(pick("status").values, ["a", "b"]);
        assert_eq!(pick("uid").suggested, Gen::Uuid);
        assert_eq!(pick("client_ip").suggested, Gen::Ip);
        assert_eq!(pick("level").suggested, Gen::Int { min: 1, max: 5 });

        let mut req = request(
            vec![
                treq(t("labels"), 3000, vec![]),
                treq(
                    t("orders"),
                    5000,
                    vec![spec("note", Gen::Text { min: 5, max: 100 })],
                ),
                treq(t("users"), 2000, vec![]),
            ],
            11,
        );
        req.locale = Locale::En;
        let summary = run(&conn, DbKind::Postgres, &req).await.unwrap();
        assert_eq!(summary.rows, 10_000);
        let q = |sql: String| {
            let conn = conn.clone();
            async move { count(&conn, &sql).await }
        };
        assert_eq!(q(format!("SELECT count(*) FROM {s}.users")).await, 2000);
        assert_eq!(
            q(format!("SELECT count(DISTINCT email) FROM {s}.users")).await,
            2000
        );
        assert_eq!(
            q(format!(
                "SELECT count(*) FROM {s}.orders WHERE length(note) > 12"
            ))
            .await,
            0
        );
        assert_eq!(
            q(format!(
                "SELECT count(*) FROM {s}.users WHERE name_len <> length(name)"
            ))
            .await,
            0
        );
        assert_eq!(q(format!("SELECT count(*) FROM {s}.labels")).await, 3000);
        let r = rows(&conn, &format!("SELECT jsonb_typeof(meta), array_length(tags, 1) >= 1, avatar IS NOT NULL FROM {s}.users WHERE meta IS NOT NULL AND tags IS NOT NULL AND avatar IS NOT NULL LIMIT 1")).await;
        assert_eq!(r[0], ["object", "t", "t"]);
        // Identity values came from the database, unchanged by the run.
        assert_eq!(q(format!("SELECT max(id) FROM {s}.users")).await, 2000);
        // Stop inside one transaction: nothing stays.
        let mut big = request(vec![treq(t("orders"), 3_000_000, vec![])], 5);
        big.batch_size = Some(5000);
        let e = run_and_stop(&conn, DbKind::Postgres, &big, 10_000).await;
        assert_eq!(e.code.as_deref(), Some("CANCELLED"));
        assert_eq!(q(format!("SELECT count(*) FROM {s}.orders")).await, 5000);
    };
    let cleanup = async {
        exec(&conn, &format!("DROP SCHEMA IF EXISTS {s} CASCADE")).await;
    };
    guarded(body, cleanup).await;
}

// ---------------------------------------------------------------------------------------
// MySQL
// ---------------------------------------------------------------------------------------

#[tokio::test]
async fn mysql_types_and_keys() {
    let Some((cfg, pw)) = mysql_from_env() else {
        eprintln!("TEST_MYSQL_URL not set; skipping");
        return;
    };
    let env = env();
    let db = cfg.database.clone().unwrap();
    let id = add(&env, cfg, pw).await;
    let conn = open(&env, &id, Some(&db)).await;
    let p = format!("dg_test_{}", suffix());
    let (u, o) = (format!("{p}_u"), format!("{p}_o"));
    let body = async {
        exec(
            &conn,
            &format!(
                "CREATE TABLE `{u}` (id INT UNSIGNED AUTO_INCREMENT PRIMARY KEY, email VARCHAR(50) NOT NULL UNIQUE, \
                 name VARCHAR(6) NOT NULL, latin VARCHAR(30) CHARACTER SET latin1, gender ENUM('m','f') NOT NULL, \
                 vip TINYINT(1) NOT NULL, score TINYINT UNSIGNED, price DECIMAL(6,2) NOT NULL CHECK (price > 0), \
                 born DATE, at DATETIME, y YEAR, doc JSON, shout VARCHAR(20) AS (CONCAT(name, '!')) STORED, flag BIT(1), \
                 bio TEXT) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4"
            ),
        )
        .await;
        exec(
            &conn,
            &format!(
                "CREATE TABLE `{o}` (id BIGINT AUTO_INCREMENT PRIMARY KEY, u_id INT UNSIGNED NOT NULL, amount DECIMAL(10,2) NOT NULL, \
                 FOREIGN KEY (u_id) REFERENCES `{u}`(id)) ENGINE=InnoDB"
            ),
        )
        .await;
        let plans = plan_in(&env.state, &id, &db, &[tref(&db, None, &u)], Locale::Zh)
            .await
            .unwrap();
        let pick = |n: &str| {
            plans[0]
                .columns
                .iter()
                .find(|c| c.name == n)
                .unwrap()
                .clone()
        };
        assert_eq!(pick("id").suggested, Gen::Skip);
        assert_eq!(pick("vip").suggested, Gen::Bool { ratio: 0.5 });
        assert_eq!(pick("gender").values, ["m", "f"]);
        assert!(pick("latin").target.ascii_only);
        assert!(pick("shout").generated);
        assert_eq!(pick("name").target.max_len, Some(6));

        let mut req = request(
            vec![
                treq(tref(&db, None, &o), 3000, vec![]),
                treq(
                    tref(&db, None, &u),
                    1500,
                    vec![
                        spec("latin", Gen::Address),
                        spec("bio", Gen::Text { min: 50, max: 300 }),
                    ],
                ),
            ],
            9,
        );
        req.batch_size = Some(700);
        let s = run(&conn, DbKind::Mysql, &req).await.unwrap();
        assert_eq!(s.rows, 4500);
        assert_eq!(
            count(&conn, &format!("SELECT count(DISTINCT email) FROM `{u}`")).await,
            1500
        );
        assert_eq!(
            count(
                &conn,
                &format!("SELECT count(*) FROM `{u}` WHERE CHAR_LENGTH(name) > 6 OR price <= 0")
            )
            .await,
            0
        );
        assert!(
            count(
                &conn,
                &format!("SELECT count(*) FROM `{u}` WHERE latin IS NOT NULL")
            )
            .await
                > 0
        );
        assert_eq!(count(&conn, &format!("SELECT count(*) FROM `{o}` o LEFT JOIN `{u}` u ON u.id = o.u_id WHERE u.id IS NULL")).await, 0);
        let r = rows(
            &conn,
            &format!("SELECT JSON_TYPE(doc) FROM `{u}` WHERE doc IS NOT NULL LIMIT 1"),
        )
        .await;
        assert_eq!(r[0][0], "OBJECT");
        // Per-batch commits: a failure keeps the earlier batches and says so.
        let mut bad = request(
            vec![treq(
                tref(&db, None, &u),
                3000,
                vec![spec(
                    "price",
                    Gen::Decimal {
                        min: -50.0,
                        max: 50.0,
                        scale: Some(2),
                    },
                )],
            )],
            2,
        );
        bad.commit = Commit::Batch;
        bad.batch_size = Some(1);
        let e = run(&conn, DbKind::Mysql, &bad).await.unwrap_err();
        assert!(e.message.contains("行插入失败"), "{e:?}");
        let kept = count(&conn, &format!("SELECT count(*) FROM `{u}`")).await - 1500;
        if kept > 0 {
            assert!(
                e.hint.as_deref().unwrap_or("").contains("已经提交"),
                "{e:?}"
            );
        }
    };
    let cleanup = async {
        exec(&conn, &format!("DROP TABLE IF EXISTS `{o}`")).await;
        exec(&conn, &format!("DROP TABLE IF EXISTS `{u}`")).await;
    };
    guarded(body, cleanup).await;
}

// ---------------------------------------------------------------------------------------
// MongoDB
// ---------------------------------------------------------------------------------------

#[tokio::test]
async fn mongo_templates() {
    use mongodb::bson::{doc, Bson, Document};
    let Some((cfg, pw)) = mongo_from_env() else {
        eprintln!("TEST_MONGO_URL not set; skipping");
        return;
    };
    let env = env();
    let id = add(&env, cfg, pw).await;
    let conn = env.state.open_dedicated(&id, None).await.unwrap();
    let client = conn.document().unwrap().mongo_client().unwrap();
    let dbname = format!("dbclient_datagen_{}", suffix());
    let coll = client.database(&dbname).collection::<Document>("people");
    let body = async {
        let samples: Vec<Document> = (0..60)
            .map(|i| {
                doc! {
                    "name": format!("n{i}"),
                    "email": format!("p{i}@example.com"),
                    "age": 20 + i,
                    "status": if i % 3 == 0 { "new" } else { "done" },
                    "tags": ["a", "b"],
                    "address": {"city": "c", "zip": format!("{i:05}")},
                    "at": mongodb::bson::DateTime::from_millis(1_700_000_000_000),
                }
            })
            .collect();
        coll.insert_many(samples).await.unwrap();
        let inferred = mongo_infer_in(&env.state, &id, &dbname, "people", Locale::Zh)
            .await
            .unwrap();
        assert_eq!(inferred.sampled, 60);
        let t: serde_json::Value = serde_json::from_str(&inferred.template).unwrap();
        assert_eq!(t["email"], "{{email}}");
        assert_eq!(t["status"], "{{choice done|new}}");
        assert!(t["tags"]["$array"].is_array());
        assert!(t["address"].is_object());

        let req = MongoRequest {
            database: dbname.clone(),
            collection: "people".into(),
            template: inferred.template.clone(),
            count: 5000,
            locale: Locale::Zh,
            seed: Some(3),
            batch_size: Some(700),
            rollback: true,
        };
        let pv = mongo_gen::preview(&req, 20).unwrap();
        assert_eq!(pv.len(), 20);
        let s = mongo_gen::run(client.clone(), &req, &Job::quiet())
            .await
            .unwrap();
        assert_eq!(s.rows, 5000);
        assert_eq!(coll.count_documents(doc! {}).await.unwrap(), 5060);
        let d = coll.find_one(doc! {"age": {"$type": "int"}, "tags.0": {"$exists": true}, "address.city": {"$exists": true}}).await.unwrap().unwrap();
        assert!(matches!(
            d.get("at"),
            Some(Bson::DateTime(_)) | Some(Bson::Null)
        ));
        // A failing insert deletes what this run inserted.
        coll.create_index(
            mongodb::IndexModel::builder()
                .keys(doc! {"code": 1})
                .options(
                    mongodb::options::IndexOptions::builder()
                        .unique(true)
                        .sparse(true)
                        .build(),
                )
                .build(),
        )
        .await
        .unwrap();
        let bad = MongoRequest {
            template: r#"{"code": "{{choice A|B|C|D|E|F}}", "x": "{{int 1 9}}"}"#.into(),
            count: 3000,
            batch_size: Some(2),
            ..req.clone()
        };
        let e = mongo_gen::run(client.clone(), &bad, &Job::quiet())
            .await
            .unwrap_err();
        assert!(e.message.contains("插入失败"), "{e:?}");
        assert!(e.hint.as_deref().unwrap_or("").contains("已删掉"), "{e:?}");
        assert_eq!(coll.count_documents(doc! {}).await.unwrap(), 5060);
    };
    let cleanup = async {
        let _ = client.database(&dbname).drop().await;
    };
    guarded(body, cleanup).await;
}

// ---------------------------------------------------------------------------------------
// Redis
// ---------------------------------------------------------------------------------------

async fn kv_conn(
    env: &Env,
    var: &str,
    cluster: bool,
) -> Option<(Arc<dyn KeyValueConnection>, u32)> {
    let (cfg, pw, db) = redis_from_env(var, cluster)?;
    let id = add(env, cfg, pw).await;
    let conn = env.state.open_dedicated(&id, None).await.expect("connect");
    Some((conn.key_value().unwrap().clone(), db))
}

async fn cmd(kv: &Arc<dyn KeyValueConnection>, db: u32, line: &str) -> Resp {
    kv.command(db, line)
        .await
        .unwrap_or_else(|e| panic!("{line}: {e:?}"))
        .reply
}

fn int(r: &Resp) -> i64 {
    match r {
        Resp::Int { v } => v.parse().unwrap(),
        other => panic!("{other:?}"),
    }
}

async fn redis_cleanup(
    kv: &Arc<dyn KeyValueConnection>,
    db: u32,
    prefix: &str,
    n: u64,
    types: &[&str],
) {
    for t in types {
        for i in 1..=n {
            let _ = kv.command(db, &format!("DEL {prefix}:{t}:{i}")).await;
        }
    }
}

fn redis_req(db: u32, t: KeyType, pattern: String, count: u64, value: &str) -> RedisRequest {
    RedisRequest {
        db,
        key_type: t,
        pattern,
        count,
        start: 1,
        members_min: 3,
        members_max: 5,
        ttl_min: 100,
        ttl_max: 200,
        value: value.into(),
        locale: Locale::Zh,
        seed: Some(1),
        replace: false,
        batch_size: Some(40),
    }
}

#[tokio::test]
async fn redis_types_and_ttl() {
    let env = env();
    let Some((kv, db)) = kv_conn(&env, "TEST_REDIS_URL", false).await else {
        eprintln!("TEST_REDIS_URL not set; skipping");
        return;
    };
    let prefix = format!("dbclient-test:{}", suffix());
    let types = ["string", "hash", "list", "set", "zset", "stream"];
    let body = async {
        for (t, name) in [
            (KeyType::String, "string"),
            (KeyType::Hash, "hash"),
            (KeyType::List, "list"),
            (KeyType::Set, "set"),
            (KeyType::Zset, "zset"),
            (KeyType::Stream, "stream"),
        ] {
            let value = if matches!(t, KeyType::Hash | KeyType::Stream) {
                r#"{"name": "{{name}}", "age": "{{int 18 70}}"}"#
            } else {
                "{{email}}"
            };
            let req = redis_req(db, t, format!("{prefix}:{name}:{{seq}}"), 100, value);
            let s = redis_gen::run(kv.clone(), &req, &Job::quiet())
                .await
                .unwrap();
            assert_eq!(s.rows, 100, "{name}");
            let key = format!("{prefix}:{name}:7");
            match cmd(&kv, db, &format!("TYPE {key}")).await {
                Resp::Status { v } => assert_eq!(v, name),
                other => panic!("{other:?}"),
            }
            let ttl = int(&cmd(&kv, db, &format!("TTL {key}")).await);
            assert!((90..=200).contains(&ttl), "{ttl}");
            let len = match t {
                KeyType::Hash => int(&cmd(&kv, db, &format!("HLEN {key}")).await),
                KeyType::List => int(&cmd(&kv, db, &format!("LLEN {key}")).await),
                KeyType::Set => int(&cmd(&kv, db, &format!("SCARD {key}")).await),
                KeyType::Zset => int(&cmd(&kv, db, &format!("ZCARD {key}")).await),
                KeyType::Stream => int(&cmd(&kv, db, &format!("XLEN {key}")).await),
                KeyType::String => 1,
            };
            let want = if t == KeyType::Hash { 2..=2 } else { 1..=5 };
            assert!(want.contains(&len), "{name}: {len}");
        }
        // Existing keys are skipped unless overwriting.
        let req = redis_req(
            db,
            KeyType::String,
            format!("{prefix}:string:{{seq}}"),
            100,
            "{{email}}",
        );
        let s = redis_gen::run(kv.clone(), &req, &Job::quiet())
            .await
            .unwrap();
        assert_eq!((s.rows, s.skipped), (0, 100));
        let s = redis_gen::run(
            kv.clone(),
            &RedisRequest {
                replace: true,
                ..req
            },
            &Job::quiet(),
        )
        .await
        .unwrap();
        assert_eq!(s.rows, 100);
    };
    guarded(body, redis_cleanup(&kv, db, &prefix, 100, &types)).await;
}

/// A key whose first commands went in and a later one failed (here an account that may not set a
/// TTL: the list is written, its TTL refused) may be only partly written. The summary says so on
/// its own, naming the keys and what to do, and "not written" counts only the keys that weren't;
/// so does the headline's "skipped" (up to the first 2.0.0 fix it counted them too).
/// Before, they were counted as not written, and the lines under it then said they may be partly
/// written.
#[tokio::test]
async fn redis_keys_written_in_part_are_told_apart() {
    let env = env();
    let Some((cfg, pw, db)) = redis_from_env("TEST_REDIS_URL", false) else {
        eprintln!("SKIPPED redis_keys_written_in_part_are_told_apart: TEST_REDIS_URL is not set");
        return;
    };
    let owner = add(&env, cfg.clone(), pw).await;
    let owner = env.state.open_dedicated(&owner, None).await.expect("connect").key_value().unwrap().clone();
    let prefix = format!("dbclient-test:{}", suffix());
    let user = format!("v2_nottl_{}", suffix());
    let secret = format!("nottl-{}", suffix());
    cmd(&owner, db, &format!("ACL SETUSER {user} on >{secret} ~{prefix}:* +@all -pexpire -expire -pexpireat -expireat")).await;
    let mut limited = cfg.clone();
    limited.user = Some(user.clone());
    let limited = add(&env, limited, Some(secret)).await;
    let kv = env.state.open_dedicated(&limited, None).await.expect("connect").key_value().unwrap().clone();
    let body = async {
        cmd(&owner, db, &format!("RPUSH {prefix}:list:1 there")).await;
        let req = redis_req(db, KeyType::List, format!("{prefix}:list:{{seq}}"), 3, "{{email}}");
        let s = redis_gen::run(kv.clone(), &req, &Job::quiet()).await.unwrap();
        let notes = s.notes.join(" | ");
        // The headline's "skipped" counts only the key not written; the two partly written apart.
        assert_eq!((s.rows, s.skipped, s.partly), (0, 1, 2), "{notes}");
        let not = s.notes.iter().find(|n| n.contains("没写")).unwrap_or_else(|| panic!("{notes}"));
        assert!(not.starts_with("1 个没写：已存在的 key（选“覆盖”"), "{notes}");
        let partly = s.notes.iter().find(|n| n.contains("可能只写了一部分")).unwrap_or_else(|| panic!("{notes}"));
        assert!(partly.starts_with("2 个 key 可能只写了一部分") && partly.contains(&format!("{prefix}:list:2")) && partly.contains(&format!("{prefix}:list:3")) && partly.contains("覆盖"), "{notes}");
        assert!(!s.notes.iter().any(|n| n.starts_with(&format!("{prefix}:list:2"))), "listed again: {notes}");
        // Written, without its TTL.
        assert!(int(&cmd(&owner, db, &format!("LLEN {prefix}:list:2")).await) >= 3);
        assert_eq!(int(&cmd(&owner, db, &format!("TTL {prefix}:list:2")).await), -1);
    };
    let cleanup = async {
        redis_cleanup(&owner, db, &prefix, 3, &["list"]).await;
        let _ = owner.command(db, &format!("ACL DELUSER {user}")).await;
    };
    guarded(body, cleanup).await;
}

/// Runs `body` with every master behind `kv` (from variable `var`) out of memory (`maxmemory` 1
/// byte: deleting works, writing is refused), then lifts the limit, also when `body` fails.
async fn while_full<T>(kv: &Arc<dyn KeyValueConnection>, var: &str, body: impl std::future::Future<Output = T>) -> T {
    use redis::IntoConnectionInfo;
    let url = std::env::var(var).unwrap();
    let info = url.as_str().into_connection_info().unwrap();
    let pw = info.redis_settings().password().map(|p| format!(":{p}@")).unwrap_or_default();
    let mut masters: Vec<String> = kv.nodes().await.unwrap().into_iter().filter(|n| n.role == "master").map(|n| n.address).collect();
    if masters.is_empty() {
        let redis::ConnectionAddr::Tcp(h, p) = info.addr() else { panic!("{var}") };
        masters.push(format!("{h}:{p}"));
    }
    let limit = |n: u64| {
        let masters = masters.clone();
        let pw = pw.clone();
        async move {
            for m in masters {
                let mut c = redis::Client::open(format!("redis://{pw}{m}")).unwrap().get_multiplexed_async_connection().await.unwrap();
                let _: () = redis::cmd("CONFIG").arg("SET").arg("maxmemory").arg(n).query_async(&mut c).await.unwrap();
            }
        }
    };
    limit(1).await;
    let r = AssertUnwindSafe(body).catch_unwind().await;
    limit(0).await;
    r.unwrap_or_else(|p| std::panic::resume_unwind(p))
}

/// Overwriting existing keys with test data while the server is out of memory: each DEL goes
/// through, the write after it is refused, and the key that was there is gone. The summary counts
/// those apart from the keys that weren't generated (up to 2.0.0 both were counted as skipped, and
/// "skipped" read as if the keys were there as before), says their old values weren't backed up,
/// names the keys gone first, the first ten of each kind with the server's answer, then how many
/// more, and puts no mark of its own after the answer's full stop.
/// On one server and in a cluster of the test's own.
#[tokio::test]
async fn redis_overwritten_keys_the_server_wont_write_again_are_said_to_be_gone() {
    let env = env();
    for (var, cluster) in [("TEST_REDIS_OWN_URL", false), ("TEST_REDIS_CLUSTER_OWN", true)] {
        let Some((kv, db)) = kv_conn(&env, var, cluster).await else {
            eprintln!("SKIPPED redis_overwritten_keys_the_server_wont_write_again_are_said_to_be_gone with {var}: not set");
            continue;
        };
        let prefix = format!("dbclient-test:{}", suffix());
        let body = async {
            for i in 1..=12 {
                cmd(&kv, db, &format!("HSET {prefix}:hash:{i} f old")).await;
            }
            let mut req = redis_req(db, KeyType::Hash, format!("{prefix}:hash:{{seq}}"), 14, r#"{"name": "{{name}}"}"#);
            req.replace = true;
            let s = while_full(&kv, var, redis_gen::run(kv.clone(), &req, &Job::quiet())).await.unwrap();
            let v = serde_json::to_value(&s).unwrap();
            let notes = s.notes.join(" | ");
            assert_eq!((&v["rows"], &v["skipped"], &v["failed"], &v["lost"], v.get("partly")), (&0.into(), &0.into(), &2.into(), &12.into(), None), "{var}: {notes}");
            let at = |head: &str| s.notes.iter().position(|n| n.starts_with(head)).unwrap_or_else(|| panic!("{head} in {notes}"));
            let (gone_at, failed_at) = (at("12 个 key 原来的已经删掉，新的没写进去，现在库里没有了，原来的值也没有备份："), at("2 个 key 没有生成："));
            assert!(gone_at < failed_at, "the keys gone come first: {notes}");
            let gone = &s.notes[gone_at];
            assert!(gone.contains(&format!("{prefix}:hash:1：OOM")) && gone.ends_with("还有 2 个没有列出来"), "{gone}");
            let failed = &s.notes[failed_at];
            assert!(failed.contains(&format!("{prefix}:hash:13：OOM")) && failed.contains(&format!("{prefix}:hash:14：OOM")), "{failed}");
            assert!(!notes.contains("已存在的 key"), "nothing was skipped: {notes}");
            assert!(notes.contains("'maxmemory'."), "{notes}");
            for bad in ["'.；", "'.。", "'.;", "'..", "'.，"] {
                assert!(!notes.contains(bad), "{bad} in {notes}");
            }
            assert_eq!(int(&cmd(&kv, db, &format!("EXISTS {prefix}:hash:1")).await), 0);
        };
        guarded(body, redis_cleanup(&kv, db, &prefix, 14, &["hash"])).await;
    }
}

#[tokio::test]
async fn redis_cluster_by_slot() {
    let env = env();
    let Some((kv, _)) = kv_conn(&env, "TEST_REDIS_CLUSTER", true).await else {
        eprintln!("TEST_REDIS_CLUSTER not set; skipping");
        return;
    };
    let prefix = format!("dbclient-test:{}", suffix());
    let body = async {
        let req = redis_req(
            0,
            KeyType::Hash,
            format!("{prefix}:hash:{{seq}}"),
            600,
            r#"{"name": "{{name}}"}"#,
        );
        let s = redis_gen::run(kv.clone(), &req, &Job::quiet())
            .await
            .unwrap();
        assert_eq!(s.rows, 600);
        let spread = s
            .notes
            .iter()
            .find(|n| n.starts_with("按槽位分到"))
            .expect("spread note");
        assert!(spread.starts_with("按槽位分到 3 个主节点"), "{spread}");
        for i in [1, 77, 300, 600] {
            assert_eq!(
                int(&cmd(&kv, 0, &format!("EXISTS {prefix}:hash:{i}")).await),
                1
            );
        }
    };
    guarded(body, redis_cleanup(&kv, 0, &prefix, 600, &["hash"])).await;
}

// ---------------------------------------------------------------------------------------
// Performance (ignored by default)
// ---------------------------------------------------------------------------------------

/// Runs `f`, printing the time and this process's peak resident memory (sampled with `ps`).
async fn measure<T, F: std::future::Future<Output = T>>(what: &str, f: F) -> T {
    let stop = Arc::new(AtomicBool::new(false));
    let peak = Arc::new(AtomicU64::new(0));
    let sampler = {
        let (stop, peak) = (stop.clone(), peak.clone());
        std::thread::spawn(move || {
            let pid = std::process::id().to_string();
            while !stop.load(Ordering::Relaxed) {
                if let Ok(o) = std::process::Command::new("ps")
                    .args(["-o", "rss=", "-p", &pid])
                    .output()
                {
                    if let Ok(kb) = String::from_utf8_lossy(&o.stdout).trim().parse::<u64>() {
                        peak.fetch_max(kb, Ordering::Relaxed);
                    }
                }
                std::thread::sleep(Duration::from_millis(25));
            }
        })
    };
    let start = Instant::now();
    let r = f.await;
    let elapsed = start.elapsed();
    stop.store(true, Ordering::Relaxed);
    sampler.join().unwrap();
    eprintln!(
        "PERF {what}: {:.2} s, peak RSS {:.1} MiB",
        elapsed.as_secs_f64(),
        peak.load(Ordering::Relaxed) as f64 / 1024.0
    );
    r
}

/// Parent (1,000 rows) and a 10-column child with a unique index and a foreign key.
fn perf_ddl(d: DbKind, parent: &str, child: &str) -> Vec<String> {
    let (id, text) = match d {
        DbKind::Postgres => (
            "bigint GENERATED BY DEFAULT AS IDENTITY PRIMARY KEY",
            "text",
        ),
        DbKind::Mysql => ("BIGINT AUTO_INCREMENT PRIMARY KEY", "TEXT"),
        _ => ("INTEGER PRIMARY KEY", "TEXT"),
    };
    vec![
        format!("CREATE TABLE {parent} (id INT PRIMARY KEY, name VARCHAR(40) NOT NULL)"),
        format!(
            "CREATE TABLE {child} (id {id}, parent_id INT NOT NULL REFERENCES {parent}(id), email VARCHAR(80) NOT NULL, \
             name VARCHAR(40) NOT NULL, phone VARCHAR(20), amount DECIMAL(10,2) NOT NULL, qty INT NOT NULL, created_at TIMESTAMP NULL, \
             status VARCHAR(10) NOT NULL, note {text})"
        ),
        format!("CREATE UNIQUE INDEX {child}_email ON {child} (email)"),
    ]
}

/// 1,000,000 unless `DATAGEN_PERF_ROWS` says otherwise (to compare peak memory across sizes).
fn perf_rows() -> u64 {
    std::env::var("DATAGEN_PERF_ROWS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(1_000_000)
}

async fn perf_sql(
    conn: &Conn,
    d: DbKind,
    db: &str,
    schema: Option<&str>,
    parent: &str,
    child: &str,
) {
    let t = |n: &str| tref(db, schema, n);
    let mut req = request(
        vec![treq(
            t(parent),
            1000,
            vec![spec(
                "id",
                Gen::Sequence {
                    start: Some(1),
                    step: 1,
                },
            )],
        )],
        1,
    );
    run(conn, d, &req).await.unwrap();
    req.tables = vec![treq(
        t(child),
        perf_rows(),
        vec![
            spec(
                "status",
                Gen::Choice {
                    values: vec!["new".into(), "paid".into(), "shipped".into()],
                },
            ),
            spec("note", Gen::Text { min: 10, max: 60 }),
        ],
    )];
    let n = perf_rows();
    let s = measure(&format!("{d:?} {n} rows"), run(conn, d, &req))
        .await
        .unwrap();
    assert_eq!(s.rows, n);
    let qualified = match schema {
        Some(s) => format!("{s}.{child}"),
        None => child.to_owned(),
    };
    assert_eq!(
        count(conn, &format!("SELECT count(*) FROM {qualified}")).await,
        n
    );
}

#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn perf_sqlite_1m() {
    let env = env();
    let path = env.dir.join("perf.sqlite");
    std::fs::File::create(&path).unwrap();
    let mut cfg = config(DbKind::Sqlite);
    cfg.file_path = Some(path.display().to_string());
    let id = add(&env, cfg, None).await;
    let conn = open(&env, &id, Some("main")).await;
    for s in perf_ddl(DbKind::Sqlite, "perf_parent", "perf_rows") {
        exec(&conn, &s).await;
    }
    perf_sql(
        &conn,
        DbKind::Sqlite,
        "main",
        None,
        "perf_parent",
        "perf_rows",
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn perf_postgres_1m() {
    let Some((cfg, pw)) = pg_from_env() else {
        eprintln!("TEST_PG_URL not set; skipping");
        return;
    };
    let env = env();
    let db = cfg.database.clone().unwrap_or_else(|| "dbclient".into());
    let id = add(&env, cfg, pw).await;
    let conn = open(&env, &id, Some(&db)).await;
    let s = format!("dg_test_{}", suffix());
    let body = async {
        exec(&conn, &format!("CREATE SCHEMA {s}")).await;
        for sql in perf_ddl(
            DbKind::Postgres,
            &format!("{s}.perf_parent"),
            &format!("{s}.perf_rows"),
        ) {
            exec(
                &conn,
                &sql.replace(
                    &format!("INDEX {s}.perf_rows_email"),
                    "INDEX perf_rows_email",
                ),
            )
            .await;
        }
        perf_sql(
            &conn,
            DbKind::Postgres,
            &db,
            Some(&s),
            "perf_parent",
            "perf_rows",
        )
        .await;
    };
    guarded(body, async {
        exec(&conn, &format!("DROP SCHEMA IF EXISTS {s} CASCADE")).await;
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn perf_mysql_1m() {
    let Some((cfg, pw)) = mysql_from_env() else {
        eprintln!("TEST_MYSQL_URL not set; skipping");
        return;
    };
    let env = env();
    let db = cfg.database.clone().unwrap();
    let id = add(&env, cfg, pw).await;
    let conn = open(&env, &id, Some(&db)).await;
    let p = format!("dg_test_{}", suffix());
    let (parent, child) = (format!("{p}_parent"), format!("{p}_rows"));
    let body = async {
        for sql in perf_ddl(DbKind::Mysql, &parent, &child) {
            exec(&conn, &sql).await;
        }
        perf_sql(&conn, DbKind::Mysql, &db, None, &parent, &child).await;
    };
    guarded(body, async {
        exec(&conn, &format!("DROP TABLE IF EXISTS {child}")).await;
        exec(&conn, &format!("DROP TABLE IF EXISTS {parent}")).await;
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn perf_mongo_100k() {
    use mongodb::bson::Document;
    let Some((cfg, pw)) = mongo_from_env() else {
        eprintln!("TEST_MONGO_URL not set; skipping");
        return;
    };
    let env = env();
    let id = add(&env, cfg, pw).await;
    let conn = env.state.open_dedicated(&id, None).await.unwrap();
    let client = conn.document().unwrap().mongo_client().unwrap();
    let dbname = format!("dbclient_datagen_{}", suffix());
    let body = async {
        let req = MongoRequest {
            database: dbname.clone(),
            collection: "perf".into(),
            template: r#"{"name": "{{name}}", "email": "{{email}}", "age": "{{int 18 70}}", "status": "{{choice new|paid|shipped}}",
                "tags": {"$array": [0, 4], "of": "{{word}}"}, "address": {"city": "{{city}}", "street": "{{address}}"},
                "amount": "{{double 1 1000 2}}", "createdAt": "{{date}}"}"#
                .into(),
            count: 100_000,
            locale: Locale::Zh,
            seed: Some(1),
            batch_size: None,
            rollback: true,
        };
        let s = measure(
            "MongoDB 100,000 documents",
            mongo_gen::run(client.clone(), &req, &Job::quiet()),
        )
        .await
        .unwrap();
        assert_eq!(s.rows, 100_000);
        let n = client
            .database(&dbname)
            .collection::<Document>("perf")
            .estimated_document_count()
            .await
            .unwrap();
        assert_eq!(n, 100_000);
    };
    guarded(body, async {
        let _ = client.database(&dbname).drop().await;
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn perf_redis_100k() {
    for (var, cluster) in [("TEST_REDIS_URL", false), ("TEST_REDIS_CLUSTER", true)] {
        let env = env();
        let Some((kv, db)) = kv_conn(&env, var, cluster).await else {
            eprintln!("{var} not set; skipping");
            continue;
        };
        let prefix = format!("dbclient-test:{}", suffix());
        let body = async {
            let mut req = redis_req(
                db,
                KeyType::Hash,
                format!("{prefix}:h:{{seq}}"),
                100_000,
                r#"{"name": "{{name}}", "email": "{{email}}", "age": "{{int 18 70}}"}"#,
            );
            req.batch_size = None;
            let s = measure(
                &format!("Redis {var} 100,000 keys (hash)"),
                redis_gen::run(kv.clone(), &req, &Job::quiet()),
            )
            .await
            .unwrap();
            assert_eq!(s.rows, 100_000);
            let mut req = redis_req(
                db,
                KeyType::String,
                format!("{prefix}:s:{{seq}}"),
                100_000,
                "{{email}}",
            );
            req.batch_size = None;
            let s = measure(
                &format!("Redis {var} 100,000 keys (string)"),
                redis_gen::run(kv.clone(), &req, &Job::quiet()),
            )
            .await
            .unwrap();
            assert_eq!(s.rows, 100_000);
        };
        let cleanup = async {
            // UNLINK in pipelined batches through the console is slow; SCAN + DEL per key is fine for a perf run.
            for t in ["h", "s"] {
                let mut i = 1;
                while i <= 100_000 {
                    let keys: Vec<String> = (i..(i + 500).min(100_001))
                        .map(|k| format!("{prefix}:{t}:{k}"))
                        .collect();
                    for k in keys {
                        let _ = kv.command(db, &format!("UNLINK {k}")).await;
                    }
                    i += 500;
                }
            }
        };
        guarded(body, cleanup).await;
    }
}
