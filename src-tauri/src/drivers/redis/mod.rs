//! Redis driver (`redis` crate, async on tokio): one server, a cluster (`cluster.rs`) or a
//! master found through sentinels (`sentinel.rs`).
//!
//! One connection object = one multiplexed connection behind a mutex that also remembers
//! the selected database (a cluster: one per node, opened as needed). Every request names
//! its database; `SELECT` is sent only when it changes, and requests for different databases
//! never interleave.
//!
//! Keys are listed with `SCAN` only (never `KEYS`). Values are read in pages: `HSCAN`,
//! `SSCAN`, `ZRANGE … WITHSCORES`, `LRANGE`, `XRANGE`, and `GETRANGE` for long strings, so a
//! big key is never read in one go (no `HGETALL`, `LRANGE 0 -1`, `SMEMBERS`).
//!
//! The value code is generic over `ConnectionLike`: a plain connection for one server, a
//! [`cluster::SlotConn`] (routes to the slot's owner, follows MOVED / ASK) in a cluster.

pub mod cluster;
pub mod dump;
pub(crate) mod node;
pub mod sentinel;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use redis::aio::{ConnectionLike, MultiplexedConnection};
use redis::{Cmd, Pipeline, RedisFuture, Value};
use serde::Serialize;
use tokio::sync::{Mutex, MutexGuard, Notify};

use super::keyvalue::{
    CommandCheck, CommandReply, FieldValue, KeyInfo, KeyPage, KvBytes, KvDatabase, NewValue,
    ReadRequest, Resp, ScanRequest, ScannedKey, ScoredMember, StreamEntry, ValuePage, WriteOp,
};
use super::{
    AnyConnection, ConnectParams, DatabaseConnection, DbKind, Driver, KeyValueConnection, Running,
};
use crate::error::{DbError, DbResult, ErrorKind};
use crate::store::config::RedisMode;
use crate::tls;

pub const DEFAULT_PORT: u16 = 6379;

/// Logical databases when `CONFIG GET databases` is not allowed (managed services).
const DEFAULT_DATABASES: u32 = 16;

/// Requests from the tree and the key viewer. Console commands have no limit (`BLPOP 0`
/// may wait forever; the user stops it).
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// `SCAN` gives up collecting a page after this long, returning what it has plus a cursor.
const SCAN_BUDGET: Duration = Duration::from_millis(800);

/// Console replies are cut after this many values (a `KEYS *` on a big database).
const MAX_REPLY_VALUES: usize = 10_000;

/// Strings longer than this are shown truncated (and cannot be edited).
pub const MAX_STRING_BYTES: u64 = 512 * 1024;

/// Checks one command (its arguments, name first) before it is sent; `Err`: the refusal, as
/// shown. Set on a connection with [`RedisConnection::restrict`] (find in the database).
pub type Allow = fn(&[&[u8]]) -> Result<(), String>;

/// Error code of a command the connection's [`Allow`] refused (it was not sent).
pub const NOT_ALLOWED: &str = "NOTALLOWED";

/// A connection whose every command (pipelines too) passes the connection's [`Allow`], once
/// one is set, before it is sent. Without one it only passes commands on.
#[derive(Clone)]
pub(crate) struct Checked<C> {
    conn: C,
    allow: Arc<OnceLock<Allow>>,
}

impl<C> Checked<C> {
    pub(crate) fn new(conn: C, allow: &Arc<OnceLock<Allow>>) -> Self {
        Self { conn, allow: allow.clone() }
    }

    /// The connection itself, for code that needs its type; `None` once restricted (it would
    /// get around the check).
    pub(crate) fn raw(&self) -> Option<&C> {
        self.allow.get().is_none().then_some(&self.conn)
    }

    /// [`Self::raw`], or an error saying why not.
    pub(crate) fn into_raw(self) -> DbResult<C> {
        if self.allow.get().is_some() {
            return Err(DbError::unsupported(trs!(DRIVERS_REDIS_CONNECTION_ONLY_FIND)));
        }
        Ok(self.conn)
    }

    /// After a reconnect (sentinels): the new connection, under the same check.
    pub(crate) fn set(&mut self, conn: C) {
        self.conn = conn;
    }

    fn check<'c>(&self, cmds: impl Iterator<Item = &'c Cmd>) -> redis::RedisResult<()> {
        let Some(allow) = self.allow.get() else {
            return Ok(());
        };
        for cmd in cmds {
            let args: Vec<&[u8]> = cmd
                .args_iter()
                .map(|a| match a {
                    redis::Arg::Simple(b) => b,
                    redis::Arg::Cursor => b"0".as_slice(),
                    _ => b"".as_slice(),
                })
                .collect();
            allow(&args).map_err(|why| redis::make_extension_error(NOT_ALLOWED.to_owned(), Some(why)))?;
        }
        Ok(())
    }
}

impl<C: ConnectionLike + Send> ConnectionLike for Checked<C> {
    fn req_packed_command<'a>(&'a mut self, cmd: &'a Cmd) -> RedisFuture<'a, Value> {
        match self.check(std::iter::once(cmd)) {
            Ok(()) => self.conn.req_packed_command(cmd),
            Err(e) => Box::pin(async move { Err(e) }),
        }
    }

    fn req_packed_commands<'a>(
        &'a mut self,
        pipeline: &'a Pipeline,
        offset: usize,
        count: usize,
    ) -> RedisFuture<'a, Vec<Value>> {
        match self.check(pipeline.cmd_iter()) {
            Ok(()) => self.conn.req_packed_commands(pipeline, offset, count),
            Err(e) => Box::pin(async move { Err(e) }),
        }
    }

    fn get_db(&self) -> i64 {
        self.conn.get_db()
    }
}

// ---------------------------------------------------------------------------------------
// Driver
// ---------------------------------------------------------------------------------------

pub struct RedisDriver;

#[async_trait]
impl Driver for RedisDriver {
    fn kind(&self) -> DbKind {
        DbKind::Redis
    }

    async fn connect(&self, params: ConnectParams<'_>) -> DbResult<AnyConnection> {
        Ok(AnyConnection::KeyValue(Arc::new(
            RedisConnection::connect(&params).await?,
        )))
    }
}

/// A Redis node as the node list shows it (cluster: `CLUSTER NODES`; sentinel: the master,
/// its replicas and the sentinels).
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RedisNode {
    /// Cluster node id.
    pub id: Option<String>,
    /// "master", "replica" or "sentinel".
    pub role: String,
    /// `host:port` as the node reports it.
    pub address: String,
    /// Replicas: their master's address.
    pub master: Option<String>,
    /// Slot ranges, inclusive (cluster masters).
    pub slots: Vec<(u16, u16)>,
    pub slot_count: u32,
    /// Keys in db0 (`INFO keyspace`).
    pub keys: Option<u64>,
    /// `used_memory` in bytes.
    pub memory: Option<u64>,
    /// Link as the cluster / sentinels see it: "connected", "disconnected", "fail", "down"…
    pub link: String,
    /// Raw flags (`myself`, `fail?`, `s_down`…), for the tooltip.
    pub flags: Vec<String>,
    /// This app reached the node just now (for `INFO`).
    pub reachable: bool,
    /// Why it could not be reached.
    pub error: Option<String>,
    /// Sentinel: the master this connection uses.
    pub current: bool,
}

struct Inner {
    conn: Checked<MultiplexedConnection>,
    db: u32,
    /// `host:port` of the server (the sentinel's master: changes after a failover).
    addr: String,
}

enum Backend {
    /// One server, or the master named by sentinels (`sentinel` then reconnects it after a
    /// failover).
    Single {
        inner: Mutex<Inner>,
        sentinel: Option<Arc<sentinel::Sentinel>>,
    },
    Cluster(Arc<cluster::Cluster>),
}

pub struct RedisConnection {
    backend: Backend,
    version: String,
    databases: u32,
    /// A console command is waiting for its reply.
    running: AtomicBool,
    cancel: Notify,
    /// Set after a cancelled command: the reply may still arrive, so the connection is
    /// not reused.
    broken: AtomicBool,
    /// `CLIENT ID` (None when ACL forbids it, and in a cluster: one per node).
    client_id: Option<u64>,
    /// What may be sent, once [`Self::restrict`] set it (shared with every connection).
    allow: Arc<OnceLock<Allow>>,
    /// [`DatabaseConnection::halt`] (shared with the cluster).
    halted: Arc<AtomicBool>,
}

/// Database index from a tree / tab name: "db3" or "3".
pub fn parse_db(name: &str) -> Option<u32> {
    let s = name.trim();
    s.strip_prefix("db").unwrap_or(s).parse().ok()
}

pub fn db_name(index: u32) -> String {
    format!("db{index}")
}

