//! Wall-clock arithmetic for the scheduler: civil dates, the Mac's time zone and turning a
//! local date-time into an instant across daylight-saving changes.
//!
//! Instants are Unix seconds (UTC). A [`Tz`] only answers "what is the UTC offset at this
//! instant"; everything else (gaps, repeated hours) is derived from that, so the real zone
//! ([`LocalTz`], the C library's `localtime_r`) and the tables the tests use behave the same.

/// Days since 1970-01-01 of a proleptic Gregorian date (H. Hinnant's `days_from_civil`).
pub fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let m = m as i64;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// The date of a day number from [`days_from_civil`].
pub fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// 0 = Sunday … 6 = Saturday.
pub fn weekday(days: i64) -> u32 {
    (days + 4).rem_euclid(7) as u32
}

pub fn days_in_month(y: i64, m: u32) -> u32 {
    match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        _ if (y % 4 == 0 && y % 100 != 0) || y % 400 == 0 => 29,
        _ => 28,
    }
}

/// A time zone: the offset from UTC (seconds east) in effect at an instant.
pub trait Tz: Sync {
    fn offset(&self, utc: i64) -> i64;
}

/// What a local wall-clock time is in UTC.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Resolved {
    One(i64),
    /// The clocks were turned back: the time happened twice (earlier, later).
    Twice(i64, i64),
    /// The clocks were turned forward over it: it never happened. The instant of the change
    /// (the first moment after the gap).
    Skipped(i64),
}

/// Local seconds (wall clock as if it were UTC) → instant(s).
pub fn resolve(tz: &dyn Tz, local: i64) -> Resolved {
    // Offsets never change more than once within a day, and by less than a day; the offsets
    // half a day either side cover both sides of any change near `local`.
    let guess = local - tz.offset(local);
    let mut offsets = [
        tz.offset(guess - 43_200),
        tz.offset(guess),
        tz.offset(guess + 43_200),
    ];
    offsets.sort_unstable();
    let mut found: Vec<i64> = Vec::with_capacity(2);
    for (i, o) in offsets.iter().enumerate() {
        if i > 0 && offsets[i - 1] == *o {
            continue;
        }
        let u = local - o;
        if tz.offset(u) == *o && !found.contains(&u) {
            found.push(u);
        }
    }
    found.sort_unstable();
    match found.as_slice() {
        [u] => Resolved::One(*u),
        [a, b, ..] => Resolved::Twice(*a, *b),
        [] => {
            // In a gap: offset before < after. The change is between local - after (still the
            // old offset) and local - before (already the new one).
            let (mut lo, mut hi) = (local - offsets[2], local - offsets[0]);
            let before = tz.offset(lo);
            while hi - lo > 1 {
                let mid = lo + (hi - lo) / 2;
                if tz.offset(mid) == before {
                    lo = mid;
                } else {
                    hi = mid;
                }
            }
            Resolved::Skipped(hi)
        }
    }
}

/// The instant a scheduled local time runs at: once, at its first occurrence when the clocks
/// go back; at the end of the gap when they go forward over it.
pub fn run_instant(tz: &dyn Tz, local: i64) -> i64 {
    match resolve(tz, local) {
        Resolved::One(u) | Resolved::Twice(u, _) | Resolved::Skipped(u) => u,
    }
}

/// The Mac's own time zone, read through the C library (it follows the system setting; the
/// scheduler calls [`LocalTz::current`] each time it plans, which re-reads it).
pub struct LocalTz(());

impl LocalTz {
    pub fn current() -> Self {
        crate::platform::refresh_time_zone();
        LocalTz(())
    }
}

impl Tz for LocalTz {
    fn offset(&self, utc: i64) -> i64 {
        crate::platform::utc_offset(utc)
    }
}

/// A zone given as a list of changes, for tests (and for a fixed offset).
pub struct TableTz {
    /// Offset before the first change.
    pub initial: i64,
    /// (instant of the change, offset from then on), ascending.
    pub changes: Vec<(i64, i64)>,
}

impl TableTz {
    pub fn fixed(offset: i64) -> Self {
        Self {
            initial: offset,
            changes: Vec::new(),
        }
    }
}

impl Tz for TableTz {
    fn offset(&self, utc: i64) -> i64 {
        let mut o = self.initial;
        for (at, off) in &self.changes {
            if utc >= *at {
                o = *off;
            } else {
                break;
            }
        }
        o
    }
}

/// Local date-time parts of an instant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LocalParts {
    pub year: i64,
    pub month: u32,
    pub day: u32,
    pub hour: u32,
    pub minute: u32,
    pub second: u32,
}

pub fn local_parts(tz: &dyn Tz, utc: i64) -> LocalParts {
    let local = utc + tz.offset(utc);
    let days = local.div_euclid(86_400);
    let secs = local.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    LocalParts {
        year,
        month,
        day,
        hour: (secs / 3600) as u32,
        minute: (secs % 3600 / 60) as u32,
        second: (secs % 60) as u32,
    }
}

