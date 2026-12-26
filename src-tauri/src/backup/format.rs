//! What is inside a backup file (after decryption and decompression): length-prefixed
//! records. Every record is `u32` length (little endian, of type + payload), one type byte,
//! the payload.
//!
//! ```text
//! Head    JSON  what, where from, when (written first)
//! Table   JSON  a table: columns, DDL, designer model, attachments, partial-rows condition
//! Rows    bin   a batch of that table's rows (driver text / bytes / SQLite storage classes)
//! Coll    JSON  a MongoDB collection: options, indexes
//! Docs    bin   a batch of its documents (BSON, each self-delimited)
//! Keys    JSON  a batch of Redis keys (transfer::redis records) of one database
//! End     JSON  counts, per-table SHA-256, content hash (a file without it is unfinished)
//! ```
//!
//! Reading treats the content as untrusted: lengths, counts, nesting and the total expanded
//! size are all capped, and nothing panics.

use std::fs::File;
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::Path;

use flate2::read::ZlibDecoder;
use flate2::write::ZlibEncoder;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::crypto::{unwrap_io, FileKind, Key, OpenReader, SealWriter};
use super::model::{Content, Origin, Source};
use crate::drivers::DbKind;
use crate::error::{DbError, DbResult};
use crate::value::RawValue;

/// Version of the record layout ([`Head::format`]).
pub const FORMAT: u32 = 1;
/// Largest record accepted.
pub const MAX_RECORD: usize = 64 * 1024 * 1024;
/// Largest total plaintext accepted (also caps a decompression bomb).
pub const MAX_TOTAL: u64 = 64 * 1024 * 1024 * 1024;
/// Largest number of values in one row / rows in one batch.
const MAX_COLS: usize = 10_000;
const MAX_BATCH_ROWS: usize = 1_000_000;
/// JSON nesting allowed in metadata records.
const MAX_DEPTH: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum RecType {
    Head = 1,
    Table = 2,
    Rows = 3,
    Coll = 5,
    Docs = 6,
    Keys = 7,
    End = 9,
}

