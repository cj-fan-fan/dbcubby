//! Find a value in a whole database (1.17.0). See docs/find.md.
//!
//! Read-only is the database's doing, as in the health check: PostgreSQL and MySQL tables are
//! read in `READ ONLY` transactions on a connection of the job's own, SQLite files are opened
//! read-only, MongoDB is only asked `find` / `countDocuments` (with `maxTimeMS`), Redis only
//! `SCAN`, `TYPE` and the key viewer's paged reads. Each table has a time limit; Stop cancels
//! the statement on the server, then closes the connection.
//!
//! The value is only in memory: bound as a parameter, never in history, a file or a log;
//! errors keep their code only (a server message can quote it).

#![deny(clippy::indexing_slicing, clippy::string_slice, clippy::unwrap_used, clippy::expect_used)]

pub mod guard;
pub mod mongo;
pub mod redis;
pub mod relational;
pub mod sql;
pub mod sqlite;

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::drivers::keyvalue::KvBytes;
use crate::drivers::DbKind;
use crate::error::{DbError, DbResult, ErrorKind};
use crate::state::AppState;

/// Each table (PostgreSQL / MySQL statement limit, SQLite interrupt, MongoDB `maxTimeMS`).
pub const TABLE_TIMEOUT: Duration = Duration::from_secs(15);
/// Waiting for a lock someone holds (PostgreSQL `lock_timeout`, MySQL `lock_wait_timeout`).
pub const LOCK_TIMEOUT: Duration = Duration::from_secs(3);
/// Connections a search uses on one server at most.
pub const WORKERS: usize = 2;
/// Columns counted by one statement at most; wider tables take several.
pub const COLUMNS_PER_STATEMENT: usize = 100;
/// Above this the window says "more than 1,000" (MongoDB / Redis stop counting here).
pub const COUNT_CAP: u64 = 1000;
/// Columns of unsupported types listed by name at most (the rest are counted).
pub const MAX_LISTED_COLUMNS: usize = 200;
/// Hits listed at most (one per column; Redis: one per key).
pub const MAX_HITS: usize = 2000;
/// Every statement starts with this, so the server's activity lists show what it is.
pub const MARK: &str = "/* DBCubby find */";
/// Bytes of values read to sample, at most, in one search (Redis values, MongoDB documents).
/// Reached: the search reads no more and says the values were only partly looked at.
pub const SAMPLE_BYTES: u64 = 64 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Mode {
    /// The whole value is the same.
    Exact,
    /// The value is part of it (text only).
    Contains,
}

/// Column types the user can leave out.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Kind {
    Text,
    Number,
    Date,
    /// UUID; MongoDB ObjectId.
    Id,
    /// JSON as text ("contains" only).
    Json,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Request {
    pub conn_id: String,
    /// PostgreSQL / MySQL / MongoDB database; Redis: the database number; SQLite: unused.
    #[serde(default)]
    pub database: Option<String>,
    /// PostgreSQL: one schema; `None` = every schema that isn't the system's.
    #[serde(default)]
    pub schema: Option<String>,
    pub value: String,
    pub mode: Mode,
    #[serde(default)]
    pub case_sensitive: bool,
    /// Table names to search only / to leave out: comma-separated, `*` any text, any case.
    #[serde(default)]
    pub only: String,
    #[serde(default)]
    pub skip: String,
    pub kinds: Vec<Kind>,
}

