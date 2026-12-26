//! Looks at the data before a change that may hurt it: rows that a new NOT NULL, a shorter
//! type, a narrower number, a text → number change, a removed ENUM member, a new unique key
//! or primary key, a new CHECK or a new foreign key would reject or damage, and values a
//! dropped column takes with it. Each check counts the rows and shows a few of them; the
//! user decides whether to go on.

use serde::Serialize;

use super::model::*;
use super::types;
use crate::drivers::{quote_ident, DbKind, RelationalConnection, TableRef};
use crate::error::DbResult;
use crate::transfer::dump::{get, query};
use crate::transfer::sqlgen::string_literal;

/// Example rows shown per check.
pub const SAMPLES: usize = 5;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CheckResult {
    /// What is checked (`外键 fk_x`, `列 email`).
    pub subject: String,
    /// What the rows mean.
    pub problem: String,
    /// Matching rows (or duplicate groups).
    pub count: u64,
    /// Columns of `samples`.
    pub columns: Vec<String>,
    pub samples: Vec<Vec<Option<String>>>,
    /// The change will fail with these rows (otherwise it loses or changes data).
    pub blocking: bool,
    /// The check itself could not run (message).
    pub error: Option<String>,
}

struct Ctx<'a> {
    d: DbKind,
    conn: &'a dyn RelationalConnection,
    table: String,
    orig: &'a TableDesign,
}

fn q(d: DbKind, ident: &str) -> String {
    quote_ident(ident, if d == DbKind::Mysql { '`' } else { '"' })
}

fn qualified(d: DbKind, t: &TableRef, name: &str) -> String {
    match d {
        DbKind::Postgres => format!(
            "{}.{}",
            q(d, t.schema.as_deref().unwrap_or("public")),
            q(d, name)
        ),
        DbKind::Mysql => format!("{}.{}", q(d, &t.database), q(d, name)),
        _ if t.database.is_empty() || t.database == "main" => q(d, name),
        _ => format!("{}.{}", q(d, &t.database), q(d, name)),
    }
}

