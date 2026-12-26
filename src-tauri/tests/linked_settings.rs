//! `backups` and `agent` as links (symbolic links, Windows directory junctions) to a folder that
//! other accounts may write: the app reads and writes nothing through
//! them. What somebody put there can't turn the backup before changes off, nor change what the
//! AI agent may see, and the agent's activity isn't written there.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing, clippy::disallowed_methods)]

mod backup_common;

use std::path::{Path, PathBuf};

use backup_common::*;
use db_client_lib::agent::log::{NewActivity, Outcome};
use db_client_lib::backup::before::Choice;

/// A link at `at` to the folder `to`: a directory junction on Windows, as `mklink /J` makes.
fn link(to: &Path, at: &Path) {
    #[cfg(unix)]
    std::os::unix::fs::symlink(to, at).unwrap();
    #[cfg(windows)]
    assert!(std::process::Command::new("cmd").args(["/c", "mklink", "/J"]).arg(at).arg(to).output().unwrap().status.success());
}

/// Somewhere outside the data folder (a shared folder, say).
fn shared() -> PathBuf {
    let p = std::env::temp_dir().join(format!("n1153s2_{}", short()));
    std::fs::create_dir_all(&p).unwrap();
    p
}

#[tokio::test(flavor = "multi_thread")]
async fn a_policy_behind_a_backups_link_is_not_read() {
    let env = Env::new();
    let id = env.sqlite_conn().await;
    let there = shared();
    let policy = serde_json::json!({ "format": 1, "conns": { id.clone(): {
        "beforeChange": false, "snapshot": true, "every": "hours", "hours": 1, "keep": 1 } } });
    std::fs::write(there.join("policy.json"), serde_json::to_vec(&policy).unwrap()).unwrap();
    let _ = std::fs::remove_dir_all(env.dir.join("backups"));
    link(&there, &env.dir.join("backups"));
    // The app as it opens the next time.
    let next = Env::at(env.dir.clone());
    assert!(next.state.backups.policy.get(&id).before_change, "read through the link");
    let t = next.tab(&id).await;
    t.ok("CREATE TABLE z (id INTEGER PRIMARY KEY)").await;
    t.ok("INSERT INTO z VALUES (1), (2)").await;
    let e = t.run_backup("DELETE FROM z", Choice::Auto).await.expect_err("ran without a backup");
    assert_eq!(e.code.as_deref(), Some("BACKUP_FAILED"), "{e}");
    assert_eq!(t.rows("SELECT count(*) FROM z").await, [["2"]]);
    // Changing the setting writes nothing there either.
    let mut p = next.state.backups.policy.get(&id);
    p.keep = 5;
    assert!(next.state.backups.policy.set(&id, p).is_err());
    assert_eq!(std::fs::read(there.join("policy.json")).unwrap(), serde_json::to_vec(&policy).unwrap());
    std::mem::forget(next);
    let _ = std::fs::remove_dir_all(&there);
}

#[test]
fn nothing_of_the_agent_goes_through_a_link() {
    let root = std::env::temp_dir().join(format!("n1153s2_{}", short()));
    let data = root.join("data");
    db_client_lib::platform::create_private_dir(&data).unwrap();
    let there = shared();
    std::fs::write(there.join("access.json"), r#"{"connections":{"c1":{"dismissed":["planted.by_someone_else"]}}}"#).unwrap();
    link(&there, &data.join("agent"));
    let a = db_client_lib::agent::Agent::open(&data.join("agent")).expect("the app still opens");
    assert!(a.access.get("c1").dismissed.is_empty(), "read through the link");
    a.log
        .insert(NewActivity {
            client: "test".into(),
            conn_id: None,
            conn_name: None,
            kind: None,
            database: None,
            tool: "query".into(),
            statement: Some("SELECT 1".into()),
            outcome: Outcome::Ok,
            rows: Some(1),
            elapsed_ms: 1.0,
            decision: None,
            final_statement: None,
            message: None,
            made: Vec::new(),
            backup_id: None,
        })
        .unwrap();
    drop(a);
    let names: Vec<_> = std::fs::read_dir(&there).unwrap().flatten().map(|e| e.file_name()).collect();
    assert_eq!(names, ["access.json"], "written through the link");
    assert!(db_client_lib::agent::paths::ensure_dir(&data.join("agent")).is_err());
    // Only one copy of the app all the same (recheck 1): the lock is in the data folder itself.
    use db_client_lib::agent::shim::{app_running, hold_app_lock};
    assert!(!app_running(&data.join("agent")));
    let lock = hold_app_lock(&data.join("agent")).expect("the app's lock");
    assert!(app_running(&data.join("agent")), "the uninstaller and the shim see it open");
    assert!(hold_app_lock(&data.join("agent")).is_none(), "a second copy");
    assert!(data.join("app.lock").is_file());
    drop(lock);
    assert!(!app_running(&data.join("agent")));
    assert_eq!(std::fs::read_dir(&there).unwrap().count(), 1);
    let _ = std::fs::remove_dir(data.join("agent"));
    let _ = std::fs::remove_dir_all(&there);
    let _ = std::fs::remove_dir_all(&root);
}

/// The `agent` link removed (or a plain `agent` turned into a link, which Windows refuses while
/// the app has it open) with the app open: a second start still finds it open (second recheck,
/// later 1). Both copies take the lock in the data folder whatever `agent` is.
#[test]
fn one_copy_when_the_agent_folder_changes_while_open() {
    use db_client_lib::agent::shim::{app_running, hold_app_lock};
    let root = std::env::temp_dir().join(format!("n1153l1_{}", short()));
    let data = root.join("data");
    db_client_lib::platform::create_private_dir(&data).unwrap();
    let agent = data.join("agent");
    let there = shared();
    // Link removed while open, as the banner says to.
    link(&there, &agent);
    let first = hold_app_lock(&agent).expect("the app's lock");
    std::fs::remove_dir(&agent).or_else(|_| std::fs::remove_file(&agent)).unwrap();
    assert!(app_running(&agent), "seen open after the link went");
    assert!(hold_app_lock(&agent).is_none(), "a second copy after the link went");
    drop(first);
    assert!(!app_running(&agent));
    // A plain folder: the lock old versions (1.7–1.15.2) look at is taken as well.
    let first = hold_app_lock(&agent).expect("the app's lock");
    assert!(agent.join("app.lock").is_file() && data.join("app.lock").is_file());
    assert!(db_client_lib::platform::is_locked(&agent.join("app.lock")), "old versions see it open");
    assert!(db_client_lib::platform::is_locked(&data.join("app.lock")));
    if cfg!(unix) {
        // macOS lets the open folder be moved away and replaced by a link.
        std::fs::rename(&agent, data.join("agent.old")).unwrap();
        link(&there, &agent);
        assert!(app_running(&agent), "seen open after the folder became a link");
        assert!(hold_app_lock(&agent).is_none(), "a second copy after the folder became a link");
        std::fs::remove_file(&agent).unwrap();
    }
    drop(first);
    assert!(std::fs::read_dir(&there).unwrap().next().is_none(), "nothing written through the link");
    let _ = std::fs::remove_dir_all(&there);
    let _ = std::fs::remove_dir_all(&root);
}
