//! 1.12.0 files read by 1.11.0 (going back a version must keep working).
//!
//! What 1.12.0 changed: `settings.json` (new optional `backup` object), `agent/activity.sqlite`
//! (new nullable column `backup_id`), the merged keychain item (new key `#backup-key`), and the
//! new `backups/` directory 1.11.0 doesn't know about.
//!
//! `older_structs_read_new_files` checks with 1.11.0's definitions (copied below as they were in
//! 1.11.0). The real check with 1.11.0's code: `DBC_COMPAT_OUT=<dir> cargo test --test
//! compat_1_11 write_fixture -- --ignored` writes a data directory, 1.11.0's code is run on it
//! (see docs/backup.md「兼容」), then `DBC_COMPAT_VERIFY=<dir> … verify_fixture -- --ignored`
//! checks that 1.12.0 still opens its backups with the key 1.11.0 kept.

use std::path::Path;
use std::sync::Arc;

use db_client_lib::agent::log::{ActivityQuery, NewActivity, Outcome};
use db_client_lib::agent::Agent;
use db_client_lib::backup::before::Choice;
use db_client_lib::commands::query::execute_with;
use db_client_lib::drivers::DbKind;
use db_client_lib::ssh::known_hosts::KnownHosts;
use db_client_lib::ssh::SshEnv;
use db_client_lib::state::AppState;
use db_client_lib::store::config::{ConfigStore, ConnectionConfig};
use db_client_lib::store::favorites::Favorites;
use db_client_lib::store::history::History;
use db_client_lib::store::secrets::Secrets;
use db_client_lib::store::settings::Settings;
use serde::Deserialize;

/// 1.11.0's `AppSettings`: every field it had, with its serde attributes. The field
/// types it shares with 1.12.0 did not change.
#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
#[allow(dead_code)]
struct AppSettings111 {
    history_max_entries: u32,
    history_max_days: u32,
    preview_before_save: bool,
    auto_snapshot: bool,
    confirm_dangerous_all: bool,
    placeholders: bool,
    schedule_missed: db_client_lib::schedule::engine::MissedPolicy,
    schedule_notify: bool,
    agent: db_client_lib::store::settings::AgentSettings,
    language: db_client_lib::i18n::LangPref,
}

/// 1.11.0's statements on the activity log (its `agent/log.rs`), as it runs them.
const INSERT_111: &str = "INSERT INTO activity (at, client, conn_id, conn_name, kind, database, tool, statement, \
     outcome, rows, elapsed_ms, decision, final_statement, message, made) \
     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)";
const SELECT_111: &str = "SELECT id, at, client, conn_id, conn_name, kind, database, tool, statement, outcome, \
     rows, elapsed_ms, decision, final_statement, message, made FROM activity \
     WHERE (?1 IS NULL OR conn_id = ?1) AND (?2 IS NULL OR client = ?2) \
       AND (?3 IS NULL OR outcome = ?3) AND (?4 IS NULL OR id < ?4) \
     ORDER BY id DESC LIMIT ?5";

/// 1.11.0's keychain item code (its `store/secrets.rs`, the development file backend):
/// the shared item is `Passwords = BTreeMap<String, String>`, read whole, changed, written
/// whole. Copied here so `cargo test` runs the old version's own read–modify–write on a file
/// 1.12.0 wrote.
mod v111 {
    use std::collections::BTreeMap;
    use std::path::PathBuf;

    type Passwords = BTreeMap<String, String>;

    pub struct Secrets {
        pub path: PathBuf,
    }

