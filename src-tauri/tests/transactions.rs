//! Transactions of query tabs, through the same code the UI calls (`commands::query::*_in`):
//! manual-commit mode, `BEGIN` typed in autocommit mode, PostgreSQL's aborted state, a
//! connection that dies with a transaction open, and the history entries they leave.
//!
//! SQLite always runs (a temporary database file). PostgreSQL runs with `TEST_PG_URL`, MySQL
//! with `TEST_MYSQL_URL` (see docs/development.md):
//!
//! ```sh
//! TEST_PG_URL=postgres://dbclient:dbclient@localhost:5432/dbclient \
//! TEST_MYSQL_URL=mysql://dbclient:dbclient@localhost:3306/dbclient cargo test --test transactions
//! ```
//!
//! Each run works in its own table (`tx_test_<random>`), dropped at the end.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use db_client_lib::commands::query::{execute_in, tx_end_in, tx_status_in, ExecuteOutcome};
use db_client_lib::drivers::{DbKind, TxStatus};
use db_client_lib::error::{DbError, ErrorKind};
use db_client_lib::ssh::known_hosts::KnownHosts;
use db_client_lib::ssh::SshEnv;
use db_client_lib::state::{AppState, TxInfo};
use db_client_lib::store::config::{ConfigStore, ConnectionConfig, Environment, SslMode};
use db_client_lib::store::favorites::Favorites;
use db_client_lib::store::history::{History, HistoryQuery};
use db_client_lib::store::secrets::Secrets;
use db_client_lib::store::settings::Settings;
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
    let dir = std::env::temp_dir().join(format!("dbclient-tx-{}", uuid::Uuid::new_v4()));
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
        name: format!("{kind:?} tx test"),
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
    let pw = parsed
        .get_password()
        .map(|p| String::from_utf8_lossy(p).into_owned());
    Some((cfg, pw))
}

fn mysql_from_env() -> Option<(ConnectionConfig, Option<String>)> {
    let url = std::env::var("TEST_MYSQL_URL")
        .ok()
        .filter(|u| !u.is_empty())?;
    let (base, query) = url.split_once('?').unwrap_or((&url, ""));
    let opts = mysql_async::Opts::from_url(base).expect("TEST_MYSQL_URL");
    let mut cfg = config(DbKind::Mysql);
    cfg.host = Some(opts.ip_or_hostname().to_owned());
    cfg.port = Some(opts.tcp_port());
    cfg.user = opts.user().map(str::to_owned);
    cfg.database = Some(opts.db_name().unwrap_or("dbclient").to_owned());
    if query.contains("ssl=require") {
        cfg.ssl_mode = Some(SslMode::Require);
    }
    Some((cfg, opts.pass().map(str::to_owned)))
}

/// A tab: its session id, and how it runs statements.
struct Tab<'a> {
    env: &'a Env,
    sid: String,
}

impl Tab<'_> {
    async fn run(&self, sql: &str, manual: bool) -> Result<ExecuteOutcome, DbError> {
        execute_in(
            &self.env.state,
            &self.sid,
            sql.to_owned(),
            None,
            manual,
            None,
        )
        .await
    }

    async fn ok(&self, sql: &str, manual: bool) -> TxInfo {
        match self.run(sql, manual).await {
            Ok(o) => o.tx,
            Err(e) => panic!("{sql}: {e} {:?}", e.code),
        }
    }

    /// Single integer of a `SELECT count(*)`.
    async fn count(&self, sql: &str) -> i64 {
        let out = self
            .run(sql, false)
            .await
            .unwrap_or_else(|e| panic!("{sql}: {e}"));
        match &out.results[0].rows[0][0] {
            Cell::Text(t) => t.parse().unwrap(),
            other => panic!("{other:?}"),
        }
    }
}

/// The transaction state an error carries for the UI (`data.tx`).
fn tx_of(e: &DbError) -> TxInfo {
    let tx = &e.data.as_ref().expect("error without data")["tx"];
    TxInfo {
        status: serde_json::from_value(tx["status"].clone()).unwrap(),
        statements: tx["statements"].as_u64().unwrap() as u32,
        started_at: tx["startedAt"].as_i64(),
        lost: tx["lost"].as_bool().unwrap(),
    }
}

async fn open_tab<'a>(env: &'a Env, conn_id: &str) -> Tab<'a> {
    let sid = env
        .state
        .open_session(conn_id, None)
        .await
        .expect("open session");
    Tab { env, sid }
}

