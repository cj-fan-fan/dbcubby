//! Cron expressions (five fields: minute hour day-of-month month day-of-week) and the
//! "every day / week / month at …" schedules, which compile to the same thing.
//!
//! Fields take `*`, numbers, ranges `a-b`, steps `*/n` and `a-b/n`, lists `a,b,c`, month and
//! weekday names (`JAN`, `MON`), `?` (= `*`) and `L` (last day of the month) in the
//! day-of-month field; day-of-week 0 and 7 are both Sunday. Like Vixie cron, when both day
//! fields are restricted a day matches either of them. Macros: `@hourly`, `@daily`,
//! `@midnight`, `@weekly`, `@monthly`, `@yearly`, `@annually`.

use super::time::{civil_from_days, days_in_month, weekday};
use crate::i18n::{msg, Msg};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CronSpec {
    /// Bit n = minute n.
    pub minutes: u64,
    pub hours: u32,
    /// Bit n = day n (1–31).
    pub days: u32,
    pub last_day: bool,
    /// Bit n = month n (1–12).
    pub months: u16,
    /// Bit n = weekday n (0 = Sunday).
    pub weekdays: u8,
    /// Whether the day-of-month / day-of-week field was `*` (or `?`).
    pub days_any: bool,
    pub weekdays_any: bool,
}

const MONTHS: [&str; 12] = [
    "JAN", "FEB", "MAR", "APR", "MAY", "JUN", "JUL", "AUG", "SEP", "OCT", "NOV", "DEC",
];
const WEEKDAYS: [&str; 7] = ["SUN", "MON", "TUE", "WED", "THU", "FRI", "SAT"];

struct Field {
    name: &'static Msg,
    min: u32,
    max: u32,
    names: &'static [&'static str],
    /// The first name means this number (months start at 1).
    names_from: u32,
}

const FIELDS: [Field; 5] = [
    Field {
        name: &msg::SCHEDULE_FIELD_MINUTE,
        min: 0,
        max: 59,
        names: &[],
        names_from: 0,
    },
    Field {
        name: &msg::SCHEDULE_FIELD_HOUR,
        min: 0,
        max: 23,
        names: &[],
        names_from: 0,
    },
    Field {
        name: &msg::SCHEDULE_FIELD_DAY,
        min: 1,
        max: 31,
        names: &[],
        names_from: 0,
    },
    Field {
        name: &msg::SCHEDULE_FIELD_MONTH,
        min: 1,
        max: 12,
        names: &MONTHS,
        names_from: 1,
    },
    Field {
        name: &msg::SCHEDULE_FIELD_WEEKDAY,
        min: 0,
        max: 7,
        names: &WEEKDAYS,
        names_from: 0,
    },
];

