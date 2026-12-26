//! What happens when the backup before a statement waits
//! on a lock. "Stop" just stops it: nothing runs, nothing is asked, the open transaction is
//! told about. A PostgreSQL transaction that failed while the backup was planned says it has
//! to be rolled back first.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing, clippy::disallowed_methods)]

mod backup_common;

use std::time::Duration;

use backup_common::*;
use db_client_lib::backup::before::Choice;
use db_client_lib::commands::query::cancel_in;

/// Presses "Stop" until the statement ends (each wait is short).
async fn stop(env: &Env, sid: &str) {
    tokio::time::sleep(Duration::from_millis(400)).await;
    cancel_in(&env.state, sid).await.unwrap();
}

#[tokio::test]
async fn pg_stop_while_the_backup_waits() {
    let Some((cfg, pw)) = pg_from_env() else { return skipped("backup_stop", "no PostgreSQL server") };
    let env = Env::new();
    let id = env.add(cfg, pw).await;
    let (tab, other) = (env.tab(&id).await, env.tab(&id).await);
    let t = format!("n115_stop_{}", short());
    tab.ok(&format!("CREATE TABLE {t} (id int PRIMARY KEY, v int)")).await;
    tab.ok(&format!("INSERT INTO {t} VALUES (1, 1), (2, 2)")).await;
    // A row lock (the backup's FOR UPDATE waits) and the whole table (the catalog queries do).
    for lock in [format!("SELECT * FROM {t} WHERE id = 1 FOR UPDATE"), format!("LOCK TABLE {t} IN ACCESS EXCLUSIVE MODE")] {
        other.ok("BEGIN").await;
        other.ok(&lock).await;
        let sql = format!("UPDATE {t} SET v = 9 WHERE id = 1");
        let (r, ()) = tokio::join!(tab.run_backup(&sql, Choice::Auto), stop(&env, &tab.sid));
        let e = r.err().unwrap_or_else(|| panic!("{lock}: the statement ran"));
        assert_eq!(e.code.as_deref(), Some("CANCELLED"), "{lock}: {} {:?}", e.message, e.data);
        // Nothing of ours is left open.
        assert_eq!(e.data.as_ref().unwrap()["tx"]["status"], "idle", "{lock}");
        other.ok("ROLLBACK").await;
        assert_eq!(tab.rows(&format!("SELECT v FROM {t} ORDER BY id")).await, [["1"], ["2"]], "{lock}");
    }
    assert!(env.list(&id).is_empty(), "a backup of a statement that never ran");
    // A "Stop" from before doesn't stop the next statement.
    cancel_in(&env.state, &tab.sid).await.unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    tab.run_backup(&format!("UPDATE {t} SET v = 9 WHERE id = 1"), Choice::Auto).await.unwrap();
    assert_eq!(tab.rows(&format!("SELECT v FROM {t} ORDER BY id")).await, [["9"], ["2"]]);
    tab.ok(&format!("DROP TABLE {t}")).await;
}

#[tokio::test]
async fn mysql_stop_while_the_backup_waits() {
    let Some((cfg, pw)) = mysql_from_env() else { return skipped("backup_stop", "no MySQL server") };
    let env = Env::new();
    let id = env.add(cfg, pw).await;
    let (tab, other) = (env.tab(&id).await, env.tab(&id).await);
    let t = format!("n115_stop_{}", short());
    tab.ok(&format!("CREATE TABLE {t} (id int PRIMARY KEY, v int) ENGINE=InnoDB")).await;
    tab.ok(&format!("INSERT INTO {t} VALUES (1, 1), (2, 2)")).await;
    other.ok("START TRANSACTION").await;
    other.ok(&format!("SELECT * FROM {t} WHERE id = 1 FOR UPDATE")).await;
    let sql = format!("UPDATE {t} SET v = 9 WHERE id = 1");
    let (r, ()) = tokio::join!(tab.run_backup(&sql, Choice::Auto), stop(&env, &tab.sid));
    let e = r.expect_err("the statement ran");
    assert_eq!(e.code.as_deref(), Some("CANCELLED"), "{} {:?}", e.message, e.data);
    other.ok("ROLLBACK").await;
    assert_eq!(tab.rows(&format!("SELECT v FROM {t} ORDER BY id")).await, [["1"], ["2"]]);
    assert!(env.list(&id).is_empty());
    tab.ok(&format!("DROP TABLE {t}")).await;
}

/// A transaction of the user's with a `lock_timeout`, another session
/// holding the table. The first query that waits fails and takes the transaction with it.
#[tokio::test]
async fn pg_transaction_that_failed_meanwhile() {
    let Some((cfg, pw)) = pg_from_env() else { return skipped("backup_stop", "no PostgreSQL server") };
    let env = Env::new();
    let id = env.add(cfg, pw).await;
    let (tab, other) = (env.tab(&id).await, env.tab(&id).await);
    let t = format!("n115_abort_{}", short());
    tab.ok(&format!("CREATE TABLE {t} (id int PRIMARY KEY, v int)")).await;
    tab.ok(&format!("INSERT INTO {t} VALUES (1, 1), (2, 2)")).await;
    for lock in [format!("SELECT * FROM {t} WHERE id = 1 FOR UPDATE"), format!("LOCK TABLE {t} IN ACCESS EXCLUSIVE MODE")] {
        other.ok("BEGIN").await;
        other.ok(&lock).await;
        tab.ok("BEGIN").await;
        tab.ok("SET LOCAL lock_timeout = '200ms'").await;
        let e = tab.run_backup(&format!("UPDATE {t} SET v = 9 WHERE id = 1"), Choice::Auto).await.err().unwrap_or_else(|| panic!("{lock}: ran"));
        let data = e.data.as_ref().unwrap();
        assert_eq!(data["tx"]["status"], "failed", "{lock}: {} {data}", e.message);
        assert!(matches!(e.code.as_deref(), Some("BACKUP_DECISION" | "BACKUP_FAILED")), "{lock}: {:?}", e.code);
        assert_eq!(data["txAborted"], true, "{lock}: {data}");
        other.ok("ROLLBACK").await;
        tab.ok("ROLLBACK").await;
        // Rolled back: the same statement works.
        tab.run_backup(&format!("UPDATE {t} SET v = v WHERE id = 1"), Choice::Auto).await.unwrap();
    }
    tab.ok(&format!("DROP TABLE {t}")).await;
}
