//! Restoring tables from a backup (PostgreSQL, MySQL, SQLite): the preview the user must
//! see first, and the restore itself.
//!
//! The table is kept whenever it is still there: rows are merged by key from a temporary
//! table (rows added after the backup stay unless the user asks to delete them; a backup of
//! some rows only never deletes anything), the structure is altered back (PostgreSQL) or the
//! table rebuilt in the same transaction (SQLite) or swapped in with one RENAME (MySQL, when
//! the structure changed). What hangs on the table (grants, policies, triggers, foreign keys
//! of other tables, views, sequences) is kept, and what the backup has but the database lost
//! is rebuilt. Before anything changes, the tables about to be overwritten are backed up
//! ("before restore") in the same transaction, so the restore can be undone exactly.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::capture::{self, Tbl, SQLITE_ROWID};
use super::follow::{self, Edge, Graph, Hit, OutFk};
use super::scope::RowSel;
use super::format::{Attach, KeyVal, Moved, Rec, TableRec};
use super::model::{Content, Entry, Origin, Source};
use super::rowids;
use super::spread;
use super::Backups;
use crate::design::model::TableDesign;
use crate::drivers::{DbKind, RelationalConnection};
use crate::error::{DbError, DbResult};
use crate::transfer::dump::{get, query};
use crate::transfer::sqlgen::{literal, quote, string_literal};
use crate::transfer::value::{from_raw, XType};
use crate::value::{RawValue, RowBatch};

/// Managed schemas of hosted services: their data is in snapshots, but restoring them is not
/// selected by default.
pub const MANAGED_SCHEMAS: &[&str] = &[
    "auth", "storage", "realtime", "supabase_functions", "supabase_migrations", "vault", "graphql",
    "graphql_public", "pgsodium", "pgsodium_masks", "net", "extensions", "cron", "_realtime",
    "neon_auth",
];

/// Rows compared per preview before giving up ("not all counted").
const COUNT_ROWS: u64 = 2_000_000;
const COUNT_TIME: Duration = Duration::from_secs(5);
/// Rough restore speed for the lock-time estimate (rows per second).
const ROWS_PER_SEC: u64 = 50_000;
/// Rows per INSERT statement into the temporary table, and bytes before one is sent anyway.
const BATCH_ROWS: usize = 500;
const BATCH_BYTES: usize = 1 << 20;

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Request {
    pub entry_id: String,
    /// The backup's connection (its catalog).
    pub backup_conn_id: String,
    /// The connection to restore into.
    pub conn_id: String,
    #[serde(default)]
    pub database: Option<String>,
    /// Tables to restore, as `schema.name` / `name`; empty = the default selection.
    #[serde(default)]
    pub tables: Vec<String>,
    /// Restore as new tables (`<name>_restored_<time>`), the originals untouched.
    #[serde(default)]
    pub as_new: bool,
    /// Delete the rows added after the backup (never in a table whose backup has only some rows).
    #[serde(default)]
    pub delete_new_rows: bool,
    /// The typed name, when the preview asked for one.
    #[serde(default)]
    pub confirm: Option<String>,
    /// Redis: also restore keys whose time to live ran out since the backup.
    #[serde(default)]
    pub include_expired: bool,
    /// How many new rows the user confirmed would be deleted: a fresh preview must say the
    /// same number (see [`check_rows_confirmed`]).
    #[serde(default)]
    pub confirm_rows: Option<u64>,
    /// The user confirmed that new rows go and nobody could count how many.
    #[serde(default)]
    pub confirm_uncounted: bool,
}

/// Tables whose new rows `preview` would delete: the selected ones when asked to (a backup of
/// some rows can't tell which others are new), and always the ones without a key (put back whole).
fn losing(preview: &Preview) -> impl Iterator<Item = &TablePreview> {
    preview.tables.iter().filter(|t| t.selected && (preview.delete_new_rows && t.partial.is_none() || t.replaces_all))
}

/// The new rows `preview` would delete.
pub fn rows_to_delete(preview: &Preview) -> u64 {
    losing(preview).map(|t| t.new_rows.unwrap_or(0)).sum()
}

/// A restore that deletes rows added after the backup says how many first, and the number the
/// user confirmed must be what a fresh preview says; without that number, or with another one,
/// nothing is changed.
pub fn check_rows_confirmed(req: &Request, preview: &Preview) -> DbResult<()> {
    let expected = rows_to_delete(preview);
    let error = |m: String| Err(DbError::query(m).with_code("BACKUP_CONFIRM_ROWS"));
    let uncounted = |gone: bool| {
        let list: Vec<&str> = losing(preview).filter(|t| t.replaces_all && !t.counted_all && (t.method == Method::Drop) == gone).map(|t| t.id.as_str()).collect();
        (!list.is_empty()).then(|| list.join(trs!(BACKUP_CLAUSE_SEP)))
    };
    if !req.confirm_uncounted {
        if let Some(tables) = uncounted(true) {
            return error(tr!(BACKUP_CONFIRM_DROP_UNCOUNTED, tables = tables));
        }
        if let Some(tables) = uncounted(false) {
            return error(tr!(BACKUP_CONFIRM_UNCOUNTED, tables = tables));
        }
    }
    match req.confirm_rows {
        Some(got) if got != expected => error(tr!(BACKUP_CONFIRM_ROWS, expected = expected.to_string(), got = got.to_string())),
        None if expected > 0 => error(trs!(BACKUP_CONFIRM_ROWS_MISSING).into()),
        _ => Ok(()),
    }
}

/// Production, or another place than the backup is from: the name the preview asked for has to
/// be typed. Every restore and undo asks here, whatever there is to put back.
pub fn check_name(req: &Request, preview: &Preview) -> DbResult<()> {
    match &preview.confirm_name {
        Some(name) if req.confirm.as_deref().map(str::trim) != Some(name.as_str()) => {
            Err(DbError::query(trs!(BACKUP_CONFIRM_NAME)).with_code("BACKUP_CONFIRM"))
        }
        _ => Ok(()),
    }
}

/// How a table is restored.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub enum Method {
    /// Same structure: rows merged by key, the table untouched otherwise.
    #[default]
    Merge,
    /// Structure altered back first (PostgreSQL), then merged.
    AlterMerge,
    /// Table rebuilt from the backup in the same transaction (SQLite) / swapped in with
    /// RENAME (MySQL), rows added since the backup carried over.
    Rebuild,
    /// The table is gone: created from the backup.
    Create,
    /// No key: all rows replaced.
    Replace,
    /// Created under a new name.
    NewTable,
    /// Only the structure is in the backup.
    Structure,
    /// Undo: the restore made it, and all of it goes (it is backed up first).
    Drop,
    /// Undo: the restore made it, and it stays because the new rows do.
    Leave,
    /// Can't be restored this way (`blocked` says why).
    Blocked,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ItemKind {
    Grant,
    Rls,
    Policy,
    Trigger,
    InboundFk,
    View,
    Sequence,
    Comment,
    Publication,
    /// The table's own foreign keys (added after the data of every restored table).
    ForeignKey,
    /// A full-text table (SQLite) whose index reads this table by rowid: built again.
    SearchIndex,
}

/// Something that hangs on a table.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Item {
    pub kind: ItemKind,
    pub name: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Cascade {
    pub table: String,
    /// `None`: not counted.
    pub rows: Option<u64>,
    /// `cascade` (deleted too), `setNull` (changed), `restrict` (the restore will fail),
    /// `dangling` (MySQL, a table without a key is swapped: they stay, pointing at nothing),
    /// `stops` (MySQL, any other table that is swapped: the restore stops if there are any).
    pub action: String,
}

#[derive(Debug, Clone, Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct TablePreview {
    /// `schema.name` or `name` (what [`Request::tables`] takes).
    pub id: String,
    pub schema: Option<String>,
    pub name: String,
    pub selected: bool,
    pub managed: bool,
    pub backup_rows: u64,
    pub current_rows: Option<u64>,
    pub current_exact: bool,
    pub exists: bool,
    pub structure_only: bool,
    /// The condition of a backup of some rows (never deletes other rows).
    pub partial: Option<String>,
    pub key: Vec<String>,
    pub method: Method,
    pub blocked: Option<String>,
    /// Structure differences, in words (now → as in the backup).
    pub changes: Vec<String>,
    /// The columns added since, which go with what is in them, and the ones whose values may
    /// change with their type (in rows the backup doesn't have: left out when it surely has
    /// every row).
    pub dropped_columns: Vec<String>,
    pub retyped_columns: Vec<String>,
    /// Rows now that the backup doesn't have.
    pub new_rows: Option<u64>,
    /// Rows the backup has that changed since.
    pub changed_rows: Option<u64>,
    /// Rows the backup has that are gone now.
    pub missing_rows: Option<u64>,
    pub counted_all: bool,
    /// No key: the whole table is put back, rows added since the backup go (`new_rows`;
    /// `counted_all` false: they couldn't be counted).
    pub replaces_all: bool,
    /// Rows there when they were counted (no key).
    #[serde(skip)]
    pub counted_rows: Option<u64>,
    /// Rows whose key the change replaced: how many get their old key back, and how many
    /// count as new rows because they can't be told to be the same.
    pub keys_back: Option<u64>,
    pub keys_kept: Option<u64>,
    /// The rows were compared (or the comparison was started and stopped at the limit).
    pub compare_tried: bool,
    pub cascade: Vec<Cascade>,
    /// Tables further on that deleting rows here may delete or change rows of.
    pub cascade_further: Vec<String>,
    /// Tables whose foreign keys may follow, be set to NULL or the default when rows get their old values back.
    pub cascade_cleared: Vec<String>,
    /// Of those linked tables, the ones with triggers: what these change elsewhere isn't backed up.
    pub linked_triggers: Vec<String>,
    /// Restored tables whose deleted rows may take rows of this one along.
    pub linked_from: Vec<String>,
    /// Triggers that fire during the restore (MySQL; PostgreSQL without the right to pause).
    pub triggers_fire: Vec<String>,
    /// Why a MySQL table is restored by swapping tables instead of in place: `triggers` (its
    /// row triggers would change the values written back, and MySQL can't pause them) or
    /// `engine` (not InnoDB). A code; the interface words it.
    pub swap_reason: Option<String>,
    pub keep: Vec<Item>,
    pub rebuild: Vec<Item>,
    pub lost: Vec<Item>,
    /// New-table mode: the name it gets.
    pub new_name: Option<String>,
    /// Redis: keys whose time to live ran out since the backup (not restored by default).
    pub expired: Option<u64>,
    pub notices: Vec<Notice>,
}

/// Something to know about a table before and after the restore. A code; the interface words it.
#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Notice {
    /// `foreignRows`: the rows of foreign tables below it weren't saved. `hiddenRows`: the
    /// account couldn't see every row, so only the structure was. `emptyInSnapshot`: a snapshot
    /// from before 1.15.1 has no rows of it, which would also be so if it was partitioned.
    /// `partitionsApart`: it was partitioned, the table made now isn't, its rows are in `tables`.
    /// `notAttached`: it was below `tables`, the table made now isn't. `structureMade`: only the
    /// structure was made, there are no rows.
    pub code: &'static str,
    pub tables: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Preview {
    pub entry: Entry,
    pub tables: Vec<TablePreview>,
    /// All tables restored in one transaction.
    pub atomic: bool,
    /// Rough seconds the tables stay locked.
    pub lock_secs: u64,
    pub production: bool,
    /// The backup comes from another connection / server / database.
    pub other_place: Option<OtherPlace>,
    /// What must be typed to confirm (production, or another place).
    pub confirm_name: Option<String>,
    pub as_new: bool,
    pub delete_new_rows: bool,
    /// Why it would be refused as asked: rows of other tables would go with the deleted ones
    /// and can't all be backed up first.
    pub refused: Option<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct OtherPlace {
    pub from: String,
    pub to: String,
}

#[derive(Debug, Clone, Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct TableDone {
    pub id: String,
    pub method: Method,
    pub updated: u64,
    pub inserted: u64,
    pub deleted: u64,
    pub rebuilt: Vec<Item>,
    pub lost: Vec<Item>,
    pub new_name: Option<String>,
    pub notices: Vec<Notice>,
    /// Undo: why it was left although it was to go.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub why: Option<String>,
    /// Redis: the keys the server wouldn't let be written, let be written only in part, or took
    /// away and wouldn't let be written again ([`LOST_KEYS_LISTED`] of them, those that are gone
    /// first, see [`TableDone::lose_key`]; `lost_key_count` counts them all).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub lost_keys: Vec<LostKey>,
    #[serde(skip_serializing_if = "is_zero")]
    pub lost_key_count: u64,
    /// Of those, the keys that are gone ([`LostKey::gone`]), listed or not: the card says how many
    /// and where their old values are by this number, not by the list.
    #[serde(skip_serializing_if = "is_zero")]
    pub gone_key_count: u64,
}

fn is_zero(n: &u64) -> bool {
    *n == 0
}

/// Keys listed one by one in a restore's result; the others are counted.
pub const LOST_KEYS_LISTED: usize = 100;

/// A key a restore didn't put back as it was in the backup.
#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct LostKey {
    /// As keys are shown elsewhere (in hex when it isn't text), cut when long.
    pub name: String,
    /// Some of its commands were done: the key is there, maybe only in part (otherwise it
    /// wasn't restored at all).
    pub partly: bool,
    /// The key was there and was deleted to be overwritten, the backup's value wasn't written,
    /// and the key isn't there now: the value it had is in the "before restore" backup.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub gone: bool,
    /// What the server answered.
    pub reason: String,
}

/// What became of a key a restore didn't put back, from what matters least to what matters most.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum KeyLoss {
    /// Not written; what was there stays.
    NotWritten,
    /// Maybe written in part.
    Partly,
    /// Deleted, and not written again (see [`LostKey::gone`]).
    Gone,
}

impl LostKey {
    fn loss(&self) -> KeyLoss {
        if self.gone {
            KeyLoss::Gone
        } else if self.partly {
            KeyLoss::Partly
        } else {
            KeyLoss::NotWritten
        }
    }
}

impl TableDone {
    /// Notes key `key` as not put back, as `loss` says. The list is kept in the order the card
    /// shows it: the keys that are gone first, then those maybe written in part, then those not
    /// written (their old values stay), each kind in the order they came. Once
    /// [`LOST_KEYS_LISTED`] are listed, a key that matters more than the last one takes its place:
    /// a key that is gone isn't left out for keys that are only not written.
    pub fn lose_key(&mut self, key: &[u8], loss: KeyLoss, reason: String) {
        self.lost_key_count += 1;
        if loss == KeyLoss::Gone {
            self.gone_key_count += 1;
        }
        let at = self.lost_keys.iter().position(|k| k.loss() < loss).unwrap_or(self.lost_keys.len());
        if self.lost_keys.len() >= LOST_KEYS_LISTED {
            if at >= self.lost_keys.len() {
                return;
            }
            self.lost_keys.pop();
        }
        let name = crate::drivers::redis::key_name(key);
        self.lost_keys.insert(at, LostKey { name, partly: loss == KeyLoss::Partly, gone: loss == KeyLoss::Gone, reason });
    }
}

#[derive(Debug, Clone, Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct Outcome {
    /// The "before restore" backup (undo restores it).
    pub before_id: Option<String>,
    /// Redis: when that backup was made, to name it in the list on the card of keys that are gone.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub before_created_ms: Option<i64>,
    /// Undo: the backup of the tables, collections or keys it deleted.
    pub dropped_id: Option<String>,
    pub tables: Vec<TableDone>,
    /// Undo: why the tables the restore made stay although they were to go, and what was done
    /// all the same.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub made_kept: Option<String>,
    /// Other tables whose rows went or changed with the deleted ones, through foreign keys.
    pub linked: Vec<String>,
    pub elapsed_ms: u64,
}

// ---------------------------------------------------------------------------------------
// Reading the backup
// ---------------------------------------------------------------------------------------

fn rec_id(r: &TableRec) -> String {
    match &r.schema {
        Some(s) => format!("{s}.{}", r.name),
        None => r.name.clone(),
    }
}

/// The table records of a backup (rows skipped, but read: the file is verified as it goes).
pub fn read_tables(b: &Backups, e: &Entry) -> DbResult<Vec<TableRec>> {
    let mut r = b.store.open(e)?;
    let mut out = Vec::new();
    while let Some(rec) = r.next()? {
        if let Rec::Table(t) = rec {
            out.push(*t);
        }
    }
    Ok(out)
}

/// Keys of a backup beyond this many are not compared one by one (only counted).
const COVER_KEYS: usize = 5_000_000;

/// Agent writes: run in the agent's transaction right before its
/// statement. Locks the rows the statement will change (`FOR UPDATE`; SQLite holds the write
/// lock already) and checks that each is in the backup `entry`, made just before on the
/// owner's connection. Returns the tables with rows the backup doesn't have (empty: all
/// covered). `sel`: the statement's WHERE, for tables backed up in rows mode.
pub async fn uncovered_rows(b: &Backups, conn: &dyn RelationalConnection, kind: DbKind, entry: &Entry, sel: Option<&RowSel>) -> DbResult<Vec<String>> {
    let recs = read_tables(b, entry)?;
    let mut rows = Rows::open(b, entry)?;
    let mut out = Vec::new();
    for (idx, rec) in recs.iter().enumerate() {
        if rec.structure_only {
            continue;
        }
        let pos: Vec<usize> = rec.key.iter().filter_map(|k| rec.columns.iter().position(|c| &c.name == k)).collect();
        let keyed = !rec.key.is_empty() && pos.len() == rec.key.len();
        let mut have: HashSet<u128> = HashSet::new();
        let mut n_backup = 0u64;
        while let Some(batch) = rows.next(idx)? {
            for r in &batch {
                n_backup += 1;
                if keyed && have.len() < COVER_KEYS {
                    have.insert(hash_values(pos.iter().filter_map(|i| r.get(*i))));
                }
            }
        }
        let by_key = keyed && (n_backup as usize) <= COVER_KEYS;
        let t = tbl_of(kind, &entry.database.clone().unwrap_or_default(), rec);
        let mut probe = rec.clone();
        probe.columns.retain(|c| rec.key.contains(&c.name));
        let row_sel = if rec.partial.is_some() { sel } else { None };
        let mut sql = capture::select_sql(kind, &t, &probe, row_sel, true);
        if !by_key {
            // No key to compare (or too many): the rows are locked and counted.
            let only = if kind == DbKind::Postgres { "ONLY " } else { "" };
            sql = format!("SELECT 1 FROM {only}{}", t.qualified(kind));
            if let Some(s) = row_sel {
                if let Some(a) = &s.alias {
                    sql.push_str(&format!(" AS {}", q(kind, a)));
                }
                sql.push_str(&format!(" WHERE (\n{}\n)", s.where_sql));
                if let Some(tail) = &s.tail {
                    sql.push_str(&format!("\n{tail}"));
                }
            }
            if matches!(kind, DbKind::Postgres | DbKind::Mysql) {
                sql.push_str(" FOR UPDATE");
            }
        }
        let mut extra = 0u64;
        let mut n_now = 0u64;
        scan(conn, &sql, Instant::now() + std::time::Duration::from_secs(3600), u64::MAX, |r| {
            n_now += 1;
            if by_key && !have.contains(&hash_values(r.iter())) {
                extra += 1;
            }
        })
        .await?;
        if extra > 0 || (!by_key && n_now > n_backup) {
            out.push(t.display());
        }
    }
    Ok(out)
}

/// Agent writes whose backup followed foreign keys: every row found now is in the backup. A
/// table taken whole has no key: all its rows now are in the backup, each as often.
pub async fn covers(b: &Backups, conn: &dyn RelationalConnection, kind: DbKind, entry: &Entry, found: &[follow::Found]) -> DbResult<bool> {
    let recs = read_tables(b, entry)?;
    let mut rows = Rows::open(b, entry)?;
    let mut have: Vec<(&TableRec, HashMap<u128, u64>)> = Vec::new();
    for (idx, rec) in recs.iter().enumerate() {
        let pos: Vec<usize> = match rec.partial {
            Some(_) => rec.key.iter().filter_map(|k| rec.columns.iter().position(|c| &c.name == k)).collect(),
            None => (0..rec.columns.len()).collect(),
        };
        let mut seen = HashMap::new();
        while let Some(batch) = rows.next(idx)? {
            for r in &batch {
                *seen.entry(typed_hash(pos.iter().filter_map(|i| r.get(*i)))).or_default() += 1;
            }
        }
        have.push((rec, seen));
    }
    for f in found.iter().filter(|f| !f.is_empty()) {
        let Some((rec, seen)) = have.iter_mut().find(|(r, _)| r.name == f.t.name && r.schema == f.t.schema && r.partial.is_some() != f.is_whole()) else { return Ok(false) };
        if !f.is_whole() {
            if !f.keys().all(|k| seen.contains_key(&k)) {
                return Ok(false);
            }
            continue;
        }
        let mut ok = true;
        let sql = capture::select_sql(kind, &f.t, rec, None, true);
        scan(conn, &sql, Instant::now() + std::time::Duration::from_secs(3600), u64::MAX, |r| match seen.get_mut(&typed_hash(r.iter())) {
            Some(n) if *n > 0 => *n -= 1,
            _ => ok = false,
        })
        .await?;
        if !ok {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Rows of the backup, table by table, in file order.
struct Rows {
    r: super::format::Reader,
    /// Index of the table whose rows come next (`None` before the first).
    at: Option<usize>,
    pending: Option<Rec>,
}

impl Rows {
    fn open(b: &Backups, e: &Entry) -> DbResult<Self> {
        Ok(Self { r: b.store.open(e)?, at: None, pending: None })
    }

    /// The next batch of table `idx`'s rows (`None` when its rows are over). Tables must be
    /// asked for in file order; rows of skipped tables are read past.
    fn next(&mut self, idx: usize) -> DbResult<Option<Vec<Vec<RawValue>>>> {
        loop {
            let rec = match self.pending.take() {
                Some(r) => r,
                None => match self.r.next()? {
                    Some(r) => r,
                    None => return Ok(None),
                },
            };
            match rec {
                Rec::Table(_) => {
                    let next = self.at.map_or(0, |i| i + 1);
                    if next > idx {
                        self.pending = Some(rec);
                        return Ok(None);
                    }
                    self.at = Some(next);
                }
                Rec::Rows(rows) if self.at == Some(idx) => return Ok(Some(rows)),
                Rec::End(_) => return Ok(None),
                _ => {}
            }
        }
    }
}

// ---------------------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------------------

fn q(kind: DbKind, s: &str) -> String {
    quote(kind, s)
}

fn lit(kind: DbKind, s: &str) -> String {
    string_literal(kind, s)
}

/// A backed-up value as SQL for an INSERT into column `col`. MySQL `BIT(n)` columns get a
/// number: the driver reads them as raw bytes, and a string literal of those bytes doesn't
/// fit a `BIT(5)` ("Data too long").
pub(crate) fn value_sql(kind: DbKind, col: Option<&super::format::ColDef>, v: RawValue) -> String {
    if kind == DbKind::Mysql && col.is_some_and(|c| is_mysql_bit(&c.type_name)) {
        if let Some(n) = bit_number(&v) {
            return n.to_string();
        }
    }
    literal(kind, &from_raw(XType::Text, v))
}

fn is_mysql_bit(type_name: &str) -> bool {
    let t = type_name.trim_start().to_ascii_lowercase();
    t == "bit" || t.starts_with("bit(")
}

/// A MySQL BIT value as a number: the driver reads it as decimal text (`"5"`); raw bytes
/// (big-endian, at most 64 bits) are taken too.
fn bit_number(v: &RawValue) -> Option<u64> {
    let bytes: &[u8] = match v {
        RawValue::Bytes(b) => b,
        RawValue::Text(t) => return t.trim().parse::<u64>().ok(),
        RawValue::Int(n) => return u64::try_from(*n).ok(),
        RawValue::Null | RawValue::Real(_) => return None,
    };
    let start = bytes.iter().position(|b| *b != 0).unwrap_or(bytes.len());
    let sig = bytes.get(start..).unwrap_or_default();
    if sig.len() > 8 {
        return None;
    }
    Some(sig.iter().fold(0u64, |acc, b| (acc << 8) | u64::from(*b)))
}

fn col_ref(kind: DbKind, alias: &str, c: &str) -> String {
    if kind == DbKind::Sqlite && c == SQLITE_ROWID {
        format!("{alias}.rowid")
    } else {
        format!("{alias}.{}", q(kind, c))
    }
}

fn col_name(kind: DbKind, c: &str) -> String {
    if kind == DbKind::Sqlite && c == SQLITE_ROWID {
        "rowid".to_owned()
    } else {
        q(kind, c)
    }
}

fn tbl_of(kind: DbKind, database: &str, r: &TableRec) -> Tbl {
    Tbl {
        database: database.to_owned(),
        schema: if kind == DbKind::Postgres { r.schema.clone().or_else(|| Some("public".into())) } else { None },
        name: r.name.clone(),
    }
}

/// MySQL restores make real tables for a while (`__dbc_restore_…`, `__dbc_old_…`): each is
/// recorded before it is made and the record goes once it is dropped, so a crash leaves a
/// list to clean up at the next start — only tables this app made, by exact name.
const LEFTOVERS: &str = "leftovers";

/// 1.17.0: the records of a swap done in two steps (MariaDB, MySQL before 8.0.13) are in this file
/// instead, from the moment the server refuses the one-step RENAME. 1.16.0 doesn't read it: an
/// app taken back to 1.16.0 after a stop between the two renames would take "the old table there,
/// not swapped" for a finished swap and drop the old table, which is then the user's own table
/// under its old name. Not seeing the records, it leaves both tables alone, and 1.17.0 puts the
/// table back at its next start.
const SWAPS: &str = "swaps";

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
struct Leftover {
    database: String,
    table: String,
    /// `__dbc_old_…` of a swap: what to put back on the table swapped in if the app stops
    /// half way. Written before the RENAME.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    repair: Option<Repair>,
    /// What the clean-up at start couldn't put back or drop (shown on the backups page).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    problems: Vec<Problem>,
    /// Where the restore ran (no database). Records of 1.15.1 and before don't have it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    origin: Option<Origin>,
    /// Kept in [`SWAPS`], not [`LEFTOVERS`] (not written: the file says it).
    #[serde(skip)]
    quiet: bool,
}

impl Leftover {
    /// Whether the connection, now leading to `now`, still leads to where the table was made. Not:
    /// nothing is done there and the record stays. One without an origin counts as here.
    fn is_at(&self, now: &Origin) -> bool {
        self.origin.as_ref().is_none_or(|o| o.same_place(now))
    }

    fn same(&self, other: &Leftover) -> bool {
        self.database == other.database && self.table == other.table
    }
}

/// A swap's triggers, inbound foreign keys and own constraints, as they were before it.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Repair {
    /// The table swapped in (its name, in the leftover's database).
    pub table: String,
    /// The RENAME was done (written right after it).
    #[serde(default)]
    pub swapped: bool,
    #[serde(default)]
    pub triggers: Vec<RepairTrigger>,
    #[serde(default)]
    pub fks: Vec<RepairFk>,
    /// The table's own constraint clauses (`CONSTRAINT … FOREIGN KEY …`), added after the old
    /// table is dropped.
    #[serde(default)]
    pub constraints: Vec<String>,
    /// The table rebuilt from the backup (`__dbc_restore_…`, in the same database), which the
    /// second rename of a two-step swap gives the table's name (1.17.0): while it is
    /// there, the second rename wasn't done.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temp: Option<String>,
    /// Found stopped between the two renames (the old table there, the swap not written down) with
    /// the table's name taken (also when the table rebuilt from the backup is gone). From then
    /// on the old table, holding the user's rows, is never dropped
    /// by a clean-up, whatever became of the table rebuilt from the backup; it goes back under its
    /// name once the name is free, and its record goes once the user drops it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub between: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RepairTrigger {
    pub name: String,
    pub sql: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RepairFk {
    pub child_database: String,
    pub child: String,
    pub name: String,
    pub cols: Vec<String>,
    pub parent_cols: Vec<String>,
    pub rules: String,
}

/// Something a clean-up couldn't do: the kind (`trigger`, `foreignKey`, `constraint`,
/// `dropOld`, `dropTemp`, `keptOld`), its name, the server's message. Structured, worded by the UI.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Problem {
    pub what: String,
    pub name: String,
    pub error: String,
    /// A trigger that couldn't be created again: its `CREATE TRIGGER` statement, shown with a
    /// copy button. Builds from before this field skip it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sql: Option<String>,
}

/// A swap the clean-up at start finished: shown once on the backups page,
/// until closed. Names only, worded by the UI.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Repaired {
    pub database: String,
    pub table: String,
    /// Triggers created again on the table swapped in.
    #[serde(default)]
    pub triggers: Vec<String>,
    /// Foreign keys of other tables pointed back at it (`child.name`).
    #[serde(default)]
    pub fks: Vec<String>,
    #[serde(default)]
    pub at_ms: i64,
}

const REPAIRED: &str = "repaired";

/// Swaps finished at start that the user hasn't closed the notice of yet.
pub fn repaired(b: &Backups, conn_id: &str) -> Vec<Repaired> {
    b.store.read_own(conn_id, REPAIRED).and_then(|bytes| super::format::parse_json(&bytes).ok()).unwrap_or_default()
}

/// The notice was seen and closed: not shown again.
pub fn dismiss_repaired(b: &Backups, conn_id: &str) -> DbResult<()> {
    let _g = b.drift_lock();
    if b.store.read_own(conn_id, REPAIRED).is_some() {
        b.store.write_own(conn_id, REPAIRED, b"[]")?;
    }
    Ok(())
}

fn note_repaired(b: &Backups, conn_id: &str, item: Repaired) {
    let _g = b.drift_lock();
    let mut v = repaired(b, conn_id);
    v.retain(|x| !(x.database == item.database && x.table == item.table));
    v.push(item);
    // A handful at most; the oldest go.
    let extra = v.len().saturating_sub(20);
    v.drain(..extra);
    if let Ok(bytes) = serde_json::to_vec(&v) {
        let _ = b.store.write_own(conn_id, REPAIRED, &bytes);
    }
}

/// A swap the app didn't finish and couldn't finish at start, for the backups page.
#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Unfinished {
    pub database: String,
    /// The table restored (or the intermediate table's name when it isn't a swap).
    pub table: String,
    pub leftover: String,
    pub problems: Vec<Problem>,
    /// The connection leads to another server now, so nothing is done. Worked out here, not kept
    /// in the record: 1.15.1 would show a problem it doesn't know as a table it couldn't drop.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub elsewhere: Option<OtherPlace>,
}

/// Swaps and intermediate tables the clean-up couldn't finish, or that are on another server than
/// the connection's now, for the backups page.
pub async fn unfinished(state: &crate::state::AppState, conn_id: &str) -> Vec<Unfinished> {
    let cfg = state.store.get(conn_id).await.ok();
    read_leftovers(&state.backups, conn_id)
        .into_iter()
        .filter_map(|l| {
            let elsewhere = cfg.as_ref().and_then(|c| {
                let now = Origin::of(c, None);
                other_place((&c.name, l.origin.as_ref()?), (&c.name, &now))
            });
            (elsewhere.is_some() || !l.problems.is_empty()).then(|| Unfinished {
                database: l.database.clone(),
                table: l.repair.as_ref().map(|r| r.table.clone()).unwrap_or_else(|| l.table.clone()),
                leftover: l.table.clone(),
                problems: l.problems.clone(),
                elsewhere,
            })
        })
        .collect()
}

/// Test hook: called at named points of a MySQL swap (`renamed`, `trigger_dropped`,
/// `fk_dropped`, `old_dropped`), so a test can stop the process there as a crash would.
/// Nothing is set outside tests.
pub type SwapHook = std::sync::Arc<dyn Fn(&str) + Send + Sync>;

static SWAP_HOOK: std::sync::Mutex<Option<SwapHook>> = std::sync::Mutex::new(None);

#[doc(hidden)]
pub fn set_swap_hook(hook: Option<SwapHook>) {
    *SWAP_HOOK.lock().unwrap_or_else(|e| e.into_inner()) = hook;
}

/// Test hook (1.17.0): the swap step named here fails as if the server had refused it
/// (`second_rename` of [`SwapWay::TwoSteps`]). Nothing is set outside tests.
static SWAP_FAIL: std::sync::Mutex<Option<&'static str>> = std::sync::Mutex::new(None);

#[doc(hidden)]
pub fn set_swap_fail(at: Option<&'static str>) {
    *SWAP_FAIL.lock().unwrap_or_else(|e| e.into_inner()) = at;
}

fn swap_fails(at: &str) -> bool {
    *SWAP_FAIL.lock().unwrap_or_else(|e| e.into_inner()) == Some(at)
}

fn swap_point(at: &str) {
    let h = SWAP_HOOK.lock().unwrap_or_else(|e| e.into_inner()).clone();
    if let Some(h) = h {
        h(at);
    }
}

fn leftover_name_ok(t: &str) -> bool {
    let rest = t.strip_prefix("__dbc_restore_").or_else(|| t.strip_prefix("__dbc_old_"));
    rest.is_some_and(|r| r.len() == 10 && r.bytes().all(|c| c.is_ascii_hexdigit()))
}

/// The record lives outside `state/`: "start over" doesn't move it away,
/// and it is read without the key (it only names tables this app made). A record an earlier
/// build sealed in `state/` is still read (when the key opens it).
fn read_leftovers(b: &Backups, conn_id: &str) -> Vec<Leftover> {
    let (mut main, quiet) = read_both(b, conn_id);
    // One in both files (stopped while it moved to [`SWAPS`]) counts as the quiet one.
    main.retain(|l| !quiet.iter().any(|q| q.same(l)));
    main.extend(quiet);
    main
}

/// [`LEFTOVERS`] (with an earlier build's sealed record) and [`SWAPS`], each as it is.
fn read_both(b: &Backups, conn_id: &str) -> (Vec<Leftover>, Vec<Leftover>) {
    let mut v: Vec<Leftover> = b.store.read_own(conn_id, LEFTOVERS).and_then(|bytes| super::format::parse_json(&bytes).ok()).unwrap_or_default();
    let sealed: Vec<Leftover> = if b.store.has_state(conn_id, LEFTOVERS) {
        b.store.read_state(conn_id, LEFTOVERS).ok().flatten().and_then(|bytes| super::format::parse_json(&bytes).ok()).unwrap_or_default()
    } else {
        Vec::new()
    };
    for l in sealed {
        if !v.contains(&l) {
            v.push(l);
        }
    }
    let quiet: Vec<Leftover> = b
        .store
        .read_own(conn_id, SWAPS)
        .and_then(|bytes| super::format::parse_json::<Vec<Leftover>>(&bytes).ok())
        .unwrap_or_default()
        .into_iter()
        .map(|l| Leftover { quiet: true, ..l })
        .collect();
    (v, quiet)
}

