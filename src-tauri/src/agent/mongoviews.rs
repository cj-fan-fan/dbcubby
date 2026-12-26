//! MongoDB views, for the AI tools and 问答 (2.0.0). A view reads another collection (or view)
//! through its own pipeline, and so does every collection a pipeline joins in: the rules for
//! sensitive fields and system collections are about what is really read, not the name given.
//!
//! Before each read the names it uses (the collection, and what `$lookup`, `$graphLookup` and
//! `$unionWith` join in, nested pipelines too) are looked up with `listCollections`, filtered by
//! name: one round trip for a read on collections, one more for each level of views under it.
//! Nothing is kept between reads. Each view is then followed down to the collections under it,
//! and its pipeline is read stage by stage, as the server reads it (the values themselves, not
//! their JSON: `0` written as a 64-bit integer, a double or a decimal leaves a field out like
//! `0`), to see where their sensitive fields end up:
//!
//! - left out (`$project: {email: 0}`, `$unset`, a `$project` that lists other fields): what is
//!   left is read as usual;
//! - kept where it was (the view takes the documents as they are, or adds other fields): read
//!   with the field's usual rules (hidden in results, not filtered or sorted on…);
//! - put anywhere else (renamed, computed, grouped by, joined on): refused, unless the owner
//!   marked the field it goes to on the view (then that field is hidden like any other);
//! - in a pipeline that can't be followed (`$replaceRoot` from the whole document, JavaScript, an
//!   operator or stage not known here, a value whose type the server's rules don't cover, text
//!   made of whole objects on MongoDB 8): refused.
//!
//! Whatever a view does with them, the names marked on the collections under it stay with what
//! it gives: a field of that name is hidden anywhere in the documents and isn't filtered or
//! sorted on, as when the collection is read itself (marking `email` hides `Email`,
//! `profile.email` and `contacts[].email` too, after `$unset: "email"` as well).
//!
//! Conditions the owner wrote into a view (`$match`, `$sort`…) may use sensitive fields: their
//! values don't come out, and the AI can't change the condition. A system collection, MongoDB's
//! own databases or DBCubby's restore collections under a view, or joined in by one, are refused
//! whatever is marked. A name `listCollections` can't tell about (no privilege, an error) isn't
//! read while anything is marked on the connection; with nothing marked it is read as before.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::num::FpCategory;
use std::time::{Duration, Instant};

use mongodb::bson::{doc, Bson, Decimal128, Document};
use serde_json::Value as Json;

use super::deny;
use super::guard::mongo::{own_database, READ_STAGES};
use super::guard::sql::INTERNAL_PREFIX;
use super::mongoexpr::{direct_text, objects_become_text, server_major, text_operator, unknown_operator_but, AWAY};
use super::sensitive::{by_name, by_value, mongo_reference, mongo_related, value_path};
use crate::drivers::mongodb::to_json;
use crate::error::DbError;

/// Views under views followed at most (the server's own limit is 20 as well).
pub const MAX_DEPTH: usize = 20;
/// Collections and views looked up for one read at most.
pub const MAX_NAMES: usize = 200;
/// Steps of following the views of one read at most (views entered, stages followed): a view
/// joined in again and again at every level would otherwise take hours.
pub const MAX_WORK: usize = 20_000;
/// Sensitive values one pipeline may give at most (a view joining the next level in under many
/// names, level after level).
pub const MAX_FLOW: usize = 2_000;
/// What the definitions of one level of views may add up to (`listCollections`'s answer).
const MAX_LISTED: usize = 64 * 1024 * 1024;

/// Collections a pipeline reads besides its own (`$lookup`, `$graphLookup`, `$unionWith`, at any
/// depth), with the database when it names one (`from: {db: "local", coll: "oplog.rs"}`).
pub fn joined(v: &Json, out: &mut Vec<(Option<String>, String)>) {
    match v {
        Json::Object(m) => {
            for (k, val) in m {
                match (k.as_str(), val) {
                    ("$lookup" | "$graphLookup", Json::Object(o)) => {
                        if let Some(from) = o.get("from") {
                            named(from, out);
                        }
                    }
                    ("$unionWith", from) => named(from, out),
                    _ => {}
                }
                joined(val, out);
            }
        }
        Json::Array(a) => a.iter().for_each(|x| joined(x, out)),
        _ => {}
    }
}

/// The names an Atlas Search stage searches in `pipeline` (run on `own`) and in its `$lookup` /
/// `$unionWith` sub-pipelines, at any depth: (database when named, name, stage).
pub fn searched(pipeline: &[Json], own: &(Option<String>, String), out: &mut Vec<(Option<String>, String, String)>) {
    if let Some(stage) = super::guard::mongo::searches(pipeline) {
        out.push((own.0.clone(), own.1.clone(), stage.to_owned()));
    }
    for st in pipeline {
        let Json::Object(m) = st else { continue };
        for (k, body) in m {
            let sub = match k.as_str() {
                "$lookup" => body.get("from").and_then(|f| {
                    let mut n = Vec::new();
                    named(f, &mut n);
                    n.pop()
                }),
                "$unionWith" => {
                    let mut n = Vec::new();
                    named(body, &mut n);
                    n.pop()
                }
                "$facet" => {
                    for p in body.as_object().into_iter().flat_map(|o| o.values()) {
                        if let Json::Array(p) = p {
                            searched(p, own, out);
                        }
                    }
                    None
                }
                _ => None,
            };
            if let (Some(sub), Some(Json::Array(p))) = (sub, body.get("pipeline")) {
                let sub = (sub.0.or_else(|| own.0.clone()), sub.1);
                searched(p, &sub, out);
            }
        }
    }
}

/// The collection a `from` / `$unionWith` names: a name, or `{db, coll}`.
pub fn named(from: &Json, out: &mut Vec<(Option<String>, String)>) {
    let text = |key: &str| from.get(key).and_then(Json::as_str).map(str::to_owned);
    if let Some(coll) = from.as_str().map(str::to_owned).or_else(|| text("coll")) {
        out.push((text("db"), coll));
    }
}

fn system(name: &str) -> bool {
    name.trim().to_ascii_lowercase().starts_with("system.")
}

fn internal(name: &str) -> bool {
    name.to_ascii_lowercase().contains(INTERNAL_PREFIX)
}

/// Never looked up nor read: MongoDB's own databases, system collections, DBCubby's own.
fn closed(db: &str, name: &str) -> bool {
    own_database(db) || system(name) || internal(name)
}

#[derive(Debug, Clone, PartialEq)]
enum Entry {
    /// A collection (a time-series one too), or nothing of that name.
    Collection,
    /// A view, its pipeline as the server keeps it.
    View { on: String, pipeline: Vec<Bson> },
    /// A view whose definition the account may not see.
    Hidden(String),
    /// `listCollections` didn't answer: why.
    Unknown(String),
}

/// What the names of one read are, looked up for that read only.
#[derive(Debug, Default)]
pub struct Catalog {
    entries: HashMap<(String, String), Entry>,
    /// More names than [`MAX_NAMES`]: the read is refused.
    too_many: bool,
    /// The server turns whole objects and arrays into text (`$toString`, MongoDB 8 on): asked
    /// only when a view converts something to text.
    objects_as_text: bool,
}

impl Catalog {
    /// Looks up `names` (database, collection) and, level by level, the names under the views
    /// found: one `listCollections` per database and level, filtered by name. Failures are kept
    /// per name ([`Rules::read`] decides).
    pub async fn look_up(client: &mongodb::Client, names: &[(String, String)], timeout: Duration) -> Catalog {
        let mut cat = Catalog::default();
        let mut next: Vec<(String, String)> = names.to_vec();
        for _ in 0..=MAX_DEPTH {
            next.sort();
            next.dedup();
            next.retain(|k| !cat.entries.contains_key(k) && !closed(&k.0, &k.1));
            if next.is_empty() {
                break;
            }
            // More names than are looked up: as many as fit; what isn't looked up is
            // [`Rules::read`]'s to decide (refused when anything is marked).
            if cat.entries.len() + next.len() > MAX_NAMES {
                cat.too_many = true;
                next.truncate(MAX_NAMES.saturating_sub(cat.entries.len()));
                if next.is_empty() {
                    break;
                }
            }
            let mut by_db: BTreeMap<String, Vec<String>> = BTreeMap::new();
            for (db, n) in next.drain(..) {
                by_db.entry(db).or_default().push(n);
            }
            for (db, names) in by_db {
                let got = list(client, &db, &names, timeout).await;
                for n in names {
                    let e = match &got {
                        Ok(m) => m.get(&n).cloned().unwrap_or(Entry::Collection),
                        Err(why) => Entry::Unknown(why.clone()),
                    };
                    if let Entry::View { on, pipeline } = &e {
                        next.push((db.clone(), on.clone()));
                        let mut j = Vec::new();
                        joined(&to_json(&Bson::Array(pipeline.clone())), &mut j);
                        next.extend(j.into_iter().map(|(d, c)| (d.unwrap_or_else(|| db.clone()), c)));
                    }
                    cat.entries.insert((db.clone(), n), e);
                }
            }
            if cat.too_many {
                break;
            }
        }
        let converts = cat.entries.values().any(|e| matches!(e, Entry::View { pipeline, .. } if pipeline.iter().any(|s| text_operator(s).is_some())));
        if converts {
            cat.objects_as_text = objects_become_text(server_major(client, timeout).await);
        }
        cat
    }

    /// Whether `name` is a view (as far as the lookup could tell).
    /// The names looked up that exist (collections and views), as (database, name).
    pub fn names(&self) -> Vec<(String, String)> {
        self.entries
            .iter()
            .filter(|(_, e)| matches!(e, Entry::Collection | Entry::View { .. }))
            .map(|(k, _)| k.clone())
            .collect()
    }

    pub fn is_view(&self, db: &str, name: &str) -> bool {
        matches!(self.entries.get(&(db.to_owned(), name.to_owned())), Some(Entry::View { .. } | Entry::Hidden(_)))
    }

    /// The pipelines of the views looked up, as JSON arrays.
    pub fn pipelines(&self) -> Vec<Json> {
        self.entries
            .values()
            .filter_map(|e| match e {
                Entry::View { pipeline, .. } => Some(to_json(&Bson::Array(pipeline.clone()))),
                _ => None,
            })
            .collect()
    }

