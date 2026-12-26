//! PostgreSQL driver (tokio-postgres).
//!
//! Display queries use the simple query protocol, so every value arrives as text and no
//! per-type decoding is needed. Column types come from a best-effort `prepare` (one extra
//! round trip) and are only used for headers, alignment and spotting `bytea`.
//!
//! A query's result is read as a stream. After `max_rows` rows the stream is kept open and
//! "load more" continues reading it; tokio-postgres applies back-pressure, so the server
//! simply waits while the user looks at the first page. Several statements in one string
//! give one result per statement; "load more" continues the last one shown.
//!
//! The socket is opened here and wrapped in [`pg_wire::Sniffer`], which reads the transaction
//! status of every `ReadyForQuery` (and the type OIDs of `RowDescription`) as it passes.
//! Inside a transaction block the column types come from those OIDs instead of a `prepare`:
//! a statement that cannot be prepared (several statements in one string…) would otherwise
//! abort the user's transaction before it even ran.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use async_trait::async_trait;
use futures_util::StreamExt;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::sync::Mutex;
use tokio_postgres::error::ErrorPosition;
use tokio_postgres::error::SqlState;
use tokio_postgres::tls::{ChannelBinding, TlsConnect};
use tokio_postgres::types::{to_sql_checked, Format, IsNull, ToSql, Type};
use tokio_postgres::{Client, RowStream, SimpleQueryMessage, SimpleQueryRow, SimpleQueryStream};

use super::pg_binary::PgCell;
use super::pg_wire::{self, Sniffer, Watch};
use super::{
    leading_keyword, quote_ident, statement_body, where_clause, AnyConnection, ColumnInfo,
    CompletionTable, ConnectParams, DatabaseConnection, DbKind, Driver, PageRequest, ParamResult,
    RelationalConnection, RowSender, Running, TableInfo, TableKind, TableRef, TextRows,
    TxStatus, STREAM_BATCH,
};
use crate::edit::{self, ObjectKind, Param, RawColumn, TableMeta, UniqueIndex};
use crate::error::{DbError, DbResult, ErrorKind};
use crate::result_edit::{self, QueryShape};
use crate::store::config::SslMode;
use crate::tls;
use crate::value::{Cell, ColumnMeta, ColumnOrigin, QueryResult, RawValue, RowBatch};

pub const DEFAULT_PORT: u16 = 5432;

pub struct PostgresDriver;

#[async_trait]
impl Driver for PostgresDriver {
    fn kind(&self) -> DbKind {
        DbKind::Postgres
    }

    async fn connect(&self, params: ConnectParams<'_>) -> DbResult<AnyConnection> {
        Ok(AnyConnection::Relational(Arc::new(
            PgConnection::connect(&params).await?,
        )))
    }
}

pub struct PgConnection {
    client: Client,
    tls: PgTls,
    /// Set when the handshake upgraded this connection to TLS (`Prefer` may stay plain).
    tls_up: Arc<AtomicBool>,
    /// Where the socket goes (for cancel requests, which need a connection of their own).
    addr: (String, u16),
    connect_timeout: Duration,
    database: String,
    cursor: Mutex<Option<OpenCursor>>,
    running: AtomicBool,
    /// Transaction status and row types read off the wire.
    watch: Arc<Watch>,
    io_task: tokio::task::JoinHandle<()>,
    /// Behind a pooler in transaction mode (PgBouncer, Supavisor, Neon `-pooler`): each
    /// transaction may run on another server connection, so a named prepared statement made
    /// outside a transaction can vanish (or collide with another client's). See [`Self::pin`].
    pooled: bool,
}

/// What a cursor reads: a simple query (text values) or a statement run with placeholder
/// values (extended protocol, binary values decoded by [`PgCell`]).
enum Source {
    Simple(Pin<Box<SimpleQueryStream>>),
    Rows(Pin<Box<RowStream>>),
}

struct OpenCursor {
    source: Source,
    /// Types from `prepare`, if it succeeded (single statements only).
    types: Option<Vec<String>>,
    /// Each `RowDescription` as read off the wire: the column types without `types`, and
    /// where each column comes from.
    watch: Option<Arc<Watch>>,
    /// Current statement: columns, whether it returns rows, and the row count.
    columns: Vec<ColumnMeta>,
    binary: Vec<bool>,
    saw_rows: bool,
    last_count: Option<u64>,
    /// First row of the next page, read to find out whether more rows exist.
    lookahead: Option<Vec<Cell>>,
    /// The stream has ended (every statement read).
    finished: bool,
}

impl PgConnection {
    pub async fn connect(params: &ConnectParams<'_>) -> DbResult<Self> {
        let cfg = params.config;
        // The certificate is checked against the host the user typed; through an SSH tunnel
        // the TCP connection goes to 127.0.0.1 instead (`hostaddr`).
        let host = params.host();
        let (addr, port) = params.address(DEFAULT_PORT);
        let target = params.target(DEFAULT_PORT);
        let user = cfg
            .user
            .clone()
            .filter(|u| !u.trim().is_empty())
            .unwrap_or_else(|| "postgres".into());
        let database = params.database().unwrap_or("postgres").to_owned();
        let ssl = cfg.ssl_mode.unwrap_or_default();

        let mut pg = tokio_postgres::Config::new();
        pg.host(&host)
            .port(port)
            .user(&user)
            .dbname(&database)
            .application_name(env!("CARGO_PKG_NAME"))
            .ssl_mode(match ssl {
                SslMode::Disable => tokio_postgres::config::SslMode::Disable,
                SslMode::Prefer => tokio_postgres::config::SslMode::Prefer,
                // verify-ca / verify-full: TLS is mandatory; the rustls config verifies.
                _ => tokio_postgres::config::SslMode::Require,
            });
        if let Some(pw) = params.password {
            pg.password(pw);
        }

        let settings = params.tls();
        let tls = PgTls(
            if ssl == SslMode::Disable {
                // Never used (TLS is off) but the connector type needs a config.
                tls::client_config(tls::TlsSettings {
                    kind: DbKind::Postgres,
                    mode: SslMode::Require,
                    files: &Default::default(),
                    key_passphrase: None,
                })?
            } else {
                tls::client_config(settings)?
            },
            host.clone(),
        );

        // Through an SSH tunnel the socket goes to 127.0.0.1 while TLS still checks `host`.
        let timeout = cfg.connect_timeout();
        let watch = Watch::new();
        let socket = match tokio::time::timeout(timeout, pg_wire::open_socket(&addr, port)).await {
            Ok(Ok(s)) => s,
            Ok(Err(e)) => {
                return Err(DbError::connection(tr!(
                    DRIVERS_CANT_CONNECT_POSTGRESQL_TARGET,
                    target
                ))
                .with_detail(format!("error connecting to server: {e}")))
            }
            Err(_) => {
                return Err(DbError::connection(tr!(
                    DRIVERS_CANT_CONNECT_POSTGRESQL_TARGET,
                    target
                ))
                .with_detail("error connecting to server: connection timed out"))
            }
        };
        let tls_up = Arc::new(AtomicBool::new(false));
        let mut connector = tls.connector(&host, Some(watch.clone()));
        connector.up = Some(tls_up.clone());
        let handshake = pg.connect_raw(Sniffer::new(socket, watch.clone()), connector);
        let (client, connection) = match tokio::time::timeout(timeout, handshake).await {
            Ok(r) => r,
            Err(_) => {
                return Err(DbError::connection(tr!(
                    DRIVERS_CANT_CONNECT_POSTGRESQL_TARGET,
                    target
                ))
                .with_detail(tr!(
                    DRIVERS_CONNECTION_TIMED_OUT_TIMEOUT_S,
                    timeout = timeout.as_secs()
                )))
            }
        }
        .map_err(|e| {
            if let Some(t) = tls::explain(&e, &host, settings) {
                return t;
            }
            if e.to_string().contains("server does not support TLS") {
                return DbError::connection(trs!(DRIVERS_SSL_ISNT_ENABLED_SERVER))
                    .with_hint(trs!(DRIVERS_SET_MODE_DISABLE_PREFER_SSL))
                    .with_code(tls::code::NO_TLS_ON_SERVER);
            }
            let mut err = map_err(e);
            // Closed while connecting is "can't connect", not "lost".
            if err.kind != ErrorKind::Query
                && (err.code.is_none() || err.code.as_deref() == Some(crate::error::CONNECTION_LOST))
            {
                err = DbError::connection(tr!(DRIVERS_CANT_CONNECT_POSTGRESQL_TARGET, target))
                    .with_detail(err.message);
            } else {
                err.kind = ErrorKind::Connection;
            }
            err
        })?;
        let io_task = crate::i18n::spawn(async move {
            // Ends when the client is dropped or the socket closes; errors surface on the
            // next request as "connection closed".
            let _ = connection.await;
        });

        Ok(Self {
            client,
            tls,
            tls_up,
            addr: (addr, port),
            connect_timeout: timeout,
            database,
            cursor: Mutex::new(None),
            running: AtomicBool::new(false),
            watch,
            io_task,
            pooled: crate::project::providers::transaction_pooled(
                DbKind::Postgres,
                cfg.host.as_deref(),
                cfg.port,
                cfg.transaction_pool,
            ),
        })
    }

