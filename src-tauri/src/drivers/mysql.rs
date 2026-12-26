//! MySQL driver (mysql_async, text protocol).
//!
//! Display queries use the text protocol, so every value arrives as bytes and is shown as
//! the server formatted it: BIGINT / DECIMAL keep full precision, DATETIME / TIMESTAMP are
//! not converted between time zones (TIMESTAMP is in the session time zone, as the
//! server sends it). Column metadata decides what is binary (BLOB, BINARY, GEOMETRY…).
//!
//! `mysql_async`'s result stream borrows the connection, so each connection lives in its
//! own task (an actor) that owns the `Conn`. That lets an unfinished result stay open
//! between "load more" requests, like the PostgreSQL driver. An open result is dropped
//! when another request arrives, after [`CURSOR_IDLE`] without "load more", or when the
//! connection closes; large leftovers are stopped with `KILL QUERY` from a second
//! connection instead of being read to the end.
//!
//! Databases map to the tree's database level; there is no schema level.

use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU64, AtomicU8, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use mysql_async::consts::{ColumnFlags, ColumnType, StatusFlags};
use mysql_async::prelude::Queryable;
use mysql_async::{
    BinaryProtocol, ClientIdentity, Column, Conn, Opts, OptsBuilder, Params,
    QueryResult as MyResult, Row, SslOpts, TextProtocol, Value,
};
use tokio::sync::{mpsc, oneshot};

use super::{
    leading_keyword, quote_ident, where_clause, AnyConnection, ColumnInfo, CompletionTable,
    ConnectParams, DatabaseConnection, DbKind, Driver, PageRequest, ParamResult,
    RelationalConnection, RowSender, Running, TableInfo, TableKind, TableRef, TextRows,
    TxStatus, STREAM_BATCH,
};
use crate::edit::{self, ObjectKind, Param, RawColumn, TableMeta, UniqueIndex};
use crate::error::{DbError, DbResult, ErrorKind};
use crate::store::config::SslMode;
use crate::tls;
use crate::value::{Cell, ColumnMeta, ColumnOrigin, QueryResult, RawValue, RowBatch};

pub const DEFAULT_PORT: u16 = 3306;

/// [`TxStatus`] in an atomic: 0 idle, 1 in a transaction.
const TX_IDLE: u8 = 0;
const TX_ACTIVE: u8 = 1;

/// Databases hidden from the tree unless the profile asks for them.
pub const SYSTEM_DATABASES: [&str; 4] =
    ["information_schema", "mysql", "performance_schema", "sys"];

/// How long an unfinished result may wait for "load more" before it is dropped. While it
/// is open the server keeps the statement (and its read view) alive.
const CURSOR_IDLE: Duration = Duration::from_secs(10 * 60);

/// Leftover rows of a dropped result are read for this long before `KILL QUERY`.
const DRAIN_BUDGET: Duration = Duration::from_millis(150);

/// `character_set` of binary columns (`binary` collation id).
const BINARY_CHARSET: u16 = 63;

pub struct MysqlDriver;

#[async_trait]
impl Driver for MysqlDriver {
    fn kind(&self) -> DbKind {
        DbKind::Mysql
    }

    async fn connect(&self, params: ConnectParams<'_>) -> DbResult<AnyConnection> {
        Ok(AnyConnection::Relational(Arc::new(
            MyConnection::connect(&params).await?,
        )))
    }
}

/// What the last statement had returned before it failed (a procedure's first result sets), until
/// [`RelationalConnection::before_error`] takes it or the next statement runs. Not part of the
/// error: errors go to logs, agents and the AI, rows don't.
type BeforeError = Arc<std::sync::Mutex<Vec<QueryResult>>>;

pub struct MyConnection {
    tx: mpsc::Sender<Cmd>,
    /// Options and server thread id, for `KILL QUERY` from another connection.
    opts: Opts,
    thread_id: u32,
    version: String,
    /// True while a statement is executing or rows are being read.
    running: Arc<AtomicBool>,
    /// How many times `cancel` sent a `KILL QUERY`.
    kills: Arc<AtomicU64>,
    before_error: BeforeError,
    /// `SERVER_STATUS_IN_TRANS` of the last OK packet.
    tx_state: Arc<AtomicU8>,
    /// How many warnings it counted.
    warnings: Arc<AtomicU16>,
}

type Reply<T> = oneshot::Sender<DbResult<T>>;

enum Cmd {
    /// A display statement; an unfinished result stays open when `keep_open`.
    Execute {
        sql: String,
        /// Placeholder values: the statement is prepared and run with the binary protocol.
        params: Option<Vec<Value>>,
        max_rows: usize,
        keep_open: bool,
        reply: Reply<Vec<QueryResult>>,
    },
    FetchMore {
        max_rows: usize,
        reply: Reply<QueryResult>,
    },
    /// Metadata query; parameters use a prepared statement.
    Rows {
        sql: String,
        params: Vec<Value>,
        reply: Reply<Vec<Row>>,
    },
    /// Table editing: a prepared statement; rows come back formatted for display.
    Params {
        sql: String,
        params: Vec<Value>,
        reply: Reply<ParamResult>,
    },
    /// Export: the first result set, row by row into `tx` (see `stream_rows`).
    Stream {
        sql: String,
        tx: RowSender,
        reply: Reply<u64>,
    },
    /// Catalog queries in one round trip (see `text_rows_many`).
    Many {
        sqls: Vec<String>,
        reply: oneshot::Sender<Vec<DbResult<TextRows>>>,
    },
    /// Prepares a statement for its column definitions, then closes it; nothing runs.
    Prepare {
        sql: String,
        reply: Reply<Vec<super::PreparedColumn>>,
    },
    Ping(Reply<()>),
    /// Liveness check: `COM_PING` when idle; answered without touching an open result.
    Probe(Reply<()>),
    Close(oneshot::Sender<()>),
}

impl MyConnection {
    pub async fn connect(params: &ConnectParams<'_>) -> DbResult<Self> {
        let cfg = params.config;
        // TCP goes to `addr` (the tunnel's 127.0.0.1 when there is one); the certificate is
        // checked against the host the user typed.
        let host = params.host();
        let (addr, port) = params.address(DEFAULT_PORT);
        // The driver tries a name's addresses one by one, and `localhost` on Windows then waits
        // 2 s on `::1`: here 127.0.0.1 is tried first, and the next address only when the one
        // before couldn't be reached (`new_conn`), so the password goes to one address at most
        // (no trial connection, which the server would count as aborted; see `crate::net`).
        let timeout = cfg.connect_timeout();
        let loopback = if params.endpoint.is_none() && !addr.starts_with('/') { crate::net::loopback_addrs(&addr, port).await } else { Vec::new() };
        let target = params.target(DEFAULT_PORT);
        let user = cfg
            .user
            .clone()
            .filter(|u| !u.trim().is_empty())
            .unwrap_or_else(|| "root".into());

        let builder = OptsBuilder::default()
            .ip_or_hostname(addr.clone())
            .tcp_port(port)
            .user(Some(user))
            .pass(params.password.map(str::to_owned))
            .db_name(params.database().map(str::to_owned))
            // The server's socket path is meaningless on this machine (e.g. Docker).
            .prefer_socket(false)
            .tcp_keepalive(Some(Duration::from_secs(60)))
            .stmt_cache_size(16)
            .client_found_rows(params.found_rows)
            // An open result blocks the server's writes; keep it from timing out first.
            .init(vec![format!(
                "SET SESSION net_write_timeout = {}",
                CURSOR_IDLE.as_secs() + 60
            )]);
        // A host that is a path is the server's unix socket (1.11.0, pasted `?socket=` or
        // `localhost:/tmp/mysql.sock` forms); never through a tunnel, which gives 127.0.0.1.
        let socket = addr.starts_with('/').then(|| addr.clone());
        if socket.is_some() && crate::platform::WINDOWS {
            return Err(DbError::config(trs!(PLATFORM_NO_UNIX_SOCKETS)));
        }
        let builder = builder.socket(socket.clone());
        let settings = params.tls();
        let mode = cfg.ssl_mode.unwrap_or(SslMode::Disable);
        let ssl = if mode == SslMode::Disable || socket.is_some() {
            None
        } else {
            Some(ssl_opts(&settings, &host, addr != host || !loopback.is_empty())?)
        };

        let connect_err = |e: DbError| {
            if e.kind == ErrorKind::Query
                || tls::is_tls_code(e.code.as_deref())
                || e.code.as_deref() == Some(NO_SSL_CODE)
            {
                // Authentication / unknown database / TLS: the server answered.
                DbError {
                    kind: ErrorKind::Connection,
                    ..e
                }
            } else {
                DbError::connection(tr!(DRIVERS_CANT_CONNECT_MYSQL_TARGET, target))
                    .with_detail(e.message)
            }
        };
        let open = |opts: Opts| {
            let host = host.clone();
            let loopback = loopback.clone();
            async move {
                match tokio::time::timeout(timeout, new_conn(opts, &loopback)).await {
                    Ok(r) => r.map_err(|e| {
                        let named = tls::presented_names(&e);
                        let err = tls::explain(&e, &host, settings).unwrap_or_else(|| map_err(e));
                        (err, named)
                    }),
                    Err(_) => Err((
                        DbError::connection(tr!(
                            DRIVERS_CONNECTION_TIMED_OUT_TIMEOUT_S,
                            timeout = timeout.as_secs()
                        )),
                        None,
                    )),
                }
            }
        };
        let conn = match (mode, ssl) {
            (_, None) => open(builder.into()).await.map_err(|(e, _)| e),
            // Try TLS, fall back to plain text when the server does not offer it.
            (SslMode::Prefer, Some(tls_opts)) => {
                match open(builder.clone().ssl_opts(tls_opts).into()).await {
                    Err((e, _)) if e.code.as_deref() == Some(NO_SSL_CODE) => {
                        open(builder.into()).await.map_err(|(e, _)| e)
                    }
                    other => other.map_err(|(e, _)| e),
                }
            }
            (SslMode::VerifyCa, Some(tls_opts)) => {
                // VERIFY_CA: the chain must lead to the CA, the name does not matter. The
                // driver only checks both, so when only the name is wrong, connect again
                // naming one of the names the (CA-signed) certificate does carry.
                match open(builder.clone().ssl_opts(tls_opts.clone()).into()).await {
                    Err((_, Some(names))) if !names.is_empty() => {
                        let name = names[0].replace('*', "x");
                        open(
                            builder
                                .ssl_opts(tls_opts.with_danger_tls_hostname_override(Some(name)))
                                .into(),
                        )
                        .await
                        .map_err(|(e, _)| e)
                    }
                    other => other.map_err(|(e, _)| e),
                }
            }
            (_, Some(tls_opts)) => open(builder.ssl_opts(tls_opts).into())
                .await
                .map_err(|(e, _)| e),
        }
        .map_err(connect_err)?;

        let opts = conn.opts().clone();
        let thread_id = conn.id();
        let running = Arc::new(AtomicBool::new(false));
        let tx_flag = Arc::new(AtomicU8::new(TX_IDLE));
        let warnings = Arc::new(AtomicU16::new(0));
        let (tx, rx) = mpsc::channel(16);
        let before_error = BeforeError::default();
        let kills = Arc::new(AtomicU64::new(0));
        let mut actor = Actor {
            conn,
            rx,
            running: running.clone(),
            kills: kills.clone(),
            before_error: before_error.clone(),
            tx_state: tx_flag.clone(),
            warnings: warnings.clone(),
            given_up: false,
        };
        let version = actor.version().await.map_err(connect_err)?;
        crate::i18n::spawn(actor.run());

        Ok(Self {
            tx,
            opts,
            thread_id,
            version,
            running,
            kills,
            before_error,
            tx_state: tx_flag,
            warnings,
        })
    }

