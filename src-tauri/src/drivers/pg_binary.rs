//! PostgreSQL binary values → the text the simple query protocol would have shown.
//!
//! Display queries use the simple protocol (every value arrives as text). Statements run with
//! placeholder values need the extended protocol, where tokio-postgres always asks for binary
//! results; this turns them back into the familiar text: numbers, `numeric` with its scale,
//! dates and times, intervals, `uuid`, `inet`, `json(b)`, arrays (`{…}`), `t` / `f`.
//! Timestamps with time zone are shown in UTC (`+00`). Types not known here (enums, domains of
//! text, extension types) are shown as text when the bytes are UTF-8, else as binary.

use tokio_postgres::types::{FromSql, Kind, Type};

use crate::value::Cell;

/// A cell read from a binary result: [`decode`] of any type.
pub struct PgCell(pub Cell);

impl<'a> FromSql<'a> for PgCell {
    fn from_sql(
        ty: &Type,
        raw: &'a [u8],
    ) -> Result<Self, Box<dyn std::error::Error + Sync + Send>> {
        Ok(PgCell(decode(ty, raw)))
    }

    fn from_sql_null(_ty: &Type) -> Result<Self, Box<dyn std::error::Error + Sync + Send>> {
        Ok(PgCell(Cell::Null))
    }

    fn accepts(_ty: &Type) -> bool {
        true
    }
}

pub fn decode(ty: &Type, raw: &[u8]) -> Cell {
    if *ty == Type::BYTEA {
        return Cell::blob(raw);
    }
    match text(ty, raw) {
        Some(s) => Cell::Text(s),
        None => match std::str::from_utf8(raw) {
            Ok(s) => Cell::Text(s.to_owned()),
            Err(_) => Cell::blob(raw),
        },
    }
}

fn be_i16(b: &[u8], at: usize) -> Option<i16> {
    Some(i16::from_be_bytes(b.get(at..at + 2)?.try_into().ok()?))
}
fn be_u16(b: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_be_bytes(b.get(at..at + 2)?.try_into().ok()?))
}
fn be_i32(b: &[u8], at: usize) -> Option<i32> {
    Some(i32::from_be_bytes(b.get(at..at + 4)?.try_into().ok()?))
}
fn be_u32(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(b.get(at..at + 4)?.try_into().ok()?))
}
fn be_i64(b: &[u8], at: usize) -> Option<i64> {
    Some(i64::from_be_bytes(b.get(at..at + 8)?.try_into().ok()?))
}

/// Text of a non-NULL value; `None` when the type is unknown here (or the bytes are odd).
/// Whether [`decode`] reads values of `ty` (bytea included) rather than guessing from raw
/// bytes: `record`, `tsquery`, `tsvector`, geometric and extension types are not.
pub fn decodable(ty: &Type) -> bool {
    match *ty {
        Type::BOOL | Type::INT2 | Type::INT4 | Type::INT8 | Type::OID | Type::XID | Type::CID
        | Type::REGPROC | Type::REGCLASS | Type::REGTYPE | Type::FLOAT4 | Type::FLOAT8
        | Type::NUMERIC | Type::MONEY | Type::TEXT | Type::VARCHAR | Type::BPCHAR | Type::NAME
        | Type::XML | Type::JSON | Type::UNKNOWN | Type::CHAR | Type::JSONB | Type::UUID
        | Type::DATE | Type::TIME | Type::TIMETZ | Type::TIMESTAMP | Type::TIMESTAMPTZ
        | Type::INTERVAL | Type::INET | Type::CIDR | Type::BIT | Type::VARBIT | Type::BYTEA => true,
        _ => match ty.kind() {
            Kind::Array(elem) => decodable(elem),
            Kind::Enum(_) => true,
            Kind::Domain(base) => decodable(base),
            _ => false,
        },
    }
}

