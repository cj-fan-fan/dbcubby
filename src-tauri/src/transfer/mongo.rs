//! MongoDB exports and imports.
//!
//! Exports: a collection (with the tab's filter, sort and projection) or a query tab's
//! `find` / `aggregate`, streamed from the cursor to JSON (Extended JSON, relaxed or
//! canonical), JSON Lines or CSV (top-level fields as columns, nested values as JSON text).
//!
//! Imports: JSON / JSON Lines documents as they are (Extended JSON understood), CSV / Excel
//! rows mapped to fields with a type each. A standalone server has no transactions, so "roll
//! back everything" deletes the documents this import inserted; replaced documents (upsert)
//! and a truncate cannot be undone, which the wizard says before it starts.

use std::collections::HashSet;
use std::fs::File;
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Instant;

use futures_util::TryStreamExt;
use mongodb::bson::{doc, oid::ObjectId, Bson, Document};
use mongodb::{Client, Collection, Cursor};
use serde::{Deserialize, Serialize};
use serde_json::Value as Json;
use tokio::sync::mpsc;

use super::csv::{CsvOptions, CsvWriter};
use super::encoding::{self, Counting, DecodeReader};
use super::export::Format;
use super::import::{default_error_path, Mode, OnError};
use super::infer::{parse_bool, parse_datetime, DateFormat, Parsed};
use super::job::{self, Job, Summary};
use super::source::{self, FileFormat, FileSpec};
use super::value::{XColumn, XValue};
use crate::drivers::mongodb::shell::{parse_document, parse_statement, Statement};
use crate::drivers::mongodb::{array_of_docs, doc_arg, int_arg, map_err, parse_err};
use crate::drivers::DbKind;
use crate::error::{DbError, DbResult};

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum MongoSource {
    #[serde(rename_all = "camelCase")]
    Collection {
        database: String,
        collection: String,
        #[serde(default)]
        filter: Option<String>,
        #[serde(default)]
        sort: Option<String>,
        #[serde(default)]
        projection: Option<String>,
    },
    /// A query tab's statement: `db.c.find(…)…` or `db.c.aggregate([…])`.
    Query { database: String, statement: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Ejson {
    #[default]
    Relaxed,
    Canonical,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MongoExport {
    pub source: MongoSource,
    pub format: Format,
    pub path: String,
    #[serde(default)]
    pub ejson: Ejson,
    #[serde(default)]
    pub csv: Option<CsvOptions>,
}

/// Where the documents come from.
enum Plan {
    Find {
        coll: Collection<Document>,
        filter: Document,
        options: Box<mongodb::options::FindOptions>,
    },
    Aggregate {
        coll: Collection<Document>,
        pipeline: Vec<Document>,
    },
}

fn plan(client: &Client, source: &MongoSource) -> DbResult<Plan> {
    match source {
        MongoSource::Collection {
            database,
            collection,
            filter,
            sort,
            projection,
        } => {
            let coll = client.database(database).collection::<Document>(collection);
            let filter = parse_document(filter.as_deref().unwrap_or(""), trs!(TRANSFER_FILTER))
                .map_err(parse_err)?;
            let sort = parse_document(sort.as_deref().unwrap_or(""), trs!(TRANSFER_SORT))
                .map_err(parse_err)?;
            let projection = parse_document(
                projection.as_deref().unwrap_or(""),
                trs!(TRANSFER_PROJECTION),
            )
            .map_err(parse_err)?;
            let mut options = mongodb::options::FindOptions::default();
            if !sort.is_empty() {
                options.sort = Some(sort);
            }
            if !projection.is_empty() {
                options.projection = Some(projection);
            }
            Ok(Plan::Find {
                coll,
                filter,
                options: Box::new(options),
            })
        }
        MongoSource::Query {
            database,
            statement,
        } => {
            let stmt = parse_statement(statement).map_err(parse_err)?;
            let Statement::Collection {
                db,
                collection,
                call,
                chain,
            } = stmt
            else {
                return Err(DbError::query(trs!(
                    TRANSFER_ONLY_RESULTS_FIND_AGGREGATE_CAN_EXPORTED
                )));
            };
            let db = db.unwrap_or_else(|| database.clone());
            let coll = client.database(&db).collection::<Document>(&collection);
            match call.name.as_str() {
                "find" => {
                    let filter = doc_arg(&call.args, 0, trs!(TRANSFER_QUERY_FILTER))?;
                    let mut options = mongodb::options::FindOptions::default();
                    if call.args.len() > 1 {
                        options.projection =
                            Some(doc_arg(&call.args, 1, trs!(TRANSFER_PROJECTION))?);
                    }
                    for c in &chain {
                        match c.name.as_str() {
                            "sort" => {
                                options.sort = Some(doc_arg(&c.args, 0, trs!(TRANSFER_SORT))?)
                            }
                            "limit" => options.limit = Some(int_arg(&c.args, 0, "limit")?),
                            "skip" => {
                                options.skip = Some(int_arg(&c.args, 0, "skip")?.max(0) as u64)
                            }
                            "projection" | "project" => {
                                options.projection =
                                    Some(doc_arg(&c.args, 0, trs!(TRANSFER_PROJECTION))?)
                            }
                            "toArray" | "pretty" | "batchSize" | "maxTimeMS" | "hint"
                            | "collation" => {}
                            other => {
                                return Err(DbError::unsupported(tr!(
                                    TRANSFER_EXPORT_DOESNT_SUPPORT_FIND_OTHER,
                                    other
                                )));
                            }
                        }
                    }
                    Ok(Plan::Find {
                        coll,
                        filter,
                        options: Box::new(options),
                    })
                }
                "aggregate" => {
                    let pipeline = match call.args.first() {
                        Some(Json::Array(_)) => {
                            array_of_docs(&call.args, 0, trs!(TRANSFER_PIPELINE))?
                        }
                        _ => (0..call.args.len())
                            .map(|i| doc_arg(&call.args, i, trs!(TRANSFER_PIPELINE_STAGE)))
                            .collect::<DbResult<_>>()?,
                    };
                    let text = serde_json::to_string(&call.args).unwrap_or_default();
                    if text.contains("\"$out\"") || text.contains("\"$merge\"") {
                        return Err(DbError::query(trs!(
                            TRANSFER_AGGREGATION_WRITES_COLLECTION_OUT_MERGE
                        )));
                    }
                    Ok(Plan::Aggregate { coll, pipeline })
                }
                other => Err(DbError::query(tr!(
                    TRANSFER_ONLY_RESULTS_FIND_AGGREGATE_CAN,
                    other
                ))),
            }
        }
    }
}

async fn open(plan: &Plan) -> DbResult<Cursor<Document>> {
    match plan {
        Plan::Find {
            coll,
            filter,
            options,
        } => coll
            .find(filter.clone())
            .with_options((**options).clone())
            .await
            .map_err(map_err),
        Plan::Aggregate { coll, pipeline } => coll
            .aggregate(pipeline.clone())
            .allow_disk_use(true)
            .await
            .map_err(map_err),
    }
}

/// Top-level field names of every document, first-seen order for the first documents and
/// then whatever else the server finds (CSV columns).
async fn field_names(plan: &Plan) -> DbResult<Vec<String>> {
    let mut names: Vec<String> = Vec::new();
    let mut seen = HashSet::new();
    let mut cursor = open(plan).await?;
    let mut n = 0;
    while let Some(d) = cursor.try_next().await.map_err(map_err)? {
        for k in d.keys() {
            if seen.insert(k.clone()) {
                names.push(k.clone());
            }
        }
        n += 1;
        if n >= 1000 {
            break;
        }
    }
    if n < 1000 {
        return Ok(names);
    }
    // More documents: ask the server for every key.
    let keys_stage = vec![
        doc! {"$project": {"k": {"$objectToArray": "$$ROOT"}}},
        doc! {"$unwind": "$k"},
        doc! {"$group": {"_id": "$k.k"}},
        doc! {"$sort": {"_id": 1}},
    ];
    let mut cursor = match plan {
        Plan::Find {
            coll,
            filter,
            options,
        } => {
            let mut p = vec![doc! {"$match": filter.clone()}];
            if let Some(s) = &options.sort {
                p.push(doc! {"$sort": s.clone()});
            }
            if let Some(s) = options.skip {
                p.push(doc! {"$skip": s as i64});
            }
            if let Some(l) = options.limit {
                p.push(doc! {"$limit": l.abs()});
            }
            if let Some(pr) = &options.projection {
                p.push(doc! {"$project": pr.clone()});
            }
            p.extend(keys_stage);
            coll.aggregate(p)
                .allow_disk_use(true)
                .await
                .map_err(map_err)?
        }
        Plan::Aggregate { coll, pipeline } => {
            let mut p = pipeline.clone();
            p.extend(keys_stage);
            coll.aggregate(p)
                .allow_disk_use(true)
                .await
                .map_err(map_err)?
        }
    };
    while let Some(d) = cursor.try_next().await.map_err(map_err)? {
        if let Ok(k) = d.get_str("_id") {
            if seen.insert(k.to_owned()) {
                names.push(k.to_owned());
            }
        }
    }
    Ok(names)
}

/// A top-level value as a CSV cell: scalars as text, documents and arrays as relaxed
/// Extended JSON.
fn cell(v: Option<&Bson>) -> XValue {
    match v {
        None | Some(Bson::Null) | Some(Bson::Undefined) => XValue::Null,
        Some(Bson::String(s)) => XValue::Text(s.clone()),
        Some(Bson::Int32(i)) => XValue::Int(*i as i64),
        Some(Bson::Int64(i)) => XValue::Int(*i),
        Some(Bson::Double(f)) => XValue::Float(*f),
        Some(Bson::Boolean(b)) => XValue::Bool(*b),
        Some(Bson::ObjectId(o)) => XValue::Text(o.to_hex()),
        Some(Bson::DateTime(d)) => XValue::Text(
            d.try_to_rfc3339_string()
                .unwrap_or_else(|_| d.timestamp_millis().to_string()),
        ),
        Some(Bson::Decimal128(d)) => XValue::Decimal(d.to_string()),
        Some(other) => XValue::Json(
            serde_json::to_string(&other.clone().into_relaxed_extjson()).unwrap_or_default(),
        ),
    }
}

pub async fn export(client: Client, req: &MongoExport, job: &Arc<Job>) -> DbResult<Summary> {
    let started = Instant::now();
    let path = PathBuf::from(&req.path);
    let r = export_inner(client, req, job, &path).await;
    match r {
        Ok(mut s) => {
            s.elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
            s.files = vec![path.display().to_string()];
            Ok(s)
        }
        Err(e) => {
            let _ = std::fs::remove_file(&path);
            Err(e)
        }
    }
}

async fn export_inner(
    client: Client,
    req: &MongoExport,
    job: &Arc<Job>,
    path: &Path,
) -> DbResult<Summary> {
    let plan = plan(&client, &req.source)?;
    let total = match (&req.source, &plan) {
        (MongoSource::Collection { .. }, Plan::Find { coll, filter, .. }) => {
            if filter.is_empty() {
                coll.estimated_document_count().await.ok()
            } else {
                coll.count_documents(filter.clone()).await.ok()
            }
        }
        _ => None,
    };
    job.update(true, |p| {
        p.stage = trs!(TRANSFER_EXPORTING).into();
        p.total_rows = total;
        p.items_total = 1;
    });
    let io = |e: std::io::Error| {
        DbError::query(tr!(TRANSFER_COULDNT_WRITE_PATH_E, path = path.display(), e))
    };
    let file = File::create(path)
        .map_err(|e| DbError::query(tr!(TRANSFER_CANT_CREATE_PATH_E, path = path.display(), e)))?;
    let mut out = BufWriter::with_capacity(256 * 1024, file);
    let mut n = 0u64;
    let csv_columns = if matches!(req.format, Format::Csv | Format::Tsv) {
        job.update(true, |p| p.stage = trs!(TRANSFER_READING_FIELDS).into());
        Some(field_names(&plan).await?)
    } else {
        None
    };
    let mut cursor = open(&plan).await?;
    job.update(true, |p| p.stage = trs!(TRANSFER_EXPORTING).into());
    match req.format {
        Format::Json | Format::Jsonl => {
            let lines = req.format == Format::Jsonl;
            if !lines {
                out.write_all(b"[").map_err(io)?;
            }
            loop {
                let next = tokio::select! {
                    d = cursor.try_next() => d.map_err(map_err)?,
                    _ = job.cancelled() => return Err(job::cancelled()),
                };
                let Some(d) = next else { break };
                let v = match req.ejson {
                    Ejson::Relaxed => Bson::Document(d).into_relaxed_extjson(),
                    Ejson::Canonical => Bson::Document(d).into_canonical_extjson(),
                };
                let text =
                    serde_json::to_string(&v).map_err(|e| DbError::internal(e.to_string()))?;
                if lines {
                    out.write_all(text.as_bytes()).map_err(io)?;
                    out.write_all(b"\n").map_err(io)?;
                } else {
                    out.write_all(if n == 0 { b"\n  " } else { b",\n  " })
                        .map_err(io)?;
                    out.write_all(text.as_bytes()).map_err(io)?;
                }
                n += 1;
                if n.is_multiple_of(500) {
                    job.update(false, |p| p.rows = n);
                }
            }
            if !lines {
                out.write_all(if n == 0 { b"]\n" } else { b"\n]\n" })
                    .map_err(io)?;
            }
        }
        Format::Csv | Format::Tsv => {
            let names = csv_columns.unwrap_or_default();
            let mut opts = req.csv.clone().unwrap_or_default();
            if req.format == Format::Tsv {
                opts.delimiter = '\t';
            }
            let header = opts.header;
            let mut w = CsvWriter::new(out, opts).map_err(io)?;
            if header {
                let cols: Vec<XColumn> = names
                    .iter()
                    .map(|k| XColumn::new(DbKind::Mongodb, k.clone(), ""))
                    .collect();
                w.write_header(&cols).map_err(io)?;
            }
            let mut row = Vec::with_capacity(names.len());
            loop {
                let next = tokio::select! {
                    d = cursor.try_next() => d.map_err(map_err)?,
                    _ = job.cancelled() => return Err(job::cancelled()),
                };
                let Some(d) = next else { break };
                row.clear();
                row.extend(names.iter().map(|k| cell(d.get(k))));
                w.write_row(&row).map_err(io)?;
                n += 1;
                if n.is_multiple_of(500) {
                    job.update(false, |p| p.rows = n);
                }
            }
            out = w.into_inner();
        }
        _ => {
            return Err(DbError::unsupported(trs!(
                TRANSFER_MONGODB_CAN_EXPORT_JSON_JSON
            )))
        }
    }
    out.flush().map_err(io)?;
    job.update(true, |p| {
        p.rows = n;
        p.items_done = 1;
    });
    Ok(Summary {
        rows: n,
        ..Default::default()
    })
}

// ---------------------------------------------------------------------------------------
// Import
// ---------------------------------------------------------------------------------------

/// The BSON type a CSV / Excel column becomes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum FieldKind {
    /// Numbers, booleans, dates and JSON recognised value by value.
    #[default]
    Auto,
    String,
    Int,
    Double,
    Decimal,
    Bool,
    Date,
    Json,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FieldMapping {
    pub source: usize,
    pub target: String,
    #[serde(default)]
    pub kind: FieldKind,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MongoImport {
    pub file: FileSpec,
    pub source_columns: Vec<String>,
    pub database: String,
    pub collection: String,
    /// CSV / Excel only; JSON documents are taken whole.
    #[serde(default)]
    pub mapping: Vec<FieldMapping>,
    #[serde(default)]
    pub null_text: Option<String>,
    #[serde(default)]
    pub date_format: DateFormat,
    #[serde(default)]
    pub mode: Mode,
    #[serde(default)]
    pub on_error: OnError,
    #[serde(default)]
    pub error_file: Option<String>,
}

/// A text field as BSON.
pub fn field_value(kind: FieldKind, s: &str, dates: DateFormat) -> Bson {
    let t = s.trim();
    let int = |t: &str| {
        t.parse::<i64>()
            .ok()
            .map(|i| i32::try_from(i).map(Bson::Int32).unwrap_or(Bson::Int64(i)))
    };
    let date = |t: &str| match parse_datetime(t, dates) {
        Some(Parsed::Date(d)) => {
            mongodb::bson::DateTime::parse_rfc3339_str(format!("{d}T00:00:00Z"))
                .ok()
                .map(Bson::DateTime)
        }
        Some(Parsed::DateTime(d)) => {
            let iso = d.replacen(' ', "T", 1);
            let iso = if iso.ends_with('Z') || iso[10..].contains(['+', '-']) {
                iso
            } else {
                format!("{iso}Z")
            };
            mongodb::bson::DateTime::parse_rfc3339_str(&iso)
                .ok()
                .map(Bson::DateTime)
        }
        None => None,
    };
    let fallback = || Bson::String(s.to_owned());
    match kind {
        FieldKind::String => Bson::String(s.to_owned()),
        FieldKind::Int => int(t).unwrap_or_else(fallback),
        FieldKind::Double => t
            .parse::<f64>()
            .map(Bson::Double)
            .unwrap_or_else(|_| fallback()),
        FieldKind::Decimal => t
            .parse::<mongodb::bson::Decimal128>()
            .map(Bson::Decimal128)
            .unwrap_or_else(|_| fallback()),
        FieldKind::Bool => parse_bool(t).map(Bson::Boolean).unwrap_or_else(fallback),
        FieldKind::Date => date(t).unwrap_or_else(fallback),
        FieldKind::Json => serde_json::from_str::<Json>(t)
            .ok()
            .and_then(|j| Bson::try_from(j).ok())
            .unwrap_or_else(fallback),
        FieldKind::Auto => {
            if let Some(i) = (!t.is_empty() && is_plain_int(t)).then(|| int(t)).flatten() {
                return i;
            }
            if super::value::is_number(t) && !t.starts_with('0') || t.starts_with("0.") {
                if let Ok(f) = t.parse::<f64>() {
                    return Bson::Double(f);
                }
            }
            match t {
                "true" | "TRUE" | "True" => return Bson::Boolean(true),
                "false" | "FALSE" | "False" => return Bson::Boolean(false),
                _ => {}
            }
            if (t.starts_with('{') && t.ends_with('}')) || (t.starts_with('[') && t.ends_with(']'))
            {
                if let Some(b) = serde_json::from_str::<Json>(t)
                    .ok()
                    .and_then(|j| Bson::try_from(j).ok())
                {
                    return b;
                }
            }
            // A full timestamp with its zone (what the CSV export writes for dates); a bare
            // `2024-01-31` stays text.
            if t.len() >= 20
                && t.as_bytes()[10] == b'T'
                && (t.ends_with('Z') || t.get(19..).is_some_and(|z| z.contains(['+', '-'])))
            {
                if let Ok(d) = mongodb::bson::DateTime::parse_rfc3339_str(t) {
                    return Bson::DateTime(d);
                }
            }
            fallback()
        }
    }
}

fn is_plain_int(t: &str) -> bool {
    let d = t.strip_prefix('-').unwrap_or(t);
    !d.is_empty() && d.bytes().all(|b| b.is_ascii_digit()) && (d == "0" || !d.starts_with('0'))
}

/// A row that failed: line, reason, source fields, document.
type Failed = (u64, String, Vec<Option<String>>, Option<Document>);

/// A document of the file with where it came from.
struct Item {
    line: u64,
    doc: Document,
    /// Source fields, for the error file.
    raw: Vec<Option<String>>,
}

pub async fn import(client: Client, req: &MongoImport, job: &Arc<Job>) -> DbResult<Summary> {
    let started = Instant::now();
    let coll = client
        .database(&req.database)
        .collection::<Document>(&req.collection);
    let path = PathBuf::from(&req.file.path);
    let file_size = std::fs::metadata(&path).map(|m| m.len()).ok();
    job.update(true, |p| {
        p.stage = tr!(TRANSFER_IMPORTING_COLLECTION, collection = req.collection);
        p.total_bytes = if req.file.format == FileFormat::Xlsx {
            None
        } else {
            file_size
        };
    });
    let json = matches!(req.file.format, FileFormat::Json | FileFormat::Jsonl);
    if !json && req.mapping.is_empty() {
        return Err(DbError::query(trs!(TRANSFER_NO_COLUMNS_IMPORT))
            .with_hint(trs!(TRANSFER_PICK_LEAST_ONE_COLUMN_COLUMN)));
    }
    // Before the collection is emptied or written to.
    let mut spec = req.file.clone();
    let read_as = spec.settle_encoding(if json { &[] } else { &req.source_columns }, job).await?;
    if req.mode == Mode::Truncate {
        job.update(true, |p| {
            p.stage = tr!(TRANSFER_EMPTYING_COLLECTION, collection = req.collection)
        });
        coll.delete_many(doc! {}).await.map_err(map_err)?;
        job.update(true, |p| {
            p.stage = tr!(TRANSFER_IMPORTING_COLLECTION, collection = req.collection)
        });
    }

    // Reading thread.
    let (tx, mut rx) = mpsc::channel::<DbResult<Vec<Item>>>(2);
    let counter = Arc::new(AtomicU64::new(0));
    let mapping = req.mapping.clone();
    let null_text = req.null_text.clone().filter(|t| !t.is_empty());
    let dates = req.date_format;
    let names = req.source_columns.clone();
    let read_counter = counter.clone();
    let reader_job = job.clone();
    let reader = crate::i18n::spawn_blocking(move || {
        let mut batch: Vec<Item> = Vec::with_capacity(1000);
        let push = |item: Item, batch: &mut Vec<Item>| -> bool {
            batch.push(item);
            if batch.len() >= 1000 {
                let full = std::mem::replace(batch, Vec::with_capacity(1000));
                return tx.blocking_send(Ok(full)).is_ok();
            }
            true
        };
        let r = if json {
            read_documents(&spec, read_counter, &mut |line, doc| {
                !reader_job.is_cancelled()
                    && push(
                        Item {
                            line,
                            doc,
                            raw: Vec::new(),
                        },
                        &mut batch,
                    )
            })
        } else {
            let path = PathBuf::from(&spec.path);
            let mut json_names = names.clone();
            source::read_rows(
                &spec,
                &path,
                Some(read_counter),
                &mut |_, row| {
                    if reader_job.is_cancelled() {
                        return Ok(false);
                    }
                    let mut doc = Document::new();
                    for m in &mapping {
                        match row.values.get(m.source).cloned().flatten() {
                            None => {
                                doc.insert(m.target.clone(), Bson::Null);
                            }
                            Some(s) if null_text.as_deref() == Some(s.as_str()) => {
                                doc.insert(m.target.clone(), Bson::Null);
                            }
                            Some(s) => {
                                doc.insert(m.target.clone(), field_value(m.kind, &s, dates));
                            }
                        }
                    }
                    Ok(push(
                        Item {
                            line: row.line,
                            doc,
                            raw: row.values,
                        },
                        &mut batch,
                    ))
                },
                &mut json_names,
            )
        };
        match r {
            Ok(()) => {
                if !batch.is_empty() {
                    let _ = tx.blocking_send(Ok(batch));
                }
            }
            Err(e) => {
                let _ = tx.blocking_send(Err(e));
            }
        }
    });

    let mut summary = Summary::default();
    let mut inserted: Vec<Bson> = Vec::new();
    let mut errors: Option<ErrorFile> = None;
    let error_path = req
        .error_file
        .clone()
        .map(PathBuf::from)
        .unwrap_or_else(|| default_error_path(&path));
    let mut changed_in_place = 0u64;
    let outcome: DbResult<()> = async {
        while let Some(batch) = rx.recv().await {
            let mut batch = batch?;
            job.check()?;
            let mut failed: Vec<Failed> = Vec::new();
            if req.mode == Mode::Upsert {
                for item in batch {
                    job.check()?;
                    let r = match item.doc.get("_id").cloned() {
                        Some(id) => coll
                            .replace_one(doc! {"_id": id.clone()}, item.doc.clone())
                            .upsert(true)
                            .await
                            .map(|r| {
                                if r.upserted_id.is_some() {
                                    inserted.push(id);
                                } else {
                                    changed_in_place += 1;
                                }
                            }),
                        None => {
                            let mut d = item.doc.clone();
                            let id = Bson::ObjectId(ObjectId::new());
                            d.insert("_id", id.clone());
                            coll.insert_one(d).await.map(|_| inserted.push(id))
                        }
                    };
                    match r {
                        Ok(()) => summary.rows += 1,
                        Err(e) => {
                            failed.push((item.line, map_err(e).message, item.raw, Some(item.doc)))
                        }
                    }
                }
            } else {
                // Ids assigned here, so a rollback knows what to delete.
                let mut ids = Vec::with_capacity(batch.len());
                for item in &mut batch {
                    let id = match item.doc.get("_id") {
                        Some(id) => id.clone(),
                        None => {
                            let id = Bson::ObjectId(ObjectId::new());
                            item.doc.insert("_id", id.clone());
                            id
                        }
                    };
                    ids.push(id);
                }
                let docs: Vec<Document> = batch.iter().map(|i| i.doc.clone()).collect();
                let ordered = req.on_error == OnError::Rollback;
                let r = tokio::select! {
                    r = coll.insert_many(docs).ordered(ordered) => r,
                    _ = job.cancelled() => return Err(job::cancelled()),
                };
                match r {
                    Ok(_) => {
                        summary.rows += batch.len() as u64;
                        inserted.extend(ids);
                    }
                    Err(e) => {
                        let bad: Vec<(usize, String)> = match e.kind.as_ref() {
                            mongodb::error::ErrorKind::InsertMany(m) => m
                                .write_errors
                                .iter()
                                .flatten()
                                .map(|w| (w.index, w.message.clone()))
                                .collect(),
                            _ => return Err(map_err(e)),
                        };
                        if bad.is_empty() {
                            return Err(map_err(e));
                        }
                        let first_bad = bad.iter().map(|b| b.0).min().unwrap_or(0);
                        for (i, id) in ids.into_iter().enumerate() {
                            let failed_here = bad.iter().any(|b| b.0 == i);
                            // Ordered inserts stop at the first error.
                            let done = if ordered { i < first_bad } else { !failed_here };
                            if done {
                                inserted.push(id);
                                summary.rows += 1;
                            }
                        }
                        for (i, msg) in bad {
                            let item = &batch[i];
                            failed.push((item.line, msg, item.raw.clone(), Some(item.doc.clone())));
                        }
                    }
                }
            }
            if !failed.is_empty() {
                if req.on_error == OnError::Rollback {
                    let (line, msg, _, _) = &failed[0];
                    return Err(DbError::query(tr!(
                        TRANSFER_DOCUMENT_LINE_FAILED_IMPORT_MSG,
                        line,
                        msg
                    )));
                }
                let w = match errors.as_mut() {
                    Some(w) => w,
                    None => {
                        errors.insert(ErrorFile::create(&error_path, json, &req.source_columns)?)
                    }
                };
                for (line, msg, raw, doc) in &failed {
                    w.write(*line, msg, raw, doc.as_ref())?;
                }
                summary.skipped += failed.len() as u64;
            }
            let bytes = counter.load(Ordering::Relaxed);
            let (rows, skipped) = (summary.rows, summary.skipped);
            job.update(false, |p| {
                p.rows = rows;
                p.errors = skipped;
                p.bytes = bytes;
            });
        }
        job.check()
    }
    .await;
    drop(rx);
    let _ = reader.await;
    if let Some(w) = errors.take() {
        w.finish()?;
        summary.files.push(error_path.display().to_string());
        summary.notes.push(tr!(
            TRANSFER_SKIPPED_FAILED_IMPORT_WERE_SKIPPED,
            skipped = job::count(summary.skipped),
            error_path = error_path.display()
        ));
    }
    match outcome {
        Ok(()) => {
            summary.elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
            summary.notes.extend(read_as);
            if changed_in_place > 0 {
                summary.notes.push(tr!(
                    TRANSFER_CHANGED_PLACE_REPLACED_EXISTING_ONES,
                    changed_in_place = job::count(changed_in_place)
                ));
            }
            job.update(true, |p| {
                p.rows = summary.rows;
                p.errors = summary.skipped;
            });
            Ok(summary)
        }
        Err(e) => {
            // No transactions on a standalone server: take back what this import inserted.
            let mut undone = 0u64;
            for chunk in inserted.chunks(1000) {
                if let Ok(r) = coll
                    .delete_many(doc! {"_id": {"$in": chunk.to_vec()}})
                    .await
                {
                    undone += r.deleted_count;
                }
            }
            if summary.skipped > 0 {
                let _ = std::fs::remove_file(&error_path);
            }
            let mut hint = tr!(TRANSFER_DELETED_UNDONE_DOCUMENTS_INSERTED_TIME, undone);
            if changed_in_place > 0 {
                hint.push_str(&tr!(
                    TRANSFER_CHANGED_PLACE_DOCUMENTS_REPLACED_ID,
                    changed_in_place
                ));
            }
            if req.mode == Mode::Truncate {
                hint.push_str(trs!(TRANSFER_DOCUMENTS_EMPTIED_BEFORE_IMPORT_CANT));
            }
            Err(DbError {
                hint: Some(hint),
                ..e
            })
        }
    }
}

/// The import preview of a JSON / JSON Lines file going into MongoDB (1.17.0): read the way the
/// import reads it, so `{"$numberInt": "1"}` shows as `1` of type Int32, not as text.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DocPreview {
    /// Top-level fields in the order first seen.
    pub columns: Vec<DocColumn>,
    /// Relaxed Extended JSON of each field's value (`None`: the document hasn't it).
    pub rows: Vec<Vec<Option<String>>>,
    pub more: bool,
    /// The types cover every document of the file.
    pub sampled_all: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DocColumn {
    pub name: String,
    /// The BSON type of its values ("int32", "double", "date"…; "mixed" when they differ;
    /// "null" when there are only nulls).
    pub bson: String,
}

/// BSON type of a value, by the names the preview shows.
fn bson_name(v: &Bson) -> &'static str {
    match v {
        Bson::Double(_) => "double",
        Bson::String(_) => "string",
        Bson::Array(_) => "array",
        Bson::Document(_) => "object",
        Bson::Boolean(_) => "bool",
        Bson::Null | Bson::Undefined => "null",
        Bson::RegularExpression(_) => "regex",
        Bson::JavaScriptCode(_) | Bson::JavaScriptCodeWithScope(_) => "code",
        Bson::Int32(_) => "int32",
        Bson::Int64(_) => "int64",
        Bson::Timestamp(_) => "timestamp",
        Bson::Binary(b) if b.subtype == mongodb::bson::spec::BinarySubtype::Uuid => "uuid",
        Bson::Binary(_) => "binary",
        Bson::ObjectId(_) => "objectId",
        Bson::DateTime(_) => "date",
        Bson::Symbol(_) => "symbol",
        Bson::Decimal128(_) => "decimal",
        Bson::MaxKey => "maxKey",
        Bson::MinKey => "minKey",
        Bson::DbPointer(_) => "dbPointer",
    }
}

/// Reads the first `rows` documents for display and up to `sample` for the types.
pub fn preview_documents(spec: &FileSpec, rows: usize, sample: usize) -> DbResult<DocPreview> {
    let mut names: Vec<String> = Vec::new();
    let mut index: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    let mut types: Vec<Option<&'static str>> = Vec::new();
    let mut shown: Vec<Vec<(usize, String)>> = Vec::new();
    let mut seen = 0usize;
    read_documents(spec, Arc::new(AtomicU64::new(0)), &mut |_, d| {
        seen += 1;
        let mut cells = Vec::new();
        for (k, v) in &d {
            let i = *index.entry(k.clone()).or_insert_with(|| {
                names.push(k.clone());
                types.push(None);
                names.len() - 1
            });
            let t = bson_name(v);
            types[i] = match types[i] {
                None => Some(t),
                Some("null") => Some(t),
                Some(old) if old == t || t == "null" => Some(old),
                Some(_) => Some("mixed"),
            };
            if shown.len() < rows {
                cells.push((i, serde_json::to_string(&v.clone().into_relaxed_extjson()).unwrap_or_default()));
            }
        }
        if shown.len() < rows {
            shown.push(cells);
        }
        seen <= sample
    })?;
    let width = names.len();
    let rows_out = shown
        .into_iter()
        .map(|cells| {
            let mut r = vec![None; width];
            for (i, text) in cells {
                r[i] = Some(text);
            }
            r
        })
        .collect();
    Ok(DocPreview {
        columns: names
            .into_iter()
            .zip(types)
            .map(|(name, t)| DocColumn { name, bson: t.unwrap_or("null").to_owned() })
            .collect(),
        rows: rows_out,
        more: seen > rows,
        sampled_all: seen <= sample,
    })
}

/// Reads JSON / JSON Lines documents (Extended JSON understood). `f` returns whether to go on.
fn read_documents(
    spec: &FileSpec,
    counter: Arc<AtomicU64>,
    f: &mut dyn FnMut(u64, Document) -> bool,
) -> DbResult<()> {
    let path = Path::new(&spec.path);
    let enc = spec
        .encoding
        .as_deref()
        .and_then(encoding::by_label)
        .unwrap_or(encoding_rs::UTF_8);
    let file = File::open(path)
        .map_err(|e| DbError::query(tr!(TRANSFER_CANT_OPEN_PATH_E, path = path.display(), e)))?;
    let mut counting = Counting::new(file);
    counting.read = counter;
    let reader = BufReader::with_capacity(256 * 1024, DecodeReader::new(counting, enc));
    let to_doc = |v: Json, n: u64| -> DbResult<Document> {
        match Bson::try_from(v) {
            Ok(Bson::Document(d)) => Ok(d),
            Ok(_) => Err(DbError::query(tr!(TRANSFER_DOCUMENT_N_ISNT_JSON_OBJECT, n))),
            Err(e) => Err(DbError::query(tr!(
                TRANSFER_DOCUMENT_N_ISNT_VALID_EXTENDED,
                n,
                e
            ))),
        }
    };
    if spec.format == FileFormat::Jsonl {
        let mut n = 0u64;
        for line in reader.lines() {
            let line = line.map_err(|e| DbError::query(tr!(TRANSFER_COULDNT_READ_FILE_E, e)))?;
            if line.trim().is_empty() {
                continue;
            }
            n += 1;
            let v: Json = serde_json::from_str(&line)
                .map_err(|e| DbError::query(tr!(TRANSFER_LINE_N_ISNT_JSON_E, n, e)))?;
            if !f(n, to_doc(v, n)?) {
                break;
            }
        }
        return Ok(());
    }
    // Arrays element by element (constant memory); a single object counts as one document.
    use serde::de::{DeserializeSeed, SeqAccess, Visitor};
    struct Seq<'a>(&'a mut dyn FnMut(Json) -> Result<bool, String>);
    impl<'de> DeserializeSeed<'de> for Seq<'_> {
        type Value = ();
        fn deserialize<D: serde::Deserializer<'de>>(self, d: D) -> Result<(), D::Error> {
            d.deserialize_seq(self)
        }
    }
    impl<'de> Visitor<'de> for Seq<'_> {
        type Value = ();
        fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            f.write_str(trs!(TRANSFER_ARRAY_DOCUMENTS))
        }
        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<(), A::Error> {
            while let Some(v) = seq.next_element::<Json>()? {
                match (self.0)(v) {
                    Ok(true) => {}
                    Ok(false) => return Err(serde::de::Error::custom("\u{0}stop")),
                    Err(e) => return Err(serde::de::Error::custom(e)),
                }
            }
            Ok(())
        }
    }
    let mut n = 0u64;
    let mut cb = |v: Json| -> Result<bool, String> {
        n += 1;
        let d = to_doc(v, n).map_err(|e| e.message)?;
        Ok(f(n, d))
    };
    let mut de = serde_json::Deserializer::from_reader(reader);
    match Seq(&mut cb).deserialize(&mut de) {
        Ok(()) => Ok(()),
        Err(e) if e.to_string().starts_with('\u{0}') => Ok(()),
        Err(e) => Err(DbError::query(tr!(TRANSFER_JSON_FILE_FORMAT_WRONG_E, e))
            .with_hint(trs!(TRANSFER_SUPPORTS_ARRAY_DOCUMENTS_ONE_DOCUMENT))),
    }
}

