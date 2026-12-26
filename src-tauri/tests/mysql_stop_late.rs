//! MySQL: "Stop" while the server's answer is stuck on the way. Either the next answer belongs to
//! the next question, or the connection is closed and said to be lost: never an answer that
//! belongs to another question (1.15.1).
//! Needs `TEST_MYSQL_URL` and `TEST_MYSQL_ROOT_URL`.

#![allow(clippy::disallowed_methods)] // plain tokio tasks for the proxy

mod backup_common;

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use backup_common::{mysql_from_env, own_db, Env, Tab};
use db_client_lib::backup::before::Choice;
use db_client_lib::backup::model::ChangeOutcome;
use db_client_lib::commands::backup::backup_plan_in;
use db_client_lib::commands::edit::save_with;
use db_client_lib::commands::query::cancel_in;
use db_client_lib::drivers::{DbKind, RelationalConnection, TableRef};
use db_client_lib::edit::{CellValue, Change};
use db_client_lib::error::{DbError, ErrorKind};
use db_client_lib::store::config::{ConnectionConfig, SslMode};
use db_client_lib::value::Cell;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// How the server's answers to one connection travel: nothing before `until`, then (`slow`) a
/// byte at a time.
#[derive(Default)]
struct Net {
    conn: Mutex<Option<u64>>,
    until: Mutex<Option<Instant>>,
    slow: Mutex<bool>,
    last: Mutex<u64>,
    /// Ten seconds from the first question with this text.
    at: Mutex<Option<&'static str>>,
}

impl Net {
    fn hold(&self, time: Duration, slow: bool) {
        *self.until.lock().unwrap() = Some(Instant::now() + time);
        *self.slow.lock().unwrap() = slow;
        *self.conn.lock().unwrap() = Some(*self.last.lock().unwrap());
    }
    fn free(&self) {
        *self.conn.lock().unwrap() = None;
    }
    fn held(&self, me: u64) -> bool {
        *self.conn.lock().unwrap() == Some(me)
    }
}

