//! Outside changes (1.12.0): on connect, the structure and row counts are compared with what
//! was recorded last time, in the background, within a time limit. Changes made in DBCubby
//! itself are journaled and shown apart (never as outside changes). Everything kept here is
//! encrypted (`state/<connId>.<what>.dbcsta`); reports are structured (the UI words them).

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::capture::Tbl;
use super::model::Entry;
use super::Backups;
use crate::drivers::{DbKind, RelationalConnection};
use crate::error::DbResult;
use crate::transfer::dump::{get, query};
use crate::transfer::sqlgen::string_literal;

/// The whole check (reading the catalog, counting small tables) gives up after this.
pub const TIME_LIMIT: Duration = Duration::from_secs(5);
/// One statement of it, and waiting for a table somebody has locked (1.18.0): the server gives up
/// by itself, also when this app is gone. A table that is locked isn't counted this time.
const STATEMENT_LIMIT: Duration = Duration::from_secs(4);
const LOCK_LIMIT: Duration = Duration::from_millis(500);
/// Tables up to this many rows (by the statistics) are counted exactly.
const EXACT_UP_TO: u64 = 10_000;
/// At most this many tables are counted exactly in one check.
const EXACT_TABLES: usize = 200;
/// Tables / collections recorded per database.
const MAX_TABLES: usize = 5_000;
/// Reports kept in the log of outside changes, per connection.
const LOG_KEEP: usize = 200;
/// Journal entries of own changes kept, per connection.
const OWN_KEEP: usize = 2_000;
/// "Shrunk": lost more than half, and at least this many rows.
const SHRINK_MIN: u64 = 100;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TableState {
    #[serde(default)]
    pub schema: Option<String>,
    pub name: String,
    /// Column name and type, in order (empty for collections and Redis databases).
    #[serde(default)]
    pub columns: Vec<(String, String)>,
    #[serde(default)]
    pub indexes: Vec<String>,
    /// `None`: unknown (no statistics).
    #[serde(default)]
    pub rows: Option<u64>,
    #[serde(default)]
    pub exact: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Baseline {
    #[serde(default)]
    pub format: u32,
    pub at_ms: i64,
    #[serde(default)]
    pub database: String,
    #[serde(default)]
    pub tables: Vec<TableState>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "what", rename_all = "camelCase")]