    async fn request<T>(&self, make: impl FnOnce(Reply<T>) -> Cmd) -> DbResult<T> {
        let (reply, rx) = oneshot::channel();
        self.tx.send(make(reply)).await.map_err(|_| closed())?;
        rx.await.map_err(|_| closed())?
    }

    async fn rows(&self, sql: &str, params: Vec<Value>) -> DbResult<Vec<Row>> {
        self.request(|reply| Cmd::Rows {
            sql: sql.to_owned(),
            params,
            reply,
        })
        .await
    }
}

/// The driver's connection; with `ips` (a name for this machine), to each of them in turn, the
/// next only when this one was clearly not reached (refused, unreachable, timed out). A login
/// that takes long is waited for, never raced: the password goes to one address only (third
/// Windows recheck 2). Once the server has answered (a wrong password, TLS), that is the outcome.
async fn new_conn(opts: Opts, ips: &[std::net::IpAddr]) -> mysql_async::Result<Conn> {
    let mut last = None;
    for ip in ips {
        match Conn::new(OptsBuilder::from_opts(opts.clone()).ip_or_hostname(ip.to_string())).await {
            // (TLS failures come as I/O errors too: those are the server's answer.)
            Err(e) if matches!(&e, mysql_async::Error::Io(mysql_async::IoError::Io(io)) if not_reached(io.kind())) => last = Some(e),
            answered => return answered,
        }
    }
    match last {
        Some(e) => Err(e),
        None => Conn::new(opts).await,
    }
}

/// A connect that reached nothing at this address: the next one may answer.
fn not_reached(kind: std::io::ErrorKind) -> bool {
    use std::io::ErrorKind::*;
    matches!(kind, ConnectionRefused | AddrNotAvailable | NetworkUnreachable | HostUnreachable | NetworkDown | TimedOut)
}

/// rustls options of the driver for `settings`. `tunneled`: the TCP address is not `host`
/// (a tunnel, or the address `host` resolved to), so the certificate name is given explicitly.
fn ssl_opts(settings: &tls::TlsSettings<'_>, host: &str, tunneled: bool) -> DbResult<SslOpts> {
    tls::check_files(*settings)?;
    let files = settings.files;
    let verify = settings.mode.verifies_chain();
    let mut opts = SslOpts::default()
        .with_danger_accept_invalid_certs(!verify)
        .with_danger_skip_domain_validation(!verify);
    if let Some(ca) = files.ca_file.as_deref().filter(|_| verify) {
        // The CA file only, like `--ssl-ca` (no built-in roots).
        opts = opts
            .with_root_certs(vec![std::path::PathBuf::from(ca).into()])
            .with_disable_built_in_roots(true);
    }
    if let Some(cert) = &files.cert_file {
        let key_path = files.key_file.as_deref().unwrap_or(cert);
        // Decrypted here: the driver cannot read encrypted keys.
        let key = tls::private_key_pem(key_path, settings.key_passphrase)?;
        opts = opts.with_client_identity(Some(ClientIdentity::new(
            std::path::PathBuf::from(cert).into(),
            key.into_bytes().into(),
        )));
    }
    if tunneled {
        opts =
            opts.with_danger_tls_hostname_override(Some(host.trim_matches(['[', ']']).to_owned()));
    }
    Ok(opts)
}

fn closed() -> DbError {
    DbError::connection(trs!(DRIVERS_CONNECTION_SERVER_WAS_LOST))
        .with_hint(trs!(DRIVERS_REFRESH_RECONNECT))
        .with_code(crate::error::CONNECTION_LOST)
}

/// Sends `KILL QUERY <thread_id>` over a short-lived second connection.
async fn kill_query(opts: &Opts, thread_id: u32) -> DbResult<()> {
    let mut conn = second(opts).await?;
    let result = conn.query_drop(format!("KILL QUERY {thread_id}")).await;
    let _ = conn.disconnect().await;
    match result {
        // 1094: the statement already finished and the thread id is gone.
        Err(mysql_async::Error::Server(e)) if e.code == 1094 => Ok(()),
        other => other.map_err(map_err),
    }
}

/// Returns once the server has nothing more to say to connection `thread_id`, which still waits
/// for an answer. A `KILL QUERY` that arrives between two statements of one text ends the text
/// without an error, though another result was announced. Asked only after a kill; nothing may
/// have `arrived` for five seconds after the server was seen idle. (Wrong when the answer is only late:
/// see [`Actor::lines_up`].)
async fn silent(opts: &Opts, thread_id: u32, kills: &AtomicU64, arrived: &AtomicU64) {
    let before = kills.load(Ordering::SeqCst);
    let mut seen = arrived.load(Ordering::SeqCst);
    let mut quiet = 0;
    loop {
        tokio::time::sleep(Duration::from_millis(500)).await;
        let now = arrived.load(Ordering::SeqCst);
        if now != seen || kills.load(Ordering::SeqCst) == before {
            (seen, quiet) = (now, 0);
        } else if quiet > 0 || idle(opts, thread_id).await {
            quiet += 1;
            if quiet > 10 {
                return;
            }
        }
    }
}

/// Whether the connection waits for its next command. Not known: no.
///
/// `Sleep`, or on MariaDB `Killed` with no statement (`INFO` NULL): a `KILL QUERY` that finds the
/// connection waiting (the text it ran was already cut short between two statements, by an
/// earlier "Stop" or by the server's own time limit) leaves it shown as `Killed` until its next
/// command, never `Sleep`. A statement being stopped that hasn't ended yet is shown as `Killed`
/// too, but with its text in `INFO`: not waiting.
async fn idle(opts: &Opts, thread_id: u32) -> bool {
    let Ok(mut conn) = second(opts).await else { return false };
    let sql = format!("SELECT COMMAND, INFO IS NULL FROM information_schema.PROCESSLIST WHERE ID = {thread_id}");
    let row: mysql_async::Result<Option<(String, i64)>> = conn.query_first(sql).await;
    let _ = conn.disconnect().await;
    match row {
        Ok(Some((command, no_statement))) => {
            command.eq_ignore_ascii_case("Sleep") || command.eq_ignore_ascii_case("Killed") && no_statement == 1
        }
        _ => false,
    }
}

/// A short-lived second connection.
async fn second(opts: &Opts) -> DbResult<Conn> {
    // No init commands, no default database (it may have been dropped meanwhile).
    let opts = OptsBuilder::from_opts(opts.clone())
        .init(Vec::<String>::new())
        .db_name(None::<String>);
    tokio::time::timeout(Duration::from_secs(5), Conn::new(opts))
        .await
        .map_err(|_| DbError::connection(trs!(DRIVERS_CANCEL_FAILED_CONNECTION_TIMED_OUT)))?
        .map_err(map_err)
}

// ---------------------------------------------------------------------------------------
// The connection task
// ---------------------------------------------------------------------------------------

struct Actor {
    conn: Conn,
    rx: mpsc::Receiver<Cmd>,
    running: Arc<AtomicBool>,
    kills: Arc<AtomicU64>,
    before_error: BeforeError,
    tx_state: Arc<AtomicU8>,
    warnings: Arc<AtomicU16>,
    /// It isn't known which question the next answer belongs to: nothing is asked any more.
    given_up: bool,
}

