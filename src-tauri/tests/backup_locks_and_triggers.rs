//! The backup before changes (1.12.0): keys swapped back and forth, scheduled scripts whose
//! backup fails, several statements at once, MySQL zero dates, a MySQL swap stopped half way,
//! locks held by another connection, SQL files with rows backups and triggers. Temporary objects:
//! `n112_t…`.
#![allow(clippy::disallowed_methods)] // tokio::spawn / tokio::test in tests
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

mod backup_common;

use backup_common::*;
use db_client_lib::backup::before::Choice;

// ---- "open with the current key" after another key wrote backups -----------------------

/// A backs up; A is lost, start over, B backs up; A comes
/// back, start over, open with the current key; the next backup works and the backups moved back
/// restore. Then B comes back: "the key changed", and no listed entry is one that doesn't open.
#[tokio::test]
async fn swap_keys_twice() {
    use db_client_lib::commands::backup::{backup_key_state_in, backup_list_in, backup_recover_set_aside_in, backup_start_over_in};
    let env = Env::new();
    let id = env.sqlite_conn().await;
    let file = env.state.store.get(&id).await.unwrap().file_path.unwrap();
    rusqlite::Connection::open(&file)
        .unwrap()
        .execute_batch("CREATE TABLE n112_tk (id int PRIMARY KEY, v text); INSERT INTO n112_tk VALUES (1,'a'),(2,'b'),(3,'c'),(4,'d'),(5,'e');")
        .unwrap();
    let key = |e: &Env| e.state.secrets.get_password("#backup-key").unwrap();
    let set_key = |e: &Env, k: Option<String>| e.state.secrets.update(&[("#backup-key".into(), k)]).unwrap();

    // 1. A backs up.
    let tab = env.tab(&id).await;
    tab.run_backup("DELETE FROM n112_tk WHERE id = 1", Choice::Auto).await.unwrap();
    let a1 = env.last(&id).id;
    let key_a = key(&env).expect("key A");

    // 2. A is lost: start over, B backs up.
    set_key(&env, None);
    let e2 = Env::at(env.dir.clone());
    assert!(backup_key_state_in(&e2.state).await.unwrap().lost);
    backup_start_over_in(&e2.state).await.unwrap();
    let t2 = e2.tab(&id).await;
    t2.run_backup("DELETE FROM n112_tk WHERE id = 2", Choice::Auto).await.unwrap();
    let b1 = e2.last(&id).id;
    let key_b = key(&e2).expect("key B");
    assert_ne!(key_a, key_b);

    // 3. A comes back: "the key changed". Opening set-aside backups says so too.
    set_key(&e2, Some(key_a.clone()));
    let e3 = Env::at(env.dir.clone());
    let st = backup_key_state_in(&e3.state).await.unwrap();
    assert!(st.lost && st.changed, "{st:?}");
    let err = backup_recover_set_aside_in(&e3.state).await.unwrap_err();
    assert!(err.message.contains("不是同一把") || err.message.contains("isn’t the one"), "says the key changed, not lost: {err}");
    // Start over, then open with the current key: A's backup comes back, B's stays.
    backup_start_over_in(&e3.state).await.unwrap();
    let r = backup_recover_set_aside_in(&e3.state).await.unwrap();
    assert_eq!((r.moved, r.kept), (1, 1), "{r:?}");
    let st = backup_key_state_in(&e3.state).await.unwrap();
    assert!(!st.lost && !st.changed, "still fine after opening: {st:?}");

    // 4. The next backup works, and the backup moved back restores.
    let t3 = e3.tab(&id).await;
    t3.run_backup("DELETE FROM n112_tk WHERE id = 3", Choice::Auto).await.expect("S1: backups go on with A");
    let ids: Vec<String> = e3.list(&id).into_iter().map(|e| e.id).collect();
    assert!(ids.contains(&a1) && !ids.contains(&b1) && ids.len() == 2, "{ids:?}");
    let e = e3.list(&id).into_iter().find(|e| e.id == a1).unwrap();
    e3.restore(&e3.request(&id, &e)).await;
    assert_eq!(t3.rows("SELECT id FROM n112_tk ORDER BY id").await, [["1"], ["4"], ["5"]]);
    // A fresh start with A sees the same.
    let e4 = Env::at(env.dir.clone());
    let st = backup_key_state_in(&e4.state).await.unwrap();
    assert!(!st.lost && !st.changed, "after a restart: {st:?}");

    // 5. B comes back: "the key changed"; nothing that doesn't open is listed.
    set_key(&e4, Some(key_b.clone()));
    let e5 = Env::at(env.dir.clone());
    let st = backup_key_state_in(&e5.state).await.unwrap();
    assert!(st.lost && st.changed, "B back: {st:?}");
    match backup_list_in(&e5.state, Some(&id)).await {
        Err(err) => assert_eq!(err.code.as_deref(), Some("BACKUP_KEY_LOST"), "{err}"),
        Ok(list) => assert!(list.is_empty(), "no entry that doesn't open: {list:?}"),
    }
    // Start over and open with B: B's backup comes back, A's go aside; everything listed opens.
    backup_start_over_in(&e5.state).await.unwrap();
    let r = backup_recover_set_aside_in(&e5.state).await.unwrap();
    assert_eq!(r.moved, 1, "{r:?}");
    let st = backup_key_state_in(&e5.state).await.unwrap();
    assert!(!st.lost && !st.changed, "{st:?}");
    let list = e5.list(&id);
    assert_eq!(list.iter().map(|e| e.id.clone()).collect::<Vec<_>>(), std::slice::from_ref(&b1));
    for e in &list {
        assert!(!e5.read_all(e).is_empty(), "opens");
    }
    drop((tab, t2, t3));
    drop((e5, e4, e3, e2));
}

// ---- A scheduled script whose backup fails --------------------------------------------