pub fn text(ty: &Type, b: &[u8]) -> Option<String> {
    let t = ty.clone();
    Some(match t {
        Type::BOOL => (if *b.first()? != 0 { "t" } else { "f" }).to_owned(),
        Type::INT2 => be_i16(b, 0)?.to_string(),
        Type::INT4 => be_i32(b, 0)?.to_string(),
        Type::INT8 => be_i64(b, 0)?.to_string(),
        Type::OID | Type::XID | Type::CID | Type::REGPROC | Type::REGCLASS | Type::REGTYPE => {
            be_u32(b, 0)?.to_string()
        }
        Type::FLOAT4 => float(f64::from(f32::from_bits(be_u32(b, 0)?))),
        Type::FLOAT8 => float(f64::from_bits(be_i64(b, 0)? as u64)),
        Type::NUMERIC => numeric(b)?,
        Type::MONEY => {
            let cents = be_i64(b, 0)?;
            let sign = if cents < 0 { "-" } else { "" };
            let c = cents.unsigned_abs();
            format!("{sign}{}.{:02}", c / 100, c % 100)
        }
        Type::TEXT
        | Type::VARCHAR
        | Type::BPCHAR
        | Type::NAME
        | Type::XML
        | Type::JSON
        | Type::UNKNOWN
        | Type::CHAR => String::from_utf8(b.to_vec()).ok()?,
        Type::JSONB => {
            // Version byte 1, then the JSON text.
            String::from_utf8(b.get(1..)?.to_vec()).ok()?
        }
        Type::UUID => {
            let h = crate::value::hex_prefix(b.get(..16)?, 16);
            format!(
                "{}-{}-{}-{}-{}",
                &h[..8],
                &h[8..12],
                &h[12..16],
                &h[16..20],
                &h[20..]
            )
        }
        Type::DATE => date(be_i32(b, 0)?),
        Type::TIME => time_of_day(be_i64(b, 0)?),
        Type::TIMETZ => {
            let us = be_i64(b, 0)?;
            // Seconds west of UTC.
            let zone = -be_i32(b, 8)?;
            format!("{}{}", time_of_day(us), offset(zone))
        }
        Type::TIMESTAMP => timestamp(be_i64(b, 0)?, None),
        Type::TIMESTAMPTZ => timestamp(be_i64(b, 0)?, Some(0)),
        Type::INTERVAL => interval(be_i64(b, 0)?, be_i32(b, 8)?, be_i32(b, 12)?),
        Type::INET | Type::CIDR => inet(b, t == Type::CIDR)?,
        Type::BIT | Type::VARBIT => {
            let n = be_i32(b, 0)?.max(0) as usize;
            let mut s = String::with_capacity(n);
            for k in 0..n {
                let byte = *b.get(4 + k / 8)?;
                s.push(if byte & (0x80 >> (k % 8)) != 0 {
                    '1'
                } else {
                    '0'
                });
            }
            s
        }
        _ => match ty.kind() {
            Kind::Array(elem) => array(elem, b)?,
            Kind::Enum(_) => String::from_utf8(b.to_vec()).ok()?,
            Kind::Domain(base) => return text(base, b),
            _ => return None,
        },
    })
}

fn float(v: f64) -> String {
    if v.is_nan() {
        "NaN".into()
    } else if v.is_infinite() {
        if v > 0.0 { "Infinity" } else { "-Infinity" }.into()
    } else if v != 0.0 && (v.abs() >= 1e15 || v.abs() < 1e-4) {
        let s = format!("{v:e}");
        // PostgreSQL writes `1e+20`.
        match s.split_once('e') {
            Some((m, e)) if !e.starts_with('-') => format!("{m}e+{e}"),
            _ => s,
        }
    } else {
        v.to_string()
    }
}

