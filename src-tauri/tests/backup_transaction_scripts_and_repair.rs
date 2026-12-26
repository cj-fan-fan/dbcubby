//! The backup before changes (1.12.0): scripts that are one transaction (`BEGIN; …; COMMIT;`),
//! what the run record says, repairs of a MySQL swap at the next start, a BEGIN with settings.
//! Temporary objects: `n112_u…`.
#![allow(clippy::disallowed_methods)] // tokio::spawn / tokio::test in tests
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

mod backup_common;

use backup_common::*;
use db_client_lib::backup::before::{Choice, Why};
use db_client_lib::drivers::TxStatus;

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

async fn tx_status(tab: &Tab<'_>) -> TxStatus {
    let (conn, _) = tab.env.state.session_entry(&tab.sid).await.unwrap();
    conn.relational().unwrap().tx_status()
}

fn s(v: &[&[&str]]) -> Vec<Vec<String>> {
    v.iter().map(|r| r.iter().map(|c| (*c).to_owned()).collect()).collect()
}

// ---- `BEGIN; …; COMMIT;` in the editor -----------------------------------------------

/// One `BEGIN; UPDATE …; COMMIT;` backs up, runs without asking and commits; with a
/// `COMMIT; DELETE …` after it, or a `ROLLBACK` at the end, it is still asked about.
async fn m1_case(env: &Env, id: &str, begin: &str) {
    let tab = env.tab(id).await;
    tab.ok("DROP TABLE IF EXISTS n112_u1").await;
    tab.ok("CREATE TABLE n112_u1 (id int PRIMARY KEY, v varchar(20))").await;
    tab.ok("INSERT INTO n112_u1 VALUES (1, 'a'), (2, 'b'), (3, 'c')").await;

    let sql = format!("{begin};\nUPDATE n112_u1 SET v = 'x' WHERE id = 1;\nCOMMIT;");
    let plan = env.plan(&tab, std::slice::from_ref(&sql)).await;
    assert!(plan[0].why.is_none() && !plan[0].needs_decision, "{sql}: {:?}", plan[0]);
    let n0 = env.list(id).len();
    tab.run_backup(&sql, Choice::Auto).await.unwrap_or_else(|e| panic!("{sql}: {e} {:?}", e.code));
    assert_eq!(env.list(id).len(), n0 + 1, "{sql}: backed up");
    let e = env.last(id);
    assert_eq!(e.tables.iter().map(|t| t.name.as_str()).collect::<Vec<_>>(), ["n112_u1"]);
    assert!(e.outcome.is_none(), "committed, not pending: {:?}", e.outcome);
    assert_eq!(tx_status(&tab).await, TxStatus::Idle, "{sql}: no transaction left open");
    assert_eq!(tab.rows("SELECT v FROM n112_u1 WHERE id = 1").await, s(&[&["x"]]));
    // The backup restores the row as it was.
    env.restore(&env.request(id, &e)).await;
    assert_eq!(tab.rows("SELECT v FROM n112_u1 WHERE id = 1").await, s(&[&["a"]]));

    for sql in [
        format!("{begin}; UPDATE n112_u1 SET v = 'y' WHERE id = 2; COMMIT; DELETE FROM n112_u1 WHERE id = 3"),
        format!("{begin}; UPDATE n112_u1 SET v = 'y' WHERE id = 2; ROLLBACK;"),
        format!("{begin}; UPDATE n112_u1 SET v = 'y' WHERE id = 2; COMMIT; {begin}; DELETE FROM n112_u1 WHERE id = 3; COMMIT"),
    ] {
        let plan = env.plan(&tab, std::slice::from_ref(&sql)).await;
        assert!(matches!(plan[0].why, Some(Why::Transaction { .. })), "{sql}: {:?}", plan[0].why);
        let n0 = env.list(id).len();
        let err = tab.run_backup(&sql, Choice::Auto).await.unwrap_err();
        assert_eq!(err.code.as_deref(), Some("BACKUP_DECISION"), "{sql}: {err}");
        assert_eq!(env.list(id).len(), n0);
        assert_eq!(tab.rows("SELECT v FROM n112_u1 ORDER BY id").await, s(&[&["a"], &["b"], &["c"]]), "{sql}: nothing ran");
    }
    tab.ok("DROP TABLE n112_u1").await;
}