/// Failed documents / rows with the reason (CSV, UTF-8 with BOM).
struct ErrorFile {
    w: CsvWriter<BufWriter<File>>,
    path: PathBuf,
    json: bool,
    width: usize,
}

impl ErrorFile {
    fn create(path: &Path, json: bool, names: &[String]) -> DbResult<Self> {
        let f = File::create(path).map_err(|e| {
            DbError::query(tr!(
                TRANSFER_CANT_CREATE_ERROR_FILE_PATH,
                path = path.display(),
                e
            ))
        })?;
        let mut w = CsvWriter::new(
            BufWriter::new(f),
            CsvOptions {
                bom: true,
                ..CsvOptions::default()
            },
        )
        .map_err(|e| DbError::query(e.to_string()))?;
        let mut cols: Vec<XColumn> = if json {
            vec![XColumn::new(
                DbKind::Sqlite,
                trs!(TRANSFER_DOCUMENT),
                "TEXT",
            )]
        } else {
            names
                .iter()
                .map(|n| XColumn::new(DbKind::Sqlite, n.clone(), "TEXT"))
                .collect()
        };
        cols.push(XColumn::new(DbKind::Sqlite, trs!(TRANSFER_LINE), "INTEGER"));
        cols.push(XColumn::new(DbKind::Sqlite, trs!(TRANSFER_ERROR), "TEXT"));
        w.write_header(&cols)
            .map_err(|e| DbError::query(e.to_string()))?;
        Ok(Self {
            w,
            path: path.to_owned(),
            json,
            width: names.len(),
        })
    }

