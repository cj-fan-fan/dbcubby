//! A connection pointed at another database while something is being done with it: what was
//! worked out for one place is never carried out in another, and a backup never holds another
//! place's data. Two SQLite files stand for the two places; each test looks at the rows of both.
//!
//! Nothing outside a temporary folder is touched.
#![allow(clippy::disallowed_methods)]

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use db_client_lib::backup::before::Choice;
use db_client_lib::commands::connections::{save_in, SecretInput};
use db_client_lib::commands::{data_diff, design, schema_diff};
use db_client_lib::schedule::{model::Task, run, time::LocalTz};
use db_client_lib::ssh::known_hosts::KnownHosts;
use db_client_lib::ssh::SshEnv;
use db_client_lib::state::AppState;
use db_client_lib::store::config::{ConfigStore, ConnectionConfig, Environment};
use db_client_lib::store::favorites::Favorites;
use db_client_lib::store::history::History;
use db_client_lib::store::secrets::Secrets;
use db_client_lib::store::settings::Settings;
use db_client_lib::transfer::job::Job;
use serde_json::json;

struct Env {
    state: Arc<AppState>,
    dir: PathBuf,
}

impl Drop for Env {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Rows enough that backing them up takes a while.
const MANY: u32 = 60_000;

impl Env {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("win_moved_{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = ConfigStore::load(&dir).unwrap();
        let secrets = Secrets::dev_file(dir.join("passwords.json"));
        let ssh = Arc::new(SshEnv::new(KnownHosts { read_only: vec![], app_file: dir.join("known_hosts") }));
        let settings = Settings::load(&dir);
        let history = History::open(&dir, settings.clone()).unwrap();
        let state = Arc::new(AppState::new(store, secrets, ssh, history, Favorites::load(&dir), settings));
        Env { state, dir }
    }

    /// A database whose rows say whose they are: `t` with `rows`, `u` with 3.
    fn db(&self, label: &str, rows: u32) -> String {
        let p = self.dir.join(format!("{label}.sqlite"));
        rusqlite::Connection::open(&p)
            .unwrap()
            .execute_batch(&format!(
                "create table t(id integer primary key, v text, pad text);
                 with recursive n(i) as (select 1 union all select i+1 from n where i<{rows}) insert into t select i, '{label}', hex(randomblob(200)) from n;
                 create table u(id integer primary key, v text); insert into u values (1,'{label}'),(2,'{label}'),(3,'{label}');"
            ))
            .unwrap();
        p.display().to_string()
    }

    async fn save(&self, c: &ConnectionConfig) -> ConnectionConfig {
        save_in(&self.state, c.clone(), None, SecretInput::default()).await.unwrap()
    }

    async fn add(&self, name: &str, file: &str) -> ConnectionConfig {
        let c = serde_json::from_value(json!({
            "id": "", "name": name, "kind": "sqlite", "environment": "dev", "filePath": file, "savePassword": false
        }));
        self.save(&c.unwrap()).await
    }

