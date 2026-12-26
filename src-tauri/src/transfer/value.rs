//! Values as the import / export code sees them: full values (whole BLOBs, not previews),
//! typed enough to write numbers as numbers and dates as dates, and never rounded.
//!
//! Drivers read rows as text (PostgreSQL, MySQL text protocol) or as SQLite storage classes;
//! [`XType`] says what a column holds and [`from_text`] turns the server's text into an
//! [`XValue`] without losing a digit: exact numbers that do not fit an `i64` stay text
//! ([`XValue::Decimal`]).

use serde::{Deserialize, Serialize};

use crate::drivers::DbKind;
use crate::value::{Cell, ColumnMeta, RawValue};

/// One value of a row.
#[derive(Debug, Clone, PartialEq)]
pub enum XValue {
    Null,
    Bool(bool),
    Int(i64),
    UInt(u64),
    Float(f64),
    /// Exact number as the server printed it (DECIMAL / NUMERIC, integers beyond 64 bits).
    Decimal(String),
    Text(String),
    /// JSON text as stored.
    Json(String),
    /// `YYYY-MM-DD`
    Date(String),
    /// `HH:MM:SS[.ffffff]`
    Time(String),
    /// `YYYY-MM-DD HH:MM:SS[.ffffff]` (`T` accepted too).
    DateTime(String),
    /// Like `DateTime`, with a UTC offset (`+08`, `+05:30`, `Z`).
    DateTimeTz(String),
    Bytes(Vec<u8>),
}

/// What a column holds, independent of the dialect.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum XType {
    Bool,
    /// Integers up to 32 bits (JSON numbers are safe).
    Int,
    /// 64-bit integers (BIGINT, INT8, BIGINT UNSIGNED): beyond 2^53 in JavaScript.
    BigInt,
    /// Exact decimals (DECIMAL / NUMERIC).
    Decimal,
    Float,
    Text,
    Json,
    Date,
    Time,
    DateTime,
    DateTimeTz,
    Binary,
}

impl XType {
    /// BIGINT / DECIMAL: written as strings in JSON unless asked otherwise.
    pub fn is_big(self) -> bool {
        matches!(self, XType::BigInt | XType::Decimal)
    }
}

/// A column of an exported result.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct XColumn {
    pub name: String,
    /// The database's type name (for CREATE TABLE and messages).
    pub type_name: String,
    pub xtype: XType,
}

impl XColumn {
    pub fn new(dialect: DbKind, name: impl Into<String>, type_name: impl Into<String>) -> Self {
        let type_name = type_name.into();
        Self {
            name: name.into(),
            xtype: xtype_of(dialect, &type_name),
            type_name,
        }
    }
}

/// Classifies a type name of `dialect` (PostgreSQL `typname`s from the wire, MySQL result
/// metadata names, SQLite declared types; `format_type` / `COLUMN_TYPE` spellings work too).
pub fn xtype_of(dialect: DbKind, type_name: &str) -> XType {
    let t = type_name.trim().to_ascii_lowercase();
    let base = t.split(['(', ' ']).next().unwrap_or("");
    if t.starts_with('_') || t.ends_with("[]") {
        return XType::Text; // arrays: the server's text form
    }
    match dialect {
        DbKind::Postgres => match base {
            "int2" | "int4" | "smallint" | "integer" | "int" | "serial" | "smallserial" | "oid" => {
                XType::Int
            }
            "int8" | "bigint" | "bigserial" => XType::BigInt,
            "numeric" | "decimal" => XType::Decimal,
            "float4" | "float8" | "real" | "double" => XType::Float,
            "bool" | "boolean" => XType::Bool,
            "date" => XType::Date,
            "time" | "timetz" => XType::Time,
            "timestamp" if t.contains("with time zone") => XType::DateTimeTz,
            "timestamp" => XType::DateTime,
            "timestamptz" => XType::DateTimeTz,
            "json" | "jsonb" => XType::Json,
            "bytea" => XType::Binary,
            _ => XType::Text,
        },
        DbKind::Mysql => match base {
            "tinyint" | "smallint" | "mediumint" | "int" | "integer" | "year" => XType::Int,
            "bigint" => XType::BigInt,
            "decimal" | "numeric" => XType::Decimal,
            "float" | "double" | "real" => XType::Float,
            "bool" | "boolean" => XType::Bool,
            "bit" => XType::BigInt,
            "date" => XType::Date,
            "time" => XType::Time,
            "datetime" | "timestamp" => XType::DateTime,
            "json" => XType::Json,
            "blob" | "tinyblob" | "mediumblob" | "longblob" | "binary" | "varbinary"
            | "geometry" | "vector" | "point" | "linestring" | "polygon" | "multipoint"
            | "multilinestring" | "multipolygon" | "geometrycollection" => XType::Binary,
            _ => XType::Text,
        },
        // SQLite: affinity rules on the declared type, plus the usual date / JSON names.
        _ => {
            if t.contains("bigint") || t.contains("int8") {
                XType::BigInt
            } else if t.contains("int") {
                XType::Int
            } else if t.contains("bool") {
                XType::Bool
            } else if t.contains("datetime") || t.contains("timestamp") {
                XType::DateTime
            } else if t.contains("date") {
                XType::Date
            } else if t.contains("time") {
                XType::Time
            } else if t.contains("json") {
                XType::Json
            } else if t.contains("char") || t.contains("clob") || t.contains("text") {
                XType::Text
            } else if t.contains("blob") {
                XType::Binary
            } else if t.contains("real") || t.contains("floa") || t.contains("doub") {
                XType::Float
            } else if t.contains("dec") || t.contains("num") {
                XType::Decimal
            } else {
                XType::Text
            }
        }
    }
}

