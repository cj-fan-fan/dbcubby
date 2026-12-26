//! Design → DDL.
//!
//! [`plan`] compares the table as read (`original`) with the edited one, item by item **by
//! id**, and writes the statements that turn one into the other:
//!
//! - PostgreSQL: one transaction (`BEGIN` … `COMMIT`), so a failure undoes everything;
//!   `CREATE INDEX CONCURRENTLY` cannot run in a transaction and comes after the commit.
//! - MySQL: DDL commits implicitly, so statements run one by one (one per change, so a failure
//!   says exactly what took effect). `ALGORITHM=INSTANT` / `INPLACE` where MySQL 8 can, with a
//!   plain fallback when the server refuses. Columns move with `FIRST` / `AFTER`.
//! - SQLite: renames, appended columns and indexes use ALTER / CREATE INDEX; anything else
//!   rebuilds the table following the 12 steps of <https://www.sqlite.org/lang_altertable.html>.
//!
//! An unchanged design gives no statement at all. Everything here is pure (no database), so
//! every dialect's output is unit tested; what needs the database (cast checks, triggers,
//! row counts) arrives in [`PlanContext`].

use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};

use super::model::*;
use super::types;
use crate::sql_comment::inline;
use crate::drivers::{quote_ident, DbKind, TableRef};
use crate::transfer::sqlgen::string_literal;

/// Rows above which MySQL statements that copy or rebuild the table get a warning.
pub const BIG_TABLE_ROWS: u64 = 1_000_000;

/// What [`plan`] needs to know about the database.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlanContext {
    /// Database / schema the table lives in (name ignored).
    pub table: TableRef,
    /// `MySQL 8.4.13`, `PostgreSQL 17.2`, `SQLite 3.46.0`.
    #[serde(default)]
    pub server_version: String,
    #[serde(default)]
    pub rows: Option<u64>,
    /// PostgreSQL: USING expressions typed by the user, by column id.
    #[serde(default)]
    pub using: HashMap<String, String>,
    /// PostgreSQL: column ids whose new type has no assignment cast from the old one (filled
    /// in by the command layer from `pg_cast`).
    #[serde(default)]
    pub needs_using: Vec<String>,
    /// SQLite: `PRAGMA foreign_keys` of the session.
    #[serde(default)]
    pub sqlite_fk_enforced: bool,
    /// SQLite: names of the triggers on the table (re-created after a rebuild).
    #[serde(default)]
    pub sqlite_triggers: Vec<String>,
}

/// How the executor treats a statement.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Role {
    Ddl,
    Begin,
    Commit,
    /// SQLite: `PRAGMA foreign_keys = OFF / ON` around a rebuild.
    FkOff,
    FkOn,
    /// SQLite: `PRAGMA foreign_key_check`; new violations abort the rebuild.
    FkCheck,
    /// SQLite: remember the table's triggers and AUTOINCREMENT counter before the DROP…
    SaveState,
    /// …and put them back after the rename.
    RestoreState,
    /// SQLite: every view must still compile after the rebuild.
    CheckViews,
    /// PostgreSQL: after the commit, outside any transaction (CREATE INDEX CONCURRENTLY).
    AfterCommit,
    /// SQLite: the rebuilt table takes the old name. Runs with `legacy_alter_table` on, so
    /// views that use the table (dropped a moment ago) do not stop the rename.
    RebuildRename,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DdlStatement {
    pub sql: String,
    pub role: Role,
    /// Why it is dangerous (shown in red): dropping columns or the table, lossy type
    /// changes, dropping the primary key.
    pub danger: Option<String>,
    /// Short note shown next to the statement (`INSTANT`, `大表`…).
    pub note: Option<String>,
    /// MySQL: the same without `ALGORITHM=…`, run when the server refuses the algorithm.
    pub fallback: Option<String>,
    /// MySQL: copies or rebuilds the table (not INSTANT).
    #[serde(skip)]
    pub heavy: bool,
    /// SQLite bookkeeping steps (save / restore a table's triggers and AUTOINCREMENT counter):
    /// the table they are about, when a script rebuilds more than one. `Some("")` on a
    /// [`Role::SaveState`] only records the foreign key violations already there.
    #[serde(skip)]
    pub table: Option<String>,
}

