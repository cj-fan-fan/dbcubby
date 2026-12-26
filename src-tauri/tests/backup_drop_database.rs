//! PostgreSQL `DROP DATABASE`: the database dropped is another one than the connection's (the
//! open one can't be dropped), and nothing of it can be backed up from here. Until 2.0.0 its
//! name was looked up as a schema of the open database, nothing was found, and it ran without a
//! backup or a question. Now: there, it asks, saying so, in a query tab, a SQL file, a
//! scheduled script (by its "don't run what can't be backed up" setting) and the plan the AI
//! tools' approval shows; not there, nothing is asked (a `pg_dump -C -c` file starts with
//! `DROP DATABASE IF EXISTS`).
//!
//! Needs `TEST_PG_URL` (an account that may create databases).

mod backup_common;

use std::sync::Arc;

use backup_common::*;
use db_client_lib::backup::before::{Choice, Mode, Why};
use db_client_lib::commands::backup::FileHook;
use db_client_lib::drivers::{AnyConnection, DbKind};
use db_client_lib::error::DbResult;
use db_client_lib::schedule::model::{Action, ScriptSource, Task};
use db_client_lib::schedule::plan::Schedule;
use db_client_lib::schedule::run::{self, Outcome, RunCtx};
use db_client_lib::schedule::time::LocalTz;
use db_client_lib::store::config::ConnectionConfig;
use db_client_lib::transfer::job::{Decision, Job, Question, Sink, Summary};
use db_client_lib::transfer::sqlfile::{self, SqlFileRequest};

/// The databases `names` made for `body` (one table with a row each), dropped afterwards if
/// still there, also when `body` fails.
async fn databases(t: &Tab<'_>, names: &[String], body: impl std::ops::AsyncFnOnce()) {
    use futures_util::FutureExt;
    for n in names {
        t.ok(&format!("CREATE DATABASE \"{n}\"")).await;
    }
    let r = std::panic::AssertUnwindSafe(body()).catch_unwind().await;
    for n in names {
        t.ok(&format!("DROP DATABASE IF EXISTS \"{n}\" WITH (FORCE)")).await;
    }
    if let Err(p) = r {
        std::panic::resume_unwind(p);
    }
}

async fn there(t: &Tab<'_>, name: &str) -> bool {
    t.rows(&format!("SELECT count(*) FROM pg_database WHERE datname = '{name}'")).await == [["1"]]
}

fn drop_why(name: &str) -> Option<Why> {
    Some(Why::DropDatabase { name: name.into() })
}

struct Asked(std::sync::Mutex<Vec<(Option<String>, serde_json::Value)>>, Decision);

impl Sink for Asked {
    fn progress(&self, _: &db_client_lib::transfer::job::Progress) {}
    fn ask(&self, q: Question, answer: tokio::sync::oneshot::Sender<Decision>) {
        let data = q.error.data.as_deref().cloned().unwrap_or_default();
        self.0.lock().unwrap().push((q.error.code.clone(), data));
        let _ = answer.send(self.1);
    }
}

/// "Run SQL File" as the app runs it, giving `answer` when asked.
async fn load_answering(env: &Env, id: &str, db: &str, text: &str, answer: Decision) -> (DbResult<Summary>, Vec<(Option<String>, serde_json::Value)>) {
    let file = env.dir.join(format!("{}.sql", short()));
    std::fs::write(&file, text).unwrap();
    let rel = match env.state.open_dedicated(id, Some(db)).await.unwrap() {
        AnyConnection::Relational(c) => c,
        _ => panic!("not relational"),
    };
    let asked = Arc::new(Asked(Default::default(), answer));
    let job = Job::new("drop", asked.clone());
    let hook = FileHook::new(&env.state, env.state.saved(id).await.unwrap(), rel.clone(), Some(db.to_owned()), Choice::Auto, "drop.sql".into(), Some(job.clone()), true, false);
    let req = SqlFileRequest { path: file.display().to_string(), encoding: None, skip_errors: false, ask_encoding: false };
    let r = sqlfile::run_hooked(rel.clone(), DbKind::Postgres, &req, &job, Some(&hook)).await;
    drop(hook);
    let _ = rel.close().await;
    let asked = asked.0.lock().unwrap().clone();
    (r, asked)
}

