//! Value generators: what the user picks per column ([`Gen`]), compiled against the column's
//! type ([`Target`]) into a [`Compiled`] generator that makes values fast.
//!
//! Every generator can make a random value and, for unique columns, the `k`-th of its distinct
//! values ([`Compiled::nth`]): different `k` always give different values, so uniqueness needs
//! no memory of what was generated (see `unique.rs`). [`Compiled::capacity`] is how many
//! distinct values there are (`None`: more than any table needs).

use serde::{Deserialize, Serialize};

use super::rng::{Perm, Rng};
use super::words::*;
use crate::edit::Param;
use crate::error::{DbError, DbResult};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Locale {
    #[default]
    Zh,
    En,
}

/// What fills a column.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum Gen {
    /// Left out of the INSERT: auto-increment, identity and generated columns.
    Skip,
    /// Left out of the INSERT so the column's default applies.
    Default,
    Null,
    Fixed {
        value: String,
    },
    /// `start`, `start + step`, …; no start: after the largest value in the table.
    Sequence {
        #[serde(default)]
        start: Option<i64>,
        #[serde(default = "one")]
        step: i64,
    },
    Int {
        min: i64,
        max: i64,
    },
    Decimal {
        min: f64,
        max: f64,
        /// Digits after the point; `None`: the column's scale (2 for floats).
        #[serde(default)]
        scale: Option<u32>,
    },
    /// `ratio`: share of true.
    Bool {
        ratio: f64,
    },
    /// Bounds as `YYYY-MM-DD[ HH:MM:SS]` (or `HH:MM:SS` for time columns).
    DateTime {
        min: String,
        max: String,
    },
    Choice {
        values: Vec<String>,
    },
    /// Length range in characters.
    Text {
        min: u32,
        max: u32,
    },
    Json,
    Bytes {
        min: u32,
        max: u32,
    },
    Name,
    FirstName,
    LastName,
    Username,
    Email,
    Phone,
    Address,
    City,
    Company,
    Url,
    Ip,
    Uuid,
    /// A value of the referenced table's key (foreign keys).
    Foreign,
}

fn one() -> i64 {
    1
}

impl Gen {
    /// The column is not part of the INSERT.
    pub fn omitted(&self) -> bool {
        matches!(self, Gen::Skip | Gen::Default)
    }
}

/// How a column stores time.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum TimeKind {
    Date,
    #[default]
    DateTime,
    /// With a time zone (PostgreSQL timestamptz): written in UTC.
    DateTimeTz,
    Time,
    /// MySQL YEAR.
    Year,
}

/// What kind of value a column takes, as far as generating goes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Kind {
    #[default]
    String,
    Integer,
    Decimal,
    Float,
    Bool,
    DateTime,
    Json,
    Binary,
    Uuid,
    Other,
}

/// How the column's values are written, from its type.
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Target {
    pub kind: Kind,
    /// Most characters (strings) or bytes (binary).
    pub max_len: Option<u32>,
    /// Integer range of the type.
    pub int_min: Option<i64>,
    pub int_max: Option<i64>,
    /// Decimal precision and scale.
    pub precision: Option<u32>,
    pub scale: Option<u32>,
    pub time: TimeKind,
    /// Booleans as 1 / 0 (MySQL, SQLite) rather than true / false.
    pub bool_as_int: bool,
    /// PostgreSQL array of the type.
    pub array: bool,
    /// Single-byte character set (MySQL latin1…): no Chinese text.
    pub ascii_only: bool,
}

/// A generator ready to make values for one column.
#[derive(Debug, Clone)]
pub struct Compiled {
    pub gen: Gen,
    target: Target,
    locale: Locale,
    /// Choice / Fixed values, already in the column's form.
    choices: Vec<Param>,
    /// Int / Sequence / DateTime (seconds) / Decimal (scaled) bounds, inclusive.
    lo: i128,
    hi: i128,
    step: i128,
    scale: u32,
    text_min: u32,
    text_max: u32,
    /// UUIDs of unique columns: a permutation of the low 62 bits.
    uuid_perm: Option<Perm>,
}

const SECS_PER_DAY: i64 = 86_400;