/// `numeric`: base-10000 digits, weight of the first, sign, display scale.
fn numeric(b: &[u8]) -> Option<String> {
    let ndigits = be_i16(b, 0)?.max(0) as usize;
    let weight = i32::from(be_i16(b, 2)?);
    let sign = be_u16(b, 4)?;
    let dscale = be_u16(b, 6)? as usize;
    match sign {
        0xC000 => return Some("NaN".into()),
        0xD000 => return Some("Infinity".into()),
        0xF000 => return Some("-Infinity".into()),
        _ => {}
    }
    let digits: Vec<i16> = (0..ndigits)
        .map(|k| be_i16(b, 8 + k * 2))
        .collect::<Option<_>>()?;
    let mut int = String::new();
    // Integer part: groups with weight >= 0.
    if weight < 0 {
        int.push('0');
    } else {
        for w in 0..=weight {
            let d = digits.get(w as usize).copied().unwrap_or(0);
            if w == 0 {
                int.push_str(&d.to_string());
            } else {
                int.push_str(&format!("{d:04}"));
            }
        }
    }
    let mut frac = String::new();
    if dscale > 0 {
        let mut k = weight + 1;
        while frac.len() < dscale {
            let d = if k < 0 {
                0
            } else {
                digits.get(k as usize).copied().unwrap_or(0)
            };
            frac.push_str(&format!("{d:04}"));
            k += 1;
        }
        frac.truncate(dscale);
    }
    let neg = sign == 0x4000 && (int.chars().any(|c| c != '0') || frac.chars().any(|c| c != '0'));
    let mut out = String::new();
    if neg {
        out.push('-');
    }
    out.push_str(&int);
    if !frac.is_empty() {
        out.push('.');
        out.push_str(&frac);
    }
    Some(out)
}

