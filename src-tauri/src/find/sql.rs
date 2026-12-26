//! Which columns can hold the value, and the condition for each, per dialect. A condition is
//! written once and rendered two ways: with placeholders for the counting statement (the
//! value bound) and with literals for the table filter the result opens with, so the rows
//! shown are the rows counted.

#![deny(clippy::indexing_slicing, clippy::string_slice, clippy::unwrap_used, clippy::expect_used)]

use super::{like_escape, Kind, Mode, Shape, COLUMNS_PER_STATEMENT, MARK};
use crate::drivers::DbKind;
use crate::edit::Param;
use crate::transfer::sqlgen::{quote, string_literal};

/// A column type as far as finding goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Col {
    /// Compared as it is (`text`, `varchar`, `char`; any MySQL / SQLite text).
    Text,
    /// Compared as text after a cast (PostgreSQL `citext`, enums).
    TextCast,
    Int,
    Decimal,
    Float,
    Date,
    Timestamp,
    TimestampTz,
    Uuid,
    Json,
    /// SQLite, a column without a type: text, or a number stored as one.
    Any,
    /// Not searched: binary, geometry, arrays, ranges, network, bit…
    Other,
}

impl Col {
    pub fn kind(self) -> Option<Kind> {
        Some(match self {
            Col::Text | Col::TextCast | Col::Any => Kind::Text,
            Col::Int | Col::Decimal | Col::Float => Kind::Number,
            Col::Date | Col::Timestamp | Col::TimestampTz => Kind::Date,
            Col::Uuid => Kind::Id,
            Col::Json => Kind::Json,
            Col::Other => return None,
        })
    }
}

/// PostgreSQL: `typname` and `typtype` of the column's type (a domain's base type).
pub fn pg_col(typname: &str, typtype: &str) -> Col {
    if typtype == "e" {
        return Col::TextCast;
    }
    match typname {
        "text" | "varchar" | "bpchar" | "name" => Col::Text,
        "citext" => Col::TextCast,
        "int2" | "int4" | "int8" => Col::Int,
        "numeric" => Col::Decimal,
        "float4" | "float8" => Col::Float,
        "date" => Col::Date,
        "timestamp" => Col::Timestamp,
        "timestamptz" => Col::TimestampTz,
        "uuid" => Col::Uuid,
        "json" | "jsonb" => Col::Json,
        _ => Col::Other,
    }
}

/// MySQL / MariaDB: `information_schema.COLUMNS.DATA_TYPE`.
pub fn mysql_col(data_type: &str) -> Col {
    match data_type.to_ascii_lowercase().as_str() {
        // BINARY / VARBINARY are compared as their bytes read as UTF-8 (a CHARACTER SET binary
        // column is one of these); longer binary (BLOB) isn't searched.
        "char" | "varchar" | "tinytext" | "text" | "mediumtext" | "longtext" | "enum" | "set" | "binary" | "varbinary" => Col::Text,
        "tinyint" | "smallint" | "mediumint" | "int" | "integer" | "bigint" => Col::Int,
        "decimal" | "numeric" => Col::Decimal,
        "float" | "double" | "real" => Col::Float,
        "date" => Col::Date,
        "datetime" | "timestamp" => Col::Timestamp,
        "json" => Col::Json,
        // MariaDB 10.7+.
        "uuid" => Col::Uuid,
        _ => Col::Other,
    }
}

/// SQLite: the declared type, by SQLite's own affinity rules. Dates are text in SQLite; a
/// column without a type usually holds text too.
pub fn sqlite_col(decl: &str) -> Col {
    let t = decl.to_ascii_uppercase();
    if t.contains("INT") {
        Col::Int
    } else if t.trim().is_empty() {
        Col::Any
    } else if t.contains("CHAR") || t.contains("CLOB") || t.contains("TEXT") || t.contains("DATE") || t.contains("TIME") || t.contains("JSON") {
        Col::Text
    } else if t.contains("BLOB") {
        Col::Other
    } else if t.contains("REAL") || t.contains("FLOA") || t.contains("DOUB") {
        Col::Float
    } else {
        // NUMERIC affinity: DECIMAL, NUMERIC, BOOLEAN…
        Col::Decimal
    }
}

