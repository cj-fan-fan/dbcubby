//! Reading keys whole (type, TTL, value or `DUMP` payload) for export, and writing them back
//! for import. Pipelined per batch: a batch of keys costs three round trips in JSON mode
//! (types + TTLs, lengths, values) and one in DUMP mode; big collections are read in pages
//! (`HSCAN`, `SSCAN`, `LRANGE`, `ZRANGE`, `XRANGE` chunks) so the server is never blocked by
//! one huge reply. Generic over the connection like the rest of the driver; in a cluster a
//! batch goes to one node and redirect errors make the caller retry key by key.
//!
//! The file format is in `transfer/redis.rs`.

use redis::aio::ConnectionLike;
use redis::Value;
use serde::{Deserialize, Serialize};

use super::{length_command, timed};
use crate::error::{DbError, DbResult};

/// A collection bigger than this is read in pages instead of with one command.
const WHOLE_LIMIT: u64 = 5_000;
/// Page size for big collections, and elements per write command on import.
const CHUNK: usize = 1_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DumpMode {
    /// Type and value as readable JSON (portable across versions and to other products).
    Json,
    /// `DUMP` payloads (exact, fast; `RESTORE` needs the same or a newer RDB version).
    Dump,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct StreamGroup {
    pub name: String,
    pub last_delivered_id: String,
    /// `entries-read` (Redis 7+; `None` when unknown: older servers, old files), which the
    /// server needs to compute the group's lag.
    pub entries_read: Option<u64>,
    /// Consumers by name (also those with nothing pending).
    pub consumers: Vec<String>,
    /// The pending entries list: delivered to a consumer and not acknowledged yet.
    pub pending: Vec<PendingEntry>,
    /// Read from a file written before 1.2.0, which kept only the group's position (no
    /// consumers or pending entries).
    pub position_only: bool,
}

/// One entry of a group's PEL.
#[derive(Debug, Clone, PartialEq)]
pub struct PendingEntry {
    pub id: String,
    pub consumer: String,
    /// Times delivered.
    pub deliveries: u64,
    /// Milliseconds since last delivered, when exported. Import sets the same idle time, so
    /// the time between export and import does not count.
    pub idle_ms: u64,
}

/// `XINFO STREAM` counters that are not in the entries themselves.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct StreamMeta {
    /// Last generated id, so new ids continue after it.
    pub last_id: Option<String>,
    /// `entries-added` (Redis 7+): all entries ever added, for the groups' lag.
    pub entries_added: Option<u64>,
    /// `max-deleted-entry-id` (Redis 7+).
    pub max_deleted_id: Option<String>,
}

/// Field / value pairs (hash fields, stream entry fields).
pub type Pairs = Vec<(Vec<u8>, Vec<u8>)>;
/// Stream entries: id and fields.
pub type Entries = Vec<(String, Pairs)>;

#[derive(Debug, Clone, PartialEq)]
pub enum Body {
    String(Vec<u8>),
    Hash(Vec<(Vec<u8>, Vec<u8>)>),
    List(Vec<Vec<u8>>),
    Set(Vec<Vec<u8>>),
    /// Scores as the server formats them (full precision, `inf`).
    Zset(Vec<(Vec<u8>, String)>),
    Stream {
        entries: Entries,
        meta: StreamMeta,
        /// Consumer groups: position, consumers and pending entries.
        groups: Vec<StreamGroup>,
    },
    /// `DUMP` payload (DUMP mode, and types JSON cannot describe, such as module types).
    Dump(Vec<u8>),
}

/// One exported key.
#[derive(Debug, Clone, PartialEq)]
pub struct KeyRecord {
    pub key: Vec<u8>,
    /// `TYPE` ("string", "hash", … or a module type name).
    pub key_type: String,
    /// Remaining time to live in milliseconds; -1 = none.
    pub ttl_ms: i64,
    pub body: Body,
}

/// What happened to one record on import.
#[derive(Debug, Clone, PartialEq)]
pub enum Outcome {
    Written,
    /// The key exists and existing keys are kept.
    Skipped,
    Failed(String),
    /// It failed after some of its commands were done: the key may be there only in part, and an
    /// import that keeps existing keys would keep it so.
    PartlyWritten(String),
    /// Overwriting: the key was there and its `DEL` took it (answered 1), what was to replace it
    /// was refused, and the key isn't there now (`EXISTS` answered 0). What was there is gone.
    Lost(String),
}

/// Redirect / cluster-state codes: the caller retries key by key through the slot.
pub fn is_redirect(e: &DbError) -> bool {
    matches!(
        e.code.as_deref(),
        Some("MOVED" | "ASK" | "TRYAGAIN" | "CLUSTERDOWN")
    )
}

fn server_error(v: &Value) -> Option<DbError> {
    match v {
        Value::ServerError(e) => {
            let mut err = DbError::query(e.details().unwrap_or(e.code()).to_owned());
            err.code = Some(e.code().to_owned());
            Some(err)
        }
        _ => None,
    }
}

fn bytes(v: Value) -> Vec<u8> {
    match v {
        Value::BulkString(b) => b,
        Value::SimpleString(s) => s.into_bytes(),
        Value::Int(i) => i.to_string().into_bytes(),
        Value::Double(d) => d.to_string().into_bytes(),
        Value::VerbatimString { text, .. } => text.into_bytes(),
        _ => Vec::new(),
    }
}

fn text(v: Value) -> String {
    String::from_utf8_lossy(&bytes(v)).into_owned()
}

fn int(v: &Value) -> Option<i64> {
    match v {
        Value::Int(i) => Some(*i),
        Value::BulkString(b) => std::str::from_utf8(b).ok()?.parse().ok(),
        _ => None,
    }
}

fn items(v: Value) -> Vec<Value> {
    match v {
        Value::Array(a) | Value::Set(a) => a,
        Value::Map(m) => m.into_iter().flat_map(|(k, v)| [k, v]).collect(),
        _ => Vec::new(),
    }
}

fn pairs(v: Value) -> Vec<(Vec<u8>, Vec<u8>)> {
    let mut out = Vec::new();
    let mut it = items(v).into_iter();
    while let (Some(a), Some(b)) = (it.next(), it.next()) {
        out.push((bytes(a), bytes(b)));
    }
    out
}

/// Fails on the first error reply of a pipeline (redirects keep their code).
fn check(values: &[Value], key_of: impl Fn(usize) -> Vec<u8>) -> DbResult<()> {
    for (i, v) in values.iter().enumerate() {
        if let Some(mut e) = server_error(v) {
            if !is_redirect(&e) {
                e.message = tr!(
                    DRIVERS_COULDNT_READ_KEY_MESSAGE,
                    key = super::key_name(&key_of(i)),
                    message = e.message
                );
            }
            return Err(e);
        }
    }
    Ok(())
}

async fn run<C: ConnectionLike + Send>(
    c: &mut C,
    pipe: &mut redis::Pipeline,
) -> DbResult<Vec<Value>> {
    pipe.ignore_errors();
    timed(pipe.query_async::<Vec<Value>>(c)).await
}

fn standard(t: &str) -> bool {
    matches!(t, "string" | "hash" | "list" | "set" | "zset" | "stream")
}

