//! What is written from something read earlier names where that was ([`db_client_lib::place`]):
//! when the connection leads elsewhere by then, nothing runs there unasked.
//!
//! Two SQLite files stand for the two places. Sessions of the other databases are real ones
//! (`TEST_PG_URL`, `TEST_MYSQL_URL`, `TEST_MONGO_URL`, `TEST_REDIS_URL`, skipped without them).
#![allow(clippy::disallowed_methods)]

use std::path::PathBuf;
use std::sync::Arc;

use db_client_lib::backup::before::Choice;
use db_client_lib::commands::connections::{save_in, SecretInput};
use db_client_lib::commands::{datagen, design, transfer};
use db_client_lib::error::DbError;
use db_client_lib::place::{self, Place, Seen};
use db_client_lib::ssh::known_hosts::KnownHosts;
use db_client_lib::ssh::SshEnv;
use db_client_lib::state::AppState;
use db_client_lib::store::config::{ConfigStore, ConnectionConfig};
use db_client_lib::store::favorites::Favorites;
use db_client_lib::store::history::History;
use db_client_lib::store::secrets::Secrets;
use db_client_lib::store::settings::Settings;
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

impl Env {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("win_place_{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = ConfigStore::load(&dir).unwrap();
        let secrets = Secrets::dev_file(dir.join("passwords.json"));
        let ssh = Arc::new(SshEnv::new(KnownHosts { read_only: vec![], app_file: dir.join("known_hosts") }));
        let settings = Settings::load(&dir);
        let history = History::open(&dir, settings.clone()).unwrap();
        let state = Arc::new(AppState::new(store, secrets, ssh, history, Favorites::load(&dir), settings));
        Env { state, dir }
    }

    fn file(&self, label: &str) -> String {
        let p = self.dir.join(format!("{label}.sqlite"));
        rusqlite::Connection::open(&p)
            .unwrap()
            .execute_batch(&format!("create table t(id integer primary key, v text); insert into t values (1,'{label}'),(2,'{label}')"))
            .unwrap();
        p.display().to_string()
    }

    async fn save(&self, c: &ConnectionConfig, password: Option<&str>) -> ConnectionConfig {
        save_in(&self.state, c.clone(), password.map(str::to_owned), SecretInput::default()).await.unwrap()
    }
}

fn config(v: serde_json::Value) -> ConnectionConfig {
    let mut base = json!({"id": "", "name": "win place", "environment": "dev", "savePassword": false});
    base.as_object_mut().unwrap().extend(v.as_object().unwrap().clone());
    serde_json::from_value(base).unwrap()
}

/// As a tab that names its own database sends it.
fn seen(p: &Place) -> Seen {
    serde_json::from_value(json!({"key": p.key, "database": null})).unwrap()
}

fn refused<T>(r: Result<T, DbError>, to: &Place) -> bool {
    r.err().is_some_and(|e| e.code.as_deref() == Some("CONNECTION_CHANGED") && e.data.as_ref().unwrap()["to"]["key"] == to.key.as_str())
}

fn asked<T>(r: Result<T, DbError>) -> bool {
    r.err().is_some_and(|e| e.code.as_deref() == Some("PLACE_ASK"))
}

fn rows(file: &str, label: &str) -> i64 {
    let c = rusqlite::Connection::open(file).unwrap();
    assert_eq!(c.query_row::<i64, _, _>("select count(*) from sqlite_master", [], |r| r.get(0)).unwrap(), 1, "{file}");
    c.query_row("select count(*) from t where v=?1", [label], |r| r.get(0)).unwrap()
}

#[tokio::test]
async fn nothing_read_at_one_place_is_written_at_another() {
    let e = Env::new();
    let (a, b) = (e.file("a"), e.file("b"));
    let c = e.save(&config(json!({"kind": "sqlite", "filePath": a})), None).await;
    let from = seen(&place::of(&c));
    let sid = e.state.open_session_at(&c.id, Some("main"), true, Some(&from)).await.unwrap();
    e.state.session_at(&sid, &from).await.unwrap();

    let moved = e.save(&ConnectionConfig { file_path: Some(b.clone()), ..c.clone() }, None).await;
    let now = place::of(&moved);

    // The tab's session went with the change, and no other one opens for it.
    let gone = e.state.session_at(&sid, &from).await.unwrap_err();
    assert_eq!(gone.code.as_deref(), Some("SESSION_NOT_FOUND"));
    assert!(refused(e.state.open_session_at(&c.id, Some("main"), true, Some(&from)).await, &now));
    // Grid, design and document saves go through a session: one of an editor tab, opened since.
    let sid = e.state.open_session_with(&c.id, Some("main"), true).await.unwrap();
    assert!(refused(e.state.session_at(&sid, &from).await, &now));

    let table = serde_json::from_value(json!({"database": "main", "schema": null, "name": "t"})).unwrap();
    for op in [json!({"kind": "drop"}), json!({"kind": "truncate"}), json!({"kind": "rename", "newName": "x"}), json!({"kind": "copy", "newName": "y", "withData": true})] {
        let op = serde_json::from_value(op).unwrap();
        assert!(refused(design::op_run_at(&e.state, &c.id, &table, &op, Choice::Auto, Some(&from)).await, &now));
    }
    let import = serde_json::from_value(json!({
        "file": {"path": a, "format": "csv"}, "sourceColumns": ["id"], "target": {"database": "main", "schema": null, "name": "t"},
        "mapping": [{"source": 0, "target": "id"}], "dateFormat": "auto", "mode": "truncate", "onError": "rollback"
    }))
    .unwrap();
    assert!(refused(transfer::import_ready(&e.state, &c.id, None, &import, Choice::Auto, Some(&from)).await, &now));
    assert!(refused(datagen::guarded_open_at(&e.state, &c.id, Some("main"), Some(&from)).await, &now));
    assert_eq!((rows(&a, "a"), rows(&b, "b")), (2, 2));
    assert!(e.state.backups.store.list(&c.id).unwrap().is_empty(), "nothing is backed up for it either");

    // Back where it was: it goes on.
    e.save(&c, None).await;
    let sid = e.state.open_session_at(&c.id, Some("main"), true, Some(&from)).await.unwrap();
    e.state.session_at(&sid, &from).await.unwrap();
}

