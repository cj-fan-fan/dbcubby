//! Putting two sets of notes together, item by item: a table's text, a column (含义、单位、
//! 值、备注 together), a term, an example. Used by the Markdown import (conflicts are shown
//! one by one and the owner picks), the connection import (the file wins) and the import from
//! database comments (only fills what is empty).

use serde::{Deserialize, Serialize};

use super::model::{ColumnNote, DbNotes, Example, TableNote, Term};

/// One thing two sets of notes may disagree on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", tag = "type")]
pub enum ItemKey {
    Table {
        schema: Option<String>,
        table: String,
    },
    Column {
        schema: Option<String>,
        table: String,
        column: String,
    },
    Term {
        name: String,
    },
    Example {
        title: String,
    },
}

impl ItemKey {
    pub fn label(&self) -> String {
        let t = |s: &Option<String>, n: &str| match s {
            Some(s) => format!("{s}.{n}"),
            None => n.to_owned(),
        };
        match self {
            ItemKey::Table { schema, table } => {
                tr!(NOTES_DESCRIPTION_TABLE, table = t(schema, table))
            }
            ItemKey::Column {
                schema,
                table,
                column,
            } => tr!(NOTES_COLUMN_TABLE_COLUMN, table = t(schema, table), column),
            ItemKey::Term { name } => tr!(NOTES_TERM_LABEL, name),
            ItemKey::Example { title } => tr!(NOTES_EXAMPLE_TITLE, title),
        }
    }
}

/// Both sides of a conflict, as text to show.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Conflict {
    pub index: usize,
    pub key: ItemKey,
    pub label: String,
    pub mine: String,
    pub theirs: String,
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MergeSummary {
    /// Items only the incoming side has (taken as they are).
    pub added: usize,
    /// Items both have, with the same content.
    pub same: usize,
    pub conflicts: Vec<Conflict>,
}

pub fn column_text(c: &ColumnNote) -> String {
    let mut lines = Vec::new();
    if !c.meaning.is_empty() {
        lines.push(tr!(NOTES_MEANING_MEANING, meaning = c.meaning));
    }
    if !c.unit.is_empty() {
        lines.push(tr!(NOTES_UNIT_UNIT, unit = c.unit));
    }
    for v in &c.values {
        lines.push(tr!(
            NOTES_VALUE_VALUE_LABEL,
            value = v.value,
            label = v.label
        ));
    }
    if !c.remark.is_empty() {
        lines.push(tr!(NOTES_REMARK_REMARK, remark = c.remark));
    }
    lines.join("\n")
}

pub fn term_text(t: &Term) -> String {
    let mut s = t.definition.clone();
    if !t.sql.is_empty() {
        s.push_str(&tr!(NOTES_SQL_SQL, sql = t.sql));
    }
    if !t.tables.is_empty() {
        s.push_str(&tr!(
            NOTES_RELATED_TABLES,
            tables = t.tables.join(trs!(NOTES_MD_RELATED_SEP))
        ));
    }
    s
}

fn example_text(e: &Example) -> String {
    if e.note.is_empty() {
        e.sql.clone()
    } else {
        format!("{}\n{}", e.note, e.sql)
    }
}