pub enum What {
    TableGone,
    TableNew,
    ColumnGone { column: String },
    ColumnNew { column: String },
    TypeChanged { column: String, from: String, to: String },
    IndexGone { index: String },
    /// From `from` rows to none.
    Emptied { from: u64 },
    Shrunk { from: u64, to: u64 },
    #[serde(other)]
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Change {
    #[serde(default)]
    pub schema: Option<String>,
    pub table: String,
    #[serde(flatten)]
    pub what: What,
    /// A count from statistics ("about").
    #[serde(default)]
    pub approx: bool,
    /// Made in DBCubby (shown apart, folded).
    #[serde(default)]
    pub own: bool,
    /// The latest backup with this table's rows ("Restore from snapshot").
    #[serde(default)]
    pub backup: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Report {
    pub conn_id: String,
    #[serde(default)]
    pub database: String,
    /// The baseline's time: "since …".
    pub since_ms: i64,
    pub found_ms: i64,
    pub changes: Vec<Change>,
    /// Times DBCubby ran statements whose tables can't be told in this span (the changes
    /// are still listed as outside ones; this only says so).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unknown_own: Vec<i64>,
}

impl Report {
    /// Anything not made in DBCubby.
    pub fn outside(&self) -> bool {
        self.changes.iter().any(|c| !c.own)
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct OwnMark {
    #[serde(default)]
    db: String,
    /// Lower-case table / collection name, `*` for "all of them" (a whole database
    /// dropped / flushed), `?` with `unknown`.
    table: String,
    at: i64,
    /// A statement whose tables can't be told: doesn't make any change "own".
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    unknown: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct OwnFile {
    #[serde(default)]
    marks: Vec<OwnMark>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct LogFile {
    #[serde(default)]
    reports: Vec<Report>,
}

/// The checks running now: connection → (database, stop flag). Disconnecting stops them, and a
/// new check of the same database takes the place of the one before.
#[derive(Default)]
pub struct Running(Mutex<HashMap<String, Vec<Watched>>>);

/// A running check: its database, and the flag that stops it.
type Watched = (String, Arc<AtomicBool>);

impl Running {
    /// `conn_id` empty: none.
    pub fn start(&self, conn_id: &str, database: &str) -> Arc<AtomicBool> {
        let flag = Arc::new(AtomicBool::new(false));
        let mut map = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let list = map.entry(conn_id.to_owned()).or_default();
        list.retain(|(d, f)| {
            if d == database {
                f.store(true, Ordering::Relaxed);
            }
            d != database
        });
        list.push((database.to_owned(), flag.clone()));
        flag
    }

    pub fn end(&self, conn_id: &str, flag: &Arc<AtomicBool>) {
        let mut map = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(list) = map.get_mut(conn_id) {
            list.retain(|(_, f)| !Arc::ptr_eq(f, flag));
            if list.is_empty() {
                map.remove(conn_id);
            }
        }
    }

    /// Stops every check of a connection (it is being disconnected).
    pub fn stop(&self, conn_id: &str) {
        for (_, f) in self.0.lock().unwrap_or_else(|e| e.into_inner()).get(conn_id).into_iter().flatten() {
            f.store(true, Ordering::Relaxed);
        }
    }
}

fn base_key(database: &str) -> String {
    let h = Sha256::digest(database.as_bytes());
    let hex: String = h.iter().take(8).map(|b| format!("{b:02x}")).collect();
    format!("base-{hex}")
}

fn decode<T: for<'de> Deserialize<'de> + Default>(b: Option<Vec<u8>>) -> T {
    b.and_then(|b| crate::backup::format::parse_json(&b).ok()).unwrap_or_default()
}

// ---------------------------------------------------------------------------------------
// Own changes
// ---------------------------------------------------------------------------------------

/// Own-change marks waiting to be written, and whether a writer is on its way.
#[derive(Default)]
pub struct OwnQueue {
    items: Vec<(String, Vec<OwnMark>)>,
    flushing: bool,
}

fn marks_for(database: Option<&str>, tables: Option<&[String]>, at: i64) -> Vec<OwnMark> {
    let db = database.unwrap_or_default().to_owned();
    match tables {
        Some(list) if !list.is_empty() => list.iter().map(|t| OwnMark { db: db.clone(), table: t.to_lowercase(), at, unknown: false }).collect(),
        _ => vec![OwnMark { db, table: "*".into(), at, unknown: false }],
    }
}

/// Adds marks to the journal of one connection. Takes the drift lock.
fn add_own(b: &Backups, conn_id: &str, marks: Vec<OwnMark>) {
    let _g = b.drift_lock();
    add_own_locked(b, conn_id, marks);
}

fn add_own_locked(b: &Backups, conn_id: &str, marks: Vec<OwnMark>) {
    let mut f: OwnFile = decode(b.store.read_state(conn_id, "own").ok().flatten());
    f.marks.extend(marks);
    let excess = f.marks.len().saturating_sub(OWN_KEEP);
    if excess > 0 {
        f.marks.drain(..excess);
    }
    if let Ok(bytes) = serde_json::to_vec(&f) {
        let _ = b.store.write_state(conn_id, "own", &bytes);
    }
}

fn own_queue(b: &Backups) -> std::sync::MutexGuard<'_, OwnQueue> {
    b.own_queue.lock().unwrap_or_else(|e| e.into_inner())
}

/// Takes the waiting marks, grouped by connection.
fn take_queued(b: &Backups) -> BTreeMap<String, Vec<OwnMark>> {
    let mut by_conn: BTreeMap<String, Vec<OwnMark>> = BTreeMap::new();
    for (c, m) in std::mem::take(&mut own_queue(b).items) {
        by_conn.entry(c).or_default().extend(m);
    }
    by_conn
}

/// Records that DBCubby is about to change these tables (`None`: can't tell which).
pub fn note_own(b: &Backups, conn_id: &str, database: Option<&str>, tables: Option<&[String]>, at: i64) {
    add_own(b, conn_id, marks_for(database, tables, at));
}

/// `note_own` off the async thread; failures only weaken the "made in DBCubby" grouping.
/// Marks are queued and written by one blocking task at a time, one write per connection
/// per batch (a script of hundreds of statements doesn't queue hundreds of writes).
pub fn note_own_bg(b: &std::sync::Arc<Backups>, conn_id: &str, database: Option<&str>, tables: Option<Vec<String>>) {
    queue_own(b, conn_id, marks_for(database, tables.as_deref(), crate::store::history::now_ms()));
}

/// Records that DBCubby ran a statement whose tables can't be told (shown with outside
/// changes found later, not hiding them).
pub fn note_unknown_bg(b: &std::sync::Arc<Backups>, conn_id: &str, database: Option<&str>) {
    let db = database.unwrap_or_default().to_owned();
    queue_own(b, conn_id, vec![OwnMark { db, table: "?".into(), at: crate::store::history::now_ms(), unknown: true }]);
}

fn queue_own(b: &std::sync::Arc<Backups>, conn_id: &str, marks: Vec<OwnMark>) {
    let start = {
        let mut q = own_queue(b);
        q.items.push((conn_id.to_owned(), marks));
        !std::mem::replace(&mut q.flushing, true)
    };
    if start {
        let b = b.clone();
        crate::i18n::spawn_blocking(move || loop {
            let batch = take_queued(&b);
            if batch.is_empty() {
                let mut q = own_queue(&b);
                if q.items.is_empty() {
                    q.flushing = false;
                    return;
                }
                continue;
            }
            for (c, m) in batch {
                add_own(&b, &c, m);
            }
        });
    }
}

fn is_own(marks: &[OwnMark], db: &str, table: &str, since: i64) -> bool {
    let t = table.to_lowercase();
    marks
        .iter()
        .any(|m| !m.unknown && m.at >= since && (m.db.is_empty() || db.is_empty() || m.db == db) && (m.table == "*" || m.table == t))
}

// ---------------------------------------------------------------------------------------
// Comparing
// ---------------------------------------------------------------------------------------

fn key_of(t: &TableState) -> (Option<String>, String) {
    (t.schema.clone(), t.name.clone())
}

/// What changed between two recordings. Pure; `own` and `backup` are filled in later.
pub fn compare(old: &Baseline, new: &Baseline) -> Vec<Change> {
    let before: BTreeMap<_, _> = old.tables.iter().map(|t| (key_of(t), t)).collect();
    let after: BTreeMap<_, _> = new.tables.iter().map(|t| (key_of(t), t)).collect();
    let mut out = Vec::new();
    let mk = |t: &TableState, what: What, approx: bool| Change {
        schema: t.schema.clone(),
        table: t.name.clone(),
        what,
        approx,
        own: false,
        backup: None,
    };
    for (k, o) in &before {
        let Some(n) = after.get(k) else {
            out.push(mk(o, What::TableGone, false));
            continue;
        };
        let new_cols: HashMap<&str, &str> = n.columns.iter().map(|(a, b)| (a.as_str(), b.as_str())).collect();
        let old_cols: HashMap<&str, &str> = o.columns.iter().map(|(a, b)| (a.as_str(), b.as_str())).collect();
        for (c, ty) in &o.columns {
            match new_cols.get(c.as_str()) {
                None => out.push(mk(o, What::ColumnGone { column: c.clone() }, false)),
                Some(nt) if !nt.eq_ignore_ascii_case(ty) => out.push(mk(
                    o,
                    What::TypeChanged { column: c.clone(), from: ty.clone(), to: (*nt).to_owned() },
                    false,
                )),
                _ => {}
            }
        }
        for (c, _) in &n.columns {
            if !old_cols.contains_key(c.as_str()) {
                out.push(mk(o, What::ColumnNew { column: c.clone() }, false));
            }
        }
        for i in &o.indexes {
            if !n.indexes.contains(i) {
                out.push(mk(o, What::IndexGone { index: i.clone() }, false));
            }
        }
        if let (Some(a), Some(b)) = (o.rows, n.rows) {
            let approx = !(o.exact && n.exact);
            if a > 0 && b == 0 {
                out.push(mk(o, What::Emptied { from: a }, approx));
            } else if a > b && a - b >= SHRINK_MIN && b.saturating_mul(2) < a {
                out.push(mk(o, What::Shrunk { from: a, to: b }, approx));
            }
        }
    }
    for (k, n) in &after {
        if !before.contains_key(k) {
            out.push(mk(n, What::TableNew, false));
        }
    }
    out
}

/// The latest backup holding this table's rows (whole, not just some rows), made no later
/// than `found_ms` (when the change was found: a later backup may hold the changed table).
fn backup_for(entries: &[Entry], database: &str, schema: Option<&str>, name: &str, found_ms: i64) -> Option<String> {
    entries
        .iter()
        .filter(|e| e.damaged.is_none() && e.created_ms <= found_ms)
        .filter(|e| database.is_empty() || e.database.as_deref().is_none_or(|d| d.is_empty() || d == database))
        .filter(|e| e.tables.iter().any(|t| t.name == name && (schema.is_none() || t.schema.as_deref() == schema) && !t.structure_only && !t.partial))
        .max_by_key(|e| e.created_ms)
        .map(|e| e.id.clone())
}

/// Fills in "made in DBCubby" and the backup to restore from.
fn annotate(changes: &mut [Change], marks: &[OwnMark], entries: &[Entry], database: &str, since: i64, found_ms: i64) {
    for c in changes {
        c.own = is_own(marks, database, &c.table, since);
        c.backup = backup_for(entries, database, c.schema.as_deref(), &c.table, found_ms);
    }
}

/// A table that couldn't be counted this time (locked, too slow) keeps the count known before:
/// what happened to it is found when it can be counted again.
fn keep_known_rows(old: &Baseline, now: &mut Baseline) {
    let before: HashMap<_, _> = old.tables.iter().map(|t| (key_of(t), t)).collect();
    for t in now.tables.iter_mut().filter(|t| t.rows.is_none()) {
        if let Some(o) = before.get(&key_of(t)) {
            t.rows = o.rows;
            t.exact = o.exact;
        }
    }
}

/// Compares `now` with the last recording, records `now` as the next baseline, logs outside
/// changes. `None`: nothing recorded before (first connect) or nothing changed.
pub fn check(b: &Backups, conn_id: &str, mut now: Baseline) -> DbResult<Option<Report>> {
    let _g = b.drift_lock();
    // Marks still queued count too (a change made just before this check).
    for (c, m) in take_queued(b) {
        add_own_locked(b, &c, m);
    }
    let key = base_key(&now.database);
    let old: Option<Baseline> = b
        .store
        .read_state(conn_id, &key)
        .ok()
        .flatten()
        .and_then(|bytes| crate::backup::format::parse_json(&bytes).ok());
    let changes = old.as_ref().map(|o| compare(o, &now));
    if let Some(o) = &old {
        keep_known_rows(o, &mut now);
    }
    let bytes = serde_json::to_vec(&now).map_err(|e| crate::error::DbError::internal(e.to_string()))?;
    b.store.write_state(conn_id, &key, &bytes)?;
    let (Some(old), Some(mut changes)) = (old, changes) else { return Ok(None) };
    if changes.is_empty() {
        return Ok(None);
    }
    let own: OwnFile = decode(b.store.read_state(conn_id, "own").ok().flatten());
    let entries = b.store.list(conn_id).unwrap_or_default();
    annotate(&mut changes, &own.marks, &entries, &now.database, old.at_ms, now.at_ms);
    let unknown_own = own
        .marks
        .iter()
        .filter(|m| m.unknown && m.at >= old.at_ms && m.at <= now.at_ms && (m.db.is_empty() || now.database.is_empty() || m.db == now.database))
        .map(|m| m.at)
        .collect();
    let report = Report { conn_id: conn_id.to_owned(), database: now.database.clone(), since_ms: old.at_ms, found_ms: now.at_ms, changes, unknown_own };
    if report.outside() {
        let mut log: LogFile = decode(b.store.read_state(conn_id, "log").ok().flatten());
        log.reports.push(report.clone());
        let excess = log.reports.len().saturating_sub(LOG_KEEP);
        if excess > 0 {
            log.reports.drain(..excess);
        }
        if let Ok(bytes) = serde_json::to_vec(&log) {
            let _ = b.store.write_state(conn_id, "log", &bytes);
        }
    }
    Ok(Some(report))
}

/// The log of outside changes found before, newest first, with backups looked up again.
pub fn log(b: &Backups, conn_id: &str) -> Vec<Report> {
    let _g = b.drift_lock();
    let log: LogFile = decode(b.store.read_state(conn_id, "log").ok().flatten());
    let entries = b.store.list(conn_id).unwrap_or_default();
    let mut out = log.reports;
    for r in &mut out {
        for c in &mut r.changes {
            c.backup = backup_for(&entries, &r.database, c.schema.as_deref(), &c.table, r.found_ms);
        }
    }
    out.reverse();
    out
}

// ---------------------------------------------------------------------------------------
// Reading the current state
// ---------------------------------------------------------------------------------------

fn table_of(map: &mut BTreeMap<(Option<String>, String), TableState>, schema: Option<String>, name: String) -> Option<&mut TableState> {
    if map.len() >= MAX_TABLES && !map.contains_key(&(schema.clone(), name.clone())) {
        return None;
    }
    Some(map.entry((schema.clone(), name.clone())).or_insert(TableState {
        schema,
        name,
        columns: Vec::new(),
        indexes: Vec::new(),
        rows: None,
        exact: false,
    }))
}

/// The check's statements, each under [`STATEMENT_LIMIT`] and [`LOCK_LIMIT`] on the server.
/// PostgreSQL: in a read-only transaction with `SET LOCAL` (nothing stays on a pooled server
/// connection); after an error the next statement starts another. MySQL and MariaDB: settings of
/// this connection, which is the check's own.
struct Reader<'a> {
    conn: &'a dyn RelationalConnection,
    kind: DbKind,
    ready: AtomicBool,
}

impl<'a> Reader<'a> {
    fn new(conn: &'a dyn RelationalConnection, kind: DbKind) -> Self {
        Reader { conn, kind, ready: AtomicBool::new(false) }
    }

    async fn begin(&self) -> DbResult<()> {
        if !self.ready.swap(true, Ordering::Relaxed) {
            match self.kind {
                DbKind::Postgres => {
                    let begin = format!(
                        "BEGIN READ ONLY;\nSET LOCAL statement_timeout = {};\nSET LOCAL lock_timeout = {}",
                        STATEMENT_LIMIT.as_millis(),
                        LOCK_LIMIT.as_millis()
                    );
                    self.conn.execute(&begin, 0).await?;
                }
                DbKind::Mysql => {
                    // MySQL and MariaDB each know one of the first two (whole seconds for a lock).
                    for s in [
                        format!("SET SESSION max_execution_time = {}", STATEMENT_LIMIT.as_millis()),
                        format!("SET SESSION max_statement_time = {}", STATEMENT_LIMIT.as_secs()),
                        "SET SESSION lock_wait_timeout = 1".to_owned(),
                    ] {
                        let _ = self.conn.execute(&s, 0).await;
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }

    /// Several statements, one after the other whatever becomes of one: no rows for those that
    /// failed. MySQL and MariaDB: in one message, which ends at a table that is locked, and the rest
    /// in the next. So each locked table is waited for once (asking for them together first and
    /// then one by one would wait for the first of them twice).
    async fn each(&self, sqls: &[String]) -> DbResult<Vec<Vec<Option<String>>>> {
        let mut rows = Vec::new();
        if self.kind != DbKind::Mysql {
            for one in sqls {
                rows.extend(self.query(one).await.unwrap_or_default());
            }
            return Ok(rows);
        }
        self.begin().await?;
        let mut rest = sqls;
        while !rest.is_empty() {
            let got = self.conn.text_rows_many(rest).await;
            rest = rest.get(got.len().max(1)..).unwrap_or_default();
            rows.extend(got.into_iter().flatten().flatten());
        }
        Ok(rows)
    }

    async fn query(&self, sql: &str) -> DbResult<Vec<Vec<Option<String>>>> {
        self.begin().await?;
        let r = query(self.conn, sql).await;
        if r.is_err() && self.kind == DbKind::Postgres {
            let _ = self.conn.execute("ROLLBACK", 0).await;
            self.ready.store(false, Ordering::Relaxed);
        }
        r
    }

    async fn end(&self) {
        if self.kind == DbKind::Postgres && self.ready.load(Ordering::Relaxed) {
            let _ = self.conn.execute("ROLLBACK", 0).await;
        }
    }
}

/// Counts small tables exactly, in one statement. Those it couldn't count (locked, gone, too
/// slow) have no count afterwards: an estimate next to an exact one would look like a change.
async fn exact_counts(conn: &Reader<'_>, kind: DbKind, database: &str, map: &mut BTreeMap<(Option<String>, String), TableState>, all: bool) {
    let small: Vec<(Option<String>, String)> = map
        .values()
        .filter(|t| all || t.rows.is_some_and(|r| r <= EXACT_UP_TO))
        .take(EXACT_TABLES)
        .map(key_of)
        .collect();
    for chunk in small.chunks(50) {
        let sql: Vec<String> = chunk
            .iter()
            .enumerate()
            .map(|(i, (schema, name))| {
                let t = Tbl { database: database.to_owned(), schema: schema.clone(), name: name.clone() };
                format!("SELECT {i}, count(*) FROM {}", t.qualified(kind))
            })
            .collect();
        // One table gone since the catalog was read (or unreadable, or locked) fails a statement
        // over all of them: count the rest one by one rather than fall back to the statistics.
        let rows = match kind {
            DbKind::Mysql => conn.each(&sql).await.unwrap_or_default(),
            _ => match conn.query(&sql.join(" UNION ALL ")).await {
                Ok(rows) => rows,
                Err(_) => conn.each(&sql).await.unwrap_or_default(),
            },
        };
        for k in chunk {
            if let Some(t) = map.get_mut(k) {
                t.rows = None;
            }
        }
        for r in rows {
            let (Ok(i), Ok(n)) = (get(&r, 0).parse::<usize>(), get(&r, 1).parse::<u64>()) else { continue };
            if let Some(k) = chunk.get(i) {
                if let Some(t) = map.get_mut(k) {
                    t.rows = Some(n);
                    t.exact = true;
                }
            }
        }
    }
}

/// The structure and counts of a SQL database (PostgreSQL: every user schema).
pub async fn read_sql(conn: &dyn RelationalConnection, kind: DbKind, database: &str) -> DbResult<Vec<TableState>> {
    let reader = Reader::new(conn, kind);
    let r = read_sql_with(&reader, kind, database).await;
    reader.end().await;
    r
}

async fn read_sql_with(conn: &Reader<'_>, kind: DbKind, database: &str) -> DbResult<Vec<TableState>> {
    let mut map: BTreeMap<(Option<String>, String), TableState> = BTreeMap::new();
    let lit = |s: &str| string_literal(kind, s);
    match kind {
        DbKind::Postgres => {
            let user = "n.nspname NOT IN ('pg_catalog', 'information_schema') AND n.nspname NOT LIKE 'pg\\_%'";
            let cols = conn.query(
                &format!(
                    "SELECT n.nspname, c.relname, a.attname, format_type(a.atttypid, a.atttypmod) \
                     FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
                     LEFT JOIN pg_attribute a ON a.attrelid = c.oid AND a.attnum > 0 AND NOT a.attisdropped \
                     WHERE c.relkind IN ('r', 'p') AND NOT c.relispartition AND {user} ORDER BY 1, 2, a.attnum"
                ),
            )
            .await?;
            for r in cols {
                if let Some(t) = table_of(&mut map, Some(get(&r, 0)), get(&r, 1)) {
                    if r.get(2).is_some_and(|v| v.is_some()) {
                        t.columns.push((get(&r, 2), get(&r, 3)));
                    }
                }
            }
            let idx = conn.query(
                &format!(
                    "SELECT n.nspname, t.relname, i.relname FROM pg_index x JOIN pg_class i ON i.oid = x.indexrelid \
                     JOIN pg_class t ON t.oid = x.indrelid JOIN pg_namespace n ON n.oid = t.relnamespace WHERE {user} ORDER BY 3"
                ),
            )
            .await?;
            for r in idx {
                if let Some(t) = map.get_mut(&(Some(get(&r, 0)), get(&r, 1))) {
                    t.indexes.push(get(&r, 2));
                }
            }
            let counts = conn.query(
                &format!(
                    "SELECT n.nspname, c.relname, c.reltuples::bigint, coalesce(s.n_live_tup, -1) \
                     FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace LEFT JOIN pg_stat_user_tables s ON s.relid = c.oid \
                     WHERE c.relkind IN ('r', 'p') AND NOT c.relispartition AND {user}"
                ),
            )
            .await?;
            for r in counts {
                if let Some(t) = map.get_mut(&(Some(get(&r, 0)), get(&r, 1))) {
                    let rel: i64 = get(&r, 2).parse().unwrap_or(-1);
                    let live: i64 = get(&r, 3).parse().unwrap_or(-1);
                    let est = if live >= 0 { live } else { rel };
                    t.rows = u64::try_from(est).ok();
                }
            }
            // Never analysed and no statistics: count it if it turns out small.
            for t in map.values_mut() {
                if t.rows.is_none() {
                    t.rows = Some(0);
                }
            }
        }
        DbKind::Mysql => {
            let cols = conn.query(
                &format!(
                    "SELECT c.TABLE_NAME, c.COLUMN_NAME, c.COLUMN_TYPE FROM information_schema.COLUMNS c \
                     JOIN information_schema.TABLES t ON t.TABLE_SCHEMA = c.TABLE_SCHEMA AND t.TABLE_NAME = c.TABLE_NAME \
                     WHERE c.TABLE_SCHEMA = {} AND t.TABLE_TYPE = 'BASE TABLE' ORDER BY c.TABLE_NAME, c.ORDINAL_POSITION",
                    lit(database)
                ),
            )
            .await?;
            for r in cols {
                if let Some(t) = table_of(&mut map, None, get(&r, 0)) {
                    t.columns.push((get(&r, 1), get(&r, 2)));
                }
            }
            let idx = conn.query(
                &format!(
                    "SELECT DISTINCT TABLE_NAME, INDEX_NAME FROM information_schema.STATISTICS WHERE TABLE_SCHEMA = {} ORDER BY 2",
                    lit(database)
                ),
            )
            .await?;
            for r in idx {
                if let Some(t) = map.get_mut(&(None, get(&r, 0))) {
                    t.indexes.push(get(&r, 1));
                }
            }
            let counts = conn.query(
                &format!(
                    "SELECT TABLE_NAME, TABLE_ROWS FROM information_schema.TABLES WHERE TABLE_SCHEMA = {} AND TABLE_TYPE = 'BASE TABLE'",
                    lit(database)
                ),
            )
            .await?;
            for r in counts {
                if let Some(t) = map.get_mut(&(None, get(&r, 0))) {
                    t.rows = Some(get(&r, 1).parse().unwrap_or(0));
                }
            }
        }
        DbKind::Sqlite => {
            let db = if database.is_empty() { "main" } else { database };
            let q = crate::transfer::sqlgen::quote(kind, db);
            let cols = conn.query(
                &format!(
                    "SELECT m.name, p.name, p.type FROM {q}.sqlite_master m JOIN pragma_table_info(m.name, {}) p \
                     WHERE m.type = 'table' AND m.name NOT LIKE 'sqlite\\_%' ESCAPE '\\' ORDER BY m.name, p.cid",
                    lit(db)
                ),
            )
            .await?;
            for r in cols {
                if let Some(t) = table_of(&mut map, None, get(&r, 0)) {
                    t.columns.push((get(&r, 1), get(&r, 2)));
                }
            }
            let idx = conn.query(
                &format!(
                    "SELECT tbl_name, name FROM {q}.sqlite_master WHERE type = 'index' AND name NOT LIKE 'sqlite\\_%' ESCAPE '\\' ORDER BY name"
                ),
            )
            .await?;
            for r in idx {
                if let Some(t) = map.get_mut(&(None, get(&r, 0))) {
                    t.indexes.push(get(&r, 1));
                }
            }
        }
        _ => {}
    }
    // SQLite is a local file: every table is counted (up to the limit); others only small ones.
    exact_counts(conn, kind, database, &mut map, kind == DbKind::Sqlite).await;
    for t in map.values_mut() {
        if kind == DbKind::Sqlite && !t.exact {
            t.rows = None;
        }
    }
    Ok(map.into_values().collect())
}

/// MongoDB: collections, their indexes and estimated counts.
pub async fn read_mongo(client: &mongodb::Client, database: &str) -> DbResult<Vec<TableState>> {
    let db = client.database(database);
    let names = db.list_collection_names().await.map_err(crate::drivers::mongodb::map_err)?;
    let mut out = Vec::new();
    for name in names.into_iter().filter(|n| !n.starts_with("system.")).take(MAX_TABLES) {
        let coll = db.collection::<mongodb::bson::Document>(&name);
        // Counting gives up on a collection somebody holds; the whole check has its own limit.
        let indexes = coll.list_index_names().await.unwrap_or_default();
        let rows = coll.estimated_document_count().max_time(LOCK_LIMIT).await.ok();
        out.push(TableState { schema: Some(database.to_owned()), name, columns: Vec::new(), indexes, rows, exact: false });
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(out)
}

/// Redis: key counts per database (`db0`, `db1`, …).
pub fn redis_tables(dbs: &[crate::drivers::keyvalue::KvDatabase]) -> Vec<TableState> {
    dbs.iter()
        .map(|d| TableState {
            schema: None,
            name: format!("db{}", d.index),
            columns: Vec::new(),
            indexes: Vec::new(),
            rows: Some(d.keys),
            exact: true,
        })
        .collect()
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    #[tokio::test(flavor = "multi_thread")]
    async fn own_marks_queued_and_written_together() {
        let dir = std::env::temp_dir().join(format!("n112_own_{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let b = std::sync::Arc::new(Backups::new(&dir, crate::store::secrets::Secrets::dev_file(dir.join("passwords.json"))));
        for i in 0..300 {
            note_own_bg(&b, "c1", Some("db"), Some(vec![format!("t{i}")]));
        }
        note_own_bg(&b, "c2", None, None);
        for _ in 0..200 {
            if !own_queue(&b).flushing {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let own = |c: &str| decode::<OwnFile>(b.store.read_state(c, "own").ok().flatten()).marks;
        assert_eq!(own("c1").len(), 300);
        assert_eq!(own("c2").iter().map(|m| m.table.as_str()).collect::<Vec<_>>(), ["*"]);
        // A mark still queued is seen by the next check.
        own_queue(&b).items.push(("c3".into(), marks_for(None, None, 1)));
        let base = |at_ms| Baseline { format: 1, at_ms, database: String::new(), tables: Vec::new() };
        check(&b, "c3", base(0)).unwrap();
        assert_eq!(own("c3").len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn counts_kept_when_one_table_vanished() {
        let conn = crate::drivers::sqlite::SqliteConnection::open_memory().await.unwrap();
        query(&conn, "CREATE TABLE a (x INTEGER)").await.unwrap();
        query(&conn, "INSERT INTO a VALUES (1), (2), (3)").await.unwrap();
        let st = |name: &str| TableState { schema: None, name: name.into(), columns: Vec::new(), indexes: Vec::new(), rows: Some(1), exact: false };
        // `gone` was in the catalog but dropped before the count: the UNION fails as a whole.
        let mut map: BTreeMap<_, _> = [st("a"), st("gone")].into_iter().map(|t| (key_of(&t), t)).collect();
        exact_counts(&Reader::new(&conn, DbKind::Sqlite), DbKind::Sqlite, "main", &mut map, false).await;
        let a = &map[&(None, "a".to_owned())];
        assert_eq!((a.rows, a.exact), (Some(3), true));
        // No count at all: an estimate kept next to exact ones would read as "emptied" or "shrunk".
        let gone = &map[&(None, "gone".to_owned())];
        assert_eq!((gone.rows, gone.exact), (None, false));
    }

    /// 1.18.0: a table that was locked during the check is not a change, and the count known
    /// before stays to compare the next one with.
    #[test]
    fn a_table_not_counted_keeps_its_last_count() {
        let base = |rows| Baseline { format: 1, at_ms: 0, database: String::new(), tables: vec![TableState { rows, exact: rows.is_some(), ..t("a", &[], 0, true) }] };
        let mut locked = base(None);
        assert!(compare(&base(Some(300)), &locked).is_empty());
        keep_known_rows(&base(Some(300)), &mut locked);
        assert_eq!(compare(&locked, &base(Some(0))).into_iter().map(|c| (c.what, c.approx)).collect::<Vec<_>>(), [(What::Emptied { from: 300 }, false)]);
    }

    #[test]
    fn a_newer_check_or_a_disconnect_stops_the_one_running() {
        let r = Running::default();
        let (a, other_db) = (r.start("c", "x"), r.start("c", "y"));
        let b = r.start("c", "x");
        let seen = |f: &Arc<AtomicBool>| f.load(Ordering::Relaxed);
        assert_eq!((seen(&a), seen(&b), seen(&other_db)), (true, false, false));
        r.end("c", &b);
        r.stop("c");
        assert_eq!((seen(&b), seen(&other_db)), (false, true), "a finished one is left alone");
        r.end("c", &other_db);
        assert!(r.0.lock().unwrap().is_empty());
    }

    fn t(name: &str, cols: &[(&str, &str)], rows: u64, exact: bool) -> TableState {
        TableState {
            schema: Some("public".into()),
            name: name.into(),
            columns: cols.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect(),
            indexes: vec![format!("{name}_pkey")],
            rows: Some(rows),
            exact,
        }
    }

    #[test]
    fn what_counts_as_a_change() {
        let old = Baseline {
            format: 1,
            at_ms: 1,
            database: "d".into(),
            tables: vec![
                t("users", &[("id", "integer"), ("phone", "text"), ("age", "integer")], 10, true),
                t("orders", &[("id", "integer")], 1203, true),
                t("logs", &[("id", "integer")], 5000, false),
                t("big", &[("id", "integer")], 1000, false),
                t("gone", &[("id", "integer")], 3, true),
            ],
        };
        let mut new = old.clone();
        new.at_ms = 2;
        new.tables[0].columns.retain(|c| c.0 != "phone");
        new.tables[0].columns[1].1 = "bigint".into();
        new.tables[0].columns.push(("email".into(), "text".into()));
        new.tables[0].rows = Some(30); // more rows: not reported
        new.tables[1].rows = Some(0);
        new.tables[2].rows = Some(1000); // lost more than half, ≥ 100
        new.tables[3].rows = Some(600); // lost less than half
        new.tables[3].indexes.clear();
        new.tables.remove(4);
        new.tables.push(t("fresh", &[("id", "integer")], 0, true));
        let c = compare(&old, &new);
        let whats: Vec<(&str, &What, bool)> = c.iter().map(|c| (c.table.as_str(), &c.what, c.approx)).collect();
        assert!(whats.contains(&("users", &What::ColumnGone { column: "phone".into() }, false)));
        assert!(whats.contains(&("users", &What::TypeChanged { column: "age".into(), from: "integer".into(), to: "bigint".into() }, false)));
        assert!(whats.contains(&("users", &What::ColumnNew { column: "email".into() }, false)));
        assert!(whats.contains(&("orders", &What::Emptied { from: 1203 }, false)));
        assert!(whats.contains(&("logs", &What::Shrunk { from: 5000, to: 1000 }, true)));
        assert!(whats.contains(&("big", &What::IndexGone { index: "big_pkey".into() }, false)));
        assert!(whats.contains(&("gone", &What::TableGone, false)));
        assert!(whats.contains(&("fresh", &What::TableNew, false)));
        assert_eq!(c.len(), 8, "{whats:?}");
        // Same state: nothing.
        assert!(compare(&new, &new).is_empty());
    }

    #[test]
    fn own_marks_and_json_shape() {
        let marks = vec![
            OwnMark { db: "d".into(), table: "orders".into(), at: 10, unknown: false },
            OwnMark { db: "other".into(), table: "*".into(), at: 10, unknown: false },
        ];
        assert!(is_own(&marks, "d", "Orders", 5));
        assert!(!is_own(&marks, "d", "orders", 11), "before the baseline");
        assert!(!is_own(&marks, "d", "users", 5));
        assert!(is_own(&marks, "other", "users", 5));
        let c = Change { schema: None, table: "orders".into(), what: What::Emptied { from: 3 }, approx: false, own: false, backup: None };
        let j = serde_json::to_value(&c).unwrap();
        assert_eq!(j["what"], "emptied");
        assert_eq!(j["from"], 3);
        let back: Change = serde_json::from_value(j).unwrap();
        assert_eq!(back, c);
        // A later version's kind of change reads as Other.
        let later: Change = serde_json::from_value(serde_json::json!({"table": "t", "what": "renamedTo", "to": "u"})).unwrap();
        assert_eq!(later.what, What::Other);
    }
}