/// Exports `keys`; `None` for keys that are gone (or expired) by now.
pub async fn dump_batch<C: ConnectionLike + Send>(
    c: &mut C,
    keys: &[Vec<u8>],
    mode: DumpMode,
) -> DbResult<Vec<Option<KeyRecord>>> {
    if keys.is_empty() {
        return Ok(Vec::new());
    }
    // Types and TTLs (and payloads in DUMP mode).
    let per = if mode == DumpMode::Dump { 3 } else { 2 };
    let mut pipe = redis::pipe();
    for k in keys {
        pipe.cmd("TYPE")
            .arg(k.as_slice())
            .cmd("PTTL")
            .arg(k.as_slice());
        if mode == DumpMode::Dump {
            pipe.cmd("DUMP").arg(k.as_slice());
        }
    }
    let mut first = run(c, &mut pipe).await?;
    check(&first, |i| keys[i / per].clone())?;
    let mut types = Vec::with_capacity(keys.len());
    let mut ttls = Vec::with_capacity(keys.len());
    let mut payloads = Vec::new();
    for chunk in first.chunks_mut(per) {
        types.push(text(std::mem::replace(&mut chunk[0], Value::Nil)));
        ttls.push(int(&chunk[1]).unwrap_or(-2));
        if mode == DumpMode::Dump {
            payloads.push(std::mem::replace(&mut chunk[2], Value::Nil));
        }
    }
    let gone = |i: usize| types[i] == "none" || ttls[i] == -2;
    let record = |i: usize, body: Body| KeyRecord {
        key: keys[i].clone(),
        key_type: types[i].clone(),
        ttl_ms: ttls[i].max(-1),
        body,
    };

    if mode == DumpMode::Dump {
        return Ok(payloads
            .into_iter()
            .enumerate()
            .map(|(i, p)| match p {
                Value::BulkString(b) if !gone(i) => Some(record(i, Body::Dump(b))),
                _ => None,
            })
            .collect());
    }

    // Lengths, to pick whole reads or pages.
    let mut pipe = redis::pipe();
    let mut asked = Vec::new();
    for (i, k) in keys.iter().enumerate() {
        if let Some(cmd) = length_command(&types[i]).filter(|_| !gone(i) && types[i] != "string") {
            pipe.cmd(cmd).arg(k.as_slice());
            asked.push(i);
        }
    }
    let mut lengths = vec![0u64; keys.len()];
    if !asked.is_empty() {
        let values = run(c, &mut pipe).await?;
        check(&values, |j| keys[asked[j]].clone())?;
        for (j, v) in values.iter().enumerate() {
            lengths[asked[j]] = int(v).unwrap_or(0).max(0) as u64;
        }
    }

    // Whole values of everything that is not big.
    let mut pipe = redis::pipe();
    let mut whole: Vec<(usize, usize)> = Vec::new(); // (key index, commands)
    for (i, k) in keys.iter().enumerate() {
        if gone(i) || lengths[i] > WHOLE_LIMIT {
            continue;
        }
        let k = k.as_slice();
        let n = match types[i].as_str() {
            "string" => {
                pipe.cmd("GET").arg(k);
                1
            }
            "hash" => {
                pipe.cmd("HGETALL").arg(k);
                1
            }
            "list" => {
                pipe.cmd("LRANGE").arg(k).arg(0).arg(-1);
                1
            }
            "set" => {
                pipe.cmd("SMEMBERS").arg(k);
                1
            }
            "zset" => {
                pipe.cmd("ZRANGE").arg(k).arg(0).arg(-1).arg("WITHSCORES");
                1
            }
            "stream" => {
                pipe.cmd("XRANGE").arg(k).arg("-").arg("+");
                pipe.cmd("XINFO").arg("STREAM").arg(k);
                pipe.cmd("XINFO").arg("GROUPS").arg(k);
                3
            }
            _ => {
                pipe.cmd("DUMP").arg(k);
                1
            }
        };
        whole.push((i, n));
    }
    let mut out: Vec<Option<KeyRecord>> = vec![None; keys.len()];
    if !whole.is_empty() {
        let values = run(c, &mut pipe).await?;
        let mut it = values.into_iter();
        for (i, n) in whole {
            let parts: Vec<Value> = it.by_ref().take(n).collect();
            // A key that changed type or vanished between the two pipelines is skipped.
            if let Some(e) = parts.iter().find_map(server_error).filter(is_redirect) {
                return Err(e);
            }
            // (Only the value read counts: XINFO may be refused on old servers or by ACL.)
            match parts.first().and_then(server_error) {
                Some(e) if e.code.as_deref() == Some("WRONGTYPE") => continue,
                Some(e) => {
                    return Err(DbError::query(tr!(
                        DRIVERS_COULDNT_READ_KEY_MESSAGE,
                        key = super::key_name(&keys[i]),
                        message = e.message
                    )))
                }
                None => {}
            }
            let mut parts = parts.into_iter();
            let body = match types[i].as_str() {
                "string" => match parts.next() {
                    Some(Value::Nil) | None => continue,
                    Some(v) => Body::String(bytes(v)),
                },
                "hash" => Body::Hash(pairs(parts.next().unwrap_or(Value::Nil))),
                "list" => Body::List(
                    items(parts.next().unwrap_or(Value::Nil))
                        .into_iter()
                        .map(bytes)
                        .collect(),
                ),
                "set" => Body::Set(
                    items(parts.next().unwrap_or(Value::Nil))
                        .into_iter()
                        .map(bytes)
                        .collect(),
                ),
                "zset" => Body::Zset(
                    pairs(parts.next().unwrap_or(Value::Nil))
                        .into_iter()
                        .map(|(m, s)| (m, String::from_utf8_lossy(&s).into_owned()))
                        .collect(),
                ),
                "stream" => {
                    let entries = stream_entries(parts.next().unwrap_or(Value::Nil));
                    let info = parts.next().unwrap_or(Value::Nil);
                    let groups = parts.next().unwrap_or(Value::Nil);
                    Body::Stream {
                        entries,
                        meta: stream_meta(info),
                        groups: stream_groups(groups),
                    }
                }
                _ => match parts.next() {
                    Some(Value::BulkString(b)) => Body::Dump(b),
                    _ => continue,
                },
            };
            out[i] = Some(record(i, body));
        }
    }

    // Big collections, in pages.
    for i in 0..keys.len() {
        if gone(i) || lengths[i] <= WHOLE_LIMIT || !standard(&types[i]) {
            continue;
        }
        if let Some(body) = read_big(c, &keys[i], &types[i]).await? {
            out[i] = Some(record(i, body));
        }
    }
    stream_details(c, &mut out).await?;
    Ok(out)
}

