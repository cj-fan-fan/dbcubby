//! Redis cluster, sentinel and key export / import.
//!
//! Each part runs only when its variable is set:
//!
//! ```sh
//! docker compose up -d redis redis-cluster redis-sentinel
//! TEST_REDIS_URL=redis://localhost:6379/15 \
//! TEST_REDIS_CLUSTER=redis://:dbclient@127.0.0.1:7001 \
//! TEST_REDIS_SENTINEL='redis-sentinel://:sentinelpw@127.0.0.1:26379,127.0.0.1:26380,127.0.0.1:26381/dbclient-master?password=dbclient' \
//!   cargo test --test redis_cluster
//! ```
//!
//! - `TEST_REDIS_CLUSTER`: one seed node (`redis://[user]:password@host:port`); the rest is
//!   discovered.
//! - `TEST_REDIS_SENTINEL`: `redis-sentinel://[:sentinel-password@]host:port[,host:port…]/
//!   master-name[?password=data-password&user=data-user]`.
//!
//! - `TEST_REDIS_CLUSTER_OWN`: like `TEST_REDIS_CLUSTER`, a cluster nobody else uses;
//!   tests empty it.
//! - `TEST_REDIS_CLUSTER_SPARE`: `host:port` of a node with cluster mode on that is in no cluster
//!   (same password as `TEST_REDIS_CLUSTER_OWN`); a test lets it join that cluster and leave.
//! - `TEST_REDIS_CLUSTER_HOSTNAMES`: like `TEST_REDIS_CLUSTER`, a cluster whose nodes announce a
//!   name and route by it (`cluster-announce-hostname`, `cluster-preferred-endpoint-type
//!   hostname`).
//! - `TEST_REDIS_CLUSTER_TLS`: like `TEST_REDIS_CLUSTER` (`redis://`), a cluster that speaks only
//!   TLS; the connection uses TLS without checking the certificate.
//! - `TEST_REDIS_CLUSTER_NOPASS`: like `TEST_REDIS_CLUSTER`, a cluster without a password whose
//!   nodes a test pauses for a few seconds (`CLIENT PAUSE … ALL`).
//! - `TEST_REDIS_OWN_URL`, `TEST_REDIS_SENTINEL_OWN` (like `TEST_REDIS_SENTINEL`) and
//!   `TEST_REDIS_CLUSTER_OWN`: one server, sentinels and a cluster nobody else uses; tests change
//!   their memory limit and accounts for a moment.
//!
//! Keys live under `dbclient-test:<random>:` and are deleted at the end, also after a failed
//! assertion. The failover test really fails the sentinel master over (the setup keeps
//! working: the sentinels know the new master).

#[path = "common/cluster.rs"]
mod lines;
#[path = "common/stranger.rs"]
mod stranger;

use std::panic::AssertUnwindSafe;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use db_client_lib::drivers::keyvalue::{KvBytes, Resp, ScanRequest, WriteOp};
use db_client_lib::drivers::redis::cluster::key_slot;
use db_client_lib::drivers::redis::dump::{Body, DumpMode, KeyRecord, Outcome};
use db_client_lib::drivers::redis::sentinel::{self, FailoverEvent};
use db_client_lib::drivers::{
    driver_for, AnyConnection, ConnectParams, DbKind, KeyValueConnection,
};
use db_client_lib::store::config::{
    ConnectionConfig, Environment, RedisMode, RedisTopology, SslMode,
};
use db_client_lib::transfer::job::{Decision, Job, Quiet};
use db_client_lib::transfer::redis::{self as redis_file, Conflict, RedisExport, RedisImport};
use futures_util::FutureExt;
use lines::Lines;
use redis::IntoConnectionInfo;

/// Cluster and sentinel tests share servers (and the failover changes the master): one at a time.
static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Tests that pause a node of `TEST_REDIS_CLUSTER_NOPASS`: one at a time (each times how long it
/// waits for one paused node).
static PAUSES: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn base_config(name: &str) -> ConnectionConfig {
    ConnectionConfig {
        id: format!("test-{}", uuid::Uuid::new_v4().simple()),
        name: name.into(),
        kind: DbKind::Redis,
        color: None,
        environment: Environment::Test,
        host: None,
        port: None,
        user: None,
        database: None,
        ssl_mode: Some(SslMode::Disable),
        save_password: false,
        show_system_databases: false,
        file_path: None,
        uri: None,
        auth_source: None,
        key_separator: None,
        ssh: None,
        tls: None,
        connect_timeout_secs: None,
        manual_commit: None,
        transaction_pool: None,
        redis: None,
    }
}

struct Target {
    cfg: ConnectionConfig,
    password: Option<String>,
    sentinel_password: Option<String>,
    db: u32,
}

fn url_target(var: &str, cluster: bool) -> Option<Target> {
    let url = std::env::var(var).ok().filter(|u| !u.is_empty())?;
    let info = url
        .as_str()
        .into_connection_info()
        .unwrap_or_else(|e| panic!("{var}: {e}"));
    let mut cfg = base_config(var);
    let (host, port) = match info.addr() {
        redis::ConnectionAddr::Tcp(h, p) => (h.clone(), *p),
        redis::ConnectionAddr::TcpTls { host, port, .. } => {
            cfg.ssl_mode = Some(SslMode::Require);
            (host.clone(), *port)
        }
        other => panic!("unsupported address {other:?}"),
    };
    let settings = info.redis_settings();
    cfg.user = settings.username().map(str::to_owned);
    if cluster {
        cfg.redis = Some(RedisTopology {
            mode: RedisMode::Cluster,
            nodes: vec![format!("{host}:{port}")],
            master_name: None,
        });
    } else {
        cfg.host = Some(host);
        cfg.port = Some(port);
        cfg.database = Some(settings.db().to_string());
    }
    Some(Target {
        cfg,
        password: settings.password().map(str::to_owned),
        sentinel_password: None,
        db: if cluster { 0 } else { settings.db() as u32 },
    })
}

fn sentinel_target() -> Option<Target> {
    sentinel_target_in("TEST_REDIS_SENTINEL")
}

/// `redis-sentinel://[:pw@]h:p,h:p/master?password=…&user=…` in variable `var`.
fn sentinel_target_in(var: &str) -> Option<Target> {
    let url = std::env::var(var)
        .ok()
        .filter(|u| !u.is_empty())?;
    let rest = url
        .strip_prefix("redis-sentinel://")
        .unwrap_or_else(|| panic!("{var} starts with redis-sentinel://"));
    let (rest, query) = rest.split_once('?').unwrap_or((rest, ""));
    let (auth, rest) = match rest.rsplit_once('@') {
        Some((a, r)) => (Some(a), r),
        None => (None, rest),
    };
    let (hosts, master) = rest
        .split_once('/')
        .unwrap_or_else(|| panic!("{var} needs /master-name"));
    let mut cfg = base_config("sentinel test");
    let mut password = None;
    for pair in query.split('&').filter(|p| !p.is_empty()) {
        match pair.split_once('=') {
            Some(("password", v)) => password = Some(v.to_owned()),
            Some(("user", v)) => cfg.user = Some(v.to_owned()),
            _ => panic!("unknown parameter {pair}"),
        }
    }
    cfg.redis = Some(RedisTopology {
        mode: RedisMode::Sentinel,
        nodes: hosts.split(',').map(str::to_owned).collect(),
        master_name: Some(master.to_owned()),
    });
    let sentinel_password = auth
        .map(|a| a.trim_start_matches(':').to_owned())
        .filter(|p| !p.is_empty());
    Some(Target {
        cfg,
        password,
        sentinel_password,
        db: 0,
    })
}

async fn connect(t: &Target) -> Arc<dyn KeyValueConnection> {
    match driver_for(DbKind::Redis)
        .connect(ConnectParams {
            config: &t.cfg,
            password: t.password.as_deref(),
            database: None,
            endpoint: None,
            tls_passphrase: None,
            found_rows: false,
            sentinel_password: t.sentinel_password.as_deref(),
        })
        .await
        .unwrap_or_else(|e| panic!("connect {}: {e:?}", t.cfg.name))
    {
        AnyConnection::KeyValue(c) => c,
        _ => panic!("not a key-value connection"),
    }
}

fn prefix() -> String {
    format!(
        "dbclient-test:{}:",
        &uuid::Uuid::new_v4().simple().to_string()[..8]
    )
}

async fn console(conn: &Arc<dyn KeyValueConnection>, db: u32, line: &str) -> Resp {
    conn.command(db, line)
        .await
        .unwrap_or_else(|e| panic!("{line}: {e:?}"))
        .reply
}

async fn scan_all(
    conn: &Arc<dyn KeyValueConnection>,
    db: u32,
    pattern: &str,
) -> Vec<db_client_lib::drivers::keyvalue::ScannedKey> {
    let mut out = Vec::new();
    let mut cursor: Option<String> = None;
    loop {
        let page = conn
            .scan(&ScanRequest {
                db,
                pattern: Some(pattern.to_owned()),
                cursor: cursor.clone(),
                count: 200,
            })
            .await
            .expect("scan");
        out.extend(page.keys);
        if page.cursor == "0" {
            return out;
        }
        cursor = Some(page.cursor);
    }
}

async fn cleanup(t: &Target, p: &str) {
    let conn = connect(t).await;
    let keys: Vec<KvBytes> = scan_all(&conn, t.db, &format!("{p}*"))
        .await
        .into_iter()
        .map(|k| k.key)
        .collect();
    for chunk in keys.chunks(500) {
        conn.write(
            t.db,
            &WriteOp::Delete {
                keys: chunk.to_vec(),
            },
        )
        .await
        .expect("cleanup");
    }
    assert!(
        scan_all(&conn, t.db, &format!("{p}*")).await.is_empty(),
        "keys left behind"
    );
}

/// Runs `body`, then deletes the prefix's keys (even after a panic).
async fn with_keys<F, Fut>(t: &Target, body: F)
where
    F: FnOnce(Arc<dyn KeyValueConnection>, String) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    let p = prefix();
    let conn = connect(t).await;
    let result = AssertUnwindSafe(body(conn, p.clone())).catch_unwind().await;
    cleanup(t, &p).await;
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}

/// A plain connection to one node, for setting the stage.
async fn raw(addr: &str, password: Option<&str>) -> redis::aio::MultiplexedConnection {
    let url = match password {
        Some(pw) => format!("redis://:{pw}@{addr}"),
        None => format!("redis://{addr}"),
    };
    redis::Client::open(url)
        .unwrap()
        .get_multiplexed_async_connection()
        .await
        .unwrap_or_else(|e| panic!("{addr}: {e}"))
}

