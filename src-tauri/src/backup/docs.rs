//! MongoDB: backing up just the documents a save is about to change or delete, and putting
//! documents back one by one, by `_id` (1.15.0).
//!
//! A backup of some documents is a collection record with `partial` set, as rows mode is for
//! tables: whoever restores it must keep every other document. 1.14.0 does (its restore
//! carries over the documents such a backup doesn't have, also when asked to delete new
//! ones; checked with 1.14.0's own code before the release).
//!
//! Restoring here changes the documents in place instead of swapping the collection: the
//! others aren't read or written, and it works where a collection can't be renamed (sharded).

use std::collections::{HashMap, HashSet};
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use futures_util::TryStreamExt;
use mongodb::bson::{doc, Bson, Document, RawDocumentBuf};
use mongodb::options::{ReadConcern, ReadPreference, SelectionCriteria};
use mongodb::{Client, Collection};

use super::format::CollRec;
use super::model::{Content, Entry};
use super::nosql::{cancelled, coll_rec, hash_bytes, id_hash, Docs};
use super::Backups;
use crate::drivers::mongodb::{edit::shell_text, map_err};
use crate::error::{DbError, DbResult};

/// `_id`s per query, and documents held at once while writing.
const IDS: usize = 500;
/// Bytes of documents held at once while writing a backup.
const HELD: usize = 16 * 1024 * 1024;
/// One read of documents by `_id` before a save (server time): then "busy, try again".
const READ_TIME: Duration = Duration::from_secs(30);
const SIZE_TIME: Duration = Duration::from_secs(3);
/// `_id`s named in the record's condition (it is only for people to read).
const NAMED: usize = 20;

/// What a collection name stands for now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CollKind {
    Missing,
    View,
    /// Documents come back with their fields in another order than they were written.
    TimeSeries,
    /// An ordinary, capped or sharded collection.
    Collection,
}

pub async fn coll_kind(client: &Client, database: &str, name: &str) -> DbResult<CollKind> {
    // `authorizedCollections`: also answers accounts that may only use some collections.
    let r = client
        .database(database)
        .run_command(doc! { "listCollections": 1, "filter": { "name": name }, "nameOnly": true, "authorizedCollections": true })
        .await
        .map_err(map_err)?;
    let first = r.get_document("cursor").ok().and_then(|c| c.get_array("firstBatch").ok()).and_then(|a| a.first()).and_then(Bson::as_document);
    Ok(match first {
        None => CollKind::Missing,
        Some(d) if d.get_str("type").ok() == Some("view") => CollKind::View,
        Some(d) if d.get_str("type").ok() == Some("timeseries") => CollKind::TimeSeries,
        Some(_) => CollKind::Collection,
    })
}

/// The collection for reading what the next write will see: the primary, whatever the
/// connection string prefers.
fn fresh(client: &Client, database: &str, name: &str) -> Collection<RawDocumentBuf> {
    let options = mongodb::options::CollectionOptions::builder()
        .selection_criteria(SelectionCriteria::ReadPreference(ReadPreference::Primary))
        .read_concern(ReadConcern::local())
        .build();
    client.database(database).collection_with_options(name, options)
}

/// [`coll_rec`], or without options and indexes when the account may not read them (the
/// documents can still be backed up and put back; only a collection that is gone would be
/// created without them, and the preview says so).
pub(super) async fn rec_of(client: &Client, database: &str, name: &str) -> CollRec {
    match coll_rec(client, database, name).await {
        Ok(r) => r,
        Err(_) => CollRec { database: database.to_owned(), name: name.to_owned(), ..Default::default() },
    }
}

/// How many of the documents are there and how large they are; `None`: not known (an old
/// server, no right to read, too slow).
pub async fn size_of(client: &Client, database: &str, name: &str, ids: &[Bson]) -> Option<(u64, u64)> {
    let read = async {
        let (mut n, mut bytes) = (0u64, 0u64);
        for ids in ids.chunks(IDS) {
            let mut cur = fresh(client, database, name)
                .aggregate([
                    doc! { "$match": { "_id": { "$in": ids.to_vec() } } },
                    doc! { "$group": { "_id": null, "n": { "$sum": 1i64 }, "b": { "$sum": { "$toLong": { "$bsonSize": "$$ROOT" } } } } },
                ])
                .max_time(SIZE_TIME)
                .await
                .ok()?;
            if let Some(d) = cur.try_next().await.ok()? {
                n += u64::try_from(d.get_i64("n").ok()?).ok()?;
                bytes += u64::try_from(d.get_i64("b").ok()?).ok()?;
            }
        }
        Some((n, bytes))
    };
    tokio::time::timeout(SIZE_TIME, read).await.ok().flatten()
}

