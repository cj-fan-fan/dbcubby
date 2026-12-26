//! App settings (`settings.json` in the app's data directory; release and development builds
//! keep separate files). Missing or damaged files give the defaults.

use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use serde::{Deserialize, Serialize};

use crate::error::DbResult;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct AppSettings {
    /// Query history keeps at most this many entries; 0 = no limit.
    pub history_max_entries: u32,
    /// …and entries of at most this many days; 0 = no limit.
    pub history_max_days: u32,
    /// Table editing: show the statements before every save. Production connections
    /// always do.
    pub preview_before_save: bool,
    /// Save a structure snapshot of the database before a structure sync or a designer save
    /// (the last 20 per database are kept).
    pub auto_snapshot: bool,
    /// Ask before statements that touch a whole table or drop an object on every connection,
    /// not only production ones.
    pub confirm_dangerous_all: bool,
    /// Fill in `:name` / `?` / `$1` placeholders in a panel before running.
    pub placeholders: bool,
    /// Scheduled tasks (1.6.0): runs missed while the app was closed or the Mac asleep.
    pub schedule_missed: crate::schedule::engine::MissedPolicy,
    /// Scheduled tasks: a macOS notification when a run fails.
    pub schedule_notify: bool,
    /// AI agents through MCP (1.7.0).
    pub agent: AgentSettings,
    /// UI language (1.10.0): follow macOS (default), Chinese or English.
    pub language: crate::i18n::LangPref,
    /// Safety net (1.12.0): size limits. 1.11.0 ignores the field.
    pub backup: BackupSettings,
}

/// Backups (1.12.0): limits of the backups directory and of one backup.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct BackupSettings {
    /// All backups together, MB (default 2 GB).
    pub max_total_mb: u32,
    /// Data backed up before one change, MB: above it the user chooses.
    pub max_before_mb: u32,
    /// A snapshot with data, MB: bigger databases get structure only.
    pub max_snapshot_mb: u32,
    /// The one-time question about snapshots for connections made before 1.12.0 was answered.
    pub intro_seen: bool,
}

impl Default for BackupSettings {
    fn default() -> Self {
        Self {
            max_total_mb: 2048,
            max_before_mb: 200,
            max_snapshot_mb: 200,
            intro_seen: false,
        }
    }
}

impl BackupSettings {
    pub fn clamped(mut self) -> Self {
        self.max_total_mb = self.max_total_mb.clamp(100, 1024 * 1024);
        self.max_before_mb = self.max_before_mb.clamp(1, 100 * 1024);
        self.max_snapshot_mb = self.max_snapshot_mb.clamp(1, 100 * 1024);
        self
    }
}

/// AI agents (1.7.0): the master switch and the limits of every agent call.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct AgentSettings {
    /// The master switch. Off: the app does not listen for agents at all.
    pub enabled: bool,
    /// The owner has read what switching on means (shown the first time).
    pub intro_seen: bool,
    /// Rows an agent gets per result (1–5000).
    pub max_rows: u32,
    /// Size of a result in KB (16–4096).
    pub max_kb: u32,
    /// Statement timeout in seconds (1–600).
    pub timeout_secs: u32,
}

impl Default for AgentSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            intro_seen: false,
            max_rows: 200,
            max_kb: 256,
            timeout_secs: 30,
        }
    }
}

impl AgentSettings {
    /// Limits brought into range.
    pub fn clamped(mut self) -> Self {
        self.max_rows = self.max_rows.clamp(1, 5000);
        self.max_kb = self.max_kb.clamp(16, 4096);
        self.timeout_secs = self.timeout_secs.clamp(1, 600);
        self
    }
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            history_max_entries: 10_000,
            history_max_days: 90,
            preview_before_save: false,
            auto_snapshot: true,
            confirm_dangerous_all: false,
            placeholders: true,
            schedule_missed: Default::default(),
            schedule_notify: true,
            agent: AgentSettings::default(),
            language: Default::default(),
            backup: BackupSettings::default(),
        }
    }
}

#[derive(Clone)]
pub struct Settings {
    path: PathBuf,
    current: Arc<RwLock<AppSettings>>,
}

impl Settings {
    pub fn load(dir: &Path) -> Self {
        let path = dir.join("settings.json");
        let current = crate::platform::read_file(&path)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        Self {
            path,
            current: Arc::new(RwLock::new(current)),
        }
    }

    /// The data directory the settings live in.
    pub fn dir(&self) -> PathBuf {
        self.path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_default()
    }

    pub fn get(&self) -> AppSettings {
        *self.current.read().unwrap_or_else(|e| e.into_inner())
    }

    pub fn set(&self, mut s: AppSettings) -> DbResult<()> {
        s.agent = s.agent.clamped();
        s.backup = s.backup.clamped();
        if let Some(dir) = self.path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let tmp = self.path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(&s)?)?;
        crate::platform::replace_file(&tmp, &self.path)?;
        *self.current.write().unwrap_or_else(|e| e.into_inner()) = s;
        Ok(())
    }
}
