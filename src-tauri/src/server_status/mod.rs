//! Server status: who is connected, what runs, who waits for whom, sizes; ending a query or a
//! session. Independent of Tauri (`commands::server_status` holds the connections; integration
//! tests in `tests/server_status.rs` call the same functions).
//!
//! Everything here runs on a connection of its own (never a tab's session), and each refresh
//! is a handful of cheap catalog reads:
//! - PostgreSQL: `pg_stat_activity` (+ `pg_blocking_pids` only for sessions waiting on a lock,
//!   `pg_locks` only when one is), a few settings and `pg_stat_database` counters.
//! - MySQL: `information_schema.PROCESSLIST`, `INNODB_TRX`, `performance_schema.data_lock_waits`
//!   (only when a transaction waits), `SHOW GLOBAL STATUS` for a few names.
//! - MongoDB: `currentOp` (active operations only) and `serverStatus` without its big sections.
//! - Redis: `INFO`, `CLIENT LIST`, `SLOWLOG GET 50`.
//! - SQLite: a few pragmas and the file sizes.
//!
//! Sizes (databases, the 20 biggest tables / collections) are read on demand, not on every
//! refresh.

pub mod mongo;
pub mod mysql;
pub mod pg;
pub mod redis;
pub mod sqlite;

use serde::{Deserialize, Serialize};

use crate::drivers::{AnyConnection, DbKind};
use crate::error::{DbError, DbResult};
use crate::value::{Cell, QueryResult};

/// How many characters of a statement are sent (the rest is cut, with `…`).
pub const QUERY_CHARS: usize = 4000;

/// One refresh of the status page.
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Snapshot {
    /// Unix ms when it was read.
    pub at: i64,
    /// How long the reads took.
    pub took_ms: f64,
    pub sessions: Vec<SessionRow>,
    pub locks: Vec<LockWait>,
    /// Summary numbers, in display order.
    pub metrics: Vec<Metric>,
    /// Cumulative counters (commands, transactions…): the page turns two refreshes into rates.
    pub counters: Vec<Counter>,
    /// Redis `SLOWLOG GET`.
    pub slowlog: Vec<SlowEntry>,
    /// What could not be read and why (missing privileges).
    pub notices: Vec<Notice>,
    /// Lock waits can be read on this server (MongoDB only says who waits).
    pub lock_chain: bool,
}

/// A connection / operation on the server.
#[derive(Debug, Clone, Default, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SessionRow {
    /// What ending it takes: PostgreSQL pid, MySQL thread id, MongoDB opid, Redis client id.
    pub id: String,
    /// MongoDB: the connection the operation runs on (`connectionId`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub connection: Option<String>,
    pub user: Option<String>,
    pub database: Option<String>,
    /// Client address (`host:port`).
    pub client: Option<String>,
    /// Application name / client name.
    pub app: Option<String>,
    /// As the server says it: `active`, `idle in transaction`, `Query`, `Sleep`…
    pub state: Option<String>,
    /// Nothing running (hidden by 隐藏空闲).
    pub idle: bool,
    /// What it waits for (`Lock: transactionid`, `Waiting for table metadata lock`…).
    pub wait: Option<String>,
    /// Waits for a lock another session holds.
    pub lock_wait: bool,
    /// The current statement has been running this long (idle sessions: `None`).
    pub running_ms: Option<f64>,
    /// Open transaction for this long.
    pub xact_ms: Option<f64>,
    /// Connected for this long.
    pub conn_ms: Option<f64>,
    /// Idle for this long (Redis, MySQL `Sleep`).
    pub idle_ms: Option<f64>,
    /// Current (or last) statement / command.
    pub query: Option<String>,
    /// Kind of command (MySQL `Command`, MongoDB `op`, Redis last command).
    pub command: Option<String>,
    /// Sessions this one waits for.
    pub blocked_by: Vec<String>,
    /// Background process of the server (PostgreSQL autovacuum, MySQL event scheduler…).
    pub system: bool,
    /// One of the app's own connections.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub own: Option<Own>,
}

/// One of this app's connections, as the status page shows it.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Own {
    pub role: OwnRole,
    /// The tab's session (the page names the tab).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum OwnRole {
    /// Sidebar, completion: never ended from here.
    Meta,
    /// A tab's session.
    Session,
    /// The status page's own connection (not listed).
    Status,
    /// MongoDB: an operation of this app (the connection behind it is not known).
    App,
}

/// The app's connections to the server, by their server id.
#[derive(Debug, Clone, Default)]
pub struct OwnConnections {
    pub list: Vec<(u64, Own)>,
    /// The status connection (left out of the list of sessions).
    pub status: Option<u64>,
}

