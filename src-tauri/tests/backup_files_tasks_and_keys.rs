//! The backup before changes (1.12.0): MySQL types and triggers on restore, undo, temporary
//! tables, transactions ended by closing a tab, the usage and its limit, keys after "start over",
//! SQL files and scheduled scripts (once per table per run), stale statistics. Temporary objects:
//! `n112_s…`.
#![allow(clippy::disallowed_methods)] // tokio::spawn / tokio::test in tests
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

mod backup_common;

use backup_common::*;
use db_client_lib::backup::before::Choice;

fn rows_text(env: &Env, e: &db_client_lib::backup::model::Entry) -> String {
    env.read_all(e)
        .iter()
        .filter_map(|r| if let db_client_lib::backup::format::Rec::Rows(r) = r { Some(format!("{r:?}")) } else { None })
        .collect::<Vec<_>>()
        .join(" ")
}

async fn pg() -> Option<(Env, String)> {
    let (cfg, pw) = pg_from_env()?;
    let env = Env::new();
    let id = env.add(cfg, pw).await;
    Some((env, id))
}

#[allow(dead_code)]
async fn my() -> Option<(Env, String)> {
    let (cfg, pw) = mysql_from_env()?;
    let env = Env::new();
    let id = env.add(cfg, pw).await;
    Some((env, id))
}

#[allow(dead_code)]
async fn my_root() -> Option<(Env, String)> {
    let (mut cfg, _) = mysql_from_env()?;
    let root = std::env::var("TEST_MYSQL_ROOT_URL").ok().filter(|u| !u.is_empty())?;
    let (base, _) = root.split_once('?').unwrap_or((&root, ""));
    let opts = mysql_async::Opts::from_url(base).ok()?;
    cfg.user = opts.user().map(str::to_owned);
    cfg.database = Some("dbclient".into());
    let env = Env::new();
    let id = env.add(cfg, opts.pass().map(str::to_owned)).await;
    Some((env, id))
}

// ---- The PostgreSQL check after the statement isn't switched off by words ------------

/// A rule deletes from another table; the statement has `CASE … END`, a column named
/// `database`, or `COMMIT` in a string. Each one must come back BACKUP_NOT_COVERED.
#[tokio::test]
async fn words_in_the_statement_dont_skip_the_check() {
    let Some((env, id)) = pg().await else { return };
    let tab = env.tab(&id).await;
    tab.ok("DROP TABLE IF EXISTS n112_sw1, n112_sw2").await;
    tab.ok("CREATE TABLE n112_sw1 (id int PRIMARY KEY, database text, note text)").await;
    tab.ok("CREATE TABLE n112_sw2 (id int PRIMARY KEY)").await;
    tab.ok("INSERT INTO n112_sw1 VALUES (1, 'x', 'n')").await;
    tab.ok("INSERT INTO n112_sw2 VALUES (1), (2)").await;
    tab.ok("CREATE RULE n112_swr AS ON UPDATE TO n112_sw1 DO ALSO DELETE FROM n112_sw2").await;
    for sql in [
        "UPDATE n112_sw1 SET database = 'y' WHERE id = 1",
        "UPDATE n112_sw1 SET note = CASE WHEN id = 1 THEN 'a' ELSE 'b' END WHERE id = 1",
        "UPDATE n112_sw1 SET note = 'COMMIT; END; VACUUM' WHERE id = 1",
    ] {
        let err = tab.run_backup(sql, Choice::Auto).await.unwrap_err();
        assert_eq!(err.code.as_deref(), Some("BACKUP_NOT_COVERED"), "{sql}: {err}");
        assert!(err.data.as_ref().unwrap().to_string().contains("n112_sw2"), "{sql}");
        assert_eq!(tab.rows("SELECT count(*) FROM n112_sw2").await, [["2"]], "{sql}: rolled back");
    }
    tab.ok("DROP TABLE IF EXISTS n112_sw1, n112_sw2").await;
}

// ---- MySQL BIT and the other MySQL types round trip -----------------------------------

/// BIT(1/5/64), SET, ENUM, YEAR, POINT, BINARY / VARBINARY with trailing 0x00,
/// DECIMAL(65,30), BIGINT UNSIGNED max. Back up, change every column, restore in place: the
/// values are back byte for byte (compared as HEX / text by the server).
#[tokio::test]
async fn mysql_types_round_trip() {
    let Some((env, id)) = my().await else { return };
    let tab = env.tab(&id).await;
    tab.ok("DROP TABLE IF EXISTS n112_sty").await;
    tab.ok(
        "CREATE TABLE n112_sty (id int PRIMARY KEY, b1 bit(1), b5 bit(5), b64 bit(64), st set('a','b','c'), en enum('x','y'), \
         yr year, pt point, bn binary(4), vb varbinary(8), dc decimal(65,30), ub bigint unsigned, v int)",
    )
    .await;
    tab.ok(
        "INSERT INTO n112_sty VALUES \
         (1, b'1', b'10101', b'1111111111111111111111111111111111111111111111111111111111111111', 'a,c', 'y', 1901, \
          ST_GeomFromText('POINT(1.5 -2)'), 0x0100, 0x00ff0000, 12345678901234567890123456789012345.123456789012345678901234567890, 18446744073709551615, 0), \
         (2, b'0', b'00000', b'0', '', 'x', 2155, ST_GeomFromText('POINT(0 0)'), 0x00000000, 0x00, -0.000000000000000000000000000001, 0, 0), \
         (3, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, 0)",
    )
    .await;
    let q = "SELECT id, HEX(b1), HEX(b5), HEX(b64), st, en, yr, HEX(ST_AsWKB(pt)), HEX(bn), HEX(vb), CAST(dc AS CHAR), CAST(ub AS CHAR) FROM n112_sty ORDER BY id";
    let before = tab.rows(q).await;
    tab.run_backup("UPDATE n112_sty SET v = 1", Choice::Auto).await.unwrap();
    let e = env.last(&id);
    tab.ok(
        "UPDATE n112_sty SET b1 = b'0', b5 = b'1', b64 = b'1', st = 'b', en = 'x', yr = 2000, pt = ST_GeomFromText('POINT(9 9)'), \
         bn = 0x01, vb = 0x01, dc = 1, ub = 1, v = 2",
    )
    .await;
    let out = env.restore(&env.request(&id, &e)).await;
    assert!(!out.tables.is_empty());
    assert_eq!(tab.rows(q).await, before, "every type back as it was");
    assert_eq!(tab.rows("SELECT v FROM n112_sty ORDER BY id").await, [["0"], ["0"], ["0"]], "as before the backed-up UPDATE");
    tab.ok("DROP TABLE IF EXISTS n112_sty").await;
}

