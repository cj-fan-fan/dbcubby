//! Redis key export and import (one server, cluster or sentinel: the driver routes each key).
//!
//! File format: JSON Lines, UTF-8. The first line describes the file, every other line is one
//! key:
//!
//! ```text
//! {"dbClientRedisExport":1,"mode":"json","exportedAtMs":1765400000000,"source":"Redis 7.4.1","db":0}
//! {"key":"user:1","type":"hash","ttlMs":-1,"value":[["name","Alice"],["age","30"]]}
//! {"key":"session:9","type":"string","ttlMs":86391000,"value":"…"}
//! {"key":{"base64":"iVBORw=="},"type":"list","ttlMs":-1,"value":["a",{"base64":"/w=="}]}
//! {"key":"events","type":"stream","ttlMs":-1,"value":{"entries":[["1700000000000-0",[["k","v"]]]],"lastId":"1700000000000-0","entriesAdded":1,"groups":[{"name":"g","lastDeliveredId":"1700000000000-0","entriesRead":1,"consumers":["c1"],"pending":[["1700000000000-0","c1",2,5000]]}]}}
//! {"key":"geo","type":"zset","ttlMs":-1,"value":[["a","3471579339700058"]]}
//! {"key":"user:1","type":"hash","ttlMs":-1,"dump":"DQAAAA…"}            ← DUMP mode
//! ```
//!
//! - Bytes (keys, fields, values) are JSON strings when they are valid UTF-8, otherwise
//!   `{"base64": …}`, so binary data round-trips exactly.
//! - Hash: `[field, value]` pairs (order kept, binary fields possible). List / set: values.
//!   Zset: `[member, score]` with the score as the server writes it (full precision, `inf`).
//!   Stream: entries with their ids, the last generated id (and, from Redis 7, `entriesAdded`
//!   / `maxDeletedId`), and the consumer groups: `lastDeliveredId`, `entriesRead`, consumers
//!   and the pending entries `[id, consumer, deliveries, idle ms]`. Files written before 1.2.0
//!   have only `name` / `lastDeliveredId` per group and import as before. On import the PEL
//!   is rebuilt with `XCLAIM … IDLE RETRYCOUNT FORCE JUSTID`: same entries, consumers and
//!   delivery counts; the idle time is the one at export (the time between export and import
//!   does not count) and the consumers' seen / active times are those of the import.
//! - `ttlMs`: time to live left when the key was read, in milliseconds; -1 = none. Import
//!   sets the same time to live again (relative, like `redis-cli --rdb` + restore tools do).
//! - `mode: "json"` is readable, editable, diffable and works across Redis / Valkey versions;
//!   `mode: "dump"` stores `DUMP` payloads: exact (encodings, stream PEL, module types) and
//!   fastest, but `RESTORE` refuses payloads from a newer RDB version. In JSON mode, keys of
//!   types JSON cannot describe (modules) are stored as `"dump"` too.

use std::fs::File;
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::sync::Arc;
use std::time::Instant;

use data_encoding::BASE64;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value as Json};

use super::encoding;
use super::job::{self, Job, Summary};
use crate::drivers::keyvalue::{KvBytes, ScanRequest};
use crate::drivers::redis::dump::{
    Body, DumpMode, KeyRecord, Outcome, Pairs, PendingEntry, StreamGroup, StreamMeta,
};
use crate::drivers::KeyValueConnection;
use crate::error::{DbError, DbResult};

