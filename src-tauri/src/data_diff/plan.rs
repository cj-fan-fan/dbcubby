//! Which tables can be compared and how: the row key both sides share, the columns compared,
//! ignored or left out (and why), each column's category, and the ordered `SELECT` that
//! reads each side.
//!
//! How rows are matched ([`MatchBy`]), in this order:
//! 1. The primary key, or a unique constraint / index on NOT NULL columns, both sides have.
//! 2. Key columns the user picked (tables without such a key).
//! 3. The whole row: rows that are equal in every compared column are the same row, and
//!    repeated rows count (two equal rows in the source, one in the target: one to insert).
//!
//! Tables are paired by name, or by hand (`TableOptions::target`, e.g. `users` → `user_info`);
//! columns likewise (`TableOptions::columns`).

use serde::{Deserialize, Serialize};

use super::value::{classify, key_mode, merge_cats, order_expr, Cat, KeyMode};
use crate::design::model::{AutoKind, Column, TableDesign};
use crate::drivers::{where_clause, DbKind, TableRef};
use crate::error::DbResult;
use crate::schema_diff::model::Snapshot;
use crate::schema_diff::normalize::name_key;
use crate::transfer::sqlgen;

/// A source column paired with a target column of another name.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ColumnPair {
    pub source: String,
    pub target: String,
}

/// Per-table settings chosen by the user.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct TableOptions {
    /// The source table.
    pub name: String,
    /// The target table when it is paired by hand (another name); `None`: the same name.
    pub target: Option<String>,
    /// Columns paired by hand (other names). Other columns pair by name.
    pub columns: Vec<ColumnPair>,
    /// Key columns picked by hand (source names), for tables without a primary key or a
    /// NOT NULL unique key. Empty: such tables are compared by whole rows.
    pub key: Vec<String>,
    /// Columns not compared (and not updated), e.g. `updated_at`.
    pub ignore: Vec<String>,
    /// Condition after `WHERE`, applied to both sides.
    pub filter: Option<String>,
}

/// How the rows of a table are matched.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum MatchBy {
    /// Primary key or NOT NULL unique key.
    Key,
    /// Key columns the user picked.
    Manual,
    /// The whole row (no key): equal rows are the same row, repeats count.
    Row,
}

/// What a comparison covers.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct DataOptions {
    pub tables: Vec<TableOptions>,
    /// `'a '` = `'a'` (off by default).
    pub trim_trailing: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Role {
    Key,
    Compared,
    /// Not compared (ignored by the user) but written when a row is inserted.
    Extra,
}

#[derive(Debug, Clone)]
pub struct ColPlan {
    /// Name in the source and in the target (they may differ in case: MySQL, SQLite).
    pub src: String,
    pub tgt: String,
    pub cat: Cat,
    pub role: Role,
    /// The target column's type as the database writes it (`real`, `jsonb`…).
    pub tgt_type: String,
    /// PostgreSQL `GENERATED ALWAYS AS IDENTITY` in the target: inserts need `OVERRIDING
    /// SYSTEM VALUE`.
    pub identity_always: bool,
    /// PostgreSQL serial / identity in the target: its sequence is moved past the largest
    /// value after inserting.
    pub sequence: bool,
    /// MySQL `ON UPDATE CURRENT_TIMESTAMP` in the target: written explicitly in every UPDATE
    /// so the server does not change it.
    pub on_update: bool,
    pub nullable: bool,
}

/// A foreign key of the target table to another table of the comparison.
#[derive(Debug, Clone)]
pub struct FkEdge {
    /// Child columns (target names).
    pub columns: Vec<String>,
    /// The referenced table (target name).
    pub ref_table: String,
    /// Every child column can be NULL.
    pub nullable: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NotCompared {
    pub column: String,
    pub reason: String,
}

#[derive(Debug, Clone)]
pub struct TablePlan {
    /// Source name (the table's name in the UI) and target name.
    pub name: String,
    pub tgt_name: String,
    /// Key columns first, then compared, then extra columns; rows of both sides are read in
    /// this order.
    pub cols: Vec<ColPlan>,
    /// 0 when rows are matched as a whole ([`MatchBy::Row`]).
    pub key_n: usize,
    pub modes: Vec<KeyMode>,
    pub match_by: MatchBy,
    /// How rows are matched, for people (`主键 (id)`, `整行`…).
    pub match_text: String,
    /// Rows are matched by the source's primary key (not a unique key or one picked by hand).
    pub primary_key: bool,
    pub not_compared: Vec<NotCompared>,
    pub notes: Vec<String>,
    pub src_sql: String,
    pub tgt_sql: String,
    pub filter: Option<String>,
    pub fks: Vec<FkEdge>,
    /// Target-only columns that are NOT NULL without a default: inserting fails.
    pub required_missing: Vec<String>,
    /// MySQL engine of the target table when it cannot roll back (MyISAM…).
    pub non_transactional: Option<String>,
    /// Estimated rows (largest side), for progress.
    pub est_rows: u64,
}

impl TablePlan {
    pub fn key_cols(&self) -> &[ColPlan] {
        &self.cols[..self.key_n]
    }
    /// Indexes of the compared non-key columns.
    pub fn compared(&self) -> impl Iterator<Item = usize> + '_ {
        self.cols
            .iter()
            .enumerate()
            .filter(|(_, c)| c.role == Role::Compared)
            .map(|(i, _)| i)
    }
}

