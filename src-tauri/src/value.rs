//! Values sent to the frontend.
//!
//! Rules (see docs/architecture.md):
//! - Every non-NULL scalar is sent as a **string**. JavaScript numbers lose precision past
//!   2^53, so BIGINT / DECIMAL / NUMERIC must never become JS numbers.
//! - NULL is JSON `null`, which is distinct from the empty string `""`.
//! - Binary values are `{ "blob": { "len": n, "hex": "<first bytes>" } }`.

use serde::{Deserialize, Serialize};

/// How many leading bytes of a BLOB are sent as a hex preview.
pub const BLOB_PREVIEW_BYTES: usize = 32;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Cell {
    Null,
    Text(String),
    Blob { blob: BlobPreview },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BlobPreview {
    /// Total length in bytes.
    pub len: usize,
    /// Lower-case hex of the first `BLOB_PREVIEW_BYTES` bytes.
    pub hex: String,
}

impl Cell {
    pub fn text(s: impl Into<String>) -> Self {
        Cell::Text(s.into())
    }

    pub fn blob(bytes: &[u8]) -> Self {
        Cell::Blob {
            blob: BlobPreview {
                len: bytes.len(),
                hex: hex_prefix(bytes, BLOB_PREVIEW_BYTES),
            },
        }
    }

    /// Like [`Cell::blob`] but for data that is already hex encoded (e.g. PostgreSQL `bytea`
    /// in text form `\xdeadbeef`). Avoids decoding the whole value just to re-encode it.
    pub fn blob_from_hex(hex: &str) -> Self {
        let hex = hex.trim_start_matches("\\x");
        let preview_chars = (BLOB_PREVIEW_BYTES * 2).min(hex.len());
        Cell::Blob {
            blob: BlobPreview {
                len: hex.len() / 2,
                hex: hex[..preview_chars].to_ascii_lowercase(),
            },
        }
    }
}

pub fn hex_prefix(bytes: &[u8], max: usize) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let take = bytes.len().min(max);
    let mut out = String::with_capacity(take * 2);
    for b in &bytes[..take] {
        out.push(DIGITS[(b >> 4) as usize] as char);
        out.push(DIGITS[(b & 0x0f) as usize] as char);
    }
    out
}

/// Coarse value category of a column. Only used by the UI for alignment and styling.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ValueKind {
    Number,
    Text,
    Bool,
    Temporal,
    Json,
    Binary,
    Other,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ColumnMeta {
    pub name: String,
    /// Declared / server type name, empty if unknown (e.g. SQLite expressions).
    pub type_name: String,
    pub kind: ValueKind,
    /// Where a query result's column comes from, as the driver reports it (`None`: an
    /// expression, or unknown). Decides which columns of a query result can be edited
    /// (`result_edit.rs`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub origin: Option<ColumnOrigin>,
}

/// The table column a result column was read from, as the server / library reports it:
/// - PostgreSQL: `RowDescription`'s table OID and column number (names resolved later);
/// - MySQL: the column definition's `schema`, `org_table`, `org_name` and `table` (the alias
///   in the query: one table joined twice has two aliases);
/// - SQLite: `sqlite3_column_database_name` / `_table_name` / `_origin_name`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ColumnOrigin {
    /// MySQL schema / SQLite database (`main`, `temp`, an attached name).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub database: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub table: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub column: Option<String>,
    /// MySQL: the table's name in the query (its alias), which tells two uses apart.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alias: Option<String>,
    /// PostgreSQL `pg_class` OID.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub table_oid: Option<u32>,
    /// PostgreSQL `attnum`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attnum: Option<i16>,
}

impl ColumnMeta {
    pub fn new(name: impl Into<String>, type_name: impl Into<String>) -> Self {
        let type_name = type_name.into();
        let kind = kind_from_type_name(&type_name);
        Self {
            name: name.into(),
            type_name,
            kind,
            origin: None,
        }
    }

    pub fn with_origin(mut self, origin: Option<ColumnOrigin>) -> Self {
        self.origin = origin;
        self
    }
}

/// Classifies a type name from any SQL dialect. Uses SQLite's affinity rules as a base
/// (substring matching), which also works for PostgreSQL / MySQL type names.
pub fn kind_from_type_name(type_name: &str) -> ValueKind {
    let t = type_name.to_ascii_uppercase();
    // Arrays: `_int4` (PostgreSQL wire names), `integer[]` (format_type), `ARRAY`
    // (information_schema). Checked first so `_int4` doesn't read as a number.
    if t.is_empty() || t.starts_with('_') || t.ends_with("[]") || t == "ARRAY" {
        return ValueKind::Other;
    }
    if t.contains("BOOL") {
        ValueKind::Bool
    } else if t.contains("DATE") || t.contains("TIME") || t.contains("INTERVAL") || t == "YEAR" {
        ValueKind::Temporal
    } else if t.starts_with("ENUM") || t == "SET" || t.starts_with("SET(") {
        ValueKind::Text
    } else if t.contains("POINT") || t.contains("POLYGON") || t.contains("GEOM") {
        ValueKind::Other
    } else if t.contains("INT")
        || t.contains("REAL")
        || t.contains("FLOA")
        || t.contains("DOUB")
        || t.contains("NUM")
        || t.contains("DEC")
        || t.contains("MONEY")
        || t == "OID"
        || t == "SERIAL"
        || t == "BIGSERIAL"
    {
        ValueKind::Number
    } else if t.contains("JSON") {
        ValueKind::Json
    } else if t.contains("BLOB") || t.contains("BYTEA") || t.contains("BINARY") {
        ValueKind::Binary
    } else if t.contains("CHAR") || t.contains("TEXT") || t.contains("CLOB") || t == "UUID" {
        ValueKind::Text
    } else {
        ValueKind::Other
    }
}