/// Days from 1970-01-01 → (year, month, day) (proleptic Gregorian).
fn civil(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// Days between 1970-01-01 and 2000-01-01, PostgreSQL's epoch.
const PG_EPOCH_DAYS: i64 = 10_957;

fn ymd(days_since_2000: i64) -> String {
    let (y, m, d) = civil(days_since_2000 + PG_EPOCH_DAYS);
    if y <= 0 {
        format!("{:04}-{m:02}-{d:02} BC", 1 - y)
    } else {
        format!("{y:04}-{m:02}-{d:02}")
    }
}

fn date(days: i32) -> String {
    match days {
        i32::MAX => "infinity".into(),
        i32::MIN => "-infinity".into(),
        d => ymd(i64::from(d)),
    }
}

fn time_of_day(us: i64) -> String {
    let secs = us.div_euclid(1_000_000);
    let frac = us.rem_euclid(1_000_000);
    let (h, m, s) = (secs / 3600, (secs / 60) % 60, secs % 60);
    if frac == 0 {
        format!("{h:02}:{m:02}:{s:02}")
    } else {
        let f = format!("{frac:06}");
        format!("{h:02}:{m:02}:{s:02}.{}", f.trim_end_matches('0'))
    }
}

/// `+08`, `-03:30`.
fn offset(secs_east: i32) -> String {
    let sign = if secs_east < 0 { '-' } else { '+' };
    let a = secs_east.unsigned_abs();
    let (h, m) = (a / 3600, (a / 60) % 60);
    if m == 0 {
        format!("{sign}{h:02}")
    } else {
        format!("{sign}{h:02}:{m:02}")
    }
}

fn timestamp(us: i64, zone: Option<i32>) -> String {
    match us {
        i64::MAX => return "infinity".into(),
        i64::MIN => return "-infinity".into(),
        _ => {}
    }
    let days = us.div_euclid(86_400_000_000);
    let rest = us.rem_euclid(86_400_000_000);
    let day = ymd(days);
    let (date_part, bc) = match day.strip_suffix(" BC") {
        Some(d) => (d.to_owned(), " BC"),
        None => (day, ""),
    };
    format!(
        "{date_part} {}{}{bc}",
        time_of_day(rest),
        zone.map(offset).unwrap_or_default()
    )
}

/// PostgreSQL's default `postgres` interval style: `1 year 2 mons 3 days 04:05:06`.
fn interval(us: i64, days: i32, months: i32) -> String {
    let mut parts: Vec<String> = Vec::new();
    let (years, mons) = (months / 12, months % 12);
    let unit = |n: i32, one: &str, many: &str| {
        format!("{n} {}", if n == 1 || n == -1 { one } else { many })
    };
    if years != 0 {
        parts.push(unit(years, "year", "years"));
    }
    if mons != 0 {
        parts.push(unit(mons, "mon", "mons"));
    }
    if days != 0 {
        parts.push(unit(days, "day", "days"));
    }
    if us != 0 || parts.is_empty() {
        let sign = if us < 0 { "-" } else { "" };
        parts.push(format!("{sign}{}", time_of_day(us.abs())));
    }
    parts.join(" ")
}

fn inet(b: &[u8], cidr: bool) -> Option<String> {
    let family = *b.first()?;
    let bits = *b.get(1)?;
    let nb = *b.get(3)? as usize;
    let addr = b.get(4..4 + nb)?;
    let (text, full) = if family == 2 || nb == 4 {
        (
            format!("{}.{}.{}.{}", addr[0], addr[1], addr[2], addr[3]),
            32,
        )
    } else {
        let a: [u8; 16] = addr.try_into().ok()?;
        (std::net::Ipv6Addr::from(a).to_string(), 128)
    };
    Some(if cidr || bits != full {
        format!("{text}/{bits}")
    } else {
        text
    })
}

/// `{1,2,NULL}`, `{{a,b},{c,d}}`, `{"x y","a\"b"}`.
fn array(elem: &Type, b: &[u8]) -> Option<String> {
    let ndim = be_i32(b, 0)?.max(0) as usize;
    let elem_oid = be_u32(b, 8)?;
    let ety = Type::from_oid(elem_oid).unwrap_or_else(|| elem.clone());
    if ndim == 0 {
        return Some("{}".into());
    }
    let mut dims = Vec::with_capacity(ndim);
    for k in 0..ndim {
        dims.push(be_i32(b, 12 + k * 8)?.max(0) as usize);
    }
    let mut at = 12 + ndim * 8;
    let total: usize = dims.iter().product();
    let mut items = Vec::with_capacity(total);
    for _ in 0..total {
        let len = be_i32(b, at)?;
        at += 4;
        if len < 0 {
            items.push("NULL".to_owned());
            continue;
        }
        let raw = b.get(at..at + len as usize)?;
        at += len as usize;
        let s = match decode(&ety, raw) {
            Cell::Text(s) => s,
            Cell::Blob { .. } => format!("\\\\x{}", crate::value::hex_prefix(raw, raw.len())),
            Cell::Null => "NULL".into(),
        };
        items.push(quote_element(&s));
    }
    // Nest by dimensions, innermost first.
    let mut level: Vec<String> = items;
    for &d in dims.iter().rev() {
        let d = d.max(1);
        level = level
            .chunks(d)
            .map(|c| format!("{{{}}}", c.join(",")))
            .collect();
    }
    level.into_iter().next()
}

fn quote_element(s: &str) -> String {
    let needs = s.is_empty()
        || s.eq_ignore_ascii_case("NULL")
        || s.chars()
            .any(|c| matches!(c, '{' | '}' | ',' | '"' | '\\' | ' ' | '\t' | '\n'));
    if !needs {
        return s.to_owned();
    }
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        if c == '"' || c == '\\' {
            out.push('\\');
        }
        out.push(c);
    }
    out.push('"');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn num(ndigits: &[i16], weight: i16, sign: u16, dscale: u16) -> Vec<u8> {
        let mut b = Vec::new();
        b.extend_from_slice(&(ndigits.len() as i16).to_be_bytes());
        b.extend_from_slice(&weight.to_be_bytes());
        b.extend_from_slice(&sign.to_be_bytes());
        b.extend_from_slice(&dscale.to_be_bytes());
        for d in ndigits {
            b.extend_from_slice(&d.to_be_bytes());
        }
        b
    }

    #[test]
    fn numerics_keep_their_scale() {
        assert_eq!(numeric(&num(&[1234, 5678], 0, 0, 4)).unwrap(), "1234.5678");
        assert_eq!(
            numeric(&num(&[12, 3, 4000], 1, 0x4000, 2)).unwrap(),
            "-120003.40"
        );
        assert_eq!(
            numeric(&num(&[12, 3400], 1, 0x4000, 2)).unwrap(),
            "-123400.00"
        );
        assert_eq!(numeric(&num(&[], 0, 0, 2)).unwrap(), "0.00");
        assert_eq!(numeric(&num(&[5000], -1, 0, 1)).unwrap(), "0.5");
        assert_eq!(numeric(&num(&[1], 2, 0, 0)).unwrap(), "100000000");
        assert_eq!(
            numeric(&num(&[922, 3372, 368, 5477, 5807], 4, 0, 0)).unwrap(),
            "9223372036854775807"
        );
        assert_eq!(numeric(&num(&[], 0, 0xC000, 0)).unwrap(), "NaN");
    }

    #[test]
    fn dates_and_times() {
        assert_eq!(date(0), "2000-01-01");
        assert_eq!(date(9_476), "2025-12-11");
        assert_eq!(date(-1), "1999-12-31");
        assert_eq!(timestamp(0, None), "2000-01-01 00:00:00");
        assert_eq!(
            timestamp(86_400_000_000 + 3_723_500_000, Some(0)),
            "2000-01-02 01:02:03.5+00"
        );
        assert_eq!(time_of_day(45_296_000_001), "12:34:56.000001");
        assert_eq!(
            interval(3_723_000_000, 3, 14),
            "1 year 2 mons 3 days 01:02:03"
        );
        assert_eq!(interval(0, 0, 0), "00:00:00");
        assert_eq!(offset(8 * 3600), "+08");
        assert_eq!(offset(-(3 * 3600 + 1800)), "-03:30");
    }

    #[test]
    fn scalars() {
        assert_eq!(text(&Type::BOOL, &[1]).unwrap(), "t");
        assert_eq!(
            text(&Type::INT8, &i64::MAX.to_be_bytes()).unwrap(),
            "9223372036854775807"
        );
        assert_eq!(text(&Type::FLOAT8, &1.5f64.to_be_bytes()).unwrap(), "1.5");
        assert_eq!(
            text(&Type::FLOAT8, &f64::INFINITY.to_be_bytes()).unwrap(),
            "Infinity"
        );
        assert_eq!(text(&Type::JSONB, b"\x01{\"a\": 1}").unwrap(), "{\"a\": 1}");
        let u = [
            0x12u8, 0x34, 0x56, 0x78, 0x9a, 0xbc, 0xde, 0xf0, 0, 1, 2, 3, 4, 5, 6, 7,
        ];
        assert_eq!(
            text(&Type::UUID, &u).unwrap(),
            "12345678-9abc-def0-0001-020304050607"
        );
        assert_eq!(
            text(&Type::INET, &[2, 32, 0, 4, 10, 0, 0, 1]).unwrap(),
            "10.0.0.1"
        );
        assert_eq!(
            text(&Type::CIDR, &[2, 24, 1, 4, 10, 0, 0, 0]).unwrap(),
            "10.0.0.0/24"
        );
        assert!(matches!(
            decode(&Type::BYTEA, &[0xde, 0xad]),
            Cell::Blob { .. }
        ));
    }

    #[test]
    fn arrays() {
        // int4[] {1,NULL,3}
        let mut b = Vec::new();
        b.extend_from_slice(&1i32.to_be_bytes());
        b.extend_from_slice(&1i32.to_be_bytes());
        b.extend_from_slice(&23u32.to_be_bytes());
        b.extend_from_slice(&3i32.to_be_bytes());
        b.extend_from_slice(&1i32.to_be_bytes());
        for v in [Some(1i32), None, Some(3)] {
            match v {
                Some(v) => {
                    b.extend_from_slice(&4i32.to_be_bytes());
                    b.extend_from_slice(&v.to_be_bytes());
                }
                None => b.extend_from_slice(&(-1i32).to_be_bytes()),
            }
        }
        assert_eq!(text(&Type::INT4_ARRAY, &b).unwrap(), "{1,NULL,3}");
        assert_eq!(quote_element("a b"), "\"a b\"");
        assert_eq!(quote_element("x\"y"), "\"x\\\"y\"");
    }
}
