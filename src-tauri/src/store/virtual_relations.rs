//! Virtual relations: links between columns that the user adds to an ER diagram for databases
//! without (some) foreign keys. They exist only in this app's data: `virtual_relations.json`
//! in the data directory (release and development builds keep separate files), keyed by
//! connection id and database; each relation names its tables with their schema (PostgreSQL)
//! so a PostgreSQL database's schemas share one list. Nothing here ever touches the database.
//!
//! Also kept per database: the column-name suggestions the user dismissed, by signature
//! (`schema.table(cols)>schema.table(cols)`), so they are not offered again.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

use crate::er::model::TableKey;
use crate::error::{DbError, DbResult};

pub const MAX_NOTE_CHARS: usize = 500;
const MAX_COLUMNS: usize = 16;
const MAX_PER_DATABASE: usize = 5000;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VirtualRelation {
    /// Stable id (`v:<uuid>`), also the relation's id in the diagram.
    #[serde(default)]
    pub id: String,
    /// Referencing table and columns ("many" side).
    pub from: TableKey,
    pub from_columns: Vec<String>,
    /// Referenced table and columns.
    pub to: TableKey,
    pub to_columns: Vec<String>,
    /// One line of the user's own words.
    #[serde(default)]
    pub note: String,
    #[serde(default)]
    pub created_at: i64,
    #[serde(default)]
    pub updated_at: i64,
}

impl VirtualRelation {
    /// `schema.table(a,b)>schema.table(x,y)`: the same link, whatever its id.
    pub fn signature(&self) -> String {
        format!(
            "{}({})>{}({})",
            self.from.display(),
            self.from_columns.join(","),
            self.to.display(),
            self.to_columns.join(",")
        )
    }

    fn check(&self) -> DbResult<()> {
        let bad = |m: &str| Err(DbError::config(m.to_owned()));
        if self.from.name.trim().is_empty() || self.to.name.trim().is_empty() {
            return bad(trs!(STORE_VIRTUAL_RELATION_NEEDS_TWO_TABLES));
        }
        if self.from_columns.is_empty() || self.from_columns.len() != self.to_columns.len() {
            return bad(trs!(STORE_BOTH_SIDES_VIRTUAL_RELATION_NEED));
        }
        if self.from_columns.len() > MAX_COLUMNS {
            return bad(trs!(STORE_VIRTUAL_RELATION_HAS_MOST_16_COLUMNS));
        }
        if self
            .from_columns
            .iter()
            .chain(&self.to_columns)
            .any(|c| c.is_empty())
        {
            return bad(trs!(STORE_COLUMN_NAMES_VIRTUAL_RELATION_CANT));
        }
        if self.from == self.to && self.from_columns == self.to_columns {
            return bad(trs!(STORE_COLUMN_CANT_REFERENCE_ITSELF));
        }
        if self.note.chars().count() > MAX_NOTE_CHARS {
            return bad(trs!(STORE_NOTE_CAN_MOST_500_CHARACTERS));
        }
        Ok(())
    }
}

/// What is kept for one database of one connection.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VirtualSet {
    #[serde(default)]
    pub relations: Vec<VirtualRelation>,
    /// Signatures of suggestions the user dismissed.
    #[serde(default)]
    pub dismissed: Vec<String>,
}

impl VirtualSet {
    pub fn is_empty(&self) -> bool {
        self.relations.is_empty() && self.dismissed.is_empty()
    }

    /// Adds `other` to this set: relations with the same id or the same link are replaced by
    /// `other`'s, dismissed suggestions are joined.
    pub fn merge(&mut self, other: &VirtualSet) {
        for r in &other.relations {
            let sig = r.signature();
            self.relations
                .retain(|x| x.id != r.id && x.signature() != sig);
            self.relations.push(r.clone());
        }
        for d in &other.dismissed {
            if !self.dismissed.contains(d) {
                self.dismissed.push(d.clone());
            }
        }
    }
}

/// connection id → database → set.
pub type ConnectionSets = BTreeMap<String, VirtualSet>;

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
struct File {
    #[serde(default)]
    version: u32,
    #[serde(default)]
    connections: BTreeMap<String, ConnectionSets>,
}

