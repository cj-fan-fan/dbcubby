//! MongoDB and Redis: backing up collections / keys and restoring them.
//!
//! MongoDB: a collection is backed up with its options (validator, collation, capped…),
//! indexes and documents (raw BSON, so ObjectId, Decimal128, dates, binary and nesting come
//! back exactly). Restore builds the collection under a temporary name, carries over
//! documents added since the backup (unless asked not to), and swaps it in with
//! `renameCollection … dropTarget: true`. Reads are per collection (point in time per
//! collection, not across collections). A backup of some documents (a save in the grid) is put
//! back document by document instead: see [`super::docs`].
//!
//! Redis: keys are backed up as `transfer::redis` JSON-mode records (type, value, remaining
//! TTL; module types as DUMP payloads) and restored with the same code as the key import,
//! replacing what is there. Keys whose TTL ran out since the backup are not restored unless
//! asked; keys added since stay unless asked to delete them. Not atomic (documented).

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures_util::TryStreamExt;
use mongodb::bson::{doc, Bson, Document, RawDocumentBuf};
use mongodb::Client;
use sha2::{Digest, Sha256};

use super::format::{CollRec, KeysRec, Rec};
use super::model::{Content, Entry, Source};
use super::restore::{Contents, KeyLoss, Method, Outcome, Preview, Request, TableDone, TablePreview, Unmade};
use super::Backups;
use crate::drivers::keyvalue::ScanRequest;
use crate::drivers::redis::dump::{DumpMode, KeyRecord, Outcome as KvOutcome};
use crate::drivers::{DbKind, KeyValueConnection};
use crate::error::{DbError, DbResult};

const COUNT_TIME: Duration = Duration::from_secs(5);
const COUNT_DOCS: u64 = 2_000_000;
const BATCH: usize = 500;

pub(crate) fn cancelled(cancel: &AtomicBool) -> DbResult<()> {
    if cancel.load(Ordering::Relaxed) {
        return Err(DbError::query(trs!(BACKUP_CANCELLED)).with_code("BACKUP_CANCELLED"));
    }
    Ok(())
}

fn merr(e: mongodb::error::Error) -> DbError {
    DbError::query(e.to_string())
}

pub(super) fn hash_bytes(b: &[u8]) -> u128 {
    let d = Sha256::digest(b);
    let mut out = [0u8; 16];
    for (dst, src) in out.iter_mut().zip(d.iter()) {
        *dst = *src;
    }
    u128::from_le_bytes(out)
}

/// Hash of a document's `_id` (raw BSON of the value).
pub(super) fn id_hash(d: &mongodb::bson::RawDocument) -> Option<u128> {
    let id = d.get("_id").ok().flatten()?;
    let owned: Bson = id.to_raw_bson().try_into().ok()?;
    let b = mongodb::bson::to_vec(&doc! { "i": owned }).ok()?;
    Some(hash_bytes(&b))
}

// ---------------------------------------------------------------------------------------
// MongoDB
// ---------------------------------------------------------------------------------------

/// A collection's record: options and indexes as relaxed Extended JSON.
pub async fn coll_rec(client: &Client, database: &str, name: &str) -> DbResult<CollRec> {
    let db = client.database(database);
    let spec = db
        .run_command(doc! { "listCollections": 1, "filter": { "name": name } })
        .await
        .map_err(merr)?;
    let options = spec
        .get_document("cursor")
        .ok()
        .and_then(|c| c.get_array("firstBatch").ok())
        .and_then(|a| a.first())
        .and_then(|b| b.as_document())
        .and_then(|d| d.get_document("options").ok())
        .cloned()
        .unwrap_or_default();
    let mut indexes = Vec::new();
    if let Ok(r) = db.run_command(doc! { "listIndexes": name }).await {
        if let Ok(batch) = r.get_document("cursor").and_then(|c| c.get_array("firstBatch")) {
            for i in batch {
                if let Some(d) = i.as_document() {
                    if d.get_str("name").ok() == Some("_id_") {
                        continue;
                    }
                    let mut d = d.clone();
                    d.remove("v");
                    d.remove("ns");
                    indexes.push(Bson::Document(d).into_relaxed_extjson());
                }
            }
        }
    }
    Ok(CollRec {
        database: database.to_owned(),
        name: name.to_owned(),
        options: Bson::Document(options).into_relaxed_extjson(),
        indexes,
        structure_only: false,
        partial: None,
        bytes: 0,
        in_place: false,
    })
}

async fn write_docs(client: &Client, database: &str, name: &str, w: &mut super::format::Writer, cancel: &AtomicBool) -> DbResult<u64> {
    let coll = client.database(database).collection::<RawDocumentBuf>(name);
    let mut cur = coll.find(doc! {}).await.map_err(merr)?;
    let mut buf: Vec<Vec<u8>> = Vec::with_capacity(BATCH);
    let mut n = 0u64;
    while let Some(d) = cur.try_next().await.map_err(merr)? {
        cancelled(cancel)?;
        buf.push(d.into_bytes());
        n += 1;
        if buf.len() >= BATCH {
            w.docs(&buf)?;
            buf.clear();
        }
    }
    if !buf.is_empty() {
        w.docs(&buf)?;
    }
    Ok(n)
}

/// Backs up collections (structure only where marked).
pub async fn capture_colls(
    b: &Backups,
    ctx: &super::before::Ctx<'_>,
    client: &Client,
    database: &str,
    colls: &[(String, bool)],
    cancel: &AtomicBool,
) -> DbResult<Entry> {
    let content = if colls.iter().all(|(_, so)| *so) {
        Content::Structure
    } else if colls.iter().any(|(_, so)| *so) {
        Content::Mixed
    } else {
        Content::Full
    };
    let h = super::before::head(ctx, content);
    let mut p = b.store.begin(&ctx.cfg.id)?;
    p.w()?.head(&h)?;
    for (name, so) in colls {
        let mut rec = coll_rec(client, database, name).await?;
        rec.structure_only = *so;
        p.w()?.coll(&rec)?;
        if !so {
            write_docs(client, database, name, p.w()?, cancel).await?;
        }
    }
    b.store.commit(p, &h, &ctx.cfg.name)
}

