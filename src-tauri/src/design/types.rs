//! Column types per dialect: the dropdown's list, what a type is (string, integer…), how a
//! column's type is written, and the ranges the data-loss checks compare against.

use crate::drivers::DbKind;

use super::model::{Column, TypeOption};

/// (name, category, takes length, takes scale, default length)
type Spec = (&'static str, &'static str, bool, bool, Option<&'static str>);

const MYSQL: &[Spec] = &[
    ("int", "integer", false, false, None),
    ("bigint", "integer", false, false, None),
    ("tinyint", "integer", true, false, None),
    ("smallint", "integer", false, false, None),
    ("mediumint", "integer", false, false, None),
    ("decimal", "decimal", true, true, Some("10")),
    ("float", "float", false, false, None),
    ("double", "float", false, false, None),
    ("bit", "integer", true, false, Some("1")),
    ("varchar", "string", true, false, Some("255")),
    ("char", "string", true, false, Some("1")),
    ("text", "string", false, false, None),
    ("tinytext", "string", false, false, None),
    ("mediumtext", "string", false, false, None),
    ("longtext", "string", false, false, None),
    ("enum", "enum", false, false, None),
    ("set", "enum", false, false, None),
    ("date", "datetime", false, false, None),
    ("datetime", "datetime", true, false, None),
    ("timestamp", "datetime", true, false, None),
    ("time", "datetime", true, false, None),
    ("year", "datetime", false, false, None),
    ("json", "json", false, false, None),
    ("binary", "binary", true, false, Some("16")),
    ("varbinary", "binary", true, false, Some("255")),
    ("blob", "binary", false, false, None),
    ("tinyblob", "binary", false, false, None),
    ("mediumblob", "binary", false, false, None),
    ("longblob", "binary", false, false, None),
    ("geometry", "other", false, false, None),
    ("point", "other", false, false, None),
    ("linestring", "other", false, false, None),
    ("polygon", "other", false, false, None),
];

const POSTGRES: &[Spec] = &[
    ("integer", "integer", false, false, None),
    ("bigint", "integer", false, false, None),
    ("smallint", "integer", false, false, None),
    ("numeric", "decimal", true, true, None),
    ("real", "float", false, false, None),
    ("double precision", "float", false, false, None),
    ("boolean", "bool", false, false, None),
    ("text", "string", false, false, None),
    ("varchar", "string", true, false, Some("255")),
    ("char", "string", true, false, Some("1")),
    ("uuid", "other", false, false, None),
    ("date", "datetime", false, false, None),
    ("timestamptz", "datetime", true, false, None),
    ("timestamp", "datetime", true, false, None),
    ("time", "datetime", true, false, None),
    ("timetz", "datetime", true, false, None),
    ("interval", "datetime", false, false, None),
    ("jsonb", "json", false, false, None),
    ("json", "json", false, false, None),
    ("bytea", "binary", false, false, None),
    ("inet", "other", false, false, None),
    ("cidr", "other", false, false, None),
    ("macaddr", "other", false, false, None),
    ("money", "decimal", false, false, None),
    ("bit", "other", true, false, Some("1")),
    ("varbit", "other", true, false, None),
    ("xml", "string", false, false, None),
    ("tsvector", "other", false, false, None),
    ("point", "other", false, false, None),
];

const SQLITE: &[Spec] = &[
    ("INTEGER", "integer", false, false, None),
    ("TEXT", "string", false, false, None),
    ("REAL", "float", false, false, None),
    ("NUMERIC", "decimal", false, false, None),
    ("BLOB", "binary", false, false, None),
    ("ANY", "other", false, false, None),
    ("VARCHAR", "string", true, false, Some("255")),
    ("DECIMAL", "decimal", true, true, Some("10")),
    ("BIGINT", "integer", false, false, None),
    ("BOOLEAN", "bool", false, false, None),
    ("DATE", "datetime", false, false, None),
    ("DATETIME", "datetime", false, false, None),
    ("JSON", "json", false, false, None),
];

fn specs(dialect: DbKind) -> &'static [Spec] {
    match dialect {
        DbKind::Mysql => MYSQL,
        DbKind::Postgres => POSTGRES,
        _ => SQLITE,
    }
}

/// The dropdown's list (PostgreSQL enums are added by the reader).
pub fn options(dialect: DbKind) -> Vec<TypeOption> {
    specs(dialect)
        .iter()
        .map(
            |&(name, category, length, scale, default_length)| TypeOption {
                name: name.to_owned(),
                category,
                length,
                scale,
                default_length,
                values: Vec::new(),
            },
        )
        .collect()
}

