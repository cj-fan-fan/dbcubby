//! Driver layer.
//!
//! ```text
//!                    Driver (factory: connect / test_connection)
//!                         │ returns
//!                         ▼
//!                   AnyConnection ── base() ──► DatabaseConnection
//!            ┌────────────┼──────────────┐       (version, ping, list_databases, close)
//!            ▼            ▼              ▼
//!   RelationalConnection  DocumentConnection  KeyValueConnection
//!   (SQLite, PostgreSQL,  (MongoDB;           (Redis; types in
//!    MySQL)                types in            keyvalue.rs)
//!                          document.rs)
//! ```
//!
//! A connection object is a single physical connection / session. The command layer opens
//! one per query tab plus a separate one for metadata, so cursors and transactions never
//! leak between tabs.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::error::{DbError, DbResult};
use crate::store::config::ConnectionConfig;
use crate::value::QueryResult;

pub mod ahead;
pub mod document;
pub mod keyvalue;
pub mod mongodb;
pub mod mysql;
pub(crate) mod pg_binary;
pub(crate) mod pg_wire;
pub mod postgres;
pub mod redis;
pub mod sqlite;

/// Rows returned by `execute` / `fetch_more` when the caller does not specify a limit.
pub const DEFAULT_MAX_ROWS: usize = 1000;

/// Transaction state of a session, as the server reports it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TxStatus {
    /// No transaction open (autocommit).
    #[default]
    Idle,
    /// Inside a transaction (`BEGIN` / `START TRANSACTION`, or autocommit off).
    Active,
    /// PostgreSQL: a statement failed inside the transaction block; everything but
    /// `ROLLBACK` is rejected until the block ends.
    Failed,
}

impl TxStatus {
    /// The more "open" of two states (a transaction is open if either says so).
    pub fn max_with(self, other: TxStatus) -> TxStatus {
        match (self, other) {
            (TxStatus::Idle, o) => o,
            (s, _) => s,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DbKind {
    Sqlite,
    Postgres,
    Mysql,
    Mongodb,
    Redis,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Category {
    Relational,
    Document,
    KeyValue,
}

impl DbKind {
    pub fn display_name(self) -> &'static str {
        match self {
            DbKind::Sqlite => "SQLite",
            DbKind::Postgres => "PostgreSQL",
            DbKind::Mysql => "MySQL",
            DbKind::Mongodb => "MongoDB",
            DbKind::Redis => "Redis",
        }
    }

    pub fn category(self) -> Category {
        match self {
            DbKind::Sqlite | DbKind::Postgres | DbKind::Mysql => Category::Relational,
            DbKind::Mongodb => Category::Document,
            DbKind::Redis => Category::KeyValue,
        }
    }

    /// PostgreSQL connections are bound to one database; browsing another database needs
    /// another connection. The others reach every database from one connection (Redis
    /// switches with `SELECT`).
    pub fn connection_per_database(self) -> bool {
        matches!(self, DbKind::Postgres)
    }

    /// Databases the tree hides unless the profile asks to show system databases.
    pub fn system_databases(self) -> &'static [&'static str] {
        match self {
            DbKind::Mysql => &mysql::SYSTEM_DATABASES,
            DbKind::Mongodb => &mongodb::SYSTEM_DATABASES,
            _ => &[],
        }
    }
}

/// Everything a driver needs to open a connection.
pub struct ConnectParams<'a> {
    pub config: &'a ConnectionConfig,
    /// Password from the keychain or typed by the user. Never persisted in JSON.
    pub password: Option<&'a str>,
    /// Override of `config.database` (PostgreSQL opens one connection per database).
    pub database: Option<&'a str>,
    /// Connect here instead of `config.host:port`: the local end of an SSH tunnel. TLS still
    /// verifies the certificate against `config.host`.
    pub endpoint: Option<Endpoint>,
    /// Passphrase of the TLS client key (`config.tls.key_file`).
    pub tls_passphrase: Option<&'a str>,
    /// MySQL: report matched rather than changed rows for UPDATE (`CLIENT_FOUND_ROWS`), so
    /// table editing can tell "row gone" from "value already as set". Ignored elsewhere.
    pub found_rows: bool,
    /// Redis Sentinel: the sentinels' password (the data nodes use `password`).
    pub sentinel_password: Option<&'a str>,
}

/// The local end of an SSH tunnel.
#[derive(Clone)]
pub struct Endpoint {
    pub host: String,
    pub port: u16,
    /// The tunnel already does TLS (MongoDB): the driver must not.
    pub tls_in_tunnel: bool,
    /// The tunnel itself: Redis Cluster / Sentinel open a channel to every node it reports
    /// (`Tunnel::open_to`), since those addresses are only reachable from the SSH server.
    pub tunnel: Option<Arc<crate::ssh::tunnel::Tunnel>>,
}

impl std::fmt::Debug for Endpoint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Endpoint")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("tls_in_tunnel", &self.tls_in_tunnel)
            .finish()
    }
}

