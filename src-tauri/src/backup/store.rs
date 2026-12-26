//! The backups directory: safe writes, the catalog, repair after a crash, usage and clean-up.
//!
//! ```text
//! backups/data/<connId>/<id>.dbcbak   one backup per file (encrypted)
//! backups/catalog/<connId>.dbccat     the connection's list (encrypted; a cache, rebuilt from the files)
//! backups/state/<connId>.dbcsta       outside-change baseline and log (encrypted)
//! backups/policy.json                 per-connection snapshot settings (no database content)
//! backups/.tmp/                       half-written files; emptied at start
//! ```
//!
//! A backup is written to `.tmp/`, synced, read back completely (every chunk authenticated,
//! counts and checksums compared), renamed into `data/`, the directory synced, and only then
//! the catalog is updated (same write-sync-rename). A crash leaves at most a `.part` (deleted
//! at the next start) or a finished file the catalog does not know yet (added back by the
//! next listing). Existing backups are never opened for writing.

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

use super::crypto::{open_bytes, seal_bytes, unwrap_io, FileKind, Key, Keyring};
use super::format::{open_new, End, Head, Reader, Writer};
use super::model::{ChangeOutcome, Content, Entry, EntryTable};
use crate::error::{DbError, DbResult};
use crate::store::secrets::Secrets;
use crate::uninstall::{is_link, remove_link};

const CATALOG_LIMIT: usize = 64 * 1024 * 1024;
const STATE_LIMIT: usize = 32 * 1024 * 1024;
/// Before-change backups younger than this are never deleted automatically.
pub const KEEP_BEFORE_CHANGE_MS: i64 = 7 * 24 * 3600 * 1000;
/// Each connection's latest before-change / before-restore backups kept whatever their age
/// (the 7 days are measured with the machine's clock, which can jump).
pub const KEEP_RECENT_BEFORE: usize = 10;
/// Backups a scheduled task's script runs make: the newest this many per task are kept (and
/// they don't count as recent before-change backups).
pub const KEEP_TASK_BACKUPS: usize = 3;

#[derive(Debug, Serialize, Deserialize, Default)]
struct CatalogFile {
    format: u32,
    entries: Vec<Entry>,
}

/// A file in `.tmp/` being written: not cleaned up while held.
pub struct TmpHold {
    set: std::sync::Arc<Mutex<std::collections::HashSet<PathBuf>>>,
    path: PathBuf,
}

impl Drop for TmpHold {
    fn drop(&mut self) {
        self.set.lock().unwrap_or_else(|e| e.into_inner()).remove(&self.path);
    }
}

pub struct Store {
    root: PathBuf,
    keyring: Keyring,
    held: std::sync::Arc<Mutex<std::collections::HashSet<PathBuf>>>,
    /// Catalog reads and writes, one at a time.
    lock: Mutex<()>,
    /// Backups made inside a transaction still open in this run of the app (marked
    /// [`ChangeOutcome::Pending`] in the catalog). A pending mark not in here was left by an
    /// earlier run that ended (or crashed) before the transaction did: shown as uncertain.
    open_tx: Mutex<HashSet<String>>,
    /// Backups made since the app started of tables that can't be rolled back.
    no_rollback: Mutex<HashSet<String>>,
}

/// A backup being written. Dropped without [`Store::commit`]: the temporary file goes.
pub struct Pending {
    pub writer: Option<Writer>,
    tmp: PathBuf,
    _hold: TmpHold,
    conn_id: String,
    committed: bool,
}

impl Drop for Pending {
    fn drop(&mut self) {
        if !self.committed {
            self.writer = None;
            let _ = fs::remove_file(&self.tmp);
        }
    }
}

impl Pending {
    /// Gives the file up now (a write failed): deleted at once, not when the backup's clean-up
    /// (ending the read transaction, closing the connection) is done; a full disk is freed
    /// before the error is shown.
    pub fn discard(&mut self) {
        if !self.committed {
            self.writer = None;
            let _ = fs::remove_file(&self.tmp);
        }
    }

    pub fn w(&mut self) -> DbResult<&mut Writer> {
        self.writer
            .as_mut()
            .ok_or_else(|| DbError::internal("backup writer closed"))
    }
}

/// What a clean-up did.
#[derive(Debug, Clone, Serialize, Default, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PruneReport {
    pub deleted: Vec<String>,
    pub total_bytes: u64,
    /// Still over the limit after deleting everything allowed.
    pub over_limit: bool,
}

/// What "open backups set aside with the current key" did.
#[derive(Debug, Clone, Serialize, Default, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Recovered {
    /// Backup files moved back.
    pub moved: usize,
    /// Backup files the key doesn't open (left where they are).
    pub kept: usize,
    /// Connections that got backups back.
    pub conns: Vec<String>,
}

/// A folder of backups set aside (their key was lost).
#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SetAside {
    pub name: String,
    pub at_ms: i64,
    pub bytes: u64,
    /// Backup files in it.
    pub files: usize,
}

/// Usage per connection.
#[derive(Debug, Clone, Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct Usage {
    /// Everything: the backups and the folders set aside.
    pub total_bytes: u64,
    pub by_conn: Vec<ConnUsage>,
    /// Folders set aside when the key was lost (counted in `total_bytes`).
    pub set_aside_bytes: u64,
    pub limit_bytes: u64,
    /// Over the limit even after the clean-up deletes all it may: what's left is protected
    /// (before-change backups of the last 7 days, each connection's latest 10, each
    /// connection's newest snapshot) or set aside.
    pub stuck_over_limit: bool,
}

#[derive(Debug, Clone, Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct ConnUsage {
    pub conn_id: String,
    pub conn_name: String,
    pub bytes: u64,
    pub count: usize,
}

fn io(path: &Path) -> impl Fn(std::io::Error) -> DbError + '_ {
    move |e| unwrap_io(e, &path.display().to_string())
}

/// Only plain ids (uuid-like) name directories and files.
fn safe_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 80
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

fn sync_dir(dir: &Path) {
    crate::platform::sync_dir(dir);
}

fn mkdir_private(dir: &Path) -> DbResult<()> {
    if !dir.exists() {
        crate::platform::create_private_dir(dir).map_err(io(dir))?;
    }
    let meta = fs::symlink_metadata(dir).map_err(io(dir))?;
    if !meta.is_dir() {
        return Err(DbError::query(tr!(
            BACKUP_IO,
            path = dir.display(),
            e = "not a directory"
        )));
    }
    if !crate::platform::dir_access(dir).is_ok_and(|a| a.private) {
        let _ = crate::platform::make_dir_private(dir);
    }
    Ok(())
}

impl Store {
    pub fn new(data_dir: &Path, secrets: Secrets) -> Self {
        Self::at(data_dir.join("backups"), secrets)
    }