// ---- MySQL tables with row triggers are swapped, not merged in place -----------------

async fn mysql_root(sql: &str) -> bool {
    use mysql_async::prelude::Queryable;
    let Some(root) = std::env::var("TEST_MYSQL_ROOT_URL").ok().filter(|u| !u.is_empty()) else { return false };
    let (base, _) = root.split_once('?').unwrap_or((&root, ""));
    let pool = mysql_async::Pool::new(mysql_async::Opts::from_url(base).unwrap());
    let mut c = pool.get_conn().await.unwrap();
    c.query_drop(sql).await.unwrap();
    drop(c);
    pool.disconnect().await.unwrap();
    true
}

/// The usual `BEFORE UPDATE … SET NEW.updated_at = NOW(6)`. The restore succeeds,
/// `updated_at` is the backup's, the trigger is still there and still works; the preview
/// says why the table is swapped and that it isn't atomic.
#[tokio::test]
async fn mysql_updated_at_trigger_restores() {
    // As root: the test account may not create triggers (binary logging on); the swap
    // creates them again on the new table.
    let Some((env, id)) = my_root().await else {
        skipped("mysql_updated_at_trigger_restores", "needs TEST_MYSQL_URL and TEST_MYSQL_ROOT_URL (creating triggers needs root)");
        return;
    };
    let tab = env.tab(&id).await;
    tab.ok("DROP TABLE IF EXISTS n112_smt").await;
    tab.ok("CREATE TABLE n112_smt (id int PRIMARY KEY, v varchar(10), updated_at datetime(6))").await;
    tab.ok("INSERT INTO n112_smt VALUES (1,'a','2020-01-01 00:00:00'),(2,'b','2020-01-02 00:00:00')").await;
    if !mysql_root("CREATE TRIGGER n112_smt_upd BEFORE UPDATE ON dbclient.n112_smt FOR EACH ROW SET NEW.updated_at = NOW(6)").await {
        tab.ok("DROP TABLE IF EXISTS n112_smt").await;
        return;
    }
    tab.run_backup("UPDATE n112_smt SET v = 'x'", Choice::Auto).await.unwrap();
    let e = env.last(&id);
    assert_ne!(tab.rows("SELECT updated_at FROM n112_smt WHERE id = 1").await[0][0], "2020-01-01 00:00:00.000000");
    let p = env.preview(&env.request(&id, &e)).await;
    let t = &p.tables[0];
    assert_eq!(t.method, db_client_lib::backup::restore::Method::Rebuild, "{t:?}");
    assert_eq!(t.swap_reason.as_deref(), Some("triggers"));
    assert!(t.triggers_fire.is_empty(), "nothing fires while the new table is filled");
    assert!(!p.atomic, "the preview says it isn't one transaction");
    assert!(p.lock_secs >= 1);
    env.restore(&env.request(&id, &e)).await;
    assert_eq!(
        tab.rows("SELECT id, v, CAST(updated_at AS CHAR) FROM n112_smt ORDER BY id").await,
        [["1", "a", "2020-01-01 00:00:00.000000"], ["2", "b", "2020-01-02 00:00:00.000000"]],
        "the backup's values, updated_at included"
    );
    let trig = tab.rows("SELECT TRIGGER_NAME FROM information_schema.TRIGGERS WHERE EVENT_OBJECT_TABLE = 'n112_smt'").await;
    assert_eq!(trig, [["n112_smt_upd"]], "the trigger is back");
    tab.ok("UPDATE n112_smt SET v = 'y' WHERE id = 1").await;
    let u = tab.rows("SELECT CAST(updated_at AS CHAR) FROM n112_smt WHERE id = 1").await;
    assert_ne!(u[0][0], "2020-01-01 00:00:00.000000", "and it still works");
    tab.ok("DROP TABLE IF EXISTS n112_smt").await;
}

// ---- Deleting new rows on undo needs the confirmed count, checked in the backend ------

