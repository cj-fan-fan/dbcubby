//! The backup before changes (1.12.0): what a statement takes along (cascades, REPLACE, rules,
//! triggers, inheritance, partitions), name case and collations on restore, the size limit, lost
//! keys, the MySQL table swap, SQL files and imports, export. Temporary objects: `n112_r…`.
#![allow(clippy::disallowed_methods)] // tokio::spawn / tokio::test in tests
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

mod backup_common;

use backup_common::*;
use db_client_lib::backup::before::{Choice, Mode};
use db_client_lib::backup::format::Rec;
use db_client_lib::commands::query::{execute_with, tx_end_in};
use db_client_lib::drivers::{DbKind, TxStatus};

fn tables_of(env: &Env, conn: &str) -> Vec<String> {
    env.last(conn).tables.iter().filter(|t| !t.structure_only).map(|t| t.name.clone()).collect()
}

async fn pg() -> Option<(Env, String)> {
    let (cfg, pw) = pg_from_env()?;
    let env = Env::new();
    let id = env.add(cfg, pw).await;
    Some((env, id))
}

async fn my() -> Option<(Env, String)> {
    let (cfg, pw) = mysql_from_env()?;
    let env = Env::new();
    let id = env.add(cfg, pw).await;
    Some((env, id))
}

fn rows_text(env: &Env, e: &db_client_lib::backup::model::Entry) -> String {
    env.read_all(e)
        .iter()
        .filter_map(|r| if let Rec::Rows(r) = r { Some(format!("{r:?}")) } else { None })
        .collect::<Vec<_>>()
        .join(" ")
}

// ---------------------------------------------------------------------------------------
// TRUNCATE / DROP … CASCADE follow every referencing table
// ---------------------------------------------------------------------------------------

#[tokio::test]
async fn truncate_cascade_backs_up_no_action_children() {
    let Some((env, id)) = pg().await else { return };
    let tab = env.tab(&id).await;
    tab.ok("DROP TABLE IF EXISTS n112_rg1, n112_rc1, n112_rp1").await;
    tab.ok("CREATE TABLE n112_rp1 (id int PRIMARY KEY)").await;
    // A NO ACTION child, and its own NO ACTION child (recursive).
    tab.ok("CREATE TABLE n112_rc1 (id int PRIMARY KEY, p int REFERENCES n112_rp1(id))").await;
    tab.ok("CREATE TABLE n112_rg1 (id int PRIMARY KEY, c int REFERENCES n112_rc1(id) ON DELETE RESTRICT)").await;
    tab.ok("INSERT INTO n112_rp1 SELECT generate_series(1,5)").await;
    tab.ok("INSERT INTO n112_rc1 SELECT g, g FROM generate_series(1,5) g").await;
    tab.ok("INSERT INTO n112_rg1 SELECT g, g FROM generate_series(1,5) g").await;
    tab.run_backup("TRUNCATE n112_rp1 CASCADE", Choice::Auto).await.unwrap();
    let mut t = tables_of(&env, &id);
    t.sort();
    assert_eq!(t, ["n112_rc1", "n112_rg1", "n112_rp1"]);
    // DROP TABLE … CASCADE drops only the constraint, but the plan follows the same way.
    tab.ok("INSERT INTO n112_rp1 SELECT generate_series(1,5)").await;
    let p = env.plan(&tab, &["DROP TABLE n112_rp1 CASCADE".into()]).await;
    assert!(p[0].tables.iter().any(|t| t.name == "n112_rc1"), "{:?}", p[0].tables);
    tab.ok("DROP TABLE IF EXISTS n112_rg1, n112_rc1, n112_rp1").await;
}

// ---------------------------------------------------------------------------------------
// Manual-commit mode keeps the user's transaction open
// ---------------------------------------------------------------------------------------

async fn manual_commit_scenario(env: &Env, id: &str, kind: DbKind) {
    let tab = env.tab(id).await;
    let other = env.tab(id).await;
    tab.ok("DROP TABLE IF EXISTS n112_rm").await;
    tab.ok("CREATE TABLE n112_rm (id int PRIMARY KEY, v varchar(20))").await;
    tab.ok("INSERT INTO n112_rm VALUES (1,'orig'),(2,'orig')").await;
    let run = |sql: &'static str| execute_with(&env.state, &tab.sid, sql.into(), None, None, true, None, Choice::Auto);
    // Rows mode (WHERE), then a whole-table one in the same transaction.
    let out = run("UPDATE n112_rm SET v = 'changed' WHERE id = 1").await.unwrap();
    assert_ne!(out.tx.status, TxStatus::Idle, "{kind:?}: the user's transaction stays open");
    let rows_entry = env.last(id);
    assert_eq!(rows_entry.tables[0].name, "n112_rm");
    if kind != DbKind::Sqlite {
        // SQLite: the other connection would wait on the write lock; PG / MySQL read the old row.
        assert_eq!(other.rows("SELECT v FROM n112_rm WHERE id = 1").await, [["orig"]], "{kind:?}: not committed");
    }
    // Inside the user's transaction the backup is made in it too.
    let out = run("DELETE FROM n112_rm WHERE id = 2").await.unwrap();
    assert_ne!(out.tx.status, TxStatus::Idle);
    let second = env.last(id);
    assert_ne!(second.id, rows_entry.id);
    assert!(rows_text(env, &second).contains("orig"), "the row as the transaction saw it");
    // Roll back: the data is back, the backups stay and say so.
    tx_end_in(&env.state, &tab.sid, false, None).await.unwrap();
    assert_eq!(tab.rows("SELECT id, v FROM n112_rm ORDER BY id").await, [["1", "orig"], ["2", "orig"]], "{kind:?}");
    let list = env.list(id);
    for e in [&rows_entry, &second] {
        let now = list.iter().find(|x| x.id == e.id).expect("kept");
        assert_eq!(now.outcome, Some(db_client_lib::backup::model::ChangeOutcome::RolledBack), "{kind:?}");
    }
    // A ROLLBACK typed in the editor counts the same; COMMIT clears nothing.
    run("UPDATE n112_rm SET v = 'again' WHERE id = 1").await.unwrap();
    let third = env.last(id);
    execute_with(&env.state, &tab.sid, "ROLLBACK".into(), None, None, true, None, Choice::Auto).await.unwrap();
    assert_eq!(env.list(id).iter().find(|x| x.id == third.id).unwrap().outcome, Some(db_client_lib::backup::model::ChangeOutcome::RolledBack));
    run("UPDATE n112_rm SET v = 'kept' WHERE id = 1").await.unwrap();
    let fourth = env.last(id);
    tx_end_in(&env.state, &tab.sid, true, None).await.unwrap();
    assert_eq!(other.rows("SELECT v FROM n112_rm WHERE id = 1").await, [["kept"]]);
    assert_eq!(env.list(id).iter().find(|x| x.id == fourth.id).unwrap().outcome, None);
    // Autocommit mode still commits on its own.
    let out = tab.run_backup("UPDATE n112_rm SET v = 'auto' WHERE id = 1", Choice::Auto).await.unwrap();
    assert_eq!(out.tx.status, TxStatus::Idle);
    assert_eq!(other.rows("SELECT v FROM n112_rm WHERE id = 1").await, [["auto"]]);
    tab.ok("DROP TABLE IF EXISTS n112_rm").await;
}

#[tokio::test]
async fn manual_commit_postgres() {
    let Some((env, id)) = pg().await else { return };
    manual_commit_scenario(&env, &id, DbKind::Postgres).await;
}

#[tokio::test]
async fn manual_commit_mysql() {
    let Some((env, id)) = my().await else { return };
    manual_commit_scenario(&env, &id, DbKind::Mysql).await;
}

#[tokio::test]
async fn manual_commit_sqlite() {
    let env = Env::new();
    let id = env.sqlite_conn().await;
    manual_commit_scenario(&env, &id, DbKind::Sqlite).await;
}

// ---------------------------------------------------------------------------------------
// REPLACE deletes conflicting rows: ON DELETE rules apply
// ---------------------------------------------------------------------------------------