pub fn note_leftover(b: &Backups, conn_id: &str, origin: Option<&Origin>, database: &str, table: &str, made: bool) {
    let item = Leftover { database: database.to_owned(), table: table.to_owned(), origin: origin.cloned(), ..Default::default() };
    let _ = write_leftover(b, conn_id, item, made);
}

/// Records (or drops the record of) one intermediate table. Before a table is made the
/// record must be written: an error stops the restore before anything
/// changes.
fn write_leftover(b: &Backups, conn_id: &str, item: Leftover, keep: bool) -> DbResult<()> {
    let _g = b.drift_lock();
    let (mut v, mut quiet) = read_both(b, conn_id);
    let was_quiet = quiet.iter().any(|x| x.same(&item));
    v.retain(|x| !x.same(&item));
    quiet.retain(|x| !x.same(&item));
    let to_quiet = keep && item.quiet;
    if keep {
        if item.quiet {
            quiet.push(item);
        } else {
            v.push(item);
        }
    }
    // [`SWAPS`] first: a record moving there is never in neither file.
    if was_quiet || to_quiet {
        let bytes = serde_json::to_vec(&quiet).map_err(|e| DbError::internal(e.to_string()))?;
        b.store.write_own(conn_id, SWAPS, &bytes)?;
    }
    let bytes = serde_json::to_vec(&v).map_err(|e| DbError::internal(e.to_string()))?;
    b.store.write_own(conn_id, LEFTOVERS, &bytes)?;
    // Merged into the new place: the old sealed record goes.
    b.store.remove_state(conn_id, LEFTOVERS);
    Ok(())
}

fn record_leftover(b: &Backups, conn_id: &str, origin: &Origin, database: &str, table: &str) -> DbResult<()> {
    write_leftover(b, conn_id, Leftover { database: database.to_owned(), table: table.to_owned(), origin: Some(origin.clone()), ..Default::default() }, true)
}

/// At start (in the background): finishes the swaps a crashed MySQL restore left half way
/// (triggers and inbound foreign keys back on the table swapped in, the old
/// table dropped, the table's own constraints added) and drops its intermediate tables. What
/// can't be done stays in the record with the reason and is shown on the backups page.
pub async fn clean_leftovers(state: &crate::state::AppState) {
    let b = state.backups.clone();
    let mut ids = b.store.own_conn_ids(LEFTOVERS);
    for c in b.store.own_conn_ids(SWAPS).into_iter().chain(b.store.conn_ids()) {
        if !ids.contains(&c) {
            ids.push(c);
        }
    }
    for conn_id in ids {
        let _ = try_leftovers(state, &conn_id, true).await;
    }
}

/// Goes over one connection's record, with the same settings that open the connection deciding
/// which of it is on that server.
async fn try_leftovers(state: &crate::state::AppState, conn_id: &str, at_start: bool) -> DbResult<()> {
    let b = state.backups.clone();
    let mut list = read_leftovers(&b, conn_id);
    if list.is_empty() {
        return Ok(());
    }
    let saved = state.saved(conn_id).await?;
    let now = Origin::of(&saved.0, None);
    list.retain(|l| l.is_at(&now));
    if list.is_empty() || saved.0.kind != DbKind::Mysql {
        return Ok(());
    }
    let conn = state.open_saved(&saved, None).await?;
    let rel = conn.relational()?.clone();
    finish_leftovers(&b, conn_id, &*rel, list, at_start).await;
    let _ = conn.base().close().await;
    Ok(())
}

/// Runs the clean-up of one connection's record again (the backups page's "check again").
pub async fn retry_leftovers(state: &crate::state::AppState, conn_id: &str) -> DbResult<Vec<Unfinished>> {
    try_leftovers(state, conn_id, false).await?;
    Ok(unfinished(state, conn_id).await)
}

/// `at_start`: the clean-up at start, whose finished swaps get the one-time notice.
async fn finish_leftovers(b: &Backups, conn_id: &str, rel: &dyn RelationalConnection, mut list: Vec<Leftover>, at_start: bool) {
    let kind = DbKind::Mysql;
    // Swaps first: whether one was stopped between its two renames is told by the
    // table rebuilt from the backup still being there, so that table's own record waits; and
    // while a swap isn't finished, the table rebuilt for it stays too (it is what the restore
    // made; the user may want it).
    list.sort_by_key(|l| l.repair.is_none());
    let mut kept: Vec<(String, String)> = Vec::new();
    for l in list.into_iter().filter(|l| leftover_name_ok(&l.table)) {
        if l.repair.is_none() && kept.iter().any(|(db, t)| *db == l.database && *t == l.table) {
            continue;
        }
        let mut repair = l.repair.clone();
        let problems = match &mut repair {
            Some(r) => {
                let (problems, put_back) = repair_swap(rel, &l.database, &l.table, r, l.quiet).await;
                if !problems.is_empty() {
                    if let Some(t) = &r.temp {
                        kept.push((l.database.clone(), t.clone()));
                    }
                }
                // Finished a swap that was stopped after its RENAME: say so once.
                if at_start && problems.is_empty() && (put_back.dropped_old || !put_back.triggers.is_empty() || !put_back.fks.is_empty()) {
                    note_repaired(b, conn_id, Repaired {
                        database: l.database.clone(),
                        table: r.table.clone(),
                        triggers: put_back.triggers,
                        fks: put_back.fks,
                        at_ms: crate::store::history::now_ms(),
                    });
                }
                problems
            }
            None => {
                let sql = format!("DROP TABLE IF EXISTS {}.{}", q(kind, &l.database), q(kind, &l.table));
                match rel.execute(&sql, 0).await {
                    Ok(_) => Vec::new(),
                    Err(e) => vec![Problem {
                        what: if l.table.starts_with("__dbc_old_") { "dropOld" } else { "dropTemp" }.into(),
                        name: l.table.clone(),
                        error: e.message.clone(),
                        sql: None,
                    }],
                }
            }
        };
        let done = problems.is_empty();
        let _ = write_leftover(b, conn_id, Leftover { problems, repair, ..l }, !done);
    }
}

/// One table's name exists in `db` (as a base table).
async fn mysql_table_there(rel: &dyn RelationalConnection, db: &str, name: &str) -> DbResult<bool> {
    let kind = DbKind::Mysql;
    let r = query(
        rel,
        &format!("SELECT COUNT(*) FROM information_schema.TABLES WHERE TABLE_SCHEMA = {} AND TABLE_NAME = {}", lit(kind, db), lit(kind, name)),
    )
    .await?;
    Ok(r.first().map(|x| get(x, 0)).unwrap_or_default() != "0")
}

/// Finishes a swap stopped half way: see [`clean_leftovers`]. Returns what couldn't be done.
/// MySQL 1826: a foreign key with that name already exists.
fn duplicate_fk_name(e: &DbError) -> bool {
    let code = e.code.as_deref().unwrap_or_default();
    code == "1826" || code.starts_with("1826 ") || e.message.contains("Duplicate foreign key constraint name")
}

/// After a duplicate-name error: whether the foreign key (read by `where_sql`) points at
/// `table`, waiting up to [`FK_SETTLE_SECS`] for an ALTER still running on the server.
async fn fk_settles_on(rel: &dyn RelationalConnection, where_sql: &str, table: &str) -> bool {
    let started = Instant::now();
    loop {
        let points = query(rel, where_sql).await.ok().and_then(|rows| rows.first().map(|x| get(x, 0)));
        if points.as_deref() == Some(table) {
            return true;
        }
        if started.elapsed().as_secs() >= FK_SETTLE_SECS {
            return false;
        }
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    }
}

/// How long the repair waits for a foreign key another (killed) run's ALTER is still adding.
const FK_SETTLE_SECS: u64 = 30;

/// What a repair put back (for the notice at start).
#[derive(Default)]
struct RepairDone {
    triggers: Vec<String>,
    fks: Vec<String>,
    /// The old table (still there after the RENAME) was dropped.
    dropped_old: bool,
}

/// `quiet`: the record is in [`SWAPS`] (a two-step swap). `r` may change ([`Repair::between`]).
async fn repair_swap(rel: &dyn RelationalConnection, db: &str, old_name: &str, r: &mut Repair, quiet: bool) -> (Vec<Problem>, RepairDone) {
    let kind = DbKind::Mysql;
    let mut problems = Vec::new();
    let mut done = RepairDone::default();
    let fail = |what: &str, name: &str, e: &DbError| Problem { what: what.into(), name: name.into(), error: e.message.clone(), sql: None };
    let old_there = match mysql_table_there(rel, db, old_name).await {
        Ok(t) => t,
        Err(e) => return (vec![fail("dropOld", old_name, &e)], done),
    };
    // Stopped before the RENAME: the table is as it was; only the record goes.
    if !old_there && !r.swapped {
        return (problems, done);
    }
    if let Err(e) = rel.execute(&format!("USE {}", q(kind, db)), 0).await {
        return (vec![fail("dropOld", old_name, &e)], done);
    }
    let qn = format!("{}.{}", q(kind, db), q(kind, &r.table));
    // Stopped between the two renames of a two-step swap (MariaDB, MySQL before 8.0.13; 1.17.0):
    // the table is under the old name and its own name is free. It goes back; nothing else of
    // the swap had happened (the table rebuilt from the backup has its own record).
    if old_there && !r.swapped {
        match mysql_table_there(rel, db, &r.table).await {
            Ok(false) => {
                let old = format!("{}.{}", q(kind, db), q(kind, old_name));
                return match rel.execute(&format!("RENAME TABLE {old} TO {qn}"), 0).await {
                    Ok(_) => (problems, done),
                    Err(e) => (vec![fail("putBack", old_name, &e)], done),
                };
            }
            // The name is taken. One RENAME (not in [`SWAPS`]) moved both tables at once: the
            // old one there means it was done. Two steps: the old table holds the user's rows,
            // and whose the name is can't be told for sure, so nothing is dropped, ever after
            // ([`Repair::between`]), and the backups page says so. With the table rebuilt from
            // the backup there, the name is another table's (made by the user's program, or
            // restored in 1.16.0). With it gone, the second
            // rename may have given it the name (stopped before `swapped` was written), or the
            // user dropped it and another table took the name: one old table too many in the
            // first case, the user's rows kept in the second.
            Ok(true) if quiet => {
                r.between = true;
                problems.push(Problem { what: "nameTaken".into(), name: old_name.into(), ..Default::default() });
                if let Some(t) = &r.temp {
                    match mysql_table_there(rel, db, t).await {
                        Ok(false) => problems.push(Problem { what: "tempGone".into(), name: old_name.into(), ..Default::default() }),
                        _ => problems.push(Problem { what: "keptTemp".into(), name: t.clone(), ..Default::default() }),
                    }
                }
                return (problems, done);
            }
            Ok(true) => {}
            Err(e) => return (vec![fail("putBack", old_name, &e)], done),
        }
    }
    // 1. Foreign keys of other tables: back to the table swapped in.
    for fk in &r.fks {
        let label = format!("{}.{}", fk.child, fk.name);
        let where_sql = format!(
            "SELECT REFERENCED_TABLE_NAME FROM information_schema.REFERENTIAL_CONSTRAINTS WHERE CONSTRAINT_SCHEMA = {} AND TABLE_NAME = {} AND CONSTRAINT_NAME = {}",
            lit(kind, &fk.child_database),
            lit(kind, &fk.child),
            lit(kind, &fk.name)
        );
        let points = query(rel, &where_sql).await;
        let points = match points {
            Ok(rows) => rows.first().map(|x| get(x, 0)),
            Err(e) => {
                problems.push(fail("foreignKey", &label, &e));
                continue;
            }
        };
        if points.as_deref() == Some(r.table.as_str()) {
            continue;
        }
        let child = format!("{}.{}", q(kind, &fk.child_database), q(kind, &fk.child));
        let name = q(kind, &fk.name);
        if points.is_some() {
            if let Err(e) = rel.execute(&format!("ALTER TABLE {child} DROP FOREIGN KEY {name}"), 0).await {
                problems.push(fail("foreignKey", &label, &e));
                continue;
            }
        }
        let cols: Vec<String> = fk.cols.iter().map(|c| q(kind, c)).collect();
        let pcols: Vec<String> = fk.parent_cols.iter().map(|c| q(kind, c)).collect();
        let add = format!("ALTER TABLE {child} ADD CONSTRAINT {name} FOREIGN KEY ({}) REFERENCES {qn} ({}){}", cols.join(", "), pcols.join(", "), fk.rules);
        if let Err(e) = rel.execute(&add, 0).await {
            // The same ADD sent by a run that was killed may still be running on the server
            // and finish first: the name is taken by a key that already
            // points the right way. Wait for it, then look again.
            if duplicate_fk_name(&e) && fk_settles_on(rel, &where_sql, &r.table).await {
                done.fks.push(label);
                continue;
            }
            problems.push(fail("foreignKey", &label, &e));
            continue;
        }
        done.fks.push(label);
    }
    // 2. Triggers: on the table swapped in (they moved with the old one).
    for t in &r.triggers {
        let on = query(
            rel,
            &format!("SELECT EVENT_OBJECT_TABLE FROM information_schema.TRIGGERS WHERE TRIGGER_SCHEMA = {} AND TRIGGER_NAME = {}", lit(kind, db), lit(kind, &t.name)),
        )
        .await
        .ok()
        .and_then(|rows| rows.first().map(|x| get(x, 0)));
        if on.as_deref() == Some(r.table.as_str()) {
            continue;
        }
        let _ = rel.execute(&format!("DROP TRIGGER IF EXISTS {}.{}", q(kind, db), q(kind, &t.name)), 0).await;
        match rel.execute(&t.sql, 0).await {
            // The statement goes with the problem: the user can create it by hand or with
            // another account.
            Err(e) => problems.push(Problem { sql: Some(t.sql.clone()), ..fail("trigger", &t.name, &e) }),
            Ok(_) => done.triggers.push(t.name.clone()),
        }
    }
    // 3. The old table, once nothing points at it (kept while something couldn't be put
    //    back: its data and definitions are what a fix by hand needs).
    if !problems.is_empty() {
        if old_there {
            problems.push(Problem { what: "keptOld".into(), name: old_name.into(), ..Default::default() });
        }
        return (problems, done);
    }
    if old_there {
        if let Err(e) = rel.execute(&format!("DROP TABLE {}.{}", q(kind, db), q(kind, old_name)), 0).await {
            problems.push(fail("dropOld", old_name, &e));
            return (problems, done);
        }
        done.dropped_old = true;
    }
    // 4. The table's own constraints (their names were the old table's until it went).
    for c in &r.constraints {
        let name = constraint_name(c).unwrap_or_default();
        let there = query(
            rel,
            &format!(
                "SELECT COUNT(*) FROM information_schema.TABLE_CONSTRAINTS WHERE CONSTRAINT_SCHEMA = {} AND TABLE_NAME = {} AND CONSTRAINT_NAME = {}",
                lit(kind, db),
                lit(kind, &r.table),
                lit(kind, &name)
            ),
        )
        .await
        .ok()
        .and_then(|rows| rows.first().map(|x| get(x, 0)))
        .is_some_and(|n| n != "0");
        if there {
            continue;
        }
        if let Err(e) = rel.execute(&format!("ALTER TABLE {qn} ADD {c}"), 0).await {
            problems.push(fail("constraint", if name.is_empty() { c } else { &name }, &e));
        }
    }
    (problems, done)
}

/// `CONSTRAINT `name` …` → name.
fn constraint_name(clause: &str) -> Option<String> {
    let rest = clause.trim().strip_prefix("CONSTRAINT ")?.trim_start();
    let rest = rest.strip_prefix('`')?;
    let mut out = String::new();
    let mut chars = rest.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '`' {
            if chars.peek() == Some(&'`') {
                chars.next();
                out.push('`');
                continue;
            }
            return Some(out);
        }
        out.push(c);
    }
    None
}

fn rand_suffix() -> String {
    uuid::Uuid::new_v4().simple().to_string().chars().take(10).collect()
}

/// Hash of some values (text form, so `5` and `'5'` match across column types). Only where the
/// two sides can differ in type (a key as the grid has it); everywhere else [`typed_hash`].
pub(crate) fn hash_values<'a>(vals: impl Iterator<Item = &'a RawValue>) -> u128 {
    hash_with(vals, false)
}

/// Hash of some values with their storage type: in a SQLite column `1` and `'1'` can be the
/// keys of two rows.
pub(crate) fn typed_hash<'a>(vals: impl Iterator<Item = &'a RawValue>) -> u128 {
    hash_with(vals, true)
}

fn hash_with<'a>(vals: impl Iterator<Item = &'a RawValue>, typed: bool) -> u128 {
    let mut h = Sha256::new();
    for v in vals {
        match v {
            RawValue::Null => h.update([0u8]),
            RawValue::Text(s) => {
                h.update([1u8]);
                h.update((s.len() as u64).to_le_bytes());
                h.update(s.as_bytes());
            }
            RawValue::Bytes(b) => {
                h.update([2u8]);
                h.update((b.len() as u64).to_le_bytes());
                h.update(b);
            }
            RawValue::Int(i) => {
                let s = i.to_string();
                h.update([if typed { 3u8 } else { 1u8 }]);
                h.update((s.len() as u64).to_le_bytes());
                h.update(s.as_bytes());
            }
            RawValue::Real(f) => {
                h.update([4u8]);
                h.update(f.to_bits().to_le_bytes());
            }
        }
    }
    let d = h.finalize();
    let mut b = [0u8; 16];
    for (dst, src) in b.iter_mut().zip(d.iter()) {
        *dst = *src;
    }
    u128::from_le_bytes(b)
}

async fn exec(conn: &dyn RelationalConnection, sql: &str) -> DbResult<u64> {
    let r = conn.execute(sql, 0).await?;
    Ok(r.iter().filter_map(|x| x.rows_affected).sum())
}

async fn count(conn: &dyn RelationalConnection, sql: &str) -> DbResult<u64> {
    Ok(query(conn, sql).await?.first().map(|r| get(r, 0)).and_then(|s| s.parse().ok()).unwrap_or(0))
}

async fn table_exists(conn: &dyn RelationalConnection, kind: DbKind, t: &Tbl) -> DbResult<bool> {
    let sql = match kind {
        DbKind::Postgres => format!(
            "SELECT count(*) FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace WHERE n.nspname = {} AND c.relname = {} AND c.relkind IN ('r', 'p')",
            lit(kind, t.schema.as_deref().unwrap_or("public")),
            lit(kind, &t.name)
        ),
        DbKind::Mysql => format!(
            "SELECT count(*) FROM information_schema.TABLES WHERE TABLE_SCHEMA = {} AND TABLE_NAME = {} AND TABLE_TYPE = 'BASE TABLE'",
            lit(kind, &t.database),
            lit(kind, &t.name)
        ),
        _ => format!(
            "SELECT count(*) FROM {}.sqlite_master WHERE type = 'table' AND name = {}",
            q(kind, if t.database.is_empty() { "main" } else { &t.database }),
            lit(kind, &t.name)
        ),
    };
    Ok(count(conn, &sql).await? > 0)
}

/// Gives the backup's design the ids of the current one where names match, so the designer's
/// planner sees renames and drops for what they are (its ids are positional).
/// PostgreSQL can't move existing columns, and a restore puts values back by column name:
/// columns both sides have keep the current order, and new ones go last (where ADD COLUMN
/// puts them). Without this, a column put back by an earlier restore (now last) would make
/// the same backup "need" a reorder and block it.
pub fn follow_current_order(cur: &TableDesign, bak: &mut TableDesign) {
    let pos = |name: &str| cur.columns.iter().position(|c| c.name == name);
    let (mut both, new): (Vec<_>, Vec<_>) = std::mem::take(&mut bak.columns).into_iter().partition(|c| pos(&c.name).is_some());
    both.sort_by_key(|c| pos(&c.name));
    both.extend(new);
    bak.columns = both;
}

pub fn align(cur: &TableDesign, bak: &mut TableDesign) {
    let mut map: HashMap<String, String> = HashMap::new();
    let mut n = 0;
    for c in &mut bak.columns {
        let new = match cur.columns.iter().find(|x| x.name == c.name) {
            Some(x) => x.id.clone(),
            None => {
                n += 1;
                format!("rb{n}")
            }
        };
        map.insert(c.id.clone(), new.clone());
        c.id = new;
    }
    let m = |id: &str| map.get(id).cloned().unwrap_or_else(|| id.to_owned());
    if let Some(pk) = &mut bak.primary_key {
        pk.columns = pk.columns.iter().map(|c| m(c)).collect();
    }
    for (i, ix) in bak.indexes.iter_mut().enumerate() {
        for p in &mut ix.parts {
            if let Some(c) = &p.column {
                p.column = Some(m(c));
            }
        }
        ix.include = ix.include.iter().map(|c| m(c)).collect();
        ix.id = cur.indexes.iter().find(|x| x.name == ix.name).map(|x| x.id.clone()).unwrap_or_else(|| format!("rbi{i}"));
    }
    for (i, u) in bak.uniques.iter_mut().enumerate() {
        u.columns = u.columns.iter().map(|c| m(c)).collect();
        u.id = cur
            .uniques
            .iter()
            .find(|x| if u.name.is_empty() { x.columns == u.columns } else { x.name == u.name })
            .map(|x| x.id.clone())
            .unwrap_or_else(|| format!("rbu{i}"));
    }
    for (i, c) in bak.checks.iter_mut().enumerate() {
        c.id = cur
            .checks
            .iter()
            .find(|x| if c.name.is_empty() { x.expression == c.expression } else { x.name == c.name })
            .map(|x| x.id.clone())
            .unwrap_or_else(|| format!("rbc{i}"));
    }
    for (i, f) in bak.foreign_keys.iter_mut().enumerate() {
        f.columns = f.columns.iter().map(|c| m(c)).collect();
        f.id = cur
            .foreign_keys
            .iter()
            .find(|x| if f.name.is_empty() { x.columns == f.columns && x.ref_table == f.ref_table } else { x.name == f.name })
            .map(|x| x.id.clone())
            .unwrap_or_else(|| format!("rbf{i}"));
    }
}

/// The backup's design of a table (see [`old_defaults`]).
fn design_of(rec: &TableRec) -> Option<TableDesign> {
    serde_json::from_value(rec.design.clone()?).ok()
}

/// MySQL backups made before 1.15.2 on MariaDB 10.2.7 or later hold the defaults of their design
/// as SQL (`'Perth'`; `NULL` for none): those become what they mean. Told by the backup itself,
/// whatever server it is restored to: such a default is word for word what the table's
/// `SHOW CREATE TABLE` has after `DEFAULT`, which a value read from MySQL never is (a number
/// aside, which means the same either way). And a text default starting with `b'` (`'b''1'` of
/// an enum) was taken for bits: it is text again, but on a `bit` column.
pub fn old_defaults(kind: DbKind, recs: &mut [TableRec]) {
    use crate::design::model::DefaultValue;
    use crate::design::mysql_create::{columns, without_comment};
    if kind != DbKind::Mysql {
        return;
    }
    for r in recs.iter_mut().filter(|r| !r.defaults_as_values) {
        r.defaults_as_values = true;
        let Some(mut d) = design_of(r) else {
            continue;
        };
        let mut changed = false;
        for c in d.columns.iter_mut().filter(|c| c.data_type != "bit") {
            if let Some(DefaultValue::Expression(e)) = &c.default {
                if e.starts_with("b'") {
                    c.default = Some(DefaultValue::Value(e.clone()));
                    changed = true;
                }
            }
        }
        let Ok(defs) = columns(&r.ddl) else {
            if changed {
                r.design = serde_json::to_value(&d).ok();
            }
            continue;
        };
        let written = |name: &str, v: &str| {
            defs.iter().filter(|c| c.name == name).map(|c| without_comment(&c.def)).any(|def| {
                let def = def.trim_end().trim_end_matches(',');
                def.contains(&format!(" DEFAULT {v} ")) || def.ends_with(&format!(" DEFAULT {v}"))
            })
        };
        // Evidence of MariaDB: a quoted literal written word for word, or the word NULL where
        // `SHOW CREATE TABLE` says DEFAULT NULL. (MySQL gives bits, CURRENT_TIMESTAMP and numbers
        // the same way in both, and never a value that is its own quoted literal.)
        let as_sql = d.columns.iter().filter(|c| c.data_type != "bit").any(|c| match &c.default {
            Some(DefaultValue::Value(v)) => (v.starts_with('\'') || v == "NULL") && written(&c.name, v),
            _ => false,
        });
        if !as_sql {
            if changed {
                r.design = serde_json::to_value(&d).ok();
            }
            continue;
        }
        for c in &mut d.columns {
            if let Some(DefaultValue::Value(sql)) = &c.default {
                c.default = crate::drivers::mysql::default_as_mysql(Some(sql)).map(|(v, expression)| match expression {
                    true => DefaultValue::Expression(sql.trim().to_owned()),
                    false => DefaultValue::Value(v),
                });
            }
        }
        r.design = serde_json::to_value(&d).ok();
    }
}

/// The designer's plan from the table as it is now to the backup's structure.
async fn structure_plan(
    conn: &dyn RelationalConnection,
    kind: DbKind,
    t: &Tbl,
    rec: &TableRec,
) -> Option<(crate::design::ddl::DesignPlan, TableDesign, TableDesign)> {
    let bak = design_of(rec)?;
    let back = crate::plain_strings::read(conn, kind).await.ok()?;
    let cur = crate::design::read::load(conn, kind, &t.table_ref()).await;
    back.end(conn).await;
    let cur = cur.ok()?.design;
    let mut bak = bak;
    align(&cur, &mut bak);
    if kind == DbKind::Postgres {
        follow_current_order(&cur, &mut bak);
    }
    let mut ctx = crate::design::ddl::PlanContext {
        table: t.table_ref(),
        server_version: conn.server_version().await.unwrap_or_default(),
        ..Default::default()
    };
    if kind == DbKind::Postgres {
        ctx.needs_using = crate::commands::design::pg_needs_using(conn, &cur, &bak).await;
    }
    let mut plan = crate::design::ddl::plan(kind, &ctx, Some(&cur), &bak);
    if !plan.needs_using.is_empty() {
        for u in &plan.needs_using {
            ctx.using.insert(u.column.clone(), u.suggestion.clone());
        }
        plan = crate::design::ddl::plan(kind, &ctx, Some(&cur), &bak);
    }
    Some((plan, cur, bak))
}

/// Inbound foreign keys as they are now: (child table, child columns, parent columns).
struct Fk {
    child: Tbl,
    cols: Vec<String>,
    parent_cols: Vec<String>,
    /// MySQL: the rules as written back (`ON DELETE … ON UPDATE …`).
    rules: String,
    /// MySQL: the constraint's name.
    name: String,
}

async fn inbound_fks(conn: &dyn RelationalConnection, kind: DbKind, t: &Tbl) -> Vec<Fk> {
    follow::edges(conn, kind, t)
        .await
        .unwrap_or_default()
        .into_iter()
        .map(|e| Fk {
            child: e.child,
            cols: e.cols,
            parent_cols: e.parent_cols,
            rules: e.rules,
            name: e.name,
        })
        .collect()
}

/// Streams a SELECT and calls `f` on every row; stops (returning false) at the deadline or
/// row cap.
async fn scan(
    conn: &dyn RelationalConnection,
    sql: &str,
    deadline: Instant,
    cap: u64,
    f: impl FnMut(&[RawValue]),
) -> DbResult<bool> {
    scan_until(conn, sql, deadline, cap, None, f).await
}

/// [`scan`] that also stops when `stop` is set.
async fn scan_until(
    conn: &dyn RelationalConnection,
    sql: &str,
    deadline: Instant,
    cap: u64,
    stop: Option<&AtomicBool>,
    mut f: impl FnMut(&[RawValue]),
) -> DbResult<bool> {
    let (tx, mut rx) = tokio::sync::mpsc::channel::<RowBatch>(4);
    let produce = conn.stream_rows(sql, tx);
    let consume = async {
        let mut n = 0u64;
        let mut all = true;
        while let Some(b) = rx.recv().await {
            if !all {
                continue;
            }
            if let RowBatch::Rows(rows) = b {
                for r in &rows {
                    f(r);
                }
                n += rows.len() as u64;
                if n >= cap || Instant::now() > deadline || stop.is_some_and(|s| s.load(std::sync::atomic::Ordering::Relaxed)) {
                    all = false;
                    rx.close();
                }
            }
        }
        all
    };
    let (p, all) = tokio::join!(produce, consume);
    if all {
        p?;
    }
    Ok(all)
}

// ---------------------------------------------------------------------------------------
// Items: what the backup records vs what is there now
// ---------------------------------------------------------------------------------------

fn items_of(a: &Attach) -> Vec<Item> {
    let mut v = Vec::new();
    for g in &a.grants {
        v.push(Item { kind: ItemKind::Grant, name: g.clone() });
    }
    if a.rls {
        v.push(Item { kind: ItemKind::Rls, name: if a.rls_forced { "forced".into() } else { "on".into() } });
    }
    for p in &a.policies {
        v.push(Item { kind: ItemKind::Policy, name: p.name.clone() });
    }
    for t in &a.triggers {
        v.push(Item { kind: ItemKind::Trigger, name: t.name.clone() });
    }
    for f in &a.inbound_fks {
        v.push(Item { kind: ItemKind::InboundFk, name: format!("{}.{}", f.table, f.name) });
    }
    for w in &a.views {
        v.push(Item { kind: ItemKind::View, name: w.name.clone() });
    }
    for (s, _) in &a.sequences {
        v.push(Item { kind: ItemKind::Sequence, name: if s.is_empty() { "AUTO_INCREMENT".into() } else { s.clone() } });
    }
    if a.comment.as_deref().is_some_and(|c| !c.is_empty()) {
        v.push(Item { kind: ItemKind::Comment, name: String::new() });
    }
    for p in &a.publications {
        v.push(Item { kind: ItemKind::Publication, name: p.clone() });
    }
    v
}

/// Splits the backup's items into kept (there now), to rebuild, and lost (can't be rebuilt:
/// the referencing table of a foreign key is gone).
async fn classify(
    conn: &dyn RelationalConnection,
    kind: DbKind,
    database: &str,
    bak: &Attach,
    cur: Option<&Attach>,
) -> (Vec<Item>, Vec<Item>, Vec<Item>) {
    let (mut keep, mut rebuild, mut lost) = (Vec::new(), Vec::new(), Vec::new());
    let cur_items: HashSet<(ItemKind, String)> =
        cur.map(items_of).unwrap_or_default().into_iter().map(|i| (i.kind, i.name)).collect();
    for it in items_of(bak) {
        let there = match it.kind {
            ItemKind::Sequence => false,
            ItemKind::Rls => cur.is_some_and(|c| c.rls && (c.rls_forced || !bak.rls_forced)),
            ItemKind::Comment => cur.is_some_and(|c| c.comment == bak.comment),
            _ => cur_items.contains(&(it.kind, it.name.clone())),
        };
        if it.kind == ItemKind::Sequence {
            rebuild.push(it);
            continue;
        }
        if there {
            keep.push(it);
            continue;
        }
        if it.kind == ItemKind::InboundFk {
            if let Some(f) = bak.inbound_fks.iter().find(|f| format!("{}.{}", f.table, f.name) == it.name) {
                let child = Tbl { database: database.to_owned(), schema: f.schema.clone(), name: f.table.clone() };
                if !table_exists(conn, kind, &child).await.unwrap_or(false) {
                    lost.push(it);
                    continue;
                }
            }
        }
        rebuild.push(it);
    }
    (keep, rebuild, lost)
}

// ---------------------------------------------------------------------------------------
// Preview
// ---------------------------------------------------------------------------------------

/// What the preview needs from the app: the target connection's profile.
pub struct Target<'a> {
    pub cfg: &'a crate::store::config::ConnectionConfig,
    pub database: &'a str,
}

fn new_name(name: &str, now_ms: i64) -> String {
    use crate::schedule::time::{civil_from_days, LocalTz, Tz};
    let utc = now_ms.div_euclid(1000);
    let local = utc + LocalTz::current().offset(utc);
    let (y, m, d) = civil_from_days(local.div_euclid(86_400));
    let secs = local.rem_euclid(86_400);
    let t = format!("{y:04}{m:02}{d:02}_{:02}{:02}", secs / 3600, secs % 3600 / 60);
    let mut base: String = name.chars().take(40).collect();
    base.push_str("_restored_");
    base.push_str(&t);
    base
}

pub async fn preview(
    b: &Backups,
    conn: &dyn RelationalConnection,
    target: &Target<'_>,
    entry: &Entry,
    req: &Request,
) -> DbResult<Preview> {
    let limited = wait_limit(conn, target.cfg.kind).await?;
    let r = Box::pin(preview_reads(b, conn, target, entry, req)).await;
    wait_limit_end(conn, limited).await;
    r
}

