//! MongoDB: only `listCollections`, `find` and a count (`aggregate` of `$match`, `$limit`,
//! `$group`, what `countDocuments` sends), each with `maxTimeMS` and a comment, so Stop can
//! `killOp` what is still running. No `$where`, `$function`. Every command is built here as a
//! document and checked by [`super::guard::mongo_allowed`] before it is run.
//!
//! Fields aren't known in advance: the oldest and newest documents of each collection (by
//! `_id`) give the field paths, nested ones and those inside arrays included. Only those are
//! searched, and the window says so.

#![deny(clippy::indexing_slicing, clippy::string_slice, clippy::unwrap_used, clippy::expect_used)]

use std::collections::BTreeMap;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use futures_util::TryStreamExt;
use mongodb::bson::{doc, spec::BinarySubtype, Binary, Bson, Document};

use super::guard::{mongo_cursor, mongo_kill};
use super::{stopped, table_wanted, timed_out, unsearched, Emit, Event, Hit, HitKind, Kind, Mode, Request, Sampled, Shape, COUNT_CAP, SAMPLE_BYTES, TABLE_TIMEOUT};
use crate::error::{DbError, DbResult};
use crate::state::AppState;

/// Documents read from each end of a collection.
pub const SAMPLE_EACH_END: i64 = 100;
/// Bytes of one collection's sample at most (documents can be megabytes); its fields are
/// then those of the documents read so far. The search's whole sample is [`SAMPLE_BYTES`].
pub const COLLECTION_SAMPLE_BYTES: u64 = 8 * 1024 * 1024;
/// Nesting followed at most, and paths kept per collection.
pub const MAX_DEPTH: usize = 8;
pub const MAX_PATHS: usize = 300;

/// The value types seen at a path.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Seen {
    pub string: bool,
    pub number: bool,
    pub object_id: bool,
    pub uuid: bool,
}

fn note(v: &Bson, s: &mut Seen) {
    match v {
        Bson::String(_) => s.string = true,
        Bson::Int32(_) | Bson::Int64(_) | Bson::Double(_) | Bson::Decimal128(_) => s.number = true,
        Bson::ObjectId(_) => s.object_id = true,
        Bson::Binary(b) if b.subtype == BinarySubtype::Uuid => s.uuid = true,
        _ => {}
    }
}

/// Field paths of `d` with the types seen; `left_out` counts names that can't be a path (a
/// `$` at the start would be read as an operator, a dot as nesting) and what is too deep.
pub fn paths(d: &Document, prefix: &str, depth: usize, out: &mut BTreeMap<String, Seen>, left_out: &mut u64) {
    for (k, v) in d {
        if k.is_empty() || k.starts_with('$') || k.contains('.') {
            *left_out += 1;
            continue;
        }
        let path = if prefix.is_empty() { k.clone() } else { format!("{prefix}.{k}") };
        walk(&path, v, depth, out, left_out);
    }
}

fn walk(path: &str, v: &Bson, depth: usize, out: &mut BTreeMap<String, Seen>, left_out: &mut u64) {
    match v {
        Bson::Document(sub) => {
            if depth + 1 >= MAX_DEPTH {
                *left_out += 1;
            } else {
                paths(sub, path, depth + 1, out, left_out);
            }
        }
        Bson::Array(items) => {
            // `{path: value}` matches an element of an array; documents inside it give
            // `path.field`.
            for it in items {
                match it {
                    Bson::Document(sub) if depth + 1 < MAX_DEPTH => paths(sub, path, depth + 1, out, left_out),
                    Bson::Document(_) => *left_out += 1,
                    Bson::Array(_) => {}
                    other => keep(path, other, out, left_out),
                }
            }
        }
        other => keep(path, other, out, left_out),
    }
}

fn keep(path: &str, v: &Bson, out: &mut BTreeMap<String, Seen>, left_out: &mut u64) {
    if !out.contains_key(path) && out.len() >= MAX_PATHS {
        *left_out += 1;
        return;
    }
    note(v, out.entry(path.to_owned()).or_default());
}

