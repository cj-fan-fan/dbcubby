//! 1.17.0's files read by 1.16.0 (going back a version must keep working).
//!
//! Before a release, 1.16.0's own code is run on a data directory written by this tree:
//! `DBC_COMPAT_OUT=<dir> cargo test --test compat_1_16 write_fixture -- --ignored` writes it,
//! 1.16.0's code reads and changes it (a small reader copied into the 1.16.0
//! tree), then `DBC_COMPAT_VERIFY=<dir> … verify_fixture -- --ignored` checks here that
//! everything still reads and that 1.16.0 lost nothing; last, 1.16.0 reads the backup records
//! 1.17.0 read again (`reads_after_scrub`).
//!
//! What 1.17.0 writes that 1.16.0 hasn't seen: `open_tabs.json` (the tabs to reopen) and
//! `app_prefs.json` (its switch), `last_crash.json` (where the last crash was, for 报告问题) and
//! `backups/own/<conn>.swaps.json` (a two-step swap's records, kept from 1.16.0 on purpose); and,
//! as every version, settings, a backup and a scheduled task. What 1.17.0 changes in files
//! 1.16.0 reads: the agent activity log (`agent/activity.sqlite`, entries read again by the new
//! password rules, then `VACUUM`) and the backup catalog (statements an older version recorded,
//! read again; the backup files themselves untouched).
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

mod backup_common;

use std::path::Path;

use backup_common::*;
use db_client_lib::agent::log::{ActivityLog, ActivityQuery, NewActivity, Outcome};
use db_client_lib::backup::before::Choice;
use db_client_lib::backup::model::Source;
use db_client_lib::backup::restore::unfinished;
use db_client_lib::drivers::DbKind;
use db_client_lib::report::crash;
use db_client_lib::schedule::model::{Action, Store, Task};
use db_client_lib::store::history::HistoryQuery;
use db_client_lib::store::open_tabs::{OpenTabs, Prefs, Put};
use db_client_lib::store::redact::NOT_KEPT;

/// A query tab's text: Chinese and an emoji, cut nowhere.
const TEXT: &str = "SELECT name FROM customers -- 中文😀";

/// The agent activity log's statements after 1.17.0 read them again: the two with a password
/// the fixed text (nothing kept hidden in part), one without a password as it was.
const AGENT_AFTER: [&str; 3] = [
    db_client_lib::store::redact::NOT_KEPT,
    db_client_lib::store::redact::NOT_KEPT,
    TEXT,
];

/// The statement 1.16.0 records with a password (its rules don't see one in a comment), and as
/// 1.17.0 reads it again: not kept.
const N116_STATEMENT: &str = "UPDATE customers SET name = 'n116' WHERE id = 2 -- token: hunter2";
const N116_STATEMENT_AFTER: &str = db_client_lib::store::redact::NOT_KEPT;

fn statement(s: &Source) -> Option<&str> {
    match s {
        Source::BeforeChange { statement, .. } => statement.as_deref(),
        _ => None,
    }
}

/// Every backup file's bytes (not the catalog).
fn backup_files(dir: &Path, out: &mut Vec<(std::path::PathBuf, Vec<u8>)>) {
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let p = e.path();
        if p.is_dir() {
            backup_files(&p, out);
        } else if p.extension().is_some_and(|x| x == "dbcbak") {
            out.push((p.clone(), std::fs::read(&p).unwrap()));
        }
    }
}

/// A two-step swap's record as 1.17.0 writes it (with a problem, so the backups page lists it).
fn swap_record() -> serde_json::Value {
    serde_json::json!([{
        "database": "main", "table": "__dbc_old_0123456789",
        "repair": { "table": "customers", "swapped": false, "triggers": [], "fks": [], "constraints": [] },
        "problems": [{ "what": "putBack", "name": "__dbc_old_0123456789", "error": "n117 compat" }]
    }])
}