    #[cfg(test)]
    fn with(entries: Vec<(&str, Entry)>) -> Catalog {
        Catalog {
            entries: entries.into_iter().map(|(n, e)| (("d".to_owned(), n.to_owned()), e)).collect(),
            too_many: false,
            objects_as_text: false,
        }
    }
}

fn command_code(e: &mongodb::error::Error) -> Option<i32> {
    match e.kind.as_ref() {
        mongodb::error::ErrorKind::Command(c) => Some(c.code),
        _ => None,
    }
}

/// The whole answer of a cursor command, every batch of it. An answer without a cursor, one
/// that can't be read, one that doesn't end within `timeout` or adds up to more than
/// [`MAX_LISTED`] is an error: nothing of it is used. A cursor left open is closed when it is
/// dropped.
async fn ask(d: &mongodb::Database, cmd: Document, timeout: Duration) -> Result<Vec<Document>, mongodb::error::Error> {
    let all = async {
        let mut cursor = d.run_cursor_command(cmd).await?;
        let mut docs = Vec::new();
        let mut bytes = 0usize;
        while cursor.advance().await? {
            bytes += cursor.current().as_bytes().len();
            if bytes > MAX_LISTED {
                return Err(mongodb::error::Error::custom(tras!(AGENT_MCP_VIEW_DEFINITIONS_TOO_BIG).to_owned()));
            }
            docs.push(cursor.deserialize_current()?);
        }
        Ok(docs)
    };
    tokio::time::timeout(timeout, all)
        .await
        .map_err(|_| mongodb::error::Error::custom(tra!(AGENT_MCP_VIEW_LOOKUP_TIMED_OUT, timeout = timeout.as_secs())))?
}

/// `listCollections` for some names of one database. Without the privilege for it, the account's
/// own collections are listed by name and type only (`authorizedCollections`): a collection is
/// then known as one, a view's definition isn't.
async fn list(client: &mongodb::Client, db: &str, names: &[String], timeout: Duration) -> Result<HashMap<String, Entry>, String> {
    let d = client.database(db);
    let wanted: Vec<Bson> = names.iter().map(|n| Bson::String(n.clone())).collect();
    let batch = i32::try_from(names.len() + 1).unwrap_or(i32::MAX);
    let full = doc! {"listCollections": 1, "filter": {"name": {"$in": wanted.clone()}}, "nameOnly": false, "cursor": {"batchSize": batch}};
    match ask(&d, full, timeout).await {
        Ok(docs) => entries(&docs, None),
        // Unauthorized.
        Err(e) if command_code(&e) == Some(13) => {
            let short = doc! {"listCollections": 1, "filter": {"name": {"$in": wanted}}, "nameOnly": true, "authorizedCollections": true, "cursor": {"batchSize": batch}};
            let no_right = tra!(AGENT_MCP_VIEW_NO_LIST_PRIVILEGE, db);
            let docs = ask(&d, short, timeout).await.map_err(|_| no_right.clone())?;
            entries(&docs, Some(&no_right))
        }
        Err(e) => Err(crate::drivers::mongodb::map_err(e).message),
    }
}

/// The entries of a `listCollections` answer. One without a name makes the whole answer
/// unreadable: the name it was for would be taken for nothing of that name. `no_right`: the
/// answer has names and types only, and a view's definition is kept from the account.
fn entries(docs: &[Document], no_right: Option<&str>) -> Result<HashMap<String, Entry>, String> {
    let mut out = HashMap::new();
    for x in docs {
        let Ok(name) = x.get_str("name") else {
            return Err(tras!(AGENT_MCP_VIEW_LISTED_DEFINITION_UNREADABLE).to_owned());
        };
        let e = match no_right {
            Some(why) if x.get_str("type").ok() == Some("view") => Entry::Hidden(why.to_owned()),
            _ => entry(x),
        };
        out.insert(name.to_owned(), e);
    }
    Ok(out)
}

/// What one entry of `listCollections` is. Collections (time-series ones too) and views are
/// told by `type`; one without it, or of a type not known here, isn't read when anything is
/// marked.
fn entry(x: &Document) -> Entry {
    match x.get_str("type").ok() {
        Some("collection" | "timeseries") => return Entry::Collection,
        Some("view") => {}
        _ => return Entry::Unknown(tras!(AGENT_MCP_VIEW_LISTED_DEFINITION_UNREADABLE).to_owned()),
    }
    let options = x.get_document("options").ok();
    let on = options.and_then(|o| o.get_str("viewOn").ok());
    let pipeline = options.and_then(|o| o.get_array("pipeline").ok());
    match (on, pipeline) {
        (Some(on), Some(p)) => Entry::View { on: on.to_owned(), pipeline: p.clone() },
        _ => Entry::Unknown(tras!(AGENT_MCP_VIEW_LISTED_DEFINITION_UNREADABLE).to_owned()),
    }
}

// ---- Following a view -------------------------------------------------------------------------

/// A sensitive value in the documents a pipeline gives: where it is, and the collection and
/// field it came from. For a name carried along ([`Flow::names`]), `path` is [`by_name`]'s.
#[derive(Debug, Clone)]
struct Field {
    path: String,
    coll: String,
    name: String,
    /// Not a marked field but text the view `coll` made (MongoDB 8, [`text_fields`]): hidden by
    /// value (`Some(true)`, [`by_value`]) or whole (`Some(false)`).
    text: Option<bool>,
}

/// Where a value an expression reads came from: the collection (or view) and field, and whether
/// it is only text a view made ([`Field::text`]).
#[derive(Debug, Clone)]
struct Origin {
    coll: String,
    name: String,
    text: Option<bool>,
}

/// A sensitive value a view put somewhere else (`to`), not marked there yet.
#[derive(Debug, Clone)]
struct Moved {
    to: String,
    coll: String,
    name: String,
    view: String,
    /// The value is text a view made, not a marked field.
    text: bool,
}

#[derive(Debug, Clone, Default)]
struct Flow {
    fields: Vec<Field>,
    moved: Vec<Moved>,
    /// The fields marked on every collection and view read so far, by name: never left out.
    names: Vec<Field>,
}

/// What reading a collection or view gives, for the sensitive-field rules.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Seen {
    /// Where sensitive values are in the documents (hidden there, not filtered on…); text a view
    /// made that may hold whole objects is given with [`by_value`] when only some values need
    /// hiding.
    pub paths: Vec<String>,
    /// The fields of [`Seen::paths`] that are text a view made, not marked fields (MongoDB 8): the
    /// AI is told why they can't be filtered on.
    pub texts: Vec<String>,
    /// The fields marked on what is read and on everything under it, wherever they went.
    pub names: Vec<String>,
    /// Names not looked up, more than [`MAX_NAMES`] in all (nothing marked on the connection,
    /// so they are read as they are, but whether they are views isn't known).
    pub unchecked: Vec<String>,
}

impl Seen {
    /// The paths, and the names they don't cover already as [`by_name`]'s: what the masking and
    /// the reference checks take. Reading a collection itself gives its marks only.
    pub fn all(&self) -> Vec<String> {
        let marked: Vec<String> = self.paths.iter().filter(|p| value_path(p).is_none()).cloned().collect();
        let covered = suffixes(&marked);
        let mut out = self.paths.clone();
        for n in &self.names {
            if !suffixes(std::slice::from_ref(n)).is_subset(&covered) {
                let b = by_name(n);
                if !out.contains(&b) {
                    out.push(b);
                }
            }
        }
        out
    }

    pub fn is_empty(&self) -> bool {
        self.paths.is_empty() && self.names.is_empty()
    }
}

/// The names fields at `paths` may have (`a.b.c` → `c`, `b.c`, `a.b.c`), lower case.
fn suffixes(paths: &[String]) -> HashSet<String> {
    let mut out = HashSet::new();
    for p in paths {
        let parts: Vec<&str> = p.split('.').collect();
        for i in 0..parts.len() {
            out.insert(parts.get(i..).unwrap_or_default().join(".").to_lowercase());
        }
    }
    out
}

/// Why a read is not done.
#[derive(Debug, Clone, PartialEq)]
pub enum Refusal {
    System { view: String, collection: String },
    OwnDatabase { view: String, db: String },
    Internal { view: String, collection: String },
    TooDeep { view: String },
    TooMany,
    Stage { view: String, stage: String },
    /// `text`: the value is text a view made, not a marked field.
    Moved { view: String, collection: String, field: String, to: String, text: bool },
    Unclear { view: String, collection: String, field: String, stage: String, text: bool },
    Unlisted { name: String, why: String },
    /// Following it takes more than [`MAX_WORK`] steps, [`MAX_FLOW`] values or the time limit.
    TooMuch { view: String },
}

impl Refusal {
    /// The refusal as the AI tools give it (agent text).
    pub fn error(&self) -> DbError {
        match self {
            Refusal::System { view, collection } => deny(
                tra!(AGENT_MCP_VIEW_READS_SYSTEM_COLLECTION, view, collection),
                tras!(AGENT_MCP_SYSTEM_COLLECTIONS_ACCOUNTS_ROLES_PASSWORD),
            ),
            Refusal::OwnDatabase { view, db } => {
                deny(tra!(AGENT_MCP_VIEW_READS_OWN_DATABASE, view, db), tras!(AGENT_MCP_READ_COLLECTION_UNDER_VIEW))
            }
            Refusal::Internal { view, collection } => {
                deny(tra!(AGENT_MCP_VIEW_READS_INTERNAL, view, collection), tras!(AGENT_MCP_READ_COLLECTION_UNDER_VIEW))
            }
            Refusal::TooDeep { view } => deny(tra!(AGENT_MCP_VIEW_TOO_DEEP, view, max = MAX_DEPTH), tras!(AGENT_MCP_READ_COLLECTION_UNDER_VIEW)),
            Refusal::TooMany => deny(tra!(AGENT_MCP_VIEW_TOO_MANY_NAMES, max = MAX_NAMES), tras!(AGENT_MCP_VIEW_FEWER_COLLECTIONS)),
            Refusal::Stage { view, stage } => {
                deny(tra!(AGENT_MCP_VIEW_STAGE_NOT_LISTED, view, stage), tras!(AGENT_MCP_READ_COLLECTION_UNDER_VIEW))
            }
            Refusal::Moved { view, collection, field, to, text: false } => deny(
                tra!(AGENT_MCP_VIEW_MOVES_SENSITIVE_FIELD, view, collection, field, to),
                tra!(AGENT_MCP_VIEW_MARK_OR_ANOTHER_VIEW, view, to, field),
            ),
            Refusal::Moved { view, collection, field, to, text: true } => deny(
                tra!(AGENT_MCP_VIEW_MOVES_TEXT_COLUMN, view, collection, field, to),
                tra!(AGENT_MCP_VIEW_TEXT_COLUMN_ANOTHER_VIEW, field),
            ),
            Refusal::Unclear { view, collection, field, stage, text: false } => deny(
                tra!(AGENT_MCP_VIEW_UNCLEAR_SENSITIVE_FIELD, view, stage, collection, field),
                tra!(AGENT_MCP_VIEW_ANOTHER_VIEW, field, collection),
            ),
            Refusal::Unclear { view, collection, field, stage, text: true } => deny(
                tra!(AGENT_MCP_VIEW_UNCLEAR_TEXT_COLUMN, view, stage, collection, field),
                tra!(AGENT_MCP_VIEW_TEXT_COLUMN_ANOTHER_VIEW, field),
            ),
            Refusal::Unlisted { name, why } => deny(tra!(AGENT_MCP_VIEW_UNLISTED, name, why), tras!(AGENT_MCP_VIEW_UNLISTED_HINT)),
            Refusal::TooMuch { view } => deny(tra!(AGENT_MCP_VIEW_TOO_MUCH_WORK, view), tras!(AGENT_MCP_READ_COLLECTION_UNDER_VIEW)),
        }
    }

