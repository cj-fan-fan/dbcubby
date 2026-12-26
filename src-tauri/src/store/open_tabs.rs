//! 1.17.0: the tabs open at quit, and the SQL typed in them, come back at the next start.
//!
//! `open_tabs.json` in the data directory (next to `history.sqlite`), readable by the user only,
//! written through a temporary file and `platform::replace_file`. The web view hands over what its
//! tabs are about every half second after a change; the file is written 2 s after the last one,
//! at once when a transaction opens, and at quit with `closedCleanly`.
//!
//! - No password reaches the file: a tab whose text the query history's rules would mask (and
//!   so `scheme://user:secret@host`) keeps no text at all, only `"notSaved": "password"`.
//! - Nor one set in a user variable first (`SET @p = '…'` in one tab, `CREATE USER x
//!   IDENTIFIED BY @p` in another): a tab whose text sets
//!   a variable used where a password goes ([`crate::store::uservar::Linked`]: in any open tab's
//!   text, run or not, or by a statement run on any connection this run) keeps no text either.
//!   A statement using one that is run after the tab was written has the file written again at
//!   once, not 2 s later.
//! - Limits: 512 KiB of text a tab, 4 MiB together (the tab shown first, then in order), 200 tabs.
//! - A file that isn't ours to read (not JSON, another format, a newer version, too big, a link)
//!   is renamed aside (`open_tabs.json.bad`) and nothing comes back.
//! - `app_prefs.json` holds the setting 重开时恢复标签页 (not `settings.json`: 1.16.0 rewrites that
//!   whole and would drop a field it doesn't know). Off: nothing is kept and the files go.
//!
//! What the tabs are is the web view's (`src/lib/openTabs.ts`): here they are objects with a
//! `kind`, maybe a `text` and its `dbKind`, checked for size and passwords, nothing else.

use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::drivers::DbKind;
use crate::error::{DbError, DbResult};
use crate::store::uservar::{self, Linked};

pub const FILE: &str = "open_tabs.json";
pub const PREFS: &str = "app_prefs.json";
pub const FORMAT: &str = "dbcubby-open-tabs";
pub const VERSION: u64 = 1;
pub const MAX_TAB_TEXT: usize = 512 * 1024;
pub const MAX_TOTAL_TEXT: usize = 4 * 1024 * 1024;
pub const MAX_TABS: usize = 200;
const MAX_FILE: u64 = 8 * 1024 * 1024;
/// After the last change, before the file is written.
pub const WRITE_AFTER: Duration = Duration::from_secs(2);

/// What the web view hands over.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Put {
    /// Index of the tab shown.
    pub active: Option<usize>,
    pub tabs: Vec<Value>,
    /// A transaction just opened in a tab: written now, not 2 s later.
    #[serde(default)]
    pub now: bool,
}