/// Why a table wasn't searched (all of it).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Why {
    Timeout,
    Locked,
    NoPermission,
    Connection,
    Error,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum HitKind {
    /// A column of a table; `filter` is a WHERE condition.
    Column,
    /// A field path of a MongoDB collection; `filter` is a find filter.
    Field,
    /// A Redis key whose name matches.
    KeyName,
    /// A Redis key whose (sampled) value matches.
    KeyValue,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Hit {
    pub kind: HitKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub schema: Option<String>,
    /// Table / collection; Redis: the key as text.
    pub table: String,
    /// Column / field path; empty for Redis.
    pub column: String,
    /// Rows (documents) found; MongoDB stops at `COUNT_CAP + 1`. Redis: 1.
    pub count: u64,
    /// What opens the table with only those rows (the same condition as counted).
    pub filter: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key: Option<KvBytes>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Unsearched {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub schema: Option<String>,
    pub table: String,
    pub why: Why,
    /// The server's error code (never its message: it can quote the value).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SkippedColumn {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub schema: Option<String>,
    pub table: String,
    pub column: String,
    pub type_name: String,
}

/// What a MongoDB / Redis search looked at, since it can't look at everything.
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Sampled {
    /// MongoDB: documents read per collection to learn the fields.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub docs_per_collection: Option<u32>,
    /// MongoDB: field paths seen but not searched (`$` names, dots in names, too deep, too many).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub paths_left_out: Option<u64>,
    /// Redis: keys whose values were looked at, of how many in the database.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub keys_sampled: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub keys_total: Option<u64>,
    /// Redis: items read per key at most.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub items_per_key: Option<u32>,
    /// Redis: every key name was compared (`false`: the scan was cut off).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub names_complete: Option<bool>,
    /// Redis: key names that matched (only the first 500 are listed).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub names_matched: Option<u64>,
    /// Redis: keys whose values weren't read, too large for a sample (`MEMORY USAGE`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub keys_too_big: Option<u64>,
    /// Redis: keys read only in part, at [`redis::KEY_SAMPLE_BYTES`] (a few huge elements among
    /// small ones, which `MEMORY USAGE`'s estimate doesn't see).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub keys_cut: Option<u64>,
    /// The bytes read to sample reached [`SAMPLE_BYTES`] (or MongoDB's share of a collection):
    /// the values were only partly looked at.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub values_cut: Option<bool>,
}

/// What the window gets, in this order: `Plan`, then per table `Checking` and `Done`, `End`.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum Event {
    #[serde(rename_all = "camelCase")]
    Plan {
        /// Tables (collections, Redis: 1 or 2 passes) that will be searched.
        total: usize,
        /// Tables without a column the value could be in (not searched, nothing to say).
        without_columns: usize,
        skipped_columns: Vec<SkippedColumn>,
        skipped_more: usize,
    },
    #[serde(rename_all = "camelCase")]
    Checking {
        #[serde(skip_serializing_if = "Option::is_none")]
        schema: Option<String>,
        table: String,
    },
    #[serde(rename_all = "camelCase")]
    Done {
        #[serde(skip_serializing_if = "Option::is_none")]
        schema: Option<String>,
        table: String,
        hits: Vec<Hit>,
        #[serde(skip_serializing_if = "Option::is_none")]
        unsearched: Option<Unsearched>,
    },
    #[serde(rename_all = "camelCase")]
    Sampled { sampled: Sampled },
    #[serde(rename_all = "camelCase")]
    End {
        stopped: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        error: Option<DbError>,
    },
}

pub type Emit<'a> = &'a (dyn Fn(Event) + Send + Sync);

// ---- the value -----------------------------------------------------------------------------

/// What the value can also be read as. Every field is checked here, so a server never gets a
/// cast it would refuse (its error would quote the value).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Shape {
    /// A whole number in i64.
    pub int: Option<i64>,
    /// A number up to 65 digits, 30 after the point (MySQL DECIMAL's limits), as typed but
    /// trimmed (`+` dropped).
    pub decimal: Option<String>,
    /// `YYYY-MM-DD`.
    pub date: Option<String>,
    /// `YYYY-MM-DD HH:MM:SS[.ffffff]` (a `T` is read as a space).
    pub datetime: Option<String>,
    /// Lower case, with dashes.
    pub uuid: Option<String>,
    /// 24 hex digits, lower case.
    pub object_id: Option<String>,
}

impl Shape {
    pub fn of(value: &str) -> Shape {
        let v = value.trim();
        let decimal = decimal(v);
        let int = decimal.as_deref().filter(|d| !d.contains('.')).and_then(|d| d.parse::<i64>().ok());
        let (date, datetime) = date_time(v);
        Shape { int, decimal, date, datetime, uuid: uuid(v), object_id: object_id(v) }
    }

    pub fn number(&self) -> bool {
        self.decimal.is_some()
    }
}

fn decimal(v: &str) -> Option<String> {
    let body = v.strip_prefix('+').unwrap_or(v);
    let (neg, digits) = match body.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, body),
    };
    let (whole, frac) = match digits.split_once('.') {
        Some((w, f)) => (w, Some(f)),
        None => (digits, None),
    };
    if whole.is_empty() || !whole.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    if let Some(f) = frac {
        if f.is_empty() || !f.bytes().all(|b| b.is_ascii_digit()) || f.len() > 30 {
            return None;
        }
    }
    let total = whole.len() + frac.map_or(0, str::len);
    if total > 65 {
        return None;
    }
    let mut out = String::with_capacity(body.len());
    if neg {
        out.push('-');
    }
    out.push_str(whole);
    if let Some(f) = frac {
        out.push('.');
        out.push_str(f);
    }
    Some(out)
}