/// The server's text for a column of type `xtype` as a value. Nothing is rounded: integers
/// that do not fit stay [`XValue::Decimal`], non-numbers in number columns stay text.
pub fn from_text(xtype: XType, s: &str) -> XValue {
    match xtype {
        XType::Bool => match s {
            "t" | "true" | "TRUE" | "1" => XValue::Bool(true),
            "f" | "false" | "FALSE" | "0" => XValue::Bool(false),
            _ => XValue::Text(s.to_owned()),
        },
        XType::Int | XType::BigInt => {
            if let Ok(i) = s.parse::<i64>() {
                XValue::Int(i)
            } else if let Ok(u) = s.parse::<u64>() {
                XValue::UInt(u)
            } else if is_number(s) {
                XValue::Decimal(s.to_owned())
            } else {
                XValue::Text(s.to_owned())
            }
        }
        XType::Decimal => {
            if is_number(s) {
                XValue::Decimal(s.to_owned())
            } else {
                XValue::Text(s.to_owned()) // NaN, Infinity
            }
        }
        XType::Float => match parse_float(s) {
            Some(f) => XValue::Float(f),
            None => XValue::Text(s.to_owned()),
        },
        XType::Json => XValue::Json(s.to_owned()),
        XType::Date => XValue::Date(s.to_owned()),
        XType::Time => XValue::Time(s.to_owned()),
        XType::DateTime => XValue::DateTime(s.to_owned()),
        XType::DateTimeTz => XValue::DateTimeTz(s.to_owned()),
        XType::Binary => match s.strip_prefix("\\x").and_then(crate::edit::decode_hex) {
            Some(b) => XValue::Bytes(b),
            None => XValue::Text(s.to_owned()),
        },
        XType::Text => XValue::Text(s.to_owned()),
    }
}

/// `NaN`, `Infinity`, `-Infinity` (PostgreSQL) and Rust's spellings, plus plain numbers.
pub fn parse_float(s: &str) -> Option<f64> {
    match s {
        "Infinity" | "inf" | "+Infinity" => Some(f64::INFINITY),
        "-Infinity" | "-inf" => Some(f64::NEG_INFINITY),
        "NaN" | "nan" => Some(f64::NAN),
        _ => {
            if is_number(s) {
                s.parse().ok()
            } else {
                None
            }
        }
    }
}