/// The scenario every SQL database must pass.
async fn common_scenario(env: &Env, conn_id: &str, kind: DbKind, table: &str) {
    let a = open_tab(env, conn_id).await;
    let b = open_tab(env, conn_id).await;
    a.ok(
        &format!("CREATE TABLE {table} (id INT PRIMARY KEY, v VARCHAR(20))"),
        false,
    )
    .await;
    let count = |id: i32| format!("SELECT count(*) FROM {table} WHERE id = {id}");

    // ---- Manual commit: a transaction opens before the first statement; COMMIT makes the
    // data visible to another session.
    let tx = a
        .ok(&format!("INSERT INTO {table} VALUES (1, 'a')"), true)
        .await;
    assert_eq!(tx.status, TxStatus::Active);
    assert_eq!(tx.statements, 1);
    let started = tx.started_at.expect("start time");
    let tx = a
        .ok(&format!("UPDATE {table} SET v = 'b' WHERE id = 1"), true)
        .await;
    assert_eq!(
        (tx.status, tx.statements, tx.started_at),
        (TxStatus::Active, 2, Some(started))
    );
    assert_eq!(
        b.count(&count(1)).await,
        0,
        "uncommitted row visible to another tab"
    );
    let probe = tx_status_in(&env.state, &a.sid, true).await.unwrap();
    assert_eq!((probe.status, probe.statements), (TxStatus::Active, 2));
    let end = tx_end_in(&env.state, &a.sid, true, None).await.unwrap();
    assert_eq!(end.tx.status, TxStatus::Idle);
    assert_eq!(end.tx.statements, 0);
    assert!(!end.rolled_back);
    assert_eq!(b.count(&count(1)).await, 1, "committed row not visible");

    // ---- Rollback: the row is gone for everyone.
    let tx = a
        .ok(&format!("INSERT INTO {table} VALUES (2, 'x')"), true)
        .await;
    assert_eq!(tx.status, TxStatus::Active);
    let end = tx_end_in(&env.state, &a.sid, false, None).await.unwrap();
    assert_eq!(end.tx.status, TxStatus::Idle);
    assert_eq!(a.count(&count(2)).await, 0);
    assert_eq!(b.count(&count(2)).await, 0);

    // A read opens a transaction in manual mode too (a consistent snapshot until commit).
    assert_eq!(a.ok("SELECT 1", true).await.status, TxStatus::Active);
    tx_end_in(&env.state, &a.sid, false, None).await.unwrap();

    // ---- Autocommit, BEGIN typed by the user: the state follows the server.
    let begin = if kind == DbKind::Mysql {
        "START TRANSACTION"
    } else {
        "BEGIN"
    };
    let tx = a.ok(begin, false).await;
    assert_eq!(
        (tx.status, tx.statements),
        (TxStatus::Active, 0),
        "after a typed {begin}"
    );
    let tx = a
        .ok(&format!("INSERT INTO {table} VALUES (3, 'c')"), false)
        .await;
    assert_eq!((tx.status, tx.statements), (TxStatus::Active, 1));
    assert_eq!(b.count(&count(3)).await, 0);
    let tx = a.ok("COMMIT", false).await;
    assert_eq!(tx.status, TxStatus::Idle);
    assert_eq!(b.count(&count(3)).await, 1);
    // …and lowercase `begin` / `rollback`, also in MySQL.
    assert_eq!(a.ok("begin", false).await.status, TxStatus::Active);
    a.ok(&format!("insert into {table} values (4, 'd')"), false)
        .await;
    assert_eq!(a.ok("rollback", false).await.status, TxStatus::Idle);
    assert_eq!(b.count(&count(4)).await, 0);

    // Plain autocommit: no transaction stays open.
    let tx = a
        .ok(&format!("INSERT INTO {table} VALUES (5, 'e')"), false)
        .await;
    assert_eq!(
        (tx.status, tx.statements, tx.started_at),
        (TxStatus::Idle, 0, None)
    );
    assert_eq!(b.count(&count(5)).await, 1);

    // Session settings do not open a transaction in manual mode.
    if kind != DbKind::Sqlite {
        let set = if kind == DbKind::Mysql {
            "SET @x = 1"
        } else {
            "SET search_path TO public"
        };
        assert_eq!(a.ok(set, true).await.status, TxStatus::Idle);
    }

    env.state.close_session(&b.sid).await.unwrap();
    env.state.close_session(&a.sid).await.unwrap();
}