impl Compiled {
    pub fn new(gen: &Gen, target: &Target, locale: Locale, seed: u64) -> DbResult<Self> {
        let locale = if target.ascii_only {
            Locale::En
        } else {
            locale
        };
        let mut c = Compiled {
            gen: gen.clone(),
            target: target.clone(),
            locale,
            choices: Vec::new(),
            lo: 0,
            hi: 0,
            step: 1,
            scale: 0,
            text_min: 0,
            text_max: 0,
            uuid_perm: None,
        };
        match gen {
            Gen::Fixed { value } => c.choices = vec![c.convert(value)],
            Gen::Choice { values } => {
                if values.is_empty() {
                    return Err(DbError::query(trs!(DATAGEN_PICK_LIST_NEEDS_LEAST_ONE)));
                }
                c.choices = values.iter().map(|v| c.convert(v)).collect();
            }
            Gen::Int { min, max } => {
                let (lo, hi) = clamp_int(target, i128::from(*min), i128::from(*max));
                if lo > hi {
                    return Err(DbError::query(tr!(
                        DATAGEN_INTEGER_RANGE_MIN_MAX_EXCEEDS,
                        min,
                        max
                    )));
                }
                (c.lo, c.hi) = (lo, hi);
            }
            Gen::Sequence { start, step } => {
                if *step == 0 {
                    return Err(DbError::query(trs!(DATAGEN_SEQUENCE_STEP_CANT_0)));
                }
                c.lo = i128::from(start.unwrap_or(1));
                c.step = i128::from(*step);
                let (tmin, tmax) = clamp_int(target, i128::from(i64::MIN), i128::from(i64::MAX));
                c.hi = if c.step > 0 { tmax } else { tmin };
            }
            Gen::Decimal { min, max, scale } => {
                let s = scale
                    .or(target.scale)
                    .unwrap_or(if target.kind == Kind::Integer { 0 } else { 2 })
                    .min(12);
                c.scale = s;
                let f = 10f64.powi(s as i32);
                let mut lo = (min * f).ceil() as i128;
                let mut hi = (max * f).floor() as i128;
                if let Some(p) = target.precision {
                    let lim = 10i128.pow(p.min(30)) - 1;
                    lo = lo.max(-lim);
                    hi = hi.min(lim);
                }
                if target.kind == Kind::Integer {
                    let (a, b) = clamp_int(target, lo, hi);
                    (lo, hi) = (a, b);
                }
                if lo > hi {
                    return Err(DbError::query(tr!(
                        DATAGEN_DECIMAL_RANGE_MIN_MAX_EXCEEDS,
                        min,
                        max
                    )));
                }
                (c.lo, c.hi) = (lo, hi);
            }
            Gen::DateTime { min, max } => {
                let lo = parse_time_bound(min, target.time)?;
                let mut hi = parse_time_bound(max, target.time)?;
                // A date as the upper bound of a date-time column includes that whole day.
                if matches!(target.time, TimeKind::DateTime | TimeKind::DateTimeTz)
                    && max.trim().len() == 10
                {
                    hi += 86_399;
                }
                if lo > hi {
                    return Err(DbError::query(tr!(
                        DATAGEN_TIME_RANGE_MIN_MAX_REVERSED,
                        min,
                        max
                    )));
                }
                c.step = match target.time {
                    TimeKind::Date => SECS_PER_DAY as i128,
                    TimeKind::Year => 365 * SECS_PER_DAY as i128,
                    _ => 1,
                };
                // Counted in steps (days for dates).
                c.lo = i128::from(lo).div_euclid(c.step);
                c.hi = i128::from(hi).div_euclid(c.step);
            }
            Gen::Text { min, max } => {
                let mut hi = (*max).max(1);
                if let Some(m) = target.max_len {
                    hi = hi.min(m.max(1));
                }
                c.text_min = (*min).min(hi);
                c.text_max = hi;
            }
            Gen::Bytes { min, max } => {
                let mut hi = (*max).max(1);
                if let Some(m) = target.max_len {
                    hi = hi.min(m.max(1));
                }
                c.text_min = (*min).min(hi);
                c.text_max = hi;
            }
            Gen::Uuid => c.uuid_perm = Some(Perm::new(1u64 << 62, seed)),
            _ => {}
        }
        Ok(c)
    }

    pub fn target(&self) -> &Target {
        &self.target
    }

    pub fn locale(&self) -> Locale {
        self.locale
    }

    /// A value given as text (Fixed, Choice, foreign keys) in the column's form.
    pub fn convert(&self, v: &str) -> Param {
        convert_text(&self.target, v)
    }

