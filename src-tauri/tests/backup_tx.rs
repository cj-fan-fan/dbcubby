//! Backups made inside the user's own transaction: what they say after it ended (1.15.1).
//! Needs `TEST_PG_URL`, `TEST_MYSQL_URL` and `TEST_MYSQL_ROOT_URL`.

mod backup_common;

use backup_common::own_db;
use db_client_lib::backup::before::Choice;
use db_client_lib::backup::model::ChangeOutcome;
use db_client_lib::drivers::DbKind;
use db_client_lib::error::ErrorKind;

/// Several statements in one text, in the user's own transaction, and a later one fails: what ran
/// before it is undone or kept with the transaction, and the backup says which. (SQLite takes one
/// statement at a time.)
#[tokio::test]
async fn a_text_that_failed_half_way_in_a_transaction() {
    for kind in [DbKind::Mysql, DbKind::Postgres] {
        own_db(kind, "a_text_that_failed_half_way", async |env, id, _| {
            let t = env.tab(id).await;
            t.ok("CREATE TABLE n1151b_w (id INTEGER PRIMARY KEY, v INTEGER)").await;
            t.ok("INSERT INTO n1151b_w VALUES (1, 1), (2, 2)").await;
            let outcome = |e: &str| env.list(id).into_iter().find(|x| x.id == e).unwrap_or_else(|| panic!("{kind:?}: no backup")).outcome;
            for (end, then) in [("ROLLBACK", Some(ChangeOutcome::RolledBack)), ("COMMIT", None)] {
                let n = env.list(id).len();
                t.ok("BEGIN").await;
                let x = t.run_backup("UPDATE n1151b_w SET v = 9 WHERE id = 1; INSERT INTO n1151b_w VALUES (2, 2)", Choice::Auto).await.unwrap_err();
                assert_ne!(x.kind, ErrorKind::Connection, "{kind:?}: {x:?}");
                assert_eq!(env.list(id).len(), n + 1, "{kind:?} {end}");
                let e = env.last(id);
                assert_eq!(outcome(&e.id), Some(ChangeOutcome::Pending), "{kind:?} {end}");
                t.ok(end).await;
                // PostgreSQL: a transaction with an error in it can only be rolled back.
                let undone = end == "ROLLBACK" || kind == DbKind::Postgres;
                assert_eq!(outcome(&e.id), if undone { Some(ChangeOutcome::RolledBack) } else { then }, "{kind:?} {end}");
                assert_eq!(t.rows("SELECT v FROM n1151b_w WHERE id = 1").await, [[if undone { "1" } else { "9" }]], "{kind:?} {end}");
            }
            // One statement that changed nothing: the same, and nothing is left over.
            t.ok("BEGIN").await;
            let _ = t.run_backup("UPDATE n1151b_w SET id = 2 WHERE id = 1", Choice::Auto).await.unwrap_err();
            t.ok("ROLLBACK").await;
            assert!(env.list(id).iter().all(|e| e.outcome != Some(ChangeOutcome::Pending)), "{kind:?}");
        })
        .await;
    }
}
