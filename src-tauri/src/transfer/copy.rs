//! "Copy as" of grid rows: CSV, TSV, JSON, SQL INSERT or Markdown text for the clipboard.
//! Works on the cells the grid already has; BLOBs longer than the preview are reported.

use serde::{Deserialize, Serialize};

use super::csv::{CsvOptions, CsvWriter};
use super::json::{JsonOptions, JsonStyle, JsonWriter};
use super::sqlgen::{self, InsertWriter};
use super::value::{from_cell, XColumn, XValue};
use crate::drivers::DbKind;
use crate::error::{DbError, DbResult};
use crate::value::Cell;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CopyFormat {
    Csv,
    Tsv,
    Json,
    Sql,
    Markdown,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CopyColumn {
    pub name: String,
    #[serde(default)]
    pub type_name: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CopyRequest {
    pub format: CopyFormat,
    /// Dialect of the connection (types, SQL literals).
    pub dialect: DbKind,
    pub columns: Vec<CopyColumn>,
    pub rows: Vec<Vec<Cell>>,
    /// INSERT target (unquoted); empty = `exported`.
    #[serde(default)]
    pub table: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CopyResult {
    pub text: String,
    /// BLOB cells only known by their preview: copied as NULL.
    pub incomplete_blobs: u64,
}

pub fn format(req: &CopyRequest) -> DbResult<CopyResult> {
    let columns: Vec<XColumn> = req
        .columns
        .iter()
        .map(|c| XColumn::new(req.dialect, c.name.clone(), c.type_name.clone()))
        .collect();
    let mut incomplete = 0u64;
    let rows: Vec<Vec<XValue>> = req
        .rows
        .iter()
        .map(|r| {
            r.iter()
                .zip(&columns)
                .map(|(cell, c)| {
                    from_cell(c.xtype, cell).unwrap_or_else(|| {
                        incomplete += 1;
                        XValue::Null
                    })
                })
                .collect()
        })
        .collect();
    let err = |e: std::io::Error| DbError::internal(e.to_string());
    let bytes = match req.format {
        CopyFormat::Csv | CopyFormat::Tsv => {
            let opts = if req.format == CopyFormat::Tsv {
                CsvOptions::tsv()
            } else {
                CsvOptions::default()
            };
            let mut w = CsvWriter::new(Vec::new(), opts).map_err(err)?;
            w.write_header(&columns).map_err(err)?;
            for r in &rows {
                w.write_row(r).map_err(err)?;
            }
            w.into_inner()
        }
        CopyFormat::Json => {
            let opts = JsonOptions {
                style: JsonStyle::Array,
                big_numbers_as_numbers: false,
            };
            let mut w = JsonWriter::new(Vec::new(), opts, &columns);
            w.begin().map_err(err)?;
            for r in &rows {
                w.write_row(r).map_err(err)?;
            }
            w.finish().map_err(err)?
        }
        CopyFormat::Sql => {
            let dialect = match req.dialect {
                DbKind::Postgres | DbKind::Mysql | DbKind::Sqlite => req.dialect,
                _ => DbKind::Postgres,
            };
            let name = req
                .table
                .as_deref()
                .map(str::trim)
                .filter(|t| !t.is_empty())
                .unwrap_or("exported");
            let table = sqlgen::quote(dialect, name);
            let mut w = InsertWriter::new(Vec::new(), dialect, &table, &columns, 1);
            for r in &rows {
                w.write_row(r).map_err(err)?;
            }
            w.finish().map_err(err)?
        }
        CopyFormat::Markdown => sqlgen::markdown(&columns, &rows).into_bytes(),
    };
    let mut text = String::from_utf8(bytes).map_err(|e| DbError::internal(e.to_string()))?;
    while text.ends_with('\n') {
        text.pop();
    }
    Ok(CopyResult {
        text,
        incomplete_blobs: incomplete,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn req(format: CopyFormat) -> CopyRequest {
        CopyRequest {
            format,
            dialect: DbKind::Postgres,
            columns: vec![
                CopyColumn {
                    name: "id".into(),
                    type_name: "int8".into(),
                },
                CopyColumn {
                    name: "name".into(),
                    type_name: "text".into(),
                },
            ],
            rows: vec![
                vec![Cell::text("9223372036854775807"), Cell::text("张三, \"x\"")],
                vec![Cell::text("2"), Cell::Null],
            ],
            table: Some("users".into()),
        }
    }

    #[test]
    fn every_format() {
        assert_eq!(
            format(&req(CopyFormat::Csv)).unwrap().text,
            "id,name\n9223372036854775807,\"张三, \"\"x\"\"\"\n2,"
        );
        // A quote inside a field is quoted in TSV too (Excel and Numbers read it back).
        assert_eq!(
            format(&req(CopyFormat::Tsv)).unwrap().text,
            "id\tname\n9223372036854775807\t\"张三, \"\"x\"\"\"\n2\t"
        );
        let json = format(&req(CopyFormat::Json)).unwrap().text;
        let v: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(v[0]["id"], "9223372036854775807");
        assert_eq!(v[1]["name"], serde_json::Value::Null);
        assert_eq!(
            format(&req(CopyFormat::Sql)).unwrap().text,
            "INSERT INTO \"users\" (\"id\", \"name\") VALUES (9223372036854775807, '张三, \"x\"');\nINSERT INTO \"users\" (\"id\", \"name\") VALUES (2, NULL);"
        );
        let md = format(&req(CopyFormat::Markdown)).unwrap().text;
        assert!(md.starts_with("| id | name |"), "{md}");
        assert!(md.contains("| 2 | NULL |"), "{md}");
    }

    #[test]
    fn long_blobs_are_reported() {
        let mut r = req(CopyFormat::Csv);
        r.columns[1].type_name = "bytea".into();
        r.rows = vec![vec![
            Cell::text("1"),
            Cell::Blob {
                blob: crate::value::BlobPreview {
                    len: 100,
                    hex: "00".repeat(32),
                },
            },
        ]];
        let out = format(&r).unwrap();
        assert_eq!(out.incomplete_blobs, 1);
    }
}