    /// How many distinct values this generator makes; `None`: unbounded.
    pub fn capacity(&self) -> Option<u64> {
        let span = |lo: i128, hi: i128| -> u64 { (hi - lo + 1).clamp(0, u64::MAX as i128) as u64 };
        let names = |a: usize, b: usize| (a as u64).saturating_mul(b as u64);
        let zh = self.locale == Locale::Zh;
        Some(match &self.gen {
            Gen::Skip | Gen::Default | Gen::Null => 1,
            Gen::Fixed { .. } => 1,
            Gen::Choice { .. } => self.choices.len() as u64,
            Gen::Bool { .. } => 2,
            Gen::Int { .. } | Gen::Decimal { .. } | Gen::DateTime { .. } => span(self.lo, self.hi),
            Gen::Sequence { .. } => span(0, (self.hi - self.lo) / self.step),
            Gen::Name if zh => names(
                ZH_SURNAMES.len(),
                ZH_GIVEN.len() + ZH_GIVEN.len() * ZH_GIVEN.len(),
            ),
            Gen::Name => names(EN_FIRST.len(), EN_LAST.len()),
            Gen::FirstName if zh => (ZH_GIVEN.len() + ZH_GIVEN.len() * ZH_GIVEN.len()) as u64,
            Gen::FirstName => EN_FIRST.len() as u64,
            Gen::LastName if zh => ZH_SURNAMES.len() as u64,
            Gen::LastName => EN_LAST.len() as u64,
            Gen::City if zh => ZH_PROVINCE_CITY.len() as u64,
            Gen::City => EN_CITY_STATE.len() as u64,
            Gen::Company if zh => names(
                ZH_PROVINCE_CITY.len() * ZH_COMPANY_WORDS.len(),
                ZH_INDUSTRIES.len() * ZH_COMPANY_SUFFIXES.len(),
            ),
            Gen::Company => names(
                EN_COMPANY_WORDS.len() * EN_COMPANY_KINDS.len(),
                EN_COMPANY_SUFFIXES.len(),
            ),
            Gen::Phone if zh => ZH_PHONE_PREFIXES.len() as u64 * 100_000_000,
            Gen::Phone => 789 * 800 * 10_000,
            Gen::Ip => 1u64 << 32,
            Gen::Text { .. } => {
                // `#` and the index in base 36 at the end.
                let room = self.text_max.saturating_sub(1);
                if room >= 12 {
                    return None;
                }
                36u64.saturating_pow(room)
            }
            Gen::Bytes { .. } => {
                if self.text_max >= 8 {
                    return None;
                }
                256u64.saturating_pow(self.text_max)
            }
            Gen::Username | Gen::Email | Gen::Address | Gen::Url | Gen::Uuid | Gen::Json => {
                return None
            }
            Gen::Foreign => return None,
        })
    }

    /// A random value.
    pub fn random(&self, rng: &mut Rng) -> Param {
        if self.target.array {
            let n = 1 + rng.below(3);
            let items: Vec<String> = (0..n).map(|_| array_item(&self.value(None, rng))).collect();
            return Param::Text(format!("{{{}}}", items.join(",")));
        }
        self.value(None, rng)
    }

    /// The `k`-th distinct value (`k < capacity`); the rest of the value may be random.
    pub fn nth(&self, k: u64, rng: &mut Rng) -> Param {
        if self.target.array {
            return Param::Text(format!("{{{}}}", array_item(&self.value(Some(k), rng))));
        }
        self.value(Some(k), rng)
    }