#[tokio::test]
async fn mysql_replace_follows_delete_cascade() {
    let Some((env, id)) = my().await else { return };
    let tab = env.tab(&id).await;
    tab.ok("DROP TABLE IF EXISTS n112_rc3").await;
    tab.ok("DROP TABLE IF EXISTS n112_rp3").await;
    tab.ok("CREATE TABLE n112_rp3 (id int PRIMARY KEY, v varchar(10)) ENGINE=InnoDB").await;
    tab.ok("CREATE TABLE n112_rc3 (id int PRIMARY KEY, p int, FOREIGN KEY (p) REFERENCES n112_rp3(id) ON DELETE CASCADE) ENGINE=InnoDB").await;
    tab.ok("INSERT INTO n112_rp3 VALUES (1,'a'),(2,'b')").await;
    tab.ok("INSERT INTO n112_rc3 VALUES (10,1),(11,1),(12,2)").await;
    let p = env.plan(&tab, &["REPLACE INTO n112_rp3 VALUES (1,'z')".into()]).await;
    assert!(p[0].tables.iter().any(|t| t.name == "n112_rc3" && t.cascade), "{:?}", p[0].tables);
    tab.run_backup("REPLACE INTO n112_rp3 VALUES (1,'z')", Choice::Auto).await.unwrap();
    let e = env.last(&id);
    assert!(e.has_table(None, "n112_rc3"), "{:?}", e.tables);
    assert!(rows_text(&env, &e).contains("10"));
    tab.ok("DROP TABLE IF EXISTS n112_rc3").await;
    tab.ok("DROP TABLE IF EXISTS n112_rp3").await;
}

#[tokio::test]
async fn sqlite_replace_follows_delete_cascade() {
    let env = Env::new();
    let id = env.sqlite_conn().await;
    let tab = env.tab(&id).await;
    tab.ok("PRAGMA foreign_keys = ON").await;
    tab.ok("CREATE TABLE n112_rp3 (id INTEGER PRIMARY KEY, v TEXT)").await;
    tab.ok("CREATE TABLE n112_rc3 (id INTEGER PRIMARY KEY, p INTEGER REFERENCES n112_rp3(id) ON DELETE CASCADE)").await;
    tab.ok("INSERT INTO n112_rp3 VALUES (1,'a'),(2,'b')").await;
    tab.ok("INSERT INTO n112_rc3 VALUES (10,1),(11,1),(12,2)").await;
    for sql in ["REPLACE INTO n112_rp3 VALUES (1,'z')", "INSERT OR REPLACE INTO n112_rp3 VALUES (2,'y')"] {
        let p = env.plan(&tab, &[sql.into()]).await;
        assert!(p[0].tables.iter().any(|t| t.name == "n112_rc3"), "{sql}: {:?}", p[0].tables);
    }
    // UPDATE OR REPLACE can delete a conflicting row too.
    let p = env.plan(&tab, &["UPDATE OR REPLACE n112_rp3 SET id = 2 WHERE id = 1".into()]).await;
    assert!(p[0].tables.iter().any(|t| t.name == "n112_rc3"), "{:?}", p[0].tables);
}

// ---------------------------------------------------------------------------------------
// Name case
// ---------------------------------------------------------------------------------------

#[tokio::test]
async fn postgres_unquoted_names_fold() {
    let Some((env, id)) = pg().await else { return };
    let tab = env.tab(&id).await;
    tab.ok("DROP TABLE IF EXISTS n112_rt, \"N112_RT\", \"N112_Only\"").await;
    tab.ok("CREATE TABLE n112_rt (id int PRIMARY KEY, v text)").await;
    tab.ok("CREATE TABLE \"N112_RT\" (id int PRIMARY KEY, v text)").await;
    tab.ok("INSERT INTO n112_rt VALUES (1,'lower-table-row')").await;
    tab.ok("INSERT INTO \"N112_RT\" VALUES (1,'upper-table-row')").await;
    tab.run_backup("DELETE FROM N112_RT", Choice::Auto).await.unwrap();
    let e = env.last(&id);
    assert_eq!(tables_of(&env, &id), ["n112_rt"]);
    assert!(rows_text(&env, &e).contains("lower-table-row"));
    tab.run_backup("DELETE FROM \"N112_RT\"", Choice::Auto).await.unwrap();
    let e = env.last(&id);
    assert_eq!(tables_of(&env, &id), ["N112_RT"]);
    assert!(rows_text(&env, &e).contains("upper-table-row"));
    // Only a mixed-case table exists and the statement names it unquoted: PostgreSQL looks for
    // n112_only (and fails); no backup of "N112_Only" pretending to cover it.
    tab.ok("CREATE TABLE \"N112_Only\" (id int PRIMARY KEY)").await;
    let p = env.plan(&tab, &["DELETE FROM N112_Only".into()]).await;
    assert!(p[0].tables.is_empty() || p[0].mode == Mode::Unknown, "{:?}", p[0]);
    tab.ok("DROP TABLE IF EXISTS n112_rt, \"N112_RT\", \"N112_Only\"").await;
}

#[tokio::test]
async fn mysql_case_follows_server_setting() {
    let Some((env, id)) = my().await else { return };
    let tab = env.tab(&id).await;
    let lctn = tab.rows("SELECT @@lower_case_table_names").await[0][0].clone();
    tab.ok("DROP TABLE IF EXISTS n112_rmc").await;
    tab.ok("CREATE TABLE n112_rmc (id int PRIMARY KEY)").await;
    let p = env.plan(&tab, &["DELETE FROM N112_RMC".into()]).await;
    if lctn == "0" {
        // Case-sensitive names: N112_RMC is another (missing) table, not n112_rmc.
        assert!(p[0].tables.iter().all(|t| t.name != "n112_rmc"), "{:?}", p[0].tables);
    } else {
        assert!(p[0].tables.iter().any(|t| t.name == "n112_rmc"), "{:?}", p[0].tables);
    }
    tab.ok("DROP TABLE IF EXISTS n112_rmc").await;
}

// ---------------------------------------------------------------------------------------
// Restore compares values byte for byte
// ---------------------------------------------------------------------------------------

#[tokio::test]
async fn mysql_case_insensitive_collation_restored() {
    let Some((env, id)) = my().await else { return };
    let tab = env.tab(&id).await;
    tab.ok("DROP TABLE IF EXISTS n112_rcoll").await;
    tab.ok("CREATE TABLE n112_rcoll (id int PRIMARY KEY, name varchar(20)) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_ai_ci").await;
    tab.ok("INSERT INTO n112_rcoll VALUES (1,'Alice'),(2,'José'),(3,'Bob ')").await;
    tab.run_backup("UPDATE n112_rcoll SET name = 'x'", Choice::Auto).await.unwrap();
    tab.ok("UPDATE n112_rcoll SET name = CASE id WHEN 1 THEN 'alice' WHEN 2 THEN 'Jose' ELSE 'Bob' END").await;
    let e = env.list(&id).into_iter().find(|e| e.tables.iter().any(|t| t.name == "n112_rcoll")).unwrap();
    let req = env.request(&id, &e);
    let p = env.preview(&req).await;
    assert_eq!(p.tables[0].changed_rows, Some(3));
    let out = env.restore(&req).await;
    assert_eq!(out.tables[0].updated, 3);
    assert_eq!(tab.rows("SELECT CONCAT('[', name, ']') FROM n112_rcoll ORDER BY id").await, [["[Alice]"], ["[José]"], ["[Bob ]"]]);
    tab.ok("DROP TABLE IF EXISTS n112_rcoll").await;
}

#[tokio::test]
async fn sqlite_nocase_restored() {
    let env = Env::new();
    let id = env.sqlite_conn().await;
    let tab = env.tab(&id).await;
    tab.ok("CREATE TABLE n112_rn (id INTEGER PRIMARY KEY, name TEXT COLLATE NOCASE)").await;
    tab.ok("INSERT INTO n112_rn VALUES (1,'Alice'),(2,'Bob')").await;
    tab.run_backup("UPDATE n112_rn SET name = name", Choice::Auto).await.unwrap();
    tab.ok("UPDATE n112_rn SET name = lower(name)").await;
    let e = env.last(&id);
    let p = env.preview(&env.request(&id, &e)).await;
    assert_eq!(p.tables[0].changed_rows, Some(2));
    let out = env.restore(&env.request(&id, &e)).await;
    assert_eq!(out.tables[0].updated, 2);
    assert_eq!(tab.rows("SELECT name FROM n112_rn ORDER BY id").await, [["Alice"], ["Bob"]]);
}