/// A scheduled "run a SQL script" task.
async fn script_task(env: &Env, id: &str, text: &str, require: bool) -> DbResult<Outcome> {
    let script = env.dir.join(format!("{}.sql", short()));
    std::fs::write(&script, text).unwrap();
    let task = Task {
        id: "ts".into(),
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
            require_backup: require,
        },
        schedule: Schedule::Daily { hour: 3, minute: 0 },
        output: None,
        created_at: 0,
        updated_at: 0,
    };
    let tz = LocalTz::current();
    let ctx = RunCtx { task: &task, outputs: &[], started: 1_753_000_000_000, tz: &tz, job: Job::quiet(), temp_dir: env.dir.join("tmp") };
    run::execute(&env.state, &ctx).await
}

#[tokio::test]
async fn dropping_another_postgres_database_asks() {
    own_db(DbKind::Postgres, "dropping_another_postgres_database_asks", async |env, id, db| {
        let t = env.tab(id).await;
        let (b, upper, gone) = (format!("{db}_b"), format!("{}_Shop", db.to_uppercase()), format!("{db}_never"));
        // A schema of the open database with the name of the database dropped: never backed up
        // for it.
        t.ok(&format!("CREATE SCHEMA \"{b}\"")).await;
        t.ok(&format!("CREATE TABLE \"{b}\".kept (id int PRIMARY KEY)")).await;
        t.ok(&format!("INSERT INTO \"{b}\".kept VALUES (1)")).await;
        databases(&t, &[b.clone(), upper.clone()], async || {
            // The plan the confirmations and the AI tools' approval show: there, it asks, saying so.
            for (sql, name) in [
                (format!("DROP DATABASE {b}"), &b),
                (format!("DROP DATABASE IF EXISTS {b} WITH (FORCE)"), &b),
                (format!("drop database \"{upper}\""), &upper),
            ] {
                let plans = env.plan(&t, std::slice::from_ref(&sql)).await;
                assert_eq!((plans[0].mode, plans[0].why.clone()), (Mode::Unknown, drop_why(name)), "{sql}");
                assert!(plans[0].tables.is_empty(), "the schema of the same name isn't backed up for it: {sql}");
                let e = t.run_backup(&sql, Choice::Auto).await.unwrap_err();
                assert_eq!(e.code.as_deref(), Some("BACKUP_DECISION"), "{sql}: {e:?}");
                assert!(there(&t, name).await, "not run: {sql}");
            }
            // The AI tools' approval window: the same.
            let cfg = env.state.store.get(id).await.unwrap();
            let p = db_client_lib::commands::backup::agent_plan(&env.state, &cfg, Some(db), &format!("DROP DATABASE {b}")).await.unwrap();
            assert_eq!((p.mode, p.why), (Mode::Unknown, drop_why(&b)));
            // Not there: nothing to lose, nothing asked.
            for sql in [format!("DROP DATABASE IF EXISTS {gone}"), format!("DROP DATABASE IF EXISTS \"{}\"", b.to_uppercase())] {
                let plans = env.plan(&t, std::slice::from_ref(&sql)).await;
                assert_eq!((plans[0].mode, plans[0].why.clone()), (Mode::None, None), "{sql}");
                t.run_backup(&sql, Choice::Auto).await.unwrap();
            }
            // Run without a backup, as the user chose: gone; the schema of the same name kept.
            let before = env.list(id).len();
            t.run_backup(&format!("DROP DATABASE \"{upper}\""), Choice::Skip).await.unwrap();
            assert!(!there(&t, &upper).await);
            assert_eq!(env.list(id).len(), before, "nothing backed up");
            assert_eq!(t.rows(&format!("SELECT count(*) FROM \"{b}\".kept")).await, [["1"]]);
        })
        .await;
    })
    .await;
}

