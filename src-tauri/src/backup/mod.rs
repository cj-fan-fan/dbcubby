//! Safety net (1.12.0): backups before changes, scheduled snapshots, restore, outside changes.
//! Design: docs/backup.md.
//!
//! Backup files, catalogs and baselines are untrusted input when read back: no indexing,
//! unwrap or expect in this module (clippy denies them; tests opt out).
#![deny(clippy::indexing_slicing, clippy::unwrap_used, clippy::expect_used)]

pub mod crypto;
pub mod format;
pub mod model;
pub mod store;
pub mod scope;
pub mod capture;
pub mod follow;
#[cfg(debug_assertions)]
pub mod old_lookups;
#[cfg(debug_assertions)]
pub mod old_walk;
pub mod check;
pub mod size;
pub mod policy;
pub mod before;
pub mod restore;
pub mod spread;
pub mod rowids;
pub mod nosql;
pub mod docs;
pub mod snapshot;
pub mod drift;
pub mod export;
pub mod script;

use std::path::Path;
use std::sync::Arc;

use crate::store::secrets::Secrets;

/// Everything the safety net keeps: the store and the per-connection policy.
pub struct Backups {
    pub store: store::Store,
    pub policy: policy::Policies,
    /// Connections with a snapshot, restore or undo running (one at a time per connection).
    running: std::sync::Mutex<std::collections::HashMap<String, Run>>,
    /// Baselines, the journal of own changes and the log are read-modify-written under this.
    drift: std::sync::Mutex<()>,
    /// Checks for outside changes running now (1.18.0: stopped on disconnect).
    pub drift_running: drift::Running,
    /// Own-change marks not written yet (see `drift::note_own_bg`).
    pub(crate) own_queue: std::sync::Mutex<drift::OwnQueue>,
    /// When the user last ran something (ms): snapshots wait for [`IDLE_MS`] of quiet.
    last_activity: std::sync::atomic::AtomicI64,
}

struct Run {
    stop: Arc<std::sync::atomic::AtomicBool>,
    /// At a step that isn't stopped half way: asking to stop is refused until it is done.
    held: bool,
}

/// Quiet time before a due snapshot is taken.
pub const IDLE_MS: i64 = 30_000;

impl Backups {
    pub fn new(data_dir: &Path, secrets: Secrets) -> Self {
        let root = data_dir.join("backups");
        Self {
            policy: policy::Policies::load(&root),
            store: store::Store::at(root, secrets),
            running: std::sync::Mutex::new(std::collections::HashMap::new()),
            drift: std::sync::Mutex::new(()),
            drift_running: drift::Running::default(),
            own_queue: std::sync::Mutex::new(drift::OwnQueue::default()),
            last_activity: std::sync::atomic::AtomicI64::new(0),
        }
    }

    /// The user ran something now (a statement, an edit, an import).
    pub fn touch(&self) {
        self.touch_at(crate::store::history::now_ms());
    }

    pub fn touch_at(&self, ms: i64) {
        self.last_activity.store(ms, std::sync::atomic::Ordering::Relaxed);
    }

    /// No activity for [`IDLE_MS`].
    pub fn idle(&self, now_ms: i64) -> bool {
        now_ms - self.last_activity.load(std::sync::atomic::Ordering::Relaxed) >= IDLE_MS
    }
}

impl Backups {
    /// Marks a snapshot / restore running on the connection; refuses a second one. The flag
    /// returned is the cancel switch.
    pub fn begin_run(&self, conn_id: &str) -> crate::error::DbResult<Arc<std::sync::atomic::AtomicBool>> {
        let mut m = self.running.lock().unwrap_or_else(|e| e.into_inner());
        if m.contains_key(conn_id) {
            return Err(crate::error::DbError::query(trs!(BACKUP_SNAPSHOT_RUNNING)).with_code("BACKUP_RUNNING"));
        }
        let flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
        m.insert(conn_id.to_owned(), Run { stop: flag.clone(), held: false });
        Ok(flag)
    }

    pub fn end_run(&self, conn_id: &str) {
        self.running.lock().unwrap_or_else(|e| e.into_inner()).remove(conn_id);
    }

    /// Asks the snapshot / restore / undo running on the connection to stop. `false`: it won't,
    /// it is at a step that goes on to its end ([`Self::hold_stops`]).
    pub fn cancel_run(&self, conn_id: &str) -> bool {
        match self.running.lock().unwrap_or_else(|e| e.into_inner()).get(conn_id) {
            Some(r) if !r.held => {
                r.stop.store(true, std::sync::atomic::Ordering::Relaxed);
                true
            }
            _ => false,
        }
    }

    /// Before a step that is not stopped half way: `false` when stopping was asked for (don't
    /// start it). From then on asking is refused, until [`Self::allow_stops`].
    pub(crate) fn hold_stops(&self, conn_id: &str, stop: &std::sync::atomic::AtomicBool) -> bool {
        let mut m = self.running.lock().unwrap_or_else(|e| e.into_inner());
        if stop.load(std::sync::atomic::Ordering::Relaxed) {
            return false;
        }
        if let Some(r) = m.get_mut(conn_id) {
            r.held = true;
        }
        true
    }

    pub(crate) fn allow_stops(&self, conn_id: &str) {
        if let Some(r) = self.running.lock().unwrap_or_else(|e| e.into_inner()).get_mut(conn_id) {
            r.held = false;
        }
    }

    pub fn drift_lock(&self) -> std::sync::MutexGuard<'_, ()> {
        self.drift.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn is_running(&self, conn_id: &str) -> bool {
        self.running.lock().unwrap_or_else(|e| e.into_inner()).contains_key(conn_id)
    }
}
