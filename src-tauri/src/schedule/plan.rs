//! When a task runs: the schedule kinds, the next run after an instant, and which runs were
//! missed while the app was closed or the Mac asleep. Pure functions of `now` and a [`Tz`],
//! so the tests drive them with a fake clock and written-out zones.

use serde::{Deserialize, Serialize};

use super::cron::{self, CronSpec};
use super::time::{run_instant, Tz};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum IntervalUnit {
    Minutes,
    Hours,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum Schedule {
    /// Every N minutes / hours, counted from `anchor` (Unix seconds): a fixed interval of
    /// real time, so a daylight-saving change does not shorten or stretch it.
    Interval {
        every: u32,
        unit: IntervalUnit,
        anchor: i64,
    },
    /// Every day at a local time.
    Daily {
        hour: u32,
        minute: u32,
    },
    /// Some weekdays (0 = Sunday) at a local time.
    Weekly {
        weekdays: Vec<u32>,
        hour: u32,
        minute: u32,
    },
    /// Some days of the month (and / or the last day) at a local time.
    Monthly {
        days: Vec<u32>,
        #[serde(default)]
        last_day: bool,
        hour: u32,
        minute: u32,
    },
    Cron {
        expr: String,
    },
}

/// Counting missed runs stops here ("10000+").
pub const COUNT_CAP: u64 = 10_000;

/// A run found late by more than this is a missed run (app closed, Mac asleep).
pub const GRACE_SECS: i64 = 90;

enum Compiled {
    Interval { every: i64, anchor: i64 },
    Cron(CronSpec),
}

impl Schedule {
    /// Checks the schedule; the error is for people.
    pub fn validate(&self) -> Result<(), String> {
        self.compile().map(|_| ())
    }

    fn compile(&self) -> Result<Compiled, String> {
        let time_ok = |h: u32, m: u32| {
            if h > 23 || m > 59 {
                Err(tr!(SCHEDULE_INVALID_TIME_H_M, h, m = format!("{:02}", m)))
            } else {
                Ok(())
            }
        };
        Ok(match self {
            Schedule::Interval {
                every,
                unit,
                anchor,
            } => {
                let secs = *every as i64
                    * match unit {
                        IntervalUnit::Minutes => 60,
                        IntervalUnit::Hours => 3600,
                    };
                if !(60..=31 * 86_400).contains(&secs) {
                    return Err(trs!(SCHEDULE_INTERVAL_MUST_BETWEEN_1_MINUTE).into());
                }
                Compiled::Interval {
                    every: secs,
                    anchor: *anchor,
                }
            }
            Schedule::Daily { hour, minute } => {
                time_ok(*hour, *minute)?;
                Compiled::Cron(CronSpec::at(*hour, *minute))
            }
            Schedule::Weekly {
                weekdays,
                hour,
                minute,
            } => {
                time_ok(*hour, *minute)?;
                if weekdays.is_empty() {
                    return Err(trs!(SCHEDULE_PICK_LEAST_ONE_DAY).into());
                }
                let mut c = CronSpec::at(*hour, *minute);
                c.weekdays = 0;
                for d in weekdays {
                    if *d > 6 {
                        return Err(tr!(SCHEDULE_INVALID_WEEKDAY_D, d));
                    }
                    c.weekdays |= 1 << d;
                }
                c.weekdays_any = false;
                Compiled::Cron(c)
            }
            Schedule::Monthly {
                days,
                last_day,
                hour,
                minute,
            } => {
                time_ok(*hour, *minute)?;
                if days.is_empty() && !last_day {
                    return Err(trs!(SCHEDULE_PICK_LEAST_ONE_DAY).into());
                }
                let mut c = CronSpec::at(*hour, *minute);
                c.days = 0;
                for d in days {
                    if !(1..=31).contains(d) {
                        return Err(tr!(SCHEDULE_INVALID_DAY_D, d));
                    }
                    c.days |= 1 << d;
                }
                c.last_day = *last_day;
                c.days_any = false;
                Compiled::Cron(c)
            }
            Schedule::Cron { expr } => {
                let c = cron::parse(expr)?;
                if !c.possible() {
                    return Err(trs!(SCHEDULE_EXPRESSION_NEVER_RUNS_DATE_DOESNT).into());
                }
                Compiled::Cron(c)
            }
        })
    }

    /// The first run strictly after `t`, or `None` (an invalid schedule).
    pub fn next_after(&self, tz: &dyn Tz, t: i64) -> Option<i64> {
        match self.compile().ok()? {
            Compiled::Interval { every, anchor } => Some(interval_next(anchor, every, t)),
            Compiled::Cron(c) => cron_next(&c, tz, t),
        }
    }

    /// The next `n` runs after `t`.
    pub fn upcoming(&self, tz: &dyn Tz, t: i64, n: usize) -> Vec<i64> {
        let Ok(compiled) = self.compile() else {
            return Vec::new();
        };
        let mut out = Vec::with_capacity(n);
        let mut at = t;
        while out.len() < n {
            let next = match &compiled {
                Compiled::Interval { every, anchor } => Some(interval_next(*anchor, *every, at)),
                Compiled::Cron(c) => cron_next(c, tz, at),
            };
            match next {
                Some(x) => {
                    out.push(x);
                    at = x;
                }
                None => break,
            }
        }
        out
    }

    /// Runs in `(from, to]`: how many (up to [`COUNT_CAP`]), the first and the last.
    pub fn runs_between(&self, tz: &dyn Tz, from: i64, to: i64) -> Option<Span> {
        if to <= from {
            return None;
        }
        match self.compile().ok()? {
            Compiled::Interval { every, anchor } => {
                let first = interval_next(anchor, every, from);
                if first > to {
                    return None;
                }
                let k = |t: i64| (t - anchor).div_euclid(every);
                let last = anchor + k(to) * every;
                let count = ((last - first) / every + 1) as u64;
                Some(Span {
                    count: count.min(COUNT_CAP),
                    first,
                    last,
                })
            }
            Compiled::Cron(c) => {
                let first = cron_next(&c, tz, from).filter(|f| *f <= to)?;
                let mut last = first;
                let mut count = 1u64;
                let mut at = first;
                while count < COUNT_CAP {
                    match cron_next(&c, tz, at) {
                        Some(n) if n <= to => {
                            count += 1;
                            last = n;
                            at = n;
                        }
                        _ => break,
                    }
                }
                if count >= COUNT_CAP {
                    // The real last run, without counting the rest one by one.
                    last = cron_last_before(&c, tz, to).unwrap_or(last);
                }
                Some(Span { count, first, last })
            }
        }
    }
}

/// Some runs of a schedule.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Span {
    /// At most [`COUNT_CAP`].
    pub count: u64,
    pub first: i64,
    pub last: i64,
}