#[tokio::test]
async fn sqlite_one_transaction_script() {
    let env = Env::new();
    let id = env.sqlite_conn().await;
    m1_case(&env, &id, "BEGIN").await;
}

#[tokio::test]
async fn postgres_one_transaction_script() {
    let Some((env, id)) = pg().await else {
        return skipped("postgres_one_transaction_script", "TEST_PG_URL not set");
    };
    m1_case(&env, &id, "BEGIN").await;
    m1_case(&env, &id, "START TRANSACTION").await;

    // A rule changes another table: the check before the commit still stops the script.
    let tab = env.tab(&id).await;
    for sql in [
        "DROP TABLE IF EXISTS n112_u1m, n112_u1side CASCADE",
        "CREATE TABLE n112_u1m (id int PRIMARY KEY)",
        "CREATE TABLE n112_u1side (id int PRIMARY KEY)",
        "INSERT INTO n112_u1m VALUES (1),(2)",
        "INSERT INTO n112_u1side VALUES (1),(2)",
        "CREATE RULE n112_u1rule AS ON DELETE TO n112_u1m DO ALSO DELETE FROM n112_u1side WHERE id = OLD.id",
    ] {
        tab.ok(sql).await;
    }
    let n0 = env.list(&id).len();
    let err = tab.run_backup("BEGIN; DELETE FROM n112_u1m WHERE id = 1; COMMIT;", Choice::Auto).await.unwrap_err();
    assert_eq!(err.code.as_deref(), Some("BACKUP_NOT_COVERED"), "{err}");
    assert!(err.message.contains("n112_u1side"), "{err}");
    assert_eq!(tab.rows("SELECT count(*) FROM n112_u1m").await, s(&[&["2"]]), "rolled back");
    assert_eq!(tab.rows("SELECT count(*) FROM n112_u1side").await, s(&[&["2"]]), "rolled back");
    assert_eq!(env.list(&id).len(), n0, "the backup of a change undone goes");
    assert_eq!(tx_status(&tab).await, TxStatus::Idle);
    tab.ok("DROP TABLE n112_u1m, n112_u1side CASCADE").await;
}

#[tokio::test]
async fn mysql_one_transaction_script() {
    let Some((env, id)) = my().await else {
        return skipped("mysql_one_transaction_script", "TEST_MYSQL_URL not set");
    };
    m1_case(&env, &id, "START TRANSACTION").await;
    m1_case(&env, &id, "BEGIN").await;

    // DDL in the middle commits on its own: when a later statement fails, the backup stays
    // (the change before the failure may be in).
    let tab = env.tab(&id).await;
    tab.ok("DROP TABLE IF EXISTS n112_u1d").await;
    tab.ok("CREATE TABLE n112_u1d (id int PRIMARY KEY, v varchar(20), w int)").await;
    tab.ok("INSERT INTO n112_u1d VALUES (1, 'a', 1), (2, 'b', 2)").await;
    let n0 = env.list(&id).len();
    let sql = "BEGIN; UPDATE n112_u1d SET v = 'x' WHERE id = 1; ALTER TABLE n112_u1d DROP COLUMN w; INSERT INTO n112_u1d VALUES (2, 'dup'); COMMIT;";
    let plan = env.plan(&tab, &[sql.to_owned()]).await;
    assert!(plan[0].why.is_none(), "{:?}", plan[0].why);
    let err = tab.run_backup(sql, Choice::Auto).await.unwrap_err();
    assert_ne!(err.code.as_deref(), Some("BACKUP_DECISION"), "{err}");
    assert!(err.message.contains("Duplicate"), "the server's message first: {err}");
    let hint = err.hint.clone().unwrap_or_default();
    assert!(hint.contains("中间的 DDL 让 MySQL 自动提交了") && hint.contains("备份留着"), "says what is in and that the backup stays: {hint:?}");
    assert_eq!(env.list(&id).len(), n0 + 1, "kept: the ALTER committed");
    assert_eq!(tx_status(&tab).await, TxStatus::Idle);
    tab.ok("DROP TABLE n112_u1d").await;
}

