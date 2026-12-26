//! Saved structure snapshots: the [`Snapshot`] a structure comparison reads, kept so it can be
//! compared later (with a live database, another snapshot) or restored.
//!
//! One file per snapshot in `schema_snapshots/` of the app's data directory
//! (`<id>.json`), plus `index.json` with what the list shows, so listing never parses the
//! big files (the index is rebuilt from the files when it is missing or damaged).
//!
//! The file format carries a name and a version:
//!
//! ```json
//! { "format": "dbclient-schema-snapshot", "version": 1, "meta": { … }, "snapshot": { … } }
//! ```
//!
//! [`parse`] upgrades older versions step by step ([`migrate`]) before reading, and every
//! field of the model has a default, so files written by older builds keep reading after
//! the comparison model grows. A file from a newer build is refused with a clear message.
//! Exported files are the same document; importing one gives it a new id when the id is
//! already taken.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::drivers::DbKind;
use crate::error::{DbError, DbResult};
use crate::schema_diff::model::Snapshot;

pub const FORMAT: &str = "dbclient-schema-snapshot";
/// Current format version. Raise it (and add a step to [`migrate`]) when a change to the
/// model cannot be read by defaults alone (a renamed or restructured field).
pub const VERSION: u32 = 1;
/// Automatic snapshots kept per database (schema); manual ones are never pruned.
pub const AUTO_KEEP: usize = 20;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SnapshotMeta {
    pub id: String,
    /// Given by the user; empty = shown as "连接名 · 库名 · 时间".
    pub name: String,
    /// Connection it was taken from (may no longer exist), and its name at the time.
    pub conn_id: String,
    pub conn_name: String,
    pub kind: DbKind,
    pub database: String,
    /// PostgreSQL schema.
    pub schema: Option<String>,
    /// Unix ms.
    pub created_at: i64,
    /// Saved automatically (before a structure sync or a designer save).
    pub auto: bool,
    /// Why an automatic one was saved ("结构同步前", "保存表 orders 前").
    pub reason: Option<String>,
    /// Tables, views, sequences, enum types, functions, procedures and triggers.
    pub objects: u32,
    pub tables: u32,
    pub server_version: String,
    /// Bytes of the file (filled in when listing).
    pub size: u64,
}

impl Default for SnapshotMeta {
    fn default() -> Self {
        Self {
            id: String::new(),
            name: String::new(),
            conn_id: String::new(),
            conn_name: String::new(),
            kind: DbKind::Postgres,
            database: String::new(),
            schema: None,
            created_at: 0,
            auto: false,
            reason: None,
            objects: 0,
            tables: 0,
            server_version: String::new(),
            size: 0,
        }
    }
}

impl SnapshotMeta {
    /// Fills in the counts and origin from the snapshot itself.
    pub fn describe(mut self, s: &Snapshot) -> Self {
        self.objects = object_count(s);
        self.tables = s.tables.len() as u32;
        self.server_version = s.server_version.clone();
        if let Some(k) = s.kind {
            self.kind = k;
        }
        self.database = s.database.clone();
        self.schema = s.schema.clone();
        self
    }

    /// Same database (and schema) of the same connection: auto snapshots are counted per place.
    fn same_place(&self, o: &SnapshotMeta) -> bool {
        self.conn_id == o.conn_id && self.database == o.database && self.schema == o.schema
    }
}

pub fn object_count(s: &Snapshot) -> u32 {
    (s.tables.len() + s.views.len() + s.sequences.len() + s.enums.len() + s.routines.len()) as u32
}

/// The document on disk (and in exported files).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SnapshotFile {
    pub format: String,
    pub version: u32,
    pub meta: SnapshotMeta,
    pub snapshot: Snapshot,
}

impl SnapshotFile {
    pub fn new(meta: SnapshotMeta, snapshot: Snapshot) -> Self {
        let meta = meta.describe(&snapshot);
        Self {
            format: FORMAT.into(),
            version: VERSION,
            meta,
            snapshot,
        }
    }
}

