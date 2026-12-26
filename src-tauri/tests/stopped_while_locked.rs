//! "Stop" while a tab's request waits for a lock another session holds (an ALTER TABLE, a
//! TRUNCATE, a migration: PostgreSQL's ACCESS EXCLUSIVE, MySQL's LOCK TABLES … WRITE), with
//! another request of the tab queued behind it: both come back within moments, nothing of the
//! queued one runs, the user's transaction is as it was, and the tab's next statement runs.
//! Before, the backup's planning and a read gave up only when the lock was let go, and a
//! PostgreSQL statement with no transaction open was sent again after the cancel, and ran.
//!
//! Env: TEST_PG_URL, TEST_MYSQL_URL / TEST_MYSQL_ROOT_URL.

mod backup_common;
use backup_common::*;
use db_client_lib::backup::before::{Choice, Plan};
use db_client_lib::commands::backup::{backup_plan_in, backup_plan_rows_in};
use db_client_lib::commands::edit::SaveGroup;
use db_client_lib::commands::query::{cancel_in, execute_with, fetch_page_in, tx_end_in, ExecuteOutcome};
use db_client_lib::drivers::{DbKind, PageRequest, TableRef, TxStatus};
use db_client_lib::edit::{CellValue, Change};
use db_client_lib::error::DbError;
use db_client_lib::value::Cell;
use std::future::Future;
use std::time::{Duration, Instant};

/// How long after the press both requests must be back.
const BACK_WITHIN: Duration = Duration::from_secs(3);
/// When "Stop" is pressed, and how long the other session keeps the lock.
const PRESS_AT: Duration = Duration::from_secs(1);
const LOCK_FOR: Duration = Duration::from_secs(7);

fn table(kind: DbKind, db: &str, name: &str) -> TableRef {
    TableRef { database: db.into(), schema: (kind == DbKind::Postgres).then(|| "public".into()), name: name.into() }
}

fn delete(id: &str) -> Change {
    Change::Delete { key: vec![CellValue { column: "id".into(), value: Cell::Text(id.into()) }] }
}

async fn manual(env: &Env, sid: &str, sql: &str) -> Result<ExecuteOutcome, DbError> {
    execute_with(&env.state, sid, sql.to_owned(), None, None, true, None, Choice::Skip).await
}

async fn ids(t: &Tab<'_>, sql: &str) -> Vec<String> {
    t.rows(sql).await.into_iter().map(|r| r.join("=")).collect()
}

fn said<T>(r: &Result<T, DbError>) -> String {
    match r {
        Ok(_) => "ok".to_owned(),
        Err(e) => format!("{} {:?}", e.message, e.code),
    }
}

/// A cancel's answer: "stopped" (CANCELLED), or the server's own (PostgreSQL 57014, MySQL
/// `1317 (70100)`).
fn stopped(e: &DbError) -> bool {
    matches!(e.code.as_deref().and_then(|c| c.split(' ').next()), Some("CANCELLED" | "57014" | "1317" | "70100"))
}

/// `f`'s answer and when it came.
async fn timed<T>(f: impl Future<Output = T>) -> (T, Instant) {
    let r = f.await;
    (r, Instant::now())
}

/// "Stop" pressed on the tab at `PRESS_AT`; the moment it was pressed (answers can come back
/// before the cancel has been sent).
async fn press(env: &Env, sid: &str) -> Instant {
    tokio::time::sleep(PRESS_AT).await;
    let pressed = Instant::now();
    let _ = cancel_in(&env.state, sid).await;
    pressed
}

/// The other session takes the lock on `name` now; the returned future lets it go after
/// `LOCK_FOR`.
async fn lock<'a>(env: &'a Env, locker: &'a Tab<'_>, kind: DbKind, name: &str) -> impl Future<Output = ()> + 'a {
    match kind {
        DbKind::Postgres => manual(env, &locker.sid, &format!("LOCK TABLE {name} IN ACCESS EXCLUSIVE MODE")).await.unwrap(),
        _ => locker.run_backup(&format!("LOCK TABLES {name} WRITE"), Choice::Skip).await.unwrap(),
    };
    async move {
        tokio::time::sleep(LOCK_FOR).await;
        unlock(env, locker, kind).await;
    }
}

async fn unlock(env: &Env, locker: &Tab<'_>, kind: DbKind) {
    match kind {
        DbKind::Postgres => {
            let _ = tx_end_in(&env.state, &locker.sid, false, None).await;
        }
        _ => {
            let _ = locker.run_backup("UNLOCK TABLES", Choice::Skip).await;
        }
    }
}

