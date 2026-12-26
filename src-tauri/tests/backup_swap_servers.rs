//! 1.17.0: restoring a table whose structure changed since swaps in a rebuilt copy. MySQL 8.0.13+
//! renames both under LOCK TABLES in one RENAME TABLE; MariaDB and MySQL 5.7 refuse that (1192,
//! "active locked tables or an active transaction"), where 1.16.0 failed. They now rename in two
//! ALTER TABLE … RENAME, the lock held. Shown here on each server whose root URL is set
//! (`TEST_MARIADB_URL`, `TEST_MYSQL57_URL`, `TEST_MYSQL_ROOT_URL`; databases `v117_…`, dropped):
//!
//! - the restore works, and its result says which way the table was swapped;
//! - the second rename failing puts the table back under its name, and the error says so;
//! - the app stopped at any step: 1.16.0 (taken back) leaves the tables alone, and the next start
//!   puts the table back or finishes the restore;
//! - another session writing the table at that moment either fails or waits; what it was told
//!   was written is in the table afterwards (nothing goes into the old table that is dropped).

mod backup_common;

use std::sync::{Arc, Mutex};

use backup_common::{kill_now, own_db_on, Env, Tab};
use db_client_lib::backup::before::Choice;
use db_client_lib::backup::restore::{clean_leftovers, retry_leftovers, set_swap_fail, set_swap_hook, unfinished, Method, Request};
use db_client_lib::commands::backup::backup_restore_in;

const SERVERS: [&str; 3] = ["TEST_MARIADB_URL", "TEST_MYSQL57_URL", "TEST_MYSQL_ROOT_URL"];

/// The swap hooks are the process's: one test at a time.
static ONE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// MariaDB and MySQL 5.7 take the two-step way.
fn two_steps(var: &str) -> bool {
    var != "TEST_MYSQL_ROOT_URL"
}

async fn rows(t: &Tab<'_>) -> Vec<Vec<String>> {
    t.rows("SELECT id, v FROM p ORDER BY id").await
}

async fn columns(t: &Tab<'_>) -> Vec<Vec<String>> {
    t.rows("SELECT COLUMN_NAME FROM information_schema.COLUMNS WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = 'p' ORDER BY ORDINAL_POSITION").await
}

/// Tables other than `p` and `log` (what a swap may leave: `__dbc_old_…`, `__dbc_restore_…`).
async fn others(t: &Tab<'_>) -> Vec<Vec<String>> {
    t.rows("SELECT TABLE_NAME FROM information_schema.TABLES WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME NOT IN ('p', 'log') ORDER BY 1").await
}

/// `p` backed up, then changed rows, a column more and a new row: a restore swaps it. Returns
/// the backup's id.
async fn prepare(env: &Env, id: &str) -> String {
    let t = env.tab(id).await;
    t.ok("CREATE TABLE p (id INT PRIMARY KEY, v VARCHAR(20))").await;
    t.ok("INSERT INTO p VALUES (1, '甲'), (2, 'b😀')").await;
    t.run_backup("UPDATE p SET v = 'x'", Choice::Auto).await.unwrap();
    let e = env.last(id);
    t.ok("ALTER TABLE p ADD COLUMN extra INT").await;
    t.ok("INSERT INTO p (id, v) VALUES (3, 'new')").await;
    let p = env.preview(&env.request(id, &e)).await;
    assert_eq!(p.refused, None);
    let m = p.tables.iter().find(|x| x.name == "p").map(|x| x.method);
    assert!(matches!(m, Some(Method::Rebuild)), "{m:?}");
    e.id
}

/// What `p` looks like before the restore (after `prepare`).
fn unchanged() -> Vec<Vec<String>> {
    [["1", "x"], ["2", "x"], ["3", "new"]].iter().map(|r| r.iter().map(|s| s.to_string()).collect()).collect()
}

#[tokio::test]
async fn restores_a_changed_structure_on_every_server() {
    let _one = ONE.lock().await;
    for var in SERVERS {
        own_db_on(var, "swap_alter", async |env, id, _| {
            let entry = prepare(env, id).await;
            let e = env.state.backups.store.find(id, &entry).unwrap();
            let out = env.restore(&env.request(id, &e)).await;
            let t = env.tab(id).await;
            assert!(out.tables.iter().all(|d| d.lost.is_empty()), "{var}: {out:?}");
            assert_eq!(rows(&t).await, [["1", "甲"], ["2", "b😀"], ["3", "new"]], "{var}");
            assert_eq!(columns(&t).await, [["id"], ["v"]], "{var}");
            assert!(others(&t).await.is_empty(), "{var}");
            // The result says how it was swapped: MySQL 8.4 in one rename (no notice).
            let notices: Vec<&str> = out.tables.iter().flat_map(|d| d.notices.iter().map(|n| n.code)).collect();
            assert_eq!(notices, if two_steps(var) { vec!["swapTwoSteps"] } else { vec![] }, "{var}");
        })
        .await;
    }
}

