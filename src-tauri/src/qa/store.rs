//! The files 问答 keeps in the data directory, all 0600 JSON with a `version`:
//!
//! - `qa/settings.json` — [`QaSettings`]: limits and, per connection, auto-run / 「让 AI 看结果」
//!   / 「用样本数据」;
//! - `qa/history/<connection id>.json` — [`HistoryFile`]: the questions asked (never result
//!   values), newest first, at most [`HISTORY_MAX`];
//! - `notes/<connection id>.overview.json` — [`OverviewFile`]: 「这个库是做什么的」 the owner
//!   saved, per database.
//!
//! New files, so 1.13.0 neither reads nor rewrites them (going back loses nothing). Unknown
//! fields from a later version are ignored when read; a later version's file this one can't
//! parse is left alone and not written to.

#![deny(clippy::indexing_slicing, clippy::unwrap_used, clippy::expect_used)]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::error::{DbError, DbResult};

pub const FILE_VERSION: u32 = 1;
/// Questions kept per connection.
pub const HISTORY_MAX: usize = 200;
/// Larger files are not read.
const MAX_FILE_BYTES: u64 = 8 * 1024 * 1024;

/// Per connection.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ConnQa {
    /// Run read queries without asking while the connection is not production; `None`: on.
    /// Never applies on production (see `auto_run_prod`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auto_run: Option<bool>,
    /// Run read queries without asking on production: only `Some(true)` when the owner turned
    /// it on while the connection was production, after the risk was explained; cleared when
    /// the connection stops being production. `None`: off.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auto_run_prod: Option<bool>,
    /// 「让 AI 看结果来总结」: the first rows (never sensitive columns) go to the AI.
    pub ai_sees_results: bool,
    /// 「这个库是做什么的」 may use a few rows of non-sensitive columns.
    pub overview_samples: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct QaSettings {
    pub version: u32,
    /// Statement time limit (1–120 s).
    pub timeout_secs: u32,
    /// Rows shown (10–10,000).
    pub max_rows: u32,
    /// PostgreSQL total cost / MySQL query cost above which a query isn't run on its own.
    pub max_cost: f64,
    /// Estimated rows read above which a query isn't run on its own.
    pub max_est_rows: f64,
    pub connections: BTreeMap<String, ConnQa>,
}

impl Default for QaSettings {
    fn default() -> Self {
        Self {
            version: FILE_VERSION,
            timeout_secs: 10,
            max_rows: 1000,
            max_cost: 1_000_000.0,
            max_est_rows: 10_000_000.0,
            connections: BTreeMap::new(),
        }
    }
}

impl QaSettings {
    pub fn clamped(mut self) -> Self {
        self.timeout_secs = self.timeout_secs.clamp(1, 120);
        self.max_rows = self.max_rows.clamp(10, 10_000);
        if !self.max_cost.is_finite() || self.max_cost < 1.0 {
            self.max_cost = 1_000_000.0;
        }
        if !self.max_est_rows.is_finite() || self.max_est_rows < 1.0 {
            self.max_est_rows = 10_000_000.0;
        }
        self
    }

    pub fn conn(&self, id: &str) -> ConnQa {
        self.connections.get(id).cloned().unwrap_or_default()
    }
}

/// One item of 「我是这样理解的」.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Assumption {
    pub text: String,
    /// The owner rewrote it.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub edited: bool,
}

/// One question asked. Only structured values and the owner's / AI's own words: never a
/// result value, never a filled-in sentence.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct HistoryEntry {
    pub id: String,
    /// ms since the epoch.
    pub at: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub database: Option<String>,
    pub question: String,
    pub assumptions: Vec<Assumption>,
    pub sql: String,
    /// The owner changed the SQL by hand.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub edited_sql: bool,
    /// The sentence template (with `{…}` placeholders), filled in again when shown.
    pub summary: String,
    pub empty_summary: String,
    /// single / list / trend / table.
    pub shape: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub chart: Option<serde_json::Value>,
    /// The question this one follows up.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent: Option<String>,
    /// ok / empty / timeout / slow / refused / write / error / cancelled / notRun / none.
    pub outcome: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rows: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ai_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub query_ms: Option<u64>,
    /// UI language when asked (zh / en).
    pub lang: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct HistoryFile {
    pub version: u32,
    pub entries: Vec<HistoryEntry>,
}