/// Collections of a database (not views, not `system.*`).
pub async fn list_colls(client: &Client, database: &str) -> DbResult<Vec<String>> {
    let db = client.database(database);
    let r = db
        .run_command(doc! { "listCollections": 1, "filter": { "type": "collection" }, "nameOnly": true, "authorizedCollections": true })
        .await
        .map_err(merr)?;
    let mut out: Vec<String> = r
        .get_document("cursor")
        .ok()
        .and_then(|c| c.get_array("firstBatch").ok())
        .map(|a| {
            a.iter()
                .filter_map(|b| b.as_document().and_then(|d| d.get_str("name").ok()).map(str::to_owned))
                .filter(|n| !n.starts_with("system."))
                .collect()
        })
        .unwrap_or_default();
    out.sort();
    Ok(out)
}

fn colls_of(b: &Backups, e: &Entry) -> DbResult<Vec<CollRec>> {
    let mut r = b.store.open(e)?;
    let mut out = Vec::new();
    while let Some(rec) = r.next()? {
        if let Rec::Coll(c) = rec {
            out.push(c);
        }
    }
    Ok(out)
}

fn coll_id(c: &CollRec) -> String {
    format!("{}.{}", c.database, c.name)
}

/// Documents of the backup's collection `idx` (file order), in batches.
pub(super) struct Docs {
    r: super::format::Reader,
    at: Option<usize>,
    pending: Option<Rec>,
}

impl Docs {
    pub(super) fn open(b: &Backups, e: &Entry) -> DbResult<Self> {
        Ok(Self { r: b.store.open(e)?, at: None, pending: None })
    }

    pub(super) fn next(&mut self, idx: usize) -> DbResult<Option<Vec<RawDocumentBuf>>> {
        loop {
            let rec = match self.pending.take() {
                Some(r) => r,
                None => match self.r.next()? {
                    Some(r) => r,
                    None => return Ok(None),
                },
            };
            match rec {
                Rec::Coll(_) => {
                    let next = self.at.map_or(0, |i| i + 1);
                    if next > idx {
                        self.pending = Some(rec);
                        return Ok(None);
                    }
                    self.at = Some(next);
                }
                Rec::Docs(bytes) if self.at == Some(idx) => {
                    let mut out = Vec::new();
                    for d in super::format::split_docs(&bytes)? {
                        out.push(
                            RawDocumentBuf::from_bytes(d.to_vec())
                                .map_err(|e| DbError::query(tr!(BACKUP_RECORD_BAD, detail = e.to_string())))?,
                        );
                    }
                    return Ok(Some(out));
                }
                Rec::End(_) => return Ok(None),
                _ => {}
            }
        }
    }
}

pub async fn mongo_preview(b: &Backups, client: &Client, cfg: &crate::store::config::ConnectionConfig, entry: &Entry, req: &Request) -> DbResult<Preview> {
    let recs = colls_of(b, entry)?;
    let deadline = Instant::now() + COUNT_TIME;
    let mut docs = Docs::open(b, entry)?;
    let mut tables = Vec::new();
    let mut total = 0u64;
    for (idx, rec) in recs.iter().enumerate() {
        let id = coll_id(rec);
        let selected = req.tables.is_empty() || req.tables.contains(&id);
        let existing = list_colls(client, &rec.database).await.unwrap_or_default();
        // Some documents, or a backup made before such a restore: put back one by one.
        let one_by_one = !rec.structure_only && !req.as_new && (rec.partial.is_some() || rec.in_place);
        let exists = if one_by_one {
            super::docs::coll_kind(client, &rec.database, &rec.name).await? != super::docs::CollKind::Missing
        } else {
            existing.contains(&rec.name)
        };
        let coll = client.database(&rec.database).collection::<RawDocumentBuf>(&rec.name);
        let current = if exists { coll.estimated_document_count().await.ok() } else { None };
        let backup_rows = entry.tables.iter().find(|t| t.name == rec.name && t.schema.as_deref() == Some(&rec.database)).map_or(0, |t| t.rows);
        let mut p = TablePreview {
            id,
            schema: Some(rec.database.clone()),
            name: rec.name.clone(),
            selected,
            backup_rows,
            current_rows: current,
            exists,
            structure_only: rec.structure_only,
            partial: rec.partial.clone(),
            key: vec!["_id".into()],
            method: if req.as_new {
                Method::NewTable
            } else if !exists {
                Method::Create
            } else if rec.structure_only {
                Method::Structure
            } else if one_by_one {
                Method::Merge
            } else {
                Method::Rebuild
            },
            ..Default::default()
        };
        if req.as_new {
            p.new_name = Some(format!("{}_restored_{}", rec.name, crate::store::history::now_ms() / 1000));
        }
        if !exists && rec.partial.is_some() && rec.options.is_null() {
            p.changes.push(trs!(BACKUP_DOCS_NO_OPTIONS).into());
        }
        if exists && rec.partial.is_some() {
            // Only these documents: the rest of the collection isn't read, and its options and
            // indexes stay as they are.
            if selected && !req.as_new {
                let (changed, gone) = super::docs::compare(client, rec, &mut docs, idx).await?;
                p.compare_tried = true;
                p.counted_all = true;
                p.changed_rows = Some(changed);
                p.missing_rows = Some(gone);
            }
        } else if exists {
            // Index differences, in words the UI can show (names).
            let now = if one_by_one { super::docs::rec_of(client, &rec.database, &rec.name).await } else { coll_rec(client, &rec.database, &rec.name).await? };
            let names = |v: &[serde_json::Value]| -> HashSet<String> {
                v.iter().filter_map(|i| i.get("name").and_then(|n| n.as_str()).map(str::to_owned)).collect()
            };
            let (a, c) = (names(&rec.indexes), names(&now.indexes));
            // Not readable for this account: nothing to compare.
            let (a, c) = if rec.options.is_null() || now.options.is_null() { Default::default() } else { (a, c) };
            for n in a.difference(&c) {
                p.changes.push(tr!(BACKUP_INDEX_MISSING, name = n));
            }
            for n in c.difference(&a) {
                p.changes.push(tr!(BACKUP_INDEX_EXTRA, name = n));
            }
            if selected && !rec.structure_only && Instant::now() < deadline {
                let mut map: HashMap<u128, u128> = HashMap::new();
                while let Some(batch) = docs.next(idx)? {
                    for d in batch {
                        if let Some(k) = id_hash(&d) {
                            map.insert(k, hash_bytes(d.as_bytes()));
                        }
                    }
                }
                let mut cur = coll.find(doc! {}).await.map_err(merr)?;
                let (mut new, mut changed, mut seen, mut n) = (0u64, 0u64, 0u64, 0u64);
                let mut all = true;
                while let Some(d) = cur.try_next().await.map_err(merr)? {
                    n += 1;
                    match id_hash(&d).and_then(|k| map.get(&k)) {
                        Some(h) => {
                            seen += 1;
                            if *h != hash_bytes(d.as_bytes()) {
                                changed += 1;
                            }
                        }
                        None => new += 1,
                    }
                    if n >= COUNT_DOCS || Instant::now() > deadline {
                        all = false;
                        break;
                    }
                }
                p.compare_tried = true;
                p.counted_all = all;
                p.changed_rows = Some(changed);
                p.missing_rows = Some((map.len() as u64).saturating_sub(seen));
                if rec.partial.is_none() {
                    p.new_rows = Some(new);
                }
            }
        }
        if selected {
            total += backup_rows;
        }
        tables.push(p);
    }
    let here = super::model::Origin::of(cfg, None);
    let mut origin = entry.origin.clone();
    origin.database = None;
    let other_place = super::restore::other_place((&entry.conn_name, &origin), (&cfg.name, &here));
    let production = cfg.environment == crate::store::config::Environment::Prod;
    Ok(Preview {
        entry: entry.clone(),
        tables,
        atomic: false,
        lock_secs: (total / 20_000).max(1),
        production,
        confirm_name: if production || other_place.is_some() { Some(cfg.name.clone()) } else { None },
        other_place,
        as_new: req.as_new,
        delete_new_rows: req.delete_new_rows,
        refused: None,
    })
}

