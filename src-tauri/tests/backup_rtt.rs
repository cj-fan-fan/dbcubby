//! Round trips of a change with a backup (1.15.1): over a slow link every one costs a whole
//! ping. A proxy between the app and the test servers counts them (and can delay them).
//!
//! The counts are checked in the normal run, without a delay. The table with times:
//!
//! ```sh
//! TEST_PG_URL=… TEST_MYSQL_URL=… cargo test --release --test backup_rtt -- --ignored --nocapture
//! ```
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing, clippy::disallowed_methods)]

mod backup_common;

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use backup_common::*;
use db_client_lib::backup::before::Choice;
use db_client_lib::commands::edit::save_with;
use db_client_lib::drivers::{DbKind, TableRef};
use db_client_lib::edit::{CellValue, Change, EditValue, SetValue};
use db_client_lib::store::config::{ConnectionConfig, SslMode};
use db_client_lib::value::Cell;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// What went through the proxy: round trips (the client sends after the server answered) and
/// what was sent in each.
#[derive(Default)]
struct Log {
    trips: AtomicU64,
    sent: Mutex<Vec<Vec<u8>>>,
}

impl Log {
    fn reset(&self) {
        self.trips.store(0, Ordering::SeqCst);
        self.sent.lock().unwrap().clear();
    }
}

/// A port here that leads to `to`, each direction `half` late.
async fn proxy(to: String, half: Duration) -> (u16, Arc<Log>) {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    let log = Arc::new(Log::default());
    let out = log.clone();
    tokio::spawn(async move {
        while let Ok((client, _)) = l.accept().await {
            let Ok(server) = tokio::net::TcpStream::connect(&to).await else { continue };
            client.set_nodelay(true).unwrap();
            server.set_nodelay(true).unwrap();
            let (cr, cw) = client.into_split();
            let (sr, sw) = server.into_split();
            // The server answered since the client last sent.
            let answered = Arc::new(Mutex::new(true));
            let (a, l2) = (answered.clone(), log.clone());
            pump(cr, sw, half, move |b| {
                let mut sent = l2.sent.lock().unwrap();
                if std::mem::replace(&mut *a.lock().unwrap(), false) {
                    l2.trips.fetch_add(1, Ordering::SeqCst);
                    sent.push(Vec::new());
                }
                if let Some(last) = sent.last_mut() {
                    last.extend_from_slice(b);
                }
            }, |_| {});
            pump(sr, cw, half, |_| {}, move |_| *answered.lock().unwrap() = true);
        }
    });
    (port, out)
}

fn pump(
    mut from: tokio::net::tcp::OwnedReadHalf,
    mut to: tokio::net::tcp::OwnedWriteHalf,
    half: Duration,
    read: impl Fn(&[u8]) + Send + 'static,
    delivering: impl Fn(&[u8]) + Send + 'static,
) {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<(Instant, Vec<u8>)>();
    tokio::spawn(async move {
        let mut buf = vec![0u8; 64 * 1024];
        while let Ok(n) = from.read(&mut buf).await {
            if n == 0 {
                break;
            }
            read(&buf[..n]);
            if tx.send((Instant::now() + half, buf[..n].to_vec())).is_err() {
                break;
            }
        }
    });
    tokio::spawn(async move {
        while let Some((at, b)) = rx.recv().await {
            tokio::time::sleep_until(at.into()).await;
            delivering(&b);
            if to.write_all(&b).await.is_err() {
                break;
            }
        }
        let _ = to.shutdown().await;
    });
}

