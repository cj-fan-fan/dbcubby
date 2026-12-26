//! What a database's notes are: tables (collections, Redis key patterns) with their columns
//! (field paths), terms and metrics, example queries. Kept per connection and database; the
//! sensitive marks are not here — they stay in the agent access list (`agent/access.json`),
//! the one place 1.7.0 reads them from.

use serde::{Deserialize, Serialize};

use crate::error::{DbError, DbResult};

pub const MAX_TEXT_CHARS: usize = 4000;
pub const MAX_LINE_CHARS: usize = 500;
pub const MAX_VALUES: usize = 200;
pub const MAX_SQL_CHARS: usize = 20_000;
/// Longest stored value a value meaning can be about.
pub const MAX_VALUE_CHARS: usize = 200;

/// The meaning of one stored value of a column (`1` = 待支付).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ValueNote {
    pub value: String,
    pub label: String,
}

/// A column of a table, a field path of a collection.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ColumnNote {
    pub name: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub meaning: String,
    /// 元、分、秒、UTC 时间…
    #[serde(skip_serializing_if = "String::is_empty")]
    pub unit: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub values: Vec<ValueNote>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub remark: String,
    #[serde(skip_serializing_if = "is_zero")]
    pub updated_at: i64,
}

fn is_zero(n: &i64) -> bool {
    *n == 0
}

impl ColumnNote {
    pub fn is_empty(&self) -> bool {
        self.meaning.is_empty()
            && self.unit.is_empty()
            && self.values.is_empty()
            && self.remark.is_empty()
    }

    /// Same content (the time it was written aside).
    pub fn same(&self, other: &ColumnNote) -> bool {
        self.meaning == other.meaning
            && self.unit == other.unit
            && self.values == other.values
            && self.remark == other.remark
    }

    /// The label of `value`, if the notes give one.
    pub fn label_of(&self, value: &str) -> Option<&str> {
        self.values
            .iter()
            .find(|v| v.value == value)
            .map(|v| v.label.as_str())
    }

    /// One line for a database comment / a completion popup: 含义（单位）；1=待支付，2=已支付；备注.
    pub fn summary(&self) -> String {
        let mut parts = Vec::new();
        let mut head = self.meaning.clone();
        if !self.unit.is_empty() {
            if head.is_empty() {
                head = tr!(NOTES_UNIT_UNIT, unit = self.unit);
            } else {
                head = tr!(NOTES_HEAD_UNIT, head, unit = self.unit);
            }
        }
        if !head.is_empty() {
            parts.push(head);
        }
        if !self.values.is_empty() {
            parts.push(
                self.values
                    .iter()
                    .map(|v| format!("{}={}", v.value, v.label))
                    .collect::<Vec<_>>()
                    .join(trs!(NOTES_LIST_SEP)),
            );
        }
        if !self.remark.is_empty() {
            parts.push(self.remark.clone());
        }
        parts.join(trs!(NOTES_CLAUSE_SEP))
    }
}

/// What a note is about: a table / view, a MongoDB collection, a Redis key pattern.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TargetKind {
    #[default]
    Table,
    Collection,
    KeyPattern,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct TableNote {
    /// PostgreSQL schema.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub schema: Option<String>,
    /// Table, collection or key pattern (`user:*:profile`).
    pub name: String,
    #[serde(skip_serializing_if = "is_table")]
    pub kind: TargetKind,
    /// What the table holds and what it means for the business.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub text: String,
    /// Sorted by name.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub columns: Vec<ColumnNote>,
    #[serde(skip_serializing_if = "is_zero")]
    pub updated_at: i64,
}

fn is_table(k: &TargetKind) -> bool {
    *k == TargetKind::Table
}

impl TableNote {
    pub fn is_empty(&self) -> bool {
        self.text.is_empty() && self.columns.iter().all(ColumnNote::is_empty)
    }

    pub fn column(&self, name: &str) -> Option<&ColumnNote> {
        self.columns.iter().find(|c| c.name == name).or_else(|| {
            self.columns
                .iter()
                .find(|c| c.name.eq_ignore_ascii_case(name))
        })
    }

