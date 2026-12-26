//! Scheduled tasks (1.6.0) against real databases: each kind of task runs once through the
//! same code the app uses (`schedule::run::execute`, and the scheduler itself for "one run
//! at a time" and stopping), with saved passwords only.
//!
//! SQLite always runs (a copy of examples/sample.sqlite in a temporary folder; the original
//! is checked to be unchanged). PostgreSQL / MySQL / MongoDB / Redis run when TEST_PG_URL /
//! TEST_MYSQL_URL / TEST_MONGO_URL / TEST_REDIS_URL are set. Everything created is named
//! sched_test_<random> (MongoDB: database dbclient_sched_<random>; Redis: keys
//! dbclient-test:<random>:…) and dropped afterwards, also when an assertion fails.
//!
//! The retention runs put other files in the output folder first (unrelated names, a name
//! that looks like the task's but was not written by it, a subfolder, a link) and check they
//! are byte-for-byte untouched.
//!
//! `disk_full_leaves_no_file` (ignored by default; macOS) makes a 24 MiB RAM disk with
//! hdiutil, fills it past the end with an export and checks the run fails with the reason
//! and leaves nothing behind: `cargo test --test schedule -- --ignored disk_full`.

use std::io::Read;
use std::panic::AssertUnwindSafe;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::FutureExt;

use db_client_lib::drivers::{AnyConnection, DbKind, RelationalConnection};
use db_client_lib::error::DbResult;
use db_client_lib::schedule::engine::{Host, Missed, MissedPolicy, RunFuture, Scheduler, Start};
use db_client_lib::schedule::files::{Output, Retention};
use db_client_lib::schedule::model::{
    Action, OutputSpec, RunRecord, ScriptSource, Status, Store, Task, Trigger,
};
use db_client_lib::schedule::plan::Schedule;
use db_client_lib::schedule::run::{self, Outcome, RunCtx};
use db_client_lib::schedule::time::LocalTz;
use db_client_lib::ssh::known_hosts::KnownHosts;
use db_client_lib::ssh::SshEnv;
use db_client_lib::state::AppState;
use db_client_lib::store::config::{ConfigStore, ConnectionConfig, Environment, SslMode};
use db_client_lib::store::favorites::{Favorite, Favorites};
use db_client_lib::store::history::History;
use db_client_lib::store::secrets::Secrets;
use db_client_lib::store::settings::Settings;
use db_client_lib::transfer::export::Format;
use db_client_lib::transfer::job::{Job, Progress};

struct Env {
    state: Arc<AppState>,
    dir: PathBuf,
}

