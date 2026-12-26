//! For the next version: its files read by 1.15.0 (going back a version must keep working).
//!
//! Before a release, 1.15.0's own code is run on a data directory written by this tree:
//! `DBC_COMPAT_OUT=<dir> cargo test --test compat_1_15 write_fixture -- --ignored` writes it,
//! 1.15.0's code reads and changes it (a small reader copied into the 1.15.0
//! tree), then `DBC_COMPAT_VERIFY=<dir> … verify_fixture -- --ignored` checks here that
//! everything still reads and that 1.15.0 lost nothing.
//!
//! As written for 1.15.0 the fixture holds everything 1.15.0 stores: two profiles (one with a
//! saved password), settings, AI prefs and per-connection AI levels, request-log rows of the
//! 问答 tasks, 问答's settings / history (with a follow-up) / saved overview, a table note and
//! the overview term in the notes; and 1.15.0's novice.json (simple mode, a name switch per
//! connection) and notes/<id>.display.json (a name column and two display rules). The next version adds its new files and fields to
//! `write_new_files` and checks them in `verify_fixture`; 1.15.0 must leave every file it
//! doesn't know byte for byte as it was (the reader checks that).

mod backup_common;

use std::path::Path;
use std::sync::Arc;

use db_client_lib::ai::log::{Content, Entry};
use db_client_lib::ai::prefs::{AiPrefs, ConnAi, SendLevel, SourceKind};
use db_client_lib::ai::Ai;
use db_client_lib::backup::model::Origin;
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
        question: format!("n115c question {id}"),
        assumptions: vec![Assumption { text: "n115c this week = Monday to today".into(), edited: parent.is_some() }],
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
    let pg: ConnectionConfig = serde_json::from_value(serde_json::json!({"name": "n115c_pg", "kind": DbKind::Postgres, "host": "localhost", "savePassword": true})).unwrap();
    let pg = state.store.upsert(pg).await.unwrap();
    state.secrets.set_password(&pg.id, "n115c-pw").unwrap();
    let file = dir.join("n115c_compat.sqlite");
    std::fs::copy(sample_sqlite(), &file).unwrap();
    let lite: ConnectionConfig = serde_json::from_value(serde_json::json!({"name": "n115c_lite", "kind": DbKind::Sqlite, "filePath": file.to_string_lossy()})).unwrap();
    let lite = state.store.upsert(lite).await.unwrap();
    let ai = Ai::open(dir).unwrap();
    ai.prefs.set(AiPrefs { source: SourceKind::ClaudeCode, ..AiPrefs::default() }).unwrap();
    ai.prefs.set_conn(&lite.id, ConnAi { send: SendLevel::Schema, local_only: false }).unwrap();
    for task in ["ask", "summarize", "overview"] {
        let e = Entry { at: now_ms(), task: task.into(), source: "claudeCode".into(), conn_id: lite.id.clone(), conn_name: "n115c_lite".into(), database: "main".into(), total_ms: 2000, status: "ok".into(), ..Default::default() };
        ai.log.add(&e, &Content { sent: Some(format!("n115c {task} sent")), answer: Some("{}".into()) }, &[]).unwrap();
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
        o.databases.insert("main".into(), SavedOverview { text: "n115c a shop".into(), saved_at: 1, edited: true });
    })
    .unwrap();
    let notes = Notes::new(dir);
    notes
        .update(&lite.id, "main", |n, now| {
            let t = n.table_mut(None, "customers", db_client_lib::notes::TargetKind::Table);
            t.text = "n115c customers who bought".into();
            t.updated_at = now;
            n.terms.push(db_client_lib::notes::model::Term {
                name: db_client_lib::commands::qa::overview_term_name().to_owned(),
                definition: "n115c a shop (AI)".into(),
                updated_at: now,
                ..Default::default()
            });
            Ok(())
        })
        .unwrap();
    // novice.json (the interface mode and switches) and notes/<id>.display.json (the grid's
    // display rules and name columns).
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
    // 1.15.1: renamed.json (the note about the old app was closed).
    db_client_lib::renamed::dismiss(dir).unwrap();
    // A MySQL restore that didn't finish, with where it ran (1.15 doesn't know that field).
    let at = serde_json::to_value(Origin::of(&ConnectionConfig { kind: DbKind::Mysql, ..pg.clone() }, None)).unwrap();
    let left = serde_json::json!([{"database": "shop", "table": "__dbc_old_0123456789", "repair": {"table": "orders", "swapped": true},
        "problems": [{"what": "keptOld", "name": "__dbc_old_0123456789", "error": ""}], "origin": at}]);
    state.backups.store.write_own(&lite.id, "leftovers", left.to_string().as_bytes()).unwrap();
    (pg.id, lite.id)
}