async fn proxy(to: String) -> (u16, Arc<Net>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (port, net) = (listener.local_addr().unwrap().port(), Arc::new(Net::default()));
    let out = net.clone();
    tokio::spawn(async move {
        let mut me = 0;
        while let Ok((client, _)) = listener.accept().await {
            me += 1;
            *net.last.lock().unwrap() = me;
            let Ok(server) = tokio::net::TcpStream::connect(&to).await else { continue };
            client.set_nodelay(true).unwrap();
            server.set_nodelay(true).unwrap();
            let ((mut from_client, mut to_client), (mut from_server, mut to_server)) = (client.into_split(), server.into_split());
            let asked = net.clone();
            tokio::spawn(async move {
                let mut buf = vec![0u8; 1 << 16];
                while let Ok(n @ 1..) = from_client.read(&mut buf).await {
                    if asked.at.lock().unwrap().take_if(|a| String::from_utf8_lossy(&buf[..n]).contains(*a)).is_some() {
                        asked.hold(Duration::from_secs(10), false);
                    }
                    if to_server.write_all(&buf[..n]).await.is_err() {
                        break;
                    }
                }
                let _ = to_server.shutdown().await;
            });
            let net = net.clone();
            tokio::spawn(async move {
                let mut buf = vec![0u8; 1 << 16];
                while let Ok(n @ 1..) = from_server.read(&mut buf).await {
                    while net.held(me) && net.until.lock().unwrap().is_some_and(|u| Instant::now() < u) {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                    let mut sent = 0;
                    while sent < n && net.held(me) && *net.slow.lock().unwrap() {
                        if to_client.write_all(&buf[sent..=sent]).await.is_err() {
                            return;
                        }
                        sent += 1;
                        tokio::time::sleep(Duration::from_millis(400)).await;
                    }
                    if to_client.write_all(&buf[sent..n]).await.is_err() {
                        break;
                    }
                }
                let _ = to_client.shutdown().await;
            });
        }
    });
    (port, out)
}

/// A connection to the same database through [`proxy`].
async fn far(env: &Env, db: &str) -> (String, Arc<Net>) {
    let (cfg, _) = mysql_from_env().unwrap();
    let (port, net) = proxy(format!("127.0.0.1:{}", cfg.port.unwrap())).await;
    let root = mysql_async::Opts::from_url(&std::env::var("TEST_MYSQL_ROOT_URL").unwrap()).unwrap();
    let cfg = ConnectionConfig {
        id: String::new(),
        host: Some("127.0.0.1".into()),
        port: Some(port),
        user: root.user().map(str::to_owned),
        database: Some(db.into()),
        ssl_mode: Some(SslMode::Disable),
        ..cfg
    };
    (env.add(cfg, root.pass().map(str::to_owned)).await, net)
}

async fn driver(env: &Env, t: &Tab<'_>) -> Arc<dyn RelationalConnection> {
    env.state.session_entry(&t.sid).await.unwrap().0.relational().unwrap().clone()
}

/// A `BEGIN` with a row in `k`, then each text of catalog queries stopped while the answer is
/// late. Returns how many of the connections were given up.
async fn stopped_while_late(name: &str, time: Duration, slow: bool) -> usize {
    let lost = Mutex::new(0);
    own_db(DbKind::Mysql, name, async |env, id, db| {
        let near = env.tab(id).await;
        near.ok("CREATE TABLE k (a INT)").await;
        let (far, net) = far(env, db).await;
        for sqls in [
            vec!["SELECT SLEEP(30), SLEEP(30)", "SELECT 'two'", "SELECT 'three'"],
            vec!["SELECT 'one'", "SELECT SLEEP(30), SLEEP(30)", "SELECT 'three'"],
            vec!["SELECT 'one'", "SELECT 'two'", "SELECT 'three'"],
            vec!["DO 1"],
        ] {
            let sqls: Vec<String> = sqls.into_iter().map(str::to_owned).collect();
            net.free();
            let t = env.tab(&far).await;
            t.ok("BEGIN").await;
            t.ok("INSERT INTO k VALUES (1)").await;
            let conn = driver(env, &t).await;
            net.hold(time, slow);
            let press = async {
                tokio::time::sleep(Duration::from_millis(250)).await;
                cancel_in(&env.state, &t.sid).await.unwrap();
            };
            let both = async { tokio::join!(conn.text_rows_many(&sqls), press) };
            let (got, ()) = tokio::time::timeout(Duration::from_secs(40), both).await.unwrap_or_else(|_| panic!("{sqls:?}: no answer"));
            for (sql, rows) in sqls.iter().zip(&got) {
                if let (Ok(rows), Some(s)) = (rows, sql.strip_prefix("SELECT '")) {
                    assert_eq!(rows[0][0].as_deref(), Some(s.trim_end_matches('\'')), "{sqls:?}");
                }
            }
            let gone = conn.gone().is_some();
            assert_eq!(gone, matches!(got.last(), Some(Err(e)) if e.kind == ErrorKind::Connection), "{sqls:?}: {got:?}");
            if !gone {
                // (Slow: for the questions below only the order matters.)
                *net.slow.lock().unwrap() = false;
            }
            for n in 0..5 {
                let next = tokio::time::timeout(Duration::from_secs(30), conn.text_rows(&format!("SELECT 'm{n}'"))).await.unwrap_or_else(|_| panic!("{sqls:?}: no answer to m{n}"));
                match next {
                    Ok(rows) => assert!(!gone && rows[0][0] == Some(format!("m{n}")), "{sqls:?}: {rows:?} to m{n}"),
                    Err(e) => assert!(gone && e.kind == ErrorKind::Connection, "{sqls:?}: {e:?} to m{n}"),
                }
            }
            if gone {
                *lost.lock().unwrap() += 1;
                // The server has noticed: the transaction is gone there too.
                net.free();
                let mut left = 1;
                for _ in 0..100 {
                    left = near.rows("SELECT count(*) FROM information_schema.INNODB_TRX WHERE trx_mysql_thread_id IN (SELECT ID FROM information_schema.PROCESSLIST WHERE DB = DATABASE())").await[0][0].parse().unwrap();
                    if left == 0 {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
                assert_eq!(left, 0, "{sqls:?}");
            } else {
                assert_eq!(t.rows("SELECT count(*) FROM k").await, [["1"]], "{sqls:?}");
                t.ok("ROLLBACK").await;
            }
        }
    })
    .await;
    let n = *lost.lock().unwrap();
    n
}

#[tokio::test(flavor = "multi_thread")]
async fn three_seconds_late() {
    // Waited for: nothing is lost.
    assert_eq!(stopped_while_late("stop_late3", Duration::from_secs(3), false).await, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn ten_seconds_late() {
    if mysql_from_env().is_none() {
        return backup_common::skipped("ten_seconds_late", "TEST_MYSQL_URL");
    }
    assert!(stopped_while_late("stop_late10", Duration::from_secs(10), false).await > 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_byte_at_a_time() {
    stopped_while_late("stop_slow", Duration::ZERO, true).await;
}

/// The error says the connection and its transaction are gone.
fn is_lost(what: &str, e: &DbError) {
    assert_eq!(e.kind, ErrorKind::Connection, "{what}: {e:?}");
    assert_eq!(e.data.as_ref().and_then(|d| d.get("tx")).and_then(|t| t.get("lost")), Some(&true.into()), "{what}: {e:?}");
}

/// Planning or backing up a change, in the user's open transaction that already holds a change
/// with its backup: like any other lost connection.
#[tokio::test(flavor = "multi_thread")]
async fn the_tab_has_lost_its_connection() {
    own_db(DbKind::Mysql, "stop_late_tab", async |env, id, db| {
        let near = env.tab(id).await;
        near.ok("CREATE TABLE p (id INT PRIMARY KEY, v INT)").await;
        near.ok("CREATE TABLE c (id INT PRIMARY KEY, p INT, FOREIGN KEY (p) REFERENCES p (id) ON DELETE CASCADE)").await;
        near.ok("INSERT INTO p VALUES (1, 1), (2, 2), (3, 3)").await;
        near.ok("INSERT INTO c VALUES (1, 1), (2, 2), (3, 3)").await;
        let (far, net) = far(env, db).await;
        for what in ["plan", "statement", "save"] {
            net.free();
            let t = env.tab(&far).await;
            t.ok("BEGIN").await;
            t.run_backup("DELETE FROM p WHERE id = 1", Choice::Auto).await.unwrap();
            let first = env.last(&far);
            assert_eq!(first.outcome, Some(ChangeOutcome::Pending), "{what}");
            let entries = env.list(&far).len();
            match what {
                // From the save's first question for its backup. (Not its savepoint or its
                // questions about the table before that: stopping those loses nothing.)
                "save" => *net.at.lock().unwrap() = Some("k.REFERENCED_COLUMN_NAME"),
                _ => net.hold(Duration::from_secs(10), false),
            }
            let sql = "DELETE FROM p WHERE id = 2".to_owned();
            let work = async {
                match what {
                    "plan" => backup_plan_in(&env.state, &t.sid, None, std::slice::from_ref(&sql), false).await.map(|_| ()),
                    "statement" => t.run_backup(&sql, Choice::Auto).await.map(|_| ()),
                    _ => {
                        let table = TableRef { database: db.to_owned(), schema: None, name: "p".into() };
                        let change = Change::Delete { key: vec![CellValue { column: "id".into(), value: Cell::Text("2".into()) }] };
                        save_with(&env.state, &t.sid, &table, &[change], true, None, Choice::Auto).await.map(|_| ())
                    }
                }
            };
            let press = async {
                for _ in 0..4 {
                    tokio::time::sleep(Duration::from_millis(500)).await;
                    let _ = cancel_in(&env.state, &t.sid).await;
                }
            };
            let (r, ()) = tokio::time::timeout(Duration::from_secs(60), async { tokio::join!(work, press) }).await.unwrap_or_else(|_| panic!("{what}: no answer"));
            is_lost(what, &r.expect_err(what));
            net.free();
            // The backup of the change that was rolled back says so; the stopped one left none.
            let now = env.list(&far);
            assert_eq!(now.len(), entries, "{what}");
            assert_eq!(now.iter().find(|e| e.id == first.id).and_then(|e| e.outcome), Some(ChangeOutcome::RolledBack), "{what}");
            // The tab's session is closed, not quietly another one.
            assert!(t.run_backup("SELECT 1", Choice::Skip).await.is_err(), "{what}");
            // (Waits for the server to notice.)
            near.ok("DELETE FROM p WHERE id = 99").await;
            assert_eq!(near.rows("SELECT id FROM p ORDER BY id").await, [["1"], ["2"], ["3"]], "{what}");
            assert_eq!(near.rows("SELECT id FROM c ORDER BY id").await, [["1"], ["2"], ["3"]], "{what}");
        }
    })
    .await;
}
