//! 2.0.0's files read by 1.18.0 (going back a version must keep working).
//!
//! Before a release, 1.18.0's own code is run on a data directory written by this tree:
//! `DBC_COMPAT_OUT=<dir> cargo test --test compat_1_18 write_fixture -- --ignored` writes it,
//! 1.18.0's code reads and changes it (a reader copied into the 1.18.0 tree), then
//! `DBC_COMPAT_VERIFY=<dir> … verify_fixture -- --ignored` checks here that everything still
//! reads and that 1.18.0 lost nothing.
//!
//! The files: settings, the connections, the tabs to reopen and their switch, a backup, a
//! MariaDB snapshot that names what it didn't back up (2.0.0), a scheduled task, the AI request log, the pause of the AI tools, `updates.json` and what an
//! update leaves in `update/`. 1.18.0 changes the settings, the task, the switch and
//! `updates.json`, restores the backup and adds to the history and the AI log. A field 2.0.0
//! adds to `updates.json` must survive 1.18.0 writing that file. A new file or field of 2.0.0
//! goes here too: written in `write_fixture`, checked in `verify_fixture`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

mod backup_common;

use std::path::Path;
use std::sync::Arc;

use backup_common::*;
use db_client_lib::agent::Agent;
use db_client_lib::ai::log::{Content, Entry, Log};
use db_client_lib::backup::before::Choice;
use db_client_lib::backup::format::{Head, NotBackedUp, TableRec, FORMAT};
use db_client_lib::backup::model::{Content as Kept, Source};
use db_client_lib::drivers::DbKind;
use db_client_lib::schedule::model::{Store as Tasks, Task};
use db_client_lib::store::history::{now_ms, HistoryQuery};
use db_client_lib::store::open_tabs::{OpenTabs, Prefs, Put};
use db_client_lib::store::redact::NOT_KEPT;
use db_client_lib::store::uservar::Linked;
use db_client_lib::update::prefs::Store as Updates;

const TEXT: &str = "SELECT name FROM customers -- 中文😀";
const LAST_CHECKED: i64 = 1_798_000_000_000;
/// A field a later version may add to `updates.json`; 1.18.0 keeps what it doesn't know.
const LATER: &str = "n200LaterField";

/// What was sent, oldest first.
const AI_SENT: [&str; 2] = [NOT_KEPT, "SELECT 1"];

/// What the MariaDB snapshot says it didn't back up.
fn not_backed_up() -> Vec<NotBackedUp> {
    vec![
        NotBackedUp { what: "systemVersioned".into(), names: vec!["vt".into()] },
        NotBackedUp { what: "sequence".into(), names: vec!["s1".into()] },
    ]
}

fn ai_sent(dir: &Path) -> Vec<String> {
    let log = Log::open(&dir.join("ai")).unwrap();
    let mut ids: Vec<i64> = log.list(10).unwrap().into_iter().map(|e| e.id).collect();
    ids.sort_unstable();
    ids.into_iter().map(|id| log.content(id).unwrap().sent.unwrap_or_default()).collect()
}