    fn value(&self, k: Option<u64>, rng: &mut Rng) -> Param {
        let zh = self.locale == Locale::Zh;
        let t = &self.target;
        let text = |s: String| Param::Text(truncate(s, t.max_len));
        let pick_k = |n: usize, rng: &mut Rng| -> u64 {
            match k {
                Some(k) => k % n as u64,
                None => rng.below(n as u64),
            }
        };
        match &self.gen {
            Gen::Skip | Gen::Default | Gen::Null | Gen::Foreign => Param::Null,
            Gen::Fixed { .. } => self.choices[0].clone(),
            Gen::Choice { .. } => self.choices[pick_k(self.choices.len(), rng) as usize].clone(),
            Gen::Bool { ratio } => {
                let b = match k {
                    Some(k) => k == 0,
                    None => rng.chance(*ratio),
                };
                bool_param(t, b)
            }
            Gen::Int { .. } => {
                let v = match k {
                    Some(k) => self.lo + i128::from(k),
                    None => self.lo + i128::from(rng.below(span_u64(self.lo, self.hi))),
                };
                int_param(t, v)
            }
            Gen::Sequence { .. } => int_param(t, self.lo + i128::from(k.unwrap_or(0)) * self.step),
            Gen::Decimal { .. } => {
                let v = match k {
                    Some(k) => self.lo + i128::from(k),
                    None => self.lo + i128::from(rng.below(span_u64(self.lo, self.hi))),
                };
                match t.kind {
                    Kind::Integer => int_param(t, v),
                    Kind::Float => Param::Double(v as f64 / 10f64.powi(self.scale as i32)),
                    _ => Param::Text(scaled(v, self.scale)),
                }
            }
            Gen::DateTime { .. } => {
                let steps = match k {
                    Some(k) => self.lo + i128::from(k),
                    None => self.lo + i128::from(rng.below(span_u64(self.lo, self.hi))),
                };
                let secs = (steps * self.step) as i64;
                match t.time {
                    TimeKind::Year => Param::Int(civil(secs.div_euclid(SECS_PER_DAY)).0),
                    _ => Param::Text(format_time(secs, t.time)),
                }
            }
            Gen::Text { .. } => {
                let len =
                    rng.range_i64(i64::from(self.text_min), i64::from(self.text_max)) as usize;
                match k {
                    None => text(sentence(zh, len.max(1), rng)),
                    Some(k) => {
                        let tag = format!("#{}", base36(k));
                        let room = (self.text_max as usize).saturating_sub(tag.chars().count());
                        let body = if room == 0 {
                            String::new()
                        } else {
                            sentence(zh, len.min(room).max(1), rng)
                        };
                        let body: String = body.chars().take(room).collect();
                        Param::Text(format!("{body}{tag}"))
                    }
                }
            }
            Gen::Bytes { .. } => {
                let len =
                    rng.range_i64(i64::from(self.text_min), i64::from(self.text_max)) as usize;
                let mut b: Vec<u8> = (0..len.max(1)).map(|_| rng.next_u64() as u8).collect();
                if let Some(k) = k {
                    let kb = k.to_be_bytes();
                    let n = b.len().max(self.text_max.min(8) as usize);
                    b.resize(n, 0);
                    let take = n.min(8);
                    b[..take].copy_from_slice(&kb[8 - take..]);
                }
                Param::Bytes(b)
            }
            Gen::Json => {
                let id = match k {
                    Some(k) => k + 1,
                    None => rng.below(100_000) + 1,
                };
                let name = if zh {
                    zh_name(None, rng)
                } else {
                    en_name(None, rng)
                };
                let tags: Vec<String> = (0..rng.below(3) + 1)
                    .map(|_| {
                        let w = if zh {
                            *rng.pick(ZH_WORDS)
                        } else {
                            *rng.pick(EN_WORDS)
                        };
                        format!("\"{w}\"")
                    })
                    .collect();
                let score = rng.below(10_000) as f64 / 100.0;
                let active = rng.chance(0.7);
                Param::Text(format!(
                    "{{\"id\":{id},\"name\":\"{name}\",\"active\":{active},\"score\":{score},\"tags\":[{}]}}",
                    tags.join(",")
                ))
            }
            Gen::Name => text(if zh { zh_name(k, rng) } else { en_name(k, rng) }),
            Gen::FirstName => text(if zh {
                zh_given(k, rng)
            } else {
                EN_FIRST[pick_k(EN_FIRST.len(), rng) as usize].to_owned()
            }),
            Gen::LastName => text(if zh {
                ZH_SURNAMES[pick_k(ZH_SURNAMES.len(), rng) as usize].to_owned()
            } else {
                EN_LAST[pick_k(EN_LAST.len(), rng) as usize].to_owned()
            }),
            Gen::Username => text(username(zh, k, rng)),
            Gen::Email => {
                let user = match k {
                    // The index right before `@` keeps addresses apart.
                    Some(k) => format!("{}{}", login(zh, rng), k + 1),
                    None => username(zh, None, rng),
                };
                let domain = if zh {
                    rng.pick(EMAIL_DOMAINS_ZH)
                } else {
                    rng.pick(EMAIL_DOMAINS_EN)
                };
                text(format!("{user}@{domain}"))
            }
            Gen::Phone => {
                if zh {
                    let n = match k {
                        Some(k) => k,
                        None => rng.below(ZH_PHONE_PREFIXES.len() as u64 * 100_000_000),
                    };
                    let p = ZH_PHONE_PREFIXES[(n / 100_000_000) as usize];
                    text(format!("{p}{:08}", n % 100_000_000))
                } else {
                    let n = match k {
                        Some(k) => k,
                        None => rng.below(789 * 800 * 10_000),
                    };
                    let line = n % 10_000;
                    let exch = 200 + (n / 10_000) % 800;
                    let area = 201 + n / (10_000 * 800);
                    text(format!("+1-{area}-{exch}-{line:04}"))
                }
            }
            Gen::Address => {
                let num = match k {
                    Some(k) => k + 1,
                    None => rng.below(300) + 1,
                };
                text(if zh {
                    let (prov, city) = rng.pick(ZH_PROVINCE_CITY);
                    let place = if prov == city {
                        (*city).to_owned()
                    } else {
                        format!("{prov}{city}")
                    };
                    let room = if rng.chance(0.6) {
                        format!(
                            "{}栋{}室",
                            rng.below(30) + 1,
                            (rng.below(30) + 1) * 100 + rng.below(8) + 1
                        )
                    } else {
                        String::new()
                    };
                    format!(
                        "{place}{}{}{num}号{room}",
                        rng.pick(ZH_DISTRICTS),
                        rng.pick(ZH_STREETS)
                    )
                } else {
                    let (city, state) = rng.pick(EN_CITY_STATE);
                    format!(
                        "{num} {} {}, {city}, {state} {:05}",
                        rng.pick(EN_STREETS),
                        rng.pick(EN_STREET_SUFFIXES),
                        10_000 + rng.below(89_999)
                    )
                })
            }
            Gen::City => text(if zh {
                ZH_PROVINCE_CITY[pick_k(ZH_PROVINCE_CITY.len(), rng) as usize]
                    .1
                    .to_owned()
            } else {
                EN_CITY_STATE[pick_k(EN_CITY_STATE.len(), rng) as usize]
                    .0
                    .to_owned()
            }),
            Gen::Company => {
                let mut n = match k {
                    Some(k) => k,
                    None => rng.next_u64(),
                };
                let mut take = |len: usize| {
                    let i = (n % len as u64) as usize;
                    n /= len as u64;
                    i
                };
                text(if zh {
                    let city = ZH_PROVINCE_CITY[take(ZH_PROVINCE_CITY.len())].1;
                    let city = city.strip_suffix('市').unwrap_or(city);
                    let w = ZH_COMPANY_WORDS[take(ZH_COMPANY_WORDS.len())];
                    let ind = ZH_INDUSTRIES[take(ZH_INDUSTRIES.len())];
                    let suf = ZH_COMPANY_SUFFIXES[take(ZH_COMPANY_SUFFIXES.len())];
                    format!("{city}{w}{ind}{suf}")
                } else {
                    let w = EN_COMPANY_WORDS[take(EN_COMPANY_WORDS.len())];
                    let kind = EN_COMPANY_KINDS[take(EN_COMPANY_KINDS.len())];
                    let suf = EN_COMPANY_SUFFIXES[take(EN_COMPANY_SUFFIXES.len())];
                    format!("{w} {kind} {suf}")
                })
            }
            Gen::Url => {
                let id = match k {
                    Some(k) => k + 1,
                    None => rng.below(100_000) + 1,
                };
                text(format!(
                    "https://{}/{}/{id}",
                    rng.pick(URL_HOSTS),
                    rng.pick(URL_PATHS)
                ))
            }
            Gen::Ip => {
                let n = match k {
                    Some(k) => k as u32,
                    None => rng.next_u64() as u32,
                };
                let [a, b, c, d] = n.to_be_bytes();
                text(format!("{a}.{b}.{c}.{d}"))
            }
            Gen::Uuid => {
                let hi = (rng.next_u64() & 0xffff_ffff_ffff_0fff) | 0x0000_0000_0000_4000;
                let lo_bits = match (k, &self.uuid_perm) {
                    (Some(k), Some(p)) => p.at(k & ((1u64 << 62) - 1)),
                    _ => rng.next_u64() & ((1u64 << 62) - 1),
                };
                let lo = 0x8000_0000_0000_0000 | lo_bits;
                Param::Text(format!(
                    "{:08x}-{:04x}-{:04x}-{:04x}-{:012x}",
                    hi >> 32,
                    (hi >> 16) & 0xffff,
                    hi & 0xffff,
                    lo >> 48,
                    lo & 0xffff_ffff_ffff
                ))
            }
        }
    }
}

