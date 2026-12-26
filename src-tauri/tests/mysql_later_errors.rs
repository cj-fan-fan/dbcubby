//! MySQL: an error that comes after the first result set (a procedure, several statements in one
//! text) belongs to the statement that caused it, never to the one run next (1.15.1).
//! Needs `TEST_MYSQL_URL` and `TEST_MYSQL_ROOT_URL`; the stop between two queries of one text
//! also runs on MariaDB (`TEST_MARIADB_URL`, `TEST_MARIADB1011_URL`, as root).

mod backup_common;

use std::time::{Duration, Instant};

use backup_common::{own_db, own_db_on, Env, Tab};
use db_client_lib::backup::before::Choice;
use db_client_lib::commands::query::{cancel_in, execute_with, ExecuteOutcome};
use db_client_lib::drivers::{DbKind, RelationalConnection, TxStatus};
use db_client_lib::edit::Param;
use db_client_lib::error::DbError;
use db_client_lib::value::RowBatch;

const BOOM: &str = "SIGNAL SQLSTATE '45000' SET MESSAGE_TEXT = 'n1151b boom'";

async fn run(t: &Tab<'_>, sql: &str, max_rows: usize) -> Result<ExecuteOutcome, DbError> {
    execute_with(&t.env.state, &t.sid, sql.to_owned(), None, Some(max_rows), false, None, Choice::Skip).await
}

async fn driver(env: &Env, t: &Tab<'_>) -> std::sync::Arc<dyn RelationalConnection> {
    env.state.session_entry(&t.sid).await.unwrap().0.relational().unwrap().clone()
}

/// Rows of each result set that came before the error.
fn before(e: &DbError) -> Vec<usize> {
    let sets = e.data.as_ref().and_then(|d| d.get("results")).and_then(|r| r.as_array().cloned()).unwrap_or_default();
    sets.iter().map(|s| s["rows"].as_array().unwrap().len()).collect()
}

/// The statement failed with the procedure's error, and the next one is itself again.
async fn fails(t: &Tab<'_>, sql: &str, max_rows: usize, sets: &[usize]) {
    let e = run(t, sql, max_rows).await.expect_err(sql);
    assert!(e.message.contains("n1151b boom"), "{sql}: {e:?}");
    assert_eq!(before(&e), sets, "{sql}");
    assert_eq!(t.rows("SELECT 41 + 1").await, [["42"]], "after {sql}");
}

async fn setup(t: &Tab<'_>) {
    t.ok("CREATE TABLE n1151b_t (id INT PRIMARY KEY, v INT)").await;
    t.ok("INSERT INTO n1151b_t WITH RECURSIVE s(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM s WHERE n < 900) SELECT n, 0 FROM s").await;
    for (name, body) in [
        ("only", format!("{BOOM};")),
        ("one", format!("SELECT 1; {BOOM};")),
        ("middle", format!("SELECT 1; SELECT id FROM n1151b_t WHERE id <= 3; {BOOM}; SELECT 3;")),
        ("big", format!("SELECT id FROM n1151b_t; {BOOM};")),
        ("dml", format!("UPDATE n1151b_t SET v = v + 1 WHERE id = 1; {BOOM};")),
        ("dup", "SELECT 1; INSERT INTO n1151b_t VALUES (1, 1);".to_owned()),
        ("fine", "SELECT 1; SELECT id FROM n1151b_t; SELECT 3;".to_owned()),
        ("slow", "SELECT 1; SELECT SLEEP(20); SELECT 3;".to_owned()),
    ] {
        t.ok(&format!("CREATE PROCEDURE n1151b_{name}() BEGIN {body} END")).await;
    }
}

