//! The MongoDB tools. Only `find`, `aggregate`, `countDocuments`, `distinct`,
//! `listCollections`, `listIndexes` and `collStats` are ever sent, always with `maxTimeMS`;
//! the statement or arguments are checked first ([`super::guard::mongo`]). MongoDB's own
//! databases (`admin`, `local`, `config`) are never read, named directly or joined in. Sensitive
//! field paths are replaced in every returned document, and pipelines that would copy them
//! elsewhere are refused. Views are followed down to what they read first
//! ([`super::mongoviews`]): the rules are those of the collections under them.

use std::collections::BTreeMap;
use std::time::Instant;

use futures_util::TryStreamExt;
use mongodb::bson::{doc, Bson, Document};
use serde_json::{json, Value as Json};

use super::guard::mongo::{check_stages, check_statement, check_value, own_database, ReadOp};
use super::mongoexpr::{
    converts_to_text, hide_objects_as_text, known_word, made_name, objects_become_text, server_major,
    unknown_operator, Made, Part,
};
use super::mongoviews::{joined, Catalog, Rules};
use super::output::{docs_json, DATA_NOTE};
use super::sensitive::{
    mask_doc, mongo_filter_refs, mongo_names, mongo_pipeline_refs, mongo_projection_refs, mongo_reference,
    mongo_related, mongo_sort_refs, shown, value_path, HIDDEN,
};
use super::{arg_int, arg_str, denied, deny, req_str, Ctx, Reply, TIMEOUT};
use crate::drivers::mongodb::{shell::to_bson, to_json};
use crate::error::{DbError, DbResult};

fn client(ctx: &Ctx<'_>, slot: &super::conns::Slot) -> DbResult<mongodb::Client> {
    let _ = ctx;
    slot.conn
        .document()?
        .mongo_client()
        .ok_or_else(|| DbError::internal(tras!(AGENT_MCP_NO_MONGODB_CLIENT)))
}

fn database(ctx: &Ctx<'_>, args: &Json, from_statement: Option<&str>) -> DbResult<String> {
    arg_str(args, "database")
        .or_else(|| from_statement.map(str::to_owned))
        .or_else(|| ctx.cfg.database.clone().filter(|d| !d.trim().is_empty()))
        .ok_or_else(|| {
            DbError::config(tras!(AGENT_MCP_CONNECTION_HAS_NO_DEFAULT_DATABASE))
                .with_hint(tras!(AGENT_MCP_GIVE_DATABASE_ARGUMENTS_SEE_LIST))
        })
}

fn to_doc(v: &Json, what: &str) -> DbResult<Document> {
    match to_bson(v.clone()).map_err(|e| DbError::query(tra!(AGENT_MCP_WHAT_E, what, e)))? {
        Bson::Document(d) => Ok(d),
        _ => Err(DbError::query(tra!(AGENT_MCP_WHAT_SHOULD_DOCUMENT, what))),
    }
}

/// Collections and views a call looked up, as (database, name): their names stay in error
/// messages.
type Names = [(String, String)];

fn map_err(ctx: &Ctx<'_>, names: &Names, e: mongodb::error::Error) -> DbError {
    let s = e.to_string();
    if s.contains("MaxTimeMSExpired")
        || s.contains("exceeded time limit")
        || s.contains("operation exceeded time limit")
    {
        return DbError::query(tra!(
            AGENT_MCP_QUERY_RAN_OVER_TIMEOUT_S,
            timeout = ctx.timeout.as_secs()
        ))
        .with_hint(tras!(AGENT_MCP_ADD_CONDITIONS_LIMIT_LEARN_FIELDS))
        .with_code(TIMEOUT);
    }
    let e = crate::drivers::mongodb::map_err(e);
    if ctx.sens.is_empty() {
        e
    } else {
        let known = |w: &str| known_word(w) || names.iter().any(|(d, n)| w == n || w == format!("{d}.{n}"));
        super::sensitive::scrub_mongo_error(e, &known)
    }
}

fn has_key(v: &Json, key: &str) -> bool {
    match v {
        Json::Object(m) => m.iter().any(|(k, x)| k == key || has_key(x, key)),
        Json::Array(a) => a.iter().any(|x| has_key(x, key)),
        _ => false,
    }
}

/// What an expression is, for the sensitive-field rules.
#[derive(Clone, Copy)]
enum Expr {
    Filter,
    Sort,
    Projection,
    Pipeline,
}

fn sens_hint() -> &'static str {
    tras!(AGENT_MCP_OWNER_MARKED_FIELD_SENSITIVE_CAN)
}

/// What [`check_sensitive`] found.
struct Checked {
    /// The sensitive field paths of what the collection gives, and what is joined in.
    paths: Vec<String>,
    /// A note for the reply when some names couldn't be looked up.
    note: Option<String>,
    /// The collections and views looked up.
    names: Vec<(String, String)>,
    /// Text a view made of other fields (MongoDB 8), which may hold whole objects.
    texts: Vec<String>,
}