#[derive(Debug)]
pub enum Captured {
    /// None of the documents is there any more.
    Nothing,
    /// Larger than the limit; nothing was kept.
    TooBig,
    Saved(Box<Entry>),
}

/// Backs up the documents with these `_id`s as the server has them now, every BSON type
/// kept (raw bytes). `cap`: the limit in bytes.
#[allow(clippy::too_many_arguments)] // where, what and how much
pub async fn capture_docs(
    b: &Backups,
    ctx: &super::before::Ctx<'_>,
    client: &Client,
    database: &str,
    name: &str,
    ids: &[Bson],
    cap: Option<u64>,
    cancel: &AtomicBool,
) -> DbResult<Captured> {
    let coll = fresh(client, database, name);
    let mut rec = rec_of(client, database, name).await;
    let mut named: Vec<String> = ids.iter().take(NAMED).map(shell_text).collect();
    if ids.len() > NAMED {
        named.push("…".into());
    }
    rec.partial = Some(format!("{{ _id: {{ $in: [{}] }} }}", named.join(", ")));
    let h = super::before::head(ctx, Content::Rows);
    let mut p = b.store.begin(&ctx.cfg.id)?;
    p.w()?.head(&h)?;
    p.w()?.coll(&rec)?;
    // `_id: 5` and `_id: NumberLong(5)` are the same document: kept once.
    let mut seen: HashSet<u128> = HashSet::new();
    let (mut bytes, mut held) = (0u64, 0usize);
    let mut buf: Vec<Vec<u8>> = Vec::new();
    for ids in ids.chunks(IDS) {
        let mut cur = coll.find(doc! { "_id": { "$in": ids.to_vec() } }).max_time(READ_TIME).await.map_err(map_err)?;
        while let Some(d) = cur.try_next().await.map_err(map_err)? {
            cancelled(cancel)?;
            let d = d.into_bytes();
            if !seen.insert(hash_bytes(&d)) {
                continue;
            }
            bytes += d.len() as u64;
            if cap.is_some_and(|c| bytes > c) {
                return Ok(Captured::TooBig);
            }
            held += d.len();
            buf.push(d);
            if held >= HELD {
                p.w()?.docs(&buf)?;
                buf.clear();
                held = 0;
            }
        }
    }
    if seen.is_empty() {
        return Ok(Captured::Nothing);
    }
    p.w()?.docs(&buf)?;
    Ok(Captured::Saved(Box::new(b.store.commit(p, &h, &ctx.cfg.name)?)))
}

/// The same document, byte for byte; in a time series collection the order of its fields
/// doesn't count (the server doesn't keep it).
fn same(series: bool, a: &RawDocumentBuf, b: &RawDocumentBuf) -> bool {
    let fields = |d: &RawDocumentBuf| -> Option<Vec<(String, Vec<u8>)>> {
        let mut out = Vec::new();
        for f in d.iter() {
            let (k, v) = f.ok()?;
            let v: Bson = v.to_raw_bson().try_into().ok()?;
            out.push((k.to_string(), mongodb::bson::to_vec(&doc! { "v": v }).ok()?));
        }
        out.sort();
        Some(out)
    };
    a.as_bytes() == b.as_bytes() || series && fields(a).is_some_and(|a| fields(b) == Some(a))
}

async fn is_series(client: &Client, rec: &CollRec) -> DbResult<bool> {
    Ok(coll_kind(client, &rec.database, &rec.name).await? == CollKind::TimeSeries)
}

/// How the documents of a backup compare with the collection now: (changed, gone). The other
/// documents aren't looked at.
pub(super) async fn compare(client: &Client, rec: &CollRec, docs: &mut Docs, idx: usize) -> DbResult<(u64, u64)> {
    let coll = fresh(client, &rec.database, &rec.name);
    let series = is_series(client, rec).await?;
    let (mut changed, mut gone) = (0, 0);
    while let Some(batch) = docs.next(idx)? {
        for batch in batch.chunks(IDS) {
            let now = now_of(&coll, batch).await?;
            for d in batch {
                match id_hash(d).and_then(|k| now.get(&k)) {
                    None => gone += 1,
                    Some(n) if !same(series, n, d) => changed += 1,
                    Some(_) => {}
                }
            }
        }
    }
    Ok((changed, gone))
}

fn id_of(d: &mongodb::bson::RawDocument) -> Option<Bson> {
    d.get("_id").ok().flatten()?.to_raw_bson().try_into().ok()
}