    /// A catalog query. Behind a transaction pooler it runs as an unnamed statement (made,
    /// used and gone within this one request, on whichever server connection the pooler
    /// picks); elsewhere as a prepared statement, as before 1.11.0. Rows keep their statement
    /// alive, so a named statement would outlive a `BEGIN … COMMIT` around it.
    async fn catalog(
        &self,
        sql: &str,
        params: &[(&(dyn ToSql + Sync), Type)],
    ) -> Result<Vec<tokio_postgres::Row>, tokio_postgres::Error> {
        let r = if self.pooled {
            self.client.query_typed(sql, params).await
        } else {
            let values: Vec<&(dyn ToSql + Sync)> = params.iter().map(|(v, _)| *v).collect();
            self.client.query(sql, &values).await
        };
        match r {
            Err(e) => Err(self.settled(e).await),
            ok => ok,
        }
    }

    /// A server error of a request in the extended protocol, returned once the transaction
    /// status is the server's latest. tokio-postgres hands such an error over before it has
    /// read the `ReadyForQuery` that follows, so for a moment a transaction the error failed
    /// still looks open, and a COMMIT sent then (which the server turns into a rollback) would
    /// be taken for one that committed. The answer to an empty query comes after it.
    async fn settled(&self, e: tokio_postgres::Error) -> tokio_postgres::Error {
        if e.as_db_error().is_some() {
            let _ = self.client.simple_query("").await;
        }
        e
    }

    /// [`Self::catalog`] for exactly one row.
    async fn catalog_one(
        &self,
        sql: &str,
        params: &[(&(dyn ToSql + Sync), Type)],
    ) -> Result<tokio_postgres::Row, tokio_postgres::Error> {
        let r = if self.pooled {
            self.client.query_typed_one(sql, params).await
        } else {
            let values: Vec<&(dyn ToSql + Sync)> = params.iter().map(|(v, _)| *v).collect();
            self.client.query_one(sql, &values).await
        };
        match r {
            Err(e) => Err(self.settled(e).await),
            ok => ok,
        }
    }

    /// [`Self::catalog`] for at most one row.
    async fn catalog_opt(
        &self,
        sql: &str,
        params: &[(&(dyn ToSql + Sync), Type)],
    ) -> Result<Option<tokio_postgres::Row>, tokio_postgres::Error> {
        let r = if self.pooled {
            self.client.query_typed_opt(sql, params).await
        } else {
            let values: Vec<&(dyn ToSql + Sync)> = params.iter().map(|(v, _)| *v).collect();
            self.client.query_opt(sql, &values).await
        };
        match r {
            Err(e) => Err(self.settled(e).await),
            ok => ok,
        }
    }

    /// [`Self::pin`] for a body that already maps its errors.
    async fn pin_db<T>(&self, fut: impl Future<Output = DbResult<T>>) -> DbResult<T> {
        if !self.pooled || self.watch.tx_status() != TxStatus::Idle {
            return fut.await;
        }
        self.client.clear_type_cache();
        self.client.simple_query("BEGIN").await.map_err(map_err)?;
        let result = fut.await;
        let end = self
            .client
            .simple_query(if result.is_ok() { "COMMIT" } else { "ROLLBACK" })
            .await;
        let value = result?;
        end.map_err(map_err)?;
        Ok(value)
    }

    /// Runs `fut` (which may prepare named statements) inside a transaction when the
    /// connection is behind a transaction pooler and no transaction is open, so the
    /// statement is made, used and closed on the same server connection. Elsewhere (or
    /// inside the user's own transaction, which the pooler keeps on one server connection)
    /// it just runs `fut`. Call it after the open result is discarded.
    async fn pin<T, E: From<tokio_postgres::Error>>(
        &self,
        fut: impl Future<Output = Result<T, E>>,
    ) -> Result<T, E> {
        if !self.pooled || self.watch.tx_status() != TxStatus::Idle {
            return fut.await;
        }
        // Cached type lookups are named statements of an earlier server connection.
        self.client.clear_type_cache();
        self.client.simple_query("BEGIN").await?;
        let result = fut.await;
        let end = self
            .client
            .simple_query(if result.is_ok() { "COMMIT" } else { "ROLLBACK" })
            .await;
        let value = result?;
        end?;
        Ok(value)
    }

    /// [`text_sets`] of `sql`.
    async fn simple_sets(&self, sql: &str) -> (Vec<TextRows>, Option<DbError>) {
        match self.client.simple_query_raw(sql).await {
            Ok(s) => text_sets(s).await,
            Err(e) => (Vec::new(), Some(map_err(e))),
        }
    }

    /// Sends a cancel request for the running statement over a new connection.
    async fn send_cancel(&self) -> DbResult<()> {
        let socket = tokio::time::timeout(
            self.connect_timeout,
            pg_wire::open_socket(&self.addr.0, self.addr.1),
        )
        .await
        .map_err(|_| DbError::connection(trs!(DRIVERS_CANCEL_FAILED_CONNECTION_TIMED_OUT)))?
        .map_err(|e| DbError::connection(tr!(DRIVERS_CANCEL_FAILED_E, e)))?;
        // The host name only matters for TLS; any recorded name will do.
        let host = self.tls.1.clone();
        let token = self.client.cancel_token();
        let sent = token.cancel_query_raw(UntilClosed(socket, false), self.tls.connector(&host, None));
        // Waited for until the server has passed it on (see [`UntilClosed`]), within reason:
        // past that it was sent all the same.
        match tokio::time::timeout(self.connect_timeout, sent).await {
            Ok(r) => r.map_err(map_err),
            Err(_) => Ok(()),
        }
    }

    /// Ends the open result (if any) so the connection is free for the next request.
    async fn discard_cursor(&self, slot: &mut Option<OpenCursor>) {
        let Some(mut cur) = slot.take() else { return };
        if !cur.finished {
            self.discard_open(&mut cur).await;
        }
    }

    async fn discard_open(&self, cur: &mut OpenCursor) {
        // Small leftovers: just read them. Large ones: cancel on the server first.
        let drained = tokio::time::timeout(Duration::from_millis(150), cur.drain()).await;
        if drained.is_err() {
            let _ = self.send_cancel().await;
            cur.drain().await;
        }
    }

    /// The column types of `sql`, from `prepare`. Most failures leave it to the statement
    /// itself, which reports them the same way (a syntax error, several statements, one that
    /// can't be prepared). Not a cancel ("Stop", a statement timeout) or a lock wait that ran
    /// out: the `prepare` was waiting on a lock another session holds (an `ALTER TABLE`, a
    /// `TRUNCATE`), and sending the statement after it would only wait again, and run once the
    /// lock is let go, though the user had stopped it.
    async fn types_of(&self, sql: &str) -> DbResult<Option<Vec<String>>> {
        // Behind a transaction pooler the types come from the wire, as inside a transaction.
        if self.pooled {
            return Ok(None);
        }
        let stmt = match self.client.prepare(sql).await {
            Ok(stmt) => stmt,
            Err(e) if matches!(e.code(), Some(c) if *c == SqlState::QUERY_CANCELED || *c == SqlState::LOCK_NOT_AVAILABLE) => {
                return Err(map_err(e));
            }
            Err(_) => return Ok(None),
        };
        Ok(Some(
            stmt.columns()
                .iter()
                .map(|c| c.type_().name().to_owned())
                .collect(),
        ))
    }

    /// Starts a simple query. Column types come from `prepare` outside a transaction block;
    /// inside one, from the wire (a failing `prepare` would abort the user's transaction).
    async fn start(&self, sql: &str) -> DbResult<OpenCursor> {
        // `BEGIN` has no columns to ask about: the trip is saved before every change.
        let begin = matches!(leading_keyword(sql).as_str(), "BEGIN" | "START");
        let types = if self.watch.tx_status() == TxStatus::Idle && !begin {
            self.types_of(sql).await?
        } else {
            None
        };
        self.watch.clear_row_types();
        let stream = self.client.simple_query_raw(sql).await.map_err(map_err)?;
        Ok(OpenCursor::new(stream, types, Some(self.watch.clone())))
    }