fn digits(s: &str, n: usize) -> Option<u32> {
    (s.len() == n && s.bytes().all(|b| b.is_ascii_digit())).then(|| s.parse().ok()).flatten()
}

fn valid_date(s: &str) -> bool {
    let mut it = s.split('-');
    let (Some(y), Some(m), Some(d), None) = (it.next(), it.next(), it.next(), it.next()) else {
        return false;
    };
    let (Some(y), Some(m), Some(d)) = (digits(y, 4), digits(m, 2), digits(d, 2)) else {
        return false;
    };
    let leap = (y % 4 == 0 && y % 100 != 0) || y % 400 == 0;
    let days = match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if leap => 29,
        2 => 28,
        _ => return false,
    };
    y >= 1 && (1..=days).contains(&d)
}

fn valid_time(s: &str) -> bool {
    let (hms, frac) = match s.split_once('.') {
        Some((a, f)) => (a, Some(f)),
        None => (s, None),
    };
    if let Some(f) = frac {
        if f.is_empty() || f.len() > 6 || !f.bytes().all(|b| b.is_ascii_digit()) {
            return false;
        }
    }
    let mut it = hms.split(':');
    let (Some(h), Some(m), Some(sec), None) = (it.next(), it.next(), it.next(), it.next()) else {
        return false;
    };
    matches!((digits(h, 2), digits(m, 2), digits(sec, 2)), (Some(h), Some(m), Some(s)) if h < 24 && m < 60 && s < 60)
}

fn date_time(v: &str) -> (Option<String>, Option<String>) {
    if valid_date(v) {
        return (Some(v.to_owned()), None);
    }
    let Some((d, t)) = v.split_once([' ', 'T']) else {
        return (None, None);
    };
    if valid_date(d) && valid_time(t) {
        (None, Some(format!("{d} {t}")))
    } else {
        (None, None)
    }
}

fn uuid(v: &str) -> Option<String> {
    let b = v.as_bytes();
    let dashes = [8usize, 13, 18, 23];
    let ok = b.len() == 36
        && b.iter().enumerate().all(|(i, c)| if dashes.contains(&i) { *c == b'-' } else { c.is_ascii_hexdigit() });
    ok.then(|| v.to_ascii_lowercase())
}

fn object_id(v: &str) -> Option<String> {
    (v.len() == 24 && v.bytes().all(|c| c.is_ascii_hexdigit())).then(|| v.to_ascii_lowercase())
}

/// `!`, `%` and `_` escaped with `!` for `LIKE … ESCAPE '!'` (no backslash: MySQL's
/// `NO_BACKSLASH_ESCAPES` and PostgreSQL's settings don't change its meaning).
pub fn like_escape(v: &str) -> String {
    let mut out = String::with_capacity(v.len() + 4);
    for c in v.chars() {
        if matches!(c, '!' | '%' | '_') {
            out.push('!');
        }
        out.push(c);
    }
    out
}

// ---- table name patterns -------------------------------------------------------------------

/// Comma-separated patterns (also the full-width comma), `*` = any text, compared without
/// case. Empty entries dropped.
pub fn patterns(list: &str) -> Vec<String> {
    list.split([',', '\u{ff0c}']).map(|p| p.trim().to_lowercase()).filter(|p| !p.is_empty()).collect()
}

/// Whether `name` matches the `*` pattern (already lower case), by characters.
pub fn glob(pattern: &str, name: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let n: Vec<char> = name.to_lowercase().chars().collect();
    // Iterative wildcard matching with one backtrack point.
    let (mut pi, mut ni) = (0usize, 0usize);
    let mut star: Option<(usize, usize)> = None;
    while ni < n.len() {
        match p.get(pi) {
            Some('*') => {
                star = Some((pi, ni));
                pi += 1;
            }
            Some(c) if Some(c) == n.get(ni) => {
                pi += 1;
                ni += 1;
            }
            _ => match star {
                Some((sp, sn)) => {
                    pi = sp + 1;
                    ni = sn + 1;
                    star = Some((sp, sn + 1));
                }
                None => return false,
            },
        }
    }
    p.get(pi..).is_some_and(|rest| rest.iter().all(|c| *c == '*'))
}