impl<'a> ConnectParams<'a> {
    pub fn new(
        config: &'a ConnectionConfig,
        password: Option<&'a str>,
        database: Option<&'a str>,
    ) -> Self {
        Self {
            config,
            password,
            database,
            endpoint: None,
            tls_passphrase: None,
            found_rows: false,
            sentinel_password: None,
        }
    }

    pub fn database(&self) -> Option<&str> {
        self.database
            .or(self.config.database.as_deref())
            .filter(|s| !s.trim().is_empty())
    }

    /// The host the user typed (the name a server certificate is checked against).
    pub fn host(&self) -> String {
        self.config
            .host
            .as_deref()
            .map(str::trim)
            .filter(|h| !h.is_empty())
            .unwrap_or("localhost")
            .to_owned()
    }

    /// Where to open the TCP connection: the tunnel's local port, or host and port.
    pub fn address(&self, default_port: u16) -> (String, u16) {
        match &self.endpoint {
            Some(e) => (e.host.clone(), e.port),
            None => (self.host(), self.config.port.unwrap_or(default_port)),
        }
    }

    /// "host:port" for messages, with the tunnel shown when there is one.
    pub fn target(&self, default_port: u16) -> String {
        let via = if self.endpoint.is_some() {
            trs!(DRIVERS_VIA_SSH_TUNNEL)
        } else {
            ""
        };
        // Cluster / sentinel: the first node tried, with what it is.
        if let Some(topo) = self.config.redis_topology() {
            let what = match topo.mode {
                crate::store::config::RedisMode::Cluster => trs!(DRIVERS_CLUSTER_NODES),
                crate::store::config::RedisMode::Sentinel => trs!(DRIVERS_SENTINEL),
            };
            let first = match topo.addresses() {
                Ok(list) => list
                    .first()
                    .map(|(h, p)| crate::drivers::redis::node::join_addr(h, *p))
                    .unwrap_or_default(),
                Err(_) => String::new(),
            };
            let more = topo.nodes.len().saturating_sub(1);
            let more = if more > 0 {
                tr!(DRIVERS_MORE_COUNT_MORE, more_count = more + 1)
            } else {
                String::new()
            };
            return format!("{what} {first}{more}{via}");
        }
        let port = self.config.port.unwrap_or(default_port);
        match &self.endpoint {
            Some(_) => tr!(DRIVERS_HOST_PORT_VIA_SSH_TUNNEL, host = self.host(), port),
            None => format!("{}:{port}", self.host()),
        }
    }

    pub fn tls(&self) -> crate::tls::TlsSettings<'_> {
        crate::tls::TlsSettings {
            kind: self.config.kind,
            mode: self.config.ssl_mode.unwrap_or_default(),
            files: self.config.tls.as_ref().unwrap_or(&NO_TLS_FILES),
            key_passphrase: self.tls_passphrase,
        }
    }
}

static NO_TLS_FILES: crate::store::config::TlsFiles = crate::store::config::TlsFiles {
    ca_file: None,
    cert_file: None,
    key_file: None,
};

/// Factory for connections of one database type.
#[async_trait]
pub trait Driver: Send + Sync {
    fn kind(&self) -> DbKind;

    async fn connect(&self, params: ConnectParams<'_>) -> DbResult<AnyConnection>;

    /// Connects, asks for the server version and disconnects again.
    async fn test_connection(&self, params: ConnectParams<'_>) -> DbResult<String> {
        let conn = self.connect(params).await?;
        let base = conn.base();
        let version = base.server_version().await;
        let _ = base.close().await;
        version
    }
}

pub fn driver_for(kind: DbKind) -> &'static dyn Driver {
    match kind {
        DbKind::Sqlite => &sqlite::SqliteDriver,
        DbKind::Postgres => &postgres::PostgresDriver,
        DbKind::Mysql => &mysql::MysqlDriver,
        DbKind::Mongodb => &mongodb::MongoDriver,
        DbKind::Redis => &redis::RedisDriver,
    }
}