/// 1.15.1: PostgreSQL backups whose records say how the tables hang together and what isn't in
/// them, in a data directory of their own (`partitions/`) and a database of their own:
/// the reader lists, reads, restores and undoes them with 1.15.0's code.
async fn write_partitions(dir: &Path) {
    use backup_common::*;
    use db_client_lib::backup::before::Choice;
    let Some((cfg, pw)) = pg_from_env() else { return skipped("compat_1_15 partitions", "TEST_PG_URL not set") };
    std::fs::create_dir_all(dir).unwrap();
    let env = Env::at(dir.to_owned());
    let admin = env.add(cfg.clone(), pw.clone()).await;
    let db = format!("n1151b_compat_{}", short());
    env.tab(&admin).await.ok(&format!("CREATE DATABASE {db}")).await;
    let id = env.add(ConnectionConfig { id: String::new(), database: Some(db.clone()), ..cfg }, pw.clone()).await;
    let t = env.tab(&id).await;
    for s in [
        "CREATE TABLE p (id INT PRIMARY KEY, v INT) PARTITION BY RANGE (id)",
        "CREATE TABLE p1 PARTITION OF p FOR VALUES FROM (0) TO (100)",
        "CREATE TABLE p2 PARTITION OF p FOR VALUES FROM (100) TO (1000)",
        "INSERT INTO p SELECT i, i FROM generate_series(1, 200) i",
        "CREATE EXTENSION postgres_fdw",
        "CREATE SERVER far FOREIGN DATA WRAPPER postgres_fdw OPTIONS (host '127.0.0.1', port '1')",
        "CREATE TABLE q (id INT, v INT) PARTITION BY RANGE (id)",
        "CREATE TABLE q1 PARTITION OF q FOR VALUES FROM (0) TO (10)",
        "CREATE FOREIGN TABLE q2 PARTITION OF q FOR VALUES FROM (10) TO (20) SERVER far",
        "INSERT INTO q VALUES (1, 1)",
        "CREATE TABLE r (id INT PRIMARY KEY, v INT)",
        "INSERT INTO r VALUES (1, 1), (2, 2)",
        "ALTER TABLE r ENABLE ROW LEVEL SECURITY",
        "ALTER TABLE r FORCE ROW LEVEL SECURITY",
        "CREATE POLICY pol ON r USING (id = 1)",
    ] {
        t.ok(s).await;
    }
    // An account that sees one row of `r`.
    let (role, rpw) = (format!("{db}_o"), short());
    t.ok(&format!("CREATE ROLE {role} LOGIN PASSWORD '{rpw}'")).await;
    for n in ["p", "p1", "p2", "q", "q1", "q2", "r"] {
        t.ok(&format!("ALTER TABLE {n} OWNER TO {role}")).await;
    }
    let cfg = env.state.store.get(&id).await.unwrap();
    let own = env.add(ConnectionConfig { id: String::new(), user: Some(role.clone()), ..cfg }, Some(rpw)).await;
    let snap = db_client_lib::commands::backup::backup_snapshot_now_in(&env.state, &own).await.unwrap();
    // (The way to the server, which 1.15 doesn't know: in the file and in the list.)
    assert_eq!(snap.origin.via, Some(Vec::new()));
    let said = |n: &str| snap.tables.iter().find(|x| x.name == n).and_then(|x| x.relation.clone()).unwrap();
    assert!(said("p").partitioned && said("p1").parents == ["public.p"] && said("q").left_out[0].why == "foreignTable" && said("r").left_out[0].why == "rowSecurity", "{snap:?}");
    let t = env.tab(&id).await;
    t.run_backup("DELETE FROM p WHERE id > 0", Choice::Skip).await.unwrap();
    t.run_backup("UPDATE r SET v = 9", Choice::Skip).await.unwrap();
    t.run_backup("INSERT INTO p VALUES (7, 70)", Choice::Skip).await.unwrap();
    // Kept for 1.15.0's code (`Env` deletes its directory when it goes).
    std::fs::write(dir.join("db.txt"), format!("{id}\n{own}\n{db}\n{role}\n")).unwrap();
    std::mem::forget(env);
}

#[tokio::test]
#[ignore = "writes DBC_COMPAT_OUT for the check with the previous version's code"]
async fn write_fixture() {
    let Ok(out) = std::env::var("DBC_COMPAT_OUT") else { return };
    let (pg, lite) = write_new_files(Path::new(&out)).await;
    std::fs::write(Path::new(&out).join("ids.txt"), format!("{pg}\n{lite}\n")).unwrap();
    write_partitions(&Path::new(&out).join("partitions")).await;
}