    /// Runs a display query to completion (table pages).
    async fn query_all(&self, sql: &str, max_rows: usize) -> DbResult<QueryResult> {
        let mut cur = self.start(sql).await?;
        let result = cur.read(sql, max_rows).await;
        if !cur.finished {
            cur.drain().await;
        }
        Ok(result?.unwrap_or_default())
    }
}

/// Reads a simple query to its end: the rows of each statement that finished, as text, and the
/// error that stopped it.
async fn text_sets(stream: SimpleQueryStream) -> (Vec<TextRows>, Option<DbError>) {
    let mut stream = std::pin::pin!(stream);
    let mut sets = Vec::new();
    let mut rows: TextRows = Vec::new();
    let mut err = None;
    // On after an error: the transaction status comes last.
    while let Some(msg) = stream.next().await {
        match msg {
            Ok(SimpleQueryMessage::Row(r)) => rows.push((0..r.len()).map(|i| r.get(i).map(str::to_owned)).collect()),
            Ok(SimpleQueryMessage::CommandComplete(_)) => sets.push(std::mem::take(&mut rows)),
            Ok(_) => {}
            Err(e) if err.is_none() => {
                let server = e.as_db_error().is_some();
                err = Some(map_err(e));
                if !server {
                    break;
                }
            }
            Err(_) => break,
        }
    }
    (sets, err)
}

impl OpenCursor {
    /// A statement run with placeholder values; its columns come from `prepare`.
    fn rows(stream: RowStream, columns: Vec<ColumnMeta>) -> Self {
        Self {
            source: Source::Rows(Box::pin(stream)),
            types: None,
            watch: None,
            saw_rows: !columns.is_empty(),
            binary: Vec::new(),
            columns,
            lookahead: None,
            last_count: None,
            finished: false,
        }
    }

    /// The next message of a simple query (`None` at the end, and for a statement with values).
    async fn next_simple(&mut self) -> Option<Result<SimpleQueryMessage, tokio_postgres::Error>> {
        match &mut self.source {
            Source::Simple(s) => s.next().await,
            Source::Rows(_) => None,
        }
    }

    /// [`read`](Self::read) for a statement run with placeholder values: one result.
    async fn read_rows(&mut self, sql: &str, max: usize) -> DbResult<Option<QueryResult>> {
        let Source::Rows(stream) = &mut self.source else {
            return Ok(None);
        };
        let mut rows = Vec::new();
        if let Some(r) = self.lookahead.take() {
            rows.push(r);
        }
        let mut has_more = false;
        while let Some(row) = stream.next().await {
            let row = match row {
                Ok(r) => r,
                Err(e) => {
                    self.finished = true;
                    return Err(map_err(e));
                }
            };
            let cells: Vec<Cell> = (0..row.len())
                .map(|i| {
                    row.try_get::<_, PgCell>(i)
                        .map(|c| c.0)
                        .unwrap_or(Cell::Null)
                })
                .collect();
            if rows.len() == max {
                self.lookahead = Some(cells);
                has_more = true;
                break;
            }
            rows.push(cells);
        }
        let mut result = QueryResult {
            columns: self.columns.clone(),
            rows,
            has_more,
            is_query: self.saw_rows,
            ..Default::default()
        };
        if !has_more {
            self.finished = true;
            let kw = leading_keyword(sql);
            let is_dml = matches!(kw.as_str(), "INSERT" | "UPDATE" | "DELETE" | "MERGE")
                || (kw == "WITH" && !self.saw_rows);
            if is_dml {
                result.rows_affected = stream.rows_affected();
            }
            if !self.saw_rows && !kw.is_empty() {
                result.message = Some(kw);
            }
        }
        Ok(Some(result))
    }

    fn new(
        stream: SimpleQueryStream,
        types: Option<Vec<String>>,
        watch: Option<Arc<Watch>>,
    ) -> Self {
        Self {
            source: Source::Simple(Box::pin(stream)),
            types,
            watch,
            columns: Vec::new(),
            binary: Vec::new(),
            lookahead: None,
            saw_rows: false,
            last_count: None,
            finished: false,
        }
    }

    fn convert(&self, row: &SimpleQueryRow) -> Vec<Cell> {
        (0..row.len())
            .map(|i| match row.get(i) {
                None => Cell::Null,
                Some(v) if self.binary.get(i).copied().unwrap_or(false) => Cell::blob_from_hex(v),
                Some(v) => Cell::text(v),
            })
            .collect()
    }

    /// A result set starts: its columns and their types.
    fn describe(&mut self, cols: &[tokio_postgres::SimpleColumn]) {
        self.saw_rows = true;
        let wire = self
            .watch
            .as_ref()
            .and_then(|w| w.take_row_types())
            .filter(|w| w.len() == cols.len());
        let wire_types = wire.as_ref().map(|w| {
            w.iter()
                .map(|c| {
                    Type::from_oid(c.type_oid)
                        .map(|t| t.name().to_owned())
                        .unwrap_or_default()
                })
                .collect::<Vec<_>>()
        });
        let types = self
            .types
            .clone()
            .or(wire_types)
            .filter(|t| t.len() == cols.len())
            .unwrap_or_else(|| vec![String::new(); cols.len()]);
        self.columns = cols
            .iter()
            .enumerate()
            .zip(&types)
            .map(|((i, c), t)| {
                let origin = wire
                    .as_ref()
                    .and_then(|w| w.get(i))
                    .filter(|w| w.table_oid != 0)
                    .map(|w| ColumnOrigin {
                        table_oid: Some(w.table_oid),
                        attnum: Some(w.attnum),
                        ..Default::default()
                    });
                ColumnMeta::new(c.name(), t.as_str()).with_origin(origin)
            })
            .collect();
        self.binary = types.iter().map(|t| t == "bytea").collect();
    }

    /// A row with complete values (exports): `bytea` decoded from its `\x…` text.
    fn raw_row(&self, row: &SimpleQueryRow) -> Vec<RawValue> {
        (0..row.len())
            .map(|i| match row.get(i) {
                None => RawValue::Null,
                Some(v) if self.binary.get(i).copied().unwrap_or(false) => v
                    .strip_prefix("\\x")
                    .and_then(edit::decode_hex)
                    .map(RawValue::Bytes)
                    .unwrap_or_else(|| RawValue::Text(v.to_owned())),
                Some(v) => RawValue::Text(v.to_owned()),
            })
            .collect()
    }

    /// Reads up to `max` rows of the current statement's result, stopping at its end.
    /// `None` when the stream has no further statement.
    async fn read(&mut self, sql: &str, max: usize) -> DbResult<Option<QueryResult>> {
        if matches!(self.source, Source::Rows(_)) {
            return self.read_rows(sql, max).await;
        }
        let mut rows = Vec::new();
        let resumed = self.lookahead.is_some();
        if let Some(r) = self.lookahead.take() {
            rows.push(r);
        }
        let mut has_more = false;
        let mut complete = false;
        while let Some(msg) = self.next_simple().await {
            let msg = match msg {
                Ok(m) => m,
                Err(e) => {
                    if e.as_db_error().is_some() {
                        // The server still sends ReadyForQuery (with the transaction
                        // status) after the error; read it before reporting.
                        self.drain().await;
                    }
                    self.finished = true;
                    return Err(map_err(e));
                }
            };
            match msg {
                SimpleQueryMessage::RowDescription(cols) => self.describe(&cols),
                SimpleQueryMessage::Row(row) => {
                    if rows.len() == max {
                        self.lookahead = Some(self.convert(&row));
                        has_more = true;
                        break;
                    }
                    rows.push(self.convert(&row));
                }
                SimpleQueryMessage::CommandComplete(n) => {
                    self.last_count = Some(n);
                    complete = true;
                    break;
                }
                _ => {}
            }
        }
        if !has_more && !complete {
            self.finished = true;
            if !resumed && !self.saw_rows {
                return Ok(None);
            }
        }

        let mut result = QueryResult {
            columns: self.columns.clone(),
            rows,
            has_more,
            is_query: self.saw_rows,
            ..Default::default()
        };
        if !has_more {
            let kw = leading_keyword(sql);
            let is_dml = matches!(
                kw.as_str(),
                "INSERT" | "UPDATE" | "DELETE" | "MERGE" | "COPY"
            ) || (kw == "WITH" && !self.saw_rows);
            result.rows_affected = if is_dml { self.last_count } else { None };
            if !self.saw_rows && !kw.is_empty() {
                result.message = Some(kw);
            }
            // The next statement (if any) starts fresh.
            self.columns.clear();
            self.binary.clear();
            self.saw_rows = false;
            self.last_count = None;
        }
        Ok(Some(result))
    }