/// The statements of one burst, shortened; preparing, binding and the like by name.
fn said(kind: DbKind, b: &[u8]) -> Vec<String> {
    let mut out = Vec::new();
    let text = |b: &[u8]| String::from_utf8_lossy(b).split_whitespace().collect::<Vec<_>>().join(" ").chars().take(110).collect::<String>();
    let mut i = 0;
    while i + 5 <= b.len() {
        if kind == DbKind::Postgres {
            let len = u32::from_be_bytes([b[i + 1], b[i + 2], b[i + 3], b[i + 4]]) as usize;
            let body = &b[(i + 5).min(b.len())..(i + 1 + len).min(b.len())];
            match b[i] {
                b'Q' => out.push(text(&body[..body.len().saturating_sub(1)])),
                b'P' => out.push(format!("PREPARE {}", text(body))),
                b'B' => out.push("BIND".into()),
                _ => {}
            }
            i += 1 + len.max(4);
        } else {
            let len = u32::from_le_bytes([b[i], b[i + 1], b[i + 2], 0]) as usize;
            let body = &b[i + 5..(i + 4 + len).min(b.len()).max(i + 5)];
            match b[i + 4] {
                3 => out.push(text(body)),
                22 => out.push(format!("PREPARE {}", text(body))),
                23 => out.push("EXECUTE".into()),
                25 => out.push("CLOSE".into()),
                14 => out.push("PING".into()),
                _ => {}
            }
            i += 4 + len.max(1);
        }
    }
    out
}

fn through(cfg: ConnectionConfig, port: u16) -> ConnectionConfig {
    ConnectionConfig { id: String::new(), host: Some("127.0.0.1".into()), port: Some(port), ssl_mode: Some(SslMode::Disable), ..cfg }
}

struct Run {
    what: String,
    trips: u64,
    time: Duration,
    sent: Vec<Vec<u8>>,
}

/// Statements and grid saves through a proxy; `pool`: the transaction pooler in front of
/// PostgreSQL.
async fn measure(kind: DbKind, half: Duration, pool: bool) -> Vec<Run> {
    let mut out = Vec::new();
    let src = if pool { std::env::var("TEST_PGBOUNCER_URL").ok().filter(|u| !u.is_empty()).and_then(|u| pg_from(&u)) } else if kind == DbKind::Postgres { pg_from_env() } else { mysql_from_env() };
    let Some((mut cfg, pw)) = src else {
        skipped("backup_rtt", &format!("no {kind:?} server in the environment"));
        return out;
    };
    if pool {
        cfg.transaction_pool = Some(true);
    }
    let env = Env::new();
    let host = if cfg.host.as_deref() == Some("localhost") { "127.0.0.1".to_owned() } else { cfg.host.clone().unwrap() };
    let (port, log) = proxy(format!("{host}:{}", cfg.port.unwrap()), half).await;
    let direct = env.add(cfg.clone(), pw.clone()).await;
    let near = env.tab(&direct).await;
    let far = env.add(through(cfg, port), pw).await;
    let tab = env.tab(&far).await;
    let n = format!("n1151b_{}", short());
    let names: Vec<String> = ["one", "p", "c1", "c2", "c3", "g"].iter().map(|x| format!("{n}_{x}")).collect();
    let [one, p, c1, c2, c3, g] = names.as_slice() else { unreachable!() };
    // A backslash in each table's definition (1.15.2): no question more about what it means.
    let chk = match kind {
        DbKind::Postgres => r"CHECK (id::text <> 'a\b')",
        _ => r"CHECK (CAST(id AS CHAR) <> 'a\\b')",
    };
    for sql in [
        format!("CREATE TABLE {one} (id int PRIMARY KEY, v int, {chk})"),
        format!("CREATE TABLE {p} (id int PRIMARY KEY, v int, {chk})"),
        format!("CREATE TABLE {c1} (id int PRIMARY KEY, p int, FOREIGN KEY (p) REFERENCES {p} (id) ON DELETE CASCADE, {chk})"),
        format!("CREATE TABLE {c2} (id int PRIMARY KEY, p int, FOREIGN KEY (p) REFERENCES {p} (id) ON DELETE SET NULL, {chk})"),
        format!("CREATE TABLE {c3} (id int PRIMARY KEY, p int, FOREIGN KEY (p) REFERENCES {p} (id) ON DELETE CASCADE, {chk})"),
        format!("CREATE TABLE {g} (id int PRIMARY KEY, c int, FOREIGN KEY (c) REFERENCES {c1} (id) ON DELETE CASCADE, {chk})"),
        format!("INSERT INTO {one} VALUES (1, 0), (2, 0), (3, 0)"),
        format!("INSERT INTO {p} VALUES (1, 0), (2, 0), (3, 0), (4, 0)"),
        format!("INSERT INTO {c1} VALUES (1, 1), (2, 2), (3, 3)"),
        format!("INSERT INTO {c2} VALUES (1, 1), (2, 2), (3, 3)"),
        format!("INSERT INTO {c3} VALUES (1, 1), (2, 2), (3, 3)"),
        format!("INSERT INTO {g} VALUES (1, 1), (2, 2), (3, 3)"),
    ] {
        near.ok(&sql).await;
    }
    let table = |name: &str| TableRef { database: "dbclient".into(), schema: (kind == DbKind::Postgres).then(|| "public".into()), name: name.into() };
    let key = |v: &str| vec![CellValue { column: "id".into(), value: Cell::Text(v.into()) }];
    let set = |v: &str| Change::Update { key: key("2"), old: vec![], set: vec![SetValue { column: "v".into(), value: EditValue::Text(v.into()) }] };
    let del = |v: &str| Change::Delete { key: key(v) };
    let sql = [
        ("SQL 改一行，不备份", format!("UPDATE {one} SET v = 1 WHERE id = 1"), Choice::Skip),
        ("SQL 改一行", format!("UPDATE {one} SET v = 2 WHERE id = 1"), Choice::Auto),
        ("SQL 改一行，有 3 张子表", format!("UPDATE {p} SET v = 2 WHERE id = 1"), Choice::Auto),
        ("SQL 删一行，连带 3 张子表、1 张孙表", format!("DELETE FROM {p} WHERE id = 1"), Choice::Auto),
        ("SQL 改整张表（3 行）", format!("UPDATE {one} SET v = 5"), Choice::Auto),
        ("SQL 加一列", format!("ALTER TABLE {one} ADD COLUMN w int"), Choice::Auto),
    ];
    for (what, s, choice) in sql {
        log.reset();
        let t = Instant::now();
        tab.run_backup(&s, choice).await.unwrap_or_else(|e| panic!("{what}: {e} {:?}", e.data));
        let time = t.elapsed();
        out.push(Run { what: what.into(), trips: log.trips.load(Ordering::SeqCst), time, sent: std::mem::take(&mut *log.sent.lock().unwrap()) });
    }
    let grid = [
        ("表格改一行，不备份", one, set("3"), Choice::Skip),
        ("表格改一行", one, set("4"), Choice::Auto),
        ("表格改一行，有 3 张子表", p, set("4"), Choice::Auto),
        ("表格删一行，连带 3 张子表、1 张孙表", p, del("2"), Choice::Auto),
    ];
    for (what, name, change, choice) in grid {
        log.reset();
        let t = Instant::now();
        save_with(&env.state, &tab.sid, &table(name), &[change], false, None, choice).await.unwrap_or_else(|e| panic!("{what}: {e} {:?}", e.data));
        let time = t.elapsed();
        out.push(Run { what: what.into(), trips: log.trips.load(Ordering::SeqCst), time, sent: std::mem::take(&mut *log.sent.lock().unwrap()) });
    }
    for t in [g, c3, c2, c1, p, one] {
        near.ok(&format!("DROP TABLE {t}")).await;
    }
    out
}

