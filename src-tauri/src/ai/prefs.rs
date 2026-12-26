//! AI settings (1.9.0): which source writes queries, its model, and per connection what may be
//! sent. Kept in the data directory (`ai/prefs.json`, no secrets); the Claude API key and an
//! optional key for an OpenAI-compatible server are in the password store (`ai#anthropic`,
//! `ai#openai`: the keychain in release builds, the 0600 file in development builds).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::RwLock;

use serde::{Deserialize, Serialize};

use crate::error::{DbError, DbResult};
use crate::store::config::{ConnectionConfig, Environment};

pub const ANTHROPIC_SLOT: &str = "ai#anthropic";
pub const OPENAI_SLOT: &str = "ai#openai";

pub const ANTHROPIC_MODELS: [&str; 3] =
    ["claude-opus-5-5", "claude-sonnet-5-5", "claude-haiku-5-5"];
pub const EFFORTS: [&str; 5] = ["low", "medium", "high", "xhigh", "max"];

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SourceKind {
    /// Nothing set up yet: the first use asks.
    #[default]
    None,
    /// The local `claude` program (`claude -p`), on the owner's Claude subscription.
    ClaudeCode,
    /// The Claude API with an API key.
    Anthropic,
    /// An OpenAI-compatible server, usually a local model (Ollama, LM Studio).
    OpenAi,
}

impl SourceKind {
    pub fn label(self) -> &'static str {
        match self {
            SourceKind::None => trs!(AI_NOT_SET),
            SourceKind::ClaudeCode => trs!(AI_LOCAL_CLAUDE_CODE),
            SourceKind::Anthropic => "Claude API",
            SourceKind::OpenAi => trs!(AI_OPENAI_COMPATIBLE_ENDPOINT),
        }
    }
}

/// What may go to the AI for a connection. Ordered: each level includes the ones before it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SendLevel {
    /// Nothing: AI helpers are off for this connection.
    None,
    /// Structure and notes (tables, columns, keys, the owner's notes, example queries). The
    /// default, and the most a production connection allows.
    #[default]
    Schema,
    /// Also a few sample rows (never of sensitive columns). Not on production connections.
    Samples,
}

