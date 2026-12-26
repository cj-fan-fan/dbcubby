//! SQLite driver (rusqlite, bundled SQLite). All calls run on `spawn_blocking`.
//!
//! "Load more" does not keep a statement open between calls (that would hold a read lock
//! and block writers in other tabs). Instead the last read-only statement is remembered and
//! re-run, stepping past the rows already returned. Stepping is cheap compared with decoding
//! and sending rows, and no lock is held while the user looks at the first page.

use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use rusqlite::types::ValueRef;
use rusqlite::{Connection, InterruptHandle, OpenFlags};

use super::{
    leading_keyword, quote_ident, statement_body, where_clause, AnyConnection, ColumnInfo,
    CompletionTable, ConnectParams, DatabaseConnection, DbKind, Driver, PageRequest, ParamResult,
    RelationalConnection, RowSender, Running, TableInfo, TableKind, TableRef, TxStatus,
    STREAM_BATCH,
};
use crate::edit::{self, ObjectKind, Param, RawColumn, TableMeta, UniqueIndex};
use crate::error::{DbError, DbResult};
use crate::result_edit::{self, QueryShape};
use crate::value::{Cell, ColumnMeta, ColumnOrigin, QueryResult, RawValue, RowBatch, ValueKind};

pub struct SqliteDriver;

#[async_trait]
impl Driver for SqliteDriver {
    fn kind(&self) -> DbKind {
        DbKind::Sqlite
    }

    async fn connect(&self, params: ConnectParams<'_>) -> DbResult<AnyConnection> {
        let path = params
            .config
            .file_path
            .clone()
            .filter(|p| !p.trim().is_empty())
            .ok_or_else(|| DbError::config(trs!(DRIVERS_CHOOSE_SQLITE_DATABASE_FILE_FIRST)))?;
        let conn = SqliteConnection::open(path).await?;
        Ok(AnyConnection::Relational(Arc::new(conn)))
    }
}

struct State {
    conn: Option<Connection>,
    /// Last read-only statement with more rows, for `fetch_more`.
    pending: Option<Pending>,
    /// An AI agent's connection ([`SqliteConnection::open_agent`]): the guard its authorizer
    /// applies (lower case).
    agent: Option<AgentGuard>,
}

struct Pending {
    sql: String,
    /// Bound placeholder values (re-sent when the statement is run again).
    params: Vec<rusqlite::types::Value>,
    offset: usize,
}

pub struct SqliteConnection {
    state: Arc<Mutex<State>>,
    /// Stops the running statement from another thread (`sqlite3_interrupt`).
    interrupt: InterruptHandle,
    /// Set on the worker thread while a call runs there, so it stays set when the caller
    /// stops waiting (a timeout) but the statement goes on.
    running: Arc<AtomicBool>,
    /// When the call on the worker thread started (ms since the epoch, 0: none); the agent
    /// connection's progress handler stops statements past their deadline with it.
    started: Arc<AtomicU64>,
    /// `!sqlite3_get_autocommit()` after the last statement: a transaction is open.
    in_tx: Arc<AtomicBool>,
}

impl SqliteConnection {
    pub async fn open(path: String) -> DbResult<Self> {
        let conn = crate::i18n::spawn_blocking(move || open_file(&path)).await??;
        Ok(Self {
            interrupt: conn.get_interrupt_handle(),
            running: Arc::new(AtomicBool::new(false)),
            started: Arc::new(AtomicU64::new(0)),
            in_tx: Arc::new(AtomicBool::new(false)),
            state: Arc::new(Mutex::new(State {
                conn: Some(conn),
                pending: None,
                agent: None,
            })),
        })
    }

    /// Opens `path` for an AI agent (1.7.0): `SQLITE_OPEN_READONLY` (no URI parameters),
    /// `PRAGMA query_only`, and an authorizer that allows only reading — no ATTACH, no writes,
    /// no `load_extension` or file functions, no PRAGMA that changes anything.
    ///
    /// A statement still running `limit` after its call started is interrupted by a progress
    /// handler, whether or not anyone is still waiting for it.
    ///
    /// `hidden`: sensitive columns (`(table, column)`, any case). The authorizer answers
    /// `SQLITE_IGNORE` for every read of them, so they read as NULL wherever the statement
    /// uses them — select list, WHERE, ORDER BY, a view, a subquery: nothing about their
    /// values can be worked out from the rows.
    pub async fn open_agent(path: String, limit: Duration, guard: AgentGuard) -> DbResult<Self> {
        let started = Arc::new(AtomicU64::new(0));
        let watch = started.clone();
        let limit_ms = limit.as_millis() as u64;
        let kept = guard.clone().lower();
        let conn = crate::i18n::spawn_blocking(move || -> DbResult<Connection> {
            if !Path::new(&path).is_file() {
                return Err(DbError::connection(tr!(
                    DRIVERS_DATABASE_FILE_NOT_FOUND_PATH,
                    path
                )));
            }
            let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
            let mut conn = open_connection(Path::new(&path), flags).map_err(|e| {
                DbError::connection(tr!(DRIVERS_CANT_OPEN_DATABASE_FILE_PATH, path))
                    .with_detail(e.to_string())
            })?;
            conn.busy_timeout(Duration::from_secs(5)).map_err(map_err)?;
            conn.execute_batch("PRAGMA query_only = ON")
                .map_err(map_err)?;
            let guard = guard.lower();
            conn.authorizer(Some(move |ctx: rusqlite::hooks::AuthContext<'_>| {
                agent_authorizer(ctx, &guard)
            }))
            .map_err(map_err)?;
            conn.progress_handler(
                1000,
                Some(move || {
                    let t = watch.load(Ordering::SeqCst);
                    t != 0 && epoch_ms().saturating_sub(t) > limit_ms
                }),
            )
            .map_err(map_err)?;
            Ok(conn)
        })
        .await??;
        Ok(Self {
            interrupt: conn.get_interrupt_handle(),
            running: Arc::new(AtomicBool::new(false)),
            started,
            in_tx: Arc::new(AtomicBool::new(false)),
            state: Arc::new(Mutex::new(State {
                conn: Some(conn),
                pending: None,
                agent: Some(kept),
            })),
        })
    }

    /// A private in-memory database (structure snapshots of a `.sql` file): gone when closed.
    pub async fn open_memory() -> DbResult<Self> {
        let conn = crate::i18n::spawn_blocking(|| {
            Connection::open_in_memory().map_err(|e| {
                DbError::connection(trs!(DRIVERS_CANT_OPEN_MEMORY_DATABASE))
                    .with_detail(e.to_string())
            })
        })
        .await??;
        Ok(Self {
            interrupt: conn.get_interrupt_handle(),
            running: Arc::new(AtomicBool::new(false)),
            started: Arc::new(AtomicU64::new(0)),
            in_tx: Arc::new(AtomicBool::new(false)),
            state: Arc::new(Mutex::new(State {
                conn: Some(conn),
                pending: None,
                agent: None,
            })),
        })
    }

    /// Runs `f` with the connection on the blocking thread pool.
    /// 问答 (1.14.0): the `(table, column)` pairs `sql` reads, lower case, learned by preparing
    /// it (never run) with the authorizer recording every `SQLITE_READ` — through views too.
    /// Only for a connection from [`Self::open_agent`]: the agent authorizer with `guard` stays
    /// in charge while preparing and is put back afterwards.
    pub async fn agent_reads(&self, sql: &str, guard: AgentGuard) -> DbResult<Vec<(String, String)>> {
        let sql = statement_body(sql).to_owned();
        self.run(move |st| {
            let conn = st
                .conn
                .as_mut()
                .ok_or_else(|| DbError::connection(trs!(DRIVERS_CONNECTION_CLOSED)))?;
            let guard = guard.lower();
            let seen = Arc::new(std::sync::Mutex::new(Vec::<(String, String)>::new()));
            let rec = seen.clone();
            let g = guard.clone();
            conn.authorizer(Some(move |ctx: rusqlite::hooks::AuthContext<'_>| {
                if let rusqlite::hooks::AuthAction::Read { table_name, column_name } = &ctx.action {
                    rec.lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push((table_name.to_lowercase(), column_name.to_lowercase()));
                }
                agent_authorizer(ctx, &g)
            }))
            .map_err(map_err)?;
            let prepared = conn.prepare(&sql).map(drop).map_err(map_err);
            let kept = guard.clone();
            conn.authorizer(Some(move |ctx: rusqlite::hooks::AuthContext<'_>| {
                agent_authorizer(ctx, &guard)
            }))
            .map_err(map_err)?;
            st.agent = Some(kept);
            prepared?;
            let mut out = seen.lock().unwrap_or_else(|e| e.into_inner()).clone();
            out.sort();
            out.dedup();
            Ok(out)
        })
        .await
    }

    async fn run<T, F>(&self, f: F) -> DbResult<T>
    where
        T: Send + 'static,
        F: FnOnce(&mut State) -> DbResult<T> + Send + 'static,
    {
        let state = self.state.clone();
        let running = self.running.clone();
        let started = self.started.clone();
        crate::i18n::spawn_blocking(move || {
            let mut guard = state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let _busy = Running::start(&running);
            started.store(epoch_ms(), Ordering::SeqCst);
            let r = f(&mut guard);
            started.store(0, Ordering::SeqCst);
            r
        })
        .await?
    }
}

