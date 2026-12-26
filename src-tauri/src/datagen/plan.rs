//! What a table needs from the generator: its columns with their types ([`Target`]), keys,
//! unique groups, foreign keys and simple CHECK bounds, read through the table designer's
//! reader (`design::read`); and the generator picked for each column by default.

use serde::Serialize;

use super::checks::{self, ColumnCheck};
use super::gen::{today, Gen, Kind, Locale, Target, TimeKind};
use crate::design::model::{AutoKind, DefaultValue, TableDesign};
use crate::design::{read, types};
use crate::drivers::{DbKind, RelationalConnection, TableRef};
use crate::edit::Param;
use crate::error::DbResult;
use crate::transfer::sqlgen;

/// One column, for the dialog.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ColumnPlan {
    pub name: String,
    /// The type as written in the table (`varchar(20)`, `numeric(12,2)`, `mood`).
    pub type_text: String,
    pub nullable: bool,
    pub target: Target,
    pub primary_key: bool,
    /// In a primary key or unique constraint / index.
    pub unique: bool,
    /// `table.column` it references.
    pub references: Option<String>,
    /// Why the column is left out by default (`自增`, `标识列`, `生成列`, `rowid`).
    pub auto: Option<String>,
    /// Generated columns can only be skipped.
    pub generated: bool,
    pub default: Option<String>,
    /// ENUM members, PostgreSQL enum labels, or a CHECK's IN list.
    pub values: Vec<String>,
    /// A CHECK's bounds, for the dialog to show.
    pub check: Option<String>,
    pub suggested: Gen,
    pub suggested_null: f64,
}

/// A foreign key of the table, by column index.
#[derive(Debug, Clone)]
pub struct Fk {
    pub columns: Vec<usize>,
    pub table: TableRef,
    pub ref_columns: Vec<String>,
}

/// A table as the generator sees it.
#[derive(Debug, Clone)]
pub struct Described {
    pub table: TableRef,
    pub design: TableDesign,
    pub columns: Vec<ColumnPlan>,
    pub checks: Vec<ColumnCheck>,
    /// Column sets that must be unique (primary key, unique constraints and indexes).
    pub unique_groups: Vec<Vec<usize>>,
    pub fks: Vec<Fk>,
    pub rows: Option<u64>,
}

impl Described {
    pub fn column_index(&self, name: &str) -> Option<usize> {
        self.columns.iter().position(|c| c.name == name)
    }
}