async fn drop_table(env: &Env, conn_id: &str, table: &str) {
    let t = open_tab(env, conn_id).await;
    let _ = t.run(&format!("DROP TABLE {table}"), false).await;
    let _ = env.state.close_session(&t.sid).await;
}

async fn history_statements(env: &Env) -> Vec<String> {
    // Recording happens in the background.
    tokio::time::sleep(Duration::from_millis(300)).await;
    env.state
        .history
        .list(&HistoryQuery {
            limit: Some(1000),
            ..Default::default()
        })
        .unwrap()
        .into_iter()
        .map(|e| e.statement)
        .collect()
}

#[tokio::test]
async fn sqlite_transactions() {
    let env = env();
    let db = env.dir.join("tx.sqlite");
    rusqlite::Connection::open(&db)
        .unwrap()
        .execute_batch("CREATE TABLE seed (x)")
        .unwrap();
    let mut cfg = config(DbKind::Sqlite);
    cfg.file_path = Some(db.display().to_string());
    let id = env.state.store.upsert(cfg).await.unwrap().id;
    let table = "tx_test";
    common_scenario(&env, &id, DbKind::Sqlite, table).await;

    // An error inside a transaction leaves it open in SQLite.
    let a = open_tab(&env, &id).await;
    a.ok(&format!("INSERT INTO {table} VALUES (10, 'x')"), true)
        .await;
    let err = a
        .run(&format!("INSERT INTO {table} VALUES (10, 'dup')"), true)
        .await
        .unwrap_err();
    assert_eq!(tx_of(&err).status, TxStatus::Active);
    assert_eq!(
        tx_end_in(&env.state, &a.sid, true, None)
            .await
            .unwrap()
            .tx
            .status,
        TxStatus::Idle
    );

    let history = history_statements(&env).await;
    assert!(history.iter().any(|s| s == "COMMIT"));
    assert!(
        history.iter().any(|s| s == "BEGIN"),
        "a typed BEGIN is recorded"
    );
    // The app's own BEGIN in manual mode is not.
    assert_eq!(history.iter().filter(|s| *s == "BEGIN").count(), 1);
}

#[tokio::test]
async fn postgres_transactions() {
    let Some((cfg, pw)) = pg_from_env() else {
        eprintln!("TEST_PG_URL not set; skipping");
        return;
    };
    let env = env();
    let id = env.state.store.upsert(cfg).await.unwrap().id;
    if let Some(pw) = pw {
        env.state.remember_password(&id, pw).await;
    }
    let table = format!(
        "tx_test_{}",
        &uuid::Uuid::new_v4().simple().to_string()[..8]
    );
    common_scenario(&env, &id, DbKind::Postgres, &table).await;

    let a = open_tab(&env, &id).await;
    let b = open_tab(&env, &id).await;

    // ---- An error aborts the transaction block: everything is refused until ROLLBACK,
    // and COMMIT rolls back.
    a.ok(&format!("INSERT INTO {table} VALUES (20, 'lost')"), true)
        .await;
    let err = a.run("SELECT 1/0", true).await.unwrap_err();
    assert_eq!(err.code.as_deref(), Some("22012"));
    let tx = tx_of(&err);
    assert_eq!(tx.status, TxStatus::Failed);
    assert_eq!(tx.statements, 1, "the failed statement does not count");
    let err = a.run("SELECT 1", true).await.unwrap_err();
    assert_eq!(
        err.code.as_deref(),
        Some("25P02"),
        "in failed transaction block"
    );
    assert_eq!(tx_of(&err).status, TxStatus::Failed);
    let probe = tx_status_in(&env.state, &a.sid, true).await.unwrap();
    assert_eq!(probe.status, TxStatus::Failed);
    let end = tx_end_in(&env.state, &a.sid, true, None).await.unwrap();
    assert!(end.rolled_back, "COMMIT of a failed block is a rollback");
    assert_eq!(end.tx.status, TxStatus::Idle);
    assert_eq!(
        b.count(&format!("SELECT count(*) FROM {table} WHERE id = 20"))
            .await,
        0
    );

    // A statement that cannot be prepared (two in one string) inside a transaction must not
    // abort it (the app does not `prepare` there).
    a.ok("BEGIN", false).await;
    let out = a
        .run("SELECT 1 AS one; SELECT 'x'::text AS two", false)
        .await
        .unwrap();
    assert_eq!(out.tx.status, TxStatus::Active);
    assert_eq!(out.results.len(), 2);
    assert_eq!(
        out.results[1].columns[0].type_name, "text",
        "types come from the wire"
    );
    a.ok("ROLLBACK", false).await;

    // A statement that cannot run in a transaction runs outside one in manual mode.
    assert_eq!(
        a.ok(&format!("VACUUM {table}"), true).await.status,
        TxStatus::Idle
    );

    // ---- The connection dies with a transaction open: the UI is told it is lost.
    a.ok(&format!("INSERT INTO {table} VALUES (21, 'gone')"), true)
        .await;
    let pid = a.count("SELECT pg_backend_pid()").await;
    b.ok(&format!("SELECT pg_terminate_backend({pid})"), false)
        .await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    let err = tx_status_in(&env.state, &a.sid, true).await.unwrap_err();
    assert_eq!(err.kind, ErrorKind::Connection);
    // Said as "lost", not as "can't connect, check the address".
    assert_eq!(err.code.as_deref(), Some("CONNECTION_LOST"));
    let tx = tx_of(&err);
    assert!(tx.lost);
    assert_eq!(
        tx.statements, 2,
        "the INSERT and the pid lookup ran inside it"
    );
    assert_eq!(
        b.count(&format!("SELECT count(*) FROM {table} WHERE id = 21"))
            .await,
        0
    );
    // The session is closed; the tab opens a new one.
    assert_eq!(
        execute_in(&env.state, &a.sid, "SELECT 1".into(), None, false, None)
            .await
            .unwrap_err()
            .code
            .as_deref(),
        Some("SESSION_NOT_FOUND")
    );

    drop_table(&env, &id, &table).await;
    let history = history_statements(&env).await;
    assert!(history.iter().any(|s| s == "SELECT 1/0"));
    assert!(history.iter().any(|s| s == "ROLLBACK"));
}

