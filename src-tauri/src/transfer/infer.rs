//! Column types for a new table, guessed from sample values, and the date formats an import
//! understands.

use serde::{Deserialize, Serialize};

use super::value::is_number;
use crate::drivers::DbKind;

/// What a column of an imported file holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", tag = "kind")]
pub enum Inferred {
    /// Nothing but empty values.
    Empty,
    Bool,
    /// Fits 32 bits.
    Int,
    BigInt,
    /// Exact decimal; `precision` digits, `scale` after the point.
    Decimal {
        precision: u32,
        scale: u32,
    },
    Float,
    Date,
    DateTime,
    Time,
    Json,
    Text {
        max_len: u32,
    },
}

/// Accumulates what the values of one column look like.
#[derive(Debug, Clone, Default)]
pub struct Infer {
    seen: u64,
    all_bool: bool,
    all_int: bool,
    big: bool,
    beyond_i64: bool,
    all_decimal: bool,
    all_float: bool,
    all_date: bool,
    all_datetime: bool,
    all_time: bool,
    all_json: bool,
    int_digits: u32,
    scale: u32,
    max_len: u32,
    started: bool,
}

impl Infer {
    pub fn new() -> Self {
        Self::default()
    }

    /// One non-NULL value as text. `json` = it came from a JSON object or array.
    pub fn add(&mut self, raw: &str, json: bool, date_format: DateFormat) {
        if !self.started {
            self.started = true;
            self.all_bool = true;
            self.all_int = true;
            self.all_decimal = true;
            self.all_float = true;
            self.all_date = true;
            self.all_datetime = true;
            self.all_time = true;
            self.all_json = true;
        }
        let s = raw.trim();
        self.seen += 1;
        self.max_len = self.max_len.max(raw.chars().count() as u32);
        if s.is_empty() {
            self.all_bool = false;
            self.all_int = false;
            self.all_decimal = false;
            self.all_float = false;
            self.all_date = false;
            self.all_datetime = false;
            self.all_time = false;
            self.all_json = false;
            return;
        }
        if !json {
            self.all_json = false;
        }
        if self.all_bool && parse_bool(s).is_none() {
            self.all_bool = false;
        }
        let int_like = is_plain_integer(s);
        if self.all_int && !int_like {
            self.all_int = false;
        }
        if int_like && s.parse::<i32>().is_err() {
            self.big = true;
            if s.parse::<i64>().is_err() {
                self.beyond_i64 = true;
            }
        }
        match decimal_shape(s) {
            Some((int_digits, scale)) => {
                self.int_digits = self.int_digits.max(int_digits);
                self.scale = self.scale.max(scale);
            }
            None => self.all_decimal = false,
        }
        if self.all_float && (!is_number(s) || leading_zero(s)) {
            self.all_float = false;
        }
        let parsed = parse_datetime(s, date_format);
        if self.all_date && !matches!(parsed, Some(Parsed::Date(_))) {
            self.all_date = false;
        }
        if self.all_datetime && !matches!(parsed, Some(Parsed::Date(_) | Parsed::DateTime(_))) {
            self.all_datetime = false;
        }
        if self.all_time && parse_time(s).is_none() {
            self.all_time = false;
        }
    }

    pub fn result(&self) -> Inferred {
        if self.seen == 0 {
            return Inferred::Empty;
        }
        if self.all_json {
            return Inferred::Json;
        }
        if self.all_int {
            if self.beyond_i64 {
                return Inferred::Decimal {
                    precision: self.int_digits.min(65),
                    scale: 0,
                };
            }
            return if self.big {
                Inferred::BigInt
            } else {
                Inferred::Int
            };
        }
        if self.all_bool {
            return Inferred::Bool;
        }
        if self.all_decimal {
            let precision = (self.int_digits + self.scale).max(1);
            if precision <= 38 {
                return Inferred::Decimal {
                    precision,
                    scale: self.scale,
                };
            }
        }
        if self.all_float {
            return Inferred::Float;
        }
        if self.all_date {
            return Inferred::Date;
        }
        if self.all_datetime {
            return Inferred::DateTime;
        }
        if self.all_time {
            return Inferred::Time;
        }
        Inferred::Text {
            max_len: self.max_len,
        }
    }
}