/// Manual commit with the user's transaction open: the script's `COMMIT` would end theirs, so
/// it is asked about as before, and nothing is committed.
#[tokio::test]
async fn inside_the_users_transaction_is_asked() {
    use db_client_lib::commands::query::execute_with;
    let env = Env::new();
    let id = env.sqlite_conn().await;
    let tab = env.tab(&id).await;
    tab.ok("CREATE TABLE n112_u1t (id int PRIMARY KEY, v text)").await;
    tab.ok("INSERT INTO n112_u1t VALUES (1, 'a'), (2, 'b')").await;
    execute_with(&env.state, &tab.sid, "UPDATE n112_u1t SET v = 'mine' WHERE id = 2".into(), None, None, true, None, Choice::Auto).await.unwrap();
    assert_eq!(tx_status(&tab).await, TxStatus::Active);
    let sql = "BEGIN; UPDATE n112_u1t SET v = 'x' WHERE id = 1; COMMIT;";
    let plan = env.plan(&tab, &[sql.to_owned()]).await;
    assert!(matches!(plan[0].why, Some(Why::Transaction { .. })), "{:?}", plan[0].why);
    let err = execute_with(&env.state, &tab.sid, sql.into(), None, None, true, None, Choice::Auto).await.unwrap_err();
    assert_eq!(err.code.as_deref(), Some("BACKUP_DECISION"), "{err}");
    assert_eq!(tx_status(&tab).await, TxStatus::Active, "the user's transaction is still open");
    execute_with(&env.state, &tab.sid, "ROLLBACK".into(), None, None, true, None, Choice::Skip).await.unwrap();
    assert_eq!(tab.rows("SELECT v FROM n112_u1t ORDER BY id").await, s(&[&["a"], &["b"]]));
}

// ---- What the run record says ------------------------------------------------------