#[tokio::test]
async fn the_first_run_elsewhere_is_always_asked_about() {
    let e = Env::new();
    let (a, b) = (e.file("a"), e.file("b"));
    let c = e.save(&config(json!({"kind": "sqlite", "filePath": a})), None).await;
    let from = seen(&place::of(&c));
    let moved = e.save(&ConnectionConfig { file_path: Some(b), ..c.clone() }, None).await;
    let here = seen(&place::of(&moved));
    let sid = e.state.open_session_with(&c.id, None, false).await.unwrap();
    let st = async |from: &Seen, run: Option<&Seen>| place::statement(&e.state, &sid, from, run).await;

    assert!(asked(st(&from, None).await));
    assert_eq!(st(&here, None).await.unwrap().key, here.key);
    // The rest of a run that began elsewhere stops, even once the tab was confirmed for here.
    for tab in [&here, &from] {
        assert!(st(tab, Some(&from)).await.is_err_and(|e| e.code.as_deref() == Some("CONNECTION_CHANGED")));
    }
    st(&here, Some(&here)).await.unwrap();

    // Exporting an old result runs its statement again: not at the new place.
    assert!(refused(transfer::open_at(&e.state, &c.id, None, Some(&from)).await, &place::of(&moved)));
    transfer::open_at(&e.state, &c.id, None, Some(&here)).await.unwrap().0.base().close().await.unwrap();
}

/// Another account or time limit is the same place; the default database counts only where a tab
/// names none.
#[tokio::test]
async fn the_same_place_goes_on() {
    let e = Env::new();
    let base = json!({"kind": "postgres", "host": "h", "port": 5432, "user": "u", "database": "one"});
    let c = e.save(&config(base), None).await;
    let names = seen(&place::of(&c));
    let none: Seen = serde_json::from_value(json!({"key": names.key, "database": "one"})).unwrap();
    e.save(&ConnectionConfig { user: Some("other".into()), connect_timeout_secs: Some(3), name: "renamed".into(), ..c.clone() }, None).await;
    e.state.saved_at(&c.id, Some(&names)).await.unwrap();
    e.state.saved_at(&c.id, Some(&none)).await.unwrap();
    let two = e.save(&ConnectionConfig { database: Some("two".into()), ..c.clone() }, None).await;
    e.state.saved_at(&c.id, Some(&names)).await.unwrap();
    assert!(refused(e.state.saved_at(&c.id, Some(&none)).await, &place::of(&two)));
}

/// The same on the other databases' sessions.
#[tokio::test]
async fn every_engine_asks() {
    let url = |v: &str| std::env::var(v).ok().filter(|u| !u.is_empty()).map(|u| tauri::Url::parse(&u).unwrap());
    let mut any = false;
    for (kind, var, db) in [("postgres", "TEST_PG_URL", Some("dbclient")), ("mysql", "TEST_MYSQL_URL", Some("dbclient")), ("redis", "TEST_REDIS_URL", Some("15")), ("mongodb", "TEST_MONGO_URL", None)] {
        let Some(u) = url(var) else { continue };
        any = true;
        let e = Env::new();
        let auth = (kind == "mongodb").then_some("admin");
        let c = config(json!({"kind": kind, "host": u.host_str().unwrap(), "port": u.port().unwrap(), "user": u.username(), "database": db, "authSource": auth}));
        let c = e.save(&c, u.password()).await;
        let here = seen(&place::of(&c));
        let elsewhere = seen(&place::of(&ConnectionConfig { port: Some(1), ..c.clone() }));
        let sid = e.state.open_session_with(&c.id, None, false).await.unwrap();
        assert!(asked(place::statement(&e.state, &sid, &elsewhere, None).await), "{kind}");
        place::statement(&e.state, &sid, &here, None).await.unwrap();
        assert!(refused(place::statement(&e.state, &sid, &here, Some(&elsewhere)).await, &place::of(&c)), "{kind}");
        assert!(refused(e.state.session_at(&sid, &elsewhere).await, &place::of(&c)), "{kind}");
        e.state.close_session(&sid).await.unwrap();
    }
    if !any {
        eprintln!("no TEST_..._URL set; skipping");
    }
}