async fn count(t: &Tab<'_>, table: &str) -> u64 {
    t.rows(&format!("SELECT COUNT(*) FROM {table}")).await[0][0].parse().unwrap()
}

/// What a restore says it put back, against the rows really there afterwards: a dropped table
/// made again (and the same restored as a new table), a table swapped back to its old structure,
/// one with a row added since (carried over into the swapped-in copy), and the undo of that
/// swap. Up to 2.0.0 the first three said 0 rows on MySQL and MariaDB.
#[tokio::test]
async fn a_restore_counts_the_rows_it_puts_back() {
    let _one = ONE.lock().await;
    for var in SERVERS {
        own_db_on(var, "swap_counts", async |env, id, _| {
            let t = env.tab(id).await;
            // A dropped table of 50 rows.
            t.ok("CREATE TABLE gone (id INT PRIMARY KEY, v VARCHAR(10))").await;
            let values: Vec<String> = (1..=50).map(|i| format!("({i}, 'v{i}')")).collect();
            t.ok(&format!("INSERT INTO gone VALUES {}", values.join(", "))).await;
            t.run_backup("DROP TABLE gone", Choice::Auto).await.unwrap();
            let dropped = env.last(id);
            let out = env.restore(&Request { as_new: true, ..env.request(id, &dropped) }).await;
            let d = &out.tables[0];
            let name = d.new_name.clone().expect("a new table");
            assert_eq!((d.method, d.inserted), (Method::NewTable, 50), "{var}: {d:?}");
            assert_eq!(count(&t, &format!("`{name}`")).await, 50, "{var}");
            let out = env.restore(&env.request(id, &dropped)).await;
            let d = &out.tables[0];
            assert_eq!((d.method, d.updated, d.inserted, d.deleted), (Method::Create, 0, 50, 0), "{var}: {d:?}");
            assert_eq!(count(&t, "gone").await, 50, "{var}");
            // A column added since: swapped back, the backup's 3 rows.
            t.ok("CREATE TABLE q (id INT PRIMARY KEY, v VARCHAR(10))").await;
            t.ok("INSERT INTO q VALUES (1, 'a'), (2, 'b'), (3, 'c')").await;
            t.run_backup("UPDATE q SET v = 'x'", Choice::Auto).await.unwrap();
            let changed = env.last(id);
            t.ok("ALTER TABLE q ADD COLUMN extra INT").await;
            let out = env.restore(&env.request(id, &changed)).await;
            let d = &out.tables[0];
            assert_eq!((d.method, d.updated, d.inserted, d.deleted), (Method::Rebuild, 0, 3, 0), "{var}: {d:?}");
            assert_eq!(count(&t, "q").await, 3, "{var}");
            // A column and a row added since: the backup's 2 rows and the new one carried over.
            let entry = prepare(env, id).await;
            let e = env.state.backups.store.find(id, &entry).unwrap();
            let out = env.restore(&env.request(id, &e)).await;
            let d = &out.tables[0];
            assert_eq!((d.method, d.updated, d.inserted, d.deleted), (Method::Rebuild, 0, 3, 0), "{var}: {d:?}");
            assert_eq!(count(&t, "p").await, 3, "{var}");
            assert_eq!(rows(&t).await, [["1", "甲"], ["2", "b😀"], ["3", "new"]], "{var}");
            // Undone: the table as it was before the restore (with the column), its 3 rows.
            let undone = env.undo(id, out.before_id.as_deref().expect("a backup before the restore")).await;
            let d = &undone.tables[0];
            assert_eq!((d.method, d.inserted), (Method::Rebuild, 3), "{var}: {d:?}");
            assert_eq!(count(&t, "p").await, 3, "{var}");
            assert_eq!(columns(&t).await, [["id"], ["v"], ["extra"]], "{var}");
        })
        .await;
    }
}

#[tokio::test]
async fn the_second_rename_failing_puts_the_table_back() {
    let _one = ONE.lock().await;
    for var in SERVERS.into_iter().filter(|v| two_steps(v)) {
        own_db_on(var, "swap_fail", async |env, id, _| {
            let entry = prepare(env, id).await;
            let e = env.state.backups.store.find(id, &entry).unwrap();
            set_swap_fail(Some("second_rename"));
            let r = backup_restore_in(&env.state, &env.request(id, &e)).await;
            set_swap_fail(None);
            let err = r.expect_err(var);
            assert_eq!(err.code.as_deref(), Some("BACKUP_SWAP_PUT_BACK"), "{var}: {err:?}");
            assert!(err.message.contains("原来的表已经改回原来的名字") || err.message.contains("has its name back"), "{var}: {}", err.message);
            let t = env.tab(id).await;
            // The table as it was: rows, the column added since; nothing of the swap left.
            assert_eq!(rows(&t).await, unchanged(), "{var}");
            assert_eq!(columns(&t).await, [["id"], ["v"], ["extra"]], "{var}");
            assert!(others(&t).await.is_empty(), "{var}: {:?}", others(&t).await);
            assert!(unfinished(&env.state, id).await.is_empty(), "{var}");
            // And it restores all the same afterwards.
            env.restore(&env.request(id, &e)).await;
            assert_eq!(rows(&t).await, [["1", "甲"], ["2", "b😀"], ["3", "new"]], "{var}");
        })
        .await;
    }
}