/// A plain decimal number: optional sign, digits, optional fraction and exponent.
pub fn is_number(s: &str) -> bool {
    let s = s.strip_prefix(['-', '+']).unwrap_or(s);
    let (mant, exp) = match s.find(['e', 'E']) {
        Some(i) => (&s[..i], Some(&s[i + 1..])),
        None => (s, None),
    };
    let mut parts = mant.splitn(2, '.');
    let int = parts.next().unwrap_or("");
    let frac = parts.next();
    let digits = |x: &str| x.bytes().all(|c| c.is_ascii_digit());
    let ok_mant =
        digits(int) && frac.is_none_or(digits) && (int.len() + frac.map_or(0, str::len)) > 0;
    let ok_exp = exp.is_none_or(|e| {
        let e = e.strip_prefix(['-', '+']).unwrap_or(e);
        !e.is_empty() && digits(e)
    });
    ok_mant && ok_exp
}

/// Significant digits of a decimal number's text (`0.000120` → 2, `-1200` → 4… trailing
/// integer zeros count, as Excel would have to store them).
pub fn significant_digits(s: &str) -> usize {
    let s = s.trim_start_matches(['-', '+']);
    let mant = s.split(['e', 'E']).next().unwrap_or("");
    let (int, frac) = mant.split_once('.').unwrap_or((mant, ""));
    let digits: String = format!("{int}{frac}");
    let trimmed = digits.trim_start_matches('0');
    // Zeros after the last non-zero digit of the fraction are not significant.
    let frac_zeros = frac.len() - frac.trim_end_matches('0').len();
    let len = trimmed.len().saturating_sub(if frac.is_empty() {
        0
    } else {
        frac_zeros.min(trimmed.len())
    });
    len.max(1)
}

/// Text of a float the way people write it: `0.1`, `1e300`, `NaN`, `Infinity`.
pub fn float_text(f: f64) -> String {
    if f.is_nan() {
        "NaN".into()
    } else if f.is_infinite() {
        if f > 0.0 {
            "Infinity".into()
        } else {
            "-Infinity".into()
        }
    } else {
        let s = format!("{f:?}");
        s.strip_suffix(".0").map(str::to_owned).unwrap_or(s)
    }
}

/// `0x…` hex of bytes (CSV, JSON, Excel).
pub fn hex_text(b: &[u8]) -> String {
    format!("0x{}", crate::value::hex_prefix(b, b.len()))
}

impl XValue {
    /// Plain text of the value (CSV cells, Markdown). `None` for NULL.
    pub fn text(&self) -> Option<String> {
        Some(match self {
            XValue::Null => return None,
            XValue::Bool(b) => if *b { "true" } else { "false" }.to_owned(),
            XValue::Int(i) => i.to_string(),
            XValue::UInt(u) => u.to_string(),
            XValue::Float(f) => float_text(*f),
            XValue::Decimal(s)
            | XValue::Text(s)
            | XValue::Json(s)
            | XValue::Date(s)
            | XValue::Time(s)
            | XValue::DateTime(s)
            | XValue::DateTimeTz(s) => s.clone(),
            XValue::Bytes(b) => hex_text(b),
        })
    }

    /// Text of a number value without allocating for the others.
    pub fn is_null(&self) -> bool {
        matches!(self, XValue::Null)
    }
}

/// A value as a driver streamed it (exports). SQLite storage classes stay what they are,
/// except 0 / 1 in a boolean column.
pub fn from_raw(xtype: XType, v: RawValue) -> XValue {
    match v {
        RawValue::Null => XValue::Null,
        RawValue::Text(s) => match xtype {
            // Most values: no reparse needed, keep the allocation.
            XType::Text => XValue::Text(s),
            XType::Json => XValue::Json(s),
            XType::Decimal if is_number(&s) => XValue::Decimal(s),
            XType::Date => XValue::Date(s),
            XType::DateTime => XValue::DateTime(s),
            XType::DateTimeTz => XValue::DateTimeTz(s),
            XType::Time => XValue::Time(s),
            _ => from_text(xtype, &s),
        },
        RawValue::Bytes(b) => XValue::Bytes(b),
        RawValue::Int(i) => match xtype {
            XType::Bool if i == 0 || i == 1 => XValue::Bool(i == 1),
            _ => XValue::Int(i),
        },
        RawValue::Real(f) => XValue::Float(f),
    }
}