/// A table as the picker lists it.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TableInfo {
    pub name: String,
    /// The target table, when paired by hand with another name.
    pub target: Option<String>,
    /// `None`: can be compared.
    pub reason: Option<String>,
    pub key: Vec<String>,
    /// How rows are matched (`None` when the table cannot be compared).
    pub match_by: Option<MatchBy>,
    pub match_text: String,
    /// Rows are matched by the primary key.
    pub primary_key: bool,
    /// Columns both sides have (source names): the choices for a key picked by hand.
    pub key_choices: Vec<String>,
    /// All columns of each side, for pairing columns by hand.
    pub source_columns: Vec<String>,
    pub target_columns: Vec<String>,
    /// Columns paired by hand.
    pub column_pairs: Vec<ColumnPair>,
    /// Columns that can be ignored (compared by default).
    pub columns: Vec<String>,
    pub not_compared: Vec<NotCompared>,
    pub notes: Vec<String>,
    pub est_rows: u64,
    /// `source` / `target`: the table only exists there.
    pub only_in: Option<&'static str>,
}

pub fn table_ref(snap: &Snapshot, name: &str) -> TableRef {
    TableRef {
        database: snap.database.clone(),
        schema: snap.schema.clone(),
        name: name.to_owned(),
    }
}

/// `"schema"."t"`, `` `db`.`t` ``, `"main"."t"`.
pub fn qualified(kind: DbKind, snap: &Snapshot, name: &str) -> String {
    sqlgen::table_ref(kind, &table_ref(snap, name))
}

fn rows_of(snap: &Snapshot, name: &str) -> u64 {
    snap.rows
        .iter()
        .find(|(n, _)| n == name)
        .map_or(0, |(_, n)| *n)
}

/// Column-name sets that identify a row: the primary key, then unique constraints / indexes
/// on NOT NULL columns only (no expressions, prefixes or conditions), with a label and
/// whether it is the primary key.
fn candidate_keys(kind: DbKind, t: &TableDesign) -> Vec<(Vec<String>, String, bool)> {
    let names = |ids: &[String]| -> Option<Vec<String>> {
        ids.iter()
            .map(|id| t.column(id).map(|c| c.name.clone()))
            .collect()
    };
    let not_null = |ids: &[String]| {
        ids.iter()
            .all(|id| t.column(id).is_some_and(|c| !c.nullable))
    };
    let mut out = Vec::new();
    let label = |what: &str, name: &str| {
        if name.is_empty() {
            what.to_owned()
        } else {
            format!("{what} {name}")
        }
    };
    if let Some(pk) = &t.primary_key {
        if let Some(n) = names(&pk.columns).filter(|n| !n.is_empty()) {
            out.push((n, trs!(DATA_DIFF_PRIMARY_KEY).to_owned(), true));
        }
    }
    for u in &t.uniques {
        if not_null(&u.columns) {
            if let Some(n) = names(&u.columns) {
                out.push((n, label(trs!(DATA_DIFF_UNIQUE_CONSTRAINT), &u.name), false));
            }
        }
    }
    for ix in t
        .indexes
        .iter()
        .filter(|ix| ix.unique && ix.where_clause.is_none())
    {
        let ids: Option<Vec<String>> = ix
            .parts
            .iter()
            .map(|p| {
                if p.expression.is_none() && p.prefix.is_none() {
                    p.column.clone()
                } else {
                    None
                }
            })
            .collect();
        if let Some(ids) = ids.filter(|ids| !ids.is_empty() && not_null(ids)) {
            if let Some(n) = names(&ids) {
                out.push((n, label(trs!(DATA_DIFF_UNIQUE_INDEX), &ix.name), false));
            }
        }
    }
    let _ = kind;
    out
}

fn same_set(kind: DbKind, a: &[String], b: &[String]) -> bool {
    let norm = |v: &[String]| {
        let mut x: Vec<String> = v.iter().map(|s| name_key(kind, s)).collect();
        x.sort();
        x
    };
    a.len() == b.len() && norm(a) == norm(b)
}

fn find<'a>(kind: DbKind, t: &'a TableDesign, name: &str) -> Option<&'a Column> {
    let k = name_key(kind, name);
    t.columns.iter().find(|c| name_key(kind, &c.name) == k)
}

