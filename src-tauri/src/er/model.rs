//! What the ER diagram shows, as sent to the frontend (mirrored in `src/lib/er.ts`).

use serde::{Deserialize, Serialize};

use crate::design::model::FkAction;
use crate::drivers::DbKind;

/// A table by schema (PostgreSQL schema, MySQL database of a cross-database key; `None` for
/// SQLite and for MySQL tables of the database shown) and name.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TableKey {
    pub schema: Option<String>,
    pub name: String,
}

impl TableKey {
    pub fn new(schema: Option<&str>, name: &str) -> Self {
        Self {
            schema: schema.map(str::to_owned),
            name: name.to_owned(),
        }
    }

    /// `schema.name` / `name`, for messages and ids.
    pub fn display(&self) -> String {
        match &self.schema {
            Some(s) => format!("{s}.{}", self.name),
            None => self.name.clone(),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ErColumn {
    pub name: String,
    /// As the database prints it (`character varying(40)`, `int unsigned`, `TEXT`).
    pub data_type: String,
    pub nullable: bool,
    #[serde(default)]
    pub comment: Option<String>,
    /// Part of the primary key.
    #[serde(default)]
    pub pk: bool,
    /// In a declared foreign key.
    #[serde(default)]
    pub fk: bool,
    /// Unique by itself (a one-column unique constraint or unique index).
    #[serde(default)]
    pub unique: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ErTable {
    #[serde(flatten)]
    pub key: TableKey,
    #[serde(default)]
    pub comment: Option<String>,
    pub columns: Vec<ErColumn>,
    /// Column names in key order.
    #[serde(default)]
    pub primary_key: Vec<String>,
    /// Unique constraints and full unique indexes (not partial, no expressions), by column names.
    #[serde(default)]
    pub uniques: Vec<Vec<String>>,
    /// Outside the database / schema shown: here because a foreign key crosses into it.
    #[serde(default)]
    pub external: bool,
    /// The catalog's row estimate (PostgreSQL `reltuples`, MySQL `TABLE_ROWS`); `None` when unknown.
    #[serde(default)]
    pub rows: Option<u64>,
}

impl ErTable {
    pub fn column(&self, name: &str) -> Option<&ErColumn> {
        self.columns.iter().find(|c| c.name == name)
    }
}

/// A foreign key (or a guessed one): `from` (the referencing, "many" side) → `to` (the
/// referenced, "one" side).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Relation {
    /// Stable within a model: `fk:<schema.table>:<name or position>`, `inferred:<schema.table>.<column>`.
    pub id: String,
    /// Constraint name; empty when the database has none (SQLite keys declared without CONSTRAINT).
    pub name: String,
    pub from: TableKey,
    pub from_columns: Vec<String>,
    pub to: TableKey,
    pub to_columns: Vec<String>,
    pub on_update: FkAction,
    pub on_delete: FkAction,
    /// The referencing columns are unique: at most one row per referenced row.
    pub one_to_one: bool,
    /// A referencing column can be NULL: the row may have no referenced row.
    pub optional: bool,
    /// Guessed from column names, not declared.
    #[serde(default)]
    pub inferred: bool,
}

impl Relation {
    pub fn self_reference(&self) -> bool {
        self.from == self.to
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ErModel {
    pub kind: DbKind,
    pub database: String,
    /// The schema asked for; `None` = the whole database.
    pub schema: Option<String>,
    /// Sorted by schema, then name; external tables included.
    pub tables: Vec<ErTable>,
    /// Declared foreign keys.
    pub relations: Vec<Relation>,
    /// Guessed from column names (`customer_id` → `customers.id`); shown only when asked for.
    pub inferred: Vec<Relation>,
    /// What the diagram leaves out (views, partitions…).
    pub notes: Vec<String>,
    /// Time spent reading the catalogs.
    pub elapsed_ms: u64,
}

impl ErModel {
    pub fn table(&self, key: &TableKey) -> Option<&ErTable> {
        self.tables.iter().find(|t| &t.key == key)
    }
}