#[tokio::test]
async fn the_error_belongs_to_the_call() {
    own_db(DbKind::Mysql, "the_error_belongs_to_the_call", async |env, id, _| {
        let t = env.tab(id).await;
        setup(&t).await;
        fails(&t, "CALL n1151b_only()", 1000, &[]).await;
        fails(&t, "CALL n1151b_one()", 1000, &[1]).await;
        fails(&t, "CALL n1151b_middle()", 1000, &[1, 3]).await;
        fails(&t, "CALL n1151b_dml()", 1000, &[]).await;
        // Stopped at the row limit.
        fails(&t, "CALL n1151b_big()", 10, &[10]).await;
        let e = run(&t, "CALL n1151b_dup()", 10).await.unwrap_err();
        assert!(e.code.as_deref().unwrap_or("").starts_with("1062"), "{e:?}");
        // Nothing wrong: every set, as before.
        let r = run(&t, "CALL n1151b_fine()", 10).await.unwrap();
        assert_eq!(r.results.iter().map(|s| s.rows.len()).collect::<Vec<_>>(), [1, 10, 1]);

        // The rows are only for the query tab: not in the error's text, not when it is written out.
        let d = driver(env, &t).await;
        let e = d.execute("CALL n1151b_middle()", 100).await.unwrap_err();
        assert!(e.data.is_none(), "{e:?}");
        assert_eq!(d.before_error().len(), 2);
        assert!(d.before_error().is_empty());
        // Nor kept past the next statement.
        d.execute("CALL n1151b_middle()", 100).await.unwrap_err();
        d.execute("SELECT 1", 100).await.unwrap();
        assert!(d.before_error().is_empty());

        // Other ways to read: bound values, an export, an edit's parameters.
        let e = d.execute_params("CALL n1151b_one()", vec![], 100).await.unwrap_err();
        assert!(e.message.contains("n1151b boom"), "{e:?}");
        assert!(d.exec_params("CALL n1151b_one()", Vec::<Param>::new()).await.is_err());
        for p in ["one", "only", "big"] {
            let (tx, mut rx) = tokio::sync::mpsc::channel::<RowBatch>(4);
            let read = db_client_lib::i18n::spawn(async move { while rx.recv().await.is_some() {} });
            let e = d.stream_rows(&format!("CALL n1151b_{p}()"), tx).await.unwrap_err();
            assert!(e.message.contains("n1151b boom"), "{p}: {e:?}");
            read.await.unwrap();
        }
        assert_eq!(t.rows("SELECT 41 + 1").await, [["42"]]);
    })
    .await;
}

#[tokio::test]
async fn several_statements_in_one_text() {
    own_db(DbKind::Mysql, "several_statements_in_one_text", async |env, id, _| {
        let t = env.tab(id).await;
        setup(&t).await;
        let d = driver(env, &t).await;
        // The second and the third fail.
        for (sql, code) in [
            ("SELECT 1; SELECT * FROM n1151b_gone", "1146"),
            ("SELECT 1; UPDATE n1151b_t SET v = 5 WHERE id = 2; INSERT INTO n1151b_t VALUES (1, 1); UPDATE n1151b_t SET v = 9", "1062"),
            // More rows than shown: used to stay open for "load more", with the error behind it.
            ("SELECT id FROM n1151b_t; SELECT * FROM n1151b_gone", "1146"),
        ] {
            let e = run(&t, sql, 10).await.expect_err(sql);
            assert!(e.code.as_deref().unwrap_or("").starts_with(code), "{sql}: {e:?}");
            assert!(!before(&e).is_empty(), "{sql}");
            assert_eq!(t.rows("SELECT 41 + 1").await, [["42"]], "after {sql}");
        }
        assert_eq!(t.rows("SELECT id, v FROM n1151b_t WHERE v <> 0").await, [["2", "5"]]);
        // A ';' that separates nothing still loads more.
        let r = run(&t, "SELECT id, ';' FROM n1151b_t;", 400).await.unwrap();
        assert!(r.results[0].has_more);
        assert_eq!(d.fetch_more(1000).await.unwrap().rows.len(), 500);
    })
    .await;
}

#[tokio::test]
async fn the_next_statement_while_load_more_is_open() {
    own_db(DbKind::Mysql, "the_next_statement_while_load_more_is_open", async |env, id, _| {
        let t = env.tab(id).await;
        setup(&t).await;
        let d = driver(env, &t).await;
        assert!(run(&t, "SELECT id FROM n1151b_t", 10).await.unwrap().results[0].has_more);
        fails(&t, "CALL n1151b_one()", 10, &[1]).await;
        // A statement that reads its way into an error, left half read: the error isn't passed on.
        t.ok("CREATE TABLE n1151b_wide (id INT PRIMARY KEY, pad VARCHAR(2000))").await;
        t.ok("INSERT INTO n1151b_wide SELECT id, REPEAT('x', 2000) FROM n1151b_t").await;
        let late = "SELECT id, pad, IF(id = 900, (SELECT id FROM n1151b_t), 0) FROM n1151b_wide ORDER BY id";
        for next in [true, false] {
            match run(&t, late, 5).await {
                Ok(r) => {
                    assert!(r.results[0].has_more);
                    if next {
                        assert_eq!(t.rows("SELECT 41 + 1").await, [["42"]]);
                    } else {
                        assert!(d.fetch_more(10_000).await.is_err());
                    }
                }
                Err(e) => assert!(e.code.as_deref().unwrap_or("").starts_with("1242"), "{e:?}"),
            }
            assert_eq!(t.rows("SELECT 41 + 1").await, [["42"]]);
        }
    })
    .await;
}