fn interval_next(anchor: i64, every: i64, t: i64) -> i64 {
    if t < anchor {
        return anchor;
    }
    anchor + ((t - anchor).div_euclid(every) + 1) * every
}

/// Days to look ahead: 29 February on a Monday can take 28 years.
const LOOKAHEAD_DAYS: i64 = 366 * 29;

fn cron_next(c: &CronSpec, tz: &dyn Tz, t: i64) -> Option<i64> {
    // A day back: the start of `t`'s local day may still have runs after `t` in UTC terms
    // near a clock change; the first match after `t` is what counts.
    let local = t + tz.offset(t);
    let mut day = local.div_euclid(86_400) - 1;
    let end = day + LOOKAHEAD_DAYS;
    while day <= end {
        if c.matches_day(day) {
            for h in c.hour_list() {
                for m in c.minute_list() {
                    let u = run_instant(tz, day * 86_400 + h as i64 * 3600 + m as i64 * 60);
                    if u > t {
                        return Some(u);
                    }
                }
            }
        }
        day += 1;
    }
    None
}

/// The last run at or before `t` (only for capped counts).
fn cron_last_before(c: &CronSpec, tz: &dyn Tz, t: i64) -> Option<i64> {
    let local = t + tz.offset(t);
    let mut day = local.div_euclid(86_400) + 1;
    let stop = day - LOOKAHEAD_DAYS;
    while day >= stop {
        if c.matches_day(day) {
            let mut best = None;
            for h in c.hour_list() {
                for m in c.minute_list() {
                    let u = run_instant(tz, day * 86_400 + h as i64 * 3600 + m as i64 * 60);
                    if u <= t {
                        best = Some(u);
                    }
                }
            }
            if best.is_some() {
                return best;
            }
        }
        day -= 1;
    }
    None
}

/// What the scheduler does for a task at `now`, given the last run time it has dealt with
/// (`cursor`: run, skipped or reported as missed).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Due {
    /// Nothing yet; the next run.
    Wait(Option<i64>),
    /// A run is due now (found within [`GRACE_SECS`]); `missed` earlier ones were not run.
    Run { at: i64, missed: Option<Span> },
    /// Runs were missed (all found too late): what to report / catch up.
    Missed(Span),
}

