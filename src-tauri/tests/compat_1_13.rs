//! 1.14.0 files read by 1.13.0 (going back a version must keep working).
//!
//! What 1.14.0 changed: nothing in the files 1.13.0 has keeps a new format (`connections.json`,
//! `settings.json`, `ai/prefs.json`, `ai/requests.sqlite`, `notes/<id>.json`, `health/`); it adds
//!
//! - `qa/settings.json` (limits, per connection: auto-run, 「让 AI 看结果」, overview samples) and
//!   `qa/history/<connection id>.json` (questions, understanding, SQL — no results), which
//!   1.13.0 doesn't know about and never opens;
//! - `notes/<connection id>.overview.json` next to the notes (1.13.0 only opens the files it
//!   names: `<id>.json`, `<id>.facts/…`, `proposals.json`);
//! - request-log rows with the tasks `ask`, `summarize`, `overview` (the log's `task` is free
//!   text; 1.13.0 lists them under their key);
//! - the term 「这个库是做什么的（AI 推测）」 in `notes/<id>.json` (an ordinary term, written with
//!   no id; 1.13.0 reads it, keeps it when it changes the notes).
//!
//! The real check, run before a release with 1.13.0's own code: `DBC_COMPAT_OUT=<dir> cargo test
//! --test compat_1_13 write_fixture -- --ignored` writes a data directory as 1.14.0 leaves it,
//! 1.13.0's code reads and changes it, then
//! `DBC_COMPAT_VERIFY=<dir> … verify_fixture -- --ignored` checks that 1.14.0 still reads
//! everything. The new files' own forward rules (a later version's file) are tested below.

use std::path::Path;
use std::sync::Arc;

use db_client_lib::ai::log::{Content, Entry};
use db_client_lib::ai::prefs::{AiPrefs, ConnAi, SendLevel, SourceKind};
use db_client_lib::ai::Ai;
use db_client_lib::drivers::DbKind;
use db_client_lib::notes::Notes;
use db_client_lib::qa::store::{Assumption, ConnQa, HistoryEntry, QaStore, SavedOverview};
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

/// Request-log rows older than the log keeps are dropped when it opens.
fn now_ms() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as i64
}

fn sample_sqlite() -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../examples/sample.sqlite")
}

fn entry(id: &str, parent: Option<&str>) -> HistoryEntry {
    HistoryEntry {
        id: id.into(),
        at: 1_765_000_000_000,
        database: Some("main".into()),
        question: format!("n114 question {id}"),
        assumptions: vec![Assumption { text: "n114 this week = Monday to today".into(), edited: parent.is_some() }],
        sql: "SELECT count(*) AS n FROM customers".into(),
        summary: "{n} customers".into(),
        empty_summary: "none".into(),
        shape: "single".into(),
        parent: parent.map(str::to_owned),
        outcome: "ok".into(),
        rows: Some(1),
        ai_ms: Some(2100),
        query_ms: Some(3),
        lang: "zh".into(),
        ..Default::default()
    }
}

