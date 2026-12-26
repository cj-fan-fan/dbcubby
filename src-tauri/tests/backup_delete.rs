//! Deleting backups whose files another program has open: what could be deleted is, the rest
//! stays listed as it was, and it is said. Nothing outside a temporary folder is touched.
#![allow(clippy::disallowed_methods)]

use std::path::PathBuf;

use db_client_lib::backup::format::{Head, TableRec, FORMAT};
use db_client_lib::backup::model::{ChangeOutcome, Content, Entry, Source};
use db_client_lib::backup::store::Store;
use db_client_lib::drivers::DbKind;
use db_client_lib::store::secrets::Secrets;
use db_client_lib::value::RawValue;

#[path = "common/hold.rs"]
mod hold;
use hold::{hold, Held};

struct Env {
    store: Store,
    dir: PathBuf,
}

impl Drop for Env {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

impl Env {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("win_del_{}", uuid::Uuid::new_v4().simple()));
        Env { store: Store::at(dir.join("backups"), Secrets::dev_file(dir.join("passwords.json"))), dir }
    }

    fn add(&self, conn: &str, n: i64) -> Entry {
        let head = Head {
            format: FORMAT,
            kind: DbKind::Sqlite,
            origin: Default::default(),
            conn_id: conn.into(),
            conn_name: String::new(),
            database: None,
            schema: None,
            created_ms: n,
            source: Source::Snapshot { manual: true },
            content: Content::Full,
            not_backed_up: Vec::new(),
        };
        let mut p = self.store.begin(conn).unwrap();
        p.w().unwrap().head(&head).unwrap();
        p.w().unwrap().table(&TableRec { name: "t".into(), ..Default::default() }, "main").unwrap();
        p.w().unwrap().rows(&[vec![RawValue::Int(n)]]).unwrap();
        self.store.commit(p, &head, "conn").unwrap()
    }

    fn file(&self, e: &Entry) -> PathBuf {
        self.dir.join("backups").join("data").join(&e.conn_id).join(&e.file)
    }

    fn hold(&self, e: &Entry) -> Held {
        hold(&self.file(e))
    }

    fn ids(&self, conn: &str) -> Vec<String> {
        self.store.list(conn).unwrap().into_iter().map(|e| e.id).collect()
    }
}

#[test]
fn what_is_in_use_stays_and_is_said() {
    let env = Env::new();
    let (a, b, c) = (env.add("c1", 1), env.add("c1", 2), env.add("c1", 3));
    env.store.set_outcome("c1", std::slice::from_ref(&a.id), Some(ChangeOutcome::Uncertain)).unwrap();
    let before = env.store.find("c1", &a.id).unwrap();
    let held = env.hold(&a);
    let err = env.store.delete("c1", &[a.id.clone(), b.id.clone()]).unwrap_err();
    assert_eq!(err.data.as_ref().unwrap()["left"], 1, "{err}");
    // "In use" only when that is why.
    let in_use = err.code.as_deref() == Some("BACKUP_IN_USE");
    assert_eq!(in_use, cfg!(windows), "{err}");
    assert!(err.message.contains('1'), "{err}");
    assert!(env.file(&a).exists());
    assert!(!env.file(&b).exists(), "the one after it is deleted all the same");
    let list = env.store.list("c1").unwrap();
    assert_eq!(list.iter().map(|e| &e.id).collect::<Vec<_>>(), [&a.id, &c.id]);
    assert_eq!(list[0].outcome, Some(ChangeOutcome::Uncertain), "what became of its change isn't forgotten");
    assert_eq!(list[0].created_ms, before.created_ms);

    // The whole connection's: the same, and its list stays readable.
    let err = env.store.delete_conn("c1").unwrap_err();
    assert_eq!(err.data.as_ref().unwrap()["left"], 1);
    assert_eq!(env.ids("c1"), [a.id.as_str()]);

    drop(held);
    env.store.delete("c1", std::slice::from_ref(&a.id)).unwrap();
    assert!(env.ids("c1").is_empty());
    assert!(!env.file(&a).exists());
}

/// Two entries of one file, and a file that is gone already.
#[test]
fn shared_and_missing_files() {
    let env = Env::new();
    let (a, b) = (env.add("c1", 1), env.add("c1", 2));
    // The same content again: one file, two entries.
    let same = env.add("c1", 1);
    assert_eq!(same.file, a.file);
    env.store.delete("c1", std::slice::from_ref(&a.id)).unwrap();
    assert!(env.file(&same).exists(), "still used");
    let again = env.add("c1", 1);
    let held = env.hold(&again);
    let err = env.store.delete("c1", &[same.id.clone(), again.id.clone(), b.id.clone()]).unwrap_err();
    assert_eq!(err.data.as_ref().unwrap()["left"], 2);
    let mut left = env.ids("c1");
    left.sort();
    let mut want = vec![same.id.clone(), again.id.clone()];
    want.sort();
    assert_eq!(left, want);
    drop(held);
    std::fs::remove_file(env.file(&again)).unwrap();
    env.store.delete("c1", &want).unwrap();
    assert!(env.ids("c1").is_empty());
}

/// Cleaning up: a connection whose file is in use doesn't keep the others from it.
#[test]
fn clean_up_goes_on_past_a_stuck_connection() {
    let env = Env::new();
    let all: Vec<Vec<Entry>> = ["c1", "c2", "c3"].iter().map(|c| (1..=3).map(|n| env.add(c, n)).collect()).collect();
    let held = env.hold(&all[0][0]);
    let keep = |_: &str| Some(1);
    let r = env.store.prune(&keep, u64::MAX, 10).unwrap();
    assert_eq!(r.deleted.len(), 5, "{r:?}");
    assert!(!r.deleted.contains(&all[0][0].id));
    assert_eq!(env.ids("c1"), [all[0][0].id.clone(), all[0][2].id.clone()]);
    for c in ["c2", "c3"] {
        assert_eq!(env.ids(c).len(), 1, "{c}");
    }
    let really: u64 = env.store.list_all().unwrap().iter().map(|e| e.size).sum();
    assert_eq!(r.total_bytes, really, "only what is gone is counted as gone");
    drop(held);
    let r = env.store.prune(&keep, u64::MAX, 10).unwrap();
    assert_eq!(r.deleted, [all[0][0].id.clone()]);
    assert_eq!(env.ids("c1").len(), 1);
}

/// The backup of a change that was undone goes without a word; one that can't be deleted says
/// that the data is as it has it.
#[test]
fn a_leftover_of_an_undone_change_says_so() {
    let env = Env::new();
    let (a, b) = (env.add("c1", 1), env.add("c1", 2));
    let held = env.hold(&a);
    env.store.rolled_back("c1", &[a.id.clone(), b.id.clone()], false).unwrap();
    let list = env.store.list("c1").unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].outcome, Some(ChangeOutcome::RolledBack));
    drop(held);
}
