//! 外键显示关联的是什么 (1.15.0) against real databases:
//!
//! - the visible page's values, deduplicated, in **one** statement per referenced table (the
//!   lookup counter), values as bind parameters (a value that looks like SQL is just a value);
//! - read-only: a write through the same path is refused and changes nothing;
//! - sensitive columns never name rows (marked, derived, or looking sensitive like `email`,
//!   `phone`, `token`), also when the owner picks one;
//! - production off unless switched on; full mode off unless switched on (an upgraded user's
//!   first table sends no lookup);
//! - a lookup that waits on a lock gives up within the limit and shows nothing (no error);
//! - an account without SELECT on the referenced table gets nothing, silently;
//! - through PgBouncer in transaction mode no session state is left behind.
//!
//! SQLite always; PostgreSQL `TEST_PG_URL`, MySQL `TEST_MYSQL_URL` (+ `TEST_MYSQL_ROOT_URL` for
//! the privilege case), PgBouncer `TEST_PGBOUNCER_URL`; without one the test prints
//! `SKIPPED <test>: <variable> not set`. Everything created is named `n115_fk…` and removed.
// Tests start their own tasks and threads, outside any agent call.
#![allow(clippy::disallowed_methods)]

use std::io::Write as _;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use db_client_lib::agent::access::{ConnAccess, Sensitive};
use db_client_lib::ai::Ai;
use db_client_lib::commands::novice::{self as nv, FkPool, LabelDeps, LabelRequest, LabelStatus, LabelsOut};
use db_client_lib::drivers::{driver_for, AnyConnection, ConnectParams, DbKind, RelationalConnection};
use db_client_lib::novice::display::{Displays, TableDisplay};
use db_client_lib::novice::fklabels::{LAST_SENT, STATEMENTS};
use db_client_lib::ssh::known_hosts::KnownHosts;
use db_client_lib::ssh::SshEnv;
use db_client_lib::state::AppState;
use db_client_lib::store::config::{ConfigStore, ConnectionConfig, Environment, SslMode};
use db_client_lib::store::favorites::Favorites;
use db_client_lib::store::history::History;
use db_client_lib::store::secrets::Secrets;
use db_client_lib::store::settings::Settings;
use db_client_lib::store::virtual_relations::VirtualRelations;
use serde_json::json;
use std::sync::Arc;

fn skipped(test: &str, var: &str) {
    let _ = writeln!(std::io::stderr(), "SKIPPED {test}: {var} not set");
}

fn env(var: &str) -> Option<String> {
    std::env::var(var).ok().filter(|v| !v.is_empty())
}

fn suffix() -> String {
    uuid::Uuid::new_v4().simple().to_string()[..8].to_owned()
}

/// The lookup counter is global: tests that count run one at a time.
static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

struct Harness {
    dir: PathBuf,
    state: AppState,
    ai: Ai,
    vrels: VirtualRelations,
    pool: FkPool,
    displays: Displays,
    /// The interface mode for the default (simple: on except production; full: off).
    simple: std::cell::Cell<bool>,
}

impl Drop for Harness {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn harness() -> Harness {
    let dir = std::env::temp_dir().join(format!("n115-fk-{}", suffix()));
    std::fs::create_dir_all(&dir).unwrap();
    db_client_lib::platform::make_dir_private(&dir).unwrap();
    let store = ConfigStore::load(&dir).unwrap();
    let secrets = Secrets::dev_file(dir.join("passwords.json"));
    let ssh = Arc::new(SshEnv::new(KnownHosts { read_only: vec![], app_file: dir.join("known_hosts") }));
    let settings = Settings::load(&dir);
    let history = History::open(&dir, settings.clone()).unwrap();
    let favorites = Favorites::load(&dir);
    let state = AppState::new(store, secrets, ssh, history, favorites, settings);
    Harness { ai: Ai::open(&dir).unwrap(), vrels: VirtualRelations::load(&dir), pool: FkPool::default(), displays: Displays::new(&dir), simple: std::cell::Cell::new(true), state, dir }
}

impl Harness {
    fn deps(&self, marks: Vec<Sensitive>, switch: Option<bool>) -> LabelDeps<'_> {
        LabelDeps { state: &self.state, ai: &self.ai, vrels: &self.vrels, health: None, marks, pool: &self.pool, displays: &self.displays, switch, simple: self.simple.get() }
    }

