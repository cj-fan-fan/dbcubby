//! Reads on a tab's session (a page of rows, a count of them) wait while a request with
//! transaction control runs there: a table save, a statement with its backup, the designer's
//! change, Commit. Before, such a read ran in between that request's statements, inside its
//! transaction. On PostgreSQL a read that failed there (a mistyped filter, a division by zero,
//! a statement timeout) failed the whole transaction; the COMMIT at the end was rolled back by
//! the server, and the request still said it was done. The interface sends such reads while a
//! table is being saved (a filter, a sort, a page, a refresh after an import).
//!
//! Each round starts a read that fails a little later inside the request, so that it lands
//! everywhere in it. What says it was done is there; what reports an error left nothing.
//! Env: TEST_PG_URL (a server of the test's own is best: many rounds), TEST_MYSQL_URL /
//! TEST_MYSQL_ROOT_URL; SQLite always. MySQL and SQLite are run a few rounds only: a failed
//! statement doesn't fail a transaction there.

mod backup_common;
use backup_common::*;
use db_client_lib::backup::before::Choice;
use db_client_lib::commands::design::{apply_in, load_in, PlanRequest};
use db_client_lib::commands::edit::save_with;
use db_client_lib::commands::query::{count_rows_in, execute_with, fetch_page_in, tx_end_in};
use db_client_lib::design::model::Column;
use db_client_lib::drivers::{DbKind, PageRequest, TableRef, TxStatus};
use db_client_lib::edit::{CellValue, Change};
use db_client_lib::error::DbError;
use db_client_lib::value::Cell;
use std::time::{Duration, Instant};

const KINDS: [DbKind; 3] = [DbKind::Postgres, DbKind::Mysql, DbKind::Sqlite];

/// What runs while the read is started.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Request {
    /// A table save, committed by itself (no transaction open).
    Save,
    /// A table save in the user's transaction, then Commit.
    SaveInTransaction,
    /// A DELETE backed up first: the backup's own transaction, committed after the check.
    BackedUpStatement,
    /// The designer adding a column: BEGIN, ALTER TABLE, COMMIT.
    Designer,
    /// Commit of the user's transaction.
    Commit,
}

const REQUESTS: [Request; 5] = [Request::Save, Request::SaveInTransaction, Request::BackedUpStatement, Request::Designer, Request::Commit];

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

/// The filter of round `i`'s read, one that makes it fail. On PostgreSQL in turn: a column
/// that isn't there, a division by zero, and one the session's statement timeout ends.
fn bad_filter(kind: DbKind, i: u64) -> &'static str {
    match (kind, i % 3) {
        (DbKind::Postgres, 1) => "v / (v - v) = 1",
        (DbKind::Postgres, 2) => "pg_sleep(2) IS NOT NULL",
        _ => "no_such_column = 1",
    }
}

/// The session's statement timeout on PostgreSQL: longer than anything the requests wait for.
const STATEMENT_TIMEOUT_MS: u64 = 700;

/// Round `i`'s read: a page or a count, with a filter that fails.
async fn failing_read(env: &Env, sid: &str, at: &TableRef, kind: DbKind, i: u64) -> Result<(), DbError> {
    let filter = Some(bad_filter(kind, i).to_owned());
    if i.is_multiple_of(2) {
        let page = PageRequest { table: at.clone(), sort: None, offset: 0, limit: 50, filter, rowid: None, key: vec!["id".into()] };
        fetch_page_in(&env.state, sid, page).await.map(|_| ())
    } else {
        count_rows_in(&env.state, sid, at, filter.as_deref()).await.map(|_| ())
    }
}

async fn ids(t: &Tab<'_>, sql: &str) -> Vec<String> {
    t.rows(sql).await.into_iter().map(|r| r.join("=")).collect()
}

fn said(r: &Result<impl Sized, DbError>) -> String {
    match r {
        Ok(_) => "ok".to_owned(),
        Err(e) => format!("{} {:?}", e.message, e.code),
    }
}