impl OwnConnections {
    pub fn find(&self, id: &str) -> Option<&Own> {
        let n: u64 = id.parse().ok()?;
        self.list.iter().find(|(i, _)| *i == n).map(|(_, o)| o)
    }

    pub fn is_status(&self, id: &str) -> bool {
        self.status.is_some_and(|s| id.parse() == Ok(s))
    }

    /// Marks the rows of the app's own connections, and leaves the status connection out.
    pub fn mark(&self, rows: &mut Vec<SessionRow>) {
        rows.retain(|r| !self.is_status(&r.id));
        for r in rows {
            r.own = self.find(&r.id).cloned();
        }
    }
}

/// Session `waiting` waits for a lock `blocking` holds.
#[derive(Debug, Clone, Default, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct LockWait {
    pub waiting: String,
    pub blocking: String,
    /// Lock type and mode (`transactionid ShareLock`, `RECORD X,REC_NOT_GAP`).
    pub lock: Option<String>,
    /// What is locked (table, index).
    pub object: Option<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Metric {
    pub key: String,
    pub label: String,
    pub value: String,
    /// Shown under the value (`/ 100 上限`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// Worth a look (connections near the limit, low hit rate…).
    pub warn: bool,
}

impl Metric {
    pub fn new(key: &str, label: &str, value: impl Into<String>) -> Self {
        Self {
            key: key.into(),
            label: label.into(),
            value: value.into(),
            detail: None,
            warn: false,
        }
    }

    pub fn detail(mut self, d: impl Into<String>) -> Self {
        self.detail = Some(d.into());
        self
    }

    pub fn warn(mut self, w: bool) -> Self {
        self.warn = w;
        self
    }
}

/// A cumulative counter; the page shows its rate per second between two refreshes.
#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Counter {
    pub key: String,
    pub label: String,
    pub value: f64,
}

impl Counter {
    pub fn new(key: &str, label: &str, value: f64) -> Self {
        Self {
            key: key.into(),
            label: label.into(),
            value,
        }
    }
}

/// Redis `SLOWLOG` entry.
#[derive(Debug, Clone, Default, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SlowEntry {
    pub id: i64,
    /// Unix seconds.
    pub at: i64,
    pub micros: i64,
    pub command: String,
    pub client: Option<String>,
    pub name: Option<String>,
}

/// Something the page could not read, in words, with the privilege it needs.
#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Notice {
    /// `sessions`, `locks`, `metrics`, `sizes`, `slowlog`.
    pub scope: String,
    pub message: String,
    pub hint: Option<String>,
}

impl Notice {
    pub fn new(scope: &str, message: impl Into<String>, hint: impl Into<String>) -> Self {
        Self {
            scope: scope.into(),
            message: message.into(),
            hint: Some(hint.into()),
        }
    }
}

/// Database and table sizes.
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Sizes {
    /// Every database (PostgreSQL, MySQL, MongoDB); SQLite: the attached files.
    pub databases: Vec<SizeRow>,
    /// The database the tables are from.
    pub database: Option<String>,
    /// The 20 biggest tables / collections of `database`.
    pub tables: Vec<SizeRow>,
    pub notices: Vec<Notice>,
}

#[derive(Debug, Clone, Default, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SizeRow {
    pub schema: Option<String>,
    pub name: String,
    /// Estimated rows / documents / keys.
    pub rows: Option<i64>,
    pub data_bytes: Option<i64>,
    pub index_bytes: Option<i64>,
    pub total_bytes: Option<i64>,
}

/// How many tables the size list keeps.
pub const TOP_TABLES: usize = 20;

/// Ending a query (the session stays) or the whole session.
#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum KillMode {
    /// PostgreSQL `pg_cancel_backend`, MySQL `KILL QUERY`, MongoDB `killOp`.
    Query,
    /// PostgreSQL `pg_terminate_backend`, MySQL `KILL`, Redis `CLIENT KILL`.
    Session,
}

/// SQLite maintenance on the status page.
#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum SqliteAction {
    IntegrityCheck,
    Vacuum,
    Analyze,
}

/// One refresh.
pub async fn snapshot(
    conn: &AnyConnection,
    kind: DbKind,
    own: &OwnConnections,
) -> DbResult<Snapshot> {
    let started = std::time::Instant::now();
    let mut snap = match kind {
        DbKind::Postgres => pg::snapshot(conn.relational()?.as_ref()).await?,
        DbKind::Mysql => mysql::snapshot(conn.relational()?.as_ref()).await?,
        DbKind::Sqlite => sqlite::snapshot(conn.relational()?.as_ref()).await?,
        DbKind::Mongodb => mongo::snapshot(conn).await?,
        DbKind::Redis => redis::snapshot(conn).await?,
    };
    own.mark(&mut snap.sessions);
    if kind == DbKind::Mongodb {
        mongo::mark_own(&mut snap.sessions);
    }
    snap.at = crate::store::history::now_ms();
    snap.took_ms = started.elapsed().as_secs_f64() * 1000.0;
    Ok(snap)
}

