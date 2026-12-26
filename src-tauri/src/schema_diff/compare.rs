//! Compares two snapshots. Tables and columns match by name; indexes and constraints by
//! what they do (a different name alone is listed apart and changes nothing unless asked).
//! Every value goes through [`super::normalize`] first.

use std::collections::{HashMap, HashSet};
use std::time::Instant;

use crate::design::ddl;
use crate::design::model::*;
use crate::design::types;
use crate::drivers::{DbKind, TableRef};

use super::model::*;
use super::normalize as n;

// ---------------------------------------------------------------------------------------
// Fingerprints
// ---------------------------------------------------------------------------------------

fn col_name(d: DbKind, t: &TableDesign, id: &str) -> String {
    n::name_key(d, t.column_name(id))
}

/// What an index does, with columns by name.
pub fn index_key(d: DbKind, t: &TableDesign, ix: &Index) -> String {
    let parts: Vec<String> = ix
        .parts
        .iter()
        .map(|p| {
            let what = match (&p.column, &p.expression) {
                (Some(c), _) => col_name(d, t, c),
                (None, Some(e)) => format!("({})", n::expr(d, e)),
                _ => String::new(),
            };
            format!(
                "{what}{}{}{}{}",
                if p.descending { " desc" } else { "" },
                p.prefix.map(|x| format!("({x})")).unwrap_or_default(),
                p.opclass
                    .as_deref()
                    .map(|o| format!(" {}", o.to_lowercase()))
                    .unwrap_or_default(),
                p.collation
                    .as_deref()
                    .map(|c| format!(" collate {}", c.to_lowercase().replace('"', "")))
                    .unwrap_or_default()
            )
        })
        .collect();
    let method = ix
        .method
        .as_deref()
        .map(str::to_ascii_lowercase)
        .filter(|m| !m.is_empty() && m != "btree")
        .unwrap_or_default();
    let include: Vec<String> = ix.include.iter().map(|c| col_name(d, t, c)).collect();
    format!(
        "{}{:?} {method} ({}) include({}) where {}",
        if ix.unique { "unique " } else { "" },
        ix.kind,
        parts.join(", "),
        include.join(", "),
        ix.where_clause
            .as_deref()
            .map(|w| n::expr(d, w))
            .unwrap_or_default()
    )
}

pub fn unique_key(d: DbKind, t: &TableDesign, u: &Unique) -> String {
    u.columns
        .iter()
        .map(|c| col_name(d, t, c))
        .collect::<Vec<_>>()
        .join(",")
}

pub fn check_key(d: DbKind, c: &Check) -> String {
    n::expr(d, &c.expression)
}

fn fk_action(d: DbKind, a: FkAction) -> FkAction {
    // MySQL (InnoDB): RESTRICT and NO ACTION are the same.
    if d == DbKind::Mysql && a == FkAction::Restrict {
        FkAction::NoAction
    } else {
        a
    }
}

/// What a foreign key links (actions left out: a different action is a change of the key).
pub fn fk_key(d: DbKind, t: &TableDesign, fk: &ForeignKey, own_schema: Option<&str>) -> String {
    let schema = fk
        .ref_schema
        .as_deref()
        .filter(|s| !s.is_empty() && Some(*s) != own_schema)
        .unwrap_or("");
    format!(
        "({}) -> {schema}.{}({})",
        fk.columns
            .iter()
            .map(|c| col_name(d, t, c))
            .collect::<Vec<_>>()
            .join(","),
        n::name_key(d, &fk.ref_table),
        fk.ref_columns
            .iter()
            .map(|c| n::name_key(d, c))
            .collect::<Vec<_>>()
            .join(",")
    )
}

fn pk_key(d: DbKind, t: &TableDesign) -> Vec<String> {
    t.pk_columns().iter().map(|c| col_name(d, t, c)).collect()
}

// ---------------------------------------------------------------------------------------
// Columns
// ---------------------------------------------------------------------------------------

/// One attribute of a column that differs; `take` says the sync copies it from the source.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Attr {
    Type,
    Nullable,
    Default,
    Auto,
    Generated,
    OnUpdate,
    Collation,
    Comment,
}

fn auto_word(a: Option<AutoKind>) -> &'static str {
    match a {
        None => trs!(SCHEMA_DIFF_NONE),
        Some(AutoKind::Increment) => trs!(SCHEMA_DIFF_AUTO_INCREMENT),
        Some(AutoKind::IdentityAlways) => "IDENTITY ALWAYS",
        Some(AutoKind::IdentityByDefault) => "IDENTITY BY DEFAULT",
        Some(AutoKind::Serial) => "serial",
    }
}

fn generated(d: DbKind, c: &Column) -> Option<(String, bool)> {
    c.generated
        .as_ref()
        .map(|g| (n::expr(d, &g.expression), g.stored))
}

/// The column's default as compared (serial's sequence default is part of `auto`).
fn default_of(d: DbKind, c: &Column) -> Option<String> {
    if c.auto == Some(AutoKind::Serial) || c.generated.is_some() {
        return None;
    }
    n::default(d, c)
}

fn show(v: &Option<String>) -> String {
    v.clone().unwrap_or_else(|| trs!(SCHEMA_DIFF_NONE).into())
}

