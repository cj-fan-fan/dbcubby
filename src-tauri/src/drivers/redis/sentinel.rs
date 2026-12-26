//! Redis Sentinel: the master's address comes from the sentinels
//! (`SENTINEL GET-MASTER-ADDR-BY-NAME`), the data connection is an ordinary one to it.
//!
//! After a failover the sentinels make the old master a replica and close its clients, so the
//! next request fails (connection gone, or `READONLY` for a write that got through): the
//! connection asks the sentinels again, reconnects to the new master and retries reads
//! (`RedisConnection::guarded`). A watcher per saved connection asks the sentinels every
//! [`WATCH_EVERY`] too, so the switch is reported to the user even while nothing is being
//! done ([`set_notifier`]); every switch is reported once per saved connection.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};

use redis::aio::MultiplexedConnection;
use redis::{RedisConnectionInfo, Value};
use serde::Serialize;

use super::node::{join_addr, split_addr, Connector};
use super::{parse_keyspace, timed, Inner, RedisNode};
use crate::error::{DbError, DbResult, ErrorKind};

/// How often the watcher asks the sentinels who the master is.
pub const WATCH_EVERY: Duration = Duration::from_secs(2);

/// Node list: how long to wait for each node.
const NODE_TIMEOUT: Duration = Duration::from_secs(3);

/// A master switch, for the UI (Tauri event `redis://failover`).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FailoverEvent {
    pub conn_id: String,
    pub master_name: String,
    pub from: String,
    pub to: String,
}

type Notifier = Box<dyn Fn(FailoverEvent) + Send + Sync>;

static NOTIFIER: OnceLock<Notifier> = OnceLock::new();

/// Where master switches are reported (set once at start-up; tests set their own).
pub fn set_notifier(f: impl Fn(FailoverEvent) + Send + Sync + 'static) {
    let _ = NOTIFIER.set(Box::new(f));
}

/// The last master seen per saved connection: a change is a failover.
fn masters() -> &'static Mutex<HashMap<String, String>> {
    static M: OnceLock<Mutex<HashMap<String, String>>> = OnceLock::new();
    M.get_or_init(Default::default)
}

/// Records the master of `conn_id`; reports it when it changed.
fn note_master(conn_id: &str, name: &str, addr: &str) {
    if conn_id.is_empty() {
        return;
    }
    let previous = masters()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(conn_id.to_owned(), addr.to_owned());
    if let Some(from) = previous.filter(|p| p != addr) {
        if let Some(n) = NOTIFIER.get() {
            n(FailoverEvent {
                conn_id: conn_id.to_owned(),
                master_name: name.to_owned(),
                from,
                to: addr.to_owned(),
            });
        }
    }
}

/// An error after which the sentinels are asked again: the connection is gone, or the server
/// is not (or no longer) the master.
pub fn failover_symptom(e: &DbError) -> bool {
    match e.code.as_deref() {
        Some("READONLY" | "MASTERDOWN" | "LOADING") => true,
        Some("NOAUTH" | "WRONGPASS" | "NOPERM") => false,
        _ => e.kind == ErrorKind::Connection,
    }
}

pub struct Sentinel {
    connector: Connector,
    sentinels: Vec<(String, u16)>,
    pub master_name: String,
    login: RedisConnectionInfo,
    /// The sentinel that answered last: asked first next time.
    preferred: AtomicUsize,
    /// Connection to that sentinel, kept for the watcher.
    cached: tokio::sync::Mutex<Option<MultiplexedConnection>>,
}

impl Sentinel {
    pub(crate) fn new(
        connector: Connector,
        sentinels: Vec<(String, u16)>,
        master_name: String,
        password: Option<&str>,
    ) -> Self {
        let mut login = RedisConnectionInfo::default().set_skip_set_lib_name();
        if let Some(pw) = password.filter(|p| !p.is_empty()) {
            login = login.set_password(pw);
        }
        Self {
            connector,
            sentinels,
            master_name,
            login,
            preferred: AtomicUsize::new(0),
            cached: tokio::sync::Mutex::new(None),
        }
    }