async fn preview_reads(
    b: &Backups,
    conn: &dyn RelationalConnection,
    target: &Target<'_>,
    entry: &Entry,
    req: &Request,
) -> DbResult<Preview> {
    let kind = target.cfg.kind;
    if entry.kind != kind {
        return Err(DbError::query(trs!(BACKUP_OTHER_KIND)).with_code("BACKUP_OTHER_KIND"));
    }
    if kind == DbKind::Mysql {
        // The preview loads the backup's rows to compare them (a connection of its own).
        mysql_restore_mode(conn).await?;
    }
    let mut recs = read_tables(b, entry)?;
    crate::plain_strings::old_definitions(conn, kind, &mut recs).await?;
    old_defaults(kind, &mut recs);
    let now = crate::store::history::now_ms();
    let list: Vec<Tbl> = recs.iter().map(|r| tbl_of(kind, target.database, r)).collect();
    if kind == DbKind::Postgres {
        // The lock every read below needs, taken first under the transaction's lock_timeout:
        // a table another connection holds stops here with its own message, not in a
        // size lookup that would hide the error.
        for t in &list {
            if table_exists(conn, kind, t).await? {
                conn.execute(&format!("LOCK TABLE {} IN ACCESS SHARE MODE", t.qualified(kind)), 0).await.map_err(lock_wait)?;
            }
        }
    }
    children_moved(b, conn, kind, entry, target.database, &mut recs).await?;
    let recs = recs;
    let sizes = super::size::tables(conn, kind, &list).await;
    let mut tables: Vec<TablePreview> = Vec::new();
    let mut plans: Vec<KeyPlan> = Vec::new();
    let mut doomed: HashMap<usize, Doomed> = HashMap::new();
    let deadline = Instant::now() + COUNT_TIME;
    let mut total_rows = 0u64;
    let mut rows_reader: Option<Rows> = None;
    let mut trigger_rights: Option<bool> = None;
    let mut columns: Vec<(Tbl, Vec<spread::Change>)> = Vec::new();
    for (idx, rec) in recs.iter().enumerate() {
        let t = tbl_of(kind, target.database, rec);
        let id = rec_id(rec);
        let managed = rec.schema.as_deref().is_some_and(|s| MANAGED_SCHEMAS.contains(&s));
        let selected = if req.tables.is_empty() { !managed } else { req.tables.contains(&id) };
        let backup_rows = entry.tables.iter().find(|x| x.name == rec.name && x.schema == rec.schema).map_or(0, |x| x.rows);
        let exists = table_exists(conn, kind, &t).await?;
        let est = sizes.get(&t);
        let mut p = TablePreview {
            id,
            schema: rec.schema.clone(),
            name: rec.name.clone(),
            selected,
            managed,
            backup_rows,
            current_rows: if exists { est.and_then(|e| e.rows) } else { None },
            current_exact: est.is_some_and(|e| e.exact),
            exists,
            structure_only: rec.structure_only,
            partial: rec.partial.clone(),
            key: rec.key.clone(),
            ..Default::default()
        };
        let empty = empty_in_old_snapshot(entry, rec, backup_rows);
        if empty && was_partitioned(conn, rec, &t, exists).await {
            p.method = Method::Blocked;
            p.blocked = Some(trs!(BACKUP_SNAPSHOT_NO_PARTITIONS).into());
            tables.push(p);
            continue;
        }
        if empty && !exists {
            p.notices.push(Notice { code: "emptyInSnapshot", tables: Vec::new() });
        }
        if req.as_new {
            p.method = if rec.design.is_some() { Method::NewTable } else { Method::Blocked };
            if rec.design.is_none() {
                p.blocked = Some(trs!(BACKUP_NO_DESIGN_FOR_NEW).into());
            }
            p.new_name = Some(new_name(&rec.name, now));
            p.lost = items_of(&rec.attach);
            if selected {
                total_rows += backup_rows;
                tables.push(p);
            } else {
                tables.push(p);
            }
            continue;
        }
        let cur_rec = if exists { capture::table_rec(conn, kind, &t).await.ok() } else { None };
        let (keep, rebuild, lost) = classify(conn, kind, target.database, &rec.attach, cur_rec.as_ref().map(|r| &r.attach)).await;
        p.keep = keep;
        p.rebuild = rebuild;
        p.lost = lost;
        if !rec.structure_only && kind == DbKind::Sqlite {
            let (again, stale) = rowids::search_tables(conn, &t, &rec.attach).await?;
            p.rebuild.extend(again.into_iter().map(|name| Item { kind: ItemKind::SearchIndex, name }));
            p.lost.extend(stale.into_iter().map(|name| Item { kind: ItemKind::SearchIndex, name }));
        }
        let mut same_structure = false;
        let mut changes = Vec::new();
        if !exists {
            p.method = if rec.structure_only { Method::Structure } else { Method::Create };
        } else {
            match structure_plan(conn, kind, &t, rec).await {
                Some((plan, now, then)) => {
                    same_structure = plan.ddl_count() == 0;
                    p.changes = plan.changes.iter().map(|c| c.text.clone()).collect();
                    if !plan.errors.is_empty() {
                        p.method = Method::Blocked;
                        p.blocked = Some(plan.errors.join(trs!(BACKUP_CLAUSE_SEP)));
                    } else if same_structure {
                        p.method = if rec.structure_only {
                            Method::Structure
                        } else if rec.key.is_empty() {
                            Method::Replace
                        } else {
                            Method::Merge
                        };
                        // (Without rows in the backup there is nothing to swap the table for.)
                        if kind == DbKind::Mysql
                            && !rec.structure_only
                            && !rec.attach.engine.as_deref().unwrap_or("InnoDB").eq_ignore_ascii_case("InnoDB")
                        {
                            p.method = Method::Rebuild;
                            p.swap_reason = Some("engine".into());
                        }
                    } else {
                        p.method = match kind {
                            DbKind::Postgres => Method::AlterMerge,
                            _ => Method::Rebuild,
                        };
                        if rec.structure_only {
                            p.method = if kind == DbKind::Postgres { Method::Structure } else { Method::Blocked };
                            if kind != DbKind::Postgres {
                                p.blocked = Some(trs!(BACKUP_STRUCTURE_ONLY_REBUILD).into());
                            }
                        }
                        if kind == DbKind::Postgres {
                            changes = spread::changes(&now, &then);
                        }
                        for c in now.columns.iter().filter(|_| p.method != Method::Blocked) {
                            match then.column(&c.id) {
                                None => p.dropped_columns.push(c.name.clone()),
                                Some(b) if values_may_change(kind, (&now, c), (&then, b)) => p.retyped_columns.push(c.name.clone()),
                                _ => {}
                            }
                        }
                    }
                }
                None => {
                    // No designer model: compare the column lists only.
                    let cur_cols: Vec<String> = cur_rec.as_ref().map(|r| r.columns.iter().map(|c| c.name.clone()).collect()).unwrap_or_default();
                    let bak_cols: Vec<String> = rec.columns.iter().map(|c| c.name.clone()).collect();
                    same_structure = cur_cols == bak_cols;
                    if same_structure {
                        p.method = if rec.structure_only {
                            Method::Structure
                        } else if rec.key.is_empty() {
                            Method::Replace
                        } else {
                            Method::Merge
                        };
                    } else {
                        p.method = Method::Blocked;
                        p.blocked = Some(trs!(BACKUP_STRUCTURE_UNKNOWN).into());
                    }
                }
            }
            if rec.partial.is_some() && matches!(p.method, Method::Replace) {
                p.method = Method::Blocked;
                p.blocked = Some(trs!(BACKUP_PARTIAL_NEEDS_KEY).into());
            }
            // MySQL partial rows into a swapped table: the rebuild carries over every row the
            // backup doesn't have, so nothing else to do here.
            // Triggers that will fire.
            if let Some(cr) = &cur_rec {
                let enabled: Vec<String> = cr.attach.triggers.iter().filter(|t| t.enabled).map(|t| t.name.clone()).collect();
                // MySQL can't pause triggers: a BEFORE UPDATE that sets `updated_at` would change
                // every row written back, and the check before commit would undo the restore.
                // Such tables are swapped: the new table has no triggers while it is filled, and
                // they are re-created as defined afterwards.
                if kind == DbKind::Mysql && !enabled.is_empty() && matches!(p.method, Method::Merge | Method::Replace) {
                    p.method = Method::Rebuild;
                    p.swap_reason = Some("triggers".into());
                }
                // A swap re-creates the triggers on the new table: an account that can't create
                // triggers can't restore it in place; said here, before the
                // restore button, instead of after it (the restore's own check stays).
                if kind == DbKind::Mysql && p.swap_reason.is_some() && !cr.attach.triggers.is_empty() {
                    let ok = match trigger_rights {
                        Some(ok) => ok,
                        None => {
                            let ok = mysql_may_create_triggers(conn).await;
                            trigger_rights = Some(ok);
                            ok
                        }
                    };
                    if !ok {
                        p.method = Method::Blocked;
                        p.blocked = Some(trs!(BACKUP_NO_TRIGGER_RIGHTS_PREVIEW).into());
                    }
                }
                let fire = (kind == DbKind::Mysql && matches!(p.method, Method::Merge | Method::Replace))
                    || (kind == DbKind::Postgres && !enabled.is_empty() && !pg_owner(conn, &t).await);
                if fire {
                    p.triggers_fire = enabled;
                }
            }
        }
        if p.method == Method::Blocked {
            (p.dropped_columns, p.retyped_columns) = (Vec::new(), Vec::new());
        }
        // Rows the backup has get their values back whatever the type; only the others change.
        if selected && !p.retyped_columns.is_empty() && !rec.structure_only && rec.partial.is_none() && !rec.key.iter().any(|k| p.retyped_columns.contains(k)) {
            let rr = match rows_reader.as_mut() {
                Some(r) => r,
                None => rows_reader.insert(Rows::open(b, entry)?),
            };
            let sp = savepoint(conn, kind).await?;
            let none = no_row_added(conn, kind, &t, rec, idx, rr, deadline).await;
            savepoint_end(conn, sp).await;
            if none? {
                p.retyped_columns.clear();
            }
        }
        p.replaces_all = exists && rec.key.is_empty() && rec.partial.is_none() && matches!(p.method, Method::Replace | Method::Rebuild | Method::AlterMerge);
        if p.replaces_all && same_structure && selected {
            p.compare_tried = true;
            let rr = match rows_reader.as_mut() {
                Some(r) => r,
                None => rows_reader.insert(Rows::open(b, entry)?),
            };
            // No key: each row of the table now is one of the backup's, or new.
            let mut have: HashMap<u128, u64> = HashMap::new();
            let (mut n_backup, mut n_now, mut new) = (0u64, 0u64, 0u64);
            while let Some(rows) = rr.next(idx)? {
                n_backup += rows.len() as u64;
                if n_backup <= COUNT_ROWS {
                    rows.iter().for_each(|r| *have.entry(typed_hash(r.iter())).or_default() += 1);
                }
            }
            if n_backup <= COUNT_ROWS {
                let sql = capture::select_sql(kind, &t, rec, None, false);
                let sp = savepoint(conn, kind).await?;
                let all = scan(conn, &sql, deadline, COUNT_ROWS, |r| {
                    n_now += 1;
                    match have.get_mut(&typed_hash(r.iter())) {
                        Some(n) if *n > 0 => *n -= 1,
                        _ => new += 1,
                    }
                })
                .await;
                savepoint_end(conn, sp).await;
                match all.map_err(lock_wait) {
                    Ok(true) => {
                        p.counted_all = true;
                        (p.new_rows, p.missing_rows, p.counted_rows) = (Some(new), Some(have.values().sum()), Some(n_now));
                    }
                    Err(e) if e.code.as_deref() == Some("BACKUP_TABLE_LOCKED") => return Err(e),
                    _ => {}
                }
            }
        }
        // Row comparison (same structure, a key, whole rows in the backup).
        if exists && same_structure && selected && !rec.structure_only && !rec.key.is_empty() {
            p.compare_tried = true;
            let rr = match rows_reader.as_mut() {
                Some(r) => r,
                None => rows_reader.insert(Rows::open(b, entry)?),
            };
            let key_idx: Vec<usize> = rec.key.iter().filter_map(|k| rec.columns.iter().position(|c| &c.name == k)).collect();
            let own = rowids::compared(kind, rec);
            let mut map: HashMap<u128, u128> = HashMap::new();
            let mut saved = MovedRows::of(rec);
            let mut over = false;
            while let Some(rows) = rr.next(idx)? {
                for row in rows {
                    if map.len() as u64 >= COUNT_ROWS {
                        over = true;
                        break;
                    }
                    let k = typed_hash(key_idx.iter().filter_map(|i| row.get(*i)));
                    map.insert(k, typed_hash(own.iter().filter_map(|i| row.get(*i))));
                    saved.take(&row);
                }
            }
            if !over {
                let sql = capture::select_sql(kind, &t, rec, None, false);
                let mut seen: HashSet<u128> = HashSet::new();
                let (mut new, mut changed) = (0u64, 0u64);
                let sp = savepoint(conn, kind).await?;
                let mut gone = Doomed::default();
                if req.delete_new_rows && rec.partial.is_none() {
                    gone = Doomed::of(rec, &follow::edges(conn, kind, &t).await.unwrap_or_default());
                    savepoint_end(conn, sp).await;
                }
                let all = scan(conn, &sql, deadline, COUNT_ROWS, |row| {
                    let k = typed_hash(key_idx.iter().filter_map(|i| row.get(*i)));
                    match map.get(&k) {
                        Some(h) => {
                            seen.insert(k);
                            if *h != typed_hash(own.iter().filter_map(|i| row.get(*i))) {
                                changed += 1;
                            }
                        }
                        None => {
                            new += 1;
                            gone.take(row, &key_idx);
                        }
                    }
                })
                .await;
                savepoint_end(conn, sp).await;
                // Another connection's lock: say so rather than show counts from no rows.
                let mut all = match all.map_err(lock_wait) {
                    Ok(all) => all,
                    Err(e) if e.code.as_deref() == Some("BACKUP_TABLE_LOCKED") => return Err(e),
                    Err(_) => false,
                };
                // Rows under a key the backup doesn't have, but the database takes for one it has
                // (letter case): the restore writes over them.
                let mut same = HashSet::new();
                if all && new > 0 && map.len() > seen.len() {
                    same = same_keys(b, conn, kind, entry, (idx, &t, rec), &key_idx, &seen, deadline).await?;
                    gone.rows.retain(|(k, _)| !same.contains(k));
                    all = Instant::now() < deadline;
                }
                let over = same.len() as u64;
                new -= over.min(new);
                p.counted_all = all;
                p.changed_rows = Some(changed + over);
                p.missing_rows = Some((map.len() as u64 - seen.len() as u64).saturating_sub(over));
                // (A SQLite table rebuilt keeps such rows as new ones.)
                if selected && (!rec.moved.is_empty() || rec.partial.is_some()) && !(kind == DbKind::Sqlite && p.method == Method::Rebuild) {
                    let sp = savepoint(conn, kind).await?;
                    let keys = if rec.moved.is_empty() { Ok(Keys::default()) } else { keys_to_put_back(conn, kind, &t, rec, &saved).await };
                    let fks = follow::outbound(conn, kind, &t).await;
                    savepoint_end(conn, sp).await;
                    plans.push(KeyPlan {
                        idx: tables.len(),
                        t: t.clone(),
                        key: rec.key.clone(),
                        swapped: p.method == Method::Rebuild,
                        fks: fks?,
                        keys: keys.map_err(lock_wait)?,
                    });
                }
                if rec.partial.is_none() {
                    p.new_rows = Some(new);
                    if all {
                        doomed.insert(tables.len(), gone);
                    }
                }
            }
        }
        if selected {
            total_rows += backup_rows.max(p.current_rows.unwrap_or(0));
            if exists && kind == DbKind::Postgres {
                columns.push((t, changes));
            }
        }
        tables.push(p);
    }
    notices(&recs, &mut tables, req.as_new);
    // Columns that can't be changed without changing tables nobody backs up.
    for (t, own) in &columns {
        let Some(why) = spread::refusal(conn, t, own, &columns, |x| in_backup(entry, x)).await.map_err(lock_wait)? else { continue };
        if let Some(p) = tables.iter_mut().find(|p| p.schema == t.schema && p.name == t.name && p.method != Method::Blocked) {
            p.method = Method::Blocked;
            p.blocked = Some(why);
            (p.dropped_columns, p.retyped_columns) = (Vec::new(), Vec::new());
        }
    }
    settle_keys(&mut plans);
    for plan in plans.iter().filter(|p| !p.keys.is_empty()) {
        let Some(p) = tables.get_mut(plan.idx) else { continue };
        let back = (plan.keys.back.len() + plan.keys.along.len()) as u64;
        (p.keys_back, p.keys_kept) = (Some(back), Some(plan.keys.stay.len() as u64));
        p.missing_rows = p.missing_rows.map(|n| n.saturating_sub(back));
        p.new_rows = p.new_rows.map(|n| n.saturating_sub(back));
        if let Some(gone) = doomed.get_mut(&plan.idx) {
            let back: HashSet<u128> = plan.keys.back.iter().chain(&plan.keys.along).map(|(_, to)| hash_values(to.iter())).collect();
            gone.rows.retain(|(k, _)| !back.contains(k));
        }
    }
    let sp = savepoint(conn, kind).await?;
    let refused = Box::pin(preview_linked(conn, kind, &recs, &list, &mut tables, &doomed, req, deadline)).await;
    savepoint_end(conn, sp).await;
    let refused = refused.map_err(lock_wait)?;
    let production = target.cfg.environment == crate::store::config::Environment::Prod;
    let here = super::model::Origin::of(target.cfg, Some(target.database).filter(|d| !d.is_empty()));
    let other_place = other_place((&entry.conn_name, &entry.origin), (&target.cfg.name, &here));
    let confirm_name = if production || other_place.is_some() {
        Some(confirm_text(target))
    } else {
        None
    };
    let atomic = match kind {
        DbKind::Mysql => tables.iter().filter(|t| t.selected).all(|t| matches!(t.method, Method::Merge | Method::Replace)),
        _ => true,
    };
    Ok(Preview {
        entry: entry.clone(),
        tables,
        atomic,
        lock_secs: (total_rows / ROWS_PER_SEC).max(1),
        production,
        other_place,
        confirm_name,
        as_new: req.as_new,
        delete_new_rows: req.delete_new_rows,
        refused,
    })
}

/// Whether a value of column `a` (of table `now`) may become another one as `b` (of `then`).
fn values_may_change(kind: DbKind, (now, a): (&TableDesign, &crate::design::model::Column), (then, b): (&TableDesign, &crate::design::model::Column)) -> bool {
    // MySQL builds the table again without its strict mode: letters the old character set
    // doesn't have and a NULL where none may be are replaced.
    let charset = |t: &TableDesign, c: &crate::design::model::Column| {
        let name = c.charset.as_ref().or(t.options.charset.as_ref()).map(|s| s.to_ascii_lowercase());
        name.map(|s| if s == "utf8" { "utf8mb3".to_owned() } else { s })
    };
    crate::design::ddl::type_changed(kind, a, b)
        // (A column that is generated again gets computed values.)
        || (b.generated.is_some() && b.generated != a.generated)
        || (kind == DbKind::Mysql
            && ((a.nullable && !b.nullable) || (crate::design::types::takes_charset(kind, &b.data_type) && charset(now, a) != charset(then, b))))
}

/// Whether every row there now has a key the backup has. `false` also when nobody can tell: no
/// key, too many rows, no time left.
async fn no_row_added(conn: &dyn RelationalConnection, kind: DbKind, t: &Tbl, rec: &TableRec, idx: usize, rows: &mut Rows, deadline: Instant) -> DbResult<bool> {
    let at: Vec<usize> = rec.key.iter().filter_map(|k| rec.columns.iter().position(|c| &c.name == k)).collect();
    if at.is_empty() {
        return Ok(false);
    }
    let mut have: HashSet<u128> = HashSet::new();
    while let Some(batch) = rows.next(idx)? {
        if have.len() as u64 >= COUNT_ROWS {
            return Ok(false);
        }
        have.extend(batch.iter().map(|row| typed_hash(at.iter().filter_map(|i| row.get(*i)))));
    }
    let keys = TableRec { columns: at.iter().filter_map(|i| rec.columns.get(*i).cloned()).collect(), ..Default::default() };
    let mut added = false;
    let all = scan(conn, &capture::select_sql(kind, t, &keys, None, false), deadline, COUNT_ROWS, |row| added |= !have.contains(&typed_hash(row.iter()))).await;
    Ok(all.unwrap_or(false) && !added)
}

/// A table without rows in a PostgreSQL snapshot from before 1.15.1, whose tables don't say
/// whether they are partitioned: those snapshots left the partitions out.
fn empty_in_old_snapshot(entry: &Entry, rec: &TableRec, rows: u64) -> bool {
    entry.kind == DbKind::Postgres && entry.source.is_snapshot() && rec.relation.is_none() && !rec.structure_only && rows == 0
}

/// It is partitioned now, or has an index of a partitioned table (`CREATE INDEX … ON ONLY`).
async fn was_partitioned(conn: &dyn RelationalConnection, rec: &TableRec, t: &Tbl, exists: bool) -> bool {
    let index = |s: &String| (s.starts_with("CREATE INDEX ") || s.starts_with("CREATE UNIQUE INDEX ")) && s.contains(" ON ONLY ");
    if statements(&rec.ddl).iter().any(index) {
        return true;
    }
    let sql = format!("SELECT relkind FROM pg_class WHERE oid = {}::regclass", lit(DbKind::Postgres, &t.qualified(DbKind::Postgres)));
    exists && query(conn, &sql).await.ok().and_then(|r| r.first().map(|x| get(x, 0) == "p")).unwrap_or(false)
}

/// What the backup doesn't have, and what the tables about to be made aren't any more.
fn notices(recs: &[TableRec], tables: &mut [TablePreview], as_new: bool) {
    let made: Vec<Option<String>> = tables.iter().map(|p| (p.selected && p.method != Method::Blocked && (as_new || !p.exists)).then(|| p.new_name.clone().unwrap_or_else(|| p.id.clone()))).collect();
    let mut out: Vec<Vec<Notice>> = Vec::new();
    for (rec, p) in recs.iter().zip(tables.iter()) {
        let mut v = Vec::new();
        let relation = rec.relation.clone().unwrap_or_default();
        for l in &relation.left_out {
            match l.why.as_str() {
                "foreignTable" => v.push(Notice { code: "foreignRows", tables: l.tables.clone() }),
                "rowSecurity" => v.push(Notice { code: "hiddenRows", tables: Vec::new() }),
                _ => {}
            }
        }
        if p.method != Method::Blocked && (as_new || !p.exists) {
            if relation.partitioned {
                // The partitions with rows, at any depth.
                let (mut above, mut below, mut seen) = (vec![p.id.clone()], Vec::new(), HashSet::new());
                while let Some(id) = above.pop() {
                    if !seen.insert(id.clone()) {
                        continue;
                    }
                    for (r, name) in recs.iter().zip(&made) {
                        let Some(x) = r.relation.as_ref().filter(|x| x.parents.contains(&id)) else { continue };
                        if x.partitioned {
                            above.push(rec_id(r));
                        } else {
                            below.extend(name.clone());
                        }
                    }
                }
                v.push(Notice { code: "partitionsApart", tables: below });
            } else if rec.structure_only {
                v.push(Notice { code: "structureMade", tables: Vec::new() });
            }
            if !relation.parents.is_empty() {
                v.push(Notice { code: "notAttached", tables: relation.parents.clone() });
            }
        }
        out.push(v);
    }
    for (p, v) in tables.iter_mut().zip(out) {
        p.notices.extend(v);
    }
}

/// Whether `t` is one of the backup's tables (and could be ticked).
fn in_backup(entry: &Entry, t: &Tbl) -> bool {
    entry.tables.iter().any(|x| x.schema == t.schema && x.name == t.name)
}

/// [`spread::refusal`] again with the tables locked: a partition attached, or a column added,
/// after the preview was made counts too.
async fn columns_still_fit(conn: &dyn RelationalConnection, entry: &Entry, work: &[Work<'_>]) -> DbResult<()> {
    let kind = DbKind::Postgres;
    let mut columns = Vec::new();
    for w in work.iter().filter(|w| w.p.exists) {
        let plan = match w.p.method {
            Method::AlterMerge | Method::Structure => structure_plan(conn, kind, &w.t, w.rec).await,
            _ => None,
        };
        columns.push((w.t.clone(), plan.map(|(_, now, then)| spread::changes(&now, &then)).unwrap_or_default()));
    }
    for (t, own) in &columns {
        if let Some(why) = spread::refusal(conn, t, own, &columns, |x| in_backup(entry, x)).await? {
            return Err(DbError::query(tr!(BACKUP_TABLE_BLOCKED, table = t.display(), why)).with_code("BACKUP_TABLE_BLOCKED"));
        }
    }
    Ok(())
}

/// `None`: the same place. Else both, for people to read, with what tells them apart.
pub fn other_place(from: (&str, &Origin), to: (&str, &Origin)) -> Option<OtherPlace> {
    if from.1.same_place(to.1) {
        return None;
    }
    let by_user = from.1.by_user() || to.1.by_user();
    let mut then = place(from.0, from.1, by_user);
    if by_user && from.1.user.is_none() {
        then = tr!(BACKUP_PLACE_NO_PROJECT, place = then);
    }
    Some(OtherPlace { from: then, to: place(to.0, to.1, by_user) })
}

/// Where a connection leads, for people to read: its name, server and database.
pub fn place_of(cfg: &crate::store::config::ConnectionConfig) -> String {
    let o = Origin::of(cfg, None);
    place(&cfg.name, &o, o.by_user())
}

fn place(name: &str, o: &Origin, by_user: bool) -> String {
    use super::model::Via;
    let mut parts = vec![name.to_owned()];
    let via = o.via.as_deref().unwrap_or_default();
    let ssh: Vec<&str> = via.iter().filter_map(|v| if let Via::Ssh { server } = v { Some(server.as_str()) } else { None }).collect();
    if !ssh.is_empty() {
        parts.push(tr!(BACKUP_PLACE_SSH, servers = ssh.join(" → ")));
    }
    let mut host = o.host.as_ref().map(|h| o.port.map_or_else(|| h.clone(), |p| format!("{h}:{p}")));
    for v in via {
        match v {
            Via::Servers { at } => host = Some(at.clone()),
            Via::Unknown => host = Some(trs!(BACKUP_PLACE_UNKNOWN).to_owned()),
            Via::Ssh { .. } => {}
        }
    }
    parts.extend(o.user.as_ref().filter(|_| by_user).map(|u| tr!(BACKUP_PLACE_USER, user = u)));
    parts.extend(host);
    parts.extend(o.file.clone());
    parts.extend(o.database.clone());
    parts.join(" · ")
}

/// What the user types to confirm: the database name, or the connection name for SQLite.
pub fn confirm_text(t: &Target<'_>) -> String {
    if t.cfg.kind == DbKind::Sqlite || t.database.is_empty() {
        t.cfg.name.clone()
    } else {
        t.database.to_owned()
    }
}

async fn pg_owner(conn: &dyn RelationalConnection, t: &Tbl) -> bool {
    let sql = format!(
        "SELECT pg_has_role(current_user, c.relowner, 'USAGE') FROM pg_class c WHERE c.oid = {}::regclass",
        lit(DbKind::Postgres, &t.qualified(DbKind::Postgres))
    );
    query(conn, &sql).await.ok().and_then(|r| r.first().map(|x| get(x, 0) == "t")).unwrap_or(false)
}

/// The rows of a table that a restore would delete, as the keys pointing at them see them.
#[derive(Default)]
struct Doomed {
    /// The columns foreign keys point at, and where they are in the backup's rows.
    cols: Vec<(String, usize)>,
    /// Key (hashed) and the values of `cols`.
    rows: Vec<(u128, Vec<RawValue>)>,
    /// Too many to remember.
    over: bool,
}

impl Doomed {
    fn of(rec: &TableRec, edges: &[Edge]) -> Self {
        let mut cols: Vec<(String, usize)> = Vec::new();
        for c in edges.iter().flat_map(|e| &e.parent_cols) {
            let at = rec.columns.iter().position(|x| x.name.eq_ignore_ascii_case(c));
            if let Some(i) = at.filter(|i| !cols.iter().any(|(_, x)| x == i)) {
                cols.push((c.clone(), i));
            }
        }
        Doomed { cols, ..Default::default() }
    }
    fn take(&mut self, row: &[RawValue], key: &[usize]) {
        if self.cols.is_empty() {
            return;
        }
        if self.rows.len() >= 100_000 {
            self.over = true;
            return;
        }
        let k = hash_values(key.iter().filter_map(|i| row.get(*i)));
        self.rows.push((k, self.cols.iter().filter_map(|(_, i)| row.get(*i).cloned()).collect()));
    }
    /// The values `e` points at, hashed; `None`: not known.
    fn targets(&self, e: &Edge) -> Option<HashSet<u128>> {
        let at: Option<Vec<usize>> = e.parent_cols.iter().map(|c| self.cols.iter().position(|(x, _)| x.eq_ignore_ascii_case(c))).collect();
        let at = at.filter(|_| !self.over)?;
        Some(self.rows.iter().map(|(_, r)| hash_values(at.iter().filter_map(|i| r.get(*i)))).collect())
    }
}

/// A restore with the new rows of `p` gone deletes rows there. When none were counted the
/// table keeps everything: rows added since then weren't confirmed.
fn deletes(p: &TablePreview, delete_new: bool) -> bool {
    p.selected && p.exists && (p.replaces_all || delete_new && p.partial.is_none() && !(p.counted_all && p.new_rows == Some(0) && p.keys_back.unwrap_or(0) == 0))
}

/// Every row of `p` ends as in the backup, whatever happens to it on the way.
fn comes_back(p: &TablePreview, delete_new: bool) -> bool {
    p.selected && p.exists && p.partial.is_none() && !p.structure_only && (p.replaces_all || delete_new)
}

/// What deleting rows takes along in other tables (`cascade`, `cascade_further`,
/// `linked_from`); the reason when the restore will refuse that.
#[allow(clippy::too_many_arguments)] // one call site
async fn preview_linked(
    conn: &dyn RelationalConnection,
    kind: DbKind,
    recs: &[TableRec],
    list: &[Tbl],
    tables: &mut [TablePreview],
    doomed: &HashMap<usize, Doomed>,
    req: &Request,
    deadline: Instant,
) -> DbResult<Option<String>> {
    let from: Vec<(usize, &Tbl)> = list.iter().enumerate().filter(|(i, _)| tables.get(*i).is_some_and(|p| deletes(p, req.delete_new_rows))).collect();
    // A SQLite table built again switches the foreign keys off for the whole restore.
    let off = kind == DbKind::Sqlite && tables.iter().any(|p| p.selected && p.method == Method::Rebuild);
    if req.as_new || off {
        return Ok(None);
    }
    let starts = restore_starts(recs.iter().zip(list).zip(tables.iter()).map(|((r, t), p)| (r, t, p)), req);
    let g = match Box::pin(linked_tables(conn, kind, &starts, req)).await {
        Ok(g) => g,
        Err(e) if e.code.as_deref() == Some(LINKED_NOT_SAVED) => return Ok(Some(e.message)),
        Err(e) => return Err(e),
    };
    for n in g.nodes.iter().filter(|n| n.through.is_some() && !n.partitioned && !list.iter().any(|x| same_table(x, &n.t))) {
        if let Err(e) = may_lock(conn, kind, &n.t).await {
            let e = linked_denied(e, &n.t, req.delete_new_rows && !g.by_update(&starts));
            return if e.code.as_deref() == Some(LINKED_NOT_SAVED) { Ok(Some(e.message)) } else { Err(e) };
        }
    }
    for (i, (rec, t)) in recs.iter().zip(list).enumerate() {
        // (Children that follow a primary key put back aren't worth a question.)
        let told = |e: &&Edge| e.on_update == follow::Act::Set || e.parent_cols.iter().any(|c| !follow::named(&rec.key, c));
        let hits: Vec<&Hit> = starts.iter().filter(|(x, h)| x == t && !h.delete).map(|(_, h)| h).collect();
        let reached = g.edges_of(t).iter().filter(told).filter(|e| hits.iter().any(|h| h.through(e).is_some()));
        let mut names: Vec<Tbl> = reached.flat_map(|e| (!e.partitioned).then(|| e.child.clone()).into_iter().chain(g.beyond(&e.child))).collect();
        names.retain(|x| !list.iter().zip(tables.iter()).any(|(y, p)| same_table(x, y) && comes_back(p, req.delete_new_rows)));
        if let Some(p) = tables.get_mut(i) {
            p.cascade_cleared = names.iter().map(Tbl::display).collect::<std::collections::BTreeSet<_>>().into_iter().collect();
        }
    }
    let mut linked: Vec<(usize, String)> = Vec::new();
    for (idx, t) in from {
        let Some(p) = tables.get(idx) else { continue };
        // MySQL: a table that is swapped takes no rows along; those pointing at a deleted one stay.
        let (id, whole, swapped) = (p.id.clone(), p.replaces_all, kind == DbKind::Mysql && p.method == Method::Rebuild);
        let mut cascade: Vec<Cascade> = Vec::new();
        let mut further: Vec<Tbl> = Vec::new();
        // (Nothing follows from here: the graph left these out, but they may block.)
        let only_block = if g.at(t).is_none() { follow::edges(conn, kind, t).await? } else { Vec::new() };
        for e in g.edges_of(t).iter().chain(&only_block).filter(|e| !e.partitioned) {
            let place = list.iter().position(|x| same_table(x, &e.child));
            let child = place.and_then(|i| tables.get(i));
            let back = child.is_some_and(|c| comes_back(c, req.delete_new_rows));
            let action = match Hit::delete().through(e) {
                Some(h) if h.delete => "cascade",
                Some(_) => "setNull",
                // (SQLite: rows put back in the same transaction are in time.)
                None if back || whole && kind == DbKind::Sqlite => continue,
                None => "restrict",
            };
            let mut rows = None;
            if !back {
                // A table restored too may get some of them back: no number then.
                let restored = child.is_some_and(|c| c.selected && !c.structure_only);
                // (Swapped: the restore looks itself, see `left_pointing`.)
                if !restored && !(swapped && !whole) {
                    rows = count_pointing(conn, kind, e, if whole { None } else { doomed.get(&idx).and_then(|d| d.targets(e)) }, whole, deadline).await?;
                }
                if rows == Some(0) {
                    continue;
                }
            }
            let action = match () {
                _ if !swapped => action,
                _ if whole => "dangling",
                _ => "stops",
            };
            if !swapped && action != "restrict" {
                further.extend(g.beyond(&e.child));
                if let Some(i) = place.filter(|_| !back) {
                    linked.push((i, id.clone()));
                }
            }
            let table = e.child.display();
            if !back && !cascade.iter().any(|c| c.table == table && c.action == action && c.rows.is_none() && rows.is_none()) {
                cascade.push(Cascade { table, rows, action: action.into() });
            }
        }
        // Rows that go further down can be pointed at too, by a key that doesn't let them.
        let gone: Vec<&follow::Node> = g.nodes.iter().filter(|_| !swapped).filter(|n| n.through.as_ref().is_some_and(|h| h.delete) && (cascade.iter().any(|c| c.table == n.t.display()) || further.contains(&n.t))).collect();
        for e in gone.iter().flat_map(|n| &n.edges).filter(|e| !e.partitioned && Hit::delete().through(e).is_none()) {
            let back = list.iter().zip(tables.iter()).any(|(x, c)| same_table(x, &e.child) && comes_back(c, req.delete_new_rows));
            let table = e.child.display();
            if !back && !cascade.iter().any(|c| c.table == table) {
                cascade.push(Cascade { table, rows: None, action: "restrict".into() });
            }
        }
        let mut names: Vec<String> = Vec::new();
        for f in &further {
            let place = list.iter().position(|x| same_table(x, f));
            if place.and_then(|i| tables.get(i)).is_some_and(|c| comes_back(c, req.delete_new_rows)) {
                continue;
            }
            linked.extend(place.map(|i| (i, id.clone())));
            let name = f.display();
            if !names.contains(&name) && !cascade.iter().any(|c| c.table == name && c.action != "restrict") {
                names.push(name);
            }
        }
        if let Some(p) = tables.get_mut(idx) {
            (p.cascade, p.cascade_further) = (cascade, names);
        }
    }
    // (MySQL runs no trigger for what a foreign key does; the restored tables' own are paused.)
    if kind != DbKind::Mysql && tables.iter().any(|p| !p.cascade.is_empty() || !p.cascade_cleared.is_empty()) {
        let db = list.first().filter(|t| !t.database.is_empty()).map_or("main", |t| &t.database);
        let sql = match kind {
            DbKind::Postgres => "SELECT DISTINCT n.nspname || '.' || c.relname FROM pg_trigger t JOIN pg_class c ON c.oid = t.tgrelid JOIN pg_namespace n ON n.oid = c.relnamespace \
                                 WHERE NOT t.tgisinternal AND t.tgenabled <> 'D' AND t.tgtype & 24 <> 0".to_owned(),
            _ => format!("SELECT DISTINCT tbl_name FROM {}.sqlite_master WHERE type = 'trigger'", q(kind, db)),
        };
        let with: Vec<String> = query(conn, &sql).await?.iter().map(|r| get(r, 0).to_lowercase()).collect();
        let own: Vec<String> = tables.iter().filter(|p| p.selected).map(|p| p.id.to_lowercase()).collect();
        for p in tables.iter_mut() {
            let names = p.cascade.iter().filter(|c| c.action != "restrict").map(|c| &c.table).chain(&p.cascade_further).chain(&p.cascade_cleared);
            let names = names.filter(|n| with.contains(&n.to_lowercase()) && !own.contains(&n.to_lowercase()));
            p.linked_triggers = names.cloned().collect::<std::collections::BTreeSet<_>>().into_iter().collect();
        }
    }
    for (i, id) in linked {
        if let Some(p) = tables.get_mut(i).filter(|p| p.id != id && !p.linked_from.contains(&id)) {
            p.linked_from.push(id);
        }
    }
    Ok(None)
}

/// Rows of `e`'s table that point at `targets` (`whole`: at any row); `None`: not counted.
async fn count_pointing(conn: &dyn RelationalConnection, kind: DbKind, e: &Edge, targets: Option<HashSet<u128>>, whole: bool, deadline: Instant) -> DbResult<Option<u64>> {
    if targets.is_none() && !whole {
        return Ok(None);
    }
    let cols: Vec<String> = e.cols.iter().map(|c| q(kind, c)).collect();
    let sql = format!(
        "SELECT {} FROM {}{} WHERE {}",
        cols.join(", "),
        only(kind),
        e.child.qualified(kind),
        cols.iter().map(|c| format!("{c} IS NOT NULL")).collect::<Vec<_>>().join(" AND ")
    );
    let mut n = 0u64;
    let sp = savepoint(conn, kind).await?;
    let all = scan(conn, &sql, deadline, COUNT_ROWS, |row| n += u64::from(targets.as_ref().is_none_or(|t| t.contains(&hash_values(row.iter()))))).await;
    savepoint_end(conn, sp).await;
    Ok(matches!(all, Ok(true)).then_some(n))
}

// ---------------------------------------------------------------------------------------
// Restore
// ---------------------------------------------------------------------------------------

struct Work<'a> {
    idx: usize,
    rec: &'a TableRec,
    t: Tbl,
    p: &'a TablePreview,
}