/// Whether `r` is only such text, not a marked field.
fn text_only(r: &str, paths: &[String], texts: &[String]) -> bool {
    let r = r.trim_start_matches('$');
    let marked: Vec<String> = paths.iter().filter(|p| value_path(p).is_none() && !texts.contains(p)).cloned().collect();
    !mongo_related(r, &marked) && texts.iter().any(|t| mongo_related(r, std::slice::from_ref(t)) || mongo_related(t, &[r.to_owned()]))
}

fn text_refusal(r: &str) -> DbError {
    deny(tra!(AGENT_MCP_TEXT_COLUMN_CANT_USED, r = r.trim_start_matches('$')), tras!(AGENT_MCP_TEXT_COLUMN_USE_ORIGINAL))
}

/// Refuses expressions that would move a sensitive value where masking cannot see it, or
/// test, sort or join on one (its value could be worked out from which documents come back).
/// The collection and what the expressions join in are looked up first: a view counts with the
/// sensitive fields of what it reads, and the names marked under it ([`super::mongoviews`]).
/// With anything sensitive in what is read, only known operators are used, and no field of a
/// sensitive name is made ([`super::mongoexpr`]). Returns the sensitive field paths of what
/// `collection` gives, and what is joined in (names only: what has more isn't joined), and a
/// note for the reply when some names couldn't be looked up (more than
/// [`super::mongoviews::MAX_NAMES`], nothing marked: read as they are).
async fn check_sensitive(
    ctx: &Ctx<'_>,
    client: &mongodb::Client,
    db: &str,
    collection: &str,
    exprs: &[(Expr, &Json)],
) -> DbResult<Checked> {
    check_system(db, collection)?;
    let mut others = Vec::new();
    for (_, e) in exprs {
        joined(e, &mut others);
    }
    let others: Vec<(String, String)> = others
        .into_iter()
        .map(|(its_db, o)| (its_db.unwrap_or_else(|| db.to_owned()), o))
        .collect();
    for (its_db, o) in &others {
        check_system(its_db, o)?;
    }
    let mut names = vec![(db.to_owned(), collection.to_owned())];
    names.extend(others.iter().cloned());
    let cat = Catalog::look_up(client, &names, ctx.timeout).await;
    let marks = |d: &str, c: &str| ctx.sens.fields(Some(d), c);
    let rules = Rules::new(&cat, &marks, !ctx.sens.is_empty(), ctx.timeout);
    let seen = rules.read(db, collection).map_err(|r| r.error())?;
    let mut unchecked = seen.unchecked.clone();
    let mut paths = seen.all();
    let mut texts = seen.texts.clone();
    for (its_db, o) in &others {
        let seen = rules.read(its_db, o).map_err(|r| r.error())?;
        for u in &seen.unchecked {
            if !unchecked.contains(u) {
                unchecked.push(u.clone());
            }
        }
        if !seen.paths.is_empty() {
            return Err(deny(
                tra!(AGENT_MCP_COLLECTION_O_HAS_SENSITIVE_FIELDS, o),
                tras!(AGENT_MCP_QUERY_TWO_COLLECTIONS_SEPARATELY),
            ));
        }
        // A view that leaves them out still gives fields of the names marked under it: hidden
        // by name in what is joined in, and not compared on.
        for p in seen.all() {
            if !paths.contains(&p) {
                paths.push(p);
            }
        }
        texts.extend(seen.texts.iter().cloned());
    }
    // Atlas Search reads the search index of the collection under what it searches, which holds
    // its sensitive fields whatever a view on it leaves out: counts, highlights, facets, stored
    // fields and scores would give their values. What each search stage searches (the
    // collection, or a `$lookup` / `$unionWith` sub-pipeline's) is followed down on its own.
    for (kind, e) in exprs {
        if let (Expr::Pipeline, Json::Array(p)) = (kind, e) {
            let mut searches = Vec::new();
            super::mongoviews::searched(p, &(None, collection.to_owned()), &mut searches);
            for (its_db, name, stage) in searches {
                let its_db = its_db.unwrap_or_else(|| db.to_owned());
                let seen = rules.read(&its_db, &name).map_err(|r| r.error())?;
                if seen.all().is_empty() {
                    continue;
                }
                if name == collection && its_db == db && !cat.is_view(db, collection) {
                    return Err(deny(tra!(AGENT_MCP_COLLECTION_HAS_SENSITIVE_FIELDS_SO_SEARCH, stage), sens_hint()));
                }
                return Err(deny(tra!(AGENT_MCP_SEARCHED_HAS_SENSITIVE_FIELDS, name, stage), sens_hint()));
            }
        }
    }
    let note = (!unchecked.is_empty()).then(|| tra!(AGENT_MCP_VIEWS_NOT_ALL_FOLLOWED, n = unchecked.len(), max = super::mongoviews::MAX_NAMES));
    let names = cat.names();
    if paths.is_empty() {
        return Ok(Checked { paths, note, names, texts });
    }
    // Text a view made (MongoDB 8) is refused like a sensitive field, but the AI is told why.
    let text_only = |r: &str| text_only(r, &paths, &texts);
    for (kind, e) in exprs {
        if let Some(r) = mongo_reference(e, &paths) {
            if text_only(&r) {
                return Err(text_refusal(&r));
            }
            return Err(deny(
                tra!(AGENT_MCP_SENSITIVE_FIELDS_CANT_REFERENCED_EXPRESSIONS, r),
                sens_hint(),
            ));
        }
        if has_key(e, "$getField") || has_key(e, "$setField") {
            return Err(deny(
                tras!(AGENT_MCP_COLLECTION_HAS_SENSITIVE_FIELDS_SO_GETFIELD),
                tras!(AGENT_MCP_WRITE_FIELD_PATH_DIRECTLY),
            ));
        }
        let hit = match kind {
            Expr::Filter => mongo_filter_refs(e, &paths),
            Expr::Sort => mongo_sort_refs(e, &paths),
            Expr::Projection => mongo_projection_refs(e, &paths),
            Expr::Pipeline => mongo_pipeline_refs(e, &paths),
        };
        if let Some(r) = hit {
            let (msg, hint) = match r.as_str() {
                "$facet" => (tras!(AGENT_MCP_COLLECTION_HAS_SENSITIVE_FIELDS_SO_FACET).to_owned(), tras!(AGENT_MCP_FACET_BRANCHES_APART)),
                "$text" | "$jsonSchema" | "$where" | "$function" => {
                    (tra!(AGENT_MCP_COLLECTION_HAS_SENSITIVE_FIELDS_SO, r), sens_hint())
                }
                _ if text_only(&r) => return Err(text_refusal(&r)),
                _ => (tra!(AGENT_MCP_SENSITIVE_FIELD_R_CANT_USED, r), sens_hint()),
            };
            return Err(deny(msg, hint));
        }
    }
    let sensitive_names = mongo_names(&paths);
    for (kind, e) in exprs {
        if has_key(e, "$objectToArray") {
            return Err(deny(
                tras!(AGENT_MCP_COLLECTION_HAS_SENSITIVE_FIELDS_SO_NAMES_AS_VALUES),
                tras!(AGENT_MCP_WRITE_FIELD_PATH_DIRECTLY),
            ));
        }
        // As it will run: extended JSON (`{"$oid": …}`) is a value there, not an operator. What
        // can't be read so isn't run either: refused here rather than left unchecked.
        let b = to_bson((*e).clone()).map_err(|e| DbError::query(e.to_string()))?;
        if let Some(op) = unknown_operator(&b) {
            return Err(deny(
                tra!(AGENT_MCP_COLLECTION_HAS_SENSITIVE_FIELDS_SO_OPERATOR, op),
                tras!(AGENT_MCP_USE_KNOWN_OPERATORS),
            ));
        }
        if let Some(made) = made_name(&b, part_of(*kind), &|k| sensitive_names.contains(&k.to_lowercase())) {
            return Err(made_refusal(made));
        }
    }
    Ok(Checked { paths, note, names, texts })
}

