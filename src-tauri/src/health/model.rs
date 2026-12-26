//! What a health check finds, and the per-connection file it is kept in
//! (`health/<connection id>.json` in the data directory).
//!
//! Only codes, names and numbers are stored: the UI translates them. Never a sampled value,
//! a password, a key or an address. Unknown fields, levels and check codes written by a later
//! version are ignored when read (`#[serde(default)]`, `other` variants), so 1.13.0 files stay
//! readable as checks are added.

#![deny(clippy::indexing_slicing, clippy::string_slice, clippy::unwrap_used, clippy::expect_used)]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

use crate::drivers::DbKind;
use crate::error::{DbError, DbResult};

pub const FILE_VERSION: u32 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, PartialOrd, Ord)]
#[serde(rename_all = "camelCase")]
pub enum Level {
    Danger,
    Warn,
    /// Written by a later version with a level this one doesn't know.
    #[serde(other)]
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Status {
    /// Looked at and nothing found.
    Ok,
    /// Looked at, see the findings with this check code.
    Findings,
    /// Could not look: see `reason`. Never shown as OK.
    NotChecked,
    #[serde(other)]
    Other,
}

/// Why a check could not be done.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Reason {
    NoPermission,
    Timeout,
    Locked,
    UnsupportedVersion,
    DisabledCommand,
    /// The server feature the check reads is switched off (MySQL performance_schema).
    FeatureOff,
    Stopped,
    OverallTimeout,
    ProjectMissing,
    Unreadable,
    Connection,
    Error,
    #[serde(other)]
    Other,
}

/// Where a finding is: every field optional, names only.
#[derive(Debug, Clone, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Target {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub database: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub schema: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub table: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub column: Option<String>,
    /// Policy, view, function (with its argument types), index, constraint…
    #[serde(skip_serializing_if = "Option::is_none")]
    pub object: Option<String>,
    /// A server setting (`protected-mode`, `pg_hba.conf`) or an account (`app@%`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub setting: Option<String>,
    /// A project file, relative to the project folder.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line: Option<u32>,
}

/// One problem found.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Finding {
    pub check: String,
    pub level: Level,
    #[serde(default)]
    pub target: Target,
    /// The evidence as names and numbers (`privileges: ["SELECT"]`, `sampled: 200`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub facts: BTreeMap<String, serde_json::Value>,
}

impl Finding {
    pub fn new(check: &str, level: Level, target: Target) -> Self {
        Self { check: check.to_owned(), level, target, facts: BTreeMap::new() }
    }

    pub fn fact(mut self, key: &str, v: impl Into<serde_json::Value>) -> Self {
        self.facts.insert(key.to_owned(), v.into());
        self
    }

    /// The same problem in another run: check and target (not the facts).
    pub fn key(&self) -> (String, Target) {
        (self.check.clone(), self.target.clone())
    }
}

/// The outcome of one check.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CheckResult {
    pub check: String,
    pub status: Status,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<Reason>,
    /// What could not be read (`pg_hba_file_rules`, `CONFIG GET`), or a short server message
    /// with quoted parts removed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// How much was looked at, and of how much (tables, columns, files).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checked: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total: Option<u64>,
    /// Findings left out over the per-check limit.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub more: u64,
    /// Codes saying why the result is what it is (`local_dev`, `default_schemas`, `partial`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
    /// Numbers behind the result (`tooBig: 3`, `failed: 2`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub facts: BTreeMap<String, serde_json::Value>,
    /// Places this run could not look at (a table that was locked, a column that couldn't be
    /// sampled): a finding from last time there is not "fixed". With the `partial` note and no
    /// list (or the `unseenMore` note), nothing of this check counts as fixed. Added in 1.13.0
    /// before its release; older files don't have it and read as empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unseen: Vec<Target>,
}

fn is_zero(n: &u64) -> bool {
    *n == 0
}

impl CheckResult {
    pub fn ok(check: &str) -> Self {
        Self { check: check.to_owned(), status: Status::Ok, reason: None, detail: None, checked: None, total: None, more: 0, notes: Vec::new(), facts: BTreeMap::new(), unseen: Vec::new() }
    }

    pub fn not_checked(check: &str, reason: Reason, detail: Option<String>) -> Self {
        Self { status: Status::NotChecked, reason: Some(reason), detail, ..Self::ok(check) }
    }

    pub fn counted(mut self, checked: u64, total: Option<u64>) -> Self {
        self.checked = Some(checked);
        self.total = total;
        self
    }

    pub fn note(mut self, code: &str) -> Self {
        self.notes.push(code.to_owned());
        self
    }

    pub fn fact(mut self, key: &str, v: impl Into<serde_json::Value>) -> Self {
        self.facts.insert(key.to_owned(), v.into());
        self
    }
}

/// Findings per check at most; the rest are counted in `more`.
pub const MAX_FINDINGS: usize = 200;