async fn run_task(env: &Env, conn_id: &str, script: &std::path::Path) -> db_client_lib::error::DbResult<db_client_lib::schedule::run::Outcome> {
    use db_client_lib::schedule::model::{Action, ScriptSource, Task};
    use db_client_lib::schedule::run::{execute, RunCtx};
    let task = Task {
        id: "n112_utask".into(),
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
            require_backup: false,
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

/// A small table, the backup folder not writable, a scheduled run allowed to
/// go on. The record gives the real reason for the table, never "over the limit".
#[tokio::test]
async fn failed_backup_says_its_real_reason() {
    let Some((env, id)) = task_env_pg().await else {
        return skipped("failed_backup_says_its_real_reason", "TEST_PG_URL not set");
    };
    let tab = env.tab(&id).await;
    tab.ok("DROP TABLE IF EXISTS n112_u2a").await;
    tab.ok("CREATE TABLE n112_u2a (id int PRIMARY KEY, v text)").await;
    tab.ok("INSERT INTO n112_u2a VALUES (1, 'a'), (2, 'b')").await;
    let script = env.dir.join("n112_u2.sql");
    std::fs::write(&script, "UPDATE n112_u2a SET v = 'z';\nUPDATE n112_u2a SET v = 'after' WHERE id = 1;\n").unwrap();
    env.break_backups(true);
    let r = run_task(&env, &id, &script).await;
    env.break_backups(false);
    let o = r.unwrap_or_else(|e| panic!("runs: {e}"));
    assert_eq!(tab.rows("SELECT v FROM n112_u2a ORDER BY id").await, s(&[&["after"], &["z"]]));
    let notes = o.notes.join("\n");
    assert!(!notes.contains("超过改之前备份的上限"), "not over the limit: {notes}");
    assert!(notes.contains("没有备份：public.n112_u2a（备份没有成功）"), "the table with its reason, once: {notes}");
    assert!(!notes.contains("（备份没有成功（"), "no brackets in brackets: {notes}");
    assert!(notes.contains("第 1 条语句没有备份：备份没有成功"), "{notes}");
    tab.ok("DROP TABLE n112_u2a").await;
}

struct AlsoAnswer;

impl db_client_lib::transfer::job::Sink for AlsoAnswer {
    fn progress(&self, _: &db_client_lib::transfer::job::Progress) {}
    fn ask(&self, q: db_client_lib::transfer::job::Question, answer: tokio::sync::oneshot::Sender<db_client_lib::transfer::job::Decision>) {
        use db_client_lib::transfer::job::Decision;
        let _ = answer.send(if q.also_back_up.is_some() { Decision::BackUpAlso } else { Decision::Abort });
    }
}

/// The table a trigger writes is over the limit, "back it up too" is chosen.
/// The record says what happened ("… over the limit, this statement was skipped"), not the
/// question that was asked.
#[tokio::test]
async fn also_backup_over_the_limit_says_what_happened() {
    use db_client_lib::commands::backup::FileHook;
    use db_client_lib::transfer::job::Job;
    use db_client_lib::transfer::sqlfile::{run_hooked, SqlFileRequest};
    let Some((cfg, pw)) = pg_from_env() else {
        return skipped("also_backup_over_the_limit_says_what_happened", "TEST_PG_URL not set");
    };
    let env = Env::new();
    let id = env.add(cfg, pw).await;
    let tab = env.tab(&id).await;
    for sql in [
        "DROP TABLE IF EXISTS n112_u3, n112_u3log",
        "DROP FUNCTION IF EXISTS n112_u3trg()",
        "CREATE TABLE n112_u3 (id int PRIMARY KEY, v text)",
        "INSERT INTO n112_u3 VALUES (1, 'a'), (2, 'b')",
        "CREATE TABLE n112_u3log (id serial PRIMARY KEY, what text)",
        "INSERT INTO n112_u3log (what) SELECT repeat('l', 400) FROM generate_series(1, 6000)",
        "INSERT INTO n112_u3log (what) VALUES ('seed')",
        "ANALYZE n112_u3log",
        "CREATE FUNCTION n112_u3trg() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN DELETE FROM n112_u3log WHERE what = 'seed'; RETURN NEW; END $$",
        "CREATE TRIGGER n112_u3_log AFTER UPDATE ON n112_u3 FOR EACH ROW EXECUTE FUNCTION n112_u3trg()",
    ] {
        tab.ok(sql).await;
    }
    env.set_limit_before(1);
    let file = env.dir.join("n112_u3.sql");
    std::fs::write(&file, "UPDATE n112_u3 SET v = 'x';\nINSERT INTO n112_u3 VALUES (3, 'c');\n").unwrap();
    let cfg = env.state.store.get(&id).await.unwrap();
    let conn = env.state.open_dedicated(&id, None).await.unwrap();
    let rel = conn.relational().unwrap().clone();
    let job = Job::new("n112", std::sync::Arc::new(AlsoAnswer));
    let hook = FileHook::new(&env.state, env.state.saved(&cfg.id).await.unwrap(), rel.clone(), None, Choice::Auto, "n112_u3.sql".into(), Some(job.clone()), true, false);
    let req: SqlFileRequest = serde_json::from_value(serde_json::json!({ "path": file.to_string_lossy() })).unwrap();
    let out = run_hooked(rel, cfg.kind, &req, &job, Some(&hook)).await.unwrap();
    let _ = conn.base().close().await;
    assert_eq!(out.skipped, 1, "{:?}", out.notes);
    let notes = out.notes.join("\n");
    assert!(notes.contains("第 1 条语句：public.n112_u3log 超过改之前备份的上限（") && notes.contains("这条语句跳过了"), "says what happened: {notes}");
    assert!(!notes.contains("只问这一次") && !notes.contains("怎么办"), "not the question: {notes}");
    assert_eq!(tab.rows("SELECT v FROM n112_u3 ORDER BY id").await, s(&[&["a"], &["b"], &["c"]]), "statement 1 skipped, 2 ran");
    tab.ok("DROP TABLE IF EXISTS n112_u3, n112_u3log").await;
    tab.ok("DROP FUNCTION IF EXISTS n112_u3trg()").await;
}

// ---- The repair meets an ALTER a killed run left running ---------------------------------

fn root_cfg() -> Option<(db_client_lib::store::config::ConnectionConfig, Option<String>, String)> {
    let (mut cfg, _) = mysql_from_env()?;
    let root = std::env::var("TEST_MYSQL_ROOT_URL").ok().filter(|u| !u.is_empty())?;
    let (base, _) = root.split_once('?').unwrap_or((&root, ""));
    let opts = mysql_async::Opts::from_url(base).ok()?;
    cfg.user = opts.user().map(str::to_owned);
    cfg.database = Some("dbclient".into());
    Some((cfg, opts.pass().map(str::to_owned), base.to_owned()))
}

/// The child process of the crash tests: restores, and kills itself (`kill_now`, like `kill -9`) at the
/// swap point named in `DBC_U4_AT`.
#[tokio::test]
async fn child_restore() {
    let Some(dir) = std::env::var_os("DBC_U4_DIR") else { return };
    let at = std::env::var("DBC_U4_AT").unwrap();
    let env = Env::at(std::path::PathBuf::from(dir));
    let id = std::fs::read_to_string(env.dir.join("conn_id")).unwrap();
    let entry = std::fs::read_to_string(env.dir.join("entry_id")).unwrap();
    if let Ok(pw) = std::env::var("DBC_U4_PW") {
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

/// A MySQL swap killed at `at` (the old table still there).
/// Returns the old table's name.
async fn swap_killed(env: &Env, id: &str, pw: &Option<String>, at: &str, trigger: bool) -> String {
    let tab = env.tab(id).await;
    let dbc_old = "SELECT TABLE_NAME FROM information_schema.TABLES WHERE TABLE_SCHEMA = 'dbclient' AND TABLE_NAME LIKE '\\_\\_dbc\\_old\\_%'";
    let before = tab.rows(dbc_old).await;
    for s in [
        "DROP TABLE IF EXISTS n112_u4c",
        "DROP TABLE IF EXISTS n112_u4p",
        "CREATE TABLE n112_u4p (id int PRIMARY KEY, v varchar(10), updated_at datetime(6))",
        "INSERT INTO n112_u4p (id, v, updated_at) VALUES (1, 'a', '2020-01-01'), (2, 'b', '2020-01-01')",
        "CREATE TABLE n112_u4c (id int PRIMARY KEY, pid int, CONSTRAINT n112_u4c_fk FOREIGN KEY (pid) REFERENCES n112_u4p (id) ON DELETE CASCADE)",
        "INSERT INTO n112_u4c VALUES (1, 1), (2, 2)",
    ] {
        tab.ok(s).await;
    }
    if trigger {
        tab.ok("CREATE TRIGGER n112_u4p_upd BEFORE UPDATE ON n112_u4p FOR EACH ROW SET NEW.updated_at = NOW(6)").await;
    }
    tab.run_backup("UPDATE n112_u4p SET v = 'x'", Choice::Auto).await.unwrap();
    let e = env.last(id);
    // The structure changes since, so the restore swaps the table.
    tab.ok("ALTER TABLE n112_u4p ADD COLUMN extra int").await;
    std::fs::write(env.dir.join("conn_id"), id).unwrap();
    std::fs::write(env.dir.join("entry_id"), &e.id).unwrap();
    let mut cmd = std::process::Command::new(std::env::current_exe().unwrap());
    cmd.args(["child_restore", "--exact", "--nocapture", "--test-threads=1"]).env("DBC_U4_DIR", &env.dir).env("DBC_U4_AT", at);
    if let Some(p) = pw {
        cmd.env("DBC_U4_PW", p);
    }
    let status = cmd.stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).status().unwrap();
    assert!(!status.success() && !env.dir.join("finished").exists(), "killed at {at}: {status:?}");
    let old: Vec<Vec<String>> = tab.rows(dbc_old).await.into_iter().filter(|t| !before.contains(t)).collect();
    assert_eq!(old.len(), 1, "stopped half way: {old:?}");
    old[0][0].clone()
}

/// The tests below share their tables: one at a time.
static U4: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

const U4_FK: &str = "SELECT COALESCE(GROUP_CONCAT(REFERENCED_TABLE_NAME), '') FROM information_schema.REFERENTIAL_CONSTRAINTS WHERE CONSTRAINT_SCHEMA = 'dbclient' AND TABLE_NAME = 'n112_u4c'";

async fn u4_cleanup(tab: &Tab<'_>, old: &str) {
    tab.ok("DROP TABLE IF EXISTS n112_u4c").await;
    tab.ok(&format!("DROP TABLE IF EXISTS `{old}`")).await;
    tab.ok("DROP TABLE IF EXISTS n112_u4p").await;
}

/// The ADD CONSTRAINT a killed repair sent is still running
/// when the repair at the next start adds the same key, and gets "Duplicate foreign key
/// constraint name" (1826). The key already points at the table swapped in: that is success.
/// No problem is shown, and the old table goes. (Here the killed run's ALTER is another
/// connection's, held back by a table lock so that it finishes just before the repair's.)
#[tokio::test]
async fn duplicate_fk_name_from_a_killed_repair_counts_as_done() {
    let _one = U4.lock().await;
    use db_client_lib::backup::restore::{clean_leftovers, unfinished};
    use mysql_async::prelude::Queryable;
    let Some((cfg, pw, root_url)) = root_cfg() else {
        return skipped("duplicate_fk_name_from_a_killed_repair_counts_as_done", "needs TEST_MYSQL_URL and TEST_MYSQL_ROOT_URL");
    };
    let env = Env::new();
    let id = env.add(cfg, pw.clone()).await;
    let old = swap_killed(&env, &id, &pw, "fk_dropped", false).await;
    let tab = env.tab(&id).await;
    assert_eq!(tab.rows(U4_FK).await, [[""]], "the child's key is dropped, not added back");

    let pool = mysql_async::Pool::new(mysql_async::Opts::from_url(&root_url).unwrap());
    let mut lock = pool.get_conn().await.unwrap();
    lock.query_drop("LOCK TABLES dbclient.n112_u4c READ").await.unwrap();
    // The killed run's ADD, still on the server: waits for the lock.
    let mut killed = pool.get_conn().await.unwrap();
    let in_flight = tokio::spawn(async move {
        killed
            .query_drop("ALTER TABLE dbclient.n112_u4c ADD CONSTRAINT n112_u4c_fk FOREIGN KEY (pid) REFERENCES dbclient.n112_u4p (id) ON DELETE CASCADE")
            .await
    });
    let wait_for = |what: &'static str| {
        let pool = pool.clone();
        async move {
            let mut c = pool.get_conn().await.unwrap();
            for _ in 0..100 {
                let n: Option<i64> = c
                    .query_first(format!("SELECT COUNT(*) FROM information_schema.PROCESSLIST WHERE INFO LIKE 'ALTER TABLE {what}%'"))
                    .await
                    .unwrap();
                if n.unwrap_or(0) > 0 {
                    return;
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
            panic!("no ALTER on {what}");
        }
    };
    wait_for("dbclient.n112_u4c").await;
    // Start again: the repair queues its own ADD behind it.
    let dir = env.dir.clone();
    drop(tab);
    let env2 = Env::at(dir);
    if let Some(p) = &pw {
        env2.state.remember_password(&id, p.clone()).await;
    }
    let repair = clean_leftovers(&env2.state);
    let release = async {
        wait_for("`dbclient`.`n112_u4c`").await;
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        lock.query_drop("UNLOCK TABLES").await.unwrap();
    };
    let ((), ()) = tokio::time::timeout(std::time::Duration::from_secs(90), async { tokio::join!(repair, release) }).await.expect("the repair ends");
    in_flight.await.unwrap().expect("the in-flight ADD finished first");
    drop(lock);
    pool.disconnect().await.unwrap();

    let u = unfinished(&env2.state, &id).await;
    assert!(u.is_empty(), "no error, nothing kept: {u:?}");
    let tab = env2.tab(&id).await;
    assert_eq!(tab.rows(U4_FK).await, [["n112_u4p"]]);
    let left = tab.rows(&format!("SELECT COUNT(*) FROM information_schema.TABLES WHERE TABLE_SCHEMA = 'dbclient' AND TABLE_NAME = '{old}'")).await;
    assert_eq!(left, [["0"]], "the old table went");
    u4_cleanup(&tab, &old).await;
}

// ---- A trigger the account can't create; the notice after a repair at start --------------

const U4_TRIG: &str = "SELECT COALESCE(GROUP_CONCAT(EVENT_OBJECT_TABLE), '') FROM information_schema.TRIGGERS WHERE TRIGGER_SCHEMA = 'dbclient' AND TRIGGER_NAME = 'n112_u4p_upd'";

/// The swap killed right after the RENAME, the
/// app started again with an account that can't create triggers (binary logging on, no SUPER).
/// The problem row carries the CREATE TRIGGER statement (to create it by hand or with another
/// account), in both languages; with root, "check again" finishes it.
#[tokio::test]
async fn trigger_problem_carries_its_statement() {
    let _one = U4.lock().await;
    use db_client_lib::backup::restore::{clean_leftovers, repaired, retry_leftovers, unfinished};
    let (Some((cfg, pw, _)), Some((_, plain_pw))) = (root_cfg(), mysql_from_env()) else {
        return skipped("trigger_problem_carries_its_statement", "needs TEST_MYSQL_URL and TEST_MYSQL_ROOT_URL");
    };
    let env = Env::new();
    let id = env.add(cfg.clone(), pw.clone()).await;
    let old = swap_killed(&env, &id, &pw, "renamed", true).await;
    // Start again as the plain account.
    let env2 = Env::at(env.dir.clone());
    let mut plain = env2.state.store.get(&id).await.unwrap();
    plain.user = Some("dbclient".into());
    env2.state.store.upsert(plain).await.unwrap();
    if let Some(p) = &plain_pw {
        env2.state.remember_password(&id, p.clone()).await;
    }
    for lang in [db_client_lib::i18n::Lang::En, db_client_lib::i18n::Lang::Zh] {
        db_client_lib::i18n::set(lang);
        clean_leftovers(&env2.state).await;
        let u = unfinished(&env2.state, &id).await;
        assert_eq!(u.len(), 1, "{u:?}");
        let t = u[0].problems.iter().find(|p| p.what == "trigger").unwrap_or_else(|| panic!("a trigger problem: {u:?}"));
        assert_eq!(t.name, "n112_u4p_upd");
        let sql = t.sql.as_deref().expect("the statement goes with the problem");
        assert!(sql.contains("CREATE") && sql.contains("TRIGGER") && sql.contains("n112_u4p_upd") && sql.contains("NOW(6)"), "{sql}");
        assert!(u[0].problems.iter().any(|p| p.what == "keptOld"), "{u:?}");
        // The page reads the same.
        let view = db_client_lib::commands::backup::backup_policy_get_in(&env2.state, &id).await;
        assert_eq!(view.unfinished, u);
        assert!(view.repaired.is_empty(), "not finished: no notice");
    }
    // Root again: check again finishes it.
    let mut root = env2.state.store.get(&id).await.unwrap();
    root.user = cfg.user.clone();
    env2.state.store.upsert(root).await.unwrap();
    if let Some(p) = &pw {
        env2.state.remember_password(&id, p.clone()).await;
    }
    let left = retry_leftovers(&env2.state, &id).await.unwrap();
    assert!(left.is_empty(), "{left:?}");
    assert!(repaired(&env2.state.backups, &id).is_empty(), "check again shows its own message, not the start notice");
    let tab = env2.tab(&id).await;
    assert_eq!(tab.rows(U4_TRIG).await, [["n112_u4p"]]);
    assert_eq!(tab.rows(U4_FK).await, [["n112_u4p"]]);
    u4_cleanup(&tab, &old).await;
}

/// A swap killed right after the RENAME, finished by the clean-up at the next start: the
/// backups page gets a one-time notice naming what was put back. Closed, it doesn't come back,
/// also after another start.
#[tokio::test]
async fn repair_at_start_leaves_a_one_time_notice() {
    let _one = U4.lock().await;
    use db_client_lib::backup::restore::{clean_leftovers, dismiss_repaired, repaired, unfinished};
    let Some((cfg, pw, _)) = root_cfg() else {
        return skipped("repair_at_start_leaves_a_one_time_notice", "needs TEST_MYSQL_URL and TEST_MYSQL_ROOT_URL");
    };
    let env = Env::new();
    let id = env.add(cfg, pw.clone()).await;
    let old = swap_killed(&env, &id, &pw, "renamed", true).await;
    let env2 = Env::at(env.dir.clone());
    if let Some(p) = &pw {
        env2.state.remember_password(&id, p.clone()).await;
    }
    clean_leftovers(&env2.state).await;
    assert!(unfinished(&env2.state, &id).await.is_empty());
    let r = repaired(&env2.state.backups, &id);
    assert_eq!(r.len(), 1, "{r:?}");
    assert_eq!((r[0].database.as_str(), r[0].table.as_str()), ("dbclient", "n112_u4p"));
    assert_eq!(r[0].triggers, ["n112_u4p_upd"]);
    assert_eq!(r[0].fks, ["n112_u4c.n112_u4c_fk"]);
    assert!(r[0].at_ms > 0);
    let view = db_client_lib::commands::backup::backup_policy_get_in(&env2.state, &id).await;
    assert_eq!(view.repaired, r);
    // Seen and closed: gone, and another start adds nothing.
    dismiss_repaired(&env2.state.backups, &id).unwrap();
    assert!(repaired(&env2.state.backups, &id).is_empty());
    let env3 = Env::at(env.dir.clone());
    if let Some(p) = &pw {
        env3.state.remember_password(&id, p.clone()).await;
    }
    clean_leftovers(&env3.state).await;
    assert!(db_client_lib::commands::backup::backup_policy_get_in(&env3.state, &id).await.repaired.is_empty());
    let tab = env3.tab(&id).await;
    assert_eq!(tab.rows(U4_TRIG).await, [["n112_u4p"]]);
    assert_eq!(tab.rows(U4_FK).await, [["n112_u4p"]]);
    u4_cleanup(&tab, &old).await;
}

// ---- A BEGIN with settings isn't one plain transaction --------------------------------------

/// `BEGIN READ ONLY`, `START TRANSACTION READ ONLY`, an isolation level…: asked first as
/// before, nothing written (the app's own transaction would drop the setting). The plain
/// forms are still backed up and run (`m1_case`).
async fn f1_case(env: &Env, id: &str, begins: &[&str]) {
    let tab = env.tab(id).await;
    tab.ok("DROP TABLE IF EXISTS n112_u5").await;
    tab.ok("CREATE TABLE n112_u5 (id int PRIMARY KEY, v varchar(20))").await;
    tab.ok("INSERT INTO n112_u5 VALUES (1, 'a')").await;
    for begin in begins {
        let sql = format!("{begin}; UPDATE n112_u5 SET v = 'ro-written' WHERE id = 1; COMMIT;");
        let plan = env.plan(&tab, std::slice::from_ref(&sql)).await;
        assert!(matches!(plan[0].why, Some(Why::Transaction { .. })), "{sql}: {:?}", plan[0].why);
        let n0 = env.list(id).len();
        let err = tab.run_backup(&sql, Choice::Auto).await.unwrap_err();
        assert_eq!(err.code.as_deref(), Some("BACKUP_DECISION"), "{sql}: {err}");
        assert_eq!(env.list(id).len(), n0);
        assert_eq!(tx_status(&tab).await, TxStatus::Idle, "{sql}");
        assert_eq!(tab.rows("SELECT v FROM n112_u5").await, s(&[&["a"]]), "F1 {sql}: nothing written");
    }
    // The plain forms: backed up and run.
    for begin in ["BEGIN", "START TRANSACTION"] {
        tab.ok("UPDATE n112_u5 SET v = 'a'").await;
        let n0 = env.list(id).len();
        tab.run_backup(&format!("{begin}; UPDATE n112_u5 SET v = 'plain' WHERE id = 1; COMMIT;"), Choice::Auto).await.unwrap();
        assert_eq!(env.list(id).len(), n0 + 1, "{begin}");
        assert_eq!(tab.rows("SELECT v FROM n112_u5").await, s(&[&["plain"]]), "{begin}");
    }
    tab.ok("DROP TABLE n112_u5").await;
}

#[tokio::test]
async fn postgres_begin_with_settings_is_asked() {
    let Some((env, id)) = pg().await else {
        return skipped("postgres_begin_with_settings_is_asked", "TEST_PG_URL not set");
    };
    f1_case(
        &env,
        &id,
        &["BEGIN READ ONLY", "START TRANSACTION READ ONLY", "BEGIN ISOLATION LEVEL SERIALIZABLE", "START TRANSACTION ISOLATION LEVEL REPEATABLE READ", "BEGIN TRANSACTION DEFERRABLE"],
    )
    .await;
}

#[tokio::test]
async fn mysql_begin_with_settings_is_asked() {
    let Some((env, id)) = my().await else {
        return skipped("mysql_begin_with_settings_is_asked", "TEST_MYSQL_URL not set");
    };
    f1_case(&env, &id, &["START TRANSACTION READ ONLY", "START TRANSACTION WITH CONSISTENT SNAPSHOT", "START TRANSACTION READ WRITE"]).await;
}