/// The same documents as they are now, by the hash of their `_id`.
async fn now_of(coll: &Collection<RawDocumentBuf>, batch: &[RawDocumentBuf]) -> DbResult<HashMap<u128, RawDocumentBuf>> {
    let ids: Vec<Bson> = batch.iter().filter_map(|d| id_of(d)).collect();
    let mut cur = coll.find(doc! { "_id": { "$in": ids } }).await.map_err(map_err)?;
    let mut out = HashMap::new();
    while let Some(d) = cur.try_next().await.map_err(map_err)? {
        if let Some(k) = id_hash(&d) {
            out.insert(k, d);
        }
    }
    Ok(out)
}

/// What putting documents back did.
#[derive(Debug, Default, Clone, Copy)]
pub(super) struct Put {
    pub updated: u64,
    pub inserted: u64,
    pub deleted: u64,
}

impl Put {
    fn total(&self) -> u64 {
        self.updated + self.inserted + self.deleted
    }
}

fn number(d: &Document, key: &str) -> Option<u64> {
    let v = d.get(key)?;
    let n = v.as_i64().or_else(|| v.as_i32().map(i64::from)).or_else(|| v.as_f64().map(|f| f as i64))?;
    u64::try_from(n).ok()
}

/// A capped collection deletes its oldest documents when it is full: putting documents back
/// must not push others out.
async fn check_capped(client: &Client, rec: &CollRec, docs: &mut Docs, idx: usize) -> DbResult<()> {
    let Ok(s) = client.database(&rec.database).run_command(doc! { "collStats": &rec.name }).await else { return Ok(()) };
    if s.get_bool("capped") != Ok(true) {
        return Ok(());
    }
    let coll = fresh(client, &rec.database, &rec.name);
    let (mut more, mut bytes) = (0u64, 0u64);
    while let Some(batch) = docs.next(idx)? {
        for batch in batch.chunks(IDS) {
            let now = now_of(&coll, batch).await?;
            for d in batch {
                match id_hash(d).and_then(|k| now.get(&k)) {
                    None => {
                        more += 1;
                        bytes += d.as_bytes().len() as u64;
                    }
                    Some(n) => bytes += d.as_bytes().len().saturating_sub(n.as_bytes().len()) as u64,
                }
            }
        }
    }
    // `maxSize` was in other units once, and `max` is 0 or missing without a limit.
    let (size, count) = (number(&s, "size").unwrap_or(0), number(&s, "count").unwrap_or(0));
    let full = number(&s, "maxSize").is_none_or(|m| size + bytes > m) || number(&s, "max").is_some_and(|m| m > 0 && count + more > m);
    if bytes + more > 0 && full {
        return Err(DbError::query(tr!(BACKUP_DOCS_CAPPED, collection = rec.name)).with_code("BACKUP_BLOCKED"));
    }
    Ok(())
}

/// The shard key's fields (empty: not sharded, or not known): a document of a sharded
/// collection is replaced with them in the filter.
async fn shard_key(client: &Client, rec: &CollRec) -> Vec<String> {
    let id = format!("{}.{}", rec.database, rec.name);
    let found = client.database("config").collection::<Document>("collections").find_one(doc! { "_id": id }).max_time(SIZE_TIME).await;
    found.ok().flatten().and_then(|d| d.get_document("key").ok().map(|k| k.keys().cloned().collect())).unwrap_or_default()
}

/// The filter of a document as it is now.
fn filter_of(now: &RawDocumentBuf, key: &[String]) -> Option<Document> {
    let mut f = doc! { "_id": id_of(now)? };
    let whole = if key.is_empty() { None } else { now.to_document().ok() };
    for path in key.iter().filter(|k| k.as_str() != "_id") {
        let mut at = whole.as_ref().map(|d| Bson::Document(d.clone()));
        for step in path.split('.') {
            at = at.and_then(|v| v.as_document().and_then(|d| d.get(step).cloned()));
        }
        f.insert(path.clone(), at.map_or(Bson::Null, |v| doc! { "$eq": v }.into()));
    }
    Some(f)
}

fn taken(e: &DbError) -> bool {
    e.code.as_deref().is_some_and(|c| c == "11000" || c.starts_with("11000 "))
}

/// `E11000 …` in words: whose value is in the way. The server's own text stays in the details.
fn say_taken(e: DbError) -> DbError {
    let index = e.message.split_once(" index: ").and_then(|(_, r)| r.split_whitespace().next()).unwrap_or("?").to_owned();
    let mut x = DbError::query(if index == "_id_" { trs!(BACKUP_DOCS_ID_TAKEN).to_owned() } else { tr!(BACKUP_DOCS_VALUE_TAKEN, index = index) });
    (x.code, x.detail) = (e.code, Some(e.message));
    x
}

