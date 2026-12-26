//! The script that makes the target match the source.
//!
//! Every changed table is described as the design it should end up with (the target's own
//! items, ids and spellings wherever they already match, the source's where they differ),
//! and the designer's planner ([`ddl::plan`]) writes the statements — so a sync changes a
//! table exactly the way saving it in the designer would, SQLite rebuilds and MySQL
//! expression defaults included. To order statements across tables, each table goes through
//! the planner in stages:
//!
//! 0. views that are changed, dropped, or (PostgreSQL) read a changed table: dropped;
//! 1. foreign keys that go away or change, and those over columns whose type changes:
//!    dropped;
//! 2. PostgreSQL enum types and sequences: created or changed;
//! 3. tables: created (without foreign keys), changed (without new indexes), dropped;
//! 4. new indexes;
//! 5. foreign keys added;
//! 6. views created;
//! 7. PostgreSQL enum types and sequences dropped.
//!
//! PostgreSQL runs it in one transaction, SQLite too (foreign keys off around it, checked
//! before the commit), MySQL statement by statement.

use std::collections::{HashMap, HashSet};

use serde::Serialize;

use crate::sql_comment::{block, inline};
use crate::design::check::CheckResult;
use crate::design::ddl::{self, DdlStatement, DesignPlan, ExecMode, PlanContext, Role};
use crate::design::model::*;
use crate::design::types;
use crate::drivers::{quote_ident, DbKind, TableRef};
use crate::transfer::sqlgen::string_literal;

use super::compare::{self, compare_tables, object_key, Attr};
use super::model::*;
use super::normalize as n;