/// Format version written in the header.
pub const FORMAT_VERSION: u32 = 1;
/// Keys per round of reads / writes.
const BATCH: usize = 500;
/// Failed keys listed in the summary.
const SHOWN_FAILURES: usize = 5;

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RedisExport {
    pub db: u32,
    /// Keys picked in the UI. When empty, `pattern` selects (`SCAN MATCH`; empty = all).
    #[serde(default)]
    pub keys: Vec<KvBytes>,
    #[serde(default)]
    pub pattern: Option<String>,
    pub mode: DumpMode,
    pub path: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Conflict {
    /// Keep the existing key.
    Skip,
    /// Overwrite it (`DEL` + write, `RESTORE … REPLACE`).
    Replace,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RedisImport {
    pub db: u32,
    pub path: String,
    pub conflict: Conflict,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Header {
    pub db_client_redis_export: u32,
    pub mode: DumpMode,
    #[serde(default)]
    pub exported_at_ms: Option<i64>,
    #[serde(default)]
    pub source: Option<String>,
    #[serde(default)]
    pub db: Option<u32>,
}

/// What the import dialog shows before starting.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FileInfo {
    #[serde(flatten)]
    pub header: Header,
    pub keys: u64,
    pub bytes: u64,
}

// ---------------------------------------------------------------------------------------
// Encoding
// ---------------------------------------------------------------------------------------

fn bytes_json(b: &[u8]) -> Json {
    match std::str::from_utf8(b) {
        Ok(s) => Json::String(s.to_owned()),
        Err(_) => json!({ "base64": BASE64.encode(b) }),
    }
}

fn json_bytes(v: &Json) -> Result<Vec<u8>, String> {
    match v {
        Json::String(s) => Ok(s.as_bytes().to_vec()),
        Json::Object(m) => match m.get("base64") {
            Some(Json::String(b)) => BASE64
                .decode(b.as_bytes())
                .map_err(|e| tr!(TRANSFER_INVALID_BASE64_E, e)),
            _ => Err(trs!(TRANSFER_SHOULD_STRING_BASE64).into()),
        },
        Json::Number(n) => Ok(n.to_string().into_bytes()),
        other => Err(tr!(TRANSFER_SHOULD_STRING_NOT_OTHER, other)),
    }
}

fn pairs_json(p: &[(Vec<u8>, Vec<u8>)]) -> Json {
    Json::Array(
        p.iter()
            .map(|(a, b)| json!([bytes_json(a), bytes_json(b)]))
            .collect(),
    )
}

fn json_pairs(v: &Json) -> Result<Pairs, String> {
    let Json::Array(items) = v else {
        return Err(trs!(TRANSFER_SHOULD_BE_PAIR_LIST).into());
    };
    items
        .iter()
        .map(|p| match p {
            Json::Array(two) if two.len() == 2 => Ok((json_bytes(&two[0])?, json_bytes(&two[1])?)),
            _ => Err(trs!(TRANSFER_SHOULD_FIELD_VALUE).into()),
        })
        .collect()
}

fn json_list(v: &Json) -> Result<Vec<Vec<u8>>, String> {
    let Json::Array(items) = v else {
        return Err(trs!(TRANSFER_SHOULD_ARRAY).into());
    };
    items.iter().map(json_bytes).collect()
}

/// One key as a line (without the newline).
pub fn encode_record(r: &KeyRecord) -> String {
    let mut obj = serde_json::Map::new();
    obj.insert("key".into(), bytes_json(&r.key));
    obj.insert("type".into(), Json::String(r.key_type.clone()));
    obj.insert("ttlMs".into(), json!(r.ttl_ms));
    match &r.body {
        Body::Dump(payload) => {
            obj.insert("dump".into(), Json::String(BASE64.encode(payload)));
        }
        body => {
            let value = match body {
                Body::String(v) => bytes_json(v),
                Body::Hash(p) => pairs_json(p),
                Body::List(v) | Body::Set(v) => {
                    Json::Array(v.iter().map(|b| bytes_json(b)).collect())
                }
                Body::Zset(m) => {
                    Json::Array(m.iter().map(|(m, s)| json!([bytes_json(m), s])).collect())
                }
                Body::Stream {
                    entries,
                    meta,
                    groups,
                } => {
                    let mut o = serde_json::Map::new();
                    o.insert(
                        "entries".into(),
                        Json::Array(
                            entries
                                .iter()
                                .map(|(id, f)| json!([id, pairs_json(f)]))
                                .collect(),
                        ),
                    );
                    o.insert("lastId".into(), json!(meta.last_id));
                    if let Some(n) = meta.entries_added {
                        o.insert("entriesAdded".into(), json!(n));
                    }
                    if let Some(d) = &meta.max_deleted_id {
                        o.insert("maxDeletedId".into(), json!(d));
                    }
                    o.insert(
                        "groups".into(),
                        Json::Array(groups.iter().map(group_json).collect()),
                    );
                    Json::Object(o)
                }
                Body::Dump(_) => unreachable!(),
            };
            obj.insert("value".into(), value);
        }
    }
    Json::Object(obj).to_string()
}

fn group_json(g: &StreamGroup) -> Json {
    let mut o = serde_json::Map::new();
    o.insert("name".into(), json!(g.name));
    o.insert("lastDeliveredId".into(), json!(g.last_delivered_id));
    if let Some(n) = g.entries_read {
        o.insert("entriesRead".into(), json!(n));
    }
    o.insert("consumers".into(), json!(g.consumers));
    o.insert(
        "pending".into(),
        Json::Array(
            g.pending
                .iter()
                .map(|p| json!([p.id, p.consumer, p.deliveries, p.idle_ms]))
                .collect(),
        ),
    );
    Json::Object(o)
}

fn json_group(g: &Json) -> Result<StreamGroup, String> {
    let name = g
        .get("name")
        .and_then(Json::as_str)
        .ok_or(trs!(TRANSFER_CONSUMER_GROUP_MISSING_NAME))?
        .to_owned();
    let consumers = match g.get("consumers") {
        Some(Json::Array(a)) => a
            .iter()
            .map(|c| {
                c.as_str()
                    .map(str::to_owned)
                    .ok_or(trs!(TRANSFER_CONSUMER_NAMES_SHOULD_STRINGS))
            })
            .collect::<Result<_, _>>()?,
        _ => Vec::new(),
    };
    let pending = match g.get("pending") {
        Some(Json::Array(a)) => a
            .iter()
            .map(|p| match p.as_array().map(Vec::as_slice) {
                Some([id, consumer, rest @ ..]) => Ok(PendingEntry {
                    id: id
                        .as_str()
                        .ok_or(trs!(TRANSFER_PENDING_MESSAGE_IDS_SHOULD_STRINGS))?
                        .to_owned(),
                    consumer: consumer
                        .as_str()
                        .ok_or(trs!(TRANSFER_PENDING_MESSAGE_CONSUMERS_SHOULD_STRINGS))?
                        .to_owned(),
                    deliveries: rest.first().and_then(Json::as_u64).unwrap_or(1),
                    idle_ms: rest.get(1).and_then(Json::as_u64).unwrap_or(0),
                }),
                _ => Err(trs!(TRANSFER_PENDING_MESSAGE_SHOULD_ID_CONSUMER)),
            })
            .collect::<Result<_, _>>()?,
        _ => Vec::new(),
    };
    Ok(StreamGroup {
        name,
        last_delivered_id: g
            .get("lastDeliveredId")
            .and_then(Json::as_str)
            .unwrap_or("0-0")
            .to_owned(),
        entries_read: g.get("entriesRead").and_then(Json::as_u64),
        consumers,
        pending,
        // Files since 1.2.0 always list the consumers, even none.
        position_only: g.get("consumers").is_none(),
    })
}

/// One line back into a key.
pub fn decode_record(line: &str) -> Result<KeyRecord, String> {
    let v: Json = serde_json::from_str(line).map_err(|e| tr!(TRANSFER_NOT_VALID_JSON_E, e))?;
    let key = json_bytes(v.get("key").ok_or(trs!(TRANSFER_MISSING_KEY))?)?;
    if key.is_empty() {
        return Err(trs!(TRANSFER_KEY_CANT_EMPTY).into());
    }
    let key_type = v
        .get("type")
        .and_then(Json::as_str)
        .unwrap_or("")
        .to_owned();
    let ttl_ms = v.get("ttlMs").and_then(Json::as_i64).unwrap_or(-1);
    let body = if let Some(d) = v.get("dump") {
        let s = d.as_str().ok_or(trs!(TRANSFER_DUMP_SHOULD_BASE64_STRING))?;
        Body::Dump(
            BASE64
                .decode(s.as_bytes())
                .map_err(|e| tr!(TRANSFER_INVALID_BASE64_DUMP_E, e))?,
        )
    } else {
        let value = v.get("value").ok_or(trs!(TRANSFER_MISSING_VALUE))?;
        match key_type.as_str() {
            "string" => Body::String(json_bytes(value)?),
            "hash" => Body::Hash(json_pairs(value)?),
            "list" => Body::List(json_list(value)?),
            "set" => Body::Set(json_list(value)?),
            "zset" => {
                let Json::Array(items) = value else {
                    return Err(trs!(TRANSFER_ZSET_SHOULD_MEMBER_SCORE).into());
                };
                let members = items
                    .iter()
                    .map(|p| match p {
                        Json::Array(two) if two.len() == 2 => {
                            let score = match &two[1] {
                                Json::String(s) => s.clone(),
                                Json::Number(n) => n.to_string(),
                                _ => return Err(trs!(TRANSFER_SCORE_SHOULD_NUMBER).to_owned()),
                            };
                            crate::drivers::redis::parse_score(&score).map_err(|e| e.message)?;
                            Ok((json_bytes(&two[0])?, score))
                        }
                        _ => Err(trs!(TRANSFER_SHOULD_MEMBER_SCORE).into()),
                    })
                    .collect::<Result<_, _>>()?;
                Body::Zset(members)
            }
            "stream" => {
                let entries = match value.get("entries") {
                    Some(Json::Array(items)) => items
                        .iter()
                        .map(|e| match e {
                            Json::Array(two) if two.len() == 2 => {
                                let id = two[0]
                                    .as_str()
                                    .ok_or(trs!(TRANSFER_MESSAGE_IDS_SHOULD_STRINGS))?
                                    .to_owned();
                                Ok((id, json_pairs(&two[1])?))
                            }
                            _ => Err(trs!(TRANSFER_SHOULD_ID_FIELD_VALUE).to_owned()),
                        })
                        .collect::<Result<_, _>>()?,
                    _ => Vec::new(),
                };
                let groups = match value.get("groups") {
                    Some(Json::Array(items)) => {
                        items.iter().map(json_group).collect::<Result<_, _>>()?
                    }
                    _ => Vec::new(),
                };
                let meta = StreamMeta {
                    last_id: value
                        .get("lastId")
                        .and_then(Json::as_str)
                        .map(str::to_owned),
                    entries_added: value.get("entriesAdded").and_then(Json::as_u64),
                    max_deleted_id: value
                        .get("maxDeletedId")
                        .and_then(Json::as_str)
                        .map(str::to_owned),
                };
                Body::Stream {
                    entries,
                    meta,
                    groups,
                }
            }
            other => return Err(tr!(TRANSFER_UNKNOWN_TYPE_OTHER_ONLY_DUMP, other)),
        }
    };
    Ok(KeyRecord {
        key,
        key_type,
        ttl_ms,
        body,
    })
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

// ---------------------------------------------------------------------------------------
// Export
// ---------------------------------------------------------------------------------------

struct Writer {
    out: BufWriter<File>,
    bytes: u64,
}

impl Writer {
    fn line(&mut self, s: &str) -> DbResult<()> {
        self.out.write_all(s.as_bytes())?;
        self.out.write_all(b"\n")?;
        self.bytes += s.len() as u64 + 1;
        Ok(())
    }
}

#[derive(Default)]
struct Tally {
    written: u64,
    /// Keys that expired or were deleted between SCAN and reading them.
    gone: u64,
    /// JSON mode: keys stored as DUMP (module types).
    as_dump: u64,
    streams_with_groups: u64,
    /// Pending entries (all groups of all streams).
    pending: u64,
}

impl Tally {
    fn add(
        &mut self,
        w: &mut Writer,
        records: Vec<Option<KeyRecord>>,
        json_mode: bool,
    ) -> DbResult<()> {
        for r in records {
            let Some(r) = r else {
                self.gone += 1;
                continue;
            };
            if json_mode && matches!(r.body, Body::Dump(_)) {
                self.as_dump += 1;
            }
            if let Body::Stream { groups, .. } = &r.body {
                if !groups.is_empty() {
                    self.streams_with_groups += 1;
                }
                self.pending += groups.iter().map(|g| g.pending.len() as u64).sum::<u64>();
            }
            w.line(&encode_record(&r))?;
            self.written += 1;
        }
        Ok(())
    }
}

/// Exports the chosen keys (or the keys matching the pattern) to `req.path`. A cancelled or
/// failed export removes the file.
pub async fn export(
    conn: Arc<dyn KeyValueConnection>,
    source: String,
    req: &RedisExport,
    job: &Job,
) -> DbResult<Summary> {
    let started = Instant::now();
    let path = req.path.clone();
    let r = export_inner(conn, source, req, job).await;
    if r.is_err() {
        let _ = std::fs::remove_file(&path);
    }
    r.map(|mut s| {
        s.elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
        s
    })
}

async fn export_inner(
    conn: Arc<dyn KeyValueConnection>,
    source: String,
    req: &RedisExport,
    job: &Job,
) -> DbResult<Summary> {
    let file = File::create(&req.path)
        .map_err(|e| DbError::query(tr!(TRANSFER_CANT_CREATE_FILE_PATH_E, path = req.path, e)))?;
    let mut w = Writer {
        out: BufWriter::with_capacity(256 * 1024, file),
        bytes: 0,
    };
    let header = Header {
        db_client_redis_export: FORMAT_VERSION,
        mode: req.mode,
        exported_at_ms: Some(now_ms()),
        source: Some(source),
        db: Some(req.db),
    };
    w.line(&serde_json::to_string(&header).map_err(|e| DbError::internal(e.to_string()))?)?;

    let mut t = Tally::default();
    let json_mode = req.mode == DumpMode::Json;

    if !req.keys.is_empty() {
        let keys: Vec<Vec<u8>> = req
            .keys
            .iter()
            .map(KvBytes::to_vec)
            .collect::<DbResult<_>>()?;
        job.update(true, |p| {
            p.stage = trs!(TRANSFER_EXPORTING_KEYS).into();
            p.total_rows = Some(keys.len() as u64);
        });
        for chunk in keys.chunks(BATCH) {
            job.check()?;
            let records = conn.dump_keys(req.db, chunk, req.mode).await?;
            t.add(&mut w, records, json_mode)?;
            let (rows, bytes) = (t.written + t.gone, w.bytes);
            job.update(false, |p| {
                p.rows = rows;
                p.bytes = bytes;
            });
        }
    } else {
        let pattern = req.pattern.clone().filter(|p| !p.trim().is_empty());
        // Total for the progress bar: the database's key count when exporting everything.
        let total = if pattern.as_deref().is_none_or(|p| p == "*") {
            conn.databases()
                .await
                .ok()
                .and_then(|dbs| dbs.into_iter().find(|d| d.index == req.db))
                .map(|d| d.keys)
        } else {
            None
        };
        job.update(true, |p| {
            p.stage = trs!(TRANSFER_SCANNING_EXPORTING_KEYS).into();
            p.total_rows = total;
        });
        let mut cursor: Option<String> = None;
        loop {
            job.check()?;
            let page = conn
                .scan(&ScanRequest {
                    db: req.db,
                    pattern: pattern.clone(),
                    cursor: cursor.clone(),
                    count: BATCH as u32,
                })
                .await?;
            let keys: Vec<Vec<u8>> = page
                .keys
                .iter()
                .map(|k| k.key.to_vec())
                .collect::<DbResult<_>>()?;
            // SCAN may return a key twice (rehashing): drop repeats within the page.
            let mut seen = std::collections::HashSet::new();
            let keys: Vec<Vec<u8>> = keys
                .into_iter()
                .filter(|k| seen.insert(k.clone()))
                .collect();
            for chunk in keys.chunks(BATCH) {
                job.check()?;
                let records = conn.dump_keys(req.db, chunk, req.mode).await?;
                t.add(&mut w, records, json_mode)?;
            }
            let (rows, bytes) = (t.written + t.gone, w.bytes);
            job.update(false, |p| {
                p.rows = rows;
                p.bytes = bytes;
            });
            if page.cursor == "0" {
                break;
            }
            cursor = Some(page.cursor);
        }
    }
    w.out.flush()?;
    let bytes = w.bytes;
    let Tally {
        written,
        gone,
        as_dump,
        streams_with_groups,
        pending,
    } = t;
    job.update(true, |p| {
        p.rows = written + gone;
        p.bytes = bytes;
    });

    let mut notes = Vec::new();
    if gone > 0 {
        notes.push(tr!(
            TRANSFER_GONE_EXPIRED_WERE_DELETED_BEFORE,
            gone = job::count(gone)
        ));
    }
    if as_dump > 0 {
        notes.push(tr!(
            TRANSFER_DUMP_TYPES_JSON_CANT_EXPRESS,
            as_dump = job::count(as_dump)
        ));
    }
    if streams_with_groups > 0 && json_mode {
        notes.push(tr!(
            TRANSFER_STREAMS_GROUPS_STREAMS_CONSUMER_GROUPS,
            streams_with_groups = job::count(streams_with_groups),
            pending = job::count(pending)
        ));
    }
    Ok(Summary {
        affected: None,
        before: None,
        rows: written,
        skipped: gone,
        partly: 0,
        failed: 0,
        lost: 0,
        elapsed_ms: 0.0,
        files: vec![req.path.clone()],
        notes,
    })
}

// ---------------------------------------------------------------------------------------
// Import
// ---------------------------------------------------------------------------------------

fn read_header(line: &str) -> DbResult<Header> {
    let h: Header = serde_json::from_str(line.trim_start_matches('\u{feff}')).map_err(|_| {
        DbError::query(trs!(TRANSFER_ISNT_REDIS_FILE_EXPORTED_APP))
            .with_hint(trs!(TRANSFER_ONLY_JSONL_FILES_MADE_EXPORT))
    })?;
    if h.db_client_redis_export > FORMAT_VERSION {
        return Err(DbError::query(tr!(
            TRANSFER_FILE_NEWER_FORMAT_DB_CLIENT,
            db_client_redis_export = h.db_client_redis_export
        )));
    }
    Ok(h)
}

/// Header, key count and size of an export file.
pub fn inspect(path: &str) -> DbResult<FileInfo> {
    let file =
        File::open(path).map_err(|e| DbError::query(tr!(TRANSFER_CANT_OPEN_PATH_E, path, e)))?;
    let bytes = file.metadata().map(|m| m.len()).unwrap_or(0);
    let mut reader = BufReader::with_capacity(256 * 1024, file);
    let mut first = String::new();
    reader.read_line(&mut first)?;
    let header = read_header(&first)?;
    let mut keys = 0u64;
    let mut buf = Vec::new();
    loop {
        buf.clear();
        if reader.read_until(b'\n', &mut buf)? == 0 {
            break;
        }
        if buf.iter().any(|b| !b.is_ascii_whitespace()) {
            keys += 1;
        }
    }
    Ok(FileInfo {
        header,
        keys,
        bytes,
    })
}

/// [`import`] after `before`, the backup made for it (overwriting, with backups on): keys it left
/// gone, and a batch the connection dropped in, name that backup, where their old values are.
/// Without such a backup (none was made, or the import went on without it) as [`import`].
pub async fn import_after(
    conn: Arc<dyn KeyValueConnection>,
    req: &RedisImport,
    before: Option<&crate::backup::model::Entry>,
    job: &Arc<Job>,
) -> DbResult<Summary> {
    let r = import(conn, req, job).await;
    let Some(before) = before else { return r };
    let name = crate::backup::model::BackupName::from(before);
    match r {
        Ok(mut s) => {
            if s.lost > 0 {
                s.before = Some(name);
            }
            Ok(s)
        }
        Err(e) if crate::drivers::redis::dump::in_part_batch(&e) => Err(e.add_data(json!({ "before": name }))),
        Err(e) => Err(e),
    }
}

/// Imports an export file. Existing keys are skipped or overwritten (`req.conflict`); every
/// key gets the time to live it had left when exported. Stopping keeps what was imported.
pub async fn import(
    conn: Arc<dyn KeyValueConnection>,
    req: &RedisImport,
    job: &Arc<Job>,
) -> DbResult<Summary> {
    let started = Instant::now();
    // Export files are UTF-8 (ASCII, as the app writes them): all of it is read once before the
    // first key is written.
    let utf8 = encoding::Pick::Chosen(encoding_rs::UTF_8);
    encoding::settle(std::path::Path::new(&req.path), utf8, false, true, job).await?;
    let info = {
        let path = req.path.clone();
        crate::i18n::spawn_blocking(move || inspect(&path)).await??
    };
    let file = File::open(&req.path)
        .map_err(|e| DbError::query(tr!(TRANSFER_CANT_OPEN_PATH_E, path = req.path, e)))?;
    let mut reader = BufReader::with_capacity(256 * 1024, file);
    let mut line = String::new();
    let mut read = reader.read_line(&mut line)? as u64;
    job.update(true, |p| {
        p.stage = trs!(TRANSFER_IMPORTING_KEYS).into();
        p.total_rows = Some(info.keys);
        p.total_bytes = Some(info.bytes);
    });

    let replace = req.conflict == Conflict::Replace;
    let mut tally = KeyTally::default();
    let mut streams = StreamTally::default();
    let mut line_no = 1u64;
    let mut batch: Vec<KeyRecord> = Vec::with_capacity(BATCH);
    let mut done = false;
    while !done {
        job.check()?;
        batch.clear();
        while batch.len() < BATCH {
            line.clear();
            let n = reader.read_line(&mut line)?;
            if n == 0 {
                done = true;
                break;
            }
            read += n as u64;
            line_no += 1;
            if line.trim().is_empty() {
                continue;
            }
            match decode_record(line.trim_end()) {
                Ok(r) => batch.push(r),
                Err(e) => tally.failed.add(SHOWN_FAILURES, || tr!(TRANSFER_LINE_LINE_NO_E, line_no, e)),
            }
        }
        if !batch.is_empty() {
            // Cut short by the connection: with what the batches before did.
            let outcomes = conn.restore_keys(req.db, &batch, replace).await.map_err(|e| tally.earlier.told(e))?;
            for (r, o) in batch.iter().zip(outcomes) {
                if tally.add(&r.key, o, SHOWN_FAILURES) {
                    streams.add(r);
                }
            }
        }
        let (rows, errors) = (tally.done(), tally.errors());
        job.update(false, |p| {
            p.rows = rows;
            p.bytes = read;
            p.errors = errors;
        });
    }
    job.update(true, |p| {
        p.rows = tally.done();
        p.bytes = read;
        p.errors = tally.errors();
    });
    let mut notes = import_notes(&tally);
    notes.extend(streams.notes());
    Ok(tally.summary(started, notes))
}

/// What became of the keys an import or a test data run wrote: each kind counted apart, and the
/// first few of each that went wrong named with the server's answer.
#[derive(Debug, Default)]
pub struct KeyTally {
    pub written: u64,
    /// There already, and left as they were, as asked.
    pub skipped: u64,
    /// Not written (the server refused, or a line of the file was wrong).
    pub failed: job::Listed,
    /// Maybe written in part: neither imported nor left out.
    pub partly: job::Listed,
    /// There, deleted to be overwritten, and not written again: gone.
    pub lost: job::Listed,
    /// The keys gone and maybe in part so far, for the error of a later batch the connection
    /// drops in.
    pub earlier: crate::drivers::redis::dump::Earlier,
}

impl KeyTally {
    /// Counts what became of key `key`, naming it while fewer than `shown` of its kind are;
    /// `true` when it was written.
    pub fn add(&mut self, key: &[u8], o: Outcome, shown: usize) -> bool {
        let named = |msg: String| move || tr!(TRANSFER_KEY_MSG, key = crate::drivers::redis::key_name(key), msg);
        self.earlier.add(key, &o);
        match o {
            Outcome::Written => {
                self.written += 1;
                return true;
            }
            Outcome::Skipped => self.skipped += 1,
            Outcome::Failed(msg) => self.failed.add(shown, named(msg)),
            Outcome::PartlyWritten(msg) => self.partly.add(shown, named(msg)),
            Outcome::Lost(msg) => self.lost.add(shown, named(msg)),
        }
        false
    }

    /// Keys that went wrong, of all kinds.
    pub fn errors(&self) -> u64 {
        self.failed.count + self.partly.count + self.lost.count
    }

    /// Keys gone through so far.
    pub fn done(&self) -> u64 {
        self.written + self.skipped + self.errors()
    }

    /// The summary: the headline counts each kind apart.
    pub fn summary(&self, started: Instant, notes: Vec<String>) -> Summary {
        Summary {
            affected: None,
            before: None,
            rows: self.written,
            skipped: self.skipped,
            partly: self.partly.count,
            failed: self.failed.count,
            lost: self.lost.count,
            elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
            files: Vec::new(),
            notes,
        }
    }
}

/// The notes of an import about its keys: those skipped, not imported, maybe written in part, gone.
fn import_notes(t: &KeyTally) -> Vec<String> {
    let sep = trs!(TRANSFER_CLAUSE_SEP);
    let mut notes = Vec::new();
    if t.skipped > 0 {
        notes.push(tr!(TRANSFER_SKIPPED_ALREADY_EXISTED_WERE_SKIPPED, skipped = job::count(t.skipped)));
    }
    // The keys that are gone first, then those maybe written in part, then those not imported
    // (what was there stays), as a restore's card lists them.
    if t.lost.count > 0 {
        notes.push(tr!(TRANSFER_KEYS_LOST, count = job::count(t.lost.count), keys = t.lost.text(sep)));
    }
    if t.partly.count > 0 {
        let keys = t.partly.text(sep);
        // With what to do: neither imported nor left out.
        notes.push(tr!(TRANSFER_KEYS_PARTLY_WRITTEN, count = job::count(t.partly.count), end = job::stop_after(&keys), keys));
    }
    if t.failed.count > 0 {
        notes.push(tr!(TRANSFER_FAILED_WERENT_IMPORTED_FAILURES, failed = job::count(t.failed.count), failures = t.failed.text(sep)));
    }
    notes
}

/// What an import did with stream consumer groups, for the notes.
#[derive(Default, Debug, PartialEq)]
struct StreamTally {
    pending: u64,
    /// Pending entries whose message is no longer in the stream: the server cannot put them
    /// back in the PEL.
    pending_lost: u64,
    /// Groups with only a position (files before 1.2.0).
    position_only: u64,
    /// Other groups without `entries-read`: their lag is unknown after import.
    no_entries_read: u64,
}

impl StreamTally {
    fn add(&mut self, r: &KeyRecord) {
        let Body::Stream {
            entries, groups, ..
        } = &r.body
        else {
            return;
        };
        let ids: std::collections::HashSet<&str> =
            entries.iter().map(|(id, _)| id.as_str()).collect();
        for g in groups {
            self.pending += g.pending.len() as u64;
            self.pending_lost += g
                .pending
                .iter()
                .filter(|p| !ids.contains(p.id.as_str()))
                .count() as u64;
            if g.position_only {
                self.position_only += 1;
            } else if g.entries_read.is_none() {
                self.no_entries_read += 1;
            }
        }
    }

    fn notes(&self) -> Vec<String> {
        let mut notes = Vec::new();
        let restored = self.pending - self.pending_lost;
        if restored > 0 {
            notes.push(tr!(
                TRANSFER_RESTORED_STREAM_PENDING_MESSAGES_OWNING,
                restored = job::count(restored)
            ));
        }
        if self.pending_lost > 0 {
            notes.push(tr!(
                TRANSFER_MESSAGES_PENDING_LOST_PENDING_ENTRIES,
                pending_lost = job::count(self.pending_lost)
            ));
        }
        if self.position_only > 0 {
            notes.push(tr!(
                TRANSFER_POSITION_ONLY_CONSUMER_GROUPS_HAVE,
                position_only = job::count(self.position_only)
            ));
        }
        if self.no_entries_read > 0 {
            notes.push(tr!(
                TRANSFER_NO_ENTRIES_READ_CONSUMER_GROUPS,
                no_entries_read = job::count(self.no_entries_read)
            ));
        }
        notes
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::i18n::{with_lang, Lang};

    const OOM: &str = "OOM command not allowed when used memory > 'maxmemory'.";

    /// The notes of `outcomes` (key name, outcome), made as an import makes them.
    fn notes(outcomes: &[(&str, Outcome)]) -> Vec<String> {
        let mut t = KeyTally::default();
        for (k, o) in outcomes {
            t.add(k.as_bytes(), o.clone(), SHOWN_FAILURES);
        }
        import_notes(&t)
    }

    /// An import whose keys went wrong in every way: each kind counted and said apart (keys not
    /// imported were counted as skipped before 2.0.0), the keys gone named first, then those maybe
    /// written in part, then those not imported; the first five of each, then how many more, and
    /// nothing of ours after a server's full stop ("'maxmemory'.；", "'maxmemory'.。").
    #[test]
    fn an_imports_notes_tell_each_kind_apart() {
        let mut all: Vec<(String, Outcome)> = (0..7).map(|i| (format!("f{i}"), Outcome::Failed(OOM.into()))).collect();
        all.push(("p".into(), Outcome::PartlyWritten(OOM.into())));
        all.push(("g".into(), Outcome::Lost("NOPERM User u has no permissions to run the 'hset' command".into())));
        all.push(("s".into(), Outcome::Skipped));
        all.push(("w".into(), Outcome::Written));
        let all: Vec<(&str, Outcome)> = all.iter().map(|(k, o)| (k.as_str(), o.clone())).collect();
        let mut t = KeyTally::default();
        let written: Vec<bool> = all.iter().map(|(k, o)| t.add(k.as_bytes(), o.clone(), SHOWN_FAILURES)).collect();
        assert_eq!(written.iter().filter(|w| **w).count(), 1);
        let s = t.summary(Instant::now(), Vec::new());
        assert_eq!((s.rows, s.skipped, s.failed, s.partly, s.lost, t.errors(), t.done()), (1, 1, 7, 1, 1, 9, 11));
        let five = |sep: &str| (0..5).map(|i| format!("f{i}{sep}{OOM}")).collect::<Vec<_>>().join(" ");
        assert_eq!(
            with_lang(Lang::Zh, || notes(&all)),
            [
                "1 个 key 已经存在，按设置跳过（没有改动）".to_owned(),
                "1 个 key 原来的已经删掉，新的没写进去，现在库里没有了：g：NOPERM User u has no permissions to run the 'hset' command".to_owned(),
                format!("1 个 key 可能只写了一部分：p：{OOM} 再导入一次时，“已存在的 key”请选“覆盖”；选“跳过”会把它们当成已经导入过"),
                format!("7 个 key 没有导入：{} 还有 2 个没有列出来", five("：")),
            ]
        );
        assert_eq!(
            with_lang(Lang::En, || notes(&all)),
            [
                "1 key already existed and was skipped as set (unchanged)".to_owned(),
                "1 key is no longer in the database (the old value was deleted, the new one wasn’t written): g: NOPERM User u has no permissions to run the 'hset' command".to_owned(),
                format!("1 key may be only partly written: p: {OOM} When you import again, choose Overwrite under Existing keys; Skip would take them as already imported"),
                format!("7 keys weren’t imported: {} 2 more not listed", five(": ")),
            ]
        );
        // Answers without a stop of their own: our marks as before.
        let plain = [("a", Outcome::PartlyWritten("NOPERM no".into())), ("b", Outcome::PartlyWritten("NOPERM no".into())), ("c", Outcome::Failed("ERR bad".into()))];
        assert_eq!(
            with_lang(Lang::Zh, || notes(&plain)),
            ["2 个 key 可能只写了一部分：a：NOPERM no；b：NOPERM no。再导入一次时，“已存在的 key”请选“覆盖”；选“跳过”会把它们当成已经导入过", "1 个 key 没有导入：c：ERR bad"]
        );
        assert_eq!(
            with_lang(Lang::En, || notes(&plain)),
            ["2 keys may be only partly written: a: NOPERM no; b: NOPERM no. When you import again, choose Overwrite under Existing keys; Skip would take them as already imported", "1 key wasn’t imported: c: ERR bad"]
        );
        // Only skipped: the one line it always had.
        let skipped = [("s", Outcome::Skipped), ("t", Outcome::Skipped)];
        assert_eq!(with_lang(Lang::Zh, || notes(&skipped)), ["2 个 key 已经存在，按设置跳过（没有改动）"]);
        assert_eq!(with_lang(Lang::En, || notes(&skipped)), ["2 keys already existed and were skipped as set (unchanged)"]);
        let mut t = KeyTally::default();
        for (k, o) in &skipped {
            t.add(k.as_bytes(), o.clone(), SHOWN_FAILURES);
        }
        let s = serde_json::to_value(t.summary(Instant::now(), Vec::new())).unwrap();
        assert!(s.get("failed").is_none() && s.get("lost").is_none() && s.get("partly").is_none(), "{s}");
    }

    fn roundtrip(r: KeyRecord) {
        let line = encode_record(&r);
        assert!(!line.contains('\n'));
        assert_eq!(decode_record(&line).unwrap(), r, "{line}");
    }

    #[test]
    fn every_type_roundtrips() {
        let bin = vec![0x89, b'P', 0xff, 0];
        roundtrip(KeyRecord {
            key: b"s".to_vec(),
            key_type: "string".into(),
            ttl_ms: 1234,
            body: Body::String("中文 emoji 😀\n\"q\"".as_bytes().to_vec()),
        });
        roundtrip(KeyRecord {
            key: bin.clone(),
            key_type: "string".into(),
            ttl_ms: -1,
            body: Body::String(bin.clone()),
        });
        roundtrip(KeyRecord {
            key: b"h".to_vec(),
            key_type: "hash".into(),
            ttl_ms: -1,
            body: Body::Hash(vec![
                (b"f".to_vec(), b"v".to_vec()),
                (bin.clone(), b"".to_vec()),
            ]),
        });
        roundtrip(KeyRecord {
            key: b"l".to_vec(),
            key_type: "list".into(),
            ttl_ms: -1,
            body: Body::List(vec![b"a".to_vec(), b"a".to_vec(), bin.clone()]),
        });
        roundtrip(KeyRecord {
            key: b"set".to_vec(),
            key_type: "set".into(),
            ttl_ms: 5,
            body: Body::Set(vec![b"x".to_vec()]),
        });
        roundtrip(KeyRecord {
            key: b"z".to_vec(),
            key_type: "zset".into(),
            ttl_ms: -1,
            body: Body::Zset(vec![
                (b"a".to_vec(), "-inf".into()),
                (b"b".to_vec(), "3.141592653589793".into()),
            ]),
        });
        roundtrip(KeyRecord {
            key: b"x".to_vec(),
            key_type: "stream".into(),
            ttl_ms: -1,
            body: Body::Stream {
                entries: vec![("1-1".into(), vec![(b"k".to_vec(), b"v".to_vec())])],
                meta: StreamMeta {
                    last_id: Some("1-1".into()),
                    entries_added: Some(4),
                    max_deleted_id: Some("1-0".into()),
                },
                groups: vec![
                    StreamGroup {
                        name: "g".into(),
                        last_delivered_id: "1-1".into(),
                        entries_read: Some(4),
                        consumers: vec!["c1".into(), "空闲".into()],
                        pending: vec![PendingEntry {
                            id: "1-1".into(),
                            consumer: "c1".into(),
                            deliveries: 3,
                            idle_ms: 1500,
                        }],
                        position_only: false,
                    },
                    StreamGroup {
                        name: "h".into(),
                        last_delivered_id: "0-0".into(),
                        ..Default::default()
                    },
                ],
            },
        });
        roundtrip(KeyRecord {
            key: b"d".to_vec(),
            key_type: "hash".into(),
            ttl_ms: 10,
            body: Body::Dump(vec![1, 2, 3, 255]),
        });
    }

    #[test]
    fn old_stream_lines_still_import() {
        // Written by 1.0 / 1.1: only name and position per group.
        let line = r#"{"key":"events","type":"stream","ttlMs":-1,"value":{"entries":[["1-0",[["k","v"]]]],"lastId":"1-0","groups":[{"name":"g","lastDeliveredId":"0-0"}]}}"#;
        let r = decode_record(line).unwrap();
        let Body::Stream { meta, groups, .. } = &r.body else {
            panic!()
        };
        assert_eq!(
            meta,
            &StreamMeta {
                last_id: Some("1-0".into()),
                entries_added: None,
                max_deleted_id: None
            }
        );
        assert_eq!(
            groups,
            &[StreamGroup {
                name: "g".into(),
                last_delivered_id: "0-0".into(),
                position_only: true,
                ..Default::default()
            }]
        );
        let mut t = StreamTally::default();
        t.add(&r);
        assert_eq!(t.position_only, 1);
        assert_eq!(t.notes().len(), 1);
        assert!(t.notes()[0].contains("1.2.0 以前"));
        // Since 1.2.0 a group without consumers is just that, not an old file.
        let line = r#"{"key":"events","type":"stream","value":{"entries":[],"lastId":"1-0","groups":[{"name":"g","lastDeliveredId":"1-0","consumers":[],"pending":[]}]}}"#;
        let mut t = StreamTally::default();
        t.add(&decode_record(line).unwrap());
        assert_eq!((t.position_only, t.no_entries_read), (0, 1));
        assert_eq!(t.notes().len(), 1);
        assert!(t.notes()[0].contains("entries-read"), "{:?}", t.notes());
        // A pending entry whose message was deleted cannot come back.
        let line = r#"{"key":"s","type":"stream","value":{"entries":[["2-0",[["k","v"]]]],"lastId":"3-0","groups":[{"name":"g","lastDeliveredId":"3-0","entriesRead":3,"consumers":["c"],"pending":[["2-0","c",1,0],["1-0","c",2,10]]}]}}"#;
        let mut t = StreamTally::default();
        t.add(&decode_record(line).unwrap());
        assert_eq!(
            t,
            StreamTally {
                pending: 2,
                pending_lost: 1,
                position_only: 0,
                no_entries_read: 0
            }
        );
        assert!(decode_record(
            r#"{"key":"s","type":"stream","value":{"groups":[{"name":"g","pending":[[1]]}]}}"#
        )
        .is_err());
    }

    #[test]
    fn readable_lines() {
        let r = KeyRecord {
            key: b"user:1".to_vec(),
            key_type: "hash".into(),
            ttl_ms: -1,
            body: Body::Hash(vec![(b"name".to_vec(), b"Alice".to_vec())]),
        };
        assert_eq!(
            encode_record(&r),
            r#"{"key":"user:1","type":"hash","ttlMs":-1,"value":[["name","Alice"]]}"#
        );
        // Hand-written files: numbers for scores and plain values are accepted.
        let z = decode_record(r#"{"key":"z","type":"zset","value":[["a",1.5]]}"#).unwrap();
        assert_eq!(z.body, Body::Zset(vec![(b"a".to_vec(), "1.5".into())]));
        assert_eq!(z.ttl_ms, -1);
    }

    #[test]
    fn bad_lines_say_why() {
        assert!(decode_record("{").unwrap_err().contains("JSON"));
        assert!(decode_record(r#"{"type":"string","value":"x"}"#)
            .unwrap_err()
            .contains("key"));
        assert!(decode_record(r#"{"key":"k","type":"zset","value":[["a","abc"]]}"#).is_err());
        assert!(decode_record(r#"{"key":"k","type":"ReJSON-RL","value":1}"#)
            .unwrap_err()
            .contains("DUMP"));
        assert!(read_header(r#"{"foo":1}"#).is_err());
        assert!(read_header(r#"{"dbClientRedisExport":99,"mode":"json"}"#)
            .unwrap_err()
            .message
            .contains("新版本"));
        assert_eq!(
            read_header(r#"{"dbClientRedisExport":1,"mode":"dump"}"#)
                .unwrap()
                .mode,
            DumpMode::Dump
        );
    }
}