/// What a start finds.
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Loaded {
    pub tabs: Vec<Value>,
    pub active: Option<usize>,
    /// The app didn't quit properly last time (tabs marked `txOpen` lost their transaction).
    pub crashed: bool,
    /// The file couldn't be read and was renamed aside: its name.
    pub renamed: Option<String>,
    /// More tabs than [`MAX_TABS`] were open: the rest weren't kept.
    pub dropped: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct OnDisk {
    format: String,
    version: u64,
    saved_at: u64,
    closed_cleanly: bool,
    active: Option<usize>,
    tabs: Vec<Value>,
    #[serde(default, skip_serializing_if = "is_zero")]
    dropped: usize,
}

fn is_zero(n: &usize) -> bool {
    *n == 0
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Prefs {
    pub restore_tabs: bool,
}

impl Default for Prefs {
    fn default() -> Self {
        Prefs { restore_tabs: true }
    }
}

#[derive(Default)]
struct Inner {
    /// The last snapshot handed over, checked (`None`: nothing since the start).
    current: Option<OnDisk>,
    /// Text hash → holds a password, for the texts of the last snapshot.
    secrets: HashMap<u64, bool>,
    loaded: bool,
    /// Whether what is on disk has a tab with a transaction open, as last written or read
    /// (`None`: not known; not read again from disk at every hand-over).
    disk_tx: Option<bool>,
    /// Hashes of the texts on disk, as last written or read: one found to set a variable used
    /// where a password goes has the file written again at once.
    disk_texts: HashSet<u64>,
}

pub struct OpenTabs {
    dir: PathBuf,
    inner: Mutex<Inner>,
    prefs: Mutex<Option<Prefs>>,
    /// Bumped by every hand-over; a pending write goes ahead only if it is still the latest.
    generation: AtomicU64,
    /// Quitting without asking: the web view's last hand-over arrives (`final`) or time runs out.
    finals: (Mutex<u64>, std::sync::Condvar),
    /// One write at a time, of the newest snapshot (taken under it).
    writing: Mutex<()>,
    /// The variables used where a password goes ([`OpenTabs::link`]; its own until linked).
    linked: Mutex<Arc<Linked>>,
}

impl OpenTabs {
    pub fn new(data_dir: &Path) -> Arc<Self> {
        Arc::new(OpenTabs {
            dir: data_dir.to_owned(),
            inner: Mutex::default(),
            prefs: Mutex::new(None),
            generation: AtomicU64::new(0),
            finals: (Mutex::new(0), std::sync::Condvar::new()),
            writing: Mutex::new(()),
            linked: Mutex::default(),
        })
    }

    /// Takes this run's variables used where a password goes from `linked` and gives it those of
    /// the open tabs; a variable newly used (a statement run) has the tabs checked again and the
    /// file written at once when one of them is no longer kept.
    pub fn link(self: &Arc<Self>, linked: Arc<Linked>) {
        let me = Arc::downgrade(self);
        linked.listen(Arc::new(move || {
            if let Some(me) = me.upgrade() {
                me.recheck();
            }
        }));
        *self.linked.lock().unwrap_or_else(|e| e.into_inner()) = linked;
    }

    fn linked(&self) -> Arc<Linked> {
        self.linked.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// The last snapshot checked again against the variables used where a password goes; written
    /// now when a tab's text is no longer kept.
    pub fn recheck(&self) {
        if !self.prefs().restore_tabs {
            return;
        }
        let linked = self.linked();
        let changed = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let vars = linked.vars();
            match inner.current.as_mut() {
                Some(cur) => !link_tabs(cur.tabs.iter_mut().filter_map(Value::as_object_mut), &vars).is_empty(),
                None => false,
            }
        };
        if changed {
            self.write_now(false);
        }
    }

    fn path(&self) -> PathBuf {
        self.dir.join(FILE)
    }

    pub fn prefs(&self) -> Prefs {
        let mut p = self.prefs.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(p) = *p {
            return p;
        }
        let read = read_prefs(&self.dir.join(PREFS));
        *p = Some(read);
        read
    }

    /// Turns restoring on or off; off deletes what was kept (the file and those renamed aside).
    pub fn set_prefs(&self, prefs: Prefs) -> DbResult<()> {
        if self.prefs() != prefs {
            let bytes = serde_json::to_vec_pretty(&serde_json::json!({ "version": 1, "restoreTabs": prefs.restore_tabs }))?;
            write_private_atomic(&self.dir.join(PREFS), &bytes)?;
        }
        *self.prefs.lock().unwrap_or_else(|e| e.into_inner()) = Some(prefs);
        if !prefs.restore_tabs {
            self.generation.fetch_add(1, Ordering::SeqCst);
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.current = None;
            inner.secrets.clear();
            inner.disk_tx = Some(false);
            inner.disk_texts.clear();
            drop(inner);
            self.remove_files();
        }
        Ok(())
    }

    fn remove_files(&self) {
        let _ = crate::platform::remove_file(self.path());
        if let Ok(rd) = std::fs::read_dir(&self.dir) {
            for e in rd.flatten() {
                let name = e.file_name().to_string_lossy().into_owned();
                if name.starts_with(&format!("{FILE}.bad")) {
                    let _ = crate::platform::remove_file(e.path());
                }
            }
        }
    }

    /// Reads what the last run left, once (later calls find nothing). From then on the file
    /// says `closedCleanly: false` until a proper quit.
    pub fn load(&self) -> Loaded {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if !inner.loaded {
            remove_temporary(&self.dir);
        }
        if inner.loaded || !self.prefs().restore_tabs {
            inner.loaded = true;
            return Loaded::default();
        }
        inner.loaded = true;
        let path = self.path();
        let read = match read_file(&path) {
            Ok(None) => return Loaded::default(),
            Ok(Some(d)) => d,
            Err(()) => {
                return Loaded { renamed: self.rename_aside(), ..Loaded::default() };
            }
        };
        let (tabs, dropped) = valid_tabs(read.tabs);
        let active = read.active.filter(|a| *a < tabs.len());
        let out = Loaded { tabs: tabs.clone(), active, crashed: !read.closed_cleanly, renamed: None, dropped: dropped + read.dropped };
        // A crash from here on is seen at the next start.
        let mut now = OnDisk { closed_cleanly: false, saved_at: now_ms(), tabs, active, ..read };
        now.dropped = 0;
        inner.disk_tx = write_disk(&path, &now).ok().map(|()| has_tx(&now));
        inner.disk_texts = texts_of(&now);
        inner.current = Some(now);
        out
    }

    fn rename_aside(&self) -> Option<String> {
        let path = self.path();
        let mut to = self.dir.join(format!("{FILE}.bad"));
        if to.exists() || to.symlink_metadata().is_ok() {
            to = self.dir.join(format!("{FILE}.bad-{}", now_ms()));
        }
        std::fs::rename(&path, &to).ok()?;
        to.file_name().map(|n| n.to_string_lossy().into_owned())
    }

    /// Takes the web view's tabs: checked now, written [`WRITE_AFTER`] later (or now).
    pub fn put(self: &Arc<Self>, put: Put) {
        let linked = self.linked();
        if !self.prefs().restore_tabs {
            // Not kept; what the tabs use is still told (the AI, the web view's storage).
            linked.set_open(open_uses(&put.tabs));
            return;
        }
        let (checked, unlinked) = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let (disk, gone) = check_linked(put, &mut inner.secrets, &linked);
            inner.current = Some(disk.clone());
            // A text on disk now found to set such a variable: written now.
            (disk, gone.iter().any(|h| inner.disk_texts.contains(h)))
        };
        let generation = self.generation.fetch_add(1, Ordering::SeqCst) + 1;
        if unlinked || (checked.tabs.iter().any(|t| t.get("txOpen") == Some(&Value::Bool(true))) && self.wrote_tx_less()) {
            // A transaction that just opened is on disk before anything can crash, and a text
            // with a password gone from it at once.
            self.write_now(false);
            return;
        }
        let me = self.clone();
        tauri::async_runtime::spawn(async move {
            tokio::time::sleep(WRITE_AFTER).await;
            if me.generation.load(Ordering::SeqCst) == generation {
                me.write_now(false);
            }
        });
    }

    /// How many final hand-overs came so far.
    pub fn finals(&self) -> u64 {
        *self.finals.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The web view's last hand-over before quitting has come.
    pub fn final_came(&self) {
        *self.finals.0.lock().unwrap_or_else(|e| e.into_inner()) += 1;
        self.finals.1.notify_all();
    }

    /// Waits until a final hand-over after `seen` comes, at most `max`.
    pub fn wait_final(&self, seen: u64, max: Duration) {
        let g = self.finals.0.lock().unwrap_or_else(|e| e.into_inner());
        let _ = self.finals.1.wait_timeout_while(g, max, |n| *n <= seen);
    }

    /// Whether the file on disk has no tab with a transaction (so one opening is written now).
    fn wrote_tx_less(&self) -> bool {
        if let Some(tx) = self.inner.lock().unwrap_or_else(|e| e.into_inner()).disk_tx {
            return !tx;
        }
        match read_file(&self.path()) {
            Ok(Some(d)) => !has_tx(&d),
            _ => true,
        }
    }

    /// Writes what was handed over last; `clean`: the app is quitting properly.
    pub fn write_now(&self, clean: bool) {
        if !self.prefs().restore_tabs {
            return;
        }
        let _w = self.writing.lock().unwrap_or_else(|e| e.into_inner());
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let Some(cur) = inner.current.clone() else {
            return;
        };
        drop(inner);
        let disk = OnDisk { closed_cleanly: clean, saved_at: now_ms(), ..cur };
        let written = write_disk(&self.path(), &disk);
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.disk_tx = written.as_ref().ok().map(|()| has_tx(&disk));
        if written.is_ok() {
            inner.disk_texts = texts_of(&disk);
        }
        drop(inner);
        if written.is_err() {
            // Only the draft is lost: the app goes on (noted for 报告问题, without the message).
            crate::store::recent_errors::note("openTabs", "write");
        }
    }
}

fn has_tx(d: &OnDisk) -> bool {
    d.tabs.iter().any(|t| t.get("txOpen") == Some(&Value::Bool(true)))
}

fn texts_of(d: &OnDisk) -> HashSet<u64> {
    d.tabs.iter().filter_map(|t| t.get("text").and_then(Value::as_str)).map(hash_text).collect()
}

/// The user variables the tabs' texts use where a password goes ([`uservar::password_vars`]),
/// over every tab, whatever its kind or connection.
fn open_uses(tabs: &[Value]) -> HashSet<String> {
    tabs.iter().filter_map(|t| t.get("text").and_then(Value::as_str)).flat_map(uservar::password_vars).collect()
}

/// Tabs whose text sets one of `vars` ([`uservar::sets_any`]) keep no text, as with a password;
/// the hashes of the texts taken out.
fn link_tabs<'a>(tabs: impl Iterator<Item = &'a mut Map<String, Value>>, vars: &HashSet<String>) -> Vec<u64> {
    let mut gone = Vec::new();
    if vars.is_empty() {
        return gone;
    }
    for t in tabs {
        let Some(Value::String(text)) = t.get("text") else {
            continue;
        };
        if uservar::sets_any(text, vars) {
            gone.push(hash_text(text));
            t.insert("text".into(), Value::Null);
            t.insert("cursor".into(), Value::Null);
            t.insert("notSaved".into(), Value::String("password".into()));
        }
    }
    gone
}

fn now_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

fn hash_text(s: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    s.hash(&mut h);
    h.finish()
}

fn db_kind(v: &Value) -> Option<DbKind> {
    serde_json::from_value(v.get("dbKind")?.clone()).ok()
}

#[cfg(test)]
fn check(put: Put, secrets: &mut HashMap<u64, bool>) -> OnDisk {
    check_linked(put, secrets, &Linked::default()).0
}

/// The tabs as they go to disk: at most [`MAX_TABS`]; a text with a password, setting a user
/// variable used where a password goes, too long, or past the total, replaced by why it isn't
/// there. `secrets` keeps what was found per text. The variables the texts use (every tab's, the
/// tabs over [`MAX_TABS`] too) are given to `linked`; with the rest of the run's, they take out
/// the tabs setting one: the hashes of those texts.
fn check_linked(put: Put, secrets: &mut HashMap<u64, bool>, linked: &Linked) -> (OnDisk, Vec<u64>) {
    linked.set_open(open_uses(&put.tabs));
    let dropped = put.tabs.len().saturating_sub(MAX_TABS);
    let mut tabs: Vec<Map<String, Value>> = put.tabs.into_iter().take(MAX_TABS).filter_map(|t| match t {
        Value::Object(m) if m.get("kind").is_some_and(Value::is_string) => Some(m),
        _ => None,
    }).collect();
    let active = put.active.filter(|a| *a < tabs.len());
    let mut seen = HashMap::new();
    for t in &mut tabs {
        let Some(Value::String(text)) = t.get("text") else {
            continue;
        };
        let why = if text.len() > MAX_TAB_TEXT {
            Some("tooLong")
        } else {
            let kind = db_kind(&Value::Object(t.clone())).unwrap_or(DbKind::Postgres);
            // By the text alone: every kind's rules read it, whatever the tab's kind.
            let h = hash_text(text);
            let secret = *secrets.get(&h).unwrap_or(&false) || (!secrets.contains_key(&h) && holds_secret(kind, text));
            seen.insert(h, secret);
            secret.then_some("password")
        };
        if let Some(why) = why {
            t.insert("text".into(), Value::Null);
            t.insert("cursor".into(), Value::Null);
            t.insert("notSaved".into(), Value::String(why.into()));
        }
    }
    *secrets = seen;
    let gone = link_tabs(tabs.iter_mut(), &linked.vars());
    // Over the total: the tab shown first, then in order.
    let order: Vec<usize> = active.into_iter().chain((0..tabs.len()).filter(|i| Some(*i) != active)).collect();
    let mut total = 0usize;
    for i in order {
        let t = &mut tabs[i];
        let Some(Value::String(text)) = t.get("text") else {
            continue;
        };
        if total + text.len() > MAX_TOTAL_TEXT {
            t.insert("text".into(), Value::Null);
            t.insert("cursor".into(), Value::Null);
            t.insert("notSaved".into(), Value::String("overTotal".into()));
        } else {
            total += text.len();
        }
    }
    let disk = OnDisk {
        format: FORMAT.into(),
        version: VERSION,
        saved_at: now_ms(),
        closed_cleanly: false,
        active,
        tabs: tabs.into_iter().map(Value::Object).collect(),
        dropped,
    };
    (disk, gone)
}

/// The query history's check ([`crate::store::secret::has_secret_any`]): every kind's rules and
/// the loose ones ([`crate::store::loose`]), which read the whole text alike, strings, comments
/// and names. A draft is rather not kept than kept with a password (1.17.0).
pub fn holds_secret(kind: DbKind, text: &str) -> bool {
    crate::commands::library::has_secret(kind, text)
}

/// Tabs that are objects with a `kind`, their text a string of at most [`MAX_TAB_TEXT`] bytes
/// (a wrong one is dropped alone), at most [`MAX_TABS`]; and how many were dropped for that.
fn valid_tabs(tabs: Vec<Value>) -> (Vec<Value>, usize) {
    let over = tabs.len().saturating_sub(MAX_TABS);
    let ok = tabs
        .into_iter()
        .take(MAX_TABS)
        .filter(|t| {
            t.get("kind").is_some_and(Value::is_string)
                && match t.get("text") {
                    None | Some(Value::Null) => true,
                    Some(Value::String(s)) => s.len() <= MAX_TAB_TEXT,
                    _ => false,
                }
        })
        .collect();
    (ok, over)
}

/// `Ok(None)`: no file. `Err`: there is one, but it isn't ours to read.
fn read_file(path: &Path) -> Result<Option<OnDisk>, ()> {
    let meta = match path.symlink_metadata() {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(()),
    };
    // Not through a link (the contents could be anybody's), nothing huge.
    if meta.file_type().is_symlink() || !meta.is_file() || meta.len() > MAX_FILE {
        return Err(());
    }
    let bytes = crate::platform::read_file(path).map_err(|_| ())?;
    let disk: OnDisk = serde_json::from_slice(&bytes).map_err(|_| ())?;
    if disk.format != FORMAT || disk.version > VERSION || disk.version == 0 {
        return Err(());
    }
    Ok(Some(disk))
}

fn read_prefs(path: &Path) -> Prefs {
    let Ok(meta) = path.symlink_metadata() else {
        return Prefs::default();
    };
    if meta.file_type().is_symlink() || meta.len() > 64 * 1024 {
        return Prefs::default();
    }
    crate::platform::read_file(path)
        .ok()
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
        .and_then(|v| v.get("restoreTabs").and_then(Value::as_bool))
        .map(|restore_tabs| Prefs { restore_tabs })
        .unwrap_or_default()
}

fn write_disk(path: &Path, disk: &OnDisk) -> DbResult<()> {
    // Never through a link that took the file's place.
    if path.symlink_metadata().is_ok_and(|m| m.file_type().is_symlink()) {
        return Err(DbError::internal(format!("{FILE} is a link")));
    }
    write_private_atomic(path, &serde_json::to_vec(disk)?)
}

/// What [`write_private_atomic`] leaves when the app is killed before its rename:
/// `open_tabs.tmp-`, `app_prefs.tmp-` or `updates.tmp-` and 8 hexadecimal digits, a file directly in the data
/// folder. Removed at start; nothing else is.
fn remove_temporary(dir: &Path) {
    let ours = |name: &str| {
        ["open_tabs.tmp-", "app_prefs.tmp-", "updates.tmp-"]
            .iter()
            .filter_map(|p| name.strip_prefix(p))
            .any(|rest| rest.len() == 8 && rest.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)))
    };
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let Some(name) = e.file_name().to_str().map(str::to_owned) else { continue };
        // A file, not a folder or a link of that name.
        if ours(&name) && std::fs::symlink_metadata(e.path()).is_ok_and(|m| m.is_file()) {
            let _ = crate::platform::remove_file(e.path());
        }
    }
}