    fn sentinel_err(&self, addr: &str, e: DbError) -> DbError {
        let mut e = e;
        e.message = tr!(DRIVERS_SENTINEL_ADDR_MESSAGE, addr, message = e.message);
        if matches!(e.code.as_deref(), Some("NOAUTH" | "WRONGPASS")) {
            e.hint = Some(trs!(DRIVERS_CHECK_SENTINEL_PASSWORD_UNDER_GENERAL).into());
        }
        e
    }

    /// Asks the sentinels in turn (the one that answered last first) for the master.
    pub async fn master_addr(&self) -> DbResult<(String, u16)> {
        let mut cached = self.cached.lock().await;
        if let Some(c) = cached.as_mut() {
            if let Ok(Some(addr)) = self.ask(c).await {
                return Ok(addr);
            }
            *cached = None;
        }
        let n = self.sentinels.len();
        let start = self.preferred.load(Ordering::Relaxed) % n.max(1);
        let mut last: Option<DbError> = None;
        for k in 0..n {
            let i = (start + k) % n;
            let (host, port) = &self.sentinels[i];
            let addr = join_addr(host, *port);
            let mut c = match self.connector.open(host, *port, &self.login, 0).await {
                Ok(c) => c,
                Err(e) => {
                    last = Some(self.sentinel_err(&addr, e));
                    continue;
                }
            };
            match self.ask(&mut c).await {
                Ok(Some(master)) => {
                    self.preferred.store(i, Ordering::Relaxed);
                    *cached = Some(c);
                    return Ok(master);
                }
                Ok(None) => {
                    last = Some(
                        DbError::connection(tr!(
                            DRIVERS_SENTINEL_ADDR_DOESNT_KNOW_PRIMARY,
                            addr,
                            master_name = self.master_name
                        ))
                        .with_hint(trs!(DRIVERS_PRIMARY_NAME_ONE_AFTER_SENTINEL))
                        .with_code("SENTINEL_UNKNOWN_MASTER"),
                    )
                }
                Err(e) => last = Some(self.sentinel_err(&addr, e)),
            }
        }
        Err(last.unwrap_or_else(|| DbError::config(trs!(DRIVERS_ENTER_LEAST_ONE_SENTINEL_ADDRESS))))
    }

    async fn ask(&self, c: &mut MultiplexedConnection) -> DbResult<Option<(String, u16)>> {
        let reply: Option<Vec<String>> = timed(
            redis::cmd("SENTINEL")
                .arg("GET-MASTER-ADDR-BY-NAME")
                .arg(&self.master_name)
                .query_async(c),
        )
        .await?;
        Ok(reply.and_then(|v| Some((v.first()?.clone(), v.get(1)?.parse().ok()?))))
    }