/// No more round trips than when this was written. More: a catalog query isn't asked ahead
/// (`drivers::ahead`) any more.
#[tokio::test(flavor = "multi_thread")]
async fn round_trips_of_a_change() {
    for (kind, pool, most) in [
        (DbKind::Postgres, false, [2, 10, 10, 22, 16, 11, 12, 15, 15, 26]),
        (DbKind::Postgres, true, [1, 10, 10, 22, 16, 10, 11, 14, 14, 23]),
        (DbKind::Mysql, false, [1, 9, 11, 22, 17, 15, 12, 10, 13, 22]),
    ] {
        let runs = measure(kind, Duration::ZERO, pool).await;
        assert!(runs.is_empty() || runs.len() == most.len());
        for (r, most) in runs.iter().zip(most) {
            let said: Vec<String> = r.sent.iter().enumerate().map(|(i, b)| format!("{:>3}. {}", i + 1, said(kind, b).join("  ||  "))).collect();
            // Grid saves prepare; the driver closes those statements on its own, now and then in
            // a message of their own.
            let most = most + if r.what.starts_with("表格") { 2 } else { 0 };
            assert!(r.trips <= most, "{kind:?} pool {pool}, {}: {} round trips, at most {most}\n{}", r.what, r.trips, said.join("\n"));
            // Behind a transaction pooler the next message may reach another server. (The grid's
            // own statement is prepared inside its transaction, on one server.)
            if pool && r.what.starts_with("SQL") {
                for b in &r.sent {
                    assert!(!names_a_statement(b), "{}: a named prepared statement", r.what);
                }
            }
        }
    }
}

