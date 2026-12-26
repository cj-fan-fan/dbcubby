//! Where a connection leads, as what is on screen remembers it. A tab, the sidebar's tree or a
//! health check shows what was read somewhere; what is written from it later names that place
//! ([`Seen`]), and nothing runs when the connection leads to another one by then. Only the place
//! counts: another user, time limit or certificate is still the same one
//! ([`Origin::same_place`], which backups use too).

use std::sync::OnceLock;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::backup::model::Origin;
use crate::error::{DbError, DbResult};
use crate::state::{AppState, SavedPair};
use crate::store::config::ConnectionConfig;

/// Where a connection leads, for the interface.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Place {
    /// Two places are the same when their keys are. Nothing can be read from it.
    pub key: String,
    /// The connection's default database: part of the place only for what names none itself.
    #[serde(default)]
    pub database: String,
    /// For people to read: the connection's name and its server or file. Never a password.
    pub label: String,
}

/// The place something on screen was read from, sent with what is written from it.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Seen {
    pub key: String,
    /// `Some`: it names no database of its own, so the default one counts.
    #[serde(default)]
    pub database: Option<String>,
}

/// For what can't be compared by its parts: never stored, so it only has to hold for this run.
fn salt() -> &'static [u8; 16] {
    static SALT: OnceLock<[u8; 16]> = OnceLock::new();
    SALT.get_or_init(|| *uuid::Uuid::new_v4().as_bytes())
}

pub fn of(cfg: &ConnectionConfig) -> Place {
    let mut h = Sha256::new();
    h.update(Origin::of(cfg, None).place_parts());
    if !Origin::of(cfg, None).readable() {
        // An address that couldn't be read is the same only while it is the same text. The text
        // may hold a password, so its digest is salted.
        h.update(salt());
        h.update(cfg.uri.as_deref().unwrap_or_default());
        h.update(serde_json::to_vec(&cfg.redis).unwrap_or_default());
    }
    Place {
        key: data_encoding::HEXLOWER.encode(&h.finalize()),
        database: cfg.database.clone().unwrap_or_default(),
        label: crate::backup::restore::place_of(cfg),
    }
}

impl Seen {
    pub fn at(&self, place: &Place) -> bool {
        self.key == place.key && self.database.as_ref().is_none_or(|d| *d == place.database)
    }

    /// Nothing is written from here: an error when `cfg` leads elsewhere.
    pub fn check(&self, cfg: &ConnectionConfig) -> DbResult<()> {
        let now = of(cfg);
        if self.at(&now) {
            return Ok(());
        }
        Err(elsewhere(&now))
    }
}

fn elsewhere(now: &Place) -> DbError {
    with_place(DbError::config(tr!(PLACE_CHANGED, to = now.label)).with_code("CONNECTION_CHANGED"), now)
}

fn with_place(mut e: DbError, to: &Place) -> DbError {
    e.data = Some(Box::new(serde_json::json!({ "to": to })));
    e
}

impl AppState {
    /// [`Self::saved`] for a write made from what was read at `from`: the settings it then goes
    /// by are the ones compared.
    pub async fn saved_at(&self, conn_id: &str, from: Option<&Seen>) -> DbResult<SavedPair> {
        let saved = self.saved(conn_id).await?;
        if let Some(from) = from {
            from.check(&saved.0)?;
        }
        Ok(saved)
    }

    /// Whether the session is on the place `from`: the write then goes through that session.
    pub async fn session_at(&self, session_id: &str, from: &Seen) -> DbResult<()> {
        from.check(&self.session_entry(session_id).await?.1.cfg)
    }
}

/// What the user typed is about to run. Where it was typed for (`from`) is where the session is:
/// it runs. Elsewhere the user is asked first (`PLACE_ASK`, with the place), whatever it says: a
/// SELECT may call a function that writes, so its text doesn't tell. `run`: where the statements
/// before it in the same run were executed; the rest of them stops once the session is
/// elsewhere. Returns where the session is.
pub async fn statement(state: &AppState, session_id: &str, from: &Seen, run: Option<&Seen>) -> DbResult<Place> {
    let here = of(&state.session_entry(session_id).await?.1.cfg);
    if run.is_some_and(|r| !r.at(&here)) {
        return Err(elsewhere(&here));
    }
    if from.at(&here) {
        return Ok(here);
    }
    Err(with_place(DbError::config(tr!(PLACE_ASK, to = here.label)).with_code("PLACE_ASK"), &here))
}