/// `INFO server`, `CONFIG GET databases` and `CLIENT ID`, in one round trip.
async fn server_facts(conn: &MultiplexedConnection) -> DbResult<(String, u32, Option<u64>)> {
    let (mut c1, mut c2, mut c3) = (conn.clone(), conn.clone(), conn.clone());
    let mut info_cmd = redis::cmd("INFO");
    info_cmd.arg("server");
    let mut config_cmd = redis::cmd("CONFIG");
    config_cmd.arg("GET").arg("databases");
    let mut id_cmd = redis::cmd("CLIENT");
    id_cmd.arg("ID");
    let (server, config, client_id) = tokio::join!(
        info_cmd.query_async::<String>(&mut c1),
        // Managed services often forbid CONFIG; 16 is the default.
        config_cmd.query_async::<Vec<String>>(&mut c2),
        // The server status page marks the app's own clients with it; ACL may forbid it.
        id_cmd.query_async::<u64>(&mut c3),
    );
    let server = server.map_err(|e| DbError {
        kind: ErrorKind::Connection,
        ..map_err(e)
    })?;
    let databases = config
        .ok()
        .and_then(|v| v.get(1).and_then(|n| n.parse().ok()))
        .unwrap_or(DEFAULT_DATABASES);
    Ok((server_version(&server), databases, client_id.ok()))
}

impl RedisConnection {
    pub async fn connect(params: &ConnectParams<'_>) -> DbResult<Self> {
        let cfg = params.config;
        let db = params.database().and_then(parse_db).unwrap_or(0);
        let connector = node::Connector::new(params)?;
        let topology = cfg.redis_topology().cloned();
        let allow: Arc<OnceLock<Allow>> = Arc::new(OnceLock::new());
        match topology {
            Some(t) if t.mode == RedisMode::Cluster => {
                let seeds = t.addresses().map_err(DbError::config)?;
                let cluster = cluster::Cluster::connect(connector, seeds, allow.clone()).await?;
                let version = cluster.server_version().await;
                let halted = cluster.halted.clone();
                Ok(Self {
                    halted,
                    ..Self::with_backend(Backend::Cluster(cluster), version, 1, None, allow)
                })
            }
            Some(t) => {
                let sentinels = t.addresses().map_err(DbError::config)?;
                let name = t
                    .master_name
                    .clone()
                    .filter(|n| !n.trim().is_empty())
                    .ok_or_else(|| DbError::config(trs!(DRIVERS_ENTER_PRIMARYS_NAME)))?;
                let s = Arc::new(sentinel::Sentinel::new(
                    connector,
                    sentinels,
                    name,
                    params.sentinel_password,
                ));
                let (conn, addr) = s.open_master(db).await?;
                let (version, databases, client_id) = server_facts(&conn).await?;
                sentinel::watch(&s);
                Ok(Self::with_backend(
                    Backend::Single {
                        inner: Mutex::new(Inner { conn: Checked::new(conn, &allow), db, addr }),
                        sentinel: Some(s),
                    },
                    version,
                    databases,
                    client_id,
                    allow,
                ))
            }
            None => {
                // TCP to `addr` (the tunnel's local port, if any); TLS names the typed host.
                let host = params.host();
                let (addr, port) = params.address(DEFAULT_PORT);
                let target = params.target(DEFAULT_PORT);
                let tcp = tokio::time::timeout(
                    connector.timeout,
                    crate::net::connect(&addr, port),
                )
                .await
                .map_err(|_| {
                    DbError::connection(tr!(
                        DRIVERS_CONNECTING_REDIS_TARGET_TIMED_OUT,
                        target,
                        timeout = connector.timeout.as_secs()
                    ))
                })?
                .map_err(|e| {
                    DbError::connection(tr!(DRIVERS_CANT_CONNECT_REDIS_TARGET, target))
                        .with_detail(e.to_string())
                })?;
                let _ = tcp.set_nodelay(true);
                let login = connector.data_login.clone();
                let conn = connector
                    .handshake(tcp, &host, &target, &login, db as i64)
                    .await?;
                let (version, databases, client_id) = server_facts(&conn).await?;
                let port = params.config.port.unwrap_or(DEFAULT_PORT);
                Ok(Self::with_backend(
                    Backend::Single {
                        inner: Mutex::new(Inner {
                            conn: Checked::new(conn, &allow),
                            db,
                            addr: node::join_addr(&host, port),
                        }),
                        sentinel: None,
                    },
                    version,
                    databases,
                    client_id,
                    allow,
                ))
            }
        }
    }

    fn with_backend(
        backend: Backend,
        version: String,
        databases: u32,
        client_id: Option<u64>,
        allow: Arc<OnceLock<Allow>>,
    ) -> Self {
        Self {
            backend,
            version,
            databases,
            running: AtomicBool::new(false),
            cancel: Notify::new(),
            broken: AtomicBool::new(false),
            client_id,
            allow,
            halted: Arc::default(),
        }
    }

    /// From now on every command this connection sends (on every node, after reconnects
    /// too) is checked by `allow` first; a refused one is not sent and fails with code
    /// [`NOT_ALLOWED`]. Once per connection: a second call changes nothing and says so.
    /// Sign-in and the database chosen while connecting come before it.
    pub fn restrict(&self, allow: Allow) -> bool {
        self.allow.set(allow).is_ok()
    }

    pub fn is_cluster(&self) -> bool {
        matches!(self.backend, Backend::Cluster(_))
    }

    /// The cluster router (tests use it to check redirects).
    pub fn cluster(&self) -> Option<&Arc<cluster::Cluster>> {
        match &self.backend {
            Backend::Cluster(c) => Some(c),
            Backend::Single { .. } => None,
        }
    }

    /// The sentinels behind this connection (Sentinel mode).
    pub fn sentinel(&self) -> Option<&Arc<sentinel::Sentinel>> {
        match &self.backend {
            Backend::Single { sentinel, .. } => sentinel.as_ref(),
            Backend::Cluster(_) => None,
        }
    }

    /// `host:port` of the server in use (the sentinel's current master).
    pub async fn server_address(&self) -> Option<String> {
        match &self.backend {
            Backend::Single { inner, .. } => Some(inner.lock().await.addr.clone()),
            Backend::Cluster(_) => None,
        }
    }

    fn check_broken(&self) -> DbResult<()> {
        if self.broken.load(Ordering::SeqCst) {
            return Err(DbError::connection(trs!(
                DRIVERS_CONNECTION_CLOSED_PREVIOUS_COMMAND_WAS
            )));
        }
        Ok(())
    }

    /// Locks the single server's connection with `db` selected.
    async fn on_db(&self, db: u32) -> DbResult<MutexGuard<'_, Inner>> {
        self.check_broken()?;
        let Backend::Single { inner, .. } = &self.backend else {
            return Err(DbError::internal(trs!(
                DRIVERS_CLUSTER_CONNECTION_HAS_NO_SINGLE
            )));
        };
        let mut inner = inner.lock().await;
        if inner.db != db {
            timed(
                redis::cmd("SELECT")
                    .arg(db)
                    .query_async::<()>(&mut inner.conn),
            )
            .await?;
            inner.db = db;
        }
        Ok(inner)
    }

    /// Cluster: only db0 exists.
    fn cluster_db(db: u32) -> DbResult<()> {
        if db != 0 {
            return Err(DbError::query(tr!(DRIVERS_CLUSTER_HAS_ONLY_DB0_NOT, db)));
        }
        Ok(())
    }

    /// After `e` with sentinels: a failover symptom (connection gone, `READONLY`) makes it ask
    /// the sentinels for the master and reconnect; then the request runs again when `retry`
    /// (reads) or when the server refused the write (`READONLY`: it was not executed).
    async fn recover_after(&self, e: DbError, retry: bool) -> Recovery {
        let Backend::Single {
            inner,
            sentinel: Some(s),
        } = &self.backend
        else {
            return Recovery::Fail(e);
        };
        if !sentinel::failover_symptom(&e) {
            return Recovery::Fail(e);
        }
        let refused = e.code.as_deref() == Some("READONLY");
        match s.reconnect(inner, &self.broken).await {
            Ok(_) if retry || refused => Recovery::Retry,
            Ok(switch) => {
                let mut e = e;
                e.kind = ErrorKind::Query;
                e.message = reconnected(switch, dump::in_part_batch(&e));
                Recovery::Fail(e)
            }
            Err(_) => Recovery::Fail(e),
        }
    }
}

enum Recovery {
    Retry,
    Fail(DbError),
}

/// What a write that met a reconnect says: reconnected (to `to`, after a failover), and that it
/// may not have run, except in the middle of a batch of keys (`batch`, see [`dump::part_batch`]):
/// part of that may have been done, and the interface says so after this.
fn reconnected(to: Option<String>, batch: bool) -> String {
    match (to, batch) {
        (Some(to), false) => tr!(DRIVERS_FAILOVER_RECONNECTED_NEW_PRIMARY_OPERATION, to),
        (Some(to), true) => tr!(DRIVERS_FAILOVER_RECONNECTED_NEW_PRIMARY_MID_BATCH, to),
        (None, false) => trs!(DRIVERS_CONNECTION_DROPPED_WAS_RECONNECTED_PRIMARY).into(),
        (None, true) => trs!(DRIVERS_CONNECTION_DROPPED_RECONNECTED_MID_BATCH).into(),
    }
}

/// Runs `$body` (an expression, evaluated again on retry); see
/// [`RedisConnection::recover_after`].
macro_rules! guarded {
    ($self:ident, $retry:expr, $body:expr) => {{
        match $body {
            Ok(v) => Ok(v),
            Err(e) => match $self.recover_after(e, $retry).await {
                Recovery::Retry => $body,
                Recovery::Fail(e) => Err(e),
            },
        }
    }};
}
#[async_trait]
impl DatabaseConnection for RedisConnection {
    fn server_id(&self) -> Option<u64> {
        self.client_id
    }