    pub fn at(root: PathBuf, secrets: Secrets) -> Self {
        Self {
            root,
            keyring: Keyring::new(secrets),
            held: Default::default(),
            lock: Mutex::new(()),
            open_tx: Mutex::new(HashSet::new()),
            no_rollback: Mutex::new(HashSet::new()),
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn keyring(&self) -> &Keyring {
        &self.keyring
    }

    /// The key to seal new files with; a new one only when nothing sealed with an old one is
    /// left (see [`Keyring::for_writing`]).
    /// The key for new files. The first backup with a key records its fingerprint; a key
    /// that doesn't match the recorded one while files are there is refused (they were sealed
    /// with another key).
    fn key_for_writing(&self) -> DbResult<Key> {
        let k = self.keyring.for_writing(|| !self.has_sealed_files())?;
        let fp = k.fingerprint();
        match self.recorded_fp() {
            Some(r) if r == fp => {}
            Some(_) if self.has_sealed_files() => return Err(super::crypto::key_changed()),
            _ => self.record_fp(&fp)?,
        }
        Ok(k)
    }

    fn fp_path(&self) -> PathBuf {
        self.root.join("key-fingerprint")
    }

    /// The fingerprint of the key the files in `data/` were made with (moved with them by
    /// "start over").
    fn recorded_fp(&self) -> Option<String> {
        let p = self.fp_path();
        let meta = fs::symlink_metadata(&p).ok()?;
        if !meta.is_file() || meta.len() > 256 {
            return None;
        }
        let s = fs::read_to_string(&p).ok()?.trim().to_owned();
        (s.len() == 32 && s.bytes().all(|c| c.is_ascii_hexdigit())).then_some(s)
    }

    fn record_fp(&self, fp: &str) -> DbResult<()> {
        mkdir_private(&self.root)?;
        let p = self.fp_path();
        let tmp = self.root.join(format!(".key-fingerprint.{}.part", uuid::Uuid::new_v4().simple()));
        let r = (|| -> DbResult<()> {
            let mut f = open_new(&tmp).map_err(io(&tmp))?;
            f.write_all(fp.as_bytes()).map_err(io(&tmp))?;
            f.sync_all().map_err(io(&tmp))?;
            crate::platform::replace_file(&tmp, &p).map_err(io(&p))
        })();
        if r.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        r
    }

    /// The key in the keychain isn't the one the backups here were made with.
    pub fn key_changed(&self) -> bool {
        let Some(fp) = self.recorded_fp() else { return false };
        if !self.keyring.stored() {
            return false;
        }
        match self.keyring.existing() {
            Ok(k) => k.fingerprint() != fp && self.has_sealed_files(),
            Err(_) => false,
        }
    }

    /// Any catalog, backup or state file (all sealed with the machine key).
    pub fn has_sealed_files(&self) -> bool {
        fn any_file(dir: &Path, depth: u8) -> bool {
            let Ok(rd) = fs::read_dir(dir) else { return false };
            rd.flatten().any(|e| match fs::symlink_metadata(e.path()) {
                Ok(m) if m.is_file() => true,
                Ok(m) if m.is_dir() && depth > 0 => any_file(&e.path(), depth - 1),
                _ => false,
            })
        }
        ["catalog", "data", "state"].iter().any(|d| any_file(&self.root.join(d), 1))
    }

    /// The key is gone while old backups are still there: they can't be opened and no new
    /// backup is made until the user sets them aside.
    pub fn key_lost(&self) -> bool {
        (!self.keyring.stored() && self.has_sealed_files()) || self.key_changed()
    }

    /// "Open backups set aside with the current key": every backup file in `set-aside/` that
    /// the key opens (and checks out) goes back to its connection; the list rebuilds itself
    /// from the files. Files the key doesn't open stay where they are; a folder left with no
    /// backup file goes (what remains in it is the old list and baselines, not backups).
    pub fn recover_set_aside(&self) -> DbResult<Recovered> {
        if self.key_changed() {
            return Err(super::crypto::key_changed());
        }
        if self.key_lost() {
            return Err(super::crypto::key_lost());
        }
        let key = self.keyring.existing()?;
        let _g = self.guard();
        let mut out = Recovered::default();
        let Ok(folders) = fs::read_dir(self.set_aside_root()) else { return Ok(out) };
        for folder in folders.flatten() {
            let name = folder.file_name().to_string_lossy().into_owned();
            if name.parse::<i64>().is_err() || !fs::symlink_metadata(folder.path()).is_ok_and(|m| m.is_dir()) {
                continue;
            }
            let mut left = 0usize;
            let Ok(conns) = fs::read_dir(folder.path().join("data")) else { continue };
            for conn in conns.flatten() {
                let conn_id = conn.file_name().to_string_lossy().into_owned();
                if !safe_id(&conn_id) || !fs::symlink_metadata(conn.path()).is_ok_and(|m| m.is_dir()) {
                    continue;
                }
                let Ok(files) = fs::read_dir(conn.path()) else { continue };
                for f in files.flatten() {
                    let file = f.file_name().to_string_lossy().into_owned();
                    let path = f.path();
                    if !file.ends_with(".dbcbak") || !safe_file(&file) || !fs::symlink_metadata(&path).is_ok_and(|m| m.is_file()) {
                        continue;
                    }
                    let dest_dir = self.data_dir(&conn_id)?;
                    let dest = dest_dir.join(&file);
                    let opens = Reader::open(&path, &key).and_then(Reader::verify).is_ok();
                    if !opens || dest.exists() {
                        left += 1;
                        out.kept += 1;
                        continue;
                    }
                    mkdir_private(&dest_dir)?;
                    crate::platform::replace_file(&path, &dest).map_err(io(&path))?;
                    out.moved += 1;
                    if !out.conns.contains(&conn_id) {
                        out.conns.push(conn_id.clone());
                    }
                }
            }
            if left == 0 {
                let _ = remove_own(&folder.path());
            }
        }
        // Every file in `data/` must open with the key `key-fingerprint` names: the ones moved
        // back were just checked with this key, and the ones already there
        // match the recorded fingerprint (or there is none, after "start over").
        if out.moved > 0 {
            self.record_fp(&key.fingerprint())?;
        }
        Ok(out)
    }

    fn set_aside_root(&self) -> PathBuf {
        self.root.join("set-aside")
    }

    /// "Set the old backups aside and start over": moves every sealed file to
    /// `set-aside/<time>/` (not deleted: if the key turns up again they still open). Returns
    /// the folder's name.
    pub fn start_over(&self, now_ms: i64) -> DbResult<String> {
        let _g = self.guard();
        let name = format!("{now_ms}");
        let dest = self.set_aside_root().join(&name);
        mkdir_private(&self.set_aside_root())?;
        mkdir_private(&dest)?;
        for d in ["catalog", "data", "state"] {
            let from = self.root.join(d);
            if from.exists() {
                crate::platform::replace_file(&from, dest.join(d)).map_err(io(&from))?;
            }
        }
        // The fingerprint goes with the files it describes: the next backup
        // records the key it is made with.
        let fp = self.fp_path();
        if fs::symlink_metadata(&fp).is_ok() {
            crate::platform::replace_file(&fp, dest.join("key-fingerprint")).map_err(io(&fp))?;
        }
        self.keyring.forget();
        Ok(name)
    }

    /// Backups set aside earlier (newest first).
    pub fn set_aside(&self) -> Vec<SetAside> {
        let mut out: Vec<SetAside> = fs::read_dir(self.set_aside_root())
            .map(|rd| {
                rd.flatten()
                    .filter_map(|e| {
                        let name = e.file_name().to_string_lossy().into_owned();
                        let at_ms = name.parse::<i64>().ok()?;
                        let own = own_files(&e.path()).0;
                        if own.is_empty() {
                            return None;
                        }
                        let bytes = own.iter().filter_map(|p| fs::symlink_metadata(p).ok()).filter(|m| m.is_file()).map(|m| m.len()).sum();
                        let files = fs::read_dir(e.path().join("data"))
                            .map(|rd| rd.flatten().map(|c| fs::read_dir(c.path()).map(|f| f.count()).unwrap_or(0)).sum())
                            .unwrap_or(0);
                        Some(SetAside { bytes, files, at_ms, name })
                    })
                    .collect()
            })
            .unwrap_or_default();
        out.sort_by_key(|a| std::cmp::Reverse(a.at_ms));
        out
    }

    /// Deletes one folder of set-aside backups; a file in it that isn't ours stays.
    pub fn delete_set_aside(&self, name: &str) -> DbResult<()> {
        if !safe_id(name) || name.parse::<i64>().is_err() {
            return Err(DbError::internal("bad name"));
        }
        let p = self.set_aside_root().join(name);
        remove_own(&p).map_err(io(&p))
    }

    pub fn tmp_dir(&self) -> PathBuf {
        self.root.join(".tmp")
    }

    /// Makes `.tmp/`. A link there goes (never what it leads to): copies being made lie in it
    /// unencrypted, and what is left of them is deleted.
    pub fn make_tmp_dir(&self) -> DbResult<PathBuf> {
        let dir = self.tmp_dir();
        let _g = self.held.lock().unwrap_or_else(|e| e.into_inner());
        if is_link(&dir) {
            remove_link(&dir).map_err(io(&dir))?;
        }
        mkdir_private(&dir)?;
        Ok(dir)
    }

    fn data_dir(&self, conn_id: &str) -> DbResult<PathBuf> {
        if !safe_id(conn_id) {
            return Err(DbError::internal("bad connection id"));
        }
        Ok(self.root.join("data").join(conn_id))
    }

    fn catalog_path(&self, conn_id: &str) -> DbResult<PathBuf> {
        if !safe_id(conn_id) {
            return Err(DbError::internal("bad connection id"));
        }
        Ok(self.root.join("catalog").join(format!("{conn_id}.dbccat")))
    }

    pub fn state_path(&self, conn_id: &str, what: &str) -> DbResult<PathBuf> {
        if !safe_id(conn_id) || !safe_id(what) {
            return Err(DbError::internal("bad connection id"));
        }
        Ok(self.root.join("state").join(format!("{conn_id}.{what}.dbcsta")))
    }

    fn guard(&self) -> std::sync::MutexGuard<'_, ()> {
        self.lock.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Clears `.tmp/` of what a crash left (half-written backups, SQLite copies). Called
    /// once at start, off the startup path. Files being written now (a backup started in the
    /// meantime) are held (see [`Store::hold_tmp`]) and stay.
    pub fn clean_tmp(&self) {
        let dir = self.tmp_dir();
        if is_link(&dir) {
            let _ = self.make_tmp_dir();
            return;
        }
        let held = self.held.lock().unwrap_or_else(|e| e.into_inner()).clone();
        if let Ok(rd) = fs::read_dir(&dir) {
            for e in rd.flatten() {
                let p = e.path();
                if !own_tmp_name(&e.file_name().to_string_lossy()) {
                    continue;
                }
                // SQLite copies come with -journal / -wal files named after them.
                let held_here = held.iter().any(|h| p.to_string_lossy().starts_with(&*h.to_string_lossy()));
                if let Ok(m) = fs::symlink_metadata(&p) {
                    if (m.is_file() || m.file_type().is_symlink()) && !held_here {
                        let _ = fs::remove_file(&p);
                    }
                }
            }
        }
    }

    /// Marks a file in `.tmp/` as being written (until the hold is dropped).
    pub fn hold_tmp(&self, path: PathBuf) -> TmpHold {
        self.held.lock().unwrap_or_else(|e| e.into_inner()).insert(path.clone());
        TmpHold { set: self.held.clone(), path }
    }

    /// Writes a sealed small file atomically (catalogs, baselines).
    pub fn write_atomic(&self, path: &Path, kind: FileKind, plain: &[u8]) -> DbResult<()> {
        let key = self.key_for_writing()?;
        let sealed = seal_bytes(kind, &key, plain)?;
        let tmp_dir = self.make_tmp_dir()?;
        if let Some(parent) = path.parent() {
            mkdir_private(parent)?;
        }
        let tmp = tmp_dir.join(format!("{}.part", uuid::Uuid::new_v4().simple()));
        let _hold = self.hold_tmp(tmp.clone());
        let r = (|| -> DbResult<()> {
            let mut f = open_new(&tmp).map_err(io(&tmp))?;
            f.write_all(&sealed).map_err(io(&tmp))?;
            f.sync_all().map_err(io(&tmp))?;
            crate::platform::replace_file(&tmp, path).map_err(io(path))?;
            if let Some(parent) = path.parent() {
                sync_dir(parent);
            }
            Ok(())
        })();
        if r.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        r
    }

    /// Reads a sealed small file; `Ok(None)` when it doesn't exist.
    pub fn read_sealed(&self, path: &Path, kind: FileKind, limit: usize) -> DbResult<Option<Vec<u8>>> {
        let meta = match fs::symlink_metadata(path) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(io(path)(e)),
        };
        if !meta.is_file() || meta.len() as usize > limit + limit / 8 + 4096 {
            return Err(DbError::query(trs!(BACKUP_NOT_A_BACKUP)));
        }
        let bytes = crate::platform::read_file(path).map_err(io(path))?;
        let key = self.keyring.existing()?;
        open_bytes(kind, &key, &bytes, limit).map(Some)
    }

    pub fn write_state(&self, conn_id: &str, what: &str, plain: &[u8]) -> DbResult<()> {
        let p = self.state_path(conn_id, what)?;
        self.write_atomic(&p, FileKind::State, plain)
    }

    pub fn read_state(&self, conn_id: &str, what: &str) -> DbResult<Option<Vec<u8>>> {
        let p = self.state_path(conn_id, what)?;
        self.read_sealed(&p, FileKind::State, STATE_LIMIT)
    }

    /// Whether a sealed state file `what` exists (without opening it).
    pub fn has_state(&self, conn_id: &str, what: &str) -> bool {
        self.state_path(conn_id, what).is_ok_and(|p| fs::symlink_metadata(p).is_ok_and(|m| m.is_file()))
    }

    pub fn remove_state(&self, conn_id: &str, what: &str) {
        if let Ok(p) = self.state_path(conn_id, what) {
            let _ = crate::platform::remove_file(p);
        }
    }

    /// Plain (not sealed) small records about the app's own objects on a server, kept across
    /// "start over" and readable without the key: `own/<conn_id>.<what>.json`, 0600. Only names
    /// the app made itself (no rows, no secrets) belong here.
    pub fn write_own(&self, conn_id: &str, what: &str, bytes: &[u8]) -> DbResult<()> {
        let p = self.own_path(conn_id, what)?;
        let dir = self.root.join("own");
        mkdir_private(&dir)?;
        let tmp = dir.join(format!(".{}.part", uuid::Uuid::new_v4().simple()));
        let r = (|| -> DbResult<()> {
            let mut f = open_new(&tmp).map_err(io(&tmp))?;
            f.write_all(bytes).map_err(io(&tmp))?;
            f.sync_all().map_err(io(&tmp))?;
            crate::platform::replace_file(&tmp, &p).map_err(io(&p))?;
            Ok(())
        })();
        if r.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        r
    }

    /// Reads a record written by [`write_own`](Self::write_own) (at most 1 MiB).
    pub fn read_own(&self, conn_id: &str, what: &str) -> Option<Vec<u8>> {
        let p = self.own_path(conn_id, what).ok()?;
        let meta = fs::symlink_metadata(&p).ok()?;
        if !meta.is_file() || meta.len() > 1024 * 1024 {
            return None;
        }
        crate::platform::read_file(&p).ok()
    }

    /// Connection ids with a record `what`.
    pub fn own_conn_ids(&self, what: &str) -> Vec<String> {
        let suffix = format!(".{what}.json");
        let mut out: Vec<String> = fs::read_dir(self.root.join("own"))
            .map(|rd| {
                rd.flatten()
                    .filter_map(|e| e.file_name().to_string_lossy().strip_suffix(&suffix).map(str::to_owned))
                    .filter(|id| safe_id(id))
                    .collect()
            })
            .unwrap_or_default();
        out.sort();
        out
    }

    fn own_path(&self, conn_id: &str, what: &str) -> DbResult<PathBuf> {
        if !safe_id(conn_id) || !what.bytes().all(|c| c.is_ascii_lowercase()) {
            return Err(DbError::internal("bad name"));
        }
        Ok(self.root.join("own").join(format!("{conn_id}.{what}.json")))
    }

    /// Removes a connection's baselines and its log of outside changes.
    pub fn delete_state(&self, conn_id: &str) {
        if !safe_id(conn_id) {
            return;
        }
        let prefix = format!("{conn_id}.");
        if let Ok(rd) = fs::read_dir(self.root.join("state")) {
            for e in rd.flatten() {
                let name = e.file_name().to_string_lossy().into_owned();
                let plain_file = fs::symlink_metadata(e.path()).is_ok_and(|m| m.is_file());
                if plain_file && name.starts_with(&prefix) && name.ends_with(".dbcsta") {
                    let _ = crate::platform::remove_file(e.path());
                }
            }
        }
    }

    /// Starts a backup file for `conn_id`.
    pub fn begin(&self, conn_id: &str) -> DbResult<Pending> {
        let key = self.key_for_writing()?;
        mkdir_private(&self.root)?;
        let tmp_dir = self.make_tmp_dir()?;
        check_space(&tmp_dir)?;
        let tmp = tmp_dir.join(format!("{}.part", uuid::Uuid::new_v4().simple()));
        let hold = self.hold_tmp(tmp.clone());
        let writer = Writer::create(&tmp, &key)?;
        Ok(Pending {
            writer: Some(writer),
            tmp,
            _hold: hold,
            conn_id: conn_id.to_owned(),
            committed: false,
        })
    }

    /// Finishes a backup: End, sync, read back and verify, rename, catalog. Identical content
    /// on the same connection reuses the earlier file.
    pub fn commit(&self, mut p: Pending, head: &Head, conn_name: &str) -> DbResult<Entry> {
        let writer = p
            .writer
            .take()
            .ok_or_else(|| DbError::internal("backup writer closed"))?;
        let no_rollback = writer.no_rollback;
        let end: End = writer.finish()?;
        #[cfg(test)]
        tests::maybe_corrupt(&p.tmp);
        let key = self.keyring.existing()?;
        // Read it all back: what is on disk decrypts, authenticates and matches the counts.
        let (h2, e2) = Reader::open(&p.tmp, &key)?.verify().map_err(|e| {
            DbError::query(tr!(BACKUP_VERIFY_FAILED, detail = e.message)).with_code("BACKUP_DAMAGED")
        })?;
        if &h2 != head || e2 != end {
            return Err(DbError::query(tr!(BACKUP_VERIFY_FAILED, detail = trs!(BACKUP_COUNTS_DIFFER))));
        }
        let dir = self.data_dir(&p.conn_id)?;
        let id = uuid::Uuid::new_v4().simple().to_string();
        let _g = self.guard();
        let mut cat = self.load_catalog(&p.conn_id, &key)?;
        let same = cat.entries.iter().rev().find(|e| {
            e.content_hash == end.content_hash
                && e.damaged.is_none()
                && dir.join(&e.file).is_file()
        });
        let (file, size) = match same {
            Some(e) => {
                let _ = fs::remove_file(&p.tmp);
                (e.file.clone(), e.size)
            }
            None => {
                mkdir_private(&dir)?;
                let file = format!("{id}.dbcbak");
                let dest = dir.join(&file);
                let size = fs::metadata(&p.tmp).map_err(io(&p.tmp))?.len();
                crate::platform::replace_file(&p.tmp, &dest).map_err(io(&dest))?;
                sync_dir(&dir);
                (file, size)
            }
        };
        p.committed = true;
        let entry = entry_from(id, file, size, head, &end, conn_name);
        cat.entries.push(entry.clone());
        self.save_catalog(&p.conn_id, &cat)?;
        if no_rollback {
            self.no_rollback.lock().unwrap_or_else(|e| e.into_inner()).insert(entry.id.clone());
        }
        Ok(entry)
    }

    fn load_catalog(&self, conn_id: &str, key: &Key) -> DbResult<CatalogFile> {
        let path = self.catalog_path(conn_id)?;
        let dir = self.data_dir(conn_id)?;
        let mut cat = match crate::platform::read_file(&path) {
            Ok(bytes) => match open_bytes(FileKind::Catalog, key, &bytes, CATALOG_LIMIT)
                .and_then(|b| super::format::parse_json::<CatalogFile>(&b))
            {
                Ok(c) => c,
                Err(e) if e.code.as_deref() == Some("BACKUP_OTHER_KEY") => return Err(e),
                Err(_) => {
                    // Keep the damaged catalog for inspection, rebuild from the files.
                    let _ = crate::platform::replace_file(&path, path.with_extension("bad"));
                    CatalogFile::default()
                }
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => CatalogFile::default(),
            Err(e) => return Err(io(&path)(e)),
        };
        // Reconcile with the files: entries whose file is gone go; files nobody lists come back.
        let mut changed = false;
        let before = cat.entries.len();
        cat.entries.retain(|e| safe_file(&e.file) && dir.join(&e.file).is_file());
        changed |= cat.entries.len() != before;
        let known: HashSet<String> = cat.entries.iter().map(|e| e.file.clone()).collect();
        if let Ok(rd) = fs::read_dir(&dir) {
            for f in rd.flatten() {
                let name = f.file_name().to_string_lossy().to_string();
                if !name.ends_with(".dbcbak") || known.contains(&name) || !safe_file(&name) {
                    continue;
                }
                let path = f.path();
                let Ok(meta) = fs::symlink_metadata(&path) else { continue };
                if !meta.is_file() {
                    continue;
                }
                let id = name.trim_end_matches(".dbcbak").to_owned();
                match Reader::open(&path, key).and_then(Reader::verify) {
                    Ok((h, e)) => {
                        let conn_name = h.conn_name.clone();
                        cat.entries.push(entry_from(id, name, meta.len(), &h, &e, &conn_name));
                    }
                    Err(err) => cat.entries.push(Entry {
                        id,
                        file: name,
                        conn_id: conn_id.to_owned(),
                        conn_name: String::new(),
                        kind: crate::drivers::DbKind::Sqlite,
                        origin: Default::default(),
                        database: None,
                        schema: None,
                        created_ms: modified_ms(&meta),
                        source: super::model::Source::Snapshot { manual: false },
                        content: Content::Full,
                        tables: Vec::new(),
                        size: meta.len(),
                        content_hash: String::new(),
                        damaged: Some(err.message),
                        outcome: None,
                        not_backed_up: Vec::new(),
                    }),
                }
                changed = true;
            }
        }
        cat.entries.sort_by_key(|e| e.created_ms);
        if changed {
            cat.format = 1;
            // Best effort: listing works even when the catalog can't be written.
            let _ = self.save_catalog(conn_id, &cat);
        }
        Ok(cat)
    }

    fn save_catalog(&self, conn_id: &str, cat: &CatalogFile) -> DbResult<()> {
        let path = self.catalog_path(conn_id)?;
        let mut c = CatalogFile {
            format: 1,
            entries: cat.entries.clone(),
        };
        c.entries.sort_by_key(|e| e.created_ms);
        let b = serde_json::to_vec(&c).map_err(|e| DbError::internal(e.to_string()))?;
        self.write_atomic(&path, FileKind::Catalog, &b)
    }

    /// The connection's backups, oldest first. No key yet and nothing stored: empty, and no
    /// key is created.
    pub fn list(&self, conn_id: &str) -> DbResult<Vec<Entry>> {
        if !self.data_dir(conn_id)?.exists() && !self.catalog_path(conn_id)?.exists() {
            return Ok(Vec::new());
        }
        let key = self.keyring.existing()?;
        let _g = self.guard();
        let mut entries = self.load_catalog(conn_id, &key)?.entries;
        let open = self.open_tx.lock().unwrap_or_else(|e| e.into_inner());
        for e in entries.iter_mut().filter(|e| e.outcome == Some(ChangeOutcome::Pending) && !open.contains(&e.id)) {
            e.outcome = Some(ChangeOutcome::Uncertain);
        }
        Ok(entries)
    }

    /// Connection ids that have backups (also deleted connections).
    pub fn conn_ids(&self) -> Vec<String> {
        let mut out = BTreeMap::new();
        for sub in ["data", "catalog"] {
            if let Ok(rd) = fs::read_dir(self.root.join(sub)) {
                for e in rd.flatten() {
                    let n = e.file_name().to_string_lossy().to_string();
                    let id = n.trim_end_matches(".dbccat").trim_end_matches(".bad").to_owned();
                    if safe_id(&id) {
                        out.insert(id, ());
                    }
                }
            }
        }
        out.into_keys().collect()
    }

    pub fn list_all(&self) -> DbResult<Vec<Entry>> {
        let mut all = Vec::new();
        for id in self.conn_ids() {
            all.extend(self.list(&id)?);
        }
        Ok(all)
    }

    /// The statements backups were made before (shown on hovering, never read otherwise), read
    /// again by today's rules (1.17.0): one that may hold a password becomes
    /// [`crate::store::secret::NOT_KEPT`] whole ([`scrub_source`]). Only the catalog changes
    /// (written whole, then renamed); the backup files aren't touched. Returns how many changed.
    /// `uses`: per connection, the user variables used where a password goes (read from the
    /// query history and the agent log): a statement setting one is replaced too
    /// ([`crate::store::uservar`]).
    pub fn scrub_statements(&self, uses: &UsesByConn) -> usize {
        self.scrub(true, uses)
    }

    /// How many statements [`Self::scrub_statements`] would change now; nothing written.
    pub fn count_statements(&self, uses: &UsesByConn) -> usize {
        self.scrub(false, uses)
    }

    /// A statement using `vars` where a password goes was run on `conn_id`: the records whose
    /// statement sets one of them become [`crate::store::secret::NOT_KEPT`]. How many.
    pub fn forget_setting(&self, conn_id: &str, vars: &std::collections::HashSet<String>) -> usize {
        let uses = std::iter::once((conn_id.to_owned(), vars.clone())).collect();
        let Ok(key) = self.keyring.existing() else {
            return 0;
        };
        let _g = self.guard();
        let Ok(mut cat) = self.load_catalog(conn_id, &key) else {
            return 0;
        };
        let changed: usize = cat.entries.iter_mut().map(|e| usize::from(scrub_setting(&mut e.source, conn_id, &uses))).sum();
        if changed > 0 && self.save_catalog(conn_id, &cat).is_ok() { changed } else { 0 }
    }

    fn scrub(&self, write: bool, uses: &UsesByConn) -> usize {
        let Ok(key) = self.keyring.existing() else {
            return 0;
        };
        let mut n = 0;
        for id in self.conn_ids() {
            let _g = self.guard();
            let Ok(mut cat) = self.load_catalog(&id, &key) else {
                continue;
            };
            let mut changed = 0;
            for e in &mut cat.entries {
                changed += usize::from(scrub_source(e.kind, &mut e.source) || scrub_setting(&mut e.source, &id, uses));
            }
            if changed > 0 && (!write || self.save_catalog(&id, &cat).is_ok()) {
                n += changed;
            }
        }
        n
    }

    /// Records what became of the changes these backups were made for.
    pub fn set_outcome(&self, conn_id: &str, ids: &[String], outcome: Option<super::model::ChangeOutcome>) -> DbResult<()> {
        if ids.is_empty() {
            return Ok(());
        }
        let key = self.keyring.existing()?;
        let _g = self.guard();
        {
            let mut open = self.open_tx.lock().unwrap_or_else(|e| e.into_inner());
            for id in ids {
                if outcome == Some(ChangeOutcome::Pending) {
                    open.insert(id.clone());
                } else {
                    open.remove(id);
                }
            }
        }
        let mut cat = self.load_catalog(conn_id, &key)?;
        let mut changed = false;
        for e in cat.entries.iter_mut().filter(|e| ids.contains(&e.id)) {
            e.outcome = outcome;
            changed = true;
        }
        if changed {
            self.save_catalog(conn_id, &cat)?;
        }
        Ok(())
    }

    /// The changes these backups (of this run of the app) were made for ran and were rolled
    /// back: the backups go, or (`keep`) say so. Not when one of its tables can't be rolled
    /// back (MyISAM): the backup may be the only copy, it stays and says "not sure".
    pub fn rolled_back(&self, conn_id: &str, ids: &[String], keep: bool) -> DbResult<()> {
        let (unsure, undone): (Vec<String>, Vec<String>) = {
            let no = self.no_rollback.lock().unwrap_or_else(|e| e.into_inner());
            ids.iter().cloned().partition(|id| no.contains(id))
        };
        self.set_outcome(conn_id, &unsure, Some(ChangeOutcome::Uncertain))?;
        match undone.is_empty() {
            true => Ok(()),
            false if keep => self.set_outcome(conn_id, &undone, Some(ChangeOutcome::RolledBack)),
            false => {
                self.drop_unused(conn_id, &undone);
                Ok(())
            }
        }
    }

    pub fn find(&self, conn_id: &str, id: &str) -> DbResult<Entry> {
        self.list(conn_id)?
            .into_iter()
            .find(|e| e.id == id)
            .ok_or_else(|| DbError::query(trs!(BACKUP_NOT_FOUND)))
    }

    pub fn open(&self, e: &Entry) -> DbResult<Reader> {
        if !safe_file(&e.file) {
            return Err(DbError::query(trs!(BACKUP_NOT_FOUND)));
        }
        let path = self.data_dir(&e.conn_id)?.join(&e.file);
        let meta = fs::symlink_metadata(&path).map_err(|_| DbError::query(trs!(BACKUP_NOT_FOUND)))?;
        if !meta.is_file() {
            return Err(DbError::query(trs!(BACKUP_NOT_FOUND)));
        }
        let key = self.keyring.existing()?;
        Reader::open(&path, &key)
    }

    /// Deletes entries; a file goes when no remaining entry uses it. An error says how many are
    /// still there: their files couldn't be deleted (another program has them open).
    pub fn delete(&self, conn_id: &str, ids: &[String]) -> DbResult<()> {
        still_there(&self.try_delete(conn_id, ids)?)
    }

    /// Deletes what it can; returns the entries that are still there, with the reason.
    fn try_delete(&self, conn_id: &str, ids: &[String]) -> DbResult<Vec<(Entry, std::io::Error)>> {
        let key = self.keyring.existing()?;
        let _g = self.guard();
        let mut cat = self.load_catalog(conn_id, &key)?;
        let dir = self.data_dir(conn_id)?;
        let (gone, rest): (Vec<Entry>, Vec<Entry>) = std::mem::take(&mut cat.entries).into_iter().partition(|e| ids.contains(&e.id));
        cat.entries = rest;
        // Catalog first: a crash after this leaves a file the next listing adds back, never
        // an entry without a file.
        self.save_catalog(conn_id, &cat)?;
        let used: HashSet<String> = cat.entries.iter().map(|e| e.file.clone()).collect();
        let mut failed: BTreeMap<String, std::io::Error> = BTreeMap::new();
        for g in &gone {
            if used.contains(&g.file) || failed.contains_key(&g.file) {
                continue;
            }
            // Waiting for a file to be let go takes a moment each: not for hundreds of them.
            if let Err(e) = remove_backup_file(&dir, &g.file, failed.len() < PATIENT_DELETES) {
                failed.insert(g.file.clone(), e);
            }
        }
        let left: Vec<(Entry, std::io::Error)> = gone
            .into_iter()
            .filter_map(|e| failed.get(&e.file).map(|why| (e.clone(), same_error(why))))
            .collect();
        if !left.is_empty() {
            // Back as they were: the file itself doesn't know what became of its change. When
            // this fails too, the next listing finds the files.
            cat.entries.extend(left.iter().map(|(e, _)| e.clone()));
            let _ = self.save_catalog(conn_id, &cat);
        }
        if cat.entries.is_empty() {
            let _ = fs::remove_dir(&dir);
        }
        Ok(left)
    }

    /// Deletes backups of a change that didn't happen, without a word. One that can't be
    /// deleted says so in the list: the data is as it has it.
    pub fn drop_unused(&self, conn_id: &str, ids: &[String]) {
        if self.delete(conn_id, ids).is_err() {
            let _ = self.set_outcome(conn_id, ids, Some(ChangeOutcome::RolledBack));
        }
    }

    /// Deletes everything of a connection (its backups when asked, its baseline and policy
    /// always go through other calls).
    pub fn delete_conn(&self, conn_id: &str) -> DbResult<()> {
        let ids: Vec<String> = self.list(conn_id)?.into_iter().map(|e| e.id).collect();
        self.delete(conn_id, &ids)?;
        if let Ok(p) = self.catalog_path(conn_id) {
            let _ = crate::platform::remove_file(p);
        }
        Ok(())
    }

    pub fn usage(
        &self,
        names: &BTreeMap<String, String>,
        keep_snapshots: &dyn Fn(&str) -> Option<usize>,
        limit_bytes: u64,
        now_ms: i64,
    ) -> DbResult<Usage> {
        let mut u = Usage { limit_bytes, ..Default::default() };
        for id in self.conn_ids() {
            let entries = self.list(&id)?;
            let mut files = HashSet::new();
            let mut bytes = 0;
            for e in &entries {
                if files.insert(e.file.clone()) {
                    bytes += e.size;
                }
            }
            let name = names
                .get(&id)
                .cloned()
                .or_else(|| entries.last().map(|e| e.conn_name.clone()))
                .unwrap_or_default();
            u.total_bytes += bytes;
            u.by_conn.push(ConnUsage {
                conn_id: id,
                conn_name: name,
                bytes,
                count: entries.len(),
            });
        }
        u.set_aside_bytes = self.set_aside().iter().map(|s| s.bytes).sum();
        u.total_bytes += u.set_aside_bytes;
        if u.total_bytes > limit_bytes {
            let mut all = self.list_all()?;
            let plan = prune_plan(&mut all, keep_snapshots, limit_bytes.saturating_sub(u.set_aside_bytes), now_ms);
            u.stuck_over_limit = plan.total + u.set_aside_bytes > limit_bytes;
        }
        Ok(u)
    }

    /// Clean-up after a backup: snapshots over each connection's count, then the oldest
    /// snapshots (each connection keeps its newest), then before-change backups older than 7
    /// days, until the total fits `limit_bytes`. Younger before-change backups are never
    /// deleted; if they alone are over the limit, `over_limit` says so.
    pub fn prune(
        &self,
        keep_snapshots: &dyn Fn(&str) -> Option<usize>,
        limit_bytes: u64,
        now_ms: i64,
    ) -> DbResult<PruneReport> {
        // Each connection on its own: one whose files are in use doesn't keep the others from
        // being cleaned up.
        let mut all: Vec<Entry> = Vec::new();
        let mut unreadable = None;
        for id in self.conn_ids() {
            match self.list(&id) {
                Ok(l) => all.extend(l),
                Err(e) => unreadable = Some(e),
            }
        }
        if let (true, Some(e)) = (all.is_empty(), unreadable) {
            return Err(e);
        }
        let mut report = PruneReport::default();
        let plan = prune_plan(&mut all, keep_snapshots, limit_bytes, now_ms);
        let mut by_conn: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for (conn, id) in plan.delete {
            by_conn.entry(conn).or_default().push(id);
        }
        for (conn, ids) in by_conn {
            let left: HashSet<String> = match self.try_delete(&conn, &ids) {
                Ok(left) => left.into_iter().map(|(e, _)| e.id).collect(),
                Err(_) => continue,
            };
            report.deleted.extend(ids.into_iter().filter(|id| !left.contains(id)));
        }
        let mut files = HashSet::new();
        report.total_bytes = all
            .iter()
            .filter(|e| !report.deleted.contains(&e.id) && files.insert((&e.conn_id, &e.file)))
            .map(|e| e.size)
            .sum();
        report.over_limit = report.total_bytes > limit_bytes;
        Ok(report)
    }
}

fn modified_ms(m: &fs::Metadata) -> i64 {
    m.modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// What this app writes to `.tmp/`: `<uuid>.part`, `<uuid>.sqlite` and SQLite's files beside it.
fn own_tmp_name(name: &str) -> bool {
    name.split_once('.').is_some_and(|(id, ext)| {
        id.len() == 32 && id.bytes().all(|c| c.is_ascii_hexdigit()) && matches!(ext, "part" | "sqlite" | "sqlite-journal" | "sqlite-wal" | "sqlite-shm")
    })
}

/// What [`Store::start_over`] moved to `folder`, and the folders it was in, innermost first.
/// Only names this app gives; a link is listed itself and not followed.
fn own_files(folder: &Path) -> (Vec<PathBuf>, Vec<PathBuf>) {
    fn inside(dir: &Path, name_ok: fn(&str) -> bool, files: &mut Vec<PathBuf>) {
        for e in fs::read_dir(dir).into_iter().flatten().flatten() {
            if name_ok(&e.file_name().to_string_lossy()) && e.file_type().is_ok_and(|t| t.is_file()) {
                files.push(e.path());
            }
        }
    }
    let real_dir = |p: &Path| fs::symlink_metadata(p).is_ok_and(|m| m.is_dir());
    let (mut files, mut dirs) = (Vec::new(), Vec::new());
    if !real_dir(folder) {
        return (files, dirs);
    }
    for part in ["catalog", "data", "state"] {
        let d = folder.join(part);
        if is_link(&d) {
            files.push(d);
            continue;
        }
        if !real_dir(&d) {
            continue;
        }
        match part {
            "catalog" => inside(&d, |n| n.ends_with(".dbccat"), &mut files),
            "state" => inside(&d, |n| n.ends_with(".dbcsta"), &mut files),
            _ => {
                for conn in fs::read_dir(&d).into_iter().flatten().flatten().map(|c| c.path()).filter(|c| real_dir(c)) {
                    inside(&conn, safe_file, &mut files);
                    dirs.push(conn);
                }
            }
        }
        dirs.push(d);
    }
    let fp = folder.join("key-fingerprint");
    if fs::symlink_metadata(&fp).is_ok_and(|m| m.is_file()) {
        files.push(fp);
    }
    dirs.push(folder.to_owned());
    (files, dirs)
}

/// Deletes [`own_files`], then the folders that are empty with that.
fn remove_own(folder: &Path) -> std::io::Result<()> {
    let (files, dirs) = own_files(folder);
    for f in files {
        if is_link(&f) { remove_link(&f)? } else { crate::platform::remove_file(&f)? }
    }
    for d in dirs {
        let _ = fs::remove_dir(d);
    }
    Ok(())
}

fn safe_file(name: &str) -> bool {
    name.ends_with(".dbcbak") && safe_id(name.trim_end_matches(".dbcbak"))
}

/// How many files that stay in use are waited for in one deletion.
const PATIENT_DELETES: usize = 4;

/// Removes a backup file only if it is a plain file directly in `dir`. One that is gone
/// already is fine.
fn remove_backup_file(dir: &Path, file: &str, patient: bool) -> std::io::Result<()> {
    if !safe_file(file) {
        return Ok(());
    }
    let p = dir.join(file);
    let r = match fs::symlink_metadata(&p) {
        Ok(m) if m.is_file() && patient => crate::platform::remove_file(&p),
        Ok(m) if m.is_file() => fs::remove_file(&p),
        Ok(_) => Ok(()),
        Err(e) => Err(e),
    };
    match r {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        r => r,
    }
}

fn same_error(e: &std::io::Error) -> std::io::Error {
    e.raw_os_error().map_or_else(|| std::io::Error::new(e.kind(), e.to_string()), std::io::Error::from_raw_os_error)
}

/// "In use" only when the system says so; any other reason in its own words. `data.left`: how
/// many are still there.
fn still_there(left: &[(Entry, std::io::Error)]) -> DbResult<()> {
    let Some((_, why)) = left.iter().find(|(_, e)| !crate::platform::is_in_use(e)).or(left.first()) else { return Ok(()) };
    let count = left.len();
    let mut e = match crate::platform::is_in_use(why) {
        true => DbError::query(tr!(BACKUP_DELETE_IN_USE, count)).with_code("BACKUP_IN_USE"),
        false => DbError::query(tr!(BACKUP_DELETE_FAILED, count, why)).with_code("BACKUP_NOT_DELETED"),
    };
    e.data = Some(Box::new(serde_json::json!({ "left": count })));
    Err(e)
}

/// Fails early when the disk is nearly full (same threshold as scheduled tasks).
fn check_space(dir: &Path) -> DbResult<()> {
    if let Some(free) = crate::schedule::run::free_space(dir) {
        if free < 64 * 1024 * 1024 {
            return Err(DbError::query(trs!(BACKUP_DISK_FULL)).with_code("BACKUP_DISK_FULL"));
        }
    }
    Ok(())
}

/// A before-change backup's statement read again: [`crate::store::secret::NOT_KEPT`] when it
/// may hold a password by today's rules, or an earlier version hid something in it (`***` by a
/// password word); true when that changed it. Not the file name a "Run SQL File" backup keeps
/// there.
pub fn scrub_source(kind: crate::drivers::DbKind, source: &mut super::model::Source) -> bool {
    if let super::model::Source::BeforeChange { op, statement: Some(st), .. } = source {
        if *op != super::model::Op::SqlFile && crate::store::secret::old_has_secret(Some(kind), st) {
            *st = crate::store::secret::NOT_KEPT.to_owned();
            return true;
        }
    }
    false
}

/// Per connection, the user variables used where a password goes.
pub type UsesByConn = std::collections::HashMap<String, std::collections::HashSet<String>>;

/// A before-change backup's statement that sets a user variable `uses` says is used where a
/// password goes on `conn_id` (`UPDATE … SET a = (@p := '…')`, then `IDENTIFIED BY @p`):
/// [`crate::store::secret::NOT_KEPT`]; true when that changed it.
fn scrub_setting(source: &mut super::model::Source, conn_id: &str, uses: &UsesByConn) -> bool {
    let Some(vars) = uses.get(conn_id) else {
        return false;
    };
    if let super::model::Source::BeforeChange { op, statement: Some(st), .. } = source {
        if *op != super::model::Op::SqlFile && *st != crate::store::secret::NOT_KEPT && crate::store::uservar::sets_any(st, vars) {
            *st = crate::store::secret::NOT_KEPT.to_owned();
            return true;
        }
    }
    false
}

fn entry_from(id: String, file: String, size: u64, h: &Head, e: &End, conn_name: &str) -> Entry {
    let tables: Vec<EntryTable> = e
        .tables
        .iter()
        .map(|t| {
            let (schema, name) = match (&h.schema, t.name.split_once('.')) {
                (_, Some((s, n)))
                    if matches!(h.kind, crate::drivers::DbKind::Postgres | crate::drivers::DbKind::Mongodb) =>
                {
                    (Some(s.to_owned()), n.to_owned())
                }
                _ => (None, t.name.clone()),
            };
            EntryTable {
                schema,
                name,
                rows: t.rows,
                structure_only: t.structure_only,
                partial: t.partial,
                relation: t.relation.clone(),
            }
        })
        .collect();
    Entry {
        id,
        file,
        conn_id: h.conn_id.clone(),
        conn_name: if conn_name.is_empty() {
            h.conn_name.clone()
        } else {
            conn_name.to_owned()
        },
        kind: h.kind,
        origin: h.origin.clone(),
        database: h.database.clone(),
        schema: h.schema.clone(),
        created_ms: h.created_ms,
        // A file of an older version may hold what is hidden today.
        source: {
            let mut s = h.source.clone();
            scrub_source(h.kind, &mut s);
            s
        },
        content: h.content,
        tables,
        size,
        content_hash: e.content_hash.clone(),
        damaged: None,
        outcome: None,
        not_backed_up: h.not_backed_up.clone(),
    }
}

pub struct PrunePlan {
    pub delete: Vec<(String, String)>,
    pub total: u64,
    pub over_limit: bool,
}

/// The pure part of [`Store::prune`] (unit tested with a fake clock).
pub fn prune_plan(
    all: &mut [Entry],
    keep_snapshots: &dyn Fn(&str) -> Option<usize>,
    limit_bytes: u64,
    now_ms: i64,
) -> PrunePlan {
    all.sort_by_key(|e| e.created_ms);
    let mut deleted: HashSet<String> = HashSet::new();
    // Size of the files still used.
    let total = |deleted: &HashSet<String>, all: &[Entry]| -> u64 {
        let mut files = HashSet::new();
        all.iter()
            .filter(|e| !deleted.contains(&e.id))
            .filter(|e| files.insert((e.conn_id.clone(), e.file.clone())))
            .map(|e| e.size)
            .sum()
    };
    // 1. Each connection's snapshot count.
    let conns: Vec<String> = {
        let mut c: Vec<String> = all.iter().map(|e| e.conn_id.clone()).collect();
        c.sort();
        c.dedup();
        c
    };
    for c in &conns {
        let Some(keep) = keep_snapshots(c) else { continue };
        let snaps: Vec<&Entry> = all
            .iter()
            .filter(|e| &e.conn_id == c && e.source.is_snapshot())
            .collect();
        let keep = keep.max(1);
        if snaps.len() > keep {
            for e in snaps.iter().take(snaps.len() - keep) {
                deleted.insert(e.id.clone());
            }
        }
    }
    // 0. Scheduled scripts' backups: each task keeps its newest few, whatever their age.
    let task_of = |e: &Entry| match &e.source {
        super::model::Source::BeforeChange { task: Some(t), .. } => Some(t.clone()),
        _ => None,
    };
    {
        let mut by_task: BTreeMap<(String, String), Vec<&Entry>> = BTreeMap::new();
        for e in all.iter() {
            if let Some(t) = task_of(e) {
                by_task.entry((e.conn_id.clone(), t)).or_default().push(e);
            }
        }
        for (_, mut v) in by_task {
            v.sort_by_key(|e| std::cmp::Reverse(e.created_ms));
            for e in v.into_iter().skip(KEEP_TASK_BACKUPS) {
                deleted.insert(e.id.clone());
            }
        }
    }
    // Newest snapshot per connection: never deleted for space.
    let newest: HashSet<String> = conns
        .iter()
        .filter_map(|c| {
            all.iter()
                .filter(|e| &e.conn_id == c && e.source.is_snapshot())
                .max_by_key(|e| e.created_ms)
                .map(|e| e.id.clone())
        })
        .collect();
    // 2. Oldest snapshots while over the limit.
    for e in all.iter() {
        if total(&deleted, all) <= limit_bytes {
            break;
        }
        if e.source.is_snapshot() && !newest.contains(&e.id) {
            deleted.insert(e.id.clone());
        }
    }
    // 3. Before-change / before-restore older than 7 days. The clock can't be trusted
    // blindly: an entry from "the future" (the clock was turned back) counts as new, and each
    // connection's latest [`KEEP_RECENT_BEFORE`] are kept whatever the clock says (it may
    // have jumped forward).
    let recent: HashSet<String> = conns
        .iter()
        .flat_map(|c| {
            let mut v: Vec<&Entry> = all.iter().filter(|e| &e.conn_id == c && !e.source.is_snapshot() && task_of(e).is_none()).collect();
            v.sort_by_key(|e| std::cmp::Reverse(e.created_ms));
            v.into_iter().take(KEEP_RECENT_BEFORE).map(|e| e.id.clone()).collect::<Vec<_>>()
        })
        .collect();
    for e in all.iter() {
        if total(&deleted, all) <= limit_bytes {
            break;
        }
        // Scheduled scripts' backups aren't protected by age (kept by count above).
        let old = (e.created_ms <= now_ms && now_ms - e.created_ms > KEEP_BEFORE_CHANGE_MS) || task_of(e).is_some();
        if !e.source.is_snapshot() && old && !recent.contains(&e.id) {
            deleted.insert(e.id.clone());
        }
    }
    let t = total(&deleted, all);
    PrunePlan {
        delete: all
            .iter()
            .filter(|e| deleted.contains(&e.id))
            .map(|e| (e.conn_id.clone(), e.id.clone()))
            .collect(),
        total: t,
        over_limit: t > limit_bytes,
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]
mod tests {
    use super::super::model::{Op, Source};
    use super::*;

    thread_local! {
        static CORRUPT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }

    /// Between writing and reading back: flips a byte in the middle of the file (asked for
    /// by the test on this thread).
    pub fn maybe_corrupt(path: &Path) {
        if CORRUPT.with(|c| c.replace(false)) {
            let mut b = fs::read(path).unwrap();
            let i = b.len() / 2;
            b[i] ^= 0x01;
            fs::write(path, b).unwrap();
        }
    }

    /// A file that doesn't read back as written is not kept, and
    /// leaves nothing in `.tmp/`.
    #[test]
    fn commit_reads_back_before_keeping() {
        use crate::backup::format::{Head, TableRec, FORMAT};
        use crate::value::RawValue;
        let dir = std::env::temp_dir().join(format!("n112_store_{}", uuid::Uuid::new_v4().simple()));
        let store = Store::at(dir.join("backups"), crate::store::secrets::Secrets::dev_file(dir.join("passwords.json")));
        let head = Head {
            format: FORMAT,
            kind: crate::drivers::DbKind::Sqlite,
            origin: Default::default(),
            conn_id: "c1".into(),
            conn_name: String::new(),
            database: None,
            schema: None,
            created_ms: 1,
            source: Source::Snapshot { manual: true },
            content: Content::Full,
            not_backed_up: Vec::new(),
        };
        let write = |corrupt: bool| {
            let mut p = store.begin("c1").unwrap();
            p.w().unwrap().head(&head).unwrap();
            p.w().unwrap().table(&TableRec { name: "t".into(), ..Default::default() }, "main").unwrap();
            let rows: Vec<Vec<RawValue>> = (0..2000).map(|i| vec![RawValue::Int(i), RawValue::Text(format!("row {i}"))]).collect();
            p.w().unwrap().rows(&rows).unwrap();
            CORRUPT.with(|c| c.set(corrupt));
            store.commit(p, &head, "conn")
        };
        let e = write(true).unwrap_err();
        assert_eq!(e.code.as_deref(), Some("BACKUP_DAMAGED"), "{e}");
        assert!(store.list("c1").unwrap().is_empty(), "not listed");
        let left: Vec<_> = fs::read_dir(store.tmp_dir()).unwrap().flatten().collect();
        assert!(left.is_empty(), "nothing left in .tmp: {left:?}");
        write(false).unwrap();
        assert_eq!(store.list("c1").unwrap().len(), 1);
        fs::remove_dir_all(&dir).unwrap();
    }

    /// 1.17.0: the statement a backup was made before, as an older version kept it in the
    /// catalog, is read again by today's rules (hidden, or the fixed text); a new backup's is
    /// by those rules already; a "Run SQL File" backup's file name is left; the backup file isn't
    /// touched.
    #[test]
    fn old_statements_are_read_again() {
        use crate::backup::format::{Head, TableRec, FORMAT};
        let dir = std::env::temp_dir().join(format!("v117_store_{}", uuid::Uuid::new_v4().simple()));
        let store = Store::at(dir.join("backups"), crate::store::secrets::Secrets::dev_file(dir.join("passwords.json")));
        let before = |op: Op, st: &str| Source::BeforeChange { op, targets: vec!["t".into()], statement: Some(st.into()), client: None, task: None };
        let commit = |source: Source| {
            let head = Head {
                format: FORMAT,
                kind: crate::drivers::DbKind::Mysql,
                origin: Default::default(),
                conn_id: "c1".into(),
                conn_name: String::new(),
                database: Some("main".into()),
                schema: None,
                created_ms: 1,
                source,
                content: Content::Full,
                not_backed_up: Vec::new(),
            };
            let mut p = store.begin("c1").unwrap();
            p.w().unwrap().head(&head).unwrap();
            p.w().unwrap().table(&TableRec { name: "t".into(), ..Default::default() }, "main").unwrap();
            store.commit(p, &head, "conn").unwrap().id
        };
        let statement = |id: &str| match &store.list("c1").unwrap().into_iter().find(|e| e.id == id).unwrap().source {
            Source::BeforeChange { statement, .. } => statement.clone().unwrap(),
            _ => unreachable!(),
        };
        // New: by today's rules when written.
        let fresh = commit(before(Op::Update, "UPDATE t SET a = 1 -- token: hunter2"));
        assert_eq!(statement(&fresh), crate::store::redact::NOT_KEPT);
        let ids = [
            commit(before(Op::Update, "UPDATE t SET a = 1")),
            commit(before(Op::Query, "SELECT 1")),
            commit(before(Op::SqlFile, "token hunter2.sql")),
            commit(before(Op::Delete, "DELETE FROM t")),
            commit(before(Op::Update, "UPDATE t SET a = 2")),
        ];
        let files: Vec<(std::path::PathBuf, Vec<u8>)> = walk(&dir.join("backups").join("data")).into_iter().map(|f| { let b = fs::read(&f).unwrap(); (f, b) }).collect();
        // As 1.16.0 kept them in the catalog.
        let key = store.keyring.existing().unwrap();
        let mut cat = store.load_catalog("c1", &key).unwrap();
        for e in &mut cat.entries {
            if let Source::BeforeChange { statement: Some(st), .. } = &mut e.source {
                if e.id == ids[0] {
                    *st = "UPDATE t SET a = 1 -- token: hunter2".into();
                } else if e.id == ids[1] {
                    *st = "SET @p = 'hunter2'; CREATE USER x IDENTIFIED BY @p".into();
                } else if e.id == ids[4] {
                    // As an earlier 1.17.0 build hid it (at the wrong place).
                    *st = "UPDATE cfg SET v = JSON_SET(v, '$.smtp.password'***, 'hunter2')".into();
                }
            }
        }
        store.save_catalog("c1", &cat).unwrap();
        assert_eq!((store.count_statements(&Default::default()), store.count_statements(&Default::default())), (3, 3));
        assert_eq!(store.scrub_statements(&Default::default()), 3);
        assert_eq!(statement(&ids[4]), crate::store::redact::NOT_KEPT);
        assert_eq!(statement(&ids[0]), crate::store::redact::NOT_KEPT);
        assert_eq!(statement(&ids[1]), crate::store::redact::NOT_KEPT);
        assert_eq!(statement(&ids[2]), "token hunter2.sql");
        assert_eq!(statement(&ids[3]), "DELETE FROM t");
        assert_eq!(store.scrub_statements(&Default::default()), 0);
        // A statement setting a user variable used where a password goes on this connection
        // (read from the history and the agent log): replaced too, when read again at start and
        // when the statement using it runs. Another connection's variable, `@uid`: left.
        let pw = ["Hq7", "zXv"].concat();
        let set = commit(before(Op::Update, &format!("UPDATE t SET a = (@p := '{pw}')")));
        let uid = commit(before(Op::Update, "UPDATE t SET a = (@uid := 5)"));
        let set2 = commit(before(Op::Update, &format!("UPDATE t SET a = (@q := '{pw}')")));
        assert_eq!(statement(&set), format!("UPDATE t SET a = (@p := '{pw}')"));
        let uses: UsesByConn = [("c1".to_owned(), ["p".to_owned()].into()), ("c2".to_owned(), ["q".to_owned()].into())].into();
        assert_eq!(store.count_statements(&uses), 1);
        assert_eq!(store.scrub_statements(&uses), 1);
        assert_eq!(statement(&set), crate::store::redact::NOT_KEPT);
        assert_eq!(statement(&uid), "UPDATE t SET a = (@uid := 5)");
        assert_eq!(statement(&set2), format!("UPDATE t SET a = (@q := '{pw}')"), "c2's @q is another variable");
        assert_eq!(store.forget_setting("c1", &["q".to_owned()].into()), 1);
        assert_eq!(statement(&set2), crate::store::redact::NOT_KEPT);
        assert_eq!(statement(&uid), "UPDATE t SET a = (@uid := 5)");
        for (f, b) in files {
            assert_eq!(fs::read(&f).unwrap(), b, "{f:?} untouched");
        }
        fs::remove_dir_all(&dir).unwrap();
    }

    fn walk(dir: &Path) -> Vec<std::path::PathBuf> {
        let mut out = Vec::new();
        for e in fs::read_dir(dir).into_iter().flatten().flatten() {
            let p = e.path();
            if p.is_dir() {
                out.extend(walk(&p));
            } else {
                out.push(p);
            }
        }
        out
    }

    /// `.tmp/` clean-up at start leaves a file being written.
    #[test]
    fn clean_tmp_keeps_held_files() {
        let dir = std::env::temp_dir().join(format!("n112_store_{}", uuid::Uuid::new_v4().simple()));
        let store = Store::at(dir.join("backups"), crate::store::secrets::Secrets::dev_file(dir.join("passwords.json")));
        let p = store.begin("c1").unwrap();
        let id = uuid::Uuid::new_v4().simple().to_string();
        let left = [".part", ".sqlite", ".sqlite-journal", ".sqlite-wal", ".sqlite-shm"].map(|e| store.tmp_dir().join(format!("{id}{e}")));
        let others = ["notes.txt", "report.part", "shop.sqlite", &format!("{id}.txt")].map(|n| store.tmp_dir().join(n));
        for f in left.iter().chain(&others) {
            fs::write(f, b"x").unwrap();
        }
        store.clean_tmp();
        assert!(p.tmp.exists(), "being written: kept");
        assert!(left.iter().all(|f| !f.exists()), "left by a crash: removed");
        assert!(others.iter().all(|f| f.exists()), "not ours: kept");
        drop(p);
        fs::remove_dir_all(&dir).unwrap();
    }

    fn link(to: &Path, at: &Path) {
        #[cfg(unix)]
        std::os::unix::fs::symlink(to, at).unwrap();
        #[cfg(windows)]
        assert!(std::process::Command::new("cmd").args(["/c", "mklink", "/J"]).arg(at).arg(to).output().unwrap().status.success());
    }

    /// `.tmp` is a link to a folder with the owner's files, some with names like ours: the link
    /// goes and nothing else, by the clean-up as by the first backup.
    #[test]
    fn a_link_for_tmp_goes_and_what_it_leads_to_stays() {
        for by_backup in [false, true] {
            let dir = std::env::temp_dir().join(format!("win_store_{}", uuid::Uuid::new_v4().simple()));
            let store = Store::at(dir.join("backups"), crate::store::secrets::Secrets::dev_file(dir.join("passwords.json")));
            let out = dir.join("out");
            fs::create_dir_all(&out).unwrap();
            fs::create_dir_all(store.root()).unwrap();
            let files = ["my_notes.txt", &format!("{}.part", uuid::Uuid::new_v4().simple())].map(|n| out.join(n));
            files.iter().for_each(|f| fs::write(f, b"mine").unwrap());
            link(&out, &store.tmp_dir());
            if by_backup {
                let p = store.begin("c1").unwrap();
                assert!(p.tmp.exists() && !out.join(p.tmp.file_name().unwrap()).exists());
            } else {
                store.clean_tmp();
            }
            assert!(fs::symlink_metadata(store.tmp_dir()).unwrap().is_dir(), "a folder of its own");
            assert!(files.iter().all(|f| fs::read(f).unwrap() == b"mine"));
            assert_eq!(fs::read_dir(&out).unwrap().count(), 2);
            fs::remove_dir_all(&dir).unwrap();
        }
    }

    /// Set-aside backups: only what "start over" moved there is deleted, also when `set-aside`
    /// leads to a folder of the owner's that has folders with numbers for names.
    #[test]
    fn set_aside_deletes_only_what_it_moved_there() {
        let dir = std::env::temp_dir().join(format!("win_store_{}", uuid::Uuid::new_v4().simple()));
        let secrets = || crate::store::secrets::Secrets::dev_file(dir.join("passwords.json"));
        let store = Store::at(dir.join("backups"), secrets());
        let out = dir.join("out");
        let mine = ["2023/data/trip/a.jpg", "2023/state/x", "2024/b.jpg"].map(|f| out.join(f));
        for f in &mine {
            fs::create_dir_all(f.parent().unwrap()).unwrap();
            fs::write(f, b"mine").unwrap();
        }
        fs::create_dir_all(store.root()).unwrap();
        link(&out, &store.set_aside_root());
        store.key_for_writing().unwrap();
        assert_eq!(store.recover_set_aside().unwrap().moved, 0);
        assert!(mine.iter().all(|f| f.exists()), "recovering");
        assert_eq!(store.set_aside().len(), 0, "not backups");
        for n in ["2023", "2024"] {
            store.delete_set_aside(n).unwrap();
        }
        assert!(mine.iter().all(|f| f.exists()), "deleting");

        // Ours among them: that goes, with its folders.
        let ours = out.join("77");
        for f in ["data/c1/b1.dbcbak", "catalog/c1.dbccat", "state/c1.own.dbcsta", "key-fingerprint", "data/c2/b2.dbcbak", "data/c2/mine.txt"] {
            fs::create_dir_all(ours.join(f).parent().unwrap()).unwrap();
            fs::write(ours.join(f), b"x").unwrap();
        }
        let l = store.set_aside();
        assert_eq!((l.len(), l[0].bytes, l[0].name.as_str()), (1, 5, "77"));
        store.delete_set_aside("77").unwrap();
        assert!(store.set_aside().is_empty());
        assert!(ours.join("data/c2/mine.txt").exists() && !ours.join("data/c2/b2.dbcbak").exists());
        assert!(!ours.join("data/c1").exists() && !ours.join("catalog").exists() && !ours.join("state").exists());
        fs::remove_file(ours.join("data/c2/mine.txt")).unwrap();
        store.delete_set_aside("77").unwrap();
        assert!(!ours.exists(), "nothing left in it: the folder goes");
        fs::remove_dir_all(&dir).unwrap();
    }

    /// A failed write gives its `.part` up at once (the disk is freed before the error
    /// is shown), not when the backup is dropped after its clean-up.
    #[test]
    fn failed_write_frees_the_part_at_once() {
        let dir = std::env::temp_dir().join(format!("n112_store_{}", uuid::Uuid::new_v4().simple()));
        let store = Store::at(dir.join("backups"), crate::store::secrets::Secrets::dev_file(dir.join("passwords.json")));
        let mut p = store.begin("c1").unwrap();
        assert!(p.tmp.exists());
        p.discard();
        assert!(!p.tmp.exists(), "deleted while the Pending is still alive");
        assert!(p.w().is_err(), "nothing more can be written");
        drop(p);
        fs::remove_dir_all(&dir).unwrap();
    }

    fn e(conn: &str, id: &str, age_days: i64, size: u64, snap: bool, now: i64) -> Entry {
        Entry {
            id: id.into(),
            file: format!("{id}.dbcbak"),
            conn_id: conn.into(),
            conn_name: String::new(),
            kind: crate::drivers::DbKind::Postgres,
            origin: Default::default(),
            database: None,
            schema: None,
            created_ms: now - age_days * 24 * 3600 * 1000,
            source: if snap {
                Source::Snapshot { manual: false }
            } else {
                Source::BeforeChange { op: Op::Truncate, targets: vec![], statement: None, client: None, task: None }
            },
            content: Content::Full,
            tables: vec![],
            size,
            content_hash: id.into(),
            damaged: None,
            outcome: None,
            not_backed_up: Vec::new(),
        }
    }

    #[test]
    fn prune_rules() {
        let now = 100 * 24 * 3600 * 1000;
        let mut all = vec![
            e("a", "s1", 9, 100, true, now),
            e("a", "s2", 8, 100, true, now),
            e("a", "s3", 1, 100, true, now),
            e("b", "s4", 20, 100, true, now),
            e("a", "c_old", 10, 100, false, now),
            e("a", "c_new", 2, 500, false, now),
        ];
        // Newer before-change backups (empty), so c_old isn't among a's latest
        // KEEP_RECENT_BEFORE.
        for i in 0..KEEP_RECENT_BEFORE {
            all.push(e("a", &format!("r{i}"), 1, 0, false, now));
        }
        // Keep 2 snapshots on a; a huge limit: only the count rule applies.
        let p = prune_plan(&mut all, &|c| (c == "a").then_some(2), 10_000, now);
        assert_eq!(p.delete, vec![("a".into(), "s1".into())]);
        assert!(!p.over_limit);
        // Tight limit: s2 goes (not s3, a's newest; not s4, b's only), then c_old (> 7 days),
        // never c_new (2 days). Still over: reported.
        let p = prune_plan(&mut all, &|_| None, 300, now);
        let ids: Vec<&str> = p.delete.iter().map(|d| d.1.as_str()).collect();
        assert!(ids.contains(&"s1") && ids.contains(&"s2") && ids.contains(&"c_old"));
        assert!(!ids.contains(&"s3") && !ids.contains(&"s4") && !ids.contains(&"c_new"));
        assert!(p.over_limit);
    }

    /// The 7 days follow the machine's clock, which can jump: entries from the future count as
    /// new, and after a jump ahead the latest few still stay.
    #[test]
    fn prune_doesnt_trust_the_clock() {
        let now = 100 * 24 * 3600 * 1000;
        // Clock turned back: entries "from the future" are new.
        let mut all = vec![e("a", "future", -30, 100, false, now), e("a", "old", 30, 100, false, now)];
        for i in 0..KEEP_RECENT_BEFORE {
            all.push(e("a", &format!("r{i}"), -1, 0, false, now));
        }
        let p = prune_plan(&mut all, &|_| None, 0, now);
        let ids: Vec<&str> = p.delete.iter().map(|d| d.1.as_str()).collect();
        assert!(!ids.contains(&"future"), "{ids:?}");
        assert!(ids.contains(&"old"), "{ids:?}");
        // Clock jumped a year ahead: everything looks old, the latest few still stay.
        let mut all: Vec<Entry> = (0..KEEP_RECENT_BEFORE + 3).map(|i| e("a", &format!("b{i}"), i as i64, 100, false, now)).collect();
        let p = prune_plan(&mut all, &|_| None, 0, now + 365 * 24 * 3600 * 1000);
        assert_eq!(p.delete.len(), 3, "only the ones past the latest {KEEP_RECENT_BEFORE}");
        let mut ids: Vec<&str> = p.delete.iter().map(|d| d.1.as_str()).collect();
        ids.sort();
        assert_eq!(ids, ["b10", "b11", "b12"]);
    }

    #[test]
    fn shared_files_count_once() {
        let now = 10;
        let mut a = e("a", "x", 0, 100, false, now);
        let mut b = e("a", "y", 0, 0, false, now);
        b.file = a.file.clone();
        a.created_ms = 1;
        let mut all = vec![a, b];
        let p = prune_plan(&mut all, &|_| None, 1000, now);
        assert_eq!(p.total, 100);
    }
}
