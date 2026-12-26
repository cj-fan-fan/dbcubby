//! Redis Cluster, without the `redis` crate's cluster feature (it would bring its own
//! connection handling, which can neither do the app's TLS nor reach nodes through the SSH
//! tunnel). What it takes is small:
//!
//! - **Slots**: CRC16 of the key (or of its `{hash tag}`) mod 16384 ([`key_slot`]); the owner of
//!   every slot from `CLUSTER SLOTS`, refreshed after a MOVED or a dead node.
//! - **Connections**: one multiplexed connection per node, opened when first needed, through
//!   the [`Connector`] (TLS, SSH channel to the address the node reports).
//! - **Routing**: [`SlotConn`] is a `ConnectionLike` bound to a slot, so the same value code as
//!   for one server runs unchanged. It sends to the slot's owner and follows `MOVED` (update
//!   the map, retry there), `ASK` (`ASKING` + the command on the target, same connection, one
//!   pipeline so nothing else gets in between), `TRYAGAIN` / `CLUSTERDOWN` (short wait).
//! - **Changes go out once** ([`Once`]): a read is sent again after its connection broke, a
//!   change never is, because the server may have done it. So its node is asked first whether it
//!   is still there, and connected to again if not.
//! - **SCAN**: every master scanned concurrently; the cursor carries each node's own cursor.
//! - **Console**: keys found with `COMMAND GETKEYS`; keys in different slots are refused with
//!   a readable explanation instead of the server's `CROSSSLOT`; `DBSIZE` / `KEYS` / `FLUSHDB`
//!   go to every master; `@host:port COMMAND` runs on one node.
//! - **Only the cluster's own nodes**: connecting to a node means logging in there with the
//!   connection's password, so an address from anywhere but the cluster itself (the console's
//!   `@host:port`, a MOVED / ASK reply, which a script can write too) is connected to only when
//!   the cluster names it as one of its nodes ([`Cluster::member`]).

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::{Duration, Instant};

use redis::aio::{ConnectionLike, MultiplexedConnection};
use redis::{Cmd, Pipeline, RedisFuture, ServerError, ServerErrorKind, Value};

use super::dump::{self, DumpMode, KeyRecord, Outcome, Restored};
use super::node::{join_addr, split_addr, Connector};
use super::{
    build_cmd, command_info, command_name, command_reads, described, display, error_reply,
    hidden_in_name, key_types, map_err, op_key, parse_keyspace, refused, scan_cursor, scan_node,
    server_version, stopped, timed, to_resp, write_on, Allow, Checked, RedisConnection, RedisNode, CANCELLED, MAX_REPLY_VALUES,
    READ_ONLY_HINTS,
};
use crate::drivers::keyvalue::{
    CommandReply, KeyPage, KvBytes, KvDatabase, Resp, ScannedKey, WriteOp,
};
use crate::error::{DbError, DbResult, ErrorKind};

pub const SLOTS: usize = 16384;

/// Redirects followed for one request before giving up.
const MAX_REDIRECTS: usize = 6;

/// Node list: how long to wait for each node's `INFO`.
const NODE_INFO_TIMEOUT: Duration = Duration::from_secs(3);

/// Within one change, how long a node's last answer counts as a sign that it is there. A long
/// change (many keys, a big flush) goes on to other nodes in between, and a connection that was
/// fine a while ago may have been closed or got stuck since.
const ANSWERED_LATELY: Duration = Duration::from_secs(1);

// ---------------------------------------------------------------------------------------
// Slots
// ---------------------------------------------------------------------------------------

/// CRC16-CCITT (XMODEM), as Redis Cluster uses it.
fn crc16(data: &[u8]) -> u16 {
    let mut crc: u16 = 0;
    for &b in data {
        crc ^= (b as u16) << 8;
        for _ in 0..8 {
            crc = if crc & 0x8000 != 0 {
                (crc << 1) ^ 0x1021
            } else {
                crc << 1
            };
        }
    }
    crc
}

/// The hash slot of a key: only the part inside the first `{…}` counts when it is not empty.
pub fn key_slot(key: &[u8]) -> u16 {
    let hashed = match key.iter().position(|&b| b == b'{') {
        Some(open) => match key[open + 1..].iter().position(|&b| b == b'}') {
            Some(len) if len > 0 => &key[open + 1..open + 1 + len],
            _ => key,
        },
        None => key,
    };
    crc16(hashed) % SLOTS as u16
}

/// One master and the slots it serves.
#[derive(Debug, Clone)]
struct Master {
    addr: String,
    ranges: Vec<(u16, u16)>,
    replicas: Vec<String>,
}

/// The slot map.
#[derive(Debug, Clone)]
struct Topology {
    masters: Vec<Master>,
    /// Index into `masters` for every slot; `u16::MAX` = not served.
    owner: Vec<u16>,
    generation: u64,
    /// Every node in the map, masters and replicas, under [`node_key`] of each address it goes
    /// by (the one the cluster routes with, and the `hostname` / `ip` Redis 7 adds), with the
    /// address the cluster routes with.
    members: HashMap<String, String>,
}

const NO_OWNER: u16 = u16::MAX;

impl Topology {
    fn empty() -> Self {
        Self {
            masters: Vec::new(),
            owner: vec![NO_OWNER; SLOTS],
            generation: 0,
            members: HashMap::new(),
        }
    }

    /// `addr`, and the other addresses it goes by, as a node of the map.
    fn add_member(&mut self, addr: &str, aliases: impl IntoIterator<Item = String>) {
        for name in std::iter::once(addr.to_owned()).chain(aliases) {
            if let Some(key) = node_key(&name) {
                self.members.entry(key).or_insert_with(|| addr.to_owned());
            }
        }
    }

    fn owner(&self, slot: u16) -> Option<&Master> {
        self.masters.get(*self.owner.get(slot as usize)? as usize)
    }

    fn master_index(&mut self, addr: &str) -> u16 {
        if let Some(i) = self.masters.iter().position(|m| m.addr == addr) {
            return i as u16;
        }
        self.masters.push(Master {
            addr: addr.to_owned(),
            ranges: Vec::new(),
            replicas: Vec::new(),
        });
        (self.masters.len() - 1) as u16
    }
}

fn text(v: &Value) -> Option<String> {
    match v {
        Value::BulkString(b) => Some(String::from_utf8_lossy(b).into_owned()),
        Value::SimpleString(s) => Some(s.clone()),
        Value::Int(i) => Some(i.to_string()),
        _ => None,
    }
}

fn int(v: &Value) -> Option<i64> {
    match v {
        Value::Int(i) => Some(*i),
        other => text(other)?.parse().ok(),
    }
}

/// How one node's address is compared: the host in lower case, an IP in its usual form
/// (`[0:0::1]:7001` is `[::1]:7001`), so that one node written two ways is still one. A name and
/// an IP are never taken for each other: looking the name up could lead anywhere.
fn node_key(addr: &str) -> Option<String> {
    let (host, port) = split_addr(addr)?;
    let host = match host.parse::<std::net::IpAddr>() {
        Ok(ip) => ip.to_string(),
        Err(_) => host.to_ascii_lowercase(),
    };
    (!host.is_empty()).then(|| join_addr(&host, port))
}

/// `CLUSTER SLOTS` → topology. `asked_host`: the node's host, for entries with an empty or
/// `?` address (a node that does not know its own address).
fn parse_slots(v: &Value, asked_host: &str) -> DbResult<Topology> {
    let Value::Array(ranges) = v else {
        return Err(DbError::query(trs!(
            DRIVERS_CANT_UNDERSTAND_CLUSTER_SLOTS_REPLY
        )));
    };
    let node_addr = |n: &Value| -> Option<String> {
        let Value::Array(parts) = n else { return None };
        let host = text(parts.first()?)?;
        let port = int(parts.get(1)?)? as u16;
        let host = if host.is_empty() || host == "?" {
            asked_host.to_owned()
        } else {
            host
        };
        Some(join_addr(&host, port))
    };
    // Redis 7: after the id, what else the node goes by (`hostname`, or `ip` when the hostname is
    // what the cluster routes with), a map in RESP3 and pairs in an array in RESP2.
    let aliases = |n: &Value| -> Vec<String> {
        let Value::Array(parts) = n else { return Vec::new() };
        let Some(port) = parts.get(1).and_then(int) else { return Vec::new() };
        let pairs: Vec<(String, String)> = match parts.get(3) {
            Some(Value::Array(kv)) => kv.chunks(2).filter_map(|p| Some((text(p.first()?)?, text(p.get(1)?)?))).collect(),
            Some(Value::Map(kv)) => kv.iter().filter_map(|(k, v)| Some((text(k)?, text(v)?))).collect(),
            _ => Vec::new(),
        };
        pairs
            .into_iter()
            .filter(|(k, v)| matches!(k.as_str(), "hostname" | "ip") && !v.is_empty() && v != "?")
            .map(|(_, v)| join_addr(&v, port as u16))
            .collect()
    };
    let mut t = Topology::empty();
    // Masters in slot order, so lists and scans are stable.
    let mut sorted: Vec<&Value> = ranges.iter().collect();
    sorted.sort_by_key(|r| match r {
        Value::Array(p) => p.first().and_then(int).unwrap_or(0),
        _ => 0,
    });
    for r in sorted {
        let Value::Array(parts) = r else { continue };
        let (Some(start), Some(end)) = (parts.first().and_then(int), parts.get(1).and_then(int))
        else {
            continue;
        };
        let Some(master) = parts.get(2).and_then(node_addr) else {
            continue;
        };
        let i = t.master_index(&master);
        t.add_member(&master, parts.get(2).map(aliases).unwrap_or_default());
        for n in parts.iter().skip(3) {
            if let Some(rep) = node_addr(n) {
                t.add_member(&rep, aliases(n));
            }
        }
        let m = &mut t.masters[i as usize];
        m.ranges.push((start as u16, end as u16));
        for rep in parts.iter().skip(3).filter_map(node_addr) {
            if !m.replicas.contains(&rep) {
                m.replicas.push(rep);
            }
        }
        let (lo, hi) = (start.max(0) as usize, (end as usize).min(SLOTS - 1));
        if lo <= hi {
            t.owner[lo..=hi].fill(i);
        }
    }
    if t.masters.is_empty() {
        return Err(DbError::query(trs!(DRIVERS_NO_SLOTS_ASSIGNED_CLUSTER_YET)));
    }
    Ok(t)
}

