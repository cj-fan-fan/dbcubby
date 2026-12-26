//! Wire types of key-value connections (Redis). Shared by the driver trait
//! ([`KeyValueConnection`](super::KeyValueConnection)), the Tauri commands and the UI
//! (`src/lib/types.ts`).

use serde::{Deserialize, Serialize};

use crate::error::{DbError, DbResult};
use crate::value::hex_prefix;

/// A key, field or value: text when it is valid UTF-8, otherwise hex. Used both ways, so
/// binary keys can be opened, edited and deleted exactly.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(untagged)]
pub enum KvBytes {
    Text(String),
    Binary { hex: String },
}

impl KvBytes {
    pub fn from_vec(bytes: Vec<u8>) -> Self {
        match String::from_utf8(bytes) {
            Ok(s) => KvBytes::Text(s),
            Err(e) => {
                let bytes = e.into_bytes();
                KvBytes::Binary {
                    hex: hex_prefix(&bytes, bytes.len()),
                }
            }
        }
    }

    pub fn text(s: impl Into<String>) -> Self {
        KvBytes::Text(s.into())
    }

    pub fn to_vec(&self) -> DbResult<Vec<u8>> {
        match self {
            KvBytes::Text(s) => Ok(s.as_bytes().to_vec()),
            KvBytes::Binary { hex } => decode_hex(hex),
        }
    }
}