impl Actor {
    /// Records `SERVER_STATUS_IN_TRANS` and the warnings of the last OK packet. After an error
    /// (ERR packets carry no status) a `COM_PING` gets a fresh OK packet first: most errors leave
    /// the transaction open, a deadlock rolls it back.
    async fn note_tx(&mut self, after_error: bool) {
        if after_error && self.conn.ping().await.is_err() {
            return;
        }
        if let Some(ok) = self.conn.last_ok_packet() {
            let active = ok
                .status_flags()
                .contains(StatusFlags::SERVER_STATUS_IN_TRANS);
            self.tx_state
                .store(if active { TX_ACTIVE } else { TX_IDLE }, Ordering::SeqCst);
            self.warnings.store(ok.warnings(), Ordering::SeqCst);
        }
    }

    async fn version(&mut self) -> DbResult<String> {
        let v: Option<String> = self
            .conn
            .query_first("SELECT VERSION()")
            .await
            .map_err(map_err)?;
        Ok(display_version(&v.unwrap_or_default()))
    }

    async fn run(mut self) {
        let mut next: Option<Cmd> = None;
        loop {
            let cmd = match next.take() {
                Some(c) => c,
                None => match self.rx.recv().await {
                    Some(c) => c,
                    None => break,
                },
            };
            match cmd {
                Cmd::Execute {
                    sql,
                    params,
                    max_rows,
                    keep_open,
                    reply,
                } => next = self.execute(sql, params, max_rows, keep_open, reply).await,
                Cmd::FetchMore { reply, .. } => {
                    let _ = reply.send(Err(DbError::query(trs!(
                        DRIVERS_THERE_NO_MORE_RESULTS_LOAD
                    ))));
                }
                Cmd::Rows { sql, params, reply } => {
                    let r: mysql_async::Result<Vec<Row>> = if params.is_empty() {
                        self.conn.query(sql).await
                    } else {
                        self.conn.exec(sql, Params::Positional(params)).await
                    };
                    let _ = reply.send(r.map_err(map_err));
                }
                Cmd::Params { sql, params, reply } => {
                    let running = self.running.clone();
                    let busy = Running::start(&running);
                    let r = self.exec_params(&sql, params).await;
                    drop(busy);
                    let failed = match &r {
                        Err(e) => e.kind != ErrorKind::Connection,
                        Ok(_) => false,
                    };
                    if r.is_ok() || failed {
                        self.note_tx(failed).await;
                    }
                    let _ = reply.send(r);
                }
                Cmd::Stream { sql, tx, reply } => {
                    let running = self.running.clone();
                    let busy = Running::start(&running);
                    let r = self.stream(&sql, tx).await;
                    drop(busy);
                    let failed = matches!(&r, Err(e) if e.kind != ErrorKind::Connection);
                    if r.is_ok() || failed {
                        self.note_tx(failed).await;
                    }
                    let _ = reply.send(r);
                }
                Cmd::Many { sqls, reply } => {
                    let running = self.running.clone();
                    let busy = Running::start(&running);
                    let r = self.many(&sqls).await;
                    drop(busy);
                    if self.given_up {
                        // Closed without waiting for what it still has to say: the first step marks
                        // it as closed, the rest is let go. The server rolls back.
                        let _ = tokio::time::timeout(Duration::ZERO, self.conn.disconnect()).await;
                        let _ = reply.send(r);
                        return;
                    }
                    if !matches!(r.last(), Some(Err(e)) if e.kind == ErrorKind::Connection) {
                        self.note_tx(matches!(r.last(), Some(Err(_)))).await;
                    }
                    let _ = reply.send(r);
                }
                Cmd::Prepare { sql, reply } => {
                    let r = match self.conn.prep(sql.as_str()).await {
                        Ok(st) => {
                            let cols = st.columns().iter().map(prepared_column).collect();
                            let _ = self.conn.close(st).await;
                            Ok(cols)
                        }
                        Err(e) => Err(map_query_err(e, &sql)),
                    };
                    let _ = reply.send(r);
                }
                Cmd::Ping(reply) | Cmd::Probe(reply) => {
                    let _ = reply.send(self.conn.ping().await.map_err(map_err));
                }
                Cmd::Close(done) => {
                    let _ = self.conn.disconnect().await;
                    let _ = done.send(());
                    return;
                }
            }
        }
        let _ = self.conn.disconnect().await;
    }

    /// Sends the first result set of `sql` into `tx`; mysql_async reads a row off the socket
    /// only when asked, so the server waits while the receiver is busy.
    async fn stream(&mut self, sql: &str, tx: RowSender) -> DbResult<u64> {
        let opts = self.conn.opts().clone();
        let thread_id = self.conn.id();
        let mut result = Res::Text(
            self.conn
                .query_iter(sql)
                .await
                .map_err(|e| map_query_err(e, sql))?,
        );
        let cols = loop {
            match result.columns() {
                None => {
                    result.next().await.map_err(map_err)?;
                    return Err(DbError::query(trs!(
                        DRIVERS_STATEMENT_RETURNS_NO_RESULT_SET
                    )))
                }
                Some(c) if c.is_empty() => {
                    result.next().await.map_err(map_err)?;
                }
                Some(c) => break c,
            }
        };
        let decode: Vec<Decode> = cols.iter().map(decode_of).collect();
        let metas = cols
            .iter()
            .map(|c| ColumnMeta::new(c.name_str(), type_name(c)))
            .collect();
        if tx.send(RowBatch::Columns(metas)).await.is_err() {
            discard(&mut result, &opts, thread_id).await;
            return Ok(0);
        }
        let mut sent = 0u64;
        let mut batch = Vec::with_capacity(STREAM_BATCH);
        let read = async {
            while let Some(row) = result.next().await.map_err(map_err)? {
                batch.push(
                    row.unwrap()
                        .into_iter()
                        .zip(&decode)
                        .map(|(v, d)| raw_value(v, *d))
                        .collect::<Vec<_>>(),
                );
                if batch.len() == STREAM_BATCH {
                    sent += batch.len() as u64;
                    let full = std::mem::replace(&mut batch, Vec::with_capacity(STREAM_BATCH));
                    if tx.send(RowBatch::Rows(full)).await.is_err() {
                        return Ok(false);
                    }
                }
            }
            DbResult::Ok(true)
        };
        let finished = match read.await {
            Ok(f) => f,
            Err(e) => {
                discard(&mut result, &opts, thread_id).await;
                return Err(e);
            }
        };
        if finished && !batch.is_empty() {
            sent += batch.len() as u64;
            let _ = tx.send(RowBatch::Rows(batch)).await;
        }
        // Cancelled (rows left: KILL QUERY after a short while), or later result sets.
        match discard(&mut result, &opts, thread_id).await {
            Some(e) if finished => Err(map_err(e)),
            _ => Ok(sent),
        }
    }

    /// Several statements in one message (`a; b; c`), each with its own rows.
    async fn many(&mut self, sqls: &[String]) -> Vec<DbResult<TextRows>> {
        let mut out: Vec<DbResult<TextRows>> = Vec::with_capacity(sqls.len());
        // Statements to send one at a time.
        let mut alone = 0usize;
        while out.len() < sqls.len() {
            let rest = &sqls[out.len()..];
            let n = if alone > 0 { 1 } else { super::ahead::fits(rest) };
            alone = alone.saturating_sub(1);
            let (mut got, err) = self.text_sets(&rest[..n].join("\n;\n")).await;
            got.truncate(n);
            match err {
                Some(e) if e.kind == ErrorKind::Connection => {
                    out.extend(got.into_iter().map(Ok));
                    while out.len() < sqls.len() {
                        out.push(Err(e.clone()));
                    }
                }
                // That is the answer, not asked again, nor anything after it.
                Some(e) if super::ahead::gave_up(&e) => {
                    out.extend(got.into_iter().map(Ok));
                    out.push(Err(e));
                    break;
                }
                Some(e) if n == 1 => out.push(Err(e)),
                Some(_) => {
                    // The one that failed goes again by itself: its error is then its own, not
                    // one about the whole text. Failed at the very first: maybe nothing here
                    // takes several at once.
                    alone = if got.is_empty() && out.is_empty() { n } else { 1 };
                    out.extend(got.into_iter().map(Ok));
                }
                None => {
                    if got.len() < n {
                        // Fewer results than statements: never hand one the rows of another.
                        if n == 1 {
                            out.push(Ok(Vec::new()));
                        } else {
                            alone = n;
                        }
                        continue;
                    }
                    out.extend(got.into_iter().map(Ok));
                }
            }
        }
        out
    }

    /// Whether the next answer is the answer to the next question, after one that never came: the
    /// connection still expects a result, and the answer to a ping takes its place. An answer that
    /// was only late (the network stood still) would do that too, and everything after it would be
    /// one behind, so what comes next must be a value nobody else can have asked for.
    async fn lines_up(&mut self) -> bool {
        let nonce = uuid::Uuid::new_v4().to_string();
        let ask = async {
            self.conn.ping().await?;
            self.conn.query_first::<String, _>(format!("SELECT '{nonce}'")).await
        };
        matches!(tokio::time::timeout(Duration::from_secs(5), ask).await, Ok(Ok(Some(v))) if v == nonce)
    }