/// The child of [`stopped_at_each_step_old_versions_leave_it_and_the_next_start_finishes`]:
/// restores, and ends the process at once (as a crash would) at the swap step `DBC_V117_AT`.
#[tokio::test]
async fn v117_child_restore() {
    let Some(dir) = std::env::var_os("DBC_V117_DIR") else { return };
    let env = Env::at(std::path::PathBuf::from(dir));
    let id = std::fs::read_to_string(env.dir.join("conn_id")).unwrap();
    let entry = std::fs::read_to_string(env.dir.join("entry_id")).unwrap();
    let at = std::env::var("DBC_V117_AT").unwrap_or_else(|_| "first_renamed".into());
    if let Ok(pw) = std::env::var("DBC_V117_PW") {
        env.state.remember_password(&id, pw).await;
    }
    set_swap_hook(Some(Arc::new(move |here: &str| {
        if here == at {
            kill_now();
        }
    })));
    let e = env.state.backups.store.find(&id, &entry).unwrap();
    let r = backup_restore_in(&env.state, &env.request(&id, &e)).await;
    std::fs::write(env.dir.join("finished"), format!("{:?}", r.map(|_| ()).map_err(|e| e.message))).unwrap();
    std::mem::forget(env);
}

/// The steps of a swap, in order, and whether `p` is the restored table once it stopped there.
/// `two_steps_recorded` and `first_renamed` exist only on the two-step way.
const STEPS: [(&str, bool); 5] = [("locked", false), ("two_steps_recorded", false), ("first_renamed", false), ("renamed", true), ("old_dropped", true)];

/// The records a version that doesn't know `<conn>.swaps.json` (1.16.0) reads.
fn seen_by_1_16(env: &Env, id: &str) -> Vec<(String, String)> {
    let p = env.dir.join("backups").join("own").join(format!("{id}.leftovers.json"));
    let Ok(bytes) = std::fs::read(&p) else { return Vec::new() };
    let v: Vec<serde_json::Value> = serde_json::from_slice(&bytes).unwrap();
    v.iter().map(|l| (l["table"].as_str().unwrap_or_default().to_owned(), l["repair"].to_string())).collect()
}

fn swaps_file(env: &Env, id: &str) -> Vec<serde_json::Value> {
    let p = env.dir.join("backups").join("own").join(format!("{id}.swaps.json"));
    std::fs::read(&p).map(|b| serde_json::from_slice(&b).unwrap()).unwrap_or_default()
}