#[tokio::test]
async fn undo_delete_needs_the_confirmed_count() {
    use db_client_lib::commands::backup::{backup_undo_in, backup_undo_preview_in};
    let Some((env, id)) = pg().await else { return };
    let tab = env.tab(&id).await;
    tab.ok("DROP TABLE IF EXISTS n112_su").await;
    tab.ok("CREATE TABLE n112_su (id int PRIMARY KEY, v text)").await;
    tab.ok("INSERT INTO n112_su SELECT g, 'v' FROM generate_series(1,10) g").await;
    tab.run_backup("DELETE FROM n112_su WHERE id > 5", Choice::Auto).await.unwrap();
    let e = env.last(&id);
    let before = env.restore(&env.request(&id, &e)).await.before_id.unwrap();
    tab.ok("INSERT INTO n112_su VALUES (100, 'new')").await;
    let p = backup_undo_preview_in(&env.state, &id, &before, true).await.unwrap();
    let n = db_client_lib::backup::restore::rows_to_delete(&p);
    assert_eq!(n, 6, "rows 6..10 (put back by the restore) and 100 aren't in the 'before restore' backup");
    let count = || async { tab.rows("SELECT count(*) FROM n112_su").await };
    // No count: refused.
    let err = backup_undo_in(&env.state, &id, &before, true, None, None, false).await.unwrap_err();
    assert_eq!(err.code.as_deref(), Some("BACKUP_CONFIRM_ROWS"), "{err}");
    assert_eq!(count().await, [["11"]], "nothing changed");
    // A count from before another row came: refused.
    tab.ok("INSERT INTO n112_su VALUES (101, 'newer')").await;
    let err = backup_undo_in(&env.state, &id, &before, true, None, Some(n), false).await.unwrap_err();
    assert_eq!(err.code.as_deref(), Some("BACKUP_CONFIRM_ROWS"), "{err}");
    assert_eq!(count().await, [["12"]], "nothing changed");
    // The current count: done.
    backup_undo_in(&env.state, &id, &before, true, None, Some(n + 1), false).await.unwrap();
    assert_eq!(count().await, [["5"]]);
    tab.ok("DROP TABLE IF EXISTS n112_su").await;
}

// ---- Temporary tables aren't backed up, in both modes, and the plan says so -----------

async fn temp_table_not_backed_up(env: &Env, id: &str, create: &str) {
    use db_client_lib::backup::before::{Mode, Note};
    let tab = env.tab(id).await;
    tab.ok(create).await;
    tab.ok("INSERT INTO n112_stmp VALUES (1, 'a'), (2, 'b'), (3, 'c')").await;
    let before = env.list(id).len();
    for sql in ["DELETE FROM n112_stmp WHERE id = 1", "DELETE FROM n112_stmp"] {
        let plans = env.plan(&tab, &[sql.to_owned()]).await;
        assert_eq!(plans[0].mode, Mode::None, "{sql}: {:?}", plans[0]);
        assert!(plans[0].tables.is_empty(), "{sql}");
        assert_eq!(plans[0].notes, [Note::Temporary { table: "n112_stmp".into() }], "{sql}");
        tab.run_backup(sql, Choice::Auto).await.unwrap_or_else(|e| panic!("{sql}: {e} {:?}", e.code));
    }
    assert_eq!(tab.rows("SELECT count(*) FROM n112_stmp").await, [["0"]]);
    assert_eq!(env.list(id).len(), before, "no backup of a temporary table");
}

#[tokio::test]
async fn temporary_tables_postgres() {
    let Some((env, id)) = pg().await else { return };
    temp_table_not_backed_up(&env, &id, "CREATE TEMP TABLE n112_stmp (id int PRIMARY KEY, v text)").await;
}

#[tokio::test]
async fn temporary_tables_mysql() {
    let Some((env, id)) = my().await else { return };
    temp_table_not_backed_up(&env, &id, "CREATE TEMPORARY TABLE n112_stmp (id int PRIMARY KEY, v varchar(5))").await;
}

#[tokio::test]
async fn temporary_tables_sqlite() {
    let env = Env::new();
    let id = env.sqlite_conn().await;
    temp_table_not_backed_up(&env, &id, "CREATE TEMP TABLE n112_stmp (id int PRIMARY KEY, v text)").await;
}

// ---- A manual-commit transaction ended by closing the tab, disconnecting or a crash ----

#[tokio::test]
async fn open_transaction_closed_tab_disconnect_crash() {
    use db_client_lib::backup::model::ChangeOutcome;
    use db_client_lib::commands::query::execute_with;
    let Some((env, id)) = pg().await else { return };
    let setup = env.tab(&id).await;
    setup.ok("DROP TABLE IF EXISTS n112_stx").await;
    setup.ok("CREATE TABLE n112_stx (id int PRIMARY KEY, v text)").await;
    setup.ok("INSERT INTO n112_stx VALUES (1, 'orig')").await;
    let outcome = |e: &str| env.list(&id).into_iter().find(|x| x.id == e).unwrap().outcome;
    // In a manual-commit transaction: pending while it's open.
    let in_tx = |sid: String| {
        let state = &env.state;
        async move { execute_with(state, &sid, "UPDATE n112_stx SET v = 'x' WHERE id = 1".into(), None, None, true, None, Choice::Auto).await.unwrap() }
    };
    // 1. The tab is closed: the server rolls back; the backup says so.
    let tab = env.tab(&id).await;
    in_tx(tab.sid.clone()).await;
    let a = env.last(&id).id;
    assert_eq!(outcome(&a), Some(ChangeOutcome::Pending));
    env.state.close_session(&tab.sid).await.unwrap();
    assert_eq!(outcome(&a), Some(ChangeOutcome::RolledBack), "closing the tab");
    // 2. The connection is dropped (all its tabs).
    let tab = env.tab(&id).await;
    in_tx(tab.sid.clone()).await;
    let b = env.last(&id).id;
    env.state.disconnect(&id).await;
    assert_eq!(outcome(&b), Some(ChangeOutcome::RolledBack), "disconnecting");
    let check = env.tab(&id).await;
    assert_eq!(check.rows("SELECT v FROM n112_stx").await, [["orig"]], "the server rolled back");
    // 3. The app ends without the transaction ending (crash): uncertain at the next start.
    let tab = env.tab(&id).await;
    in_tx(tab.sid.clone()).await;
    let c = env.last(&id).id;
    assert_eq!(outcome(&c), Some(ChangeOutcome::Pending), "still pending in this run");
    let again = Env::at(env.dir.clone());
    let after = again.state.backups.store.list(&id).unwrap();
    assert_eq!(after.iter().find(|x| x.id == c).unwrap().outcome, Some(ChangeOutcome::Uncertain), "the next start");
    assert_eq!(after.iter().find(|x| x.id == a).unwrap().outcome, Some(ChangeOutcome::RolledBack));
    env.state.close_session(&tab.sid).await.unwrap();
    // Committed: no mark.
    let tab = env.tab(&id).await;
    in_tx(tab.sid.clone()).await;
    let d = env.last(&id).id;
    db_client_lib::commands::query::tx_end_in(&env.state, &tab.sid, true, None).await.unwrap();
    assert_eq!(outcome(&d), None);
    env.state.disconnect(&id).await;
    let tab = env.tab(&id).await;
    tab.ok("DROP TABLE IF EXISTS n112_stx").await;
}

