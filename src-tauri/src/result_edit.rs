//! Editing query results (MySQL, PostgreSQL, SQLite): which columns of a result can be changed,
//! and which result columns find a row again.
//!
//! Nothing here reads the SQL. What a result column is comes from the driver
//! ([`ColumnOrigin`]: PostgreSQL's `RowDescription`, MySQL's column definitions, SQLite's
//! column metadata). The rules:
//!
//! - A column is editable when it is a plain column of an ordinary table (an alias is fine),
//!   that table's row key (the same key as table editing: primary key, else a unique index whose
//!   columns are all NOT NULL; SQLite's rowid only when the result selects it) is in the result,
//!   and the column itself is editable there (not generated, not binary, …).
//! - Expressions, functions, casts, aggregates, constants and columns of views are read only.
//! - One table used twice (a self join, a subquery on the same table) would leave no way to
//!   tell which use a column belongs to. MySQL names the use (the alias); for PostgreSQL and
//!   SQLite the planner says how often each table is read ([`QueryShape`]; nothing runs) and a
//!   table read more than once stays read only. So does anything combined with UNION, EXCEPT
//!   or INTERSECT, and (SQLite) anything read through a view.
//!
//! Duplicate keys among the loaded rows (a JOIN repeating one side) are checked by the UI,
//! which knows the rows.

use std::collections::{HashMap, HashSet};

use serde::Serialize;

use crate::drivers::{DbKind, TableRef};
use crate::edit::{KeyKind, ObjectKind, TableMeta};

// ---------------------------------------------------------------------------------------
// The planner's view
// ---------------------------------------------------------------------------------------

/// How a statement reads its tables, as the planner sees it (never run).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct QueryShape {
    /// Reads of each table, by (schema / database, name). The partitions of a partitioned
    /// table read for one use count once, under the partitioned table.
    pub reads: HashMap<(String, String), u32>,
    /// Table reads overall (0: no table read at all, e.g. a condition folded to false).
    pub total: u32,
    /// The result combines result sets: UNION, EXCEPT, INTERSECT, a recursive CTE.
    pub compound: bool,
    /// SQLite: tables read through a view.
    pub via_view: HashSet<(String, String)>,
}

/// The key of a table in [`QueryShape`].
pub fn shape_key(t: &TableRef) -> (String, String) {
    (
        t.schema.clone().unwrap_or_else(|| t.database.clone()),
        t.name.clone(),
    )
}

/// [`QueryShape`] from PostgreSQL's `EXPLAIN (VERBOSE, FORMAT JSON)`. `root` maps a scanned
/// relation (schema, name) to the partitioned table it belongs to (itself otherwise). The
/// children of an Append / Merge Append are alternatives (partitions, UNION ALL branches), so
/// they count as one read of each table, not one per child.
pub fn pg_plan_shape(
    explain: &serde_json::Value,
    root: &dyn Fn(&str, &str) -> (String, String),
) -> QueryShape {
    fn walk(
        node: &serde_json::Value,
        root: &dyn Fn(&str, &str) -> (String, String),
        shape: &mut QueryShape,
    ) -> HashMap<(String, String), u32> {
        let mut own: HashMap<(String, String), u32> = HashMap::new();
        if let Some(rel) = node.get("Relation Name").and_then(|v| v.as_str()) {
            let schema = node.get("Schema").and_then(|v| v.as_str()).unwrap_or("");
            shape.total += 1;
            *own.entry(root(schema, rel)).or_default() += 1;
        }
        let kind = node.get("Node Type").and_then(|v| v.as_str()).unwrap_or("");
        if matches!(kind, "SetOp" | "Recursive Union") {
            shape.compound = true;
        }
        let alternatives = matches!(kind, "Append" | "Merge Append");
        let mut children: HashMap<(String, String), u32> = HashMap::new();
        for child in node
            .get("Plans")
            .and_then(|v| v.as_array())
            .into_iter()
            .flatten()
        {
            for (k, n) in walk(child, root, shape) {
                let e = children.entry(k).or_default();
                *e = if alternatives { (*e).max(n) } else { *e + n };
            }
        }
        for (k, n) in children {
            *own.entry(k).or_default() += n;
        }
        own
    }
    let mut shape = QueryShape::default();
    let plans: Vec<&serde_json::Value> = match explain {
        serde_json::Value::Array(items) => items.iter().filter_map(|i| i.get("Plan")).collect(),
        other => other.get("Plan").into_iter().collect(),
    };
    for plan in plans {
        for (k, n) in walk(plan, root, &mut shape) {
            *shape.reads.entry(k).or_default() += n;
        }
    }
    shape
}

/// Relations named in a PostgreSQL plan: (schema, name).
pub fn pg_plan_relations(explain: &serde_json::Value) -> HashSet<(String, String)> {
    fn walk(node: &serde_json::Value, out: &mut HashSet<(String, String)>) {
        if let Some(rel) = node.get("Relation Name").and_then(|v| v.as_str()) {
            let schema = node.get("Schema").and_then(|v| v.as_str()).unwrap_or("");
            out.insert((schema.to_owned(), rel.to_owned()));
        }
        match node {
            serde_json::Value::Array(items) => items.iter().for_each(|i| walk(i, out)),
            serde_json::Value::Object(map) => {
                for key in ["Plan", "Plans"] {
                    if let Some(v) = map.get(key) {
                        walk(v, out);
                    }
                }
            }
            _ => {}
        }
    }
    let mut out = HashSet::new();
    walk(explain, &mut out);
    out
}