fn span_u64(lo: i128, hi: i128) -> u64 {
    (hi - lo + 1).clamp(1, u64::MAX as i128) as u64
}

fn clamp_int(t: &Target, lo: i128, hi: i128) -> (i128, i128) {
    let tmin = t.int_min.map_or(i128::from(i64::MIN), i128::from);
    let tmax = t.int_max.map_or(i128::from(i64::MAX), i128::from);
    (lo.max(tmin), hi.min(tmax))
}

fn int_param(t: &Target, v: i128) -> Param {
    match t.kind {
        Kind::Integer | Kind::Float | Kind::Decimal | Kind::Bool => {
            if let Ok(i) = i64::try_from(v) {
                Param::Int(i)
            } else {
                Param::Text(v.to_string())
            }
        }
        _ => Param::Text(v.to_string()),
    }
}

fn bool_param(t: &Target, b: bool) -> Param {
    if t.bool_as_int || t.kind == Kind::Integer {
        Param::Int(i64::from(b))
    } else {
        Param::Text(if b { "true" } else { "false" }.into())
    }
}

/// Text from the user or a referenced table, in the column's form.
pub fn convert_text(t: &Target, v: &str) -> Param {
    match t.kind {
        Kind::Integer => v
            .trim()
            .parse::<i64>()
            .map_or_else(|_| Param::Text(v.to_owned()), Param::Int),
        Kind::Float => v
            .trim()
            .parse::<f64>()
            .map_or_else(|_| Param::Text(v.to_owned()), Param::Double),
        Kind::Bool => match v.trim().to_ascii_lowercase().as_str() {
            "true" | "t" | "1" | "yes" | "y" | "是" => bool_param(t, true),
            "false" | "f" | "0" | "no" | "n" | "否" => bool_param(t, false),
            _ => Param::Text(v.to_owned()),
        },
        _ => Param::Text(v.to_owned()),
    }
}

/// `v / 10^scale` written out (`-1234`, 2 → `-12.34`).
fn scaled(v: i128, scale: u32) -> String {
    if scale == 0 {
        return v.to_string();
    }
    let neg = v < 0;
    let a = v.unsigned_abs();
    let f = 10u128.pow(scale);
    format!(
        "{}{}.{:0width$}",
        if neg { "-" } else { "" },
        a / f,
        a % f,
        width = scale as usize
    )
}

