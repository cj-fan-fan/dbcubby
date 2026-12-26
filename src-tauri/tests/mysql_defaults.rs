//! Column defaults survive the table designer and the structure sync on MariaDB, MySQL 8 and 5.7
//! (1.15.2). MariaDB 10.2.7+ gives `COLUMN_DEFAULT` as SQL (`'Perth'`, the word `NULL` for no
//! default): read as the value it is, a comment changed in the designer left the quotes in the
//! default, or turned "no default" into the text NULL; a sync wrote the same.
//!
//! A backup restored as a new table, or a structure put back, builds from the same model: also
//! from a backup that 1.15.1 made on MariaDB, which holds the defaults as SQL.
//!
//! Runs on each server whose root URL is set: `TEST_MARIADB_URL`, `TEST_MYSQL_ROOT_URL`,
//! `TEST_MYSQL57_URL`. Databases `win_mdef_<random>_a` / `_b`, dropped at the end.

// Tests start their own tasks and threads, outside any agent call (no language scope to keep).
#![allow(clippy::disallowed_methods)]

mod backup_common;

use std::panic::AssertUnwindSafe;

use futures_util::FutureExt;

use backup_common::{config, Env, Tab};
use db_client_lib::backup::before::Choice;
use db_client_lib::commands::backup::backup_snapshot_now_in;
use db_client_lib::commands::design::{apply_in as design_apply, load_in, PlanRequest};
use db_client_lib::commands::schema_diff::{apply_in, compare_in, script_by_id, ApplyRequest, SchemaDiffs};
use db_client_lib::drivers::{DbKind, TableRef};
use db_client_lib::schema_diff::model::*;
use db_client_lib::store::config::ConnectionConfig;