    async fn add(&self, mut cfg: ConnectionConfig, password: Option<String>) -> ConnectionConfig {
        cfg.save_password = password.is_some();
        let saved = self.state.store.upsert(cfg).await.unwrap();
        if let Some(pw) = password {
            self.state.secrets.set_password(&saved.id, &pw).unwrap();
        }
        saved
    }

    async fn labels(&self, id: &str, db: &str, reqs: Vec<LabelRequest>, marks: Vec<Sensitive>, switch: Option<bool>) -> Vec<LabelsOut> {
        nv::labels_in(&self.deps(marks, switch), id, db.to_owned(), reqs).await.expect("lookups never fail")
    }
}

fn req(schema: Option<&str>, table: &str, key: &str, values: &[&str]) -> LabelRequest {
    LabelRequest { schema: schema.map(str::to_owned), table: table.into(), key_column: key.into(), values: values.iter().map(|v| json!(v)).collect() }
}

fn config(kind: DbKind) -> ConnectionConfig {
    let mut c: ConnectionConfig = serde_json::from_value(json!({"name": "n115 fk", "kind": kind})).unwrap();
    c.ssl_mode = Some(SslMode::Disable);
    c.environment = Environment::Test;
    c
}

fn mark(table: &str, name: &str) -> Sensitive {
    Sensitive { table: table.into(), name: name.into(), ..Default::default() }
}

async fn connect(cfg: &ConnectionConfig, password: Option<&str>) -> AnyConnection {
    driver_for(cfg.kind)
        .connect(ConnectParams { config: cfg, password, database: None, endpoint: None, tls_passphrase: None, found_rows: false, sentinel_password: None })
        .await
        .expect("connect")
}

async fn ok(c: &dyn RelationalConnection, sql: &str) {
    if let Err(e) = c.execute(sql, 100).await {
        panic!("{sql}: {e:?}");
    }
}

async fn count(c: &dyn RelationalConnection, sql: &str) -> String {
    let r = c.execute(sql, 10).await.unwrap();
    match r.first().and_then(|q| q.rows.first()).and_then(|row| row.first()) {
        Some(db_client_lib::value::Cell::Text(t)) => t.clone(),
        other => panic!("{sql}: {other:?}"),
    }
}

/// The shared tables (portable SQL; `ext` adds engine options).
async fn create(c: &dyn RelationalConnection, ext: &str) {
    for t in ["n115_fk_orders", "n115_fk_customers", "n115_fk_users", "n115_fk_secrets"] {
        ok(c, &format!("DROP TABLE IF EXISTS {t}")).await;
    }
    ok(c, &format!("CREATE TABLE n115_fk_customers (id INTEGER PRIMARY KEY, name VARCHAR(50), email VARCHAR(80), password_hash VARCHAR(80)){ext}")).await;
    ok(c, &format!("CREATE TABLE n115_fk_users (id INTEGER PRIMARY KEY, username VARCHAR(50), phone VARCHAR(30)){ext}")).await;
    ok(c, &format!("CREATE TABLE n115_fk_secrets (id INTEGER PRIMARY KEY, token VARCHAR(80), email VARCHAR(80)){ext}")).await;
    ok(c, &format!("CREATE TABLE n115_fk_orders (id INTEGER PRIMARY KEY, customer_id INTEGER REFERENCES n115_fk_customers(id), owner_id INTEGER, secret_id INTEGER){ext}")).await;
    ok(c, "INSERT INTO n115_fk_customers (id, name, email, password_hash) VALUES (1, 'Alice', 'a@example.com', 'x'), (2, 'Bob', 'b@example.com', 'y'), (3, 'Carol', 'c@example.com', 'z')").await;
    ok(c, "INSERT INTO n115_fk_users (id, username, phone) VALUES (1, 'alice_u', '555-0101'), (2, 'bob_u', '555-0102')").await;
    ok(c, "INSERT INTO n115_fk_secrets (id, token, email) VALUES (1, 'tok', 's@example.com')").await;
    ok(c, "INSERT INTO n115_fk_orders (id, customer_id, owner_id, secret_id) VALUES (1, 1, 1, 1), (2, 2, 2, 1)").await;
}

async fn drop_all(c: &dyn RelationalConnection) {
    for t in ["n115_fk_orders", "n115_fk_customers", "n115_fk_users", "n115_fk_secrets"] {
        let _ = c.execute(&format!("DROP TABLE IF EXISTS {t}"), 0).await;
    }
}