    async fn drain(&mut self) {
        self.lookahead = None;
        match &mut self.source {
            Source::Simple(s) => {
                while let Some(msg) = s.next().await {
                    if msg.is_err() {
                        break;
                    }
                }
            }
            Source::Rows(s) => {
                while let Some(row) = s.next().await {
                    if row.is_err() {
                        break;
                    }
                }
            }
        }
        self.finished = true;
    }
}

// ---------------------------------------------------------------------------------------
// TLS: tokio-postgres over rustls (`tls.rs` builds the config)
// ---------------------------------------------------------------------------------------

/// The socket a cancel request goes out on. tokio-postgres writes the request and shuts the
/// socket; shutting it here also waits until the server closes its side, which it does once it
/// has passed the cancel on to the statement's backend. So a cancel sent for something that has
/// finished meanwhile can't arrive during whatever is sent next on the connection.
struct UntilClosed(pg_wire::PgSocket, bool);

impl AsyncRead for UntilClosed {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.0).poll_read(cx, buf)
    }
}

impl AsyncWrite for UntilClosed {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.0).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.0).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        if !self.1 {
            std::task::ready!(Pin::new(&mut self.0).poll_shutdown(cx))?;
            self.1 = true;
        }
        let mut bytes = [0u8; 256];
        loop {
            let mut b = ReadBuf::new(&mut bytes);
            match std::task::ready!(Pin::new(&mut self.0).poll_read(cx, &mut b)) {
                Ok(()) if !b.filled().is_empty() => continue,
                // Closed (or broken): nothing more will come.
                _ => return Poll::Ready(Ok(())),
            }
        }
    }
}

/// The rustls config of a connection and the host name its certificate is checked against
/// (never the tunnel's 127.0.0.1).
#[derive(Clone)]
pub struct PgTls(Arc<rustls::ClientConfig>, String);

impl PgTls {
    fn connector(&self, domain: &str, watch: Option<Arc<Watch>>) -> PgTlsConnect {
        PgTlsConnect {
            config: self.0.clone(),
            domain: domain.to_owned(),
            watch,
            up: None,
        }
    }
}

pub struct PgTlsConnect {
    config: Arc<rustls::ClientConfig>,
    domain: String,
    /// Watches the decrypted side (the plain socket only sees TLS records).
    watch: Option<Arc<Watch>>,
    /// Set once the TLS handshake succeeded.
    up: Option<Arc<AtomicBool>>,
}

impl<S> TlsConnect<S> for PgTlsConnect
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    type Stream = PgTlsStream<S>;
    type Error = std::io::Error;
    type Future = Pin<Box<dyn Future<Output = std::io::Result<PgTlsStream<S>>> + Send>>;

    fn connect(self, stream: S) -> Self::Future {
        Box::pin(async move {
            let name = tls::server_name(&self.domain)
                .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e.message))?;
            let s = tokio_rustls::TlsConnector::from(self.config)
                .connect(name, stream)
                .await?;
            if let Some(up) = &self.up {
                up.store(true, Ordering::Relaxed);
            }
            Ok(PgTlsStream(Sniffer::new(s, self.watch.unwrap_or_default())))
        })
    }
}

pub struct PgTlsStream<S>(Sniffer<tokio_rustls::client::TlsStream<S>>);

impl<S: AsyncRead + AsyncWrite + Unpin> AsyncRead for PgTlsStream<S> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.get_mut().0).poll_read(cx, buf)
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> AsyncWrite for PgTlsStream<S> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.get_mut().0).poll_write(cx, buf)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.get_mut().0).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.get_mut().0).poll_shutdown(cx)
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> tokio_postgres::tls::TlsStream for PgTlsStream<S> {
    fn channel_binding(&self) -> ChannelBinding {
        // SCRAM without channel binding (SCRAM-SHA-256, not -PLUS), which every server takes.
        ChannelBinding::none()
    }
}

pub(crate) fn map_err(e: tokio_postgres::Error) -> DbError {
    if let Some(db) = e.as_db_error() {
        let code = db.code().code().to_owned();
        let mut out = DbError::query(db.message().to_owned());
        out.detail = db.detail().map(str::to_owned);
        out.hint = db.hint().map(str::to_owned);
        if let Some(w) = db.where_() {
            out.data = Some(Box::new(serde_json::json!({ "context": w })));
        }
        if let Some(ErrorPosition::Original(p)) = db.position() {
            out.position = Some(*p);
        }
        // Class 28: authorization; 3D000: database does not exist; 57P0x: shutdown.
        if code.starts_with("28") || code == "3D000" || code.starts_with("57P0") {
            out.kind = ErrorKind::Connection;
        }
        out.code = Some(code);
        return out;
    }
    if e.is_closed() {
        return DbError::connection(trs!(DRIVERS_CONNECTION_SERVER_WAS_LOST))
            .with_hint(trs!(DRIVERS_REFRESH_RECONNECT))
            .with_code(crate::error::CONNECTION_LOST);
    }
    // Include the source chain ("Connection refused (os error 61)" etc.).
    let mut msg = e.to_string();
    let mut src = std::error::Error::source(&e);
    while let Some(s) = src {
        let s_text = s.to_string();
        if !msg.contains(&s_text) {
            msg.push_str(": ");
            msg.push_str(&s_text);
        }
        src = s.source();
    }
    DbError::connection(msg)
}

/// Any value read as its text (`json` of `EXPLAIN (FORMAT JSON)`: its binary format is the text).
struct AnyText(String);

impl<'a> tokio_postgres::types::FromSql<'a> for AnyText {
    fn from_sql(
        _ty: &Type,
        raw: &'a [u8],
    ) -> Result<Self, Box<dyn std::error::Error + Sync + Send>> {
        Ok(AnyText(String::from_utf8(raw.to_vec())?))
    }

    fn accepts(_ty: &Type) -> bool {
        true
    }
}

fn qualified(table: &TableRef) -> String {
    match &table.schema {
        Some(s) => format!("{}.{}", quote_ident(s, '"'), quote_ident(&table.name, '"')),
        None => quote_ident(&table.name, '"'),
    }
}

#[async_trait]
impl DatabaseConnection for PgConnection {
    fn server_id(&self) -> Option<u64> {
        self.watch.backend_pid().map(u64::from)
    }

    async fn server_version(&self) -> DbResult<String> {
        let mut cur = self.cursor.lock().await;
        self.discard_cursor(&mut cur).await;
        let row = self.catalog_one("SELECT current_setting('server_version')", &[]).await
            .map_err(map_err)?;
        Ok(format!("PostgreSQL {}", row.get::<_, String>(0)))
    }

    async fn ping(&self) -> DbResult<()> {
        let mut cur = self.cursor.lock().await;
        self.discard_cursor(&mut cur).await;
        self.client.simple_query("").await.map_err(map_err)?;
        Ok(())
    }

    async fn list_databases(&self) -> DbResult<Vec<String>> {
        let mut cur = self.cursor.lock().await;
        self.discard_cursor(&mut cur).await;
        let rows = self.catalog(
                "SELECT datname FROM pg_database \
                 WHERE datallowconn AND NOT datistemplate ORDER BY datname",
                &[],
            ).await
            .map_err(map_err)?;
        Ok(rows.iter().map(|r| r.get(0)).collect())
    }

    async fn close(&self) -> DbResult<()> {
        let mut cur = self.cursor.lock().await;
        if let Some(c) = cur.as_ref() {
            if !c.finished {
                let _ = self.send_cancel().await;
            }
        }
        *cur = None;
        // Dropping the client closes the socket; the I/O task then ends on its own.
        self.io_task.abort();
        Ok(())
    }
}