/// A connection to the server of `var` (as root), to `database`.
fn config_from(var: &str, database: Option<&str>) -> Option<(ConnectionConfig, Option<String>)> {
    let url = std::env::var(var).ok().filter(|u| !u.is_empty())?;
    let (base, _) = url.split_once('?').unwrap_or((&url, ""));
    let opts = mysql_async::Opts::from_url(base).expect(var);
    let mut cfg = config(DbKind::Mysql);
    cfg.host = Some(opts.ip_or_hostname().to_owned());
    cfg.port = Some(opts.tcp_port());
    cfg.user = opts.user().map(str::to_owned);
    cfg.database = database.map(str::to_owned);
    Some((cfg, opts.pass().map(str::to_owned)))
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Server {
    MariaDb,
    Mysql8,
    Mysql57,
}

/// The columns with every kind of default, as `server` takes them.
fn columns(server: Server) -> Vec<String> {
    let mut c: Vec<&str> = vec![
        "id int PRIMARY KEY",
        "name varchar(20)",
        "city varchar(20) DEFAULT 'Perth'",
        "needed varchar(20) NOT NULL",
        "n int DEFAULT 5",
        "neg int DEFAULT -5",
        "price decimal(8,2) DEFAULT 1.50",
        "kind enum('a','b''c') DEFAULT 'b''c'",
        "made datetime DEFAULT CURRENT_TIMESTAMP ON UPDATE CURRENT_TIMESTAMP",
        "day datetime DEFAULT '2020-01-02 03:04:05'",
        "flags bit(3) DEFAULT b'101'",
        "blank varchar(5) DEFAULT ''",
        "word varchar(5) DEFAULT 'NULL'",
        r#"quoted varchar(30) DEFAULT 'it''s \\ "x"'"#,
        r"multi varchar(20) DEFAULT 'a\nb'",
        "said varchar(20) DEFAULT NULL",
        // Text that reads like SQL.
        "q2 varchar(30) DEFAULT '''x'''",
        "ct varchar(30) DEFAULT 'current_timestamp()'",
        "nw varchar(30) DEFAULT 'NOW()'",
        "uu varchar(30) DEFAULT 'uuid()'",
    ];
    match server {
        Server::MariaDb => c.extend([r#"doc json DEFAULT '{"a": 1}'"#, "uid char(36) DEFAULT uuid()"]),
        Server::Mysql8 => c.extend([r#"doc json DEFAULT ('{"a": 1}')"#, "uid char(36) DEFAULT (uuid())"]),
        Server::Mysql57 => {}
    }
    c.into_iter().map(str::to_owned).collect()
}

/// What `information_schema` says of the columns of `table`, comments aside.
async fn shape(t: &Tab<'_>, db: &str, table: &str) -> Vec<Vec<String>> {
    t.rows(&format!(
        "SELECT COLUMN_NAME, COLUMN_TYPE, IS_NULLABLE, COLUMN_DEFAULT, EXTRA FROM information_schema.COLUMNS \
         WHERE TABLE_SCHEMA = '{db}' AND TABLE_NAME = '{table}' ORDER BY ORDINAL_POSITION"
    ))
    .await
}

/// The values a row gets from the defaults (the ones that are the same each time).
async fn values(t: &Tab<'_>, db: &str, table: &str) -> Vec<Vec<String>> {
    let q = format!("`{db}`.`{table}`");
    t.ok(&format!("INSERT INTO {q} (id, needed) VALUES (1, 'x')")).await;
    let r = t.rows(&format!("SELECT name, city, n, neg, price, kind, day, flags + 0, blank, word, quoted, multi, said, q2, ct, nw, uu, made IS NOT NULL FROM {q}")).await;
    t.ok(&format!("DELETE FROM {q}")).await;
    r
}

fn want() -> Vec<Vec<String>> {
    let w = ["∅", "Perth", "5", "-5", "1.50", "b'c", "2020-01-02 03:04:05", "5", "", "NULL", r#"it's \ "x""#, "a\nb", "∅", "'x'", "current_timestamp()", "NOW()", "uuid()", "1"];
    vec![w.iter().map(|s| s.to_string()).collect()]
}

async fn on(var: &str, server: Server) {
    let p = format!("win_mdef_{}", backup_common::short());
    let (a, b) = (format!("{p}_a"), format!("{p}_b"));
    let (Some((cfg, pw)), Some((cfg_a, _))) = (config_from(var, None), config_from(var, Some(&a))) else {
        eprintln!("{var} not set; skipping");
        return;
    };
    let env = Env::new();
    let diffs = SchemaDiffs::default();
    let id = env.add(cfg, pw.clone()).await;
    let root = env.tab(&id).await;
    for d in [&a, &b] {
        root.ok(&format!("CREATE DATABASE `{d}`")).await;
    }
    let body = async {
        root.ok(&format!("CREATE TABLE `{a}`.t ({})", columns(server).join(", "))).await;
        let before = shape(&root, &a, "t").await;
        assert_eq!(values(&root, &a, "t").await, want(), "{server:?} as made");

        // The designer: a comment on every column, nothing else.
        let table = TableRef { database: a.clone(), schema: None, name: "t".into() };
        let original = load_in(&env.state, &root.sid, &table).await.unwrap().loaded.design;
        let mut edited = original.clone();
        for c in &mut edited.columns {
            c.comment = Some(format!("about {}", c.name));
        }
        let req = PlanRequest { table: table.clone(), original: Some(original), edited, using: Default::default(), rows: None };
        let saved = design_apply(&env.state, &root.sid, &req).await.unwrap();
        let sql: Vec<&str> = saved.plan.statements.iter().map(|s| s.sql.as_str()).collect();
        assert!(saved.outcome.error.is_none(), "{server:?}: {:?}\n{}", saved.outcome.error, sql.join("\n"));
        assert_eq!(shape(&root, &a, "t").await, before, "{server:?} after the designer:\n{}", sql.join("\n"));
        assert_eq!(values(&root, &a, "t").await, want(), "{server:?} after the designer");
        let comments = root.rows(&format!("SELECT count(*) FROM information_schema.COLUMNS WHERE TABLE_SCHEMA = '{a}' AND COLUMN_COMMENT LIKE 'about %'")).await;
        assert_eq!(comments, [[columns(server).len().to_string()]], "{server:?}");

        // The structure sync into an empty database, then compared again.
        let (sa, sb) = (Side::live(&id, &a, None), Side::live(&id, &b, None));
        let r = compare_in(&env.state, &diffs, sa.clone(), sb.clone(), DiffOptions::default(), Vec::new()).await.unwrap();
        let sel = Selection {
            objects: r.objects.iter().filter(|o| o.status != Status::Same && o.syncable).map(|o| o.key.clone()).collect(),
            ..Default::default()
        };
        let script = script_by_id(&env.state, &diffs, &r.id, &sel).await.unwrap();
        let out = apply_in(&env.state, &diffs, ApplyRequest { id: r.id.clone(), selection: sel, confirm: None }).await.unwrap();
        assert!(out.outcome.ok, "{server:?}: {:?}\n{}", out.outcome.error, script.text);
        assert_eq!(shape(&root, &b, "t").await, before, "{server:?} synced:\n{}", script.text);
        assert_eq!(values(&root, &b, "t").await, want(), "{server:?} synced");
        let again = compare_in(&env.state, &diffs, sa, sb, DiffOptions::default(), Vec::new()).await.unwrap();
        let left: Vec<String> = again.objects.iter().filter(|o| o.status != Status::Same).map(|o| format!("{} {:?}", o.key, o.changes.iter().map(|c| &c.text).collect::<Vec<_>>())).collect();
        assert!(left.is_empty(), "{server:?} compared again: {left:#?}\n{}", script.text);

        // The backup of a dropped table, restored as a new table.
        let at_a = env.add(cfg_a, pw.clone()).await;
        env.tab(&at_a).await.run_backup("DROP TABLE t", Choice::Auto).await.unwrap();
        let mut req = env.request(&at_a, &env.last(&at_a));
        req.as_new = true;
        let made = env.restore(&req).await.tables[0].new_name.clone().expect("a new table");
        assert_eq!(shape(&root, &a, &made).await, before, "{server:?} restored as a new table");
        assert_eq!(values(&root, &a, &made).await, want(), "{server:?} restored as a new table");
    };
    let r = AssertUnwindSafe(body).catch_unwind().await;
    for d in [&a, &b] {
        root.ok(&format!("DROP DATABASE IF EXISTS `{d}`")).await;
    }
    if let Err(p) = r {
        std::panic::resume_unwind(p);
    }
}

#[tokio::test]
async fn mariadb_defaults() {
    on("TEST_MARIADB_URL", Server::MariaDb).await;
}

#[tokio::test]
async fn mysql8_defaults() {
    on("TEST_MYSQL_ROOT_URL", Server::Mysql8).await;
}

#[tokio::test]
async fn mysql57_defaults() {
    on("TEST_MYSQL57_URL", Server::Mysql57).await;
}

/// A backup of one server restored as a new table on another: MySQL's on MariaDB and the other
/// way round. `old`: the backup was written by 1.15.1 ([`write_old_mariadb_backup`]).
async fn across(from: &str, to: &str, old: Option<&std::path::Path>) {
    let (Some((src, src_pw)), Some((dst, dst_pw))) = (config_from(from, None), config_from(to, None)) else {
        eprintln!("{from} or {to} not set; skipping");
        return;
    };
    let fresh = Env::new();
    let (env, id, entry, src_db) = match old {
        Some(dir) => {
            let then: serde_json::Value = serde_json::from_slice(&std::fs::read(dir.join("then.json")).unwrap()).unwrap();
            let env = std::mem::ManuallyDrop::new(Env::at(dir.to_owned()));
            let id = then["id"].as_str().unwrap().to_owned();
            if let Some(pw) = src_pw.clone() {
                env.state.remember_password(&id, pw).await;
            }
            let e = env.state.backups.store.find(&id, then["entry"].as_str().unwrap()).unwrap();
            (env, id, e, then["db"].as_str().unwrap().to_owned())
        }
        None => {
            let db = format!("win_mdef_{}_src", backup_common::short());
            let root = fresh.add(src.clone(), src_pw.clone()).await;
            // (A collation both have: MariaDB's own default is unknown to MySQL.)
            fresh.tab(&root).await.ok(&format!("CREATE DATABASE `{db}` DEFAULT CHARSET utf8mb4 COLLATE utf8mb4_unicode_ci")).await;
            let id = fresh.add(ConnectionConfig { database: Some(db.clone()), ..src.clone() }, src_pw.clone()).await;
            let t = fresh.tab(&id).await;
            t.ok(&format!("CREATE TABLE t ({})", columns(Server::Mysql57).join(", "))).await;
            t.run_backup("DROP TABLE t", Choice::Auto).await.unwrap();
            let e = fresh.last(&id);
            (std::mem::ManuallyDrop::new(Env::at(fresh.dir.clone())), id, e, db)
        }
    };
    let dst_db = format!("win_mdef_{}_dst", backup_common::short());
    let dst_root = env.add(dst.clone(), dst_pw.clone()).await;
    let there = env.tab(&dst_root).await;
    there.ok(&format!("CREATE DATABASE `{dst_db}`")).await;
    let to_id = env.add(ConnectionConfig { database: Some(dst_db.clone()), ..dst }, dst_pw).await;
    let body = async {
        let mut req = env.request(&to_id, &entry);
        req.as_new = true;
        req.database = Some(dst_db.clone());
        req.confirm = env.preview(&req).await.confirm_name;
        let made = env.restore(&req).await.tables[0].new_name.clone().expect("a new table");
        let mut want = want();
        if old.is_some() {
            want[0][5] = "a".into();
        }
        assert_eq!(values(&there, &dst_db, &made).await, want, "{from} → {to}, old {}", old.is_some());
    };
    let r = AssertUnwindSafe(body).catch_unwind().await;
    there.ok(&format!("DROP DATABASE IF EXISTS `{dst_db}`")).await;
    let src_root = env.add(src, src_pw).await;
    env.tab(&src_root).await.ok(&format!("DROP DATABASE IF EXISTS `{src_db}`")).await;
    if let Err(p) = r {
        std::panic::resume_unwind(p);
    }
    let _ = id;
}

#[tokio::test]
async fn mysql_backups_on_mariadb_and_back() {
    across("TEST_MYSQL_ROOT_URL", "TEST_MARIADB_URL", None).await;
    across("TEST_MYSQL57_URL", "TEST_MARIADB_URL", None).await;
    across("TEST_MARIADB_URL", "TEST_MYSQL_ROOT_URL", None).await;
}

/// The same with backups that 1.15.1 wrote ([`write_old_mariadb_backup`]); MySQL's also on
/// their own server (a bit, CURRENT_TIMESTAMP and `'Perth'` in one table: not taken for MariaDB's).
#[tokio::test]
#[ignore = "needs DBC_OLD_DEFAULTS, written by 1.15.1's own code"]
async fn old_backups_on_another_server() {
    let from = std::path::PathBuf::from(std::env::var("DBC_OLD_DEFAULTS").unwrap());
    across("TEST_MYSQL_ROOT_URL", "TEST_MYSQL_ROOT_URL", Some(&from.join("mysql8"))).await;
    across("TEST_MYSQL57_URL", "TEST_MYSQL57_URL", Some(&from.join("mysql57"))).await;
    across("TEST_MYSQL_ROOT_URL", "TEST_MARIADB_URL", Some(&from.join("mysql8"))).await;
    across("TEST_MYSQL57_URL", "TEST_MARIADB_URL", Some(&from.join("mysql57"))).await;
    across("TEST_MARIADB_URL", "TEST_MYSQL_ROOT_URL", Some(&from.join("mariadb2"))).await;
}

/// A table whose enum and set defaults start with `b'` (1.15.1 took them for bits).
const B_TABLE: &str = "CREATE TABLE t2 (id int PRIMARY KEY, e enum('b''1','x') DEFAULT 'b''1', s set('b''1','x') DEFAULT 'b''1', v int)";
const B_ROWS: &str = "INSERT INTO t2 VALUES (1, 'x', 'x', 1), (2, 'b''1', 'b''1,x', 2)";

/// Backups of a changed and of a deleted row that 1.15.1 made of [`B_TABLE`]: merged back, the
/// table is not rebuilt (the default isn't a difference of structure).
#[tokio::test]
#[ignore = "needs DBC_OLD_DEFAULTS, written by 1.15.1's own code"]
async fn old_row_backups_merge() {
    let from = std::path::PathBuf::from(std::env::var("DBC_OLD_DEFAULTS").unwrap());
    for (dir, var) in [("rows_mariadb", "TEST_MARIADB_URL"), ("rows_mysql8", "TEST_MYSQL_ROOT_URL"), ("rows_mysql57", "TEST_MYSQL57_URL")] {
        let dir = from.join(dir);
        let then: serde_json::Value = serde_json::from_slice(&std::fs::read(dir.join("then.json")).unwrap()).unwrap();
        let old = std::mem::ManuallyDrop::new(Env::at(dir));
        let (id, db) = (then["id"].as_str().unwrap(), then["db"].as_str().unwrap());
        if let Some(pw) = config_from(var, None).and_then(|c| c.1) {
            old.state.remember_password(id, pw).await;
        }
        let t = old.tab(id).await;
        let body = async {
            for entry in ["update", "delete"] {
                let e = old.state.backups.store.find(id, then[entry].as_str().unwrap()).unwrap();
                let req = old.request(id, &e);
                let p = old.preview(&req).await;
                assert_eq!(p.tables[0].method, db_client_lib::backup::restore::Method::Merge, "{var} {entry}: {:?}", p.tables[0]);
                assert!(p.tables[0].changes.is_empty(), "{var} {entry}: {:?}", p.tables[0].changes);
                old.restore(&req).await;
            }
            assert_eq!(t.rows("SELECT id, e, s, v FROM t2 ORDER BY id").await, [["1", "x", "x", "1"], ["2", "b'1", "b'1,x", "2"]], "{var}");
        };
        let r = AssertUnwindSafe(body).catch_unwind().await;
        t.ok(&format!("DROP DATABASE IF EXISTS `{db}`")).await;
        if let Err(p) = r {
            std::panic::resume_unwind(p);
        }
    }
}

/// Restores a backup that 1.15.1 made on MariaDB ([`write_old_mariadb_backup`]) as a new table.
/// (Putting the structure back rebuilds from `SHOW CREATE TABLE`, which has the defaults right.)
#[tokio::test]
#[ignore = "needs DBC_OLD_DEFAULTS, written by 1.15.1's own code"]
async fn a_mariadb_backup_made_by_1_15_1() {
    let from = std::path::PathBuf::from(std::env::var("DBC_OLD_DEFAULTS").unwrap()).join("mariadb");
    let then: serde_json::Value = serde_json::from_slice(&std::fs::read(from.join("then.json")).unwrap()).unwrap();
    let old = std::mem::ManuallyDrop::new(Env::at(from));
    let (id, db) = (then["id"].as_str().unwrap(), then["db"].as_str().unwrap());
    let e = old.state.backups.store.find(id, then["entry"].as_str().unwrap()).unwrap();
    let before: Vec<Vec<String>> = serde_json::from_value(then["shape"].clone()).unwrap();
    if let Some(pw) = config_from("TEST_MARIADB_URL", None).and_then(|c| c.1) {
        old.state.remember_password(id, pw).await;
    }
    let t = old.tab(id).await;
    let body = async {
        let mut req = old.request(id, &e);
        req.database = Some(db.into());
        req.as_new = true;
        let made = old.restore(&req).await.tables[0].new_name.clone().expect("a new table");
        assert_eq!(shape(&t, db, &made).await, before, "as a new table");
        let mut want = want();
        want[0][5] = "a".into();
        assert_eq!(values(&t, db, &made).await, want, "as a new table");
    };
    let r = AssertUnwindSafe(body).catch_unwind().await;
    t.ok(&format!("DROP DATABASE IF EXISTS `{db}`")).await;
    if let Err(p) = r {
        std::panic::resume_unwind(p);
    }
}

/// Writes what [`a_mariadb_backup_made_by_1_15_1`] and [`old_backups_on_another_server`] read
/// (run in a copy of the 1.15.1 tree): for each server a database with the table and a backup of
/// it, all of it (`mariadb`) or of the table dropped. The databases are left for the readers.
#[tokio::test]
#[ignore = "writes DBC_OLD_DEFAULTS"]
async fn write_old_mariadb_backup() {
    let to = std::path::PathBuf::from(std::env::var("DBC_OLD_DEFAULTS").unwrap());
    std::fs::create_dir_all(&to).unwrap();
    for (dir, var, server) in [("mariadb", "TEST_MARIADB_URL", Server::MariaDb), ("mariadb2", "TEST_MARIADB_URL", Server::Mysql57), ("mysql8", "TEST_MYSQL_ROOT_URL", Server::Mysql57), ("mysql57", "TEST_MYSQL57_URL", Server::Mysql57)] {
        let to = to.join(dir);
        let db = format!("win_mdef_{}_old", backup_common::short());
        let (cfg, pw) = config_from(var, None).unwrap();
        let env = Env::new();
        let root = env.add(cfg.clone(), pw.clone()).await;
        env.tab(&root).await.ok(&format!("CREATE DATABASE `{db}` DEFAULT CHARSET utf8mb4 COLLATE utf8mb4_unicode_ci")).await;
        let id = env.add(ConnectionConfig { database: Some(db.clone()), ..cfg }, pw).await;
        let t = env.tab(&id).await;
        // (An enum default starting with b' is read wrong by 1.15.1 itself: left for later.)
        let cols = columns(server).join(", ").replace("DEFAULT 'b''c'", "DEFAULT 'a'");
        t.ok(&format!("CREATE TABLE t ({cols})")).await;
        let shape = shape(&t, &db, "t").await;
        let entry = match dir {
            "mariadb" => backup_snapshot_now_in(&env.state, &id).await.unwrap().id,
            _ => {
                t.run_backup("DROP TABLE t", Choice::Auto).await.unwrap();
                env.last(&id).id
            }
        };
        assert!(std::process::Command::new("cp").arg("-Rp").arg(&env.dir).arg(&to).status().unwrap().success());
        std::fs::write(to.join("then.json"), serde_json::json!({ "id": id, "entry": entry, "db": db, "shape": shape }).to_string()).unwrap();
    }
    // A changed row and a deleted one of [`B_TABLE`], on each server.
    for (dir, var) in [("rows_mariadb", "TEST_MARIADB_URL"), ("rows_mysql8", "TEST_MYSQL_ROOT_URL"), ("rows_mysql57", "TEST_MYSQL57_URL")] {
        let to = to.join(dir);
        let db = format!("win_mdef_{}_rows", backup_common::short());
        let (cfg, pw) = config_from(var, None).unwrap();
        let env = Env::new();
        let root = env.add(cfg.clone(), pw.clone()).await;
        env.tab(&root).await.ok(&format!("CREATE DATABASE `{db}`")).await;
        let id = env.add(ConnectionConfig { database: Some(db.clone()), ..cfg }, pw).await;
        let t = env.tab(&id).await;
        t.ok(B_TABLE).await;
        t.ok(B_ROWS).await;
        t.run_backup("UPDATE t2 SET v = 9 WHERE id = 1", Choice::Auto).await.unwrap();
        let update = env.last(&id).id;
        t.run_backup("DELETE FROM t2 WHERE id = 2", Choice::Auto).await.unwrap();
        let delete = env.last(&id).id;
        assert!(std::process::Command::new("cp").arg("-Rp").arg(&env.dir).arg(&to).status().unwrap().success());
        std::fs::write(to.join("then.json"), serde_json::json!({ "id": id, "update": update, "delete": delete, "db": db }).to_string()).unwrap();
    }
}