#[tokio::test]
async fn postgres_nondeterministic_collation_restored() {
    let Some((env, id)) = pg().await else { return };
    let tab = env.tab(&id).await;
    tab.ok("DROP TABLE IF EXISTS n112_rci").await;
    tab.ok("DROP COLLATION IF EXISTS n112_ci").await;
    if tab.run_backup("CREATE COLLATION n112_ci (provider = icu, locale = 'und-u-ks-level2', deterministic = false)", Choice::Skip).await.is_err() {
        eprintln!("no ICU in this server: skipped");
        return;
    }
    tab.ok("CREATE TABLE n112_rci (id int PRIMARY KEY, name text COLLATE n112_ci)").await;
    tab.ok("INSERT INTO n112_rci VALUES (1,'Alice'),(2,'Bob')").await;
    tab.run_backup("UPDATE n112_rci SET name = name", Choice::Auto).await.unwrap();
    tab.ok("UPDATE n112_rci SET name = lower(name)").await;
    let e = env.last(&id);
    let p = env.preview(&env.request(&id, &e)).await;
    assert_eq!(p.tables[0].changed_rows, Some(2));
    let out = env.restore(&env.request(&id, &e)).await;
    assert_eq!(out.tables[0].updated, 2);
    assert_eq!(tab.rows("SELECT name FROM n112_rci ORDER BY id").await, [["Alice"], ["Bob"]]);
    tab.ok("DROP TABLE IF EXISTS n112_rci").await;
    tab.ok("DROP COLLATION IF EXISTS n112_ci").await;
}

/// The check before COMMIT: something on the server keeps the restore from writing the
/// backup's values (a rule that does nothing instead of the UPDATE) → rolled back, not "done".
#[tokio::test]
async fn restore_verified_before_commit_postgres() {
    let Some((env, id)) = pg().await else { return };
    let tab = env.tab(&id).await;
    tab.ok("DROP TABLE IF EXISTS n112_rv").await;
    tab.ok("CREATE TABLE n112_rv (id int PRIMARY KEY, v text)").await;
    tab.ok("INSERT INTO n112_rv VALUES (1,'a'),(2,'b')").await;
    tab.run_backup("UPDATE n112_rv SET v = v", Choice::Auto).await.unwrap();
    let e = env.last(&id);
    tab.ok("UPDATE n112_rv SET v = 'changed'").await;
    tab.ok("CREATE RULE n112_rv_nothing AS ON UPDATE TO n112_rv DO INSTEAD NOTHING").await;
    let err = db_client_lib::commands::backup::backup_restore_in(&env.state, &env.request(&id, &e)).await.unwrap_err();
    assert_eq!(err.code.as_deref(), Some("RESTORE_NOT_COMPLETE"), "{err}");
    assert_eq!(tab.rows("SELECT v FROM n112_rv ORDER BY id").await, [["changed"], ["changed"]], "rolled back");
    tab.ok("DROP TABLE IF EXISTS n112_rv").await;
}

/// Without a key the table is replaced whole: the check is the row count (a rule that drops the
/// INSERTs leaves it short → rolled back).
#[tokio::test]
async fn keyless_restore_verified_before_commit_postgres() {
    let Some((env, id)) = pg().await else { return };
    let tab = env.tab(&id).await;
    tab.ok("DROP TABLE IF EXISTS n112_rvk").await;
    tab.ok("CREATE TABLE n112_rvk (v text)").await;
    tab.ok("INSERT INTO n112_rvk VALUES ('a'),('b')").await;
    tab.run_backup("DELETE FROM n112_rvk", Choice::Auto).await.unwrap();
    let e = env.last(&id);
    tab.ok("INSERT INTO n112_rvk VALUES ('new')").await;
    tab.ok("CREATE RULE n112_rvk_nothing AS ON INSERT TO n112_rvk DO INSTEAD NOTHING").await;
    let p = env.preview(&env.request(&id, &e)).await;
    assert_eq!(p.tables[0].method, db_client_lib::backup::restore::Method::Replace);
    // The row added since would go with the rest: not without the number confirmed (1.15.0).
    let restore = async |confirm_rows| {
        let req = db_client_lib::backup::restore::Request { confirm_rows, ..env.request(&id, &e) };
        db_client_lib::commands::backup::backup_restore_in(&env.state, &req).await.unwrap_err()
    };
    let err = restore(None).await;
    assert_eq!(err.code.as_deref(), Some("BACKUP_CONFIRM_ROWS"), "{err}");
    let err = restore(Some(1)).await;
    assert_eq!(err.code.as_deref(), Some("RESTORE_NOT_COMPLETE"), "{err}");
    assert_eq!(tab.rows("SELECT v FROM n112_rvk").await, [["new"]], "rolled back");
    tab.ok("DROP TABLE IF EXISTS n112_rvk").await;
}

#[tokio::test]
async fn restore_verified_before_commit_mysql() {
    let Some((env, id)) = my().await else { return };
    let tab = env.tab(&id).await;
    tab.ok("DROP TABLE IF EXISTS n112_rv").await;
    tab.ok("CREATE TABLE n112_rv (id int PRIMARY KEY, v varchar(20))").await;
    tab.ok("INSERT INTO n112_rv VALUES (1,'Aa'),(2,'Bb')").await;
    tab.run_backup("UPDATE n112_rv SET v = v", Choice::Auto).await.unwrap();
    let e = env.last(&id);
    tab.ok("UPDATE n112_rv SET v = 'changed'").await;
    // MySQL triggers can't be paused: this one keeps the backup's values from going back.
    // (Created as root: the test user may not create triggers with binary logging on.)
    let Some(root) = std::env::var("TEST_MYSQL_ROOT_URL").ok().filter(|u| !u.is_empty()) else {
        tab.ok("DROP TABLE IF EXISTS n112_rv").await;
        skipped("restore_verified_before_commit_mysql (trigger part)", "needs TEST_MYSQL_ROOT_URL (creating triggers needs root)");
        return;
    };
    {
        use mysql_async::prelude::Queryable;
        let (base, _) = root.split_once('?').unwrap_or((&root, ""));
        let pool = mysql_async::Pool::new(mysql_async::Opts::from_url(base).unwrap());
        let mut c = pool.get_conn().await.unwrap();
        c.query_drop("CREATE TRIGGER n112_rv_lower BEFORE UPDATE ON n112_rv FOR EACH ROW SET NEW.v = LOWER(NEW.v)").await.unwrap();
        drop(c);
        pool.disconnect().await.unwrap();
    }
    // A table with triggers is swapped, not merged in place (see
    // backup_files_tasks_and_keys::mysql_updated_at_trigger_restores). This account can't create
    // triggers (binary logging on), so the triggers couldn't be put back: refused before anything
    // changes. The preview already says so and the restore button is off; the restore
    // refuses the same way.
    let p = env.preview(&env.request(&id, &e)).await;
    assert_eq!(p.tables[0].swap_reason.as_deref(), Some("triggers"));
    assert_eq!(p.tables[0].method, db_client_lib::backup::restore::Method::Blocked);
    assert!(p.tables[0].blocked.as_deref().unwrap_or_default().contains("恢复成新表"), "{:?}", p.tables[0].blocked);
    // Other tests in this binary make intermediate tables of their own: only new names count.
    let before: std::collections::HashSet<Vec<String>> = tab.rows("SHOW TABLES LIKE '\\_\\_dbc\\_%'").await.into_iter().collect();
    let err = db_client_lib::commands::backup::backup_restore_in(&env.state, &env.request(&id, &e)).await.unwrap_err();
    assert_eq!(err.code.as_deref(), Some("BACKUP_TABLE_BLOCKED"), "{err}");
    assert!(err.message.contains("不能建触发器"), "{err}");
    assert_eq!(tab.rows("SELECT v FROM n112_rv ORDER BY id").await, [["changed"], ["changed"]], "nothing changed");
    assert_eq!(
        tab.rows("SELECT TRIGGER_NAME FROM information_schema.TRIGGERS WHERE EVENT_OBJECT_TABLE = 'n112_rv'").await,
        [["n112_rv_lower"]],
        "the trigger is untouched"
    );
    // A table this restore left stays; one a concurrent test's swap
    // (mysql_swap_keeps_fk_rules_and_cleans_up) has open goes within moments (once seen to take
    // a few steps longer).
    let mut left: Vec<Vec<String>> = Vec::new();
    for _ in 0..50 {
        left = tab.rows("SHOW TABLES LIKE '\\_\\_dbc\\_%'").await.into_iter().filter(|t| !before.contains(t)).collect();
        if left.is_empty() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }
    assert!(left.is_empty(), "no intermediate table left: {left:?}");
    tab.ok("DROP TABLE IF EXISTS n112_rv").await;
}