/// `007`, `-01.5`: codes rather than numbers.
fn leading_zero(s: &str) -> bool {
    let d = s.strip_prefix(['-', '+']).unwrap_or(s).as_bytes();
    d.len() > 1 && d[0] == b'0' && d[1].is_ascii_digit()
}

/// Integers without leading zeros (`007` is a code, not a number).
fn is_plain_integer(s: &str) -> bool {
    let d = s.strip_prefix(['-', '+']).unwrap_or(s);
    !d.is_empty() && d.bytes().all(|c| c.is_ascii_digit()) && (d == "0" || !d.starts_with('0'))
}

/// `(digits before the point, digits after)` of a plain decimal (no exponent, no leading zeros).
fn decimal_shape(s: &str) -> Option<(u32, u32)> {
    let d = s.strip_prefix(['-', '+']).unwrap_or(s);
    let (int, frac) = d.split_once('.').unwrap_or((d, ""));
    if int.is_empty() && frac.is_empty() {
        return None;
    }
    let digits = |x: &str| x.bytes().all(|c| c.is_ascii_digit());
    if !digits(int) || !digits(frac) || (int.len() > 1 && int.starts_with('0')) {
        return None;
    }
    let int_digits = int.trim_start_matches('0').len() as u32;
    Some((int_digits, frac.len() as u32))
}

pub fn parse_bool(s: &str) -> Option<bool> {
    match s.to_ascii_lowercase().as_str() {
        "true" | "t" | "yes" | "y" => Some(true),
        "false" | "f" | "no" | "n" => Some(false),
        _ => match s {
            "是" | "真" => Some(true),
            "否" | "假" => Some(false),
            _ => None,
        },
    }
}

/// The column type to create for `t`, seen in a sample of the file. When the sample did not
/// cover the whole file (`sampled_all` false) the type gets room for larger values: an
/// integer column becomes BIGINT, decimals get 8 more digits, short MySQL text is not
/// limited to the longest value seen.
pub fn type_name_for(dialect: DbKind, t: Inferred, sampled_all: bool) -> String {
    if sampled_all {
        return type_name(dialect, t);
    }
    let wide = match t {
        Inferred::Int => Inferred::BigInt,
        Inferred::Decimal { precision, scale } => {
            let max = if dialect == DbKind::Mysql { 65 } else { 38 };
            Inferred::Decimal {
                precision: (precision + 8).max(18).min(max).max(scale + 1),
                scale,
            }
        }
        Inferred::Text { max_len } if max_len > 64 => Inferred::Text {
            max_len: max_len.max(256),
        },
        other => other,
    };
    type_name(dialect, wide)
}