// ---- Over the total limit with only protected backups left: said in the usage ----------

#[tokio::test]
async fn usage_says_when_the_limit_cant_be_kept() {
    use db_client_lib::commands::backup::backup_usage_in;
    let env = Env::new();
    let id = env.sqlite_conn().await;
    let tab = env.tab(&id).await;
    tab.ok("CREATE TABLE n112_sbig (b blob)").await;
    for _ in 0..12 {
        tab.ok("INSERT INTO n112_sbig SELECT randomblob(150000)").await;
        tab.run_backup("DELETE FROM n112_sbig", Choice::Auto).await.unwrap();
    }
    // The clean-up after each backup runs in the background: let it finish.
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    // The command: the limit from the settings (at least 100 MB), not over it.
    let u = backup_usage_in(&env.state).await.unwrap();
    assert_eq!(u.limit_bytes, 2048 * 1024 * 1024);
    assert!(!u.stuck_over_limit, "{u:?}");
    // With a 1 MiB limit (the settings don't go that low; the store takes any).
    let usage = |limit: u64| {
        let names = std::collections::BTreeMap::new();
        env.state.backups.store.usage(&names, &|_| None, limit, db_client_lib::store::history::now_ms()).unwrap()
    };
    let u = usage(1024 * 1024);
    assert!(u.total_bytes > u.limit_bytes, "{u:?}");
    assert!(u.stuck_over_limit, "all 12 are from the last 7 days: nothing may go: {u:?}");
    assert_eq!(env.list(&id).len(), 12, "none deleted");
    // Deleting some by hand brings it under.
    let ids: Vec<String> = env.list(&id).iter().take(10).map(|e| e.id.clone()).collect();
    env.state.backups.store.delete(&id, &ids).unwrap();
    let u = usage(1024 * 1024);
    assert!(!u.stuck_over_limit && u.total_bytes <= u.limit_bytes, "{u:?}");
}

// ---- Set-aside files count in the usage; the MySQL leftovers record stays -------------

#[tokio::test]
async fn set_aside_counted_and_leftovers_kept_across_start_over() {
    use db_client_lib::commands::backup::{backup_set_aside_delete_in, backup_start_over_in, backup_usage_in};
    let Some((env, id)) = my().await else { return };
    let tab = env.tab(&id).await;
    tab.ok("DROP TABLE IF EXISTS n112_sso").await;
    tab.ok("CREATE TABLE n112_sso (id int PRIMARY KEY, v varchar(10))").await;
    tab.ok("INSERT INTO n112_sso VALUES (1, 'a'), (2, 'b')").await;
    tab.run_backup("DELETE FROM n112_sso WHERE id = 1", Choice::Auto).await.unwrap();
    // A restore's intermediate table, recorded, then the app "crashes" before dropping it.
    let left = format!("__dbc_restore_{}", &uuid::Uuid::new_v4().simple().to_string()[..10]);
    tab.ok(&format!("CREATE TABLE `{left}` (id int)")).await;
    db_client_lib::backup::restore::note_leftover(&env.state.backups, &id, None, "dbclient", &left, true);
    let before = backup_usage_in(&env.state).await.unwrap().total_bytes;
    // The key goes; the app starts again; "start over".
    env.state.secrets.update(&[("#backup-key".into(), None)]).unwrap();
    let again = Env::at(env.dir.clone());
    if let Some(pw) = mysql_from_env().and_then(|(_, pw)| pw) {
        again.state.remember_password(&id, pw).await;
    }
    let st = backup_start_over_in(&again.state).await.unwrap();
    assert_eq!(st.set_aside.len(), 1);
    let aside = st.set_aside[0].bytes;
    let u = backup_usage_in(&again.state).await.unwrap();
    assert_eq!(u.set_aside_bytes, aside);
    assert!(u.total_bytes >= aside && aside > 0, "set-aside files counted: {u:?} (before {before})");
    // The leftovers record didn't go with the old backups: the next start drops the table.
    db_client_lib::backup::restore::clean_leftovers(&again.state).await;
    let gone = tab.rows(&format!("SELECT count(*) FROM information_schema.TABLES WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = '{left}'")).await;
    assert_eq!(gone, [["0"]], "cleaned after start over");
    // Set-aside folders can be deleted (Settings › Backups lists them).
    backup_set_aside_delete_in(&again.state, st.set_aside[0].name.clone()).await.unwrap();
    assert_eq!(backup_usage_in(&again.state).await.unwrap().set_aside_bytes, 0);
    tab.ok(&format!("DROP TABLE IF EXISTS `{left}`")).await;
    tab.ok("DROP TABLE IF EXISTS n112_sso").await;
}

// ---- The old key comes back after "start over" ---------------------------------------------