/// A value in a condition. Equal values share one PostgreSQL placeholder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Lit {
    Text(String),
    Int(i64),
    /// A number as text (cast on the server: PostgreSQL `numeric`, MySQL `DECIMAL(65,30)`).
    Decimal(String),
    Date(String),
    DateTime(String),
    Uuid(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Piece {
    Sql(String),
    Lit(Lit),
}

/// One column's condition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cond(Vec<Piece>);

/// A condition from its parts.
fn cond(parts: Vec<Piece>) -> Cond {
    Cond(parts)
}

fn s(x: impl Into<String>) -> Piece {
    Piece::Sql(x.into())
}

fn l(x: Lit) -> Piece {
    Piece::Lit(x)
}

/// What is being looked for.
pub struct Spec<'a> {
    pub dialect: DbKind,
    pub mode: Mode,
    pub case_sensitive: bool,
    pub value: &'a str,
    pub shape: &'a Shape,
    pub kinds: &'a [Kind],
}

impl Spec<'_> {
    /// The condition for a column (`q`: its quoted name), or `None` when the value can't be in it.
    pub fn cond(&self, col: Col, q: &str) -> Option<Cond> {
        let kind = col.kind()?;
        if !self.kinds.contains(&kind) {
            return None;
        }
        let exact = self.mode == Mode::Exact;
        match col {
            Col::Text | Col::TextCast => Some(self.text(col, q)),
            Col::Any => {
                let t = self.text(Col::Text, q);
                Some(match (exact, self.shape.int) {
                    // No affinity: an integer stored there isn't equal to the text '42'.
                    (true, Some(i)) => {
                        let mut parts = vec![s("(")];
                        parts.extend(t.0);
                        parts.push(s(format!(" OR {q} = ")));
                        parts.push(l(Lit::Int(i)));
                        parts.push(s(")"));
                        cond(parts)
                    }
                    _ => t,
                })
            }
            Col::Json if !exact => Some(self.text(col, q)),
            Col::Json => None,
            _ if !exact => None,
            Col::Int | Col::Float => {
                let i = self.shape.int?;
                Some(match (self.dialect, col) {
                    (DbKind::Postgres, Col::Int) => cond(vec![s(format!("{q} = ")), l(Lit::Int(i)), s("::int8")]),
                    (DbKind::Postgres, _) => cond(vec![s(format!("{q} = ")), l(Lit::Int(i)), s("::float8")]),
                    _ => cond(vec![s(format!("{q} = ")), l(Lit::Int(i))]),
                })
            }
            Col::Decimal => {
                let d = self.shape.decimal.clone()?;
                Some(match self.dialect {
                    DbKind::Postgres => cond(vec![s(format!("{q} = ")), l(Lit::Decimal(d)), s("::numeric")]),
                    DbKind::Mysql => cond(vec![s(format!("{q} = CAST(")), l(Lit::Decimal(d)), s(" AS DECIMAL(65,30))")]),
                    // NUMERIC affinity turns the text into the number when comparing.
                    _ => cond(vec![s(format!("{q} = ")), l(Lit::Decimal(d))]),
                })
            }
            Col::Date => {
                let d = self.shape.date.clone()?;
                Some(match self.dialect {
                    DbKind::Mysql => cond(vec![s(format!("{q} = CAST(")), l(Lit::Date(d)), s(" AS DATE)")]),
                    _ => cond(vec![s(format!("{q} = ")), l(Lit::Date(d)), s("::date")]),
                })
            }
            Col::Timestamp | Col::TimestampTz => {
                if let Some(d) = self.shape.date.clone() {
                    // A date matches the whole day.
                    Some(match self.dialect {
                        DbKind::Mysql => cond(vec![
                            s(format!("({q} >= CAST(")),
                            l(Lit::Date(d.clone())),
                            s(format!(" AS DATETIME) AND {q} < CAST(")),
                            l(Lit::Date(d)),
                            s(" AS DATETIME) + INTERVAL 1 DAY)"),
                        ]),
                        _ => cond(vec![s(format!("({q} >= ")), l(Lit::Date(d.clone())), s(format!("::date AND {q} < ")), l(Lit::Date(d)), s("::date + 1)")]),
                    })
                } else {
                    let t = self.shape.datetime.clone()?;
                    Some(match self.dialect {
                        DbKind::Mysql => cond(vec![s(format!("{q} = CAST(")), l(Lit::DateTime(t)), s(" AS DATETIME(6))")]),
                        _ if col == Col::TimestampTz => cond(vec![s(format!("{q} = ")), l(Lit::DateTime(t)), s("::timestamptz")]),
                        _ => cond(vec![s(format!("{q} = ")), l(Lit::DateTime(t)), s("::timestamp")]),
                    })
                }
            }
            Col::Uuid => {
                let u = self.shape.uuid.clone()?;
                Some(match self.dialect {
                    DbKind::Postgres => cond(vec![s(format!("{q} = ")), l(Lit::Uuid(u)), s("::uuid")]),
                    _ => cond(vec![s(format!("{q} = ")), l(Lit::Uuid(u))]),
                })
            }
            Col::Other => None,
        }
    }

    fn text(&self, col: Col, q: &str) -> Cond {
        let exact = self.mode == Mode::Exact;
        let cs = self.case_sensitive;
        match self.dialect {
            DbKind::Postgres => {
                let e = if col == Col::Text { q.to_owned() } else { format!("{q}::text") };
                let v = Lit::Text(self.value.to_owned());
                let pat = Lit::Text(format!("%{}%", like_escape(self.value)));
                match (exact, cs) {
                    (true, true) => cond(vec![s(format!("{e} = ")), l(v), s("::text")]),
                    (true, false) => cond(vec![s(format!("lower({e}) = lower(")), l(v), s("::text)")]),
                    (false, true) => cond(vec![s(format!("{e} LIKE ")), l(pat), s("::text ESCAPE '!'")]),
                    (false, false) => cond(vec![s(format!("lower({e}) LIKE lower(")), l(pat), s("::text) ESCAPE '!'")]),
                }
            }
            DbKind::Mysql => {
                // Every column is converted to utf8mb4 first (latin1, gbk, utf8mb3, binary
                // columns compare without "Illegal mix of collations"), then compared byte for
                // byte under utf8mb4_bin with LIKE (no trailing-space padding, unlike `=`).
                let e = if col == Col::Json { format!("CONVERT(CAST({q} AS CHAR) USING utf8mb4)") } else { format!("CONVERT({q} USING utf8mb4)") };
                let p = if exact { like_escape(self.value) } else { format!("%{}%", like_escape(self.value)) };
                if cs {
                    cond(vec![s(format!("{e} COLLATE utf8mb4_bin LIKE CONVERT(")), l(Lit::Text(p)), s(" USING utf8mb4) ESCAPE '!'")])
                } else {
                    cond(vec![s(format!("LOWER({e}) COLLATE utf8mb4_bin LIKE LOWER(CONVERT(")), l(Lit::Text(p)), s(" USING utf8mb4)) ESCAPE '!'")])
                }
            }
            _ => {
                // SQLite: `dbc_fold` is Unicode lower case (registered on every connection the
                // app opens); `instr` has no wildcards to escape.
                let v = Lit::Text(self.value.to_owned());
                match (exact, cs) {
                    (true, true) => cond(vec![s(format!("{q} = ")), l(v), s(" COLLATE BINARY")]),
                    (true, false) => cond(vec![s(format!("dbc_fold({q}) = dbc_fold(")), l(v), s(")")]),
                    (false, true) => cond(vec![s(format!("instr({q}, ")), l(v), s(") > 0")]),
                    (false, false) => cond(vec![s(format!("instr(dbc_fold({q}), dbc_fold(")), l(v), s(")) > 0")]),
                }
            }
        }
    }
}