async fn tables(t: &Tab<'_>) {
    t.ok("CREATE TABLE p(id int PRIMARY KEY, v int)").await;
    t.ok("CREATE TABLE c(id int PRIMARY KEY, p int, FOREIGN KEY(p) REFERENCES p(id) ON DELETE CASCADE)").await;
    t.ok("CREATE TABLE u(id int PRIMARY KEY, v int)").await;
    t.ok("INSERT INTO p VALUES(1,1),(2,2),(3,3)").await;
    t.ok("INSERT INTO c VALUES(10,1),(11,1),(12,2)").await;
    t.ok("INSERT INTO u VALUES(1,1)").await;
}

/// What a plan says, without sizes (which the server may estimate a little differently).
fn shape(plans: &[Plan]) -> String {
    plans
        .iter()
        .map(|p| format!("{:?} {:?} {}", p.mode, p.tables.iter().map(|t| (&t.name, format!("{:?}", t.reached), t.cascade, t.whole)).collect::<Vec<_>>(), p.needs_decision))
        .collect::<Vec<_>>()
        .join("; ")
}

/// The backup's planning for the confirmation before a statement (or the preview before a
/// grid save) stuck on a lock, in the user's transaction, with the user's next statement queued
/// behind it: "Stop" brings both back, the statement doesn't run, the user's earlier change is
/// still there, and the next statement runs. Without "Stop", the plan is what it is unlocked.
#[tokio::test(flavor = "multi_thread")]
async fn a_stuck_backup_plan_and_the_statement_behind_it_stop_together() {
    let name = "a_stuck_backup_plan_and_the_statement_behind_it_stop_together";
    for kind in [DbKind::Postgres, DbKind::Mysql] {
        own_db(kind, name, async |env, id, db| {
            let t = env.tab(id).await;
            let locker = env.tab(id).await;
            tables(&t).await;
            let statement = "DELETE FROM p WHERE id = 1".to_owned();
            let group = SaveGroup { table: table(kind, db, "p"), key: None, changes: vec![delete("1")] };
            for (rows, in_tx) in [(false, true), (true, true), (false, false), (true, false)] {
                let what = format!("{kind:?} {}, {}", if rows { "the save's preview" } else { "the statement's plan" }, if in_tx { "in the user's transaction" } else { "no transaction" });
                let plan = async || match rows {
                    true => backup_plan_rows_in(&env.state, &t.sid, None, std::slice::from_ref(&group)).await,
                    false => backup_plan_in(&env.state, &t.sid, None, std::slice::from_ref(&statement), false).await,
                };
                // The user's change from before, in their transaction.
                let begin = async || {
                    if in_tx {
                        manual(env, &t.sid, "INSERT INTO u VALUES(9,9)").await.unwrap();
                    }
                };
                let end = async || {
                    if in_tx {
                        tx_end_in(&env.state, &t.sid, false, None).await.unwrap();
                    }
                };
                // The preview counts the rows the foreign key reaches: the lock is on those. It
                // is taken before the user's transaction starts (a plan run in it keeps its read
                // locks until it ends).
                let locked = if rows { "c" } else { "p" };
                begin().await;
                let unlocked = shape(&plan().await.unwrap_or_else(|e| panic!("{what}: {e}")));
                end().await;

                // Without "Stop": the plan waits for the lock (let go sooner here) and is the same.
                drop(lock(env, &locker, kind, locked).await);
                begin().await;
                let release = async {
                    tokio::time::sleep(Duration::from_millis(600)).await;
                    unlock(env, &locker, kind).await;
                };
                let (waited, ()) = tokio::join!(plan(), release);
                assert_eq!(shape(&waited.unwrap_or_else(|e| panic!("{what}, not stopped: {e}"))), unlocked, "{what}, not stopped");
                end().await;

                // With "Stop".
                let release = lock(env, &locker, kind, locked).await;
                begin().await;
                let queued = async {
                    tokio::time::sleep(Duration::from_millis(150)).await;
                    execute_with(&env.state, &t.sid, "UPDATE u SET v = 0 WHERE id = 1".into(), None, None, in_tx, None, Choice::Skip).await
                };
                let ((pl, pl_at), (q, q_at), pressed, ()) = tokio::join!(timed(plan()), timed(queued), press(env, &t.sid), release);
                let why = format!("{what}: the plan {} after {:?}, the statement {} after {:?}", said(&pl), pl_at.saturating_duration_since(pressed), said(&q), q_at.saturating_duration_since(pressed));
                assert!(pl_at.saturating_duration_since(pressed) < BACK_WITHIN && q_at.saturating_duration_since(pressed) < BACK_WITHIN, "{why}");
                let now = ids(&t, "SELECT id, v FROM u ORDER BY id").await;
                if kind == DbKind::Postgres {
                    // Stuck on the lock when "Stop" came: both stopped.
                    assert!(pl.as_ref().is_err_and(stopped), "{why}");
                    assert!(q.as_ref().is_err_and(|e| e.code.as_deref() == Some("CANCELLED")), "{why}");
                }
                // The next statement ran (in the user's transaction, which still has their row);
                // the queued one's change is there only if it said it ran.
                let mut expect = vec![if q.is_ok() { "1=0" } else { "1=1" }];
                if in_tx {
                    expect.push("9=9");
                }
                assert_eq!(now, expect, "{why}");
                let tx = t.run_backup("SELECT 1", Choice::Skip).await.unwrap().tx.status;
                assert_eq!(tx, if in_tx { TxStatus::Active } else { TxStatus::Idle }, "{why}");
                end().await;
                t.ok("UPDATE u SET v = 1 WHERE id = 1").await;
                println!("{why}");
            }
        })
        .await;
    }
}

