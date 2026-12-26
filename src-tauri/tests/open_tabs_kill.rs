//! 1.17.0: the tab that ran `SET @p = '…'` is already in
//! `open_tabs.json` when a statement using `@p` where a password goes is run. The file is
//! written again at once, on the thread that records the statement in the query history, so a
//! `kill -9` right after finds no password in it, nor a temporary file left. The app is played
//! by a child process (this test run again), killed for real; the two tell each other where
//! they are through marker files (the test harness keeps the child's output). No database
//! needed.
#![allow(clippy::disallowed_methods)]

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use db_client_lib::drivers::DbKind;
use db_client_lib::store::history::{History, NewEntry};
use db_client_lib::store::open_tabs::{OpenTabs, Put};
use db_client_lib::store::settings::Settings;
use db_client_lib::store::uservar::Linked;

const CHILD_DIR: &str = "V117_TABS_CHILD_DIR";
const CHILD_PW: &str = "V117_TABS_CHILD_PW";

fn child(dir: &Path, pw: &str) {
    let history = History::open(dir, Settings::load(dir)).unwrap();
    let linked = Arc::new(Linked::default());
    linked.add(history.used());
    let tabs = OpenTabs::new(dir);
    tabs.link(linked);
    let _ = tabs.load();
    let tab = |text: String| serde_json::json!({ "kind": "query", "connId": "c1", "dbKind": "mysql", "text": text });
    tabs.put(Put { active: Some(0), tabs: vec![tab(format!("SET @p = '{pw}'")), tab("SELECT 1".into())], now: false });
    tabs.write_now(false);
    std::fs::write(dir.join("written"), b"").unwrap();
    assert!(appears(&dir.join("go")), "the parent didn't answer");
    // As the editor records 查询 3's statement (MySQL refuses the variable there; the history
    // keeps failed statements too).
    let entry = NewEntry {
        conn_id: "c1".into(),
        conn_name: "c1".into(),
        kind: DbKind::Mysql,
        database: None,
        statement: "CREATE USER x IDENTIFIED BY @p".into(),
        executed_at: 0,
        elapsed_ms: 1.0,
        rows: None,
        has_more: false,
        affected: None,
        error: Some("You have an error in your SQL syntax".into()),
    };
    history.insert_full(entry, None, None).unwrap();
    std::fs::write(dir.join("noted"), b"").unwrap();
    std::thread::sleep(Duration::from_secs(60));
}

/// Whether `path` appears within 60 s.
fn appears(path: &Path) -> bool {
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(60) {
        if path.exists() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    false
}

#[test]
fn killed_right_after_the_variable_is_used() {
    if let (Ok(dir), Ok(pw)) = (std::env::var(CHILD_DIR), std::env::var(CHILD_PW)) {
        child(&PathBuf::from(dir), &pw);
        return;
    }
    let dir = std::env::temp_dir().join(format!("v117_tabs_kill_{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(&dir).unwrap();
    let pw = ["Hq7", "zXv", &uuid::Uuid::new_v4().simple().to_string()[..4]].concat();
    let mut app = Command::new(std::env::current_exe().unwrap())
        .args(["killed_right_after_the_variable_is_used", "--exact", "--nocapture", "--test-threads=1"])
        .env(CHILD_DIR, &dir)
        .env(CHILD_PW, &pw)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let file = || std::fs::read_to_string(dir.join("open_tabs.json")).unwrap();
    if !appears(&dir.join("written")) {
        let _ = app.kill();
        panic!("the child didn't write the tabs");
    }
    assert!(file().contains(&pw), "the SET tab on disk before");
    std::fs::write(dir.join("go"), b"").unwrap();
    if !appears(&dir.join("noted")) {
        let _ = app.kill();
        panic!("the child didn't record the statement");
    }
    app.kill().unwrap();
    let status = app.wait().unwrap();
    assert!(!status.success(), "killed");
    let text = file();
    assert_eq!(text.matches(&pw).count(), 0, "open_tabs.json holds the password");
    let v: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(v["tabs"][0]["notSaved"], "password");
    assert_eq!(v["tabs"][1]["text"], "SELECT 1");
    assert_eq!(v["closedCleanly"], false);
    let left: Vec<String> = std::fs::read_dir(&dir).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).filter(|n| n.contains(".tmp-")).collect();
    assert!(left.is_empty(), "temporary files left: {left:?}");
    println!("killed after the statement was recorded: open_tabs.json holds the password 0 times, no temporary file");
    std::fs::remove_dir_all(&dir).unwrap();
}