pub fn due(schedule: &Schedule, tz: &dyn Tz, cursor: i64, now: i64) -> Due {
    let Some(span) = schedule.runs_between(tz, cursor, now) else {
        return Due::Wait(schedule.next_after(tz, cursor.max(now)));
    };
    if now - span.last <= GRACE_SECS {
        let missed = (span.count > 1).then(|| Span {
            count: span.count - 1,
            first: span.first,
            last: schedule
                .runs_between(tz, cursor, span.last - 1)
                .map_or(span.first, |s| s.last),
        });
        Due::Run {
            at: span.last,
            missed,
        }
    } else {
        Due::Missed(span)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schedule::time::zones::*;
    use crate::schedule::time::{local_parts, local_secs, LocalParts, TableTz};

    fn daily(h: u32, m: u32) -> Schedule {
        Schedule::Daily { hour: h, minute: m }
    }

    fn cron(expr: &str) -> Schedule {
        Schedule::Cron { expr: expr.into() }
    }

    /// Local wall-clock times (as "YYYY-MM-DD HH:MM") of a list of instants.
    fn walls(tz: &dyn Tz, list: &[i64]) -> Vec<String> {
        list.iter()
            .map(|u| {
                let LocalParts {
                    year,
                    month,
                    day,
                    hour,
                    minute,
                    ..
                } = local_parts(tz, *u);
                format!("{year}-{month:02}-{day:02} {hour:02}:{minute:02}")
            })
            .collect()
    }

    /// An instant from a local wall time that exists exactly once.
    fn at(tz: &dyn Tz, y: i64, m: u32, d: u32, h: u32, min: u32) -> i64 {
        run_instant(tz, local_secs(y, m, d, h, min))
    }

    #[test]
    fn daily_weekly_monthly() {
        let tz = TableTz::fixed(8 * 3600);
        let now = at(&tz, 2026, 12, 11, 10, 0); // a Friday
        assert_eq!(
            walls(&tz, &daily(3, 0).upcoming(&tz, now, 3)),
            ["2026-12-12 03:00", "2026-12-13 03:00", "2026-12-14 03:00"]
        );
        // Later today.
        assert_eq!(
            walls(&tz, &daily(10, 1).upcoming(&tz, now, 1)),
            ["2026-12-11 10:01"]
        );
        // Exactly now is not "after now".
        assert_eq!(
            walls(&tz, &daily(10, 0).upcoming(&tz, now, 1)),
            ["2026-12-12 10:00"]
        );
        let weekly = Schedule::Weekly {
            weekdays: vec![1, 5],
            hour: 9,
            minute: 30,
        };
        assert_eq!(
            walls(&tz, &weekly.upcoming(&tz, now, 3)),
            ["2026-12-14 09:30", "2026-12-18 09:30", "2026-12-21 09:30"]
        );
        let monthly = Schedule::Monthly {
            days: vec![31],
            last_day: false,
            hour: 0,
            minute: 0,
        };
        // Months without a 31st are skipped.
        assert_eq!(
            walls(&tz, &monthly.upcoming(&tz, now, 3)),
            ["2026-12-31 00:00", "2027-01-31 00:00", "2027-03-31 00:00"]
        );
        let last = Schedule::Monthly {
            days: vec![],
            last_day: true,
            hour: 23,
            minute: 0,
        };
        assert_eq!(
            walls(&tz, &last.upcoming(&tz, at(&tz, 2028, 1, 31, 23, 30), 2)),
            ["2028-02-29 23:00", "2028-03-31 23:00"]
        );
    }

    #[test]
    fn intervals_and_cron() {
        let tz = TableTz::fixed(0);
        let anchor = at(&tz, 2026, 12, 11, 0, 0);
        let every = Schedule::Interval {
            every: 15,
            unit: IntervalUnit::Minutes,
            anchor,
        };
        assert_eq!(
            walls(&tz, &every.upcoming(&tz, at(&tz, 2026, 12, 11, 10, 7), 3)),
            ["2026-12-11 10:15", "2026-12-11 10:30", "2026-12-11 10:45"]
        );
        // Before the anchor: the anchor itself.
        assert_eq!(every.next_after(&tz, anchor - 5), Some(anchor));
        assert_eq!(
            walls(
                &tz,
                &cron("0 9-17/4 * * MON-FRI").upcoming(&tz, at(&tz, 2026, 12, 11, 14, 0), 4)
            ),
            [
                "2026-12-11 17:00",
                "2026-12-14 09:00",
                "2026-12-14 13:00",
                "2026-12-14 17:00"
            ]
        );
        // 29 February.
        assert_eq!(
            walls(&tz, &cron("0 12 29 2 *").upcoming(&tz, anchor, 2)),
            ["2028-02-29 12:00", "2032-02-29 12:00"]
        );
        assert!(Schedule::Interval {
            every: 0,
            unit: IntervalUnit::Minutes,
            anchor
        }
        .validate()
        .is_err());
        assert!(cron("0 0 31 4 *")
            .validate()
            .unwrap_err()
            .contains("永远不会运行"));
    }

    #[test]
    fn spring_forward_runs_once_at_the_end_of_the_gap() {
        let ny = new_york();
        // 02:30 does not exist on 2026-03-08: that day it runs at 03:00 EDT, once.
        let runs = daily(2, 30).upcoming(&ny, at(&ny, 2026, 3, 6, 12, 0), 4);
        assert_eq!(
            walls(&ny, &runs),
            [
                "2026-03-07 02:30",
                "2026-03-08 03:00",
                "2026-03-09 02:30",
                "2026-03-10 02:30"
            ]
        );
        // Times in the gap that land on the same instant run once, then the hour goes on.
        let q = cron("*/20 2-3 8 3 *").upcoming(&ny, at(&ny, 2026, 3, 8, 0, 0), 5);
        assert_eq!(
            walls(&ny, &q),
            [
                "2026-03-08 03:00",
                "2026-03-08 03:20",
                "2026-03-08 03:40",
                "2027-03-08 02:00",
                "2027-03-08 02:20"
            ]
        );
        // Run times always increase.
        let all = cron("*/10 * * * *").upcoming(&ny, at(&ny, 2026, 3, 8, 1, 0), 30);
        assert!(all.windows(2).all(|w| w[0] < w[1]));
        // 01:50 EST, then 03:00 EDT (10 real minutes later): nothing lost, nothing twice.
        assert_eq!(
            walls(&ny, &all[4..7]),
            ["2026-03-08 01:50", "2026-03-08 03:00", "2026-03-08 03:10"]
        );
        assert_eq!(all[5] - all[4], 600);
    }

    #[test]
    fn fall_back_runs_once_in_the_repeated_hour() {
        let ny = new_york();
        let runs = daily(1, 30).upcoming(&ny, at(&ny, 2026, 10, 31, 12, 0), 3);
        assert_eq!(
            walls(&ny, &runs),
            ["2026-11-01 01:30", "2026-11-02 01:30", "2026-11-03 01:30"]
        );
        // The first 01:30 (EDT, 05:30 UTC); not again at 01:30 EST.
        assert_eq!(runs[0], local_secs(2026, 11, 1, 5, 30));
        assert_eq!(runs[1] - runs[0], 25 * 3600);
        // Asked from inside the repeated hour (second pass), 01:30 is not run again.
        let second_pass = local_secs(2026, 11, 1, 6, 10); // 01:10 EST
        assert_eq!(
            walls(&ny, &daily(1, 30).upcoming(&ny, second_pass, 1)),
            ["2026-11-02 01:30"]
        );
        // Every 15 minutes through the change: each wall time once.
        let q = cron("*/15 0-2 1 11 *").upcoming(&ny, at(&ny, 2026, 11, 1, 0, 50), 7);
        assert_eq!(
            walls(&ny, &q),
            [
                "2026-11-01 01:00",
                "2026-11-01 01:15",
                "2026-11-01 01:30",
                "2026-11-01 01:45",
                "2026-11-01 02:00",
                "2026-11-01 02:15",
                "2026-11-01 02:30"
            ]
        );
        assert_eq!(
            q[4] - q[3],
            3600 + 900,
            "01:45 EDT → 02:00 EST is 75 real minutes"
        );
    }

    #[test]
    fn southern_hemisphere_and_half_hour_changes() {
        let syd = sydney();
        // Clocks back 2026-04-05 03:00 → 02:00: 02:30 runs once.
        let back = daily(2, 30).upcoming(&syd, at(&syd, 2026, 4, 4, 12, 0), 2);
        assert_eq!(walls(&syd, &back), ["2026-04-05 02:30", "2026-04-06 02:30"]);
        assert_eq!(back[1] - back[0], 25 * 3600);
        // Clocks forward 2026-10-04 02:00 → 03:00: 02:30 runs at 03:00.
        let fwd = daily(2, 30).upcoming(&syd, at(&syd, 2026, 10, 3, 12, 0), 2);
        assert_eq!(walls(&syd, &fwd), ["2026-10-04 03:00", "2026-10-05 02:30"]);
        let lh = lord_howe();
        let half = daily(2, 15).upcoming(&lh, at(&lh, 2026, 10, 3, 12, 0), 2);
        assert_eq!(walls(&lh, &half), ["2026-10-04 02:30", "2026-10-05 02:15"]);
    }

    #[test]
    fn intervals_ignore_clock_changes() {
        let ny = new_york();
        let every = Schedule::Interval {
            every: 1,
            unit: IntervalUnit::Hours,
            anchor: at(&ny, 2026, 11, 1, 0, 0),
        };
        let runs = every.upcoming(&ny, at(&ny, 2026, 11, 1, 0, 0), 3);
        assert!(runs.windows(2).all(|w| w[1] - w[0] == 3600));
        // The wall clock shows 01:00 twice, but these are three different hours.
        assert_eq!(
            walls(&ny, &runs),
            ["2026-11-01 01:00", "2026-11-01 01:00", "2026-11-01 02:00"]
        );
    }

    #[test]
    fn counts_missed_runs() {
        let tz = TableTz::fixed(8 * 3600);
        let closed = at(&tz, 2026, 12, 8, 22, 0);
        let opened = at(&tz, 2026, 12, 11, 9, 0);
        let s = daily(3, 0);
        assert_eq!(
            s.runs_between(&tz, closed, opened),
            Some(Span {
                count: 3,
                first: at(&tz, 2026, 12, 9, 3, 0),
                last: at(&tz, 2026, 12, 11, 3, 0)
            })
        );
        assert_eq!(
            due(&s, &tz, closed, opened),
            Due::Missed(s.runs_between(&tz, closed, opened).unwrap())
        );
        // Nothing in between.
        assert_eq!(s.runs_between(&tz, opened, opened + 3600), None);
        assert_eq!(
            due(&s, &tz, opened, opened + 3600),
            Due::Wait(Some(at(&tz, 2026, 12, 12, 3, 0)))
        );
        // Found on time (within the grace period): run, nothing missed.
        let three = at(&tz, 2026, 12, 12, 3, 0);
        assert_eq!(
            due(&s, &tz, opened, three + 5),
            Due::Run {
                at: three,
                missed: None
            }
        );
        // Asleep two nights, woke a few seconds after the third: run it, two missed.
        let woke = due(&s, &tz, closed, at(&tz, 2026, 12, 11, 3, 0) + 30);
        assert_eq!(
            woke,
            Due::Run {
                at: at(&tz, 2026, 12, 11, 3, 0),
                missed: Some(Span {
                    count: 2,
                    first: at(&tz, 2026, 12, 9, 3, 0),
                    last: at(&tz, 2026, 12, 10, 3, 0)
                })
            }
        );
        // Every minute for a month: capped, with the real last run.
        let minute = cron("* * * * *");
        let span = minute
            .runs_between(&tz, closed, closed + 30 * 86_400)
            .unwrap();
        assert_eq!(span.count, COUNT_CAP);
        assert_eq!(span.last, closed + 30 * 86_400);
        let every = Schedule::Interval {
            every: 5,
            unit: IntervalUnit::Minutes,
            anchor: closed,
        };
        let span = every.runs_between(&tz, closed, closed + 3600).unwrap();
        assert_eq!(
            (span.count, span.first, span.last),
            (12, closed + 300, closed + 3600)
        );
    }

    #[test]
    fn missed_runs_across_a_clock_change() {
        let ny = new_york();
        // Closed the evening before the clocks went back, opened the morning after: the
        // 01:30 run is missed once, not twice.
        let s = daily(1, 30);
        let span = s
            .runs_between(
                &ny,
                at(&ny, 2026, 10, 31, 20, 0),
                at(&ny, 2026, 11, 1, 9, 0),
            )
            .unwrap();
        assert_eq!(span.count, 1);
        // Spring forward: the skipped 02:30 still counts once.
        let s = daily(2, 30);
        let span = s
            .runs_between(&ny, at(&ny, 2026, 3, 7, 20, 0), at(&ny, 2026, 3, 8, 9, 0))
            .unwrap();
        assert_eq!(span.count, 1);
        assert_eq!(walls(&ny, &[span.first]), ["2026-03-08 03:00"]);
    }
}