impl Ctx<'_> {
    /// Counts the rows matching `cond` and fetches a few of them (`show`: columns to show).
    async fn rows(
        &self,
        subject: String,
        problem: String,
        cond: &str,
        show: &[String],
        blocking: bool,
    ) -> CheckResult {
        let d = self.d;
        let t = &self.table;
        let cols: Vec<String> = show.iter().map(|c| q(d, c)).collect();
        let mut out = CheckResult {
            subject,
            problem,
            count: 0,
            columns: show.to_vec(),
            samples: Vec::new(),
            blocking,
            error: None,
        };
        match query(self.conn, &format!("SELECT count(*) FROM {t} WHERE {cond}")).await {
            Ok(r) => {
                out.count = r
                    .first()
                    .map(|r| get(r, 0))
                    .and_then(|c| c.parse().ok())
                    .unwrap_or(0)
            }
            Err(e) => {
                out.error = Some(e.message);
                return out;
            }
        }
        if out.count > 0 && !cols.is_empty() {
            if let Ok(rows) = query(
                self.conn,
                &format!(
                    "SELECT {} FROM {t} WHERE {cond} LIMIT {SAMPLES}",
                    cols.join(", ")
                ),
            )
            .await
            {
                out.samples = rows;
            }
        }
        out
    }

    /// Key columns to show next to a problem value: the primary key, else nothing.
    fn key_names(&self) -> Vec<String> {
        self.orig
            .pk_columns()
            .iter()
            .map(|id| self.orig.column_name(id).to_owned())
            .filter(|n| !n.is_empty())
            .collect()
    }

    fn show_with_key(&self, col: &str) -> Vec<String> {
        let mut v = self.key_names();
        if !v.iter().any(|k| k == col) {
            v.push(col.to_owned());
        }
        v
    }

    /// Groups of rows with the same values in `cols` (all non-NULL).
    async fn duplicates(
        &self,
        subject: String,
        cols: &[String],
        nulls_block: bool,
    ) -> Vec<CheckResult> {
        let d = self.d;
        let t = &self.table;
        let quoted: Vec<String> = cols.iter().map(|c| q(d, c)).collect();
        let not_null = quoted
            .iter()
            .map(|c| format!("{c} IS NOT NULL"))
            .collect::<Vec<_>>()
            .join(" AND ");
        let mut out = Vec::new();
        let group = format!(
            "SELECT {} FROM {t} WHERE {not_null} GROUP BY {} HAVING count(*) > 1",
            quoted.join(", "),
            quoted.join(", ")
        );
        let mut r = CheckResult {
            subject: subject.clone(),
            problem: trs!(DESIGN_DUPLICATE_VALUES_GROUPS_ADDING_UNIQUE).into(),
            count: 0,
            columns: cols
                .iter()
                .cloned()
                .chain(std::iter::once(trs!(DESIGN_DUPLICATE_ROWS).to_owned()))
                .collect(),
            samples: Vec::new(),
            blocking: true,
            error: None,
        };
        match query(self.conn, &format!("SELECT count(*) FROM ({group}) dup")).await {
            Ok(rows) => {
                r.count = rows
                    .first()
                    .map(|x| get(x, 0))
                    .and_then(|c| c.parse().ok())
                    .unwrap_or(0)
            }
            Err(e) => r.error = Some(e.message),
        }
        if r.count > 0 {
            let sample = format!(
                "SELECT {}, count(*) FROM {t} WHERE {not_null} GROUP BY {} HAVING count(*) > 1 ORDER BY count(*) DESC LIMIT {SAMPLES}",
                quoted.join(", "),
                quoted.join(", ")
            );
            r.samples = query(self.conn, &sample).await.unwrap_or_default();
        }
        out.push(r);
        if nulls_block {
            let any_null = quoted
                .iter()
                .map(|c| format!("{c} IS NULL"))
                .collect::<Vec<_>>()
                .join(" OR ");
            out.push(
                self.rows(
                    subject,
                    trs!(DESIGN_PRIMARY_KEY_COLUMNS_CONTAIN_NULL).into(),
                    &any_null,
                    &self.key_names_or(cols),
                    true,
                )
                .await,
            );
        }
        out
    }

    fn key_names_or(&self, cols: &[String]) -> Vec<String> {
        let k = self.key_names();
        if k.is_empty() {
            cols.to_vec()
        } else {
            k
        }
    }
}

/// Text that is not a number: `regex` per dialect.
fn not_numeric(d: DbKind, col: &str, integer: bool) -> Option<String> {
    let c = q(d, col);
    match (d, integer) {
        (DbKind::Postgres, true) => Some(format!("{c} IS NOT NULL AND {c}::text !~ '^\\s*[-+]?[0-9]+\\s*$'")),
        (DbKind::Postgres, false) => Some(format!("{c} IS NOT NULL AND {c}::text !~ '^\\s*[-+]?([0-9]+\\.?[0-9]*|\\.[0-9]+)([eE][-+]?[0-9]+)?\\s*$'")),
        (DbKind::Mysql, true) => Some(format!("{c} IS NOT NULL AND {c} NOT REGEXP '^[[:space:]]*[-+]?[0-9]+[[:space:]]*$'")),
        (DbKind::Mysql, false) => Some(format!(
            "{c} IS NOT NULL AND {c} NOT REGEXP '^[[:space:]]*[-+]?([0-9]+[.]?[0-9]*|[.][0-9]+)([eE][-+]?[0-9]+)?[[:space:]]*$'"
        )),
        _ => None,
    }
}

fn len_fn(d: DbKind) -> &'static str {
    match d {
        DbKind::Sqlite => "length",
        _ => "char_length",
    }
}

