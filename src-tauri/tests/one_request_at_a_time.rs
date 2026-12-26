//! Requests that send BEGIN, SAVEPOINT, ROLLBACK, COMMIT or SET LOCAL on a tab's session take
//! turns there: a statement, a table save, a query plan, the backup's planning and Commit,
//! started at the same time on one tab (the interface lets an estimate, a plan or the backup's
//! counting go on beside a statement or a save), never run in between each other's statements.
//! Before, a plan's savepoint could be rolled back with a statement inside it, and the
//! statement still said it had run.
//!
//! Each test starts the two requests a little further apart every round, so that the second
//! one lands everywhere inside the first. Env: TEST_PG_URL (a server of the test's own is best:
//! many rounds), TEST_MYSQL_URL / TEST_MYSQL_ROOT_URL; SQLite always.

mod backup_common;
use backup_common::*;
use db_client_lib::backup::before::Choice;
use db_client_lib::commands::backup::{backup_plan_in, backup_plan_rows_in};
use db_client_lib::commands::edit::{save_with, SaveGroup};
use db_client_lib::commands::explain::explain_in;
use db_client_lib::commands::query::{cancel_in, execute_with, tx_end_in, ExecuteOutcome};
use db_client_lib::drivers::{DbKind, TableRef, TxStatus};
use db_client_lib::edit::{CellValue, Change};
use db_client_lib::error::DbError;
use db_client_lib::explain::ExplainMode;
use db_client_lib::value::Cell;
use std::time::{Duration, Instant};

const KINDS: [DbKind; 3] = [DbKind::Postgres, DbKind::Mysql, DbKind::Sqlite];

fn table(kind: DbKind, db: &str, name: &str) -> TableRef {
    TableRef {
        database: if kind == DbKind::Sqlite { "main".into() } else { db.into() },
        schema: (kind == DbKind::Postgres).then(|| "public".into()),
        name: name.into(),
    }
}

fn delete(id: &str) -> Change {
    Change::Delete { key: vec![CellValue { column: "id".into(), value: Cell::Text(id.into()) }] }
}

/// Where the second request starts in round `i`: from the start of the first to a little past
/// its end (`took`, measured once), in `steps` steps.
fn offset(i: u64, steps: u64, took: Duration) -> Duration {
    took.mul_f64(1.25 * (i % steps) as f64 / steps as f64)
}

/// Rounds per database: MySQL opens connections for its KILLs, and the shared servers are
/// slower.
fn rounds(kind: DbKind, pg: u64) -> u64 {
    match kind {
        DbKind::Postgres => pg,
        DbKind::Mysql => 40,
        _ => 100,
    }
}

async fn manual(env: &Env, sid: &str, sql: &str) -> Result<ExecuteOutcome, DbError> {
    execute_with(&env.state, sid, sql.to_owned(), None, None, true, None, Choice::Skip).await
}

async fn ids(t: &Tab<'_>, sql: &str) -> Vec<String> {
    t.rows(sql).await.into_iter().map(|r| r.join("=")).collect()
}

/// [`ids`], or what the session said when it couldn't read them (its transaction failed).
async fn ids_or(t: &Tab<'_>, sql: &str) -> Result<Vec<String>, String> {
    match t.run_backup(sql, Choice::Skip).await {
        Ok(out) => Ok(out.results[0]
            .rows
            .iter()
            .map(|r| r.iter().map(|c| if let Cell::Text(x) = c { x.clone() } else { format!("{c:?}") }).collect::<Vec<_>>().join("="))
            .collect()),
        Err(e) => Err(format!("reading the rows: {} {:?}", e.message, e.code)),
    }
}

fn said(r: &Result<impl Sized, DbError>) -> String {
    match r {
        Ok(_) => "ok".to_owned(),
        Err(e) => format!("{} {:?}", e.message, e.code),
    }
}