fn part_of(kind: Expr) -> Part {
    match kind {
        Expr::Filter => Part::Filter,
        Expr::Sort => Part::Sort,
        Expr::Projection => Part::Projection,
        Expr::Pipeline => Part::Pipeline,
    }
}

/// The refusal for a field of a sensitive name the query makes ([`made_name`]).
fn made_refusal(made: Made) -> DbError {
    match made {
        Made::Name(name) => deny(tra!(AGENT_MCP_MAKES_SENSITIVE_NAME, name), tras!(AGENT_MCP_USE_ANOTHER_NAME)),
        Made::Fixed(op, name) => deny(tra!(AGENT_MCP_OPERATOR_GIVES_SENSITIVE_NAME, op, name), tras!(AGENT_MCP_WRITE_ANOTHER_WAY_TRY_AGAIN)),
        Made::Keys => deny(tras!(AGENT_MCP_ARRAY_TO_OBJECT_KEYS_WRITTEN), tras!(AGENT_MCP_ARRAY_TO_OBJECT_KEYS_HINT)),
        Made::Sorted(r) => deny(tra!(AGENT_MCP_SENSITIVE_FIELD_R_CANT_USED, r), sens_hint()),
        Made::TooDeep => deny(tras!(AGENT_MCP_QUERY_NESTED_TOO_DEEP), tras!(AGENT_MCP_WRITE_ANOTHER_WAY_TRY_AGAIN)),
    }
}

