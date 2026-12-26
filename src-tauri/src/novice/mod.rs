//! 新手界面 (1.15.0): the interface mode — simple or full — and what goes with it, kept in
//! `novice.json` in the data directory (docs/novice.md).
//!
//! The mode only decides which entry points the window shows and how texts are worded. No
//! backend code acts differently by mode: every write goes through the same commands, the
//! same confirmations and the same backups, whatever the mode. Only the native menu reads it
//! here, to put the professional items under 「更多」.
//!
//! - **First launch**: decided once, before any store creates a file ([`detect`]). A fresh
//!   install (no saved connections, an empty data directory, no `novice.json`) is asked
//!   「你熟悉数据库吗？」; everyone else (upgrades) gets the full interface and is never asked.
//! - A new file, so 1.14.0 never reads or rewrites it: going back keeps the choice.

#![deny(clippy::indexing_slicing, clippy::string_slice, clippy::unwrap_used, clippy::expect_used)]

pub mod display;
pub mod fklabels;
pub mod sample;
pub mod sqlite_count;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

use crate::error::DbResult;

pub const FILE_VERSION: u32 = 1;
pub const FILE_NAME: &str = "novice.json";
/// Larger files are not read (they would be a later version's or damaged).
const MAX_FILE_BYTES: u64 = 1024 * 1024;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum UiMode {
    #[default]
    Full,
    Simple,
    /// A later version's mode: read as full.
    #[serde(other)]
    Unknown,
}

impl UiMode {
    pub fn simple(self) -> bool {
        self == UiMode::Simple
    }
}

/// How the mode was chosen.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum DecidedBy {
    /// Data from an earlier version was there: never asked.
    #[default]
    Upgrade,
    /// A fresh install that hasn't answered yet: asked at every launch until it does.
    Pending,
    /// Answered 「你熟悉数据库吗？」.
    Asked,
    /// Changed in Settings, the menu or ⌘K.
    Settings,
    #[serde(other)]
    Unknown,
}

/// `novice.json`. Only structured values, never translated text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct NoviceFile {
    pub version: u32,
    pub mode: UiMode,
    pub decided_by: DecidedBy,
    /// Terms in the window can be clicked / hovered for an explanation.
    pub glossary: bool,
    /// Full mode: the plain-language line under a raw database error.
    pub plain_in_full: bool,
    /// Full mode: the plain-language summary at the top of 1.12.0's confirmations.
    pub confirm_summary_in_full: bool,
    /// Per connection: show the names foreign keys point at. Missing = the default: on in
    /// simple mode except for production connections, off in full mode.
    pub fk_labels: BTreeMap<String, bool>,
    /// Per connection: show values in plain words (value meanings from the notes, display
    /// rules). Missing = the default: on in simple mode, off in full mode (1.14.0's grid, value
    /// meanings on hover).
    pub plain_values: BTreeMap<String, bool>,
    /// The connection made by 「用示例库试一试」, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sample_conn: Option<String>,
}

impl Default for NoviceFile {
    fn default() -> Self {
        Self {
            version: FILE_VERSION,
            mode: UiMode::Full,
            decided_by: DecidedBy::Upgrade,
            glossary: true,
            plain_in_full: true,
            confirm_summary_in_full: true,
            fk_labels: BTreeMap::new(),
            plain_values: BTreeMap::new(),
            sample_conn: None,
        }
    }
}

/// What the window gets at start (in `app_info`) and after each change.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct NoviceView {
    pub mode: UiMode,
    /// Show 「你熟悉数据库吗？」.
    pub ask: bool,
    pub glossary: bool,
    pub plain_in_full: bool,
    pub confirm_summary_in_full: bool,
    pub fk_labels: BTreeMap<String, bool>,
    pub plain_values: BTreeMap<String, bool>,
    pub sample_conn: Option<String>,
}

/// Foreign keys' names for a connection without its own switch: on in simple mode except on
/// production, off in full mode (an upgraded user sees 1.14.0's grid and no extra queries).
/// The window computes the same (`fkLabelsOn`).
pub fn fk_labels_default(simple: bool, prod: bool) -> bool {
    simple && !prod
}

/// The mode the native menu is built for (set at start and on every change).
static SIMPLE: AtomicBool = AtomicBool::new(false);

