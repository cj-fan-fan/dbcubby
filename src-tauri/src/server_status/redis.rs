//! Redis: `INFO`, `CLIENT LIST`, `SLOWLOG GET`, `CLIENT KILL`.

use std::collections::HashMap;
use std::time::Duration;

use redis::aio::MultiplexedConnection;
use redis::Value;

use super::{
    denied, human_duration, Counter, Metric, Notice, SessionRow, SizeRow, Sizes, SlowEntry,
    Snapshot,
};
use crate::drivers::redis::map_err;
use crate::drivers::AnyConnection;
use crate::error::{DbError, DbResult};

const TIMEOUT: Duration = Duration::from_secs(10);
const SLOWLOG_ENTRIES: &str = "50";

fn client_hint() -> &'static str {
    trs!(SERVER_STATUS_NEEDS_PERMISSION_CLIENT_COMMAND_ACL)
}

fn conn(c: &AnyConnection) -> DbResult<MultiplexedConnection> {
    c.key_value()?
        .redis_conn()
        .ok_or_else(|| DbError::unsupported(trs!(SERVER_STATUS_NOT_REDIS_CONNECTION)))
}

async fn run<T: redis::FromRedisValue>(
    c: &mut MultiplexedConnection,
    args: &[&str],
) -> DbResult<T> {
    let mut cmd = redis::cmd(args[0]);
    for a in &args[1..] {
        cmd.arg(*a);
    }
    tokio::time::timeout(TIMEOUT, cmd.query_async::<T>(c))
        .await
        .map_err(|_| DbError::connection(trs!(SERVER_STATUS_REDIS_DIDNT_RESPOND_WITHIN_10_SECONDS)))?
        .map_err(map_err)
}

pub async fn snapshot(c: &AnyConnection) -> DbResult<Snapshot> {
    let rc = conn(c)?;
    let mut snap = Snapshot::default();
    let (mut c1, mut c2, mut c3) = (rc.clone(), rc.clone(), rc);
    // One round trip for all three.
    let (info, clients, slow) = tokio::join!(
        run::<String>(&mut c1, &["INFO"]),
        run::<String>(&mut c2, &["CLIENT", "LIST"]),
        run::<Value>(&mut c3, &["SLOWLOG", "GET", SLOWLOG_ENTRIES]),
    );
    let info = match info {
        Ok(i) => parse_info(&i),
        Err(e) if e.kind == crate::error::ErrorKind::Connection => return Err(e),
        Err(e) => {
            snap.notices.push(Notice::new(
                "metrics",
                tr!(SERVER_STATUS_CANT_READ_INFO_MESSAGE, message = e.message),
                trs!(SERVER_STATUS_NEEDS_PERMISSION_INFO_COMMAND_ACL),
            ));
            HashMap::new()
        }
    };
    match clients {
        Ok(text) => snap.sessions = parse_clients(&text),
        Err(e) if denied(&e) => snap.notices.push(Notice::new(
            "sessions",
            trs!(SERVER_STATUS_CANT_SEE_CLIENT_LIST),
            client_hint(),
        )),
        Err(e) => snap.notices.push(Notice::new(
            "sessions",
            tr!(
                SERVER_STATUS_CANT_READ_CLIENT_LIST_MESSAGE,
                message = e.message
            ),
            client_hint(),
        )),
    }
    match slow {
        Ok(v) => snap.slowlog = parse_slowlog(&v),
        Err(e) => snap.notices.push(Notice::new(
            "slowlog",
            tr!(
                SERVER_STATUS_CANT_READ_SLOW_LOG_MESSAGE,
                message = e.message
            ),
            trs!(SERVER_STATUS_NEEDS_PERMISSION_SLOWLOG_COMMAND_ACL),
        )),
    }
    if let Some(cl) = c.key_value()?.redis().and_then(|r| r.cluster()) {
        let node = cl.masters().into_iter().next().unwrap_or_default();
        snap.notices.push(Notice::new(
            "metrics",
            tr!(SERVER_STATUS_CLUSTER_METRICS_CLIENTS_SLOW_LOG, node),
            trs!(SERVER_STATUS_SEE_CLUSTER_NODES_EACH_NODES),
        ));
    }
    let (m, counters) = metrics(&info);
    snap.metrics = m;
    snap.counters = counters;
    Ok(snap)
}

/// `INFO` → `field → value` (every section).
pub fn parse_info(text: &str) -> HashMap<String, String> {
    text.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .collect()
}

