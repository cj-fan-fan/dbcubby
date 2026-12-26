//! Redis: key names are compared in full (`SCAN MATCH` with the value as an escaped glob; an
//! exact name with case is one `TYPE`); values only for a sample of keys, each read in part,
//! with the key viewer's paged reads (`GETRANGE`, `HSCAN`, `LRANGE`, `SSCAN`, `ZRANGE`,
//! `XRANGE`). Nothing else is sent: the connection is restricted to [`super::guard::redis_allowed`]
//! Redis can't cancel one command: Stop drops the connection.

#![deny(clippy::indexing_slicing, clippy::string_slice, clippy::unwrap_used, clippy::expect_used)]

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::{stopped, unsearched, Emit, Event, Hit, HitKind, Mode, Request, Sampled, SAMPLE_BYTES};
use crate::drivers::keyvalue::{KvBytes, ReadRequest, ScanRequest, ValuePage};
use crate::drivers::{AnyConnection, KeyValueConnection};
use crate::error::{DbError, DbResult};
use crate::state::AppState;

/// The two passes, as "tables" of the progress.
pub const NAMES: &str = "keyNames";
pub const VALUES: &str = "keyValues";
/// Keys whose values are looked at, and items read of each.
pub const SAMPLE_KEYS: usize = 1000;
pub const ITEMS_PER_KEY: u32 = 100;
pub const STRING_BYTES: u64 = 64 * 1024;
/// A key whose sample (its first [`ITEMS_PER_KEY`] items, by `MEMORY USAGE` and its length)
/// would be larger than this isn't read (elements can be megabytes).
pub const KEY_SAMPLE_BYTES: u64 = 1024 * 1024;
/// Items read of a key whose size the server won't tell (`MEMORY USAGE` refused).
pub const UNSIZED_ITEMS: u32 = 10;
/// Items of a collection key read per request: the key's bytes and the
/// search's are checked after each page, so huge elements among small ones (`MEMORY USAGE`
/// only samples a few, its estimate doesn't see them) are read ten at a time at most, and a key
/// stops at [`KEY_SAMPLE_BYTES`], the search at [`SAMPLE_BYTES`].
pub const PAGE_ITEMS: u32 = 10;
/// Requests per key at most (`HSCAN` / `SSCAN` may answer a page with nothing).
const MAX_PAGES: u32 = 64;
/// Key names listed at most (all are counted).
pub const MAX_KEYS_LISTED: usize = 500;
/// Each pass at most.
pub const PASS_TIMEOUT: Duration = Duration::from_secs(60);

/// `value` as a `SCAN MATCH` pattern: `* ? [ ] \` escaped; without case, each ASCII letter
/// becomes `[aA]` (the pattern matches bytes, so other letters can't be folded there: then
/// it is `*` and the names are compared here). Every name it returns is checked again here.
pub fn pattern(value: &str, mode: Mode, case_sensitive: bool) -> String {
    if !case_sensitive && value.chars().any(|c| !c.is_ascii() && c.to_lowercase().ne(c.to_uppercase())) {
        return "*".to_owned();
    }
    let mut p = String::with_capacity(value.len() * 2 + 2);
    if mode == Mode::Contains {
        p.push('*');
    }
    for c in value.chars() {
        if matches!(c, '*' | '?' | '[' | ']' | '\\') {
            p.push('\\');
            p.push(c);
        } else if !case_sensitive && c.is_ascii_alphabetic() {
            p.push('[');
            p.push(c.to_ascii_lowercase());
            p.push(c.to_ascii_uppercase());
            p.push(']');
        } else {
            p.push(c);
        }
    }
    if mode == Mode::Contains {
        p.push('*');
    }
    p
}

fn fold(b: &[u8]) -> Vec<u8> {
    match std::str::from_utf8(b) {
        Ok(s) => s.to_lowercase().into_bytes(),
        Err(_) => b.to_ascii_lowercase(),
    }
}

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    needle.is_empty() || hay.windows(needle.len()).any(|w| w == needle)
}

/// Whether bytes (a name, a value) match.
pub fn matches(item: &[u8], value: &str, mode: Mode, case_sensitive: bool) -> bool {
    let (a, b) = if case_sensitive { (item.to_vec(), value.as_bytes().to_vec()) } else { (fold(item), fold(value.as_bytes())) };
    match mode {
        Mode::Exact => a == b,
        Mode::Contains => contains(&a, &b),
    }
}

fn bytes_match(k: &KvBytes, req: &Request) -> bool {
    k.to_vec().is_ok_and(|b| matches(&b, &req.value, req.mode, req.case_sensitive))
}