    pub fn key(&self) -> (Option<&str>, &str) {
        (self.schema.as_deref(), self.name.as_str())
    }

    /// `schema.table` or `table`.
    pub fn display(&self) -> String {
        match &self.schema {
            Some(s) => format!("{s}.{}", self.name),
            None => self.name.clone(),
        }
    }
}

/// A business term or metric: 活跃用户 = 30 天内有订单的用户.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Term {
    pub id: String,
    pub name: String,
    /// One sentence.
    pub definition: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub sql: String,
    /// Related tables (`schema.table` or `table`).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub tables: Vec<String>,
    #[serde(skip_serializing_if = "is_zero")]
    pub updated_at: i64,
}

impl Term {
    pub fn same(&self, other: &Term) -> bool {
        self.name == other.name
            && self.definition == other.definition
            && self.sql == other.sql
            && self.tables == other.tables
    }
}

/// A saved query the owner picked as an example for AI, with a sentence about it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Example {
    pub id: String,
    /// The favorite it was picked from (unchecking it there removes the example).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub favorite_id: Option<String>,
    pub title: String,
    pub sql: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub note: String,
    #[serde(skip_serializing_if = "is_zero")]
    pub updated_at: i64,
}

impl Example {
    pub fn same(&self, other: &Example) -> bool {
        self.title == other.title && self.sql == other.sql && self.note == other.note
    }
}

/// Everything noted about one database of one connection.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct DbNotes {
    /// Sorted by (schema, name).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub tables: Vec<TableNote>,
    /// Sorted by name.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub terms: Vec<Term>,
    /// Sorted by title.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub examples: Vec<Example>,
}

impl DbNotes {
    pub fn is_empty(&self) -> bool {
        self.tables.is_empty() && self.terms.is_empty() && self.examples.is_empty()
    }

    fn table_pos(&self, schema: Option<&str>, name: &str) -> Result<usize, usize> {
        self.tables
            .binary_search_by(|t| (t.schema.as_deref(), t.name.as_str()).cmp(&(schema, name)))
    }

    /// The note of a table; exact names first, then ignoring case (and a missing schema).
    pub fn table(&self, schema: Option<&str>, name: &str) -> Option<&TableNote> {
        if let Ok(i) = self.table_pos(schema, name) {
            return Some(&self.tables[i]);
        }
        self.tables.iter().find(|t| {
            t.name.eq_ignore_ascii_case(name)
                && (schema.is_none()
                    || t.schema.is_none()
                    || t.schema
                        .as_deref()
                        .zip(schema)
                        .is_some_and(|(a, b)| a.eq_ignore_ascii_case(b)))
        })
    }

    pub fn table_mut(
        &mut self,
        schema: Option<&str>,
        name: &str,
        kind: TargetKind,
    ) -> &mut TableNote {
        let i = match self.table_pos(schema, name) {
            Ok(i) => i,
            Err(i) => {
                self.tables.insert(
                    i,
                    TableNote {
                        schema: schema.map(str::to_owned),
                        name: name.to_owned(),
                        kind,
                        ..Default::default()
                    },
                );
                i
            }
        };
        &mut self.tables[i]
    }

    pub fn term_by_name(&self, name: &str) -> Option<&Term> {
        self.terms.iter().find(|t| t.name == name)
    }