impl PgConnection {
    /// [`RelationalConnection::text_rows_many`], whatever the statements are.
    async fn many(&self, sqls: &[String]) -> Vec<DbResult<TextRows>> {
        let mut cur = self.cursor.lock().await;
        self.discard_cursor(&mut cur).await;
        let _busy = Running::start(&self.running);
        let mut out: Vec<DbResult<TextRows>> = Vec::with_capacity(sqls.len());
        // Statements to send one at a time.
        let mut alone = 0usize;
        while out.len() < sqls.len() {
            let rest = &sqls[out.len()..];
            let n = if alone > 0 { 1 } else { super::ahead::fits(rest) };
            alone = alone.saturating_sub(1);
            let chunk = &rest[..n];
            self.watch.clear_row_types();
            if self.watch.tx_status() == TxStatus::Idle {
                let text = match chunk {
                    [one] => one.clone(),
                    _ => chunk.iter().map(|s| format!("BEGIN;\n{s}\n;COMMIT;\n")).collect(),
                };
                let (mut got, err) = self.simple_sets(&text).await;
                // An empty statement (a comment) has no answer: which is whose can't be told.
                let short = n > 1 && got.len() < 3 * n;
                if n > 1 {
                    got = got.into_iter().skip(1).step_by(3).collect();
                    // An error leaves the transaction it happened in open. (Again: a Stop may hit
                    // the ROLLBACK.)
                    for _ in 0..3 {
                        if self.watch.tx_status() == TxStatus::Idle || self.client.is_closed() {
                            break;
                        }
                        self.simple_sets("ROLLBACK").await;
                    }
                }
                got.truncate(n);
                match err {
                    Some(e) if n == 1 || e.kind == ErrorKind::Connection => out.push(Err(e)),
                    // That is the answer, not asked again.
                    Some(e) if super::ahead::gave_up(&e) => {
                        out.extend(got.into_iter().map(Ok));
                        out.push(Err(e));
                    }
                    Some(e) => {
                        // The one that failed goes again by itself: its error is then its own,
                        // not one about the whole text. One the server can't read has the whole
                        // message refused: each alone.
                        alone = if got.is_empty() && e.code.as_deref() == Some("42601") { n } else { 1 };
                        out.extend(got.into_iter().map(Ok));
                    }
                    // Fewer results than statements: never hand one the rows of another. (More: the
                    // last one, the only one that may hold the user's text.)
                    None if short => alone = n,
                    None if got.is_empty() => out.push(Ok(Vec::new())),
                    None => out.extend(got.into_iter().map(Ok)),
                }
            } else {
                let mut sent = Vec::with_capacity(n);
                for s in chunk {
                    sent.push(self.client.simple_query_raw(s).await);
                }
                for s in sent {
                    out.push(match s {
                        Ok(s) => match text_sets(s).await {
                            (_, Some(e)) => Err(e),
                            (mut sets, None) => Ok(sets.pop().unwrap_or_default()),
                        },
                        Err(e) => Err(map_err(e)),
                    });
                }
            }
            // (Those of a chunk sent as messages of their own are all answered: they were sent.)
            if out.iter().rev().take(n).any(|r| r.as_ref().is_err_and(super::ahead::gave_up)) {
                break;
            }
        }
        self.watch.clear_row_types();
        out
    }
}

#[async_trait]
impl RelationalConnection for PgConnection {
    async fn list_schemas(&self, database: &str) -> DbResult<Vec<String>> {
        self.ensure_database(database)?;
        let mut cur = self.cursor.lock().await;
        self.discard_cursor(&mut cur).await;
        let rows = self.catalog(
                "SELECT nspname FROM pg_namespace \
                 WHERE nspname NOT LIKE 'pg\\_%' AND nspname <> 'information_schema' \
                 ORDER BY nspname = 'public' DESC, nspname",
                &[],
            ).await
            .map_err(map_err)?;
        Ok(rows.iter().map(|r| r.get(0)).collect())
    }

    async fn list_tables(&self, database: &str, schema: Option<&str>) -> DbResult<Vec<TableInfo>> {
        self.ensure_database(database)?;
        let schema = schema.unwrap_or("public");
        let mut cur = self.cursor.lock().await;
        self.discard_cursor(&mut cur).await;
        let rows = self.catalog(
                "SELECT c.relname, c.relkind::text FROM pg_class c \
                 JOIN pg_namespace n ON n.oid = c.relnamespace \
                 WHERE n.nspname = $1 AND c.relkind IN ('r', 'p', 'v', 'm', 'f') \
                 ORDER BY c.relname",
                &[(&schema, Type::TEXT)],
            ).await
            .map_err(map_err)?;
        Ok(rows
            .iter()
            .map(|r| {
                let kind: String = r.get(1);
                TableInfo {
                    name: r.get(0),
                    kind: if kind == "v" || kind == "m" {
                        TableKind::View
                    } else {
                        TableKind::Table
                    },
                }
            })
            .collect())
    }

    async fn list_columns(&self, table: &TableRef) -> DbResult<Vec<ColumnInfo>> {
        self.ensure_database(&table.database)?;
        let schema = table.schema.as_deref().unwrap_or("public");
        let mut cur = self.cursor.lock().await;
        self.discard_cursor(&mut cur).await;
        let rows = self.catalog(
                "SELECT a.attname, format_type(a.atttypid, a.atttypmod), NOT a.attnotnull, \
                   pg_get_expr(d.adbin, d.adrelid), \
                   COALESCE(a.attnum = ANY(i.indkey), false) \
                 FROM pg_attribute a \
                 JOIN pg_class c ON c.oid = a.attrelid \
                 JOIN pg_namespace n ON n.oid = c.relnamespace \
                 LEFT JOIN pg_attrdef d ON d.adrelid = a.attrelid AND d.adnum = a.attnum \
                 LEFT JOIN pg_index i ON i.indrelid = c.oid AND i.indisprimary \
                 WHERE n.nspname = $1 AND c.relname = $2 AND a.attnum > 0 AND NOT a.attisdropped \
                 ORDER BY a.attnum",
                &[(&schema, Type::TEXT), (&table.name, Type::TEXT)],
            ).await
            .map_err(map_err)?;
        Ok(rows
            .iter()
            .map(|r| ColumnInfo {
                name: r.get(0),
                type_name: r.get(1),
                nullable: r.get(2),
                default_value: r.get(3),
                primary_key: r.get(4),
            })
            .collect())
    }

    async fn completion_schema(&self, database: &str) -> DbResult<Vec<CompletionTable>> {
        self.ensure_database(database)?;
        let mut cur = self.cursor.lock().await;
        self.discard_cursor(&mut cur).await;
        let rows = self.catalog(
                "SELECT table_schema::text, table_name::text, column_name::text \
                 FROM information_schema.columns \
                 WHERE table_schema NOT IN ('pg_catalog', 'information_schema') \
                 ORDER BY table_schema, table_name, ordinal_position",
                &[],
            ).await
            .map_err(map_err)?;
        let mut out: Vec<CompletionTable> = Vec::new();
        for r in rows {
            let schema: String = r.get(0);
            let table: String = r.get(1);
            let column: String = r.get(2);
            match out.last_mut() {
                Some(t) if t.name == table && t.schema.as_deref() == Some(schema.as_str()) => {
                    t.columns.push(column)
                }
                _ => out.push(CompletionTable {
                    schema: Some(schema),
                    name: table,
                    columns: vec![column],
                }),
            }
        }
        Ok(out)
    }

    async fn fetch_page(&self, req: &PageRequest) -> DbResult<QueryResult> {
        self.ensure_database(&req.table.database)?;
        let order = req.order_by('"', |desc| {
            if desc {
                "DESC NULLS LAST"
            } else {
                "ASC NULLS FIRST"
            }
        });
        let limit = req.limit.max(1) as usize;
        let sql = format!(
            "SELECT * FROM {}{}{order} LIMIT {} OFFSET {}",
            qualified(&req.table),
            where_clause(req.filter.as_deref())?,
            limit + 1,
            req.offset
        );
        let mut cur = self.cursor.lock().await;
        self.discard_cursor(&mut cur).await;
        let mut result = self.query_all(&sql, limit + 1).await?;
        if result.rows.len() > limit {
            result.rows.truncate(limit);
            result.has_more = true;
        }
        result.rows_affected = None;
        result.message = None;
        Ok(result)
    }

    async fn count_rows(&self, table: &TableRef, filter: Option<&str>) -> DbResult<u64> {
        self.ensure_database(&table.database)?;
        let sql = format!(
            "SELECT count(*) FROM {}{}",
            qualified(table),
            where_clause(filter)?
        );
        let mut cur = self.cursor.lock().await;
        self.discard_cursor(&mut cur).await;
        let row = self.catalog_one(&sql, &[]).await.map_err(map_err)?;
        Ok(row.get::<_, i64>(0).max(0) as u64)
    }