/// `db0:keys=12,expires=1,avg_ttl=0` → (db0, keys, expires).
pub fn keyspace(info: &HashMap<String, String>) -> Vec<(String, i64, i64)> {
    let mut v: Vec<(String, i64, i64)> = info
        .iter()
        .filter(|(k, _)| k.starts_with("db") && k[2..].chars().all(|c| c.is_ascii_digit()))
        .map(|(k, v)| {
            let f: HashMap<&str, i64> = v
                .split(',')
                .filter_map(|p| p.split_once('='))
                .filter_map(|(a, b)| Some((a, b.parse().ok()?)))
                .collect();
            (
                k.clone(),
                f.get("keys").copied().unwrap_or(0),
                f.get("expires").copied().unwrap_or(0),
            )
        })
        .collect();
    v.sort_by_key(|(k, _, _)| k[2..].parse::<u32>().unwrap_or(0));
    v
}

pub fn metrics(info: &HashMap<String, String>) -> (Vec<Metric>, Vec<Counter>) {
    let num = |k: &str| info.get(k).and_then(|v| v.parse::<f64>().ok());
    let mut m = Vec::new();
    if let Some(used) = info.get("used_memory_human") {
        let mut x = Metric::new("memory", trs!(SERVER_STATUS_MEMORY), used.clone());
        let max = num("maxmemory").unwrap_or(0.0);
        if max > 0.0 {
            let pct = num("used_memory").unwrap_or(0.0) / max * 100.0;
            x = x
                .detail(tr!(
                    SERVER_STATUS_LIMIT_INFO_PCT,
                    info = info.get("maxmemory_human").cloned().unwrap_or_default(),
                    pct = format!("{:.0}", pct)
                ))
                .warn(pct >= 80.0);
        } else if let Some(peak) = info.get("used_memory_peak_human") {
            x = x.detail(tr!(SERVER_STATUS_PEAK_PEAK, peak));
        }
        m.push(x);
    }
    if let Some(n) = num("connected_clients") {
        let mut x = Metric::new(
            "connections",
            trs!(SERVER_STATUS_CLIENTS),
            format!("{n:.0}"),
        );
        if let Some(b) = num("blocked_clients").filter(|b| *b > 0.0) {
            x = x.detail(tr!(SERVER_STATUS_B_BLOCKED, blocked = format!("{:.0}", b)));
        }
        m.push(x);
    }
    if let Some(n) = num("instantaneous_ops_per_sec") {
        m.push(
            Metric::new(
                "opsNow",
                trs!(SERVER_STATUS_COMMANDS_PER_SECOND),
                format!("{n:.0}"),
            )
            .detail(trs!(SERVER_STATUS_SERVERS_OWN_INSTANTANEOUS_ESTIMATE)),
        );
    }
    if let (Some(h), Some(miss)) = (num("keyspace_hits"), num("keyspace_misses")) {
        if h + miss > 0.0 {
            let rate = h / (h + miss) * 100.0;
            m.push(
                Metric::new(
                    "hitRate",
                    trs!(SERVER_STATUS_HIT_RATE),
                    format!("{rate:.1}%"),
                )
                .detail(tr!(
                    SERVER_STATUS_H_HITS_MISS_MISSES,
                    hits = format!("{:.0}", h),
                    misses = format!("{:.0}", miss)
                ))
                .warn(rate < 80.0),
            );
        } else {
            m.push(
                Metric::new("hitRate", trs!(SERVER_STATUS_HIT_RATE), "—")
                    .detail(trs!(SERVER_STATUS_NOTHING_READ_YET)),
            );
        }
    }
    let ks = keyspace(info);
    if !ks.is_empty() {
        let total: i64 = ks.iter().map(|(_, k, _)| k).sum();
        let list = ks
            .iter()
            .map(|(db, k, _)| format!("{db} {k}"))
            .collect::<Vec<_>>()
            .join(" · ");
        m.push(Metric::new("keys", trs!(SERVER_STATUS_KEYS), total.to_string()).detail(list));
    }
    if let Some(up) = num("uptime_in_seconds") {
        m.push(Metric::new(
            "uptime",
            trs!(SERVER_STATUS_UPTIME),
            human_duration(up),
        ));
    }
    let mut counters = Vec::new();
    if let Some(n) = num("total_commands_processed") {
        counters.push(Counter::new("commands", trs!(SERVER_STATUS_COMMANDS_S), n));
    }
    if let Some(n) = num("total_net_input_bytes") {
        counters.push(Counter::new("netIn", trs!(SERVER_STATUS_BYTES_S), n));
    }
    (m, counters)
}

