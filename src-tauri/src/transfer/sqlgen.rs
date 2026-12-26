//! SQL text for exports and dumps: literals per dialect, multi-row INSERT statements and a
//! CREATE TABLE built from result columns.

use std::io::{self, Write};

use serde::{Deserialize, Serialize};

use super::value::{float_text, is_number, XColumn, XType, XValue};
use crate::drivers::{quote_ident, DbKind};

/// Target dialect of generated SQL.
pub fn quote(dialect: DbKind, ident: &str) -> String {
    quote_ident(ident, if dialect == DbKind::Mysql { '`' } else { '"' })
}

/// `schema.table` / `table`, quoted. `name` may hold a dot-free name only; the schema is
/// separate.
pub fn table_name(dialect: DbKind, schema: Option<&str>, name: &str) -> String {
    match schema.filter(|s| !s.is_empty()) {
        Some(s) => format!("{}.{}", quote(dialect, s), quote(dialect, name)),
        None => quote(dialect, name),
    }
}

/// A table of a connection as the driver names it: PostgreSQL `"schema"."t"`, MySQL
/// `` `db`.`t` ``, SQLite `"main"."t"`.
pub fn table_ref(dialect: DbKind, t: &crate::drivers::TableRef) -> String {
    match dialect {
        DbKind::Postgres => table_name(dialect, t.schema.as_deref(), &t.name),
        _ => table_name(dialect, Some(t.database.as_str()), &t.name),
    }
}

/// A string literal. MySQL (default `sql_mode`) treats backslashes as escapes, so they are
/// doubled, and line breaks / NUL / Ctrl-Z are escaped to keep each row on one line.
/// PostgreSQL: one with a backslash is an `E'…'` string, which means the same whatever
/// `standard_conforming_strings` is.
pub fn string_literal(dialect: DbKind, s: &str) -> String {
    // SQLite ends a statement at a NUL, wherever it is.
    if dialect == DbKind::Sqlite && s.contains('\0') {
        return format!("CAST(x'{}' AS TEXT)", crate::value::hex_prefix(s.as_bytes(), s.len()));
    }
    let mut out = String::with_capacity(s.len() + 2);
    if dialect == DbKind::Postgres && s.contains('\\') {
        out.push('E');
    }
    out.push('\'');
    for c in s.chars() {
        match c {
            '\'' => out.push_str("''"),
            '\\' if matches!(dialect, DbKind::Mysql | DbKind::Postgres) => out.push_str("\\\\"),
            '\n' if dialect == DbKind::Mysql => out.push_str("\\n"),
            '\r' if dialect == DbKind::Mysql => out.push_str("\\r"),
            '\0' if dialect == DbKind::Mysql => out.push_str("\\0"),
            '\u{1a}' if dialect == DbKind::Mysql => out.push_str("\\Z"),
            c => out.push(c),
        }
    }
    out.push('\'');
    out
}