impl Default for HistoryFile {
    fn default() -> Self {
        Self { version: FILE_VERSION, entries: Vec::new() }
    }
}

impl HistoryFile {
    /// Adds or replaces (same id) an entry at the top, keeping at most [`HISTORY_MAX`].
    pub fn put(&mut self, e: HistoryEntry) {
        self.entries.retain(|x| x.id != e.id);
        self.entries.insert(0, e);
        self.entries.truncate(HISTORY_MAX);
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SavedOverview {
    /// Markdown.
    pub text: String,
    pub saved_at: i64,
    /// The owner changed the AI's text before saving.
    pub edited: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct OverviewFile {
    pub version: u32,
    pub databases: BTreeMap<String, SavedOverview>,
}

impl Default for OverviewFile {
    fn default() -> Self {
        Self { version: FILE_VERSION, databases: BTreeMap::new() }
    }
}

trait Versioned {
    fn version(&self) -> u32;
    fn set_version(&mut self);
}

impl Versioned for QaSettings {
    fn version(&self) -> u32 {
        self.version
    }
    fn set_version(&mut self) {
        self.version = FILE_VERSION;
    }
}
impl Versioned for HistoryFile {
    fn version(&self) -> u32 {
        self.version
    }
    fn set_version(&mut self) {
        self.version = FILE_VERSION;
    }
}
impl Versioned for OverviewFile {
    fn version(&self) -> u32 {
        self.version
    }
    fn set_version(&mut self) {
        self.version = FILE_VERSION;
    }
}

/// A connection id fit for a file name.
fn safe_id(id: &str) -> DbResult<&str> {
    if id.is_empty() || id.len() > 128 || !id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
        return Err(DbError::config(trs!(HEALTH_BAD_CONNECTION_ID)));
    }
    Ok(id)
}

fn file_version(bytes: &[u8]) -> Option<u64> {
    #[derive(Deserialize)]
    struct V {
        version: Option<u64>,
    }
    serde_json::from_slice::<V>(bytes).ok()?.version
}

/// Reads `path`: missing → default; too big or broken (of this version) → set aside as
/// `.bak` and default; a later version's file that doesn't parse → default with version
/// `u32::MAX` (so it isn't written over).
fn read<T: DeserializeOwned + Default + Versioned>(path: &Path) -> T {
    let Ok(meta) = std::fs::metadata(path) else { return T::default() };
    if meta.len() > MAX_FILE_BYTES {
        let _ = crate::platform::replace_file(path, path.with_extension("json.bak"));
        return T::default();
    }
    let Ok(bytes) = crate::platform::read_file(path) else { return T::default() };
    match serde_json::from_slice::<T>(&bytes) {
        Ok(f) => f,
        Err(_) => {
            if file_version(&bytes).is_some_and(|v| v > u64::from(FILE_VERSION)) {
                let mut f: T = serde_json::from_str("{\"version\":4294967295}").unwrap_or_default();
                if f.version() != u32::MAX {
                    f = T::default();
                }
                return f;
            }
            let _ = crate::platform::replace_file(path, path.with_extension("json.bak"));
            T::default()
        }
    }
}

fn write<T: Serialize + Versioned>(path: &Path, file: &mut T) -> DbResult<()> {
    if file.version() > FILE_VERSION {
        return Err(DbError::config(trs!(QA_FILE_FROM_NEWER_VERSION)));
    }
    file.set_version();
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| DbError::internal(e.to_string()))?;
    }
    let bytes = serde_json::to_vec_pretty(file).map_err(|e| DbError::internal(e.to_string()))?;
    let tmp = path.with_extension(format!("json.tmp{}", std::process::id()));
    write_private(&tmp, &bytes)?;
    crate::platform::replace_file(&tmp, path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        DbError::internal(e.to_string())
    })
}