/// Differences between the target's column `tc` and the source's `sc`.
pub fn column_attrs(
    d: DbKind,
    opts: &DiffOptions,
    st: &TableDesign,
    sc: &Column,
    tt: &TableDesign,
    tc: &Column,
) -> Vec<(Attr, Change)> {
    let mut out = Vec::new();
    let name = &sc.name;
    let mut push = |a: Attr, text: String, danger: bool| out.push((a, Change { text, danger }));
    // SQLite: `INTEGER PRIMARY KEY` (exactly that spelling) makes the column the rowid.
    let rowid = |t: &TableDesign, c: &Column| {
        d == DbKind::Sqlite
            && t.pk_columns() == [c.id.clone()]
            && c.data_type.trim().eq_ignore_ascii_case("integer")
            && !t.options.without_rowid
    };
    let (ts, tt_) = (n::column_type(d, sc), n::column_type(d, tc));
    if ts != tt_ || rowid(st, sc) != rowid(tt, tc) {
        let lossy = ddl::lossy_change(d, tc, sc);
        push(
            Attr::Type,
            tr!(
                SCHEMA_DIFF_COLUMN_NAME_TC_SC,
                name,
                tc = types::render(d, tc),
                sc = types::render(d, sc)
            ),
            lossy.is_some(),
        );
    }
    if sc.nullable != tc.nullable {
        push(
            Attr::Nullable,
            tr!(
                SCHEMA_DIFF_COLUMN_NAME_CHANGE,
                name,
                change = if sc.nullable {
                    trs!(SCHEMA_DIFF_NOW_ALLOWS_NULL)
                } else {
                    trs!(SCHEMA_DIFF_NOW_NOT_NULL)
                }
            ),
            false,
        );
    }
    let (ds, dt) = (default_of(d, sc), default_of(d, tc));
    if ds != dt {
        push(
            Attr::Default,
            tr!(
                SCHEMA_DIFF_DEFAULT_COLUMN_NAME_DT_DS,
                name,
                dt = show(&dt),
                ds = show(&ds)
            ),
            false,
        );
    }
    if sc.auto != tc.auto {
        push(
            Attr::Auto,
            tr!(
                SCHEMA_DIFF_AUTO_INCREMENT_COLUMN_NAME_AUTO,
                name,
                auto = auto_word(tc.auto),
                source_auto = auto_word(sc.auto)
            ),
            false,
        );
    }
    let (gs, gt) = (generated(d, sc), generated(d, tc));
    if gs != gt {
        let w = |g: &Option<(String, bool)>| {
            g.as_ref()
                .map(|(e, s)| format!("{e}{}", if *s { " STORED" } else { "" }))
                .unwrap_or_else(|| trs!(SCHEMA_DIFF_NONE).into())
        };
        push(
            Attr::Generated,
            tr!(
                SCHEMA_DIFF_GENERATED_EXPRESSION_COLUMN_NAME_GT,
                name,
                gt = w(&gt),
                gs = w(&gs)
            ),
            gt.is_some() && gs.is_none(),
        );
    }
    let (us, ut) = (n::on_update(d, sc), n::on_update(d, tc));
    if us != ut {
        push(
            Attr::OnUpdate,
            tr!(
                SCHEMA_DIFF_UPDATE_COLUMN_NAME_UT_US,
                name,
                ut = show(&ut),
                us = show(&us)
            ),
            false,
        );
    }
    if !opts.ignore_charset {
        let (cs, ct) = (
            n::column_collation(d, st, sc),
            n::column_collation(d, tt, tc),
        );
        if cs != ct {
            push(
                Attr::Collation,
                tr!(
                    SCHEMA_DIFF_COLLATION_COLUMN_NAME_CT_CS,
                    name,
                    ct = show(&ct),
                    cs = show(&cs)
                ),
                false,
            );
        }
    }
    if !opts.ignore_comments && n::comment(&sc.comment) != n::comment(&tc.comment) {
        push(
            Attr::Comment,
            tr!(SCHEMA_DIFF_COMMENT_COLUMN_NAME_DIFFERS, name),
            false,
        );
    }
    out
}

// ---------------------------------------------------------------------------------------
// Tables
// ---------------------------------------------------------------------------------------

/// How the items of a source table and a target table pair up (indexes into their lists).
#[derive(Debug, Default, Clone)]
pub struct Pairing {
    /// (source column, target column).
    pub columns: Vec<(usize, usize)>,
    pub indexes: Vec<(usize, usize)>,
    pub uniques: Vec<(usize, usize)>,
    pub checks: Vec<(usize, usize)>,
    /// Same link and actions.
    pub fks: Vec<(usize, usize)>,
    pub pk_same: bool,
}

pub struct TableCompare {
    pub pairing: Pairing,
    pub changes: Vec<Change>,
    pub notes: Vec<String>,
    pub name_only: Vec<NameOnly>,
    pub dropped: Vec<String>,
    pub added: Vec<String>,
    pub hints: Vec<RenameHint>,
}

/// Pairs items with equal keys; among several with one key, those of the same name first.
fn pair_by<T>(
    s: &[T],
    t: &[T],
    skey: impl Fn(&T) -> String,
    tkey: impl Fn(&T) -> String,
    name: impl Fn(&T) -> String,
) -> Vec<(usize, usize)> {
    let tk: Vec<String> = t.iter().map(&tkey).collect();
    let mut used = vec![false; t.len()];
    let mut out = Vec::new();
    let sk: Vec<String> = s.iter().map(&skey).collect();
    // Same key and name, then same key.
    for pass in 0..2 {
        for (i, a) in s.iter().enumerate() {
            if out.iter().any(|(x, _)| *x == i) {
                continue;
            }
            if let Some(j) = (0..t.len())
                .find(|&j| !used[j] && tk[j] == sk[i] && (pass == 1 || name(&t[j]) == name(a)))
            {
                used[j] = true;
                out.push((i, j));
            }
        }
    }
    out.sort();
    out
}