/// An estimate (the AI's, after a suggestion is accepted) while a DELETE runs on the same tab:
/// in the user's transaction or not, backed up or not. What says it ran is in.
#[tokio::test(flavor = "multi_thread")]
async fn an_estimate_beside_a_statement_never_undoes_it() {
    let name = "an_estimate_beside_a_statement_never_undoes_it";
    own_db(DbKind::Postgres, name, async |env, id, _db| {
        let t = env.tab(id).await;
        t.ok("CREATE TABLE p(id int PRIMARY KEY, v int)").await;
        for (open, choice) in [(true, Choice::Auto), (true, Choice::Skip), (false, Choice::Auto), (false, Choice::Skip)] {
            let what = format!("{} transaction, {:?}", if open { "the user's" } else { "no" }, choice);
            let reset = async || {
                t.ok("DELETE FROM p").await;
                t.ok("INSERT INTO p VALUES(1,1),(2,2),(3,3)").await;
                if open {
                    manual(env, &t.sid, "INSERT INTO p VALUES(9,9)").await.unwrap();
                }
            };
            let run = || execute_with(&env.state, &t.sid, "DELETE FROM p WHERE id = 1".into(), None, None, open, None, choice);
            reset().await;
            let started = Instant::now();
            run().await.unwrap();
            let took = started.elapsed();
            if open {
                t.ok("ROLLBACK").await;
            }
            for i in 0..200u64 {
                reset().await;
                let at = offset(i, 50, took);
                let estimate = async {
                    tokio::time::sleep(at).await;
                    explain_in(&env.state, &t.sid, "SELECT * FROM p".into(), ExplainMode::Estimate, None, false, None).await
                };
                let (r, e) = tokio::join!(run(), estimate);
                let now = ids_or(&t, "SELECT id FROM p ORDER BY id").await.unwrap_or_else(|why| panic!("{what} {i}: {why}; the DELETE: {}; the estimate: {}", said(&r), said(&e)));
                let gone = !now.contains(&"1".to_owned());
                assert!(r.is_err() || gone, "{what} {i}: the DELETE said it ran, the row is still there; the estimate: {}", said(&e));
                assert!(r.is_ok(), "{what} {i}: the DELETE: {}; the estimate: {}", said(&r), said(&e));
                assert!(e.is_ok(), "{what} {i}: the estimate: {}", said(&e));
                if open {
                    assert!(now.contains(&"9".to_owned()), "{what} {i}: the user's own row went: {now:?}");
                    let tx = t.run_backup("SELECT 1", Choice::Skip).await.unwrap().tx.status;
                    assert_eq!(tx, TxStatus::Active, "{what} {i}");
                    t.ok("ROLLBACK").await;
                }
            }
            println!("{what}: 200 rounds, the statement took {took:?}");
        }
    })
    .await;
}

/// The estimate started first, in the user's transaction, and a statement or a table save started
/// while it runs: that is the order the interface allows (the estimate starts by itself after an
/// AI suggestion is accepted and doesn't make the tab busy; Run, a save of the results and Commit
/// stay open). What says it ran is in, the user's row from before too, and the transaction is
/// still open.
async fn during_an_estimate(name: &str, what: &str) {
    own_db(DbKind::Postgres, name, async |env, id, db| {
        let t = env.tab(id).await;
        t.ok("CREATE TABLE p(id int PRIMARY KEY, v int)").await;
        let at = table(DbKind::Postgres, db, "p");
        let estimate = || explain_in(&env.state, &t.sid, "SELECT * FROM p".into(), ExplainMode::Estimate, None, false, None);
        let reset = async || {
            t.ok("DELETE FROM p").await;
            t.ok("INSERT INTO p VALUES(1,1),(2,2),(3,3)").await;
            manual(env, &t.sid, "INSERT INTO p VALUES(9,9)").await.unwrap();
        };
        reset().await;
        let started = Instant::now();
        estimate().await.unwrap();
        let took = started.elapsed();
        t.ok("ROLLBACK").await;
        let run = async |sql: &str, choice| execute_with(&env.state, &t.sid, sql.to_owned(), None, None, true, None, choice).await.map(|_| ());
        for i in 0..200u64 {
            reset().await;
            let start = offset(i, 50, took);
            let after = async {
                tokio::time::sleep(start).await;
                match what {
                    "an INSERT" => run("INSERT INTO p VALUES(50,50)", Choice::Auto).await,
                    "a DELETE, not backed up" => run("DELETE FROM p WHERE id = 1", Choice::Skip).await,
                    "a DELETE, backed up" => run("DELETE FROM p WHERE id = 1", Choice::Auto).await,
                    _ => save_with(&env.state, &t.sid, &at, &[delete("3")], true, None, Choice::Auto).await.map(|_| ()),
                }
            };
            let (e, r) = tokio::join!(estimate(), after);
            let now = ids_or(&t, "SELECT id FROM p ORDER BY id").await.unwrap_or_else(|why| panic!("{what} {i}: {why}; it said: {}; the estimate: {}", said(&r), said(&e)));
            let has = |id: &str| now.iter().any(|x| x == id);
            let kept = match what {
                "an INSERT" => has("50"),
                "a table save" => !has("3"),
                _ => !has("1"),
            };
            assert!(r.is_err() || kept, "{what} {i}: it said it ran, its change isn't there: {now:?}; the estimate: {}", said(&e));
            assert!(r.is_ok(), "{what} {i}: {}; the estimate: {}", said(&r), said(&e));
            assert!(e.is_ok(), "{what} {i}: the estimate: {}", said(&e));
            assert!(has("9"), "{what} {i}: the user's own row went: {now:?}");
            let tx = t.run_backup("SELECT 1", Choice::Skip).await.unwrap().tx.status;
            assert_eq!(tx, TxStatus::Active, "{what} {i}");
            t.ok("ROLLBACK").await;
        }
        println!("{what}: 200 rounds, the estimate took {took:?}");
    })
    .await;
}