/// A `Parse` message that names its statement (PostgreSQL).
fn names_a_statement(b: &[u8]) -> bool {
    let mut i = 0;
    while i + 5 < b.len() {
        if b[i] == b'P' && b[i + 5] != 0 {
            return true;
        }
        i += 1 + (u32::from_be_bytes([b[i + 1], b[i + 2], b[i + 3], b[i + 4]]) as usize).max(4);
    }
    false
}

/// The table for the report, and with `RTT_STEPS=1` what each round trip carried.
#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn table_with_85_ms() {
    let half = Duration::from_micros(42_500);
    for (kind, pool) in [(DbKind::Postgres, false), (DbKind::Postgres, true), (DbKind::Mysql, false)] {
        for r in measure(kind, half, pool).await {
            println!("RTT | {kind:?}{} | {} | {} | {:.2} s", if pool { " 连接池" } else { "" }, r.what, r.trips, r.time.as_secs_f64());
            if std::env::var("RTT_STEPS").is_ok() {
                for (i, b) in r.sent.iter().enumerate() {
                    println!("   {:>3}. {}", i + 1, said(kind, b).join("  ||  "));
                }
            }
        }
    }
}

/// In the user's own transaction (manual commit), a statement with nothing to back up costs what
/// it did in 1.15.2: no savepoint around the planning. One that is
/// backed up still has it, so "Stop" while planning leaves the user's transaction as it was.
#[tokio::test(flavor = "multi_thread")]
async fn nothing_more_for_a_harmless_statement_in_the_users_transaction() {
    use db_client_lib::commands::query::execute_with;
    let Some((cfg, pw)) = pg_from_env() else { return skipped("s1_rtt", "TEST_PG_URL not set") };
    let env = Env::new();
    let host = if cfg.host.as_deref() == Some("localhost") { "127.0.0.1".to_owned() } else { cfg.host.clone().unwrap() };
    let (port, log) = proxy(format!("{host}:{}", cfg.port.unwrap()), Duration::ZERO).await;
    let near = env.tab(&env.add(cfg.clone(), pw.clone()).await).await;
    let tab = env.tab(&env.add(through(cfg, port), pw).await).await;
    let t = format!("n1153s1_{}", short());
    near.ok(&format!("CREATE TABLE {t} (id int PRIMARY KEY, v int)")).await;
    near.ok(&format!("INSERT INTO {t} SELECT g, g FROM generate_series(1, 5) g")).await;
    let run = async |sql: String| {
        log.reset();
        execute_with(&env.state, &tab.sid, sql.clone(), None, None, true, None, Choice::Auto).await.unwrap_or_else(|e| panic!("{sql}: {e}"));
        let sent: Vec<String> = log.sent.lock().unwrap().iter().flat_map(|b| said(DbKind::Postgres, b)).collect();
        sent
    };
    // Opens the user's transaction.
    run(format!("INSERT INTO {t} VALUES (100, 0)")).await;
    for sql in [format!("SELECT v FROM {t} WHERE id = 2"), "SHOW search_path".into()] {
        let sent = run(sql.clone()).await;
        assert!(!sent.iter().any(|s| s.contains("SAVEPOINT")), "{sql}: {sent:#?}");
    }
    let sent = run(format!("UPDATE {t} SET v = 9 WHERE id = 3")).await;
    assert!(sent.iter().any(|s| s.starts_with("SAVEPOINT dbc_backup_plan")), "{sent:#?}");
    let sent = run("COMMIT".into()).await;
    assert!(!sent.iter().any(|s| s.contains("SAVEPOINT")), "COMMIT: {sent:#?}");
    near.ok(&format!("DROP TABLE {t}")).await;
}