/// The app killed at each step of a swap. 1.16.0 (app taken back) must find nothing to do to a
/// table holding the user's rows: on the two-step way the records are where it doesn't look
/// from the first rename on (1.16.0 dropped `__dbc_old_…`, the user's table, there). The next
/// start of this version puts the table back (stopped before the second rename) or finishes the
/// restore (after it was written down; right after the second rename and before that, the old
/// table is kept and said). MySQL 8.0.13+ keeps one RENAME and the records
/// where they were.
#[tokio::test]
async fn stopped_at_each_step_old_versions_leave_it_and_the_next_start_finishes() {
    let _one = ONE.lock().await;
    for var in SERVERS {
        let pw = mysql_async::Opts::from_url(&std::env::var(var).unwrap_or_default()).ok().and_then(|o| o.pass().map(str::to_owned));
        let steps: Vec<(&str, bool)> = STEPS.into_iter().filter(|(s, _)| two_steps(var) || matches!(*s, "locked" | "renamed")).collect();
        for (at, restored) in steps {
            own_db_on(var, "swap_crash", async |env, id, _| {
                let entry = prepare(env, id).await;
                std::fs::write(env.dir.join("conn_id"), id).unwrap();
                std::fs::write(env.dir.join("entry_id"), &entry).unwrap();
                let mut cmd = std::process::Command::new(std::env::current_exe().unwrap());
                cmd.args(["v117_child_restore", "--exact", "--nocapture", "--test-threads=1"]).env("DBC_V117_DIR", &env.dir).env("DBC_V117_AT", at);
                if let Some(p) = &pw {
                    cmd.env("DBC_V117_PW", p);
                }
                let status = cmd.stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).status().unwrap();
                assert!(!status.success() && !env.dir.join("finished").exists(), "{var} {at}: killed: {status:?}");
                let t = env.tab(id).await;
                let tables = others(&t).await.into_iter().map(|r| r[0].clone()).collect::<Vec<_>>();
                let p_there = t.rows("SELECT COUNT(*) FROM information_schema.TABLES WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = 'p'").await == [["1"]];
                assert_eq!(p_there, at != "first_renamed", "{var} {at}: {tables:?}");
                // What 1.16.0 would act on. Two steps: no table that is there, but the
                // intermediate one before anything was renamed (1.16.0 drops it; `p` is as it
                // was). One RENAME: `p` is always there, so an old table there is a finished
                // swap (1.16.0 finishes it, as before).
                let seen = seen_by_1_16(env, id);
                for (name, repair) in &seen {
                    let there = tables.contains(name);
                    let ok = match two_steps(var) {
                        true => !there || (at == "locked" && name.starts_with("__dbc_restore_")),
                        false => p_there,
                    };
                    assert!(ok, "{var} {at}: 1.16.0 sees {name} {repair}; tables {tables:?}");
                }
                let quiet = swaps_file(env, id);
                match (two_steps(var), at) {
                    (true, "locked") | (false, _) => assert!(quiet.is_empty(), "{var} {at}: {quiet:?}"),
                    _ => {
                        assert!(!quiet.is_empty(), "{var} {at}");
                        assert!(seen.iter().all(|(n, _)| !quiet.iter().any(|q| q["table"] == n.as_str())), "{var} {at}: {seen:?} {quiet:?}");
                    }
                }
                eprintln!("{var} {at}: tables {tables:?}; 1.16.0 reads {:?}; swaps.json {}", seen.iter().map(|(n, _)| n).collect::<Vec<_>>(), quiet.len());
                // The next start.
                clean_leftovers(&env.state).await;
                if two_steps(var) && at == "renamed" {
                    // Killed after the second rename, before it was written down: can't be told
                    // from another table taking the name once the restored copy was dropped, so
                    // the old table is kept and said; the user drops it.
                    assert_eq!(rows(&t).await, [["1", "甲"], ["2", "b😀"], ["3", "new"]], "{var} {at}");
                    let old = others(&t).await.into_iter().map(|r| r[0].clone()).find(|n| n.starts_with("__dbc_old_")).expect("kept");
                    assert_eq!(t.rows(&format!("SELECT id, v FROM `{old}` ORDER BY id")).await, unchanged(), "{var} {at}");
                    let said: Vec<String> = unfinished(&env.state, id).await.iter().flat_map(|x| x.problems.iter().map(|p| p.what.clone())).collect();
                    assert_eq!(said, ["nameTaken", "tempGone"], "{var} {at}");
                    t.ok(&format!("DROP TABLE `{old}`")).await;
                    assert!(retry_leftovers(&env.state, id).await.unwrap().is_empty(), "{var} {at}");
                } else if restored {
                    assert_eq!(rows(&t).await, [["1", "甲"], ["2", "b😀"], ["3", "new"]], "{var} {at}");
                    assert_eq!(columns(&t).await, [["id"], ["v"]], "{var} {at}");
                } else {
                    assert_eq!(rows(&t).await, unchanged(), "{var} {at}");
                    assert_eq!(columns(&t).await, [["id"], ["v"], ["extra"]], "{var} {at}");
                }
                assert!(others(&t).await.is_empty(), "{var} {at}: {:?}", others(&t).await);
                assert!(unfinished(&env.state, id).await.is_empty(), "{var} {at}");
                assert!(seen_by_1_16(env, id).is_empty() && swaps_file(env, id).is_empty(), "{var} {at}");
            })
            .await;
        }
    }
}

type Written = std::thread::JoinHandle<Result<(), String>>;

/// A statement of another session, on its own thread and runtime (the swap hook blocks the
/// restore's): `Ok` or the server's error code.
fn write_elsewhere(url: String, db: String, sql: String) -> Written {
    // Says nothing in any language: the thread needs no language scope.
    #[allow(clippy::disallowed_methods)]
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(async move {
            use mysql_async::prelude::Queryable;
            let opts = mysql_async::OptsBuilder::from_opts(mysql_async::Opts::from_url(&url).unwrap()).db_name(Some(db));
            let mut c = mysql_async::Conn::new(opts).await.map_err(|e| e.to_string())?;
            let r = c.query_drop(sql).await.map_err(|e| match e {
                mysql_async::Error::Server(s) => s.code.to_string(),
                e => e.to_string(),
            });
            let _ = c.disconnect().await;
            r
        })
    })
}