pub async fn describe(
    conn: &dyn RelationalConnection,
    dialect: DbKind,
    table: &TableRef,
    locale: Locale,
) -> DbResult<Described> {
    let loaded = read::load(conn, dialect, table).await?;
    let design = loaded.design;
    let names: Vec<String> = design.columns.iter().map(|c| c.name.clone()).collect();
    let idx = |id: &str| design.columns.iter().position(|c| c.id == id);

    let mut found = vec![ColumnCheck::default(); names.len()];
    for ch in &design.checks {
        checks::apply(&ch.expression, &names, &mut found);
    }

    let pg_enums = if dialect == DbKind::Postgres {
        pg_enum_labels(conn, table).await.unwrap_or_default()
    } else {
        Vec::new()
    };

    let mut unique_groups: Vec<Vec<usize>> = Vec::new();
    let mut add_group = |g: Vec<usize>| {
        if !g.is_empty() && !unique_groups.contains(&g) {
            unique_groups.push(g);
        }
    };
    let pk: Vec<usize> = design.pk_columns().iter().filter_map(|c| idx(c)).collect();
    add_group(pk.clone());
    for u in &design.uniques {
        add_group(u.columns.iter().filter_map(|c| idx(c)).collect());
    }
    for ix in design
        .indexes
        .iter()
        .filter(|i| i.unique && i.where_clause.is_none())
    {
        let cols: Option<Vec<usize>> = ix
            .parts
            .iter()
            .map(|p| p.column.as_deref().and_then(idx))
            .collect();
        if let Some(cols) = cols {
            add_group(cols);
        }
    }

    let fks: Vec<Fk> = design
        .foreign_keys
        .iter()
        .filter_map(|f| {
            let cols: Option<Vec<usize>> = f.columns.iter().map(|c| idx(c)).collect();
            let table = match dialect {
                DbKind::Postgres => TableRef {
                    database: table.database.clone(),
                    schema: Some(
                        f.ref_schema
                            .clone()
                            .or_else(|| table.schema.clone())
                            .unwrap_or_else(|| "public".into()),
                    ),
                    name: f.ref_table.clone(),
                },
                DbKind::Mysql => TableRef {
                    database: f
                        .ref_schema
                        .clone()
                        .unwrap_or_else(|| table.database.clone()),
                    schema: None,
                    name: f.ref_table.clone(),
                },
                _ => TableRef {
                    database: table.database.clone(),
                    schema: None,
                    name: f.ref_table.clone(),
                },
            };
            Some(Fk {
                columns: cols?,
                table,
                ref_columns: f.ref_columns.clone(),
            })
        })
        .collect();

    let table_charset = design.options.charset.clone();
    let sqlite_rowid = dialect == DbKind::Sqlite
        && !design.options.without_rowid
        && pk.len() == 1
        && design.columns[pk[0]]
            .data_type
            .eq_ignore_ascii_case("integer");

    let mut columns = Vec::with_capacity(names.len());
    for (i, c) in design.columns.iter().enumerate() {
        let mut target = target_of(dialect, c, table_charset.as_deref());
        let mut values = c.values.clone();
        if let Some((_, labels)) = pg_enums.iter().find(|(n, _)| n == &c.name) {
            values = labels.clone();
            target.kind = Kind::String;
        }
        if c.data_type.eq_ignore_ascii_case("set") {
            // MySQL SET: one member at a time is always valid.
            target.kind = Kind::String;
        }
        let check = &found[i];
        if let Some(v) = &check.values {
            values = if values.is_empty() {
                v.clone()
            } else {
                values.into_iter().filter(|x| v.contains(x)).collect()
            };
        }
        if let Some(m) = check.max_len {
            target.max_len = Some(target.max_len.map_or(m, |x| x.min(m)));
        }
        let in_unique = unique_groups.iter().any(|g| g.contains(&i));
        let single_unique = unique_groups.iter().any(|g| g.len() == 1 && g[0] == i);
        let fk = fks.iter().find(|f| f.columns.contains(&i));
        let auto = if c.generated.is_some() {
            Some(trs!(DATAGEN_GENERATED_COLUMN).to_owned())
        } else {
            match c.auto {
                Some(AutoKind::Increment) => Some(trs!(DATAGEN_AUTO_INCREMENT).into()),
                Some(AutoKind::IdentityAlways) => Some(trs!(DATAGEN_IDENTITY_ALWAYS).into()),
                Some(AutoKind::IdentityByDefault) => Some(trs!(DATAGEN_IDENTITY).into()),
                Some(AutoKind::Serial) => Some(trs!(DATAGEN_AUTO_INCREMENT_SERIAL).into()),
                None if sqlite_rowid && pk[0] == i => Some("rowid".into()),
                None => None,
            }
        };
        let references = fk.map(|f| {
            let pos = f.columns.iter().position(|x| *x == i).unwrap_or(0);
            format!(
                "{}.{}",
                f.table.name,
                f.ref_columns.get(pos).cloned().unwrap_or_default()
            )
        });
        let mut col = ColumnPlan {
            name: c.name.clone(),
            type_text: types::render(dialect, c),
            nullable: c.nullable,
            target,
            primary_key: pk.contains(&i),
            unique: in_unique,
            references,
            auto,
            generated: c.generated.is_some(),
            default: c.default.as_ref().map(|d| match d {
                DefaultValue::Value(v) | DefaultValue::Expression(v) => v.clone(),
            }),
            values,
            check: describe_check(check),
            suggested: Gen::Null,
            suggested_null: 0.0,
        };
        col.suggested = suggest(
            &col,
            check,
            fk.is_some(),
            single_unique && pk.len() == 1 && col.primary_key,
            locale,
        );
        // A bare `name` in a products / categories table names a thing, not a person.
        if col.suggested == Gen::Name
            && names_things(&table.name)
            && col.name.eq_ignore_ascii_case("name")
        {
            let max = col.target.max_len.unwrap_or(u32::MAX).min(20);
            col.suggested = Gen::Text {
                min: 4.min(max),
                max,
            };
        }
        col.suggested_null =
            if col.nullable && !col.unique && fk.is_none() && !col.suggested.omitted() {
                0.1
            } else {
                0.0
            };
        columns.push(col);
    }

    Ok(Described {
        table: table.clone(),
        design,
        columns,
        checks: found,
        unique_groups,
        fks,
        rows: loaded.stats.rows,
    })
}