async fn run_task(env: &Env, conn_id: &str, script: &std::path::Path, require: bool, cont: bool) -> db_client_lib::error::DbResult<db_client_lib::schedule::run::Outcome> {
    use db_client_lib::schedule::model::{Action, ScriptSource, Task};
    use db_client_lib::schedule::run::{execute, RunCtx};
    let task = Task {
        id: "n112_ttask".into(),
        name: "n112 nightly".into(),
        enabled: true,
        conn_id: conn_id.into(),
        action: Action::Script {
            database: None,
            source: ScriptSource::File { path: script.display().to_string() },
            continue_on_error: cont,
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

async fn task_env_pg() -> Option<(Env, String)> {
    let (mut cfg, pw) = pg_from_env()?;
    cfg.save_password = true;
    let env = Env::new();
    let id = env.state.store.upsert(cfg).await.unwrap().id;
    if let Some(pw) = pw {
        env.state.secrets.set_password(&id, &pw).unwrap();
    }
    Some((env, id))
}

/// Over the limit, tables unknown, the backup
/// folder not writable, the key lost; each with "don't run what can't be backed up" off and on,
/// and on with "continue after errors". Off: the statement runs and the record says why it
/// wasn't backed up. On: it doesn't run; going on after errors, the record says which
/// statement didn't run and why.
#[tokio::test]
async fn task_backup_failures_follow_the_setting() {
    let Some((env, id)) = task_env_pg().await else {
        println!("r2: skipped, TEST_PG_URL not set");
        return;
    };
    let tab = env.tab(&id).await;
    let reset = || async {
        tab.ok("DROP TABLE IF EXISTS n112_t2a, n112_t2big").await;
        tab.ok("DROP FUNCTION IF EXISTS n112_t2fn()").await;
        tab.ok("CREATE TABLE n112_t2a (id int PRIMARY KEY, v text)").await;
        tab.ok("INSERT INTO n112_t2a VALUES (1,'a'),(2,'b')").await;
        tab.ok("CREATE TABLE n112_t2big (id int PRIMARY KEY, v text)").await;
        tab.ok("INSERT INTO n112_t2big SELECT g, repeat('x', 500) FROM generate_series(1, 6000) g").await;
        tab.ok("ANALYZE n112_t2big").await;
        tab.ok("CREATE FUNCTION n112_t2fn() RETURNS void LANGUAGE sql AS $$ UPDATE n112_t2a SET v = 'fn' $$").await;
    };
    let script = env.dir.join("n112_t2.sql");
    // (reason, script, the first statement's effect on id 2, why (zh), code when refused)
    let cases: [(&str, &str, &str, &str, &str); 4] = [
        ("over the limit", "UPDATE n112_t2big SET v = 'y';\nUPDATE n112_t2a SET v = 'after' WHERE id = 1;\n", "b", "超过改之前备份的上限", "BACKUP_REQUIRED"),
        ("unknown tables", "SELECT n112_t2fn();\nUPDATE n112_t2a SET v = 'after' WHERE id = 1;\n", "fn", "看不出它会改哪些表", "BACKUP_REQUIRED"),
        ("folder not writable", "UPDATE n112_t2a SET v = 'z';\nUPDATE n112_t2a SET v = 'after' WHERE id = 1;\n", "z", "备份没有成功", "BACKUP_FAILED"),
        ("key lost", "UPDATE n112_t2a SET v = 'k';\nUPDATE n112_t2a SET v = 'after' WHERE id = 1;\n", "k", "备份没有成功", "BACKUP_FAILED"),
    ];
    for (name, body, first, why, code) in cases {
        for (require, cont) in [(false, false), (true, false), (true, true)] {
            reset().await;
            std::fs::write(&script, body).unwrap();
            env.set_limit_before(1);
            let mut key = None;
            match name {
                "folder not writable" => env.break_backups(true),
                "key lost" => {
                    // Backups there, then the key goes.
                    tab.run_backup("UPDATE n112_t2a SET v = v", Choice::Auto).await.unwrap();
                    key = env.state.secrets.get_password("#backup-key").unwrap();
                    env.state.secrets.update(&[("#backup-key".into(), None)]).unwrap();
                    env.state.backups.store.keyring().forget();
                }
                _ => {}
            }
            let r = run_task(&env, &id, &script, require, cont).await;
            env.break_backups(false);
            if key.is_some() {
                env.state.secrets.update(&[("#backup-key".into(), key)]).unwrap();
                env.state.backups.store.keyring().forget();
            }
            let rows = tab.rows("SELECT id, v FROM n112_t2a ORDER BY id").await;
            let big = tab.rows("SELECT count(*) FROM n112_t2big WHERE v = 'y'").await;
            let first_ran = if name == "over the limit" { big == [["6000"]] } else { rows[1][1] == first };
            let label = format!("{name} require={require} continue={cont}");
            match (require, cont) {
                (false, _) => {
                    let o = r.unwrap_or_else(|e| panic!("{label}: runs: {e} {:?}", e.code));
                    assert!(rows[0] == ["1", "after"] && first_ran, "{label}: both statements ran: {rows:?} {big:?}");
                    let note = format!("第 1 条语句没有备份：{why}");
                    let unbacked = name == "over the limit" && o.notes.iter().any(|n| n.contains("没有备份：public.n112_t2big") || n.contains("没有备份：n112_t2big"));
                    assert!(unbacked || o.notes.iter().any(|n| n.starts_with(&note)), "{label}: the record says why: {:?}", o.notes);
                }
                (true, false) => {
                    let e = r.expect_err(&label);
                    assert_eq!(e.code.as_deref(), Some(code), "{label}: {e}");
                    assert!(e.message.contains("备份不了就不执行") && e.message.contains(why), "{label}: {e}");
                    assert!(rows == [["1", "a"], ["2", "b"]] && big == [["0"]], "{label}: nothing ran: {rows:?} {big:?}");
                }
                (true, true) => {
                    let o = r.unwrap_or_else(|e| panic!("{label}: goes on: {e}"));
                    if code == "BACKUP_FAILED" {
                        // The backup can't be made for the next statement either.
                        assert_eq!(rows[0], ["1", "a"], "{label}");
                        assert!(o.notes.iter().any(|n| n.starts_with("第 2 条语句没有执行")), "{label}: {:?}", o.notes);
                    } else {
                        assert_eq!(rows[0], ["1", "after"], "{label}: the next statement ran");
                    }
                    assert!(!first_ran, "{label}: the first didn't: {rows:?} {big:?}");
                    assert!(o.notes.iter().any(|n| n.starts_with("第 1 条语句没有执行") && n.contains(why)), "{label}: the record says which and why: {:?}", o.notes);
                }
            }
        }
    }
    tab.ok("DROP TABLE IF EXISTS n112_t2a, n112_t2big").await;
    tab.ok("DROP FUNCTION IF EXISTS n112_t2fn()").await;
}

// ---- Several statements at once -------------------------------------------------------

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

async fn my() -> Option<(Env, String)> {
    let (cfg, pw) = mysql_from_env()?;
    let env = Env::new();
    let id = env.add(cfg, pw).await;
    Some((env, id))
}

/// A rule deletes from another table.
/// `COMMIT; DELETE …` is "can't tell" (asked first, nothing runs); `SET search_path = public;
/// DELETE …` is checked like the DELETE alone (rolled back, the other table named). A search
/// path to another schema backs up that schema's table.
#[tokio::test]
async fn postgres_every_statement_counts() {
    let Some((env, id)) = pg().await else {
        println!("r3 postgres: skipped, TEST_PG_URL not set");
        return;
    };
    let tab = env.tab(&id).await;
    let setup = || async {
        for s in [
            "DROP TABLE IF EXISTS n112_t3m, n112_t3side CASCADE",
            "CREATE TABLE n112_t3m (id int PRIMARY KEY)",
            "CREATE TABLE n112_t3side (id int PRIMARY KEY)",
            "INSERT INTO n112_t3m VALUES (1),(2)",
            "INSERT INTO n112_t3side VALUES (1),(2)",
            "CREATE RULE n112_t3rule AS ON DELETE TO n112_t3m DO ALSO DELETE FROM n112_t3side WHERE id = OLD.id",
        ] {
            tab.ok(s).await;
        }
    };
    let counts = || async { (tab.rows("SELECT count(*) FROM n112_t3m").await, tab.rows("SELECT count(*) FROM n112_t3side").await) };
    // Transaction control among the statements: can't tell, asked first.
    for sql in ["COMMIT; DELETE FROM n112_t3m WHERE id = 1", "DELETE FROM n112_t3m WHERE id = 1; COMMIT"] {
        setup().await;
        let n0 = env.list(&id).len();
        let plan = env.plan(&tab, &[sql.to_owned()]).await;
        assert!(matches!(plan[0].why, Some(db_client_lib::backup::before::Why::Transaction { .. })), "{sql}: {:?}", plan[0].why);
        let e = tab.run_backup(sql, Choice::Auto).await.unwrap_err();
        assert_eq!(e.code.as_deref(), Some("BACKUP_DECISION"), "{sql}: {e}");
        assert_eq!(counts().await, (vec![vec!["2".to_owned()]], vec![vec!["2".to_owned()]]), "{sql}: nothing ran");
        assert_eq!(env.list(&id).len(), n0);
    }
    // A session statement first: checked like the DELETE alone.
    for sql in ["SET search_path = public; DELETE FROM n112_t3m WHERE id = 1", "SET lock_timeout = '5s'; DELETE FROM n112_t3m WHERE id = 1"] {
        setup().await;
        let e = tab.run_backup(sql, Choice::Auto).await.unwrap_err();
        assert_eq!(e.code.as_deref(), Some("BACKUP_NOT_COVERED"), "{sql}: {e}");
        assert!(e.message.contains("n112_t3side"), "{sql}: {e}");
        assert_eq!(counts().await, (vec![vec!["2".to_owned()]], vec![vec!["2".to_owned()]]), "{sql}: rolled back");
    }
    tab.ok("RESET search_path").await;
    tab.ok("RESET lock_timeout").await;
    // A search path to another schema: that schema's table is backed up.
    tab.ok("DROP SCHEMA IF EXISTS n112_t3s CASCADE").await;
    tab.ok("CREATE SCHEMA n112_t3s").await;
    tab.ok("DROP TABLE IF EXISTS public.n112_t3x").await;
    tab.ok("CREATE TABLE public.n112_t3x (id int PRIMARY KEY, v text)").await;
    tab.ok("CREATE TABLE n112_t3s.n112_t3x (id int PRIMARY KEY, v text)").await;
    tab.ok("INSERT INTO public.n112_t3x VALUES (1, 'in public')").await;
    tab.ok("INSERT INTO n112_t3s.n112_t3x VALUES (1, 'in other')").await;
    tab.run_backup("SET search_path = n112_t3s; DELETE FROM n112_t3x WHERE id = 1", Choice::Auto).await.unwrap();
    tab.ok("RESET search_path").await;
    let e = env.last(&id);
    assert_eq!(e.tables.iter().map(|t| (t.schema.clone(), t.name.clone())).collect::<Vec<_>>(), [(Some("n112_t3s".to_owned()), "n112_t3x".to_owned())]);
    let text = rows_text(&env, &e);
    assert!(text.contains("in other") && !text.contains("in public"), "{text}");
    assert_eq!(tab.rows("SELECT count(*) FROM public.n112_t3x").await, [["1"]]);
    assert_eq!(tab.rows("SELECT count(*) FROM n112_t3s.n112_t3x").await, [["0"]]);
    tab.ok("DROP SCHEMA n112_t3s CASCADE").await;
    tab.ok("DROP TABLE IF EXISTS public.n112_t3x, n112_t3m, n112_t3side CASCADE").await;
}

/// MySQL `USE another_db; DELETE FROM t`, in one run and as two runs: the other database's
/// table is backed up (and restores there).
#[tokio::test]
async fn mysql_use_another_database() {
    let Some((env, id)) = my().await else {
        println!("r3 mysql: skipped, TEST_MYSQL_URL not set");
        return;
    };
    let tab = env.tab(&id).await;
    let main = tab.rows("SELECT DATABASE()").await[0][0].clone();
    let other = "inventory";
    assert_ne!(main, other);
    for sqls in [vec![format!("USE {other}; DELETE FROM n112_t3u WHERE id = 1")], vec![format!("USE {other}"), "DELETE FROM n112_t3u WHERE id = 1".to_owned()]] {
        for (db, v) in [(main.as_str(), "in main"), (other, "in other")] {
            tab.ok(&format!("DROP TABLE IF EXISTS `{db}`.n112_t3u")).await;
            tab.ok(&format!("CREATE TABLE `{db}`.n112_t3u (id int PRIMARY KEY, v text)")).await;
            tab.ok(&format!("INSERT INTO `{db}`.n112_t3u VALUES (1, '{v}')")).await;
        }
        let n0 = env.list(&id).len();
        for sql in &sqls {
            tab.run_backup(sql, Choice::Auto).await.unwrap_or_else(|e| panic!("{sql}: {e}"));
        }
        tab.ok(&format!("USE `{main}`")).await;
        assert_eq!(env.list(&id).len(), n0 + 1, "{sqls:?}");
        let e = env.last(&id);
        let text = rows_text(&env, &e);
        assert!(text.contains("in other") && !text.contains("in main"), "{sqls:?}: {text}");
        assert_eq!(tab.rows(&format!("SELECT count(*) FROM `{other}`.n112_t3u")).await, [["0"]]);
        assert_eq!(tab.rows(&format!("SELECT count(*) FROM `{main}`.n112_t3u")).await, [["1"]]);
        env.restore(&env.request(&id, &e)).await;
        assert_eq!(tab.rows(&format!("SELECT v FROM `{other}`.n112_t3u")).await, [["in other"]], "{sqls:?}: restored where it was");
    }
    for db in [main.as_str(), other] {
        tab.ok(&format!("DROP TABLE IF EXISTS `{db}`.n112_t3u")).await;
    }
}

// ---- MySQL zero dates ------------------------------------------------------------------

/// A table written with `sql_mode = ''` holds `0000-00-00`,
/// `2024-02-00` and `0000-00-00 00:00:00`. With the server's strict default it restores in place,
/// as a new table, and its export loads back through "Run SQL File"; values compared as text by
/// the server.
#[tokio::test]
async fn mysql_zero_dates_restore_and_export() {
    use db_client_lib::commands::backup::backup_export_in;
    use db_client_lib::transfer::job::{Decision, Job, Quiet};
    use db_client_lib::transfer::sqlfile::{run, SqlFileRequest};
    let Some((env, id)) = my().await else {
        println!("r4: skipped, TEST_MYSQL_URL not set");
        return;
    };
    let tab = env.tab(&id).await;
    let strict = tab.rows("SELECT @@GLOBAL.sql_mode").await[0][0].clone();
    assert!(strict.contains("NO_ZERO_DATE") || strict.contains("STRICT_TRANS_TABLES"), "the server refuses zero dates by default: {strict}");
    tab.ok("DROP TABLE IF EXISTS n112_tzd").await;
    tab.ok("SET SESSION sql_mode = ''").await;
    tab.ok("CREATE TABLE n112_tzd (id int PRIMARY KEY, d date, dt datetime, ts timestamp NULL, v int)").await;
    tab.ok("INSERT INTO n112_tzd VALUES (1, '0000-00-00', '0000-00-00 00:00:00', '0000-00-00 00:00:00', 0), (2, '2024-02-00', '2024-01-01 10:00:00', '2024-01-01 10:00:00', 0), (3, NULL, NULL, NULL, 0)").await;
    let q = |t: &str| format!("SELECT id, CAST(d AS CHAR), CAST(dt AS CHAR), CAST(ts AS CHAR), v FROM {t} ORDER BY id");
    let before = tab.rows(&q("n112_tzd")).await;
    assert_eq!(before[0][1], "0000-00-00");
    tab.run_backup("UPDATE n112_tzd SET v = 9", Choice::Auto).await.unwrap();
    let e = env.last(&id);
    // In place.
    let out = env.restore(&env.request(&id, &e)).await;
    assert!(!out.tables.is_empty());
    assert_eq!(tab.rows(&q("n112_tzd")).await, before, "in place");
    // As a new table.
    let mut req = env.request(&id, &e);
    req.as_new = true;
    let out = env.restore(&req).await;
    let new_name = out.tables[0].new_name.clone().expect("a new table");
    assert_eq!(tab.rows(&q(&format!("`{new_name}`"))).await, before, "as a new table");
    tab.ok(&format!("DROP TABLE `{new_name}`")).await;
    // Export, drop, load back with the server's default mode.
    tab.run_backup("DROP TABLE n112_tzd", Choice::Auto).await.unwrap();
    let e = env.last(&id);
    let path = env.dir.join("n112_tzd.sql");
    let ex = backup_export_in(&env.state, &id, &e.id, &path.to_string_lossy()).await.unwrap();
    let text = std::fs::read_to_string(&ex.files[0]).unwrap();
    assert!(text.contains("SET SQL_MODE = 'NO_AUTO_VALUE_ON_ZERO';"), "the export sets the mode");
    let conn = env.state.open_dedicated(&id, None).await.unwrap();
    let rel = conn.relational().unwrap().clone();
    let job = Job::new("n112", std::sync::Arc::new(Quiet(Decision::Abort)));
    let req: SqlFileRequest = serde_json::from_value(serde_json::json!({ "path": ex.files[0] })).unwrap();
    run(rel, e.kind, &req, &job).await.unwrap_or_else(|e| panic!("the export loads: {e}"));
    let _ = conn.base().close().await;
    let mut back = tab.rows(&q("n112_tzd")).await;
    for r in back.iter_mut() {
        r[4] = "0".into();
    }
    assert_eq!(back, before, "export round trip");
    tab.ok("DROP TABLE IF EXISTS n112_tzd").await;
}

// ---- A MySQL swap stopped half way ----------------------------------------------------

fn root_cfg() -> Option<(db_client_lib::store::config::ConnectionConfig, Option<String>)> {
    let (mut cfg, _) = mysql_from_env()?;
    let root = std::env::var("TEST_MYSQL_ROOT_URL").ok().filter(|u| !u.is_empty())?;
    let (base, _) = root.split_once('?').unwrap_or((&root, ""));
    let opts = mysql_async::Opts::from_url(base).ok()?;
    cfg.user = opts.user().map(str::to_owned);
    cfg.database = Some("dbclient".into());
    Some((cfg, opts.pass().map(str::to_owned)))
}

/// The child process of `mysql_swap_crash_is_finished_at_start`: restores, and kills itself (`kill_now`, like `kill -9`) at the swap point
/// named in `DBC_T1_AT` (as a crash or a forced quit would).
#[tokio::test]
async fn child_restore() {
    let Some(dir) = std::env::var_os("DBC_T1_DIR") else { return };
    let at = std::env::var("DBC_T1_AT").unwrap();
    let env = Env::at(std::path::PathBuf::from(dir));
    let id = std::fs::read_to_string(env.dir.join("conn_id")).unwrap();
    let entry = std::fs::read_to_string(env.dir.join("entry_id")).unwrap();
    if let Ok(pw) = std::env::var("DBC_T1_PW") {
        env.state.remember_password(&id, pw).await;
    }
    db_client_lib::backup::restore::set_swap_hook(Some(std::sync::Arc::new(move |point: &str| {
        if point == at {
            kill_now();
        }
    })));
    let e = env.state.backups.store.find(&id, &entry).unwrap();
    let r = db_client_lib::commands::backup::backup_restore_in(&env.state, &env.request(&id, &e)).await;
    std::fs::write(env.dir.join("finished"), format!("{:?}", r.map(|_| ()).map_err(|e| e.message))).unwrap();
    std::mem::forget(env);
}

/// The app killed during a swap, at fixed points: right after the RENAME, and with
/// the child table's foreign key dropped but not added back (also: a trigger dropped, the old
/// table dropped). After a start, the clean-up puts the trigger and the foreign key back on the
/// table swapped in, drops the old table and adds the table's own constraint; nothing is left
/// in the record. Then one it can't finish: shown with what is missing, until fixed.
#[tokio::test]
async fn mysql_swap_crash_is_finished_at_start() {
    let Some((cfg, pw)) = root_cfg() else {
        skipped("mysql_swap_crash_is_finished_at_start", "needs TEST_MYSQL_URL and TEST_MYSQL_ROOT_URL (creating triggers needs root)");
        return;
    };
    use db_client_lib::backup::restore::{clean_leftovers, retry_leftovers, unfinished};
    let dbc_tables = "SELECT COALESCE(GROUP_CONCAT(TABLE_NAME ORDER BY TABLE_NAME), '') FROM information_schema.TABLES WHERE TABLE_SCHEMA = 'dbclient' AND TABLE_NAME LIKE '\\_\\_dbc\\_%'";
    for (at, unfixable) in [("renamed", false), ("fk_dropped", false), ("trigger_dropped", false), ("old_dropped", false), ("renamed", true)] {
        let label = format!("{at}{}", if unfixable { " (a child row the restored table doesn't have)" } else { "" });
        let dir = std::env::temp_dir().join(format!("n112_t1_{}", short()));
        let env = Env::at(dir.clone());
        let id = env.add(cfg.clone(), pw.clone()).await;
        let tab = env.tab(&id).await;
        // Intermediate tables an earlier failed run of this test left, pointing at its tables.
        let stale = "SELECT DISTINCT TABLE_NAME FROM information_schema.REFERENTIAL_CONSTRAINTS WHERE CONSTRAINT_SCHEMA = 'dbclient' AND TABLE_NAME LIKE '\\_\\_dbc\\_%' AND REFERENCED_TABLE_NAME LIKE 'n112\\_t1%'";
        for t in tab.rows(stale).await {
            tab.ok("DROP TABLE IF EXISTS n112_t1c").await;
            tab.ok(&format!("DROP TABLE IF EXISTS `{}`", t[0])).await;
        }
        let before_dbc = tab.rows(dbc_tables).await[0][0].clone();
        for s in [
            "DROP TABLE IF EXISTS n112_t1c",
            "DROP TABLE IF EXISTS n112_t1p",
            "DROP TABLE IF EXISTS n112_t1o",
            "CREATE TABLE n112_t1o (id int PRIMARY KEY)",
            "INSERT INTO n112_t1o VALUES (1)",
            // Rebuilt from the backup (a column added since) and swapped; its own foreign key
            // to n112_t1o is one of the constraints added back after the swap.
            "CREATE TABLE n112_t1p (id int PRIMARY KEY, v varchar(10), updated_at datetime(6), o int DEFAULT 1, CONSTRAINT n112_t1p_o FOREIGN KEY (o) REFERENCES n112_t1o (id))",
            "INSERT INTO n112_t1p (id, v, updated_at) VALUES (1, 'a', '2020-01-01'), (2, 'b', '2020-01-01'), (3, 'c', '2020-01-01')",
            "CREATE TABLE n112_t1c (id int PRIMARY KEY, pid int, CONSTRAINT n112_t1c_fk FOREIGN KEY (pid) REFERENCES n112_t1p (id) ON DELETE CASCADE)",
            "INSERT INTO n112_t1c VALUES (1, 1), (2, 2), (3, 3)",
            "CREATE TRIGGER n112_t1p_upd BEFORE UPDATE ON n112_t1p FOR EACH ROW SET NEW.updated_at = NOW(6)",
        ] {
            tab.ok(s).await;
        }
        tab.run_backup("UPDATE n112_t1p SET v = 'x'", Choice::Auto).await.unwrap();
        let e = env.last(&id);
        // The structure changes since, so the restore swaps the table.
        tab.ok("ALTER TABLE n112_t1p ADD COLUMN extra int").await;
        std::fs::write(dir.join("conn_id"), &id).unwrap();
        std::fs::write(dir.join("entry_id"), &e.id).unwrap();
        let mut cmd = std::process::Command::new(std::env::current_exe().unwrap());
        cmd.args(["child_restore", "--exact", "--nocapture", "--test-threads=1"]).env("DBC_T1_DIR", &dir).env("DBC_T1_AT", at);
        if let Some(p) = &pw {
            cmd.env("DBC_T1_PW", p);
        }
        let status = cmd.stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).status().unwrap();
        assert!(!status.success() && !dir.join("finished").exists(), "{label}: the child was killed at the point: {status:?} {:?}", std::fs::read_to_string(dir.join("finished")).ok());
        let after_kill = tab.rows(dbc_tables).await[0][0].clone();
        if at != "old_dropped" {
            assert!(after_kill.contains("__dbc_old_"), "{label}: stopped half way: {after_kill}");
        }
        if unfixable {
            // A parent row only the old table has, and a child row pointing at it.
            let old = after_kill.split(',').find(|t| t.starts_with("__dbc_old_")).unwrap().to_owned();
            tab.ok(&format!("INSERT INTO `{old}` (id, v, o) VALUES (99, 'old', 1)")).await;
            tab.ok("INSERT INTO n112_t1c VALUES (99, 99)").await;
        }
        drop(tab);
        // Start again: the clean-up.
        let env2 = Env::at(dir.clone());
        if let Some(p) = &pw {
            env2.state.remember_password(&id, p.clone()).await;
        }
        clean_leftovers(&env2.state).await;
        let tab = env2.tab(&id).await;
        let trig = "SELECT COALESCE(GROUP_CONCAT(EVENT_OBJECT_TABLE), '') FROM information_schema.TRIGGERS WHERE TRIGGER_SCHEMA = 'dbclient' AND TRIGGER_NAME = 'n112_t1p_upd'";
        let fk = "SELECT COALESCE(GROUP_CONCAT(REFERENCED_TABLE_NAME), '') FROM information_schema.REFERENTIAL_CONSTRAINTS WHERE CONSTRAINT_SCHEMA = 'dbclient' AND TABLE_NAME = 'n112_t1c'";
        let own = "SELECT COALESCE(GROUP_CONCAT(REFERENCED_TABLE_NAME), '') FROM information_schema.REFERENTIAL_CONSTRAINTS WHERE CONSTRAINT_SCHEMA = 'dbclient' AND TABLE_NAME = 'n112_t1p'";
        if unfixable {
            let u = unfinished(&env2.state, &id).await;
            assert_eq!(u.len(), 1, "{label}: shown: {u:?}");
            assert_eq!(u[0].table, "n112_t1p");
            let whats: Vec<&str> = u[0].problems.iter().map(|p| p.what.as_str()).collect();
            assert_eq!(whats, ["foreignKey", "keptOld"], "{label}: {u:?}");
            assert!(u[0].problems[0].name == "n112_t1c.n112_t1c_fk" && !u[0].problems[0].error.is_empty(), "{label}: {u:?}");
            // The view the backups page reads.
            let view = db_client_lib::commands::backup::backup_policy_get_in(&env2.state, &id).await;
            assert_eq!(view.unfinished, u);
            // Fixed by hand, then "check again".
            tab.ok("DELETE FROM n112_t1c WHERE id = 99").await;
            let left = retry_leftovers(&env2.state, &id).await.unwrap();
            assert!(left.is_empty(), "{label}: {left:?}");
        }
        assert_eq!(tab.rows(trig).await, [["n112_t1p"]], "{label}: the trigger is on the table swapped in");
        assert_eq!(tab.rows(fk).await, [["n112_t1p"]], "{label}: the child's foreign key points at it");
        assert_eq!(tab.rows(own).await, [["n112_t1o"]], "{label}: its own foreign key is back");
        assert_eq!(tab.rows(dbc_tables).await[0][0], before_dbc, "{label}: no intermediate table left");
        assert!(unfinished(&env2.state, &id).await.is_empty(), "{label}: nothing left in the record");
        // The data is the backup's, and the trigger works.
        assert_eq!(tab.rows("SELECT id, v FROM n112_t1p ORDER BY id").await, [["1", "a"], ["2", "b"], ["3", "c"]], "{label}");
        tab.ok("UPDATE n112_t1p SET v = 'z' WHERE id = 1").await;
        let r = tab.rows("SELECT updated_at > '2021-01-01' FROM n112_t1p WHERE id = 1").await;
        assert_eq!(r, [["1"]], "{label}: the trigger fires");
        // The child's foreign key works (ON DELETE CASCADE).
        tab.ok("DELETE FROM n112_t1p WHERE id = 3").await;
        assert_eq!(tab.rows("SELECT count(*) FROM n112_t1c WHERE pid = 3").await, [["0"]], "{label}: cascade");
        for s in ["DROP TABLE IF EXISTS n112_t1c", "DROP TABLE IF EXISTS n112_t1p", "DROP TABLE IF EXISTS n112_t1o"] {
            tab.ok(s).await;
        }
        drop(tab);
        drop(env2);
        drop(env);
    }
}

// ---- Another connection holds the table's lock -----------------------------------------

/// A restore of two tables whose second is locked past the limit: every
/// connection the restore uses (the fresh preview, the "before restore" backup, the restore)
/// waits at most about 10 s, then stops with "the table is locked by another connection" and
/// changes nothing. Once the lock goes, the same restore works. MySQL: an InnoDB table (merged
/// in a transaction) and a MyISAM one (swapped); PostgreSQL: a table locked ACCESS EXCLUSIVE.
#[tokio::test]
async fn lock_held_by_another_connection() {
    use db_client_lib::drivers::DbKind;
    use db_client_lib::commands::backup::{backup_preview_in, backup_restore_in};
    let limit = std::time::Duration::from_secs(20);
    const HANG: std::time::Duration = std::time::Duration::from_secs(60);
    // It counts every `__dbc_…` table of the database: one of its own.
    own_db(DbKind::Mysql, "g1_lock_held_by_another_connection", async |env, id, db| {
        use mysql_async::prelude::Queryable;
        let tab = env.tab(id).await;
        for engine in ["InnoDB", "MyISAM"] {
            tab.ok("DROP TABLE IF EXISTS n112_t2m").await;
            tab.ok(&format!("CREATE TABLE n112_t2m (id int PRIMARY KEY, v varchar(10)) ENGINE = {engine}")).await;
            tab.ok("INSERT INTO n112_t2m VALUES (1, 'a'), (2, 'b')").await;
            tab.run_backup("UPDATE n112_t2m SET v = 'x'", Choice::Auto).await.unwrap();
            let e = env.last(id);
            let req = env.request(id, &e);
            let url = std::env::var("TEST_MYSQL_ROOT_URL").unwrap();
            let at = mysql_async::Opts::from_url(url.split('?').next().unwrap()).unwrap();
            let pool = mysql_async::Pool::new(mysql_async::OptsBuilder::from_opts(at).db_name(Some(db)));
            let mut hold = pool.get_conn().await.unwrap();
            hold.query_drop("LOCK TABLES n112_t2m WRITE").await.unwrap();
            for what in ["preview", "restore"] {
                let t0 = std::time::Instant::now();
                // A lost lock limit fails here instead of hanging the run.
                let r = tokio::time::timeout(HANG, async {
                    if what == "preview" { backup_preview_in(&env.state, &req).await.map(|_| ()) } else { backup_restore_in(&env.state, &req).await.map(|_| ()) }
                })
                .await
                .unwrap_or_else(|_| panic!("{engine} {what}: still waiting after {HANG:?}: the lock limit is gone"));
                assert!(t0.elapsed() < limit, "{engine} {what}: waited {:?}", t0.elapsed());
                let err = r.expect_err(&format!("{engine} {what}: stops while the lock is held"));
                assert_eq!(err.code.as_deref(), Some("BACKUP_TABLE_LOCKED"), "{engine} {what}: {err} {:?}", err.code);
                assert!(err.message.contains("别的连接锁着"), "{engine} {what}: {}", err.message);
            }
            hold.query_drop("UNLOCK TABLES").await.unwrap();
            drop(hold);
            pool.disconnect().await.unwrap();
            assert_eq!(tab.rows("SELECT v FROM n112_t2m ORDER BY id").await, [["x"], ["x"]], "{engine}: nothing changed");
            let left = tab.rows("SELECT COUNT(*) FROM information_schema.TABLES WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME LIKE '\\_\\_dbc\\_%'").await;
            assert_eq!(left, [["0"]], "{engine}: no intermediate table left");
            env.restore(&req).await;
            assert_eq!(tab.rows("SELECT v FROM n112_t2m ORDER BY id").await, [["a"], ["b"]], "{engine}: restores once the lock is gone");
        }
        tab.ok("DROP TABLE IF EXISTS n112_t2m").await;
    })
    .await;
    own_db(DbKind::Postgres, "g1_lock_held_by_another_connection", async |env, id, db| {
        let tab = env.tab(id).await;
        tab.ok("DROP TABLE IF EXISTS n112_t2p").await;
        tab.ok("CREATE TABLE n112_t2p (id int PRIMARY KEY, v text)").await;
        tab.ok("INSERT INTO n112_t2p VALUES (1, 'a'), (2, 'b')").await;
        tab.run_backup("UPDATE n112_t2p SET v = 'x'", Choice::Auto).await.unwrap();
        let e = env.last(id);
        let req = env.request(id, &e);
        let (hold, c) = std::env::var("TEST_PG_URL").unwrap().parse::<tokio_postgres::Config>().unwrap().dbname(db).connect(tokio_postgres::NoTls).await.unwrap();
        let task = tokio::spawn(c);
        hold.batch_execute("BEGIN; LOCK TABLE n112_t2p IN ACCESS EXCLUSIVE MODE").await.unwrap();
        for what in ["preview", "restore"] {
            let t0 = std::time::Instant::now();
            let r = tokio::time::timeout(HANG, async {
                if what == "preview" { backup_preview_in(&env.state, &req).await.map(|_| ()) } else { backup_restore_in(&env.state, &req).await.map(|_| ()) }
            })
            .await
            .unwrap_or_else(|_| panic!("pg {what}: still waiting after {HANG:?}: the lock limit is gone"));
            assert!(t0.elapsed() < limit, "pg {what}: waited {:?}", t0.elapsed());
            let err = r.expect_err(&format!("pg {what}: stops while the lock is held"));
            assert_eq!(err.code.as_deref(), Some("BACKUP_TABLE_LOCKED"), "pg {what}: {err} {:?}", err.code);
        }
        hold.batch_execute("ROLLBACK").await.unwrap();
        drop(hold);
        task.abort();
        assert_eq!(tab.rows("SELECT v FROM n112_t2p ORDER BY id").await, [["x"], ["x"]], "pg: nothing changed");
        env.restore(&req).await;
        assert_eq!(tab.rows("SELECT v FROM n112_t2p ORDER BY id").await, [["a"], ["b"]]);
        tab.ok("DROP TABLE IF EXISTS n112_t2p").await;
    })
    .await;
}

// ---- Rows chosen in "Run SQL File": one entry, back to before the file ------------------

struct Answer(db_client_lib::transfer::job::Decision);

impl db_client_lib::transfer::job::Sink for Answer {
    fn progress(&self, _: &db_client_lib::transfer::job::Progress) {}
    fn ask(&self, _: db_client_lib::transfer::job::Question, answer: tokio::sync::oneshot::Sender<db_client_lib::transfer::job::Decision>) {
        let _ = answer.send(self.0);
    }
}

async fn run_file(env: &Env, id: &str, name: &str, body: &str, answer: db_client_lib::transfer::job::Decision) -> db_client_lib::transfer::job::Summary {
    use db_client_lib::commands::backup::FileHook;
    use db_client_lib::transfer::job::Job;
    use db_client_lib::transfer::sqlfile::{run_hooked, SqlFileRequest};
    let file = env.dir.join(name);
    std::fs::write(&file, body).unwrap();
    let cfg = env.state.store.get(id).await.unwrap();
    let kind = cfg.kind;
    let conn = env.state.open_dedicated(id, None).await.unwrap();
    let rel = conn.relational().unwrap().clone();
    let job = Job::new("n112", std::sync::Arc::new(Answer(answer)));
    let hook = FileHook::new(&env.state, env.state.saved(&cfg.id).await.unwrap(), rel.clone(), None, Choice::Auto, name.into(), Some(job.clone()), true, false);
    let req: SqlFileRequest = serde_json::from_value(serde_json::json!({ "path": file.to_string_lossy() })).unwrap();
    let out = run_hooked(rel, kind, &req, &job, Some(&hook)).await;
    let _ = conn.base().close().await;
    out.unwrap()
}

/// A small table backed up whole, a big one
/// over the limit with "rows of each statement" chosen; row 1 changed by statements 2, 3, 4,
/// row 2 first by statement 4. One entry ("Before running …sql"), and restoring it puts both
/// tables back as they were before the file (row 2 included).
#[tokio::test]
async fn rows_mode_one_entry_back_to_before_the_file() {
    use db_client_lib::transfer::job::Decision;
    let Some((cfg, pw)) = pg_from_env() else { return };
    let env = Env::new();
    let id = env.add(cfg, pw).await;
    let tab = env.tab(&id).await;
    tab.ok("DROP TABLE IF EXISTS n112_t3b, n112_t3s").await;
    tab.ok("CREATE TABLE n112_t3b (id int PRIMARY KEY, v text)").await;
    tab.ok("INSERT INTO n112_t3b SELECT g, repeat('b', 400) FROM generate_series(1, 6000) g").await;
    tab.ok("ANALYZE n112_t3b").await;
    tab.ok("CREATE TABLE n112_t3s (id int PRIMARY KEY, v text)").await;
    tab.ok("INSERT INTO n112_t3s VALUES (1, 's1'), (2, 's2')").await;
    env.set_limit_before(1);
    let before_b = tab.rows("SELECT id, v FROM n112_t3b WHERE id <= 3 ORDER BY id").await;
    let n0 = env.list(&id).len();
    let body = "UPDATE n112_t3s SET v = 'x';\nUPDATE n112_t3b SET v = 'one' WHERE id = 1;\nUPDATE n112_t3b SET v = 'two' WHERE id = 1;\nUPDATE n112_t3b SET v = 'three' WHERE id IN (1, 2);\n";
    let out = run_file(&env, &id, "n112_t3rows.sql", body, Decision::RowsOnly).await;
    let list = env.list(&id);
    assert_eq!(list.len() - n0, 1, "one entry: {:?}", list.iter().skip(n0).map(|e| (&e.source, &e.tables)).collect::<Vec<_>>());
    let e = list.last().unwrap().clone();
    match &e.source {
        db_client_lib::backup::model::Source::BeforeChange { statement, .. } => assert_eq!(statement.as_deref(), Some("n112_t3rows.sql")),
        s => panic!("{s:?}"),
    }
    let tables: Vec<(String, u64, bool)> = e.tables.iter().map(|t| (t.name.clone(), t.rows, t.partial)).collect();
    assert_eq!(tables, [("n112_t3s".to_owned(), 2, false), ("n112_t3b".to_owned(), 2, true)], "the small table whole, rows 1 and 2 of the big one");
    let notes = out.notes.join("\n");
    assert!(notes.contains("n112_t3s") && notes.contains("n112_t3b（改到的行）") && !notes.contains("另有"), "{notes}");
    // Restore that one entry: as before the file. (The run was opened without a database, so
    // the entry's place reads differently: the name the preview asks for is typed.)
    let mut req = env.request(&id, &e);
    req.confirm = env.preview(&req).await.confirm_name;
    env.restore(&req).await;
    assert_eq!(tab.rows("SELECT id, v FROM n112_t3b WHERE id <= 3 ORDER BY id").await, before_b, "row 1 and row 2 as before the file");
    assert_eq!(tab.rows("SELECT id, v FROM n112_t3s ORDER BY id").await, [["1", "s1"], ["2", "s2"]]);
    tab.ok("DROP TABLE IF EXISTS n112_t3b, n112_t3s").await;
}

// ---- A table a trigger writes: "back it up too and retry" -------------------------------

struct AlsoAnswer(std::sync::Mutex<Vec<db_client_lib::transfer::job::Question>>);

impl db_client_lib::transfer::job::Sink for AlsoAnswer {
    fn progress(&self, _: &db_client_lib::transfer::job::Progress) {}
    fn ask(&self, q: db_client_lib::transfer::job::Question, answer: tokio::sync::oneshot::Sender<db_client_lib::transfer::job::Decision>) {
        use db_client_lib::transfer::job::Decision;
        let d = if q.also_back_up.is_some() { Decision::BackUpAlso } else { Decision::Abort };
        self.0.lock().unwrap().push(q);
        let _ = answer.send(d);
    }
}

/// Statement 2 of a file updates a table whose trigger writes a log table.
/// The check after it finds the log table changed and not backed up and undoes it; the
/// question offers "back up public.n112_t6log too and retry". Answered so, the log table goes
/// into the run's one backup and the file goes on from that statement; restoring the entry
/// puts both tables back.
#[tokio::test]
async fn trigger_table_backed_up_too_and_retried() {
    use db_client_lib::commands::backup::FileHook;
    use db_client_lib::transfer::job::Job;
    use db_client_lib::transfer::sqlfile::{run_hooked, SqlFileRequest};
    let Some((cfg, pw)) = pg_from_env() else { return };
    let env = Env::new();
    let id = env.add(cfg, pw).await;
    let tab = env.tab(&id).await;
    for s in [
        "DROP TABLE IF EXISTS n112_t6, n112_t6log, n112_t6o",
        "CREATE TABLE n112_t6 (id int PRIMARY KEY, v text)",
        "INSERT INTO n112_t6 VALUES (1, 'a'), (2, 'b')",
        "CREATE TABLE n112_t6o (id int PRIMARY KEY, v text)",
        "INSERT INTO n112_t6o VALUES (1, 'o')",
        "CREATE TABLE n112_t6log (id serial PRIMARY KEY, what text)",
        "INSERT INTO n112_t6log (what) VALUES ('seed')",
        // The trigger also deletes from the log (a change a backup
        // has to cover; rows only added need none).
        "CREATE OR REPLACE FUNCTION n112_t6trg() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO n112_t6log (what) VALUES (NEW.v); DELETE FROM n112_t6log WHERE what = 'seed'; RETURN NEW; END $$",
        "CREATE TRIGGER n112_t6_log AFTER UPDATE ON n112_t6 FOR EACH ROW EXECUTE FUNCTION n112_t6trg()",
    ] {
        tab.ok(s).await;
    }
    let n0 = env.list(&id).len();
    let body = "UPDATE n112_t6o SET v = 'x';\nUPDATE n112_t6 SET v = 'x';\nUPDATE n112_t6o SET v = 'y';\n";
    let file = env.dir.join("n112_t6.sql");
    std::fs::write(&file, body).unwrap();
    let cfg = env.state.store.get(&id).await.unwrap();
    let conn = env.state.open_dedicated(&id, None).await.unwrap();
    let rel = conn.relational().unwrap().clone();
    let sink = std::sync::Arc::new(AlsoAnswer(Default::default()));
    let job = Job::new("n112", sink.clone());
    let hook = FileHook::new(&env.state, env.state.saved(&cfg.id).await.unwrap(), rel.clone(), None, Choice::Auto, "n112_t6.sql".into(), Some(job.clone()), true, false);
    let req: SqlFileRequest = serde_json::from_value(serde_json::json!({ "path": file.to_string_lossy() })).unwrap();
    let out = run_hooked(rel, cfg.kind, &req, &job, Some(&hook)).await.unwrap();
    let _ = conn.base().close().await;
    let asks = sink.0.lock().unwrap().clone();
    assert_eq!(asks.len(), 1, "asked once");
    assert_eq!(asks[0].statement, 2);
    assert_eq!(asks[0].error.code.as_deref(), Some("BACKUP_NOT_COVERED"));
    assert_eq!(asks[0].also_back_up.as_deref(), Some(&["public.n112_t6log".to_owned()][..]));
    assert_eq!((out.rows, out.skipped), (3, 0), "every statement ran: {:?}", out.notes);
    assert_eq!(tab.rows("SELECT v FROM n112_t6 ORDER BY id").await, [["x"], ["x"]]);
    assert_eq!(tab.rows("SELECT what FROM n112_t6log ORDER BY id").await, [["x"], ["x"]], "the trigger ran once per row (the undone try left nothing)");
    let list = env.list(&id);
    assert_eq!(list.len() - n0, 1, "one entry");
    let e = list.last().unwrap().clone();
    let mut names: Vec<String> = e.tables.iter().map(|t| t.name.clone()).collect();
    names.sort();
    assert_eq!(names, ["n112_t6", "n112_t6log", "n112_t6o"]);
    let mut req = env.request(&id, &e);
    let p = env.preview(&req).await;
    req.confirm = p.confirm_name;
    env.restore(&req).await;
    assert_eq!(tab.rows("SELECT v FROM n112_t6 ORDER BY id").await, [["a"], ["b"]]);
    assert_eq!(tab.rows("SELECT v FROM n112_t6o").await, [["o"]]);
    // The log as backed up: the seed row is back. (Rows added after a backup stay unless
    // "delete rows added since" is chosen.)
    assert!(tab.rows("SELECT what FROM n112_t6log ORDER BY id").await.contains(&vec!["seed".to_owned()]), "the seed row is back");
    tab.ok("DROP TABLE IF EXISTS n112_t6, n112_t6log, n112_t6o").await;
    tab.ok("DROP FUNCTION IF EXISTS n112_t6trg()").await;
}

// ---- The preview without the rights to create triggers --------------------------------------

/// The plain test account (binary logging on, no SUPER): a table with triggers that would be
/// swapped is shown blocked in the preview, with "Restore as New Table" suggested (the button
/// is off: the restore refuses the same way); restoring as a new table works. Root can.
#[tokio::test]
async fn preview_without_trigger_rights() {
    use mysql_async::prelude::Queryable;
    use db_client_lib::backup::restore::Method;
    let (Some((cfg, pw)), Some((rcfg, rpw))) = (mysql_from_env(), root_cfg()) else {
        skipped("preview_without_trigger_rights", "needs TEST_MYSQL_URL and TEST_MYSQL_ROOT_URL (creating triggers needs root)");
        return;
    };
    let env = Env::new();
    let id = env.add(cfg, pw).await;
    let tab = env.tab(&id).await;
    tab.ok("DROP TABLE IF EXISTS n112_t7").await;
    tab.ok("CREATE TABLE n112_t7 (id int PRIMARY KEY, v varchar(10), updated_at datetime(6))").await;
    tab.ok("INSERT INTO n112_t7 VALUES (1, 'a', '2020-01-01')").await;
    {
        let root = std::env::var("TEST_MYSQL_ROOT_URL").unwrap();
        let pool = mysql_async::Pool::new(mysql_async::Opts::from_url(root.split('?').next().unwrap()).unwrap());
        let mut c = pool.get_conn().await.unwrap();
        c.query_drop("CREATE TRIGGER dbclient.n112_t7_upd BEFORE UPDATE ON dbclient.n112_t7 FOR EACH ROW SET NEW.updated_at = NOW(6)").await.unwrap();
        drop(c);
        pool.disconnect().await.unwrap();
    }
    tab.run_backup("UPDATE n112_t7 SET v = 'x'", Choice::Auto).await.unwrap();
    let e = env.last(&id);
    let p = env.preview(&env.request(&id, &e)).await;
    let t = &p.tables[0];
    assert_eq!((t.method, t.swap_reason.as_deref()), (Method::Blocked, Some("triggers")));
    let why = t.blocked.clone().unwrap_or_default();
    assert!(why.contains("恢复成新表") && why.contains("log_bin_trust_function_creators") && why.contains("RDS"), "{why}");
    // As a new table: no triggers to create.
    let mut req = env.request(&id, &e);
    req.as_new = true;
    let p = env.preview(&req).await;
    assert_eq!(p.tables[0].method, Method::NewTable);
    let out = env.restore(&req).await;
    let new = out.tables[0].new_name.clone().expect("a new table");
    assert_eq!(tab.rows(&format!("SELECT v FROM `{new}`")).await, [["a"]]);
    tab.ok(&format!("DROP TABLE IF EXISTS `{new}`")).await;
    // Root may: the swap is offered.
    let rid = env.add(rcfg, rpw).await;
    let p = env.preview(&env.request(&rid, &e)).await;
    assert_eq!(p.tables[0].method, Method::Rebuild, "{:?}", p.tables[0].blocked);
    tab.ok("DROP TABLE IF EXISTS n112_t7").await;
}

// ---- The failing statement's table doesn't exist -----------------------------------------

/// A file whose statement 2 names a table that isn't there: the question is that error ("does
/// not exist"), not "the backup before changes needs your decision" first.
#[tokio::test]
async fn missing_table_reported_as_such() {
    let Some((cfg, pw)) = pg_from_env() else { return };
    let env = Env::new();
    let id = env.add(cfg, pw).await;
    let tab = env.tab(&id).await;
    tab.ok("DROP TABLE IF EXISTS n112_t8, n112_t8_nosuch").await;
    tab.ok("CREATE TABLE n112_t8 (id int PRIMARY KEY, v text)").await;
    tab.ok("INSERT INTO n112_t8 VALUES (1, 'a')").await;
    let file = env.dir.join("n112_t8.sql");
    std::fs::write(&file, "UPDATE n112_t8 SET v = 'x';\nUPDATE n112_t8_nosuch SET v = 'x';\nDELETE FROM n112_t8_nosuch;\n").unwrap();
    let cfg = env.state.store.get(&id).await.unwrap();
    let conn = env.state.open_dedicated(&id, None).await.unwrap();
    let rel = conn.relational().unwrap().clone();
    let sink = std::sync::Arc::new(AlsoAnswer(Default::default()));
    let job = db_client_lib::transfer::job::Job::new("n112", sink.clone());
    let hook = db_client_lib::commands::backup::FileHook::new(&env.state, env.state.saved(&cfg.id).await.unwrap(), rel.clone(), None, Choice::Auto, "n112_t8.sql".into(), Some(job.clone()), true, false);
    let req: db_client_lib::transfer::sqlfile::SqlFileRequest = serde_json::from_value(serde_json::json!({ "path": file.to_string_lossy(), "skipErrors": false })).unwrap();
    let _ = db_client_lib::transfer::sqlfile::run_hooked(rel, cfg.kind, &req, &job, Some(&hook)).await;
    let _ = conn.base().close().await;
    let asks = sink.0.lock().unwrap().clone();
    assert!(!asks.is_empty());
    let q = &asks[0];
    assert_eq!(q.statement, 2);
    assert_eq!(q.error.code.as_deref(), Some("BACKUP_TABLE_NOT_FOUND"), "{:?}", q.error);
    assert!(q.error.message.contains("找不到表 n112_t8_nosuch"), "{}", q.error.message);
    tab.ok("DROP TABLE IF EXISTS n112_t8").await;
}