/// Compares `theirs` with `mine`.
pub fn compare(mine: &DbNotes, theirs: &DbNotes) -> MergeSummary {
    let mut s = MergeSummary::default();
    let conflict = |s: &mut MergeSummary, key: ItemKey, mine: String, theirs: String| {
        let index = s.conflicts.len();
        s.conflicts.push(Conflict {
            index,
            label: key.label(),
            key,
            mine,
            theirs,
        });
    };
    for t in &theirs.tables {
        let m = mine
            .tables
            .iter()
            .find(|x| x.schema == t.schema && x.name == t.name);
        if !t.text.is_empty() {
            match m.map(|m| m.text.as_str()).filter(|x| !x.is_empty()) {
                None => s.added += 1,
                Some(x) if x == t.text => s.same += 1,
                Some(x) => conflict(
                    &mut s,
                    ItemKey::Table {
                        schema: t.schema.clone(),
                        table: t.name.clone(),
                    },
                    x.to_owned(),
                    t.text.clone(),
                ),
            }
        }
        for c in &t.columns {
            match m
                .and_then(|m| m.columns.iter().find(|x| x.name == c.name))
                .filter(|x| !x.is_empty())
            {
                None => s.added += 1,
                Some(x) if x.same(c) => s.same += 1,
                Some(x) => conflict(
                    &mut s,
                    ItemKey::Column {
                        schema: t.schema.clone(),
                        table: t.name.clone(),
                        column: c.name.clone(),
                    },
                    column_text(x),
                    column_text(c),
                ),
            }
        }
    }
    for t in &theirs.terms {
        match mine.terms.iter().find(|x| x.name == t.name) {
            None => s.added += 1,
            Some(x) if x.same(t) => s.same += 1,
            Some(x) => conflict(
                &mut s,
                ItemKey::Term {
                    name: t.name.clone(),
                },
                term_text(x),
                term_text(t),
            ),
        }
    }
    for e in &theirs.examples {
        match mine.examples.iter().find(|x| x.title == e.title) {
            None => s.added += 1,
            Some(x) if x.same(e) => s.same += 1,
            Some(x) => conflict(
                &mut s,
                ItemKey::Example {
                    title: e.title.clone(),
                },
                example_text(x),
                example_text(e),
            ),
        }
    }
    s
}

/// Merges `theirs` into `mine`: items only they have are added; for conflicts, `take(key)`
/// says whether theirs replaces mine.
pub fn merge(mine: &mut DbNotes, theirs: &DbNotes, take: &dyn Fn(&ItemKey) -> bool) {
    for t in &theirs.tables {
        let m = mine.table_mut(t.schema.as_deref(), &t.name, t.kind);
        if !t.text.is_empty()
            && (m.text.is_empty()
                || m.text == t.text
                || take(&ItemKey::Table {
                    schema: t.schema.clone(),
                    table: t.name.clone(),
                }))
        {
            m.text = t.text.clone();
            m.updated_at = m.updated_at.max(t.updated_at);
        }
        for c in &t.columns {
            let key = ItemKey::Column {
                schema: t.schema.clone(),
                table: t.name.clone(),
                column: c.name.clone(),
            };
            match m.columns.iter_mut().find(|x| x.name == c.name) {
                None => m.columns.push(c.clone()),
                Some(x) if x.is_empty() || x.same(c) || take(&key) => *x = c.clone(),
                Some(_) => {}
            }
        }
    }
    for t in &theirs.terms {
        match mine.terms.iter_mut().find(|x| x.name == t.name) {
            None => mine.terms.push(Term {
                id: String::new(),
                ..t.clone()
            }),
            Some(x)
                if x.same(t)
                    || take(&ItemKey::Term {
                        name: t.name.clone(),
                    }) =>
            {
                let id = x.id.clone();
                *x = Term { id, ..t.clone() };
            }
            Some(_) => {}
        }
    }
    for e in &theirs.examples {
        match mine.examples.iter_mut().find(|x| x.title == e.title) {
            None => mine.examples.push(Example {
                id: String::new(),
                ..e.clone()
            }),
            Some(x)
                if x.same(e)
                    || take(&ItemKey::Example {
                        title: e.title.clone(),
                    }) =>
            {
                let (id, fav) = (x.id.clone(), x.favorite_id.clone());
                *x = Example {
                    id,
                    favorite_id: fav.or(e.favorite_id.clone()),
                    ..e.clone()
                };
            }
            Some(_) => {}
        }
    }
}

/// The incoming side wins every conflict (connection import).
pub fn take_all(mine: &mut DbNotes, theirs: &DbNotes) {
    merge(mine, theirs, &|_| true);
}