/// A port on 127.0.0.1 only that leads to `to`, counting the TCP connections it accepts.
async fn counting(to: String) -> (u16, Arc<AtomicU64>) {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    let n = Arc::new(AtomicU64::new(0));
    let seen = n.clone();
    tokio::spawn(async move {
        while let Ok((mut client, _)) = l.accept().await {
            seen.fetch_add(1, Ordering::SeqCst);
            let to = to.clone();
            tokio::spawn(async move {
                if let Ok(mut server) = tokio::net::TcpStream::connect(&to).await {
                    let _ = tokio::io::copy_bidirectional(&mut client, &mut server).await;
                }
            });
        }
    });
    (port, n)
}

/// Through `localhost` (`::1` and `127.0.0.1`, only the second
/// listening) each connection is one TCP connection to the server, as through `127.0.0.1`: no
/// trial connection dropped on the way, which MySQL counts as an aborted connect. Nor slower.
#[tokio::test(flavor = "multi_thread")]
async fn one_tcp_connection_each_through_localhost() {
    for kind in [DbKind::Mysql, DbKind::Postgres] {
        let src = if kind == DbKind::Postgres { pg_from_env() } else { mysql_from_env() };
        let Some((cfg, pw)) = src else {
            skipped("s3_count", &format!("no {kind:?} server in the environment"));
            continue;
        };
        let host = if cfg.host.as_deref() == Some("localhost") { "127.0.0.1".to_owned() } else { cfg.host.clone().unwrap() };
        let (port, accepted) = counting(format!("{host}:{}", cfg.port.unwrap())).await;
        let env = Env::new();
        let mut per = Vec::new();
        for name in ["127.0.0.1", "localhost"] {
            let id = env.add(ConnectionConfig { host: Some(name.into()), ..through(cfg.clone(), port) }, pw.clone()).await;
            let before = accepted.load(Ordering::SeqCst);
            let t = Instant::now();
            for _ in 0..5 {
                let tab = env.tab(&id).await;
                tab.ok("SELECT 1").await;
                env.state.close_session(&tab.sid).await.unwrap();
            }
            per.push((name, accepted.load(Ordering::SeqCst) - before, t.elapsed()));
        }
        assert_eq!(per[0].1, per[1].1, "{kind:?}: TCP connections for 5 sessions {per:?}");
        assert!(per[1].2 < per[0].2 * 2 + Duration::from_millis(500), "{kind:?}: {per:?}");
    }
}

/// Listens on `at` (port 0: any), leads to `to` with each reply `late`, and counts the
/// connections on which the client said something (a login, for MySQL). `None`: taken.
async fn logins_at(at: std::net::SocketAddr, to: String, late: Duration) -> Option<(u16, Arc<AtomicU64>)> {
    let l = tokio::net::TcpListener::bind(at).await.ok()?;
    let port = l.local_addr().unwrap().port();
    let n = Arc::new(AtomicU64::new(0));
    let seen = n.clone();
    tokio::spawn(async move {
        while let Ok((client, _)) = l.accept().await {
            let (to, seen) = (to.clone(), seen.clone());
            tokio::spawn(async move {
                let Ok(server) = tokio::net::TcpStream::connect(&to).await else { return };
                let (mut cr, mut cw) = client.into_split();
                let (mut sr, mut sw) = server.into_split();
                let up = async move {
                    let mut b = vec![0u8; 65536];
                    let mut first = true;
                    while let Ok(k @ 1..) = cr.read(&mut b).await {
                        if std::mem::take(&mut first) {
                            seen.fetch_add(1, Ordering::SeqCst);
                        }
                        if sw.write_all(&b[..k]).await.is_err() {
                            break;
                        }
                    }
                    let _ = sw.shutdown().await;
                };
                let down = async move {
                    let mut b = vec![0u8; 65536];
                    while let Ok(k @ 1..) = sr.read(&mut b).await {
                        tokio::time::sleep(late).await;
                        if cw.write_all(&b[..k]).await.is_err() {
                            break;
                        }
                    }
                    let _ = cw.shutdown().await;
                };
                tokio::join!(up, down);
            });
        }
    });
    Some((port, n))
}