    /// The rows of each statement of `sql` that finished, and the error that stopped the one
    /// after them.
    async fn text_sets(&mut self, sql: &str) -> (Vec<TextRows>, Option<DbError>) {
        let (opts, thread_id, kills) = (self.conn.opts().clone(), self.conn.id(), self.kills.clone());
        let arrived = AtomicU64::new(0);
        let mut sets: Vec<TextRows> = Vec::new();
        let read = tokio::select! {
            r = read_texts(&mut self.conn, sql, &mut sets, &arrived) => Some(r),
            _ = silent(&opts, thread_id, &kills, &arrived) => None,
        };
        let error = match read {
            Some(r) => r.err(),
            None if self.lines_up().await => Some(mysql_async::Error::Server(mysql_async::ServerError {
                code: 1317,
                message: "Query execution was interrupted".into(),
                state: "70100".into(),
            })),
            None => {
                // Whoever asks next is told at once.
                self.given_up = true;
                self.rx.close();
                return (sets, Some(closed()));
            }
        };
        (sets, error.map(|e| map_query_err(e, sql)))
    }

    async fn exec_params(&mut self, sql: &str, params: Vec<Value>) -> DbResult<ParamResult> {
        let params = if params.is_empty() {
            Params::Empty
        } else {
            Params::Positional(params)
        };
        let mut result = self
            .conn
            .exec_iter(sql, params)
            .await
            .map_err(|e| map_query_err(e, sql))?;
        // UPDATE: rows matched, not rows changed, also without `CLIENT_FOUND_ROWS` (query tab
        // sessions), so setting a value to what it already is still counts as the row.
        let affected = matched_rows(&result.info()).unwrap_or_else(|| result.affected_rows());
        let mut out = ParamResult {
            affected,
            last_insert_id: result.last_insert_id().filter(|id| *id > 0),
            rows: Vec::new(),
        };
        if let Some(cols) = result.columns().filter(|c| !c.is_empty()) {
            let decode: Vec<Decode> = cols.iter().map(decode_of).collect();
            let rows: Vec<Row> = result.collect().await.map_err(map_err)?;
            out.rows = rows
                .into_iter()
                .map(|r| {
                    r.unwrap()
                        .into_iter()
                        .zip(&decode)
                        .map(|(v, d)| to_cell(v, *d))
                        .collect()
                })
                .collect();
            out.affected = out.rows.len() as u64;
        }
        // Later result sets, and an error after them.
        result.drop_result().await.map_err(map_err)?;
        Ok(out)
    }

    /// Runs a statement and, while its result is unfinished, serves "load more" requests.
    /// Returns the request that ended the open result, to be handled next.
    async fn execute(
        &mut self,
        sql: String,
        params: Option<Vec<Value>>,
        max_rows: usize,
        keep_open: bool,
        reply: Reply<Vec<QueryResult>>,
    ) -> Option<Cmd> {
        let opts = self.conn.opts().clone();
        let thread_id = self.conn.id();
        let running = self.running.clone();

        self.before_error.lock().unwrap_or_else(|e| e.into_inner()).clear();

        let busy = Running::start(&running);
        let opened = match params {
            None => self.conn.query_iter(sql.as_str()).await.map(Res::Text),
            Some(p) => {
                let p = if p.is_empty() {
                    Params::Empty
                } else {
                    Params::Positional(p)
                };
                self.conn.exec_iter(sql.as_str(), p).await.map(Res::Bin)
            }
        };
        let mut result = match opened {
            Ok(r) => r,
            Err(e) => {
                let err = map_query_err(e, &sql);
                if err.kind != ErrorKind::Connection {
                    self.note_tx(true).await;
                }
                let _ = reply.send(Err(err));
                return None;
            }
        };
        // Kept open for "load more" only with nothing after this result: a procedure, or several
        // statements in one text, go on to their end, and to an error there.
        let goes_on = || {
            leading_keyword(&sql) == "CALL"
                || super::statement_body(&sql).contains(';') && crate::transaction::statement_count(DbKind::Mysql, &sql) > 1
        };
        let mut sets = Vec::new();
        let first = read_sets(&mut result, &sql, max_rows, keep_open && !goes_on(), &mut sets).await;
        drop(busy);

        let mut open = match first {
            Ok(Some(open)) => {
                let _ = reply.send(Ok(sets));
                open
            }
            Ok(None) => {
                drop(result);
                // Before replying, so the caller reads the state this statement left.
                self.note_tx(false).await;
                let _ = reply.send(Ok(sets));
                return None;
            }
            Err(e) => {
                discard(&mut result, &opts, thread_id).await;
                drop(result);
                if e.kind != ErrorKind::Connection {
                    self.note_tx(true).await;
                }
                *self.before_error.lock().unwrap_or_else(|e| e.into_inner()) = sets;
                let _ = reply.send(Err(e));
                return None;
            }
        };

        // The result is unfinished: wait for "load more" or anything else.
        loop {
            let cmd = match tokio::time::timeout(CURSOR_IDLE, self.rx.recv()).await {
                Ok(Some(cmd)) => cmd,
                Ok(None) => {
                    discard(&mut result, &opts, thread_id).await;
                    return None;
                }
                Err(_) => {
                    // Nobody asked for more in a long while: release the server.
                    discard(&mut result, &opts, thread_id).await;
                    break;
                }
            };
            match cmd {
                Cmd::FetchMore { max_rows, reply } => {
                    let busy = Running::start(&running);
                    let mut page = open.read(&mut result, max_rows).await;
                    drop(busy);
                    let done = page.as_ref().map(|p| !p.has_more).unwrap_or(true);
                    if done {
                        if let (Some(e), Ok(_)) = (discard(&mut result, &opts, thread_id).await, &page) {
                            page = Err(map_err(e));
                        }
                        drop(result);
                        self.note_tx(page.is_err()).await;
                        let _ = reply.send(page);
                        return None;
                    }
                    let _ = reply.send(page);
                }
                // Reading the result proves the connection works; leave it open.
                Cmd::Probe(reply) => {
                    let _ = reply.send(Ok(()));
                }
                other => {
                    discard(&mut result, &opts, thread_id).await;
                    drop(result);
                    self.note_tx(false).await;
                    return Some(other);
                }
            }
        }
        drop(result);
        // Expired. Answer a late "load more" with a clear message instead of a generic one.
        match self.rx.recv().await {
            Some(Cmd::FetchMore { reply, .. }) => {
                let _ = reply.send(Err(DbError::query(tr!(
                    DRIVERS_RESULT_WASNT_LOADED_FURTHER_OVER,
                    minutes = CURSOR_IDLE.as_secs() / 60
                ))
                .with_hint(trs!(DRIVERS_RUN_QUERY_AGAIN))));
                None
            }
            other => other,
        }
    }
}

/// Reads and drops the rest of a result. Leftovers that take longer than
/// [`DRAIN_BUDGET`] are stopped on the server with `KILL QUERY` first.
/// A result read with the text protocol (plain statements) or the binary one (prepared
/// statements with placeholder values).
enum Res<'a> {
    Text(MyResult<'a, 'static, TextProtocol>),
    Bin(MyResult<'a, 'static, BinaryProtocol>),
}

impl Res<'_> {
    fn columns(&self) -> Option<Arc<[Column]>> {
        match self {
            Res::Text(r) => r.columns(),
            Res::Bin(r) => r.columns(),
        }
    }

    async fn next(&mut self) -> mysql_async::Result<Option<Row>> {
        match self {
            Res::Text(r) => r.next().await,
            Res::Bin(r) => r.next().await,
        }
    }

    fn affected_rows(&self) -> u64 {
        match self {
            Res::Text(r) => r.affected_rows(),
            Res::Bin(r) => r.affected_rows(),
        }
    }
}

/// Returns the error the statement ended with, unless it was stopped here.
async fn discard(result: &mut Res<'_>, opts: &Opts, thread_id: u32) -> Option<mysql_async::Error> {
    let deadline = Instant::now() + DRAIN_BUDGET;
    let mut killed = false;
    let mut error = None;
    while error.is_none() && result.columns().is_some() {
        if !killed && Instant::now() > deadline {
            killed = true;
            let _ = kill_query(opts, thread_id).await;
        }
        error = result.next().await.err();
    }
    // See `read_sets`: left there, it would be the answer to whatever runs next.
    let waiting = result.next().await.err();
    error.or(waiting).filter(|_| !killed)
}

// ---------------------------------------------------------------------------------------
// Reading results
// ---------------------------------------------------------------------------------------

/// How to turn one column's text-protocol bytes into a [`Cell`].
#[derive(Clone, Copy, PartialEq, Eq)]
enum Decode {
    Text,
    Binary,
    /// BIT(n): bytes are the big-endian value; shown as n binary digits.
    Bit(u32),
    /// DATE: text as is; a binary-protocol value without its (zero) time.
    Date,
}

/// An unfinished result set.
struct OpenSet {
    decode: Vec<Decode>,
    columns: Vec<ColumnMeta>,
    /// First row of the next page, read to find out whether more rows exist.
    lookahead: Option<Row>,
}

impl OpenSet {
    fn new(cols: &[Column]) -> Self {
        Self {
            decode: cols.iter().map(decode_of).collect(),
            columns: cols
                .iter()
                .map(|c| ColumnMeta::new(c.name_str(), type_name(c)).with_origin(origin_of(c)))
                .collect(),
            lookahead: None,
        }
    }

    fn convert(&self, row: Row) -> Vec<Cell> {
        row.unwrap()
            .into_iter()
            .zip(&self.decode)
            .map(|(v, d)| to_cell(v, *d))
            .collect()
    }

    /// Reads up to `max` rows of the current set. `has_more` = the set has more rows (the
    /// stream then stays on this set).
    async fn read(&mut self, result: &mut Res<'_>, max: usize) -> DbResult<QueryResult> {
        let mut rows = Vec::with_capacity(max.min(1024));
        if let Some(r) = self.lookahead.take() {
            rows.push(self.convert(r));
        }
        let mut has_more = false;
        while let Some(row) = result.next().await.map_err(map_err)? {
            if rows.len() == max {
                self.lookahead = Some(row);
                has_more = true;
                break;
            }
            rows.push(self.convert(row));
        }
        Ok(QueryResult {
            columns: self.columns.clone(),
            rows,
            has_more,
            is_query: true,
            ..Default::default()
        })
    }
}