    async fn server_version(&self) -> DbResult<String> {
        Ok(self.version.clone())
    }

    async fn ping(&self) -> DbResult<()> {
        match &self.backend {
            Backend::Single { .. } => {
                guarded!(
                    self,
                    true,
                    async {
                        let Backend::Single { inner, .. } = &self.backend else {
                            unreachable!()
                        };
                        let mut c = inner.lock().await.conn.clone();
                        timed(redis::cmd("PING").query_async::<String>(&mut c))
                            .await
                            .map(|_| ())
                    }
                    .await
                )
            }
            Backend::Cluster(cl) => cl.ping().await,
        }
    }

    async fn list_databases(&self) -> DbResult<Vec<String>> {
        Ok((0..self.databases).map(db_name).collect())
    }

    async fn close(&self) -> DbResult<()> {
        // Dropping the last handle closes the sockets; nothing to flush.
        Ok(())
    }

    fn halt(&self) {
        self.halted.store(true, Ordering::SeqCst);
    }
}

#[async_trait]
impl KeyValueConnection for RedisConnection {
    fn redis_conn(&self) -> Option<MultiplexedConnection> {
        match &self.backend {
            Backend::Single { inner, .. } => inner.try_lock().ok().and_then(|g| g.conn.raw().cloned()),
            Backend::Cluster(cl) => cl.any_conn(),
        }
    }

    fn redis(&self) -> Option<&RedisConnection> {
        Some(self)
    }

    async fn databases(&self) -> DbResult<Vec<KvDatabase>> {
        match &self.backend {
            Backend::Single { inner, .. } => {
                guarded!(
                    self,
                    true,
                    async {
                        let db = inner.lock().await.db;
                        let mut g = self.on_db(db).await?;
                        let info: String =
                            timed(redis::cmd("INFO").arg("keyspace").query_async(&mut g.conn))
                                .await?;
                        Ok(parse_keyspace(&info, self.databases))
                    }
                    .await
                )
            }
            Backend::Cluster(cl) => cl.databases().await,
        }
    }

    async fn scan(&self, req: &ScanRequest) -> DbResult<KeyPage> {
        let want = req.count.clamp(1, 10_000) as usize;
        let pattern = req
            .pattern
            .as_deref()
            .filter(|p| !p.is_empty())
            .unwrap_or("*");
        match &self.backend {
            Backend::Single { .. } => {
                guarded!(
                    self,
                    true,
                    async {
                        let mut g = self.on_db(req.db).await?;
                        let cursor = scan_cursor(req.cursor.as_deref())?;
                        let (cursor, keys) = scan_node(&mut g.conn, pattern, cursor, want).await?;
                        let (types, _) = key_types(&mut g.conn, &keys).await?;
                        Ok(KeyPage {
                            keys: keys
                                .into_iter()
                                .zip(types)
                                .map(|(k, t)| ScannedKey {
                                    key: KvBytes::from_vec(k),
                                    key_type: t,
                                    slot: None,
                                    node: None,
                                })
                                .collect(),
                            cursor,
                        })
                    }
                    .await
                )
            }
            Backend::Cluster(cl) => {
                Self::cluster_db(req.db)?;
                self.check_broken()?;
                cl.scan(pattern, req.cursor.as_deref(), want).await
            }
        }
    }

    async fn key_info(&self, db: u32, key: &KvBytes) -> DbResult<KeyInfo> {
        let k = key.to_vec()?;
        match &self.backend {
            Backend::Single { .. } => {
                guarded!(
                    self,
                    true,
                    async {
                        let g = self.on_db(db).await?;
                        let c = g.conn.clone();
                        drop(g);
                        key_info_on(c, key, &k).await
                    }
                    .await
                )
            }
            Backend::Cluster(cl) => {
                Self::cluster_db(db)?;
                self.check_broken()?;
                let slot = cluster::key_slot(&k);
                let mut info = key_info_on(cl.slot_conn(slot), key, &k).await?;
                info.slot = Some(slot);
                info.node = cl.owner_addr(slot);
                Ok(info)
            }
        }
    }

    async fn read(&self, db: u32, key: &KvBytes, req: &ReadRequest) -> DbResult<ValuePage> {
        let k = key.to_vec()?;
        match &self.backend {
            Backend::Single { .. } => {
                guarded!(
                    self,
                    true,
                    async {
                        let mut g = self.on_db(db).await?;
                        read_on(&mut g.conn, &k, req).await
                    }
                    .await
                )
            }
            Backend::Cluster(cl) => {
                Self::cluster_db(db)?;
                self.check_broken()?;
                read_on(&mut cl.slot_conn(cluster::key_slot(&k)), &k, req).await
            }
        }
    }

    async fn write(&self, db: u32, op: &WriteOp) -> DbResult<()> {
        match &self.backend {
            Backend::Single { .. } => {
                guarded!(
                    self,
                    false,
                    async {
                        let mut g = self.on_db(db).await?;
                        write_on(&mut g.conn, op).await
                    }
                    .await
                )
            }
            Backend::Cluster(cl) => {
                Self::cluster_db(db)?;
                self.check_broken()?;
                cl.write(op).await
            }
        }
    }

    async fn check_command(&self, line: &str) -> DbResult<CommandCheck> {
        let argv = split_args(line).map_err(DbError::query)?;
        let argv = match &self.backend {
            Backend::Cluster(_) => cluster::strip_target(argv).1,
            Backend::Single { .. } => argv,
        };
        if argv.is_empty() {
            return Err(DbError::query(trs!(DRIVERS_ENTER_COMMAND)));
        }
        hidden_in_name(&argv)?;
        let (name, sub, full) = command_name(&argv);
        let mut dangerous = is_dangerous(&name, sub.as_deref());
        let reason = danger_reason(&name, argv.len().saturating_sub(1));
        dangerous |= reason.is_some();
        let write = if READ_ONLY_HINTS.contains(&full.as_str()) {
            false
        } else {
            let info_cmd = command_info(&name, sub.as_deref());
            let reply = match &self.backend {
                Backend::Single { inner, .. } => {
                    let mut c = inner.lock().await.conn.clone();
                    timed(info_cmd.query_async::<Value>(&mut c)).await
                }
                Backend::Cluster(cl) => cl.ask(&info_cmd).await,
            };
            reply.ok().as_ref().and_then(described).is_none_or(command_writes)
        };
        Ok(CommandCheck {
            name: full,
            // Dangerous admin commands (CONFIG SET, SHUTDOWN…) carry no "write" flag but
            // change the server.
            write: write || dangerous,
            dangerous,
            reason: reason
                .or_else(|| dangerous.then(|| trs!(DRIVERS_MAY_WIPE_DATA_AFFECT_WHOLE).to_owned())),
        })
    }

    async fn command(&self, db: u32, line: &str) -> DbResult<CommandReply> {
        let argv = split_args(line).map_err(DbError::query)?;
        match &self.backend {
            Backend::Cluster(cl) => {
                Self::cluster_db(db)?;
                self.check_broken()?;
                cl.command(argv, self).await
            }
            Backend::Single { .. } => {
                let Some(first) = argv.first() else {
                    return Err(DbError::query(trs!(DRIVERS_ENTER_COMMAND)));
                };
                hidden_in_name(&argv)?;
                let name = String::from_utf8_lossy(first).to_ascii_uppercase();
                if let Some(why) = refused(&name) {
                    return Err(DbError::unsupported(why));
                }
                let cmd = build_cmd(&name, &argv[1..]);
                // User statements are never run twice: after a failover only the connection
                // is renewed, and the error says so.
                guarded!(
                    self,
                    false,
                    async {
                        let mut g = self.on_db(db).await?;
                        let (result, elapsed_ms) = self.run_console(cmd.query_async::<Value>(&mut g.conn)).await?;
                        let reply = match result {
                            Ok(v) => v,
                            Err(e) => {
                                let err = map_err(e);
                                if err.kind == ErrorKind::Connection {
                                    return Err(err);
                                }
                                if err.code.as_deref() == Some("READONLY") {
                                    // A failover demoted the server: reconnect (guarded) first.
                                    return Err(err);
                                }
                                return Ok(CommandReply {
                                    reply: error_reply(&err),
                                    db: g.db,
                                    elapsed_ms,
                                    node: None,
                                    place: None,
                                });
                            }
                        };
                        if name == "SELECT" {
                            if let Some(n) = argv
                                .get(1)
                                .and_then(|a| std::str::from_utf8(a).ok())
                                .and_then(|s| s.parse().ok())
                            {
                                g.db = n;
                            }
                        }
                        let mut budget = MAX_REPLY_VALUES;
                        Ok(CommandReply {
                            reply: to_resp(reply, &mut budget),
                            db: g.db,
                            elapsed_ms,
                            node: None,
                            place: None,
                        })
                    }
                    .await
                )
            }
        }
    }

    async fn cancel(&self) -> DbResult<bool> {
        if !self.running.load(Ordering::SeqCst) {
            return Ok(false);
        }
        self.cancel.notify_waiters();
        Ok(true)
    }