impl Drop for Env {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn env() -> Env {
    let dir = std::env::temp_dir().join(format!("dbclient-sched-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let store = ConfigStore::load(&dir).unwrap();
    let secrets = Secrets::dev_file(dir.join("passwords.json"));
    let ssh = Arc::new(SshEnv::new(KnownHosts {
        read_only: vec![],
        app_file: dir.join("known_hosts"),
    }));
    let settings = Settings::load(&dir);
    let history = History::open(&dir, settings.clone()).unwrap();
    let favorites = Favorites::load(&dir);
    Env {
        state: Arc::new(AppState::new(
            store, secrets, ssh, history, favorites, settings,
        )),
        dir,
    }
}

fn config(kind: DbKind) -> ConnectionConfig {
    serde_json::from_value(serde_json::json!({
        "id": "", "name": format!("{kind:?} 定时"), "kind": kind,
        "environment": "test", "sslMode": "disable", "savePassword": true
    }))
    .unwrap()
}

/// Saves the connection and its password the way the connection dialog does with
/// "保存密码" on.
async fn add(env: &Env, cfg: ConnectionConfig, pw: Option<String>) -> String {
    let id = env.state.store.upsert(cfg).await.unwrap().id;
    if let Some(pw) = pw {
        env.state.secrets.set_password(&id, &pw).unwrap();
    }
    id
}

fn suffix() -> String {
    uuid::Uuid::new_v4().simple().to_string()[..8].to_owned()
}

async fn guarded<F, C>(body: F, cleanup: C)
where
    F: std::future::Future<Output = ()>,
    C: std::future::Future<Output = ()>,
{
    let r = AssertUnwindSafe(body).catch_unwind().await;
    cleanup.await;
    if let Err(p) = r {
        std::panic::resume_unwind(p);
    }
}

fn task(conn_id: &str, action: Action, dir: &Path, template: &str, retention: Retention) -> Task {
    Task {
        id: "t".into(),
        name: "nightly".into(),
        enabled: true,
        conn_id: conn_id.into(),
        action,
        schedule: Schedule::Daily { hour: 3, minute: 0 },
        output: Some(OutputSpec {
            dir: dir.display().to_string(),
            template: template.into(),
            retention,
        }),
        created_at: 0,
        updated_at: 0,
    }
}

fn backup(database: &str, tables: Option<Vec<&str>>, structure_only: bool, gzip: bool) -> Action {
    Action::Backup {
        database: database.into(),
        schema: None,
        tables: tables.map(|t| t.into_iter().map(str::to_owned).collect()),
        structure_only,
        redis_db: None,
        pattern: None,
        gzip,
    }
}

async fn execute(env: &Env, task: &Task, outputs: &[Output], started: i64) -> DbResult<Outcome> {
    let tz = LocalTz::current();
    let ctx = RunCtx {
        task,
        outputs,
        started,
        tz: &tz,
        job: Job::quiet(),
        temp_dir: env.dir.join("tmp"),
    };
    run::execute(&env.state, &ctx).await
}

/// Runs and keeps the outputs list the way the scheduler does.
async fn execute_kept(env: &Env, task: &Task, outputs: &mut Vec<Output>, started: i64) -> Outcome {
    let o = execute(env, task, outputs, started)
        .await
        .unwrap_or_else(|e| panic!("run failed: {e:?}"));
    o.record(outputs);
    o
}

fn read_maybe_gz(path: &str) -> String {
    let bytes = std::fs::read(path).unwrap();
    if path.ends_with(".gz") {
        let mut s = String::new();
        flate2::read::GzDecoder::new(&bytes[..])
            .read_to_string(&mut s)
            .unwrap();
        s
    } else {
        String::from_utf8(bytes).unwrap()
    }
}

fn names(dir: &Path) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    v.sort();
    v
}

async fn relational(env: &Env, id: &str, db: Option<&str>) -> Arc<dyn RelationalConnection> {
    match env.state.open_dedicated(id, db).await.expect("connect") {
        AnyConnection::Relational(c) => c,
        _ => panic!("not relational"),
    }
}

async fn exec(c: &Arc<dyn RelationalConnection>, sql: &str) {
    if let Err(e) = c.execute(sql, 10).await {
        panic!("{sql}\n→ {e:?}");
    }
}

const MIN: i64 = 60;
/// 2026-12-11 01:00 UTC.
const T0: i64 = 1_796_950_800;

// ---- SQLite (always) ------------------------------------------------------------------------

#[tokio::test]
async fn sqlite_backup_export_script_and_retention() {
    let env = env();
    let sample = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../examples/sample.sqlite");
    let original = std::fs::read(&sample).unwrap();
    let db = env.dir.join("sample.sqlite");
    std::fs::copy(&sample, &db).unwrap();
    let mut cfg = config(DbKind::Sqlite);
    cfg.name = "样例".into();
    cfg.file_path = Some(db.display().to_string());
    cfg.save_password = false; // SQLite needs no password
    let id = add(&env, cfg, None).await;
    let out = env.dir.join("out");
    std::fs::create_dir_all(out.join("keep-me")).unwrap();

    // Other people's files, one of them named like the task's.
    let foreign = [
        ("notes.txt", "my notes".to_owned()),
        (
            "样例_main_20000101_0000.sql.gz",
            "not written by the task".to_owned(),
        ),
        (
            "样例_main_20261211_0101.sql",
            "same date, not compressed".to_owned(),
        ),
    ];
    for (n, body) in &foreign {
        std::fs::write(out.join(n), body).unwrap();
    }
    std::fs::write(out.join("keep-me/样例_main_20000101_0000.sql.gz"), "nested").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(
        out.join("notes.txt"),
        out.join("样例_main_19990101_0000.sql.gz"),
    )
    .unwrap();

    // ---- Backup, compressed, keep 2: three runs.
    let t = task(
        &id,
        backup("main", None, false, true),
        &out,
        "{conn}_{db}_{yyyyMMdd_HHmm}.sql",
        Retention::Count { n: 2 },
    );
    let mut outputs = Vec::new();
    let mut written = Vec::new();
    for i in 0..3 {
        let o = execute_kept(&env, &t, &mut outputs, T0 + i * MIN).await;
        assert_eq!(o.files.len(), 1);
        assert!(o.files[0].path.ends_with(".sql.gz"), "{:?}", o.files);
        assert_eq!(o.bytes, Some(o.files[0].size));
        written.push(o.files[0].path.clone());
        if i == 2 {
            assert_eq!(
                o.deleted,
                vec![written[0].clone()],
                "only the task's oldest file goes"
            );
        } else {
            assert!(o.deleted.is_empty());
        }
    }
    assert!(!Path::new(&written[0]).exists());
    let dump = read_maybe_gz(&written[2]);
    assert!(
        dump.contains("CREATE TABLE") && dump.contains("INSERT INTO"),
        "{}",
        &dump[..300.min(dump.len())]
    );
    // Other files untouched, no temporary files left.
    for (n, body) in &foreign {
        assert_eq!(&std::fs::read_to_string(out.join(n)).unwrap(), body, "{n}");
    }
    assert_eq!(
        std::fs::read_to_string(out.join("keep-me/样例_main_20000101_0000.sql.gz")).unwrap(),
        "nested"
    );
    #[cfg(unix)]
    assert!(std::fs::symlink_metadata(out.join("样例_main_19990101_0000.sql.gz")).is_ok());
    assert!(
        !names(&out).iter().any(|n| n.starts_with('.')),
        "{:?}",
        names(&out)
    );

    // ---- A name that exists and is not the task's: refused, nothing replaced.
    let clash = task(
        &id,
        backup("main", None, false, false),
        &out,
        "notes{yyyy}.txt",
        Retention::All,
    );
    std::fs::write(out.join("notes2026.txt"), "mine").unwrap();
    let e = execute(&env, &clash, &[], T0).await.unwrap_err();
    assert!(e.message.contains("不会覆盖"), "{e:?}");
    assert_eq!(
        std::fs::read_to_string(out.join("notes2026.txt")).unwrap(),
        "mine"
    );
    std::fs::remove_file(out.join("notes2026.txt")).unwrap();

    // ---- Structure only, one table, keep 1 day.
    let t2 = task(
        &id,
        backup("main", Some(vec!["customers"]), true, false),
        &out,
        "{db}_schema_{yyyyMMdd_HHmmss}.sql",
        Retention::Days { n: 1 },
    );
    let mut outs2 = Vec::new();
    execute_kept(&env, &t2, &mut outs2, T0).await;
    let o = execute_kept(&env, &t2, &mut outs2, T0 + 2 * 86_400).await;
    assert_eq!(
        o.deleted.len(),
        1,
        "the run two days earlier is older than a day"
    );
    let text = read_maybe_gz(&o.files[0].path);
    assert!(
        text.contains("customers") && !text.contains("INSERT INTO") && !text.contains("orders"),
        "{text}"
    );

    // ---- Query result to JSON and to compressed CSV.
    let export = |format, gzip| Action::Export {
        database: None,
        sql: "SELECT id, name FROM customers ORDER BY id LIMIT 10".into(),
        format,
        gzip,
    };
    let o = execute(
        &env,
        &task(
            &id,
            export(Format::Json, false),
            &out,
            "c_{yyyyMMdd_HHmm}.json",
            Retention::All,
        ),
        &[],
        T0,
    )
    .await
    .unwrap();
    assert_eq!(o.rows, Some(10));
    let json: serde_json::Value = serde_json::from_str(&read_maybe_gz(&o.files[0].path)).unwrap();
    assert_eq!(json.as_array().unwrap().len(), 10);
    let o = execute(
        &env,
        &task(
            &id,
            export(Format::Csv, true),
            &out,
            "c_{yyyyMMdd_HHmm}.csv",
            Retention::All,
        ),
        &[],
        T0,
    )
    .await
    .unwrap();
    assert!(o.files[0].path.ends_with(".csv.gz"));
    assert_eq!(read_maybe_gz(&o.files[0].path).lines().count(), 11);
    // A query that writes is refused.
    let e = execute(
        &env,
        &task(
            &id,
            Action::Export {
                database: None,
                sql: "DELETE FROM customers".into(),
                format: Format::Csv,
                gzip: false,
            },
            &out,
            "x_{yyyy}.csv",
            Retention::All,
        ),
        &[],
        T0,
    )
    .await
    .unwrap_err();
    assert!(e.message.contains("修改数据"), "{e:?}");

    // ---- Script from a favorite: rows changed are reported.
    let fav = env
        .state
        .favorites
        .save(Favorite {
            id: String::new(),
            name: "清理".into(),
            folder: None,
            conn_id: None,
            conn_name: None,
            kind: DbKind::Sqlite,
            statement: "CREATE TABLE sched_test_t(a INTEGER);\nINSERT INTO sched_test_t VALUES (1),(2),(3);\nUPDATE sched_test_t SET a = a + 1 WHERE a > 1;".into(),
            chart: None,
            created_at: 0,
            updated_at: 0,
        })
        .unwrap();
    let mut s = task(
        &id,
        Action::Script {
            database: None,
            source: ScriptSource::Favorite { id: fav.id.clone() },
            continue_on_error: false,
            confirmed_hash: None,
            dangers: vec![], danger_items: vec![], require_backup: false,
        },
        &out,
        "",
        Retention::All,
    );
    s.output = None;
    let o = execute(&env, &s, &[], T0).await.unwrap();
    assert_eq!(o.rows, Some(3));
    assert_eq!(o.affected, Some(5));
    // Running it again stops at the first error (the table exists).
    let e = execute(&env, &s, &[], T0).await.unwrap_err();
    assert!(e.message.contains("第 1 条语句"), "{e:?}");
    // The temporary copy of the favorite is gone.
    assert_eq!(std::fs::read_dir(env.dir.join("tmp")).unwrap().count(), 0);

    assert_eq!(
        std::fs::read(&sample).unwrap(),
        original,
        "examples/sample.sqlite is never written"
    );
}

#[tokio::test]
async fn production_scripts_need_confirming_again_after_a_change() {
    let env = env();
    let db = env.dir.join("prod.sqlite");
    std::fs::write(&db, b"").unwrap();
    let mut cfg = config(DbKind::Sqlite);
    cfg.file_path = Some(db.display().to_string());
    cfg.environment = Environment::Prod;
    let id = add(&env, cfg, None).await;
    let script = env.dir.join("job.sql");
    std::fs::write(&script, "CREATE TABLE IF NOT EXISTS sched_test_log(at TEXT);\nINSERT INTO sched_test_log VALUES ('x');\n").unwrap();
    let source = ScriptSource::File {
        path: script.display().to_string(),
    };
    let (_, hash) = run::script_text(&env.state, &source).unwrap();
    let mut t = task(
        &id,
        Action::Script {
            database: None,
            source: source.clone(),
            continue_on_error: false,
            confirmed_hash: Some(hash.clone()),
            dangers: vec![], danger_items: vec![], require_backup: false,
        },
        &env.dir,
        "",
        Retention::All,
    );
    t.output = None;
    assert_eq!(execute(&env, &t, &[], T0).await.unwrap().affected, Some(1));
    // Someone edits the file: the next run stops before connecting.
    std::fs::write(&script, "DELETE FROM sched_test_log;\n").unwrap();
    let e = execute(&env, &t, &[], T0).await.unwrap_err();
    assert_eq!(e.code.as_deref(), Some("SCRIPT_CHANGED"));
    let c = relational(&env, &id, None).await;
    let n = c
        .execute("SELECT count(*) FROM sched_test_log", 10)
        .await
        .unwrap();
    assert_eq!(
        format!("{:?}", n[0].rows[0][0]),
        "Text(\"1\")",
        "the changed script did not run"
    );
    // Confirmed again (the new hash): it runs.
    let (_, new_hash) = run::script_text(&env.state, &source).unwrap();
    assert_ne!(new_hash, hash);
    if let Action::Script { confirmed_hash, .. } = &mut t.action {
        *confirmed_hash = Some(new_hash);
    }
    assert_eq!(execute(&env, &t, &[], T0).await.unwrap().affected, Some(1));
    let _ = c.close().await;
}

/// Nobody is there to choose an encoding: a script that can't be read for sure fails, also with
/// "continue on error", and none of it runs. GBK that is Simplified Chinese beyond doubt runs.
#[tokio::test]
async fn scripts_in_other_encodings() {
    let env = env();
    let db = env.dir.join("enc.sqlite");
    std::fs::write(&db, b"").unwrap();
    let mut cfg = config(DbKind::Sqlite);
    cfg.file_path = Some(db.display().to_string());
    let id = add(&env, cfg, None).await;
    let c = relational(&env, &id, None).await;
    exec(&c, "CREATE TABLE log(v TEXT)").await;
    let script = env.dir.join("job.sql");
    let mut t = task(
        &id,
        Action::Script {
            database: None,
            source: ScriptSource::File { path: script.display().to_string() },
            continue_on_error: true,
            confirmed_hash: None,
            dangers: vec![], danger_items: vec![], require_backup: false,
        },
        &env.dir,
        "",
        Retention::All,
    );
    t.output = None;
    let english = "INSERT INTO log VALUES ('plain English text');\n".repeat(2000);
    let last = |bytes: &[u8]| [english.as_bytes(), b"INSERT INTO log VALUES ('", bytes, b"');\n"].concat();
    let count = || async { c.execute("SELECT count(*), max(CASE WHEN v LIKE 'plain%' THEN '' ELSE v END) FROM log", 10).await.unwrap()[0].rows[0].clone() };
    for (bytes, message) in [
        (&encoding_rs::BIG5.encode("資料庫的連線設定已經變更").0[..], "认不出文件的编码"),
        (&["中文'); INSERT INTO log VALUES ('".as_bytes(), &[0xFF, 0x00, 0x9F, 0x80]].concat()[..], "文件是 UTF-8，但第 2001 行"),
    ] {
        std::fs::write(&script, last(bytes)).unwrap();
        let e = execute(&env, &t, &[], T0).await.unwrap_err();
        assert!(e.message.contains(message), "{e:?}");
        assert_eq!(count().await[0], db_client_lib::value::Cell::Text("0".into()));
    }
    std::fs::write(&script, last(&encoding_rs::GBK.encode("上海").0)).unwrap();
    let o = execute(&env, &t, &[], T0).await.unwrap();
    assert_eq!(o.rows, Some(2001));
    assert!(o.notes.iter().any(|n| n.contains("GBK")), "{:?}", o.notes);
    assert_eq!(count().await, [db_client_lib::value::Cell::Text("2001".into()), db_client_lib::value::Cell::Text("上海".into())]);
    // 200,000 rows of GBK, and a name that happens to look like UTF-8: read as GBK all the same.
    exec(&c, "DELETE FROM log").await;
    let mut large = Vec::new();
    for i in 0..200_000usize {
        large.extend_from_slice(if i.is_multiple_of(500) { b"INSERT INTO log VALUES ('" } else { b"('" });
        large.extend([0xB0 + (i % 39) as u8, 0xA1 + (i / 39 % 94) as u8, 0xB0 + (i / 3666 % 39) as u8, 0xA1 + (i % 94) as u8]);
        large.extend_from_slice(if i % 500 == 499 { b"');\n" } else { b"'),\n" });
    }
    large.extend([&b"INSERT INTO log VALUES ('"[..], &encoding_rs::GBK.encode("陳禕").0, b"');\n"].concat());
    std::fs::write(&script, large).unwrap();
    let o = execute(&env, &t, &[], T0).await.unwrap();
    assert!(o.notes.iter().any(|n| n.contains("GBK")), "{:?}", o.notes);
    assert_eq!(count().await[0], db_client_lib::value::Cell::Text("200001".into()));
    let found = c.execute("SELECT count(*) FROM log WHERE v = '陳禕'", 10).await.unwrap()[0].rows[0].clone();
    assert_eq!(found, [db_client_lib::value::Cell::Text("1".into())]);
    // The same line of UTF-8 many times: not read as GBK, nothing runs.
    for times in [21, 100, 1000, 5000] {
        exec(&c, "DELETE FROM log").await;
        let mut file = std::fs::read(&script).unwrap();
        file.extend("INSERT INTO log VALUES ('名称');\n".repeat(times).bytes());
        std::fs::write(&script, file).unwrap();
        let e = execute(&env, &t, &[], T0).await.unwrap_err();
        assert!(e.message.contains("文件是 UTF-8，但第"), "{times}: {e:?}");
        assert_eq!(count().await[0], db_client_lib::value::Cell::Text("0".into()), "{times}");
        // (Back to the file with one name.)
        let mut file = std::fs::read(&script).unwrap();
        file.truncate(file.len() - "INSERT INTO log VALUES ('名称');\n".len() * times);
        std::fs::write(&script, file).unwrap();
    }
    let _ = c.close().await;
}

#[tokio::test]
async fn only_saved_passwords_are_used() {
    let env = env();
    // No saved password: a password typed in this session is not used, and the task says why.
    let mut cfg = config(DbKind::Postgres);
    cfg.host = Some("127.0.0.1".into());
    cfg.port = Some(1);
    cfg.save_password = false;
    let id = add(&env, cfg, None).await;
    env.state
        .remember_password(&id, "typed-secret".into())
        .await;
    let out = env.dir.join("out");
    std::fs::create_dir_all(&out).unwrap();
    let t = task(
        &id,
        backup("x", None, false, false),
        &out,
        "{yyyyMMdd_HHmm}.sql",
        Retention::All,
    );
    let e = execute(&env, &t, &[], T0).await.unwrap_err();
    assert!(e.message.contains("没有保存密码"), "{e:?}");
    // The task file never holds a password.
    let store = Store::new(&env.dir);
    store.save_tasks(&[t]).unwrap();
    let text = std::fs::read_to_string(env.dir.join("schedules.json")).unwrap();
    assert!(!text.contains("typed-secret") && !text.to_lowercase().contains("password"));
}

// ---- The scheduler with real runs ----------------------------------------------------------

struct TestHost {
    state: Arc<AppState>,
    temp: PathBuf,
    failed: Mutex<Vec<RunRecord>>,
}

impl Host for TestHost {
    fn run(&self, task: Task, outputs: Vec<Output>, started: i64, job: Arc<Job>) -> RunFuture {
        let state = self.state.clone();
        let temp = self.temp.clone();
        Box::pin(async move {
            let tz = LocalTz::current();
            let ctx = RunCtx {
                task: &task,
                outputs: &outputs,
                started,
                tz: &tz,
                job,
                temp_dir: temp,
            };
            run::execute(&state, &ctx).await
        })
    }
    fn changed(&self) {}
    fn progress(&self, _: &Progress) {}
    fn missed(&self, _: &[Missed]) {}
    fn failed(&self, _: &Task, r: &RunRecord) {
        self.failed.lock().unwrap().push(r.clone());
    }
    fn policy(&self) -> MissedPolicy {
        MissedPolicy::Ask
    }
}

async fn wait_idle(s: &Scheduler) {
    for _ in 0..600 {
        if s.running_count() == 0 {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("runs did not finish");
}

#[tokio::test]
async fn one_run_at_a_time_and_stopping() {
    let env = env();
    let db = env.dir.join("slow.sqlite");
    std::fs::write(&db, b"").unwrap();
    let mut cfg = config(DbKind::Sqlite);
    cfg.file_path = Some(db.display().to_string());
    let id = add(&env, cfg, None).await;
    // A statement that takes a few seconds.
    let script = env.dir.join("slow.sql");
    std::fs::write(&script, "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 30000000) SELECT count(*) FROM n;\n").unwrap();
    let sched = Scheduler::new(Store::new(&env.dir.join("data")));
    let host = Arc::new(TestHost {
        state: env.state.clone(),
        temp: env.dir.join("tmp"),
        failed: Mutex::new(vec![]),
    });
    sched.start(host.clone());
    let mut t = task(
        &id,
        Action::Script {
            database: None,
            source: ScriptSource::File {
                path: script.display().to_string(),
            },
            continue_on_error: false,
            confirmed_hash: None,
            dangers: vec![], danger_items: vec![], require_backup: false,
        },
        &env.dir,
        "",
        Retention::All,
    );
    t.id = String::new();
    t.output = None;
    t.enabled = false;
    let t = sched.upsert(t, T0).unwrap();
    let start = || Start {
        task_id: t.id.clone(),
        trigger: Trigger::Manual,
        scheduled_for: None,
    };
    assert!(sched.start_run(start()));
    // Due again while it runs: skipped and recorded.
    assert!(!sched.start_run(Start {
        trigger: Trigger::Schedule,
        ..start()
    }));
    assert_eq!(sched.running().len(), 1);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(sched.cancel(&t.id));
    wait_idle(&sched).await;
    let (_, st) = sched.task(&t.id).unwrap();
    let statuses: Vec<Status> = st.runs.iter().map(|r| r.status).collect();
    assert_eq!(statuses, vec![Status::Skipped, Status::Cancelled]);
    assert!(
        host.failed.lock().unwrap().is_empty(),
        "a stopped run is not a failure"
    );
    // A failing run is recorded with its error and reported.
    std::fs::write(&script, "SELECT * FROM no_such_table;\n").unwrap();
    assert!(sched.start_run(start()));
    wait_idle(&sched).await;
    let (_, st) = sched.task(&t.id).unwrap();
    let last = st.runs.last().unwrap();
    assert_eq!(last.status, Status::Failed);
    assert!(last
        .error
        .as_ref()
        .unwrap()
        .message
        .contains("no_such_table"));
    assert_eq!(host.failed.lock().unwrap().len(), 1);
    // The record survives a restart.
    let again = Scheduler::new(Store::new(&env.dir.join("data")));
    assert_eq!(again.task(&t.id).unwrap().1.runs.len(), 3);
}

// ---- PostgreSQL ------------------------------------------------------------------------------

fn pg_from_env() -> Option<(ConnectionConfig, Option<String>)> {
    let url = std::env::var("TEST_PG_URL")
        .ok()
        .filter(|u| !u.is_empty())?;
    let parsed: tokio_postgres::Config = url.parse().expect("TEST_PG_URL");
    let mut cfg = config(DbKind::Postgres);
    cfg.host = Some(match parsed.get_hosts().first() {
        Some(tokio_postgres::config::Host::Tcp(h)) => h.clone(),
        _ => "localhost".into(),
    });
    cfg.port = parsed.get_ports().first().copied();
    cfg.user = parsed.get_user().map(str::to_owned);
    cfg.database = parsed.get_dbname().map(str::to_owned);
    cfg.ssl_mode = Some(SslMode::Prefer);
    Some((
        cfg,
        parsed
            .get_password()
            .map(|p| String::from_utf8_lossy(p).into_owned()),
    ))
}

#[tokio::test]
async fn postgres_backup_export_script() {
    let Some((cfg, pw)) = pg_from_env() else {
        eprintln!("TEST_PG_URL not set; skipped");
        return;
    };
    let env = env();
    let dbname = cfg.database.clone().unwrap_or_else(|| "postgres".into());
    let pw_text = pw.clone().unwrap_or_default();
    let id = add(&env, cfg.clone(), pw).await;
    let schema = format!("sched_test_{}", suffix());
    let c = relational(&env, &id, None).await;
    let out = env.dir.join("out");
    std::fs::create_dir_all(&out).unwrap();
    std::fs::write(out.join("README.txt"), "keep").unwrap();
    guarded(
        async {
            exec(&c, &format!("CREATE SCHEMA {schema}; CREATE TABLE {schema}.a(id serial PRIMARY KEY, v text); CREATE TABLE {schema}.b(id int); INSERT INTO {schema}.a(v) SELECT 'v' || g FROM generate_series(1, 100) g")).await;
            // Backup of one table, compressed, keep 1.
            let mut t = task(&id, Action::Backup { database: dbname.clone(), schema: Some(schema.clone()), tables: Some(vec!["a".into()]), structure_only: false, redis_db: None, pattern: None, gzip: true }, &out, "{conn}_{db}_{yyyyMMdd_HHmm}.sql", Retention::Count { n: 1 });
            t.name = "pg".into();
            let mut outputs = Vec::new();
            execute_kept(&env, &t, &mut outputs, T0).await;
            let o = execute_kept(&env, &t, &mut outputs, T0 + MIN).await;
            assert_eq!(o.deleted.len(), 1);
            assert_eq!(o.rows, Some(100));
            let dump = read_maybe_gz(&o.files[0].path);
            assert!(dump.contains("CREATE TABLE") && dump.contains("v100") && !dump.contains(".b ") && !dump.contains("\"b\""), "{}", &dump[..dump.len().min(800)]);
            // Query result to compressed CSV.
            let e = task(&id, Action::Export { database: None, sql: format!("SELECT id, v FROM {schema}.a ORDER BY id"), format: Format::Csv, gzip: true }, &out, "{db}_a_{yyyyMMdd_HHmm}.csv", Retention::All);
            let o = execute(&env, &e, &[], T0).await.unwrap();
            assert_eq!(o.rows, Some(100));
            assert_eq!(read_maybe_gz(&o.files[0].path).lines().count(), 101);
            // A script file: rows changed.
            let script = env.dir.join("job.sql");
            std::fs::write(&script, format!("INSERT INTO {schema}.a(v) SELECT 'x' FROM generate_series(1, 5);\nUPDATE {schema}.a SET v = 'y' WHERE id <= 3;\n")).unwrap();
            let mut s = task(&id, Action::Script { database: None, source: ScriptSource::File { path: script.display().to_string() }, continue_on_error: false, confirmed_hash: None, dangers: vec![], danger_items: vec![], require_backup: false }, &out, "", Retention::All);
            s.output = None;
            let o = execute(&env, &s, &[], T0).await.unwrap();
            assert_eq!((o.rows, o.affected), (Some(2), Some(8)));
            assert_eq!(std::fs::read_to_string(out.join("README.txt")).unwrap(), "keep");
            // A wrong saved password: the run fails and the password is nowhere in the error.
            if !pw_text.is_empty() {
                let mut bad = cfg.clone();
                bad.name = "pg wrong".into();
                let bad_id = add(&env, bad, Some("Wrong-Secret-4711".into())).await;
                let mut b = e.clone();
                b.conn_id = bad_id;
                let err = execute(&env, &b, &[], T0).await.unwrap_err();
                let text = format!("{err:?}");
                assert!(!text.contains("Wrong-Secret-4711"), "{text}");
                // (The test password equals the user name, which the server message names.)
            }
        },
        async {
            exec(&c, &format!("DROP SCHEMA IF EXISTS {schema} CASCADE")).await;
            let _ = c.close().await;
        },
    )
    .await;
}

// ---- MySQL -----------------------------------------------------------------------------------

fn mysql_from_env() -> Option<(ConnectionConfig, Option<String>)> {
    let url = std::env::var("TEST_MYSQL_URL")
        .ok()
        .filter(|u| !u.is_empty())?;
    let (base, _) = url.split_once('?').unwrap_or((&url, ""));
    let opts = mysql_async::Opts::from_url(base).expect("TEST_MYSQL_URL");
    let mut cfg = config(DbKind::Mysql);
    cfg.host = Some(opts.ip_or_hostname().to_owned());
    cfg.port = Some(opts.tcp_port());
    cfg.user = opts.user().map(str::to_owned);
    cfg.database = Some(opts.db_name().unwrap_or("dbclient").to_owned());
    Some((cfg, opts.pass().map(str::to_owned)))
}

#[tokio::test]
async fn mysql_backup_export_script() {
    let Some((cfg, pw)) = mysql_from_env() else {
        eprintln!("TEST_MYSQL_URL not set; skipped");
        return;
    };
    let env = env();
    let db = cfg.database.clone().unwrap();
    let id = add(&env, cfg, pw).await;
    let table = format!("sched_test_{}", suffix());
    let c = relational(&env, &id, Some(&db)).await;
    let out = env.dir.join("out");
    std::fs::create_dir_all(&out).unwrap();
    guarded(
        async {
            exec(&c, &format!("CREATE TABLE {table}(id INT PRIMARY KEY, name VARCHAR(20))")).await;
            exec(&c, &format!("INSERT INTO {table} VALUES (1,'一'),(2,'二'),(3,'三')")).await;
            // Structure only, one table.
            let t = task(&id, backup(&db, Some(vec![&table]), true, false), &out, "{db}_{yyyyMMdd_HHmm}.sql", Retention::All);
            let o = execute(&env, &t, &[], T0).await.unwrap();
            let text = read_maybe_gz(&o.files[0].path);
            assert!(text.contains(&format!("CREATE TABLE `{table}`")) && !text.contains("INSERT INTO"), "{text}");
            // Whole data of that table.
            let t = task(&id, backup(&db, Some(vec![&table]), false, true), &out, "{db}_full_{yyyyMMdd_HHmm}.sql", Retention::All);
            let o = execute(&env, &t, &[], T0).await.unwrap();
            assert!(read_maybe_gz(&o.files[0].path).contains("'二'"));
            // Excel.
            let x = task(&id, Action::Export { database: Some(db.clone()), sql: format!("SELECT * FROM {table}"), format: Format::Xlsx, gzip: false }, &out, "{db}_{yyyyMMdd_HHmm}.xlsx", Retention::All);
            let o = execute(&env, &x, &[], T0).await.unwrap();
            assert_eq!(o.rows, Some(3));
            assert!(std::fs::read(&o.files[0].path).unwrap().starts_with(b"PK"));
            // Script, going on after an error.
            let script = env.dir.join("job.sql");
            std::fs::write(&script, format!("UPDATE {table} SET name = 'x' WHERE id < 3;\nINSERT INTO {table} VALUES (1, 'dup');\nDELETE FROM {table} WHERE id = 3;\n")).unwrap();
            let mut s = task(&id, Action::Script { database: Some(db.clone()), source: ScriptSource::File { path: script.display().to_string() }, continue_on_error: true, confirmed_hash: None, dangers: vec![], danger_items: vec![], require_backup: false }, &out, "", Retention::All);
            s.output = None;
            let o = execute(&env, &s, &[], T0).await.unwrap();
            assert_eq!((o.rows, o.affected), (Some(2), Some(3)));
            assert!(o.notes.iter().any(|n| n.contains("跳过了 1 条")), "{:?}", o.notes);
        },
        async {
            exec(&c, &format!("DROP TABLE IF EXISTS {table}")).await;
            let _ = c.close().await;
        },
    )
    .await;
}

// ---- MongoDB ---------------------------------------------------------------------------------

#[tokio::test]
async fn mongo_backup_one_file_per_collection() {
    let Some(url) = std::env::var("TEST_MONGO_URL")
        .ok()
        .filter(|u| !u.is_empty())
    else {
        eprintln!("TEST_MONGO_URL not set; skipped");
        return;
    };
    let env = env();
    let (uri, pw) = db_client_lib::drivers::mongodb::split_uri_password(&url);
    let mut cfg = config(DbKind::Mongodb);
    cfg.uri = Some(uri);
    let id = add(&env, cfg, pw).await;
    let dbname = format!("dbclient_sched_{}", suffix());
    let conn = env.state.open_dedicated(&id, None).await.unwrap();
    let doc = conn.document().unwrap().clone();
    let out = env.dir.join("out");
    std::fs::create_dir_all(&out).unwrap();
    std::fs::write(
        out.join(format!("{dbname}_other_20000101.jsonl")),
        "foreign",
    )
    .unwrap();
    guarded(
        async {
            for i in 0..5 {
                doc.insert(
                    &dbname,
                    "users",
                    &format!(r#"{{"n": {i}, "name": "用户{i}"}}"#),
                )
                .await
                .unwrap();
            }
            for i in 0..3 {
                doc.insert(
                    &dbname,
                    "events",
                    &format!(r#"{{"at": {{"$date": "2026-12-0{}T00:00:00Z"}}}}"#, i + 1),
                )
                .await
                .unwrap();
            }
            let t = task(
                &id,
                backup(&dbname, None, false, true),
                &out,
                "{db}_{coll}_{yyyyMMdd}.jsonl",
                Retention::Count { n: 1 },
            );
            let mut outputs = Vec::new();
            execute_kept(&env, &t, &mut outputs, T0).await;
            let o = execute_kept(&env, &t, &mut outputs, T0 + 86_400).await;
            assert_eq!(o.rows, Some(8));
            let mut groups: Vec<&str> = o.files.iter().map(|f| f.group.as_str()).collect();
            groups.sort();
            assert_eq!(groups, ["events", "users"]);
            assert_eq!(o.deleted.len(), 2, "the day before, one per collection");
            let users = o.files.iter().find(|f| f.group == "users").unwrap();
            let text = read_maybe_gz(&users.path);
            assert_eq!(text.lines().count(), 5);
            assert!(text.contains("用户4") && text.contains("$oid"), "{text}");
            assert_eq!(
                std::fs::read_to_string(out.join(format!("{dbname}_other_20000101.jsonl")))
                    .unwrap(),
                "foreign"
            );
            assert_eq!(names(&out).len(), 3);
        },
        async {
            if let Some(client) = doc.mongo_client() {
                let _ = client.database(&dbname).drop().await;
            }
            let _ = conn.base().close().await;
        },
    )
    .await;
}

// ---- Redis -----------------------------------------------------------------------------------

#[tokio::test]
async fn redis_backup_in_dump_format() {
    use redis::IntoConnectionInfo;
    let Some(url) = std::env::var("TEST_REDIS_URL")
        .ok()
        .filter(|u| !u.is_empty())
    else {
        eprintln!("TEST_REDIS_URL not set; skipped");
        return;
    };
    let info = url.as_str().into_connection_info().unwrap();
    let (host, port) = match info.addr() {
        redis::ConnectionAddr::Tcp(h, p) => (h.clone(), *p),
        other => panic!("{other:?}"),
    };
    let s = info.redis_settings();
    let db = s.db() as u32;
    let mut cfg = config(DbKind::Redis);
    cfg.host = Some(host);
    cfg.port = Some(port);
    cfg.user = s.username().map(str::to_owned);
    let env = env();
    let id = add(&env, cfg, s.password().map(str::to_owned)).await;
    let prefix = format!("dbclient-test:{}", suffix());
    let conn = env.state.open_dedicated(&id, None).await.unwrap();
    let kv = conn.key_value().unwrap().clone();
    let out = env.dir.join("out");
    std::fs::create_dir_all(&out).unwrap();
    guarded(
        async {
            for i in 0..5 {
                kv.command(db, &format!("SET {prefix}:k{i} v{i}"))
                    .await
                    .unwrap();
            }
            kv.command(db, &format!("HSET {prefix}:h a 1 b 2"))
                .await
                .unwrap();
            let t = task(
                &id,
                Action::Backup {
                    database: String::new(),
                    schema: None,
                    tables: None,
                    structure_only: false,
                    redis_db: Some(db),
                    pattern: Some(format!("{prefix}:*")),
                    gzip: false,
                },
                &out,
                "{conn}_{db}_{yyyyMMdd_HHmmss}.jsonl",
                Retention::All,
            );
            let o = execute(&env, &t, &[], T0).await.unwrap();
            assert_eq!(o.rows, Some(6));
            assert!(
                o.files[0].path.contains(&format!("_db{db}_")),
                "{}",
                o.files[0].path
            );
            let text = read_maybe_gz(&o.files[0].path);
            assert_eq!(text.lines().count(), 7, "header + 6 keys");
            assert!(
                text.contains("\"dump\""),
                "{}",
                text.lines().nth(1).unwrap()
            );
        },
        async {
            for i in 0..5 {
                let _ = kv.command(db, &format!("UNLINK {prefix}:k{i}")).await;
            }
            let _ = kv.command(db, &format!("UNLINK {prefix}:h")).await;
            let _ = conn.base().close().await;
        },
    )
    .await;
}

// ---- A full disk ---------------------------------------------------------------------------

#[tokio::test]
#[ignore]
async fn disk_full_leaves_no_file() {
    // A 24 MiB RAM disk (48 * 1024 sectors of 512 bytes), mounted under /Volumes.
    let dev = std::process::Command::new("hdiutil")
        .args(["attach", "-nomount", "ram://49152"])
        .output()
        .expect("hdiutil");
    let dev = String::from_utf8_lossy(&dev.stdout).trim().to_owned();
    assert!(dev.starts_with("/dev/disk"), "{dev}");
    let vol = format!("dbclient-full-{}", suffix());
    let ok = std::process::Command::new("diskutil")
        .args(["erasevolume", "HFS+", &vol, &dev])
        .status()
        .unwrap()
        .success();
    let mount = PathBuf::from("/Volumes").join(&vol);
    let env = env();
    guarded(
        async {
            assert!(ok, "diskutil erasevolume");
            // A SQLite file elsewhere with ~40 MiB of text.
            let db = env.dir.join("big.sqlite");
    std::fs::write(&db, b"").unwrap();
            let mut cfg = config(DbKind::Sqlite);
            cfg.file_path = Some(db.display().to_string());
            let id = add(&env, cfg, None).await;
            let c = relational(&env, &id, None).await;
            exec(&c, "CREATE TABLE big(v TEXT)").await;
            exec(&c, "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 400000) INSERT INTO big SELECT printf('%0100d', i) FROM n").await;
            let _ = c.close().await;
            let free = run::free_space(&mount).unwrap();
            assert!(free > run::MIN_FREE_BYTES, "{free}");
            let t = task(&id, Action::Export { database: None, sql: "SELECT v FROM big".into(), format: Format::Csv, gzip: false }, &mount, "big_{yyyyMMdd_HHmm}.csv", Retention::All);
            let e = execute(&env, &t, &[], T0).await.unwrap_err();
            assert_eq!(e.code.as_deref(), Some("DISK_FULL"), "{e:?}");
            assert!(e.message.contains("磁盘空间不够"), "{e:?}");
            let left: Vec<String> = names(&mount).into_iter().filter(|n| !n.starts_with(".fseventsd") && !n.starts_with(".Trashes") && !n.starts_with(".Spotlight")).collect();
            assert!(left.is_empty(), "nothing left behind: {left:?}");
        },
        async {
            let _ = std::process::Command::new("hdiutil").args(["detach", &dev, "-force"]).status();
        },
    )
    .await;
}

/// 1.15 wrote the collections `Foo` and `foo` into one file and recorded it under both names;
/// the first run after the update, on the same day, must not delete what it just wrote.
#[tokio::test]
async fn mongo_names_that_differ_in_case_survive_the_update() {
    let Some(url) = std::env::var("TEST_MONGO_URL").ok().filter(|u| !u.is_empty()) else {
        eprintln!("TEST_MONGO_URL not set; skipped");
        return;
    };
    let env = env();
    let (uri, pw) = db_client_lib::drivers::mongodb::split_uri_password(&url);
    let mut cfg = config(DbKind::Mongodb);
    cfg.uri = Some(uri);
    let id = add(&env, cfg, pw).await;
    let dbname = format!("dbclient_sched_{}", suffix());
    let conn = env.state.open_dedicated(&id, None).await.unwrap();
    let doc = conn.document().unwrap().clone();
    let out = env.dir.join("out");
    std::fs::create_dir_all(&out).unwrap();
    guarded(
        async {
            for (c, n) in [("Foo", 3), ("foo", 5), ("bar", 1)] {
                for i in 0..n {
                    doc.insert(&dbname, c, &format!(r#"{{"n": {i}}}"#)).await.unwrap();
                }
            }
            let t = task(&id, backup(&dbname, None, false, false), &out, "{db}_{coll}_{yyyyMMdd}.jsonl", Retention::Count { n: 1 });
            let mut outputs = Vec::new();
            let first = execute_kept(&env, &t, &mut outputs, T0).await;
            // As 1.15 left it: both names recorded for the one file.
            for f in outputs.iter_mut() {
                let plain = f.path.replace(" (2)", "");
                if plain != f.path {
                    std::fs::remove_file(&f.path).unwrap();
                    f.path = plain;
                }
            }
            assert_eq!(first.files.len(), 3);
            let rows = |o: &Outcome| {
                let mut v: Vec<(String, usize)> =
                    o.files.iter().map(|f| (f.group.clone(), std::fs::read_to_string(&f.path).map_or(0, |s| s.lines().count()))).collect();
                v.sort();
                v
            };
            let want = [("Foo".to_owned(), 3), ("bar".to_owned(), 1), ("foo".to_owned(), 5)];
            let o = execute_kept(&env, &t, &mut outputs, T0 + 300).await;
            assert_eq!(rows(&o), want, "{o:?}");
            let o = execute_kept(&env, &t, &mut outputs, T0 + 86_400).await;
            assert_eq!(rows(&o), want, "{o:?}");
            assert_eq!(names(&out).len(), 3, "{:?}", names(&out));
        },
        async {
            if let Some(client) = doc.mongo_client() {
                let _ = client.database(&dbname).drop().await;
            }
            let _ = conn.base().close().await;
        },
    )
    .await;
}
