//! Per-connection settings of the safety net, in `backups/policy.json` (not in
//! `connections.json`: that file is shared by the development and release builds, and 1.11.0
//! drops fields it doesn't know when it saves a connection).
//!
//! A connection without an entry was made before 1.12.0: backups before changes are on (they
//! only run when the user starts a dangerous change), scheduled snapshots are off.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

use crate::error::{DbError, DbResult};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub enum Every {
    #[default]
    Day,
    Week,
    /// Every `hours` hours.
    Hours,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ConnPolicy {
    /// Back up before dangerous changes made in DBCubby.
    pub before_change: bool,
    pub snapshot: bool,
    pub every: Every,
    /// With `Every::Hours`.
    pub hours: u32,
    /// Snapshots kept.
    pub keep: u32,
    /// Last snapshot attempt (ms) and whether it succeeded.
    pub last_run_ms: i64,
    pub last_ok: bool,
    #[serde(default)]
    pub last_error: Option<String>,
}

impl Default for ConnPolicy {
    /// What a connection made with 1.12.0 or later gets.
    fn default() -> Self {
        Self {
            before_change: true,
            snapshot: true,
            every: Every::Day,
            hours: 6,
            keep: 7,
            last_run_ms: 0,
            last_ok: false,
            last_error: None,
        }
    }
}

impl ConnPolicy {
    /// A connection made before 1.12.0 (no entry).
    pub fn legacy() -> Self {
        Self { snapshot: false, ..Self::default() }
    }

    pub fn interval_ms(&self) -> i64 {
        let h = match self.every {
            Every::Day => 24,
            Every::Week => 24 * 7,
            Every::Hours => self.hours.clamp(1, 24 * 30) as i64,
        };
        h * 3600 * 1000
    }

    pub fn clamped(mut self) -> Self {
        self.keep = self.keep.clamp(1, 1000);
        self.hours = self.hours.clamp(1, 24 * 30);
        self
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct File {
    #[serde(default)]
    format: u32,
    #[serde(default)]
    conns: BTreeMap<String, ConnPolicy>,
    /// Connections that were there when 1.12.0 first ran and have no settings yet: legacy
    /// defaults (snapshots off) and the one-time suggestion. Every other id without an
    /// entry is a connection made since: new defaults.
    #[serde(default)]
    legacy: BTreeSet<String>,
    /// A copy of the backup limits of `settings.json` (1.11.0 drops the `backup` object when
    /// it saves its settings; going back and forth must not shrink the limits).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    limits: Option<crate::store::settings::BackupSettings>,
}

#[derive(Default, Clone)]
struct Inner {
    conns: BTreeMap<String, ConnPolicy>,
    legacy: BTreeSet<String>,
    limits: Option<crate::store::settings::BackupSettings>,
}

pub struct Policies {
    path: PathBuf,
    map: Mutex<Inner>,
    first_run: bool,
    /// The folder or the file is a link (a Windows junction too): it may lead where others write,
    /// so nothing is read or written through it, as with the backups themselves. The settings
    /// are then the defaults: backups before changes on.
    linked: bool,
}

impl Policies {
    pub fn load(root: &Path) -> Self {
        let path = root.join("policy.json");
        let linked = crate::uninstall::is_link(root) || crate::uninstall::is_link(&path);
        let first_run = !linked && !path.exists();
        let f = if linked { None } else { crate::platform::read_file(&path).ok() }
            .filter(|b| b.len() < 4 * 1024 * 1024)
            .and_then(|b| serde_json::from_slice::<File>(&b).ok())
            .unwrap_or_default();
        Self { path, map: Mutex::new(Inner { conns: f.conns, legacy: f.legacy, limits: f.limits }), first_run, linked }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.map.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// No `policy.json` yet when the app started: the first run of 1.12.0 (or later).
    pub fn first_run(&self) -> bool {
        self.first_run
    }

    /// First run: the connections already there keep legacy defaults (snapshots off until
    /// the owner turns them on). Writes the file, so this happens once. Holds for this run even
    /// if the file can't be written (snapshots never turn on by themselves); asked again at the
    /// next start.
    pub fn adopt(&self, existing: impl IntoIterator<Item = String>) -> DbResult<()> {
        let mut m = self.lock();
        for id in existing {
            if !m.conns.contains_key(&id) {
                m.legacy.insert(id);
            }
        }
        self.save(&m)
    }

    /// The connection's settings: its own, else legacy defaults for a connection from before
    /// 1.12.0, else the defaults of a new connection.
    pub fn get(&self, conn_id: &str) -> ConnPolicy {
        let m = self.lock();
        match m.conns.get(conn_id) {
            Some(p) => p.clone(),
            None if m.legacy.contains(conn_id) => ConnPolicy::legacy(),
            None => ConnPolicy::default(),
        }
    }

    /// Made before 1.12.0 and never set (snapshots off; the suggestion applies).
    pub fn is_legacy(&self, conn_id: &str) -> bool {
        let m = self.lock();
        !m.conns.contains_key(conn_id) && m.legacy.contains(conn_id)
    }

    pub fn all(&self) -> BTreeMap<String, ConnPolicy> {
        self.lock().conns.clone()
    }

    pub fn set(&self, conn_id: &str, p: ConnPolicy) -> DbResult<()> {
        let mut kept = self.lock();
        let mut m = kept.clone();
        m.conns.insert(conn_id.to_owned(), p.clamped());
        m.legacy.remove(conn_id);
        self.save(&m)?;
        *kept = m;
        Ok(())
    }

    pub fn limits(&self) -> Option<crate::store::settings::BackupSettings> {
        self.lock().limits
    }

    pub fn set_limits(&self, l: crate::store::settings::BackupSettings) -> DbResult<()> {
        let mut kept = self.lock();
        let mut m = kept.clone();
        if m.limits == Some(l) {
            return Ok(());
        }
        m.limits = Some(l);
        self.save(&m)?;
        *kept = m;
        Ok(())
    }

    /// Updates the last-run fields without touching the user's settings. `error`: an error
    /// code only (no table names or server messages in this plain file). Kept in memory even if
    /// the file can't be written: the snapshot did run, and must not run again right away.
    pub fn note_run(&self, conn_id: &str, at: i64, ok: bool, error: Option<String>) {
        let mut m = self.lock();
        let base = if m.legacy.contains(conn_id) { ConnPolicy::legacy() } else { ConnPolicy::default() };
        let e = m.conns.entry(conn_id.to_owned()).or_insert(base);
        e.last_run_ms = at;
        e.last_ok = ok;
        e.last_error = error;
        let _ = self.save(&m);
    }

    pub fn remove(&self, conn_id: &str) -> DbResult<()> {
        let mut kept = self.lock();
        let mut m = kept.clone();
        let a = m.conns.remove(conn_id).is_some();
        let b = m.legacy.remove(conn_id);
        if a || b {
            self.save(&m)?;
            *kept = m;
        }
        Ok(())
    }

    fn save(&self, m: &Inner) -> DbResult<()> {
        if self.linked {
            return Err(DbError::query(tr!(BACKUP_IO, path = self.path.display(), e = "a link")));
        }
        if let Some(dir) = self.path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| DbError::internal(e.to_string()))?;
        }
        let f = File { format: 1, conns: m.conns.clone(), legacy: m.legacy.clone(), limits: m.limits };
        let bytes = serde_json::to_vec_pretty(&f).map_err(|e| DbError::internal(e.to_string()))?;
        let tmp = self.path.with_extension(format!("json.{}.tmp", uuid::Uuid::new_v4().simple()));
        let r = (|| -> std::io::Result<()> {
            use std::io::Write;
            // Readable by the user only.
            let mut file = crate::platform::create_private(&tmp)?;
            crate::platform::keep_private(&tmp);
            file.write_all(&bytes)?;
            file.sync_all()?;
            crate::platform::replace_file(&tmp, &self.path)
        })();
        if r.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        r.map_err(|e| DbError::internal(e.to_string()))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn legacy_and_new_defaults_persist() {
        let dir = std::env::temp_dir().join(format!("n112_policy_{}", uuid::Uuid::new_v4().simple()));
        let p = Policies::load(&dir);
        assert!(p.first_run());
        p.adopt(["old".to_owned()]).unwrap();
        assert!(!p.get("old").snapshot && p.get("old").before_change);
        assert!(p.is_legacy("old"));
        // A connection made since: new defaults without being set.
        assert!(p.get("made-later").snapshot && p.get("made-later").keep == 7);
        assert!(!p.is_legacy("made-later"));
        p.set("new", ConnPolicy::default()).unwrap();
        let q = Policies::load(&dir);
        assert!(!q.first_run());
        assert!(q.get("new").snapshot && q.get("new").keep == 7);
        assert!(!q.get("old").snapshot && q.is_legacy("old"));
        // Turning snapshots on (or off) ends "legacy"; a run record alone does not.
        q.note_run("old", 5, true, None);
        assert!(!q.get("old").snapshot);
        q.set("old", ConnPolicy { snapshot: true, ..q.get("old") }).unwrap();
        assert!(!q.is_legacy("old"));
        q.remove("old").unwrap();
        assert!(Policies::load(&dir).get("old").snapshot, "gone: an id seen again is new");
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// The file is the user's only; the limits are kept here too.
    #[test]
    fn private_file_with_the_limits() {
        let dir = std::env::temp_dir().join(format!("n112_policy_{}", uuid::Uuid::new_v4().simple()));
        let p = Policies::load(&dir);
        let l = crate::store::settings::BackupSettings { max_total_mb: 8192, ..Default::default() };
        p.set_limits(l).unwrap();
        p.note_run("c", 1, false, Some("BACKUP_DISK_FULL".into()));
        assert!(crate::platform::is_private_file(&dir.join("policy.json")));
        let q = Policies::load(&dir);
        assert_eq!(q.limits(), Some(l));
        assert_eq!(q.get("c").last_error.as_deref(), Some("BACKUP_DISK_FULL"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A save that fails leaves memory as the file is; trying again works.
    #[test]
    fn a_failed_write_changes_nothing() {
        let dir = std::env::temp_dir().join(format!("dbclient-stuck-{}", uuid::Uuid::new_v4()));
        let p = Policies::load(&dir);
        let on = ConnPolicy { keep: 3, ..ConnPolicy::default() };
        let limits = crate::store::settings::BackupSettings::default();
        p.set("a", on.clone()).unwrap();
        let stuck = crate::store::Stuck::new(&p.path);
        assert!(p.set("a", ConnPolicy { keep: 5, ..on.clone() }).is_err());
        assert!(p.set("b", on.clone()).is_err());
        assert!(p.set_limits(limits).is_err());
        assert!(p.remove("a").is_err());
        assert_eq!((p.get("a").keep, p.all().len(), p.limits()), (3, 1, None));
        // What did happen, or must not happen by itself, is remembered all the same.
        p.note_run("a", 7, true, None);
        assert_eq!(p.get("a").last_run_ms, 7);
        assert!(p.adopt(["old".to_owned()]).is_err());
        assert!(!p.get("old").snapshot);
        stuck.free();
        assert_eq!(Policies::load(&dir).get("a").keep, 3);
        p.set("b", on.clone()).unwrap();
        p.set_limits(limits).unwrap();
        p.remove("a").unwrap();
        let q = Policies::load(&dir);
        assert_eq!((q.all(), q.limits()), (p.all(), Some(limits)));
        assert_eq!(q.all().len(), 1);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