    /// Finds the master and connects to it. During a failover the sentinels may still name
    /// the old master (now a replica): asks again until `ROLE` says master, within the
    /// connect timeout.
    pub async fn open_master(&self, db: u32) -> DbResult<(MultiplexedConnection, String)> {
        let deadline = Instant::now() + self.connector.timeout;
        loop {
            let (host, port) = self.master_addr().await?;
            let addr = join_addr(&host, port);
            let mut conn = self
                .connector
                .open(&host, port, &self.connector.data_login, db as i64)
                .await?;
            let role: Value = timed(redis::cmd("ROLE").query_async(&mut conn))
                .await
                .unwrap_or(Value::Nil);
            let is_master = match &role {
                Value::Array(parts) => {
                    matches!(parts.first(), Some(Value::BulkString(b)) if b == b"master")
                }
                // ROLE refused (ACL): trust the sentinels.
                _ => true,
            };
            if is_master {
                note_master(&self.connector.conn_id, &self.master_name, &addr);
                return Ok((conn, addr));
            }
            if Instant::now() >= deadline {
                return Err(DbError::connection(tr!(
                    DRIVERS_PRIMARY_ADDR_GIVEN_SENTINEL_NOW,
                    addr
                )));
            }
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
    }

    /// Reconnects `inner` to the current master. `Some(new address)` when it changed.
    pub(super) async fn reconnect(
        &self,
        inner: &tokio::sync::Mutex<Inner>,
        broken: &AtomicBool,
    ) -> DbResult<Option<String>> {
        let db = inner.lock().await.db;
        let (conn, addr) = self.open_master(db).await?;
        let mut g = inner.lock().await;
        let old = std::mem::replace(&mut g.addr, addr.clone());
        g.conn.set(conn);
        g.db = db;
        broken.store(false, Ordering::SeqCst);
        Ok((old != addr).then_some(addr))
    }

    /// The master's replicas as the sentinels list them (`SENTINEL REPLICAS`): address and
    /// flags (`slave`, `s_down`, `disconnected`…).
    pub async fn replica_addrs(&self) -> DbResult<Vec<(String, Vec<String>)>> {
        self.master_addr().await?;
        let mut c = self
            .cached
            .lock()
            .await
            .clone()
            .ok_or_else(|| DbError::connection(trs!(DRIVERS_SENTINEL_UNREACHABLE)))?;
        let replicas: Value = timed(
            redis::cmd("SENTINEL")
                .arg("REPLICAS")
                .arg(&self.master_name)
                .query_async(&mut c),
        )
        .await?;
        Ok(list(&replicas)
            .iter()
            .filter_map(|r| Some((addr_of(r)?, flags_of(r))))
            .collect())
    }

    /// A connection to one data node (a replica), with the data nodes' login, TLS and SSH
    /// tunnel; gives up after a few seconds.
    pub async fn open_node(&self, addr: &str) -> DbResult<MultiplexedConnection> {
        let (host, port) = split_addr(addr)
            .ok_or_else(|| DbError::config(tr!(DRIVERS_WRONG_ADDRESS_ADDR, addr)))?;
        tokio::time::timeout(
            NODE_TIMEOUT,
            self.connector
                .open(&host, port, &self.connector.data_login, 0),
        )
        .await
        .unwrap_or_else(|_| {
            Err(DbError::connection(trs!(
                DRIVERS_NO_RESPONSE_WITHIN_3_SECONDS
            )))
        })
    }

    /// Master, replicas and sentinels, as the sentinels see them, with memory and keys of the
    /// data nodes. `current`: the master this connection uses.
    pub async fn nodes(&self, current: &str) -> DbResult<Vec<RedisNode>> {
        // Make sure a sentinel connection is cached.
        self.master_addr().await?;
        let mut c = self
            .cached
            .lock()
            .await
            .clone()
            .ok_or_else(|| DbError::connection(trs!(DRIVERS_SENTINEL_UNREACHABLE)))?;
        let name = &self.master_name;
        let (master, replicas, sentinels): (Value, Value, Value) = timed(
            redis::pipe()
                .cmd("SENTINEL")
                .arg("MASTER")
                .arg(name)
                .cmd("SENTINEL")
                .arg("REPLICAS")
                .arg(name)
                .cmd("SENTINEL")
                .arg("SENTINELS")
                .arg(name)
                .query_async(&mut c),
        )
        .await?;
        let asked = &self.sentinels[self.preferred.load(Ordering::Relaxed) % self.sentinels.len()];
        let mut nodes = Vec::new();
        let master = fields(&master);
        let master_addr = addr_of(&master);
        nodes.push(data_node("master", &master, None, current));
        for r in list(&replicas) {
            nodes.push(data_node("replica", &r, master_addr.clone(), current));
        }
        nodes.push(RedisNode {
            role: "sentinel".into(),
            address: join_addr(&asked.0, asked.1),
            link: "connected".into(),
            reachable: true,
            flags: vec![trs!(DRIVERS_USE_APP).into()],
            ..Default::default()
        });
        for s in list(&sentinels) {
            nodes.push(RedisNode {
                role: "sentinel".into(),
                address: addr_of(&s).unwrap_or_default(),
                link: link_of(&s),
                flags: flags_of(&s),
                reachable: true,
                ..Default::default()
            });
        }
        // Memory and keys of the data nodes.
        let infos = futures_util::future::join_all(nodes.iter().map(|n| async move {
            if n.role == "sentinel" {
                return None;
            }
            let (host, port) = split_addr(&n.address)?;
            let r = tokio::time::timeout(NODE_TIMEOUT, async {
                let mut c = self
                    .connector
                    .open(&host, port, &self.connector.data_login, 0)
                    .await?;
                timed(
                    redis::pipe()
                        .cmd("INFO")
                        .arg("memory")
                        .cmd("INFO")
                        .arg("keyspace")
                        .query_async::<(String, String)>(&mut c),
                )
                .await
            })
            .await
            .unwrap_or_else(|_| {
                Err(DbError::connection(trs!(
                    DRIVERS_NO_RESPONSE_WITHIN_3_SECONDS
                )))
            });
            Some(r)
        }))
        .await;
        for (n, info) in nodes.iter_mut().zip(infos) {
            match info {
                Some(Ok((memory, keyspace))) => {
                    n.reachable = true;
                    n.memory = memory
                        .lines()
                        .find_map(|l| l.trim().strip_prefix("used_memory:"))
                        .and_then(|v| v.parse().ok());
                    n.keys = parse_keyspace(&keyspace, 1).first().map(|d| d.keys);
                }
                Some(Err(e)) => {
                    n.reachable = false;
                    n.error = Some(e.message);
                }
                None => {}
            }
        }
        Ok(nodes)
    }
}

/// `SENTINEL MASTER` style reply (flat `[k, v, k, v…]` or a RESP3 map) → map.
fn fields(v: &Value) -> HashMap<String, String> {
    let text = |v: &Value| match v {
        Value::BulkString(b) => String::from_utf8_lossy(b).into_owned(),
        Value::SimpleString(s) => s.clone(),
        Value::Int(i) => i.to_string(),
        _ => String::new(),
    };
    match v {
        Value::Array(items) => items
            .chunks(2)
            .filter(|c| c.len() == 2)
            .map(|c| (text(&c[0]), text(&c[1])))
            .collect(),
        Value::Map(pairs) => pairs.iter().map(|(k, v)| (text(k), text(v))).collect(),
        _ => HashMap::new(),
    }
}

fn list(v: &Value) -> Vec<HashMap<String, String>> {
    match v {
        Value::Array(items) => items.iter().map(fields).collect(),
        _ => Vec::new(),
    }
}

fn addr_of(f: &HashMap<String, String>) -> Option<String> {
    Some(join_addr(f.get("ip")?, f.get("port")?.parse().ok()?))
}

fn flags_of(f: &HashMap<String, String>) -> Vec<String> {
    f.get("flags")
        .map(|s| {
            s.split(',')
                .filter(|x| !matches!(*x, "master" | "slave" | "sentinel"))
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

/// "connected", or what the sentinels think is wrong (`s_down`, `o_down`, `disconnected`).
fn link_of(f: &HashMap<String, String>) -> String {
    let flags = f.get("flags").map(String::as_str).unwrap_or("");
    if flags.contains("o_down") {
        "down".into()
    } else if flags.contains("s_down") {
        "pfail".into()
    } else if flags.contains("disconnected") {
        "disconnected".into()
    } else {
        "connected".into()
    }
}

fn data_node(
    role: &str,
    f: &HashMap<String, String>,
    master: Option<String>,
    current: &str,
) -> RedisNode {
    let address = addr_of(f).unwrap_or_default();
    let mut link = link_of(f);
    if role == "replica" && f.get("master-link-status").is_some_and(|s| s != "ok") {
        link = "disconnected".into();
    }
    RedisNode {
        role: role.into(),
        current: address == current,
        address,
        master,
        link,
        flags: flags_of(f),
        ..Default::default()
    }
}

// ---------------------------------------------------------------------------------------
// Watcher
// ---------------------------------------------------------------------------------------

#[derive(Default)]
struct Watch {
    members: Vec<Weak<Sentinel>>,
    running: bool,
}

fn watches() -> &'static Mutex<HashMap<String, Watch>> {
    static W: OnceLock<Mutex<HashMap<String, Watch>>> = OnceLock::new();
    W.get_or_init(Default::default)
}

/// Keeps one watcher per saved connection while any of its connections is open.
pub fn watch(s: &Arc<Sentinel>) {
    let id = s.connector.conn_id.clone();
    if id.is_empty() {
        return;
    }
    {
        let mut map = watches().lock().unwrap_or_else(|e| e.into_inner());
        let w = map.entry(id.clone()).or_default();
        w.members.retain(|m| m.strong_count() > 0);
        w.members.push(Arc::downgrade(s));
        if w.running {
            return;
        }
        w.running = true;
    }
    crate::i18n::spawn(async move {
        loop {
            tokio::time::sleep(WATCH_EVERY).await;
            let live = {
                let mut map = watches().lock().unwrap_or_else(|e| e.into_inner());
                let Some(w) = map.get_mut(&id) else { return };
                w.members.retain(|m| m.strong_count() > 0);
                match w.members.iter().find_map(Weak::upgrade) {
                    Some(s) => s,
                    None => {
                        map.remove(&id);
                        return;
                    }
                }
            };
            if let Ok((host, port)) = live.master_addr().await {
                note_master(&id, &live.master_name, &join_addr(&host, port));
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn symptoms() {
        assert!(failover_symptom(&DbError::connection("broken pipe")));
        assert!(failover_symptom(&DbError::query("x").with_code("READONLY")));
        assert!(!failover_symptom(
            &DbError::connection("x").with_code("WRONGPASS")
        ));
        assert!(!failover_symptom(&DbError::query("WRONGTYPE")));
    }

    #[test]
    fn switch_is_reported_once() {
        note_master("t-conn", "m", "10.0.0.1:6379");
        note_master("t-conn", "m", "10.0.0.1:6379");
        let before = masters().lock().unwrap().get("t-conn").cloned();
        assert_eq!(before.as_deref(), Some("10.0.0.1:6379"));
        note_master("t-conn", "m", "10.0.0.2:6379");
        assert_eq!(
            masters().lock().unwrap().get("t-conn").map(String::as_str),
            Some("10.0.0.2:6379")
        );
        // Connections that are not saved ("test connection") are not tracked.
        note_master("", "m", "x:1");
        assert!(!masters().lock().unwrap().contains_key(""));
    }

    #[test]
    fn sentinel_fields() {
        let v = Value::Array(vec![
            Value::BulkString(b"ip".to_vec()),
            Value::BulkString(b"127.0.0.1".to_vec()),
            Value::BulkString(b"port".to_vec()),
            Value::BulkString(b"6391".to_vec()),
            Value::BulkString(b"flags".to_vec()),
            Value::BulkString(b"slave,s_down".to_vec()),
        ]);
        let f = fields(&v);
        assert_eq!(addr_of(&f).as_deref(), Some("127.0.0.1:6391"));
        let n = data_node(
            "replica",
            &f,
            Some("127.0.0.1:6390".into()),
            "127.0.0.1:6390",
        );
        assert_eq!(n.link, "pfail");
        assert_eq!(n.flags, vec!["s_down".to_owned()]);
        assert!(!n.current);
    }
}