// ---------------------------------------------------------------------------------------
// Cluster
// ---------------------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn cluster_discovers_nodes_and_merges_scan() {
    let Some(t) = url_target("TEST_REDIS_CLUSTER", true) else {
        return;
    };
    let _serial = SERIAL.lock().await;
    with_keys(&t, |conn, p| async move {
        assert!(conn.server_version().await.unwrap().contains("集群"));
        let nodes = conn.nodes().await.expect("nodes");
        let masters: Vec<_> = nodes.iter().filter(|n| n.role == "master").collect();
        assert_eq!(masters.len(), 3, "{nodes:#?}");
        assert_eq!(nodes.iter().filter(|n| n.role == "replica").count(), 3);
        assert_eq!(masters.iter().map(|n| n.slot_count).sum::<u32>(), 16384);
        assert!(
            masters
                .iter()
                .all(|n| n.memory.is_some() && n.link == "connected"),
            "{masters:#?}"
        );
        assert!(nodes
            .iter()
            .filter(|n| n.role == "replica")
            .all(|n| n.master.is_some()));

        // Keys spread over every master come back in one merged scan with slot and node.
        for i in 0..300 {
            console(&conn, 0, &format!("SET {p}k{i} v{i}")).await;
        }
        let keys = scan_all(&conn, 0, &format!("{p}*")).await;
        let mut names: Vec<String> = keys
            .iter()
            .map(|k| match &k.key {
                KvBytes::Text(s) => s.clone(),
                other => panic!("{other:?}"),
            })
            .collect();
        names.sort();
        names.dedup();
        assert_eq!(names.len(), 300);
        let mut seen_nodes = std::collections::HashSet::new();
        for k in &keys {
            let KvBytes::Text(name) = &k.key else {
                unreachable!()
            };
            assert_eq!(k.slot, Some(key_slot(name.as_bytes())), "{name}");
            seen_nodes.insert(k.node.clone().expect("node"));
        }
        assert_eq!(seen_nodes.len(), 3, "keys should land on all three masters");
        // Small pages: the cursor walks the masters one after another.
        let page = conn
            .scan(&ScanRequest {
                db: 0,
                pattern: Some(format!("{p}*")),
                cursor: None,
                count: 10,
            })
            .await
            .unwrap();
        assert_ne!(page.cursor, "0");

        // DBSIZE adds up every master; the tree shows db0 only.
        let Resp::Int { v } = console(&conn, 0, "DBSIZE").await else {
            panic!()
        };
        assert!(v.parse::<u64>().unwrap() >= 300);
        let dbs = conn.databases().await.unwrap();
        assert_eq!(dbs.len(), 1);
        assert!(dbs[0].keys >= 300);

        // The reply says which node answered.
        let reply = conn.command(0, &format!("GET {p}k7")).await.unwrap();
        let owner = conn
            .redis()
            .unwrap()
            .cluster()
            .unwrap()
            .owner_addr(key_slot(format!("{p}k7").as_bytes()));
        assert_eq!(reply.node, owner);
        assert!(matches!(reply.reply, Resp::Str { .. }), "{:?}", reply.reply);
        // SELECT 1 is refused readably.
        let Resp::Error { v } = console(&conn, 0, "SELECT 1").await else {
            panic!()
        };
        assert!(v.contains("db0"), "{v}");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn cluster_cross_slot_commands_explain_why() {
    let Some(t) = url_target("TEST_REDIS_CLUSTER", true) else {
        return;
    };
    let _serial = SERIAL.lock().await;
    with_keys(&t, |conn, p| async move {
        let (a, b) = (format!("{p}a"), format!("{p}b"));
        assert_ne!(key_slot(a.as_bytes()), key_slot(b.as_bytes()));
        let Resp::Error { v } = console(&conn, 0, &format!("MGET {a} {b}")).await else {
            panic!("expected an error")
        };
        assert!(v.contains("CROSSSLOT") && v.contains("hash tag"), "{v}");
        assert!(
            v.contains(&format!("slot {}", key_slot(a.as_bytes()))),
            "{v}"
        );
        // Same hash tag: same slot, the command runs.
        console(&conn, 0, &format!("MSET {p}{{u}}:x 1 {p}{{u}}:y 2")).await;
        let Resp::Array { items, .. } =
            console(&conn, 0, &format!("MGET {p}{{u}}:x {p}{{u}}:y")).await
        else {
            panic!()
        };
        assert_eq!(items.len(), 2);
        // Deleting keys on several nodes at once works (grouped per slot).
        console(&conn, 0, &format!("SET {a} 1")).await;
        console(&conn, 0, &format!("SET {b} 1")).await;
        conn.write(
            0,
            &WriteOp::Delete {
                keys: vec![KvBytes::text(&a), KvBytes::text(&b)],
            },
        )
        .await
        .unwrap();
        let Resp::Int { v } = console(&conn, 0, &format!("EXISTS {a}")).await else {
            panic!()
        };
        assert_eq!(v, "0");
        // Renaming across slots says why it cannot.
        console(&conn, 0, &format!("SET {a} 1")).await;
        let err = conn
            .write(
                0,
                &WriteOp::Rename {
                    key: KvBytes::text(&a),
                    new_key: KvBytes::text(&b),
                },
            )
            .await
            .unwrap_err();
        assert!(err.message.contains("slot"), "{err:?}");
    })
    .await;
}

/// Starts moving `slot` from `from` to `to` (both `host:port`) the way
/// `redis-cli --cluster reshard` does and migrates its keys, but leaves the slot
/// `MIGRATING` / `IMPORTING`: the old owner answers `ASK` for the moved keys.
async fn move_slot(slot: u16, from: &str, to: &str, password: &str) {
    let mut src = raw(from, Some(password)).await;
    let mut dst = raw(to, Some(password)).await;
    let src_id: String = redis::cmd("CLUSTER")
        .arg("MYID")
        .query_async(&mut src)
        .await
        .unwrap();
    let dst_id: String = redis::cmd("CLUSTER")
        .arg("MYID")
        .query_async(&mut dst)
        .await
        .unwrap();
    let _: () = redis::cmd("CLUSTER")
        .arg("SETSLOT")
        .arg(slot)
        .arg("IMPORTING")
        .arg(&src_id)
        .query_async(&mut dst)
        .await
        .unwrap();
    let _: () = redis::cmd("CLUSTER")
        .arg("SETSLOT")
        .arg(slot)
        .arg("MIGRATING")
        .arg(&dst_id)
        .query_async(&mut src)
        .await
        .unwrap();
    let (host, port) = to.rsplit_once(':').unwrap();
    loop {
        let keys: Vec<Vec<u8>> = redis::cmd("CLUSTER")
            .arg("GETKEYSINSLOT")
            .arg(slot)
            .arg(100)
            .query_async(&mut src)
            .await
            .unwrap();
        if keys.is_empty() {
            break;
        }
        let _: () = redis::cmd("MIGRATE")
            .arg(host)
            .arg(port)
            .arg("")
            .arg(0)
            .arg(5000)
            .arg("AUTH")
            .arg(password)
            .arg("KEYS")
            .arg(&keys)
            .query_async(&mut src)
            .await
            .unwrap();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn cluster_follows_ask_and_moved() {
    let Some(t) = url_target("TEST_REDIS_CLUSTER", true) else {
        return;
    };
    let _serial = SERIAL.lock().await;
    let password = t.password.clone().unwrap_or_default();
    with_keys(&t, |conn, p| async move {
        let rc = conn.redis().unwrap();
        let cl = rc.cluster().unwrap().clone();
        let key = format!("{p}moving");
        let slot = key_slot(key.as_bytes());
        console(&conn, 0, &format!("SET {key} before")).await;
        let from = cl.owner_addr(slot).unwrap();
        let masters = cl.masters();
        let to = masters.iter().find(|m| **m != from).unwrap().clone();

        let restore = |from: String, to: String, password: String, all: Vec<String>| async move {
            // Put the slot back where it was, from whatever state a failed assertion left.
            restore_slot(slot, &from, &to, &password, &all).await;
        };
        let all: Vec<String> = masters
            .iter()
            .cloned()
            .chain(replicas(&conn).await)
            .collect();
        let result = AssertUnwindSafe(async {
            // Half-way: the key is on `to`, `from` answers ASK.
            move_slot(slot, &from, &to, &password).await;
            let asked = cl.asked.load(std::sync::atomic::Ordering::SeqCst);
            let Resp::Str { .. } = console(&conn, 0, &format!("GET {key}")).await else {
                panic!("GET during migration")
            };
            assert!(
                cl.asked.load(std::sync::atomic::Ordering::SeqCst) > asked,
                "ASK not followed"
            );
            // The key viewer's reads take the same path.
            let info = conn
                .key_info(0, &KvBytes::text(&key))
                .await
                .expect("key info during migration");
            assert_eq!(info.key_type, "string");

            // Done: the slot belongs to `to`; our map still says `from`, which answers MOVED.
            for addr in &all {
                let mut c = raw(addr, Some(&password)).await;
                let to_id: String = {
                    let mut d = raw(&to, Some(&password)).await;
                    redis::cmd("CLUSTER")
                        .arg("MYID")
                        .query_async(&mut d)
                        .await
                        .unwrap()
                };
                let _: () = redis::cmd("CLUSTER")
                    .arg("SETSLOT")
                    .arg(slot)
                    .arg("NODE")
                    .arg(&to_id)
                    .query_async(&mut c)
                    .await
                    .unwrap_or(());
            }
            let moved = cl.moved.load(std::sync::atomic::Ordering::SeqCst);
            assert_eq!(
                cl.owner_addr(slot).as_deref(),
                Some(from.as_str()),
                "the map should still be stale"
            );
            console(&conn, 0, &format!("SET {key} after")).await;
            assert!(
                cl.moved.load(std::sync::atomic::Ordering::SeqCst) > moved,
                "MOVED not followed"
            );
            let Resp::Str {
                v: KvBytes::Text(v),
            } = console(&conn, 0, &format!("GET {key}")).await
            else {
                panic!()
            };
            assert_eq!(v, "after");
            // The map learned the new owner.
            let deadline = Instant::now() + Duration::from_secs(5);
            while cl.owner_addr(slot).as_deref() != Some(to.as_str()) {
                assert!(Instant::now() < deadline, "slot map not refreshed");
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            let reply = conn.command(0, &format!("GET {key}")).await.unwrap();
            assert_eq!(reply.node.as_deref(), Some(to.as_str()));
        })
        .catch_unwind()
        .await;
        restore(from, to, password, all).await;
        if let Err(panic) = result {
            std::panic::resume_unwind(panic);
        }
    })
    .await;
}

/// Gives `slot` back to `owner`: keys moved over from `other`, every node told.
async fn restore_slot(slot: u16, owner: &str, other: &str, password: &str, all: &[String]) {
    let mut own = raw(owner, Some(password)).await;
    let mut oth = raw(other, Some(password)).await;
    let own_id: String = redis::cmd("CLUSTER")
        .arg("MYID")
        .query_async(&mut own)
        .await
        .unwrap();
    let oth_id: String = redis::cmd("CLUSTER")
        .arg("MYID")
        .query_async(&mut oth)
        .await
        .unwrap();
    // Errors are fine here: the state may be any step of the move.
    // Half-way, `owner` still has the slot and would send every key it is given to the other one.
    let _: redis::RedisResult<()> = redis::cmd("CLUSTER").arg("SETSLOT").arg(slot).arg("STABLE").query_async(&mut own).await;
    let _: redis::RedisResult<()> = redis::cmd("CLUSTER")
        .arg("SETSLOT")
        .arg(slot)
        .arg("IMPORTING")
        .arg(&oth_id)
        .query_async(&mut own)
        .await;
    let _: redis::RedisResult<()> = redis::cmd("CLUSTER")
        .arg("SETSLOT")
        .arg(slot)
        .arg("MIGRATING")
        .arg(&own_id)
        .query_async(&mut oth)
        .await;
    let (host, port) = owner.rsplit_once(':').unwrap();
    loop {
        let keys: Vec<Vec<u8>> = redis::cmd("CLUSTER")
            .arg("GETKEYSINSLOT")
            .arg(slot)
            .arg(100)
            .query_async(&mut oth)
            .await
            .unwrap();
        if keys.is_empty() {
            break;
        }
        let _: () = redis::cmd("MIGRATE")
            .arg(host)
            .arg(port)
            .arg("")
            .arg(0)
            .arg(5000)
            .arg("AUTH")
            .arg(password)
            .arg("KEYS")
            .arg(&keys)
            .query_async(&mut oth)
            .await
            .unwrap();
    }
    for addr in all {
        let mut c = raw(addr, Some(password)).await;
        let _: redis::RedisResult<()> = redis::cmd("CLUSTER")
            .arg("SETSLOT")
            .arg(slot)
            .arg("NODE")
            .arg(&own_id)
            .query_async(&mut c)
            .await;
    }
    // Nothing left half-way.
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let text: String = redis::cmd("CLUSTER")
            .arg("NODES")
            .query_async(&mut own)
            .await
            .unwrap();
        if !text.contains(&format!("[{slot}-")) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "slot {slot} still migrating: {text}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

async fn replicas(conn: &Arc<dyn KeyValueConnection>) -> Vec<String> {
    conn.nodes()
        .await
        .unwrap()
        .into_iter()
        .filter(|n| n.role == "replica")
        .map(|n| n.address)
        .collect()
}

// ---- A change goes out once (1.18.0) ----------------------------------------------------------

/// A connection over a line to each node.
struct Lined {
    lines: Lines,
    conn: Arc<dyn KeyValueConnection>,
    password: String,
    target: Target,
}

impl Lined {
    async fn to(t: &Target) -> Lined {
        let node = &t.cfg.redis.as_ref().unwrap().nodes[0];
        let password = t.password.clone().unwrap_or_default();
        let lines = Lines::to(&format!("redis://:{password}@{node}")).await;
        let mut cfg = t.cfg.clone();
        let seed: u16 = node.rsplit_once(':').unwrap().1.parse().unwrap();
        cfg.redis.as_mut().unwrap().nodes = vec![format!("127.0.0.1:{}", lines.port(seed))];
        let target = Target { cfg, password: t.password.clone(), sentinel_password: None, db: 0 };
        let conn = connect(&target).await;
        let me = Lined { lines, conn, password, target };
        me.touch_every_master().await;
        me
    }

    fn cluster(&self) -> Arc<db_client_lib::drivers::redis::cluster::Cluster> {
        self.conn.redis().unwrap().cluster().unwrap().clone()
    }

    /// So that there is a connection to each.
    async fn touch_every_master(&self) {
        console(&self.conn, 0, "DBSIZE").await;
        self.lines.forget();
    }

    /// The port of the node that serves `key`, by the app's map.
    fn node(&self, key: &str) -> u16 {
        self.lines.node(&self.cluster().owner_addr(key_slot(key.as_bytes())).unwrap())
    }

    /// Every connection ends, and the app has seen it, as after hours of doing nothing.
    async fn idle(&self) {
        self.lines.cut();
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    async fn at(&self, node: u16) -> redis::aio::MultiplexedConnection {
        raw(&format!("127.0.0.1:{node}"), Some(&self.password)).await
    }

    /// `node` takes over from its master.
    async fn fail_over(&self, node: u16) {
        let mut c = self.at(node).await;
        let deadline = Instant::now() + Duration::from_secs(30);
        let mut told: Option<Instant> = None;
        loop {
            let role: String = redis::cmd("INFO").arg("replication").query_async(&mut c).await.unwrap();
            if role.contains("role:master") && !role.contains("connected_slaves:0") && self.settled(&mut c).await {
                break;
            }
            assert!(Instant::now() < deadline, "{node} didn't take over: {role}");
            // Told again too early, it starts from the beginning.
            if role.contains("master_link_status:up") && told.is_none_or(|t| t.elapsed() > Duration::from_secs(6)) {
                told = Some(Instant::now());
                let _: redis::RedisResult<()> = redis::cmd("CLUSTER").arg("FAILOVER").query_async(&mut c).await;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }

    /// Whether every node has heard who is a master and who isn't: the old one goes on being
    /// called a master, one without slots, for a moment.
    async fn settled(&self, c: &mut redis::aio::MultiplexedConnection) -> bool {
        let nodes = |text: String| text.lines().map(|l| l.split_whitespace().map(str::to_owned).collect::<Vec<_>>()).collect::<Vec<_>>();
        let all = nodes(redis::cmd("CLUSTER").arg("NODES").query_async(c).await.unwrap());
        for node in &all {
            let mut c = raw(node[1].split('@').next().unwrap(), Some(&self.password)).await;
            let seen = nodes(redis::cmd("CLUSTER").arg("NODES").query_async(&mut c).await.unwrap());
            if seen.iter().any(|n| n[2].contains("master") && n.len() < 9) {
                return false;
            }
        }
        true
    }

    /// `slot` belongs to `to` on every node; the app's map isn't told.
    async fn give(&self, slot: u16, to: u16) {
        let mut d = self.at(to).await;
        let id: String = redis::cmd("CLUSTER").arg("MYID").query_async(&mut d).await.unwrap();
        let text: String = redis::cmd("CLUSTER").arg("NODES").query_async(&mut d).await.unwrap();
        for line in text.lines() {
            let addr = line.split_whitespace().nth(1).unwrap().split('@').next().unwrap();
            let mut c = raw(addr, Some(&self.password)).await;
            let _: redis::RedisResult<()> = redis::cmd("CLUSTER").arg("SETSLOT").arg(slot).arg("NODE").arg(&id).query_async(&mut c).await;
        }
    }
}

/// The port of a replica of the master at port `home`.
async fn replica_of(direct: &Arc<dyn KeyValueConnection>, home: u16) -> u16 {
    let nodes = direct.nodes().await.unwrap();
    let replica = nodes.iter().find(|n| n.master.as_deref() == Some(&format!("127.0.0.1:{home}"))).expect("a replica");
    replica.address.rsplit_once(':').unwrap().1.parse().unwrap()
}

/// The ways a change goes to a cluster: (what is seen of it on the line, the change).
fn changes(k: &str) -> Vec<(String, Change)> {
    let text = |s: &str| KvBytes::text(s);
    let push = WriteOp::ListPush { key: text(&format!("{k}:grid")), values: vec![text("v")], head: false };
    // In a MULTI.
    let add = WriteOp::HashSet { key: text(&format!("{k}:multi")), field: text("f"), value: text("v"), old_field: Some(text("old")) };
    vec![
        (format!("INCR {k}:n"), Change::Line(format!("INCR {k}:n"))),
        ("EVAL".into(), Change::Line(format!("EVAL \"return redis.call('INCR', KEYS[1])\" 1 {k}:eval"))),
        (format!("RPUSH {k}:grid"), Change::Grid(push)),
        ("EXEC".into(), Change::Grid(add)),
    ]
}

enum Change {
    Line(String),
    Grid(WriteOp),
}

impl Change {
    async fn run(&self, conn: &Arc<dyn KeyValueConnection>) -> db_client_lib::error::DbResult<()> {
        match self {
            Change::Line(l) => match conn.command(0, l).await?.reply {
                Resp::Error { v } => Err(db_client_lib::error::DbError::query(v)),
                _ => Ok(()),
            },
            Change::Grid(op) => conn.write(0, op).await,
        }
    }
}

/// How often each of [`changes`] was done.
async fn done(conn: &Arc<dyn KeyValueConnection>, k: &str) -> Vec<String> {
    let mut out = Vec::new();
    for q in [format!("GET {k}:n"), format!("GET {k}:eval"), format!("LLEN {k}:grid"), format!("HLEN {k}:multi")] {
        out.push(value(conn, &q).await);
    }
    out
}

/// The line broke after a change went out. It is never sent again: the server may
/// have done it. What only reads is. Up to 1.17.0 both were, and one approval could add twice.
#[tokio::test(flavor = "multi_thread")]
async fn cluster_changes_are_never_sent_again() {
    let Some(t) = url_target("TEST_REDIS_CLUSTER", true) else {
        return;
    };
    let _serial = SERIAL.lock().await;
    let t = &t;
    with_keys(t, |direct, p| async move {
        let l = Lined::to(t).await;
        let k = format!("{p}once");
        for (seen, change) in changes(&k) {
            l.lines.plan().cut_after = Some(seen.clone());
            let e = change.run(&l.conn).await.expect_err(&seen);
            assert_eq!(e.kind, db_client_lib::error::ErrorKind::Connection, "{seen}: {e:?}");
            assert!(!e.was_not_done(), "{seen}: it may have been done. {e:?}");
            assert_eq!(l.lines.count(&seen), 1, "{seen}: sent {:?}", l.lines.plan().sent);
            l.lines.forget();
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(done(&direct, &k).await, ["1", "1", "1", "1"], "done, and once each");

        // On a named node, and without a key: like that before.
        let node = l.node(&format!("{k}:n"));
        for line in [format!("@127.0.0.1:{} INCR {k}:n", l.lines.port(node)), format!("PUBLISH {k} x")] {
            let seen = line.split(' ').find(|w| w.len() > 3 && !w.starts_with('@')).unwrap().to_owned();
            l.lines.plan().cut_after = Some(seen.clone());
            let e = l.conn.command(0, &line).await.expect_err(&line);
            assert!(!e.was_not_done() && l.lines.count(&seen) == 1, "{line}: {e:?}");
            l.lines.forget();
        }
        assert_eq!(value(&direct, &format!("GET {k}:n")).await, "2");

        // Reading is sent again: in the console (known to read, or by what the server says of the
        // command), and in the key viewer.
        for line in [format!("GET {k}:n"), format!("LPOS {k}:grid v")] {
            l.lines.plan().cut_after = Some(line.clone());
            l.conn.command(0, &line).await.unwrap_or_else(|e| panic!("{line}: {e:?}"));
            assert_eq!(l.lines.count(&line), 2, "{line}");
            l.lines.forget();
        }
        l.lines.plan().cut_after = Some("TYPE".into());
        assert_eq!(l.conn.key_info(0, &KvBytes::text(format!("{k}:grid"))).await.unwrap().key_type, "list");
        assert_eq!(l.lines.count("TYPE"), 2);

        // The cluster asks to come again in a moment, the second one since Redis 8.4.
        for says in ["-TRYAGAIN Multiple keys request during rehashing of slot\r\n", "-TRYAGAIN Slot is being trimmed\r\n"] {
            console(&direct, 0, &format!("SET {k}:n 0")).await;
            l.lines.forget();
            l.lines.plan().answer = Some((format!("INCR {k}:n"), says));
            assert_eq!(value(&l.conn, &format!("INCR {k}:n")).await, "1", "{says}");
            assert_eq!(l.lines.count(&format!("INCR {k}:n")), 2, "{says}");
        }

        // An error of a script's own isn't the cluster's: what it did before stays done, once.
        for name in ["TRYAGAIN later", "MOVED 1 127.0.0.1:1", "ASK 1 127.0.0.1:1", "CLUSTERDOWN x"] {
            console(&direct, 0, &format!("SET {k}:n 0")).await;
            let line = format!("EVAL \"redis.call('INCR', KEYS[1]) return redis.error_reply('{name}')\" 1 {k}:n");
            let Resp::Error { v } = console(&l.conn, 0, &line).await else { panic!("{name}") };
            assert!(v.contains(name.split(' ').next().unwrap()), "{v}");
            assert_eq!(value(&direct, &format!("GET {k}:n")).await, "1", "{name}");
        }
    })
    .await;
}

/// What a command answers; "0" for nothing.
async fn value(conn: &Arc<dyn KeyValueConnection>, line: &str) -> String {
    match console(conn, 0, line).await {
        Resp::Str { v: KvBytes::Text(v) } | Resp::Int { v } => v,
        Resp::Nil => "0".into(),
        other => panic!("{line}: {other:?}"),
    }
}

/// The nodes closed their connections while nobody used them: the first change after that still
/// works, wherever it goes, and is done once.
#[tokio::test(flavor = "multi_thread")]
async fn cluster_changes_after_the_nodes_closed_their_connections() {
    let Some(t) = url_target("TEST_REDIS_CLUSTER", true) else {
        return;
    };
    let _serial = SERIAL.lock().await;
    let t = &t;
    with_keys(t, |direct, p| async move {
        let l = Lined::to(t).await;
        let k = format!("{p}idle");
        for seen_by_the_app in [true, false] {
            let _ = l.conn.write(0, &WriteOp::Delete { keys: vec![KvBytes::text(format!("{k}:multi"))] }).await;
            for (seen, change) in changes(&k) {
                l.lines.cut();
                if seen_by_the_app {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                change.run(&l.conn).await.unwrap_or_else(|e| panic!("{seen}: {e:?}"));
                assert_eq!(l.lines.count(&seen), 1, "{seen}");
                l.lines.forget();
            }
        }
        assert_eq!(done(&direct, &k).await, ["2", "2", "2", "1"]);

        let port = l.lines.port(l.node(&format!("{k}:n")));
        for line in [format!("@127.0.0.1:{port} INCR {k}:n"), format!("PUBLISH {k} x"), "DBSIZE".into()] {
            l.idle().await;
            l.conn.command(0, &line).await.unwrap_or_else(|e| panic!("{line}: {e:?}"));
        }
        assert_eq!(value(&direct, &format!("GET {k}:n")).await, "3");
        l.idle().await;
        let rec = KeyRecord { key: format!("{k}:rec").into_bytes(), key_type: "list".into(), ttl_ms: -1, body: Body::List(vec![b"a".to_vec()]) };
        assert_eq!(l.conn.restore_keys(0, &[rec], false).await.unwrap(), [Outcome::Written]);

        // Not there at all: nothing was sent, and the error says so.
        l.lines.forget();
        let node = l.node(&format!("{k}:n"));
        l.lines.plan().away.insert(node);
        l.idle().await;
        let e = l.conn.command(0, &format!("INCR {k}:n")).await.unwrap_err();
        assert!(e.was_not_done() && e.kind == db_client_lib::error::ErrorKind::Connection, "{e:?}");
        assert_eq!(l.lines.count("INCR"), 0);
    })
    .await;
}

/// A slot moved to another node: the change goes there once, whatever became of the connection to
/// that node meanwhile, and a MULTI goes there too (it failed up to 1.17.0).
#[tokio::test(flavor = "multi_thread")]
async fn cluster_changes_follow_a_slot_that_moved() {
    let Some(t) = url_target("TEST_REDIS_CLUSTER", true) else {
        return;
    };
    let _serial = SERIAL.lock().await;
    let t = &t;
    with_keys(t, |direct, p| async move {
        let l = Lined::to(t).await;
        let k = format!("{p}{{move}}");
        let slot = key_slot(k.as_bytes());
        for (_, change) in changes(&k) {
            change.run(&direct).await.unwrap();
        }
        let home = l.node(&k);
        let masters: Vec<u16> = l.cluster().masters().iter().map(|a| l.lines.node(a)).collect();
        let other = *masters.iter().find(|m| **m != home).unwrap();
        let addr = |n: u16| format!("127.0.0.1:{n}");
        let all: Vec<String> = masters.iter().map(|m| addr(*m)).chain(replicas(&direct).await).collect();
        let result = AssertUnwindSafe(async {
            let (mut from, mut to) = (home, other);
            let mut times = 1;
            // With the connections still there, and closed by the nodes meanwhile.
            for idle in [false, true] {
                // One for each change: whoever followed a slot once knows where it is.
                let mut apps = Vec::new();
                for (seen, change) in changes(&k) {
                    apps.push((Lined::to(t).await, seen, change));
                }
                // Half-way: the keys are at `to`, `from` says ASK. A MULTI can't follow that.
                move_slot(slot, &addr(from), &addr(to), &l.password).await;
                for (l, seen, change) in &apps {
                    if idle {
                        l.idle().await;
                    }
                    let what = format!("{seen}, ASK, idle: {idle}");
                    let r = change.run(&l.conn).await;
                    if seen == "EXEC" {
                        let e = r.expect_err(&what);
                        assert_ne!(e.kind, db_client_lib::error::ErrorKind::Connection, "{what}: {e:?}");
                    } else {
                        r.unwrap_or_else(|e| panic!("{what}: {e:?}"));
                        assert_eq!((l.lines.count(&format!("{from} {seen}")), l.lines.count(&format!("{to} {seen}"))), (1, 1), "{what}");
                    }
                    l.lines.forget();
                }
                // Done: `from` says MOVED.
                l.give(slot, to).await;
                for (l, seen, change) in &apps {
                    if idle {
                        l.idle().await;
                    }
                    let what = format!("{seen}, MOVED, idle: {idle}");
                    change.run(&l.conn).await.unwrap_or_else(|e| panic!("{what}: {e:?}"));
                    assert_eq!((l.lines.count(&format!("{from} {seen}")), l.lines.count(&format!("{to} {seen}"))), (1, 1), "{what}");
                }
                times += 2;
                let n = times.to_string();
                assert_eq!(done(&direct, &k).await, [n.as_str(), &n, &n, "1"]);

                // Cut at the new node, after the change went there: not sent again.
                let l = Lined::to(t).await;
                move_slot(slot, &addr(to), &addr(from), &l.password).await;
                l.give(slot, from).await;
                l.lines.plan().cut_after = Some(format!("{from} INCR"));
                let e = l.conn.command(0, &format!("INCR {k}:n")).await.unwrap_err();
                assert!(!e.was_not_done(), "{e:?}");
                assert_eq!((l.lines.count(&format!("{to} INCR")), l.lines.count(&format!("{from} INCR"))), (1, 1));
                tokio::time::sleep(Duration::from_millis(50)).await;
                assert_eq!(value(&direct, &format!("GET {k}:n")).await, (times + 1).to_string());
                console(&direct, 0, &format!("DECR {k}:n")).await;
                move_slot(slot, &addr(from), &addr(to), &l.password).await;
                l.give(slot, to).await;
                (from, to) = (to, from);
            }
        })
        .catch_unwind()
        .await;
        restore_slot(slot, &addr(home), &addr(other), &l.password, &all).await;
        if let Err(panic) = result {
            std::panic::resume_unwind(panic);
        }
    })
    .await;
}

/// Stopped while it is asked whether the node is there (at first, after MOVED, after ASK): the
/// change isn't sent any more.
#[tokio::test(flavor = "multi_thread")]
async fn cluster_changes_stopped_on_the_way_are_not_sent() {
    let Some(t) = url_target("TEST_REDIS_CLUSTER", true) else {
        return;
    };
    let _serial = SERIAL.lock().await;
    let t = &t;
    with_keys(t, |direct, p| async move {
        let k = format!("{p}{{halt}}");
        let slot = key_slot(k.as_bytes());
        console(&direct, 0, &format!("SET {k}:n 0")).await;
        let l = Lined::to(t).await;
        let home = l.node(&k);
        let masters: Vec<u16> = l.cluster().masters().iter().map(|a| l.lines.node(a)).collect();
        let other = *masters.iter().find(|m| **m != home).unwrap();
        let addr = |n: u16| format!("127.0.0.1:{n}");
        let all: Vec<String> = masters.iter().map(|m| addr(*m)).chain(replicas(&direct).await).collect();
        let stopped_at = |l: Lined, node: u16| {
            let (direct, k) = (direct.clone(), k.clone());
            async move {
                let conn = l.conn.clone();
                l.lines.plan().before = Some((
                    format!("{node} PING"),
                    Box::new(move || {
                        let conn = conn.clone();
                        Box::pin(async move { conn.halt() })
                    }),
                ));
                let e = l.conn.command(0, &format!("INCR {k}:n")).await.unwrap_err();
                assert!(l.lines.plan().before.is_none(), "never asked {node}");
                assert!(e.was_not_done() && e.code.as_deref() == Some("CANCELLED"), "{e:?}");
                assert_eq!(l.lines.count(&format!("{node} INCR")), 0);
                let e = l.conn.command(0, &format!("INCR {k}:n")).await.unwrap_err();
                assert!(e.was_not_done(), "{e:?}");
                assert_eq!(value(&direct, &format!("GET {k}:n")).await, "0");
            }
        };
        let result = AssertUnwindSafe(async {
            let (asked, moved) = (Lined::to(t).await, Lined::to(t).await);
            stopped_at(l, home).await;
            move_slot(slot, &addr(home), &addr(other), &asked.password).await;
            stopped_at(asked, other).await;
            moved.give(slot, other).await;
            stopped_at(moved, other).await;
        })
        .catch_unwind()
        .await;
        restore_slot(slot, &addr(home), &addr(other), t.password.as_deref().unwrap_or_default(), &all).await;
        if let Err(panic) = result {
            std::panic::resume_unwind(panic);
        }
    })
    .await;
}

/// The key's node became a replica, or is gone: the change goes to the new one, once.
#[tokio::test(flavor = "multi_thread")]
async fn cluster_changes_follow_a_failover() {
    let Some(t) = url_target("TEST_REDIS_CLUSTER", true) else {
        return;
    };
    let _serial = SERIAL.lock().await;
    let t = &t;
    with_keys(t, |direct, p| async move {
        let k = format!("{p}{{over}}");
        let l = Lined::to(t).await;
        let home = l.node(&k);
        let replica = replica_of(&direct, home).await;
        let result = AssertUnwindSafe(async {
            let (mut from, mut to) = (home, replica);
            let mut times = 0;
            for gone in [false, true] {
                let mut apps = Vec::new();
                for (seen, change) in changes(&k) {
                    apps.push((Lined::to(t).await, seen, change));
                }
                l.fail_over(to).await;
                times += 1;
                for (l, seen, change) in &apps {
                    if gone {
                        l.lines.plan().away.insert(from);
                    }
                    l.idle().await;
                    let what = format!("{seen}, the old one gone: {gone}");
                    change.run(&l.conn).await.unwrap_or_else(|e| panic!("{what}: {e:?}"));
                    assert_eq!((l.lines.count(&format!("{from} {seen}")), l.lines.count(&format!("{to} {seen}"))), (usize::from(!gone), 1), "{what}");
                }
                let n = times.to_string();
                assert_eq!(done(&connect(t).await, &k).await, [n.as_str(), &n, &n, "1"]);
                (from, to) = (to, from);
            }
        })
        .catch_unwind()
        .await;
        l.fail_over(home).await;
        if let Err(panic) = result {
            std::panic::resume_unwind(panic);
        }
    })
    .await;
}

/// Paging through the keys (the tree's “load more”, scan_keys, 查找): the cursor names the nodes. It
/// goes on after the nodes closed their connections, and says to begin again when a node in it
/// isn't a master any more: then beginning again gives every key. A node only the cursor knows is
/// never connected to: until 1.18.0 it got the connection's password.
#[tokio::test(flavor = "multi_thread")]
async fn cluster_scan_asks_only_the_cluster_s_masters() {
    let Some(t) = url_target("TEST_REDIS_CLUSTER", true) else {
        return;
    };
    let _serial = SERIAL.lock().await;
    let t = &t;
    with_keys(t, |direct, p| async move {
        const KEYS: usize = 900;
        for i in 0..KEYS {
            console(&direct, 0, &format!("SET {p}{i} 1")).await;
        }
        let pattern = format!("{p}*");
        let page = |conn: Arc<dyn KeyValueConnection>, cursor: Option<String>| {
            let pattern = Some(pattern.clone());
            async move { conn.scan(&ScanRequest { db: 0, pattern, cursor, count: 30 }).await }
        };
        let again = |e: db_client_lib::error::DbError, what: &str| assert!(e.message.contains("请从头重新扫描"), "{what}: {e:?}");
        // All keys, each with its type, and only once.
        let whole = |conn: Arc<dyn KeyValueConnection>, what: String| {
            let pattern = pattern.clone();
            async move {
                let keys = scan_all(&conn, 0, &pattern).await;
                let names: std::collections::HashSet<String> = keys.iter().map(|k| k.key.to_vec().unwrap()).map(|k| String::from_utf8(k).unwrap()).collect();
                assert_eq!((keys.len(), names.len()), (KEYS, KEYS), "{what}");
                assert!(keys.iter().all(|k| k.key_type == "string"), "{what}: a type is missing");
            }
        };

        let l = Lined::to(t).await;
        let there = stranger::Stranger::open().await;
        let first = page(l.conn.clone(), None).await.unwrap().cursor;
        assert_eq!(first.matches('=').count(), 3, "{first}");
        let home = l.node(&p);
        let replica = replica_of(&direct, home).await;
        let mine = format!("127.0.0.1:{}", l.lines.port(home));
        for cursor in [
            format!("{}=0", there.addr),
            format!("{first}|{}=0", there.addr),
            format!("127.0.0.1:{}=0", l.lines.port(replica)),
            format!("{mine}=0|{mine}=0"),
            format!("{mine}=1 COUNT 9"),
            format!("{mine}="),
            mine.clone(),
        ] {
            again(page(l.conn.clone(), Some(cursor.clone())).await.unwrap_err(), &cursor);
            there.assert_unvisited(&cursor, &l.password);
        }

        // Nobody used the app for hours, or the network was gone for a moment.
        l.idle().await;
        let second = page(l.conn.clone(), Some(first)).await.unwrap_or_else(|e| panic!("after the lines were cut: {e:?}"));
        assert!(!second.keys.is_empty());
        l.idle().await;
        whole(l.conn.clone(), "after the lines were cut".into()).await;

        let result = AssertUnwindSafe(async {
            let (mut from, mut to) = (home, replica);
            for gone in [false, true] {
                // One app in the middle of the keys, one that hasn't begun; neither is told.
                let (middle, new) = (Lined::to(t).await, Lined::to(t).await);
                let late = connect(&middle.target).await;
                let cursor = page(middle.conn.clone(), None).await.unwrap().cursor;
                l.fail_over(to).await;
                for app in [&middle, &new] {
                    if gone {
                        app.lines.plan().away.insert(from);
                        app.idle().await;
                    }
                }
                let what = format!("the old one gone: {gone}");
                // A cursor with a master the app hasn't heard of yet: it asks the cluster first.
                let news = page(connect(&middle.target).await, None).await.unwrap().cursor;
                assert!(news.contains(&format!(":{}=", middle.lines.port(to))), "{what}: {news}");
                page(late, Some(news)).await.unwrap_or_else(|e| panic!("{what}, a new master: {e:?}"));
                again(page(middle.conn.clone(), Some(cursor)).await.expect_err(&what), &what);
                whole(middle.conn.clone(), what.clone()).await;
                whole(new.conn.clone(), what).await;
                (from, to) = (to, from);
            }
        })
        .catch_unwind()
        .await;
        l.fail_over(home).await;
        if let Err(panic) = result {
            std::panic::resume_unwind(panic);
        }
    })
    .await;
}

/// A name with a `\x00` in it, which Redis may take for another command: not run on any node.
#[tokio::test(flavor = "multi_thread")]
async fn cluster_console_refuses_hidden_characters_in_names() {
    let Some(t) = url_target("TEST_REDIS_CLUSTER", true) else {
        return;
    };
    let _serial = SERIAL.lock().await;
    let conn = connect(&t).await;
    let node = &conn.nodes().await.unwrap()[0].address;
    for line in [r#""FLUSHALL\x007""#.to_owned(), format!(r#"@{node} "FLUSHALL\x007""#), format!(r#"@{node} CONFIG "SET\x001" maxmemory 0"#)] {
        for e in [conn.check_command(&line).await.map(|_| ()).unwrap_err(), conn.command(0, &line).await.map(|_| ()).unwrap_err()] {
            assert!(e.message.contains("看不见的字符"), "{line}: {e:?}");
        }
    }
    assert!(matches!(console(&conn, 0, &format!("@{node} CONFIG GET maxmemory")).await, Resp::Array { .. } | Resp::Map { .. }));
}

/// An import while a slot moves: the node did the first commands of a key and refused the others.
/// Only those go to the other node. Up to 1.17.0 the list was said to be there already (with its
/// first 1,000 items), or got them twice.
#[tokio::test(flavor = "multi_thread")]
async fn cluster_import_goes_on_where_a_slot_moved() {
    let Some(t) = url_target("TEST_REDIS_CLUSTER", true) else {
        return;
    };
    let _serial = SERIAL.lock().await;
    let t = &t;
    with_keys(t, |direct, p| async move {
        let k = format!("{p}import");
        let slot = key_slot(k.as_bytes());
        let l = Lined::to(t).await;
        let home = l.node(&k);
        let masters: Vec<u16> = l.cluster().masters().iter().map(|a| l.lines.node(a)).collect();
        let other = *masters.iter().find(|m| **m != home).unwrap();
        let addr = |n: u16| format!("127.0.0.1:{n}");
        let all: Vec<String> = masters.iter().map(|m| addr(*m)).chain(replicas(&direct).await).collect();
        let items: Vec<Vec<u8>> = (0..2500).map(|i| format!("i{i}").into_bytes()).collect();
        let rec = KeyRecord { key: k.clone().into_bytes(), key_type: "list".into(), ttl_ms: 600_000, body: Body::List(items.clone()) };
        // Another key of the same node, in the same batch.
        let calm = (0..).map(|i| format!("{p}calm{i}")).find(|c| l.node(c) == home && key_slot(c.as_bytes()) != slot).unwrap();
        let calm = KeyRecord { key: calm.into_bytes(), ..rec.clone() };
        // Moved away before the app knows, it moves back in the middle: `back`.
        // The node that has it then never got the first part: `lost`.
        for (replace, all_the_way, back, lost) in [
            (false, false, false, false),
            (false, true, false, false),
            (true, false, false, false),
            (true, true, false, false),
            (false, true, true, false),
            (false, true, false, true),
            (true, true, false, true),
        ] {
            let what = format!("replace: {replace}, moved all the way: {all_the_way}, back: {back}, lost: {lost}");
            let l = Lined::to(t).await;
            let result = AssertUnwindSafe(async {
                let (from, to, pw) = match back {
                    true => (addr(other), addr(home), l.password.clone()),
                    false => (addr(home), addr(other), l.password.clone()),
                };
                if back {
                    move_slot(slot, &to, &from, &pw).await;
                    l.give(slot, other).await;
                }
                let key = k.clone();
                let mover = Arc::new(Lined::to(t).await);
                // When the second part comes, the slot moves.
                l.lines.plan().before = Some((
                    format!("{} RPUSH {k} i1000 ", from.rsplit_once(':').unwrap().1),
                    Box::new(move || {
                        let (from, to, pw, key, mover) = (from.clone(), to.clone(), pw.clone(), key.clone(), mover.clone());
                        Box::pin(async move {
                            let mut c = raw(&from, Some(&pw)).await;
                            for _ in 0..100 {
                                if redis::cmd("LLEN").arg(&key).query_async::<i64>(&mut c).await.unwrap() == 1000 {
                                    break;
                                }
                                tokio::time::sleep(Duration::from_millis(20)).await;
                            }
                            move_slot(slot, &from, &to, &pw).await;
                            if all_the_way {
                                mover.give(slot, to.rsplit_once(':').unwrap().1.parse().unwrap()).await;
                            }
                            if lost {
                                let mut c = raw(&to, Some(&pw)).await;
                                assert_eq!(redis::cmd("DEL").arg(&key).query_async::<i64>(&mut c).await.unwrap(), 1);
                            }
                        })
                    }),
                ));
                let out = l.conn.restore_keys(0, &[rec.clone(), calm.clone()], replace).await.unwrap();
                assert!(l.lines.plan().before.is_none(), "{what}: it never moved");
                assert_eq!(out, [Outcome::Written, Outcome::Written], "{what}");
                let read: Vec<_> = direct.dump_keys(0, &[rec.key.clone(), calm.key.clone()], DumpMode::Json).await.unwrap();
                for r in read {
                    let r = r.expect(&what);
                    let Body::List(got) = &r.body else { panic!("{what}: {r:?}") };
                    assert_eq!(got.len(), items.len(), "{what}");
                    assert!(*got == items && r.ttl_ms > 0, "{what}: TTL {}", r.ttl_ms);
                }
                // Once more: skipped, or written again.
                let out = l.conn.restore_keys(0, std::slice::from_ref(&rec), replace).await.unwrap();
                assert_eq!(out, [if replace { Outcome::Written } else { Outcome::Skipped }], "{what}");
                assert_eq!(value(&direct, &format!("LLEN {k}")).await, "2500", "{what}");
            })
            .catch_unwind()
            .await;
            restore_slot(slot, &addr(home), &addr(other), &l.password, &all).await;
            if let Err(panic) = result {
                std::panic::resume_unwind(panic);
            }
            console(&direct, 0, &format!("DEL {k}")).await;
            console(&direct, 0, &format!("DEL {}", String::from_utf8_lossy(&calm.key))).await;
        }
    })
    .await;
}

/// FLUSHDB goes to every master. One that isn't there is noticed before any is emptied; one that
/// fails after others were emptied isn't a refusal of the whole.
#[tokio::test(flavor = "multi_thread")]
async fn cluster_flush_says_when_only_a_part_is_empty() {
    let Some(t) = url_target("TEST_REDIS_CLUSTER_OWN", true) else {
        return;
    };
    let _serial = SERIAL.lock().await;
    let t = &t;
    let direct = connect(t).await;
    let fill = || async {
        for i in 0..30 {
            console(&direct, 0, &format!("SET v118:flush{i} x")).await;
        }
    };
    let left = || async {
        value(&direct, "DBSIZE").await.parse::<i64>().unwrap()
    };
    console(&direct, 0, "FLUSHDB").await;
    let l = Lined::to(t).await;
    let masters: Vec<u16> = l.cluster().masters().iter().map(|a| l.lines.node(a)).collect();
    let refused = "-NOPERM v118 has no permissions\r\n";
    fill().await;

    // The last isn't there.
    l.lines.plan().away.insert(masters[2]);
    l.idle().await;
    let e = l.conn.command(0, "FLUSHDB").await.unwrap_err();
    assert!(e.was_not_done() && l.lines.count("FLUSHDB") == 0, "{e:?}");
    assert_eq!(left().await, 30);
    l.lines.forget();

    // The first refuses: nothing was done.
    l.lines.plan().answer = Some((format!("{} FLUSHDB", masters[0]), refused));
    let Resp::Error { v } = console(&l.conn, 0, "FLUSHDB").await else { panic!() };
    assert!(v.contains("NOPERM") && left().await == 30, "{v}");
    l.lines.forget();

    // The second does: the first is empty.
    l.lines.plan().answer = Some((format!("{} FLUSHDB", masters[1]), refused));
    let e = l.conn.command(0, "FLUSHDB").await.unwrap_err();
    assert!(!e.was_not_done() && e.message.contains("NOPERM") && (1..30).contains(&left().await), "{e:?}");
    l.lines.forget();

    // The line to the second breaks.
    l.lines.plan().cut_after = Some(format!("{} FLUSHDB", masters[1]));
    let e = l.conn.command(0, "FLUSHDB").await.unwrap_err();
    assert!(!e.was_not_done() && l.lines.count("FLUSHDB") == 2, "{e:?}");

    l.idle().await;
    console(&l.conn, 0, "FLUSHDB").await;
    assert_eq!(left().await, 0);
}

// ---- Only the cluster's own nodes (2.0.0) ------------------------------------------------------
//
// Connecting to a node means logging in there with the connection's password. An address that
// doesn't come from the cluster's own answers is connected to only when the cluster names it as
// one of its nodes: the console's `@host:port`, and MOVED / ASK, which a script can write too.

fn skipped(test: &str, var: &str) {
    eprintln!("SKIPPED {test}: {var} is not set");
}

/// What a console line said, as a reply or as an error.
async fn said(conn: &Arc<dyn KeyValueConnection>, line: &str) -> String {
    match conn.command(0, line).await {
        Ok(r) => match r.reply {
            Resp::Error { v } => v,
            other => panic!("{line}: {other:?}"),
        },
        Err(e) => e.message,
    }
}

/// The text of a bulk or status reply.
fn reply_text(r: &Resp) -> String {
    match r {
        Resp::Str { v: KvBytes::Text(v) } | Resp::Status { v } => v.clone(),
        Resp::Array { items, .. } => items.first().map(reply_text).unwrap_or_default(),
        other => panic!("{other:?}"),
    }
}

/// A TLS-only cluster (`TEST_REDIS_CLUSTER_TLS=redis://:password@host:port`, the seed's TLS port):
/// the same as [`url_target`] with TLS switched on.
fn tls_target() -> Option<Target> {
    let mut t = url_target("TEST_REDIS_CLUSTER_TLS", true)?;
    t.cfg.ssl_mode = Some(SslMode::Require);
    Some(t)
}

/// `@host:port` in the console: a server that isn't one of the cluster's nodes is never connected
/// to, and nothing is sent; a name the cluster doesn't give a node isn't looked up either. The
/// cluster's masters and replicas are reached as before. Up to 1.18.0 any address was connected to
/// with the connection's password. Also over TLS (`TEST_REDIS_CLUSTER_TLS`).
#[tokio::test(flavor = "multi_thread")]
async fn cluster_console_reaches_only_the_cluster_s_nodes() {
    let targets: Vec<Target> = [url_target("TEST_REDIS_CLUSTER", true), tls_target()].into_iter().flatten().collect();
    if targets.is_empty() {
        return skipped("cluster_console_reaches_only_the_cluster_s_nodes", "TEST_REDIS_CLUSTER / TEST_REDIS_CLUSTER_TLS");
    }
    let _serial = SERIAL.lock().await;
    for t in &targets {
        let conn = connect(t).await;
        let password = t.password.clone().unwrap_or_default();
        let there = stranger::Stranger::open().await;
        let nodes = conn.nodes().await.unwrap();
        let master = nodes.iter().find(|n| n.role == "master").unwrap().address.clone();
        let replica = nodes.iter().find(|n| n.role == "replica").unwrap().address.clone();
        let seed = &t.cfg.redis.as_ref().unwrap().nodes[0];
        // A node the cluster names by its IP, written with a name that leads to it.
        let other = nodes.iter().map(|n| &n.address).find(|a| *a != seed && a.starts_with("127.0.0.1:")).unwrap();
        let by_name = other.replace("127.0.0.1:", "localhost:");
        let stranger_port = there.addr.rsplit_once(':').unwrap().1;
        for line in [
            format!("@{} PING", there.addr),
            format!("@{} SET k v", there.addr),
            format!("@{} CONFIG GET maxmemory", there.addr),
            format!("@localhost:{stranger_port} PING"),
            format!("@{by_name} PING"),
        ] {
            let what = format!("{}: {line}", t.cfg.name);
            let e = conn.command(0, &line).await.map(|r| r.reply).unwrap_err();
            assert!(e.message.contains("不是这个集群的节点") && e.was_not_done(), "{what}: {e:?}");
            there.assert_unvisited(&what, &password);
        }
        let r = conn.command(0, &format!("@{replica} INFO replication")).await.unwrap();
        assert!(reply_text(&r.reply).contains("role:slave"), "{r:?}");
        assert_eq!(r.node.as_deref(), Some(replica.as_str()));
        let r = conn.command(0, &format!("@{master} PING")).await.unwrap();
        assert_eq!(reply_text(&r.reply), "PONG");
        assert_eq!(r.node.as_deref(), Some(master.as_str()));
        // A change to a node of the cluster, by its address, goes there as before.
        let r = conn.command(0, &format!("@{master} CLIENT SETNAME v2-at")).await.unwrap();
        assert_eq!(reply_text(&r.reply), "OK");
    }
}

/// A script can end with the error a node gives for a key that moved (`MOVED <slot> <address>`,
/// `ASK …`), naming any server. It is followed only to a node of the cluster: up to 1.18.0 the
/// address was connected to and given the connection's password, for a script that changes
/// things (`EVAL`) and for one that only reads (`EVAL_RO`) alike. A slot that really moves is
/// followed as before (`cluster_follows_ask_and_moved`). Also over TLS.
#[tokio::test(flavor = "multi_thread")]
async fn cluster_follows_moved_only_to_the_cluster_s_nodes() {
    let targets: Vec<Target> = [url_target("TEST_REDIS_CLUSTER", true), tls_target()].into_iter().flatten().collect();
    if targets.is_empty() {
        return skipped("cluster_follows_moved_only_to_the_cluster_s_nodes", "TEST_REDIS_CLUSTER / TEST_REDIS_CLUSTER_TLS");
    }
    let _serial = SERIAL.lock().await;
    for t in &targets {
        let password = t.password.clone().unwrap_or_default();
        with_keys(t, |conn, p| async move {
            let there = stranger::Stranger::open().await;
            let k = format!("{p}k");
            let slot = key_slot(k.as_bytes());
            console(&conn, 0, &format!("SET {k} v")).await;
            for script in ["EVAL", "EVAL_RO"] {
                for kind in ["MOVED", "ASK"] {
                    let line = format!(r#"{script} "return redis.error_reply('{kind} {slot} {}')" 1 {k}"#, there.addr);
                    let reply = said(&conn, &line).await;
                    there.assert_unvisited(&line, &password);
                    assert!(reply.contains("不是这个集群的节点") && reply.contains(&there.addr), "{line}: {reply}");
                }
            }
            assert_eq!(value(&conn, &format!("GET {k}")).await, "v");
        })
        .await;
    }
}

/// The same for the reads of the key viewer and for an import (each follows MOVED / ASK by
/// itself): the node, here the line in front of it, answers with another server's address. The
/// lines also stand for NAT: the addresses the app knows aren't the ones the nodes have.
#[tokio::test(flavor = "multi_thread")]
async fn cluster_reads_and_imports_follow_moved_only_to_the_cluster_s_nodes() {
    let Some(t) = url_target("TEST_REDIS_CLUSTER", true) else {
        return skipped("cluster_reads_and_imports_follow_moved_only_to_the_cluster_s_nodes", "TEST_REDIS_CLUSTER");
    };
    let _serial = SERIAL.lock().await;
    let t = &t;
    with_keys(t, |direct, p| async move {
        let there = stranger::Stranger::open().await;
        let l = Lined::to(t).await;
        let k = format!("{p}viewer");
        console(&direct, 0, &format!("SET {k} v")).await;
        let slot = key_slot(k.as_bytes());
        let fake = |kind: &str, slot: u16| -> &'static str { Box::leak(format!("-{kind} {slot} {}\r\n", there.addr).into_boxed_str()) };
        for kind in ["MOVED", "ASK"] {
            l.lines.plan().answer = Some((format!("TYPE {k}"), fake(kind, slot)));
            let e = l.conn.key_info(0, &KvBytes::text(&k)).await.unwrap_err();
            assert!(e.message.contains("不是这个集群的节点"), "{kind}: {e:?}");
            there.assert_unvisited(&format!("key viewer, {kind}"), &l.password);
            l.lines.forget();
            assert_eq!(l.conn.key_info(0, &KvBytes::text(&k)).await.unwrap().key_type, "string", "{kind}: afterwards");
        }

        let key = format!("{p}import");
        let rec = KeyRecord { key: key.clone().into_bytes(), key_type: "string".into(), ttl_ms: -1, body: Body::String(b"v".to_vec()) };
        let slot = key_slot(key.as_bytes());
        for kind in ["MOVED", "ASK"] {
            // Both times: in the node's batch, then for the key on its own, which follows it.
            let exists = format!("EXISTS {key}");
            let (plan, again, answer) = (l.lines.plan.clone(), exists.clone(), fake(kind, slot));
            l.lines.plan().answer = Some((exists.clone(), answer));
            l.lines.plan().before = Some((
                exists,
                Box::new(move || {
                    let (plan, again) = (plan.clone(), again.clone());
                    Box::pin(async move {
                        plan.lock().unwrap().answer = Some((again, answer));
                    })
                }),
            ));
            let e = l.conn.restore_keys(0, std::slice::from_ref(&rec), false).await.unwrap_err();
            assert!(e.message.contains("不是这个集群的节点"), "import, {kind}: {e:?}");
            there.assert_unvisited(&format!("import, {kind}"), &l.password);
            assert!(l.lines.plan().answer.is_none(), "import, {kind}: the key wasn't sent on its own");
            assert_eq!(value(&direct, &format!("EXISTS {key}")).await, "0", "import, {kind}");
            l.lines.forget();
        }
        assert_eq!(l.conn.restore_keys(0, std::slice::from_ref(&rec), false).await.unwrap(), [Outcome::Written]);
    })
    .await;
}

/// The console reaches the nodes the app knows only through the lines (as behind NAT), before and
/// after a failover: by the addresses the cluster gives through them.
#[tokio::test(flavor = "multi_thread")]
async fn cluster_console_reaches_the_nodes_after_a_failover() {
    let Some(t) = url_target("TEST_REDIS_CLUSTER", true) else {
        return skipped("cluster_console_reaches_the_nodes_after_a_failover", "TEST_REDIS_CLUSTER");
    };
    let _serial = SERIAL.lock().await;
    let t = &t;
    let direct = connect(t).await;
    let l = Lined::to(t).await;
    let home = l.lines.node(&l.cluster().masters()[0]);
    let replica = replica_of(&direct, home).await;
    let line = |n: u16| format!("127.0.0.1:{}", l.lines.port(n));
    let role = |n: u16| {
        let (conn, at) = (l.conn.clone(), line(n));
        async move { reply_text(&console(&conn, 0, &format!("@{at} ROLE")).await) }
    };
    assert_eq!((role(home).await, role(replica).await), ("master".to_owned(), "slave".to_owned()));
    let result = AssertUnwindSafe(async {
        l.fail_over(replica).await;
        assert_eq!((role(replica).await, role(home).await), ("master".to_owned(), "slave".to_owned()));
    })
    .catch_unwind()
    .await;
    l.fail_over(home).await;
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}

/// A node that just joined has no slots yet, so no slot map names it; `CLUSTER NODES` does. The
/// console reaches it, and a read follows ASK to it while a first slot moves there. Needs a
/// cluster nobody else uses (`TEST_REDIS_CLUSTER_OWN`) and a node with cluster mode on that is in
/// no cluster (`TEST_REDIS_CLUSTER_SPARE=host:port`, as the nodes give their addresses, same
/// password); it joins and leaves again.
#[tokio::test(flavor = "multi_thread")]
async fn cluster_reaches_a_node_that_just_joined() {
    let Some(t) = url_target("TEST_REDIS_CLUSTER_OWN", true) else {
        return skipped("cluster_reaches_a_node_that_just_joined", "TEST_REDIS_CLUSTER_OWN");
    };
    let Some(spare) = std::env::var("TEST_REDIS_CLUSTER_SPARE").ok().filter(|s| !s.is_empty()) else {
        return skipped("cluster_reaches_a_node_that_just_joined", "TEST_REDIS_CLUSTER_SPARE");
    };
    let _serial = SERIAL.lock().await;
    let password = t.password.clone().unwrap_or_default();
    let (t, spare, password) = (&t, &spare, &password);
    with_keys(t, |conn, p| async move {
        let cl = conn.redis().unwrap().cluster().unwrap().clone();
        let first = cl.masters()[0].clone();
        let id = |addr: String| async move {
            let mut c = raw(&addr, Some(password)).await;
            redis::cmd("CLUSTER").arg("MYID").query_async::<String>(&mut c).await.unwrap()
        };
        let spare_id = id(spare.clone()).await;
        let k = format!("{p}new");
        console(&conn, 0, &format!("SET {k} v")).await;
        let slot = key_slot(k.as_bytes());
        let from = cl.owner_addr(slot).unwrap();
        // Joining too: whatever fails from here on, the node leaves again below.
        let result = AssertUnwindSafe(async {
            let (host, port) = spare.rsplit_once(':').unwrap();
            let (mut m, mut s) = (raw(&first, Some(password)).await, raw(spare, Some(password)).await);
            let _: () = redis::cmd("CLUSTER").arg("MEET").arg(host).arg(port).query_async(&mut m).await.unwrap();
            let deadline = Instant::now() + Duration::from_secs(20);
            loop {
                let text: String = redis::cmd("CLUSTER").arg("NODES").query_async(&mut m).await.unwrap();
                let joined = text.lines().any(|l| l.starts_with(&spare_id) && !l.contains("handshake"));
                let info: String = redis::cmd("CLUSTER").arg("INFO").query_async(&mut s).await.unwrap();
                // It has heard who serves every slot.
                if joined && info.contains("cluster_state:ok") {
                    break;
                }
                assert!(Instant::now() < deadline, "{spare} didn't join: {text}");
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
            let r = conn.command(0, &format!("@{spare} CLUSTER MYID")).await.unwrap();
            assert_eq!((reply_text(&r.reply), r.node.as_deref()), (spare_id.clone(), Some(spare.as_str())));
            move_slot(slot, &from, spare, password).await;
            let asked = cl.asked.load(std::sync::atomic::Ordering::SeqCst);
            assert_eq!(value(&conn, &format!("GET {k}")).await, "v");
            assert!(cl.asked.load(std::sync::atomic::Ordering::SeqCst) > asked, "ASK not followed");
            assert_eq!(conn.key_info(0, &KvBytes::text(&k)).await.unwrap().key_type, "string");
        })
        .catch_unwind()
        .await;
        // As it was: the slot back, then the node leaves.
        let all: Vec<String> = cl.masters().into_iter().chain(replicas(&conn).await).filter(|a| a != spare).collect();
        let with_spare: Vec<String> = all.iter().cloned().chain([spare.clone()]).collect();
        restore_slot(slot, &from, spare, password, &with_spare).await;
        for addr in &all {
            let mut c = raw(addr, Some(password)).await;
            let _: redis::RedisResult<()> = redis::cmd("CLUSTER").arg("FORGET").arg(&spare_id).query_async(&mut c).await;
        }
        let mut s = raw(spare, Some(password)).await;
        let _: () = redis::cmd("CLUSTER").arg("RESET").arg("HARD").query_async(&mut s).await.unwrap();
        if let Err(panic) = result {
            std::panic::resume_unwind(panic);
        }
    })
    .await;
}

/// A cluster that routes by names (`cluster-preferred-endpoint-type hostname`,
/// `TEST_REDIS_CLUSTER_HOSTNAMES`): the console reaches a node by its name, in any case, and by
/// the IP it also gives; a key that moved is followed by the name in MOVED; a stranger is still
/// refused.
#[tokio::test(flavor = "multi_thread")]
async fn cluster_by_hostnames_works_as_before() {
    let Some(t) = url_target("TEST_REDIS_CLUSTER_HOSTNAMES", true) else {
        return skipped("cluster_by_hostnames_works_as_before", "TEST_REDIS_CLUSTER_HOSTNAMES");
    };
    let _serial = SERIAL.lock().await;
    let password = t.password.clone().unwrap_or_default();
    let pw = &password;
    with_keys(&t, |conn, p| async move {
        let cl = conn.redis().unwrap().cluster().unwrap().clone();
        let masters = cl.masters();
        let (name, _) = masters[1].rsplit_once(':').unwrap();
        assert!(name.parse::<std::net::IpAddr>().is_err(), "it should route by names: {masters:?}");
        for written in [masters[1].clone(), masters[1].to_uppercase(), masters[1].replace(name, "127.0.0.1")] {
            let r = conn.command(0, &format!("@{written} PING")).await.unwrap_or_else(|e| panic!("{written}: {e:?}"));
            assert_eq!((reply_text(&r.reply), r.node.as_deref()), ("PONG".to_owned(), Some(masters[1].as_str())), "{written}");
        }
        let there = stranger::Stranger::open().await;
        let e = conn.command(0, &format!("@{} PING", there.addr)).await.map(|r| r.reply).unwrap_err();
        assert!(e.message.contains("不是这个集群的节点"), "{e:?}");
        there.assert_unvisited("a stranger", pw);

        let k = format!("{p}moving");
        let slot = key_slot(k.as_bytes());
        console(&conn, 0, &format!("SET {k} before")).await;
        let from = cl.owner_addr(slot).unwrap();
        let to = masters.iter().find(|m| **m != from).unwrap().clone();
        let all: Vec<String> = masters.iter().cloned().chain(replicas(&conn).await).collect();
        let result = AssertUnwindSafe(async {
            move_slot(slot, &from, &to, pw).await;
            let mut d = raw(&to, Some(pw)).await;
            let to_id: String = redis::cmd("CLUSTER").arg("MYID").query_async(&mut d).await.unwrap();
            for addr in &all {
                let mut c = raw(addr, Some(pw)).await;
                let _: redis::RedisResult<()> = redis::cmd("CLUSTER").arg("SETSLOT").arg(slot).arg("NODE").arg(&to_id).query_async(&mut c).await;
            }
            let moved = cl.moved.load(std::sync::atomic::Ordering::SeqCst);
            console(&conn, 0, &format!("SET {k} after")).await;
            assert!(cl.moved.load(std::sync::atomic::Ordering::SeqCst) > moved, "MOVED not followed");
            assert_eq!(value(&conn, &format!("GET {k}")).await, "after");
        })
        .catch_unwind()
        .await;
        restore_slot(slot, &from, &to, pw, &all).await;
        if let Err(panic) = result {
            std::panic::resume_unwind(panic);
        }
    })
    .await;
}

// ---------------------------------------------------------------------------------------
// Sentinel
// ---------------------------------------------------------------------------------------

async fn sentinel_master(t: &Target) -> String {
    let topo = t.cfg.redis.as_ref().unwrap();
    let mut c = raw(&topo.nodes[0], t.sentinel_password.as_deref()).await;
    let (host, port): (String, String) = redis::cmd("SENTINEL")
        .arg("GET-MASTER-ADDR-BY-NAME")
        .arg(topo.master_name.as_deref().unwrap())
        .query_async(&mut c)
        .await
        .unwrap();
    format!("{host}:{port}")
}

/// One server behind sentinels: as without them, `@host:port` goes to the server as the command's
/// name, and a script's MOVED / ASK isn't followed. No other server is connected to.
#[tokio::test(flavor = "multi_thread")]
async fn sentinel_console_reaches_no_other_server() {
    let Some(t) = sentinel_target() else {
        return skipped("sentinel_console_reaches_no_other_server", "TEST_REDIS_SENTINEL");
    };
    let _serial = SERIAL.lock().await;
    let conn = connect(&t).await;
    let password = t.password.clone().unwrap_or_default();
    let there = stranger::Stranger::open().await;
    for line in [
        format!("@{} PING", there.addr),
        format!(r#"EVAL "return redis.error_reply('MOVED 1 {}')" 0"#, there.addr),
        format!(r#"EVAL_RO "return redis.error_reply('ASK 1 {}')" 0"#, there.addr),
    ] {
        let reply = said(&conn, &line).await;
        assert!(reply.contains("unknown command") || reply.starts_with("MOVED") || reply.starts_with("ASK"), "{line}: {reply}");
        there.assert_unvisited(&line, &password);
    }
    assert_eq!(reply_text(&console(&conn, 0, "PING").await), "PONG");
}

#[tokio::test(flavor = "multi_thread")]
async fn sentinel_finds_the_master() {
    let Some(t) = sentinel_target() else { return };
    let _serial = SERIAL.lock().await;
    let tr = &t;
    with_keys(&t, |conn, p| async move {
        let expected = sentinel_master(tr).await;
        assert_eq!(
            conn.redis().unwrap().server_address().await.as_deref(),
            Some(expected.as_str())
        );
        console(&conn, 0, &format!("SET {p}x 1")).await;
        let Resp::Str {
            v: KvBytes::Text(v),
        } = console(&conn, 0, &format!("GET {p}x")).await
        else {
            panic!()
        };
        assert_eq!(v, "1");
        // Node list: the master, its replica and three sentinels.
        let nodes = conn.nodes().await.unwrap();
        assert_eq!(
            nodes.iter().filter(|n| n.role == "sentinel").count(),
            3,
            "{nodes:#?}"
        );
        assert!(nodes
            .iter()
            .any(|n| n.role == "master" && n.address == expected && n.current));
        assert!(nodes.iter().any(|n| n.role == "replica"));
    })
    .await;

    // A wrong master name and a wrong sentinel password say so.
    let mut bad = sentinel_target().unwrap();
    bad.cfg.redis.as_mut().unwrap().master_name = Some("no-such-master".into());
    let err = driver_for(DbKind::Redis)
        .test_connection(ConnectParams {
            config: &bad.cfg,
            password: bad.password.as_deref(),
            database: None,
            endpoint: None,
            tls_passphrase: None,
            found_rows: false,
            sentinel_password: bad.sentinel_password.as_deref(),
        })
        .await
        .unwrap_err();
    assert!(err.message.contains("no-such-master"), "{err:?}");
    if t.sentinel_password.is_some() {
        let err = driver_for(DbKind::Redis)
            .test_connection(ConnectParams {
                config: &t.cfg,
                password: t.password.as_deref(),
                database: None,
                endpoint: None,
                tls_passphrase: None,
                found_rows: false,
                sentinel_password: Some("wrong"),
            })
            .await
            .unwrap_err();
        assert!(
            err.hint.as_deref().unwrap_or("").contains("哨兵密码"),
            "{err:?}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn sentinel_reconnects_after_failover() {
    let Some(t) = sentinel_target() else { return };
    let _serial = SERIAL.lock().await;
    let events: Arc<Mutex<Vec<FailoverEvent>>> = Arc::default();
    {
        let events = events.clone();
        sentinel::set_notifier(move |e| events.lock().unwrap().push(e));
    }
    let conn_id = t.cfg.id.clone();
    let sentinel_pw = t.sentinel_password.clone();
    let master_name = t.cfg.redis.as_ref().unwrap().master_name.clone().unwrap();
    let first_sentinel = t.cfg.redis.as_ref().unwrap().nodes[0].clone();
    let tr = &t;
    with_keys(&t, |conn, p| async move {
        let rc = conn.redis().unwrap();
        let before = rc.server_address().await.unwrap();
        console(&conn, 0, &format!("SET {p}kept yes")).await;

        // Wait until the replica caught up and a failover is accepted.
        let mut s = raw(&first_sentinel, sentinel_pw.as_deref()).await;
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let r: redis::RedisResult<()> = redis::cmd("SENTINEL")
                .arg("FAILOVER")
                .arg(&master_name)
                .query_async(&mut s)
                .await;
            match r {
                Ok(()) => break,
                Err(e) => {
                    assert!(Instant::now() < deadline, "SENTINEL FAILOVER refused: {e}");
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
            }
        }

        // Writes keep working: the connection finds the new master by itself.
        let deadline = Instant::now() + Duration::from_secs(60);
        let mut i = 0;
        loop {
            i += 1;
            let r = conn
                .write(
                    0,
                    &WriteOp::SetString {
                        key: KvBytes::text(format!("{p}w")),
                        value: KvBytes::text(i.to_string()),
                        keep_ttl: false,
                    },
                )
                .await;
            let now = rc.server_address().await.unwrap();
            if r.is_ok() && now != before {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "still on {now} after the failover ({r:?})"
            );
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        let after = rc.server_address().await.unwrap();
        assert_eq!(after, sentinel_master(tr).await);
        let Resp::Str {
            v: KvBytes::Text(v),
        } = console(&conn, 0, &format!("GET {p}kept")).await
        else {
            panic!()
        };
        assert_eq!(v, "yes", "data written before the failover is there");

        // The app is told once, with both addresses.
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let got: Vec<FailoverEvent> = events
                .lock()
                .unwrap()
                .iter()
                .filter(|e| e.conn_id == conn_id)
                .cloned()
                .collect();
            if let Some(e) = got.first() {
                assert_eq!(got.len(), 1, "{got:?}");
                assert_eq!(
                    (e.from.as_str(), e.to.as_str()),
                    (before.as_str(), after.as_str())
                );
                assert_eq!(e.master_name, master_name);
                break;
            }
            assert!(Instant::now() < deadline, "no failover event");
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    })
    .await;
}

// ---------------------------------------------------------------------------------------
// Export / import
// ---------------------------------------------------------------------------------------

/// Every type, binary data, a stream with a group, and time to live.
async fn fill(conn: &Arc<dyn KeyValueConnection>, db: u32, p: &str) -> Vec<String> {
    let lines = [
        format!("SET {p}str hello"),
        format!("PEXPIRE {p}str 600000"),
        format!("SET {p}num 42"),
        format!("HSET {p}hash name Alice age 30 \"\" empty"),
        format!("EXPIRE {p}hash 3600"),
        format!("RPUSH {p}list a b a c"),
        format!("SADD {p}set x y z"),
        format!("ZADD {p}zset 1.5 a -inf b 3.141592653589793 c"),
        format!("XADD {p}stream 1-1 f v"),
        format!("XADD {p}stream 2-0 f2 v2 g h"),
        format!("XGROUP CREATE {p}stream grp 1-1"),
        format!("XADD {p}emptystream MAXLEN 0 5-5 a b"),
        // Consumer groups with consumers and pending entries: g1 has 2-0 pending for bob
        // (delivered twice), 4-0 for alice, carol has nothing; g2 starts at the end (its
        // entries-read is unknown to the server). 1-0 is deleted (max-deleted-entry-id).
        format!("XADD {p}gstream 1-0 a 0"),
        format!("XADD {p}gstream 2-0 a 1"),
        format!("XADD {p}gstream 3-0 a 2"),
        format!("XADD {p}gstream 4-0 a 3"),
        format!("XADD {p}gstream 5-0 a 4"),
        format!("XDEL {p}gstream 1-0"),
        format!("XGROUP CREATE {p}gstream g1 1-0"),
        format!("XGROUP CREATE {p}gstream g2 $"),
        format!("XREADGROUP GROUP g1 alice COUNT 2 STREAMS {p}gstream >"),
        format!("XREADGROUP GROUP g1 alice COUNT 1 STREAMS {p}gstream >"),
        format!("XACK {p}gstream g1 3-0"),
        format!("XCLAIM {p}gstream g1 bob 0 2-0"),
        format!("XGROUP CREATECONSUMER {p}gstream g1 carol"),
        format!("SET {p}bin \"\\x89PNG\\xff\\x00\""),
        format!("SET \"{p}\\xff\\xfekey\" binkey"),
    ];
    for l in &lines {
        console(conn, db, l).await;
    }
    // A big list and hash, read in pages.
    for chunk in 0..3 {
        let values: Vec<String> = (0..1000)
            .map(|i| format!("item{}", chunk * 1000 + i))
            .collect();
        console(conn, db, &format!("RPUSH {p}biglist {}", values.join(" "))).await;
        let pairs: Vec<String> = (0..1000)
            .map(|i| format!("f{0} v{0}", chunk * 1000 + i))
            .collect();
        console(conn, db, &format!("HSET {p}bighash {}", pairs.join(" "))).await;
    }
    [
        "str",
        "num",
        "hash",
        "list",
        "set",
        "zset",
        "stream",
        "emptystream",
        "gstream",
        "bin",
        "biglist",
        "bighash",
    ]
    .iter()
    .map(|s| format!("{p}{s}"))
    .collect()
}

async fn snapshot(conn: &Arc<dyn KeyValueConnection>, db: u32, p: &str) -> Vec<KeyRecord> {
    let mut keys: Vec<Vec<u8>> = scan_all(conn, db, &format!("{p}*"))
        .await
        .into_iter()
        .map(|k| k.key.to_vec().unwrap())
        .collect();
    keys.sort();
    keys.dedup();
    conn.dump_keys(db, &keys, DumpMode::Json)
        .await
        .unwrap()
        .into_iter()
        .map(|r| {
            // Hash fields and set members come back in hash table order.
            let mut r = r.expect("key vanished");
            match &mut r.body {
                Body::Hash(p) => p.sort(),
                Body::Set(v) => v.sort(),
                _ => {}
            }
            r
        })
        .collect()
}

/// Idle times of pending entries, and the records with them zeroed (they grow while the test runs).
fn without_idle(records: &[KeyRecord]) -> (Vec<KeyRecord>, Vec<u64>) {
    let mut idle = Vec::new();
    let records = records
        .iter()
        .cloned()
        .map(|mut r| {
            if let Body::Stream { groups, .. } = &mut r.body {
                for p in groups.iter_mut().flat_map(|g| g.pending.iter_mut()) {
                    idle.push(p.idle_ms);
                    p.idle_ms = 0;
                }
            }
            r
        })
        .collect();
    (records, idle)
}

fn job() -> Arc<Job> {
    Job::new("test", Arc::new(Quiet(Decision::Abort)))
}

fn same_ttl(a: i64, b: i64) -> bool {
    (a == -1 && b == -1) || (a > 0 && b > 0 && (a - b).abs() < 5_000)
}

async fn roundtrip(t: &Target, mode: DumpMode) {
    with_keys(t, |conn, p| async move {
        let db = t.db;
        let names = fill(&conn, db, &p).await;
        let before = snapshot(&conn, db, &p).await;
        assert_eq!(before.len(), names.len() + 1, "{before:#?}");
        assert!(matches!(&before.iter().find(|r| r.key == format!("{p}stream").as_bytes()).unwrap().body,
            Body::Stream { groups, entries, .. } if groups.len() == 1 && entries.len() == 2));
        // What the groups look like before: consumers, PEL with owners and delivery counts,
        // entries-read, the Redis 7 counters.
        let Body::Stream { groups, meta, entries } = &before.iter().find(|r| r.key == format!("{p}gstream").as_bytes()).unwrap().body else { panic!() };
        assert_eq!(entries.len(), 4);
        assert_eq!((meta.last_id.as_deref(), meta.entries_added, meta.max_deleted_id.as_deref()), (Some("5-0"), Some(5), Some("1-0")));
        assert_eq!(groups.len(), 2);
        let g1 = &groups[0];
        assert_eq!((g1.name.as_str(), g1.last_delivered_id.as_str(), g1.entries_read), ("g1", "4-0", Some(4)));
        assert_eq!(g1.consumers, ["alice", "bob", "carol"]);
        let pel: Vec<(&str, &str, u64)> = g1.pending.iter().map(|e| (e.id.as_str(), e.consumer.as_str(), e.deliveries)).collect();
        assert_eq!(pel, [("2-0", "bob", 2), ("4-0", "alice", 1)]);
        assert_eq!((groups[1].last_delivered_id.as_str(), groups[1].entries_read), ("5-0", None));
        assert!(groups[1].pending.is_empty() && groups[1].consumers.is_empty());
        let groups_before = format!("{:?}", console(&conn, db, &format!("XINFO GROUPS {p}gstream")).await);

        let dir = TempDir::new();
        let path = dir.path().join("keys.jsonl").to_string_lossy().into_owned();
        // Export by pattern.
        let s = redis_file::export(conn.clone(), "test".into(), &RedisExport { db, keys: Vec::new(), pattern: Some(format!("{p}*")), mode, path: path.clone() }, &job())
            .await
            .expect("export");
        assert_eq!(s.rows, before.len() as u64);
        let info = redis_file::inspect(&path).unwrap();
        assert_eq!(info.keys, before.len() as u64);
        assert_eq!(info.header.mode, mode);
        // Export of chosen keys.
        let two = dir.path().join("two.jsonl").to_string_lossy().into_owned();
        let s = redis_file::export(conn.clone(), "test".into(), &RedisExport { db, keys: vec![KvBytes::text(&names[0]), KvBytes::text(format!("{p}missing")), KvBytes::text(&names[2])], pattern: None, mode, path: two.clone() }, &job())
            .await
            .unwrap();
        assert_eq!((s.rows, s.skipped), (2, 1));

        // Delete everything, import: identical values and time to live.
        let keys: Vec<KvBytes> = before.iter().map(|r| KvBytes::from_vec(r.key.clone())).collect();
        conn.write(db, &WriteOp::Delete { keys: keys.clone() }).await.unwrap();
        assert!(snapshot(&conn, db, &p).await.is_empty());
        let s = redis_file::import(conn.clone(), &RedisImport { db, path: path.clone(), conflict: Conflict::Skip }, &job()).await.expect("import");
        assert_eq!((s.rows, s.skipped), (before.len() as u64, 0), "{:?}", s.notes);
        let after = snapshot(&conn, db, &p).await;
        assert_eq!(after.len(), before.len());
        if mode == DumpMode::Json {
            assert!(s.notes.iter().any(|n| n.contains("还原了 2 条 Stream 待确认消息")), "{:?}", s.notes);
        }
        // Pending entries keep their idle time as exported (JSON) or as it keeps growing (DUMP).
        let (before_n, idle_before) = without_idle(&before);
        let (after_n, idle_after) = without_idle(&after);
        assert_eq!(idle_before.len(), idle_after.len());
        for (a, b) in idle_before.iter().zip(&idle_after) {
            assert!(b >= a && b - a < 10_000, "idle {a} → {b}");
        }
        // XINFO GROUPS is the same: consumers, pending, position, entries-read and lag.
        let groups_after = format!("{:?}", console(&conn, db, &format!("XINFO GROUPS {p}gstream")).await);
        assert_eq!(groups_before, groups_after);
        let (before, after) = (before_n, after_n);
        for (a, b) in before.iter().zip(&after) {
            assert_eq!(a.key, b.key);
            assert_eq!(a.key_type, b.key_type);
            assert_eq!(a.body, b.body, "{}", String::from_utf8_lossy(&a.key));
            assert!(same_ttl(a.ttl_ms, b.ttl_ms), "{}: ttl {} → {}", String::from_utf8_lossy(&a.key), a.ttl_ms, b.ttl_ms);
        }
        // The stream keeps generating ids after the last one.
        let Resp::Str { v: KvBytes::Text(v) } = console(&conn, db, &format!("XADD {p}emptystream * x y")).await else { panic!() };
        let ms: u64 = v.split('-').next().unwrap().parse().unwrap();
        assert!(ms > 5, "{v}");

        // Conflicts: skip keeps the changed value, replace restores the file's.
        console(&conn, db, &format!("SET {p}str changed")).await;
        console(&conn, db, &format!("DEL {p}set")).await;
        let s = redis_file::import(conn.clone(), &RedisImport { db, path: two.clone(), conflict: Conflict::Skip }, &job()).await.unwrap();
        assert_eq!((s.rows, s.skipped), (0, 2), "{:?}", s.notes);
        let Resp::Str { v: KvBytes::Text(v) } = console(&conn, db, &format!("GET {p}str")).await else { panic!() };
        assert_eq!(v, "changed");
        let s = redis_file::import(conn.clone(), &RedisImport { db, path: path.clone(), conflict: Conflict::Replace }, &job()).await.unwrap();
        assert_eq!(s.rows, before.len() as u64);
        let Resp::Str { v: KvBytes::Text(v) } = console(&conn, db, &format!("GET {p}str")).await else { panic!() };
        assert_eq!(v, "hello");
        let Resp::Int { v } = console(&conn, db, &format!("SCARD {p}set")).await else { panic!() };
        assert_eq!(v, "3");
        let Resp::Int { v } = console(&conn, db, &format!("PTTL {p}str")).await else { panic!() };
        assert!(v.parse::<i64>().unwrap() > 500_000, "{v}");

        // A cancelled export leaves no file behind.
        let cancelled = job();
        cancelled.cancel();
        let gone = dir.path().join("cancelled.jsonl").to_string_lossy().into_owned();
        assert!(redis_file::export(conn.clone(), "test".into(), &RedisExport { db, keys: Vec::new(), pattern: Some(format!("{p}*")), mode, path: gone.clone() }, &cancelled).await.is_err());
        assert!(!std::path::Path::new(&gone).exists());
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn export_import_roundtrip_standalone() {
    let Some(t) = url_target("TEST_REDIS_URL", false) else {
        return;
    };
    roundtrip(&t, DumpMode::Json).await;
    roundtrip(&t, DumpMode::Dump).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn export_import_roundtrip_cluster() {
    let Some(t) = url_target("TEST_REDIS_CLUSTER", true) else {
        return;
    };
    let _serial = SERIAL.lock().await;
    roundtrip(&t, DumpMode::Json).await;
    roundtrip(&t, DumpMode::Dump).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn export_import_roundtrip_sentinel() {
    let Some(t) = sentinel_target() else { return };
    let _serial = SERIAL.lock().await;
    roundtrip(&t, DumpMode::Json).await;
    roundtrip(&t, DumpMode::Dump).await;
}

/// A file with a byte that isn't UTF-8 far down: refused before the first key is written.
#[tokio::test(flavor = "multi_thread")]
async fn a_file_that_isnt_utf8_imports_nothing() {
    let Some(t) = url_target("TEST_REDIS_URL", false) else {
        return;
    };
    with_keys(&t, |conn, p| async move {
        let db = t.db;
        let dir = TempDir::new();
        let path = dir.path().join("bad.jsonl");
        let mut b = b"{\"dbClientRedisExport\":1,\"mode\":\"json\",\"db\":0}\n".to_vec();
        for i in 0..3000 {
            b.extend_from_slice(format!("{{\"key\":\"{p}k{i}\",\"type\":\"string\",\"ttlMs\":-1,\"value\":\"").as_bytes());
            b.extend_from_slice(if i == 2999 { b"\xD5\xC5\xC8\xFD" } else { b"v" });
            b.extend_from_slice(b"\"}\n");
        }
        std::fs::write(&path, b).unwrap();
        let e = redis_file::import(conn.clone(), &RedisImport { db, path: path.to_string_lossy().into_owned(), conflict: Conflict::Skip }, &job()).await.unwrap_err();
        assert!(e.message.contains("第 3001 行有按 UTF-8 读不出的字节"), "{e:?}");
        assert!(conn.dump_keys(db, &[format!("{p}k0").into_bytes()], DumpMode::Json).await.unwrap().remove(0).is_none());
    })
    .await;
}

/// An account that may not use `COMMAND` can't have DBCubby ask which arguments are keys: its
/// console commands go to the first primary, as before. When that node answers that the key is on
/// another one, the console says why it went there. Until 1.18.0 it showed only the `MOVED` reply.
#[tokio::test(flavor = "multi_thread")]
async fn an_account_without_command_is_told_why_the_key_was_not_found() {
    let Some(admin) = url_target("TEST_REDIS_CLUSTER", true) else {
        eprintln!("SKIPPED an_account_without_command_is_told_why_the_key_was_not_found: TEST_REDIS_CLUSTER is not set");
        return;
    };
    let _serial = SERIAL.lock().await;
    let user = format!("v200_nocmd_{}", uuid::Uuid::new_v4().simple());
    let secret = ["v200", "nocmd", "pw"].join("-");
    // ACL users are each node's own.
    let seed = admin.cfg.redis.as_ref().unwrap().nodes[0].clone();
    let url = |addr: &str| match &admin.password {
        Some(pw) => format!("redis://:{pw}@{addr}"),
        None => format!("redis://{addr}"),
    };
    let mut c = redis::Client::open(url(&seed)).unwrap().get_multiplexed_async_connection().await.unwrap();
    let text: String = redis::cmd("CLUSTER").arg("NODES").query_async(&mut c).await.unwrap();
    let nodes: Vec<String> = text.lines().filter_map(|l| l.split_whitespace().nth(1)).map(|a| a.split('@').next().unwrap().to_owned()).collect();
    for n in &nodes {
        let mut c = redis::Client::open(url(n)).unwrap().get_multiplexed_async_connection().await.unwrap();
        let () = redis::cmd("ACL").arg("SETUSER").arg(&user).arg("on").arg(format!(">{secret}")).arg("~*").arg("+@all").arg("-command").query_async(&mut c).await.unwrap();
    }
    let mut t = url_target("TEST_REDIS_CLUSTER", true).unwrap();
    (t.cfg.user, t.password) = (Some(user.clone()), Some(secret.clone()));
    let result = AssertUnwindSafe(async {
        with_keys(&t, |conn, p| async move {
            let cluster = conn.redis().unwrap().cluster().unwrap().clone();
            let first = cluster.masters()[0].clone();
            let owner = |k: &String| cluster.owner_addr(key_slot(k.as_bytes())).unwrap();
            let elsewhere = (0..).map(|i| format!("{p}a{i}")).find(|k| owner(k) != first).unwrap();
            let Resp::Error { v } = console(&conn, 0, &format!("SET {elsewhere} 1")).await else { panic!("written") };
            assert!(v.contains("没有 COMMAND 权限") && v.contains("+command|getkeys") && v.contains("MOVED"), "{v}");
            // What worked still does: a key the first primary has, a command without keys.
            let here = (0..).map(|i| format!("{p}b{i}")).find(|k| owner(k) == first).unwrap();
            assert!(matches!(console(&conn, 0, &format!("SET {here} 1")).await, Resp::Status { .. }));
            assert!(matches!(console(&conn, 0, "PING").await, Resp::Status { .. }));
            console(&conn, 0, &format!("DEL {here}")).await;
        })
        .await
    })
    .catch_unwind()
    .await;
    for n in &nodes {
        let mut c = redis::Client::open(url(n)).unwrap().get_multiplexed_async_connection().await.unwrap();
        let _: i64 = redis::cmd("ACL").arg("DELUSER").arg(&user).query_async(&mut c).await.unwrap();
    }
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}

/// A node that takes connections and doesn't answer (stuck, or busy with something long): a change
/// for one of its slots ends within the connection's time limit, saying the node didn't answer, and
/// nothing is sent. Without a password nothing is asked on a new connection, so until 1.18.0 the
/// change went out on one and waited for as long as the node did.
#[tokio::test(flavor = "multi_thread")]
async fn a_change_for_a_node_that_doesnt_answer_ends_in_time() {
    let Some(mut t) = url_target("TEST_REDIS_CLUSTER_NOPASS", true) else {
        eprintln!("SKIPPED a_change_for_a_node_that_doesnt_answer_ends_in_time: TEST_REDIS_CLUSTER_NOPASS is not set");
        return;
    };
    t.cfg.connect_timeout_secs = Some(1);
    let _paused = PAUSES.lock().await;
    let t = &t;
    with_keys(t, |conn, p| async move {
        let cluster = conn.redis().unwrap().cluster().unwrap().clone();
        // Not the first master's: reading the slot map again asks that one first.
        let first = cluster.masters()[0].clone();
        let owner = |k: &String| cluster.owner_addr(key_slot(k.as_bytes())).unwrap();
        let k = (0..).map(|i| format!("{p}k{i}")).find(|k| owner(k) != first).unwrap();
        let raw = redis::Client::open(format!("redis://{}", owner(&k))).unwrap();
        let pause = || async {
            let mut c = raw.get_multiplexed_async_connection().await.unwrap();
            let () = redis::cmd("CLIENT").arg("PAUSE").arg(8000).arg("ALL").query_async(&mut c).await.unwrap();
            Instant::now()
        };
        let answers_again = || async {
            let started = Instant::now();
            loop {
                if let Ok(mut c) = raw.get_multiplexed_async_connection().await {
                    if redis::cmd("PING").query_async::<String>(&mut c).await.is_ok() {
                        return;
                    }
                }
                assert!(started.elapsed() < Duration::from_secs(20), "the node stays paused");
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        };
        let unchanged = |conn: Arc<dyn KeyValueConnection>| {
            let k = k.clone();
            async move {
                let Resp::Str { v: KvBytes::Text(v) } = console(&conn, 0, &format!("GET {k}")).await else { panic!() };
                assert_eq!(v, "0", "it was sent");
            }
        };
        let no_answer = |what: &str, since: Instant, e: db_client_lib::error::DbError| {
            assert!(e.message.contains("没有答复"), "{what}: {e:?}");
            assert!(since.elapsed() < Duration::from_secs(7), "{what}: {:?}", since.elapsed());
        };
        console(&conn, 0, &format!("SET {k} 0")).await;
        // On the connection from before, and on a new one.
        for fresh in [false, true] {
            let what = if fresh { "a new connection" } else { "the connection from before" };
            let conn = if fresh { connect(t).await } else { conn.clone() };
            let since = pause().await;
            let r = tokio::time::timeout(Duration::from_secs(7), conn.command(0, &format!("SET {k} 1"))).await;
            no_answer(what, since, r.unwrap_or_else(|_| panic!("{what}: still waiting")).expect_err("written"));
            answers_again().await;
            unchanged(conn).await;
        }
        // An import.
        let since = pause().await;
        let rec = KeyRecord { key: k.clone().into_bytes(), key_type: "string".into(), ttl_ms: -1, body: Body::String(b"2".to_vec()) };
        let r = tokio::time::timeout(Duration::from_secs(7), conn.restore_keys(0, std::slice::from_ref(&rec), true)).await;
        no_answer("an import", since, r.unwrap_or_else(|_| panic!("an import: still waiting")).expect_err("written"));
        answers_again().await;
        unchanged(conn.clone()).await;
        // It answers again: changes go through.
        console(&conn, 0, &format!("SET {k} 3")).await;
        assert_eq!(conn.restore_keys(0, std::slice::from_ref(&rec), true).await.unwrap(), [Outcome::Written]);
    })
    .await;
}

/// Reading the cluster's node table again while the first master takes connections and doesn't
/// answer: that master is waited for no longer than the connection's time limit, and once, and the
/// next one is asked. Until this version it was waited for 30 s, and as long again on a new
/// connection; a console line for an address that isn't a node of the cluster waited for that
/// twice (the slot map, then `CLUSTER NODES`).
#[tokio::test(flavor = "multi_thread")]
async fn reading_the_node_table_moves_on_from_a_master_that_doesnt_answer() {
    let Some(mut t) = url_target("TEST_REDIS_CLUSTER_NOPASS", true) else {
        eprintln!("SKIPPED reading_the_node_table_moves_on_from_a_master_that_doesnt_answer: TEST_REDIS_CLUSTER_NOPASS is not set");
        return;
    };
    t.cfg.connect_timeout_secs = Some(1);
    let _paused = PAUSES.lock().await;
    let conn = connect(&t).await;
    let cluster = conn.redis().unwrap().cluster().unwrap().clone();
    let first = cluster.masters()[0].clone();
    let raw = redis::Client::open(format!("redis://{first}")).unwrap();
    let pause = || async {
        let mut c = raw.get_multiplexed_async_connection().await.unwrap();
        let () = redis::cmd("CLIENT").arg("PAUSE").arg(8000).arg("ALL").query_async(&mut c).await.unwrap();
        Instant::now()
    };
    let answers_again = || async {
        let started = Instant::now();
        loop {
            if let Ok(mut c) = raw.get_multiplexed_async_connection().await {
                if redis::cmd("PING").query_async::<String>(&mut c).await.is_ok() {
                    return;
                }
            }
            assert!(started.elapsed() < Duration::from_secs(20), "the node stays paused");
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    };
    // The slot map, on the connection from before.
    console(&conn, 0, "PING").await;
    let since = pause().await;
    let r = tokio::time::timeout(Duration::from_secs(7), cluster.refresh()).await;
    let took = since.elapsed();
    r.unwrap_or_else(|_| panic!("the slot map: still waiting after {took:?}")).expect("another master answered");
    assert!(took < Duration::from_secs(4), "the slot map: {took:?}");
    answers_again().await;
    // An address that isn't a node: the slot map, then every node's list, each asked of the
    // masters in turn.
    let since = pause().await;
    let r = tokio::time::timeout(Duration::from_secs(7), conn.command(0, "@127.0.0.1:1 PING")).await;
    let took = since.elapsed();
    let e = r.unwrap_or_else(|_| panic!("an address that isn't a node: still waiting after {took:?}")).expect_err("not a node");
    assert!(e.message.contains("127.0.0.1:1"), "{e:?}");
    assert!(took < Duration::from_secs(5), "an address that isn't a node: {took:?}");
    answers_again().await;
}

// Before a change goes out, the node is asked whether it is there (`PING`): once in one change, not
// before each of its parts. Asked again when its last answer is more than a second old, and after
// the cluster sent the change elsewhere or said to try again.

/// Keys of the own cluster, set; and the lines to it, with nothing on them yet.
async fn asked_setup(test: &str) -> Option<(Lined, Vec<u16>, Vec<String>)> {
    let Some(t) = url_target("TEST_REDIS_CLUSTER_OWN", true) else {
        skipped(test, "TEST_REDIS_CLUSTER_OWN");
        return None;
    };
    let l = Lined::to(&t).await;
    let masters: Vec<u16> = l.cluster().masters().iter().map(|a| l.lines.node(a)).collect();
    let keys: Vec<String> = (0..300).map(|i| format!("dbclient-test:asked:{i}")).collect();
    console(&l.conn, 0, "FLUSHDB").await;
    for k in &keys {
        console(&l.conn, 0, &format!("SET {k} x")).await;
    }
    l.lines.forget();
    Some((l, masters, keys))
}

fn pings(l: &Lined, node: u16) -> usize {
    l.lines.count(&format!("{node} PING"))
}

async fn left(l: &Lined) -> i64 {
    value(&l.conn, "DBSIZE").await.parse().unwrap()
}

/// A bulk delete sends one `UNLINK` per slot; each node is asked once. Until 1.18.0 each `UNLINK`
/// was asked about first, which doubled the time it took on a cluster far away.
#[tokio::test(flavor = "multi_thread")]
async fn a_bulk_delete_asks_each_node_once() {
    let _serial = SERIAL.lock().await;
    let Some((l, masters, keys)) = asked_setup("a_bulk_delete_asks_each_node_once").await else {
        return;
    };
    let slots: std::collections::HashSet<u16> = keys.iter().map(|k| key_slot(k.as_bytes())).collect();
    let delete = WriteOp::Delete { keys: keys.iter().map(KvBytes::text).collect() };
    l.conn.write(0, &delete).await.unwrap();
    assert_eq!(l.lines.count("UNLINK"), slots.len());
    for m in &masters {
        assert_eq!(pings(&l, *m), 1, "{m}");
    }
    assert_eq!(left(&l).await, 0);
}

/// The cluster says to try again, or sends the change to a node (here the same one): that node is
/// asked again before the change goes there.
#[tokio::test(flavor = "multi_thread")]
async fn a_node_is_asked_again_after_a_redirect() {
    let _serial = SERIAL.lock().await;
    let Some((l, _, keys)) = asked_setup("a_node_is_asked_again_after_a_redirect").await else {
        return;
    };
    let k = &keys[0];
    let (node, slot) = (l.node(k), key_slot(k.as_bytes()));
    let line = l.lines.port(node);
    for answer in [
        "-TRYAGAIN Multiple keys request during rehashing of slot\r\n".to_owned(),
        format!("-MOVED {slot} 127.0.0.1:{line}\r\n"),
        format!("-ASK {slot} 127.0.0.1:{line}\r\n"),
    ] {
        let answer: &'static str = Box::leak(answer.into_boxed_str());
        console(&l.conn, 0, &format!("SET {k} x")).await;
        l.lines.forget();
        l.lines.plan().answer = Some((format!("{node} UNLINK"), answer));
        l.conn.write(0, &WriteOp::Delete { keys: vec![KvBytes::text(k)] }).await.unwrap();
        assert!(l.lines.plan().answer.is_none(), "{answer}");
        assert_eq!(l.lines.count("UNLINK"), 2, "{answer}");
        assert_eq!(pings(&l, node), 2, "{answer}");
        assert_eq!(value(&l.conn, &format!("EXISTS {k}")).await, "0", "{answer}");
    }
}

/// Emptying the cluster: every master is asked first, then emptied in turn. The first takes long;
/// the others answered more than a second before they get their turn, and are asked again.
#[tokio::test(flavor = "multi_thread")]
async fn a_node_is_asked_again_a_second_after_its_last_answer() {
    let _serial = SERIAL.lock().await;
    let Some((l, masters, _)) = asked_setup("a_node_is_asked_again_a_second_after_its_last_answer").await else {
        return;
    };
    l.lines.plan().before = Some((
        format!("{} FLUSHDB", masters[0]),
        Box::new(|| Box::pin(tokio::time::sleep(Duration::from_millis(1500)))),
    ));
    console(&l.conn, 0, "FLUSHDB").await;
    assert!(l.lines.plan().before.is_none());
    assert_eq!(pings(&l, masters[0]), 1);
    for m in &masters[1..] {
        assert_eq!(pings(&l, *m), 2, "{m}");
    }
    assert_eq!(left(&l).await, 0);
}

/// A key that fails after part of it was written is named in the summary, with what to do: an
/// import that skips existing keys would keep it as it is. Here a stream whose entries are out of
/// order: the first is added, the second refused. Until 1.18.0 only the error was shown, and
/// importing again with "skip" left the key short for good without a word. It is said apart from
/// the keys that weren't imported at all, and counted once; those are counted as failed, not as
/// skipped (nothing here was there before).
#[tokio::test(flavor = "multi_thread")]
async fn a_key_written_only_in_part_is_named() {
    let targets = [url_target("TEST_REDIS_URL", false), url_target("TEST_REDIS_CLUSTER", true)];
    if targets.iter().all(Option::is_none) {
        eprintln!("SKIPPED a_key_written_only_in_part_is_named: TEST_REDIS_URL and TEST_REDIS_CLUSTER are not set");
    }
    for t in targets.into_iter().flatten() {
        with_keys(&t, |conn, p| async move {
            let db = t.db;
            let dir = TempDir::new();
            let path = dir.path().join("part.jsonl");
            std::fs::write(
                &path,
                format!(
                    "{{\"dbClientRedisExport\":1,\"mode\":\"json\",\"db\":0}}\n\
                     {{\"key\":\"{p}whole\",\"type\":\"string\",\"ttlMs\":-1,\"value\":\"v\"}}\n\
                     {{\"key\":\"{p}part\",\"type\":\"stream\",\"ttlMs\":-1,\"value\":{{\"entries\":[[\"5-0\",[[\"k\",\"v\"]]],[\"1-0\",[[\"k\",\"w\"]]]]}}}}\n\
                     {{\"key\":\"{p}one\",\"type\":\"stream\",\"ttlMs\":-1,\"value\":{{\"entries\":[[\"0-0\",[[\"k\",\"v\"]]]]}}}}\n"
                ),
            )
            .unwrap();
            let path = path.to_string_lossy().into_owned();
            for conflict in [Conflict::Skip, Conflict::Replace] {
                console(&conn, db, &format!("DEL {p}part {p}one")).await;
                let s = redis_file::import(conn.clone(), &RedisImport { db, path: path.clone(), conflict }, &job()).await.unwrap();
                let notes = s.notes.join(" | ");
                let v = serde_json::to_value(&s).unwrap();
                assert_eq!((&v["rows"], &v["skipped"], &v["failed"], &v["partly"]), (&1.into(), &0.into(), &1.into(), &1.into()), "{notes}");
                let partly: Vec<&String> = s.notes.iter().filter(|n| n.contains("可能只写了一部分")).collect();
                assert_eq!(partly.len(), 1, "{notes}");
                assert!(partly[0].contains(&format!("{p}part")) && !partly[0].contains(&format!("{p}one")), "{notes}");
                assert!(partly[0].contains("“已存在的 key”请选“覆盖”") && partly[0].contains("XADD"), "{notes}");
                // Not among those that weren't imported at all.
                let not = s.notes.iter().find(|n| n.contains("没有导入")).unwrap_or_else(|| panic!("{notes}"));
                assert!(not.starts_with("1 个 key 没有导入") && not.contains(&format!("{p}one")) && !not.contains(&format!("{p}part")), "{notes}");
                let Resp::Int { v } = console(&conn, db, &format!("XLEN {p}part")).await else { panic!() };
                assert_eq!(v, "1");
            }
        })
        .await;
    }
}

/// One server, sentinels and a cluster of the test's own (`TEST_REDIS_OWN_URL`,
/// `TEST_REDIS_SENTINEL_OWN`, `TEST_REDIS_CLUSTER_OWN`), those that are set.
fn own_targets(test: &str) -> Vec<Target> {
    let vars = ["TEST_REDIS_OWN_URL", "TEST_REDIS_SENTINEL_OWN", "TEST_REDIS_CLUSTER_OWN"];
    let targets = [url_target(vars[0], false), sentinel_target_in(vars[1]), url_target(vars[2], true)];
    for (var, t) in vars.iter().zip(&targets) {
        if t.is_none() {
            eprintln!("SKIPPED {test} with {var}: not set");
        }
    }
    targets.into_iter().flatten().collect()
}

/// The data nodes behind `conn` (address, whether a master): the one server, or those the
/// sentinels or the cluster know.
async fn data_nodes(t: &Target, conn: &Arc<dyn KeyValueConnection>) -> Vec<(String, bool)> {
    match (&t.cfg.redis, &t.cfg.host, t.cfg.port) {
        (None, Some(h), Some(p)) => vec![(format!("{h}:{p}"), true)],
        _ => conn
            .nodes()
            .await
            .expect("nodes")
            .into_iter()
            .filter(|n| n.role == "master" || n.role == "replica")
            .map(|n| (n.address, n.role == "master"))
            .collect(),
    }
}

/// Runs `body` with every master of `t` out of memory (`maxmemory` 1 byte: deleting works,
/// writing is refused), then lifts the limit, also when `body` fails.
async fn while_full<T>(t: &Target, conn: &Arc<dyn KeyValueConnection>, body: impl std::future::Future<Output = T>) -> T {
    let masters: Vec<String> = data_nodes(t, conn).await.into_iter().filter(|(_, m)| *m).map(|(a, _)| a).collect();
    assert!(!masters.is_empty());
    for m in &masters {
        let _: () = redis::cmd("CONFIG").arg("SET").arg("maxmemory").arg(1).query_async(&mut raw(m, t.password.as_deref()).await).await.unwrap();
    }
    let r = AssertUnwindSafe(body).catch_unwind().await;
    for m in &masters {
        let _: () = redis::cmd("CONFIG").arg("SET").arg("maxmemory").arg(0).query_async(&mut raw(m, t.password.as_deref()).await).await.unwrap();
    }
    r.unwrap_or_else(|p| std::panic::resume_unwind(p))
}

/// The kind of each outcome: "Written", "Failed"…
fn kinds(out: &[Outcome]) -> Vec<String> {
    out.iter().map(|o| format!("{o:?}").split('(').next().unwrap_or_default().to_owned()).collect()
}

fn exists(r: &Resp) -> bool {
    !matches!(r, Resp::Int { v } if v == "0")
}

/// Overwriting a key deletes it first, then writes it anew. A server out of memory takes the
/// delete and refuses the rest: the key that was there is gone, and the outcome says so, apart
/// from a key that wasn't there (only not written) and a string (one SET, refused whole: the old
/// value stays). The same on one server, behind sentinels and in a cluster.
#[tokio::test(flavor = "multi_thread")]
async fn an_overwrite_refused_after_the_delete_says_the_key_is_gone() {
    let _serial = SERIAL.lock().await;
    for t in own_targets("an_overwrite_refused_after_the_delete_says_the_key_is_gone") {
        let t = &t;
        with_keys(t, |conn, p| async move {
            let db = t.db;
            for line in [
                format!("HSET {p}h f v"),
                format!("RPUSH {p}l a b"),
                format!("SADD {p}s a b"),
                format!("ZADD {p}z 1 a"),
                format!("XADD {p}x 1-0 f v"),
                format!("SET {p}str old"),
                format!("HSET {p}ttl f v"),
                format!("PEXPIRE {p}ttl 600000"),
            ] {
                console(&conn, db, &line).await;
            }
            let names: Vec<Vec<u8>> = ["h", "l", "s", "z", "x", "str", "ttl"].iter().map(|n| format!("{p}{n}").into_bytes()).collect();
            let mut recs: Vec<KeyRecord> = conn.dump_keys(db, &names, DumpMode::Json).await.unwrap().into_iter().map(|r| r.expect("there")).collect();
            let mut none = recs[0].clone();
            none.key = format!("{p}none").into_bytes();
            recs.push(none);
            let out = while_full(t, &conn, conn.restore_keys(db, &recs, true)).await.unwrap();
            assert_eq!(kinds(&out), ["Lost", "Lost", "Lost", "Lost", "Lost", "Failed", "Lost", "Failed"], "{}: {out:?}", t.cfg.name);
            assert!(out.iter().all(|o| format!("{o:?}").contains("OOM")), "{out:?}");
            for n in ["h", "l", "s", "z", "x", "ttl", "none"] {
                assert!(!exists(&console(&conn, db, &format!("EXISTS {p}{n}")).await), "{}: {n}", t.cfg.name);
            }
            assert!(matches!(console(&conn, db, &format!("GET {p}str")).await, Resp::Str { v: KvBytes::Text(v) } if v == "old"));
        })
        .await;
    }
}

/// An account that may delete keys but not write hashes: overwriting a hash deletes it and isn't
/// let write it again. Gone, as with a full server. When the account may not ask whether a key is
/// there either, nobody can tell: it "may be only partly written", never "gone".
#[tokio::test(flavor = "multi_thread")]
async fn an_account_that_may_delete_but_not_write_says_the_key_is_gone() {
    let _serial = SERIAL.lock().await;
    for t in own_targets("an_account_that_may_delete_but_not_write_says_the_key_is_gone") {
        let t = &t;
        with_keys(t, |conn, p| async move {
            let db = t.db;
            let nodes = data_nodes(t, &conn).await;
            let tag = &uuid::Uuid::new_v4().simple().to_string()[..8];
            let user = format!("dbclient_nohset_{tag}");
            let secret = ["dbclient", "nohset", tag].join("-");
            let body = async {
                for (rule, want) in [(vec!["-hset"], "Lost"), (vec!["-hset", "-exists"], "PartlyWritten")] {
                    for (a, _) in &nodes {
                        let mut set = redis::cmd("ACL");
                        set.arg("SETUSER").arg(&user).arg("reset").arg("on").arg(format!(">{secret}")).arg("~*").arg("&*").arg("+@all");
                        for r in &rule {
                            set.arg(*r);
                        }
                        let _: () = set.query_async(&mut raw(a, t.password.as_deref()).await).await.unwrap();
                    }
                    console(&conn, db, &format!("HSET {p}h f v")).await;
                    let rec = conn.dump_keys(db, &[format!("{p}h").into_bytes()], DumpMode::Json).await.unwrap().remove(0).expect("there");
                    let mut cfg = t.cfg.clone();
                    cfg.user = Some(user.clone());
                    let limited = connect(&Target { cfg, password: Some(secret.clone()), sentinel_password: t.sentinel_password.clone(), db }).await;
                    let out = limited.restore_keys(db, &[rec], true).await.unwrap();
                    assert_eq!(kinds(&out), [want], "{} {rule:?}: {out:?}", t.cfg.name);
                    assert!(format!("{out:?}").contains("NOPERM"), "{out:?}");
                    assert!(!exists(&console(&conn, db, &format!("EXISTS {p}h")).await));
                    let _ = limited.close().await;
                }
            };
            let r = AssertUnwindSafe(body).catch_unwind().await;
            for (a, _) in &nodes {
                let _: () = redis::cmd("ACL").arg("DELUSER").arg(&user).query_async(&mut raw(a, t.password.as_deref()).await).await.unwrap();
            }
            if let Err(panic) = r {
                std::panic::resume_unwind(panic);
            }
        })
        .await;
    }
}

/// An import with the server out of memory: keys skipped because they were there, keys not
/// imported, and keys gone (deleted to be overwritten, not written again) are counted apart; up to
/// 2.0.0 the ones not imported were counted as skipped. The notes name the keys gone first, the
/// first five of each kind with the server's answer, then how many more; the answer's own full
/// stop isn't followed by another mark. Without failures the summary is as before.
#[tokio::test(flavor = "multi_thread")]
async fn an_import_counts_skipped_failed_and_gone_keys_apart() {
    let _serial = SERIAL.lock().await;
    for t in own_targets("an_import_counts_skipped_failed_and_gone_keys_apart") {
        let t = &t;
        with_keys(t, |conn, p| async move {
            let db = t.db;
            let dir = TempDir::new();
            for i in 0..7 {
                console(&conn, db, &format!("HSET {p}h{i} f old")).await;
            }
            console(&conn, db, &format!("SET {p}str old")).await;
            let hashes: Vec<Vec<u8>> = (0..7).map(|i| format!("{p}h{i}").into_bytes()).collect();
            let mut recs: Vec<KeyRecord> = conn.dump_keys(db, &hashes, DumpMode::Json).await.unwrap().into_iter().map(|r| r.expect("there")).collect();
            recs.extend(conn.dump_keys(db, &[format!("{p}str").into_bytes()], DumpMode::Json).await.unwrap().into_iter().map(|r| r.expect("there")));
            let fresh = |i: usize| {
                let mut r = recs[0].clone();
                r.key = format!("{p}new{i}").into_bytes();
                r
            };
            let file = |name: &str, recs: &[KeyRecord]| {
                let path = dir.path().join(name);
                let mut text = String::from("{\"dbClientRedisExport\":1,\"mode\":\"json\",\"db\":0}\n");
                for r in recs {
                    text.push_str(&redis_file::encode_record(r));
                    text.push('\n');
                }
                std::fs::write(&path, text).unwrap();
                path.to_string_lossy().into_owned()
            };
            let check_marks = |notes: &str| {
                assert!(notes.contains("'maxmemory'."), "{notes}");
                for bad in ["'.；", "'.。", "'.;", "'..", "'.,", "'.，"] {
                    assert!(!notes.contains(bad), "{bad} in {notes}");
                }
            };

            // Skipping existing keys: the string is skipped, the seven new ones fail.
            let skip: Vec<KeyRecord> = std::iter::once(recs[7].clone()).chain((0..7).map(fresh)).collect();
            let path = file("skip.jsonl", &skip);
            let s = while_full(t, &conn, redis_file::import(conn.clone(), &RedisImport { db, path, conflict: Conflict::Skip }, &job())).await.unwrap();
            let v = serde_json::to_value(&s).unwrap();
            let notes = s.notes.join(" | ");
            assert_eq!((&v["rows"], &v["skipped"], &v["failed"], v.get("lost"), v.get("partly")), (&0.into(), &1.into(), &7.into(), None, None), "{}: {notes}", t.cfg.name);
            assert!(s.notes.iter().any(|n| n == "1 个 key 已经存在，按设置跳过（没有改动）"), "{notes}");
            let failed = s.notes.iter().find(|n| n.starts_with("7 个 key 没有导入：")).unwrap_or_else(|| panic!("{notes}"));
            assert!(failed.contains(&format!("{p}new0：OOM")) && failed.ends_with("还有 2 个没有列出来"), "{failed}");
            check_marks(&notes);

            // Overwriting: the seven hashes are gone, the string and the new key aren't imported.
            let over: Vec<KeyRecord> = recs.iter().cloned().chain(std::iter::once(fresh(0))).collect();
            let path = file("over.jsonl", &over);
            let s = while_full(t, &conn, redis_file::import(conn.clone(), &RedisImport { db, path, conflict: Conflict::Replace }, &job())).await.unwrap();
            let v = serde_json::to_value(&s).unwrap();
            let notes = s.notes.join(" | ");
            assert_eq!((&v["rows"], &v["skipped"], &v["failed"], &v["lost"], v.get("partly")), (&0.into(), &0.into(), &2.into(), &7.into(), None), "{}: {notes}", t.cfg.name);
            let at = |head: &str| s.notes.iter().position(|n| n.starts_with(head)).unwrap_or_else(|| panic!("{head} in {notes}"));
            let (gone_at, failed_at) = (at("7 个 key 原来的已经删掉，新的没写进去，现在库里没有了："), at("2 个 key 没有导入："));
            assert!(gone_at < failed_at, "the keys gone come first: {notes}");
            let gone = &s.notes[gone_at];
            assert!(gone.contains(&format!("{p}h0：OOM")) && gone.ends_with("还有 2 个没有列出来"), "{gone}");
            let failed = &s.notes[failed_at];
            assert!(failed.contains(&format!("{p}str：OOM")) && failed.contains(&format!("{p}new0：OOM")), "{failed}");
            check_marks(&notes);
            assert!(!exists(&console(&conn, db, &format!("EXISTS {p}h0")).await));
            assert!(matches!(console(&conn, db, &format!("GET {p}str")).await, Resp::Str { v: KvBytes::Text(v) } if v == "old"));

            // Nothing failing: skipped and imported, and nothing more in the summary than before.
            let path = file("calm.jsonl", &skip);
            let s = redis_file::import(conn.clone(), &RedisImport { db, path, conflict: Conflict::Skip }, &job()).await.unwrap();
            let v = serde_json::to_value(&s).unwrap();
            assert_eq!((&v["rows"], &v["skipped"], v.get("failed"), v.get("lost"), v.get("partly")), (&7.into(), &1.into(), None, None, None), "{v}");
            assert_eq!(s.notes, ["1 个 key 已经存在，按设置跳过（没有改动）"]);
        })
        .await;
    }
}

/// Files written before 1.2.0 (only the groups' positions) still import; a pending entry whose
/// message was deleted before the export cannot come back, and the summary says so.
#[tokio::test(flavor = "multi_thread")]
async fn stream_groups_old_files_and_deleted_pending() {
    let Some(t) = url_target("TEST_REDIS_URL", false) else {
        return;
    };
    with_keys(&t, |conn, p| async move {
        let db = t.db;
        let dir = TempDir::new();
        let old = dir.path().join("old.jsonl");
        std::fs::write(
            &old,
            format!(
                "{{\"dbClientRedisExport\":1,\"mode\":\"json\",\"db\":0}}\n\
                 {{\"key\":\"{p}old\",\"type\":\"stream\",\"ttlMs\":-1,\"value\":{{\"entries\":[[\"1-0\",[[\"k\",\"v\"]]],[\"2-0\",[[\"k\",\"w\"]]]],\"lastId\":\"7-0\",\"groups\":[{{\"name\":\"g\",\"lastDeliveredId\":\"1-0\"}}]}}}}\n"
            ),
        )
        .unwrap();
        let s = redis_file::import(conn.clone(), &RedisImport { db, path: old.to_string_lossy().into_owned(), conflict: Conflict::Skip }, &job()).await.unwrap();
        assert_eq!(s.rows, 1, "{:?}", s.notes);
        assert!(s.notes.iter().any(|n| n.contains("1.2.0 以前")), "{:?}", s.notes);
        let r = conn.dump_keys(db, &[format!("{p}old").into_bytes()], DumpMode::Json).await.unwrap().remove(0).unwrap();
        let Body::Stream { entries, meta, groups } = r.body else { panic!() };
        assert_eq!(entries.len(), 2);
        assert_eq!(meta.last_id.as_deref(), Some("7-0"));
        assert_eq!((groups[0].name.as_str(), groups[0].last_delivered_id.as_str()), ("g", "1-0"));
        assert!(groups[0].pending.is_empty());

        // 1-0 delivered to c, then deleted: still in the PEL at export, gone on import.
        for l in [
            format!("XADD {p}lost 1-0 a 1"),
            format!("XADD {p}lost 2-0 a 2"),
            format!("XGROUP CREATE {p}lost g 0"),
            format!("XREADGROUP GROUP g c COUNT 2 STREAMS {p}lost >"),
            format!("XDEL {p}lost 1-0"),
        ] {
            console(&conn, db, &l).await;
        }
        let path = dir.path().join("lost.jsonl").to_string_lossy().into_owned();
        redis_file::export(conn.clone(), "test".into(), &RedisExport { db, keys: vec![KvBytes::text(format!("{p}lost"))], pattern: None, mode: DumpMode::Json, path: path.clone() }, &job()).await.unwrap();
        console(&conn, db, &format!("DEL {p}lost")).await;
        let s = redis_file::import(conn.clone(), &RedisImport { db, path, conflict: Conflict::Skip }, &job()).await.unwrap();
        assert!(s.notes.iter().any(|n| n.contains("还原了 1 条")), "{:?}", s.notes);
        assert!(s.notes.iter().any(|n| n.contains("1 条待确认消息对应的消息导出时已经从 Stream 里删掉了")), "{:?}", s.notes);
        let r = conn.dump_keys(db, &[format!("{p}lost").into_bytes()], DumpMode::Json).await.unwrap().remove(0).unwrap();
        let Body::Stream { groups, .. } = r.body else { panic!() };
        let pel: Vec<&str> = groups[0].pending.iter().map(|e| e.id.as_str()).collect();
        assert_eq!(pel, ["2-0"]);
    })
    .await;
}

/// 100 000 keys (90 000 strings, 10 000 hashes of 10 fields) imported from a file, then exported
/// in both formats; prints the times and file sizes. Ignored by default:
/// `cargo test --release --test redis_cluster redis_transfer_perf -- --ignored --nocapture`
async fn transfer_perf(t: &Target, label: &str) {
    with_keys(t, |conn, p| async move {
        let db = t.db;
        let dir = TempDir::new();
        let src = dir.path().join("src.jsonl");
        let mut text = String::from("{\"dbClientRedisExport\":1,\"mode\":\"json\",\"exportedAtMs\":0,\"source\":\"perf\",\"db\":0}\n");
        for i in 0..90_000 {
            let value = format!("{{\\\"id\\\":{i},\\\"name\\\":\\\"user {i}\\\",\\\"plan\\\":\\\"pro\\\",\\\"tags\\\":[\\\"a\\\",\\\"b\\\"]}}");
            let ttl = if i % 3 == 0 { 3_600_000 } else { -1 };
            text.push_str(&format!("{{\"key\":\"{p}s:{i}\",\"type\":\"string\",\"ttlMs\":{ttl},\"value\":\"{value}\"}}\n"));
        }
        for i in 0..10_000 {
            let fields: Vec<String> = (0..10).map(|f| format!("[\"field{f}\",\"value {i}-{f}\"]")).collect();
            text.push_str(&format!("{{\"key\":\"{p}h:{i}\",\"type\":\"hash\",\"ttlMs\":-1,\"value\":[{}]}}\n", fields.join(",")));
        }
        std::fs::write(&src, text).unwrap();
        let size = |path: &std::path::Path| std::fs::metadata(path).unwrap().len() as f64 / 1_048_576.0;

        let started = Instant::now();
        let s = redis_file::import(conn.clone(), &RedisImport { db, path: src.to_string_lossy().into_owned(), conflict: Conflict::Skip }, &job()).await.expect("import");
        assert_eq!(s.rows, 100_000, "{:?}", s.notes);
        println!("{label}: import 100 000 keys (JSON Lines, {:.1} MiB): {:.2} s", size(&src), started.elapsed().as_secs_f64());

        for mode in [DumpMode::Json, DumpMode::Dump] {
            let out = dir.path().join(format!("{mode:?}.jsonl"));
            let started = Instant::now();
            let s = redis_file::export(conn.clone(), "perf".into(), &RedisExport { db, keys: Vec::new(), pattern: Some(format!("{p}*")), mode, path: out.to_string_lossy().into_owned() }, &job())
                .await
                .expect("export");
            assert_eq!(s.rows, 100_000);
            println!("{label}: export 100 000 keys ({mode:?}, {:.1} MiB): {:.2} s", size(&out), started.elapsed().as_secs_f64());
        }
        let dump = dir.path().join("Dump.jsonl");
        let started = Instant::now();
        let s = redis_file::import(conn.clone(), &RedisImport { db, path: dump.to_string_lossy().into_owned(), conflict: Conflict::Replace }, &job()).await.expect("import dump");
        assert_eq!(s.rows, 100_000, "{:?}", s.notes);
        println!("{label}: import 100 000 keys (DUMP, replace): {:.2} s", started.elapsed().as_secs_f64());
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn redis_transfer_perf() {
    let _serial = SERIAL.lock().await;
    if let Some(t) = url_target("TEST_REDIS_URL", false) {
        transfer_perf(&t, "standalone").await;
    }
    if let Some(t) = url_target("TEST_REDIS_CLUSTER", true) {
        transfer_perf(&t, "cluster").await;
    }
}

/// A scratch folder removed on drop.
struct TempDir(std::path::PathBuf);

impl TempDir {
    fn new() -> Self {
        let p =
            std::env::temp_dir().join(format!("dbclient-redis-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&p).unwrap();
        Self(p)
    }
    fn path(&self) -> &std::path::Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