/// Everything except the lock and privilege cases, for one connection.
async fn common_checks(h: &Harness, cfg: &ConnectionConfig, db: &str, schema: Option<&str>, admin: &dyn RelationalConnection) {
    let id = cfg.id.as_str();
    // One statement for the page: duplicates and a value that looks like SQL are just values.
    let evil = "1); DROP TABLE n115_fk_customers; --";
    let before = STATEMENTS.load(Ordering::SeqCst);
    let out = h.labels(id, db, vec![req(schema, "n115_fk_customers", "id", &["1", "2", "2", "1", "999", evil])], vec![], None).await;
    assert_eq!(STATEMENTS.load(Ordering::SeqCst) - before, 1, "one statement per referenced table");
    let o = &out[0];
    assert_eq!(o.status, LabelStatus::Ok, "{o:?}");
    assert_eq!(o.label_column.as_deref(), Some("name"));
    assert_eq!(o.labels.get("1").map(String::as_str), Some("Alice"));
    assert_eq!(o.labels.get("2").map(String::as_str), Some("Bob"));
    assert!(!o.labels.contains_key("999") && !o.labels.contains_key(evil));
    assert_eq!(count(admin, "SELECT count(*) FROM n115_fk_customers").await, "3", "the table is still there");

    // What was sent: no value in the text, one bound parameter per distinct
    // value, and the placeholders match.
    let out = h.labels(id, db, vec![req(schema, "n115_fk_customers", "id", &["424242", "2", "424242", "73737373"])], vec![], None).await;
    assert_eq!(out[0].labels.get("2").map(String::as_str), Some("Bob"));
    let (sql, n) = LAST_SENT.lock().unwrap().clone().expect("a lookup was sent");
    assert_eq!(n, 3, "{sql}");
    for v in ["424242", "73737373"] {
        assert!(!sql.contains(v), "value {v} in the SQL text: {sql}");
    }
    let placeholders = if cfg.kind == DbKind::Postgres { (1..=n).filter(|i| sql.contains(&format!("${i}"))).count() } else { sql.matches('?').count() };
    assert_eq!(placeholders, n, "{sql}");

    // Two referenced tables (a declared key and a virtual relation's target): two statements.
    let before = STATEMENTS.load(Ordering::SeqCst);
    let out = h
        .labels(id, db, vec![req(schema, "n115_fk_customers", "id", &["3"]), req(schema, "n115_fk_users", "id", &["1", "2"])], vec![], None)
        .await;
    assert_eq!(STATEMENTS.load(Ordering::SeqCst) - before, 2);
    assert_eq!(out[0].labels.get("3").map(String::as_str), Some("Carol"));
    assert_eq!(out[1].label_column.as_deref(), Some("username"), "phone looks sensitive, username names the row");
    assert_eq!(out[1].labels.get("2").map(String::as_str), Some("bob_u"));

    // Nothing to look up: no statement.
    let before = STATEMENTS.load(Ordering::SeqCst);
    let out = h.labels(id, db, vec![req(schema, "n115_fk_customers", "id", &[])], vec![], None).await;
    assert_eq!(STATEMENTS.load(Ordering::SeqCst) - before, 0);
    assert_eq!(out[0].status, LabelStatus::Ok);

    // Only sensitive columns (token, email): nothing names the rows, and nothing is read.
    let before = STATEMENTS.load(Ordering::SeqCst);
    let out = h.labels(id, db, vec![req(schema, "n115_fk_secrets", "id", &["1"])], vec![], None).await;
    assert_eq!(out[0].status, LabelStatus::NoLabelColumn);
    assert!(out[0].labels.is_empty());
    assert_eq!(STATEMENTS.load(Ordering::SeqCst) - before, 0);

    // A column the owner marked sensitive is not used either (fresh pool: the marks are read anew).
    h.pool.forget(id).await;
    let out = h.labels(id, db, vec![req(schema, "n115_fk_customers", "id", &["1"])], vec![mark("n115_fk_customers", "name")], None).await;
    assert_eq!(out[0].status, LabelStatus::NoLabelColumn, "name is marked; email and password_hash look sensitive");
    assert!(!out[0].labels.values().any(|v| v.contains('@')), "never an email");
    h.pool.forget(id).await;

    // Choosing a column: allowed ones are saved, sensitive ones refused.
    let entry = |label: &str, table: &str| TableDisplay { schema: schema.map(str::to_owned), table: table.into(), label_column: Some(label.into()), columns: Default::default() };
    let err = nv::set_table_in(&h.deps(vec![], None), id, db, entry("token", "n115_fk_secrets")).await.expect_err("token refused");
    assert_eq!(err.code.as_deref(), Some("NOVICE_LABEL_REFUSED"));
    let err = nv::set_table_in(&h.deps(vec![], None), id, db, entry("email", "n115_fk_customers")).await.expect_err("email refused");
    assert_eq!(err.code.as_deref(), Some("NOVICE_LABEL_REFUSED"));
    nv::set_table_in(&h.deps(vec![], None), id, db, entry("username", "n115_fk_users")).await.expect("username allowed");
    let cands = nv::candidates_in(&h.deps(vec![], None), id, db, schema, "n115_fk_customers").await.unwrap();
    let refused = |n: &str| cands.iter().find(|c| c.name == n).and_then(|c| c.refused);
    assert!(refused("name").is_none());
    assert!(refused("email").is_some() && refused("password_hash").is_some() && refused("id").is_some());

    // Switched off: nothing is read.
    let before = STATEMENTS.load(Ordering::SeqCst);
    let out = h.labels(id, db, vec![req(schema, "n115_fk_customers", "id", &["1"])], vec![], Some(false)).await;
    assert_eq!(out[0].status, LabelStatus::Off);
    assert_eq!(STATEMENTS.load(Ordering::SeqCst) - before, 0);

    // Read-only: a write through the same connection and transaction is refused.
    let access = ConnAccess::default();
    let db_opt = if cfg.kind == DbKind::Sqlite { "main" } else { db };
    let wrote = nv::run_read_result(&h.state, &h.pool, cfg, &access, db_opt, "INSERT INTO n115_fk_users (id, username) VALUES (99, 'n115_write')", vec![]).await;
    let err = wrote.expect_err("a write must fail");
    // Refused because the transaction is read-only, not for another reason.
    match cfg.kind {
        DbKind::Postgres => assert_eq!(err.code.as_deref(), Some("25006"), "{err:?}"),
        DbKind::Mysql => assert_eq!(err.code.as_deref(), Some("1792 (25006)"), "{err:?}"),
        _ => {}
    }
    assert_eq!(count(admin, "SELECT count(*) FROM n115_fk_users").await, "2", "nothing was written");
    // And the pool still works afterwards.
    let out = h.labels(id, db, vec![req(schema, "n115_fk_customers", "id", &["1"])], vec![], None).await;
    assert_eq!(out[0].labels.get("1").map(String::as_str), Some("Alice"));
}