// ---------------------------------------------------------------------------------------
// Rows mode has a size limit too
// ---------------------------------------------------------------------------------------

#[tokio::test]
async fn rows_mode_checks_the_limit() {
    let env = Env::new();
    let id = env.sqlite_conn().await;
    env.set_limit_before(1);
    let tab = env.tab(&id).await;
    tab.ok("CREATE TABLE n112_rbig (id INTEGER PRIMARY KEY, t TEXT)").await;
    tab.ok("WITH RECURSIVE s(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM s WHERE i < 20000) INSERT INTO n112_rbig SELECT i, hex(randomblob(100)) FROM s").await;
    let p = env.plan(&tab, &["DELETE FROM n112_rbig WHERE id > 10".into()]).await;
    assert_eq!(p[0].mode, Mode::Rows);
    assert!(p[0].too_big && p[0].needs_decision, "{:?}", p[0]);
    let err = tab.run_backup("DELETE FROM n112_rbig WHERE id > 10", Choice::Auto).await.unwrap_err();
    assert_eq!(err.code.as_deref(), Some("BACKUP_DECISION"));
    assert_eq!(tab.rows("SELECT count(*) FROM n112_rbig").await, [["20000"]], "not run");
    // A small selection goes ahead without asking.
    tab.run_backup("DELETE FROM n112_rbig WHERE id < 5", Choice::Auto).await.unwrap();
    assert_eq!(env.last(&id).tables[0].rows, 4);
}

/// The estimate can be wrong: the bytes written are capped while capturing; over it, the
/// statement's transaction is rolled back and the user decides.
#[tokio::test]
async fn rows_capture_stops_at_the_cap() {
    let env = Env::new();
    let id = env.sqlite_conn().await;
    env.set_limit_before(1);
    let tab = env.tab(&id).await;
    tab.ok("CREATE TABLE n112_rcap (id INTEGER PRIMARY KEY, k INTEGER, t TEXT)").await;
    // The WHERE uses a function the estimate can't see through: SQLite guesses few rows.
    tab.ok("WITH RECURSIVE s(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM s WHERE i < 20000) INSERT INTO n112_rcap SELECT i, 1, hex(randomblob(100)) FROM s").await;
    let sql = "DELETE FROM n112_rcap WHERE abs(k) = 1";
    let r = tab.run_backup(sql, Choice::Auto).await;
    let err = r.expect_err("over the cap");
    assert_eq!(err.code.as_deref(), Some("BACKUP_DECISION"), "{err}");
    assert_eq!(tab.rows("SELECT count(*) FROM n112_rcap").await, [["20000"]], "not run");
    let tx = db_client_lib::commands::query::tx_status_in(&env.state, &tab.sid, false).await.unwrap();
    assert_eq!(tx.status, TxStatus::Idle, "the transaction the backup opened is gone");
}

// ---------------------------------------------------------------------------------------
// DROP TYPE / DOMAIN / EXTENSION / FUNCTION … CASCADE, DROP OWNED
// ---------------------------------------------------------------------------------------

#[tokio::test]
async fn drop_type_cascade_backs_up_dependent_tables() {
    let Some((env, id)) = pg().await else { return };
    let tab = env.tab(&id).await;
    tab.ok("DROP TABLE IF EXISTS n112_rty").await;
    tab.ok("DROP TYPE IF EXISTS n112_mood").await;
    tab.ok("DROP DOMAIN IF EXISTS n112_pos").await;
    tab.ok("CREATE TYPE n112_mood AS ENUM ('ok','sad')").await;
    tab.ok("CREATE DOMAIN n112_pos AS int CHECK (VALUE > 0)").await;
    tab.ok("CREATE TABLE n112_rty (id int PRIMARY KEY, m n112_mood, p n112_pos)").await;
    tab.ok("INSERT INTO n112_rty VALUES (1,'ok',3)").await;
    for sql in ["DROP TYPE n112_mood CASCADE", "DROP DOMAIN n112_pos CASCADE"] {
        let p = env.plan(&tab, &[sql.into()]).await;
        assert_eq!(p[0].mode, Mode::Tables, "{sql}: {:?}", p[0]);
        assert!(p[0].tables.iter().any(|t| t.name == "n112_rty" && !t.structure_only), "{sql}: {:?}", p[0].tables);
    }
    tab.run_backup("DROP TYPE n112_mood CASCADE", Choice::Auto).await.unwrap();
    assert!(env.last(&id).has_table(Some("public"), "n112_rty"));
    // Without CASCADE nothing else goes (the server refuses if anything depends on it).
    tab.ok("CREATE TYPE n112_mood AS ENUM ('ok','sad')").await;
    assert_eq!(env.plan(&tab, &["DROP TYPE n112_mood".into()]).await[0].mode, Mode::None);
    // Things the catalog can't tell: asked.
    for sql in ["DROP OWNED BY n112_nobody", "DROP FUNCTION n112_nofn() CASCADE"] {
        let p = env.plan(&tab, &[sql.into()]).await;
        assert!(p[0].mode == Mode::Unknown || p[0].mode == Mode::Tables, "{sql}: {:?}", p[0]);
        if sql.starts_with("DROP OWNED") {
            assert_eq!(p[0].mode, Mode::Unknown);
        }
    }
    // An extension that isn't installed drops nothing (2.0.0; its name isn't read through the
    // search path, so not found is not there).
    assert_eq!(env.plan(&tab, &["DROP EXTENSION n112_noext CASCADE".into()]).await[0].mode, Mode::None);
    tab.ok("DROP TABLE IF EXISTS n112_rty").await;
    tab.ok("DROP TYPE IF EXISTS n112_mood").await;
    tab.ok("DROP DOMAIN IF EXISTS n112_pos").await;
}

#[tokio::test]
async fn drop_function_cascade_finds_tables() {
    let Some((env, id)) = pg().await else { return };
    let tab = env.tab(&id).await;
    tab.ok("DROP TABLE IF EXISTS n112_rfn").await;
    tab.ok("DROP FUNCTION IF EXISTS n112_def() CASCADE").await;
    tab.ok("CREATE FUNCTION n112_def() RETURNS int LANGUAGE sql IMMUTABLE AS 'SELECT 1'").await;
    tab.ok("CREATE TABLE n112_rfn (id int PRIMARY KEY, g int GENERATED ALWAYS AS (n112_def() + id) STORED)").await;
    tab.ok("INSERT INTO n112_rfn (id) VALUES (1)").await;
    let p = env.plan(&tab, &["DROP FUNCTION n112_def() CASCADE".into()]).await;
    assert!(p[0].tables.iter().any(|t| t.name == "n112_rfn"), "{:?}", p[0]);
    tab.ok("DROP TABLE IF EXISTS n112_rfn").await;
    tab.ok("DROP FUNCTION IF EXISTS n112_def() CASCADE").await;
}

// ---------------------------------------------------------------------------------------
// Inheritance and partitions
// ---------------------------------------------------------------------------------------

#[tokio::test]
async fn inheritance_children_backed_up_and_restored_apart() {
    let Some((env, id)) = pg().await else { return };
    let tab = env.tab(&id).await;
    tab.ok("DROP TABLE IF EXISTS n112_ric, n112_rip").await;
    tab.ok("CREATE TABLE n112_rip (id int PRIMARY KEY, a text)").await;
    tab.ok("CREATE TABLE n112_ric (b text) INHERITS (n112_rip)").await;
    tab.ok("INSERT INTO n112_rip VALUES (1,'parent')").await;
    tab.ok("INSERT INTO n112_ric VALUES (2,'child','child-only-value')").await;
    let p = env.plan(&tab, &["DELETE FROM n112_rip".into()]).await;
    let mut names: Vec<_> = p[0].tables.iter().map(|t| t.name.clone()).collect();
    names.sort();
    assert_eq!(names, ["n112_ric", "n112_rip"]);
    tab.run_backup("DELETE FROM n112_rip", Choice::Auto).await.unwrap();
    let e = env.last(&id);
    let parent = e.tables.iter().find(|t| t.name == "n112_rip").unwrap();
    assert_eq!(parent.rows, 1, "ONLY the parent's own rows");
    let out = env.restore(&env.request(&id, &e)).await;
    assert!(!out.tables.is_empty());
    assert_eq!(tab.rows("SELECT id, a FROM ONLY n112_rip ORDER BY id").await, [["1", "parent"]]);
    assert_eq!(tab.rows("SELECT id, a, b FROM n112_ric ORDER BY id").await, [["2", "child", "child-only-value"]]);
    tab.ok("DROP TABLE IF EXISTS n112_ric, n112_rip").await;
}