/// Reads a snapshot document of any version this build knows.
pub fn parse(bytes: &[u8]) -> DbResult<SnapshotFile> {
    let v: Value = serde_json::from_slice(bytes).map_err(|e| {
        DbError::config(trs!(STORE_NOT_SCHEMA_SNAPSHOT_FILE_CANT)).with_detail(e.to_string())
    })?;
    if v.get("format").and_then(Value::as_str) != Some(FORMAT) {
        return Err(DbError::config(trs!(STORE_NOT_DB_CLIENT_SCHEMA_SNAPSHOT)));
    }
    let version = v.get("version").and_then(Value::as_u64).unwrap_or(0) as u32;
    if version == 0 {
        return Err(DbError::config(trs!(STORE_SCHEMA_SNAPSHOT_FILE_HAS_NO)));
    }
    if version > VERSION {
        return Err(
            DbError::config(tr!(STORE_SCHEMA_SNAPSHOT_WAS_SAVED_NEWER, version, VERSION))
                .with_hint(trs!(STORE_UPGRADE_DB_CLIENT_THEN_OPEN)),
        );
    }
    let v = migrate(v, version);
    let mut f: SnapshotFile = serde_json::from_value(v).map_err(|e| {
        DbError::config(trs!(STORE_SCHEMA_SNAPSHOT_FILE_DAMAGED)).with_detail(e.to_string())
    })?;
    f.version = VERSION;
    Ok(f)
}

/// Upgrades a document from `from` to [`VERSION`], one version at a time. Version 1 is the
/// first format, so there is nothing to do yet; a future version 2 adds
/// `if from < 2 { … rename / reshape fields … }` here and a fixture of version 1 keeps the
/// test (`tests/fixtures/schema_snapshot_v1.json`) honest.
pub fn migrate(v: Value, from: u32) -> Value {
    let _ = from;
    v
}