/// Fills only what `mine` has nothing for (import from database comments).
pub fn fill_empty(mine: &mut DbNotes, theirs: &DbNotes) -> usize {
    let before = count_filled(mine);
    merge(mine, theirs, &|_| false);
    count_filled(mine) - before
}

fn count_filled(n: &DbNotes) -> usize {
    n.tables
        .iter()
        .map(|t: &TableNote| {
            usize::from(!t.text.is_empty()) + t.columns.iter().filter(|c| !c.is_empty()).count()
        })
        .sum::<usize>()
        + n.terms.len()
        + n.examples.len()
}

#[cfg(test)]
mod tests {
    use super::super::model::{TargetKind, ValueNote};
    use super::*;

    fn sample(text: &str, meaning: &str) -> DbNotes {
        let mut n = DbNotes::default();
        let t = n.table_mut(Some("public"), "orders", TargetKind::Table);
        t.text = text.into();
        t.columns.push(ColumnNote {
            name: "status".into(),
            meaning: meaning.into(),
            ..Default::default()
        });
        n
    }

    #[test]
    fn conflicts_are_listed_one_by_one() {
        let mine = sample("订单", "状态");
        let mut theirs = sample("订单表", "状态");
        theirs
            .table_mut(Some("public"), "orders", TargetKind::Table)
            .columns
            .push(ColumnNote {
                name: "amount".into(),
                unit: "分".into(),
                ..Default::default()
            });
        theirs.terms.push(Term {
            name: "GMV".into(),
            definition: "成交总额".into(),
            ..Default::default()
        });
        let s = compare(&mine, &theirs);
        assert_eq!(s.same, 1);
        assert_eq!(s.added, 2);
        assert_eq!(s.conflicts.len(), 1);
        assert_eq!(s.conflicts[0].mine, "订单");
        assert_eq!(s.conflicts[0].theirs, "订单表");
        assert_eq!(s.conflicts[0].label, "表 public.orders 的说明");
    }

    #[test]
    fn merge_follows_the_choices() {
        let base = {
            let mut n = sample("订单", "状态");
            n.terms.push(Term {
                id: "t:1".into(),
                name: "GMV".into(),
                definition: "旧".into(),
                ..Default::default()
            });
            n
        };
        let mut theirs = sample("订单表", "订单状态");
        theirs.terms.push(Term {
            name: "GMV".into(),
            definition: "新".into(),
            ..Default::default()
        });
        // Keep mine everywhere.
        let mut keep = base.clone();
        merge(&mut keep, &theirs, &|_| false);
        assert_eq!(keep, base);
        // Take theirs for the column only.
        let mut some = base.clone();
        merge(&mut some, &theirs, &|k| matches!(k, ItemKey::Column { .. }));
        assert_eq!(some.tables[0].text, "订单");
        assert_eq!(some.tables[0].columns[0].meaning, "订单状态");
        assert_eq!(some.terms[0].definition, "旧");
        // Take everything: the term keeps its id.
        let mut all = base.clone();
        take_all(&mut all, &theirs);
        assert_eq!(all.tables[0].text, "订单表");
        assert_eq!(all.terms[0].definition, "新");
        assert_eq!(all.terms[0].id, "t:1");
    }

    #[test]
    fn fill_empty_never_overwrites() {
        let mut mine = sample("订单", "");
        mine.normalize().unwrap();
        let mut theirs = sample("来自注释", "状态（注释）");
        theirs
            .table_mut(Some("public"), "orders", TargetKind::Table)
            .columns
            .push(ColumnNote {
                name: "kind".into(),
                values: vec![ValueNote {
                    value: "1".into(),
                    label: "a".into(),
                }],
                ..Default::default()
            });
        let n = fill_empty(&mut mine, &theirs);
        assert_eq!(n, 2);
        assert_eq!(mine.tables[0].text, "订单");
        assert_eq!(
            mine.tables[0].column("status").unwrap().meaning,
            "状态（注释）"
        );
    }
}