fn epoch_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

impl State {
    fn conn(&self) -> DbResult<&Connection> {
        self.conn
            .as_ref()
            .ok_or_else(|| DbError::connection(trs!(DRIVERS_CONNECTION_CLOSED)))
    }
}

/// Pragmas an agent may read (never set).
const AGENT_PRAGMAS: &[&str] = &[
    "table_info",
    "table_xinfo",
    "table_list",
    "index_list",
    "index_info",
    "index_xinfo",
    "foreign_key_list",
    "foreign_key_check",
    "database_list",
    "collation_list",
    "function_list",
    "module_list",
    "pragma_list",
    "compile_options",
    "encoding",
    "user_version",
    "application_id",
    "schema_version",
    "data_version",
    "page_count",
    "page_size",
    "freelist_count",
    "max_page_count",
    "journal_mode",
    "foreign_keys",
    "integrity_check",
    "quick_check",
    "auto_vacuum",
    "cache_size",
    "busy_timeout",
];
/// Pragmas whose argument names a table or index (not a value to set).
const AGENT_ARG_PRAGMAS: &[&str] = &[
    "table_info",
    "table_xinfo",
    "table_list",
    "index_list",
    "index_info",
    "index_xinfo",
    "foreign_key_list",
    "foreign_key_check",
    "integrity_check",
    "quick_check",
];

/// What an agent's SQLite connection hides (1.7.0): sensitive columns read as NULL (marked,
/// and generated columns computed from them), and tables it may not read at all (FTS indexes
/// over sensitive data and their shadow tables).
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct AgentGuard {
    /// `(table, column)`.
    pub hidden: Vec<(String, String)>,
    pub blocked: Vec<String>,
}

impl AgentGuard {
    pub(crate) fn lower(self) -> Self {
        Self {
            hidden: self
                .hidden
                .into_iter()
                .map(|(t, c)| (t.to_lowercase(), c.to_lowercase()))
                .collect(),
            blocked: self.blocked.into_iter().map(|t| t.to_lowercase()).collect(),
        }
    }
}

pub(crate) fn agent_authorizer(
    ctx: rusqlite::hooks::AuthContext<'_>,
    guard: &AgentGuard,
) -> rusqlite::hooks::Authorization {
    use rusqlite::hooks::{AuthAction as A, Authorization};
    match ctx.action {
        A::Read {
            table_name,
            column_name,
        } => {
            let table = table_name.to_lowercase();
            if guard.blocked.contains(&table) {
                return Authorization::Deny;
            }
            let column = column_name.to_lowercase();
            let sensitive = guard
                .hidden
                .iter()
                .any(|(t, c)| *t == table && *c == column);
            if sensitive {
                Authorization::Ignore
            } else {
                Authorization::Allow
            }
        }
        A::Select | A::Recursive => Authorization::Allow,
        A::Function { function_name } => {
            let f = function_name.to_ascii_lowercase();
            if [
                "load_extension",
                "readfile",
                "writefile",
                "edit",
                "fts3_tokenizer",
                "zipfile",
                "sqlar_compress",
                "sqlar_uncompress",
                "lsdir",
                "fsdir",
            ]
            .contains(&f.as_str())
            {
                Authorization::Deny
            } else {
                Authorization::Allow
            }
        }
        A::Pragma {
            pragma_name,
            pragma_value,
        } => {
            let name = pragma_name.to_ascii_lowercase();
            let ok = match pragma_value {
                None => AGENT_PRAGMAS.contains(&name.as_str()),
                Some(_) => AGENT_ARG_PRAGMAS.contains(&name.as_str()),
            };
            if ok {
                Authorization::Allow
            } else {
                Authorization::Deny
            }
        }
        _ => Authorization::Deny,
    }
}

/// Opens a database file, also one whose path is too long for SQLite's usual way on Windows.
/// Every place that opens a user's file goes through here.
pub fn open_connection(path: &Path, flags: OpenFlags) -> rusqlite::Result<Connection> {
    let conn = match crate::platform::sqlite_long_path(path) {
        Some((path, vfs)) => Connection::open_with_flags_and_vfs(path, flags, vfs),
        None => Connection::open_with_flags(path, flags),
    }?;
    register_fold(&conn)?;
    Ok(conn)
}

/// 1.17.0: `dbc_fold(x)`, Unicode lower case (SQLite's own `lower()` only knows A–Z). Find in
/// Database compares without case with it, and the table filter a result opens with uses it
/// too, so it is on every connection. Text in, text out; NULL stays NULL; a blob that isn't
/// UTF-8 is NULL.
///
/// Only in statements run directly (`SQLITE_DIRECTONLY`): an index, a generated
/// column or a CHECK with it is refused when created; a view, a trigger or a DEFAULT with it is
/// created but refused whenever it runs (SQLite checks those then), here and in other tools.
pub fn register_fold(conn: &Connection) -> rusqlite::Result<()> {
    use rusqlite::functions::FunctionFlags;
    use rusqlite::types::ValueRef;
    conn.create_scalar_function(
        "dbc_fold",
        1,
        FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC | FunctionFlags::SQLITE_DIRECTONLY,
        |ctx| {
            Ok(match ctx.get_raw(0) {
                ValueRef::Null => None,
                ValueRef::Integer(i) => Some(i.to_string()),
                ValueRef::Real(f) => Some(format!("{f:?}")),
                ValueRef::Text(t) | ValueRef::Blob(t) => std::str::from_utf8(t).ok().map(str::to_lowercase),
            })
        },
    )
}

fn open_file(path: &str) -> DbResult<Connection> {
    if !Path::new(path).is_file() {
        return Err(DbError::connection(tr!(
            DRIVERS_DATABASE_FILE_NOT_FOUND_PATH,
            path
        )));
    }
    let flags = OpenFlags::SQLITE_OPEN_READ_WRITE
        | OpenFlags::SQLITE_OPEN_URI
        | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = open_connection(Path::new(path), flags).map_err(|e| {
        DbError::connection(tr!(DRIVERS_CANT_OPEN_DATABASE_FILE_PATH, path))
            .with_detail(e.to_string())
    })?;
    // Another tab may be writing; wait a bit instead of failing with "database is locked".
    conn.busy_timeout(Duration::from_secs(5)).map_err(map_err)?;
    // Opening is lazy: read the schema now so a non-SQLite file fails here, not later.
    conn.query_row("SELECT count(*) FROM sqlite_master", [], |r| {
        r.get::<_, i64>(0)
    })
    .map_err(|e| match e.sqlite_error_code() {
        Some(rusqlite::ErrorCode::NotADatabase) => {
            DbError::connection(tr!(DRIVERS_FILE_ISNT_SQLITE_DATABASE_PATH, path))
        }
        // 1.15.0: another program holds the file (BUSY / LOCKED after the busy timeout). Not a
        // connection failure: no network advice; the code and extended code say "locked".
        Some(rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked) => busy_error(path, e),
        _ => DbError::connection(tr!(DRIVERS_CANT_READ_DATABASE_FILE_PATH, path))
            .with_detail(e.to_string()),
    })?;
    Ok(conn)
}