/// Parses a cron expression. Errors are for people ("第 2 段（小时）：25 超出 0–23").
pub fn parse(expr: &str) -> Result<CronSpec, String> {
    let expr = expr.trim();
    let expanded = match expr.to_ascii_lowercase().as_str() {
        "@hourly" => "0 * * * *",
        "@daily" | "@midnight" => "0 0 * * *",
        "@weekly" => "0 0 * * 0",
        "@monthly" => "0 0 1 * *",
        "@yearly" | "@annually" => "0 0 1 1 *",
        s if s.starts_with('@') => return Err(tr!(SCHEDULE_UNKNOWN_EXPRESSION_EXPR, expr)),
        _ => expr,
    };
    let parts: Vec<&str> = expanded.split_whitespace().collect();
    if parts.len() != 5 {
        return Err(tr!(
            SCHEDULE_NEEDS_5_FIELDS_MINUTE_HOUR,
            parts_count = parts.len()
        ));
    }
    let mut bits = [0u64; 5];
    let mut any = [false; 5];
    let mut last_day = false;
    for (i, (part, f)) in parts.iter().zip(FIELDS.iter()).enumerate() {
        let err = |msg: String| {
            tr!(
                SCHEDULE_FIELD_NUMBER_NAME_MSG,
                number = i + 1,
                name = crate::i18n::text(f.name),
                msg
            )
        };
        any[i] = *part == "*" || (*part == "?" && (i == 2 || i == 4));
        for item in part.split(',') {
            if item.is_empty() {
                return Err(err(trs!(SCHEDULE_ITEM_EMPTY).into()));
            }
            if i == 2 && item.eq_ignore_ascii_case("L") {
                last_day = true;
                continue;
            }
            let (range, step) = match item.split_once('/') {
                Some((r, s)) => {
                    let step: u32 = s
                        .parse()
                        .ok()
                        .filter(|n| *n > 0)
                        .ok_or_else(|| err(tr!(SCHEDULE_STEP_S_ISNT_POSITIVE_INTEGER, s)))?;
                    (r, step)
                }
                None => (item, 1),
            };
            let (lo, hi) = if range == "*" || range == "?" {
                (f.min, if i == 4 { 6 } else { f.max })
            } else if let Some((a, b)) = range.split_once('-') {
                (value(a, f).map_err(err)?, value(b, f).map_err(err)?)
            } else {
                let v = value(range, f).map_err(err)?;
                // `5/15` means from 5 to the end, like `5-59/15`.
                (v, if item.contains('/') { f.max } else { v })
            };
            if lo > hi {
                return Err(err(tr!(SCHEDULE_RANGE_RANGE_STARTS_AFTER_ENDS, range)));
            }
            let mut v = lo;
            while v <= hi {
                bits[i] |= 1 << v;
                v += step;
            }
        }
    }
    // Sunday is 0 and 7.
    if bits[4] & (1 << 7) != 0 {
        bits[4] = (bits[4] & !(1 << 7)) | 1;
    }
    Ok(CronSpec {
        minutes: bits[0],
        hours: bits[1] as u32,
        days: bits[2] as u32,
        last_day,
        months: bits[3] as u16,
        weekdays: bits[4] as u8,
        days_any: any[2],
        weekdays_any: any[4],
    })
}

fn value(s: &str, f: &Field) -> Result<u32, String> {
    let v = match s.parse::<u32>() {
        Ok(v) => v,
        Err(_) => {
            let up = s.to_ascii_uppercase();
            match f.names.iter().position(|n| *n == up) {
                Some(p) => p as u32 + f.names_from,
                None => return Err(tr!(SCHEDULE_S_ISNT_NUMBER, s)),
            }
        }
    };
    if v < f.min || v > f.max {
        return Err(tr!(SCHEDULE_V_OUTSIDE_MIN_MAX, v, min = f.min, max = f.max));
    }
    Ok(v)
}

impl CronSpec {
    /// At `hour:minute` on the given days.
    pub fn at(hour: u32, minute: u32) -> Self {
        Self {
            minutes: 1 << minute.min(59),
            hours: 1 << hour.min(23),
            days: 0xFFFF_FFFE,
            last_day: false,
            months: 0b1_1111_1111_1110,
            weekdays: 0x7f,
            days_any: true,
            weekdays_any: true,
        }
    }

    /// Whether the day (days since 1970) is one of the schedule's days.
    pub fn matches_day(&self, day: i64) -> bool {
        let (y, m, d) = civil_from_days(day);
        if self.months & (1 << m) == 0 {
            return false;
        }
        let dom = self.days & (1 << d) != 0 || (self.last_day && d == days_in_month(y, m));
        let dow = self.weekdays & (1 << weekday(day)) != 0;
        match (self.days_any && !self.last_day, self.weekdays_any) {
            (true, true) => true,
            (true, false) => dow,
            (false, true) => dom,
            (false, false) => dom || dow,
        }
    }