/// Two notes for a reply as one.
fn both_notes(a: Option<String>, b: Option<String>) -> Option<String> {
    match (a, b) {
        (Some(a), Some(b)) => Some(format!("{a}{}", tra!(AGENT_MCP_N, n = b))),
        (a, b) => a.or(b),
    }
}

/// With sensitive data in what is read, on MongoDB 8 and later (`$toString` and `$convert` turn
/// whole objects and arrays into JSON text there, which masking can't see into): rewrites them
/// in `docs` before they run, so that an object or array gives `[已隐藏]`
/// ([`hide_objects_as_text`]). Returns the note for the reply.
async fn hide_text(
    ctx: &Ctx<'_>,
    c: &mongodb::Client,
    paths: &[String],
    docs: &mut [&mut Document],
) -> DbResult<Option<String>> {
    if paths.is_empty() || !docs.iter().any(|d| converts_to_text(&Bson::Document((**d).clone()))) {
        return Ok(None);
    }
    if !objects_become_text(server_major(c, ctx.timeout).await) {
        return Ok(None);
    }
    let mut any = false;
    for d in docs.iter_mut() {
        let mut b = Bson::Document(std::mem::take(&mut **d));
        let r = hide_objects_as_text(&mut b);
        if let Bson::Document(x) = b {
            **d = x;
        }
        any |= r.map_err(|_| {
            deny(
                tras!(AGENT_MCP_CONVERT_TO_MUST_BE_CONSTANT),
                tras!(AGENT_MCP_WRITE_ANOTHER_WAY_TRY_AGAIN),
            )
        })?;
    }
    Ok(any.then(|| tras!(AGENT_MCP_TEXT_OF_OBJECTS_HIDDEN).to_owned()))
}

/// The paths of `paths` as the AI is told about them.
fn shown_paths(paths: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    // Text a view made, hidden only where it held an object: said apart ([`text_hidden`]).
    for p in paths.iter().filter(|p| value_path(p).is_none()) {
        let s = shown(p).to_owned();
        if !out.contains(&s) {
            out.push(s);
        }
    }
    out
}

/// The columns of text a view made (MongoDB 8) where some value in `docs` was hidden.
fn text_hidden(paths: &[String], docs: &[Json]) -> Vec<String> {
    fn at(v: &Json, parts: &[&str]) -> bool {
        match (v, parts.split_first()) {
            (Json::Array(a), _) => a.iter().any(|x| at(x, parts)),
            (Json::Object(m), Some((first, rest))) => m.get(*first).is_some_and(|x| at(x, rest)),
            (Json::String(s), None) => s == HIDDEN,
            _ => false,
        }
    }
    let mut out: Vec<String> = Vec::new();
    for p in paths.iter().filter_map(|p| value_path(p)) {
        let parts: Vec<&str> = p.split('.').collect();
        if docs.iter().any(|d| at(d, &parts)) && !out.iter().any(|o| o == p) {
            out.push(p.to_owned());
        }
    }
    out
}

/// DBCubby's own restore collections (`__dbc_…`): named in any argument (collection,
/// `$lookup`, `$unionWith`…) → refused.
fn check_internal(args: &Json) -> DbResult<()> {
    let text = args.to_string().to_ascii_lowercase();
    if let Some(i) = text.find(crate::agent::guard::sql::INTERNAL_PREFIX) {
        let n: String = text.get(i..).unwrap_or("").chars().take_while(|c| c.is_alphanumeric() || *c == '_').collect();
        return Err(denied(super::guard::sql::Rejection::new(tra!(AGENT_MCP_N_INTERNAL_RESTORE_TABLE, n))));
    }
    Ok(())
}

/// MongoDB's own databases are never read ([`own_database`]): the changes made to all the others
/// (`local.oplog.rs`), other sessions' transactions, the server's settings, accounts. Nor are
/// `system.*` collections elsewhere (`system.js`, `system.views`…).
fn check_system(db: &str, collection: &str) -> DbResult<()> {
    check_own_database(db)?;
    let name = collection.to_ascii_lowercase();
    if name.starts_with("system.") {
        return Err(deny(
            tra!(AGENT_MCP_SYSTEM_COLLECTION_COLLECTION_CANT_READ, collection),
            tras!(AGENT_MCP_SYSTEM_COLLECTIONS_ACCOUNTS_ROLES_PASSWORD),
        ));
    }
    Ok(())
}