async fn create_like(client: &Client, database: &str, name: &str, rec: &CollRec) -> DbResult<()> {
    let db = client.database(database);
    let mut cmd = doc! { "create": name };
    if let Ok(Bson::Document(opts)) = Bson::try_from(rec.options.clone()) {
        for (k, v) in opts {
            // Collection UUIDs and the like are not options of `create`.
            if !matches!(k.as_str(), "uuid") {
                cmd.insert(k, v);
            }
        }
    }
    db.run_command(cmd).await.map_err(merr)?;
    let mut specs: Vec<Document> = Vec::new();
    for i in &rec.indexes {
        if let Ok(Bson::Document(d)) = Bson::try_from(i.clone()) {
            specs.push(d);
        }
    }
    if !specs.is_empty() {
        db.run_command(doc! { "createIndexes": name, "indexes": specs }).await.map_err(merr)?;
    }
    Ok(())
}

async fn insert_docs(client: &Client, database: &str, name: &str, docs: Vec<RawDocumentBuf>) -> DbResult<u64> {
    if docs.is_empty() {
        return Ok(0);
    }
    let n = docs.len() as u64;
    client
        .database(database)
        .collection::<RawDocumentBuf>(name)
        .insert_many(docs)
        .ordered(false)
        .await
        .map_err(merr)?;
    Ok(n)
}