/// Runs every check that applies to turning `orig` into `edited`. Columns are referred to
/// by their current (original) names: the checks run before anything changes.
pub async fn precheck(
    conn: &dyn RelationalConnection,
    d: DbKind,
    table: &TableRef,
    orig: &TableDesign,
    edited: &TableDesign,
) -> DbResult<Vec<CheckResult>> {
    let ctx = Ctx {
        d,
        conn,
        table: qualified(d, table, &orig.name),
        orig,
    };
    let mut out: Vec<CheckResult> = Vec::new();
    let name_now = |id: &str| orig.column(id).map(|c| c.name.clone());

    for o in &orig.columns {
        let Some(n) = edited.column(&o.id) else {
            // Dropped: how many values go with it.
            if o.generated.is_none() {
                let c = q(d, &o.name);
                out.push(
                    ctx.rows(
                        tr!(DESIGN_COLUMN_LABEL, name = o.name),
                        trs!(DESIGN_DROPPING_COLUMN_LOSES_VALUES_THESE).into(),
                        &format!("{c} IS NOT NULL"),
                        &ctx.show_with_key(&o.name),
                        false,
                    )
                    .await,
                );
            }
            continue;
        };
        let c = q(d, &o.name);
        let subject = tr!(DESIGN_COLUMN_LABEL, name = o.name);
        let show = ctx.show_with_key(&o.name);
        if o.nullable && !n.nullable && n.generated.is_none() {
            out.push(
                ctx.rows(
                    subject.clone(),
                    trs!(DESIGN_THESE_ROWS_NULL_MAKING_COLUMN).into(),
                    &format!("{c} IS NULL"),
                    &show,
                    true,
                )
                .await,
            );
        }
        let (oc, nc) = (
            types::category(d, &o.data_type),
            types::category(d, &n.data_type),
        );
        let type_changed = types::render(d, o) != types::render(d, n);
        if !type_changed && o.values == n.values {
            continue;
        }
        if d == DbKind::Sqlite && !n.data_type.is_empty() {
            // SQLite keeps any value in any column; only STRICT tables reject.
            if !edited.options.strict {
                continue;
            }
        }
        // Shorter strings.
        if types::length_limited(d, &n.data_type)
            && matches!(
                oc,
                "string" | "enum" | "other" | "json" | "integer" | "decimal" | "float" | "datetime"
            )
        {
            if let Some(len) = n
                .length
                .as_deref()
                .and_then(|l| l.trim().parse::<u64>().ok())
            {
                let expr = if d == DbKind::Postgres {
                    format!("{c}::text")
                } else {
                    c.clone()
                };
                out.push(
                    ctx.rows(
                        subject.clone(),
                        tr!(DESIGN_LONGER_THAN_LEN_WILL_FAIL, len),
                        &format!("{}({expr}) > {len}", len_fn(d)),
                        &show,
                        true,
                    )
                    .await,
                );
            }
        }
        // Text → number.
        if matches!(oc, "string" | "json" | "other" | "enum")
            && matches!(nc, "integer" | "decimal" | "float")
        {
            if let Some(cond) = not_numeric(d, &o.name, nc == "integer") {
                out.push(
                    ctx.rows(
                        subject.clone(),
                        tr!(
                            DESIGN_NOT_KIND_CONVERTING_WILL_FAIL,
                            kind = if nc == "integer" {
                                trs!(DESIGN_AN_INTEGER)
                            } else {
                                trs!(DESIGN_A_NUMBER)
                            }
                        ),
                        &cond,
                        &show,
                        true,
                    )
                    .await,
                );
            }
        }
        // Integer range.
        if matches!(oc, "integer" | "decimal" | "float") {
            if let Some((min, max)) = types::int_range(d, &n.data_type, n.unsigned) {
                let cond = format!("({c} < {min} OR {c} > {max})");
                out.push(
                    ctx.rows(
                        subject.clone(),
                        tr!(
                            DESIGN_OUT_RANGE_TYPE_NAME_MIN,
                            type_name = types::render(d, n),
                            min,
                            max
                        ),
                        &cond,
                        &show,
                        true,
                    )
                    .await,
                );
                if oc != "integer" {
                    out.push(
                        ctx.rows(
                            subject.clone(),
                            trs!(DESIGN_HAS_FRACTIONAL_PART_WILL_ROUNDED).into(),
                            &format!("{c} <> round({c})"),
                            &show,
                            false,
                        )
                        .await,
                    );
                }
            }
        }
        // Decimal precision / scale.
        if nc == "decimal" && d != DbKind::Sqlite && matches!(oc, "integer" | "decimal" | "float") {
            if let Some(p) = n
                .length
                .as_deref()
                .and_then(|l| l.trim().parse::<i32>().ok())
            {
                let s: i32 = n
                    .scale
                    .as_deref()
                    .and_then(|l| l.trim().parse().ok())
                    .unwrap_or(0);
                let digits = p - s;
                out.push(
                    ctx.rows(
                        subject.clone(),
                        tr!(
                            DESIGN_INTEGER_PART_LONGER_THAN_DIGITS,
                            digits,
                            type_name = types::render(d, n)
                        ),
                        &format!("abs({c}) >= 1e{digits}"),
                        &show,
                        true,
                    )
                    .await,
                );
                out.push(
                    ctx.rows(
                        subject.clone(),
                        tr!(DESIGN_MORE_THAN_S_DECIMAL_PLACES, s),
                        &format!("{c} <> round({c}, {s})"),
                        &show,
                        false,
                    )
                    .await,
                );
            }
        }
        // ENUM / SET members removed.
        if d == DbKind::Mysql && oc == "enum" && nc == "enum" {
            let removed: Vec<String> = o
                .values
                .iter()
                .filter(|v| !n.values.contains(v))
                .map(|v| string_literal(d, v))
                .collect();
            if !removed.is_empty() {
                let cond = if types::canonical(d, &o.data_type) == "set" {
                    removed
                        .iter()
                        .map(|v| format!("FIND_IN_SET({v}, {c}) > 0"))
                        .collect::<Vec<_>>()
                        .join(" OR ")
                } else {
                    format!("{c} IN ({})", removed.join(", "))
                };
                out.push(
                    ctx.rows(
                        subject.clone(),
                        trs!(DESIGN_USES_REMOVED_VALUE).into(),
                        &cond,
                        &show,
                        true,
                    )
                    .await,
                );
            }
        }
    }

    // Primary key: duplicates and NULLs in the new key columns (existing ones only).
    let pk_changed = orig.pk_columns() != edited.pk_columns();
    if pk_changed && !edited.pk_columns().is_empty() {
        let names: Option<Vec<String>> =
            edited.pk_columns().iter().map(|id| name_now(id)).collect();
        if let Some(names) = names {
            out.extend(
                ctx.duplicates(
                    tr!(DESIGN_PRIMARY_KEY_NAMES, names = names.join(", ")),
                    &names,
                    true,
                )
                .await,
            );
        }
    }
    // New or changed unique keys (MySQL unique indexes too).
    let mut uniques: Vec<(String, Vec<String>)> = Vec::new();
    for u in &edited.uniques {
        if orig
            .uniques
            .iter()
            .find(|x| x.id == u.id)
            .is_none_or(|x| x.columns != u.columns)
        {
            uniques.push((
                tr!(DESIGN_UNIQUE_CONSTRAINT_NAME, name = u.name),
                u.columns.clone(),
            ));
        }
    }
    for ix in edited.indexes.iter().filter(|i| i.unique) {
        if orig
            .indexes
            .iter()
            .find(|x| x.id == ix.id)
            .is_none_or(|x| !x.unique || x.parts != ix.parts)
            && ix
                .parts
                .iter()
                .all(|p| p.column.is_some() && p.prefix.is_none())
            && ix.where_clause.as_deref().unwrap_or("").trim().is_empty()
        {
            uniques.push((
                tr!(DESIGN_UNIQUE_INDEX_NAME, name = ix.name),
                ix.parts.iter().filter_map(|p| p.column.clone()).collect(),
            ));
        }
    }
    for (subject, ids) in uniques {
        let names: Option<Vec<String>> = ids.iter().map(|id| name_now(id)).collect();
        if let Some(names) = names {
            out.extend(ctx.duplicates(subject, &names, false).await);
        }
    }
    // New or changed CHECKs (written with the new names: only when no column used was renamed).
    let renamed = orig
        .columns
        .iter()
        .any(|o| edited.column(&o.id).is_some_and(|n| n.name != o.name));
    for ck in &edited.checks {
        if orig
            .checks
            .iter()
            .find(|x| x.id == ck.id)
            .is_none_or(|x| x.expression.trim() != ck.expression.trim())
            && !ck.expression.trim().is_empty()
        {
            let subject = tr!(
                DESIGN_CHECK_CONSTRAINT,
                constraint = if ck.name.is_empty() {
                    ck.expression.trim()
                } else {
                    &ck.name
                }
            );
            if renamed {
                out.push(CheckResult {
                    subject,
                    problem: String::new(),
                    count: 0,
                    columns: Vec::new(),
                    samples: Vec::new(),
                    blocking: false,
                    error: Some(trs!(DESIGN_COLUMNS_ALSO_RENAMED_SO_CONDITION).into()),
                });
                continue;
            }
            let show = ctx.key_names();
            out.push(
                ctx.rows(
                    subject,
                    trs!(DESIGN_ROWS_DONT_MEET_CONDITION_ADDING).into(),
                    &format!("NOT ({})", ck.expression.trim()),
                    &show,
                    true,
                )
                .await,
            );
        }
    }
    // New or changed foreign keys.
    for fk in &edited.foreign_keys {
        if orig
            .foreign_keys
            .iter()
            .find(|x| x.id == fk.id)
            .is_some_and(|x| {
                x.columns == fk.columns
                    && x.ref_table == fk.ref_table
                    && x.ref_columns == fk.ref_columns
                    && x.ref_schema == fk.ref_schema
            })
        {
            continue;
        }
        let names: Option<Vec<String>> = fk.columns.iter().map(|id| name_now(id)).collect();
        let Some(names) = names else { continue };
        if names.len() != fk.ref_columns.len() || fk.ref_table.is_empty() {
            continue;
        }
        let ref_ref = TableRef {
            database: fk
                .ref_schema
                .clone()
                .filter(|_| d == DbKind::Mysql)
                .unwrap_or_else(|| table.database.clone()),
            schema: if d == DbKind::Postgres {
                fk.ref_schema.clone().or_else(|| table.schema.clone())
            } else {
                None
            },
            name: String::new(),
        };
        // A self-reference to a renamed table still has its old name now.
        let ref_name = if fk.ref_table == edited.name {
            orig.name.clone()
        } else {
            fk.ref_table.clone()
        };
        let target = qualified(d, &ref_ref, &ref_name);
        let t = &ctx.table;
        let not_null = names
            .iter()
            .map(|c| format!("{t}.{} IS NOT NULL", q(d, c)))
            .collect::<Vec<_>>()
            .join(" AND ");
        let matches = names
            .iter()
            .zip(&fk.ref_columns)
            .map(|(a, b)| format!("r.{} = {t}.{}", q(d, b), q(d, a)))
            .collect::<Vec<_>>()
            .join(" AND ");
        let cond = format!("{not_null} AND NOT EXISTS (SELECT 1 FROM {target} r WHERE {matches})");
        let mut show = ctx.key_names();
        for n in &names {
            if !show.contains(n) {
                show.push(n.clone());
            }
        }
        let label = if fk.name.is_empty() {
            tr!(DESIGN_FOREIGN_KEY_REF_TABLE, ref_table = fk.ref_table)
        } else {
            tr!(DESIGN_FOREIGN_KEY_NAME, name = fk.name)
        };
        out.push(
            ctx.rows(
                label,
                tr!(DESIGN_NO_MATCHING_ROWS_REF_TABLE, ref_table = fk.ref_table),
                &cond,
                &show,
                d != DbKind::Sqlite,
            )
            .await,
        );
    }
    out.retain(|r| r.count > 0 || r.error.is_some());
    Ok(out)
}