#[tokio::test]
async fn stopped_in_the_middle() {
    own_db(DbKind::Mysql, "stopped_in_the_middle", async |env, id, _| {
        let t = env.tab(id).await;
        setup(&t).await;
        let started = Instant::now();
        let stop = async {
            tokio::time::sleep(Duration::from_millis(700)).await;
            cancel_in(&env.state, &t.sid).await.unwrap();
        };
        let (r, ()) = tokio::join!(run(&t, "CALL n1151b_slow()", 10), stop);
        assert!(started.elapsed() < Duration::from_secs(10));
        // SLEEP() that is killed may also return 1 instead of failing; then the rest goes on.
        if let Err(e) = r {
            assert_eq!(before(&e), [1], "{e:?}");
        }
        assert_eq!(t.rows("SELECT 41 + 1").await, [["42"]]);
    })
    .await;
}

#[tokio::test]
async fn transaction_state_after_the_error() {
    own_db(DbKind::Mysql, "transaction_state_after_the_error", async |env, id, _| {
        let t = env.tab(id).await;
        setup(&t).await;
        t.ok("BEGIN").await;
        t.ok("UPDATE n1151b_t SET v = 7 WHERE id = 5").await;
        let e = run(&t, "CALL n1151b_one()", 10).await.unwrap_err();
        assert_eq!(e.data.as_ref().unwrap()["tx"]["status"], "active", "{e:?}");
        assert_eq!(driver(env, &t).await.tx_status(), TxStatus::Active);
        // Still the same transaction: what came before is there, and goes away with it.
        assert_eq!(t.rows("SELECT v FROM n1151b_t WHERE id = 5").await, [["7"]]);
        t.ok("ROLLBACK").await;
        assert_eq!(t.rows("SELECT v FROM n1151b_t WHERE id = 5").await, [["0"]]);
        // A procedure that ended the transaction before it failed.
        t.ok(&format!("CREATE PROCEDURE n1151b_ends() BEGIN SELECT 1; COMMIT; {BOOM}; END")).await;
        t.ok("BEGIN").await;
        let e = run(&t, "CALL n1151b_ends()", 10).await.unwrap_err();
        assert_eq!(e.data.as_ref().unwrap()["tx"]["status"], "idle", "{e:?}");
        // One text that opens a transaction and fails before its COMMIT: not committed.
        let e = run(&t, "BEGIN; SELECT id FROM n1151b_t; UPDATE n1151b_t SET v = 8 WHERE id = 6; SELECT * FROM n1151b_gone; COMMIT", 10).await.unwrap_err();
        assert_eq!(e.data.as_ref().unwrap()["tx"]["status"], "active", "{e:?}");
        t.ok("ROLLBACK").await;
        assert_eq!(t.rows("SELECT count(*) FROM n1151b_t WHERE v <> 0").await, [["0"]]);
    })
    .await;
}

/// Through the automatic backup, the way the query tab sends it.
#[tokio::test]
async fn with_a_backup_before_it() {
    own_db(DbKind::Mysql, "with_a_backup_before_it", async |env, id, _| {
        let t = env.tab(id).await;
        setup(&t).await;
        // A procedure can't be backed up for: asked first, nothing ran.
        let e = t.run_backup("CALL n1151b_one()", Choice::Auto).await.unwrap_err();
        assert_eq!(e.code.as_deref(), Some("BACKUP_DECISION"));
        for _ in 0..2 {
            let e = t.run_backup("CALL n1151b_one()", Choice::Skip).await.unwrap_err();
            assert!(e.message.contains("n1151b boom") && before(&e) == [1], "{e:?}");
            // The next change is the one that runs, with its backup.
            t.run_backup("UPDATE n1151b_t SET v = v + 1 WHERE id = 3", Choice::Auto).await.unwrap();
        }
        assert_eq!(t.rows("SELECT v FROM n1151b_t WHERE id = 3").await, [["2"]]);
        assert_eq!(env.list(id).iter().filter(|e| e.tables.iter().any(|t| t.rows == 1)).count(), 2);
    })
    .await;
}

#[tokio::test]
async fn a_failed_call_stops_an_sql_file() {
    use db_client_lib::transfer::{job::Job, sqlfile};
    own_db(DbKind::Mysql, "a_failed_call_stops_an_sql_file", async |env, id, _| {
        let t = env.tab(id).await;
        setup(&t).await;
        let file = env.dir.join("n1151b.sql");
        std::fs::write(&file, "CALL n1151b_one();\nUPDATE n1151b_t SET v = 3 WHERE id = 9;\n").unwrap();
        let go = async |skip: bool| {
            let req = serde_json::from_value(serde_json::json!({
                "connId": id, "jobId": "n1151b", "path": file.display().to_string(), "skipErrors": skip
            }))
            .unwrap();
            sqlfile::run(driver(env, &t).await, DbKind::Mysql, &req, &Job::quiet()).await
        };
        // A scheduled run answers no questions: it stops there, the UPDATE doesn't run.
        let r = go(false).await;
        assert!(!matches!(&r, Ok(s) if s.rows > 0), "{r:?}");
        assert_eq!(t.rows("SELECT v FROM n1151b_t WHERE id = 9").await, [["0"]]);
        // "Go on after an error": the CALL is the one skipped (it was the UPDATE).
        let s = go(true).await.unwrap();
        assert_eq!((s.rows, s.skipped), (1, 1));
        assert_eq!(t.rows("SELECT v FROM n1151b_t WHERE id = 9").await, [["3"]]);
    })
    .await;
}