#[tokio::test]
async fn rows_mode_on_a_parent_covers_children() {
    let Some((env, id)) = pg().await else { return };
    let tab = env.tab(&id).await;
    tab.ok("DROP TABLE IF EXISTS n112_ric2, n112_rip2").await;
    tab.ok("CREATE TABLE n112_rip2 (id int PRIMARY KEY, a text)").await;
    tab.ok("CREATE TABLE n112_ric2 (b text) INHERITS (n112_rip2)").await;
    tab.ok("INSERT INTO n112_rip2 VALUES (1,'parent')").await;
    tab.ok("INSERT INTO n112_ric2 VALUES (2,'child','only')").await;
    tab.run_backup("DELETE FROM n112_rip2 WHERE id > 0", Choice::Auto).await.unwrap();
    let e = env.last(&id);
    assert!(e.has_table(Some("public"), "n112_ric2"), "{:?}", e.tables);
    let out = env.restore(&env.request(&id, &e)).await;
    assert!(!out.tables.is_empty());
    assert_eq!(tab.rows("SELECT id, a, b FROM n112_ric2").await, [["2", "child", "only"]]);
    assert_eq!(tab.rows("SELECT id FROM ONLY n112_rip2").await, [["1"]]);
    tab.ok("DROP TABLE IF EXISTS n112_ric2, n112_rip2").await;
}

#[tokio::test]
async fn partitioned_size_counts_partitions() {
    let Some((env, id)) = pg().await else { return };
    env.set_limit_before(1);
    let tab = env.tab(&id).await;
    tab.ok("DROP TABLE IF EXISTS n112_rpt").await;
    tab.ok("CREATE TABLE n112_rpt (id int, k int, pad text, PRIMARY KEY (id, k)) PARTITION BY RANGE (k)").await;
    tab.ok("CREATE TABLE n112_rpt_a PARTITION OF n112_rpt FOR VALUES FROM (0) TO (50)").await;
    tab.ok("CREATE TABLE n112_rpt_b PARTITION OF n112_rpt FOR VALUES FROM (50) TO (100)").await;
    tab.ok("INSERT INTO n112_rpt SELECT g, g % 100, repeat('x', 200) FROM generate_series(1, 30000) g").await;
    tab.ok("ANALYZE n112_rpt").await;
    let p = env.plan(&tab, &["DELETE FROM n112_rpt".into()]).await;
    assert!(p[0].total_bytes.unwrap_or(0) > 1024 * 1024, "{:?}", p[0]);
    assert!(p[0].too_big && p[0].needs_decision);
    // Each partition is backed up on its own (no rows read twice through the parent).
    let names: Vec<_> = p[0].tables.iter().map(|t| t.name.clone()).collect();
    assert!(names.contains(&"n112_rpt_a".to_string()) && names.contains(&"n112_rpt_b".to_string()), "{names:?}");
    tab.ok("DROP TABLE IF EXISTS n112_rpt").await;
}

// ---------------------------------------------------------------------------------------
// Outside changes aren't hidden by own changes
// ---------------------------------------------------------------------------------------

#[tokio::test]
async fn reads_dont_hide_outside_changes() {
    use db_client_lib::commands::backup::backup_drift_check_in;
    let Some((cfg, pw)) = pg_from_env() else { return };
    let env = Env::new();
    let id = env.add(cfg.clone(), pw.clone()).await;
    let outside = Env::new();
    let oid = outside.add(cfg, pw).await;
    let tab = env.tab(&id).await;
    let other = outside.tab(&oid).await;
    other.ok("DROP TABLE IF EXISTS n112_rd").await;
    other.ok("CREATE TABLE n112_rd (id int PRIMARY KEY)").await;
    other.ok("INSERT INTO n112_rd SELECT generate_series(1, 300)").await;
    let _ = backup_drift_check_in(&env.state, &id, None).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    tab.run_backup("SELECT count(*), max(length(relname)) FROM pg_class", Choice::Auto).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    other.ok("TRUNCATE n112_rd").await;
    let r = backup_drift_check_in(&env.state, &id, None).await.unwrap().expect("a report");
    let c = r.changes.iter().find(|c| c.table == "n112_rd").expect("listed");
    assert!(!c.own, "outside: {c:?}");
    assert!(r.unknown_own.is_empty());
    other.ok("DROP TABLE IF EXISTS n112_rd").await;
}

#[tokio::test]
async fn unknown_statements_are_named_not_absorbed() {
    use db_client_lib::commands::backup::backup_drift_check_in;
    let Some((cfg, pw)) = pg_from_env() else { return };
    let env = Env::new();
    let id = env.add(cfg.clone(), pw.clone()).await;
    let outside = Env::new();
    let oid = outside.add(cfg, pw).await;
    let tab = env.tab(&id).await;
    let other = outside.tab(&oid).await;
    other.ok("DROP TABLE IF EXISTS n112_rd2").await;
    other.ok("CREATE TABLE n112_rd2 (id int PRIMARY KEY)").await;
    other.ok("INSERT INTO n112_rd2 SELECT generate_series(1, 300)").await;
    let _ = backup_drift_check_in(&env.state, &id, None).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    // A statement whose tables can't be told (the user chose to run it without a backup).
    tab.run_backup("DO $$ BEGIN PERFORM 1; END $$", Choice::Skip).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    other.ok("TRUNCATE n112_rd2").await;
    let r = backup_drift_check_in(&env.state, &id, None).await.unwrap().expect("a report");
    let c = r.changes.iter().find(|c| c.table == "n112_rd2").expect("listed");
    assert!(!c.own, "shown as outside: {c:?}");
    assert_eq!(r.unknown_own.len(), 1, "with a note about the statement run here");
    other.ok("DROP TABLE IF EXISTS n112_rd2").await;
}

// ---------------------------------------------------------------------------------------
// Same connection, other address
// ---------------------------------------------------------------------------------------

#[test]
fn same_connection_other_address_is_another_place() {
    use db_client_lib::backup::model::Origin;
    let a = Origin { conn_id: "c1".into(), kind: Some(DbKind::Postgres), host: Some("staging.example".into()), port: Some(5432), database: Some("app".into()), file: None, via: None, user: None };
    assert!(a.same_place(&a.clone()));
    assert!(!a.same_place(&Origin { host: Some("prod.example".into()), ..a.clone() }));
    assert!(!a.same_place(&Origin { port: Some(5433), ..a.clone() }));
    assert!(!a.same_place(&Origin { database: Some("app2".into()), ..a.clone() }));
    let s = Origin { conn_id: "c2".into(), kind: Some(DbKind::Sqlite), host: None, port: None, database: None, file: Some("/a.db".into()), via: None, user: None };
    assert!(!s.same_place(&Origin { file: Some("/b.db".into()), ..s.clone() }));
    // A re-created connection to the same server is still the same place.
    assert!(a.same_place(&Origin { conn_id: "c9".into(), ..a.clone() }));
}

#[tokio::test]
async fn restore_after_address_change_asks_for_the_name() {
    let env = Env::new();
    let id = env.sqlite_conn().await;
    let tab = env.tab(&id).await;
    tab.ok("CREATE TABLE n112_ra (id INTEGER PRIMARY KEY, v TEXT)").await;
    tab.ok("INSERT INTO n112_ra VALUES (1,'a')").await;
    tab.run_backup("DELETE FROM n112_ra", Choice::Auto).await.unwrap();
    let e = env.last(&id);
    drop(tab);
    // The connection now points at another file.
    let mut cfg = env.state.store.get(&id).await.unwrap();
    let other = env.dir.join("n112_other.sqlite");
    rusqlite::Connection::open(&other).unwrap().execute_batch("CREATE TABLE n112_ra (id INTEGER PRIMARY KEY, v TEXT)").unwrap();
    cfg.file_path = Some(other.to_string_lossy().into_owned());
    env.state.store.upsert(cfg).await.unwrap();
    let p = env.preview(&env.request(&id, &e)).await;
    assert!(p.other_place.is_some());
    assert!(p.confirm_name.is_some());
    let err = db_client_lib::commands::backup::backup_restore_in(&env.state, &env.request(&id, &e)).await.unwrap_err();
    assert!(err.code.as_deref().is_some_and(|c| c.contains("CONFIRM")), "{err} {:?}", err.code);
}

