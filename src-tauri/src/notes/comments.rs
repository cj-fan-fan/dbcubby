//! Notes and the database's own comments (PostgreSQL `COMMENT ON`, MySQL `COMMENT`).
//!
//! - Writing back, PostgreSQL: each table with notes is read with the designer
//!   (`design::read`), given the notes as its comments, and the designer's planner writes
//!   `COMMENT ON` statements (run in one transaction).
//! - Writing back, MySQL: a column comment needs `MODIFY COLUMN` with the whole definition.
//!   The definition is taken word for word from `SHOW CREATE TABLE`, and only its
//!   `COMMENT '…'` is replaced or added; the result is compared with the original again,
//!   column by column, and any other difference refuses the column. Columns go in one
//!   `ALTER TABLE … ALGORITHM=INSTANT`, the table comment in a second statement; when MySQL
//!   refuses the algorithm the owner is told the table would be rebuilt and decides.
//! - Sensitive columns (and their copies) get their meaning, unit and remark, never the
//!   meanings of their values.
//! - Importing: comments fill only what has no note yet.

use serde::Serialize;

use super::model::{ColumnNote, DbNotes, TableNote, TargetKind};
use crate::agent::sensitive::SensitiveSet;
use crate::design::ddl::{self, DdlStatement, DesignPlan, PlanContext, Role};
use crate::design::mysql_create::{self, ColumnText};
use crate::drivers::{quote_ident, DbKind, RelationalConnection, TableRef};
use crate::er::model::ErModel;
use crate::error::{DbError, DbResult};
use crate::transfer::dump::query;
use crate::transfer::sqlgen::string_literal;

/// MySQL's limits (characters).
const MYSQL_TABLE_COMMENT: usize = 2048;
const MYSQL_COLUMN_COMMENT: usize = 1024;

/// Notes made from the comments of an ER model (table comment → text, column comment → 含义).
pub fn notes_from_comments(model: &ErModel) -> DbNotes {
    let mut n = DbNotes::default();
    for t in model.tables.iter().filter(|t| !t.external) {
        let mut tn = TableNote {
            schema: t.key.schema.clone(),
            name: t.key.name.clone(),
            kind: TargetKind::Table,
            text: t.comment.clone().unwrap_or_default().trim().to_owned(),
            ..Default::default()
        };
        for c in &t.columns {
            if let Some(cm) = c
                .comment
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                tn.columns.push(ColumnNote {
                    name: c.name.clone(),
                    meaning: cm.split_whitespace().collect::<Vec<_>>().join(" "),
                    ..Default::default()
                });
            }
        }
        if !tn.is_empty() {
            n.tables.push(tn);
        }
    }
    let _ = n.normalize();
    n
}

fn cut(s: &str, max: usize) -> (String, bool) {
    if s.chars().count() <= max {
        (s.to_owned(), false)
    } else {
        let mut t: String = s.chars().take(max - 1).collect();
        t.push('…');
        (t, true)
    }
}

/// One table's part of a write-back.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TablePlan {
    pub schema: Option<String>,
    pub table: String,
    /// Statements to run (transaction control left out).
    pub statements: Vec<String>,
    /// MySQL: no `ALGORITHM=INSTANT` (the owner allowed a rebuild, or the server has no
    /// INSTANT): MySQL may copy or rebuild the table.
    pub may_rebuild: bool,
    /// PostgreSQL: the designer's plan.
    #[serde(skip)]
    pub plan: Option<DesignPlan>,
    #[serde(skip)]
    pub table_ref: TableRef,
    /// MySQL: the columns as `SHOW CREATE TABLE` gave them (checked again after running).
    #[serde(skip)]
    pub before: Vec<ColumnText>,
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WriteBackPlan {
    pub tables: Vec<TablePlan>,
    /// Notes cut to the database's comment length, tables / columns that no longer exist…
    pub warnings: Vec<String>,
    /// Tables whose comments already match.
    pub unchanged: usize,
    /// Sensitive columns whose value meanings are left out of the comment (`table.column`).
    pub sensitive_without_values: Vec<String>,
}

impl WriteBackPlan {
    pub fn statement_count(&self) -> usize {
        self.tables.iter().map(|t| t.statements.len()).sum()
    }