/// Inserts the backup rows of table `idx` into `into` (already quoted), in batches.
#[allow(clippy::too_many_arguments)] // one call site per method, all different
async fn load_rows(
    conn: &dyn RelationalConnection,
    kind: DbKind,
    rows: &mut Rows,
    idx: usize,
    into: &str,
    rec: &TableRec,
    overriding: bool,
    cancel: &AtomicBool,
) -> DbResult<u64> {
    let cols: Vec<String> = rec.columns.iter().map(|c| col_name(kind, &c.name)).collect();
    let head = format!(
        "INSERT INTO {into} ({}){} VALUES ",
        cols.join(", "),
        if overriding { " OVERRIDING SYSTEM VALUE" } else { "" }
    );
    let mut sql = String::new();
    let mut n_batch = 0usize;
    let mut total = 0u64;
    while let Some(batch) = rows.next(idx)? {
        for row in batch {
            if cancel.load(std::sync::atomic::Ordering::Relaxed) {
                return Err(DbError::query(trs!(BACKUP_CANCELLED)).with_code("BACKUP_CANCELLED"));
            }
            if n_batch == 0 {
                sql.clear();
                sql.push_str(&head);
            } else {
                sql.push_str(", ");
            }
            sql.push('(');
            for (i, v) in row.into_iter().enumerate() {
                if i > 0 {
                    sql.push_str(", ");
                }
                sql.push_str(&value_sql(kind, rec.columns.get(i), v));
            }
            sql.push(')');
            n_batch += 1;
            total += 1;
            if n_batch >= BATCH_ROWS || sql.len() >= BATCH_BYTES {
                conn.execute(&sql, 0).await?;
                n_batch = 0;
            }
        }
    }
    if n_batch > 0 {
        conn.execute(&sql, 0).await?;
    }
    Ok(total)
}

fn key_match(kind: DbKind, key: &[String], a: &str, b: &str) -> String {
    key.iter().map(|k| format!("{} = {}", col_ref(kind, a, k), col_ref(kind, b, k))).collect::<Vec<_>>().join(" AND ")
}

/// An INSERT or UPDATE of the restore. SQLite: an error when it collides with another row,
/// also where the table says `ON CONFLICT REPLACE` (which would delete that row).
fn strict(kind: DbKind, verb: &str) -> String {
    if kind == DbKind::Sqlite { format!("{verb} OR ABORT") } else { verb.to_owned() }
}

/// `d.c` and `s.c` hold the same value, byte for byte and NULL-safe (not by the column's
/// collation: `'Alice'` and `'alice'` differ). The preview compares the same way.
fn same_value(kind: DbKind, c: &super::format::ColDef) -> String {
    let (d, s) = (col_ref(kind, "d", &c.name), col_ref(kind, "s", &c.name));
    match kind {
        // MySQL FLOAT: its text is rounded, the number isn't.
        DbKind::Mysql if c.exact => format!("({d} + 0e0) <=> ({s} + 0e0)"),
        DbKind::Postgres => format!("{d}::text COLLATE \"C\" IS NOT DISTINCT FROM {s}::text COLLATE \"C\""),
        DbKind::Mysql => format!("CAST({d} AS BINARY) <=> CAST({s} AS BINARY)"),
        _ => format!("{d} IS {s} COLLATE BINARY"),
    }
}

/// `ONLY` before a PostgreSQL table: a parent's rows without its children's (each table is
/// restored on its own).
fn only(kind: DbKind) -> &'static str {
    if kind == DbKind::Postgres { "ONLY " } else { "" }
}

/// The check before COMMIT: rows of the backup (in `tmp`) that the table doesn't now hold
/// with the same values, byte for byte (a rule, trigger or anything else on the server kept
/// the restore from writing them). Done in the database: one pass over the restored rows,
/// whatever the size.
///
/// Without a key (the table was replaced whole) the rows can't be matched one to one: the
/// check is that the table holds as many rows as the backup.
async fn verify_written(conn: &dyn RelationalConnection, kind: DbKind, target: &str, tmp: &str, rec: &TableRec) -> DbResult<u64> {
    let key = &rec.key;
    if key.is_empty() {
        let want = count(conn, &format!("SELECT count(*) FROM {tmp}")).await?;
        let have = count(conn, &format!("SELECT count(*) FROM {}{target}", only(kind))).await?;
        return Ok(want.abs_diff(have));
    }
    let cols: Vec<String> = rowids::compared(kind, rec)
        .into_iter()
        .filter_map(|i| rec.columns.get(i))
        .filter(|c| !key.contains(&c.name) && !c.identity_always)
        .map(|c| same_value(kind, c))
        .collect();
    let mut cond = key_match(kind, key, "d", "s");
    for c in cols {
        cond.push_str(" AND ");
        cond.push_str(&c);
    }
    count(conn, &format!("SELECT count(*) FROM {tmp} AS s WHERE NOT EXISTS (SELECT 1 FROM {}{target} AS d WHERE {cond})", only(kind))).await
}

fn not_complete(table: &str, n: u64) -> DbError {
    DbError::query(tr!(BACKUP_RESTORE_NOT_COMPLETE, table = table, count = n)).with_code("RESTORE_NOT_COMPLETE")
}

/// A table to merge back: the backup's rows are in `tmp`.
struct Merge<'a> {
    id: &'a str,
    t: &'a Tbl,
    rec: &'a TableRec,
    tmp: &'a str,
    /// No key: all rows replaced.
    replace: bool,
    /// With `replace`: the rows the preview counted.
    counted: Option<u64>,
    /// Changed keys that go back to what they were: (old values, new values), in order.
    keys_back: KeyPairs,
    delete_new: bool,
    /// Its foreign keys.
    fks: Vec<OutFk>,
}

#[derive(Default, Clone, Copy)]
struct Merged {
    updated: u64,
    inserted: u64,
    deleted: u64,
}

impl Merge<'_> {
    fn qn(&self, kind: DbKind) -> String {
        self.t.qualified(kind)
    }
    /// Foreign keys whose rows may come back only after this table's: to itself, or to a table
    /// merged later (`pos`: this one's place in the order). Key columns can't wait.
    fn late<'m>(&'m self, pos: usize, order: &'m [Merge<'_>]) -> impl Iterator<Item = &'m OutFk> + 'm {
        self.fks.iter().filter(move |f| {
            order.iter().rposition(|m| points_at(f, m.t)).is_some_and(|p| p >= pos) && !f.cols.iter().any(|c| has(&self.rec.key, c))
        })
    }
}

fn has(list: &[String], c: &str) -> bool {
    list.iter().any(|x| x.eq_ignore_ascii_case(c))
}

/// The same table (SQLite writes a referenced table's name as the key was typed; MySQL may
/// fold names).
fn same_table(a: &Tbl, b: &Tbl) -> bool {
    if a.schema.is_some() {
        return a == b;
    }
    a.name.eq_ignore_ascii_case(&b.name) && a.database.eq_ignore_ascii_case(&b.database)
}

/// The rows `f` points at can be in `t`.
fn points_at(f: &OutFk, t: &Tbl) -> bool {
    same_table(t, &f.parent) || f.parts.contains(t)
}

/// Puts the backup's rows back into their tables, in one transaction: rows whose key the
/// change replaced get their old key; changed rows their old values; deleted rows come back,
/// parents before the rows that point at them, in the same table too. Then (when asked) the
/// rows the backup doesn't have go, children first, and every row is compared with the backup.
///
/// Foreign keys that go round (a table to itself, A → B → A) can't be satisfied row by row:
/// rows already there get those columns once every row is back, and rows added get NULL
/// first where the key spans two tables (or, on MySQL, when no parent-first order exists).
///
/// `order`: parents first. `moves`: `false` when they were made already.
async fn merge_all(conn: &dyn RelationalConnection, kind: DbKind, order: &[Merge<'_>], moves: bool) -> DbResult<Vec<(String, Merged)>> {
    let mut out: Vec<Merged> = vec![Merged::default(); order.len()];
    // SQLite tables declared `ON CONFLICT REPLACE` lost rows to the ones the change added: those
    // go first, or the old ones have no room.
    let first = |m: &Merge<'_>| kind == DbKind::Sqlite && m.delete_new && !m.replace && crate::novice::sqlite_count::declares_replace(&m.rec.ddl);
    for (m, n) in order.iter().zip(&mut out).rev() {
        if first(m) {
            n.deleted += delete_new(conn, kind, m).await?;
        }
    }
    for (i, (m, n)) in order.iter().zip(&mut out).enumerate() {
        // After the rows it points at are back: a key can be part of a foreign key.
        if moves {
            n.updated += put_keys_back(conn, kind, m.t, m.rec, &m.keys_back).await?;
        }
        if m.replace {
            let qn = m.qn(kind);
            let gone = exec(conn, &format!("DELETE FROM {}{qn}", only(kind))).await?;
            // Rows added after they were counted and confirmed don't go with the others.
            if let Some(counted) = m.counted.filter(|n| *n != gone) {
                return Err(DbError::query(tr!(BACKUP_CONFIRM_ROWS, expected = gone.to_string(), got = counted.to_string())).with_code("BACKUP_CONFIRM_ROWS"));
            }
            n.deleted += gone;
            let cols: Vec<String> = m.rec.columns.iter().map(|c| col_name(kind, &c.name)).collect();
            n.inserted += exec(conn, &format!("{2} INTO {qn} ({0}) SELECT {0} FROM {1}", cols.join(", "), m.tmp, strict(kind, "INSERT"))).await?;
            continue;
        }
        let late: Vec<&OutFk> = m.late(i, order).collect();
        let wait: Vec<String> = late.iter().flat_map(|f| f.cols.clone()).collect();
        n.updated += update_changed(conn, kind, m, &wait).await?;
        settle_rowids(conn, kind, m).await?;
        n.inserted += insert_missing(conn, kind, m, &late).await?;
    }
    for (i, (m, n)) in order.iter().zip(&mut out).enumerate() {
        if !m.replace && m.late(i, order).next().is_some() {
            // Rows inserted with NULLs aren't counted as changed.
            let u = update_changed(conn, kind, m, &[]).await?;
            n.updated = (n.updated + u).min(n.updated.max(u));
        }
    }
    for (m, n) in order.iter().zip(&mut out).rev() {
        if !m.replace && m.delete_new {
            n.deleted += delete_new(conn, kind, m).await?;
            // The rows that went may have had the rowids of others.
            settle_rowids(conn, kind, m).await?;
        }
    }
    // Last, over every table: putting one back may have changed another (a foreign key's
    // action).
    for m in order {
        let bad = verify_written(conn, kind, &m.qn(kind), m.tmp, m.rec).await?;
        if bad > 0 {
            return Err(not_complete(m.id, bad));
        }
    }
    Ok(order.iter().map(|m| m.id.to_owned()).zip(out).collect())
}

/// UPDATE the rows that differ from the backup, the columns in `skip` left alone.
async fn update_changed(conn: &dyn RelationalConnection, kind: DbKind, m: &Merge<'_>, skip: &[String]) -> DbResult<u64> {
    let (target, tmp, key) = (m.qn(kind), m.tmp, &m.rec.key);
    let defs: Vec<&super::format::ColDef> = rowids::compared(kind, m.rec)
        .into_iter()
        .filter_map(|i| m.rec.columns.get(i))
        .filter(|c| !key.contains(&c.name) && !c.identity_always && !has(skip, &c.name))
        .collect();
    let cols: Vec<&str> = defs.iter().map(|c| c.name.as_str()).collect();
    if cols.is_empty() {
        return Ok(0);
    }
    let differ = defs.iter().map(|c| same_value(kind, c)).collect::<Vec<_>>().join(" AND ");
    let sql = match kind {
        DbKind::Mysql => format!(
            "UPDATE {target} AS d JOIN {tmp} AS s ON {} SET {} WHERE NOT ({differ})",
            key_match(kind, key, "d", "s"),
            cols.iter().map(|c| format!("d.{0} = s.{0}", q(kind, c))).collect::<Vec<_>>().join(", "),
        ),
        _ => format!(
            "{} {}{target} AS d SET {} FROM {tmp} AS s WHERE {} AND NOT ({differ})",
            strict(kind, "UPDATE"),
            only(kind),
            cols.iter().map(|c| format!("{} = s.{}", q(kind, c), q(kind, c))).collect::<Vec<_>>().join(", "),
            key_match(kind, key, "d", "s"),
        ),
    };
    exec(conn, &sql).await
}

/// SQLite: adds the rows of `from` (alias `s`) whose key `target` doesn't have, under rowids
/// SQLite picks (their own are taken).
fn insert_new_rowid<'c>(target: &str, from: &str, columns: impl IntoIterator<Item = &'c super::format::ColDef>, key: &[String]) -> String {
    let k = DbKind::Sqlite;
    let cols: Vec<&str> = columns.into_iter().map(|c| c.name.as_str()).filter(|c| *c != SQLITE_ROWID).collect();
    format!(
        "{} INTO {target} ({}) SELECT {} FROM {from} WHERE NOT EXISTS (SELECT 1 FROM {target} AS d WHERE {})",
        strict(k, "INSERT"),
        cols.iter().map(|c| q(k, c)).collect::<Vec<_>>().join(", "),
        cols.iter().map(|c| col_ref(k, "s", c)).collect::<Vec<_>>().join(", "),
        key_match(k, key, "d", "s")
    )
}

/// [`rowids::settle`] for a merged table that has a rowid besides its key.
async fn settle_rowids(conn: &dyn RelationalConnection, kind: DbKind, m: &Merge<'_>) -> DbResult<()> {
    if m.replace || !rowids::beside_key(kind, m.rec) {
        return Ok(());
    }
    rowids::settle(conn, &m.qn(kind), m.tmp, &key_match(kind, &m.rec.key, "d", "s"), &format!("__dbc_rowids_{}", rand_suffix())).await
}

/// INSERT the rows the table doesn't have. `late`: foreign keys that can't be satisfied yet.
async fn insert_missing(conn: &dyn RelationalConnection, kind: DbKind, m: &Merge<'_>, late: &[&OutFk]) -> DbResult<u64> {
    let (target, tmp, key) = (m.qn(kind), m.tmp, &m.rec.key);
    let all: Vec<String> = m.rec.columns.iter().map(|c| col_name(kind, &c.name)).collect();
    // `null`: columns written as NULL for now.
    let insert = |null: &[String], cond: &str| {
        let vals: Vec<String> = m.rec.columns.iter().map(|c| if has(null, &c.name) { "NULL".to_owned() } else { col_ref(kind, "s", &c.name) }).collect();
        match kind {
            DbKind::Mysql => format!(
                "INSERT INTO {target} ({}) SELECT {} FROM {tmp} AS s LEFT JOIN {target} AS d ON {} WHERE {} IS NULL{cond}",
                all.join(", "),
                vals.join(", "),
                key_match(kind, key, "d", "s"),
                key.first().map(|k| col_ref(kind, "d", k)).unwrap_or_default()
            ),
            _ => format!(
                "{} INTO {target} ({}){} SELECT {} FROM {tmp} AS s WHERE NOT EXISTS (SELECT 1 FROM {}{target} AS d WHERE {}){cond}",
                strict(kind, "INSERT"),
                all.join(", "),
                if kind == DbKind::Postgres && m.rec.columns.iter().any(|c| c.identity_always) { " OVERRIDING SYSTEM VALUE" } else { "" },
                vals.join(", "),
                only(kind),
                key_match(kind, key, "d", "s")
            ),
        }
    };
    // SQLite checks at COMMIT (`defer_foreign_keys`): any order will do.
    if kind == DbKind::Sqlite && rowids::beside_key(kind, m.rec) {
        let free = format!(" AND NOT EXISTS (SELECT 1 FROM {target} AS o WHERE o.rowid = s.rowid)");
        let n = exec(conn, &insert(&[], &free)).await?;
        return Ok(n + exec(conn, &insert_new_rowid(&target, &format!("{tmp} AS s"), &m.rec.columns, key)).await?);
    }
    if kind == DbKind::Sqlite {
        return exec(conn, &insert(&[], "")).await;
    }
    let to_self = |f: &&&OutFk| same_table(&f.parent, m.t);
    let nullable = |f: &&&OutFk| f.nullable;
    let null: Vec<String> = late.iter().filter(|f| !to_self(f)).filter(nullable).flat_map(|f| f.cols.clone()).collect();
    let own: Vec<&&OutFk> = late.iter().filter(to_self).collect();
    if kind != DbKind::Mysql || own.is_empty() {
        // PostgreSQL checks a table's own key once the statement is done.
        return exec(conn, &insert(&null, "")).await;
    }
    // MySQL checks every row as it goes in: level by level, rows whose parent is there.
    let cond: String = own
        .iter()
        .map(|f| {
            let none = f.cols.iter().map(|c| format!("{} IS NULL", col_ref(kind, "s", c))).collect::<Vec<_>>().join(" OR ");
            let pairs = |a: &str| f.cols.iter().zip(&f.parent_cols).map(|(c, p)| format!("{} = {}", col_ref(kind, a, p), col_ref(kind, "s", c))).collect::<Vec<_>>().join(" AND ");
            format!(" AND ({none} OR ({}) OR EXISTS (SELECT 1 FROM {target} AS p WHERE {}))", pairs("s"), pairs("p"))
        })
        .collect();
    let mut n = 0;
    loop {
        let added = exec(conn, &insert(&null, &cond)).await?;
        n += added;
        if added == 0 {
            break;
        }
    }
    // What is left points at each other in a circle: the link once they are all there.
    let mut rest = null;
    rest.extend(own.iter().filter(|f| f.nullable).flat_map(|f| f.cols.clone()));
    Ok(n + exec(conn, &insert(&rest, "")).await?)
}

/// DELETE the rows the backup doesn't have.
async fn delete_new(conn: &dyn RelationalConnection, kind: DbKind, m: &Merge<'_>) -> DbResult<u64> {
    exec(conn, &delete_new_sql(kind, m)).await
}

fn delete_new_sql(kind: DbKind, m: &Merge<'_>) -> String {
    let (target, tmp, key) = (m.qn(kind), m.tmp, &m.rec.key);
    match kind {
        DbKind::Postgres => format!(
            "DELETE FROM ONLY {target} AS d WHERE NOT EXISTS (SELECT 1 FROM {tmp} AS s WHERE {})",
            key_match(kind, key, "d", "s")
        ),
        DbKind::Mysql => format!(
            "DELETE d FROM {target} AS d LEFT JOIN {tmp} AS s ON {} WHERE {} IS NULL",
            key_match(kind, key, "d", "s"),
            key.first().map(|k| col_ref(kind, "s", k)).unwrap_or_default()
        ),
        _ => format!(
            "DELETE FROM {target} WHERE NOT EXISTS (SELECT 1 FROM {tmp} AS s WHERE {})",
            // (The table's column first: the key compares as it says, NOCASE too.)
            key.iter()
                .map(|k| format!("{} = {}", if k == SQLITE_ROWID { format!("{target}.rowid") } else { format!("{target}.{}", q(kind, k)) }, col_ref(kind, "s", k)))
                .collect::<Vec<_>>()
                .join(" AND ")
        ),
    }
}

fn key_defs(rec: &TableRec) -> Vec<super::format::ColDef> {
    rec.key.iter().map(|k| rec.columns.iter().find(|c| &c.name == k).cloned().unwrap_or_default()).collect()
}

/// The backup's rows whose key the change replaced, by their old key: what the row under the
/// new key is compared with.
struct MovedRows {
    key: Vec<usize>,
    want: HashSet<u128>,
    rows: HashMap<u128, Vec<RawValue>>,
    /// The keys the change made that the backup has a row under.
    news: HashSet<u128>,
    have: HashSet<u128>,
}

impl MovedRows {
    fn of(rec: &TableRec) -> Self {
        MovedRows {
            key: rec.key.iter().filter_map(|k| rec.columns.iter().position(|c| &c.name == k)).collect(),
            want: rec.moved.iter().map(|m| hash_values(KeyVal::raw(&m.from).iter())).collect(),
            rows: HashMap::new(),
            news: rec.moved.iter().map(|m| hash_values(KeyVal::raw(&m.to).iter())).collect(),
            have: HashSet::new(),
        }
    }
    fn take(&mut self, row: &[RawValue]) {
        if self.want.is_empty() {
            return;
        }
        let k = hash_values(self.key.iter().filter_map(|i| row.get(*i)));
        if self.want.contains(&k) {
            self.rows.insert(k, row.to_vec());
        }
        if self.news.contains(&k) {
            self.have.insert(k);
        }
    }
}

/// A key that holds the key of a row in another table changed with it, which the backup doesn't
/// say: worked out from that table's changed keys (parents come first in the file).
async fn children_moved(b: &Backups, conn: &dyn RelationalConnection, kind: DbKind, entry: &Entry, database: &str, recs: &mut [TableRec]) -> DbResult<()> {
    if recs.iter().all(|r| r.moved.is_empty()) {
        return Ok(());
    }
    let mut rows = Rows::open(b, entry)?;
    for idx in 0..recs.len() {
        let Some(rec) = recs.get(idx).filter(|r| r.moved.is_empty() && !r.key.is_empty() && !r.structure_only) else { continue };
        let t = tbl_of(kind, database, rec);
        if !table_exists(conn, kind, &t).await? {
            continue;
        }
        // Places in this key → the changed values there.
        let mut maps: Vec<(Vec<usize>, NewKeys)> = Vec::new();
        for f in follow::outbound(conn, kind, &t).await? {
            let Some(at) = places(&rec.key, &f.cols) else { continue };
            for p in recs.iter().filter(|p| !p.moved.is_empty() && points_at(&f, &tbl_of(kind, database, p))) {
                // (SQLite: `REFERENCES p` without columns means its key.)
                let named = f.parent_cols.iter().any(|c| !c.is_empty());
                let Some(pat) = (if named { places(&p.key, &f.parent_cols) } else { Some((0..p.key.len()).collect()) }) else { continue };
                let pick = |v: &[KeyVal]| pat.iter().filter_map(|i| v.get(*i).cloned()).collect::<Vec<_>>();
                maps.push((at.clone(), p.moved.iter().map(|m| (pick(&m.from).iter().map(KeyVal::text).collect(), pick(&m.to))).collect()));
            }
        }
        if maps.is_empty() {
            continue;
        }
        let key: Vec<usize> = rec.key.iter().filter_map(|k| rec.columns.iter().position(|c| &c.name == k)).collect();
        let mut moved = Vec::new();
        while let Some(batch) = rows.next(idx)? {
            for row in batch {
                let Some(from) = KeyVal::of(&key.iter().filter_map(|i| row.get(*i).cloned()).collect::<Vec<_>>()) else { continue };
                let mut to = from.clone();
                for (at, map) in &maps {
                    let points: Vec<String> = at.iter().filter_map(|i| from.get(*i)).map(KeyVal::text).collect();
                    for (i, v) in at.iter().zip(map.get(&points).into_iter().flatten()) {
                        if let Some(x) = to.get_mut(*i) {
                            *x = v.like(x);
                        }
                    }
                }
                if to != from {
                    moved.push(Moved { from, to, set: Some(Vec::new()) });
                }
            }
        }
        if let Some(rec) = recs.get_mut(idx) {
            rec.moved = moved;
        }
    }
    Ok(())
}

/// Where `cols` are in `list`; `None` unless all are.
fn places(list: &[String], cols: &[String]) -> Option<Vec<usize>> {
    cols.iter().map(|c| list.iter().position(|x| x.eq_ignore_ascii_case(c))).collect()
}

/// Changed values by the ones they had.
type NewKeys = HashMap<Vec<String>, Vec<KeyVal>>;

type KeyPairs = Vec<(Vec<RawValue>, Vec<RawValue>)>;

/// A row under a key the change made that isn't given its old key back.
struct Stay {
    from: Vec<RawValue>,
    to: Vec<RawValue>,
    /// No row has the old key now.
    free: bool,
}

/// What becomes of the keys a change replaced in one table.
#[derive(Default)]
struct Keys {
    /// Put back, as (old values, new values), in an order where every step finds its place free.
    back: KeyPairs,
    /// Put back with the row they point at (the foreign key cascades): nothing to do.
    along: KeyPairs,
    /// These count as new rows; the backup's are added next to them.
    stay: Vec<Stay>,
}

impl Keys {
    fn is_empty(&self) -> bool {
        self.back.is_empty() && self.along.is_empty() && self.stay.is_empty()
    }
}

/// [`Keys`] of a table with what [`settle_keys`] needs to know.
struct KeyPlan {
    /// The table's place in the list the plans are for.
    idx: usize,
    t: Tbl,
    key: Vec<String>,
    /// Restored by swapping in a new table (MySQL): its rows don't take others along.
    swapped: bool,
    fks: Vec<OutFk>,
    keys: Keys,
}

/// Keys that hold another table's key: a row goes along when the row it points at gets its old
/// key back (the foreign key took it there too), whatever its own columns say; and it can't go
/// back by itself to a row of a table that is swapped in later.
fn settle_keys(plans: &mut [KeyPlan]) {
    let text = |v: &RawValue| match v {
        RawValue::Text(s) => s.clone(),
        RawValue::Int(n) => n.to_string(),
        v => format!("{v:?}"),
    };
    let texts = |v: &[RawValue]| v.iter().map(text).collect::<Vec<String>>();
    for _ in 0..plans.len() {
        let mut changes: Vec<(usize, Vec<usize>, Vec<usize>)> = Vec::new();
        for (c, child) in plans.iter().enumerate() {
            let mut along: HashSet<usize> = HashSet::new();
            let mut alone: HashSet<usize> = HashSet::new();
            for f in &child.fks {
                let Some(at) = places(&child.key, &f.cols) else { continue };
                for parent in plans.iter().filter(|p| points_at(f, &p.t)) {
                    if parent.swapped {
                        let moves = |m: &(Vec<RawValue>, Vec<RawValue>)| at.iter().any(|i| m.0.get(*i).map(text) != m.1.get(*i).map(text));
                        alone.extend(child.keys.back.iter().enumerate().filter(|(_, m)| moves(m)).map(|(i, _)| i));
                        continue;
                    }
                    let named = f.parent_cols.iter().any(|c| !c.is_empty());
                    let Some(pat) = (if named { places(&parent.key, &f.parent_cols) } else { Some((0..parent.key.len()).collect()) }) else { continue };
                    let took: HashMap<Vec<String>, Vec<String>> = parent
                        .keys
                        .back
                        .iter()
                        .chain(&parent.keys.along)
                        .map(|(from, to)| {
                            let pick = |v: &[RawValue]| pat.iter().filter_map(|i| v.get(*i)).map(text).collect::<Vec<_>>();
                            (pick(to), pick(from))
                        })
                        .collect();
                    for (i, m) in child.keys.stay.iter().enumerate().filter(|(_, m)| m.free) {
                        let mut now = texts(&m.to);
                        let points: Vec<String> = at.iter().filter_map(|i| now.get(*i).cloned()).collect();
                        let Some(back) = took.get(&points) else { continue };
                        for (i, v) in at.iter().zip(back) {
                            if let Some(x) = now.get_mut(*i) {
                                x.clone_from(v);
                            }
                        }
                        if now == texts(&m.from) {
                            along.insert(i);
                        }
                    }
                }
            }
            if !along.is_empty() || !alone.is_empty() {
                changes.push((c, along.into_iter().collect(), alone.into_iter().collect()));
            }
        }
        if changes.is_empty() {
            break;
        }
        for (c, along, alone) in changes {
            let Some(keys) = plans.get_mut(c).map(|p| &mut p.keys) else { continue };
            let mut i = 0;
            let (go, stay): (Vec<Stay>, Vec<Stay>) = std::mem::take(&mut keys.stay).into_iter().partition(|_| {
                i += 1;
                along.contains(&(i - 1))
            });
            keys.stay = stay;
            keys.along.extend(go.into_iter().map(|m| (m.from, m.to)));
            let mut i = 0;
            let (off, back): (KeyPairs, KeyPairs) = std::mem::take(&mut keys.back).into_iter().partition(|_| {
                i += 1;
                alone.contains(&(i - 1))
            });
            keys.back = back;
            keys.stay.extend(off.into_iter().map(|(from, to)| Stay { from, to, free: false }));
        }
    }
}

/// What becomes of the changed keys now. A key goes back only when the change set nothing but
/// the key, the old key is free, and the row under the new one is in every other column (at
/// least one) as in the backup. Every other row there counts as a new one (it may be someone
/// else's), unless the backup has a row under that key.
async fn keys_to_put_back(conn: &dyn RelationalConnection, kind: DbKind, t: &Tbl, rec: &TableRec, saved: &MovedRows) -> DbResult<Keys> {
    let key = key_defs(rec);
    let h = |v: &[RawValue]| hash_values(v.iter());
    let mut at = rowids::compared(kind, rec);
    at.retain(|i| rec.columns.get(*i).is_some_and(|c| !has(&rec.key, &c.name)));
    struct Pair {
        from: Vec<RawValue>,
        to: Vec<RawValue>,
        /// The other columns in the backup; `None`: the key doesn't go back.
        rest: Option<u128>,
    }
    let pairs: Vec<Pair> = rec
        .moved
        .iter()
        .filter(|m| !key.is_empty() && m.from.len() == key.len() && m.to.len() == key.len())
        .map(|m| {
            let from = KeyVal::raw(&m.from);
            let only_key = m.set.as_ref().is_some_and(Vec::is_empty) && !at.is_empty();
            let rest = saved.rows.get(&h(&from)).filter(|_| only_key).map(|row| typed_hash(at.iter().filter_map(|i| row.get(*i))));
            Pair { from, to: KeyVal::raw(&m.to), rest }
        })
        .collect();
    let by_new: HashMap<u128, &Pair> = pairs.iter().map(|p| (h(&p.to), p)).collect();
    let all: Vec<&Vec<RawValue>> = pairs.iter().flat_map(|p| [&p.from, &p.to]).collect();
    let mut there: HashSet<u128> = HashSet::new();
    let mut same: HashSet<u128> = HashSet::new();
    for chunk in all.chunks(follow::CHUNK) {
        let sel = RowSel { alias: None, where_sql: follow::key_in(kind, None, &key, chunk.iter().map(|v| v.as_slice())), tail: None };
        let read = scan(conn, &capture::select_sql(kind, t, rec, Some(&sel), false), Instant::now() + Duration::from_secs(3600), u64::MAX, |r| {
            let k = hash_values(saved.key.iter().filter_map(|i| r.get(*i)));
            there.insert(k);
            if by_new.get(&k).and_then(|p| p.rest) == Some(typed_hash(at.iter().filter_map(|i| r.get(*i)))) {
                same.insert(k);
            }
        })
        .await;
        match read {
            Ok(_) => {}
            // The table lost a column since: nothing to compare, the rows stay.
            Err(e) if kind == DbKind::Mysql && e.kind != crate::error::ErrorKind::Connection => return Ok(Keys::default()),
            Err(e) => return Err(e),
        }
    }
    let by_old: HashMap<u128, usize> = pairs.iter().enumerate().map(|(i, p)| (h(&p.from), i)).collect();
    let mut todo: Vec<usize> = (0..pairs.len()).rev().collect();
    let mut out = Keys::default();
    while let Some(i) = todo.pop() {
        let Some(p) = pairs.get(i) else { continue };
        if there.contains(&h(&p.from)) || !same.contains(&h(&p.to)) {
            continue;
        }
        there.remove(&h(&p.to));
        same.remove(&h(&p.to));
        there.insert(h(&p.from));
        out.back.push((p.from.clone(), p.to.clone()));
        // The key just freed may be another row's old one.
        if let Some(next) = by_old.get(&h(&p.to)) {
            todo.push(*next);
        }
    }
    let mut seen: HashSet<u128> = HashSet::new();
    for p in pairs {
        let to = h(&p.to);
        if there.contains(&to) && !saved.have.contains(&to) && seen.insert(to) {
            let free = !there.contains(&h(&p.from));
            out.stay.push(Stay { from: p.from, to: p.to, free });
        }
    }
    Ok(out)
}