fn truncate(s: String, max: Option<u32>) -> String {
    match max {
        Some(m) if s.chars().count() > m as usize => s.chars().take(m as usize).collect(),
        _ => s,
    }
}

fn array_item(p: &Param) -> String {
    let s = p.as_text().unwrap_or_else(|| "NULL".into());
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
}

pub fn base36(mut n: u64) -> String {
    const D: &[u8] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    if n == 0 {
        return "0".into();
    }
    let mut out = Vec::new();
    while n > 0 {
        out.push(D[(n % 36) as usize]);
        n /= 36;
    }
    out.reverse();
    String::from_utf8(out).unwrap_or_default()
}

fn zh_given(k: Option<u64>, rng: &mut Rng) -> String {
    let g = ZH_GIVEN.len() as u64;
    let n = match k {
        Some(k) => k,
        None => {
            // Two characters more often than one, like real names.
            if rng.chance(0.3) {
                rng.below(g)
            } else {
                g + rng.below(g * g)
            }
        }
    };
    if n < g {
        ZH_GIVEN[n as usize].to_owned()
    } else {
        let r = n - g;
        format!(
            "{}{}",
            ZH_GIVEN[(r / g % g) as usize],
            ZH_GIVEN[(r % g) as usize]
        )
    }
}

fn zh_name(k: Option<u64>, rng: &mut Rng) -> String {
    let s = ZH_SURNAMES.len() as u64;
    match k {
        Some(k) => format!(
            "{}{}",
            ZH_SURNAMES[(k % s) as usize],
            zh_given(Some(k / s), rng)
        ),
        None => format!("{}{}", rng.pick(ZH_SURNAMES), zh_given(None, rng)),
    }
}

fn en_name(k: Option<u64>, rng: &mut Rng) -> String {
    let f = EN_FIRST.len() as u64;
    match k {
        Some(k) => format!(
            "{} {}",
            EN_FIRST[(k % f) as usize],
            EN_LAST[(k / f % EN_LAST.len() as u64) as usize]
        ),
        None => format!("{} {}", rng.pick(EN_FIRST), rng.pick(EN_LAST)),
    }
}

/// Letters only (so a number after it can be read back off).
fn login(zh: bool, rng: &mut Rng) -> String {
    let (a, b) = if zh {
        (*rng.pick(ZH_PINYIN), *rng.pick(ZH_PINYIN_GIVEN))
    } else {
        (*rng.pick(EN_FIRST), *rng.pick(EN_LAST))
    };
    let sep = if rng.chance(0.5) { "." } else { "" };
    if zh {
        format!("{b}{sep}{a}")
    } else {
        format!("{}{sep}{}", a.to_ascii_lowercase(), b.to_ascii_lowercase())
    }
}

fn username(zh: bool, k: Option<u64>, rng: &mut Rng) -> String {
    let base = login(zh, rng).replace('.', "_");
    match k {
        Some(k) => format!("{base}{}", k + 1),
        None if rng.chance(0.6) => format!("{base}{}", rng.below(1000)),
        None => base,
    }
}

/// Words up to `len` characters, ending like a sentence.
fn sentence(zh: bool, len: usize, rng: &mut Rng) -> String {
    let mut s = String::with_capacity(len * 3);
    let mut n = 0;
    if zh {
        while n < len {
            let w = *rng.pick(ZH_WORDS);
            s.push_str(w);
            n += w.chars().count();
            if n + 1 < len && rng.chance(0.15) {
                s.push('，');
                n += 1;
            }
        }
        let mut out: String = s.chars().take(len.saturating_sub(1).max(1)).collect();
        if len > 1 {
            out.push_str(rng.pick(ZH_PUNCT_END));
        }
        out
    } else {
        let mut first = true;
        while n < len {
            let w = *rng.pick(EN_WORDS);
            if !first {
                s.push(' ');
                n += 1;
            }
            if first {
                let mut c = w.chars();
                if let Some(f) = c.next() {
                    s.extend(f.to_uppercase());
                    s.push_str(c.as_str());
                }
            } else {
                s.push_str(w);
            }
            n += w.len();
            first = false;
        }
        let mut out: String = s.chars().take(len.saturating_sub(1).max(1)).collect();
        while out.ends_with(' ') {
            out.pop();
        }
        if len > 1 {
            out.push('.');
        }
        out
    }
}

// ---- Dates ---------------------------------------------------------------------------------