/// `renames`: (target column, source column) marked by the user.
pub fn compare_tables(
    d: DbKind,
    opts: &DiffOptions,
    s: &TableDesign,
    t: &TableDesign,
    renames: &[(String, String)],
    schemas: (Option<&str>, Option<&str>),
) -> TableCompare {
    let mut p = Pairing::default();
    let mut changes: Vec<Change> = Vec::new();
    let mut notes = Vec::new();
    let mut name_only = Vec::new();
    let key = |c: &Column| n::name_key(d, &c.name);

    // Columns: marked renames, then by name.
    let mut s_used = vec![false; s.columns.len()];
    let mut t_used = vec![false; t.columns.len()];
    for (from, to) in renames {
        let ti = t
            .columns
            .iter()
            .position(|c| key(c) == n::name_key(d, from));
        let si = s.columns.iter().position(|c| key(c) == n::name_key(d, to));
        if let (Some(si), Some(ti)) = (si, ti) {
            if !s_used[si]
                && !t_used[ti]
                && !s.columns.iter().any(|c| key(c) == n::name_key(d, from))
            {
                s_used[si] = true;
                t_used[ti] = true;
                p.columns.push((si, ti));
                changes.push(Change {
                    text: tr!(SCHEMA_DIFF_COLUMN_RENAMED, from, to),
                    danger: false,
                });
            }
        }
    }
    for (si, sc) in s.columns.iter().enumerate() {
        if s_used[si] {
            continue;
        }
        if let Some(ti) = t
            .columns
            .iter()
            .enumerate()
            .position(|(j, tc)| !t_used[j] && key(tc) == key(sc))
        {
            s_used[si] = true;
            t_used[ti] = true;
            p.columns.push((si, ti));
        }
    }
    p.columns.sort();
    let dropped: Vec<String> = t
        .columns
        .iter()
        .enumerate()
        .filter(|(j, _)| !t_used[*j])
        .map(|(_, c)| c.name.clone())
        .collect();
    let added: Vec<String> = s
        .columns
        .iter()
        .enumerate()
        .filter(|(i, _)| !s_used[*i])
        .map(|(_, c)| c.name.clone())
        .collect();
    for c in &added {
        let sc = s.columns.iter().find(|x| &x.name == c).expect("column");
        changes.push(Change {
            text: tr!(
                SCHEMA_DIFF_MISSING_COLUMN_C_SC,
                c,
                sc = types::render(d, sc)
            ),
            danger: false,
        });
    }
    for c in &dropped {
        changes.push(Change {
            text: tr!(SCHEMA_DIFF_TARGET_HAS_EXTRA_COLUMN_C, c),
            danger: true,
        });
    }
    for &(si, ti) in &p.columns {
        for (_, ch) in column_attrs(d, opts, s, &s.columns[si], t, &t.columns[ti]) {
            changes.push(ch);
        }
        if d == DbKind::Sqlite {
            let (a, b) = (
                types::render(d, &s.columns[si]),
                types::render(d, &t.columns[ti]),
            );
            if !a.eq_ignore_ascii_case(&b)
                && n::column_type(d, &s.columns[si]) == n::column_type(d, &t.columns[ti])
            {
                notes.push(tr!(
                    SCHEMA_DIFF_COLUMN_DECLARES_TYPE_DIFFERENTLY_B,
                    column = s.columns[si].name,
                    b,
                    a
                ));
            }
        }
    }
    // Rename suggestions: same type, and the same place or the only candidate.
    let mut hints = Vec::new();
    for dn in &dropped {
        let (tj, tc) = t
            .columns
            .iter()
            .enumerate()
            .find(|(_, c)| &c.name == dn)
            .expect("column");
        let cands: Vec<(usize, &Column)> = s
            .columns
            .iter()
            .enumerate()
            .filter(|(_, c)| {
                added.contains(&c.name)
                    && n::column_type(d, c) == n::column_type(d, tc)
                    && !hints.iter().any(|h: &RenameHint| h.to == c.name)
            })
            .collect();
        let pick = cands
            .iter()
            .find(|(i, _)| *i == tj)
            .or(if cands.len() == 1 {
                cands.first()
            } else {
                None
            });
        if let Some((_, c)) = pick {
            hints.push(RenameHint {
                from: dn.clone(),
                to: c.name.clone(),
            });
        }
    }
    // Column order.
    let s_order: Vec<usize> = p.columns.iter().map(|&(si, _)| si).collect();
    let mut by_target = p.columns.clone();
    by_target.sort_by_key(|&(_, ti)| ti);
    let t_order: Vec<usize> = by_target.iter().map(|&(si, _)| si).collect();
    if s_order != t_order {
        if opts.ignore_column_order {
            notes.push(trs!(SCHEMA_DIFF_COLUMN_ORDER_DIFFERS_IGNORING_COLUMN).into());
        } else if d == DbKind::Postgres {
            notes.push(trs!(SCHEMA_DIFF_COLUMN_ORDER_DIFFERS_POSTGRESQL_CANT).into());
        } else {
            changes.push(Change {
                text: trs!(SCHEMA_DIFF_COLUMN_ORDER_DIFFERS).into(),
                danger: false,
            });
        }
    }

    // From here on the target's keys name each paired column as the source does, so the indexes
    // and constraints on a column marked as renamed still pair with the source's.
    let t_view;
    let t: &TableDesign = if p
        .columns
        .iter()
        .any(|&(si, ti)| s.columns[si].name != t.columns[ti].name)
    {
        let mut v = t.clone();
        for &(si, ti) in &p.columns {
            v.columns[ti].name = s.columns[si].name.clone();
        }
        t_view = v;
        &t_view
    } else {
        t
    };

    // Primary key.
    p.pk_same = pk_key(d, s) == pk_key(d, t);
    if !p.pk_same {
        let w = |t: &TableDesign| {
            let k = pk_key(d, t);
            if k.is_empty() {
                trs!(SCHEMA_DIFF_NONE).to_owned()
            } else {
                format!("({})", k.join(", "))
            }
        };
        changes.push(Change {
            text: tr!(SCHEMA_DIFF_PRIMARY_KEY_TARGET_SOURCE, target = w(t), source = w(s)),
            danger: pk_key(d, s).is_empty(),
        });
    } else if d == DbKind::Postgres {
        let nm = |x: &TableDesign| {
            x.primary_key
                .as_ref()
                .and_then(|k| k.name.clone())
                .unwrap_or_default()
        };
        if !pk_key(d, s).is_empty() && nm(s) != nm(t) {
            name_only.push(NameOnly {
                what: trs!(SCHEMA_DIFF_PRIMARY_KEY).into(),
                source: nm(s),
                target: nm(t),
            });
        }
    }

    // Indexes, uniques, checks: by definition.
    let own = |x: &str| x.to_owned();
    p.indexes = pair_by(
        &s.indexes,
        &t.indexes,
        |x| index_key(d, s, x),
        |x| index_key(d, t, x),
        |x| own(&x.name),
    );
    p.uniques = pair_by(
        &s.uniques,
        &t.uniques,
        |x| unique_key(d, s, x),
        |x| unique_key(d, t, x),
        |x| own(&x.name),
    );
    p.checks = pair_by(
        &s.checks,
        &t.checks,
        |x| check_key(d, x),
        |x| check_key(d, x),
        |x| own(&x.name),
    );
    // Foreign keys: same link and actions pair; same link with other actions is a change.
    let (ss, ts) = schemas;
    let fk_full = |x: &ForeignKey, tab: &TableDesign, sch| {
        format!(
            "{} {:?} {:?}",
            fk_key(d, tab, x, sch),
            fk_action(d, x.on_delete),
            fk_action(d, x.on_update)
        )
    };
    p.fks = pair_by(
        &s.foreign_keys,
        &t.foreign_keys,
        |x| fk_full(x, s, ss),
        |x| fk_full(x, t, ts),
        |x| own(&x.name),
    );

    let label = |name: &str| {
        if name.is_empty() {
            trs!(SCHEMA_DIFF_UNNAMED).to_owned()
        } else {
            name.to_owned()
        }
    };
    for (i, ix) in s.indexes.iter().enumerate() {
        match p.indexes.iter().find(|(a, _)| *a == i) {
            None => changes.push(Change {
                text: tr!(
                    SCHEMA_DIFF_MISSING_UNIQUE_INDEX_NAME,
                    unique = if ix.unique {
                        trs!(SCHEMA_DIFF_UNIQUE)
                    } else {
                        ""
                    },
                    name = ix.name
                ),
                danger: false,
            }),
            Some(&(_, j)) => {
                let ti = &t.indexes[j];
                if ti.name != ix.name {
                    name_only.push(NameOnly {
                        what: trs!(SCHEMA_DIFF_INDEX).into(),
                        source: ix.name.clone(),
                        target: ti.name.clone(),
                    });
                }
                if !opts.ignore_comments && n::comment(&ix.comment) != n::comment(&ti.comment) {
                    changes.push(Change {
                        text: tr!(SCHEMA_DIFF_COMMENT_INDEX_NAME_DIFFERS, name = ix.name),
                        danger: false,
                    });
                }
            }
        }
    }
    for (j, ix) in t.indexes.iter().enumerate() {
        if !p.indexes.iter().any(|(_, b)| *b == j) {
            let same_name = s.indexes.iter().any(|x| x.name == ix.name);
            changes.push(Change {
                text: if same_name {
                    tr!(SCHEMA_DIFF_DEFINITION_INDEX_NAME_DIFFERS, name = ix.name)
                } else {
                    tr!(SCHEMA_DIFF_TARGET_HAS_EXTRA_INDEX_NAME, name = ix.name)
                },
                danger: false,
            });
        }
    }
    for (what, sv, tv, pairs) in [
        (
            trs!(SCHEMA_DIFF_UNIQUE_CONSTRAINT),
            s.uniques
                .iter()
                .map(|u| (u.name.clone(), unique_key(d, s, u)))
                .collect::<Vec<_>>(),
            t.uniques
                .iter()
                .map(|u| (u.name.clone(), unique_key(d, t, u)))
                .collect::<Vec<_>>(),
            &p.uniques,
        ),
        (
            trs!(SCHEMA_DIFF_CHECK_CONSTRAINT),
            s.checks
                .iter()
                .map(|c| (c.name.clone(), check_key(d, c)))
                .collect(),
            t.checks
                .iter()
                .map(|c| (c.name.clone(), check_key(d, c)))
                .collect(),
            &p.checks,
        ),
    ] {
        for (i, (name, k)) in sv.iter().enumerate() {
            match pairs.iter().find(|(a, _)| *a == i) {
                None => changes.push(Change {
                    text: tr!(SCHEMA_DIFF_MISSING_WHAT_NAME_K, what, name = label(name), k),
                    danger: false,
                }),
                Some(&(_, j))
                    if tv[j].0 != *name
                        && !(d == DbKind::Sqlite && (name.is_empty() || tv[j].0.is_empty())) =>
                {
                    name_only.push(NameOnly {
                        what: what.into(),
                        source: name.clone(),
                        target: tv[j].0.clone(),
                    })
                }
                _ => {}
            }
        }
        for (j, (name, k)) in tv.iter().enumerate() {
            if !pairs.iter().any(|(_, b)| *b == j) {
                changes.push(Change {
                    text: tr!(
                        SCHEMA_DIFF_TARGET_HAS_EXTRA_WHAT_NAME,
                        what,
                        name = label(name),
                        k
                    ),
                    danger: false,
                });
            }
        }
    }
    for (i, fk) in s.foreign_keys.iter().enumerate() {
        match p.fks.iter().find(|(a, _)| *a == i) {
            Some(&(_, j)) => {
                let tf = &t.foreign_keys[j];
                if tf.name != fk.name
                    && !(d == DbKind::Sqlite && (fk.name.is_empty() || tf.name.is_empty()))
                {
                    name_only.push(NameOnly {
                        what: trs!(SCHEMA_DIFF_FOREIGN_KEY).into(),
                        source: fk.name.clone(),
                        target: tf.name.clone(),
                    });
                }
            }
            None => {
                let link = fk_key(d, s, fk, ss);
                let other = t.foreign_keys.iter().find(|x| {
                    fk_key(d, t, x, ts) == link
                        && !p.fks.iter().any(|(_, b)| t.foreign_keys[*b].id == x.id)
                });
                match other {
                    Some(tf) => {
                        let mut what = Vec::new();
                        if fk_action(d, tf.on_delete) != fk_action(d, fk.on_delete) {
                            what.push(tr!(
                                SCHEMA_DIFF_DELETE_DIFFERS_DELETE_SOURCE_RULE,
                                on_delete = tf.on_delete.sql(),
                                source_rule = fk.on_delete.sql()
                            ));
                        }
                        if fk_action(d, tf.on_update) != fk_action(d, fk.on_update) {
                            what.push(tr!(
                                SCHEMA_DIFF_UPDATE_DIFFERS_UPDATE_SOURCE_RULE,
                                on_update = tf.on_update.sql(),
                                source_rule = fk.on_update.sql()
                            ));
                        }
                        changes.push(Change {
                            text: tr!(
                                SCHEMA_DIFF_WHAT_FOREIGN_KEY_NAME,
                                name = label(&fk.name),
                                what = what.join(trs!(SCHEMA_DIFF_CLAUSE_SEP))
                            ),
                            danger: false,
                        });
                    }
                    None => changes.push(Change {
                        text: tr!(
                            SCHEMA_DIFF_MISSING_FOREIGN_KEY_NAME_LINK,
                            name = label(&fk.name),
                            link
                        ),
                        danger: false,
                    }),
                }
            }
        }
    }
    for (j, fk) in t.foreign_keys.iter().enumerate() {
        if p.fks.iter().any(|(_, b)| *b == j) {
            continue;
        }
        let link = fk_key(d, t, fk, ts);
        let changed = s.foreign_keys.iter().any(|x| fk_key(d, s, x, ss) == link);
        if !changed {
            changes.push(Change {
                text: tr!(
                    SCHEMA_DIFF_TARGET_HAS_EXTRA_FOREIGN_KEY,
                    name = label(&fk.name),
                    link
                ),
                danger: false,
            });
        }
    }

    // Table options.
    for ch in table_option_changes(d, opts, s, t) {
        changes.push(ch);
    }
    TableCompare {
        pairing: p,
        changes,
        notes,
        name_only,
        dropped,
        added,
        hints,
    }
}