#[tokio::test]
async fn old_key_back_after_start_over() {
    use db_client_lib::commands::backup::{backup_key_state_in, backup_list_in, backup_recover_set_aside_in, backup_start_over_in};
    let env = Env::new();
    let id = env.sqlite_conn().await;
    let file = env.state.store.get(&id).await.unwrap().file_path.unwrap();
    let setup = |sql: &str| rusqlite::Connection::open(&file).unwrap().execute_batch(sql).unwrap();
    setup("CREATE TABLE n112_sk (id int PRIMARY KEY, v text); INSERT INTO n112_sk VALUES (1, 'a'), (2, 'b'), (3, 'c');");
    let tab = env.tab(&id).await;
    tab.run_backup("DELETE FROM n112_sk WHERE id = 1", Choice::Auto).await.unwrap();
    let b1 = env.last(&id).id;
    let k1 = env.state.secrets.get_password("#backup-key").unwrap().expect("key made");
    // 1. The key goes, the app starts again, "start over", a new backup (a new key).
    env.state.secrets.update(&[("#backup-key".into(), None)]).unwrap();
    let e2 = Env::at(env.dir.clone());
    assert!(backup_key_state_in(&e2.state).await.unwrap().lost);
    backup_start_over_in(&e2.state).await.unwrap();
    let t2 = e2.tab(&id).await;
    t2.run_backup("DELETE FROM n112_sk WHERE id = 2", Choice::Auto).await.unwrap();
    let b2 = e2.last(&id).id;
    let k2 = e2.state.secrets.get_password("#backup-key").unwrap().expect("new key");
    assert_ne!(k1, k2);
    // 2. The old keychain item comes back (Time Machine), the app starts again.
    e2.state.secrets.update(&[("#backup-key".into(), Some(k1.clone()))]).unwrap();
    let e3 = Env::at(env.dir.clone());
    let st = backup_key_state_in(&e3.state).await.unwrap();
    assert!(st.lost && st.changed, "seen as 'the key changed': {st:?}");
    let err = backup_list_in(&e3.state, Some(&id)).await.unwrap_err();
    assert_eq!(err.code.as_deref(), Some("BACKUP_KEY_LOST"), "{err}");
    assert!(err.message.contains("不是同一把") || err.message.contains("isn’t the one"), "says why: {err}");
    let t3 = e3.tab(&id).await;
    let err = t3.run_backup("DELETE FROM n112_sk WHERE id = 3", Choice::Auto).await.unwrap_err();
    assert_eq!(err.data.as_ref().unwrap()["causeCode"], "BACKUP_KEY_LOST", "{err}");
    assert_eq!(t3.rows("SELECT count(*) FROM n112_sk").await, [["1"]], "didn't run");
    // 3. "Start over" is offered again and works; backups go on with the key that's there.
    let st = backup_start_over_in(&e3.state).await.unwrap();
    assert!(!st.lost && !st.changed && st.set_aside.len() == 2, "{st:?}");
    t3.run_backup("DELETE FROM n112_sk WHERE id = 3", Choice::Auto).await.unwrap();
    let b3 = e3.last(&id).id;
    assert_eq!(e3.state.secrets.get_password("#backup-key").unwrap().as_deref(), Some(k1.as_str()), "no new key made");
    // 4. "Open backups set aside with the current key": the first ones (made with this key)
    //    come back, the second ones (the other key) stay.
    let r = backup_recover_set_aside_in(&e3.state).await.unwrap();
    assert_eq!((r.moved, r.kept), (1, 1), "{r:?}");
    let ids: Vec<String> = e3.list(&id).into_iter().map(|e| e.id).collect();
    assert!(ids.contains(&b1) && ids.contains(&b3) && !ids.contains(&b2), "{ids:?}");
    let st = backup_key_state_in(&e3.state).await.unwrap();
    assert_eq!(st.set_aside.len(), 1, "the folder that still has a file stays: {st:?}");
    // The one back opens and restores.
    let e = e3.list(&id).into_iter().find(|e| e.id == b1).unwrap();
    e3.restore(&e3.request(&id, &e)).await;
    assert_eq!(t3.rows("SELECT id FROM n112_sk ORDER BY id").await, [["1"]]);
}

// ---- "Run SQL File" backs each table up once per run, in one backup --------------------

struct Recorder {
    stages: std::sync::Mutex<Vec<String>>,
    asks: std::sync::Mutex<Vec<db_client_lib::transfer::job::Question>>,
    answer: db_client_lib::transfer::job::Decision,
}

impl db_client_lib::transfer::job::Sink for Recorder {
    fn progress(&self, p: &db_client_lib::transfer::job::Progress) {
        let mut s = self.stages.lock().unwrap();
        if s.last() != Some(&p.stage) {
            s.push(p.stage.clone());
        }
    }
    fn ask(&self, q: db_client_lib::transfer::job::Question, answer: tokio::sync::oneshot::Sender<db_client_lib::transfer::job::Decision>) {
        self.asks.lock().unwrap().push(q);
        let _ = answer.send(self.answer);
    }
}

async fn run_file(env: &Env, id: &str, name: &str, body: &str, answer: db_client_lib::transfer::job::Decision) -> (db_client_lib::error::DbResult<db_client_lib::transfer::job::Summary>, std::sync::Arc<Recorder>) {
    use db_client_lib::commands::backup::FileHook;
    use db_client_lib::transfer::job::Job;
    use db_client_lib::transfer::sqlfile::{run_hooked, SqlFileRequest};
    let file = env.dir.join(name);
    std::fs::write(&file, body).unwrap();
    let cfg = env.state.store.get(id).await.unwrap();
    let kind = cfg.kind;
    let conn = env.state.open_dedicated(id, None).await.unwrap();
    let rel = conn.relational().unwrap().clone();
    let rec = std::sync::Arc::new(Recorder { stages: Default::default(), asks: Default::default(), answer });
    let job = Job::new("n112", rec.clone());
    let hook = FileHook::new(&env.state, env.state.saved(&cfg.id).await.unwrap(), rel.clone(), None, Choice::Auto, name.into(), Some(job.clone()), true, false);
    let req: SqlFileRequest = serde_json::from_value(serde_json::json!({ "path": file.to_string_lossy() })).unwrap();
    let out = run_hooked(rel, kind, &req, &job, Some(&hook)).await;
    let _ = conn.base().close().await;
    (out, rec)
}