/// PostgreSQL's spelling of a type → the short alias the dropdown uses.
pub fn pg_alias(name: &str) -> String {
    match name {
        "character varying" => "varchar".into(),
        "character" => "char".into(),
        "timestamp with time zone" => "timestamptz".into(),
        "timestamp without time zone" => "timestamp".into(),
        "time with time zone" => "timetz".into(),
        "time without time zone" => "time".into(),
        "bit varying" => "varbit".into(),
        other => other.to_owned(),
    }
}

/// Lower-case base type with aliases folded, for comparisons (`int4` → `integer`…).
pub fn canonical(dialect: DbKind, data_type: &str) -> String {
    let t = data_type.trim().to_ascii_lowercase();
    match dialect {
        DbKind::Postgres => match t.as_str() {
            "int" | "int4" => "integer".into(),
            "int8" => "bigint".into(),
            "int2" => "smallint".into(),
            "float8" | "float" => "double precision".into(),
            "float4" => "real".into(),
            "bool" => "boolean".into(),
            "decimal" => "numeric".into(),
            "character varying" => "varchar".into(),
            "character" | "bpchar" => "char".into(),
            "timestamp with time zone" => "timestamptz".into(),
            "timestamp without time zone" => "timestamp".into(),
            "time with time zone" => "timetz".into(),
            "time without time zone" => "time".into(),
            "serial" | "serial4" => "integer".into(),
            "bigserial" | "serial8" => "bigint".into(),
            "smallserial" | "serial2" => "smallint".into(),
            _ => t,
        },
        DbKind::Mysql => match t.as_str() {
            "integer" => "int".into(),
            "numeric" | "dec" | "fixed" => "decimal".into(),
            "bool" | "boolean" => "tinyint".into(),
            "real" | "double precision" => "double".into(),
            _ => t,
        },
        _ => t,
    }
}

/// What kind of value a type holds: `string`, `integer`, `decimal`, `float`, `bool`,
/// `datetime`, `binary`, `json`, `enum`, `other`.
pub fn category(dialect: DbKind, data_type: &str) -> &'static str {
    let t = canonical(dialect, data_type);
    if let Some(s) = specs(dialect).iter().find(|s| s.0.eq_ignore_ascii_case(&t)) {
        return s.1;
    }
    if dialect == DbKind::Sqlite {
        // Affinity rules.
        let u = t.to_ascii_uppercase();
        return if u.contains("INT") {
            "integer"
        } else if u.contains("CHAR") || u.contains("CLOB") || u.contains("TEXT") {
            "string"
        } else if u.contains("BLOB") {
            "binary"
        } else if u.contains("REAL") || u.contains("FLOA") || u.contains("DOUB") {
            "float"
        } else if u.contains("BOOL") {
            "bool"
        } else if u.contains("DATE") || u.contains("TIME") {
            "datetime"
        } else {
            "decimal"
        };
    }
    match t.as_str() {
        "character varying" | "character" | "bpchar" | "name" | "citext" | "nvarchar" | "nchar" => {
            "string"
        }
        _ => "other",
    }
}

/// Integer range of a type: (min, max). `None` for non-integers and SQLite.
pub fn int_range(dialect: DbKind, data_type: &str, unsigned: bool) -> Option<(i128, i128)> {
    let t = canonical(dialect, data_type);
    let bits = match (dialect, t.as_str()) {
        (DbKind::Mysql, "tinyint") => 8,
        (DbKind::Mysql, "smallint") | (DbKind::Postgres, "smallint") => 16,
        (DbKind::Mysql, "mediumint") => 24,
        (DbKind::Mysql, "int") | (DbKind::Postgres, "integer") => 32,
        (DbKind::Mysql, "bigint") | (DbKind::Postgres, "bigint") => 64,
        _ => return None,
    };
    Some(if unsigned {
        (0, (1i128 << bits) - 1)
    } else {
        (-(1i128 << (bits - 1)), (1i128 << (bits - 1)) - 1)
    })
}

/// Types with a maximum length in characters (or bytes for binary): the length field.
pub fn length_limited(dialect: DbKind, data_type: &str) -> bool {
    let t = canonical(dialect, data_type);
    match dialect {
        DbKind::Mysql => matches!(t.as_str(), "varchar" | "char" | "binary" | "varbinary"),
        DbKind::Postgres => matches!(t.as_str(), "varchar" | "char"),
        // SQLite does not enforce lengths.
        _ => false,
    }
}

/// Text-like types without a length limit (`text` in every dialect, MySQL's TEXT sizes…).
pub fn unlimited_text(dialect: DbKind, data_type: &str) -> bool {
    category(dialect, data_type) == "string" && !length_limited(dialect, data_type)
}

/// Whether the column takes a character set / collation (MySQL).
pub fn takes_charset(dialect: DbKind, data_type: &str) -> bool {
    dialect == DbKind::Mysql && matches!(category(dialect, data_type), "string" | "enum")
}