/// Engine, charset / collation, comment, SQLite STRICT / WITHOUT ROWID. AUTO_INCREMENT never.
pub fn table_option_changes(
    d: DbKind,
    opts: &DiffOptions,
    s: &TableDesign,
    t: &TableDesign,
) -> Vec<Change> {
    let mut out = Vec::new();
    let mut ch = |text: String| {
        out.push(Change {
            text,
            danger: false,
        })
    };
    let lower = |v: &Option<String>| {
        v.as_deref()
            .map(|x| x.trim().to_ascii_lowercase())
            .filter(|x| !x.is_empty())
    };
    if d == DbKind::Mysql {
        if lower(&s.options.engine) != lower(&t.options.engine) {
            ch(tr!(
                SCHEMA_DIFF_STORAGE_ENGINE_SOURCE_ENGINE,
                engine = show(&t.options.engine),
                source_engine = show(&s.options.engine)
            ));
        }
        if !opts.ignore_charset {
            let co = |x: &TableDesign| {
                lower(&x.options.collation)
                    .or(lower(&x.options.charset))
                    .map(|c| n::mysql_collation(&c))
            };
            if co(s) != co(t) {
                ch(tr!(
                    SCHEMA_DIFF_TABLE_DEFAULT_COLLATION_TARGET_SOURCE,
                    target = show(&co(t)),
                    source = show(&co(s))
                ));
            }
        }
    }
    if d == DbKind::Sqlite {
        if s.options.strict != t.options.strict {
            ch(tr!(
                SCHEMA_DIFF_STRICT_STRICT_STRICT2,
                target = t.options.strict,
                source = s.options.strict
            ));
        }
        if s.options.without_rowid != t.options.without_rowid {
            ch(tr!(
                SCHEMA_DIFF_WITHOUT_ROWID_WITHOUT_ROWID_WITHOUT,
                without_rowid = t.options.without_rowid,
                without_rowid2 = s.options.without_rowid
            ));
        }
    }
    if !opts.ignore_comments && n::comment(&s.comment) != n::comment(&t.comment) {
        ch(trs!(SCHEMA_DIFF_TABLE_COMMENT_DIFFERS).into());
    }
    out
}

// ---------------------------------------------------------------------------------------
// DDL shown side by side
// ---------------------------------------------------------------------------------------

/// The table's CREATE statements, unqualified and without AUTO_INCREMENT, for reading.
pub fn table_ddl(d: DbKind, snap: &Snapshot, t: &TableDesign) -> String {
    let mut t = t.clone();
    t.options.auto_increment = None;
    let ctx = TableRef {
        database: snap.database.clone(),
        schema: snap.schema.clone(),
        name: t.name.clone(),
    };
    let text = ddl::create_statements(d, &ctx, &t, None)
        .into_iter()
        .map(|s| format!("{};", s.sql))
        .collect::<Vec<_>>()
        .join("\n");
    let q = match d {
        DbKind::Postgres => snap.schema.clone().unwrap_or_default(),
        DbKind::Mysql => snap.database.clone(),
        _ => String::new(),
    };
    if q.is_empty() {
        text
    } else {
        n::unqualify(&text, &q)
    }
}

