//! Editing table data in place (MySQL, PostgreSQL, SQLite).
//!
//! - [`TableMeta`]: what the editor needs to know about a table — each column's editor, whether
//!   it can be changed (generated, identity, binary…), and how rows are identified: the primary
//!   key, else a unique index whose columns are all NOT NULL, else SQLite's rowid. Without any
//!   of them the table is read only.
//! - [`plan`]: the statements for a batch of [`Change`]s. Values are always bound parameters,
//!   never spliced into the SQL; BIGINT / DECIMAL travel as text end to end. Each statement
//!   also has a readable form with the values written out, for the preview and the history.
//! - An UPDATE names the row by its key and also requires the edited columns to still hold the
//!   values the user saw, so a row changed (or deleted) by someone else meanwhile matches no
//!   row: UPDATE and DELETE must affect exactly one row or the whole batch is rolled back.
//!
//! The drivers read the catalogs ([`RawColumn`]) and run the statements
//! (`RelationalConnection::exec_params` / `query_params`); everything dialect-specific about
//! the SQL itself lives here so it can be unit tested.

use std::fmt::Write as _;

use serde::{Deserialize, Serialize};

use crate::drivers::{quote_ident, DbKind, TableRef};
use crate::error::{DbError, DbResult};
use crate::value::Cell;

// ---------------------------------------------------------------------------------------
// Table metadata
// ---------------------------------------------------------------------------------------

/// The editor a column gets in the grid.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum EditorKind {
    Text,
    Integer,
    Decimal,
    Float,
    Bool,
    /// MySQL BIT(n): binary digits.
    Bit,
    Date,
    Time,
    DateTime,
    /// PostgreSQL `timestamp with time zone`.
    DateTimeTz,
    Json,
    Enum,
    Set,
    /// Shown as hex, never edited.
    Binary,
}