    async fn table_meta(&self, table: &TableRef) -> DbResult<TableMeta> {
        self.ensure_database(&table.database)?;
        let schema = table.schema.as_deref().unwrap_or("public");
        let mut cur = self.cursor.lock().await;
        self.discard_cursor(&mut cur).await;
        let rel = self.catalog_opt(
                "SELECT c.oid, c.relkind::text FROM pg_class c \
                 JOIN pg_namespace n ON n.oid = c.relnamespace \
                 WHERE n.nspname = $1 AND c.relname = $2",
                &[(&schema, Type::TEXT), (&table.name, Type::TEXT)],
            ).await
            .map_err(map_err)?
            .ok_or_else(|| {
                DbError::query(tr!(DRIVERS_TABLE_NAME_NOT_FOUND, name = table.name))
                    .with_hint(trs!(DRIVERS_TABLE_MAY_HAVE_BEEN_DELETED))
            })?;
        let oid: u32 = rel.get(0);
        let object = match rel.get::<_, String>(1).as_str() {
            "v" => ObjectKind::View,
            "m" => ObjectKind::MaterializedView,
            "f" => ObjectKind::ForeignTable,
            _ => ObjectKind::Table,
        };
        // Domains resolve to their base type; enums bring their labels.
        let rows = self.catalog(
                "SELECT a.attname::text, format_type(a.atttypid, a.atttypmod), \
                   COALESCE(bt.typname, t.typname)::text, NOT a.attnotnull, \
                   pg_get_expr(d.adbin, d.adrelid), a.attidentity::text, a.attgenerated::text, \
                   CASE WHEN COALESCE(bt.typtype, t.typtype) = 'e' THEN ARRAY( \
                     SELECT e.enumlabel::text FROM pg_enum e \
                     WHERE e.enumtypid = COALESCE(bt.oid, t.oid) ORDER BY e.enumsortorder) END \
                 FROM pg_attribute a \
                 JOIN pg_type t ON t.oid = a.atttypid \
                 LEFT JOIN pg_type bt ON t.typtype = 'd' AND bt.oid = t.typbasetype \
                 LEFT JOIN pg_attrdef d ON d.adrelid = a.attrelid AND d.adnum = a.attnum \
                 WHERE a.attrelid = $1 AND a.attnum > 0 AND NOT a.attisdropped \
                 ORDER BY a.attnum",
                &[(&oid, Type::OID)],
            ).await
            .map_err(map_err)?;
        let columns = rows
            .iter()
            .map(|r| {
                let default: Option<String> = r.get(4);
                let identity: String = r.get(5);
                let generated: String = r.get(6);
                edit::classify(
                    DbKind::Postgres,
                    RawColumn {
                        name: r.get(0),
                        type_name: r.get(1),
                        base: r.get(2),
                        nullable: r.get(3),
                        auto: !identity.is_empty()
                            || default
                                .as_deref()
                                .is_some_and(|d| d.starts_with("nextval(")),
                        identity_always: identity == "a",
                        generated: !generated.is_empty(),
                        default,
                        values: r.get(7),
                    },
                )
            })
            .collect();
        // Primary key first, then unique indexes; no partial or expression indexes.
        let indexes = self.catalog(
                "SELECT i.indisprimary, ci.relname::text, array_agg(a.attname::text ORDER BY k.ord) \
                 FROM pg_index i \
                 JOIN pg_class ci ON ci.oid = i.indexrelid \
                 CROSS JOIN LATERAL unnest(i.indkey::int2[]) WITH ORDINALITY AS k(attnum, ord) \
                 JOIN pg_attribute a ON a.attrelid = i.indrelid AND a.attnum = k.attnum \
                 WHERE i.indrelid = $1 AND (i.indisprimary OR i.indisunique) AND i.indisvalid \
                   AND i.indpred IS NULL AND i.indexprs IS NULL AND k.ord <= i.indnkeyatts \
                 GROUP BY i.indexrelid, i.indisprimary, ci.relname \
                 ORDER BY i.indisprimary DESC, ci.relname",
                &[(&oid, Type::OID)],
            ).await
            .map_err(map_err)?;
        let mut primary = Vec::new();
        let mut uniques = Vec::new();
        for r in indexes {
            let cols: Vec<String> = r.get(2);
            if r.get::<_, bool>(0) {
                primary = cols;
            } else {
                uniques.push(UniqueIndex {
                    name: r.get(1),
                    columns: cols,
                });
            }
        }
        Ok(edit::table_meta(
            object,
            table,
            columns,
            primary,
            uniques,
            None,
            DbKind::Postgres,
        ))
    }

    async fn query_shape(&self, sql: &str) -> DbResult<QueryShape> {
        let mut cur = self.cursor.lock().await;
        self.discard_cursor(&mut cur).await;
        // The extended protocol takes exactly one statement: nothing after it can run.
        let body = statement_body(sql);
        let explain = format!("EXPLAIN (VERBOSE, FORMAT JSON) {body}");
        // Prepare and run on one server connection behind a transaction pooler.
        let text = self.pin_db(async {
        let stmt = self
            .client
            .prepare(explain.as_str())
            .await
            .map_err(map_err)?;
        let text = if stmt.params().is_empty() {
            let rows = self.client.query(&stmt, &[]).await.map_err(map_err)?;
            rows.first()
                .map(|r| r.try_get::<_, AnyText>(0))
                .transpose()
                .map_err(|e| DbError::internal(tr!(DRIVERS_COULDNT_READ_MONGO_PLAN, e)))?
                .map(|t| t.0)
        } else {
            // A statement run with parameters ($1, …) has no values here: PostgreSQL 16
            // and later plan it without them (simple protocol: nothing to bind; the
            // prepare above proved it is one statement). Older servers refuse, and the
            // result stays read-only.
            let generic = format!("EXPLAIN (VERBOSE, FORMAT JSON, GENERIC_PLAN) {body}");
            let msgs = self
                .client
                .simple_query(generic.as_str())
                .await
                .map_err(map_err)?;
            msgs.iter().find_map(|m| match m {
                tokio_postgres::SimpleQueryMessage::Row(r) => r.get(0).map(str::to_owned),
                _ => None,
            })
        };
        Ok(text)
        })
        .await?
        .ok_or_else(|| DbError::query(trs!(DRIVERS_NO_PLAN)))?;
        let plan: serde_json::Value = serde_json::from_str(&text)
            .map_err(|e| DbError::internal(tr!(DRIVERS_PLAN_ISNT_JSON_E, e)))?;
        // Partitions belong to their partitioned table.
        let relations = result_edit::pg_plan_relations(&plan);
        let mut roots: HashMap<(String, String), (String, String)> = HashMap::new();
        if !relations.is_empty() && plan.to_string().contains("\"Append\"") {
            let (schemas, names): (Vec<String>, Vec<String>) = relations.into_iter().unzip();
            let found = self.catalog(
                    "SELECT n.nspname::text, c.relname::text, rn.nspname::text, r.relname::text \
                     FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
                     JOIN pg_class r ON r.oid = pg_partition_root(c.oid) \
                     JOIN pg_namespace rn ON rn.oid = r.relnamespace \
                     WHERE c.relispartition AND n.nspname = ANY($1) AND c.relname = ANY($2)",
                    &[(&schemas, Type::TEXT_ARRAY), (&names, Type::TEXT_ARRAY)],
                ).await
                .unwrap_or_default();
            for r in found {
                roots.insert((r.get(0), r.get(1)), (r.get(2), r.get(3)));
            }
        }
        Ok(result_edit::pg_plan_shape(&plan, &|s, r| {
            roots
                .get(&(s.to_owned(), r.to_owned()))
                .cloned()
                .unwrap_or_else(|| (s.to_owned(), r.to_owned()))
        }))
    }

    /// `COPY … FROM STDIN` in text format: the fastest way in, about one buffer per megabyte.
    async fn bulk_insert(
        &self,
        table: &str,
        columns: &[String],
        rows: Vec<Vec<Param>>,
    ) -> DbResult<u64> {
        use futures_util::SinkExt;
        let mut cur = self.cursor.lock().await;
        self.discard_cursor(&mut cur).await;
        let _busy = Running::start(&self.running);
        let sql = format!("COPY {table} ({}) FROM STDIN", columns.join(", "));
        self.pin_db(async {
        let sink = self
            .client
            .copy_in::<_, bytes::Bytes>(&sql)
            .await
            .map_err(map_err)?;
        let mut sink = std::pin::pin!(sink);
        let mut buf = String::with_capacity(1 << 20);
        for row in &rows {
            for (i, v) in row.iter().enumerate() {
                if i > 0 {
                    buf.push('\t');
                }
                copy_value(&mut buf, v);
            }
            buf.push('\n');
            if buf.len() >= 1 << 20 {
                let chunk = std::mem::replace(&mut buf, String::with_capacity(1 << 20));
                sink.send(bytes::Bytes::from(chunk))
                    .await
                    .map_err(map_err)?;
            }
        }
        if !buf.is_empty() {
            sink.send(bytes::Bytes::from(buf)).await.map_err(map_err)?;
        }
        sink.as_mut().finish().await.map_err(map_err)
        })
        .await
    }