/// Code of the error of a node that took a connection and didn't answer about the cluster in time:
/// a new connection wouldn't get an answer either, so the next node is asked.
const NO_ANSWER: &str = "NODE_NO_ANSWER";

/// Node `addr` didn't answer about the cluster within `limit`.
fn no_answer_about_cluster(addr: &str, limit: Duration) -> DbError {
    DbError::connection(tr!(DRIVERS_NODE_DIDNT_ANSWER_NODE_TABLE, addr, timeout = limit.as_secs())).with_code(NO_ANSWER)
}

/// Asks `addr` about the cluster (`CLUSTER SLOTS`, `CLUSTER NODES`) within the connection's time
/// limit `limit`, not the 30 s of a request: there are other nodes to ask.
async fn about_cluster<T>(limit: Duration, addr: &str, ask: impl std::future::Future<Output = redis::RedisResult<T>>) -> DbResult<T> {
    match tokio::time::timeout(limit, ask).await {
        Ok(r) => r.map_err(map_err),
        Err(_) => Err(no_answer_about_cluster(addr, limit)),
    }
}

/// The slot map, from node `addr` (whose host is `asked_host`), within `limit`.
async fn fetch_slots<C: ConnectionLike + Send>(conn: &mut C, asked_host: &str, addr: &str, limit: Duration) -> DbResult<Topology> {
    match about_cluster(limit, addr, redis::cmd("CLUSTER").arg("SLOTS").query_async::<Value>(conn)).await {
        Ok(v) => parse_slots(&v, asked_host),
        Err(e) if e.message.contains("cluster support disabled") => Err(DbError::connection(trs!(
            DRIVERS_REDIS_DOESNT_HAVE_CLUSTER_MODE
        ))
        .with_hint(trs!(DRIVERS_CHANGE_CONNECTIONS_MODE_STANDALONE_ENTER))
        .with_code("NOT_CLUSTER")),
        Err(e) => Err(e),
    }
}

/// `CLUSTER NODES` text → the nodes it names, under [`node_key`] of each address they go by, with
/// the address to connect to. Not the ones in `handshake` (somebody said `CLUSTER MEET` to an
/// address, and it hasn't answered as a node yet) or without an address.
fn listed_nodes(text: &str, asked_host: &str) -> Vec<(String, Vec<String>)> {
    let mut out = Vec::new();
    for line in text.lines() {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() < 8 || parts[2].split(',').any(|f| f == "handshake" || f == "noaddr") {
            continue;
        }
        // ip:port@cport[,hostname[,more=…]]
        let mut endpoint = parts[1].split(',');
        let addr = endpoint.next().unwrap_or("").split('@').next().unwrap_or("");
        let Some((host, port)) = split_addr(addr) else { continue };
        let host = if host.is_empty() || host == "?" { asked_host.to_owned() } else { host };
        let aliases = endpoint
            .next()
            .filter(|h| !h.is_empty() && !h.contains('='))
            .map(|h| join_addr(h, port))
            .into_iter()
            .collect();
        out.push((join_addr(&host, port), aliases));
    }
    out
}

/// The address in a MOVED / ASK reply (`"3999 127.0.0.1:6381"`); an empty host means "the
/// node you asked".
fn redirect_addr(details: Option<&str>, asked: &str) -> Option<String> {
    let addr = details?.split_whitespace().nth(1)?;
    let (host, port) = addr.rsplit_once(':')?;
    let port: u16 = port.parse().ok()?;
    let host = if host.is_empty() {
        split_addr(asked)?.0
    } else {
        host.trim_start_matches('[')
            .trim_end_matches(']')
            .to_owned()
    };
    Some(join_addr(&host, port))
}

fn io_error(e: DbError) -> redis::RedisError {
    let text = match &e.detail {
        Some(d) => tr!(DRIVERS_MESSAGE_D, message = e.message, d),
        None => e.message,
    };
    redis::RedisError::from(std::io::Error::new(
        std::io::ErrorKind::ConnectionRefused,
        text,
    ))
}

fn is_connection_error(e: &redis::RedisError) -> bool {
    e.is_io_error() || e.is_connection_dropped() || e.is_connection_refusal()
}

/// Whether the cluster itself said it: then nothing of the command was done, and it goes to the
/// node named, or again after a moment. A script can end with an error of its own by the same
/// name, after it changed something.
fn from_cluster(e: &ServerError, slot: u16) -> bool {
    let text = e.details().unwrap_or_default();
    match e.kind() {
        Some(ServerErrorKind::Moved | ServerErrorKind::Ask) => {
            text.split_whitespace().next() == Some(slot.to_string().as_str())
        }
        // The second: Redis 8.4 and later, just after a slot went to another node.
        Some(ServerErrorKind::TryAgain) => {
            text.starts_with("Multiple keys") || text.starts_with("Slot is being trimmed")
        }
        Some(ServerErrorKind::ClusterDown) => {
            text.starts_with("Hash slot not served") || text.starts_with("The cluster is down")
        }
        _ => false,
    }
}

/// One change of the owner's (a console command, an approved one, an edit in the grid) on its
/// way: what became of it, and what stops it.
#[derive(Default)]
struct Once {
    /// [`Cluster::halted`].
    halted: Arc<AtomicBool>,
    /// [`Cluster::lost`].
    lost: Arc<AtomicU64>,
    /// It went to a server that didn't refuse it as a whole: it may be done.
    out: AtomicBool,
    /// The nodes that answered since, when they last did, and [`Cluster::lost`] before they were
    /// asked.
    heard: Mutex<HashMap<String, (Instant, u64)>>,
}

impl Once {
    /// Right before it goes out: not any more when the owner stopped it meanwhile.
    fn send(&self) -> redis::RedisResult<()> {
        if self.halted.load(Ordering::SeqCst) {
            return Err(redis::make_extension_error(
                CANCELLED.to_owned(),
                Some(trs!(DRIVERS_STOPPED).to_owned()),
            ));
        }
        self.out.store(true, Ordering::SeqCst);
        Ok(())
    }

    /// The cluster refused what [`send`](Self::send) let out: as before it. It sent the change
    /// elsewhere or said to try again (slots moving, a node coming back): the nodes are asked
    /// again.
    fn refused(&self, before: bool) {
        self.out.store(before, Ordering::SeqCst);
        self.ask_again();
    }

    fn sent(&self) -> bool {
        self.out.load(Ordering::SeqCst)
    }

    /// [`Cluster::lost`] now, taken before a node is asked something: for
    /// [`answered`](Self::answered).
    fn lost(&self) -> u64 {
        self.lost.load(Ordering::SeqCst)
    }

    /// `addr` answered what it was asked when [`lost`](Self::lost) was `since`.
    fn answered(&self, addr: &str, since: u64) {
        let mut heard = self.heard.lock().unwrap_or_else(|e| e.into_inner());
        heard.insert(addr.to_owned(), (Instant::now(), since));
    }

    /// Whether `addr` answered in the last [`ANSWERED_LATELY`], on the connection there is now: no
    /// connection was given up since it was asked.
    fn heard(&self, addr: &str) -> bool {
        let heard = self.heard.lock().unwrap_or_else(|e| e.into_inner());
        heard.get(addr).is_some_and(|(at, since)| at.elapsed() < ANSWERED_LATELY && *since == self.lost())
    }

    fn ask_again(&self) {
        self.heard.lock().unwrap_or_else(|e| e.into_inner()).clear();
    }

    /// `e`, saying whether anything may have been done.
    fn told(&self, e: DbError) -> DbError {
        match self.sent() {
            true => e,
            false => e.not_done(),
        }
    }
}

// ---------------------------------------------------------------------------------------
// Cluster
// ---------------------------------------------------------------------------------------

pub struct Cluster {
    connector: Connector,
    seeds: Vec<(String, u16)>,
    /// The seeds, the way [`Topology::members`] keeps the nodes: the owner typed them in.
    seed_members: HashMap<String, String>,
    /// Nodes `CLUSTER NODES` named the last time it was read and the slot map doesn't have
    /// (masters without slots yet, their replicas), the way [`Topology::members`] keeps them.
    listed: RwLock<HashMap<String, String>>,
    topo: RwLock<Arc<Topology>>,
    conns: Mutex<HashMap<String, MultiplexedConnection>>,
    /// The connection's check ([`super::RedisConnection::restrict`]): every node's commands.
    allow: Arc<OnceLock<Allow>>,
    /// Nothing the owner has to be asked for goes out any more ([`RedisConnection`]'s `halt`).
    pub(super) halted: Arc<AtomicBool>,
    /// Connections given up so far ([`forget`](Self::forget)): a node may have a new one since it
    /// last answered.
    lost: Arc<AtomicU64>,
    refresh_lock: tokio::sync::Mutex<()>,
    /// MOVED / ASK replies followed (tests check that redirects happened).
    pub moved: AtomicU64,
    pub asked: AtomicU64,
}