    fn write(
        &mut self,
        line: u64,
        msg: &str,
        raw: &[Option<String>],
        doc: Option<&Document>,
    ) -> DbResult<()> {
        let mut values: Vec<XValue> = if self.json {
            let text = doc
                .map(|d| {
                    serde_json::to_string(&Bson::Document(d.clone()).into_relaxed_extjson())
                        .unwrap_or_default()
                })
                .unwrap_or_default();
            vec![XValue::Text(text)]
        } else {
            (0..self.width)
                .map(|i| {
                    raw.get(i)
                        .cloned()
                        .flatten()
                        .map(XValue::Text)
                        .unwrap_or(XValue::Null)
                })
                .collect()
        };
        values.push(XValue::Int(line as i64));
        values.push(XValue::Text(msg.to_owned()));
        self.w.write_row(&values).map_err(|e| {
            DbError::query(tr!(
                TRANSFER_COULDNT_WRITE_ERROR_FILE_PATH,
                path = self.path.display(),
                e
            ))
        })
    }

    fn finish(self) -> DbResult<()> {
        let path = self.path.clone();
        self.w.into_inner().flush().map_err(|e| {
            DbError::query(tr!(
                TRANSFER_COULDNT_WRITE_ERROR_FILE_PATH,
                path = path.display(),
                e
            ))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 1.17.0: JSON into MongoDB is previewed as the import reads it, Extended JSON understood.
    #[test]
    fn document_preview_reads_extended_json() {
        let dir = std::env::temp_dir().join(format!("dbclient-docpv-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("客户 😀.json");
        std::fs::write(
            &p,
            r#"[{"_id":{"$numberInt":"1"},"名字":"客户1","n":1.5,"嵌套":{"分数":{"$numberInt":"0"},"时间":{"$date":"2026-01-01T00:00:00Z"}},"big":{"$numberLong":"9007199254740993"}},
               {"_id":{"$numberInt":"2"},"名字":"客户2","n":3,"嵌套":null,"extra":"x"}]"#,
        )
        .unwrap();
        let spec = FileSpec {
            path: p.display().to_string(),
            format: FileFormat::Json,
            encoding: None,
            encoding_auto: false,
            encoding_seen: false,
            delimiter: None,
            quote: None,
            header: true,
            sheet: None,
        };
        let pv = preview_documents(&spec, 50, 1000).unwrap();
        let cols: Vec<(&str, &str)> = pv.columns.iter().map(|c| (c.name.as_str(), c.bson.as_str())).collect();
        // `n` is 1.5 then 3: Double then Int32, as the import stores them.
        assert_eq!(
            cols,
            [("_id", "int32"), ("名字", "string"), ("n", "mixed"), ("嵌套", "object"), ("big", "int64"), ("extra", "string")]
        );
        assert_eq!(pv.rows[0][0].as_deref(), Some("1"));
        assert_eq!(pv.rows[0][1].as_deref(), Some("\"客户1\""));
        assert_eq!(pv.rows[0][4].as_deref(), Some("9007199254740993"));
        assert_eq!(pv.rows[1][3].as_deref(), Some("null"));
        assert_eq!(pv.rows[0][5], None);
        assert!(pv.rows[0][3].as_deref().unwrap().contains(r#"{"$date":"2026-01-01T00:00:00Z"}"#));
        assert!(!pv.more && pv.sampled_all);
        // Only the first rows are shown; the types still come from the sample.
        let pv = preview_documents(&spec, 1, 1000).unwrap();
        assert_eq!(pv.rows.len(), 1);
        assert!(pv.more);
        assert_eq!(pv.columns.len(), 6);
        // A document that isn't Extended JSON fails here as it would in the import.
        std::fs::write(&p, r#"[{"a":{"$numberInt":"x"}}]"#).unwrap();
        assert!(preview_documents(&spec, 50, 1000).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn field_values() {
        assert_eq!(
            field_value(FieldKind::Auto, "42", DateFormat::Auto),
            Bson::Int32(42)
        );
        assert_eq!(
            field_value(FieldKind::Auto, "9223372036854775807", DateFormat::Auto),
            Bson::Int64(i64::MAX)
        );
        assert_eq!(
            field_value(FieldKind::Auto, "007", DateFormat::Auto),
            Bson::String("007".into())
        );
        assert_eq!(
            field_value(
                FieldKind::Auto,
                "2024-02-29T13:45:30.123Z",
                DateFormat::Auto
            ),
            Bson::DateTime(mongodb::bson::DateTime::from_millis(1709214330123))
        );
        assert_eq!(
            field_value(FieldKind::Auto, "2024-02-29", DateFormat::Auto),
            Bson::String("2024-02-29".into())
        );
        assert_eq!(
            field_value(
                FieldKind::Auto,
                "2024-02-29T13:45:30ZZ中文",
                DateFormat::Auto
            ),
            Bson::String("2024-02-29T13:45:30ZZ中文".into())
        );
        assert_eq!(
            field_value(FieldKind::Auto, "1.5", DateFormat::Auto),
            Bson::Double(1.5)
        );
        assert_eq!(
            field_value(FieldKind::Auto, "true", DateFormat::Auto),
            Bson::Boolean(true)
        );
        assert_eq!(
            field_value(FieldKind::Auto, "中文", DateFormat::Auto),
            Bson::String("中文".into())
        );
        assert!(matches!(
            field_value(FieldKind::Auto, "{\"a\": [1]}", DateFormat::Auto),
            Bson::Document(_)
        ));
        assert_eq!(
            field_value(FieldKind::String, "42", DateFormat::Auto),
            Bson::String("42".into())
        );
        assert!(matches!(
            field_value(FieldKind::Date, "2024-01-02 03:04:05", DateFormat::Auto),
            Bson::DateTime(_)
        ));
        assert!(matches!(
            field_value(
                FieldKind::Decimal,
                "12345678901234567890.123456789",
                DateFormat::Auto
            ),
            Bson::Decimal128(_)
        ));
        assert_eq!(
            field_value(FieldKind::Int, "x", DateFormat::Auto),
            Bson::String("x".into())
        );
    }

    #[test]
    fn csv_cells() {
        assert_eq!(cell(Some(&Bson::Int64(i64::MAX))), XValue::Int(i64::MAX));
        assert_eq!(cell(None), XValue::Null);
        assert_eq!(
            cell(Some(&Bson::Document(doc! {"a": 1}))),
            XValue::Json("{\"a\":1}".into())
        );
    }
}