/// Pairs source and target columns: by hand first, then by name (a target column paired by
/// hand is not also taken by name).
struct Columns<'a> {
    kind: DbKind,
    s: &'a TableDesign,
    t: &'a TableDesign,
    pairs: &'a [ColumnPair],
}

impl<'a> Columns<'a> {
    fn tgt(&self, src_name: &str) -> Option<&'a Column> {
        let k = name_key(self.kind, src_name);
        if let Some(p) = self
            .pairs
            .iter()
            .find(|p| name_key(self.kind, &p.source) == k)
        {
            return find(self.kind, self.t, &p.target);
        }
        let c = find(self.kind, self.t, src_name)?;
        let taken = self
            .pairs
            .iter()
            .any(|p| name_key(self.kind, &p.target) == name_key(self.kind, &c.name));
        (!taken).then_some(c)
    }

    /// The source column a target column is paired with.
    fn src_of(&self, tgt_name: &str) -> Option<&'a Column> {
        self.s.columns.iter().find(|sc| {
            self.tgt(&sc.name)
                .is_some_and(|tc| name_key(self.kind, &tc.name) == name_key(self.kind, tgt_name))
        })
    }
}

fn find_table<'a>(kind: DbKind, snap: &'a Snapshot, name: &str) -> Option<&'a TableDesign> {
    snap.tables
        .iter()
        .find(|t| name_key(kind, &t.name) == name_key(kind, name))
}

/// The target table a source table is compared with: paired by hand, or the same name (when
/// no other source table is paired with it by hand).
fn target_of<'a>(
    kind: DbKind,
    tgt: &'a Snapshot,
    name: &str,
    opts: &[TableOptions],
) -> Option<&'a TableDesign> {
    let k = name_key(kind, name);
    if let Some(t) = opts
        .iter()
        .find(|o| name_key(kind, &o.name) == k)
        .and_then(|o| o.target.as_deref())
    {
        return find_table(kind, tgt, t);
    }
    let t = find_table(kind, tgt, name)?;
    let taken = opts.iter().any(|o| {
        name_key(kind, &o.name) != k
            && o.target
                .as_deref()
                .is_some_and(|x| name_key(kind, x) == name_key(kind, &t.name))
    });
    (!taken).then_some(t)
}

/// Every table of both sides: the pairs that can be compared (with the settings in `opts`:
/// tables and columns paired by hand, key columns picked by hand) and why the others cannot.
pub fn list(kind: DbKind, src: &Snapshot, tgt: &Snapshot, opts: &[TableOptions]) -> Vec<TableInfo> {
    let mut out = Vec::new();
    let mut paired: Vec<String> = Vec::new();
    for s in &src.tables {
        let k = name_key(kind, &s.name);
        let o = opts
            .iter()
            .find(|o| name_key(kind, &o.name) == k)
            .cloned()
            .unwrap_or_else(|| TableOptions {
                name: s.name.clone(),
                ..Default::default()
            });
        match target_of(kind, tgt, &s.name, opts) {
            Some(t) => {
                paired.push(name_key(kind, &t.name));
                let by_hand = name_key(kind, &t.name) != k;
                let mut info = only(s, "", rows_of(src, &s.name).max(rows_of(tgt, &t.name)));
                info.only_in = None;
                info.target = by_hand.then(|| t.name.clone());
                info.source_columns = s.columns.iter().map(|c| c.name.clone()).collect();
                info.target_columns = t.columns.iter().map(|c| c.name.clone()).collect();
                let cols = Columns {
                    kind,
                    s,
                    t,
                    pairs: &o.columns,
                };
                info.column_pairs = o
                    .columns
                    .iter()
                    .filter(|p| {
                        find(kind, s, &p.source).is_some() && find(kind, t, &p.target).is_some()
                    })
                    .cloned()
                    .collect();
                info.key_choices = s
                    .columns
                    .iter()
                    .filter(|c| c.generated.is_none() && cols.tgt(&c.name).is_some())
                    .map(|c| c.name.clone())
                    .collect();
                match plan_table(kind, src, tgt, s, t, &o, false) {
                    Ok(p) => {
                        info.reason = None;
                        info.key = p.key_cols().iter().map(|c| c.src.clone()).collect();
                        info.columns = p.cols[p.key_n..].iter().map(|c| c.src.clone()).collect();
                        info.match_by = Some(p.match_by);
                        info.match_text = p.match_text;
                        info.primary_key = p.primary_key;
                        info.not_compared = p.not_compared;
                        info.notes = p.notes;
                    }
                    Err(reason) => info.reason = Some(reason),
                }
                out.push(info);
            }
            None => out.push(only(s, "source", rows_of(src, &s.name))),
        }
    }
    for t in &tgt.tables {
        if !paired.contains(&name_key(kind, &t.name)) {
            let mut info = only(t, "target", rows_of(tgt, &t.name));
            info.target_columns = t.columns.iter().map(|c| c.name.clone()).collect();
            out.push(info);
        }
    }
    out.sort_by_key(|a| a.name.to_lowercase());
    out
}

