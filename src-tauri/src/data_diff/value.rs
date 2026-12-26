//! Values as the data comparison sees them: what a column holds ([`Cat`]), the normal form
//! two values are compared in ([`Canon`]), the order of row keys ([`KeyMode`]) and the SQL
//! literal a value is written back as.
//!
//! Both sides are read as text by the same kind of server (SQLite: storage classes), but
//! the same value can still print differently: `1.50` / `1.5` (columns of another scale),
//! `0.1` / `0.10000000000000001` (float digits), `+08` / `+00` (session time zones), JSON
//! key order and spacing, upper / lower case UUIDs, padded `char(n)`. Every such pair must
//! compare equal, and two values that differ must never: nothing is rounded, NULL is not
//! `''`, and numbers keep every digit.

use std::cmp::Ordering;

use crate::design::model::Column;
use crate::design::types;
use crate::drivers::DbKind;
use crate::value::{Cell, RawValue};

/// What a column holds, for comparing and writing its values.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Cat {
    Int,
    Decimal,
    Float,
    Bool,
    /// Text compared as is (trailing blanks optionally ignored).
    Text,
    /// PostgreSQL `char(n)`: trailing blanks never count.
    Char,
    Uuid,
    Json,
    Date,
    Time,
    TimeTz,
    DateTime,
    DateTimeTz,
    Binary,
    /// PostgreSQL array of the element category.
    Array(Box<Cat>),
    /// Anything else (enums, intervals, network types…): the server's text.
    Other,
}

impl Cat {
    pub fn numeric(&self) -> bool {
        matches!(self, Cat::Int | Cat::Decimal | Cat::Float)
    }

    /// Short label for the UI.
    pub fn label(&self) -> &'static str {
        match self {
            Cat::Int | Cat::Decimal | Cat::Float => "number",
            Cat::Bool => "bool",
            Cat::Text | Cat::Char | Cat::Uuid | Cat::Other => "text",
            Cat::Json => "json",
            Cat::Date | Cat::Time | Cat::TimeTz | Cat::DateTime | Cat::DateTimeTz => "temporal",
            Cat::Binary => "binary",
            Cat::Array(_) => "other",
        }
    }
}

/// The category of a column read by the designer's reader.
pub fn classify(kind: DbKind, c: &Column) -> Cat {
    let base = scalar(kind, &c.data_type);
    if c.array {
        Cat::Array(Box::new(base))
    } else {
        base
    }
}

fn scalar(kind: DbKind, data_type: &str) -> Cat {
    let t = types::canonical(kind, data_type);
    match kind {
        DbKind::Postgres => match t.as_str() {
            "integer" | "bigint" | "smallint" | "oid" => Cat::Int,
            "numeric" => Cat::Decimal,
            "real" | "double precision" => Cat::Float,
            "boolean" => Cat::Bool,
            "char" => Cat::Char,
            "varchar" | "text" | "name" | "citext" => Cat::Text,
            "uuid" => Cat::Uuid,
            "json" | "jsonb" => Cat::Json,
            "date" => Cat::Date,
            "time" => Cat::Time,
            "timetz" => Cat::TimeTz,
            "timestamp" => Cat::DateTime,
            "timestamptz" => Cat::DateTimeTz,
            "bytea" => Cat::Binary,
            _ => Cat::Other,
        },
        DbKind::Mysql => match t.as_str() {
            "tinyint" | "smallint" | "mediumint" | "int" | "bigint" | "year" | "bit" => Cat::Int,
            "decimal" => Cat::Decimal,
            "float" | "double" => Cat::Float,
            "char" | "varchar" | "tinytext" | "text" | "mediumtext" | "longtext" | "enum"
            | "set" => Cat::Text,
            "json" => Cat::Json,
            "date" => Cat::Date,
            "time" => Cat::Time,
            "datetime" | "timestamp" => Cat::DateTime,
            "binary" | "varbinary" | "tinyblob" | "blob" | "mediumblob" | "longblob"
            | "geometry" | "point" | "linestring" | "polygon" | "multipoint"
            | "multilinestring" | "multipolygon" | "geometrycollection" | "vector" => Cat::Binary,
            _ => Cat::Other,
        },
        _ => {
            // SQLite: the declared type's affinity, plus the usual JSON / date names.
            let u = t.to_ascii_lowercase();
            if u.contains("json") {
                Cat::Json
            } else if u.contains("int") {
                Cat::Int
            } else if u.contains("char") || u.contains("clob") || u.contains("text") {
                Cat::Text
            } else if u.contains("blob") || u.is_empty() {
                Cat::Binary
            } else if u.contains("real") || u.contains("floa") || u.contains("doub") {
                Cat::Float
            } else if u.contains("bool") {
                Cat::Bool
            } else if u.contains("datetime") || u.contains("timestamp") {
                Cat::DateTime
            } else if u.contains("date") {
                Cat::Date
            } else if u.contains("time") {
                Cat::Time
            } else {
                Cat::Decimal
            }
        }
    }
}

/// The category to compare a column whose two sides were declared differently with.
/// `None`: the categories cannot be compared value by value (the server's text is used).
pub fn merge_cats(a: &Cat, b: &Cat) -> Option<Cat> {
    if a == b {
        return Some(a.clone());
    }
    match (a, b) {
        (x, y) if x.numeric() && y.numeric() => {
            Some(if matches!(x, Cat::Float) || matches!(y, Cat::Float) {
                Cat::Float
            } else {
                Cat::Decimal
            })
        }
        (Cat::Text | Cat::Char, Cat::Text | Cat::Char) => Some(Cat::Text),
        (Cat::DateTime, Cat::Date) | (Cat::Date, Cat::DateTime) => None,
        _ => None,
    }
}

/// Options that change what counts as equal.
#[derive(Debug, Clone, Copy, Default)]
pub struct CompareOpts {
    /// Trailing blanks of text are ignored (`'a '` = `'a'`).
    pub trim_trailing: bool,
}