impl Cluster {
    /// Asks the seeds in turn for the slot map; the first that answers wins.
    pub(crate) async fn connect(
        connector: Connector,
        seeds: Vec<(String, u16)>,
        allow: Arc<OnceLock<Allow>>,
    ) -> DbResult<Arc<Self>> {
        let mut last: Option<DbError> = None;
        for (host, port) in &seeds {
            let login = connector.data_login.clone();
            match connector.open(host, *port, &login, 0).await {
                Ok(mut conn) => match fetch_slots(&mut conn, host, &join_addr(host, *port), connector.timeout).await {
                    Ok(mut topo) => {
                        topo.generation = 1;
                        let mut seed_members = HashMap::new();
                        for (h, p) in &seeds {
                            let addr = join_addr(h, *p);
                            if let Some(key) = node_key(&addr) {
                                seed_members.entry(key).or_insert(addr);
                            }
                        }
                        let cluster = Arc::new(Self {
                            connector,
                            seeds: seeds.clone(),
                            seed_members,
                            listed: RwLock::default(),
                            topo: RwLock::new(Arc::new(topo)),
                            conns: Mutex::new(HashMap::new()),
                            allow: allow.clone(),
                            halted: Arc::default(),
                            lost: Arc::default(),
                            refresh_lock: tokio::sync::Mutex::new(()),
                            moved: AtomicU64::new(0),
                            asked: AtomicU64::new(0),
                        });
                        cluster.lock_conns().insert(join_addr(host, *port), conn);
                        return Ok(cluster);
                    }
                    Err(e) => last = Some(e),
                },
                Err(e) => last = Some(e),
            }
        }
        Err(last.unwrap_or_else(|| DbError::config(trs!(DRIVERS_ENTER_LEAST_ONE_CLUSTER_NODE))))
    }

