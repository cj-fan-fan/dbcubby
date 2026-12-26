//! For the next version: its files read by 1.14.0 (going back a version must keep working).
//!
//! Before a release, 1.14.0's own code is run on a data directory written by this tree:
//! `DBC_COMPAT_OUT=<dir> cargo test --test compat_1_14 write_fixture -- --ignored` writes it,
//! 1.14.0's code reads and changes it (a small reader copied into the 1.14.0
//! tree), then `DBC_COMPAT_VERIFY=<dir> … verify_fixture -- --ignored` checks here that
//! everything still reads and that 1.14.0 lost nothing.
//!
//! As written for 1.14.0 the fixture holds everything 1.14.0 stores: two profiles (one with a
//! saved password), settings, AI prefs and per-connection AI levels, request-log rows of the
//! 问答 tasks, 问答's settings / history (with a follow-up) / saved overview, a table note and
//! the overview term in the notes. The next version adds its new files and fields to
//! `write_new_files` and checks them in `verify_fixture`; 1.14.0 must leave every file it
//! doesn't know byte for byte as it was (the reader checks that).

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
        question: format!("n114c question {id}"),
        assumptions: vec![Assumption { text: "n114c this week = Monday to today".into(), edited: parent.is_some() }],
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

/// A data directory as this tree leaves it.
async fn write_new_files(dir: &Path) -> (String, String) {
    std::fs::create_dir_all(dir).unwrap();
    let state = state_at(dir);
    let mut s = state.settings.get();
    s.history_max_days = 33;
    state.settings.set(s).unwrap();
    let pg: ConnectionConfig = serde_json::from_value(serde_json::json!({"name": "n114c_pg", "kind": DbKind::Postgres, "host": "localhost", "savePassword": true})).unwrap();
    let pg = state.store.upsert(pg).await.unwrap();
    state.secrets.set_password(&pg.id, "n114c-pw").unwrap();
    let file = dir.join("n114c_compat.sqlite");
    std::fs::copy(sample_sqlite(), &file).unwrap();
    let lite: ConnectionConfig = serde_json::from_value(serde_json::json!({"name": "n114c_lite", "kind": DbKind::Sqlite, "filePath": file.to_string_lossy()})).unwrap();
    let lite = state.store.upsert(lite).await.unwrap();
    let ai = Ai::open(dir).unwrap();
    ai.prefs.set(AiPrefs { source: SourceKind::ClaudeCode, ..AiPrefs::default() }).unwrap();
    ai.prefs.set_conn(&lite.id, ConnAi { send: SendLevel::Schema, local_only: false }).unwrap();
    for task in ["ask", "summarize", "overview"] {
        let e = Entry { at: now_ms(), task: task.into(), source: "claudeCode".into(), conn_id: lite.id.clone(), conn_name: "n114c_lite".into(), database: "main".into(), total_ms: 2000, status: "ok".into(), ..Default::default() };
        ai.log.add(&e, &Content { sent: Some(format!("n114c {task} sent")), answer: Some("{}".into()) }, &[]).unwrap();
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
        o.databases.insert("main".into(), SavedOverview { text: "n114c a shop".into(), saved_at: 1, edited: true });
    })
    .unwrap();
    let notes = Notes::new(dir);
    notes
        .update(&lite.id, "main", |n, now| {
            let t = n.table_mut(None, "customers", db_client_lib::notes::TargetKind::Table);
            t.text = "n114c customers who bought".into();
            t.updated_at = now;
            n.terms.push(db_client_lib::notes::model::Term {
                name: db_client_lib::commands::qa::overview_term_name().to_owned(),
                definition: "n114c a shop (AI)".into(),
                updated_at: now,
                ..Default::default()
            });
            Ok(())
        })
        .unwrap();
    // 1.15.0: novice.json (the interface mode and switches) and notes/<id>.display.json (the
    // grid's display rules and name columns). 1.14.0 doesn't know either: it must leave them.
    let novice = db_client_lib::novice::Novice::new(dir, db_client_lib::novice::detect(dir, dir));
    novice
        .update(|f| {
            f.mode = db_client_lib::novice::UiMode::Simple;
            f.decided_by = db_client_lib::novice::DecidedBy::Asked;
            f.glossary = false;
            f.fk_labels.insert(lite.id.clone(), true);
            f.fk_labels.insert(pg.id.clone(), false);
        })
        .unwrap();
    let displays = db_client_lib::novice::display::Displays::new(dir);
    for id in [&lite.id, &pg.id] {
        let entry: db_client_lib::novice::display::TableDisplay = serde_json::from_value(serde_json::json!({
            "table": "orders", "labelColumn": "number", "columns": {"total_cents": {"kind": "money", "divisor": 100, "currency": "CNY"}, "created": {"kind": "epoch", "unit": "s"}}
        }))
        .unwrap();
        displays.set_table(id, "main", entry).unwrap();
    }
    // 1.15.0: backups with the rows foreign keys delete or change (several tables, parents and
    // children, a key that changed): 1.14.0 reads and restores them.
    let sid = state.open_session(&lite.id, None).await.unwrap();
    let run = async |sql: &str, choice| {
        db_client_lib::commands::query::execute_with(&state, &sid, sql.to_owned(), None, None, false, None, choice).await.unwrap_or_else(|e| panic!("{sql}: {e}"));
    };
    use db_client_lib::backup::before::Choice;
    for sql in [
        "CREATE TABLE n114c_p (id INTEGER PRIMARY KEY, up INTEGER REFERENCES n114c_p(id) ON DELETE CASCADE, v TEXT)",
        "CREATE TABLE n114c_c (id INTEGER PRIMARY KEY, p INTEGER REFERENCES n114c_p(id) ON DELETE CASCADE)",
        "INSERT INTO n114c_p VALUES (1, NULL, 'a'), (2, 1, 'b'), (3, 2, 'c'), (4, NULL, 'd')",
        "INSERT INTO n114c_c VALUES (10, 1), (11, 3), (12, 4)",
        "CREATE TABLE n114c_k (id INTEGER PRIMARY KEY, v TEXT)",
        "CREATE TABLE n114c_kc (id INTEGER PRIMARY KEY, k INTEGER REFERENCES n114c_k(id) ON UPDATE CASCADE)",
        "INSERT INTO n114c_k VALUES (1, 'a'), (2, 'b')",
        "INSERT INTO n114c_kc VALUES (10, 1), (11, 2)",
    ] {
        run(sql, Choice::Skip).await;
    }
    run("DELETE FROM n114c_p WHERE id = 1", Choice::Auto).await;
    run("UPDATE n114c_k SET id = 100 WHERE id = 1", Choice::Auto).await;
    let list = state.backups.store.list(&lite.id).unwrap();
    assert_eq!(list.len(), 2);
    assert!(list.iter().any(|e| e.tables.iter().map(|t| t.rows).sum::<u64>() == 5), "the deleted rows: 3 + 2: {list:?}");
    (pg.id, lite.id)
}