/// The normal form two values are compared in.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Canon {
    Null,
    /// A number as canonical decimal text (`-1.5`, `0`, `NaN`, `Infinity`).
    Num(String),
    /// Float bits (`-0` folded into `0`, every NaN the same).
    Float(u64),
    Bool(bool),
    Text(String),
    Bytes(Vec<u8>),
}

/// Whether two values of a column with category `cat` are the same. Values that print the
/// same are equal without parsing (the common case).
pub fn same(kind: DbKind, cat: &Cat, a: &RawValue, b: &RawValue, opts: CompareOpts) -> bool {
    match (a, b) {
        (RawValue::Null, RawValue::Null) => return true,
        (RawValue::Null, _) | (_, RawValue::Null) => return false,
        (RawValue::Text(x), RawValue::Text(y)) if x == y => return true,
        (RawValue::Bytes(x), RawValue::Bytes(y)) => return x == y,
        (RawValue::Int(x), RawValue::Int(y)) => return x == y,
        _ => {}
    }
    canon(kind, cat, a, opts) == canon(kind, cat, b, opts)
}

pub fn canon(kind: DbKind, cat: &Cat, v: &RawValue, opts: CompareOpts) -> Canon {
    match v {
        RawValue::Null => Canon::Null,
        RawValue::Bytes(b) => Canon::Bytes(b.clone()),
        // SQLite storage classes: integers and reals are numbers whatever the column says
        // (SQLite itself finds 1 = 1.0); text stays text, so `'1'` is not 1.
        RawValue::Int(i) => Canon::Num(i.to_string()),
        RawValue::Real(f) => {
            if f.is_finite() {
                Canon::Num(decimal(&format!("{f:?}")).unwrap_or_else(|| format!("{f:?}")))
            } else {
                Canon::Float(float_bits(*f))
            }
        }
        RawValue::Text(s) if kind == DbKind::Sqlite => match cat {
            // Text in a number column is not a number in SQLite: compared as text.
            Cat::Int | Cat::Decimal | Cat::Float | Cat::Bool | Cat::Binary => {
                Canon::Text(text(s, opts))
            }
            other => canon_text(other, s, opts),
        },
        RawValue::Text(s) => canon_text(cat, s, opts),
    }
}

fn text(s: &str, opts: CompareOpts) -> String {
    if opts.trim_trailing {
        s.trim_end_matches(' ').to_owned()
    } else {
        s.to_owned()
    }
}

/// The normal form of a value the server printed as `s`.
pub fn canon_text(cat: &Cat, s: &str, opts: CompareOpts) -> Canon {
    let as_text = || Canon::Text(text(s, opts));
    match cat {
        Cat::Int | Cat::Decimal => match decimal(s) {
            Some(d) => Canon::Num(d),
            None => match special_number(s) {
                Some(n) => Canon::Num(n.into()),
                None => as_text(),
            },
        },
        Cat::Float => match crate::transfer::value::parse_float(s.trim()) {
            Some(f) => Canon::Float(float_bits(f)),
            None => as_text(),
        },
        Cat::Bool => match bool_of(s) {
            Some(b) => Canon::Bool(b),
            None => as_text(),
        },
        Cat::Text | Cat::Other => as_text(),
        Cat::Char => Canon::Text(s.trim_end_matches(' ').to_owned()),
        Cat::Uuid => Canon::Text(
            s.trim()
                .trim_start_matches('{')
                .trim_end_matches('}')
                .to_ascii_lowercase(),
        ),
        Cat::Json => match super::json::canonical(s) {
            Some(j) => Canon::Text(j),
            None => as_text(),
        },
        Cat::Date => Canon::Text(s.trim().to_owned()),
        Cat::Time => Canon::Text(trim_fraction(s.trim())),
        Cat::TimeTz => Canon::Text(time_tz(s.trim())),
        Cat::DateTime => Canon::Text(datetime(s.trim())),
        Cat::DateTimeTz => Canon::Text(datetime_tz(s.trim()).unwrap_or_else(|| datetime(s.trim()))),
        Cat::Binary => match s.strip_prefix("\\x").and_then(crate::edit::decode_hex) {
            Some(b) => Canon::Bytes(b),
            None => as_text(),
        },
        Cat::Array(elem) => match pg_array(s) {
            Some(items) => Canon::Text(array_canon(elem, &items, opts)),
            None => as_text(),
        },
    }
}

fn special_number(s: &str) -> Option<&'static str> {
    match s.trim() {
        "NaN" | "nan" => Some("NaN"),
        "Infinity" | "+Infinity" | "inf" => Some("Infinity"),
        "-Infinity" | "-inf" => Some("-Infinity"),
        _ => None,
    }
}

fn bool_of(s: &str) -> Option<bool> {
    match s.trim().to_ascii_lowercase().as_str() {
        "t" | "true" | "1" | "y" | "yes" | "on" => Some(true),
        "f" | "false" | "0" | "n" | "no" | "off" => Some(false),
        _ => None,
    }
}

fn float_bits(f: f64) -> u64 {
    if f.is_nan() {
        f64::NAN.to_bits()
    } else if f == 0.0 {
        0
    } else {
        f.to_bits()
    }
}

/// Canonical decimal text of a number: `+007.50` → `7.5`, `-0.0` → `0`, `1.5e3` → `1500`,
/// `12E-2` → `0.12`. Exact (string arithmetic), whatever the number of digits. `None` when
/// `s` is not a plain number.
pub fn decimal(s: &str) -> Option<String> {
    let s = s.trim();
    if !crate::transfer::value::is_number(s) {
        return None;
    }
    let (neg, body) = match s.as_bytes()[0] {
        b'-' => (true, &s[1..]),
        b'+' => (false, &s[1..]),
        _ => (false, s),
    };
    let (mant, exp) = match body.find(['e', 'E']) {
        Some(i) => (&body[..i], body[i + 1..].parse::<i64>().ok()?),
        None => (body, 0),
    };
    if exp.abs() > 4096 {
        return None;
    }
    let (int, frac) = mant.split_once('.').unwrap_or((mant, ""));
    let mut digits: Vec<u8> = int.bytes().chain(frac.bytes()).collect();
    // Position of the decimal point inside `digits`.
    let mut point = int.len() as i64 + exp;
    if point < 0 {
        let mut pad = vec![b'0'; (-point) as usize];
        pad.extend_from_slice(&digits);
        digits = pad;
        point = 0;
    }
    if point as usize > digits.len() {
        digits.resize(point as usize, b'0');
    }
    let (i, f) = digits.split_at(point as usize);
    let i = std::str::from_utf8(i).ok()?.trim_start_matches('0');
    let f = std::str::from_utf8(f).ok()?.trim_end_matches('0');
    let i = if i.is_empty() { "0" } else { i };
    let out = if f.is_empty() {
        i.to_owned()
    } else {
        format!("{i}.{f}")
    };
    Some(if neg && out != "0" {
        format!("-{out}")
    } else {
        out
    })
}