fn key_text(k: &KvBytes) -> String {
    match k {
        KvBytes::Text(s) => s.clone(),
        KvBytes::Binary { hex } => format!("0x{hex}"),
    }
}

fn hit(kind: HitKind, k: KvBytes) -> Hit {
    Hit { kind, schema: None, table: key_text(&k), column: String::new(), count: 1, filter: String::new(), key: Some(k) }
}

/// Find's own connection to the server, restricted to [`super::guard::redis_allowed`] before
/// anything is sent on it: a connection of its own, nobody else's, since
/// restricting a shared one would break the key viewer.
pub async fn open(state: &AppState, conn_id: &str) -> DbResult<(AnyConnection, Arc<dyn KeyValueConnection>)> {
    let conn = state.open_dedicated(conn_id, None).await?;
    let kv = conn.key_value()?.clone();
    if !kv.redis().is_some_and(|r| r.restrict(super::guard::redis_allowed)) {
        let _ = conn.base().close().await;
        return Err(DbError::internal("find: the Redis connection couldn't be restricted"));
    }
    Ok((conn, kv))
}

/// The database searched: the one chosen (`db7` or `7`), else the connection's own (opened
/// from a connection not connected yet, the window had no list to choose from: 1.17.0 searched
/// db 0 instead of the connection's db 7 and said "0 found"). Never db 0 by default: a name
/// that isn't a number is refused.
async fn database(state: &AppState, req: &Request) -> DbResult<u32> {
    let chosen = req.database.as_deref().map(str::trim).filter(|d| !d.is_empty()).map(|d| d.trim_start_matches("db").to_owned());
    let name = match chosen {
        Some(d) => d,
        None => state.store.get(&req.conn_id).await?.database.as_deref().map(str::trim).unwrap_or_default().to_owned(),
    };
    if name.is_empty() {
        // The connection sets none: it uses db 0 itself.
        return Ok(0);
    }
    name.parse().map_err(|_| DbError::config(tr!(FIND_REDIS_NOT_A_NUMBER, db = name)))
}

pub async fn run(state: &AppState, req: &Request, cancel: &AtomicBool, emit: Emit<'_>) -> DbResult<()> {
    let db = database(state, req).await?;
    let (conn, kv) = open(state, &req.conn_id).await?;
    emit(Event::Plan { total: 2, without_columns: 0, skipped_columns: Vec::new(), skipped_more: 0 });
    let mut sampled = Sampled { items_per_key: Some(ITEMS_PER_KEY), ..Default::default() };
    for pass in [NAMES, VALUES] {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        emit(Event::Checking { schema: None, table: pass.to_owned() });
        let work = async {
            if pass == NAMES {
                names(kv.as_ref(), db, req, cancel, &mut sampled).await
            } else {
                values(kv.as_ref(), db, req, cancel, &mut sampled).await
            }
        };
        let r = tokio::select! {
            r = work => Some(r),
            _ = stopped(cancel) => None,
        };
        match r {
            None => break,
            Some(Ok(hits)) => emit(Event::Done { schema: None, table: pass.to_owned(), hits, unsearched: None }),
            Some(Err(e)) => emit(Event::Done { schema: None, table: pass.to_owned(), hits: Vec::new(), unsearched: Some(unsearched(None, pass, &e)) }),
        }
    }
    if let Ok(dbs) = kv.databases().await {
        sampled.keys_total = dbs.iter().find(|d| d.index == db).map(|d| d.keys);
    }
    emit(Event::Sampled { sampled });
    let _ = tokio::time::timeout(Duration::from_secs(2), conn.base().close()).await;
    Ok(())
}

async fn names(kv: &dyn KeyValueConnection, db: u32, req: &Request, cancel: &AtomicBool, sampled: &mut Sampled) -> DbResult<Vec<Hit>> {
    if req.mode == Mode::Exact && req.case_sensitive {
        let k = KvBytes::Text(req.value.clone());
        let info = kv.key_info(db, &k).await?;
        sampled.names_complete = Some(true);
        let there = info.key_type != "none";
        sampled.names_matched = Some(u64::from(there));
        return Ok(if there { vec![hit(HitKind::KeyName, k)] } else { Vec::new() });
    }
    let pat = pattern(&req.value, req.mode, req.case_sensitive);
    let started = Instant::now();
    let mut cursor = "0".to_owned();
    let mut hits = Vec::new();
    let mut found = 0u64;
    loop {
        let page = kv.scan(&ScanRequest { db, pattern: Some(pat.clone()), cursor: Some(cursor.clone()), count: 1000 }).await?;
        for k in page.keys {
            if bytes_match(&k.key, req) {
                found += 1;
                if hits.len() < MAX_KEYS_LISTED {
                    hits.push(hit(HitKind::KeyName, k.key));
                }
            }
        }
        cursor = page.cursor;
        if cursor == "0" {
            sampled.names_complete = Some(true);
            break;
        }
        if started.elapsed() > PASS_TIMEOUT || cancel.load(Ordering::Relaxed) {
            sampled.names_complete = Some(false);
            break;
        }
    }
    sampled.names_matched = Some(found);
    Ok(hits)
}

