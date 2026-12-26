//! Editing documents in place (collection pages and `find` results).
//!
//! The UI sends each edited document as it was loaded and as it is now (both Extended
//! JSON). [`plan`] compares them and builds one guarded command per document:
//!
//! - `updateOne({_id, <changed path>: <value as loaded>…}, {$set: {…}, $unset: {…}})`: only
//!   the paths that changed, down into nested documents and same-length arrays. The filter
//!   also holds each changed path's value as loaded, so a document someone else changed in
//!   the meantime matches nothing (a conflict) instead of being overwritten. `force` drops
//!   those conditions (only `_id` is left).
//! - `insertOne(doc)`, `deleteOne({_id})`.
//!
//! [`apply`] runs them one after another (MongoDB has no transaction here): each must
//! affect exactly one document, the first that does not stops the save, and the error says
//! which ones were already applied. The readable text of a command is mongo-shell syntax
//! that this app's own query tab can run again (`NumberLong(…)`, `ISODate(…)`…).

use std::collections::HashMap;
use std::time::Instant;

use futures_util::TryStreamExt;
use mongodb::bson::{doc, spec::BinarySubtype, Bson, Document};
use mongodb::Client;
use serde::{Deserialize, Serialize};

use super::shell::parse_document;
use super::{doc_text, map_err, parse_err};
use crate::edit::Op;
use crate::error::{DbError, DbResult};

/// Documents read back after a save, at most.
const REREAD_LIMIT: usize = 500;