/// Where every saved connection leads now, by id.
#[tauri::command]
pub async fn connection_places(state: tauri::State<'_, AppState>) -> DbResult<std::collections::HashMap<String, Place>> {
    Ok(state.store.list().await.into_iter().map(|c| (c.id.clone(), of(&c))).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(json: serde_json::Value) -> ConnectionConfig {
        let mut base = serde_json::json!({"id": "1", "name": "shop", "kind": "postgres", "environment": "dev", "savePassword": true});
        base.as_object_mut().unwrap().extend(json.as_object().unwrap().clone());
        serde_json::from_value(base).unwrap()
    }

    /// The key says what [`Origin::same_place`] says.
    #[test]
    fn keys_follow_same_place() {
        let all = [
            cfg(serde_json::json!({"host": "a", "port": 5432, "user": "u"})),
            cfg(serde_json::json!({"host": "A", "port": 5432, "user": "other", "connectTimeoutSecs": 9, "name": "renamed"})),
            cfg(serde_json::json!({"host": "a", "port": 5433, "user": "u"})),
            cfg(serde_json::json!({"host": "b", "port": 5432, "user": "u"})),
            cfg(serde_json::json!({"host": "a", "port": 5432, "user": "u.x"})),
            cfg(serde_json::json!({"host": "a", "port": 5432, "user": "u.y"})),
            cfg(serde_json::json!({"host": "db.prisma.io", "port": 5432, "user": "u"})),
            cfg(serde_json::json!({"host": "db.prisma.io", "port": 5432, "user": "v"})),
            cfg(serde_json::json!({"host": "a", "port": 5432, "kind": "mysql", "user": "u"})),
            cfg(serde_json::json!({"kind": "sqlite", "filePath": "/tmp/a.sqlite"})),
            cfg(serde_json::json!({"kind": "sqlite", "filePath": "/tmp/b.sqlite"})),
            cfg(serde_json::json!({"kind": "mongodb", "uri": "mongodb://u:p@m1,m2/x"})),
            cfg(serde_json::json!({"kind": "mongodb", "uri": "mongodb://v:q@m2,m1/x?retryWrites=true", "host": "old"})),
            cfg(serde_json::json!({"kind": "mongodb", "uri": "mongodb://u:p@m3/x"})),
            cfg(serde_json::json!({"kind": "redis", "host": "r", "port": 6379, "redis": {"mode": "cluster", "nodes": ["r1:7000"]}})),
            cfg(serde_json::json!({"kind": "redis", "host": "r", "port": 6379})),
        ];
        for a in &all {
            for b in &all {
                let same = Origin::of(a, None).same_place(&Origin::of(b, None));
                assert_eq!(of(a).key == of(b).key, same, "{a:?}\n{b:?}");
            }
        }
        assert!(!of(&all[11]).label.contains(":p@") && !of(&all[11]).label.contains("u:"));
    }

    /// An address that can't be read is the same as itself here (nothing was changed), and its
    /// text is nowhere.
    #[test]
    fn unreadable() {
        let a = cfg(serde_json::json!({"kind": "mongodb", "uri": "mongodb://u:p/w@m1/x"}));
        let b = cfg(serde_json::json!({"kind": "mongodb", "uri": "mongodb://u:p/w@m2/x"}));
        assert_eq!(of(&a).key, of(&a).key);
        assert_ne!(of(&a).key, of(&b).key);
        assert!(!of(&a).label.contains("p/w"));
    }

    #[test]
    fn the_default_database_counts_where_none_is_named() {
        let a = of(&cfg(serde_json::json!({"host": "a", "port": 5432, "database": "one"})));
        let b = of(&cfg(serde_json::json!({"host": "a", "port": 5432, "database": "two"})));
        let names = Seen { key: a.key.clone(), database: None };
        let none = Seen { key: a.key.clone(), database: Some(a.database.clone()) };
        assert!(names.at(&b) && none.at(&a) && !none.at(&b));
    }
}