/// 500 single-row UPDATEs on a 5,000-row table: one backup, and not ~70 times slower.
#[tokio::test]
async fn one_backup_per_file_and_timing() {
    use db_client_lib::transfer::job::Decision;
    let Some((env, id)) = pg().await else { return };
    let tab = env.tab(&id).await;
    tab.ok("DROP TABLE IF EXISTS n112_sh1").await;
    tab.ok("CREATE TABLE n112_sh1 (id int PRIMARY KEY, v text)").await;
    tab.ok("INSERT INTO n112_sh1 SELECT g, 'v' || g FROM generate_series(1, 5000) g").await;
    tab.ok("ANALYZE n112_sh1").await;
    let body: String = (1..=500).map(|i| format!("UPDATE n112_sh1 SET v = 'x{i}' WHERE id = {i};\n")).collect();
    env.set_before_change(&id, false);
    let t = std::time::Instant::now();
    run_file(&env, &id, "n112_h1.sql", &body, Decision::Abort).await.0.unwrap();
    let off = t.elapsed();
    tab.ok("UPDATE n112_sh1 SET v = 'v' || id").await;
    env.set_before_change(&id, true);
    let before = env.list(&id).len();
    let t = std::time::Instant::now();
    let (out, rec) = run_file(&env, &id, "n112_h1.sql", &body, Decision::Abort).await;
    let on = t.elapsed();
    let out = out.unwrap();
    assert_eq!(out.rows, 500);
    let list = env.list(&id);
    assert_eq!(list.len() - before, 1, "one backup for the run");
    let e = list.last().unwrap();
    assert_eq!(e.tables.len(), 1);
    assert_eq!(e.tables[0].rows, 5000);
    assert!(matches!(&e.source, db_client_lib::backup::model::Source::BeforeChange { op: db_client_lib::backup::model::Op::SqlFile, statement: Some(f), .. } if f == "n112_h1.sql"), "{:?}", e.source);
    assert!(rec.stages.lock().unwrap().iter().any(|s| s.contains("n112_sh1") && (s.contains("第 1 张表") || s.contains("table 1"))), "{:?}", rec.stages.lock().unwrap());
    assert!(out.notes.iter().any(|n| n.contains("n112_sh1")), "{:?}", out.notes);
    let text = tab.rows("SELECT count(*) FROM n112_sh1 WHERE v LIKE 'x%'").await;
    assert_eq!(text, [["500"]]);
    eprintln!("500 updates: without backup {:.2}s, with backup {:.2}s, backups {}", off.as_secs_f64(), on.as_secs_f64(), list.len() - before);
    assert!(on.as_secs_f64() < off.as_secs_f64() * 5.0 + 3.0, "with backup {on:?} vs {off:?}");
    tab.ok("DROP TABLE IF EXISTS n112_sh1").await;
}

/// Several tables: one backup, each table as it was before the file's first change to it;
/// the check after each statement (PostgreSQL) still catches a table the run hasn't covered.
#[tokio::test]
async fn several_tables_one_backup_and_the_check() {
    use db_client_lib::transfer::job::Decision;
    let Some((env, id)) = pg().await else { return };
    let tab = env.tab(&id).await;
    tab.ok("DROP TABLE IF EXISTS n112_sm1, n112_sm2, n112_sm3").await;
    tab.ok("CREATE TABLE n112_sm1 (id int PRIMARY KEY, v text)").await;
    tab.ok("CREATE TABLE n112_sm2 (id int PRIMARY KEY, v text)").await;
    tab.ok("CREATE TABLE n112_sm3 (id int PRIMARY KEY, v text)").await;
    tab.ok("INSERT INTO n112_sm1 VALUES (1, 'a1'), (2, 'a2')").await;
    tab.ok("INSERT INTO n112_sm2 VALUES (1, 'b1')").await;
    tab.ok("INSERT INTO n112_sm3 VALUES (1, 'c1')").await;
    let before = env.list(&id).len();
    let body = "UPDATE n112_sm1 SET v = 'x' WHERE id = 1;\n\
                INSERT INTO n112_sm2 SELECT id + 10, v FROM n112_sm1;\n\
                UPDATE n112_sm2 SET v = 'y';\n\
                DELETE FROM n112_sm1 WHERE id = 2;\n";
    let (out, _) = run_file(&env, &id, "n112_multi.sql", body, Decision::Abort).await;
    assert_eq!(out.unwrap().rows, 4);
    let list = env.list(&id);
    assert_eq!(list.len() - before, 1, "one backup: {list:?}");
    let e = list.last().unwrap();
    let names: Vec<&str> = e.tables.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(names, ["n112_sm1", "n112_sm2"], "the tables the file changed, in order");
    let text = rows_text(&env, e);
    assert!(text.contains("\"a1\"") && text.contains("\"a2\"") && text.contains("\"b1\"") && !text.contains("\"y\""), "{text}");
    // A rule makes a statement change a table the run hasn't backed up: undone, reported.
    tab.ok("CREATE RULE n112_sm_rule AS ON UPDATE TO n112_sm1 DO ALSO DELETE FROM n112_sm3").await;
    let (out, _) = run_file(&env, &id, "n112_rule.sql", "UPDATE n112_sm1 SET v = 'z' WHERE id = 1;\n", Decision::Abort).await;
    let err = out.unwrap_err();
    assert_eq!(err.code.as_deref(), Some("BACKUP_NOT_COVERED"), "{err}");
    assert_eq!(tab.rows("SELECT count(*) FROM n112_sm3").await, [["1"]], "undone");
    tab.ok("DROP TABLE IF EXISTS n112_sm1, n112_sm2, n112_sm3").await;
}