async fn read_big<C: ConnectionLike + Send>(
    c: &mut C,
    k: &[u8],
    t: &str,
) -> DbResult<Option<Body>> {
    Ok(Some(match t {
        "hash" | "set" => {
            let cmd = if t == "hash" { "HSCAN" } else { "SSCAN" };
            let mut cursor = "0".to_owned();
            let mut flat = Vec::new();
            loop {
                let (next, batch): (String, Vec<Vec<u8>>) = timed(
                    redis::cmd(cmd)
                        .arg(k)
                        .arg(&cursor)
                        .arg("COUNT")
                        .arg(CHUNK)
                        .query_async(c),
                )
                .await?;
                flat.extend(batch);
                cursor = next;
                if cursor == "0" {
                    break;
                }
            }
            if t == "hash" {
                // HSCAN may return a field twice while the hash is being rehashed.
                let mut seen = std::collections::HashSet::new();
                let mut out = Vec::new();
                let mut it = flat.into_iter();
                while let (Some(f), Some(v)) = (it.next(), it.next()) {
                    if seen.insert(f.clone()) {
                        out.push((f, v));
                    }
                }
                Body::Hash(out)
            } else {
                let mut seen = std::collections::HashSet::new();
                Body::Set(
                    flat.into_iter()
                        .filter(|m| seen.insert(m.clone()))
                        .collect(),
                )
            }
        }
        "list" => {
            let mut out = Vec::new();
            loop {
                let start = out.len() as i64;
                let batch: Vec<Vec<u8>> = timed(
                    redis::cmd("LRANGE")
                        .arg(k)
                        .arg(start)
                        .arg(start + CHUNK as i64 - 1)
                        .query_async(c),
                )
                .await?;
                let done = batch.len() < CHUNK;
                out.extend(batch);
                if done {
                    break;
                }
            }
            Body::List(out)
        }
        "zset" => {
            let mut out = Vec::new();
            loop {
                let start = out.len() as i64;
                let flat: Vec<Vec<u8>> = timed(
                    redis::cmd("ZRANGE")
                        .arg(k)
                        .arg(start)
                        .arg(start + CHUNK as i64 - 1)
                        .arg("WITHSCORES")
                        .query_async(c),
                )
                .await?;
                let n = flat.len() / 2;
                let mut it = flat.into_iter();
                while let (Some(m), Some(s)) = (it.next(), it.next()) {
                    out.push((m, String::from_utf8_lossy(&s).into_owned()));
                }
                if n < CHUNK {
                    break;
                }
            }
            Body::Zset(out)
        }
        "stream" => {
            let mut entries = Vec::new();
            let mut start = "-".to_owned();
            loop {
                let raw: Value = timed(
                    redis::cmd("XRANGE")
                        .arg(k)
                        .arg(&start)
                        .arg("+")
                        .arg("COUNT")
                        .arg(CHUNK)
                        .query_async(c),
                )
                .await?;
                let batch = stream_entries(raw);
                let n = batch.len();
                if let Some((id, _)) = batch.last() {
                    start = format!("({id}");
                }
                entries.extend(batch);
                if n < CHUNK {
                    break;
                }
            }
            let mut pipe = redis::pipe();
            pipe.cmd("XINFO")
                .arg("STREAM")
                .arg(k)
                .cmd("XINFO")
                .arg("GROUPS")
                .arg(k);
            let mut v = run(c, &mut pipe).await?.into_iter();
            let info = v.next().unwrap_or(Value::Nil);
            let groups = v.next().unwrap_or(Value::Nil);
            Body::Stream {
                entries,
                meta: stream_meta(info),
                groups: stream_groups(groups),
            }
        }
        _ => return Ok(None),
    }))
}

fn stream_entries(raw: Value) -> Entries {
    items(raw)
        .into_iter()
        .filter_map(|e| {
            let mut parts = items(e).into_iter();
            let id = text(parts.next()?);
            let fields = pairs(parts.next().unwrap_or(Value::Nil));
            Some((id, fields))
        })
        .collect()
}

/// A flat `[k, v, …]` reply (or RESP3 map) as text pairs.
fn info_map(v: Value) -> Vec<(String, Value)> {
    let mut out = Vec::new();
    let mut it = items(v).into_iter();
    while let (Some(k), Some(v)) = (it.next(), it.next()) {
        out.push((text(k), v));
    }
    out
}

fn stream_meta(info: Value) -> StreamMeta {
    if matches!(info, Value::ServerError(_)) {
        return StreamMeta::default();
    }
    let mut m = StreamMeta::default();
    for (k, v) in info_map(info) {
        match k.as_str() {
            "last-generated-id" => m.last_id = Some(text(v)),
            "entries-added" => m.entries_added = int(&v).and_then(|n| u64::try_from(n).ok()),
            "max-deleted-entry-id" => m.max_deleted_id = Some(text(v)).filter(|s| s != "0-0"),
            _ => {}
        }
    }
    m
}

fn stream_groups(v: Value) -> Vec<StreamGroup> {
    if matches!(v, Value::ServerError(_)) {
        return Vec::new();
    }
    items(v)
        .into_iter()
        .filter_map(|g| {
            let m = info_map(g);
            let get = |name: &str| {
                m.iter()
                    .find(|(k, _)| k == name)
                    .map(|(_, v)| text(v.clone()))
            };
            Some(StreamGroup {
                name: get("name")?,
                last_delivered_id: get("last-delivered-id").unwrap_or_else(|| "0-0".into()),
                // Nil when the server cannot tell (after deletions, or older servers).
                entries_read: m
                    .iter()
                    .find(|(k, _)| k == "entries-read")
                    .and_then(|(_, v)| int(v))
                    .and_then(|n| u64::try_from(n).ok()),
                consumers: Vec::new(),
                pending: Vec::new(),
                position_only: false,
            })
        })
        .collect()
}

/// Fills in the consumers and pending entries of each group of the stream records in `out`
/// (`XINFO CONSUMERS`, then `XPENDING` in pages of `CHUNK`). One round trip per stream with
/// groups, more for big PELs.
async fn stream_details<C: ConnectionLike + Send>(
    c: &mut C,
    out: &mut [Option<KeyRecord>],
) -> DbResult<()> {
    for r in out.iter_mut().flatten() {
        let key = r.key.clone();
        let Body::Stream { groups, .. } = &mut r.body else {
            continue;
        };
        if groups.is_empty() {
            continue;
        }
        let mut pipe = redis::pipe();
        for g in groups.iter() {
            pipe.cmd("XINFO")
                .arg("CONSUMERS")
                .arg(key.as_slice())
                .arg(g.name.as_str());
            pipe.cmd("XPENDING")
                .arg(key.as_slice())
                .arg(g.name.as_str())
                .arg("-")
                .arg("+")
                .arg(CHUNK);
        }
        let values = run(c, &mut pipe).await?;
        if let Some(e) = values.iter().find_map(server_error).filter(is_redirect) {
            return Err(e);
        }
        let mut it = values.into_iter();
        for g in groups.iter_mut() {
            let (consumers, pending) = (
                it.next().unwrap_or(Value::Nil),
                it.next().unwrap_or(Value::Nil),
            );
            g.consumers = items(consumers)
                .into_iter()
                .filter_map(|c| {
                    info_map(c)
                        .into_iter()
                        .find(|(k, _)| k == "name")
                        .map(|(_, v)| text(v))
                })
                .collect();
            let mut page = pending_entries(pending);
            loop {
                let full = page.len() >= CHUNK;
                let next = page.last().map(|p| format!("({}", p.id));
                g.pending.extend(page);
                let (true, Some(start)) = (full, next) else {
                    break;
                };
                let raw: Value = timed(
                    redis::cmd("XPENDING")
                        .arg(key.as_slice())
                        .arg(g.name.as_str())
                        .arg(start)
                        .arg("+")
                        .arg(CHUNK)
                        .query_async(c),
                )
                .await?;
                page = pending_entries(raw);
            }
        }
    }
    Ok(())
}

/// Extended `XPENDING` reply: `[[id, consumer, idle ms, deliveries], …]`.
fn pending_entries(v: Value) -> Vec<PendingEntry> {
    if matches!(v, Value::ServerError(_)) {
        return Vec::new();
    }
    items(v)
        .into_iter()
        .filter_map(|e| {
            let mut p = items(e).into_iter();
            let id = text(p.next()?);
            let consumer = text(p.next()?);
            let idle_ms = int(&p.next()?).unwrap_or(0).max(0) as u64;
            let deliveries = int(&p.next()?).unwrap_or(1).max(0) as u64;
            Some(PendingEntry {
                id,
                consumer,
                deliveries,
                idle_ms,
            })
        })
        .collect()
}