    async fn nodes(&self) -> DbResult<Vec<RedisNode>> {
        match &self.backend {
            Backend::Cluster(cl) => cl.nodes().await,
            Backend::Single {
                inner,
                sentinel: Some(s),
            } => {
                let current = inner.lock().await.addr.clone();
                s.nodes(&current).await
            }
            Backend::Single { .. } => Ok(Vec::new()),
        }
    }

    async fn dump_keys(
        &self,
        db: u32,
        keys: &[Vec<u8>],
        mode: dump::DumpMode,
    ) -> DbResult<Vec<Option<dump::KeyRecord>>> {
        match &self.backend {
            Backend::Single { .. } => {
                guarded!(
                    self,
                    true,
                    async {
                        let mut g = self.on_db(db).await?;
                        dump::dump_batch(&mut g.conn, keys, mode).await
                    }
                    .await
                )
            }
            Backend::Cluster(cl) => {
                Self::cluster_db(db)?;
                self.check_broken()?;
                cl.dump_keys(keys, mode).await
            }
        }
    }

    async fn restore_keys(
        &self,
        db: u32,
        records: &[dump::KeyRecord],
        replace: bool,
    ) -> DbResult<Vec<dump::Outcome>> {
        match &self.backend {
            Backend::Single { .. } => {
                // Refused writes (READONLY after a failover) were not executed: safe to repeat.
                guarded!(
                    self,
                    false,
                    async {
                        let mut g = self.on_db(db).await?;
                        dump::restore_batch(&mut g.conn, records, replace).await
                    }
                    .await
                )
            }
            Backend::Cluster(cl) => {
                Self::cluster_db(db)?;
                self.check_broken()?;
                cl.restore_keys(records, replace).await
            }
        }
    }
}

impl RedisConnection {
    /// Sends a console command (`send`) and waits for the reply, or for "stop" (then the
    /// connection is marked broken: the reply may still come). `Err` only when stopped.
    pub(crate) async fn run_console<T>(&self, send: impl std::future::Future<Output = T>) -> DbResult<(T, f64)> {
        let started = Instant::now();
        let _running = Running::start(&self.running);
        if self.halted.load(Ordering::SeqCst) {
            return Err(stopped().not_done());
        }
        let result = tokio::select! {
            r = send => r,
            _ = self.cancel.notified() => {
                self.broken.store(true, Ordering::SeqCst);
                return Err(stopped());
            }
        };
        Ok((result, started.elapsed().as_secs_f64() * 1000.0))
    }
}

const CANCELLED: &str = "CANCELLED";

fn stopped() -> DbError {
    DbError::query(trs!(DRIVERS_STOPPED)).with_code(CANCELLED)
}

/// A console command from its parts.
fn build_cmd(name: &str, args: &[Vec<u8>]) -> redis::Cmd {
    let mut cmd = redis::cmd(name);
    for a in args {
        cmd.arg(a.as_slice());
    }
    cmd
}

/// A server error as the console shows it (`ERR …`).
fn error_reply(err: &DbError) -> Resp {
    Resp::Error {
        v: match &err.code {
            Some(code) => format!("{code} {}", err.message),
            None => err.message.clone(),
        },
    }
}

// ---------------------------------------------------------------------------------------
// Value code, generic over the connection (one server, or a cluster slot)
// ---------------------------------------------------------------------------------------

/// A server's scan cursor as it came back from the window or an AI tool: a number, "0" at first.
fn scan_cursor(cursor: Option<&str>) -> DbResult<&str> {
    match cursor.unwrap_or("0") {
        c if !c.is_empty() && c.bytes().all(|b| b.is_ascii_digit()) => Ok(c),
        _ => Err(DbError::query(trs!(DRIVERS_CANT_UNDERSTAND_SCAN_CURSOR_RELOAD))),
    }
}

/// `SCAN` from `cursor` until `want` keys, the end, or the time budget.
async fn scan_node<C: ConnectionLike + Send>(
    c: &mut C,
    pattern: &str,
    cursor: &str,
    want: usize,
) -> DbResult<(String, Vec<Vec<u8>>)> {
    let mut cursor = cursor.to_owned();
    let mut keys: Vec<Vec<u8>> = Vec::new();
    let started = Instant::now();
    loop {
        let (next, batch): (String, Vec<Vec<u8>>) = timed(
            redis::cmd("SCAN")
                .arg(&cursor)
                .arg("MATCH")
                .arg(pattern)
                .arg("COUNT")
                .arg(want.max(100))
                .query_async(c),
        )
        .await?;
        keys.extend(batch);
        cursor = next;
        if cursor == "0" || keys.len() >= want || started.elapsed() > SCAN_BUDGET {
            return Ok((cursor, keys));
        }
    }
}

/// `TYPE` of each key, pipelined ("none" for keys gone meanwhile, or refused), and whether the
/// server said that one of them is another node's.
async fn key_types<C: ConnectionLike + Send>(c: &mut C, keys: &[Vec<u8>]) -> DbResult<(Vec<String>, bool)> {
    if keys.is_empty() {
        return Ok((Vec::new(), false));
    }
    let mut pipe = redis::pipe();
    pipe.ignore_errors();
    for k in keys {
        pipe.cmd("TYPE").arg(k.as_slice());
    }
    let values: Vec<Value> = timed(pipe.query_async(c)).await?;
    let moved = |v: &Value| matches!(v, Value::ServerError(e) if e.kind() == Some(redis::ServerErrorKind::Moved));
    let elsewhere = values.iter().any(moved);
    let types = values
        .into_iter()
        .map(|v| match v {
            Value::SimpleString(s) => s,
            Value::BulkString(b) => String::from_utf8_lossy(&b).into_owned(),
            _ => "none".into(),
        })
        .collect();
    Ok((types, elsewhere))
}

async fn key_info_on<C: ConnectionLike + Clone + Send>(
    c: C,
    key: &KvBytes,
    k: &[u8],
) -> DbResult<KeyInfo> {
    let mut c0 = c.clone();
    let (key_type, ttl): (String, i64) = timed(
        redis::pipe()
            .cmd("TYPE")
            .arg(k)
            .cmd("TTL")
            .arg(k)
            .query_async(&mut c0),
    )
    .await?;
    if key_type == "none" {
        return Ok(KeyInfo {
            key: key.clone(),
            key_type,
            ttl: -2,
            memory: None,
            encoding: None,
            length: None,
            slot: None,
            node: None,
        });
    }
    let len_cmd = length_command(&key_type);
    // Optional extras: each may be refused (ACL, renamed commands), so not one pipeline.
    let (mut c1, mut c2, mut c3) = (c.clone(), c.clone(), c);
    let memory = async {
        redis::cmd("MEMORY")
            .arg("USAGE")
            .arg(k)
            .query_async::<Option<u64>>(&mut c1)
            .await
            .ok()
            .flatten()
    };
    let encoding = async {
        redis::cmd("OBJECT")
            .arg("ENCODING")
            .arg(k)
            .query_async::<Option<String>>(&mut c2)
            .await
            .ok()
            .flatten()
    };
    let length = async {
        match len_cmd {
            Some(cmd) => redis::cmd(cmd)
                .arg(k)
                .query_async::<u64>(&mut c3)
                .await
                .ok(),
            None => None,
        }
    };
    let (memory, encoding, length) = tokio::time::timeout(REQUEST_TIMEOUT, async {
        tokio::join!(memory, encoding, length)
    })
    .await
    .map_err(|_| timeout_error())?;
    Ok(KeyInfo {
        key: key.clone(),
        key_type,
        ttl,
        memory,
        encoding,
        length,
        slot: None,
        node: None,
    })
}

/// `STRLEN` / `HLEN` / … for a type.
fn length_command(key_type: &str) -> Option<&'static str> {
    match key_type {
        "string" => Some("STRLEN"),
        "hash" => Some("HLEN"),
        "list" => Some("LLEN"),
        "set" => Some("SCARD"),
        "zset" => Some("ZCARD"),
        "stream" => Some("XLEN"),
        _ => None,
    }
}