/// The type of `c` as written in DDL: `varchar(40)`, `numeric(12,2)`, `int unsigned`,
/// `enum('a','b')`, `text[]`, `timestamptz(3)`.
pub fn render(dialect: DbKind, c: &Column) -> String {
    let base = c.data_type.trim();
    let mut out = String::from(base);
    let t = canonical(dialect, base);
    if dialect == DbKind::Mysql && (t == "enum" || t == "set") {
        let members: Vec<String> = c
            .values
            .iter()
            .map(|v| crate::transfer::sqlgen::string_literal(DbKind::Mysql, v))
            .collect();
        out.push('(');
        out.push_str(&members.join(","));
        out.push(')');
    } else if let Some(len) = c.length.as_deref().map(str::trim).filter(|l| !l.is_empty()) {
        out.push('(');
        out.push_str(len);
        if let Some(scale) = c.scale.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            out.push(',');
            out.push_str(scale);
        }
        out.push(')');
    }
    if dialect == DbKind::Mysql && c.unsigned && category(dialect, base) != "enum" {
        out.push_str(" unsigned");
    }
    if dialect == DbKind::Mysql && c.zerofill && matches!(category(dialect, base), "integer" | "decimal" | "float") {
        out.push_str(" zerofill");
    }
    if dialect == DbKind::Postgres && c.array {
        out.push_str("[]");
    }
    out
}

/// MySQL spatial types (the ones that take an SRID).
pub fn is_spatial(data_type: &str) -> bool {
    matches!(
        data_type.trim().to_ascii_lowercase().as_str(),
        "geometry" | "point" | "linestring" | "polygon" | "multipoint" | "multilinestring" | "multipolygon"
            | "geometrycollection" | "geomcollection"
    )
}

/// Splits `name(args)` into the name and its arguments (`numeric(12, 2)` → `numeric`, 12, 2).
pub fn split_args(declared: &str) -> (String, Option<String>, Option<String>) {
    let declared = declared.trim();
    let Some(open) = declared.find('(') else {
        return (declared.to_owned(), None, None);
    };
    let close = declared.rfind(')').unwrap_or(declared.len());
    let name = format!(
        "{}{}",
        declared[..open].trim(),
        declared.get(close + 1..).unwrap_or("").trim_end()
    );
    let args: Vec<String> = declared[open + 1..close.max(open + 1)]
        .split(',')
        .map(|a| a.trim().to_owned())
        .collect();
    let name = name.trim().to_owned();
    (
        name,
        args.first().cloned().filter(|a| !a.is_empty()),
        args.get(1).cloned().filter(|a| !a.is_empty()),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn col(t: &str) -> Column {
        Column {
            id: "c".into(),
            name: "c".into(),
            data_type: t.into(),
            nullable: true,
            ..Default::default()
        }
    }

    #[test]
    fn types_render_per_dialect() {
        let mut c = col("varchar");
        c.length = Some("40".into());
        assert_eq!(render(DbKind::Postgres, &c), "varchar(40)");
        c.array = true;
        assert_eq!(render(DbKind::Postgres, &c), "varchar(40)[]");
        assert_eq!(render(DbKind::Mysql, &c), "varchar(40)");
        let mut d = col("decimal");
        d.length = Some("12".into());
        d.scale = Some("2".into());
        d.unsigned = true;
        assert_eq!(render(DbKind::Mysql, &d), "decimal(12,2) unsigned");
        let mut e = col("enum");
        e.values = vec!["a".into(), "it's".into()];
        assert_eq!(render(DbKind::Mysql, &e), "enum('a','it''s')");
    }

    #[test]
    fn args_are_split() {
        assert_eq!(
            split_args("DECIMAL(12, 2)"),
            ("DECIMAL".into(), Some("12".into()), Some("2".into()))
        );
        assert_eq!(split_args("INTEGER"), ("INTEGER".into(), None, None));
        assert_eq!(
            split_args("varchar(40)"),
            ("varchar".into(), Some("40".into()), None)
        );
    }

    #[test]
    fn ranges_and_categories() {
        assert_eq!(int_range(DbKind::Mysql, "tinyint", true), Some((0, 255)));
        assert_eq!(
            int_range(DbKind::Postgres, "int4", false),
            Some((-2147483648, 2147483647))
        );
        assert_eq!(int_range(DbKind::Sqlite, "INTEGER", false), None);
        assert_eq!(category(DbKind::Sqlite, "VARCHAR(20)"), "string");
        assert_eq!(category(DbKind::Postgres, "character varying"), "string");
        assert!(length_limited(DbKind::Postgres, "character varying"));
        assert!(unlimited_text(DbKind::Mysql, "mediumtext"));
    }
}