    /// 问答 hides the result from the AI for these (the owner still sees it) and refuses the
    /// others.
    pub fn hides_only(&self) -> bool {
        matches!(self, Refusal::Moved { .. } | Refusal::Unclear { .. } | Refusal::Unlisted { .. })
    }
}

/// The sensitive field paths marked on a collection or view (database, name).
pub type Marks<'a> = &'a dyn Fn(&str, &str) -> Vec<String>;

/// (database, name, the view reading it, depth).
type MemoKey = (String, String, Option<String>, usize);

/// How the reads of one call are judged.
pub struct Rules<'a> {
    cat: &'a Catalog,
    marks: Marks<'a>,
    /// Something is marked on the connection: a name the lookup can't tell about isn't read.
    any_marks: bool,
    /// What a name gave, by (database, name, the view reading it, depth): a view joined in
    /// many times is followed once.
    memo: RefCell<HashMap<MemoKey, Result<Flow, Refusal>>>,
    /// Steps taken so far ([`MAX_WORK`]).
    work: Cell<usize>,
    /// The connection's time limit, from when the rules were made.
    deadline: Instant,
    /// Names not looked up (see [`Seen::unchecked`]).
    unchecked: RefCell<Vec<String>>,
}

/// `a` and `b` are the same path, or one is inside the other.
fn near(a: &str, b: &str) -> bool {
    let (a, b) = (a.to_lowercase(), b.to_lowercase());
    a == b || a.starts_with(&format!("{b}.")) || b.starts_with(&format!("{a}."))
}

/// Mark `m` covers path `p`: the same, or `p` is inside it.
fn covers(m: &str, p: &str) -> bool {
    let (m, p) = (m.to_lowercase(), p.to_lowercase());
    p == m || p.starts_with(&format!("{m}."))
}

/// The operator that runs JavaScript in `v`, if any.
fn js_operator(v: &Json) -> Option<String> {
    match v {
        Json::Object(m) => m.iter().find_map(|(k, x)| {
            if matches!(k.as_str(), "$where" | "$function" | "$accumulator") {
                Some(k.clone())
            } else {
                js_operator(x)
            }
        }),
        Json::Array(a) => a.iter().find_map(js_operator),
        _ => None,
    }
}

fn has_key(v: &Json, keys: &[&str]) -> bool {
    match v {
        Json::Object(m) => m.iter().any(|(k, x)| keys.contains(&k.as_str()) || has_key(x, keys)),
        Json::Array(a) => a.iter().any(|x| has_key(x, keys)),
        _ => false,
    }
}

/// A stage as `(name, body)`: a document of one field.
fn stage_of(st: &Bson) -> Option<(&str, &Bson)> {
    st.as_document().filter(|d| d.len() == 1).and_then(|d| d.iter().next()).map(|(k, v)| (k.as_str(), v))
}

fn get<'a>(b: &'a Bson, key: &str) -> Option<&'a Bson> {
    b.as_document().and_then(|d| d.get(key))
}

fn text<'a>(b: &'a Bson, key: &str) -> Option<&'a str> {
    get(b, key).and_then(Bson::as_str)
}

/// The first stage of `pipeline` (nested ones too) not on [`READ_STAGES`].
fn unlisted_stage(pipeline: &[Bson], depth: usize) -> Option<String> {
    if depth > 32 {
        return Some("$facet".into());
    }
    for st in pipeline {
        let Some((name, body)) = stage_of(st) else {
            return Some(st.as_document().map(|o| o.keys().cloned().collect::<Vec<_>>().join(" ")).unwrap_or_default());
        };
        if !READ_STAGES.contains(&name) {
            return Some(name.to_owned());
        }
        let nested: Vec<&Bson> = match name {
            "$facet" => body.as_document().map(|f| f.values().collect()).unwrap_or_default(),
            "$lookup" | "$unionWith" => get(body, "pipeline").into_iter().collect(),
            _ => Vec::new(),
        };
        for p in nested {
            match p {
                Bson::Array(p) => {
                    if let Some(s) = unlisted_stage(p, depth + 1) {
                        return Some(s);
                    }
                }
                _ => return Some(name.to_owned()),
            }
        }
    }
    None
}

/// Stages that compute what they give from expressions.
const COMPUTING: &[&str] = &[
    "$project", "$addFields", "$set", "$group", "$bucket", "$bucketAuto", "$sortByCount", "$replaceRoot", "$replaceWith",
    "$setWindowFields", "$fill",
];

/// The field specs of a `$project` / `$addFields` body, nested ones as dotted paths
/// (`{profile: {city: 1}}` → `profile.city`).
fn flatten<'a>(prefix: &str, m: &'a Document, out: &mut Vec<(String, &'a Bson)>) {
    for (k, v) in m {
        let path = if prefix.is_empty() { k.clone() } else { format!("{prefix}.{k}") };
        match v {
            Bson::Document(o) if !o.is_empty() && !o.keys().any(|x| x.starts_with('$')) => flatten(&path, o, out),
            _ => out.push((path, v)),
        }
    }
}

/// What a value in `$project` does, by the server's rules (the same on MongoDB 4.4 to 8).
#[derive(Debug, Clone, Copy, PartialEq)]
enum Spec {
    /// `0` of any number type (`-0`, a decimal `0E+3` too) or `false`: leaves the field out.
    Out,
    /// Another number (negative, NaN and infinities too) or `true`: keeps the field.
    Keep,
    /// An expression, or a value written in (a string, `null`, a date…): sets the field.
    Set,
    /// A type these rules don't cover: not read.
    Unknown,
}

fn spec(v: &Bson) -> Spec {
    let number = |zero: bool| if zero { Spec::Out } else { Spec::Keep };
    match v {
        Bson::Boolean(b) => number(!*b),
        Bson::Int32(n) => number(*n == 0),
        Bson::Int64(n) => number(*n == 0),
        Bson::Double(x) => number(x.classify() == FpCategory::Zero),
        Bson::Decimal128(d) => decimal_zero(d).map_or(Spec::Unknown, number),
        Bson::String(_)
        | Bson::Null
        | Bson::DateTime(_)
        | Bson::Timestamp(_)
        | Bson::ObjectId(_)
        | Bson::Binary(_)
        | Bson::RegularExpression(_)
        | Bson::MinKey
        | Bson::MaxKey
        | Bson::Array(_)
        | Bson::Document(_) => Spec::Set,
        _ => Spec::Unknown,
    }
}

/// Whether a decimal is zero (any sign or exponent); `None` for one that isn't written the
/// usual way (a coefficient of more than 34 digits).
fn decimal_zero(d: &Decimal128) -> Option<bool> {
    let s = d.to_string();
    let m = s.trim_start_matches('-');
    if m == "NaN" || m == "Infinity" {
        return Some(false);
    }
    let mantissa = m.split(['E', 'e']).next().unwrap_or_default();
    let digits: String = mantissa.chars().filter(|c| *c != '.').collect();
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) || digits.trim_start_matches('0').len() > 34 {
        return None;
    }
    Some(digits.bytes().all(|b| b == b'0'))
}

impl Flow {
    fn is_empty(&self) -> bool {
        self.fields.is_empty() && self.moved.is_empty() && self.names.is_empty()
    }

    /// Text fields `view` set ([`text_fields`]): (path, hidden by value).
    fn with_hidden(mut self, paths: &[(String, bool)], view: &str) -> Flow {
        for (p, by_value) in paths {
            self.add_text(p, *by_value, view);
        }
        self
    }

    /// Text that may hold whole objects at `path`, made by view `coll`: hidden by value or whole.
    /// A marked value there stays one; whole wins over by value.
    fn add_text(&mut self, path: &str, by_value: bool, coll: &str) {
        if let Some(f) = self.fields.iter_mut().find(|f| f.path == path) {
            if f.text == Some(true) && !by_value {
                f.text = Some(false);
            }
            return;
        }
        self.fields.push(Field { path: path.to_owned(), coll: coll.to_owned(), name: path.to_owned(), text: Some(by_value) });
    }

    /// The names alone: what a stage that builds new documents gives.
    fn only_names(&self) -> Flow {
        Flow { names: self.names.clone(), ..Flow::default() }
    }

    /// Where each sensitive value may be, with where it came from (and whether it is text a
    /// view made).
    fn origins(&self) -> impl Iterator<Item = (&str, &str, &str, Option<bool>)> {
        self.fields
            .iter()
            .map(|f| (f.path.as_str(), f.coll.as_str(), f.name.as_str(), f.text))
            .chain(self.moved.iter().map(|m| (m.to.as_str(), m.coll.as_str(), m.name.as_str(), m.text.then_some(false))))
            .chain(self.names.iter().map(|f| (f.path.as_str(), f.coll.as_str(), f.name.as_str(), None)))
    }