/// A table over the limit: asked once for the whole file; rows chosen, each statement backs
/// up its own rows; "no backup" runs them without; "stop" stops.
#[tokio::test]
async fn table_over_the_limit_asked_once() {
    use db_client_lib::transfer::job::Decision;
    let env = Env::new();
    let id = env.sqlite_conn().await;
    let tab = env.tab(&id).await;
    tab.ok("CREATE TABLE n112_sbg (id INTEGER PRIMARY KEY, b blob)").await;
    tab.ok("WITH RECURSIVE g(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM g WHERE i < 30) INSERT INTO n112_sbg SELECT i, randomblob(100000) FROM g").await;
    tab.ok("ANALYZE").await;
    env.set_limit_before(1);
    let body = "UPDATE n112_sbg SET b = x'00' WHERE id = 1;\nUPDATE n112_sbg SET b = x'00' WHERE id = 2;\nUPDATE n112_sbg SET b = x'00' WHERE id = 3;\n";
    let before = env.list(&id).len();
    let (out, rec) = run_file(&env, &id, "n112_big.sql", body, Decision::RowsOnly).await;
    let out = out.unwrap();
    assert_eq!(out.rows, 3);
    let asks = rec.asks.lock().unwrap().clone();
    assert_eq!(asks.len(), 1, "asked once");
    let ask = asks[0].backup.as_ref().expect("a backup question");
    assert!(ask.table.contains("n112_sbg") && ask.rows_ok);
    let list = env.list(&id);
    // Each statement's rows, merged into the run's one backup.
    assert_eq!(list.len() - before, 1, "each statement's rows, in one entry");
    let e = list.last().unwrap();
    assert_eq!(e.content, db_client_lib::backup::model::Content::Rows);
    assert_eq!((e.tables.len(), e.tables[0].rows, e.tables[0].partial), (1, 3, true), "{:?}", e.tables);
    assert!(out.notes.iter().any(|n| n.contains("n112_sbg")), "{:?}", out.notes);
    // No backup.
    let before = env.list(&id).len();
    let (out, rec) = run_file(&env, &id, "n112_big2.sql", body, Decision::NoBackup).await;
    let out = out.unwrap();
    let asked = rec.asks.lock().unwrap().len();
    assert_eq!((out.rows, asked), (3, 1));
    assert_eq!(env.list(&id).len(), before, "nothing backed up");
    assert!(out.notes.iter().any(|n| n.contains("n112_sbg")), "said so: {:?}", out.notes);
    // Stop (the table big again first).
    tab.ok("UPDATE n112_sbg SET b = randomblob(100000)").await;
    tab.ok("ANALYZE").await;
    let (out, _) = run_file(&env, &id, "n112_big3.sql", body, Decision::Abort).await;
    assert!(out.is_err());
    assert_eq!(tab.rows("SELECT count(*) FROM n112_sbg WHERE b = x'00'").await, [["0"]], "nothing ran");
}

// ---- Scheduled SQL scripts get the backup before changes --------------------------------

async fn run_task(env: &Env, conn_id: &str, script: &std::path::Path, require: bool) -> db_client_lib::error::DbResult<db_client_lib::schedule::run::Outcome> {
    use db_client_lib::schedule::model::{Action, ScriptSource, Task};
    use db_client_lib::schedule::run::{execute, RunCtx};
    let task = Task {
        id: "n112_task".into(),
        name: "n112 nightly".into(),
        enabled: true,
        conn_id: conn_id.into(),
        action: Action::Script {
            database: None,
            source: ScriptSource::File { path: script.display().to_string() },
            continue_on_error: false,
            confirmed_hash: None,
            dangers: vec![],
            danger_items: vec![],
            require_backup: require,
        },
        schedule: db_client_lib::schedule::plan::Schedule::Daily { hour: 3, minute: 0 },
        output: None,
        created_at: 0,
        updated_at: 0,
    };
    let tz = db_client_lib::schedule::time::LocalTz::current();
    let ctx = RunCtx { task: &task, outputs: &[], started: 1_800_000_000, tz: &tz, job: db_client_lib::transfer::job::Job::quiet(), temp_dir: env.dir.join("tmp") };
    execute(&env.state, &ctx).await
}