#[tokio::test]
async fn a_writer_at_the_swap_fails_or_waits_and_loses_nothing() {
    let _one = ONE.lock().await;
    for var in SERVERS {
        let url = std::env::var(var).unwrap_or_default();
        own_db_on(var, "swap_write", async |env, id, db| {
            let entry = prepare(env, id).await;
            let e = env.state.backups.store.find(id, &entry).unwrap();
            // One INSERT sent while the restore holds the lock, right before the renames: it waits
            // for the lock and goes on when the swap is over.
            let at_swap: Arc<Mutex<Option<Written>>> = Arc::default();
            let (u, d, slot) = (url.clone(), db.to_owned(), at_swap.clone());
            set_swap_hook(Some(Arc::new(move |at: &str| {
                if at == "locked" {
                    *slot.lock().unwrap() = Some(write_elsewhere(u.clone(), d.clone(), "INSERT INTO p (id, v) VALUES (100, 'at the swap')".into()));
                    std::thread::sleep(std::time::Duration::from_millis(700));
                }
            })));
            // And one writing all along, a row at a time.
            let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let along = {
                let (u, d, stop) = (url.clone(), db.to_owned(), stop.clone());
                // Only counts; no language scope needed.
                #[allow(clippy::disallowed_methods)]
                std::thread::spawn(move || {
                    let mut told = Vec::new();
                    let mut failed = Vec::new();
                    let mut n = 1000;
                    while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                        match write_elsewhere(u.clone(), d.clone(), format!("INSERT INTO p (id, v) VALUES ({n}, 'along')")).join().unwrap() {
                            Ok(()) => told.push(n),
                            Err(code) => failed.push((n, code)),
                        }
                        n += 1;
                    }
                    (told, failed)
                })
            };
            std::thread::sleep(std::time::Duration::from_millis(300));
            let r = backup_restore_in(&env.state, &env.request(id, &e)).await;
            set_swap_hook(None);
            std::thread::sleep(std::time::Duration::from_millis(300));
            stop.store(true, std::sync::atomic::Ordering::Relaxed);
            let (told, failed) = along.join().unwrap();
            r.unwrap_or_else(|x| panic!("{var}: {x:?}"));
            let t = env.tab(id).await;
            // Counted by the server: the writer may have put in more rows than a result gives
            // by default (1000).
            let count = async |sql: String| -> usize { t.rows(&sql).await[0][0].parse().unwrap() };
            let at_100 = count("SELECT COUNT(*) FROM p WHERE id = 100".into()).await;
            // At the swap: written into the table that stays, or refused ("doesn't exist" between
            // the two renames, 1146), never into the old one.
            let at = at_swap.lock().unwrap().take().expect("sent at the swap").join().unwrap();
            match &at {
                Ok(()) => assert_eq!(at_100, 1, "{var}: told it was written, but it's gone"),
                Err(code) => {
                    assert!(two_steps(var) && code == "1146", "{var}: {code}");
                    assert_eq!(at_100, 0, "{var}");
                }
            }
            // All along: every row the writer was told is written is there.
            assert!(told.len() > 3, "{var}: {told:?} {failed:?}");
            let list = told.iter().map(i64::to_string).collect::<Vec<_>>().join(",");
            let kept = count(format!("SELECT COUNT(*) FROM p WHERE id IN ({list})")).await;
            assert_eq!(kept, told.len(), "{var}: {} written but gone", told.len() - kept);
            assert!(failed.iter().all(|(_, c)| c == "1146"), "{var}: {failed:?}");
            eprintln!("{var}: at the swap {at:?}; along {} written, {} refused ({failed:?})", told.len(), failed.len());
            assert!(others(&t).await.is_empty(), "{var}");
        })
        .await;
    }
}

