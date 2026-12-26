//! 1.17.0: the app taken back to 1.16.0 after a restore was stopped in the middle of a swap
//! (MariaDB and MySQL 5.7 swap in two steps). 1.16.0 must leave the user's table alone, and
//! 1.17.0, opened again, puts it back or finishes the restore.
//!
//! Driven by `scripts/downgrade-1.16.0.sh`, which runs the real 1.16.0 app (from its dmg, with a
//! temporary home) between [`dg_prepare`] and [`dg_verify`]; ignored otherwise. Each case has
//! its own database `v117_dg_…` and a user `v117dg_…` without a password (1.16.0 then needs no
//! password, so no keychain), both dropped by `dg_verify` (or by `dg_prepare` when it fails).
//!
//! Environment: `DBC_DG_HOME` (the temporary home), `DBC_DG_VAR` (the root URL's variable:
//! `TEST_MARIADB_URL`, `TEST_MYSQL57_URL`, `TEST_MYSQL_ROOT_URL`), `DBC_DG_AT` (the swap step
//! where the app is killed), `DBC_DG_CONTROL=1` (the records put where 1.16.0 reads them, as
//! before this change: shows 1.16.0 then drops the user's table).

mod backup_common;

use std::path::PathBuf;

use backup_common::{config, kill_now, short, Env, Tab};
use db_client_lib::backup::before::Choice;
use db_client_lib::backup::policy::ConnPolicy;
use db_client_lib::backup::restore::{clean_leftovers, set_swap_hook, unfinished, Method};
use db_client_lib::commands::backup::backup_restore_in;
use db_client_lib::drivers::DbKind;
use mysql_async::prelude::Queryable;
use serde_json::{json, Value};

/// A table of the kind a restore makes, in no record but the one added for it: 1.16.0 dropping it
/// shows its cleanup ran (on this connection, with these records).
const DECOY: &str = "__dbc_restore_dddddddddd";

struct Case {
    home: PathBuf,
    var: String,
    at: String,
    control: bool,
}

fn case() -> Case {
    let get = |k: &str| std::env::var(k).unwrap_or_else(|_| panic!("{k} not set (run scripts/downgrade-1.16.0.sh)"));
    Case {
        home: PathBuf::from(get("DBC_DG_HOME")),
        var: get("DBC_DG_VAR"),
        at: get("DBC_DG_AT"),
        control: std::env::var("DBC_DG_CONTROL").is_ok_and(|v| v == "1"),
    }
}

impl Case {
    /// The data folder the release app uses under this home.
    fn data(&self) -> PathBuf {
        self.home.join("Library").join("Application Support").join("dev.dbclient.desktop")
    }

    fn meta_path(&self) -> PathBuf {
        self.home.join("dg.json")
    }

    fn own(&self, conn_id: &str, what: &str) -> PathBuf {
        self.data().join("backups").join("own").join(format!("{conn_id}.{what}.json"))
    }

    fn url(&self) -> String {
        std::env::var(&self.var).ok().filter(|u| !u.is_empty()).unwrap_or_else(|| panic!("{} not set", self.var))
    }

    async fn root(&self) -> mysql_async::Conn {
        mysql_async::Conn::new(mysql_async::Opts::from_url(&self.url()).unwrap()).await.unwrap()
    }

    /// Drops the case's database and user (also when they were never made).
    async fn drop_all(&self, db: &str, user: &str) {
        let mut c = self.root().await;
        let _ = c.query_drop(format!("DROP DATABASE IF EXISTS `{db}`")).await;
        let _ = c.query_drop(format!("DROP USER IF EXISTS '{user}'@'%'")).await;
        let _ = c.disconnect().await;
    }
}

fn read_json(p: &std::path::Path) -> Vec<Value> {
    std::fs::read(p).map(|b| serde_json::from_slice(&b).unwrap()).unwrap_or_default()
}

fn sha1_of(p: &std::path::Path) -> String {
    use sha1::Digest;
    match std::fs::read(p) {
        Ok(b) => sha1::Sha1::digest(&b).iter().map(|x| format!("{x:02x}")).collect(),
        Err(_) => "missing".into(),
    }
}