async fn read_on<C: ConnectionLike + Send>(
    c: &mut C,
    k: &[u8],
    req: &ReadRequest,
) -> DbResult<ValuePage> {
    match req {
        ReadRequest::String { max_bytes } => {
            let max = max_bytes
                .unwrap_or(MAX_STRING_BYTES)
                .clamp(1, 64 * 1024 * 1024);
            let total: u64 = timed(redis::cmd("STRLEN").arg(k).query_async(c)).await?;
            let bytes: Vec<u8> = if total <= max {
                timed(redis::cmd("GET").arg(k).query_async::<Option<Vec<u8>>>(c))
                    .await?
                    .unwrap_or_default()
            } else {
                timed(
                    redis::cmd("GETRANGE")
                        .arg(k)
                        .arg(0)
                        .arg(max - 1)
                        .query_async(c),
                )
                .await?
            };
            Ok(ValuePage::String {
                value: KvBytes::from_vec(bytes),
                total,
                truncated: total > max,
            })
        }
        ReadRequest::Hash {
            cursor,
            count,
            pattern,
        } => {
            let (cursor, flat) = scan_collection(c, "HSCAN", k, cursor, *count, pattern, 2).await?;
            let mut entries = Vec::with_capacity(flat.len() / 2);
            let mut it = flat.into_iter();
            while let (Some(f), Some(v)) = (it.next(), it.next()) {
                entries.push(FieldValue {
                    field: KvBytes::from_vec(f),
                    value: KvBytes::from_vec(v),
                });
            }
            Ok(ValuePage::Hash { entries, cursor })
        }
        ReadRequest::Set {
            cursor,
            count,
            pattern,
        } => {
            let (cursor, members) =
                scan_collection(c, "SSCAN", k, cursor, *count, pattern, 1).await?;
            Ok(ValuePage::Set {
                members: members.into_iter().map(KvBytes::from_vec).collect(),
                cursor,
            })
        }
        ReadRequest::Zset { offset, count } => {
            let offset = (*offset).max(0);
            let stop = offset + (*count).clamp(1, 10_000) as i64 - 1;
            let flat: Vec<Vec<u8>> = timed(
                redis::cmd("ZRANGE")
                    .arg(k)
                    .arg(offset)
                    .arg(stop)
                    .arg("WITHSCORES")
                    .query_async(c),
            )
            .await?;
            let mut members = Vec::with_capacity(flat.len() / 2);
            let mut it = flat.into_iter();
            while let (Some(m), Some(s)) = (it.next(), it.next()) {
                members.push(ScoredMember {
                    member: KvBytes::from_vec(m),
                    score: String::from_utf8_lossy(&s).into_owned(),
                });
            }
            Ok(ValuePage::Zset { members, offset })
        }
        ReadRequest::List { offset, count } => {
            let offset = (*offset).max(0);
            let stop = offset + (*count).clamp(1, 10_000) as i64 - 1;
            let items: Vec<Vec<u8>> = timed(
                redis::cmd("LRANGE")
                    .arg(k)
                    .arg(offset)
                    .arg(stop)
                    .query_async(c),
            )
            .await?;
            Ok(ValuePage::List {
                items: items.into_iter().map(KvBytes::from_vec).collect(),
                offset,
            })
        }
        ReadRequest::Stream { after, count } => {
            let count = (*count).clamp(1, 10_000);
            let start = match after.as_deref().filter(|s| !s.is_empty()) {
                Some(id) => format!("({id}"),
                None => "-".into(),
            };
            let raw: Value = timed(
                redis::cmd("XRANGE")
                    .arg(k)
                    .arg(&start)
                    .arg("+")
                    .arg("COUNT")
                    .arg(count + 1)
                    .query_async(c),
            )
            .await?;
            let mut entries = parse_stream(raw);
            let more = entries.len() > count as usize;
            entries.truncate(count as usize);
            let next = if more {
                entries.last().map(|e| e.id.clone())
            } else {
                None
            };
            Ok(ValuePage::Stream { entries, next })
        }
    }
}

/// The key a write is about (all but `Delete` name exactly one).
pub(crate) fn op_key(op: &WriteOp) -> Option<&KvBytes> {
    match op {
        WriteOp::SetString { key, .. }
        | WriteOp::Expire { key, .. }
        | WriteOp::Rename { key, .. }
        | WriteOp::HashSet { key, .. }
        | WriteOp::HashDelete { key, .. }
        | WriteOp::ListSet { key, .. }
        | WriteOp::ListPush { key, .. }
        | WriteOp::ListRemoveAt { key, .. }
        | WriteOp::SetAdd { key, .. }
        | WriteOp::SetRemove { key, .. }
        | WriteOp::ZsetAdd { key, .. }
        | WriteOp::ZsetRemove { key, .. }
        | WriteOp::StreamDelete { key, .. }
        | WriteOp::Create { key, .. } => Some(key),
        WriteOp::Delete { .. } => None,
    }
}

async fn write_on<C: ConnectionLike + Send>(c: &mut C, op: &WriteOp) -> DbResult<()> {
    let bytes_all = |v: &[KvBytes]| v.iter().map(KvBytes::to_vec).collect::<DbResult<Vec<_>>>();
    match op {
        WriteOp::SetString {
            key,
            value,
            keep_ttl,
        } => {
            let mut cmd = redis::cmd("SET");
            cmd.arg(key.to_vec()?).arg(value.to_vec()?);
            if *keep_ttl {
                cmd.arg("KEEPTTL");
            }
            timed(cmd.query_async::<()>(c)).await
        }
        WriteOp::Expire { key, seconds } => {
            let k = key.to_vec()?;
            let done: i64 = match seconds {
                Some(s) if *s > 0 => {
                    timed(redis::cmd("EXPIRE").arg(&k).arg(*s).query_async(c)).await?
                }
                Some(_) => return Err(DbError::config(trs!(DRIVERS_EXPIRY_MUST_MORE_THAN_0_SECONDS))),
                None => {
                    let _: i64 = timed(redis::cmd("PERSIST").arg(&k).query_async(c)).await?;
                    1
                }
            };
            if done == 0 {
                return Err(gone(key));
            }
            Ok(())
        }
        WriteOp::Rename { key, new_key } => {
            let done: i64 = timed(
                redis::cmd("RENAMENX")
                    .arg(key.to_vec()?)
                    .arg(new_key.to_vec()?)
                    .query_async(c),
            )
            .await?;
            if done == 0 {
                return Err(DbError::query(tr!(
                    DRIVERS_KEY_NAMED_NEW_KEY_ALREADY,
                    new_key = display(new_key)
                )));
            }
            Ok(())
        }
        WriteOp::Delete { keys } => {
            let keys = bytes_all(keys)?;
            if keys.is_empty() {
                return Ok(());
            }
            match timed(redis::cmd("UNLINK").arg(&keys).query_async::<i64>(c)).await {
                Ok(_) => Ok(()),
                // Redis < 4.0.
                Err(e) if e.code.as_deref() == Some("ERR") => {
                    timed(redis::cmd("DEL").arg(&keys).query_async::<i64>(c))
                        .await
                        .map(|_| ())
                }
                Err(e) => Err(e),
            }
        }
        WriteOp::HashSet {
            key,
            field,
            value,
            old_field,
        } => {
            let k = key.to_vec()?;
            let mut pipe = redis::pipe();
            pipe.atomic();
            if let Some(old) = old_field.as_ref().filter(|o| *o != field) {
                pipe.cmd("HDEL").arg(&k).arg(old.to_vec()?).ignore();
            }
            pipe.cmd("HSET")
                .arg(&k)
                .arg(field.to_vec()?)
                .arg(value.to_vec()?)
                .ignore();
            timed(pipe.query_async::<()>(c)).await
        }
        WriteOp::HashDelete { key, fields } => {
            let fields = bytes_all(fields)?;
            timed(
                redis::cmd("HDEL")
                    .arg(key.to_vec()?)
                    .arg(&fields)
                    .query_async::<i64>(c),
            )
            .await
            .map(|_| ())
        }
        WriteOp::ListSet { key, index, value } => {
            timed(
                redis::cmd("LSET")
                    .arg(key.to_vec()?)
                    .arg(*index)
                    .arg(value.to_vec()?)
                    .query_async::<()>(c),
            )
            .await
        }
        WriteOp::ListPush { key, values, head } => {
            let values = bytes_all(values)?;
            timed(
                redis::cmd(if *head { "LPUSH" } else { "RPUSH" })
                    .arg(key.to_vec()?)
                    .arg(&values)
                    .query_async::<i64>(c),
            )
            .await
            .map(|_| ())
        }
        WriteOp::ListRemoveAt { key, index } => {
            let k = key.to_vec()?;
            let marker = format!("__db-client-removed-{}__", uuid::Uuid::new_v4());
            timed(
                redis::pipe()
                    .atomic()
                    .cmd("LSET")
                    .arg(&k)
                    .arg(*index)
                    .arg(&marker)
                    .ignore()
                    .cmd("LREM")
                    .arg(&k)
                    .arg(1)
                    .arg(&marker)
                    .ignore()
                    .query_async::<()>(c),
            )
            .await
        }
        WriteOp::SetAdd {
            key,
            member,
            old_member,
        } => {
            let k = key.to_vec()?;
            let mut pipe = redis::pipe();
            pipe.atomic();
            if let Some(old) = old_member.as_ref().filter(|o| *o != member) {
                pipe.cmd("SREM").arg(&k).arg(old.to_vec()?).ignore();
            }
            pipe.cmd("SADD").arg(&k).arg(member.to_vec()?).ignore();
            timed(pipe.query_async::<()>(c)).await
        }
        WriteOp::SetRemove { key, members } => {
            let members = bytes_all(members)?;
            timed(
                redis::cmd("SREM")
                    .arg(key.to_vec()?)
                    .arg(&members)
                    .query_async::<i64>(c),
            )
            .await
            .map(|_| ())
        }
        WriteOp::ZsetAdd {
            key,
            member,
            score,
            old_member,
        } => {
            let score = parse_score(score)?;
            let k = key.to_vec()?;
            let mut pipe = redis::pipe();
            pipe.atomic();
            if let Some(old) = old_member.as_ref().filter(|o| *o != member) {
                pipe.cmd("ZREM").arg(&k).arg(old.to_vec()?).ignore();
            }
            pipe.cmd("ZADD")
                .arg(&k)
                .arg(&score)
                .arg(member.to_vec()?)
                .ignore();
            timed(pipe.query_async::<()>(c)).await
        }
        WriteOp::ZsetRemove { key, members } => {
            let members = bytes_all(members)?;
            timed(
                redis::cmd("ZREM")
                    .arg(key.to_vec()?)
                    .arg(&members)
                    .query_async::<i64>(c),
            )
            .await
            .map(|_| ())
        }
        WriteOp::StreamDelete { key, ids } => timed(
            redis::cmd("XDEL")
                .arg(key.to_vec()?)
                .arg(ids)
                .query_async::<i64>(c),
        )
        .await
        .map(|_| ()),
        WriteOp::Create { key, value, ttl } => {
            let k = key.to_vec()?;
            if k.is_empty() {
                return Err(DbError::config(trs!(DRIVERS_KEY_CANT_EMPTY)));
            }
            let exists: i64 = timed(redis::cmd("EXISTS").arg(&k).query_async(c)).await?;
            if exists > 0 {
                return Err(DbError::query(tr!(
                    DRIVERS_KEY_ALREADY_EXISTS,
                    key = display(key)
                )));
            }
            let mut pipe = redis::pipe();
            pipe.atomic();
            match value {
                NewValue::String { value } => {
                    pipe.cmd("SET").arg(&k).arg(value.to_vec()?).ignore();
                }
                NewValue::Hash { field, value } => {
                    pipe.cmd("HSET")
                        .arg(&k)
                        .arg(field.to_vec()?)
                        .arg(value.to_vec()?)
                        .ignore();
                }
                NewValue::List { value } => {
                    pipe.cmd("RPUSH").arg(&k).arg(value.to_vec()?).ignore();
                }
                NewValue::Set { member } => {
                    pipe.cmd("SADD").arg(&k).arg(member.to_vec()?).ignore();
                }
                NewValue::Zset { member, score } => {
                    pipe.cmd("ZADD")
                        .arg(&k)
                        .arg(parse_score(score)?)
                        .arg(member.to_vec()?)
                        .ignore();
                }
                NewValue::Stream { field, value } => {
                    pipe.cmd("XADD")
                        .arg(&k)
                        .arg("*")
                        .arg(field.to_vec()?)
                        .arg(value.to_vec()?)
                        .ignore();
                }
            }
            if let Some(s) = ttl.filter(|s| *s > 0) {
                pipe.cmd("EXPIRE").arg(&k).arg(s).ignore();
            }
            timed(pipe.query_async::<()>(c)).await
        }
    }
}