#[tokio::test]
async fn production_is_off_unless_switched_on() {
    let _s = SERIAL.lock().await;
    let h = harness();
    let path = h.dir.join("n115_fk.sqlite");
    std::fs::write(&path, b"").unwrap();
    let mut cfg = config(DbKind::Sqlite);
    cfg.file_path = Some(path.to_string_lossy().into_owned());
    let admin = connect(&cfg, None).await;
    create(admin.relational().unwrap().as_ref(), "").await;
    cfg.environment = Environment::Prod;
    let cfg = h.add(cfg, None).await;
    let before = STATEMENTS.load(Ordering::SeqCst);
    let out = h.labels(&cfg.id, "main", vec![req(None, "n115_fk_customers", "id", &["1"])], vec![], None).await;
    assert_eq!(out[0].status, LabelStatus::Off);
    assert_eq!(STATEMENTS.load(Ordering::SeqCst) - before, 0);
    let out = h.labels(&cfg.id, "main", vec![req(None, "n115_fk_customers", "id", &["1"])], vec![], Some(true)).await;
    assert_eq!(out[0].labels.get("1").map(String::as_str), Some("Alice"));
}

#[tokio::test]
async fn full_mode_is_off_unless_switched_on() {
    let _s = SERIAL.lock().await;
    let h = harness();
    h.simple.set(false);
    let path = h.dir.join("n115_fk.sqlite");
    std::fs::write(&path, b"").unwrap();
    let mut cfg = config(DbKind::Sqlite);
    cfg.file_path = Some(path.to_string_lossy().into_owned());
    let admin = connect(&cfg, None).await;
    create(admin.relational().unwrap().as_ref(), "").await;
    assert_ne!(cfg.environment, Environment::Prod);
    let cfg = h.add(cfg, None).await;
    *LAST_SENT.lock().unwrap() = None;
    let before = STATEMENTS.load(Ordering::SeqCst);
    let out = h.labels(&cfg.id, "main", vec![req(None, "n115_fk_customers", "id", &["1"])], vec![], None).await;
    assert_eq!(out[0].status, LabelStatus::Off);
    assert!(out[0].labels.is_empty());
    assert_eq!(STATEMENTS.load(Ordering::SeqCst) - before, 0, "no lookup sent");
    assert!(LAST_SENT.lock().unwrap().is_none(), "no SQL sent");
    // One click (the toolbar switch, remembered per connection) turns it on.
    let out = h.labels(&cfg.id, "main", vec![req(None, "n115_fk_customers", "id", &["1"])], vec![], Some(true)).await;
    assert_eq!(out[0].labels.get("1").map(String::as_str), Some("Alice"));
    // Simple mode: on by default for a connection that isn't production.
    h.simple.set(true);
    let out = h.labels(&cfg.id, "main", vec![req(None, "n115_fk_customers", "id", &["2"])], vec![], None).await;
    assert_eq!(out[0].labels.get("2").map(String::as_str), Some("Bob"));
}