impl SendLevel {
    pub fn label(self) -> &'static str {
        match self {
            SendLevel::None => trs!(AI_DONT_SEND),
            SendLevel::Schema => trs!(AI_STRUCTURE_NOTES_ONLY),
            SendLevel::Samples => trs!(AI_MAY_SEND_SAMPLE_DATA),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ConnAi {
    pub send: SendLevel,
    /// Requests for this connection only go to the OpenAI-compatible (local) source.
    pub local_only: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct AiPrefs {
    pub source: SourceKind,
    /// `claude` to run; empty = found automatically.
    pub claude_path: String,
    /// `--model` for Claude Code; empty = its own default.
    pub claude_model: String,
    pub anthropic_model: String,
    /// `output_config.effort` (Claude API) / `--effort` (Claude Code).
    pub effort: String,
    /// Claude API: when the model declines, let the API retry on another model
    /// (`fallbacks: "default"`, beta `server-side-fallback-2026-07-01`).
    pub fallbacks: bool,
    pub openai_base_url: String,
    pub openai_model: String,
    /// How many tables the context carries at most.
    pub max_tables: u32,
    /// "No WHERE / LIMIT on a big table": from this many rows (estimate).
    pub big_table_rows: u64,
    pub connections: HashMap<String, ConnAi>,
}

impl Default for AiPrefs {
    fn default() -> Self {
        Self {
            source: SourceKind::None,
            claude_path: String::new(),
            claude_model: String::new(),
            anthropic_model: ANTHROPIC_MODELS[0].into(),
            effort: "low".into(),
            fallbacks: true,
            openai_base_url: "http://localhost:11434/v1".into(),
            openai_model: String::new(),
            max_tables: 8,
            big_table_rows: 100_000,
            connections: HashMap::new(),
        }
    }
}

impl AiPrefs {
    pub fn validate(&self) -> DbResult<()> {
        if !ANTHROPIC_MODELS.contains(&self.anthropic_model.as_str()) {
            return Err(DbError::config(tr!(
                AI_UNKNOWN_MODEL_ANTHROPIC_MODEL,
                anthropic_model = self.anthropic_model
            )));
        }
        if !EFFORTS.contains(&self.effort.as_str()) {
            return Err(DbError::config(tr!(
                AI_EFFORT_CAN_ONLY_CHOICES,
                choices = EFFORTS.join(" / ")
            )));
        }
        if !(1..=40).contains(&self.max_tables) {
            return Err(DbError::config(trs!(AI_NUMBER_TABLES_SENT_MUST_1_40)));
        }
        if !self.openai_base_url.trim().is_empty() {
            super::http::Url::parse(&self.openai_base_url)?;
        }
        if self
            .claude_model
            .chars()
            .any(|c| !(c.is_ascii_alphanumeric() || "-._[]".contains(c)))
        {
            return Err(DbError::config(trs!(AI_CLAUDE_CODE_MODEL_NAME_CAN)));
        }
        Ok(())
    }
}

/// What a connection really allows: production connections never send samples.
pub fn effective_send(cfg: &ConnectionConfig, c: &ConnAi) -> SendLevel {
    if cfg.environment == Environment::Prod && c.send > SendLevel::Schema {
        SendLevel::Schema
    } else {
        c.send
    }
}

pub fn validate_conn(cfg: &ConnectionConfig, c: &ConnAi) -> DbResult<()> {
    if cfg.environment == Environment::Prod && c.send == SendLevel::Samples {
        return Err(
            DbError::config(trs!(AI_PRODUCTION_CONNECTIONS_ALLOW_MOST_STRUCTURE))
                .with_code("AI_PROD_SAMPLES")
                .with_hint(trs!(AI_PRODUCTION_DATA_ISNT_SENT_AI)),
        );
    }
    Ok(())
}

/// Which source a request for this connection goes to.
pub fn source_for(prefs: &AiPrefs, c: &ConnAi) -> DbResult<SourceKind> {
    if c.local_only {
        if prefs.openai_base_url.trim().is_empty() || prefs.openai_model.trim().is_empty() {
            return Err(DbError::config(trs!(AI_CONNECTION_SET_LOCAL_LAN_MODELS_ONLY))
                .with_code("AI_LOCAL_ONLY")
                .with_hint(trs!(AI_FILL_LOCAL_MODELS_ADDRESS_MODEL)));
        }
        let url = super::http::Url::parse(&prefs.openai_base_url)?;
        if !url.is_local() {
            return Err(
                DbError::config(tr!(AI_CONNECTION_SET_LOCAL_LAN_MODELS, host = url.host))
                    .with_code("AI_LOCAL_ONLY"),
            );
        }
        return Ok(SourceKind::OpenAi);
    }
    if prefs.source == SourceKind::None {
        return Err(DbError::config(trs!(AI_NO_AI_SOURCE_CHOSEN_YET)).with_code("AI_NO_SOURCE"));
    }
    Ok(prefs.source)
}

pub struct PrefsStore {
    path: PathBuf,
    prefs: RwLock<AiPrefs>,
}

impl PrefsStore {
    pub fn load(ai_dir: &Path) -> Self {
        let path = ai_dir.join("prefs.json");
        let prefs = crate::platform::read_file(&path)
            .ok()
            .and_then(|b| serde_json::from_slice::<AiPrefs>(&b).ok())
            .unwrap_or_default();
        Self {
            path,
            prefs: RwLock::new(prefs),
        }
    }

    pub fn get(&self) -> AiPrefs {
        self.prefs.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn conn(&self, conn_id: &str) -> ConnAi {
        self.prefs
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .connections
            .get(conn_id)
            .cloned()
            .unwrap_or_default()
    }

    /// Replaces the global settings (the per-connection ones are kept as they are).
    pub fn set(&self, mut next: AiPrefs) -> DbResult<()> {
        next.validate()?;
        let mut cur = self.prefs.write().unwrap_or_else(|e| e.into_inner());
        next.connections = cur.connections.clone();
        self.write(&next)?;
        *cur = next;
        Ok(())
    }

    pub fn set_conn(&self, conn_id: &str, c: ConnAi) -> DbResult<()> {
        let mut cur = self.prefs.write().unwrap_or_else(|e| e.into_inner());
        let mut next = cur.clone();
        if c == ConnAi::default() {
            next.connections.remove(conn_id);
        } else {
            next.connections.insert(conn_id.to_owned(), c);
        }
        self.write(&next)?;
        *cur = next;
        Ok(())
    }

    pub fn remove_conn(&self, conn_id: &str) -> DbResult<()> {
        self.set_conn(conn_id, ConnAi::default())
    }

    fn write(&self, p: &AiPrefs) -> DbResult<()> {
        if let Some(dir) = self.path.parent() {
            crate::agent::paths::ensure_private_dir(dir)?;
        }
        crate::notes::store::write_atomic(&self.path, &serde_json::to_vec_pretty(p)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::drivers::DbKind;

    fn cfg(prod: bool) -> ConnectionConfig {
        let mut c: ConnectionConfig =
            serde_json::from_str(r#"{"name":"x","kind":"postgres"}"#).unwrap();
        c.kind = DbKind::Postgres;
        if prod {
            c.environment = Environment::Prod;
        }
        c
    }

    #[test]
    fn production_caps_at_schema() {
        let s = ConnAi {
            send: SendLevel::Samples,
            local_only: false,
        };
        assert_eq!(effective_send(&cfg(false), &s), SendLevel::Samples);
        assert_eq!(effective_send(&cfg(true), &s), SendLevel::Schema);
        assert!(validate_conn(&cfg(true), &s).is_err());
        assert!(validate_conn(&cfg(false), &s).is_ok());
        let none = ConnAi {
            send: SendLevel::None,
            local_only: false,
        };
        assert_eq!(effective_send(&cfg(true), &none), SendLevel::None);
        assert_eq!(ConnAi::default().send, SendLevel::Schema);
    }

    #[test]
    fn local_only_goes_to_openai() {
        let mut p = AiPrefs {
            source: SourceKind::Anthropic,
            ..Default::default()
        };
        let local = ConnAi {
            send: SendLevel::Schema,
            local_only: true,
        };
        // No model configured yet.
        assert_eq!(
            source_for(&p, &local).unwrap_err().code.as_deref(),
            Some("AI_LOCAL_ONLY")
        );
        p.openai_model = "qwen".into();
        assert_eq!(source_for(&p, &local).unwrap(), SourceKind::OpenAi);
        assert_eq!(
            source_for(&p, &ConnAi::default()).unwrap(),
            SourceKind::Anthropic
        );
        // A remote "OpenAI-compatible" server is not a local model.
        p.openai_base_url = "https://api.example.com/v1".into();
        assert!(source_for(&p, &local).is_err());
        p.source = SourceKind::None;
        assert_eq!(
            source_for(&p, &ConnAi::default())
                .unwrap_err()
                .code
                .as_deref(),
            Some("AI_NO_SOURCE")
        );
    }

    #[test]
    fn validation_and_round_trip() {
        let dir = std::env::temp_dir().join(format!("dbc-ai-prefs-{}", uuid::Uuid::new_v4()));
        let s = PrefsStore::load(&dir);
        assert_eq!(s.get().anthropic_model, "claude-opus-5-5");
        assert_eq!(s.get().effort, "low");
        let bad = AiPrefs {
            anthropic_model: "claude-x".into(),
            ..Default::default()
        };
        assert!(s.set(bad).is_err());
        assert!(s
            .set(AiPrefs {
                claude_model: "a b".into(),
                ..Default::default()
            })
            .is_err());
        s.set(AiPrefs {
            source: SourceKind::ClaudeCode,
            effort: "medium".into(),
            ..Default::default()
        })
        .unwrap();
        s.set_conn(
            "c1",
            ConnAi {
                send: SendLevel::None,
                local_only: true,
            },
        )
        .unwrap();
        let again = PrefsStore::load(&dir);
        assert_eq!(again.get().source, SourceKind::ClaudeCode);
        assert_eq!(again.conn("c1").send, SendLevel::None);
        // Setting the global prefs keeps the connections.
        again.set(AiPrefs::default()).unwrap();
        assert!(again.conn("c1").local_only);
        again.remove_conn("c1").unwrap();
        assert_eq!(PrefsStore::load(&dir).conn("c1"), ConnAi::default());
        let text = std::fs::read_to_string(dir.join("prefs.json")).unwrap();
        assert!(!text.contains("sk-"), "no keys in prefs");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