async fn rows(t: &Tab<'_>, table: &str) -> Vec<Vec<String>> {
    t.rows(&format!("SELECT id, v FROM `{table}` ORDER BY id")).await
}

async fn columns(t: &Tab<'_>, table: &str) -> Vec<String> {
    t.rows(&format!("SELECT COLUMN_NAME FROM information_schema.COLUMNS WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = '{table}' ORDER BY ORDINAL_POSITION")).await.into_iter().map(|r| r[0].clone()).collect()
}

async fn tables(t: &Tab<'_>) -> Vec<String> {
    t.rows("SELECT TABLE_NAME FROM information_schema.TABLES WHERE TABLE_SCHEMA = DATABASE() ORDER BY 1").await.into_iter().map(|r| r[0].clone()).collect()
}

fn strings(v: &[[&str; 2]]) -> Vec<Vec<String>> {
    v.iter().map(|r| r.iter().map(|s| s.to_string()).collect()).collect()
}

/// `p` as the user had it before the restore.
fn users() -> Vec<Vec<String>> {
    strings(&[["1", "x"], ["2", "x"], ["3", "new"]])
}

/// `p` as the backup has it.
fn restored() -> Vec<Vec<String>> {
    strings(&[["1", "甲"], ["2", "b😀"], ["3", "new"]])
}

/// Whether the second rename was done at this step (then `p` is the restored table).
fn after_swap(at: &str) -> bool {
    matches!(at, "renamed" | "old_dropped")
}

/// Makes the case: database, user, connection, a backup and the table changed since; then a
/// child restores and is killed at `DBC_DG_AT`; then the decoy (and the control's move).
#[tokio::test]
#[ignore = "run by scripts/downgrade-1.16.0.sh"]
async fn dg_prepare() {
    use futures_util::FutureExt;
    let c = case();
    let tag = short();
    let (db, user) = (format!("v117_dg_{tag}"), format!("v117dg_{tag}"));
    let r = std::panic::AssertUnwindSafe(prepare(&c, &db, &user)).catch_unwind().await;
    if let Err(p) = r {
        c.drop_all(&db, &user).await;
        std::panic::resume_unwind(p);
    }
}