#[tokio::test]
async fn sqlite_labels() {
    let _s = SERIAL.lock().await;
    let h = harness();
    let path = h.dir.join("n115_fk.sqlite");
    std::fs::write(&path, b"").unwrap();
    let mut cfg = config(DbKind::Sqlite);
    cfg.file_path = Some(path.to_string_lossy().into_owned());
    let admin = connect(&cfg, None).await;
    let a = admin.relational().unwrap().as_ref();
    create(a, "").await;
    let cfg = h.add(cfg, None).await;
    common_checks(&h, &cfg, "main", None, a).await;

    // A writer holding the file: the lookup gives up within the limit, shows nothing.
    let side = rusqlite::Connection::open(&path).unwrap();
    side.execute_batch("BEGIN EXCLUSIVE; UPDATE n115_fk_customers SET name = name;").unwrap();
    h.pool.forget(&cfg.id).await;
    let started = Instant::now();
    let out = h.labels(&cfg.id, "main", vec![req(None, "n115_fk_customers", "id", &["2"])], vec![], None).await;
    assert!(started.elapsed() < Duration::from_secs(4), "gave up in {:?}", started.elapsed());
    assert_eq!(out[0].status, LabelStatus::Unavailable);
    side.execute_batch("ROLLBACK").unwrap();
    let out = h.labels(&cfg.id, "main", vec![req(None, "n115_fk_customers", "id", &["2"])], vec![], None).await;
    assert_eq!(out[0].labels.get("2").map(String::as_str), Some("Bob"), "works again");
    drop_all(a).await;
}

fn pg_cfg(var: &str) -> Option<(ConnectionConfig, Option<String>)> {
    let url = env(var)?;
    let parsed: tokio_postgres::Config = url.parse().expect("PostgreSQL URL");
    let mut cfg = config(DbKind::Postgres);
    cfg.host = match parsed.get_hosts().first() {
        Some(tokio_postgres::config::Host::Tcp(h)) => Some(h.clone()),
        _ => Some("localhost".into()),
    };
    cfg.port = parsed.get_ports().first().copied();
    cfg.user = parsed.get_user().map(str::to_owned);
    cfg.database = parsed.get_dbname().map(str::to_owned);
    Some((cfg, parsed.get_password().map(|p| String::from_utf8_lossy(p).into_owned())))
}