fn page_items(p: ValuePage) -> Vec<KvBytes> {
    match p {
        ValuePage::String { value, .. } => vec![value],
        ValuePage::Hash { entries, .. } => entries.into_iter().flat_map(|e| [e.field, e.value]).collect(),
        ValuePage::Set { members, .. } => members,
        ValuePage::Zset { members, .. } => members.into_iter().map(|m| m.member).collect(),
        ValuePage::List { items, .. } => items,
        ValuePage::Stream { entries, .. } => entries.into_iter().flat_map(|e| e.fields).flat_map(|f| [f.field, f.value]).collect(),
    }
}

/// Where the next page of a key starts.
#[derive(Default)]
struct At {
    cursor: Option<String>,
    offset: i64,
    after: Option<String>,
}

fn read_request(key_type: &str, count: u32, at: &At) -> Option<ReadRequest> {
    Some(match key_type {
        "string" => ReadRequest::String { max_bytes: Some(STRING_BYTES) },
        "hash" => ReadRequest::Hash { cursor: at.cursor.clone(), count, pattern: None },
        "set" => ReadRequest::Set { cursor: at.cursor.clone(), count, pattern: None },
        "zset" => ReadRequest::Zset { offset: at.offset, count },
        "list" => ReadRequest::List { offset: at.offset, count },
        "stream" => ReadRequest::Stream { after: at.after.clone(), count },
        _ => return None,
    })
}

/// Moves `at` past page `p` (of `asked` items): how many items it had, and whether the key has
/// more.
fn next_page(p: &ValuePage, asked: u32, at: &mut At) -> (u32, bool) {
    let n = |len: usize| u32::try_from(len).unwrap_or(u32::MAX);
    match p {
        ValuePage::String { .. } => (1, false),
        ValuePage::Hash { entries, cursor } => {
            at.cursor = Some(cursor.clone());
            (n(entries.len()), cursor != "0")
        }
        ValuePage::Set { members, cursor } => {
            at.cursor = Some(cursor.clone());
            (n(members.len()), cursor != "0")
        }
        ValuePage::Zset { members, .. } => {
            at.offset += members.len() as i64;
            (n(members.len()), n(members.len()) >= asked)
        }
        ValuePage::List { items, .. } => {
            at.offset += items.len() as i64;
            (n(items.len()), n(items.len()) >= asked)
        }
        ValuePage::Stream { entries, next } => {
            at.after = next.clone();
            (n(entries.len()), next.is_some())
        }
    }
}

/// What was read of a key's sample.
struct Sample {
    matched: bool,
    bytes: u64,
    /// Stopped at [`KEY_SAMPLE_BYTES`] with more to read.
    cut: bool,
}

/// Reads up to `count` items of `key`, [`PAGE_ITEMS`] at a time; after each page, stops at a
/// match, at [`KEY_SAMPLE_BYTES`] of this key, or when `search_bytes` and this key's reach
/// [`SAMPLE_BYTES`]. `None`: nothing could be read (gone or changed type meanwhile).
async fn read_sample(kv: &dyn KeyValueConnection, db: u32, key: &KvBytes, key_type: &str, count: u32, req: &Request, search_bytes: u64) -> Option<Sample> {
    let mut at = At::default();
    let mut s = Sample { matched: false, bytes: 0, cut: false };
    let mut read = 0u32;
    for page in 0..MAX_PAGES {
        let asked = PAGE_ITEMS.min(count.saturating_sub(read)).max(1);
        let rr = read_request(key_type, asked, &at)?;
        let p = match kv.read(db, key, &rr).await {
            Ok(p) => p,
            Err(_) if page == 0 => return None,
            Err(_) => break,
        };
        let (n, more) = next_page(&p, asked, &mut at);
        read = read.saturating_add(n);
        let items = page_items(p);
        s.bytes += items.iter().map(item_bytes).sum::<u64>();
        if items.iter().any(|it| bytes_match(it, req)) {
            s.matched = true;
            break;
        }
        if !more || read >= count {
            break;
        }
        if s.bytes >= KEY_SAMPLE_BYTES || search_bytes + s.bytes >= SAMPLE_BYTES {
            s.cut = true;
            break;
        }
    }
    Some(s)
}