    async fn exec_params(&self, sql: &str, params: Vec<Param>) -> DbResult<ParamResult> {
        let mut cur = self.cursor.lock().await;
        self.discard_cursor(&mut cur).await;
        let _busy = Running::start(&self.running);
        let values: Vec<TextParam> = params.iter().map(|p| TextParam(p.as_text())).collect();
        self.pin_db(async {
        let stream = self
            .client
            .query_raw(sql, values.iter().map(|v| v as &(dyn ToSql + Sync)))
            .await
            .map_err(map_err)?;
        let mut stream = std::pin::pin!(stream);
        let mut out = ParamResult::default();
        while let Some(row) = stream.next().await {
            let row = row.map_err(map_err)?;
            let cells = (0..row.len())
                .map(|i| {
                    row.try_get::<_, Option<String>>(i)
                        .map(|v| v.map_or(Cell::Null, Cell::Text))
                        .map_err(|e| {
                            DbError::internal(tr!(DRIVERS_COULDNT_READ_COLUMN_NUMBER_E, number = i + 1, e))
                        })
                })
                .collect::<DbResult<Vec<_>>>()?;
            out.rows.push(cells);
        }
        out.affected = stream.rows_affected().unwrap_or(out.rows.len() as u64);
        Ok(out)
        })
        .await
    }

    async fn execute_params(
        &self,
        sql: &str,
        params: Vec<Param>,
        max_rows: usize,
    ) -> DbResult<Vec<QueryResult>> {
        let mut cur = self.cursor.lock().await;
        self.discard_cursor(&mut cur).await;
        let _busy = Running::start(&self.running);
        let typed: Vec<Type> = params
            .iter()
            .map(|p| match p {
                Param::Int(_) | Param::UInt(_) => Type::INT8,
                Param::Float(_) | Param::Double(_) => Type::FLOAT8,
                Param::Bytes(_) => Type::BYTEA,
                Param::Null | Param::Text(_) => Type::TEXT,
            })
            .collect();
        let describe = |stmt: &tokio_postgres::Statement| -> Prepared {
            Prepared {
                columns: stmt
                    .columns()
                    .iter()
                    .map(|c| {
                        let origin = c.table_oid().filter(|o| *o != 0).map(|oid| ColumnOrigin {
                            table_oid: Some(oid),
                            attnum: c.column_id(),
                            ..Default::default()
                        });
                        ColumnMeta::new(c.name(), c.type_().name()).with_origin(origin)
                    })
                    .collect(),
                params: stmt.params().to_vec(),
                // Types the binary decoder does not know (`record`, `tsquery`, geometric,
                // extension types) come back as text instead.
                decodable: stmt
                    .columns()
                    .iter()
                    .all(|c| super::pg_binary::decodable(c.type_())),
            }
        };
        // Behind a transaction pooler (no transaction open): describe the statement on one
        // server connection and close it there, then run it as an unnamed statement, which
        // lives only for this request. Elsewhere: keep the prepared statement and run it.
        let (prepared, stmt) = if self.pooled && self.watch.tx_status() == TxStatus::Idle {
            let first = self
                .pin(async { self.client.prepare(sql).await.map(|s| describe(&s)) })
                .await;
            let prepared = match first {
                Ok(p) => p,
                Err(e) if e.code() == Some(&SqlState::INDETERMINATE_DATATYPE) => self
                    .pin(async { self.client.prepare_typed(sql, &typed).await.map(|s| describe(&s)) })
                    .await
                    .map_err(map_err)?,
                Err(e) => return Err(map_err(e)),
            };
            (prepared, None)
        } else {
            let stmt = match self.client.prepare(sql).await {
                Ok(s) => s,
                // `$1 IS NULL` and the like: the server cannot tell the type. Outside a
                // transaction (a failed Parse would abort it) try again with the types the
                // values were given.
                Err(e)
                    if e.code() == Some(&SqlState::INDETERMINATE_DATATYPE)
                        && self.watch.tx_status() == TxStatus::Idle =>
                {
                    self.client
                        .prepare_typed(sql, &typed)
                        .await
                        .map_err(map_err)?
                }
                Err(e) => return Err(map_err(self.settled(e).await)),
            };
            (describe(&stmt), Some(stmt))
        };
        let columns = prepared.columns;
        // `prepare` succeeded, so this is one statement.
        if params.is_empty() && !prepared.decodable {
            drop(stmt);
            let mut open = self.start(sql).await?;
            let mut result = open.read(sql, max_rows).await?.unwrap_or_default();
            for (c, meta) in result.columns.iter_mut().zip(&columns) {
                c.origin = meta.origin.clone();
            }
            if result.has_more {
                *cur = Some(open);
            } else {
                while open.read(sql, max_rows).await?.is_some() {}
            }
            return Ok(vec![result]);
        }
        let values: Vec<TextParam> = params.iter().map(|p| TextParam(p.as_text())).collect();
        let stream = match &stmt {
            Some(stmt) => self
                .client
                .query_raw(stmt, values.iter().map(|v| v as &(dyn ToSql + Sync)))
                .await,
            None => self
                .client
                .query_typed_raw(
                    sql,
                    values
                        .iter()
                        .map(|v| v as &(dyn ToSql + Sync))
                        .zip(prepared.params.iter().cloned()),
                )
                .await,
        };
        let stream = match stream {
            Ok(s) => s,
            Err(e) => return Err(map_err(self.settled(e).await)),
        };
        let mut open = OpenCursor::rows(stream, columns);
        let result = match open.read(sql, max_rows).await {
            Ok(r) => r.unwrap_or_default(),
            Err(e) => {
                // As in `settled`: the transaction status after the error, first.
                if e.kind != ErrorKind::Connection {
                    let _ = self.client.simple_query("").await;
                }
                return Err(e);
            }
        };
        if result.has_more {
            *cur = Some(open);
        }
        Ok(vec![result])
    }

    async fn execute(&self, sql: &str, max_rows: usize) -> DbResult<Vec<QueryResult>> {
        let mut cur = self.cursor.lock().await;
        self.discard_cursor(&mut cur).await;
        let _busy = Running::start(&self.running);
        let mut open = self.start(sql).await?;
        let mut sets = Vec::new();
        while let Some(result) = open.read(sql, max_rows).await? {
            let more = result.has_more;
            sets.push(result);
            if more {
                // Keep the stream for "load more".
                *cur = Some(open);
                return Ok(sets);
            }
        }
        if sets.is_empty() {
            sets.push(QueryResult::default());
        }
        Ok(sets)
    }

    fn one_trip(&self) -> bool {
        true
    }

    /// Inside a transaction each statement is a message of its own, sent without waiting for
    /// the answers: an error then leaves the ones after it exactly as if they had been sent one
    /// by one. Outside, all in one message: a pooler in transaction mode may hand each message
    /// to another server, and some don't take a second one before the first is answered; and the
    /// first that fails takes back those after it. Simple queries either way: no prepared
    /// statement, named or not.
    ///
    /// Never holding a lock while waiting for the next one, as when sent one by one: a message
    /// is one transaction unless it says otherwise, and reading a view's definition locks its
    /// tables to the end of it. So each statement in it gets its own `BEGIN … COMMIT` (a bare
    /// `COMMIT` would do, with a warning in the server's log every time).
    async fn text_rows_many(&self, sqls: &[String]) -> Vec<DbResult<TextRows>> {
        super::ahead::assert_one_each(DbKind::Postgres, sqls);
        self.many(sqls).await
    }