    impl Secrets {
        fn load(&self) -> Passwords {
            match std::fs::read(&self.path) {
                Ok(bytes) => serde_json::from_slice(&bytes).expect("1.11.0 refuses an item it can't parse"),
                Err(_) => Passwords::new(),
            }
        }
        fn store(&self, next: Passwords) {
            std::fs::write(&self.path, serde_json::to_vec(&next).unwrap()).unwrap();
        }
        pub fn set_password(&self, connection_id: &str, password: &str) {
            let mut next = self.load();
            next.insert(connection_id.to_owned(), password.to_owned());
            self.store(next);
        }
        pub fn get_password(&self, connection_id: &str) -> Option<String> {
            self.load().get(connection_id).cloned()
        }
        pub fn update(&self, changes: &[(String, Option<String>)]) {
            let map = self.load();
            let mut next = map.clone();
            for (key, value) in changes {
                match value {
                    Some(v) => next.insert(key.clone(), v.clone()),
                    None => next.remove(key),
                };
            }
            if next != map {
                self.store(next);
            }
        }
        pub fn keys_of(&self, connection_id: &str) -> Vec<String> {
            let prefix = format!("{connection_id}#");
            self.load().keys().filter(|k| *k == connection_id || k.starts_with(&prefix)).cloned().collect()
        }
        pub fn delete_connection(&self, connection_id: &str) {
            let changes: Vec<_> = self.keys_of(connection_id).into_iter().map(|k| (k, None)).collect();
            self.update(&changes);
            let mut next = self.load();
            if next.remove(connection_id).is_some() {
                self.store(next);
            }
        }
    }
}

/// 1.11.0's own keychain code on 1.12.0's item: the backup key survives every write, and
/// 1.12.0 still opens its backups afterwards.
#[tokio::test]
async fn v111_secrets_keep_the_backup_key() {
    let dir = std::env::temp_dir().join(format!("n112_compat_{}", uuid::Uuid::new_v4().simple()));
    let (pg, lite) = write_new_files(&dir).await;
    let old = v111::Secrets { path: dir.join("passwords.json") };
    let key_before = old.get_password("#backup-key").expect("1.12.0 wrote its key");
    old.set_password(&pg, "changed in 1.11.0");
    old.set_password("other-conn", "x");
    old.update(&[("other-conn#ssh".into(), Some("y".into())), ("other-conn".into(), None)]);
    old.delete_connection(&pg);
    assert_eq!(old.get_password("#backup-key").as_deref(), Some(key_before.as_str()), "the key is still there, unchanged");
    // 1.12.0 started once with these settings (the copy in policy.json follows them), then
    // 1.11.0 saves its settings: the `backup` object goes.
    drop(state_at(&dir));
    let raw: serde_json::Value = serde_json::from_slice(&std::fs::read(dir.join("settings.json")).unwrap()).unwrap();
    let mut obj = raw.as_object().unwrap().clone();
    assert!(obj.remove("backup").is_some());
    std::fs::write(dir.join("settings.json"), serde_json::to_vec(&obj).unwrap()).unwrap();
    // Back on 1.12.0: the limits come back from policy.json, the backups open.
    let state = state_at(&dir);
    assert_eq!(state.settings.get().backup.max_total_mb, 4096, "the raised limit survives the round trip");
    assert!(state.settings.get().backup.intro_seen);
    let list = state.backups.store.list(&lite).unwrap();
    assert_eq!(list.len(), 1);
    let mut r = state.backups.store.open(&list[0]).unwrap();
    let mut n = 0;
    while r.next().unwrap().is_some() {
        n += 1;
    }
    assert!(n > 1);
    drop((r, state)); // Windows deletes no file that is open.
    std::fs::remove_dir_all(&dir).unwrap();
}

fn state_at(dir: &Path) -> AppState {
    let store = ConfigStore::load(dir).unwrap();
    let secrets = Secrets::dev_file(dir.join("passwords.json"));
    let ssh = Arc::new(SshEnv::new(KnownHosts { read_only: vec![], app_file: dir.join("known_hosts") }));
    let settings = Settings::load(dir);
    let history = History::open(dir, settings.clone()).unwrap();
    let favorites = Favorites::load(dir);
    AppState::new(store, secrets, ssh, history, favorites, settings)
}