fn item_bytes(k: &KvBytes) -> u64 {
    match k {
        KvBytes::Text(s) => s.len() as u64,
        KvBytes::Binary { hex } => hex.len() as u64 / 2,
    }
}

/// How many items of a collection key to read: [`ITEMS_PER_KEY`], [`UNSIZED_ITEMS`] when its
/// size isn't told, `None` when its sample would be larger than [`KEY_SAMPLE_BYTES`]. Strings are
/// read in part anyway ([`STRING_BYTES`]).
async fn items_to_read(kv: &dyn KeyValueConnection, db: u32, key: &KvBytes, key_type: &str) -> Option<u32> {
    if key_type == "string" {
        return Some(ITEMS_PER_KEY);
    }
    let Ok(info) = kv.key_info(db, key).await else { return Some(UNSIZED_ITEMS) };
    match (info.memory, info.length) {
        (Some(memory), Some(length)) if length > 0 => {
            let sample = memory as f64 / length as f64 * length.min(u64::from(ITEMS_PER_KEY)) as f64;
            (sample <= KEY_SAMPLE_BYTES as f64).then_some(ITEMS_PER_KEY)
        }
        (Some(_), Some(_)) => Some(ITEMS_PER_KEY),
        _ => Some(UNSIZED_ITEMS),
    }
}

async fn values(kv: &dyn KeyValueConnection, db: u32, req: &Request, cancel: &AtomicBool, sampled: &mut Sampled) -> DbResult<Vec<Hit>> {
    let started = Instant::now();
    let mut cursor = "0".to_owned();
    let mut looked = 0u64;
    let mut hits = Vec::new();
    let (mut bytes, mut too_big, mut cut, mut keys_cut) = (0u64, 0u64, false, 0u64);
    'scan: loop {
        let page = kv.scan(&ScanRequest { db, pattern: None, cursor: Some(cursor.clone()), count: 500 }).await?;
        for k in page.keys {
            if looked as usize >= SAMPLE_KEYS || started.elapsed() > PASS_TIMEOUT || cancel.load(Ordering::Relaxed) {
                break 'scan;
            }
            if bytes >= SAMPLE_BYTES {
                cut = true;
                break 'scan;
            }
            if read_request(&k.key_type, ITEMS_PER_KEY, &At::default()).is_none() {
                continue;
            }
            // Too large for a sample: not read, said as not fully searched.
            let Some(count) = items_to_read(kv, db, &k.key, &k.key_type).await else {
                too_big += 1;
                continue;
            };
            looked += 1;
            // A key gone or changed type meanwhile: not a failure of the search.
            let Some(s) = read_sample(kv, db, &k.key, &k.key_type, count, req, bytes).await else { continue };
            bytes += s.bytes;
            // Read in part: at this key's limit, or at the search's (then the search stops too).
            if s.cut {
                keys_cut += 1;
                cut |= bytes >= SAMPLE_BYTES;
            }
            if s.matched && hits.len() < MAX_KEYS_LISTED {
                hits.push(hit(HitKind::KeyValue, k.key));
            }
        }
        cursor = page.cursor;
        if cursor == "0" {
            break;
        }
    }
    sampled.keys_sampled = Some(looked);
    sampled.keys_too_big = (too_big > 0).then_some(too_big);
    sampled.keys_cut = (keys_cut > 0).then_some(keys_cut);
    sampled.values_cut = cut.then_some(true);
    Ok(hits)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    #[test]
    fn patterns() {
        assert_eq!(pattern("a*b?[c]\\", Mode::Exact, true), "a\\*b\\?\\[c\\]\\\\");
        assert_eq!(pattern("Ab1", Mode::Contains, false), "*[aA][bB]1*");
        assert_eq!(pattern("会话:1", Mode::Contains, false), "*会话:1*", "no case in Chinese");
        assert_eq!(pattern("Ärger", Mode::Exact, false), "*", "a folded letter outside A–Z");
        assert_eq!(pattern("😀", Mode::Exact, true), "😀");
    }

    #[test]
    fn matching() {
        assert!(matches(b"user:ABC", "abc", Mode::Contains, false));
        assert!(!matches(b"user:ABC", "abc", Mode::Contains, true));
        assert!(matches("ÄRGER".as_bytes(), "ärger", Mode::Exact, false));
        assert!(!matches(b"abc", "ab", Mode::Exact, false));
        assert!(matches(&[0xff, b'a', b'B'], "ab", Mode::Contains, false), "binary names fold A–Z");
    }
}