/// The rows now under another spelling of a key the backup has and the table doesn't (`seen`:
/// the keys both have); without those [`keys_to_put_back`] is about. Stops at the deadline.
#[allow(clippy::too_many_arguments)] // one call site
async fn same_keys(b: &Backups, conn: &dyn RelationalConnection, kind: DbKind, entry: &Entry, (idx, t, rec): (usize, &Tbl, &TableRec), at: &[usize], seen: &HashSet<u128>, deadline: Instant) -> DbResult<HashSet<u128>> {
    let (key, mut rows, mut out) = (key_defs(rec), Rows::open(b, entry)?, HashSet::new());
    // (Whole numbers have one spelling.)
    if key.iter().all(|c| c.type_name.to_lowercase().contains("int") && kind != DbKind::Sqlite) {
        return Ok(out);
    }
    let moved: HashSet<u128> = rec.moved.iter().map(|m| hash_values(KeyVal::raw(&m.to).iter())).collect();
    let mut gone: Vec<Vec<RawValue>> = Vec::new();
    while let Some(batch) = rows.next(idx)? {
        let keys = batch.iter().map(|r| at.iter().filter_map(|i| r.get(*i).cloned()).collect::<Vec<_>>());
        gone.extend(keys.filter(|k| !seen.contains(&typed_hash(k.iter()))));
    }
    for chunk in gone.chunks(follow::CHUNK).take_while(|_| Instant::now() < deadline) {
        let sel = RowSel { alias: None, where_sql: follow::key_in(kind, None, &key, chunk.iter().map(Vec::as_slice)), tail: None };
        scan(conn, &capture::select_sql(kind, t, rec, Some(&sel), false), deadline, u64::MAX, |r| {
            out.extend(Some(hash_values(at.iter().filter_map(|i| r.get(*i)))).filter(|k| !moved.contains(k)));
        })
        .await
        .map_err(lock_wait)?;
    }
    Ok(out)
}

/// [`keys_to_put_back`] for every table of a restore, by `idx`, against the backup's rows.
async fn all_keys_back(b: &Backups, conn: &dyn RelationalConnection, kind: DbKind, entry: &Entry, work: &[Work<'_>], fks: &HashMap<usize, Vec<OutFk>>) -> DbResult<HashMap<usize, Keys>> {
    let mut list: Vec<&Work<'_>> = work.iter().filter(|w| w.p.exists && !w.rec.moved.is_empty()).collect();
    list.sort_by_key(|w| w.idx);
    if list.is_empty() {
        return Ok(HashMap::new());
    }
    let mut rows = Rows::open(b, entry)?;
    let mut plans: Vec<KeyPlan> = Vec::new();
    for w in &list {
        let mut saved = MovedRows::of(w.rec);
        while let Some(batch) = rows.next(w.idx)? {
            batch.iter().for_each(|r| saved.take(r));
        }
        plans.push(KeyPlan {
            idx: w.idx,
            t: w.t.clone(),
            key: w.rec.key.clone(),
            swapped: w.p.method == Method::Rebuild,
            fks: fks.get(&w.idx).cloned().unwrap_or_default(),
            keys: keys_to_put_back(conn, kind, &w.t, w.rec, &saved).await?,
        });
    }
    settle_keys(&mut plans);
    Ok(plans.into_iter().map(|p| (p.idx, p.keys)).collect())
}

/// Gives rows whose key the change replaced their old key back (foreign keys that cascade
/// take the rows pointing at them along). A row that can't (something new points at it) stays,
/// and the old one is added again as before 1.15.0.
async fn put_keys_back(conn: &dyn RelationalConnection, kind: DbKind, t: &Tbl, rec: &TableRec, pairs: &KeyPairs) -> DbResult<u64> {
    let key = key_defs(rec);
    let mut n = 0;
    for (from, to) in pairs {
        let set: Vec<String> = key.iter().zip(from).map(|(c, v)| format!("{} = {}", col_name(kind, &c.name), value_sql(kind, Some(c), v.clone()))).collect();
        let sql = format!("{} {}{} SET {} WHERE {}", strict(kind, "UPDATE"), only(kind), t.qualified(kind), set.join(", "), follow::key_in(kind, None, &key, std::iter::once(to.as_slice())));
        if try_stmt(conn, kind, &sql).await {
            n += 1;
        }
    }
    Ok(n)
}

/// The code of a restore refused because what goes with the deleted rows can't be backed up.
pub const LINKED_NOT_SAVED: &str = "BACKUP_LINKED_NOT_SAVED";

fn linked_not_saved(why: String, delete_new: bool) -> DbError {
    let how = if delete_new { trs!(BACKUP_LINKED_KEEP_OR_NEW) } else { trs!(BACKUP_LINKED_NEW) };
    DbError::query(tr!(BACKUP_LINKED_NOT_SAVED, why = why, how = how)).with_code(LINKED_NOT_SAVED)
}

/// What a restore does to its tables that foreign keys act on: rows get their old key or
/// the old values of their other columns back, or go.
fn restore_starts<'a>(work: impl Iterator<Item = (&'a TableRec, &'a Tbl, &'a TablePreview)>, req: &Request) -> Vec<(Tbl, Hit)> {
    let mut out = Vec::new();
    for (rec, t, p) in work.filter(|(_, _, p)| p.selected && p.exists) {
        if !rec.moved.is_empty() {
            out.push((t.clone(), Hit::update(Some(rec.key.clone()))));
        }
        if deletes(p, req.delete_new_rows) {
            out.push((t.clone(), Hit::delete()));
        }
        if !p.structure_only {
            let cols = rec.columns.iter().map(|c| c.name.clone()).filter(|c| !rec.key.contains(c)).collect();
            out.push((t.clone(), Hit::update(Some(cols))));
        }
    }
    out
}

/// Every table that foreign keys lead to from `starts`, level by level; an error when one
/// of them can't be backed up whole.
async fn linked_tables(conn: &dyn RelationalConnection, kind: DbKind, starts: &[(Tbl, Hit)], req: &Request) -> DbResult<Graph> {
    let Some((first, _)) = starts.first() else { return Ok(Graph::default()) };
    let replacing = follow::sqlite_replacing(conn, kind, if first.database.is_empty() { "main" } else { &first.database }).await?;
    let g = match follow::build(conn, kind, starts, &replacing).await {
        Ok(g) => g.unwrap_or_default(),
        Err(e) if e.code.as_deref() == Some(follow::TOO_MANY) => return Err(linked_not_saved(trs!(BACKUP_LINKED_TOO_MANY).into(), req.delete_new_rows)),
        Err(e) => return Err(e),
    };
    // (Keeping the new rows doesn't help where values put back reach a table.)
    let refuse = |why: String| linked_not_saved(why, req.delete_new_rows && !g.by_update(starts));
    let names = |bad: &dyn Fn(&follow::Node) -> bool| {
        let mut v: Vec<String> = g.nodes.iter().filter(|n| n.through.is_some() && bad(n)).map(|n| if kind == DbKind::Mysql { format!("{}.{}", n.t.database, n.t.name) } else { n.t.display() }).collect();
        v.dedup();
        (!v.is_empty()).then(|| v.join(trs!(BACKUP_CLAUSE_SEP)))
    };
    if let Some(t) = names(&|n| n.hidden) {
        return Err(refuse(tr!(BACKUP_LINKED_HIDDEN, tables = t)));
    }
    if let Some(t) = names(&|n| kind == DbKind::Mysql && !n.t.database.eq_ignore_ascii_case(&first.database)) {
        return Err(refuse(tr!(BACKUP_LINKED_OTHER_DATABASE, tables = t)));
    }
    Ok(g)
}

/// An account without the rights to read or lock a linked table can't back it up.
fn linked_denied(e: DbError, t: &Tbl, delete_new: bool) -> DbError {
    match e.code.as_deref().map(|c| c.split(' ').next().unwrap_or(c)) {
        Some("42501" | "1142" | "1143" | "1044") => linked_not_saved(tr!(BACKUP_LINKED_DENIED, table = t.display(), error = e.message), delete_new),
        _ => e,
    }
}

/// Whether this account can lock and read `t` as [`lock_linked`] will: the error it would get.
async fn may_lock(conn: &dyn RelationalConnection, kind: DbKind, t: &Tbl) -> DbResult<()> {
    match kind {
        // (Reads and locks no row.)
        DbKind::Mysql => conn.execute(&format!("SELECT 1 FROM {} LIMIT 0 FOR UPDATE", t.qualified(kind)), 0).await.map(|_| ()),
        DbKind::Postgres => {
            let sql = format!(
                "SELECT has_table_privilege(c, 'UPDATE,DELETE,TRUNCATE' || CASE WHEN current_setting('server_version_num')::int >= 170000 THEN ',MAINTAIN' ELSE '' END) \
                 AND NOT EXISTS (SELECT 1 FROM pg_attribute a WHERE a.attrelid = c AND a.attnum > 0 AND NOT a.attisdropped AND NOT has_column_privilege(c, a.attnum, 'SELECT')) \
                 FROM (SELECT {}::regclass::oid) AS x(c)",
                lit(kind, &t.qualified(kind))
            );
            let ok = query(conn, &sql).await?.first().is_some_and(|r| get(r, 0) == "t");
            if ok { Ok(()) } else { Err(DbError::query(format!("permission denied for table {}", t.name)).with_code("42501")) }
        }
        _ => Ok(()),
    }
}