/// Orders two canonical decimals (from [`decimal`]) numerically.
pub fn decimal_cmp(a: &str, b: &str) -> Ordering {
    let (na, a) = a.strip_prefix('-').map_or((false, a), |r| (true, r));
    let (nb, b) = b.strip_prefix('-').map_or((false, b), |r| (true, r));
    match (na, nb) {
        (false, true) => return Ordering::Greater,
        (true, false) => return Ordering::Less,
        _ => {}
    }
    let (ai, af) = a.split_once('.').unwrap_or((a, ""));
    let (bi, bf) = b.split_once('.').unwrap_or((b, ""));
    let abs = ai
        .len()
        .cmp(&bi.len())
        .then_with(|| ai.cmp(bi))
        .then_with(|| af.cmp(bf));
    if na {
        abs.reverse()
    } else {
        abs
    }
}

/// `10:00:00.500` → `10:00:00.5`, `10:00:00.000` → `10:00:00`.
fn trim_fraction(s: &str) -> String {
    match s.find('.') {
        Some(dot) => {
            let end = s[dot + 1..]
                .find(|c: char| !c.is_ascii_digit())
                .map_or(s.len(), |i| dot + 1 + i);
            let frac = s[dot + 1..end].trim_end_matches('0');
            let rest = &s[end..];
            if frac.is_empty() {
                format!("{}{rest}", &s[..dot])
            } else {
                format!("{}.{frac}{rest}", &s[..dot])
            }
        }
        None => s.to_owned(),
    }
}

/// `2024-01-02T03:04:05.100` → `2024-01-02 03:04:05.1`.
fn datetime(s: &str) -> String {
    let s = if s.len() > 10 && s.as_bytes()[10] == b'T' {
        format!("{} {}", &s[..10], &s[11..])
    } else {
        s.to_owned()
    };
    trim_fraction(&s)
}

/// A UTC offset `+08`, `+05:30`, `-0330`, `+05:30:15`, `Z` → seconds east of UTC.
fn offset_seconds(s: &str) -> Option<i64> {
    if s == "Z" || s == "z" {
        return Some(0);
    }
    let (sign, rest) = match s.as_bytes().first()? {
        b'+' => (1, &s[1..]),
        b'-' => (-1, &s[1..]),
        _ => return None,
    };
    let digits: String = rest.chars().filter(|c| *c != ':').collect();
    if digits.is_empty()
        || !digits.bytes().all(|c| c.is_ascii_digit())
        || !digits.len().is_multiple_of(2)
        || digits.len() > 6
    {
        return None;
    }
    let part = |i: usize| digits.get(i..i + 2).map_or(Ok(0), str::parse::<i64>);
    let (h, m, sec) = (part(0).ok()?, part(2).ok()?, part(4).ok()?);
    Some(sign * (h * 3600 + m * 60 + sec))
}

/// Splits `…time` from a trailing offset (`+08`, `-05:30`, `Z`).
fn split_offset(s: &str) -> (&str, Option<&str>) {
    if let Some(stripped) = s.strip_suffix(['Z', 'z']) {
        return (stripped, Some("Z"));
    }
    // The offset starts at the last + or - after the time's first colon.
    let colon = match s.find(':') {
        Some(c) => c,
        None => return (s, None),
    };
    match s[colon..].rfind(['+', '-']) {
        Some(i) => (&s[..colon + i], Some(&s[colon + i..])),
        None => (s, None),
    }
}

/// `timetz`: the time and its offset written one way (`10:00:00+08` → `10:00:00+08:00:00`).
fn time_tz(s: &str) -> String {
    let (t, off) = split_offset(s);
    match off.and_then(offset_seconds) {
        Some(o) => {
            let a = o.abs();
            format!(
                "{}{}{:02}:{:02}:{:02}",
                trim_fraction(t),
                if o < 0 { '-' } else { '+' },
                a / 3600,
                a % 3600 / 60,
                a % 60
            )
        }
        None => trim_fraction(s),
    }
}

/// A timestamp with an offset as the UTC instant: `2024-01-01 08:00:00+08` →
/// `2024-01-01 00:00:00Z`. `None` when it is not in that shape (`infinity`, BC dates…).
fn datetime_tz(s: &str) -> Option<String> {
    let s = datetime(s);
    let (local, off) = split_offset(&s);
    let off = offset_seconds(off?)?;
    let b = local.as_bytes();
    if b.len() < 19
        || b[4] != b'-'
        || b[7] != b'-'
        || b[10] != b' '
        || b[13] != b':'
        || b[16] != b':'
    {
        return None;
    }
    let num = |r: std::ops::Range<usize>| local.get(r).and_then(|x| x.parse::<i64>().ok());
    let (y, mo, d, h, mi, sec) = (
        num(0..4)?,
        num(5..7)?,
        num(8..10)?,
        num(11..13)?,
        num(14..16)?,
        num(17..19)?,
    );
    let frac = &local[19..];
    let total = days_from_civil(y, mo, d) * 86_400 + h * 3600 + mi * 60 + sec - off;
    let days = total.div_euclid(86_400);
    let secs = total.rem_euclid(86_400);
    let (y, mo, d) = civil_from_days(days);
    if !(0..=9999).contains(&y) {
        return None;
    }
    Some(format!(
        "{y:04}-{mo:02}-{d:02} {:02}:{:02}:{:02}{frac}Z",
        secs / 3600,
        secs % 3600 / 60,
        secs % 60
    ))
}