    /// Trims, drops what is empty, sorts and gives missing ids. Refuses what is too long.
    pub fn normalize(&mut self) -> DbResult<()> {
        for t in &mut self.tables {
            t.name = t.name.trim().to_owned();
            t.schema = t
                .schema
                .take()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty());
            t.text = t.text.trim().to_owned();
            check_len(&t.text, MAX_TEXT_CHARS, trs!(NOTES_TABLE_DESCRIPTION))?;
            for c in &mut t.columns {
                c.name = c.name.trim().to_owned();
                c.meaning = one_line(&c.meaning);
                c.unit = one_line(&c.unit);
                c.remark = c.remark.trim().to_owned();
                check_len(&c.meaning, MAX_LINE_CHARS, trs!(NOTES_COLUMN_MEANING))?;
                check_len(&c.unit, 50, trs!(NOTES_UNIT))?;
                check_len(&c.remark, MAX_TEXT_CHARS, trs!(NOTES_REMARK))?;
                for v in &mut c.values {
                    // The value is kept as written: `' '`, `''` and `'a  b'` are different
                    // values (and must match the grid's cells).
                    if v.value.contains(['\n', '\r']) {
                        return Err(DbError::config(tr!(
                            NOTES_VALUES_COLUMN_NAME_CANT_CONTAIN,
                            name = c.name
                        )));
                    }
                    check_len(&v.value, MAX_VALUE_CHARS, trs!(NOTES_VALUE))?;
                    v.label = one_line(&v.label);
                    check_len(&v.label, MAX_LINE_CHARS, trs!(NOTES_VALUE_MEANING))?;
                }
                c.values
                    .retain(|v| !v.value.is_empty() || !v.label.is_empty());
                if c.values.len() > MAX_VALUES {
                    return Err(DbError::config(tr!(
                        NOTES_COLUMN_CAN_DESCRIBE_MOST_MAX,
                        MAX_VALUES
                    )));
                }
                let mut seen = std::collections::HashSet::new();
                for v in &c.values {
                    if !seen.insert(v.value.clone()) {
                        return Err(DbError::config(tr!(
                            NOTES_VALUE_VALUE_COLUMN_NAME_WRITTEN,
                            name = c.name,
                            value = format!("{:?}", v.value)
                        )));
                    }
                }
            }
            t.columns.retain(|c| !c.name.is_empty() && !c.is_empty());
            t.columns.sort_by(|a, b| a.name.cmp(&b.name));
            t.columns.dedup_by(|a, b| a.name == b.name);
        }
        self.tables.retain(|t| !t.name.is_empty() && !t.is_empty());
        self.tables.sort_by(|a, b| {
            (a.schema.as_deref(), a.name.as_str()).cmp(&(b.schema.as_deref(), b.name.as_str()))
        });
        self.tables
            .dedup_by(|a, b| a.schema == b.schema && a.name == b.name);
        for t in &mut self.terms {
            t.name = one_line(&t.name);
            t.definition = t.definition.trim().to_owned();
            t.sql = t.sql.trim().to_owned();
            t.tables = t
                .tables
                .iter()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
                .collect();
            t.tables.sort();
            t.tables.dedup();
            check_len(&t.name, 100, trs!(NOTES_TERM_NAME))?;
            check_len(&t.definition, MAX_TEXT_CHARS, trs!(NOTES_TERM_DEFINITION))?;
            check_len(&t.sql, MAX_SQL_CHARS, trs!(NOTES_SQL_SNIPPET))?;
            if t.id.is_empty() {
                t.id = new_id("t");
            }
        }
        self.terms.retain(|t| !t.name.is_empty());
        self.terms
            .sort_by(|a, b| a.name.cmp(&b.name).then(a.id.cmp(&b.id)));
        for e in &mut self.examples {
            e.title = one_line(&e.title);
            if e.title.is_empty() {
                e.title = trs!(NOTES_EXAMPLE_QUERY).into();
            }
            e.sql = e.sql.trim().to_owned();
            e.note = e.note.trim().to_owned();
            check_len(&e.sql, MAX_SQL_CHARS, trs!(NOTES_EXAMPLE_QUERY))?;
            check_len(&e.note, MAX_TEXT_CHARS, trs!(NOTES_EXAMPLE_NOTE))?;
            if e.id.is_empty() {
                e.id = new_id("e");
            }
        }
        self.examples.retain(|e| !e.sql.is_empty());
        self.examples
            .sort_by(|a, b| a.title.cmp(&b.title).then(a.id.cmp(&b.id)));
        Ok(())
    }
}

pub fn new_id(prefix: &str) -> String {
    format!(
        "{prefix}:{}",
        &uuid::Uuid::new_v4().simple().to_string()[..12]
    )
}