pub async fn mongo_restore(
    b: &Backups,
    client: &Client,
    target: &super::restore::Target<'_>,
    entry: &Entry,
    req: &Request,
    preview: &Preview,
    cancel: &AtomicBool,
) -> DbResult<Outcome> {
    let started = Instant::now();
    super::restore::check_name(req, preview)?;
    let recs = colls_of(b, entry)?;
    let chosen: Vec<(usize, &CollRec, &TablePreview)> = recs
        .iter()
        .enumerate()
        .filter_map(|(i, r)| preview.tables.iter().find(|p| p.id == coll_id(r) && p.selected).map(|p| (i, r, p)))
        .collect();
    if chosen.is_empty() {
        return Err(DbError::query(trs!(BACKUP_NOTHING_SELECTED)));
    }
    // The "before restore" backup of the collections about to be replaced.
    let mut before_id = None;
    if !req.as_new {
        let created: Vec<String> = chosen.iter().filter(|(_, _, p)| !p.exists).map(|(_, r, _)| coll_id(r)).collect();
        let source = Source::BeforeRestore { restore_of: entry.id.clone(), created };
        let ctx = super::before::Ctx { cfg: target.cfg, database: None, source };
        let h = super::before::head(&ctx, Content::Full);
        let mut p = b.store.begin(&target.cfg.id)?;
        p.w()?.head(&h)?;
        for (_, r, tp) in &chosen {
            if tp.exists {
                let rec = if tp.method == Method::Merge {
                    CollRec { in_place: true, ..super::docs::rec_of(client, &r.database, &r.name).await }
                } else {
                    coll_rec(client, &r.database, &r.name).await?
                };
                p.w()?.coll(&rec)?;
                write_docs(client, &r.database, &r.name, p.w()?, cancel).await?;
            }
        }
        before_id = Some(b.store.commit(p, &h, &target.cfg.name)?.id);
    }
    let mut docs = Docs::open(b, entry)?;
    let mut done = Vec::new();
    for (idx, rec, tp) in chosen {
        cancelled(cancel)?;
        let db = client.database(&rec.database);
        let mut d = TableDone { id: tp.id.clone(), method: tp.method, ..Default::default() };
        if tp.method == Method::Structure && tp.exists {
            // Put missing indexes back only.
            let now = coll_rec(client, &rec.database, &rec.name).await?;
            let have: HashSet<String> = now.indexes.iter().filter_map(|i| i.get("name").and_then(|n| n.as_str()).map(str::to_owned)).collect();
            let specs: Vec<Document> = rec
                .indexes
                .iter()
                .filter(|i| i.get("name").and_then(|n| n.as_str()).is_some_and(|n| !have.contains(n)))
                .filter_map(|i| match Bson::try_from(i.clone()) {
                    Ok(Bson::Document(d)) => Some(d),
                    _ => None,
                })
                .collect();
            if !specs.is_empty() {
                db.run_command(doc! { "createIndexes": &rec.name, "indexes": specs }).await.map_err(merr)?;
            }
            done.push(d);
            continue;
        }
        if tp.method == Method::Merge {
            let delete_new = req.delete_new_rows && rec.partial.is_none();
            let put = super::docs::put_back(b, entry, client, rec, &mut docs, idx, delete_new, cancel).await?;
            (d.updated, d.inserted, d.deleted) = (put.updated, put.inserted, put.deleted);
            done.push(d);
            continue;
        }
        let tmp = if req.as_new {
            tp.new_name.clone().unwrap_or_else(|| format!("{}_restored", rec.name))
        } else {
            format!("__dbc_restore_{}", uuid::Uuid::new_v4().simple())
        };
        let r: DbResult<()> = async {
            create_like(client, &rec.database, &tmp, rec).await?;
            let mut ids: HashSet<u128> = HashSet::new();
            while let Some(batch) = docs.next(idx)? {
                cancelled(cancel)?;
                for x in &batch {
                    if let Some(k) = id_hash(x) {
                        ids.insert(k);
                    }
                }
                d.inserted += insert_docs(client, &rec.database, &tmp, batch).await?;
            }
            if req.as_new || !tp.exists {
                return Ok(());
            }
            // Carry over documents the backup doesn't have (added since), unless asked to
            // delete them; a backup of some documents keeps every other one.
            let keep_new = !req.delete_new_rows || rec.partial.is_some();
            let coll = db.collection::<RawDocumentBuf>(&rec.name);
            let mut cur = coll.find(doc! {}).await.map_err(merr)?;
            let mut buf = Vec::new();
            while let Some(x) = cur.try_next().await.map_err(merr)? {
                let known = id_hash(&x).is_some_and(|k| ids.contains(&k));
                if !known {
                    if keep_new {
                        buf.push(x);
                    } else {
                        d.deleted += 1;
                    }
                }
                if buf.len() >= BATCH {
                    d.inserted += insert_docs(client, &rec.database, &tmp, std::mem::take(&mut buf)).await?;
                }
            }
            d.inserted += insert_docs(client, &rec.database, &tmp, buf).await?;
            if keep_new {
                // Once more right before the swap: documents added during the pass above.
                // (MongoDB has no lock to hold across the rename: a write in the moment
                // between this pass and the rename is the remaining window; see the known
                // limits.)
                let tmp_coll = db.collection::<RawDocumentBuf>(&tmp);
                let mut have: HashSet<u128> = HashSet::new();
                let mut cur = tmp_coll.find(doc! {}).projection(doc! { "_id": 1 }).await.map_err(merr)?;
                while let Some(x) = cur.try_next().await.map_err(merr)? {
                    if let Some(k) = id_hash(&x) {
                        have.insert(k);
                    }
                }
                let mut cur = coll.find(doc! {}).await.map_err(merr)?;
                let mut buf = Vec::new();
                while let Some(x) = cur.try_next().await.map_err(merr)? {
                    if id_hash(&x).is_some_and(|k| !have.contains(&k) && !ids.contains(&k)) {
                        buf.push(x);
                    }
                    if buf.len() >= BATCH {
                        d.inserted += insert_docs(client, &rec.database, &tmp, std::mem::take(&mut buf)).await?;
                    }
                }
                d.inserted += insert_docs(client, &rec.database, &tmp, buf).await?;
            }
            client
                .database("admin")
                .run_command(doc! {
                    "renameCollection": format!("{}.{}", rec.database, tmp),
                    "to": format!("{}.{}", rec.database, rec.name),
                    "dropTarget": true,
                })
                .await
                .map_err(merr)?;
            Ok(())
        }
        .await;
        if let Err(e) = r {
            if !req.as_new {
                let _ = db.collection::<Document>(&tmp).drop().await;
            }
            return Err(e);
        }
        if !req.as_new && !tp.exists {
            let r = client
                .database("admin")
                .run_command(doc! {
                    "renameCollection": format!("{}.{}", rec.database, tmp),
                    "to": format!("{}.{}", rec.database, rec.name),
                })
                .await;
            if let Err(e) = r {
                let _ = db.collection::<Document>(&tmp).drop().await;
                return Err(merr(e));
            }
        }
        if req.as_new {
            d.new_name = Some(tmp);
        }
        done.push(d);
    }
    Ok(Outcome { before_id, before_created_ms: None, dropped_id: None, made_kept: None, tables: done, linked: Vec::new(), elapsed_ms: started.elapsed().as_millis() as u64 })
}

/// The collections a restore made that are still there.
async fn made_colls(client: &Client, created: &[String]) -> DbResult<Vec<(String, String)>> {
    let mut there: HashMap<String, Vec<String>> = HashMap::new();
    let mut out = Vec::new();
    for id in created {
        let Some((db, name)) = id.split_once('.') else { continue };
        if !there.contains_key(db) {
            there.insert(db.to_owned(), list_colls(client, db).await?);
        }
        if there.get(db).is_some_and(|l| l.iter().any(|n| n == name)) {
            out.push((db.to_owned(), name.to_owned()));
        }
    }
    Ok(out)
}

async fn count_docs(client: &Client, db: &str, name: &str, time: Option<Duration>) -> DbResult<u64> {
    let coll = client.database(db).collection::<Document>(name);
    let find = coll.count_documents(doc! {});
    match time {
        Some(t) => find.max_time(t).await,
        None => find.await,
    }
    .map_err(merr)
}

/// What the undo does to the collections the restore made.
pub async fn mongo_made_preview(client: &Client, created: &[String], delete: bool) -> DbResult<Vec<TablePreview>> {
    let deadline = Instant::now() + COUNT_TIME;
    let mut out = Vec::new();
    for (db, name) in made_colls(client, created).await? {
        let mut p = super::restore::made_item(format!("{db}.{name}"), name.clone(), delete);
        p.schema = Some(db.clone());
        if delete {
            let left = deadline.saturating_duration_since(Instant::now());
            // (Over the time, or not allowed: the user is told it isn't counted.)
            let n = if left.is_zero() { None } else { count_docs(client, &db, &name, Some(left)).await.ok() };
            super::restore::counted(&mut p, n);
        }
        out.push(p);
    }
    Ok(out)
}