/// One pending change of the grid.
#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "op", rename_all = "camelCase")]
pub enum DocChange {
    /// `original`: the document as loaded; `edited`: as it should be now.
    #[serde(rename_all = "camelCase")]
    Update {
        original: String,
        edited: String,
        /// Overwrite even if the document changed since it was loaded.
        #[serde(default)]
        force: bool,
    },
    Insert {
        doc: String,
    },
    /// `original`: the document as loaded (its `_id` finds it).
    Delete {
        original: String,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub enum Command {
    Update {
        filter: Document,
        id: Bson,
        update: Document,
    },
    Insert {
        doc: Document,
    },
    Delete {
        filter: Document,
        id: Bson,
    },
}

#[derive(Debug, Clone)]
pub struct DocCommand {
    pub op: Op,
    /// Index of the change it comes from.
    pub change: usize,
    pub command: Command,
    /// mongo-shell text of the command (preview, history).
    pub readable: String,
}

/// What one applied command left behind.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Applied {
    pub change: usize,
    pub op: Op,
    /// The document as it is now, read back (updates and inserts; `None` when it could not
    /// be read back or for deletes).
    pub doc: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DocSaveOutcome {
    pub applied: Vec<Applied>,
    pub statements: usize,
    pub elapsed_ms: f64,
}

/// An error about change `change` (the UI points at its row).
fn about(e: DbError, change: usize) -> DbError {
    e.add_data(serde_json::json!({ "change": change }))
}

fn parse_doc(text: &str, what: &str, change: usize) -> DbResult<Document> {
    parse_document(text, what).map_err(|e| about(parse_err(e), change))
}

/// `db.<collection>` or `db.getCollection("…")`.
pub fn collection_ref(name: &str) -> String {
    if is_ident(name) {
        format!("db.{name}")
    } else {
        format!("db.getCollection({})", quote(name))
    }
}

/// Builds the commands of a save. Updates that change nothing are left out.
pub fn plan(collection: &str, changes: &[DocChange]) -> DbResult<Vec<DocCommand>> {
    let target = collection_ref(collection);
    let mut out = Vec::new();
    for (i, ch) in changes.iter().enumerate() {
        match ch {
            DocChange::Update {
                original,
                edited,
                force,
            } => {
                let orig = parse_doc(original, trs!(DRIVERS_ORIGINAL_DOCUMENT), i)?;
                let edited = parse_doc(edited, trs!(DRIVERS_DOCUMENT), i)?;
                let Some(id) = orig.get("_id").cloned() else {
                    return Err(about(
                        DbError::query(trs!(DRIVERS_DOCUMENT_HAS_NO_ID_SO_CANT)),
                        i,
                    ));
                };
                match edited.get("_id") {
                    Some(e) if same(e, &id) => {}
                    _ => {
                        return Err(about(
                            DbError::query(trs!(DRIVERS_ID_CANT_CHANGED_DELETED))
                                .with_hint(trs!(DRIVERS_CHANGE_ID_COPY_DOCUMENT_CHANGE)),
                            i,
                        ))
                    }
                }
                let d = diff(&orig, &edited).map_err(|m| about(DbError::query(m), i))?;
                if d.set.is_empty() && d.unset.is_empty() {
                    continue;
                }
                let mut filter = doc! { "_id": id.clone() };
                if !force {
                    for (path, old) in &d.guard {
                        guard_into(&mut filter, path, old.as_ref());
                    }
                }
                let mut update = Document::new();
                if !d.set.is_empty() {
                    update.insert("$set", d.set);
                }
                if !d.unset.is_empty() {
                    update.insert("$unset", d.unset);
                }
                let readable = format!(
                    "{target}.updateOne({}, {})",
                    shell_text(&Bson::Document(filter.clone())),
                    shell_text(&Bson::Document(update.clone()))
                );
                out.push(DocCommand {
                    op: Op::Update,
                    change: i,
                    command: Command::Update { filter, id, update },
                    readable,
                });
            }
            DocChange::Insert { doc } => {
                let d = parse_doc(doc, trs!(DRIVERS_DOCUMENT), i)?;
                let readable = format!(
                    "{target}.insertOne({})",
                    shell_text(&Bson::Document(d.clone()))
                );
                out.push(DocCommand {
                    op: Op::Insert,
                    change: i,
                    command: Command::Insert { doc: d },
                    readable,
                });
            }
            DocChange::Delete { original } => {
                let orig = parse_doc(original, trs!(DRIVERS_ORIGINAL_DOCUMENT), i)?;
                let Some(id) = orig.get("_id").cloned() else {
                    return Err(about(
                        DbError::query(trs!(DRIVERS_DOCUMENT_HAS_NO_ID_SO)),
                        i,
                    ));
                };
                let filter = doc! { "_id": id.clone() };
                let readable = format!(
                    "{target}.deleteOne({})",
                    shell_text(&Bson::Document(filter.clone()))
                );
                out.push(DocCommand {
                    op: Op::Delete,
                    change: i,
                    command: Command::Delete { filter, id },
                    readable,
                });
            }
        }
    }
    Ok(out)
}

/// The changed paths between two versions of a document.
#[derive(Debug, Default, PartialEq)]
pub struct Diff {
    pub set: Document,
    /// `{path: ""}` for each removed field.
    pub unset: Document,
    /// Each changed path with its value as loaded (`None`: the field was not there).
    pub guard: Vec<(String, Option<Bson>)>,
}

/// Paths can only address keys without `.` that do not start with `$`.
fn plain_key(k: &str) -> bool {
    !k.is_empty() && !k.contains('.') && !k.starts_with('$')
}

pub fn diff(orig: &Document, edited: &Document) -> Result<Diff, String> {
    let mut d = Diff::default();
    diff_docs(orig, edited, "", &mut d)?;
    Ok(d)
}

fn join(prefix: &str, key: &str) -> String {
    if prefix.is_empty() {
        key.to_owned()
    } else {
        format!("{prefix}.{key}")
    }
}

fn diff_docs(orig: &Document, edited: &Document, prefix: &str, d: &mut Diff) -> Result<(), String> {
    let bad = |k: &str| tr!(DRIVERS_FIELD_NAME_FIELD_CONTAINS_STARTS, field = quote(k));
    for (k, ov) in orig {
        match edited.get(k) {
            None => {
                if !plain_key(k) {
                    return Err(bad(k));
                }
                let path = join(prefix, k);
                d.unset.insert(path.clone(), "");
                d.guard.push((path, Some(ov.clone())));
            }
            Some(ev) if !same(ov, ev) => {
                if !plain_key(k) {
                    return Err(bad(k));
                }
                changed(&join(prefix, k), ov, ev, d)?;
            }
            Some(_) => {}
        }
    }
    for (k, ev) in edited {
        if orig.contains_key(k) {
            continue;
        }
        if !plain_key(k) {
            return Err(bad(k));
        }
        let path = join(prefix, k);
        d.set.insert(path.clone(), ev.clone());
        d.guard.push((path, None));
    }
    Ok(())
}

/// `path` changed from `ov` to `ev`: go down into documents and same-length arrays whose
/// keys can be addressed, else set the whole value.
fn changed(path: &str, ov: &Bson, ev: &Bson, d: &mut Diff) -> Result<(), String> {
    match (ov, ev) {
        (Bson::Document(o), Bson::Document(e))
            if !o.is_empty()
                && !e.is_empty()
                && o.keys().chain(e.keys()).all(|k| plain_key(k))
                && !o.keys().any(|k| k.bytes().all(|b| b.is_ascii_digit())) =>
        {
            diff_docs(o, e, path, d)
        }
        (Bson::Array(o), Bson::Array(e)) if !o.is_empty() && o.len() == e.len() => {
            for (i, (oi, ei)) in o.iter().zip(e).enumerate() {
                if !same(oi, ei) {
                    changed(&format!("{path}.{i}"), oi, ei, d)?;
                }
            }
            Ok(())
        }
        _ => {
            d.set.insert(path.to_owned(), ev.clone());
            d.guard.push((path.to_owned(), Some(ov.clone())));
            Ok(())
        }
    }
}

/// Same value and same BSON type. Key order of documents counts (MongoDB compares
/// embedded documents field by field, in order); NaN equals NaN.
pub fn same(a: &Bson, b: &Bson) -> bool {
    match (a, b) {
        (Bson::Double(x), Bson::Double(y)) => {
            x.to_bits() == y.to_bits() || (x.is_nan() && y.is_nan())
        }
        (Bson::Document(x), Bson::Document(y)) => {
            x.len() == y.len()
                && x.iter()
                    .zip(y.iter())
                    .all(|((ka, va), (kb, vb))| ka == kb && same(va, vb))
        }
        (Bson::Array(x), Bson::Array(y)) => {
            x.len() == y.len() && x.iter().zip(y).all(|(p, q)| same(p, q))
        }
        _ => a == b,
    }
}

/// The numeric BSON types, by their `$type` alias. MongoDB compares numbers by value across
/// these types (`{n: NumberLong(5)}` matches an Int32 5 and a Double 5.0), so an equality
/// guard alone misses a change of type only.
fn number_type(v: &Bson) -> Option<&'static str> {
    match v {
        Bson::Int32(_) => Some("int"),
        Bson::Int64(_) => Some("long"),
        Bson::Double(_) => Some("double"),
        Bson::Decimal128(_) => Some("decimal"),
        _ => None,
    }
}

/// At most this many extra `$type` conditions for the numbers inside one guarded document /
/// array (a huge array keeps the value condition, which still catches changed values).
const MAX_TYPE_GUARDS: usize = 256;

/// Adds the filter conditions that `path` still holds its value as loaded: the value itself
/// and, for numbers, the BSON type (also for numbers inside a document or array that is
/// guarded as a whole, each by its own path).
fn guard_into(filter: &mut Document, path: &str, old: Option<&Bson>) {
    let cond = match old {
        None => Bson::Document(doc! { "$exists": false }),
        // `{a: null}` would also match a missing field.
        Some(Bson::Null) => Bson::Document(doc! { "$type": "null" }),
        // A regex would be a pattern match, a `$…` document an operator: compare with $eq.
        Some(v @ Bson::RegularExpression(_)) => Bson::Document(doc! { "$eq": v.clone() }),
        Some(v @ Bson::Document(d)) if d.keys().next().is_some_and(|k| k.starts_with('$')) => {
            Bson::Document(doc! { "$eq": v.clone() })
        }
        Some(v) => match number_type(v) {
            Some(t) => Bson::Document(doc! { "$eq": v.clone(), "$type": t }),
            None => v.clone(),
        },
    };
    filter.insert(path.to_owned(), cond);
    if let Some(v @ (Bson::Document(_) | Bson::Array(_))) = old {
        let mut extra = Vec::new();
        if inner_number_types(v, path, &mut extra) {
            for (p, t) in extra {
                filter.insert(p, doc! { "$type": t });
            }
        }
    }
}

/// The paths and types of the numbers inside a document / array. `false` when some number
/// cannot be addressed by a path (a key with `.` or `$`, a document key that is all digits
/// and so would also select an array element) or there are too many: then only the value
/// condition is used.
fn inner_number_types(v: &Bson, path: &str, out: &mut Vec<(String, &'static str)>) -> bool {
    match v {
        Bson::Document(d) => d.iter().all(|(k, x)| {
            if !needs_type_guard(x) {
                return true;
            }
            plain_key(k)
                && !k.bytes().all(|b| b.is_ascii_digit())
                && inner_number_types(x, &join(path, k), out)
        }),
        Bson::Array(a) => a.iter().enumerate().all(|(i, x)| {
            !needs_type_guard(x) || inner_number_types(x, &format!("{path}.{i}"), out)
        }),
        _ => match number_type(v) {
            Some(t) => {
                out.push((path.to_owned(), t));
                out.len() <= MAX_TYPE_GUARDS
            }
            None => true,
        },
    }
}

fn needs_type_guard(v: &Bson) -> bool {
    match v {
        Bson::Document(d) => d.values().any(needs_type_guard),
        Bson::Array(a) => a.iter().any(needs_type_guard),
        _ => number_type(v).is_some(),
    }
}

// ---- Which results can be edited ------------------------------------------------------

/// Aggregation stages that pass documents through unchanged (they only pick and order them).
const PASS_THROUGH: [&str; 5] = ["$match", "$sort", "$limit", "$skip", "$sample"];

/// A projection that only includes or excludes fields (`{a: 1, "b.c": 0}`): the fields shown
/// are stored as shown. `$slice`, `$elemMatch`, `"arr.$"` and expressions are not.
pub fn plain_projection(p: &serde_json::Map<String, serde_json::Value>) -> Result<(), String> {
    for (k, v) in p {
        let flag = v.is_boolean() || v.as_f64().is_some_and(|n| n == 0.0 || n == 1.0);
        if !flag || k.contains('$') {
            return Err(tr!(
                DRIVERS_FIELD_PROJECTION_CHANGES_FIELD_VALUES,
                field = key_text(k)
            ));
        }
    }
    Ok(())
}

/// Whether the documents of `db.coll.<method>(args).<chain>` are the collection's documents
/// as stored (so they can be edited by `_id`), else why not.
pub fn result_editable(
    method: &str,
    args: &[serde_json::Value],
    chain: &[super::shell::Call],
) -> Result<(), String> {
    match method {
        "find" => {
            let projections = args.get(1).into_iter().chain(
                chain
                    .iter()
                    .filter(|c| c.name == "projection" || c.name == "project")
                    .filter_map(|c| c.args.first()),
            );
            for p in projections {
                match p {
                    serde_json::Value::Object(m) => plain_projection(m)?,
                    _ => return Err(trs!(DRIVERS_PROJECTION_ISNT_DOCUMENT_SO_RESULT).into()),
                }
            }
            Ok(())
        }
        "aggregate" => {
            let Some(serde_json::Value::Array(stages)) = args.first() else {
                return Err(trs!(DRIVERS_AGGREGATE_RESULTS_READ_ONLY).into());
            };
            for st in stages {
                let name = st
                    .as_object()
                    .and_then(|o| o.keys().next())
                    .map(String::as_str)
                    .unwrap_or("?");
                if !PASS_THROUGH.contains(&name) {
                    return Err(tr!(DRIVERS_NAME_CHANGES_DOCUMENTS_SO_THEY, name));
                }
            }
            Ok(())
        }
        _ => Err(trs!(DRIVERS_THESE_ARENT_DOCUMENTS_COLLECTION_READ).into()),
    }
}

// ---- Shell text --------------------------------------------------------------------------

fn is_ident(s: &str) -> bool {
    let mut c = s.chars();
    matches!(c.next(), Some(f) if f.is_ascii_alphabetic() || f == '_' || f == '$')
        && c.all(|x| x.is_ascii_alphanumeric() || x == '_' || x == '$')
}

fn quote(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_default()
}

fn key_text(k: &str) -> String {
    if is_ident(k) {
        k.to_owned()
    } else {
        quote(k)
    }
}

/// mongo-shell text of a value; parsing it back (`shell::parse_value`) gives the same BSON.
pub fn shell_text(b: &Bson) -> String {
    let mut out = String::new();
    write_shell(b, &mut out);
    out
}

fn write_shell(b: &Bson, out: &mut String) {
    match b {
        Bson::Document(d) => {
            if d.is_empty() {
                out.push_str("{}");
                return;
            }
            out.push_str("{ ");
            for (i, (k, v)) in d.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                out.push_str(&key_text(k));
                out.push_str(": ");
                write_shell(v, out);
            }
            out.push_str(" }");
        }
        Bson::Array(a) => {
            out.push('[');
            for (i, v) in a.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                write_shell(v, out);
            }
            out.push(']');
        }
        Bson::String(s) => out.push_str(&quote(s)),
        Bson::Boolean(v) => out.push_str(if *v { "true" } else { "false" }),
        Bson::Null => out.push_str("null"),
        Bson::Int32(n) => out.push_str(&n.to_string()),
        Bson::Int64(n) => out.push_str(&format!("NumberLong({n})")),
        Bson::Double(f) => {
            if f.is_nan() {
                out.push_str("NaN");
            } else if f.is_infinite() {
                out.push_str(if *f > 0.0 { "Infinity" } else { "-Infinity" });
            } else {
                // Debug keeps the `.0` of whole numbers (so it reads back as a double).
                out.push_str(&format!("{f:?}"));
            }
        }
        Bson::Decimal128(d) => out.push_str(&format!("NumberDecimal({})", quote(&d.to_string()))),
        Bson::ObjectId(o) => out.push_str(&format!("ObjectId(\"{}\")", o.to_hex())),
        Bson::DateTime(t) => {
            // Years 1970–9999 as ISO text with milliseconds, others as milliseconds.
            let ms = t.timestamp_millis();
            let whole = (0..=253_402_300_799_999)
                .contains(&ms)
                .then(|| {
                    mongodb::bson::DateTime::from_millis(ms - ms % 1000)
                        .try_to_rfc3339_string()
                        .ok()
                })
                .flatten();
            match whole {
                Some(s) => out.push_str(&format!(
                    "ISODate(\"{}.{:03}Z\")",
                    s.trim_end_matches('Z'),
                    ms % 1000
                )),
                None => out.push_str(&format!("ISODate({ms})")),
            }
        }
        Bson::Binary(bin) => {
            if bin.subtype == BinarySubtype::Uuid && bin.bytes.len() == 16 {
                let u = uuid::Uuid::from_slice(&bin.bytes).unwrap_or_default();
                out.push_str(&format!("UUID(\"{}\")", u.hyphenated()));
            } else {
                let json = b.clone().into_relaxed_extjson();
                let b64 = json["$binary"]["base64"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned();
                out.push_str(&format!("BinData({}, \"{b64}\")", u8::from(bin.subtype)));
            }
        }
        Bson::Timestamp(t) => out.push_str(&format!(
            "Timestamp({{ t: {}, i: {} }})",
            t.time, t.increment
        )),
        Bson::RegularExpression(r) => {
            if r.pattern.contains('/') || r.pattern.contains('\n') || r.pattern.is_empty() {
                out.push_str(&format!(
                    "RegExp({}, {})",
                    quote(&r.pattern),
                    quote(&r.options)
                ));
            } else {
                out.push_str(&format!("/{}/{}", r.pattern, r.options));
            }
        }
        Bson::MinKey => out.push_str("MinKey()"),
        Bson::MaxKey => out.push_str("MaxKey()"),
        // Rare types: canonical Extended JSON, which the parser reads as well.
        other => out.push_str(&other.clone().into_canonical_extjson().to_string()),
    }
}

// ---- Running ------------------------------------------------------------------------------

/// Canonical text of an `_id`, to match documents read back.
fn id_key(id: &Bson) -> String {
    id.clone().into_canonical_extjson().to_string()
}

/// The error of a command that did not affect exactly one document.
fn not_one(cmd: &DocCommand, exists: bool) -> DbError {
    let (message, hint, code) = match (cmd.op, exists) {
        (Op::Update, true) => (
            trs!(DRIVERS_DOCUMENT_WAS_CHANGED_AFTER_OPENED),
            trs!(DRIVERS_CLICK_REFRESH_DROP_CHANGES_DOCUMENT),
            "DOC_CONFLICT",
        ),
        (Op::Update, false) => (
            trs!(DRIVERS_DOCUMENT_NO_LONGER_EXISTS_MAY),
            trs!(DRIVERS_RIGHT_CLICK_ROW_CHOOSE_REVERT_CHANGES),
            "DOC_GONE",
        ),
        _ => (
            trs!(DRIVERS_DOCUMENT_DELETE_NO_LONGER_EXISTS),
            trs!(DRIVERS_RIGHT_CLICK_ROW_CHOOSE_REVERT),
            "DOC_GONE",
        ),
    };
    DbError::query(message).with_hint(hint).with_code(code)
}

/// Runs `cmds` in order on `db.collection`. `record` is told about each command (history).
/// The first failure stops the rest; its error has `data: {change, statement, conflict,
/// applied}` (`applied`: what already took effect, with the documents read back).
pub async fn apply(
    client: &Client,
    db: &str,
    collection: &str,
    cmds: &[DocCommand],
    mut record: impl FnMut(&DocCommand, f64, Option<u64>, Option<&str>),
) -> DbResult<DocSaveOutcome> {
    let started = Instant::now();
    let coll = client.database(db).collection::<Document>(collection);
    // `_id` of the documents to read back, per applied command.
    let mut done: Vec<(usize, Option<Bson>)> = Vec::new();
    for (i, cmd) in cmds.iter().enumerate() {
        let t = Instant::now();
        let result: DbResult<(u64, Option<Bson>)> = match &cmd.command {
            Command::Update { filter, id, update } => {
                match coll.update_one(filter.clone(), update.clone()).await {
                    Ok(r) if r.matched_count == 1 => Ok((1, Some(id.clone()))),
                    Ok(_) => {
                        let exists = coll
                            .find_one(doc! { "_id": id.clone() })
                            .projection(doc! { "_id": 1 })
                            .await
                            .map_err(map_err)?
                            .is_some();
                        Err(not_one(cmd, exists))
                    }
                    Err(e) => Err(map_err(e)),
                }
            }
            Command::Insert { doc } => coll
                .insert_one(doc.clone())
                .await
                .map(|r| (1, Some(r.inserted_id)))
                .map_err(map_err),
            Command::Delete { filter, .. } => match coll.delete_one(filter.clone()).await {
                Ok(r) if r.deleted_count == 1 => Ok((1, None)),
                Ok(_) => Err(not_one(cmd, false)),
                Err(e) => Err(map_err(e)),
            },
        };
        let elapsed = t.elapsed().as_secs_f64() * 1000.0;
        match result {
            Ok((n, id)) => {
                record(cmd, elapsed, Some(n), None);
                done.push((i, id));
            }
            Err(e) => {
                record(cmd, elapsed, None, Some(&e.message));
                let applied = reread(&coll, cmds, &done).await;
                let conflict = e.code.as_deref() == Some("DOC_CONFLICT");
                return Err(e.add_data(serde_json::json!({
                    "change": cmd.change,
                    "statement": cmd.readable,
                    "conflict": conflict,
                    "applied": applied,
                })));
            }
        }
    }
    let applied = reread(&coll, cmds, &done).await;
    Ok(DocSaveOutcome {
        applied,
        statements: cmds.len(),
        elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
    })
}

/// The applied commands with their documents as they are now (one `find` by `_id`).
async fn reread(
    coll: &mongodb::Collection<Document>,
    cmds: &[DocCommand],
    done: &[(usize, Option<Bson>)],
) -> Vec<Applied> {
    let ids: Vec<Bson> = done
        .iter()
        .filter_map(|(_, id)| id.clone())
        .take(REREAD_LIMIT)
        .collect();
    let mut found: HashMap<String, String> = HashMap::new();
    if !ids.is_empty() {
        let read = async {
            let docs: Vec<Document> = coll
                .find(doc! { "_id": { "$in": ids } })
                .await?
                .try_collect()
                .await?;
            Ok::<_, mongodb::error::Error>(docs)
        };
        if let Ok(docs) = read.await {
            for d in docs {
                if let Some(id) = d.get("_id") {
                    found.insert(id_key(id), doc_text(&d));
                }
            }
        }
    }
    done.iter()
        .map(|(i, id)| Applied {
            change: cmds[*i].change,
            op: cmds[*i].op,
            doc: id.as_ref().and_then(|id| found.get(&id_key(id)).cloned()),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::drivers::mongodb::shell::{parse_statement, parse_value, Statement};
    use mongodb::bson::{oid::ObjectId, Binary, Decimal128, Regex, Timestamp};

    fn d(text: &str) -> Document {
        parse_document(text, "t").unwrap()
    }

    fn samples() -> Document {
        doc! {
            "_id": ObjectId::parse_str("64b7f0c2a1b2c3d4e5f60718").unwrap(),
            "s": "文本 \"quoted\"\n",
            "i32": 5i32,
            "i64": 9007199254740993i64,
            "small64": 7i64,
            "dbl": 10.0,
            "frac": 0.1,
            "big": 1e20,
            "neg0": -0.0,
            "nan": f64::NAN,
            "inf": f64::NEG_INFINITY,
            "dec": "19.990".parse::<Decimal128>().unwrap(),
            "at": mongodb::bson::DateTime::from_millis(1_700_000_000_123),
            "old": mongodb::bson::DateTime::from_millis(-62_198_755_200_000),
            "bin": Binary { subtype: BinarySubtype::Generic, bytes: vec![0, 1, 2, 255] },
            "uuid": Binary { subtype: BinarySubtype::Uuid, bytes: (0u8..16).collect() },
            "ts": Timestamp { time: 1_700_000_000, increment: 3 },
            "re": Regex { pattern: "^a/b".into(), options: "i".into() },
            "re2": Regex { pattern: "^ab".into(), options: "im".into() },
            "nil": Bson::Null,
            "yes": true,
            "min": Bson::MinKey,
            "max": Bson::MaxKey,
            "nested": { "a b": [1i32, { "x": 2i64 }], "": "empty key" },
            "arr": [],
            "obj": {},
        }
    }

    #[test]
    fn shell_text_reads_back_as_the_same_bson() {
        let doc = samples();
        for (k, v) in &doc {
            let text = shell_text(v);
            let back = parse_value(&text).unwrap_or_else(|e| panic!("{k}: {text}: {}", e.message));
            assert!(same(&back, v), "{k}: {text} → {back:?}, want {v:?}");
        }
        let all = shell_text(&Bson::Document(doc.clone()));
        assert!(same(&parse_value(&all).unwrap(), &Bson::Document(doc)));
        assert_eq!(shell_text(&Bson::Int64(31)), "NumberLong(31)");
        assert_eq!(shell_text(&Bson::Double(31.0)), "31.0");
        assert_eq!(
            shell_text(&Bson::DateTime(mongodb::bson::DateTime::from_millis(0))),
            "ISODate(\"1970-01-01T00:00:00.000Z\")"
        );
    }

    #[test]
    fn same_is_type_and_order_exact() {
        assert!(!same(&Bson::Int32(5), &Bson::Int64(5)));
        assert!(!same(&Bson::Int32(5), &Bson::Double(5.0)));
        assert!(same(&Bson::Double(f64::NAN), &Bson::Double(f64::NAN)));
        assert!(!same(&Bson::Double(0.0), &Bson::Double(-0.0)));
        assert!(!same(
            &Bson::Document(doc! {"a": 1, "b": 2}),
            &Bson::Document(doc! {"b": 2, "a": 1})
        ));
    }

    #[test]
    fn every_type_round_trips_through_the_ui_text() {
        // What the grid sends back for an untouched document: no change at all.
        let orig = samples();
        let text = doc_text(&orig);
        let back = d(&text);
        let diff = diff(&orig, &back).unwrap();
        assert_eq!(diff, Diff::default(), "{text}");
    }

    #[test]
    fn only_changed_paths_are_set_or_unset() {
        let orig = d(
            r#"{"_id": 1, "name": "Ann", "age": {"$numberLong": "30"}, "addr": {"city": "X", "zip": "1"},
            "tags": ["a", "b"], "items": [{"sku": "p1", "qty": 1}, {"sku": "p2", "qty": 2}], "gone": true}"#,
        );
        let edited = d(
            r#"{"_id": 1, "name": "Ann", "age": {"$numberLong": "31"}, "addr": {"city": "Y", "zip": "1", "street": "S"},
            "tags": ["a", "b", "c"], "items": [{"sku": "p1", "qty": 1}, {"sku": "p2", "qty": 3}], "new": null}"#,
        );
        let x = diff(&orig, &edited).unwrap();
        assert_eq!(
            x.set,
            doc! { "age": 31i64, "addr.city": "Y", "addr.street": "S", "tags": ["a", "b", "c"], "items.1.qty": 3i32, "new": Bson::Null }
        );
        assert_eq!(x.unset, doc! { "gone": "" });
        let guard: Vec<_> = x
            .guard
            .iter()
            .map(|(p, v)| (p.as_str(), v.clone()))
            .collect();
        assert_eq!(
            guard,
            vec![
                ("age", Some(Bson::Int64(30))),
                ("addr.city", Some(Bson::String("X".into()))),
                ("addr.street", None),
                ("tags", Some(Bson::Array(vec!["a".into(), "b".into()]))),
                ("items.1.qty", Some(Bson::Int32(2))),
                ("gone", Some(Bson::Boolean(true))),
                ("new", None),
            ]
        );
    }

    #[test]
    fn type_changes_are_changes() {
        let x = diff(
            &doc! {"_id": 1, "n": 5i64, "s": "5"},
            &doc! {"_id": 1, "n": 5i32, "s": 5.0},
        )
        .unwrap();
        assert_eq!(x.set, doc! {"n": 5i32, "s": 5.0});
        // Nested document replaced by a scalar and the other way round: the whole value.
        let x = diff(&doc! {"_id": 1, "a": {"b": 1}}, &doc! {"_id": 1, "a": [1]}).unwrap();
        assert_eq!(x.set, doc! {"a": [1]});
        // Emptied document: set to {}.
        let x = diff(
            &doc! {"_id": 1, "a": {"b": 1, "c": 2}},
            &doc! {"_id": 1, "a": {}},
        )
        .unwrap();
        assert_eq!(x.set, doc! {"a": {}});
    }

    #[test]
    fn keys_that_paths_cannot_reach() {
        assert!(diff(&doc! {"_id": 1, "a.b": 1}, &doc! {"_id": 1, "a.b": 2}).is_err());
        assert!(diff(&doc! {"_id": 1}, &doc! {"_id": 1, "$x": 2}).is_err());
        // Nested: the parent is set whole.
        let x = diff(
            &doc! {"_id": 1, "a": {"b.c": 1, "d": 1}},
            &doc! {"_id": 1, "a": {"b.c": 2, "d": 1}},
        )
        .unwrap();
        assert_eq!(x.set, doc! {"a": {"b.c": 2, "d": 1}});
        // Numeric keys of a document would read as array indexes in a path.
        let x = diff(
            &doc! {"_id": 1, "a": {"0": 1}},
            &doc! {"_id": 1, "a": {"0": 2}},
        )
        .unwrap();
        assert_eq!(x.set, doc! {"a": {"0": 2}});
    }

    #[test]
    fn which_results_are_editable() {
        let st = |s: &str| match parse_statement(s).unwrap() {
            Statement::Collection { call, chain, .. } => {
                result_editable(&call.name, &call.args, &chain)
            }
            _ => panic!(),
        };
        assert!(st("db.a.find({x: 1}).sort({_id: -1}).limit(5)").is_ok());
        assert!(st("db.a.find({}, {name: 1, _id: 1})").is_ok());
        assert!(st("db.a.find({}).projection({secret: 0, 'a.b': false})").is_ok());
        assert!(st("db.a.find({}, {tags: {$slice: 2}})").is_err());
        assert!(st("db.a.find({}, {'tags.$': 1})").is_err());
        assert!(st("db.a.find({}, {full: {$concat: ['$a', '$b']}})").is_err());
        assert!(
            st("db.a.aggregate([{$match: {x: 1}}, {$sort: {y: 1}}, {$skip: 1}, {$limit: 5}])")
                .is_ok()
        );
        let e =
            st("db.a.aggregate([{$match: {}}, {$group: {_id: '$k', n: {$sum: 1}}}])").unwrap_err();
        assert!(e.contains("$group"), "{e}");
        assert!(st("db.a.aggregate([{$project: {a: 1}}])").is_err());
        assert!(st(
            "db.a.aggregate([{$lookup: {from: 'b', localField: 'x', foreignField: 'y', as: 'z'}}])"
        )
        .is_err());
        assert!(st("db.a.distinct('x')").is_err());
    }

    fn plan_one(ch: DocChange) -> DocCommand {
        let mut p = plan("users", &[ch]).unwrap();
        assert_eq!(p.len(), 1);
        p.remove(0)
    }

    #[test]
    fn update_is_guarded_by_the_old_values() {
        let orig = r#"{"_id": {"$oid": "64b7f0c2a1b2c3d4e5f60718"}, "n": {"$numberLong": "30"}, "nil": null, "re": {"$regularExpression": {"pattern": "a", "options": ""}}, "keep": 1}"#;
        let edited = r#"{"_id": {"$oid": "64b7f0c2a1b2c3d4e5f60718"}, "n": {"$numberLong": "31"}, "nil": 1, "re": "x", "keep": 1, "add": "y"}"#;
        let c = plan_one(DocChange::Update {
            original: orig.into(),
            edited: edited.into(),
            force: false,
        });
        assert_eq!(
            c.readable,
            r#"db.users.updateOne({ _id: ObjectId("64b7f0c2a1b2c3d4e5f60718"), n: { $eq: NumberLong(30), $type: "long" }, nil: { $type: "null" }, re: { $eq: /a/ }, add: { $exists: false } }, { $set: { n: NumberLong(31), nil: 1, re: "x", add: "y" } })"#
        );
        // The preview text is what runs: the query tab parses it to the same command.
        let Command::Update { filter, update, .. } = &c.command else {
            panic!()
        };
        let Statement::Collection { call, .. } = parse_statement(&c.readable).unwrap() else {
            panic!()
        };
        assert_eq!(
            &parse_value(&serde_json::to_string(&call.args[0]).unwrap()).unwrap(),
            &Bson::Document(filter.clone())
        );
        assert_eq!(
            &parse_value(&serde_json::to_string(&call.args[1]).unwrap()).unwrap(),
            &Bson::Document(update.clone())
        );

        let forced = plan_one(DocChange::Update {
            original: orig.into(),
            edited: edited.into(),
            force: true,
        });
        assert!(forced
            .readable
            .starts_with(r#"db.users.updateOne({ _id: ObjectId("64b7f0c2a1b2c3d4e5f60718") }, "#));
    }

    fn guard_of(orig: &str, edited: &str) -> Document {
        let c = plan_one(DocChange::Update {
            original: orig.into(),
            edited: edited.into(),
            force: false,
        });
        let Command::Update { filter, .. } = c.command else {
            panic!()
        };
        filter
    }

    #[test]
    fn number_guards_carry_the_type() {
        // Each numeric type is guarded by value and type: someone else's change of type only
        // (5 as Int32 → 5 as Int64) no longer matches.
        for (ejson, t) in [
            (r#"5"#, "int"),
            (r#"{"$numberLong": "5"}"#, "long"),
            (r#"5.0"#, "double"),
            (r#"{"$numberDecimal": "5"}"#, "decimal"),
        ] {
            let f = guard_of(
                &format!(r#"{{"_id": 1, "n": {ejson}}}"#),
                r#"{"_id": 1, "n": "x"}"#,
            );
            assert_eq!(
                f.get_document("n").unwrap().get_str("$type").unwrap(),
                t,
                "{ejson}"
            );
        }
        // Numbers inside a value guarded as a whole (an array whose length changed): each by its path.
        let f = guard_of(
            r#"{"_id": 1, "a": [1, {"$numberLong": "2"}, {"x": 3.5, "s": "t"}, "u"]}"#,
            r#"{"_id": 1, "a": [1]}"#,
        );
        assert_eq!(f.get_document("a.0").unwrap(), &doc! { "$type": "int" });
        assert_eq!(f.get_document("a.1").unwrap(), &doc! { "$type": "long" });
        assert_eq!(
            f.get_document("a.2.x").unwrap(),
            &doc! { "$type": "double" }
        );
        assert!(f.get("a.3").is_none() && f.get("a.2.s").is_none());
        // A number under a key a path cannot reach: only the value condition.
        let f = guard_of(r#"{"_id": 1, "a": [{"b.c": 1}]}"#, r#"{"_id": 1, "a": []}"#);
        assert_eq!(f.len(), 2);
        // Strings and the like stay plain equality.
        let f = guard_of(r#"{"_id": 1, "s": "a"}"#, r#"{"_id": 1, "s": "b"}"#);
        assert_eq!(f.get_str("s").unwrap(), "a");
        // The preview text still parses back to the same filter.
        let c = plan_one(DocChange::Update {
            original: r#"{"_id": 1, "a": [1, 2.5], "n": {"$numberDecimal": "1.10"}}"#.into(),
            edited: r#"{"_id": 1, "a": [], "n": 2}"#.into(),
            force: false,
        });
        let Command::Update { filter, .. } = &c.command else {
            panic!()
        };
        let Statement::Collection { call, .. } = parse_statement(&c.readable).unwrap() else {
            panic!()
        };
        assert_eq!(
            &parse_value(&serde_json::to_string(&call.args[0]).unwrap()).unwrap(),
            &Bson::Document(filter.clone())
        );
    }

    #[test]
    fn plan_skips_no_ops_and_checks_ids() {
        let a = r#"{"_id": 1, "x": 1}"#;
        let p = plan(
            "c",
            &[DocChange::Update {
                original: a.into(),
                edited: a.into(),
                force: false,
            }],
        )
        .unwrap();
        assert!(p.is_empty());
        let e = plan(
            "c",
            &[DocChange::Update {
                original: a.into(),
                edited: r#"{"_id": 2, "x": 1}"#.into(),
                force: false,
            }],
        )
        .unwrap_err();
        assert_eq!(e.data.unwrap()["change"], 0);
        let e = plan(
            "c",
            &[DocChange::Update {
                original: r#"{"x": 1}"#.into(),
                edited: r#"{"x": 2}"#.into(),
                force: false,
            }],
        )
        .unwrap_err();
        assert!(e.message.contains("_id"));
        // Bad Extended JSON: the position comes along.
        let e = plan(
            "c",
            &[DocChange::Insert {
                doc: r#"{"a": 1,, }"#.into(),
            }],
        )
        .unwrap_err();
        assert!(e.position.is_some());
        let del = plan_one(DocChange::Delete { original: a.into() });
        assert_eq!(del.readable, "db.users.deleteOne({ _id: 1 })");
        let ins = plan(
            "my coll",
            &[DocChange::Insert {
                doc: r#"{"a": {"$numberLong": "1"}}"#.into(),
            }],
        )
        .unwrap();
        assert_eq!(
            ins[0].readable,
            r#"db.getCollection("my coll").insertOne({ a: NumberLong(1) })"#
        );
    }
}