/// Whether a table is searched: matches one of `only` (if any) and none of `skip`. A pattern
/// with a dot is compared with `schema.table`.
pub fn table_wanted(only: &[String], skip: &[String], schema: Option<&str>, name: &str) -> bool {
    let full = schema.map(|s| format!("{s}.{name}"));
    let hit = |p: &String| if p.contains('.') { full.as_deref().is_some_and(|f| glob(p, f)) } else { glob(p, name) };
    (only.is_empty() || only.iter().any(hit)) && !skip.iter().any(hit)
}

// ---- errors --------------------------------------------------------------------------------

/// Why a table couldn't be searched, and the error code to show.
pub fn why_of(e: &DbError) -> (Why, Option<String>) {
    let code = e.code.as_deref().and_then(|c| c.split_whitespace().next()).map(str::to_owned).filter(|c| !c.is_empty());
    let first = code.as_deref().unwrap_or_default();
    let msg = e.message.to_ascii_lowercase();
    let why = if matches!(first, "42501" | "1142" | "1143" | "1044" | "1227" | "13" | "NOPERM")
        || msg.contains("permission denied")
        || msg.contains("not authorized")
        || msg.contains("noperm")
    {
        Why::NoPermission
    } else if matches!(first, "55P03" | "1205") || msg.contains("lock timeout") || msg.contains("lock wait timeout") {
        Why::Locked
    } else if matches!(first, "57014" | "3024" | "1969" | "1317" | "50" | "timeout")
        || msg.contains("statement timeout")
        || msg.contains("max_statement_time")
        || msg.contains("maximum statement execution time")
        || msg.contains("exceeded time limit")
        || msg.contains("interrupted")
    {
        Why::Timeout
    } else if e.kind == ErrorKind::Connection {
        Why::Connection
    } else {
        Why::Error
    };
    let code = code.or_else(|| (why == Why::Timeout).then(|| "timeout".to_owned()));
    (why, code)
}

/// A table that wasn't searched, for the `Done` event.
pub fn unsearched(schema: Option<&str>, table: &str, e: &DbError) -> Unsearched {
    let (why, code) = why_of(e);
    Unsearched { schema: schema.map(str::to_owned), table: table.to_owned(), why, code }
}

pub fn timed_out() -> DbError {
    DbError::query("timeout").with_code("timeout")
}