/// Backs up, whole, the collections the undo is about to drop.
pub async fn mongo_save_made(b: &Backups, ctx: &super::before::Ctx<'_>, client: &Client, created: &[String], cancel: &AtomicBool) -> DbResult<Option<Entry>> {
    let colls = made_colls(client, created).await?;
    if colls.is_empty() {
        return Ok(None);
    }
    let h = super::before::head(ctx, Content::Full);
    let mut p = b.store.begin(&ctx.cfg.id)?;
    p.w()?.head(&h)?;
    for (db, name) in &colls {
        let rec = coll_rec(client, db, name).await?;
        p.w()?.coll(&rec)?;
        write_docs(client, db, name, p.w()?, cancel).await?;
    }
    b.store.commit(p, &h, &ctx.cfg.name).map(Some)
}

/// Undo of a restore: drops the collections it made. One whose documents aren't the ones in
/// `saved` (the backup made just before), byte for byte, stays. MongoDB has no lock for this:
/// what is written while the documents are compared, or between that and the drop, isn't seen.
/// `stop`: no further one is dropped.
pub async fn mongo_drop_made(b: &Backups, client: &Client, created: &[String], saved: &Entry, stop: &AtomicBool) -> Unmade {
    let mut out = Unmade::default();
    let r = async {
        let colls = made_colls(client, created).await?;
        let recs = colls_of(b, saved)?;
        let mut docs = Docs::open(b, saved)?;
        for (db, name) in &colls {
            if !recs.iter().any(|r| r.database == *db && r.name == *name) {
                out.keep_changed(format!("{db}.{name}"));
            }
        }
        for (idx, rec) in recs.iter().enumerate() {
            let mut then = Contents::default();
            while let Some(batch) = docs.next(idx)? {
                cancelled(stop)?;
                batch.iter().for_each(|d| then.add(hash_bytes(d.as_bytes())));
            }
            if !colls.iter().any(|(d, n)| *d == rec.database && *n == rec.name) {
                continue;
            }
            let coll = client.database(&rec.database).collection::<RawDocumentBuf>(&rec.name);
            let now = async {
                let mut now = Contents::default();
                let mut cur = coll.find(doc! {}).await?;
                while let Some(d) = cur.try_next().await? {
                    if stop.load(Ordering::Relaxed) {
                        break;
                    }
                    now.add(hash_bytes(d.as_bytes()));
                }
                Ok::<_, mongodb::error::Error>(now)
            }
            .await;
            cancelled(stop)?;
            if now.ok() != Some(then) {
                out.keep_changed(coll_id(rec));
                continue;
            }
            if !b.hold_stops(&saved.conn_id, stop) {
                cancelled(stop)?;
            }
            let dropped = coll.drop().await;
            b.allow_stops(&saved.conn_id);
            dropped.map_err(merr)?;
            out.gone.push((coll_id(rec), then.len()));
        }
        Ok::<_, DbError>(())
    }
    .await;
    out.error = r.err();
    out
}

// ---------------------------------------------------------------------------------------
// Redis
// ---------------------------------------------------------------------------------------

async fn scan_all(conn: &dyn KeyValueConnection, db: u32, pattern: Option<String>, cancel: &AtomicBool) -> DbResult<Vec<Vec<u8>>> {
    let mut cursor: Option<String> = None;
    let mut seen: HashSet<Vec<u8>> = HashSet::new();
    let mut out = Vec::new();
    loop {
        cancelled(cancel)?;
        let page = conn
            .scan(&ScanRequest { db, pattern: pattern.clone(), cursor: cursor.clone(), count: BATCH as u32 })
            .await?;
        for k in page.keys {
            let k = k.key.to_vec()?;
            if seen.insert(k.clone()) {
                out.push(k);
            }
        }
        if page.cursor == "0" {
            break;
        }
        cursor = Some(page.cursor);
    }
    Ok(out)
}

/// Backs up keys of Redis databases: all keys of each db, or only `keys` (in `dbs[0]`).
pub async fn capture_keys(
    b: &Backups,
    ctx: &super::before::Ctx<'_>,
    conn: &dyn KeyValueConnection,
    dbs: &[u32],
    keys: Option<&[Vec<u8>]>,
    cancel: &AtomicBool,
) -> DbResult<Entry> {
    let content = if keys.is_some() { Content::Rows } else { Content::Full };
    let h = super::before::head(ctx, content);
    let mut p = b.store.begin(&ctx.cfg.id)?;
    p.w()?.head(&h)?;
    for db in dbs {
        let list = match keys {
            Some(k) => k.to_vec(),
            None => scan_all(conn, *db, None, cancel).await?,
        };
        p.w()?.keys_db(*db);
        for chunk in list.chunks(BATCH) {
            cancelled(cancel)?;
            let recs = conn.dump_keys(*db, chunk, DumpMode::Json).await?;
            let lines: Vec<String> = recs.iter().flatten().map(crate::transfer::redis::encode_record).collect();
            if !lines.is_empty() {
                p.w()?.keys(&KeysRec { db: *db, lines })?;
            }
        }
    }
    b.store.commit(p, &h, &ctx.cfg.name)
}

/// Keys of one database: each with "expired since the backup".
type DbKeys = (u32, Vec<(KeyRecord, bool)>);

/// The backup's keys per db, decoded; TTLs made relative to now (`None` = expired since).
fn keys_of(b: &Backups, e: &Entry) -> DbResult<Vec<DbKeys>> {
    let now = crate::store::history::now_ms();
    let elapsed = (now - e.created_ms).max(0);
    let mut r = b.store.open(e)?;
    let mut out: Vec<(u32, Vec<(KeyRecord, bool)>)> = Vec::new();
    while let Some(rec) = r.next()? {
        if let Rec::Keys(k) = rec {
            let mut list = Vec::new();
            for line in &k.lines {
                let mut kr = crate::transfer::redis::decode_record(line)
                    .map_err(|e| DbError::query(tr!(BACKUP_RECORD_BAD, detail = e)))?;
                let mut expired = false;
                if kr.ttl_ms >= 0 {
                    let left = kr.ttl_ms - elapsed;
                    if left <= 0 {
                        expired = true;
                    }
                    kr.ttl_ms = left.max(1);
                }
                list.push((kr, expired));
            }
            match out.iter_mut().find(|(d, _)| *d == k.db) {
                Some((_, l)) => l.extend(list),
                None => out.push((k.db, list)),
            }
        }
    }
    Ok(out)
}