/// The file is held by another program (SQLITE_BUSY / SQLITE_LOCKED when opening): a "locked"
/// error, with the same code and extended code a query would get, so it is explained as a lock.
fn busy_error(path: &str, e: rusqlite::Error) -> DbError {
    let original = map_err(e);
    let mut out = DbError::query(tr!(DRIVERS_DATABASE_FILE_BUSY_PATH, path)).with_detail(original.message.clone());
    out.code = original.code;
    out.data = original.data;
    out.with_hint(trs!(DRIVERS_DATABASE_LOCKED_ANOTHER_CONNECTION_MAYBE))
}

pub(crate) fn map_err(e: rusqlite::Error) -> DbError {
    match e {
        rusqlite::Error::SqliteFailure(err, msg) => {
            let mut out = DbError::query(msg.unwrap_or_else(|| err.to_string()));
            out.code = sqlite_code_name(err.code).map(str::to_owned);
            // 1.15.0: the extended result code (SQLITE_CONSTRAINT_UNIQUE…) for the plain-words
            // explanation, which goes by codes, not by the message text.
            out.data = Some(Box::new(serde_json::json!({ "sqliteExtended": err.extended_code })));
            if err.code == rusqlite::ErrorCode::DatabaseBusy {
                out = out.with_hint(trs!(DRIVERS_DATABASE_LOCKED_ANOTHER_CONNECTION_MAYBE));
            }
            out
        }
        rusqlite::Error::SqlInputError {
            error, msg, offset, sql,
        } => {
            let mut out = DbError::query(msg);
            out.data = Some(Box::new(serde_json::json!({ "sqliteExtended": error.extended_code })));
            // SQLite reports a byte offset; the UI wants a 1-based character position.
            let byte = (offset.max(0) as usize).min(sql.len());
            let chars = sql.char_indices().take_while(|(i, _)| *i < byte).count();
            out.position = Some(chars as u32 + 1);
            out
        }
        rusqlite::Error::MultipleStatement => {
            DbError::query(trs!(DRIVERS_ONLY_ONE_STATEMENT_CAN_RUN))
                .with_hint(trs!(DRIVERS_WHEN_SEVERAL_STATEMENTS_SELECTED_EDITOR))
        }
        other => DbError::query(other.to_string()),
    }
}

/// SQLite's own names for the primary result codes worth showing; generic
/// `SQLITE_ERROR` is omitted because the message already says everything.
fn sqlite_code_name(code: rusqlite::ErrorCode) -> Option<&'static str> {
    use rusqlite::ErrorCode as C;
    Some(match code {
        C::ConstraintViolation => "SQLITE_CONSTRAINT",
        C::DatabaseBusy => "SQLITE_BUSY",
        C::DatabaseLocked => "SQLITE_LOCKED",
        C::ReadOnly => "SQLITE_READONLY",
        C::DatabaseCorrupt => "SQLITE_CORRUPT",
        C::DiskFull => "SQLITE_FULL",
        C::CannotOpen => "SQLITE_CANTOPEN",
        C::TypeMismatch => "SQLITE_MISMATCH",
        C::TooBig => "SQLITE_TOOBIG",
        C::PermissionDenied => "SQLITE_PERM",
        C::OperationInterrupted => "SQLITE_INTERRUPT",
        C::SystemIoFailure => "SQLITE_IOERR",
        C::NotADatabase => "SQLITE_NOTADB",
        _ => return None,
    })
}

fn to_cell(v: ValueRef<'_>) -> Cell {
    match v {
        ValueRef::Null => Cell::Null,
        ValueRef::Integer(i) => Cell::Text(i.to_string()),
        // Debug keeps "1.0" (not "1") and uses exponents for huge/tiny values.
        ValueRef::Real(f) => Cell::Text(format!("{f:?}")),
        ValueRef::Text(t) => Cell::Text(String::from_utf8_lossy(t).into_owned()),
        ValueRef::Blob(b) => Cell::blob(b),
    }
}

/// Tracks the storage classes seen per column to classify untyped expression columns.
#[derive(Clone, Copy, Default)]
struct Seen {
    numeric: bool,
    other: bool,
    blob: bool,
}

fn column_metas(stmt: &rusqlite::Statement<'_>) -> Vec<ColumnMeta> {
    stmt.columns()
        .zip(stmt.columns_with_metadata())
        .map(|(c, m)| {
            let origin = match (m.database_name(), m.table_name(), m.origin_name()) {
                (Some(db), Some(table), Some(column)) => Some(ColumnOrigin {
                    database: Some(db.to_owned()),
                    table: Some(table.to_owned()),
                    column: Some(column.to_owned()),
                    ..Default::default()
                }),
                _ => None,
            };
            ColumnMeta::new(c.name(), c.decl_type().unwrap_or("")).with_origin(origin)
        })
        .collect()
}

/// Reads up to `max` rows. Returns the rows and whether at least one more row exists.
fn read_rows(
    rows: &mut rusqlite::Rows<'_>,
    columns: &mut [ColumnMeta],
    max: usize,
) -> DbResult<(Vec<Vec<Cell>>, bool)> {
    let n = columns.len();
    let mut seen = vec![Seen::default(); n];
    let mut out = Vec::with_capacity(max.min(1024));
    let mut has_more = false;
    while let Some(row) = rows.next().map_err(map_err)? {
        if out.len() == max {
            has_more = true;
            break;
        }
        let mut cells = Vec::with_capacity(n);
        for (i, s) in seen.iter_mut().enumerate() {
            let v = row.get_ref(i).map_err(map_err)?;
            match v {
                ValueRef::Integer(_) | ValueRef::Real(_) => s.numeric = true,
                ValueRef::Text(_) => s.other = true,
                ValueRef::Blob(_) => s.blob = true,
                ValueRef::Null => {}
            }
            cells.push(to_cell(v));
        }
        out.push(cells);
    }
    for (col, s) in columns.iter_mut().zip(seen) {
        if col.type_name.is_empty() {
            col.kind = match (s.numeric, s.other, s.blob) {
                (true, false, false) => ValueKind::Number,
                (false, false, true) => ValueKind::Binary,
                (false, true, false) => ValueKind::Text,
                _ => ValueKind::Other,
            };
        }
    }
    Ok((out, has_more))
}

