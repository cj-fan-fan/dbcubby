//! 1.16.0's files read by 1.15.2 (going back a version must keep working).
//!
//! Before a release, 1.15.2's own code is run on a data directory written by this tree:
//! `DBC_COMPAT_OUT=<dir> cargo test --test compat_1_15_2 write_fixture -- --ignored` writes it,
//! 1.15.2's code reads and changes it (a small reader copied into the 1.15.2
//! tree), then `DBC_COMPAT_VERIFY=<dir> … verify_fixture -- --ignored` checks here that
//! everything still reads and that 1.15.2 lost nothing.
//!
//! What 1.16.0 writes that 1.15.2 hasn't seen: a SQLite backup whose table record names the
//! views that read the table (`viewsLeftOut`), the app's lock in the data folder itself
//! (`app.lock`, next to `agent/app.lock`) and `folder_check.json` (the data folder still to be
//! looked at); and, as every version, settings and a scheduled task.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

mod backup_common;

use std::path::Path;

use backup_common::*;
use db_client_lib::backup::before::Choice;
use db_client_lib::backup::format::Rec;
use db_client_lib::drivers::DbKind;
use db_client_lib::folder_guard::{at_start, System};
use db_client_lib::platform::DirAccess;
use db_client_lib::schedule::model::{Action, Store, Task};

/// Others could change the folder: the check is written and stays to be answered.
const OPEN: System = System { access: |_| Ok(DirAccess { mine: true, private: false }), close: |_, _| Ok(()), remote: |_| false };
/// The folder is the owner's alone.
const CLOSED: System = System { access: |_| Ok(DirAccess { mine: true, private: true }), close: |_, _| Ok(()), remote: |_| false };

/// The views the backup's `customers` record names as left out.
fn views_left_out(env: &Env, e: &db_client_lib::backup::model::Entry) -> Vec<String> {
    env.read_all(e)
        .into_iter()
        .filter_map(|r| match r {
            Rec::Table(t) if t.name == "customers" => Some(t.attach.views_left_out.into_iter().map(|v| v.name).collect::<Vec<_>>()),
            _ => None,
        })
        .flatten()
        .collect()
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
    // A SQLite backup of a table the sample's views and two more read (one through the other).
    let file = dir.join("n1152c.sqlite");
    std::fs::copy(Path::new(env!("CARGO_MANIFEST_DIR")).join("../examples/sample.sqlite"), &file).unwrap();
    rusqlite::Connection::open(&file)
        .unwrap()
        .execute_batch("CREATE VIEW n1152_v AS SELECT id, name FROM customers; CREATE VIEW n1152_w AS SELECT * FROM n1152_v;")
        .unwrap();
    let mut cfg = config(DbKind::Sqlite);
    cfg.name = "n1152c_lite".into();
    cfg.file_path = Some(file.to_string_lossy().into_owned());
    let lite = env.add(cfg, None).await;
    let t = env.tab(&lite).await;
    let was = t.rows("SELECT name FROM customers WHERE id = 1").await;
    t.run_backup("UPDATE customers SET name = 'n1152 changed' WHERE id = 1", Choice::Auto).await.unwrap();
    let list = env.list(&lite);
    assert_eq!(list.len(), 1);
    let named = views_left_out(&env, &list[0]);
    assert!(named.ends_with(&["n1152_v".to_owned(), "n1152_w".to_owned()]), "{named:?}");
    drop(t);
    // A scheduled script.
    let task: Task = serde_json::from_value(serde_json::json!({
        "id": "n1152_sched", "name": "n1152 nightly", "enabled": true, "connId": lite,
        "action": { "type": "script", "source": { "type": "file", "path": "/n1152/a.sql" } },
        "schedule": { "type": "daily", "hour": 3, "minute": 0 }
    }))
    .unwrap();
    Store::new(&dir).save_tasks(&[task]).unwrap();
    // The app's locks, as an open 1.16.0 leaves them behind when it quits.
    let lock = db_client_lib::agent::shim::hold_app_lock(&dir.join("agent")).unwrap();
    drop(lock);
    assert!(dir.join("app.lock").is_file() && dir.join("agent/app.lock").is_file());
    // The data folder still to be looked at: found open to others, then closed, and the owner
    // hasn't answered yet.
    let g = at_start(&OPEN, std::slice::from_ref(&dir), |_| true).unwrap();
    assert!(g.held() && dir.join(db_client_lib::folder_guard::FILE).is_file());
    let g = at_start(&CLOSED, std::slice::from_ref(&dir), |_| true).unwrap();
    assert!(g.held(), "closed, still to be answered");
    std::fs::write(dir.join("ids.txt"), format!("{lite}\n{}\n", was[0][0])).unwrap();
    std::mem::forget(env);
}

#[tokio::test]
#[ignore = "checks DBC_COMPAT_VERIFY after 1.15.2's code ran on it"]
async fn verify_fixture() {
    let Ok(dir) = std::env::var("DBC_COMPAT_VERIFY") else { return };
    let dir = Path::new(&dir).to_owned();
    let ids = std::fs::read_to_string(dir.join("ids.txt")).unwrap();
    let mut it = ids.lines();
    let lite = it.next().unwrap().to_owned();
    let name = it.next().unwrap().to_owned();
    let env = Env::at(dir.clone());
    assert_eq!(env.state.settings.get().history_max_days, 44, "1.15.2's change to the settings kept");
    let (tasks, _) = Store::new(&dir).load();
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].name, "n1152 changed by 1.15.2");
    assert!(matches!(&tasks[0].action, Action::Script { .. }), "{:?}", tasks[0].action);
    // The backup 1.16.0 made, and the one 1.15.2 made before its restore: both read.
    let list = env.list(&lite);
    assert!(list.len() >= 2 && list.iter().all(|e| e.damaged.is_none()), "{list:?}");
    for e in &list {
        env.read_all(e);
    }
    let named = views_left_out(&env, &list[0]);
    assert!(named.ends_with(&["n1152_v".to_owned(), "n1152_w".to_owned()]), "the views are still named: {named:?}");
    let t = env.tab(&lite).await;
    assert_eq!(t.rows("SELECT name FROM customers WHERE id = 1").await, [[name]], "1.15.2's restore");
    drop(t);
    // The locks: taken and seen again.
    let lock = db_client_lib::agent::shim::hold_app_lock(&dir.join("agent")).expect("the lock after 1.15.2");
    assert!(db_client_lib::agent::shim::app_running(&dir.join("agent")));
    drop(lock);
    // The check is still to be answered, then answered.
    let g = at_start(&CLOSED, std::slice::from_ref(&dir), |_| true).unwrap();
    assert!(g.held(), "still to be looked at");
    g.confirm().unwrap();
    assert!(!dir.join(db_client_lib::folder_guard::FILE).exists());
    eprintln!("COMPAT ok: 1.15.2 read the backup with views left out, the locks, the folder check, settings and the task");
}
