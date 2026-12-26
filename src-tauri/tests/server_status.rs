//! Server status page against real servers, through the functions the commands call
//! (`commands::server_status::*_in`):
//! - a long query (`pg_sleep`, `SLEEP`, a slow `$where`) shows up with its running time and
//!   ends after 取消查询 / `KILL QUERY` / `killOp`;
//! - two sessions updating the same row: the waiting one is shown blocked by the other, and
//!   ending the holder lets it through;
//! - the app's metadata connection and tab sessions are marked; ending the metadata one is
//!   refused;
//! - Redis `CLIENT KILL` of a blocked client; SQLite pages, integrity check, ANALYZE, VACUUM;
//! - a user without privileges gets notices that say which privilege is missing, and ending
//!   somebody else's session fails with the same kind of hint.
//!
//! SQLite always runs (on a copy of `examples/sample.sqlite`, checked unchanged). PostgreSQL
//! runs with `TEST_PG_URL` (a superuser: it creates a login role `status_test_<random>`),
//! MySQL with `TEST_MYSQL_URL` (the unprivileged user) and, for the lock chain and the full
//! process list, `TEST_MYSQL_ROOT_URL`; MongoDB with `TEST_MONGO_URL` (creates a user and a
//! database `dbclient_status_<random>`), Redis with `TEST_REDIS_URL` (creates an ACL user).
//! Everything created is dropped at the end, also when an assertion fails.
// Tests start their own tasks and threads, outside any agent call (no language scope to keep).
#![allow(clippy::disallowed_methods)]

use std::panic::AssertUnwindSafe;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures_util::FutureExt;

use db_client_lib::commands::server_status::{
    close_in, kill_in, open_in, sizes_in, snapshot_in, sqlite_in, Monitors,
};
use db_client_lib::drivers::DbKind;
use db_client_lib::server_status::{KillMode, OwnRole, SessionRow, Snapshot, SqliteAction};
use db_client_lib::ssh::known_hosts::KnownHosts;
use db_client_lib::ssh::SshEnv;
use db_client_lib::state::AppState;
use db_client_lib::store::config::{ConfigStore, ConnectionConfig, Environment, SslMode};
use db_client_lib::store::favorites::Favorites;
use db_client_lib::store::history::History;
use db_client_lib::store::secrets::Secrets;
use db_client_lib::store::settings::Settings;

struct Env {
    state: AppState,
    monitors: Monitors,
    dir: PathBuf,
}

impl Drop for Env {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn env() -> Env {
    let dir = std::env::temp_dir().join(format!("dbclient-status-{}", uuid::Uuid::new_v4()));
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
        monitors: Monitors::default(),
        dir,
    }
}