/// Locks the restored tables and every table their foreign keys lead to (inside the restore's
/// transaction). Returns the tables to back up before anything changes, the restored ones
/// first: a key added while this waited is found by looking again with the locks held.
async fn lock_linked(conn: &dyn RelationalConnection, kind: DbKind, work: &[Work<'_>], req: &Request) -> DbResult<(Vec<Tbl>, Graph)> {
    let mut save: Vec<Tbl> = work.iter().filter(|w| w.p.exists).map(|w| w.t.clone()).collect();
    let (own, mut locked, mut keep_helps) = (save.len(), 0, req.delete_new_rows);
    let starts = restore_starts(work.iter().map(|w| (w.rec, &w.t, w.p)), req);
    loop {
        let new = save.get(locked..).unwrap_or_default();
        match kind {
            DbKind::Postgres if locked == 0 && !new.is_empty() => {
                let names: Vec<String> = new.iter().map(|t| t.qualified(kind)).collect();
                conn.execute(&format!("LOCK TABLE {} IN EXCLUSIVE MODE", names.join(", ")), 0).await?;
            }
            DbKind::Postgres | DbKind::Mysql => {
                for (i, t) in new.iter().enumerate() {
                    let sql = match kind {
                        DbKind::Postgres => format!("LOCK TABLE {} IN EXCLUSIVE MODE", t.qualified(kind)),
                        // No row: the table's definition can't change until the transaction ends.
                        _ => format!("SELECT 1 FROM {} LIMIT 0 FOR UPDATE", t.qualified(kind)),
                    };
                    conn.execute(&sql, 0).await.map_err(|e| if locked + i < own { e } else { linked_denied(e, t, keep_helps) })?;
                }
            }
            _ => {}
        }
        locked = save.len();
        let g = Box::pin(linked_tables(conn, kind, &starts, req)).await?;
        keep_helps &= !g.by_update(&starts);
        save.extend(g.nodes.iter().filter(|n| !n.partitioned).map(|n| n.t.clone()).filter(|t| !work.iter().any(|w| w.p.exists && same_table(&w.t, t))).collect::<Vec<_>>());
        let mut seen: Vec<Tbl> = Vec::new();
        save.retain(|t| {
            let new = !seen.contains(t);
            if new {
                seen.push(t.clone());
            }
            new
        });
        if save.len() == locked {
            return Ok((save, g));
        }
    }
}

/// What tells whether rows of the tables foreign keys lead to went or changed: how many there
/// are, and how many (different) values their foreign keys have.
async fn linked_state(conn: &dyn RelationalConnection, kind: DbKind, g: &Graph, work: &[Work<'_>], req: &Request) -> DbResult<Vec<(Tbl, Vec<String>)>> {
    let mut out = Vec::new();
    for n in g.nodes.iter().filter(|n| n.through.is_some() && !n.partitioned) {
        let own = work.iter().find(|w| same_table(&w.t, &n.t));
        if own.is_some_and(|w| comes_back(w.p, req.delete_new_rows)) {
            continue;
        }
        let mut what = vec!["count(*)".to_owned()];
        // (A restored table's values change anyway.)
        if own.is_none() {
            let mut cols: Vec<&String> = g.nodes.iter().flat_map(|p| &p.edges).filter(|e| e.child == n.t).flat_map(|e| &e.cols).collect();
            cols.sort();
            cols.dedup();
            what.extend(cols.iter().flat_map(|c| [format!("count({})", q(kind, c)), format!("count(DISTINCT {})", q(kind, c))]));
        }
        let rows = query(conn, &format!("SELECT {} FROM {}{}", what.join(", "), only(kind), n.t.qualified(kind))).await?;
        out.push((n.t.clone(), rows.first().map(|r| (0..what.len()).map(|i| get(r, i)).collect()).unwrap_or_default()));
    }
    Ok(out)
}

/// The tables whose rows went or changed with the deleted ones, between two [`linked_state`]s.
fn linked_changed(before: &[(Tbl, Vec<String>)], after: &[(Tbl, Vec<String>)], work: &[Work<'_>], done: &[(String, Merged)]) -> Vec<String> {
    let rows = |v: &[String]| v.first().and_then(|n| n.parse::<u64>().ok()).unwrap_or(0);
    before
        .iter()
        .zip(after)
        .filter(|((t, a), (_, b))| match work.iter().find(|w| same_table(&w.t, t)) {
            Some(w) => done.iter().find(|(id, _)| id == &w.p.id).is_some_and(|(_, n)| rows(b) + n.deleted < rows(a) + n.inserted),
            None => a != b,
        })
        .map(|((t, _), _)| t.display())
        .collect()
}

/// Rows of `m` whose foreign key `f` finds no parent (MySQL, merged with the checks off).
async fn orphans(conn: &dyn RelationalConnection, kind: DbKind, m: &Merge<'_>, f: &OutFk) -> DbResult<u64> {
    let on = f.cols.iter().zip(&f.parent_cols).map(|(c, p)| format!("{} = {}", col_ref(kind, "p", p), col_ref(kind, "d", c))).collect::<Vec<_>>().join(" AND ");
    let set = f.cols.iter().map(|c| format!("{} IS NOT NULL", col_ref(kind, "d", c))).collect::<Vec<_>>().join(" AND ");
    count(
        conn,
        &format!(
            "SELECT count(*) FROM {} AS d WHERE {set} AND NOT EXISTS (SELECT 1 FROM {} AS p WHERE {on})",
            m.qn(kind),
            f.parent.qualified(kind)
        ),
    )
    .await
}

/// Runs a statement under a savepoint (PostgreSQL) so that a failure leaves the transaction
/// usable; `false` when it failed.
async fn try_stmt(conn: &dyn RelationalConnection, kind: DbKind, sql: &str) -> bool {
    if kind == DbKind::Postgres {
        if conn.execute("SAVEPOINT dbc_attach", 0).await.is_err() {
            return false;
        }
        match conn.execute(sql, 0).await {
            Ok(_) => {
                let _ = conn.execute("RELEASE SAVEPOINT dbc_attach", 0).await;
                true
            }
            Err(_) => {
                let _ = conn.execute("ROLLBACK TO SAVEPOINT dbc_attach", 0).await;
                false
            }
        }
    } else {
        conn.execute(sql, 0).await.is_ok()
    }
}

/// Rebuilds what the backup has on the table that the database lost. Returns (rebuilt, lost).
async fn rebuild_attach(
    conn: &dyn RelationalConnection,
    kind: DbKind,
    t: &Tbl,
    bak: &Attach,
    cur: Option<&Attach>,
) -> (Vec<Item>, Vec<Item>) {
    let (mut done, mut lost) = (Vec::new(), Vec::new());
    let qn = t.qualified(kind);
    let has = |k: ItemKind, n: &str| cur.map(items_of).unwrap_or_default().iter().any(|i| i.kind == k && i.name == n);
    let mut run = async |item: Item, sqls: Vec<String>| {
        let mut ok = true;
        for s in &sqls {
            if !try_stmt(conn, kind, s).await {
                ok = false;
                break;
            }
        }
        if ok {
            done.push(item);
        } else {
            lost.push(item);
        }
    };
    if kind == DbKind::Postgres {
        let cur_rls = cur.map(|c| (c.rls, c.rls_forced)).unwrap_or((false, false));
        if bak.rls && !cur_rls.0 {
            run(Item { kind: ItemKind::Rls, name: "on".into() }, vec![format!("ALTER TABLE {qn} ENABLE ROW LEVEL SECURITY")]).await;
        }
        if bak.rls_forced && !cur_rls.1 {
            run(Item { kind: ItemKind::Rls, name: "forced".into() }, vec![format!("ALTER TABLE {qn} FORCE ROW LEVEL SECURITY")]).await;
        }
        for p in &bak.policies {
            if !has(ItemKind::Policy, &p.name) {
                run(Item { kind: ItemKind::Policy, name: p.name.clone() }, vec![p.sql.clone()]).await;
            }
        }
    }
    for g in &bak.grants {
        if !has(ItemKind::Grant, g) {
            run(Item { kind: ItemKind::Grant, name: g.clone() }, vec![g.clone()]).await;
        }
    }
    for tr in &bak.triggers {
        if !has(ItemKind::Trigger, &tr.name) {
            let mut sqls = vec![tr.sql.clone()];
            if !tr.enabled && kind == DbKind::Postgres {
                sqls.push(format!("ALTER TABLE {qn} DISABLE TRIGGER {}", q(kind, &tr.name)));
            }
            run(Item { kind: ItemKind::Trigger, name: tr.name.clone() }, sqls).await;
        }
    }
    for w in &bak.views {
        if !has(ItemKind::View, &w.name) {
            let mut sqls = vec![w.sql.clone()];
            sqls.extend(w.extra.iter().cloned());
            run(Item { kind: ItemKind::View, name: w.name.clone() }, sqls).await;
        }
    }
    for f in &bak.inbound_fks {
        let name = format!("{}.{}", f.table, f.name);
        if !has(ItemKind::InboundFk, &name) {
            run(Item { kind: ItemKind::InboundFk, name }, vec![f.sql.clone()]).await;
        }
    }
    if let Some(c) = bak.comment.as_deref().filter(|c| !c.is_empty()) {
        if cur.and_then(|x| x.comment.as_deref()) != Some(c) && kind == DbKind::Postgres {
            run(Item { kind: ItemKind::Comment, name: String::new() }, vec![format!("COMMENT ON TABLE {qn} IS {}", lit(kind, c))]).await;
        }
    }
    for p in &bak.publications {
        if !has(ItemKind::Publication, p) {
            run(Item { kind: ItemKind::Publication, name: p.clone() }, vec![format!("ALTER PUBLICATION {} ADD TABLE {qn}", q(kind, p))]).await;
        }
    }
    (done, lost)
}

/// Sequences / AUTO_INCREMENT: never below the backup's value, the current one, or the
/// column's maximum.
async fn fix_sequences(conn: &dyn RelationalConnection, kind: DbKind, t: &Tbl, bak: &Attach) {
    let qn = t.qualified(kind);
    match kind {
        DbKind::Postgres => {
            let sql = format!(
                "SELECT a.attname, pg_get_serial_sequence({0}, a.attname) FROM pg_attribute a WHERE a.attrelid = {0}::regclass \
                 AND a.attnum > 0 AND NOT a.attisdropped AND pg_get_serial_sequence({0}, a.attname) IS NOT NULL",
                lit(kind, &qn)
            );
            for r in query(conn, &sql).await.unwrap_or_default() {
                let (col, seq) = (get(&r, 0), get(&r, 1));
                let b = bak.sequences.iter().find(|(s, _)| s == &seq).map_or(0, |(_, v)| *v);
                let s = format!(
                    "SELECT setval({}, GREATEST({b}, 1, (SELECT CASE WHEN is_called THEN last_value ELSE last_value - 1 END FROM {seq}), (SELECT COALESCE(max({}), 0) FROM {qn})))",
                    lit(kind, &seq),
                    q(kind, &col)
                );
                let _ = try_stmt(conn, kind, &s).await;
            }
        }
        DbKind::Mysql => {
            if let Some((_, v)) = bak.sequences.first() {
                if *v > 0 {
                    let cur = count(
                        conn,
                        &format!(
                            "SELECT AUTO_INCREMENT FROM information_schema.TABLES WHERE TABLE_SCHEMA = {} AND TABLE_NAME = {}",
                            lit(kind, &t.database),
                            lit(kind, &t.name)
                        ),
                    )
                    .await
                    .unwrap_or(0) as i64;
                    if *v > cur {
                        let _ = conn.execute(&format!("ALTER TABLE {qn} AUTO_INCREMENT = {v}"), 0).await;
                    }
                }
            }
        }
        DbKind::Sqlite => {
            if let Some((_, v)) = bak.sequences.first() {
                let db = q(kind, if t.database.is_empty() { "main" } else { &t.database });
                let name = lit(kind, &t.name);
                let _ = conn
                    .execute(
                        &format!(
                            "UPDATE {db}.sqlite_sequence SET seq = max(seq, {v}, coalesce((SELECT max(rowid) FROM {qn}), 0)) WHERE name = {name}"
                        ),
                        0,
                    )
                    .await;
            }
        }
        _ => {}
    }
}

/// Splits a script of `;`-terminated statements as our own capture writes them (one
/// statement per `;\n`).
fn statements(script: &str) -> Vec<String> {
    let mut out = Vec::new();
    // Statements as the capture writes them: each ends with ";" at the end of a line.
    let mut cur = String::new();
    for line in script.lines() {
        cur.push_str(line);
        cur.push('\n');
        if line.trim_end().ends_with(';') {
            let s = cur.trim().trim_end_matches(';').trim();
            if !s.is_empty() {
                out.push(s.to_owned());
            }
            cur.clear();
        }
    }
    let s = cur.trim().trim_end_matches(';').trim();
    if !s.is_empty() {
        out.push(s.to_owned());
    }
    out
}

/// The restore. `conn` is a connection of its own (the caller opens and closes it); the
/// preview was computed for the same request just before.
#[allow(clippy::too_many_arguments)]
pub async fn restore(
    b: &Backups,
    conn: &dyn RelationalConnection,
    target: &Target<'_>,
    entry: &Entry,
    req: &Request,
    preview: &Preview,
    cancel: &AtomicBool,
) -> DbResult<Outcome> {
    let started = Instant::now();
    let kind = target.cfg.kind;
    check_name(req, preview)?;
    let mut recs = read_tables(b, entry)?;
    if kind == DbKind::Mysql {
        mysql_restore_mode(conn).await?;
    }
    crate::plain_strings::old_definitions(conn, kind, &mut recs).await?;
    old_defaults(kind, &mut recs);
    if !req.as_new {
        children_moved(b, conn, kind, entry, target.database, &mut recs).await?;
    }
    let recs = recs;
    let mut work: Vec<Work<'_>> = Vec::new();
    for (idx, rec) in recs.iter().enumerate() {
        let Some(p) = preview.tables.iter().find(|p| p.id == rec_id(rec)) else { continue };
        if !p.selected {
            continue;
        }
        if p.method == Method::Blocked {
            return Err(DbError::query(tr!(BACKUP_TABLE_BLOCKED, table = p.id, why = p.blocked.clone().unwrap_or_default())).with_code("BACKUP_TABLE_BLOCKED"));
        }
        work.push(Work { idx, rec, t: tbl_of(kind, target.database, rec), p });
    }
    if work.is_empty() {
        return Err(DbError::query(trs!(BACKUP_NOTHING_SELECTED)));
    }
    if req.as_new {
        return Box::pin(restore_as_new(b, conn, kind, entry, &work, cancel, started)).await.map(|o| with_notices(o, preview));
    }
    if let Some(why) = &preview.refused {
        return Err(DbError::query(why.clone()).with_code(LINKED_NOT_SAVED));
    }
    let r = match kind {
        DbKind::Postgres | DbKind::Sqlite => Box::pin(restore_tx(b, conn, target, entry, req, &work, cancel, started)).await,
        DbKind::Mysql => Box::pin(restore_mysql(b, conn, target, entry, req, &work, cancel, started)).await,
        _ => Err(DbError::unsupported(tr!(BACKUP_UNSUPPORTED, kind = kind.display_name()))),
    };
    r.map(|o| with_notices(o, preview)).map_err(|e| kept_in_the_way(preview, e))
}

/// The result says what the preview said about each table, then what the restore itself found
/// (how a table was swapped in).
fn with_notices(mut out: Outcome, preview: &Preview) -> Outcome {
    for d in &mut out.tables {
        let mut v = preview.tables.iter().find(|p| p.id == d.id).map(|p| p.notices.clone()).unwrap_or_default();
        v.append(&mut d.notices);
        d.notices = v;
    }
    out
}

/// A row left under its new key can hold a unique value the old row needs: says that, and the
/// ways out, with the database's message.
fn kept_in_the_way(preview: &Preview, e: DbError) -> DbError {
    let code = e.code.as_deref().unwrap_or_default();
    let unique = code == "23505" || code.starts_with("1062") || code == "SQLITE_CONSTRAINT" && e.message.contains("UNIQUE");
    let kept: Vec<&str> = preview.tables.iter().filter(|t| t.selected && t.keys_kept.unwrap_or(0) > 0).map(|t| t.id.as_str()).collect();
    if !unique || kept.is_empty() || !preview.atomic {
        return e;
    }
    DbError::query(tr!(BACKUP_KEPT_IN_THE_WAY, tables = kept.join(trs!(BACKUP_CLAUSE_SEP)), error = e.message)).with_code("BACKUP_KEPT_IN_THE_WAY")
}

/// The "before restore" backup of the tables about to change, taken on `conn` inside the
/// restore's own transaction (PostgreSQL / SQLite: the tables are locked; MySQL: the rows are
/// read FOR UPDATE), so undo puts back exactly what the restore overwrote.
#[allow(clippy::too_many_arguments)] // the restore's context, passed through
async fn before_restore(
    b: &Backups,
    conn: &dyn RelationalConnection,
    target: &Target<'_>,
    entry: &Entry,
    tables: &[Tbl],
    req: &Request,
    work: &[Work<'_>],
    lock: bool,
    cancel: &AtomicBool,
) -> DbResult<Entry> {
    let kind = target.cfg.kind;
    let (own, delete_new) = (work.iter().filter(|w| w.p.exists).count(), req.delete_new_rows);
    let created: Vec<String> = work.iter().filter(|w| !w.p.exists).map(|w| rec_id(w.rec)).collect();
    let source = Source::BeforeRestore { restore_of: entry.id.clone(), created };
    let ctx = super::before::Ctx { cfg: target.cfg, database: Some(target.database).filter(|d| !d.is_empty()), source };
    let content = if tables.is_empty() { Content::Structure } else { Content::Full };
    let h = super::before::head(&ctx, content);
    let mut p = b.store.begin(&target.cfg.id)?;
    p.w()?.head(&h)?;
    for (i, t) in tables.iter().enumerate() {
        let denied = |e: DbError| if i < own { e } else { linked_denied(e, t, delete_new) };
        let mut rec = capture::table_rec(conn, kind, t).await.map_err(denied)?;
        // Undoing the restore gives those rows their current key again.
        if let Some(w) = work.iter().find(|w| w.t == *t) {
            rec.moved = w.rec.moved.iter().map(|m| Moved { from: m.to.clone(), to: m.from.clone(), set: m.set.clone() }).collect();
        }
        p.w()?.table(&rec, &t.database)?;
        let sql = capture::select_sql(kind, t, &rec, None, lock);
        capture::write_rows(conn, &sql, p.w()?, cancel).await.map_err(denied)?;
    }
    b.store.commit(p, &h, &target.cfg.name)
}

/// The tables in an order where parents come before the tables that reference them (among
/// the restored ones), file order otherwise (1.15.0 backups are written parents first). Tables
/// that reference each other stay in file order. `fks`: the foreign keys the tables have now,
/// by `idx`; the backup's design adds the ones of a table just created (its keys come last).
fn parent_first<'a>(work: &[Work<'a>], fks: &HashMap<usize, Vec<OutFk>>) -> Vec<Work<'a>> {
    let mut list: Vec<Work<'a>> = work.iter().map(|w| Work { idx: w.idx, rec: w.rec, t: w.t.clone(), p: w.p }).collect();
    list.sort_by_key(|w| w.idx);
    let deps: Vec<Vec<usize>> = list
        .iter()
        .map(|w| {
            let design = w.rec.design.clone().and_then(|v| serde_json::from_value::<TableDesign>(v).ok());
            let named: Vec<String> = design.map(|d| d.foreign_keys.iter().map(|f| f.ref_table.clone()).collect()).unwrap_or_default();
            let live = fks.get(&w.idx).map(Vec::as_slice).unwrap_or_default();
            list.iter()
                .enumerate()
                .filter(|(_, o)| o.idx != w.idx && (live.iter().any(|f| points_at(f, &o.t)) || live.is_empty() && named.contains(&o.t.name)))
                .map(|(i, _)| i)
                .collect()
        })
        .collect();
    let mut order: Vec<usize> = Vec::new();
    while order.len() < list.len() {
        let free = (0..list.len()).find(|i| !order.contains(i) && deps.get(*i).is_some_and(|d| d.iter().all(|x| order.contains(x))));
        // A circle: the first one left, its keys wait (`Merge::late`).
        match free.or_else(|| (0..list.len()).find(|i| !order.contains(i))) {
            Some(i) => order.push(i),
            None => break,
        }
    }
    order.iter().filter_map(|i| list.get(*i)).map(|w| Work { idx: w.idx, rec: w.rec, t: w.t.clone(), p: w.p }).collect()
}

/// The foreign keys of the tables that are there, by `idx`.
async fn live_fks(conn: &dyn RelationalConnection, kind: DbKind, work: &[Work<'_>]) -> DbResult<HashMap<usize, Vec<OutFk>>> {
    let mut out = HashMap::new();
    for w in work {
        if table_exists(conn, kind, &w.t).await? {
            out.insert(w.idx, follow::outbound(conn, kind, &w.t).await?);
        }
    }
    Ok(out)
}

#[allow(clippy::too_many_arguments)]
async fn restore_tx(
    b: &Backups,
    conn: &dyn RelationalConnection,
    target: &Target<'_>,
    entry: &Entry,
    req: &Request,
    work: &[Work<'_>],
    cancel: &AtomicBool,
    started: Instant,
) -> DbResult<Outcome> {
    let kind = target.cfg.kind;
    let mut fk_was_on = false;
    if kind == DbKind::Sqlite {
        // A rebuild needs foreign keys off, and that can only change outside a transaction.
        fk_was_on = count(conn, "PRAGMA foreign_keys").await.unwrap_or(0) == 1;
        if fk_was_on && work.iter().any(|w| w.p.method == Method::Rebuild) {
            conn.execute("PRAGMA foreign_keys = OFF", 0).await?;
        }
    }
    let begin = if kind == DbKind::Sqlite { "BEGIN IMMEDIATE" } else { "BEGIN" };
    conn.execute(begin, 0).await?;
    let r = match Box::pin(restore_tx_body(b, conn, target, entry, req, work, cancel)).await {
        Ok((_, before)) if !b.hold_stops(&target.cfg.id, cancel) => {
            let _ = conn.execute("ROLLBACK", 0).await;
            Err((super::nosql::cancelled(cancel).err().unwrap_or_else(|| DbError::internal("stop")), before))
        }
        Ok((o, before)) => match conn.execute("COMMIT", 0).await {
            Ok(_) => Ok((o, before)),
            Err(e) => {
                let _ = conn.execute("ROLLBACK", 0).await;
                Err((e, before))
            }
        },
        Err(boxed) => {
            let (e, before) = *boxed;
            let _ = conn.execute("ROLLBACK", 0).await;
            Err((e, before))
        }
    };
    if fk_was_on {
        let _ = conn.execute("PRAGMA foreign_keys = ON", 0).await;
    }
    let (mut out, before) = match r {
        Ok(x) => x,
        Err((e, before)) => {
            // Nothing changed: the "before restore" backup is of no use.
            if let Some(id) = before {
                b.store.drop_unused(&target.cfg.id, &[id]);
            }
            return Err(e);
        }
    };
    out.before_id = before;
    out.elapsed_ms = started.elapsed().as_millis() as u64;
    Ok(out)
}

/// The outcome, or the error, with the "before restore" backup id taken either way.
type TxResult = Result<(Outcome, Option<String>), Box<(DbError, Option<String>)>>;

async fn restore_tx_body(
    b: &Backups,
    conn: &dyn RelationalConnection,
    target: &Target<'_>,
    entry: &Entry,
    req: &Request,
    work: &[Work<'_>],
    cancel: &AtomicBool,
) -> TxResult {
    let kind = target.cfg.kind;
    let mut before_id: Option<String> = None;
    let r: DbResult<Outcome> = async {
        if kind == DbKind::Postgres {
            let lock = format!("SET LOCAL lock_timeout = '{LOCK_WAIT_SECS}s'");
            for s in [lock.as_str(), "SET LOCAL statement_timeout = 0", "SET CONSTRAINTS ALL DEFERRED"] {
                let _ = conn.execute(s, 0).await;
            }
            crate::plain_strings::write_local(conn, kind).await?;
        } else {
            let _ = conn.execute("PRAGMA defer_foreign_keys = ON", 0).await;
        }
        // Lock, then back up what is about to change (and every table foreign keys lead to).
        let (to_save, linked) = Box::pin(lock_linked(conn, kind, work, req)).await?;
        if kind == DbKind::Postgres {
            Box::pin(columns_still_fit(conn, entry, work)).await?;
        }
        let be = Box::pin(before_restore(b, conn, target, entry, &to_save, req, work, false, cancel)).await?;
        before_id = Some(be.id.clone());
        let mut fk_before = 0u64;
        if kind == DbKind::Sqlite {
            fk_before = query(conn, "PRAGMA foreign_key_check").await.map(|r| r.len() as u64).unwrap_or(0);
        }
        let mut order: Vec<Work<'_>> = work.iter().map(|w| Work { idx: w.idx, rec: w.rec, t: w.t.clone(), p: w.p }).collect();
        // File order for reading rows; created tables first so references resolve.
        order.sort_by_key(|w| w.idx);
        if kind == DbKind::Postgres {
            // A column (or constraint) a child table has from its parent changes there first.
            let there: Vec<&Tbl> = work.iter().filter(|w| w.p.exists).map(|w| &w.t).collect();
            let above = spread::above(conn, &there).await?;
            let list: Vec<Tbl> = order.iter().map(|w| w.t.clone()).collect();
            let mut by_file: Vec<Option<Work<'_>>> = order.into_iter().map(Some).collect();
            order = spread::parents_first(&list, &above).into_iter().filter_map(|i| by_file.get_mut(i)?.take()).collect();
        }
        let mut rows = Rows::open(b, entry)?;
        let mut last = 0;
        let mut done: Vec<TableDone> = Vec::new();
        let mut paused: Vec<(String, String)> = Vec::new();
        let mut tmps: Vec<(usize, String)> = Vec::new();
        let mut later_fks: Vec<(String, String)> = Vec::new();
        // Pass 1 (file order, parent tables before their children): structure, then the backup's rows into a temporary table (or
        // straight into a table just created).
        for w in &order {
            if w.idx < last {
                // Before the one just read in the file: from the start again.
                rows = Rows::open(b, entry)?;
            }
            last = w.idx;
            let qn = w.t.qualified(kind);
            let mut d = TableDone { id: w.p.id.clone(), method: w.p.method, ..Default::default() };
            let cur = if w.p.exists { capture::table_rec(conn, kind, &w.t).await.ok() } else { None };
            match w.p.method {
                Method::Create | Method::Structure if !w.p.exists => {
                    for s in statements(&w.rec.ddl) {
                        let head = s.trim_start().to_ascii_uppercase();
                        if head.starts_with("CREATE TRIGGER") || head.starts_with("CREATE CONSTRAINT TRIGGER") {
                            // After the rows, from the backup's list (with which are off).
                            continue;
                        }
                        if head.starts_with("ALTER TABLE") && head.contains(" FOREIGN KEY") {
                            later_fks.push((w.p.id.clone(), s));
                            continue;
                        }
                        conn.execute(&s, 0).await?;
                    }
                    if w.p.method == Method::Create {
                        let overriding = kind == DbKind::Postgres && w.rec.columns.iter().any(|c| c.identity_always);
                        d.inserted = load_rows(conn, kind, &mut rows, w.idx, &qn, w.rec, overriding, cancel).await?;
                    }
                }
                Method::AlterMerge | Method::Structure => {
                    if let Some((plan, _, _)) = structure_plan(conn, kind, &w.t, w.rec).await {
                        for s in &plan.statements {
                            use crate::design::ddl::Role;
                            if matches!(s.role, Role::Ddl | Role::AfterCommit) {
                                conn.execute(&s.sql.replace(" CONCURRENTLY", ""), 0).await?;
                            }
                        }
                    }
                }
                Method::Rebuild => {
                    // SQLite: the current table moves aside, the backup's is created and filled,
                    // rows added since are carried over, the old one goes.
                    let old = format!("__dbc_old_{}", rand_suffix());
                    let db = q(kind, if w.t.database.is_empty() { "main" } else { &w.t.database });
                    let trig = query(
                        conn,
                        &format!("SELECT name, sql FROM {db}.sqlite_master WHERE type = 'trigger' AND tbl_name = {}", lit(kind, &w.t.name)),
                    )
                    .await?;
                    for r in &trig {
                        conn.execute(&format!("DROP TRIGGER {db}.{}", q(kind, &get(r, 0))), 0).await?;
                    }
                    let idx = query(
                        conn,
                        &format!(
                            "SELECT name FROM {db}.sqlite_master WHERE type = 'index' AND sql IS NOT NULL AND tbl_name = {}",
                            lit(kind, &w.t.name)
                        ),
                    )
                    .await?;
                    let _ = conn.execute("PRAGMA legacy_alter_table = ON", 0).await;
                    let ren = conn.execute(&format!("ALTER TABLE {qn} RENAME TO {}", q(kind, &old)), 0).await;
                    let _ = conn.execute("PRAGMA legacy_alter_table = OFF", 0).await;
                    ren?;
                    for r in &idx {
                        conn.execute(&format!("DROP INDEX {db}.{}", q(kind, &get(r, 0))), 0).await?;
                    }
                    for s in statements(&w.rec.ddl) {
                        conn.execute(&s, 0).await?;
                    }
                    d.inserted = load_rows(conn, kind, &mut rows, w.idx, &qn, w.rec, false, cancel).await?;
                    let old_q = format!("{db}.{}", q(kind, &old));
                    let old_cols: HashSet<String> = query(conn, &format!("SELECT name FROM pragma_table_info({})", lit(kind, &old)))
                        .await?
                        .iter()
                        .map(|r| get(r, 0))
                        .collect();
                    let common: Vec<&str> =
                        w.rec.columns.iter().map(|c| c.name.as_str()).filter(|c| old_cols.contains(*c) || *c == SQLITE_ROWID).collect();
                    let key_ok = !w.rec.key.is_empty() && w.rec.key.iter().all(|k| common.contains(&k.as_str()));
                    if !deletes(w.p, req.delete_new_rows) && key_ok {
                        let cols: Vec<String> = common.iter().map(|c| col_name(kind, c)).collect();
                        let s_cols: Vec<String> = common.iter().map(|c| col_ref(kind, "s", c)).collect();
                        let beside = rowids::beside_key(kind, w.rec);
                        let free = if beside { format!(" AND NOT EXISTS (SELECT 1 FROM {qn} AS o WHERE o.rowid = s.rowid)") } else { String::new() };
                        let carried = exec(
                            conn,
                            &format!(
                                "INSERT OR ABORT INTO {qn} ({}) SELECT {} FROM {old_q} AS s WHERE NOT EXISTS (SELECT 1 FROM {qn} AS d WHERE {}){free}",
                                cols.join(", "),
                                s_cols.join(", "),
                                key_match(kind, &w.rec.key, "d", "s")
                            ),
                        )
                        .await?;
                        d.inserted += carried;
                        if beside {
                            let columns = w.rec.columns.iter().filter(|c| common.contains(&c.name.as_str()));
                            d.inserted += exec(conn, &insert_new_rowid(&qn, &format!("{old_q} AS s"), columns, &w.rec.key)).await?;
                        }
                    } else if w.rec.partial.is_some() {
                        return Err(DbError::query(trs!(BACKUP_PARTIAL_NEEDS_KEY)));
                    }
                    conn.execute(&format!("DROP TABLE {old_q}"), 0).await?;
                    for r in &trig {
                        let sql = get(r, 1);
                        if !try_stmt(conn, kind, &sql).await {
                            d.lost.push(Item { kind: ItemKind::Trigger, name: get(r, 0) });
                        }
                    }
                }
                _ => {}
            }
            if matches!(w.p.method, Method::Merge | Method::AlterMerge | Method::Replace) {
                // Pause the table's enabled triggers (by name, so disabled ones stay so).
                if let Some(c) = &cur {
                    if kind == DbKind::Postgres && w.p.triggers_fire.is_empty() {
                        for t in c.attach.triggers.iter().filter(|t| t.enabled) {
                            conn.execute(&format!("ALTER TABLE {qn} DISABLE TRIGGER {}", q(kind, &t.name)), 0).await?;
                            paused.push((qn.clone(), t.name.clone()));
                        }
                    } else if kind == DbKind::Sqlite {
                        let db = q(kind, if w.t.database.is_empty() { "main" } else { &w.t.database });
                        let trig = query(
                            conn,
                            &format!("SELECT name, sql FROM {db}.sqlite_master WHERE type = 'trigger' AND tbl_name = {}", lit(kind, &w.t.name)),
                        )
                        .await?;
                        for r in &trig {
                            conn.execute(&format!("DROP TRIGGER {db}.{}", q(kind, &get(r, 0))), 0).await?;
                            paused.push((get(r, 1), get(r, 0)));
                        }
                    }
                }
                let tmp = format!("__dbc_restore_{}", rand_suffix());
                let cols: Vec<String> = w.rec.columns.iter().map(|c| {
                    if kind == DbKind::Sqlite && c.name == SQLITE_ROWID { "rowid AS rowid".to_owned() } else { q(kind, &c.name) }
                }).collect();
                let create = match kind {
                    DbKind::Postgres => format!("CREATE TEMP TABLE {} ON COMMIT DROP AS SELECT {} FROM {qn} WITH NO DATA", q(kind, &tmp), cols.join(", ")),
                    // Named one by one: `AS SELECT` calls columns named `true` / `false` `column1`, ….
                    DbKind::Sqlite => {
                        let live = query(conn, &format!("SELECT name, type FROM {}.pragma_table_info({})", q(kind, if w.t.database.is_empty() { "main" } else { &w.t.database }), lit(kind, &w.t.name))).await?;
                        let defs: Vec<String> = w.rec.columns.iter().map(|c| {
                            let ty = live.iter().find(|r| get(r, 0) == c.name).map(|r| get(r, 1)).unwrap_or_else(|| if c.name == SQLITE_ROWID { "INTEGER".to_owned() } else { String::new() });
                            format!("{} {ty}", q(kind, &c.name)).trim_end().to_owned()
                        }).collect();
                        format!("CREATE TEMP TABLE {} ({})", q(kind, &tmp), defs.join(", "))
                    }
                    _ => format!("CREATE TEMP TABLE {} AS SELECT {} FROM {qn} WHERE 0", q(kind, &tmp), cols.join(", ")),
                };
                conn.execute(&create, 0).await?;
                let tq = if kind == DbKind::Sqlite { format!("temp.{}", q(kind, &tmp)) } else { q(kind, &tmp) };
                load_rows(conn, kind, &mut rows, w.idx, &tq, w.rec, false, cancel).await?;
                tmps.push((w.idx, tq));
            }
            done.push(d);
        }
        // Pass 2 (parents first): merge.
        let fks = live_fks(conn, kind, work).await?;
        let sorted = parent_first(work, &fks);
        let mut backs = Box::pin(all_keys_back(b, conn, kind, entry, work, &fks)).await?;
        let merges: Vec<Merge<'_>> = sorted
            .iter()
            .filter_map(|w| {
                let (_, tq) = tmps.iter().find(|(i, _)| *i == w.idx)?;
                let keys = backs.remove(&w.idx).unwrap_or_default();
                Some(Merge {
                    id: &w.p.id,
                    t: &w.t,
                    rec: w.rec,
                    tmp: tq,
                    replace: w.p.method == Method::Replace || w.rec.key.is_empty(),
                    counted: w.p.counted_rows,
                    keys_back: keys.back,
                    delete_new: deletes(w.p, req.delete_new_rows),
                    fks: fks.get(&w.idx).cloned().unwrap_or_default(),
                })
            })
            .collect();
        let was = linked_state(conn, kind, &linked, work, req).await?;
        let merged = Box::pin(merge_all(conn, kind, &merges, true)).await?;
        let also = linked_changed(&was, &linked_state(conn, kind, &linked, work, req).await?, work, &merged);
        for (id, n) in merged {
            if let Some(d) = done.iter_mut().find(|d| d.id == id) {
                d.updated += n.updated;
                d.inserted += n.inserted;
                d.deleted += n.deleted;
            }
        }
        if kind == DbKind::Sqlite {
            for (_, tq) in &tmps {
                let _ = conn.execute(&format!("DROP TABLE {tq}"), 0).await;
            }
        }
        // Foreign keys of created tables, now that every restored table has its rows.
        for (id, sql) in &later_fks {
            if !try_stmt(conn, kind, sql).await {
                if let Some(d) = done.iter_mut().find(|d| &d.id == id) {
                    d.lost.push(Item { kind: ItemKind::ForeignKey, name: sql.chars().take(120).collect() });
                }
            }
        }
        // Triggers back on, first: those SQLite dropped are as they were before the restore, and
        // not missing when the backup's are looked through below.
        for (a, name) in &paused {
            if kind == DbKind::Postgres {
                conn.execute(&format!("ALTER TABLE {a} ENABLE TRIGGER {}", q(kind, name)), 0).await?;
            } else if !try_stmt(conn, kind, a).await {
                if let Some(d) = done.first_mut() {
                    d.lost.push(Item { kind: ItemKind::Trigger, name: name.clone() });
                }
            }
        }
        // What hangs on the tables, sequences.
        for w in &order {
            let cur = capture::table_rec(conn, kind, &w.t).await.ok();
            let (rebuilt, lost) = rebuild_attach(conn, kind, &w.t, &w.rec.attach, cur.as_ref().map(|c| &c.attach)).await;
            fix_sequences(conn, kind, &w.t, &w.rec.attach).await;
            if let Some(d) = done.iter_mut().find(|d| d.id == w.p.id) {
                d.rebuilt.extend(rebuilt);
                d.lost.extend(lost);
            }
        }
        // Full-text indexes over a table whose rows may have other rowids now (and whose
        // triggers, paused, didn't keep them up).
        for w in order.iter().filter(|w| !w.rec.structure_only && kind == DbKind::Sqlite) {
            let (again, stale) = rowids::search_tables(conn, &w.t, &w.rec.attach).await?;
            for (name, can) in again.into_iter().map(|n| (n, true)).chain(stale.into_iter().map(|n| (n, false))) {
                let ok = can && try_stmt(conn, kind, &rowids::rebuild_search_sql(&w.t, &name)).await;
                if let Some(d) = done.iter_mut().find(|d| d.id == w.p.id) {
                    (if ok { &mut d.rebuilt } else { &mut d.lost }).push(Item { kind: ItemKind::SearchIndex, name });
                }
            }
        }
        // Row level security must end up as in the backup (a table open to everyone is not a
        // state to leave behind).
        if kind == DbKind::Postgres {
            for w in &order {
                if !w.rec.attach.rls && w.rec.attach.policies.is_empty() {
                    continue;
                }
                let now = capture::table_rec(conn, kind, &w.t).await?;
                let missing: Vec<&str> = w
                    .rec
                    .attach
                    .policies
                    .iter()
                    .filter(|p| !now.attach.policies.iter().any(|x| x.name == p.name))
                    .map(|p| p.name.as_str())
                    .collect();
                if (w.rec.attach.rls && !now.attach.rls) || !missing.is_empty() {
                    return Err(DbError::query(tr!(BACKUP_RLS_NOT_RESTORED, table = w.p.id)).with_code("BACKUP_RLS"));
                }
            }
        }
        if kind == DbKind::Sqlite {
            let after = query(conn, "PRAGMA foreign_key_check").await.map(|r| r.len() as u64).unwrap_or(0);
            if after > fk_before {
                return Err(DbError::query(tr!(BACKUP_FK_BROKEN, count = after - fk_before)));
            }
        }
        Ok(Outcome { before_id: None, before_created_ms: None, dropped_id: None, made_kept: None, tables: done, linked: also, elapsed_ms: 0 })
    }
    .await;
    match r {
        Ok(o) => Ok((o, before_id)),
        Err(e) => Err(Box::new((e, before_id))),
    }
}

/// Modes that refuse values a table may already hold: zero dates (`0000-00-00`,
/// `2024-02-00`), and the strict modes that turn those warnings into errors.
/// And the one that would put the backslashes of our literals into the data.
const MYSQL_REFUSING_MODES: &[&str] = &["NO_ZERO_DATE", "NO_ZERO_IN_DATE", "STRICT_TRANS_TABLES", "STRICT_ALL_TABLES", "TRADITIONAL", "NO_BACKSLASH_ESCAPES"];

/// The restore's session (a connection of its own) takes back what the table held: the
/// session's `sql_mode` without [`MYSQL_REFUSING_MODES`], and with
/// `NO_AUTO_VALUE_ON_ZERO` so a 0 in an AUTO_INCREMENT column stays 0 (as in the SQL dumps).
pub(crate) fn mysql_mode_for_restore(current: &str) -> String {
    let mut modes: Vec<&str> = current.split(',').map(str::trim).filter(|m| !m.is_empty() && !MYSQL_REFUSING_MODES.iter().any(|r| r.eq_ignore_ascii_case(m))).collect();
    if !modes.iter().any(|m| m.eq_ignore_ascii_case("NO_AUTO_VALUE_ON_ZERO")) {
        modes.push("NO_AUTO_VALUE_ON_ZERO");
    }
    modes.join(",")
}

/// The restore's MySQL session (a connection of its own): zero dates accepted and waits
/// for other connections' locks limited (metadata locks and row locks, so the preview, the
/// "before restore" backup and the swap's LOCK TABLES stop instead of waiting without end).
async fn mysql_restore_mode(conn: &dyn RelationalConnection) -> DbResult<()> {
    let current = query(conn, "SELECT @@SESSION.sql_mode").await?.first().map(|r| get(r, 0)).unwrap_or_default();
    conn.execute(&format!("SET SESSION sql_mode = {}", string_literal(DbKind::Mysql, &mysql_mode_for_restore(&current))), 0).await?;
    // Backups hold TIMESTAMP values in UTC.
    conn.execute("SET time_zone = '+00:00'", 0).await?;
    conn.execute(&format!("SET SESSION lock_wait_timeout = {LOCK_WAIT_SECS}"), 0).await?;
    conn.execute(&format!("SET SESSION innodb_lock_wait_timeout = {LOCK_WAIT_SECS}"), 0).await?;
    Ok(())
}

/// PostgreSQL: the preview's reads (sizes, structure, rows to compare, cascades) in one
/// read-only transaction with `SET LOCAL lock_timeout` (no session settings: the server may
/// be behind a transaction pool), so a table another connection holds stops them. MySQL
/// sets its limits on the session (`mysql_restore_mode`); SQLite waits its busy timeout.
async fn wait_limit(conn: &dyn RelationalConnection, kind: DbKind) -> DbResult<bool> {
    if kind != DbKind::Postgres {
        return Ok(false);
    }
    conn.execute("BEGIN READ ONLY", 0).await?;
    if let Err(e) = conn.execute(&format!("SET LOCAL lock_timeout = '{LOCK_WAIT_SECS}s'"), 0).await {
        let _ = conn.execute("ROLLBACK", 0).await;
        return Err(e);
    }
    Ok(true)
}

async fn wait_limit_end(conn: &dyn RelationalConnection, on: bool) {
    if on {
        let _ = conn.execute("ROLLBACK", 0).await;
    }
}

/// Inside the preview's transaction: a read that may stop half way (a deadline, a cap) or fail
/// runs under a savepoint, so the rest of the preview goes on.
async fn savepoint(conn: &dyn RelationalConnection, kind: DbKind) -> DbResult<bool> {
    if kind != DbKind::Postgres {
        return Ok(false);
    }
    conn.execute("SAVEPOINT dbc_preview_read", 0).await?;
    Ok(true)
}

async fn savepoint_end(conn: &dyn RelationalConnection, on: bool) {
    if on {
        let _ = conn.execute("ROLLBACK TO SAVEPOINT dbc_preview_read", 0).await;
    }
}

/// MySQL: whether this account may create triggers, as far as can be read without trying:
/// with binary logging on and `log_bin_trust_function_creators` off, CREATE TRIGGER needs
/// SUPER (hosted servers such as RDS: off unless the parameter group turns it on). `true`
/// when it can't be told (roles granted, the grants not readable): the restore's own check
/// (a trigger on its temporary table) decides then.
async fn mysql_may_create_triggers(conn: &dyn RelationalConnection) -> bool {
    let Ok(v) = query(conn, "SELECT @@GLOBAL.log_bin, @@GLOBAL.log_bin_trust_function_creators").await else { return true };
    let on = |i: usize| v.first().map(|r| get(r, i)).is_some_and(|x| x == "1" || x.eq_ignore_ascii_case("ON"));
    if !on(0) || on(1) {
        return true;
    }
    let Ok(grants) = query(conn, "SHOW GRANTS").await else { return true };
    let lines: Vec<String> = grants.iter().map(|r| get(r, 0).to_ascii_uppercase()).collect();
    mysql_grants_allow_triggers(&lines)
}

/// [`mysql_may_create_triggers`] on `SHOW GRANTS` lines (upper-cased).
pub(crate) fn mysql_grants_allow_triggers(lines: &[String]) -> bool {
    let global = |l: &str| l.contains(" ON *.* ");
    let super_priv = lines.iter().any(|l| global(l) && (l.contains("ALL PRIVILEGES") || l.split([' ', ',']).any(|w| w == "SUPER")));
    // A role (`GRANT `r`@`%` TO …`: no ON clause) may carry SUPER: can't tell.
    let roles = lines.iter().any(|l| l.starts_with("GRANT ") && !l.contains(" ON "));
    super_priv || roles
}

/// How long a restore waits for another connection's lock.
pub(crate) const LOCK_WAIT_SECS: u32 = 10;

/// A lock wait that ran out (PostgreSQL `55P03`, MySQL 1205) becomes "the table is locked by
/// another connection"; the server's text goes to the details. Other errors pass through.
pub fn lock_wait(e: DbError) -> DbError {
    let code = e.code.as_deref().unwrap_or_default();
    let mysql = code == "1205" || code.starts_with("1205 ");
    if code == "55P03" || mysql {
        return DbError::query(tr!(BACKUP_TABLE_LOCKED, seconds = LOCK_WAIT_SECS)).with_code("BACKUP_TABLE_LOCKED").with_detail(e.message);
    }
    e
}

/// A preview or restore that failed because something the tables need is gone, or changed
/// since the backup: the database, when the connection to it is opened (`opening`: 3D000,
/// MySQL 1049); on PostgreSQL also the schema (3F000), a type a column uses (42704; the row type
/// of a view the restore only makes again at its end), a type's fields or values (22P02), the
/// type a table is built from (42809), a function (42883). Says what is missing, what to do
/// first, then to restore again, that the backup is still there and nothing was changed, with
/// the server's own words. Nothing was: before the connection is open nothing is done, and
/// PostgreSQL restores in one transaction and drops the tables "restore as new tables" made.
/// A MySQL restore that fails later may have swapped some tables already (a view or trigger
/// naming a database that is gone fails with 1049 too), so its errors are as they were. The
/// name is told when the server's words give it. Other errors are as they were. `views`: the
/// views the backup makes again ([`views_made_again`]), asked for only then. `then`: what to do
/// once that is put right.
pub fn missing_first(kind: DbKind, e: DbError, opening: bool, then: Then, views: impl FnOnce() -> Vec<String>) -> DbError {
    let number = e.code.as_deref().unwrap_or_default().split(' ').next().unwrap_or_default().to_owned();
    let database = opening && matches!((kind, number.as_str()), (DbKind::Postgres, "3D000") | (DbKind::Mysql, "1049"));
    // Opening a database that isn't there, the connection says so in its own words and keeps
    // the server's as the detail.
    let server = match e.detail.as_deref().filter(|d| !d.is_empty()) {
        Some(d) if database => d.to_owned(),
        Some(d) => format!("{} ({d})", e.message),
        None => e.message.clone(),
    };
    let quoted = |q: char| -> Option<String> {
        let (_, rest) = server.split_once(q)?;
        rest.split_once(q).map(|(n, _)| n.to_owned()).filter(|n| !n.is_empty())
    };
    let named = |name: Option<String>, with: fn(&str) -> String, without: &str| name.as_deref().map_or_else(|| without.to_owned(), with);
    let (what, first) = match (kind, number.as_str()) {
        (DbKind::Postgres, "3F000") => (named(quoted('"'), |n| tr!(BACKUP_MISSING_SCHEMA, name = n), trs!(BACKUP_MISSING_SCHEMA_UNNAMED)), trs!(BACKUP_MISSING_SCHEMA_FIRST)),
        _ if database => {
            let name = quoted(if kind == DbKind::Mysql { '\'' } else { '"' });
            (named(name, |n| tr!(BACKUP_MISSING_DATABASE, name = n), trs!(BACKUP_MISSING_DATABASE_UNNAMED)), trs!(BACKUP_MISSING_DATABASE_FIRST))
        }
        (DbKind::Postgres, "42704") => {
            let name = quoted('"');
            let bare = |n: &str| n.rsplit('.').next().unwrap_or(n).to_owned();
            let view = name.as_deref().filter(|n| views().iter().any(|v| v == n || bare(v) == bare(n)));
            match view {
                Some(v) => (tr!(BACKUP_MISSING_VIEW_TYPE, name = v), trs!(BACKUP_MISSING_VIEW_TYPE_FIRST)),
                None => (named(name, |n| tr!(BACKUP_MISSING_TYPE, name = n), trs!(BACKUP_MISSING_TYPE_UNNAMED)), trs!(BACKUP_MISSING_TYPE_FIRST)),
            }
        }
        (DbKind::Postgres, "22P02") => (trs!(BACKUP_TYPE_CHANGED).to_owned(), trs!(BACKUP_TYPE_CHANGED_FIRST)),
        (DbKind::Postgres, "42809") => (trs!(BACKUP_TYPED_TABLE_CHANGED).to_owned(), trs!(BACKUP_TYPED_TABLE_CHANGED_FIRST)),
        (DbKind::Postgres, "42883") => {
            // `function f(integer) does not exist` (an operator's says no name).
            let name = server.strip_prefix("function ").and_then(|r| r.split_once(" does not exist")).map(|(n, _)| n.to_owned());
            (named(name, |n| tr!(BACKUP_MISSING_FUNCTION, name = n), trs!(BACKUP_MISSING_FUNCTION_UNNAMED)), trs!(BACKUP_MISSING_FUNCTION_FIRST))
        }
        _ => return e,
    };
    let message = match then {
        Then::Restore => tr!(BACKUP_MISSING_FIRST, what = what, first = first, server = server),
        Then::TryAgain => tr!(BACKUP_MISSING_FIRST_PREVIEW, what = what, first = first, server = server),
    };
    DbError::query(message).with_code("BACKUP_MISSING_FIRST").with_detail(server)
}

/// What a [`missing_first`] error says to do once what was missing is made again.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Then {
    /// Restore again (a restore or an undo, and the undo's preview).
    Restore,
    /// The backup page's restore preview, which couldn't be read (a database that is gone):
    /// its Restore button waits for a preview, so the next step is the Try Again next to the
    /// error, which reads it again.
    TryAgain,
}

/// The views a backup makes again at the end of a restore (`schema.name`).
pub fn views_made_again(b: &Backups, entry: &Entry) -> Vec<String> {
    read_tables(b, entry).map(|recs| recs.iter().flat_map(|r| r.attach.views.iter().map(|v| v.name.clone())).collect()).unwrap_or_default()
}

/// How a MySQL table was swapped for the one rebuilt from the backup (1.17.0, said in the result).
#[derive(Clone, Copy, PartialEq, Debug)]
enum SwapWay {
    /// One RENAME TABLE of both under LOCK TABLES (MySQL 8.0.13 and later): nothing else sees a
    /// moment without the table.
    OneRename,
    /// MariaDB and MySQL before 8.0.13: two ALTER TABLE … RENAME under LOCK TABLES. Between them
    /// the name is free for an instant: a statement of another session that waited for the lock
    /// fails with "table doesn't exist" (1146); it writes into neither table.
    TwoSteps,
    /// No LOCK TABLES privilege: one RENAME, with rows written just before it not carried over
    /// (the known limit).
    Unlocked,
}

/// The server's error number is `code` ("1192", as the error code "1192 (HY000)" starts).
fn has_code(e: &DbError, code: &str) -> bool {
    e.code.as_deref().is_some_and(|c| c == code || c.starts_with(&format!("{code} ")))
}

/// [`SwapWay::TwoSteps`], under the caller's LOCK TABLES: `qn` → `old`, then `tq` → `qn`. When the
/// second fails, the table goes back under its name (after UNLOCK TABLES: a table renamed under
/// the lock isn't locked any more, so it can't be renamed again before), and the error says so:
/// it never stays gone.
async fn swap_in_two(conn: &dyn RelationalConnection, qn: &str, old: &str, tq: &str, table: &str, old_name: &str) -> DbResult<()> {
    conn.execute(&format!("ALTER TABLE {qn} RENAME TO {old}"), 0).await?;
    swap_point("first_renamed");
    let second = match swap_fails("second_rename") {
        true => Err(DbError::query("second rename failed (test)".to_owned())),
        false => conn.execute(&format!("ALTER TABLE {tq} RENAME TO {qn}"), 0).await.map(|_| ()),
    };
    let Err(e) = second else { return Ok(()) };
    let _ = conn.execute("UNLOCK TABLES", 0).await;
    match conn.execute(&format!("RENAME TABLE {old} TO {qn}"), 0).await {
        Ok(_) => Err(DbError::query(tr!(BACKUP_SWAP_PUT_BACK, table, e = e.message.as_str())).with_code("BACKUP_SWAP_PUT_BACK").with_detail(e.message)),
        Err(back) => Err(DbError::query(tr!(BACKUP_SWAP_NOT_PUT_BACK, table, old = old_name, e = e.message.as_str(), back = back.message.as_str())).with_code("BACKUP_SWAP_NOT_PUT_BACK")),
    }
}

/// MySQL: InnoDB tables with the same structure merge in one transaction; the others are
/// built under a temporary name and swapped in with one RENAME.
#[allow(clippy::too_many_arguments)]
async fn restore_mysql(
    b: &Backups,
    conn: &dyn RelationalConnection,
    target: &Target<'_>,
    entry: &Entry,
    req: &Request,
    work: &[Work<'_>],
    cancel: &AtomicBool,
    started: Instant,
) -> DbResult<Outcome> {
    let kind = DbKind::Mysql;
    conn.execute("SET time_zone = '+00:00'", 0).await?;
    // Parents first: rows, swaps and the constraints added after a swap.
    let fks = live_fks(conn, kind, work).await?;
    let sorted = parent_first(work, &fks);
    let work = sorted.as_slice();
    let mut rows = Rows::open(b, entry)?;
    let mut done: Vec<TableDone> = Vec::new();
    let mut cleanup: Vec<String> = Vec::new();
    // Intermediate tables: (quoted, database, name), for the record of leftovers.
    let mut names: Vec<(String, String, String)> = Vec::new();
    let here = Origin::of(target.cfg, None);
    let mut also: Vec<String> = Vec::new();
    let r: DbResult<Option<String>> = async {
        // 1. Temporary tables (DDL commits: before the transaction), filled from the backup.
        let mut staged: Vec<(usize, String)> = Vec::new();
        // Rows put into each temporary table from the backup: what a table swapped in or made
        // again gets back (up to 2.0.0 its card said 0).
        let mut loaded: HashMap<usize, u64> = HashMap::new();
        let mut order: Vec<&Work<'_>> = work.iter().collect();
        order.sort_by_key(|w| w.idx);
        for w in &order {
            // A backup without rows never swaps a table that is there, whatever the method says:
            // that would empty it (1.15.1, since 1.12.0).
            if w.rec.structure_only && w.p.exists {
                continue;
            }
            let tmp = format!("__dbc_restore_{}", rand_suffix());
            let tq = format!("{}.{}", q(kind, &w.t.database), q(kind, &tmp));
            if matches!(w.p.method, Method::Merge | Method::Replace | Method::Rebuild | Method::Create | Method::Structure) {
                record_leftover(b, &target.cfg.id, &here, &w.t.database, &tmp)?;
                names.push((tq.clone(), w.t.database.clone(), tmp.clone()));
            }
            match w.p.method {
                Method::Merge | Method::Replace => {
                    conn.execute(&format!("CREATE TABLE {tq} LIKE {}", w.t.qualified(kind)), 0).await?;
                }
                Method::Rebuild | Method::Create | Method::Structure => {
                    let (create, _) = mysql_ddl_as(&w.rec.ddl, &w.t.name, &tmp);
                    conn.execute(&format!("USE {}", q(kind, &w.t.database)), 0).await?;
                    conn.execute(&create, 0).await?;
                }
                _ => continue,
            }
            cleanup.push(tq.clone());
            if w.p.method != Method::Structure {
                let n = load_rows(conn, kind, &mut rows, w.idx, &tq, w.rec, false, cancel).await?;
                loaded.insert(w.idx, n);
            }
            staged.push((w.idx, tq));
        }
        // Swaps of tables with triggers: the triggers are created again on the new table
        // after the RENAME. Make sure this account may do that before anything changes (with
        // binary logging on, creating a trigger needs more than the TRIGGER privilege).
        for w in work.iter().filter(|w| w.p.exists && w.p.method == Method::Rebuild) {
            let Some((_, tq)) = staged.iter().find(|(i, _)| *i == w.idx) else { continue };
            let n = query(
                conn,
                &format!(
                    "SELECT COUNT(*) FROM information_schema.TRIGGERS WHERE EVENT_OBJECT_SCHEMA = {} AND EVENT_OBJECT_TABLE = {}",
                    lit(kind, &w.t.database),
                    lit(kind, &w.t.name)
                ),
            )
            .await?;
            if n.first().map(|r| get(r, 0)).unwrap_or_default() == "0" {
                continue;
            }
            let probe = format!("{}.{}", q(kind, &w.t.database), q(kind, &format!("__dbc_probe_{}", rand_suffix())));
            if let Err(e) = conn.execute(&format!("CREATE TRIGGER {probe} BEFORE INSERT ON {tq} FOR EACH ROW SET @dbc_probe = 1"), 0).await {
                return Err(DbError::query(tr!(BACKUP_RESTORE_TRIGGER_RIGHTS, table = w.t.name.as_str(), error = e.to_string())).with_code("RESTORE_TRIGGER_RIGHTS"));
            }
            let _ = conn.execute(&format!("DROP TRIGGER IF EXISTS {probe}"), 0).await;
        }
        // 2. The "before restore" backup, in the transaction that merges (rows read FOR
        //    UPDATE), or in a consistent read just before the swaps.
        conn.execute("START TRANSACTION", 0).await?;
        let saved = async {
            let (to_save, linked) = Box::pin(lock_linked(conn, kind, work, req)).await?;
            let be = Box::pin(before_restore(b, conn, target, entry, &to_save, req, work, true, cancel)).await?;
            Ok::<_, DbError>((be, linked))
        };
        let (be, linked) = match saved.await {
            Ok(e) => e,
            Err(e) => {
                let _ = conn.execute("ROLLBACK", 0).await;
                return Err(e);
            }
        };
        let before_id = be.id.clone();
        // With the rows locked by that read.
        let mut backs = match Box::pin(all_keys_back(b, conn, kind, entry, work, &fks)).await.and_then(|k| {
            // (From here on tables change one after another.)
            if b.hold_stops(&target.cfg.id, cancel) { Ok(k) } else { super::nosql::cancelled(cancel).map(|()| k) }
        }) {
            Ok(k) => k,
            Err(e) => {
                let _ = conn.execute("ROLLBACK", 0).await;
                b.store.drop_unused(&target.cfg.id, std::slice::from_ref(&before_id));
                return Err(e);
            }
        };
        let merges: Vec<Merge<'_>> = work
            .iter()
            .filter(|w| matches!(w.p.method, Method::Merge | Method::Replace))
            .filter_map(|w| {
                let (_, tq) = staged.iter().find(|(i, _)| *i == w.idx)?;
                let keys = backs.remove(&w.idx).unwrap_or_default();
                Some(Merge {
                    id: &w.p.id,
                    t: &w.t,
                    rec: w.rec,
                    tmp: tq,
                    replace: w.p.method == Method::Replace || w.rec.key.is_empty(),
                    counted: w.p.counted_rows,
                    keys_back: keys.back,
                    delete_new: deletes(w.p, req.delete_new_rows),
                    fks: fks.get(&w.idx).cloned().unwrap_or_default(),
                })
            })
            .collect();
        // A table swapped in below gets its rows only then: rows merged now may point at
        // rows that aren't back yet. The checks are off for the merge; keys between merged
        // tables are checked here, the others when they are pointed at the new table.
        let swapped_later = |t: &Tbl| work.iter().any(|w| matches!(w.p.method, Method::Rebuild | Method::Create) && same_table(&w.t, t));
        let checks_off = merges.iter().any(|m| m.fks.iter().any(|f| swapped_later(&f.parent)));
        let merged: DbResult<()> = async {
            if checks_off {
                // Old keys go back while the foreign keys still act.
                for m in &merges {
                    put_keys_back(conn, kind, m.t, m.rec, &m.keys_back).await?;
                }
                conn.execute("SET SESSION foreign_key_checks = 0", 0).await?;
            }
            let was = linked_state(conn, kind, &linked, work, req).await?;
            let merged = Box::pin(merge_all(conn, kind, &merges, !checks_off)).await?;
            also = linked_changed(&was, &linked_state(conn, kind, &linked, work, req).await?, work, &merged);
            for (id, n) in merged {
                let method = work.iter().find(|w| w.p.id == id).map(|w| w.p.method).unwrap_or_default();
                done.push(TableDone { id, method, updated: n.updated, inserted: n.inserted, deleted: n.deleted, ..Default::default() });
            }
            if checks_off {
                for m in &merges {
                    for f in m.fks.iter().filter(|f| !swapped_later(&f.parent)) {
                        let n = orphans(conn, kind, m, f).await?;
                        if n > 0 {
                            return Err(DbError::query(tr!(BACKUP_FK_BROKEN, count = n)));
                        }
                    }
                }
            }
            Ok(())
        }
        .await;
        if checks_off {
            let _ = conn.execute("SET SESSION foreign_key_checks = 1", 0).await;
        }
        // The last moment at which nothing has changed yet.
        let merged = match merged {
            Ok(()) => left_pointing(conn, work, &staged, &names, &backs, req).await,
            Err(e) => Err(e),
        };
        if let Err(e) = merged {
            let _ = conn.execute("ROLLBACK", 0).await;
            b.store.drop_unused(&target.cfg.id, std::slice::from_ref(&before_id));
            return Err(e);
        }
        conn.execute("COMMIT", 0).await?;
        // 3. Swaps: carry over rows added since, RENAME, triggers and inbound keys back.
        for w in work.iter().filter(|w| matches!(w.p.method, Method::Rebuild | Method::Create | Method::Structure)) {
            let Some((_, tq)) = staged.iter().find(|(i, _)| *i == w.idx) else { continue };
            let qn = w.t.qualified(kind);
            // Swapped in or made again: the backup's rows, and below the rows carried over (as
            // SQLite's rebuild counts them). Only the structure: none.
            let from_backup = match w.p.method {
                Method::Rebuild | Method::Create => loaded.get(&w.idx).copied().unwrap_or(0),
                _ => 0,
            };
            let mut d = TableDone { id: w.p.id.clone(), method: w.p.method, inserted: from_backup, ..Default::default() };
            let (_, constraints) = mysql_ddl_as(&w.rec.ddl, &w.t.name, "x");
            let mut finished_swap: Option<String> = None;
            if w.p.exists {
                let cur = capture::table_rec(conn, kind, &w.t).await?;
                let old_trig: Vec<(String, String)> = cur.attach.triggers.iter().map(|t| (t.name.clone(), t.sql.clone())).collect();
                let old_fks: Vec<Fk> = inbound_fks(conn, kind, &w.t).await;
                let carry = carries(w, &cur, req);
                if !carry && w.rec.partial.is_some() {
                    return Err(DbError::query(trs!(BACKUP_PARTIAL_NEEDS_KEY)));
                }
                // Rows whose key the change replaced are back under their old key already.
                let back: Vec<Vec<RawValue>> = backs.remove(&w.idx).unwrap_or_default().back.into_iter().map(|(_, to)| to).collect();
                let tmp_name = names.iter().find(|(x, _, _)| x == tq).map(|(_, _, n)| n.clone()).unwrap_or_default();
                let (d_sets, s_sets) = match carry {
                    true => (text_sets(conn, &w.t.database, &tmp_name).await?, text_sets(conn, &w.t.database, &w.t.name).await?),
                    false => Default::default(),
                };
                let carry_sql = carry.then(|| {
                    let common: Vec<String> = w
                        .rec
                        .columns
                        .iter()
                        .filter(|c| cur.columns.iter().any(|x| x.name == c.name))
                        .map(|c| q(kind, &c.name))
                        .collect();
                    let s_cols: Vec<String> = common.iter().map(|c| format!("s.{c}")).collect();
                    format!(
                        "INSERT INTO {tq} ({}) SELECT {} FROM {qn} AS s LEFT JOIN {tq} AS d ON {} WHERE {}",
                        common.join(", "),
                        s_cols.join(", "),
                        key_there(&w.rec.key, &d_sets, &s_sets),
                        carried(w.rec, back.iter().map(Vec::as_slice))
                    )
                });
                // Rows added since, carried over while nobody else can write the table: the
                // table (and the tables whose keys point at it) stay write-locked from the
                // last carry-over to the RENAME.
                if let Some(sql) = &carry_sql {
                    d.inserted += exec(conn, sql).await?;
                }
                let old_name = format!("__dbc_old_{}", rand_suffix());
                let old = format!("{}.{}", q(kind, &w.t.database), q(kind, &old_name));
                let mut locks = vec![format!("{qn} WRITE"), format!("{qn} AS s READ"), format!("{tq} WRITE"), format!("{tq} AS d READ")];
                for fk in &old_fks {
                    let c = format!("{} WRITE", fk.child.qualified(kind));
                    if !locks.contains(&c) && fk.child != w.t {
                        locks.push(c);
                    }
                }
                // What to put back if the app stops after the RENAME, on disk
                // before anything is renamed.
                let mut repair = Repair {
                    table: w.t.name.clone(),
                    swapped: false,
                    triggers: old_trig.iter().map(|(name, sql)| RepairTrigger { name: name.clone(), sql: sql.clone() }).collect(),
                    fks: old_fks
                        .iter()
                        .filter(|f| f.child != w.t && !f.name.is_empty())
                        .map(|f| RepairFk {
                            child_database: f.child.database.clone(),
                            child: f.child.name.clone(),
                            name: f.name.clone(),
                            cols: f.cols.clone(),
                            parent_cols: f.parent_cols.clone(),
                            rules: f.rules.clone(),
                        })
                        .collect(),
                    constraints: constraints.clone(),
                    temp: names.iter().find(|(x, _, _)| x == tq).map(|(_, _, n)| n.clone()),
                    between: false,
                };
                let item = |r: &Repair, quiet: bool| Leftover { database: w.t.database.clone(), table: old_name.clone(), repair: Some(r.clone()), origin: Some(here.clone()), quiet, ..Default::default() };
                write_leftover(b, &target.cfg.id, item(&repair, false), true)?;
                // The intermediate table's record, to move with the swap's (see [`SWAPS`]).
                let tq_record = names.iter().find(|(x, _, _)| x == tq).map(|(_, db, n)| Leftover { database: db.clone(), table: n.clone(), origin: Some(here.clone()), quiet: true, ..Default::default() });
                let locked = conn.execute(&format!("LOCK TABLES {}", locks.join(", ")), 0).await.is_ok();
                let swapped = async {
                    // Locked: the rows added since the first carry-over. Not locked (no LOCK
                    // TABLES privilege): once more right before the swap (a short window
                    // remains; see the known limits).
                    if let Some(sql) = &carry_sql {
                        d.inserted += exec(conn, sql).await?;
                    }
                    swap_point("locked");
                    match conn.execute(&format!("RENAME TABLE {qn} TO {old}, {tq} TO {qn}"), 0).await {
                        Ok(_) => Ok(if locked { SwapWay::OneRename } else { SwapWay::Unlocked }),
                        // MariaDB and MySQL before 8.0.13 refuse RENAME TABLE under LOCK TABLES
                        // (1192) but take ALTER TABLE … RENAME, one table at a time (1.17.0).
                        Err(e) if locked && has_code(&e, "1192") => {
                            // From here on 1.16.0 must not see this swap (see [`SWAPS`]).
                            if let Some(t) = &tq_record {
                                write_leftover(b, &target.cfg.id, t.clone(), true)?;
                            }
                            write_leftover(b, &target.cfg.id, item(&repair, true), true)?;
                            swap_point("two_steps_recorded");
                            swap_in_two(conn, &qn, &old, tq, &w.t.name, &old_name).await.map(|()| SwapWay::TwoSteps)
                        }
                        Err(e) => Err(e),
                    }
                }
                .await;
                if locked {
                    let _ = conn.execute("UNLOCK TABLES", 0).await;
                }
                let way = match swapped {
                    Ok(way) => way,
                    Err(e) => {
                        // The table is under the old name only when putting it back failed too:
                        // then the record stays, and the repair at start puts it back.
                        let stuck = mysql_table_there(conn, &w.t.database, &old_name).await.unwrap_or(true) && !mysql_table_there(conn, &w.t.database, &w.t.name).await.unwrap_or(false);
                        if !stuck {
                            note_leftover(b, &target.cfg.id, Some(&here), &w.t.database, &old_name, false);
                        }
                        return Err(e);
                    }
                };
                match way {
                    SwapWay::TwoSteps => d.notices.push(Notice { code: "swapTwoSteps", tables: Vec::new() }),
                    SwapWay::Unlocked => d.notices.push(Notice { code: "swapUnlocked", tables: Vec::new() }),
                    SwapWay::OneRename => {}
                }
                swap_point("renamed");
                repair.swapped = true;
                let _ = write_leftover(b, &target.cfg.id, item(&repair, way == SwapWay::TwoSteps), true);
                cleanup.retain(|c| c != tq);
                cleanup.push(old.clone());
                names.push((old.clone(), w.t.database.clone(), old_name.clone()));
                if let Some((_, db, n)) = names.iter().find(|(x, _, _)| x == tq) {
                    note_leftover(b, &target.cfg.id, Some(&here), db, n, false);
                }
                // Triggers move with the old table: re-create them on the new one.
                for (name, sql) in &old_trig {
                    let _ = conn.execute(&format!("DROP TRIGGER IF EXISTS {}.{}", q(kind, &w.t.database), q(kind, name)), 0).await;
                    swap_point("trigger_dropped");
                    if conn.execute(sql, 0).await.is_err() {
                        d.lost.push(Item { kind: ItemKind::Trigger, name: name.clone() });
                    }
                }
                // Foreign keys of other tables followed the old table: point them back, each
                // as defined (columns, ON DELETE, ON UPDATE). MySQL won't drop and add a
                // constraint of the same name in one ALTER: two statements.
                for fk in old_fks.iter().filter(|f| f.child != w.t && !f.name.is_empty()) {
                    let cols: Vec<String> = fk.cols.iter().map(|c| q(kind, c)).collect();
                    let pcols: Vec<String> = fk.parent_cols.iter().map(|c| q(kind, c)).collect();
                    let child = fk.child.qualified(kind);
                    let name = q(kind, &fk.name);
                    let dropped = conn.execute(&format!("ALTER TABLE {child} DROP FOREIGN KEY {name}"), 0).await.is_ok();
                    if dropped {
                        swap_point("fk_dropped");
                    }
                    let added = dropped
                        && conn
                            .execute(
                                &format!("ALTER TABLE {child} ADD CONSTRAINT {name} FOREIGN KEY ({}) REFERENCES {qn} ({}){}", cols.join(", "), pcols.join(", "), fk.rules),
                                0,
                            )
                            .await
                            .is_ok();
                    if !added {
                        d.lost.push(Item { kind: ItemKind::InboundFk, name: format!("{}.{}", fk.child.name, fk.name) });
                    }
                }
                conn.execute(&format!("DROP TABLE {old}"), 0).await?;
                cleanup.retain(|c| c != &old);
                swap_point("old_dropped");
                // The record goes once the table's own constraints are back (below).
                finished_swap = Some(old_name.clone());
            } else {
                conn.execute(&format!("RENAME TABLE {tq} TO {qn}"), 0).await?;
                cleanup.retain(|c| c != tq);
                if let Some((_, db, n)) = names.iter().find(|(x, _, _)| x == tq) {
                    note_leftover(b, &target.cfg.id, Some(&here), db, n, false);
                }
            }
            // The table's own constraints (foreign keys, checks: names are per database, so
            // they were left out of the temporary table).
            for c in constraints {
                if conn.execute(&format!("ALTER TABLE {qn} ADD {c}"), 0).await.is_err() {
                    d.lost.push(Item { kind: ItemKind::InboundFk, name: c.chars().take(60).collect() });
                }
            }
            if let Some(old_name) = finished_swap.take() {
                note_leftover(b, &target.cfg.id, Some(&here), &w.t.database, &old_name, false);
            }
            done.push(d);
        }
        // 4. What hangs on the tables, AUTO_INCREMENT.
        for w in work {
            if w.rec.structure_only && w.p.exists {
                done.push(TableDone { id: w.p.id.clone(), method: Method::Structure, ..Default::default() });
            }
            let cur = capture::table_rec(conn, kind, &w.t).await.ok();
            let (rebuilt, lost) = rebuild_attach(conn, kind, &w.t, &w.rec.attach, cur.as_ref().map(|c| &c.attach)).await;
            fix_sequences(conn, kind, &w.t, &w.rec.attach).await;
            if let Some(d) = done.iter_mut().find(|d| d.id == w.p.id) {
                d.rebuilt.extend(rebuilt);
                d.lost.extend(lost);
            }
        }
        Ok(Some(before_id))
    }
    .await;
    for c in &cleanup {
        if conn.execute(&format!("DROP TABLE IF EXISTS {c}"), 0).await.is_ok() {
            if let Some((_, db, n)) = names.iter().find(|(x, _, _)| x == c) {
                note_leftover(b, &target.cfg.id, Some(&here), db, n, false);
            }
        }
    }
    let before_id = r?;
    Ok(Outcome { before_id, before_created_ms: None, dropped_id: None, made_kept: None, tables: done, linked: also, elapsed_ms: started.elapsed().as_millis() as u64 })
}

/// A swapped table keeps the rows added since: they are carried over into the new one.
fn carries(w: &Work<'_>, cur: &TableRec, req: &Request) -> bool {
    let key_ok = !w.rec.key.is_empty() && w.rec.key.iter().all(|k| cur.columns.iter().any(|c| &c.name == k));
    !deletes(w.p, req.delete_new_rows) && key_ok
}

/// Which rows `s` of a swapped table those are, `d` being the same key in the new one: not there,
/// nor the new key of a row that is `back` under its old one.
fn carried<'a>(rec: &TableRec, back: impl ExactSizeIterator<Item = &'a [RawValue]>) -> String {
    let kind = DbKind::Mysql;
    let back: Vec<&[RawValue]> = back.collect();
    let mut sql = format!("{} IS NULL", rec.key.first().map(|k| col_ref(kind, "d", k)).unwrap_or_default());
    for c in back.chunks(follow::CHUNK) {
        sql.push_str(&format!(" AND NOT ({})", follow::key_in(kind, Some("s"), &key_defs(rec), c.iter().copied())));
    }
    sql
}

/// MySQL: the character set and the collation of a table's text columns, by name in lower case.
type TextSets = HashMap<String, (String, String)>;

async fn text_sets(conn: &dyn RelationalConnection, database: &str, table: &str) -> DbResult<TextSets> {
    let kind = DbKind::Mysql;
    let sql = format!(
        "SELECT COLUMN_NAME, CHARACTER_SET_NAME, COLLATION_NAME FROM information_schema.COLUMNS WHERE TABLE_SCHEMA = {} AND TABLE_NAME = {} AND COLLATION_NAME IS NOT NULL",
        lit(kind, database),
        lit(kind, table)
    );
    Ok(query(conn, &sql).await?.iter().map(|r| (get(r, 0).to_lowercase(), (get(r, 1), get(r, 2)))).collect())
}

/// `a = b` (alias, column, its table's [`TextSets`]). Of the same character set but another
/// collation: by `b`'s, MySQL doesn't choose.
fn same_text(a: (&str, &str, &TextSets), b: (&str, &str, &TextSets)) -> String {
    let kind = DbKind::Mysql;
    let set = |(_, c, sets): (&str, &str, &TextSets)| sets.get(&c.to_lowercase()).cloned();
    let by = match (set(a), set(b)) {
        (Some(x), Some(y)) if x.0 == y.0 && x.1 != y.1 => format!(" COLLATE {}", y.1),
        _ => String::new(),
    };
    format!("{}{by} = {}{by}", col_ref(kind, a.0, a.1), col_ref(kind, b.0, b.1))
}

/// The same key in the new table `d` and the one it replaces, `s`: which rows are carried over.
/// Where the collation was changed, only what both take for the same is the same key. A row the
/// new table doesn't take then stops the restore at a key that is there twice, instead of being
/// left out.
fn key_there(key: &[String], d: &TextSets, s: &TextSets) -> String {
    let kind = DbKind::Mysql;
    let one = |k: &String| {
        let (a, b) = (col_ref(kind, "d", k), col_ref(kind, "s", k));
        let set = |t: &TextSets| t.get(&k.to_lowercase()).cloned();
        match (set(d), set(s)) {
            (Some(x), Some(y)) if x.0 == y.0 && x.1 != y.1 => format!("{a} COLLATE {0} = {b} COLLATE {0} AND {a} COLLATE {1} = {b} COLLATE {1}", x.1, y.1),
            // (Another character set: as the value is written there.)
            (Some(x), Some(y)) if x.0 != y.0 => format!("{a} = CONVERT({b} USING {}) COLLATE {} AND CONVERT({a} USING {}) COLLATE {} = {b}", x.0, x.1, y.0, y.1),
            _ => format!("{a} = {b}"),
        }
    };
    key.iter().map(one).collect::<Vec<_>>().join(" AND ")
}

/// Refuses when a row would be left pointing at nothing because the table it points at is
/// swapped for one without its new rows: that runs no foreign key. Asked of the server, which
/// alone knows what it takes for the same value, between the merges and the COMMIT: the rows are
/// locked, the new tables filled, and a ROLLBACK leaves everything as it was. Rows that point at
/// nothing already don't count.
async fn left_pointing(conn: &dyn RelationalConnection, work: &[Work<'_>], staged: &[(usize, String)], names: &[(String, String, String)], backs: &HashMap<usize, Keys>, req: &Request) -> DbResult<()> {
    let kind = DbKind::Mysql;
    let swapped = |w: &&Work<'_>| w.p.exists && w.p.method == Method::Rebuild;
    let tmp = |w: &Work<'_>| staged.iter().find(|(i, _)| *i == w.idx).map(|(_, tq)| tq);
    let tmp_sets = async |tq: &String| match names.iter().find(|(x, _, _)| x == tq) {
        Some((_, db, n)) => text_sets(conn, db, n).await,
        None => Ok(TextSets::new()),
    };
    // (A table without a key goes back whole either way, as the preview says.)
    for w in work.iter().filter(swapped).filter(|w| !w.p.replaces_all && deletes(w.p, req.delete_new_rows)) {
        let Some(new) = tmp(w) else { continue };
        let (p_sets, n_sets) = (text_sets(conn, &w.t.database, &w.t.name).await?, tmp_sets(new).await?);
        for e in follow::edges(conn, kind, &w.t).await? {
            let both = |a: &str, sets: &TextSets, s_sets: &TextSets| e.parent_cols.iter().zip(&e.cols).map(|(p, c)| same_text((a, p, sets), ("s", c, s_sets))).collect::<Vec<_>>().join(" AND ");
            // A column the backup's table doesn't have: no row there is the one pointed at.
            let there = e.parent_cols.iter().all(|c| w.rec.columns.iter().any(|x| x.name.eq_ignore_ascii_case(c)));
            let gone = |s: &TextSets| if there { format!(" AND NOT EXISTS (SELECT 1 FROM {new} AS n WHERE {})", both("n", &n_sets, s)) } else { String::new() };
            let from = |s: &TextSets| format!("JOIN {} AS p ON {}", w.t.qualified(kind), both("p", &p_sets, s));
            let now = text_sets(conn, &e.child.database, &e.child.name).await?;
            let mut ask = Vec::new();
            match work.iter().filter(swapped).find(|c| same_table(&c.t, &e.child)) {
                None => ask.push(format!("SELECT 1 FROM {} AS s {} WHERE TRUE{}", e.child.qualified(kind), from(&now), gone(&now))),
                // Swapped as well: what its new table holds, and what it gets from the old one.
                Some(c) => {
                    let Some(to) = tmp(c) else { continue };
                    if e.cols.iter().all(|n| c.rec.columns.iter().any(|x| x.name.eq_ignore_ascii_case(n))) {
                        let then = tmp_sets(to).await?;
                        ask.push(format!("SELECT 1 FROM {to} AS s {} WHERE TRUE{}", from(&then), gone(&then)));
                        if carries(c, &capture::table_rec(conn, kind, &c.t).await?, req) {
                            let back = backs.get(&c.idx).map(|k| k.back.as_slice()).unwrap_or_default();
                            ask.push(format!(
                                "SELECT 1 FROM {} AS s {} LEFT JOIN {to} AS d ON {} WHERE {}{}",
                                c.t.qualified(kind),
                                from(&now),
                                key_there(&c.rec.key, &then, &now),
                                carried(c.rec, back.iter().map(|(_, to)| to.as_slice())),
                                gone(&now)
                            ));
                        }
                    }
                }
            }
            for sql in ask {
                // (Locked, so as they are now and not as when the transaction began.)
                let rows = query(conn, &format!("{sql} LIMIT 1 LOCK IN SHARE MODE")).await.map_err(|x| match x.code.as_deref().map(|c| c.split(' ').next().unwrap_or(c)) {
                    // Nothing MySQL can compare: can't tell.
                    Some("1267" | "1270" | "1271") => DbError::query(tr!(BACKUP_SWAP_CANT_COMPARE, table = w.t.display(), child = e.child.display())).with_code(LINKED_NOT_SAVED),
                    _ => linked_denied(x, &e.child, true),
                })?;
                if !rows.is_empty() {
                    return Err(DbError::query(tr!(BACKUP_SWAP_LEAVES_ROWS, table = w.t.display(), child = e.child.display())).with_code(LINKED_NOT_SAVED));
                }
            }
        }
    }
    Ok(())
}

/// MySQL `SHOW CREATE TABLE` text under another name, without its named constraints
/// (foreign keys and checks: their names are unique per database). Returns the statement and
/// the constraint clauses (`CONSTRAINT … FOREIGN KEY …`) to add back after the swap.
pub fn mysql_ddl_as(ddl: &str, name: &str, new: &str) -> (String, Vec<String>) {
    let head_old = format!("CREATE TABLE {}", quote(DbKind::Mysql, name));
    let head_new = format!("CREATE TABLE {}", quote(DbKind::Mysql, new));
    let body = ddl.trim().trim_end_matches(';');
    let body = match body.strip_prefix(&head_old) {
        Some(rest) => format!("{head_new}{rest}"),
        None => body.to_owned(),
    };
    let mut kept: Vec<String> = Vec::new();
    let mut constraints = Vec::new();
    for line in body.lines() {
        let t = line.trim();
        if t.starts_with("CONSTRAINT ") {
            constraints.push(t.trim_end_matches(',').to_owned());
        } else {
            kept.push(line.to_owned());
        }
    }
    // The line before the closing parenthesis must not end with a comma any more.
    if let Some(close) = kept.iter().position(|l| l.starts_with(')')) {
        if close > 0 {
            if let Some(prev) = kept.get_mut(close - 1) {
                let trimmed = prev.trim_end().trim_end_matches(',').to_owned();
                *prev = trimmed;
            }
        }
    }
    (kept.join("\n"), constraints)
}

/// Restore as new tables: created from the backup's design under a new name (indexes
/// renamed, no foreign keys, triggers, policies or grants), filled with the backup's rows.
async fn restore_as_new(
    b: &Backups,
    conn: &dyn RelationalConnection,
    kind: DbKind,
    entry: &Entry,
    work: &[Work<'_>],
    cancel: &AtomicBool,
    started: Instant,
) -> DbResult<Outcome> {
    let mut rows = Rows::open(b, entry)?;
    let mut done = Vec::new();
    let mut created: Vec<String> = Vec::new();
    let r: DbResult<()> = async {
        let mut order: Vec<&Work<'_>> = work.iter().collect();
        order.sort_by_key(|w| w.idx);
        for w in order {
            let Some(mut d) = design_of(w.rec) else {
                return Err(DbError::query(trs!(BACKUP_NO_DESIGN_FOR_NEW)));
            };
            let name = w.p.new_name.clone().unwrap_or_else(|| new_name(&w.rec.name, crate::store::history::now_ms()));
            let suffix = name.rsplit("_restored_").next().unwrap_or("r").to_owned();
            d.name = name.clone();
            d.foreign_keys.clear();
            for ix in &mut d.indexes {
                ix.name = format!("{}_{suffix}", ix.name.chars().take(40).collect::<String>());
            }
            for u in &mut d.uniques {
                if !u.name.is_empty() {
                    u.name = format!("{}_{suffix}", u.name.chars().take(40).collect::<String>());
                }
            }
            for c in &mut d.checks {
                if !c.name.is_empty() {
                    c.name = format!("{}_{suffix}", c.name.chars().take(40).collect::<String>());
                }
            }
            if let Some(pk) = &mut d.primary_key {
                pk.name = None;
            }
            let nt = Tbl { name: name.clone(), ..w.t.clone() };
            let make = async {
                crate::plain_strings::write_local(conn, kind).await?;
                for s in crate::design::ddl::create_statements(kind, &nt.table_ref(), &d, None) {
                    use crate::design::ddl::Role;
                    if matches!(s.role, Role::Ddl | Role::AfterCommit) {
                        conn.execute(&s.sql.replace(" CONCURRENTLY", ""), 0).await?;
                    }
                }
                Ok::<_, DbError>(())
            };
            if kind == DbKind::Postgres {
                // One transaction, for the setting above.
                conn.execute("BEGIN", 0).await?;
                if let Err(e) = make.await {
                    let _ = conn.execute("ROLLBACK", 0).await;
                    return Err(e);
                }
                conn.execute("COMMIT", 0).await?;
            } else {
                make.await?;
            }
            created.push(nt.qualified(kind));
            let overriding = kind == DbKind::Postgres && w.rec.columns.iter().any(|c| c.identity_always);
            let inserted = load_rows(conn, kind, &mut rows, w.idx, &nt.qualified(kind), w.rec, overriding, cancel).await?;
            done.push(TableDone { id: w.p.id.clone(), method: Method::NewTable, inserted, new_name: Some(name), ..Default::default() });
        }
        Ok(())
    }
    .await;
    if let Err(e) = r {
        for t in created.iter().rev() {
            let _ = conn.execute(&format!("DROP TABLE IF EXISTS {t}"), 0).await;
        }
        return Err(e);
    }
    Ok(Outcome { before_id: None, before_created_ms: None, dropped_id: None, made_kept: None, tables: done, linked: Vec::new(), elapsed_ms: started.elapsed().as_millis() as u64 })
}

// ---------------------------------------------------------------------------------------
// Undo: the tables the restore made
// ---------------------------------------------------------------------------------------

/// The tables a restore made that are still there, with the partitions below them (dropping a
/// partitioned table drops those too, also the ones added since).
async fn made_tables(conn: &dyn RelationalConnection, kind: DbKind, database: &str, created: &[String]) -> DbResult<Vec<Tbl>> {
    let mut out: Vec<Tbl> = Vec::new();
    for id in created {
        let (schema, name) = match id.split_once('.') {
            Some((s, n)) if kind == DbKind::Postgres => (Some(s.to_owned()), n.to_owned()),
            _ => (None, id.clone()),
        };
        let t = Tbl { database: database.to_owned(), schema, name };
        if out.contains(&t) || !table_exists(conn, kind, &t).await? {
            continue;
        }
        if kind == DbKind::Postgres {
            // (`relispartition` is PostgreSQL 10 and later; before that there are no partitions.)
            let below = query(
                conn,
                &format!(
                    "WITH RECURSIVE p AS (SELECT inhrelid FROM pg_inherits WHERE inhparent = {}::regclass \
                     UNION SELECT i.inhrelid FROM pg_inherits i JOIN p ON i.inhparent = p.inhrelid) \
                     SELECT n.nspname, c.relname FROM p JOIN pg_class c ON c.oid = p.inhrelid JOIN pg_namespace n ON n.oid = c.relnamespace \
                     WHERE c.relkind IN ('r', 'p') AND to_jsonb(c) ->> 'relispartition' = 'true' ORDER BY 1, 2",
                    lit(kind, &t.qualified(kind))
                ),
            )
            .await?;
            out.push(t);
            for r in &below {
                let t = Tbl { database: database.to_owned(), schema: Some(get(r, 0)), name: get(r, 1) };
                if !out.contains(&t) {
                    out.push(t);
                }
            }
        } else {
            out.push(t);
        }
    }
    Ok(out)
}

/// Everything a backup of these tables has to have before they are dropped: like dropping them
/// by hand (the tables whose rows go along, the partitions). `Err` when that can't be told.
async fn drop_plan(conn: &dyn RelationalConnection, kind: DbKind, database: &str, tables: &[Tbl]) -> DbResult<Vec<(Tbl, bool)>> {
    use super::scope::{Effect, Scope, Target as Named};
    let targets = tables.iter().map(|t| Named { schema: t.schema.clone(), name: t.name.clone(), effect: Effect::Data, inserted: false }).collect();
    let s = Scope { op: Some(super::model::Op::DropTable), targets, ..Default::default() };
    let plan = Box::pin(super::before::plan_scope(kind, conn, Some(database), s, true, u64::MAX, false)).await?;
    let missing = tables.iter().find(|t| !plan.resolved.iter().any(|(r, _)| same_table(r, t)));
    match (plan.why.is_some(), missing) {
        (false, None) => Ok(plan.resolved),
        (_, t) => Err(DbError::query(tr!(BACKUP_UNDO_CANT_TELL, table = t.or(tables.first()).map(Tbl::display).unwrap_or_default()))),
    }
}

/// What the undo does to the tables the restore made: with `delete` they go whole, each with
/// the rows it has now; else they stay. And why they can't go, when that can be told without
/// waiting for a lock or taking one.
pub async fn made_preview(conn: &dyn RelationalConnection, kind: DbKind, database: &str, created: &[String], delete: bool) -> DbResult<(Vec<TablePreview>, Option<String>)> {
    let mut cant = if delete && kind == DbKind::Mysql { no_lock_right(conn, database).await } else { None };
    super::before::begin_read(kind, conn).await?;
    let r = async {
        let tables = made_tables(conn, kind, database, created).await?;
        let deadline = Instant::now() + COUNT_TIME;
        let mut out = Vec::new();
        for t in &tables {
            let mut p = made_item(t.display(), t.name.clone(), delete);
            p.schema = t.schema.clone();
            if delete {
                let only = if kind == DbKind::Postgres { "ONLY " } else { "" };
                let mut n = 0u64;
                let all = Instant::now() < deadline && scan(conn, &format!("SELECT 1 FROM {only}{}", t.qualified(kind)), deadline, COUNT_ROWS, |_| n += 1).await?;
                counted(&mut p, all.then_some(n));
            }
            out.push(p);
        }
        if delete && !tables.is_empty() && cant.is_none() {
            cant = others_in_the_way(conn, kind, database, &tables).await?;
        }
        Ok((out, cant.filter(|_| !tables.is_empty())))
    }
    .await;
    super::before::end_read(kind, conn).await;
    r
}

/// Why tables outside `tables` stop them from going: SQLite would delete or change rows there,
/// the others refuse the drop.
async fn others_in_the_way(conn: &dyn RelationalConnection, kind: DbKind, database: &str, tables: &[Tbl]) -> DbResult<Option<String>> {
    let outside = |x: &Tbl| !tables.iter().any(|t| same_table(t, x));
    for t in tables {
        if kind == DbKind::Sqlite {
            // Dropping a table deletes its rows first: foreign keys act on the others.
            let along = drop_plan(conn, kind, database, std::slice::from_ref(t)).await?;
            if let Some((x, _)) = along.iter().find(|(x, _)| outside(x)) {
                return Ok(Some(tr!(BACKUP_UNDO_WOULD_CHANGE, table = t.display(), other = x.display())));
            }
        } else if let Some(e) = follow::edges(conn, kind, t).await?.iter().find(|e| outside(&e.child)) {
            return Ok(Some(tr!(BACKUP_UNDO_REFERRED, table = t.display(), other = e.child.display())));
        }
    }
    Ok(None)
}

// ---- MySQL: nobody writes between the last look and the drop ----

/// Connections a test lets "accept" `LOCK TABLES` without locking: the statement isn't sent.
static LOCK_NOT_SENT: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

#[doc(hidden)]
pub fn set_undo_lock_not_sent(conn_id: &str, on: bool) {
    let mut g = LOCK_NOT_SENT.lock().unwrap_or_else(|e| e.into_inner());
    g.retain(|id| id != conn_id);
    g.extend(on.then(|| conn_id.to_owned()));
}

/// MySQL: why no table of this database can be locked by this account, if that shows on the name
/// of a table that isn't there (nothing to wait for, nobody is locked out): the right is checked
/// first. `None` can still mean that it isn't known.
async fn no_lock_right(conn: &dyn RelationalConnection, database: &str) -> Option<String> {
    let _ = conn.execute("SET SESSION lock_wait_timeout = 1", 0).await;
    let none = Tbl { database: database.to_owned(), schema: None, name: format!("__dbc_none_{}", rand_suffix()) };
    let r = conn.execute(&format!("LOCK TABLES {} READ", none.qualified(DbKind::Mysql)), 0).await;
    let _ = conn.execute("SET SESSION lock_wait_timeout = DEFAULT", 0).await;
    match r {
        Ok(_) => {
            let _ = conn.execute("UNLOCK TABLES", 0).await;
            Some(trs!(BACKUP_UNDO_NOT_LOCKED).to_owned())
        }
        Err(e) if is_code(&e, "1044") => Some(trs!(BACKUP_UNDO_NO_LOCK_RIGHT).to_owned()),
        Err(_) => None,
    }
}

fn is_code(e: &DbError, code: &str) -> bool {
    e.code.as_deref().is_some_and(|c| c.starts_with(code))
}

/// MySQL: locks the tables for this connection alone. The inner error: they aren't locked, and
/// why. Some servers (TiDB, Vitess) are said to accept the statement and lock nothing: with locks
/// held, reading one under another name is an error.
async fn lock_made(conn: &dyn RelationalConnection, conn_id: &str, tables: &[Tbl]) -> DbResult<Result<(), String>> {
    const KIND: DbKind = DbKind::Mysql;
    let _ = conn.execute("SET SESSION lock_wait_timeout = 10", 0).await;
    let locks = tables.iter().map(|t| format!("{} WRITE", t.qualified(KIND))).collect::<Vec<_>>().join(", ");
    let sent = !LOCK_NOT_SENT.lock().unwrap_or_else(|e| e.into_inner()).iter().any(|id| id == conn_id);
    if sent {
        match conn.execute(&format!("LOCK TABLES {locks}"), 0).await {
            Ok(_) => {}
            Err(e) if ["1044", "1045", "1142", "1227"].iter().any(|c| is_code(&e, c)) => return Ok(Err(trs!(BACKUP_UNDO_NO_LOCK_RIGHT).to_owned())),
            Err(e) => return Err(e),
        }
    }
    let Some(t) = tables.first() else { return Ok(Ok(())) };
    match conn.execute(&format!("SELECT 1 FROM {} AS `__dbc_other_name` LIMIT 0", t.qualified(KIND)), 0).await {
        Err(e) if is_code(&e, "1100") => Ok(Ok(())),
        _ => {
            let _ = conn.execute("UNLOCK TABLES", 0).await;
            Ok(Err(trs!(BACKUP_UNDO_NOT_LOCKED).to_owned()))
        }
    }
}

/// Before the undo backs up or changes anything: why the tables couldn't be deleted safely in
/// the end (MySQL: locks them for a moment to see).
pub async fn cant_drop_made(conn: &dyn RelationalConnection, kind: DbKind, conn_id: &str, database: &str, created: &[String]) -> DbResult<Option<String>> {
    if kind != DbKind::Mysql {
        return Ok(None);
    }
    let tables = made_tables(conn, kind, database, created).await?;
    let locked = lock_made(conn, conn_id, &tables).await?;
    let _ = conn.execute("UNLOCK TABLES", 0).await;
    Ok(locked.err())
}

/// One thing a restore made, for the undo's preview.
pub(super) fn made_item(id: String, name: String, delete: bool) -> TablePreview {
    let method = if delete { Method::Drop } else { Method::Leave };
    TablePreview { id, name, selected: true, exists: true, method, replaces_all: delete, ..Default::default() }
}

/// `n`: how many rows go with it, `None` when they couldn't be counted.
pub(super) fn counted(p: &mut TablePreview, n: Option<u64>) {
    (p.current_rows, p.current_exact, p.new_rows, p.counted_all, p.compare_tried) = (n, n.is_some(), n, n.is_some(), true);
}

/// Backs up the tables the undo is about to drop, whole, whatever the settings and limits say:
/// what is in them can be there only since the restore.
pub async fn save_made(b: &Backups, ctx: &super::before::Ctx<'_>, conn: &dyn RelationalConnection, database: &str, created: &[String], cancel: &AtomicBool) -> DbResult<Option<Entry>> {
    let kind = ctx.cfg.kind;
    let tables = made_tables(conn, kind, database, created).await?;
    if tables.is_empty() {
        return Ok(None);
    }
    let mut all = drop_plan(conn, kind, database, &tables).await?;
    if kind == DbKind::Sqlite {
        // Restored in this order, and SQLite adds no row whose foreign key points at a table that
        // isn't there yet.
        let list: Vec<Tbl> = all.iter().map(|(t, _)| t.clone()).collect();
        let mut above = Vec::new();
        for t in &list {
            for f in follow::outbound(conn, kind, t).await? {
                above.extend(list.iter().filter(|p| *p != t && points_at(&f, p)).map(|p| (p.clone(), t.clone())));
            }
        }
        all = spread::parents_first(&list, &above).into_iter().filter_map(|i| all.get(i).cloned()).collect();
    }
    super::before::capture_tables(b, ctx, conn, &all, cancel).await.map(Some)
}

/// What an undo did to the things the restore had made.
#[derive(Debug, Default)]
pub struct Unmade {
    /// Deleted, each with how many rows were in it.
    pub gone: Vec<(String, u64)>,
    /// Left where they are, each with the reason.
    pub kept: Vec<(String, String)>,
    /// Tables go all or none: why these stay, without a reason for each.
    pub refused: Option<String>,
    /// Stopped the rest.
    pub error: Option<DbError>,
    /// With `error`: nobody could tell any more which of them are gone.
    pub unsure: bool,
}

impl Unmade {
    pub fn stopped(e: DbError) -> Self {
        Self { error: Some(e), ..Default::default() }
    }

    pub(super) fn keep_changed(&mut self, id: String) {
        let why = tr!(BACKUP_UNDO_CHANGED, table = id);
        self.kept.push((id, why));
    }
}

/// All the rows of a table (documents of a collection) as one value: how many, and the sum of
/// their hashes. The order doesn't count, how often a row is there does.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(super) struct Contents {
    n: u64,
    sum: u128,
}

impl Contents {
    pub(super) fn add(&mut self, hash: u128) {
        self.n += 1;
        self.sum = self.sum.wrapping_add(hash);
    }

    pub(super) fn len(&self) -> u64 {
        self.n
    }
}

/// The tables of the backup, and for each why it can't count as what it was then: other columns,
/// or a row that isn't in the backup (value by value as both reads give them), or it couldn't be
/// compared. Fewer rows count as the same: dropping the table loses nothing the backup hasn't
/// got, and the undo's own restore may have deleted some through a foreign key.
async fn still_same(b: &Backups, conn: &dyn RelationalConnection, kind: DbKind, saved: &Entry, stop: &AtomicBool) -> DbResult<Vec<(Tbl, Option<String>)>> {
    let recs = read_tables(b, saved)?;
    let mut rows = Rows::open(b, saved)?;
    let mut out = Vec::new();
    for (idx, rec) in recs.iter().enumerate() {
        // (A hidden rowid beside the key isn't the owner's: VACUUM changes it.)
        let at = super::rowids::compared(kind, rec);
        let hash = |r: &[RawValue]| typed_hash(at.iter().filter_map(|i| r.get(*i)));
        // Each row's hash, how often.
        let mut then: std::collections::HashMap<u128, u64> = std::collections::HashMap::new();
        while let Some(batch) = rows.next(idx)? {
            super::nosql::cancelled(stop)?;
            batch.iter().for_each(|r| *then.entry(hash(r)).or_default() += 1);
        }
        let t = tbl_of(kind, &saved.database.clone().unwrap_or_default(), rec);
        if kind == DbKind::Postgres {
            conn.execute("SAVEPOINT dbc_same", 0).await?;
        }
        let same = async {
            if capture::columns_now(conn, kind, &t).await? != rec.columns {
                return Ok::<_, DbError>(false);
            }
            let mut extra = false;
            if !rec.structure_only {
                let sql = capture::select_sql(kind, &t, rec, None, false);
                scan_until(conn, &sql, Instant::now() + std::time::Duration::from_secs(24 * 3600), u64::MAX, Some(stop), |r| match then.get_mut(&hash(r)) {
                    Some(n) if *n > 0 => *n -= 1,
                    _ => extra = true,
                })
                .await?;
            }
            Ok(!extra)
        }
        .await;
        super::nosql::cancelled(stop)?;
        if kind == DbKind::Postgres {
            if same.is_err() {
                conn.execute("ROLLBACK TO SAVEPOINT dbc_same", 0).await?;
            }
            conn.execute("RELEASE SAVEPOINT dbc_same", 0).await?;
        }
        let why = match same {
            Ok(true) => None,
            Ok(false) => Some(tr!(BACKUP_UNDO_CHANGED_SINCE, table = t.display())),
            Err(e) => Some(tr!(BACKUP_UNDO_CANT_COMPARE, table = t.display(), error = e.message)),
        };
        out.push((t, why));
    }
    Ok(out)
}

/// Undo of a restore: drops the tables it made, as dropping them by hand would (what refers to
/// them stops it). All of them or none: one that isn't as it is in `saved` (the backup made of
/// them just before), one whose drop would change another table, one the database won't drop, and
/// every one stays. `stop` counts until the first drop.
pub async fn drop_made(b: &Backups, conn: &dyn RelationalConnection, kind: DbKind, database: &str, created: &[String], saved: &Entry, stop: &AtomicBool) -> Unmade {
    let tables = match made_tables(conn, kind, database, created).await {
        Ok(t) if t.is_empty() => return Unmade::default(),
        Ok(t) => t,
        Err(e) => return Unmade::stopped(e),
    };
    // Nobody writes between the last look and the drop.
    let start = match kind {
        DbKind::Postgres => vec!["BEGIN".to_owned(), "SET LOCAL lock_timeout = '10s'".into(), format!("LOCK TABLE {} IN ACCESS EXCLUSIVE MODE", names(kind, &tables))],
        DbKind::Sqlite => vec!["BEGIN IMMEDIATE".to_owned()],
        _ => vec!["SET time_zone = '+00:00'".to_owned(), "SET SESSION foreign_key_checks = 1".into()],
    };
    let mut tried = false;
    let r: DbResult<Option<String>> = async {
        for s in &start {
            conn.execute(s, 0).await?;
        }
        if kind == DbKind::Mysql {
            if let Err(why) = lock_made(conn, &saved.conn_id, &tables).await? {
                return Ok(Some(why));
            }
        }
        let same = match still_same(b, conn, kind, saved, stop).await {
            Err(_) if stop.load(std::sync::atomic::Ordering::Relaxed) => return Ok(Some(trs!(BACKUP_UNDO_YOU_STOPPED).to_owned())),
            r => r?,
        };
        let mut changed: Vec<String> = Vec::new();
        for t in &tables {
            match same.iter().find(|(s, _)| same_table(s, t)) {
                Some((_, None)) => {}
                Some((_, Some(why))) => changed.push(why.clone()),
                None => changed.push(tr!(BACKUP_UNDO_CHANGED_SINCE, table = t.display())),
            }
        }
        if !changed.is_empty() {
            return Ok(Some(changed.join(trs!(BACKUP_CLAUSE_SEP))));
        }
        if let Some(why) = others_in_the_way(conn, kind, database, &tables).await? {
            return Ok(Some(why));
        }
        if !b.hold_stops(&saved.conn_id, stop) {
            return Ok(Some(trs!(BACKUP_UNDO_YOU_STOPPED).to_owned()));
        }
        tried = true;
        let went = async {
            drop_all(conn, kind, &tables).await?;
            if kind != DbKind::Mysql {
                conn.execute("COMMIT", 0).await?;
            }
            Ok::<_, DbError>(())
        }
        .await;
        Ok(went.err().map(|e| tr!(BACKUP_UNDO_NOT_LET, error = e.message)))
    }
    .await;
    if !matches!(r, Ok(None)) && kind != DbKind::Mysql {
        let _ = conn.execute("ROLLBACK", 0).await;
    }
    // MySQL before 8 and MariaDB drop some of them and then fail on one: which are there counts.
    let mut out = Unmade::default();
    let gone = match &r {
        Ok(None) => tables.clone(),
        _ if !tried => Vec::new(),
        _ => match made_tables(conn, kind, database, created).await {
            Ok(there) => tables.iter().filter(|t| !there.contains(t)).cloned().collect(),
            Err(e) => {
                (out.unsure, out.error) = (true, Some(e));
                Vec::new()
            }
        },
    };
    if kind == DbKind::Mysql {
        let _ = conn.execute("UNLOCK TABLES", 0).await;
    }
    let rows = |t: &Tbl| saved.tables.iter().find(|s| s.name == t.name && s.schema == t.schema).map_or(0, |s| s.rows);
    out.gone = gone.iter().map(|t| (t.display(), rows(t))).collect();
    match r {
        Ok(why) if out.error.is_none() && gone.len() < tables.len() => out.refused = why,
        Err(e) => out.error = Some(e),
        Ok(_) => {}
    }
    out
}

fn names(kind: DbKind, tables: &[Tbl]) -> String {
    tables.iter().map(|t| t.qualified(kind)).collect::<Vec<_>>().join(", ")
}

/// Drops all of them, inside the transaction or with the locks held.
async fn drop_all(conn: &dyn RelationalConnection, kind: DbKind, tables: &[Tbl]) -> DbResult<()> {
    if kind == DbKind::Sqlite {
        return drop_each(conn, tables).await;
    }
    let mut list = tables.to_vec();
    if kind == DbKind::Mysql {
        // (Before 8, a table others refer to goes only after them, also within the statement.)
        let mut above = Vec::new();
        for t in tables {
            let below = follow::edges(conn, kind, t).await?;
            above.extend(below.into_iter().filter(|e| !same_table(&e.child, t)).map(|e| (t.clone(), e.child)));
        }
        list = spread::parents_first(tables, &above).into_iter().rev().filter_map(|i| tables.get(i).cloned()).collect();
    }
    conn.execute(&format!("DROP TABLE {}", names(kind, &list)), 0).await.map(|_| ())
}

/// SQLite: one by one, the ones made last first, as long as one goes (a table others refer to can
/// go once they are gone). What is left refers to each other: SQLite then looks at the foreign
/// keys when the transaction ends, unless a table that stays refers to one of them.
async fn drop_each(conn: &dyn RelationalConnection, tables: &[Tbl]) -> DbResult<()> {
    const KIND: DbKind = DbKind::Sqlite;
    let mut left: Vec<&Tbl> = tables.iter().rev().collect();
    let mut later = false;
    while !left.is_empty() {
        let mut again = Vec::new();
        let mut error = None;
        for t in &left {
            if let Err(e) = conn.execute(&format!("DROP TABLE {}", t.qualified(KIND)), 0).await {
                again.push(*t);
                error.get_or_insert(DbError::query(format!("{}: {}", t.display(), e.message)));
            }
        }
        if let Some(e) = error.filter(|_| again.len() == left.len()) {
            if later {
                return Err(e);
            }
            for t in &again {
                if follow::edges(conn, KIND, t).await?.iter().any(|x| !tables.iter().any(|t| same_table(t, &x.child))) {
                    return Err(e);
                }
            }
            conn.execute("PRAGMA defer_foreign_keys = ON", 0).await?;
            later = true;
        }
        left = again;
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    /// What a MySQL backup shows the same way as `SHOW CREATE TABLE` (a bit,
    /// CURRENT_TIMESTAMP, a number) is no sign of MariaDB; a quoted literal or DEFAULT NULL is.
    #[test]
    #[allow(clippy::unwrap_used, clippy::indexing_slicing)]
    fn old_defaults_judged_by_quoted_literals() {
        use crate::design::model::{DefaultValue as D, TableDesign};
        use crate::design::model::Column;
        let rec = |cols: Vec<Column>, ddl: &str| TableRec {
            ddl: ddl.into(),
            design: serde_json::to_value(TableDesign { name: "t".into(), columns: cols, ..Default::default() }).ok(),
            ..Default::default()
        };
        let col = |name: &str, ty: &str, v: &str| Column {
            id: name.into(),
            name: name.into(),
            data_type: ty.into(),
            nullable: true,
            default: Some(D::Value(v.into())),
            ..Default::default()
        };
        let mysql = "CREATE TABLE `t` (\n  `flags` bit(3) DEFAULT b'101',\n  `made` datetime DEFAULT CURRENT_TIMESTAMP ON UPDATE CURRENT_TIMESTAMP,\n  `n` int DEFAULT '5',\n  `city` varchar(20) DEFAULT 'Perth',\n  `word` varchar(5) DEFAULT 'NULL'\n) ENGINE=InnoDB";
        let mut recs = vec![rec(
            vec![col("flags", "bit", "b'101'"), col("made", "datetime", "CURRENT_TIMESTAMP"), col("n", "int", "5"), col("city", "varchar", "Perth"), col("word", "varchar", "NULL")],
            mysql,
        )];
        // MariaDB's: the quoted literal, and the word NULL for DEFAULT NULL.
        let maria = "CREATE TABLE `t` (\n  `city` varchar(20) DEFAULT 'Perth',\n  `said` varchar(20) DEFAULT NULL\n) ENGINE=InnoDB";
        recs.push(rec(vec![col("city", "varchar", "'Perth'")], maria));
        recs.push(rec(vec![col("said", "varchar", "NULL")], maria));
        let before = recs[0].design.clone();
        old_defaults(DbKind::Mysql, &mut recs);
        assert!(recs.iter().all(|r| r.defaults_as_values));
        assert_eq!(recs[0].design, before, "MySQL's kept as they are");
        let of = |r: &TableRec| serde_json::from_value::<TableDesign>(r.design.clone().unwrap()).unwrap().columns[0].default.clone();
        assert_eq!(of(&recs[1]), Some(D::Value("Perth".into())));
        assert_eq!(of(&recs[2]), None);
    }

    /// Who may create triggers with binary logging on (SHOW GRANTS lines).
    #[test]
    fn trigger_rights_from_grants() {
        let up = |v: &[&str]| v.iter().map(|l| l.to_ascii_uppercase()).collect::<Vec<_>>();
        assert!(!mysql_grants_allow_triggers(&up(&["GRANT USAGE ON *.* TO `dbclient`@`%`", "GRANT ALL PRIVILEGES ON `dbclient`.* TO `dbclient`@`%`"])));
        assert!(mysql_grants_allow_triggers(&up(&["GRANT SELECT, SUPER ON *.* TO `a`@`%`"])));
        assert!(mysql_grants_allow_triggers(&up(&["GRANT ALL PRIVILEGES ON *.* TO `root`@`%` WITH GRANT OPTION"])));
        assert!(mysql_grants_allow_triggers(&up(&["GRANT USAGE ON *.* TO `a`@`%`", "GRANT `admin`@`%` TO `a`@`%`"])), "a role: can't tell");
        assert!(!mysql_grants_allow_triggers(&up(&["GRANT SUPERVISOR_X ON *.* TO `a`@`%`"])));
    }

    /// The leftovers record with what a swap has to put back is still read by the structure
    /// earlier builds had (database and table only), and an old record by the new one.
    #[test]
    fn leftovers_record_reads_both_ways() {
        #[derive(Debug, serde::Deserialize, serde::Serialize, PartialEq)]
        struct OldLeftover {
            database: String,
            table: String,
        }
        let new = vec![Leftover {
            database: "d".into(),
            table: "__dbc_old_0123456789".into(),
            repair: Some(Repair {
                table: "t".into(),
                swapped: true,
                triggers: vec![RepairTrigger { name: "tr".into(), sql: "CREATE TRIGGER tr BEFORE UPDATE ON t FOR EACH ROW SET NEW.a = 1".into() }],
                fks: vec![RepairFk {
                    child_database: "d".into(),
                    child: "c".into(),
                    name: "fk".into(),
                    cols: vec!["pid".into()],
                    parent_cols: vec!["id".into()],
                    rules: "ON DELETE CASCADE".into(),
                }],
                constraints: vec!["ADD CONSTRAINT x CHECK (a > 0)".into()],
                temp: Some("__dbc_restore_0123456789".into()),
                between: true,
            }),
            problems: vec![
                Problem { what: "keptOld".into(), name: "t".into(), error: "e".into(), sql: None },
                Problem { what: "trigger".into(), name: "tr".into(), error: "e".into(), sql: Some("CREATE TRIGGER tr BEFORE UPDATE ON t FOR EACH ROW SET NEW.a = 1".into()) },
            ],
            origin: None,
            quiet: false,
        }];
        let bytes = serde_json::to_vec(&new).unwrap();
        let old: Vec<OldLeftover> = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(old, [OldLeftover { database: "d".into(), table: "__dbc_old_0123456789".into() }]);
        let back: Vec<Leftover> = serde_json::from_slice(&serde_json::to_vec(&old).unwrap()).unwrap();
        assert_eq!(back, [Leftover { database: "d".into(), table: "__dbc_old_0123456789".into(), ..Default::default() }]);
        let again: Vec<Leftover> = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(again, new);
    }

    /// A problem may carry the trigger's statement. The record as a build without that field
    /// defines it reads the new file (the statement skipped), and what it writes back reads
    /// here without one. The record of the one-time notice for finished swaps is a file of its
    /// own.
    #[test]
    fn leftovers_with_trigger_statement_read_by_the_previous_build() {
        #[derive(Debug, Deserialize, Serialize, PartialEq)]
        struct ProblemR3 {
            what: String,
            name: String,
            error: String,
        }
        #[derive(Debug, Deserialize, Serialize)]
        struct LeftoverR3 {
            database: String,
            table: String,
            #[serde(default)]
            repair: Option<serde_json::Value>,
            #[serde(default)]
            problems: Vec<ProblemR3>,
        }
        let new = vec![Leftover {
            database: "d".into(),
            table: "__dbc_old_0123456789".into(),
            problems: vec![Problem { what: "trigger".into(), name: "tr".into(), error: "no SUPER".into(), sql: Some("CREATE TRIGGER tr BEFORE UPDATE ON t FOR EACH ROW SET NEW.a = 1".into()) }],
            ..Default::default()
        }];
        let bytes = serde_json::to_vec(&new).unwrap();
        let old: Vec<LeftoverR3> = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(old[0].problems, [ProblemR3 { what: "trigger".into(), name: "tr".into(), error: "no SUPER".into() }]);
        let back: Vec<Leftover> = serde_json::from_slice(&serde_json::to_vec(&old).unwrap()).unwrap();
        assert_eq!(back[0].problems[0].sql, None);
        assert_eq!(back[0].problems[0].what, "trigger");
        // No statement: the field isn't written (the file reads as the third round's).
        let plain = serde_json::to_string(&Problem { what: "keptOld".into(), ..Default::default() }).unwrap();
        assert!(!plain.contains("sql"), "{plain}");
        // The notice record: missing fields default.
        let r: Vec<Repaired> = serde_json::from_slice(br#"[{"database":"d","table":"t"}]"#).unwrap();
        assert_eq!(r, [Repaired { database: "d".into(), table: "t".into(), ..Default::default() }]);
    }

    /// A record that says where the restore ran, read by 1.15.1 as it defines it: the rest is
    /// there, the place skipped. What it writes back, like its own records, has none.
    #[test]
    fn leftovers_with_a_place_read_by_1_15_1() {
        #[derive(Debug, Deserialize, Serialize, PartialEq)]
        struct Leftover1151 {
            database: String,
            table: String,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            repair: Option<Repair>,
            #[serde(default, skip_serializing_if = "Vec::is_empty")]
            problems: Vec<Problem>,
        }
        let cfg = serde_json::from_value(serde_json::json!({
            "id": "c1", "name": "shop", "kind": "mysql", "host": "db1", "port": 3306, "user": "ann", "database": "d",
            "ssh": { "enabled": true, "host": "edge", "port": 22, "user": "me", "auth": "key", "keyFile": "/key" },
        }))
        .unwrap();
        let new = vec![Leftover {
            database: "d".into(),
            table: "__dbc_old_0123456789".into(),
            repair: Some(Repair { table: "t".into(), swapped: true, ..Default::default() }),
            problems: vec![Problem { what: "keptOld".into(), name: "t".into(), ..Default::default() }],
            origin: Some(Origin::of(&cfg, None)),
            quiet: false,
        }];
        let text = serde_json::to_string(&new).unwrap();
        assert!(text.contains(r#""server":"me@edge:22""#) && text.contains(r#""user":"ann""#) && !text.contains("/key"), "{text}");
        assert_eq!(serde_json::from_str::<Vec<Leftover>>(&text).unwrap(), new);
        let old: Vec<Leftover1151> = serde_json::from_str(&text).unwrap();
        assert_eq!((&old[0].repair, &old[0].problems), (&new[0].repair, &new[0].problems));
        let back = serde_json::to_string(&old).unwrap();
        assert!(!back.contains("origin"));
        assert_eq!(serde_json::from_str::<Vec<Leftover>>(&back).unwrap(), [Leftover { origin: None, ..new[0].clone() }]);
        assert!(!serde_json::to_string(&Leftover::default()).unwrap().contains("origin"));
    }

    /// The restore session drops the modes that refuse zero dates and keeps
    /// the rest.
    #[test]
    fn mysql_mode_for_restore_takes_zero_dates() {
        assert_eq!(
            mysql_mode_for_restore("ONLY_FULL_GROUP_BY,STRICT_TRANS_TABLES,NO_ZERO_IN_DATE,NO_ZERO_DATE,ERROR_FOR_DIVISION_BY_ZERO,NO_ENGINE_SUBSTITUTION"),
            "ONLY_FULL_GROUP_BY,ERROR_FOR_DIVISION_BY_ZERO,NO_ENGINE_SUBSTITUTION,NO_AUTO_VALUE_ON_ZERO"
        );
        assert_eq!(mysql_mode_for_restore(""), "NO_AUTO_VALUE_ON_ZERO");
        assert_eq!(mysql_mode_for_restore("TRADITIONAL,NO_BACKSLASH_ESCAPES,NO_AUTO_VALUE_ON_ZERO,ANSI_QUOTES"), "NO_AUTO_VALUE_ON_ZERO,ANSI_QUOTES");
    }

    #[test]
    fn mysql_ddl_rename_and_constraints() {
        let ddl = "CREATE TABLE `orders` (\n  `id` int NOT NULL,\n  `u` int DEFAULT NULL,\n  PRIMARY KEY (`id`),\n  KEY `u` (`u`),\n  CONSTRAINT `fk_u` FOREIGN KEY (`u`) REFERENCES `users` (`id`),\n  CONSTRAINT `chk` CHECK ((`id` > 0))\n) ENGINE=InnoDB";
        let (sql, cons) = mysql_ddl_as(ddl, "orders", "__dbc_restore_x");
        assert!(sql.starts_with("CREATE TABLE `__dbc_restore_x` ("));
        assert!(sql.contains("KEY `u` (`u`)\n)"), "{sql}");
        assert_eq!(cons.len(), 2);
        assert!(cons[0].starts_with("CONSTRAINT `fk_u` FOREIGN KEY"));
    }

    #[test]
    fn hash_text_forms_match() {
        let a = hash_values([RawValue::Int(5)].iter());
        let b = hash_values([RawValue::Text("5".into())].iter());
        assert_eq!(a, b);
        assert_ne!(hash_values([RawValue::Null].iter()), hash_values([RawValue::Text(String::new())].iter()));
    }

    #[test]
    fn current_order_kept_new_columns_last() {
        use crate::design::model::Column;
        let col = |id: &str, n: &str| Column { id: id.into(), name: n.into(), data_type: "int".into(), ..Default::default() };
        let cur = TableDesign { name: "t".into(), columns: vec![col("c1", "id"), col("c3", "email"), col("c2", "phone")], ..Default::default() };
        let mut bak = TableDesign {
            name: "t".into(),
            columns: vec![col("c1", "id"), col("c2", "phone"), col("c4", "note"), col("c3", "email")],
            ..Default::default()
        };
        follow_current_order(&cur, &mut bak);
        assert_eq!(bak.columns.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(), ["id", "email", "phone", "note"]);
    }

    #[test]
    fn align_by_name() {
        use crate::design::model::{Column, PrimaryKey};
        let col = |id: &str, n: &str| Column { id: id.into(), name: n.into(), data_type: "int".into(), ..Default::default() };
        let cur = TableDesign { name: "t".into(), columns: vec![col("c1", "id"), col("c3", "b")], ..Default::default() };
        let mut bak = TableDesign {
            name: "t".into(),
            columns: vec![col("c1", "id"), col("c2", "a"), col("c3", "b")],
            primary_key: Some(PrimaryKey { name: None, columns: vec!["c3".into()], inline: false }),
            ..Default::default()
        };
        align(&cur, &mut bak);
        assert_eq!(bak.columns.iter().map(|c| c.id.as_str()).collect::<Vec<_>>(), ["c1", "rb1", "c3"]);
        assert_eq!(bak.primary_key.unwrap().columns, ["c3"]);
    }

    /// A restore lists 100 of the keys it didn't put back, those that are gone first, then those
    /// maybe written in part, then those not written (strings, say: their old values stay), each
    /// kind in the order they came. Keys that are gone, coming after 100 that were only not
    /// written, still make the list, in place of the last of those, and are counted on their own;
    /// so do keys maybe written in part.
    #[test]
    fn keys_gone_after_a_full_list_of_keys_not_written_are_listed_and_counted() {
        let oom = || "OOM command not allowed when used memory > 'maxmemory'.".to_owned();
        let names = |d: &TableDone| d.lost_keys.iter().map(|k| k.name.clone()).collect::<Vec<_>>();
        let named = |p: &str, r: std::ops::Range<usize>| r.map(|i| format!("{p}{i}")).collect::<Vec<_>>();
        let mut d = TableDone::default();
        for i in 0..150 {
            d.lose_key(format!("s{i}").as_bytes(), KeyLoss::NotWritten, oom());
        }
        for i in 0..5 {
            d.lose_key(format!("g{i}").as_bytes(), KeyLoss::Gone, oom());
        }
        for i in 0..3 {
            d.lose_key(format!("p{i}").as_bytes(), KeyLoss::Partly, oom());
        }
        for i in 150..152 {
            d.lose_key(format!("s{i}").as_bytes(), KeyLoss::NotWritten, oom());
        }
        assert_eq!(names(&d), [named("g", 0..5), named("p", 0..3), named("s", 0..92)].concat());
        assert!(d.lost_keys[..5].iter().all(|k| k.gone && !k.partly));
        assert!(d.lost_keys[5..8].iter().all(|k| k.partly && !k.gone));
        assert!(d.lost_keys[8..].iter().all(|k| !k.partly && !k.gone));
        assert_eq!((d.lost_key_count, d.gone_key_count), (160, 5));
        // More keys that are gone: after the others that are gone, in place of the keys not
        // written, then of those written in part, last ones first; once all listed are gone, the
        // rest are only counted, and so is a key written in part.
        for i in 0..100 {
            d.lose_key(format!("h{i}").as_bytes(), KeyLoss::Gone, oom());
        }
        d.lose_key(b"p9", KeyLoss::Partly, oom());
        assert_eq!(names(&d), [named("g", 0..5), named("h", 0..95)].concat());
        assert_eq!((d.lost_key_count, d.gone_key_count), (261, 105));
        let json = serde_json::to_value(&d).unwrap();
        assert_eq!((json["lostKeyCount"].as_u64(), json["goneKeyCount"].as_u64()), (Some(261), Some(105)));
        // None gone: not in the reply, as before.
        let mut d = TableDone::default();
        d.lose_key(b"s", KeyLoss::NotWritten, oom());
        assert!(serde_json::to_value(&d).unwrap().get("goneKeyCount").is_none());
    }

    /// A restore that fails because what its tables need is gone or changed says what, what to
    /// do first and that nothing was changed, keeping the server's words; the name is told when
    /// those words give it. Other errors, and these codes from other databases, are as they were.
    #[test]
    fn missing_objects_are_said() {
        use crate::i18n::{with_lang, Lang};
        let said = |kind: DbKind, code: &str, message: &str, detail: Option<&str>| {
            let mut e = DbError::query(message).with_code(code);
            e.detail = detail.map(str::to_owned);
            missing_first(kind, e, false, Then::Restore, || vec!["public.rv".to_owned()])
        };
        let opening_then = |kind: DbKind, code: &str, message: &str, detail: &str, then: Then| {
            let e = DbError::query(message).with_code(code).with_detail(detail);
            missing_first(kind, e, true, then, Vec::new)
        };
        let opening = |kind: DbKind, code: &str, message: &str, detail: &str| opening_then(kind, code, message, detail, Then::Restore);
        with_lang(Lang::Zh, || {
            let e = said(DbKind::Postgres, "3F000", "schema \"app\" does not exist", None);
            assert_eq!(e.message, "没有恢复，什么都没改：schema app 已经不在了。先建一个同名的空 schema，然后再恢复一次；备份还在。服务器说：schema \"app\" does not exist");
            assert_eq!((e.code.as_deref(), e.detail.as_deref()), (Some("BACKUP_MISSING_FIRST"), Some("schema \"app\" does not exist")));
            // Opening a database that isn't there: the connection's own words, the server's
            // kept as the detail.
            let e = opening(DbKind::Mysql, "1049 (42000)", "数据库不存在", "Unknown database 'shop'");
            assert_eq!(e.message, "没有恢复，什么都没改：库 shop 已经不在了。先建一个同名的空库，然后再恢复一次；备份还在。服务器说：Unknown database 'shop'");
            // The backup page's preview of it: its Restore button waits for a preview, so the
            // step after is the Try Again next to the error.
            let e = opening_then(DbKind::Mysql, "1049 (42000)", "数据库不存在", "Unknown database 'shop'", Then::TryAgain);
            assert_eq!(e.message, "读不出恢复预览：库 shop 已经不在了。先建一个同名的空库，然后点“再试一次”；什么都没改，备份还在。服务器说：Unknown database 'shop'");
            assert_eq!((e.code.as_deref(), e.detail.as_deref()), (Some("BACKUP_MISSING_FIRST"), Some("Unknown database 'shop'")));
            // A server speaking another language: no name, the same advice.
            let e = said(DbKind::Postgres, "42883", "函数 twice(integer) 不存在", None);
            assert!(e.message.starts_with("没有恢复，什么都没改：表用到的函数已经不在了。先把函数建回来"), "{}", e.message);
            // The server's DETAIL goes with its message.
            let e = said(DbKind::Postgres, "22P02", "malformed record literal: \"(3,4)\"", Some("Too many columns."));
            assert!(e.message.starts_with("没有恢复，什么都没改：列用到的类型在备份以后改了"), "{}", e.message);
            assert!(e.message.ends_with("服务器说：malformed record literal: \"(3,4)\" (Too many columns.)"), "{}", e.message);
            // A view's row type: the view comes back at the end of the restore.
            let e = said(DbKind::Postgres, "42704", "type \"rv\" does not exist", None);
            assert!(e.message.starts_with("没有恢复，什么都没改：有一列的类型是视图 rv 的行类型，这个视图要等恢复的最后才建回来。先不选用到它的那张表，把其余的表恢复了，然后再恢复一次"), "{}", e.message);
        });
        with_lang(Lang::En, || {
            let e = said(DbKind::Postgres, "42704", "type \"mood\" does not exist", None);
            assert_eq!(e.message, "Nothing was restored or changed: the type mood that a column uses no longer exists. First create the type again from its original definition (the backup doesn’t hold it; for an extension’s type, install the extension again), then restore again; the backup is still there. The server said: type \"mood\" does not exist");
            let e = opening(DbKind::Postgres, "3D000", "数据库不存在", "database \"shop\" does not exist");
            assert!(e.message.starts_with("Nothing was restored or changed: the database shop no longer exists. First create an empty database of the same name"), "{}", e.message);
            let e = opening_then(DbKind::Postgres, "3D000", "数据库不存在", "database \"shop\" does not exist", Then::TryAgain);
            assert_eq!(e.message, "The restore preview couldn’t be read: the database shop no longer exists. First create an empty database of the same name, then click Try Again; nothing was changed and the backup is still there. The server said: database \"shop\" does not exist");
            let e = said(DbKind::Postgres, "42809", "cannot add column to typed table", None);
            assert!(e.message.starts_with("Nothing was restored or changed: the table is built from a type"), "{}", e.message);
            let e = said(DbKind::Postgres, "42883", "function twice(integer) does not exist", None);
            assert!(e.message.starts_with("Nothing was restored or changed: the function twice(integer) that the table uses no longer exists."), "{}", e.message);
        });
        for (kind, code) in [(DbKind::Postgres, "23505"), (DbKind::Postgres, "42P01"), (DbKind::Mysql, "3F000"), (DbKind::Mysql, "1146 (42S02)"), (DbKind::Sqlite, "1049"), (DbKind::Postgres, "1049")] {
            let e = said(kind, code, "as it was", None);
            assert_eq!((e.code.as_deref(), e.message.as_str(), e.detail), (Some(code), "as it was", None));
        }
        // MySQL's 1049 after the connection is open (a view or trigger naming a database that
        // is gone): tables may have been swapped already, so it is as it was.
        let e = said(DbKind::Mysql, "1049 (42000)", "Unknown database 'gone'", None);
        assert_eq!((e.code.as_deref(), e.message.as_str()), (Some("1049 (42000)"), "Unknown database 'gone'"));
    }
}