fn decode_hex(hex: &str) -> DbResult<Vec<u8>> {
    let hex = hex.trim();
    if !hex.len().is_multiple_of(2) {
        return Err(DbError::config(trs!(DRIVERS_HEX_VALUE_MUST_HAVE_EVEN)));
    }
    (0..hex.len())
        .step_by(2)
        .map(|i| {
            u8::from_str_radix(&hex[i..i + 2], 16)
                .map_err(|_| DbError::config(tr!(DRIVERS_NOT_VALID_HEX_PAIR, pair = &hex[i..i + 2])))
        })
        .collect()
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct KvDatabase {
    pub index: u32,
    pub keys: u64,
    pub expires: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScanRequest {
    pub db: u32,
    /// `SCAN MATCH` pattern; empty = all keys.
    #[serde(default)]
    pub pattern: Option<String>,
    /// "0" starts a new scan.
    #[serde(default)]
    pub cursor: Option<String>,
    /// Keys wanted in this page (the server may return a few more).
    pub count: u32,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ScannedKey {
    pub key: KvBytes,
    /// `TYPE` of the key ("string", "hash", …; "none" if it expired meanwhile).
    pub key_type: String,
    /// Cluster: hash slot (0–16383).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub slot: Option<u16>,
    /// Cluster: `host:port` of the master that holds it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub node: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct KeyPage {
    pub keys: Vec<ScannedKey>,
    /// "0" when the scan is complete.
    pub cursor: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct KeyInfo {
    pub key: KvBytes,
    /// "none" when the key does not exist.
    pub key_type: String,
    /// Seconds; -1 = no expiry, -2 = missing.
    pub ttl: i64,
    /// `MEMORY USAGE` in bytes (`None` when the command is not allowed).
    pub memory: Option<u64>,
    /// `OBJECT ENCODING`.
    pub encoding: Option<String>,
    /// `STRLEN` / `HLEN` / `LLEN` / `SCARD` / `ZCARD` / `XLEN`.
    pub length: Option<u64>,
    /// Cluster: hash slot and the master that holds it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub slot: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub node: Option<String>,
}

/// What to read of a key. Every variant reads one page.
#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum ReadRequest {
    #[serde(rename_all = "camelCase")]
    String {
        #[serde(default)]
        max_bytes: Option<u64>,
    },
    #[serde(rename_all = "camelCase")]
    Hash {
        #[serde(default)]
        cursor: Option<String>,
        count: u32,
        #[serde(default)]
        pattern: Option<String>,
    },
    #[serde(rename_all = "camelCase")]
    Set {
        #[serde(default)]
        cursor: Option<String>,
        count: u32,
        #[serde(default)]
        pattern: Option<String>,
    },
    #[serde(rename_all = "camelCase")]
    Zset { offset: i64, count: u32 },
    #[serde(rename_all = "camelCase")]
    List { offset: i64, count: u32 },
    /// `start`: "-" for the beginning, otherwise the last id already shown (exclusive).
    #[serde(rename_all = "camelCase")]
    Stream {
        #[serde(default)]
        after: Option<String>,
        count: u32,
    },
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FieldValue {
    pub field: KvBytes,
    pub value: KvBytes,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ScoredMember {
    pub member: KvBytes,
    /// As the server formats it (keeps full precision, `inf`).
    pub score: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StreamEntry {
    pub id: String,
    pub fields: Vec<FieldValue>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum ValuePage {
    #[serde(rename_all = "camelCase")]
    String {
        value: KvBytes,
        /// Full length in bytes.
        total: u64,
        truncated: bool,
    },
    #[serde(rename_all = "camelCase")]
    Hash {
        entries: Vec<FieldValue>,
        cursor: String,
    },
    #[serde(rename_all = "camelCase")]
    Set {
        members: Vec<KvBytes>,
        cursor: String,
    },
    #[serde(rename_all = "camelCase")]
    Zset {
        members: Vec<ScoredMember>,
        offset: i64,
    },
    #[serde(rename_all = "camelCase")]
    List { items: Vec<KvBytes>, offset: i64 },
    #[serde(rename_all = "camelCase")]
    Stream {
        entries: Vec<StreamEntry>,
        /// Id to continue after; `None` when there is nothing more.
        next: Option<String>,
    },
}

/// Initial content of a new key.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum NewValue {
    String { value: KvBytes },
    Hash { field: KvBytes, value: KvBytes },
    List { value: KvBytes },
    Set { member: KvBytes },
    Zset { member: KvBytes, score: String },
    Stream { field: KvBytes, value: KvBytes },
}

/// Edits from the key viewer. Each is one command or one `MULTI` block.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(tag = "op", rename_all = "camelCase")]
pub enum WriteOp {
    /// `SET` (with `KEEPTTL` when `keep_ttl`).
    #[serde(rename_all = "camelCase")]
    SetString {
        key: KvBytes,
        value: KvBytes,
        keep_ttl: bool,
    },
    /// `EXPIRE`, or `PERSIST` when `seconds` is `None`.
    #[serde(rename_all = "camelCase")]
    Expire { key: KvBytes, seconds: Option<i64> },
    /// `RENAMENX`: never overwrites an existing key.
    #[serde(rename_all = "camelCase")]
    Rename { key: KvBytes, new_key: KvBytes },
    /// `UNLINK` (frees memory in the background).
    #[serde(rename_all = "camelCase")]
    Delete { keys: Vec<KvBytes> },
    /// `HSET`; with `old_field` (a renamed field) `HDEL old` + `HSET` in one `MULTI`.
    #[serde(rename_all = "camelCase")]
    HashSet {
        key: KvBytes,
        field: KvBytes,
        value: KvBytes,
        #[serde(default)]
        old_field: Option<KvBytes>,
    },
    #[serde(rename_all = "camelCase")]
    HashDelete { key: KvBytes, fields: Vec<KvBytes> },
    #[serde(rename_all = "camelCase")]
    ListSet {
        key: KvBytes,
        index: i64,
        value: KvBytes,
    },
    /// `LPUSH` (`head`) or `RPUSH`.
    #[serde(rename_all = "camelCase")]
    ListPush {
        key: KvBytes,
        values: Vec<KvBytes>,
        head: bool,
    },
    /// Removes the element at `index`: `LSET` to a unique marker, then `LREM` it.
    #[serde(rename_all = "camelCase")]
    ListRemoveAt { key: KvBytes, index: i64 },
    /// `SADD`; with `old_member` (an edited member) `SREM old` + `SADD` in one `MULTI`.
    #[serde(rename_all = "camelCase")]
    SetAdd {
        key: KvBytes,
        member: KvBytes,
        #[serde(default)]
        old_member: Option<KvBytes>,
    },
    #[serde(rename_all = "camelCase")]
    SetRemove { key: KvBytes, members: Vec<KvBytes> },
    /// `ZADD`; with `old_member` `ZREM old` + `ZADD` in one `MULTI`.
    #[serde(rename_all = "camelCase")]
    ZsetAdd {
        key: KvBytes,
        member: KvBytes,
        score: String,
        #[serde(default)]
        old_member: Option<KvBytes>,
    },
    #[serde(rename_all = "camelCase")]
    ZsetRemove { key: KvBytes, members: Vec<KvBytes> },
    #[serde(rename_all = "camelCase")]
    StreamDelete { key: KvBytes, ids: Vec<String> },
    /// Creates a key; fails when it exists. `ttl` in seconds.
    #[serde(rename_all = "camelCase")]
    Create {
        key: KvBytes,
        value: NewValue,
        #[serde(default)]
        ttl: Option<i64>,
    },
}

/// A reply, typed like RESP so the console can show it like `redis-cli`.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "t", rename_all = "lowercase")]
pub enum Resp {
    Nil,
    /// Integers are strings on the wire (64-bit).
    Int {
        v: String,
    },
    /// Bulk string.
    Str {
        v: KvBytes,
    },
    /// Simple string (`OK`, `PONG`).
    Status {
        v: String,
    },
    Error {
        v: String,
    },
    Double {
        v: String,
    },
    Bool {
        v: bool,
    },
    Array {
        items: Vec<Resp>,
        /// Values left out because the reply was too long to show.
        omitted: usize,
    },
    Map {
        entries: Vec<(Resp, Resp)>,
        omitted: usize,
    },
    Set {
        items: Vec<Resp>,
        omitted: usize,
    },
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CommandReply {
    pub reply: Resp,
    /// Database selected after the command (`SELECT` changes it).
    pub db: u32,
    pub elapsed_ms: f64,
    /// Cluster: where it ran (`host:port`, "全部主节点" for fan-out commands).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub node: Option<String>,
    /// Where a line of the console ran.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub place: Option<crate::place::Place>,
}

/// What a console line would do, so the UI can ask first.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CommandCheck {
    /// Upper-case command name, with the subcommand for container commands (`CONFIG SET`).
    pub name: String,
    /// The server marks it as writing (or it is unknown, which counts as writing).
    pub write: bool,
    /// Destructive or blocking for the whole server (FLUSHDB, DEL of several keys, KEYS,
    /// CONFIG SET…): asked on production connections (or everywhere, by setting).
    pub dangerous: bool,
    /// Why, for the confirmation.
    pub reason: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bytes_roundtrip() {
        assert_eq!(
            KvBytes::from_vec(b"user:1".to_vec()),
            KvBytes::text("user:1")
        );
        let bin = KvBytes::from_vec(vec![0x89, b'P', b'N', b'G', 0xff]);
        assert_eq!(
            bin,
            KvBytes::Binary {
                hex: "89504e47ff".into()
            }
        );
        assert_eq!(bin.to_vec().unwrap(), vec![0x89, b'P', b'N', b'G', 0xff]);
        assert_eq!(
            serde_json::to_string(&bin).unwrap(),
            r#"{"hex":"89504e47ff"}"#
        );
        let back: KvBytes = serde_json::from_str(r#"{"hex":"00ff"}"#).unwrap();
        assert_eq!(back.to_vec().unwrap(), vec![0, 0xff]);
        let text: KvBytes = serde_json::from_str(r#""a:b""#).unwrap();
        assert_eq!(text, KvBytes::text("a:b"));
        assert!(decode_hex("abc").is_err());
    }
}