/// Placeholders and the values bound to them, in order.
#[derive(Debug, Default)]
pub struct Bound {
    /// PostgreSQL: one per distinct value (`$n` reused); others: one per placeholder.
    pub values: Vec<Lit>,
}

impl Bound {
    fn placeholder(&mut self, dialect: DbKind, v: &Lit) -> String {
        if dialect == DbKind::Postgres {
            let n = match self.values.iter().position(|x| x == v) {
                Some(i) => i + 1,
                None => {
                    self.values.push(v.clone());
                    self.values.len()
                }
            };
            format!("${n}")
        } else {
            self.values.push(v.clone());
            "?".to_owned()
        }
    }

    /// As driver parameters (PostgreSQL / MySQL).
    pub fn params(&self) -> Vec<Param> {
        self.values
            .iter()
            .map(|v| match v {
                Lit::Int(i) => Param::Int(*i),
                Lit::Text(t) | Lit::Decimal(t) | Lit::Date(t) | Lit::DateTime(t) | Lit::Uuid(t) => Param::Text(t.clone()),
            })
            .collect()
    }
}

impl Cond {
    /// With placeholders, the values going to `bound`.
    pub fn bound(&self, dialect: DbKind, bound: &mut Bound) -> String {
        let mut out = String::new();
        for p in &self.0 {
            match p {
                Piece::Sql(x) => out.push_str(x),
                Piece::Lit(v) => out.push_str(&bound.placeholder(dialect, v)),
            }
        }
        out
    }