// ---------------------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------------------

pub(crate) async fn timed<T>(
    f: impl std::future::Future<Output = redis::RedisResult<T>>,
) -> DbResult<T> {
    match tokio::time::timeout(REQUEST_TIMEOUT, f).await {
        Ok(r) => r.map_err(map_err),
        Err(_) => Err(timeout_error()),
    }
}

pub(crate) fn timeout_error() -> DbError {
    DbError::connection(tr!(
        DRIVERS_REDIS_DIDNT_RESPOND_WITHIN_SECONDS,
        seconds = REQUEST_TIMEOUT.as_secs()
    ))
}

pub(crate) fn gone(key: &KvBytes) -> DbError {
    DbError::query(tr!(DRIVERS_KEY_NO_LONGER_EXISTS, key = display(key)))
}

pub(crate) fn display(key: &KvBytes) -> String {
    match key {
        KvBytes::Text(s) => s.clone(),
        KvBytes::Binary { hex } => format!("0x{hex}"),
    }
}

/// The most characters of a key's name a summary or a message shows.
const SHOWN_KEY_CHARS: usize = 100;

/// A key's name for a summary or a message: as [`display`] shows it (one that isn't UTF-8 in hex,
/// `0x…`), cut after [`SHOWN_KEY_CHARS`] characters with `…`.
pub(crate) fn key_name(key: &[u8]) -> String {
    let s = display(&KvBytes::from_vec(key.to_vec()));
    if s.chars().count() <= SHOWN_KEY_CHARS {
        return s;
    }
    let mut cut: String = s.chars().take(SHOWN_KEY_CHARS).collect();
    cut.push('…');
    cut
}

pub(crate) fn parse_score(score: &str) -> DbResult<String> {
    let s = score.trim();
    let ok = matches!(s.to_ascii_lowercase().as_str(), "inf" | "+inf" | "-inf")
        || s.parse::<f64>().is_ok_and(|f| f.is_finite());
    if ok {
        Ok(s.to_owned())
    } else {
        Err(DbError::config(tr!(DRIVERS_SCORE_MUST_NUMBER_SCORE, score)))
    }
}

/// `HSCAN` / `SSCAN` until `count` items (×`per_item` values) or the end, within a budget.
async fn scan_collection<C: ConnectionLike + Send>(
    c: &mut C,
    command: &str,
    key: &[u8],
    cursor: &Option<String>,
    count: u32,
    pattern: &Option<String>,
    per_item: usize,
) -> DbResult<(String, Vec<Vec<u8>>)> {
    let want = count.clamp(1, 10_000) as usize * per_item;
    let mut cursor = scan_cursor(cursor.as_deref())?.to_owned();
    let pattern = pattern.as_deref().filter(|p| !p.is_empty());
    let mut out = Vec::new();
    let started = Instant::now();
    loop {
        let mut cmd = redis::cmd(command);
        cmd.arg(key).arg(&cursor);
        if let Some(p) = pattern {
            cmd.arg("MATCH").arg(p);
        }
        cmd.arg("COUNT").arg(count.max(10));
        let (next, batch): (String, Vec<Vec<u8>>) = timed(cmd.query_async(c)).await?;
        out.extend(batch);
        cursor = next;
        if cursor == "0" || out.len() >= want || started.elapsed() > SCAN_BUDGET {
            return Ok((cursor, out));
        }
    }
}

pub(crate) fn parse_stream(raw: Value) -> Vec<StreamEntry> {
    let Value::Array(items) = raw else {
        return Vec::new();
    };
    items
        .into_iter()
        .filter_map(|entry| {
            let Value::Array(mut parts) = entry else {
                return None;
            };
            if parts.len() != 2 {
                return None;
            }
            let fields = parts.pop()?;
            let id = match parts.pop()? {
                Value::BulkString(b) => String::from_utf8_lossy(&b).into_owned(),
                Value::SimpleString(s) => s,
                _ => return None,
            };
            let mut out = Vec::new();
            if let Value::Array(flat) = fields {
                let mut it = flat.into_iter();
                while let (Some(f), Some(v)) = (it.next(), it.next()) {
                    out.push(FieldValue {
                        field: value_bytes(f),
                        value: value_bytes(v),
                    });
                }
            }
            Some(StreamEntry { id, fields: out })
        })
        .collect()
}

fn value_bytes(v: Value) -> KvBytes {
    match v {
        Value::BulkString(b) => KvBytes::from_vec(b),
        Value::SimpleString(s) => KvBytes::Text(s),
        Value::Int(i) => KvBytes::Text(i.to_string()),
        other => KvBytes::Text(format!("{other:?}")),
    }
}

fn server_version(info: &str) -> String {
    let field = |name: &str| {
        info.lines()
            .find_map(|l| l.strip_prefix(name).and_then(|r| r.strip_prefix(':')))
            .map(|v| v.trim().to_owned())
    };
    if let Some(v) = field("valkey_version") {
        return format!("Valkey {v}");
    }
    match field("redis_version") {
        Some(v) => format!("Redis {v}"),
        None => "Redis".into(),
    }
}

/// `INFO keyspace` → every database `0..count` with its key count (0 when not listed).
pub fn parse_keyspace(info: &str, count: u32) -> Vec<KvDatabase> {
    let mut dbs: Vec<KvDatabase> = (0..count)
        .map(|index| KvDatabase {
            index,
            keys: 0,
            expires: 0,
        })
        .collect();
    for line in info.lines() {
        let Some((name, rest)) = line.trim().split_once(':') else {
            continue;
        };
        let Some(index) = name.strip_prefix("db").and_then(|n| n.parse::<u32>().ok()) else {
            continue;
        };
        let mut keys = 0;
        let mut expires = 0;
        for part in rest.split(',') {
            match part.split_once('=') {
                Some(("keys", v)) => keys = v.parse().unwrap_or(0),
                Some(("expires", v)) => expires = v.parse().unwrap_or(0),
                _ => {}
            }
        }
        match dbs.iter_mut().find(|d| d.index == index) {
            Some(d) => {
                d.keys = keys;
                d.expires = expires;
            }
            None => dbs.push(KvDatabase {
                index,
                keys,
                expires,
            }),
        }
    }
    dbs.sort_by_key(|d| d.index);
    dbs
}