/// Days since 1970-01-01 of a proleptic Gregorian date (Howard Hinnant's algorithm).
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + i64::from(m <= 2), m, d)
}

// ---- PostgreSQL arrays ------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub enum ArrItem {
    Null,
    Val(String),
    Arr(Vec<ArrItem>),
}

/// PostgreSQL has at most 6 dimensions; a server that sends more isn't one.
const ARRAY_DEPTH: usize = 32;

/// Parses PostgreSQL's array text (`{1,2,NULL}`, `{{"a b",c},{d,"e\"f"}}`). `None` for
/// anything else (including the `[1:2]={…}` form with explicit bounds, and arrays nested deeper
/// than [`ARRAY_DEPTH`]): compared as text.
pub fn pg_array(s: &str) -> Option<Vec<ArrItem>> {
    let b: Vec<char> = s.trim().chars().collect();
    let mut i = 0;
    let out = parse_arr(&b, &mut i, 0)?;
    (i == b.len()).then_some(out)
}

fn parse_arr(b: &[char], i: &mut usize, depth: usize) -> Option<Vec<ArrItem>> {
    if b.get(*i) != Some(&'{') || depth >= ARRAY_DEPTH {
        return None;
    }
    *i += 1;
    let mut items = Vec::new();
    if b.get(*i) == Some(&'}') {
        *i += 1;
        return Some(items);
    }
    loop {
        match b.get(*i)? {
            '{' => items.push(ArrItem::Arr(parse_arr(b, i, depth + 1)?)),
            '"' => {
                *i += 1;
                let mut v = String::new();
                loop {
                    match b.get(*i)? {
                        '\\' => {
                            v.push(*b.get(*i + 1)?);
                            *i += 2;
                        }
                        '"' => {
                            *i += 1;
                            break;
                        }
                        c => {
                            v.push(*c);
                            *i += 1;
                        }
                    }
                }
                items.push(ArrItem::Val(v));
            }
            _ => {
                let start = *i;
                while !matches!(b.get(*i)?, ',' | '}') {
                    *i += 1;
                }
                let v: String = b[start..*i].iter().collect();
                let v = v.trim();
                items.push(if v.eq_ignore_ascii_case("NULL") {
                    ArrItem::Null
                } else {
                    ArrItem::Val(v.to_owned())
                });
            }
        }
        match b.get(*i)? {
            ',' => *i += 1,
            '}' => {
                *i += 1;
                return Some(items);
            }
            _ => return None,
        }
    }
}

fn array_canon(elem: &Cat, items: &[ArrItem], opts: CompareOpts) -> String {
    let mut out = String::from("{");
    for (n, it) in items.iter().enumerate() {
        if n > 0 {
            out.push(',');
        }
        match it {
            ArrItem::Null => out.push_str("NULL"),
            ArrItem::Arr(inner) => out.push_str(&array_canon(elem, inner, opts)),
            ArrItem::Val(v) => {
                let c = match canon_text(elem, v, opts) {
                    Canon::Num(n) => n,
                    Canon::Float(f) => format!("f{f:x}"),
                    Canon::Bool(b) => b.to_string(),
                    Canon::Text(t) => t,
                    Canon::Bytes(b) => crate::value::hex_prefix(&b, b.len()),
                    Canon::Null => "NULL".into(),
                };
                out.push('"');
                for ch in c.chars() {
                    if ch == '"' || ch == '\\' {
                        out.push('\\');
                    }
                    out.push(ch);
                }
                out.push('"');
            }
        }
    }
    out.push('}');
    out
}

// ---- Row keys -------------------------------------------------------------------------------

/// How a key column is ordered: the database sorts by the expression [`order_expr`] gives,
/// and the merge compares the same way.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyMode {
    /// Numbers (integers, decimals, booleans): numeric order.
    Num,
    Float,
    /// Byte order of the normal form (dates and times in ISO form, UUIDs, PostgreSQL `char`
    /// without trailing blanks, text sorted in a binary collation).
    Text,
    Bytes,
    /// SQLite: NULL < numbers < text < blobs, text in BINARY collation.
    Sqlite,
}

pub fn key_mode(kind: DbKind, cat: &Cat) -> KeyMode {
    if kind == DbKind::Sqlite {
        return KeyMode::Sqlite;
    }
    match cat {
        Cat::Int | Cat::Decimal | Cat::Bool => KeyMode::Num,
        Cat::Float => KeyMode::Float,
        Cat::Binary => KeyMode::Bytes,
        _ => KeyMode::Text,
    }
}

/// The `ORDER BY` expression of a key column, so the database sorts the way [`key_cmp`]
/// compares: binary collations for text (PostgreSQL `COLLATE "C"`, MySQL the UTF-8 bytes),
/// other PostgreSQL types (enums, intervals…) by their text.
pub fn order_expr(kind: DbKind, cat: &Cat, quoted: &str) -> String {
    match kind {
        DbKind::Postgres => match cat {
            Cat::Text | Cat::Char => format!("{quoted} COLLATE \"C\""),
            Cat::Int
            | Cat::Decimal
            | Cat::Float
            | Cat::Bool
            | Cat::Uuid
            | Cat::Binary
            | Cat::Date
            | Cat::Time
            | Cat::DateTime
            | Cat::DateTimeTz => quoted.to_owned(),
            _ => format!("{quoted}::text COLLATE \"C\""),
        },
        DbKind::Mysql => match cat {
            Cat::Int
            | Cat::Decimal
            | Cat::Float
            | Cat::Bool
            | Cat::Binary
            | Cat::Date
            | Cat::DateTime
            | Cat::Time => quoted.to_owned(),
            _ => format!("CAST(CONVERT({quoted} USING utf8mb4) AS BINARY)"),
        },
        _ => format!("{quoted} COLLATE BINARY"),
    }
}