/// Days since 1970-01-01 → (year, month, day). Howard Hinnant's algorithm.
pub fn civil(days: i64) -> (i64, u32, u32) {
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

pub fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let m = i64::from(m);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + i64::from(d) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// `YYYY-MM-DD[ HH:MM[:SS]]`, `YYYY`, or `HH:MM[:SS]` → seconds since 1970 (time of day for
/// time columns).
pub fn parse_time_bound(s: &str, kind: TimeKind) -> DbResult<i64> {
    let s = s.trim();
    let bad = || {
        DbError::query(tr!(DATAGEN_CANT_READ_TIME_S, s))
            .with_hint(trs!(DATAGEN_WRITE_2024_01_31_2024_01))
    };
    let hms = |t: &str| -> Option<i64> {
        let mut it = t.split(':');
        let h: i64 = it.next()?.trim().parse().ok()?;
        let m: i64 = it.next().map_or(Some(0), |x| x.trim().parse().ok())?;
        let sec: f64 = it.next().map_or(Some(0.0), |x| x.trim().parse().ok())?;
        (h < 24 && m < 60 && sec < 61.0).then_some(h * 3600 + m * 60 + sec as i64)
    };
    if kind == TimeKind::Time && !s.contains('-') {
        return hms(s).ok_or_else(bad);
    }
    if s.len() == 4 && s.chars().all(|c| c.is_ascii_digit()) {
        let y: i64 = s.parse().map_err(|_| bad())?;
        return Ok(days_from_civil(y, 1, 1) * SECS_PER_DAY);
    }
    let (date, time) = match s.split_once([' ', 'T']) {
        Some((d, t)) => (d, Some(t)),
        None => (s, None),
    };
    let mut it = date.split('-');
    let y: i64 = it.next().and_then(|x| x.parse().ok()).ok_or_else(bad)?;
    let m: u32 = it.next().and_then(|x| x.parse().ok()).ok_or_else(bad)?;
    let d: u32 = it.next().and_then(|x| x.parse().ok()).ok_or_else(bad)?;
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return Err(bad());
    }
    let secs = match time {
        Some(t) => hms(t.trim_end_matches('Z')).ok_or_else(bad)?,
        None => 0,
    };
    let day = days_from_civil(y, m, d);
    Ok(if kind == TimeKind::Time {
        secs
    } else {
        day * SECS_PER_DAY + secs
    })
}

pub fn format_time(secs: i64, kind: TimeKind) -> String {
    let day = secs.div_euclid(SECS_PER_DAY);
    let tod = secs.rem_euclid(SECS_PER_DAY);
    let (y, m, d) = civil(day);
    let (h, mi, s) = (tod / 3600, tod / 60 % 60, tod % 60);
    match kind {
        TimeKind::Date => format!("{y:04}-{m:02}-{d:02}"),
        TimeKind::DateTime => format!("{y:04}-{m:02}-{d:02} {h:02}:{mi:02}:{s:02}"),
        TimeKind::DateTimeTz => format!("{y:04}-{m:02}-{d:02} {h:02}:{mi:02}:{s:02}+00"),
        TimeKind::Time => format!("{h:02}:{mi:02}:{s:02}"),
        TimeKind::Year => format!("{y:04}"),
    }
}