    pub fn hour_list(&self) -> impl Iterator<Item = u32> + '_ {
        (0..24).filter(|h| self.hours & (1 << h) != 0)
    }

    pub fn minute_list(&self) -> impl Iterator<Item = u32> + '_ {
        (0..60).filter(|m| self.minutes & (1 << m) != 0)
    }

    /// Whether some day can ever match (`0 0 30 2 *` cannot).
    pub fn possible(&self) -> bool {
        if self.minutes == 0 || self.hours == 0 || self.months == 0 {
            return false;
        }
        if !(self.days_any && !self.last_day) && self.weekdays_any {
            // Only days of the month: some chosen month must have one of them.
            return (1..=12u32).any(|m| {
                self.months & (1 << m) != 0
                    && (self.last_day
                        || (1..=days_in_month(2024, m)).any(|d| self.days & (1 << d) != 0))
            });
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schedule::time::days_from_civil;

    #[test]
    fn parses_fields() {
        let c = parse("*/15 9-17 * * MON-FRI").unwrap();
        assert_eq!(c.minute_list().collect::<Vec<_>>(), vec![0, 15, 30, 45]);
        assert_eq!(
            c.hour_list().collect::<Vec<_>>(),
            (9..=17).collect::<Vec<_>>()
        );
        assert_eq!(c.weekdays, 0b0111110);
        assert!(c.days_any && !c.weekdays_any);

        let c = parse("5 0 1,15,L * *").unwrap();
        assert!(c.last_day);
        assert_eq!(c.days, (1 << 1) | (1 << 15));
        assert!(!c.days_any);

        assert_eq!(parse("0 0 * * 7").unwrap().weekdays, 1);
        assert_eq!(parse("0 0 * * 0").unwrap().weekdays, 1);
        assert_eq!(
            parse("0 12 * JAN,dec *").unwrap().months,
            (1 << 1) | (1 << 12)
        );
        assert_eq!(parse("@daily").unwrap(), parse("0 0 * * *").unwrap());
        assert_eq!(
            parse("10/20 * * * *")
                .unwrap()
                .minute_list()
                .collect::<Vec<_>>(),
            vec![10, 30, 50]
        );
        assert_eq!(parse("0 0 ? * 1").unwrap().weekdays, 2);
    }

    #[test]
    fn rejects_bad_expressions() {
        for (expr, want) in [
            ("* * * *", "要 5 段"),
            ("60 * * * *", "第 1 段（分钟）：60 超出 0–59"),
            ("0 24 * * *", "第 2 段（小时）"),
            ("0 0 0 * *", "第 3 段（日）：0 超出 1–31"),
            ("0 0 * 13 *", "第 4 段（月）"),
            ("0 0 * * 8", "第 5 段（星期）"),
            ("*/0 * * * *", "步长 0 不是正整数"),
            ("5-1 * * * *", "开头比结尾大"),
            ("a * * * *", "不是数字"),
            ("1,,2 * * * *", "空的一项"),
            ("@often", "不认识"),
        ] {
            let e = parse(expr).unwrap_err();
            assert!(e.contains(want), "{expr}: {e}");
        }
        assert!(!parse("0 0 30 2 *").unwrap().possible());
        assert!(parse("0 0 29 2 *").unwrap().possible());
        assert!(parse("0 0 L 2 *").unwrap().possible());
    }

    #[test]
    fn day_matching_follows_vixie_cron() {
        // Both day fields restricted: either matches.
        let c = parse("0 0 13 * FRI").unwrap();
        let fri_12 = days_from_civil(2026, 6, 12); // a Friday
        let sat_13 = days_from_civil(2026, 6, 13);
        let sun_14 = days_from_civil(2026, 6, 14);
        assert!(c.matches_day(fri_12) && c.matches_day(sat_13) && !c.matches_day(sun_14));
        // Last day of the month, February in a leap year.
        let l = parse("0 0 L * *").unwrap();
        assert!(l.matches_day(days_from_civil(2028, 2, 29)));
        assert!(!l.matches_day(days_from_civil(2028, 2, 28)));
        assert!(l.matches_day(days_from_civil(2027, 2, 28)));
        assert!(CronSpec::at(3, 0).matches_day(sun_14));
    }
}
