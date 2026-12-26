//! 1.13.0 files read by 1.12.0 (going back a version must keep working).
//!
//! What 1.13.0 changed: nothing in the files 1.12.0 has (`connections.json`, `settings.json`,
//! the keychain item, `agent/`, `backups/`, `schedules.json` keep their format); it adds the
//! `health/` directory (one `<connection id>.json` per checked connection), which 1.12.0 doesn't
//! know about and never opens.
//!
//! The real check, run before a release with 1.12.0's own code: `DBC_COMPAT_OUT=<dir> cargo test
//! --test compat_1_12 write_fixture -- --ignored` writes a data directory as 1.13.0 leaves it,
//! 1.12.0's code reads and changes it, then `DBC_COMPAT_VERIFY=<dir>
//! … verify_fixture -- --ignored` checks that 1.13.0 still reads everything, its health record
//! included. The health file's own forward rule (a later version's file) is tested below.

use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use db_client_lib::commands::health::run_in;
use db_client_lib::drivers::DbKind;
use db_client_lib::health::model::{HealthFile, HealthStore, Ignored, Level, Reason, Status};
use db_client_lib::ssh::known_hosts::KnownHosts;
use db_client_lib::ssh::SshEnv;
use db_client_lib::state::AppState;
use db_client_lib::store::config::{ConfigStore, ConnectionConfig};
use db_client_lib::store::favorites::Favorites;
use db_client_lib::store::history::History;
use db_client_lib::store::secrets::Secrets;
use db_client_lib::store::settings::Settings;

fn state_at(dir: &Path) -> AppState {
    let store = ConfigStore::load(dir).unwrap();
    let secrets = Secrets::dev_file(dir.join("passwords.json"));
    let ssh = Arc::new(SshEnv::new(KnownHosts { read_only: vec![], app_file: dir.join("known_hosts") }));
    let settings = Settings::load(dir);
    let history = History::open(dir, settings.clone()).unwrap();
    let favorites = Favorites::load(dir);
    AppState::new(store, secrets, ssh, history, favorites, settings)
}

fn sample_sqlite() -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../examples/sample.sqlite")
}

/// A data directory as 1.13.0 leaves it: two profiles (one with a saved password), settings,
/// and a health record (two runs and one ignored finding) for the SQLite one.
async fn write_new_files(dir: &Path) -> (String, String) {
    std::fs::create_dir_all(dir).unwrap();
    let state = state_at(dir);
    let mut s = state.settings.get();
    s.history_max_days = 33;
    state.settings.set(s).unwrap();
    let pg: ConnectionConfig = serde_json::from_value(serde_json::json!({
        "name": "n113_pg", "kind": DbKind::Postgres, "host": "localhost", "savePassword": true
    }))
    .unwrap();
    let pg = state.store.upsert(pg).await.unwrap();
    state.secrets.set_password(&pg.id, "n113-pw").unwrap();
    // A copy of the sample (never the original), with a table without a primary key.
    let file = dir.join("n113_compat.sqlite");
    std::fs::copy(sample_sqlite(), &file).unwrap();
    rusqlite::Connection::open(&file).unwrap().execute_batch("CREATE TABLE n113_nopk (a, b); INSERT INTO n113_nopk VALUES (1, 2);").unwrap();
    let lite: ConnectionConfig = serde_json::from_value(serde_json::json!({
        "name": "n113_lite", "kind": DbKind::Sqlite, "filePath": file.to_string_lossy()
    }))
    .unwrap();
    let lite = state.store.upsert(lite).await.unwrap();
    let health = HealthStore::new(dir);
    for _ in 0..2 {
        let run = run_in(&state, None, &lite.id, None, &AtomicBool::new(false), &|_| {}).await.unwrap();
        assert!(run.complete);
        health.update(&lite.id, |f| f.record(run)).unwrap();
    }
    let f = health.load(&lite.id).unwrap();
    let nopk = f.last.as_ref().unwrap().findings.iter().find(|x| x.check == "no_primary_key").unwrap().clone();
    health.update(&lite.id, |f| f.ignored.push(Ignored { check: nopk.check.clone(), target: nopk.target.clone(), at: 1 })).unwrap();
    // The record of the PostgreSQL profile (never connected to): one written by hand.
    health.update(&pg.id, |f| f.ignored.push(Ignored { check: "no_ssl".into(), target: Default::default(), at: 2 })).unwrap();
    (pg.id, lite.id)
}