/// Reads every statement's rows into `sets`; `arrived` counts what came.
async fn read_texts(conn: &mut Conn, sql: &str, sets: &mut Vec<TextRows>, arrived: &AtomicU64) -> mysql_async::Result<()> {
    let mut result = conn.query_iter(sql).await?;
    while let Some(cols) = result.columns() {
        let decode: Vec<Decode> = cols.iter().map(decode_of).collect();
        let mut rows: Vec<Vec<Cell>> = Vec::new();
        while let Some(r) = result.next().await? {
            arrived.fetch_add(1, Ordering::SeqCst);
            rows.push(r.unwrap().into_iter().zip(&decode).map(|(v, d)| to_cell(v, *d)).collect());
        }
        sets.push(super::text_cells(rows));
    }
    // The error of a statement after the first isn't returned with it: it waits here, and left
    // here it would be the answer to whatever runs next.
    result.next().await.map(|_| ())
}

/// Reads every result set of a statement, each capped at `max_rows`. When a set has more
/// rows and `keep_open`, reading stops there and the set is returned as the open result;
/// otherwise the rest of that set is skipped (procedures: later sets must still be read).
/// `sets` has what was read, also after an error.
async fn read_sets(
    result: &mut Res<'_>,
    sql: &str,
    max_rows: usize,
    keep_open: bool,
    sets: &mut Vec<QueryResult>,
) -> DbResult<Option<OpenSet>> {
    let kw = leading_keyword(sql);
    let read = read_each(result, &kw, max_rows, keep_open, sets).await;
    // A procedure ends with an OK packet for the CALL itself; with result sets, it adds
    // nothing worth a tab.
    if kw == "CALL" && sets.iter().any(|s| s.is_query) {
        sets.retain(|s| s.is_query);
    }
    if sets.is_empty() && read.is_ok() {
        sets.push(QueryResult::default());
    }
    read
}

async fn read_each(
    result: &mut Res<'_>,
    kw: &str,
    max_rows: usize,
    keep_open: bool,
    sets: &mut Vec<QueryResult>,
) -> DbResult<Option<OpenSet>> {
    while let Some(cols) = result.columns() {
        if cols.is_empty() {
            // OK packet: a statement without a result set. Read the counters before
            // `next()` moves on to the next set.
            let affected = result.affected_rows();
            let is_dml = matches!(
                kw,
                "INSERT" | "UPDATE" | "DELETE" | "REPLACE" | "LOAD" | "CALL"
            ) || (kw == "WITH" && affected > 0);
            sets.push(QueryResult {
                rows_affected: is_dml.then_some(affected),
                message: (!is_dml && !kw.is_empty()).then(|| kw.to_owned()),
                ..Default::default()
            });
            result.next().await.map_err(map_err)?;
            continue;
        }
        let mut set = OpenSet::new(&cols);
        let mut page = set.read(result, max_rows).await?;
        if page.has_more {
            if keep_open {
                sets.push(page);
                return Ok(Some(set));
            }
            // Skip the rest of this set so the following sets can be read.
            let mut skipped = 0u64;
            set.lookahead = None;
            while result.next().await.map_err(map_err)?.is_some() {
                skipped += 1;
            }
            page.has_more = false;
            page.message = Some(tr!(
                DRIVERS_SHOWING_ONLY_FIRST_MAX_ROWS,
                max_rows,
                more_count = skipped + 1
            ));
            page.capped = true;
        }
        sets.push(page);
    }
    // The error of a later set (or statement) isn't returned when the one before it ends: the
    // driver keeps it for the next call, and left there it would be the answer to whatever runs
    // next.
    result.next().await.map_err(map_err)?;
    Ok(None)
}

/// Where a result column comes from: its table (`org_table`, with the alias it has in the
/// query) and column. `None` for expressions, UNION results and the like.
fn origin_of(col: &Column) -> Option<ColumnOrigin> {
    let table = col.org_table_str();
    let column = col.org_name_str();
    if table.is_empty() || column.is_empty() {
        return None;
    }
    Some(ColumnOrigin {
        database: Some(col.schema_str().into_owned()).filter(|s| !s.is_empty()),
        table: Some(table.into_owned()),
        column: Some(column.into_owned()),
        alias: Some(col.table_str().into_owned()),
        ..Default::default()
    })
}

fn prepared_column(col: &Column) -> super::PreparedColumn {
    // utf8mb4 takes up to 4 bytes a character, utf8mb3 3, latin1 and the binary set 1.
    let per = match col.character_set() {
        45 | 46 | 224..=247 | 255..=323 => 4,
        33 | 83 | 192..=215 | 76 | 223 => 3,
        _ => 1,
    };
    super::PreparedColumn {
        name: col.name_str().into_owned(),
        schema: col.schema_str().into_owned(),
        org_table: col.org_table_str().into_owned(),
        org_name: col.org_name_str().into_owned(),
        type_name: format!("{:?}", col.column_type()).trim_start_matches("MYSQL_TYPE_").to_owned(),
        chars: u64::from(col.column_length()) / per,
        binary: col.character_set() == BINARY_CHARSET,
    }
}

/// "Rows matched: 1  Changed: 0  Warnings: 0" (the OK packet of an UPDATE) → 1.
fn matched_rows(info: &str) -> Option<u64> {
    let rest = info.strip_prefix("Rows matched:")?.trim_start();
    let end = rest
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(rest.len());
    rest[..end].parse().ok()
}

fn decode_of(col: &Column) -> Decode {
    use ColumnType::*;
    let binary = col.character_set() == BINARY_CHARSET;
    match col.column_type() {
        MYSQL_TYPE_BIT => Decode::Bit(col.column_length()),
        // JSON is reported with the binary charset but is UTF-8 text.
        MYSQL_TYPE_JSON => Decode::Text,
        MYSQL_TYPE_TINY_BLOB
        | MYSQL_TYPE_MEDIUM_BLOB
        | MYSQL_TYPE_LONG_BLOB
        | MYSQL_TYPE_BLOB
        | MYSQL_TYPE_VAR_STRING
        | MYSQL_TYPE_STRING
        | MYSQL_TYPE_VARCHAR
            if binary =>
        {
            Decode::Binary
        }
        MYSQL_TYPE_GEOMETRY | MYSQL_TYPE_VECTOR => Decode::Binary,
        MYSQL_TYPE_DATE | MYSQL_TYPE_NEWDATE => Decode::Date,
        _ => Decode::Text,
    }
}

fn to_cell(v: Value, decode: Decode) -> Cell {
    match v {
        Value::NULL => Cell::Null,
        Value::Bytes(b) => match decode {
            Decode::Text | Decode::Date => match String::from_utf8(b) {
                Ok(s) => Cell::Text(s),
                Err(e) => Cell::Text(String::from_utf8_lossy(e.as_bytes()).into_owned()),
            },
            Decode::Binary => Cell::blob(&b),
            Decode::Bit(width) => Cell::Text(bits(&b, width)),
        },
        // Binary protocol (statements with placeholder values).
        other => Cell::Text(binary_text(other, decode)),
    }
}

/// A binary-protocol value as the text protocol would have shown it.
fn binary_text(v: Value, decode: Decode) -> String {
    match v {
        Value::Int(i) => i.to_string(),
        Value::UInt(u) => u.to_string(),
        Value::Float(f) => f.to_string(),
        Value::Double(f) => f.to_string(),
        Value::Date(y, m, d, h, mi, s, us) => {
            let date = format!("{y:04}-{m:02}-{d:02}");
            if decode == Decode::Date {
                date
            } else if us > 0 {
                format!("{date} {h:02}:{mi:02}:{s:02}.{us:06}")
            } else {
                format!("{date} {h:02}:{mi:02}:{s:02}")
            }
        }
        Value::Time(neg, days, h, mi, s, us) => {
            let hours = u32::from(h) + days * 24;
            let sign = if neg { "-" } else { "" };
            if us > 0 {
                format!("{sign}{hours:02}:{mi:02}:{s:02}.{us:06}")
            } else {
                format!("{sign}{hours:02}:{mi:02}:{s:02}")
            }
        }
        other => other.as_sql(true).trim_matches('\'').to_owned(),
    }
}

/// A placeholder value for a prepared statement.
fn my_value(p: Param) -> Value {
    match p {
        Param::Null => Value::NULL,
        Param::Text(s) => Value::Bytes(s.into_bytes()),
        Param::Int(i) => Value::Int(i),
        Param::UInt(u) => Value::UInt(u),
        Param::Float(f) => Value::Float(f),
        Param::Double(f) => Value::Double(f),
        Param::Bytes(b) => Value::Bytes(b),
    }
}

/// A complete value for exports: BLOBs whole, BIT(n) as an unsigned integer.
fn raw_value(v: Value, decode: Decode) -> RawValue {
    match v {
        Value::NULL => RawValue::Null,
        Value::Bytes(b) => match decode {
            Decode::Text | Decode::Date => match String::from_utf8(b) {
                Ok(s) => RawValue::Text(s),
                Err(e) => RawValue::Text(String::from_utf8_lossy(e.as_bytes()).into_owned()),
            },
            Decode::Binary => RawValue::Bytes(b),
            Decode::Bit(_) => RawValue::Text(
                b.iter()
                    .fold(0u64, |acc, x| (acc << 8) | u64::from(*x))
                    .to_string(),
            ),
        },
        other => RawValue::Text(binary_text(other, decode)),
    }
}