/// The document's bytes; the size is a property of the file, not kept in it.
pub fn to_bytes(f: &SnapshotFile) -> DbResult<Vec<u8>> {
    if f.meta.size == 0 {
        return Ok(serde_json::to_vec(f)?);
    }
    let mut f = f.clone();
    f.meta.size = 0;
    Ok(serde_json::to_vec(&f)?)
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Index {
    #[serde(default)]
    snapshots: Vec<SnapshotMeta>,
}

pub struct SnapshotStore {
    dir: PathBuf,
    /// Serializes changes to the index (saves from a sync and from the list at once).
    lock: Mutex<()>,
}

impl SnapshotStore {
    pub fn new(dir: PathBuf) -> Self {
        Self {
            dir,
            lock: Mutex::new(()),
        }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn file(&self, id: &str) -> DbResult<PathBuf> {
        // Ids are ours (uuids); refuse anything that could leave the directory.
        if id.is_empty() || !id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
            return Err(DbError::config(trs!(STORE_SNAPSHOT_DOESNT_EXIST)));
        }
        Ok(self.dir.join(format!("{id}.json")))
    }

    fn index_path(&self) -> PathBuf {
        self.dir.join("index.json")
    }

    fn guard(&self) -> std::sync::MutexGuard<'_, ()> {
        self.lock.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn read_index(&self) -> Vec<SnapshotMeta> {
        if let Some(i) = crate::platform::read_file(self.index_path())
            .ok()
            .and_then(|b| serde_json::from_slice::<Index>(&b).ok())
        {
            // Entries whose file went away are dropped.
            return i
                .snapshots
                .into_iter()
                .filter(|m| self.file(&m.id).map(|p| p.is_file()).unwrap_or(false))
                .collect();
        }
        self.rebuild()
    }

    /// The index from the files themselves.
    fn rebuild(&self) -> Vec<SnapshotMeta> {
        let mut out = Vec::new();
        let Ok(rd) = std::fs::read_dir(&self.dir) else {
            return out;
        };
        for e in rd.flatten() {
            let p = e.path();
            if p.extension().and_then(|x| x.to_str()) != Some("json")
                || p.file_name().and_then(|n| n.to_str()) == Some("index.json")
            {
                continue;
            }
            if let Some(f) = crate::platform::read_file(&p).ok().and_then(|b| parse(&b).ok()) {
                let mut m = f.meta;
                if let Some(stem) = p.file_stem().and_then(|s| s.to_str()) {
                    m.id = stem.to_owned();
                }
                out.push(m);
            }
        }
        out.sort_by_key(|a| std::cmp::Reverse(a.created_at));
        out
    }

    fn write_index(&self, list: &[SnapshotMeta]) -> DbResult<()> {
        let bytes = serde_json::to_vec(&Index {
            snapshots: list.to_vec(),
        })?;
        write_atomic(&self.index_path(), &bytes)
    }

    /// Newest first, with file sizes.
    pub fn list(&self) -> Vec<SnapshotMeta> {
        let _g = self.guard();
        let mut list = self.read_index();
        for m in &mut list {
            m.size = self
                .file(&m.id)
                .ok()
                .and_then(|p| std::fs::metadata(p).ok())
                .map(|x| x.len())
                .unwrap_or(0);
        }
        list.sort_by_key(|a| std::cmp::Reverse(a.created_at));
        list
    }

    /// Saves a new snapshot; automatic ones beyond [`AUTO_KEEP`] for the same place go,
    /// oldest first. Returns what was saved and the ids pruned.
    pub fn save(
        &self,
        meta: SnapshotMeta,
        snapshot: Snapshot,
    ) -> DbResult<(SnapshotMeta, Vec<String>)> {
        let _g = self.guard();
        std::fs::create_dir_all(&self.dir)?;
        let mut meta = meta;
        if meta.id.is_empty() {
            meta.id = uuid::Uuid::new_v4().to_string();
        }
        let file = SnapshotFile::new(meta, snapshot);
        let bytes = to_bytes(&file)?;
        write_atomic(&self.file(&file.meta.id)?, &bytes)?;
        let mut saved = file.meta;
        saved.size = bytes.len() as u64;
        let mut list = self.read_index();
        list.retain(|m| m.id != saved.id);
        list.insert(0, saved.clone());
        let mut pruned = Vec::new();
        if saved.auto {
            let mut autos: Vec<&SnapshotMeta> = list
                .iter()
                .filter(|m| m.auto && m.same_place(&saved))
                .collect();
            autos.sort_by(|a, b| b.created_at.cmp(&a.created_at).then(b.id.cmp(&a.id)));
            pruned = autos.iter().skip(AUTO_KEEP).map(|m| m.id.clone()).collect();
        }
        for id in &pruned {
            let _ = std::fs::remove_file(self.file(id)?);
        }
        list.retain(|m| !pruned.contains(&m.id));
        self.write_index(&list)?;
        Ok((saved, pruned))
    }

    pub fn load(&self, id: &str) -> DbResult<SnapshotFile> {
        let p = self.file(id)?;
        let bytes = crate::platform::read_file(&p)
            .map_err(|_| DbError::config(trs!(STORE_SNAPSHOT_DOESNT_EXIST_MAY_HAVE)))?;
        let mut f = parse(&bytes)?;
        f.meta.id = id.to_owned();
        f.meta.size = bytes.len() as u64;
        Ok(f)
    }

    pub fn rename(&self, id: &str, name: &str) -> DbResult<SnapshotMeta> {
        let _g = self.guard();
        let mut f = self.load(id)?;
        f.meta.name = name.trim().to_owned();
        write_atomic(&self.file(id)?, &to_bytes(&f)?)?;
        let mut list = self.read_index();
        for m in &mut list {
            if m.id == id {
                m.name = f.meta.name.clone();
            }
        }
        self.write_index(&list)?;
        Ok(f.meta)
    }

    pub fn delete(&self, ids: &[String]) -> DbResult<()> {
        let _g = self.guard();
        for id in ids {
            let p = self.file(id)?;
            if p.exists() {
                std::fs::remove_file(p)?;
            }
        }
        let mut list = self.read_index();
        list.retain(|m| !ids.contains(&m.id));
        self.write_index(&list)
    }

    /// Writes the snapshot's document to `path` (the same bytes as kept here).
    pub fn export(&self, id: &str, path: &Path) -> DbResult<()> {
        let f = self.load(id)?;
        let bytes = to_bytes(&f)?;
        std::fs::write(path, bytes)
            .map_err(|e| DbError::config(tr!(STORE_CANT_WRITE_PATH_E, path = path.display(), e)))
    }

    /// Reads an exported file into the store. Keeps its id unless one is taken already.
    pub fn import(&self, path: &Path) -> DbResult<SnapshotMeta> {
        let bytes = crate::platform::read_file(path)
            .map_err(|e| DbError::config(tr!(STORE_CANT_READ_PATH_E, path = path.display(), e)))?;
        let f = parse(&bytes)?;
        let _g = self.guard();
        std::fs::create_dir_all(&self.dir)?;
        let mut meta = f.meta;
        let taken = meta.id.is_empty() || self.file(&meta.id).map(|p| p.exists()).unwrap_or(true);
        if taken {
            meta.id = uuid::Uuid::new_v4().to_string();
        }
        let file = SnapshotFile {
            format: FORMAT.into(),
            version: VERSION,
            meta,
            snapshot: f.snapshot,
        };
        let bytes = to_bytes(&file)?;
        write_atomic(&self.file(&file.meta.id)?, &bytes)?;
        let mut saved = file.meta;
        saved.size = bytes.len() as u64;
        let mut list = self.read_index();
        list.retain(|m| m.id != saved.id);
        list.push(saved.clone());
        self.write_index(&list)?;
        Ok(saved)
    }
}

fn write_atomic(path: &Path, bytes: &[u8]) -> DbResult<()> {
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, bytes)?;
    crate::platform::replace_file(&tmp, path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::design::model::{Column, TableDesign};

    fn snap(tables: &[&str]) -> Snapshot {
        Snapshot {
            kind: Some(DbKind::Postgres),
            database: "app".into(),
            schema: Some("public".into()),
            server_version: "17.2".into(),
            tables: tables
                .iter()
                .map(|n| TableDesign {
                    name: (*n).into(),
                    columns: vec![Column {
                        id: "c1".into(),
                        name: "id".into(),
                        data_type: "integer".into(),
                        nullable: false,
                        ..Default::default()
                    }],
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        }
    }

    fn store() -> (SnapshotStore, PathBuf) {
        let dir = std::env::temp_dir().join(format!("dbclient-snap-{}", uuid::Uuid::new_v4()));
        (SnapshotStore::new(dir.join("schema_snapshots")), dir)
    }

    fn meta(auto: bool, at: i64) -> SnapshotMeta {
        SnapshotMeta {
            conn_id: "c".into(),
            conn_name: "本地".into(),
            created_at: at,
            auto,
            ..Default::default()
        }
    }

    #[test]
    fn save_list_load_rename_delete() {
        let (s, dir) = store();
        let (m, _) = s
            .save(
                SnapshotMeta {
                    name: "上线前".into(),
                    ..meta(false, 10)
                },
                snap(&["a", "b"]),
            )
            .unwrap();
        assert_eq!(m.objects, 2);
        assert_eq!(m.tables, 2);
        assert_eq!(m.database, "app");
        let list = s.list();
        assert_eq!(list.len(), 1);
        assert!(list[0].size > 0);
        assert_eq!(s.load(&m.id).unwrap().snapshot, snap(&["a", "b"]));
        s.rename(&m.id, "  改过的名字 ").unwrap();
        assert_eq!(s.list()[0].name, "改过的名字");
        assert_eq!(s.load(&m.id).unwrap().meta.name, "改过的名字");
        s.delete(std::slice::from_ref(&m.id)).unwrap();
        assert!(s.list().is_empty());
        assert!(s.load(&m.id).is_err());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn only_the_latest_auto_snapshots_of_a_place_are_kept() {
        let (s, dir) = store();
        let (manual, _) = s.save(meta(false, 1), snap(&["m"])).unwrap();
        let mut other = meta(true, 2);
        other.conn_id = "other".into();
        let (other, _) = s.save(other, snap(&["o"])).unwrap();
        let mut ids = Vec::new();
        for i in 0..(AUTO_KEEP as i64 + 5) {
            let (m, _) = s.save(meta(true, 100 + i), snap(&["t"])).unwrap();
            ids.push(m.id);
        }
        let list = s.list();
        let autos: Vec<_> = list.iter().filter(|m| m.auto && m.conn_id == "c").collect();
        assert_eq!(autos.len(), AUTO_KEEP);
        // The newest 20 stay, the five oldest are gone (index and files).
        for id in &ids[..5] {
            assert!(!list.iter().any(|m| &m.id == id));
            assert!(s.load(id).is_err());
        }
        for id in &ids[5..] {
            assert!(list.iter().any(|m| &m.id == id));
        }
        // Manual snapshots and other places are untouched.
        assert!(list.iter().any(|m| m.id == manual.id));
        assert!(list.iter().any(|m| m.id == other.id));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn export_then_import_keeps_the_content() {
        let (s, dir) = store();
        let (m, _) = s
            .save(
                SnapshotMeta {
                    name: "导出".into(),
                    reason: Some("结构同步前".into()),
                    ..meta(true, 5)
                },
                snap(&["x", "y"]),
            )
            .unwrap();
        let path = dir.join("out.dbsnapshot.json");
        s.export(&m.id, &path).unwrap();
        // Into another store (another Mac): same id, same everything.
        let (s2, dir2) = store();
        let got = s2.import(&path).unwrap();
        assert_eq!(got.id, m.id);
        let a = s.load(&m.id).unwrap();
        let b = s2.load(&got.id).unwrap();
        assert_eq!(a, b);
        // Into the same store: a new id, the same content.
        let again = s.import(&path).unwrap();
        assert_ne!(again.id, m.id);
        let c = s.load(&again.id).unwrap();
        assert_eq!(c.snapshot, a.snapshot);
        assert_eq!(
            SnapshotMeta {
                id: m.id.clone(),
                ..c.meta
            },
            a.meta
        );
        let _ = std::fs::remove_dir_all(dir);
        let _ = std::fs::remove_dir_all(dir2);
    }

    #[test]
    fn index_is_rebuilt_from_the_files() {
        let (s, dir) = store();
        let (m, _) = s.save(meta(false, 1), snap(&["a"])).unwrap();
        std::fs::write(s.dir().join("index.json"), b"{broken").unwrap();
        let list = s.list();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].id, m.id);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn foreign_and_future_files_are_refused() {
        assert!(parse(b"{}").unwrap_err().message.contains("不是 DBCubby"));
        assert!(parse(b"not json").is_err());
        let future = format!(r#"{{"format":"{FORMAT}","version":99,"meta":{{}},"snapshot":{{}}}}"#);
        let e = parse(future.as_bytes()).unwrap_err();
        assert!(e.message.contains("更新版本"), "{}", e.message);
    }

    #[test]
    fn ids_cannot_leave_the_directory() {
        let (s, dir) = store();
        assert!(s.load("../../etc/passwd").is_err());
        assert!(s.delete(&["../x".into()]).is_err());
        let _ = std::fs::remove_dir_all(dir);
    }
}