/// An INSERT (never backed up) started during an estimate.
#[tokio::test(flavor = "multi_thread")]
async fn an_insert_during_an_estimate_is_kept() {
    during_an_estimate("an_insert_during_an_estimate_is_kept", "an INSERT").await;
}

/// A DELETE without the backup started during an estimate.
#[tokio::test(flavor = "multi_thread")]
async fn a_delete_not_backed_up_during_an_estimate_is_kept() {
    during_an_estimate("a_delete_not_backed_up_during_an_estimate_is_kept", "a DELETE, not backed up").await;
}

/// A DELETE backed up first, started during an estimate.
#[tokio::test(flavor = "multi_thread")]
async fn a_backed_up_delete_during_an_estimate_is_kept() {
    during_an_estimate("a_backed_up_delete_during_an_estimate_is_kept", "a DELETE, backed up").await;
}

/// A table save (one deleted row) started during an estimate.
#[tokio::test(flavor = "multi_thread")]
async fn a_save_during_an_estimate_is_kept() {
    during_an_estimate("a_save_during_an_estimate_is_kept", "a table save").await;
}

/// A plan that really runs its statement (rolled back after) while a table save runs on the
/// same tab: what the save says it saved is in, and the plan's statement leaves nothing.
#[tokio::test(flavor = "multi_thread")]
async fn a_plan_beside_a_table_save_leaves_both_as_said() {
    let name = "a_plan_beside_a_table_save_leaves_both_as_said";
    for kind in KINDS {
        own_db(kind, name, async |env, id, db| {
            let t = env.tab(id).await;
            t.ok("CREATE TABLE p(id int PRIMARY KEY, v int)").await;
            let reset = async || {
                t.ok("DELETE FROM p").await;
                t.ok("INSERT INTO p VALUES(1,1),(2,2),(3,3)").await;
            };
            let at = table(kind, db, "p");
            let change = [delete("1")];
            let save = || save_with(&env.state, &t.sid, &at, &change, false, None, Choice::Auto);
            reset().await;
            let started = Instant::now();
            save().await.unwrap();
            let took = started.elapsed();
            let n = rounds(kind, 200);
            for i in 0..n {
                reset().await;
                let start = offset(i, 50, took);
                let plan = async {
                    tokio::time::sleep(start).await;
                    explain_in(&env.state, &t.sid, "UPDATE p SET v = v + 100 WHERE id = 2".into(), ExplainMode::Analyze, None, false, None).await
                };
                let (s, p) = tokio::join!(save(), plan);
                let now = ids_or(&t, "SELECT id, v FROM p ORDER BY id").await.unwrap_or_else(|why| panic!("{kind:?} {i}: {why}; the save: {}; the plan: {}", said(&s), said(&p)));
                let said_saved = s.is_ok();
                assert!(!said_saved || !now.contains(&"1=1".to_owned()), "{kind:?} {i}: the save said saved, the row is still there: {now:?}; the plan: {}", said(&p));
                assert!(now.contains(&"2=2".to_owned()), "{kind:?} {i}: the plan's UPDATE stayed: {now:?}; the save: {}, the plan: {}", said(&s), said(&p));
                assert!(said_saved, "{kind:?} {i}: the save: {}; the plan: {}", said(&s), said(&p));
                assert!(p.is_ok(), "{kind:?} {i}: the plan: {}", said(&p));
                let tx = t.run_backup("SELECT 1", Choice::Skip).await.unwrap().tx.status;
                assert_eq!(tx, TxStatus::Idle, "{kind:?} {i}: a transaction was left open");
            }
            println!("{kind:?}: {n} rounds, the save took {took:?}");
        })
        .await;
    }
}