/// A key value in comparable form.
#[derive(Debug, Clone, PartialEq)]
pub enum KeyVal {
    Null,
    Num(String),
    Float(f64),
    Text(String),
    Bytes(Vec<u8>),
}

impl KeyVal {
    fn rank(&self) -> u8 {
        match self {
            KeyVal::Null => 0,
            KeyVal::Num(_) | KeyVal::Float(_) => 1,
            KeyVal::Text(_) => 2,
            KeyVal::Bytes(_) => 3,
        }
    }
}

pub fn key_val(mode: KeyMode, cat: &Cat, v: &RawValue) -> KeyVal {
    let plain = CompareOpts::default();
    match (mode, v) {
        (_, RawValue::Null) => KeyVal::Null,
        (_, RawValue::Bytes(b)) => KeyVal::Bytes(b.clone()),
        (_, RawValue::Int(i)) => KeyVal::Num(i.to_string()),
        (_, RawValue::Real(f)) => {
            if f.is_finite() {
                KeyVal::Num(decimal(&format!("{f:?}")).unwrap_or_default())
            } else {
                KeyVal::Float(*f)
            }
        }
        (KeyMode::Sqlite, RawValue::Text(s)) => KeyVal::Text(s.clone()),
        (KeyMode::Num, RawValue::Text(s)) => match decimal(s) {
            Some(d) => KeyVal::Num(d),
            None => match bool_of(s) {
                Some(b) => KeyVal::Num(if b { "1" } else { "0" }.into()),
                None => KeyVal::Text(s.clone()),
            },
        },
        (KeyMode::Float, RawValue::Text(s)) => {
            match crate::transfer::value::parse_float(s.trim()) {
                Some(f) => KeyVal::Float(if f == 0.0 { 0.0 } else { f }),
                None => KeyVal::Text(s.clone()),
            }
        }
        (KeyMode::Bytes, RawValue::Text(s)) => {
            match s.strip_prefix("\\x").and_then(crate::edit::decode_hex) {
                Some(b) => KeyVal::Bytes(b),
                None => KeyVal::Text(s.clone()),
            }
        }
        (KeyMode::Text, RawValue::Text(s)) => match cat {
            Cat::Text | Cat::Other | Cat::Json | Cat::Array(_) => KeyVal::Text(s.clone()),
            _ => match canon_text(cat, s, plain) {
                Canon::Text(t) => KeyVal::Text(t),
                _ => KeyVal::Text(s.clone()),
            },
        },
    }
}

pub fn key_cmp(a: &KeyVal, b: &KeyVal) -> Ordering {
    match (a, b) {
        (KeyVal::Num(x), KeyVal::Num(y)) => decimal_cmp(x, y),
        (KeyVal::Float(x), KeyVal::Float(y)) => x.total_cmp(y),
        (KeyVal::Num(x), KeyVal::Float(y)) => x.parse::<f64>().unwrap_or(0.0).total_cmp(y),
        (KeyVal::Float(x), KeyVal::Num(y)) => x.total_cmp(&y.parse::<f64>().unwrap_or(0.0)),
        (KeyVal::Text(x), KeyVal::Text(y)) => x.as_bytes().cmp(y.as_bytes()),
        (KeyVal::Bytes(x), KeyVal::Bytes(y)) => x.cmp(y),
        _ => a.rank().cmp(&b.rank()),
    }
}

/// Compares whole keys (several columns).
pub fn keys_cmp(a: &[KeyVal], b: &[KeyVal]) -> Ordering {
    for (x, y) in a.iter().zip(b) {
        match key_cmp(x, y) {
            Ordering::Equal => continue,
            o => return o,
        }
    }
    Ordering::Equal
}

// ---- Writing values back ----------------------------------------------------------------------

/// The value as an SQL literal of `kind`, exactly as read: numbers keep the server's text
/// (no float round trip), BLOBs are written whole, SQLite reals stay reals (`1.0`).
pub fn literal(kind: DbKind, cat: &Cat, v: &RawValue) -> String {
    use crate::transfer::sqlgen::string_literal;
    match v {
        RawValue::Null => "NULL".into(),
        RawValue::Int(i) => i.to_string(),
        RawValue::Real(f) => {
            if f.is_nan() {
                "NULL".into()
            } else if f.is_infinite() {
                if *f > 0.0 { "9e999" } else { "-9e999" }.into()
            } else {
                format!("{f:?}")
            }
        }
        RawValue::Bytes(b) => {
            let hex = crate::value::hex_prefix(b, b.len());
            match kind {
                DbKind::Postgres => format!("E'\\\\x{hex}'"),
                DbKind::Mysql if b.is_empty() => "''".into(),
                _ => format!("X'{hex}'"),
            }
        }
        RawValue::Text(s) => {
            if kind != DbKind::Sqlite && cat.numeric() && crate::transfer::value::is_number(s) {
                s.clone()
            } else if kind == DbKind::Mysql && matches!(cat, Cat::Bool) {
                match bool_of(s) {
                    Some(b) => if b { "1" } else { "0" }.into(),
                    None => string_literal(kind, s),
                }
            } else {
                string_literal(kind, s)
            }
        }
    }
}

/// Text of a value for people (error messages, key labels): numbers and text as is, BLOBs as
/// `0x…` (shortened).
pub fn display(v: &RawValue) -> String {
    match v {
        RawValue::Null => "NULL".into(),
        RawValue::Int(i) => i.to_string(),
        RawValue::Real(f) => crate::transfer::value::float_text(*f),
        RawValue::Text(s) => {
            if s.chars().count() > 80 {
                format!("{}…", s.chars().take(80).collect::<String>())
            } else {
                s.clone()
            }
        }
        RawValue::Bytes(b) => {
            let hex = crate::value::hex_prefix(b, 16);
            format!("0x{hex}{}", if b.len() > 16 { "…" } else { "" })
        }
    }
}

/// Longest text sent to the grid per cell (the whole value stays in the store).
const CELL_MAX_CHARS: usize = 2000;