/// A data directory as 1.12.0 leaves it: settings with backup limits, an activity entry with
/// a backup, a saved password next to the backup key, a backup.
async fn write_new_files(dir: &Path) -> (String, String) {
    std::fs::create_dir_all(dir).unwrap();
    let state = state_at(dir);
    let mut s = state.settings.get();
    s.backup.max_total_mb = 4096;
    s.backup.intro_seen = true;
    s.history_max_days = 33;
    state.settings.set(s).unwrap();

    // A PostgreSQL profile with a saved password (it is never connected to here).
    let pg: ConnectionConfig = serde_json::from_value(serde_json::json!({
        "name": "n112_pg", "kind": DbKind::Postgres, "host": "localhost", "savePassword": true
    }))
    .unwrap();
    let pg = state.store.upsert(pg).await.unwrap();
    state.secrets.set_password(&pg.id, "n112-pw").unwrap();
    // A SQLite profile and a backup of it (this creates the backup key).
    let file = dir.join("n112_compat.sqlite");
    rusqlite::Connection::open(&file).unwrap().execute_batch("CREATE TABLE t (id INTEGER PRIMARY KEY, v TEXT); INSERT INTO t VALUES (1, 'n112_canary_compat');").unwrap();
    let lite: ConnectionConfig = serde_json::from_value(serde_json::json!({
        "name": "n112_lite", "kind": DbKind::Sqlite, "filePath": file.to_string_lossy()
    }))
    .unwrap();
    let lite = state.store.upsert(lite).await.unwrap();
    let sid = state.open_session(&lite.id, None).await.unwrap();
    execute_with(&state, &sid, "DELETE FROM t".into(), None, None, false, None, Choice::Auto).await.unwrap();
    assert_eq!(state.backups.store.list(&lite.id).unwrap().len(), 1);

    // schedules.json: a script task with 1.12.0's "don't run what can't be backed up".
    let task: db_client_lib::schedule::model::Task = serde_json::from_value(serde_json::json!({
        "id": "n112_sched", "name": "n112 nightly", "enabled": true, "connId": lite.id,
        "action": { "type": "script", "source": { "type": "file", "path": "/n112/a.sql" }, "requireBackup": true },
        "schedule": { "type": "daily", "hour": 3, "minute": 0 }
    }))
    .unwrap();
    db_client_lib::schedule::model::Store::new(dir).save_tasks(&[task]).unwrap();

    let agent = Agent::open(&dir.join("agent")).unwrap();
    agent
        .log
        .insert(NewActivity {
            client: "claude-code".into(),
            conn_id: Some(lite.id.clone()),
            conn_name: Some("n112_lite".into()),
            kind: Some(DbKind::Sqlite),
            database: None,
            tool: "request_write".into(),
            statement: Some("DELETE FROM t".into()),
            outcome: Outcome::Ok,
            rows: Some(1),
            elapsed_ms: 1.0,
            decision: None,
            final_statement: None,
            message: None,
            made: Vec::new(),
            backup_id: Some("b1".into()),
        })
        .unwrap();
    (pg.id, lite.id)
}