fn describe_check(c: &ColumnCheck) -> Option<String> {
    let mut parts = Vec::new();
    if let Some((v, open)) = c.min {
        parts.push(format!("{} {v}", if open { ">" } else { "≥" }));
    }
    if let Some((v, open)) = c.max {
        parts.push(format!("{} {v}", if open { "<" } else { "≤" }));
    }
    if let Some(n) = c.min_len {
        parts.push(tr!(DATAGEN_LENGTH_AT_LEAST, n));
    }
    if let Some(n) = c.max_len {
        parts.push(tr!(DATAGEN_LENGTH_N, n));
    }
    (!parts.is_empty()).then(|| parts.join(trs!(DATAGEN_LIST_SEP)))
}

/// Enum labels of the table's enum-typed columns (PostgreSQL).
async fn pg_enum_labels(
    conn: &dyn RelationalConnection,
    table: &TableRef,
) -> DbResult<Vec<(String, Vec<String>)>> {
    let regclass = sqlgen::table_ref(DbKind::Postgres, table);
    let r = conn
        .exec_params(
            "SELECT a.attname::text, e.enumlabel::text FROM pg_attribute a \
             JOIN pg_enum e ON e.enumtypid = a.atttypid \
             WHERE a.attrelid = $1::text::regclass AND a.attnum > 0 AND NOT a.attisdropped \
             ORDER BY a.attnum, e.enumsortorder",
            vec![Param::Text(regclass)],
        )
        .await?;
    let mut out: Vec<(String, Vec<String>)> = Vec::new();
    for row in r.rows {
        let cell = |i: usize| match row.get(i) {
            Some(crate::value::Cell::Text(s)) => s.clone(),
            _ => String::new(),
        };
        let (name, label) = (cell(0), cell(1));
        match out.last_mut() {
            Some((n, labels)) if *n == name => labels.push(label),
            _ => out.push((name, vec![label])),
        }
    }
    Ok(out)
}

/// The column's type as far as generating goes.
pub fn target_of(
    dialect: DbKind,
    c: &crate::design::model::Column,
    table_charset: Option<&str>,
) -> Target {
    let t = types::canonical(dialect, &c.data_type).to_ascii_lowercase();
    let len: Option<u32> = c.length.as_deref().and_then(|l| l.trim().parse().ok());
    let scale: Option<u32> = c.scale.as_deref().and_then(|l| l.trim().parse().ok());
    let mut target = Target {
        array: c.array,
        bool_as_int: dialect != DbKind::Postgres,
        ..Default::default()
    };
    let category = types::category(dialect, &c.data_type);
    target.kind = match category {
        "string" => Kind::String,
        "integer" => Kind::Integer,
        "decimal" => Kind::Decimal,
        "float" => Kind::Float,
        "bool" => Kind::Bool,
        "datetime" => Kind::DateTime,
        "json" => Kind::Json,
        "binary" => Kind::Binary,
        "enum" => Kind::String,
        _ if t == "uuid" => Kind::Uuid,
        _ => Kind::Other,
    };
    // MySQL tinyint(1) and bit(1) are booleans.
    if dialect == DbKind::Mysql
        && ((t == "tinyint" && len == Some(1)) || (t == "bit" && len.unwrap_or(1) == 1))
    {
        target.kind = Kind::Bool;
    }
    match target.kind {
        Kind::String | Kind::Binary => {
            if types::length_limited(dialect, &c.data_type) || dialect == DbKind::Sqlite {
                target.max_len = len;
            }
            if dialect == DbKind::Mysql && target.max_len.is_none() {
                target.max_len = match t.as_str() {
                    "tinytext" | "tinyblob" => Some(255),
                    "text" | "blob" => Some(65_535 / 4),
                    _ => None,
                };
            }
            if matches!(t.as_str(), "char" | "bpchar" | "character") && target.max_len.is_none() {
                target.max_len = Some(1);
            }
        }
        Kind::Integer => {
            if let Some((lo, hi)) = types::int_range(dialect, &c.data_type, c.unsigned) {
                target.int_min = Some(lo.max(i128::from(i64::MIN)) as i64);
                target.int_max = Some(hi.min(i128::from(i64::MAX)) as i64);
            }
            if dialect == DbKind::Mysql && t == "bit" {
                let bits = len.unwrap_or(1).min(63);
                target.int_min = Some(0);
                target.int_max = Some((1i64 << bits) - 1);
            }
        }
        Kind::Decimal => {
            target.precision = len.or((dialect == DbKind::Mysql).then_some(10));
            target.scale = scale.or_else(|| target.precision.map(|_| 0));
        }
        Kind::DateTime => {
            target.time = match t.as_str() {
                "date" => TimeKind::Date,
                "time" | "timetz" | "time without time zone" | "time with time zone" => {
                    TimeKind::Time
                }
                "timestamptz" | "timestamp with time zone" => TimeKind::DateTimeTz,
                "year" => TimeKind::Year,
                "interval" => TimeKind::Time,
                _ => TimeKind::DateTime,
            };
            if dialect == DbKind::Sqlite && t.contains("date") && !t.contains("time") {
                target.time = TimeKind::Date;
            }
        }
        _ => {}
    }
    if dialect == DbKind::Mysql {
        let cs = c
            .charset
            .as_deref()
            .or(table_charset)
            .unwrap_or("utf8mb4")
            .to_ascii_lowercase();
        const WIDE: &[&str] = &["utf8", "utf16", "utf32", "ucs2", "gb", "big5", "binary"];
        target.ascii_only = !WIDE.iter().any(|w| cs.starts_with(w));
    }
    target
}