/// One health check of a connection.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Run {
    pub at: i64,
    pub duration_ms: u64,
    /// False when stopped or cut short by the overall limit.
    pub complete: bool,
    pub app_version: String,
    pub kind: Option<DbKind>,
    pub database: Option<String>,
    pub checks: Vec<CheckResult>,
    pub findings: Vec<Finding>,
    /// Migration tools seen in the linked project (`supabase`, `prisma`, `drizzle`…).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub migrations: Vec<String>,
    /// The connection was created from a project folder (its relative source, e.g.
    /// `.env.production:DATABASE_URL`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_source: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub server_version: Option<String>,
    /// PostgreSQL `server_version_num` (which fixes apply).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version_num: Option<i64>,
    /// Where it was checked (`None`: not known, as in the results of older versions). What is done
    /// about a finding names it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub place: Option<crate::place::Place>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Ignored {
    pub check: String,
    #[serde(default)]
    pub target: Target,
    #[serde(default)]
    pub at: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct HealthFile {
    pub version: u32,
    /// The latest run (may be incomplete).
    pub last: Option<Run>,
    /// The latest complete run before `last` (or `last`'s predecessor when `last` is
    /// complete): what "new" and "fixed" are measured against.
    pub previous: Option<Run>,
    pub ignored: Vec<Ignored>,
}

impl HealthFile {
    /// Records a finished run: a complete run pushes the last complete one to `previous`; an
    /// incomplete one only replaces `last` (keeping the comparison base).
    pub fn record(&mut self, run: Run) {
        let base = match self.last.take() {
            Some(l) if l.complete => Some(l),
            _ => self.previous.take(),
        };
        self.previous = base;
        self.last = Some(run);
    }

    /// The run new findings are measured against.
    pub fn base(&self) -> Option<&Run> {
        self.previous.as_ref()
    }

    pub fn is_ignored(&self, f: &Finding) -> bool {
        self.ignored.iter().any(|i| i.check == f.check && i.target == f.target)
    }
}

/// The health files, one per connection, written atomically.
pub struct HealthStore {
    dir: PathBuf,
    lock: Mutex<()>,
}

/// Larger files are not read (a real one is a few hundred KB at most).
const MAX_FILE_BYTES: u64 = 8 * 1024 * 1024;

impl HealthStore {
    pub fn new(data_dir: &Path) -> Self {
        Self { dir: data_dir.join("health"), lock: Mutex::new(()) }
    }

    fn path(&self, conn_id: &str) -> DbResult<PathBuf> {
        if conn_id.is_empty()
            || conn_id.len() > 128
            || !conn_id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        {
            return Err(DbError::config(trs!(HEALTH_BAD_CONNECTION_ID)));
        }
        Ok(self.dir.join(format!("{conn_id}.json")))
    }

    pub fn load(&self, conn_id: &str) -> DbResult<HealthFile> {
        let _g = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        self.load_locked(conn_id)
    }

    fn load_locked(&self, conn_id: &str) -> DbResult<HealthFile> {
        let path = self.path(conn_id)?;
        let Ok(meta) = std::fs::metadata(&path) else {
            return Ok(HealthFile::default());
        };
        if meta.len() > MAX_FILE_BYTES {
            let _ = crate::platform::replace_file(&path, path.with_extension("json.bak"));
            return Ok(HealthFile::default());
        }
        let bytes = crate::platform::read_file(&path).map_err(|e| DbError::internal(e.to_string()))?;
        match serde_json::from_slice::<HealthFile>(&bytes) {
            Ok(f) => Ok(f),
            Err(_) => {
                // A later version may have changed a field this one can't read: leave its file
                // alone (no previous result here) so going back and forth loses nothing. Only a
                // file of this version or older that doesn't parse is broken and set aside.
                if file_version(&bytes).is_some_and(|v| v > u64::from(FILE_VERSION)) {
                    return Ok(HealthFile { version: u32::MAX, ..HealthFile::default() });
                }
                let _ = crate::platform::replace_file(&path, path.with_extension("json.bak"));
                Ok(HealthFile::default())
            }
        }
    }

    /// Reads, changes and writes the file under one lock. A file written by a newer version
    /// is left alone (the change is refused).
    pub fn update<T>(&self, conn_id: &str, f: impl FnOnce(&mut HealthFile) -> T) -> DbResult<T> {
        let _g = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let mut file = self.load_locked(conn_id)?;
        if file.version > FILE_VERSION {
            return Err(DbError::config(trs!(HEALTH_FILE_FROM_NEWER_VERSION)));
        }
        let out = f(&mut file);
        file.version = FILE_VERSION;
        let path = self.path(conn_id)?;
        std::fs::create_dir_all(&self.dir).map_err(|e| DbError::internal(e.to_string()))?;
        let bytes = serde_json::to_vec_pretty(&file).map_err(|e| DbError::internal(e.to_string()))?;
        let tmp = path.with_extension(format!("json.tmp{}", std::process::id()));
        write_private(&tmp, &bytes)?;
        crate::platform::replace_file(&tmp, &path).map_err(|e| {
            let _ = std::fs::remove_file(&tmp);
            DbError::internal(e.to_string())
        })?;
        Ok(out)
    }