pub fn view_ddl(d: DbKind, v: &ViewDef) -> String {
    let qn = crate::drivers::quote_ident(&v.name, if d == DbKind::Mysql { '`' } else { '"' });
    let mut s = format!(
        "CREATE {}VIEW {qn} AS\n{}",
        if v.materialized { "MATERIALIZED " } else { "" },
        v.definition.trim()
    );
    if let Some(co) = v
        .check_option
        .as_deref()
        .filter(|c| !c.eq_ignore_ascii_case("NONE") && !c.is_empty())
    {
        s.push_str(&format!("\nWITH {} CHECK OPTION", co.to_ascii_uppercase()));
    }
    s.push(';');
    if d == DbKind::Postgres {
        if let Some(c) = n::comment(&v.comment) {
            s.push_str(&format!(
                "\nCOMMENT ON {}VIEW {qn} IS {};",
                if v.materialized { "MATERIALIZED " } else { "" },
                crate::transfer::sqlgen::string_literal(d, &c)
            ));
        }
    }
    s
}

pub fn sequence_ddl(s: &SequenceDef) -> String {
    format!(
        "CREATE SEQUENCE {} AS {}\n  INCREMENT BY {} MINVALUE {} MAXVALUE {}\n  START WITH {} CACHE {} {};",
        crate::drivers::quote_ident(&s.name, '"'),
        s.data_type,
        s.increment,
        s.min,
        s.max,
        s.start,
        s.cache,
        if s.cycle { "CYCLE" } else { "NO CYCLE" }
    )
}

pub fn enum_ddl(e: &EnumDef) -> String {
    format!(
        "CREATE TYPE {} AS ENUM ({});",
        crate::drivers::quote_ident(&e.name, '"'),
        e.labels
            .iter()
            .map(|l| crate::transfer::sqlgen::string_literal(DbKind::Postgres, l))
            .collect::<Vec<_>>()
            .join(", ")
    )
}

// ---------------------------------------------------------------------------------------
// Everything
// ---------------------------------------------------------------------------------------

fn routine_text(d: DbKind, snap: &Snapshot, r: &RoutineDef) -> String {
    let mut text = r.definition.clone();
    if let Some(s) = &snap.schema {
        text = n::unqualify(&text, s);
    }
    if d == DbKind::Mysql {
        text = n::unqualify(&text, &snap.database);
    }
    text
}

fn object(kind: ObjectKind, name: &str, status: Status) -> ObjectDiff {
    ObjectDiff {
        key: object_key(kind, name),
        kind,
        name: name.to_owned(),
        status,
        changes: Vec::new(),
        notes: Vec::new(),
        name_only: Vec::new(),
        dropped_columns: Vec::new(),
        added_columns: Vec::new(),
        rename_hints: Vec::new(),
        source_ddl: None,
        target_ddl: None,
        syncable: kind.syncable(),
    }
}

pub fn object_key(kind: ObjectKind, name: &str) -> String {
    format!("{}:{name}", format!("{kind:?}").to_lowercase())
}

/// Pairs objects by name (case-insensitive for MySQL / SQLite).
fn by_name<'a, T>(
    d: DbKind,
    s: &'a [T],
    t: &'a [T],
    name: impl Fn(&T) -> &str,
) -> Vec<(Option<&'a T>, Option<&'a T>)> {
    let tmap: HashMap<String, &T> = t.iter().map(|x| (n::name_key(d, name(x)), x)).collect();
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for x in s {
        let k = n::name_key(d, name(x));
        seen.insert(k.clone());
        out.push((Some(x), tmap.get(&k).copied()));
    }
    for x in t {
        if !seen.contains(&n::name_key(d, name(x))) {
            out.push((None, Some(x)));
        }
    }
    out
}

fn status_of(s: bool, t: bool, changes: &[Change]) -> Status {
    match (s, t) {
        (true, false) => Status::OnlySource,
        (false, true) => Status::OnlyTarget,
        _ if changes.is_empty() => Status::Same,
        _ => Status::Different,
    }
}