#[tokio::test]
#[ignore = "writes DBC_COMPAT_OUT for the check with the previous version's code"]
async fn write_fixture() {
    let Ok(out) = std::env::var("DBC_COMPAT_OUT") else { return };
    let dir = Path::new(&out).to_owned();
    let env = Env::at(dir.clone());
    let mut s = env.state.settings.get();
    s.history_max_days = 33;
    env.state.settings.set(s).unwrap();
    // A SQLite backup.
    let file = dir.join("n117c.sqlite");
    std::fs::copy(Path::new(env!("CARGO_MANIFEST_DIR")).join("../examples/sample.sqlite"), &file).unwrap();
    let mut cfg = config(DbKind::Sqlite);
    cfg.name = "n117c_lite".into();
    cfg.file_path = Some(file.to_string_lossy().into_owned());
    let lite = env.add(cfg, None).await;
    let t = env.tab(&lite).await;
    let was = t.rows("SELECT name FROM customers WHERE id = 1").await;
    t.run_backup("UPDATE customers SET name = 'n117 changed' WHERE id = 1", Choice::Auto).await.unwrap();
    assert_eq!(env.list(&lite).len(), 1);
    drop(t);
    // A scheduled script.
    let task: Task = serde_json::from_value(serde_json::json!({
        "id": "n117_sched", "name": "n117 nightly", "enabled": true, "connId": lite,
        "action": { "type": "script", "source": { "type": "file", "path": "/n117/a.sql" } },
        "schedule": { "type": "daily", "hour": 3, "minute": 0 }
    }))
    .unwrap();
    Store::new(&dir).save_tasks(&[task]).unwrap();
    // A two-step swap's record, where 1.16.0 doesn't look.
    let own = dir.join("backups").join("own");
    std::fs::create_dir_all(&own).unwrap();
    std::fs::write(own.join(format!("{lite}.swaps.json")), serde_json::to_vec(&swap_record()).unwrap()).unwrap();
    // The agent activity log with entries as 1.16.0 kept them, read again by 1.17.0's rules.
    let agent = dir.join("agent");
    std::fs::create_dir_all(&agent).unwrap();
    let log = ActivityLog::open(&agent).unwrap();
    let entry = |st: &str| NewActivity {
        client: "n117-client".into(),
        conn_id: Some(lite.clone()),
        conn_name: Some("n117c_lite".into()),
        kind: Some(DbKind::Sqlite),
        database: None,
        tool: "run_query".into(),
        statement: Some(st.into()),
        outcome: Outcome::Ok,
        rows: Some(1),
        elapsed_ms: 1.0,
        decision: None,
        final_statement: None,
        message: None,
        made: Vec::new(),
        backup_id: None,
    };
    let ids: Vec<i64> = ["SELECT 1", "SELECT 2", TEXT].iter().map(|st| log.insert(entry(st)).unwrap()).collect();
    {
        let raw = rusqlite::Connection::open(agent.join("activity.sqlite")).unwrap();
        raw.execute("UPDATE activity SET statement = 'SELECT 1 -- token: hunter2' WHERE id = ?1", [ids[0]]).unwrap();
        raw.execute("UPDATE activity SET statement = ?2 WHERE id = ?1", rusqlite::params![ids[1], "SET @p = 'hunter2'; CREATE USER x IDENTIFIED BY @p"]).unwrap();
    }
    assert_eq!(log.scrub_old().unwrap(), 2);
    drop(log);
    for f in ["activity.sqlite", "activity.sqlite-wal"] {
        let bytes = std::fs::read(agent.join(f)).unwrap_or_default();
        assert!(!bytes.windows(7).any(|w| w == b"hunter2"), "{f}");
    }
    // The last crash, written by the panic hook the app installs.
    crash::install(&dir, "1.17.0".into(), "n117c · 2026-12-19".into());
    let _ = std::panic::catch_unwind(|| panic!("n117 compat crash"));
    let _ = std::panic::take_hook();
    assert!(crash::read(&dir).is_some_and(|c| c.version == "1.17.0"));
    // The tabs to reopen, after the switch was turned off and on again (so app_prefs.json is there).
    let tabs = OpenTabs::new(&dir);
    tabs.set_prefs(Prefs { restore_tabs: false }).unwrap();
    tabs.set_prefs(Prefs { restore_tabs: true }).unwrap();
    tabs.put(Put {
        active: Some(1),
        tabs: vec![
            serde_json::json!({ "kind": "query", "connId": lite, "database": null, "commitMode": "auto", "text": TEXT, "cursor": { "anchor": 7, "head": 11 }, "txOpen": false }),
            serde_json::json!({ "kind": "table", "connId": lite, "database": null, "schema": null, "name": "customers", "view": "data" }),
        ],
        now: false,
    });
    tabs.write_now(true);
    for f in ["open_tabs.json", "app_prefs.json", "last_crash.json"] {
        assert!(dir.join(f).is_file(), "{f}");
    }
    std::fs::write(dir.join("ids.txt"), format!("{lite}\n{}\n", was[0][0])).unwrap();
    std::mem::forget(env);
}