/// Resolves when `cancel` is set (checked every 100 ms).
pub async fn stopped(cancel: &AtomicBool) {
    while !cancel.load(Ordering::Relaxed) {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

// ---- running -------------------------------------------------------------------------------

/// Checks what can be checked before connecting.
pub fn check(req: &Request) -> DbResult<()> {
    if req.value.is_empty() {
        return Err(DbError::config(trs!(FIND_EMPTY_VALUE)));
    }
    if req.value.chars().count() > 1000 {
        return Err(DbError::config(trs!(FIND_VALUE_TOO_LONG)));
    }
    if req.kinds.is_empty() {
        return Err(DbError::config(trs!(FIND_NO_KINDS)));
    }
    Ok(())
}

/// Runs a whole search; every event goes to `emit`, the last one is `End`.
pub async fn run(state: &AppState, req: Request, cancel: &AtomicBool, emit: Emit<'_>) {
    let r = async {
        check(&req)?;
        let cfg = state.store.get(&req.conn_id).await?;
        match cfg.kind {
            DbKind::Postgres | DbKind::Mysql => relational::run(state, cfg.kind, &req, cancel, emit).await,
            DbKind::Sqlite => sqlite::run(&cfg, &req, cancel, emit).await,
            DbKind::Mongodb => mongo::run(state, &req, cancel, emit).await,
            DbKind::Redis => redis::run(state, &req, cancel, emit).await,
        }
    }
    .await;
    let stopped = cancel.load(Ordering::Relaxed);
    emit(Event::End { stopped, error: r.err().filter(|_| !stopped).map(scrub) });
}

/// An error for the window without the server's message (it can quote the value): the code
/// and a fixed text. Connection errors (before any value was sent) are kept.
fn scrub(e: DbError) -> DbError {
    let (_, code) = why_of(&e);
    crate::store::recent_errors::note("find", code.as_deref().unwrap_or("error"));
    if matches!(e.kind, ErrorKind::Connection | ErrorKind::Config) {
        return e;
    }
    let mut out = DbError::query(trs!(FIND_FAILED));
    out.kind = e.kind;
    out.code = code;
    out
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    #[test]
    fn shapes() {
        let s = Shape::of("42");
        assert_eq!(s.int, Some(42));
        assert_eq!(s.decimal.as_deref(), Some("42"));
        assert!(s.date.is_none() && s.uuid.is_none());
        let s = Shape::of(" -3.140 ");
        assert_eq!(s.int, None);
        assert_eq!(s.decimal.as_deref(), Some("-3.140"));
        assert_eq!(Shape::of("+7").decimal.as_deref(), Some("7"));
        assert_eq!(Shape::of("99999999999999999999").int, None, "over i64");
        assert!(Shape::of("99999999999999999999").decimal.is_some());
        for bad in ["1e5", "1.", ".5", "--1", "1,000", "0x1F", "", "-", "1.2.3", "١٢"] {
            assert!(Shape::of(bad).decimal.is_none(), "{bad}");
        }
        assert!(Shape::of(&format!("1.{}", "1".repeat(31))).decimal.is_none(), "31 decimals");
        assert_eq!(Shape::of("2024-02-29").date.as_deref(), Some("2024-02-29"));
        assert!(Shape::of("2023-02-29").date.is_none());
        assert!(Shape::of("2024-13-01").date.is_none());
        assert_eq!(Shape::of("2024-01-02T03:04:05.123").datetime.as_deref(), Some("2024-01-02 03:04:05.123"));
        assert!(Shape::of("2024-01-02 24:00:00").datetime.is_none());
        assert!(Shape::of("2024-01-02 03:04").datetime.is_none());
        assert_eq!(Shape::of("A0EEBC99-9C0B-4EF8-BB6D-6BB9BD380A11").uuid.as_deref(), Some("a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11"));
        assert!(Shape::of("a0eebc999c0b4ef8bb6d6bb9bd380a11").uuid.is_none());
        assert_eq!(Shape::of("507F1F77BCF86CD799439011").object_id.as_deref(), Some("507f1f77bcf86cd799439011"));
        // Chinese, emoji and incomplete input never panic and are text only.
        for v in ["客户", "2024-01-0😀", "12😀", "😀", "2024-01-02 03:04:0中"] {
            let s = Shape::of(v);
            assert!(s.decimal.is_none() && s.date.is_none() && s.datetime.is_none() && s.uuid.is_none(), "{v}");
        }
    }

    #[test]
    fn like_escapes() {
        assert_eq!(like_escape("50%_a!b"), "50!%!_a!!b");
        assert_eq!(like_escape("中\\文"), "中\\文");
    }

    #[test]
    fn globs() {
        assert!(glob("order*", "Orders"));
        assert!(glob("*客户*", "老客户表"));
        assert!(glob("*", ""));
        assert!(glob("a*b*c", "aXXbYYc"));
        assert!(!glob("a*b*c", "aXXbYY"));
        assert!(glob("😀*", "😀表"));
        assert!(!glob("log", "logs"));
        let only = patterns("order*, 客户ID，");
        assert_eq!(only, vec!["order*", "客户id"]);
        assert!(table_wanted(&only, &[], None, "客户ID"));
        assert!(!table_wanted(&only, &[], None, "users"));
        let skip = patterns("*_log, public.tmp*");
        assert!(!table_wanted(&[], &skip, Some("public"), "audit_log"));
        assert!(!table_wanted(&[], &skip, Some("public"), "tmp1"));
        assert!(table_wanted(&[], &skip, Some("other"), "tmp1"));
    }

    #[test]
    fn errors_keep_codes_only() {
        let e = DbError::query("invalid input syntax for type uuid: \"secret\"").with_code("22P02");
        let s = scrub(e);
        assert!(!s.message.contains("secret"));
        assert_eq!(s.code.as_deref(), Some("22P02"));
        assert_eq!(why_of(&DbError::query("canceling statement due to lock timeout").with_code("55P03")).0, Why::Locked);
        assert_eq!(why_of(&DbError::query("x").with_code("1969")).0, Why::Timeout);
        assert_eq!(why_of(&DbError::query("permission denied for table t").with_code("42501")).0, Why::NoPermission);
    }
}