    async fn stream_rows(&self, sql: &str, tx: RowSender) -> DbResult<u64> {
        let mut slot = self.cursor.lock().await;
        self.discard_cursor(&mut slot).await;
        let _busy = Running::start(&self.running);
        let mut cur = self.start(sql).await?;
        let mut started = false;
        let mut sent = 0u64;
        let mut batch = Vec::with_capacity(STREAM_BATCH);
        while let Some(msg) = cur.next_simple().await {
            let msg = match msg {
                Ok(m) => m,
                Err(e) => {
                    if e.as_db_error().is_some() {
                        cur.drain().await;
                    }
                    return Err(map_err(e));
                }
            };
            match msg {
                SimpleQueryMessage::RowDescription(cols) => {
                    if started {
                        break; // a second statement's result: not part of the export
                    }
                    started = true;
                    cur.describe(&cols);
                    if tx
                        .send(RowBatch::Columns(cur.columns.clone()))
                        .await
                        .is_err()
                    {
                        return Ok(0);
                    }
                }
                SimpleQueryMessage::Row(row) => {
                    batch.push(cur.raw_row(&row));
                    if batch.len() == STREAM_BATCH {
                        sent += batch.len() as u64;
                        let full = std::mem::replace(&mut batch, Vec::with_capacity(STREAM_BATCH));
                        if tx.send(RowBatch::Rows(full)).await.is_err() {
                            // Export cancelled: stop the server instead of reading every row.
                            let _ = self.send_cancel().await;
                            return Ok(sent);
                        }
                    }
                }
                SimpleQueryMessage::CommandComplete(_) if started => break,
                _ => {}
            }
        }
        if !started {
            return Err(DbError::query(trs!(
                DRIVERS_STATEMENT_RETURNS_NO_RESULT_SET
            )));
        }
        if !batch.is_empty() {
            sent += batch.len() as u64;
            let _ = tx.send(RowBatch::Rows(batch)).await;
        }
        cur.drain().await;
        Ok(sent)
    }

    async fn fetch_more(&self, max_rows: usize) -> DbResult<QueryResult> {
        let mut slot = self.cursor.lock().await;
        let cur = slot
            .as_mut()
            .ok_or_else(|| DbError::query(trs!(DRIVERS_THERE_NO_MORE_RESULTS_LOAD)))?;
        let busy = Running::start(&self.running);
        let result = cur.read("", max_rows).await;
        drop(busy);
        let mut result = match result {
            Ok(Some(r)) => r,
            Ok(None) => QueryResult::default(),
            Err(e) => {
                *slot = None;
                return Err(e);
            }
        };
        if !result.has_more {
            // This result is complete; results of later statements are not shown.
            if let Some(mut c) = slot.take() {
                if !c.finished {
                    self.discard_open(&mut c).await;
                }
            }
        }
        // Keep the original statement's kind (the empty sql above has no keyword).
        result.is_query = true;
        result.rows_affected = None;
        result.message = None;
        Ok(result)
    }

    async fn cancel(&self) -> DbResult<bool> {
        // Sent even when no call is waiting here: a call that stopped waiting (dropped at a
        // timeout) leaves its statement running on the server. An idle backend ignores it.
        let was = self.running.load(Ordering::SeqCst);
        self.send_cancel().await?;
        Ok(was)
    }

    fn tx_status(&self) -> TxStatus {
        self.watch.tx_status()
    }

    fn transaction_pooled(&self) -> bool {
        self.pooled
    }

    fn standard_strings(&self) -> bool {
        self.watch.standard_strings()
    }

    fn tls_negotiated(&self) -> Option<bool> {
        Some(self.tls_up.load(Ordering::Relaxed))
    }

    async fn alive(&self) -> bool {
        // The I/O task ends when the server closes the socket (restart, terminated backend,
        // tunnel gone); no request needed.
        !self.client.is_closed() && !self.io_task.is_finished()
    }
}

/// What `execute_params` needs to know of a prepared statement.
struct Prepared {
    columns: Vec<ColumnMeta>,
    params: Vec<Type>,
    decodable: bool,
}

/// A parameter sent in text format: the server parses it as whatever type the statement
/// needs (numeric, uuid, jsonb, arrays, enums…), exactly as if it were typed, so no value
/// goes through a Rust type and loses precision on the way.
#[derive(Debug)]
struct TextParam(Option<String>);

impl ToSql for TextParam {
    fn to_sql(
        &self,
        _ty: &Type,
        out: &mut bytes::BytesMut,
    ) -> Result<IsNull, Box<dyn std::error::Error + Sync + Send>> {
        match &self.0 {
            None => Ok(IsNull::Yes),
            Some(s) => {
                out.extend_from_slice(s.as_bytes());
                Ok(IsNull::No)
            }
        }
    }

    fn accepts(_ty: &Type) -> bool {
        true
    }

    fn encode_format(&self, _ty: &Type) -> Format {
        Format::Text
    }

    to_sql_checked!();
}

impl PgConnection {
    fn ensure_database(&self, database: &str) -> DbResult<()> {
        if database.is_empty() || database == self.database {
            Ok(())
        } else {
            Err(DbError::internal(tr!(
                DRIVERS_CONNECTION_BELONGS_DATABASE_DATABASE_CANT,
                database = self.database,
                wanted = database
            )))
        }
    }
}

/// One value of a `COPY … FROM STDIN` row in text format: `\N` for NULL, backslash escapes
/// for the separators.
fn copy_value(buf: &mut String, v: &Param) {
    use std::fmt::Write;
    match v {
        Param::Null => buf.push_str("\\N"),
        Param::Int(i) => {
            let _ = write!(buf, "{i}");
        }
        Param::UInt(u) => {
            let _ = write!(buf, "{u}");
        }
        Param::Text(s) => copy_escape(buf, s),
        other => copy_escape(buf, &other.as_text().unwrap_or_default()),
    }
}

fn copy_escape(buf: &mut String, s: &str) {
    for c in s.chars() {
        match c {
            '\\' => buf.push_str("\\\\"),
            '\t' => buf.push_str("\\t"),
            '\n' => buf.push_str("\\n"),
            '\r' => buf.push_str("\\r"),
            c => buf.push(c),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A connection to the server in `var`; `None`, said on the terminal, without one.
    async fn from_env(var: &str, pooled: bool) -> Option<PgConnection> {
        let Some(url) = std::env::var(var).ok().filter(|u| !u.is_empty()) else {
            use std::io::Write;
            let _ = writeln!(std::io::stderr(), "SKIPPED an_empty_statement_shifts_no_answer: {var} not set");
            return None;
        };
        let p: tokio_postgres::Config = url.parse().unwrap();
        let host = match p.get_hosts().first() {
            Some(tokio_postgres::config::Host::Tcp(h)) => h.clone(),
            _ => "localhost".into(),
        };
        let config = serde_json::from_value(serde_json::json!({
            "id": "", "name": "", "kind": "postgres", "environment": "test", "host": host, "port": p.get_ports().first(),
            "user": p.get_user(), "database": p.get_dbname(), "sslMode": "disable", "savePassword": false, "transactionPool": pooled,
        }))
        .unwrap();
        let password = p.get_password().map(|p| String::from_utf8_lossy(p).into_owned());
        let params = ConnectParams { config: &config, password: password.as_deref(), database: None, endpoint: None, tls_passphrase: None, found_rows: false, sentinel_password: None };
        Some(PgConnection::connect(&params).await.unwrap())
    }

    /// Nothing sends an empty statement in a batch (`assert_one_each`), and if it did, the ones
    /// after it would still get their own answers. Nor does a user's text of several at the end
    /// have everything asked again.
    #[tokio::test]
    async fn an_empty_statement_shifts_no_answer() {
        for (var, pooled) in [("TEST_PG_URL", false), ("TEST_PGBOUNCER_URL", true)] {
            let Some(conn) = from_env(var, pooled).await else { continue };
            let ask = async |sqls: &[&str]| {
                let sqls: Vec<String> = sqls.iter().map(|s| (*s).to_owned()).collect();
                let got = conn.many(&sqls).await;
                got.into_iter().map(|r| r.unwrap().first().and_then(|r| r.first().cloned().flatten()).unwrap_or_default()).collect::<Vec<_>>()
            };
            for empty in ["", "  \n", ";", "-- nothing", "/* nothing */"] {
                let what = format!("{var} {empty:?}");
                assert_eq!(ask(&["SELECT 1", empty, "SELECT 3", "SELECT 4"]).await, ["1", "", "3", "4"], "{what}");
                assert_eq!(ask(&[empty, "SELECT 2", empty, "SELECT 4", empty]).await, ["", "2", "", "4", ""], "{what}");
                assert_eq!(conn.watch.tx_status(), TxStatus::Idle, "{what}");
            }
            if !pooled {
                let count = "SELECT set_config('n1151b.n', (coalesce(nullif(current_setting('n1151b.n', true), ''), '0')::int + 1)::text, false)";
                assert_eq!(ask(&[count, "SELECT 2; SELECT 3"]).await, ["1", "2"]);
                assert_eq!(ask(&["SELECT current_setting('n1151b.n')"]).await, ["1"], "asked once");
            }
        }
    }
}