fn only(t: &TableDesign, side: &'static str, rows: u64) -> TableInfo {
    TableInfo {
        name: t.name.clone(),
        target: None,
        reason: Some(
            match side {
                "source" => trs!(DATA_DIFF_ONLY_SOURCE_CREATE_TABLE_TARGET),
                "target" => trs!(DATA_DIFF_ONLY_TARGET),
                _ => "",
            }
            .into(),
        ),
        key: Vec::new(),
        match_by: None,
        match_text: String::new(),
        primary_key: false,
        key_choices: Vec::new(),
        source_columns: if side == "source" {
            t.columns.iter().map(|c| c.name.clone()).collect()
        } else {
            Vec::new()
        },
        target_columns: Vec::new(),
        column_pairs: Vec::new(),
        columns: Vec::new(),
        not_compared: Vec::new(),
        notes: Vec::new(),
        est_rows: rows,
        only_in: (!side.is_empty()).then_some(side),
    }
}

/// Plans of the tables in `opts`, in that order; tables that cannot be compared come back
/// as `(name, reason)`.
pub fn plan(
    kind: DbKind,
    src: &Snapshot,
    tgt: &Snapshot,
    opts: &DataOptions,
) -> (Vec<TablePlan>, Vec<(String, String)>) {
    let mut plans = Vec::new();
    let mut skipped = Vec::new();
    for o in &opts.tables {
        let s = find_table(kind, src, &o.name);
        let t = target_of(kind, tgt, &o.name, &opts.tables);
        if let Some(t) = t {
            if plans
                .iter()
                .any(|p: &TablePlan| name_key(kind, &p.tgt_name) == name_key(kind, &t.name))
            {
                skipped.push((
                    o.name.clone(),
                    tr!(DATA_DIFF_TARGET_TABLE_NAME_ALREADY_PAIRED, name = t.name),
                ));
                continue;
            }
        }
        match (s, t) {
            (Some(s), Some(t)) => match plan_table(kind, src, tgt, s, t, o, true) {
                Ok(p) => plans.push(p),
                Err(r) => skipped.push((o.name.clone(), r)),
            },
            (None, _) => skipped.push((
                o.name.clone(),
                trs!(DATA_DIFF_SOURCE_HAS_NO_SUCH_TABLE).into(),
            )),
            (_, None) => skipped.push((
                o.name.clone(),
                trs!(DATA_DIFF_TARGET_HAS_NO_SUCH_TABLE).into(),
            )),
        }
    }
    // Foreign keys only count between tables of this comparison.
    let names: Vec<String> = plans.iter().map(|p| name_key(kind, &p.tgt_name)).collect();
    for p in &mut plans {
        p.fks
            .retain(|f| names.contains(&name_key(kind, &f.ref_table)));
    }
    (plans, skipped)
}