fn write_private(path: &Path, bytes: &[u8]) -> DbResult<()> {
    use std::io::Write;
    let mut f = crate::platform::rewrite_private(path).map_err(|e| DbError::internal(e.to_string()))?;
    f.write_all(bytes).and_then(|_| f.sync_all()).map_err(|e| DbError::internal(e.to_string()))
}

pub struct QaStore {
    data_dir: PathBuf,
    lock: Mutex<()>,
}

impl QaStore {
    pub fn new(data_dir: &Path) -> Self {
        Self { data_dir: data_dir.to_owned(), lock: Mutex::new(()) }
    }

    fn settings_path(&self) -> PathBuf {
        self.data_dir.join("qa").join("settings.json")
    }

    fn history_path(&self, conn_id: &str) -> DbResult<PathBuf> {
        Ok(self.data_dir.join("qa").join("history").join(format!("{}.json", safe_id(conn_id)?)))
    }

    fn overview_path(&self, conn_id: &str) -> DbResult<PathBuf> {
        Ok(self.data_dir.join("notes").join(format!("{}.overview.json", safe_id(conn_id)?)))
    }

    pub fn settings(&self) -> QaSettings {
        let _g = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        read::<QaSettings>(&self.settings_path()).clamped()
    }

    pub fn update_settings<T>(&self, f: impl FnOnce(&mut QaSettings) -> T) -> DbResult<T> {
        let _g = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let path = self.settings_path();
        let mut s = read::<QaSettings>(&path);
        let out = f(&mut s);
        let mut s = s.clamped();
        write(&path, &mut s)?;
        Ok(out)
    }

    pub fn history(&self, conn_id: &str) -> DbResult<HistoryFile> {
        let _g = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        Ok(read(&self.history_path(conn_id)?))
    }

    /// The connections that have a Q&A history file.
    pub fn history_conn_ids(&self) -> Vec<String> {
        let Ok(rd) = std::fs::read_dir(self.data_dir.join("qa").join("history")) else {
            return Vec::new();
        };
        rd.flatten()
            .filter_map(|e| e.file_name().to_str().and_then(|n| n.strip_suffix(".json")).map(str::to_owned))
            .filter(|id| safe_id(id).is_ok())
            .collect()
    }

    pub fn update_history<T>(&self, conn_id: &str, f: impl FnOnce(&mut HistoryFile) -> T) -> DbResult<T> {
        let _g = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let path = self.history_path(conn_id)?;
        let mut h = read::<HistoryFile>(&path);
        let out = f(&mut h);
        write(&path, &mut h)?;
        Ok(out)
    }

    pub fn overview(&self, conn_id: &str) -> DbResult<OverviewFile> {
        let _g = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        Ok(read(&self.overview_path(conn_id)?))
    }

    pub fn update_overview<T>(&self, conn_id: &str, f: impl FnOnce(&mut OverviewFile) -> T) -> DbResult<T> {
        let _g = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let path = self.overview_path(conn_id)?;
        let mut o = read::<OverviewFile>(&path);
        let out = f(&mut o);
        write(&path, &mut o)?;
        Ok(out)
    }