#[tokio::test]
#[ignore = "writes DBC_COMPAT_OUT for the check with the previous version's code"]
async fn write_fixture() {
    let Ok(out) = std::env::var("DBC_COMPAT_OUT") else { return };
    let (pg, lite) = write_new_files(Path::new(&out)).await;
    std::fs::write(Path::new(&out).join("ids.txt"), format!("{pg}\n{lite}\n")).unwrap();
}

#[tokio::test]
#[ignore = "checks DBC_COMPAT_VERIFY after 1.12.0's code ran on it"]
async fn verify_fixture() {
    let Ok(dir) = std::env::var("DBC_COMPAT_VERIFY") else { return };
    let dir = Path::new(&dir);
    let ids = std::fs::read_to_string(dir.join("ids.txt")).unwrap();
    let mut it = ids.lines();
    let pg = it.next().unwrap().to_owned();
    let lite = it.next().unwrap().to_owned();
    let state = state_at(dir);
    // 1.12.0's changes are there.
    assert_eq!(state.settings.get().history_max_days, 44);
    let list = state.store.list().await;
    assert_eq!(list.len(), 1, "1.12.0 removed the PostgreSQL profile");
    assert_eq!(state.secrets.get_password(&pg).unwrap(), None);
    // The health record of the profile 1.12.0 kept reads back whole.
    let health = HealthStore::new(dir);
    let f = health.load(&lite).unwrap();
    assert!(f.last.is_some() && f.previous.is_some());
    assert_eq!(f.ignored.len(), 1);
    assert!(f.last.as_ref().unwrap().findings.iter().any(|x| x.check == "no_primary_key" && f.is_ignored(x)));
    // The deleted profile's record is left behind by 1.12.0 (it doesn't know the folder): it is
    // never shown (no profile has that id) and goes when 1.13.0 deletes it or a profile with that
    // id is never created again; reading it is harmless.
    assert_eq!(health.load(&pg).unwrap().ignored.len(), 1);
    // A new run on the file 1.12.0 opened and queried.
    let run = run_in(&state, None, &lite, None, &AtomicBool::new(false), &|_| {}).await.unwrap();
    assert!(run.complete);
    health.update(&lite, |f| f.record(run)).unwrap();
    eprintln!("COMPAT ok: health record kept ({} findings), 1.12.0's settings and deletions kept", f.last.as_ref().unwrap().findings.len());
}

/// The health file read by this version when a later one wrote it: unknown fields are
/// skipped, unknown levels/statuses/reasons read as `Other` (shown as "not checked", never as
/// OK), and changing it is refused so the newer data isn't lost.
#[test]
fn newer_health_file_is_read_not_overwritten() {
    let dir = std::env::temp_dir().join(format!("n113_compat_health_{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(dir.join("health")).unwrap();
    let newer = serde_json::json!({
        "version": 2, "futureField": {"a": 1},
        "last": {
            "at": 5, "durationMs": 9, "complete": true, "appVersion": "1.14.0", "kind": "sqlite",
            "checks": [
                {"check": "no_primary_key", "status": "findings", "futureCount": 3},
                {"check": "future_check", "status": "partlyChecked"},
                {"check": "backup", "status": "notChecked", "reason": "rate_limited"}
            ],
            "findings": [
                {"check": "no_primary_key", "level": "danger", "target": {"table": "t", "futureKey": "x"}},
                {"check": "future_check", "level": "critical", "target": {}}
            ],
            "futureRunField": []
        },
        "ignored": [{"check": "no_ssl", "target": {}, "at": 1, "why": "later"}]
    });
    std::fs::write(dir.join("health/c1.json"), serde_json::to_vec(&newer).unwrap()).unwrap();
    let store = HealthStore::new(&dir);
    let f: HealthFile = store.load("c1").unwrap();
    assert_eq!(f.version, 2);
    let last = f.last.as_ref().unwrap();
    assert_eq!(last.checks[1].status, Status::Other);
    assert_eq!(last.checks[2].reason, Some(Reason::Other));
    assert_eq!(last.findings[0].level, Level::Danger);
    assert_eq!(last.findings[1].level, Level::Other);
    assert!(store.update("c1", |f| f.ignored.clear()).is_err());
    let raw: serde_json::Value = serde_json::from_slice(&std::fs::read(dir.join("health/c1.json")).unwrap()).unwrap();
    assert_eq!(raw, newer, "the newer file is untouched");
    std::fs::remove_dir_all(&dir).unwrap();
}