/// The column type to create for `t` when every value was seen.
pub fn type_name(dialect: DbKind, t: Inferred) -> String {
    match (dialect, t) {
        (DbKind::Sqlite, Inferred::Int | Inferred::BigInt | Inferred::Bool) => "INTEGER".into(),
        // NUMERIC affinity keeps 15 significant digits; wider decimals stay exact as text.
        (DbKind::Sqlite, Inferred::Decimal { precision, .. }) if precision > 15 => "TEXT".into(),
        (DbKind::Sqlite, Inferred::Decimal { precision, scale }) => {
            format!("DECIMAL({precision}, {scale})")
        }
        (DbKind::Sqlite, Inferred::Float) => "REAL".into(),
        (DbKind::Sqlite, Inferred::Date) => "DATE".into(),
        (DbKind::Sqlite, Inferred::DateTime) => "DATETIME".into(),
        (DbKind::Sqlite, Inferred::Time) => "TIME".into(),
        (DbKind::Sqlite, Inferred::Json) => "JSON".into(),
        (DbKind::Sqlite, _) => "TEXT".into(),

        (DbKind::Postgres, Inferred::Int) => "integer".into(),
        (DbKind::Postgres, Inferred::BigInt) => "bigint".into(),
        (DbKind::Postgres, Inferred::Bool) => "boolean".into(),
        (DbKind::Postgres, Inferred::Decimal { precision, scale }) => {
            format!("numeric({precision}, {scale})")
        }
        (DbKind::Postgres, Inferred::Float) => "double precision".into(),
        (DbKind::Postgres, Inferred::Date) => "date".into(),
        (DbKind::Postgres, Inferred::DateTime) => "timestamp".into(),
        (DbKind::Postgres, Inferred::Time) => "time".into(),
        (DbKind::Postgres, Inferred::Json) => "jsonb".into(),
        (DbKind::Postgres, _) => "text".into(),

        (_, Inferred::Int) => "INT".into(),
        (_, Inferred::BigInt) => "BIGINT".into(),
        (_, Inferred::Bool) => "TINYINT(1)".into(),
        (_, Inferred::Decimal { precision, scale }) => {
            format!("DECIMAL({}, {scale})", precision.min(65))
        }
        (_, Inferred::Float) => "DOUBLE".into(),
        (_, Inferred::Date) => "DATE".into(),
        (_, Inferred::DateTime) => "DATETIME(6)".into(),
        (_, Inferred::Time) => "TIME".into(),
        (_, Inferred::Json) => "JSON".into(),
        (_, Inferred::Text { max_len }) if max_len <= 255 => "VARCHAR(255)".into(),
        (_, Inferred::Text { max_len }) if max_len <= 16_000 => "TEXT".into(),
        (_, _) => "LONGTEXT".into(),
    }
}

// ---------------------------------------------------------------------------------------
// Dates
// ---------------------------------------------------------------------------------------

/// How dates in the file are written.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum DateFormat {
    /// Year first: `2024-01-31`, `2024/1/31`, `2024.01.31`, `2024年1月31日`, `20240131` is not.
    #[default]
    Auto,
    /// `31/01/2024`, `31.01.2024`, `31-01-2024`
    Dmy,
    /// `01/31/2024`
    Mdy,
    /// `20240131`
    Compact,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Parsed {
    /// `YYYY-MM-DD`
    Date(String),
    /// `YYYY-MM-DD HH:MM:SS[.f][offset]`
    DateTime(String),
}

/// Whether `s` reads as a date (auto format), for header sniffing.
pub fn looks_like_date(s: &str) -> bool {
    parse_datetime(s, DateFormat::Auto).is_some()
}

/// A date or date-time in `format`, normalized to ISO (`T` becomes a space; a time zone
/// suffix is kept).
pub fn parse_datetime(s: &str, format: DateFormat) -> Option<Parsed> {
    let s = s.trim();
    // Split the date from the time at the first space or `T` after the date part.
    let (date_part, time_part) = match s.find([' ', 'T']) {
        Some(i) if i >= 6 => (&s[..i], Some(s[i + 1..].trim())),
        _ => (s, None),
    };
    let (y, m, d) = parse_date_part(date_part, format)?;
    if !(1..=12).contains(&m) || d < 1 || d > days_in_month(y, m) {
        return None;
    }
    let date = format!("{y:04}-{m:02}-{d:02}");
    match time_part {
        None | Some("") => Some(Parsed::Date(date)),
        Some(t) => {
            let time = parse_time_with_zone(t)?;
            Some(Parsed::DateTime(format!("{date} {time}")))
        }
    }
}

fn parse_date_part(s: &str, format: DateFormat) -> Option<(i32, u32, u32)> {
    if format == DateFormat::Compact {
        if s.len() != 8 || !s.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        return Some((
            s[..4].parse().ok()?,
            s[4..6].parse().ok()?,
            s[6..].parse().ok()?,
        ));
    }
    // 2024年1月31日
    if let Some(rest) = s.strip_suffix('日') {
        let (y, rest) = rest.split_once('年')?;
        let (m, d) = rest.split_once('月')?;
        return Some((num::<i32>(y, 4)?, num::<u32>(m, 2)?, num::<u32>(d, 2)?));
    }
    let sep = s.chars().find(|c| matches!(c, '-' | '/' | '.'))?;
    let parts: Vec<&str> = s.split(sep).collect();
    if parts.len() != 3 {
        return None;
    }
    match format {
        DateFormat::Auto => {
            if parts[0].len() != 4 {
                return None;
            }
            Some((num(parts[0], 4)?, num(parts[1], 2)?, num(parts[2], 2)?))
        }
        DateFormat::Dmy => Some((num(parts[2], 4)?, num(parts[1], 2)?, num(parts[0], 2)?)),
        DateFormat::Mdy => Some((num(parts[2], 4)?, num(parts[0], 2)?, num(parts[1], 2)?)),
        DateFormat::Compact => None,
    }
}

