//! MariaDB's own statement heads, which change data without looking like it to a reading made
//! for MySQL: `SET STATEMENT … FOR x` runs x, `CREATE OR REPLACE TABLE t` drops t first,
//! `CREATE OR REPLACE DATABASE` drops the database, `ALTER ONLINE / IGNORE TABLE` alters it
//! (IGNORE deleting rows), `BEGIN NOT ATOMIC …` and sql_mode=ORACLE's blocks run statements,
//! `DELETE HISTORY` deletes a system-versioned table's history.
//!
//! On MariaDB each is backed up first, or asked about, like the DROP / DELETE it amounts to: in
//! a query tab and in "Run SQL File". A failed `CREATE OR REPLACE TABLE` keeps its backup and
//! says the old table may be gone, and so does one stopped half way (a query tab, "Run SQL File",
//! a scheduled script, where it comes before "stopped"); in manual-commit mode a rollback takes
//! them back. What
//! wasn't backed up or asked about before still isn't. MySQL refuses these forms with its own
//! syntax error, and no backup is made for them.
//!
//! Also on MySQL: in manual-commit mode `LOAD DATA` and `LOAD XML` open a transaction first, so
//! a rollback takes the rows they loaded back.
//!
//! Needs `TEST_MARIADB_URL` (11.8) and / or `TEST_MARIADB1011_URL` (10.11), and for MySQL
//! `TEST_MYSQL57_URL` / `TEST_MYSQL84_URL`, as root.

mod backup_common;

use std::sync::Arc;

use backup_common::*;
use db_client_lib::backup::before::{Choice, Mode};
use db_client_lib::commands::backup::FileHook;
use db_client_lib::commands::query::{cancel_in, execute_with, tx_end_in};
use db_client_lib::drivers::{AnyConnection, DbKind, RelationalConnection};
use db_client_lib::error::DbResult;
use db_client_lib::i18n::{self, Lang};
use db_client_lib::schedule::engine::{Scheduler, Start};
use db_client_lib::schedule::model::{Action, RunRecord, ScriptSource, Status, Store, Task, Trigger};
use db_client_lib::schedule::plan::Schedule;
use db_client_lib::schedule::run::{self, RunCtx};
use db_client_lib::schedule::time::LocalTz;
use db_client_lib::transfer::job::{self as jobs, Decision, Job, Question, Sink, Summary};
use db_client_lib::transfer::sqlfile::{self, SqlFileRequest};
use serde_json::{json, Value};

const SERVERS: [&str; 2] = ["TEST_MARIADB_URL", "TEST_MARIADB1011_URL"];
const MYSQL: [&str; 2] = ["TEST_MYSQL57_URL", "TEST_MYSQL84_URL"];

/// The language is set for the whole process: tests that read texts take turns.
static LANG: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// `victim` with three rows (two with the same `a`), `other` with two, nothing else.
async fn fresh(t: &Tab<'_>) {
    for sql in [
        "DROP TABLE IF EXISTS child",
        "DROP TABLE IF EXISTS victim",
        "DROP TABLE IF EXISTS other",
        "DROP TABLE IF EXISTS h",
        "DROP TABLE IF EXISTS history",
        "CREATE TABLE victim (id INT PRIMARY KEY, a INT, b VARCHAR(10))",
        "INSERT INTO victim VALUES (1, 1, 'x'), (2, 1, 'y'), (3, 2, 'z')",
        "CREATE TABLE other (id INT)",
        "INSERT INTO other VALUES (1), (2)",
    ] {
        t.ok(sql).await;
    }
}

async fn victim(t: &Tab<'_>) -> Vec<Vec<String>> {
    t.rows("SELECT * FROM victim ORDER BY id").await
}

const ROWS: [[&str; 3]; 3] = [["1", "1", "x"], ["2", "1", "y"], ["3", "2", "z"]];

#[derive(Clone)]
enum Expect {
    /// Runs after a backup holding this table with this many rows; nothing asked.
    Backed(&'static str, u64),
    /// Asked first, saying this; nothing runs until answered.
    Asks(Value),
    /// No backup and no question.
    Quiet,
}
use Expect::*;

fn program(keyword: &str) -> Expect {
    Asks(json!({ "why": "program", "keyword": keyword }))
}

/// The forms of a query tab (`setup` run on its session first).
fn tab_forms() -> Vec<(&'static [&'static str], &'static str, Expect)> {
    let oracle: &'static [&'static str] = &["SET sql_mode = 'ORACLE'"];
    vec![
        (&[], "SET STATEMENT max_statement_time=60 FOR DELETE FROM victim", Backed("victim", 3)),
        (&[], "SET STATEMENT max_statement_time=60, sql_mode='' FOR TRUNCATE victim", Backed("victim", 3)),
        (&[], "SET STATEMENT max_statement_time=60 FOR DROP TABLE victim", Backed("victim", 3)),
        (&[], "SET STATEMENT max_statement_time=60 FOR ANALYZE DELETE FROM victim", Backed("victim", 3)),
        (&[], "SET STATEMENT max_statement_time=60 FOR SET STATEMENT sql_mode='' FOR DELETE FROM victim", Backed("victim", 3)),
        (&[], "SET STATEMENT max_statement_time=60 FOR BEGIN NOT ATOMIC DELETE FROM victim; END", program("begin not atomic")),
        (&[], "SET STATEMENT max_statement_time=60 FOR EXPLAIN DELETE FROM victim", Quiet),
        (&[], "CREATE OR REPLACE TABLE victim (id INT PRIMARY KEY)", Backed("victim", 3)),
        (&[], "CREATE OR REPLACE TABLE victim AS SELECT 1 AS id", Backed("victim", 3)),
        (&[], "CREATE OR REPLACE TABLE victim LIKE other", Backed("victim", 3)),
        (&[], "ALTER ONLINE TABLE victim DROP COLUMN b", Backed("victim", 3)),
        (&[], "ALTER ONLINE IGNORE TABLE victim DROP COLUMN b", Backed("victim", 3)),
        (&[], "ALTER IGNORE TABLE victim ADD UNIQUE (a)", Backed("victim", 3)),
        (&[], "BEGIN NOT ATOMIC DELETE FROM victim; END", program("begin not atomic")),
        (oracle, "BEGIN DELETE FROM victim; END", program("begin … end")),
        (oracle, "DECLARE x INT := 1; BEGIN DELETE FROM victim; END", program("begin … end")),
        (oracle, "DECLARE BEGIN DELETE FROM victim; END", program("declare … begin")),
    ]
}

