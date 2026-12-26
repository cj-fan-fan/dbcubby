//! 0.1.0 → this version in one step, and back.
//!
//! The checks for 1.11–1.15 go one version at a time; a Mac that still has 0.1.0 skips all of
//! them. Before a release, 0.1.0's own code writes a data directory, `upgrade_from_0_1_0` opens
//! it here and checks every connection and
//! history entry field by field, then uses it as this version does; 0.1.0's code goes back to it;
//! `after_going_back` pins down what is lost by that (docs/install.md lists it).

use std::path::{Path, PathBuf};
use std::sync::Arc;

use db_client_lib::commands::connfile::{export_in, ExportRequest};
use db_client_lib::novice::{detect, Novice, UiMode};
use db_client_lib::ssh::known_hosts::KnownHosts;
use db_client_lib::ssh::SshEnv;
use db_client_lib::state::AppState;
use db_client_lib::store::config::{ConfigStore, ConnectionConfig};
use db_client_lib::store::connfile::{self, KdfParams};
use db_client_lib::store::er_layouts::ErLayouts;
use db_client_lib::store::favorites::Favorites;
use db_client_lib::store::history::{now_ms, History, HistoryQuery, NewEntry};
use db_client_lib::store::secrets::Secrets;
use db_client_lib::store::settings::{AgentSettings, AppSettings, BackupSettings, Settings};
use serde_json::{json, Value};

fn state_at(dir: &Path) -> AppState {
    let store = ConfigStore::load(dir).unwrap();
    let secrets = Secrets::dev_file(dir.join("passwords.json"));
    let ssh = Arc::new(SshEnv::new(KnownHosts { read_only: vec![], app_file: dir.join("known_hosts") }));
    let settings = Settings::load(dir);
    let history = History::open(dir, settings.clone()).unwrap();
    let favorites = Favorites::load(dir);
    AppState::new(store, secrets, ssh, history, favorites, settings)
}

/// The folders of the check with 0.1.0's own code (data, what 0.1.0 said is in it).
fn dirs() -> Option<(PathBuf, PathBuf)> {
    Some((std::env::var_os("DBC_COMPAT_DIR")?.into(), std::env::var_os("DBC_COMPAT_EXPECT")?.into()))
}

fn read(p: PathBuf) -> Value {
    serde_json::from_slice(&std::fs::read(p).unwrap()).unwrap()
}

/// `new` has every field of `old` with the same value; returns the fields only `new` has.
fn same_fields(old: &Value, new: &Value, at: &str) -> Vec<String> {
    let (old, new) = (old.as_object().unwrap(), new.as_object().unwrap());
    for (k, v) in old {
        assert_eq!(new.get(k), Some(v), "{at}: {k}");
    }
    new.iter().filter(|(k, v)| !old.contains_key(*k) && !v.is_null()).map(|(k, _)| k.clone()).collect()
}

fn history(s: &AppState) -> Vec<Value> {
    let l = s.history.list(&HistoryQuery { limit: Some(1000), ..Default::default() }).unwrap();
    l.iter().map(|e| serde_json::to_value(e).unwrap()).collect()
}