    /// Where the sensitive values `e` reads came from: the first marked one, or else the text a
    /// view made (hidden by value only if every such field read is).
    fn refs(&self, e: &Bson) -> Option<Origin> {
        let e = to_json(e);
        let hits: Vec<(&str, &str, &str, Option<bool>)> =
            self.origins().filter(|(p, _, _, _)| mongo_reference(&e, &[(*p).to_owned()]).is_some()).collect();
        if let Some((_, c, n, _)) = hits.iter().find(|h| h.3.is_none()) {
            return Some(Origin { coll: (*c).to_owned(), name: (*n).to_owned(), text: None });
        }
        if let Some((_, c, n, _)) = hits.first() {
            let by_value = hits.iter().all(|h| h.3 == Some(true));
            return Some(Origin { coll: (*c).to_owned(), name: (*n).to_owned(), text: Some(by_value) });
        }
        // A field named at run time, or names given as values.
        if has_key(&e, AWAY) {
            return self.origins().next().map(|(_, c, n, t)| Origin { coll: c.to_owned(), name: n.to_owned(), text: t.map(|_| false) });
        }
        None
    }

    /// The collection and field of the first sensitive value at or around field path `path`.
    fn related(&self, path: &str) -> Option<Origin> {
        self.origins()
            .find(|(p, _, _, _)| mongo_related(path, &[(*p).to_owned()]))
            .map(|(_, c, n, t)| Origin { coll: c.to_owned(), name: n.to_owned(), text: t.map(|_| false) })
    }

    fn unclear(&self, view: &str, stage: &str) -> Refusal {
        let o = self.origins().next().map(|(_, c, n, t)| Origin { coll: c.to_owned(), name: n.to_owned(), text: t });
        Self::unclear_by(view, stage, o)
    }

    fn unclear_by(view: &str, stage: &str, o: Option<Origin>) -> Refusal {
        let o = o.unwrap_or(Origin { coll: String::new(), name: String::new(), text: None });
        Refusal::Unclear { view: view.to_owned(), collection: o.coll, field: o.name, stage: stage.to_owned(), text: o.text.is_some() }
    }

    fn moved_to(&mut self, to: &str, o: Origin, view: &str) {
        self.moved.push(Moved { to: to.to_owned(), coll: o.coll, name: o.name, view: view.to_owned(), text: o.text.is_some() });
    }

    /// The value `e` computes from `o`, put at `to` by `view`: a marked value is moved (refused
    /// unless marked there); text a view made stays text, hidden by value when `e` gives it as it
    /// is or only joins it with `$concat` ([`direct_text`]), whole otherwise.
    fn put(&mut self, to: &str, o: Origin, e: &Bson, view: &str) {
        match o.text {
            None => self.moved_to(to, o, view),
            Some(by_value) => self.add_text(to, by_value && direct_text(e), &o.coll),
        }
    }

    /// Leaves out the values at `paths` and inside them (`$unset`, `$project: {x: 0}`). Only
    /// the exact name leaves a field out; the names stay.
    fn remove(&mut self, paths: &[String]) {
        let gone = |p: &str| paths.iter().any(|g| p == g || p.starts_with(&format!("{g}.")));
        self.fields.retain(|f| !gone(&f.path));
        self.moved.retain(|m| !gone(&m.to));
    }

    /// The documents of `other` put under field `at` (`$lookup`'s `as`, a `$facet` name).
    fn nest(&mut self, at: &str, other: Flow) {
        let under = |p: &str| if at.is_empty() { p.to_owned() } else { format!("{at}.{p}") };
        self.add_fields_moved(
            other.fields.into_iter().map(|f| Field { path: under(&f.path), ..f }),
            other.moved.into_iter().map(|m| Moved { to: under(&m.to), ..m }),
        );
        self.add_names(other.names);
    }

    fn append(&mut self, other: Flow) {
        self.add_fields_moved(other.fields.into_iter(), other.moved.into_iter());
        self.add_names(other.names);
    }

    /// Adds what isn't there yet (a view joined in many times adds its values once).
    fn add_fields_moved(&mut self, fields: impl Iterator<Item = Field>, moved: impl Iterator<Item = Moved>) {
        for f in fields {
            if !self.fields.iter().any(|x| x.path == f.path && x.coll == f.coll && x.name == f.name) {
                self.fields.push(f);
            }
        }
        for m in moved {
            if !self.moved.iter().any(|x| x.to == m.to && x.coll == m.coll && x.name == m.name && x.view == m.view) {
                self.moved.push(m);
            }
        }
    }

    fn add_names(&mut self, names: Vec<Field>) {
        for n in names {
            if !self.names.iter().any(|x| x.path == n.path && x.coll == n.coll) {
                self.names.push(n);
            }
        }
    }

    /// The marks on `coll` (a collection or view): its marked fields are sensitive, and a value
    /// moved into a marked field is hidden there like any other.
    fn mark(&mut self, marks: &[String], coll: &str) {
        let mut still = Vec::new();
        for m in self.moved.drain(..) {
            if marks.iter().any(|k| covers(k, &m.to)) {
                self.fields.push(Field { path: m.to, coll: m.coll, name: m.name, text: None });
            } else {
                still.push(m);
            }
        }
        self.moved = still;
        for k in marks {
            self.fields.retain(|f| !(f.text.is_some() && covers(k, &f.path)));
            self.fields.push(Field { path: k.clone(), coll: coll.to_owned(), name: k.clone(), text: None });
            self.add_names(vec![Field { path: by_name(k), coll: coll.to_owned(), name: k.clone(), text: None }]);
        }
    }
}

impl<'a> Rules<'a> {
    /// The rules of one call: `marks` gives the sensitive fields marked on a collection or view;
    /// following views stops at `timeout` from now.
    pub fn new(cat: &'a Catalog, marks: Marks<'a>, any_marks: bool, timeout: Duration) -> Rules<'a> {
        Rules {
            cat,
            marks,
            any_marks,
            memo: RefCell::default(),
            work: Cell::new(0),
            deadline: Instant::now() + timeout,
            unchecked: RefCell::default(),
        }
    }
}