/// `CLIENT LIST`: one line per client, `field=value` separated by spaces.
pub fn parse_clients(text: &str) -> Vec<SessionRow> {
    text.lines()
        .filter(|l| !l.trim().is_empty())
        .map(|line| {
            let f: HashMap<&str, &str> =
                line.split(' ').filter_map(|p| p.split_once('=')).collect();
            let get = |k: &str| f.get(k).filter(|v| !v.is_empty()).map(|v| (*v).to_owned());
            let secs = |k: &str| f.get(k).and_then(|v| v.parse::<f64>().ok());
            let flags = f.get("flags").copied().unwrap_or("");
            let cmd = get("cmd").filter(|c| c != "NULL");
            let blocked = flags.contains('b');
            let idle_secs = secs("idle");
            // Blocked (BLPOP…) and pub/sub clients are the ones "doing" something.
            let busy = blocked || flags.contains('P') || flags.contains('x');
            let system = flags.contains('S') || flags.contains('M') || flags.contains('T');
            SessionRow {
                id: get("id").unwrap_or_default(),
                user: get("user"),
                database: get("db").map(|d| format!("db{d}")),
                client: get("addr"),
                app: get("name"),
                state: Some(flag_words(flags)),
                idle: !busy,
                wait: blocked.then(|| trs!(SERVER_STATUS_BLOCKING_COMMAND).to_owned()),
                lock_wait: false,
                running_ms: if busy {
                    idle_secs.map(|s| s * 1000.0)
                } else {
                    None
                },
                conn_ms: secs("age").map(|s| s * 1000.0),
                idle_ms: if busy {
                    None
                } else {
                    idle_secs.map(|s| s * 1000.0)
                },
                query: None,
                command: cmd,
                system,
                ..Default::default()
            }
        })
        .collect()
}

fn flag_words(flags: &str) -> String {
    let mut w = Vec::new();
    for (c, word) in [
        ('b', trs!(SERVER_STATUS_BLOCKED)),
        ('P', trs!(SERVER_STATUS_SUBSCRIBED)),
        ('x', trs!(SERVER_STATUS_TRANSACTION)),
        ('M', trs!(SERVER_STATUS_PRIMARY)),
        ('S', trs!(SERVER_STATUS_REPLICA)),
        ('T', trs!(SERVER_STATUS_NO_TOUCH)),
        ('O', "MONITOR"),
    ] {
        if flags.contains(c) {
            w.push(word);
        }
    }
    if w.is_empty() {
        trs!(SERVER_STATUS_NORMAL).into()
    } else {
        w.join(trs!(SERVER_STATUS_LIST_SEP))
    }
}

pub fn parse_slowlog(v: &Value) -> Vec<SlowEntry> {
    let Value::Array(items) = v else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|e| {
            let Value::Array(parts) = e else { return None };
            let int = |i: usize| match parts.get(i) {
                Some(Value::Int(n)) => Some(*n),
                _ => None,
            };
            let s = |i: usize| match parts.get(i) {
                Some(Value::BulkString(b)) => {
                    Some(String::from_utf8_lossy(b).into_owned()).filter(|s| !s.is_empty())
                }
                Some(Value::SimpleString(t)) => Some(t.clone()).filter(|s| !s.is_empty()),
                _ => None,
            };
            let command = match parts.get(3) {
                Some(Value::Array(args)) => args
                    .iter()
                    .map(|a| match a {
                        Value::BulkString(b) => quote_arg(&String::from_utf8_lossy(b)),
                        Value::SimpleString(t) => quote_arg(t),
                        Value::Int(n) => n.to_string(),
                        _ => String::new(),
                    })
                    .collect::<Vec<_>>()
                    .join(" "),
                _ => String::new(),
            };
            Some(SlowEntry {
                id: int(0)?,
                at: int(1)?,
                micros: int(2)?,
                command,
                client: s(4),
                name: s(5),
            })
        })
        .collect()
}

fn quote_arg(a: &str) -> String {
    if !a.is_empty()
        && a.chars()
            .all(|c| !c.is_whitespace() && c != '"' && c != '\'')
    {
        a.to_owned()
    } else {
        format!("\"{}\"", a.replace('\\', "\\\\").replace('"', "\\\""))
    }
}

pub async fn sizes(c: &AnyConnection) -> DbResult<Sizes> {
    let mut rc = conn(c)?;
    let info = parse_info(&run::<String>(&mut rc, &["INFO", "keyspace"]).await?);
    Ok(Sizes {
        databases: keyspace(&info)
            .into_iter()
            .map(|(db, keys, _)| SizeRow {
                name: db,
                rows: Some(keys),
                ..Default::default()
            })
            .collect(),
        ..Default::default()
    })
}