/// How a value of the column is bound and compared. Internal: depends on the dialect.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum Bind {
    /// The text as is; the server converts it (PostgreSQL parses it as the column's type).
    #[default]
    Text,
    /// MySQL integers: bound as numbers, so comparisons are exact.
    Int,
    UInt,
    /// MySQL BIT: binary digits bound as an unsigned number.
    Bit,
    /// MySQL FLOAT / DOUBLE: the text shown is rounded, so they are never compared.
    Approx,
    /// MySQL DECIMAL: compared as `CAST(? AS DECIMAL(M,D))` (a string would compare as double).
    Decimal(String),
    /// MySQL JSON: compared as `CAST(? AS JSON)`; PostgreSQL json / xml (no `=`): as text.
    Json,
    /// PostgreSQL types without `=` (geometric): never compared.
    NoCompare,
    /// Bytes (keys only; binary columns are not editable).
    Binary,
    /// SQLite column without type affinity (`CREATE TABLE t (a, b)`): numbers are bound as
    /// numbers, so they compare equal to what is stored.
    Untyped,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum ObjectKind {
    Table,
    View,
    MaterializedView,
    ForeignTable,
    VirtualTable,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EditColumn {
    pub name: String,
    /// Declared type as the database shows it (`varchar(20)`, `enum('a','b')`, `numeric(12,2)`).
    pub type_name: String,
    pub editor: EditorKind,
    pub nullable: bool,
    /// Default expression as the catalog shows it.
    pub default: Option<String>,
    /// Filled in by the database when an INSERT leaves it out (auto-increment, serial,
    /// identity, SQLite's INTEGER PRIMARY KEY).
    pub auto: bool,
    /// Part of the row key.
    pub key: bool,
    /// Why the column cannot be edited; `None` = editable.
    pub read_only: Option<String>,
    /// ENUM / SET members (MySQL), enum labels (PostgreSQL).
    pub values: Option<Vec<String>>,
    #[serde(skip)]
    pub bind: Bind,
    /// A generated (computed) column; `read_only` says so in words.
    #[serde(skip)]
    pub generated: bool,
    /// PostgreSQL `GENERATED ALWAYS AS IDENTITY`.
    #[serde(skip)]
    pub identity_always: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum KeyKind {
    Primary,
    /// A unique index whose columns are all NOT NULL.
    Unique,
    /// SQLite rowid (rowid tables without a usable key).
    Rowid,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RowKey {
    pub kind: KeyKind,
    /// Index name for `Unique`.
    pub name: Option<String>,
    /// Key columns in index order; for `Rowid` the name to select it by (`rowid`, `_rowid_`
    /// or `oid`, whichever no column shadows).
    pub columns: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ReadOnly {
    /// `view`, `materialized_view`, `no_key`.
    pub code: &'static str,
    pub message: String,
    pub hint: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TableMeta {
    pub kind: ObjectKind,
    /// In `SELECT *` order.
    pub columns: Vec<EditColumn>,
    pub key: Option<RowKey>,
    /// Why no row can be changed; `None` = editable.
    pub read_only: Option<ReadOnly>,
}

/// One column as a driver reads it from the catalog.
#[derive(Debug, Clone, Default)]
pub struct RawColumn {
    pub name: String,
    /// Declared type for display.
    pub type_name: String,
    /// Lower-case base type: PostgreSQL `typname` (domains resolved, arrays start with `_`),
    /// MySQL `DATA_TYPE`, SQLite the declared type.
    pub base: String,
    pub nullable: bool,
    pub default: Option<String>,
    pub auto: bool,
    pub generated: bool,
    /// PostgreSQL `GENERATED ALWAYS AS IDENTITY`.
    pub identity_always: bool,
    pub values: Option<Vec<String>>,
}

/// Editor, binding and read-only reason of a column.
pub fn classify(kind: DbKind, raw: RawColumn) -> EditColumn {
    let (editor, bind) = match kind {
        DbKind::Postgres => pg_editor(&raw),
        DbKind::Mysql => mysql_editor(&raw),
        _ => sqlite_editor(&raw),
    };
    let read_only = if raw.generated {
        Some(trs!(EDIT_GENERATED_COLUMN_DATABASE_COMPUTES_VALUE).to_owned())
    } else if raw.identity_always {
        Some(trs!(EDIT_IDENTITY_COLUMN_GENERATED_ALWAYS_DATABASE).to_owned())
    } else if editor == EditorKind::Binary {
        Some(trs!(EDIT_BINARY_COLUMN_CAN_ONLY_VIEWED).to_owned())
    } else {
        None
    };
    let values = match editor {
        EditorKind::Enum | EditorKind::Set => raw
            .values
            .or_else(|| (kind == DbKind::Mysql).then(|| mysql_members(&raw.type_name))),
        _ => None,
    };
    EditColumn {
        name: raw.name,
        type_name: raw.type_name,
        editor,
        nullable: raw.nullable,
        default: raw.default,
        auto: raw.auto || raw.identity_always,
        key: false,
        read_only,
        values,
        bind,
        generated: raw.generated,
        identity_always: raw.identity_always,
    }
}

fn pg_editor(raw: &RawColumn) -> (EditorKind, Bind) {
    let base = raw.base.as_str();
    let element = base.strip_prefix('_');
    if let Some(el) = element {
        // Arrays: text in `{…}` form.
        return match el {
            "json" | "xml" => (EditorKind::Text, Bind::Json),
            e if PG_NO_EQUALITY.contains(&e) => (EditorKind::Text, Bind::NoCompare),
            _ => (EditorKind::Text, Bind::Text),
        };
    }
    if raw.values.is_some() {
        return (EditorKind::Enum, Bind::Text);
    }
    match base {
        "int2" | "int4" | "int8" | "oid" => (EditorKind::Integer, Bind::Text),
        "numeric" => (EditorKind::Decimal, Bind::Text),
        "float4" | "float8" => (EditorKind::Float, Bind::Text),
        "bool" => (EditorKind::Bool, Bind::Text),
        "date" => (EditorKind::Date, Bind::Text),
        "time" | "timetz" => (EditorKind::Time, Bind::Text),
        "timestamp" => (EditorKind::DateTime, Bind::Text),
        "timestamptz" => (EditorKind::DateTimeTz, Bind::Text),
        "json" => (EditorKind::Json, Bind::Json),
        "jsonb" => (EditorKind::Json, Bind::Text),
        "xml" => (EditorKind::Text, Bind::Json),
        "bytea" => (EditorKind::Binary, Bind::Binary),
        b if PG_NO_EQUALITY.contains(&b) => (EditorKind::Text, Bind::NoCompare),
        _ => (EditorKind::Text, Bind::Text),
    }
}

/// PostgreSQL types without an `=` operator.
const PG_NO_EQUALITY: [&str; 7] = ["point", "line", "lseg", "box", "path", "polygon", "circle"];

fn mysql_editor(raw: &RawColumn) -> (EditorKind, Bind) {
    let full = raw.type_name.to_ascii_lowercase();
    let unsigned = full.contains("unsigned");
    let int = if unsigned { Bind::UInt } else { Bind::Int };
    match raw.base.as_str() {
        // BOOLEAN is TINYINT(1); the display width survives only for this one.
        "tinyint" if full.starts_with("tinyint(1)") => (EditorKind::Bool, int),
        "tinyint" | "smallint" | "mediumint" | "int" | "integer" | "bigint" | "year" => {
            (EditorKind::Integer, int)
        }
        "decimal" | "numeric" => {
            let spec = full
                .split_whitespace()
                .next()
                .unwrap_or("decimal")
                .replace("numeric", "decimal");
            (
                EditorKind::Decimal,
                Bind::Decimal(spec.to_ascii_uppercase()),
            )
        }
        "float" | "double" | "real" => (EditorKind::Float, Bind::Approx),
        "bit" => (EditorKind::Bit, Bind::Bit),
        "date" => (EditorKind::Date, Bind::Text),
        "time" => (EditorKind::Time, Bind::Text),
        "datetime" | "timestamp" => (EditorKind::DateTime, Bind::Text),
        "json" => (EditorKind::Json, Bind::Json),
        "enum" => (EditorKind::Enum, Bind::Text),
        "set" => (EditorKind::Set, Bind::Text),
        "binary" | "varbinary" | "tinyblob" | "blob" | "mediumblob" | "longblob" | "geometry"
        | "point" | "linestring" | "polygon" | "multipoint" | "multilinestring"
        | "multipolygon" | "geometrycollection" | "geomcollection" | "vector" => {
            (EditorKind::Binary, Bind::Binary)
        }
        _ => (EditorKind::Text, Bind::Text),
    }
}

/// SQLite: by the declared type, following the type affinity rules.
fn sqlite_editor(raw: &RawColumn) -> (EditorKind, Bind) {
    let t = raw.base.to_ascii_uppercase();
    if t.trim().is_empty() {
        return (EditorKind::Text, Bind::Untyped);
    }
    if t.contains("INT") {
        return if t.contains("BOOL") {
            (EditorKind::Bool, Bind::Text)
        } else {
            (EditorKind::Integer, Bind::Text)
        };
    }
    if t.contains("CHAR") || t.contains("CLOB") || t.contains("TEXT") {
        return (EditorKind::Text, Bind::Text);
    }
    if t.contains("BLOB") {
        return (EditorKind::Binary, Bind::Binary);
    }
    if t.contains("REAL") || t.contains("FLOA") || t.contains("DOUB") {
        return (EditorKind::Float, Bind::Text);
    }
    // NUMERIC affinity.
    if t.contains("BOOL") {
        (EditorKind::Bool, Bind::Text)
    } else if t.contains("JSON") {
        (EditorKind::Json, Bind::Text)
    } else if t.contains("DATETIME") || t.contains("TIMESTAMP") {
        (EditorKind::DateTime, Bind::Text)
    } else if t.contains("DATE") {
        (EditorKind::Date, Bind::Text)
    } else if t.contains("TIME") {
        (EditorKind::Time, Bind::Text)
    } else if t.contains("DEC") || t.contains("NUM") {
        (EditorKind::Decimal, Bind::Text)
    } else {
        (EditorKind::Text, Bind::Text)
    }
}

/// Members of `enum('a','b')` / `set('x','y''z')`.
pub fn mysql_members(column_type: &str) -> Vec<String> {
    let Some(start) = column_type.find('(') else {
        return Vec::new();
    };
    let body = &column_type[start + 1..];
    let mut out = Vec::new();
    let mut chars = body.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\'' {
            continue;
        }
        let mut s = String::new();
        while let Some(c) = chars.next() {
            match c {
                '\'' if chars.peek() == Some(&'\'') => {
                    chars.next();
                    s.push('\'');
                }
                '\'' => break,
                '\\' => {
                    if let Some(n) = chars.next() {
                        s.push(n);
                    }
                }
                c => s.push(c),
            }
        }
        out.push(s);
    }
    out
}

/// A unique index read from the catalog: name and columns in index order. Expression or
/// partial indexes are not candidates and are left out by the drivers.
pub struct UniqueIndex {
    pub name: String,
    pub columns: Vec<String>,
}

/// Puts a table's metadata together: picks the row key and says why the table is read only.
pub fn table_meta(
    kind: ObjectKind,
    table: &TableRef,
    mut columns: Vec<EditColumn>,
    primary: Vec<String>,
    uniques: Vec<UniqueIndex>,
    rowid: Option<String>,
    dialect: DbKind,
) -> TableMeta {
    let has = |c: &str| columns.iter().any(|x| x.name == c);
    let not_null = |c: &str| columns.iter().any(|x| x.name == c && !x.nullable);
    let key = if !primary.is_empty() && primary.iter().all(|c| has(c)) {
        Some(RowKey {
            kind: KeyKind::Primary,
            name: None,
            columns: primary,
        })
    } else if let Some(u) = uniques
        .into_iter()
        .find(|u| !u.columns.is_empty() && u.columns.iter().all(|c| not_null(c)))
    {
        Some(RowKey {
            kind: KeyKind::Unique,
            name: Some(u.name),
            columns: u.columns,
        })
    } else {
        rowid.map(|alias| RowKey {
            kind: KeyKind::Rowid,
            name: None,
            columns: vec![alias],
        })
    };
    if let Some(k) = &key {
        for c in &mut columns {
            c.key = k.kind != KeyKind::Rowid && k.columns.contains(&c.name);
        }
    }
    let read_only = match kind {
        ObjectKind::View => Some(ReadOnly {
            code: "view",
            message: trs!(EDIT_VIEW_DATA_COMES_QUERY_CANT).into(),
            hint: Some(trs!(EDIT_CHANGE_DATA_OPEN_TABLES_BEHIND).into()),
        }),
        ObjectKind::MaterializedView => Some(ReadOnly {
            code: "materialized_view",
            message: trs!(EDIT_MATERIALIZED_VIEW_CONTENT_SNAPSHOT_QUERY).into(),
            hint: Some(tr!(
                EDIT_REGENERATE_REFRESH_MATERIALIZED_VIEW_TABLE,
                table = qualified(dialect, table)
            )),
        }),
        _ if key.is_none() => Some(ReadOnly {
            code: "no_key",
            message: trs!(EDIT_TABLE_HAS_NO_PRIMARY_KEY).into(),
            hint: Some(add_key_hint(dialect, table, &columns)),
        }),
        _ => None,
    };
    TableMeta {
        kind,
        columns,
        key,
        read_only,
    }
}

fn add_key_hint(dialect: DbKind, table: &TableRef, columns: &[EditColumn]) -> String {
    let id = columns
        .iter()
        .find(|c| c.name.eq_ignore_ascii_case("id"))
        .map(|c| c.name.as_str());
    match (dialect, id) {
        (DbKind::Sqlite, _) => trs!(EDIT_ADD_PRIMARY_KEY_EDIT_SQLITE).into(),
        (_, Some(id)) => tr!(
            EDIT_ADD_PRIMARY_KEY_EDIT_E_G,
            table = qualified(dialect, table),
            id = quote(dialect, id)
        ),
        (_, None) => tr!(EDIT_ADD_PRIMARY_KEY_EDIT_E, table = qualified(dialect, table)),
    }
}

// ---------------------------------------------------------------------------------------
// Changes (from the UI)
// ---------------------------------------------------------------------------------------

/// A new value for a cell.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(tag = "kind", content = "value", rename_all = "lowercase")]
pub enum EditValue {
    Null,
    Text(String),
    /// The column's default (`DEFAULT`); in an INSERT the column is left out.
    Default,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CellValue {
    pub column: String,
    pub value: Cell,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SetValue {
    pub column: String,
    pub value: EditValue,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(tag = "op", rename_all = "lowercase")]
pub enum Change {
    /// `key`: the row's key as loaded; `old`: the loaded values of the edited columns (a
    /// query result adds the row's other columns of this table: all must still hold them).
    Update {
        key: Vec<CellValue>,
        #[serde(default)]
        old: Vec<CellValue>,
        set: Vec<SetValue>,
    },
    /// Columns left out get their default.
    Insert {
        set: Vec<SetValue>,
    },
    Delete {
        key: Vec<CellValue>,
    },
}

// ---------------------------------------------------------------------------------------
// Statements
// ---------------------------------------------------------------------------------------

/// A bound parameter. PostgreSQL sends every value as text (the server parses it as the
/// column's type); MySQL and SQLite get typed values where that makes comparisons exact.
#[derive(Debug, Clone, PartialEq)]
pub enum Param {
    Null,
    Text(String),
    Int(i64),
    UInt(u64),
    Float(f32),
    Double(f64),
    Bytes(Vec<u8>),
}

impl Param {
    /// Text form (PostgreSQL text-format parameters).
    pub fn as_text(&self) -> Option<String> {
        match self {
            Param::Null => None,
            Param::Text(s) => Some(s.clone()),
            Param::Int(i) => Some(i.to_string()),
            Param::UInt(u) => Some(u.to_string()),
            Param::Float(f) => Some(format!("{f:?}")),
            Param::Double(f) => Some(format!("{f:?}")),
            Param::Bytes(b) => Some(format!("\\x{}", crate::value::hex_prefix(b, b.len()))),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Op {
    Update,
    Insert,
    Delete,
}

#[derive(Debug, Clone)]
pub struct Stmt {
    /// SQL with placeholders (`$1` / `?`).
    pub sql: String,
    pub params: Vec<Param>,
    /// The same statement with the values written out (preview, history).
    pub readable: String,
    /// Index of the change in the request.
    pub change: usize,
    pub op: Op,
}

/// Statements for a batch, in execution order: deletes, then updates, then inserts (so a
/// deleted row's unique values can be reused by an edited or new row).
#[derive(Debug, Clone, Default)]
pub struct Plan {
    pub statements: Vec<Stmt>,
}

fn quote(dialect: DbKind, ident: &str) -> String {
    quote_ident(ident, if dialect == DbKind::Mysql { '`' } else { '"' })
}

/// `"schema"."table"` / `` `db`.`table` `` / `"main"."table"`.
pub fn qualified(dialect: DbKind, t: &TableRef) -> String {
    match dialect {
        DbKind::Postgres => match &t.schema {
            Some(s) => format!("{}.{}", quote(dialect, s), quote(dialect, &t.name)),
            None => quote(dialect, &t.name),
        },
        _ => format!(
            "{}.{}",
            quote(dialect, &t.database),
            quote(dialect, &t.name)
        ),
    }
}

/// Builds the SQL and its readable twin side by side.
struct Builder {
    dialect: DbKind,
    sql: String,
    readable: String,
    params: Vec<Param>,
}

impl Builder {
    fn new(dialect: DbKind) -> Self {
        Self {
            dialect,
            sql: String::new(),
            readable: String::new(),
            params: Vec::new(),
        }
    }

    fn push(&mut self, s: &str) {
        self.sql.push_str(s);
        self.readable.push_str(s);
    }

    fn ident(&mut self, name: &str) {
        let q = quote(self.dialect, name);
        self.push(&q);
    }

    fn bind(&mut self, p: Param, readable: &str) {
        self.params.push(p);
        if self.dialect == DbKind::Postgres {
            let _ = write!(self.sql, "${}", self.params.len());
        } else {
            self.sql.push('?');
        }
        self.readable.push_str(readable);
    }

    fn finish(self, change: usize, op: Op) -> Stmt {
        Stmt {
            sql: self.sql,
            params: self.params,
            readable: self.readable,
            change,
            op,
        }
    }
}

fn change_error(index: usize, message: impl Into<String>) -> DbError {
    let mut e = DbError::config(message);
    e.data = Some(Box::new(serde_json::json!({ "change": index })));
    e
}

fn column<'a>(meta: &'a TableMeta, name: &str, index: usize) -> DbResult<&'a EditColumn> {
    meta.columns
        .iter()
        .find(|c| c.name == name)
        .ok_or_else(|| change_error(index, tr!(EDIT_TABLE_HAS_NO_COLUMN_NAME, name)))
}

/// The statements for `changes`. Fails (naming the change) on anything the table does not
/// allow: read-only tables or columns, missing keys.
pub fn plan(
    dialect: DbKind,
    table: &TableRef,
    meta: &TableMeta,
    changes: &[Change],
) -> DbResult<Plan> {
    if let Some(ro) = &meta.read_only {
        return Err(DbError::config(ro.message.clone()));
    }
    let key = meta
        .key
        .as_ref()
        .ok_or_else(|| DbError::config(trs!(EDIT_TABLE_HAS_NO_KEY_LOCATE)))?;
    let mut deletes = Vec::new();
    let mut updates = Vec::new();
    let mut inserts = Vec::new();
    for (i, change) in changes.iter().enumerate() {
        match change {
            Change::Delete { key: k } => {
                let mut b = Builder::new(dialect);
                b.push("DELETE FROM ");
                b.push(&qualified(dialect, table));
                where_key(&mut b, meta, key, k, i)?;
                deletes.push(b.finish(i, Op::Delete));
            }
            Change::Update { key: k, old, set } => {
                if set.is_empty() {
                    continue;
                }
                let mut b = Builder::new(dialect);
                b.push("UPDATE ");
                b.push(&qualified(dialect, table));
                b.push(" SET ");
                for (n, s) in set.iter().enumerate() {
                    let col = editable(meta, &s.column, i)?;
                    if n > 0 {
                        b.push(", ");
                    }
                    b.ident(&col.name);
                    b.push(" = ");
                    match &s.value {
                        EditValue::Null => b.push("NULL"),
                        EditValue::Default if dialect == DbKind::Sqlite => {
                            // SQLite has no DEFAULT in UPDATE: use the column's own expression.
                            match &col.default {
                                Some(expr) => b.push(&format!("({expr})")),
                                None => b.push("NULL"),
                            }
                        }
                        EditValue::Default => b.push("DEFAULT"),
                        EditValue::Text(t) => {
                            let (p, r) = assign_param(dialect, col, t);
                            b.bind(p, &r);
                        }
                    }
                }
                where_key(&mut b, meta, key, k, i)?;
                // The edited columns first, then any other loaded value given (query results
                // send every column of the row they show).
                let edited = set
                    .iter()
                    .filter_map(|s| old.iter().find(|o| o.column == s.column));
                let others = old
                    .iter()
                    .filter(|o| !set.iter().any(|s| s.column == o.column));
                let mut done: Vec<&str> = Vec::new();
                for o in edited.chain(others) {
                    if done.contains(&o.column.as_str()) {
                        continue;
                    }
                    done.push(&o.column);
                    let col = column(meta, &o.column, i)?;
                    if col.key && key.kind != KeyKind::Rowid {
                        continue; // already in the key condition
                    }
                    still_equal(&mut b, dialect, col, &o.value);
                }
                updates.push(b.finish(i, Op::Update));
            }
            Change::Insert { set } => {
                let given: Vec<(&EditColumn, &EditValue)> = set
                    .iter()
                    .filter(|s| s.value != EditValue::Default)
                    .map(|s| editable(meta, &s.column, i).map(|c| (c, &s.value)))
                    .collect::<DbResult<_>>()?;
                let mut b = Builder::new(dialect);
                b.push("INSERT INTO ");
                b.push(&qualified(dialect, table));
                if given.is_empty() {
                    b.push(if dialect == DbKind::Mysql {
                        " () VALUES ()"
                    } else {
                        " DEFAULT VALUES"
                    });
                } else {
                    b.push(" (");
                    for (n, (c, _)) in given.iter().enumerate() {
                        if n > 0 {
                            b.push(", ");
                        }
                        b.ident(&c.name);
                    }
                    b.push(") VALUES (");
                    for (n, (c, v)) in given.iter().enumerate() {
                        if n > 0 {
                            b.push(", ");
                        }
                        match v {
                            EditValue::Text(t) => {
                                let (p, r) = assign_param(dialect, c, t);
                                b.bind(p, &r);
                            }
                            _ => b.push("NULL"),
                        }
                    }
                    b.push(")");
                }
                // The new row's key, to read it back (MySQL: LAST_INSERT_ID instead).
                match dialect {
                    DbKind::Postgres => {
                        b.push(" RETURNING ");
                        for (n, c) in key.columns.iter().enumerate() {
                            if n > 0 {
                                b.push(", ");
                            }
                            b.ident(c);
                            b.push("::text");
                        }
                    }
                    DbKind::Sqlite => {
                        b.push(" RETURNING ");
                        for (n, c) in key.columns.iter().enumerate() {
                            if n > 0 {
                                b.push(", ");
                            }
                            if key.kind == KeyKind::Rowid {
                                b.push(c);
                            } else {
                                b.ident(c);
                            }
                        }
                    }
                    _ => {}
                }
                inserts.push(b.finish(i, Op::Insert));
            }
        }
    }
    let mut statements = deletes;
    statements.extend(updates);
    statements.extend(inserts);
    Ok(Plan { statements })
}

fn editable<'a>(meta: &'a TableMeta, name: &str, index: usize) -> DbResult<&'a EditColumn> {
    let col = column(meta, name, index)?;
    if let Some(why) = &col.read_only {
        return Err(change_error(
            index,
            tr!(EDIT_COLUMN_NAME_CANT_CHANGED_WHY, name, why),
        ));
    }
    Ok(col)
}

/// ` WHERE "k1" = ? AND "k2" = ?` from the row's key values.
fn where_key(
    b: &mut Builder,
    meta: &TableMeta,
    key: &RowKey,
    values: &[CellValue],
    index: usize,
) -> DbResult<()> {
    b.push(" WHERE ");
    for (n, name) in key.columns.iter().enumerate() {
        let v = values
            .iter()
            .find(|v| &v.column == name)
            .ok_or_else(|| change_error(index, tr!(EDIT_MISSING_VALUE_KEY_COLUMN_NAME, name)))?;
        if n > 0 {
            b.push(" AND ");
        }
        if key.kind == KeyKind::Rowid {
            let Cell::Text(t) = &v.value else {
                return Err(change_error(index, trs!(EDIT_INVALID_ROWID)));
            };
            let id: i64 = t
                .parse()
                .map_err(|_| change_error(index, tr!(EDIT_INVALID_ROWID_T, t)))?;
            b.push(name);
            b.push(" = ");
            b.bind(Param::Int(id), t);
            continue;
        }
        let col = column(meta, name, index)?;
        b.ident(&col.name);
        b.push(" = ");
        match &v.value {
            Cell::Null => return Err(change_error(index, tr!(EDIT_KEY_COLUMN_NAME_NULL_SO, name))),
            Cell::Text(t) => compare_param(b, col, t),
            Cell::Blob { blob } => {
                let bytes = (blob.hex.len() == blob.len * 2)
                    .then(|| decode_hex(&blob.hex))
                    .flatten()
                    .ok_or_else(|| {
                        change_error(index, tr!(EDIT_BINARY_VALUE_KEY_COLUMN_NAME, name))
                    })?;
                let r = bytes_literal(b.dialect, &bytes);
                b.bind(Param::Bytes(bytes), &r);
            }
        }
    }
    Ok(())
}

/// ` AND <column still holds the value the user saw>` for an edited column.
fn still_equal(b: &mut Builder, dialect: DbKind, col: &EditColumn, old: &Cell) {
    match old {
        Cell::Null => {
            b.push(" AND ");
            b.ident(&col.name);
            b.push(" IS NULL");
        }
        Cell::Text(t) => {
            if matches!(col.bind, Bind::Approx | Bind::NoCompare | Bind::Binary) {
                return;
            }
            b.push(" AND ");
            b.ident(&col.name);
            if dialect == DbKind::Postgres && col.bind == Bind::Json {
                // json / xml have no `=`; their text is exactly what was stored.
                b.push("::text");
            }
            b.push(" = ");
            compare_param(b, col, t);
        }
        Cell::Blob { .. } => {}
    }
}

/// A placeholder comparing `text` with the column (exact for numbers, JSON, decimals).
fn compare_param(b: &mut Builder, col: &EditColumn, text: &str) {
    let dialect = b.dialect;
    let r = readable(dialect, col, text);
    match (&col.bind, dialect) {
        (Bind::Decimal(spec), DbKind::Mysql) => {
            b.push("CAST(");
            b.bind(Param::Text(text.to_owned()), &r);
            b.push(&format!(" AS {spec})"));
        }
        (Bind::Json, DbKind::Mysql) => {
            b.push("CAST(");
            b.bind(Param::Text(text.to_owned()), &r);
            b.push(" AS JSON)");
        }
        _ => {
            let p = typed_param(dialect, &col.bind, text);
            b.bind(p, &r);
        }
    }
}

/// Parameter and readable form of a new value.
pub(crate) fn assign_param(dialect: DbKind, col: &EditColumn, text: &str) -> (Param, String) {
    let p = match (&col.bind, dialect) {
        // FLOAT / DOUBLE / DECIMAL / JSON: the server parses the text itself (exact).
        (Bind::Approx | Bind::Decimal(_) | Bind::Json, DbKind::Mysql) => {
            Param::Text(text.to_owned())
        }
        _ => typed_param(dialect, &col.bind, text),
    };
    (p, readable(dialect, col, text))
}

fn typed_param(dialect: DbKind, bind: &Bind, text: &str) -> Param {
    match (dialect, bind) {
        (DbKind::Postgres, _) => Param::Text(text.to_owned()),
        (DbKind::Mysql, Bind::Int) => text
            .trim()
            .parse()
            .map(Param::Int)
            .unwrap_or_else(|_| Param::Text(text.to_owned())),
        (DbKind::Mysql, Bind::UInt) => text
            .trim()
            .parse()
            .map(Param::UInt)
            .unwrap_or_else(|_| Param::Text(text.to_owned())),
        (DbKind::Mysql, Bind::Bit) => {
            let t = text.trim();
            let parsed =
                if !t.is_empty() && t.len() <= 64 && t.chars().all(|c| c == '0' || c == '1') {
                    u64::from_str_radix(t, 2).ok()
                } else {
                    t.strip_prefix("b'")
                        .and_then(|r| r.strip_suffix('\''))
                        .and_then(|bits| u64::from_str_radix(bits, 2).ok())
                        .or_else(|| t.parse().ok())
                };
            parsed
                .map(Param::UInt)
                .unwrap_or_else(|| Param::Text(text.to_owned()))
        }
        (DbKind::Sqlite, Bind::Untyped) => untyped_param(text),
        _ => Param::Text(text.to_owned()),
    }
}

/// SQLite without affinity: a number that reads back exactly as typed is bound as a number.
fn untyped_param(text: &str) -> Param {
    if let Ok(i) = text.parse::<i64>() {
        if i.to_string() == text {
            return Param::Int(i);
        }
    }
    if let Ok(f) = text.parse::<f64>() {
        if f.is_finite() && format!("{f:?}") == text {
            return Param::Double(f);
        }
    }
    Param::Text(text.to_owned())
}

/// The value as an SQL literal, for people: numbers bare, booleans as TRUE / FALSE on
/// PostgreSQL, strings quoted.
fn readable(dialect: DbKind, col: &EditColumn, text: &str) -> String {
    let numeric = matches!(
        col.editor,
        EditorKind::Integer | EditorKind::Decimal | EditorKind::Float
    ) || (col.editor == EditorKind::Bool && dialect != DbKind::Postgres)
        || (col.bind == Bind::Untyped && !matches!(untyped_param(text), Param::Text(_)));
    if numeric && is_number(text) {
        return text.to_owned();
    }
    if col.editor == EditorKind::Bool && dialect == DbKind::Postgres {
        match text.to_ascii_lowercase().as_str() {
            "t" | "true" => return "TRUE".into(),
            "f" | "false" => return "FALSE".into(),
            _ => {}
        }
    }
    if col.editor == EditorKind::Bit
        && !text.is_empty()
        && text.chars().all(|c| c == '0' || c == '1')
    {
        return format!("b'{text}'");
    }
    string_literal(dialect, text)
}

fn is_number(s: &str) -> bool {
    let s = s.strip_prefix(['-', '+']).unwrap_or(s);
    let (mant, exp) = match s.find(['e', 'E']) {
        Some(i) => (&s[..i], Some(&s[i + 1..])),
        None => (s, None),
    };
    let mut parts = mant.splitn(2, '.');
    let int = parts.next().unwrap_or("");
    let frac = parts.next();
    let digits = |x: &str| x.chars().all(|c| c.is_ascii_digit());
    let ok_mant =
        digits(int) && frac.is_none_or(digits) && (int.len() + frac.map_or(0, str::len)) > 0;
    let ok_exp = exp.is_none_or(|e| {
        let e = e.strip_prefix(['-', '+']).unwrap_or(e);
        !e.is_empty() && digits(e)
    });
    ok_mant && ok_exp
}

/// `'text'` with quotes doubled; MySQL also escapes backslashes (default sql_mode), and
/// PostgreSQL writes one with a backslash as `E'…'` (as `sqlgen::string_literal`).
pub fn string_literal(dialect: DbKind, s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    if dialect == DbKind::Postgres && s.contains('\\') {
        out.push('E');
    }
    out.push('\'');
    for c in s.chars() {
        match c {
            '\'' => out.push_str("''"),
            '\\' if matches!(dialect, DbKind::Mysql | DbKind::Postgres) => out.push_str("\\\\"),
            c => out.push(c),
        }
    }
    out.push('\'');
    out
}

fn bytes_literal(dialect: DbKind, bytes: &[u8]) -> String {
    let hex = crate::value::hex_prefix(bytes, bytes.len());
    match dialect {
        DbKind::Postgres => format!("E'\\\\x{hex}'"),
        _ => format!("X'{hex}'"),
    }
}

pub fn decode_hex(hex: &str) -> Option<Vec<u8>> {
    if !hex.len().is_multiple_of(2) {
        return None;
    }
    (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(hex.get(i..i + 2)?, 16).ok())
        .collect()
}

// ---------------------------------------------------------------------------------------
// Reading rows back
// ---------------------------------------------------------------------------------------

/// `SELECT` of one row by its key, columns in `meta` order (plus the rowid first for rowid
/// keys), formatted like a table page: PostgreSQL wraps each column so it arrives as the
/// type's own text (`::text` differs for some types, e.g. inet); MySQL casts numbers and
/// dates to text.
pub fn select_row(
    dialect: DbKind,
    table: &TableRef,
    meta: &TableMeta,
    key: &[(String, Param)],
) -> (String, Vec<Param>) {
    let mut b = Builder::new(dialect);
    b.push("SELECT ");
    let mut first = true;
    if let Some(k) = meta.key.as_ref().filter(|k| k.kind == KeyKind::Rowid) {
        b.push(&k.columns[0]);
        first = false;
    }
    for c in &meta.columns {
        if !first {
            b.push(", ");
        }
        first = false;
        match dialect {
            DbKind::Postgres => {
                let q = quote(dialect, &c.name);
                b.push(&format!(
                    "CASE WHEN {q} IS NULL THEN NULL ELSE format('%s', {q}) END AS {q}"
                ));
            }
            // The binary protocol sends these as numbers / structs: as text, they read
            // exactly like a page (ZEROFILL, fractional seconds, FLOAT rounding).
            DbKind::Mysql
                if matches!(
                    c.editor,
                    EditorKind::Integer
                        | EditorKind::Float
                        | EditorKind::Bool
                        | EditorKind::Date
                        | EditorKind::Time
                        | EditorKind::DateTime
                ) =>
            {
                let q = quote(dialect, &c.name);
                b.push(&format!("CAST({q} AS CHAR) AS {q}"));
            }
            _ => b.ident(&c.name),
        }
    }
    b.push(" FROM ");
    b.push(&qualified(dialect, table));
    key_condition(&mut b, meta, key);
    (b.sql, b.params)
}

/// Length and hex (up to `max` bytes) of one binary cell.
pub fn select_hex(
    dialect: DbKind,
    table: &TableRef,
    meta: &TableMeta,
    column: &str,
    key: &[(String, Param)],
    max: usize,
) -> (String, Vec<Param>) {
    let mut b = Builder::new(dialect);
    let q = quote(dialect, column);
    b.push(&match dialect {
        DbKind::Postgres => format!(
            "SELECT octet_length({q})::text, encode(substring({q} from 1 for {max}), 'hex')"
        ),
        DbKind::Mysql => format!("SELECT LENGTH({q}), HEX(SUBSTRING({q}, 1, {max}))"),
        _ => format!("SELECT length({q}), hex(substr({q}, 1, {max}))"),
    });
    b.push(" FROM ");
    b.push(&qualified(dialect, table));
    key_condition(&mut b, meta, key);
    (b.sql, b.params)
}

fn key_condition(b: &mut Builder, meta: &TableMeta, key: &[(String, Param)]) {
    let rowid = meta.key.as_ref().is_some_and(|k| k.kind == KeyKind::Rowid);
    b.push(" WHERE ");
    for (n, (name, p)) in key.iter().enumerate() {
        if n > 0 {
            b.push(" AND ");
        }
        if rowid {
            b.push(name);
        } else {
            b.ident(name);
        }
        b.push(" = ");
        let col = meta.columns.iter().find(|c| &c.name == name);
        match (col.map(|c| &c.bind), b.dialect) {
            (Some(Bind::Decimal(spec)), DbKind::Mysql) => {
                let spec = spec.clone();
                b.push("CAST(");
                b.bind(p.clone(), "?");
                b.push(&format!(" AS {spec})"));
            }
            _ => b.bind(p.clone(), "?"),
        }
    }
}

/// Bound key values for re-reading a row, from cells (a loaded row) or text (returned by an
/// INSERT). `None` when a key value is missing.
pub fn key_params(
    dialect: DbKind,
    meta: &TableMeta,
    cells: &[(String, Cell)],
) -> Option<Vec<(String, Param)>> {
    let key = meta.key.as_ref()?;
    key.columns
        .iter()
        .map(|name| {
            let cell = &cells.iter().find(|(n, _)| n == name)?.1;
            let p = match cell {
                Cell::Null => return None,
                Cell::Text(t) if key.kind == KeyKind::Rowid => Param::Int(t.parse().ok()?),
                Cell::Text(t) => {
                    let col = meta.columns.iter().find(|c| &c.name == name)?;
                    typed_param(dialect, &col.bind, t)
                }
                Cell::Blob { blob } if blob.hex.len() == blob.len * 2 => {
                    Param::Bytes(decode_hex(&blob.hex)?)
                }
                Cell::Blob { .. } => return None,
            };
            Some((name.clone(), p))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::value::BlobPreview;

    fn t(db: &str, schema: Option<&str>, name: &str) -> TableRef {
        TableRef {
            database: db.into(),
            schema: schema.map(Into::into),
            name: name.into(),
        }
    }

    fn col(kind: DbKind, name: &str, ty: &str, base: &str) -> EditColumn {
        classify(
            kind,
            RawColumn {
                name: name.into(),
                type_name: ty.into(),
                base: base.into(),
                nullable: true,
                ..Default::default()
            },
        )
    }

    fn not_null(mut c: EditColumn) -> EditColumn {
        c.nullable = false;
        c
    }

    fn text(s: &str) -> Cell {
        Cell::Text(s.into())
    }

    fn cv(column: &str, value: Cell) -> CellValue {
        CellValue {
            column: column.into(),
            value,
        }
    }

    fn sv(column: &str, value: EditValue) -> SetValue {
        SetValue {
            column: column.into(),
            value,
        }
    }

    fn txt(s: &str) -> EditValue {
        EditValue::Text(s.into())
    }

    fn meta(kind: DbKind, table: &TableRef, columns: Vec<EditColumn>, pk: &[&str]) -> TableMeta {
        table_meta(
            ObjectKind::Table,
            table,
            columns,
            pk.iter().map(|s| s.to_string()).collect(),
            Vec::new(),
            None,
            kind,
        )
    }

    #[test]
    fn identifiers_are_quoted_per_dialect() {
        // Spaces, upper case, reserved words, quote characters.
        let pg = t("db", Some("My Schema"), "Order Items");
        let cols = vec![
            not_null(col(DbKind::Postgres, "Select", "integer", "int4")),
            col(DbKind::Postgres, "user \"name\"", "text", "text"),
        ];
        let m = meta(DbKind::Postgres, &pg, cols, &["Select"]);
        let p = plan(
            DbKind::Postgres,
            &pg,
            &m,
            &[Change::Update {
                key: vec![cv("Select", text("7"))],
                old: vec![cv("user \"name\"", text("a"))],
                set: vec![sv("user \"name\"", txt("b"))],
            }],
        )
        .unwrap();
        let s = &p.statements[0];
        assert_eq!(
            s.sql,
            r#"UPDATE "My Schema"."Order Items" SET "user ""name""" = $1 WHERE "Select" = $2 AND "user ""name""" = $3"#
        );
        assert_eq!(
            s.params,
            vec![
                Param::Text("b".into()),
                Param::Text("7".into()),
                Param::Text("a".into())
            ]
        );
        assert_eq!(
            s.readable,
            r#"UPDATE "My Schema"."Order Items" SET "user ""name""" = 'b' WHERE "Select" = 7 AND "user ""name""" = 'a'"#
        );

        let my = t("shop db", None, "order");
        let cols = vec![
            not_null(col(DbKind::Mysql, "key", "int", "int")),
            col(DbKind::Mysql, "we`ird", "varchar(10)", "varchar"),
        ];
        let m = meta(DbKind::Mysql, &my, cols, &["key"]);
        let p = plan(
            DbKind::Mysql,
            &my,
            &m,
            &[Change::Delete {
                key: vec![cv("key", text("1"))],
            }],
        )
        .unwrap();
        assert_eq!(
            p.statements[0].sql,
            "DELETE FROM `shop db`.`order` WHERE `key` = ?"
        );
        assert_eq!(p.statements[0].params, vec![Param::Int(1)]);

        let lite = t("main", None, "group");
        let cols = vec![not_null(col(DbKind::Sqlite, "Index", "TEXT", "TEXT"))];
        let m = meta(DbKind::Sqlite, &lite, cols, &["Index"]);
        let p = plan(
            DbKind::Sqlite,
            &lite,
            &m,
            &[Change::Insert {
                set: vec![sv("Index", txt("x"))],
            }],
        )
        .unwrap();
        assert_eq!(
            p.statements[0].sql,
            r#"INSERT INTO "main"."group" ("Index") VALUES (?) RETURNING "Index""#
        );
        assert_eq!(
            p.statements[0].readable,
            r#"INSERT INTO "main"."group" ("Index") VALUES ('x') RETURNING "Index""#
        );
    }

    #[test]
    fn null_and_default() {
        // The schema only matters to PostgreSQL.
        let table = t("db", Some("public"), "t");
        for kind in [DbKind::Postgres, DbKind::Mysql, DbKind::Sqlite] {
            let mut d = col(
                kind,
                "d",
                "integer",
                if kind == DbKind::Postgres {
                    "int4"
                } else {
                    "int"
                },
            );
            d.default = Some("42".into());
            let cols = vec![
                not_null(col(
                    kind,
                    "id",
                    "integer",
                    if kind == DbKind::Postgres {
                        "int4"
                    } else {
                        "int"
                    },
                )),
                d,
                col(kind, "n", "text", "text"),
            ];
            let m = meta(kind, &table, cols, &["id"]);
            let p = plan(
                kind,
                &table,
                &m,
                &[
                    Change::Update {
                        key: vec![cv("id", text("1"))],
                        old: vec![cv("d", Cell::Null), cv("n", text("x"))],
                        set: vec![sv("d", EditValue::Default), sv("n", EditValue::Null)],
                    },
                    Change::Insert {
                        set: vec![sv("d", EditValue::Default), sv("n", EditValue::Null)],
                    },
                    Change::Insert { set: vec![] },
                ],
            )
            .unwrap();
            let upd = &p.statements[0].readable;
            let ins = &p.statements[1].readable;
            let empty = &p.statements[2].readable;
            match kind {
                DbKind::Postgres => {
                    assert_eq!(
                        upd,
                        r#"UPDATE "public"."t" SET "d" = DEFAULT, "n" = NULL WHERE "id" = 1 AND "d" IS NULL AND "n" = 'x'"#
                    );
                    assert_eq!(
                        ins,
                        r#"INSERT INTO "public"."t" ("n") VALUES (NULL) RETURNING "id"::text"#
                    );
                    assert_eq!(
                        empty,
                        r#"INSERT INTO "public"."t" DEFAULT VALUES RETURNING "id"::text"#
                    );
                }
                DbKind::Mysql => {
                    assert_eq!(upd, "UPDATE `db`.`t` SET `d` = DEFAULT, `n` = NULL WHERE `id` = 1 AND `d` IS NULL AND `n` = 'x'");
                    assert_eq!(ins, "INSERT INTO `db`.`t` (`n`) VALUES (NULL)");
                    assert_eq!(empty, "INSERT INTO `db`.`t` () VALUES ()");
                }
                _ => {
                    // No DEFAULT in SQLite's UPDATE: the column's expression.
                    assert_eq!(
                        upd,
                        r#"UPDATE "db"."t" SET "d" = (42), "n" = NULL WHERE "id" = 1 AND "d" IS NULL AND "n" = 'x'"#
                    );
                    assert_eq!(
                        empty,
                        r#"INSERT INTO "db"."t" DEFAULT VALUES RETURNING "id""#
                    );
                }
            }
            // NULL and DEFAULT are written into the SQL, never bound.
            assert_eq!(p.statements[1].params.len(), 0);
        }
    }

    #[test]
    fn query_results_check_every_loaded_column() {
        // A query result sends the row's other columns too: all must be unchanged. Floats are
        // never compared (rounded text), nor are key columns twice.
        let table = t("db", None, "t");
        let cols = vec![
            not_null(col(DbKind::Mysql, "id", "int", "int")),
            col(DbKind::Mysql, "name", "varchar(20)", "varchar"),
            col(DbKind::Mysql, "note", "text", "text"),
            col(DbKind::Mysql, "w", "double", "double"),
        ];
        let m = meta(DbKind::Mysql, &table, cols, &["id"]);
        let p = plan(
            DbKind::Mysql,
            &table,
            &m,
            &[Change::Update {
                key: vec![cv("id", text("3"))],
                old: vec![
                    cv("id", text("3")),
                    cv("note", Cell::Null),
                    cv("name", text("a")),
                    cv("w", text("0.1")),
                ],
                set: vec![sv("name", txt("b"))],
            }],
        )
        .unwrap();
        assert_eq!(
            p.statements[0].readable,
            "UPDATE `db`.`t` SET `name` = 'b' WHERE `id` = 3 AND `name` = 'a' AND `note` IS NULL"
        );
    }

    #[test]
    fn composite_keys_and_order() {
        let table = t("db", Some("public"), "order_items");
        let cols = vec![
            not_null(col(DbKind::Postgres, "order_id", "bigint", "int8")),
            not_null(col(DbKind::Postgres, "product_id", "integer", "int4")),
            col(DbKind::Postgres, "qty", "integer", "int4"),
        ];
        let m = meta(DbKind::Postgres, &table, cols, &["order_id", "product_id"]);
        assert_eq!(m.key.as_ref().unwrap().kind, KeyKind::Primary);
        assert!(m.columns[0].key && m.columns[1].key && !m.columns[2].key);
        let key = vec![
            cv("product_id", text("2")),
            cv("order_id", text("9223372036854775807")),
        ];
        let p = plan(
            DbKind::Postgres,
            &table,
            &m,
            &[
                Change::Insert {
                    set: vec![
                        sv("order_id", txt("1")),
                        sv("product_id", txt("1")),
                        sv("qty", txt("3")),
                    ],
                },
                Change::Update {
                    key: key.clone(),
                    old: vec![cv("qty", text("1"))],
                    set: vec![sv("qty", txt("5"))],
                },
                Change::Delete { key },
            ],
        )
        .unwrap();
        // Deletes, then updates, then inserts; each remembers its change.
        let ops: Vec<(Op, usize)> = p.statements.iter().map(|s| (s.op, s.change)).collect();
        assert_eq!(ops, vec![(Op::Delete, 2), (Op::Update, 1), (Op::Insert, 0)]);
        assert_eq!(
            p.statements[0].sql,
            r#"DELETE FROM "public"."order_items" WHERE "order_id" = $1 AND "product_id" = $2"#
        );
        // BIGINT max stays text all the way.
        assert_eq!(
            p.statements[0].params[0],
            Param::Text("9223372036854775807".into())
        );
        assert_eq!(
            p.statements[2].sql,
            r#"INSERT INTO "public"."order_items" ("order_id", "product_id", "qty") VALUES ($1, $2, $3) RETURNING "order_id"::text, "product_id"::text"#
        );
    }

    #[test]
    fn mysql_types_bind_exactly() {
        let table = t("db", None, "t");
        let cols = vec![
            not_null(col(DbKind::Mysql, "id", "bigint unsigned", "bigint")),
            col(DbKind::Mysql, "amount", "decimal(40,10)", "decimal"),
            col(DbKind::Mysql, "doc", "json", "json"),
            col(DbKind::Mysql, "f", "float", "float"),
            col(DbKind::Mysql, "flags", "bit(8)", "bit"),
            col(DbKind::Mysql, "size", "enum('small','it''s')", "enum"),
            col(DbKind::Mysql, "ok", "tinyint(1)", "tinyint"),
            col(DbKind::Mysql, "path", "varchar(100)", "varchar"),
        ];
        assert_eq!(
            cols[5].values.as_deref(),
            Some(&["small".to_string(), "it's".to_string()][..])
        );
        assert_eq!(cols[6].editor, EditorKind::Bool);
        let m = meta(DbKind::Mysql, &table, cols, &["id"]);
        let p = plan(
            DbKind::Mysql,
            &table,
            &m,
            &[Change::Update {
                key: vec![cv("id", text("18446744073709551615"))],
                old: vec![
                    cv("amount", text("12345678901234567890.0123456789")),
                    cv("doc", text(r#"{"a": 1}"#)),
                    cv("f", text("3.14")),
                    cv("flags", text("00000101")),
                ],
                set: vec![
                    sv("amount", txt("0.0000000001")),
                    sv("doc", txt(r#"{"a": 2}"#)),
                    sv("f", txt("2.5")),
                    sv("flags", txt("00000110")),
                    sv("path", txt(r"C:\temp 'x'")),
                ],
            }],
        )
        .unwrap();
        let s = &p.statements[0];
        assert_eq!(
            s.sql,
            "UPDATE `db`.`t` SET `amount` = ?, `doc` = ?, `f` = ?, `flags` = ?, `path` = ? WHERE `id` = ? \
             AND `amount` = CAST(? AS DECIMAL(40,10)) AND `doc` = CAST(? AS JSON) AND `flags` = ?"
        );
        assert_eq!(
            s.params,
            vec![
                Param::Text("0.0000000001".into()),
                Param::Text(r#"{"a": 2}"#.into()),
                Param::Text("2.5".into()),
                Param::UInt(6),
                Param::Text(r"C:\temp 'x'".into()),
                Param::UInt(u64::MAX),
                Param::Text("12345678901234567890.0123456789".into()),
                Param::Text(r#"{"a": 1}"#.into()),
                Param::UInt(5),
            ]
        );
        assert!(
            s.readable.contains(r"`path` = 'C:\\temp ''x'''"),
            "{}",
            s.readable
        );
        assert!(
            s.readable.contains("`flags` = b'00000110'"),
            "{}",
            s.readable
        );
    }

    #[test]
    fn postgres_types() {
        let table = t("db", Some("public"), "t");
        let cols = vec![
            not_null(col(DbKind::Postgres, "id", "uuid", "uuid")),
            col(DbKind::Postgres, "j", "json", "json"),
            col(DbKind::Postgres, "jb", "jsonb", "jsonb"),
            col(DbKind::Postgres, "p", "point", "point"),
            col(DbKind::Postgres, "ok", "boolean", "bool"),
            col(
                DbKind::Postgres,
                "at",
                "timestamp with time zone",
                "timestamptz",
            ),
            col(DbKind::Postgres, "tags", "text[]", "_text"),
        ];
        assert_eq!(cols[5].editor, EditorKind::DateTimeTz);
        assert_eq!(cols[2].editor, EditorKind::Json);
        let m = meta(DbKind::Postgres, &table, cols, &["id"]);
        let p = plan(
            DbKind::Postgres,
            &table,
            &m,
            &[Change::Update {
                key: vec![cv("id", text("a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11"))],
                old: vec![
                    cv("j", text("[]")),
                    cv("jb", text("{}")),
                    cv("p", text("(1,2)")),
                    cv("ok", text("t")),
                    cv("tags", text("{a,b}")),
                ],
                set: vec![
                    sv("j", txt("[1]")),
                    sv("jb", txt(r#"{"a": "中文 😀"}"#)),
                    sv("p", txt("(3,4)")),
                    sv("ok", txt("f")),
                    sv("tags", txt("{c}")),
                ],
            }],
        )
        .unwrap();
        let s = &p.statements[0];
        // json: compared as text; point: not compared (no `=`); arrays and jsonb as values.
        assert!(
            s.sql.ends_with(
                r#"WHERE "id" = $6 AND "j"::text = $7 AND "jb" = $8 AND "ok" = $9 AND "tags" = $10"#
            ),
            "{}",
            s.sql
        );
        assert!(s.readable.contains(r#""ok" = FALSE"#), "{}", s.readable);
        assert!(
            s.readable.contains(r#""jb" = '{"a": "中文 😀"}'"#),
            "{}",
            s.readable
        );
    }

    #[test]
    fn sqlite_rowid_and_untyped_columns() {
        let table = t("main", None, "log");
        let cols = vec![
            col(DbKind::Sqlite, "a", "", ""),
            col(DbKind::Sqlite, "b", "BLOB", "BLOB"),
        ];
        let m = table_meta(
            ObjectKind::Table,
            &table,
            cols,
            vec![],
            vec![],
            Some("rowid".into()),
            DbKind::Sqlite,
        );
        assert_eq!(m.key.as_ref().unwrap().kind, KeyKind::Rowid);
        assert!(m.read_only.is_none());
        assert!(m.columns[1].read_only.is_some(), "BLOB is view-only");
        let p = plan(
            DbKind::Sqlite,
            &table,
            &m,
            &[
                Change::Update {
                    key: vec![cv("rowid", text("3"))],
                    old: vec![cv("a", text("5"))],
                    set: vec![sv("a", txt("hello"))],
                },
                Change::Insert {
                    set: vec![sv("a", txt("1.5"))],
                },
            ],
        )
        .unwrap();
        assert_eq!(
            p.statements[0].sql,
            r#"UPDATE "main"."log" SET "a" = ? WHERE rowid = ? AND "a" = ?"#
        );
        // Untyped column: numbers bound as numbers so they match what is stored.
        assert_eq!(
            p.statements[0].params,
            vec![Param::Text("hello".into()), Param::Int(3), Param::Int(5)]
        );
        assert_eq!(p.statements[1].params, vec![Param::Double(1.5)]);
        assert_eq!(
            p.statements[1].sql,
            r#"INSERT INTO "main"."log" ("a") VALUES (?) RETURNING rowid"#
        );
        // Binary columns cannot be set.
        let e = plan(
            DbKind::Sqlite,
            &table,
            &m,
            &[Change::Insert {
                set: vec![sv("b", txt("x"))],
            }],
        )
        .unwrap_err();
        assert!(e.message.contains("二进制"), "{}", e.message);
        assert_eq!(e.data.unwrap()["change"], 0);
    }

    #[test]
    fn keys_and_read_only_tables() {
        let table = t("db", None, "t");
        let a = not_null(col(DbKind::Mysql, "a", "int", "int"));
        let b = col(DbKind::Mysql, "b", "int", "int");
        // A unique index with a nullable column does not identify rows.
        let m = table_meta(
            ObjectKind::Table,
            &table,
            vec![a.clone(), b.clone()],
            vec![],
            vec![UniqueIndex {
                name: "u_ab".into(),
                columns: vec!["a".into(), "b".into()],
            }],
            None,
            DbKind::Mysql,
        );
        assert!(m.key.is_none());
        let ro = m.read_only.as_ref().unwrap();
        assert_eq!(ro.code, "no_key");
        assert!(ro.hint.as_ref().unwrap().contains("ADD PRIMARY KEY"));
        assert!(plan(DbKind::Mysql, &table, &m, &[Change::Delete { key: vec![] }]).is_err());
        // One whose columns are all NOT NULL does.
        let m = table_meta(
            ObjectKind::Table,
            &table,
            vec![a, b],
            vec![],
            vec![UniqueIndex {
                name: "u_a".into(),
                columns: vec!["a".into()],
            }],
            None,
            DbKind::Mysql,
        );
        assert_eq!(m.key.as_ref().unwrap().kind, KeyKind::Unique);
        assert!(m.read_only.is_none());
        // Views never.
        let v = table_meta(
            ObjectKind::View,
            &table,
            vec![],
            vec![],
            vec![],
            None,
            DbKind::Mysql,
        );
        assert_eq!(v.read_only.unwrap().code, "view");
    }

    #[test]
    fn generated_and_identity_columns_are_read_only() {
        let g = classify(
            DbKind::Postgres,
            RawColumn {
                name: "total".into(),
                base: "numeric".into(),
                generated: true,
                ..Default::default()
            },
        );
        assert!(g.read_only.as_deref().unwrap().contains("生成列"));
        let i = classify(
            DbKind::Postgres,
            RawColumn {
                name: "id".into(),
                base: "int8".into(),
                identity_always: true,
                ..Default::default()
            },
        );
        assert!(i.read_only.is_some() && i.auto);
        let table = t("db", Some("public"), "t");
        let m = meta(
            DbKind::Postgres,
            &table,
            vec![not_null(col(DbKind::Postgres, "k", "int", "int4")), g],
            &["k"],
        );
        let e = plan(
            DbKind::Postgres,
            &table,
            &m,
            &[Change::Update {
                key: vec![cv("k", text("1"))],
                old: vec![],
                set: vec![sv("total", txt("1"))],
            }],
        )
        .unwrap_err();
        assert!(e.message.contains("生成列"), "{}", e.message);
    }

    #[test]
    fn binary_keys_and_null_keys() {
        let table = t("db", None, "t");
        let m = meta(
            DbKind::Mysql,
            &table,
            vec![not_null(col(DbKind::Mysql, "id", "binary(16)", "binary"))],
            &["id"],
        );
        let full = Cell::Blob {
            blob: BlobPreview {
                len: 2,
                hex: "beef".into(),
            },
        };
        let p = plan(
            DbKind::Mysql,
            &table,
            &m,
            &[Change::Delete {
                key: vec![cv("id", full)],
            }],
        )
        .unwrap();
        assert_eq!(p.statements[0].params, vec![Param::Bytes(vec![0xbe, 0xef])]);
        assert_eq!(
            p.statements[0].readable,
            "DELETE FROM `db`.`t` WHERE `id` = X'beef'"
        );
        let cut = Cell::Blob {
            blob: BlobPreview {
                len: 64,
                hex: "00".repeat(32),
            },
        };
        assert!(plan(
            DbKind::Mysql,
            &table,
            &m,
            &[Change::Delete {
                key: vec![cv("id", cut)]
            }]
        )
        .is_err());
        assert!(plan(
            DbKind::Mysql,
            &table,
            &m,
            &[Change::Delete {
                key: vec![cv("id", Cell::Null)]
            }]
        )
        .is_err());
    }

    #[test]
    fn reading_rows_back() {
        let table = t("db", Some("public"), "t");
        let cols = vec![
            not_null(col(DbKind::Postgres, "id", "bigint", "int8")),
            col(DbKind::Postgres, "b", "bytea", "bytea"),
        ];
        let m = meta(DbKind::Postgres, &table, cols, &["id"]);
        let (sql, params) = select_row(
            DbKind::Postgres,
            &table,
            &m,
            &[("id".into(), Param::Text("5".into()))],
        );
        assert_eq!(
            sql,
            r#"SELECT CASE WHEN "id" IS NULL THEN NULL ELSE format('%s', "id") END AS "id", CASE WHEN "b" IS NULL THEN NULL ELSE format('%s', "b") END AS "b" FROM "public"."t" WHERE "id" = $1"#
        );
        assert_eq!(params.len(), 1);

        let my = t("db", None, "t");
        let cols = vec![
            not_null(col(DbKind::Mysql, "price", "decimal(10,2)", "decimal")),
            col(DbKind::Mysql, "f", "double", "double"),
        ];
        let m = meta(DbKind::Mysql, &my, cols, &["price"]);
        let key = key_params(DbKind::Mysql, &m, &[("price".into(), text("1.50"))]).unwrap();
        let (sql, _) = select_row(DbKind::Mysql, &my, &m, &key);
        assert_eq!(sql, "SELECT `price`, CAST(`f` AS CHAR) AS `f` FROM `db`.`t` WHERE `price` = CAST(? AS DECIMAL(10,2))");

        let lite = t("main", None, "t");
        let m = table_meta(
            ObjectKind::Table,
            &lite,
            vec![col(DbKind::Sqlite, "a", "TEXT", "TEXT")],
            vec![],
            vec![],
            Some("_rowid_".into()),
            DbKind::Sqlite,
        );
        let key = key_params(DbKind::Sqlite, &m, &[("_rowid_".into(), text("12"))]).unwrap();
        assert_eq!(key, vec![("_rowid_".to_string(), Param::Int(12))]);
        let (sql, _) = select_row(DbKind::Sqlite, &lite, &m, &key);
        assert_eq!(
            sql,
            r#"SELECT _rowid_, "a" FROM "main"."t" WHERE _rowid_ = ?"#
        );
        let (sql, _) = select_hex(DbKind::Sqlite, &lite, &m, "a", &key, 1024);
        assert_eq!(
            sql,
            r#"SELECT length("a"), hex(substr("a", 1, 1024)) FROM "main"."t" WHERE _rowid_ = ?"#
        );
    }

    #[test]
    fn literals_and_numbers() {
        assert!(is_number("-1.5e10") && is_number("42") && is_number(".5") && is_number("5."));
        assert!(
            !is_number("")
                && !is_number("1e")
                && !is_number("0x10")
                && !is_number("NaN")
                && !is_number("1,000")
        );
        assert_eq!(string_literal(DbKind::Postgres, r"it's \n"), r"E'it''s \\n'");
        assert_eq!(string_literal(DbKind::Mysql, r"it's \n"), r"'it''s \\n'");
        assert_eq!(
            mysql_members("set('read','write','admin')"),
            vec!["read", "write", "admin"]
        );
        assert_eq!(decode_hex("00ff"), Some(vec![0, 255]));
        assert_eq!(decode_hex("0"), None);
    }

    #[test]
    fn changes_deserialize_from_the_ui() {
        let json = r#"[
            {"op": "update", "key": [{"column": "id", "value": "1"}], "old": [{"column": "n", "value": null}],
             "set": [{"column": "n", "value": {"kind": "text", "value": ""}}, {"column": "m", "value": {"kind": "null"}}]},
            {"op": "insert", "set": [{"column": "d", "value": {"kind": "default"}}]},
            {"op": "delete", "key": [{"column": "id", "value": {"blob": {"len": 1, "hex": "ff"}}}]}
        ]"#;
        let changes: Vec<Change> = serde_json::from_str(json).unwrap();
        let Change::Update { old, set, .. } = &changes[0] else {
            panic!()
        };
        assert_eq!(old[0].value, Cell::Null);
        assert_eq!(set[0].value, EditValue::Text(String::new()));
        assert_eq!(set[1].value, EditValue::Null);
        assert!(
            matches!(&changes[1], Change::Insert { set } if set[0].value == EditValue::Default)
        );
        assert!(
            matches!(&changes[2], Change::Delete { key } if matches!(key[0].value, Cell::Blob { .. }))
        );
    }
}
