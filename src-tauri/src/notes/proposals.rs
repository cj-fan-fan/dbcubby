//! Notes agents propose through MCP (`propose_notes`). They wait for the owner, who accepts
//! them (as they are or edited) or rejects them; nothing an agent proposes takes effect on
//! its own.

use serde::{Deserialize, Serialize};

use super::model::{ColumnNote, DbNotes, TargetKind, Term, ValueNote};
use crate::error::{DbError, DbResult};

/// What a proposal changes: only the fields it gives.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Fields {
    /// Table text, or a term's definition.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub meaning: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unit: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub values: Option<Vec<ValueNote>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remark: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sql: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tables: Option<Vec<String>>,
}

/// Most characters of one proposal (all its fields and its reason together).
pub const MAX_ITEM_CHARS: usize = 6000;
/// Longest reason an agent can give.
pub const MAX_REASON_CHARS: usize = 500;

impl Fields {
    pub fn is_empty(&self) -> bool {
        *self == Fields::default()
    }

    /// Characters in all the fields.
    pub fn size(&self) -> usize {
        let n = |s: &Option<String>| s.as_deref().map_or(0, |s| s.chars().count());
        n(&self.text)
            + n(&self.meaning)
            + n(&self.unit)
            + n(&self.remark)
            + n(&self.sql)
            + self.values.as_ref().map_or(0, |v| {
                v.iter()
                    .map(|x| x.value.chars().count() + x.label.chars().count())
                    .sum()
            })
            + self
                .tables
                .as_ref()
                .map_or(0, |v| v.iter().map(|x| x.chars().count()).sum())
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Target {
    pub kind: TargetKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub schema: Option<String>,
    /// Table / collection / key pattern; empty for a term.
    pub table: String,
    /// Column or field path; `None` = the table itself.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub column: Option<String>,
    /// A term's name (then `table` is empty).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub term: Option<String>,
}

impl Target {
    pub fn label(&self) -> String {
        if let Some(t) = &self.term {
            return tr!(NOTES_TERM_T, t);
        }
        let table = match &self.schema {
            Some(s) => format!("{s}.{}", self.table),
            None => self.table.clone(),
        };
        let word = match self.kind {
            TargetKind::Table => trs!(NOTES_MD_TABLE),
            TargetKind::Collection => trs!(NOTES_MD_COLLECTION),
            TargetKind::KeyPattern => "key",
        };
        match &self.column {
            Some(c) => format!("{word} {table} › {c}"),
            None => format!("{word} {table}"),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Proposal {
    pub id: String,
    pub conn_id: String,
    pub conn_name: String,
    pub database: String,
    /// The MCP client that proposed it (Claude Code, Cursor…).
    pub client: String,
    pub created_at: i64,
    pub target: Target,
    pub fields: Fields,
    /// Why, in the agent's words (optional).
    #[serde(skip_serializing_if = "String::is_empty")]
    pub reason: String,
}

impl Proposal {
    /// Characters of what the owner has to read (fields, target, reason).
    pub fn size(&self) -> usize {
        self.fields.size()
            + self.reason.chars().count()
            + self.target.table.chars().count()
            + self
                .target
                .column
                .as_deref()
                .map_or(0, |c| c.chars().count())
            + self.target.term.as_deref().map_or(0, |c| c.chars().count())
    }
}

/// The current content of what a proposal would change, in the same shape (for the old / new
/// comparison).
pub fn current(notes: &DbNotes, t: &Target) -> Fields {
    if let Some(name) = &t.term {
        return match notes.term_by_name(name) {
            Some(x) => Fields {
                text: Some(x.definition.clone()),
                sql: Some(x.sql.clone()),
                tables: Some(x.tables.clone()),
                ..Default::default()
            },
            None => Fields::default(),
        };
    }
    let Some(tn) = notes.table(t.schema.as_deref(), &t.table) else {
        return Fields::default();
    };
    match &t.column {
        None => Fields {
            text: Some(tn.text.clone()).filter(|s| !s.is_empty()),
            ..Default::default()
        },
        Some(c) => match tn.column(c) {
            Some(c) => Fields {
                meaning: Some(c.meaning.clone()),
                unit: Some(c.unit.clone()),
                values: Some(c.values.clone()),
                remark: Some(c.remark.clone()),
                ..Default::default()
            },
            None => Fields::default(),
        },
    }
}

/// Applies `fields` to `notes` at `t`.
pub fn apply(notes: &mut DbNotes, t: &Target, f: &Fields, now: i64) -> DbResult<()> {
    if let Some(name) = &t.term {
        let idx = notes.terms.iter().position(|x| &x.name == name);
        let term = match idx {
            Some(i) => &mut notes.terms[i],
            None => {
                notes.terms.push(Term {
                    name: name.clone(),
                    ..Default::default()
                });
                notes.terms.last_mut().expect("pushed")
            }
        };
        if let Some(x) = &f.text {
            term.definition = x.clone();
        }
        if let Some(x) = &f.sql {
            term.sql = x.clone();
        }
        if let Some(x) = &f.tables {
            term.tables = x.clone();
        }
        term.updated_at = now;
        return Ok(());
    }
    if t.table.trim().is_empty() {
        return Err(DbError::config(tras!(
            AGENT_MCP_SUGGESTION_HAS_NO_TABLE_NAME
        )));
    }
    let tn = notes.table_mut(t.schema.as_deref(), &t.table, t.kind);
    tn.updated_at = now;
    match &t.column {
        None => {
            if let Some(x) = &f.text {
                tn.text = x.clone();
            }
        }
        Some(c) => {
            let col = match tn.columns.iter().position(|x| &x.name == c) {
                Some(i) => &mut tn.columns[i],
                None => {
                    tn.columns.push(ColumnNote {
                        name: c.clone(),
                        ..Default::default()
                    });
                    tn.columns.last_mut().expect("pushed")
                }
            };
            if let Some(x) = &f.meaning {
                col.meaning = x.clone();
            }
            if let Some(x) = &f.unit {
                col.unit = x.clone();
            }
            if let Some(x) = &f.values {
                col.values = x.clone();
            }
            if let Some(x) = &f.remark {
                col.remark = x.clone();
            }
            col.updated_at = now;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn apply_touches_only_given_fields() {
        let mut n = DbNotes::default();
        let t = Target {
            table: "orders".into(),
            column: Some("status".into()),
            ..Default::default()
        };
        apply(
            &mut n,
            &t,
            &Fields {
                meaning: Some("状态".into()),
                unit: Some("".into()),
                ..Default::default()
            },
            1,
        )
        .unwrap();
        apply(
            &mut n,
            &t,
            &Fields {
                values: Some(vec![ValueNote {
                    value: "1".into(),
                    label: "待支付".into(),
                }]),
                ..Default::default()
            },
            2,
        )
        .unwrap();
        n.normalize().unwrap();
        let c = n.table(None, "orders").unwrap().column("status").unwrap();
        assert_eq!(c.meaning, "状态");
        assert_eq!(c.values.len(), 1);
        let cur = current(&n, &t);
        assert_eq!(cur.meaning.as_deref(), Some("状态"));
        let term = Target {
            term: Some("GMV".into()),
            ..Default::default()
        };
        assert!(current(&n, &term).is_empty());
        apply(
            &mut n,
            &term,
            &Fields {
                text: Some("成交总额".into()),
                ..Default::default()
            },
            3,
        )
        .unwrap();
        assert_eq!(n.term_by_name("GMV").unwrap().definition, "成交总额");
        assert!(apply(&mut n, &Target::default(), &Fields::default(), 4).is_err());
        assert_eq!(t.label(), "表 orders › status");
    }
}