/// Third Windows recheck 2: through `localhost`, a login that takes long on 127.0.0.1 is waited
/// for; `::1` is tried only after 127.0.0.1 refused, so the password goes to one address only.
#[tokio::test(flavor = "multi_thread")]
async fn a_slow_login_on_127_0_0_1_is_the_only_one() {
    let Some((cfg, pw)) = mysql_from_env() else { return skipped("recheck2", "TEST_MYSQL_URL not set") };
    let host = if cfg.host.as_deref() == Some("localhost") { "127.0.0.1".to_owned() } else { cfg.host.clone().unwrap() };
    let to = format!("{host}:{}", cfg.port.unwrap());
    let mut both = None;
    for _ in 0..50 {
        let Some((port, v4)) = logins_at("127.0.0.1:0".parse().unwrap(), to.clone(), Duration::from_millis(150)).await else { continue };
        if let Some((_, v6)) = logins_at(format!("[::1]:{port}").parse().unwrap(), to.clone(), Duration::ZERO).await {
            both = Some((port, v4, v6));
            break;
        }
    }
    let Some((port, v4, v6)) = both else { return skipped("recheck2", "no IPv6 loopback here") };
    let env = Env::new();
    for (password, ok) in [(pw.clone(), true), (Some("recheck2-not-it".to_owned()), false)] {
        let (b4, b6) = (v4.load(Ordering::SeqCst), v6.load(Ordering::SeqCst));
        let id = env.add(ConnectionConfig { host: Some("localhost".into()), ..through(cfg.clone(), port) }, password).await;
        let r = env.state.open_session(&id, None).await;
        assert_eq!(r.is_ok(), ok, "{:?}", r.as_ref().err());
        if let Ok(sid) = r {
            env.state.close_session(&sid).await.unwrap();
        }
        tokio::time::sleep(Duration::from_millis(600)).await;
        assert_eq!((v4.load(Ordering::SeqCst) - b4, v6.load(Ordering::SeqCst) - b6), (1, 0), "logins on 127.0.0.1 and ::1, password ok {ok}");
    }
}

/// Third Windows recheck, "later" 2: in the user's own transaction a change that won't be backed
/// up (the user chose to skip it, or backups are off for the connection) gets no savepoint.
#[tokio::test(flavor = "multi_thread")]
async fn no_savepoint_for_a_change_without_backup() {
    use db_client_lib::commands::query::execute_with;
    let Some((cfg, pw)) = pg_from_env() else { return skipped("recheck_sp", "TEST_PG_URL not set") };
    let env = Env::new();
    let host = if cfg.host.as_deref() == Some("localhost") { "127.0.0.1".to_owned() } else { cfg.host.clone().unwrap() };
    let (port, log) = proxy(format!("{host}:{}", cfg.port.unwrap()), Duration::ZERO).await;
    let near = env.tab(&env.add(cfg.clone(), pw.clone()).await).await;
    let id = env.add(through(cfg, port), pw).await;
    let tab = env.tab(&id).await;
    let t = format!("n1153sp_{}", short());
    near.ok(&format!("CREATE TABLE {t} (id int PRIMARY KEY, v int)")).await;
    near.ok(&format!("INSERT INTO {t} SELECT g, g FROM generate_series(1, 5) g")).await;
    let run = async |sql: String, choice: Choice| {
        log.reset();
        execute_with(&env.state, &tab.sid, sql.clone(), None, None, true, None, choice).await.unwrap_or_else(|e| panic!("{sql}: {e}"));
        let sent: Vec<String> = log.sent.lock().unwrap().iter().flat_map(|b| said(DbKind::Postgres, b)).collect();
        sent
    };
    run(format!("INSERT INTO {t} VALUES (100, 0)"), Choice::Skip).await;
    let sent = run(format!("UPDATE {t} SET v = 7 WHERE id = 1"), Choice::Skip).await;
    assert!(!sent.iter().any(|s| s.contains("SAVEPOINT")), "skipped: {sent:#?}");
    let mut p = env.state.backups.policy.get(&id);
    p.before_change = false;
    env.state.backups.policy.set(&id, p).unwrap();
    let sent = run(format!("UPDATE {t} SET v = 8 WHERE id = 2"), Choice::Auto).await;
    assert!(!sent.iter().any(|s| s.contains("SAVEPOINT")), "backups off: {sent:#?}");
    run("ROLLBACK".into(), Choice::Auto).await;
    near.ok(&format!("DROP TABLE {t}")).await;
}