/// Regex special characters escaped (PCRE).
pub fn regex_escape(v: &str) -> String {
    let mut out = String::with_capacity(v.len() + 8);
    for c in v.chars() {
        if "\\^$.|?*+()[]{}/-".contains(c) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

fn uuid_binary(u: &str) -> Option<Bson> {
    let hex: String = u.chars().filter(|c| *c != '-').collect();
    let bytes: Option<Vec<u8>> = (0..hex.len()).step_by(2).map(|i| hex.get(i..i + 2).and_then(|p| u8::from_str_radix(p, 16).ok())).collect();
    bytes.filter(|b| b.len() == 16).map(|bytes| Bson::Binary(Binary { subtype: BinarySubtype::Uuid, bytes }))
}

/// The filter for one path, or `None` when nothing seen there can hold the value.
pub fn path_filter(path: &str, seen: Seen, req: &Request, shape: &Shape) -> Option<Document> {
    let exact = req.mode == Mode::Exact;
    let mut alts: Vec<Document> = Vec::new();
    if seen.string && req.kinds.contains(&Kind::Text) {
        let esc = regex_escape(&req.value);
        alts.push(match (exact, req.case_sensitive) {
            (true, true) => doc! { path: req.value.clone() },
            (true, false) => doc! { path: { "$regex": format!("^{esc}$"), "$options": "i" } },
            (false, true) => doc! { path: { "$regex": esc } },
            (false, false) => doc! { path: { "$regex": esc, "$options": "i" } },
        });
    }
    if exact && seen.number && req.kinds.contains(&Kind::Number) {
        // MongoDB compares numbers across int, long, double and decimal.
        if let Some(i) = shape.int {
            alts.push(doc! { path: i });
        } else if let Some(f) = shape.decimal.as_deref().and_then(|d| d.parse::<f64>().ok()) {
            alts.push(doc! { path: f });
        }
    }
    if exact && req.kinds.contains(&Kind::Id) {
        if seen.object_id {
            if let Some(id) = shape.object_id.as_deref().and_then(|h| mongodb::bson::oid::ObjectId::parse_str(h).ok()) {
                alts.push(doc! { path: id });
            }
        }
        if seen.uuid {
            if let Some(b) = shape.uuid.as_deref().and_then(uuid_binary) {
                alts.push(doc! { path: b });
            }
        }
    }
    match alts.len() {
        0 => None,
        1 => alts.pop(),
        _ => Some(doc! { "$or": alts }),
    }
}

/// A filter as the collection page's filter box reads it (relaxed extended JSON).
pub fn filter_text(d: &Document) -> String {
    Bson::Document(d.clone()).into_relaxed_extjson().to_string()
}

pub async fn run(state: &AppState, req: &Request, cancel: &AtomicBool, emit: Emit<'_>) -> DbResult<()> {
    let cfg = state.store.get(&req.conn_id).await?;
    let database = req
        .database
        .clone()
        .filter(|d| !d.is_empty())
        .or_else(|| cfg.database.clone().filter(|d| !d.is_empty()))
        .ok_or_else(|| DbError::config(trs!(FIND_NO_DATABASE)))?;
    let conn = state.open_dedicated(&req.conn_id, Some(&database)).await?;
    let client = conn.document()?.mongo_client().ok_or_else(|| DbError::internal("no MongoDB client"))?;
    let tag = format!("dbcubby-find-{}", uuid::Uuid::new_v4());
    let r = search(&client, &database, &tag, req, cancel, emit).await;
    if cancel.load(std::sync::atomic::Ordering::Relaxed) {
        mongo_kill(&client, &tag).await;
    }
    let _ = tokio::time::timeout(Duration::from_secs(2), conn.base().close()).await;
    r
}

/// The collections to search: not views, not `system.*`, in name order.
async fn collections(client: &mongodb::Client, database: &str) -> DbResult<Vec<String>> {
    let cmd = doc! { "listCollections": 1, "nameOnly": true, "authorizedCollections": true };
    let mut list = mongo_cursor(client, database, cmd, None, None).await?;
    let mut names = Vec::new();
    while let Some(c) = list.try_next().await.map_err(crate::drivers::mongodb::map_err)? {
        let name = c.get_str("name").unwrap_or_default();
        let view = c.get_str("type").is_ok_and(|t| t == "view");
        if !view && !name.is_empty() && !name.starts_with("system.") {
            names.push(name.to_owned());
        }
    }
    names.sort();
    Ok(names)
}

fn max_time_ms() -> i64 {
    TABLE_TIMEOUT.as_millis() as i64
}

async fn search(
    client: &mongodb::Client,
    database: &str,
    tag: &str,
    req: &Request,
    cancel: &AtomicBool,
    emit: Emit<'_>,
) -> DbResult<()> {
    let only = super::patterns(&req.only);
    let skip = super::patterns(&req.skip);
    let names: Vec<String> = collections(client, database).await?.into_iter().filter(|n| table_wanted(&only, &skip, None, n)).collect();
    emit(Event::Plan { total: names.len(), without_columns: 0, skipped_columns: Vec::new(), skipped_more: 0 });
    let shape = Shape::of(&req.value);
    let mut left_out_all = 0u64;
    // Bytes of documents read to sample, the whole search.
    let mut read = 0u64;
    let mut cut = false;
    for name in names {
        if cancel.load(std::sync::atomic::Ordering::Relaxed) {
            break;
        }
        if read >= SAMPLE_BYTES {
            cut = true;
            break;
        }
        emit(Event::Checking { schema: None, table: name.clone() });
        let work = collection(client, database, &name, tag, req, &shape, &mut read, &mut cut);
        tokio::pin!(work);
        let r = tokio::select! {
            r = &mut work => Some(r),
            _ = tokio::time::sleep(TABLE_TIMEOUT + Duration::from_secs(3)) => {
                mongo_kill(client, tag).await;
                Some(Err(timed_out()))
            }
            _ = stopped(cancel) => None,
        };
        match r {
            None => break,
            Some(Ok((hits, left_out))) => {
                left_out_all += left_out;
                emit(Event::Done { schema: None, table: name.clone(), hits, unsearched: None });
            }
            Some(Err(e)) => emit(Event::Done { schema: None, table: name.clone(), hits: Vec::new(), unsearched: Some(unsearched(None, &name, &e)) }),
        }
    }
    emit(Event::Sampled { sampled: Sampled { docs_per_collection: Some((SAMPLE_EACH_END * 2) as u32), paths_left_out: Some(left_out_all), values_cut: cut.then_some(true), ..Default::default() } });
    Ok(())
}

/// `read`: bytes of documents read to sample so far in the search; `cut`: set when a sample
/// stopped at [`COLLECTION_SAMPLE_BYTES`] or [`SAMPLE_BYTES`].
#[allow(clippy::too_many_arguments)]
async fn collection(client: &mongodb::Client, database: &str, name: &str, tag: &str, req: &Request, shape: &Shape, read: &mut u64, cut: &mut bool) -> DbResult<(Vec<Hit>, u64)> {
    let mut seen: BTreeMap<String, Seen> = BTreeMap::new();
    let mut left_out = 0u64;
    // One document at a time (not the whole sample in memory), as raw bytes: their
    // size is counted before anything else is made of them.
    let mut here = 0u64;
    'sample: for dir in [1, -1] {
        // Batches as the server makes them (16 MiB at most): small documents still come in one
        // round trip.
        let cmd = doc! { "find": name, "filter": {}, "sort": { "_id": dir }, "limit": SAMPLE_EACH_END, "maxTimeMS": max_time_ms(), "comment": tag };
        let mut docs = mongo_cursor(client, database, cmd, Some(tag), Some(TABLE_TIMEOUT)).await?;
        while let Some(d) = docs.try_next().await.map_err(crate::drivers::mongodb::map_err)? {
            let size = d.as_bytes().len() as u64;
            here += size;
            *read += size;
            if let Ok(d) = d.to_document() {
                paths(&d, "", 0, &mut seen, &mut left_out);
            }
            if here >= COLLECTION_SAMPLE_BYTES || *read >= SAMPLE_BYTES {
                *cut = true;
                break 'sample;
            }
        }
    }
    let filters: Vec<(String, Document)> = seen.into_iter().filter_map(|(p, s)| path_filter(&p, s, req, shape).map(|f| (p, f))).collect();
    if filters.is_empty() {
        return Ok((Vec::new(), left_out));
    }
    let any = doc! { "$or": filters.iter().map(|(_, f)| f.clone()).collect::<Vec<_>>() };
    let cmd = doc! { "find": name, "filter": any, "projection": { "_id": 1 }, "limit": 1i64, "singleBatch": true, "maxTimeMS": max_time_ms(), "comment": tag };
    let first = mongo_cursor(client, database, cmd, Some(tag), Some(TABLE_TIMEOUT)).await?.try_next().await.map_err(crate::drivers::mongodb::map_err)?;
    if first.is_none() {
        return Ok((Vec::new(), left_out));
    }
    let mut hits = Vec::new();
    for (path, f) in filters {
        let n = count(client, database, name, &f, tag).await?;
        if n > 0 {
            hits.push(Hit { kind: HitKind::Field, schema: None, table: name.to_owned(), column: path, count: n, filter: filter_text(&f), key: None });
        }
    }
    Ok((hits, left_out))
}

/// Documents matching `filter`, up to [`COUNT_CAP`] + 1: what `countDocuments` with a limit
/// sends.
async fn count(client: &mongodb::Client, database: &str, name: &str, filter: &Document, tag: &str) -> DbResult<u64> {
    let cmd = doc! {
        "aggregate": name,
        "pipeline": [
            { "$match": filter.clone() },
            { "$limit": (COUNT_CAP + 1) as i64 },
            { "$group": { "_id": 1, "n": { "$sum": 1 } } },
        ],
        "cursor": {},
        "maxTimeMS": max_time_ms(),
        "comment": tag,
    };
    let mut c = mongo_cursor(client, database, cmd, Some(tag), Some(TABLE_TIMEOUT)).await?;
    let Some(d) = c.try_next().await.map_err(crate::drivers::mongodb::map_err)? else {
        return Ok(0);
    };
    let n = match d.get("n") {
        Ok(Some(mongodb::bson::RawBsonRef::Int32(n))) => n as i64,
        Ok(Some(mongodb::bson::RawBsonRef::Int64(n))) => n,
        Ok(Some(mongodb::bson::RawBsonRef::Double(n))) => n as i64,
        _ => 0,
    };
    Ok(n.max(0) as u64)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    fn req(value: &str, mode: Mode, cs: bool) -> Request {
        Request {
            conn_id: String::new(),
            database: None,
            schema: None,
            value: value.into(),
            mode,
            case_sensitive: cs,
            only: String::new(),
            skip: String::new(),
            kinds: vec![Kind::Text, Kind::Number, Kind::Date, Kind::Id, Kind::Json],
        }
    }

    #[test]
    fn paths_nested_and_in_arrays() {
        let d = doc! {
            "_id": mongodb::bson::oid::ObjectId::new(),
            "name": "a",
            "addr": { "city": "北京", "geo": { "lat": 1.5 } },
            "tags": ["x", "y"],
            "items": [{ "sku": "S1", "qty": 2 }],
            "$weird": 1,
            "a.b": 2,
        };
        let mut out = BTreeMap::new();
        let mut left = 0;
        paths(&d, "", 0, &mut out, &mut left);
        let keys: Vec<&str> = out.keys().map(String::as_str).collect();
        assert_eq!(keys, vec!["_id", "addr.city", "addr.geo.lat", "items.qty", "items.sku", "name", "tags"]);
        assert!(out["_id"].object_id);
        assert!(out["tags"].string);
        assert!(out["items.qty"].number);
        assert_eq!(left, 2, "$weird and a.b");
    }

    #[test]
    fn depth_and_count_limits() {
        let mut d = doc! { "leaf": "x" };
        for _ in 0..12 {
            d = doc! { "n": d };
        }
        let mut out = BTreeMap::new();
        let mut left = 0;
        paths(&d, "", 0, &mut out, &mut left);
        assert!(out.is_empty());
        assert_eq!(left, 1);
        let mut wide = Document::new();
        for i in 0..400 {
            wide.insert(format!("f{i}"), "v");
        }
        let mut out = BTreeMap::new();
        let mut left = 0;
        paths(&wide, "", 0, &mut out, &mut left);
        assert_eq!(out.len(), MAX_PATHS);
        assert_eq!(left, 100);
    }

    #[test]
    fn filters() {
        let s = Seen { string: true, number: true, ..Default::default() };
        let r = req("42", Mode::Exact, true);
        let f = path_filter("a.b", s, &r, &Shape::of("42")).unwrap();
        assert_eq!(filter_text(&f), r#"{"$or":[{"a.b":"42"},{"a.b":42}]}"#);
        let r = req("a.b(c)*", Mode::Contains, false);
        let f = path_filter("x", s, &r, &Shape::of("a.b(c)*")).unwrap();
        assert_eq!(filter_text(&f), r#"{"x":{"$regex":"a\\.b\\(c\\)\\*","$options":"i"}}"#);
        // Contains: strings only.
        assert!(path_filter("n", Seen { number: true, ..Default::default() }, &r, &Shape::of("1")).is_none());
        let r = req("507f1f77bcf86cd799439011", Mode::Exact, false);
        let f = path_filter("_id", Seen { object_id: true, ..Default::default() }, &r, &Shape::of("507f1f77bcf86cd799439011")).unwrap();
        assert_eq!(filter_text(&f), r#"{"_id":{"$oid":"507f1f77bcf86cd799439011"}}"#);
        // The filter box reads it back.
        assert!(crate::drivers::mongodb::shell::parse_document(&filter_text(&f), "filter").is_ok());
    }
}
