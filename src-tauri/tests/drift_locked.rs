//! 1.17.0's Windows walk, list 13: the check for outside changes (on connect) counted a table
//! somebody had locked. It stopped waiting after 5 seconds, but the statement stayed on the
//! server until the lock was gone, and nothing could stop it.
//!
//! Databases of its own (`v118_drift_…`, dropped): PostgreSQL (`TEST_PG_URL`), MySQL 8.4
//! (`TEST_MYSQL_ROOT_URL`), MariaDB (`TEST_MARIADB_URL`). SKIPPED when unset.
#![allow(clippy::disallowed_methods)]

mod backup_common;

use std::time::{Duration, Instant};

use backup_common::{own_db_on, pg_from_env, short, skipped, Env, Tab};
use db_client_lib::backup::drift::What;
use db_client_lib::commands::backup::backup_drift_check_in;
use db_client_lib::drivers::DbKind;
use db_client_lib::store::config::ConnectionConfig;

/// Statements of the check waiting or running in `db`.
async fn left(admin: &Tab<'_>, kind: DbKind, db: &str) -> usize {
    let sql = match kind {
        DbKind::Postgres => format!("SELECT pid FROM pg_stat_activity WHERE datname = '{db}' AND state = 'active' AND query LIKE 'SELECT 0, count(*)%' AND pid <> pg_backend_pid()"),
        _ => format!("SELECT ID FROM information_schema.PROCESSLIST WHERE DB = '{db}' AND COMMAND = 'Query' AND INFO LIKE 'SELECT 0, count(*)%'"),
    };
    admin.rows(&sql).await.len()
}

async fn check(label: &str, env: &Env, kind: DbKind, admin: &Tab<'_>, id: &str, db: &str) {
    let t = env.tab(id).await;
    t.ok("CREATE TABLE held (id INT PRIMARY KEY)").await;
    t.ok("CREATE TABLE free_one (id INT PRIMARY KEY)").await;
    let rows: Vec<String> = (1..=300).map(|i| format!("({i})")).collect();
    for n in ["held", "free_one"] {
        t.ok(&format!("INSERT INTO {n} VALUES {}", rows.join(", "))).await;
    }
    t.ok(if kind == DbKind::Postgres { "ANALYZE" } else { "ANALYZE TABLE held, free_one" }).await;
    assert!(backup_drift_check_in(&env.state, id, None).await.unwrap().is_none(), "{label}: first check only records");

    // Somebody holds one table; the other one is emptied.
    t.ok("DELETE FROM free_one").await;
    let holder = env.tab(id).await;
    match kind {
        DbKind::Postgres => {
            holder.ok("BEGIN").await;
            holder.ok("LOCK TABLE held IN ACCESS EXCLUSIVE MODE").await;
        }
        _ => holder.ok("LOCK TABLES held WRITE").await,
    }
    let started = Instant::now();
    let r = backup_drift_check_in(&env.state, id, None).await.unwrap();
    let took = started.elapsed();
    let now = left(admin, kind, db).await;
    eprintln!("{label}: the check took {took:?} with a table locked; its statements left on the server: {now}");
    assert!(took < Duration::from_secs(5), "{label}: {took:?}");
    assert_eq!(now, 0, "{label}");
    // Once a second for the one that is locked, not twice.
    assert!(took < Duration::from_millis(1700), "{label}: {took:?}");
    // The table that isn't locked was still looked at, and the locked one isn't called emptied.
    let changes: Vec<(String, What)> = r.expect("a report").changes.into_iter().map(|c| (c.table, c.what)).collect();
    assert_eq!(changes, [("free_one".to_owned(), What::Emptied { from: 300 })], "{label}");

    // Free again: what happened to it meanwhile is found by the next check.
    holder.ok(if kind == DbKind::Postgres { "COMMIT" } else { "UNLOCK TABLES" }).await;
    t.ok("DELETE FROM held").await;
    let r = backup_drift_check_in(&env.state, id, None).await.unwrap().expect("a report");
    assert_eq!(r.changes.iter().map(|c| (c.table.as_str(), &c.what)).collect::<Vec<_>>(), [("held", &What::Emptied { from: 300 })], "{label}");
}