/// Sizes of every database and the biggest tables of `database` (`None`: the connection's).
pub async fn sizes(conn: &AnyConnection, kind: DbKind, database: Option<&str>) -> DbResult<Sizes> {
    match kind {
        DbKind::Postgres => pg::sizes(conn.relational()?.as_ref()).await,
        DbKind::Mysql => mysql::sizes(conn.relational()?.as_ref(), database).await,
        DbKind::Sqlite => sqlite::sizes(conn.relational()?.as_ref()).await,
        DbKind::Mongodb => mongo::sizes(conn, database).await,
        DbKind::Redis => redis::sizes(conn).await,
    }
}

/// Ends a query or a session. The app's metadata connection and the status connection itself
/// are refused.
pub async fn kill(
    conn: &AnyConnection,
    kind: DbKind,
    own: &OwnConnections,
    id: &str,
    mode: KillMode,
) -> DbResult<()> {
    if kind != DbKind::Mongodb {
        if own.is_status(id) {
            return Err(DbError::config(trs!(
                SERVER_STATUS_STATUS_PAGES_OWN_CONNECTION
            )));
        }
        if own.find(id).is_some_and(|o| o.role == OwnRole::Meta) {
            return Err(
                DbError::config(trs!(SERVER_STATUS_APPS_OWN_METADATA_CONNECTION_CANT))
                    .with_hint(trs!(SERVER_STATUS_SIDEBAR_COMPLETION_COMMAND_PALETTE_USE)),
            );
        }
    }
    match kind {
        DbKind::Postgres => pg::kill(conn.relational()?.as_ref(), id, mode).await,
        DbKind::Mysql => mysql::kill(conn.relational()?.as_ref(), id, mode).await,
        DbKind::Mongodb => mongo::kill(conn, id).await,
        DbKind::Redis => redis::kill(conn, id).await,
        DbKind::Sqlite => Err(DbError::unsupported(trs!(
            SERVER_STATUS_SQLITE_HAS_NO_SESSIONS_END
        ))),
    }
}

// ---- Helpers for the SQL engines ------------------------------------------------------------

/// Column index by name in a result.
pub(crate) struct Cols<'a>(&'a QueryResult);

impl<'a> Cols<'a> {
    pub fn new(r: &'a QueryResult) -> Self {
        Self(r)
    }

    fn index(&self, name: &str) -> Option<usize> {
        self.0
            .columns
            .iter()
            .position(|c| c.name.eq_ignore_ascii_case(name))
    }

    pub fn text(&self, row: &[Cell], name: &str) -> Option<String> {
        match row.get(self.index(name)?)? {
            Cell::Text(s) => Some(s.clone()),
            _ => None,
        }
    }

    /// Non-empty text.
    pub fn some(&self, row: &[Cell], name: &str) -> Option<String> {
        self.text(row, name).filter(|s| !s.is_empty())
    }

    pub fn f64(&self, row: &[Cell], name: &str) -> Option<f64> {
        self.text(row, name)?.trim().parse().ok()
    }

    pub fn i64(&self, row: &[Cell], name: &str) -> Option<i64> {
        let t = self.text(row, name)?;
        let t = t.trim();
        t.parse()
            .ok()
            .or_else(|| t.parse::<f64>().ok().map(|f| f as i64))
    }

    pub fn bool(&self, row: &[Cell], name: &str) -> bool {
        matches!(
            self.text(row, name).as_deref(),
            Some("t" | "true" | "1" | "TRUE" | "YES")
        )
    }
}

/// The first result of a statement.
pub(crate) async fn query(
    conn: &dyn crate::drivers::RelationalConnection,
    sql: &str,
) -> DbResult<QueryResult> {
    let mut sets = conn.execute(sql, 10_000).await?;
    if sets.is_empty() {
        return Err(DbError::internal(trs!(SERVER_STATUS_NO_RESULTS)));
    }
    Ok(sets.swap_remove(0))
}

/// `s` cut to [`QUERY_CHARS`] characters.
pub fn clip(s: String) -> String {
    match s.char_indices().nth(QUERY_CHARS) {
        Some((at, _)) => format!("{}…", &s[..at]),
        None => s,
    }
}