/// BIT(n) value as n binary digits, e.g. BIT(8) 5 → `00000101`.
fn bits(bytes: &[u8], width: u32) -> String {
    let mut s: String = bytes.iter().map(|b| format!("{b:08b}")).collect();
    let width = (width.clamp(1, 64)) as usize;
    if s.len() > width {
        s.drain(..s.len() - width);
    }
    s
}

/// Type name for headers and value kinds (`BIGINT UNSIGNED`, `VARCHAR`, `JSON`, …).
fn type_name(col: &Column) -> String {
    use ColumnType::*;
    let flags = col.flags();
    let binary = col.character_set() == BINARY_CHARSET;
    let name = match col.column_type() {
        MYSQL_TYPE_DECIMAL | MYSQL_TYPE_NEWDECIMAL => "DECIMAL",
        MYSQL_TYPE_TINY => "TINYINT",
        MYSQL_TYPE_SHORT => "SMALLINT",
        MYSQL_TYPE_INT24 => "MEDIUMINT",
        MYSQL_TYPE_LONG => "INT",
        MYSQL_TYPE_LONGLONG => "BIGINT",
        MYSQL_TYPE_FLOAT => "FLOAT",
        MYSQL_TYPE_DOUBLE => "DOUBLE",
        MYSQL_TYPE_NULL => "NULL",
        MYSQL_TYPE_TIMESTAMP | MYSQL_TYPE_TIMESTAMP2 => "TIMESTAMP",
        MYSQL_TYPE_DATE | MYSQL_TYPE_NEWDATE => "DATE",
        MYSQL_TYPE_TIME | MYSQL_TYPE_TIME2 => "TIME",
        MYSQL_TYPE_DATETIME | MYSQL_TYPE_DATETIME2 => "DATETIME",
        MYSQL_TYPE_YEAR => "YEAR",
        MYSQL_TYPE_BIT => "BIT",
        MYSQL_TYPE_JSON => "JSON",
        MYSQL_TYPE_ENUM => "ENUM",
        MYSQL_TYPE_SET => "SET",
        MYSQL_TYPE_GEOMETRY => "GEOMETRY",
        MYSQL_TYPE_VECTOR => "VECTOR",
        MYSQL_TYPE_TINY_BLOB | MYSQL_TYPE_MEDIUM_BLOB | MYSQL_TYPE_LONG_BLOB | MYSQL_TYPE_BLOB => {
            if binary {
                "BLOB"
            } else {
                "TEXT"
            }
        }
        MYSQL_TYPE_VARCHAR | MYSQL_TYPE_VAR_STRING => {
            if binary {
                "VARBINARY"
            } else {
                "VARCHAR"
            }
        }
        MYSQL_TYPE_STRING => {
            if flags.contains(ColumnFlags::ENUM_FLAG) {
                "ENUM"
            } else if flags.contains(ColumnFlags::SET_FLAG) {
                "SET"
            } else if binary {
                "BINARY"
            } else {
                "CHAR"
            }
        }
        _ => "",
    };
    let numeric = matches!(
        col.column_type(),
        MYSQL_TYPE_TINY
            | MYSQL_TYPE_SHORT
            | MYSQL_TYPE_INT24
            | MYSQL_TYPE_LONG
            | MYSQL_TYPE_LONGLONG
            | MYSQL_TYPE_DECIMAL
            | MYSQL_TYPE_NEWDECIMAL
            | MYSQL_TYPE_FLOAT
            | MYSQL_TYPE_DOUBLE
    );
    if numeric && flags.contains(ColumnFlags::UNSIGNED_FLAG) {
        format!("{name} UNSIGNED")
    } else {
        name.to_owned()
    }
}

/// `8.4.3` → `MySQL 8.4.3`; `10.11.6-MariaDB-1:10.11.6+maria~ubu2204` → `MariaDB 10.11.6`.
pub fn display_version(v: &str) -> String {
    match v.find("-MariaDB") {
        Some(i) => format!("MariaDB {}", v[..i].trim_start_matches("5.5.5-")),
        None => format!("MySQL {v}"),
    }
}

/// MariaDB 10.2.7 and later give `information_schema.COLUMNS.COLUMN_DEFAULT` as SQL: `'Perth'`
/// quoted, the word `NULL` for no default, `current_timestamp()`. MySQL and older MariaDB give
/// the value itself. `version` as [`display_version`] writes it.
pub fn defaults_written_as_sql(version: &str) -> bool {
    let Some(v) = version.strip_prefix("MariaDB ") else {
        return false;
    };
    let mut n = v.split(|c: char| !c.is_ascii_digit()).map(|p| p.parse::<u32>().unwrap_or(0));
    let (a, b, c) = (n.next().unwrap_or(0), n.next().unwrap_or(0), n.next().unwrap_or(0));
    (a, b, c) >= (10, 2, 7)
}

/// A `COLUMN_DEFAULT` of MariaDB 10.2.7+ as MySQL gives it: none, a value, or an expression
/// (`true`), with backslashes before its quotes as MySQL 8 writes those (and says
/// `DEFAULT_GENERATED` in `EXTRA`).
pub fn default_as_mysql(sql: Option<&str>) -> Option<(String, bool)> {
    let s = sql?.trim();
    if s.eq_ignore_ascii_case("NULL") {
        return None;
    }
    if let Some(v) = quoted(s) {
        return Some((v, false));
    }
    if !s.is_empty() && s.chars().all(|c| c.is_ascii_digit() || matches!(c, '+' | '-' | '.' | 'e' | 'E')) && s.parse::<f64>().is_ok() {
        return Some((s.to_owned(), false));
    }
    Some((s.replace('\\', "\\\\").replace('\'', "\\'"), true))
}

/// The text of one string literal that is all of `s` (`'it''s'`, `'a\nb'`).
fn quoted(s: &str) -> Option<String> {
    let mut chars = s.strip_prefix('\'')?.chars().peekable();
    let mut out = String::new();
    while let Some(c) = chars.next() {
        match c {
            '\'' if chars.peek() == Some(&'\'') => {
                chars.next();
                out.push('\'');
            }
            '\'' => return chars.next().is_none().then_some(out),
            '\\' => out.push(match chars.next()? {
                '0' => '\0',
                'n' => '\n',
                'r' => '\r',
                't' => '\t',
                'b' => '\u{8}',
                'Z' => '\u{1A}',
                c => c,
            }),
            c => out.push(c),
        }
    }
    None
}

/// Rows of `information_schema.COLUMNS` with `COLUMN_DEFAULT` at `at` (and `EXTRA` at `extra`)
/// read from `version`: the defaults then mean the same as MySQL's.
pub fn same_defaults(version: &str, rows: &mut [Vec<Option<String>>], at: usize, extra: Option<usize>) {
    if !defaults_written_as_sql(version) {
        return;
    }
    for r in rows {
        let Some(found) = r.get(at).map(|d| default_as_mysql(d.as_deref())) else {
            continue;
        };
        let expression = found.as_ref().is_some_and(|(_, e)| *e);
        r[at] = found.map(|(v, _)| v);
        if let Some(e) = extra.filter(|_| expression).and_then(|i| r.get_mut(i)) {
            *e = Some(format!("DEFAULT_GENERATED {}", e.as_deref().unwrap_or_default()).trim_end().to_owned());
        }
    }
}

// ---------------------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------------------

/// `code` of the error for "TLS required but the server does not support it".
const NO_SSL_CODE: &str = "NO_SSL";

/// The number of a MySQL / MariaDB server error: `1792` of the code `1792 (25006)` that
/// [`map_err`] writes.
pub fn error_number(e: &DbError) -> Option<u16> {
    e.code.as_deref()?.split(' ').next()?.parse().ok()
}

pub(crate) fn map_err(e: mysql_async::Error) -> DbError {
    use mysql_async::{DriverError, Error};
    match e {
        Error::Server(se) => {
            let mut out = DbError::query(se.message);
            out.code = Some(if se.state.is_empty() {
                se.code.to_string()
            } else {
                format!("{} ({})", se.code, se.state)
            });
            // Shutdown, killed connection, disconnected for inactivity.
            if matches!(se.code, 1053 | 1927 | 4031) {
                out.kind = ErrorKind::Connection;
            }
            if se.code == 1046 {
                out.hint = Some(trs!(DRIVERS_CHOOSE_DATABASE_QUERY_TOOLBAR_SET).into());
            }
            out
        }
        Error::Driver(DriverError::NoClientSslFlagFromServer) => {
            let mut out = DbError::connection(trs!(DRIVERS_SSL_ISNT_ENABLED_SERVER))
                .with_hint(trs!(DRIVERS_SET_MODE_DISABLED_PREFERRED_SSL));
            out.code = Some(NO_SSL_CODE.into());
            out
        }
        Error::Driver(DriverError::ConnectionClosed) => closed(),
        Error::Driver(d) => DbError::query(d.to_string()),
        Error::Io(io) => {
            // Include the source chain ("Connection refused (os error 61)" etc.).
            let mut msg = io.to_string();
            let mut src = std::error::Error::source(&io);
            while let Some(s) = src {
                let text = s.to_string();
                if !msg.contains(&text) {
                    msg.push_str(": ");
                    msg.push_str(&text);
                }
                src = s.source();
            }
            DbError::connection(msg)
        }
        Error::Other(o) => DbError::connection(o.to_string()),
        Error::Url(u) => DbError::config(u.to_string()),
    }
}