pub fn menu_simple() -> bool {
    SIMPLE.load(Ordering::SeqCst)
}

/// Whether the folder holds anything a user (or an earlier version) left: any entry but
/// `.DS_Store` and the question of `folder_guard.rs`. A folder that can't be read counts as used (never ask by mistake).
fn has_entries(dir: &Path, ignore: &[&str]) -> bool {
    match std::fs::read_dir(dir) {
        Ok(rd) => rd.flatten().any(|e| {
            let name = e.file_name();
            let name = name.to_string_lossy();
            name != ".DS_Store" && name != crate::folder_guard::FILE && !ignore.contains(&name.as_ref())
        }),
        Err(e) => e.kind() != std::io::ErrorKind::NotFound,
    }
}

/// Whether `connections.json` lists at least one connection (unreadable or damaged: yes).
fn has_connections(config_dir: &Path) -> bool {
    let path = config_dir.join("connections.json");
    match crate::platform::read_file(&path) {
        Ok(bytes) => match serde_json::from_slice::<serde_json::Value>(&bytes) {
            Ok(v) => v
                .get("connections")
                .and_then(|c| c.as_array())
                .is_none_or(|a| !a.is_empty()),
            Err(_) => true,
        },
        Err(e) => e.kind() != std::io::ErrorKind::NotFound,
    }
}

/// Reads `novice.json`: `Ok(None)` when missing; `Err` when it can't be read or parsed (a
/// later version's or damaged file is left alone).
fn read_file(path: &Path) -> Result<Option<NoviceFile>, ()> {
    match std::fs::metadata(path) {
        Ok(m) if m.len() > MAX_FILE_BYTES => return Err(()),
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(()),
    }
    let bytes = crate::platform::read_file(path).map_err(|_| ())?;
    serde_json::from_slice::<NoviceFile>(&bytes).map(Some).map_err(|_| ())
}

/// Decides the mode at launch, before anything creates files: `config_dir` holds the shared
/// `connections.json`, `data_dir` this build's settings (they are the same folder in release).
/// Writes `novice.json` for an upgrade (never asked again) and for a fresh install (pending
/// until answered); returns the file as now.
pub fn detect(config_dir: &Path, data_dir: &Path) -> NoviceFile {
    let path = data_dir.join(FILE_NAME);
    match read_file(&path) {
        Ok(Some(f)) => return f,
        // Damaged or a later version's: full mode, file left as it is.
        Err(()) => return NoviceFile::default(),
        Ok(None) => {}
    }
    // In release the two folders are one: an empty `connections.json` there isn't use.
    let ignore: &[&str] = if config_dir == data_dir { &["connections.json"] } else { &[] };
    let fresh = !has_connections(config_dir) && !has_entries(data_dir, ignore);
    let file = NoviceFile {
        decided_by: if fresh { DecidedBy::Pending } else { DecidedBy::Upgrade },
        ..NoviceFile::default()
    };
    let _ = write_file(&path, &file);
    file
}

fn write_file(path: &Path, file: &NoviceFile) -> DbResult<()> {
    let bytes = serde_json::to_vec_pretty(file)?;
    crate::notes::store::write_atomic(path, &bytes)?;
    crate::platform::keep_private(path);
    Ok(())
}

/// The store the commands use.
pub struct Novice {
    path: PathBuf,
    current: Mutex<NoviceFile>,
    /// The file couldn't be read at start, or a later version wrote it (`version` above this
    /// one's, like `display.json`): kept as it is, changes stay in memory for this run. Writing
    /// it back as version 1 would drop what the later version added.
    read_only: bool,
}