/// Overwriting `r` begins with deleting the key: every type but strings (one `SET` replaces them)
/// and `DUMP` payloads (`RESTORE … REPLACE`).
fn deletes_first(r: &KeyRecord, replace: bool) -> bool {
    replace && !matches!(r.body, Body::String(_) | Body::Dump(_))
}

/// Commands that write one record; the TTL last.
fn write_commands(r: &KeyRecord, replace: bool) -> Vec<redis::Cmd> {
    let k = r.key.as_slice();
    let ttl = (r.ttl_ms > 0).then_some(r.ttl_ms);
    let mut out = Vec::new();
    if let Body::Dump(payload) = &r.body {
        let mut cmd = redis::cmd("RESTORE");
        cmd.arg(k).arg(ttl.unwrap_or(0)).arg(payload.as_slice());
        if replace {
            cmd.arg("REPLACE");
        }
        out.push(cmd);
        return out;
    }
    if deletes_first(r, replace) {
        let mut del = redis::cmd("DEL");
        del.arg(k);
        out.push(del);
    }
    match &r.body {
        Body::String(v) => {
            let mut cmd = redis::cmd("SET");
            cmd.arg(k).arg(v.as_slice());
            if let Some(ms) = ttl {
                cmd.arg("PX").arg(ms);
            }
            out.push(cmd);
            return out;
        }
        Body::Hash(fields) => {
            for chunk in fields.chunks(CHUNK) {
                let mut cmd = redis::cmd("HSET");
                cmd.arg(k);
                for (f, v) in chunk {
                    cmd.arg(f.as_slice()).arg(v.as_slice());
                }
                out.push(cmd);
            }
        }
        Body::List(values) | Body::Set(values) => {
            let name = if matches!(r.body, Body::List(_)) {
                "RPUSH"
            } else {
                "SADD"
            };
            for chunk in values.chunks(CHUNK) {
                let mut cmd = redis::cmd(name);
                cmd.arg(k);
                for v in chunk {
                    cmd.arg(v.as_slice());
                }
                out.push(cmd);
            }
        }
        Body::Zset(members) => {
            for chunk in members.chunks(CHUNK) {
                let mut cmd = redis::cmd("ZADD");
                cmd.arg(k);
                for (m, s) in chunk {
                    cmd.arg(s.as_str()).arg(m.as_slice());
                }
                out.push(cmd);
            }
        }
        Body::Stream {
            entries,
            meta,
            groups,
        } => {
            for (id, fields) in entries {
                let mut cmd = redis::cmd("XADD");
                cmd.arg(k).arg(id.as_str());
                if fields.is_empty() {
                    // XADD needs a field; an entry without one cannot exist, but stay safe.
                    cmd.arg("_").arg("");
                }
                for (f, v) in fields {
                    cmd.arg(f.as_slice()).arg(v.as_slice());
                }
                out.push(cmd);
            }
            if entries.is_empty() && groups.is_empty() {
                // An empty stream: create it with one entry trimmed away at once.
                let mut cmd = redis::cmd("XADD");
                cmd.arg(k).arg("MAXLEN").arg(0).arg("*").arg("_").arg("");
                out.push(cmd);
            }
            for g in groups {
                let mut cmd = redis::cmd("XGROUP");
                cmd.arg("CREATE")
                    .arg(k)
                    .arg(g.name.as_str())
                    .arg(g.last_delivered_id.as_str())
                    .arg("MKSTREAM");
                if let Some(n) = g.entries_read {
                    cmd.arg("ENTRIESREAD").arg(n);
                }
                out.push(cmd);
            }
            let last_id = meta.last_id.as_deref().filter(|id| *id != "0-0");
            if let Some(id) = last_id {
                let mut cmd = redis::cmd("XSETID");
                cmd.arg(k).arg(id);
                // Redis 7 counters (only in files from Redis 7+): the groups' lag needs them.
                if let Some(n) = meta.entries_added.filter(|n| *n >= entries.len() as u64) {
                    cmd.arg("ENTRIESADDED").arg(n);
                    if let Some(d) = &meta.max_deleted_id {
                        cmd.arg("MAXDELETEDID").arg(d.as_str());
                    }
                }
                out.push(cmd);
            }
            // Consumers, then the PEL: XCLAIM … FORCE puts an entry in the PEL of that
            // consumer without reading it; RETRYCOUNT and IDLE set the delivery count and idle
            // time as exported (JUSTID: XCLAIM itself does not count as a delivery). Neither
            // moves the group's last-delivered-id. Entries no longer in the stream are ignored
            // by the server (they cannot be pending again).
            for g in groups {
                for consumer in &g.consumers {
                    let mut cmd = redis::cmd("XGROUP");
                    cmd.arg("CREATECONSUMER")
                        .arg(k)
                        .arg(g.name.as_str())
                        .arg(consumer.as_str());
                    out.push(cmd);
                }
                for p in &g.pending {
                    let mut cmd = redis::cmd("XCLAIM");
                    cmd.arg(k)
                        .arg(g.name.as_str())
                        .arg(p.consumer.as_str())
                        .arg(0)
                        .arg(p.id.as_str())
                        .arg("IDLE")
                        .arg(p.idle_ms)
                        .arg("RETRYCOUNT")
                        .arg(p.deliveries)
                        .arg("FORCE")
                        .arg("JUSTID");
                    out.push(cmd);
                }
            }
        }
        Body::Dump(_) => unreachable!("handled above"),
    }
    if let Some(ms) = ttl {
        let mut cmd = redis::cmd("PEXPIRE");
        cmd.arg(k).arg(ms);
        out.push(cmd);
    }
    out
}

/// What a node made of one record.
#[derive(Debug, Clone, PartialEq)]
pub enum Restored {
    Done(Outcome),
    /// It did the commands before this one and refused all the others, because the key isn't its
    /// own any more. `true`: its `DEL` took the key (see [`Outcome::Lost`]).
    From(usize, bool),
}

/// `e`, met after (part of) a batch of keys was sent: when the connection dropped (or the reply
/// didn't come in time), part of the batch may have been done, and with `replace` some keys may
/// have been deleted and not written again. Marked in `data.partBatch` (with `replace`) for the
/// interface to say so; an error the server answered stays as it is.
pub(crate) fn part_batch(e: DbError, replace: bool) -> DbError {
    if maybe_done(&e) {
        e.add_data(serde_json::json!({ "partBatch": { "replace": replace } }))
    } else {
        e
    }
}

/// Whether `e`, met after commands were sent, leaves them maybe done: the connection dropped (or
/// the reply didn't come in time), not before they were sent, and the server answered nothing.
pub(crate) fn maybe_done(e: &DbError) -> bool {
    e.kind == crate::error::ErrorKind::Connection && e.code.is_none() && !e.was_not_done()
}

/// Whether `e` is marked by [`part_batch`].
pub(crate) fn in_part_batch(e: &DbError) -> bool {
    e.data.as_ref().is_some_and(|d| d.get("partBatch").is_some())
}

/// Keys named in [`Earlier`], of each kind.
const EARLIER_NAMED: usize = 5;