#[tokio::test]
#[ignore = "checks DBC_COMPAT_VERIFY after 1.15.0's code ran on it"]
async fn verify_fixture() {
    let Ok(dir) = std::env::var("DBC_COMPAT_VERIFY") else { return };
    let dir = Path::new(&dir);
    let ids = std::fs::read_to_string(dir.join("ids.txt")).unwrap();
    let mut it = ids.lines();
    let pg = it.next().unwrap().to_owned();
    let lite = it.next().unwrap().to_owned();
    let state = state_at(dir);
    // 1.15.0's changes are there.
    assert_eq!(state.settings.get().history_max_days, 44);
    assert_eq!(state.store.list().await.len(), 1, "1.15.0 removed the PostgreSQL profile");
    assert_eq!(state.secrets.get_password(&pg).unwrap(), None);
    let ai = Ai::open(dir).unwrap();
    assert_eq!(ai.prefs.get().source, SourceKind::ClaudeCode);
    assert_eq!(ai.prefs.get().max_tables, 33, "1.15.0's change to the AI prefs kept");
    let tasks: Vec<String> = ai.log.list(100).unwrap().into_iter().map(|e| e.task).collect();
    for t in ["ask", "summarize", "overview", "generate"] {
        assert!(tasks.iter().any(|x| x == t), "{t} in {tasks:?}");
    }
    // 问答's files: what 1.15.0 added is there, or (a newer format it refused to change) the
    // file is as it was.
    let qa = QaStore::new(dir);
    let s = qa.settings();
    assert_eq!((s.timeout_secs, s.max_rows), (20, 500));
    assert_eq!(s.conn(&lite).auto_run, Some(false));
    let h = qa.history(&lite).unwrap();
    let wrote = std::fs::read_to_string(dir.join("n115_qa_write.txt")).unwrap();
    match wrote.trim() {
        "ok" => assert_eq!(h.entries.len(), 3, "1.15.0's follow-up kept"),
        "refused" => assert_eq!(h.entries.len(), 2),
        other => panic!("n115_qa_write.txt: {other}"),
    }
    assert_eq!(h.entries.iter().find(|e| e.id == "q2").unwrap().parent.as_deref(), Some("q1"));
    assert_eq!(qa.overview(&lite).unwrap().databases.get("main").unwrap().text, "n115c a shop");
    let notes = Notes::new(dir).get(&lite, "main");
    assert_eq!(notes.table(None, "customers").unwrap().text, "n115c changed by 1.15.0");
    assert!(notes.terms.iter().any(|t| t.name == db_client_lib::commands::qa::overview_term_name() && t.definition == "n115c a shop (AI)"), "overview term kept");
    // 1.15.0's changes to novice.json and the display rules are there.
    let novice = db_client_lib::novice::Novice::new(dir, db_client_lib::novice::detect(dir, dir));
    let v = novice.view();
    assert!(!v.mode.simple() && !v.ask && !v.glossary, "{v:?}");
    assert_eq!(v.fk_labels.get(&lite), Some(&false));
    assert!(!v.fk_labels.contains_key(&pg), "1.15.0 deleted the profile and its switch");
    let displays = db_client_lib::novice::display::Displays::new(dir);
    let d = displays.get(&lite, "main");
    assert_eq!(d.len(), 2, "1.15.0's added table kept");
    assert_eq!(d.iter().find(|t| t.table == "orders").and_then(|t| t.label_column.as_deref()), Some("number"));
    assert!(displays.get(&pg, "main").is_empty(), "1.15.0 deleted the profile's display rules");
    let renamed = std::fs::read(dir.join(db_client_lib::renamed::FILE_NAME)).unwrap();
    assert!(serde_json::from_slice::<db_client_lib::renamed::RenamedFile>(&renamed).unwrap().dismissed);
    let parts = dir.join("partitions");
    if let Ok(names) = std::fs::read_to_string(parts.join("db.txt")) {
        use backup_common::*;
        let v: Vec<&str> = names.lines().collect();
        let (cfg, pw) = pg_from_env().unwrap();
        let env = Env::at(parts);
        // 1.15.0 made backups before its own restores; everything still reads here.
        let list = env.list(v[1]);
        assert!(list.iter().all(|e| e.damaged.is_none()) && env.list(v[0]).iter().any(|e| !e.source.is_snapshot()), "{list:?}");
        env.read_all(&list[0]);
        let admin = env.add(cfg, pw).await;
        let t = env.tab(&admin).await;
        t.ok(&format!("DROP DATABASE {} WITH (FORCE)", v[2])).await;
        t.ok(&format!("DROP ROLE {}", v[3])).await;
        eprintln!("COMPAT ok: partitions");
    }
    eprintln!("COMPAT ok: 1.15.0 read everything; its settings, prefs, notes, 问答 history and deletions kept");
}