#[tokio::test]
async fn postgres_labels() {
    let _s = SERIAL.lock().await;
    let Some((cfg, pw)) = pg_cfg("TEST_PG_URL") else { return skipped("postgres_labels", "TEST_PG_URL") };
    let h = harness();
    let admin = connect(&cfg, pw.as_deref()).await;
    let a = admin.relational().unwrap().as_ref();
    create(a, "").await;
    let db = cfg.database.clone().unwrap_or_default();
    let saved = h.add(cfg.clone(), pw.clone()).await;
    common_checks(&h, &saved, &db, Some("public"), a).await;

    // A lock that blocks reading: given up within the limit, nothing shown, no error.
    let locker = connect(&cfg, pw.as_deref()).await;
    let l = locker.relational().unwrap().as_ref();
    ok(l, "BEGIN; LOCK TABLE n115_fk_customers IN ACCESS EXCLUSIVE MODE").await;
    let started = Instant::now();
    let out = h.labels(&saved.id, &db, vec![req(Some("public"), "n115_fk_customers", "id", &["2"])], vec![], None).await;
    assert!(started.elapsed() < Duration::from_secs(4), "gave up in {:?}", started.elapsed());
    assert_eq!(out[0].status, LabelStatus::Unavailable);
    ok(l, "ROLLBACK").await;
    let out = h.labels(&saved.id, &db, vec![req(Some("public"), "n115_fk_customers", "id", &["2"])], vec![], None).await;
    assert_eq!(out[0].labels.get("2").map(String::as_str), Some("Bob"), "works again");

    // An account that may read orders but not customers: nothing, silently.
    let role = format!("n115_fk_low_{}", suffix());
    let pass = format!("n115-{}", suffix());
    ok(a, &format!("CREATE ROLE {role} LOGIN PASSWORD '{pass}'")).await;
    ok(a, &format!("GRANT USAGE ON SCHEMA public TO {role}")).await;
    ok(a, &format!("GRANT SELECT ON n115_fk_orders TO {role}")).await;
    let mut low = cfg.clone();
    low.user = Some(role.clone());
    let low = h.add(low, Some(pass)).await;
    let out = h.labels(&low.id, &db, vec![req(Some("public"), "n115_fk_customers", "id", &["1"])], vec![], None).await;
    // PostgreSQL lists the table but refuses the SELECT (42501): said to be a privilege matter.
    assert_eq!(out[0].status, LabelStatus::Denied, "{:?}", out[0]);
    assert!(out[0].labels.is_empty());
    h.pool.forget(&low.id).await;
    ok(a, &format!("REVOKE ALL ON n115_fk_orders FROM {role}")).await;
    ok(a, &format!("REVOKE USAGE ON SCHEMA public FROM {role}")).await;
    ok(a, &format!("DROP ROLE {role}")).await;
    drop_all(a).await;
}

#[tokio::test]
async fn pgbouncer_leaves_no_session_state() {
    let _s = SERIAL.lock().await;
    let Some((cfg, pw)) = pg_cfg("TEST_PGBOUNCER_URL") else { return skipped("pgbouncer_leaves_no_session_state", "TEST_PGBOUNCER_URL") };
    let h = harness();
    let mut cfg = cfg;
    cfg.transaction_pool = Some(true);
    let admin = connect(&cfg, pw.as_deref()).await;
    let a = admin.relational().unwrap().as_ref();
    create(a, "").await;
    let db = cfg.database.clone().unwrap_or_default();
    let saved = h.add(cfg.clone(), pw.clone()).await;
    for _ in 0..5 {
        let out = h.labels(&saved.id, &db, vec![req(Some("public"), "n115_fk_customers", "id", &["1", "2"])], vec![], None).await;
        assert_eq!(out[0].labels.len(), 2, "{:?}", out[0]);
    }
    // Read-only on a transaction pool too: there is no session-level
    // READ ONLY there, so BEGIN READ ONLY is what refuses the write.
    let wrote = nv::run_read_result(&h.state, &h.pool, &saved, &ConnAccess::default(), &db, "INSERT INTO n115_fk_users (id, username) VALUES (98, 'n115_w') RETURNING id", vec![])
        .await
        .expect_err("a write must fail");
    assert_eq!(wrote.code.as_deref(), Some("25006"), "{wrote:?}");
    assert_eq!(count(a, "SELECT count(*) FROM n115_fk_users").await, "2", "nothing was written");
    // Whatever server connection the pool hands out next has the defaults.
    for _ in 0..5 {
        assert_eq!(count(a, "SHOW transaction_read_only").await, "off");
        let t = count(a, "SHOW statement_timeout").await;
        assert_ne!(t, "1500ms", "statement_timeout leaked");
        let t = count(a, "SHOW lock_timeout").await;
        assert_ne!(t, "500ms", "lock_timeout leaked");
    }
    drop_all(a).await;
}