/// Keys of one kind the batches written before the one cut short left so (see [`Earlier`]).
#[derive(Debug, Default, Clone, PartialEq, serde::Serialize)]
pub struct EarlierKeys {
    pub count: u64,
    /// The first few, in the order they were written.
    pub keys: Vec<String>,
    /// The server's answer for the first.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

impl EarlierKeys {
    fn add(&mut self, key: &[u8], reason: &str) {
        self.count += 1;
        if self.keys.len() < EARLIER_NAMED {
            self.keys.push(super::key_name(key));
        }
        if self.reason.is_none() {
            self.reason = Some(reason.to_owned());
        }
    }

    fn is_empty(&self) -> bool {
        self.count == 0
    }
}

/// What the batches already written did to the keys that matter most once a later batch is cut
/// short by the connection ([`part_batch`]): those now gone, and those maybe written in part. The
/// error of that batch knows only its own, so whoever writes batch by batch (a restore or undo, an
/// import, test data) keeps this and adds it to the error (`data.earlier`): it says them as the
/// finished run would have.
#[derive(Debug, Default, Clone, PartialEq, serde::Serialize)]
pub struct Earlier {
    #[serde(skip_serializing_if = "EarlierKeys::is_empty")]
    pub gone: EarlierKeys,
    #[serde(skip_serializing_if = "EarlierKeys::is_empty")]
    pub partly: EarlierKeys,
}

impl Earlier {
    /// Counts what became of key `key`, when it is gone or maybe written in part.
    pub fn add(&mut self, key: &[u8], o: &Outcome) {
        match o {
            Outcome::Lost(msg) => self.gone.add(key, msg),
            Outcome::PartlyWritten(msg) => self.partly.add(key, msg),
            Outcome::Written | Outcome::Skipped | Outcome::Failed(_) => {}
        }
    }

    /// `e` with these added, when it is a batch the connection dropped in and there are any.
    pub fn told(&self, e: DbError) -> DbError {
        if in_part_batch(&e) {
            self.added(e)
        } else {
            e
        }
    }