// ---------------------------------------------------------------------------------------
// Undo keeps rows written after the restore by default, with a preview
// ---------------------------------------------------------------------------------------

#[tokio::test]
async fn undo_keeps_new_rows_and_previews() {
    use db_client_lib::commands::backup::{backup_undo_in, backup_undo_preview_in};
    let Some((env, id)) = pg().await else { return };
    let tab = env.tab(&id).await;
    tab.ok("DROP TABLE IF EXISTS n112_ru").await;
    tab.ok("CREATE TABLE n112_ru (id int PRIMARY KEY, v text)").await;
    tab.ok("INSERT INTO n112_ru SELECT g, 'v' FROM generate_series(1,10) g").await;
    tab.run_backup("DELETE FROM n112_ru WHERE id > 5", Choice::Auto).await.unwrap();
    let e = env.last(&id);
    let out = env.restore(&env.request(&id, &e)).await;
    let before = out.before_id.clone().unwrap();
    tab.ok("INSERT INTO n112_ru VALUES (100, 'new order after restore')").await;
    // Preview with deleting new rows: says how many go.
    let p = backup_undo_preview_in(&env.state, &id, &before, true).await.unwrap();
    let t = p.tables.iter().find(|t| t.name == "n112_ru").unwrap();
    assert!(t.new_rows.unwrap_or(0) >= 6, "{t:?}");
    assert!(p.delete_new_rows);
    let p = backup_undo_preview_in(&env.state, &id, &before, false).await.unwrap();
    assert!(!p.delete_new_rows);
    // Default: kept.
    backup_undo_in(&env.state, &id, &before, false, None, None, false).await.unwrap();
    assert_eq!(tab.rows("SELECT id FROM n112_ru WHERE id >= 100").await, [["100"]]);
    tab.ok("DROP TABLE IF EXISTS n112_ru").await;
}

// ---------------------------------------------------------------------------------------
// Rules, LIMIT without ORDER BY, triggers
// ---------------------------------------------------------------------------------------

#[tokio::test]
async fn rules_are_noted() {
    let Some((env, id)) = pg().await else { return };
    let tab = env.tab(&id).await;
    tab.ok("DROP TABLE IF EXISTS n112_rra, n112_rrb").await;
    tab.ok("CREATE TABLE n112_rra (id int PRIMARY KEY)").await;
    tab.ok("CREATE TABLE n112_rrb (id int PRIMARY KEY)").await;
    tab.ok("INSERT INTO n112_rra VALUES (1)").await;
    tab.ok("INSERT INTO n112_rrb VALUES (1),(2)").await;
    tab.ok("CREATE RULE n112_rule AS ON DELETE TO n112_rra DO ALSO DELETE FROM n112_rrb").await;
    let p = env.plan(&tab, &["DELETE FROM n112_rra WHERE id = 1".into()]).await;
    assert!(!p[0].notes.is_empty(), "{:?}", p[0]);
    tab.ok("DROP TABLE IF EXISTS n112_rra, n112_rrb").await;
}

#[tokio::test]
async fn mysql_limit_without_order_is_whole_table() {
    let Some((env, id)) = my().await else { return };
    let tab = env.tab(&id).await;
    tab.ok("DROP TABLE IF EXISTS n112_rl").await;
    tab.ok("CREATE TABLE n112_rl (id int PRIMARY KEY, v int)").await;
    tab.ok("INSERT INTO n112_rl VALUES (1,1),(2,1),(3,1)").await;
    let p = env.plan(&tab, &["UPDATE n112_rl SET v = 2 WHERE v = 1 LIMIT 2".into()]).await;
    assert_eq!(p[0].mode, Mode::Tables);
    let p = env.plan(&tab, &["UPDATE n112_rl SET v = 2 WHERE v = 1 ORDER BY id LIMIT 2".into()]).await;
    assert_eq!(p[0].mode, Mode::Rows);
    tab.ok("DROP TABLE IF EXISTS n112_rl").await;
}

// ---------------------------------------------------------------------------------------
// The net (PostgreSQL): tables changed that the backup doesn't cover
// ---------------------------------------------------------------------------------------

#[tokio::test]
async fn net_rule_writing_another_table_rolls_back_and_offers_it() {
    let Some((env, id)) = pg().await else { return };
    let tab = env.tab(&id).await;
    tab.ok("DROP TABLE IF EXISTS n112_rna, n112_rnb").await;
    tab.ok("CREATE TABLE n112_rna (id int PRIMARY KEY)").await;
    tab.ok("CREATE TABLE n112_rnb (id int PRIMARY KEY)").await;
    tab.ok("INSERT INTO n112_rna VALUES (1)").await;
    tab.ok("INSERT INTO n112_rnb VALUES (1),(2)").await;
    tab.ok("CREATE RULE n112_rule2 AS ON DELETE TO n112_rna DO ALSO DELETE FROM n112_rnb").await;
    let before = env.list(&id).len();
    let err = tab.run_backup("DELETE FROM n112_rna WHERE id = 1", Choice::Auto).await.unwrap_err();
    assert_eq!(err.code.as_deref(), Some("BACKUP_NOT_COVERED"), "{err}");
    let data = err.data.as_ref().unwrap().to_string();
    assert!(data.contains("n112_rnb"), "{data}");
    assert_eq!(tab.rows("SELECT count(*) FROM n112_rnb").await, [["2"]], "rolled back");
    assert_eq!(tab.rows("SELECT count(*) FROM n112_rna").await, [["1"]], "rolled back");
    assert_eq!(env.list(&id).len(), before, "the backup of a change that didn't happen goes");
    // Retry with the other table backed up too.
    db_client_lib::commands::query::execute_cover(&env.state, &tab.sid, "DELETE FROM n112_rna WHERE id = 1".into(), vec!["public.n112_rnb".into()])
        .await
        .unwrap();
    let e = env.last(&id);
    assert!(e.has_table(Some("public"), "n112_rnb") && e.has_table(Some("public"), "n112_rna"), "{:?}", e.tables);
    assert_eq!(tab.rows("SELECT count(*) FROM n112_rnb").await, [["0"]]);
    tab.ok("DROP TABLE IF EXISTS n112_rna, n112_rnb").await;
}

#[tokio::test]
async fn net_trigger_and_inside_transaction() {
    let Some((env, id)) = pg().await else { return };
    let tab = env.tab(&id).await;
    tab.ok("DROP TABLE IF EXISTS n112_rta, n112_rtb").await;
    tab.ok("DROP FUNCTION IF EXISTS n112_rtf() CASCADE").await;
    tab.ok("CREATE TABLE n112_rta (id int PRIMARY KEY)").await;
    tab.ok("CREATE TABLE n112_rtb (id int PRIMARY KEY, n int)").await;
    tab.ok("INSERT INTO n112_rta VALUES (1),(2)").await;
    tab.ok("INSERT INTO n112_rtb VALUES (1, 0)").await;
    tab.ok("CREATE FUNCTION n112_rtf() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN UPDATE n112_rtb SET n = n + 1; RETURN OLD; END $$").await;
    tab.ok("CREATE TRIGGER n112_rtt AFTER DELETE ON n112_rta FOR EACH ROW EXECUTE FUNCTION n112_rtf()").await;
    // Inside the user's own transaction (manual commit): only this statement goes back.
    let run = |sql: &'static str| execute_with(&env.state, &tab.sid, sql.into(), None, None, true, None, Choice::Auto);
    run("INSERT INTO n112_rta VALUES (3)").await.unwrap();
    let err = run("DELETE FROM n112_rta WHERE id = 1").await.unwrap_err();
    assert_eq!(err.code.as_deref(), Some("BACKUP_NOT_COVERED"), "{err}");
    let tx = db_client_lib::commands::query::tx_status_in(&env.state, &tab.sid, false).await.unwrap();
    assert_eq!(tx.status, TxStatus::Active, "the user's transaction is still usable");
    assert_eq!(tab.rows("SELECT count(*) FROM n112_rta").await, [["3"]], "the earlier insert is kept");
    tx_end_in(&env.state, &tab.sid, false, None).await.unwrap();
    tab.ok("DROP TABLE IF EXISTS n112_rta, n112_rtb").await;
    tab.ok("DROP FUNCTION IF EXISTS n112_rtf() CASCADE").await;
}