fn check_own_database(db: &str) -> DbResult<()> {
    if own_database(db) {
        return Err(deny(tra!(AGENT_MCP_MONGO_OWN_DATABASE, db), tras!(AGENT_MCP_GIVE_DATABASE_ARGUMENTS_SEE_LIST)));
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn docs_reply(
    ctx: &Ctx<'_>,
    db: &str,
    collection: &str,
    docs: Vec<Document>,
    more: bool,
    paths: &[String],
    elapsed_ms: f64,
    note: Option<&str>,
) -> Reply {
    let mut hidden = false;
    let jsons: Vec<Json> = docs
        .iter()
        .map(|d| {
            let mut j = to_json(&Bson::Document(d.clone()));
            hidden |= mask_doc(&mut j, paths);
            j
        })
        .collect();
    let (out, truncated) = docs_json(jsons, &ctx.limits, more);
    let n = out.len();
    let mut m = ctx.head(Some(db));
    m.insert("collection".into(), json!(collection));
    m.insert("documents".into(), json!(out));
    m.insert("count".into(), json!(n));
    m.insert("truncated".into(), json!(truncated));
    m.insert(
        "elapsedMs".into(),
        json!((elapsed_ms * 10.0).round() / 10.0),
    );
    let texts = text_hidden(paths, &out);
    if hidden {
        let mut all = shown_paths(paths);
        all.extend(texts.iter().cloned());
        m.insert("hiddenFields".into(), json!(all));
    }
    if let Some(n) = note {
        m.insert("note".into(), json!(n));
    }
    let mut text = tra!(
        AGENT_MCP_N_ELAPSED_MS,
        n,
        elapsed_ms = format!("{:.0}", elapsed_ms)
    );
    if truncated {
        text.push_str(&tra!(
            AGENT_MCP_RESULTS_WERE_CUT_MOST_MAX,
            max_rows = ctx.limits.max_rows,
            max_kb = ctx.limits.max_bytes / 1024
        ));
    }
    let marked = shown_paths(paths);
    if hidden && !marked.is_empty() {
        text.push_str(&tra!(
            AGENT_MCP_SENSITIVE_FIELDS_HIDDEN_PATHS,
            paths = marked.join(tras!(AGENT_MCP_LIST_SEP))
        ));
    }
    if !texts.is_empty() {
        text.push_str(&tra!(AGENT_MCP_VIEW_TEXT_HIDDEN_PATHS, paths = texts.join(tras!(AGENT_MCP_LIST_SEP))));
    }
    if let Some(n) = note {
        text.push_str(&tra!(AGENT_MCP_N, n));
    }
    text.push_str(tras!(AGENT_MCP_FULL_STOP));
    text.push_str(DATA_NOTE);
    Reply::new(text, json!(m)).rows(n)
}

pub async fn list_collections(ctx: &Ctx<'_>, args: &Json) -> DbResult<Reply> {
    let db = database(ctx, args, None)?;
    check_own_database(&db)?;
    let slot = ctx.slot(None, false).await?;
    let doc = slot.conn.document()?;
    let list = doc.list_collections(&db, true).await?;
    let items: Vec<Json> = list
        .iter()
        .map(|c| {
            let mut o = json!({"name": c.name, "type": c.kind});
            if let Some(n) = c.count {
                o["countEstimate"] = json!(n);
            }
            o
        })
        .collect();
    let n = items.len();
    let mut m = ctx.head(Some(&db));
    m.insert("collections".into(), json!(items));
    Ok(Reply::new(tra!(AGENT_MCP_N_PLURAL_ONE_COLLECTION_OTHER, n), json!(m)).rows(n))
}

pub(crate) fn bson_type(b: &Bson) -> &'static str {
    match b {
        Bson::Double(_) => "double",
        Bson::String(_) => "string",
        Bson::Array(_) => "array",
        Bson::Document(_) => "object",
        Bson::Boolean(_) => "bool",
        Bson::Null => "null",
        Bson::RegularExpression(_) => "regex",
        Bson::Int32(_) => "int",
        Bson::Int64(_) => "long",
        Bson::Timestamp(_) => "timestamp",
        Bson::Binary(_) => "binData",
        Bson::ObjectId(_) => "objectId",
        Bson::DateTime(_) => "date",
        Bson::Decimal128(_) => "decimal",
        _ => "other",
    }
}

fn walk(
    prefix: &str,
    d: &Document,
    stats: &mut BTreeMap<String, BTreeMap<&'static str, u64>>,
    depth: usize,
) {
    for (k, v) in d {
        let path = if prefix.is_empty() {
            k.clone()
        } else {
            format!("{prefix}.{k}")
        };
        *stats
            .entry(path.clone())
            .or_default()
            .entry(bson_type(v))
            .or_default() += 1;
        if depth < 6 {
            match v {
                Bson::Document(sub) => walk(&path, sub, stats, depth + 1),
                Bson::Array(items) => {
                    for it in items.iter().take(20) {
                        if let Bson::Document(sub) = it {
                            walk(&path, sub, stats, depth + 1);
                        }
                    }
                }
                _ => {}
            }
        }
    }
}

pub async fn infer_schema(ctx: &Ctx<'_>, args: &Json) -> DbResult<Reply> {
    let db = database(ctx, args, None)?;
    let coll = req_str(args, "collection")?;
    check_system(&db, &coll)?;
    check_internal(args)?;
    let sample = arg_int(args, "sample").unwrap_or(200).clamp(1, 1000);
    let slot = ctx.slot(None, false).await?;
    let c = client(ctx, &slot)?;
    let _busy = slot.running();
    let Checked { paths, names, .. } = check_sensitive(ctx, &c, &db, &coll, &[]).await?;
    let cursor = c
        .database(&db)
        .collection::<Document>(&coll)
        .aggregate(vec![doc! {"$sample": {"size": sample}}])
        .max_time(ctx.timeout)
        .await
        .map_err(|e| map_err(ctx, &names, e))?;
    let docs: Vec<Document> = cursor.try_collect().await.map_err(|e| map_err(ctx, &names, e))?;
    let mut stats: BTreeMap<String, BTreeMap<&'static str, u64>> = BTreeMap::new();
    for d in &docs {
        walk("", d, &mut stats, 0);
    }
    let n = docs.len().max(1) as f64;
    let fields: Vec<Json> = stats
        .iter()
        .take(2000)
        .map(|(p, types)| {
            let total: u64 = types.values().sum();
            let mut o = json!({"path": p, "types": types, "presence": ((total as f64 / n).min(1.0) * 100.0).round() / 100.0});
            if paths.iter().any(|s| s == p || p.starts_with(&format!("{s}."))) {
                o["sensitive"] = json!(true);
            }
            o
        })
        .collect();
    let mut m = ctx.head(Some(&db));
    m.insert("collection".into(), json!(coll));
    m.insert("sampled".into(), json!(docs.len()));
    m.insert("fields".into(), json!(fields));
    Ok(Reply::new(
        tra!(
            AGENT_MCP_SAMPLED_DOCS_COUNT_PLURAL_ONE,
            docs_count = docs.len(),
            fields_count = fields.len()
        ),
        json!(m),
    )
    .rows(fields.len()))
}

pub async fn find(ctx: &Ctx<'_>, args: &Json) -> DbResult<Reply> {
    let db = database(ctx, args, None)?;
    let coll = req_str(args, "collection")?;
    let op = ReadOp::Find {
        db: Some(db),
        collection: coll,
        filter: args.get("filter").cloned().unwrap_or(json!({})),
        projection: args.get("projection").cloned().filter(|v| !v.is_null()),
        sort: args.get("sort").cloned().filter(|v| !v.is_null()),
        skip: arg_int(args, "skip").map(|n| n.max(0) as u64),
        limit: arg_int(args, "limit"),
    };
    run_op(ctx, args, op).await
}

pub async fn aggregate(ctx: &Ctx<'_>, args: &Json) -> DbResult<Reply> {
    let db = database(ctx, args, None)?;
    let coll = req_str(args, "collection")?;
    let pipeline = match args.get("pipeline") {
        Some(Json::Array(a)) => a.clone(),
        _ => return Err(DbError::config(tras!(AGENT_MCP_PIPELINE_SHOULD_ARRAY))),
    };
    run_op(
        ctx,
        args,
        ReadOp::Aggregate {
            db: Some(db),
            collection: coll,
            pipeline,
        },
    )
    .await
}

pub async fn run_query(ctx: &Ctx<'_>, args: &Json) -> DbResult<Reply> {
    let src = req_str(args, "query")?;
    let op = check_statement(&src).map_err(denied)?;
    run_op(ctx, args, op).await
}

async fn run_op(ctx: &Ctx<'_>, args: &Json, op: ReadOp) -> DbResult<Reply> {
    check_internal(args)?;
    // Checked whichever way it came in.
    match &op {
        ReadOp::Find {
            filter,
            projection,
            sort,
            ..
        } => {
            check_value(filter).map_err(denied)?;
            if let Some(p) = projection {
                check_value(p).map_err(denied)?;
            }
            if let Some(s) = sort {
                check_value(s).map_err(denied)?;
            }
        }
        ReadOp::Aggregate { pipeline, .. } => {
            check_value(&Json::Array(pipeline.clone())).map_err(denied)?;
            check_stages(pipeline).map_err(denied)?;
        }
        ReadOp::Count { filter, .. } | ReadOp::Distinct { filter, .. } => {
            check_value(filter).map_err(denied)?
        }
        _ => {}
    }
    let db = database(ctx, args, op.db())?;
    let slot = ctx.slot(None, false).await?;
    let c = client(ctx, &slot)?;
    let _busy = slot.running();
    let d = c.database(&db);
    let max = ctx.limits.max_rows;
    match op {
        ReadOp::Find {
            collection,
            filter,
            projection,
            sort,
            skip,
            limit,
            ..
        } => {
            let mut exprs = vec![(Expr::Filter, &filter)];
            if let Some(p) = &projection {
                exprs.push((Expr::Projection, p));
            }
            if let Some(s) = &sort {
                exprs.push((Expr::Sort, s));
            }
            let Checked { paths, note: unchecked, names, .. } = check_sensitive(ctx, &c, &db, &collection, &exprs).await?;
            let mut filter_doc = to_doc(&filter, "filter")?;
            let mut projection_doc = projection.as_ref().map(|p| to_doc(p, "projection")).transpose()?;
            let note = {
                let mut docs: Vec<&mut Document> = vec![&mut filter_doc];
                if let Some(p) = projection_doc.as_mut() {
                    docs.push(p);
                }
                both_notes(unchecked, hide_text(ctx, &c, &paths, &mut docs).await?)
            };
            let started = Instant::now();
            let want = limit
                .filter(|l| *l > 0)
                .map(|l| l as usize)
                .unwrap_or(max)
                .min(max);
            let coll_h = d.collection::<Document>(&collection);
            let mut action = coll_h
                .find(filter_doc)
                .limit((want + 1) as i64)
                .max_time(ctx.timeout);
            if let Some(p) = projection_doc {
                action = action.projection(p);
            }
            if let Some(s) = &sort {
                action = action.sort(to_doc(s, "sort")?);
            }
            if let Some(s) = skip {
                action = action.skip(s);
            }
            let cursor = action.await.map_err(|e| map_err(ctx, &names, e))?;
            let mut docs: Vec<Document> =
                cursor.try_collect().await.map_err(|e| map_err(ctx, &names, e))?;
            let more = docs.len() > want;
            docs.truncate(want);
            Ok(docs_reply(
                ctx,
                &db,
                &collection,
                docs,
                more,
                &paths,
                started.elapsed().as_secs_f64() * 1000.0,
                note.as_deref(),
            ))
        }
        ReadOp::Aggregate {
            collection,
            pipeline,
            ..
        } => {
            let pj = Json::Array(pipeline.clone());
            let Checked { paths, note: unchecked, names, .. } = check_sensitive(ctx, &c, &db, &collection, &[(Expr::Pipeline, &pj)]).await?;
            let mut stages = Vec::new();
            for (i, s) in pipeline.iter().enumerate() {
                stages.push(to_doc(s, &tra!(AGENT_MCP_STAGE_NUMBER, number = i + 1))?);
            }
            let note = {
                let mut docs: Vec<&mut Document> = stages.iter_mut().collect();
                both_notes(unchecked, hide_text(ctx, &c, &paths, &mut docs).await?)
            };
            let started = Instant::now();
            stages.push(doc! {"$limit": (max + 1) as i64});
            let cursor = d
                .collection::<Document>(&collection)
                .aggregate(stages)
                .max_time(ctx.timeout)
                .await
                .map_err(|e| map_err(ctx, &names, e))?;
            let mut docs: Vec<Document> =
                cursor.try_collect().await.map_err(|e| map_err(ctx, &names, e))?;
            let more = docs.len() > max;
            docs.truncate(max);
            Ok(docs_reply(
                ctx,
                &db,
                &collection,
                docs,
                more,
                &paths,
                started.elapsed().as_secs_f64() * 1000.0,
                note.as_deref(),
            ))
        }
        ReadOp::Count {
            collection, filter, ..
        } => {
            let Checked { paths, note: unchecked, names, .. } = check_sensitive(ctx, &c, &db, &collection, &[(Expr::Filter, &filter)]).await?;
            let mut filter_doc = to_doc(&filter, "filter")?;
            let note = both_notes(unchecked, hide_text(ctx, &c, &paths, &mut [&mut filter_doc]).await?);
            let n = d
                .collection::<Document>(&collection)
                .count_documents(filter_doc)
                .max_time(ctx.timeout)
                .await
                .map_err(|e| map_err(ctx, &names, e))?;
            let mut m = ctx.head(Some(&db));
            m.insert("collection".into(), json!(collection));
            m.insert("count".into(), json!(n));
            let mut text = tra!(AGENT_MCP_N_PLURAL_ONE_DOCUMENT_OTHER, n);
            if let Some(note) = note {
                text.push_str(&tra!(AGENT_MCP_N, n = note.clone()));
                m.insert("note".into(), json!(note));
            }
            Ok(Reply::new(text, json!(m)).rows(1))
        }
        ReadOp::Distinct {
            collection,
            field,
            filter,
            ..
        } => {
            let Checked { paths, note: unchecked, names, texts } =
                check_sensitive(ctx, &c, &db, &collection, &[(Expr::Filter, &filter)]).await?;
            if text_only(&field, &paths, &texts) {
                return Err(text_refusal(&field));
            }
            if super::sensitive::mongo_related(&field, &paths) {
                return Err(deny(
                    tra!(AGENT_MCP_FIELD_SENSITIVE_FIELD_VALUES_CANT, field),
                    tras!(AGENT_MCP_PICK_ANOTHER_FIELD),
                ));
            }
            let mut filter_doc = to_doc(&filter, "filter")?;
            let note = both_notes(unchecked, hide_text(ctx, &c, &paths, &mut [&mut filter_doc]).await?);
            let vals = d
                .collection::<Document>(&collection)
                .distinct(&field, filter_doc)
                .max_time(ctx.timeout)
                .await
                .map_err(|e| map_err(ctx, &names, e))?;
            // The values are hidden like documents: an object's fields of sensitive names.
            let mut hidden = false;
            let jsons: Vec<Json> = vals
                .iter()
                .map(|v| {
                    let mut j = to_json(v);
                    if !paths.is_empty() {
                        hidden |= mask_doc(&mut j, &paths);
                    }
                    j
                })
                .collect();
            let (out, truncated) = docs_json(jsons, &ctx.limits, false);
            let n = out.len();
            let mut m = ctx.head(Some(&db));
            m.insert("collection".into(), json!(collection));
            m.insert("field".into(), json!(field));
            m.insert("values".into(), json!(out));
            m.insert("truncated".into(), json!(truncated));
            if !hidden && note.is_none() {
                return Ok(Reply::new(
                    tra!(AGENT_MCP_N_PLURAL_ONE_DISTINCT_VALUE, n, DATA_NOTE),
                    json!(m),
                )
                .rows(n));
            }
            let mut text = tra!(AGENT_MCP_N_DISTINCT_VALUES, n);
            if hidden {
                let shown = shown_paths(&paths);
                text.push_str(&tra!(
                    AGENT_MCP_SENSITIVE_FIELDS_HIDDEN_PATHS,
                    paths = shown.join(tras!(AGENT_MCP_LIST_SEP))
                ));
                m.insert("hiddenFields".into(), json!(shown));
            }
            if let Some(note) = note {
                text.push_str(&tra!(AGENT_MCP_N, n = note.clone()));
                m.insert("note".into(), json!(note));
            }
            text.push_str(tras!(AGENT_MCP_FULL_STOP));
            text.push_str(DATA_NOTE);
            Ok(Reply::new(text, json!(m)).rows(n))
        }
        ReadOp::ListCollections { .. } => list_collections(ctx, &json!({"database": db})).await,
        ReadOp::ListIndexes { collection, .. } => {
            check_system(&db, &collection)?;
            let names = [(db.clone(), collection.clone())];
            let cursor = d
                .collection::<Document>(&collection)
                .list_indexes()
                .max_time(ctx.timeout)
                .await
                .map_err(|e| map_err(ctx, &names, e))?;
            let idx: Vec<mongodb::IndexModel> =
                cursor.try_collect().await.map_err(|e| map_err(ctx, &names, e))?;
            let list: Vec<Json> = idx
                .iter()
                .map(|i| {
                    json!({
                        "keys": to_json(&Bson::Document(i.keys.clone())),
                        "name": i.options.as_ref().and_then(|o| o.name.clone()),
                        "unique": i.options.as_ref().and_then(|o| o.unique).unwrap_or(false),
                    })
                })
                .collect();
            let n = list.len();
            let mut m = ctx.head(Some(&db));
            m.insert("collection".into(), json!(collection));
            m.insert("indexes".into(), json!(list));
            Ok(Reply::new(tra!(AGENT_MCP_N_PLURAL_ONE_INDEX_OTHER, n), json!(m)).rows(n))
        }
        ReadOp::CollStats { collection, .. } => {
            check_system(&db, &collection)?;
            let names = [(db.clone(), collection.clone())];
            let cursor = d
                .collection::<Document>(&collection)
                .aggregate(vec![doc! {"$collStats": {"storageStats": {}, "count": {}}}])
                .max_time(ctx.timeout)
                .await
                .map_err(|e| map_err(ctx, &names, e))?;
            let docs: Vec<Document> = cursor.try_collect().await.map_err(|e| map_err(ctx, &names, e))?;
            let st = docs.first().cloned().unwrap_or_default();
            let storage = st
                .get_document("storageStats")
                .ok()
                .cloned()
                .unwrap_or_default();
            let pick = |k: &str| storage.get(k).map(to_json).unwrap_or(Json::Null);
            let mut m = ctx.head(Some(&db));
            m.insert("collection".into(), json!(collection));
            m.insert(
                "stats".into(),
                json!({"count": pick("count"), "size": pick("size"), "avgObjSize": pick("avgObjSize"),
                       "storageSize": pick("storageSize"), "nindexes": pick("nindexes"),
                       "totalIndexSize": pick("totalIndexSize")}),
            );
            Ok(Reply::new(tras!(AGENT_MCP_COLLECTION_STATISTICS), json!(m)).rows(1))
        }
    }
}