pub async fn kill(c: &AnyConnection, id: &str) -> DbResult<()> {
    let n: u64 = id
        .parse()
        .map_err(|_| DbError::config(tr!(SERVER_STATUS_NOT_REDIS_CLIENT_ID_ID, id)))?;
    let mut rc = conn(c)?;
    let killed: i64 = run(&mut rc, &["CLIENT", "KILL", "ID", &n.to_string()])
        .await
        .map_err(|e| {
            if denied(&e) {
                DbError::query(tr!(SERVER_STATUS_NO_PERMISSION_DISCONNECT_CLIENT_N, n))
                    .with_detail(e.message)
                    .with_hint(client_hint())
                    .with_code("PERMISSION")
            } else {
                e
            }
        })?;
    if killed > 0 {
        Ok(())
    } else {
        Err(DbError::query(tr!(SERVER_STATUS_CLIENT_N_NOT_FOUND_MAY, n)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const INFO: &str = "# Server\r\nredis_version:7.4.1\r\nuptime_in_seconds:86500\r\n\r\n# Clients\r\nconnected_clients:3\r\nblocked_clients:1\r\n\r\n# Memory\r\nused_memory:1048576\r\nused_memory_human:1.00M\r\nused_memory_peak_human:2.00M\r\nmaxmemory:0\r\n\r\n# Stats\r\ntotal_commands_processed:5000\r\ninstantaneous_ops_per_sec:12\r\nkeyspace_hits:90\r\nkeyspace_misses:10\r\n\r\n# Keyspace\r\ndb0:keys=120,expires=3,avg_ttl=0\r\ndb10:keys=1,expires=0,avg_ttl=0\r\ndb2:keys=7,expires=0,avg_ttl=0\r\n";

    #[test]
    fn info_summary() {
        let info = parse_info(INFO);
        assert_eq!(info["redis_version"], "7.4.1");
        let ks = keyspace(&info);
        assert_eq!(
            ks.iter().map(|k| k.0.as_str()).collect::<Vec<_>>(),
            ["db0", "db2", "db10"]
        );
        let (m, c) = metrics(&info);
        let get = |k: &str| m.iter().find(|m| m.key == k).unwrap();
        assert_eq!(get("memory").value, "1.00M");
        assert_eq!(get("memory").detail.as_deref(), Some("峰值 2.00M"));
        assert_eq!(get("connections").detail.as_deref(), Some("1 个阻塞中"));
        assert_eq!(get("hitRate").value, "90.0%");
        assert_eq!(get("keys").value, "128");
        assert_eq!(
            get("keys").detail.as_deref(),
            Some("db0 120 · db2 7 · db10 1")
        );
        assert_eq!(get("uptime").value, "1 天 0 小时");
        assert_eq!(c[0], Counter::new("commands", "命令 / 秒", 5000.0));
    }

    #[test]
    fn client_list() {
        let text = "id=3 addr=127.0.0.1:50001 laddr=127.0.0.1:6379 fd=8 name= age=100 idle=0 flags=N db=0 sub=0 psub=0 multi=-1 cmd=client|list user=default\n\
id=7 addr=10.0.0.2:40000 laddr=127.0.0.1:6379 fd=9 name=worker age=50 idle=12 flags=b db=3 sub=0 psub=0 multi=-1 cmd=blpop user=app\n\
id=8 addr=10.0.0.3:40001 laddr=127.0.0.1:6379 fd=10 name= age=5000 idle=4000 flags=N db=0 sub=0 psub=0 multi=-1 cmd=get user=default\n";
        let rows = parse_clients(text);
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[1].id, "7");
        assert!(!rows[1].idle);
        assert_eq!(rows[1].running_ms, Some(12_000.0));
        assert_eq!(rows[1].database.as_deref(), Some("db3"));
        assert_eq!(rows[1].app.as_deref(), Some("worker"));
        assert_eq!(rows[1].command.as_deref(), Some("blpop"));
        assert_eq!(rows[1].state.as_deref(), Some("阻塞"));
        assert!(rows[2].idle);
        assert_eq!(rows[2].idle_ms, Some(4_000_000.0));
        assert_eq!(rows[2].conn_ms, Some(5_000_000.0));
        assert_eq!(rows[0].app, None);
    }

    #[test]
    fn slowlog_entries() {
        let v = Value::Array(vec![Value::Array(vec![
            Value::Int(14),
            Value::Int(1_700_000_000),
            Value::Int(15_000),
            Value::Array(vec![
                Value::BulkString(b"SET".to_vec()),
                Value::BulkString(b"k".to_vec()),
                Value::BulkString(b"a b".to_vec()),
            ]),
            Value::BulkString(b"127.0.0.1:5000".to_vec()),
            Value::BulkString(Vec::new()),
        ])]);
        let s = parse_slowlog(&v);
        assert_eq!(s[0].command, "SET k \"a b\"");
        assert_eq!(s[0].micros, 15_000);
        assert_eq!(s[0].client.as_deref(), Some("127.0.0.1:5000"));
        assert_eq!(s[0].name, None);
    }
}