impl Novice {
    pub fn new(data_dir: &Path, start: NoviceFile) -> Self {
        let path = data_dir.join(FILE_NAME);
        let read_only = match read_file(&path) {
            Ok(Some(f)) => f.version > FILE_VERSION,
            Ok(None) => false,
            Err(()) => true,
        };
        SIMPLE.store(start.mode.simple(), Ordering::SeqCst);
        Self { path, current: Mutex::new(start), read_only }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, NoviceFile> {
        self.current.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn get(&self) -> NoviceFile {
        self.lock().clone()
    }

    pub fn view(&self) -> NoviceView {
        let f = self.lock();
        NoviceView {
            mode: if f.mode.simple() { UiMode::Simple } else { UiMode::Full },
            ask: f.decided_by == DecidedBy::Pending,
            glossary: f.glossary,
            plain_in_full: f.plain_in_full,
            confirm_summary_in_full: f.confirm_summary_in_full,
            fk_labels: f.fk_labels.clone(),
            plain_values: f.plain_values.clone(),
            sample_conn: f.sample_conn.clone(),
        }
    }

    /// Changes the file under the lock and writes it; nothing changes when the write fails.
    pub fn update(&self, f: impl FnOnce(&mut NoviceFile)) -> DbResult<NoviceView> {
        {
            let mut cur = self.lock();
            let mut next = cur.clone();
            f(&mut next);
            next.version = FILE_VERSION;
            if !self.read_only {
                write_file(&self.path, &next)?;
            }
            SIMPLE.store(next.mode.simple(), Ordering::SeqCst);
            *cur = next;
        }
        Ok(self.view())
    }

    /// A deleted connection's switches (and the sample mark) go with it.
    pub fn remove_connection(&self, conn_id: &str) {
        let has = {
            let f = self.lock();
            f.fk_labels.contains_key(conn_id) || f.plain_values.contains_key(conn_id) || f.sample_conn.as_deref() == Some(conn_id)
        };
        if has {
            let _ = self.update(|f| {
                f.fk_labels.remove(conn_id);
                f.plain_values.remove(conn_id);
                if f.sample_conn.as_deref() == Some(conn_id) {
                    f.sample_conn = None;
                }
            });
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]
    use super::*;

    fn tmp() -> PathBuf {
        let d = std::env::temp_dir().join(format!("n115_novice_{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn fresh_install_is_asked_until_answered() {
        let root = tmp();
        let (cfg, data) = (root.join("cfg"), root.join("cfg.dev"));
        let f = detect(&cfg, &data);
        assert_eq!(f.decided_by, DecidedBy::Pending);
        let n = Novice::new(&data, f);
        assert!(n.view().ask);
        // Launched again before answering (the store files now exist): still asked.
        std::fs::write(data.join("history.sqlite"), b"x").unwrap();
        assert_eq!(detect(&cfg, &data).decided_by, DecidedBy::Pending);
        n.update(|f| {
            f.mode = UiMode::Simple;
            f.decided_by = DecidedBy::Asked;
        })
        .unwrap();
        let again = detect(&cfg, &data);
        assert_eq!((again.mode, again.decided_by), (UiMode::Simple, DecidedBy::Asked));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn earlier_data_means_full_mode_never_asked() {
        // Each of these alone: an upgrade.
        for (file, in_cfg) in [
            ("connections.json", true),
            ("settings.json", false),
            ("history.sqlite", false),
            ("favorites.json", false),
            ("notes", false),
        ] {
            let root = tmp();
            let (cfg, data) = (root.join("cfg"), root.join("cfg.dev"));
            std::fs::create_dir_all(&cfg).unwrap();
            std::fs::create_dir_all(&data).unwrap();
            let dir = if in_cfg { &cfg } else { &data };
            if file == "connections.json" {
                std::fs::write(dir.join(file), br#"{"connections":[{"id":"a","name":"x","kind":"sqlite"}]}"#).unwrap();
            } else if file == "notes" {
                std::fs::create_dir_all(dir.join(file)).unwrap();
            } else {
                std::fs::write(dir.join(file), b"{}").unwrap();
            }
            let f = detect(&cfg, &data);
            assert_eq!((f.mode, f.decided_by), (UiMode::Full, DecidedBy::Upgrade), "{file}");
            assert!(!Novice::new(&data, f).view().ask, "{file}");
            // Written, so the next launch reads it.
            assert_eq!(read_file(&data.join(FILE_NAME)).unwrap().unwrap().decided_by, DecidedBy::Upgrade);
            std::fs::remove_dir_all(root).unwrap();
        }
    }

    #[test]
    fn release_folder_with_empty_connections_is_fresh() {
        let root = tmp();
        std::fs::write(root.join("connections.json"), br#"{"connections":[]}"#).unwrap();
        assert_eq!(detect(&root, &root).decided_by, DecidedBy::Pending);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn damaged_or_later_file_is_left_alone() {
        let root = tmp();
        let path = root.join(FILE_NAME);
        std::fs::write(&path, b"{not json").unwrap();
        let f = detect(&root, &root);
        assert_eq!(f.mode, UiMode::Full);
        let n = Novice::new(&root, f);
        n.update(|f| f.mode = UiMode::Simple).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"{not json");
        // A later version's mode name reads as full.
        std::fs::write(&path, br#"{"version":2,"mode":"guided","decidedBy":"wizard"}"#).unwrap();
        let f = detect(&root, &root);
        assert_eq!(Novice::new(&root, f).view().mode, UiMode::Full);
        std::fs::remove_dir_all(root).unwrap();
    }

    /// A file from a later version is read, never rewritten.
    #[test]
    fn later_version_is_read_not_written() {
        let root = tmp();
        let path = root.join(FILE_NAME);
        let later = br#"{"version":2,"mode":"simple","decidedBy":"asked","glossary":false,"fkLabels":{"c1":true},"addedIn116":{"x":1}}"#;
        std::fs::write(&path, later).unwrap();
        let f = detect(&root, &root);
        assert_eq!((f.mode, f.glossary), (UiMode::Simple, false), "what it can read is used");
        let n = Novice::new(&root, f);
        assert_eq!(n.view().mode, UiMode::Simple);
        n.update(|f| {
            f.mode = UiMode::Full;
            f.fk_labels.insert("c2".into(), false);
        })
        .unwrap();
        assert_eq!(n.view().mode, UiMode::Full, "the change holds for this run");
        n.remove_connection("c1");
        assert_eq!(std::fs::read(&path).unwrap(), later.to_vec(), "the later version's file is untouched");
        // The same version is written as usual.
        std::fs::write(&path, br#"{"version":1,"mode":"simple","decidedBy":"asked"}"#).unwrap();
        let n = Novice::new(&root, detect(&root, &root));
        n.update(|f| f.mode = UiMode::Full).unwrap();
        assert_eq!(read_file(&path).unwrap().unwrap().mode, UiMode::Full);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn deleting_a_connection_drops_its_switch() {
        let root = tmp();
        let n = Novice::new(&root, NoviceFile::default());
        n.update(|f| {
            f.fk_labels.insert("c1".into(), true);
            f.fk_labels.insert("c2".into(), false);
            f.plain_values.insert("c1".into(), true);
            f.plain_values.insert("c3".into(), false);
            f.sample_conn = Some("c1".into());
        })
        .unwrap();
        n.remove_connection("c1");
        let f = read_file(&root.join(FILE_NAME)).unwrap().unwrap();
        assert_eq!(f.fk_labels.keys().collect::<Vec<_>>(), vec!["c2"]);
        assert_eq!(f.plain_values.keys().collect::<Vec<_>>(), vec!["c3"]);
        assert_eq!(f.sample_conn, None);
        // Only a plain-values switch: still dropped.
        n.remove_connection("c3");
        assert!(read_file(&root.join(FILE_NAME)).unwrap().unwrap().plain_values.is_empty());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn full_mode_defaults_are_off() {
        // Names: simple mode on except production; full mode off (also production).
        assert!(fk_labels_default(true, false));
        assert!(!fk_labels_default(true, true));
        assert!(!fk_labels_default(false, false));
        assert!(!fk_labels_default(false, true));
        // A file without the plain-values switches (written before they existed) reads as
        // "the default" for every connection, and the switches are written per connection.
        let root = tmp();
        let path = root.join(FILE_NAME);
        std::fs::write(&path, br#"{"version":1,"mode":"full","decidedBy":"upgrade","fkLabels":{"c1":true}}"#).unwrap();
        let n = Novice::new(&root, detect(&root, &root));
        assert!(n.view().plain_values.is_empty());
        n.update(|f| {
            f.plain_values.insert("c1".into(), true);
        })
        .unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("\"plainValues\""), "{text}");
        assert_eq!(read_file(&path).unwrap().unwrap().plain_values.get("c1"), Some(&true));
        std::fs::remove_dir_all(root).unwrap();
    }
}