/// Capabilities shared by every database type.
#[async_trait]
pub trait DatabaseConnection: Send + Sync {
    async fn server_version(&self) -> DbResult<String>;
    async fn ping(&self) -> DbResult<()>;
    async fn list_databases(&self) -> DbResult<Vec<String>>;
    async fn close(&self) -> DbResult<()>;

    /// Nothing of a statement goes out on this connection any more. Only for the drivers that ask
    /// the server something before they send it, or send it again after a refusal: the owner may
    /// stop agents just then. What is running already is ended with `cancel`.
    fn halt(&self) {}

    /// The server's id for this connection, known without a round trip: PostgreSQL backend
    /// pid, MySQL thread id, Redis `CLIENT ID`. The server status page marks the app's own
    /// connections with it (and refuses to end the metadata ones).
    fn server_id(&self) -> Option<u64> {
        None
    }
}

// ---------------------------------------------------------------------------------------
// Relational
// ---------------------------------------------------------------------------------------

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "camelCase")]
pub struct TableRef {
    pub database: String,
    /// `None` for engines without a schema level (SQLite, MySQL).
    #[serde(default)]
    pub schema: Option<String>,
    pub name: String,
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum TableKind {
    Table,
    View,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TableInfo {
    pub name: String,
    pub kind: TableKind,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ColumnInfo {
    pub name: String,
    pub type_name: String,
    pub nullable: bool,
    pub primary_key: bool,
    pub default_value: Option<String>,
}

/// Table + column names for SQL autocompletion.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CompletionTable {
    pub schema: Option<String>,
    pub name: String,
    pub columns: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SortSpec {
    pub column: String,
    #[serde(default)]
    pub descending: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PageRequest {
    pub table: TableRef,
    #[serde(default)]
    pub sort: Option<SortSpec>,
    #[serde(default)]
    pub offset: u64,
    pub limit: u32,
    /// Condition typed by the user (what follows `WHERE`).
    #[serde(default)]
    pub filter: Option<String>,
    /// SQLite rowid name (`rowid`, `_rowid_` or `oid`) for tables edited by rowid: it is
    /// selected too and returned in `row_ids`, not as a column.
    #[serde(default)]
    pub rowid: Option<String>,
    /// The row key (primary key, unique key or rowid). Appended to the order so pages
    /// neither repeat nor skip rows when the sort is missing or has ties.
    #[serde(default)]
    pub key: Vec<String>,
}

impl PageRequest {
    /// ` ORDER BY …` for this page: the user's sort, then the key columns ascending.
    /// `direction` gives the dialect's words for ascending / descending.
    pub fn order_by(&self, quote: char, direction: impl Fn(bool) -> &'static str) -> String {
        let mut parts = Vec::new();
        if let Some(s) = &self.sort {
            parts.push(format!(
                "{} {}",
                quote_ident(&s.column, quote),
                direction(s.descending)
            ));
        }
        for column in &self.key {
            if self.sort.as_ref().is_some_and(|s| &s.column == column) {
                continue;
            }
            parts.push(format!(
                "{} {}",
                quote_ident(column, quote),
                direction(false)
            ));
        }
        if parts.is_empty() {
            String::new()
        } else {
            format!(" ORDER BY {}", parts.join(", "))
        }
    }
}

/// What [`RelationalConnection::exec_params`] reports.
#[derive(Debug, Default)]
pub struct ParamResult {
    /// Rows changed (MySQL table-edit sessions: rows matched).
    pub affected: u64,
    /// MySQL `LAST_INSERT_ID()` after an INSERT into a table with AUTO_INCREMENT.
    pub last_insert_id: Option<u64>,
    /// Returned rows (`RETURNING`, `SELECT`), formatted like a table page.
    pub rows: Vec<Vec<crate::value::Cell>>,
}

/// ` WHERE (<filter>)` for a user-typed condition, or nothing. The condition sits on its own
/// lines so a trailing `--` comment cannot swallow the rest. It must be one expression, so
/// a `;` is refused anywhere, even quoted: whether it ends a statement depends on each
/// dialect's escaping rules (MySQL's backslashes), and a wrong guess would run a second one.
pub fn where_clause(filter: Option<&str>) -> DbResult<String> {
    let Some(f) = filter.map(str::trim).filter(|f| !f.is_empty()) else {
        return Ok(String::new());
    };
    let f = match f.get(..6) {
        Some(head)
            if head.eq_ignore_ascii_case("where ") || head.eq_ignore_ascii_case("where\n") =>
        {
            f[6..].trim_start()
        }
        _ => f,
    };
    if f.contains(';') {
        return Err(DbError::config(trs!(DRIVERS_FILTER_CANT_CONTAIN_SEMICOLON))
            .with_hint(trs!(DRIVERS_ONLY_ONE_CONDITION_CAN_GO)));
    }
    Ok(format!(" WHERE (\n{f}\n)"))
}

/// A result column of a prepared MySQL statement, as the server's column definition has it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PreparedColumn {
    pub name: String,
    /// The column definition's `schema`: empty for expressions, UNION results and temporary
    /// tables; for a view's column MySQL 8 gives the view's own database.
    pub schema: String,
    pub org_table: String,
    pub org_name: String,
    /// The server's type (`MYSQL_TYPE_VAR_STRING` and the like, without the prefix).
    pub type_name: String,
    /// Characters it can hold: the length in bytes over the most bytes a character of its
    /// character set takes.
    pub chars: u64,
    /// Binary character set (bytes, not text).
    pub binary: bool,
}

/// MySQL, PostgreSQL, SQLite: schema tree, table data, SQL execution.
#[async_trait]
pub trait RelationalConnection: DatabaseConnection {
    /// Schemas inside `database`. An empty list means the engine has no schema level and
    /// tables live directly under the database (SQLite, MySQL).
    async fn list_schemas(&self, database: &str) -> DbResult<Vec<String>>;

    async fn list_tables(&self, database: &str, schema: Option<&str>) -> DbResult<Vec<TableInfo>>;

    async fn list_columns(&self, table: &TableRef) -> DbResult<Vec<ColumnInfo>>;

    /// All tables of `database` with their column names, in one round trip where possible.
    async fn completion_schema(&self, database: &str) -> DbResult<Vec<CompletionTable>>;

    /// One page of table data. `has_more` tells whether a next page exists.
    async fn fetch_page(&self, req: &PageRequest) -> DbResult<QueryResult>;

    /// Rows of `table` matching `filter` (see [`PageRequest::filter`]).
    async fn count_rows(&self, table: &TableRef, filter: Option<&str>) -> DbResult<u64>;

    /// What editing the table's rows needs: columns and their editors, the row key, why
    /// it is read only.
    async fn table_meta(&self, table: &TableRef) -> DbResult<crate::edit::TableMeta>;

    /// How `sql` (one statement) reads its tables, from the planner; it never runs. Tells the
    /// uses of a table in a query result apart (`result_edit.rs`). PostgreSQL and SQLite;
    /// MySQL's column definitions already name each use.
    async fn query_shape(&self, _sql: &str) -> DbResult<crate::result_edit::QueryShape> {
        Err(DbError::unsupported(trs!(
            DRIVERS_KIND_DATABASE_DOESNT_NEED_PLAN
        )))
    }

    /// MySQL / MariaDB: the columns `sql` would return, as the server describes them when the
    /// statement is prepared; it never runs. For views whose definition the account can't see
    /// (`agent::sqltools::unseen_views`).
    async fn prepared_columns(&self, _sql: &str) -> DbResult<Vec<PreparedColumn>> {
        Err(DbError::unsupported(trs!(
            DRIVERS_KIND_DATABASE_DOESNT_NEED_PLAN
        )))
    }

    /// Runs one statement with bound parameters (table editing). Rows it returns are
    /// formatted like a table page.
    async fn exec_params(
        &self,
        sql: &str,
        params: Vec<crate::edit::Param>,
    ) -> DbResult<ParamResult>;

    /// Inserts many rows into `table` (quoted, qualified) for the test data generator.
    /// `columns` are quoted names; every row has one value per column. Runs inside whatever
    /// transaction the connection is in. The default sends multi-row INSERTs with bound
    /// parameters (MySQL); PostgreSQL uses `COPY … FROM STDIN`, SQLite one prepared
    /// statement per row. Returns the rows inserted.
    async fn bulk_insert(
        &self,
        table: &str,
        columns: &[String],
        rows: Vec<Vec<crate::edit::Param>>,
    ) -> DbResult<u64> {
        let width = columns.len().max(1);
        // MySQL allows 65,535 placeholders per statement.
        let per = (60_000 / width).clamp(1, 2_000);
        let head = format!("INSERT INTO {table} ({}) VALUES ", columns.join(", "));
        let one = format!("({})", vec!["?"; width].join(", "));
        let mut done = 0u64;
        let mut rows = rows.into_iter().peekable();
        while rows.peek().is_some() {
            let chunk: Vec<Vec<crate::edit::Param>> = rows.by_ref().take(per).collect();
            let mut sql = String::with_capacity(head.len() + chunk.len() * (one.len() + 2));
            sql.push_str(&head);
            for i in 0..chunk.len() {
                if i > 0 {
                    sql.push_str(", ");
                }
                sql.push_str(&one);
            }
            let n = chunk.len() as u64;
            let params: Vec<crate::edit::Param> = chunk.into_iter().flatten().collect();
            self.exec_params(&sql, params).await?;
            done += n;
        }
        Ok(done)
    }

    /// Runs one statement. Returns one entry per result set (a MySQL `CALL` can return
    /// several); a statement without a result set gives one entry with `is_query == false`.
    /// Each entry has at most `max_rows` rows. If the last one has more, `has_more` is set
    /// and the rest can be read with [`fetch_more`](Self::fetch_more).
    async fn execute(&self, sql: &str, max_rows: usize) -> DbResult<Vec<QueryResult>>;

    /// [`execute`](Self::execute) with bound parameters (placeholders filled in the query tab):
    /// one statement, positional placeholders (`$n` / `?`), values bound by the driver. The
    /// result can be continued with [`fetch_more`](Self::fetch_more) like any other.
    async fn execute_params(
        &self,
        _sql: &str,
        _params: Vec<crate::edit::Param>,
        _max_rows: usize,
    ) -> DbResult<Vec<QueryResult>> {
        Err(DbError::unsupported(trs!(
            DRIVERS_KIND_DATABASE_DOESNT_SUPPORT_PARAMETER
        )))
    }

    /// The connection was given up by this app (MySQL: after a "Stop" it couldn't be told which
    /// question the next answer belongs to): the error everything gets from now on.
    fn gone(&self) -> Option<DbError> {
        None
    }

    /// Takes the result sets the last [`execute`](Self::execute) had read when it failed (MySQL:
    /// a procedure, or several statements in one text).
    fn before_error(&self) -> Vec<QueryResult> {
        Vec::new()
    }

    /// Rows of a catalog query as text (`None` = NULL).
    async fn text_rows(&self, sql: &str) -> DbResult<TextRows> {
        let mut sets = self.execute(sql, 1_000_000).await?;
        Ok(text_cells(sets.pop().unwrap_or_default().rows))
    }

    /// [`text_rows`](Self::text_rows) for several catalog queries, each with its own result, run
    /// in this order as if sent one by one: in one round trip where the server allows
    /// ([`one_trip`](Self::one_trip)). Only SQL that reads (or sets a session setting): after an
    /// error some may run a second time. After one the server gave up on (a lock, a time limit, Stop:
    /// `ahead::gave_up`) the rest isn't asked: fewer answers than `sqls`.
    ///
    /// Never inside a `timeout` or `select!` that may drop it half way: after an error PostgreSQL
    /// waits here for the `ROLLBACK`, and nobody else would send it: the connection would stay in
    /// the failed transaction.
    async fn text_rows_many(&self, sqls: &[String]) -> Vec<DbResult<TextRows>> {
        let mut out = Vec::with_capacity(sqls.len());
        for s in sqls {
            out.push(self.text_rows(s).await);
        }
        out
    }

    /// [`text_rows_many`](Self::text_rows_many) saves round trips here.
    fn one_trip(&self) -> bool {
        false
    }

    /// Says which catalog queries come next. Only [`ahead::Ahead`] does something with it.
    async fn ahead(&self, _sqls: Vec<String>) {}

    /// Continues the last result of the last `execute` on this connection.
    async fn fetch_more(&self, max_rows: usize) -> DbResult<QueryResult>;

    /// Runs one query for an export: sends its columns, then its rows in batches of
    /// [`STREAM_BATCH`], reading from the server only as fast as the receiver takes them,
    /// so memory stays flat however many rows there are. Values are complete (whole BLOBs;
    /// MySQL BIT as an unsigned integer). Stops without error when the receiver is dropped.
    /// Returns the number of rows sent. Meant for a connection of its own.
    async fn stream_rows(&self, sql: &str, tx: RowSender) -> DbResult<u64>;

    /// Stops the statement currently executing on this connection. Works while `execute`
    /// is waiting (PostgreSQL: cancel request, MySQL: `KILL QUERY` from another connection,
    /// SQLite: interrupt). Returns `false` when nothing was running.
    async fn cancel(&self) -> DbResult<bool>;

    /// Transaction state after the last request, as the server reported it — PostgreSQL:
    /// `ReadyForQuery`, MySQL: `SERVER_STATUS_IN_TRANS`, SQLite: autocommit. No round trip, so
    /// it is right however the transaction started or ended (the app's `BEGIN`, one typed by
    /// the user, an implicit commit, an error).
    fn tx_status(&self) -> TxStatus;

    /// How many warnings the server had about the last statement that worked, as its reply said;
    /// no round trip. Only MySQL and MariaDB count them.
    fn warnings(&self) -> u16 {
        0
    }

    /// Whether the connection still works, checked cheaply and without disturbing an open
    /// result: PostgreSQL looks at its socket, MySQL sends `COM_PING` when nothing is open,
    /// SQLite is always alive.
    async fn alive(&self) -> bool;

    /// PostgreSQL behind a pooler in transaction mode: session settings (`SET`) don't last
    /// past the statement and may reach other clients (1.11.0).
    fn transaction_pooled(&self) -> bool {
        false
    }

    /// PostgreSQL: a backslash in `'…'` is a character (`standard_conforming_strings`), as the
    /// server said last; no round trip. Behind a transaction pool the next statement may find it
    /// otherwise (another client’s `SET`). `true` for the others.
    fn standard_strings(&self) -> bool {
        true
    }

    /// Whether this client's own connection is encrypted, as its handshake went (`None`: the
    /// driver doesn't say). Behind a pooler this is the leg from here to the pooler, which the
    /// server's own view (`pg_stat_ssl`) can't tell (1.13.0 health check).
    fn tls_negotiated(&self) -> Option<bool> {
        None
    }
}

/// Rows as text, `None` = NULL.
pub type TextRows = Vec<Vec<Option<String>>>;

fn text_cells(rows: Vec<Vec<crate::value::Cell>>) -> TextRows {
    rows.into_iter()
        .map(|row| {
            row.into_iter()
                .map(|c| match c {
                    crate::value::Cell::Text(s) => Some(s),
                    _ => None,
                })
                .collect()
        })
        .collect()
}

/// Rows per batch of [`RelationalConnection::stream_rows`].
pub const STREAM_BATCH: usize = 500;

pub type RowSender = tokio::sync::mpsc::Sender<crate::value::RowBatch>;

/// Marks a connection as busy (a statement executing or rows being read) for its lifetime,
/// so [`RelationalConnection::cancel`] only stops what the user is waiting for.
pub(crate) struct Running<'a>(&'a AtomicBool);

impl<'a> Running<'a> {
    pub(crate) fn start(flag: &'a AtomicBool) -> Self {
        flag.store(true, Ordering::SeqCst);
        Self(flag)
    }
}

impl Drop for Running<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

// ---------------------------------------------------------------------------------------
// Document (MongoDB). Wire types in `document.rs`.
// ---------------------------------------------------------------------------------------

#[async_trait]
pub trait DocumentConnection: DatabaseConnection {
    /// The driver's client (imports and exports talk to it directly).
    fn mongo_client(&self) -> Option<::mongodb::Client> {
        None
    }

    /// Collections and views of `database`; with `counts`, `estimatedDocumentCount` of each
    /// collection (views have none).
    async fn list_collections(
        &self,
        database: &str,
        counts: bool,
    ) -> DbResult<Vec<document::CollectionInfo>>;

    /// One page of a collection (filter / sort / projection, skip / limit).
    async fn find(&self, req: &document::FindRequest) -> DbResult<document::DocPage>;

    /// Documents matching `filter` (fast estimate when there is no filter).
    async fn count(&self, database: &str, collection: &str, filter: Option<&str>) -> DbResult<u64>;

    /// Inserts one document (Extended JSON / shell text). Returns the `_id` as Extended JSON.
    async fn insert(&self, database: &str, collection: &str, doc: &str) -> DbResult<String>;

    /// Replaces the document whose `_id` is `id` (Extended JSON). Returns modified count.
    async fn replace(&self, database: &str, collection: &str, id: &str, doc: &str)
        -> DbResult<u64>;

    async fn delete(&self, database: &str, collection: &str, id: &str) -> DbResult<u64>;

    /// Runs one mongo-shell statement of a query tab. A cursor result keeps the rest open
    /// for [`fetch_more`](Self::fetch_more).
    async fn execute(
        &self,
        database: &str,
        statement: &str,
        max_docs: usize,
    ) -> DbResult<document::DocResult>;

    async fn fetch_more(&self, max_docs: usize) -> DbResult<document::DocResult>;

    /// `explain` of a `find` / `findOne` / `aggregate` statement of the query tab, as relaxed
    /// extended JSON. `execution`: `executionStats` (runs the query) instead of
    /// `queryPlanner`. `max_time_ms` also stops it on the server. "Stop" works as for
    /// [`execute`](Self::execute).
    async fn explain(
        &self,
        _database: &str,
        _statement: &str,
        _execution: bool,
        _max_time_ms: Option<u64>,
    ) -> DbResult<String> {
        Err(DbError::unsupported(trs!(
            DRIVERS_KIND_DATABASE_HAS_NO_EXECUTION
        )))
    }

    /// Stops the running statement (locally and with `killOp`). `false` = nothing running.
    async fn cancel(&self) -> DbResult<bool>;
}

// ---------------------------------------------------------------------------------------
// Key-value (Redis). Wire types in `keyvalue.rs`.
// ---------------------------------------------------------------------------------------

#[async_trait]
pub trait KeyValueConnection: DatabaseConnection {
    /// Every logical database with its key count.
    async fn databases(&self) -> DbResult<Vec<keyvalue::KvDatabase>>;

    /// One page of keys (`SCAN`, never `KEYS`) with their types.
    async fn scan(&self, req: &keyvalue::ScanRequest) -> DbResult<keyvalue::KeyPage>;

    /// Type, TTL, memory, encoding and length of a key.
    async fn key_info(&self, db: u32, key: &keyvalue::KvBytes) -> DbResult<keyvalue::KeyInfo>;

    /// One page of a key's value.
    async fn read(
        &self,
        db: u32,
        key: &keyvalue::KvBytes,
        req: &keyvalue::ReadRequest,
    ) -> DbResult<keyvalue::ValuePage>;

    async fn write(&self, db: u32, op: &keyvalue::WriteOp) -> DbResult<()>;

    /// Whether a console line writes / is dangerous, without running it.
    async fn check_command(&self, line: &str) -> DbResult<keyvalue::CommandCheck>;

    /// Runs one console line on `db`.
    async fn command(&self, db: u32, line: &str) -> DbResult<keyvalue::CommandReply>;

    /// The multiplexed connection (the server status page sends `INFO`, `CLIENT LIST`… on its
    /// own connection).
    fn redis_conn(&self) -> Option<::redis::aio::MultiplexedConnection> {
        None
    }

    /// Stops the console command waiting for its reply (`BLPOP 0`…). The connection is
    /// not reused afterwards. `false` = nothing running.
    async fn cancel(&self) -> DbResult<bool>;

    /// The Redis connection itself (tests look at the cluster router).
    fn redis(&self) -> Option<&redis::RedisConnection> {
        None
    }

    /// Cluster nodes, or a sentinel setup's master, replicas and sentinels; empty for one
    /// server.
    async fn nodes(&self) -> DbResult<Vec<redis::RedisNode>> {
        Ok(Vec::new())
    }

    /// Key export: type, TTL and value (or `DUMP` payload) of each key; `None` = gone.
    async fn dump_keys(
        &self,
        db: u32,
        keys: &[Vec<u8>],
        mode: redis::dump::DumpMode,
    ) -> DbResult<Vec<Option<redis::dump::KeyRecord>>>;

    /// Key import: writes each record (with its TTL); existing keys are skipped unless
    /// `replace`.
    async fn restore_keys(
        &self,
        db: u32,
        records: &[redis::dump::KeyRecord],
        replace: bool,
    ) -> DbResult<Vec<redis::dump::Outcome>>;
}

// ---------------------------------------------------------------------------------------

/// A live connection, tagged with its capability family.
#[derive(Clone)]
pub enum AnyConnection {
    Relational(Arc<dyn RelationalConnection>),
    Document(Arc<dyn DocumentConnection>),
    KeyValue(Arc<dyn KeyValueConnection>),
}

impl AnyConnection {
    pub fn base(&self) -> &dyn DatabaseConnection {
        match self {
            AnyConnection::Relational(c) => c.as_ref(),
            AnyConnection::Document(c) => c.as_ref(),
            AnyConnection::KeyValue(c) => c.as_ref(),
        }
    }

    pub fn relational(&self) -> DbResult<&Arc<dyn RelationalConnection>> {
        match self {
            AnyConnection::Relational(c) => Ok(c),
            _ => Err(DbError::unsupported(trs!(
                DRIVERS_CONNECTION_ISNT_RELATIONAL_DATABASE
            ))),
        }
    }

    pub fn document(&self) -> DbResult<&Arc<dyn DocumentConnection>> {
        match self {
            AnyConnection::Document(c) => Ok(c),
            _ => Err(DbError::unsupported(trs!(
                DRIVERS_CONNECTION_ISNT_DOCUMENT_DATABASE
            ))),
        }
    }

    pub fn key_value(&self) -> DbResult<&Arc<dyn KeyValueConnection>> {
        match self {
            AnyConnection::KeyValue(c) => Ok(c),
            _ => Err(DbError::unsupported(trs!(
                DRIVERS_CONNECTION_ISNT_KEY_VALUE_DATABASE
            ))),
        }
    }

    /// Stops what is running on this connection, whatever its family.
    pub async fn cancel(&self) -> DbResult<bool> {
        match self {
            AnyConnection::Relational(c) => c.cancel().await,
            AnyConnection::Document(c) => c.cancel().await,
            AnyConnection::KeyValue(c) => c.cancel().await,
        }
    }
}

/// Identifier quoting for the SQL the drivers build themselves.
pub fn quote_ident(ident: &str, quote: char) -> String {
    let mut out = String::with_capacity(ident.len() + 2);
    out.push(quote);
    for ch in ident.chars() {
        if ch == quote {
            out.push(quote);
        }
        out.push(ch);
    }
    out.push(quote);
    out
}

/// A statement without the semicolons and blanks after it (to put `EXPLAIN` in front).
pub fn statement_body(sql: &str) -> &str {
    sql.trim_end_matches(|c: char| c == ';' || c.is_whitespace())
}

/// First SQL keyword of a statement, upper-cased, skipping whitespace and comments.
pub fn leading_keyword(sql: &str) -> String {
    let mut rest = sql;
    loop {
        rest = rest.trim_start();
        if let Some(r) = rest.strip_prefix("--") {
            rest = r.split_once('\n').map(|(_, tail)| tail).unwrap_or("");
        } else if let Some(r) = rest.strip_prefix("/*") {
            rest = r.split_once("*/").map(|(_, tail)| tail).unwrap_or("");
        } else if let Some(r) = rest.strip_prefix('(') {
            rest = r;
        } else {
            break;
        }
    }
    rest.chars()
        .take_while(|c| c.is_ascii_alphabetic())
        .collect::<String>()
        .to_ascii_uppercase()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quoting_doubles_quote_chars() {
        assert_eq!(quote_ident("users", '"'), "\"users\"");
        assert_eq!(quote_ident("we\"ird", '"'), "\"we\"\"ird\"");
        assert_eq!(quote_ident("a`b", '`'), "`a``b`");
    }

    #[test]
    fn page_order_ends_with_the_key() {
        let mut req = PageRequest {
            table: TableRef {
                database: "main".into(),
                schema: None,
                name: "t".into(),
            },
            sort: None,
            offset: 0,
            limit: 10,
            filter: None,
            rowid: None,
            key: Vec::new(),
        };
        let dir = |desc: bool| if desc { "DESC" } else { "ASC" };
        assert_eq!(req.order_by('"', dir), "");
        req.key = vec!["a".into(), "b".into()];
        assert_eq!(req.order_by('"', dir), r#" ORDER BY "a" ASC, "b" ASC"#);
        req.sort = Some(SortSpec {
            column: "b".into(),
            descending: true,
        });
        assert_eq!(req.order_by('`', dir), " ORDER BY `b` DESC, `a` ASC");
    }

    #[test]
    fn leading_keyword_skips_comments() {
        assert_eq!(leading_keyword("  select 1"), "SELECT");
        assert_eq!(leading_keyword("-- hi\n/* x */ update t set a=1"), "UPDATE");
        assert_eq!(leading_keyword("(SELECT 1) UNION (SELECT 2)"), "SELECT");
        assert_eq!(leading_keyword(""), "");
    }

    #[test]
    fn filters_are_one_condition() {
        assert_eq!(where_clause(None).unwrap(), "");
        assert_eq!(where_clause(Some("  ")).unwrap(), "");
        assert_eq!(where_clause(Some("a = 1")).unwrap(), " WHERE (\na = 1\n)");
        assert_eq!(
            where_clause(Some("WHERE a = 1 -- x")).unwrap(),
            " WHERE (\na = 1 -- x\n)"
        );
        assert!(where_clause(Some("name = 'it''s' AND \"x\" > 1 /* c */")).is_ok());
        // MySQL reads this as the string `'` followed by a second statement.
        assert!(where_clause(Some(r"a = '\''; DROP TABLE t; -- '")).is_err());
        assert!(where_clause(Some("1=1; DROP TABLE t")).is_err());
        assert!(where_clause(Some("1=1 -- ok\n; DELETE FROM t")).is_err());
    }

    #[test]
    fn categories() {
        assert_eq!(DbKind::Sqlite.category(), Category::Relational);
        assert_eq!(DbKind::Mongodb.category(), Category::Document);
        assert_eq!(DbKind::Redis.category(), Category::KeyValue);
    }
}