#[tokio::test]
async fn scheduled_scripts_back_up_and_say_what_they_didnt() {
    use db_client_lib::backup::model::Source;
    // As a scheduled task needs it: the password saved.
    let Some((mut cfg, pw)) = pg_from_env() else { return };
    cfg.save_password = true;
    let env = Env::new();
    let id = env.state.store.upsert(cfg).await.unwrap().id;
    if let Some(pw) = pw {
        env.state.secrets.set_password(&id, &pw).unwrap();
    }
    let tab = env.tab(&id).await;
    tab.ok("DROP TABLE IF EXISTS n112_ssc1, n112_ssc2").await;
    tab.ok("DROP FUNCTION IF EXISTS n112_sfn()").await;
    tab.ok("CREATE TABLE n112_ssc1 (id int PRIMARY KEY, v text)").await;
    tab.ok("CREATE TABLE n112_ssc2 (id int PRIMARY KEY, v text)").await;
    tab.ok("INSERT INTO n112_ssc1 VALUES (1, 'a'), (2, 'b')").await;
    tab.ok("CREATE FUNCTION n112_sfn() RETURNS void LANGUAGE sql AS $$ UPDATE n112_ssc2 SET v = 'f' $$").await;
    let script = env.dir.join("n112_nightly.sql");
    std::fs::write(&script, "UPDATE n112_ssc1 SET v = 'x' WHERE id = 1;\nDELETE FROM n112_ssc1 WHERE id = 2;\nSELECT n112_sfn();\n").unwrap();
    // Existing task (setting off): runs, backs up what it can, says what it didn't.
    let before = env.list(&id).len();
    let o = run_task(&env, &id, &script, false).await.unwrap();
    assert_eq!(o.rows, Some(3));
    let list = env.list(&id);
    assert_eq!(list.len() - before, 1, "one backup for the run");
    let e = list.last().unwrap();
    assert!(matches!(&e.source, Source::BeforeChange { task: Some(t), .. } if t == "n112_task"), "{:?}", e.source);
    assert!(o.notes.iter().any(|n| n.contains("n112_ssc1")), "{:?}", o.notes);
    assert!(o.notes.iter().any(|n| n.contains("第 3 条") || n.contains("Statement 3")), "the statement not backed up, and why: {:?}", o.notes);
    // Setting on: the statement that can't be backed up doesn't run.
    tab.ok("UPDATE n112_ssc2 SET v = 'orig'").await;
    tab.ok("INSERT INTO n112_ssc2 VALUES (1, 'orig') ON CONFLICT DO NOTHING").await;
    let err = run_task(&env, &id, &script, true).await.unwrap_err();
    assert!(err.message.contains("备份不了就不执行") || err.message.contains("can’t be backed up"), "{err}");
    assert_eq!(tab.rows("SELECT v FROM n112_ssc2").await, [["orig"]], "didn't run");
    tab.ok("DROP FUNCTION IF EXISTS n112_sfn()").await;
    tab.ok("DROP TABLE IF EXISTS n112_ssc1, n112_ssc2").await;
}

#[tokio::test]
async fn each_task_keeps_its_newest_three_backups() {
    let env = Env::new();
    let id = env.sqlite_conn().await;
    let tab = env.tab(&id).await;
    tab.ok("CREATE TABLE n112_skt (id INTEGER PRIMARY KEY, v TEXT)").await;
    tab.ok("INSERT INTO n112_skt VALUES (1, 'a')").await;
    // A backup before a change of the user's own: not touched by the task's count.
    tab.run_backup("UPDATE n112_skt SET v = 'mine'", Choice::Auto).await.unwrap();
    let mine = env.last(&id).id;
    let script = env.dir.join("n112_keep.sql");
    for i in 0..5 {
        std::fs::write(&script, format!("UPDATE n112_skt SET v = 'run{i}';\n")).unwrap();
        run_task(&env, &id, &script, true).await.unwrap();
        // The clean-up after each backup runs in the background.
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
    }
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let list = env.list(&id);
    let of_task = list.iter().filter(|e| matches!(&e.source, db_client_lib::backup::model::Source::BeforeChange { task: Some(_), .. })).count();
    assert_eq!(of_task, 3, "the newest 3, though all are from today: {list:?}");
    assert!(list.iter().any(|e| e.id == mine), "the user's own backup stays");
}

// Statistics from when the table had 10 rows; it now has 20 000. A one-row UPDATE is
// estimated far over the limit; a time-limited count before asking finds it small. Inside an
// open transaction no count is cancelled, so the estimate stands (and is asked about).
#[tokio::test]
async fn stale_statistics_are_counted_once_before_asking() {
    let Some((env, id)) = pg().await else { return };
    env.set_limit_before(1);
    let tab = env.tab(&id).await;
    tab.ok("DROP TABLE IF EXISTS n112_stale").await;
    tab.ok("CREATE TABLE n112_stale (id int PRIMARY KEY, pad text) WITH (autovacuum_enabled = false)").await;
    tab.ok("INSERT INTO n112_stale SELECT g, 'x' FROM generate_series(1, 10) g").await;
    tab.ok("ANALYZE n112_stale").await;
    tab.ok("INSERT INTO n112_stale SELECT g, repeat(md5(g::text), 20) FROM generate_series(11, 20000) g").await;
    let one = "UPDATE n112_stale SET pad = 'm' WHERE id = 1".to_string();
    let p = env.plan(&tab, std::slice::from_ref(&one)).await;
    assert_eq!(p[0].mode, db_client_lib::backup::before::Mode::Rows);
    assert!(!p[0].too_big && !p[0].needs_decision, "{:?}", p[0].total_bytes);
    assert!(p[0].total_bytes.unwrap_or(u64::MAX) < 10_000, "{:?}", p[0].total_bytes);
    // Really over the limit: still asked after counting.
    let many = "UPDATE n112_stale SET pad = 'm' WHERE id > 5".to_string();
    let p = env.plan(&tab, &[many]).await;
    assert!(p[0].too_big && p[0].needs_decision, "{:?}", p[0].total_bytes);
    // The count stopped at what the limit allows: the size shown is the estimate, not that.
    assert!(p[0].total_bytes.unwrap_or(0) > 2 * 1024 * 1024, "{:?}", p[0].total_bytes);
    // In a transaction: no count, the stale estimate is asked about.
    tab.ok("BEGIN").await;
    let p = env.plan(&tab, &[one]).await;
    assert!(p[0].too_big, "{:?}", p[0].total_bytes);
    tab.ok("ROLLBACK").await;
    tab.ok("DROP TABLE n112_stale").await;
}