/// A value for the grid.
pub fn cell(v: &RawValue) -> Cell {
    match v {
        RawValue::Null => Cell::Null,
        RawValue::Int(i) => Cell::Text(i.to_string()),
        RawValue::Real(f) => Cell::Text(crate::transfer::value::float_text(*f)),
        RawValue::Text(s) => {
            if s.len() > CELL_MAX_CHARS * 4 || s.chars().count() > CELL_MAX_CHARS {
                Cell::Text(format!(
                    "{}…",
                    s.chars().take(CELL_MAX_CHARS).collect::<String>()
                ))
            } else {
                Cell::Text(s.clone())
            }
        }
        RawValue::Bytes(b) => Cell::blob(b),
    }
}

// ---- Compact encoding of a row (the diff store) -------------------------------------------------

pub fn encode_row(row: &[RawValue], out: &mut Vec<u8>) {
    out.clear();
    for v in row {
        match v {
            RawValue::Null => out.push(0),
            RawValue::Text(s) => {
                out.push(1);
                out.extend_from_slice(&(s.len() as u32).to_le_bytes());
                out.extend_from_slice(s.as_bytes());
            }
            RawValue::Bytes(b) => {
                out.push(2);
                out.extend_from_slice(&(b.len() as u32).to_le_bytes());
                out.extend_from_slice(b);
            }
            RawValue::Int(i) => {
                out.push(3);
                out.extend_from_slice(&i.to_le_bytes());
            }
            RawValue::Real(f) => {
                out.push(4);
                out.extend_from_slice(&f.to_le_bytes());
            }
        }
    }
}