/// A file only the user can read, written whole through a temporary file and
/// `platform::replace_file`.
pub(crate) fn write_private_atomic(path: &Path, bytes: &[u8]) -> DbResult<()> {
    let tmp = path.with_extension(format!("tmp-{}", &uuid::Uuid::new_v4().simple().to_string()[..8]));
    let written = crate::platform::rewrite_private(&tmp).and_then(|mut f| f.write_all(bytes).and_then(|_| f.sync_all()));
    if let Err(e) = written.and_then(|_| crate::platform::replace_file(&tmp, path)) {
        let _ = std::fs::remove_file(&tmp);
        return Err(DbError::internal(e.to_string()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn dir() -> PathBuf {
        let d = std::env::temp_dir().join(format!("v117_open_tabs_{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn q(text: &str, kind: &str) -> Value {
        json!({ "kind": "query", "connId": "c1", "dbKind": kind, "text": text, "cursor": { "anchor": 1, "head": 1 } })
    }

    /// A write killed before its rename leaves `open_tabs.tmp-xxxxxxxx` (a draft) in
    /// the data folder; the next start removes it, and nothing else: only that exact name (or the
    /// preferences' own), only files, only in this folder.
    #[test]
    fn temporary_files_a_kill_left_are_removed_at_start() {
        let d = dir();
        let ours = ["open_tabs.tmp-0123abcd", "app_prefs.tmp-89abcdef", "updates.tmp-0123abcd"];
        let others = ["open_tabs.tmp-0123abc", "open_tabs.tmp-0123abcg", "open_tabs.tmp-0123abcdx", "open_tabs.tmp-0123abcd.txt", "notes.tmp-0123abcd", "open_tabs.json.bad-1", "客户.tmp-0123abcd😀"];
        for n in ours.iter().chain(&others) {
            std::fs::write(d.join(n), b"x").unwrap();
        }
        // A folder of that name, and one inside a folder: left.
        std::fs::create_dir_all(d.join("open_tabs.tmp-fedcba98")).unwrap();
        std::fs::create_dir_all(d.join("sub")).unwrap();
        std::fs::write(d.join("sub").join("open_tabs.tmp-0123abcd"), b"x").unwrap();
        let tabs = OpenTabs::new(&d);
        let _ = tabs.load();
        for n in ours {
            assert!(!d.join(n).exists(), "{n} removed");
        }
        for n in others {
            assert!(d.join(n).exists(), "{n} kept");
        }
        assert!(d.join("open_tabs.tmp-fedcba98").is_dir());
        assert!(d.join("sub").join("open_tabs.tmp-0123abcd").exists());
        let _ = std::fs::remove_dir_all(&d);
    }

    /// Every kind's rules read every text, so a form only
    /// one kind's rules know (a name passed as `changeUserPassword`'s password: MongoDB; a string
    /// right after `password` with no space: SQL) isn't kept in a tab of any kind, seen there
    /// first or not.
    #[test]
    fn the_same_text_is_not_kept_in_a_tab_of_any_kind() {
        let mut secrets = HashMap::new();
        for (text, other, own) in [("db.changeUserPassword(name, pw)", "mysql", "mongodb"), ("SET password'hunter2'", "redis", "mysql")] {
            let d = check(Put { active: Some(0), tabs: vec![q(text, other)], now: false }, &mut secrets);
            assert_eq!(d.tabs[0].get("notSaved").and_then(Value::as_str), Some("password"), "{text} in {other}");
            let d = check(Put { active: Some(0), tabs: vec![q(text, other), q(text, own)], now: false }, &mut secrets);
            for t in &d.tabs {
                assert_eq!(t.get("notSaved").and_then(Value::as_str), Some("password"), "{text}");
            }
        }
    }

    #[test]
    fn passwords_and_limits_keep_no_text() {
        let mut secrets = HashMap::new();
        let big = "x".repeat(MAX_TAB_TEXT + 1);
        let tabs = vec![
            q("SELECT 1 -- 客户ID 😀", "mysql"),
            q("ALTER USER bob IDENTIFIED BY 'hunter2'", "mysql"),
            q("-- psql postgres://u:pw9@h/db\nSELECT 1", "postgres"),
            q("AUTH default s3cret", "redis"),
            q(&big, "postgres"),
            json!({ "kind": "table", "connId": "c1", "name": "orders" }),
            json!("not a tab"),
        ];
        let d = check(Put { active: Some(0), tabs, now: false }, &mut secrets);
        let why: Vec<Option<&str>> = d.tabs.iter().map(|t| t.get("notSaved").and_then(Value::as_str)).collect();
        assert_eq!(why, [None, Some("password"), Some("password"), Some("password"), Some("tooLong"), None]);
        assert_eq!(d.tabs[0]["text"], "SELECT 1 -- 客户ID 😀");
        for t in &d.tabs[1..5] {
            assert_eq!(t["text"], Value::Null);
        }
        let file = serde_json::to_string(&d).unwrap();
        for s in ["hunter2", "pw9", "s3cret"] {
            assert!(!file.contains(s), "{s} in {file}");
        }
    }

    #[test]
    fn over_the_total_the_shown_tab_first() {
        let mut secrets = HashMap::new();
        let part = "y".repeat(MAX_TAB_TEXT);
        let tabs: Vec<Value> = (0..10).map(|_| q(&part, "sqlite")).collect();
        let d = check(Put { active: Some(9), tabs, now: false }, &mut secrets);
        let kept: Vec<bool> = d.tabs.iter().map(|t| t["text"].is_string()).collect();
        // 4 MiB / 512 KiB = 8: the shown one (9th) and the first seven.
        assert_eq!(kept, [true, true, true, true, true, true, true, false, false, true]);
        assert_eq!(d.tabs[7]["notSaved"], "overTotal");
        let many: Vec<Value> = (0..MAX_TABS + 5).map(|_| json!({ "kind": "status", "connId": "c" })).collect();
        let d = check(Put { active: None, tabs: many, now: false }, &mut secrets);
        assert_eq!((d.tabs.len(), d.dropped), (MAX_TABS, 5));
    }

    #[test]
    fn urls_with_passwords_anywhere() {
        assert!(holds_secret(DbKind::Mongodb, "// mongodb://admin:pa55@h:27017\ndb.c.find()"));
        assert!(holds_secret(DbKind::Sqlite, "/* redis://:pw@h */ SELECT 1"));
        assert!(!holds_secret(DbKind::Sqlite, "SELECT 'http://example.com/a:b' -- 客户"));
        assert!(!holds_secret(DbKind::Mongodb, "db.c.find({ url: 'mongodb://h:27017' })"));
        // Ends in the middle of a character or a URL: no panic.
        assert!(!holds_secret(DbKind::Postgres, "SELECT '😀://"));
        assert!(!holds_secret(DbKind::Postgres, "x://"));
    }

    #[test]
    fn round_trip_crash_and_clean_quit() {
        let d = dir();
        let s = OpenTabs::new(&d);
        assert!(s.load().tabs.is_empty());
        s.inner.lock().unwrap().current = Some(check(Put { active: Some(0), tabs: vec![q("SELECT 2", "mysql")], now: false }, &mut HashMap::new()));
        s.write_now(false);
        // Not quit properly: the next start sees it.
        let s2 = OpenTabs::new(&d);
        let l = s2.load();
        assert!(l.crashed);
        assert_eq!(l.tabs[0]["text"], "SELECT 2");
        assert_eq!(l.active, Some(0));
        // Loaded once only.
        assert!(s2.load().tabs.is_empty());
        s2.write_now(true);
        let l = OpenTabs::new(&d).load();
        assert!(!l.crashed);
        assert_eq!(l.tabs.len(), 1);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(d.join(FILE)).unwrap().permissions().mode() & 0o777, 0o600);
        }
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn unreadable_files_are_renamed_aside() {
        let d = dir();
        for bad in ["{not json", r#"{"format":"other","version":1,"savedAt":0,"closedCleanly":true,"active":null,"tabs":[]}"#, r#"{"format":"dbcubby-open-tabs","version":2,"savedAt":0,"closedCleanly":true,"active":null,"tabs":[]}"#] {
            std::fs::write(d.join(FILE), bad).unwrap();
            let l = OpenTabs::new(&d).load();
            assert!(l.tabs.is_empty());
            let name = l.renamed.expect("renamed");
            assert!(name.starts_with("open_tabs.json.bad"), "{name}");
            assert_eq!(std::fs::read_to_string(d.join(&name)).unwrap(), bad);
            assert!(!d.join(FILE).exists());
        }
        // One wrong tab goes alone.
        std::fs::write(d.join(FILE), r#"{"format":"dbcubby-open-tabs","version":1,"savedAt":0,"closedCleanly":true,"active":1,"tabs":[{"kind":"query","text":5},{"kind":"query","text":"SELECT 3"}]}"#).unwrap();
        let l = OpenTabs::new(&d).load();
        assert_eq!(l.tabs.len(), 1);
        assert_eq!(l.active, None);
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_link_is_not_followed() {
        let d = dir();
        let elsewhere = d.join("elsewhere.json");
        std::fs::write(&elsewhere, r#"{"format":"dbcubby-open-tabs","version":1,"savedAt":0,"closedCleanly":true,"active":null,"tabs":[{"kind":"query","text":"theirs"}]}"#).unwrap();
        std::os::unix::fs::symlink(&elsewhere, d.join(FILE)).unwrap();
        let s = OpenTabs::new(&d);
        let l = s.load();
        assert!(l.tabs.is_empty() && l.renamed.is_some());
        // Writing doesn't go through a link either.
        std::os::unix::fs::symlink(&elsewhere, d.join(FILE)).unwrap();
        assert!(write_disk(&d.join(FILE), &check(Put::default(), &mut HashMap::new())).is_err());
        assert!(std::fs::read_to_string(&elsewhere).unwrap().contains("theirs"));
        std::fs::remove_dir_all(&d).unwrap();
    }

    /// With a transaction open, a hand-over doesn't read the file back (what was
    /// written is known); the first one with the transaction is written at once, the next ones
    /// after the usual pause.
    #[test]
    fn a_transaction_open_doesnt_read_the_file_at_each_hand_over() {
        let d = dir();
        let s = OpenTabs::new(&d);
        let _ = s.load();
        let tx = |text: &str| Put { active: Some(0), tabs: vec![json!({ "kind": "query", "connId": "c1", "dbKind": "postgres", "text": text, "txOpen": true })], now: true };
        s.put(tx("UPDATE t SET a = 1"));
        assert!(std::fs::read_to_string(d.join(FILE)).unwrap().contains("UPDATE t SET a = 1"), "the transaction that opened: at once");
        // Gone from disk meanwhile: the next hand-over doesn't look (1.17.0 before: read the
        // file each time, found no transaction there and wrote again at once).
        std::fs::remove_file(d.join(FILE)).unwrap();
        s.put(tx("UPDATE t SET a = 2 -- 客户😀"));
        assert!(!d.join(FILE).exists(), "not written at once again");
        std::thread::sleep(WRITE_AFTER + Duration::from_millis(500));
        assert!(std::fs::read_to_string(d.join(FILE)).unwrap().contains("a = 2"), "written after the pause");
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn turning_it_off_deletes_what_was_kept() {
        let d = dir();
        std::fs::write(d.join(FILE), "{}").unwrap();
        std::fs::write(d.join(format!("{FILE}.bad")), "{}").unwrap();
        let s = OpenTabs::new(&d);
        assert!(s.prefs().restore_tabs);
        s.set_prefs(Prefs { restore_tabs: false }).unwrap();
        assert!(!d.join(FILE).exists() && !d.join(format!("{FILE}.bad")).exists());
        assert!(OpenTabs::new(&d).load().tabs.is_empty());
        assert!(!OpenTabs::new(&d).prefs().restore_tabs);
        let v: Value = serde_json::from_slice(&std::fs::read(d.join(PREFS)).unwrap()).unwrap();
        assert_eq!(v, json!({ "version": 1, "restoreTabs": false }));
        std::fs::remove_dir_all(&d).unwrap();
    }

    /// 1.17.0: `SET @p = '…'` in one tab, a statement
    /// using `@p` where a password goes in another. Made up at run time.
    fn pw() -> String {
        ["Hq7", "zXv", "9k"].concat()
    }

    fn why(d: &OnDisk) -> Vec<Option<&str>> {
        d.tabs.iter().map(|t| t.get("notSaved").and_then(Value::as_str)).collect()
    }

    /// Neither tab run: both keep no text, whatever their connections; a variable not used
    /// where a password goes, or another one, is kept; case, `:=` and `INTO` are read.
    #[test]
    fn a_tab_setting_a_variable_used_for_a_password_in_another() {
        let pw = pw();
        let other = |text: &str| json!({ "kind": "query", "connId": "c2", "dbKind": "mysql", "text": text });
        let cases: Vec<(Vec<Value>, Vec<Option<&str>>)> = vec![
            (vec![q(&format!("SET @p = '{pw}'"), "mysql"), q("ALTER USER y IDENTIFIED BY @p", "mysql")], vec![Some("password"), Some("password")]),
            // Another connection's tab: not split by connection.
            (vec![q(&format!("SET @p = '{pw}'"), "mysql"), other("CREATE USER x IDENTIFIED BY @p")], vec![Some("password"), Some("password")]),
            (vec![q(&format!("SET @P := '{pw}'"), "mysql"), q("CREATE USER x IDENTIFIED BY @p", "mysql")], vec![Some("password"), Some("password")]),
            (vec![q(&format!("SELECT '{pw}' INTO @p"), "mysql"), q("SET PASSWORD FOR x = PASSWORD(@P)", "mysql")], vec![Some("password"), Some("password")]),
            (vec![q(&format!("SET @p = '{pw}'"), "mysql"), q("SET @s = CONCAT('CREATE USER x IDENTIFIED BY ''', @p, '''')", "mysql")], vec![Some("password"), Some("password")]),
            // Not used where a password goes, or another variable: kept.
            (vec![q("SET @uid = 5", "mysql"), q("SELECT * FROM t WHERE id = @uid", "mysql")], vec![None, None]),
            (vec![q("SET @q = 'abc'", "mysql"), q("CREATE USER x IDENTIFIED BY @p", "mysql")], vec![None, Some("password")]),
        ];
        for (tabs, want) in cases {
            let texts: Vec<String> = tabs.iter().map(|t| t["text"].as_str().unwrap().replace(&pw, "<pw>")).collect();
            let d = check_linked(Put { active: Some(0), tabs, now: false }, &mut HashMap::new(), &Linked::default()).0;
            assert_eq!(why(&d), want, "{texts:?}");
            assert!(!serde_json::to_string(&d).unwrap().contains(&pw), "{texts:?}");
        }
    }

    /// A statement run this run on any connection (noted by the query history, the agent log or
    /// Q&A) links the tab too, with no other tab using the variable.
    #[test]
    fn a_variable_used_by_a_statement_run_this_run() {
        let linked = Arc::new(Linked::default());
        let used = Arc::new(uservar::Used::default());
        linked.add(&used);
        let tabs = || vec![q(&format!("SET @p = '{}'", pw()), "mysql"), q("SET @uid = 5", "mysql")];
        let d = check_linked(Put { active: Some(0), tabs: tabs(), now: false }, &mut HashMap::new(), &linked).0;
        assert_eq!(why(&d), [None, None]);
        assert!(!used.note("c9", &["p".to_owned()], "CREATE USER x IDENTIFIED BY @p"));
        let d = check_linked(Put { active: Some(0), tabs: tabs(), now: false }, &mut HashMap::new(), &linked).0;
        assert_eq!(why(&d), [Some("password"), None]);
    }

    fn holds(d: &Path, needle: &str) -> bool {
        std::fs::read_to_string(d.join(FILE)).unwrap().contains(needle)
    }

    fn leftovers(d: &Path) -> Vec<String> {
        std::fs::read_dir(d).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).filter(|n| n.contains(".tmp-")).collect()
    }

    /// The `SET` tab already on disk, then the statement using its variable run: the file is
    /// written again at once, on the thread that noted it (a kill right after finds no
    /// password); then a hand-over with the tab using it typed, also at once.
    #[test]
    fn written_again_at_once_when_a_variable_is_used() {
        let d = dir();
        let pw = pw();
        let linked = Arc::new(Linked::default());
        let used = Arc::new(uservar::Used::default());
        linked.add(&used);
        let s = OpenTabs::new(&d);
        s.link(linked.clone());
        let _ = s.load();
        s.put(Put { active: Some(0), tabs: vec![q(&format!("SET @p = '{pw}'"), "mysql"), q("SELECT 1", "mysql")], now: false });
        s.write_now(false);
        assert!(holds(&d, &pw), "the tab on disk before");
        // Another connection's statement, noted: written before `note` returns.
        used.note("c7", &["p".to_owned()], "CREATE USER x IDENTIFIED BY @p");
        assert!(!holds(&d, &pw), "written again at once");
        let v: Value = serde_json::from_str(&std::fs::read_to_string(d.join(FILE)).unwrap()).unwrap();
        assert_eq!(v["tabs"][0]["notSaved"], "password");
        assert_eq!(v["tabs"][1]["text"], "SELECT 1");
        assert!(leftovers(&d).is_empty(), "{:?}", leftovers(&d));
        // The same with a tab typed (not run): the next hand-over writes at once.
        let d2 = dir();
        let s2 = OpenTabs::new(&d2);
        s2.link(Arc::new(Linked::default()));
        let _ = s2.load();
        s2.put(Put { active: Some(0), tabs: vec![q(&format!("SET @k = '{pw}'"), "mysql")], now: false });
        s2.write_now(false);
        assert!(holds(&d2, &pw));
        s2.put(Put { active: Some(0), tabs: vec![q(&format!("SET @k = '{pw}'"), "mysql"), q("ALTER USER y IDENTIFIED BY @k", "mysql")], now: false });
        assert!(!holds(&d2, &pw), "not 2 s later");
        assert!(leftovers(&d2).is_empty());
        // A text never written: the usual pause.
        s2.put(Put { active: Some(0), tabs: vec![q("SELECT 2", "mysql")], now: false });
        assert!(!holds(&d2, "SELECT 2"));
        std::fs::remove_dir_all(&d).unwrap();
        std::fs::remove_dir_all(&d2).unwrap();
    }

    /// Off, nothing is kept, but what the open tabs use is still known (the AI, the web view's
    /// storage ask it).
    #[test]
    fn what_the_tabs_use_is_known_when_not_kept() {
        let d = dir();
        let s = OpenTabs::new(&d);
        let linked = Arc::new(Linked::default());
        s.link(linked.clone());
        s.set_prefs(Prefs { restore_tabs: false }).unwrap();
        s.put(Put { active: Some(0), tabs: vec![q("CREATE USER x IDENTIFIED BY @Pw", "mysql")], now: false });
        assert!(linked.sets_one("SET @pw = 'x'"));
        assert!(!linked.sets_one("SET @uid = 5"));
        assert!(!d.join(FILE).exists());
        std::fs::remove_dir_all(&d).unwrap();
    }
}