/// One instruction of SQLite's `EXPLAIN` (bytecode).
#[derive(Debug, Clone)]
pub struct Op {
    pub opcode: String,
    pub p1: i64,
    pub p2: i64,
    pub p3: i64,
    pub p4: String,
}

/// What a SQLite b-tree root page is: the table it belongs to (database name, table name).
pub type RootPages = HashMap<(i64, i64), (String, String)>;

/// Reads of each table in SQLite bytecode. Every use of a table in the query gets a cursor
/// on the table, on one of its indexes, or both (an index lookup followed by the table row:
/// `DeferredSeek`, or `IdxRowid` + `SeekRowid` / `NotExists`). Index cursors that lead to a
/// table cursor are not counted again. Other pairings are counted twice, which only errs on
/// the side of read only.
pub fn sqlite_reads(ops: &[Op], roots: &RootPages) -> HashMap<(String, String), u32> {
    // Cursor → (table, is index).
    let mut cursors: HashMap<i64, ((String, String), bool)> = HashMap::new();
    for op in ops {
        if op.opcode == "OpenRead" || op.opcode == "OpenWrite" {
            if let Some(t) = roots.get(&(op.p3, op.p2)) {
                // Index cursors carry a KeyInfo (`k(…)`), table cursors a column count.
                let index = op.p4.starts_with("k(");
                cursors.insert(op.p1, (t.clone(), index));
            }
        }
    }
    let mut paired: HashSet<i64> = HashSet::new();
    let mut rowid_from: HashMap<i64, i64> = HashMap::new(); // register → index cursor
    for op in ops {
        match op.opcode.as_str() {
            "DeferredSeek" => {
                if cursors.get(&op.p3).is_some_and(|(_, index)| !index) {
                    paired.insert(op.p1);
                }
            }
            "IdxRowid" => {
                rowid_from.insert(op.p2, op.p1);
            }
            "SeekRowid" | "NotExists" => {
                if let Some(idx) = rowid_from.get(&op.p3) {
                    if cursors.get(&op.p1).is_some_and(|(_, index)| !index) {
                        paired.insert(*idx);
                    }
                }
            }
            _ => {}
        }
    }
    let mut reads: HashMap<(String, String), u32> = HashMap::new();
    for (cursor, (table, index)) in &cursors {
        if *index && paired.contains(cursor) {
            continue;
        }
        *reads.entry(table.clone()).or_default() += 1;
    }
    reads
}

/// SQLite `EXPLAIN QUERY PLAN` details that mean combined result sets.
pub fn sqlite_compound(details: &[String]) -> bool {
    details.iter().any(|d| {
        let d = d.trim_start();
        d.starts_with("COMPOUND")
            || d.starts_with("MERGE (")
            || d.starts_with("RECURSIVE STEP")
            || ["UNION", "UNION ALL", "EXCEPT", "INTERSECT"].contains(&d)
    })
}

// ---------------------------------------------------------------------------------------
// Which columns can be edited
// ---------------------------------------------------------------------------------------

/// A result column's origin after the driver's ids were resolved to names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resolved {
    pub table: TableRef,
    /// Column name; `None`: a system column (PostgreSQL `ctid`…) or one that is gone.
    pub column: Option<String>,
    /// MySQL: the table's alias in the query. One table used under two aliases is two uses.
    pub alias: Option<String>,
}