    /// Points `c` at `file` (production) as soon as a backup is being written.
    async fn move_during_backup(&self, c: &ConnectionConfig, file: &str) {
        let tmp = self.state.backups.store.tmp_dir();
        for _ in 0..20_000 {
            // (Not the small files the store writes the same way.) The file's own size: on Windows
            // the directory listing (`DirEntry::metadata`) says 0 while it is being written.
            let big = |f: std::fs::DirEntry| std::fs::metadata(f.path()).is_ok_and(|m| m.len() > 50_000);
            if std::fs::read_dir(&tmp).is_ok_and(|d| d.flatten().any(big)) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        self.save(&prod(&to(c, file))).await;
    }

    /// The backups of `c`, each with the file it is said to be of, and none of a place it
    /// wasn't read from.
    fn backups_of(&self, c: &ConnectionConfig) -> Vec<String> {
        let l = self.state.backups.store.list(&c.id).unwrap();
        l.into_iter().map(|e| e.origin.file.unwrap().rsplit(['/', '\\']).next().unwrap().to_owned()).collect()
    }
}

fn to(c: &ConnectionConfig, file: &str) -> ConnectionConfig {
    ConnectionConfig { file_path: Some(file.into()), ..c.clone() }
}

fn prod(c: &ConnectionConfig) -> ConnectionConfig {
    ConnectionConfig { environment: Environment::Prod, ..c.clone() }
}

fn renamed(c: &ConnectionConfig) -> ConnectionConfig {
    ConnectionConfig { name: "other name".into(), color: Some("red".into()), ..c.clone() }
}

fn count(file: &str, sql: &str) -> i64 {
    rusqlite::Connection::open(file).unwrap().query_row(sql, [], |r| r.get(0)).unwrap()
}

/// Every row of `t` and `u` is still the one made for this file.
fn untouched(file: &str, label: &str, rows: u32) -> bool {
    count(file, &format!("select count(*) from t where v='{label}'")) == i64::from(rows)
        && count(file, "select count(*) from t") == i64::from(rows)
        && count(file, &format!("select count(*) from u where v='{label}'")) == 3
}

fn side(id: &str) -> db_client_lib::schema_diff::model::Side {
    serde_json::from_value(json!({"connId": id, "database": "main"})).unwrap()
}

fn code<T: std::fmt::Debug>(r: Result<T, db_client_lib::error::DbError>) -> String {
    let e = r.unwrap_err();
    e.code.clone().unwrap_or(e.message)
}

struct Pair {
    env: Env,
    src: String,
    a: String,
    b: String,
    s: ConnectionConfig,
    t: ConnectionConfig,
    rows: u32,
}

/// Source and target connections, and a third place, `b`.
async fn pair(rows: u32) -> Pair {
    let env = Env::new();
    let (src, a, b) = (env.db("src", rows), env.db("a", rows), env.db("b", rows));
    let (s, t) = (env.add("s", &src).await, env.add("t", &a).await);
    Pair { env, src, a, b, s, t, rows }
}

async fn compare_data(p: &Pair) -> (data_diff::DataDiffs, String) {
    let diffs = data_diff::DataDiffs::new(p.env.dir.join("work"));
    let opts = serde_json::from_value(json!({"tables": [{"name": "t", "ignore": []}], "trimTrailing": false})).unwrap();
    let r = data_diff::compare_in(&p.env.state, &diffs, side(&p.s.id), side(&p.t.id), opts, &Job::quiet()).await.unwrap();
    (diffs, r.id)
}

/// `src` has a table and a column the target lacks, the target one to drop.
async fn compare_schema(p: &Pair) -> (schema_diff::SchemaDiffs, serde_json::Value) {
    for (f, sql) in [(&p.src, "create table if not exists extra_src(x)"), (&p.a, "create table if not exists extra(x)"), (&p.b, "create table if not exists extra(x)")] {
        rusqlite::Connection::open(f).unwrap().execute_batch(sql).unwrap();
    }
    let diffs = schema_diff::SchemaDiffs::default();
    let r = schema_diff::compare_in(&p.env.state, &diffs, side(&p.s.id), side(&p.t.id), serde_json::from_value(json!({})).unwrap(), vec![]).await.unwrap();
    (diffs, serde_json::to_value(&r).unwrap())
}

fn schema_request(r: &serde_json::Value, confirm: Option<&str>) -> schema_diff::ApplyRequest {
    let keys: Vec<&str> = r["objects"].as_array().unwrap().iter().filter(|o| o["status"] != "same").filter_map(|o| o["key"].as_str()).collect();
    serde_json::from_value(json!({"id": r["id"], "selection": {"objects": keys, "renames": [], "renameNames": []}, "confirm": confirm})).unwrap()
}

fn has(file: &str, table: &str) -> bool {
    count(file, &format!("select count(*) from sqlite_master where name='{table}'")) == 1
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_data_comparison_is_applied_only_where_it_was_made() {
    let p = pair(10).await;
    let st = &p.env.state;
    let (diffs, id) = compare_data(&p).await;
    let apply = async |confirm: Option<&str>| data_diff::apply_with(st, &diffs, &id, confirm.map(str::to_owned), &Job::quiet(), Choice::Auto).await;
    // The target leads elsewhere; then the source does.
    p.env.save(&to(&p.t, &p.b)).await;
    assert_eq!(code(apply(None).await), "CONNECTION_CHANGED");
    p.env.save(&p.t).await;
    p.env.save(&to(&p.s, &p.b)).await;
    let e = apply(None).await.unwrap_err();
    assert_eq!(e.code.as_deref(), Some("CONNECTION_CHANGED"));
    assert!(e.message.contains('s') && e.message.contains("请重新对比"), "{e:?}");
    p.env.save(&p.s).await;
    assert!(untouched(&p.a, "a", 10) && untouched(&p.b, "b", 10) && untouched(&p.src, "src", 10));
    assert!(p.env.backups_of(&p.t).is_empty());
    // Production by now: its name has to be typed.
    p.env.save(&prod(&p.t)).await;
    assert!(code(apply(None).await).contains("生产"));
    assert!(untouched(&p.a, "a", 10));
    // Only the name and colour: goes on.
    p.env.save(&renamed(&p.t)).await;
    p.env.save(&ConnectionConfig { name: "source".into(), ..p.s.clone() }).await;
    let r = apply(None).await.unwrap();
    assert!(r.outcome.ok && r.after.is_some(), "{r:?}");
    assert_eq!(count(&p.a, "select count(*) from t where v='src'"), 10);
    assert!(untouched(&p.b, "b", 10));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_schema_comparison_is_applied_only_where_it_was_made() {
    let p = pair(10).await;
    let st = &p.env.state;
    let (diffs, r) = compare_schema(&p).await;
    let apply = async |confirm: Option<&str>| schema_diff::apply_with(st, &diffs, schema_request(&r, confirm), Choice::Auto).await;
    let same = |f: &str| has(f, "extra") && !has(f, "extra_src");
    p.env.save(&to(&p.t, &p.b)).await;
    assert_eq!(code(apply(None).await), "CONNECTION_CHANGED");
    p.env.save(&p.t).await;
    p.env.save(&to(&p.s, &p.b)).await;
    assert_eq!(code(apply(None).await), "CONNECTION_CHANGED");
    p.env.save(&p.s).await;
    assert!(same(&p.a) && same(&p.b));
    p.env.save(&prod(&p.t)).await;
    assert!(code(apply(None).await).contains("生产"));
    assert!(same(&p.a));
    p.env.save(&renamed(&p.t)).await;
    let r = apply(None).await.unwrap();
    assert!(r.outcome.ok && r.after.is_some(), "{r:?}");
    assert!(!has(&p.a, "extra") && has(&p.a, "extra_src") && same(&p.b));
}

/// Confirmed, and then the connection changes while the backup is made: nothing is written
/// anywhere, and the backup that is left is of the place it was read from.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_change_during_the_backup_stops_a_data_sync() {
    let p = pair(MANY).await;
    let (diffs, id) = compare_data(&p).await;
    let job = Job::quiet();
    let (r, ()) = tokio::join!(
        data_diff::apply_with(&p.env.state, &diffs, &id, None, &job, Choice::Auto),
        p.env.move_during_backup(&p.t, &p.b)
    );
    assert_eq!(code(r), "CONNECTION_CHANGED");
    assert!(untouched(&p.a, "a", p.rows) && untouched(&p.b, "b", p.rows));
    assert_eq!(p.env.backups_of(&p.t), ["a.sqlite"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_change_during_the_backup_stops_a_schema_sync() {
    let p = pair(MANY).await;
    rusqlite::Connection::open(&p.src).unwrap().execute_batch("alter table t drop column pad").unwrap();
    let (diffs, r) = compare_schema(&p).await;
    let (r, ()) = tokio::join!(
        schema_diff::apply_with(&p.env.state, &diffs, schema_request(&r, None), Choice::Auto),
        p.env.move_during_backup(&p.t, &p.b)
    );
    assert_eq!(code(r), "CONNECTION_CHANGED");
    for f in [&p.a, &p.b] {
        assert!(has(f, "extra") && !has(f, "extra_src"));
        assert_eq!(count(f, "select count(*) from pragma_table_info('t')"), 3);
    }
    assert_eq!(p.env.backups_of(&p.t), ["a.sqlite"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_change_during_the_backup_stops_dropping_a_table() {
    for kind in ["drop", "truncate"] {
        let p = pair(MANY).await;
        let table = serde_json::from_value(json!({"database": "main", "schema": null, "name": "t"})).unwrap();
        let op = serde_json::from_value(json!({ "kind": kind })).unwrap();
        let (r, ()) = tokio::join!(
            design::op_run_with(&p.env.state, &p.t.id, &table, &op, Choice::Auto),
            p.env.move_during_backup(&p.t, &p.b)
        );
        assert_eq!(code(r), "CONNECTION_CHANGED");
        assert!(untouched(&p.a, "a", p.rows) && untouched(&p.b, "b", p.rows), "{kind}");
        assert_eq!(p.env.backups_of(&p.t), ["a.sqlite"]);
    }
}

/// A scheduled script whose connection changes between two of its statements: it stops there,
/// whatever the task allows, and says what has run.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_scheduled_script_stops_when_its_connection_changes() {
    for (go_on, require) in [(false, true), (true, true), (false, false), (true, false)] {
        for later in ["UPDATE u SET v='changed';", "UPDATE t SET pad='changed';"] {
            let p = pair(10).await;
            let f = p.env.dir.join("s.sql");
            let slow = "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 12000000) SELECT count(*) FROM n;";
            std::fs::write(&f, format!("UPDATE t SET v='changed';\n{slow}\n{later}\nDELETE FROM u;\n")).unwrap();
            let task: Task = serde_json::from_value(json!({"id": "x", "name": "x", "enabled": true, "connId": p.t.id,
                "action": {"type": "script", "source": {"type": "file", "path": f.display().to_string()}, "continueOnError": go_on, "requireBackup": require},
                "schedule": {"type": "daily", "hour": 1, "minute": 0}}))
            .unwrap();
            std::fs::create_dir_all(p.env.dir.join("tmp")).unwrap();
            let ctx = run::RunCtx { task: &task, outputs: &[], started: 1_780_000_000, tz: &LocalTz::current(), job: Job::quiet(), temp_dir: p.env.dir.join("tmp") };
            let change = async {
                while count(&p.a, "select count(*) from t where v='changed'") == 0 {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                p.env.save(&prod(&to(&p.t, &p.b))).await;
            };
            let (r, ()) = tokio::join!(run::execute(&p.env.state, &ctx), change);
            let e = r.map(|o| o.notes).unwrap_err();
            assert_eq!(e.code.as_deref(), Some("CONNECTION_CHANGED"), "{e:?}");
            assert!(e.message.contains("第 3 条") && e.hint.as_deref().unwrap_or_default().contains("2 条"), "{e:?}");
            assert_eq!(count(&p.a, "select count(*) from u where v='a'"), 3, "{later} ran");
            assert_eq!(count(&p.a, "select count(*) from t where pad='changed'"), 0, "{later} ran");
            assert!(untouched(&p.b, "b", 10));
            assert_eq!(p.env.backups_of(&p.t), ["a.sqlite"]);
            let e = &p.env.state.backups.store.list(&p.t.id).unwrap()[0];
            assert_eq!(e.tables.iter().map(|t| (t.name.as_str(), t.rows)).collect::<Vec<_>>(), [("t", 10)]);
        }
    }
}

// >>> not there before
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_page_is_told_that_a_connection_changed() {
    let p = pair(3).await;
    let (diffs, id) = compare_data(&p).await;
    let moved = async || data_diff::moved_in(&p.env.state, &diffs, &id).await.unwrap();
    assert!(!moved().await);
    p.env.save(&prod(&renamed(&p.t))).await;
    assert!(!moved().await);
    p.env.save(&to(&p.t, &p.b)).await;
    assert!(moved().await);
    p.env.save(&p.t).await;
    assert!(!moved().await);
    p.env.save(&to(&p.s, &p.b)).await;
    assert!(moved().await);
    p.env.state.store.remove(&p.s.id).await.unwrap();
    assert!(moved().await);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_change_during_the_backup_stops_an_import() {
    let p = pair(MANY).await;
    let csv = p.env.dir.join("in.csv");
    std::fs::write(&csv, "id,v\n1,new\n").unwrap();
    for mode in ["truncate", "upsert"] {
        p.env.save(&p.t).await;
        let req = serde_json::from_value(json!({
            "file": {"path": csv.display().to_string(), "format": "csv"},
            "target": {"database": "main", "schema": null, "name": "t"},
            "mode": mode, "mapping": [], "sourceColumns": ["id", "v"], "onError": "rollback"
        }))
        .unwrap_or_else(|e| panic!("{e}"));
        let (r, ()) = tokio::join!(
            db_client_lib::commands::transfer::import_ready(&p.env.state, &p.t.id, None, &req, Choice::Auto, None),
            p.env.move_during_backup(&p.t, &p.b)
        );
        assert_eq!(r.err().and_then(|e| e.code).as_deref(), Some("CONNECTION_CHANGED"));
        assert!(untouched(&p.a, "a", p.rows) && untouched(&p.b, "b", p.rows));
    }
    assert_eq!(p.env.backups_of(&p.t), ["a.sqlite", "a.sqlite"]);
}
// <<<