/// Puts the documents of collection `idx` back where they differ, and (with `delete_new`)
/// deletes the ones the backup doesn't have. Not one transaction: when it fails half way the
/// error says how many were done; the backup made just before the restore has the rest.
#[allow(clippy::too_many_arguments)]
pub(super) async fn put_back(
    b: &Backups,
    entry: &Entry,
    client: &Client,
    rec: &CollRec,
    docs: &mut Docs,
    idx: usize,
    delete_new: bool,
    cancel: &AtomicBool,
) -> DbResult<Put> {
    check_capped(client, rec, &mut Docs::open(b, entry)?, idx).await?;
    cancelled(cancel)?;
    let coll = fresh(client, &rec.database, &rec.name);
    let key = shard_key(client, rec).await;
    let series = is_series(client, rec).await?;
    let mut put = Put::default();
    let r = async {
        if delete_new {
            put.deleted = delete_others(&coll, &mut Docs::open(b, entry)?, idx).await?;
        }
        // A unique value another of these documents still holds: once more after the others.
        let mut later: Vec<RawDocumentBuf> = Vec::new();
        while let Some(batch) = docs.next(idx)? {
            for batch in batch.chunks(IDS) {
                put_batch(&coll, &key, series, batch, &mut put, &mut later).await?;
            }
        }
        while !later.is_empty() {
            let again = std::mem::take(&mut later);
            let mut last = None;
            for batch in again.chunks(IDS) {
                last = put_batch(&coll, &key, series, batch, &mut put, &mut later).await?.or(last);
            }
            if later.len() == again.len() {
                return Err(last.map_or_else(|| DbError::internal("documents left over"), say_taken));
            }
        }
        let (changed, gone) = compare(client, rec, &mut Docs::open(b, entry)?, idx).await?;
        if changed + gone > 0 {
            return Err(DbError::query(tr!(BACKUP_DOCS_DIFFER, count = (changed + gone).to_string())));
        }
        Ok(())
    }
    .await;
    match r {
        Ok(()) => Ok(put),
        Err(e) if put.total() == 0 => Err(e),
        Err(e) => {
            let mut x = DbError::query(tr!(BACKUP_DOCS_PARTLY, collection = rec.name, count = put.total().to_string(), message = e.message));
            (x.code, x.detail) = (e.code, e.detail);
            Err(x)
        }
    }
}

/// One batch; documents refused for a unique value go to `later` (the last such error is
/// returned).
async fn put_batch(
    coll: &Collection<RawDocumentBuf>,
    key: &[String],
    series: bool,
    batch: &[RawDocumentBuf],
    put: &mut Put,
    later: &mut Vec<RawDocumentBuf>,
) -> DbResult<Option<DbError>> {
    let now = now_of(coll, batch).await?;
    let mut last = None;
    for d in batch {
        let r = match id_hash(d).and_then(|k| now.get(&k)) {
            Some(n) if same(series, n, d) => continue,
            Some(n) => {
                let Some(f) = filter_of(n, key) else { continue };
                match coll.replace_one(f, d.clone()).await.map_err(map_err) {
                    Ok(r) if r.matched_count > 0 => {
                        put.updated += 1;
                        continue;
                    }
                    // Deleted since it was read just now.
                    Ok(_) => coll.insert_one(d.clone()).await.map_err(map_err),
                    Err(e) => Err(e),
                }
            }
            None => coll.insert_one(d.clone()).await.map_err(map_err),
        };
        match r {
            Ok(_) => put.inserted += 1,
            Err(e) if taken(&e) => {
                later.push(d.clone());
                last = Some(e);
            }
            Err(e) => return Err(e),
        }
    }
    Ok(last)
}

async fn delete_others(coll: &Collection<RawDocumentBuf>, docs: &mut Docs, idx: usize) -> DbResult<u64> {
    let mut ids: HashSet<u128> = HashSet::new();
    while let Some(batch) = docs.next(idx)? {
        ids.extend(batch.iter().filter_map(|d| id_hash(d)));
    }
    let mut cur = coll.find(doc! {}).projection(doc! { "_id": 1 }).await.map_err(map_err)?;
    let mut others: Vec<Bson> = Vec::new();
    while let Some(d) = cur.try_next().await.map_err(map_err)? {
        if id_hash(&d).is_some_and(|k| !ids.contains(&k)) {
            others.extend(id_of(&d));
        }
    }
    let mut n = 0;
    for ids in others.chunks(IDS) {
        n += coll.delete_many(doc! { "_id": { "$in": ids.to_vec() } }).await.map_err(map_err)?.deleted_count;
    }
    Ok(n)
}