/// MariaDB gives a JSON column a CHECK (json_valid(…)) named after the column; another table may
/// have a column of that name too. Restoring (in place and swapped) and undoing work, and the
/// constraints are what they were (1.16.0: "duplicate constraint name" on undo).
#[tokio::test]
async fn json_columns_restore_and_undo() {
    let _one = ONE.lock().await;
    for var in SERVERS {
        own_db_on(var, "swap_json", async |env, id, _| {
            let t = env.tab(id).await;
            // `n`'s own check is named `n` on MariaDB, in both tables, with different clauses.
            t.ok("CREATE TABLE j (id INT PRIMARY KEY, doc JSON, n INT CHECK (n > 0), m INT, CONSTRAINT m_pos CHECK (m > 0))").await;
            t.ok("CREATE TABLE j2 (id INT PRIMARY KEY, doc JSON, n INT CHECK (n < 10))").await;
            t.ok(r#"INSERT INTO j (id, doc, n) VALUES (1, '{"a": "甲"}', 1), (2, '[1, 2]', 2)"#).await;
            let checks = async |t: &Tab<'_>| {
                if var == "TEST_MYSQL57_URL" {
                    // Parsed and ignored there; no CHECK_CONSTRAINTS.
                    return t.rows("SELECT TABLE_NAME, CONSTRAINT_NAME FROM information_schema.TABLE_CONSTRAINTS WHERE TABLE_SCHEMA = DATABASE() AND CONSTRAINT_TYPE = 'CHECK' ORDER BY 1, 2").await;
                }
                t.rows("SELECT t.TABLE_NAME, t.CONSTRAINT_NAME, c.CHECK_CLAUSE FROM information_schema.TABLE_CONSTRAINTS t NATURAL JOIN information_schema.CHECK_CONSTRAINTS c WHERE t.TABLE_SCHEMA = DATABASE() AND t.CONSTRAINT_TYPE = 'CHECK' ORDER BY 1, 2").await
            };
            let before = checks(&t).await;
            if var == "TEST_MARIADB_URL" {
                let j: Vec<_> = before.iter().filter(|r| r[0] == "j").map(|r| (r[1].as_str(), r[2].as_str())).collect();
                assert_eq!(j, [("doc", "json_valid(`doc`)"), ("m_pos", "`m` > 0"), ("n", "`n` > 0")]);
            }
            // In place.
            t.run_backup("UPDATE j SET n = 5", Choice::Auto).await.unwrap();
            let e = env.last(id);
            let o = env.restore(&env.request(id, &e)).await;
            assert_eq!(t.rows("SELECT id, n FROM j ORDER BY id").await, [["1", "1"], ["2", "2"]], "{var}");
            env.undo(id, o.before_id.as_deref().unwrap()).await;
            assert_eq!(t.rows("SELECT id, n FROM j ORDER BY id").await, [["1", "5"], ["2", "5"]], "{var}");
            assert_eq!(checks(&t).await, before, "{var}");
            // Swapped (the structure changed).
            t.ok("ALTER TABLE j ADD COLUMN extra INT").await;
            let o = env.restore(&env.request(id, &e)).await;
            assert_eq!(t.rows("SELECT id, n FROM j ORDER BY id").await, [["1", "1"], ["2", "2"]], "{var}");
            assert_eq!(checks(&t).await, before, "{var}");
            env.undo(id, o.before_id.as_deref().unwrap()).await;
            assert_eq!(t.rows("SELECT id, n, extra FROM j ORDER BY id").await, [["1", "5", "∅"], ["2", "5", "∅"]], "{var}");
            assert_eq!(checks(&t).await, before, "{var}");
            assert!(t.rows("SELECT 1 FROM j WHERE NOT JSON_VALID(doc)").await.is_empty(), "{var}");
            assert!(others(&t).await.iter().all(|r| r[0] == "j" || r[0] == "j2"), "{var}: {:?}", others(&t).await);
        })
        .await;
    }
}