#[tokio::test]
async fn mysql_transactions() {
    let Some((cfg, pw)) = mysql_from_env() else {
        eprintln!("TEST_MYSQL_URL not set; skipping");
        return;
    };
    let env = env();
    let id = env.state.store.upsert(cfg).await.unwrap().id;
    if let Some(pw) = pw {
        env.state.remember_password(&id, pw).await;
    }
    let table = format!(
        "tx_test_{}",
        &uuid::Uuid::new_v4().simple().to_string()[..8]
    );
    common_scenario(&env, &id, DbKind::Mysql, &table).await;

    let a = open_tab(&env, &id).await;
    let b = open_tab(&env, &id).await;
    let count = |id: i32| format!("SELECT count(*) FROM {table} WHERE id = {id}");

    // An error does not end a MySQL transaction: the earlier work can still be committed.
    a.ok(&format!("INSERT INTO {table} VALUES (30, 'kept')"), true)
        .await;
    let err = a
        .run("SELECT * FROM no_such_table_here", true)
        .await
        .unwrap_err();
    assert_eq!(tx_of(&err).status, TxStatus::Active);
    assert_eq!(tx_of(&err).statements, 1);
    tx_end_in(&env.state, &a.sid, true, None).await.unwrap();
    assert_eq!(b.count(&count(30)).await, 1);

    // DDL commits implicitly: the server says so, and the UI follows.
    a.ok(&format!("INSERT INTO {table} VALUES (31, 'ddl')"), true)
        .await;
    let tmp = format!("{table}_ddl");
    let tx = a.ok(&format!("CREATE TABLE {tmp} (x INT)"), true).await;
    assert_eq!(
        tx.status,
        TxStatus::Idle,
        "CREATE TABLE committed the transaction"
    );
    assert_eq!(b.count(&count(31)).await, 1);
    a.ok(&format!("DROP TABLE {tmp}"), false).await;

    // SET autocommit = 0 typed by the user: the next statement leaves a transaction open.
    a.ok("SET autocommit = 0", false).await;
    let tx = a
        .ok(&format!("INSERT INTO {table} VALUES (32, 'ac0')"), false)
        .await;
    assert_eq!(tx.status, TxStatus::Active);
    a.ok("ROLLBACK", false).await;
    a.ok("SET autocommit = 1", false).await;

    // ---- The connection is killed with a transaction open.
    a.ok(&format!("INSERT INTO {table} VALUES (33, 'gone')"), true)
        .await;
    let thread = a.count("SELECT CONNECTION_ID()").await;
    b.ok(&format!("KILL {thread}"), false).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    let err = tx_status_in(&env.state, &a.sid, true).await.unwrap_err();
    assert_eq!(err.kind, ErrorKind::Connection);
    assert!(tx_of(&err).lost);
    assert_eq!(b.count(&count(33)).await, 0);

    drop_table(&env, &id, &table).await;
}