/// The counts the net relies on are visible inside the transaction right away.
#[tokio::test]
async fn net_counts_visible_in_the_transaction() {
    let Some((env, id)) = pg().await else { return };
    let tab = env.tab(&id).await;
    tab.ok("DROP TABLE IF EXISTS n112_rx").await;
    tab.ok("CREATE TABLE n112_rx (id int PRIMARY KEY)").await;
    tab.ok("INSERT INTO n112_rx VALUES (1),(2),(3)").await;
    tab.ok("BEGIN").await;
    tab.ok("DELETE FROM n112_rx WHERE id < 3").await;
    tab.ok("UPDATE n112_rx SET id = 4").await;
    assert_eq!(tab.rows("SELECT n_tup_upd, n_tup_del FROM pg_stat_xact_user_tables WHERE relname = 'n112_rx'").await, [["1", "2"]]);
    tab.ok("ROLLBACK").await;
    tab.ok("DROP TABLE IF EXISTS n112_rx").await;
}

// ---------------------------------------------------------------------------------------
// A lost backup key is a state of its own, not a silent new key
// ---------------------------------------------------------------------------------------

#[tokio::test]
async fn lost_key_is_reported_and_old_backups_set_aside() {
    use db_client_lib::commands::backup::{backup_key_state_in, backup_set_aside_delete_in, backup_start_over_in};
    let env = Env::new();
    let id = env.sqlite_conn().await;
    {
        let tab = env.tab(&id).await;
        tab.ok("CREATE TABLE n112_rk (id INTEGER PRIMARY KEY, v TEXT)").await;
        tab.ok("INSERT INTO n112_rk VALUES (1,'a'),(2,'b')").await;
        tab.run_backup("DELETE FROM n112_rk WHERE id = 1", Choice::Auto).await.unwrap();
    }
    assert!(!backup_key_state_in(&env.state).await.unwrap().lost);
    // The keychain item goes; the app starts again.
    env.state.secrets.update(&[("#backup-key".into(), None)]).unwrap();
    let again = Env::at(env.dir.clone());
    let tab = again.tab(&id).await;
    let err = tab.run_backup("DELETE FROM n112_rk", Choice::Auto).await.unwrap_err();
    assert_eq!(err.code.as_deref(), Some("BACKUP_FAILED"), "{err}");
    let data = err.data.as_ref().unwrap();
    assert_eq!(data["causeCode"], "BACKUP_KEY_LOST", "the right reason: {data}");
    assert_eq!(tab.rows("SELECT count(*) FROM n112_rk").await, [["1"]], "didn't run");
    assert!(again.state.secrets.get_password("#backup-key").unwrap().is_none(), "no key made behind the user's back");
    let st = backup_key_state_in(&again.state).await.unwrap();
    assert!(st.lost && st.set_aside.is_empty());
    // "Set the old backups aside and start over".
    let st = backup_start_over_in(&again.state).await.unwrap();
    assert!(!st.lost);
    assert_eq!(st.set_aside.len(), 1);
    assert!(st.set_aside[0].files >= 1 && st.set_aside[0].bytes > 0, "{:?}", st.set_aside);
    tab.run_backup("DELETE FROM n112_rk", Choice::Auto).await.unwrap();
    assert!(again.state.secrets.get_password("#backup-key").unwrap().is_some());
    assert_eq!(again.list(&id).len(), 1, "a fresh start");
    let st = backup_set_aside_delete_in(&again.state, st.set_aside[0].name.clone()).await.unwrap();
    assert!(st.set_aside.is_empty());
}

// ---------------------------------------------------------------------------------------
// MySQL table swap keeps foreign keys whole, leaves nothing behind, agents can't see it
// ---------------------------------------------------------------------------------------

#[tokio::test]
async fn mysql_swap_keeps_fk_rules_and_cleans_up() {
    use db_client_lib::backup::restore::Method;
    let Some((env, id)) = my().await else { return };
    let tab = env.tab(&id).await;
    tab.ok("DROP TABLE IF EXISTS n112_rchi, n112_rpar").await;
    tab.ok("CREATE TABLE n112_rpar (id int PRIMARY KEY, v varchar(10), n int) ENGINE=InnoDB").await;
    tab.ok("CREATE TABLE n112_rchi (id int PRIMARY KEY, p int, CONSTRAINT n112_rfk FOREIGN KEY (p) REFERENCES n112_rpar(id) ON DELETE CASCADE ON UPDATE CASCADE) ENGINE=InnoDB").await;
    tab.ok("INSERT INTO n112_rpar VALUES (1,'a',1),(2,'b',2)").await;
    tab.ok("INSERT INTO n112_rchi VALUES (1,1),(2,2)").await;
    tab.run_backup("ALTER TABLE n112_rpar DROP COLUMN n", Choice::Auto).await.unwrap();
    let e = env.last(&id);
    tab.ok("INSERT INTO n112_rpar VALUES (3,'later')").await;
    let req = env.request(&id, &e);
    let p = env.preview(&req).await;
    let t = p.tables.iter().find(|t| t.name == "n112_rpar").unwrap();
    assert_eq!(t.method, Method::Rebuild, "{t:?}");
    // Other MySQL restore tests run at the same time and have intermediate tables of their
    // own for a moment: only the tables that appear during this restore count, and they must
    // be gone (a table another test made goes within seconds).
    let dbc = "SELECT TABLE_NAME FROM information_schema.TABLES WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME LIKE '\\_\\_dbc\\_%'";
    let before: std::collections::HashSet<Vec<String>> = tab.rows(dbc).await.into_iter().collect();
    env.restore(&req).await;
    let mut ours: Vec<Vec<String>> = tab.rows(dbc).await.into_iter().filter(|r| !before.contains(r)).collect();
    for _ in 0..50 {
        if ours.is_empty() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        let now: std::collections::HashSet<Vec<String>> = tab.rows(dbc).await.into_iter().collect();
        ours.retain(|r| now.contains(r));
    }
    assert!(ours.is_empty(), "intermediate tables left: {ours:?}");
    assert_eq!(tab.rows("SELECT id, v, n FROM n112_rpar ORDER BY id").await, [["1", "a", "1"], ["2", "b", "2"], ["3", "later", "∅"]], "rows added since are carried over");
    let rules = tab
        .rows("SELECT REFERENCED_TABLE_NAME, DELETE_RULE, UPDATE_RULE FROM information_schema.REFERENTIAL_CONSTRAINTS WHERE CONSTRAINT_SCHEMA = DATABASE() AND TABLE_NAME = 'n112_rchi'")
        .await;
    assert_eq!(rules, [["n112_rpar", "CASCADE", "CASCADE"]], "the foreign key as defined, ON UPDATE too");
    // A crash leaves a recorded table: cleaned at the next start. One not recorded stays.
    tab.ok("CREATE TABLE __dbc_restore_0123456789 (id int)").await;
    tab.ok("CREATE TABLE __dbc_restore_notours (id int)").await;
    db_client_lib::backup::restore::note_leftover(&env.state.backups, &id, None, "dbclient", "__dbc_restore_0123456789", true);
    db_client_lib::backup::restore::clean_leftovers(&env.state).await;
    let left = tab
        .rows("SELECT TABLE_NAME FROM information_schema.TABLES WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME IN ('__dbc_restore_0123456789', '__dbc_restore_notours')")
        .await;
    assert_eq!(left, [["__dbc_restore_notours"]]);
    tab.ok("DROP TABLE __dbc_restore_notours").await;
    tab.ok("DROP TABLE IF EXISTS n112_rchi, n112_rpar").await;
}

#[test]
fn agents_cant_touch_restore_tables() {
    use db_client_lib::agent::guard::{mongo, sql};
    for d in [sql::Dialect::Mysql, sql::Dialect::Postgres, sql::Dialect::Sqlite] {
        assert!(sql::check_read(d, "SELECT * FROM __dbc_restore_0123456789").is_err(), "{d:?}");
        assert!(sql::check_read(d, "SELECT * FROM x JOIN \"__DBC_old_0123456789\" y ON true").is_err(), "{d:?}");
        assert!(sql::check_write(d, "DELETE FROM __dbc_old_0123456789").is_err(), "{d:?}");
        assert!(sql::check_read(d, "SELECT '__dbc_restore_' AS label").is_ok(), "{d:?}: a string is no table");
    }
    assert!(mongo::check_statement("db.__dbc_restore_abc.find({})").is_err());
    assert!(mongo::check_statement("db.orders.aggregate([{\"$lookup\": {\"from\": \"__dbc_restore_abc\", \"localField\": \"a\", \"foreignField\": \"b\", \"as\": \"c\"}}])").is_err());
    assert!(mongo::write_shape("db.__dbc_restore_abc.deleteMany({})").is_err());
}