#[tokio::test]
async fn older_structs_read_new_files() {
    let dir = std::env::temp_dir().join(format!("n112_compat_{}", uuid::Uuid::new_v4().simple()));
    let (pg, _lite) = write_new_files(&dir).await;

    // settings.json: 1.11.0 reads its own fields and ignores `backup`.
    let raw = std::fs::read(dir.join("settings.json")).unwrap();
    assert!(String::from_utf8_lossy(&raw).contains("\"backup\""));
    let old: AppSettings111 = serde_json::from_slice(&raw).unwrap();
    assert_eq!(old.history_max_days, 33);

    // activity.sqlite: 1.11.0's own INSERT and SELECT work with the extra column.
    let db = rusqlite::Connection::open(dir.join("agent").join("activity.sqlite")).unwrap();
    db.execute(
        INSERT_111,
        rusqlite::params![db_client_lib::store::history::now_ms(), "x", None::<String>, None::<String>, None::<String>, None::<String>, "run_query", None::<String>, "ok", None::<i64>, 1.0, None::<String>, None::<String>, None::<String>, None::<String>],
    )
    .unwrap();
    let n = db
        .prepare(SELECT_111)
        .unwrap()
        .query_map(rusqlite::params![None::<String>, None::<String>, None::<String>, None::<i64>, 50], |r| r.get::<_, i64>(0))
        .unwrap()
        .count();
    assert_eq!(n, 2);
    drop(db);
    // …and 1.12.0 reads the row 1.11.0 wrote (no backup).
    let agent = Agent::open(&dir.join("agent")).unwrap();
    let rows = agent.log.list(&ActivityQuery::default()).unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows.iter().filter(|a| a.backup_id.is_some()).count(), 1);

    // The keychain item: the same operations 1.11.0 does keep `#backup-key`.
    let secrets = Secrets::dev_file(dir.join("passwords.json"));
    let has_key = || {
        let m: serde_json::Value = serde_json::from_slice(&std::fs::read(dir.join("passwords.json")).unwrap()).unwrap();
        m.to_string().contains("#backup-key")
    };
    assert!(has_key());
    assert!(!secrets.keys_of(&pg).unwrap().iter().any(|k| k.contains("backup")));
    secrets.set_password(&pg, "changed").unwrap();
    secrets.delete_connection(&pg).unwrap();
    assert!(has_key(), "deleting a connection keeps the backup key");
    drop(agent);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
#[ignore = "writes DBC_COMPAT_OUT for the run with 1.11.0's code"]
async fn write_fixture() {
    let Ok(out) = std::env::var("DBC_COMPAT_OUT") else { return };
    let (pg, lite) = write_new_files(Path::new(&out)).await;
    std::fs::write(Path::new(&out).join("ids.txt"), format!("{pg}\n{lite}\n")).unwrap();
}

#[tokio::test]
#[ignore = "checks DBC_COMPAT_VERIFY after 1.11.0's code ran on it"]
async fn verify_fixture() {
    let Ok(dir) = std::env::var("DBC_COMPAT_VERIFY") else { return };
    let dir = Path::new(&dir);
    let ids = std::fs::read_to_string(dir.join("ids.txt")).unwrap();
    let lite = ids.lines().nth(1).unwrap().to_owned();
    let state = state_at(dir);
    // The backup still opens: 1.11.0 kept the key.
    let list = state.backups.store.list(&lite).unwrap();
    assert_eq!(list.len(), 1);
    let mut r = state.backups.store.open(&list[0]).unwrap();
    let mut n = 0;
    while r.next().unwrap().is_some() {
        n += 1;
    }
    assert!(n >= 3, "head, table, rows, end");
    // The activity rows 1.11.0 added read back.
    let agent = Agent::open(&dir.join("agent")).unwrap();
    let rows = agent.log.list(&ActivityQuery::default()).unwrap();
    assert!(rows.iter().any(|a| a.client == "n111-run"), "{rows:?}");
    // Settings written by 1.11.0: its fields kept; the backup limits back to defaults.
    let s = state.settings.get();
    assert_eq!(s.history_max_days, 44);
    // The task 1.11.0 loaded and saved again: still there; the 1.12.0 setting it didn't know
    // is gone, so the task runs as before (and its record says what wasn't backed up).
    let (tasks, _) = db_client_lib::schedule::model::Store::new(dir).load();
    assert_eq!(tasks.len(), 1);
    assert!(matches!(&tasks[0].action, db_client_lib::schedule::model::Action::Script { require_backup: false, .. }), "{:?}", tasks[0].action);
    eprintln!("COMPAT ok: backup opens ({n} records), {} activity rows, backup limits after 1.11.0 saved settings: {:?}", rows.len(), s.backup);
}