fn plan_table(
    kind: DbKind,
    src: &Snapshot,
    tgt: &Snapshot,
    s: &TableDesign,
    t: &TableDesign,
    o: &TableOptions,
    with_sql: bool,
) -> Result<TablePlan, String> {
    let pairs = Columns {
        kind,
        s,
        t,
        pairs: &o.columns,
    };
    let mut notes = Vec::new();
    for p in &o.columns {
        if find(kind, s, &p.source).is_none() || find(kind, t, &p.target).is_none() {
            notes.push(tr!(
                DATA_DIFF_PAIRED_COLUMNS_SOURCE_TARGET_NO,
                source = p.source,
                target = p.target
            ));
        }
    }
    // The row key: the first of the source's keys the target has too (through the column
    // pairs), else key columns picked by hand, else the whole row.
    let sk = candidate_keys(kind, s);
    let tk = candidate_keys(kind, t);
    let to_tgt = |k: &[String]| -> Option<Vec<String>> {
        k.iter()
            .map(|c| pairs.tgt(c).map(|tc| tc.name.clone()))
            .collect()
    };
    let auto = sk.iter().find(|(k, _, _)| {
        to_tgt(k).is_some_and(|mapped| tk.iter().any(|(x, _, _)| same_set(kind, &mapped, x)))
    });
    let primary_key = auto.is_some_and(|(_, _, pk)| *pk);
    let (key, match_by, match_text) = match auto {
        Some((k, label, _)) => (
            k.clone(),
            MatchBy::Key,
            format!("{label} ({})", k.join(", ")),
        ),
        None => {
            let why = if sk.is_empty() || tk.is_empty() {
                let side = match (sk.is_empty(), tk.is_empty()) {
                    (true, true) => trs!(DATA_DIFF_BOTH_SIDES),
                    (true, false) => trs!(DATA_DIFF_SOURCE),
                    _ => trs!(DATA_DIFF_TARGET),
                };
                tr!(DATA_DIFF_SIDE_NO_PRIMARY_KEY_NO, side)
            } else {
                let show = |k: &Vec<String>| format!("({})", k.join(", "));
                tr!(
                    DATA_DIFF_PRIMARY_KEYS_DIFFER_SOURCE_KEY,
                    source_key = show(&sk[0].0),
                    target_key = show(&tk[0].0)
                )
            };
            if o.key.is_empty() {
                notes.push(tr!(DATA_DIFF_WHY_SO_ROWS_MATCHED_WHOLE, why));
                (
                    Vec::new(),
                    MatchBy::Row,
                    trs!(DATA_DIFF_WHOLE_ROW).to_owned(),
                )
            } else {
                notes.push(tr!(DATA_DIFF_WHY_SO_ROWS_MATCHED_KEY, why));
                let text = tr!(DATA_DIFF_KEY_PICKED_KEY, key = o.key.join(", "));
                (o.key.clone(), MatchBy::Manual, text)
            }
        }
    };

    let ignore: Vec<String> = o.ignore.iter().map(|c| name_key(kind, c)).collect();
    let mut not_compared = Vec::new();
    let mut cols = Vec::new();
    let mut modes = Vec::new();
    let col_plan = |sc: &Column, tc: &Column, cat: Cat, role: Role| ColPlan {
        src: sc.name.clone(),
        tgt: tc.name.clone(),
        cat,
        role,
        tgt_type: tc.data_type.clone(),
        identity_always: kind == DbKind::Postgres && tc.auto == Some(AutoKind::IdentityAlways),
        sequence: kind == DbKind::Postgres
            && matches!(
                tc.auto,
                Some(AutoKind::Serial | AutoKind::IdentityAlways | AutoKind::IdentityByDefault)
            ),
        on_update: kind == DbKind::Mysql && tc.on_update.is_some(),
        nullable: tc.nullable,
    };
    for k in &key {
        let (Some(sc), Some(tc)) = (find(kind, s, k), pairs.tgt(k)) else {
            return Err(tr!(DATA_DIFF_KEY_COLUMN_K_ISNT_BOTH, k));
        };
        if match_by == MatchBy::Manual && (sc.generated.is_some() || tc.generated.is_some()) {
            return Err(tr!(DATA_DIFF_KEY_COLUMN_K_GENERATED_COLUMN, k));
        }
        let (a, b) = (classify(kind, sc), classify(kind, tc));
        let mode = key_mode(kind, &a);
        if a != b
            && !(kind == DbKind::Sqlite
                || a.numeric()
                    && b.numeric()
                    && !matches!(a, Cat::Float)
                    && !matches!(b, Cat::Float))
        {
            return Err(tr!(
                DATA_DIFF_KEY_COLUMN_K_HAS_DIFFERENT,
                k,
                data_type = sc.data_type,
                data_type2 = tc.data_type
            ));
        }
        if ignore.contains(&name_key(kind, k)) {
            notes.push(tr!(DATA_DIFF_K_KEY_COLUMN_CANT_IGNORED, k));
        }
        let cat = if a == b { a } else { Cat::Decimal };
        modes.push(mode);
        cols.push(col_plan(sc, tc, cat, Role::Key));
    }
    let key_n = cols.len();
    let mut extra = Vec::new();
    for sc in &s.columns {
        if key
            .iter()
            .any(|k| name_key(kind, k) == name_key(kind, &sc.name))
        {
            continue;
        }
        let Some(tc) = pairs.tgt(&sc.name) else {
            not_compared.push(NotCompared {
                column: sc.name.clone(),
                reason: trs!(DATA_DIFF_ONLY_SOURCE).into(),
            });
            continue;
        };
        if sc.generated.is_some() || tc.generated.is_some() {
            not_compared.push(NotCompared {
                column: sc.name.clone(),
                reason: trs!(DATA_DIFF_GENERATED_COLUMN_COMPUTED_DATABASE_NOT).into(),
            });
            continue;
        }
        let (a, b) = (classify(kind, sc), classify(kind, tc));
        let cat = match merge_cats(&a, &b) {
            Some(c) => c,
            None => {
                notes.push(tr!(
                    DATA_DIFF_NAME_HAS_DIFFERENT_TYPES_TWO,
                    name = sc.name,
                    data_type = sc.data_type,
                    data_type2 = tc.data_type
                ));
                Cat::Other
            }
        };
        if ignore.contains(&name_key(kind, &sc.name)) {
            not_compared.push(NotCompared {
                column: sc.name.clone(),
                reason: trs!(DATA_DIFF_IGNORED_STILL_WRITTEN_WHEN_INSERTING).into(),
            });
            extra.push(col_plan(sc, tc, cat, Role::Extra));
        } else {
            cols.push(col_plan(sc, tc, cat, Role::Compared));
        }
    }
    cols.extend(extra);
    if match_by == MatchBy::Row && !cols.iter().any(|c| c.role == Role::Compared) {
        return Err(trs!(DATA_DIFF_NO_KEY_NO_COMPARABLE_COLUMNS).into());
    }
    let mut required_missing = Vec::new();
    for tc in &t.columns {
        if pairs.src_of(&tc.name).is_none() {
            not_compared.push(NotCompared {
                column: tc.name.clone(),
                reason: trs!(DATA_DIFF_ONLY_TARGET).into(),
            });
            if !tc.nullable && tc.default.is_none() && tc.auto.is_none() && tc.generated.is_none() {
                required_missing.push(tc.name.clone());
            }
        }
    }
    for name in &o.ignore {
        if !s
            .columns
            .iter()
            .any(|c| name_key(kind, &c.name) == name_key(kind, name))
        {
            notes.push(tr!(DATA_DIFF_IGNORED_COLUMN_NAME_ISNT_SOURCE, name));
        }
    }

    let fks = t
        .foreign_keys
        .iter()
        .filter(|f| {
            f.ref_schema
                .as_deref()
                .is_none_or(|rs| Some(rs) == tgt.schema.as_deref())
        })
        .map(|f| FkEdge {
            columns: f
                .columns
                .iter()
                .map(|id| t.column_name(id).to_owned())
                .collect(),
            ref_table: f.ref_table.clone(),
            nullable: f
                .columns
                .iter()
                .all(|id| t.column(id).is_some_and(|c| c.nullable)),
        })
        .collect();
    let non_transactional = if kind == DbKind::Mysql {
        t.options.engine.clone().filter(|e| {
            !matches!(
                e.to_ascii_lowercase().as_str(),
                "innodb" | "ndb" | "ndbcluster"
            )
        })
    } else {
        None
    };

    let filter = o.filter.clone().filter(|f| !f.trim().is_empty());
    let (src_sql, tgt_sql) = if with_sql {
        let w = where_clause(filter.as_deref()).map_err(|e| e.message)?;
        let q = |n: &str| sqlgen::quote(kind, n);
        let select = |snap: &Snapshot, table: &str, tgt_side: bool| {
            let list: Vec<String> = cols
                .iter()
                .map(|c| q(if tgt_side { &c.tgt } else { &c.src }))
                .collect();
            let order: Vec<String> = cols[..key_n]
                .iter()
                .map(|c| order_expr(kind, &c.cat, &q(if tgt_side { &c.tgt } else { &c.src })))
                .collect();
            // Whole rows: no order (the rows are matched by hash, see `run`).
            let order = if order.is_empty() {
                String::new()
            } else {
                format!(" ORDER BY {}", order.join(", "))
            };
            format!(
                "SELECT {} FROM {}{w}{order}",
                list.join(", "),
                qualified(kind, snap, table),
            )
        };
        (select(src, &s.name, false), select(tgt, &t.name, true))
    } else {
        (String::new(), String::new())
    };
    Ok(TablePlan {
        name: s.name.clone(),
        tgt_name: t.name.clone(),
        cols,
        key_n,
        modes,
        match_by,
        match_text,
        primary_key,
        not_compared,
        notes,
        src_sql,
        tgt_sql,
        filter,
        fks,
        required_missing,
        non_transactional,
        est_rows: rows_of(src, &s.name).max(rows_of(tgt, &t.name)),
    })
}

