//! What a backup's entry says became of the change, when nobody told the app (1.15.1): the
//! answer to its COMMIT got lost, the connection broke under a statement that commits by itself,
//! or the table can't be rolled back. "Rolled back", and deleting the backup, only when certain.
//! Needs `TEST_MYSQL_URL`, `TEST_MYSQL_ROOT_URL` and `TEST_PG_URL`.

#![allow(clippy::disallowed_methods)] // plain tokio tasks for the proxy

mod backup_common;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use backup_common::{mysql_from_env, own_db, pg_from_env, Env, Tab};
use db_client_lib::backup::before::Choice;
use db_client_lib::backup::model::ChangeOutcome::{self, RolledBack, Uncertain};
use db_client_lib::commands::edit::save_with;
use db_client_lib::commands::query::cancel_in;
use db_client_lib::drivers::{DbKind, TableRef};
use db_client_lib::edit::{CellValue, Change};
use db_client_lib::store::config::{ConnectionConfig, SslMode};
use db_client_lib::value::Cell;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::Notify;

/// Watches for the first message with `text` in it. It reaches the server; its answer doesn't
/// come back: the connection breaks (`cut`), or it waits for `free`.
#[derive(Default)]
struct Net {
    text: Mutex<Option<(&'static str, bool)>>,
    hit: Notify,
    free: Notify,
}

async fn proxy(to: String) -> (u16, Arc<Net>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (port, net) = (listener.local_addr().unwrap().port(), Arc::new(Net::default()));
    let out = net.clone();
    tokio::spawn(async move {
        while let Ok((mut client, _)) = listener.accept().await {
            let Ok(mut server) = tokio::net::TcpStream::connect(&to).await else { continue };
            let net = net.clone();
            tokio::spawn(async move {
                let (mut a, mut b) = (vec![0u8; 1 << 16], vec![0u8; 1 << 16]);
                loop {
                    tokio::select! {
                        n = client.read(&mut a) => {
                            let Ok(n @ 1..) = n else { return };
                            let found = net.text.lock().unwrap().take_if(|(t, _)| String::from_utf8_lossy(&a[..n]).contains(*t));
                            if server.write_all(&a[..n]).await.is_err() { return }
                            if let Some((_, cut)) = found {
                                net.hit.notify_one();
                                if cut {
                                    // (Time for the server to do it.)
                                    tokio::time::sleep(Duration::from_millis(300)).await;
                                    return;
                                }
                                net.free.notified().await;
                            }
                        }
                        n = server.read(&mut b) => {
                            let Ok(n @ 1..) = n else { return };
                            if client.write_all(&b[..n]).await.is_err() { return }
                        }
                    }
                }
            });
        }
    });
    (port, out)
}

/// The same database through the proxy.
async fn far(env: &Env, kind: DbKind, db: &str) -> (String, Arc<Net>) {
    let (cfg, pw) = if kind == DbKind::Mysql {
        let root = mysql_async::Opts::from_url(&std::env::var("TEST_MYSQL_ROOT_URL").unwrap()).unwrap();
        let (cfg, _) = mysql_from_env().unwrap();
        (ConnectionConfig { user: root.user().map(str::to_owned), ..cfg }, root.pass().map(str::to_owned))
    } else {
        pg_from_env().unwrap()
    };
    let (port, net) = proxy(format!("127.0.0.1:{}", cfg.port.unwrap())).await;
    let cfg = ConnectionConfig { id: String::new(), host: Some("127.0.0.1".into()), port: Some(port), database: Some(db.into()), ssl_mode: Some(SslMode::Disable), ..cfg };
    (env.add(cfg, pw).await, net)
}

/// The outcomes of the connection's entries, oldest first.
fn outcomes(env: &Env, id: &str) -> Vec<Option<ChangeOutcome>> {
    env.list(id).into_iter().map(|e| e.outcome).collect()
}

async fn tables(near: &Tab<'_>, kind: DbKind) {
    for s in ["DROP TABLE IF EXISTS p", "DROP TABLE IF EXISTS d", "DROP TABLE IF EXISTS x", "CREATE TABLE p (id INT PRIMARY KEY, v INT)", "INSERT INTO p VALUES (1, 0), (2, 0)", "CREATE TABLE d (id INT PRIMARY KEY)", "INSERT INTO d VALUES (1)"] {
        near.ok(s).await;
    }
    if kind == DbKind::Mysql {
        for s in ["DROP TABLE IF EXISTS m", "CREATE TABLE m (id INT PRIMARY KEY, v INT) ENGINE = MyISAM", "INSERT INTO m VALUES (1, 0), (2, 0), (3, 0)"] {
            near.ok(s).await;
        }
    }
}

async fn commit_answer_lost(kind: DbKind) {
    own_db(kind, "commit_answer_lost", async |env, id, db| {
        let near = env.tab(id).await;
        tables(&near, kind).await;
        let (cid, net) = far(env, kind, db).await;
        for sql in ["UPDATE p SET v = 5 WHERE id = 1", "BEGIN; UPDATE p SET v = 6 WHERE id = 1; UPDATE p SET v = 6 WHERE id = 2; COMMIT"] {
            let t = env.tab(&cid).await;
            // (A message of its own, not the end of the planner's batch.)
            *net.text.lock().unwrap() = Some((if kind == DbKind::Postgres { "\u{b}COMMIT\0" } else { "COMMIT" }, true));
            assert!(t.run_backup(sql, Choice::Auto).await.is_err());
            assert_ne!(near.rows("SELECT v FROM p WHERE id = 1").await[0][0], "0", "{kind:?}: committed");
            assert_eq!(env.last(&cid).outcome, Some(Uncertain), "{kind:?}: {sql}");
        }
    })
    .await;
}

/// In the user's transaction, after an UPDATE, the connection breaks under `sql`: what is said of
/// that UPDATE's backup, and of `sql`'s.
async fn cut_under(kind: DbKind, cases: &[(&'static str, &'static str, ChangeOutcome, Option<ChangeOutcome>)]) {
    own_db(kind, "cut_under", async |env, id, db| {
        let near = env.tab(id).await;
        for (text, sql, first, own) in cases {
            tables(&near, kind).await;
            let (cid, net) = far(env, kind, db).await;
            let t = env.tab(&cid).await;
            t.ok("BEGIN").await;
            t.run_backup("UPDATE p SET v = 7 WHERE id = 2", Choice::Auto).await.unwrap();
            *net.text.lock().unwrap() = Some((text, true));
            assert!(t.run_backup(sql, Choice::Auto).await.is_err(), "{sql}");
            let want: Vec<_> = [Some(*first), *own].into_iter().flatten().map(Some).collect();
            assert_eq!(outcomes(env, &cid), want, "{kind:?}: {sql}");
            // "Rolled back" is only said when it is so.
            if *first == RolledBack {
                tokio::time::sleep(Duration::from_millis(200)).await;
                assert_eq!(near.rows("SELECT v FROM p WHERE id = 2").await[0][0], "0", "{kind:?}: {sql}");
            }
        }
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn mysql_commit_answer_lost() {
    commit_answer_lost(DbKind::Mysql).await;
}
#[tokio::test(flavor = "multi_thread")]
async fn postgres_commit_answer_lost() {
    commit_answer_lost(DbKind::Postgres).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn mysql_connection_breaks_in_a_transaction() {
    cut_under(
        DbKind::Mysql,
        &[
            ("UPDATE p SET v = 5", "UPDATE p SET v = 5 WHERE id = 1", RolledBack, Some(RolledBack)),
            ("DELETE FROM p WHERE", "/* x */ DELETE FROM p WHERE id = 1", RolledBack, Some(RolledBack)),
            ("SELECT 41", "SELECT 41 + 1", RolledBack, None),
            // Not one that can be rolled back.
            ("UPDATE m SET", "UPDATE m SET v = 5 WHERE id = 1", RolledBack, Some(Uncertain)),
            // These commit the transaction by themselves, what came before included.
            ("DROP TABLE d", "DROP TABLE d", Uncertain, Some(Uncertain)),
            ("TRUNCATE d", "TRUNCATE d", Uncertain, Some(Uncertain)),
            ("CREATE TABLE x", "CREATE TABLE x (id INT)", Uncertain, None),
            ("UPDATE p SET v = 5", "UPDATE p SET v = 5 WHERE id = 1; DROP TABLE d", Uncertain, Some(Uncertain)),
        ],
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn postgres_connection_breaks_in_a_transaction() {
    cut_under(
        DbKind::Postgres,
        &[
            ("UPDATE p SET v = 5", "UPDATE p SET v = 5 WHERE id = 1", RolledBack, Some(RolledBack)),
            ("DROP TABLE d", "DROP TABLE d", RolledBack, Some(Uncertain)),
        ],
    )
    .await;
}

/// The tab is closed while a statement that commits by itself is on its way back: what came
/// before it in the transaction is in.
#[tokio::test(flavor = "multi_thread")]
async fn mysql_tab_closed_in_a_transaction() {
    own_db(DbKind::Mysql, "mysql_tab_closed_in_a_transaction", async |env, id, db| {
        let near = env.tab(id).await;
        for sql in ["DROP TABLE d", "TRUNCATE d"] {
            tables(&near, DbKind::Mysql).await;
            let (cid, net) = far(env, DbKind::Mysql, db).await;
            let t = env.tab(&cid).await;
            t.ok("BEGIN").await;
            t.run_backup("UPDATE p SET v = 7 WHERE id = 2", Choice::Auto).await.unwrap();
            *net.text.lock().unwrap() = Some((sql, false));
            let close = async {
                net.hit.notified().await;
                tokio::time::sleep(Duration::from_millis(300)).await;
                env.state.close_session(&t.sid).await.unwrap();
                net.free.notify_one();
            };
            let (_, ()) = tokio::time::timeout(Duration::from_secs(60), async { tokio::join!(t.run_backup(sql, Choice::Auto), close) }).await.unwrap();
            tokio::time::sleep(Duration::from_millis(300)).await;
            assert_eq!(near.rows("SELECT v FROM p WHERE id = 2").await[0][0], "7", "{sql}");
            let said = outcomes(env, &cid);
            assert!(said.len() == 2 && said.iter().all(|o| matches!(o, None | Some(Uncertain))), "{sql}: {said:?}");
        }
    })
    .await;
}

/// The same with statements that don't commit after all: the database rolled the transaction back
/// with the connection, so no backup stays "not committed yet".
#[tokio::test(flavor = "multi_thread")]
async fn mysql_tab_closed_under_a_statement_that_does_not_commit() {
    own_db(DbKind::Mysql, "mysql_tab_closed_no_commit", async |env, id, db| {
        let near = env.tab(id).await;
        let mut wrong = Vec::new();
        for sql in ["CREATE TEMPORARY TABLE tt (id INT)", "SAVEPOINT s1", "EXPLAIN SELECT 1", "SHOW TABLES", "USE mysql", "UPDATE p SET v = 9 WHERE id = 1"] {
            tables(&near, DbKind::Mysql).await;
            let (cid, net) = far(env, DbKind::Mysql, db).await;
            let t = env.tab(&cid).await;
            t.ok("BEGIN").await;
            t.run_backup("UPDATE p SET v = 7 WHERE id = 2", Choice::Auto).await.unwrap();
            *net.text.lock().unwrap() = Some((sql, false));
            let close = async {
                net.hit.notified().await;
                tokio::time::sleep(Duration::from_millis(300)).await;
                env.state.close_session(&t.sid).await.unwrap();
                net.free.notify_one();
            };
            let _ = tokio::time::timeout(Duration::from_secs(60), async { tokio::join!(t.run_backup(sql, Choice::Auto), close) }).await.unwrap();
            tokio::time::sleep(Duration::from_millis(300)).await;
            assert_eq!(near.rows("SELECT count(*) FROM p WHERE v = 0").await[0][0], "2", "{sql}: rolled back");
            let said = outcomes(env, &cid);
            if said.is_empty() || !said.iter().all(|o| matches!(o, Some(Uncertain | RolledBack))) {
                wrong.push((sql, said));
            }
        }
        assert!(wrong.is_empty(), "{wrong:?}");
    })
    .await;
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum End {
    /// The tab is closed while the second DELETE is on its way back.
    Close,
    Stop,
    /// The second row isn't there any more.
    Conflict,
}

/// Two rows deleted in the grid, and it ends half way: the backup stays unless the table can be
/// rolled back.
#[tokio::test(flavor = "multi_thread")]
async fn mysql_grid_save_ends_half_way() {
    own_db(DbKind::Mysql, "mysql_grid_save_ends_half_way", async |env, id, db| {
        let near = env.tab(id).await;
        for (table, left, want) in [("p", "2", None), ("m", "3", Some(Some(Uncertain)))] {
            for end in [End::Close, End::Stop, End::Conflict] {
                tables(&near, DbKind::Mysql).await;
                let (cid, net) = far(env, DbKind::Mysql, db).await;
                let t = env.tab(&cid).await;
                let at = TableRef { database: db.to_owned(), schema: None, name: table.into() };
                let rows = |ids: &[&str]| -> Vec<Change> { ids.iter().map(|i| Change::Delete { key: vec![CellValue { column: "id".into(), value: Cell::Text((*i).into()) }] }).collect() };
                let changes = if end == End::Conflict { rows(&["1", "99"]) } else { rows(&["1", "2"]) };
                if end != End::Conflict {
                    *net.text.lock().unwrap() = Some(("DELETE FROM", false));
                }
                let save = save_with(&env.state, &t.sid, &at, &changes, false, None, Choice::RowsOnly);
                let press = async {
                    if end == End::Conflict {
                        return;
                    }
                    net.hit.notified().await;
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    match end {
                        End::Close => env.state.close_session(&t.sid).await.unwrap(),
                        _ => {
                            let _ = cancel_in(&env.state, &t.sid).await;
                        }
                    }
                    net.free.notify_one();
                };
                let (r, ()) = tokio::time::timeout(Duration::from_secs(60), async { tokio::join!(save, press) }).await.unwrap();
                assert!(r.is_err(), "{table}, {end:?}");
                tokio::time::sleep(Duration::from_millis(300)).await;
                let n = near.rows(&format!("SELECT count(*) FROM {table}")).await[0][0].clone();
                let got = env.list(&cid).first().map(|e| e.outcome);
                if table == "m" {
                    assert_ne!(n, left, "{end:?}: a row is gone");
                } else {
                    assert_eq!(n, left, "{end:?}: nothing changed");
                }
                assert_eq!(got, want, "{table}, {end:?}");
            }
        }
    })
    .await;
}

/// The same for statements: one that fails half way, one that is stopped, and the user's own
/// ROLLBACK.
#[tokio::test(flavor = "multi_thread")]
async fn mysql_statement_undone() {
    own_db(DbKind::Mysql, "mysql_statement_undone", async |env, id, _| {
        let t = env.tab(id).await;
        tables(&t, DbKind::Mysql).await;
        for (table, failed, rolled_back) in [("p", None, RolledBack), ("m", Some(Some(Uncertain)), Uncertain)] {
            let had = env.list(id).len();
            t.ok(&format!("UPDATE {table} SET id = id * 10")).await;
            let ids: Vec<String> = t.rows(&format!("SELECT id FROM {table} ORDER BY id DESC")).await.into_iter().map(|r| r[0].clone()).collect();
            // The second row gets the key of the last one.
            let sql = format!("UPDATE {table} SET id = IF(id = 10, 5, {}) WHERE id < {}", ids[0], ids[0]);
            if table == "m" {
                assert!(t.run_backup(&sql, Choice::Auto).await.is_err());
                assert_eq!(t.rows("SELECT count(*) FROM m WHERE id = 5").await[0][0], "1", "half of it stays");
            } else {
                assert!(t.run_backup("UPDATE p SET id = 20 WHERE id = 10", Choice::Auto).await.is_err());
            }
            assert_eq!(env.list(id).get(had).map(|e| e.outcome), failed, "{table}");
            t.ok("BEGIN").await;
            t.run_backup(&format!("UPDATE {table} SET v = 8 WHERE id = {}", ids[0]), Choice::Auto).await.unwrap();
            t.ok("ROLLBACK").await;
            assert_eq!(t.rows(&format!("SELECT count(*) FROM {table} WHERE v = 8")).await[0][0] == "1", table == "m");
            assert_eq!(env.last(id).outcome, Some(rolled_back), "{table}");
        }
    })
    .await;
}