fn later_field(dir: &Path) -> Option<serde_json::Value> {
    let text = std::fs::read_to_string(dir.join("updates.json")).unwrap();
    serde_json::from_str::<serde_json::Value>(&text).unwrap().get(LATER).cloned()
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
    let file = dir.join("n200c.sqlite");
    std::fs::copy(Path::new(env!("CARGO_MANIFEST_DIR")).join("../examples/sample.sqlite"), &file).unwrap();
    let mut cfg = config(DbKind::Sqlite);
    cfg.name = "n200c_lite".into();
    cfg.file_path = Some(file.to_string_lossy().into_owned());
    let lite = env.add(cfg, None).await;
    let t = env.tab(&lite).await;
    let was = t.rows("SELECT name FROM customers WHERE id = 1").await;
    t.run_backup("UPDATE customers SET name = 'n200 changed' WHERE id = 1", Choice::Auto).await.unwrap();
    assert_eq!(env.list(&lite).len(), 1);
    drop(t);
    let task: Task = serde_json::from_value(serde_json::json!({
        "id": "n200_sched", "name": "n200 nightly", "enabled": true, "connId": lite,
        "action": { "type": "script", "source": { "type": "file", "path": "/n200/a.sql" } },
        "schedule": { "type": "daily", "hour": 3, "minute": 0 }
    }))
    .unwrap();
    Tasks::new(&dir).save_tasks(&[task]).unwrap();
    // A snapshot of a MariaDB database with a system-versioned table and a sequence, which it
    // names as not backed up (in the backup's head and in the list); written without a server.
    let mut mcfg = config(DbKind::Mysql);
    mcfg.name = "n200c_maria".into();
    let maria = env.add(mcfg, None).await;
    let head = Head {
        format: FORMAT,
        kind: DbKind::Mysql,
        origin: Default::default(),
        conn_id: maria.clone(),
        conn_name: "n200c_maria".into(),
        database: Some("shop".into()),
        schema: None,
        created_ms: now_ms(),
        source: Source::Snapshot { manual: true },
        content: Kept::Full,
        not_backed_up: not_backed_up(),
    };
    let store = &env.state.backups.store;
    let mut p = store.begin(&maria).unwrap();
    p.w().unwrap().head(&head).unwrap();
    p.w().unwrap().table(&TableRec { name: "plain".into(), ..Default::default() }, "shop").unwrap();
    store.commit(p, &head, "n200c_maria").unwrap();
    assert_eq!(env.list(&maria)[0].not_backed_up, not_backed_up());
    std::fs::write(dir.join("maria.txt"), &maria).unwrap();
    // The updates' own file, every field set, one more that 1.18.0 doesn't know, and what an
    // update may leave behind.
    let updates = Updates::load(&dir);
    updates
        .change(|p| {
            p.auto = false;
            p.last_checked = Some(LAST_CHECKED);
            p.skipped = Some("2.0.3".into());
            p.more.insert(LATER.into(), serde_json::json!({ "kept": true }));
        })
        .unwrap();
    assert!(later_field(&dir).is_some());
    std::fs::create_dir_all(dir.join("update/new-0123abcd")).unwrap();
    std::fs::write(dir.join("update/new-0123abcd/started"), "2.0.3").unwrap();
    // Every AI tool paused.
    std::fs::create_dir_all(dir.join("agent")).unwrap();
    std::fs::write(dir.join("agent/paused"), "1\n").unwrap();
    assert!(Agent::open(&dir.join("agent")).unwrap().is_paused());
    // The AI request log: a variable's setting sent, the variable used for a password later.
    let log = Log::open(&dir.join("ai")).unwrap();
    let linked = Arc::new(Linked::default());
    log.link(linked.clone());
    let e = Entry { at: now_ms(), task: "fix".into(), source: "anthropic".into(), status: "ok".into(), ..Default::default() };
    for sent in ["SET @p = 'n200pw'", "SELECT 1"] {
        log.add(&e, &Content { sent: Some(sent.into()), answer: Some("ok".into()) }, &[]).unwrap();
    }
    linked.set_open(["p".to_owned()].into());
    assert_eq!(log.forget_linked().unwrap(), 1);
    drop(log);
    assert_eq!(ai_sent(&dir), AI_SENT);
    // The tabs to reopen: a query, a Redis console with a line not run, a table.
    let tabs = OpenTabs::new(&dir);
    tabs.set_prefs(Prefs { restore_tabs: false }).unwrap();
    tabs.set_prefs(Prefs { restore_tabs: true }).unwrap();
    tabs.put(Put {
        active: Some(1),
        tabs: vec![
            serde_json::json!({ "kind": "query", "connId": lite, "database": null, "commitMode": "auto", "text": TEXT, "cursor": { "anchor": 7, "head": 11 }, "txOpen": false }),
            serde_json::json!({ "kind": "console", "connId": lite, "db": 0, "text": "GET 中文" }),
            serde_json::json!({ "kind": "table", "connId": lite, "database": null, "schema": null, "name": "customers", "view": "data" }),
        ],
        now: false,
    });
    tabs.write_now(true);
    for f in ["open_tabs.json", "app_prefs.json", "updates.json"] {
        assert!(dir.join(f).is_file(), "{f}");
    }
    std::fs::write(dir.join("ids.txt"), format!("{lite}\n{}\n", was[0][0])).unwrap();
    std::mem::forget(env);
}

#[tokio::test]
#[ignore = "checks DBC_COMPAT_VERIFY after 1.18.0's code ran on it"]
async fn verify_fixture() {
    let Ok(dir) = std::env::var("DBC_COMPAT_VERIFY") else { return };
    let dir = Path::new(&dir).to_owned();
    let ids = std::fs::read_to_string(dir.join("ids.txt")).unwrap();
    let mut it = ids.lines();
    let lite = it.next().unwrap().to_owned();
    let name = it.next().unwrap().to_owned();
    // 1.18.0 changed the version to skip and kept the rest, the field it doesn't know too.
    let u = Updates::load(&dir).get();
    assert!(!u.auto && u.last_checked == Some(LAST_CHECKED) && u.skipped.as_deref() == Some("2.0.4") && u.installing.is_none(), "{u:?}");
    assert_eq!(later_field(&dir), Some(serde_json::json!({ "kept": true })), "1.18.0 kept a field it doesn't know");
    let env = Env::at(dir.clone());
    assert_eq!(env.state.settings.get().history_max_days, 44, "1.18.0's change to the settings kept");
    let (tasks, _) = Tasks::new(&dir).load();
    assert_eq!((tasks.len(), tasks[0].name.as_str()), (1, "n200 changed by 1.18.0"));
    let list = env.list(&lite);
    assert!(list.len() >= 2 && list.iter().all(|e| e.damaged.is_none()), "{list:?}");
    for e in &list {
        env.read_all(e);
    }
    // 1.18.0 listed the MariaDB snapshot (it skips the field it doesn't know) and left its list
    // alone: what it didn't back up is still said.
    let maria = std::fs::read_to_string(dir.join("maria.txt")).unwrap();
    let list = env.list(&maria);
    assert!(list.len() == 1 && list[0].damaged.is_none(), "{list:?}");
    assert_eq!(list[0].not_backed_up, not_backed_up());
    env.read_all(&list[0]);
    let t = env.tab(&lite).await;
    assert_eq!(t.rows("SELECT name FROM customers WHERE id = 1").await, [[name]], "1.18.0's restore");
    drop(t);
    assert!(Agent::open(&dir.join("agent")).unwrap().is_paused(), "still paused");
    let tabs = OpenTabs::new(&dir);
    assert!(!tabs.prefs().restore_tabs, "1.18.0 turned it off");
    let h = env.state.history.list(&HistoryQuery { limit: Some(100), ..Default::default() }).unwrap();
    assert!(h.iter().any(|e| e.statement == TEXT), "1.18.0's query in the history: {h:?}");
    assert_eq!(ai_sent(&dir), [AI_SENT[0], AI_SENT[1], "sent by 1.18.0"]);
    eprintln!("COMPAT ok: 1.18.0 read and changed the settings, the task, the backup, the tabs to reopen, read the MariaDB snapshot, updates.json and the AI request log; the pause and a field it doesn't know came back as written");
    std::mem::forget(env);
}