    pub fn remove(&self, conn_id: &str) {
        let _g = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        if let Ok(p) = self.path(conn_id) {
            let _ = std::fs::remove_file(p);
        }
    }
}

/// The `version` of a results file that doesn't parse as a whole.
fn file_version(bytes: &[u8]) -> Option<u64> {
    #[derive(Deserialize)]
    struct V {
        version: Option<u64>,
    }
    serde_json::from_slice::<V>(bytes).ok()?.version
}

fn write_private(path: &Path, bytes: &[u8]) -> DbResult<()> {
    use std::io::Write;
    let mut f = crate::platform::rewrite_private(path).map_err(|e| DbError::internal(e.to_string()))?;
    f.write_all(bytes).and_then(|_| f.sync_all()).map_err(|e| DbError::internal(e.to_string()))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    fn run(complete: bool, checks: &[&str]) -> Run {
        Run {
            at: 1,
            complete,
            findings: checks.iter().map(|c| Finding::new(c, Level::Warn, Target { table: Some("t".into()), ..Default::default() })).collect(),
            ..Default::default()
        }
    }

    #[test]
    fn record_keeps_the_last_complete_run_as_base() {
        let mut f = HealthFile::default();
        f.record(run(true, &["a"]));
        assert!(f.base().is_none());
        f.record(run(true, &["b"]));
        assert_eq!(f.base().unwrap().findings[0].check, "a");
        f.record(run(false, &["c"]));
        assert_eq!(f.base().unwrap().findings[0].check, "b");
        assert_eq!(f.last.as_ref().unwrap().findings[0].check, "c");
        f.record(run(true, &["d"]));
        assert_eq!(f.base().unwrap().findings[0].check, "b", "an incomplete run never becomes the base");
    }

    #[test]
    fn unknown_values_from_a_later_version_are_ignored() {
        let json = r#"{"version":1,"last":{"at":5,"complete":true,"futureField":1,
            "checks":[{"check":"x","status":"somethingNew","reason":"brand_new"}],
            "findings":[{"check":"y","level":"critical","target":{"table":"t","newKey":1},"facts":{"n":1}}]},
            "ignored":[{"check":"y","target":{"table":"t"}}]}"#;
        let f: HealthFile = serde_json::from_str(json).unwrap();
        let last = f.last.as_ref().unwrap();
        assert_eq!(last.checks[0].status, Status::Other);
        assert_eq!(last.checks[0].reason, Some(Reason::Other));
        assert_eq!(last.findings[0].level, Level::Other);
        assert!(f.is_ignored(&last.findings[0]));
    }

    #[test]
    fn store_round_trip_and_newer_files_are_left_alone() {
        let dir = std::env::temp_dir().join(format!("n113_health_store_{}", uuid::Uuid::new_v4()));
        let s = HealthStore::new(&dir);
        s.update("c1", |f| f.record(run(true, &["a"]))).unwrap();
        let back = s.load("c1").unwrap();
        assert_eq!(back.version, FILE_VERSION);
        assert_eq!(back.last.unwrap().findings[0].check, "a");
        assert!(crate::platform::is_private_file(&dir.join("health/c1.json")));
        std::fs::write(dir.join("health/c2.json"), r#"{"version":9,"ignored":[]}"#).unwrap();
        assert!(s.update("c2", |_| ()).is_err());
        assert!(s.load("../x").is_err());
        std::fs::write(dir.join("health/c3.json"), "not json").unwrap();
        assert!(s.load("c3").unwrap().last.is_none());
        assert!(dir.join("health/c3.json.bak").exists());
        // A later version's file that this one can't parse is left as it is,
        // read as "no previous result", and not written to.
        let newer = r#"{"version":2,"last":{"at":"a string later","checks":{"changed":"shape"}},"ignored":[]}"#;
        std::fs::write(dir.join("health/c4.json"), newer).unwrap();
        assert!(s.load("c4").unwrap().last.is_none());
        assert!(!dir.join("health/c4.json.bak").exists());
        assert!(s.update("c4", |f| f.ignored.clear()).is_err());
        assert_eq!(std::fs::read_to_string(dir.join("health/c4.json")).unwrap(), newer);
        // Same broken content with this version's number is set aside.
        std::fs::write(dir.join("health/c5.json"), r#"{"version":1,"last":{"at":"x"}}"#).unwrap();
        assert!(s.load("c5").unwrap().last.is_none());
        assert!(dir.join("health/c5.json.bak").exists());
        s.remove("c1");
        assert!(!dir.join("health/c1.json").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