/// A value read in full for exports and dumps (never sent to the frontend): BLOBs whole.
#[derive(Debug, Clone, PartialEq)]
pub enum RawValue {
    Null,
    Text(String),
    Bytes(Vec<u8>),
    /// SQLite storage classes, kept as stored (a column's declared type does not bind them).
    Int(i64),
    Real(f64),
}

/// What [`crate::drivers::RelationalConnection::stream_rows`] sends: the columns once, then
/// rows in batches.
#[derive(Debug)]
pub enum RowBatch {
    Columns(Vec<ColumnMeta>),
    Rows(Vec<Vec<RawValue>>),
}

/// Result of a statement or a page of table data.
#[derive(Debug, Clone, Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct QueryResult {
    pub columns: Vec<ColumnMeta>,
    pub rows: Vec<Vec<Cell>>,
    /// True when more rows can be fetched with `fetch_more` (or the next page exists).
    pub has_more: bool,
    /// Rows affected for INSERT / UPDATE / DELETE etc. `None` for plain queries.
    pub rows_affected: Option<u64>,
    /// True when the statement returns a result set (even an empty one).
    pub is_query: bool,
    /// Milliseconds spent in the driver; filled in by the command layer.
    pub elapsed_ms: f64,
    /// Short server message to display (e.g. PostgreSQL command tag).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// SQLite tables edited by rowid: each row's rowid (see `PageRequest::rowid`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub row_ids: Option<Vec<String>>,
    /// True when rows were left out because of the row limit (`message` says how many), so
    /// the UI doesn't have to read the message to know.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub capped: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn null_and_empty_string_serialize_differently() {
        let row = vec![Cell::Null, Cell::text(""), Cell::text("9007199254740993")];
        let json = serde_json::to_string(&row).unwrap();
        assert_eq!(json, r#"[null,"","9007199254740993"]"#);
    }

    #[test]
    fn blob_preview_is_truncated_hex_with_length() {
        let bytes: Vec<u8> = (0u8..=255).collect();
        let json = serde_json::to_value(Cell::blob(&bytes)).unwrap();
        assert_eq!(json["blob"]["len"], 256);
        assert_eq!(
            json["blob"]["hex"].as_str().unwrap().len(),
            BLOB_PREVIEW_BYTES * 2
        );
        assert!(json["blob"]["hex"].as_str().unwrap().starts_with("000102"));
    }

    #[test]
    fn blob_from_pg_hex() {
        let c = Cell::blob_from_hex("\\xDEADBEEF");
        assert_eq!(
            c,
            Cell::Blob {
                blob: BlobPreview {
                    len: 4,
                    hex: "deadbeef".into()
                }
            }
        );
    }

    #[test]
    fn type_kinds() {
        assert_eq!(kind_from_type_name("BIGINT"), ValueKind::Number);
        assert_eq!(kind_from_type_name("numeric(12,2)"), ValueKind::Number);
        assert_eq!(kind_from_type_name("character varying"), ValueKind::Text);
        assert_eq!(
            kind_from_type_name("timestamp with time zone"),
            ValueKind::Temporal
        );
        assert_eq!(kind_from_type_name("BLOB"), ValueKind::Binary);
        assert_eq!(kind_from_type_name("jsonb"), ValueKind::Json);
        // MySQL names from result metadata.
        assert_eq!(kind_from_type_name("BIGINT UNSIGNED"), ValueKind::Number);
        assert_eq!(kind_from_type_name("YEAR"), ValueKind::Temporal);
        assert_eq!(kind_from_type_name("SET"), ValueKind::Text);
        assert_eq!(kind_from_type_name("VARBINARY"), ValueKind::Binary);
        assert_eq!(kind_from_type_name("GEOMETRY"), ValueKind::Other);
        assert_eq!(kind_from_type_name(""), ValueKind::Other);
        // PostgreSQL arrays are not numbers or timestamps.
        assert_eq!(kind_from_type_name("_int4"), ValueKind::Other);
        assert_eq!(kind_from_type_name("_timestamptz"), ValueKind::Other);
        assert_eq!(kind_from_type_name("integer[]"), ValueKind::Other);
    }
}