/// The default generator for a column, by type, name and constraints.
/// Tables whose rows are things (products, categories, tags), judged by the table name.
fn names_things(table: &str) -> bool {
    let t = table.to_ascii_lowercase();
    [
        "product", "item", "goods", "sku", "categor", "brand", "tag", "catalog", "商品", "分类",
    ]
    .iter()
    .any(|w| t.contains(w))
}

pub fn suggest(
    col: &ColumnPlan,
    check: &ColumnCheck,
    fk: bool,
    sole_pk: bool,
    locale: Locale,
) -> Gen {
    if col.generated || col.auto.is_some() {
        return Gen::Skip;
    }
    if fk {
        return Gen::Foreign;
    }
    if !col.values.is_empty() {
        return Gen::Choice {
            values: col.values.clone(),
        };
    }
    let n = col.name.to_ascii_lowercase();
    let has = |words: &[&str]| words.iter().any(|w| n.contains(w));
    let ends = |words: &[&str]| {
        words
            .iter()
            .any(|w| n == *w || n.ends_with(&format!("_{w}")) || n.ends_with(w))
    };
    let t = &col.target;
    let (now, _) = today();
    let year_secs = 365 * 86_400;
    // Whole days: "2024-12-11 ~ 2026-12-11" reads better than the current UTC time.
    let date = |secs: i64| super::gen::format_time(secs, TimeKind::Date);
    let gen = match t.kind {
        Kind::Uuid => Gen::Uuid,
        Kind::Bool => Gen::Bool { ratio: 0.5 },
        Kind::Json => Gen::Json,
        Kind::Binary => Gen::Bytes {
            min: 16.min(t.max_len.unwrap_or(16)),
            max: 64.min(t.max_len.unwrap_or(64)),
        },
        Kind::DateTime => match t.time {
            TimeKind::Time => Gen::DateTime {
                min: "08:00:00".into(),
                max: "20:00:00".into(),
            },
            TimeKind::Year => Gen::DateTime {
                min: "1990".into(),
                max: "2030".into(),
            },
            _ if has(&["birth", "born", "dob", "生日"]) => Gen::DateTime {
                min: "1960-01-01".into(),
                max: "2005-12-31".into(),
            },
            _ => Gen::DateTime {
                min: date(now - 2 * year_secs),
                max: date(now),
            },
        },
        Kind::Integer => {
            if sole_pk {
                Gen::Sequence {
                    start: None,
                    step: 1,
                }
            } else {
                let (lo, hi) = if ends(&["age"]) {
                    (18, 70)
                } else if ends(&["year"]) {
                    (1990, 2030)
                } else if has(&["rating", "star"]) {
                    (1, 5)
                } else if has(&["score", "percent"]) {
                    (0, 100)
                } else if has(&["qty", "quantity"]) {
                    (1, 10)
                } else if has(&["count", "stock", "num", "total"]) {
                    (0, 1000)
                } else if has(&["status", "state", "type", "level", "flag"]) {
                    (0, 5)
                } else if has(&["sort", "order", "position", "rank", "seq"]) {
                    (0, 1000)
                } else if has(&["price", "amount", "cost", "fee", "salary", "balance"]) {
                    (1, 10_000)
                } else {
                    (1, 100_000)
                };
                let lo = lo.max(t.int_min.unwrap_or(i64::MIN));
                let hi = hi.min(t.int_max.unwrap_or(i64::MAX)).max(lo);
                Gen::Int { min: lo, max: hi }
            }
        }
        Kind::Decimal | Kind::Float => {
            let (lo, hi) = if has(&["lat"]) && !has(&["late"]) {
                (-90.0, 90.0)
            } else if has(&["lng", "lon"]) {
                (-180.0, 180.0)
            } else if has(&["rate", "ratio"]) {
                (0.0, 1.0)
            } else if has(&["percent", "discount"]) {
                (0.0, 100.0)
            } else if has(&[
                "price", "amount", "total", "cost", "salary", "balance", "fee", "money",
            ]) {
                (1.0, 10_000.0)
            } else {
                (0.0, 1000.0)
            };
            let scale = if has(&["lat", "lng", "lon"]) {
                Some(t.scale.unwrap_or(6).min(6))
            } else {
                None
            };
            Gen::Decimal {
                min: lo,
                max: hi,
                scale,
            }
        }
        Kind::String | Kind::Other => string_gen(&n, col, locale),
    };
    apply_check(gen, check, t)
}