/// Splits a console line like `redis-cli`: whitespace separates arguments; "double
/// quotes" understand `\n \r \t \b \a \\ \" \xHH`; 'single quotes' only `\'`.
pub fn split_args(line: &str) -> Result<Vec<Vec<u8>>, String> {
    let bytes = line.as_bytes();
    let mut args = Vec::new();
    let mut i = 0;
    let n = bytes.len();
    loop {
        while i < n && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= n {
            return Ok(args);
        }
        let mut cur = Vec::new();
        let mut in_double = false;
        let mut in_single = false;
        loop {
            if in_double {
                if i >= n {
                    return Err(trs!(DRIVERS_UNCLOSED_DOUBLE_QUOTE).into());
                }
                let c = bytes[i];
                if c == b'\\'
                    && i + 3 < n
                    && bytes[i + 1] == b'x'
                    && is_hex(bytes[i + 2])
                    && is_hex(bytes[i + 3])
                {
                    cur.push(hex_val(bytes[i + 2]) * 16 + hex_val(bytes[i + 3]));
                    i += 4;
                    continue;
                }
                if c == b'\\' && i + 1 < n {
                    cur.push(match bytes[i + 1] {
                        b'n' => b'\n',
                        b'r' => b'\r',
                        b't' => b'\t',
                        b'b' => 8,
                        b'a' => 7,
                        other => other,
                    });
                    i += 2;
                    continue;
                }
                if c == b'"' {
                    if i + 1 < n && !bytes[i + 1].is_ascii_whitespace() {
                        return Err(trs!(DRIVERS_CLOSING_QUOTE_MUST_FOLLOWED_SPACE).into());
                    }
                    i += 1;
                    break;
                }
                cur.push(c);
                i += 1;
            } else if in_single {
                if i >= n {
                    return Err(trs!(DRIVERS_UNCLOSED_SINGLE_QUOTE).into());
                }
                let c = bytes[i];
                if c == b'\\' && i + 1 < n && bytes[i + 1] == b'\'' {
                    cur.push(b'\'');
                    i += 2;
                    continue;
                }
                if c == b'\'' {
                    if i + 1 < n && !bytes[i + 1].is_ascii_whitespace() {
                        return Err(trs!(DRIVERS_CLOSING_QUOTE_MUST_FOLLOWED_SPACE).into());
                    }
                    i += 1;
                    break;
                }
                cur.push(c);
                i += 1;
            } else {
                if i >= n {
                    break;
                }
                match bytes[i] {
                    b' ' | b'\n' | b'\r' | b'\t' => break,
                    b'"' if cur.is_empty() => in_double = true,
                    b'\'' if cur.is_empty() => in_single = true,
                    c => cur.push(c),
                }
                i += 1;
            }
        }
        args.push(cur);
    }
}

fn is_hex(c: u8) -> bool {
    c.is_ascii_hexdigit()
}

fn hex_val(c: u8) -> u8 {
    match c {
        b'0'..=b'9' => c - b'0',
        b'a'..=b'f' => c - b'a' + 10,
        _ => c - b'A' + 10,
    }
}

/// Commands whose first argument is a subcommand.
const CONTAINERS: &[&str] = &[
    "ACL", "CLIENT", "CLUSTER", "COMMAND", "CONFIG", "FUNCTION", "LATENCY", "MEMORY", "MODULE",
    "OBJECT", "SCRIPT", "SLOWLOG", "XINFO", "XGROUP", "PUBSUB",
];

/// Read-only without asking the server (common in the console; also correct on servers
/// whose `COMMAND INFO` is restricted).
const READ_ONLY_HINTS: &[&str] = &[
    "GET",
    "MGET",
    "EXISTS",
    "TYPE",
    "TTL",
    "PTTL",
    "STRLEN",
    "GETRANGE",
    "HGET",
    "HMGET",
    "HLEN",
    "HKEYS",
    "HVALS",
    "HGETALL",
    "HEXISTS",
    "HSCAN",
    "LRANGE",
    "LLEN",
    "LINDEX",
    "SCARD",
    "SMEMBERS",
    "SISMEMBER",
    "SSCAN",
    "ZRANGE",
    "ZCARD",
    "ZSCORE",
    "ZRANK",
    "ZSCAN",
    "XRANGE",
    "XREVRANGE",
    "XLEN",
    "SCAN",
    "DBSIZE",
    "INFO",
    "PING",
    "ECHO",
    "TIME",
    "SELECT",
    "KEYS",
    "OBJECT ENCODING",
    "MEMORY USAGE",
    "CONFIG GET",
    "CLIENT LIST",
    "SLOWLOG GET",
    "COMMAND",
    "COMMAND INFO",
    "COMMAND COUNT",
    "COMMAND DOCS",
    "XINFO STREAM",
];

/// Commands that drop data in bulk, and why (the confirmation shows it): FLUSHDB / FLUSHALL,
/// and DEL / UNLINK of more than one key.
fn danger_reason(name: &str, args: usize) -> Option<String> {
    match name {
        "FLUSHDB" => Some(trs!(DRIVERS_DELETES_EVERY_KEY_CURRENT_DATABASE).into()),
        "FLUSHALL" => Some(trs!(DRIVERS_DELETES_EVERY_KEY_ALL_DATABASES).into()),
        "DEL" | "UNLINK" if args > 1 => Some(tr!(DRIVERS_DELETES_ARGS_KEYS_ONCE, args)),
        _ => None,
    }
}

fn is_dangerous(name: &str, sub: Option<&str>) -> bool {
    match name {
        "FLUSHALL" | "FLUSHDB" | "KEYS" | "SHUTDOWN" | "DEBUG" | "SWAPDB" | "MIGRATE"
        | "REPLICAOF" | "SLAVEOF" | "SAVE" | "FAILOVER" => true,
        "CONFIG" => matches!(sub, Some("SET" | "RESETSTAT" | "REWRITE")),
        "SCRIPT" | "FUNCTION" => matches!(sub, Some("FLUSH" | "DELETE" | "RESTORE" | "KILL")),
        "CLIENT" => matches!(sub, Some("KILL" | "PAUSE" | "NO-EVICT")),
        "CLUSTER" => matches!(sub, Some("RESET" | "FAILOVER" | "FORGET" | "FLUSHSLOTS")),
        "MODULE" => matches!(sub, Some("LOAD" | "LOADEX" | "UNLOAD")),
        "ACL" => matches!(sub, Some("DELUSER" | "SETUSER" | "LOAD")),
        _ => false,
    }
}

/// Commands that take over the connection and would never return to the console.
pub(crate) fn refused(name: &str) -> Option<&'static str> {
    match name {
        "SUBSCRIBE" | "PSUBSCRIBE" | "SSUBSCRIBE" | "MONITOR" | "SYNC" | "PSYNC" => {
            Some(trs!(DRIVERS_CONSOLE_DOESNT_SUPPORT_SUBSCRIBE_MONITOR))
        }
        "QUIT" | "RESET" | "HELLO" | "AUTH" => {
            Some(trs!(DRIVERS_CONSOLE_DOESNT_SUPPORT_COMMANDS_CHANGE))
        }
        "MULTI" | "EXEC" | "DISCARD" | "WATCH" | "UNWATCH" => {
            Some(trs!(DRIVERS_CONSOLE_RUNS_ONE_COMMAND_TIME))
        }
        _ => None,
    }
}

/// A command's name, its first argument, and the name with it when that is a subcommand
/// (`CONFIG GET`).
fn command_name(argv: &[Vec<u8>]) -> (String, Option<String>, String) {
    let upper = |s: &Vec<u8>| String::from_utf8_lossy(s).to_ascii_uppercase();
    let name = argv.first().map(upper).unwrap_or_default();
    let sub = argv.get(1).map(upper);
    let full = match &sub {
        Some(s) if CONTAINERS.contains(&name.as_str()) => format!("{name} {s}"),
        _ => name.clone(),
    };
    (name, sub, full)
}

/// Refuses a command whose name, or subcommand's, has a `\x00` or another control character in it.
/// Redis compares names up to the first `\x00` only: `"CONFIG\x00…" SET` may be `CONFIG SET` to the
/// server, while nothing here takes it for a dangerous command and asks first.
fn hidden_in_name(argv: &[Vec<u8>]) -> DbResult<()> {
    let (name, _, _) = command_name(argv);
    let names = if CONTAINERS.contains(&name.as_str()) { 2 } else { 1 };
    match argv.iter().take(names).any(|a| a.iter().any(u8::is_ascii_control)) {
        true => Err(DbError::query(trs!(DRIVERS_COMMAND_NAME_HAS_HIDDEN_CHARACTER)).with_hint(trs!(DRIVERS_COMMAND_NAME_HAS_HIDDEN_CHARACTER_HINT))),
        false => Ok(()),
    }
}

/// `COMMAND INFO` for a command; `COMMAND INFO config|set` describes a subcommand (Redis 7+).
fn command_info(name: &str, sub: Option<&str>) -> Cmd {
    let name = name.to_ascii_lowercase();
    let mut cmd = redis::cmd("COMMAND");
    cmd.arg("INFO").arg(&name);
    if let Some(s) = sub {
        cmd.arg(format!("{name}|{}", s.to_ascii_lowercase()));
    }
    cmd
}

/// The entry in the reply to [`command_info`], the subcommand's when the server knows it.
fn described(reply: &Value) -> Option<&Value> {
    let Value::Array(infos) = reply else {
        return None;
    };
    infos.iter().rfind(|v| !matches!(v, Value::Nil))
}

/// `COMMAND INFO` entry: `[name, arity, flags, …, acl categories, …]`.
fn info_has(info: &Value, idx: usize, words: &[&str]) -> bool {
    let Value::Array(parts) = info else {
        return false;
    };
    match parts.get(idx) {
        Some(Value::Array(flags)) => flags.iter().any(|f| {
            let s = match f {
                Value::SimpleString(s) => s.clone(),
                Value::BulkString(b) => String::from_utf8_lossy(b).into_owned(),
                _ => String::new(),
            };
            words.iter().any(|w| s.eq_ignore_ascii_case(w))
        }),
        _ => false,
    }
}