    /// The whole script as shown (compared again before running).
    pub fn script(&self) -> String {
        self.tables
            .iter()
            .flat_map(|t| t.statements.iter())
            .map(|s| format!("{s};"))
            .collect::<Vec<_>>()
            .join("\n")
    }
}

/// MySQL keeps comments in utf8mb3: characters outside the BMP (emoji…) would become `?`.
fn bmp_only(s: &str) -> (String, bool) {
    let out: String = s.chars().filter(|c| (*c as u32) <= 0xFFFF).collect();
    let changed = out.len() != s.len();
    (out, changed)
}

/// The comment text a table note becomes; whether it was cut, whether characters MySQL
/// cannot keep were dropped.
pub fn table_comment(kind: DbKind, t: &TableNote) -> (String, bool, bool) {
    if kind == DbKind::Mysql {
        let (s, dropped) = bmp_only(&t.text);
        let (s, was_cut) = cut(&s, MYSQL_TABLE_COMMENT);
        (s, was_cut, dropped)
    } else {
        (t.text.clone(), false, false)
    }
}

/// The comment of a column: its summary; for a sensitive column without the values' meanings.
pub fn column_comment(kind: DbKind, c: &ColumnNote, sensitive: bool) -> (String, bool, bool) {
    let s = if sensitive {
        ColumnNote {
            values: Vec::new(),
            ..c.clone()
        }
        .summary()
    } else {
        c.summary()
    };
    if kind == DbKind::Mysql {
        let (s, dropped) = bmp_only(&s);
        let (s, was_cut) = cut(&s, MYSQL_COLUMN_COMMENT);
        (s, was_cut, dropped)
    } else {
        (s, false, false)
    }
}

/// Whether MySQL can change a column comment with `ALGORITHM=INSTANT` (MySQL 8.0.12+,
/// MariaDB 10.3+).
pub fn mysql_instant_comments(version: &str) -> bool {
    let v = ddl::major_minor_patch(version);
    if version.to_ascii_lowercase().contains("maria") {
        v >= (10, 3, 0)
    } else {
        v >= (8, 0, 12)
    }
}

/// What a plan needs to know besides the notes.
pub struct PlanOptions<'a> {
    pub only: Option<&'a [(Option<String>, String)]>,
    /// The connection's sensitive marks with their copies in the database.
    pub sens: &'a SensitiveSet,
    /// MySQL: the owner agreed to statements without `ALGORITHM=INSTANT`.
    pub allow_rebuild: bool,
}

fn table_display(t: &TableNote) -> String {
    t.display()
}

/// Plans writing `notes` into the comments of `database` (PostgreSQL / MySQL).
pub async fn plan_write_back(
    rel: &dyn RelationalConnection,
    kind: DbKind,
    database: &str,
    notes: &DbNotes,
    opts: &PlanOptions<'_>,
) -> DbResult<WriteBackPlan> {
    if !matches!(kind, DbKind::Postgres | DbKind::Mysql) {
        return Err(DbError::unsupported(trs!(
            NOTES_ONLY_POSTGRESQL_MYSQL_CAN_WRITE
        )));
    }
    let server_version = rel.server_version().await.unwrap_or_default();
    let mut out = WriteBackPlan::default();
    for t in notes.tables.iter().filter(|t| t.kind == TargetKind::Table) {
        if let Some(only) = opts.only {
            if !only
                .iter()
                .any(|(s, n)| n == &t.name && (s.is_none() || s == &t.schema))
            {
                continue;
            }
        }
        let schema = if kind == DbKind::Postgres {
            Some(t.schema.clone().unwrap_or_else(|| "public".into()))
        } else {
            None
        };
        let tref = TableRef {
            database: database.to_owned(),
            schema: schema.clone(),
            name: t.name.clone(),
        };
        let sens_db = Some(database).filter(|d| !d.is_empty());
        let sensitive = |c: &str| {
            opts.sens.column(sens_db, schema.as_deref(), &t.name, c)
                || opts.sens.blocked.contains(&t.name.to_lowercase())
        };
        for c in &t.columns {
            if sensitive(&c.name) && !c.values.is_empty() {
                out.sensitive_without_values
                    .push(format!("{}.{}", table_display(t), c.name));
            }
        }
        let planned = match kind {
            DbKind::Mysql => {
                plan_mysql_table(
                    rel,
                    &server_version,
                    &tref,
                    t,
                    &sensitive,
                    opts.allow_rebuild,
                    &mut out.warnings,
                )
                .await
            }
            _ => {
                plan_pg_table(
                    rel,
                    &server_version,
                    &tref,
                    t,
                    &sensitive,
                    &mut out.warnings,
                )
                .await
            }
        };
        match planned {
            Some(p) if p.statements.is_empty() => out.unchanged += 1,
            Some(p) => out.tables.push(p),
            None => {}
        }
    }
    Ok(out)
}