/// Catalog queries go out several in one text (`Cmd::Many`). A `KILL QUERY` that reaches the server
/// between two of them ends the text without an error or anything else: the answer promised never
/// comes. "Stop" must get through, and the session with its transaction stays.
#[tokio::test(flavor = "multi_thread")]
async fn stop_between_two_queries_of_one_text() {
    own_db(DbKind::Mysql, "stop_between_two", async |env, id, _| stop_between(env, id).await).await;
}

/// MariaDB: a text cut short between two statements leaves the connection waiting; a second
/// "Stop" that finds it so has it shown as `Killed`, not `Sleep`, until its next command. That is
/// waiting too, or "Stop" would wait for ever.
#[tokio::test(flavor = "multi_thread")]
async fn stop_between_two_queries_of_one_text_mariadb() {
    own_db_on("TEST_MARIADB_URL", "stop_between_two", async |env, id, _| stop_between(env, id).await).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn stop_between_two_queries_of_one_text_mariadb_1011() {
    own_db_on("TEST_MARIADB1011_URL", "stop_between_two", async |env, id, _| stop_between(env, id).await).await;
}

async fn stop_between(env: &Env, id: &str) {
    let t = env.tab(id).await;
    t.ok("CREATE TABLE n1151b_s (id INT PRIMARY KEY)").await;
    t.ok("BEGIN").await;
    t.ok("INSERT INTO n1151b_s VALUES (1)").await;
    let conn = driver(env, &t).await;
    let sqls: Vec<String> = (0..2000).map(|n| format!("SELECT {n}")).collect();
    let (mut stopped, mut unstuck, mut unstuck_twice) = (0, 0, 0);
    // About one stop in a hundred hits the gap: until it did, also with a second press. That one
    // finds the connection already waiting, which MariaDB then shows as `Killed`, not `Sleep`.
    for i in 0..3000u64 {
        if unstuck_twice > 0 && stopped > 30 {
            break;
        }
        let press = async {
            tokio::time::sleep(Duration::from_micros(i % 97 * 151)).await;
            let _ = conn.cancel().await;
            if i % 2 == 1 {
                tokio::time::sleep(Duration::from_millis(3)).await;
                let _ = conn.cancel().await;
            }
        };
        let started = Instant::now();
        let both = async { tokio::join!(conn.text_rows_many(&sqls), press) };
        let (got, ()) = tokio::time::timeout(Duration::from_secs(20), both).await.unwrap_or_else(|_| panic!("{i}: no answer"));
        let slow = u32::from(started.elapsed() > Duration::from_millis(900));
        unstuck += slow;
        unstuck_twice += slow * u32::from(i % 2 == 1);
        // Nothing is asked after the one that was stopped.
        assert!(got.len() == sqls.len() || got.last().is_some_and(Result::is_err), "{i}");
        let mut failed = 0;
        for (n, r) in got.iter().enumerate() {
            match r {
                Ok(rows) => assert_eq!(rows[0][0].as_deref(), Some(n.to_string().as_str()), "{i}"),
                Err(e) => {
                    assert!(e.code.as_deref().is_some_and(|c| c.starts_with("1317")), "{i}: {e:?}");
                    failed += 1;
                }
            }
        }
        stopped += u32::from(failed > 0);
        // A press that came late may stop this one.
        let next = conn.text_rows("SELECT 41 + 1").await;
        let next = if next.is_err() { conn.text_rows("SELECT 41 + 1").await } else { next };
        assert_eq!(next.unwrap()[0][0].as_deref(), Some("42"), "{i}");
    }
    println!("stopped {stopped}, without a word from the server {unstuck} ({unstuck_twice} after a second press)");
    assert!(stopped > 0);
    assert_eq!(conn.tx_status(), TxStatus::Active);
    assert_eq!(t.rows("SELECT count(*) FROM n1151b_s").await, [["1"]]);
    t.ok("ROLLBACK").await;
    assert_eq!(t.rows("SELECT count(*) FROM n1151b_s").await, [["0"]]);
}