/// A page of rows stuck on a lock (no transaction open), with a statement queued behind it:
/// "Stop" brings both back and the statement doesn't run.
#[tokio::test(flavor = "multi_thread")]
async fn a_stuck_read_and_the_statement_behind_it_stop_together() {
    let name = "a_stuck_read_and_the_statement_behind_it_stop_together";
    for kind in [DbKind::Postgres, DbKind::Mysql] {
        own_db(kind, name, async |env, id, db| {
            let t = env.tab(id).await;
            let locker = env.tab(id).await;
            let other = env.tab(id).await;
            tables(&t).await;
            for round in 0..2 {
                let release = lock(env, &locker, kind, "p").await;
                let page = PageRequest { table: table(kind, db, "p"), sort: None, offset: 0, limit: 50, filter: None, rowid: None, key: vec!["id".into()] };
                let queued = async {
                    tokio::time::sleep(Duration::from_millis(150)).await;
                    t.run_backup("UPDATE u SET v = 0 WHERE id = 1", Choice::Skip).await
                };
                let ((r, r_at), (q, q_at), pressed, ()) = tokio::join!(timed(fetch_page_in(&env.state, &t.sid, page)), timed(queued), press(env, &t.sid), release);
                let why = format!("{kind:?} {round}: the page {} after {:?}, the statement {} after {:?}", said(&r), r_at.saturating_duration_since(pressed), said(&q), q_at.saturating_duration_since(pressed));
                assert!(r_at.saturating_duration_since(pressed) < BACK_WITHIN && q_at.saturating_duration_since(pressed) < BACK_WITHIN, "{why}");
                assert!(r.as_ref().is_err_and(stopped), "{why}");
                assert!(q.as_ref().is_err_and(|e| e.code.as_deref() == Some("CANCELLED")), "{why}");
                assert_eq!(ids(&other, "SELECT id, v FROM u").await, ["1=1"], "{why}");
                assert_eq!(ids(&t, "SELECT id FROM p ORDER BY id").await, ["1", "2", "3"], "{why}: the next read works");
                println!("{why}");
            }
        })
        .await;
    }
}

/// PostgreSQL, no transaction open, no backup (backups off, or skipped for this statement): a
/// SELECT or an UPDATE waiting for the lock. "Stop" brings it back at once, it isn't sent again
/// (the session is idle while the lock is still held), and the UPDATE changed nothing once the
/// lock went.
#[tokio::test(flavor = "multi_thread")]
async fn a_statement_waiting_for_a_lock_stops_and_never_runs() {
    let name = "a_statement_waiting_for_a_lock_stops_and_never_runs";
    own_db(DbKind::Postgres, name, async |env, id, _db| {
        let t = env.tab(id).await;
        let locker = env.tab(id).await;
        let other = env.tab(id).await;
        tables(&t).await;
        let pid = t.rows("SELECT pg_backend_pid()").await[0][0].clone();
        for (sql, backups) in [("SELECT * FROM p", true), ("UPDATE p SET v = v + 100 WHERE id = 2", true), ("UPDATE p SET v = v + 100 WHERE id = 2", false)] {
            env.set_before_change(id, backups);
            let release = lock(env, &locker, DbKind::Postgres, "p").await;
            // While the lock is still held: what the tab's server process does.
            let doing = async {
                tokio::time::sleep(PRESS_AT + Duration::from_secs(2)).await;
                ids(&other, &format!("SELECT state FROM pg_stat_activity WHERE pid = {pid}")).await
            };
            let ((r, r_at), pressed, doing, ()) = tokio::join!(timed(t.run_backup(sql, Choice::Skip)), press(env, &t.sid), doing, release);
            let why = format!("{sql} (backups {}): {} after {:?}; then the session was {doing:?}", if backups { "on, skipped" } else { "off" }, said(&r), r_at.saturating_duration_since(pressed));
            assert!(r_at.saturating_duration_since(pressed) < BACK_WITHIN, "{why}");
            assert!(r.as_ref().is_err_and(stopped), "{why}");
            assert_eq!(doing, ["idle"], "{why}: not sent again");
            assert_eq!(ids(&other, "SELECT id, v FROM p ORDER BY id").await, ["1=1", "2=2", "3=3"], "{why}");
            println!("{why}");
        }
        env.set_before_change(id, true);
    })
    .await;
}