/// Four locked tables among others: a second each and no more, so the whole check still has
/// a result within its 5 seconds.
async fn several(label: &str, env: &Env, admin: &Tab<'_>, id: &str, db: &str) {
    let t = env.tab(id).await;
    for i in 0..8 {
        t.ok(&format!("CREATE TABLE some{i} (id INT PRIMARY KEY)")).await;
        t.ok(&format!("INSERT INTO some{i} VALUES (1), (2)")).await;
    }
    backup_drift_check_in(&env.state, id, None).await.unwrap();
    t.ok("DELETE FROM some7").await;
    let holder = env.tab(id).await;
    holder.ok("LOCK TABLES some0 WRITE, some2 WRITE, some3 WRITE, some5 WRITE").await;
    let started = Instant::now();
    let r = backup_drift_check_in(&env.state, id, None).await.unwrap();
    let took = started.elapsed();
    eprintln!("{label}: four tables locked, the check took {took:?}");
    let changed: Vec<String> = r.expect("a report").changes.into_iter().map(|c| c.table).collect();
    assert_eq!(changed, ["some7"], "{label}");
    assert!(took < Duration::from_millis(4900), "{label}: {took:?}");
    assert_eq!(left(admin, DbKind::Mysql, db).await, 0, "{label}");
    holder.ok("UNLOCK TABLES").await;
}

/// Disconnecting ends a check at once, and leaves nothing running.
async fn stopped(label: &str, env: &Env, kind: DbKind, admin: &Tab<'_>, id: &str, db: &str) {
    let t = env.tab(id).await;
    // Many locked tables, each waited for in turn.
    for i in 0..12 {
        t.ok(&format!("CREATE TABLE many{i} (id INT PRIMARY KEY)")).await;
    }
    let holder = env.tab(id).await;
    let names: Vec<String> = (0..12).map(|i| format!("many{i}")).collect();
    match kind {
        DbKind::Postgres => {
            holder.ok("BEGIN").await;
            holder.ok(&format!("LOCK TABLE {} IN ACCESS EXCLUSIVE MODE", names.join(", "))).await;
        }
        _ => holder.ok(&format!("LOCK TABLES {}", names.iter().map(|n| format!("{n} WRITE")).collect::<Vec<_>>().join(", "))).await,
    }
    let started = Instant::now();
    let (r, ()) = tokio::join!(backup_drift_check_in(&env.state, id, None), async {
        tokio::time::sleep(Duration::from_millis(1200)).await;
        env.state.backups.drift_running.stop(id);
    });
    let took = started.elapsed();
    eprintln!("{label}: stopped after 1.2 s, back after {took:?}");
    assert!(r.unwrap().is_none(), "{label}");
    assert!(took < Duration::from_millis(2200), "{label}: {took:?}");
    assert_eq!(left(admin, kind, db).await, 0, "{label}");
    holder.ok(if kind == DbKind::Postgres { "ROLLBACK" } else { "UNLOCK TABLES" }).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn postgres_locked_table() {
    let Some((cfg, pw)) = pg_from_env() else { return skipped("postgres_locked_table", "TEST_PG_URL") };
    let env = Env::new();
    let db = format!("v118_drift_{}", short());
    let admin_id = env.add(cfg.clone(), pw.clone()).await;
    let admin = env.tab(&admin_id).await;
    admin.ok(&format!("CREATE DATABASE {db}")).await;
    let id = env.add(ConnectionConfig { id: String::new(), database: Some(db.clone()), ..cfg }, pw).await;
    let r = {
        use futures_util::FutureExt;
        std::panic::AssertUnwindSafe(async {
            check("PostgreSQL", &env, DbKind::Postgres, &admin, &id, &db).await;
            stopped("PostgreSQL", &env, DbKind::Postgres, &admin, &id, &db).await;
        })
        .catch_unwind()
        .await
    };
    env.state.disconnect(&id).await;
    admin.ok(&format!("DROP DATABASE {db} WITH (FORCE)")).await;
    if let Err(p) = r {
        std::panic::resume_unwind(p);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mysql_locked_table() {
    on_mysql("TEST_MYSQL_ROOT_URL", "MySQL").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mariadb_locked_table() {
    on_mysql("TEST_MARIADB_URL", "MariaDB").await;
}

async fn on_mysql(var: &str, label: &str) {
    own_db_on(var, "drift", async |env, id, db| {
        let admin = env.tab(id).await;
        check(label, env, DbKind::Mysql, &admin, id, db).await;
        several(label, env, &admin, id, db).await;
        stopped(label, env, DbKind::Mysql, &admin, id, db).await;
    })
    .await;
}