async fn plan_pg_table(
    rel: &dyn RelationalConnection,
    server_version: &str,
    tref: &TableRef,
    t: &TableNote,
    sensitive: &(dyn Fn(&str) -> bool + Sync),
    warnings: &mut Vec<String>,
) -> Option<TablePlan> {
    let kind = DbKind::Postgres;
    let loaded = match crate::design::read::load(rel, kind, tref).await {
        Ok(l) if !l.design.columns.is_empty() => l,
        _ => {
            warnings.push(tr!(NOTES_TABLE_T_NOT_FOUND_DATABASE, table = t.display()));
            return None;
        }
    };
    let orig = loaded.design;
    let mut edited = orig.clone();
    if !t.text.is_empty() {
        edited.comment = Some(table_comment(kind, t).0);
    }
    for cn in &t.columns {
        let Some(col) = edited.columns.iter_mut().find(|c| c.name == cn.name) else {
            warnings.push(tr!(
                NOTES_COLUMN_T_NAME_NOT_FOUND,
                table = t.display(),
                name = cn.name
            ));
            continue;
        };
        let (c, _, _) = column_comment(kind, cn, sensitive(&cn.name));
        if c.is_empty() {
            continue;
        }
        col.comment = Some(c);
    }
    let ctx = PlanContext {
        table: tref.clone(),
        server_version: server_version.to_owned(),
        ..Default::default()
    };
    let plan = ddl::plan(kind, &ctx, Some(&orig), &edited);
    if !plan.errors.is_empty() {
        warnings.push(tr!(
            NOTES_TABLE_T_ERRORS,
            table = t.display(),
            errors = plan.errors.join(trs!(NOTES_CLAUSE_SEP))
        ));
        return None;
    }
    let statements: Vec<String> = plan
        .statements
        .iter()
        .filter(|s: &&DdlStatement| matches!(s.role, Role::Ddl | Role::AfterCommit))
        .map(|s| s.sql.clone())
        .collect();
    Some(TablePlan {
        schema: t.schema.clone(),
        table: t.name.clone(),
        statements,
        may_rebuild: false,
        plan: Some(plan),
        table_ref: tref.clone(),
        before: Vec::new(),
    })
}

/// `SHOW CREATE TABLE` of a MySQL table: its columns; `None` for a view or a missing table.
pub async fn mysql_create_columns(
    rel: &dyn RelationalConnection,
    tref: &TableRef,
) -> DbResult<Option<Vec<ColumnText>>> {
    let sql = format!(
        "SHOW CREATE TABLE {}.{}",
        quote_ident(&tref.database, '`'),
        quote_ident(&tref.name, '`')
    );
    let rows = match query(rel, &sql).await {
        Ok(r) => r,
        Err(e)
            if e.message.contains("doesn't exist")
                || e.code.as_deref().is_some_and(|c| c.starts_with("1146")) =>
        {
            return Ok(None)
        }
        Err(e) => return Err(e),
    };
    // A view comes back with four columns (View, Create View, …).
    let Some(row) = rows.first().filter(|r| r.len() == 2) else {
        return Ok(None);
    };
    let text = row.get(1).cloned().flatten().unwrap_or_default();
    Ok(Some(mysql_create::columns(&text)?))
}

