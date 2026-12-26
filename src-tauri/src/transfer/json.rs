//! JSON output of rows: an array of objects or JSON Lines (one object per line).
//!
//! BIGINT and DECIMAL columns are strings by default (JavaScript reads numbers as doubles
//! and would change them); `big_numbers_as_numbers` writes their digits bare instead. JSON
//! columns are embedded as JSON, binary values are `0x…` hex strings.

use std::io::{self, Write};

use serde::{Deserialize, Serialize};

use super::value::{float_text, hex_text, XColumn, XValue};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum JsonStyle {
    /// `[ {…}, {…} ]`, one object per line.
    #[default]
    Array,
    /// One object per line, nothing around them.
    Lines,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct JsonOptions {
    pub style: JsonStyle,
    pub big_numbers_as_numbers: bool,
}

pub struct JsonWriter<W: Write> {
    w: W,
    opts: JsonOptions,
    keys: Vec<String>,
    big: Vec<bool>,
    rows: u64,
    buf: String,
}

impl<W: Write> JsonWriter<W> {
    pub fn new(w: W, opts: JsonOptions, columns: &[XColumn]) -> Self {
        Self {
            w,
            keys: unique_keys(columns)
                .into_iter()
                .map(|k| json_string(&k))
                .collect(),
            big: columns.iter().map(|c| c.xtype.is_big()).collect(),
            opts,
            rows: 0,
            buf: String::with_capacity(512),
        }
    }

    pub fn begin(&mut self) -> io::Result<()> {
        if self.opts.style == JsonStyle::Array {
            self.w.write_all(b"[")?;
        }
        Ok(())
    }

    pub fn write_row(&mut self, row: &[XValue]) -> io::Result<()> {
        self.buf.clear();
        if self.opts.style == JsonStyle::Array {
            self.buf
                .push_str(if self.rows == 0 { "\n  " } else { ",\n  " });
        }
        self.buf.push('{');
        for (i, v) in row.iter().enumerate() {
            if i > 0 {
                self.buf.push(',');
            }
            self.buf.push_str(&self.keys[i]);
            self.buf.push(':');
            let as_string =
                self.big.get(i).copied().unwrap_or(false) && !self.opts.big_numbers_as_numbers;
            push_value(&mut self.buf, v, as_string);
        }
        self.buf.push('}');
        if self.opts.style == JsonStyle::Lines {
            self.buf.push('\n');
        }
        self.rows += 1;
        self.w.write_all(self.buf.as_bytes())
    }

    pub fn finish(mut self) -> io::Result<W> {
        if self.opts.style == JsonStyle::Array {
            self.w
                .write_all(if self.rows == 0 { b"]\n" } else { b"\n]\n" })?;
        }
        Ok(self.w)
    }

    pub fn get_mut(&mut self) -> &mut W {
        &mut self.w
    }
}

/// One value as JSON. `big_as_string`: the column is BIGINT / DECIMAL and numbers go out
/// as strings.
pub fn push_value(buf: &mut String, v: &XValue, big_as_string: bool) {
    match v {
        XValue::Null => buf.push_str("null"),
        XValue::Bool(b) => buf.push_str(if *b { "true" } else { "false" }),
        XValue::Int(i) => {
            if big_as_string {
                buf.push('"');
                buf.push_str(&i.to_string());
                buf.push('"');
            } else {
                buf.push_str(&i.to_string());
            }
        }
        XValue::UInt(u) => {
            if big_as_string {
                buf.push('"');
                buf.push_str(&u.to_string());
                buf.push('"');
            } else {
                buf.push_str(&u.to_string());
            }
        }
        XValue::Float(f) => {
            if f.is_finite() {
                buf.push_str(&float_text(*f));
            } else {
                buf.push_str(&json_string(&float_text(*f)));
            }
        }
        XValue::Decimal(s) => {
            if big_as_string {
                buf.push_str(&json_string(s));
            } else {
                buf.push_str(&json_number(s));
            }
        }
        XValue::Json(s) => {
            if serde_json::from_str::<serde::de::IgnoredAny>(s).is_ok() {
                buf.push_str(s.trim());
            } else {
                buf.push_str(&json_string(s));
            }
        }
        XValue::Text(s)
        | XValue::Date(s)
        | XValue::Time(s)
        | XValue::DateTime(s)
        | XValue::DateTimeTz(s) => buf.push_str(&json_string(s)),
        XValue::Bytes(b) => buf.push_str(&json_string(&hex_text(b))),
    }
}

/// A decimal's digits as a JSON number (`.5` → `0.5`, `+1` → `1`, `1.` → `1`).
fn json_number(s: &str) -> String {
    let (sign, digits) = match s.strip_prefix('-') {
        Some(d) => ("-", d),
        None => ("", s.trim_start_matches('+')),
    };
    let (mant, exp) = match digits.find(['e', 'E']) {
        Some(i) => (&digits[..i], &digits[i..]),
        None => (digits, ""),
    };
    let (int, frac) = mant.split_once('.').unwrap_or((mant, ""));
    let int = int.trim_start_matches('0');
    let int = if int.is_empty() { "0" } else { int };
    if frac.is_empty() {
        format!("{sign}{int}{exp}")
    } else {
        format!("{sign}{int}.{frac}{exp}")
    }
}

pub fn json_string(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_else(|_| "\"\"".into())
}

/// Column names as object keys; repeated names get `_2`, `_3`… (a join's two `id`s).
pub fn unique_keys(columns: &[XColumn]) -> Vec<String> {
    let mut seen: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    columns
        .iter()
        .map(|c| {
            let n = seen.entry(c.name.clone()).or_insert(0);
            *n += 1;
            if *n == 1 {
                c.name.clone()
            } else {
                format!("{}_{}", c.name, n)
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transfer::value::XType;

    fn cols() -> Vec<XColumn> {
        vec![
            XColumn {
                name: "id".into(),
                type_name: "bigint".into(),
                xtype: XType::BigInt,
            },
            XColumn {
                name: "price".into(),
                type_name: "numeric".into(),
                xtype: XType::Decimal,
            },
            XColumn {
                name: "n".into(),
                type_name: "int4".into(),
                xtype: XType::Int,
            },
            XColumn {
                name: "doc".into(),
                type_name: "jsonb".into(),
                xtype: XType::Json,
            },
            XColumn {
                name: "id".into(),
                type_name: "text".into(),
                xtype: XType::Text,
            },
        ]
    }

    fn row() -> Vec<XValue> {
        vec![
            XValue::Int(i64::MAX),
            XValue::Decimal("12345678901234567890.123456789".into()),
            XValue::Int(7),
            XValue::Json("{\"a\": [1, 2]}".into()),
            XValue::Text("中文 \"q\"\n😀".into()),
        ]
    }

    #[test]
    fn big_numbers_are_strings_by_default() {
        let mut w = JsonWriter::new(Vec::new(), JsonOptions::default(), &cols());
        w.begin().unwrap();
        w.write_row(&row()).unwrap();
        w.write_row(&[
            XValue::Null,
            XValue::Null,
            XValue::Float(0.5),
            XValue::Null,
            XValue::Bytes(vec![1, 255]),
        ])
        .unwrap();
        let out = String::from_utf8(w.finish().unwrap()).unwrap();
        assert_eq!(
            out,
            "[\n  {\"id\":\"9223372036854775807\",\"price\":\"12345678901234567890.123456789\",\"n\":7,\"doc\":{\"a\": [1, 2]},\"id_2\":\"中文 \\\"q\\\"\\n😀\"},\n  {\"id\":null,\"price\":null,\"n\":0.5,\"doc\":null,\"id_2\":\"0x01ff\"}\n]\n"
        );
        let parsed: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(parsed[0]["id"], "9223372036854775807");
    }

    #[test]
    fn lines_with_numbers() {
        let opts = JsonOptions {
            style: JsonStyle::Lines,
            big_numbers_as_numbers: true,
        };
        let mut w = JsonWriter::new(Vec::new(), opts, &cols());
        w.begin().unwrap();
        w.write_row(&row()).unwrap();
        let out = String::from_utf8(w.finish().unwrap()).unwrap();
        assert!(
            out.starts_with(
                "{\"id\":9223372036854775807,\"price\":12345678901234567890.123456789,"
            ),
            "{out}"
        );
        assert!(out.ends_with("}\n"));
        assert_eq!(out.lines().count(), 1);
        let mut buf = String::new();
        push_value(&mut buf, &XValue::Int(9_007_199_254_740_993), true);
        assert_eq!(buf, "\"9007199254740993\"");
    }

    #[test]
    fn empty_array_and_odd_decimals() {
        let w = JsonWriter::new(Vec::new(), JsonOptions::default(), &cols());
        let mut w = w;
        w.begin().unwrap();
        assert_eq!(String::from_utf8(w.finish().unwrap()).unwrap(), "[]\n");
        assert_eq!(json_number(".5"), "0.5");
        assert_eq!(json_number("-007.10"), "-7.10");
        assert_eq!(json_number("+1e5"), "1e5");
    }
}