fn num<T: std::str::FromStr>(s: &str, max_len: usize) -> Option<T> {
    let s = s.trim();
    if s.is_empty() || s.len() > max_len || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse().ok()
}

fn days_in_month(y: i32, m: u32) -> u32 {
    match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        _ => {
            if (y % 4 == 0 && y % 100 != 0) || y % 400 == 0 {
                29
            } else {
                28
            }
        }
    }
}

/// `HH:MM[:SS[.fff]]` → `HH:MM:SS[.fff]`.
pub fn parse_time(s: &str) -> Option<String> {
    let s = s.trim();
    let (hms, frac) = match s.split_once('.') {
        Some((a, f)) if !f.is_empty() && f.len() <= 9 && f.bytes().all(|b| b.is_ascii_digit()) => {
            (a, Some(f))
        }
        Some(_) => return None,
        None => (s, None),
    };
    let parts: Vec<&str> = hms.split(':').collect();
    if !(2..=3).contains(&parts.len()) {
        return None;
    }
    let h: u32 = num(parts[0], 2)?;
    let m: u32 = num(parts[1], 2)?;
    let sec: u32 = if parts.len() == 3 {
        num(parts[2], 2)?
    } else {
        0
    };
    if h > 23 || m > 59 || sec > 60 {
        return None;
    }
    Some(match frac {
        Some(f) => format!("{h:02}:{m:02}:{sec:02}.{f}"),
        None => format!("{h:02}:{m:02}:{sec:02}"),
    })
}