/// An agent's connection reads marked columns as NULL (`SQLITE_IGNORE`), and such a NULL has
/// no origin: through a view (`CREATE VIEW v AS SELECT * FROM users`) nothing would tell the
/// column was hidden. The origins `sql` has without that, from preparing it (never run) with
/// marked columns readable; the agent's authorizer is back before this returns (or the
/// connection is closed). `None`: not an agent's connection, nothing marked, or it doesn't
/// prepare.
fn agent_origins(st: &mut State, sql: &str) -> DbResult<Option<Vec<Option<ColumnOrigin>>>> {
    let Some(guard) = st.agent.clone().filter(|g| !g.hidden.is_empty()) else { return Ok(None) };
    let Some(conn) = st.conn.as_mut() else { return Ok(None) };
    let open = AgentGuard { hidden: Vec::new(), blocked: guard.blocked.clone() };
    if conn.authorizer(Some(move |ctx: rusqlite::hooks::AuthContext<'_>| agent_authorizer(ctx, &open))).is_err() {
        st.conn = None;
        return Err(DbError::connection(trs!(DRIVERS_CONNECTION_CLOSED)));
    }
    let origins = conn
        .prepare(sql)
        .ok()
        .map(|stmt| column_metas(&stmt).into_iter().map(|c| c.origin).collect());
    if conn.authorizer(Some(move |ctx: rusqlite::hooks::AuthContext<'_>| agent_authorizer(ctx, &guard))).is_err() {
        st.conn = None;
        return Err(DbError::connection(trs!(DRIVERS_CONNECTION_CLOSED)));
    }
    Ok(origins)
}

/// [`agent_origins`] for the columns that have none.
fn fill_origins(columns: &mut [ColumnMeta], origins: Option<Vec<Option<ColumnOrigin>>>) {
    let Some(origins) = origins.filter(|o| o.len() == columns.len()) else { return };
    for (c, o) in columns.iter_mut().zip(origins) {
        if c.origin.is_none() {
            c.origin = o;
        }
    }
}

fn execute_blocking(
    st: &mut State,
    sql: &str,
    params: Vec<rusqlite::types::Value>,
    max_rows: usize,
) -> DbResult<QueryResult> {
    st.pending = None;
    let origins = agent_origins(st, sql)?;
    let conn = st.conn()?;
    let mut stmt = conn.prepare(sql).map_err(map_err)?;

    if stmt.column_count() == 0 {
        let before = conn.total_changes();
        let changed = stmt
            .execute(rusqlite::params_from_iter(params.iter()))
            .map_err(map_err)? as u64;
        let delta = conn.total_changes() - before;
        let is_dml = matches!(
            leading_keyword(sql).as_str(),
            "INSERT" | "UPDATE" | "DELETE" | "REPLACE" | "WITH"
        );
        return Ok(QueryResult {
            rows_affected: (is_dml || delta > 0).then_some(changed),
            is_query: false,
            ..Default::default()
        });
    }

    let readonly = stmt.readonly();
    let mut columns = column_metas(&stmt);
    fill_origins(&mut columns, origins);
    let mut rows = stmt
        .query(rusqlite::params_from_iter(params.iter()))
        .map_err(map_err)?;
    let (data, more) = read_rows(&mut rows, &mut columns, max_rows)?;
    let mut result = QueryResult {
        columns,
        rows: data,
        is_query: true,
        ..Default::default()
    };
    if readonly {
        result.has_more = more;
        drop(rows);
        drop(stmt);
        if more {
            st.pending = Some(Pending {
                sql: sql.to_owned(),
                params,
                offset: result.rows.len(),
            });
        }
    } else {
        // e.g. INSERT ... RETURNING: run to completion, it must not be re-executed.
        while rows.next().map_err(map_err)?.is_some() {}
        drop(rows);
        drop(stmt);
        result.rows_affected = Some(conn.changes());
        if more {
            result.message = Some(tr!(DRIVERS_SHOWING_ONLY_FIRST_MAX_ROWS_RETURNED, max_rows));
            result.capped = true;
        }
    }
    Ok(result)
}

fn raw_value(v: ValueRef<'_>) -> RawValue {
    match v {
        ValueRef::Null => RawValue::Null,
        ValueRef::Integer(i) => RawValue::Int(i),
        ValueRef::Real(f) => RawValue::Real(f),
        ValueRef::Text(t) => RawValue::Text(String::from_utf8_lossy(t).into_owned()),
        ValueRef::Blob(b) => RawValue::Bytes(b.to_vec()),
    }
}

/// [`RelationalConnection::stream_rows`] on the blocking thread.
fn stream_blocking(st: &mut State, sql: &str, tx: &RowSender) -> DbResult<u64> {
    st.pending = None;
    let conn = st.conn()?;
    let mut stmt = conn.prepare(sql).map_err(map_err)?;
    let n = stmt.column_count();
    if n == 0 {
        return Err(DbError::query(trs!(
            DRIVERS_STATEMENT_RETURNS_NO_RESULT_SET
        )));
    }
    if tx
        .blocking_send(RowBatch::Columns(column_metas(&stmt)))
        .is_err()
    {
        return Ok(0);
    }
    let mut rows = stmt.query([]).map_err(map_err)?;
    let mut batch = Vec::with_capacity(STREAM_BATCH);
    let mut sent = 0u64;
    while let Some(row) = rows.next().map_err(map_err)? {
        let mut values = Vec::with_capacity(n);
        for i in 0..n {
            values.push(raw_value(row.get_ref(i).map_err(map_err)?));
        }
        batch.push(values);
        if batch.len() == STREAM_BATCH {
            sent += batch.len() as u64;
            let full = std::mem::replace(&mut batch, Vec::with_capacity(STREAM_BATCH));
            if tx.blocking_send(RowBatch::Rows(full)).is_err() {
                return Ok(sent);
            }
        }
    }
    if !batch.is_empty() {
        sent += batch.len() as u64;
        let _ = tx.blocking_send(RowBatch::Rows(batch));
    }
    Ok(sent)
}

fn fetch_more_blocking(st: &mut State, max_rows: usize) -> DbResult<QueryResult> {
    let pending = st
        .pending
        .take()
        .ok_or_else(|| DbError::query(trs!(DRIVERS_THERE_NO_MORE_RESULTS_LOAD)))?;
    let origins = agent_origins(st, &pending.sql)?;
    let conn = st.conn()?;
    let mut stmt = conn.prepare(&pending.sql).map_err(map_err)?;
    let mut columns = column_metas(&stmt);
    fill_origins(&mut columns, origins);
    let mut rows = stmt
        .query(rusqlite::params_from_iter(pending.params.iter()))
        .map_err(map_err)?;
    for _ in 0..pending.offset {
        if rows.next().map_err(map_err)?.is_none() {
            break;
        }
    }
    let (data, more) = read_rows(&mut rows, &mut columns, max_rows)?;
    drop(rows);
    drop(stmt);
    if more {
        st.pending = Some(Pending {
            offset: pending.offset + data.len(),
            sql: pending.sql,
            params: pending.params,
        });
    }
    Ok(QueryResult {
        columns,
        rows: data,
        has_more: more,
        is_query: true,
        ..Default::default()
    })
}

fn qualified(table: &TableRef) -> String {
    format!(
        "{}.{}",
        quote_ident(&table.database, '"'),
        quote_ident(&table.name, '"')
    )
}

#[async_trait]
impl DatabaseConnection for SqliteConnection {
    async fn server_version(&self) -> DbResult<String> {
        self.run(|st| {
            let v: String = st
                .conn()?
                .query_row("SELECT sqlite_version()", [], |r| r.get(0))
                .map_err(map_err)?;
            Ok(format!("SQLite {v}"))
        })
        .await
    }

    async fn ping(&self) -> DbResult<()> {
        self.run(|st| {
            st.conn()?
                .query_row("SELECT 1", [], |_| Ok(()))
                .map_err(map_err)
        })
        .await
    }

    async fn list_databases(&self) -> DbResult<Vec<String>> {
        self.run(|st| {
            let conn = st.conn()?;
            let mut stmt = conn.prepare("PRAGMA database_list").map_err(map_err)?;
            let names = stmt
                .query_map([], |r| r.get::<_, String>(1))
                .map_err(map_err)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(map_err)?;
            Ok(names.into_iter().filter(|n| n != "temp").collect())
        })
        .await
    }

    async fn close(&self) -> DbResult<()> {
        self.run(|st| {
            st.pending = None;
            if let Some(conn) = st.conn.take() {
                conn.close().map_err(|(_, e)| map_err(e))?;
            }
            Ok(())
        })
        .await
    }
}

#[async_trait]
impl RelationalConnection for SqliteConnection {
    async fn list_schemas(&self, _database: &str) -> DbResult<Vec<String>> {
        Ok(Vec::new())
    }

    async fn list_tables(&self, database: &str, _schema: Option<&str>) -> DbResult<Vec<TableInfo>> {
        let sql = format!(
            "SELECT name, type FROM {}.sqlite_master \
             WHERE type IN ('table', 'view') AND name NOT LIKE 'sqlite\\_%' ESCAPE '\\' \
             ORDER BY name COLLATE NOCASE",
            quote_ident(database, '"')
        );
        self.run(move |st| {
            let conn = st.conn()?;
            let mut stmt = conn.prepare(&sql).map_err(map_err)?;
            let rows = stmt
                .query_map([], |r| {
                    let name: String = r.get(0)?;
                    let kind: String = r.get(1)?;
                    Ok(TableInfo {
                        name,
                        kind: if kind == "view" {
                            TableKind::View
                        } else {
                            TableKind::Table
                        },
                    })
                })
                .map_err(map_err)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(map_err)?;
            Ok(rows)
        })
        .await
    }

    async fn list_columns(&self, table: &TableRef) -> DbResult<Vec<ColumnInfo>> {
        let sql = format!(
            "SELECT name, type, \"notnull\", dflt_value, pk FROM pragma_table_info({}, {})",
            quote_literal(&table.name),
            quote_literal(&table.database)
        );
        self.run(move |st| {
            let conn = st.conn()?;
            let mut stmt = conn.prepare(&sql).map_err(map_err)?;
            let cols = stmt
                .query_map([], |r| {
                    Ok(ColumnInfo {
                        name: r.get(0)?,
                        type_name: r.get(1)?,
                        nullable: r.get::<_, i64>(2)? == 0,
                        default_value: r.get(3)?,
                        primary_key: r.get::<_, i64>(4)? > 0,
                    })
                })
                .map_err(map_err)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(map_err)?;
            Ok(cols)
        })
        .await
    }

    async fn completion_schema(&self, database: &str) -> DbResult<Vec<CompletionTable>> {
        let sql = format!(
            "SELECT m.name, p.name FROM {db}.sqlite_master AS m \
             JOIN pragma_table_info(m.name, {lit}) AS p \
             WHERE m.type IN ('table', 'view') AND m.name NOT LIKE 'sqlite\\_%' ESCAPE '\\' \
             ORDER BY m.name, p.cid",
            db = quote_ident(database, '"'),
            lit = quote_literal(database)
        );
        self.run(move |st| {
            let conn = st.conn()?;
            let mut stmt = conn.prepare(&sql).map_err(map_err)?;
            let mut rows = stmt.query([]).map_err(map_err)?;
            let mut out: Vec<CompletionTable> = Vec::new();
            while let Some(r) = rows.next().map_err(map_err)? {
                let table: String = r.get(0).map_err(map_err)?;
                let column: String = r.get(1).map_err(map_err)?;
                match out.last_mut() {
                    Some(t) if t.name == table => t.columns.push(column),
                    _ => out.push(CompletionTable {
                        schema: None,
                        name: table,
                        columns: vec![column],
                    }),
                }
            }
            Ok(out)
        })
        .await
    }

    async fn fetch_page(&self, req: &PageRequest) -> DbResult<QueryResult> {
        let order = req.order_by('"', |desc| if desc { "DESC" } else { "ASC" });
        let limit = req.limit.max(1) as usize;
        let rowid = req
            .rowid
            .clone()
            .filter(|r| ROWID_NAMES.contains(&r.as_str()));
        let sql = format!(
            "SELECT {}* FROM {}{}{order} LIMIT {} OFFSET {}",
            rowid
                .as_deref()
                .map(|r| format!("{r}, "))
                .unwrap_or_default(),
            qualified(&req.table),
            where_clause(req.filter.as_deref())?,
            limit + 1,
            req.offset
        );
        self.run(move |st| {
            let conn = st.conn()?;
            let mut stmt = conn.prepare(&sql).map_err(map_err)?;
            let mut columns = column_metas(&stmt);
            let mut rows = stmt.query([]).map_err(map_err)?;
            let (mut data, more) = read_rows(&mut rows, &mut columns, limit)?;
            let row_ids = rowid.is_some().then(|| {
                columns.remove(0);
                data.iter_mut()
                    .map(|r| match r.remove(0) {
                        Cell::Text(t) => t,
                        _ => String::new(),
                    })
                    .collect()
            });
            Ok(QueryResult {
                columns,
                rows: data,
                has_more: more,
                is_query: true,
                row_ids,
                ..Default::default()
            })
        })
        .await
    }

    async fn count_rows(&self, table: &TableRef, filter: Option<&str>) -> DbResult<u64> {
        let sql = format!(
            "SELECT count(*) FROM {}{}",
            qualified(table),
            where_clause(filter)?
        );
        self.run(move |st| {
            let n: i64 = st
                .conn()?
                .query_row(&sql, [], |r| r.get(0))
                .map_err(map_err)?;
            Ok(n.max(0) as u64)
        })
        .await
    }

    async fn table_meta(&self, table: &TableRef) -> DbResult<TableMeta> {
        let table = table.clone();
        self.run(move |st| table_meta_blocking(st.conn()?, &table))
            .await
    }

    async fn query_shape(&self, sql: &str) -> DbResult<QueryShape> {
        let sql = statement_body(sql).to_owned();
        self.run(move |st| {
            let conn = st
                .conn
                .as_mut()
                .ok_or_else(|| DbError::connection(trs!(DRIVERS_CONNECTION_CLOSED)))?;
            query_shape_blocking(conn, &sql)
        })
        .await
    }

    /// One prepared statement, run once per row on the connection's thread.
    async fn bulk_insert(
        &self,
        table: &str,
        columns: &[String],
        rows: Vec<Vec<Param>>,
    ) -> DbResult<u64> {
        let sql = format!(
            "INSERT INTO {table} ({}) VALUES ({})",
            columns.join(", "),
            vec!["?"; columns.len().max(1)].join(", ")
        );
        let in_tx = self.in_tx.clone();
        self.run(move |st| {
            st.pending = None;
            let conn = st.conn()?;
            let r = (|| {
                let mut stmt = conn.prepare_cached(&sql).map_err(map_err)?;
                let mut n = 0u64;
                for row in &rows {
                    stmt.execute(rusqlite::params_from_iter(sqlite_values(row)))
                        .map_err(map_err)?;
                    n += 1;
                }
                Ok(n)
            })();
            in_tx.store(!conn.is_autocommit(), Ordering::SeqCst);
            r
        })
        .await
    }

    async fn exec_params(&self, sql: &str, params: Vec<Param>) -> DbResult<ParamResult> {
        let sql = sql.to_owned();
        let in_tx = self.in_tx.clone();
        self.run(move |st| {
            st.pending = None;
            let conn = st.conn()?;
            let r = exec_params_blocking(conn, &sql, &params);
            in_tx.store(!conn.is_autocommit(), Ordering::SeqCst);
            r
        })
        .await
    }

    async fn execute(&self, sql: &str, max_rows: usize) -> DbResult<Vec<QueryResult>> {
        let sql = sql.to_owned();
        let in_tx = self.in_tx.clone();
        let result = self
            .run(move |st| {
                let r = execute_blocking(st, &sql, Vec::new(), max_rows);
                // Also after an error: SQLite rolls back by itself on some (SQLITE_FULL, …).
                if let Ok(c) = st.conn() {
                    in_tx.store(!c.is_autocommit(), Ordering::SeqCst);
                }
                r
            })
            .await?;
        Ok(vec![result])
    }

    async fn execute_params(
        &self,
        sql: &str,
        params: Vec<Param>,
        max_rows: usize,
    ) -> DbResult<Vec<QueryResult>> {
        let sql = sql.to_owned();
        let values = sqlite_values(&params);
        let in_tx = self.in_tx.clone();
        let result = self
            .run(move |st| {
                let r = execute_blocking(st, &sql, values, max_rows);
                if let Ok(c) = st.conn() {
                    in_tx.store(!c.is_autocommit(), Ordering::SeqCst);
                }
                r
            })
            .await?;
        Ok(vec![result])
    }

    async fn fetch_more(&self, max_rows: usize) -> DbResult<QueryResult> {
        self.run(move |st| fetch_more_blocking(st, max_rows)).await
    }

    async fn stream_rows(&self, sql: &str, tx: RowSender) -> DbResult<u64> {
        let sql = sql.to_owned();
        self.run(move |st| stream_blocking(st, &sql, &tx)).await
    }

    async fn cancel(&self) -> DbResult<bool> {
        // Always interrupt: a no-op when nothing runs, and `running` may already be clear on
        // this side while a worker thread is still busy.
        let was = self.running.load(Ordering::SeqCst);
        self.interrupt.interrupt();
        Ok(was)
    }

    fn tx_status(&self) -> TxStatus {
        if self.in_tx.load(Ordering::SeqCst) {
            TxStatus::Active
        } else {
            TxStatus::Idle
        }
    }

    async fn alive(&self) -> bool {
        true
    }
}

/// [`QueryShape`] of one statement: `EXPLAIN QUERY PLAN` says whether result sets are
/// combined, the bytecode how often each table is read, the authorizer which tables are read
/// through a view. Preparing never runs the statement; more than one statement is refused.
fn query_shape_blocking(conn: &mut Connection, sql: &str) -> DbResult<QueryShape> {
    let via_view = Arc::new(std::sync::Mutex::new(std::collections::HashSet::new()));
    let seen = via_view.clone();
    conn.authorizer(Some(move |ctx: rusqlite::hooks::AuthContext<'_>| {
        if let (rusqlite::hooks::AuthAction::Read { table_name, .. }, Some(_)) =
            (&ctx.action, ctx.accessor)
        {
            let db = ctx.database_name.unwrap_or("main").to_owned();
            seen.lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert((db, (*table_name).to_owned()));
        }
        rusqlite::hooks::Authorization::Allow
    }))
    .map_err(map_err)?;
    let details: DbResult<Vec<String>> = (|| {
        let mut stmt = conn
            .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
            .map_err(map_err)?;
        let rows = stmt
            .query_map([], |r| r.get::<_, String>(3))
            .map_err(map_err)?;
        rows.collect::<Result<_, _>>().map_err(map_err)
    })();
    let _ = conn
        .authorizer(None::<fn(rusqlite::hooks::AuthContext<'_>) -> rusqlite::hooks::Authorization>);
    let details = details?;

    let ops: Vec<result_edit::Op> = {
        let mut stmt = conn.prepare(&format!("EXPLAIN {sql}")).map_err(map_err)?;
        let rows = stmt
            .query_map([], |r| {
                Ok(result_edit::Op {
                    opcode: r.get(1)?,
                    p1: r.get(2)?,
                    p2: r.get(3)?,
                    p3: r.get(4)?,
                    p4: r
                        .get::<_, Option<String>>(5)
                        .unwrap_or(None)
                        .unwrap_or_default(),
                })
            })
            .map_err(map_err)?;
        rows.collect::<Result<_, _>>().map_err(map_err)?
    };
    // Root page of every table and index → its table, per attached database.
    let mut roots = result_edit::RootPages::new();
    let dbs: Vec<(i64, String)> = {
        let mut stmt = conn
            .prepare("SELECT seq, name FROM pragma_database_list")
            .map_err(map_err)?;
        let rows = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .map_err(map_err)?;
        rows.collect::<Result<_, _>>().map_err(map_err)?
    };
    for (seq, db) in dbs {
        let sql = format!(
            "SELECT tbl_name, rootpage FROM {}.sqlite_schema WHERE rootpage > 0",
            quote_ident(&db, '"')
        );
        let mut stmt = conn.prepare(&sql).map_err(map_err)?;
        let rows = stmt
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))
            .map_err(map_err)?;
        for row in rows {
            let (table, page) = row.map_err(map_err)?;
            roots.insert((seq, page), (db.clone(), table));
        }
    }
    let reads = result_edit::sqlite_reads(&ops, &roots);
    let via_view = std::mem::take(&mut *via_view.lock().unwrap_or_else(|e| e.into_inner()));
    Ok(QueryShape {
        total: reads.values().sum(),
        reads,
        compound: result_edit::sqlite_compound(&details),
        via_view,
    })
}

fn quote_literal(s: &str) -> String {
    quote_ident(s, '\'')
}

/// Names that select a rowid table's rowid, unless a column has taken them.
const ROWID_NAMES: [&str; 3] = ["rowid", "_rowid_", "oid"];

fn table_meta_blocking(conn: &Connection, t: &TableRef) -> DbResult<TableMeta> {
    use rusqlite::OptionalExtension;
    let (kind, without_rowid): (String, bool) = conn
        .query_row(
            "SELECT type, wr FROM pragma_table_list WHERE schema = ?1 AND name = ?2",
            [&t.database, &t.name],
            |r| Ok((r.get(0)?, r.get::<_, i64>(1)? != 0)),
        )
        .optional()
        .map_err(map_err)?
        .ok_or_else(|| {
            DbError::query(tr!(DRIVERS_TABLE_NAME_NOT_FOUND, name = t.name))
                .with_hint(trs!(DRIVERS_TABLE_MAY_HAVE_BEEN_DELETED))
        })?;
    let object = match kind.as_str() {
        "view" => ObjectKind::View,
        "virtual" => ObjectKind::VirtualTable,
        _ => ObjectKind::Table,
    };

    // hidden: 1 = hidden column of a virtual table (not in SELECT *), 2 / 3 = generated.
    let mut stmt = conn
        .prepare(
            "SELECT name, type, \"notnull\", dflt_value, pk, hidden \
             FROM pragma_table_xinfo(?1, ?2) WHERE hidden <> 1 ORDER BY cid",
        )
        .map_err(map_err)?;
    let rows: Vec<(String, String, bool, Option<String>, i64, i64)> = stmt
        .query_map([&t.name, &t.database], |r| {
            Ok((
                r.get(0)?,
                r.get::<_, Option<String>>(1)?.unwrap_or_default(),
                r.get::<_, i64>(2)? != 0,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
            ))
        })
        .map_err(map_err)?
        .collect::<Result<_, _>>()
        .map_err(map_err)?;
    drop(stmt);

    let mut pk: Vec<(i64, String)> = rows
        .iter()
        .filter(|r| r.4 > 0)
        .map(|r| (r.4, r.0.clone()))
        .collect();
    pk.sort();
    let primary: Vec<String> = pk.into_iter().map(|(_, n)| n).collect();
    // `INTEGER PRIMARY KEY` of a rowid table is the rowid: filled in when left out.
    let rowid_alias = (!without_rowid && object == ObjectKind::Table && primary.len() == 1)
        .then(|| {
            rows.iter()
                .find(|r| r.0 == primary[0] && r.1.eq_ignore_ascii_case("INTEGER"))
        })
        .flatten()
        .map(|r| r.0.clone());

    let columns = rows
        .iter()
        .map(|(name, ty, not_null, default, _, hidden)| {
            edit::classify(
                DbKind::Sqlite,
                RawColumn {
                    name: name.clone(),
                    type_name: ty.clone(),
                    base: ty.clone(),
                    nullable: !not_null && rowid_alias.as_deref() != Some(name),
                    default: default.clone(),
                    auto: rowid_alias.as_deref() == Some(name),
                    generated: *hidden == 2 || *hidden == 3,
                    ..Default::default()
                },
            )
        })
        .collect::<Vec<_>>();

    // Unique indexes (constraints included) without expressions or WHERE.
    let mut uniques = Vec::new();
    if object == ObjectKind::Table {
        let mut stmt = conn
            .prepare("SELECT name FROM pragma_index_list(?1, ?2) WHERE \"unique\" AND NOT partial ORDER BY seq")
            .map_err(map_err)?;
        let names: Vec<String> = stmt
            .query_map([&t.name, &t.database], |r| r.get(0))
            .map_err(map_err)?
            .collect::<Result<_, _>>()
            .map_err(map_err)?;
        drop(stmt);
        for name in names {
            let mut stmt = conn
                .prepare("SELECT name FROM pragma_index_info(?1, ?2) ORDER BY seqno")
                .map_err(map_err)?;
            let cols: Vec<Option<String>> = stmt
                .query_map([&name, &t.database], |r| r.get(0))
                .map_err(map_err)?
                .collect::<Result<_, _>>()
                .map_err(map_err)?;
            if let Some(columns) = cols.into_iter().collect::<Option<Vec<_>>>() {
                uniques.push(UniqueIndex { name, columns });
            }
        }
    }
    let rowid = (object != ObjectKind::View && !without_rowid)
        .then(|| {
            ROWID_NAMES
                .iter()
                .find(|n| !rows.iter().any(|r| r.0.eq_ignore_ascii_case(n)))
                .map(|n| n.to_string())
        })
        .flatten();
    Ok(edit::table_meta(
        object,
        t,
        columns,
        primary,
        uniques,
        rowid,
        DbKind::Sqlite,
    ))
}

fn sqlite_values(params: &[Param]) -> Vec<rusqlite::types::Value> {
    use rusqlite::types::Value;
    params
        .iter()
        .map(|p| match p {
            Param::Null => Value::Null,
            Param::Text(s) => Value::Text(s.clone()),
            Param::Int(i) => Value::Integer(*i),
            Param::UInt(u) => i64::try_from(*u)
                .map(Value::Integer)
                .unwrap_or_else(|_| Value::Text(u.to_string())),
            Param::Float(f) => Value::Real(f64::from(*f)),
            Param::Double(f) => Value::Real(*f),
            Param::Bytes(b) => Value::Blob(b.clone()),
        })
        .collect()
}

fn exec_params_blocking(conn: &Connection, sql: &str, params: &[Param]) -> DbResult<ParamResult> {
    let values = sqlite_values(params);
    let mut stmt = conn.prepare(sql).map_err(map_err)?;
    let mut out = ParamResult::default();
    let n = stmt.column_count();
    if n == 0 {
        out.affected = stmt
            .execute(rusqlite::params_from_iter(values))
            .map_err(map_err)? as u64;
        return Ok(out);
    }
    let readonly = stmt.readonly();
    let mut rows = stmt
        .query(rusqlite::params_from_iter(values))
        .map_err(map_err)?;
    while let Some(row) = rows.next().map_err(map_err)? {
        let mut cells = Vec::with_capacity(n);
        for i in 0..n {
            cells.push(to_cell(row.get_ref(i).map_err(map_err)?));
        }
        out.rows.push(cells);
    }
    drop(rows);
    drop(stmt);
    out.affected = if readonly {
        out.rows.len() as u64
    } else {
        conn.changes()
    };
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `dbc_fold()` is the app's, on its own connections only. Used directly, as find
    /// and the table filter do, it works. Creating and using are checked apart:
    /// an index (on an empty table too), a partial index, a generated column or a CHECK with
    /// it is refused when created; a DEFAULT, a view or a trigger with it is created (SQLite
    /// checks those only when they run) and refused each time it is used, here and in any other
    /// tool (`no such function` / `unknown function`), which is why the changelog asks not to.
    #[test]
    fn dbc_fold_is_only_for_statements_run_directly() {
        let c = Connection::open_in_memory().unwrap();
        register_fold(&c).unwrap();
        c.execute_batch("CREATE TABLE t (a TEXT); INSERT INTO t VALUES ('\u{00c4}rger 客户😀'), ('x');").unwrap();
        let n: i64 = c.query_row("SELECT count(*) FROM t WHERE dbc_fold(a) LIKE '%' || dbc_fold('\u{00e4}RGER') || '%'", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 1);
        let folded: String = c.query_row("SELECT dbc_fold('\u{00c4}B 客户😀')", [], |r| r.get(0)).unwrap();
        assert_eq!(folded, "\u{00e4}b 客户😀");
        // (what, made first, created, then used; whether creating it is refused)
        for (what, setup, create, use_it, refused_at_once) in [
            ("index", "CREATE TABLE t1 (a TEXT); INSERT INTO t1 VALUES ('x')", "CREATE INDEX i1 ON t1 (dbc_fold(a))", "SELECT 1", true),
            ("index on an empty table", "CREATE TABLE t2 (a TEXT)", "CREATE INDEX i2 ON t2 (dbc_fold(a))", "INSERT INTO t2 VALUES ('x')", true),
            ("partial index", "CREATE TABLE t3 (a TEXT)", "CREATE INDEX p3 ON t3 (a) WHERE dbc_fold(a) = 'x'", "INSERT INTO t3 VALUES ('x')", true),
            ("generated column", "", "CREATE TABLE g (a TEXT, b TEXT GENERATED ALWAYS AS (dbc_fold(a)))", "INSERT INTO g (a) VALUES ('x')", true),
            ("check", "", "CREATE TABLE k (a TEXT CHECK (dbc_fold(a) = a))", "INSERT INTO k VALUES ('x')", true),
            ("default", "", "CREATE TABLE d (a TEXT DEFAULT (dbc_fold('X')))", "INSERT INTO d DEFAULT VALUES", false),
            ("view", "", "CREATE VIEW v AS SELECT dbc_fold(a) AS f FROM t", "SELECT * FROM v", false),
            ("trigger", "CREATE TABLE l (a TEXT)", "CREATE TRIGGER tr AFTER INSERT ON t BEGIN INSERT INTO l VALUES (dbc_fold(new.a)); END", "INSERT INTO t VALUES ('y')", false),
        ] {
            if !setup.is_empty() {
                c.execute_batch(setup).unwrap();
            }
            let created = c.execute_batch(create);
            if refused_at_once {
                let e = created.expect_err(what);
                assert!(e.to_string().contains("dbc_fold"), "{what}: {e}");
                continue;
            }
            created.unwrap_or_else(|e| panic!("{what}: created, refused only when used: {e}"));
            let e = c.execute_batch(use_it).expect_err(what);
            assert!(e.to_string().contains("dbc_fold"), "{what}: {e}");
            let e = c.execute_batch(use_it).expect_err(what);
            assert!(e.to_string().contains("dbc_fold"), "{what}, used again: {e}");
        }
        // Without the function (another tool): the same file's view, default, trigger fail.
        let file = std::env::temp_dir().join(format!("v117_fold_{}.sqlite", uuid::Uuid::new_v4()));
        c.execute_batch(&format!("VACUUM INTO '{}'", file.display())).unwrap();
        let other = Connection::open(&file).unwrap();
        for use_it in ["SELECT * FROM v", "INSERT INTO d DEFAULT VALUES", "INSERT INTO t VALUES ('z')"] {
            let e = other.execute_batch(use_it).expect_err(use_it);
            let e = e.to_string();
            assert!(e.contains("no such function") || e.contains("unknown function"), "{use_it}: {e}");
        }
        drop(other);
        std::fs::remove_file(&file).unwrap();
        // No index was made with it.
        let left: i64 = c.query_row("SELECT count(*) FROM sqlite_master WHERE sql LIKE '%dbc_fold%' AND type = 'index'", [], |r| r.get(0)).unwrap();
        assert_eq!(left, 0);
    }
    use crate::drivers::SortSpec;

    impl SqliteConnection {
        /// `execute` for one statement: its only result.
        async fn exec_one(&self, sql: &str, max_rows: usize) -> DbResult<QueryResult> {
            let mut sets = RelationalConnection::execute(self, sql, max_rows).await?;
            assert_eq!(sets.len(), 1);
            Ok(sets.pop().unwrap())
        }
    }

    /// A test database in a temporary file, deleted with it.
    struct TestDb {
        conn: SqliteConnection,
        path: std::path::PathBuf,
    }

    impl std::ops::Deref for TestDb {
        type Target = SqliteConnection;
        fn deref(&self) -> &SqliteConnection {
            &self.conn
        }
    }

    impl Drop for TestDb {
        fn drop(&mut self) {
            for suffix in ["", "-journal", "-wal", "-shm"] {
                let mut p = self.path.clone().into_os_string();
                p.push(suffix);
                let _ = std::fs::remove_file(p);
            }
        }
    }

    async fn memory_db() -> TestDb {
        let path = std::env::temp_dir().join(format!("dbclient-{}.sqlite", uuid::Uuid::new_v4()));
        Connection::open(&path)
            .unwrap()
            .execute_batch(
                "CREATE TABLE t (id INTEGER PRIMARY KEY, big INTEGER, price DECIMAL(10,2), \
                   name TEXT, note TEXT, data BLOB, created_at TEXT);
                 INSERT INTO t VALUES (1, 9007199254740993, 19.99, 'a', NULL, x'00ff10', '2024-01-02');
                 INSERT INTO t VALUES (2, -1, 0.1, '', 'x', NULL, NULL);
                 WITH RECURSIVE n(i) AS (SELECT 3 UNION ALL SELECT i + 1 FROM n WHERE i < 2500)
                 INSERT INTO t (id, big, name) SELECT i, i * 1000, 'row ' || i FROM n;
                 CREATE VIEW v AS SELECT id, name FROM t;",
            )
            .unwrap();
        let conn = SqliteConnection::open(path.to_string_lossy().into_owned())
            .await
            .unwrap();
        TestDb { conn, path }
    }

    #[tokio::test]
    async fn values_keep_precision_and_null_vs_empty() {
        let c = memory_db().await;
        let r = c
            .exec_one(
                "SELECT big, price, name, note, data FROM t WHERE id <= 2 ORDER BY id",
                1000,
            )
            .await
            .unwrap();
        assert_eq!(r.rows[0][0], Cell::text("9007199254740993"));
        assert_eq!(r.rows[0][1], Cell::text("19.99"));
        assert_eq!(r.rows[0][3], Cell::Null);
        assert_eq!(r.rows[1][2], Cell::text(""));
        assert_eq!(r.rows[0][4], Cell::blob(&[0x00, 0xff, 0x10]));
        assert_eq!(r.columns[0].kind, ValueKind::Number);
        assert_eq!(r.columns[4].kind, ValueKind::Binary);
        assert!(!r.has_more);
    }

    #[tokio::test]
    async fn select_is_capped_and_fetch_more_continues() {
        let c = memory_db().await;
        let first = c
            .exec_one("SELECT id FROM t ORDER BY id", 1000)
            .await
            .unwrap();
        assert_eq!(first.rows.len(), 1000);
        assert!(first.has_more);
        let second = c.fetch_more(1000).await.unwrap();
        assert_eq!(second.rows[0][0], Cell::text("1001"));
        assert!(second.has_more);
        let third = c.fetch_more(1000).await.unwrap();
        assert_eq!(third.rows.len(), 500);
        assert_eq!(third.rows[499][0], Cell::text("2500"));
        assert!(!third.has_more);
        assert!(c.fetch_more(1000).await.is_err());
    }

    #[tokio::test]
    async fn dml_reports_affected_rows() {
        let c = memory_db().await;
        let r = c
            .exec_one("UPDATE t SET note = 'n' WHERE id > 2400", 1000)
            .await
            .unwrap();
        assert_eq!(r.rows_affected, Some(100));
        assert!(!r.is_query);
        let r = c
            .exec_one("INSERT INTO t (id, name) VALUES (9999, 'new')", 1000)
            .await
            .unwrap();
        assert_eq!(r.rows_affected, Some(1));
        let r = c.exec_one("CREATE TABLE other (x)", 1000).await.unwrap();
        assert_eq!(r.rows_affected, None);
        let r = c
            .exec_one("INSERT INTO other VALUES (1), (2) RETURNING x", 1000)
            .await
            .unwrap();
        assert!(r.is_query);
        assert_eq!(r.rows.len(), 2);
        assert_eq!(r.rows_affected, Some(2));
    }

    #[tokio::test]
    async fn cancel_interrupts_a_running_statement() {
        let c = Arc::new(memory_db().await);
        assert!(!c.cancel().await.unwrap(), "nothing running yet");
        let runner = {
            let c = c.clone();
            crate::i18n::spawn(async move {
                c.exec_one(
                    "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n) \
                     SELECT count(*) FROM n",
                    10,
                )
                .await
            })
        };
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(c.cancel().await.unwrap());
        let err = runner.await.unwrap().unwrap_err();
        assert_eq!(err.code.as_deref(), Some("SQLITE_INTERRUPT"), "{err:?}");
        // The connection is still usable afterwards.
        let r = c.exec_one("SELECT 1", 10).await.unwrap();
        assert_eq!(r.rows[0][0], Cell::text("1"));
    }

    #[tokio::test]
    async fn errors_are_readable() {
        let c = memory_db().await;
        let e = c.exec_one("SELECT * FROM missing", 10).await.unwrap_err();
        assert!(
            e.message.contains("no such table: missing"),
            "{}",
            e.message
        );
        let e = c.exec_one("SELEC 1", 10).await.unwrap_err();
        assert!(e.message.contains("syntax error"), "{}", e.message);
        assert_eq!(e.position, Some(1));
    }

    #[tokio::test]
    async fn metadata_and_pages() {
        let c = memory_db().await;
        assert_eq!(c.list_databases().await.unwrap(), vec!["main"]);
        let tables = c.list_tables("main", None).await.unwrap();
        assert_eq!(tables.len(), 2);
        assert_eq!(tables[1].kind, TableKind::View);
        let table = TableRef {
            database: "main".into(),
            schema: None,
            name: "t".into(),
        };
        let cols = c.list_columns(&table).await.unwrap();
        assert_eq!(cols[0].name, "id");
        assert!(cols[0].primary_key);
        assert_eq!(c.count_rows(&table, None).await.unwrap(), 2500);
        assert_eq!(c.count_rows(&table, Some("id <= 10")).await.unwrap(), 10);

        let page = c
            .fetch_page(&PageRequest {
                table: table.clone(),
                sort: Some(SortSpec {
                    column: "id".into(),
                    descending: true,
                }),
                offset: 0,
                limit: 100,
                filter: None,
                rowid: None,
                key: Vec::new(),
            })
            .await
            .unwrap();
        assert_eq!(page.rows.len(), 100);
        assert!(page.has_more);
        assert_eq!(page.rows[0][0], Cell::text("2500"));

        let comp = c.completion_schema("main").await.unwrap();
        assert_eq!(comp[0].name, "t");
        assert_eq!(comp[0].columns.len(), 7);
        c.close().await.unwrap();
        assert!(c.ping().await.is_err());
    }

    #[tokio::test]
    async fn missing_and_invalid_files_fail_clearly() {
        let e = SqliteConnection::open("/definitely/not/here.sqlite".into())
            .await
            .err()
            .unwrap();
        assert!(e.message.contains("找不到数据库文件"));
        let junk = std::env::temp_dir().join(format!("dbclient-junk-{}.db", uuid::Uuid::new_v4()));
        std::fs::write(&junk, vec![b'x'; 4096]).unwrap();
        let e = SqliteConnection::open(junk.to_string_lossy().into_owned())
            .await
            .err()
            .unwrap();
        let _ = std::fs::remove_file(&junk);
        assert!(e.message.contains("不是 SQLite 数据库"), "{}", e.message);
    }

    /// Windows cuts paths at 260 characters unless told otherwise; the files SQLite puts beside
    /// the database (`-journal`, `-wal`) have names 4 to 8 characters longer.
    #[tokio::test]
    async fn long_paths_work() {
        let root = crate::platform::canonicalize(&std::env::temp_dir())
            .unwrap()
            .join(format!("dbclient-long-{}", uuid::Uuid::new_v4().simple()));
        let mut bad = Vec::new();
        for len in [200usize, 247, 252, 255, 258, 259, 260, 261, 270, 320, 450] {
            let mut dir = root.clone();
            let size = |d: &Path| d.to_str().unwrap().chars().count();
            while size(&dir) + 100 < len {
                dir.push("d".repeat((len - size(&dir) - 60).min(80)));
            }
            std::fs::create_dir_all(&dir).unwrap();
            let path = dir.join(format!("长{}.db", "f".repeat(len - size(&dir) - 5)));
            assert_eq!(size(&path), len);
            std::fs::write(&path, b"").unwrap();
            let file = path.to_str().unwrap().to_owned();
            let all = async {
                for mode in ["DELETE", "WAL"] {
                    let c = SqliteConnection::open(file.clone()).await?;
                    c.exec_one(&format!("PRAGMA journal_mode = {mode}"), 10).await?;
                    c.exec_one("CREATE TABLE IF NOT EXISTS t (id INTEGER)", 10).await?;
                    c.exec_one("INSERT INTO t VALUES (1)", 10).await?;
                    let a = SqliteConnection::open_agent(file.clone(), Duration::from_secs(5), AgentGuard::default()).await?;
                    a.exec_one("SELECT id FROM t", 10).await?;
                    a.close().await?;
                    c.close().await?;
                }
                let c = SqliteConnection::open(file.clone()).await?;
                let r = c.exec_one("SELECT count(*) FROM t", 10).await?;
                assert_eq!(r.rows[0][0], Cell::text("2"));
                c.close().await
            };
            let r: DbResult<()> = all.await;
            if let Err(e) = r {
                bad.push(format!("{len}: {} {:?}", e.message.replace(&file, "…"), e.detail.map(|d| d.replace(&file, "…"))));
            }
        }
        let _ = std::fs::remove_dir_all(&root);
        assert!(bad.is_empty(), "{bad:#?}");
    }
}