/// Runs `sql` in a new query tab with backups before changes on, `victim` fresh.
async fn in_tab(env: &Env, id: &str, setup: &[&str], sql: &str, expect: &Expect) {
    let t = env.tab(id).await;
    fresh(&t).await;
    for s in setup {
        t.ok(s).await;
    }
    let before = env.list(id).len();
    let r = t.run_backup(sql, Choice::Auto).await;
    match expect {
        Backed(table, rows) => {
            r.unwrap_or_else(|e| panic!("{sql}: {e} {:?} {:?}", e.code, e.data));
            let list = env.list(id);
            assert_eq!(list.len(), before + 1, "{sql}: one backup");
            let e = list.last().unwrap();
            assert!(e.tables.iter().any(|x| x.name == *table && x.rows == *rows), "{sql}: {:?}", e.tables);
        }
        Asks(why) => {
            let e = r.unwrap_err();
            assert_eq!(e.code.as_deref(), Some("BACKUP_DECISION"), "{sql}: {e:?}");
            assert_eq!(e.data.as_ref().unwrap()["backupPlan"]["why"], *why, "{sql}");
            assert_eq!(env.list(id).len(), before, "{sql}: no backup");
            t.ok("SET sql_mode = DEFAULT").await;
            assert_eq!(victim(&t).await, ROWS, "{sql}: didn't run");
        }
        Quiet => {
            r.unwrap_or_else(|e| panic!("{sql}: {e} {:?} {:?}", e.code, e.data));
            assert_eq!(env.list(id).len(), before, "{sql}: no backup");
            assert_eq!(env.plan(&t, &[sql.to_owned()]).await[0].mode, Mode::None, "{sql}");
        }
    }
}

struct Asked(std::sync::Mutex<Vec<(Option<String>, Value)>>, Decision);

impl Sink for Asked {
    fn progress(&self, _: &db_client_lib::transfer::job::Progress) {}
    fn ask(&self, q: Question, answer: tokio::sync::oneshot::Sender<Decision>) {
        let mut data = q.error.data.as_deref().cloned().unwrap_or_else(|| json!({}));
        if let (Some(m), Some(h)) = (data.as_object_mut(), &q.error.hint) {
            m.insert("hint".into(), h.clone().into());
        }
        self.0.lock().unwrap().push((q.error.code.clone(), data));
        let _ = answer.send(self.1);
    }
}

async fn open(env: &Env, id: &str, db: &str) -> Arc<dyn RelationalConnection> {
    match env.state.open_dedicated(id, Some(db)).await.unwrap() {
        AnyConnection::Relational(c) => c,
        _ => panic!("not relational"),
    }
}

/// "Run SQL File" as the app runs it, giving `answer` when asked: the summary and each
/// question's code and data.
async fn load_answering(env: &Env, id: &str, db: &str, text: &str, answer: Decision) -> (DbResult<Summary>, Vec<(Option<String>, Value)>) {
    let file = env.dir.join(format!("{}.sql", short()));
    std::fs::write(&file, text).unwrap();
    let rel = open(env, id, db).await;
    let asked = Arc::new(Asked(Default::default(), answer));
    let job = Job::new("heads", asked.clone());
    let hook = FileHook::new(&env.state, env.state.saved(id).await.unwrap(), rel.clone(), Some(db.to_owned()), Choice::Auto, "heads.sql".into(), Some(job.clone()), true, false);
    let req = SqlFileRequest { path: file.display().to_string(), encoding: None, skip_errors: false, ask_encoding: false };
    let r = sqlfile::run_hooked(rel.clone(), DbKind::Mysql, &req, &job, Some(&hook)).await;
    drop(hook);
    let _ = rel.close().await;
    let asked = asked.0.lock().unwrap().clone();
    (r, asked)
}