pub fn decode_row(mut b: &[u8]) -> Vec<RawValue> {
    let mut out = Vec::new();
    let take = |b: &mut &[u8], n: usize| -> Option<Vec<u8>> {
        let (h, t) = (b.get(..n)?.to_vec(), b.get(n..)?);
        *b = t;
        Some(h)
    };
    while let Some((&tag, rest)) = b.split_first() {
        b = rest;
        let v = match tag {
            0 => RawValue::Null,
            1 | 2 => {
                let Some(len) = take(&mut b, 4) else { break };
                let len = u32::from_le_bytes(len.try_into().unwrap_or([0; 4])) as usize;
                let Some(data) = take(&mut b, len) else { break };
                if tag == 1 {
                    RawValue::Text(String::from_utf8(data).unwrap_or_default())
                } else {
                    RawValue::Bytes(data)
                }
            }
            3 | 4 => {
                let Some(data) = take(&mut b, 8) else { break };
                let arr: [u8; 8] = data.try_into().unwrap_or([0; 8]);
                if tag == 3 {
                    RawValue::Int(i64::from_le_bytes(arr))
                } else {
                    RawValue::Real(f64::from_le_bytes(arr))
                }
            }
            _ => break,
        };
        out.push(v);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(s: &str) -> RawValue {
        RawValue::Text(s.into())
    }
    const O: CompareOpts = CompareOpts {
        trim_trailing: false,
    };
    fn eq(kind: DbKind, cat: Cat, a: RawValue, b: RawValue) -> bool {
        same(kind, &cat, &a, &b, O)
    }

    #[test]
    fn decimals_are_exact() {
        assert_eq!(decimal("1.50").unwrap(), "1.5");
        assert_eq!(decimal("+007.000").unwrap(), "7");
        assert_eq!(decimal("-0.00").unwrap(), "0");
        assert_eq!(decimal("1.5e3").unwrap(), "1500");
        assert_eq!(decimal("12E-2").unwrap(), "0.12");
        assert_eq!(decimal(".5").unwrap(), "0.5");
        assert_eq!(
            decimal("123456789012345678901234567890.123456789").unwrap(),
            "123456789012345678901234567890.123456789"
        );
        assert!(decimal("abc").is_none());
        assert!(decimal("NaN").is_none());
        assert_eq!(decimal_cmp("10", "9"), Ordering::Greater);
        assert_eq!(decimal_cmp("-10", "-9"), Ordering::Less);
        assert_eq!(decimal_cmp("1.05", "1.5"), Ordering::Less);
        assert_eq!(decimal_cmp("0", "-0.1"), Ordering::Greater);
        assert_eq!(
            decimal_cmp("99999999999999999999", "100000000000000000000"),
            Ordering::Less
        );
    }

    // Each pair below prints differently but holds the same value.
    #[test]
    fn looks_different_but_same() {
        use DbKind::*;
        // Integers and decimals: scale, leading zeros, exponent.
        assert!(eq(Postgres, Cat::Decimal, t("1.50"), t("1.5")));
        assert!(eq(Postgres, Cat::Decimal, t("0.000"), t("0")));
        assert!(eq(Mysql, Cat::Decimal, t("-0.00"), t("0.00")));
        assert!(eq(Postgres, Cat::Decimal, t("NaN"), t("NaN")));
        assert!(eq(Mysql, Cat::Int, t("007"), t("7")));
        assert!(eq(
            Postgres,
            Cat::Int,
            t("9223372036854775807"),
            t("9223372036854775807")
        ));
        // Floats: digits, exponent, -0.
        assert!(eq(Postgres, Cat::Float, t("0.1"), t("0.10000000000000001")));
        assert!(eq(
            Postgres,
            Cat::Float,
            t("1e+20"),
            t("100000000000000000000")
        ));
        assert!(eq(Postgres, Cat::Float, t("-0"), t("0")));
        assert!(eq(Postgres, Cat::Float, t("NaN"), t("NaN")));
        assert!(eq(Postgres, Cat::Float, t("Infinity"), t("Infinity")));
        // Booleans.
        assert!(eq(Postgres, Cat::Bool, t("t"), t("true")));
        // Time zones and fractions.
        assert!(eq(
            Postgres,
            Cat::DateTimeTz,
            t("2024-01-01 08:00:00+08"),
            t("2024-01-01 00:00:00+00")
        ));
        assert!(eq(
            Postgres,
            Cat::DateTimeTz,
            t("2024-01-01 05:30:00.25+05:30"),
            t("2024-01-01 00:00:00.250+00")
        ));
        assert!(eq(
            Postgres,
            Cat::DateTimeTz,
            t("2024-03-01 01:00:00+02"),
            t("2024-02-29 23:00:00+00")
        ));
        assert!(eq(
            Postgres,
            Cat::DateTimeTz,
            t("2023-12-31 20:00:00-04"),
            t("2024-01-01 00:00:00Z")
        ));
        assert!(eq(
            Mysql,
            Cat::DateTime,
            t("2024-01-01 10:00:00.000000"),
            t("2024-01-01 10:00:00")
        ));
        assert!(eq(
            Sqlite,
            Cat::DateTime,
            t("2024-01-01T10:00:00"),
            t("2024-01-01 10:00:00")
        ));
        assert!(eq(Postgres, Cat::Time, t("10:00:00.500"), t("10:00:00.5")));
        assert!(eq(
            Postgres,
            Cat::TimeTz,
            t("10:00:00+08"),
            t("10:00:00+08:00")
        ));
        // JSON: key order, spacing, escapes, number forms.
        assert!(eq(
            Postgres,
            Cat::Json,
            t(r#"{"b": 2, "a": [1, 2.0]}"#),
            t(r#"{"a":[1,2],"b":2}"#)
        ));
        assert!(eq(Mysql, Cat::Json, t(r#"{"s": "é"}"#), t(r#"{"s":"é"}"#)));
        assert!(eq(
            Postgres,
            Cat::Json,
            t(r#"{"n": 1e2}"#),
            t(r#"{"n": 100}"#)
        ));
        // Binary: hex text and bytes.
        assert!(eq(
            Postgres,
            Cat::Binary,
            t("\\xDEADBEEF"),
            RawValue::Bytes(vec![0xde, 0xad, 0xbe, 0xef])
        ));
        // UUIDs.
        assert!(eq(
            Postgres,
            Cat::Uuid,
            t("A0EEBC99-9C0B-4EF8-BB6D-6BB9BD380A11"),
            t("a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11")
        ));
        // char(n) padding.
        assert!(eq(Postgres, Cat::Char, t("ab   "), t("ab")));
        // PostgreSQL arrays: element forms and quoting.
        let num_arr = Cat::Array(Box::new(Cat::Decimal));
        assert!(eq(
            Postgres,
            num_arr.clone(),
            t("{1.0,2.50,NULL}"),
            t("{1,2.5,NULL}")
        ));
        assert!(eq(
            Postgres,
            Cat::Array(Box::new(Cat::Text)),
            t(r#"{"a",b}"#),
            t(r#"{a,"b"}"#)
        ));
        assert!(eq(
            Postgres,
            Cat::Array(Box::new(Cat::Int)),
            t("{{1,2},{3,4}}"),
            t("{{01,2},{3,4}}")
        ));
        // SQLite: integer 1 and real 1.0 are the same number.
        assert!(eq(
            Sqlite,
            Cat::Decimal,
            RawValue::Int(1),
            RawValue::Real(1.0)
        ));
        assert!(eq(
            Sqlite,
            Cat::Float,
            RawValue::Real(0.5),
            RawValue::Real(0.5)
        ));
        // Trailing blanks, only when asked.
        assert!(same(
            Mysql,
            &Cat::Text,
            &t("a  "),
            &t("a"),
            CompareOpts {
                trim_trailing: true
            }
        ));
        // Enums and other types: the same text.
        assert!(eq(Postgres, Cat::Other, t("happy"), t("happy")));
    }

    #[test]
    fn different_values_stay_different() {
        use DbKind::*;
        assert!(!eq(Postgres, Cat::Text, t(""), RawValue::Null));
        assert!(!eq(Mysql, Cat::Text, t("a "), t("a")));
        assert!(!eq(Mysql, Cat::Text, t("A"), t("a")));
        assert!(!eq(
            Postgres,
            Cat::Decimal,
            t("1.000000000000000000001"),
            t("1")
        ));
        assert!(!eq(
            Postgres,
            Cat::Int,
            t("9007199254740993"),
            t("9007199254740992")
        ));
        assert!(!eq(Postgres, Cat::Float, t("0.1"), t("0.2")));
        assert!(!eq(
            Postgres,
            Cat::DateTimeTz,
            t("2024-01-01 08:00:00+08"),
            t("2024-01-01 08:00:00+00")
        ));
        assert!(!eq(
            Postgres,
            Cat::Json,
            t(r#"{"a": 1}"#),
            t(r#"{"a": "1"}"#)
        ));
        assert!(!eq(Postgres, Cat::Json, t(r#"[1, 2]"#), t(r#"[2, 1]"#)));
        assert!(!eq(
            Postgres,
            Cat::Json,
            t(r#"{"n": 12345678901234567890}"#),
            t(r#"{"n": 12345678901234567891}"#)
        ));
        assert!(!eq(Postgres, Cat::Binary, t("\\x00"), t("\\x0000")));
        assert!(!eq(
            Postgres,
            Cat::Array(Box::new(Cat::Text)),
            t("{a,NULL}"),
            t(r#"{a,"NULL"}"#)
        ));
        // SQLite: text '1' is not the integer 1.
        assert!(!eq(Sqlite, Cat::Int, t("1"), RawValue::Int(1)));
        assert!(!eq(
            Sqlite,
            Cat::Binary,
            t("ab"),
            RawValue::Bytes(b"ab".to_vec())
        ));
        assert!(!eq(
            Postgres,
            Cat::Uuid,
            t("a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11"),
            t("a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a12")
        ));
    }

    #[test]
    fn utc_conversion() {
        assert_eq!(
            datetime_tz("2024-01-01 00:30:00+01").unwrap(),
            "2023-12-31 23:30:00Z"
        );
        assert_eq!(
            datetime_tz("1999-12-31T23:00:00.120-01:00").unwrap(),
            "2000-01-01 00:00:00.12Z"
        );
        assert!(datetime_tz("infinity").is_none());
        assert_eq!(civil_from_days(days_from_civil(2024, 2, 29)), (2024, 2, 29));
    }

    #[test]
    fn arrays_parse() {
        assert_eq!(pg_array("{}").unwrap(), vec![]);
        assert_eq!(
            pg_array(r#"{"a\"b",NULL,c}"#).unwrap(),
            vec![
                ArrItem::Val("a\"b".into()),
                ArrItem::Null,
                ArrItem::Val("c".into())
            ]
        );
        assert!(pg_array("[0:1]={1,2}").is_none());
        assert!(pg_array("{1,2").is_none());
        // Deeper than any PostgreSQL array (once a stack overflow): text.
        let deep = |n: usize| format!("{}1{}", "{".repeat(n), "}".repeat(n));
        assert!(pg_array(&deep(6)).is_some());
        assert!(pg_array(&deep(100_000)).is_none() && pg_array(&"{".repeat(100_000)).is_none());
    }

    #[test]
    fn key_order_matches_the_database() {
        let k = |m, c: &Cat, v: RawValue| key_val(m, c, &v);
        let int = |s: &str| k(KeyMode::Num, &Cat::Int, t(s));
        assert_eq!(key_cmp(&int("9"), &int("10")), Ordering::Less);
        assert_eq!(key_cmp(&int("-5"), &int("3")), Ordering::Less);
        let txt = |s: &str| k(KeyMode::Text, &Cat::Text, t(s));
        assert_eq!(key_cmp(&txt("B"), &txt("a")), Ordering::Less); // binary order
        assert_eq!(key_cmp(&txt("a"), &txt("é")), Ordering::Less);
        let ts = |s: &str| k(KeyMode::Text, &Cat::DateTime, t(s));
        assert_eq!(
            key_cmp(&ts("2024-01-01 10:00:00"), &ts("2024-01-01 10:00:00.5")),
            Ordering::Less
        );
        assert_eq!(
            key_cmp(&ts("2024-01-01 10:00:00.05"), &ts("2024-01-01 10:00:00.5")),
            Ordering::Less
        );
        let ch = |s: &str| k(KeyMode::Text, &Cat::Char, t(s));
        assert_eq!(key_cmp(&ch("ab  "), &ch("ab")), Ordering::Equal);
        // SQLite classes.
        let sq = |v| k(KeyMode::Sqlite, &Cat::Decimal, v);
        assert_eq!(
            key_cmp(&sq(RawValue::Int(5)), &sq(RawValue::Real(5.5))),
            Ordering::Less
        );
        assert_eq!(
            key_cmp(&sq(RawValue::Real(9.0)), &sq(t("1"))),
            Ordering::Less
        );
        assert_eq!(
            key_cmp(&sq(t("z")), &sq(RawValue::Bytes(vec![0]))),
            Ordering::Less
        );
        assert_eq!(
            key_cmp(&sq(RawValue::Int(1)), &sq(RawValue::Real(1.0))),
            Ordering::Equal
        );
        let fl = |s: &str| k(KeyMode::Float, &Cat::Float, t(s));
        assert_eq!(key_cmp(&fl("-0"), &fl("0")), Ordering::Equal);
        assert_eq!(key_cmp(&fl("Infinity"), &fl("NaN")), Ordering::Less);
    }

    #[test]
    fn literals_keep_the_value() {
        use DbKind::*;
        assert_eq!(
            literal(
                Postgres,
                &Cat::Decimal,
                &t("123456789012345678901234567890.5")
            ),
            "123456789012345678901234567890.5"
        );
        assert_eq!(literal(Postgres, &Cat::Float, &t("NaN")), "'NaN'");
        assert_eq!(literal(Mysql, &Cat::Text, &t("a'b\\c")), "'a''b\\\\c'");
        assert_eq!(literal(Postgres, &Cat::Text, &t("a'b\\c")), "E'a''b\\\\c'");
        assert_eq!(
            literal(Postgres, &Cat::Binary, &RawValue::Bytes(vec![1, 255])),
            "E'\\\\x01ff'"
        );
        assert_eq!(
            literal(Mysql, &Cat::Binary, &RawValue::Bytes(vec![1, 255])),
            "X'01ff'"
        );
        assert_eq!(literal(Sqlite, &Cat::Float, &RawValue::Real(1.0)), "1.0");
        assert_eq!(literal(Sqlite, &Cat::Int, &t("12")), "'12'");
        assert_eq!(literal(Mysql, &Cat::Bool, &t("true")), "1");
        assert_eq!(literal(Postgres, &Cat::Text, &RawValue::Null), "NULL");
    }

    #[test]
    fn rows_round_trip() {
        let row = vec![
            RawValue::Null,
            t("中文 emoji 😀"),
            RawValue::Bytes(vec![0, 1, 2]),
            RawValue::Int(-7),
            RawValue::Real(0.25),
            t(""),
        ];
        let mut buf = Vec::new();
        encode_row(&row, &mut buf);
        assert_eq!(decode_row(&buf), row);
    }

    #[test]
    fn categories() {
        let col = |t: &str, array: bool| Column {
            data_type: t.into(),
            array,
            ..Default::default()
        };
        assert_eq!(
            classify(DbKind::Postgres, &col("timestamp with time zone", false)),
            Cat::DateTimeTz
        );
        assert_eq!(
            classify(DbKind::Postgres, &col("int4", true)),
            Cat::Array(Box::new(Cat::Int))
        );
        assert_eq!(classify(DbKind::Postgres, &col("mood", false)), Cat::Other);
        assert_eq!(classify(DbKind::Mysql, &col("tinyint", false)), Cat::Int);
        assert_eq!(
            classify(DbKind::Mysql, &col("longblob", false)),
            Cat::Binary
        );
        assert_eq!(
            classify(DbKind::Sqlite, &col("VARCHAR(40)", false)),
            Cat::Text
        );
        assert_eq!(classify(DbKind::Sqlite, &col("", false)), Cat::Binary);
        assert_eq!(
            classify(DbKind::Sqlite, &col("NUMERIC", false)),
            Cat::Decimal
        );
        assert_eq!(merge_cats(&Cat::Int, &Cat::Decimal), Some(Cat::Decimal));
        assert_eq!(merge_cats(&Cat::Text, &Cat::Int), None);
    }
}