impl Rules<'_> {
    /// The sensitive field paths and names of what reading `name` gives (its own marks
    /// included), or why it is not read. `name` itself has been checked by the caller (system
    /// collections…).
    pub fn read(&self, db: &str, name: &str) -> Result<Seen, Refusal> {
        // Names that couldn't all be looked up: refused when anything is marked; otherwise
        // what was looked up is followed (system collections…) and the rest is read as it is.
        if self.cat.too_many && self.any_marks {
            return Err(Refusal::TooMany);
        }
        self.unchecked.borrow_mut().clear();
        let flow = self.output(db, name, None, 0)?;
        if let Some(m) = flow.moved.first() {
            return Err(Refusal::Moved { view: m.view.clone(), collection: m.coll.clone(), field: m.name.clone(), to: m.to.clone(), text: m.text });
        }
        let mut seen = Seen::default();
        for f in flow.fields {
            if f.text.is_some() && !seen.texts.contains(&f.path) {
                seen.texts.push(f.path.clone());
            }
            let p = if f.text == Some(true) { by_value(&f.path) } else { f.path };
            if !seen.paths.contains(&p) {
                seen.paths.push(p);
            }
        }
        for f in flow.names {
            if !seen.names.contains(&f.name) {
                seen.names.push(f.name);
            }
        }
        seen.unchecked = self.unchecked.borrow().clone();
        Ok(seen)
    }

    /// One step of following `view`: refused past [`MAX_WORK`] steps or the time limit.
    fn step(&self, view: &str) -> Result<(), Refusal> {
        let n = self.work.get() + 1;
        self.work.set(n);
        if n > MAX_WORK || (n.is_multiple_of(64) && Instant::now() > self.deadline) {
            return Err(Refusal::TooMuch { view: view.to_owned() });
        }
        Ok(())
    }

    /// What reading `name` gives. `via`: the view whose pipeline reads it; `depth`: views
    /// entered on the way. Each (name, reader, depth) is followed once per call.
    fn output(&self, db: &str, name: &str, via: Option<&str>, depth: usize) -> Result<Flow, Refusal> {
        self.step(via.unwrap_or(name))?;
        let key = (db.to_owned(), name.to_owned(), via.map(str::to_owned), depth);
        if let Some(r) = self.memo.borrow().get(&key) {
            return r.clone();
        }
        let r = self.output_once(db, name, via, depth);
        self.memo.borrow_mut().insert(key, r.clone());
        r
    }

    fn output_once(&self, db: &str, name: &str, via: Option<&str>, depth: usize) -> Result<Flow, Refusal> {
        let view = via.unwrap_or(name).to_owned();
        if own_database(db) {
            return Err(Refusal::OwnDatabase { view, db: db.to_owned() });
        }
        if system(name) {
            return Err(Refusal::System { view, collection: name.to_owned() });
        }
        if internal(name) {
            return Err(Refusal::Internal { view, collection: name.to_owned() });
        }
        let own = (self.marks)(db, name);
        let mut flow = Flow::default();
        match self.cat.entries.get(&(db.to_owned(), name.to_owned())) {
            // Not looked up, more names than are looked up, nothing marked: read as it is.
            None if self.cat.too_many && !self.any_marks => {
                let mut u = self.unchecked.borrow_mut();
                if !u.iter().any(|x| x == name) {
                    u.push(name.to_owned());
                }
            }
            // Not looked up: more levels of views than are followed.
            None => return Err(Refusal::TooDeep { view }),
            Some(Entry::Collection) => {}
            Some(Entry::Hidden(why) | Entry::Unknown(why)) => {
                if self.any_marks {
                    return Err(Refusal::Unlisted { name: name.to_owned(), why: why.clone() });
                }
            }
            Some(Entry::View { on, pipeline }) => {
                if depth >= MAX_DEPTH {
                    return Err(Refusal::TooDeep { view: name.to_owned() });
                }
                if let Some(stage) = unlisted_stage(pipeline, 0) {
                    return Err(Refusal::Stage { view: name.to_owned(), stage });
                }
                let base = self.output(db, on, Some(name), depth + 1)?;
                flow = self.through(db, name, pipeline, base, depth + 1)?;
            }
        }
        flow.mark(&own, name);
        Ok(flow)
    }

    /// An expression a stage computes with, over documents with sensitive values: refused when
    /// it can't be followed (an operator not known here, text made of whole objects). A field
    /// set to such text (`$project` / `$addFields` / `$set`) is hidden instead ([`text_fields`]).
    fn computable(&self, view: &str, op: &str, e: &Bson, f: &Flow) -> Result<(), Refusal> {
        if f.is_empty() {
            return Ok(());
        }
        if let Some(op) = unknown_operator_but(e, AWAY) {
            return Err(f.unclear(view, &op));
        }
        if self.cat.objects_as_text && !matches!(op, "$project" | "$addFields" | "$set") {
            if let Some(op) = text_operator(e) {
                return Err(f.unclear(view, op));
            }
        }
        Ok(())
    }

    /// Where the sensitive values of `f` are after `view`'s `pipeline`.
    fn through(&self, db: &str, view: &str, pipeline: &[Bson], mut f: Flow, depth: usize) -> Result<Flow, Refusal> {
        for st in pipeline {
            self.step(view)?;
            if f.fields.len() + f.moved.len() > MAX_FLOW {
                return Err(Refusal::TooMuch { view: view.to_owned() });
            }
            let Some((op, body)) = stage_of(st) else {
                return Err(f.unclear(view, "?"));
            };
            // Joins look at the pipelines they run on their own documents.
            if !f.is_empty() && !matches!(op, "$lookup" | "$graphLookup" | "$unionWith" | "$facet") {
                if let Some(js) = js_operator(&to_json(body)) {
                    return Err(f.unclear(view, &js));
                }
            }
            if COMPUTING.contains(&op) {
                self.computable(view, op, body, &f)?;
            }
            let as_text = self.cat.objects_as_text && !f.is_empty() && matches!(op, "$project" | "$addFields" | "$set");
            let as_text = if as_text { text_fields(body) } else { Vec::new() };
            f = match op {
                // Conditions and order: what passes keeps its fields where they were.
                "$match" | "$sort" | "$limit" | "$skip" | "$sample" | "$redact" | "$densify" | "$unwind" => f,
                "$unset" => {
                    let paths: Vec<String> = match body {
                        Bson::String(s) => vec![s.clone()],
                        Bson::Array(a) => a.iter().filter_map(Bson::as_str).map(str::to_owned).collect(),
                        _ => Vec::new(),
                    };
                    f.remove(&paths);
                    f
                }
                "$project" => project(view, body, f)?.with_hidden(&as_text, view),
                "$addFields" | "$set" => add_fields(view, body, f).with_hidden(&as_text, view),
                "$group" => {
                    let mut out = f.only_names();
                    for (k, e) in body.as_document().into_iter().flatten() {
                        if let Some(o) = f.refs(e) {
                            out.put(k, o, e, view);
                        }
                    }
                    out
                }
                "$bucket" | "$bucketAuto" => {
                    let mut out = f.only_names();
                    if let Some(g) = get(body, "groupBy") {
                        if let Some(o) = f.refs(g) {
                            // Bounds of a range, not the values.
                            out.put("_id", o, &Bson::Null, view);
                        }
                    }
                    for (k, e) in get(body, "output").and_then(Bson::as_document).into_iter().flatten() {
                        if let Some(o) = f.refs(e) {
                            out.put(k, o, e, view);
                        }
                    }
                    out
                }
                "$sortByCount" => {
                    let mut out = f.only_names();
                    if let Some(o) = f.refs(body) {
                        out.put("_id", o, body, view);
                    }
                    out
                }
                "$count" | "$collStats" | "$indexStats" => f.only_names(),
                "$replaceRoot" | "$replaceWith" => {
                    let root = if op == "$replaceRoot" { get(body, "newRoot").unwrap_or(&Bson::Null) } else { body };
                    if let Some(o) = f.refs(root) {
                        return Err(Flow::unclear_by(view, op, Some(o)));
                    }
                    f.only_names()
                }
                "$lookup" => self.lookup(db, view, body, f, depth)?,
                "$graphLookup" => self.graph_lookup(db, view, body, f, depth)?,
                "$unionWith" => {
                    let mut src = Vec::new();
                    named(&to_json(body), &mut src);
                    let mut other = match src.into_iter().next() {
                        Some((d, c)) => self.output(d.as_deref().unwrap_or(db), &c, Some(view), depth)?,
                        None => Flow::default(),
                    };
                    if let Some(Bson::Array(p)) = get(body, "pipeline") {
                        other = self.through(db, view, p, other, depth)?;
                    }
                    f.append(other);
                    f
                }
                "$facet" => {
                    let mut out = f.only_names();
                    for (name, p) in body.as_document().into_iter().flatten() {
                        let Bson::Array(p) = p else { continue };
                        let inner = self.through(db, view, p, f.clone(), depth)?;
                        out.nest(name, inner);
                    }
                    out
                }
                "$setWindowFields" => {
                    let before = f.clone();
                    for (k, e) in get(body, "output").and_then(Bson::as_document).into_iter().flatten() {
                        if let Some(o) = before.refs(e) {
                            f.put(k, o, e, view);
                        }
                    }
                    f
                }
                "$fill" => {
                    let before = f.clone();
                    for (k, e) in get(body, "output").and_then(Bson::as_document).into_iter().flatten() {
                        if let Some(o) = get(e, "value").and_then(|v| before.refs(v)) {
                            f.put(k, o, e, view);
                        }
                    }
                    f
                }
                "$geoNear" => {
                    // The distance (and `includeLocs`) come from the location field.
                    let from = match text(body, "key") {
                        Some(k) => f.related(k),
                        None => f.origins().next().map(|(_, c, n, t)| Origin { coll: c.to_owned(), name: n.to_owned(), text: t.map(|_| false) }),
                    };
                    if let Some(o) = from {
                        for out in ["distanceField", "includeLocs"] {
                            if let Some(to) = text(body, out) {
                                f.moved_to(to, o.clone(), view);
                            }
                        }
                    }
                    f
                }
                _ if f.is_empty() => f,
                _ => return Err(f.unclear(view, op)),
            };
        }
        if f.fields.len() + f.moved.len() > MAX_FLOW {
            return Err(Refusal::TooMuch { view: view.to_owned() });
        }
        Ok(f)
    }

    /// What a view's `$lookup` `from` joins in.
    fn joined_in(&self, db: &str, view: &str, body: &Bson, depth: usize) -> Result<Flow, Refusal> {
        let mut src = Vec::new();
        if let Some(from) = get(body, "from") {
            named(&to_json(from), &mut src);
        }
        match src.into_iter().next() {
            Some((d, c)) => self.output(d.as_deref().unwrap_or(db), &c, Some(view), depth),
            None => Ok(Flow::default()),
        }
    }

    fn lookup(&self, db: &str, view: &str, body: &Bson, mut f: Flow, depth: usize) -> Result<Flow, Refusal> {
        if body.as_document().is_none() {
            return Ok(f);
        }
        let at = text(body, "as").unwrap_or("");
        let mut other = self.joined_in(db, view, body, depth)?;
        let vars = get(body, "let");
        if let Some(l) = vars {
            if !f.is_empty() {
                if let Some(js) = js_operator(&to_json(l)) {
                    return Err(f.unclear(view, &js));
                }
            }
            self.computable(view, "$lookup", l, &f)?;
        }
        // Joined on a sensitive field: the documents joined in carry its value.
        let mut on = text(body, "localField").and_then(|l| f.related(l));
        on = on.or_else(|| text(body, "foreignField").and_then(|x| other.related(x)));
        on = on.or_else(|| vars.and_then(|l| f.refs(l)));
        if let Some(Bson::Array(p)) = get(body, "pipeline") {
            // The joined pipeline reads the variables too (`$$a.email` of `let: {a: "$alt"}`).
            if vars.is_some() {
                other.add_names(f.names.clone());
            }
            other = self.through(db, view, p, other, depth)?;
        }
        f.nest(at, other);
        if let Some(x) = on {
            f.moved_to(at, x, view);
        }
        Ok(f)
    }

    fn graph_lookup(&self, db: &str, view: &str, body: &Bson, mut f: Flow, depth: usize) -> Result<Flow, Refusal> {
        if body.as_document().is_none() {
            return Ok(f);
        }
        let at = text(body, "as").unwrap_or("");
        let other = self.joined_in(db, view, body, depth)?;
        if !other.is_empty() {
            if let Some(js) = get(body, "restrictSearchWithMatch").and_then(|m| js_operator(&to_json(m))) {
                return Err(other.unclear(view, &js));
            }
        }
        let start = get(body, "startWith");
        if let Some(s) = start {
            if !f.is_empty() {
                if let Some(js) = js_operator(&to_json(s)) {
                    return Err(f.unclear(view, &js));
                }
            }
            self.computable(view, "$graphLookup", s, &f)?;
        }
        let mut on = start.and_then(|s| f.refs(s));
        for k in ["connectFromField", "connectToField"] {
            on = on.or_else(|| text(body, k).and_then(|x| other.related(x)));
        }
        f.nest(at, other);
        if let Some(x) = on {
            f.moved_to(at, x, view);
        }
        Ok(f)
    }
}

fn project(view: &str, body: &Bson, f: Flow) -> Result<Flow, Refusal> {
    let Bson::Document(m) = body else { return Ok(f) };
    if f.is_empty() {
        return Ok(f);
    }
    let mut specs = Vec::new();
    flatten("", m, &mut specs);
    let mut kinds: Vec<(String, &Bson, Spec)> = Vec::new();
    for (p, v) in specs {
        let k = spec(v);
        if k == Spec::Unknown {
            return Err(f.unclear(view, "$project"));
        }
        kinds.push((p, v, k));
    }
    let others: Vec<&(String, &Bson, Spec)> = kinds.iter().filter(|(p, _, _)| p != "_id").collect();
    let exclusion = if others.is_empty() { kinds.iter().all(|(_, _, k)| *k == Spec::Out) } else { others.iter().all(|(_, _, k)| *k == Spec::Out) };
    let mut f = f;
    if exclusion {
        let gone: Vec<String> = kinds.iter().filter(|(_, _, k)| *k == Spec::Out).map(|(p, _, _)| p.clone()).collect();
        f.remove(&gone);
        return Ok(f);
    }
    // Inclusion: the fields listed (`_id` unless left out) and the computed ones.
    let mut kept: Vec<String> = Vec::new();
    let mut computed: Vec<(String, &Bson)> = Vec::new();
    let mut id = true;
    for (p, v, k) in &kinds {
        if p == "_id" && *k == Spec::Out {
            id = false;
        } else if *k == Spec::Keep || v.as_str() == Some(format!("${p}").as_str()) {
            kept.push(p.clone());
        } else {
            computed.push((p.clone(), v));
        }
    }
    if id && !computed.iter().any(|(c, _)| c == "_id") {
        kept.push("_id".into());
    }
    let mut out = Flow {
        fields: f.fields.iter().filter(|x| kept.iter().any(|k| near(&x.path, k))).cloned().collect(),
        moved: f.moved.iter().filter(|x| kept.iter().any(|k| near(&x.to, k))).cloned().collect(),
        names: f.names.clone(),
    };
    for (c, e) in computed {
        if let Some(o) = f.refs(e) {
            out.put(&c, o, e, view);
        }
    }
    Ok(out)
}