#[tokio::test]
#[ignore = "checks DBC_COMPAT_VERIFY after 1.16.0's code ran on it"]
async fn verify_fixture() {
    let Ok(dir) = std::env::var("DBC_COMPAT_VERIFY") else { return };
    let dir = Path::new(&dir).to_owned();
    let ids = std::fs::read_to_string(dir.join("ids.txt")).unwrap();
    let mut it = ids.lines();
    let lite = it.next().unwrap().to_owned();
    let name = it.next().unwrap().to_owned();
    let env = Env::at(dir.clone());
    assert_eq!(env.state.settings.get().history_max_days, 44, "1.16.0's change to the settings kept");
    let (tasks, _) = Store::new(&dir).load();
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].name, "n117 changed by 1.16.0");
    assert!(matches!(&tasks[0].action, Action::Script { .. }), "{:?}", tasks[0].action);
    // The backup 1.17.0 made, and the one 1.16.0 made before its restore: both read.
    let list = env.list(&lite);
    assert!(list.len() >= 2 && list.iter().all(|e| e.damaged.is_none()), "{list:?}");
    for e in &list {
        env.read_all(e);
    }
    let t = env.tab(&lite).await;
    assert_eq!(t.rows("SELECT name FROM customers WHERE id = 1").await, [[name]], "1.16.0's restore");
    drop(t);
    // The new files, as 1.17.0 left them.
    let tabs = OpenTabs::new(&dir);
    assert!(tabs.prefs().restore_tabs);
    let loaded = tabs.load();
    assert!(!loaded.crashed && loaded.renamed.is_none(), "{loaded:?}");
    assert_eq!(loaded.tabs.len(), 2);
    assert_eq!(loaded.tabs[0]["text"], TEXT);
    assert_eq!(loaded.tabs[1]["name"], "customers");
    assert_eq!(loaded.active, Some(1));
    let c = crash::read(&dir).expect("last_crash.json");
    assert_eq!(c.version, "1.17.0");
    let u = unfinished(&env.state, &lite).await;
    assert!(u.len() == 1 && u[0].leftover == "__dbc_old_0123456789" && u[0].table == "customers", "{u:?}");
    // The agent activity log 1.17.0 read again, after 1.16.0 opened it: as 1.17.0 left it.
    let log = ActivityLog::open(&dir.join("agent")).unwrap();
    let mut got: Vec<String> = log.list(&ActivityQuery::default()).unwrap().into_iter().filter_map(|a| a.statement).collect();
    got.reverse();
    assert_eq!(got, AGENT_AFTER, "newest first in the list");
    assert_eq!(log.scrub_old().unwrap(), 0, "read once");
    drop(log);
    // The query history 1.16.0 kept of a password set in a variable, then used: the variable's
    // name hidden with what follows it, so on that connection every variable set to a string
    // is replaced (decision A; a number left), as the app reads them again at start (the
    // variables first, then the entries); the variable used in a `WHERE` and another
    // connection's left; the same for a statement put together for PREPARE.
    let history_of = || -> Vec<String> {
        let l = env.state.history.list(&HistoryQuery { limit: Some(1000), ..Default::default() }).unwrap();
        l.into_iter().rev().filter(|e| e.conn_id.starts_with("n116_")).map(|e| e.statement).collect()
    };
    let kept = history_of();
    assert_eq!(kept.len(), 9, "{kept:?}");
    assert_eq!(kept[1], "CREATE USER x IDENTIFIED BY ***", "as 1.16.0 kept it");
    let uses = env.state.history.password_uses().unwrap();
    assert!(uses.get("n116_my").is_some_and(|v| v.contains(db_client_lib::store::uservar::HIDDEN)), "{uses:?}");
    assert!(uses.get("n116_dyn").is_some_and(|v| v.contains(db_client_lib::store::uservar::HIDDEN)), "{uses:?}");
    assert!(!uses.contains_key("n116_other"), "{uses:?}");
    // The other one: 1.16.0's change with a password in a comment (run as its editor runs
    // statements, so in its query history too).
    let others = |w: &str| -> Vec<String> {
        let l = env.state.history.list(&HistoryQuery { limit: Some(1000), ..Default::default() }).unwrap();
        l.into_iter().filter(|e| !e.conn_id.starts_with("n116_") && e.statement.contains(w)).map(|e| e.statement).collect()
    };
    assert_eq!(others("hunter2"), [N116_STATEMENT]);
    assert_eq!(env.state.history.count_old().unwrap(), 5);
    assert_eq!(env.state.history.scrub_old().unwrap(), 5);
    assert!(others("hunter2").is_empty());
    let after = history_of();
    assert_eq!(after, [NOT_KEPT, NOT_KEPT, "SET @uid = 5", "SELECT * FROM t WHERE id = @uid", "SET @p = 'n116other'", NOT_KEPT, NOT_KEPT, "PREPARE st FROM @s", "EXECUTE st"]);
    assert_eq!(env.state.history.scrub_old().unwrap(), 0, "read once");
    for f in ["history.sqlite", "history.sqlite-wal"] {
        let bytes = std::fs::read(dir.join(f)).unwrap_or_default();
        assert!(!bytes.windows(7).any(|w| w == b"hunter2"), "{f}");
    }
    // The backup 1.16.0 recorded with a password: read again, in the catalog only.
    let mut files_before = Vec::new();
    backup_files(&dir.join("backups"), &mut files_before);
    assert!(!files_before.is_empty());
    assert!(env.list(&lite).iter().any(|e| statement(&e.source) == Some(N116_STATEMENT)), "1.16.0 recorded it as it was");
    assert_eq!(env.state.backups.store.scrub_statements(&uses), 1);
    let list = env.list(&lite);
    assert!(list.iter().any(|e| statement(&e.source) == Some(N116_STATEMENT_AFTER)), "{list:?}");
    assert!(list.iter().all(|e| !statement(&e.source).unwrap_or_default().contains("hunter2")));
    let mut files_after = Vec::new();
    backup_files(&dir.join("backups"), &mut files_after);
    assert_eq!(files_after, files_before, "the backup files themselves untouched");
    eprintln!("COMPAT ok: 1.16.0 read and changed settings, the task and the backup; the tabs to reopen, their switch, the last crash and the swap's record came back as 1.17.0 wrote them; the agent log as 1.17.0 left it; 1.16.0's query history of a password set in a variable read again, both entries; 1.16.0's backup record with a password read again, the backup files untouched");
    // The folder stays for 1.16.0's second pass (the script deletes it).
    std::mem::forget(env);
}