/// Whether column `w` is there.
async fn has_w(t: &Tab<'_>, kind: DbKind) -> bool {
    let sql = match kind {
        DbKind::Postgres => "SELECT count(*) FROM information_schema.columns WHERE table_schema = 'public' AND table_name = 'p' AND column_name = 'w'",
        DbKind::Mysql => "SELECT count(*) FROM information_schema.columns WHERE table_schema = DATABASE() AND table_name = 'p' AND column_name = 'w'",
        _ => "SELECT count(*) FROM pragma_table_info('p') WHERE name = 'w'",
    };
    t.rows(sql).await[0][0] == "1"
}

/// Rounds per request: many on PostgreSQL, where a failed read fails the transaction.
fn rounds(kind: DbKind) -> u64 {
    match kind {
        DbKind::Postgres => 45,
        _ => 3,
    }
}

/// Where the read starts in round `i`: from the start of the request to a little past its end.
fn offset(i: u64, took: Duration) -> Duration {
    const STEPS: u64 = 15;
    took.mul_f64(1.2 * (i % STEPS) as f64 / STEPS as f64)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_read_beside_a_request_never_undoes_it_silently() {
    let name = "a_failed_read_beside_a_request_never_undoes_it_silently";
    for kind in KINDS {
        own_db(kind, name, async |env, id, db| {
            let t = env.tab(id).await;
            let other = env.tab(id).await;
            let at = table(kind, db, "p");
            t.ok("CREATE TABLE p(id int PRIMARY KEY, v int)").await;
            if kind == DbKind::Postgres {
                // Deleting a row takes a while: a read started meanwhile waits for it on the
                // connection, and before went next, ahead of the COMMIT.
                t.ok("CREATE FUNCTION slow() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN PERFORM pg_sleep(0.2); RETURN OLD; END $$").await;
                t.ok("CREATE TRIGGER slow BEFORE DELETE ON p FOR EACH ROW EXECUTE FUNCTION slow()").await;
                t.ok(&format!("SET statement_timeout = {STATEMENT_TIMEOUT_MS}")).await;
            }
            let design = load_in(&env.state, &t.sid, &at).await.unwrap().loaded.design;
            let mut edited = design.clone();
            edited.columns.push(Column { id: "new:w".into(), name: "w".into(), data_type: "int".into(), nullable: true, ..Default::default() });
            let add_w = PlanRequest { table: at.clone(), original: Some(design.clone()), edited, using: Default::default(), rows: None };

            let reset = async |r: Request| {
                // TRUNCATE: the slow trigger is for the requests' DELETEs.
                other.ok(if kind == DbKind::Postgres { "TRUNCATE p" } else { "DELETE FROM p" }).await;
                if has_w(&other, kind).await {
                    other.ok("ALTER TABLE p DROP COLUMN w").await;
                }
                other.ok("INSERT INTO p VALUES(1,1),(2,2),(3,3)").await;
                if matches!(r, Request::SaveInTransaction | Request::Commit) {
                    execute_with(&env.state, &t.sid, "INSERT INTO p VALUES(9,9)".into(), None, None, true, None, Choice::Skip).await.unwrap();
                }
            };
            // The request, and what it said: done or not. The designer's ALTER TABLE waits a
            // little for a lock another session holds (PostgreSQL), so a read lands right after it.
            let run = async |r: Request| -> (bool, String) {
                match r {
                    Request::Save | Request::SaveInTransaction => {
                        let s = save_with(&env.state, &t.sid, &at, &[delete("1")], r == Request::SaveInTransaction, None, Choice::Skip).await;
                        (s.is_ok(), format!("the save: {}", said(&s)))
                    }
                    Request::BackedUpStatement => {
                        let s = execute_with(&env.state, &t.sid, "DELETE FROM p WHERE id = 1".into(), None, None, false, None, Choice::Auto).await;
                        (s.is_ok(), format!("the DELETE: {}", said(&s)))
                    }
                    Request::Designer => {
                        let lock = async {
                            if kind == DbKind::Postgres {
                                execute_with(&env.state, &other.sid, "LOCK TABLE p IN ACCESS SHARE MODE".into(), None, None, true, None, Choice::Skip).await.unwrap();
                                tokio::time::sleep(Duration::from_millis(250)).await;
                                tx_end_in(&env.state, &other.sid, false, None).await.unwrap();
                            }
                        };
                        let apply = async {
                            // The lock is taken first.
                            tokio::time::sleep(Duration::from_millis(if kind == DbKind::Postgres { 30 } else { 0 })).await;
                            apply_in(&env.state, &t.sid, &add_w).await
                        };
                        let ((), s) = tokio::join!(lock, apply);
                        let ok = matches!(&s, Ok(saved) if saved.outcome.ok);
                        let what = match &s {
                            Ok(saved) => format!("the designer: ok={} {:?}", saved.outcome.ok, saved.outcome.error.as_ref().map(|e| &e.message)),
                            Err(e) => format!("the designer: {} {:?}", e.message, e.code),
                        };
                        (ok, what)
                    }
                    Request::Commit => {
                        let c = tx_end_in(&env.state, &t.sid, true, None).await;
                        (matches!(&c, Ok(out) if !out.rolled_back), format!("Commit: {}", match &c {
                            Ok(out) => format!("ok, rolled back: {}", out.rolled_back),
                            Err(e) => format!("{} {:?}", e.message, e.code),
                        }))
                    }
                }
            };

            for r in REQUESTS {
                reset(r).await;
                let started = Instant::now();
                let (done, what) = run(r).await;
                let took = started.elapsed();
                assert!(done, "{kind:?} {r:?} alone: {what}");
                if r == Request::SaveInTransaction {
                    tx_end_in(&env.state, &t.sid, false, None).await.unwrap();
                }
                let n = rounds(kind);
                for i in 0..n {
                    reset(r).await;
                    let read = async {
                        tokio::time::sleep(offset(i, took)).await;
                        failing_read(env, &t.sid, &at, kind, i).await
                    };
                    let ((done, what), read) = tokio::time::timeout(Duration::from_secs(60), async { tokio::join!(run(r), read) })
                        .await
                        .unwrap_or_else(|_| panic!("{kind:?} {r:?} {i}: no answer in 60 s"));
                    let why = |now: &[String]| format!("{kind:?} {r:?} {i} (read: {}, {}): {what}; the read: {}; now {now:?}", bad_filter(kind, i), if i.is_multiple_of(2) { "page" } else { "count" }, said(&read));
                    assert!(read.is_err(), "{}", why(&[]));
                    let (done, committed) = match r {
                        // In the user's transaction "done" is decided at Commit.
                        Request::SaveInTransaction => {
                            let c = tx_end_in(&env.state, &t.sid, true, None).await;
                            let committed = matches!(&c, Ok(out) if !out.rolled_back);
                            (done && committed, committed)
                        }
                        _ => (done, true),
                    };
                    let now = ids(&other, "SELECT id FROM p ORDER BY id").await;
                    match r {
                        Request::Designer => {
                            let there = has_w(&other, kind).await;
                            assert_eq!(done, there, "{}; column w there: {there}", why(&now));
                        }
                        Request::Commit => {
                            let there = now.contains(&"9".to_owned());
                            assert_eq!(done, there, "{}", why(&now));
                        }
                        _ => {
                            let gone = !now.contains(&"1".to_owned());
                            assert_eq!(done, gone, "{}", why(&now));
                            if r == Request::SaveInTransaction {
                                // The user's own row from before goes with their transaction only.
                                assert_eq!(committed, now.contains(&"9".to_owned()), "{}", why(&now));
                            }
                        }
                    }
                    let left = t.run_backup("SELECT 1", Choice::Skip).await.map(|o| o.tx.status);
                    if !matches!(left, Ok(TxStatus::Idle)) {
                        let _ = tx_end_in(&env.state, &t.sid, false, None).await;
                    }
                }
                println!("{kind:?} {r:?}: {n} rounds, the request took {took:?}");
            }
        })
        .await;
    }
}