fn string_gen(n: &str, col: &ColumnPlan, locale: Locale) -> Gen {
    let has = |words: &[&str]| words.iter().any(|w| n.contains(w));
    let t = col.type_text.to_ascii_lowercase();
    if col.target.kind == Kind::Other {
        if t.starts_with("inet") || t.starts_with("cidr") {
            return Gen::Ip;
        }
        if t.starts_with("macaddr") {
            return Gen::Choice {
                values: vec![
                    "08:00:2b:01:02:03".into(),
                    "08:00:2b:0a:0b:0c".into(),
                    "52:54:00:12:34:56".into(),
                ],
            };
        }
        if t.starts_with("interval") {
            return Gen::Choice {
                values: vec![
                    "1 hour".into(),
                    "1 day".into(),
                    "7 days".into(),
                    "30 days".into(),
                ],
            };
        }
        if t.starts_with("bit") || t.starts_with("varbit") {
            return Gen::Choice {
                values: vec!["0".into(), "1".into()],
            };
        }
        if t.starts_with("point") {
            return Gen::Fixed {
                value: "(0,0)".into(),
            };
        }
        if t.starts_with("xml") {
            return Gen::Fixed {
                value: "<item/>".into(),
            };
        }
        if !t.starts_with("tsvector") && !t.starts_with("money") {
            // Geometry and the like: nothing sensible to make.
            return if col.nullable {
                Gen::Null
            } else {
                Gen::Default
            };
        }
        if t.starts_with("money") {
            return Gen::Decimal {
                min: 1.0,
                max: 10_000.0,
                scale: Some(2),
            };
        }
    }
    let max = col.target.max_len.unwrap_or(u32::MAX);
    if has(&["email", "mail"]) {
        Gen::Email
    } else if has(&["phone", "mobile", "tel", "手机", "电话"]) {
        Gen::Phone
    } else if has(&["uuid", "guid"]) {
        Gen::Uuid
    } else if has(&[
        "url", "website", "homepage", "link", "avatar", "image", "photo", "pic",
    ]) {
        Gen::Url
    } else if n == "ip" || n.ends_with("_ip") || n.starts_with("ip_") || has(&["ipaddr"]) {
        Gen::Ip
    } else if has(&["first_name", "firstname", "given"]) {
        Gen::FirstName
    } else if has(&["last_name", "lastname", "surname", "family_name"]) {
        Gen::LastName
    } else if has(&["user", "login", "account", "nick"]) {
        Gen::Username
    } else if has(&["company", "corp", "employer", "vendor", "supplier", "公司"]) {
        Gen::Company
    } else if has(&["city", "城市"]) {
        Gen::City
    } else if has(&["address", "addr", "street", "location", "地址"]) {
        Gen::Address
    } else if has(&["gender", "sex", "性别"]) {
        Gen::Choice {
            values: if locale == Locale::Zh && !col.target.ascii_only {
                vec!["男".into(), "女".into()]
            } else {
                vec!["male".into(), "female".into()]
            },
        }
    } else if has(&["currency"]) {
        Gen::Choice {
            values: vec!["CNY".into(), "USD".into(), "EUR".into(), "JPY".into()],
        }
    } else if has(&["status", "state"]) {
        Gen::Choice {
            values: vec!["active".into(), "inactive".into(), "pending".into()],
        }
    } else if n == "name"
        || n.ends_with("_name")
        || n.ends_with("name")
        || has(&["contact", "author", "owner", "姓名", "名字"])
    {
        if has(&["product", "item", "goods", "title"]) {
            Gen::Text {
                min: 4,
                max: 20.min(max),
            }
        } else {
            Gen::Name
        }
    } else if has(&["title", "subject", "headline", "标题"]) {
        Gen::Text {
            min: 5.min(max),
            max: 30.min(max),
        }
    } else if has(&[
        "desc", "content", "body", "remark", "note", "comment", "memo", "summary", "detail", "bio",
        "text", "备注", "描述",
    ]) {
        Gen::Text {
            min: 10.min(max),
            max: 200.min(max),
        }
    } else {
        Gen::Text {
            min: 5.min(max),
            max: 40.min(max),
        }
    }
}