    fn lock_conns(&self) -> std::sync::MutexGuard<'_, HashMap<String, MultiplexedConnection>> {
        self.conns.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn topology(&self) -> Arc<Topology> {
        self.topo.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Masters' addresses in slot order.
    pub fn masters(&self) -> Vec<String> {
        self.topology()
            .masters
            .iter()
            .filter(|m| !m.ranges.is_empty())
            .map(|m| m.addr.clone())
            .collect()
    }

    /// `host:port` of the master serving `slot`.
    pub fn owner_addr(&self, slot: u16) -> Option<String> {
        self.topology().owner(slot).map(|m| m.addr.clone())
    }

    /// A connection to `addr`, opened when first needed.
    pub(crate) async fn node(&self, addr: &str) -> DbResult<Checked<MultiplexedConnection>> {
        Ok(Checked::new(self.node_unchecked(addr).await?, &self.allow))
    }

    async fn node_unchecked(&self, addr: &str) -> DbResult<MultiplexedConnection> {
        if let Some(c) = self.lock_conns().get(addr) {
            return Ok(c.clone());
        }
        let (host, port) = split_addr(addr)
            .ok_or_else(|| DbError::query(tr!(DRIVERS_CANT_UNDERSTAND_NODE_ADDRESS_ADDR, addr)))?;
        // Logging in gives the node the connection's password. Whoever has an address from
        // outside asks `member` first; this is for all the others: a node that left the map in
        // the meantime is like one that is gone.
        if self.known(addr).is_none() {
            return Err(DbError::connection(tr!(DRIVERS_NOT_NODE_OF_CLUSTER_ADDR, addr)));
        }
        let login = self.connector.data_login.clone();
        let conn = self.connector.open(&host, port, &login, 0).await?;
        Ok(self
            .lock_conns()
            .entry(addr.to_owned())
            .or_insert(conn)
            .clone())
    }

    fn forget(&self, addr: &str) {
        self.lock_conns().remove(addr);
        // After it's gone: whoever counted before took the old connection.
        self.lost.fetch_add(1, Ordering::SeqCst);
    }

    /// The address of the cluster's node that `addr` names, written the way the cluster writes it;
    /// `None`: none, by what is known now (the slot map, the seeds, the last `CLUSTER NODES`).
    fn known(&self, addr: &str) -> Option<String> {
        let key = node_key(addr)?;
        if let Some(a) = self.topology().members.get(&key) {
            return Some(a.clone());
        }
        if let Some(a) = self.seed_members.get(&key) {
            return Some(a.clone());
        }
        self.listed.read().unwrap_or_else(|e| e.into_inner()).get(&key).cloned()
    }

    /// [`known`](Self::known) for an address from outside the cluster's own answers: the console's
    /// `@host:port`, a MOVED / ASK reply (a script can end with one of those too). Not known: the
    /// slot map is read again (a node that came meanwhile), then every node is asked for
    /// (`CLUSTER NODES`, from `asker` when given): a node without slots yet, which a slot is
    /// just being moved to, is in no slot map. `None` after that: not one of the cluster's nodes,
    /// and nothing was connected to `addr`.
    async fn member(&self, addr: &str, asker: Option<&str>) -> Option<String> {
        node_key(addr)?;
        if let Some(a) = self.known(addr) {
            return Some(a);
        }
        let _ = self.refresh().await;
        if let Some(a) = self.known(addr) {
            return Some(a);
        }
        let _ = self.read_listed(asker).await;
        self.known(addr)
    }

    /// Reads `CLUSTER NODES` from `asker`, or else the first master that answers.
    async fn read_listed(&self, asker: Option<&str>) -> DbResult<()> {
        let askers: Vec<String> = match asker {
            Some(a) => vec![a.to_owned()],
            None => self.masters(),
        };
        let mut last = None;
        for addr in askers {
            let limit = self.connector.timeout;
            let question = |mut c| {
                let addr = addr.clone();
                async move { about_cluster(limit, &addr, redis::cmd("CLUSTER").arg("NODES").query_async::<String>(&mut c)).await }
            };
            match self.ask_node(&addr, question).await {
                Ok(text) => {
                    self.note_listed(&text, &addr);
                    return Ok(());
                }
                Err(e) => last = Some(e),
            }
        }
        Err(last.unwrap_or_else(|| DbError::connection(trs!(DRIVERS_NO_NODE_AVAILABLE_CLUSTER))))
    }

    /// Keeps the nodes in `CLUSTER NODES` text from `from`, in place of the ones before.
    fn note_listed(&self, text: &str, from: &str) {
        let host = split_addr(from).map(|a| a.0).unwrap_or_default();
        let topo = self.topology();
        let mut listed = HashMap::new();
        for (addr, aliases) in listed_nodes(text, &host) {
            // A node the map has too keeps the map's address, so that it has one connection.
            let addr = node_key(&addr).and_then(|k| topo.members.get(&k).cloned()).unwrap_or(addr);
            for name in std::iter::once(addr.clone()).chain(aliases) {
                if let Some(key) = node_key(&name) {
                    listed.entry(key).or_insert_with(|| addr.clone());
                }
            }
        }
        *self.listed.write().unwrap_or_else(|e| e.into_inner()) = listed;
    }

    /// Where a MOVED / ASK from `at` sends a request to: a node of this cluster, or an error, and
    /// nothing was connected to `addr`.
    async fn redirect_to(&self, addr: &str, at: &str, reply: &ServerError) -> redis::RedisResult<String> {
        match self.member(addr, Some(at)).await {
            Some(a) => Ok(a),
            None => {
                let reply = format!("{} {}", reply.code(), reply.details().unwrap_or_default());
                Err(redis::RedisError::from((
                    redis::ErrorKind::Client,
                    trs!(DRIVERS_NOT_NODE_OF_CLUSTER),
                    tr!(DRIVERS_REDIRECT_NOT_NODE_OF_CLUSTER, addr, reply),
                )))
            }
        }
    }

    fn connected(&self, addr: &str) -> bool {
        self.lock_conns().contains_key(addr)
    }

    /// A connection to `addr` that is there and answers, for a change. The server may have closed
    /// the one from before while nobody used it (idle too long, a restart, the computer slept),
    /// and a node may take connections and not answer (stuck, or busy with something long): asked
    /// here, because once the change went out nobody could tell whether it arrived. A new
    /// connection is asked too: without a password nothing was asked on it.
    ///
    /// Not again within the same change while the node answered a moment ago ([`Once::heard`]): a
    /// bulk delete goes out as one `UNLINK` per slot. A console line is a change of its own, so
    /// each one asks: the connection may have been idle for hours since the line before.
    async fn awake(&self, addr: &str, once: &Once) -> DbResult<Checked<MultiplexedConnection>> {
        if once.heard(addr) {
            let conn = self.node(addr).await?;
            // Still: nobody gave up a connection meanwhile, so this is the one that answered.
            if once.heard(addr) {
                return Ok(conn);
            }
        }
        let mut since = once.lost();
        let old = self.connected(addr);
        let mut conn = self.node(addr).await?;
        if !self.answers(&mut conn).await {
            self.forget(addr);
            if !old {
                return Err(self.no_answer(addr));
            }
            since = once.lost();
            conn = self.node(addr).await?;
            if !self.answers(&mut conn).await {
                self.forget(addr);
                return Err(self.no_answer(addr));
            }
        }
        once.answered(addr, since);
        Ok(conn)
    }

    /// Whether the node answers a `PING` within the connection's time limit. An error is an answer
    /// too: an account that may not PING.
    async fn answers(&self, conn: &mut Checked<MultiplexedConnection>) -> bool {
        let ping = redis::cmd("PING");
        let answer = tokio::time::timeout(self.connector.timeout, ping.query_async::<Value>(conn)).await;
        matches!(&answer, Ok(r) if !r.as_ref().is_err_and(is_connection_error))
    }

    fn no_answer(&self, addr: &str) -> DbError {
        DbError::connection(tr!(DRIVERS_NODE_DIDNT_ANSWER, addr, timeout = self.connector.timeout.as_secs()))
    }

    /// Asks `addr` something, once more when the connection from before turns out to be closed (not
    /// when the node took it and didn't answer: stuck or busy, it wouldn't on a new one either).
    async fn ask_node<T, F>(&self, addr: &str, question: impl Fn(Checked<MultiplexedConnection>) -> F) -> DbResult<T>
    where
        F: std::future::Future<Output = DbResult<T>>,
    {
        loop {
            let old = self.connected(addr);
            let answer = async { question(self.node(addr).await?).await };
            match answer.await {
                Err(e) if e.kind == ErrorKind::Connection => {
                    self.forget(addr);
                    if !old || e.code.as_deref() == Some(NO_ANSWER) {
                        return Err(e);
                    }
                }
                r => return r,
            }
        }
    }

    /// Asks the masters in turn until one answers.
    pub(super) async fn ask(&self, cmd: &Cmd) -> DbResult<Value> {
        let mut last = None;
        for addr in self.masters() {
            let question = |mut c| async move { timed(cmd.query_async::<Value>(&mut c)).await };
            match self.ask_node(&addr, question).await {
                Err(e) if e.kind == ErrorKind::Connection => last = Some(e),
                r => return r,
            }
        }
        Err(last.unwrap_or_else(|| DbError::connection(trs!(DRIVERS_NO_PRIMARY_AVAILABLE_CLUSTER))))
    }

    /// Any open connection (the server status page uses one node).
    pub fn any_conn(&self) -> Option<MultiplexedConnection> {
        if self.allow.get().is_some() {
            return None;
        }
        let first = self.masters().into_iter().next();
        let conns = self.lock_conns();
        first
            .and_then(|a| conns.get(&a).cloned())
            .or_else(|| conns.values().next().cloned())
    }

    /// A connection to the first master.
    pub(crate) async fn any_master(&self) -> DbResult<Checked<MultiplexedConnection>> {
        let mut last = None;
        for addr in self.masters() {
            match self.node(&addr).await {
                Ok(c) => return Ok(c),
                Err(e) => last = Some(e),
            }
        }
        Err(last.unwrap_or_else(|| DbError::connection(trs!(DRIVERS_NO_PRIMARY_AVAILABLE_CLUSTER))))
    }

    /// Reads the slot map again (after MOVED, a dead node, CLUSTERDOWN). Concurrent callers
    /// wait for one refresh instead of each asking.
    pub async fn refresh(&self) -> DbResult<()> {
        let seen = self.topology().generation;
        let _guard = self.refresh_lock.lock().await;
        if self.topology().generation != seen {
            return Ok(());
        }
        let mut candidates = self.masters();
        for (h, p) in &self.seeds {
            let a = join_addr(h, *p);
            if !candidates.contains(&a) {
                candidates.push(a);
            }
        }
        let mut last = None;
        for addr in candidates {
            let host = split_addr(&addr).map(|a| a.0).unwrap_or_default();
            let limit = self.connector.timeout;
            let slots = self.ask_node(&addr, |mut c| {
                let (host, addr) = (host.clone(), addr.clone());
                async move { fetch_slots(&mut c, &host, &addr, limit).await }
            });
            match slots.await {
                Ok(mut t) => {
                    t.generation = seen + 1;
                    *self.topo.write().unwrap_or_else(|e| e.into_inner()) = Arc::new(t);
                    return Ok(());
                }
                Err(e) => last = Some(e),
            }
        }
        Err(last.unwrap_or_else(|| DbError::connection(trs!(DRIVERS_NO_NODE_AVAILABLE_CLUSTER))))
    }

    /// After MOVED: the slot is served by `addr` now; the full map is read again in the
    /// background (a MOVED usually means slots were moved in bulk).
    fn note_moved(self: &Arc<Self>, slot: u16, addr: &str) {
        {
            let mut guard = self.topo.write().unwrap_or_else(|e| e.into_inner());
            let mut t = (**guard).clone();
            let i = t.master_index(addr);
            t.add_member(addr, []);
            t.owner[slot as usize] = i;
            *guard = Arc::new(t);
        }
        let me = self.clone();
        crate::i18n::spawn(async move {
            let _ = me.refresh().await;
        });
    }

    fn owner_or_err(&self, slot: u16) -> redis::RedisResult<String> {
        self.owner_addr(slot).ok_or_else(|| {
            redis::RedisError::from((
                redis::ErrorKind::Server(ServerErrorKind::ClusterDown),
                trs!(DRIVERS_NO_NODE_SERVES_SLOT),
                tr!(DRIVERS_NO_NODE_SERVES_SLOT_SLOT, slot),
            ))
        })
    }

    /// A connection bound to `slot`, for reading: sends again after the connection broke.
    pub fn slot_conn(self: &Arc<Self>, slot: u16) -> SlotConn {
        SlotConn {
            cluster: self.clone(),
            slot,
            once: None,
        }
    }

    /// One change that may be about to go out.
    fn once(&self) -> Arc<Once> {
        Arc::new(Once { halted: self.halted.clone(), lost: self.lost.clone(), ..Default::default() })
    }

    /// A connection bound to `slot`, for a change: sends once.
    fn change_conn(self: &Arc<Self>, slot: u16) -> SlotConn {
        SlotConn { once: Some(self.once()), ..self.slot_conn(slot) }
    }

    /// The connection to `target` that a request goes out on next. `None`: it's a change, and
    /// `target` is gone; nothing was sent, so it may go to another node (not a second time:
    /// `again`).
    async fn to_send(
        &self,
        target: &str,
        once: Option<&Once>,
        again: bool,
    ) -> redis::RedisResult<Option<Checked<MultiplexedConnection>>> {
        let Some(once) = once else {
            return self.node(target).await.map(Some).map_err(io_error);
        };
        match self.awake(target, once).await {
            Ok(conn) => once.send().map(|()| Some(conn)),
            Err(e) if again => Err(io_error(e)),
            // On to whoever serves the slot now: the nodes are asked again.
            Err(_) => {
                once.ask_again();
                Ok(None)
            }
        }
    }

    /// Reads the map again after a node was lost, and says who serves `slot` now.
    async fn new_owner(&self, slot: u16) -> redis::RedisResult<String> {
        let _ = self.refresh().await;
        self.owner_or_err(slot)
    }

    async fn send_cmd(self: &Arc<Self>, slot: u16, cmd: &Cmd, once: Option<&Once>) -> redis::RedisResult<Value> {
        let mut target = self.owner_or_err(slot)?;
        let mut asking = false;
        let mut reconnected = false;
        let before = once.is_some_and(Once::sent);
        let refused = || {
            if let Some(o) = once {
                o.refused(before);
            }
        };
        for _ in 0..MAX_REDIRECTS {
            let since = once.map(Once::lost);
            let Some(mut conn) = self.to_send(&target, once, reconnected).await? else {
                reconnected = true;
                target = self.new_owner(slot).await?;
                asking = false;
                continue;
            };
            let result = if asking {
                let mut p = redis::pipe();
                p.cmd("ASKING").ignore();
                p.add_command(cmd.clone());
                conn.req_packed_commands(&p, 1, 1)
                    .await
                    .map(|mut v| v.pop().unwrap_or(Value::Nil))
            } else {
                conn.req_packed_command(cmd).await
            };
            if let (Some(o), Some(since), Ok(_)) = (once, since, &result) {
                o.answered(&target, since);
            }
            match result {
                Ok(Value::ServerError(e)) if once.is_none() || from_cluster(&e, slot) => match e.kind() {
                    Some(ServerErrorKind::Moved) => {
                        self.moved.fetch_add(1, Ordering::Relaxed);
                        refused();
                        let Some(addr) = redirect_addr(e.details(), &target) else {
                            return Ok(Value::ServerError(e));
                        };
                        let addr = self.redirect_to(&addr, &target, &e).await?;
                        self.note_moved(slot, &addr);
                        target = addr;
                        asking = false;
                    }
                    Some(ServerErrorKind::Ask) => {
                        self.asked.fetch_add(1, Ordering::Relaxed);
                        refused();
                        let Some(addr) = redirect_addr(e.details(), &target) else {
                            return Ok(Value::ServerError(e));
                        };
                        target = self.redirect_to(&addr, &target, &e).await?;
                        asking = true;
                    }
                    Some(ServerErrorKind::TryAgain) => {
                        refused();
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                    Some(ServerErrorKind::ClusterDown) => {
                        refused();
                        tokio::time::sleep(Duration::from_millis(200)).await;
                        let _ = self.refresh().await;
                        target = self.owner_or_err(slot)?;
                        asking = false;
                    }
                    _ => return Ok(Value::ServerError(e)),
                },
                // A dead node (failed over, restarted): read the map again and try the new owner
                // once. Not with a change: it may have been done.
                Err(e) if is_connection_error(&e) => {
                    self.forget(&target);
                    if reconnected || once.is_some() {
                        return Err(e);
                    }
                    reconnected = true;
                    target = self.new_owner(slot).await?;
                    asking = false;
                }
                other => return other,
            }
        }
        Err(redis::RedisError::from((
            redis::ErrorKind::Server(ServerErrorKind::TryAgain),
            trs!(DRIVERS_TOO_MANY_REDIRECTS),
            tr!(DRIVERS_SLOT_SLOT_KEEPS_BEING_REDIRECTED, slot),
        )))
    }

    async fn send_pipe(
        self: &Arc<Self>,
        slot: u16,
        pipe: &Pipeline,
        offset: usize,
        count: usize,
        once: Option<&Once>,
    ) -> redis::RedisResult<Vec<Value>> {
        let atomic = pipe.is_transaction();
        if once.is_some() && !atomic {
            // One by one: when the slot moves in the middle, only what was refused goes to the
            // other node.
            let mut values = Vec::new();
            for cmd in pipe.cmd_iter() {
                values.push(self.send_cmd(slot, cmd, once).await?);
            }
            return Ok(values.into_iter().skip(offset).take(count).collect());
        }
        let mut target = self.owner_or_err(slot)?;
        let mut asking = false;
        let mut reconnected = false;
        let before = once.is_some_and(Once::sent);
        for _ in 0..MAX_REDIRECTS {
            let since = once.map(Once::lost);
            let Some(mut conn) = self.to_send(&target, once, reconnected).await? else {
                reconnected = true;
                target = self.new_owner(slot).await?;
                continue;
            };
            let result = if asking {
                // ASKING holds for the next command only: one before each.
                let mut p = redis::pipe();
                let mut n = 0;
                for c in pipe.cmd_iter() {
                    p.cmd("ASKING");
                    p.add_command(c.clone());
                    n += 1;
                }
                conn.req_packed_commands(&p, 0, 2 * n).await.map(|all| {
                    all.into_iter()
                        .skip(1)
                        .step_by(2)
                        .skip(offset)
                        .take(count)
                        .collect()
                })
            } else {
                conn.req_packed_commands(pipe, offset, count).await
            };
            if let (Some(o), Some(since), Ok(_)) = (once, since, &result) {
                o.answered(&target, since);
            }
            let mut aborted = None;
            let values = match result {
                Ok(v) => v,
                Err(e) if is_connection_error(&e) => {
                    self.forget(&target);
                    if reconnected || once.is_some() {
                        return Err(e);
                    }
                    reconnected = true;
                    target = self.new_owner(slot).await?;
                    asking = false;
                    continue;
                }
                // A command of the transaction was refused when it was queued, so nothing of it
                // was done.
                Err(e) if atomic && e.kind() == redis::ErrorKind::Server(ServerErrorKind::ExecAbort) => {
                    let why = e.clone().into_server_errors();
                    aborted = Some(e);
                    why.iter().flat_map(|all| all.iter()).map(|(_, e)| Value::ServerError(e.clone())).collect()
                }
                Err(e) => return Err(e),
            };
            let redirect = values.iter().find_map(|v| match v {
                Value::ServerError(e) => match e.kind() {
                    Some(k @ (ServerErrorKind::Moved | ServerErrorKind::Ask)) => {
                        redirect_addr(e.details(), &target).map(|a| (k, a, Some(e)))
                    }
                    Some(ServerErrorKind::TryAgain | ServerErrorKind::ClusterDown) => {
                        Some((ServerErrorKind::TryAgain, String::new(), None))
                    }
                    _ => None,
                },
                _ => None,
            });
            if let Some(o) = once.filter(|_| redirect.is_some() || aborted.is_some()) {
                o.refused(before);
            }
            match redirect {
                Some((ServerErrorKind::Moved, addr, Some(e))) => {
                    self.moved.fetch_add(1, Ordering::Relaxed);
                    let addr = self.redirect_to(&addr, &target, e).await?;
                    self.note_moved(slot, &addr);
                    target = addr;
                    asking = false;
                }
                // ASKING applies to the next command only: a transaction cannot follow it.
                Some((ServerErrorKind::Ask, addr, Some(e))) if !atomic => {
                    self.asked.fetch_add(1, Ordering::Relaxed);
                    target = self.redirect_to(&addr, &target, e).await?;
                    asking = true;
                }
                Some(_) => {
                    // Slot migrating, cluster recovering: wait, read the map, try again.
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    let _ = self.refresh().await;
                    target = self.owner_or_err(slot)?;
                    asking = false;
                }
                None => return aborted.map_or(Ok(values), Err),
            }
        }
        Err(redis::RedisError::from((
            redis::ErrorKind::Server(ServerErrorKind::TryAgain),
            trs!(DRIVERS_TOO_MANY_REDIRECTS),
            tr!(DRIVERS_SLOT_SLOT_KEEPS_BEING_REDIRECTED, slot),
        )))
    }

    // -----------------------------------------------------------------------------------
    // Operations
    // -----------------------------------------------------------------------------------

    pub async fn server_version(&self) -> String {
        match self.any_master().await {
            Ok(mut c) => match timed(
                redis::cmd("INFO")
                    .arg("server")
                    .query_async::<String>(&mut c),
            )
            .await
            {
                Ok(info) => tr!(DRIVERS_INFO_CLUSTER, info = server_version(&info)),
                Err(_) => trs!(DRIVERS_REDIS_CLUSTER).into(),
            },
            Err(_) => trs!(DRIVERS_REDIS_CLUSTER).into(),
        }
    }

    pub async fn ping(&self) -> DbResult<()> {
        let mut c = self.any_master().await?;
        timed(redis::cmd("PING").query_async::<String>(&mut c))
            .await
            .map(|_| ())
    }

    /// db0 with the keys of every master added up.
    pub async fn databases(&self) -> DbResult<Vec<KvDatabase>> {
        let masters = self.masters();
        let infos = futures_util::future::join_all(masters.iter().map(|addr| async move {
            let mut c = self.node(addr).await?;
            timed(
                redis::cmd("INFO")
                    .arg("keyspace")
                    .query_async::<String>(&mut c),
            )
            .await
        }))
        .await;
        let mut keys = 0;
        let mut expires = 0;
        for info in infos {
            let info = info?;
            if let Some(db) = parse_keyspace(&info, 1).into_iter().find(|d| d.index == 0) {
                keys += db.keys;
                expires += db.expires;
            }
        }
        Ok(vec![KvDatabase {
            index: 0,
            keys,
            expires,
        }])
    }

    /// One page of keys over all masters, scanned concurrently.
    pub async fn scan(
        self: &Arc<Self>,
        pattern: &str,
        cursor: Option<&str>,
        want: usize,
    ) -> DbResult<KeyPage> {
        let left = cursor.filter(|c| !c.is_empty() && *c != "0").map(decode_cursor).transpose()?;
        // The cursor was outside (in the window, with an AI tool). A node it names is asked, which
        // means logging in there with the connection's password, only when the cluster names it too.
        if let Some(left) = &left {
            if !self.all_masters(left) {
                let _ = self.refresh().await;
                if !self.all_masters(left) {
                    return Err(scan_again());
                }
            }
        }
        let start = || self.masters().into_iter().map(|a| (a, "0".to_owned())).collect::<Vec<_>>();
        let state = left.clone().unwrap_or_else(start);
        let page = self.scan_nodes(pattern, &state, want).await;
        // A master that is gone or became a replica: where the scan was can't be found on another.
        let lost = match &page {
            Ok((_, moved)) => *moved,
            Err(e) => e.kind == ErrorKind::Connection,
        };
        if !lost || self.refresh().await.is_err() || self.all_masters(&state) {
            return page.map(|(page, _)| page);
        }
        match left {
            Some(_) => Err(scan_again()),
            None => self.scan_nodes(pattern, &start(), want).await.map(|(page, _)| page),
        }
    }

    fn all_masters(&self, state: &[(String, String)]) -> bool {
        let masters = self.masters();
        state.iter().all(|(addr, _)| masters.contains(addr))
    }

    /// [`scan`](Self::scan) of the masters in `state`, each from its own cursor, and whether one
    /// of them said that a key it has is another node's.
    async fn scan_nodes(&self, pattern: &str, state: &[(String, String)], want: usize) -> DbResult<(KeyPage, bool)> {
        if state.is_empty() {
            return Ok((KeyPage { keys: Vec::new(), cursor: "0".into() }, false));
        }
        let per_node = want.div_ceil(state.len()).max(10);
        let pages = futures_util::future::join_all(state.iter().map(|(addr, cur)| async move {
            let page = |mut c| async move {
                let (next, keys) = scan_node(&mut c, pattern, cur, per_node).await?;
                let types = key_types(&mut c, &keys).await?;
                DbResult::Ok((next, keys, types))
            };
            self.ask_node(addr, page).await.map(|page| (addr.clone(), page))
        }))
        .await;
        let mut next_state = Vec::new();
        let mut out = Vec::new();
        let mut moved = false;
        for page in pages {
            let (addr, (next, keys, (types, elsewhere))) = page?;
            moved |= elsewhere;
            if next != "0" {
                next_state.push((addr.clone(), next));
            }
            for (k, t) in keys.into_iter().zip(types) {
                let slot = key_slot(&k);
                out.push(ScannedKey {
                    key: KvBytes::from_vec(k),
                    key_type: t,
                    slot: Some(slot),
                    node: Some(addr.clone()),
                });
            }
        }
        Ok((KeyPage { keys: out, cursor: encode_cursor(&next_state) }, moved))
    }

    pub async fn write(self: &Arc<Self>, op: &WriteOp) -> DbResult<()> {
        match op {
            WriteOp::Delete { keys } => {
                // One UNLINK per slot (a multi-key command must stay in one slot).
                let mut groups: BTreeMap<u16, Vec<KvBytes>> = BTreeMap::new();
                for k in keys {
                    groups
                        .entry(key_slot(&k.to_vec()?))
                        .or_default()
                        .push(k.clone());
                }
                // One change: a node that answered a moment ago isn't asked again before its next
                // slot.
                let once = self.once();
                for (slot, keys) in groups {
                    let mut conn = SlotConn { once: Some(once.clone()), ..self.slot_conn(slot) };
                    write_on(&mut conn, &WriteOp::Delete { keys }).await?;
                }
                Ok(())
            }
            WriteOp::Rename { key, new_key } => {
                let (a, b) = (key_slot(&key.to_vec()?), key_slot(&new_key.to_vec()?));
                if a != b {
                    return Err(DbError::query(tr!(
                        DRIVERS_KEY_CANT_RENAMED_ANOTHER_SLOT,
                        key = display(key),
                        a,
                        new_key = display(new_key),
                        b
                    ))
                    .with_hint(trs!(DRIVERS_CLUSTER_RENAME_WORKS_ONLY_WITHIN)));
                }
                write_on(&mut self.change_conn(a), op).await
            }
            _ => {
                let key =
                    op_key(op).ok_or_else(|| DbError::internal(trs!(DRIVERS_WRITE_HAS_NO_KEY)))?;
                write_on(&mut self.change_conn(key_slot(&key.to_vec()?)), op).await
            }
        }
    }

    /// The keys of a console command (`COMMAND GETKEYS`); none for keyless commands.
    /// `None`: the account may not ask (no `COMMAND` in its ACL).
    async fn command_keys(&self, argv: &[Vec<u8>]) -> DbResult<Option<Vec<Vec<u8>>>> {
        let mut cmd = redis::cmd("COMMAND");
        cmd.arg("GETKEYS");
        for a in argv {
            cmd.arg(a.as_slice());
        }
        let keys = self.ask(&cmd).await.and_then(|v| {
            redis::from_redis_value::<Vec<Vec<u8>>>(v).map_err(|e| DbError::query(e.to_string()))
        });
        match keys {
            Ok(keys) => Ok(Some(keys)),
            Err(e) if e.kind == ErrorKind::Connection => Err(e),
            Err(e) if e.code.as_deref() == Some("NOPERM") => Ok(None),
            // "The command has no key arguments", unknown command, wrong arity: no keys (the
            // command itself then says what is wrong).
            Err(_) => Ok(Some(Vec::new())),
        }
    }

    /// Whether a console command only reads, so that it may be sent again. Not known: no.
    async fn only_reads(&self, argv: &[Vec<u8>]) -> bool {
        let (name, sub, full) = command_name(argv);
        READ_ONLY_HINTS.contains(&full.as_str())
            || self
                .ask(&command_info(&name, sub.as_deref()))
                .await
                .is_ok_and(|v| described(&v).is_some_and(command_reads))
    }

    /// Sends a console command to `addr` once, following no redirects.
    async fn send_to(&self, addr: &str, cmd: &Cmd, once: &Once) -> DbResult<Resp> {
        let since = once.lost();
        let mut c = self.awake(addr, once).await?;
        let r = match once.send() {
            Ok(()) => cmd.query_async(&mut c).await,
            Err(e) => Err(e),
        };
        match &r {
            Ok(_) => once.answered(addr, since),
            Err(e) if is_connection_error(e) => self.forget(addr),
            Err(_) => {}
        }
        console_value(r)
    }

    /// Every master, for a change to all of them: the ones of now, each with a connection that is
    /// there, so that it doesn't show in the middle that one is gone.
    async fn all_awake(&self, once: &Once) -> DbResult<Vec<String>> {
        let _ = self.refresh().await;
        let masters = self.masters();
        futures_util::future::try_join_all(masters.iter().map(|a| self.awake(a, once))).await?;
        Ok(masters)
    }

    fn first_master(&self) -> DbResult<String> {
        let first = self.masters().into_iter().next();
        first.ok_or_else(|| DbError::connection(trs!(DRIVERS_CLUSTER_HAS_NO_PRIMARIES)))
    }

    /// One console line. An error says whether anything of it may have been done
    /// ([`DbError::was_not_done`]).
    pub async fn command(self: &Arc<Self>, argv: Vec<Vec<u8>>, rc: &RedisConnection) -> DbResult<CommandReply> {
        let once = self.once();
        let run = rc.run_console(self.command_once(argv, &once)).await;
        run.and_then(|(reply, _)| reply).map_err(|e| once.told(e))
    }

    async fn command_once(self: &Arc<Self>, argv: Vec<Vec<u8>>, once: &Arc<Once>) -> DbResult<CommandReply> {
        let (target, argv) = strip_target(argv);
        let Some(first) = argv.first() else {
            return Err(DbError::query(trs!(DRIVERS_ENTER_COMMAND)));
        };
        hidden_in_name(&argv)?;
        let name = String::from_utf8_lossy(first).to_ascii_uppercase();
        if let Some(why) = refused(&name) {
            return Err(DbError::unsupported(why));
        }
        let reply = |reply: Resp, elapsed_ms: f64, node: Option<String>| CommandReply {
            reply,
            db: 0,
            elapsed_ms,
            node,
            place: None,
        };
        if name == "SELECT" && argv.get(1).is_some_and(|a| a.as_slice() != b"0") {
            return Ok(reply(
                Resp::Error {
                    v: trs!(DRIVERS_ERR_CLUSTER_HAS_ONLY_DB0).into(),
                },
                0.0,
                None,
            ));
        }
        let cmd = build_cmd(&name, &argv[1..]);

        // `@host:port COMMAND`: that node, no redirects followed. Only a node of this cluster:
        // the line may have come from somebody else, and the node gets the password.
        if let Some(addr) = target {
            if node_key(&addr).is_none() {
                return Err(DbError::query(tr!(DRIVERS_CANT_UNDERSTAND_NODE_ADDRESS_ADDR, addr)));
            }
            let Some(addr) = self.member(&addr, None).await else {
                return Err(DbError::query(tr!(DRIVERS_AT_NOT_NODE_OF_CLUSTER_ADDR, addr)));
            };
            let started = Instant::now();
            let v = self.send_to(&addr, &cmd, once).await?;
            return Ok(reply(v, ms(started), Some(addr)));
        }

        // Whole-cluster commands: every master.
        if matches!(name.as_str(), "DBSIZE" | "KEYS" | "FLUSHDB" | "FLUSHALL") {
            let started = Instant::now();
            let mut total: i64 = 0;
            let mut items = Vec::new();
            let mut status = None;
            let empties = name.starts_with("FLUSH");
            let masters = match empties {
                true => self.all_awake(once).await?,
                false => self.masters(),
            };
            for (i, addr) in masters.into_iter().enumerate() {
                match self.send_to(&addr, &cmd, once).await? {
                    Resp::Int { v } => total += v.parse::<i64>().unwrap_or(0),
                    Resp::Array {
                        items: mut more, ..
                    } => items.append(&mut more),
                    // The masters before it are empty by now: it wasn't refused as a whole.
                    Resp::Error { v } if empties && i > 0 => {
                        return Err(DbError::query(format!("{addr}: {v}")));
                    }
                    err @ Resp::Error { .. } => return Ok(reply(err, ms(started), Some(addr))),
                    other => status = Some(other),
                }
            }
            let out = match name.as_str() {
                "DBSIZE" => Resp::Int {
                    v: total.to_string(),
                },
                "KEYS" => {
                    let omitted = items.len().saturating_sub(MAX_REPLY_VALUES);
                    items.truncate(MAX_REPLY_VALUES);
                    Resp::Array { items, omitted }
                }
                _ => status.unwrap_or(Resp::Status { v: "OK".into() }),
            };
            return Ok(reply(out, ms(started), Some(trs!(DRIVERS_ALL_PRIMARIES).into())));
        }

        let (keys, reads) = tokio::join!(self.command_keys(&argv), self.only_reads(&argv));
        let keys = keys?;
        let unasked = keys.is_none();
        let keys = keys.unwrap_or_default();
        let slot = if keys.is_empty() {
            None
        } else {
            let slots: Vec<u16> = keys.iter().map(|k| key_slot(k)).collect();
            if slots.iter().any(|s| *s != slots[0]) {
                return Ok(reply(
                    Resp::Error {
                        v: self.cross_slot_message(&keys),
                    },
                    0.0,
                    None,
                ));
            }
            Some(slots[0])
        };
        let started = Instant::now();
        match slot {
            Some(slot) => {
                let mut c = self.slot_conn(slot);
                c.once = (!reads).then(|| once.clone());
                let v = console_value(cmd.query_async(&mut c).await)?;
                Ok(reply(v, ms(started), self.owner_addr(slot)))
            }
            // No key: the first master (INFO, PING, CLUSTER …).
            None => {
                let mut addr = self.first_master()?;
                if self.awake(&addr, once).await.is_err() {
                    let _ = self.refresh().await;
                    addr = self.first_master()?;
                }
                let mut v = self.send_to(&addr, &cmd, once).await?;
                // It had keys after all, on another node: refused as a whole there.
                if let Resp::Error { v: text } = &v {
                    if unasked && (text.starts_with("MOVED ") || text.starts_with("ASK ")) {
                        v = Resp::Error { v: tr!(DRIVERS_NO_COMMAND_KEYS_ELSEWHERE, reply = text) };
                    }
                }
                Ok(reply(v, ms(started), Some(addr)))
            }
        }
    }

    /// Why a multi-key command cannot run, with each key's slot and node.
    fn cross_slot_message(&self, keys: &[Vec<u8>]) -> String {
        let shown: Vec<String> = keys
            .iter()
            .take(6)
            .map(|k| {
                let slot = key_slot(k);
                let node = self.owner_addr(slot).unwrap_or_else(|| "?".into());
                tr!(
                    DRIVERS_KEY_SLOT_NODE,
                    key = display(&KvBytes::from_vec(k.clone())),
                    slot,
                    node
                )
            })
            .collect();
        let more = if keys.len() > 6 {
            tr!(DRIVERS_KEYS_COUNT_TOTAL, keys_count = keys.len())
        } else {
            String::new()
        };
        tr!(
            DRIVERS_CROSSSLOT_THESE_KEYS_ARENT_SAME,
            shown = shown.join(trs!(DRIVERS_LIST_SEP)),
            more
        )
    }

    /// Node list: `CLUSTER NODES` plus each node's memory and keys.
    pub async fn nodes(&self) -> DbResult<Vec<RedisNode>> {
        let addr = self
            .masters()
            .into_iter()
            .next()
            .ok_or_else(|| DbError::connection(trs!(DRIVERS_CLUSTER_HAS_NO_PRIMARIES)))?;
        let mut c = self.node(&addr).await?;
        let text: String = timed(redis::cmd("CLUSTER").arg("NODES").query_async(&mut c)).await?;
        self.note_listed(&text, &addr);
        let host = split_addr(&addr).map(|a| a.0).unwrap_or_default();
        let mut nodes = parse_nodes(&text, &host);
        let infos = futures_util::future::join_all(nodes.iter().map(|n| async move {
            if n.flags
                .iter()
                .any(|f| f == "fail" || f == "noaddr" || f == "handshake")
            {
                return Err(DbError::connection(trs!(DRIVERS_NODE_DOWN)));
            }
            tokio::time::timeout(NODE_INFO_TIMEOUT, async {
                let mut c = self.node(&n.address).await?;
                let (memory, keyspace): (String, String) = timed(
                    redis::pipe()
                        .cmd("INFO")
                        .arg("memory")
                        .cmd("INFO")
                        .arg("keyspace")
                        .query_async(&mut c),
                )
                .await?;
                Ok((memory, keyspace))
            })
            .await
            .map_err(|_| DbError::connection(trs!(DRIVERS_NO_RESPONSE_WITHIN_3_SECONDS)))?
        }))
        .await;
        for (n, info) in nodes.iter_mut().zip(infos) {
            match info {
                Ok((memory, keyspace)) => {
                    n.reachable = true;
                    n.memory = info_field(&memory, "used_memory").and_then(|v| v.parse().ok());
                    n.keys = Some(
                        parse_keyspace(&keyspace, 1)
                            .first()
                            .map(|d| d.keys)
                            .unwrap_or(0),
                    );
                }
                Err(e) => {
                    n.reachable = false;
                    n.error = Some(e.message);
                }
            }
        }
        Ok(nodes)
    }

    // -----------------------------------------------------------------------------------
    // Export / import: pipelines per node, one key at a time while slots move
    // -----------------------------------------------------------------------------------

    /// Keys grouped by the node that serves them, with their positions in `keys`.
    fn group_by_node(&self, keys: impl Iterator<Item = Vec<u8>>) -> BTreeMap<String, Vec<usize>> {
        let topo = self.topology();
        let mut groups: BTreeMap<String, Vec<usize>> = BTreeMap::new();
        for (i, k) in keys.enumerate() {
            let addr = topo
                .owner(key_slot(&k))
                .map(|m| m.addr.clone())
                .unwrap_or_default();
            groups.entry(addr).or_default().push(i);
        }
        groups
    }

    pub async fn dump_keys(
        self: &Arc<Self>,
        keys: &[Vec<u8>],
        mode: DumpMode,
    ) -> DbResult<Vec<Option<KeyRecord>>> {
        let groups = self.group_by_node(keys.iter().cloned());
        let results =
            futures_util::future::join_all(groups.into_iter().map(|(addr, idx)| async move {
                let mine: Vec<Vec<u8>> = idx.iter().map(|&i| keys[i].clone()).collect();
                let batch = async {
                    let mut c = self.node(&addr).await?;
                    dump::dump_batch(&mut c, &mine, mode).await
                };
                let out = match batch.await {
                    Ok(v) => v,
                    // Slots moved meanwhile: each key through its slot (follows redirects).
                    Err(e) if dump::is_redirect(&e) || addr.is_empty() => {
                        let mut v = Vec::with_capacity(mine.len());
                        for k in &mine {
                            let mut c = self.slot_conn(key_slot(k));
                            v.extend(
                                dump::dump_batch(&mut c, std::slice::from_ref(k), mode).await?,
                            );
                        }
                        v
                    }
                    Err(e) => return Err(e),
                };
                DbResult::Ok(idx.into_iter().zip(out).collect::<Vec<_>>())
            }))
            .await;
        let mut out: Vec<Option<KeyRecord>> = vec![None; keys.len()];
        for r in results {
            for (i, rec) in r? {
                out[i] = rec;
            }
        }
        Ok(out)
    }

    pub async fn restore_keys(
        self: &Arc<Self>,
        records: &[KeyRecord],
        replace: bool,
    ) -> DbResult<Vec<Outcome>> {
        let groups = self.group_by_node(records.iter().map(|r| r.key.clone()));
        let results =
            futures_util::future::join_all(groups.into_iter().map(|(addr, idx)| async move {
                let mine: Vec<KeyRecord> = idx.iter().map(|&i| records[i].clone()).collect();
                let batch = match self.awake(&addr, &self.once()).await {
                    Ok(mut c) => dump::restore_steps(&mut c, &mine, replace).await.map_err(|e| dump::part_batch(e, replace))?,
                    // Failed over meanwhile, or nobody served these slots; nothing was sent.
                    Err(_) => vec![Restored::From(0, false); mine.len()],
                };
                let mut out = Vec::with_capacity(mine.len());
                for (r, done) in mine.iter().zip(batch) {
                    out.push(match done {
                        Restored::Done(o) => o,
                        // Slots moved meanwhile: what this node refused, through the key's slot.
                        Restored::From(n, deleted) => {
                            let mut c = self.change_conn(key_slot(&r.key));
                            dump::restore_rest(&mut c, r, replace, n, deleted).await.map_err(|e| dump::part_batch(e, replace))?
                        }
                    });
                }
                DbResult::Ok(idx.into_iter().zip(out).collect::<Vec<_>>())
            }))
            .await;
        let mut out: Vec<Outcome> = vec![Outcome::Written; records.len()];
        for r in results {
            for (i, o) in r? {
                out[i] = o;
            }
        }
        Ok(out)
    }
}

fn ms(started: Instant) -> f64 {
    started.elapsed().as_secs_f64() * 1000.0
}

/// A console reply, or the connection-level error.
fn console_value(result: redis::RedisResult<Value>) -> DbResult<Resp> {
    match result {
        Err(e) if e.code() == Some(CANCELLED) => Err(stopped()),
        Ok(v) => {
            let mut budget = MAX_REPLY_VALUES;
            Ok(to_resp(v, &mut budget))
        }
        Err(e) => {
            let err = map_err(e);
            if err.kind == ErrorKind::Connection {
                return Err(err);
            }
            Ok(error_reply(&err))
        }
    }
}

/// `@host:port CMD …` → (`host:port`, `CMD …`).
pub fn strip_target(argv: Vec<Vec<u8>>) -> (Option<String>, Vec<Vec<u8>>) {
    match argv.first() {
        Some(a) if a.len() > 1 && a[0] == b'@' => {
            let addr = String::from_utf8_lossy(&a[1..]).into_owned();
            (Some(addr), argv[1..].to_vec())
        }
        _ => (None, argv),
    }
}

fn info_field<'a>(info: &'a str, name: &str) -> Option<&'a str> {
    info.lines().find_map(|l| {
        l.trim()
            .strip_prefix(name)
            .and_then(|r| r.strip_prefix(':'))
    })
}