pub fn phases() -> [&'static str; 8] {
    [
        trs!(SCHEMA_DIFF_DROP_VIEWS),
        trs!(SCHEMA_DIFF_DROP_FOREIGN_KEYS),
        trs!(SCHEMA_DIFF_ENUM_TYPES_SEQUENCES),
        trs!(SCHEMA_DIFF_CREATE_ALTER_DROP_TABLES),
        trs!(SCHEMA_DIFF_CREATE_INDEXES),
        trs!(SCHEMA_DIFF_ADD_FOREIGN_KEYS),
        trs!(SCHEMA_DIFF_CREATE_VIEWS),
        trs!(SCHEMA_DIFF_DROP_ENUM_TYPES_SEQUENCES),
    ]
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ScriptLine {
    pub sql: String,
    /// `ddl`, `control` (BEGIN, COMMIT, PRAGMA foreign_keys), `step` (SQLite bookkeeping the
    /// app does itself: saving and restoring triggers, checking views and foreign keys).
    pub kind: &'static str,
    pub danger: Option<String>,
    pub note: Option<String>,
    /// Object key the statement belongs to.
    pub object: Option<String>,
    pub phase: Option<u8>,
}

/// Data checks of one changed table (rows a new NOT NULL or unique key would reject…).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TableCheck {
    pub table: String,
    pub object: String,
    pub results: Vec<CheckResult>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Script {
    pub lines: Vec<ScriptLine>,
    /// The whole script as SQL text (for copying, saving, a query tab).
    pub text: String,
    /// Problems that block running it.
    pub errors: Vec<String>,
    pub notes: Vec<String>,
    pub checks: Vec<TableCheck>,
    pub dangerous: bool,
    /// Statements that change something.
    pub statements: usize,
    /// `transaction` or `stepwise` (MySQL).
    pub mode: &'static str,
    #[serde(skip)]
    pub plan: Option<DesignPlan>,
}

/// What a sync does to one table: the target as it is and as it should be.
pub struct TableChange {
    pub key: String,
    pub target: TableDesign,
    pub desired: TableDesign,
}

fn q(d: DbKind, s: &str) -> String {
    quote_ident(s, if d == DbKind::Mysql { '`' } else { '"' })
}

fn qualified(d: DbKind, tgt: &Snapshot, name: &str) -> String {
    match d {
        DbKind::Postgres => format!(
            "{}.{}",
            q(d, tgt.schema.as_deref().unwrap_or("public")),
            q(d, name)
        ),
        DbKind::Mysql => format!("{}.{}", q(d, &tgt.database), q(d, name)),
        _ if tgt.database.is_empty() || tgt.database == "main" => q(d, name),
        _ => format!("{}.{}", q(d, &tgt.database), q(d, name)),
    }
}

fn table_ref(tgt: &Snapshot, name: &str) -> TableRef {
    TableRef {
        database: tgt.database.clone(),
        schema: tgt.schema.clone(),
        name: name.to_owned(),
    }
}

// ---------------------------------------------------------------------------------------
// The desired design of a table
// ---------------------------------------------------------------------------------------

fn take_type(c: &mut Column, sc: &Column) {
    c.data_type = sc.data_type.clone();
    c.length = sc.length.clone();
    c.scale = sc.scale.clone();
    c.array = sc.array;
    c.unsigned = sc.unsigned;
    c.values = sc.values.clone();
}

/// The target table `t` changed to match the source's `s`: ids, names and spellings of the
/// target wherever they already compare equal, so the planner leaves those alone.
pub fn desired(
    d: DbKind,
    opts: &DiffOptions,
    s: &TableDesign,
    t: &TableDesign,
    renames: &[(String, String)],
    rename_names: bool,
    schemas: (Option<&str>, Option<&str>),
) -> TableDesign {
    let cmp = compare_tables(d, opts, s, t, renames, schemas);
    let p = &cmp.pairing;
    let mut out = t.clone();
    let mut ids: HashMap<String, String> = HashMap::new();
    let mut matched: Vec<Column> = Vec::new();
    let mut new_cols: Vec<(usize, Column)> = Vec::new();
    for (si, sc) in s.columns.iter().enumerate() {
        if let Some(&(_, ti)) = p.columns.iter().find(|(a, _)| *a == si) {
            let tc = &t.columns[ti];
            let mut c = tc.clone();
            if n::name_key(d, &sc.name) != n::name_key(d, &tc.name) {
                c.name = sc.name.clone();
            }
            for (attr, _) in compare::column_attrs(d, opts, s, sc, t, tc) {
                match attr {
                    Attr::Type => take_type(&mut c, sc),
                    Attr::Nullable => c.nullable = sc.nullable,
                    Attr::Default => c.default = sc.default.clone(),
                    Attr::Auto => {
                        c.auto = sc.auto;
                        c.default = sc.default.clone();
                    }
                    Attr::Generated => c.generated = sc.generated.clone(),
                    Attr::OnUpdate => c.on_update = sc.on_update.clone(),
                    Attr::Collation => {
                        if d == DbKind::Mysql {
                            c.charset = None;
                            c.collation = n::column_collation(d, s, sc);
                        } else {
                            c.collation = sc.collation.clone();
                        }
                    }
                    Attr::Comment => c.comment = sc.comment.clone(),
                }
            }
            ids.insert(sc.id.clone(), tc.id.clone());
            matched.push(c);
        } else {
            let mut c = sc.clone();
            c.id = format!("new:c:{}", sc.name);
            c.sequence = None;
            ids.insert(sc.id.clone(), c.id.clone());
            new_cols.push((si, c));
        }
    }
    // Column order.
    let source_order = !opts.ignore_column_order && d != DbKind::Postgres;
    let mut columns: Vec<Column> = if source_order {
        let mut all: Vec<(usize, Column)> = new_cols.clone();
        for c in &matched {
            let si = s
                .columns
                .iter()
                .position(|x| ids.get(&x.id) == Some(&c.id))
                .unwrap_or(0);
            all.push((si, c.clone()));
        }
        all.sort_by_key(|(i, _)| *i);
        all.into_iter().map(|(_, c)| c).collect()
    } else {
        // The target's order; new columns after their predecessor in the source (MySQL can
        // place them; PostgreSQL and SQLite add at the end).
        let mut cols: Vec<Column> = t
            .columns
            .iter()
            .filter_map(|tc| matched.iter().find(|c| c.id == tc.id).cloned())
            .collect();
        for (si, c) in new_cols {
            let at = if d == DbKind::Mysql {
                (0..si)
                    .rev()
                    .find_map(|pi| {
                        ids.get(&s.columns[pi].id)
                            .and_then(|id| cols.iter().position(|x| &x.id == id))
                    })
                    .map(|i| i + 1)
                    .unwrap_or(0)
            } else {
                cols.len()
            };
            cols.insert(at, c);
        }
        cols
    };
    let map = |id: &String| ids.get(id).cloned().unwrap_or_else(|| id.clone());

    // Primary key.
    if !p.pk_same {
        out.primary_key = s.primary_key.as_ref().map(|k| PrimaryKey {
            columns: k.columns.iter().map(map).collect(),
            ..k.clone()
        });
    } else if rename_names && d == DbKind::Postgres {
        if let (Some(o), Some(sk)) = (&mut out.primary_key, &s.primary_key) {
            o.name = sk.name.clone();
        }
    }
    // Indexes and constraints: the target's where paired, the source's (re-pointed) otherwise.
    let name_of = |src: &str, tgt: &str| {
        if rename_names {
            src.to_owned()
        } else {
            tgt.to_owned()
        }
    };
    out.indexes = s
        .indexes
        .iter()
        .enumerate()
        .map(|(i, ix)| match p.indexes.iter().find(|(a, _)| *a == i) {
            Some(&(_, j)) => {
                let mut x = t.indexes[j].clone();
                x.name = name_of(&ix.name, &x.name);
                if !opts.ignore_comments && n::comment(&ix.comment) != n::comment(&x.comment) {
                    x.comment = ix.comment.clone();
                }
                x
            }
            None => {
                let mut x = ix.clone();
                x.id = format!("new:i:{i}");
                x.concurrently = false;
                for part in &mut x.parts {
                    part.column = part.column.as_ref().map(map);
                }
                x.include = x.include.iter().map(map).collect();
                x
            }
        })
        .collect();
    out.uniques = s
        .uniques
        .iter()
        .enumerate()
        .map(|(i, u)| match p.uniques.iter().find(|(a, _)| *a == i) {
            Some(&(_, j)) => Unique {
                name: name_of(&u.name, &t.uniques[j].name),
                ..t.uniques[j].clone()
            },
            None => Unique {
                id: format!("new:u:{i}"),
                name: u.name.clone(),
                columns: u.columns.iter().map(map).collect(),
            },
        })
        .collect();
    out.checks = s
        .checks
        .iter()
        .enumerate()
        .map(|(i, ck)| match p.checks.iter().find(|(a, _)| *a == i) {
            Some(&(_, j)) => Check {
                name: name_of(&ck.name, &t.checks[j].name),
                ..t.checks[j].clone()
            },
            None => Check {
                id: format!("new:k:{i}"),
                ..ck.clone()
            },
        })
        .collect();
    let (ss, _) = schemas;
    out.foreign_keys = s
        .foreign_keys
        .iter()
        .enumerate()
        .map(|(i, fk)| match p.fks.iter().find(|(a, _)| *a == i) {
            Some(&(_, j)) => ForeignKey {
                name: name_of(&fk.name, &t.foreign_keys[j].name),
                ..t.foreign_keys[j].clone()
            },
            None => ForeignKey {
                id: format!("new:f:{i}"),
                columns: fk.columns.iter().map(map).collect(),
                ref_schema: fk.ref_schema.clone().filter(|r| Some(r.as_str()) != ss),
                ..fk.clone()
            },
        })
        .collect();
    // Options (AUTO_INCREMENT stays the target's).
    let lower = |v: &Option<String>| {
        v.as_deref()
            .map(|x| x.trim().to_ascii_lowercase())
            .filter(|x| !x.is_empty())
    };
    if d == DbKind::Mysql {
        if lower(&s.options.engine) != lower(&t.options.engine) {
            out.options.engine = s.options.engine.clone();
        }
        let co = |x: &TableDesign| {
            lower(&x.options.collation)
                .or(lower(&x.options.charset))
                .map(|c| n::mysql_collation(&c))
        };
        if !opts.ignore_charset && co(s) != co(t) {
            out.options.charset = s.options.charset.clone();
            out.options.collation = s.options.collation.clone();
        }
    }
    if d == DbKind::Sqlite {
        out.options.strict = s.options.strict;
        out.options.without_rowid = s.options.without_rowid;
    }
    if !opts.ignore_comments && n::comment(&s.comment) != n::comment(&t.comment) {
        out.comment = s.comment.clone();
    }
    // MySQL: a new text column states its collation when the table's default would give it
    // another one.
    if d == DbKind::Mysql && !opts.ignore_charset {
        for c in columns.iter_mut().filter(|c| c.id.starts_with("new:")) {
            let sc = s
                .columns
                .iter()
                .find(|x| x.name == c.name)
                .expect("source column");
            let want = n::column_collation(d, s, sc);
            let mut inherit = c.clone();
            inherit.charset = None;
            inherit.collation = None;
            if n::column_collation(d, &out, &inherit) != want {
                c.charset = None;
                c.collation = want;
            } else if n::column_collation(d, &out, c) != want {
                c.charset = None;
                c.collation = None;
            }
        }
    }
    if source_order || d != DbKind::Postgres {
        // nothing more
    }
    out.columns = std::mem::take(&mut columns);
    out
}

// ---------------------------------------------------------------------------------------
// The script
// ---------------------------------------------------------------------------------------

struct Out {
    d: DbKind,
    lines: Vec<(DdlStatement, Option<String>, Option<u8>)>,
    errors: Vec<String>,
    notes: Vec<String>,
}

impl Out {
    fn push(&mut self, phase: u8, object: &str, s: DdlStatement) {
        self.lines.push((s, Some(object.to_owned()), Some(phase)));
    }

    /// A planner's statements, without its own transaction control.
    fn plan(&mut self, phase: u8, object: &str, table: &str, p: DesignPlan) {
        for e in p.errors {
            self.errors.push(tr!(SCHEMA_DIFF_TABLE_TABLE_E, table, e));
        }
        for mut s in p.statements {
            match s.role {
                Role::Begin | Role::Commit => continue,
                Role::FkOff | Role::FkOn | Role::FkCheck | Role::CheckViews
                    if self.d == DbKind::Sqlite =>
                {
                    continue
                }
                Role::AfterCommit => s.role = Role::Ddl,
                _ => {}
            }
            self.push(phase, object, s);
        }
    }
}

fn ctx(
    d: DbKind,
    src: &Snapshot,
    tgt: &Snapshot,
    t: &TableDesign,
    needs_using: &HashMap<String, Vec<String>>,
    desired: &TableDesign,
) -> PlanContext {
    let mut using = HashMap::new();
    let needs = needs_using.get(&t.name).cloned().unwrap_or_default();
    for id in &needs {
        if let Some(c) = desired.column(id) {
            let from = t
                .column(id)
                .map(|o| q(d, &o.name))
                .unwrap_or_else(|| q(d, &c.name));
            using.insert(id.clone(), format!("{from}::{}", types::render(d, c)));
        }
    }
    let _ = src;
    PlanContext {
        table: table_ref(tgt, &t.name),
        server_version: tgt.server_version.clone(),
        rows: tgt.rows.iter().find(|(k, _)| k == &t.name).map(|(_, r)| *r),
        using,
        needs_using: needs,
        sqlite_fk_enforced: d == DbKind::Sqlite,
        sqlite_triggers: tgt
            .routines
            .iter()
            .filter(|r| r.kind == Some(ObjectKind::Trigger) && r.table.as_deref() == Some(&t.name))
            .map(|r| r.name.clone())
            .collect(),
    }
}

/// The selected tables that change, with their desired designs.
pub fn table_changes(
    src: &Snapshot,
    tgt: &Snapshot,
    opts: &DiffOptions,
    sel: &Selection,
) -> Vec<TableChange> {
    let d = tgt.kind.unwrap_or(DbKind::Postgres);
    let chosen: HashSet<&str> = sel.objects.iter().map(String::as_str).collect();
    let mut out = Vec::new();
    for t in &tgt.tables {
        let key = object_key(ObjectKind::Table, &t.name);
        if !chosen.contains(key.as_str()) {
            continue;
        }
        let Some(s) = src
            .tables
            .iter()
            .find(|x| n::name_key(d, &x.name) == n::name_key(d, &t.name))
        else {
            continue;
        };
        let renames: Vec<(String, String)> = sel
            .renames
            .iter()
            .filter(|r| n::name_key(d, &r.table) == n::name_key(d, &t.name))
            .map(|r| (r.from.clone(), r.to.clone()))
            .collect();
        let rename_names = sel
            .rename_names
            .iter()
            .any(|x| n::name_key(d, x) == n::name_key(d, &t.name));
        let des = desired(
            d,
            opts,
            s,
            t,
            &renames,
            rename_names,
            (src.schema.as_deref(), tgt.schema.as_deref()),
        );
        let mut plain_t = t.clone();
        plain_t.options.auto_increment = None;
        let mut plain_d = des.clone();
        plain_d.options.auto_increment = None;
        if plain_t != plain_d {
            out.push(TableChange {
                key,
                target: t.clone(),
                desired: des,
            });
        }
    }
    out
}

fn view_create(d: DbKind, tgt: &Snapshot, v: &ViewDef) -> Vec<DdlStatement> {
    let name = qualified(d, tgt, &v.name);
    let mut sql = format!(
        "CREATE {}VIEW {name} AS\n{}",
        if v.materialized { "MATERIALIZED " } else { "" },
        v.definition.trim().trim_end_matches(';')
    );
    if let Some(co) = v
        .check_option
        .as_deref()
        .filter(|c| !c.eq_ignore_ascii_case("NONE") && !c.is_empty())
    {
        sql.push_str(&format!("\nWITH {} CHECK OPTION", co.to_ascii_uppercase()));
    }
    let mut out = vec![DdlStatement::ddl(sql)];
    if d == DbKind::Postgres {
        if let Some(c) = n::comment(&v.comment) {
            out.push(DdlStatement::ddl(format!(
                "COMMENT ON {}VIEW {name} IS {}",
                if v.materialized { "MATERIALIZED " } else { "" },
                string_literal(d, &c)
            )));
        }
    }
    out
}

fn view_drop(d: DbKind, tgt: &Snapshot, v: &ViewDef) -> DdlStatement {
    let s = DdlStatement::ddl(format!(
        "DROP {}VIEW {}",
        if v.materialized { "MATERIALIZED " } else { "" },
        qualified(d, tgt, &v.name)
    ));
    if v.materialized {
        s.note(trs!(SCHEMA_DIFF_MATERIALIZED_VIEWS_DATA_WILL_REGENERATED))
    } else {
        s
    }
}

/// Views in an order where each comes after the views it reads.
fn view_order(names: &[String], deps: &[(String, String)]) -> Vec<String> {
    let mut left: Vec<String> = names.to_vec();
    let mut out: Vec<String> = Vec::new();
    while !left.is_empty() {
        let ready = left
            .iter()
            .position(|v| {
                !deps
                    .iter()
                    .any(|(a, b)| a == v && b != v && left.contains(b))
            })
            .unwrap_or(0);
        out.push(left.remove(ready));
    }
    out
}

/// The script for the selected objects. `needs_using`: PostgreSQL columns (target ids by
/// table) whose type change has no automatic cast; `checks`: the data checks of the changed
/// tables, shown with the script.
pub fn build(
    src: &Snapshot,
    tgt: &Snapshot,
    opts: &DiffOptions,
    sel: &Selection,
    needs_using: &HashMap<String, Vec<String>>,
    checks: Vec<TableCheck>,
) -> Script {
    let d = tgt.kind.unwrap_or(DbKind::Postgres);
    let diffs = compare::compare(src, tgt, opts, &sel.renames);
    let chosen: HashSet<&str> = sel.objects.iter().map(String::as_str).collect();
    let picked = |kind: ObjectKind, status: Status| -> Vec<&ObjectDiff> {
        diffs
            .iter()
            .filter(|o| {
                o.kind == kind
                    && o.status == status
                    && o.syncable
                    && chosen.contains(o.key.as_str())
            })
            .collect()
    };
    let mut o = Out {
        d,
        lines: Vec::new(),
        errors: Vec::new(),
        notes: Vec::new(),
    };
    let find_t = |name: &str| tgt.tables.iter().find(|x| x.name == name);
    let find_s = |name: &str| src.tables.iter().find(|x| x.name == name);

    let changes = table_changes(src, tgt, opts, sel);
    let new_tables: Vec<&TableDesign> = picked(ObjectKind::Table, Status::OnlySource)
        .iter()
        .filter_map(|x| find_s(&x.name))
        .collect();
    let dropped: Vec<&TableDesign> = picked(ObjectKind::Table, Status::OnlyTarget)
        .iter()
        .filter_map(|x| find_t(&x.name))
        .collect();
    let dropped_names: HashSet<String> = dropped.iter().map(|t| n::name_key(d, &t.name)).collect();

    // Columns whose type changes, primary keys that change: foreign keys over them go and
    // come back.
    let mut retyped: HashSet<(String, String)> = HashSet::new();
    let mut pk_changed: HashSet<String> = HashSet::new();
    for c in &changes {
        for dc in &c.desired.columns {
            if let Some(tc) = c.target.column(&dc.id) {
                if types::render(d, tc) != types::render(d, dc) {
                    retyped.insert((n::name_key(d, &c.target.name), n::name_key(d, &tc.name)));
                }
            }
        }
        if c.target.pk_columns() != c.desired.pk_columns() {
            pk_changed.insert(n::name_key(d, &c.target.name));
        }
    }

    // Stage designs for every target table: s1 (foreign keys dropped), s2, s3, D.
    struct Stages {
        key: String,
        t: TableDesign,
        s1: TableDesign,
        s2: TableDesign,
        s3: TableDesign,
        d: TableDesign,
        changed: bool,
    }
    let mut stages: Vec<Stages> = Vec::new();
    for t in &tgt.tables {
        if dropped_names.contains(&n::name_key(d, &t.name)) {
            continue;
        }
        let change = changes.iter().find(|c| c.target.name == t.name);
        let mut des = change
            .map(|c| c.desired.clone())
            .unwrap_or_else(|| t.clone());
        let tkey = n::name_key(d, &t.name);
        let affected = |fk: &ForeignKey| {
            fk.columns
                .iter()
                .any(|id| retyped.contains(&(tkey.clone(), n::name_key(d, t.column_name(id)))))
                || fk
                    .ref_columns
                    .iter()
                    .any(|c| retyped.contains(&(n::name_key(d, &fk.ref_table), n::name_key(d, c))))
                || (pk_changed.contains(&n::name_key(d, &fk.ref_table))
                    && n::name_key(d, &fk.ref_table) != tkey)
        };
        let mut s1 = t.clone();
        s1.foreign_keys
            .retain(|fk| des.foreign_keys.iter().any(|x| x.id == fk.id) && !affected(fk));
        for fk in &mut des.foreign_keys {
            if !s1.foreign_keys.iter().any(|x| x.id == fk.id) && !fk.id.starts_with("new:") {
                fk.id = format!("new:{}", fk.id);
            }
        }
        if change.is_none() && s1.foreign_keys.len() == t.foreign_keys.len() {
            continue;
        }
        let mut s2 = des.clone();
        s2.foreign_keys = s1.foreign_keys.clone();
        s2.indexes.retain(|ix| !ix.id.starts_with("new:"));
        let mut s3 = s2.clone();
        s3.indexes = des.indexes.clone();
        stages.push(Stages {
            key: object_key(ObjectKind::Table, &t.name),
            t: t.clone(),
            s1,
            s2,
            s3,
            d: des,
            changed: change.is_some(),
        });
    }

    // 0: views to drop (and, PostgreSQL, those reading what changes).
    let mut drop_views: Vec<String> = Vec::new();
    for v in picked(ObjectKind::View, Status::Different)
        .iter()
        .chain(picked(ObjectKind::View, Status::OnlyTarget).iter())
    {
        if let Some(tv) = tgt
            .views
            .iter()
            .find(|x| n::name_key(d, &x.name) == n::name_key(d, &v.name))
        {
            drop_views.push(tv.name.clone());
        }
    }
    let mut touched: HashSet<String> = HashSet::new();
    if d == DbKind::Postgres {
        touched.extend(
            stages
                .iter()
                .filter(|s| s.changed)
                .map(|s| s.t.name.clone()),
        );
        touched.extend(dropped.iter().map(|t| t.name.clone()));
    }
    touched.extend(drop_views.iter().cloned());
    loop {
        let more: Vec<String> = tgt
            .view_deps
            .iter()
            .filter(|(v, dep)| touched.contains(dep) && !touched.contains(v))
            .map(|(v, _)| v.clone())
            .collect();
        if more.is_empty() {
            break;
        }
        for v in more {
            touched.insert(v.clone());
            if !drop_views.contains(&v) {
                drop_views.push(v);
            }
        }
    }
    let drop_views: Vec<String> = view_order(&drop_views, &tgt.view_deps)
        .into_iter()
        .rev()
        .collect();
    let dropped_views: HashSet<String> = picked(ObjectKind::View, Status::OnlyTarget)
        .iter()
        .map(|v| v.name.clone())
        .collect();
    for name in &drop_views {
        if let Some(v) = tgt.views.iter().find(|x| &x.name == name) {
            let mut s = view_drop(d, tgt, v);
            if !dropped_views.contains(name)
                && !picked(ObjectKind::View, Status::Different)
                    .iter()
                    .any(|x| &x.name == name)
            {
                s = s.note(trs!(SCHEMA_DIFF_DEPENDS_TABLE_BEING_CHANGED_RE));
            }
            o.push(0, &object_key(ObjectKind::View, name), s);
        }
    }

    let sqlite = d == DbKind::Sqlite;
    let ctx_of = |t: &TableDesign, des: &TableDesign| ctx(d, src, tgt, t, needs_using, des);
    // 1: foreign keys dropped.
    if !sqlite {
        for st in &stages {
            let p = ddl::plan(d, &ctx_of(&st.t, &st.d), Some(&st.t), &st.s1);
            o.plan(1, &st.key, &st.t.name, p);
        }
    }
    // 2: enum types and sequences.
    if d == DbKind::Postgres {
        for e in picked(ObjectKind::Enum, Status::OnlySource) {
            if let Some(se) = src.enums.iter().find(|x| x.name == e.name) {
                o.push(
                    2,
                    &e.key,
                    DdlStatement::ddl(format!(
                        "CREATE TYPE {} AS ENUM ({})",
                        qualified(d, tgt, &se.name),
                        se.labels
                            .iter()
                            .map(|l| string_literal(d, l))
                            .collect::<Vec<_>>()
                            .join(", ")
                    )),
                );
            }
        }
        for e in picked(ObjectKind::Enum, Status::Different) {
            let (Some(se), Some(te)) = (
                src.enums.iter().find(|x| x.name == e.name),
                tgt.enums.iter().find(|x| x.name == e.name),
            ) else {
                continue;
            };
            let common: Vec<&String> = se.labels.iter().filter(|l| te.labels.contains(l)).collect();
            if te.labels.iter().any(|l| !se.labels.contains(l))
                || common != te.labels.iter().collect::<Vec<_>>()
            {
                o.errors.push(tr!(
                    SCHEMA_DIFF_ENUM_TYPE_NAME_TARGETS_VALUES,
                    name = e.name
                ));
                continue;
            }
            for (i, l) in se.labels.iter().enumerate() {
                if te.labels.contains(l) {
                    continue;
                }
                let place = match se.labels[i + 1..].iter().find(|x| te.labels.contains(x)) {
                    Some(next) => format!(" BEFORE {}", string_literal(d, next)),
                    None => match se.labels[..i]
                        .iter()
                        .rev()
                        .find(|x| te.labels.contains(x) || se.labels[..i].contains(x))
                    {
                        Some(prev) => format!(" AFTER {}", string_literal(d, prev)),
                        None => String::new(),
                    },
                };
                o.push(
                    2,
                    &e.key,
                    DdlStatement::ddl(format!(
                        "ALTER TYPE {} ADD VALUE {}{place}",
                        qualified(d, tgt, &e.name),
                        string_literal(d, l)
                    )),
                );
            }
        }
        let seq_opts = |s: &SequenceDef| {
            format!(
                "AS {} INCREMENT BY {} MINVALUE {} MAXVALUE {} START WITH {} CACHE {} {}",
                s.data_type,
                s.increment,
                s.min,
                s.max,
                s.start,
                s.cache,
                if s.cycle { "CYCLE" } else { "NO CYCLE" }
            )
        };
        for x in picked(ObjectKind::Sequence, Status::OnlySource) {
            if let Some(s) = src.sequences.iter().find(|y| y.name == x.name) {
                o.push(
                    2,
                    &x.key,
                    DdlStatement::ddl(format!(
                        "CREATE SEQUENCE {} {}",
                        qualified(d, tgt, &s.name),
                        seq_opts(s)
                    )),
                );
            }
        }
        for x in picked(ObjectKind::Sequence, Status::Different) {
            if let Some(s) = src.sequences.iter().find(|y| y.name == x.name) {
                o.push(
                    2,
                    &x.key,
                    DdlStatement::ddl(format!(
                        "ALTER SEQUENCE {} {}",
                        qualified(d, tgt, &s.name),
                        seq_opts(s)
                    ))
                    .note(trs!(SCHEMA_DIFF_DOESNT_CHANGE_CURRENT_VALUE)),
                );
            }
        }
    }
    // 3: tables.
    for t in &new_tables {
        let key = object_key(ObjectKind::Table, &t.name);
        let mut plain = (*t).clone();
        plain.options.auto_increment = None;
        if !sqlite {
            plain.foreign_keys.clear();
        }
        let stmts = ddl::create_statements(d, &table_ref(tgt, &t.name), &plain, None);
        let k = if d == DbKind::Mysql {
            0
        } else {
            plain.indexes.len()
        };
        let split = stmts.len() - k;
        for (i, s) in stmts.into_iter().enumerate() {
            o.push(if i < split { 3 } else { 4 }, &key, s);
        }
    }
    for st in stages.iter().filter(|s| s.changed) {
        let (from, to, phase_to) = if sqlite {
            (&st.t, &st.d, 3)
        } else {
            (&st.s1, &st.s2, 3)
        };
        let p = ddl::plan(d, &ctx_of(&st.t, &st.d), Some(from), to);
        o.plan(phase_to, &st.key, &st.t.name, p);
    }
    for t in &dropped {
        let rows = tgt.rows.iter().find(|(k, _)| k == &t.name).map(|(_, r)| *r);
        let why = match rows {
            Some(0) => tr!(SCHEMA_DIFF_DROP_TABLE_NAME_TABLE_EMPTY, name = t.name),
            Some(r) if r > 1_000_000 => tr!(SCHEMA_DIFF_DROP_TABLE_NAME_MORE_THAN, name = t.name),
            Some(r) => tr!(SCHEMA_DIFF_DROP_TABLE_NAME_R_ROWS, name = t.name, r),
            None => tr!(SCHEMA_DIFF_DROP_TABLE_NAME_ALL_DATA, name = t.name),
        };
        o.push(
            3,
            &object_key(ObjectKind::Table, &t.name),
            DdlStatement::ddl(format!("DROP TABLE {}", qualified(d, tgt, &t.name))).danger(why),
        );
    }
    // 4, 5: new indexes, then foreign keys.
    if !sqlite {
        for st in stages.iter().filter(|s| s.changed) {
            let p = ddl::plan(d, &ctx_of(&st.t, &st.d), Some(&st.s2), &st.s3);
            o.plan(4, &st.key, &st.t.name, p);
        }
        for st in &stages {
            let p = ddl::plan(d, &ctx_of(&st.t, &st.d), Some(&st.s3), &st.d);
            o.plan(5, &st.key, &st.t.name, p);
        }
        for t in &new_tables {
            if t.foreign_keys.is_empty() {
                continue;
            }
            let mut without = (*t).clone();
            without.foreign_keys.clear();
            let mut with = (*t).clone();
            for fk in &mut with.foreign_keys {
                fk.id = format!("new:{}", fk.id);
            }
            let p = ddl::plan(d, &ctx_of(&without, &with), Some(&without), &with);
            o.plan(5, &object_key(ObjectKind::Table, &t.name), &t.name, p);
        }
    }
    // 6: views (created, changed, and the ones dropped above for a table's sake).
    let mut create: Vec<(String, ViewDef, String)> = Vec::new();
    for v in picked(ObjectKind::View, Status::OnlySource)
        .iter()
        .chain(picked(ObjectKind::View, Status::Different).iter())
    {
        if let Some(sv) = src.views.iter().find(|x| x.name == v.name) {
            create.push((sv.name.clone(), sv.clone(), v.key.clone()));
        }
    }
    for name in &drop_views {
        if dropped_views.contains(name) || create.iter().any(|(n2, _, _)| n2 == name) {
            continue;
        }
        if let Some(tv) = tgt.views.iter().find(|x| &x.name == name) {
            create.push((name.clone(), tv.clone(), object_key(ObjectKind::View, name)));
        }
    }
    let mut deps = src.view_deps.clone();
    deps.extend(tgt.view_deps.iter().cloned());
    for name in view_order(
        &create.iter().map(|x| x.0.clone()).collect::<Vec<_>>(),
        &deps,
    ) {
        let (_, v, key) = create.iter().find(|x| x.0 == name).expect("view");
        for s in view_create(d, tgt, v) {
            o.push(6, key, s);
        }
    }
    // 7: enum types and sequences dropped.
    if d == DbKind::Postgres {
        for x in picked(ObjectKind::Sequence, Status::OnlyTarget) {
            o.push(
                7,
                &x.key,
                DdlStatement::ddl(format!("DROP SEQUENCE {}", qualified(d, tgt, &x.name)))
                    .danger(tr!(SCHEMA_DIFF_DROP_SEQUENCE_NAME, name = x.name)),
            );
        }
        for x in picked(ObjectKind::Enum, Status::OnlyTarget) {
            o.push(
                7,
                &x.key,
                DdlStatement::ddl(format!("DROP TYPE {}", qualified(d, tgt, &x.name)))
                    .danger(tr!(SCHEMA_DIFF_DROP_ENUM_TYPE_NAME, name = x.name)),
            );
        }
    }
    finish(d, src, tgt, o, checks)
}

/// Wraps the statements for the dialect and writes the text.
fn finish(
    d: DbKind,
    _src: &Snapshot,
    tgt: &Snapshot,
    mut o: Out,
    checks: Vec<TableCheck>,
) -> Script {
    let ddl_count = o.lines.len();
    let mut lines = std::mem::take(&mut o.lines);
    let mode;
    if ddl_count > 0 {
        match d {
            DbKind::Postgres => {
                mode = ExecMode::Transaction;
                lines.insert(0, (DdlStatement::role("BEGIN", Role::Begin), None, None));
                let sp = format!(
                    "SET LOCAL search_path TO {}",
                    q(d, tgt.schema.as_deref().unwrap_or("public"))
                );
                lines.insert(1, (DdlStatement::ddl(crate::plain_strings::PG_LOCAL.to_owned()).note(trs!(SCHEMA_DIFF_STRINGS_MEAN_SAME)), None, None));
                lines.insert(
                    2,
                    (
                        DdlStatement::ddl(sp)
                            .note(trs!(SCHEMA_DIFF_MAKE_OBJECTS_WITHOUT_SCHEMA_NAME)),
                        None,
                        None,
                    ),
                );
                lines.push((DdlStatement::role("COMMIT", Role::Commit), None, None));
                o.notes
                    .push(trs!(SCHEMA_DIFF_WHOLE_SCRIPT_RUNS_ONE_TRANSACTION_IF).into());
            }
            DbKind::Sqlite => {
                mode = ExecMode::Transaction;
                let mut head = vec![
                    (
                        DdlStatement::role("PRAGMA foreign_keys = OFF", Role::FkOff),
                        None,
                        None,
                    ),
                    (DdlStatement::role("BEGIN", Role::Begin), None, None),
                    (
                        DdlStatement {
                            table: Some(String::new()),
                            ..DdlStatement::role(
                                trs!(SCHEMA_DIFF_NOTE_EXISTING_FOREIGN_KEY_PROBLEMS),
                                Role::SaveState,
                            )
                        },
                        None,
                        None,
                    ),
                ];
                head.append(&mut lines);
                lines = head;
                lines.push((
                    DdlStatement::role(
                        trs!(SCHEMA_DIFF_CHECK_ALL_VIEWS_STILL_WORK),
                        Role::CheckViews,
                    ),
                    None,
                    None,
                ));
                lines.push((
                    DdlStatement::role("PRAGMA foreign_key_check", Role::FkCheck),
                    None,
                    None,
                ));
                lines.push((DdlStatement::role("COMMIT", Role::Commit), None, None));
                lines.push((
                    DdlStatement::role("PRAGMA foreign_keys = ON", Role::FkOn),
                    None,
                    None,
                ));
                o.notes
                    .push(trs!(SCHEMA_DIFF_WHOLE_SCRIPT_RUNS_ONE_TRANSACTION).into());
            }
            _ => {
                mode = ExecMode::Stepwise;
                o.notes
                    .push(trs!(SCHEMA_DIFF_MYSQL_DDL_COMMITS_IMPLICITLY_CANT).into());
            }
        }
    } else {
        mode = if d == DbKind::Mysql {
            ExecMode::Stepwise
        } else {
            ExecMode::Transaction
        };
    }
    // Rows found by the data checks make the statement that touches the checked item risky:
    // mark the first one of that table naming it (a rename only moves the name, so not that one).
    for c in &checks {
        for r in c
            .results
            .iter()
            .filter(|r| r.count > 0 && r.error.is_none())
        {
            let Some(name) = r.subject.rsplit(' ').next().filter(|n| !n.is_empty()) else {
                continue;
            };
            let quoted = q(d, name);
            let why = tr!(
                SCHEMA_DIFF_SUBJECT_COUNT_ROWS_PROBLEM,
                subject = r.subject,
                count = r.count,
                problem = r.problem
            );
            let hit = lines.iter_mut().find(|(s, obj, _)| {
                obj.as_deref() == Some(c.object.as_str())
                    && s.role == Role::Ddl
                    && s.sql.contains(&quoted)
                    && !s.sql.contains(" RENAME ")
            });
            if let Some((s, _, _)) = hit {
                s.danger = Some(match s.danger.take() {
                    Some(w) => tr!(SCHEMA_DIFF_W_WHY, w, why),
                    None => why,
                });
            }
        }
    }
    let mut text = String::new();
    let header = match d {
        DbKind::Postgres => tr!(
            SCHEMA_DIFF_SCHEMA_SYNC_MAKE_DATABASE_SCHEMA,
            database = inline(&tgt.database),
            schema = inline(tgt.schema.as_deref().unwrap_or("public"))
        ),
        _ => tr!(
            SCHEMA_DIFF_SCHEMA_SYNC_MAKE_DATABASE_MATCH,
            database = inline(&tgt.database)
        ),
    };
    text.push_str(&header);
    text.push('\n');
    if d == DbKind::Mysql && ddl_count > 0 {
        text.push_str(&format!("{};\nUSE {};\n", crate::plain_strings::MYSQL, q(d, &tgt.database)));
    }
    let mut phase: Option<u8> = None;
    for (s, _, ph) in &lines {
        if ph.is_some() && *ph != phase {
            phase = *ph;
            let at = phase.unwrap_or(0);
            text.push_str(&format!("\n{}\n", block(&format!("{at}. {}", phases()[at as usize]))));
        }
        if let Some(why) = &s.danger {
            text.push_str(&block(&format!("⚠ {}", inline(why))));
            text.push('\n');
        }
        match s.role {
            Role::SaveState => {
                if s.table.as_deref().is_some_and(|t| !t.is_empty()) {
                    text.push_str(&format!("{}\n", s.sql));
                }
            }
            Role::RestoreState => {
                let table = s.table.clone().unwrap_or_default();
                let trig: Vec<&RoutineDef> = tgt
                    .routines
                    .iter()
                    .filter(|r| {
                        r.kind == Some(ObjectKind::Trigger)
                            && r.table.as_deref() == Some(table.as_str())
                    })
                    .collect();
                if trig.is_empty() {
                    text.push_str(&tr!(SCHEMA_DIFF_TABLE_HAS_NO_TRIGGERS_REBUILD, table = inline(&table)));
                }
                for r in trig {
                    text.push_str(&format!("{};\n", r.definition.trim().trim_end_matches(';')));
                }
            }
            Role::CheckViews => text.push_str(&format!("{}\n", s.sql)),
            _ => text.push_str(&format!("{};\n", s.sql.trim_end_matches(';'))),
        }
    }
    let dangerous = lines.iter().any(|(s, _, _)| s.danger.is_some())
        || checks.iter().any(|c| c.results.iter().any(|r| r.count > 0));
    let statements: Vec<DdlStatement> = lines.iter().map(|(s, _, _)| s.clone()).collect();
    let out_lines = lines
        .into_iter()
        .map(|(s, object, phase)| ScriptLine {
            kind: match s.role {
                Role::Ddl | Role::RebuildRename | Role::AfterCommit => "ddl",
                Role::Begin | Role::Commit | Role::FkOff | Role::FkOn => "control",
                _ => "step",
            },
            sql: s.sql,
            danger: s.danger,
            note: s.note,
            object,
            phase,
        })
        .collect();
    let plan = DesignPlan {
        statements,
        changes: Vec::new(),
        notes: o.notes.clone(),
        // Only for running; the schema-diff view shows `Script::notes` itself.
        note_kinds: vec![crate::design::ddl::NoteKind::Info; o.notes.len()],
        errors: o.errors.clone(),
        needs_using: Vec::new(),
        mode,
        create: false,
        dangerous,
    };
    let count = plan.ddl_count();
    Script {
        lines: out_lines,
        text,
        errors: o.errors,
        notes: o.notes,
        checks,
        dangerous,
        statements: count,
        mode: if mode == ExecMode::Stepwise {
            "stepwise"
        } else {
            "transaction"
        },
        plan: Some(plan),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema_diff::compare::tests::{col, snap, table};

    fn sel(keys: &[&str]) -> Selection {
        Selection {
            objects: keys.iter().map(|s| s.to_string()).collect(),
            ..Default::default()
        }
    }

    fn script(src: &Snapshot, tgt: &Snapshot, s: &Selection) -> Script {
        build(
            src,
            tgt,
            &DiffOptions::default(),
            s,
            &HashMap::new(),
            Vec::new(),
        )
    }

    fn ddl_lines(s: &Script) -> Vec<String> {
        s.lines
            .iter()
            .filter(|l| l.kind == "ddl")
            .map(|l| l.sql.clone())
            .collect()
    }

    fn fk(name: &str, col: &str, ref_table: &str) -> ForeignKey {
        ForeignKey {
            id: name.into(),
            name: name.into(),
            columns: vec![col.into()],
            ref_table: ref_table.into(),
            ref_columns: vec!["id".into()],
            ..Default::default()
        }
    }

    #[test]
    fn nothing_selected_nothing_to_do() {
        let t = snap(DbKind::Postgres, vec![table("a", vec![col("id", "int")])]);
        let s = script(&t, &t, &sel(&["table:a"]));
        assert_eq!(s.statements, 0);
        assert!(s.lines.is_empty());
    }

    #[test]
    fn order_with_foreign_keys_and_views() {
        let d = DbKind::Postgres;
        // Source: parent.id becomes bigint; child gets a new FK and index; a view reads child.
        let mut parent_s = table("parent", vec![col("id", "bigint")]);
        parent_s.primary_key.as_mut().unwrap().name = Some("parent_pkey".into());
        let mut child_s = table("child", vec![col("id", "int"), col("pid", "bigint")]);
        child_s.foreign_keys = vec![fk("child_pid_fkey", "pid", "parent")];
        child_s.indexes = vec![Index {
            id: "i1".into(),
            name: "child_pid_idx".into(),
            parts: vec![IndexPart {
                column: Some("pid".into()),
                ..Default::default()
            }],
            ..Default::default()
        }];
        let parent_t = table("parent", vec![col("id", "int")]);
        let mut child_t = table("child", vec![col("id", "int"), col("pid", "int")]);
        child_t.foreign_keys = vec![fk("child_pid_fkey", "pid", "parent")];
        let mut src = snap(d, vec![parent_s, child_s]);
        let mut tgt = snap(d, vec![parent_t, child_t]);
        let v = ViewDef {
            name: "v".into(),
            definition: "SELECT pid FROM child".into(),
            ..Default::default()
        };
        src.views = vec![v.clone()];
        tgt.views = vec![v];
        tgt.view_deps = vec![("v".into(), "child".into())];
        let s = script(&src, &tgt, &sel(&["table:parent", "table:child"]));
        assert!(s.errors.is_empty(), "{:?}", s.errors);
        let l = ddl_lines(&s);
        let pos = |needle: &str| {
            l.iter()
                .position(|x| x.contains(needle))
                .unwrap_or_else(|| panic!("{needle} in {l:#?}"))
        };
        assert!(pos("DROP VIEW") < pos("DROP CONSTRAINT \"child_pid_fkey\""));
        assert!(
            pos("DROP CONSTRAINT \"child_pid_fkey\"")
                < pos("\"parent\" ALTER COLUMN \"id\" TYPE bigint")
        );
        assert!(pos("ALTER COLUMN \"pid\" TYPE bigint") < pos("CREATE INDEX"));
        assert!(pos("CREATE INDEX") < pos("ADD CONSTRAINT \"child_pid_fkey\""));
        assert!(pos("ADD CONSTRAINT \"child_pid_fkey\"") < pos("CREATE VIEW"));
        assert_eq!(s.lines.first().unwrap().sql, "BEGIN");
        assert_eq!(s.lines.last().unwrap().sql, "COMMIT");
        assert!(s.text.contains("SET LOCAL search_path"));
    }

    #[test]
    fn new_tables_get_foreign_keys_last_and_views_in_order() {
        let d = DbKind::Mysql;
        let mut b = table("b", vec![col("id", "int"), col("aid", "int")]);
        b.foreign_keys = vec![fk("fk_b_a", "aid", "a")];
        let mut src = snap(d, vec![table("a", vec![col("id", "int")]), b]);
        src.views = vec![
            ViewDef {
                name: "v2".into(),
                definition: "select * from v1".into(),
                ..Default::default()
            },
            ViewDef {
                name: "v1".into(),
                definition: "select * from b".into(),
                ..Default::default()
            },
        ];
        src.view_deps = vec![("v2".into(), "v1".into()), ("v1".into(), "b".into())];
        let tgt = snap(d, vec![]);
        let s = script(
            &src,
            &tgt,
            &sel(&["table:a", "table:b", "view:v1", "view:v2"]),
        );
        let l = ddl_lines(&s);
        let pos = |needle: &str| {
            l.iter()
                .position(|x| x.contains(needle))
                .unwrap_or_else(|| panic!("{needle} in {l:#?}"))
        };
        assert!(pos("CREATE TABLE `db`.`b`") < pos("FOREIGN KEY"));
        assert!(pos("CREATE TABLE `db`.`a`") < pos("FOREIGN KEY"));
        assert!(pos("FOREIGN KEY") < pos("VIEW `db`.`v1`"));
        assert!(pos("VIEW `db`.`v1`") < pos("VIEW `db`.`v2`"));
        assert_eq!(s.mode, "stepwise");
        assert!(!l.iter().any(|x| x == "BEGIN"));
    }

    #[test]
    fn risky_changes_are_marked() {
        let d = DbKind::Postgres;
        let src = snap(
            d,
            vec![table(
                "t",
                vec![
                    col("id", "int"),
                    col("s", "varchar(10)"),
                    col("n", "numeric(10,1)"),
                ],
            )],
        );
        let tgt = snap(
            d,
            vec![
                table(
                    "t",
                    vec![
                        col("id", "int"),
                        col("s", "varchar(20)"),
                        col("n", "numeric(10,2)"),
                        col("old", "text"),
                    ],
                ),
                table("gone", vec![col("id", "int")]),
            ],
        );
        let s = script(&src, &tgt, &sel(&["table:t", "table:gone"]));
        let danger: Vec<(&str, &str)> = s
            .lines
            .iter()
            .filter_map(|l| l.danger.as_deref().map(|dg| (l.sql.as_str(), dg)))
            .collect();
        assert!(
            danger
                .iter()
                .any(|(sql, _)| sql.contains("DROP COLUMN \"old\"")),
            "{danger:#?}"
        );
        assert!(danger
            .iter()
            .any(|(sql, _)| sql.contains("\"s\" TYPE varchar(10)")));
        assert!(danger
            .iter()
            .any(|(sql, _)| sql.contains("\"n\" TYPE numeric(10,1)")));
        assert!(danger.iter().any(|(sql, _)| sql.starts_with("DROP TABLE")));
        assert!(s.dangerous);
        // Unselected: untouched.
        let s = script(&src, &tgt, &sel(&["table:t"]));
        assert!(!ddl_lines(&s).iter().any(|x| x.starts_with("DROP TABLE")));
    }

    #[test]
    fn marked_rename_writes_rename() {
        for d in [DbKind::Postgres, DbKind::Mysql, DbKind::Sqlite] {
            let src = snap(
                d,
                vec![table("t", vec![col("id", "int"), col("full_name", "text")])],
            );
            let tgt = snap(
                d,
                vec![table("t", vec![col("id", "int"), col("name", "text")])],
            );
            let mut se = sel(&["table:t"]);
            se.renames = vec![ColumnRename {
                table: "t".into(),
                from: "name".into(),
                to: "full_name".into(),
            }];
            let s = script(&src, &tgt, &se);
            let l = ddl_lines(&s);
            assert!(
                l.iter().any(|x| x.contains("RENAME COLUMN")),
                "{d:?} {l:#?}"
            );
            assert!(!l.iter().any(|x| x.contains("DROP COLUMN")), "{d:?} {l:#?}");
            // Without the mark: drop and add.
            let s = script(&src, &tgt, &sel(&["table:t"]));
            assert!(
                ddl_lines(&s)
                    .iter()
                    .any(|x| x.contains("DROP COLUMN") || x.contains("DROP TABLE")),
                "{d:?}"
            );
        }
    }

    #[test]
    fn marked_rename_keeps_constraints_on_the_column() {
        // The target's unique key on `mail` is the source's on `email` once mail is renamed to email.
        for d in [DbKind::Postgres, DbKind::Mysql] {
            let mut st = table("t", vec![col("id", "int"), col("email", "text")]);
            st.uniques = vec![Unique {
                id: "u1".into(),
                name: "t_email_key".into(),
                columns: vec!["email".into()],
            }];
            let mut tt = table("t", vec![col("id", "int"), col("mail", "text")]);
            tt.uniques = vec![Unique {
                id: "u1".into(),
                name: "t_mail_key".into(),
                columns: vec!["mail".into()],
            }];
            let src = snap(d, vec![st]);
            let tgt = snap(d, vec![tt]);
            let renames = vec![ColumnRename {
                table: "t".into(),
                from: "mail".into(),
                to: "email".into(),
            }];
            let diff = compare::compare(&src, &tgt, &DiffOptions::default(), &renames);
            let o = diff.iter().find(|o| o.name == "t").expect("t");
            assert!(
                o.changes.iter().all(|c| !c.text.contains("唯一约束")),
                "{d:?} {:?}",
                o.changes
            );
            assert_eq!(o.name_only.len(), 1, "{d:?}");
            let mut se = sel(&["table:t"]);
            se.renames = renames;
            let l = ddl_lines(&script(&src, &tgt, &se));
            assert!(
                l.iter().any(|x| x.contains("RENAME COLUMN")),
                "{d:?} {l:#?}"
            );
            assert!(
                !l.iter().any(|x| x.contains("DROP CONSTRAINT")
                    || x.contains("DROP INDEX")
                    || x.contains("UNIQUE")),
                "{d:?} {l:#?}"
            );
        }
    }

    #[test]
    fn rows_found_by_checks_mark_the_statement() {
        let d = DbKind::Mysql;
        let mut st = table(
            "customers",
            vec![col("id", "int"), col("email", "varchar(100)")],
        );
        st.indexes = vec![Index {
            id: "i1".into(),
            name: "customers_email".into(),
            unique: true,
            parts: vec![IndexPart {
                column: Some("email".into()),
                ..Default::default()
            }],
            ..Default::default()
        }];
        let src = snap(d, vec![st]);
        let tgt = snap(
            d,
            vec![table(
                "customers",
                vec![col("id", "int"), col("email", "varchar(100)")],
            )],
        );
        let found = |count: u64| CheckResult {
            subject: "唯一索引 customers_email".into(),
            problem: "有重复的值（组数），加唯一约束会失败".into(),
            count,
            columns: Vec::new(),
            samples: Vec::new(),
            blocking: true,
            error: None,
        };
        let checks = |count| {
            vec![TableCheck {
                table: "customers".into(),
                object: "table:customers".into(),
                results: vec![found(count)],
            }]
        };
        let sel = sel(&["table:customers"]);
        let s = build(
            &src,
            &tgt,
            &DiffOptions::default(),
            &sel,
            &HashMap::new(),
            checks(2),
        );
        let line = s
            .lines
            .iter()
            .find(|l| l.sql.contains("ADD UNIQUE"))
            .expect("add unique");
        assert!(
            line.danger.as_deref().is_some_and(|w| w.contains("2 行")),
            "{line:?}"
        );
        assert!(s.dangerous);
        // Nothing found: not marked.
        let s = build(
            &src,
            &tgt,
            &DiffOptions::default(),
            &sel,
            &HashMap::new(),
            checks(0),
        );
        assert!(s.lines.iter().all(|l| l.danger.is_none()));
    }

    #[test]
    fn same_definitions_keep_target_spelling() {
        // Equal after normalizing: no statements at all.
        let d = DbKind::Mysql;
        let mut a = col("n", "int(11)");
        a.default = Some(DefaultValue::Value("0".into()));
        let mut b = col("n", "int");
        b.default = Some(DefaultValue::Expression("'0'".into()));
        let src = snap(d, vec![table("t", vec![col("id", "int"), a])]);
        let tgt = snap(d, vec![table("t", vec![col("id", "int(11)"), b])]);
        assert_eq!(script(&src, &tgt, &sel(&["table:t"])).statements, 0);
    }

    #[test]
    fn sqlite_wraps_once() {
        let d = DbKind::Sqlite;
        let mut s1 = table("a", vec![col("id", "INTEGER"), col("x", "TEXT")]);
        s1.columns[1].nullable = false;
        let src = snap(
            d,
            vec![
                s1,
                table("b", vec![col("id", "INTEGER"), col("y", "INTEGER")]),
            ],
        );
        let tgt = snap(
            d,
            vec![
                table("a", vec![col("id", "INTEGER"), col("x", "TEXT")]),
                table("b", vec![col("id", "INTEGER"), col("y", "TEXT")]),
            ],
        );
        let s = script(&src, &tgt, &sel(&["table:a", "table:b"]));
        assert!(s.errors.is_empty(), "{:?}", s.errors);
        let count = |sql: &str| s.lines.iter().filter(|l| l.sql == sql).count();
        assert_eq!(count("BEGIN"), 1);
        assert_eq!(count("COMMIT"), 1);
        assert_eq!(count("PRAGMA foreign_keys = OFF"), 1);
        assert_eq!(s.lines.first().unwrap().sql, "PRAGMA foreign_keys = OFF");
        assert_eq!(s.lines.last().unwrap().sql, "PRAGMA foreign_keys = ON");
    }

    #[test]
    fn enums_add_values_in_place() {
        let d = DbKind::Postgres;
        let mut src = snap(d, vec![]);
        let mut tgt = snap(d, vec![]);
        src.enums = vec![EnumDef {
            name: "mood".into(),
            labels: vec!["a".into(), "b".into(), "c".into(), "d".into()],
        }];
        tgt.enums = vec![EnumDef {
            name: "mood".into(),
            labels: vec!["a".into(), "c".into()],
        }];
        let s = script(&src, &tgt, &sel(&["enum:mood"]));
        assert_eq!(
            ddl_lines(&s)[2..],
            [
                "ALTER TYPE \"public\".\"mood\" ADD VALUE 'b' BEFORE 'c'",
                "ALTER TYPE \"public\".\"mood\" ADD VALUE 'd' AFTER 'c'"
            ]
        );
        tgt.enums[0].labels = vec!["c".into(), "a".into()];
        assert_eq!(script(&src, &tgt, &sel(&["enum:mood"])).errors.len(), 1);
    }
}