/// Like [`map_err`], plus the position of a syntax error in `sql`.
fn map_query_err(e: mysql_async::Error, sql: &str) -> DbError {
    let mut out = map_err(e);
    if out.code.as_deref().is_some_and(|c| c.starts_with("1064 ")) {
        out.position = syntax_error_position(sql, &out.message);
    }
    out
}

/// MySQL syntax errors say `... near '<rest of the statement>' at line N`; the quoted
/// text is the statement from the error onwards (cut to 80 characters). Returns the
/// 1-based character position of that text in `sql`.
fn syntax_error_position(sql: &str, message: &str) -> Option<u32> {
    let start = message.find(" near '")? + " near '".len();
    let tail = &message[start..];
    let end = tail.rfind("' at line ")?;
    let near = &tail[..end];
    let line: usize = tail[end + "' at line ".len()..].trim().parse().ok()?;
    let line_start: usize = sql
        .split_inclusive('\n')
        .take(line.saturating_sub(1))
        .map(str::len)
        .sum();
    let trimmed = sql.trim_end();
    let byte = match trimmed.strip_suffix(near) {
        // Usually the quoted text is the whole rest of the statement.
        Some(head) if head.len() >= line_start => head.len(),
        // Cut to 80 characters: the first match on the reported line.
        _ => line_start + sql.get(line_start..)?.find(near)?,
    };
    Some(sql[..byte].chars().count() as u32 + 1)
}

// ---------------------------------------------------------------------------------------
// Trait implementations
// ---------------------------------------------------------------------------------------

fn qualified(table: &TableRef) -> String {
    format!(
        "{}.{}",
        quote_ident(&table.database, '`'),
        quote_ident(&table.name, '`')
    )
}

/// Text of a metadata column (text or binary protocol).
fn text(row: &Row, i: usize) -> Option<String> {
    match row.as_ref(i)? {
        Value::NULL => None,
        Value::Bytes(b) => Some(String::from_utf8_lossy(b).into_owned()),
        other => Some(other.as_sql(true).trim_matches('\'').to_owned()),
    }
}

impl MyConnection {
    /// A `COLUMN_DEFAULT` as MySQL gives it (see [`same_defaults`]).
    fn default_of(&self, d: Option<String>) -> Option<String> {
        match defaults_written_as_sql(&self.version) {
            true => default_as_mysql(d.as_deref()).map(|(v, _)| v),
            false => d,
        }
    }
}

#[async_trait]
impl DatabaseConnection for MyConnection {
    fn server_id(&self) -> Option<u64> {
        Some(u64::from(self.thread_id))
    }

    async fn server_version(&self) -> DbResult<String> {
        Ok(self.version.clone())
    }

    async fn ping(&self) -> DbResult<()> {
        self.request(Cmd::Ping).await
    }

    async fn list_databases(&self) -> DbResult<Vec<String>> {
        let rows = self.rows("SHOW DATABASES", Vec::new()).await?;
        let mut names: Vec<String> = rows.iter().filter_map(|r| text(r, 0)).collect();
        names.sort_by_key(|n| n.to_lowercase());
        Ok(names)
    }

    async fn close(&self) -> DbResult<()> {
        if self.running.load(Ordering::SeqCst) {
            let _ = kill_query(&self.opts, self.thread_id).await;
        }
        let (done, rx) = oneshot::channel();
        if self.tx.send(Cmd::Close(done)).await.is_ok() {
            let _ = tokio::time::timeout(Duration::from_secs(3), rx).await;
        }
        Ok(())
    }
}

#[async_trait]
impl RelationalConnection for MyConnection {
    async fn list_schemas(&self, _database: &str) -> DbResult<Vec<String>> {
        Ok(Vec::new())
    }

    async fn prepared_columns(&self, sql: &str) -> DbResult<Vec<super::PreparedColumn>> {
        self.request(|reply| Cmd::Prepare { sql: sql.to_owned(), reply }).await
    }

    async fn list_tables(&self, database: &str, _schema: Option<&str>) -> DbResult<Vec<TableInfo>> {
        let rows = self
            .rows(
                "SELECT TABLE_NAME, TABLE_TYPE FROM information_schema.TABLES \
                 WHERE TABLE_SCHEMA = ? ORDER BY TABLE_NAME",
                vec![database.into()],
            )
            .await?;
        Ok(rows
            .iter()
            .filter_map(|r| {
                Some(TableInfo {
                    name: text(r, 0)?,
                    kind: if text(r, 1).is_some_and(|t| t.contains("VIEW")) {
                        TableKind::View
                    } else {
                        TableKind::Table
                    },
                })
            })
            .collect())
    }

    async fn list_columns(&self, table: &TableRef) -> DbResult<Vec<ColumnInfo>> {
        let rows = self
            .rows(
                "SELECT COLUMN_NAME, COLUMN_TYPE, IS_NULLABLE, COLUMN_DEFAULT, COLUMN_KEY \
                 FROM information_schema.COLUMNS \
                 WHERE TABLE_SCHEMA = ? AND TABLE_NAME = ? ORDER BY ORDINAL_POSITION",
                vec![table.database.as_str().into(), table.name.as_str().into()],
            )
            .await?;
        Ok(rows
            .iter()
            .map(|r| ColumnInfo {
                name: text(r, 0).unwrap_or_default(),
                type_name: text(r, 1).unwrap_or_default(),
                nullable: text(r, 2).as_deref() == Some("YES"),
                default_value: self.default_of(text(r, 3)),
                primary_key: text(r, 4).as_deref() == Some("PRI"),
            })
            .collect())
    }