/// A time with an optional zone (`Z`, `+08`, `+08:00`, `-0530`), kept as written.
fn parse_time_with_zone(s: &str) -> Option<String> {
    if let Some(t) = s.strip_suffix('Z') {
        return Some(format!("{}+00", parse_time(t)?));
    }
    if let Some(i) = s.rfind(['+', '-']) {
        let zone = &s[i..];
        let digits: String = zone[1..].chars().filter(|c| *c != ':').collect();
        if (digits.len() == 2 || digits.len() == 4) && digits.bytes().all(|b| b.is_ascii_digit()) {
            return Some(format!("{}{zone}", parse_time(s[..i].trim())?));
        }
    }
    parse_time(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sampled_types_get_room() {
        let d = Inferred::Decimal {
            precision: 6,
            scale: 2,
        };
        assert_eq!(type_name_for(DbKind::Postgres, d, true), "numeric(6, 2)");
        assert_eq!(type_name_for(DbKind::Postgres, d, false), "numeric(18, 2)");
        assert_eq!(
            type_name_for(
                DbKind::Mysql,
                Inferred::Decimal {
                    precision: 60,
                    scale: 10
                },
                false
            ),
            "DECIMAL(65, 10)"
        );
        assert_eq!(type_name_for(DbKind::Mysql, Inferred::Int, false), "BIGINT");
        assert_eq!(type_name_for(DbKind::Mysql, Inferred::Int, true), "INT");
        assert_eq!(
            type_name_for(DbKind::Mysql, Inferred::Text { max_len: 30 }, false),
            "VARCHAR(255)"
        );
        assert_eq!(
            type_name_for(DbKind::Mysql, Inferred::Text { max_len: 200 }, false),
            "TEXT"
        );
        assert_eq!(
            type_name_for(
                DbKind::Sqlite,
                Inferred::Decimal {
                    precision: 10,
                    scale: 2
                },
                false
            ),
            "TEXT"
        );
    }

    fn infer(values: &[&str]) -> Inferred {
        let mut i = Infer::new();
        for v in values {
            i.add(v, false, DateFormat::Auto);
        }
        i.result()
    }

    #[test]
    fn column_types() {
        assert_eq!(infer(&[]), Inferred::Empty);
        assert_eq!(infer(&["1", "-20", "300"]), Inferred::Int);
        assert_eq!(infer(&["1", "9223372036854775807"]), Inferred::BigInt);
        assert_eq!(
            infer(&["1", "123456789012345678901234"]),
            Inferred::Decimal {
                precision: 24,
                scale: 0
            }
        );
        assert_eq!(
            infer(&["1.5", "-20.25", "3"]),
            Inferred::Decimal {
                precision: 4,
                scale: 2
            }
        );
        assert_eq!(infer(&["1e10", "2.5"]), Inferred::Float);
        assert_eq!(infer(&["true", "FALSE", "yes"]), Inferred::Bool);
        // 0 / 1 alone is a number, not a boolean.
        assert_eq!(infer(&["0", "1"]), Inferred::Int);
        assert_eq!(infer(&["2024-01-31", "2024/2/29"]), Inferred::Date);
        assert_eq!(
            infer(&["2024-01-31 08:00:00", "2024-02-01"]),
            Inferred::DateTime
        );
        assert_eq!(infer(&["08:30", "23:59:59"]), Inferred::Time);
        assert_eq!(infer(&["007", "123"]), Inferred::Text { max_len: 3 });
        assert_eq!(infer(&["张三", "李四四"]), Inferred::Text { max_len: 3 });
        assert_eq!(infer(&["2024-02-30"]), Inferred::Text { max_len: 10 });
        let mut j = Infer::new();
        j.add("{\"a\":1}", true, DateFormat::Auto);
        assert_eq!(j.result(), Inferred::Json);
    }

    #[test]
    fn type_names_per_dialect() {
        let dec = Inferred::Decimal {
            precision: 12,
            scale: 2,
        };
        assert_eq!(type_name(DbKind::Postgres, dec), "numeric(12, 2)");
        assert_eq!(type_name(DbKind::Mysql, dec), "DECIMAL(12, 2)");
        assert_eq!(type_name(DbKind::Sqlite, Inferred::BigInt), "INTEGER");
        assert_eq!(
            type_name(DbKind::Mysql, Inferred::Text { max_len: 300 }),
            "TEXT"
        );
        assert_eq!(
            type_name(DbKind::Mysql, Inferred::Text { max_len: 20 }),
            "VARCHAR(255)"
        );
        assert_eq!(type_name(DbKind::Postgres, Inferred::Json), "jsonb");
        assert_eq!(type_name(DbKind::Mysql, Inferred::Bool), "TINYINT(1)");
    }

    #[test]
    fn date_formats() {
        let p = |s, f| parse_datetime(s, f);
        assert_eq!(
            p("2024-1-5", DateFormat::Auto),
            Some(Parsed::Date("2024-01-05".into()))
        );
        assert_eq!(
            p("2024年1月5日", DateFormat::Auto),
            Some(Parsed::Date("2024-01-05".into()))
        );
        assert_eq!(
            p("05/01/2024", DateFormat::Dmy),
            Some(Parsed::Date("2024-01-05".into()))
        );
        assert_eq!(
            p("01/05/2024", DateFormat::Mdy),
            Some(Parsed::Date("2024-01-05".into()))
        );
        assert_eq!(
            p("20240105", DateFormat::Compact),
            Some(Parsed::Date("2024-01-05".into()))
        );
        assert_eq!(p("05/01/2024", DateFormat::Auto), None);
        assert_eq!(
            p("2024-01-05T08:09:10.123Z", DateFormat::Auto),
            Some(Parsed::DateTime("2024-01-05 08:09:10.123+00".into()))
        );
        assert_eq!(
            p("2024-01-05 08:09+08:00", DateFormat::Auto),
            Some(Parsed::DateTime("2024-01-05 08:09:00+08:00".into()))
        );
        assert_eq!(p("2023-02-29", DateFormat::Auto), None);
        assert_eq!(
            p("2024-02-29", DateFormat::Auto),
            Some(Parsed::Date("2024-02-29".into()))
        );
    }
}