/// A plan started while a save of the results runs in the user's transaction: the interface let
/// Explain (estimate or analyze) and the AI's estimate start during a save. The save's change is
/// in, the plan's statement leaves nothing, the user's row from before stays, and the transaction
/// is still open. (Only PostgreSQL's estimate opens a savepoint; on MySQL and SQLite it only reads
/// the plan.)
#[tokio::test(flavor = "multi_thread")]
async fn a_plan_during_a_save_in_the_users_transaction() {
    let name = "a_plan_during_a_save_in_the_users_transaction";
    for kind in KINDS {
        for mode in [ExplainMode::Estimate, ExplainMode::Analyze] {
            if mode == ExplainMode::Estimate && kind != DbKind::Postgres {
                continue;
            }
            own_db(kind, name, async |env, id, db| {
                let t = env.tab(id).await;
                t.ok("CREATE TABLE p(id int PRIMARY KEY, v int)").await;
                let at = table(kind, db, "p");
                let change = [delete("1")];
                let save = || save_with(&env.state, &t.sid, &at, &change, true, None, Choice::Auto);
                let reset = async || {
                    t.ok("DELETE FROM p").await;
                    t.ok("INSERT INTO p VALUES(1,1),(2,2),(3,3)").await;
                    manual(env, &t.sid, "INSERT INTO p VALUES(9,9)").await.unwrap();
                };
                reset().await;
                let started = Instant::now();
                save().await.unwrap();
                let took = started.elapsed();
                t.ok("ROLLBACK").await;
                let n = rounds(kind, 200);
                for i in 0..n {
                    reset().await;
                    let start = offset(i, 50, took);
                    let plan = async {
                        tokio::time::sleep(start).await;
                        explain_in(&env.state, &t.sid, "UPDATE p SET v = v + 100 WHERE id = 2".into(), mode, None, false, None).await
                    };
                    let (s, p) = tokio::join!(save(), plan);
                    let now = ids_or(&t, "SELECT id, v FROM p ORDER BY id").await.unwrap_or_else(|why| panic!("{kind:?} {mode:?} {i}: {why}; the save: {}; the plan: {}", said(&s), said(&p)));
                    let has = |row: &str| now.iter().any(|x| x == row);
                    assert!(s.is_err() || !has("1=1"), "{kind:?} {mode:?} {i}: the save said saved, the row is still there: {now:?}; the plan: {}", said(&p));
                    assert!(has("2=2"), "{kind:?} {mode:?} {i}: the plan's UPDATE stayed: {now:?}; the save: {}, the plan: {}", said(&s), said(&p));
                    assert!(has("9=9"), "{kind:?} {mode:?} {i}: the user's own row went: {now:?}");
                    assert!(s.is_ok(), "{kind:?} {mode:?} {i}: the save: {}; the plan: {}", said(&s), said(&p));
                    assert!(p.is_ok(), "{kind:?} {mode:?} {i}: the plan: {}", said(&p));
                    let tx = t.run_backup("SELECT 1", Choice::Skip).await.unwrap().tx.status;
                    assert_eq!(tx, TxStatus::Active, "{kind:?} {mode:?} {i}");
                    t.ok("ROLLBACK").await;
                }
                println!("{kind:?} {mode:?}: {n} rounds, the save took {took:?}");
            })
            .await;
        }
    }
}

/// Tables where deleting a row of `p` deletes rows of `c` too: the backup's planning counts
/// them, inside a savepoint of its own (PostgreSQL) when the user's transaction is open.
async fn linked(t: &Tab<'_>) {
    t.ok("CREATE TABLE p(id int PRIMARY KEY, v int)").await;
    t.ok("CREATE TABLE c(id int PRIMARY KEY, p int, FOREIGN KEY(p) REFERENCES p(id) ON DELETE CASCADE)").await;
}

async fn linked_rows(t: &Tab<'_>) {
    t.ok("DELETE FROM c").await;
    t.ok("DELETE FROM p").await;
    t.ok("INSERT INTO p VALUES(1,1),(2,2),(3,3)").await;
    t.ok("INSERT INTO c VALUES(10,1),(11,1),(12,2)").await;
}