    async fn completion_schema(&self, database: &str) -> DbResult<Vec<CompletionTable>> {
        let rows = self
            .rows(
                "SELECT TABLE_NAME, COLUMN_NAME FROM information_schema.COLUMNS \
                 WHERE TABLE_SCHEMA = ? ORDER BY TABLE_NAME, ORDINAL_POSITION",
                vec![database.into()],
            )
            .await?;
        let mut out: Vec<CompletionTable> = Vec::new();
        for r in &rows {
            let (Some(table), Some(column)) = (text(r, 0), text(r, 1)) else {
                continue;
            };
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
    }

    async fn fetch_page(&self, req: &PageRequest) -> DbResult<QueryResult> {
        // MySQL sorts NULL first ascending and last descending, like the other drivers.
        let order = req.order_by('`', |desc| if desc { "DESC" } else { "ASC" });
        let limit = req.limit.max(1) as usize;
        let sql = format!(
            "SELECT * FROM {}{}{order} LIMIT {} OFFSET {}",
            qualified(&req.table),
            where_clause(req.filter.as_deref())?,
            limit + 1,
            req.offset
        );
        let mut sets = self
            .request(|reply| Cmd::Execute {
                sql,
                params: None,
                max_rows: limit + 1,
                keep_open: false,
                reply,
            })
            .await?;
        let mut result = sets.pop().unwrap_or_default();
        if result.rows.len() > limit {
            result.rows.truncate(limit);
            result.has_more = true;
        }
        result.rows_affected = None;
        result.message = None;
        Ok(result)
    }

    async fn count_rows(&self, table: &TableRef, filter: Option<&str>) -> DbResult<u64> {
        let rows = self
            .rows(
                &format!(
                    "SELECT COUNT(*) FROM {}{}",
                    qualified(table),
                    where_clause(filter)?
                ),
                Vec::new(),
            )
            .await?;
        Ok(rows
            .first()
            .and_then(|r| text(r, 0))
            .and_then(|n| n.parse().ok())
            .unwrap_or(0))
    }

    async fn table_meta(&self, table: &TableRef) -> DbResult<TableMeta> {
        let args = || {
            vec![
                Value::from(table.database.as_str()),
                Value::from(table.name.as_str()),
            ]
        };
        let kind = self
            .rows(
                "SELECT TABLE_TYPE FROM information_schema.TABLES WHERE TABLE_SCHEMA = ? AND TABLE_NAME = ?",
                args(),
            )
            .await?
            .first()
            .and_then(|r| text(r, 0))
            .ok_or_else(|| DbError::query(tr!(DRIVERS_TABLE_NAME_NOT_FOUND, name = table.name)).with_hint(trs!(DRIVERS_TABLE_MAY_HAVE_BEEN_DELETED)))?;
        let object = if kind.contains("VIEW") {
            ObjectKind::View
        } else {
            ObjectKind::Table
        };
        let rows = self
            .rows(
                "SELECT COLUMN_NAME, COLUMN_TYPE, DATA_TYPE, IS_NULLABLE, COLUMN_DEFAULT, EXTRA \
                 FROM information_schema.COLUMNS \
                 WHERE TABLE_SCHEMA = ? AND TABLE_NAME = ? ORDER BY ORDINAL_POSITION",
                args(),
            )
            .await?;
        let columns = rows
            .iter()
            .filter_map(|r| {
                let extra = text(r, 5).unwrap_or_default().to_ascii_uppercase();
                // Not part of `SELECT *`.
                if extra.contains("INVISIBLE") {
                    return None;
                }
                Some(edit::classify(
                    DbKind::Mysql,
                    RawColumn {
                        name: text(r, 0).unwrap_or_default(),
                        type_name: text(r, 1).unwrap_or_default(),
                        base: text(r, 2).unwrap_or_default().to_ascii_lowercase(),
                        nullable: text(r, 3).as_deref() == Some("YES"),
                        default: self.default_of(text(r, 4)),
                        auto: extra.contains("AUTO_INCREMENT"),
                        generated: [
                            "VIRTUAL GENERATED",
                            "STORED GENERATED",
                            "PERSISTENT GENERATED",
                        ]
                        .iter()
                        .any(|g| extra.contains(g)),
                        ..Default::default()
                    },
                ))
            })
            .collect();
        // PRIMARY first; an index with a functional key part (no column name) cannot be used.
        let rows = self
            .rows(
                "SELECT INDEX_NAME, NON_UNIQUE, COLUMN_NAME FROM information_schema.STATISTICS \
                 WHERE TABLE_SCHEMA = ? AND TABLE_NAME = ? \
                 ORDER BY INDEX_NAME <> 'PRIMARY', INDEX_NAME, SEQ_IN_INDEX",
                args(),
            )
            .await?;
        let mut primary = Vec::new();
        let mut uniques: Vec<UniqueIndex> = Vec::new();
        let mut broken: Vec<String> = Vec::new();
        for r in &rows {
            let (Some(name), unique) = (text(r, 0), text(r, 1).as_deref() == Some("0")) else {
                continue;
            };
            if !unique {
                continue;
            }
            let Some(column) = text(r, 2) else {
                broken.push(name);
                continue;
            };
            if name == "PRIMARY" {
                primary.push(column);
            } else {
                match uniques.last_mut() {
                    Some(u) if u.name == name => u.columns.push(column),
                    _ => uniques.push(UniqueIndex {
                        name,
                        columns: vec![column],
                    }),
                }
            }
        }
        uniques.retain(|u| !broken.contains(&u.name));
        Ok(edit::table_meta(
            object,
            table,
            columns,
            primary,
            uniques,
            None,
            DbKind::Mysql,
        ))
    }

    async fn exec_params(&self, sql: &str, params: Vec<Param>) -> DbResult<ParamResult> {
        let params = params
            .into_iter()
            .map(|p| match p {
                Param::Null => Value::NULL,
                Param::Text(s) => Value::Bytes(s.into_bytes()),
                Param::Int(i) => Value::Int(i),
                Param::UInt(u) => Value::UInt(u),
                Param::Float(f) => Value::Float(f),
                Param::Double(f) => Value::Double(f),
                Param::Bytes(b) => Value::Bytes(b),
            })
            .collect();
        self.request(|reply| Cmd::Params {
            sql: sql.to_owned(),
            params,
            reply,
        })
        .await
    }

    fn before_error(&self) -> Vec<QueryResult> {
        std::mem::take(&mut *self.before_error.lock().unwrap_or_else(|e| e.into_inner()))
    }

    async fn execute(&self, sql: &str, max_rows: usize) -> DbResult<Vec<QueryResult>> {
        self.request(|reply| Cmd::Execute {
            sql: sql.to_owned(),
            params: None,
            max_rows,
            keep_open: true,
            reply,
        })
        .await
    }

    async fn execute_params(
        &self,
        sql: &str,
        params: Vec<Param>,
        max_rows: usize,
    ) -> DbResult<Vec<QueryResult>> {
        let values = params.into_iter().map(my_value).collect();
        self.request(|reply| Cmd::Execute {
            sql: sql.to_owned(),
            params: Some(values),
            max_rows,
            keep_open: true,
            reply,
        })
        .await
    }

    async fn fetch_more(&self, max_rows: usize) -> DbResult<QueryResult> {
        self.request(|reply| Cmd::FetchMore { max_rows, reply })
            .await
    }

    fn one_trip(&self) -> bool {
        true
    }

    async fn text_rows_many(&self, sqls: &[String]) -> Vec<DbResult<TextRows>> {
        super::ahead::assert_one_each(DbKind::Mysql, sqls);
        let (reply, rx) = oneshot::channel();
        if self.tx.send(Cmd::Many { sqls: sqls.to_vec(), reply }).await.is_ok() {
            if let Ok(r) = rx.await {
                return r;
            }
        }
        sqls.iter().map(|_| Err(closed())).collect()
    }

    async fn stream_rows(&self, sql: &str, tx: RowSender) -> DbResult<u64> {
        self.request(|reply| Cmd::Stream {
            sql: sql.to_owned(),
            tx,
            reply,
        })
        .await
    }

    async fn cancel(&self) -> DbResult<bool> {
        if !self.running.load(Ordering::SeqCst) {
            return Ok(false);
        }
        kill_query(&self.opts, self.thread_id).await?;
        self.kills.fetch_add(1, Ordering::SeqCst);
        Ok(true)
    }

    fn gone(&self) -> Option<DbError> {
        self.tx.is_closed().then(closed)
    }

    fn tx_status(&self) -> TxStatus {
        if self.tx_state.load(Ordering::SeqCst) == TX_ACTIVE {
            TxStatus::Active
        } else {
            TxStatus::Idle
        }
    }

    fn warnings(&self) -> u16 {
        self.warnings.load(Ordering::SeqCst)
    }

    async fn alive(&self) -> bool {
        self.request(Cmd::Probe).await.is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn server_error_numbers() {
        let with = |code: Option<&str>| {
            let mut e = DbError::query("x");
            e.code = code.map(str::to_owned);
            error_number(&e)
        };
        assert_eq!(with(Some("1054 (42S22)")), Some(1054));
        assert_eq!(with(Some("1295")), Some(1295));
        assert_eq!(with(Some("NO_SSL")), None);
        assert_eq!(with(None), None);
    }

    #[test]
    fn bit_values() {
        assert_eq!(bits(&[5], 8), "00000101");
        assert_eq!(bits(&[1], 1), "1");
        assert_eq!(bits(&[0x01, 0x00], 10), "0100000000");
    }

    #[test]
    fn matched_rows_of_an_update() {
        assert_eq!(
            matched_rows("Rows matched: 1  Changed: 0  Warnings: 0"),
            Some(1)
        );
        assert_eq!(
            matched_rows("Rows matched: 12  Changed: 3  Warnings: 0"),
            Some(12)
        );
        assert_eq!(matched_rows(""), None);
        assert_eq!(matched_rows("Records: 2  Duplicates: 0  Warnings: 0"), None);
    }

    /// MariaDB 10.2.7+ writes `COLUMN_DEFAULT` as SQL; it becomes what MySQL gives.
    #[test]
    fn mariadb_defaults_as_mysql() {
        assert!(defaults_written_as_sql("MariaDB 10.2.7"));
        assert!(defaults_written_as_sql("MariaDB 11.8.10"));
        assert!(!defaults_written_as_sql("MariaDB 10.2.6"));
        assert!(!defaults_written_as_sql("MariaDB 10.1.48"));
        assert!(!defaults_written_as_sql("MySQL 8.4.3"));
        assert!(!defaults_written_as_sql("MySQL 10.2.7"));
        let d = |s: &str| default_as_mysql(Some(s));
        let v = |s: &str| Some((s.to_owned(), false));
        let e = |s: &str| Some((s.to_owned(), true));
        assert_eq!(default_as_mysql(None), None);
        assert_eq!(d("NULL"), None);
        assert_eq!(d("'NULL'"), v("NULL"));
        assert_eq!(d("'Perth'"), v("Perth"));
        assert_eq!(d("''"), v(""));
        assert_eq!(d(r#"'it''s \\ "x"'"#), v(r#"it's \ "x""#));
        assert_eq!(d("'a\\nb\tc\\0'"), v("a\nb\tc\0"));
        assert_eq!(d("5"), v("5"));
        assert_eq!(d("-5"), v("-5"));
        assert_eq!(d("1.50"), v("1.50"));
        assert_eq!(d("current_timestamp()"), e("current_timestamp()"));
        assert_eq!(d("uuid()"), e("uuid()"));
        assert_eq!(d("b'101'"), e("b\\'101\\'"));
        assert_eq!(d("concat('a\\\\',x)"), e("concat(\\'a\\\\\\\\\\',x)"));
        // Not one literal; not a number.
        assert_eq!(d("'a' 'b'"), e("\\'a\\' \\'b\\'"));
        assert_eq!(d("inf"), e("inf"));
        let mut rows = vec![vec![Some("NULL".to_owned()), Some(String::new())], vec![Some("uuid()".to_owned()), Some("on update x".to_owned())]];
        same_defaults("MySQL 8.4.3", &mut rows, 0, Some(1));
        assert_eq!(rows[0][0].as_deref(), Some("NULL"));
        same_defaults("MariaDB 11.4.2", &mut rows, 0, Some(1));
        assert_eq!(rows[0], [None, Some(String::new())]);
        assert_eq!(rows[1], [Some("uuid()".to_owned()), Some("DEFAULT_GENERATED on update x".to_owned())]);
    }

    #[test]
    fn versions() {
        assert_eq!(display_version("8.4.3"), "MySQL 8.4.3");
        assert_eq!(
            display_version("5.5.5-10.11.6-MariaDB-1:10.11.6+maria~ubu2204"),
            "MariaDB 10.11.6"
        );
    }

    #[test]
    fn syntax_error_positions() {
        let msg = "You have an error in your SQL syntax; check the manual that corresponds to \
                   your MySQL server version for the right syntax to use near 'FORM t' at line 1";
        assert_eq!(syntax_error_position("SELECT * FORM t", msg), Some(10));
        let msg2 = "... for the right syntax to use near 'nope 1' at line 2";
        assert_eq!(
            syntax_error_position("SELECT 1,\n  中 nope 1", msg2),
            Some(15)
        );
        let msg3 = "... for the right syntax to use near '' at line 1";
        assert_eq!(syntax_error_position("SELECT 1 +", msg3), Some(11));
        assert_eq!(syntax_error_position("x", "Unknown column"), None);
    }
}