/// `1.2 GB`-style size for metric values.
pub fn human_bytes(n: f64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut v = n;
    let mut u = 0;
    while v >= 1024.0 && u < UNITS.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    if u == 0 {
        format!("{} B", n as i64)
    } else if v >= 100.0 {
        format!("{v:.0} {}", UNITS[u])
    } else {
        format!("{v:.1} {}", UNITS[u])
    }
}

/// `3 天 4 小时`-style duration for uptime.
pub fn human_duration(secs: f64) -> String {
    let s = secs.max(0.0) as i64;
    let (d, h, m) = (s / 86_400, s % 86_400 / 3600, s % 3600 / 60);
    if d > 0 {
        tr!(SERVER_STATUS_D_D_H_H, d, h)
    } else if h > 0 {
        tr!(SERVER_STATUS_H_H_M_MIN, h, m)
    } else if m > 0 {
        tr!(SERVER_STATUS_M_MIN_SECS_S, m, secs = s % 60)
    } else {
        tr!(SERVER_STATUS_S_S, s)
    }
}

/// The error is about a missing privilege.
pub(crate) fn denied(e: &DbError) -> bool {
    let code = e.code.as_deref().unwrap_or("");
    let msg = e.message.to_ascii_lowercase();
    code.starts_with("42501")
        || code.starts_with("1227")
        || code.starts_with("1142")
        || code.starts_with("1044")
        || code.starts_with("1095")
        || code.starts_with("13 ")
        || code == "13"
        || code.starts_with("NOPERM")
        || msg.contains("permission denied")
        || msg.contains("access denied")
        || msg.contains("not authorized")
        || msg.contains("noperm")
        || msg.contains("must be a member")
        || msg.contains("not owner")
}

/// A text result for parser tests.
#[cfg(test)]
pub(crate) fn test_result(cols: &[&str], rows: Vec<Vec<Option<&str>>>) -> QueryResult {
    use crate::value::{ColumnMeta, ValueKind};
    QueryResult {
        columns: cols
            .iter()
            .map(|n| ColumnMeta {
                name: (*n).into(),
                type_name: String::new(),
                kind: ValueKind::Text,
                origin: None,
            })
            .collect(),
        rows: rows
            .into_iter()
            .map(|r| {
                r.into_iter()
                    .map(|v| v.map(Cell::text).unwrap_or(Cell::Null))
                    .collect()
            })
            .collect(),
        is_query: true,
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bytes_and_durations_read_well() {
        assert_eq!(human_bytes(512.0), "512 B");
        assert_eq!(human_bytes(1536.0), "1.5 KB");
        assert_eq!(human_bytes(250.0 * 1024.0 * 1024.0), "250 MB");
        assert_eq!(human_duration(42.0), "42 秒");
        assert_eq!(
            human_duration((3 * 86_400 + 4 * 3600 + 5) as f64).replace(' ', ""),
            "3天4小时"
        );
    }

    #[test]
    fn long_statements_are_cut() {
        let s = "é".repeat(QUERY_CHARS + 10);
        let c = clip(s);
        assert_eq!(c.chars().count(), QUERY_CHARS + 1);
        assert!(c.ends_with('…'));
        assert_eq!(clip("select 1".into()), "select 1");
    }

    #[test]
    fn own_connections_are_marked_and_status_left_out() {
        let own = OwnConnections {
            list: vec![
                (
                    10,
                    Own {
                        role: OwnRole::Meta,
                        session_id: None,
                    },
                ),
                (
                    11,
                    Own {
                        role: OwnRole::Session,
                        session_id: Some("s1".into()),
                    },
                ),
            ],
            status: Some(12),
        };
        let row = |id: &str| SessionRow {
            id: id.into(),
            ..Default::default()
        };
        let mut rows = vec![row("10"), row("11"), row("12"), row("99")];
        own.mark(&mut rows);
        assert_eq!(
            rows.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
            ["10", "11", "99"]
        );
        assert_eq!(rows[0].own.as_ref().unwrap().role, OwnRole::Meta);
        assert_eq!(
            rows[1].own.as_ref().unwrap().session_id.as_deref(),
            Some("s1")
        );
        assert!(rows[2].own.is_none());
    }

    #[test]
    fn privilege_errors_are_recognised() {
        let mut e = DbError::query("permission denied to signal process");
        assert!(denied(&e));
        e = DbError::query("You are not owner of thread 12");
        e.code = Some("1095 (HY000)".into());
        assert!(denied(&e));
        e = DbError::query("not authorized on admin to execute command");
        e.code = Some("13 Unauthorized".into());
        assert!(denied(&e));
        assert!(!denied(&DbError::query("syntax error")));
    }
}