/// A result column as the analysis sees it.
#[derive(Debug, Clone)]
pub struct ResultColumn {
    pub name: String,
    pub origin: Option<Resolved>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Reason {
    /// A few words for the toolbar ("缺少主键 id", "来自视图 v").
    pub short: String,
    /// The full sentence (tooltips).
    pub message: String,
    /// What would make it editable.
    pub hint: Option<String>,
}

impl Reason {
    fn new(short: impl Into<String>, message: impl Into<String>, hint: Option<String>) -> Self {
        Self {
            short: short.into(),
            message: message.into(),
            hint,
        }
    }
}

/// One use of a table in the result.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EditSource {
    pub table: TableRef,
    /// MySQL alias of this use.
    pub alias: Option<String>,
    /// The table's structure; `None` when it could not be read.
    pub meta: Option<TableMeta>,
    /// Result column holding each key column, in `meta.key.columns` order (empty when the
    /// key is incomplete).
    pub key: Vec<usize>,
    /// Why this table's columns cannot be edited; `None` = editable.
    pub read_only: Option<Reason>,
    /// The result's columns of this use certainly hold this table's values (not read through
    /// a view, the table read once, the plan known). 跳到关联行 only follows such columns.
    pub certain: bool,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ColumnEdit {
    /// Index into `sources`.
    pub source: Option<usize>,
    /// The table column.
    pub column: Option<String>,
    /// Why it cannot be edited; `None` = editable.
    pub read_only: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ResultEditInfo {
    pub sources: Vec<EditSource>,
    /// One per result column.
    pub columns: Vec<ColumnEdit>,
    /// Rows can be added and deleted (one table, editable).
    pub rows: bool,
    /// Why nothing can be edited, for the toolbar ("包含聚合；缺少主键 id").
    pub read_only: Option<String>,
}

const ROWID_NAMES: [&str; 3] = ["rowid", "_rowid_", "oid"];

/// Aggregate functions as result columns are named without an alias (PostgreSQL `count`,
/// MySQL `COUNT(*)`, SQLite `count(*)`). Only used to word the reason.
fn looks_aggregate(name: &str) -> bool {
    const AGGREGATES: [&str; 24] = [
        "count",
        "sum",
        "avg",
        "min",
        "max",
        "group_concat",
        "string_agg",
        "array_agg",
        "json_agg",
        "jsonb_agg",
        "json_arrayagg",
        "json_objectagg",
        "json_group_array",
        "json_group_object",
        "bool_and",
        "bool_or",
        "every",
        "stddev",
        "stddev_pop",
        "stddev_samp",
        "variance",
        "var_pop",
        "var_samp",
        "total",
    ];
    let n = name.trim().to_ascii_lowercase();
    let head = n.split('(').next().unwrap_or("").trim();
    AGGREGATES.contains(&head) && (n == head || n.contains('('))
}

fn expression_reason(name: &str) -> String {
    if looks_aggregate(name) {
        trs!(RESULT_EDIT_RESULT_AGGREGATE_FUNCTION_DOESNT_CORRESPOND).into()
    } else {
        trs!(RESULT_EDIT_RESULT_EXPRESSION_FUNCTION_CONSTANT_ISNT).into()
    }
}

fn key_words(kind: KeyKind, columns: &[String]) -> String {
    let list = if columns.len() == 1 {
        columns[0].clone()
    } else {
        format!("({})", columns.join(", "))
    };
    match kind {
        KeyKind::Primary => tr!(RESULT_EDIT_PRIMARY_KEY_LIST, list),
        KeyKind::Unique => tr!(RESULT_EDIT_UNIQUE_KEY_LIST, list),
        KeyKind::Rowid => "rowid".into(),
    }
}

/// Decides what can be edited. `metas`: each table's structure (or why it could not be
/// read); `shape`: the planner's view (PostgreSQL, SQLite), `None` for MySQL, whose column
/// definitions already tell uses of a table apart.
pub fn analyze(
    columns: &[ResultColumn],
    metas: &HashMap<TableRef, Result<TableMeta, String>>,
    shape: Option<&Result<QueryShape, String>>,
) -> ResultEditInfo {
    let compound = matches!(shape, Some(Ok(s)) if s.compound);
    if compound {
        return ResultEditInfo {
            sources: Vec::new(),
            columns: columns
                .iter()
                .map(|_| ColumnEdit {
                    source: None,
                    column: None,
                    read_only: Some(
                        trs!(RESULT_EDIT_RESULT_COMBINED_UNION_EXCEPT_INTERSECT).into(),
                    ),
                })
                .collect(),
            rows: false,
            read_only: Some(trs!(RESULT_EDIT_CONTAINS_UNION_ANOTHER_SET_OPERATION).into()),
        };
    }

    // Uses of tables, in the order they first appear.
    let mut uses: Vec<(TableRef, Option<String>)> = Vec::new();
    let mut use_of: Vec<Option<usize>> = Vec::with_capacity(columns.len());
    for c in columns {
        use_of.push(c.origin.as_ref().map(|o| {
            let id = (o.table.clone(), o.alias.clone());
            uses.iter().position(|u| *u == id).unwrap_or_else(|| {
                uses.push(id);
                uses.len() - 1
            })
        }));
    }

    let mut sources: Vec<EditSource> = Vec::new();
    for (i, (table, alias)) in uses.iter().enumerate() {
        let name = &table.name;
        let mut meta = None;
        let mut key = Vec::new();
        let read_only = match metas.get(table) {
            None => Some(Reason::new(
                trs!(RESULT_EDIT_COULDNT_READ_TABLE_STRUCTURE),
                tr!(RESULT_EDIT_COULDNT_READ_STRUCTURE_NO_DETAIL, name),
                None,
            )),
            Some(Err(e)) => Some(Reason::new(
                trs!(RESULT_EDIT_COULDNT_READ_TABLE_STRUCTURE),
                tr!(RESULT_EDIT_COULDNT_READ_STRUCTURE_TABLE_NAME, name, e),
                None,
            )),
            Some(Ok(m)) => {
                meta = Some(m.clone());
                source_reason(table, m, shape).or_else(|| {
                    match key_columns(i, table, m, columns, &use_of) {
                        Ok(k) => {
                            key = k;
                            None
                        }
                        Err(r) => Some(r),
                    }
                })
            }
        };
        let certain = origin_certain(table, meta.as_ref(), shape);
        sources.push(EditSource {
            table: table.clone(),
            alias: alias.clone(),
            meta,
            key,
            read_only,
            certain,
        });
    }

    let edits: Vec<ColumnEdit> = columns
        .iter()
        .zip(&use_of)
        .map(|(c, u)| {
            let (Some(o), Some(s)) = (&c.origin, u) else {
                return ColumnEdit {
                    source: None,
                    column: None,
                    read_only: Some(expression_reason(&c.name)),
                };
            };
            let src = &sources[*s];
            let read_only = match (&o.column, &src.meta) {
                (None, _) => Some(trs!(RESULT_EDIT_SYSTEM_COLUMN_CANT_CHANGED).into()),
                (Some(_), _) if src.read_only.is_some() => {
                    src.read_only.as_ref().map(|r| r.message.clone())
                }
                (Some(col), Some(m)) => {
                    if m.key.as_ref().is_some_and(|k| k.kind == KeyKind::Rowid) && is_rowid(col, m)
                    {
                        Some(trs!(RESULT_EDIT_ROWID_LOCATES_ROW_CANT_CHANGED).into())
                    } else {
                        match m.columns.iter().find(|ec| &ec.name == col) {
                            None => Some(tr!(
                                RESULT_EDIT_NOT_ORDINARY_COLUMN_TABLE_NAME,
                                name = src.table.name
                            )),
                            Some(ec) => ec.read_only.clone(),
                        }
                    }
                }
                (Some(_), None) => Some(trs!(RESULT_EDIT_COULDNT_READ_TABLE_STRUCTURE).into()),
            };
            ColumnEdit {
                source: Some(*s),
                column: o.column.clone(),
                read_only,
            }
        })
        .collect();

    let editable = sources.iter().any(|s| s.read_only.is_none());
    let rows = sources.len() == 1 && editable;
    let read_only = (!editable).then(|| {
        let mut parts: Vec<String> = Vec::new();
        if columns
            .iter()
            .zip(&use_of)
            .any(|(c, u)| u.is_none() && looks_aggregate(&c.name))
        {
            parts.push(trs!(RESULT_EDIT_CONTAINS_AGGREGATION).into());
        }
        for s in &sources {
            if let Some(r) = &s.read_only {
                if !parts.contains(&r.short) {
                    parts.push(r.short.clone());
                }
            }
        }
        if parts.is_empty() {
            parts.push(if columns.is_empty() {
                trs!(RESULT_EDIT_NO_COLUMNS).into()
            } else {
                trs!(RESULT_EDIT_ALL_EXPRESSIONS_NOT_TABLE).into()
            });
        }
        parts.join(trs!(RESULT_EDIT_CLAUSE_SEP))
    });
    ResultEditInfo {
        sources,
        columns: edits,
        rows,
        read_only,
    }
}

/// Whether the origins name this table's own values: not a view (or through one), not a
/// table read twice (self-joins: which use is which is unknown), and a plan that was read.
fn origin_certain(
    table: &TableRef,
    meta: Option<&TableMeta>,
    shape: Option<&Result<QueryShape, String>>,
) -> bool {
    if meta.is_some_and(|m| matches!(m.kind, ObjectKind::View | ObjectKind::MaterializedView)) {
        return false;
    }
    match shape {
        None => true,
        Some(Err(_)) => false,
        Some(Ok(s)) => {
            if s.compound || s.via_view.contains(&shape_key(table)) {
                return false;
            }
            let reads = s.reads.get(&shape_key(table)).copied().unwrap_or(0);
            reads == 1 || (reads == 0 && s.total == 0)
        }
    }
}

fn is_rowid(col: &str, meta: &TableMeta) -> bool {
    ROWID_NAMES.iter().any(|r| r.eq_ignore_ascii_case(col))
        && !meta
            .columns
            .iter()
            .any(|c| c.name.eq_ignore_ascii_case(col))
}

/// Why a use of a table cannot be edited, apart from its key.
fn source_reason(
    table: &TableRef,
    meta: &TableMeta,
    shape: Option<&Result<QueryShape, String>>,
) -> Option<Reason> {
    let name = &table.name;
    match meta.kind {
        ObjectKind::View | ObjectKind::MaterializedView => {
            return Some(Reason::new(
                tr!(RESULT_EDIT_VIEW_NAME, name),
                tr!(RESULT_EDIT_THESE_COLUMNS_COME_VIEW_NAME, name),
                Some(trs!(RESULT_EDIT_CHANGE_DATA_QUERY_TABLES_BEHIND).into()),
            ))
        }
        _ => {}
    }
    if let Some(Ok(s)) = shape {
        if s.via_view.contains(&shape_key(table)) {
            return Some(Reason::new(
                trs!(RESULT_EDIT_VIEW),
                tr!(RESULT_EDIT_COLUMNS_TABLE_NAME_WERE_READ, name),
                Some(trs!(RESULT_EDIT_CHANGE_DATA_QUERY_TABLE_DIRECTLY).into()),
            ));
        }
    }
    if let Some(ro) = &meta.read_only {
        return Some(Reason::new(
            tr!(RESULT_EDIT_NAME_HAS_NO_PRIMARY_KEY, name),
            ro.message.clone(),
            ro.hint.clone(),
        ));
    }
    match shape {
        Some(Err(e)) => Some(Reason::new(
            trs!(RESULT_EDIT_SOURCE_UNCLEAR),
            tr!(RESULT_EDIT_COULDNT_CONFIRM_TABLE_NAME_USED, name, e),
            None,
        )),
        Some(Ok(s)) => {
            let reads = s.reads.get(&shape_key(table)).copied().unwrap_or(0);
            if reads > 1 {
                Some(Reason::new(
                    tr!(RESULT_EDIT_NAME_USED_MORE_THAN_ONCE, name),
                    tr!(RESULT_EDIT_TABLE_NAME_USED_READS_TIMES, name, reads),
                    Some(trs!(RESULT_EDIT_USE_TABLE_ONLY_ONCE_QUERY).into()),
                ))
            } else if reads == 0 && s.total > 0 {
                Some(Reason::new(
                    trs!(RESULT_EDIT_SOURCE_UNCLEAR),
                    tr!(RESULT_EDIT_PLAN_DOESNT_READ_TABLE_NAME, name),
                    None,
                ))
            } else {
                None
            }
        }
        None => None,
    }
}

/// Result columns holding the key of a use of a table, or what is missing.
fn key_columns(
    index: usize,
    table: &TableRef,
    meta: &TableMeta,
    columns: &[ResultColumn],
    use_of: &[Option<usize>],
) -> Result<Vec<usize>, Reason> {
    let Some(key) = &meta.key else {
        return Err(Reason::new(
            trs!(RESULT_EDIT_NO_PRIMARY_KEY),
            trs!(RESULT_EDIT_TABLE_HAS_NO_KEY_LOCATE),
            None,
        ));
    };
    let mine = |want: &dyn Fn(&str) -> bool| {
        columns.iter().zip(use_of).position(|(c, u)| {
            *u == Some(index)
                && c.origin
                    .as_ref()
                    .and_then(|o| o.column.as_deref())
                    .is_some_and(want)
        })
    };
    let mut found = Vec::new();
    let mut missing = Vec::new();
    for k in &key.columns {
        let at = if key.kind == KeyKind::Rowid {
            mine(&|c: &str| is_rowid(c, meta))
        } else {
            mine(&|c: &str| c == k)
        };
        match at {
            Some(i) => found.push(i),
            None => missing.push(k.clone()),
        }
    }
    if missing.is_empty() {
        return Ok(found);
    }
    let what = key_words(key.kind, &missing);
    let hint = if key.kind == KeyKind::Rowid {
        trs!(RESULT_EDIT_ADD_ROWID_SELECT_LIKE_SELECT).to_owned()
    } else {
        tr!(
            RESULT_EDIT_ADD_MISSING_SELECT_EDIT,
            missing = missing.join(trs!(RESULT_EDIT_LIST_SEP))
        )
    };
    Err(Reason::new(
        tr!(RESULT_EDIT_MISSING_WHAT, what),
        tr!(
            RESULT_EDIT_RESULT_HAS_NO_WHAT_TABLE,
            name = table.name,
            what
        ),
        Some(hint),
    ))
}

/// Whether the driver's origins need the planner to tell uses of a table apart.
pub fn needs_shape(kind: DbKind) -> bool {
    matches!(kind, DbKind::Postgres | DbKind::Sqlite)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::edit::{self, EditColumn, RawColumn, UniqueIndex};

    fn t(name: &str) -> TableRef {
        TableRef {
            database: "db".into(),
            schema: Some("public".into()),
            name: name.into(),
        }
    }

    fn col(name: &str, base: &str, nullable: bool) -> EditColumn {
        edit::classify(
            DbKind::Postgres,
            RawColumn {
                name: name.into(),
                type_name: base.into(),
                base: base.into(),
                nullable,
                ..Default::default()
            },
        )
    }

    fn table(name: &str, cols: &[(&str, &str, bool)], pk: &[&str]) -> TableMeta {
        let columns = cols.iter().map(|(n, b, null)| col(n, b, *null)).collect();
        edit::table_meta(
            ObjectKind::Table,
            &t(name),
            columns,
            pk.iter().map(|s| s.to_string()).collect(),
            Vec::<UniqueIndex>::new(),
            None,
            DbKind::Postgres,
        )
    }

    fn users() -> TableMeta {
        table(
            "users",
            &[
                ("id", "int4", false),
                ("name", "text", true),
                ("email", "text", true),
            ],
            &["id"],
        )
    }

    fn orders() -> TableMeta {
        table(
            "orders",
            &[
                ("id", "int8", false),
                ("user_id", "int4", true),
                ("total", "numeric", true),
            ],
            &["id"],
        )
    }

    fn rc(name: &str, origin: Option<(&str, &str)>) -> ResultColumn {
        ResultColumn {
            name: name.into(),
            origin: origin.map(|(tb, c)| Resolved {
                table: t(tb),
                column: Some(c.into()),
                alias: None,
            }),
        }
    }

    /// Only `users`.
    fn metas(list: &[TableMeta]) -> HashMap<TableRef, Result<TableMeta, String>> {
        list.iter().map(|m| (t("users"), Ok(m.clone()))).collect()
    }

    fn once(tables: &[&str]) -> Result<QueryShape, String> {
        let mut s = QueryShape::default();
        for name in tables {
            *s.reads.entry(shape_key(&t(name))).or_default() += 1;
            s.total += 1;
        }
        Ok(s)
    }

    #[test]
    fn single_table_with_alias() {
        let cols = [
            rc("id", Some(("users", "id"))),
            rc("full_name", Some(("users", "name"))),
        ];
        let info = analyze(&cols, &metas(&[users()]), Some(&once(&["users"])));
        assert!(info.rows);
        assert_eq!(info.read_only, None);
        assert_eq!(info.sources[0].key, vec![0]);
        assert_eq!(
            info.columns[1],
            ColumnEdit {
                source: Some(0),
                column: Some("name".into()),
                read_only: None
            }
        );
        assert!(info.sources[0].certain);
    }

    #[test]
    fn expressions_and_aggregates_are_read_only() {
        let cols = [
            rc("id", Some(("users", "id"))),
            rc("upper", None),
            rc("count", None),
            rc("COUNT(*)", None),
            rc("n", None),
        ];
        let info = analyze(&cols, &metas(&[users()]), Some(&once(&["users"])));
        assert!(info.rows);
        assert!(info.columns[1]
            .read_only
            .as_deref()
            .unwrap()
            .contains("表达式"));
        assert!(info.columns[2]
            .read_only
            .as_deref()
            .unwrap()
            .contains("聚合"));
        assert!(info.columns[3]
            .read_only
            .as_deref()
            .unwrap()
            .contains("聚合"));
        assert!(info.columns[4]
            .read_only
            .as_deref()
            .unwrap()
            .contains("表达式"));

        // Only an aggregate and a grouped column without the key.
        let cols = [rc("name", Some(("users", "name"))), rc("count", None)];
        let info = analyze(&cols, &metas(&[users()]), Some(&once(&["users"])));
        assert_eq!(info.read_only.as_deref(), Some("包含聚合；缺少主键 id"));
        assert!(!info.rows);
        let r = info.sources[0].read_only.as_ref().unwrap();
        assert_eq!(r.hint.as_deref(), Some("把 id 加进 SELECT 就能编辑。"));

        let cols = [rc("?column?", None)];
        let info = analyze(&cols, &HashMap::new(), Some(&once(&[])));
        assert_eq!(info.read_only.as_deref(), Some("都是表达式，不来自表"));
    }

    #[test]
    fn views_are_read_only() {
        let mut view = users();
        view.kind = ObjectKind::View;
        view.read_only = Some(edit::ReadOnly {
            code: "view",
            message: "视图".into(),
            hint: None,
        });
        let mut m = HashMap::new();
        m.insert(t("v"), Ok(view));
        let cols = [rc("id", Some(("v", "id"))), rc("name", Some(("v", "name")))];
        let info = analyze(&cols, &m, Some(&once(&["users"])));
        assert_eq!(info.read_only.as_deref(), Some("来自视图 v"));
        assert!(info
            .columns
            .iter()
            .all(|c| c.read_only.as_deref().unwrap().contains("视图")));
        assert!(
            !info.sources[0].certain,
            "a view's columns do not lead anywhere"
        );

        // SQLite: the base table is reported, read through a view.
        let mut shape = once(&["users"]).unwrap();
        shape.via_view.insert(shape_key(&t("users")));
        let cols = [rc("id", Some(("users", "id")))];
        let info = analyze(&cols, &metas(&[users()]), Some(&Ok(shape)));
        assert_eq!(info.read_only.as_deref(), Some("来自视图"));
        assert!(!info.sources[0].certain);
    }

    #[test]
    fn missing_key() {
        let cols = [
            rc("name", Some(("users", "name"))),
            rc("email", Some(("users", "email"))),
        ];
        let info = analyze(&cols, &metas(&[users()]), Some(&once(&["users"])));
        assert_eq!(info.read_only.as_deref(), Some("缺少主键 id"));
        assert!(info.columns[0]
            .read_only
            .as_deref()
            .unwrap()
            .contains("主键 id"));
        // Read only for editing, but the columns are certainly the table's.
        assert!(info.sources[0].certain);

        // Composite keys name every missing column.
        let link = table(
            "users",
            &[
                ("a", "int4", false),
                ("b", "int4", false),
                ("note", "text", true),
            ],
            &["a", "b"],
        );
        let mut m = HashMap::new();
        m.insert(t("users"), Ok(link));
        let cols = [
            rc("a", Some(("users", "a"))),
            rc("note", Some(("users", "note"))),
        ];
        let info = analyze(&cols, &m, Some(&once(&["users"])));
        assert_eq!(info.read_only.as_deref(), Some("缺少主键 b"));
        let cols = [rc("note", Some(("users", "note")))];
        let info = analyze(&cols, &m, Some(&once(&["users"])));
        assert_eq!(info.read_only.as_deref(), Some("缺少主键 (a, b)"));
        assert_eq!(
            info.sources[0].read_only.as_ref().unwrap().hint.as_deref(),
            Some("把 a、b 加进 SELECT 就能编辑。")
        );
    }

    #[test]
    fn unique_key_when_there_is_no_primary_key() {
        let columns = vec![col("code", "text", false), col("name", "text", true)];
        let meta = edit::table_meta(
            ObjectKind::Table,
            &t("users"),
            columns,
            Vec::new(),
            vec![UniqueIndex {
                name: "u_code".into(),
                columns: vec!["code".into()],
            }],
            None,
            DbKind::Postgres,
        );
        let mut m = HashMap::new();
        m.insert(t("users"), Ok(meta));
        let info = analyze(
            &[rc("name", Some(("users", "name")))],
            &m,
            Some(&once(&["users"])),
        );
        assert_eq!(info.read_only.as_deref(), Some("缺少唯一键 code"));
        let info = analyze(
            &[
                rc("code", Some(("users", "code"))),
                rc("name", Some(("users", "name"))),
            ],
            &m,
            Some(&once(&["users"])),
        );
        assert!(info.rows);
    }

    #[test]
    fn joins() {
        let m = {
            let mut m = HashMap::new();
            m.insert(t("users"), Ok(users()));
            m.insert(t("orders"), Ok(orders()));
            m
        };
        // Both keys present: both tables editable, no new / deleted rows.
        let cols = [
            rc("id", Some(("orders", "id"))),
            rc("total", Some(("orders", "total"))),
            rc("id", Some(("users", "id"))),
            rc("name", Some(("users", "name"))),
        ];
        let info = analyze(&cols, &m, Some(&once(&["orders", "users"])));
        assert_eq!(info.read_only, None);
        assert!(!info.rows);
        assert!(info.columns.iter().all(|c| c.read_only.is_none()));
        assert_eq!(info.sources[0].key, vec![0]);
        assert_eq!(info.sources[1].key, vec![2]);

        // Only the order's key: the user's name is read only and says why.
        let cols = [
            rc("id", Some(("orders", "id"))),
            rc("total", Some(("orders", "total"))),
            rc("name", Some(("users", "name"))),
        ];
        let info = analyze(&cols, &m, Some(&once(&["orders", "users"])));
        assert_eq!(info.read_only, None);
        assert_eq!(info.columns[1].read_only, None);
        assert!(info.columns[2]
            .read_only
            .as_deref()
            .unwrap()
            .contains("主键 id"));
        assert!(info.sources[1]
            .read_only
            .as_ref()
            .unwrap()
            .short
            .contains("缺少主键 id"));
    }

    #[test]
    fn a_table_used_twice_is_read_only() {
        let cols = [
            rc("id", Some(("users", "id"))),
            rc("name", Some(("users", "name"))),
        ];
        let info = analyze(&cols, &metas(&[users()]), Some(&once(&["users", "users"])));
        assert_eq!(info.read_only.as_deref(), Some("users 用到了不止一次"));
        assert!(!info.sources[0].certain);

        // Not in the plan at all while other tables are: cannot tell.
        let info = analyze(&cols, &metas(&[users()]), Some(&once(&["orders"])));
        assert!(info.read_only.is_some());
        assert!(!info.sources[0].certain);
        // No table read (WHERE false): nothing to mix up.
        let info = analyze(&cols, &metas(&[users()]), Some(&once(&[])));
        assert!(info.rows);
        // The planner failed: read only, with the reason.
        let info = analyze(
            &cols,
            &metas(&[users()]),
            Some(&Err("permission denied".into())),
        );
        assert!(info.sources[0]
            .read_only
            .as_ref()
            .unwrap()
            .message
            .contains("permission denied"));
        assert!(!info.sources[0].certain);

        // MySQL: two aliases are two uses, each with its own key.
        let mysql = |name: &str, c: &str, alias: &str| ResultColumn {
            name: name.into(),
            origin: Some(Resolved {
                table: t("users"),
                column: Some(c.into()),
                alias: Some(alias.into()),
            }),
        };
        let cols = [
            mysql("id", "id", "a"),
            mysql("name", "name", "a"),
            mysql("name", "name", "b"),
        ];
        let info = analyze(&cols, &metas(&[users()]), None);
        assert_eq!(info.sources.len(), 2);
        assert_eq!(info.columns[1].read_only, None);
        assert!(info.columns[2].read_only.is_some());
        assert!(!info.rows);
        assert!(
            info.sources.iter().all(|s| s.certain),
            "MySQL names each use"
        );
    }

    #[test]
    fn compound_results() {
        let cols = [rc("id", Some(("users", "id")))];
        let mut shape = once(&["users"]).unwrap();
        shape.compound = true;
        let info = analyze(&cols, &metas(&[users()]), Some(&Ok(shape)));
        assert_eq!(info.read_only.as_deref(), Some("包含 UNION 等集合运算"));
        assert!(info.sources.is_empty());
    }

    #[test]
    fn sqlite_rowid() {
        let columns = vec![
            edit::classify(
                DbKind::Sqlite,
                RawColumn {
                    name: "a".into(),
                    base: "TEXT".into(),
                    nullable: true,
                    ..Default::default()
                },
            ),
            edit::classify(
                DbKind::Sqlite,
                RawColumn {
                    name: "b".into(),
                    base: "INT".into(),
                    nullable: true,
                    ..Default::default()
                },
            ),
        ];
        let st = TableRef {
            database: "main".into(),
            schema: None,
            name: "r".into(),
        };
        let meta = edit::table_meta(
            ObjectKind::Table,
            &st,
            columns,
            Vec::new(),
            Vec::new(),
            Some("rowid".into()),
            DbKind::Sqlite,
        );
        let mut m = HashMap::new();
        m.insert(st.clone(), Ok(meta));
        let o = |c: &str| {
            Some(Resolved {
                table: st.clone(),
                column: Some(c.into()),
                alias: None,
            })
        };
        let mut shape = QueryShape::default();
        shape.reads.insert(shape_key(&st), 1);
        shape.total = 1;
        let shape = Ok(shape);

        // Selected: the key, itself read only.
        let cols = [
            ResultColumn {
                name: "rowid".into(),
                origin: o("rowid"),
            },
            ResultColumn {
                name: "a".into(),
                origin: o("a"),
            },
        ];
        let info = analyze(&cols, &m, Some(&shape));
        assert!(info.rows);
        assert_eq!(info.sources[0].key, vec![0]);
        assert!(info.columns[0]
            .read_only
            .as_deref()
            .unwrap()
            .contains("rowid"));
        assert_eq!(info.columns[1].read_only, None);

        // Not selected: read only, with the hint.
        let cols = [
            ResultColumn {
                name: "a".into(),
                origin: o("a"),
            },
            ResultColumn {
                name: "b".into(),
                origin: o("b"),
            },
        ];
        let info = analyze(&cols, &m, Some(&shape));
        assert_eq!(info.read_only.as_deref(), Some("缺少rowid"));
        assert!(info.sources[0]
            .read_only
            .as_ref()
            .unwrap()
            .hint
            .as_deref()
            .unwrap()
            .contains("SELECT rowid"));
    }

    #[test]
    fn column_level_reasons() {
        let mut m = users();
        m.columns[2].read_only = Some("生成列".into());
        let mut map = HashMap::new();
        map.insert(t("users"), Ok(m));
        let cols = [
            rc("id", Some(("users", "id"))),
            rc("email", Some(("users", "email"))),
            ResultColumn {
                name: "ctid".into(),
                origin: Some(Resolved {
                    table: t("users"),
                    column: None,
                    alias: None,
                }),
            },
        ];
        let info = analyze(&cols, &map, Some(&once(&["users"])));
        assert_eq!(info.columns[1].read_only.as_deref(), Some("生成列"));
        assert_eq!(
            info.columns[2].read_only.as_deref(),
            Some("系统列，不能修改")
        );
        assert!(info.rows);

        // A table whose structure could not be read.
        let mut map = HashMap::new();
        map.insert(t("users"), Err("找不到表".to_owned()));
        let info = analyze(&cols[..2], &map, Some(&once(&["users"])));
        assert!(info.columns[0]
            .read_only
            .as_deref()
            .unwrap()
            .contains("找不到表"));
    }

    #[test]
    fn postgres_plans() {
        let plan = serde_json::json!([{ "Plan": {
            "Node Type": "Hash Join",
            "Plans": [
                { "Node Type": "Seq Scan", "Relation Name": "t", "Schema": "public", "Alias": "a" },
                { "Node Type": "Hash", "Plans": [
                    { "Node Type": "Seq Scan", "Relation Name": "t", "Schema": "public", "Alias": "b" }
                ]}
            ]
        }}]);
        let same = |s: &str, r: &str| (s.to_owned(), r.to_owned());
        let shape = pg_plan_shape(&plan, &same);
        assert_eq!(shape.reads[&same("public", "t")], 2);
        assert_eq!(shape.total, 2);

        // Partitions of one use count once, under the partitioned table.
        let plan = serde_json::json!([{ "Plan": {
            "Node Type": "Nested Loop",
            "Plans": [
                { "Node Type": "Append", "Plans": [
                    { "Node Type": "Seq Scan", "Relation Name": "p1", "Schema": "public" },
                    { "Node Type": "Seq Scan", "Relation Name": "p2", "Schema": "public" }
                ]},
                { "Node Type": "Index Scan", "Relation Name": "u", "Schema": "public" }
            ]
        }}]);
        let root = |s: &str, r: &str| {
            if r.starts_with('p') {
                same(s, "p")
            } else {
                same(s, r)
            }
        };
        let shape = pg_plan_shape(&plan, &root);
        assert_eq!(shape.reads[&same("public", "p")], 1);
        assert_eq!(shape.reads[&same("public", "u")], 1);
        assert!(!shape.compound);
        assert_eq!(pg_plan_relations(&plan).len(), 3);

        let plan = serde_json::json!([{ "Plan": { "Node Type": "Recursive Union", "Plans": [] } }]);
        assert!(pg_plan_shape(&plan, &same).compound);
    }

    #[test]
    fn sqlite_bytecode() {
        let op = |opcode: &str, p1: i64, p2: i64, p3: i64, p4: &str| Op {
            opcode: opcode.into(),
            p1,
            p2,
            p3,
            p4: p4.into(),
        };
        let mut roots = RootPages::new();
        roots.insert((0, 2), ("main".into(), "t".into()));
        roots.insert((0, 3), ("main".into(), "t".into())); // index ix on t
        let key = ("main".to_owned(), "t".to_owned());

        // Self join: two table cursors.
        let ops = [
            op("OpenRead", 0, 2, 0, "3"),
            op("OpenRead", 1, 2, 0, "4"),
            op("SeekRowid", 1, 9, 1, ""),
        ];
        assert_eq!(sqlite_reads(&ops, &roots)[&key], 2);

        // Index lookup, then the row: one use.
        let ops = [
            op("OpenRead", 0, 2, 0, "4"),
            op("OpenRead", 2, 3, 0, "k(2,,)"),
            op("DeferredSeek", 2, 0, 0, ""),
            op("IdxRowid", 2, 3, 0, ""),
        ];
        assert_eq!(sqlite_reads(&ops, &roots)[&key], 1);
        let ops = [
            op("OpenRead", 0, 2, 0, "4"),
            op("OpenRead", 2, 3, 0, "k(2,,)"),
            op("IdxRowid", 2, 5, 0, ""),
            op("SeekRowid", 0, 9, 5, ""),
        ];
        assert_eq!(sqlite_reads(&ops, &roots)[&key], 1);

        // A covering index alone: one use; plus a table scan elsewhere: two.
        let ops = [op("OpenRead", 1, 3, 0, "k(2,,)")];
        assert_eq!(sqlite_reads(&ops, &roots)[&key], 1);
        let ops = [
            op("OpenRead", 1, 3, 0, "k(2,,)"),
            op("OpenRead", 0, 2, 0, "2"),
        ];
        assert_eq!(sqlite_reads(&ops, &roots)[&key], 2);

        assert!(sqlite_compound(&["COMPOUND QUERY".into()]));
        assert!(sqlite_compound(&["MERGE (UNION ALL)".into()]));
        assert!(sqlite_compound(&["RECURSIVE STEP".into()]));
        assert!(!sqlite_compound(&[
            "SCAN t".into(),
            "SEARCH b USING INTEGER PRIMARY KEY (rowid=?)".into()
        ]));
    }
}