/// Tightens a number range to a CHECK's bounds, a text length to a CHECK's length.
fn apply_check(gen: Gen, c: &ColumnCheck, t: &Target) -> Gen {
    let step = if t.kind == Kind::Integer {
        1.0
    } else {
        10f64.powi(-(t.scale.unwrap_or(2) as i32))
    };
    let lo = c.min.map(|(v, open)| if open { v + step } else { v });
    let hi = c.max.map(|(v, open)| if open { v - step } else { v });
    match gen {
        Gen::Int { min, max } => {
            let mut a = lo.map_or(min, |l| (l.ceil() as i64).max(min));
            let mut b = hi.map_or(max, |h| (h.floor() as i64).min(max));
            if a > b {
                // The name's guess and the check disagree: the check wins.
                a = lo.map_or(min, |l| l.ceil() as i64);
                b = hi.map_or(a.saturating_add(1000), |h| h.floor() as i64);
            }
            Gen::Int { min: a, max: b }
        }
        Gen::Decimal { min, max, scale } => {
            let mut a = lo.map_or(min, |l| l.max(min));
            let mut b = hi.map_or(max, |h| h.min(max));
            if a > b {
                a = lo.unwrap_or(min);
                b = hi.unwrap_or(a + 1000.0);
            }
            Gen::Decimal {
                min: a,
                max: b,
                scale,
            }
        }
        Gen::Text { min, max } => {
            let lo = c.min_len.map_or(min, |m| m.max(min));
            let hi = c.max_len.map_or(max, |m| m.min(max)).max(lo);
            Gen::Text { min: lo, max: hi }
        }
        g => g,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::design::model::Column;

    fn col(name: &str, data_type: &str, len: Option<&str>) -> Column {
        Column {
            id: name.into(),
            name: name.into(),
            data_type: data_type.into(),
            length: len.map(str::to_owned),
            nullable: true,
            ..Default::default()
        }
    }

    fn plan(dialect: DbKind, c: &Column) -> ColumnPlan {
        ColumnPlan {
            name: c.name.clone(),
            type_text: types::render(dialect, c),
            nullable: c.nullable,
            target: target_of(dialect, c, None),
            primary_key: false,
            unique: false,
            references: None,
            auto: None,
            generated: false,
            default: None,
            values: c.values.clone(),
            check: None,
            suggested: Gen::Null,
            suggested_null: 0.0,
        }
    }

    fn pick(dialect: DbKind, c: &Column) -> Gen {
        suggest(
            &plan(dialect, c),
            &ColumnCheck::default(),
            false,
            false,
            Locale::Zh,
        )
    }

    #[test]
    fn picks_by_name_and_type() {
        let d = DbKind::Postgres;
        assert_eq!(pick(d, &col("email", "varchar", Some("100"))), Gen::Email);
        assert_eq!(
            pick(d, &col("mobile_phone", "varchar", Some("20"))),
            Gen::Phone
        );
        assert_eq!(pick(d, &col("full_name", "text", None)), Gen::Name);
        assert_eq!(pick(d, &col("company_name", "text", None)), Gen::Company);
        assert_eq!(pick(d, &col("home_address", "text", None)), Gen::Address);
        assert_eq!(pick(d, &col("website", "text", None)), Gen::Url);
        assert_eq!(pick(d, &col("client_ip", "inet", None)), Gen::Ip);
        assert_eq!(pick(d, &col("token", "uuid", None)), Gen::Uuid);
        assert_eq!(
            pick(d, &col("active", "boolean", None)),
            Gen::Bool { ratio: 0.5 }
        );
        assert_eq!(pick(d, &col("meta", "jsonb", None)), Gen::Json);
        assert_eq!(
            pick(d, &col("age", "integer", None)),
            Gen::Int { min: 18, max: 70 }
        );
        assert!(matches!(
            pick(d, &col("created_at", "timestamptz", None)),
            Gen::DateTime { .. }
        ));
        assert!(
            matches!(pick(d, &col("price", "numeric", Some("10"))), Gen::Decimal { min, max, .. } if min == 1.0 && max == 10_000.0)
        );
        assert!(matches!(
            pick(d, &col("remark", "varchar", Some("50"))),
            Gen::Text { min: 10, max: 50 }
        ));
        // MySQL booleans and enums.
        let m = DbKind::Mysql;
        assert_eq!(
            pick(m, &col("is_vip", "tinyint", Some("1"))),
            Gen::Bool { ratio: 0.5 }
        );
        let mut e = col("status", "enum", None);
        e.values = vec!["a".into(), "b".into()];
        assert_eq!(
            pick(m, &e),
            Gen::Choice {
                values: vec!["a".into(), "b".into()]
            }
        );
        let small = col("level", "tinyint", None);
        assert_eq!(pick(m, &small), Gen::Int { min: 0, max: 5 });
    }

    #[test]
    fn types_set_the_limits() {
        let mut u = col("n", "int", None);
        u.unsigned = true;
        let t = target_of(DbKind::Mysql, &u, None);
        assert_eq!((t.int_min, t.int_max), (Some(0), Some(4_294_967_295)));
        let mut d = col("p", "decimal", Some("8"));
        d.scale = Some("3".into());
        let t = target_of(DbKind::Mysql, &d, None);
        assert_eq!((t.precision, t.scale), (Some(8), Some(3)));
        let t = target_of(DbKind::Postgres, &col("s", "varchar", Some("12")), None);
        assert_eq!(t.max_len, Some(12));
        let mut latin = col("s", "varchar", Some("12"));
        latin.charset = Some("latin1".into());
        assert!(target_of(DbKind::Mysql, &latin, None).ascii_only);
        assert!(
            !target_of(
                DbKind::Mysql,
                &col("s", "varchar", Some("12")),
                Some("utf8mb4")
            )
            .ascii_only
        );
        assert_eq!(
            target_of(DbKind::Postgres, &col("d", "date", None), None).time,
            TimeKind::Date
        );
    }

    #[test]
    fn thing_tables() {
        assert!(names_things("products"));
        assert!(names_things("order_items"));
        assert!(names_things("Categories"));
        assert!(!names_things("customers"));
        assert!(!names_things("users"));
    }

    #[test]
    fn checks_narrow_the_pick() {
        let c = col("age", "integer", None);
        let ch = ColumnCheck {
            min: Some((21.0, false)),
            max: Some((30.0, true)),
            ..Default::default()
        };
        let g = suggest(&plan(DbKind::Postgres, &c), &ch, false, false, Locale::Zh);
        assert_eq!(g, Gen::Int { min: 21, max: 29 });
        let c = col("qty", "integer", None);
        let ch = ColumnCheck {
            min: Some((5000.0, false)),
            ..Default::default()
        };
        let g = suggest(&plan(DbKind::Postgres, &c), &ch, false, false, Locale::Zh);
        assert_eq!(
            g,
            Gen::Int {
                min: 5000,
                max: 6000
            }
        );
    }
}