/// The app killed at each step of a swap, then, before the next
/// start, a table of the same name created where the name was free (the user's program making its
/// tables at start, or a restore in 1.16.0 of a table that "went"), or created and dropped again.
/// The next start never drops a table holding the user's rows: stopped between the two renames
/// with the name taken, both tables stay, and so does the restored copy, said on the backups page,
/// at every start and check after, also once the restored copy is dropped by hand. Once the name
/// is free again, "check again" puts the user's table back.
#[tokio::test]
async fn stopped_at_each_step_then_the_name_is_taken() {
    let _one = ONE.lock().await;
    for var in SERVERS {
        let pw = mysql_async::Opts::from_url(&std::env::var(var).unwrap_or_default()).ok().and_then(|o| o.pass().map(str::to_owned));
        let steps: Vec<(&str, bool)> = STEPS.into_iter().filter(|(s, _)| two_steps(var) || matches!(*s, "locked" | "renamed")).collect();
        for (at, restored) in steps {
            for dropped_again in [false, true] {
                own_db_on(var, "swap_taken", async |env, id, _| {
                    let entry = prepare(env, id).await;
                    std::fs::write(env.dir.join("conn_id"), id).unwrap();
                    std::fs::write(env.dir.join("entry_id"), &entry).unwrap();
                    let mut cmd = std::process::Command::new(std::env::current_exe().unwrap());
                    cmd.args(["v117_child_restore", "--exact", "--nocapture", "--test-threads=1"]).env("DBC_V117_DIR", &env.dir).env("DBC_V117_AT", at);
                    if let Some(p) = &pw {
                        cmd.env("DBC_V117_PW", p);
                    }
                    let status = cmd.stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).status().unwrap();
                    assert!(!status.success() && !env.dir.join("finished").exists(), "{var} {at}: killed: {status:?}");
                    let t = env.tab(id).await;
                    let p_there = t.rows("SELECT COUNT(*) FROM information_schema.TABLES WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = 'p'").await == [["1"]];
                    // Someone else's table under the name, made only where it was free.
                    let made = !p_there;
                    t.ok("CREATE TABLE IF NOT EXISTS p (id INT PRIMARY KEY, v VARCHAR(20))").await;
                    if made {
                        t.ok("INSERT INTO p VALUES (100, 'theirs')").await;
                        if dropped_again {
                            t.ok("DROP TABLE p").await;
                        }
                    }
                    let before = others(&t).await.into_iter().map(|r| r[0].clone()).collect::<Vec<_>>();
                    let case = format!("{var} {at} made {made} dropped again {dropped_again}");
                    // The next start, and the one after.
                    clean_leftovers(&env.state).await;
                    clean_leftovers(&env.state).await;
                    if made && !dropped_again {
                        // Between the renames, the name taken: nothing dropped, nothing renamed.
                        assert_eq!(rows(&t).await, [["100", "theirs"]], "{case}");
                        let left = others(&t).await.into_iter().map(|r| r[0].clone()).collect::<Vec<_>>();
                        assert_eq!(left, before, "{case}");
                        let old = left.iter().find(|n| n.starts_with("__dbc_old_")).cloned().expect("the user's table");
                        let temp = left.iter().find(|n| n.starts_with("__dbc_restore_")).cloned().expect("the restored copy");
                        assert_eq!(t.rows(&format!("SELECT id, v FROM `{old}` ORDER BY id")).await, unchanged(), "{case}");
                        let u = unfinished(&env.state, id).await;
                        let what: Vec<(String, String)> = u.iter().flat_map(|x| x.problems.iter().map(|p| (p.what.clone(), p.name.clone()))).collect();
                        assert_eq!(what, [("nameTaken".to_owned(), old.clone()), ("keptTemp".to_owned(), temp.clone())], "{case}");
                        // The restored copy dropped by hand: still kept, and said.
                        t.ok(&format!("DROP TABLE `{temp}`")).await;
                        retry_leftovers(&env.state, id).await.unwrap();
                        clean_leftovers(&env.state).await;
                        assert_eq!(t.rows(&format!("SELECT id, v FROM `{old}` ORDER BY id")).await, unchanged(), "{case}");
                        assert_eq!(rows(&t).await, [["100", "theirs"]], "{case}");
                        let what: Vec<String> = unfinished(&env.state, id).await.iter().flat_map(|x| x.problems.iter().map(|p| p.what.clone())).collect();
                        assert_eq!(what, ["nameTaken", "tempGone"], "{case}");
                        // The name made free: "check again" puts the user's table back.
                        t.ok("DROP TABLE p").await;
                        let left = retry_leftovers(&env.state, id).await.unwrap();
                        assert!(left.is_empty(), "{case}: {left:?}");
                        assert_eq!(rows(&t).await, unchanged(), "{case}");
                        assert_eq!(columns(&t).await, [["id"], ["v"], ["extra"]], "{case}");
                    } else if at == "renamed" && two_steps(var) {
                        // Stopped after the second rename, before it was written down: the
                        // restored table has the name and its copy is gone,
                        // which can't be told from another table taking the name after the copy
                        // was dropped. The old table stays, and that is said.
                        assert_eq!(rows(&t).await, [["1", "甲"], ["2", "b😀"], ["3", "new"]], "{case}");
                        let old = others(&t).await.into_iter().map(|r| r[0].clone()).find(|n| n.starts_with("__dbc_old_")).expect("the user's table");
                        assert_eq!(t.rows(&format!("SELECT id, v FROM `{old}` ORDER BY id")).await, unchanged(), "{case}");
                        let u = unfinished(&env.state, id).await;
                        let what: Vec<(String, String)> = u.iter().flat_map(|x| x.problems.iter().map(|p| (p.what.clone(), p.name.clone()))).collect();
                        assert_eq!(what, [("nameTaken".to_owned(), old.clone()), ("tempGone".to_owned(), old.clone())], "{case}");
                        // The owner keeps the restored table: drops the old one, checks again.
                        t.ok(&format!("DROP TABLE `{old}`")).await;
                        let left = retry_leftovers(&env.state, id).await.unwrap();
                        assert!(left.is_empty(), "{case}: {left:?}");
                        assert_eq!(rows(&t).await, [["1", "甲"], ["2", "b😀"], ["3", "new"]], "{case}");
                    } else if restored {
                        assert_eq!(rows(&t).await, [["1", "甲"], ["2", "b😀"], ["3", "new"]], "{case}");
                        assert_eq!(columns(&t).await, [["id"], ["v"]], "{case}");
                    } else {
                        assert_eq!(rows(&t).await, unchanged(), "{case}");
                        assert_eq!(columns(&t).await, [["id"], ["v"], ["extra"]], "{case}");
                    }
                    assert!(others(&t).await.is_empty(), "{case}: {:?}", others(&t).await);
                    assert!(unfinished(&env.state, id).await.is_empty(), "{case}");
                    assert!(seen_by_1_16(env, id).is_empty() && swaps_file(env, id).is_empty(), "{case}");
                    eprintln!("{case}: ok");
                })
                .await;
            }
        }
    }
}