/// Returns once a statement starting with `head` runs in this database, as another session (`t`)
/// sees it: "Stop" pressed then lands in that statement.
async fn running(t: &Tab<'_>, head: &str) {
    let sql = format!("SELECT count(*) FROM information_schema.PROCESSLIST WHERE DB = DATABASE() AND ID <> CONNECTION_ID() AND INFO LIKE '{head}%'");
    for _ in 0..1000 {
        if t.rows(&sql).await == [["1"]] {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    panic!("{head}… never ran");
}

/// "Run SQL File" stopped once `when` is ready ("Stop" in the panel).
async fn load_stopped(env: &Env, id: &str, db: &str, text: &str, when: impl std::future::Future<Output = ()>) -> DbResult<Summary> {
    let file = env.dir.join(format!("{}.sql", short()));
    std::fs::write(&file, text).unwrap();
    let rel = open(env, id, db).await;
    let asked = Arc::new(Asked(Default::default(), Decision::Abort));
    let job = Job::new("heads", asked.clone());
    let hook = FileHook::new(&env.state, env.state.saved(id).await.unwrap(), rel.clone(), Some(db.to_owned()), Choice::Auto, "heads.sql".into(), Some(job.clone()), true, false);
    let req = SqlFileRequest { path: file.display().to_string(), encoding: None, skip_errors: false, ask_encoding: false };
    let stop = async {
        when.await;
        job.cancel();
    };
    let (r, ()) = tokio::join!(sqlfile::run_hooked(rel.clone(), DbKind::Mysql, &req, &job, Some(&hook)), stop);
    drop(hook);
    let _ = rel.close().await;
    assert!(asked.0.lock().unwrap().is_empty(), "nothing asked: {:?}", asked.0.lock().unwrap());
    r
}

/// A scheduled task runs without anyone to type the password: saved, before any tab is opened
/// (a tab opened before would find the connection's settings changed).
async fn schedulable(env: &Env, id: &str) {
    let (cfg, creds) = env.state.saved(id).await.unwrap();
    if let Some(pw) = &creds.password {
        env.state.secrets.set_password(id, pw).unwrap();
    }
    env.state.store.upsert(db_client_lib::store::config::ConnectionConfig { save_password: true, ..cfg }).await.unwrap();
}

/// A scheduled "run a SQL script" task run as the scheduler runs it (nobody to ask: a failure
/// stops it), stopped once `stop` is ready when given, and the record the scheduler keeps of the
/// run.
async fn script_task(env: &Env, id: &str, text: &str, stop: Option<impl std::future::Future<Output = ()>>) -> (DbResult<run::Outcome>, RunRecord) {
    let script = env.dir.join(format!("{}.sql", short()));
    std::fs::write(&script, text).unwrap();
    let task = Task {
        id: "heads".into(),
        name: "nightly script".into(),
        enabled: true,
        conn_id: id.into(),
        action: Action::Script {
            database: None,
            source: ScriptSource::File { path: script.display().to_string() },
            continue_on_error: false,
            confirmed_hash: None,
            dangers: vec![],
            danger_items: vec![],
            require_backup: false,
        },
        schedule: Schedule::Daily { hour: 3, minute: 0 },
        output: None,
        created_at: 0,
        updated_at: 0,
    };
    let tz = LocalTz::current();
    let job = Job::quiet();
    let ctx = RunCtx { task: &task, outputs: &[], started: 1_753_000_000_000, tz: &tz, job: job.clone(), temp_dir: env.dir.join("tmp") };
    let stopping = async {
        if let Some(when) = stop {
            when.await;
            job.cancel();
        }
    };
    let (r, ()) = tokio::join!(run::execute(&env.state, &ctx), stopping);
    let sched = Scheduler::new(Store::new(&env.dir.join(format!("sched_{}", short()))));
    let start = Start { task_id: task.id.clone(), trigger: Trigger::Manual, scheduled_for: None };
    let rec = sched.finish(&task, start, 1_753_000_000_000, std::time::Duration::from_secs(1), &job, r.clone());
    (r, rec)
}

/// The forms of a SQL file (blocks between DELIMITER lines, as a file needs them).
fn file_forms() -> Vec<(&'static str, Expect)> {
    vec![
        ("SET STATEMENT max_statement_time=60 FOR DELETE FROM victim;\n", Backed("victim", 3)),
        ("SET STATEMENT max_statement_time=60, sql_mode='' FOR TRUNCATE victim;\n", Backed("victim", 3)),
        ("SET STATEMENT max_statement_time=60 FOR DROP TABLE victim;\n", Backed("victim", 3)),
        ("SET STATEMENT max_statement_time=60 FOR ANALYZE DELETE FROM victim;\n", Backed("victim", 3)),
        ("SET STATEMENT max_statement_time=60 FOR SET STATEMENT sql_mode='' FOR DELETE FROM victim;\n", Backed("victim", 3)),
        ("DELIMITER //\nSET STATEMENT max_statement_time=60 FOR BEGIN NOT ATOMIC DELETE FROM victim; END//\nDELIMITER ;\n", program("begin not atomic")),
        ("SET STATEMENT max_statement_time=60 FOR EXPLAIN DELETE FROM victim;\n", Quiet),
        ("CREATE OR REPLACE TABLE victim (id INT PRIMARY KEY);\n", Backed("victim", 3)),
        ("CREATE OR REPLACE TABLE victim AS SELECT 1 AS id;\n", Backed("victim", 3)),
        ("CREATE OR REPLACE TABLE victim LIKE other;\n", Backed("victim", 3)),
        ("ALTER ONLINE TABLE victim DROP COLUMN b;\n", Backed("victim", 3)),
        ("ALTER ONLINE IGNORE TABLE victim DROP COLUMN b;\n", Backed("victim", 3)),
        ("ALTER IGNORE TABLE victim ADD UNIQUE (a);\n", Backed("victim", 3)),
        ("DELIMITER //\nBEGIN NOT ATOMIC DELETE FROM victim; END//\nDELIMITER ;\n", program("begin not atomic")),
        ("SET sql_mode = 'ORACLE';\nDELIMITER //\nBEGIN DELETE FROM victim; END//\nDELIMITER ;\n", program("begin … end")),
        ("SET sql_mode = 'ORACLE';\nDELIMITER //\nDECLARE x INT := 1; BEGIN DELETE FROM victim; END//\nDELIMITER ;\n", program("begin … end")),
        ("SET sql_mode = 'ORACLE';\nDELIMITER //\nDECLARE BEGIN DELETE FROM victim; END//\nDELIMITER ;\n", program("declare … begin")),
    ]
}

async fn in_file(env: &Env, id: &str, db: &str, text: &str, expect: &Expect) {
    let t = env.tab(id).await;
    fresh(&t).await;
    let before = env.list(id).len();
    let (r, asked) = load_answering(env, id, db, text, Decision::Skip).await;
    let s = r.unwrap_or_else(|e| panic!("{text}: {e} {:?}", e.data));
    match expect {
        Backed(table, rows) => {
            assert!(asked.is_empty(), "{text}: {asked:?}");
            assert_eq!(s.skipped, 0, "{text}");
            let list = env.list(id);
            assert_eq!(list.len(), before + 1, "{text}: one backup");
            let e = list.last().unwrap();
            assert!(e.tables.iter().any(|x| x.name == *table && x.rows == *rows), "{text}: {:?}", e.tables);
        }
        Asks(why) => {
            assert_eq!(asked.len(), 1, "{text}: {asked:?}");
            assert_eq!(asked[0].0.as_deref(), Some("BACKUP_DECISION"), "{text}");
            assert_eq!(asked[0].1["backupPlan"]["why"], *why, "{text}");
            assert_eq!(s.skipped, 1, "{text}");
            assert_eq!(env.list(id).len(), before, "{text}: no backup");
            assert_eq!(victim(&t).await, ROWS, "{text}: didn't run");
        }
        Quiet => {
            assert!(asked.is_empty(), "{text}: {asked:?}");
            assert_eq!(env.list(id).len(), before, "{text}: no backup");
            assert_eq!(victim(&t).await, ROWS, "{text}");
        }
    }
}

/// `CREATE OR REPLACE DATABASE / SCHEMA`: backed up first like `DROP DATABASE`.
async fn replacing_a_database(env: &Env, id: &str, db: &str) {
    let t = env.tab(id).await;
    for (n, form) in [(1, "DATABASE"), (2, "SCHEMA")] {
        let p = format!("{db}_r{n}");
        for sql in [format!("CREATE DATABASE `{p}`"), format!("CREATE TABLE `{p}`.pt (id INT PRIMARY KEY)"), format!("INSERT INTO `{p}`.pt VALUES (1), (2)")] {
            t.ok(&sql).await;
        }
        let sql = format!("CREATE OR REPLACE {form} `{p}`");
        let before = env.list(id).len();
        let r = t.run_backup(&sql, Choice::Auto).await;
        let left = t.rows(&format!("SELECT count(*) FROM information_schema.TABLES WHERE TABLE_SCHEMA = '{p}'")).await;
        t.ok(&format!("DROP DATABASE IF EXISTS `{p}`")).await;
        r.unwrap_or_else(|e| panic!("{sql}: {e} {:?}", e.data));
        assert_eq!(left, [["0"]], "{sql}: emptied");
        let list = env.list(id);
        assert_eq!(list.len(), before + 1, "{sql}");
        let tables: Vec<(&str, u64)> = list.last().unwrap().tables.iter().map(|t| (t.name.as_str(), t.rows)).collect();
        assert_eq!(tables, [("pt", 2)], "{sql}");
    }
    // Holding a system-versioned table and a sequence, which no backup holds: both forms ask as
    // DROP DATABASE does, naming them, and nothing runs; "run anyway" backs up the rest first.
    let p = format!("{db}_r3");
    for sql in [
        format!("CREATE DATABASE `{p}`"),
        format!("CREATE TABLE `{p}`.hv (id INT PRIMARY KEY) WITH SYSTEM VERSIONING"),
        format!("CREATE SEQUENCE `{p}`.hs"),
        format!("CREATE TABLE `{p}`.pt (id INT PRIMARY KEY)"),
        format!("INSERT INTO `{p}`.pt VALUES (1), (2)"),
    ] {
        t.ok(&sql).await;
    }
    let count = format!("SELECT count(*) FROM information_schema.TABLES WHERE TABLE_SCHEMA = '{p}'");
    let before = env.list(id).len();
    let mut asked = Vec::new();
    for sql in [format!("CREATE OR REPLACE DATABASE `{p}`"), format!("SET STATEMENT max_statement_time=60 FOR DROP DATABASE `{p}`")] {
        let e = t.run_backup(&sql, Choice::Auto).await.err();
        asked.push((sql, e, t.rows(&count).await));
    }
    let replaced = t.run_backup(&format!("CREATE OR REPLACE DATABASE `{p}`"), Choice::AcceptLost).await;
    let left = t.rows(&count).await;
    t.ok(&format!("DROP DATABASE IF EXISTS `{p}`")).await;
    for (sql, e, tables) in asked {
        let e = e.unwrap_or_else(|| panic!("{sql}: ran without a question"));
        assert_eq!(e.code.as_deref(), Some("BACKUP_DECISION"), "{sql}: {e:?}");
        let lost = &e.data.as_ref().unwrap()["backupPlan"]["notBackedUp"];
        assert_eq!(lost, &serde_json::json!([{ "what": "systemVersioned", "names": [format!("{p}.hv")] }, { "what": "sequence", "names": [format!("{p}.hs")] }]), "{sql}");
        assert_eq!(tables, [["3"]], "{sql}: nothing ran");
    }
    replaced.unwrap_or_else(|e| panic!("run anyway: {e} {:?}", e.data));
    assert_eq!(left, [["0"]], "emptied");
    let list = env.list(id);
    assert_eq!(list.len(), before + 1);
    let tables: Vec<(&str, u64)> = list.last().unwrap().tables.iter().map(|t| (t.name.as_str(), t.rows)).collect();
    assert_eq!(tables, [("pt", 2)]);
}

/// `DELETE HISTORY FROM h`: asked about, saying the history isn't backed up; a table named
/// `history` is nothing to it.
async fn deleting_history(env: &Env, id: &str, db: &str) {
    let t = env.tab(id).await;
    fresh(&t).await;
    for sql in ["CREATE TABLE h (id INT PRIMARY KEY, v INT) WITH SYSTEM VERSIONING", "INSERT INTO h VALUES (1, 1)", "UPDATE h SET v = 2", "CREATE TABLE history (id INT)", "INSERT INTO history VALUES (1)"] {
        t.ok(sql).await;
    }
    let all = t.rows("SELECT count(*) FROM h FOR SYSTEM_TIME ALL").await;
    assert_eq!(all, [["2"]]);
    let why = json!({ "why": "history", "table": "h" });
    let before = env.list(id).len();
    let e = t.run_backup("DELETE HISTORY FROM h", Choice::Auto).await.unwrap_err();
    assert_eq!(e.code.as_deref(), Some("BACKUP_DECISION"), "{e:?}");
    assert_eq!(e.data.as_ref().unwrap()["backupPlan"]["why"], why);
    let (r, asked) = load_answering(env, id, db, "DELETE HISTORY FROM h;\n", Decision::Skip).await;
    r.unwrap();
    assert_eq!(asked.len(), 1, "{asked:?}");
    assert_eq!(asked[0].1["backupPlan"]["why"], why);
    assert_eq!(env.list(id).len(), before, "nothing backed up, the table named history least of all");
    assert_eq!(t.rows("SELECT count(*) FROM h FOR SYSTEM_TIME ALL").await, all, "the history stays");
    // Said in words.
    let _lang = LANG.lock().await;
    i18n::set(Lang::Zh);
    let o = script_says(env, id, db, "DELETE HISTORY FROM h;\n").await;
    assert!(o.iter().any(|n| n.contains("它会删掉 h 的历史行，历史没有备份，删了找不回来")), "{o:?}");
}

/// A scheduled script run going on without a backup: its notes.
async fn script_says(env: &Env, id: &str, db: &str, text: &str) -> Vec<String> {
    let rel = open(env, id, db).await;
    let file = env.dir.join(format!("{}.sql", short()));
    std::fs::write(&file, text).unwrap();
    let job = Job::quiet();
    let hook = FileHook::new(&env.state, env.state.saved(id).await.unwrap(), rel.clone(), Some(db.to_owned()), Choice::Auto, "nightly.sql".into(), None, false, false);
    let req = SqlFileRequest { path: file.display().to_string(), encoding: None, skip_errors: false, ask_encoding: false };
    let r = sqlfile::run_hooked(rel.clone(), DbKind::Mysql, &req, &job, Some(&hook)).await;
    let notes = db_client_lib::transfer::sqlfile::Hook::notes(&hook);
    drop(hook);
    let _ = rel.close().await;
    r.unwrap();
    notes
}

async fn columns(t: &Tab<'_>) -> Vec<Vec<String>> {
    t.rows("SELECT COLUMN_NAME FROM information_schema.COLUMNS WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = 'victim' ORDER BY ORDINAL_POSITION").await
}

/// `CREATE OR REPLACE TABLE` run to the end, undone from its backup: the old structure and rows
/// back, as for `DROP TABLE IF EXISTS t; CREATE TABLE t (…)`.
async fn replaced_and_undone(env: &Env, id: &str) {
    let t = env.tab(id).await;
    for sql in ["CREATE OR REPLACE TABLE victim (id INT PRIMARY KEY)", "CREATE OR REPLACE TABLE victim AS SELECT 7 AS id", "DROP TABLE IF EXISTS victim; CREATE TABLE victim (id INT PRIMARY KEY)"] {
        fresh(&t).await;
        let old = columns(&t).await;
        t.run_backup(sql, Choice::Auto).await.unwrap_or_else(|e| panic!("{sql}: {e}"));
        assert_ne!(columns(&t).await, old, "{sql}: replaced");
        let e = env.last(id);
        // As restoring is offered for it: the rows made since go too.
        env.restore(&db_client_lib::backup::restore::Request { delete_new_rows: true, ..env.request(id, &e) }).await;
        assert_eq!(columns(&t).await, old, "{sql}: the old structure back");
        assert_eq!(victim(&t).await, ROWS, "{sql}: and its rows");
    }
    // A table that isn't there: nothing to back up, nothing asked.
    t.ok("DROP TABLE IF EXISTS newt").await;
    let before = env.list(id).len();
    let p = env.plan(&t, &["CREATE OR REPLACE TABLE newt (id INT)".to_owned()]).await;
    assert_eq!(p[0].mode, Mode::None);
    t.run_backup("CREATE OR REPLACE TABLE newt (id INT)", Choice::Auto).await.unwrap();
    assert_eq!(env.list(id).len(), before);
    // The same in a script that makes it first.
    t.ok("DROP TABLE newt").await;
    let p = env.plan(&t, &["CREATE TABLE newt (id INT); CREATE OR REPLACE TABLE newt (id INT, v INT)".to_owned()]).await;
    assert_eq!(p[0].mode, Mode::None);
}

/// A failed `CREATE OR REPLACE TABLE`: where the old table is gone by then, the backup is kept,
/// the error says so, and the backup restores it. Where the server refused it before dropping,
/// the old table is there as it was; a syntax error isn't said to have dropped anything.
async fn replacing_fails(env: &Env, id: &str, db: &str) {
    let _lang = LANG.lock().await;
    i18n::set(Lang::Zh);
    let gone = "原来的表可能已经没了";
    schedulable(env, id).await;
    let t = env.tab(id).await;
    for (sql, code) in [
        ("CREATE OR REPLACE TABLE victim AS SELECT (SELECT id FROM other) AS id", "1242"),
        ("CREATE OR REPLACE TABLE victim (id INT PRIMARY KEY, a INT, a INT)", "1060"),
        ("CREATE OR REPLACE TABLE victim (id INT PRIMARY KEY) AS SELECT 1 AS id UNION ALL SELECT 1", "1062"),
    ] {
        fresh(&t).await;
        let before = env.list(id).len();
        let e = t.run_backup(sql, Choice::Auto).await.unwrap_err();
        assert!(e.code.as_deref().is_some_and(|c| c.starts_with(code)), "{sql}: {e:?}");
        assert!(e.hint.as_deref().is_some_and(|h| h.contains(gone) && h.contains("victim")), "{sql}: {e:?}");
        let list = env.list(id);
        assert_eq!(list.len(), before + 1, "{sql}: the backup kept");
        let entry = list.last().unwrap();
        assert!(entry.outcome.is_none(), "{sql}: {:?}", entry.outcome);
        let exists = t.rows("SELECT count(*) FROM information_schema.TABLES WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = 'victim'").await;
        assert_eq!(exists, [["0"]], "{sql}: the old table went");
        env.restore(&env.request(id, entry)).await;
        assert_eq!(victim(&t).await, ROWS, "{sql}: restored from the backup");
    }
    // The same in a SQL file: the failure asked about says it.
    fresh(&t).await;
    let (r, asked) = load_answering(env, id, db, "CREATE OR REPLACE TABLE victim AS SELECT (SELECT id FROM other) AS id;\n", Decision::Skip).await;
    r.unwrap();
    assert_eq!(asked.len(), 1, "{asked:?}");
    assert!(asked[0].0.as_deref().is_some_and(|c| c.starts_with("1242")), "{asked:?}");
    assert!(asked[0].1["hint"].as_str().is_some_and(|h| h.contains(gone)), "{asked:?}");
    // "Stop" chosen in that question, and a scheduled script (nobody to ask, so it stops): the
    // old table may be gone, said first, then that it stopped.
    let failing = "CREATE OR REPLACE TABLE victim AS SELECT (SELECT id FROM other) AS id;\n";
    let stopped = "已停止，前面没有执行过别的语句。";
    fresh(&t).await;
    let (r, asked) = load_answering(env, id, db, failing, Decision::Abort).await;
    assert_eq!(asked.len(), 1, "{asked:?}");
    let e = r.unwrap_err();
    let hint = e.hint.clone().unwrap_or_default();
    assert!(hint.contains(gone) && hint.contains("victim") && hint.ends_with(stopped) && !hint.starts_with(stopped), "{e:?}");
    fresh(&t).await;
    let (r, rec) = script_task(env, id, failing, None::<std::future::Ready<()>>).await;
    let e = r.unwrap_err();
    let hint = e.hint.clone().unwrap_or_default();
    assert!(hint.contains(gone) && hint.contains("victim") && hint.ends_with(stopped) && !hint.starts_with(stopped), "{e:?}");
    assert_eq!(rec.status, Status::Failed);
    assert_eq!(rec.error.as_ref().and_then(|e| e.hint.as_deref()), Some(hint.as_str()), "the run record says it");
    env.restore(&env.request(id, &env.last(id))).await;
    assert_eq!(victim(&t).await, ROWS, "restored from the backup");
    // Refused before the old table was dropped: still there.
    t.ok("DROP TABLE IF EXISTS child").await;
    for (setup, sql, code) in [
        (None, "CREATE OR REPLACE TABLE victim (id INT PRIMARY KEY,)", "1064"),
        (None, "CREATE OR REPLACE TABLE victim AS SELECT nosuch FROM other", "1054"),
        (None, "CREATE OR REPLACE TABLE victim LIKE nosuch", "1146"),
        (Some("CREATE TABLE child (id INT PRIMARY KEY, v INT, FOREIGN KEY (v) REFERENCES victim (id))"), "CREATE OR REPLACE TABLE victim (id INT PRIMARY KEY)", "1451"),
    ] {
        fresh(&t).await;
        if let Some(s) = setup {
            t.ok(s).await;
        }
        let e = t.run_backup(sql, Choice::Auto).await.unwrap_err();
        assert!(e.code.as_deref().is_some_and(|c| c.starts_with(code)), "{sql}: {e:?}");
        if code == "1064" {
            assert!(e.hint.as_deref().is_none_or(|h| !h.contains(gone)), "{sql}: {e:?}");
        }
        assert_eq!(victim(&t).await, ROWS, "{sql}: the old table as it was");
        t.ok("DROP TABLE IF EXISTS child").await;
    }
}

/// A long `CREATE OR REPLACE TABLE … AS SELECT` stopped half way: MariaDB drops the old table
/// before it reads the rows. In a query tab, in "Run SQL File" and in a scheduled script, "Stop"
/// says the old table may be gone and that its backup is kept (and, for a file, what the
/// backups did by then), and the backup restores it. A statement that replaced no table says
/// only that it stopped.
async fn replacing_stopped(env: &Env, id: &str, db: &str) {
    let _lang = LANG.lock().await;
    i18n::set(Lang::Zh);
    let gone = "原来的表可能已经没了";
    schedulable(env, id).await;
    let t = env.tab(id).await;
    let watch = env.tab(id).await;
    let slow = "CREATE OR REPLACE TABLE victim AS SELECT id, v, SLEEP(0.002) AS z FROM src";
    let reading = || running(&watch, "CREATE OR REPLACE TABLE victim AS SELECT");
    let ready = async || {
        fresh(&t).await;
        t.ok("CREATE OR REPLACE TABLE src (id INT PRIMARY KEY, v INT)").await;
        t.ok("INSERT INTO src SELECT seq, seq FROM seq_1_to_600").await;
        env.list(id).len()
    };
    let check = async |how: &str, e: &db_client_lib::error::DbError, before: usize| {
        assert!(e.hint.as_deref().is_some_and(|h| h.contains(gone) && h.contains("victim")), "{how}: {e:?}");
        let list = env.list(id);
        assert_eq!(list.len(), before + 1, "{how}: the backup kept");
        let left = t.rows("SELECT count(*) FROM information_schema.TABLES WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = 'victim'").await;
        println!("{how}: stopped with {:?}; the old table left: {left:?}", e.code);
        env.restore(&env.request(id, list.last().unwrap())).await;
        assert_eq!(victim(&t).await, ROWS, "{how}: restored from the backup");
    };

    // A query tab.
    let before = ready().await;
    let stop = async {
        reading().await;
        cancel_in(&env.state, &t.sid).await.unwrap();
    };
    let (r, ()) = tokio::join!(t.run_backup(slow, Choice::Auto), stop);
    check("query tab", &r.unwrap_err(), before).await;

    // "Run SQL File": the stop carries the hint and the notes on the backups.
    let before = ready().await;
    let e = load_stopped(env, id, db, &format!("{slow};\n"), reading()).await.unwrap_err();
    assert!(jobs::is_cancel(&e), "{e:?}");
    let notes = jobs::stop_notes(&e);
    assert!(notes.iter().any(|n| n.contains("victim")), "{notes:?}");
    check("SQL file", &e, before).await;

    // A scheduled script: the run is recorded as stopped, with the same in its notes.
    let before = ready().await;
    let (r, rec) = script_task(env, id, &format!("{slow};\n"), Some(reading())).await;
    let e = r.unwrap_err();
    assert_eq!(rec.status, Status::Cancelled);
    assert!(rec.error.is_none(), "{rec:?}");
    assert!(rec.notes.first().is_some_and(|n| n.contains(gone)) && rec.notes.iter().skip(1).any(|n| n.contains("victim")), "{:?}", rec.notes);
    check("scheduled script", &e, before).await;

    // Replacing nothing: only that it stopped, as before.
    ready().await;
    let e = load_stopped(env, id, db, "SELECT id, SLEEP(0.002) FROM src;\n", running(&watch, "SELECT id, SLEEP")).await.unwrap_err();
    assert!(jobs::is_cancel(&e) && e.hint.is_none() && jobs::stop_notes(&e).is_empty(), "{e:?}");
    t.ok("DROP TABLE src").await;

    // "Stop" at the question about a backup too big: nothing more is asked (a second question,
    // about the statement failing with "stopped", used to flash up), nothing runs.
    t.ok("CREATE TABLE big (id INT PRIMARY KEY, pad CHAR(255))").await;
    t.ok("INSERT INTO big SELECT seq, REPEAT('x', 255) FROM seq_1_to_20000").await;
    t.ok("ANALYZE TABLE big").await;
    env.set_limit_before(1);
    let (r, asked) = load_answering(env, id, db, "DELETE FROM big;\n", Decision::Abort).await;
    assert!(r.as_ref().is_err_and(jobs::is_cancel), "{r:?}");
    assert_eq!(asked.len(), 1, "{asked:?}");
    assert_ne!(asked[0].0.as_deref(), Some("CANCELLED"), "the question about the size: {asked:?}");
    assert_eq!(t.rows("SELECT count(*) FROM big").await, [["20000"]]);
    t.ok("DROP TABLE big").await;
}

/// Manual-commit mode: these open a transaction first, so rolling back takes them back.
async fn manual_commit(env: &Env, id: &str) {
    let t = env.tab(id).await;
    for sql in ["SET STATEMENT max_statement_time=60 FOR DELETE FROM victim", "BEGIN NOT ATOMIC DELETE FROM victim; END"] {
        fresh(&t).await;
        execute_with(&env.state, &t.sid, sql.to_owned(), None, None, true, None, Choice::Skip).await.unwrap_or_else(|e| panic!("{sql}: {e}"));
        tx_end_in(&env.state, &t.sid, false, None).await.unwrap();
        assert_eq!(victim(&t).await, ROWS, "{sql}: rolled back");
    }
}

/// Manual-commit mode: LOAD DATA and LOAD XML open a transaction first, so rolling back takes
/// the loaded rows back (1.18.0 ran them in autocommit: the rows stayed). The files are written
/// by the server itself, into its `secure_file_priv` directory, and left there (named after the
/// test's database); a server that writes no files says SKIPPED.
async fn load_in_manual_commit(env: &Env, id: &str, db: &str, var: &str) {
    let t = env.tab(id).await;
    fresh(&t).await;
    let dir = t.rows("SELECT @@secure_file_priv").await[0][0].clone();
    if dir == "∅" {
        return skipped(var, "the server writes no files (secure_file_priv is NULL)");
    }
    let dir = if dir.is_empty() { "/tmp/".to_owned() } else if dir.ends_with('/') { dir } else { format!("{dir}/") };
    let (csv, xml) = (format!("{dir}{db}.csv"), format!("{dir}{db}.xml"));
    t.ok(&format!("SELECT id + 10, a, b FROM victim INTO OUTFILE '{csv}'")).await;
    t.ok(&format!("SELECT '<resultset><row><id>21</id><a>5</a><b>w</b></row></resultset>' INTO DUMPFILE '{xml}'")).await;
    for sql in [format!("LOAD DATA INFILE '{csv}' INTO TABLE victim"), format!("LOAD XML INFILE '{xml}' INTO TABLE victim ROWS IDENTIFIED BY '<row>'")] {
        execute_with(&env.state, &t.sid, sql.clone(), None, None, true, None, Choice::Skip).await.unwrap_or_else(|e| panic!("{var}: {sql}: {e}"));
        assert!(t.rows("SELECT count(*) FROM victim").await[0][0] != "3", "{var}: {sql}: nothing loaded");
        tx_end_in(&env.state, &t.sid, false, None).await.unwrap();
        assert_eq!(victim(&t).await, ROWS, "{var}: {sql}: rolled back");
    }
    // Committed, the rows stay.
    execute_with(&env.state, &t.sid, format!("LOAD DATA INFILE '{csv}' INTO TABLE victim"), None, None, true, None, Choice::Skip).await.unwrap();
    tx_end_in(&env.state, &t.sid, true, None).await.unwrap();
    assert_eq!(t.rows("SELECT count(*) FROM victim").await[0][0], "6", "{var}: committed");
}

#[tokio::test]
async fn load_data_in_manual_commit() {
    for var in MYSQL.iter().chain(&SERVERS) {
        own_db_on(var, "load_manual", async |env, id, db| load_in_manual_commit(env, id, db, var).await).await;
    }
}

/// What read as nothing to back up before still does: no backup, no question.
async fn what_doesnt_change(env: &Env, id: &str) {
    let t = env.tab(id).await;
    fresh(&t).await;
    t.ok("CREATE TABLE IF NOT EXISTS cr_base (a INT)").await;
    let quiet = [
        "CREATE OR REPLACE VIEW cr_v AS SELECT 1 AS x",
        "CREATE OR REPLACE PROCEDURE cr_p() SELECT 1",
        "CREATE OR REPLACE FUNCTION cr_f() RETURNS INT RETURN 1",
        "CREATE OR REPLACE TRIGGER cr_tr BEFORE INSERT ON cr_base FOR EACH ROW SET NEW.a = 1",
        "CREATE OR REPLACE SEQUENCE cr_s",
        "CREATE OR REPLACE TABLE cr_new (id INT)",
        "SET STATEMENT max_statement_time=60 FOR SELECT * FROM victim",
        "SET @cr = 1",
        "SET sql_mode = DEFAULT",
        "SET NAMES utf8mb4",
        "SET SESSION max_statement_time = 0",
        "BEGIN",
        "ROLLBACK",
        "BEGIN WORK",
        "ROLLBACK",
        "START TRANSACTION READ ONLY",
        "ROLLBACK",
        "CREATE PROCEDURE cr_nested() BEGIN DECLARE x INT DEFAULT 0; BEGIN SELECT 1; END; IF x THEN BEGIN SELECT 2; END; END IF; END",
    ];
    let before = env.list(id).len();
    for sql in quiet {
        t.run_backup(sql, Choice::Auto).await.unwrap_or_else(|e| panic!("{sql}: {e} {:?} {:?}", e.code, e.data));
    }
    assert_eq!(env.list(id).len(), before, "no backup");
    // An index: its table's structure, as for CREATE INDEX (1.18.0 the same), no question.
    let p = env.plan(&t, &["CREATE OR REPLACE INDEX cr_ix ON cr_base (a)".to_owned()]).await;
    assert!(p[0].mode == Mode::Tables && !p[0].needs_decision && p[0].tables.iter().all(|x| x.structure_only), "{:?}", p[0]);
    t.ok("CREATE OR REPLACE USER 'cr_u'@'localhost'").await;
    assert_eq!(env.plan(&t, &["CREATE OR REPLACE USER 'cr_u'@'localhost'".to_owned()]).await[0].mode, Mode::None);
    t.ok("DROP USER 'cr_u'@'localhost'").await;
    for sql in ["DROP TRIGGER cr_tr", "DROP VIEW cr_v", "DROP PROCEDURE cr_p", "DROP PROCEDURE cr_nested", "DROP FUNCTION cr_f", "DROP SEQUENCE cr_s", "DROP TABLE cr_new", "DROP TABLE cr_base"] {
        t.ok(sql).await;
    }
    // A one-transaction script is backed up first, without a question.
    fresh(&t).await;
    let before = env.list(id).len();
    t.run_backup("BEGIN; UPDATE victim SET a = 5; COMMIT", Choice::Auto).await.unwrap();
    assert_eq!(env.list(id).len(), before + 1);
    assert_eq!(t.rows("SELECT DISTINCT a FROM victim").await, [["5"]]);
}

/// A DELIMITER file of one definition with nested blocks, and mysqldump's routines: no question.
async fn definition_files(env: &Env, id: &str, db: &str) {
    let t = env.tab(id).await;
    fresh(&t).await;
    let text = "DELIMITER ;;\nCREATE PROCEDURE cr_dump()\nBEGIN\n  DECLARE x INT DEFAULT 0;\n  BEGIN\n    DECLARE CONTINUE HANDLER FOR SQLEXCEPTION BEGIN END;\n    SELECT 1;\n  END;\n  IF x THEN BEGIN SELECT 2; END; END IF;\nEND ;;\nDELIMITER ;\n";
    let (r, asked) = load_answering(env, id, db, text, Decision::Skip).await;
    let s = r.unwrap();
    assert!(asked.is_empty(), "{asked:?}");
    assert_eq!(s.skipped, 0);
    t.ok("DROP PROCEDURE cr_dump").await;
}

#[tokio::test]
async fn mariadb_heads_in_a_query_tab() {
    for var in SERVERS {
        own_db_on(var, "heads_tab", async |env, id, db| {
            for (setup, sql, expect) in tab_forms() {
                in_tab(env, id, setup, sql, &expect).await;
            }
            replacing_a_database(env, id, db).await;
            deleting_history(env, id, db).await;
        })
        .await;
    }
}

#[tokio::test]
async fn mariadb_heads_in_a_sql_file() {
    for var in SERVERS {
        own_db_on(var, "heads_file", async |env, id, db| {
            for (text, expect) in file_forms() {
                in_file(env, id, db, text, &expect).await;
            }
        })
        .await;
    }
}

#[tokio::test]
async fn mariadb_create_or_replace_table_undone_and_failing() {
    for var in SERVERS {
        own_db_on(var, "heads_replace", async |env, id, db| {
            replaced_and_undone(env, id).await;
            replacing_fails(env, id, db).await;
        })
        .await;
    }
}

#[tokio::test]
async fn mariadb_create_or_replace_table_stopped() {
    for var in SERVERS {
        own_db_on(var, "heads_stopped", async |env, id, db| replacing_stopped(env, id, db).await).await;
    }
}

#[tokio::test]
async fn mariadb_heads_in_manual_commit() {
    for var in SERVERS {
        own_db_on(var, "heads_manual", async |env, id, _| manual_commit(env, id).await).await;
    }
}

#[tokio::test]
async fn mariadb_what_doesnt_change() {
    for var in SERVERS {
        own_db_on(var, "heads_same", async |env, id, db| {
            what_doesnt_change(env, id).await;
            definition_files(env, id, db).await;
        })
        .await;
    }
}

/// MySQL refuses MariaDB's forms with its syntax error, and no backup is made for them.
#[tokio::test]
async fn mysql_refuses_them_without_a_backup() {
    for var in MYSQL {
        own_db_on(var, "heads_mysql", async |env, id, _| {
            let t = env.tab(id).await;
            for sql in [
                "SET STATEMENT max_statement_time=60 FOR DELETE FROM victim",
                "CREATE OR REPLACE TABLE victim (id INT PRIMARY KEY)",
                "CREATE OR REPLACE DATABASE heads_nothere",
                "ALTER ONLINE TABLE victim DROP COLUMN b",
                "ALTER IGNORE TABLE victim ADD UNIQUE (a)",
                "BEGIN NOT ATOMIC DELETE FROM victim; END",
            ] {
                fresh(&t).await;
                let before = env.list(id).len();
                let e = t.run_backup(sql, Choice::Auto).await.unwrap_err();
                assert!(e.code.as_deref().is_some_and(|c| c.starts_with("1064")), "{sql}: {e:?}");
                assert_eq!(env.list(id).len(), before, "{sql}: no backup");
                assert_eq!(victim(&t).await, ROWS, "{sql}");
            }
        })
        .await;
    }
}