impl DdlStatement {
    pub fn ddl(sql: impl Into<String>) -> Self {
        Self {
            sql: sql.into(),
            role: Role::Ddl,
            danger: None,
            note: None,
            fallback: None,
            heavy: false,
            table: None,
        }
    }
    pub fn role(sql: impl Into<String>, role: Role) -> Self {
        Self {
            role,
            ..Self::ddl(sql)
        }
    }
    pub fn danger(mut self, why: impl Into<String>) -> Self {
        self.danger = Some(why.into());
        self
    }
    pub fn note(mut self, note: impl Into<String>) -> Self {
        self.note = Some(note.into());
        self
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum ExecMode {
    /// One transaction (PostgreSQL, SQLite): all or nothing.
    Transaction,
    /// One statement after another, each committed (MySQL).
    Stepwise,
    /// SQLite: the table is rebuilt.
    Rebuild,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ChangeItem {
    pub text: String,
    pub danger: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UsingNeed {
    pub column: String,
    pub name: String,
    pub from: String,
    pub to: String,
    pub suggestion: String,
}

/// What a plan note is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum NoteKind {
    Info,
    /// The statements cannot be rolled back (MySQL DDL).
    NoRollback,
    /// The table may be locked for a long time (large MySQL table).
    Locks,
    /// The whole table is rebuilt (SQLite).
    Rebuild,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DesignPlan {
    pub statements: Vec<DdlStatement>,
    /// What changes, in words.
    pub changes: Vec<ChangeItem>,
    /// Shown above the statements (MySQL cannot roll back, SQLite rebuilds…).
    pub notes: Vec<String>,
    /// What each of `notes` is about, in the same order (the UI highlights all but `Info`).
    pub note_kinds: Vec<NoteKind>,
    /// Problems that block saving.
    pub errors: Vec<String>,
    pub needs_using: Vec<UsingNeed>,
    pub mode: ExecMode,
    pub create: bool,
    pub dangerous: bool,
}

impl DesignPlan {
    /// Statements that change something (transaction control and SQLite bookkeeping left out).
    pub fn ddl_count(&self) -> usize {
        self.statements
            .iter()
            .filter(|s| matches!(s.role, Role::Ddl | Role::AfterCommit | Role::RebuildRename))
            .count()
    }
}

// ---------------------------------------------------------------------------------------
// Names
// ---------------------------------------------------------------------------------------

fn q(d: DbKind, ident: &str) -> String {
    quote_ident(ident, if d == DbKind::Mysql { '`' } else { '"' })
}

fn lit(d: DbKind, s: &str) -> String {
    string_literal(d, s)
}

/// The table (or another object of its schema) qualified the way each dialect needs it.
fn qualify(d: DbKind, ctx: &TableRef, name: &str) -> String {
    match d {
        DbKind::Postgres => format!(
            "{}.{}",
            q(d, ctx.schema.as_deref().unwrap_or("public")),
            q(d, name)
        ),
        DbKind::Mysql => format!("{}.{}", q(d, &ctx.database), q(d, name)),
        _ => {
            if ctx.database.is_empty() || ctx.database == "main" {
                q(d, name)
            } else {
                format!("{}.{}", q(d, &ctx.database), q(d, name))
            }
        }
    }
}

fn same_name(d: DbKind, a: &str, b: &str) -> bool {
    if d == DbKind::Postgres {
        a == b
    } else {
        a.eq_ignore_ascii_case(b)
    }
}

fn opt_eq(a: &Option<String>, b: &Option<String>) -> bool {
    let n = |s: &Option<String>| {
        s.as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    };
    n(a) == n(b)
}

fn blank(s: &Option<String>) -> Option<&str> {
    s.as_deref().map(str::trim).filter(|s| !s.is_empty())
}

// ---------------------------------------------------------------------------------------
// Column definitions
// ---------------------------------------------------------------------------------------

fn is_number(s: &str) -> bool {
    let s = s.trim();
    let s = s.strip_prefix(['-', '+']).unwrap_or(s);
    !s.is_empty()
        && s.parse::<f64>().is_ok()
        && s.chars()
            .all(|c| c.is_ascii_digit() || matches!(c, '.' | 'e' | 'E' | '-' | '+'))
}

/// `(expr)` already, with the parentheses matching each other.
fn parenthesized(e: &str) -> bool {
    let e = e.trim();
    if !(e.starts_with('(') && e.ends_with(')')) {
        return false;
    }
    let mut depth = 0i32;
    let mut quote: Option<char> = None;
    for (i, c) in e.char_indices() {
        match quote {
            Some(qc) if c == qc => quote = None,
            Some(_) => {}
            None => match c {
                '\'' | '"' | '`' => quote = Some(c),
                '(' => depth += 1,
                ')' => {
                    depth -= 1;
                    if depth == 0 && i != e.len() - 1 {
                        return false;
                    }
                }
                _ => {}
            },
        }
    }
    depth == 0
}

/// MySQL / SQLite defaults that need no parentheses.
fn bare_default(d: DbKind, e: &str) -> bool {
    let u = e.trim().to_ascii_uppercase();
    if u == "NULL"
        || u == "TRUE"
        || u == "FALSE"
        || is_number(&u)
        || (u.starts_with('\'') && u.ends_with('\''))
    {
        return true;
    }
    let head = u.split('(').next().unwrap_or("").trim();
    match d {
        DbKind::Mysql => {
            matches!(
                head,
                "CURRENT_TIMESTAMP" | "NOW" | "LOCALTIME" | "LOCALTIMESTAMP"
            ) && (u == head
                || u[head.len()..]
                    .trim()
                    .trim_start_matches('(')
                    .trim_end_matches(')')
                    .chars()
                    .all(|c| c.is_ascii_digit()))
                || u.starts_with("B'")
                || u.starts_with("X'")
                || u.starts_with("0X")
        }
        // Every form SQLite takes after DEFAULT without parentheses: a signed or hex number, a
        // blob, a name (taken as a string) or a "quoted" one, so a default read back from the
        // table is written as it was.
        _ => {
            let unsigned = u.strip_prefix(['-', '+']).unwrap_or(&u);
            matches!(
                u.as_str(),
                "CURRENT_TIMESTAMP" | "CURRENT_DATE" | "CURRENT_TIME"
            ) || u.starts_with("X'")
                || unsigned
                    .strip_prefix("0X")
                    .is_some_and(|h| !h.is_empty() && h.chars().all(|c| c.is_ascii_hexdigit()))
                || (u.len() >= 2 && u.starts_with('"') && u.ends_with('"'))
                || (u.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
                    && u.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'))
        }
    }
}

/// MySQL types whose default can only be an expression in parentheses: `DEFAULT ('abc')`,
/// never `DEFAULT 'abc'`.
fn mysql_expression_default_only(c: &Column) -> bool {
    matches!(
        types::canonical(DbKind::Mysql, &c.data_type).as_str(),
        "tinytext"
            | "text"
            | "mediumtext"
            | "longtext"
            | "tinyblob"
            | "blob"
            | "mediumblob"
            | "longblob"
            | "json"
            | "geometry"
            | "point"
            | "linestring"
            | "polygon"
            | "multipoint"
            | "multilinestring"
            | "multipolygon"
            | "geometrycollection"
            | "geomcollection"
    )
}

/// The text after `DEFAULT`.
pub fn default_sql(d: DbKind, c: &Column, dv: &DefaultValue) -> String {
    if d == DbKind::Mysql && mysql_expression_default_only(c) {
        let e = match dv {
            DefaultValue::Value(v) => lit(d, v),
            DefaultValue::Expression(e) => e.trim().to_owned(),
        };
        return if parenthesized(&e) {
            e
        } else {
            format!("({e})")
        };
    }
    match dv {
        DefaultValue::Value(v) => {
            let cat = types::category(d, &c.data_type);
            if matches!(cat, "integer" | "decimal" | "float") && is_number(v) && !c.array {
                v.trim().to_owned()
            } else if cat == "bool" && bool_literal(d, v) {
                v.trim().to_ascii_lowercase()
            } else {
                lit(d, v)
            }
        }
        DefaultValue::Expression(e) => {
            let e = e.trim();
            match d {
                DbKind::Postgres => e.to_owned(),
                _ if bare_default(d, e) || parenthesized(e) => e.to_owned(),
                _ => format!("({e})"),
            }
        }
    }
}

/// A boolean default the database takes as is: `true`/`false` everywhere, `0`/`1` outside
/// PostgreSQL (where a boolean column rejects an integer). Keeps a rebuilt SQLite table's
/// `DEFAULT 0` from turning into `DEFAULT '0'`.
fn bool_literal(d: DbKind, v: &str) -> bool {
    let v = v.trim().to_ascii_lowercase();
    matches!(v.as_str(), "true" | "false")
        || (d != DbKind::Postgres && matches!(v.as_str(), "0" | "1"))
}

fn serial_type(c: &Column) -> &'static str {
    match types::canonical(DbKind::Postgres, &c.data_type).as_str() {
        "bigint" => "bigserial",
        "smallint" => "smallserial",
        _ => "serial",
    }
}

/// One column as written in CREATE TABLE / ADD COLUMN / MODIFY COLUMN. `inline_pk`: SQLite's
/// key on its column, after the type (`PRIMARY KEY`, `PRIMARY KEY AUTOINCREMENT`).
pub fn column_def(d: DbKind, c: &Column, inline_pk: Option<&str>) -> String {
    let mut s = format!("{} ", q(d, &c.name));
    if d == DbKind::Postgres && c.auto == Some(AutoKind::Serial) && !c.array {
        s.push_str(serial_type(c));
    } else {
        s.push_str(&types::render(d, c));
    }
    match d {
        DbKind::Mysql => {
            if types::takes_charset(d, &c.data_type) {
                if let Some(cs) = blank(&c.charset) {
                    s.push_str(&format!(" CHARACTER SET {cs}"));
                }
                if let Some(co) = blank(&c.collation) {
                    s.push_str(&format!(" COLLATE {co}"));
                }
            }
            let srid = c.srid.filter(|_| types::is_spatial(&c.data_type));
            if let Some(g) = &c.generated {
                s.push_str(&format!(
                    " GENERATED ALWAYS AS ({}) {}",
                    g.expression.trim(),
                    if g.stored { "STORED" } else { "VIRTUAL" }
                ));
                s.push_str(if c.nullable { " NULL" } else { " NOT NULL" });
                if let Some(n) = srid {
                    s.push_str(&format!(" SRID {n}"));
                }
            } else {
                s.push_str(if c.nullable { " NULL" } else { " NOT NULL" });
                if let Some(n) = srid {
                    s.push_str(&format!(" SRID {n}"));
                }
                if let Some(dv) = &c.default {
                    s.push_str(&format!(" DEFAULT {}", default_sql(d, c, dv)));
                }
                if let Some(u) = blank(&c.on_update) {
                    s.push_str(&format!(" ON UPDATE {u}"));
                }
                if c.auto == Some(AutoKind::Increment) {
                    s.push_str(" AUTO_INCREMENT");
                }
            }
            if c.invisible {
                s.push_str(" INVISIBLE");
            }
            if let Some(f) =
                blank(&c.column_format).filter(|f| f.chars().all(|x| x.is_ascii_alphabetic()))
            {
                s.push_str(&format!(" COLUMN_FORMAT {}", f.to_ascii_uppercase()));
            }
            if let Some(f) =
                blank(&c.storage).filter(|f| f.chars().all(|x| x.is_ascii_alphabetic()))
            {
                s.push_str(&format!(" STORAGE {}", f.to_ascii_uppercase()));
            }
            if let Some(cm) = blank(&c.comment) {
                s.push_str(&format!(" COMMENT {}", lit(d, cm)));
            }
        }
        DbKind::Postgres => {
            if let Some(co) = blank(&c.collation) {
                s.push_str(&format!(" COLLATE {}", collation_ident(co)));
            }
            if let Some(g) = &c.generated {
                s.push_str(&format!(
                    " GENERATED ALWAYS AS ({}) STORED",
                    g.expression.trim()
                ));
            } else {
                match c.auto {
                    Some(AutoKind::IdentityAlways) => s.push_str(" GENERATED ALWAYS AS IDENTITY"),
                    Some(AutoKind::IdentityByDefault) => {
                        s.push_str(" GENERATED BY DEFAULT AS IDENTITY")
                    }
                    Some(AutoKind::Serial) => {}
                    _ => {
                        if let Some(dv) = &c.default {
                            s.push_str(&format!(" DEFAULT {}", default_sql(d, c, dv)));
                        }
                    }
                }
            }
            if !c.nullable {
                s.push_str(" NOT NULL");
            }
        }
        _ => {
            if let Some(pk) = inline_pk {
                s.push(' ');
                s.push_str(pk);
            }
            if !c.nullable {
                s.push_str(" NOT NULL");
            }
            if let Some(g) = &c.generated {
                if let Some(co) = blank(&c.collation) {
                    s.push_str(&format!(" COLLATE {co}"));
                }
                s.push_str(&format!(
                    " GENERATED ALWAYS AS ({}) {}",
                    g.expression.trim(),
                    if g.stored { "STORED" } else { "VIRTUAL" }
                ));
            } else {
                if let Some(dv) = &c.default {
                    s.push_str(&format!(" DEFAULT {}", default_sql(d, c, dv)));
                }
                if let Some(co) = blank(&c.collation) {
                    s.push_str(&format!(" COLLATE {co}"));
                }
            }
        }
    }
    s
}

/// PostgreSQL collation: `"C"`, `"de_DE"`, `pg_catalog."default"` as read; plain names quoted.
fn collation_ident(c: &str) -> String {
    if c.contains('"') || c.contains('.') {
        c.to_owned()
    } else {
        q(DbKind::Postgres, c)
    }
}

/// SQLite: the single INTEGER primary key column with AUTOINCREMENT, if any.
fn sqlite_autoinc(t: &TableDesign) -> Option<&Column> {
    let pk = t.pk_columns();
    if pk.len() != 1 {
        return None;
    }
    t.column(&pk[0])
        .filter(|c| c.auto == Some(AutoKind::Increment))
}

fn col_list(d: DbKind, t: &TableDesign, ids: &[String]) -> String {
    ids.iter()
        .map(|id| q(d, t.column_name(id)))
        .collect::<Vec<_>>()
        .join(", ")
}

fn fk_target(d: DbKind, ctx: &TableRef, fk: &ForeignKey) -> String {
    match d {
        DbKind::Postgres => {
            let schema = blank(&fk.ref_schema)
                .or(ctx.schema.as_deref())
                .unwrap_or("public");
            format!("{}.{}", q(d, schema), q(d, &fk.ref_table))
        }
        DbKind::Mysql => format!(
            "{}.{}",
            q(d, blank(&fk.ref_schema).unwrap_or(&ctx.database)),
            q(d, &fk.ref_table)
        ),
        _ => q(d, &fk.ref_table),
    }
}

fn constraint_prefix(d: DbKind, name: &str) -> String {
    if name.trim().is_empty() {
        String::new()
    } else {
        format!("CONSTRAINT {} ", q(d, name))
    }
}

fn fk_clause(d: DbKind, ctx: &TableRef, t: &TableDesign, fk: &ForeignKey) -> String {
    let refs: Vec<String> = fk.ref_columns.iter().map(|c| q(d, c)).collect();
    let mut s = format!(
        "{}FOREIGN KEY ({}) REFERENCES {} ({})",
        constraint_prefix(d, &fk.name),
        col_list(d, t, &fk.columns),
        fk_target(d, ctx, fk),
        refs.join(", ")
    );
    if fk.on_update != FkAction::NoAction {
        s.push_str(&format!(" ON UPDATE {}", fk.on_update.sql()));
    }
    if fk.on_delete != FkAction::NoAction {
        s.push_str(&format!(" ON DELETE {}", fk.on_delete.sql()));
    }
    s
}

fn index_parts(d: DbKind, t: &TableDesign, ix: &Index) -> String {
    ix.parts
        .iter()
        .map(|p| {
            let mut s = match (&p.column, &p.expression) {
                (Some(id), _) => q(d, t.column_name(id)),
                (None, Some(e)) if d == DbKind::Mysql => format!("({})", e.trim()),
                (None, Some(e)) if parenthesized(e) || is_plain_call(e) => e.trim().to_owned(),
                (None, Some(e)) => format!("({})", e.trim()),
                (None, None) => String::new(),
            };
            if let (Some(n), DbKind::Mysql, Some(_)) = (p.prefix, d, &p.column) {
                s.push_str(&format!("({n})"));
            }
            if let Some(co) = blank(&p.collation) {
                if d == DbKind::Postgres {
                    s.push_str(&format!(" COLLATE {}", collation_ident(co)));
                } else if d == DbKind::Sqlite {
                    s.push_str(&format!(" COLLATE {co}"));
                }
            }
            if let (Some(op), DbKind::Postgres) = (blank(&p.opclass), d) {
                s.push_str(&format!(" {op}"));
            }
            if p.descending {
                s.push_str(" DESC");
            }
            s
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// `lower(email)`: a function call PostgreSQL accepts without extra parentheses.
fn is_plain_call(e: &str) -> bool {
    let e = e.trim();
    match e.find('(') {
        Some(i) => {
            e[..i]
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.')
                && i > 0
                && parenthesized(&e[i..])
        }
        None => false,
    }
}

/// `CREATE [UNIQUE] INDEX …` (PostgreSQL, SQLite).
fn create_index(
    d: DbKind,
    ctx: &TableRef,
    t: &TableDesign,
    table_name: &str,
    ix: &Index,
) -> String {
    let mut s = String::from("CREATE ");
    if ix.unique {
        s.push_str("UNIQUE ");
    }
    s.push_str("INDEX ");
    if d == DbKind::Postgres && ix.concurrently {
        s.push_str("CONCURRENTLY ");
    }
    match d {
        DbKind::Sqlite => {
            // `CREATE INDEX "schema"."idx" ON "t"`: the table is never qualified.
            if ctx.database.is_empty() || ctx.database == "main" {
                s.push_str(&q(d, &ix.name));
            } else {
                s.push_str(&format!("{}.{}", q(d, &ctx.database), q(d, &ix.name)));
            }
            s.push_str(&format!(" ON {}", q(d, table_name)));
        }
        _ => {
            s.push_str(&q(d, &ix.name));
            s.push_str(&format!(" ON {}", qualify(d, ctx, table_name)));
            if let Some(m) = blank(&ix.method).filter(|m| !m.eq_ignore_ascii_case("btree")) {
                s.push_str(&format!(" USING {}", m.to_ascii_lowercase()));
            }
        }
    }
    s.push_str(&format!(" ({})", index_parts(d, t, ix)));
    if d == DbKind::Postgres && !ix.include.is_empty() {
        s.push_str(&format!(" INCLUDE ({})", col_list(d, t, &ix.include)));
    }
    if d != DbKind::Mysql {
        if let Some(w) = blank(&ix.where_clause) {
            s.push_str(&format!(" WHERE {w}"));
        }
    }
    s
}

/// MySQL index definition inside CREATE / ALTER TABLE: `UNIQUE KEY \`name\` (…) COMMENT '…'`.
fn mysql_index_def(t: &TableDesign, ix: &Index) -> String {
    let d = DbKind::Mysql;
    let kind = match ix.kind {
        IndexKind::Fulltext => "FULLTEXT INDEX",
        IndexKind::Spatial => "SPATIAL INDEX",
        IndexKind::Normal if ix.unique => "UNIQUE INDEX",
        IndexKind::Normal => "INDEX",
    };
    let mut s = format!("{kind} {} ({})", q(d, &ix.name), index_parts(d, t, ix));
    if let Some(m) =
        blank(&ix.method).filter(|m| ix.kind == IndexKind::Normal && m.eq_ignore_ascii_case("hash"))
    {
        s.push_str(&format!(" USING {}", m.to_ascii_uppercase()));
    }
    if let Some(cm) = blank(&ix.comment) {
        s.push_str(&format!(" COMMENT {}", lit(d, cm)));
    }
    s
}

/// The table's statements as if new: CREATE TABLE plus what does not fit in it (PostgreSQL
/// comments, indexes). `name` overrides the table's own name (SQLite rebuild).
pub fn create_statements(
    d: DbKind,
    ctx: &TableRef,
    t: &TableDesign,
    name: Option<&str>,
) -> Vec<DdlStatement> {
    let table_name = name.unwrap_or(&t.name);
    let mut lines: Vec<String> = Vec::new();
    // SQLite: the key on its column when AUTOINCREMENT needs it there or the table had it so.
    let autoinc = d == DbKind::Sqlite && sqlite_autoinc(t).is_some();
    let inline_pk = t
        .primary_key
        .as_ref()
        .filter(|p| d == DbKind::Sqlite && p.columns.len() == 1 && (p.inline || autoinc))
        .map(|p| {
            let name = p.name.as_deref().unwrap_or("");
            (
                p.columns[0].as_str(),
                format!(
                    "{}PRIMARY KEY{}",
                    constraint_prefix(d, name),
                    if autoinc { " AUTOINCREMENT" } else { "" }
                ),
            )
        });
    for c in &t.columns {
        lines.push(column_def(
            d,
            c,
            inline_pk
                .as_ref()
                .filter(|(id, _)| *id == c.id)
                .map(|(_, s)| s.as_str()),
        ));
    }
    if let Some(pk) = &t.primary_key {
        if !pk.columns.is_empty() && inline_pk.is_none() {
            // MySQL's key is always PRIMARY.
            let name = pk
                .name
                .as_deref()
                .filter(|n| d != DbKind::Mysql && !n.is_empty())
                .unwrap_or("");
            lines.push(format!(
                "{}PRIMARY KEY ({})",
                constraint_prefix(d, name),
                col_list(d, t, &pk.columns)
            ));
        }
    }
    for u in &t.uniques {
        lines.push(format!(
            "{}UNIQUE ({})",
            constraint_prefix(d, &u.name),
            col_list(d, t, &u.columns)
        ));
    }
    if d == DbKind::Mysql {
        for ix in &t.indexes {
            lines.push(mysql_index_def(t, ix));
        }
    }
    for ck in &t.checks {
        lines.push(format!(
            "{}CHECK ({})",
            constraint_prefix(d, &ck.name),
            ck.expression.trim()
        ));
    }
    for fk in &t.foreign_keys {
        lines.push(fk_clause(d, ctx, t, fk));
    }
    let mut sql = format!(
        "CREATE TABLE {} (\n  {}\n)",
        qualify(d, ctx, table_name),
        lines.join(",\n  ")
    );
    match d {
        DbKind::Mysql => {
            let o = &t.options;
            if let Some(e) = blank(&o.engine) {
                sql.push_str(&format!(" ENGINE={e}"));
            }
            if let Some(cs) = blank(&o.charset) {
                sql.push_str(&format!(" DEFAULT CHARSET={cs}"));
            }
            if let Some(co) = blank(&o.collation) {
                sql.push_str(&format!(" COLLATE={co}"));
            }
            if let Some(ai) = blank(&o.auto_increment) {
                sql.push_str(&format!(" AUTO_INCREMENT={ai}"));
            }
            if let Some(cm) = blank(&t.comment) {
                sql.push_str(&format!(" COMMENT={}", lit(d, cm)));
            }
        }
        DbKind::Sqlite => {
            let mut opts = Vec::new();
            if t.options.without_rowid {
                opts.push("WITHOUT ROWID");
            }
            if t.options.strict {
                opts.push("STRICT");
            }
            if !opts.is_empty() {
                sql.push_str(&format!(" {}", opts.join(", ")));
            }
        }
        _ => {}
    }
    let mut out = vec![DdlStatement::ddl(sql)];
    if d == DbKind::Postgres {
        if let Some(cm) = blank(&t.comment) {
            out.push(DdlStatement::ddl(format!(
                "COMMENT ON TABLE {} IS {}",
                qualify(d, ctx, table_name),
                lit(d, cm)
            )));
        }
        for c in &t.columns {
            if let Some(cm) = blank(&c.comment) {
                out.push(DdlStatement::ddl(format!(
                    "COMMENT ON COLUMN {}.{} IS {}",
                    qualify(d, ctx, table_name),
                    q(d, &c.name),
                    lit(d, cm)
                )));
            }
        }
    }
    if d != DbKind::Mysql {
        for ix in &t.indexes {
            let mut ix = ix.clone();
            // A new table is empty: no reason to build its indexes concurrently.
            ix.concurrently = false;
            out.push(DdlStatement::ddl(create_index(d, ctx, t, table_name, &ix)));
        }
    }
    out
}

// ---------------------------------------------------------------------------------------
// Comparing items
// ---------------------------------------------------------------------------------------

fn columns_same(d: DbKind, a: &Column, b: &Column) -> bool {
    types::render(d, a) == types::render(d, b)
        && a.nullable == b.nullable
        && a.default == b.default
        && a.auto == b.auto
        && a.generated == b.generated
        && opt_eq(&a.on_update, &b.on_update)
        && (!types::takes_charset(d, &b.data_type)
            || (opt_eq(&a.charset, &b.charset) && opt_eq(&a.collation, &b.collation)))
        && (d == DbKind::Mysql || opt_eq(&a.collation, &b.collation))
        && opt_eq(&a.comment, &b.comment)
        && (d != DbKind::Mysql || mysql_attributes_same(a, b))
}

/// ZEROFILL, INVISIBLE, SRID, COLUMN_FORMAT, STORAGE: kept as the table has them.
fn mysql_attributes_same(a: &Column, b: &Column) -> bool {
    let up = |s: &Option<String>| {
        blank(s)
            .map(str::to_ascii_uppercase)
            .filter(|s| s != "DEFAULT")
    };
    a.zerofill == b.zerofill
        && a.invisible == b.invisible
        && a.srid.filter(|_| types::is_spatial(&a.data_type))
            == b.srid.filter(|_| types::is_spatial(&b.data_type))
        && up(&a.column_format) == up(&b.column_format)
        && up(&a.storage) == up(&b.storage)
}

pub(crate) fn type_changed(d: DbKind, a: &Column, b: &Column) -> bool {
    types::render(d, a) != types::render(d, b)
}

fn index_same(a: &Index, b: &Index) -> bool {
    let method = |m: &Option<String>| {
        blank(m)
            .map(str::to_ascii_lowercase)
            .filter(|m| m != "btree")
    };
    a.parts == b.parts
        && a.unique == b.unique
        && a.kind == b.kind
        && method(&a.method) == method(&b.method)
        && opt_eq(&a.where_clause, &b.where_clause)
        && a.include == b.include
        && opt_eq(&a.comment, &b.comment)
}

fn fk_same(a: &ForeignKey, b: &ForeignKey) -> bool {
    a.columns == b.columns
        && opt_eq(&a.ref_schema, &b.ref_schema)
        && a.ref_table == b.ref_table
        && a.ref_columns == b.ref_columns
        && a.on_update == b.on_update
        && a.on_delete == b.on_delete
}

fn pk_same(a: &Option<PrimaryKey>, b: &Option<PrimaryKey>) -> bool {
    a.as_ref().map(|p| p.columns.as_slice()).unwrap_or(&[])
        == b.as_ref().map(|p| p.columns.as_slice()).unwrap_or(&[])
}

/// Why changing `old`'s type to `new`'s may lose data; `None` when it cannot.
pub fn lossy_change(d: DbKind, old: &Column, new: &Column) -> Option<String> {
    if !type_changed(d, old, new) && old.values == new.values {
        return None;
    }
    let (oc, nc) = (
        types::category(d, &old.data_type),
        types::category(d, &new.data_type),
    );
    let from = types::render(d, old);
    let to = types::render(d, new);
    if d == DbKind::Postgres && old.array != new.array {
        return Some(tr!(DESIGN_CONVERTING_BETWEEN_ARRAY_NON_ARRAY, from, to));
    }
    if d == DbKind::Mysql && oc == "enum" && nc == "enum" {
        let removed: Vec<&String> = old
            .values
            .iter()
            .filter(|v| !new.values.contains(v))
            .collect();
        return (!removed.is_empty()).then(|| {
            tr!(
                DESIGN_REMOVED_VALUES_REMOVED_ROWS_USING,
                removed = join_quoted(&removed)
            )
        });
    }
    let len = |c: &Column| {
        c.length
            .as_deref()
            .and_then(|l| l.trim().parse::<u64>().ok())
    };
    if oc == "string" && nc == "string" {
        if types::length_limited(d, &new.data_type) {
            let shorter = match (types::length_limited(d, &old.data_type), len(old), len(new)) {
                (false, _, Some(_)) => true,
                (true, Some(o), Some(n)) => n < o,
                (true, None, Some(_)) => true,
                _ => false,
            };
            if shorter {
                return Some(tr!(DESIGN_SHORTER_LENGTH_VALUES_TOO_LONG, from, to));
            }
        }
        return None;
    }
    if oc == "string" && nc != "string" {
        return Some(tr!(
            DESIGN_TEXT_BECOMES_NC_VALUES_CANT,
            from,
            to,
            nc = category_word(nc)
        ));
    }
    if oc == "integer" && nc == "integer" {
        let (o, n) = (
            types::int_range(d, &old.data_type, old.unsigned),
            types::int_range(d, &new.data_type, new.unsigned),
        );
        return match (o, n) {
            (Some((omin, omax)), Some((nmin, nmax))) if nmin > omin || nmax < omax => {
                Some(tr!(DESIGN_SMALLER_RANGE_VALUES_OUT_RANGE, from, to))
            }
            _ => None,
        };
    }
    if oc == "decimal" && nc == "decimal" {
        let scale = |c: &Column| {
            c.scale
                .as_deref()
                .and_then(|l| l.trim().parse::<u64>().ok())
                .unwrap_or(0)
        };
        let (op, np) = (len(old), len(new));
        let smaller_int = match (op, np) {
            (_, None) => false,
            (None, Some(_)) => true,
            (Some(o), Some(n)) => n.saturating_sub(scale(new)) < o.saturating_sub(scale(old)),
        };
        if smaller_int
            || (np.is_some() && scale(new) < scale(old))
            || (op.is_none() && np.is_some())
        {
            return Some(tr!(DESIGN_FEWER_DIGITS_DECIMAL_PLACES_VALUES, from, to));
        }
        return None;
    }
    if matches!(oc, "decimal" | "float") && nc == "integer" {
        return Some(tr!(DESIGN_DECIMALS_WILL_ROUNDED, from, to));
    }
    if oc == "float" && nc == "decimal" {
        return Some(tr!(DESIGN_MAY_EXCEED_PRECISION, from, to));
    }
    if oc == "datetime" && nc == "datetime" {
        let o = types::canonical(d, &old.data_type);
        let n = types::canonical(d, &new.data_type);
        if n == "date" && o != "date" {
            return Some(tr!(DESIGN_TIME_PART_WILL_LOST, from, to));
        }
        if matches!(n.as_str(), "time" | "timetz") && !matches!(o.as_str(), "time" | "timetz") {
            return Some(tr!(DESIGN_DATE_PART_WILL_LOST, from, to));
        }
        if len(new).is_some_and(|n| len(old).is_none_or(|o| n < o)) {
            return Some(tr!(DESIGN_FEWER_FRACTIONAL_SECONDS, from, to));
        }
        return None;
    }
    if oc == nc && oc != "other" {
        return None;
    }
    if nc == "string" && !types::length_limited(d, &new.data_type) {
        return None;
    }
    if nc == "string" {
        return Some(tr!(DESIGN_MAY_EXCEED_LENGTH_ONCE_CONVERTED, from, to));
    }
    Some(tr!(DESIGN_DIFFERENT_TYPE_VALUES_CANT_CONVERT, from, to))
}

fn category_word(c: &str) -> &'static str {
    match c {
        "integer" => trs!(DESIGN_INTEGER),
        "decimal" | "float" => trs!(DESIGN_NUMBER),
        "datetime" => trs!(DESIGN_DATE_TIME),
        "bool" => trs!(DESIGN_BOOLEAN),
        "binary" => trs!(DESIGN_BINARY),
        "json" => "JSON",
        _ => trs!(DESIGN_ANOTHER_TYPE),
    }
}

fn join_quoted(v: &[&String]) -> String {
    v.iter()
        .map(|s| format!("“{s}”"))
        .collect::<Vec<_>>()
        .join(trs!(DESIGN_LIST_SEP))
}

// ---------------------------------------------------------------------------------------
// Validation
// ---------------------------------------------------------------------------------------

fn validate(
    d: DbKind,
    original: Option<&TableDesign>,
    t: &TableDesign,
    ctx: &PlanContext,
) -> Vec<String> {
    let mut errors = Vec::new();
    if t.name.trim().is_empty() {
        errors.push(trs!(DESIGN_TABLE_NAME_CANT_EMPTY).into());
    }
    if t.columns.is_empty() {
        errors.push(trs!(DESIGN_ADD_LEAST_ONE_COLUMN).into());
    }
    let mut seen: Vec<&str> = Vec::new();
    for (i, c) in t.columns.iter().enumerate() {
        let label = if c.name.trim().is_empty() {
            tr!(DESIGN_COLUMN_NUMBER, number = i + 1)
        } else {
            tr!(DESIGN_COLUMN_LABEL, name = c.name)
        };
        if c.name.trim().is_empty() {
            errors.push(tr!(DESIGN_COLUMN_NUMBER_HAS_NO_NAME, number = i + 1));
        } else if seen.iter().any(|s| same_name(d, s, &c.name)) {
            errors.push(tr!(DESIGN_DUPLICATE_COLUMN_NAME_NAME, name = c.name));
        }
        seen.push(&c.name);
        if c.data_type.trim().is_empty() && !(d == DbKind::Sqlite && original.is_some()) {
            errors.push(tr!(DESIGN_LABEL_HAS_NO_TYPE, label));
        }
        let ct = types::canonical(d, &c.data_type);
        if d == DbKind::Mysql {
            if matches!(ct.as_str(), "varchar" | "varbinary") && blank(&c.length).is_none() {
                errors.push(tr!(DESIGN_LABEL_CT_NEEDS_LENGTH, label, ct));
            }
            if matches!(ct.as_str(), "enum" | "set") && c.values.is_empty() {
                errors.push(tr!(
                    DESIGN_LABEL_CT_NEEDS_LEAST_ONE,
                    label,
                    ct = ct.to_ascii_uppercase()
                ));
            }
        }
        if let Some(l) = blank(&c.length) {
            if !l.chars().all(|ch| ch.is_ascii_digit() || ch == ' ')
                && !(d == DbKind::Postgres && l.eq_ignore_ascii_case("max"))
            {
                errors.push(tr!(DESIGN_LABEL_LENGTH_L_ISNT_NUMBER, label, l));
            }
        }
        if let Some(g) = &c.generated {
            if g.expression.trim().is_empty() {
                errors.push(tr!(DESIGN_LABEL_GENERATED_COLUMN_NEEDS_EXPRESSION, label));
            }
        }
        if let Some(DefaultValue::Expression(e)) = &c.default {
            if e.trim().is_empty() {
                errors.push(tr!(DESIGN_LABEL_DEFAULT_EXPRESSION_EMPTY, label));
            }
        }
        match (d, c.auto) {
            (
                DbKind::Postgres,
                Some(AutoKind::Serial | AutoKind::IdentityAlways | AutoKind::IdentityByDefault),
            ) if types::int_range(d, &c.data_type, false).is_none() => {
                errors.push(tr!(DESIGN_LABEL_AUTO_INCREMENT_WORKS_ONLY, label));
            }
            (DbKind::Sqlite, Some(AutoKind::Increment)) => {
                let pk = t.pk_columns();
                if !(pk.len() == 1
                    && pk[0] == c.id
                    && c.data_type.trim().eq_ignore_ascii_case("INTEGER"))
                {
                    errors.push(tr!(DESIGN_LABEL_SQLITE_AUTOINCREMENT_WORKS_ONLY, label));
                }
            }
            _ => {}
        }
    }
    if t.columns
        .iter()
        .filter(|c| c.auto == Some(AutoKind::Increment))
        .count()
        > 1
    {
        errors.push(trs!(DESIGN_ONLY_ONE_AUTO_INCREMENT_COLUMN).into());
    }
    let has_col = |id: &String| t.column(id).is_some();
    if let Some(pk) = &t.primary_key {
        if pk.columns.iter().any(|c| !has_col(c)) {
            errors.push(trs!(DESIGN_PRIMARY_KEY_INCLUDES_DELETED_COLUMN).into());
        }
    }
    // Index names and constraint names are checked apart: MySQL names a foreign key's
    // index after the constraint.
    let mut index_names: Vec<String> = Vec::new();
    let mut constraint_names: Vec<String> = Vec::new();
    let mut name_once = |index: bool, name: &str, errors: &mut Vec<String>| {
        if name.trim().is_empty() {
            return;
        }
        let (names, kind) = if index {
            (&mut index_names, trs!(DESIGN_KIND_INDEX))
        } else {
            (&mut constraint_names, trs!(DESIGN_KIND_CONSTRAINT))
        };
        if names.iter().any(|n| n.eq_ignore_ascii_case(name)) {
            errors.push(tr!(DESIGN_DUPLICATE_KIND_NAME_NAME, kind, name));
        }
        names.push(name.to_owned());
    };
    for ix in &t.indexes {
        if ix.name.trim().is_empty() {
            errors.push(trs!(DESIGN_INDEX_HAS_NO_NAME).into());
        }
        name_once(true, &ix.name, &mut errors);
        if ix.parts.is_empty() {
            errors.push(tr!(DESIGN_INDEX_NAME_HAS_NO_COLUMNS, name = ix.name));
        }
        for p in &ix.parts {
            match (&p.column, &p.expression) {
                (Some(c), _) if !has_col(c) => errors.push(tr!(
                    DESIGN_INDEX_NAME_INCLUDES_DELETED_COLUMN,
                    name = ix.name
                )),
                (None, None) => {
                    errors.push(tr!(DESIGN_INDEX_NAME_HAS_EMPTY_COLUMN, name = ix.name))
                }
                (None, Some(e)) if e.trim().is_empty() => {
                    errors.push(tr!(DESIGN_INDEX_NAME_HAS_EMPTY_EXPRESSION, name = ix.name))
                }
                _ => {}
            }
        }
        if ix.include.iter().any(|c| !has_col(c)) {
            errors.push(tr!(DESIGN_INCLUDE_INDEX_NAME_HAS_DELETED, name = ix.name));
        }
    }
    for u in &t.uniques {
        if d != DbKind::Sqlite {
            name_once(false, &u.name, &mut errors);
        }
        if u.columns.is_empty() {
            errors.push(tr!(DESIGN_UNIQUE_CONSTRAINT_NAME_HAS_NO, name = u.name));
        }
        if u.columns.iter().any(|c| !has_col(c)) {
            errors.push(tr!(
                DESIGN_UNIQUE_CONSTRAINT_NAME_INCLUDES_DELETED,
                name = u.name
            ));
        }
    }
    for ck in &t.checks {
        if d != DbKind::Sqlite {
            name_once(false, &ck.name, &mut errors);
        }
        if ck.expression.trim().is_empty() {
            errors.push(tr!(
                DESIGN_CHECK_CONSTRAINT_HAS_NO_CONDITION,
                constraint = if ck.name.is_empty() {
                    trs!(DESIGN_UNNAMED)
                } else {
                    &ck.name
                }
            ));
        }
    }
    for fk in &t.foreign_keys {
        if d != DbKind::Sqlite {
            name_once(false, &fk.name, &mut errors);
        }
        let label = if fk.name.is_empty() {
            trs!(DESIGN_FOREIGN_KEY).to_owned()
        } else {
            tr!(DESIGN_FOREIGN_KEY_NAME, name = fk.name)
        };
        if fk.columns.is_empty() {
            errors.push(tr!(DESIGN_LABEL_HAS_NO_COLUMNS_TABLE, label));
        }
        if fk.columns.iter().any(|c| !has_col(c)) {
            errors.push(tr!(DESIGN_LABEL_INCLUDES_DELETED_COLUMN, label));
        }
        if fk.ref_table.trim().is_empty() {
            errors.push(tr!(DESIGN_LABEL_HAS_NO_REFERENCED_TABLE, label));
        }
        if fk.ref_columns.len() != fk.columns.len()
            || fk.ref_columns.iter().any(|c| c.trim().is_empty())
        {
            errors.push(tr!(DESIGN_LABEL_COLUMNS_TABLE_REFERENCED_COLUMNS, label));
        }
    }
    if let (DbKind::Postgres, Some(o)) = (d, original) {
        let kept: Vec<&String> = t
            .columns
            .iter()
            .filter(|c| o.column(&c.id).is_some())
            .map(|c| &c.id)
            .collect();
        let before: Vec<&String> = o
            .columns
            .iter()
            .filter(|c| t.column(&c.id).is_some())
            .map(|c| &c.id)
            .collect();
        if kept != before {
            errors.push(trs!(DESIGN_POSTGRESQL_CANT_REORDER_EXISTING_COLUMNS).into());
        }
    }
    let _ = ctx;
    errors
}

// ---------------------------------------------------------------------------------------
// Renames in a safe order
// ---------------------------------------------------------------------------------------

/// Orders `renames` (from, to) so none collides with a name still in use: chains go from the
/// end, cycles (`a ↔ b`) go through a temporary name.
pub fn rename_order(
    d: DbKind,
    current: &[String],
    renames: &[(String, String)],
) -> Vec<(String, String)> {
    let mut names: Vec<String> = current.to_vec();
    let mut pending: Vec<(String, String)> =
        renames.iter().filter(|(a, b)| a != b).cloned().collect();
    let mut out = Vec::new();
    let mut tmp = 0;
    while !pending.is_empty() {
        let free = pending.iter().position(|(from, to)| {
            !names
                .iter()
                .any(|n| same_name(d, n, to) && !same_name(d, n, from))
        });
        match free {
            Some(i) => {
                let (from, to) = pending.remove(i);
                if let Some(n) = names.iter_mut().find(|n| **n == from) {
                    *n = to.clone();
                }
                out.push((from, to));
            }
            None => {
                // A cycle: park one under a temporary name.
                let (from, to) = pending.remove(0);
                tmp += 1;
                let parked = format!("__dbclient_tmp_{tmp}");
                if let Some(n) = names.iter_mut().find(|n| **n == from) {
                    *n = parked.clone();
                }
                out.push((from, parked.clone()));
                pending.push((parked, to));
            }
        }
    }
    out
}

// ---------------------------------------------------------------------------------------
// Column order (MySQL)
// ---------------------------------------------------------------------------------------

/// Columns that keep their place: the longest run of original columns already in the new
/// order. The others move (`AFTER` their new predecessor), which is the fewest moves.
fn staying(original: &TableDesign, edited: &TableDesign) -> HashSet<String> {
    let pos: Vec<(usize, &String)> = edited
        .columns
        .iter()
        .filter_map(|c| {
            original
                .columns
                .iter()
                .position(|o| o.id == c.id)
                .map(|p| (p, &c.id))
        })
        .collect();
    // Longest increasing subsequence of original positions (n is small).
    let n = pos.len();
    let mut len = vec![1usize; n];
    let mut prev = vec![usize::MAX; n];
    for i in 0..n {
        for j in 0..i {
            if pos[j].0 < pos[i].0 && len[j] + 1 > len[i] {
                len[i] = len[j] + 1;
                prev[i] = j;
            }
        }
    }
    let mut out = HashSet::new();
    if let Some(mut i) = (0..n).max_by_key(|&i| (len[i], std::cmp::Reverse(i))) {
        loop {
            out.insert(pos[i].1.clone());
            if prev[i] == usize::MAX {
                break;
            }
            i = prev[i];
        }
    }
    out
}

// ---------------------------------------------------------------------------------------
// The plan
// ---------------------------------------------------------------------------------------

pub(crate) fn major_minor_patch(version: &str) -> (u32, u32, u32) {
    let digits: String = version
        .chars()
        .skip_while(|c| !c.is_ascii_digit())
        .collect();
    let mut it = digits
        .split(|c: char| !c.is_ascii_digit())
        .filter(|s| !s.is_empty())
        .map(|s| s.parse().unwrap_or(0));
    (
        it.next().unwrap_or(0),
        it.next().unwrap_or(0),
        it.next().unwrap_or(0),
    )
}

/// MySQL 8.0.29+ (not MariaDB): INSTANT ADD / DROP COLUMN anywhere.
fn mysql_instant(version: &str) -> bool {
    !version.to_ascii_lowercase().contains("maria") && major_minor_patch(version) >= (8, 0, 29)
}

fn pg_major(version: &str) -> u32 {
    major_minor_patch(version).0
}

struct Builder<'a> {
    d: DbKind,
    ctx: &'a PlanContext,
    out: Vec<DdlStatement>,
    after: Vec<DdlStatement>,
    changes: Vec<ChangeItem>,
    /// The table as named at this point of the plan (after a rename).
    table: String,
}

impl Builder<'_> {
    fn t(&self) -> String {
        qualify(self.d, &self.ctx.table, &self.table)
    }
    fn change(&mut self, text: impl Into<String>, danger: bool) {
        self.changes.push(ChangeItem {
            text: text.into(),
            danger,
        });
    }
    fn push(&mut self, s: DdlStatement) {
        self.out.push(s);
    }
    /// `ALTER TABLE t <action>` (MySQL: with an algorithm hint where it applies).
    fn alter(&mut self, action: &str, algorithm: Option<&str>) -> DdlStatement {
        let base = format!("ALTER TABLE {} {action}", self.t());
        if self.d == DbKind::Mysql {
            if let Some(alg) = algorithm.filter(|_| mysql_instant(&self.ctx.server_version)) {
                return DdlStatement {
                    sql: format!("{base}, ALGORITHM={alg}"),
                    note: Some(alg.to_owned()),
                    fallback: Some(base),
                    heavy: alg != "INSTANT",
                    ..DdlStatement::ddl("")
                };
            }
            return DdlStatement {
                heavy: true,
                ..DdlStatement::ddl(base)
            };
        }
        DdlStatement::ddl(base)
    }
}

/// Statements and notes for creating `edited` (no `original`) or turning `original` into it.
pub fn plan(
    d: DbKind,
    ctx: &PlanContext,
    original: Option<&TableDesign>,
    edited: &TableDesign,
) -> DesignPlan {
    let mut errors = validate(d, original, edited, ctx);
    let mut needs_using = Vec::new();
    let mut notes: Vec<(NoteKind, String)> = Vec::new();
    let Some(orig) = original else {
        let mut statements = create_statements(d, &ctx.table, edited, None);
        let changes = vec![ChangeItem {
            text: tr!(
                DESIGN_NEW_TABLE_NAME_COLUMNS_COUNT,
                name = edited.name,
                columns_count = edited.columns.len()
            ),
            danger: false,
        }];
        let mode = if d == DbKind::Mysql {
            ExecMode::Stepwise
        } else {
            if statements.len() > 1 {
                statements.insert(0, DdlStatement::role("BEGIN", Role::Begin));
                statements.push(DdlStatement::role("COMMIT", Role::Commit));
            }
            ExecMode::Transaction
        };
        if d == DbKind::Mysql {
            notes.push((
                NoteKind::NoRollback,
                trs!(DESIGN_MYSQL_DDL_COMMITS_IMPLICITLY_SO).into(),
            ));
        }
        return DesignPlan {
            statements,
            changes,
            note_kinds: notes.iter().map(|n| n.0).collect(),
            notes: notes.into_iter().map(|n| n.1).collect(),
            errors,
            needs_using,
            mode,
            create: true,
            dangerous: false,
        };
    };

    let mut b = Builder {
        d,
        ctx,
        out: Vec::new(),
        after: Vec::new(),
        changes: Vec::new(),
        table: orig.name.clone(),
    };
    let mut mode = if d == DbKind::Mysql {
        ExecMode::Stepwise
    } else {
        ExecMode::Transaction
    };

    if d == DbKind::Sqlite && needs_rebuild(orig, edited) {
        mode = ExecMode::Rebuild;
        sqlite_rebuild(&mut b, orig, edited);
        notes.push((
            NoteKind::Rebuild,
            tr!(
                DESIGN_SQLITE_DOESNT_SUPPORT_THESE_CHANGES,
                rows = ctx
                    .rows
                    .map(|r| r.to_string())
                    .unwrap_or_else(|| "?".into())
            ),
        ));
    } else {
        match d {
            DbKind::Mysql => mysql_alter(&mut b, orig, edited),
            DbKind::Postgres => pg_alter(&mut b, orig, edited, &mut needs_using, &mut errors),
            _ => sqlite_alter(&mut b, orig, edited),
        }
    }

    let mut statements = b.out;
    let after = b.after;
    let changes = b.changes;
    let ddl = statements.len() + after.len();
    if ddl > 0 && d != DbKind::Mysql && mode == ExecMode::Transaction {
        statements.insert(0, DdlStatement::role("BEGIN", Role::Begin));
        statements.push(DdlStatement::role("COMMIT", Role::Commit));
    }
    statements.extend(after);
    if d == DbKind::Mysql && ddl > 0 {
        notes.push((
            NoteKind::NoRollback,
            trs!(DESIGN_MYSQL_DDL_COMMITS_IMPLICITLY_CANT).into(),
        ));
        if ctx.rows.is_some_and(|r| r > BIG_TABLE_ROWS) {
            let heavy = statements.iter_mut().filter(|s| s.heavy).fold(0, |n, s| {
                s.note = Some(match &s.note {
                    Some(n) => tr!(DESIGN_N_LARGE_TABLE, n),
                    None => trs!(DESIGN_LARGE_TABLE).into(),
                });
                n + 1
            });
            if heavy > 0 {
                notes.push((
                    NoteKind::Locks,
                    tr!(
                        DESIGN_ABOUT_ROWS_TABLE_HEAVY_CHANGES,
                        rows = ctx.rows.unwrap_or(0),
                        heavy
                    ),
                ));
            }
        }
    }
    if d == DbKind::Postgres && ddl > 0 {
        notes.push((
            NoteKind::Info,
            trs!(DESIGN_ALL_STATEMENTS_RUN_ONE_TRANSACTION).into(),
        ));
        if statements.iter().any(|s| s.role == Role::AfterCommit) {
            notes.push((
                NoteKind::Info,
                trs!(DESIGN_CREATE_INDEX_CONCURRENTLY_CANT_RUN).into(),
            ));
        }
    }
    let dangerous =
        statements.iter().any(|s| s.danger.is_some()) || changes.iter().any(|c| c.danger);
    DesignPlan {
        statements,
        changes,
        note_kinds: notes.iter().map(|n| n.0).collect(),
        notes: notes.into_iter().map(|n| n.1).collect(),
        errors,
        needs_using,
        mode,
        create: false,
        dangerous,
    }
}

// ---------------------------------------------------------------------------------------
// PostgreSQL
// ---------------------------------------------------------------------------------------

fn pg_alter(
    b: &mut Builder,
    orig: &TableDesign,
    t: &TableDesign,
    needs: &mut Vec<UsingNeed>,
    errors: &mut Vec<String>,
) {
    let d = DbKind::Postgres;
    let schema = b
        .ctx
        .table
        .schema
        .clone()
        .unwrap_or_else(|| "public".into());
    let pg17 = pg_major(&b.ctx.server_version) >= 17;
    if t.name != orig.name {
        b.push(
            DdlStatement::ddl(format!("ALTER TABLE {} RENAME TO {}", b.t(), q(d, &t.name)))
                .note(trs!(DESIGN_RENAME)),
        );
        b.change(
            tr!(
                DESIGN_RENAME_TABLE_NAME_NAME2,
                name = orig.name,
                new_name = t.name
            ),
            false,
        );
        b.table = t.name.clone();
    }
    // Drops first: foreign keys, constraints, indexes, the primary key, columns.
    for fk in &orig.foreign_keys {
        match t.foreign_keys.iter().find(|x| x.id == fk.id) {
            Some(n) if fk_same(fk, n) => {}
            other => {
                let sql = b.alter(&format!("DROP CONSTRAINT {}", q(d, &fk.name)), None);
                b.push(sql);
                if other.is_none() {
                    b.change(tr!(DESIGN_DROP_FOREIGN_KEY_NAME, name = fk.name), false);
                }
            }
        }
    }
    for u in &orig.uniques {
        match t.uniques.iter().find(|x| x.id == u.id) {
            Some(n) if n.columns == u.columns => {}
            other => {
                let sql = b.alter(&format!("DROP CONSTRAINT {}", q(d, &u.name)), None);
                b.push(sql);
                if other.is_none() {
                    b.change(
                        tr!(DESIGN_DROP_UNIQUE_CONSTRAINT_NAME, name = u.name),
                        false,
                    );
                }
            }
        }
    }
    for ck in &orig.checks {
        match t.checks.iter().find(|x| x.id == ck.id) {
            Some(n) if n.expression.trim() == ck.expression.trim() => {}
            other => {
                let sql = b.alter(&format!("DROP CONSTRAINT {}", q(d, &ck.name)), None);
                b.push(sql);
                if other.is_none() {
                    b.change(
                        tr!(DESIGN_DROP_CHECK_CONSTRAINT_NAME, name = ck.name),
                        false,
                    );
                }
            }
        }
    }
    for ix in &orig.indexes {
        match t.indexes.iter().find(|x| x.id == ix.id) {
            Some(n) if index_same(ix, n) => {}
            other => {
                b.push(DdlStatement::ddl(format!(
                    "DROP INDEX {}.{}",
                    q(d, &schema),
                    q(d, &ix.name)
                )));
                if other.is_none() {
                    b.change(tr!(DESIGN_DROP_INDEX_NAME, name = ix.name), false);
                }
            }
        }
    }
    let pk_changed = !pk_same(&orig.primary_key, &t.primary_key);
    if pk_changed {
        if let Some(pk) = &orig.primary_key {
            let name = pk
                .name
                .clone()
                .unwrap_or_else(|| format!("{}_pkey", orig.name));
            let removed = t.primary_key.as_ref().is_none_or(|p| p.columns.is_empty());
            let sql = b.alter(&format!("DROP CONSTRAINT {}", q(d, &name)), None);
            b.push(sql.danger(if removed {
                trs!(DESIGN_DROP_PRIMARY_KEY)
            } else {
                trs!(DESIGN_DROP_OLD_PRIMARY_KEY_NEW)
            }));
            b.change(
                if removed {
                    trs!(DESIGN_DROP_PRIMARY_KEY).to_owned()
                } else {
                    trs!(DESIGN_CHANGE_PRIMARY_KEY).to_owned()
                },
                removed,
            );
        }
    }
    for c in &orig.columns {
        if t.column(&c.id).is_none() {
            let sql = b.alter(&format!("DROP COLUMN {}", q(d, &c.name)), None);
            b.push(sql.danger(tr!(DESIGN_DROP_COLUMN_NAME_DATA_WILL, name = c.name)));
            b.change(tr!(DESIGN_DROP_COLUMN_NAME, name = c.name), true);
        }
    }
    // Renames: columns, then constraints and indexes.
    let current: Vec<String> = orig
        .columns
        .iter()
        .filter(|c| t.column(&c.id).is_some())
        .map(|c| c.name.clone())
        .collect();
    let renames: Vec<(String, String)> = orig
        .columns
        .iter()
        .filter_map(|c| {
            t.column(&c.id)
                .filter(|n| n.name != c.name)
                .map(|n| (c.name.clone(), n.name.clone()))
        })
        .collect();
    for (from, to) in rename_order(d, &current, &renames) {
        let sql = b.alter(
            &format!("RENAME COLUMN {} TO {}", q(d, &from), q(d, &to)),
            None,
        );
        b.push(sql.note(trs!(DESIGN_RENAME)));
    }
    for (from, to) in &renames {
        b.change(tr!(DESIGN_RENAME_COLUMN, from, to), false);
    }
    // Added columns go to the end.
    for c in &t.columns {
        if orig.column(&c.id).is_none() {
            let sql = b.alter(&format!("ADD COLUMN {}", column_def(d, c, None)), None);
            b.push(sql);
            b.change(tr!(DESIGN_ADD_COLUMN_NAME, name = c.name), false);
            if let Some(cm) = blank(&c.comment) {
                let s = format!(
                    "COMMENT ON COLUMN {}.{} IS {}",
                    b.t(),
                    q(d, &c.name),
                    lit(d, cm)
                );
                b.push(DdlStatement::ddl(s));
            }
            if c.generated.is_some() && t.columns.last().map(|x| &x.id) != Some(&c.id) {
                // nothing: position cannot be chosen in PostgreSQL either way
            }
        }
    }
    // Changed columns.
    for o in &orig.columns {
        let Some(n) = t.column(&o.id) else { continue };
        if columns_same(d, o, n) {
            continue;
        }
        let col = q(d, &n.name);
        // Generated ↔ regular.
        if o.generated.is_some() != n.generated.is_some()
            || (o.generated.is_some() && n.generated != o.generated && !pg17)
        {
            if n.generated.is_none() {
                let sql = b.alter(&format!("ALTER COLUMN {col} DROP EXPRESSION"), None);
                b.push(sql);
                b.change(
                    tr!(DESIGN_COLUMN_NAME_NO_LONGER_GENERATED, name = n.name),
                    false,
                );
            } else {
                let drop = b.alter(&format!("DROP COLUMN {col}"), None);
                b.push(drop.danger(tr!(DESIGN_NAME_POSTGRESQL_CAN_ONLY_DROP, name = n.name)));
                let add = b.alter(&format!("ADD COLUMN {}", column_def(d, n, None)), None);
                b.push(add);
                b.change(
                    tr!(DESIGN_COLUMN_NAME_BECOMES_GENERATED_DROP, name = n.name),
                    true,
                );
                continue;
            }
        } else if let (Some(og), Some(ng)) = (&o.generated, &n.generated) {
            if og.expression.trim() != ng.expression.trim() {
                let sql = b.alter(
                    &format!(
                        "ALTER COLUMN {col} SET EXPRESSION AS ({})",
                        ng.expression.trim()
                    ),
                    None,
                );
                b.push(sql);
                b.change(
                    tr!(
                        DESIGN_COLUMN_NAME_GENERATED_EXPRESSION_CHANGED,
                        name = n.name
                    ),
                    false,
                );
            }
        }
        // Identity / serial off first (a default cannot coexist with identity).
        let auto_changed = o.auto != n.auto;
        if auto_changed {
            match o.auto {
                Some(AutoKind::IdentityAlways | AutoKind::IdentityByDefault)
                    if !matches!(
                        n.auto,
                        Some(AutoKind::IdentityAlways | AutoKind::IdentityByDefault)
                    ) =>
                {
                    let sql = b.alter(&format!("ALTER COLUMN {col} DROP IDENTITY"), None);
                    b.push(sql);
                }
                Some(AutoKind::Serial) => {
                    let sql = b.alter(&format!("ALTER COLUMN {col} DROP DEFAULT"), None);
                    b.push(sql);
                    if let Some(seq) = &o.sequence {
                        b.push(DdlStatement::ddl(format!("DROP SEQUENCE {seq}")));
                    }
                }
                _ => {}
            }
        }
        if type_changed(d, o, n) || !opt_eq(&o.collation, &n.collation) {
            let mut sql = format!("ALTER COLUMN {col} TYPE {}", types::render(d, n));
            if let Some(co) = blank(&n.collation) {
                sql.push_str(&format!(" COLLATE {}", collation_ident(co)));
            }
            let from = types::render(d, o);
            let to = types::render(d, n);
            if b.ctx.needs_using.contains(&n.id)
                || blank(&b.ctx.using.get(&n.id).cloned()).is_some()
            {
                match b
                    .ctx
                    .using
                    .get(&n.id)
                    .map(|s| s.trim())
                    .filter(|s| !s.is_empty())
                {
                    Some(u) => sql.push_str(&format!(" USING {u}")),
                    None => {
                        errors.push(tr!(
                            DESIGN_COLUMN_NAME_HAS_NO_AUTOMATIC,
                            name = n.name,
                            from,
                            to
                        ));
                    }
                }
                if b.ctx.needs_using.contains(&n.id) {
                    needs.push(UsingNeed {
                        column: n.id.clone(),
                        name: n.name.clone(),
                        from: from.clone(),
                        to: to.clone(),
                        suggestion: format!("{col}::{to}"),
                    });
                }
            }
            let mut stmt = b.alter(&sql, None);
            let lossy = lossy_change(d, o, n);
            if let Some(why) = &lossy {
                stmt = stmt.danger(tr!(DESIGN_NAME_WHY, name = n.name, why));
            }
            if b.ctx.rows.is_some_and(|r| r > BIG_TABLE_ROWS) {
                stmt = stmt.note(trs!(DESIGN_CHANGING_TYPE_REWRITES_WHOLE_TABLE));
            }
            b.push(stmt);
            if type_changed(d, o, n) {
                b.change(
                    tr!(DESIGN_COLUMN_NAME, name = n.name, from, to),
                    lossy.is_some(),
                );
            } else {
                b.change(
                    tr!(DESIGN_COLUMN_NAME_COLLATION_CHANGED, name = n.name),
                    false,
                );
            }
        }
        if o.nullable != n.nullable {
            let sql = b.alter(
                &format!(
                    "ALTER COLUMN {col} {} NOT NULL",
                    if n.nullable { "DROP" } else { "SET" }
                ),
                None,
            );
            b.push(sql);
            b.change(
                tr!(
                    DESIGN_COLUMN_NAME_CHANGE,
                    name = n.name,
                    change = if n.nullable {
                        trs!(DESIGN_NULL_ALLOWED)
                    } else {
                        trs!(DESIGN_NOT_NULL)
                    }
                ),
                false,
            );
        }
        let plain = |c: &Column| {
            c.generated.is_none()
                && !matches!(
                    c.auto,
                    Some(AutoKind::Serial | AutoKind::IdentityAlways | AutoKind::IdentityByDefault)
                )
        };
        if plain(n)
            && (o.default != n.default || !plain(o))
            && !(o.default.is_none() && n.default.is_none())
        {
            let sql = match &n.default {
                Some(dv) => b.alter(
                    &format!("ALTER COLUMN {col} SET DEFAULT {}", default_sql(d, n, dv)),
                    None,
                ),
                None => b.alter(&format!("ALTER COLUMN {col} DROP DEFAULT"), None),
            };
            b.push(sql);
            b.change(
                tr!(DESIGN_COLUMN_NAME_DEFAULT_CHANGED, name = n.name),
                false,
            );
        }
        if auto_changed {
            let tq = b.t();
            match n.auto {
                Some(AutoKind::IdentityAlways | AutoKind::IdentityByDefault) => {
                    let kind = if n.auto == Some(AutoKind::IdentityAlways) {
                        "ALWAYS"
                    } else {
                        "BY DEFAULT"
                    };
                    if matches!(
                        o.auto,
                        Some(AutoKind::IdentityAlways | AutoKind::IdentityByDefault)
                    ) {
                        let sql =
                            b.alter(&format!("ALTER COLUMN {col} SET GENERATED {kind}"), None);
                        b.push(sql);
                    } else {
                        if o.default.is_some() && o.auto != Some(AutoKind::Serial) {
                            let sql = b.alter(&format!("ALTER COLUMN {col} DROP DEFAULT"), None);
                            b.push(sql);
                        }
                        let sql = b.alter(
                            &format!("ALTER COLUMN {col} ADD GENERATED {kind} AS IDENTITY"),
                            None,
                        );
                        b.push(sql);
                        b.push(DdlStatement::ddl(format!(
                            "SELECT setval(pg_get_serial_sequence({}, {}), COALESCE(max({col}), 0) + 1, false) FROM {tq}",
                            lit(d, &tq),
                            lit(d, &n.name)
                        )).note(trs!(DESIGN_START_SEQUENCE_AFTER_CURRENT_MAXIMUM)));
                    }
                    b.change(
                        tr!(
                            DESIGN_COLUMN_NAME_AUTO_INCREMENT_IDENTITY,
                            name = n.name,
                            kind
                        ),
                        false,
                    );
                }
                Some(AutoKind::Serial) => {
                    let seq = qualify(d, &b.ctx.table, &format!("{}_{}_seq", t.name, n.name));
                    let ty = types::canonical(d, &n.data_type);
                    b.push(DdlStatement::ddl(format!(
                        "CREATE SEQUENCE {seq} AS {ty} OWNED BY {tq}.{col}"
                    )));
                    let sql = b.alter(
                        &format!("ALTER COLUMN {col} SET DEFAULT nextval({})", lit(d, &seq)),
                        None,
                    );
                    b.push(sql);
                    b.push(
                        DdlStatement::ddl(format!(
                            "SELECT setval({}, COALESCE(max({col}), 0) + 1, false) FROM {tq}",
                            lit(d, &seq)
                        ))
                        .note(trs!(DESIGN_START_SEQUENCE_AFTER_CURRENT_MAXIMUM)),
                    );
                    b.change(
                        tr!(DESIGN_COLUMN_NAME_AUTO_INCREMENT_SERIAL, name = n.name),
                        false,
                    );
                }
                _ => b.change(tr!(DESIGN_COLUMN_NAME_NO_LONGER_AUTO, name = n.name), false),
            }
        }
        if !opt_eq(&o.comment, &n.comment) {
            let tq = b.t();
            b.push(DdlStatement::ddl(format!(
                "COMMENT ON COLUMN {tq}.{col} IS {}",
                blank(&n.comment)
                    .map(|c| lit(d, c))
                    .unwrap_or_else(|| "NULL".into())
            )));
            b.change(
                tr!(DESIGN_COLUMN_NAME_COMMENT_CHANGED, name = n.name),
                false,
            );
        }
    }
    // Constraint and index renames.
    for u in &orig.uniques {
        if let Some(n) = t
            .uniques
            .iter()
            .find(|x| x.id == u.id && x.columns == u.columns && x.name != u.name)
        {
            let sql = b.alter(
                &format!("RENAME CONSTRAINT {} TO {}", q(d, &u.name), q(d, &n.name)),
                None,
            );
            b.push(sql.note(trs!(DESIGN_RENAME)));
            b.change(
                tr!(
                    DESIGN_RENAME_UNIQUE_CONSTRAINT_NAME_NAME2,
                    name = u.name,
                    new_name = n.name
                ),
                false,
            );
        }
    }
    for ck in &orig.checks {
        if let Some(n) = t.checks.iter().find(|x| {
            x.id == ck.id && x.expression.trim() == ck.expression.trim() && x.name != ck.name
        }) {
            let sql = b.alter(
                &format!("RENAME CONSTRAINT {} TO {}", q(d, &ck.name), q(d, &n.name)),
                None,
            );
            b.push(sql.note(trs!(DESIGN_RENAME)));
            b.change(
                tr!(
                    DESIGN_RENAME_CHECK_CONSTRAINT_NAME_NAME2,
                    name = ck.name,
                    new_name = n.name
                ),
                false,
            );
        }
    }
    for fk in &orig.foreign_keys {
        if let Some(n) = t
            .foreign_keys
            .iter()
            .find(|x| x.id == fk.id && fk_same(fk, x) && x.name != fk.name)
        {
            let sql = b.alter(
                &format!("RENAME CONSTRAINT {} TO {}", q(d, &fk.name), q(d, &n.name)),
                None,
            );
            b.push(sql.note(trs!(DESIGN_RENAME)));
            b.change(
                tr!(
                    DESIGN_RENAME_FOREIGN_KEY_NAME_NAME2,
                    name = fk.name,
                    new_name = n.name
                ),
                false,
            );
        }
    }
    for ix in &orig.indexes {
        if let Some(n) = t
            .indexes
            .iter()
            .find(|x| x.id == ix.id && index_same(ix, x) && x.name != ix.name)
        {
            b.push(
                DdlStatement::ddl(format!(
                    "ALTER INDEX {}.{} RENAME TO {}",
                    q(d, &schema),
                    q(d, &ix.name),
                    q(d, &n.name)
                ))
                .note(trs!(DESIGN_RENAME)),
            );
            b.change(
                tr!(
                    DESIGN_RENAME_INDEX_NAME_NAME2,
                    name = ix.name,
                    new_name = n.name
                ),
                false,
            );
        }
    }
    if pk_changed {
        if let Some(pk) = t.primary_key.as_ref().filter(|p| !p.columns.is_empty()) {
            let name = blank(&pk.name)
                .map(|n| format!("CONSTRAINT {} ", q(d, n)))
                .unwrap_or_default();
            let sql = b.alter(
                &format!("ADD {name}PRIMARY KEY ({})", col_list(d, t, &pk.columns)),
                None,
            );
            b.push(sql);
            b.change(
                tr!(
                    DESIGN_PRIMARY_KEY_COLUMNS,
                    columns = pk
                        .columns
                        .iter()
                        .map(|c| t.column_name(c))
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
                false,
            );
        }
    } else if let (Some(op), Some(np)) = (&orig.primary_key, &t.primary_key) {
        if let (Some(a), Some(bn)) = (blank(&op.name), blank(&np.name)) {
            if a != bn {
                let sql = b.alter(
                    &format!("RENAME CONSTRAINT {} TO {}", q(d, a), q(d, bn)),
                    None,
                );
                b.push(sql.note(trs!(DESIGN_RENAME)));
            }
        }
    }
    for u in &t.uniques {
        if orig
            .uniques
            .iter()
            .find(|x| x.id == u.id)
            .is_none_or(|o| o.columns != u.columns)
        {
            let sql = b.alter(
                &format!(
                    "ADD {}UNIQUE ({})",
                    constraint_prefix(d, &u.name),
                    col_list(d, t, &u.columns)
                ),
                None,
            );
            b.push(sql);
            b.change(tr!(DESIGN_UNIQUE_CONSTRAINT_NAME, name = u.name), false);
        }
    }
    for ck in &t.checks {
        if orig
            .checks
            .iter()
            .find(|x| x.id == ck.id)
            .is_none_or(|o| o.expression.trim() != ck.expression.trim())
        {
            let sql = b.alter(
                &format!(
                    "ADD {}CHECK ({})",
                    constraint_prefix(d, &ck.name),
                    ck.expression.trim()
                ),
                None,
            );
            b.push(sql);
            b.change(tr!(DESIGN_CHECK_CONSTRAINT_NAME, name = ck.name), false);
        }
    }
    for ix in &t.indexes {
        if orig
            .indexes
            .iter()
            .find(|x| x.id == ix.id)
            .is_none_or(|o| !index_same(o, ix))
        {
            let tname = b.table.clone();
            let sql = create_index(d, &b.ctx.table, t, &tname, ix);
            if ix.concurrently {
                let stmt = DdlStatement::role(sql, Role::AfterCommit)
                    .note(trs!(DESIGN_OUTSIDE_TRANSACTION));
                b.after.push(stmt);
            } else {
                b.push(DdlStatement::ddl(sql));
            }
            b.change(tr!(DESIGN_INDEX_NAME, name = ix.name), false);
        }
    }
    for fk in &t.foreign_keys {
        if orig
            .foreign_keys
            .iter()
            .find(|x| x.id == fk.id)
            .is_none_or(|o| !fk_same(o, fk))
        {
            let sql = b.alter(&format!("ADD {}", fk_clause(d, &b.ctx.table, t, fk)), None);
            b.push(sql);
            b.change(
                tr!(
                    DESIGN_FOREIGN_KEY_NAME_REF_TABLE,
                    name = fk.name,
                    ref_table = fk.ref_table
                ),
                false,
            );
        }
    }
    if !opt_eq(&orig.comment, &t.comment) {
        let tq = b.t();
        b.push(DdlStatement::ddl(format!(
            "COMMENT ON TABLE {tq} IS {}",
            blank(&t.comment)
                .map(|c| lit(d, c))
                .unwrap_or_else(|| "NULL".into())
        )));
        b.change(trs!(DESIGN_TABLE_COMMENT_CHANGED), false);
    }
}

// ---------------------------------------------------------------------------------------
// MySQL
// ---------------------------------------------------------------------------------------

/// Only members added at the end of an ENUM / SET (MySQL can do that INSTANT).
fn enum_appended(o: &Column, n: &Column) -> bool {
    n.values.len() > o.values.len() && n.values.starts_with(&o.values) && {
        let mut a = o.clone();
        a.values = n.values.clone();
        columns_same(DbKind::Mysql, &a, n)
    }
}

fn mysql_alter(b: &mut Builder, orig: &TableDesign, t: &TableDesign) {
    let d = DbKind::Mysql;
    if !same_name(d, &t.name, &orig.name) || t.name != orig.name {
        b.push(
            DdlStatement::ddl(format!(
                "RENAME TABLE {} TO {}",
                b.t(),
                qualify(d, &b.ctx.table, &t.name)
            ))
            .note(trs!(DESIGN_RENAME)),
        );
        b.change(
            tr!(
                DESIGN_RENAME_TABLE_NAME_NAME2,
                name = orig.name,
                new_name = t.name
            ),
            false,
        );
        b.table = t.name.clone();
    }
    let dropped_cols: HashSet<&String> = orig
        .columns
        .iter()
        .filter(|c| t.column(&c.id).is_none())
        .map(|c| &c.id)
        .collect();
    for fk in &orig.foreign_keys {
        match t.foreign_keys.iter().find(|x| x.id == fk.id) {
            Some(n) if fk_same(fk, n) && n.name == fk.name => {}
            other => {
                let sql = b.alter(
                    &format!("DROP FOREIGN KEY {}", q(d, &fk.name)),
                    Some("INPLACE"),
                );
                b.push(sql);
                if other.is_none() {
                    b.change(tr!(DESIGN_DROP_FOREIGN_KEY_NAME, name = fk.name), false);
                }
            }
        }
    }
    for ck in &orig.checks {
        match t.checks.iter().find(|x| x.id == ck.id) {
            Some(n) if n.expression.trim() == ck.expression.trim() && n.name == ck.name => {}
            other => {
                let sql = b.alter(&format!("DROP CHECK {}", q(d, &ck.name)), None);
                b.push(sql);
                if other.is_none() {
                    b.change(
                        tr!(DESIGN_DROP_CHECK_CONSTRAINT_NAME, name = ck.name),
                        false,
                    );
                }
            }
        }
    }
    // Indexes: removed ones (and changed ones that lose a dropped column) go now; changed
    // ones are replaced in one statement later (DROP + ADD), so a foreign key that needs
    // the index never sees it missing.
    let mut replace_later: Vec<&Index> = Vec::new();
    for ix in &orig.indexes {
        match t.indexes.iter().find(|x| x.id == ix.id) {
            Some(n) if index_same(ix, n) => {}
            Some(n)
                if !ix
                    .parts
                    .iter()
                    .any(|p| p.column.as_ref().is_some_and(|c| dropped_cols.contains(c))) =>
            {
                let _ = n;
                replace_later.push(ix);
            }
            other => {
                let sql = b.alter(&format!("DROP INDEX {}", q(d, &ix.name)), Some("INPLACE"));
                b.push(sql);
                if other.is_none() {
                    b.change(tr!(DESIGN_DROP_INDEX_NAME, name = ix.name), false);
                }
            }
        }
    }
    for c in &orig.columns {
        if t.column(&c.id).is_none() {
            let sql = b.alter(&format!("DROP COLUMN {}", q(d, &c.name)), Some("INSTANT"));
            b.push(sql.danger(tr!(DESIGN_DROP_COLUMN_NAME_DATA_WILL, name = c.name)));
            b.change(tr!(DESIGN_DROP_COLUMN_NAME, name = c.name), true);
        }
    }
    let current: Vec<String> = orig
        .columns
        .iter()
        .filter(|c| t.column(&c.id).is_some())
        .map(|c| c.name.clone())
        .collect();
    let renames: Vec<(String, String)> = orig
        .columns
        .iter()
        .filter_map(|c| {
            t.column(&c.id)
                .filter(|n| n.name != c.name)
                .map(|n| (c.name.clone(), n.name.clone()))
        })
        .collect();
    for (from, to) in rename_order(d, &current, &renames) {
        let sql = b.alter(
            &format!("RENAME COLUMN {} TO {}", q(d, &from), q(d, &to)),
            Some("INSTANT"),
        );
        b.push(sql);
    }
    for (from, to) in &renames {
        b.change(tr!(DESIGN_RENAME_COLUMN, from, to), false);
    }
    let pk_changed = !pk_same(&orig.primary_key, &t.primary_key);
    // Columns whose AUTO_INCREMENT changes go into the primary key statement when the key
    // changes too: MySQL wants the auto column to be a key at every step.
    let fold_auto = |o: &Column, n: &Column| pk_changed && o.auto != n.auto;
    let stay = staying(orig, t);
    let mut folded: Vec<String> = Vec::new();
    for (i, n) in t.columns.iter().enumerate() {
        let position = if i == 0 {
            " FIRST".to_owned()
        } else {
            format!(" AFTER {}", q(d, &t.columns[i - 1].name))
        };
        match orig.column(&n.id) {
            None => {
                let instant = n.auto.is_none() && n.generated.as_ref().is_none_or(|g| !g.stored);
                let last = i == t.columns.len() - 1;
                let sql = b.alter(
                    &format!(
                        "ADD COLUMN {}{}",
                        column_def(d, n, None),
                        if last { String::new() } else { position }
                    ),
                    instant.then_some("INSTANT"),
                );
                b.push(sql);
                b.change(tr!(DESIGN_ADD_COLUMN_NAME, name = n.name), false);
            }
            Some(o) => {
                let moved = !stay.contains(&n.id);
                let same = columns_same(d, o, n);
                if same && !moved {
                    continue;
                }
                if fold_auto(o, n) && !moved {
                    folded.push(column_def(d, n, None));
                    b.change(
                        tr!(
                            DESIGN_COLUMN_NAME_CHANGE,
                            name = n.name,
                            change = if n.auto.is_some() {
                                trs!(DESIGN_AUTO_INCREMENT)
                            } else {
                                trs!(DESIGN_NO_LONGER_AUTO_INCREMENT)
                            }
                        ),
                        false,
                    );
                    continue;
                }
                let only_default = !moved && {
                    let mut x = o.clone();
                    x.default = n.default.clone();
                    x.name = n.name.clone();
                    columns_same(d, &x, n) && n.generated.is_none()
                };
                // MySQL refuses ALTER COLUMN … SET DEFAULT on TEXT / BLOB / JSON (dropping is
                // fine): those go through MODIFY COLUMN.
                let alter_default =
                    only_default && !(mysql_expression_default_only(n) && n.default.is_some());
                let mut stmt = if alter_default {
                    match &n.default {
                        Some(dv) => b.alter(
                            &format!(
                                "ALTER COLUMN {} SET DEFAULT {}",
                                q(d, &n.name),
                                default_sql(d, n, dv)
                            ),
                            Some("INSTANT"),
                        ),
                        None => b.alter(
                            &format!("ALTER COLUMN {} DROP DEFAULT", q(d, &n.name)),
                            Some("INSTANT"),
                        ),
                    }
                } else {
                    let instant = !moved
                        && (only_default || enum_appended(o, n) || {
                            let mut x = o.clone();
                            x.comment = n.comment.clone();
                            x.name = n.name.clone();
                            columns_same(d, &x, n)
                        });
                    let inplace = !type_changed(d, o, n) && o.values == n.values;
                    b.alter(
                        &format!(
                            "MODIFY COLUMN {}{}",
                            column_def(d, n, None),
                            if moved { position } else { String::new() }
                        ),
                        if instant {
                            Some("INSTANT")
                        } else if inplace {
                            Some("INPLACE")
                        } else {
                            None
                        },
                    )
                };
                if let Some(why) = lossy_change(d, o, n) {
                    stmt = stmt.danger(tr!(DESIGN_NAME_WHY, name = n.name, why));
                    b.change(
                        tr!(
                            DESIGN_COLUMN_NAME_OLD_TYPE_NEW,
                            name = n.name,
                            old_type = types::render(d, o),
                            new_type = types::render(d, n)
                        ),
                        true,
                    );
                } else if type_changed(d, o, n) {
                    b.change(
                        tr!(
                            DESIGN_COLUMN_NAME_OLD_TYPE_NEW,
                            name = n.name,
                            old_type = types::render(d, o),
                            new_type = types::render(d, n)
                        ),
                        false,
                    );
                }
                if moved {
                    b.change(tr!(DESIGN_MOVE_COLUMN_NAME, name = n.name), false);
                }
                if !same && !type_changed(d, o, n) {
                    b.change(tr!(DESIGN_MODIFY_COLUMN_NAME, name = n.name), false);
                }
                b.push(stmt);
            }
        }
    }
    if pk_changed || !folded.is_empty() {
        let mut actions: Vec<String> = folded
            .iter()
            .map(|def| format!("MODIFY COLUMN {def}"))
            .collect();
        // A column losing AUTO_INCREMENT must lose it before the key goes.
        actions.sort_by_key(|a| !a.contains("AUTO_INCREMENT") as u8);
        let removed = t.primary_key.as_ref().is_none_or(|p| p.columns.is_empty());
        if orig
            .primary_key
            .as_ref()
            .is_some_and(|p| !p.columns.is_empty())
        {
            actions.push("DROP PRIMARY KEY".into());
        }
        if let Some(pk) = t.primary_key.as_ref().filter(|p| !p.columns.is_empty()) {
            actions.push(format!("ADD PRIMARY KEY ({})", col_list(d, t, &pk.columns)));
        }
        if !actions.is_empty() {
            let mut stmt = b.alter(
                &actions.join(", "),
                if removed { None } else { Some("INPLACE") },
            );
            if orig.primary_key.is_some() {
                stmt = stmt.danger(if removed {
                    trs!(DESIGN_DROP_PRIMARY_KEY)
                } else {
                    trs!(DESIGN_CHANGE_PRIMARY_KEY_REBUILD_TABLE)
                });
            }
            b.push(stmt);
            if pk_changed {
                b.change(
                    if removed {
                        trs!(DESIGN_DROP_PRIMARY_KEY).to_owned()
                    } else {
                        trs!(DESIGN_CHANGE_PRIMARY_KEY).to_owned()
                    },
                    removed && orig.primary_key.is_some(),
                );
            }
        }
    }
    for ix in replace_later {
        let n = t.indexes.iter().find(|x| x.id == ix.id).expect("index");
        let sql = b.alter(
            &format!(
                "DROP INDEX {}, ADD {}",
                q(d, &ix.name),
                mysql_index_def(t, n)
            ),
            Some("INPLACE"),
        );
        b.push(sql);
        b.change(tr!(DESIGN_MODIFY_INDEX_NAME, name = n.name), false);
    }
    for ix in &t.indexes {
        match orig.indexes.iter().find(|x| x.id == ix.id) {
            None => {
                let sql = b.alter(&format!("ADD {}", mysql_index_def(t, ix)), Some("INPLACE"));
                b.push(sql);
                b.change(tr!(DESIGN_ADD_INDEX_NAME, name = ix.name), false);
            }
            Some(o) if index_same(o, ix) && o.name != ix.name => {
                let sql = b.alter(
                    &format!("RENAME INDEX {} TO {}", q(d, &o.name), q(d, &ix.name)),
                    Some("INPLACE"),
                );
                b.push(sql);
                b.change(
                    tr!(
                        DESIGN_RENAME_INDEX_NAME_NAME2,
                        name = o.name,
                        new_name = ix.name
                    ),
                    false,
                );
            }
            Some(o)
                if !index_same(o, ix)
                    && o.parts
                        .iter()
                        .any(|p| p.column.as_ref().is_some_and(|c| dropped_cols.contains(c))) =>
            {
                let sql = b.alter(&format!("ADD {}", mysql_index_def(t, ix)), Some("INPLACE"));
                b.push(sql);
            }
            _ => {}
        }
    }
    for u in &t.uniques {
        if orig
            .uniques
            .iter()
            .find(|x| x.id == u.id)
            .is_none_or(|o| o.columns != u.columns)
        {
            let sql = b.alter(
                &format!(
                    "ADD {}UNIQUE ({})",
                    constraint_prefix(d, &u.name),
                    col_list(d, t, &u.columns)
                ),
                Some("INPLACE"),
            );
            b.push(sql);
            b.change(tr!(DESIGN_UNIQUE_CONSTRAINT_NAME, name = u.name), false);
        }
    }
    for ck in &t.checks {
        if orig
            .checks
            .iter()
            .find(|x| x.id == ck.id)
            .is_none_or(|o| o.expression.trim() != ck.expression.trim() || o.name != ck.name)
        {
            let sql = b.alter(
                &format!(
                    "ADD {}CHECK ({})",
                    constraint_prefix(d, &ck.name),
                    ck.expression.trim()
                ),
                None,
            );
            b.push(sql);
            b.change(tr!(DESIGN_CHECK_CONSTRAINT_NAME, name = ck.name), false);
        }
    }
    for fk in &t.foreign_keys {
        if orig
            .foreign_keys
            .iter()
            .find(|x| x.id == fk.id)
            .is_none_or(|o| !fk_same(o, fk) || o.name != fk.name)
        {
            let sql = b.alter(&format!("ADD {}", fk_clause(d, &b.ctx.table, t, fk)), None);
            b.push(sql);
            b.change(
                tr!(
                    DESIGN_FOREIGN_KEY_NAME_REF_TABLE,
                    name = fk.name,
                    ref_table = fk.ref_table
                ),
                false,
            );
        }
    }
    let (o, n) = (&orig.options, &t.options);
    if !opt_eq(&orig.comment, &t.comment) {
        let sql = b.alter(
            &format!("COMMENT = {}", lit(d, blank(&t.comment).unwrap_or(""))),
            None,
        );
        b.push(DdlStatement {
            heavy: false,
            ..sql
        });
        b.change(trs!(DESIGN_TABLE_COMMENT_CHANGED), false);
    }
    if !opt_eq(&o.engine, &n.engine) {
        if let Some(e) = blank(&n.engine) {
            let sql = b.alter(&format!("ENGINE = {e}"), None);
            b.push(sql);
            b.change(tr!(DESIGN_ENGINE_CHANGED_E, e), false);
        }
    }
    if !opt_eq(&o.charset, &n.charset) || !opt_eq(&o.collation, &n.collation) {
        let mut parts = Vec::new();
        if let Some(cs) = blank(&n.charset) {
            parts.push(format!("DEFAULT CHARACTER SET {cs}"));
        }
        if let Some(co) = blank(&n.collation) {
            parts.push(format!("COLLATE {co}"));
        }
        if !parts.is_empty() {
            let sql = b.alter(&parts.join(" "), None);
            b.push(
                DdlStatement {
                    heavy: false,
                    ..sql
                }
                .note(trs!(DESIGN_AFFECTS_ONLY_COLUMNS_ADDED_LATER)),
            );
            b.change(trs!(DESIGN_TABLE_DEFAULT_CHARACTER_SET_COLLATION), false);
        }
    }
    if !opt_eq(&o.auto_increment, &n.auto_increment) {
        if let Some(ai) = blank(&n.auto_increment) {
            let sql = b.alter(&format!("AUTO_INCREMENT = {ai}"), None);
            b.push(DdlStatement {
                heavy: false,
                ..sql
            });
            b.change(tr!(DESIGN_AUTO_INCREMENT_STARTS_AI, ai), false);
        }
    }
}

// ---------------------------------------------------------------------------------------
// SQLite
// ---------------------------------------------------------------------------------------

/// Whether ALTER TABLE / CREATE INDEX cannot do it and the table must be rebuilt.
pub fn needs_rebuild(orig: &TableDesign, t: &TableDesign) -> bool {
    if orig.columns.iter().any(|c| t.column(&c.id).is_none()) {
        return true;
    }
    // Existing columns: only renames; same order.
    let kept: Vec<&String> = t
        .columns
        .iter()
        .filter(|c| orig.column(&c.id).is_some())
        .map(|c| &c.id)
        .collect();
    let before: Vec<&String> = orig.columns.iter().map(|c| &c.id).collect();
    if kept != before {
        return true;
    }
    for o in &orig.columns {
        let n = t.column(&o.id).expect("kept");
        let mut x = o.clone();
        x.name = n.name.clone();
        if x != *n {
            return true;
        }
    }
    // New columns: appended, and only what ADD COLUMN allows.
    let first_new = t
        .columns
        .iter()
        .position(|c| orig.column(&c.id).is_none())
        .unwrap_or(t.columns.len());
    for c in &t.columns[first_new..] {
        if orig.column(&c.id).is_some() || !sqlite_addable(t, c) {
            return true;
        }
    }
    !pk_same(&orig.primary_key, &t.primary_key)
        || orig.uniques.len() != t.uniques.len()
        || orig.uniques.iter().any(|u| {
            t.uniques
                .iter()
                .find(|x| x.id == u.id)
                .is_none_or(|x| x.columns != u.columns)
        })
        || orig.checks.len() != t.checks.len()
        || orig.checks.iter().any(|c| {
            t.checks
                .iter()
                .find(|x| x.id == c.id)
                .is_none_or(|x| x.expression.trim() != c.expression.trim() || x.name != c.name)
        })
        || orig.foreign_keys.len() != t.foreign_keys.len()
        || orig.foreign_keys.iter().any(|f| {
            t.foreign_keys
                .iter()
                .find(|x| x.id == f.id)
                .is_none_or(|x| !fk_same(f, x) || x.name != f.name)
        })
        || orig.options != t.options
}

/// What `ALTER TABLE … ADD COLUMN` accepts in SQLite.
fn sqlite_addable(t: &TableDesign, c: &Column) -> bool {
    if t.in_pk(&c.id) || c.auto.is_some() {
        return false;
    }
    if t.uniques.iter().any(|u| u.columns.contains(&c.id)) {
        return false;
    }
    if c.generated.as_ref().is_some_and(|g| g.stored) {
        return false;
    }
    let constant_default = match &c.default {
        None => true,
        Some(DefaultValue::Value(_)) => true,
        Some(DefaultValue::Expression(e)) => {
            let u = e.trim().to_ascii_uppercase();
            !(u.starts_with('(')
                || matches!(
                    u.as_str(),
                    "CURRENT_TIME" | "CURRENT_DATE" | "CURRENT_TIMESTAMP"
                ))
                && bare_default(DbKind::Sqlite, e)
        }
    };
    if !constant_default {
        return false;
    }
    // NOT NULL needs a non-NULL default.
    if !c.nullable && c.generated.is_none() && c.default.is_none() {
        return false;
    }
    // A new foreign key column is a new constraint: rebuild.
    !t.foreign_keys.iter().any(|f| f.columns.contains(&c.id))
}

fn sqlite_alter(b: &mut Builder, orig: &TableDesign, t: &TableDesign) {
    let d = DbKind::Sqlite;
    if t.name != orig.name {
        b.push(
            DdlStatement::ddl(format!("ALTER TABLE {} RENAME TO {}", b.t(), q(d, &t.name)))
                .note(trs!(DESIGN_RENAME)),
        );
        b.change(
            tr!(
                DESIGN_RENAME_TABLE_NAME_NAME2,
                name = orig.name,
                new_name = t.name
            ),
            false,
        );
        b.table = t.name.clone();
    }
    sqlite_column_renames(b, orig, t, &[]);
    for ix in &orig.indexes {
        match t.indexes.iter().find(|x| x.id == ix.id) {
            Some(n) if index_same(ix, n) && n.name == ix.name => {}
            other => {
                b.push(DdlStatement::ddl(format!(
                    "DROP INDEX {}",
                    qualify(d, &b.ctx.table, &ix.name)
                )));
                if other.is_none() {
                    b.change(tr!(DESIGN_DROP_INDEX_NAME, name = ix.name), false);
                }
            }
        }
    }
    for c in &t.columns {
        if orig.column(&c.id).is_none() {
            let sql = format!(
                "ALTER TABLE {} ADD COLUMN {}",
                b.t(),
                column_def(d, c, None)
            );
            b.push(DdlStatement::ddl(sql));
            b.change(tr!(DESIGN_ADD_COLUMN_NAME, name = c.name), false);
        }
    }
    for ix in &t.indexes {
        match orig.indexes.iter().find(|x| x.id == ix.id) {
            Some(o) if index_same(o, ix) && o.name == ix.name => {}
            o => {
                let tname = b.table.clone();
                b.push(DdlStatement::ddl(create_index(
                    d,
                    &b.ctx.table,
                    t,
                    &tname,
                    ix,
                )));
                b.change(
                    match o {
                        Some(o) if index_same(o, ix) => {
                            tr!(
                                DESIGN_RENAME_INDEX_NAME_NAME2_SQLITE,
                                name = o.name,
                                new_name = ix.name
                            )
                        }
                        Some(_) => tr!(DESIGN_MODIFY_INDEX_NAME, name = ix.name),
                        None => tr!(DESIGN_ADD_INDEX_NAME, name = ix.name),
                    },
                    false,
                );
            }
        }
    }
}

/// Native `RENAME COLUMN`s (they also fix triggers, views and indexes that use the column).
/// `parked`: dropped columns whose names a rename reuses, moved out of the way first.
fn sqlite_column_renames(
    b: &mut Builder,
    orig: &TableDesign,
    t: &TableDesign,
    dropped: &[&Column],
) {
    let d = DbKind::Sqlite;
    let mut renames: Vec<(String, String)> = orig
        .columns
        .iter()
        .filter_map(|c| {
            t.column(&c.id)
                .filter(|n| n.name != c.name)
                .map(|n| (c.name.clone(), n.name.clone()))
        })
        .collect();
    let described: Vec<(String, String)> = renames.clone();
    for (i, c) in dropped.iter().enumerate() {
        if renames.iter().any(|(_, to)| same_name(d, to, &c.name)) {
            renames.insert(0, (c.name.clone(), format!("__dbclient_dropped_{}", i + 1)));
        }
    }
    let current: Vec<String> = orig.columns.iter().map(|c| c.name.clone()).collect();
    for (from, to) in rename_order(d, &current, &renames) {
        b.push(
            DdlStatement::ddl(format!(
                "ALTER TABLE {} RENAME COLUMN {} TO {}",
                b.t(),
                q(d, &from),
                q(d, &to)
            ))
            .note(trs!(DESIGN_RENAME)),
        );
    }
    for (from, to) in described {
        b.change(tr!(DESIGN_RENAME_COLUMN, from, to), false);
    }
}

/// Name of the new table during a rebuild.
pub fn rebuild_temp_name(table: &str) -> String {
    format!("_dbclient_new_{table}")
}

fn sqlite_rebuild(b: &mut Builder, orig: &TableDesign, t: &TableDesign) {
    let d = DbKind::Sqlite;
    let ctx = b.ctx;
    if ctx.sqlite_fk_enforced {
        b.push(
            DdlStatement::role("PRAGMA foreign_keys = OFF", Role::FkOff).note(trs!(DESIGN_STEP_1)),
        );
    }
    b.push(DdlStatement::role("BEGIN", Role::Begin).note(trs!(DESIGN_STEP_2)));
    if t.name != orig.name {
        b.push(
            DdlStatement::ddl(format!("ALTER TABLE {} RENAME TO {}", b.t(), q(d, &t.name)))
                .note(trs!(DESIGN_RENAME)),
        );
        b.change(
            tr!(
                DESIGN_RENAME_TABLE_NAME_NAME2,
                name = orig.name,
                new_name = t.name
            ),
            false,
        );
        b.table = t.name.clone();
    }
    let dropped: Vec<&Column> = orig
        .columns
        .iter()
        .filter(|c| t.column(&c.id).is_none())
        .collect();
    sqlite_column_renames(b, orig, t, &dropped);
    let triggers = if ctx.sqlite_triggers.is_empty() {
        trs!(DESIGN_NO_TRIGGERS).to_owned()
    } else {
        ctx.sqlite_triggers.join(trs!(DESIGN_LIST_SEP))
    };
    b.push(DdlStatement {
        table: Some(t.name.clone()),
        ..DdlStatement::role(
            tr!(DESIGN_NOTE_TABLES_TRIGGERS_TRIGGERS_AUTOINCREMENT, triggers = inline(&triggers)),
            Role::SaveState,
        )
        .note(trs!(DESIGN_STEP_3))
    });
    let temp = rebuild_temp_name(&t.name);
    // The CREATE TABLE only: the indexes are created after the rename, on the real name.
    if let Some(c) = create_statements(d, &ctx.table, t, Some(&temp))
        .into_iter()
        .next()
    {
        b.push(c.note(trs!(DESIGN_STEP_4_NEW_TABLE)));
    }
    // Copy the data: every kept column that holds stored values.
    let mut targets = Vec::new();
    let mut sources = Vec::new();
    for n in &t.columns {
        let Some(o) = orig.column(&n.id) else {
            continue;
        };
        if n.generated.is_some() {
            continue;
        }
        let _ = o;
        targets.push(q(d, &n.name));
        sources.push(q(d, &n.name));
    }
    let rowid_alias = t.pk_columns().len() == 1
        && t.column(&t.pk_columns()[0])
            .is_some_and(|c| c.data_type.trim().eq_ignore_ascii_case("INTEGER"));
    if !orig.options.without_rowid && !t.options.without_rowid && !rowid_alias {
        targets.insert(0, "rowid".into());
        sources.insert(0, "rowid".into());
    }
    let mut insert = DdlStatement::ddl(format!(
        "INSERT INTO {} ({}) SELECT {} FROM {}",
        qualify(d, &ctx.table, &temp),
        targets.join(", "),
        sources.join(", "),
        b.t()
    ))
    .note(trs!(DESIGN_STEP_5_COPY_DATA));
    if !dropped.is_empty() {
        let names: Vec<&str> = dropped.iter().map(|c| c.name.as_str()).collect();
        insert = insert.danger(tr!(
            DESIGN_NOT_COPYING_DROPPED_COLUMNS_NAMES,
            names = names.join(trs!(DESIGN_LIST_SEP))
        ));
    }
    b.push(insert);
    b.push(
        DdlStatement::ddl(format!("DROP TABLE {}", b.t())).note(trs!(DESIGN_STEP_6_DROP_OLD_TABLE)),
    );
    b.push(
        DdlStatement::role(
            format!(
                "ALTER TABLE {} RENAME TO {}",
                qualify(d, &ctx.table, &temp),
                q(d, &t.name)
            ),
            Role::RebuildRename,
        )
        .note(trs!(DESIGN_STEP_7_RENAME_NEW_TABLE)),
    );
    for ix in &t.indexes {
        let mut ix = ix.clone();
        ix.concurrently = false;
        b.push(
            DdlStatement::ddl(create_index(d, &ctx.table, t, &t.name, &ix))
                .note(trs!(DESIGN_STEP_8_INDEXES)),
        );
    }
    b.push(DdlStatement {
        table: Some(t.name.clone()),
        ..DdlStatement::role(
            tr!(DESIGN_RE_CREATE_TRIGGERS_TRIGGERS_RESTORE, triggers = inline(&triggers)),
            Role::RestoreState,
        )
        .note(trs!(DESIGN_STEP_8))
    });
    b.push(
        DdlStatement::role(
            trs!(DESIGN_CHECK_VIEWS_REFERENCING_TABLE_STILL),
            Role::CheckViews,
        )
        .note(trs!(DESIGN_STEP_9)),
    );
    b.push(
        DdlStatement::role("PRAGMA foreign_key_check", Role::FkCheck).note(trs!(DESIGN_STEP_10)),
    );
    b.push(DdlStatement::role("COMMIT", Role::Commit).note(trs!(DESIGN_STEP_11)));
    if ctx.sqlite_fk_enforced {
        b.push(
            DdlStatement::role("PRAGMA foreign_keys = ON", Role::FkOn).note(trs!(DESIGN_STEP_12)),
        );
    }

    // What changes, in words.
    for c in &dropped {
        b.change(tr!(DESIGN_DROP_COLUMN_NAME, name = c.name), true);
    }
    for (i, n) in t.columns.iter().enumerate() {
        match orig.column(&n.id) {
            None => b.change(tr!(DESIGN_ADD_COLUMN_NAME, name = n.name), false),
            Some(o) => {
                let mut x = o.clone();
                x.name = n.name.clone();
                if type_changed(d, o, n) {
                    let lossy = lossy_change(d, o, n);
                    b.change(
                        tr!(
                            DESIGN_COLUMN_NAME_OLD_TYPE_NEW,
                            name = n.name,
                            old_type = types::render(d, o),
                            new_type = types::render(d, n)
                        ),
                        lossy.is_some(),
                    );
                } else if x != *n {
                    b.change(tr!(DESIGN_MODIFY_COLUMN_NAME, name = n.name), false);
                }
                let before = orig
                    .columns
                    .iter()
                    .filter(|c| t.column(&c.id).is_some())
                    .position(|c| c.id == n.id);
                let after = t
                    .columns
                    .iter()
                    .filter(|c| orig.column(&c.id).is_some())
                    .position(|c| c.id == n.id);
                if before != after {
                    b.change(tr!(DESIGN_MOVE_COLUMN_NAME, name = n.name), false);
                }
                let _ = i;
            }
        }
    }
    if !pk_same(&orig.primary_key, &t.primary_key) {
        let removed = t.primary_key.as_ref().is_none_or(|p| p.columns.is_empty());
        b.change(
            if removed {
                trs!(DESIGN_DROP_PRIMARY_KEY)
            } else {
                trs!(DESIGN_CHANGE_PRIMARY_KEY)
            },
            removed && orig.primary_key.is_some(),
        );
    }
    let describe = |b: &mut Builder, what: &str, before: usize, after: usize| {
        if before != after {
            b.change(tr!(DESIGN_WHAT_BEFORE_AFTER, what, before, after), false);
        }
    };
    describe(
        b,
        trs!(DESIGN_UNIQUE_CONSTRAINTS),
        orig.uniques.len(),
        t.uniques.len(),
    );
    describe(
        b,
        trs!(DESIGN_CHECK_CONSTRAINTS),
        orig.checks.len(),
        t.checks.len(),
    );
    describe(
        b,
        trs!(DESIGN_FOREIGN_KEYS),
        orig.foreign_keys.len(),
        t.foreign_keys.len(),
    );
    for f in &t.foreign_keys {
        if orig
            .foreign_keys
            .iter()
            .find(|x| x.id == f.id)
            .is_some_and(|x| !fk_same(x, f))
        {
            b.change(tr!(DESIGN_MODIFY_FOREIGN_KEY_NAME, name = f.name), false);
        }
    }
    for c in &t.checks {
        if orig
            .checks
            .iter()
            .find(|x| x.id == c.id)
            .is_some_and(|x| x.expression.trim() != c.expression.trim())
        {
            b.change(
                tr!(DESIGN_MODIFY_CHECK_CONSTRAINT_NAME, name = c.name),
                false,
            );
        }
    }
    for ix in &t.indexes {
        if orig
            .indexes
            .iter()
            .find(|x| x.id == ix.id)
            .is_none_or(|o| !index_same(o, ix))
        {
            b.change(tr!(DESIGN_INDEX_NAME, name = ix.name), false);
        }
    }
    for ix in &orig.indexes {
        if t.indexes.iter().all(|x| x.id != ix.id) {
            b.change(tr!(DESIGN_DROP_INDEX_NAME, name = ix.name), false);
        }
    }
    if orig.options.strict != t.options.strict {
        b.change(
            if t.options.strict {
                trs!(DESIGN_MAKE_STRICT_TABLE)
            } else {
                trs!(DESIGN_NO_LONGER_STRICT_TABLE)
            },
            false,
        );
    }
    if orig.options.without_rowid != t.options.without_rowid {
        b.change(
            if t.options.without_rowid {
                trs!(DESIGN_MAKE_WITHOUT_ROWID)
            } else {
                trs!(DESIGN_NO_LONGER_WITHOUT_ROWID)
            },
            false,
        );
    }
    // The rebuild itself.
    b.change(trs!(DESIGN_REBUILD_WHOLE_TABLE), false);
}

/// The table's DDL as text, from the design (for tables the database cannot print itself).
pub fn script(statements: &[DdlStatement]) -> String {
    statements
        .iter()
        .map(|s| {
            if s.sql.starts_with("--") {
                s.sql.clone()
            } else {
                format!("{};", s.sql)
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn col(id: &str, name: &str, t: &str) -> Column {
        Column {
            id: id.into(),
            name: name.into(),
            data_type: t.into(),
            nullable: true,
            ..Default::default()
        }
    }

    fn ctx(d: DbKind) -> PlanContext {
        let table = match d {
            DbKind::Postgres => TableRef {
                database: "db".into(),
                schema: Some("public".into()),
                name: String::new(),
            },
            DbKind::Mysql => TableRef {
                database: "shop".into(),
                schema: None,
                name: String::new(),
            },
            _ => TableRef {
                database: "main".into(),
                schema: None,
                name: String::new(),
            },
        };
        let server_version = match d {
            DbKind::Postgres => "PostgreSQL 17.2",
            DbKind::Mysql => "MySQL 8.4.3",
            _ => "SQLite 3.46.0",
        };
        PlanContext {
            table,
            server_version: server_version.into(),
            ..Default::default()
        }
    }

    /// `users (id pk, email varchar(100) not null, name text)` with an index on email.
    fn users(d: DbKind) -> TableDesign {
        let int = match d {
            DbKind::Mysql => "int",
            DbKind::Postgres => "integer",
            _ => "INTEGER",
        };
        let text = if d == DbKind::Sqlite { "TEXT" } else { "text" };
        let mut email = col(
            "c2",
            "email",
            if d == DbKind::Sqlite {
                "VARCHAR"
            } else {
                "varchar"
            },
        );
        email.length = Some("100".into());
        email.nullable = false;
        let mut id = col("c1", "id", int);
        id.nullable = false;
        TableDesign {
            name: "users".into(),
            columns: vec![id, email, col("c3", "name", text)],
            primary_key: Some(PrimaryKey {
                name: (d == DbKind::Postgres).then(|| "users_pkey".into()),
                columns: vec!["c1".into()],
                inline: false,
            }),
            indexes: vec![Index {
                id: "i1".into(),
                name: "users_email_idx".into(),
                parts: vec![IndexPart {
                    column: Some("c2".into()),
                    ..Default::default()
                }],
                ..Default::default()
            }],
            ..Default::default()
        }
    }

    fn sqls(p: &DesignPlan) -> Vec<&str> {
        p.statements
            .iter()
            .filter(|s| matches!(s.role, Role::Ddl | Role::AfterCommit | Role::RebuildRename))
            .map(|s| s.sql.as_str())
            .collect()
    }

    const ALL: [DbKind; 3] = [DbKind::Postgres, DbKind::Mysql, DbKind::Sqlite];

    #[test]
    fn unchanged_design_gives_no_statement() {
        for d in ALL {
            let t = users(d);
            let p = plan(d, &ctx(d), Some(&t), &t.clone());
            assert!(p.statements.is_empty(), "{d:?}: {:?}", p.statements);
            assert!(
                p.changes.is_empty() && p.errors.is_empty() && !p.dangerous,
                "{d:?}"
            );
        }
    }

    #[test]
    fn create_table_mysql() {
        let d = DbKind::Mysql;
        let mut t = users(d);
        t.columns[0].auto = Some(AutoKind::Increment);
        t.columns[0].unsigned = true;
        let mut status = col("c4", "status", "enum");
        status.values = vec!["new".into(), "it's".into()];
        status.default = Some(DefaultValue::Value("new".into()));
        status.nullable = false;
        let mut created = col("c5", "created_at", "timestamp");
        created.default = Some(DefaultValue::Expression("CURRENT_TIMESTAMP".into()));
        created.on_update = Some("CURRENT_TIMESTAMP".into());
        let mut note = col("c6", "note", "varchar");
        note.length = Some("20".into());
        note.default = Some(DefaultValue::Value(String::new()));
        note.charset = Some("utf8mb4".into());
        note.collation = Some("utf8mb4_bin".into());
        note.comment = Some("备注".into());
        let mut total = col("c7", "total", "decimal");
        total.length = Some("12".into());
        total.scale = Some("2".into());
        total.generated = Some(Generated {
            expression: "id * 2".into(),
            stored: true,
        });
        let mut uuid = col("c8", "token", "varchar");
        uuid.length = Some("36".into());
        uuid.default = Some(DefaultValue::Expression("uuid()".into()));
        t.columns.extend([status, created, note, total, uuid]);
        t.checks.push(Check {
            id: "k1".into(),
            name: "users_chk".into(),
            expression: "id > 0".into(),
        });
        t.comment = Some("用户".into());
        t.options.engine = Some("InnoDB".into());
        t.options.charset = Some("utf8mb4".into());
        let p = plan(d, &ctx(d), None, &t);
        assert!(p.errors.is_empty(), "{:?}", p.errors);
        assert_eq!(p.mode, ExecMode::Stepwise);
        assert_eq!(
            sqls(&p),
            ["CREATE TABLE `shop`.`users` (\n  \
                `id` int unsigned NOT NULL AUTO_INCREMENT,\n  \
                `email` varchar(100) NOT NULL,\n  \
                `name` text NULL,\n  \
                `status` enum('new','it''s') NOT NULL DEFAULT 'new',\n  \
                `created_at` timestamp NULL DEFAULT CURRENT_TIMESTAMP ON UPDATE CURRENT_TIMESTAMP,\n  \
                `note` varchar(20) CHARACTER SET utf8mb4 COLLATE utf8mb4_bin NULL DEFAULT '' COMMENT '备注',\n  \
                `total` decimal(12,2) GENERATED ALWAYS AS (id * 2) STORED NULL,\n  \
                `token` varchar(36) NULL DEFAULT (uuid()),\n  \
                PRIMARY KEY (`id`),\n  \
                INDEX `users_email_idx` (`email`),\n  \
                CONSTRAINT `users_chk` CHECK (id > 0)\n\
             ) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COMMENT='用户'"]
        );
    }

    #[test]
    fn create_table_postgres() {
        let d = DbKind::Postgres;
        let mut t = users(d);
        t.columns[0].auto = Some(AutoKind::IdentityAlways);
        let mut tags = col("c4", "tags", "text");
        tags.array = true;
        tags.default = Some(DefaultValue::Expression("'{}'::text[]".into()));
        let mut uid = col("c5", "uid", "uuid");
        uid.default = Some(DefaultValue::Expression("gen_random_uuid()".into()));
        uid.comment = Some("it's".into());
        let mut n = col("c6", "n", "bigint");
        n.auto = Some(AutoKind::Serial);
        n.nullable = false;
        let mut flag = col("c7", "flag", "boolean");
        flag.default = Some(DefaultValue::Value("true".into()));
        let mut lower = col("c8", "email_lower", "text");
        lower.generated = Some(Generated {
            expression: "lower(email)".into(),
            stored: true,
        });
        t.columns.extend([tags, uid, n, flag, lower]);
        t.indexes[0].where_clause = Some("email <> ''".into());
        t.indexes[0].include = vec!["c3".into()];
        t.indexes.push(Index {
            id: "i2".into(),
            name: "users_tags_idx".into(),
            method: Some("gin".into()),
            parts: vec![IndexPart {
                column: Some("c4".into()),
                ..Default::default()
            }],
            ..Default::default()
        });
        t.uniques.push(Unique {
            id: "u1".into(),
            name: "users_email_key".into(),
            columns: vec!["c2".into()],
        });
        t.foreign_keys.push(ForeignKey {
            id: "f1".into(),
            name: "users_org_fk".into(),
            columns: vec!["c6".into()],
            ref_table: "orgs".into(),
            ref_columns: vec!["id".into()],
            on_delete: FkAction::Cascade,
            ..Default::default()
        });
        t.comment = Some("用户".into());
        let p = plan(d, &ctx(d), None, &t);
        assert!(p.errors.is_empty(), "{:?}", p.errors);
        assert_eq!(
            sqls(&p),
            [
                "CREATE TABLE \"public\".\"users\" (\n  \
                 \"id\" integer GENERATED ALWAYS AS IDENTITY NOT NULL,\n  \
                 \"email\" varchar(100) NOT NULL,\n  \
                 \"name\" text,\n  \
                 \"tags\" text[] DEFAULT '{}'::text[],\n  \
                 \"uid\" uuid DEFAULT gen_random_uuid(),\n  \
                 \"n\" bigserial NOT NULL,\n  \
                 \"flag\" boolean DEFAULT true,\n  \
                 \"email_lower\" text GENERATED ALWAYS AS (lower(email)) STORED,\n  \
                 CONSTRAINT \"users_pkey\" PRIMARY KEY (\"id\"),\n  \
                 CONSTRAINT \"users_email_key\" UNIQUE (\"email\"),\n  \
                 CONSTRAINT \"users_org_fk\" FOREIGN KEY (\"n\") REFERENCES \"public\".\"orgs\" (\"id\") ON DELETE CASCADE\n)",
                "COMMENT ON TABLE \"public\".\"users\" IS '用户'",
                "COMMENT ON COLUMN \"public\".\"users\".\"uid\" IS 'it''s'",
                "CREATE INDEX \"users_email_idx\" ON \"public\".\"users\" (\"email\") INCLUDE (\"name\") WHERE email <> ''",
                "CREATE INDEX \"users_tags_idx\" ON \"public\".\"users\" USING gin (\"tags\")",
            ]
        );
        assert_eq!(p.statements.first().map(|s| s.role), Some(Role::Begin));
        assert_eq!(p.statements.last().map(|s| s.role), Some(Role::Commit));
    }

    #[test]
    fn create_table_sqlite() {
        let d = DbKind::Sqlite;
        let mut t = users(d);
        t.columns[0].auto = Some(AutoKind::Increment);
        let mut created = col("c4", "created_at", "TEXT");
        created.default = Some(DefaultValue::Expression("CURRENT_TIMESTAMP".into()));
        let mut score = col("c5", "score", "REAL");
        score.default = Some(DefaultValue::Value("0".into()));
        let mut d2 = col("c6", "day", "TEXT");
        d2.default = Some(DefaultValue::Expression("date('now')".into()));
        d2.collation = Some("NOCASE".into());
        t.columns.extend([created, score, d2]);
        t.checks.push(Check {
            id: "k1".into(),
            name: String::new(),
            expression: "score >= 0".into(),
        });
        t.options.strict = true;
        let p = plan(d, &ctx(d), None, &t);
        assert!(p.errors.is_empty(), "{:?}", p.errors);
        assert_eq!(
            sqls(&p),
            [
                "CREATE TABLE \"users\" (\n  \
                 \"id\" INTEGER PRIMARY KEY AUTOINCREMENT NOT NULL,\n  \
                 \"email\" VARCHAR(100) NOT NULL,\n  \
                 \"name\" TEXT,\n  \
                 \"created_at\" TEXT DEFAULT CURRENT_TIMESTAMP,\n  \
                 \"score\" REAL DEFAULT 0,\n  \
                 \"day\" TEXT DEFAULT (date('now')) COLLATE NOCASE,\n  \
                 CHECK (score >= 0)\n) STRICT",
                "CREATE INDEX \"users_email_idx\" ON \"users\" (\"email\")",
            ]
        );
    }

    #[test]
    fn identifiers_are_quoted() {
        let mut t = users(DbKind::Mysql);
        t.name = "we`ird".into();
        t.columns[2].name = "na`me".into();
        let p = plan(DbKind::Mysql, &ctx(DbKind::Mysql), None, &t);
        assert!(sqls(&p)[0].starts_with("CREATE TABLE `shop`.`we``ird`"));
        assert!(sqls(&p)[0].contains("`na``me` text NULL"));
        let mut t = users(DbKind::Postgres);
        t.name = "Order \"x\"".into();
        let p = plan(DbKind::Postgres, &ctx(DbKind::Postgres), None, &t);
        assert!(sqls(&p)[0].starts_with("CREATE TABLE \"public\".\"Order \"\"x\"\"\""));
    }

    #[test]
    fn default_value_and_expression_differ() {
        let d = DbKind::Mysql;
        let mut c = col("c", "c", "varchar");
        c.length = Some("10".into());
        assert_eq!(
            default_sql(d, &c, &DefaultValue::Value(String::new())),
            "''"
        );
        assert_eq!(
            default_sql(d, &c, &DefaultValue::Value("CURRENT_TIMESTAMP".into())),
            "'CURRENT_TIMESTAMP'"
        );
        assert_eq!(
            default_sql(
                d,
                &c,
                &DefaultValue::Expression("CURRENT_TIMESTAMP(3)".into())
            ),
            "CURRENT_TIMESTAMP(3)"
        );
        assert_eq!(
            default_sql(d, &c, &DefaultValue::Expression("concat('a','b')".into())),
            "(concat('a','b'))"
        );
        assert_eq!(
            default_sql(d, &c, &DefaultValue::Value("a\\b".into())),
            "'a\\\\b'"
        );
        let i = col("i", "i", "int");
        assert_eq!(default_sql(d, &i, &DefaultValue::Value("-5".into())), "-5");
        assert_eq!(
            default_sql(d, &i, &DefaultValue::Value("abc".into())),
            "'abc'"
        );
        let p = col("p", "p", "text");
        assert_eq!(
            default_sql(
                DbKind::Postgres,
                &p,
                &DefaultValue::Expression("now()".into())
            ),
            "now()"
        );
        assert_eq!(
            default_sql(DbKind::Postgres, &p, &DefaultValue::Value("now()".into())),
            "'now()'"
        );
        let b = col("b", "b", "BOOLEAN");
        assert_eq!(
            default_sql(DbKind::Sqlite, &b, &DefaultValue::Value("0".into())),
            "0"
        );
        assert_eq!(
            default_sql(DbKind::Sqlite, &b, &DefaultValue::Value("TRUE".into())),
            "true"
        );
        assert_eq!(
            default_sql(DbKind::Sqlite, &b, &DefaultValue::Value("yes".into())),
            "'yes'"
        );
        let pb = col("b", "b", "boolean");
        assert_eq!(
            default_sql(DbKind::Postgres, &pb, &DefaultValue::Value("0".into())),
            "'0'"
        );
        assert_eq!(
            default_sql(DbKind::Postgres, &pb, &DefaultValue::Value("false".into())),
            "false"
        );
        // MySQL TEXT / BLOB / JSON take a default only in parentheses.
        let t = col("t", "t", "text");
        assert_eq!(
            default_sql(d, &t, &DefaultValue::Value("abc".into())),
            "('abc')"
        );
        assert_eq!(
            default_sql(d, &t, &DefaultValue::Expression("'abc'".into())),
            "('abc')"
        );
        assert_eq!(
            default_sql(
                d,
                &col("j", "j", "json"),
                &DefaultValue::Expression("(json_array())".into())
            ),
            "(json_array())"
        );
        // SQLite: what DEFAULT takes bare stays bare.
        let s = col("s", "s", "INTEGER");
        for e in [
            "0x10", "-0x1F", "1e3", "+5", "NULL", "abc", "\"a b\"", "X'00'",
        ] {
            assert_eq!(
                default_sql(DbKind::Sqlite, &s, &DefaultValue::Expression(e.into())),
                e
            );
        }
        assert_eq!(
            default_sql(
                DbKind::Sqlite,
                &s,
                &DefaultValue::Expression("random()".into())
            ),
            "(random())"
        );
    }

    #[test]
    fn sqlite_key_where_the_table_had_it() {
        let d = DbKind::Sqlite;
        let mut t = users(d);
        let ctx = ctx(d);
        let create = |t: &TableDesign| create_statements(d, &ctx.table, t, None)[0].sql.clone();
        assert!(
            create(&t).contains("PRIMARY KEY (\"id\")"),
            "{}",
            create(&t)
        );
        t.primary_key.as_mut().unwrap().inline = true;
        let sql = create(&t);
        assert!(
            sql.contains("\"id\" INTEGER PRIMARY KEY NOT NULL,")
                && !sql.contains("PRIMARY KEY (\""),
            "{sql}"
        );
        t.primary_key.as_mut().unwrap().name = Some("pk_users".into());
        assert!(
            create(&t).contains("\"id\" INTEGER CONSTRAINT \"pk_users\" PRIMARY KEY NOT NULL,"),
            "{}",
            create(&t)
        );
        t.primary_key.as_mut().unwrap().inline = false;
        assert!(
            create(&t).contains("CONSTRAINT \"pk_users\" PRIMARY KEY (\"id\")"),
            "{}",
            create(&t)
        );
    }

    #[test]
    fn rename_is_a_rename() {
        for d in ALL {
            let o = users(d);
            let mut t = o.clone();
            t.columns[2].name = "full_name".into();
            let p = plan(d, &ctx(d), Some(&o), &t);
            let s = sqls(&p);
            assert_eq!(s.len(), 1, "{d:?}: {s:?}");
            assert!(s[0].contains("RENAME COLUMN"), "{d:?}: {s:?}");
            assert!(!s[0].contains("DROP"), "{d:?}");
            assert!(!p.dangerous, "{d:?}");
        }
        let o = users(DbKind::Postgres);
        let mut t = o.clone();
        t.name = "people".into();
        let p = plan(DbKind::Postgres, &ctx(DbKind::Postgres), Some(&o), &t);
        assert_eq!(
            sqls(&p),
            ["ALTER TABLE \"public\".\"users\" RENAME TO \"people\""]
        );
        let p = plan(
            DbKind::Mysql,
            &ctx(DbKind::Mysql),
            Some(&users(DbKind::Mysql)),
            &{
                let mut t = users(DbKind::Mysql);
                t.name = "people".into();
                t
            },
        );
        assert_eq!(sqls(&p), ["RENAME TABLE `shop`.`users` TO `shop`.`people`"]);
    }

    #[test]
    fn swapped_names_go_through_a_temporary_name() {
        let d = DbKind::Postgres;
        let o = users(d);
        let mut t = o.clone();
        t.columns[1].name = "name".into();
        t.columns[2].name = "email".into();
        let p = plan(d, &ctx(d), Some(&o), &t);
        assert_eq!(
            sqls(&p),
            [
                "ALTER TABLE \"public\".\"users\" RENAME COLUMN \"email\" TO \"__dbclient_tmp_1\"",
                "ALTER TABLE \"public\".\"users\" RENAME COLUMN \"name\" TO \"email\"",
                "ALTER TABLE \"public\".\"users\" RENAME COLUMN \"__dbclient_tmp_1\" TO \"name\"",
            ]
        );
        let chain = rename_order(
            d,
            &["a".into(), "b".into()],
            &[("a".into(), "b".into()), ("b".into(), "c".into())],
        );
        assert_eq!(
            chain,
            [
                ("b".to_owned(), "c".to_owned()),
                ("a".to_owned(), "b".to_owned())
            ]
        );
    }

    #[test]
    fn add_and_drop_columns() {
        let d = DbKind::Postgres;
        let o = users(d);
        let mut t = o.clone();
        t.columns.remove(2);
        let mut age = col("new:1", "age", "integer");
        age.default = Some(DefaultValue::Value("0".into()));
        age.nullable = false;
        t.columns.push(age.clone());
        let p = plan(d, &ctx(d), Some(&o), &t);
        assert_eq!(
            sqls(&p),
            [
                "ALTER TABLE \"public\".\"users\" DROP COLUMN \"name\"",
                "ALTER TABLE \"public\".\"users\" ADD COLUMN \"age\" integer DEFAULT 0 NOT NULL",
            ]
        );
        assert!(p.dangerous);
        assert!(p.statements[1].danger.is_some());

        let d = DbKind::Mysql;
        let o = users(d);
        let mut t = o.clone();
        let mut age = age.clone();
        age.data_type = "int".into();
        t.columns.insert(1, age);
        let p = plan(d, &ctx(d), Some(&o), &t);
        assert_eq!(
            sqls(&p),
            ["ALTER TABLE `shop`.`users` ADD COLUMN `age` int NOT NULL DEFAULT 0 AFTER `id`, ALGORITHM=INSTANT"]
        );
        assert_eq!(
            p.statements[0].fallback.as_deref(),
            Some("ALTER TABLE `shop`.`users` ADD COLUMN `age` int NOT NULL DEFAULT 0 AFTER `id`")
        );

        // SQLite: appended column → ALTER; dropped column → rebuild.
        let d = DbKind::Sqlite;
        let o = users(d);
        let mut t = o.clone();
        t.columns.push(col("new:1", "age", "INTEGER"));
        let p = plan(d, &ctx(d), Some(&o), &t);
        assert_eq!(
            sqls(&p),
            ["ALTER TABLE \"users\" ADD COLUMN \"age\" INTEGER"]
        );
        assert_eq!(p.mode, ExecMode::Transaction);
        let mut t = o.clone();
        t.columns.remove(2);
        let p = plan(d, &ctx(d), Some(&o), &t);
        assert_eq!(p.mode, ExecMode::Rebuild);
    }

    #[test]
    fn type_default_and_null_changes_postgres() {
        let d = DbKind::Postgres;
        let o = users(d);
        let mut t = o.clone();
        t.columns[1].length = Some("50".into());
        t.columns[2].nullable = false;
        t.columns[2].default = Some(DefaultValue::Value(String::new()));
        let p = plan(d, &ctx(d), Some(&o), &t);
        assert_eq!(
            sqls(&p),
            [
                "ALTER TABLE \"public\".\"users\" ALTER COLUMN \"email\" TYPE varchar(50)",
                "ALTER TABLE \"public\".\"users\" ALTER COLUMN \"name\" SET NOT NULL",
                "ALTER TABLE \"public\".\"users\" ALTER COLUMN \"name\" SET DEFAULT ''",
            ]
        );
        assert!(
            p.statements
                .iter()
                .find(|s| s.sql.contains("varchar(50)"))
                .unwrap()
                .danger
                .is_some(),
            "shorter: lossy"
        );

        // No default ≠ empty-string default: dropping it is a change too.
        let p2 = plan(d, &ctx(d), Some(&t), &o);
        assert!(sqls(&p2)
            .contains(&"ALTER TABLE \"public\".\"users\" ALTER COLUMN \"name\" DROP DEFAULT"));
        assert!(sqls(&p2)
            .contains(&"ALTER TABLE \"public\".\"users\" ALTER COLUMN \"name\" DROP NOT NULL"));
        assert!(!p2.dangerous, "longer varchar is safe: {:?}", p2.statements);
    }

    #[test]
    fn postgres_type_change_needs_using() {
        let d = DbKind::Postgres;
        let o = users(d);
        let mut t = o.clone();
        t.columns[2].data_type = "integer".into();
        let mut c = ctx(d);
        c.needs_using = vec!["c3".into()];
        let p = plan(d, &c, Some(&o), &t);
        assert_eq!(p.needs_using.len(), 1);
        assert_eq!(p.needs_using[0].suggestion, "\"name\"::integer");
        assert!(!p.errors.is_empty(), "blocked until USING is given");
        c.using
            .insert("c3".into(), "nullif(name, '')::integer".into());
        let p = plan(d, &c, Some(&o), &t);
        assert!(p.errors.is_empty(), "{:?}", p.errors);
        assert_eq!(
            sqls(&p),
            ["ALTER TABLE \"public\".\"users\" ALTER COLUMN \"name\" TYPE integer USING nullif(name, '')::integer"]
        );
        assert!(p.statements[1].danger.is_some(), "text → integer is lossy");
    }

    #[test]
    fn mysql_modify_and_default_only() {
        let d = DbKind::Mysql;
        let o = users(d);
        let mut t = o.clone();
        t.columns[1].default = Some(DefaultValue::Value("x".into()));
        let p = plan(d, &ctx(d), Some(&o), &t);
        assert_eq!(sqls(&p), ["ALTER TABLE `shop`.`users` ALTER COLUMN `email` SET DEFAULT 'x', ALGORITHM=INSTANT"]);
        // `name` is TEXT: its default only in parentheses, and only through MODIFY COLUMN.
        let mut t = o.clone();
        t.columns[2].default = Some(DefaultValue::Value("x".into()));
        let p = plan(d, &ctx(d), Some(&o), &t);
        assert_eq!(sqls(&p), ["ALTER TABLE `shop`.`users` MODIFY COLUMN `name` text NULL DEFAULT ('x'), ALGORITHM=INSTANT"]);
        let p = plan(d, &ctx(d), Some(&t), &o);
        assert_eq!(
            sqls(&p),
            ["ALTER TABLE `shop`.`users` ALTER COLUMN `name` DROP DEFAULT, ALGORITHM=INSTANT"]
        );
        let mut t = o.clone();
        t.columns[1].length = Some("20".into());
        t.columns[1].nullable = true;
        let p = plan(d, &ctx(d), Some(&o), &t);
        assert_eq!(
            sqls(&p),
            ["ALTER TABLE `shop`.`users` MODIFY COLUMN `email` varchar(20) NULL"]
        );
        assert!(p.statements[0].danger.is_some());
        assert!(p.notes.iter().any(|n| n.contains("回滚不了")));
        assert!(p.note_kinds.contains(&NoteKind::NoRollback));
        assert_eq!(p.note_kinds.len(), p.notes.len());
        let mut t = o.clone();
        t.columns[2].comment = Some("名字".into());
        let p = plan(d, &ctx(d), Some(&o), &t);
        assert_eq!(sqls(&p), ["ALTER TABLE `shop`.`users` MODIFY COLUMN `name` text NULL COMMENT '名字', ALGORITHM=INSTANT"]);
    }

    #[test]
    fn mysql_keeps_zerofill_invisible_srid_format_storage() {
        let d = DbKind::Mysql;
        let mut o = users(d);
        o.columns.push(Column {
            id: "c9".into(),
            name: "geo".into(),
            data_type: "point".into(),
            srid: Some(4326),
            ..Default::default()
        });
        o.columns[0].zerofill = true;
        o.columns[0].unsigned = true;
        o.columns[0].length = Some("5".into());
        o.columns[1].invisible = true;
        o.columns[1].column_format = Some("DYNAMIC".into());
        o.columns[1].storage = Some("DISK".into());
        // A comment changes; everything else of the column is written back as it was.
        let mut t = o.clone();
        for c in &mut t.columns {
            c.comment = Some("说明".into());
        }
        let p = plan(d, &ctx(d), Some(&o), &t);
        let all = sqls(&p).join("\n");
        assert!(all.contains(" unsigned zerofill "), "{all}");
        assert!(
            all.contains("NOT NULL INVISIBLE COLUMN_FORMAT DYNAMIC STORAGE DISK COMMENT '说明'"),
            "{all}"
        );
        assert!(
            all.contains("`geo` point NOT NULL SRID 4326 COMMENT '说明'"),
            "{all}"
        );
        // Taking an attribute away is a change; keeping it is not.
        let mut t = o.clone();
        t.columns[1].invisible = false;
        assert!(sqls(&plan(d, &ctx(d), Some(&o), &t))[0].contains("MODIFY COLUMN"));
        assert!(sqls(&plan(d, &ctx(d), Some(&o), &o.clone())).is_empty());
        // SRID only on spatial types, ZEROFILL only on numbers.
        let mut c = o.columns[3].clone();
        c.data_type = "int".into();
        assert!(!column_def(d, &c, None).contains("SRID"));
        let mut c = o.columns[0].clone();
        c.data_type = "varchar".into();
        assert!(!column_def(d, &c, None).contains("zerofill"));
    }

    #[test]
    fn mysql_reorder_moves_the_fewest_columns() {
        let d = DbKind::Mysql;
        let o = users(d);
        let mut t = o.clone();
        let name = t.columns.remove(2);
        t.columns.insert(0, name);
        let p = plan(d, &ctx(d), Some(&o), &t);
        assert_eq!(sqls(&p), ["ALTER TABLE `shop`.`users` MODIFY COLUMN `name` text NULL FIRST, ALGORITHM=INPLACE"]);
        let mut t = o.clone();
        t.columns.swap(1, 2);
        let p = plan(d, &ctx(d), Some(&o), &t);
        assert_eq!(sqls(&p).len(), 1);
        assert!(sqls(&p)[0].contains("AFTER"), "{:?}", sqls(&p));
    }

    #[test]
    fn postgres_reorder_is_refused() {
        let d = DbKind::Postgres;
        let o = users(d);
        let mut t = o.clone();
        t.columns.swap(1, 2);
        let p = plan(d, &ctx(d), Some(&o), &t);
        assert!(p.errors.iter().any(|e| e.contains("顺序")));
    }

    #[test]
    fn sqlite_reorder_and_type_change_rebuild() {
        let d = DbKind::Sqlite;
        let o = users(d);
        let mut t = o.clone();
        t.columns.swap(1, 2);
        t.columns[2].name = "mail".into();
        let mut c = ctx(d);
        c.sqlite_fk_enforced = true;
        c.rows = Some(3);
        let p = plan(d, &c, Some(&o), &t);
        assert_eq!(p.mode, ExecMode::Rebuild);
        let roles: Vec<Role> = p.statements.iter().map(|s| s.role).collect();
        assert_eq!(roles.first(), Some(&Role::FkOff));
        assert_eq!(roles.last(), Some(&Role::FkOn));
        let s = sqls(&p);
        assert_eq!(
            s[0],
            "ALTER TABLE \"users\" RENAME COLUMN \"email\" TO \"mail\""
        );
        assert!(s[1].starts_with("CREATE TABLE \"_dbclient_new_users\" (\n  \"id\" INTEGER NOT NULL,\n  \"name\" TEXT,\n  \"mail\" VARCHAR(100) NOT NULL"), "{}", s[1]);
        assert_eq!(s[2], "INSERT INTO \"_dbclient_new_users\" (\"id\", \"name\", \"mail\") SELECT \"id\", \"name\", \"mail\" FROM \"users\"");
        assert_eq!(s[3], "DROP TABLE \"users\"");
        assert_eq!(
            s[4],
            "ALTER TABLE \"_dbclient_new_users\" RENAME TO \"users\""
        );
        assert_eq!(
            s[5],
            "CREATE INDEX \"users_email_idx\" ON \"users\" (\"mail\")"
        );
        assert!(p.notes.iter().any(|n| n.contains("重建整张表")));
        assert_eq!(p.note_kinds, vec![NoteKind::Rebuild]);
        assert!(
            roles.contains(&Role::FkCheck)
                && roles.contains(&Role::SaveState)
                && roles.contains(&Role::RestoreState)
        );
    }

    #[test]
    fn sqlite_rebuild_keeps_rowid_without_integer_key() {
        let d = DbKind::Sqlite;
        let mut o = users(d);
        o.primary_key = None;
        let mut t = o.clone();
        t.columns[2].data_type = "BLOB".into();
        let p = plan(d, &ctx(d), Some(&o), &t);
        let s = sqls(&p);
        assert!(
            s.iter()
                .any(|s| s.starts_with("INSERT INTO \"_dbclient_new_users\" (rowid, ")),
            "{s:?}"
        );
        assert!(
            !p.statements.iter().any(|s| s.role == Role::FkOff),
            "FKs were off already"
        );
    }

    #[test]
    fn indexes_foreign_keys_checks_and_comments() {
        let d = DbKind::Postgres;
        let o = users(d);
        let mut t = o.clone();
        t.indexes[0].unique = true;
        t.indexes.push(Index {
            id: "new:i".into(),
            name: "users_name_idx".into(),
            parts: vec![IndexPart {
                expression: Some("lower(name)".into()),
                descending: true,
                ..Default::default()
            }],
            concurrently: true,
            ..Default::default()
        });
        t.foreign_keys.push(ForeignKey {
            id: "new:f".into(),
            name: "users_ref_fk".into(),
            columns: vec!["c1".into()],
            ref_schema: Some("other".into()),
            ref_table: "accounts".into(),
            ref_columns: vec!["id".into()],
            on_update: FkAction::Restrict,
            on_delete: FkAction::SetNull,
        });
        t.checks.push(Check {
            id: "new:k".into(),
            name: "users_id_check".into(),
            expression: "id > 0".into(),
        });
        t.columns[2].comment = Some("姓名".into());
        t.comment = Some("t".into());
        let p = plan(d, &ctx(d), Some(&o), &t);
        assert_eq!(
            sqls(&p),
            [
                "DROP INDEX \"public\".\"users_email_idx\"",
                "COMMENT ON COLUMN \"public\".\"users\".\"name\" IS '姓名'",
                "ALTER TABLE \"public\".\"users\" ADD CONSTRAINT \"users_id_check\" CHECK (id > 0)",
                "CREATE UNIQUE INDEX \"users_email_idx\" ON \"public\".\"users\" (\"email\")",
                "ALTER TABLE \"public\".\"users\" ADD CONSTRAINT \"users_ref_fk\" FOREIGN KEY (\"id\") REFERENCES \"other\".\"accounts\" (\"id\") ON UPDATE RESTRICT ON DELETE SET NULL",
                "COMMENT ON TABLE \"public\".\"users\" IS 't'",
                "CREATE INDEX CONCURRENTLY \"users_name_idx\" ON \"public\".\"users\" (lower(name) DESC)",
            ]
        );
        assert_eq!(p.statements.last().unwrap().role, Role::AfterCommit);
        assert_eq!(p.statements[p.statements.len() - 2].role, Role::Commit);

        let d = DbKind::Mysql;
        let o = users(d);
        let mut t = o.clone();
        t.indexes[0].parts[0].prefix = Some(10);
        t.indexes[0].name = "email_prefix".into();
        let p = plan(d, &ctx(d), Some(&o), &t);
        assert_eq!(
            sqls(&p),
            ["ALTER TABLE `shop`.`users` DROP INDEX `users_email_idx`, ADD INDEX `email_prefix` (`email`(10)), ALGORITHM=INPLACE"]
        );
        let mut t = o.clone();
        t.indexes[0].name = "email_idx".into();
        let p = plan(d, &ctx(d), Some(&o), &t);
        assert_eq!(sqls(&p), ["ALTER TABLE `shop`.`users` RENAME INDEX `users_email_idx` TO `email_idx`, ALGORITHM=INPLACE"]);
    }

    #[test]
    fn primary_key_changes() {
        let d = DbKind::Postgres;
        let o = users(d);
        let mut t = o.clone();
        t.primary_key.as_mut().unwrap().columns.push("c2".into());
        let p = plan(d, &ctx(d), Some(&o), &t);
        assert_eq!(
            sqls(&p),
            [
                "ALTER TABLE \"public\".\"users\" DROP CONSTRAINT \"users_pkey\"",
                "ALTER TABLE \"public\".\"users\" ADD CONSTRAINT \"users_pkey\" PRIMARY KEY (\"id\", \"email\")",
            ]
        );
        let mut t = o.clone();
        t.primary_key = None;
        let p = plan(d, &ctx(d), Some(&o), &t);
        assert!(p.dangerous && p.statements[1].danger.is_some());

        let d = DbKind::Mysql;
        let mut o = users(d);
        o.columns[0].auto = Some(AutoKind::Increment);
        let mut t = o.clone();
        t.columns[0].auto = None;
        t.primary_key.as_mut().unwrap().columns = vec!["c2".into()];
        let p = plan(d, &ctx(d), Some(&o), &t);
        assert_eq!(
            sqls(&p),
            ["ALTER TABLE `shop`.`users` MODIFY COLUMN `id` int NOT NULL, DROP PRIMARY KEY, ADD PRIMARY KEY (`email`), ALGORITHM=INPLACE"]
        );
    }

    #[test]
    fn postgres_identity_and_serial() {
        let d = DbKind::Postgres;
        let o = users(d);
        let mut t = o.clone();
        t.columns[0].auto = Some(AutoKind::IdentityByDefault);
        let p = plan(d, &ctx(d), Some(&o), &t);
        let s = sqls(&p);
        assert_eq!(s[0], "ALTER TABLE \"public\".\"users\" ALTER COLUMN \"id\" ADD GENERATED BY DEFAULT AS IDENTITY");
        assert!(
            s[1].starts_with("SELECT setval(pg_get_serial_sequence('\"public\".\"users\"', 'id')"),
            "{s:?}"
        );
        let mut t2 = o.clone();
        t2.columns[0].auto = Some(AutoKind::Serial);
        let p = plan(d, &ctx(d), Some(&o), &t2);
        let s = sqls(&p);
        assert_eq!(s[0], "CREATE SEQUENCE \"public\".\"users_id_seq\" AS integer OWNED BY \"public\".\"users\".\"id\"");
        assert_eq!(s[1], "ALTER TABLE \"public\".\"users\" ALTER COLUMN \"id\" SET DEFAULT nextval('\"public\".\"users_id_seq\"')");
        // Identity → plain.
        let p = plan(d, &ctx(d), Some(&t), &o);
        assert_eq!(
            sqls(&p),
            ["ALTER TABLE \"public\".\"users\" ALTER COLUMN \"id\" DROP IDENTITY"]
        );
    }

    #[test]
    fn lossy_changes_are_flagged() {
        let d = DbKind::Mysql;
        let mut a = col("a", "a", "int");
        let mut b = a.clone();
        b.data_type = "smallint".into();
        assert!(lossy_change(d, &a, &b).is_some());
        b.data_type = "bigint".into();
        assert!(lossy_change(d, &a, &b).is_none());
        a.unsigned = true;
        b.data_type = "int".into();
        assert!(lossy_change(d, &a, &b).is_some(), "unsigned → signed");
        let t = col("t", "t", "text");
        let mut v = col("t", "t", "varchar");
        v.length = Some("10".into());
        assert!(lossy_change(d, &t, &v).is_some());
        assert!(lossy_change(d, &v, &t).is_none());
        let n = col("t", "t", "int");
        assert!(lossy_change(d, &t, &n).is_some(), "text → number");
        let mut e1 = col("e", "e", "enum");
        e1.values = vec!["a".into(), "b".into()];
        let mut e2 = e1.clone();
        e2.values.push("c".into());
        assert!(lossy_change(d, &e1, &e2).is_none());
        assert!(lossy_change(d, &e2, &e1).is_some());
        let mut d1 = col("d", "d", "decimal");
        d1.length = Some("10".into());
        d1.scale = Some("2".into());
        let mut d2 = d1.clone();
        d2.scale = Some("1".into());
        assert!(lossy_change(d, &d1, &d2).is_some());
        d2.length = Some("12".into());
        d2.scale = Some("2".into());
        assert!(lossy_change(d, &d1, &d2).is_none());
    }

    #[test]
    fn validation_catches_mistakes() {
        let d = DbKind::Mysql;
        let mut t = users(d);
        t.columns[2].name = "EMAIL".into();
        t.columns.push(col("x", "", "int"));
        t.columns.push(col("y", "v", "varchar"));
        t.foreign_keys.push(ForeignKey {
            id: "f".into(),
            name: "fk".into(),
            columns: vec!["c1".into()],
            ..Default::default()
        });
        let p = plan(d, &ctx(d), None, &t);
        let all = p.errors.join("\n");
        assert!(all.contains("重复"), "{all}");
        assert!(all.contains("没有名字"), "{all}");
        assert!(all.contains("必须填长度"), "{all}");
        assert!(all.contains("被引用的表"), "{all}");
    }

    #[test]
    fn big_mysql_tables_are_warned_about() {
        let d = DbKind::Mysql;
        let o = users(d);
        let mut t = o.clone();
        t.columns[1].length = Some("200".into());
        let mut c = ctx(d);
        c.rows = Some(5_000_000);
        let p = plan(d, &c, Some(&o), &t);
        assert!(p.notes.iter().any(|n| n.contains("锁表")), "{:?}", p.notes);
        assert!(p.note_kinds.contains(&NoteKind::Locks));
        assert!(p.statements[0]
            .note
            .as_deref()
            .unwrap_or("")
            .contains("大表"));
    }
}