pub async fn redis_preview(b: &Backups, conn: &dyn KeyValueConnection, cfg: &crate::store::config::ConnectionConfig, entry: &Entry, req: &Request) -> DbResult<Preview> {
    let groups = keys_of(b, entry)?;
    let dbs = conn.databases().await.unwrap_or_default();
    let deadline = Instant::now() + COUNT_TIME;
    let never = AtomicBool::new(false);
    let mut tables = Vec::new();
    for (db, keys) in &groups {
        let id = format!("db{db}");
        let selected = req.tables.is_empty() || req.tables.contains(&id);
        let expired = keys.iter().filter(|(_, x)| *x).count() as u64;
        let mut p = TablePreview {
            id,
            name: format!("db{db}"),
            selected,
            backup_rows: keys.len() as u64,
            current_rows: dbs.iter().find(|d| d.index == *db).map(|d| d.keys),
            exists: true,
            partial: if entry.content == Content::Rows { Some(String::new()) } else { None },
            method: Method::Merge,
            expired: Some(expired),
            ..Default::default()
        };
        if selected && Instant::now() < deadline && entry.content != Content::Rows {
            let names: HashSet<&[u8]> = keys.iter().map(|(k, _)| k.key.as_slice()).collect();
            p.compare_tried = true;
            if let Ok(now) = scan_all(conn, *db, None, &never).await {
                p.new_rows = Some(now.iter().filter(|k| !names.contains(k.as_slice())).count() as u64);
                p.counted_all = true;
            }
        }
        tables.push(p);
    }
    let here = super::model::Origin::of(cfg, None);
    let other_place = super::restore::other_place((&entry.conn_name, &entry.origin), (&cfg.name, &here));
    let production = cfg.environment == crate::store::config::Environment::Prod;
    Ok(Preview {
        entry: entry.clone(),
        tables,
        atomic: false,
        lock_secs: 1,
        production,
        confirm_name: if production || other_place.is_some() { Some(cfg.name.clone()) } else { None },
        other_place,
        as_new: false,
        delete_new_rows: req.delete_new_rows,
        refused: None,
    })
}

fn key_text(k: &[u8]) -> String {
    match std::str::from_utf8(k) {
        Ok(s) => format!("t:{s}"),
        Err(_) => format!("b:{}", data_encoding::BASE64.encode(k)),
    }
}

fn key_bytes(s: &str) -> Option<Vec<u8>> {
    if let Some(t) = s.strip_prefix("t:") {
        return Some(t.as_bytes().to_vec());
    }
    s.strip_prefix("b:").and_then(|b| data_encoding::BASE64.decode(b.as_bytes()).ok())
}

pub async fn redis_restore(
    b: &Backups,
    conn: Arc<dyn KeyValueConnection>,
    target: &super::restore::Target<'_>,
    entry: &Entry,
    req: &Request,
    preview: &Preview,
    cancel: &AtomicBool,
) -> DbResult<Outcome> {
    let started = Instant::now();
    super::restore::check_name(req, preview)?;
    let groups = keys_of(b, entry)?;
    let chosen: Vec<&(u32, Vec<(KeyRecord, bool)>)> = groups
        .iter()
        .filter(|(db, _)| preview.tables.iter().any(|p| p.id == format!("db{db}") && p.selected))
        .collect();
    if chosen.is_empty() {
        return Err(DbError::query(trs!(BACKUP_NOTHING_SELECTED)));
    }
    let delete_new = req.delete_new_rows && entry.content != Content::Rows;
    // Before restore: the keys about to be replaced, and the keys about to be deleted. Keys
    // that don't exist yet are listed so that undo deletes them.
    let mut created: Vec<String> = Vec::new();
    let ctx_cfg = target.cfg;
    let h = {
        let source = Source::BeforeRestore { restore_of: entry.id.clone(), created: Vec::new() };
        let ctx = super::before::Ctx { cfg: ctx_cfg, database: None, source };
        super::before::head(&ctx, Content::Rows)
    };
    // Per database: the keys to write, the keys to delete, and which of them are there now.
    type Step = (u32, Vec<KeyRecord>, Vec<Vec<u8>>, HashSet<Vec<u8>>);
    let mut plan: Vec<Step> = Vec::new();
    let mut p = b.store.begin(&target.cfg.id)?;
    let mut writer_records: Vec<(u32, Vec<String>)> = Vec::new();
    for (db, keys) in chosen {
        let recs: Vec<KeyRecord> = keys
            .iter()
            .filter(|(_, expired)| req.include_expired || !*expired)
            .map(|(k, _)| k.clone())
            .collect();
        let names: Vec<Vec<u8>> = recs.iter().map(|r| r.key.clone()).collect();
        let name_set: HashSet<&[u8]> = names.iter().map(Vec::as_slice).collect();
        let to_delete: Vec<Vec<u8>> = if delete_new {
            scan_all(&*conn, *db, None, cancel).await?.into_iter().filter(|k| !name_set.contains(k.as_slice())).collect()
        } else {
            Vec::new()
        };
        let mut lines = Vec::new();
        let mut there = HashSet::new();
        for chunk in names.chunks(BATCH).chain(to_delete.chunks(BATCH)) {
            let got = conn.dump_keys(*db, chunk, DumpMode::Json).await?;
            for (k, r) in chunk.iter().zip(got) {
                match r {
                    Some(r) => {
                        lines.push(crate::transfer::redis::encode_record(&r));
                        there.insert(k.clone());
                    }
                    None => created.push(format!("{db}:{}", key_text(k))),
                }
            }
        }
        writer_records.push((*db, lines));
        plan.push((*db, recs, to_delete, there));
    }
    let h = {
        let mut h = h;
        h.source = Source::BeforeRestore { restore_of: entry.id.clone(), created };
        h
    };
    p.w()?.head(&h)?;
    for (db, lines) in writer_records {
        p.w()?.keys_db(db);
        for chunk in lines.chunks(BATCH) {
            p.w()?.keys(&KeysRec { db, lines: chunk.to_vec() })?;
        }
    }
    let before = b.store.commit(p, &h, &target.cfg.name)?;
    let mut done = Vec::new();
    let mut earlier = crate::drivers::redis::dump::Earlier::default();
    let order: Vec<u32> = plan.iter().map(|s| s.0).collect();
    for (i, (db, recs, to_delete, there)) in plan.into_iter().enumerate() {
        cancelled(cancel)?;
        let mut d = TableDone { id: format!("db{db}"), method: Method::Merge, ..Default::default() };
        for chunk in recs.chunks(BATCH) {
            // The connection dropped in the middle of a batch: the backup just made has the old
            // values of the keys it may have changed or left gone, and of those the batches before
            // left gone or in part.
            let out = conn.restore_keys(db, chunk, true).await.map_err(|e| {
                if crate::drivers::redis::dump::in_part_batch(&e) {
                    earlier.told(e).add_data(serde_json::json!({ "before": super::model::BackupName::from(&before) }))
                } else {
                    e
                }
            })?;
            for (r, o) in chunk.iter().zip(out) {
                earlier.add(&r.key, &o);
                match o {
                    // A key that was there is put back, not added.
                    KvOutcome::Written if there.contains(&r.key) => d.updated += 1,
                    KvOutcome::Written => d.inserted += 1,
                    KvOutcome::Skipped => {}
                    KvOutcome::Failed(msg) => d.lose_key(&r.key, KeyLoss::NotWritten, msg),
                    KvOutcome::PartlyWritten(msg) => d.lose_key(&r.key, KeyLoss::Partly, msg),
                    KvOutcome::Lost(msg) => d.lose_key(&r.key, KeyLoss::Gone, msg),
                }
            }
        }
        for chunk in to_delete.chunks(BATCH) {
            let keys = chunk.iter().map(|k| crate::drivers::keyvalue::KvBytes::from_vec(k.clone())).collect();
            // Every key of the backup in this database written, the deleting of those not in it
            // stopped: how far it got (`cut`: the connection dropped after this batch was sent,
            // which may be gone), the databases not begun, the keys the writing left gone or in
            // part, and the backup just made, which has the values from before.
            conn.write(db, &crate::drivers::keyvalue::WriteOp::Delete { keys }).await.map_err(|e| {
                let mut stopped = serde_json::json!({ "db": format!("db{db}"), "total": to_delete.len(), "deleted": d.deleted, "batch": chunk.len(), "cut": crate::drivers::redis::dump::maybe_done(&e) });
                let not_yet: Vec<String> = order.iter().skip(i + 1).map(|d| format!("db{d}")).collect();
                if let (false, Some(m)) = (not_yet.is_empty(), stopped.as_object_mut()) {
                    m.insert("notYet".into(), not_yet.into());
                }
                earlier.added(e).add_data(serde_json::json!({ "deleteNew": stopped, "before": super::model::BackupName::from(&before) }))
            })?;
            d.deleted += chunk.len() as u64;
        }
        done.push(d);
    }
    Ok(Outcome { before_id: Some(before.id), before_created_ms: Some(before.created_ms), dropped_id: None, made_kept: None, tables: done, linked: Vec::new(), elapsed_ms: started.elapsed().as_millis() as u64 })
}