async fn prepare(c: &Case, db: &str, user: &str) {
    let o = mysql_async::Opts::from_url(&c.url()).unwrap();
    {
        let mut root = c.root().await;
        root.query_drop(format!("CREATE DATABASE `{db}` DEFAULT CHARSET utf8mb4")).await.unwrap();
        root.query_drop(format!("CREATE USER '{user}'@'%'")).await.unwrap();
        root.query_drop(format!("GRANT ALL ON `{db}`.* TO '{user}'@'%'")).await.unwrap();
        let _ = root.disconnect().await;
    }
    let env = Env::at(c.data());
    let mut cfg = config(DbKind::Mysql);
    cfg.name = format!("v117 downgrade {}", c.at);
    cfg.host = Some(o.ip_or_hostname().to_owned());
    cfg.port = Some(o.tcp_port());
    cfg.user = Some(user.to_owned());
    cfg.database = Some(db.to_owned());
    cfg.save_password = false;
    let id = env.add(cfg, None).await;
    // No snapshots: 1.16.0 would make one after its cleanup.
    env.state.backups.policy.set(&id, ConnPolicy { snapshot: false, ..ConnPolicy::default() }).unwrap();
    let t = env.tab(&id).await;
    t.ok("CREATE TABLE p (id INT PRIMARY KEY, v VARCHAR(20))").await;
    t.ok("INSERT INTO p VALUES (1, '甲'), (2, 'b😀')").await;
    t.run_backup("UPDATE p SET v = 'x'", Choice::Auto).await.unwrap();
    let e = env.last(&id);
    t.ok("ALTER TABLE p ADD COLUMN extra INT").await;
    t.ok("INSERT INTO p (id, v) VALUES (3, 'new')").await;
    let pv = env.preview(&env.request(&id, &e)).await;
    assert!(pv.tables.iter().any(|x| x.name == "p" && matches!(x.method, Method::Rebuild)), "{:?}", pv.tables);
    std::fs::write(c.meta_path(), json!({"db": db, "user": user, "conn": id, "entry": e.id}).to_string()).unwrap();
    drop(t);

    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["dg_child", "--exact", "--ignored", "--nocapture", "--test-threads=1"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .unwrap();
    assert!(!status.success() && !c.home.join("finished").exists(), "killed: {status:?}");

    // The decoy, recorded where 1.16.0 reads (with the place of the records the restore wrote).
    let (main, quiet) = (c.own(&id, "leftovers"), c.own(&id, "swaps"));
    let mut seen = read_json(&main);
    let mut hidden = read_json(&quiet);
    let origin = seen.iter().chain(&hidden).find_map(|l| l.get("origin").cloned()).expect("a record of the restore");
    {
        let mut root = c.root().await;
        root.query_drop(format!("CREATE TABLE `{db}`.`{DECOY}` (id INT)")).await.unwrap();
        let _ = root.disconnect().await;
    }
    seen.push(json!({"database": db, "table": DECOY, "origin": origin}));
    if c.control {
        seen.append(&mut hidden);
        std::fs::remove_file(&quiet).unwrap();
    }
    std::fs::write(&main, serde_json::to_vec(&seen).unwrap()).unwrap();
    let t = env.tab(&id).await;
    let names = |v: &[Value]| v.iter().map(|l| l["table"].as_str().unwrap_or_default().to_owned()).collect::<Vec<_>>();
    let meta = json!({
        "db": db, "user": user, "conn": id,
        "swaps_sha1": sha1_of(&quiet),
        "tables": tables(&t).await,
        "leftovers": names(&read_json(&main)),
        "swaps": names(&read_json(&quiet)),
    });
    eprintln!("prepared {} {}{}: {meta}", c.var, c.at, if c.control { " (control)" } else { "" });
    std::fs::write(c.meta_path(), meta.to_string()).unwrap();
    // The data folder stays for the app.
    std::mem::forget(t);
    std::mem::forget(env);
}

/// The restore of [`dg_prepare`], killed at `DBC_DG_AT` as a crash would end it.
#[tokio::test]
#[ignore = "run by scripts/downgrade-1.16.0.sh"]
async fn dg_child() {
    let c = case();
    let meta: Value = serde_json::from_slice(&std::fs::read(c.meta_path()).unwrap()).unwrap();
    let (id, entry) = (meta["conn"].as_str().unwrap(), meta["entry"].as_str().unwrap());
    let env = Env::at(c.data());
    let at = c.at.clone();
    set_swap_hook(Some(std::sync::Arc::new(move |here: &str| {
        if here == at {
            kill_now();
        }
    })));
    let e = env.state.backups.store.find(id, entry).unwrap();
    let r = backup_restore_in(&env.state, &env.request(id, &e)).await;
    std::fs::write(c.home.join("finished"), format!("{:?}", r.map(|_| ()).map_err(|e| e.message))).unwrap();
    std::mem::forget(env);
}

/// After 1.16.0 ran (and was quit): its cleanup ran, it touched neither the user's table nor the
/// hidden records; then this version's start puts everything right. Drops the case.
#[tokio::test]
#[ignore = "run by scripts/downgrade-1.16.0.sh"]
async fn dg_verify() {
    use futures_util::FutureExt;
    let c = case();
    let meta: Value = serde_json::from_slice(&std::fs::read(c.meta_path()).unwrap()).unwrap();
    let (db, user) = (meta["db"].as_str().unwrap().to_owned(), meta["user"].as_str().unwrap().to_owned());
    let r = std::panic::AssertUnwindSafe(verify(&c, &meta)).catch_unwind().await;
    c.drop_all(&db, &user).await;
    if let Err(p) = r {
        std::panic::resume_unwind(p);
    }
}

async fn verify(c: &Case, meta: &Value) {
    let id = meta["conn"].as_str().unwrap();
    let label = format!("{} {}{}", c.var, c.at, if c.control { " (control)" } else { "" });
    let env = Env::at(c.data());
    let t = env.tab(id).await;
    let after_116 = tables(&t).await;
    assert!(!after_116.iter().any(|n| n == DECOY), "{label}: 1.16.0 didn't run its cleanup (the decoy is there): {after_116:?}");
    let left = read_json(&c.own(id, "leftovers"));
    let old: Vec<&String> = after_116.iter().filter(|n| n.starts_with("__dbc_old_")).collect();
    let p_there = after_116.iter().any(|n| n == "p");
    if c.control {
        // Without the change: 1.16.0 took the old table for a finished swap and dropped it; the
        // user's rows are only in the backup made before the restore.
        assert!(c.at == "first_renamed" && !p_there && old.is_empty(), "{label}: {after_116:?}");
        eprintln!("{label}: 1.16.0 ran its cleanup (decoy dropped); tables now {after_116:?}: the user's table was dropped, as expected without the change");
        return;
    }
    assert_eq!(sha1_of(&c.own(id, "swaps")), meta["swaps_sha1"].as_str().unwrap(), "{label}: 1.16.0 changed swaps.json");
    // 1.16.0's own records are done with (it dropped what they name, or there was nothing).
    assert!(left.is_empty(), "{label}: {left:?}");
    // The user's rows, untouched: in `p`, or under the old name between the two renames, or
    // next to the restored `p` until the old table is dropped.
    match c.at.as_str() {
        "locked" | "two_steps_recorded" => {
            assert_eq!((rows(&t, "p").await, columns(&t, "p").await), (users(), vec!["id".into(), "v".into(), "extra".into()]), "{label}");
        }
        "first_renamed" => {
            assert!(!p_there && old.len() == 1, "{label}: {after_116:?}");
            assert_eq!((rows(&t, old[0]).await, columns(&t, old[0]).await), (users(), vec!["id".into(), "v".into(), "extra".into()]), "{label}");
        }
        // MySQL 8.0.13+ swaps in one RENAME: the swap was done, and 1.16.0 finishes it as it
        // always did (drops the old table; the user's rows are in the backup made before).
        "renamed" if c.var == "TEST_MYSQL_ROOT_URL" => {
            assert_eq!(rows(&t, "p").await, restored(), "{label}");
            assert!(old.is_empty(), "{label}: {after_116:?}");
        }
        "renamed" => {
            assert_eq!(rows(&t, "p").await, restored(), "{label}");
            assert!(old.len() == 1, "{label}: {after_116:?}");
            assert_eq!(rows(&t, old[0]).await, users(), "{label}");
        }
        "old_dropped" => assert_eq!(rows(&t, "p").await, restored(), "{label}"),
        other => panic!("unknown step {other}"),
    }
    // 1.17.0 opened again.
    clean_leftovers(&env.state).await;
    if c.at == "renamed" && c.var != "TEST_MYSQL_ROOT_URL" {
        // Two steps, killed after the second rename and before it was written down: can't be
        // told from another table taking the name once the restored copy was dropped, so the old
        // table is kept and said; the user drops it, checks again.
        let old = tables(&t).await.into_iter().find(|n| n.starts_with("__dbc_old_")).expect("kept");
        assert_eq!(rows(&t, &old).await, users(), "{label}");
        let said: Vec<String> = unfinished(&env.state, id).await.iter().flat_map(|x| x.problems.iter().map(|p| p.what.clone())).collect();
        assert_eq!(said, ["nameTaken", "tempGone"], "{label}");
        t.ok(&format!("DROP TABLE `{old}`")).await;
        assert!(db_client_lib::backup::restore::retry_leftovers(&env.state, id).await.unwrap().is_empty(), "{label}");
    }
    let after_117 = tables(&t).await;
    let want = if after_swap(&c.at) { (restored(), vec!["id".to_string(), "v".into()]) } else { (users(), vec!["id".to_string(), "v".into(), "extra".into()]) };
    assert_eq!((rows(&t, "p").await, columns(&t, "p").await), want, "{label}");
    assert_eq!(after_117, ["p"], "{label}");
    assert!(unfinished(&env.state, id).await.is_empty(), "{label}");
    assert!(read_json(&c.own(id, "leftovers")).is_empty() && read_json(&c.own(id, "swaps")).is_empty(), "{label}");
    eprintln!("{label}: after 1.16.0 {after_116:?}, swaps.json unchanged; after 1.17.0 {after_117:?}, p = {:?}", rows(&t, "p").await);
}