/// The backup's planning (for the confirmation before a statement, or the preview before a
/// save) still counting while the user's next statement runs, in the user's transaction:
/// that statement's change stays in.
async fn planning_beside_a_statement(name: &str, rows: bool) {
    for kind in KINDS {
        own_db(kind, name, async |env, id, db| {
            let t = env.tab(id).await;
            linked(&t).await;
            let statement = "DELETE FROM p WHERE id = 1".to_owned();
            let group = SaveGroup { table: table(kind, db, "p"), key: None, changes: vec![delete("1")] };
            let plan = async || match rows {
                true => backup_plan_rows_in(&env.state, &t.sid, None, std::slice::from_ref(&group)).await,
                false => backup_plan_in(&env.state, &t.sid, None, std::slice::from_ref(&statement), false).await,
            };
            let reset = async || {
                linked_rows(&t).await;
                manual(env, &t.sid, "INSERT INTO p VALUES(9,9)").await.unwrap();
            };
            reset().await;
            let started = Instant::now();
            let first = plan().await.unwrap();
            let took = started.elapsed();
            assert!(first[0].tables.iter().any(|x| x.reached.is_some()), "{kind:?}: the rows the foreign key deletes were counted");
            t.ok("ROLLBACK").await;
            let n = rounds(kind, 200);
            for i in 0..n {
                reset().await;
                let start = offset(i, 50, took);
                let run = async {
                    tokio::time::sleep(start).await;
                    manual(env, &t.sid, "INSERT INTO p VALUES(50,50)").await
                };
                let (pl, r) = tokio::join!(plan(), run);
                let now = ids_or(&t, "SELECT id FROM p ORDER BY id").await.unwrap_or_else(|why| panic!("{kind:?} {i}: {why}; the INSERT: {}; the planning: {}", said(&r), said(&pl)));
                assert!(r.is_err() || now.contains(&"50".to_owned()), "{kind:?} {i}: the INSERT said it ran, the row isn't there: {now:?}; the planning: {}", said(&pl));
                assert!(r.is_ok(), "{kind:?} {i}: the INSERT: {}; the planning: {}", said(&r), said(&pl));
                assert!(pl.is_ok(), "{kind:?} {i}: the planning: {}", said(&pl));
                assert!(now.contains(&"9".to_owned()), "{kind:?} {i}: the user's own row went: {now:?}");
                let tx = t.run_backup("SELECT 1", Choice::Skip).await.unwrap().tx.status;
                assert_eq!(tx, TxStatus::Active, "{kind:?} {i}");
                t.ok("ROLLBACK").await;
            }
            println!("{kind:?}: {n} rounds, the planning took {took:?}");
        })
        .await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_backup_planning_beside_a_statement_never_undoes_it() {
    planning_beside_a_statement("the_backup_planning_beside_a_statement_never_undoes_it", false).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_save_preview_beside_a_statement_never_undoes_it() {
    planning_beside_a_statement("the_save_preview_beside_a_statement_never_undoes_it", true).await;
}

/// An estimate while Commit runs: what was committed is in, and the estimate doesn't fail to
/// roll back a savepoint the commit ended.
#[tokio::test(flavor = "multi_thread")]
async fn an_estimate_beside_commit() {
    let name = "an_estimate_beside_commit";
    own_db(DbKind::Postgres, name, async |env, id, _db| {
        let t = env.tab(id).await;
        let other = env.tab(id).await;
        t.ok("CREATE TABLE p(id int PRIMARY KEY, v int)").await;
        let estimate = || explain_in(&env.state, &t.sid, "SELECT * FROM p".into(), ExplainMode::Estimate, None, false, None);
        manual(env, &t.sid, "INSERT INTO p VALUES(9,9)").await.unwrap();
        let started = Instant::now();
        estimate().await.unwrap();
        let took = started.elapsed();
        t.ok("ROLLBACK").await;
        for i in 0..200u64 {
            t.ok("DELETE FROM p").await;
            manual(env, &t.sid, "INSERT INTO p VALUES(9,9)").await.unwrap();
            let start = offset(i, 50, took);
            let commit = async {
                tokio::time::sleep(start).await;
                tx_end_in(&env.state, &t.sid, true, None).await
            };
            let (e, c) = tokio::join!(estimate(), commit);
            assert!(c.is_ok(), "{i}: the commit: {}; the estimate: {}", said(&c), said(&e));
            assert_eq!(ids(&other, "SELECT id FROM p").await, ["9"], "{i}: committed; the estimate: {}", said(&e));
            assert!(e.is_ok(), "{i}: the estimate: {}", said(&e));
            let tx = t.run_backup("SELECT 1", Choice::Skip).await.unwrap().tx.status;
            assert_eq!(tx, TxStatus::Idle, "{i}");
        }
        println!("200 rounds, the estimate took {took:?}");
    })
    .await;
}

/// "Stop" pressed while Commit waits for a long statement before it on the same tab, in the
/// user's transaction: the long one is stopped, Commit doesn't run and says it was stopped
/// (the transaction still open), and the next statement runs. (SQLite and MySQL: stopping a
/// SELECT there leaves the transaction as it was; on PostgreSQL it fails it.)
#[tokio::test(flavor = "multi_thread")]
async fn commit_stopped_while_it_waits_doesnt_run() {
    let name = "commit_stopped_while_it_waits_doesnt_run";
    for kind in [DbKind::Sqlite, DbKind::Mysql] {
        own_db(kind, name, async |env, id, _db| {
            let t = env.tab(id).await;
            let other = env.tab(id).await;
            t.ok("CREATE TABLE p(id int PRIMARY KEY, v int)").await;
            let long = match kind {
                DbKind::Mysql => "SELECT SLEEP(3)",
                _ => "WITH RECURSIVE r(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM r WHERE i < 1000000000) SELECT count(*) FROM r",
            };
            for i in 0..3 {
                manual(env, &t.sid, "INSERT INTO p VALUES(9,9)").await.unwrap();
                let first = manual(env, &t.sid, long);
                let commit = async {
                    tokio::time::sleep(Duration::from_millis(300)).await;
                    tx_end_in(&env.state, &t.sid, true, None).await
                };
                let press = async {
                    tokio::time::sleep(Duration::from_millis(900)).await;
                    cancel_in(&env.state, &t.sid).await
                };
                let (l, c, _) = tokio::time::timeout(Duration::from_secs(30), async { tokio::join!(first, commit, press) }).await.unwrap_or_else(|_| panic!("{kind:?} {i}: no answer"));
                assert!(ids(&other, "SELECT id FROM p").await.is_empty(), "{kind:?} {i}: the waiting Commit ran; it said {}, the long one {}", said(&c), said(&l));
                let e = c.expect_err("Commit says it was stopped");
                assert_eq!(e.code.as_deref(), Some("CANCELLED"), "{kind:?} {i}: {e}");
                let tx = e.data.as_ref().and_then(|d| d.get("tx")).and_then(|t| t.get("status")).cloned();
                assert_eq!(tx, Some("active".into()), "{kind:?} {i}: {e:?}");
                assert_eq!(ids(&t, "SELECT id FROM p").await, ["9"], "{kind:?} {i}: the next statement runs, in the transaction");
                t.ok("ROLLBACK").await;
            }
        })
        .await;
    }
}

/// A statement, a save, a plan and Commit all at once on one tab, in the user's transaction,
/// again and again: each comes back within the time (a wrong lock would hang them), and what
/// says it was done is in.
#[tokio::test(flavor = "multi_thread")]
async fn everything_at_once_comes_back() {
    let name = "everything_at_once_comes_back";
    for kind in KINDS {
        own_db(kind, name, async |env, id, db| {
            let t = env.tab(id).await;
            t.ok("CREATE TABLE p(id int PRIMARY KEY, v int)").await;
            let at = table(kind, db, "p");
            let n = rounds(kind, 60).min(60);
            for i in 0..n {
                t.ok("DELETE FROM p").await;
                t.ok("INSERT INTO p VALUES(1,1),(2,2),(3,3)").await;
                manual(env, &t.sid, "INSERT INTO p VALUES(4,4)").await.unwrap();
                let all = async {
                    let run = async {
                        tokio::time::sleep(Duration::from_micros(i % 7 * 300)).await;
                        execute_with(&env.state, &t.sid, "DELETE FROM p WHERE id = 3".into(), None, None, true, None, Choice::Auto).await
                    };
                    let save = async {
                        tokio::time::sleep(Duration::from_micros(i % 5 * 400)).await;
                        save_with(&env.state, &t.sid, &at, &[delete("1")], true, None, Choice::Auto).await
                    };
                    let plan = async {
                        tokio::time::sleep(Duration::from_micros(i % 3 * 500)).await;
                        explain_in(&env.state, &t.sid, "UPDATE p SET v = v + 100 WHERE id = 2".into(), ExplainMode::Analyze, None, false, None).await
                    };
                    let commit = async {
                        tokio::time::sleep(Duration::from_micros(i % 4 * 600)).await;
                        tx_end_in(&env.state, &t.sid, true, None).await
                    };
                    tokio::join!(run, save, plan, commit)
                };
                let (r, s, p, c) = tokio::time::timeout(Duration::from_secs(30), all).await.unwrap_or_else(|_| panic!("{kind:?} {i}: no answer in 30 s"));
                // Whatever Commit found open, what came after it is committed here.
                let left = t.run_backup("SELECT 1", Choice::Skip).await.unwrap().tx.status;
                if left != TxStatus::Idle {
                    tx_end_in(&env.state, &t.sid, true, None).await.unwrap();
                }
                let now = ids(&t, "SELECT id, v FROM p ORDER BY id").await;
                let why = format!("{kind:?} {i}: now {now:?}; the statement {}, the save {}, the plan {}, the commit {}", said(&r), said(&s), said(&p), said(&c));
                assert!(r.is_ok() && s.is_ok() && p.is_ok() && c.is_ok(), "{why}");
                assert_eq!(now, ["2=2", "4=4"], "{why}");
            }
            println!("{kind:?}: {n} rounds");
        })
        .await;
    }
}

/// PostgreSQL: "Stop" pressed while Commit waits for a long statement before it, in the
/// user's transaction. The long one is stopped (on PostgreSQL that fails the transaction),
/// Commit doesn't run and says so, with the transaction as it is, and Rollback then works.
#[tokio::test(flavor = "multi_thread")]
async fn commit_stopped_while_it_waits_doesnt_run_on_postgres() {
    let name = "commit_stopped_while_it_waits_doesnt_run_on_postgres";
    own_db(DbKind::Postgres, name, async |env, id, _db| {
        let t = env.tab(id).await;
        let other = env.tab(id).await;
        t.ok("CREATE TABLE p(id int PRIMARY KEY, v int)").await;
        for i in 0..5 {
            manual(env, &t.sid, "INSERT INTO p VALUES(9,9)").await.unwrap();
            let first = manual(env, &t.sid, "SELECT pg_sleep(3)");
            let commit = async {
                tokio::time::sleep(Duration::from_millis(300)).await;
                tx_end_in(&env.state, &t.sid, true, None).await
            };
            let press = async {
                tokio::time::sleep(Duration::from_millis(900 + i * 37)).await;
                cancel_in(&env.state, &t.sid).await
            };
            let (l, c, _) = tokio::time::timeout(Duration::from_secs(30), async { tokio::join!(first, commit, press) }).await.unwrap_or_else(|_| panic!("{i}: no answer"));
            assert!(ids(&other, "SELECT id FROM p").await.is_empty(), "{i}: the waiting Commit ran; it said {}, the long one {}", said(&c), said(&l));
            let e = c.expect_err("Commit says it was stopped");
            assert_eq!(e.code.as_deref(), Some("CANCELLED"), "{i}: {e}");
            let tx = e.data.as_ref().and_then(|d| d.get("tx")).and_then(|t| t.get("status")).cloned();
            assert_eq!(tx, Some("failed".into()), "{i}: {e:?}");
            let back = tx_end_in(&env.state, &t.sid, false, None).await.unwrap();
            assert_eq!(back.tx.status, TxStatus::Idle, "{i}");
            assert!(ids(&t, "SELECT id FROM p").await.is_empty(), "{i}: the next statement runs");
        }
    })
    .await;
}

/// PostgreSQL: "Stop" pressed while a statement waits for the one before it, and that one is
/// committing its backup's transaction (a slow COMMIT: a deferred trigger). That COMMIT isn't
/// cut short, it is done and said so; the waiting statement doesn't run.
#[tokio::test(flavor = "multi_thread")]
async fn stop_while_waiting_behind_a_commit_that_cant_be_stopped() {
    let name = "stop_while_waiting_behind_a_commit_that_cant_be_stopped";
    own_db(DbKind::Postgres, name, async |env, id, _db| {
        let t = env.tab(id).await;
        let other = env.tab(id).await;
        t.ok("CREATE TABLE p(id int PRIMARY KEY, v int)").await;
        t.ok("CREATE TABLE u(id int PRIMARY KEY, v int)").await;
        t.ok("CREATE FUNCTION slow_commit() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN PERFORM pg_sleep(0.8); RETURN NULL; END $$").await;
        t.ok("CREATE CONSTRAINT TRIGGER slow_commit AFTER DELETE ON p DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION slow_commit()").await;
        let reset = async || {
            t.ok("DELETE FROM u").await;
            t.ok("INSERT INTO u VALUES(1,1)").await;
            t.ok("INSERT INTO p VALUES(1,1) ON CONFLICT DO NOTHING").await;
        };
        let first = || execute_with(&env.state, &t.sid, "DELETE FROM p WHERE id = 1".into(), None, None, false, None, Choice::Auto);
        reset().await;
        let started = Instant::now();
        first().await.unwrap();
        let took = started.elapsed();
        assert!(took > Duration::from_millis(800), "the COMMIT is slow: {took:?}");
        for i in 0..12u64 {
            reset().await;
            // Both inside the COMMIT, which takes the last 0.8 s.
            let queue_at = took.saturating_sub(Duration::from_millis(650));
            let press_at = queue_at + Duration::from_millis(100 + i * 30);
            let queued = async {
                tokio::time::sleep(queue_at).await;
                execute_with(&env.state, &t.sid, "UPDATE u SET v = 0 WHERE id = 1".into(), None, None, false, None, Choice::Skip).await
            };
            let press = async {
                tokio::time::sleep(press_at).await;
                cancel_in(&env.state, &t.sid).await
            };
            let (f, q, _) = tokio::time::timeout(Duration::from_secs(30), async { tokio::join!(first(), queued, press) }).await.unwrap_or_else(|_| panic!("{i}: no answer"));
            let why = format!("{i}: the DELETE {}, the UPDATE {}", said(&f), said(&q));
            assert!(f.is_ok(), "{why}");
            assert!(ids(&other, "SELECT id FROM p").await.is_empty(), "{why}: committed");
            assert_eq!(q.as_ref().err().and_then(|e| e.code.as_deref()), Some("CANCELLED"), "{why}");
            assert_eq!(ids(&other, "SELECT id, v FROM u").await, ["1=1"], "{why}");
        }
        println!("12 rounds, the statement took {took:?}");
    })
    .await;
}

/// The tab closed (as the interface does it: "Stop", then the session is closed) while a
/// statement waits for a long one before it: both come back at once, and the waiting one
/// changed nothing.
#[tokio::test(flavor = "multi_thread")]
async fn closing_the_tab_while_a_request_waits() {
    let name = "closing_the_tab_while_a_request_waits";
    for kind in KINDS {
        own_db(kind, name, async |env, id, _db| {
            let t = env.tab(id).await;
            let other = env.tab(id).await;
            t.ok("CREATE TABLE p(id int PRIMARY KEY, v int)").await;
            let long = match kind {
                DbKind::Postgres => "SELECT pg_sleep(5)",
                DbKind::Mysql => "SELECT SLEEP(5)",
                _ => "WITH RECURSIVE r(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM r WHERE i < 1000000000) SELECT count(*) FROM r",
            };
            let first = execute_with(&env.state, &t.sid, long.into(), None, None, false, None, Choice::Skip);
            let queued = async {
                tokio::time::sleep(Duration::from_millis(150)).await;
                execute_with(&env.state, &t.sid, "INSERT INTO p VALUES(5,5)".into(), None, None, false, None, Choice::Skip).await
            };
            // Closing a tab: "Stop", then the session goes. Timed from the moment it starts.
            let close = async {
                tokio::time::sleep(Duration::from_millis(600)).await;
                let started = Instant::now();
                let _ = cancel_in(&env.state, &t.sid).await;
                let _ = env.state.close_session(&t.sid).await;
                started
            };
            let ((l, l_at), (q, q_at), closing) = tokio::time::timeout(Duration::from_secs(30), async {
                let timed = async |f: std::pin::Pin<Box<dyn std::future::Future<Output = Result<ExecuteOutcome, DbError>> + Send + '_>>| {
                    let r = f.await;
                    (r, Instant::now())
                };
                tokio::join!(timed(Box::pin(first)), timed(Box::pin(queued)), close)
            })
            .await
            .unwrap_or_else(|_| panic!("{kind:?}: no answer"));
            let why = format!("{kind:?}: the long one {} after {:?}, the waiting one {} after {:?}", said(&l), l_at.saturating_duration_since(closing), said(&q), q_at.saturating_duration_since(closing));
            assert!(l_at.saturating_duration_since(closing) < Duration::from_secs(3) && q_at.saturating_duration_since(closing) < Duration::from_secs(3), "{why}");
            assert!(q.is_err(), "{why}");
            assert!(ids(&other, "SELECT id FROM p").await.is_empty(), "{why}");
            println!("{why}");
        })
        .await;
    }
}

/// [`everything_at_once_comes_back`] with no transaction open (each request commits by
/// itself): a backed-up statement, a save, a plan that runs the statement and the backup's
/// planning, again and again. Each comes back; what says it was done is in, the plan's change
/// isn't.
#[tokio::test(flavor = "multi_thread")]
async fn everything_at_once_comes_back_without_a_transaction() {
    let name = "everything_at_once_comes_back_without_a_transaction";
    for kind in KINDS {
        own_db(kind, name, async |env, id, db| {
            let t = env.tab(id).await;
            t.ok("CREATE TABLE p(id int PRIMARY KEY, v int)").await;
            let at = table(kind, db, "p");
            let n = rounds(kind, 60).min(60);
            for i in 0..n {
                t.ok("DELETE FROM p").await;
                t.ok("INSERT INTO p VALUES(1,1),(2,2),(3,3),(4,4)").await;
                let all = async {
                    let run = async {
                        tokio::time::sleep(Duration::from_micros(i % 7 * 300)).await;
                        execute_with(&env.state, &t.sid, "DELETE FROM p WHERE id = 3".into(), None, None, false, None, Choice::Auto).await
                    };
                    let save = async {
                        tokio::time::sleep(Duration::from_micros(i % 5 * 400)).await;
                        save_with(&env.state, &t.sid, &at, &[delete("1")], false, None, Choice::Auto).await
                    };
                    let plan = async {
                        tokio::time::sleep(Duration::from_micros(i % 3 * 500)).await;
                        explain_in(&env.state, &t.sid, "UPDATE p SET v = v + 100 WHERE id = 2".into(), ExplainMode::Analyze, None, false, None).await
                    };
                    let planning = async {
                        tokio::time::sleep(Duration::from_micros(i % 4 * 600)).await;
                        backup_plan_in(&env.state, &t.sid, None, &["DELETE FROM p WHERE id = 4".to_owned()], false).await
                    };
                    tokio::join!(run, save, plan, planning)
                };
                let (r, s, p, b) = tokio::time::timeout(Duration::from_secs(30), all).await.unwrap_or_else(|_| panic!("{kind:?} {i}: no answer in 30 s"));
                let now = ids(&t, "SELECT id, v FROM p ORDER BY id").await;
                let why = format!("{kind:?} {i}: now {now:?}; the statement {}, the save {}, the plan {}, the backup's planning {}", said(&r), said(&s), said(&p), said(&b));
                assert!(r.is_ok() && s.is_ok() && p.is_ok() && b.is_ok(), "{why}");
                assert_eq!(now, ["2=2", "4=4"], "{why}");
                let tx = t.run_backup("SELECT 1", Choice::Skip).await.unwrap().tx.status;
                assert_eq!(tx, TxStatus::Idle, "{why}");
            }
            println!("{kind:?}: {n} rounds");
        })
        .await;
    }
}