/// The keys a restore made, by database: the ids of `Source::BeforeRestore`.
fn made_keys(created: &[String]) -> Vec<(u32, Vec<Vec<u8>>)> {
    let mut out: Vec<(u32, Vec<Vec<u8>>)> = Vec::new();
    for c in created {
        let Some((db, k)) = c.split_once(':') else { continue };
        let (Ok(db), Some(k)) = (db.parse::<u32>(), key_bytes(k)) else { continue };
        match out.iter_mut().find(|(d, _)| *d == db) {
            Some((_, l)) => l.push(k),
            None => out.push((db, vec![k])),
        }
    }
    out
}

/// How many things are in a key: entries of a list, fields of a hash, …; 1 for a string.
fn key_rows(r: &KeyRecord) -> u64 {
    use crate::drivers::redis::dump::Body;
    (match &r.body {
        Body::String(_) | Body::Dump(_) => 1,
        Body::Hash(v) => v.len(),
        Body::List(v) | Body::Set(v) => v.len(),
        Body::Zset(v) => v.len(),
        Body::Stream { entries, .. } => entries.len(),
    }) as u64
}

/// Keys listed one by one in an undo's preview and result; the others of a database share a line.
const KEYS_LISTED: usize = 100;

/// One line of the undo's preview or result per key (`rows`: `None` when it wasn't counted),
/// the ones beyond [`KEYS_LISTED`] together.
fn key_lines(db: u32, keys: &[(String, Option<u64>)]) -> Vec<(String, String, Option<u64>)> {
    let (one, rest) = keys.split_at(keys.len().min(KEYS_LISTED));
    let mut out: Vec<_> = one.iter().map(|(k, n)| (format!("db{db}:{k}"), k.clone(), *n)).collect();
    if !rest.is_empty() {
        let name = tr!(BACKUP_UNDO_MORE_KEYS, db = db.to_string(), count = rest.len() as u64);
        out.push((name.clone(), name, rest.iter().map(|(_, n)| *n).sum()));
    }
    out
}

/// What the undo does to the keys the restore made.
pub async fn redis_made_preview(conn: &dyn KeyValueConnection, created: &[String], delete: bool) -> DbResult<Vec<TablePreview>> {
    let deadline = Instant::now() + COUNT_TIME;
    let mut out = Vec::new();
    for (db, keys) in made_keys(created) {
        let mut there = Vec::new();
        for chunk in keys.chunks(BATCH) {
            let late = Instant::now() > deadline;
            let recs = if late { vec![] } else { conn.dump_keys(db, chunk, DumpMode::Json).await? };
            for (i, k) in chunk.iter().enumerate() {
                match recs.get(i) {
                    Some(None) => {}
                    Some(Some(r)) => there.push((String::from_utf8_lossy(k).into_owned(), Some(key_rows(r)))),
                    None => there.push((String::from_utf8_lossy(k).into_owned(), None)),
                }
            }
        }
        for (id, name, n) in key_lines(db, &there) {
            let mut p = super::restore::made_item(id, name, delete);
            if delete {
                super::restore::counted(&mut p, n);
            }
            out.push(p);
        }
    }
    Ok(out)
}

