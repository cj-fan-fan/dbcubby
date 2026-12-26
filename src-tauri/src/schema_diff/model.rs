//! What a structure comparison reads, compares and reports.

use serde::{Deserialize, Serialize};

use crate::design::model::TableDesign;
use crate::drivers::DbKind;

/// One side of a comparison: a connection and its database (PostgreSQL: and schema), or a
/// saved snapshot, or a `.sql` file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Side {
    /// Live: the connection. Snapshot: the connection it was taken from (may be gone).
    /// `.sql` file: empty.
    pub conn_id: String,
    pub database: String,
    /// PostgreSQL schema (`public` when missing); `None` for MySQL and SQLite. `.sql` file:
    /// the schema to read after running it (`None`: the other side's).
    #[serde(default)]
    pub schema: Option<String>,
    /// A saved structure snapshot (its id) instead of the live database.
    #[serde(default)]
    pub snapshot: Option<String>,
    /// A `.sql` file instead of the live database.
    #[serde(default)]
    pub sql_file: Option<SqlFileSide>,
}

impl Side {
    pub fn live(conn_id: &str, database: &str, schema: Option<&str>) -> Self {
        Self {
            conn_id: conn_id.into(),
            database: database.into(),
            schema: schema.map(str::to_owned),
            snapshot: None,
            sql_file: None,
        }
    }