/// The value as an SQL literal of `dialect`.
pub fn literal(dialect: DbKind, v: &XValue) -> String {
    match v {
        XValue::Null => "NULL".into(),
        XValue::Bool(b) => match dialect {
            DbKind::Postgres => if *b { "TRUE" } else { "FALSE" }.into(),
            _ => if *b { "1" } else { "0" }.into(),
        },
        XValue::Int(i) => i.to_string(),
        XValue::UInt(u) => u.to_string(),
        XValue::Float(f) => {
            if f.is_finite() {
                let s = format!("{f:?}");
                s.strip_suffix(".0").map(str::to_owned).unwrap_or(s)
            } else {
                match dialect {
                    DbKind::Postgres => format!("'{}'", float_text(*f)),
                    DbKind::Sqlite if f.is_infinite() => {
                        if *f > 0.0 { "9e999" } else { "-9e999" }.into()
                    }
                    _ => "NULL".into(),
                }
            }
        }
        XValue::Decimal(s) => {
            if is_number(s) {
                s.clone()
            } else {
                string_literal(dialect, s)
            }
        }
        XValue::Text(s)
        | XValue::Json(s)
        | XValue::Date(s)
        | XValue::Time(s)
        | XValue::DateTime(s)
        | XValue::DateTimeTz(s) => string_literal(dialect, s),
        XValue::Bytes(b) => {
            let hex = crate::value::hex_prefix(b, b.len());
            match dialect {
                DbKind::Postgres => format!("E'\\\\x{hex}'"),
                DbKind::Mysql if b.is_empty() => "''".into(),
                _ => format!("X'{hex}'"),
            }
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SqlOptions {
    pub dialect: DbKind,
    /// Target table name (unquoted); empty = the source table / `exported`.
    pub table: String,
    /// Rows per INSERT statement.
    pub rows_per_insert: usize,
    pub create_table: bool,
}

impl Default for SqlOptions {
    fn default() -> Self {
        Self {
            dialect: DbKind::Postgres,
            table: String::new(),
            rows_per_insert: 100,
            create_table: false,
        }
    }
}

/// Writes rows as `INSERT INTO t (…) VALUES (…), (…);` statements, one per line, with up
/// to `rows_per_insert` rows each.
pub struct InsertWriter<W: Write> {
    w: W,
    dialect: DbKind,
    head: String,
    per: usize,
    pending: usize,
    buf: String,
    pub statements: u64,
}

impl<W: Write> InsertWriter<W> {
    /// `table` is already quoted (see [`table_name`]).
    pub fn new(
        w: W,
        dialect: DbKind,
        table: &str,
        columns: &[XColumn],
        rows_per_insert: usize,
    ) -> Self {
        let cols: Vec<String> = columns.iter().map(|c| quote(dialect, &c.name)).collect();
        Self {
            w,
            dialect,
            head: format!("INSERT INTO {table} ({}) VALUES ", cols.join(", ")),
            per: rows_per_insert.max(1),
            pending: 0,
            buf: String::with_capacity(4096),
            statements: 0,
        }
    }

    /// PostgreSQL `GENERATED ALWAYS AS IDENTITY` columns take explicit values only with
    /// `OVERRIDING SYSTEM VALUE`.
    pub fn overriding_system_value(mut self) -> Self {
        if let Some(i) = self.head.rfind(" VALUES ") {
            self.head.insert_str(i, " OVERRIDING SYSTEM VALUE");
        }
        self
    }

    pub fn write_row(&mut self, row: &[XValue]) -> io::Result<()> {
        if self.pending == 0 {
            self.buf.clear();
            self.buf.push_str(&self.head);
        } else {
            self.buf.push_str(", ");
        }
        self.buf.push('(');
        for (i, v) in row.iter().enumerate() {
            if i > 0 {
                self.buf.push_str(", ");
            }
            self.buf.push_str(&literal(self.dialect, v));
        }
        self.buf.push(')');
        self.pending += 1;
        if self.pending >= self.per {
            self.flush_statement()?;
        }
        Ok(())
    }

    fn flush_statement(&mut self) -> io::Result<()> {
        if self.pending == 0 {
            return Ok(());
        }
        self.buf.push_str(";\n");
        self.w.write_all(self.buf.as_bytes())?;
        self.pending = 0;
        self.statements += 1;
        Ok(())
    }

    pub fn finish(mut self) -> io::Result<W> {
        self.flush_statement()?;
        Ok(self.w)
    }

    pub fn get_mut(&mut self) -> &mut W {
        &mut self.w
    }
}

/// Column type for `CREATE TABLE` in `target`. `source`: the dialect the type name comes
/// from; the same dialect keeps the name when it is complete enough to reuse.
pub fn column_type(target: DbKind, source: DbKind, c: &XColumn) -> String {
    let t = c.type_name.trim();
    if source == target && !t.is_empty() {
        // MySQL result metadata lacks lengths (`VARCHAR`), unusable; catalog names have them.
        let incomplete = target == DbKind::Mysql
            && matches!(
                t.to_ascii_uppercase().as_str(),
                "VARCHAR" | "CHAR" | "VARBINARY" | "BINARY" | "DECIMAL" | "ENUM" | "SET"
            );
        if !incomplete {
            return t.to_owned();
        }
    }
    let precision = decimal_args(t);
    match (target, c.xtype) {
        (DbKind::Postgres, XType::Bool) => "boolean".into(),
        (DbKind::Postgres, XType::Int) => "integer".into(),
        (DbKind::Postgres, XType::BigInt) => "bigint".into(),
        (DbKind::Postgres, XType::Decimal) => precision
            .map(|p| format!("numeric{p}"))
            .unwrap_or_else(|| "numeric".into()),
        (DbKind::Postgres, XType::Float) => "double precision".into(),
        (DbKind::Postgres, XType::Json) => "jsonb".into(),
        (DbKind::Postgres, XType::Date) => "date".into(),
        (DbKind::Postgres, XType::Time) => "time".into(),
        (DbKind::Postgres, XType::DateTime) => "timestamp".into(),
        (DbKind::Postgres, XType::DateTimeTz) => "timestamptz".into(),
        (DbKind::Postgres, XType::Binary) => "bytea".into(),
        (DbKind::Postgres, XType::Text) => "text".into(),

        (DbKind::Mysql, XType::Bool) => "TINYINT(1)".into(),
        (DbKind::Mysql, XType::Int) => "INT".into(),
        (DbKind::Mysql, XType::BigInt) => {
            if t.to_ascii_uppercase().contains("UNSIGNED") {
                "BIGINT UNSIGNED".into()
            } else {
                "BIGINT".into()
            }
        }
        (DbKind::Mysql, XType::Decimal) => precision
            .map(|p| format!("DECIMAL{p}"))
            .unwrap_or_else(|| "DECIMAL(65, 30)".into()),
        (DbKind::Mysql, XType::Float) => "DOUBLE".into(),
        (DbKind::Mysql, XType::Json) => "JSON".into(),
        (DbKind::Mysql, XType::Date) => "DATE".into(),
        (DbKind::Mysql, XType::Time) => "TIME(6)".into(),
        (DbKind::Mysql, XType::DateTime | XType::DateTimeTz) => "DATETIME(6)".into(),
        (DbKind::Mysql, XType::Binary) => "LONGBLOB".into(),
        (DbKind::Mysql, XType::Text) => "LONGTEXT".into(),

        (_, XType::Bool) => "BOOLEAN".into(),
        (_, XType::Int) => "INTEGER".into(),
        (_, XType::BigInt) => "BIGINT".into(),
        (_, XType::Decimal) => precision
            .map(|p| format!("DECIMAL{p}"))
            .unwrap_or_else(|| "NUMERIC".into()),
        (_, XType::Float) => "REAL".into(),
        (_, XType::Json) => "JSON".into(),
        (_, XType::Date) => "DATE".into(),
        (_, XType::Time) => "TIME".into(),
        (_, XType::DateTime | XType::DateTimeTz) => "DATETIME".into(),
        (_, XType::Binary) => "BLOB".into(),
        (_, XType::Text) => "TEXT".into(),
    }
}

/// `(12, 2)` of `numeric(12,2)` / `DECIMAL(12, 2)`.
fn decimal_args(t: &str) -> Option<String> {
    let open = t.find('(')?;
    let close = t[open..].find(')')? + open;
    let inner = &t[open + 1..close];
    let parts: Vec<&str> = inner.split(',').map(str::trim).collect();
    if parts.is_empty()
        || parts.len() > 2
        || !parts
            .iter()
            .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
    {
        return None;
    }
    Some(format!("({})", parts.join(", ")))
}

/// `CREATE TABLE t (…);` for result columns.
pub fn create_table(target: DbKind, source: DbKind, table: &str, columns: &[XColumn]) -> String {
    let defs: Vec<String> = columns
        .iter()
        .map(|c| {
            format!(
                "  {} {}",
                quote(target, &c.name),
                column_type(target, source, c)
            )
        })
        .collect();
    format!("CREATE TABLE {table} (\n{}\n);\n", defs.join(",\n"))
}

// ---------------------------------------------------------------------------------------
// Markdown ("copy as")
// ---------------------------------------------------------------------------------------

/// A Markdown table. NULL is `NULL`; `|` and line breaks are escaped.
pub fn markdown(columns: &[XColumn], rows: &[Vec<XValue>]) -> String {
    let cell = |s: &str| {
        s.replace('\\', "\\\\")
            .replace('|', "\\|")
            .replace("\r\n", "<br>")
            .replace('\n', "<br>")
    };
    let mut out = String::new();
    out.push('|');
    for c in columns {
        out.push(' ');
        out.push_str(&cell(&c.name));
        out.push_str(" |");
    }
    out.push_str("\n|");
    for c in columns {
        let numeric = matches!(
            c.xtype,
            XType::Int | XType::BigInt | XType::Decimal | XType::Float
        );
        out.push_str(if numeric { " ---: |" } else { " --- |" });
    }
    out.push('\n');
    for r in rows {
        out.push('|');
        for v in r {
            out.push(' ');
            out.push_str(&v.text().map(|t| cell(&t)).unwrap_or_else(|| "NULL".into()));
            out.push_str(" |");
        }
        out.push('\n');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cols() -> Vec<XColumn> {
        vec![
            XColumn {
                name: "id".into(),
                type_name: "bigint".into(),
                xtype: XType::BigInt,
            },
            XColumn {
                name: "name".into(),
                type_name: "text".into(),
                xtype: XType::Text,
            },
            XColumn {
                name: "ok".into(),
                type_name: "boolean".into(),
                xtype: XType::Bool,
            },
            XColumn {
                name: "data".into(),
                type_name: "bytea".into(),
                xtype: XType::Binary,
            },
        ]
    }

    fn row() -> Vec<XValue> {
        vec![
            XValue::Int(i64::MAX),
            XValue::Text("it's a \\ path\n中文😀".into()),
            XValue::Bool(true),
            XValue::Bytes(vec![0xde, 0xad]),
        ]
    }

    fn inserts(dialect: DbKind, per: usize, rows: usize) -> String {
        let mut w = InsertWriter::new(
            Vec::new(),
            dialect,
            &table_name(dialect, None, "t"),
            &cols(),
            per,
        );
        for _ in 0..rows {
            w.write_row(&row()).unwrap();
        }
        String::from_utf8(w.finish().unwrap()).unwrap()
    }

    #[test]
    fn inserts_per_dialect() {
        assert_eq!(
            inserts(DbKind::Postgres, 100, 1),
            "INSERT INTO \"t\" (\"id\", \"name\", \"ok\", \"data\") VALUES (9223372036854775807, E'it''s a \\\\ path\n中文😀', TRUE, E'\\\\xdead');\n"
        );
        assert_eq!(
            inserts(DbKind::Mysql, 100, 1),
            "INSERT INTO `t` (`id`, `name`, `ok`, `data`) VALUES (9223372036854775807, 'it''s a \\\\ path\\n中文😀', 1, X'dead');\n"
        );
        assert_eq!(
            inserts(DbKind::Sqlite, 100, 1),
            "INSERT INTO \"t\" (\"id\", \"name\", \"ok\", \"data\") VALUES (9223372036854775807, 'it''s a \\ path\n中文😀', 1, X'dead');\n"
        );
    }

    #[test]
    fn rows_per_statement() {
        let out = inserts(DbKind::Sqlite, 2, 5);
        assert_eq!(out.matches("INSERT INTO").count(), 3);
        assert_eq!(out.matches(";\nINSERT").count(), 2);
        assert!(out.split(";\n").next().unwrap().contains("), ("));
    }

    #[test]
    fn literals() {
        assert_eq!(literal(DbKind::Postgres, &XValue::Null), "NULL");
        assert_eq!(literal(DbKind::Postgres, &XValue::Float(f64::NAN)), "'NaN'");
        assert_eq!(
            literal(DbKind::Mysql, &XValue::Float(f64::INFINITY)),
            "NULL"
        );
        assert_eq!(
            literal(DbKind::Sqlite, &XValue::Float(f64::INFINITY)),
            "9e999"
        );
        assert_eq!(literal(DbKind::Mysql, &XValue::Float(1.0)), "1");
        assert_eq!(literal(DbKind::Mysql, &XValue::Float(1e-7)), "1e-7");
        assert_eq!(
            literal(
                DbKind::Postgres,
                &XValue::Decimal("-0.000000000000000001".into())
            ),
            "-0.000000000000000001"
        );
        assert_eq!(
            literal(DbKind::Postgres, &XValue::Decimal("NaN".into())),
            "'NaN'"
        );
        assert_eq!(
            literal(DbKind::Mysql, &XValue::Text("a\0b\r\u{1a}".into())),
            "'a\\0b\\r\\Z'"
        );
        assert_eq!(
            literal(DbKind::Mysql, &XValue::Json("{\"k\": \"\\u00e9\"}".into())),
            "'{\"k\": \"\\\\u00e9\"}'"
        );
        assert_eq!(
            literal(
                DbKind::Postgres,
                &XValue::DateTimeTz("2024-01-02 03:04:05+08".into())
            ),
            "'2024-01-02 03:04:05+08'"
        );
        assert_eq!(
            literal(DbKind::Mysql, &XValue::UInt(u64::MAX)),
            "18446744073709551615"
        );
    }

    #[test]
    fn create_table_maps_types() {
        let cols = vec![
            XColumn {
                name: "id".into(),
                type_name: "int8".into(),
                xtype: XType::BigInt,
            },
            XColumn {
                name: "price".into(),
                type_name: "numeric(12,2)".into(),
                xtype: XType::Decimal,
            },
            XColumn {
                name: "name".into(),
                type_name: "VARCHAR".into(),
                xtype: XType::Text,
            },
            XColumn {
                name: "at".into(),
                type_name: "timestamptz".into(),
                xtype: XType::DateTimeTz,
            },
        ];
        assert_eq!(
            create_table(DbKind::Mysql, DbKind::Postgres, "`t`", &cols),
            "CREATE TABLE `t` (\n  `id` BIGINT,\n  `price` DECIMAL(12, 2),\n  `name` LONGTEXT,\n  `at` DATETIME(6)\n);\n"
        );
        // Same dialect: the PostgreSQL names are kept.
        assert!(
            create_table(DbKind::Postgres, DbKind::Postgres, "\"t\"", &cols)
                .contains("\"price\" numeric(12,2)")
        );
        // MySQL result metadata without a length is not reused.
        assert_eq!(
            column_type(DbKind::Mysql, DbKind::Mysql, &cols[2]),
            "LONGTEXT"
        );
        assert_eq!(
            column_type(DbKind::Sqlite, DbKind::Postgres, &cols[1]),
            "DECIMAL(12, 2)"
        );
    }

    #[test]
    fn markdown_table() {
        let out = markdown(
            &cols()[..2],
            &[
                vec![XValue::Int(1), XValue::Text("a|b\nc".into())],
                vec![XValue::Null, XValue::Text(String::new())],
            ],
        );
        assert_eq!(
            out,
            "| id | name |\n| ---: | --- |\n| 1 | a\\|b<br>c |\n| NULL |  |\n"
        );
    }
}