pub struct VirtualRelations {
    path: PathBuf,
    file: Mutex<File>,
}

impl VirtualRelations {
    pub fn load(dir: &Path) -> Self {
        let path = dir.join("virtual_relations.json");
        let file = match crate::platform::read_file(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_else(|_| {
                // Keep the damaged file for the user instead of overwriting it.
                let _ = crate::platform::replace_file(&path, path.with_extension("json.bak"));
                File::default()
            }),
            Err(_) => File::default(),
        };
        Self {
            path,
            file: Mutex::new(file),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, File> {
        self.file.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn get(&self, conn_id: &str, database: &str) -> VirtualSet {
        self.lock()
            .connections
            .get(conn_id)
            .and_then(|m| m.get(database))
            .cloned()
            .unwrap_or_default()
    }

    /// Adds `rel` (empty id) or replaces the one with its id. A second relation between the
    /// same columns is refused.
    pub fn upsert(
        &self,
        conn_id: &str,
        database: &str,
        mut rel: VirtualRelation,
        now: i64,
    ) -> DbResult<VirtualSet> {
        rel.note = rel.note.trim().to_owned();
        rel.check()?;
        let mut f = self.lock();
        let before = f.clone();
        let set = f
            .connections
            .entry(conn_id.to_owned())
            .or_default()
            .entry(database.to_owned())
            .or_default();
        let sig = rel.signature();
        if set
            .relations
            .iter()
            .any(|x| x.id != rel.id && x.signature() == sig)
        {
            return Err(DbError::config(trs!(
                STORE_THERES_ALREADY_VIRTUAL_RELATION_BETWEEN
            )));
        }
        match set
            .relations
            .iter_mut()
            .find(|x| !rel.id.is_empty() && x.id == rel.id)
        {
            Some(old) => {
                rel.created_at = old.created_at;
                rel.updated_at = now;
                *old = rel;
            }
            None => {
                if set.relations.len() >= MAX_PER_DATABASE {
                    return Err(DbError::config(trs!(STORE_DATABASE_HAS_TOO_MANY_VIRTUAL)));
                }
                rel.id = format!("v:{}", uuid::Uuid::new_v4());
                rel.created_at = now;
                rel.updated_at = now;
                set.relations.push(rel);
            }
        }
        // A confirmed suggestion is no longer "dismissed".
        set.dismissed.retain(|d| *d != sig);
        let out = set.clone();
        self.commit(&mut f, before)?;
        Ok(out)
    }

    pub fn delete(&self, conn_id: &str, database: &str, id: &str) -> DbResult<VirtualSet> {
        let mut f = self.lock();
        let before = f.clone();
        let out = match f
            .connections
            .get_mut(conn_id)
            .and_then(|m| m.get_mut(database))
        {
            Some(set) => {
                set.relations.retain(|x| x.id != id);
                set.clone()
            }
            None => return Ok(VirtualSet::default()),
        };
        self.commit(&mut f, before)?;
        Ok(out)
    }

    /// Dismisses a suggestion (or, with `dismissed: false`, offers it again).
    pub fn dismiss(
        &self,
        conn_id: &str,
        database: &str,
        signatures: &[String],
        dismissed: bool,
    ) -> DbResult<VirtualSet> {
        let mut f = self.lock();
        let before = f.clone();
        let set = f
            .connections
            .entry(conn_id.to_owned())
            .or_default()
            .entry(database.to_owned())
            .or_default();
        for sig in signatures {
            set.dismissed.retain(|d| d != sig);
            if dismissed {
                set.dismissed.push(sig.clone());
            }
        }
        let out = set.clone();
        self.commit(&mut f, before)?;
        Ok(out)
    }

    /// Everything kept for a connection (connection export).
    pub fn of_connection(&self, conn_id: &str) -> ConnectionSets {
        let mut sets = self
            .lock()
            .connections
            .get(conn_id)
            .cloned()
            .unwrap_or_default();
        sets.retain(|_, s| !s.is_empty());
        sets
    }

    /// Forgets a connection (it was deleted).
    pub fn remove_connection(&self, conn_id: &str) -> DbResult<()> {
        let mut f = self.lock();
        if !f.connections.contains_key(conn_id) {
            return Ok(());
        }
        let before = f.clone();
        f.connections.remove(conn_id);
        self.commit(&mut f, before)
    }

    /// Merges imported sets into connections (connection import). Returns what to pass to
    /// [`Self::restore`] to undo it, and the number of relations imported.
    pub fn import(&self, sets: &[(String, ConnectionSets)]) -> DbResult<(Snapshot, usize)> {
        let mut f = self.lock();
        let before = f.clone();
        let mut count = 0;
        for (conn_id, dbs) in sets {
            for (db, set) in dbs {
                let mut set = set.clone();
                set.relations.retain(|r| r.check().is_ok());
                for r in &mut set.relations {
                    if r.id.is_empty() {
                        r.id = format!("v:{}", uuid::Uuid::new_v4());
                    }
                }
                count += set.relations.len();
                f.connections
                    .entry(conn_id.clone())
                    .or_default()
                    .entry(db.clone())
                    .or_default()
                    .merge(&set);
            }
        }
        let snapshot = Snapshot(before.clone());
        self.commit(&mut f, before)?;
        Ok((snapshot, count))
    }

    /// Puts back the state from before an [`Self::import`].
    pub fn restore(&self, snapshot: Snapshot) -> DbResult<()> {
        let mut f = self.lock();
        let before = f.clone();
        *f = snapshot.0;
        self.commit(&mut f, before)
    }

    /// Writes the file; on failure the in-memory state goes back to `before`.
    fn commit(&self, f: &mut File, before: File) -> DbResult<()> {
        // Drop empty entries so the file does not grow with every diagram ever opened.
        for m in f.connections.values_mut() {
            m.retain(|_, s| !s.is_empty());
        }
        f.connections.retain(|_, m| !m.is_empty());
        if let Err(e) = self.write(f) {
            *f = before;
            return Err(e);
        }
        Ok(())
    }

    fn write(&self, f: &File) -> DbResult<()> {
        if let Some(dir) = self.path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let tmp = self.path.with_extension("json.tmp");
        let file = File {
            version: 1,
            connections: f.connections.clone(),
        };
        std::fs::write(&tmp, serde_json::to_vec_pretty(&file)?)?;
        crate::platform::replace_file(&tmp, &self.path)?;
        Ok(())
    }
}

/// The store's content before an import.
pub struct Snapshot(File);

#[cfg(test)]
mod tests {
    use super::*;

    fn rel(from: &str, fc: &str, to: &str, tc: &str) -> VirtualRelation {
        VirtualRelation {
            from: TableKey::new(Some("public"), from),
            from_columns: vec![fc.into()],
            to: TableKey::new(Some("public"), to),
            to_columns: vec![tc.into()],
            ..Default::default()
        }
    }

    fn dir() -> PathBuf {
        std::env::temp_dir().join(format!("dbclient-vrel-{}", uuid::Uuid::new_v4()))
    }

    #[test]
    fn add_edit_delete_and_reload() {
        let d = dir();
        let store = VirtualRelations::load(&d);
        let mut r = rel("orders", "user_id", "users", "id");
        r.note = "  下单的用户  ".into();
        let set = store.upsert("c1", "shop", r, 10).unwrap();
        assert_eq!(set.relations.len(), 1);
        let added = set.relations[0].clone();
        assert!(added.id.starts_with("v:"));
        assert_eq!(added.note, "下单的用户");
        assert_eq!((added.created_at, added.updated_at), (10, 10));

        // Same columns again: refused.
        let err = store
            .upsert("c1", "shop", rel("orders", "user_id", "users", "id"), 11)
            .unwrap_err();
        assert!(err.message.contains("已经有"));

        // Edit the note and the target column.
        let mut edit = added.clone();
        edit.note = "改过的备注".into();
        edit.to_columns = vec!["uid".into()];
        let set = store.upsert("c1", "shop", edit, 20).unwrap();
        assert_eq!(set.relations.len(), 1);
        assert_eq!(set.relations[0].note, "改过的备注");
        assert_eq!(set.relations[0].to_columns, vec!["uid"]);
        assert_eq!(
            (set.relations[0].created_at, set.relations[0].updated_at),
            (10, 20)
        );

        // Other connections and databases are separate.
        assert!(store.get("c1", "other").relations.is_empty());
        assert!(store.get("c2", "shop").relations.is_empty());

        // Written to disk.
        let again = VirtualRelations::load(&d);
        assert_eq!(again.get("c1", "shop"), set);

        let set = again.delete("c1", "shop", &added.id).unwrap();
        assert!(set.relations.is_empty());
        assert!(VirtualRelations::load(&d)
            .get("c1", "shop")
            .relations
            .is_empty());
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn invalid_relations_are_refused() {
        let d = dir();
        let store = VirtualRelations::load(&d);
        let mut r = rel("a", "x", "b", "y");
        r.to_columns.push("z".into());
        assert!(store.upsert("c", "db", r, 1).is_err());
        assert!(store.upsert("c", "db", rel("a", "x", "a", "x"), 1).is_err());
        let mut long = rel("a", "x", "b", "y");
        long.note = "字".repeat(MAX_NOTE_CHARS + 1);
        assert!(store.upsert("c", "db", long, 1).is_err());
        // A self reference between two columns is fine.
        assert!(store
            .upsert("c", "db", rel("a", "parent_id", "a", "id"), 1)
            .is_ok());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn dismissed_suggestions_and_confirming_one() {
        let d = dir();
        let store = VirtualRelations::load(&d);
        let r = rel("orders", "user_id", "users", "id");
        let sig = r.signature();
        assert_eq!(sig, "public.orders(user_id)>public.users(id)");
        let set = store
            .dismiss("c", "db", std::slice::from_ref(&sig), true)
            .unwrap();
        assert_eq!(set.dismissed, vec![sig.clone()]);
        assert_eq!(
            VirtualRelations::load(&d).get("c", "db").dismissed,
            vec![sig.clone()]
        );
        // Confirming it afterwards takes it off the dismissed list.
        let set = store.upsert("c", "db", r, 2).unwrap();
        assert!(set.dismissed.is_empty());
        let set = store
            .dismiss("c", "db", std::slice::from_ref(&sig), false)
            .unwrap();
        assert!(set.dismissed.is_empty());
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn export_import_merge_and_restore() {
        let d = dir();
        let store = VirtualRelations::load(&d);
        store
            .upsert("c1", "shop", rel("orders", "user_id", "users", "id"), 1)
            .unwrap();
        store.dismiss("c1", "shop", &["x".into()], true).unwrap();
        let exported = store.of_connection("c1");
        assert_eq!(exported["shop"].relations.len(), 1);

        // Another machine: one existing relation with the same link but another id.
        let d2 = dir();
        let other = VirtualRelations::load(&d2);
        other
            .upsert("c9", "shop", rel("orders", "user_id", "users", "id"), 5)
            .unwrap();
        other
            .upsert("c9", "shop", rel("items", "order_id", "orders", "id"), 5)
            .unwrap();
        let (snap, n) = other.import(&[("c9".into(), exported.clone())]).unwrap();
        assert_eq!(n, 1);
        let set = other.get("c9", "shop");
        assert_eq!(set.relations.len(), 2, "same link replaced, not doubled");
        assert!(set
            .relations
            .iter()
            .any(|r| r.id == exported["shop"].relations[0].id));
        assert_eq!(set.dismissed, vec!["x"]);
        assert_eq!(VirtualRelations::load(&d2).get("c9", "shop"), set);

        other.restore(snap).unwrap();
        let back = VirtualRelations::load(&d2).get("c9", "shop");
        assert_eq!(back.relations.len(), 2);
        assert!(!back
            .relations
            .iter()
            .any(|r| r.id == exported["shop"].relations[0].id));

        other.remove_connection("c9").unwrap();
        assert!(VirtualRelations::load(&d2).of_connection("c9").is_empty());
        std::fs::remove_dir_all(&d).unwrap();
        std::fs::remove_dir_all(&d2).unwrap();
    }

    #[test]
    fn damaged_file_is_set_aside() {
        let d = dir();
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("virtual_relations.json"), b"{oops").unwrap();
        let store = VirtualRelations::load(&d);
        assert!(store.get("c", "db").is_empty());
        assert!(d.join("virtual_relations.json.bak").exists());
        std::fs::remove_dir_all(&d).unwrap();
    }
}