/// Where the MongoDB part lives: a data directory of its own next to the other one.
fn mongo_dir(dir: &Path) -> std::path::PathBuf {
    dir.with_file_name("data-mongo")
}

/// 1.15.0: backups of some documents (a save in the grid), and the backup made before such a
/// restore. 1.14.0 swaps whole collections when it restores: it must keep every document such a
/// backup doesn't have (the reader's `restores_some_documents` checks it with 1.14.0's code).
async fn write_mongo(dir: &Path) {
    use db_client_lib::backup::before::Choice;
    use db_client_lib::drivers::mongodb::edit::DocChange;
    use mongodb::bson::{doc, oid::ObjectId, Decimal128, Document};
    let url = std::env::var("TEST_MONGO_URL").expect("TEST_MONGO_URL: the compat check needs MongoDB");
    let _ = std::fs::remove_dir_all(dir);
    std::fs::create_dir_all(dir).unwrap();
    let state = state_at(dir);
    let (uri, pw) = db_client_lib::drivers::mongodb::split_uri_password(&url);
    let cfg: ConnectionConfig = serde_json::from_value(serde_json::json!({"name": "n115c_mongo", "kind": DbKind::Mongodb, "uri": uri, "savePassword": true})).unwrap();
    let cfg = state.store.upsert(cfg).await.unwrap();
    state.secrets.set_password(&cfg.id, &pw.unwrap()).unwrap();
    let dbn = format!("n115_compat_{}", &uuid::Uuid::new_v4().simple().to_string()[..8]);
    std::fs::write(dir.join("mongo.txt"), format!("{}\n{dbn}\n", cfg.id)).unwrap();
    let db = mongodb::Client::with_uri_str(&url).await.unwrap().database(&dbn);
    let sid = state.open_session(&cfg.id, None).await.unwrap();
    for name in ["edited", "undone"] {
        db.run_command(doc! { "createIndexes": name, "indexes": [{ "key": { "n": 1 }, "name": "n_1", "unique": true }] }).await.unwrap();
        let c = db.collection::<Document>(name);
        let docs = (0..300i32).map(|i| doc! { "_id": if i % 2 == 0 { ObjectId::new().into() } else { mongodb::bson::Bson::Int32(i) }, "n": i, "l": i64::from(i), "d": "1.50".parse::<Decimal128>().unwrap() });
        c.insert_many(docs).await.unwrap();
        // Two deleted, one changed: a backup of three of the 300.
        let text = |d: &Document| db_client_lib::drivers::mongodb::doc_text(d);
        let of = async |n: i32| c.find_one(doc! { "n": n }).await.unwrap().unwrap();
        let (a, b, e) = (of(1).await, of(2).await, of(3).await);
        let mut e2 = e.clone();
        e2.insert("l", 999i64);
        let changes = [DocChange::Delete { original: text(&a) }, DocChange::Delete { original: text(&b) }, DocChange::Update { original: text(&e), edited: text(&e2), force: false }];
        db_client_lib::commands::document::doc_save_in(&state, &sid, &dbn, name, &changes, Choice::Auto).await.unwrap_or_else(|x| panic!("{name}: {x}"));
        // Written since the backup.
        c.insert_one(doc! { "_id": "since", "n": 1000 }).await.unwrap();
    }
    // A capped collection, full again since the backup, and a time series collection.
    db.run_command(doc! { "create": "capped", "capped": true, "size": 1_048_576, "max": 5 }).await.unwrap();
    db.run_command(doc! { "create": "series", "timeseries": { "timeField": "t", "metaField": "m" } }).await.unwrap();
    for name in ["capped", "series"] {
        let c = db.collection::<Document>(name);
        let of = |i: i32| doc! { "_id": i, "t": mongodb::bson::DateTime::from_millis(1_765_400_000_000), "m": i };
        c.insert_many((0..5).map(of)).await.unwrap();
        let changes: Vec<DocChange> = (0..3).map(|i| DocChange::Delete { original: format!(r#"{{"_id": {i}}}"#) }).collect();
        db_client_lib::commands::document::doc_save_in(&state, &sid, &dbn, name, &changes, Choice::Auto).await.unwrap_or_else(|x| panic!("{name}: {x}"));
        c.insert_many((5..8).map(of)).await.unwrap();
    }
    let list = state.backups.store.list(&cfg.id).unwrap();
    assert!(list.len() == 4 && list.iter().all(|e| e.tables[0].partial && e.tables[0].rows == 3), "{list:?}");
    // Restored here: the "before restore" backup is what 1.14.0 would undo with.
    let e = list.iter().find(|e| e.tables[0].name == "undone").unwrap();
    let req = db_client_lib::backup::restore::Request { entry_id: e.id.clone(), backup_conn_id: cfg.id.clone(), conn_id: cfg.id.clone(), ..Default::default() };
    db_client_lib::commands::backup::backup_restore_in(&state, &req).await.unwrap();
    assert_eq!(db.collection::<Document>("undone").count_documents(doc! {}).await.unwrap(), 301);
}

#[tokio::test]
#[ignore = "writes DBC_COMPAT_OUT for the check with the previous version's code"]
async fn write_fixture() {
    let Ok(out) = std::env::var("DBC_COMPAT_OUT") else { return };
    let (pg, lite) = write_new_files(Path::new(&out)).await;
    std::fs::write(Path::new(&out).join("ids.txt"), format!("{pg}\n{lite}\n")).unwrap();
    write_mongo(&mongo_dir(Path::new(&out))).await;
}

#[tokio::test]
#[ignore = "checks DBC_COMPAT_VERIFY after 1.14.0's code ran on it"]
async fn verify_fixture() {
    let Ok(dir) = std::env::var("DBC_COMPAT_VERIFY") else { return };
    let dir = Path::new(&dir);
    let ids = std::fs::read_to_string(dir.join("ids.txt")).unwrap();
    let mut it = ids.lines();
    let pg = it.next().unwrap().to_owned();
    let lite = it.next().unwrap().to_owned();
    let state = state_at(dir);
    // 1.14.0's changes are there.
    assert_eq!(state.settings.get().history_max_days, 44);
    assert_eq!(state.store.list().await.len(), 1, "1.14.0 removed the PostgreSQL profile");
    assert_eq!(state.secrets.get_password(&pg).unwrap(), None);
    let ai = Ai::open(dir).unwrap();
    assert_eq!(ai.prefs.get().source, SourceKind::ClaudeCode);
    assert_eq!(ai.prefs.get().max_tables, 33, "1.14.0's change to the AI prefs kept");
    let tasks: Vec<String> = ai.log.list(100).unwrap().into_iter().map(|e| e.task).collect();
    for t in ["ask", "summarize", "overview", "generate"] {
        assert!(tasks.iter().any(|x| x == t), "{t} in {tasks:?}");
    }
    // 问答's files: what 1.14.0 added is there, or (a newer format it refused to change) the
    // file is as it was.
    let qa = QaStore::new(dir);
    let s = qa.settings();
    assert_eq!((s.timeout_secs, s.max_rows), (20, 500));
    assert_eq!(s.conn(&lite).auto_run, Some(false));
    let h = qa.history(&lite).unwrap();
    let wrote = std::fs::read_to_string(dir.join("n114_qa_write.txt")).unwrap();
    match wrote.trim() {
        "ok" => assert_eq!(h.entries.len(), 3, "1.14.0's follow-up kept"),
        "refused" => assert_eq!(h.entries.len(), 2),
        other => panic!("n114_qa_write.txt: {other}"),
    }
    assert_eq!(h.entries.iter().find(|e| e.id == "q2").unwrap().parent.as_deref(), Some("q1"));
    assert_eq!(qa.overview(&lite).unwrap().databases.get("main").unwrap().text, "n114c a shop");
    let notes = Notes::new(dir).get(&lite, "main");
    assert_eq!(notes.table(None, "customers").unwrap().text, "n114c changed by 1.14.0");
    assert!(notes.terms.iter().any(|t| t.name == db_client_lib::commands::qa::overview_term_name() && t.definition == "n114c a shop (AI)"), "overview term kept");
    // 1.15.0's files, as written (1.14.0 left them byte for byte; the reader checked).
    let novice = db_client_lib::novice::Novice::new(dir, db_client_lib::novice::detect(dir, dir));
    let v = novice.view();
    assert!(v.mode.simple() && !v.ask && !v.glossary, "{v:?}");
    assert_eq!(v.fk_labels.get(&lite), Some(&true));
    let displays = db_client_lib::novice::display::Displays::new(dir);
    let d = displays.get(&lite, "main");
    assert_eq!(d.len(), 1);
    assert_eq!(d[0].label_column.as_deref(), Some("number"));
    assert_eq!(d[0].columns.len(), 2);
    // The profile 1.14.0 deleted left its 1.15.0 entries behind: unused (no profile has that
    // id), and gone the next time 1.15.0 deletes or rewrites them.
    assert_eq!(displays.get(&pg, "main").len(), 1);
    // 1.14.0 restored the document backups (its own checks say how); the database goes.
    let at = mongo_dir(dir);
    assert_eq!(std::fs::read_to_string(at.join("n114_mongo.txt")).unwrap(), "ok", "1.14.0's document restore ran");
    let ids = std::fs::read_to_string(at.join("mongo.txt")).unwrap();
    let (id, dbn) = ids.trim().split_once('\n').unwrap();
    assert!(state_at(&at).backups.store.list(id).unwrap().iter().all(|e| e.damaged.is_none()));
    mongodb::Client::with_uri_str(std::env::var("TEST_MONGO_URL").unwrap()).await.unwrap().database(dbn).drop().await.unwrap();
    eprintln!("COMPAT ok: 1.14.0 read everything; its settings, prefs, notes, 问答 history and deletions kept");
}