    /// A connection was deleted: its history, overview and settings go too.
    /// A connection was deleted: its history and settings go; its overview (kept with the
    /// notes) only when `keep_overview` is false.
    pub fn remove_connection(&self, conn_id: &str, keep_overview: bool) {
        if let Ok(p) = self.history_path(conn_id) {
            let _g = self.lock.lock().unwrap_or_else(|e| e.into_inner());
            let _ = std::fs::remove_file(p);
        }
        if let (false, Ok(p)) = (keep_overview, self.overview_path(conn_id)) {
            let _g = self.lock.lock().unwrap_or_else(|e| e.into_inner());
            let _ = std::fs::remove_file(p);
        }
        let _ = self.update_settings(|s| {
            s.connections.remove(conn_id);
        });
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    fn dir() -> PathBuf {
        std::env::temp_dir().join(format!("n114_qa_store_{}", uuid::Uuid::new_v4()))
    }

    #[test]
    fn round_trip_modes_and_limits() {
        let d = dir();
        let s = QaStore::new(&d);
        assert_eq!(s.settings(), QaSettings::default());
        s.update_settings(|x| {
            x.timeout_secs = 999;
            x.connections.insert("c1".into(), ConnQa { auto_run: Some(true), ai_sees_results: true, overview_samples: false, ..Default::default() });
        })
        .unwrap();
        let back = s.settings();
        assert_eq!(back.timeout_secs, 120);
        assert_eq!(back.conn("c1").auto_run, Some(true));
        for i in 0..(HISTORY_MAX + 5) {
            s.update_history("c1", |h| h.put(HistoryEntry { id: format!("q{i}"), question: "x".into(), ..Default::default() })).unwrap();
        }
        let h = s.history("c1").unwrap();
        assert_eq!(h.entries.len(), HISTORY_MAX);
        assert_eq!(h.entries[0].id, format!("q{}", HISTORY_MAX + 4));
        s.update_overview("c1", |o| {
            o.databases.insert("shop".into(), SavedOverview { text: "# x".into(), saved_at: 1, edited: true });
        })
        .unwrap();
        assert_eq!(s.overview("c1").unwrap().databases["shop"].text, "# x");
        for p in ["qa/settings.json", "qa/history/c1.json", "notes/c1.overview.json"] {
            assert!(crate::platform::is_private_file(&d.join(p)), "{p}");
        }
        assert!(s.history("../x").is_err());
        s.remove_connection("c1", false);
        assert!(!d.join("qa/history/c1.json").exists());
        assert!(!d.join("notes/c1.overview.json").exists());
        assert!(s.settings().connections.is_empty());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn older_newer_and_broken_files() {
        let d = dir();
        let s = QaStore::new(&d);
        std::fs::create_dir_all(d.join("qa/history")).unwrap();
        // Missing fields (an older or hand-made file) take defaults; unknown ones are ignored.
        std::fs::write(d.join("qa/settings.json"), r#"{"version":1,"futureThing":[1],"connections":{"c":{"aiSeesResults":true,"later":1}}}"#).unwrap();
        let st = s.settings();
        assert_eq!(st.timeout_secs, 10);
        assert!(st.conn("c").ai_sees_results);
        assert_eq!(st.conn("c").auto_run, None);
        std::fs::write(d.join("qa/history/c.json"), r#"{"version":1,"entries":[{"id":"a","question":"q","newField":{"x":1}}]}"#).unwrap();
        assert_eq!(s.history("c").unwrap().entries[0].question, "q");
        // A later version's file this one can't parse: left alone, not written to.
        let newer = r#"{"version":2,"entries":"changed shape"}"#;
        std::fs::write(d.join("qa/history/n.json"), newer).unwrap();
        assert!(s.history("n").unwrap().entries.is_empty());
        assert!(s.update_history("n", |h| h.entries.clear()).is_err());
        assert_eq!(std::fs::read_to_string(d.join("qa/history/n.json")).unwrap(), newer);
        // Broken file of this version: set aside.
        std::fs::write(d.join("qa/history/b.json"), "not json").unwrap();
        assert!(s.history("b").unwrap().entries.is_empty());
        assert!(d.join("qa/history/b.json.bak").exists());
        let _ = std::fs::remove_dir_all(&d);
    }
}