/// Today (UTC) as `YYYY-MM-DD`, for default ranges.
pub fn today() -> (i64, String) {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    (secs, format_time(secs, TimeKind::Date))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    fn target(kind: Kind) -> Target {
        Target {
            kind,
            ..Default::default()
        }
    }

    fn text(p: &Param) -> String {
        p.as_text().unwrap_or_else(|| "NULL".into())
    }

    #[test]
    fn dates_round_trip() {
        for days in [-1_000_000i64, -1, 0, 1, 18_000, 20_000, 2_000_000] {
            let (y, m, d) = civil(days);
            assert_eq!(days_from_civil(y, m, d), days);
        }
        assert_eq!(civil(0), (1970, 1, 1));
        assert_eq!(
            parse_time_bound("2024-02-29 12:30:05", TimeKind::DateTime).unwrap(),
            days_from_civil(2024, 2, 29) * 86_400 + 12 * 3600 + 30 * 60 + 5
        );
        assert_eq!(
            parse_time_bound("08:30", TimeKind::Time).unwrap(),
            8 * 3600 + 1800
        );
        assert!(parse_time_bound("2024-13-01", TimeKind::Date).is_err());
        assert_eq!(
            format_time(0, TimeKind::DateTimeTz),
            "1970-01-01 00:00:00+00"
        );
    }

    #[test]
    fn ints_stay_in_the_type_and_the_range() {
        let mut t = target(Kind::Integer);
        t.int_min = Some(-128);
        t.int_max = Some(127);
        let c = Compiled::new(
            &Gen::Int {
                min: -1000,
                max: 1000,
            },
            &t,
            Locale::Zh,
            1,
        )
        .unwrap();
        assert_eq!(c.capacity(), Some(256));
        let mut rng = Rng::new(1);
        for _ in 0..1000 {
            match c.random(&mut rng) {
                Param::Int(i) => assert!((-128..=127).contains(&i)),
                p => panic!("{p:?}"),
            }
        }
        assert!(Compiled::new(&Gen::Int { min: 200, max: 300 }, &t, Locale::Zh, 1).is_err());
    }

    #[test]
    fn decimals_respect_precision_and_scale() {
        let mut t = target(Kind::Decimal);
        t.precision = Some(5);
        t.scale = Some(2);
        let c = Compiled::new(
            &Gen::Decimal {
                min: 0.0,
                max: 1_000_000.0,
                scale: None,
            },
            &t,
            Locale::Zh,
            1,
        )
        .unwrap();
        let mut rng = Rng::new(3);
        for _ in 0..500 {
            let s = text(&c.random(&mut rng));
            let (a, b) = s.split_once('.').unwrap();
            assert_eq!(b.len(), 2, "{s}");
            assert!(a.len() <= 3, "{s}");
        }
        assert_eq!(scaled(-1234, 2), "-12.34");
        assert_eq!(scaled(5, 3), "0.005");
    }

    #[test]
    fn strings_fit_the_column() {
        let mut t = target(Kind::String);
        t.max_len = Some(6);
        let mut rng = Rng::new(9);
        for g in [
            Gen::Name,
            Gen::Email,
            Gen::Address,
            Gen::Company,
            Gen::Text { min: 1, max: 100 },
        ] {
            let c = Compiled::new(&g, &t, Locale::Zh, 1).unwrap();
            for _ in 0..200 {
                assert!(text(&c.random(&mut rng)).chars().count() <= 6);
            }
        }
    }

    #[test]
    fn nth_values_are_distinct() {
        let t = target(Kind::String);
        let mut rng = Rng::new(5);
        for (g, n) in [
            (Gen::Name, 5000u64),
            (Gen::Email, 5000),
            (Gen::Phone, 5000),
            (Gen::Address, 5000),
            (Gen::Company, 2000),
            (Gen::Url, 5000),
            (Gen::Ip, 5000),
            (Gen::Uuid, 5000),
            (Gen::Username, 5000),
            (Gen::Text { min: 3, max: 10 }, 5000),
        ] {
            for locale in [Locale::Zh, Locale::En] {
                let c = Compiled::new(&g, &t, locale, 7).unwrap();
                let n = c.capacity().map_or(n, |cap| cap.min(n));
                let mut seen = HashSet::new();
                for k in 0..n {
                    assert!(
                        seen.insert(text(&c.nth(k, &mut rng))),
                        "{g:?} {locale:?} repeats at {k}"
                    );
                }
            }
        }
    }

    #[test]
    fn chinese_and_english() {
        let t = target(Kind::String);
        let mut rng = Rng::new(11);
        let zh = Compiled::new(&Gen::Phone, &t, Locale::Zh, 1).unwrap();
        let p = text(&zh.random(&mut rng));
        assert_eq!(p.len(), 11);
        assert!(p.starts_with('1'));
        let name = text(
            &Compiled::new(&Gen::Name, &t, Locale::Zh, 1)
                .unwrap()
                .random(&mut rng),
        );
        assert!(name.chars().all(|c| !c.is_ascii()), "{name}");
        let en = text(
            &Compiled::new(&Gen::Name, &t, Locale::En, 1)
                .unwrap()
                .random(&mut rng),
        );
        assert!(en.contains(' ') && en.is_ascii(), "{en}");
        // A latin1 column gets English text whatever the locale.
        let mut latin = t.clone();
        latin.ascii_only = true;
        let s = text(
            &Compiled::new(&Gen::Address, &latin, Locale::Zh, 1)
                .unwrap()
                .random(&mut rng),
        );
        assert!(s.is_ascii(), "{s}");
    }

    #[test]
    fn values_take_the_column_form() {
        let mut t = target(Kind::Bool);
        let c = Compiled::new(&Gen::Bool { ratio: 1.0 }, &t, Locale::Zh, 1).unwrap();
        let mut rng = Rng::new(1);
        assert_eq!(c.random(&mut rng), Param::Text("true".into()));
        t.bool_as_int = true;
        let c = Compiled::new(&Gen::Bool { ratio: 0.0 }, &t, Locale::Zh, 1).unwrap();
        assert_eq!(c.random(&mut rng), Param::Int(0));
        let mut d = target(Kind::DateTime);
        d.time = TimeKind::Date;
        let c = Compiled::new(
            &Gen::DateTime {
                min: "2024-01-01".into(),
                max: "2024-01-03".into(),
            },
            &d,
            Locale::Zh,
            1,
        )
        .unwrap();
        assert_eq!(c.capacity(), Some(3));
        let got: HashSet<String> = (0..3).map(|k| text(&c.nth(k, &mut rng))).collect();
        assert_eq!(got.len(), 3);
        assert!(got.contains("2024-01-02"));
        let mut arr = target(Kind::String);
        arr.array = true;
        let s = text(
            &Compiled::new(
                &Gen::Choice {
                    values: vec!["a\"b".into()],
                },
                &arr,
                Locale::Zh,
                1,
            )
            .unwrap()
            .random(&mut rng),
        );
        assert!(s.starts_with("{\"a\\\"b\""), "{s}");
    }
}