fn one_line(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn check_len(s: &str, max: usize, what: &str) -> DbResult<()> {
    if s.chars().count() > max {
        return Err(DbError::config(tr!(
            NOTES_WHAT_CAN_MOST_MAX_CHARACTERS,
            what,
            max
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_sorts_and_drops_empty() {
        let mut n = DbNotes {
            tables: vec![
                TableNote {
                    name: "z".into(),
                    text: " 说明 ".into(),
                    ..Default::default()
                },
                TableNote {
                    name: "a".into(),
                    ..Default::default()
                },
                TableNote {
                    schema: Some("public".into()),
                    name: "orders".into(),
                    columns: vec![
                        ColumnNote {
                            name: "status".into(),
                            meaning: "状态\n 订单".into(),
                            ..Default::default()
                        },
                        ColumnNote {
                            name: "empty".into(),
                            ..Default::default()
                        },
                        ColumnNote {
                            name: "amount".into(),
                            unit: "分".into(),
                            ..Default::default()
                        },
                    ],
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        n.normalize().unwrap();
        let names: Vec<String> = n.tables.iter().map(TableNote::display).collect();
        assert_eq!(names, ["z", "public.orders"]);
        let o = n.table(Some("public"), "orders").unwrap();
        assert_eq!(o.columns.len(), 2);
        assert_eq!(o.columns[0].name, "amount");
        assert_eq!(o.column("status").unwrap().meaning, "状态 订单");
        assert_eq!(n.table(None, "Z").unwrap().text, "说明");
    }

    #[test]
    fn duplicate_values_are_refused() {
        let mut n = DbNotes::default();
        n.table_mut(None, "t", TargetKind::Table)
            .columns
            .push(ColumnNote {
                name: "s".into(),
                values: vec![
                    ValueNote {
                        value: "1".into(),
                        label: "a".into(),
                    },
                    ValueNote {
                        value: "1".into(),
                        label: "b".into(),
                    },
                ],
                ..Default::default()
            });
        assert!(n.normalize().is_err());
    }

    #[test]
    fn values_are_kept_as_written() {
        let mut n = DbNotes::default();
        n.table_mut(None, "t", TargetKind::Table)
            .columns
            .push(ColumnNote {
                name: "c".into(),
                values: vec![
                    ValueNote {
                        value: " ".into(),
                        label: "空格".into(),
                    },
                    ValueNote {
                        value: "".into(),
                        label: "空串".into(),
                    },
                    ValueNote {
                        value: "a  b".into(),
                        label: " 两个  空格 ".into(),
                    },
                ],
                ..Default::default()
            });
        n.normalize().unwrap();
        let c = n.table(None, "t").unwrap().column("c").unwrap();
        assert_eq!(c.label_of(" "), Some("空格"));
        assert_eq!(c.label_of(""), Some("空串"));
        assert_eq!(c.label_of("a  b"), Some("两个 空格"));
        let mut bad = n.clone();
        bad.tables[0].columns[0].values.push(ValueNote {
            value: "x\ny".into(),
            label: "l".into(),
        });
        assert!(bad.normalize().is_err());
        let mut long = n.clone();
        long.tables[0].columns[0].values.push(ValueNote {
            value: "v".repeat(MAX_VALUE_CHARS + 1),
            label: "l".into(),
        });
        assert!(long.normalize().is_err());
    }

    #[test]
    fn summary_line() {
        let c = ColumnNote {
            name: "status".into(),
            meaning: "订单状态".into(),
            unit: "".into(),
            values: vec![
                ValueNote {
                    value: "1".into(),
                    label: "待支付".into(),
                },
                ValueNote {
                    value: "2".into(),
                    label: "已支付".into(),
                },
            ],
            remark: "3 已废弃".into(),
            updated_at: 0,
        };
        assert_eq!(c.summary(), "订单状态；1=待支付，2=已支付；3 已废弃");
        assert_eq!(c.label_of("2"), Some("已支付"));
        let u = ColumnNote {
            name: "amount".into(),
            meaning: "金额".into(),
            unit: "分".into(),
            ..Default::default()
        };
        assert_eq!(u.summary(), "金额（分）");
    }
}