/// Checks the user's per-table conditions (one expression, no `;`).
pub fn check_filters(opts: &DataOptions) -> DbResult<()> {
    for t in &opts.tables {
        where_clause(t.filter.as_deref())
            .map_err(|e| e.with_hint(tr!(DATA_DIFF_CONDITION_TABLE_NAME, name = t.name)))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::design::model::{Generated, Index, IndexPart, PrimaryKey, Unique};

    fn col(id: &str, name: &str, ty: &str, nullable: bool) -> Column {
        Column {
            id: id.into(),
            name: name.into(),
            data_type: ty.into(),
            nullable,
            ..Default::default()
        }
    }

    fn table(name: &str, cols: Vec<Column>, pk: &[&str]) -> TableDesign {
        TableDesign {
            name: name.into(),
            columns: cols,
            primary_key: (!pk.is_empty()).then(|| PrimaryKey {
                columns: pk.iter().map(|s| s.to_string()).collect(),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    fn snap(tables: Vec<TableDesign>) -> Snapshot {
        Snapshot {
            kind: Some(DbKind::Postgres),
            database: "db".into(),
            schema: Some("public".into()),
            tables,
            ..Default::default()
        }
    }

    #[test]
    fn keys_and_columns() {
        let s = table(
            "t",
            vec![
                col("c1", "id", "integer", false),
                col("c2", "name", "text", true),
                col("c3", "updated_at", "timestamptz", true),
                col("c4", "only_src", "text", true),
                {
                    let mut g = col("c5", "g", "integer", true);
                    g.generated = Some(Generated {
                        expression: "id * 2".into(),
                        stored: true,
                    });
                    g
                },
            ],
            &["c1"],
        );
        let t = table(
            "t",
            vec![
                col("c1", "id", "integer", false),
                col("c2", "name", "text", true),
                col("c3", "updated_at", "timestamptz", true),
                col("c9", "only_tgt", "text", false),
                {
                    let mut g = col("c5", "g", "integer", true);
                    g.generated = Some(Generated {
                        expression: "id * 2".into(),
                        stored: true,
                    });
                    g
                },
            ],
            &["c1"],
        );
        let (src, tgt) = (snap(vec![s]), snap(vec![t]));
        let opts = DataOptions {
            tables: vec![TableOptions {
                name: "t".into(),
                ignore: vec!["updated_at".into()],
                filter: Some("id > 5".into()),
                ..Default::default()
            }],
            trim_trailing: false,
        };
        let (plans, skipped) = plan(DbKind::Postgres, &src, &tgt, &opts);
        assert!(skipped.is_empty());
        let p = &plans[0];
        assert_eq!(
            (p.match_by, p.match_text.as_str()),
            (MatchBy::Key, "主键 (id)")
        );
        let names: Vec<(&str, Role)> = p.cols.iter().map(|c| (c.src.as_str(), c.role)).collect();
        assert_eq!(
            names,
            vec![
                ("id", Role::Key),
                ("name", Role::Compared),
                ("updated_at", Role::Extra)
            ]
        );
        let reasons: Vec<&str> = p.not_compared.iter().map(|n| n.column.as_str()).collect();
        assert_eq!(reasons, vec!["updated_at", "only_src", "g", "only_tgt"]);
        assert_eq!(p.required_missing, vec!["only_tgt"]);
        assert_eq!(p.src_sql, "SELECT \"id\", \"name\", \"updated_at\" FROM \"public\".\"t\" WHERE (\nid > 5\n) ORDER BY \"id\"");
    }

    #[test]
    fn tables_that_cannot_be_compared() {
        let no_key = table("a", vec![col("c1", "x", "integer", true)], &[]);
        let k1 = table(
            "b",
            vec![
                col("c1", "x", "integer", false),
                col("c2", "y", "integer", false),
            ],
            &["c1"],
        );
        let k2 = table(
            "b",
            vec![
                col("c1", "x", "integer", false),
                col("c2", "y", "integer", false),
            ],
            &["c2"],
        );
        let src = snap(vec![no_key.clone(), k1]);
        let tgt = snap(vec![no_key, k2]);
        let list = list(DbKind::Postgres, &src, &tgt, &[]);
        // No key: whole rows (1.2.0; before, these could not be compared).
        assert!(list[0].reason.is_none());
        assert_eq!(list[0].match_by, Some(MatchBy::Row));
        assert_eq!(list[0].match_text, "整行");
        assert!(
            list[0].notes[0].starts_with("两边都没有主键，也没有非空的唯一键，按整行配对"),
            "{:?}",
            list[0].notes
        );
        assert_eq!(list[0].key_choices, ["x"]);
        assert_eq!(list[1].match_by, Some(MatchBy::Row));
        assert!(list[1].notes[0].starts_with("两边的主键不一样：源 (x)，目标 (y)"));
        // Key columns picked by hand.
        let o = TableOptions {
            name: "b".into(),
            key: vec!["y".into()],
            ..Default::default()
        };
        let l = super::list(DbKind::Postgres, &src, &tgt, std::slice::from_ref(&o));
        assert_eq!(l[1].match_by, Some(MatchBy::Manual));
        assert_eq!(l[1].key, ["y"]);
        assert_eq!(l[1].match_text, "手动选的键 (y)");
        assert!(!l[1].primary_key);
        // Whole-row plans read without ORDER BY; keyed ones sort.
        let (plans, _) = plan(
            DbKind::Postgres,
            &src,
            &tgt,
            &DataOptions {
                tables: vec![
                    TableOptions {
                        name: "a".into(),
                        ..Default::default()
                    },
                    o,
                ],
                trim_trailing: false,
            },
        );
        assert_eq!(plans[0].key_n, 0);
        assert_eq!(plans[0].src_sql, "SELECT \"x\" FROM \"public\".\"a\"");
        assert_eq!(plans[1].key_n, 1);
        assert!(plans[1].tgt_sql.ends_with("ORDER BY \"y\""));
        // Every column ignored: nothing to match rows by.
        let all = TableOptions {
            name: "a".into(),
            ignore: vec!["x".into()],
            ..Default::default()
        };
        let l = super::list(DbKind::Postgres, &src, &tgt, &[all]);
        assert!(l[0].reason.as_deref().unwrap().contains("没有能比较的列"));
    }

    #[test]
    fn tables_and_columns_paired_by_hand() {
        let users = table(
            "users",
            vec![
                col("c1", "id", "integer", false),
                col("c2", "name", "text", true),
                col("c3", "mail", "text", true),
            ],
            &["c1"],
        );
        let info = table(
            "user_info",
            vec![
                col("c1", "uid", "integer", false),
                col("c2", "name", "text", true),
                col("c3", "email", "text", true),
            ],
            &["c1"],
        );
        let src = snap(vec![users]);
        let tgt = snap(vec![info]);
        // Not paired: one table only on each side.
        let l = list(DbKind::Postgres, &src, &tgt, &[]);
        assert_eq!(
            l.iter().map(|t| t.only_in).collect::<Vec<_>>(),
            [Some("target"), Some("source")]
        );
        assert_eq!(l[0].target_columns, ["uid", "name", "email"]);
        // Paired, columns by hand: the key goes through the column pair.
        let o = TableOptions {
            name: "users".into(),
            target: Some("user_info".into()),
            columns: vec![
                ColumnPair {
                    source: "id".into(),
                    target: "uid".into(),
                },
                ColumnPair {
                    source: "mail".into(),
                    target: "email".into(),
                },
            ],
            ..Default::default()
        };
        let l = list(DbKind::Postgres, &src, &tgt, std::slice::from_ref(&o));
        assert_eq!(l.len(), 1, "{l:#?}");
        assert_eq!(l[0].target.as_deref(), Some("user_info"));
        assert_eq!(l[0].match_by, Some(MatchBy::Key));
        assert_eq!(l[0].match_text, "主键 (id)");
        assert!(l[0].primary_key);
        assert_eq!(l[0].column_pairs.len(), 2);
        let (plans, skipped) = plan(
            DbKind::Postgres,
            &src,
            &tgt,
            &DataOptions {
                tables: vec![o.clone()],
                trim_trailing: false,
            },
        );
        assert!(skipped.is_empty());
        let p = &plans[0];
        assert_eq!(p.tgt_name, "user_info");
        let pairs: Vec<(&str, &str)> = p
            .cols
            .iter()
            .map(|c| (c.src.as_str(), c.tgt.as_str()))
            .collect();
        assert_eq!(pairs, [("id", "uid"), ("name", "name"), ("mail", "email")]);
        assert_eq!(
            p.tgt_sql,
            "SELECT \"uid\", \"name\", \"email\" FROM \"public\".\"user_info\" ORDER BY \"uid\""
        );
        // Without the key pair: no shared key, whole rows over the columns that do pair.
        let o2 = TableOptions {
            columns: vec![],
            ..o.clone()
        };
        let (plans, _) = plan(
            DbKind::Postgres,
            &src,
            &tgt,
            &DataOptions {
                tables: vec![o2],
                trim_trailing: false,
            },
        );
        assert_eq!(plans[0].match_by, MatchBy::Row);
        assert_eq!(
            plans[0]
                .cols
                .iter()
                .map(|c| c.src.as_str())
                .collect::<Vec<_>>(),
            ["name"]
        );
        // A target table taken by hand is not paired again by name.
        let both = snap(vec![
            table("users", vec![col("c1", "id", "integer", false)], &["c1"]),
            table(
                "user_info",
                vec![col("c1", "uid", "integer", false)],
                &["c1"],
            ),
        ]);
        let l = list(
            DbKind::Postgres,
            &both,
            &snap(vec![table(
                "user_info",
                vec![col("c1", "uid", "integer", false)],
                &["c1"],
            )]),
            std::slice::from_ref(&o),
        );
        let ui = l.iter().find(|t| t.name == "user_info").unwrap();
        assert_eq!(ui.only_in, Some("source"));
    }

    #[test]
    fn unique_not_null_key_when_no_primary_key() {
        let mut a = table(
            "u",
            vec![
                col("c1", "code", "text", false),
                col("c2", "v", "text", true),
            ],
            &[],
        );
        a.uniques.push(Unique {
            id: "u1".into(),
            name: "u_code".into(),
            columns: vec!["c1".into()],
        });
        let mut b = table(
            "u",
            vec![
                col("c1", "code", "text", false),
                col("c2", "v", "text", true),
            ],
            &[],
        );
        b.indexes.push(Index {
            id: "i1".into(),
            name: "ix".into(),
            unique: true,
            parts: vec![IndexPart {
                column: Some("c1".into()),
                ..Default::default()
            }],
            ..Default::default()
        });
        let list = list(DbKind::Postgres, &snap(vec![a]), &snap(vec![b]), &[]);
        assert!(list[0].reason.is_none());
        assert_eq!(list[0].key, vec!["code"]);
        // A nullable unique column does not identify rows.
        let mut c = table("n", vec![col("c1", "code", "text", true)], &[]);
        c.uniques.push(Unique {
            id: "u1".into(),
            name: "".into(),
            columns: vec!["c1".into()],
        });
        let l = super::list(
            DbKind::Postgres,
            &snap(vec![c.clone()]),
            &snap(vec![c]),
            &[],
        );
        assert_eq!(l[0].match_by, Some(MatchBy::Row));
    }
}