    /// With the values written in, for the table's filter (no `;` anywhere: the filter box
    /// refuses one even inside quotes).
    pub fn literal(&self, dialect: DbKind) -> String {
        let mut out = String::new();
        for p in &self.0 {
            match p {
                Piece::Sql(x) => out.push_str(x),
                Piece::Lit(v) => out.push_str(&literal(dialect, v)),
            }
        }
        out
    }
}

fn hex(s: &str) -> String {
    crate::value::hex_prefix(s.as_bytes(), s.len())
}

/// A value as a literal of `dialect`, never containing `;`.
pub fn literal(dialect: DbKind, v: &Lit) -> String {
    match v {
        Lit::Int(i) => i.to_string(),
        Lit::Text(t) | Lit::Decimal(t) | Lit::Date(t) | Lit::DateTime(t) | Lit::Uuid(t) => match dialect {
            // Only inside `CONVERT(… USING utf8mb4)` / `CAST`: a hex string means the same
            // whatever `sql_mode` (a backslash depends on NO_BACKSLASH_ESCAPES).
            DbKind::Mysql => {
                if t.chars().any(|c| c == '\\' || c == ';' || c.is_control()) {
                    format!("X'{}'", hex(t))
                } else {
                    format!("'{}'", t.replace('\'', "''"))
                }
            }
            DbKind::Postgres => {
                if t.contains(';') {
                    let parts: Vec<String> = t.split(';').map(|p| string_literal(DbKind::Postgres, p)).collect();
                    format!("({})", parts.join(" || chr(59) || "))
                } else {
                    string_literal(DbKind::Postgres, t)
                }
            }
            _ => {
                if t.contains(';') || t.contains('\0') {
                    format!("CAST(x'{}' AS TEXT)", hex(t))
                } else {
                    string_literal(DbKind::Sqlite, t)
                }
            }
        },
    }
}

/// A column to search and its condition.
#[derive(Debug, Clone)]
pub struct Searched {
    pub name: String,
    pub cond: Cond,
}

/// A counting statement over some columns of a table: one count per column, a row read
/// once. `table`: quoted (and qualified).
pub fn count_statement(dialect: DbKind, table: &str, cols: &[Searched]) -> (String, Bound) {
    let mut b = Bound::default();
    let mut counts = Vec::with_capacity(cols.len());
    for c in cols {
        let x = c.cond.bound(dialect, &mut b);
        counts.push(if dialect == DbKind::Postgres { format!("count(*) FILTER (WHERE {x})") } else { format!("COUNT(CASE WHEN {x} THEN 1 END)") });
    }
    let mut any = Vec::with_capacity(cols.len());
    for c in cols {
        any.push(format!("({})", c.cond.bound(dialect, &mut b)));
    }
    let sql = format!("{MARK} SELECT {} FROM {table} WHERE {}", counts.join(", "), any.join(" OR "));
    (sql, b)
}

/// The statements for all the columns of a table, `COLUMNS_PER_STATEMENT` at a time.
pub fn count_statements(dialect: DbKind, table: &str, cols: &[Searched]) -> Vec<(String, Bound)> {
    cols.chunks(COLUMNS_PER_STATEMENT).map(|chunk| count_statement(dialect, table, chunk)).collect()
}