    /// A database to read (and to run a script against), not a snapshot or a file.
    pub fn is_live(&self) -> bool {
        self.snapshot.is_none() && self.sql_file.is_none()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SqlFileSide {
    pub path: String,
    /// Connection whose server runs the file in a temporary database (never a production
    /// one); `None`: SQLite, in memory.
    #[serde(default)]
    pub runner: Option<String>,
}

/// Everything read from one side, in a few catalog queries. Also what a saved structure
/// snapshot keeps (`snapshot_file.rs`): every field has a default so files written before a
/// field existed still read.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Snapshot {
    pub kind: Option<DbKind>,
    pub database: String,
    pub schema: Option<String>,
    pub server_version: String,
    pub tables: Vec<TableDesign>,
    pub views: Vec<ViewDef>,
    /// PostgreSQL sequences that no column owns (serial and identity sequences belong to
    /// their columns and are compared there).
    pub sequences: Vec<SequenceDef>,
    /// PostgreSQL enum types of the schema.
    pub enums: Vec<EnumDef>,
    /// Functions, procedures and triggers: compared, never synchronized.
    pub routines: Vec<RoutineDef>,
    /// Views (and tables) each view reads from, by name.
    pub view_deps: Vec<(String, String)>,
    /// Rows per table (estimates), for the warnings of dropping a table.
    pub rows: Vec<(String, u64)>,
    /// What the read left out.
    pub notes: Vec<String>,
    pub read_ms: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ViewDef {
    pub name: String,
    /// The query (`SELECT …`), without `CREATE VIEW … AS`. MySQL: own-database qualifiers
    /// taken out, so the text means the same in another database.
    pub definition: String,
    /// PostgreSQL materialized view.
    pub materialized: bool,
    /// MySQL `WITH CASCADED / LOCAL CHECK OPTION` (`NONE` otherwise).
    pub check_option: Option<String>,
    pub comment: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SequenceDef {
    pub name: String,
    pub data_type: String,
    pub start: String,
    pub increment: String,
    pub min: String,
    pub max: String,
    pub cache: String,
    pub cycle: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct EnumDef {
    pub name: String,
    pub labels: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ObjectKind {
    Table,
    View,
    Sequence,
    Enum,
    Function,
    Procedure,
    Trigger,
}

impl ObjectKind {
    pub fn word(self) -> &'static str {
        match self {
            ObjectKind::Table => trs!(SCHEMA_DIFF_TABLE),
            ObjectKind::View => trs!(SCHEMA_DIFF_VIEW),
            ObjectKind::Sequence => trs!(SCHEMA_DIFF_SEQUENCE),
            ObjectKind::Enum => trs!(SCHEMA_DIFF_ENUM_TYPE),
            ObjectKind::Function => trs!(SCHEMA_DIFF_FUNCTION),
            ObjectKind::Procedure => trs!(SCHEMA_DIFF_PROCEDURE),
            ObjectKind::Trigger => trs!(SCHEMA_DIFF_TRIGGER),
        }
    }

    /// Whether a sync script can create / change / drop it (routines and triggers: no).
    pub fn syncable(self) -> bool {
        !matches!(
            self,
            ObjectKind::Function | ObjectKind::Procedure | ObjectKind::Trigger
        )
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct RoutineDef {
    pub kind: Option<ObjectKind>,
    /// Functions: `name(argument types)` (PostgreSQL overloads differ by their arguments).
    pub name: String,
    /// Triggers: their table.
    pub table: Option<String>,
    /// The whole `CREATE …` text, for showing.
    pub definition: String,
}

/// What to compare and what to look past.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct DiffOptions {
    pub tables: bool,
    pub views: bool,
    /// PostgreSQL sequences and enum types.
    pub sequences: bool,
    pub enums: bool,
    /// Functions, procedures, triggers (shown, not synchronized).
    pub routines: bool,
    pub ignore_column_order: bool,
    pub ignore_comments: bool,
    /// MySQL character sets and collations (PostgreSQL / SQLite column collations too).
    pub ignore_charset: bool,
    /// Object names to keep (`*` and `?` wildcards, case-insensitive); empty = all.
    pub include: Vec<String>,
    /// Object names to leave out.
    pub exclude: Vec<String>,
}

impl Default for DiffOptions {
    fn default() -> Self {
        Self {
            tables: true,
            views: true,
            sequences: true,
            enums: true,
            routines: true,
            ignore_column_order: true,
            ignore_comments: false,
            ignore_charset: false,
            include: Vec::new(),
            exclude: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Status {
    /// Only in the source: created by a sync.
    OnlySource,
    /// Only in the target: dropped by a sync (not selected by default).
    OnlyTarget,
    Different,
    Same,
}

/// One difference, in words: `列 amount：decimal(10,2) → decimal(12,2)`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Change {
    pub text: String,
    /// Loses data when synchronized (dropping, narrowing).
    pub danger: bool,
}

/// An index or constraint defined the same on both sides under another name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NameOnly {
    /// `索引`, `唯一约束`, `检查约束`, `外键`, `主键`.
    pub what: String,
    pub source: String,
    pub target: String,
}

/// A column only in the target and one only in the source that may be the same column
/// renamed (same type at the same place). Only a suggestion: the user decides.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RenameHint {
    /// Column of the target (the old name).
    pub from: String,
    /// Column of the source (the new name).
    pub to: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ObjectDiff {
    /// `table:orders`, unique in the result.
    pub key: String,
    pub kind: ObjectKind,
    pub name: String,
    pub status: Status,
    pub changes: Vec<Change>,
    /// Remarks that are not differences (declared type spelled differently with the same
    /// affinity, column order that PostgreSQL cannot change…).
    pub notes: Vec<String>,
    pub name_only: Vec<NameOnly>,
    /// Tables: columns only in the target / only in the source (for marking renames).
    pub dropped_columns: Vec<String>,
    pub added_columns: Vec<String>,
    pub rename_hints: Vec<RenameHint>,
    pub source_ddl: Option<String>,
    pub target_ddl: Option<String>,
    pub syncable: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SideInfo {
    pub database: String,
    pub schema: Option<String>,
    pub server_version: String,
    pub read_ms: u64,
    pub tables: usize,
    pub notes: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DiffResult {
    /// Handle of the snapshots kept for the script (`schema_diff_script`).
    pub id: String,
    pub kind: DbKind,
    pub objects: Vec<ObjectDiff>,
    pub source: SideInfo,
    pub target: SideInfo,
    /// Reading both sides and comparing, end to end.
    pub elapsed_ms: u64,
    pub compare_ms: u64,
}

/// What the user picked for the script.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Selection {
    /// Object keys to synchronize.
    pub objects: Vec<String>,
    /// Column renames marked by the user: table → [(target column, source column)].
    pub renames: Vec<ColumnRename>,
    /// Tables whose same-definition indexes / constraints take the source's names.
    pub rename_names: Vec<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ColumnRename {
    pub table: String,
    pub from: String,
    pub to: String,
}