/// Backs up, whole, the keys the undo is about to delete.
pub async fn redis_save_made(b: &Backups, ctx: &super::before::Ctx<'_>, conn: &dyn KeyValueConnection, created: &[String], cancel: &AtomicBool) -> DbResult<Option<(Entry, Ends)>> {
    let h = super::before::head(ctx, Content::Rows);
    let mut p = b.store.begin(&ctx.cfg.id)?;
    p.w()?.head(&h)?;
    let mut any = false;
    let mut ends = Ends::new();
    for (db, keys) in made_keys(created) {
        for chunk in keys.chunks(BATCH) {
            cancelled(cancel)?;
            let recs = conn.dump_keys(db, chunk, DumpMode::Json).await?;
            ends.extend(recs.iter().flatten().filter_map(|r| Some(((db, r.key.clone()), end_of(r)?))));
            let lines: Vec<String> = recs.iter().flatten().map(crate::transfer::redis::encode_record).collect();
            if !lines.is_empty() {
                any = true;
                p.w()?.keys(&KeysRec { db, lines })?;
            }
        }
    }
    if !any {
        p.discard();
        return Ok(None);
    }
    Ok(Some((b.store.commit(p, &h, &ctx.cfg.name)?, ends)))
}

/// Keys of one database, with how much is in each.
type KeyCounts = (u32, Vec<(String, Option<u64>)>);

/// When each key with a time to live ends (ms since 1970), as it was when it was backed up.
pub type Ends = HashMap<(u32, Vec<u8>), i64>;

/// Two reads of one time to live come out this much apart without anybody changing it.
const END_MS: i64 = 2_000;

fn end_of(r: &KeyRecord) -> Option<i64> {
    (r.ttl_ms >= 0).then(|| crate::store::history::now_ms().saturating_add(r.ttl_ms))
}

/// The same content. A set or a hash may come back in another order, and a message that was read
/// and not acknowledged gets older by itself.
fn same_key(a: &KeyRecord, b: &KeyRecord) -> bool {
    use crate::drivers::redis::dump::Body;
    fn sorted<T: Ord>(v: &[T]) -> Vec<&T> {
        let mut v: Vec<&T> = v.iter().collect();
        v.sort_unstable();
        v
    }
    a.key_type == b.key_type
        && match (&a.body, &b.body) {
            (Body::Hash(a), Body::Hash(b)) => sorted(a) == sorted(b),
            (Body::Set(a), Body::Set(b)) => sorted(a) == sorted(b),
            (Body::Zset(a), Body::Zset(b)) => sorted(a) == sorted(b),
            (Body::Stream { entries, meta, groups }, Body::Stream { entries: e, meta: m, groups: g }) => {
                let ageless = |g: &[crate::drivers::redis::dump::StreamGroup]| {
                    let mut g = g.to_vec();
                    g.iter_mut().flat_map(|g| &mut g.pending).for_each(|p| p.idle_ms = 0);
                    g
                };
                entries == e && meta == m && ageless(groups) == ageless(g)
            }
            (a, b) => a == b,
        }
}

/// Undo of a Redis restore: deletes the keys it made. One that isn't as in `saved` (the backup
/// made just before) any more, its time to live included, stays. What is written between the
/// comparison and the DEL of the same few keys isn't seen. A line each, like the preview's.
/// `stop`: no further ones are deleted.
pub async fn redis_drop_made(b: &Backups, conn: &dyn KeyValueConnection, saved: &Entry, ends: &Ends, stop: &AtomicBool) -> Unmade {
    let mut gone: Vec<KeyCounts> = Vec::new();
    let mut kept: Vec<KeyCounts> = Vec::new();
    let r = async {
        for (db, recs) in keys_of(b, saved)? {
            let (mut away, mut stay) = (Vec::new(), Vec::new());
            let r = async {
                for chunk in recs.chunks(BATCH) {
                    cancelled(stop)?;
                    let names: Vec<Vec<u8>> = chunk.iter().map(|(r, _)| r.key.clone()).collect();
                    let now = conn.dump_keys(db, &names, DumpMode::Json).await?;
                    let mut keys = Vec::new();
                    let mut counts = Vec::new();
                    for (i, (was, _)) in chunk.iter().enumerate() {
                        let same = match now.get(i) {
                            // (Ended or deleted meanwhile.)
                            Some(None) => true,
                            Some(Some(n)) => {
                                let end = match (ends.get(&(db, was.key.clone())), end_of(n)) {
                                    (None, None) => true,
                                    (Some(a), Some(b)) => (a - b).abs() <= END_MS,
                                    _ => false,
                                };
                                end && same_key(was, n)
                            }
                            None => false,
                        };
                        let line = (String::from_utf8_lossy(&was.key).into_owned(), Some(key_rows(was)));
                        if same {
                            keys.push(crate::drivers::keyvalue::KvBytes::from_vec(was.key.clone()));
                            counts.push(line);
                        } else {
                            stay.push(line);
                        }
                    }
                    if !keys.is_empty() {
                        if !b.hold_stops(&saved.conn_id, stop) {
                            cancelled(stop)?;
                        }
                        let deleted = conn.write(db, &crate::drivers::keyvalue::WriteOp::Delete { keys }).await;
                        b.allow_stops(&saved.conn_id);
                        deleted?;
                    }
                    away.extend(counts);
                }
                Ok::<_, DbError>(())
            }
            .await;
            gone.push((db, away));
            kept.push((db, stay));
            r?;
        }
        Ok::<_, DbError>(())
    }
    .await;
    let lines = |l: &[KeyCounts]| -> Vec<(String, u64)> { l.iter().flat_map(|(db, l)| key_lines(*db, l)).map(|(id, _, n)| (id, n.unwrap_or(0))).collect() };
    let mut out = Unmade { gone: lines(&gone), error: r.err(), ..Default::default() };
    for (id, _) in lines(&kept) {
        out.keep_changed(id);
    }
    out
}

pub fn is_nosql(kind: DbKind) -> bool {
    matches!(kind, DbKind::Mongodb | DbKind::Redis)
}