pub fn compare(
    src: &Snapshot,
    tgt: &Snapshot,
    opts: &DiffOptions,
    renames: &[ColumnRename],
) -> Vec<ObjectDiff> {
    let d = src.kind.unwrap_or(DbKind::Postgres);
    let keep = |name: &str| n::kept(&opts.include, &opts.exclude, name);
    let rows: HashMap<&str, u64> = tgt.rows.iter().map(|(k, v)| (k.as_str(), *v)).collect();
    let mut out = Vec::new();
    if opts.tables {
        for (s, t) in by_name(d, &src.tables, &tgt.tables, |x| &x.name) {
            let name = s.or(t).map(|x| x.name.clone()).unwrap_or_default();
            if !keep(&name) {
                continue;
            }
            let mut o = object(ObjectKind::Table, &name, Status::Same);
            o.source_ddl = s.map(|x| table_ddl(d, src, x));
            o.target_ddl = t.map(|x| table_ddl(d, tgt, x));
            match (s, t) {
                (Some(s), Some(t)) => {
                    let marked: Vec<(String, String)> = renames
                        .iter()
                        .filter(|r| n::name_key(d, &r.table) == n::name_key(d, &name))
                        .map(|r| (r.from.clone(), r.to.clone()))
                        .collect();
                    let c = compare_tables(
                        d,
                        opts,
                        s,
                        t,
                        &marked,
                        (src.schema.as_deref(), tgt.schema.as_deref()),
                    );
                    o.status = status_of(true, true, &c.changes);
                    o.changes = c.changes;
                    o.notes = c.notes;
                    o.name_only = c.name_only;
                    o.dropped_columns = c.dropped;
                    o.added_columns = c.added;
                    o.rename_hints = c.hints;
                }
                (Some(s), None) => {
                    o.status = Status::OnlySource;
                    o.changes.push(Change {
                        text: tr!(
                            SCHEMA_DIFF_NEW_TABLE_COLUMNS_COUNT_COLUMNS,
                            columns_count = s.columns.len()
                        ),
                        danger: false,
                    });
                }
                (None, Some(t)) => {
                    o.status = Status::OnlyTarget;
                    let r = rows.get(t.name.as_str()).copied().filter(|r| *r > 0);
                    o.changes.push(Change {
                        text: tr!(
                            SCHEMA_DIFF_SYNCING_DROPS_TABLE_DATA_ROWS,
                            rows_note = r
                                .map(|r| tr!(SCHEMA_DIFF_ABOUT_R_ROWS, r))
                                .unwrap_or_default()
                        ),
                        danger: true,
                    });
                }
                _ => {}
            }
            out.push(o);
        }
    }
    if opts.views {
        for (s, t) in by_name(d, &src.views, &tgt.views, |x| &x.name) {
            let name = s.or(t).map(|x| x.name.clone()).unwrap_or_default();
            if !keep(&name) {
                continue;
            }
            let mut o = object(ObjectKind::View, &name, Status::Same);
            o.source_ddl = s.map(|x| view_ddl(d, x));
            o.target_ddl = t.map(|x| view_ddl(d, x));
            if let (Some(s), Some(t)) = (s, t) {
                if n::expr(d, &s.definition) != n::expr(d, &t.definition) {
                    o.changes.push(Change {
                        text: trs!(SCHEMA_DIFF_VIEW_QUERY_DIFFERS).into(),
                        danger: false,
                    });
                }
                if s.materialized != t.materialized {
                    o.changes.push(Change {
                        text: trs!(SCHEMA_DIFF_ONE_SIDE_MATERIALIZED_VIEW).into(),
                        danger: false,
                    });
                }
                let co = |v: &ViewDef| {
                    v.check_option
                        .clone()
                        .map(|c| c.to_ascii_uppercase())
                        .filter(|c| c != "NONE" && !c.is_empty())
                };
                if co(s) != co(t) {
                    o.changes.push(Change {
                        text: tr!(
                            SCHEMA_DIFF_CHECK_OPTION_TARGET_SOURCE,
                            target = show(&co(t)),
                            source = show(&co(s))
                        ),
                        danger: false,
                    });
                }
                if !opts.ignore_comments && n::comment(&s.comment) != n::comment(&t.comment) {
                    o.changes.push(Change {
                        text: trs!(SCHEMA_DIFF_VIEW_COMMENT_DIFFERS).into(),
                        danger: false,
                    });
                }
            } else if t.is_some() {
                o.changes.push(Change {
                    text: trs!(SCHEMA_DIFF_DROP_VIEW).into(),
                    danger: false,
                });
            }
            o.status = status_of(s.is_some(), t.is_some(), &o.changes);
            out.push(o);
        }
    }
    if opts.sequences && d == DbKind::Postgres {
        for (s, t) in by_name(d, &src.sequences, &tgt.sequences, |x| &x.name) {
            let name = s.or(t).map(|x| x.name.clone()).unwrap_or_default();
            if !keep(&name) {
                continue;
            }
            let mut o = object(ObjectKind::Sequence, &name, Status::Same);
            o.source_ddl = s.map(sequence_ddl);
            o.target_ddl = t.map(sequence_ddl);
            if let (Some(s), Some(t)) = (s, t) {
                for (what, a, b) in [
                    (trs!(SCHEMA_DIFF_TYPE), &s.data_type, &t.data_type),
                    (trs!(SCHEMA_DIFF_INCREMENT), &s.increment, &t.increment),
                    (trs!(SCHEMA_DIFF_MINIMUM), &s.min, &t.min),
                    (trs!(SCHEMA_DIFF_MAXIMUM), &s.max, &t.max),
                    (trs!(SCHEMA_DIFF_START), &s.start, &t.start),
                    (trs!(SCHEMA_DIFF_CACHE), &s.cache, &t.cache),
                ] {
                    if a != b {
                        o.changes.push(Change {
                            text: tr!(SCHEMA_DIFF_WHAT_B, what, b, a),
                            danger: false,
                        });
                    }
                }
                if s.cycle != t.cycle {
                    o.changes.push(Change {
                        text: tr!(
                            SCHEMA_DIFF_CYCLE_CYCLE_CYCLE2,
                            target = t.cycle,
                            source = s.cycle
                        ),
                        danger: false,
                    });
                }
            } else if t.is_some() {
                o.changes.push(Change {
                    text: trs!(SCHEMA_DIFF_DROP_SEQUENCE).into(),
                    danger: true,
                });
            }
            o.status = status_of(s.is_some(), t.is_some(), &o.changes);
            out.push(o);
        }
    }
    if opts.enums && d == DbKind::Postgres {
        for (s, t) in by_name(d, &src.enums, &tgt.enums, |x| &x.name) {
            let name = s.or(t).map(|x| x.name.clone()).unwrap_or_default();
            if !keep(&name) {
                continue;
            }
            let mut o = object(ObjectKind::Enum, &name, Status::Same);
            o.source_ddl = s.map(enum_ddl);
            o.target_ddl = t.map(enum_ddl);
            if let (Some(s), Some(t)) = (s, t) {
                for l in s.labels.iter().filter(|l| !t.labels.contains(l)) {
                    o.changes.push(Change {
                        text: tr!(SCHEMA_DIFF_MISSING_VALUE_L, l),
                        danger: false,
                    });
                }
                for l in t.labels.iter().filter(|l| !s.labels.contains(l)) {
                    o.changes.push(Change {
                        text: tr!(SCHEMA_DIFF_TARGET_HAS_EXTRA_VALUE_L, l),
                        danger: true,
                    });
                }
                let common_s: Vec<&String> =
                    s.labels.iter().filter(|l| t.labels.contains(l)).collect();
                let common_t: Vec<&String> =
                    t.labels.iter().filter(|l| s.labels.contains(l)).collect();
                if common_s != common_t {
                    o.changes.push(Change {
                        text: trs!(SCHEMA_DIFF_VALUE_ORDER_DIFFERS_NEEDS_MANUAL).into(),
                        danger: true,
                    });
                }
            } else if t.is_some() {
                o.changes.push(Change {
                    text: trs!(SCHEMA_DIFF_DROP_ENUM_TYPE).into(),
                    danger: true,
                });
            }
            o.status = status_of(s.is_some(), t.is_some(), &o.changes);
            out.push(o);
        }
    }
    if opts.routines {
        let rkey = |r: &RoutineDef| {
            format!(
                "{}{}",
                r.table
                    .as_deref()
                    .map(|t| format!("{t}."))
                    .unwrap_or_default(),
                r.name
            )
        };
        let sr: Vec<(String, &RoutineDef)> = src.routines.iter().map(|r| (rkey(r), r)).collect();
        let tr: Vec<(String, &RoutineDef)> = tgt.routines.iter().map(|r| (rkey(r), r)).collect();
        for (s, t) in by_name(d, &sr, &tr, |x| &x.0) {
            let (name, r) = s.or(t).map(|x| (x.0.clone(), x.1)).expect("one side");
            if !keep(&name) {
                continue;
            }
            let kind = r.kind.unwrap_or(ObjectKind::Function);
            let mut o = object(kind, &name, Status::Same);
            o.source_ddl = s.map(|x| routine_text(d, src, x.1));
            o.target_ddl = t.map(|x| routine_text(d, tgt, x.1));
            if let (Some(a), Some(b)) = (&o.source_ddl, &o.target_ddl) {
                if n::statement(a) != n::statement(b) {
                    o.changes.push(Change {
                        text: tr!(
                            SCHEMA_DIFF_DEFINITION_KIND_DIFFERS_DIFFERENCE_SHOWN,
                            kind = kind.word()
                        ),
                        danger: false,
                    });
                }
            }
            o.status = status_of(s.is_some(), t.is_some(), &o.changes);
            out.push(o);
        }
    }
    out
}

pub fn side_info(s: &Snapshot) -> SideInfo {
    SideInfo {
        database: s.database.clone(),
        schema: s.schema.clone(),
        server_version: s.server_version.clone(),
        read_ms: s.read_ms,
        tables: s.tables.len(),
        notes: s.notes.clone(),
    }
}