fn config(kind: DbKind) -> ConnectionConfig {
    ConnectionConfig {
        id: String::new(),
        name: format!("{kind:?} status test"),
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

/// For the throwaway users the tests create (dropped at the end).
fn temp_password() -> String {
    format!("tmp-{}", uuid::Uuid::new_v4().simple())
}

fn suffix() -> String {
    uuid::Uuid::new_v4().simple().to_string()[..8].to_owned()
}

async fn with_cleanup<F, C>(body: F, cleanup: C)
where
    F: std::future::Future<Output = ()>,
    C: std::future::Future<Output = ()>,
{
    let result = AssertUnwindSafe(body).catch_unwind().await;
    cleanup.await;
    if let Err(p) = result {
        std::panic::resume_unwind(p);
    }
}

async fn add(env: &Env, cfg: ConnectionConfig, pw: Option<String>) -> String {
    let id = env.state.store.upsert(cfg).await.unwrap().id;
    if let Some(pw) = pw {
        env.state.remember_password(&id, pw).await;
    }
    id
}

/// Refreshes until `pred` holds (at most 10 s).
async fn wait_for(env: &Env, mon: &str, what: &str, pred: impl Fn(&Snapshot) -> bool) -> Snapshot {
    let started = Instant::now();
    loop {
        let s = snapshot_in(&env.state, &env.monitors, mon).await.unwrap();
        if pred(&s) {
            return s;
        }
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "timed out waiting for {what}; last snapshot: {:#?}",
            s.sessions
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

fn find<'a>(s: &'a Snapshot, needle: &str) -> Option<&'a SessionRow> {
    s.sessions
        .iter()
        .find(|r| r.query.as_deref().is_some_and(|q| q.contains(needle)))
}

/// Runs a statement on a connection of the app (a tab session) in the background.
async fn spawn_sql(env: &Env, sid: &str, sql: &str) -> tokio::task::JoinHandle<Result<(), String>> {
    let conn = env.state.session(sid).await.unwrap();
    let sql = sql.to_owned();
    tokio::spawn(async move {
        conn.relational()
            .unwrap()
            .execute(&sql, 10)
            .await
            .map(|_| ())
            .map_err(|e| e.message)
    })
}

async fn sql(env: &Env, sid: &str, sql: &str) {
    env.state
        .session(sid)
        .await
        .unwrap()
        .relational()
        .unwrap()
        .execute(sql, 10)
        .await
        .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
}

// ---- PostgreSQL ---------------------------------------------------------------------------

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

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn postgres_sessions_locks_and_privileges() {
    let Some((cfg, pw)) = pg_from_env() else {
        eprintln!("TEST_PG_URL not set; skipping");
        return;
    };
    let env = env();
    let id = add(&env, cfg.clone(), pw.clone()).await;
    let s = suffix();
    let table = format!("status_test_{s}");
    let role = format!("status_test_{s}");
    let admin = env.state.open_session(&id, None).await.unwrap();

    with_cleanup(
        async {
            let opened = open_in(&env.state, &env.monitors, &id).await.unwrap();
            assert_eq!(opened.kind, DbKind::Postgres);
            let mon = opened.id;
            // The app's metadata connection and a tab session.
            let _meta = env.state.meta(&id, None).await.unwrap();
            let tab = env.state.open_session(&id, None).await.unwrap();

            let snap = snapshot_in(&env.state, &env.monitors, &mon).await.unwrap();
            let meta_row = snap.sessions.iter().find(|r| r.own.as_ref().is_some_and(|o| o.role == OwnRole::Meta)).expect("metadata connection marked");
            assert!(snap.sessions.iter().any(|r| r.own.as_ref().and_then(|o| o.session_id.as_deref()) == Some(tab.as_str())), "tab session marked");
            assert!(snap.sessions.iter().all(|r| !r.query.as_deref().unwrap_or("").contains("pg_stat_activity")), "the status query itself is not listed");
            assert!(snap.metrics.iter().any(|m| m.key == "connections"));
            assert!(snap.counters.iter().any(|c| c.key == "xacts"));
            eprintln!("PostgreSQL refresh took {:.1} ms ({} sessions)", snap.took_ms, snap.sessions.len());

            // Ending the metadata connection is refused.
            let e = kill_in(&env.state, &env.monitors, &mon, &meta_row.id, KillMode::Session).await.unwrap_err();
            assert!(e.message.contains("元数据连接"), "{e:?}");

            // A long query: seen with its running time, then cancelled.
            let long = spawn_sql(&env, &tab, "SELECT pg_sleep(30) AS status_long_query").await;
            let snap = wait_for(&env, &mon, "pg_sleep", |s| find(s, "status_long_query").is_some_and(|r| r.running_ms.unwrap_or(0.0) > 300.0)).await;
            let row = find(&snap, "status_long_query").unwrap();
            assert_eq!(row.state.as_deref(), Some("active"));
            assert_eq!(row.own.as_ref().unwrap().role, OwnRole::Session);
            let started = Instant::now();
            kill_in(&env.state, &env.monitors, &mon, &row.id, KillMode::Query).await.unwrap();
            let r = tokio::time::timeout(Duration::from_secs(5), long).await.expect("query stopped").unwrap();
            assert!(r.unwrap_err().contains("cancel"), "cancelled by the server");
            eprintln!("pg_cancel_backend → query ended in {:?}", started.elapsed());
            wait_for(&env, &mon, "the query to be gone", |s| find(s, "status_long_query").is_none_or(|r| r.idle)).await;

            // Lock wait: the tab holds a row lock, a second session waits for it.
            sql(&env, &admin, &format!("CREATE TABLE {table} (id int PRIMARY KEY, n int)")).await;
            sql(&env, &admin, &format!("INSERT INTO {table} VALUES (1, 0)")).await;
            let waiter = env.state.open_session(&id, None).await.unwrap();
            sql(&env, &tab, "BEGIN").await;
            sql(&env, &tab, &format!("UPDATE {table} SET n = 1 WHERE id = 1")).await;
            let blocked = spawn_sql(&env, &waiter, &format!("UPDATE {table} SET n = 2 WHERE id = 1 /* status_waiter */")).await;
            let snap = wait_for(&env, &mon, "a lock wait", |s| !s.locks.is_empty()).await;
            let w = find(&snap, "status_waiter").unwrap();
            assert!(w.lock_wait);
            let holder = snap.sessions.iter().find(|r| r.own.as_ref().and_then(|o| o.session_id.as_deref()) == Some(tab.as_str())).unwrap();
            assert_eq!(w.blocked_by, vec![holder.id.clone()]);
            assert_eq!(holder.state.as_deref(), Some("idle in transaction"));
            let edge = &snap.locks[0];
            assert_eq!((edge.waiting.as_str(), edge.blocking.as_str()), (w.id.as_str(), holder.id.as_str()));
            assert!(edge.lock.as_deref().unwrap_or("").contains("ShareLock"), "{edge:?}");
            assert!(snap.metrics.iter().any(|m| m.key == "lockWaits" && m.value == "1"));
            // Ending the holder lets the waiter through.
            kill_in(&env.state, &env.monitors, &mon, &holder.id, KillMode::Session).await.unwrap();
            tokio::time::timeout(Duration::from_secs(5), blocked).await.expect("waiter went on").unwrap().unwrap();

            // Sizes.
            let sizes = sizes_in(&env.state, &env.monitors, &mon, None).await.unwrap();
            assert!(sizes.databases.iter().any(|d| Some(&d.name) == cfg.database.as_ref() && d.total_bytes.unwrap_or(0) > 0));
            assert!(!sizes.tables.is_empty() && sizes.tables.len() <= 20);
            let other = sizes_in(&env.state, &env.monitors, &mon, Some("postgres")).await.unwrap();
            assert_eq!(other.database.as_deref(), Some("postgres"));

            // A user without privileges.
            let pw = temp_password();
            sql(&env, &admin, &format!("CREATE ROLE {role} LOGIN PASSWORD '{pw}'")).await;
            let mut limited = cfg.clone();
            limited.user = Some(role.clone());
            limited.name = "limited".into();
            let lid = add(&env, limited, Some(pw.clone())).await;
            let lmon = open_in(&env.state, &env.monitors, &lid).await.unwrap().id;
            let busy = spawn_sql(&env, &admin, "SELECT pg_sleep(30) AS status_other_user").await;
            let snap = wait_for(&env, &lmon, "another user's session", |s| s.notices.iter().any(|n| n.scope == "sessions")).await;
            let notice = snap.notices.iter().find(|n| n.scope == "sessions").unwrap();
            assert!(notice.hint.as_deref().unwrap().contains("pg_read_all_stats"), "{notice:?}");
            assert!(find(&snap, "status_other_user").is_none(), "other users' statements are hidden");
            // Its pid is still listed; ending it is refused with the privilege it needs.
            let admin_pid = env.state.session(&admin).await.unwrap().base().server_id().unwrap().to_string();
            let e = kill_in(&env.state, &env.monitors, &lmon, &admin_pid, KillMode::Query).await.unwrap_err();
            assert_eq!(e.code.as_deref(), Some("PERMISSION"), "{e:?}");
            assert!(e.hint.as_deref().unwrap().contains("pg_signal_backend"));
            env.state.session(&admin).await.unwrap().relational().unwrap().cancel().await.unwrap();
            let _ = busy.await;
            close_in(&env.monitors, &lmon).await;
            env.state.disconnect(&lid).await;
            close_in(&env.monitors, &mon).await;
            env.state.close_session(&waiter).await.unwrap();
        },
        async {
            let _ = env.state.open_session(&id, None).await;
            let clean = env.state.open_session(&id, None).await.unwrap();
            let c = env.state.session(&clean).await.unwrap();
            let c = c.relational().unwrap();
            let _ = c.execute(&format!("SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE usename = '{role}'"), 10).await;
            let _ = c.execute(&format!("DROP TABLE IF EXISTS {table}"), 1).await;
            let _ = c.execute(&format!("DROP ROLE IF EXISTS {role}"), 1).await;
            env.state.disconnect(&id).await;
        },
    )
    .await;
}

// ---- MySQL --------------------------------------------------------------------------------

fn mysql_from(var: &str) -> Option<(ConnectionConfig, Option<String>)> {
    let url = std::env::var(var).ok().filter(|u| !u.is_empty())?;
    let (base, _) = url.split_once('?').unwrap_or((&url, ""));
    let opts = mysql_async::Opts::from_url(base).expect(var);
    let mut cfg = config(DbKind::Mysql);
    cfg.host = Some(opts.ip_or_hostname().to_owned());
    cfg.port = Some(opts.tcp_port());
    cfg.user = opts.user().map(str::to_owned);
    cfg.database = Some(opts.db_name().unwrap_or("dbclient").to_owned());
    Some((cfg, opts.pass().map(str::to_owned)))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mysql_sessions_locks_and_privileges() {
    let Some((cfg, pw)) = mysql_from("TEST_MYSQL_URL") else {
        eprintln!("TEST_MYSQL_URL not set; skipping");
        return;
    };
    let env = env();
    let id = add(&env, cfg.clone(), pw).await;
    let root = mysql_from("TEST_MYSQL_ROOT_URL");
    let table = format!("status_test_{}", suffix());
    let admin = env.state.open_session(&id, None).await.unwrap();

    with_cleanup(
        async {
            let mon = open_in(&env.state, &env.monitors, &id).await.unwrap().id;
            let _meta = env.state.meta(&id, None).await.unwrap();
            let tab = env.state.open_session(&id, None).await.unwrap();
            let snap = snapshot_in(&env.state, &env.monitors, &mon).await.unwrap();
            let meta_row = snap
                .sessions
                .iter()
                .find(|r| r.own.as_ref().is_some_and(|o| o.role == OwnRole::Meta))
                .expect("metadata connection marked");
            assert!(snap.sessions.iter().any(|r| r
                .own
                .as_ref()
                .and_then(|o| o.session_id.as_deref())
                == Some(tab.as_str())));
            let e = kill_in(
                &env.state,
                &env.monitors,
                &mon,
                &meta_row.id,
                KillMode::Session,
            )
            .await
            .unwrap_err();
            assert!(e.message.contains("元数据连接"));
            eprintln!(
                "MySQL refresh took {:.1} ms ({} sessions)",
                snap.took_ms,
                snap.sessions.len()
            );

            // The unprivileged user sees only its own threads and is told why.
            let n = snap
                .notices
                .iter()
                .find(|n| n.scope == "sessions")
                .expect("notice without PROCESS");
            assert!(n.hint.as_deref().unwrap().contains("PROCESS"), "{n:?}");

            // A long query, ended with KILL QUERY (SLEEP then returns 1).
            let long = spawn_sql(&env, &tab, "SELECT SLEEP(30) AS status_long_query").await;
            let snap = wait_for(&env, &mon, "SLEEP", |s| {
                find(s, "status_long_query").is_some_and(|r| r.running_ms.unwrap_or(0.0) >= 1000.0)
            })
            .await;
            let row = find(&snap, "status_long_query").unwrap();
            assert_eq!(row.command.as_deref(), Some("Query"));
            kill_in(&env.state, &env.monitors, &mon, &row.id, KillMode::Query)
                .await
                .unwrap();
            tokio::time::timeout(Duration::from_secs(5), long)
                .await
                .expect("query stopped")
                .unwrap()
                .unwrap();
            wait_for(&env, &mon, "the query to be gone", |s| {
                find(s, "status_long_query").is_none()
            })
            .await;

            sql(
                &env,
                &admin,
                &format!("CREATE TABLE {table} (id INT PRIMARY KEY, n INT) ENGINE=InnoDB"),
            )
            .await;
            sql(&env, &admin, &format!("INSERT INTO {table} VALUES (1, 0)")).await;

            let sizes = sizes_in(&env.state, &env.monitors, &mon, Some("dbclient"))
                .await
                .unwrap();
            assert!(sizes.databases.iter().any(|d| d.name == "dbclient"));
            assert!(
                sizes
                    .tables
                    .iter()
                    .all(|t| t.schema.as_deref() == Some("dbclient"))
                    && sizes.tables.len() <= 20
            );

            if let Some((rcfg, rpw)) = root.clone() {
                let rid = add(&env, rcfg, rpw).await;
                let rmon = open_in(&env.state, &env.monitors, &rid).await.unwrap().id;
                let waiter = env.state.open_session(&id, None).await.unwrap();
                sql(&env, &tab, "START TRANSACTION").await;
                sql(
                    &env,
                    &tab,
                    &format!("UPDATE {table} SET n = 1 WHERE id = 1"),
                )
                .await;
                let blocked = spawn_sql(
                    &env,
                    &waiter,
                    &format!("UPDATE {table} SET n = 2 WHERE id = 1 /* status_waiter */"),
                )
                .await;
                // The lock can show up a refresh before the waiter's statement does.
                let snap = wait_for(&env, &rmon, "a lock wait", |s| {
                    !s.locks.is_empty() && find(s, "status_waiter").is_some()
                })
                .await;
                assert!(
                    snap.notices.iter().all(|n| n.scope != "sessions"),
                    "root sees everything: {:?}",
                    snap.notices
                );
                let w = find(&snap, "status_waiter").unwrap();
                assert!(w.lock_wait);
                let tab_thread = env
                    .state
                    .session(&tab)
                    .await
                    .unwrap()
                    .base()
                    .server_id()
                    .unwrap()
                    .to_string();
                assert_eq!(w.blocked_by, vec![tab_thread.clone()]);
                let holder = snap.sessions.iter().find(|r| r.id == tab_thread).unwrap();
                assert!(holder.xact_ms.is_some(), "transaction age from INNODB_TRX");
                assert!(
                    snap.locks[0]
                        .object
                        .as_deref()
                        .unwrap_or("")
                        .contains(&table),
                    "{:?}",
                    snap.locks
                );

                // The unprivileged user cannot end root's thread.
                let root_thread = snap
                    .sessions
                    .iter()
                    .find(|r| r.user.as_deref() == Some("root"))
                    .map(|r| r.id.clone());
                if let Some(t) = root_thread {
                    let e = kill_in(&env.state, &env.monitors, &mon, &t, KillMode::Session)
                        .await
                        .unwrap_err();
                    assert_eq!(e.code.as_deref(), Some("PERMISSION"), "{e:?}");
                    assert!(e.hint.as_deref().unwrap().contains("CONNECTION_ADMIN"));
                }
                kill_in(
                    &env.state,
                    &env.monitors,
                    &rmon,
                    &tab_thread,
                    KillMode::Session,
                )
                .await
                .unwrap();
                tokio::time::timeout(Duration::from_secs(5), blocked)
                    .await
                    .expect("waiter went on")
                    .unwrap()
                    .unwrap();
                close_in(&env.monitors, &rmon).await;
                env.state.disconnect(&rid).await;
            } else {
                eprintln!("TEST_MYSQL_ROOT_URL not set; skipping the lock chain");
            }
            close_in(&env.monitors, &mon).await;
        },
        async {
            let clean = env.state.open_session(&id, None).await.unwrap();
            let c = env.state.session(&clean).await.unwrap();
            let _ = c
                .relational()
                .unwrap()
                .execute(&format!("DROP TABLE IF EXISTS {table}"), 1)
                .await;
            env.state.disconnect(&id).await;
        },
    )
    .await;
}

// ---- MongoDB ------------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mongo_current_op_and_kill_op() {
    use mongodb::bson::doc;
    let Some(url) = std::env::var("TEST_MONGO_URL")
        .ok()
        .filter(|u| !u.is_empty())
    else {
        eprintln!("TEST_MONGO_URL not set; skipping");
        return;
    };
    let (uri, password) = db_client_lib::drivers::mongodb::split_uri_password(&url);
    let mut cfg = config(DbKind::Mongodb);
    cfg.uri = Some(uri);
    let env = env();
    let id = add(&env, cfg, password).await;
    let db = format!("dbclient_status_{}", suffix());
    let user = format!("status_test_{}", suffix());
    // Another program: its operations are not the app's.
    let other = mongodb::Client::with_uri_str(&url).await.unwrap();

    with_cleanup(
        async {
            let coll = other.database(&db).collection::<mongodb::bson::Document>("slow");
            coll.insert_many((0..60).map(|i| doc! { "i": i })).await.unwrap();
            let mon = open_in(&env.state, &env.monitors, &id).await.unwrap().id;
            let snap = snapshot_in(&env.state, &env.monitors, &mon).await.unwrap();
            assert!(snap.metrics.iter().any(|m| m.key == "connections"));
            assert!(snap.counters.iter().any(|c| c.key == "ops"));
            eprintln!("MongoDB refresh took {:.1} ms ({} operations)", snap.took_ms, snap.sessions.len());

            let c2 = coll.clone();
            let long = tokio::spawn(async move {
                use futures_util::TryStreamExt;
                let cursor = c2.find(doc! { "$where": "sleep(500) || true" }).comment("status_long_query").await?;
                cursor.try_collect::<Vec<_>>().await.map(|_| ())
            });
            let snap = wait_for(&env, &mon, "the $where query", |s| find(s, "status_long_query").is_some_and(|r| r.running_ms.unwrap_or(0.0) > 300.0)).await;
            let row = find(&snap, "status_long_query").unwrap();
            assert!(row.own.is_none(), "another program's operation");
            assert_eq!(row.database.as_deref(), Some(db.as_str()));
            kill_in(&env.state, &env.monitors, &mon, &row.id, KillMode::Query).await.unwrap();
            let r = tokio::time::timeout(Duration::from_secs(5), long).await.expect("operation stopped").unwrap();
            assert!(r.unwrap_err().to_string().to_lowercase().contains("interrupt"));

            let sizes = sizes_in(&env.state, &env.monitors, &mon, Some(&db)).await.unwrap();
            assert!(sizes.tables.iter().any(|t| t.name == "slow" && t.rows == Some(60)), "{:?}", sizes.tables);
            assert!(sizes.databases.iter().any(|d| d.name == db));

            // A user that may only read: sees only its own operations, cannot kill others'.
            let pw = temp_password();
            other
                .database("admin")
                .run_command(doc! { "createUser": &user, "pwd": &pw, "roles": [{ "role": "read", "db": &db }] })
                .await
                .unwrap();
            let mut limited = config(DbKind::Mongodb);
            let host = url.split('@').nth(1).and_then(|h| h.split('/').next()).unwrap_or("localhost:27017");
            limited.uri = Some(format!("mongodb://{user}@{host}/?authSource=admin"));
            let lid = add(&env, limited, Some(pw.clone())).await;
            let lmon = open_in(&env.state, &env.monitors, &lid).await.unwrap().id;
            let c3 = coll.clone();
            let long = tokio::spawn(async move {
                use futures_util::TryStreamExt;
                let cursor = c3.find(doc! { "$where": "sleep(500) || true" }).comment("status_other").await?;
                cursor.try_collect::<Vec<_>>().await.map(|_| ())
            });
            let full = wait_for(&env, &mon, "the second query", |s| find(s, "status_other").is_some()).await;
            let op = find(&full, "status_other").unwrap().id.clone();
            let snap = snapshot_in(&env.state, &env.monitors, &lmon).await.unwrap();
            let n = snap.notices.iter().find(|n| n.scope == "sessions").expect("notice without inprog");
            assert!(n.hint.as_deref().unwrap().contains("clusterMonitor"));
            assert!(find(&snap, "status_other").is_none());
            let e = kill_in(&env.state, &env.monitors, &lmon, &op, KillMode::Query).await.unwrap_err();
            assert_eq!(e.code.as_deref(), Some("PERMISSION"), "{e:?}");
            kill_in(&env.state, &env.monitors, &mon, &op, KillMode::Query).await.unwrap();
            let _ = long.await;
            close_in(&env.monitors, &lmon).await;
            close_in(&env.monitors, &mon).await;
            env.state.disconnect(&lid).await;
        },
        async {
            let _ = other.database("admin").run_command(doc! { "dropUser": &user }).await;
            let _ = other.database(&db).drop().await;
            env.state.disconnect(&id).await;
        },
    )
    .await;
}

// ---- Redis --------------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn redis_clients_and_client_kill() {
    use redis::IntoConnectionInfo;
    let Some(url) = std::env::var("TEST_REDIS_URL")
        .ok()
        .filter(|u| !u.is_empty())
    else {
        eprintln!("TEST_REDIS_URL not set; skipping");
        return;
    };
    let info = url.as_str().into_connection_info().unwrap();
    let mut cfg = config(DbKind::Redis);
    let redis::ConnectionAddr::Tcp(host, port) = info.addr().clone() else {
        panic!("plain TCP expected");
    };
    cfg.host = Some(host.clone());
    cfg.port = Some(port);
    let pw = info.redis_settings().password().map(str::to_owned);
    let env = env();
    let id = add(&env, cfg.clone(), pw).await;
    let acl_user = format!("status_test_{}", suffix());
    let client = redis::Client::open(url.as_str()).unwrap();
    let admin = client.get_multiplexed_async_connection().await.unwrap();

    with_cleanup(
        async {
            let mon = open_in(&env.state, &env.monitors, &id).await.unwrap().id;
            let _meta = env.state.meta(&id, None).await.unwrap();
            let snap = snapshot_in(&env.state, &env.monitors, &mon).await.unwrap();
            assert!(snap.metrics.iter().any(|m| m.key == "memory"));
            assert!(snap.metrics.iter().any(|m| m.key == "hitRate"));
            assert!(snap.counters.iter().any(|c| c.key == "commands"));
            let meta_row = snap
                .sessions
                .iter()
                .find(|r| r.own.as_ref().is_some_and(|o| o.role == OwnRole::Meta))
                .expect("metadata connection marked");
            assert!(kill_in(
                &env.state,
                &env.monitors,
                &mon,
                &meta_row.id,
                KillMode::Session
            )
            .await
            .is_err());
            eprintln!(
                "Redis refresh took {:.1} ms ({} clients)",
                snap.took_ms,
                snap.sessions.len()
            );

            // A blocked client of another program, then CLIENT KILL.
            let mut victim = client.get_multiplexed_async_connection().await.unwrap();
            let _: () = redis::cmd("CLIENT")
                .arg("SETNAME")
                .arg("status-victim")
                .query_async(&mut victim)
                .await
                .unwrap();
            let mut v2 = victim.clone();
            let blocked = tokio::spawn(async move {
                redis::cmd("BLPOP")
                    .arg(format!("status-test:{}", suffix()))
                    .arg(30)
                    .query_async::<redis::Value>(&mut v2)
                    .await
            });
            let snap = wait_for(&env, &mon, "the blocked client", |s| {
                s.sessions
                    .iter()
                    .any(|r| r.app.as_deref() == Some("status-victim") && r.wait.is_some())
            })
            .await;
            let row = snap
                .sessions
                .iter()
                .find(|r| r.app.as_deref() == Some("status-victim"))
                .unwrap();
            assert_eq!(row.command.as_deref(), Some("blpop"));
            assert!(!row.idle);
            kill_in(&env.state, &env.monitors, &mon, &row.id, KillMode::Session)
                .await
                .unwrap();
            let r = tokio::time::timeout(Duration::from_secs(5), blocked)
                .await
                .expect("client dropped")
                .unwrap();
            assert!(
                r.is_err(),
                "the blocked command fails when its client is killed"
            );
            let snap = snapshot_in(&env.state, &env.monitors, &mon).await.unwrap();
            assert!(snap
                .sessions
                .iter()
                .all(|r| r.app.as_deref() != Some("status-victim")));
            let e = kill_in(&env.state, &env.monitors, &mon, &row.id, KillMode::Session)
                .await
                .unwrap_err();
            assert!(e.message.contains("没有找到"));

            let sizes = sizes_in(&env.state, &env.monitors, &mon, None)
                .await
                .unwrap();
            assert!(sizes.databases.iter().all(|d| d.name.starts_with("db")));

            // A user without CLIENT / SLOWLOG.
            let pw = temp_password();
            let _: () = redis::cmd("ACL")
                .arg("SETUSER")
                .arg(&acl_user)
                .arg("on")
                .arg(format!(">{pw}"))
                .arg("~*")
                .arg("+@all")
                .arg("-client")
                .arg("-slowlog")
                .query_async(&mut admin.clone())
                .await
                .unwrap();
            let mut limited = cfg.clone();
            limited.user = Some(acl_user.clone());
            limited.name = "limited".into();
            let lid = add(&env, limited, Some(pw.clone())).await;
            let lmon = open_in(&env.state, &env.monitors, &lid).await.unwrap().id;
            let snap = snapshot_in(&env.state, &env.monitors, &lmon).await.unwrap();
            let n = snap
                .notices
                .iter()
                .find(|n| n.scope == "sessions")
                .expect("notice without CLIENT");
            assert!(n.hint.as_deref().unwrap().contains("client|list"), "{n:?}");
            assert!(snap.notices.iter().any(|n| n.scope == "slowlog"));
            assert!(
                snap.metrics.iter().any(|m| m.key == "memory"),
                "INFO still works"
            );
            let e = kill_in(
                &env.state,
                &env.monitors,
                &lmon,
                "999999",
                KillMode::Session,
            )
            .await
            .unwrap_err();
            assert_eq!(e.code.as_deref(), Some("PERMISSION"), "{e:?}");
            close_in(&env.monitors, &lmon).await;
            close_in(&env.monitors, &mon).await;
            env.state.disconnect(&lid).await;
        },
        async {
            let _: Result<(), _> = redis::cmd("ACL")
                .arg("DELUSER")
                .arg(&acl_user)
                .query_async(&mut admin.clone())
                .await;
            env.state.disconnect(&id).await;
        },
    )
    .await;
}

// ---- SQLite -------------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sqlite_pages_and_maintenance() {
    let env = env();
    let sample = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../examples/sample.sqlite");
    let before = std::fs::read(&sample).unwrap();
    let copy = env.dir.join("status.sqlite");
    std::fs::copy(&sample, &copy).unwrap();
    let mut cfg = config(DbKind::Sqlite);
    cfg.file_path = Some(copy.to_string_lossy().into_owned());
    let id = add(&env, cfg, None).await;
    let mon = open_in(&env.state, &env.monitors, &id).await.unwrap().id;

    let snap = snapshot_in(&env.state, &env.monitors, &mon).await.unwrap();
    let get = |k: &str| {
        snap.metrics
            .iter()
            .find(|m| m.key == k)
            .unwrap_or_else(|| panic!("{k}"))
            .clone()
    };
    assert!(get("fileSize").value.ends_with("MB") || get("fileSize").value.ends_with("KB"));
    let pages: i64 = get("pages").value.parse().unwrap();
    assert!(pages > 10);
    assert!(snap.sessions.is_empty());

    // Free pages after a big delete; VACUUM gives them back.
    let sid = env.state.open_session(&id, None).await.unwrap();
    sql(
        &env,
        &sid,
        "CREATE TABLE status_junk AS SELECT * FROM order_items",
    )
    .await;
    sql(&env, &sid, "DROP TABLE status_junk").await;
    let snap = snapshot_in(&env.state, &env.monitors, &mon).await.unwrap();
    let free: i64 = snap
        .metrics
        .iter()
        .find(|m| m.key == "freePages")
        .unwrap()
        .value
        .parse()
        .unwrap();
    assert!(free > 0);
    env.state.close_session(&sid).await.unwrap();

    let sizes = sizes_in(&env.state, &env.monitors, &mon, None)
        .await
        .unwrap();
    if sizes.notices.is_empty() {
        assert!(sizes.tables.iter().any(|t| t.name == "order_items"));
    } else {
        eprintln!("no dbstat: {:?}", sizes.notices);
    }

    let check = sqlite_in(&env.monitors, &mon, SqliteAction::IntegrityCheck)
        .await
        .unwrap();
    assert!(check.ok && check.messages.is_empty());
    sqlite_in(&env.monitors, &mon, SqliteAction::Analyze)
        .await
        .unwrap();
    let v = sqlite_in(&env.monitors, &mon, SqliteAction::Vacuum)
        .await
        .unwrap();
    assert!(
        v.after.unwrap() < v.before.unwrap(),
        "VACUUM shrank the file: {v:?}"
    );
    let snap = snapshot_in(&env.state, &env.monitors, &mon).await.unwrap();
    assert_eq!(
        snap.metrics
            .iter()
            .find(|m| m.key == "freePages")
            .unwrap()
            .value,
        "0"
    );
    close_in(&env.monitors, &mon).await;
    env.state.disconnect(&id).await;
    assert_eq!(
        std::fs::read(&sample).unwrap(),
        before,
        "examples/sample.sqlite unchanged"
    );
}
