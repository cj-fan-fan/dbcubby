//! Facts collected from the database on request: comments, row estimates, and per column the
//! share of NULLs, roughly how many different values, the common values (when there are 50 or
//! fewer) and the range of numbers and dates. All from a sample (`TABLESAMPLE` / `LIMIT`,
//! MongoDB `$sample`, Redis `SCAN`), each statement under a time limit. Sensitive columns are
//! never read: they are left out of the statements, only their type is kept.

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use super::model::TargetKind;
use crate::agent::sensitive::SensitiveSet;
use crate::drivers::{quote_ident, DbKind, RelationalConnection};
use crate::error::{DbError, DbResult};
use crate::value::Cell;

/// Rows (documents, keys) read per table at most.
pub const SAMPLE_ROWS: u64 = 5000;
pub const MONGO_SAMPLE: i64 = 1000;
pub const REDIS_SAMPLE: usize = 5000;
/// Common values are listed for columns with at most this many different values.
pub const TOP_DISTINCT: usize = 50;
/// Each statement's time limit.
pub const STATEMENT_TIMEOUT: Duration = Duration::from_secs(5);
/// Most columns read per table (the rest only get their type).
pub const MAX_COLUMNS: usize = 120;
/// Longest value kept as a common value / bound.
const MAX_VALUE_CHARS: usize = 100;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TopValue {
    pub value: String,
    /// Share of the sampled rows.
    pub ratio: f64,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ColumnFacts {
    pub name: String,
    pub data_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub comment: Option<String>,
    /// Never read: no values below, only the type.
    pub sensitive: bool,
    /// Key or foreign key column (never offered as an enum).
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub key: bool,
    /// Rows the numbers below are from.
    pub sampled: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub null_ratio: Option<f64>,
    /// Different non-NULL values in the sample.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub distinct: Option<u64>,
    /// Every sampled value was different: the column has at least `distinct` values.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub distinct_more: bool,
    /// Common values, most frequent first (only with ≤ 50 different values).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub top: Vec<TopValue>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub min: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max: Option<String>,
    /// Looks like an enum (integer or short text, few different values).
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub enum_like: bool,
}

impl ColumnFacts {
    /// Drops what was read from the column (it is now sensitive). Whether anything changed.
    /// Marked sensitive and nothing read.
    fn sensitive_empty(&self) -> bool {
        self.sensitive
            && self.top.is_empty()
            && self.min.is_none()
            && self.max.is_none()
            && self.null_ratio.is_none()
            && self.distinct.is_none()
    }

    pub fn forget_values(&mut self) -> bool {
        let had =
            !self.top.is_empty() || self.min.is_some() || self.max.is_some() || !self.sensitive;
        self.top.clear();
        self.min = None;
        self.max = None;
        self.enum_like = false;
        self.null_ratio = None;
        self.distinct = None;
        self.distinct_more = false;
        self.sampled = 0;
        self.sensitive = true;
        had
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct TableFacts {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub schema: Option<String>,
    pub name: String,
    pub kind: TargetKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub comment: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rows_estimate: Option<u64>,
    /// Redis: the keys' type(s).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key_type: Option<String>,
    /// Rows / documents / keys looked at.
    pub sampled: u64,
    /// How the sample was taken, in words (`TABLESAMPLE SYSTEM (1%) LIMIT 5000`).
    #[serde(skip_serializing_if = "String::is_empty")]
    pub method: String,
    pub columns: Vec<ColumnFacts>,
    pub collected_at: i64,
    /// The sample could not be read (time limit, permission…); comments and types are still here.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl TableFacts {
    pub fn column(&self, name: &str) -> Option<&ColumnFacts> {
        self.columns.iter().find(|c| c.name == name)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct DbFacts {
    pub collected_at: i64,
    pub tables: Vec<TableFacts>,
}

impl DbFacts {
    pub fn table(&self, schema: Option<&str>, name: &str) -> Option<&TableFacts> {
        self.tables.iter().find(|t| {
            t.name == name
                && (schema.is_none() || t.schema.is_none() || t.schema.as_deref() == schema)
        })
    }
}

// ---- What a column's values say ---------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Category {
    Integer,
    Number,
    Temporal,
    Text,
    Bool,
    /// Binary, JSON, arrays, geometry…: counted, never listed.
    Other,
}

/// What a column's type is, from the type name the catalog gives.
pub fn category(data_type: &str) -> Category {
    let t = data_type.to_lowercase();
    let t = t.trim();
    if t.ends_with("[]") || t.starts_with("array") {
        return Category::Other;
    }
    let base = t.split(['(', ' ']).next().unwrap_or("");
    match base {
        "int" | "integer" | "int2" | "int4" | "int8" | "smallint" | "bigint" | "tinyint"
        | "mediumint" | "serial" | "bigserial" | "smallserial" | "long" => Category::Integer,
        "bool" | "boolean" => Category::Bool,
        "numeric" | "decimal" | "real" | "float" | "float4" | "float8" | "double" | "money"
        | "dec" => Category::Number,
        "date" | "time" | "timestamp" | "timestamptz" | "datetime" | "timetz" | "year"
        | "interval" => Category::Temporal,
        "char" | "varchar" | "text" | "character" | "nchar" | "nvarchar" | "tinytext"
        | "mediumtext" | "longtext" | "citext" | "enum" | "set" | "uuid" | "string" | "name"
        | "bpchar" | "clob" | "varchar2" => Category::Text,
        "" => Category::Text,
        _ if base.contains("int") => Category::Integer,
        _ if base.contains("char") || base.contains("text") || base.contains("clob") => {
            Category::Text
        }
        _ if base.contains("real") || base.contains("floa") || base.contains("doub") => {
            Category::Number
        }
        _ => Category::Other,
    }
}

/// Fills a column's numbers from the sampled values (`None` = NULL, `Some(None)` = a value
/// that cannot be listed: binary).
pub fn summarize(c: &mut ColumnFacts, values: &[Option<Option<&str>>], sample_full: bool) {
    let cat = category(&c.data_type);
    let total = values.len() as u64;
    c.sampled = total;
    if total == 0 {
        return;
    }
    let nulls = values.iter().filter(|v| v.is_none()).count() as u64;
    c.null_ratio = Some(round(nulls as f64 / total as f64));
    let mut counts: HashMap<&str, u64> = HashMap::new();
    let mut unlisted = 0u64;
    for v in values.iter().flatten() {
        match v {
            Some(s) if s.chars().count() <= MAX_VALUE_CHARS => *counts.entry(s).or_default() += 1,
            _ => unlisted += 1,
        }
    }
    let non_null = total - nulls;
    let distinct = counts.len() as u64 + unlisted;
    c.distinct = Some(distinct);
    // Every value different in a sample that stopped at the limit: there are more.
    c.distinct_more = sample_full && non_null > 0 && distinct == non_null;
    if cat != Category::Other && unlisted == 0 && counts.len() <= TOP_DISTINCT && !counts.is_empty()
    {
        let mut top: Vec<(&str, u64)> = counts.iter().map(|(k, v)| (*k, *v)).collect();
        top.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
        c.top = top
            .into_iter()
            .map(|(v, n)| TopValue {
                value: v.to_owned(),
                ratio: round(n as f64 / total as f64),
            })
            .collect();
    }
    match cat {
        Category::Integer | Category::Number => {
            let nums: Vec<(f64, &str)> = counts
                .keys()
                .filter_map(|s| s.trim().parse::<f64>().ok().map(|n| (n, *s)))
                .collect();
            c.min = nums
                .iter()
                .min_by(|a, b| a.0.total_cmp(&b.0))
                .map(|x| x.1.to_owned());
            c.max = nums
                .iter()
                .max_by(|a, b| a.0.total_cmp(&b.0))
                .map(|x| x.1.to_owned());
        }
        Category::Temporal => {
            // ISO-style text sorts like the dates themselves.
            c.min = counts.keys().min().map(|s| (*s).to_owned());
            c.max = counts.keys().max().map(|s| (*s).to_owned());
        }
        _ => {}
    }
    c.enum_like = looks_like_enum(c, cat, non_null);
}

/// An integer or short-text column with few different values, seen often enough: likely codes
/// whose meaning is worth writing down (`1` = 待支付).
pub fn looks_like_enum(c: &ColumnFacts, cat: Category, non_null: u64) -> bool {
    if c.sensitive || c.key || c.distinct_more {
        return false;
    }
    let Some(d) = c.distinct else { return false };
    let short_text = cat == Category::Text && c.top.iter().all(|t| t.value.chars().count() <= 32);
    let name = c.name.to_lowercase();
    if name == "id"
        || name.ends_with("_id")
        || name.ends_with("id") && name.len() > 2 && cat == Category::Integer && d > 10
    {
        return false;
    }
    (cat == Category::Integer || short_text)
        && (2..=20).contains(&d)
        && non_null >= 10
        && !c.top.is_empty()
        // Repeats: on average each value at least three times.
        && non_null >= d * 3
}

fn round(x: f64) -> f64 {
    (x * 10_000.0).round() / 10_000.0
}

// ---- SQL ---------------------------------------------------------------------------------

/// One table to sample, as planned before running (shown before a production run).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Planned {
    pub schema: Option<String>,
    pub name: String,
    /// The statement that reads the sample; `None` when nothing is read (only sensitive
    /// columns, or no columns).
    pub sql: Option<String>,
    pub method: String,
    #[serde(skip)]
    pub columns: Vec<ColumnFacts>,
    #[serde(skip)]
    pub read: Vec<String>,
    /// How each column of `read` is read (same order).
    #[serde(skip)]
    pub modes: Vec<ReadMode>,
    #[serde(skip)]
    pub comment: Option<String>,
    #[serde(skip)]
    pub rows_estimate: Option<u64>,
}

fn qi(kind: DbKind, s: &str) -> String {
    quote_ident(s, if kind == DbKind::Mysql { '`' } else { '"' })
}

/// How a column is read for its facts: never more than is needed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadMode {
    /// Numbers, dates, booleans: the value (short).
    Whole,
    /// Text: the first 101 characters (longer values are never listed anyway).
    Prefix,
    /// Binary, JSON, arrays, geometry…: only whether it is NULL.
    NullOnly,
}

/// Characters of a text value read (one more than is ever listed, to see it is longer).
pub const PREFIX_CHARS: usize = MAX_VALUE_CHARS + 1;

pub fn read_mode(kind: DbKind, data_type: &str) -> ReadMode {
    match category(data_type) {
        Category::Other => ReadMode::NullOnly,
        // SQLite keeps any value in any column: always cut.
        _ if kind == DbKind::Sqlite => ReadMode::Prefix,
        Category::Text => ReadMode::Prefix,
        _ => ReadMode::Whole,
    }
}

/// The select-list expression for a column read in `mode`.
pub fn read_expr(kind: DbKind, column: &str, mode: ReadMode) -> String {
    let c = qi(kind, column);
    match (mode, kind) {
        (ReadMode::Whole, _) => c,
        (ReadMode::Prefix, DbKind::Postgres) => format!("left({c}::text, {PREFIX_CHARS})"),
        (ReadMode::Prefix, DbKind::Mysql) => format!("LEFT({c}, {PREFIX_CHARS})"),
        (ReadMode::Prefix, _) => format!("substr({c}, 1, {PREFIX_CHARS})"),
        (ReadMode::NullOnly, _) => format!("CASE WHEN {c} IS NULL THEN NULL ELSE 1 END"),
    }
}

/// Drops what was read from the columns of `t` that are sensitive in `set` (and from every
/// column of a table agents may not read). Whether anything changed.
pub fn scrub(t: &mut TableFacts, database: &str, set: &SensitiveSet) -> bool {
    let db = Some(database).filter(|d| !d.is_empty());
    let blocked = set.blocked.contains(&t.name.to_lowercase());
    let mut changed = false;
    match t.kind {
        TargetKind::KeyPattern => {}
        TargetKind::Collection => {
            let fields = set.fields(db, &t.name);
            for c in &mut t.columns {
                if mongo_path_sensitive(&c.name, &fields) && !c.sensitive_empty() {
                    changed |= c.forget_values();
                }
            }
        }
        TargetKind::Table => {
            for c in &mut t.columns {
                if (blocked || set.column(db, t.schema.as_deref(), &t.name, &c.name))
                    && !c.sensitive_empty()
                {
                    changed |= c.forget_values();
                }
            }
        }
    }
    changed
}

/// MongoDB: whether a field path is under a sensitive one (or has a sensitive bare name).
pub fn mongo_path_sensitive(path: &str, sens: &[String]) -> bool {
    let last = path.rsplit('.').next().unwrap_or(path);
    sens.iter().any(|s| {
        path == s
            || path.starts_with(&format!("{s}."))
            || (!s.contains('.') && last.eq_ignore_ascii_case(s))
    })
}

/// The sampling statements for the tables of an ER model (comments, types and row estimates
/// come from the model; nothing else is read for planning).
pub fn plan_sql(
    kind: DbKind,
    database: &str,
    model: &crate::er::model::ErModel,
    sens: &SensitiveSet,
    only: Option<&[(Option<String>, String)]>,
) -> Vec<Planned> {
    let mut out = Vec::new();
    for t in model.tables.iter().filter(|t| !t.external) {
        if let Some(only) = only {
            if !only
                .iter()
                .any(|(s, n)| n == &t.key.name && (s.is_none() || s == &t.key.schema))
            {
                continue;
            }
        }
        let sdb = Some(database).filter(|d| !d.is_empty());
        // A table agents may not read at all (SQLite FTS over sensitive data and its
        // shadow tables): only the types.
        let blocked = sens.blocked.contains(&t.key.name.to_lowercase());
        let mut columns = Vec::new();
        let mut read = Vec::new();
        let mut modes = Vec::new();
        for c in &t.columns {
            let sensitive =
                blocked || sens.column(sdb, t.key.schema.as_deref(), &t.key.name, &c.name);
            if !sensitive && read.len() < MAX_COLUMNS {
                read.push(c.name.clone());
                modes.push(read_mode(kind, &c.data_type));
            }
            columns.push(ColumnFacts {
                name: c.name.clone(),
                data_type: c.data_type.clone(),
                comment: c.comment.clone().filter(|s| !s.trim().is_empty()),
                sensitive,
                key: c.pk || c.fk,
                ..Default::default()
            });
        }
        let from = match &t.key.schema {
            Some(s) => format!("{}.{}", qi(kind, s), qi(kind, &t.key.name)),
            None => qi(kind, &t.key.name),
        };
        let (sample, method) = match (kind, t.rows) {
            (DbKind::Postgres, Some(rows)) if rows > SAMPLE_ROWS * 10 => {
                let pct = (SAMPLE_ROWS as f64 * 3.0 / rows as f64 * 100.0).clamp(0.0001, 100.0);
                let pct = format!("{pct:.4}");
                (
                    format!(" TABLESAMPLE SYSTEM ({pct})"),
                    format!("TABLESAMPLE SYSTEM ({pct}%) + LIMIT {SAMPLE_ROWS}"),
                )
            }
            _ => (String::new(), format!("LIMIT {SAMPLE_ROWS}")),
        };
        let sql = (!read.is_empty()).then(|| {
            let cols: Vec<String> = read
                .iter()
                .zip(&modes)
                .map(|(c, m)| read_expr(kind, c, *m))
                .collect();
            format!(
                "SELECT {} FROM {from}{sample} LIMIT {SAMPLE_ROWS}",
                cols.join(", ")
            )
        });
        let method = if blocked {
            trs!(NOTES_NOT_READ_FULL_TEXT_INDEX).to_owned()
        } else {
            method
        };
        out.push(Planned {
            schema: t.key.schema.clone(),
            name: t.key.name.clone(),
            sql,
            method,
            columns,
            read,
            modes,
            comment: t.comment.clone().filter(|s| !s.trim().is_empty()),
            rows_estimate: t.rows,
        });
    }
    out
}

/// Statements run once on the collecting connection before the samples (`mariadb`: the
/// MySQL connection reaches MariaDB, which names the time limit differently). Each must
/// succeed: no sample is read without a time limit on the server.
pub fn session_setup(kind: DbKind, mariadb: bool) -> Vec<String> {
    match kind {
        DbKind::Mysql => vec![crate::health::mysql_statement_limit(
            mariadb,
            STATEMENT_TIMEOUT,
        )],
        _ => Vec::new(),
    }
}

/// Reads one planned sample and fills its facts.
pub async fn run_planned(
    kind: DbKind,
    rel: &dyn RelationalConnection,
    p: &Planned,
    now: i64,
) -> TableFacts {
    let mut t = TableFacts {
        schema: p.schema.clone(),
        name: p.name.clone(),
        kind: TargetKind::Table,
        comment: p.comment.clone(),
        rows_estimate: p.rows_estimate,
        method: p.method.clone(),
        columns: p.columns.clone(),
        collected_at: now,
        ..Default::default()
    };
    let Some(sql) = &p.sql else { return t };
    let rows = match read_sample(kind, rel, sql).await {
        Ok(r) => r,
        Err(e) => {
            t.error = Some(e.message);
            return t;
        }
    };
    t.sampled = rows.len() as u64;
    let full = rows.len() as u64 >= SAMPLE_ROWS;
    for (i, name) in p.read.iter().enumerate() {
        if p.modes.get(i) == Some(&ReadMode::NullOnly) {
            let nulls = rows
                .iter()
                .filter(|r| matches!(r.get(i), None | Some(Cell::Null)))
                .count() as u64;
            if let Some(c) = t.columns.iter_mut().find(|c| &c.name == name) {
                c.sampled = rows.len() as u64;
                if !rows.is_empty() {
                    c.null_ratio = Some(round(nulls as f64 / rows.len() as f64));
                }
            }
            continue;
        }
        let values: Vec<Option<Option<&str>>> = rows
            .iter()
            .map(|r| match r.get(i) {
                None | Some(Cell::Null) => None,
                Some(Cell::Text(s)) => Some(Some(s.as_str())),
                Some(Cell::Blob { .. }) => Some(None),
            })
            .collect();
        if let Some(c) = t.columns.iter_mut().find(|c| &c.name == name) {
            summarize(c, &values, full);
        }
    }
    t
}

async fn read_sample(
    kind: DbKind,
    rel: &dyn RelationalConnection,
    sql: &str,
) -> DbResult<Vec<Vec<Cell>>> {
    match kind {
        DbKind::Postgres => {
            rel.execute("BEGIN READ ONLY", 0).await?;
            let r = async {
                rel.execute(
                    &format!(
                        "SET LOCAL statement_timeout = {}",
                        STATEMENT_TIMEOUT.as_millis()
                    ),
                    0,
                )
                .await?;
                rel.execute(sql, SAMPLE_ROWS as usize).await
            }
            .await;
            let _ = rel.execute("ROLLBACK", 0).await;
            Ok(r?.into_iter().next().map(|q| q.rows).unwrap_or_default())
        }
        _ => {
            let run = rel.execute(sql, SAMPLE_ROWS as usize);
            match tokio::time::timeout(STATEMENT_TIMEOUT + Duration::from_secs(1), run).await {
                Ok(r) => Ok(r?.into_iter().next().map(|q| q.rows).unwrap_or_default()),
                Err(_) => {
                    let _ = rel.cancel().await;
                    Err(DbError::query(tr!(
                        NOTES_SAMPLING_TOOK_OVER_SECONDS_WAS,
                        seconds = STATEMENT_TIMEOUT.as_secs()
                    )))
                }
            }
        }
    }
}

// ---- MongoDB -----------------------------------------------------------------------------

pub fn mongo_statement(collection: &str) -> String {
    format!("db.getCollection({}).aggregate([{{$sample: {{size: {MONGO_SAMPLE}}}}}], {{maxTimeMS: {}}})",
        serde_json::to_string(collection).unwrap_or_default(), STATEMENT_TIMEOUT.as_millis())
}

/// Facts of one collection from sampled documents. Sensitive field paths (and what is under
/// them) keep only their types.
pub fn mongo_facts(
    name: &str,
    count: Option<u64>,
    docs: &[mongodb::bson::Document],
    sensitive: &[String],
    now: i64,
) -> TableFacts {
    use mongodb::bson::Bson;
    #[derive(Default)]
    struct Acc {
        types: BTreeMap<&'static str, u64>,
        values: Vec<Option<Option<String>>>,
    }
    fn is_sensitive(path: &str, sens: &[String]) -> bool {
        mongo_path_sensitive(path, sens)
    }
    fn walk(
        prefix: &str,
        d: &mongodb::bson::Document,
        acc: &mut BTreeMap<String, Acc>,
        sens: &[String],
        depth: usize,
    ) {
        for (k, v) in d {
            let path = if prefix.is_empty() {
                k.clone()
            } else {
                format!("{prefix}.{k}")
            };
            let a = acc.entry(path.clone()).or_default();
            *a.types
                .entry(crate::agent::mongotools::bson_type(v))
                .or_default() += 1;
            let hidden = is_sensitive(&path, sens);
            a.values.push(match v {
                Bson::Null => None,
                _ if hidden => Some(None),
                Bson::String(s) => Some(Some(s.clone())),
                Bson::Int32(n) => Some(Some(n.to_string())),
                Bson::Int64(n) => Some(Some(n.to_string())),
                Bson::Double(n) => Some(Some(n.to_string())),
                Bson::Boolean(b) => Some(Some(b.to_string())),
                Bson::DateTime(t) => Some(Some(t.try_to_rfc3339_string().unwrap_or_default())),
                Bson::Decimal128(n) => Some(Some(n.to_string())),
                _ => Some(None),
            });
            if hidden || depth >= 6 {
                continue;
            }
            if let Bson::Document(sub) = v {
                walk(&path, sub, acc, sens, depth + 1);
            }
        }
    }
    let mut acc: BTreeMap<String, Acc> = BTreeMap::new();
    for d in docs {
        walk("", d, &mut acc, sensitive, 0);
    }
    let n = docs.len() as u64;
    let mut columns = Vec::new();
    for (path, a) in acc.iter().take(500) {
        let main_type = a
            .types
            .iter()
            .max_by_key(|(_, n)| **n)
            .map(|(t, _)| *t)
            .unwrap_or("");
        let data_type = a.types.keys().cloned().collect::<Vec<_>>().join(" | ");
        let mut c = ColumnFacts {
            name: path.clone(),
            data_type: data_type.clone(),
            sensitive: is_sensitive(path, sensitive),
            key: path == "_id",
            ..Default::default()
        };
        if !c.sensitive {
            // Missing in a document counts as NULL.
            let mut values: Vec<Option<Option<&str>>> = a
                .values
                .iter()
                .map(|v| v.as_ref().map(|x| x.as_deref()))
                .collect();
            values.extend(std::iter::repeat_n(
                None,
                (n as usize).saturating_sub(a.values.len()),
            ));
            // Category from the main type.
            let ty = match main_type {
                "int" | "long" => "bigint",
                "double" | "decimal" => "double",
                "date" => "timestamp",
                "string" => "text",
                "bool" => "bool",
                _ => "other",
            };
            c.data_type = ty.to_owned();
            summarize(&mut c, &values, false);
            c.data_type = data_type;
        }
        columns.push(c);
    }
    TableFacts {
        schema: None,
        name: name.to_owned(),
        kind: TargetKind::Collection,
        rows_estimate: count,
        sampled: n,
        method: format!("$sample {MONGO_SAMPLE}"),
        columns,
        collected_at: now,
        ..Default::default()
    }
}

// ---- Redis -------------------------------------------------------------------------------

/// The pattern of a key: segments that look like ids (numbers, uuids, hex, long mixed
/// letters and digits) become `*`. `user:1001:profile` → `user:*:profile`.
pub fn key_pattern(key: &str) -> String {
    key.split(':')
        .map(|seg| if id_like(seg) { "*" } else { seg })
        .collect::<Vec<_>>()
        .join(":")
}

fn id_like(seg: &str) -> bool {
    if seg.is_empty() {
        return false;
    }
    let digits = seg.chars().filter(char::is_ascii_digit).count();
    if digits == seg.len() {
        return true;
    }
    let hex = seg.chars().all(|c| c.is_ascii_hexdigit() || c == '-');
    if hex && seg.len() >= 8 && digits > 0 {
        return true;
    }
    // Emails, phone-ish and tokens: long with digits mixed in.
    (seg.len() >= 6 && digits * 3 >= seg.len()) || seg.contains('@') || seg.len() >= 24
}

/// Facts of a Redis database from scanned keys (name, type): one entry per key pattern,
/// with how many of the scanned keys have it and their types. No values are read.
pub fn redis_facts(
    keys: &[(String, String)],
    total_keys: Option<u64>,
    now: i64,
) -> Vec<TableFacts> {
    let mut groups: BTreeMap<String, (u64, BTreeMap<String, u64>)> = BTreeMap::new();
    for (k, ty) in keys {
        let g = groups.entry(key_pattern(k)).or_default();
        g.0 += 1;
        *g.1.entry(ty.clone()).or_default() += 1;
    }
    let scanned = keys.len() as u64;
    let mut list: Vec<_> = groups.into_iter().collect();
    list.sort_by(|a, b| b.1 .0.cmp(&a.1 .0).then(a.0.cmp(&b.0)));
    list.truncate(300);
    list.into_iter()
        .map(|(pattern, (n, types))| TableFacts {
            name: pattern,
            kind: TargetKind::KeyPattern,
            rows_estimate: total_keys
                .filter(|_| scanned > 0)
                .map(|t| ((n as f64 / scanned as f64) * t as f64).round() as u64),
            key_type: Some(types.keys().cloned().collect::<Vec<_>>().join(" | ")),
            sampled: n,
            method: tr!(NOTES_SCAN_UP_REDIS_SAMPLE_KEYS, REDIS_SAMPLE),
            collected_at: now,
            ..Default::default()
        })
        .collect()
}

/// A shared stop flag and progress for one collection run.
pub struct Run<'a> {
    pub cancel: &'a AtomicBool,
    pub progress: &'a (dyn Fn(usize, usize, &str) + Send + Sync),
    /// The statements the owner saw and confirmed (production): the run refuses when its
    /// plan is not the same.
    pub expect: Option<Vec<String>>,
    /// The sensitive marks as they are now (read again before the facts are written).
    pub marks_now: Option<&'a (dyn Fn() -> Vec<crate::agent::access::Sensitive> + Send + Sync)>,
}

impl<'a> Run<'a> {
    pub fn new(
        cancel: &'a AtomicBool,
        progress: &'a (dyn Fn(usize, usize, &str) + Send + Sync),
    ) -> Self {
        Self {
            cancel,
            progress,
            expect: None,
            marks_now: None,
        }
    }

    pub fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::SeqCst)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn col(name: &str, ty: &str) -> ColumnFacts {
        ColumnFacts {
            name: name.into(),
            data_type: ty.into(),
            ..Default::default()
        }
    }

    fn vals(v: &[Option<&'static str>]) -> Vec<Option<Option<&'static str>>> {
        v.iter().map(|x| x.map(Some)).collect()
    }

    #[test]
    fn categories() {
        assert_eq!(category("integer"), Category::Integer);
        assert_eq!(category("bigint unsigned"), Category::Integer);
        assert_eq!(category("tinyint(1)"), Category::Integer);
        assert_eq!(category("numeric(10,2)"), Category::Number);
        assert_eq!(category("timestamp with time zone"), Category::Temporal);
        assert_eq!(category("character varying(20)"), Category::Text);
        assert_eq!(category("jsonb"), Category::Other);
        assert_eq!(category("bytea"), Category::Other);
        assert_eq!(category("integer[]"), Category::Other);
        assert_eq!(category("BLOB"), Category::Other);
    }

    #[test]
    fn status_codes_look_like_an_enum() {
        let mut c = col("status", "smallint");
        let mut v = Vec::new();
        for i in 0..100 {
            v.push(Some(["1", "2", "3"][i % 3]));
        }
        v.push(None);
        summarize(&mut c, &vals(&v), false);
        assert!(c.enum_like);
        assert_eq!(c.distinct, Some(3));
        assert_eq!(c.top.len(), 3);
        assert_eq!(c.top[0].value, "1");
        assert!((c.null_ratio.unwrap() - 1.0 / 101.0).abs() < 0.001);
        assert_eq!(c.min.as_deref(), Some("1"));
        assert_eq!(c.max.as_deref(), Some("3"));
        // Short text codes too.
        let mut t = col("state", "varchar(16)");
        let v: Vec<Option<&str>> = (0..60).map(|i| Some(["paid", "pending"][i % 2])).collect();
        summarize(&mut t, &vals(&v), false);
        assert!(t.enum_like);
    }

    #[test]
    fn not_enums() {
        // Ids, unique values, too many values, too few rows, keys, sensitive.
        let v: Vec<String> = (0..200).map(|i| i.to_string()).collect();
        let r: Vec<Option<Option<&str>>> = v.iter().map(|s| Some(Some(s.as_str()))).collect();
        let mut c = col("amount", "integer");
        summarize(&mut c, &r, true);
        assert!(!c.enum_like && c.distinct_more && c.top.is_empty());
        let few: Vec<Option<&str>> = vec![Some("1"), Some("2"), Some("1")];
        let mut c = col("level", "integer");
        summarize(&mut c, &vals(&few), false);
        assert!(!c.enum_like, "too few rows");
        let many: Vec<String> = (0..400).map(|i| (i % 30).to_string()).collect();
        let r: Vec<Option<Option<&str>>> = many.iter().map(|s| Some(Some(s.as_str()))).collect();
        let mut c = col("bucket", "integer");
        summarize(&mut c, &r, false);
        assert!(!c.enum_like, "30 values is not an enum");
        assert_eq!(c.top.len(), 30, "but still listed");
        let codes: Vec<Option<&str>> = (0..90).map(|i| Some(["1", "2", "3"][i % 3])).collect();
        let mut k = col("user_id", "integer");
        summarize(&mut k, &vals(&codes), false);
        assert!(!k.enum_like);
        let mut k = col("kind", "integer");
        k.key = true;
        summarize(&mut k, &vals(&codes), false);
        assert!(!k.enum_like);
        let mut j = col("payload", "jsonb");
        summarize(&mut j, &vals(&codes), false);
        assert!(!j.enum_like && j.top.is_empty());
    }

    #[test]
    fn dates_and_numbers_have_ranges() {
        let mut d = col("created_at", "timestamp");
        summarize(
            &mut d,
            &vals(&[
                Some("2024-01-02 00:00:00"),
                Some("2023-05-01 10:00:00"),
                None,
            ]),
            false,
        );
        assert_eq!(d.min.as_deref(), Some("2023-05-01 10:00:00"));
        assert_eq!(d.max.as_deref(), Some("2024-01-02 00:00:00"));
        let mut n = col("price", "numeric(10,2)");
        summarize(
            &mut n,
            &vals(&[Some("10.50"), Some("9.99"), Some("100.00")]),
            false,
        );
        assert_eq!(n.min.as_deref(), Some("9.99"));
        assert_eq!(n.max.as_deref(), Some("100.00"));
    }

    #[test]
    fn sensitive_columns_are_not_read() {
        use crate::agent::access::Sensitive;
        use crate::er::model::{ErColumn, ErModel, ErTable, TableKey};
        let model = ErModel {
            kind: DbKind::Postgres,
            database: "shop".into(),
            schema: None,
            tables: vec![ErTable {
                key: TableKey::new(Some("public"), "users"),
                comment: Some("用户".into()),
                columns: vec![
                    ErColumn {
                        name: "id".into(),
                        data_type: "integer".into(),
                        pk: true,
                        ..Default::default()
                    },
                    ErColumn {
                        name: "email".into(),
                        data_type: "text".into(),
                        ..Default::default()
                    },
                    ErColumn {
                        name: "status".into(),
                        data_type: "smallint".into(),
                        ..Default::default()
                    },
                ],
                rows: Some(10_000_000),
                ..Default::default()
            }],
            relations: vec![],
            inferred: vec![],
            notes: vec![],
            elapsed_ms: 0,
        };
        let sens = SensitiveSet::new(&[Sensitive {
            table: "users".into(),
            name: "email".into(),
            ..Default::default()
        }]);
        let p = plan_sql(DbKind::Postgres, "shop", &model, &sens, None);
        let sql = p[0].sql.as_deref().unwrap();
        assert!(!sql.contains("email"), "{sql}");
        assert!(sql.contains("\"id\", \"status\""), "{sql}");
        // An FTS table over the sensitive column: nothing read at all.
        let mut fts = model.clone();
        fts.tables[0].key = TableKey::new(None, "users_fts");
        let mut blocked = SensitiveSet::new(&[Sensitive {
            table: "users".into(),
            name: "email".into(),
            ..Default::default()
        }]);
        blocked.blocked.insert("users_fts".into());
        let p2 = plan_sql(DbKind::Sqlite, "main", &fts, &blocked, None);
        assert!(
            p2[0].sql.is_none() && p2[0].columns.iter().all(|c| c.sensitive),
            "{:?}",
            p2[0].sql
        );
        let mut t = TableFacts {
            name: "users_fts".into(),
            columns: vec![ColumnFacts {
                name: "id".into(),
                top: vec![TopValue {
                    value: "1".into(),
                    ratio: 1.0,
                }],
                ..Default::default()
            }],
            ..Default::default()
        };
        assert!(scrub(&mut t, "main", &blocked) && t.columns[0].top.is_empty());
        assert!(sql.contains("TABLESAMPLE SYSTEM"), "{sql}");
        assert!(sql.ends_with("LIMIT 5000"));
        let email = p[0].columns.iter().find(|c| c.name == "email").unwrap();
        assert!(email.sensitive && email.data_type == "text");
        // Only sensitive columns: nothing is read at all.
        let sens = SensitiveSet::new(&[
            Sensitive {
                table: "users".into(),
                name: "email".into(),
                ..Default::default()
            },
            Sensitive {
                table: "users".into(),
                name: "id".into(),
                ..Default::default()
            },
            Sensitive {
                table: "users".into(),
                name: "status".into(),
                ..Default::default()
            },
        ]);
        assert!(plan_sql(DbKind::Postgres, "shop", &model, &sens, None)[0]
            .sql
            .is_none());
        // Forgetting values after marking.
        let mut c = ColumnFacts {
            name: "x".into(),
            top: vec![TopValue {
                value: "1".into(),
                ratio: 1.0,
            }],
            min: Some("1".into()),
            ..Default::default()
        };
        assert!(c.forget_values());
        assert!(c.top.is_empty() && c.min.is_none() && c.sensitive);
    }

    #[test]
    fn big_columns_are_read_cut_or_only_for_null() {
        use crate::er::model::{ErColumn, ErModel, ErTable, TableKey};
        let cols = [
            ("id", "integer"),
            ("title", "text"),
            ("body", "character varying(20000)"),
            ("doc", "jsonb"),
            ("file", "bytea"),
            ("tags", "text[]"),
        ];
        let model = |kind| ErModel {
            kind,
            database: "shop".into(),
            schema: None,
            tables: vec![ErTable {
                key: TableKey::new(None, "posts"),
                columns: cols
                    .iter()
                    .map(|(n, t)| ErColumn {
                        name: (*n).into(),
                        data_type: (*t).into(),
                        ..Default::default()
                    })
                    .collect(),
                ..Default::default()
            }],
            relations: vec![],
            inferred: vec![],
            notes: vec![],
            elapsed_ms: 0,
        };
        let none = SensitiveSet::default();
        let pg = plan_sql(
            DbKind::Postgres,
            "shop",
            &model(DbKind::Postgres),
            &none,
            None,
        );
        assert_eq!(
            pg[0].sql.as_deref().unwrap(),
            "SELECT \"id\", left(\"title\"::text, 101), left(\"body\"::text, 101), CASE WHEN \"doc\" IS NULL THEN NULL ELSE 1 END, \
             CASE WHEN \"file\" IS NULL THEN NULL ELSE 1 END, CASE WHEN \"tags\" IS NULL THEN NULL ELSE 1 END FROM \"posts\" LIMIT 5000"
        );
        let my = plan_sql(DbKind::Mysql, "shop", &model(DbKind::Mysql), &none, None);
        assert!(my[0].sql.as_deref().unwrap().contains("LEFT(`title`, 101)"));
        let lite = plan_sql(DbKind::Sqlite, "main", &model(DbKind::Sqlite), &none, None);
        assert!(lite[0]
            .sql
            .as_deref()
            .unwrap()
            .starts_with("SELECT substr(\"id\", 1, 101), substr(\"title\", 1, 101)"));
    }

    #[test]
    fn mongo_sensitive_fields_keep_only_types() {
        use mongodb::bson::doc;
        let docs: Vec<_> = (0..30)
            .map(|i| {
                let kind = ["a", "b"][i as usize % 2];
                doc! {"_id": i, "kind": kind, "profile": {"phone": format!("1380000{i:04}"), "city": "sh"}}
            })
            .collect();
        let f = mongo_facts("users", Some(30), &docs, &["profile.phone".to_owned()], 1);
        let phone = f.column("profile.phone").unwrap();
        assert!(
            phone.sensitive
                && phone.top.is_empty()
                && phone.min.is_none()
                && phone.distinct.is_none()
        );
        assert_eq!(phone.data_type, "string");
        let kind = f.column("kind").unwrap();
        assert!(kind.enum_like, "{kind:?}");
        assert_eq!(kind.top.len(), 2);
        // A bare field name matches at any depth, like the agent's masking.
        let f = mongo_facts("users", None, &docs, &["phone".to_owned()], 1);
        assert!(f.column("profile.phone").unwrap().sensitive);
    }

    #[test]
    fn redis_patterns() {
        assert_eq!(key_pattern("user:1001:profile"), "user:*:profile");
        assert_eq!(
            key_pattern("session:3f2a9c0e-11aa-4b5c-9d00-aa11bb22cc33"),
            "session:*"
        );
        assert_eq!(key_pattern("cache:home"), "cache:home");
        assert_eq!(key_pattern("rate:a1b2c3d4e5"), "rate:*");
        let keys: Vec<(String, String)> = (0..10)
            .map(|i| (format!("user:{i}:profile"), "hash".to_owned()))
            .chain([("config".to_owned(), "string".to_owned())])
            .collect();
        let f = redis_facts(&keys, Some(22), 1);
        assert_eq!(f[0].name, "user:*:profile");
        assert_eq!(f[0].sampled, 10);
        assert_eq!(f[0].rows_estimate, Some(20));
        assert_eq!(f[0].key_type.as_deref(), Some("hash"));
        assert_eq!(f[1].name, "config");
    }
}