pub fn qualified(dialect: DbKind, schema: Option<&str>, name: &str) -> String {
    match schema {
        Some(sc) => format!("{}.{}", quote(dialect, sc), quote(dialect, name)),
        None => quote(dialect, name),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    fn spec<'a>(dialect: DbKind, mode: Mode, cs: bool, value: &'a str, shape: &'a Shape) -> Spec<'a> {
        Spec { dialect, mode, case_sensitive: cs, value, shape, kinds: &[Kind::Text, Kind::Number, Kind::Date, Kind::Id, Kind::Json] }
    }

    #[test]
    fn postgres_conditions() {
        let sh = Shape::of("a%b");
        let c = spec(DbKind::Postgres, Mode::Contains, false, "a%b", &sh).cond(Col::Text, "\"备注\"").unwrap();
        let mut b = Bound::default();
        assert_eq!(c.bound(DbKind::Postgres, &mut b), "lower(\"备注\") LIKE lower($1::text) ESCAPE '!'");
        assert_eq!(b.values, vec![Lit::Text("%a!%b%".into())]);
        assert_eq!(c.literal(DbKind::Postgres), "lower(\"备注\") LIKE lower('%a!%b%'::text) ESCAPE '!'");
        // Contains: text and JSON only.
        let sh = Shape::of("42");
        let sp = spec(DbKind::Postgres, Mode::Contains, false, "42", &sh);
        assert!(sp.cond(Col::Int, "\"n\"").is_none());
        assert!(sp.cond(Col::Json, "\"j\"").is_some());
        let sp = spec(DbKind::Postgres, Mode::Exact, true, "42", &sh);
        assert_eq!(sp.cond(Col::Int, "\"金额\"").unwrap().literal(DbKind::Postgres), "\"金额\" = 42::int8");
        assert_eq!(sp.cond(Col::Decimal, "\"x\"").unwrap().literal(DbKind::Postgres), "\"x\" = '42'::numeric");
        assert!(sp.cond(Col::Json, "\"j\"").is_none(), "exact: no JSON");
        assert!(sp.cond(Col::Date, "\"d\"").is_none());
        // A decimal: not floats (no exact comparison).
        let sh = Shape::of("0.1");
        assert!(spec(DbKind::Postgres, Mode::Exact, true, "0.1", &sh).cond(Col::Float, "\"f\"").is_none());
        // Enum and citext compare as text.
        let sh = Shape::of("Paid");
        assert_eq!(
            spec(DbKind::Postgres, Mode::Exact, true, "Paid", &sh).cond(Col::TextCast, "\"s\"").unwrap().literal(DbKind::Postgres),
            "\"s\"::text = 'Paid'::text"
        );
        // A date matches the day of a timestamp.
        let sh = Shape::of("2024-01-02");
        assert_eq!(
            spec(DbKind::Postgres, Mode::Exact, false, "2024-01-02", &sh).cond(Col::TimestampTz, "\"t\"").unwrap().literal(DbKind::Postgres),
            "(\"t\" >= '2024-01-02'::date AND \"t\" < '2024-01-02'::date + 1)"
        );
    }

    #[test]
    fn placeholders_are_shared_on_postgres_only() {
        let sh = Shape::of("x");
        let cols: Vec<Searched> = ["a", "b"]
            .iter()
            .map(|n| Searched { name: (*n).into(), cond: spec(DbKind::Postgres, Mode::Exact, true, "x", &sh).cond(Col::Text, &format!("\"{n}\"")).unwrap() })
            .collect();
        let (sql, b) = count_statement(DbKind::Postgres, "\"s\".\"t\"", &cols);
        assert_eq!(sql, "/* DBCubby find */ SELECT count(*) FILTER (WHERE \"a\" = $1::text), count(*) FILTER (WHERE \"b\" = $1::text) FROM \"s\".\"t\" WHERE (\"a\" = $1::text) OR (\"b\" = $1::text)");
        assert_eq!(b.values.len(), 1);
        let cols: Vec<Searched> = ["a", "b"]
            .iter()
            .map(|n| Searched { name: (*n).into(), cond: spec(DbKind::Mysql, Mode::Exact, true, "x", &sh).cond(Col::Text, &format!("`{n}`")).unwrap() })
            .collect();
        let (sql, b) = count_statement(DbKind::Mysql, "`t`", &cols);
        assert_eq!(sql.matches('?').count(), 4);
        assert_eq!(b.params().len(), 4);
    }

    #[test]
    fn mysql_conditions() {
        let sh = Shape::of("O'Brien");
        let c = spec(DbKind::Mysql, Mode::Exact, false, "O'Brien", &sh).cond(Col::Text, "`名字`").unwrap();
        assert_eq!(
            c.literal(DbKind::Mysql),
            "LOWER(CONVERT(`名字` USING utf8mb4)) COLLATE utf8mb4_bin LIKE LOWER(CONVERT('O''Brien' USING utf8mb4)) ESCAPE '!'"
        );
        // A backslash or `;` goes as hex (the same under NO_BACKSLASH_ESCAPES; the filter box refuses `;`).
        let sh = Shape::of("a\\b;c");
        let c = spec(DbKind::Mysql, Mode::Contains, true, "a\\b;c", &sh).cond(Col::Text, "`x`").unwrap();
        let lit = c.literal(DbKind::Mysql);
        assert!(!lit.contains(';'), "{lit}");
        assert!(lit.contains("X'25615c623b6325'"), "{lit}");
        let sh = Shape::of("3.14");
        assert_eq!(
            spec(DbKind::Mysql, Mode::Exact, false, "3.14", &sh).cond(Col::Decimal, "`p`").unwrap().literal(DbKind::Mysql),
            "`p` = CAST('3.14' AS DECIMAL(65,30))"
        );
        let mut b = Bound::default();
        let sh = Shape::of("7");
        spec(DbKind::Mysql, Mode::Exact, false, "7", &sh).cond(Col::Int, "`n`").unwrap().bound(DbKind::Mysql, &mut b);
        assert!(matches!(b.params()[0], Param::Int(7)));
    }

    #[test]
    fn sqlite_conditions() {
        let sh = Shape::of("Ä;\0");
        let c = spec(DbKind::Sqlite, Mode::Contains, false, "Ä;\0", &sh).cond(Col::Text, "\"t\"").unwrap();
        let lit = c.literal(DbKind::Sqlite);
        assert!(lit.starts_with("instr(dbc_fold(\"t\"), dbc_fold(CAST(x'"), "{lit}");
        assert!(!lit.contains(';'));
        assert_eq!(sqlite_col("VARCHAR(20)"), Col::Text);
        assert_eq!(sqlite_col(""), Col::Any);
        assert_eq!(sqlite_col("BIGINT"), Col::Int);
        assert_eq!(sqlite_col("DATETIME"), Col::Text);
        assert_eq!(sqlite_col("BLOB"), Col::Other);
        assert_eq!(sqlite_col("DECIMAL(10,2)"), Col::Decimal);
        assert_eq!(sqlite_col("DOUBLE"), Col::Float);
    }

    #[test]
    fn postgres_literal_without_semicolon() {
        assert_eq!(literal(DbKind::Postgres, &Lit::Text("a;b".into())), "('a' || chr(59) || 'b')");
        assert_eq!(literal(DbKind::Postgres, &Lit::Text(";".into())), "('' || chr(59) || '')");
        assert_eq!(literal(DbKind::Postgres, &Lit::Text("a\\b".into())), "E'a\\\\b'");
    }

    #[test]
    fn kinds_left_out() {
        let sh = Shape::of("42");
        let sp = Spec { dialect: DbKind::Postgres, mode: Mode::Exact, case_sensitive: false, value: "42", shape: &sh, kinds: &[Kind::Text] };
        assert!(sp.cond(Col::Int, "\"n\"").is_none());
        assert!(sp.cond(Col::Text, "\"n\"").is_some());
        assert!(sp.cond(Col::Other, "\"n\"").is_none());
    }

    #[test]
    fn wide_tables_split() {
        let sh = Shape::of("x");
        let sp = spec(DbKind::Sqlite, Mode::Exact, true, "x", &sh);
        let cols: Vec<Searched> = (0..250).map(|i| Searched { name: format!("c{i}"), cond: sp.cond(Col::Text, &format!("\"c{i}\"")).unwrap() }).collect();
        let st = count_statements(DbKind::Sqlite, "\"t\"", &cols);
        assert_eq!(st.len(), 3);
        assert_eq!(st[2].1.values.len(), 100, "50 columns, each twice");
    }
}