impl RecType {
    fn from_byte(b: u8) -> Option<Self> {
        Some(match b {
            1 => RecType::Head,
            2 => RecType::Table,
            3 => RecType::Rows,
            5 => RecType::Coll,
            6 => RecType::Docs,
            7 => RecType::Keys,
            9 => RecType::End,
            _ => return None,
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Head {
    pub format: u32,
    pub kind: DbKind,
    pub origin: Origin,
    pub conn_id: String,
    #[serde(default)]
    pub conn_name: String,
    #[serde(default)]
    pub database: Option<String>,
    #[serde(default)]
    pub schema: Option<String>,
    pub created_ms: i64,
    pub source: Source,
    pub content: Content,
    /// What a snapshot of the whole database didn't back up (2.0.0): MariaDB's system-versioned
    /// tables and sequences. Not written when there is none, so such a file is as before;
    /// versions before 2.0.0 skip the field.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub not_backed_up: Vec<NotBackedUp>,
}

/// Objects of one kind a snapshot didn't back up.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct NotBackedUp {
    /// `systemVersioned` (MariaDB tables keeping the history of their rows), `sequence`.
    pub what: String,
    pub names: Vec<String>,
}

/// A column as written (rows have one value per column, in this order).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(rename_all = "camelCase")]
pub struct ColDef {
    pub name: String,
    pub type_name: String,
    /// Generated (computed) columns are read but never written back.
    #[serde(default)]
    pub generated: bool,
    /// PostgreSQL `GENERATED ALWAYS AS IDENTITY`: written with `OVERRIDING SYSTEM VALUE`.
    #[serde(default)]
    pub identity_always: bool,
    /// MySQL FLOAT: the values are whole (the server's own text of a FLOAT keeps six digits
    /// only, so a backup that holds that text loses the rest). Not set in backups made before
    /// 1.15.0.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub exact: bool,
}

/// What else hangs on a table, to keep or rebuild on restore. Statements are the database's
/// own text (`pg_get_*def`, `SHOW CREATE …`, `sqlite_master.sql`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(rename_all = "camelCase")]
pub struct Attach {
    /// `GRANT …` statements (table and column privileges).
    #[serde(default)]
    pub grants: Vec<String>,
    /// PostgreSQL: row level security on / forced.
    #[serde(default)]
    pub rls: bool,
    #[serde(default)]
    pub rls_forced: bool,
    /// `CREATE POLICY …`, by policy name.
    #[serde(default)]
    pub policies: Vec<Named>,
    /// `CREATE TRIGGER …`, by name; `enabled` = fires (PostgreSQL `tgenabled <> 'D'`).
    #[serde(default)]
    pub triggers: Vec<Trigger>,
    /// Foreign keys of other tables that point here: `ALTER TABLE … ADD CONSTRAINT …`.
    #[serde(default)]
    pub inbound_fks: Vec<InboundFk>,
    /// Views that depend on the table (in creation order), with their own grants.
    #[serde(default)]
    pub views: Vec<Named>,
    /// Sequence / AUTO_INCREMENT positions: (sequence name or "" for MySQL / SQLite, value).
    #[serde(default)]
    pub sequences: Vec<(String, i64)>,
    #[serde(default)]
    pub comment: Option<String>,
    /// PostgreSQL publications the table is in (Supabase Realtime).
    #[serde(default)]
    pub publications: Vec<String>,
    /// MySQL engine (restoring in place needs InnoDB).
    #[serde(default)]
    pub engine: Option<String>,
    /// SQLite: the views that read the table (in creation order). Only named, with their text,
    /// in an exported file; a restore doesn't make them. A field of its own (1.16): versions
    /// that don't know it skip it, and [`views`](Self::views) keeps meaning what restores makes.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub views_left_out: Vec<Named>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(rename_all = "camelCase")]
pub struct Named {
    pub name: String,
    pub sql: String,
    #[serde(default)]
    pub extra: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(rename_all = "camelCase")]
pub struct Trigger {
    pub name: String,
    pub sql: String,
    #[serde(default = "yes")]
    pub enabled: bool,
}

fn yes() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(rename_all = "camelCase")]
pub struct InboundFk {
    /// The referencing table (schema-qualified where the database has schemas).
    pub table: String,
    #[serde(default)]
    pub schema: Option<String>,
    pub name: String,
    /// `ALTER TABLE … ADD CONSTRAINT …`
    pub sql: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(rename_all = "camelCase")]
pub struct TableRec {
    #[serde(default)]
    pub schema: Option<String>,
    pub name: String,
    pub columns: Vec<ColDef>,
    /// Key columns used to match rows on restore (primary key, else a non-null unique key).
    #[serde(default)]
    pub key: Vec<String>,
    /// The table's DDL as a dump writes it (CREATE TABLE, indexes, constraints).
    #[serde(default)]
    pub ddl: String,
    /// The designer's model (`design::model::TableDesign`), to compute structure changes.
    #[serde(default)]
    pub design: Option<serde_json::Value>,
    #[serde(default)]
    pub attach: Attach,
    /// Only some rows: the condition they were read with (shown in the list, and restore
    /// never deletes other rows).
    #[serde(default)]
    pub partial: Option<String>,
    /// Structure only (the table was over the size limit or the change only adds things).
    #[serde(default)]
    pub structure_only: bool,
    /// Estimated size in bytes when backed up.
    #[serde(default)]
    pub bytes: u64,
    /// Rows whose key the change replaced (1.15.0): a restore gives them their old key back
    /// instead of adding a second row. Versions before 1.15.0 don't read it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub moved: Vec<Moved>,
    /// The columns the change set in these rows, the key left out (`None`: not known). For
    /// "Run SQL File", whose later statements may change a row whose key it changed before.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sets: Option<Vec<String>>,
    /// PostgreSQL (1.15.1): the tables above this one, and the rows that aren't in the backup.
    /// Codes and names, no text. `None`: another database, or made before 1.15.1.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relation: Option<Relation>,
    /// PostgreSQL (1.15.2): a backslash in a string of the definitions is a character, as with
    /// `standard_conforming_strings = on`. Said only where there is one.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub standard_strings: bool,
    /// MySQL (1.15.2): the defaults in `design` are what they mean, also from MariaDB 10.2.7
    /// and later, which gives them as SQL (`'Perth'`; `NULL` for none). A backup made before
    /// 1.15.2 on such a server holds them as SQL (`restore::old_defaults`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub defaults_as_values: bool,
}

/// See [`TableRec::relation`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(rename_all = "camelCase")]
pub struct Relation {
    /// Its rows are in its partitions, backed up as tables of their own.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub partitioned: bool,
    /// The tables it is a partition or child table of.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub parents: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub left_out: Vec<LeftOut>,
}

/// Rows a backup doesn't have.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(rename_all = "camelCase")]
pub struct LeftOut {
    /// `foreignTable`: partitions or child tables that are foreign tables; `rowSecurity`: row
    /// level security kept the account from seeing every row, so only the structure is saved.
    pub why: String,
    pub tables: Vec<String>,
}

/// A row's key before and after the change (values in the order of [`TableRec::key`]).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(rename_all = "camelCase")]
pub struct Moved {
    pub from: Vec<KeyVal>,
    pub to: Vec<KeyVal>,
    /// The other columns the change set in this row: everything else must still be as in the
    /// backup for a restore to take the row under the new key for the same row. `None`: not
    /// known, so it isn't.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub set: Option<Vec<String>>,
}

/// A key value as JSON. Floats and bytes aren't kept (such a key isn't followed).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub enum KeyVal {
    Text(String),
    Int(i64),
}

impl KeyVal {
    pub fn text(&self) -> String {
        match self {
            KeyVal::Text(s) => s.clone(),
            KeyVal::Int(i) => i.to_string(),
        }
    }
    /// This value, stored the way `other` is where it can be (grid saves have keys as text).
    pub fn like(&self, other: &KeyVal) -> KeyVal {
        match (self, other) {
            (KeyVal::Text(s), KeyVal::Int(_)) => s.parse().map_or_else(|_| self.clone(), KeyVal::Int),
            (KeyVal::Int(i), KeyVal::Text(_)) => KeyVal::Text(i.to_string()),
            _ => self.clone(),
        }
    }
    pub fn of(values: &[RawValue]) -> Option<Vec<KeyVal>> {
        values
            .iter()
            .map(|v| match v {
                RawValue::Text(s) => Some(KeyVal::Text(s.clone())),
                RawValue::Int(i) => Some(KeyVal::Int(*i)),
                _ => None,
            })
            .collect()
    }
    pub fn raw(values: &[KeyVal]) -> Vec<RawValue> {
        values
            .iter()
            .map(|v| match v {
                KeyVal::Text(s) => RawValue::Text(s.clone()),
                KeyVal::Int(i) => RawValue::Int(*i),
            })
            .collect()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(rename_all = "camelCase")]
pub struct CollRec {
    pub database: String,
    pub name: String,
    /// `listCollections` options (relaxed Extended JSON).
    #[serde(default)]
    pub options: serde_json::Value,
    /// Index specs (relaxed Extended JSON), `_id_` left out.
    #[serde(default)]
    pub indexes: Vec<serde_json::Value>,
    #[serde(default)]
    pub structure_only: bool,
    #[serde(default)]
    pub partial: Option<String>,
    #[serde(default)]
    pub bytes: u64,
    /// Made before documents were put back one by one: undoing puts them back the same way
    /// instead of swapping the collection (1.15.0; older versions swap it).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub in_place: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(rename_all = "camelCase")]
pub struct KeysRec {
    pub db: u32,
    /// `transfer::redis::encode_record` lines.
    pub lines: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(rename_all = "camelCase")]
pub struct TableCount {
    /// `schema.name`, collection, or `db<N>` for Redis.
    pub name: String,
    pub rows: u64,
    pub sha256: String,
    #[serde(default)]
    pub structure_only: bool,
    #[serde(default)]
    pub partial: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relation: Option<Relation>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(rename_all = "camelCase")]
pub struct End {
    pub records: u64,
    pub tables: Vec<TableCount>,
    /// SHA-256 of every record but Head and End: equal content → same backup.
    pub content_hash: String,
}

/// The table being written / read: name, rows, checksum, flags.
struct Open {
    name: String,
    rows: u64,
    hash: Sha256,
    structure_only: bool,
    partial: bool,
    relation: Option<Relation>,
}

impl Open {
    fn new(name: String, structure_only: bool, partial: bool) -> Self {
        Open { name, rows: 0, hash: Sha256::new(), structure_only, partial, relation: None }
    }
    fn of(name: String, t: &TableRec) -> Self {
        Open { relation: t.relation.clone(), ..Open::new(name, t.structure_only, t.partial.is_some()) }
    }
    fn count(self) -> TableCount {
        TableCount {
            name: self.name,
            rows: self.rows,
            sha256: hex(&self.hash.finalize()),
            structure_only: self.structure_only,
            partial: self.partial,
            relation: self.relation,
        }
    }
}

fn hex(d: &[u8]) -> String {
    d.iter().map(|b| format!("{b:02x}")).collect()
}

fn bad(detail: impl Into<String>) -> DbError {
    DbError::query(tr!(BACKUP_RECORD_BAD, detail = detail.into())).with_code("BACKUP_DAMAGED")
}

// ---------------------------------------------------------------------------------------
// Row encoding: u32 rows; per row u32 values; per value tag + data.
// ---------------------------------------------------------------------------------------

pub fn encode_rows(rows: &[Vec<RawValue>], out: &mut Vec<u8>) {
    out.extend_from_slice(&(rows.len() as u32).to_le_bytes());
    for row in rows {
        out.extend_from_slice(&(row.len() as u32).to_le_bytes());
        for v in row {
            match v {
                RawValue::Null => out.push(0),
                RawValue::Text(s) => {
                    out.push(1);
                    out.extend_from_slice(&(s.len() as u32).to_le_bytes());
                    out.extend_from_slice(s.as_bytes());
                }
                RawValue::Bytes(b) => {
                    out.push(2);
                    out.extend_from_slice(&(b.len() as u32).to_le_bytes());
                    out.extend_from_slice(b);
                }
                RawValue::Int(i) => {
                    out.push(3);
                    out.extend_from_slice(&i.to_le_bytes());
                }
                RawValue::Real(f) => {
                    out.push(4);
                    out.extend_from_slice(&f.to_bits().to_le_bytes());
                }
            }
        }
    }
}

struct Cur<'a> {
    b: &'a [u8],
    at: usize,
}

impl<'a> Cur<'a> {
    fn take(&mut self, n: usize) -> DbResult<&'a [u8]> {
        let end = self.at.checked_add(n).ok_or_else(|| bad("length"))?;
        let s = self.b.get(self.at..end).ok_or_else(|| bad("short row data"))?;
        self.at = end;
        Ok(s)
    }
    fn u8(&mut self) -> DbResult<u8> {
        self.take(1)?.first().copied().ok_or_else(|| bad("short"))
    }
    fn u32(&mut self) -> DbResult<u32> {
        let s = self.take(4)?;
        let mut a = [0u8; 4];
        a.copy_from_slice(s);
        Ok(u32::from_le_bytes(a))
    }
    fn u64(&mut self) -> DbResult<u64> {
        let s = self.take(8)?;
        let mut a = [0u8; 8];
        a.copy_from_slice(s);
        Ok(u64::from_le_bytes(a))
    }
}

pub fn decode_rows(b: &[u8]) -> DbResult<Vec<Vec<RawValue>>> {
    let mut c = Cur { b, at: 0 };
    let n = c.u32()? as usize;
    if n > MAX_BATCH_ROWS {
        return Err(bad("too many rows"));
    }
    // Every row needs at least 4 bytes: a lying count can't make us allocate much.
    let mut rows = Vec::with_capacity(n.min(b.len() / 4 + 1));
    for _ in 0..n {
        let w = c.u32()? as usize;
        if w > MAX_COLS {
            return Err(bad("too many columns"));
        }
        let mut row = Vec::with_capacity(w.min(b.len().saturating_sub(c.at) + 1));
        for _ in 0..w {
            row.push(match c.u8()? {
                0 => RawValue::Null,
                1 => {
                    let l = c.u32()? as usize;
                    let s = c.take(l)?;
                    RawValue::Text(
                        String::from_utf8(s.to_vec()).map_err(|_| bad("text is not UTF-8"))?,
                    )
                }
                2 => {
                    let l = c.u32()? as usize;
                    RawValue::Bytes(c.take(l)?.to_vec())
                }
                3 => RawValue::Int(c.u64()? as i64),
                4 => RawValue::Real(f64::from_bits(c.u64()?)),
                _ => return Err(bad("unknown value tag")),
            });
        }
        rows.push(row);
    }
    if c.at != b.len() {
        return Err(bad("extra bytes after rows"));
    }
    Ok(rows)
}

/// Splits concatenated BSON documents (each starts with its own i32 length).
pub fn split_docs(b: &[u8]) -> DbResult<Vec<&[u8]>> {
    let mut out = Vec::new();
    let mut at = 0usize;
    while at < b.len() {
        let len_bytes = b.get(at..at + 4).ok_or_else(|| bad("short document"))?;
        let mut a = [0u8; 4];
        a.copy_from_slice(len_bytes);
        let len = i32::from_le_bytes(a);
        if len < 5 {
            return Err(bad("document length"));
        }
        let end = at.checked_add(len as usize).ok_or_else(|| bad("length"))?;
        out.push(b.get(at..end).ok_or_else(|| bad("short document"))?);
        at = end;
    }
    Ok(out)
}

/// JSON with a nesting cap (serde_json's own recursion limit is 128; ours is lower, and
/// checked before deserializing into types).
pub fn parse_json<T: for<'de> Deserialize<'de>>(b: &[u8]) -> DbResult<T> {
    let mut depth = 0usize;
    let mut max = 0usize;
    let mut in_str = false;
    let mut esc = false;
    for &c in b {
        if in_str {
            if esc {
                esc = false;
            } else if c == b'\\' {
                esc = true;
            } else if c == b'"' {
                in_str = false;
            }
            continue;
        }
        match c {
            b'"' => in_str = true,
            b'{' | b'[' => {
                depth += 1;
                max = max.max(depth);
            }
            b'}' | b']' => depth = depth.saturating_sub(1),
            _ => {}
        }
    }
    if max > MAX_DEPTH {
        return Err(bad("nested too deeply"));
    }
    serde_json::from_slice(b).map_err(|e| bad(e.to_string()))
}

// ---------------------------------------------------------------------------------------
// Writer
// ---------------------------------------------------------------------------------------

/// Writes one backup file: records → zlib → sealed chunks → file.
pub struct Writer {
    out: Option<ZlibEncoder<SealWriter<BufWriter<File>>>>,
    path: String,
    records: u64,
    content: Sha256,
    table: Option<Open>,
    tables: Vec<TableCount>,
    /// The database the head names (SQL backups): every table must be in it.
    home: Option<(DbKind, Option<String>)>,
    /// Plaintext bytes written (before compression).
    pub plain_bytes: u64,
    /// A table in it can't be rolled back (MySQL: not InnoDB, or it didn't say).
    pub no_rollback: bool,
}

impl Writer {
    pub fn create(path: &Path, key: &Key) -> DbResult<Self> {
        let p = path.display().to_string();
        let file = open_new(path).map_err(|e| unwrap_io(e, &p))?;
        let seal = SealWriter::new(BufWriter::with_capacity(256 * 1024, file), FileKind::Backup, key)?;
        Ok(Self {
            out: Some(ZlibEncoder::new(seal, flate2::Compression::fast())),
            path: p,
            records: 0,
            content: Sha256::new(),
            table: None,
            tables: Vec::new(),
            home: None,
            plain_bytes: 0,
            no_rollback: false,
        })
    }

    fn raw(&mut self, t: RecType, payload: &[u8]) -> DbResult<()> {
        if payload.len() + 1 > MAX_RECORD {
            return Err(DbError::query(tr!(BACKUP_RECORD_TOO_LARGE, size = payload.len())));
        }
        let out = self.out.as_mut().ok_or_else(|| DbError::internal("backup writer closed"))?;
        let len = (payload.len() + 1) as u32;
        let r = out
            .write_all(&len.to_le_bytes())
            .and_then(|_| out.write_all(&[t as u8]))
            .and_then(|_| out.write_all(payload));
        r.map_err(|e| unwrap_io(e, &self.path))?;
        self.records += 1;
        self.plain_bytes += payload.len() as u64 + 5;
        if !matches!(t, RecType::Head | RecType::End) {
            self.content.update([t as u8]);
            self.content.update((payload.len() as u64).to_le_bytes());
            self.content.update(payload);
            // Per-table hashes cover the data records only (the table's own record is in the
            // file hash), so writer and reader agree on which table a record belongs to.
            if matches!(t, RecType::Rows | RecType::Docs | RecType::Keys) {
                if let Some(o) = self.table.as_mut() {
                    o.hash.update([t as u8]);
                    o.hash.update(payload);
                }
            }
        }
        Ok(())
    }

    fn json<T: Serialize>(&mut self, t: RecType, v: &T) -> DbResult<()> {
        let b = serde_json::to_vec(v).map_err(|e| DbError::internal(e.to_string()))?;
        self.raw(t, &b)
    }

    pub fn head(&mut self, h: &Head) -> DbResult<()> {
        self.home = Some((h.kind, h.database.clone()));
        self.json(RecType::Head, h)
    }

    fn close_table(&mut self) {
        if let Some(o) = self.table.take() {
            self.tables.push(o.count());
        }
    }

    /// Starts a table (closes the one before). `database`: where its rows were read. A backup
    /// is restored into the one database its head names, and a record has no database of its
    /// own (1.14.0 would ignore one and write the rows into a table of the same name), so a
    /// table of another database fails the whole backup, whatever the planning before it said.
    pub fn table(&mut self, t: &TableRec, database: &str) -> DbResult<()> {
        let other = match &self.home {
            None => true,
            // Only the main file: attached files and temporary tables are gone with the session.
            Some((DbKind::Sqlite, _)) => !database.is_empty() && !database.eq_ignore_ascii_case("main"),
            Some((DbKind::Mysql, home)) => home.as_deref().unwrap_or_default() != database,
            Some((_, home)) => home.as_deref().is_some_and(|h| !h.is_empty() && !database.is_empty() && h != database),
        };
        if other {
            return Err(DbError::query(tr!(BACKUP_OTHER_DATABASE, table = t.name.as_str(), database)).with_code("BACKUP_OTHER_DATABASE"));
        }
        self.close_table();
        let innodb = t.attach.engine.as_deref().is_some_and(|e| e.eq_ignore_ascii_case("InnoDB"));
        self.no_rollback |= matches!(self.home, Some((DbKind::Mysql, _))) && !innodb;
        let name = match &t.schema {
            Some(s) => format!("{s}.{}", t.name),
            None => t.name.clone(),
        };
        self.table = Some(Open::of(name, t));
        self.json(RecType::Table, t)
    }

    pub fn rows(&mut self, rows: &[Vec<RawValue>]) -> DbResult<()> {
        // Split so that no record goes over ~1 MiB of payload.
        let mut start = 0;
        while start < rows.len() {
            let mut buf = Vec::new();
            let mut end = start;
            let mut size = 0usize;
            while end < rows.len() && (end == start || size < 1024 * 1024) {
                size += rows.get(end).map(|r| row_size(r)).unwrap_or(0);
                end += 1;
            }
            encode_rows(rows.get(start..end).unwrap_or_default(), &mut buf);
            self.raw(RecType::Rows, &buf)?;
            if let Some(o) = self.table.as_mut() {
                o.rows += (end - start) as u64;
            }
            start = end;
        }
        Ok(())
    }

    pub fn coll(&mut self, c: &CollRec) -> DbResult<()> {
        self.close_table();
        self.table = Some(Open::new(format!("{}.{}", c.database, c.name), c.structure_only, c.partial.is_some()));
        self.json(RecType::Coll, c)
    }

    /// BSON documents, concatenated.
    pub fn docs(&mut self, docs: &[Vec<u8>]) -> DbResult<()> {
        let mut buf = Vec::new();
        let mut count = 0u64;
        for d in docs {
            if !buf.is_empty() && buf.len() + d.len() > 1024 * 1024 {
                self.raw(RecType::Docs, &buf)?;
                buf.clear();
            }
            buf.extend_from_slice(d);
            count += 1;
        }
        if !buf.is_empty() {
            self.raw(RecType::Docs, &buf)?;
        }
        if let Some(o) = self.table.as_mut() {
            o.rows += count;
        }
        Ok(())
    }

    /// Redis databases are grouped by the `db` of their records (counts under `db<N>`); a
    /// group starts with its first record, as the reader sees it.
    pub fn keys_db(&mut self, _db: u32) {}

    pub fn keys(&mut self, k: &KeysRec) -> DbResult<()> {
        let n = k.lines.len() as u64;
        let name = format!("db{}", k.db);
        if self.table.as_ref().map(|t| &t.name) != Some(&name) {
            self.close_table();
            self.table = Some(Open::new(name, false, false));
        }
        self.json(RecType::Keys, k)?;
        if let Some(o) = self.table.as_mut() {
            o.rows += n;
        }
        Ok(())
    }

    /// Writes End, finishes compression and sealing, and syncs the file to disk.
    pub fn finish(mut self) -> DbResult<End> {
        self.close_table();
        let content_hash = hex(&std::mem::replace(&mut self.content, Sha256::new()).finalize());
        let end = End {
            records: self.records + 1,
            tables: std::mem::take(&mut self.tables),
            content_hash,
        };
        self.json(RecType::End, &end)?;
        let out = self.out.take().ok_or_else(|| DbError::internal("backup writer closed"))?;
        let p = self.path.clone();
        let seal = out.finish().map_err(|e| unwrap_io(e, &p))?;
        let buf = seal.finish().map_err(|e| unwrap_io(e, &p))?;
        let file = buf.into_inner().map_err(|e| unwrap_io(e.into_error(), &p))?;
        file.sync_all().map_err(|e| unwrap_io(e, &p))?;
        Ok(end)
    }
}

fn row_size(r: &[RawValue]) -> usize {
    r.iter()
        .map(|v| match v {
            RawValue::Text(s) => s.len() + 5,
            RawValue::Bytes(b) => b.len() + 5,
            _ => 9,
        })
        .sum::<usize>()
        + 4
}

/// Creates a new file (never follows or replaces an existing one), mode 0600.
pub fn open_new(path: &Path) -> std::io::Result<File> {
    crate::platform::create_private(path)
}

// ---------------------------------------------------------------------------------------
// Reader
// ---------------------------------------------------------------------------------------

/// One record read back.
pub enum Rec {
    Head(Box<Head>),
    Table(Box<TableRec>),
    Rows(Vec<Vec<RawValue>>),
    Coll(CollRec),
    Docs(Vec<u8>),
    Keys(KeysRec),
    End(End),
}

/// Reads a backup file record by record, verifying as it goes; [`Reader::next`] gives `None`
/// only after End was read and nothing follows.
pub struct Reader {
    inp: ZlibDecoder<OpenReader<BufReader<File>>>,
    path: String,
    total: u64,
    ended: bool,
    content: Sha256,
    table: Option<Open>,
    tables: Vec<TableCount>,
    records: u64,
}

impl Reader {
    pub fn open(path: &Path, key: &Key) -> DbResult<Self> {
        let p = path.display().to_string();
        let file = File::open(path).map_err(|e| unwrap_io(e, &p))?;
        let open = OpenReader::new(BufReader::with_capacity(256 * 1024, file), FileKind::Backup, key)?;
        Ok(Self {
            inp: ZlibDecoder::new(open),
            path: p,
            total: 0,
            ended: false,
            content: Sha256::new(),
            table: None,
            tables: Vec::new(),
            records: 0,
        })
    }

    fn fill(&mut self, buf: &mut [u8]) -> DbResult<bool> {
        let mut done = 0;
        while done < buf.len() {
            let rest = buf.get_mut(done..).unwrap_or_default();
            match self.inp.read(rest) {
                Ok(0) => {
                    return if done == 0 {
                        Ok(false)
                    } else {
                        Err(DbError::query(trs!(BACKUP_TRUNCATED)).with_code("BACKUP_DAMAGED"))
                    };
                }
                Ok(n) => done += n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => {
                    let db = unwrap_io(e, &self.path);
                    // zlib errors on damaged data that still authenticated can't happen; any
                    // other io error is reported as is.
                    return Err(db);
                }
            }
        }
        self.total += buf.len() as u64;
        if self.total > MAX_TOTAL {
            return Err(DbError::query(trs!(BACKUP_TOO_EXPANDED)).with_code("BACKUP_DAMAGED"));
        }
        Ok(true)
    }

    fn close_table(&mut self) {
        if let Some(o) = self.table.take() {
            self.tables.push(o.count());
        }
    }

    #[allow(clippy::should_implement_trait)]
    pub fn next(&mut self) -> DbResult<Option<Rec>> {
        let mut len = [0u8; 4];
        if !self.fill(&mut len)? {
            return if self.ended {
                Ok(None)
            } else {
                Err(DbError::query(trs!(BACKUP_TRUNCATED)).with_code("BACKUP_DAMAGED"))
            };
        }
        if self.ended {
            return Err(DbError::query(trs!(BACKUP_TRAILING)).with_code("BACKUP_DAMAGED"));
        }
        let len = u32::from_le_bytes(len) as usize;
        if len == 0 || len > MAX_RECORD {
            return Err(DbError::query(tr!(BACKUP_RECORD_TOO_LARGE, size = len)).with_code("BACKUP_DAMAGED"));
        }
        let mut body = vec![0u8; len];
        if !self.fill(&mut body)? {
            return Err(DbError::query(trs!(BACKUP_TRUNCATED)).with_code("BACKUP_DAMAGED"));
        }
        let (tb, payload) = body.split_first().ok_or_else(|| bad("empty record"))?;
        let t = RecType::from_byte(*tb).ok_or_else(|| bad("unknown record type"))?;
        self.records += 1;
        if !matches!(t, RecType::Head | RecType::End) {
            self.content.update([*tb]);
            self.content.update((payload.len() as u64).to_le_bytes());
            self.content.update(payload);
        }
        let tb = *tb;
        Ok(Some(match t {
            RecType::Head => {
                let h: Head = parse_json(payload)?;
                if h.format > FORMAT {
                    return Err(DbError::query(tr!(BACKUP_NEWER_FORMAT, version = h.format)));
                }
                Rec::Head(Box::new(h))
            }
            RecType::Table => {
                let tr: TableRec = parse_json(payload)?;
                self.close_table();
                let name = match &tr.schema {
                    Some(s) => format!("{s}.{}", tr.name),
                    None => tr.name.clone(),
                };
                self.table = Some(Open::of(name, &tr));
                Rec::Table(Box::new(tr))
            }
            RecType::Rows => {
                let rows = decode_rows(payload)?;
                if let Some(o) = self.table.as_mut() {
                    o.rows += rows.len() as u64;
                    o.hash.update([tb]);
                    o.hash.update(payload);
                }
                Rec::Rows(rows)
            }
            RecType::Coll => {
                let c: CollRec = parse_json(payload)?;
                self.close_table();
                self.table = Some(Open::new(format!("{}.{}", c.database, c.name), c.structure_only, c.partial.is_some()));
                Rec::Coll(c)
            }
            RecType::Docs => {
                let n = split_docs(payload)?.len() as u64;
                if let Some(o) = self.table.as_mut() {
                    o.rows += n;
                    o.hash.update([tb]);
                    o.hash.update(payload);
                }
                Rec::Docs(payload.to_vec())
            }
            RecType::Keys => {
                let k: KeysRec = parse_json(payload)?;
                let name = format!("db{}", k.db);
                if self.table.as_ref().map(|t| &t.name) != Some(&name) {
                    self.close_table();
                    self.table = Some(Open::new(name, false, false));
                }
                if let Some(o) = self.table.as_mut() {
                    o.rows += k.lines.len() as u64;
                    o.hash.update([tb]);
                    o.hash.update(payload);
                }
                Rec::Keys(k)
            }
            RecType::End => {
                let e: End = parse_json(payload)?;
                self.close_table();
                self.ended = true;
                let hash = hex(&std::mem::replace(&mut self.content, Sha256::new()).finalize());
                if e.content_hash != hash || e.records != self.records || e.tables != self.tables {
                    return Err(DbError::query(trs!(BACKUP_COUNTS_DIFFER))
                    .with_code("BACKUP_DAMAGED"));
                }
                Rec::End(e)
            }
        }))
    }

    /// Reads to the end, checking everything; returns Head and End.
    pub fn verify(mut self) -> DbResult<(Head, End)> {
        let mut head = None;
        let mut end = None;
        while let Some(r) = self.next()? {
            match r {
                Rec::Head(h) => {
                    if head.is_some() {
                        return Err(bad("two heads"));
                    }
                    head = Some(*h)
                }
                Rec::End(e) => end = Some(e),
                _ => {
                    if head.is_none() {
                        return Err(bad("records before the head"));
                    }
                }
            }
        }
        match (head, end) {
            (Some(h), Some(e)) => Ok((h, e)),
            _ => Err(bad("missing head or end")),
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    #[test]
    fn rows_round_trip_and_bad_input() {
        let rows = vec![
            vec![RawValue::Null, RawValue::Text("é😀".into()), RawValue::Bytes(vec![0, 255])],
            vec![RawValue::Int(i64::MIN), RawValue::Real(-0.5), RawValue::Text(String::new())],
        ];
        let mut b = Vec::new();
        encode_rows(&rows, &mut b);
        assert_eq!(decode_rows(&b).unwrap(), rows);
        for cut in 0..b.len() {
            assert!(decode_rows(&b[..cut]).is_err());
        }
        let mut lying = Vec::new();
        lying.extend_from_slice(&999_999u32.to_le_bytes());
        assert!(decode_rows(&lying).is_err());
    }

    #[test]
    fn two_tables_verify() {
        let dir = std::env::temp_dir().join(format!("n112_fmt_{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let key = crate::backup::crypto::Key::from_bytes([7; 32]);
        let path = dir.join("a.dbcbak");
        let mut w = Writer::create(&path, &key).unwrap();
        w.head(&Head {
            format: FORMAT,
            kind: DbKind::Sqlite,
            origin: Default::default(),
            conn_id: "c".into(),
            conn_name: String::new(),
            database: None,
            schema: None,
            created_ms: 0,
            source: crate::backup::model::Source::Snapshot { manual: true },
            content: crate::backup::model::Content::Full,
            not_backed_up: Vec::new(),
        })
        .unwrap();
        for name in ["a", "b"] {
            w.table(&TableRec { name: name.into(), ..Default::default() }, "main").unwrap();
            w.rows(&[vec![RawValue::Int(1)], vec![RawValue::Text(name.into())]]).unwrap();
        }
        w.keys_db(0);
        w.keys(&KeysRec { db: 0, lines: vec!["x".into()] }).unwrap();
        let end = w.finish().unwrap();
        let (_, read) = Reader::open(&path, &key).unwrap().verify().unwrap();
        assert_eq!(read, end);
        assert_eq!(read.tables.len(), 3);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A table of another database than the head's is refused, whoever
    /// writes it.
    #[test]
    fn one_database_per_backup() {
        let dir = std::env::temp_dir().join(format!("n115_fmt_{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let key = crate::backup::crypto::Key::from_bytes([7; 32]);
        for (i, (kind, home, ok, no)) in [
            (DbKind::Sqlite, None, vec!["", "main", "MAIN"], vec!["x", "temp"]),
            (DbKind::Mysql, Some("shop"), vec!["shop"], vec!["other", "Shop", ""]),
            (DbKind::Postgres, Some("shop"), vec!["shop", ""], vec!["other"]),
        ]
        .into_iter()
        .enumerate()
        {
            let mut w = Writer::create(&dir.join(format!("{i}.dbcbak")), &key).unwrap();
            let t = TableRec { name: "t".into(), ..Default::default() };
            assert_eq!(w.table(&t, "main").unwrap_err().code.as_deref(), Some("BACKUP_OTHER_DATABASE"), "no head yet");
            w.head(&Head {
                format: FORMAT,
                kind,
                origin: Default::default(),
                conn_id: "c".into(),
                conn_name: String::new(),
                database: home.map(str::to_owned),
                schema: None,
                created_ms: 0,
                source: crate::backup::model::Source::Snapshot { manual: true },
                content: crate::backup::model::Content::Full,
                not_backed_up: Vec::new(),
            })
            .unwrap();
            for d in ok {
                w.table(&t, d).unwrap_or_else(|e| panic!("{kind:?} {d}: {e}"));
            }
            for d in no {
                assert_eq!(w.table(&t, d).unwrap_err().code.as_deref(), Some("BACKUP_OTHER_DATABASE"), "{kind:?} {d}");
            }
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn deep_json_is_refused() {
        let deep = "[".repeat(100) + &"]".repeat(100);
        assert!(parse_json::<serde_json::Value>(deep.as_bytes()).is_err());
        assert!(parse_json::<serde_json::Value>(b"[[1]]").is_ok());
    }

    #[test]
    fn docs_split() {
        let d = mongodb::bson::to_vec(&mongodb::bson::doc! {"a": 1}).unwrap();
        let mut b = d.clone();
        b.extend_from_slice(&d);
        assert_eq!(split_docs(&b).unwrap().len(), 2);
        assert!(split_docs(&b[..b.len() - 1]).is_err());
        assert!(split_docs(&[1, 0, 0, 0]).is_err());
    }
}

#[cfg(test)]
mod views_left_out_tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    /// A backup made before the field reads as before; one made with it reads in a version that
    /// doesn't know it (serde skips fields it doesn't know), its views kept apart.
    #[test]
    fn old_and_new_backups_read_both_ways() {
        let old: Attach = serde_json::from_str(r#"{"grants":[],"views":[]}"#).unwrap();
        assert!(old.views_left_out.is_empty());
        let mut a = Attach::default();
        a.views_left_out.push(Named { name: "v".into(), sql: "CREATE VIEW v AS SELECT 1".into(), extra: Vec::new() });
        let text = serde_json::to_string(&a).unwrap();
        assert!(text.contains("viewsLeftOut") && text.contains(r#""views":[]"#), "{text}");
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        #[allow(dead_code)]
        struct Before {
            #[serde(default)]
            views: Vec<Named>,
        }
        let before: Before = serde_json::from_str(&text).unwrap();
        assert!(before.views.is_empty(), "nothing for an older restore to make");
        assert!(!serde_json::to_string(&Attach::default()).unwrap().contains("viewsLeftOut"));
    }
}

#[cfg(test)]
mod not_backed_up_tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    fn head(not_backed_up: Vec<NotBackedUp>) -> Head {
        Head {
            format: FORMAT,
            kind: DbKind::Mysql,
            origin: Default::default(),
            conn_id: "c".into(),
            conn_name: "shop".into(),
            database: Some("app".into()),
            schema: None,
            created_ms: 1,
            source: crate::backup::model::Source::Snapshot { manual: false },
            content: crate::backup::model::Content::Full,
            not_backed_up,
        }
    }

    fn lost() -> Vec<NotBackedUp> {
        vec![
            NotBackedUp { what: "systemVersioned".into(), names: vec!["vt".into()] },
            NotBackedUp { what: "sequence".into(), names: vec!["s1".into()] },
        ]
    }

    /// A database without system-versioned tables or sequences is written as before 2.0.0: the
    /// head has no such field. One with them reads back as written.
    #[test]
    fn written_only_when_something_was_left_out() {
        let plain = serde_json::to_value(head(Vec::new())).unwrap();
        assert!(plain.get("notBackedUp").is_none(), "{plain}");
        let with = serde_json::to_string(&head(lost())).unwrap();
        assert!(with.contains(r#""notBackedUp":[{"what":"systemVersioned","names":["vt"]},{"what":"sequence","names":["s1"]}]"#), "{with}");
        assert_eq!(serde_json::from_str::<Head>(&with).unwrap(), head(lost()));
        // A head written before 2.0.0 reads with nothing left out.
        let old = serde_json::to_string(&head(Vec::new())).unwrap();
        assert!(serde_json::from_str::<Head>(&old).unwrap().not_backed_up.is_empty());
    }

    /// 1.18.0's head and list entry (the same fields without this one, and no rule against
    /// fields they don't know) read a 2.0.0 backup that has it as one that hasn't.
    #[test]
    fn a_version_before_reads_it() {
        #[derive(Debug, PartialEq, Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Before {
            format: u32,
            kind: DbKind,
            conn_id: String,
            #[serde(default)]
            database: Option<String>,
            created_ms: i64,
            source: crate::backup::model::Source,
            content: crate::backup::model::Content,
        }
        let with: Before = serde_json::from_str(&serde_json::to_string(&head(lost())).unwrap()).unwrap();
        let without: Before = serde_json::from_str(&serde_json::to_string(&head(Vec::new())).unwrap()).unwrap();
        assert_eq!(with, without);
        // Every other field as it was: the field is all that differs.
        let mut a = serde_json::to_value(head(lost())).unwrap();
        a.as_object_mut().unwrap().remove("notBackedUp");
        assert_eq!(a, serde_json::to_value(head(Vec::new())).unwrap());
    }
}