pub fn result(
    id: String,
    src: &Snapshot,
    tgt: &Snapshot,
    opts: &DiffOptions,
    renames: &[ColumnRename],
    started: Instant,
) -> DiffResult {
    let t0 = Instant::now();
    let objects = compare(src, tgt, opts, renames);
    DiffResult {
        id,
        kind: src.kind.unwrap_or(DbKind::Postgres),
        objects,
        source: side_info(src),
        target: side_info(tgt),
        elapsed_ms: started.elapsed().as_millis() as u64,
        compare_ms: t0.elapsed().as_millis() as u64,
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    pub fn col(name: &str, ty: &str) -> Column {
        let (data_type, length, scale) = types::split_args(ty);
        Column {
            id: name.into(),
            name: name.into(),
            data_type,
            length,
            scale,
            nullable: true,
            ..Default::default()
        }
    }

    pub fn table(name: &str, cols: Vec<Column>) -> TableDesign {
        let pk = cols.first().map(|c| PrimaryKey {
            name: Some(format!("{name}_pkey")),
            columns: vec![c.id.clone()],
            inline: false,
        });
        TableDesign {
            name: name.into(),
            columns: cols,
            primary_key: pk,
            ..Default::default()
        }
    }

    pub fn snap(d: DbKind, tables: Vec<TableDesign>) -> Snapshot {
        Snapshot {
            kind: Some(d),
            database: "db".into(),
            schema: (d == DbKind::Postgres).then(|| "public".into()),
            tables,
            ..Default::default()
        }
    }

    fn diff(d: DbKind, s: Vec<TableDesign>, t: Vec<TableDesign>) -> Vec<ObjectDiff> {
        compare(&snap(d, s), &snap(d, t), &DiffOptions::default(), &[])
    }

    fn texts(o: &ObjectDiff) -> Vec<String> {
        o.changes.iter().map(|c| c.text.clone()).collect()
    }

    #[test]
    fn tables_only_on_one_side() {
        let r = diff(
            DbKind::Postgres,
            vec![table("a", vec![col("id", "int")])],
            vec![table("b", vec![col("id", "int")])],
        );
        assert_eq!(
            r.iter()
                .map(|o| (o.name.as_str(), o.status))
                .collect::<Vec<_>>(),
            vec![("a", Status::OnlySource), ("b", Status::OnlyTarget)]
        );
        assert!(r[1].changes[0].danger);
    }

    #[test]
    fn same_tables_are_same() {
        let r = diff(
            DbKind::Mysql,
            vec![table(
                "T",
                vec![col("id", "int(11)"), col("n", "varchar(20)")],
            )],
            vec![table("t", vec![col("ID", "int"), col("n", "varchar(20)")])],
        );
        assert_eq!(r[0].status, Status::Same, "{:?}", r[0].changes);
    }

    #[test]
    fn column_differences() {
        let d = DbKind::Postgres;
        let mut amount = col("amount", "decimal(12,2)");
        amount.nullable = false;
        amount.comment = Some("金额".into());
        let s = table("t", vec![col("id", "int"), amount, col("added", "text")]);
        let mut old = col("amount", "decimal(10,2)");
        old.default = Some(DefaultValue::Value("0".into()));
        let t = table("t", vec![col("id", "int"), old, col("gone", "text")]);
        let r = diff(d, vec![s], vec![t]);
        let tx = texts(&r[0]);
        assert_eq!(r[0].status, Status::Different);
        assert!(
            tx.contains(&"列 amount：decimal(10,2) → decimal(12,2)".to_owned()),
            "{tx:?}"
        );
        assert!(tx.contains(&"列 amount：改为不允许 NULL".to_owned()));
        assert!(
            tx.iter()
                .any(|t| t.starts_with("列 amount 的默认值：0 → 无")),
            "{tx:?}"
        );
        assert!(tx.contains(&"列 amount 的注释不同".to_owned()));
        assert!(tx.iter().any(|t| t.starts_with("缺少列 added")));
        assert!(r[0]
            .changes
            .iter()
            .any(|c| c.text.starts_with("目标多出列 gone") && c.danger));
        assert_eq!(
            r[0].rename_hints,
            vec![RenameHint {
                from: "gone".into(),
                to: "added".into()
            }]
        );
        // Narrowing is dangerous.
        let r = diff(
            d,
            vec![table("t", vec![col("id", "int"), col("s", "varchar(10)")])],
            vec![table("t", vec![col("id", "int"), col("s", "varchar(20)")])],
        );
        assert!(r[0].changes[0].danger);
    }

    #[test]
    fn marked_rename_pairs_columns() {
        let s = snap(
            DbKind::Mysql,
            vec![table("t", vec![col("id", "int"), col("b", "text")])],
        );
        let t = snap(
            DbKind::Mysql,
            vec![table("t", vec![col("id", "int"), col("a", "text")])],
        );
        let r = compare(
            &s,
            &t,
            &DiffOptions::default(),
            &[ColumnRename {
                table: "t".into(),
                from: "a".into(),
                to: "b".into(),
            }],
        );
        assert_eq!(texts(&r[0]), vec!["列 a 改名为 b"]);
        assert!(r[0].dropped_columns.is_empty());
    }

    #[test]
    fn indexes_by_definition() {
        let d = DbKind::Postgres;
        let ix = |name: &str, col: &str| Index {
            id: name.into(),
            name: name.into(),
            parts: vec![IndexPart {
                column: Some(col.into()),
                ..Default::default()
            }],
            ..Default::default()
        };
        let mut s = table(
            "t",
            vec![col("id", "int"), col("status", "text"), col("x", "int")],
        );
        s.indexes = vec![ix("idx_status", "status"), ix("idx_x", "x")];
        let mut t = table(
            "t",
            vec![col("id", "int"), col("status", "text"), col("x", "int")],
        );
        t.indexes = vec![ix("t_x_idx", "x"), ix("idx_id", "id")];
        let r = diff(d, vec![s], vec![t]);
        let tx = texts(&r[0]);
        assert!(tx.contains(&"缺少索引 idx_status".to_owned()), "{tx:?}");
        assert!(tx.contains(&"目标多出索引 idx_id".to_owned()));
        assert_eq!(
            r[0].name_only,
            vec![NameOnly {
                what: "索引".into(),
                source: "idx_x".into(),
                target: "t_x_idx".into()
            }]
        );
        // Only names differ: same.
        let mut s = table("t", vec![col("id", "int"), col("x", "int")]);
        s.indexes = vec![ix("a", "x")];
        let mut t = s.clone();
        t.indexes[0].name = "b".into();
        let r = diff(d, vec![s], vec![t]);
        assert_eq!(r[0].status, Status::Same);
        assert_eq!(r[0].name_only.len(), 1);
    }

    #[test]
    fn constraints_and_fks() {
        let d = DbKind::Postgres;
        let mut s = table(
            "t",
            vec![col("id", "int"), col("p", "int"), col("q", "int")],
        );
        s.checks = vec![Check {
            id: "k1".into(),
            name: "ck_q".into(),
            expression: "q > 0".into(),
        }];
        s.uniques = vec![Unique {
            id: "u1".into(),
            name: "u_q".into(),
            columns: vec!["q".into()],
        }];
        s.foreign_keys = vec![ForeignKey {
            id: "f1".into(),
            name: "fk_x".into(),
            columns: vec!["p".into()],
            ref_table: "p".into(),
            ref_columns: vec!["id".into()],
            on_delete: FkAction::Cascade,
            ..Default::default()
        }];
        let mut t = s.clone();
        t.checks[0].expression = "((q > (0)::integer))".into();
        t.uniques[0].name = "t_q_key".into();
        t.foreign_keys[0].on_delete = FkAction::NoAction;
        let r = diff(d, vec![s.clone()], vec![t]);
        assert_eq!(
            texts(&r[0]),
            vec!["外键 fk_x 的 ON DELETE 不同：NO ACTION → CASCADE"]
        );
        assert_eq!(r[0].name_only[0].what, "唯一约束");
        let mut t2 = s.clone();
        t2.checks[0].expression = "q >= 0".into();
        let r = diff(d, vec![s], vec![t2]);
        assert!(texts(&r[0])
            .iter()
            .any(|x| x.starts_with("缺少检查约束 ck_q")));
        assert!(texts(&r[0])
            .iter()
            .any(|x| x.starts_with("目标多出检查约束 ck_q")));
        // MySQL: RESTRICT is NO ACTION.
        let mut a = table("t", vec![col("id", "int"), col("p", "int")]);
        a.foreign_keys = vec![ForeignKey {
            id: "f1".into(),
            name: "f".into(),
            columns: vec!["p".into()],
            ref_table: "p".into(),
            ref_columns: vec!["id".into()],
            on_delete: FkAction::Restrict,
            ..Default::default()
        }];
        let mut b = a.clone();
        b.foreign_keys[0].on_delete = FkAction::NoAction;
        assert_eq!(
            diff(DbKind::Mysql, vec![a], vec![b])[0].status,
            Status::Same
        );
    }

    #[test]
    fn table_options_and_order() {
        let d = DbKind::Mysql;
        let mut s = table(
            "t",
            vec![col("id", "int"), col("a", "int"), col("b", "int")],
        );
        s.options = TableOptions {
            engine: Some("InnoDB".into()),
            charset: Some("utf8mb4".into()),
            collation: Some("utf8mb4_0900_ai_ci".into()),
            auto_increment: Some("100".into()),
            ..Default::default()
        };
        let mut t = s.clone();
        t.options.auto_increment = Some("7".into());
        t.options.engine = Some("innodb".into());
        assert_eq!(
            diff(d, vec![s.clone()], vec![t.clone()])[0].status,
            Status::Same
        );
        t.options.engine = Some("MyISAM".into());
        t.options.collation = Some("utf8mb4_general_ci".into());
        t.columns.swap(1, 2);
        let tx = texts(&diff(d, vec![s.clone()], vec![t.clone()])[0]);
        assert!(
            tx.contains(&"存储引擎：MyISAM → InnoDB".to_owned()),
            "{tx:?}"
        );
        assert!(tx.iter().any(|x| x.starts_with("表的默认排序规则")));
        assert!(!tx.iter().any(|x| x.contains("顺序")));
        let opts = DiffOptions {
            ignore_column_order: false,
            ignore_charset: true,
            ..Default::default()
        };
        let r = compare(&snap(d, vec![s]), &snap(d, vec![t]), &opts, &[]);
        let tx = texts(&r[0]);
        assert!(tx.contains(&"列的顺序不同".to_owned()));
        assert!(!tx.iter().any(|x| x.contains("排序规则")));
    }

    #[test]
    fn comments_can_be_ignored() {
        let mut s = table("t", vec![col("id", "int")]);
        s.comment = Some("a".into());
        let t = table("t", vec![col("id", "int")]);
        let opts = DiffOptions {
            ignore_comments: true,
            ..Default::default()
        };
        let r = compare(
            &snap(DbKind::Postgres, vec![s.clone()]),
            &snap(DbKind::Postgres, vec![t.clone()]),
            &opts,
            &[],
        );
        assert_eq!(r[0].status, Status::Same);
        assert_eq!(
            diff(DbKind::Postgres, vec![s], vec![t])[0].status,
            Status::Different
        );
    }

    #[test]
    fn views_sequences_enums_routines() {
        let d = DbKind::Postgres;
        let mut s = snap(d, vec![]);
        let mut t = snap(d, vec![]);
        let v = |name: &str, def: &str| ViewDef {
            name: name.into(),
            definition: def.into(),
            ..Default::default()
        };
        s.views = vec![v("v1", "SELECT a.id\n   FROM a"), v("v2", "SELECT 1")];
        t.views = vec![
            v("v1", " SELECT a.id FROM a;".trim_end_matches(';')),
            v("v2", "SELECT 2"),
        ];
        let seq = |inc: &str| SequenceDef {
            name: "s".into(),
            data_type: "bigint".into(),
            start: "1".into(),
            increment: inc.into(),
            min: "1".into(),
            max: "9".into(),
            cache: "1".into(),
            cycle: false,
        };
        s.sequences = vec![seq("1")];
        t.sequences = vec![seq("2")];
        s.enums = vec![EnumDef {
            name: "mood".into(),
            labels: vec!["a".into(), "b".into(), "c".into()],
        }];
        t.enums = vec![EnumDef {
            name: "mood".into(),
            labels: vec!["a".into(), "c".into()],
        }];
        s.routines = vec![RoutineDef {
            kind: Some(ObjectKind::Function),
            name: "f()".into(),
            table: None,
            definition: "CREATE FUNCTION public.f() RETURNS int AS $$ select 1 $$".into(),
        }];
        t.routines = vec![RoutineDef {
            kind: Some(ObjectKind::Function),
            name: "f()".into(),
            table: None,
            definition: "create function f() returns int as $$ select 1 $$".into(),
        }];
        let r = compare(&s, &t, &DiffOptions::default(), &[]);
        let get = |k: &str| r.iter().find(|o| o.key == k).unwrap();
        assert_eq!(get("view:v1").status, Status::Same);
        assert_eq!(get("view:v2").status, Status::Different);
        assert_eq!(texts(get("sequence:s")), vec!["步长：2 → 1"]);
        assert_eq!(texts(get("enum:mood")), vec!["缺少取值 'b'"]);
        assert_eq!(get("function:f()").status, Status::Same);
        assert!(!get("function:f()").syncable);
    }

    #[test]
    fn include_exclude() {
        let s = snap(
            DbKind::Sqlite,
            vec![
                table("orders", vec![col("id", "INTEGER")]),
                table("tmp_x", vec![col("id", "INTEGER")]),
            ],
        );
        let opts = DiffOptions {
            exclude: vec!["tmp_*".into()],
            ..Default::default()
        };
        let r = compare(&s, &snap(DbKind::Sqlite, vec![]), &opts, &[]);
        assert_eq!(
            r.iter().map(|o| o.name.as_str()).collect::<Vec<_>>(),
            vec!["orders"]
        );
    }

    #[test]
    fn sqlite_declared_types_are_notes() {
        let r = diff(
            DbKind::Sqlite,
            vec![table(
                "t",
                vec![col("id", "INTEGER"), col("n", "VARCHAR(20)")],
            )],
            vec![table("t", vec![col("id", "INTEGER"), col("n", "TEXT")])],
        );
        assert_eq!(r[0].status, Status::Same);
        assert_eq!(r[0].notes.len(), 1);
    }
}