/// A data directory as 1.14.0 leaves it: two profiles (one with a saved password), settings,
/// AI prefs (Claude Code chosen from 问答's first-use guide), request-log rows of the new
/// tasks, 问答's settings, a history with a follow-up, and a saved overview.
async fn write_new_files(dir: &Path) -> (String, String) {
    std::fs::create_dir_all(dir).unwrap();
    let state = state_at(dir);
    let mut s = state.settings.get();
    s.history_max_days = 33;
    state.settings.set(s).unwrap();
    let pg: ConnectionConfig = serde_json::from_value(serde_json::json!({"name": "n114_pg", "kind": DbKind::Postgres, "host": "localhost", "savePassword": true})).unwrap();
    let pg = state.store.upsert(pg).await.unwrap();
    state.secrets.set_password(&pg.id, "n114-pw").unwrap();
    let file = dir.join("n114_compat.sqlite");
    std::fs::copy(sample_sqlite(), &file).unwrap();
    let lite: ConnectionConfig = serde_json::from_value(serde_json::json!({"name": "n114_lite", "kind": DbKind::Sqlite, "filePath": file.to_string_lossy()})).unwrap();
    let lite = state.store.upsert(lite).await.unwrap();
    let ai = Ai::open(dir).unwrap();
    ai.prefs.set(AiPrefs { source: SourceKind::ClaudeCode, ..AiPrefs::default() }).unwrap();
    ai.prefs.set_conn(&lite.id, ConnAi { send: SendLevel::Schema, local_only: false }).unwrap();
    for task in ["ask", "summarize", "overview"] {
        let e = Entry { at: now_ms(), task: task.into(), source: "claudeCode".into(), conn_id: lite.id.clone(), conn_name: "n114_lite".into(), database: "main".into(), total_ms: 2000, status: "ok".into(), ..Default::default() };
        ai.log.add(&e, &Content { sent: Some(format!("n114 {task} sent")), answer: Some("{}".into()) }, &[]).unwrap();
    }
    let qa = QaStore::new(dir);
    qa.update_settings(|s| {
        s.timeout_secs = 20;
        s.max_rows = 500;
        s.connections.insert(lite.id.clone(), ConnQa { auto_run: Some(false), auto_run_prod: Some(true), ai_sees_results: true, overview_samples: false });
    })
    .unwrap();
    qa.update_history(&lite.id, |h| {
        h.put(entry("q1", None));
        h.put(entry("q2", Some("q1")));
    })
    .unwrap();
    qa.update_overview(&lite.id, |o| {
        o.databases.insert("main".into(), SavedOverview { text: "n114 a shop".into(), saved_at: 1, edited: true });
    })
    .unwrap();
    // A table note filled from the overview (ordinary notes).
    let notes = Notes::new(dir);
    notes
        .update(&lite.id, "main", |n, now| {
            let t = n.table_mut(None, "customers", db_client_lib::notes::TargetKind::Table);
            t.text = "n114 customers who bought".into();
            t.updated_at = now;
            // The whole overview kept as a term, written the way 1.14.0 writes it (no id).
            n.terms.push(db_client_lib::notes::model::Term {
                name: db_client_lib::commands::qa::overview_term_name().to_owned(),
                definition: "n114 a shop (AI)".into(),
                updated_at: now,
                ..Default::default()
            });
            Ok(())
        })
        .unwrap();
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
#[ignore = "checks DBC_COMPAT_VERIFY after 1.13.0's code ran on it"]
async fn verify_fixture() {
    let Ok(dir) = std::env::var("DBC_COMPAT_VERIFY") else { return };
    let dir = Path::new(&dir);
    let ids = std::fs::read_to_string(dir.join("ids.txt")).unwrap();
    let mut it = ids.lines();
    let pg = it.next().unwrap().to_owned();
    let lite = it.next().unwrap().to_owned();
    let state = state_at(dir);
    // 1.13.0's changes are there.
    assert_eq!(state.settings.get().history_max_days, 44);
    assert_eq!(state.store.list().await.len(), 1, "1.13.0 removed the PostgreSQL profile");
    assert_eq!(state.secrets.get_password(&pg).unwrap(), None);
    let ai = Ai::open(dir).unwrap();
    assert_eq!(ai.prefs.get().source, SourceKind::ClaudeCode);
    assert_eq!(ai.prefs.get().max_tables, 33, "1.13.0's change to the AI prefs kept");
    let tasks: Vec<String> = ai.log.list(100).unwrap().into_iter().map(|e| e.task).collect();
    for t in ["ask", "summarize", "overview", "generate"] {
        assert!(tasks.iter().any(|x| x == t), "{t} in {tasks:?}");
    }
    // 问答's files read back whole.
    let qa = QaStore::new(dir);
    let s = qa.settings();
    assert_eq!((s.timeout_secs, s.max_rows), (20, 500));
    assert_eq!(s.conn(&lite).auto_run, Some(false));
    assert!(s.conn(&lite).ai_sees_results);
    let h = qa.history(&lite).unwrap();
    assert_eq!(h.entries.len(), 2);
    assert_eq!(h.entries.iter().find(|e| e.id == "q2").unwrap().parent.as_deref(), Some("q1"));
    assert_eq!(qa.overview(&lite).unwrap().databases.get("main").unwrap().text, "n114 a shop");
    // The table note 1.13.0 changed.
    let notes = Notes::new(dir);
    assert_eq!(notes.get(&lite, "main").table(None, "customers").unwrap().text, "n114 changed by 1.13.0");
    let terms = notes.get(&lite, "main").terms;
    let term = terms.iter().find(|t| t.name == db_client_lib::commands::qa::overview_term_name()).expect("overview term kept");
    assert_eq!(term.definition, "n114 a shop (AI)");
    // New entries still go in.
    qa.update_history(&lite, |h| h.put(entry("q3", Some("q2")))).unwrap();
    assert_eq!(qa.history(&lite).unwrap().entries.len(), 3);
    eprintln!("COMPAT ok: qa settings, history and overview kept; 1.13.0's settings, prefs, notes and deletions kept");
}

/// 问答's files written by a later version: unknown fields are skipped, and changing them is
/// refused so the newer data isn't lost.
#[test]
fn newer_qa_files_are_read_not_overwritten() {
    let dir = std::env::temp_dir().join(format!("n114_compat_qa_{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(dir.join("qa/history")).unwrap();
    std::fs::create_dir_all(dir.join("notes")).unwrap();
    let settings = serde_json::json!({"version": 2, "timeoutSecs": 30, "maxRows": 200, "futureLimit": 1, "connections": {"c1": {"autoRun": true, "futureMode": "x"}}});
    let history = serde_json::json!({"version": 2, "entries": [{"id": "a", "at": 1, "question": "q", "outcome": "futureOutcome", "futureField": [1]}]});
    let overview = serde_json::json!({"version": 2, "databases": {"main": {"text": "t", "savedAt": 1, "futureTone": "x"}}});
    std::fs::write(dir.join("qa/settings.json"), serde_json::to_vec(&settings).unwrap()).unwrap();
    std::fs::write(dir.join("qa/history/c1.json"), serde_json::to_vec(&history).unwrap()).unwrap();
    std::fs::write(dir.join("notes/c1.overview.json"), serde_json::to_vec(&overview).unwrap()).unwrap();
    let qa = QaStore::new(&dir);
    let s = qa.settings();
    assert_eq!((s.timeout_secs, s.max_rows), (30, 200));
    assert_eq!(s.conn("c1").auto_run, Some(true));
    assert_eq!(qa.history("c1").unwrap().entries[0].outcome, "futureOutcome");
    assert_eq!(qa.overview("c1").unwrap().databases.get("main").unwrap().text, "t");
    assert!(qa.update_settings(|s| s.max_rows = 10).is_err());
    assert!(qa.update_history("c1", |h| h.entries.clear()).is_err());
    assert!(qa.update_overview("c1", |o| o.databases.clear()).is_err());
    for (f, v) in [("qa/settings.json", &settings), ("qa/history/c1.json", &history), ("notes/c1.overview.json", &overview)] {
        let raw: serde_json::Value = serde_json::from_slice(&std::fs::read(dir.join(f)).unwrap()).unwrap();
        assert_eq!(&raw, v, "{f} untouched");
    }
    std::fs::remove_dir_all(&dir).unwrap();
}