/// A SQL file asks (Skip: the database stays); a file that drops a database not there and
/// makes it (`pg_dump -C -c`) isn't asked anything. A scheduled script set not to run what
/// can't be backed up doesn't run it, otherwise it runs and the record says it wasn't backed up.
#[tokio::test]
async fn files_and_scheduled_scripts_dropping_a_postgres_database() {
    let Some((_, pw)) = pg_from_env() else { return skipped("files_and_scheduled_scripts_dropping_a_postgres_database", "TEST_PG_URL not set") };
    own_db(DbKind::Postgres, "files_and_scheduled_scripts_dropping_a_postgres_database", async |env, id, db| {
        let t = env.tab(id).await;
        let (b, fresh) = (format!("{db}_b"), format!("{db}_fresh"));
        databases(&t, std::slice::from_ref(&b), async || {
            let sql = format!("DROP DATABASE {b};\n");
            let (r, asked) = load_answering(env, id, db, &sql, Decision::Skip).await;
            let s = r.unwrap();
            assert_eq!((s.rows, s.skipped, asked.len()), (0, 1, 1), "{asked:?}");
            assert_eq!(asked[0].0.as_deref(), Some("BACKUP_DECISION"));
            assert_eq!(asked[0].1["backupPlan"]["why"], serde_json::json!({ "why": "dropDatabase", "name": b }));
            assert!(there(&t, &b).await);
            // Skipped because its backup needed a decision: it didn't run, nothing failed.
            assert!(s.notes.iter().any(|n| n == "1 条语句没有执行：改之前的备份没能照常做"), "{:?}", s.notes);
            assert!(!s.notes.iter().any(|n| n.contains("出错")), "{:?}", s.notes);
            // Stopped there: the statement didn't run, said without "failed".
            let (r, _) = load_answering(env, id, db, &sql, Decision::Abort).await;
            let e = r.unwrap_err();
            assert_eq!(e.message, "第 1 条语句（第 1 行）：改之前的备份需要你先决定，所以还没有执行");
            assert_eq!(e.hint.as_deref(), Some("已停止，前面没有执行过别的语句。"));
            assert!(there(&t, &b).await);
            // As pg_dump -C -c writes it, into a server without the database.
            let (r, asked) = load_answering(env, id, db, &format!("DROP DATABASE IF EXISTS {fresh};\nCREATE DATABASE {fresh};\n"), Decision::Abort).await;
            let s = r.unwrap();
            assert_eq!((s.rows, s.skipped, asked.len()), (2, 0, 0), "{asked:?}");
            assert!(there(&t, &fresh).await);
            t.ok(&format!("DROP DATABASE {fresh}")).await;
            // Scheduled.
            let cfg = env.state.store.get(id).await.unwrap();
            if let Some(pw) = &pw {
                env.state.secrets.set_password(id, pw).unwrap();
            }
            env.state.store.upsert(ConnectionConfig { save_password: true, ..cfg }).await.unwrap();
            let e = script_task(env, id, &sql, true).await.unwrap_err();
            assert!(e.message.contains(&format!("删掉整个数据库 {b}")), "{e:?}");
            assert!(e.message.starts_with("第 1 条语句（第 1 行）：这条语句没有执行") && !e.message.contains("出错"), "{e:?}");
            assert!(there(&t, &b).await, "didn't run");
            let o = script_task(env, id, &sql, false).await.unwrap();
            assert!(!there(&t, &b).await);
            assert!(o.notes.iter().any(|n| n.contains(&format!("删掉整个数据库 {b}"))), "{:?}", o.notes);
        })
        .await;
    })
    .await;
}