    /// `e` with these added, when there are any: an error met after all the batches were written
    /// (a restore deleting the keys not in the backup).
    pub fn added(&self, e: DbError) -> DbError {
        if self.gone.is_empty() && self.partly.is_empty() {
            e
        } else {
            e.add_data(serde_json::json!({ "earlier": self }))
        }
    }
}

/// Imports `records`. Existing keys are skipped unless `replace` (then overwritten).
pub async fn restore_batch<C: ConnectionLike + Send>(
    c: &mut C,
    records: &[KeyRecord],
    replace: bool,
) -> DbResult<Vec<Outcome>> {
    restore_all(c, records, replace).await.map_err(|e| part_batch(e, replace))
}

async fn restore_all<C: ConnectionLike + Send>(c: &mut C, records: &[KeyRecord], replace: bool) -> DbResult<Vec<Outcome>> {
    let mut out = Vec::with_capacity(records.len());
    for (r, done) in records.iter().zip(restore_steps(c, records, replace).await?) {
        out.push(match done {
            Restored::Done(o) => o,
            Restored::From(n, deleted) => restore_rest(c, r, replace, n, deleted).await?,
        });
    }
    Ok(out)
}

/// [`restore_batch`] on one node of a cluster, saying where to go on when slots move meanwhile.
pub async fn restore_steps<C: ConnectionLike + Send>(
    c: &mut C,
    records: &[KeyRecord],
    replace: bool,
) -> DbResult<Vec<Restored>> {
    let mut out: Vec<Option<Restored>> = vec![None; records.len()];
    if !replace && !records.is_empty() {
        let mut pipe = redis::pipe();
        for r in records {
            pipe.cmd("EXISTS").arg(r.key.as_slice());
        }
        for (i, v) in run(c, &mut pipe).await?.iter().enumerate() {
            out[i] = match server_error(v) {
                Some(e) if is_redirect(&e) => Some(Restored::From(0, false)),
                Some(e) => return Err(e),
                None if int(v).unwrap_or(0) > 0 => Some(Restored::Done(Outcome::Skipped)),
                None => None,
            };
        }
    }
    let mut pipe = redis::pipe();
    let mut spans = Vec::new();
    for (i, r) in records.iter().enumerate().filter(|(i, _)| out[*i].is_none()) {
        let cmds = write_commands(r, replace);
        spans.push((i, cmds.len()));
        for cmd in cmds {
            pipe.add_command(cmd);
        }
    }
    // Records written with more than one command, and whether their DEL took the key.
    let mut several = Vec::new();
    if !spans.is_empty() {
        let mut values = run(c, &mut pipe).await?.into_iter();
        for (i, n) in spans {
            let answers: Vec<Value> = values.by_ref().take(n).collect();
            let deleted = deletes_first(&records[i], replace) && answers.first().and_then(int) == Some(1);
            let errors: Vec<Option<DbError>> = answers.iter().map(server_error).collect();
            out[i] = Some(match restored(errors, replace) {
                Restored::From(at, _) => Restored::From(at, deleted),
                done => done,
            });
            if n > 1 {
                several.push((i, deleted));
            }
        }
    }
    let mut done: Vec<Outcome> = out.iter().map(|r| match r {
        Some(Restored::Done(o)) => o.clone(),
        _ => Outcome::Written,
    }).collect();
    let failed: Vec<(usize, bool)> = several.into_iter().filter(|&(i, _)| matches!(done[i], Outcome::Failed(_))).collect();
    mark_partly(c, records, &failed, &mut done).await;
    Ok(out
        .into_iter()
        .zip(done)
        .map(|(r, o)| match r {
            Some(from @ Restored::From(..)) => from,
            _ => Restored::Done(o),
        })
        .collect())
}

/// What became of one record, from what its commands were answered (`None`: done). Whether its DEL
/// took the key is for the caller to fill in.
fn restored(errors: Vec<Option<DbError>>, replace: bool) -> Restored {
    let elsewhere = |e: &Option<DbError>| e.as_ref().is_some_and(is_redirect);
    let Some(first) = errors.iter().position(Option::is_some) else {
        return Restored::Done(Outcome::Written);
    };
    if elsewhere(&errors[first]) {
        if errors[first..].iter().all(elsewhere) {
            return Restored::From(first, false);
        }
        if replace {
            // Some in the middle weren't done: from the start, which deletes the key first.
            return Restored::From(0, false);
        }
    }
    Restored::Done(errors.into_iter().nth(first).flatten().map_or(Outcome::Written, failed))
}

fn failed(e: DbError) -> Outcome {
    match e.code.as_deref() {
        // RESTORE without REPLACE on a key created meanwhile.
        Some("BUSYKEY") => Outcome::Skipped,
        code => Outcome::Failed(match code {
            Some(c) if !e.message.starts_with(c) => format!("{c} {}", e.message),
            _ => e.message,
        }),
    }
}

/// Marks the records of `failed` (indexes into `records`, each with whether its DEL took the key;
/// each written with more than one command, one of which failed) by what is there now: the key
/// there, written in part; not there, and its DEL took it, gone ([`Outcome::Lost`]). The pipeline
/// went on after the error, so commands before it and after it may have been done; what they
/// leave is asked, not guessed from their answers (`PEXPIRE` on a key that isn't there answers 0).
/// A key nobody could ask about (no answer, or not allowed) may be there, and isn't said to be
/// gone.
async fn mark_partly<C: ConnectionLike + Send>(c: &mut C, records: &[KeyRecord], failed: &[(usize, bool)], out: &mut [Outcome]) {
    if failed.is_empty() {
        return;
    }
    let mut pipe = redis::pipe();
    for &(i, _) in failed {
        pipe.cmd("EXISTS").arg(records[i].key.as_slice());
    }
    let answers = run(c, &mut pipe).await.unwrap_or_default();
    for (n, &(i, deleted)) in failed.iter().enumerate() {
        let gone = answers.get(n).is_some_and(|v| server_error(v).is_none() && int(v) == Some(0));
        if let Outcome::Failed(m) = &out[i] {
            out[i] = match (gone, deleted) {
                (false, _) => Outcome::PartlyWritten(m.clone()),
                (true, true) => Outcome::Lost(m.clone()),
                (true, false) => continue,
            };
        }
    }
}

/// An error that ends the whole import after part of key `key` was written: it says which key.
fn partly_written(mut e: DbError, key: &[u8]) -> DbError {
    e.message = tr!(DRIVERS_KEY_MAY_BE_PARTLY_WRITTEN, error = e.message, key = super::key_name(key));
    e
}

/// The commands of record `r` from number `from` on, on a connection that follows its key. From the
/// first one when the node that has the slot now never got what was done before: one that took
/// over by force (`CLUSTER FAILOVER TAKEOVER`, a network in two halves) has the slot and not the key.
/// `deleted`: the DEL on the node before took the key.
pub async fn restore_rest<C: ConnectionLike + Send>(
    c: &mut C,
    r: &KeyRecord,
    replace: bool,
    from: usize,
    deleted: bool,
) -> DbResult<Outcome> {
    // Commands of it were done on the node before; with `replace`, its DEL too.
    let before = from > 0;
    let named = |e: DbError| if before { partly_written(e, &r.key) } else { e };
    // Overwriting begins with deleting the key: from there nothing can be missing or be there twice.
    let mut from = if replace { 0 } else { from };
    if !replace {
        let there: i64 = timed(redis::cmd("EXISTS").arg(r.key.as_slice()).query_async(c)).await.map_err(named)?;
        match (from, there) {
            (0, 1..) => return Ok(Outcome::Skipped),
            (_, 0) => from = 0,
            _ => {}
        }
    }
    let mut pipe = redis::pipe();
    for cmd in write_commands(r, replace).into_iter().skip(from) {
        pipe.add_command(cmd);
    }
    let n = pipe.cmd_iter().count();
    let answers = run(c, &mut pipe).await.map_err(named)?;
    // With `replace` it began with the DEL (`from` is 0).
    let deleted = deleted || (deletes_first(r, replace) && answers.first().and_then(int) == Some(1));
    let errors: Vec<Option<DbError>> = answers.iter().map(server_error).collect();
    let Some(first) = errors.iter().position(Option::is_some) else {
        return Ok(Outcome::Written);
    };
    let e = errors.into_iter().nth(first).flatten().expect("an error");
    if is_redirect(&e) {
        // Nobody serves it, and it can't be asked whether the key is there.
        return Err(if before || first > 0 { partly_written(e, &r.key) } else { e });
    }
    let mut out = [failed(e)];
    if before || n > 1 {
        mark_partly(c, std::slice::from_ref(r), &[(0, deleted)], &mut out).await;
    }
    let [o] = out;
    Ok(o)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(cmd: &redis::Cmd) -> Vec<String> {
        cmd.args_iter()
            .map(|a| match a {
                redis::Arg::Simple(b) => String::from_utf8_lossy(b).into_owned(),
                _ => "<cursor>".into(),
            })
            .collect()
    }

    fn rec(body: Body, ttl_ms: i64) -> KeyRecord {
        KeyRecord {
            key: b"k".to_vec(),
            key_type: "x".into(),
            ttl_ms,
            body,
        }
    }

    #[test]
    fn strings_carry_their_ttl() {
        let cmds = write_commands(&rec(Body::String(b"v".to_vec()), 1500), true);
        assert_eq!(cmds.len(), 1);
        assert_eq!(args(&cmds[0]), ["SET", "k", "v", "PX", "1500"]);
        let cmds = write_commands(&rec(Body::String(b"v".to_vec()), -1), false);
        assert_eq!(args(&cmds[0]), ["SET", "k", "v"]);
    }

    #[test]
    fn collections_are_chunked_and_replaced() {
        let values: Vec<Vec<u8>> = (0..2500).map(|i| i.to_string().into_bytes()).collect();
        let cmds = write_commands(&rec(Body::List(values), 60_000), true);
        let names: Vec<String> = cmds.iter().map(|c| args(c)[0].clone()).collect();
        assert_eq!(names, ["DEL", "RPUSH", "RPUSH", "RPUSH", "PEXPIRE"]);
        assert_eq!(args(&cmds[1]).len(), 2 + CHUNK);
        assert_eq!(args(&cmds[4]), ["PEXPIRE", "k", "60000"]);
        let cmds = write_commands(
            &rec(Body::Zset(vec![(b"m".to_vec(), "-inf".into())]), -1),
            false,
        );
        assert_eq!(args(&cmds[0]), ["ZADD", "k", "-inf", "m"]);
    }

    #[test]
    fn streams_keep_ids_groups_and_last_id() {
        let body = Body::Stream {
            entries: vec![("1-1".into(), vec![(b"f".to_vec(), b"v".to_vec())])],
            meta: StreamMeta {
                last_id: Some("5-0".into()),
                entries_added: Some(3),
                max_deleted_id: Some("4-0".into()),
            },
            groups: vec![
                StreamGroup {
                    name: "g".into(),
                    last_delivered_id: "1-1".into(),
                    entries_read: Some(3),
                    consumers: vec!["alice".into(), "bob".into()],
                    pending: vec![PendingEntry {
                        id: "1-1".into(),
                        consumer: "alice".into(),
                        deliveries: 4,
                        idle_ms: 6000,
                    }],
                    position_only: false,
                },
                // An old file: only the position.
                StreamGroup {
                    name: "old".into(),
                    last_delivered_id: "0-0".into(),
                    ..Default::default()
                },
            ],
        };
        let cmds = write_commands(&rec(body, 1000), false);
        let all: Vec<Vec<String>> = cmds.iter().map(args).collect();
        assert_eq!(all[0], ["XADD", "k", "1-1", "f", "v"]);
        assert_eq!(
            all[1],
            [
                "XGROUP",
                "CREATE",
                "k",
                "g",
                "1-1",
                "MKSTREAM",
                "ENTRIESREAD",
                "3"
            ]
        );
        assert_eq!(all[2], ["XGROUP", "CREATE", "k", "old", "0-0", "MKSTREAM"]);
        assert_eq!(
            all[3],
            [
                "XSETID",
                "k",
                "5-0",
                "ENTRIESADDED",
                "3",
                "MAXDELETEDID",
                "4-0"
            ]
        );
        assert_eq!(all[4], ["XGROUP", "CREATECONSUMER", "k", "g", "alice"]);
        assert_eq!(all[5], ["XGROUP", "CREATECONSUMER", "k", "g", "bob"]);
        assert_eq!(
            all[6],
            [
                "XCLAIM",
                "k",
                "g",
                "alice",
                "0",
                "1-1",
                "IDLE",
                "6000",
                "RETRYCOUNT",
                "4",
                "FORCE",
                "JUSTID"
            ]
        );
        assert_eq!(all[7], ["PEXPIRE", "k", "1000"]);
        assert_eq!(all.len(), 8);
        let empty = Body::Stream {
            entries: vec![],
            meta: StreamMeta::default(),
            groups: vec![],
        };
        assert_eq!(
            args(&write_commands(&rec(empty, -1), false)[0]),
            ["XADD", "k", "MAXLEN", "0", "*", "_", ""]
        );
    }

    #[test]
    fn dumps_restore_with_ttl() {
        let cmds = write_commands(&rec(Body::Dump(vec![1, 2]), 9000), true);
        assert_eq!(cmds.len(), 1);
        let a = args(&cmds[0]);
        assert_eq!(a[0], "RESTORE");
        assert_eq!(a[2], "9000");
        assert_eq!(a[4], "REPLACE");
    }

    /// A node that answers each request (a command or a pipeline) with the next of `replies`; an
    /// empty one: the connection drops instead of answering.
    struct Scripted(std::collections::VecDeque<Vec<Value>>);

    fn dropped() -> redis::RedisError {
        std::io::Error::from(std::io::ErrorKind::ConnectionReset).into()
    }

    impl ConnectionLike for Scripted {
        fn req_packed_command<'a>(&'a mut self, _: &'a redis::Cmd) -> redis::RedisFuture<'a, Value> {
            let mut v = self.0.pop_front().expect("asked more than scripted");
            let r = if v.is_empty() { Err(dropped()) } else { Ok(v.remove(0)) };
            Box::pin(async move { r })
        }

        fn req_packed_commands<'a>(&'a mut self, _: &'a redis::Pipeline, _: usize, _: usize) -> redis::RedisFuture<'a, Vec<Value>> {
            let v = self.0.pop_front().expect("asked more than scripted");
            let r = if v.is_empty() { Err(dropped()) } else { Ok(v) };
            Box::pin(async move { r })
        }

        fn get_db(&self) -> i64 {
            0
        }
    }

    fn moved() -> Value {
        redis::parse_redis_value(b"-MOVED 3999 127.0.0.1:7002\r\n").unwrap()
    }

    fn list(n: usize) -> KeyRecord {
        rec(Body::List((0..n).map(|i| i.to_string().into_bytes()).collect()), -1)
    }

    /// The slot moved away and back while a big key was written: what the node did is kept, and
    /// the key is said to be there in part.
    #[tokio::test]
    async fn a_key_written_in_part_is_said_to_be() {
        let three = list(2 * CHUNK + 1);
        // EXISTS, the three RPUSH (the middle one refused), EXISTS once more.
        let mut c = Scripted(vec![vec![Value::Int(0)], vec![Value::Int(1000), moved(), Value::Int(2001)], vec![Value::Int(1)]].into());
        let out = restore_steps(&mut c, std::slice::from_ref(&three), false).await.unwrap();
        assert!(matches!(&out[..], [Restored::Done(Outcome::PartlyWritten(m))] if m.starts_with("MOVED")), "{out:?}");
        assert!(c.0.is_empty());

        // Refused from the second on: the rest goes through the key's slot.
        let mut c = Scripted(vec![vec![Value::Int(0)], vec![Value::Int(1000), moved(), moved()]].into());
        assert_eq!(restore_steps(&mut c, std::slice::from_ref(&three), false).await.unwrap(), [Restored::From(1, false)]);

        // Failed, and nothing of it is there.
        let mut c = Scripted(vec![vec![Value::Int(0)], vec![moved(), Value::Int(0), Value::Int(0)], vec![Value::Int(0)]].into());
        let out = restore_steps(&mut c, std::slice::from_ref(&three), false).await.unwrap();
        assert!(matches!(&out[..], [Restored::Done(Outcome::Failed(_))]), "{out:?}");

        // Nobody can tell: it may be there.
        let mut c = Scripted(vec![vec![Value::Int(0)], vec![Value::Int(1000), moved(), Value::Int(2001)], vec![moved()]].into());
        let out = restore_steps(&mut c, std::slice::from_ref(&three), false).await.unwrap();
        assert!(matches!(&out[..], [Restored::Done(Outcome::PartlyWritten(_))]), "{out:?}");

        // One command: written or not, never in part (and nobody is asked).
        let one = rec(Body::String(b"v".to_vec()), -1);
        let mut c = Scripted(vec![vec![Value::Int(0)], vec![redis::parse_redis_value(b"-OOM no\r\n").unwrap()]].into());
        let out = restore_steps(&mut c, std::slice::from_ref(&one), false).await.unwrap();
        assert!(matches!(&out[..], [Restored::Done(Outcome::Failed(_))]), "{out:?}");
    }

    /// Going on through the key's slot, and nobody serves it: the import ends, naming the key when
    /// part of it was written.
    #[tokio::test]
    async fn an_import_that_ends_on_a_key_written_in_part_names_it() {
        let three = list(2 * CHUNK + 1);
        // Two of the three were done on the node before; the one with the key refuses the third.
        let mut c = Scripted(vec![vec![Value::Int(1)], vec![moved()]].into());
        let e = restore_rest(&mut c, &three, false, 2, false).await.unwrap_err();
        assert!(is_redirect(&e) && e.message.contains("key k") && e.message.contains("可能只写了一部分"), "{e:?}");
        // Overwriting: the DEL went through, then the first RPUSH was refused.
        let mut c = Scripted(vec![vec![Value::Int(1), moved(), moved(), moved()]].into());
        let e = restore_rest(&mut c, &three, true, 0, false).await.unwrap_err();
        assert!(e.message.contains("可能只写了一部分"), "{e:?}");
        // Refused from the first: nothing of it was written.
        let mut c = Scripted(vec![vec![Value::Int(0)], vec![moved(), moved(), moved()]].into());
        let e = restore_rest(&mut c, &three, false, 0, false).await.unwrap_err();
        assert!(is_redirect(&e) && !e.message.contains("可能只写了一部分"), "{e:?}");
        // Another error after part of it: said of that key, and the import goes on.
        let mut c = Scripted(vec![vec![Value::Int(1)], vec![redis::parse_redis_value(b"-OOM no\r\n").unwrap()], vec![Value::Int(1)]].into());
        assert!(matches!(restore_rest(&mut c, &three, false, 2, false).await.unwrap(), Outcome::PartlyWritten(_)));
    }

    fn hash() -> KeyRecord {
        rec(Body::Hash(vec![(b"f".to_vec(), b"v".to_vec())]), -1)
    }

    /// The connection dropped while a batch was being written: the error says part of the batch
    /// may have been done (`partBatch`), and whether keys were overwritten (deleted first), for
    /// the interface to say what may have become of them; up to 2.0.0 there was only the
    /// connection error. An error the server answered isn't marked.
    #[tokio::test]
    async fn a_batch_the_connection_dropped_in_says_it_may_be_done_in_part() {
        let marked = |e: &DbError| e.data.as_ref().and_then(|d| d.get("partBatch")).cloned();
        // Overwriting: the DEL and the writes were sent, and the connection dropped.
        let mut c = Scripted(vec![vec![]].into());
        let e = restore_batch(&mut c, &[hash()], true).await.unwrap_err();
        assert_eq!(marked(&e), Some(serde_json::json!({ "replace": true })), "{e:?}");
        // Keys that are there skipped: EXISTS answered, then the writes were sent and it dropped.
        let mut c = Scripted(vec![vec![Value::Int(0)], vec![]].into());
        let e = restore_batch(&mut c, &[hash()], false).await.unwrap_err();
        assert_eq!(marked(&e), Some(serde_json::json!({ "replace": false })), "{e:?}");
        // The server refused the batch's EXISTS: nothing of it was written.
        let mut c = Scripted(vec![vec![redis::parse_redis_value(b"-NOPERM no\r\n").unwrap()]].into());
        let e = restore_batch(&mut c, &[hash()], false).await.unwrap_err();
        assert_eq!((marked(&e), e.code.as_deref()), (None, Some("NOPERM")), "{e:?}");
    }

    /// Keys the batches already written left gone or maybe in part go with the error of a later
    /// batch the connection dropped in: how many, the first five by name, the server's answer for
    /// the first. Not with any other error, and not when there are none.
    #[test]
    fn keys_earlier_batches_left_gone_go_with_a_batch_the_connection_dropped_in() {
        let mut earlier = Earlier::default();
        let cut = || part_batch(DbError::connection("broken pipe"), true);
        assert_eq!(earlier.told(cut()).data.as_deref(), Some(&serde_json::json!({ "partBatch": { "replace": true } })));
        for i in 0..7 {
            earlier.add(format!("g{i}").as_bytes(), &Outcome::Lost(format!("OOM {i}")));
        }
        earlier.add(b"p", &Outcome::PartlyWritten("NOPERM pexpire".into()));
        for o in [Outcome::Written, Outcome::Skipped, Outcome::Failed("OOM".into())] {
            earlier.add(b"other", &o);
        }
        let e = earlier.told(cut());
        assert_eq!(
            e.data.as_deref().and_then(|d| d.get("earlier")),
            Some(&serde_json::json!({
                "gone": { "count": 7, "keys": ["g0", "g1", "g2", "g3", "g4"], "reason": "OOM 0" },
                "partly": { "count": 1, "keys": ["p"], "reason": "NOPERM pexpire" },
            })),
            "{e:?}"
        );
        // Only those of a kind there are.
        let mut gone = Earlier::default();
        gone.add(b"g", &Outcome::Lost("OOM".into()));
        assert_eq!(gone.told(cut()).data.as_deref().and_then(|d| d.get("earlier")), Some(&serde_json::json!({ "gone": { "count": 1, "keys": ["g"], "reason": "OOM" } })));
        // An error the server answered: as it was.
        let refused = DbError::query("NOPERM no");
        assert_eq!(earlier.told(refused.clone()).data, refused.data);
    }

    fn oom() -> Value {
        redis::parse_redis_value(b"-OOM command not allowed when used memory > 'maxmemory'.\r\n").unwrap()
    }

    /// The kind of each outcome: "Written", "Failed"…
    fn kinds(out: &[Outcome]) -> Vec<String> {
        out.iter().map(|o| format!("{o:?}").split('(').next().unwrap_or_default().to_owned()).collect()
    }

    /// Overwriting deletes the key, then writes it anew. When the DEL took it (it answered 1: the
    /// key was there), what came after was refused and the key isn't there now, what was there is
    /// gone: said apart from "not written", which reads as if the key were as before. Each needs
    /// its proof: a key that wasn't there (DEL answered 0) is only not written, and one nobody
    /// could ask about may be there in part.
    #[tokio::test]
    async fn an_overwrite_refused_after_its_delete_says_the_old_key_is_gone() {
        // DEL took it, HSET refused; EXISTS: not there.
        let mut c = Scripted(vec![vec![Value::Int(1), oom()], vec![Value::Int(0)]].into());
        let out = restore_batch(&mut c, &[hash()], true).await.unwrap();
        assert_eq!(kinds(&out), ["Lost"], "{out:?}");
        assert!(format!("{out:?}").contains("OOM command not allowed"), "{out:?}");
        assert!(c.0.is_empty());
        // With a time to live: PEXPIRE on a key that isn't there answers 0, not an error.
        let mut c = Scripted(vec![vec![Value::Int(1), oom(), Value::Int(0)], vec![Value::Int(0)]].into());
        assert_eq!(kinds(&restore_batch(&mut c, &[rec(Body::Set(vec![b"a".to_vec()]), 9000)], true).await.unwrap()), ["Lost"]);
        // It wasn't there (DEL answered 0): not written, nothing lost.
        let mut c = Scripted(vec![vec![Value::Int(0), oom()], vec![Value::Int(0)]].into());
        assert_eq!(kinds(&restore_batch(&mut c, &[hash()], true).await.unwrap()), ["Failed"]);
        // There now: written in part.
        let mut c = Scripted(vec![vec![Value::Int(1), oom()], vec![Value::Int(1)]].into());
        assert_eq!(kinds(&restore_batch(&mut c, &[hash()], true).await.unwrap()), ["PartlyWritten"]);
        // Asking isn't allowed, or the connection dropped before the answer: it may be there.
        let noperm = redis::parse_redis_value(b"-NOPERM User u has no permissions to run the 'exists' command\r\n").unwrap();
        let mut c = Scripted(vec![vec![Value::Int(1), oom()], vec![noperm]].into());
        assert_eq!(kinds(&restore_batch(&mut c, &[hash()], true).await.unwrap()), ["PartlyWritten"]);
        let mut c = Scripted(vec![vec![Value::Int(1), oom()], vec![]].into());
        assert_eq!(kinds(&restore_batch(&mut c, &[hash()], true).await.unwrap()), ["PartlyWritten"]);
        // A string is one SET, no DEL: refused, the old value stays, and nobody is asked.
        let mut c = Scripted(vec![vec![oom()]].into());
        assert_eq!(kinds(&restore_batch(&mut c, &[rec(Body::String(b"v".to_vec()), -1)], true).await.unwrap()), ["Failed"]);
        assert!(c.0.is_empty());
        // In one pipeline, each by the answer to its own DEL.
        let mut c = Scripted(vec![vec![Value::Int(1), oom(), Value::Int(0), oom(), oom()], vec![Value::Int(0), Value::Int(0)]].into());
        let out = restore_batch(&mut c, &[hash(), hash(), rec(Body::String(b"v".to_vec()), -1)], true).await.unwrap();
        assert_eq!(kinds(&out), ["Lost", "Failed", "Failed"], "{out:?}");
        assert!(c.0.is_empty());
    }

    /// The slot moved after the DEL took the key: the rest goes to the node that has the slot now,
    /// from the DEL on. Refused there too and not there: gone, by the first node's DEL or the
    /// second's.
    #[tokio::test]
    async fn a_key_deleted_before_its_slot_moved_is_said_to_be_gone() {
        // Node before: DEL took it, HSET moved. Node after: DEL found nothing, HSET refused; not there.
        let mut c = Scripted(vec![vec![Value::Int(1), moved()], vec![Value::Int(0), oom()], vec![Value::Int(0)]].into());
        assert_eq!(kinds(&restore_batch(&mut c, &[hash()], true).await.unwrap()), ["Lost"]);
        assert!(c.0.is_empty());
        // Neither DEL found it: not written.
        let mut c = Scripted(vec![vec![Value::Int(0), moved()], vec![Value::Int(0), oom()], vec![Value::Int(0)]].into());
        assert_eq!(kinds(&restore_batch(&mut c, &[hash()], true).await.unwrap()), ["Failed"]);
        // All moved at once; the node after had it.
        let mut c = Scripted(vec![vec![moved(), moved()], vec![Value::Int(1), oom()], vec![Value::Int(0)]].into());
        assert_eq!(kinds(&restore_batch(&mut c, &[hash()], true).await.unwrap()), ["Lost"]);
        // Asking there isn't possible: it may be there.
        let mut c = Scripted(vec![vec![Value::Int(1), moved()], vec![Value::Int(0), oom()], vec![]].into());
        assert_eq!(kinds(&restore_batch(&mut c, &[hash()], true).await.unwrap()), ["PartlyWritten"]);
    }
}