/// The cluster cursor: each unfinished master's own cursor, `addr=cursor|…`; "0" when done.
fn encode_cursor(state: &[(String, String)]) -> String {
    if state.is_empty() {
        return "0".into();
    }
    state
        .iter()
        .map(|(a, c)| format!("{a}={c}"))
        .collect::<Vec<_>>()
        .join("|")
}

fn decode_cursor(s: &str) -> DbResult<Vec<(String, String)>> {
    let mut state: Vec<(String, String)> = Vec::new();
    for part in s.split('|') {
        match part.split_once('=') {
            Some((addr, cursor)) if !state.iter().any(|(a, _)| a == addr) => {
                state.push((addr.to_owned(), scan_cursor(Some(cursor))?.to_owned()));
            }
            _ => return Err(DbError::query(trs!(DRIVERS_CANT_UNDERSTAND_SCAN_CURSOR_RELOAD))),
        }
    }
    Ok(state)
}

/// A cursor names a node that isn't one of the cluster's masters now.
fn scan_again() -> DbError {
    DbError::query(trs!(DRIVERS_SCAN_CURSOR_NODE_ISNT_PRIMARY))
}

/// `CLUSTER NODES` text → nodes (masters first, in slot order, each followed by its replicas).
pub fn parse_nodes(text: &str, asked_host: &str) -> Vec<RedisNode> {
    let mut by_id: HashMap<String, String> = HashMap::new();
    let mut nodes = Vec::new();
    let mut masters_of: Vec<Option<String>> = Vec::new();
    for line in text.lines() {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() < 8 {
            continue;
        }
        let id = parts[0].to_owned();
        // ip:port@cport[,hostname]
        let endpoint = parts[1].split(',').next().unwrap_or("");
        let addr = endpoint.split('@').next().unwrap_or("");
        let addr = match addr.rsplit_once(':') {
            Some((h, p)) if h.is_empty() || h == "?" => format!("{asked_host}:{p}"),
            _ => addr.to_owned(),
        };
        let flags: Vec<String> = parts[2].split(',').map(str::to_owned).collect();
        let role = if flags.iter().any(|f| f == "master") {
            "master"
        } else if flags.iter().any(|f| f == "slave") {
            "replica"
        } else {
            "?"
        };
        let mut slots = Vec::new();
        for s in &parts[8..] {
            if s.starts_with('[') {
                continue; // migrating / importing markers
            }
            let range = match s.split_once('-') {
                Some((a, b)) => a.parse().ok().zip(b.parse().ok()),
                None => s.parse().ok().map(|n| (n, n)),
            };
            if let Some(r) = range {
                slots.push(r);
            }
        }
        let link = if flags.iter().any(|f| f == "fail") {
            "fail".to_owned()
        } else if flags.iter().any(|f| f == "fail?") {
            "pfail".to_owned()
        } else {
            parts[7].to_owned()
        };
        by_id.insert(id.clone(), addr.clone());
        masters_of.push((parts[3] != "-").then(|| parts[3].to_owned()));
        nodes.push(RedisNode {
            id: Some(id),
            role: role.into(),
            address: addr,
            slot_count: slots
                .iter()
                .map(|(a, b): &(u16, u16)| (b - a) as u32 + 1)
                .sum(),
            slots,
            link,
            flags: flags
                .into_iter()
                .filter(|f| f != "master" && f != "slave")
                .collect(),
            ..Default::default()
        });
    }
    for (n, m) in nodes.iter_mut().zip(masters_of) {
        n.master = m.and_then(|id| by_id.get(&id).cloned());
    }
    // Masters by first slot, each followed by its replicas.
    let mut masters: Vec<RedisNode> = nodes
        .iter()
        .filter(|n| n.role == "master")
        .cloned()
        .collect();
    masters.sort_by_key(|n| n.slots.first().map(|s| s.0).unwrap_or(u16::MAX));
    let mut out = Vec::new();
    for m in masters {
        let addr = m.address.clone();
        out.push(m);
        out.extend(
            nodes
                .iter()
                .filter(|n| n.role != "master" && n.master.as_deref() == Some(&addr))
                .cloned(),
        );
    }
    let orphans: Vec<RedisNode> = nodes
        .into_iter()
        .filter(|n| n.role != "master" && !out.iter().any(|o| o.address == n.address))
        .collect();
    out.extend(orphans);
    out
}