/// The present comments of a MySQL table: (table comment, column → comment).
async fn mysql_comments(
    rel: &dyn RelationalConnection,
    tref: &TableRef,
) -> DbResult<(String, Vec<(String, String)>)> {
    let d = DbKind::Mysql;
    let db = string_literal(d, &tref.database);
    let name = string_literal(d, &tref.name);
    let tc = query(
        rel,
        &format!("SELECT TABLE_COMMENT FROM information_schema.TABLES WHERE TABLE_SCHEMA = {db} AND TABLE_NAME = {name}"),
    )
    .await?;
    let cols = query(
        rel,
        &format!(
            "SELECT COLUMN_NAME, COLUMN_COMMENT FROM information_schema.COLUMNS WHERE TABLE_SCHEMA = {db} AND TABLE_NAME = {name}"
        ),
    )
    .await?;
    Ok((
        tc.first()
            .and_then(|r| r.first().cloned().flatten())
            .unwrap_or_default(),
        cols.into_iter()
            .map(|r| {
                (
                    r.first().cloned().flatten().unwrap_or_default(),
                    r.get(1).cloned().flatten().unwrap_or_default(),
                )
            })
            .collect(),
    ))
}

#[allow(clippy::too_many_arguments)]
async fn plan_mysql_table(
    rel: &dyn RelationalConnection,
    server_version: &str,
    tref: &TableRef,
    t: &TableNote,
    sensitive: &(dyn Fn(&str) -> bool + Sync),
    allow_rebuild: bool,
    warnings: &mut Vec<String>,
) -> Option<TablePlan> {
    let d = DbKind::Mysql;
    let before = match mysql_create_columns(rel, tref).await {
        Ok(Some(c)) if !c.is_empty() => c,
        Ok(_) => {
            warnings.push(tr!(NOTES_TABLE_T_NOT_FOUND_DATABASE, table = t.display()));
            return None;
        }
        Err(e) => {
            warnings.push(tr!(
                NOTES_TABLE_T_CANT_READ_SHOW,
                table = t.display(),
                message = e.message
            ));
            return None;
        }
    };
    let (table_now, cols_now) = match mysql_comments(rel, tref).await {
        Ok(x) => x,
        Err(e) => {
            warnings.push(tr!(
                NOTES_TABLE_T_CANT_READ_EXISTING,
                table = t.display(),
                message = e.message
            ));
            return None;
        }
    };
    let table_sql = format!(
        "{}.{}",
        quote_ident(&tref.database, '`'),
        quote_ident(&tref.name, '`')
    );
    let mut modifies = Vec::new();
    for cn in &t.columns {
        let Some(ct) = before
            .iter()
            .find(|c| c.name.eq_ignore_ascii_case(&cn.name))
        else {
            warnings.push(tr!(
                NOTES_COLUMN_T_NAME_NOT_FOUND,
                table = t.display(),
                name = cn.name
            ));
            continue;
        };
        let (c, was_cut, dropped) = column_comment(d, cn, sensitive(&cn.name));
        if c.is_empty() {
            continue;
        }
        if was_cut {
            warnings.push(tr!(
                NOTES_NOTE_COLUMN_T_NAME_LONGER,
                table = t.display(),
                name = cn.name
            ));
        }
        if dropped {
            warnings.push(tr!(
                NOTES_NOTE_COLUMN_T_NAME_HAS,
                table = t.display(),
                name = cn.name
            ));
        }
        let now = cols_now
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(&ct.name))
            .map(|(_, c)| c.as_str())
            .unwrap_or_default();
        if now == c {
            continue;
        }
        let new_def = mysql_create::with_comment(&ct.def, &string_literal(d, &c));
        // Compared again: nothing but the comment may differ.
        if mysql_create::without_comment(&new_def) != mysql_create::without_comment(&ct.def)
            || mysql_create::columns(&format!("CREATE TABLE x ({new_def})"))
                .ok()
                .and_then(|v| v.into_iter().next())
                .map(|c| c.name)
                != Some(ct.name.clone())
        {
            warnings.push(tr!(
                NOTES_COLUMN_T_NAME_GENERATED_COLUMN,
                table = t.display(),
                name = cn.name
            ));
            continue;
        }
        modifies.push(format!("MODIFY COLUMN {new_def}"));
    }
    let instant = !allow_rebuild && mysql_instant_comments(server_version);
    let mut statements = Vec::new();
    if !modifies.is_empty() {
        statements.push(format!(
            "ALTER TABLE {table_sql} {}{}",
            modifies.join(", "),
            if instant { ", ALGORITHM=INSTANT" } else { "" }
        ));
    }
    if !t.text.is_empty() {
        let (c, was_cut, dropped) = table_comment(d, t);
        if was_cut {
            warnings.push(tr!(NOTES_NOTE_TABLE_T_LONGER_THAN, table = t.display()));
        }
        if dropped {
            warnings.push(tr!(NOTES_NOTE_TABLE_T_HAS_CHARACTERS, table = t.display()));
        }
        if c != table_now {
            statements.push(format!(
                "ALTER TABLE {table_sql} COMMENT = {}{}",
                string_literal(d, &c),
                if allow_rebuild {
                    ""
                } else {
                    ", ALGORITHM=INPLACE, LOCK=NONE"
                }
            ));
        }
    }
    Some(TablePlan {
        schema: t.schema.clone(),
        table: t.name.clone(),
        may_rebuild: !statements.is_empty() && !instant,
        statements,
        plan: None,
        table_ref: tref.clone(),
        before,
    })
}