/// Killed between the two
/// renames; before the next start the user drops `__dbc_restore_…` (it looks like junk), and their
/// program makes the table again under its name. Whose the name is can't be told (the second
/// rename might have given it to the restored copy), so the table holding the user's rows is kept,
/// at this start and the next, and said; once the name is free, "check again" puts it back. When
/// the user renames the copy to the name by hand, the old table is kept as well:
/// one table too many, never one lost.
#[tokio::test]
async fn the_copy_dropped_then_the_name_taken_keeps_the_old_table() {
    let _one = ONE.lock().await;
    for var in SERVERS.into_iter().filter(|v| two_steps(v)) {
        let pw = mysql_async::Opts::from_url(&std::env::var(var).unwrap_or_default()).ok().and_then(|o| o.pass().map(str::to_owned));
        for what in ["drop-temp", "rename-temp"] {
            own_db_on(var, "swap_droptemp", async |env, id, _| {
                let entry = prepare(env, id).await;
                std::fs::write(env.dir.join("conn_id"), id).unwrap();
                std::fs::write(env.dir.join("entry_id"), &entry).unwrap();
                let mut cmd = std::process::Command::new(std::env::current_exe().unwrap());
                cmd.args(["v117_child_restore", "--exact", "--nocapture", "--test-threads=1"]).env("DBC_V117_DIR", &env.dir).env("DBC_V117_AT", "first_renamed");
                if let Some(p) = &pw {
                    cmd.env("DBC_V117_PW", p);
                }
                let status = cmd.stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).status().unwrap();
                assert!(!status.success(), "{var} {what}: killed");
                let t = env.tab(id).await;
                let names = others(&t).await.into_iter().map(|r| r[0].clone()).collect::<Vec<_>>();
                let old = names.iter().find(|n| n.starts_with("__dbc_old_")).cloned().expect("the user's table");
                let temp = names.iter().find(|n| n.starts_with("__dbc_restore_")).cloned().expect("the restored copy");
                if what == "drop-temp" {
                    t.ok(&format!("DROP TABLE `{temp}`")).await;
                    t.ok("CREATE TABLE p (id INT PRIMARY KEY, v VARCHAR(20))").await;
                    t.ok("INSERT INTO p VALUES (100, 'theirs')").await;
                } else {
                    t.ok(&format!("RENAME TABLE `{temp}` TO p")).await;
                }
                let case = format!("{var} {what}");
                for _ in 0..2 {
                    clean_leftovers(&env.state).await;
                    assert_eq!(t.rows(&format!("SELECT id, v FROM `{old}` ORDER BY id")).await, unchanged(), "{case}: the user's rows kept");
                    let u = unfinished(&env.state, id).await;
                    let said: Vec<(String, String)> = u.iter().flat_map(|x| x.problems.iter().map(|p| (p.what.clone(), p.name.clone()))).collect();
                    assert_eq!(said, [("nameTaken".to_owned(), old.clone()), ("tempGone".to_owned(), old.clone())], "{case}");
                }
                if what == "drop-temp" {
                    assert_eq!(rows(&t).await, [["100", "theirs"]], "{case}");
                    // The name made free: "check again" puts the user's table back.
                    t.ok("DROP TABLE p").await;
                    let left = retry_leftovers(&env.state, id).await.unwrap();
                    assert!(left.is_empty(), "{case}: {left:?}");
                    assert_eq!(rows(&t).await, unchanged(), "{case}");
                    assert_eq!(columns(&t).await, [["id"], ["v"], ["extra"]], "{case}");
                } else {
                    assert_eq!(rows(&t).await, [["1", "甲"], ["2", "b😀"], ["3", "new"]], "{case}");
                    // The restored one is wanted: the old one dropped by the user, checked again.
                    t.ok(&format!("DROP TABLE `{old}`")).await;
                    let left = retry_leftovers(&env.state, id).await.unwrap();
                    assert!(left.is_empty(), "{case}: {left:?}");
                }
                assert!(others(&t).await.is_empty(), "{case}: {:?}", others(&t).await);
                assert!(unfinished(&env.state, id).await.is_empty(), "{case}");
                assert!(seen_by_1_16(env, id).is_empty() && swaps_file(env, id).is_empty(), "{case}");
                eprintln!("{case}: the old table kept, said, then as the user chose");
            })
            .await;
        }
    }
}