fn command_writes(info: &Value) -> bool {
    // Scripts and functions can write whatever they like (`@scripting`, no "write" flag).
    !matches!(info, Value::Array(_))
        || info_has(info, 2, &["write", "may_replicate", "may-replicate"])
        || info_has(info, 6, &["@write", "@scripting"])
}

/// The server says it reads only: it may be sent again.
fn command_reads(info: &Value) -> bool {
    info_has(info, 2, &["readonly"]) && !command_writes(info)
}

pub(crate) fn to_resp(v: Value, budget: &mut usize) -> Resp {
    *budget = budget.saturating_sub(1);
    let list = |items: Vec<Value>, budget: &mut usize| {
        let total = items.len();
        let mut out = Vec::new();
        for item in items {
            if *budget == 0 {
                break;
            }
            out.push(to_resp(item, budget));
        }
        let omitted = total - out.len();
        (out, omitted)
    };
    match v {
        Value::Nil => Resp::Nil,
        Value::Int(i) => Resp::Int { v: i.to_string() },
        Value::BulkString(b) => Resp::Str {
            v: KvBytes::from_vec(b),
        },
        Value::SimpleString(s) => Resp::Status { v: s },
        Value::Okay => Resp::Status { v: "OK".into() },
        Value::Array(items) => {
            let (items, omitted) = list(items, budget);
            Resp::Array { items, omitted }
        }
        Value::Set(items) => {
            let (items, omitted) = list(items, budget);
            Resp::Set { items, omitted }
        }
        Value::Map(pairs) => {
            let total = pairs.len();
            let mut entries = Vec::new();
            for (k, v) in pairs {
                if *budget == 0 {
                    break;
                }
                entries.push((to_resp(k, budget), to_resp(v, budget)));
            }
            Resp::Map {
                omitted: total - entries.len(),
                entries,
            }
        }
        Value::Attribute { data, .. } => to_resp(*data, budget),
        Value::Double(d) => Resp::Double { v: d.to_string() },
        Value::Boolean(b) => Resp::Bool { v: b },
        Value::VerbatimString { text, .. } => Resp::Str {
            v: KvBytes::Text(text),
        },
        Value::BigNumber(n) => Resp::Int {
            v: String::from_utf8_lossy(&n).into_owned(),
        },
        Value::Push { data, .. } => {
            let (items, omitted) = list(data, budget);
            Resp::Array { items, omitted }
        }
        Value::ServerError(e) => Resp::Error {
            v: match e.details() {
                Some(d) => format!("{} {d}", e.code()),
                None => e.code().to_owned(),
            },
        },
        #[allow(unreachable_patterns)]
        other => Resp::Status {
            v: format!("{other:?}"),
        },
    }
}

/// With TLS 1.3 a rejected client certificate only shows up at the first read, i.e. as an
/// I/O error of the driver: say what it is.
pub(crate) fn redis_tls_err(
    e: redis::RedisError,
    host: &str,
    settings: tls::TlsSettings<'_>,
) -> Result<DbError, redis::RedisError> {
    match tls::explain(&e, host, settings) {
        Some(err) => Ok(err),
        None => Err(e),
    }
}

pub(crate) fn map_err(e: redis::RedisError) -> DbError {
    if e.is_io_error() || e.is_connection_dropped() || e.is_connection_refusal() || e.is_timeout() {
        return DbError::connection(e.to_string());
    }
    let code = e.code().map(str::to_owned);
    let message = e
        .detail()
        .map(str::to_owned)
        .unwrap_or_else(|| e.to_string());
    let kind = match code.as_deref() {
        Some("NOAUTH" | "WRONGPASS" | "NOPERM") => ErrorKind::Connection,
        _ => ErrorKind::Query,
    };
    let mut err = DbError::new(kind, message);
    err.code = code;
    if err.code.as_deref() == Some("NOPERM") {
        err.kind = ErrorKind::Query;
        err.hint = Some(trs!(DRIVERS_CURRENT_USER_HAS_NO_PERMISSION).into());
    }
    err
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A sentinel reconnect in the middle of a batch of keys (a restore, an import, test data):
    /// part of the batch may have been done, so it doesn't say the operation may not have run
    /// (what may have become of the batch is said after it); other writes as before.
    #[test]
    fn a_reconnect_in_a_batch_doesnt_say_the_operation_may_not_have_run() {
        use crate::i18n::{with_lang, Lang};
        let to = || Some("10.0.0.2:6379".to_owned());
        with_lang(Lang::Zh, || {
            assert_eq!(reconnected(None, false), "连接断开过，已重新连接到主节点。这次操作可能没有执行，请确认后重试");
            assert_eq!(reconnected(None, true), "连接断开过，已重新连接到主节点。");
            assert_eq!(reconnected(to(), true), "主从切换：已重新连接到新的主节点 10.0.0.2:6379。");
        });
        with_lang(Lang::En, || {
            assert_eq!(reconnected(to(), false), "Failover: reconnected to the new primary 10.0.0.2:6379. This operation may not have run; check and retry");
            assert_eq!(reconnected(None, true), "The connection dropped and was reconnected to the primary.");
            assert_eq!(reconnected(to(), true), "Failover: reconnected to the new primary 10.0.0.2:6379.");
        });
    }

    #[test]
    fn key_names_as_shown() {
        assert_eq!(key_name(b"user:1"), "user:1");
        assert_eq!(key_name(&[0xff, 0x00, b'a']), "0xff0061");
        let long = "k".repeat(300);
        let shown = key_name(long.as_bytes());
        assert_eq!(shown.chars().count(), 101);
        assert!(shown.ends_with('…'));
        assert_eq!(key_name("键".repeat(100).as_bytes()), "键".repeat(100));
    }

    fn strs(args: &[Vec<u8>]) -> Vec<String> {
        args.iter()
            .map(|a| String::from_utf8_lossy(a).into_owned())
            .collect()
    }

    #[test]
    fn splits_like_redis_cli() {
        assert_eq!(strs(&split_args("SET  a   b").unwrap()), ["SET", "a", "b"]);
        assert_eq!(
            strs(&split_args(r#"set "hello world" 'it\'s'"#).unwrap()),
            ["set", "hello world", "it's"]
        );
        assert_eq!(
            split_args(r#"set k "\x00\xff\n""#).unwrap()[2],
            vec![0, 0xff, b'\n']
        );
        assert_eq!(strs(&split_args(r#"set k """#).unwrap()), ["set", "k", ""]);
        assert!(split_args(r#"set "a"#).is_err());
        assert!(split_args(r#"set "a"b"#).is_err());
        assert!(split_args("   ").unwrap().is_empty());
        // Quotes inside an unquoted argument are literal.
        assert_eq!(strs(&split_args(r#"get a"b"#).unwrap()), ["get", "a\"b"]);
    }

    #[test]
    fn keyspace_lists_every_database() {
        let info =
            "# Keyspace\r\ndb0:keys=12,expires=3,avg_ttl=100\r\ndb3:keys=1,expires=0,avg_ttl=0\r\n";
        let dbs = parse_keyspace(info, 16);
        assert_eq!(dbs.len(), 16);
        assert_eq!((dbs[0].keys, dbs[0].expires), (12, 3));
        assert_eq!(dbs[3].keys, 1);
        assert_eq!(dbs[1].keys, 0);
        // A database past the configured count still shows up.
        assert_eq!(
            parse_keyspace("db20:keys=2,expires=0", 16)
                .last()
                .unwrap()
                .index,
            20
        );
    }

    #[test]
    fn dangerous_commands() {
        assert!(danger_reason("FLUSHDB", 0).is_some());
        assert!(danger_reason("FLUSHALL", 1).is_some());
        assert!(danger_reason("DEL", 2).is_some());
        assert!(danger_reason("UNLINK", 3).is_some());
        assert!(danger_reason("DEL", 1).is_none());
        assert!(danger_reason("GET", 2).is_none());
        assert!(is_dangerous("FLUSHALL", None));
        assert!(is_dangerous("KEYS", Some("*")));
        assert!(is_dangerous("CONFIG", Some("SET")));
        assert!(!is_dangerous("CONFIG", Some("GET")));
        assert!(!is_dangerous("GET", None));
        assert!(refused("SUBSCRIBE").is_some());
        assert!(refused("GET").is_none());
    }

    #[test]
    fn db_names() {
        assert_eq!(parse_db("db3"), Some(3));
        assert_eq!(parse_db("7"), Some(7));
        assert_eq!(parse_db("x"), None);
        assert_eq!(db_name(12), "db12");
    }

    #[test]
    fn replies_are_capped() {
        let big = Value::Array((0..20).map(Value::Int).collect());
        let mut budget = 5;
        match to_resp(big, &mut budget) {
            Resp::Array { items, omitted } => {
                assert_eq!(items.len(), 4);
                assert_eq!(omitted, 16);
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn scores() {
        assert_eq!(parse_score(" 1.5 ").unwrap(), "1.5");
        assert_eq!(parse_score("-inf").unwrap(), "-inf");
        assert!(parse_score("abc").is_err());
        assert!(parse_score("NaN").is_err());
    }
}