/// Local seconds of a wall-clock date-time (no zone applied).
pub fn local_secs(y: i64, m: u32, d: u32, hour: u32, minute: u32) -> i64 {
    days_from_civil(y, m, d) * 86_400 + hour as i64 * 3600 + minute as i64 * 60
}

#[cfg(test)]
pub mod zones {
    //! Real 2026 rules, written out, so the tests do not depend on the Mac's own zone.
    use super::*;

    fn utc(y: i64, m: u32, d: u32, h: u32, min: u32) -> i64 {
        local_secs(y, m, d, h, min)
    }

    /// America/New_York: EST −5, EDT −4. 2026-03-08 02:00 → 03:00, 2026-11-01 02:00 → 01:00.
    pub fn new_york() -> TableTz {
        TableTz {
            initial: -5 * 3600,
            changes: vec![
                (utc(2025, 3, 9, 7, 0), -4 * 3600),
                (utc(2025, 11, 2, 6, 0), -5 * 3600),
                (utc(2026, 3, 8, 7, 0), -4 * 3600),
                (utc(2026, 11, 1, 6, 0), -5 * 3600),
                (utc(2027, 3, 14, 7, 0), -4 * 3600),
                (utc(2027, 11, 7, 6, 0), -5 * 3600),
            ],
        }
    }

    /// Australia/Sydney: AEST +10, AEDT +11. 2026-04-05 03:00 → 02:00, 2026-10-04 02:00 → 03:00.
    pub fn sydney() -> TableTz {
        TableTz {
            initial: 11 * 3600,
            changes: vec![
                (utc(2026, 4, 4, 16, 0), 10 * 3600),
                (utc(2026, 10, 3, 16, 0), 11 * 3600),
                (utc(2027, 4, 3, 16, 0), 10 * 3600),
            ],
        }
    }

    /// Australia/Lord_Howe: +10:30 / +11, a half-hour change (2026-10-04 02:00 → 02:30).
    pub fn lord_howe() -> TableTz {
        TableTz {
            initial: 11 * 3600,
            changes: vec![
                (utc(2026, 4, 4, 15, 0), 10 * 3600 + 1800),
                (utc(2026, 10, 3, 15, 30), 11 * 3600),
            ],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::zones::*;
    use super::*;

    #[test]
    fn civil_round_trip() {
        for z in [-800_000, -1, 0, 1, 365, 10_957, 20_000, 2_932_896] {
            let (y, m, d) = civil_from_days(z);
            assert_eq!(days_from_civil(y, m, d), z);
        }
        assert_eq!(days_from_civil(1970, 1, 1), 0);
        assert_eq!(civil_from_days(days_from_civil(2024, 2, 29)), (2024, 2, 29));
        assert_eq!(weekday(days_from_civil(2026, 12, 11)), 5); // a Friday
        assert_eq!(days_in_month(2024, 2), 29);
        assert_eq!(days_in_month(2100, 2), 28);
        assert_eq!(days_in_month(2000, 2), 29);
    }

    #[test]
    fn resolves_gaps_and_repeats() {
        let ny = new_york();
        // 2026-03-08 02:30 does not exist: runs at 03:00 EDT = 07:00 UTC.
        let gap = local_secs(2026, 3, 8, 2, 30);
        assert_eq!(
            resolve(&ny, gap),
            Resolved::Skipped(local_secs(2026, 3, 8, 7, 0))
        );
        // 2026-11-01 01:30 happens twice: 05:30 UTC (EDT) and 06:30 UTC (EST).
        let rep = local_secs(2026, 11, 1, 1, 30);
        assert_eq!(
            resolve(&ny, rep),
            Resolved::Twice(
                local_secs(2026, 11, 1, 5, 30),
                local_secs(2026, 11, 1, 6, 30)
            )
        );
        assert_eq!(run_instant(&ny, rep), local_secs(2026, 11, 1, 5, 30));
        // An ordinary time.
        assert_eq!(
            resolve(&ny, local_secs(2026, 7, 1, 9, 0)),
            Resolved::One(local_secs(2026, 7, 1, 13, 0))
        );
        // Half-hour change: 02:15 is skipped, runs at 02:30 +11 = 15:30 UTC the day before.
        let lh = lord_howe();
        assert_eq!(
            resolve(&lh, local_secs(2026, 10, 4, 2, 15)),
            Resolved::Skipped(local_secs(2026, 10, 3, 15, 30))
        );
    }

    #[test]
    fn local_zone_answers() {
        // Whatever the Mac's zone is, offsets are whole quarter hours within ±14 h and a
        // resolved time maps back to itself.
        let tz = LocalTz::current();
        let now = 1_797_000_000;
        let off = tz.offset(now);
        assert!(off.abs() <= 14 * 3600 && off % 900 == 0);
        let p = local_parts(&tz, now);
        let local = local_secs(p.year, p.month, p.day, p.hour, p.minute) + p.second as i64;
        assert_eq!(run_instant(&tz, local), now);
    }
}
