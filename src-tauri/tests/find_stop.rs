//! Stop pressed while a worker connects (or is about to send its
//! table's statement), and while the statement runs. `find::run` returns within 0.5 s, and right
//! after it no statement of the search is running on the server (pg_stat_activity, PROCESSLIST).
//! 1.17.0 before the fix: stopped at "checking", the statement was sent anyway; `run` returned
//! 2 s later and the statement kept running on PostgreSQL for seconds.
//!
//! Databases of its own (`v118_find_stop_…`, dropped): PostgreSQL (`TEST_PG_URL`), MySQL 8.4
//! (`TEST_MYSQL_ROOT_URL`), MariaDB (`TEST_MARIADB_URL`). SKIPPED when unset.
#![allow(clippy::disallowed_methods)]

mod backup_common;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use backup_common::{own_db_on, pg_from_env, short, skipped, Env, Tab};
use db_client_lib::drivers::DbKind;
use db_client_lib::find::{self, Event, Kind, Mode, Request};
use db_client_lib::store::config::ConnectionConfig;

/// Rows per table: each of 4 columns holds 5000 × 'a'; `LIKE '%a…ab%'` reads them slowly.
const ROWS: usize = 1000;
const TABLES: usize = 3;

fn slow() -> String {
    format!("{}b", "a".repeat(999))
}

fn req(conn_id: &str, db: &str) -> Request {
    Request {
        conn_id: conn_id.into(),
        database: Some(db.into()),
        schema: None,
        value: slow(),
        mode: Mode::Contains,
        case_sensitive: false,
        only: String::new(),
        skip: String::new(),
        kinds: vec![Kind::Text],
    }
}

#[derive(Clone, Copy, Debug)]
enum When {
    /// The first table's "checking": its worker has a connection and is about to send.
    BeforeStatement,
    /// The second table's "checking": its worker is about to connect.
    Connecting,
    /// 1.5 s in: statements running.
    Running,
}

/// A search stopped `when`; (time from Stop to `run` returning, stopped said).
async fn stopped_search(env: &Env, r: Request, when: When) -> (Duration, bool) {
    let cancel = Arc::new(AtomicBool::new(false));
    let stop_at = Arc::new(Mutex::new(None::<Instant>));
    let checking = Arc::new(Mutex::new(0usize));
    let stopped = Arc::new(AtomicBool::new(false));
    let (c, s, n, st) = (cancel.clone(), stop_at.clone(), checking.clone(), stopped.clone());
    let emit = move |e: Event| match (&e, when) {
        (Event::Checking { .. }, When::BeforeStatement | When::Connecting) => {
            let mut k = n.lock().unwrap();
            *k += 1;
            let at = if matches!(when, When::BeforeStatement) { 1 } else { 2 };
            if *k == at && !c.load(Ordering::Relaxed) {
                c.store(true, Ordering::Relaxed);
                *s.lock().unwrap() = Some(Instant::now());
            }
        }
        (Event::Plan { .. }, When::Running) => {
            let (c, s) = (c.clone(), s.clone());
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(1500)).await;
                c.store(true, Ordering::Relaxed);
                *s.lock().unwrap() = Some(Instant::now());
            });
        }
        (Event::End { stopped: true, .. }, _) => st.store(true, Ordering::Relaxed),
        _ => {}
    };
    find::run(&env.state, r, &cancel, &emit).await;
    let took = stop_at.lock().unwrap().map(|t| t.elapsed()).unwrap_or_default();
    (took, stopped.load(Ordering::Relaxed))
}

/// Statements of the search running in `db` now.
async fn left(admin: &Tab<'_>, kind: DbKind, db: &str) -> usize {
    let sql = match kind {
        DbKind::Postgres => format!("SELECT pid FROM pg_stat_activity WHERE datname = '{db}' AND state = 'active' AND query LIKE '/* DBCubby find */%' AND pid <> pg_backend_pid()"),
        _ => format!("SELECT ID FROM information_schema.PROCESSLIST WHERE DB = '{db}' AND COMMAND = 'Query' AND INFO LIKE '/* DBCubby find */%'"),
    };
    admin.rows(&sql).await.len()
}

async fn check(label: &str, env: &Env, kind: DbKind, admin: &Tab<'_>, id: &str, db: &str) {
    for when in [When::BeforeStatement, When::Connecting, When::Running] {
        let (took, stopped) = stopped_search(env, req(id, db), when).await;
        let now = left(admin, kind, db).await;
        // Gone a moment later too (nothing sent after the check).
        tokio::time::sleep(Duration::from_millis(300)).await;
        let later = left(admin, kind, db).await;
        eprintln!("{label} stop {when:?}: run returned {took:?} after Stop; running right after: {now}, 0.3 s later: {later}");
        assert!(stopped, "{label} {when:?}: the search says it was stopped");
        assert!(took <= Duration::from_millis(500), "{label} {when:?}: {took:?}");
        assert_eq!((now, later), (0, 0), "{label} {when:?}");
    }
}

async fn fill(t: &Tab<'_>, kind: DbKind) {
    for i in 1..=TABLES {
        match kind {
            DbKind::Postgres => {
                t.ok(&format!("CREATE TABLE big{i} AS SELECT repeat('a', 5000) a, repeat('a', 5000) b, repeat('a', 5000) c, repeat('a', 5000) d FROM generate_series(1, {ROWS})")).await;
            }
            _ => {
                t.ok(&format!("CREATE TABLE big{i} (a TEXT, b TEXT, c TEXT, d TEXT)")).await;
                t.ok(&format!(
                    "INSERT INTO big{i} WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < {ROWS}) SELECT REPEAT('a', 5000), REPEAT('a', 5000), REPEAT('a', 5000), REPEAT('a', 5000) FROM n"
                ))
                .await;
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stop_while_connecting_or_running_leaves_nothing_on_the_server() {
    // PostgreSQL: a database of its own on the shared server.
    match pg_from_env() {
        Some((cfg, pw)) => {
            let env = Env::new();
            let db = format!("v118_find_stop_{}", short());
            let admin_id = env.add(cfg.clone(), pw.clone()).await;
            let admin = env.tab(&admin_id).await;
            admin.ok(&format!("CREATE DATABASE {db}")).await;
            let id = env.add(ConnectionConfig { id: String::new(), database: Some(db.clone()), ..cfg }, pw).await;
            let r = {
                use futures_util::FutureExt;
                std::panic::AssertUnwindSafe(async {
                    fill(&env.tab(&id).await, DbKind::Postgres).await;
                    check("postgres", &env, DbKind::Postgres, &admin, &id, &db).await;
                })
                .catch_unwind()
                .await
            };
            admin.ok(&format!("DROP DATABASE {db} WITH (FORCE)")).await;
            if let Err(p) = r {
                std::panic::resume_unwind(p);
            }
        }
        None => skipped("find_stop postgres", "TEST_PG_URL not set"),
    }
    for (var, label) in [("TEST_MYSQL_ROOT_URL", "mysql 8.4"), ("TEST_MARIADB_URL", "mariadb")] {
        own_db_on(var, "find_stop", async |env, id, db| {
            fill(&env.tab(id).await, DbKind::Mysql).await;
            // PROCESSLIST read on a connection to the same server.
            let admin = env.tab(id).await;
            check(label, env, DbKind::Mysql, &admin, id, db).await;
        })
        .await;
    }
}