// ---------------------------------------------------------------------------------------
// SlotConn
// ---------------------------------------------------------------------------------------

/// A connection bound to one slot: sends to whoever serves it, following redirects.
#[derive(Clone)]
pub struct SlotConn {
    cluster: Arc<Cluster>,
    slot: u16,
    /// A change: goes out once.
    once: Option<Arc<Once>>,
}

impl ConnectionLike for SlotConn {
    fn req_packed_command<'a>(&'a mut self, cmd: &'a Cmd) -> RedisFuture<'a, Value> {
        Box::pin(async move { self.cluster.send_cmd(self.slot, cmd, self.once.as_deref()).await })
    }

    fn req_packed_commands<'a>(
        &'a mut self,
        pipeline: &'a Pipeline,
        offset: usize,
        count: usize,
    ) -> RedisFuture<'a, Vec<Value>> {
        Box::pin(async move {
            self.cluster
                .send_pipe(self.slot, pipeline, offset, count, self.once.as_deref())
                .await
        })
    }

    fn get_db(&self) -> i64 {
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slots_match_redis() {
        // Values from `CLUSTER KEYSLOT`.
        assert_eq!(key_slot(b"foo"), 12182);
        assert_eq!(key_slot(b"bar"), 5061);
        assert_eq!(key_slot(b"123456789"), 12739);
        assert_eq!(key_slot(b""), 0);
        // Hash tags: only the first {…} with something in it counts.
        assert_eq!(key_slot(b"{user1000}.following"), key_slot(b"user1000"));
        assert_eq!(
            key_slot(b"{user1000}.followers"),
            key_slot(b"{user1000}.following")
        );
        assert_eq!(key_slot(b"foo{}{bar}"), key_slot(b"foo{}{bar}"));
        assert_ne!(key_slot(b"foo{}{bar}"), key_slot(b"bar"));
        assert_eq!(key_slot(b"foo{{bar}}zap"), key_slot(b"{bar"));
        assert_eq!(key_slot(b"foo{bar}{zap}"), key_slot(b"bar"));
        assert_eq!(key_slot("中文{tag}".as_bytes()), key_slot(b"tag"));
    }

    #[test]
    fn cursors_roundtrip() {
        let state = vec![
            ("127.0.0.1:7001".to_owned(), "17".to_owned()),
            ("[::1]:7002".to_owned(), "5".to_owned()),
        ];
        let c = encode_cursor(&state);
        assert_eq!(decode_cursor(&c).unwrap(), state);
        assert_eq!(encode_cursor(&[]), "0");
        for bad in ["garbage", "a:1=", "a:1=x", "a:1=-1", "a:1= 1", "a:1=1\0", "a:1=0|", "|a:1=0", "a:1=0|a:1=5", "a:1=0=0", ""] {
            assert!(decode_cursor(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn redirects() {
        assert_eq!(
            redirect_addr(Some("3999 127.0.0.1:6381"), "x:1").as_deref(),
            Some("127.0.0.1:6381")
        );
        assert_eq!(
            redirect_addr(Some("3999 :6381"), "10.0.0.5:7000").as_deref(),
            Some("10.0.0.5:6381")
        );
        assert_eq!(
            redirect_addr(Some("3999 [::1]:6381"), "x:1").as_deref(),
            Some("[::1]:6381")
        );
        assert_eq!(redirect_addr(Some("garbage"), "x:1"), None);
    }

    #[test]
    fn targets() {
        let (t, rest) = strip_target(vec![b"@127.0.0.1:7002".to_vec(), b"INFO".to_vec()]);
        assert_eq!(t.as_deref(), Some("127.0.0.1:7002"));
        assert_eq!(rest, vec![b"INFO".to_vec()]);
        let (t, rest) = strip_target(vec![b"GET".to_vec(), b"@x".to_vec()]);
        assert!(t.is_none());
        assert_eq!(rest.len(), 2);
    }

    #[test]
    fn slots_reply() {
        let node = |h: &str, p: i64| {
            Value::Array(vec![
                Value::BulkString(h.into()),
                Value::Int(p),
                Value::BulkString(b"id".to_vec()),
            ])
        };
        let v = Value::Array(vec![
            Value::Array(vec![
                Value::Int(5461),
                Value::Int(16383),
                node("10.0.0.2", 7002),
                node("10.0.0.4", 7004),
            ]),
            Value::Array(vec![Value::Int(0), Value::Int(5460), node("", 7001)]),
        ]);
        let t = parse_slots(&v, "seed").unwrap();
        assert_eq!(t.masters[0].addr, "seed:7001");
        assert_eq!(t.owner(0).unwrap().addr, "seed:7001");
        assert_eq!(t.owner(5461).unwrap().addr, "10.0.0.2:7002");
        assert_eq!(
            t.owner(16383).unwrap().replicas,
            vec!["10.0.0.4:7004".to_owned()]
        );
    }

    #[test]
    fn one_node_written_two_ways_is_one() {
        assert_eq!(node_key("127.0.0.1:7001").as_deref(), Some("127.0.0.1:7001"));
        assert_eq!(node_key("[0:0:0:0:0:0:0:1]:7001").as_deref(), Some("[::1]:7001"));
        assert_eq!(node_key("::1:7001").as_deref(), Some("[::1]:7001"));
        assert_eq!(node_key("Redis-A.example:7001").as_deref(), Some("redis-a.example:7001"));
        // Never looked up, never read the way a resolver might: not the same as 127.0.0.1.
        assert_eq!(node_key("localhost:7001").as_deref(), Some("localhost:7001"));
        assert_eq!(node_key("127.1:7001").as_deref(), Some("127.1:7001"));
        for bad in ["", "nope", ":7001", "127.0.0.1:", "127.0.0.1:x", "127.0.0.1:70001", "127.0.0.1:7001 "] {
            assert_eq!(node_key(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn slot_map_names_every_node_by_all_it_goes_by() {
        let bulk = |s: &str| Value::BulkString(s.as_bytes().to_vec());
        let node = |h: &str, p: i64, meta: Value| Value::Array(vec![bulk(h), Value::Int(p), bulk("id"), meta]);
        let v = Value::Array(vec![
            // Redis 7 in RESP2: the other names as pairs in an array.
            Value::Array(vec![
                Value::Int(0),
                Value::Int(8000),
                node("redis-a", 7001, Value::Array(vec![bulk("ip"), bulk("10.0.0.1")])),
                node("redis-b", 7002, Value::Array(vec![bulk("ip"), bulk("10.0.0.2")])),
            ]),
            // RESP3: a map.
            Value::Array(vec![
                Value::Int(8001),
                Value::Int(16383),
                node("10.0.0.3", 7003, Value::Map(vec![(bulk("hostname"), bulk("Redis-C"))])),
                node("10.0.0.4", 7004, Value::Array(vec![])),
            ]),
        ]);
        let t = parse_slots(&v, "seed").unwrap();
        let member = |a: &str| node_key(a).and_then(|k| t.members.get(&k).cloned());
        for (written, node) in [
            ("redis-a:7001", "redis-a:7001"),
            ("REDIS-A:7001", "redis-a:7001"),
            ("10.0.0.1:7001", "redis-a:7001"),
            ("10.0.0.2:7002", "redis-b:7002"),
            ("10.0.0.3:7003", "10.0.0.3:7003"),
            ("redis-c:7003", "10.0.0.3:7003"),
            ("10.0.0.4:7004", "10.0.0.4:7004"),
        ] {
            assert_eq!(member(written).as_deref(), Some(node), "{written}");
        }
        for stranger in ["10.0.0.1:7002", "redis-a:7002", "10.0.0.5:7001", "redis-d:7004", "seed:7001"] {
            assert_eq!(member(stranger), None, "{stranger}");
        }
    }

    #[test]
    fn nodes_text_names_the_nodes_without_slots_too() {
        let text = "\
a1 127.0.0.1:7001@17001,redis-a myself,master - 0 0 1 connected 0-16383
a2 127.0.0.1:7007@17007,redis-new master - 0 0 7 connected
a3 :7008@17008 slave a2 0 0 7 connected
a4 10.9.9.9:7009@17009 handshake - 0 0 0 connected
a5 :0@0 master,noaddr - 0 0 0 connected
a6 127.0.0.1:7010@17010,,shard-id=abc master,fail - 0 0 8 disconnected
";
        let listed: Vec<(String, Vec<String>)> = listed_nodes(text, "asked");
        let want: Vec<(String, Vec<String>)> = vec![
            ("127.0.0.1:7001".into(), vec!["redis-a:7001".into()]),
            ("127.0.0.1:7007".into(), vec!["redis-new:7007".into()]),
            ("asked:7008".into(), vec![]),
            ("127.0.0.1:7010".into(), vec![]),
        ];
        assert_eq!(listed, want);
    }

    #[test]
    fn nodes_text() {
        let text = "\
07c37dfeb235213a872192d90877d0cd55635b91 127.0.0.1:7004@17004 slave e7d1eecce10fd6bb5eb35b9f99a514335d9ba9ca 0 1426238317239 4 connected
67ed2db8d677e59ec4a4cefb06858cf2a1a89fa1 127.0.0.1:7002@17002,redis-b master - 0 1426238316232 2 connected 5461-10922
292f8b365bb7edb5e285caf0b7e6ddc7265d2f4f 127.0.0.1:7003@17003 master,fail - 0 1426238318243 3 disconnected 10923-16383
e7d1eecce10fd6bb5eb35b9f99a514335d9ba9ca :7001@17001 myself,master - 0 0 1 connected 0-5459 5460 [5461->-67ed2db8d677e59ec4a4cefb06858cf2a1a89fa1]
";
        let nodes = parse_nodes(text, "127.0.0.1");
        let addrs: Vec<&str> = nodes.iter().map(|n| n.address.as_str()).collect();
        assert_eq!(
            addrs,
            [
                "127.0.0.1:7001",
                "127.0.0.1:7004",
                "127.0.0.1:7002",
                "127.0.0.1:7003"
            ]
        );
        assert_eq!(nodes[0].slots, vec![(0, 5459), (5460, 5460)]);
        assert_eq!(nodes[0].slot_count, 5461);
        assert_eq!(nodes[1].role, "replica");
        assert_eq!(nodes[1].master.as_deref(), Some("127.0.0.1:7001"));
        assert_eq!(nodes[3].link, "fail");
        assert!(nodes[0].flags.contains(&"myself".to_owned()));
    }
}