// ---------------------------------------------------------------------------------------
// "Run SQL File" and the imports that empty / replace back up first
// ---------------------------------------------------------------------------------------

#[tokio::test]
async fn sql_file_statements_are_backed_up() {
    use db_client_lib::commands::backup::FileHook;
    use db_client_lib::transfer::job::{Decision, Job, Quiet};
    use db_client_lib::transfer::sqlfile::{run_hooked, SqlFileRequest};
    let env = Env::new();
    let id = env.sqlite_conn().await;
    {
        let tab = env.tab(&id).await;
        tab.ok("CREATE TABLE n112_rf (id INTEGER PRIMARY KEY, v TEXT)").await;
        tab.ok("INSERT INTO n112_rf VALUES (1,'a'),(2,'b'),(3,'c')").await;
    }
    let file = env.dir.join("n112_script.sql");
    std::fs::write(&file, "UPDATE n112_rf SET v = 'x' WHERE id = 1;\nINSERT INTO n112_rf VALUES (4,'d');\nDELETE FROM n112_rf;\n").unwrap();
    let cfg = env.state.store.get(&id).await.unwrap();
    let conn = env.state.open_dedicated(&id, None).await.unwrap();
    let rel = conn.relational().unwrap().clone();
    let job = Job::new("n112", std::sync::Arc::new(Quiet(Decision::Abort)));
    let hook = FileHook::new(&env.state, env.state.saved(&cfg.id).await.unwrap(), rel.clone(), None, Choice::Auto, "n112_script.sql".into(), Some(job.clone()), true, false);
    let req: SqlFileRequest = serde_json::from_value(serde_json::json!({ "path": file.to_string_lossy() })).unwrap();
    let out = run_hooked(rel, DbKind::Sqlite, &req, &job, Some(&hook)).await.unwrap();
    assert_eq!(out.rows, 3);
    // One backup per run, the table as it was before the
    // file's first change to it (the UPDATE); the later statements on it need nothing more.
    let list = env.list(&id);
    assert_eq!(list.len(), 1, "one backup for the run: {list:?}");
    assert!(list[0].tables.iter().any(|t| t.name == "n112_rf" && t.rows == 3), "{:?}", list[0].tables);
    let text = rows_text(&env, &list[0]);
    assert!(text.contains("\"a\"") && !text.contains("\"x\""), "before the UPDATE: {text}");
    let _ = conn.base().close().await;
}

#[tokio::test]
async fn import_replacing_backs_up_collections_and_keys() {
    use db_client_lib::backup::model::Op;
    use db_client_lib::commands::backup::{backup_colls, before_redis};
    if let Some((cfg, pw, url)) = mongo_from_env() {
        let env = Env::new();
        let id = env.add(cfg, pw).await;
        let client = mongodb::Client::with_uri_str(&url).await.unwrap();
        let coll = client.database("n112_rimp").collection::<mongodb::bson::Document>("c");
        coll.drop().await.ok();
        coll.insert_many(vec![mongodb::bson::doc! {"_id": 1, "v": "a"}, mongodb::bson::doc! {"_id": 2, "v": "b"}]).await.unwrap();
        let e = backup_colls(&env.state, db_client_lib::state::By::Open(&env.state.store.get(&id).await.unwrap()), "n112_rimp", Some(vec!["c".into()]), Op::Import, None, Choice::Auto).await.unwrap().unwrap();
        assert!(e.tables.iter().any(|t| t.name == "c" && t.rows == 2), "{:?}", e.tables);
        client.database("n112_rimp").drop().await.unwrap();
    }
    if let Some((cfg, pw, url)) = redis_from_env() {
        let env = Env::new();
        let id = env.add(cfg, pw).await;
        let tab_conn = env.state.open_dedicated(&id, None).await.unwrap();
        let kv = tab_conn.key_value().unwrap().clone();
        let _ = url;
        let db: u32 = 13;
        kv.command(db, "SET n112_rimp:a 1").await.unwrap();
        let e = before_redis(&env.state, &env.state.store.get(&id).await.unwrap(), &kv, db, None, false, Op::Import, None, Choice::Auto).await.unwrap().unwrap();
        assert!(e.size > 0);
        assert!(e.tables.iter().map(|t| t.rows).sum::<u64>() >= 1, "the database's keys are in the backup: {:?}", e.tables);
        kv.command(db, "DEL n112_rimp:a").await.unwrap();
        let _ = tab_conn.base().close().await;
    }
}

// ---------------------------------------------------------------------------------------
// An exported backup goes back into an empty database as it was
// ---------------------------------------------------------------------------------------

async fn export_round_trip(env: &Env, id: &str, setup: &[&str], table: &str, check: &str, session: Option<&str>) {
    use db_client_lib::transfer::job::{Decision, Job, Quiet};
    use db_client_lib::transfer::sqlfile::{run, SqlFileRequest};
    let tab = env.tab(id).await;
    tab.ok(&format!("DROP TABLE IF EXISTS {table}")).await;
    for s in setup {
        tab.ok(s).await;
    }
    let before = tab.rows(check).await;
    tab.run_backup(&format!("DROP TABLE {table}"), Choice::Auto).await.unwrap();
    let e = env.last(id);
    let path = env.dir.join(format!("{table}.sql"));
    let out = db_client_lib::commands::backup::backup_export_in(&env.state, id, &e.id, &path.to_string_lossy()).await.unwrap();
    let file = out.files[0].clone();
    // Into the (now empty) database, on a session in another time zone.
    let conn = env.state.open_dedicated(id, None).await.unwrap();
    let rel = conn.relational().unwrap().clone();
    if let Some(s) = session {
        rel.execute(s, 0).await.unwrap();
    }
    let job = Job::new("n112", std::sync::Arc::new(Quiet(Decision::Abort)));
    let req: SqlFileRequest = serde_json::from_value(serde_json::json!({ "path": file })).unwrap();
    run(rel, e.kind, &req, &job).await.unwrap_or_else(|e| panic!("import: {e}"));
    let _ = conn.base().close().await;
    assert_eq!(tab.rows(check).await, before, "{table}");
    tab.ok(&format!("DROP TABLE IF EXISTS {table}")).await;
}

#[tokio::test]
async fn export_goes_back_postgres() {
    let Some((env, id)) = pg().await else { return };
    export_round_trip(
        &env,
        &id,
        &[
            "CREATE TABLE n112_rex (id int GENERATED ALWAYS AS IDENTITY PRIMARY KEY, v text, g int GENERATED ALWAYS AS (length(v)) STORED, at timestamptz DEFAULT now())",
            "INSERT INTO n112_rex (v) VALUES ('a'), ('bb'), ('ccc')",
            "DELETE FROM n112_rex WHERE id = 2",
        ],
        "n112_rex",
        "SELECT id, v, g, extract(epoch FROM at)::bigint FROM n112_rex ORDER BY id",
        None,
    )
    .await;
}

#[tokio::test]
async fn export_goes_back_mysql() {
    let Some((env, id)) = my().await else { return };
    export_round_trip(
        &env,
        &id,
        &[
            "CREATE TABLE n112_rex (id int AUTO_INCREMENT PRIMARY KEY, v varchar(10), g int AS (CHAR_LENGTH(v)) STORED, \
             at timestamp DEFAULT CURRENT_TIMESTAMP, t timestamp NULL, b5 bit(5), b64 bit(64))",
            "INSERT INTO n112_rex (v, t, b5, b64) VALUES ('a', '2024-01-02 03:04:05', b'10101', ~0), ('bb', '2024-06-07 08:09:10', b'0', NULL)",
        ],
        "n112_rex",
        "SELECT id, v, g, UNIX_TIMESTAMP(at), UNIX_TIMESTAMP(t), HEX(b5), HEX(b64) FROM n112_rex ORDER BY id",
        Some("SET time_zone = '+05:00'"),
    )
    .await;
}