/// MySQL: after a table's statements ran, the columns whose definition (apart from the
/// comment) is not what it was.
pub async fn mysql_changed_definitions(
    rel: &dyn RelationalConnection,
    p: &TablePlan,
) -> Vec<String> {
    let Ok(Some(after)) = mysql_create_columns(rel, &p.table_ref).await else {
        return vec![tr!(NOTES_TABLE_CANT_READ_SHOW_CREATE, table = p.table)];
    };
    let mut out = Vec::new();
    for b in &p.before {
        let same = after
            .iter()
            .find(|a| a.name == b.name)
            .is_some_and(|a| mysql_create::same_apart_from_comment(&a.def, &b.def));
        if !same {
            out.push(format!("{}.{}", p.table, b.name));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::er::model::{ErColumn, ErTable, TableKey};

    #[test]
    fn comments_become_notes() {
        let model = ErModel {
            kind: DbKind::Mysql,
            database: "shop".into(),
            schema: None,
            tables: vec![ErTable {
                key: TableKey::new(None, "orders"),
                comment: Some("订单表".into()),
                columns: vec![
                    ErColumn {
                        name: "id".into(),
                        ..Default::default()
                    },
                    ErColumn {
                        name: "status".into(),
                        comment: Some(" 状态\n 1 待支付 ".into()),
                        ..Default::default()
                    },
                ],
                ..Default::default()
            }],
            relations: vec![],
            inferred: vec![],
            notes: vec![],
            elapsed_ms: 0,
        };
        let n = notes_from_comments(&model);
        let t = n.table(None, "orders").unwrap();
        assert_eq!(t.text, "订单表");
        assert_eq!(t.columns.len(), 1);
        assert_eq!(t.column("status").unwrap().meaning, "状态 1 待支付");
    }

    #[test]
    fn mysql_comments_are_cut() {
        let c = ColumnNote {
            name: "x".into(),
            meaning: "长".repeat(2000),
            ..Default::default()
        };
        let (s, cut, _) = column_comment(DbKind::Mysql, &c, false);
        assert!(cut && s.chars().count() == 1024 && s.ends_with('…'));
        let (s, cut, _) = column_comment(DbKind::Postgres, &c, false);
        assert!(!cut && s.chars().count() == 2000);
    }

    #[test]
    fn sensitive_columns_lose_their_values_and_mysql_its_emoji() {
        let c = ColumnNote {
            name: "ssn".into(),
            meaning: "社保号 \u{1F600}".into(),
            values: vec![crate::notes::ValueNote {
                value: "123-45-6781".into(),
                label: "测试账号".into(),
            }],
            ..Default::default()
        };
        assert!(column_comment(DbKind::Postgres, &c, false)
            .0
            .contains("123-45-6781"));
        let (s, _, _) = column_comment(DbKind::Postgres, &c, true);
        assert!(!s.contains("123-45") && s.contains("社保号"), "{s}");
        let (s, _, dropped) = column_comment(DbKind::Mysql, &c, true);
        assert!(dropped && s == "社保号 ", "{s:?}");
        assert!(mysql_instant_comments("8.4.3"));
        assert!(mysql_instant_comments("10.6.12-MariaDB"));
        assert!(!mysql_instant_comments("5.7.44"));
    }
}