/// The fields a `$project` / `$addFields` body sets with `$toString` / `$convert` in them: on
/// MongoDB 8 they may hold whole objects and arrays as text, which hiding by name can't see
/// into. They aren't filtered or sorted on, and are hidden rather than the view not read: by
/// value when the text is given as it is or only joined with `$concat` (whole objects and arrays
/// keep their `{` / `[` there), whole when anything else works on it (`$substrCP`, `$toUpper`…
/// could cut the brackets off). Returns (path, hidden by value).
fn text_fields(body: &Bson) -> Vec<(String, bool)> {
    let Bson::Document(m) = body else { return Vec::new() };
    let mut specs = Vec::new();
    flatten("", m, &mut specs);
    specs.into_iter().filter(|(_, e)| text_operator(e).is_some()).map(|(p, e)| (p, direct_text(e))).collect()
}

fn add_fields(view: &str, body: &Bson, mut f: Flow) -> Flow {
    let Bson::Document(m) = body else { return f };
    let mut specs = Vec::new();
    flatten("", m, &mut specs);
    let before = f.clone();
    for (c, e) in specs {
        if e.as_str() == Some(format!("${c}").as_str()) {
            continue;
        }
        if let Some(o) = before.refs(e) {
            f.put(&c, o, e, view);
        }
    }
    f
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use mongodb::bson::bson;
    use serde_json::json;

    /// A view of `on`; its pipeline written as JSON (numbers as the shell would: whole ones as
    /// 32-bit integers).
    fn view(on: &str, pipeline: Json) -> Entry {
        let Bson::Array(p) = Bson::try_from(pipeline).unwrap() else { panic!() };
        Entry::View { on: on.into(), pipeline: p }
    }

    fn bview(on: &str, pipeline: Bson) -> Entry {
        let Bson::Array(p) = pipeline else { panic!() };
        Entry::View { on: on.into(), pipeline: p }
    }

    fn marks(_: &str, coll: &str) -> Vec<String> {
        match coll {
            "users" => vec!["email".into(), "profile.phone".into()],
            "v_marked" => vec!["contact".into()],
            _ => Vec::new(),
        }
    }

    fn read(entries: Vec<(&str, Entry)>, name: &str) -> Result<Vec<String>, Refusal> {
        seen(entries, name).map(|s| s.paths)
    }

    fn seen(entries: Vec<(&str, Entry)>, name: &str) -> Result<Seen, Refusal> {
        let cat = Catalog::with(entries);
        Rules::new(&cat, &marks, true, Duration::from_secs(10)).read("d", name)
    }

    fn base() -> Vec<(&'static str, Entry)> {
        vec![("users", Entry::Collection), ("orders", Entry::Collection)]
    }

    fn one(pipeline: Json) -> Result<Vec<String>, Refusal> {
        let mut e = base();
        e.push(("v", view("users", pipeline)));
        read(e, "v")
    }

    fn bone(pipeline: Bson) -> Result<Vec<String>, Refusal> {
        let mut e = base();
        e.push(("v", bview("users", pipeline)));
        read(e, "v")
    }

    #[test]
    fn views_that_leave_sensitive_fields_out() {
        assert_eq!(one(json!([{"$project": {"email": 0, "profile.phone": 0}}])).unwrap(), Vec::<String>::new());
        assert_eq!(one(json!([{"$project": {"email": false, "profile": {"phone": 0}}}])).unwrap(), Vec::<String>::new());
        assert_eq!(one(json!([{"$unset": ["email", "profile.phone"]}])).unwrap(), Vec::<String>::new());
        assert_eq!(one(json!([{"$unset": "profile"}, {"$unset": "email"}])).unwrap(), Vec::<String>::new());
        assert_eq!(one(json!([{"$project": {"name": 1, "profile.city": 1}}])).unwrap(), Vec::<String>::new());
        assert_eq!(one(json!([{"$project": {"_id": 0, "name": 1, "n": {"$size": "$tags"}}}])).unwrap(), Vec::<String>::new());
        assert_eq!(one(json!([{"$group": {"_id": "$city", "n": {"$sum": 1}}}])).unwrap(), Vec::<String>::new());
        assert_eq!(one(json!([{"$count": "n"}])).unwrap(), Vec::<String>::new());
        assert_eq!(one(json!([{"$replaceRoot": {"newRoot": {"n": "$name"}}}])).unwrap(), Vec::<String>::new());
        // Conditions may use them.
        assert_eq!(one(json!([{"$match": {"email": {"$regex": "^a"}}}, {"$sort": {"email": 1}}, {"$unset": ["email", "profile"]}])).unwrap(), Vec::<String>::new());
    }

    /// A `$project` value is read as the server reads it, whatever number type it is written
    /// in (Go's driver writes 64-bit integers): `0` leaves a field out, another number keeps it.
    #[test]
    fn project_values_of_every_number_type() {
        let out = |v: Bson| bone(bson!([{"$project": {"email": v.clone(), "profile.phone": v}}]));
        for zero in [bson!(0_i64), bson!(0.0_f64), bson!(-0.0_f64), bson!(false), Bson::Decimal128("0".parse().unwrap()), Bson::Decimal128("-0".parse().unwrap()), Bson::Decimal128("0E+3".parse().unwrap()), Bson::Decimal128("0.000".parse().unwrap())] {
            assert_eq!(out(zero.clone()).unwrap(), Vec::<String>::new(), "{zero}");
        }
        let keep = |v: Bson| bone(bson!([{"$project": {"name": v.clone(), "profile": v}}]));
        for one in [bson!(1_i64), bson!(-1_i64), bson!(-3), bson!(0.5_f64), bson!(-2.5_f64), bson!(f64::NAN), bson!(f64::INFINITY), bson!(true), Bson::Decimal128("1".parse().unwrap()), Bson::Decimal128("NaN".parse().unwrap()), Bson::Decimal128("1E-6000".parse().unwrap())] {
            assert_eq!(keep(one.clone()).unwrap(), vec!["profile.phone"], "{one}");
        }
        // Only `email: 0` as a 64-bit integer: the rest is still there.
        assert_eq!(bone(bson!([{"$project": {"email": 0_i64}}])).unwrap(), vec!["profile.phone"]);
        assert_eq!(bone(bson!([{"$project": {"_id": 0_i64, "name": 1_i64}}])).unwrap(), Vec::<String>::new());
        // A value written in: the field is set to it, the others are left out.
        for set in [bson!("0"), Bson::Null, bson!([0]), Bson::DateTime(mongodb::bson::DateTime::from_millis(0)), bson!({"$literal": 0})] {
            assert_eq!(bone(bson!([{"$project": {"email": set.clone()}}])).unwrap(), Vec::<String>::new(), "{set}");
        }
        // A type the server's rules here don't cover: not read.
        for odd in [Bson::JavaScriptCode("0".into()), Bson::Symbol("x".into()), Bson::Undefined] {
            assert!(matches!(bone(bson!([{"$project": {"email": odd.clone()}}])), Err(Refusal::Unclear { .. })), "{odd}");
        }
    }

    #[test]
    fn views_that_keep_sensitive_fields_where_they_were() {
        assert_eq!(one(json!([])).unwrap(), vec!["email", "profile.phone"]);
        assert_eq!(one(json!([{"$project": {"email": 0}}])).unwrap(), vec!["profile.phone"]);
        assert_eq!(one(json!([{"$project": {"profile": 1}}])).unwrap(), vec!["profile.phone"]);
        assert_eq!(one(json!([{"$project": {"email": "$email"}}])).unwrap(), vec!["email"]);
        assert_eq!(one(json!([{"$addFields": {"n": 1}}, {"$limit": 5}, {"$unwind": "$tags"}])).unwrap(), vec!["email", "profile.phone"]);
        assert_eq!(one(json!([{"$facet": {"a": [{"$match": {}}]}}])).unwrap(), vec!["a.email", "a.profile.phone"]);
        // Another case isn't the same field: still there.
        assert_eq!(one(json!([{"$project": {"Email": 0, "profile.Phone": 0}}])).unwrap(), vec!["email", "profile.phone"]);
        let mut e = base();
        e.push(("v", view("orders", json!([{"$lookup": {"from": "users", "localField": "uid", "foreignField": "_id", "as": "u"}}]))));
        assert_eq!(read(e, "v").unwrap(), vec!["u.email", "u.profile.phone"]);
        let mut e = base();
        e.push(("v", view("orders", json!([{"$unionWith": {"coll": "users", "pipeline": [{"$project": {"email": 0}}]}}]))));
        assert_eq!(read(e, "v").unwrap(), vec!["profile.phone"]);
    }

    /// The names marked under a view stay with what it gives, whatever it left out or moved.
    #[test]
    fn the_names_marked_under_a_view_stay() {
        let names = |e: Vec<(&str, Entry)>| seen(e, "v").unwrap();
        let mut e = base();
        e.push(("v", view("users", json!([{"$project": {"email": 0, "profile": 0}}]))));
        let s = names(e);
        assert_eq!(s, Seen { paths: vec![], names: vec!["email".into(), "profile.phone".into()], unchecked: vec![], texts: vec![] });
        assert_eq!(s.all(), vec![by_name("email"), by_name("profile.phone")]);
        for p in [
            json!([{"$unset": ["email", "profile"]}]),
            json!([{"$project": {"name": 1, "alt": 1}}]),
            json!([{"$group": {"_id": null, "all": {"$push": "$contacts"}}}]),
            json!([{"$unwind": "$contacts"}, {"$replaceRoot": {"newRoot": "$contacts"}}]),
            json!([{"$project": {"x": {"$arrayElemAt": ["$contacts", 0]}}}]),
            json!([{"$count": "n"}]),
            json!([{"$facet": {"a": [{"$project": {"name": 1}}]}}]),
        ] {
            let mut e = base();
            e.push(("v", view("users", p.clone())));
            assert_eq!(names(e).names, vec!["email", "profile.phone"], "{p}");
        }
        // Joined in, or read through another view.
        let mut e = base();
        e.push(("v_excl", view("users", json!([{"$project": {"email": 0, "profile": 0}}]))));
        e.push(("v", view("orders", json!([{"$lookup": {"from": "v_excl", "localField": "uid", "foreignField": "_id", "as": "u"}}]))));
        assert_eq!(names(e).names, vec!["email", "profile.phone"]);
        let mut e = base();
        e.push(("v_excl", view("users", json!([{"$unset": "email"}]))));
        e.push(("v", view("v_excl", json!([{"$unset": "profile"}]))));
        assert_eq!(names(e).names, vec!["email", "profile.phone"]);
        // On the collection itself the names are its marks: nothing more to hide.
        let s = seen(base(), "users").unwrap();
        assert_eq!(s.all(), vec!["email", "profile.phone"]);
        let mut e = base();
        e.push(("v", view("orders", json!([{"$lookup": {"from": "users", "localField": "uid", "foreignField": "_id", "as": "u"}}]))));
        assert_eq!(seen(e, "v").unwrap().all(), vec!["u.email", "u.profile.phone"]);
        // A field of a marked name, moved after the marked one was left out: moved.
        assert_eq!(moved(one(json!([{"$unset": "email"}, {"$project": {"x": "$alt.email"}}]))), ("email".into(), "x".into()));
        assert_eq!(moved(one(json!([{"$unset": "email"}, {"$group": {"_id": "$contacts.email"}}]))).1, "_id");
        let mut e = base();
        e.push(("v", view("users", json!([{"$unset": "email"}, {"$lookup": {"from": "orders", "localField": "alt.email", "foreignField": "c", "as": "o"}}]))));
        assert_eq!(moved(read(e, "v")).1, "o");
        // The joined pipeline reads a variable's field of a marked name.
        let mut e = base();
        e.push(("v", view("users", json!([{"$unset": ["email", "profile"]}, {"$lookup": {"from": "orders", "let": {"a": "$alt"}, "pipeline": [{"$project": {"z": "$$a.email"}}], "as": "o"}}]))));
        assert_eq!(moved(read(e, "v")).1, "o.z");
        // Names given as values, or a field named at run time.
        assert_eq!(moved(one(json!([{"$unset": ["email", "profile"]}, {"$project": {"kv": {"$objectToArray": "$alt"}}}]))).1, "kv");
    }

    /// Operators not known here, and text made of whole objects (MongoDB 8), over sensitive
    /// data: not followed. Over documents without any, the owner's own.
    #[test]
    fn operators_views_cant_be_followed_through() {
        let unclear = |r: Result<Vec<String>, Refusal>| match r {
            Err(Refusal::Unclear { stage, .. }) => stage,
            other => panic!("{other:?}"),
        };
        assert_eq!(unclear(one(json!([{"$unset": "email"}, {"$project": {"h": {"$toHashedIndexKey": "$alt"}}}]))), "$toHashedIndexKey");
        assert_eq!(unclear(one(json!([{"$project": {"s": {"$bsonSize": "$$ROOT"}}}]))), "$bsonSize");
        let mut e = base();
        e.push(("v", view("orders", json!([{"$project": {"h": {"$toHashedIndexKey": "$item"}}}]))));
        assert_eq!(read(e, "v").unwrap(), Vec::<String>::new());
        let text = |objects_as_text: bool, p: Json| {
            let mut e = base();
            e.push(("v", view("users", p)));
            let mut cat = Catalog::with(e);
            cat.objects_as_text = objects_as_text;
            Rules::new(&cat, &marks, true, Duration::from_secs(10)).read("d", "v").map(|s| s.paths)
        };
        // A field set to such text as it is, or only joined to other text, is hidden by its
        // value (when it may hold an object); worked on any further, whole. Neither can be
        // filtered on.
        let p = json!([{"$unset": ["email", "profile"]}, {"$addFields": {"s": {"$toString": "$alt"}}}]);
        assert_eq!(text(true, p.clone()).unwrap(), vec![by_value("s")]);
        assert_eq!(text(false, p).unwrap(), Vec::<String>::new());
        let p = json!([{"$unset": "email"}, {"$project": {"name": 1, "s": {"$convert": {"input": "$_id", "to": "string"}}, "o": {"t": {"$toString": "$contacts"}}}}]);
        assert_eq!(text(true, p).unwrap(), vec![by_value("s"), by_value("o.t")]);
        let p = json!([{"$unset": "email"}, {"$project": {"l": {"$concat": ["#", {"$toString": "$_id"}, ": ", {"$toString": "$alt"}]}}}]);
        assert_eq!(text(true, p).unwrap(), vec![by_value("l")]);
        let p = json!([{"$unset": "email"}, {"$project": {"l": {"$toUpper": {"$toString": "$alt"}}, "m": {"$substrCP": [{"$toString": "$alt"}, 0, 9]}}}]);
        assert_eq!(text(true, p).unwrap(), vec!["l", "m"]);
        // Renamed later in the view: followed there, the same way.
        let p = json!([{"$set": {"s": {"$toString": "$_id"}}}, {"$match": {"s": "1"}}, {"$project": {"c": "$s"}}]);
        assert_eq!(text(true, p).unwrap(), vec![by_value("c")]);
        let p = json!([{"$set": {"s": {"$toString": "$_id"}}}, {"$project": {"c": {"$toLower": "$s"}}}]);
        assert_eq!(text(true, p).unwrap(), vec!["c"]);
        // Of a sensitive value itself: moved, as before.
        let p = json!([{"$set": {"s": {"$toString": "$email"}}}]);
        assert_eq!(moved(text(true, p)), ("email".into(), "s".into()));
        // Elsewhere: not followed.
        let p = json!([{"$unset": "email"}, {"$group": {"_id": {"$toString": "$alt"}}}]);
        assert_eq!(unclear(text(true, p)), "$toString");
        let p = json!([{"$unset": "email"}, {"$replaceRoot": {"newRoot": {"s": {"$toString": "$$ROOT"}}}}]);
        assert_eq!(unclear(text(true, p)), "$toString");
    }

    fn moved(r: Result<Vec<String>, Refusal>) -> (String, String) {
        match r {
            Err(Refusal::Moved { field, to, .. }) => (field, to),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn views_that_move_a_sensitive_value() {
        assert_eq!(moved(one(json!([{"$project": {"contact": "$email"}}]))), ("email".into(), "contact".into()));
        assert_eq!(moved(one(json!([{"$project": {"x": {"y": "$profile.phone"}}}]))), ("profile.phone".into(), "x.y".into()));
        assert_eq!(moved(one(json!([{"$set": {"e": {"$toUpper": "$email"}}}]))), ("email".into(), "e".into()));
        assert_eq!(moved(one(json!([{"$set": {"p": "$profile"}}]))).1, "p");
        assert_eq!(moved(one(json!([{"$group": {"_id": "$email"}}]))).1, "_id");
        assert_eq!(moved(one(json!([{"$group": {"_id": null, "all": {"$push": "$$ROOT"}}}]))).1, "all");
        assert_eq!(moved(one(json!([{"$sortByCount": "$email"}]))).1, "_id");
        assert_eq!(moved(one(json!([{"$bucketAuto": {"groupBy": "$email", "buckets": 2}}]))).1, "_id");
        assert_eq!(moved(one(json!([{"$facet": {"a": [{"$project": {"e": "$email"}}]}}]))).1, "a.e");
        assert_eq!(moved(one(json!([{"$project": {"x": {"$getField": "email"}}}]))).1, "x");
        assert_eq!(moved(one(json!([{"$project": {"c": "$email"}}, {"$project": {"d": "$c"}}]))).1, "d");
        assert_eq!(moved(one(json!([{"$setWindowFields": {"sortBy": {"a": 1}, "output": {"f": {"$first": "$email"}}}}]))).1, "f");
        assert_eq!(moved(one(json!([{"$lookup": {"from": "orders", "localField": "email", "foreignField": "c", "as": "o"}}]))).1, "o");
        assert_eq!(moved(one(json!([{"$lookup": {"from": "orders", "let": {"e": "$email"}, "pipeline": [], "as": "o"}}]))).1, "o");
        let mut e = base();
        e.push(("v", view("orders", json!([{"$lookup": {"from": "users", "localField": "c", "foreignField": "email", "as": "u"}}]))));
        assert_eq!(moved(read(e, "v")).1, "u");
        let mut e = base();
        e.push(("v", view("orders", json!([{"$lookup": {"from": "users", "pipeline": [{"$project": {"c": "$email"}}], "as": "u"}}]))));
        assert_eq!(moved(read(e, "v")).1, "u.c");
        // Moved in a view under the one read.
        let mut e = base();
        e.push(("v1", view("users", json!([{"$project": {"contact": "$email"}}]))));
        e.push(("v", view("v1", json!([]))));
        assert!(matches!(read(e, "v"), Err(Refusal::Moved { view, .. }) if view == "v1"));
    }

    #[test]
    fn a_moved_value_is_hidden_where_the_owner_marked_it() {
        let mut e = base();
        e.push(("v_marked", view("users", json!([{"$project": {"name": 1, "contact": "$email"}}]))));
        assert_eq!(read(e, "v_marked").unwrap(), vec!["contact"]);
        let mut e = base();
        e.push(("v_marked", view("users", json!([{"$project": {"name": 1, "contact": {"$toLower": "$email"}, "p": "$profile.phone"}}]))));
        assert_eq!(moved(read(e, "v_marked")), ("profile.phone".into(), "p".into()));
    }

    #[test]
    fn pipelines_that_cant_be_followed() {
        let unclear = |r: Result<Vec<String>, Refusal>| match r {
            Err(Refusal::Unclear { stage, collection, .. }) => {
                assert_eq!(collection, "users");
                stage
            }
            other => panic!("{other:?}"),
        };
        assert_eq!(unclear(one(json!([{"$replaceRoot": {"newRoot": {"$mergeObjects": ["$$ROOT", {"k": 1}]}}}]))), "$replaceRoot");
        assert_eq!(unclear(one(json!([{"$replaceWith": "$profile"}]))), "$replaceWith");
        assert_eq!(unclear(one(json!([{"$addFields": {"x": {"$function": {"body": "f", "args": [], "lang": "js"}}}}]))), "$function");
        assert_eq!(unclear(one(json!([{"$match": {"$where": "true"}}]))), "$where");
        assert_eq!(unclear(one(json!([{"$group": {"_id": 1, "a": {"$accumulator": {}}}}]))), "$accumulator");
        assert_eq!(unclear(one(json!([{"$graphLookup": {"from": "orders", "startWith": {"$function": {}}, "connectFromField": "a", "connectToField": "b", "as": "g"}}]))), "$function");
        assert_eq!(unclear(one(json!([{"$lookup": {"from": "orders", "let": {"x": {"$function": {}}}, "pipeline": [], "as": "o"}}]))), "$function");
        // JavaScript can read any field: over documents that still have fields named like the
        // marked ones too.
        assert_eq!(unclear(one(json!([{"$unset": ["email", "profile"]}, {"$addFields": {"x": {"$function": {"body": "f", "args": [], "lang": "js"}}}}]))), "$function");
        // JavaScript over documents without sensitive fields is the owner's own.
        let mut e = base();
        e.push(("v", view("orders", json!([{"$addFields": {"x": {"$function": {"body": "f", "args": [], "lang": "js"}}}}]))));
        assert_eq!(read(e, "v").unwrap(), Vec::<String>::new());
    }

    #[test]
    fn what_views_may_not_read() {
        let mut e = base();
        e.push(("v", view("orders", json!([{"$unionWith": "system.profile"}]))));
        assert_eq!(read(e, "v"), Err(Refusal::System { view: "v".into(), collection: "system.profile".into() }));
        let mut e = base();
        e.push(("v", view("orders", json!([{"$lookup": {"from": "orders", "pipeline": [{"$unionWith": {"coll": "system.js"}}], "as": "x"}}]))));
        assert!(matches!(read(e, "v"), Err(Refusal::System { .. })));
        let mut e = base();
        e.push(("v", view("__dbc_restore_1", json!([]))));
        assert!(matches!(read(e, "v"), Err(Refusal::Internal { .. })));
        let mut e = base();
        e.push(("v", view("orders", json!([{"$lookup": {"from": {"db": "local", "coll": "oplog.rs"}, "pipeline": [], "as": "x"}}]))));
        assert!(matches!(read(e, "v"), Err(Refusal::OwnDatabase { .. })));
        let mut e = base();
        e.push(("v", view("orders", json!([{"$search": {}}]))));
        assert_eq!(read(e, "v"), Err(Refusal::Stage { view: "v".into(), stage: "$search".into() }));
        let mut e = base();
        e.push(("v", view("orders", json!([{"$facet": {"a": [{"$out": "x"}]}}]))));
        assert_eq!(read(e, "v"), Err(Refusal::Stage { view: "v".into(), stage: "$out".into() }));
        // Views under views: followed down to MAX_DEPTH, not further.
        let mut e = base();
        for i in 0..MAX_DEPTH {
            e.push((Box::leak(format!("v{i}").into_boxed_str()), view(if i == 0 { "orders" } else { Box::leak(format!("v{}", i - 1).into_boxed_str()) }, json!([]))));
        }
        let top = format!("v{}", MAX_DEPTH - 1);
        assert_eq!(read(e, &top).unwrap(), Vec::<String>::new());
        let mut e = base();
        for i in 0..=MAX_DEPTH {
            e.push((Box::leak(format!("v{i}").into_boxed_str()), view(if i == 0 { "orders" } else { Box::leak(format!("v{}", i - 1).into_boxed_str()) }, json!([]))));
        }
        assert!(matches!(read(e, &format!("v{MAX_DEPTH}")), Err(Refusal::TooDeep { .. })));
        // Not looked up (beyond the levels looked up).
        assert!(matches!(read(vec![("v", view("nowhere", json!([])))], "v"), Err(Refusal::TooDeep { .. })));
    }

    #[test]
    fn list_answers_read_strictly() {
        use mongodb::bson::doc;
        let docs = vec![
            doc! {"name": "c", "type": "collection"},
            doc! {"name": "t", "type": "timeseries"},
            doc! {"name": "v", "type": "view", "options": {"viewOn": "c", "pipeline": []}},
            doc! {"name": "bad", "type": "view", "options": {"viewOn": "c"}},
            doc! {"name": "old", "options": {"viewOn": "c", "pipeline": []}},
            doc! {"name": "new", "type": "somethingNew"},
        ];
        let m = entries(&docs, None).unwrap();
        assert_eq!(m["c"], Entry::Collection);
        assert_eq!(m["t"], Entry::Collection);
        assert!(matches!(&m["v"], Entry::View { on, .. } if on == "c"));
        // A view without its definition, an entry without a type or of a type not known here:
        // not read when anything is marked (they had been read as collections).
        for n in ["bad", "old", "new"] {
            assert!(matches!(m[n], Entry::Unknown(_)), "{n}: {:?}", m[n]);
        }
        // An entry without a name: the name it was for isn't taken for nothing of that name.
        assert!(entries(&[doc! {"name": "c", "type": "collection"}, doc! {"type": "view"}], None).is_err());
        assert!(entries(&[doc! {"name": 5, "type": "view"}], None).is_err());
        // Names and types only (no right to list collections).
        let m = entries(&[doc! {"name": "c", "type": "collection"}, doc! {"name": "v", "type": "view"}, doc! {"name": "x"}], Some("no")).unwrap();
        assert_eq!(m["c"], Entry::Collection);
        assert_eq!(m["v"], Entry::Hidden("no".into()));
        assert!(matches!(m["x"], Entry::Unknown(_)));
        assert!(entries(&[doc! {"type": "collection"}], Some("no")).is_err());
    }

    #[test]
    fn names_the_lookup_cant_tell_about() {
        let cat = Catalog::with(vec![("v", Entry::Hidden("no".into())), ("c", Entry::Unknown("down".into())), ("users", Entry::Collection)]);
        let marked = Rules::new(&cat, &marks, true, Duration::from_secs(10));
        assert!(matches!(marked.read("d", "v"), Err(Refusal::Unlisted { .. })));
        assert!(matches!(marked.read("d", "c"), Err(Refusal::Unlisted { .. })));
        assert_eq!(marked.read("d", "users").unwrap().paths, vec!["email", "profile.phone"]);
        let none = |_: &str, _: &str| Vec::new();
        let plain = Rules::new(&cat, &none, false, Duration::from_secs(10));
        assert_eq!(plain.read("d", "v").unwrap(), Seen::default());
        assert_eq!(plain.read("d", "c").unwrap(), Seen::default());
        // More names than are looked up: refused when anything is marked; otherwise what was
        // looked up is followed and the rest is read as it is, said in the reply.
        let mut cat = Catalog::with(vec![("users", Entry::Collection), ("w", view("orders", json!([{"$unionWith": "a"}, {"$unionWith": "b"}])))]);
        cat.too_many = true;
        assert_eq!(Rules::new(&cat, &marks, true, Duration::from_secs(10)).read("d", "users"), Err(Refusal::TooMany));
        let s = Rules::new(&cat, &none, false, Duration::from_secs(10)).read("d", "w").unwrap();
        assert_eq!(s.unchecked, vec!["orders", "a", "b"]);
        assert!(s.paths.is_empty());
        cat.entries.insert(("d".into(), "b".into()), view("orders", json!([{"$unionWith": "system.profile"}])));
        assert!(matches!(Rules::new(&cat, &none, false, Duration::from_secs(10)).read("d", "w"), Err(Refusal::System { .. })));
    }

    /// A view joining the view under it many times, level after level: each is followed once,
    /// and the whole check ends within the step limit, fast (it ran for hours before).
    #[test]
    fn views_joined_in_again_and_again() {
        let fan = |f: usize, d: usize, nest: bool| {
            let mut e = base();
            e.push(("x0", view("orders", json!([]))));
            for k in 1..=d {
                let stages: Vec<Json> = (0..f)
                    .map(|i| if nest { json!({"$lookup": {"from": format!("x{}", k - 1), "pipeline": [], "as": format!("a{i}")}}) } else { json!({"$unionWith": format!("x{}", k - 1)}) })
                    .collect();
                e.push((Box::leak(format!("x{k}").into_boxed_str()), view("orders", Json::Array(stages))));
            }
            e.push(("bad", view("users", json!([{"$project": {"c": "$email"}}]))));
            e.push(("top", view("orders", json!([{"$unionWith": format!("x{d}")}, {"$unionWith": "bad"}]))));
            let started = Instant::now();
            let r = read(e, "top");
            (r, started.elapsed())
        };
        for (f, d) in [(8, 8), (4, 18), (16, 6)] {
            let (r, took) = fan(f, d, false);
            assert!(matches!(r, Err(Refusal::Moved { .. })), "{f}×{d}: {r:?}");
            assert!(took < Duration::from_millis(500), "{f}×{d}: {took:?}");
        }
        // Joined under a new name each time: what it gives grows level by level; refused past
        // the limit, fast.
        let mut e = base();
        e.push(("u0", view("users", json!([]))));
        for k in 1..=8 {
            let stages: Vec<Json> = (0..8).map(|i| json!({"$lookup": {"from": format!("u{}", k - 1), "pipeline": [], "as": format!("a{i}")}})).collect();
            e.push((Box::leak(format!("u{k}").into_boxed_str()), view("orders", Json::Array(stages))));
        }
        let started = Instant::now();
        assert!(matches!(read(e, "u8"), Err(Refusal::TooMuch { .. })));
        assert!(started.elapsed() < Duration::from_millis(500), "{:?}", started.elapsed());
        let (r, took) = fan(8, 8, true);
        assert!(matches!(r, Err(Refusal::Moved { .. }) | Err(Refusal::TooMuch { .. })), "{r:?}");
        assert!(took < Duration::from_millis(500), "{took:?}");
        // The step limit itself.
        let mut e = base();
        let many: Vec<Json> = (0..MAX_WORK + 10).map(|_| json!({"$match": {}})).collect();
        e.push(("long", view("users", Json::Array(many))));
        assert!(matches!(read(e, "long"), Err(Refusal::TooMuch { .. })));
    }

    #[test]
    fn marks_on_the_view_itself_count() {
        let cat = Catalog::with(vec![("users", Entry::Collection), ("v_marked", view("users", json!([{"$project": {"email": 0, "profile": 0}}])))]);
        let s = Rules::new(&cat, &marks, true, Duration::from_secs(10)).read("d", "v_marked").unwrap();
        assert_eq!(s.paths, vec!["contact"]);
        assert_eq!(s.names, vec!["email", "profile.phone", "contact"]);
    }
}