fn mysql_cfg(url: &str) -> (ConnectionConfig, Option<String>) {
    let (base, _) = url.split_once('?').unwrap_or((url, ""));
    let opts = mysql_async::Opts::from_url(base).expect("MySQL URL");
    let mut cfg = config(DbKind::Mysql);
    cfg.host = Some(opts.ip_or_hostname().to_owned());
    cfg.port = Some(opts.tcp_port());
    cfg.user = opts.user().map(str::to_owned);
    cfg.database = Some(opts.db_name().unwrap_or("dbclient").to_owned());
    (cfg, opts.pass().map(str::to_owned))
}

#[tokio::test]
async fn mysql_labels() {
    let _s = SERIAL.lock().await;
    let Some(url) = env("TEST_MYSQL_URL") else { return skipped("mysql_labels", "TEST_MYSQL_URL") };
    let (cfg, pw) = mysql_cfg(&url);
    let h = harness();
    let admin = connect(&cfg, pw.as_deref()).await;
    let a = admin.relational().unwrap().as_ref();
    create(a, " ENGINE=InnoDB").await;
    let db = cfg.database.clone().unwrap_or_default();
    let saved = h.add(cfg.clone(), pw.clone()).await;
    common_checks(&h, &saved, &db, None, a).await;

    // A table lock that blocks reading: given up within the limit, nothing shown.
    let locker = connect(&cfg, pw.as_deref()).await;
    let l = locker.relational().unwrap().as_ref();
    ok(l, "LOCK TABLES n115_fk_customers WRITE").await;
    let started = Instant::now();
    let out = h.labels(&saved.id, &db, vec![req(None, "n115_fk_customers", "id", &["2"])], vec![], None).await;
    assert!(started.elapsed() < Duration::from_secs(4), "gave up in {:?}", started.elapsed());
    assert_eq!(out[0].status, LabelStatus::Unavailable);
    ok(l, "UNLOCK TABLES").await;
    let out = h.labels(&saved.id, &db, vec![req(None, "n115_fk_customers", "id", &["2"])], vec![], None).await;
    assert_eq!(out[0].labels.get("2").map(String::as_str), Some("Bob"), "works again");

    // A key pointing into another database: never looked up here, even
    // though this database has a table of that name — its names would be wrong.
    let before = STATEMENTS.load(Ordering::SeqCst);
    let out = h.labels(&saved.id, &db, vec![req(Some("n115_other_db"), "n115_fk_customers", "id", &["1", "2"])], vec![], None).await;
    assert_eq!(out[0].status, LabelStatus::Unavailable);
    assert!(out[0].labels.is_empty());
    assert_eq!(STATEMENTS.load(Ordering::SeqCst) - before, 0);
    // This database, named: looked up as usual.
    let out = h.labels(&saved.id, &db, vec![req(Some(&db), "n115_fk_customers", "id", &["1"])], vec![], None).await;
    assert_eq!(out[0].labels.get("1").map(String::as_str), Some("Alice"));

    if let Some(root_url) = env("TEST_MYSQL_ROOT_URL") {
        let (rcfg, rpw) = mysql_cfg(&root_url);
        let r = connect(&rcfg, rpw.as_deref()).await;
        let rc = r.relational().unwrap().as_ref();
        let user = format!("n115_fk_low_{}", suffix());
        let pass = format!("n115-{}", suffix());
        ok(rc, &format!("CREATE USER '{user}'@'%' IDENTIFIED BY '{pass}'")).await;
        ok(rc, &format!("GRANT SELECT ON `{db}`.n115_fk_orders TO '{user}'@'%'")).await;
        let mut low = cfg.clone();
        low.user = Some(user.clone());
        let low = h.add(low, Some(pass)).await;
        let out = h.labels(&low.id, &db, vec![req(None, "n115_fk_customers", "id", &["1"])], vec![], None).await;
        // MySQL hides a table the account can't read from information_schema: it can't be
        // told from "not there", so nothing more specific is said.
        assert!(matches!(out[0].status, LabelStatus::Unavailable | LabelStatus::NoLabelColumn | LabelStatus::Denied), "{:?}", out[0]);
        assert!(out[0].labels.is_empty());
        h.pool.forget(&low.id).await;
        ok(rc, &format!("DROP USER '{user}'@'%'")).await;
    } else {
        skipped("mysql_labels (privilege)", "TEST_MYSQL_ROOT_URL");
    }
    drop_all(a).await;
}