/// The file 0.1.0's code wrote in that script, so that every `cargo test` opens one.
#[tokio::test]
async fn opens_the_connections_of_0_1_0() {
    let text = include_str!("fixtures/connections_v0_1_0.json");
    let dir = std::env::temp_dir().join(format!("n1151a_010_{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("connections.json"), text).unwrap();
    let v = Novice::new(&dir, detect(&dir, &dir)).view();
    assert!(v.mode == UiMode::Full && !v.ask, "{v:?}");
    let s = state_at(&dir);
    let was: Value = serde_json::from_str(text).unwrap();
    let was = was["connections"].as_array().unwrap();
    let list = s.store.list().await;
    assert_eq!((was.len(), list.len()), (6, 6));
    for (w, c) in was.iter().zip(&list) {
        assert!(same_fields(w, &serde_json::to_value(c).unwrap(), &c.name).is_empty());
        let p = s.backups.policy.get(&c.id);
        assert!(p.before_change && !p.snapshot, "{}: a connection from before backups", c.name);
    }
    // Saved again by this version: still every field, and nothing 0.1.0 wouldn't expect.
    s.store.upsert(list[0].clone()).await.unwrap();
    assert_eq!(read(dir.join("connections.json"))["connections"], json!(was));
    drop(s); // Windows deletes no file that is open.
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
#[ignore = "opens DBC_COMPAT_DIR written by 0.1.0's own code"]
async fn upgrade_from_0_1_0() {
    let Some((dir, expect)) = dirs() else { return };
    // Only the two files every user of 0.1.0 has, in a folder of their own: still an upgrade.
    for only in [["connections.json"], ["history.sqlite"]] {
        let d = std::env::temp_dir().join(format!("n1151a_010_{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&d).unwrap();
        for f in only {
            std::fs::copy(dir.join(f), d.join(f)).unwrap();
        }
        let v = Novice::new(&d, detect(&d, &d)).view();
        assert!(v.mode == UiMode::Full && !v.ask, "{only:?}: {v:?}");
        std::fs::remove_dir_all(d).unwrap();
    }
    // In the order `run` does it: the mode before any store.
    let novice = Novice::new(&dir, detect(&dir, &dir));
    let v = novice.view();
    assert!(v.mode == UiMode::Full && !v.ask, "the full interface, no question: {v:?}");
    let s = state_at(&dir);

    // 1. Connections and history, one by one.
    let was = read(expect.join("connections.json"));
    let was = was.as_array().unwrap();
    let list = s.store.list().await;
    assert_eq!(list.iter().map(|c| c.id.as_str()).collect::<Vec<_>>(), was.iter().map(|c| c["id"].as_str().unwrap()).collect::<Vec<_>>());
    for (w, c) in was.iter().zip(&list) {
        assert!(same_fields(w, &serde_json::to_value(c).unwrap(), &c.name).is_empty());
        assert!(c.redis.is_none() && c.transaction_pool.is_none(), "{}: one server, pooling decided from the address", c.name);
    }
    assert!(!dir.join("connections.json.bak").exists());
    let was = read(expect.join("history.json"));
    let was = was.as_array().unwrap();
    let now = history(&s);
    assert_eq!(now.len(), was.len());
    for (w, n) in was.iter().zip(&now) {
        assert!(same_fields(w, n, "history").is_empty());
    }
    // Settings: 0.1.0's three kept, the rest are the defaults.
    let set = s.settings.get();
    assert_eq!(set, AppSettings { history_max_entries: 5000, history_max_days: 60, preview_before_save: true, ..AppSettings::default() });
    assert!(!set.agent.enabled, "agents off");
    // Favorites, a diagram's layout, the confirmed SSH server key.
    let was = read(expect.join("favorites.json"));
    let now = s.favorites.list();
    assert_eq!(now.len(), 2);
    for (w, n) in was.as_array().unwrap().iter().zip(&now) {
        assert!(same_fields(w, &serde_json::to_value(n).unwrap(), "favorite").is_empty());
    }
    let layout = ErLayouts::load(&dir).get("n010-pg/shop/public").unwrap();
    assert!(same_fields(&read(expect.join("layout.json")), &serde_json::to_value(layout).unwrap(), "layout").is_empty());
    let kh = KnownHosts { read_only: vec![], app_file: dir.join("known_hosts") };
    assert_eq!(kh.app_keys("inner.corp", 2222).len(), 1);

    // 3. Backups: as for a connection from 1.11.0 — before a change yes, on a schedule no.
    for c in &list {
        let p = s.backups.policy.get(&c.id);
        assert!(s.backups.policy.is_legacy(&c.id) && p.before_change && !p.snapshot, "{}: {p:?}", c.name);
    }

    // 4. The passwords' format (the shared keychain item's JSON, here in the development file).
    for (k, v) in [("n010-my", "n010 fake 密码 \"✓"), ("n010-pg", "n010 fake pg"), ("n010-pg#ssh", "n010 fake passphrase"), ("n010-pg#jump0", "n010 fake jump"), ("n010-pg#tls", "n010 fake tls"), ("n010-mo", "n010 fake mongo")] {
        assert_eq!(s.secrets.get_password(k).unwrap().as_deref(), Some(v), "{k}");
    }
    // The connection files 0.1.0 exported.
    let plain = connfile::read_file(&expect.join("plain.dbconn"), None).unwrap();
    assert_eq!((plain.payload.connections.len(), plain.payload.secret_count()), (6, 0));
    let secret = connfile::read_file(&expect.join("secret.dbconn"), Some("n010 test phrase")).unwrap();
    assert_eq!((secret.payload.connections.len(), secret.payload.secret_count()), (6, 6));
    assert_eq!(secret.payload.known_hosts.len(), 1);
    assert_eq!(s.favorites.import(&expect.join("favorites-export.json"), |id, _| id.map(str::to_owned)).unwrap(), (0, 2));

    // 5. Used as this version does it, so that 0.1.0 can go back to it.
    let add = |v: Value| s.store.upsert(serde_json::from_value::<ConnectionConfig>(v).unwrap());
    add(json!({"id": "n1151-cluster", "name": "n1151 集群", "kind": "redis", "savePassword": true, "redis": {"mode": "cluster", "nodes": ["r1:7001", "r2:7002"]}})).await.unwrap();
    add(json!({"id": "n1151-pool", "name": "n1151 经连接池", "kind": "postgres", "host": "pool", "transactionPool": true})).await.unwrap();
    s.secrets.set_password("n1151-cluster", "n1151 fake").unwrap();
    let mut f = s.favorites.list().into_iter().find(|f| f.name == "日报").unwrap();
    f.id = String::new();
    f.name = "n1151 带图表".into();
    f.chart = Some(json!({"show": true}));
    s.favorites.save(f).unwrap();
    let e = NewEntry { conn_id: "n010-my".into(), conn_name: "n010 报表库".into(), kind: serde_json::from_value(json!("mysql")).unwrap(), database: None, statement: "SELECT :a".into(), executed_at: now_ms(), elapsed_ms: 1.0, rows: None, has_more: false, affected: None, error: None };
    s.history.insert_full(e, None, Some(json!([{"name": ":a", "type": "number", "value": "7"}]))).unwrap();
    s.settings
        .set(AppSettings {
            confirm_dangerous_all: true,
            agent: AgentSettings { enabled: true, intro_seen: true, ..Default::default() },
            language: serde_json::from_value(json!("en")).unwrap(),
            backup: BackupSettings { max_total_mb: 4096, ..Default::default() },
            ..s.settings.get()
        })
        .unwrap();
    novice.update(|f| f.glossary = false).unwrap();
    db_client_lib::renamed::dismiss(&dir).unwrap();
    // A real backup (it makes the backup key), of the SQLite connection.
    let file = dir.join("n010.sqlite");
    rusqlite::Connection::open(&file).unwrap().execute_batch("CREATE TABLE t (id INTEGER PRIMARY KEY, v TEXT); INSERT INTO t VALUES (1, 'a'), (2, 'b');").unwrap();
    db_client_lib::commands::backup::backup_snapshot_now_in(&s, "n010-li").await.unwrap();
    // The next start copies the limits to policy.json (settings.json loses them in 0.1.0).
    drop(s);
    let s = state_at(&dir);
    let ids = s.store.list().await.into_iter().map(|c| c.id).collect();
    let request = ExportRequest { ids, passphrase: Some("n1151 test phrase".into()), path: expect.join("new.dbconn").to_string_lossy().into_owned(), virtual_relations: false, notes: false };
    export_in(&s, request, "DBCubby", KdfParams::DEFAULT, None, None, &|_| Vec::new()).await.unwrap();
    eprintln!("COMPAT 0.1.0 → this version ok: 6 connections, 320 history entries, every field");
}

#[tokio::test]
#[ignore = "checks DBC_COMPAT_DIR after 0.1.0's own code went back to it"]
async fn after_going_back() {
    let Some((dir, expect)) = dirs() else { return };
    let v = Novice::new(&dir, detect(&dir, &dir)).view();
    assert!(v.mode == UiMode::Full && !v.ask && !v.glossary);
    let s = state_at(&dir);
    let get = |id: &'static str| s.store.get(id);
    // 0.1.0's own changes are there, everything it knows is kept.
    assert_eq!(s.store.list().await.len(), 8, "one deleted, one added");
    assert_eq!(get("n010-my").await.unwrap().color.as_deref(), Some("orange"));
    let was = read(expect.join("connections.json"));
    same_fields(&was[0], &serde_json::to_value(get("n010-pg").await.unwrap()).unwrap(), "n010-pg");
    assert_eq!(s.secrets.get_password("n010-my").unwrap().as_deref(), Some("n010 fake changed"));
    assert_eq!(s.secrets.get_password("n1151-cluster").unwrap().as_deref(), Some("n1151 fake"));
    let h = history(&s);
    assert_eq!(h.len(), 322);
    assert_eq!(h[1]["params"][0]["value"], json!("7"), "the value of a placeholder stays in the history");
    assert_eq!(s.favorites.list().len(), 3);
    assert_eq!(s.settings.get().history_max_days, 61);
    // The backup still opens: its key is in the item 0.1.0 rewrote.
    let b = s.backups.store.list("n010-li").unwrap();
    assert_eq!(b.len(), 1);
    let mut r = s.backups.store.open(&b[0]).unwrap();
    while r.next().unwrap().is_some() {}

    // Lost, because 0.1.0 writes these files whole without the fields it doesn't know — once a
    // connection is saved or deleted there / a favorite / the settings. docs/install.md says so.
    assert!(get("n1151-cluster").await.unwrap().redis.is_none(), "cluster and sentinel addresses");
    assert!(get("n1151-pool").await.unwrap().transaction_pool.is_none(), "the pooler switch (decided from the address again)");
    assert!(s.favorites.list().iter().all(|f| f.chart.is_none()), "a favorite's chart");
    let set = s.settings.get();
    let kept = AppSettings { history_max_entries: 5000, history_max_days: 61, preview_before_save: true, ..AppSettings::default() };
    assert_eq!(set, AppSettings { backup: BackupSettings { max_total_mb: 4096, ..Default::default() }, ..kept }, "other settings are the defaults again, the backup limits come back");
    // Who takes scheduled snapshots: the old ones still don't; one made in 0.1.0 counts as new.
    assert!(!s.backups.policy.get("n010-pg").snapshot);
    assert!(s.backups.policy.get("n010-new").snapshot);
    eprintln!("COMPAT back to 0.1.0 and here again: ok");
}