/// A grid cell (copy as…) as a value. Binary cells only have a preview: complete ones (short
/// values) become bytes, longer ones `None` (the caller reports them).
pub fn from_cell(xtype: XType, cell: &Cell) -> Option<XValue> {
    match cell {
        Cell::Null => Some(XValue::Null),
        Cell::Text(s) => Some(from_text(xtype, s)),
        Cell::Blob { blob } => {
            if blob.hex.len() / 2 == blob.len {
                crate::edit::decode_hex(&blob.hex).map(XValue::Bytes)
            } else {
                None
            }
        }
    }
}

/// Columns of a grid result for `dialect`.
pub fn columns_of(dialect: DbKind, metas: &[ColumnMeta]) -> Vec<XColumn> {
    metas
        .iter()
        .map(|m| XColumn::new(dialect, m.name.clone(), m.type_name.clone()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn type_names_per_dialect() {
        assert_eq!(xtype_of(DbKind::Postgres, "int8"), XType::BigInt);
        assert_eq!(xtype_of(DbKind::Postgres, "numeric(38,10)"), XType::Decimal);
        assert_eq!(
            xtype_of(DbKind::Postgres, "timestamp with time zone"),
            XType::DateTimeTz
        );
        assert_eq!(
            xtype_of(DbKind::Postgres, "timestamp without time zone"),
            XType::DateTime
        );
        assert_eq!(xtype_of(DbKind::Postgres, "_int4"), XType::Text);
        assert_eq!(xtype_of(DbKind::Postgres, "jsonb"), XType::Json);
        assert_eq!(xtype_of(DbKind::Mysql, "BIGINT UNSIGNED"), XType::BigInt);
        assert_eq!(xtype_of(DbKind::Mysql, "DECIMAL"), XType::Decimal);
        assert_eq!(xtype_of(DbKind::Mysql, "VARBINARY"), XType::Binary);
        assert_eq!(xtype_of(DbKind::Mysql, "TIMESTAMP"), XType::DateTime);
        assert_eq!(xtype_of(DbKind::Sqlite, "BIGINT"), XType::BigInt);
        assert_eq!(xtype_of(DbKind::Sqlite, "INTEGER"), XType::Int);
        assert_eq!(xtype_of(DbKind::Sqlite, "DECIMAL(12, 2)"), XType::Decimal);
        assert_eq!(xtype_of(DbKind::Sqlite, "DATETIME"), XType::DateTime);
        assert_eq!(xtype_of(DbKind::Sqlite, "DATE"), XType::Date);
        assert_eq!(xtype_of(DbKind::Sqlite, ""), XType::Text);
    }

    #[test]
    fn text_keeps_every_digit() {
        assert_eq!(
            from_text(XType::BigInt, "9223372036854775807"),
            XValue::Int(i64::MAX)
        );
        assert_eq!(
            from_text(XType::BigInt, "18446744073709551615"),
            XValue::UInt(u64::MAX)
        );
        assert_eq!(
            from_text(XType::Decimal, "12345678901234567890.123456789"),
            XValue::Decimal("12345678901234567890.123456789".into())
        );
        assert_eq!(from_text(XType::Decimal, "NaN"), XValue::Text("NaN".into()));
        assert_eq!(from_text(XType::Bool, "t"), XValue::Bool(true));
        assert_eq!(
            from_text(XType::Binary, "\\x00ff"),
            XValue::Bytes(vec![0, 255])
        );
        assert_eq!(
            from_text(XType::Float, "Infinity"),
            XValue::Float(f64::INFINITY)
        );
    }

    #[test]
    fn significant_digit_counts() {
        assert_eq!(significant_digits("123456789012345"), 15);
        assert_eq!(significant_digits("1234567890123456"), 16);
        assert_eq!(significant_digits("-9223372036854775807"), 19);
        assert_eq!(significant_digits("0.000120"), 2);
        assert_eq!(significant_digits("12.50"), 3);
        assert_eq!(significant_digits("100"), 3);
        assert_eq!(significant_digits("0"), 1);
        assert_eq!(significant_digits("1234567890.12345678"), 18);
    }

    #[test]
    fn floats_read_naturally() {
        assert_eq!(float_text(0.1), "0.1");
        assert_eq!(float_text(1.0), "1");
        assert_eq!(float_text(1e300), "1e300");
        assert_eq!(float_text(f64::NAN), "NaN");
        assert_eq!(float_text(f64::NEG_INFINITY), "-Infinity");
    }
}
