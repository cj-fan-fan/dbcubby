//! Generating MongoDB documents from a template.
//!
//! The template is JSON; values stay as written except generator placeholders:
//! - a string `"{{name}}"`, `"{{int 18 70}}"`, `"{{choice a|b|c}}"`, `"{{date 2024-01-01 2025-12-31}}"`,
//!   with an optional `null=0.1` (share of nulls) at the end;
//! - an array generator `{"$array": [1, 5], "of": <template>}` (1 to 5 elements);
//! - nested objects are templates themselves.
//!
//! [`infer`] samples the collection and writes such a template. Documents are inserted in
//! batches (`insertMany`); without an `_id` in the template the ids are made here as
//! `<start time><random><counter>`, all in one range, so a stop or an error can delete exactly
//! the documents of this run.

use std::collections::BTreeMap;
use std::time::Instant;

use mongodb::bson::{doc, oid::ObjectId, Bson, Document};
use mongodb::Client;
use serde::Deserialize;
use serde_json::{Map, Value};

use super::checks::ColumnCheck;
use super::gen::{Compiled, Gen, Kind, Locale, Target, TimeKind};
use super::plan::{suggest, ColumnPlan};
use super::rng::{hash_str, mix, Rng};
use crate::drivers::mongodb::map_err;
use crate::edit::Param;
use crate::error::{DbError, DbResult};
use crate::transfer::job::{self, Job, Summary};

pub const MAX_DOCS: u64 = 10_000_000;

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MongoRequest {
    pub database: String,
    pub collection: String,
    pub template: String,
    pub count: u64,
    #[serde(default)]
    pub locale: Locale,
    #[serde(default)]
    pub seed: Option<u64>,
    #[serde(default)]
    pub batch_size: Option<u32>,
    /// Delete what this run inserted when it is stopped or fails (default true).
    #[serde(default = "yes")]
    pub rollback: bool,
}

fn yes() -> bool {
    true
}

enum Node {
    Literal(Bson),
    Value {
        gen: Box<Compiled>,
        /// BSON form of the generator's values.
        bson: As,
        null: f64,
    },
    Sequence {
        next: i64,
        step: i64,
    },
    ObjectId,
    Date {
        lo: i64,
        hi: i64,
        null: f64,
    },
    Doc(Vec<(String, Node)>),
    Array {
        min: u64,
        max: u64,
        of: Box<Node>,
    },
}

#[derive(Clone, Copy)]
enum As {
    Int,
    Long,
    Double,
    String,
    Bool,
}

/// A compiled template.
pub struct Template {
    root: Vec<(String, Node)>,
    has_id: bool,
}

fn bad(msg: impl Into<String>) -> DbError {
    DbError::query(msg.into()).with_hint(trs!(DATAGEN_WRITE_GENERATORS_TYPE_ARGS_E))
}

impl Template {
    pub fn parse(text: &str, locale: Locale, seed: u64) -> DbResult<Self> {
        let v: Value = serde_json::from_str(text)
            .map_err(|e| bad(tr!(DATAGEN_TEMPLATE_ISNT_VALID_JSON_E, e)))?;
        let Value::Object(map) = v else {
            return Err(bad(trs!(DATAGEN_TEMPLATE_MUST_JSON_OBJECT)));
        };
        let has_id = map.contains_key("_id");
        Ok(Template {
            root: compile_doc(&map, locale, seed, "")?,
            has_id,
        })
    }

    pub fn make(&mut self, rng: &mut Rng) -> Document {
        make_doc(&mut self.root, rng)
    }
}

fn compile_doc(
    map: &Map<String, Value>,
    locale: Locale,
    seed: u64,
    path: &str,
) -> DbResult<Vec<(String, Node)>> {
    map.iter()
        .map(|(k, v)| {
            let p = format!("{path}.{k}");
            Ok((k.clone(), compile(v, locale, seed, &p)?))
        })
        .collect()
}

fn compile(v: &Value, locale: Locale, seed: u64, path: &str) -> DbResult<Node> {
    match v {
        Value::String(s) if s.trim_start().starts_with("{{") && s.trim_end().ends_with("}}") => {
            let inner = s.trim().trim_start_matches("{{").trim_end_matches("}}");
            placeholder(inner, locale, mix(seed ^ hash_str(path))).map_err(|e| {
                bad(tr!(
                    DATAGEN_PATH_MESSAGE,
                    path = path.trim_start_matches('.'),
                    message = e.message
                ))
            })
        }
        Value::Object(m) if m.contains_key("$array") => {
            let (min, max) = match m.get("$array") {
                Some(Value::Array(a)) if a.len() == 2 => {
                    (a[0].as_u64().unwrap_or(0), a[1].as_u64().unwrap_or(0))
                }
                Some(Value::Number(n)) => (n.as_u64().unwrap_or(0), n.as_u64().unwrap_or(0)),
                _ => {
                    return Err(bad(tr!(
                        DATAGEN_PATH_WRITE_ARRAY_MIN_MAX,
                        path = path.trim_start_matches('.')
                    )))
                }
            };
            let of = m.get("of").cloned().unwrap_or(Value::Null);
            Ok(Node::Array {
                min: min.min(max),
                max: max.max(min).min(10_000),
                of: Box::new(compile(&of, locale, seed, &format!("{path}[]"))?),
            })
        }
        Value::Object(m) if !m.keys().any(|k| k.starts_with('$')) => {
            Ok(Node::Doc(compile_doc(m, locale, seed, path)?))
        }
        other => {
            // Extended JSON literals ({"$date": …}, {"$oid": …}) and plain values.
            let b = Bson::try_from(other.clone())
                .map_err(|e| bad(tr!(DATAGEN_PATH_E, path = path.trim_start_matches('.'), e)))?;
            Ok(Node::Literal(b))
        }
    }
}

/// `name`, `int 1 100 null=0.1`, `choice a|b|c`…
fn placeholder(inner: &str, locale: Locale, seed: u64) -> DbResult<Node> {
    let mut parts: Vec<&str> = inner.split_whitespace().collect();
    let mut null = 0.0;
    parts.retain(|p| match p.strip_prefix("null=") {
        Some(r) => {
            null = r.parse::<f64>().unwrap_or(0.0).clamp(0.0, 1.0);
            false
        }
        None => true,
    });
    let Some((&kind, args)) = parts.split_first() else {
        return Err(DbError::query(trs!(DATAGEN_EMPTY_GENERATOR)));
    };
    let num = |i: usize, d: f64| -> f64 { args.get(i).and_then(|a| a.parse().ok()).unwrap_or(d) };
    let target = |kind| Target {
        kind,
        ..Default::default()
    };
    let value = |gen: Gen, t: Target, bson: As| -> DbResult<Node> {
        Ok(Node::Value {
            gen: Box::new(Compiled::new(&gen, &t, locale, seed)?),
            bson,
            null,
        })
    };
    match kind.to_ascii_lowercase().as_str() {
        "objectid" | "oid" => Ok(Node::ObjectId),
        "seq" | "sequence" => Ok(Node::Sequence {
            next: num(0, 1.0) as i64,
            step: (num(1, 1.0) as i64).max(1),
        }),
        "int" | "long" => {
            let lo = num(0, 1.0) as i64;
            let hi = num(1, 1000.0) as i64;
            let wide = kind.eq_ignore_ascii_case("long")
                || lo < i64::from(i32::MIN)
                || hi > i64::from(i32::MAX);
            value(
                Gen::Int {
                    min: lo,
                    max: hi.max(lo),
                },
                target(Kind::Integer),
                if wide { As::Long } else { As::Int },
            )
        }
        "double" | "decimal" | "number" => value(
            Gen::Decimal {
                min: num(0, 0.0),
                max: num(1, 1000.0),
                scale: Some(num(2, 2.0) as u32),
            },
            target(Kind::Float),
            As::Double,
        ),
        "bool" | "boolean" => value(
            Gen::Bool { ratio: num(0, 0.5) },
            target(Kind::Bool),
            As::Bool,
        ),
        "date" => {
            let (now, _) = super::gen::today();
            let lo = match args.first() {
                Some(a) => super::gen::parse_time_bound(a, TimeKind::DateTime)?,
                None => now - 2 * 365 * 86_400,
            };
            let hi = match args.get(1) {
                Some(a) => {
                    super::gen::parse_time_bound(a, TimeKind::DateTime)?
                        + if a.len() <= 10 { 86_399 } else { 0 }
                }
                None => now,
            };
            Ok(Node::Date {
                lo: lo.min(hi) * 1000,
                hi: hi.max(lo) * 1000,
                null,
            })
        }
        "choice" | "enum" => {
            let values: Vec<String> = args.join(" ").split('|').map(str::to_owned).collect();
            value(Gen::Choice { values }, target(Kind::String), As::String)
        }
        "text" | "string" => value(
            Gen::Text {
                min: num(0, 5.0) as u32,
                max: num(1, 40.0) as u32,
            },
            target(Kind::String),
            As::String,
        ),
        "fixed" => value(
            Gen::Fixed {
                value: args.join(" "),
            },
            target(Kind::String),
            As::String,
        ),
        other => {
            let gen = match other {
                "name" => Gen::Name,
                "firstname" => Gen::FirstName,
                "lastname" => Gen::LastName,
                "username" => Gen::Username,
                "email" => Gen::Email,
                "phone" => Gen::Phone,
                "address" => Gen::Address,
                "city" => Gen::City,
                "company" => Gen::Company,
                "url" => Gen::Url,
                "ip" => Gen::Ip,
                "uuid" => Gen::Uuid,
                "word" => Gen::Text { min: 2, max: 8 },
                _ => return Err(DbError::query(tr!(DATAGEN_UNKNOWN_GENERATOR_KIND, kind))),
            };
            value(gen, target(Kind::String), As::String)
        }
    }
}

fn make_doc(nodes: &mut [(String, Node)], rng: &mut Rng) -> Document {
    let mut d = Document::new();
    for (k, n) in nodes.iter_mut() {
        d.insert(k.clone(), make(n, rng));
    }
    d
}

fn make(n: &mut Node, rng: &mut Rng) -> Bson {
    match n {
        Node::Literal(b) => b.clone(),
        Node::ObjectId => Bson::ObjectId(ObjectId::new()),
        Node::Sequence { next, step } => {
            let v = *next;
            *next = next.saturating_add(*step);
            if i32::try_from(v).is_ok() {
                Bson::Int32(v as i32)
            } else {
                Bson::Int64(v)
            }
        }
        Node::Date { lo, hi, null } => {
            if *null > 0.0 && rng.chance(*null) {
                return Bson::Null;
            }
            let ms = rng.range_i64(*lo, *hi);
            Bson::DateTime(mongodb::bson::DateTime::from_millis(ms))
        }
        Node::Value { gen, bson, null } => {
            if *null > 0.0 && rng.chance(*null) {
                return Bson::Null;
            }
            match (gen.random(rng), *bson) {
                (Param::Null, _) => Bson::Null,
                (Param::Int(i), As::Int) => i32::try_from(i).map_or(Bson::Int64(i), Bson::Int32),
                (Param::Int(i), As::Long) => Bson::Int64(i),
                (Param::Int(i), As::Bool) => Bson::Boolean(i != 0),
                (Param::Int(i), _) => Bson::Int64(i),
                (Param::Double(f), _) => Bson::Double(f),
                (Param::Text(s), As::Bool) => Bson::Boolean(s == "true"),
                (Param::Text(s), As::Double) => s.parse().map_or(Bson::String(s), Bson::Double),
                (Param::Text(s), _) => Bson::String(s),
                (p, _) => Bson::String(p.as_text().unwrap_or_default()),
            }
        }
        Node::Doc(nodes) => Bson::Document(make_doc(nodes, rng)),
        Node::Array { min, max, of } => {
            let len = rng.range_i64(*min as i64, *max as i64).max(0) as u64;
            Bson::Array((0..len).map(|_| make(of, rng)).collect())
        }
    }
}

/// A few documents from the template, as relaxed Extended JSON (preview).
pub fn preview(req: &MongoRequest, n: usize) -> DbResult<Vec<String>> {
    let seed = req.seed.unwrap_or(1);
    let mut t = Template::parse(&req.template, req.locale, seed)?;
    let mut rng = Rng::new(seed);
    let mut ids = IdMaker::new(seed);
    Ok((0..n.min(req.count.max(1) as usize))
        .map(|_| {
            let mut d = t.make(&mut rng);
            if !t.has_id {
                let mut with_id = doc! {"_id": ids.next()};
                with_id.extend(std::mem::take(&mut d));
                d = with_id;
            }
            Bson::Document(d).into_relaxed_extjson().to_string()
        })
        .collect())
}

/// `_id`s of one run: the same time and random part, a counter — one contiguous range.
struct IdMaker {
    prefix: [u8; 9],
    counter: u32,
}

impl IdMaker {
    fn new(seed: u64) -> Self {
        // Two runs in the same second (even with the same seed) must not share the range.
        static RUNS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default();
        let secs = now.as_secs() as u32;
        let run = RUNS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let r = mix(seed
            ^ mix(now.as_nanos() as u64)
            ^ (std::process::id() as u64) << 32
            ^ mix(run + 1))
        .to_be_bytes();
        let mut prefix = [0u8; 9];
        prefix[..4].copy_from_slice(&secs.to_be_bytes());
        prefix[4..].copy_from_slice(&r[..5]);
        IdMaker { prefix, counter: 0 }
    }

    fn at(&self, counter: u32) -> ObjectId {
        let mut b = [0u8; 12];
        b[..9].copy_from_slice(&self.prefix);
        b[9..].copy_from_slice(&counter.to_be_bytes()[1..]);
        ObjectId::from_bytes(b)
    }

    fn next(&mut self) -> ObjectId {
        let id = self.at(self.counter);
        self.counter += 1;
        id
    }
}

pub async fn run(
    client: Client,
    req: &MongoRequest,
    job: &std::sync::Arc<Job>,
) -> DbResult<Summary> {
    let started = Instant::now();
    if req.count > MAX_DOCS {
        return Err(DbError::query(trs!(DATAGEN_MOST_10_MILLION_DOCUMENTS_CAN)));
    }
    let seed = req.seed.unwrap_or_else(super::sql::random_seed);
    let mut template = Template::parse(&req.template, req.locale, seed)?;
    let coll = client
        .database(&req.database)
        .collection::<Document>(&req.collection);
    let batch = req.batch_size.unwrap_or(1_000).clamp(1, 100_000) as u64;
    job.update(true, |p| {
        p.stage = tr!(DATAGEN_GENERATING_COLLECTION, collection = req.collection);
        p.total_rows = Some(req.count);
    });
    let mut ids = IdMaker::new(seed);
    let first = ids.at(0);
    let mut rng = Rng::new(seed);
    let mut done = 0u64;
    let result: DbResult<()> = async {
        while done < req.count {
            job.check()?;
            let n = (req.count - done).min(batch);
            let mut docs = Vec::with_capacity(n as usize);
            for _ in 0..n {
                let mut d = template.make(&mut rng);
                if !template.has_id {
                    let mut with_id = doc! {"_id": ids.next()};
                    with_id.extend(std::mem::take(&mut d));
                    d = with_id;
                }
                docs.push(d);
            }
            let r = tokio::select! {
                r = coll.insert_many(docs) => r,
                _ = job.cancelled() => return Err(job::cancelled()),
            };
            match r {
                Ok(r) => done += r.inserted_ids.len() as u64,
                Err(e) => {
                    if let mongodb::error::ErrorKind::InsertMany(m) = e.kind.as_ref() {
                        let at = m
                            .write_errors
                            .iter()
                            .flatten()
                            .map(|w| w.index)
                            .min()
                            .unwrap_or(0);
                        done += at as u64;
                        return Err(DbError::query(tr!(
                            DATAGEN_DOCUMENT_NUMBER_FAILED_INSERT_MESSAGE,
                            number = done + 1,
                            message = map_err(e).message
                        )));
                    }
                    return Err(map_err(e));
                }
            }
            job.update(false, |p| p.rows = done);
        }
        Ok(())
    }
    .await;
    if let Err(e) = result {
        if req.rollback && !template.has_id && done > 0 {
            // Also after a stop: the last batch may have been written.
            let last = ids.at(ids.counter.saturating_sub(1));
            let filter = doc! {"_id": {"$gte": first, "$lte": last}};
            let removed = coll
                .delete_many(filter)
                .await
                .map(|r| r.deleted_count)
                .unwrap_or(0);
            let note = tr!(
                DATAGEN_DELETED_REMOVED_INSERTED_TIME,
                removed = job::count(removed)
            );
            if job::is_cancel(&e) {
                let mut c = job::cancelled();
                c.message = tr!(DATAGEN_STOPPED_NOTE, note);
                return Err(c);
            }
            return Err(e.with_hint(note));
        }
        return Err(e);
    }
    job.update(true, |p| p.rows = done);
    Ok(Summary {
        affected: None,
        before: None,
        rows: done,
        skipped: 0,
        partly: 0,
        failed: 0,
        lost: 0,
        elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
        files: Vec::new(),
        notes: vec![
            tr!(
                DATAGEN_COLLECTION_DONE,
                collection = req.collection,
                done = job::count(done)
            ),
            tr!(DATAGEN_SEED_SEED_SAME_SEED_TEMPLATE, seed),
        ],
    })
}

// ---- Inferring a template from sampled documents ------------------------------------------

#[derive(Default)]
struct Field {
    seen: u64,
    nulls: u64,
    ints: u64,
    longs: u64,
    doubles: u64,
    strings: u64,
    bools: u64,
    trues: u64,
    dates: u64,
    oids: u64,
    docs: u64,
    arrays: u64,
    other: u64,
    min: f64,
    max: f64,
    date_min: i64,
    date_max: i64,
    distinct: BTreeMap<String, u64>,
    str_len_max: usize,
    sub: Option<Box<Stats>>,
    arr_min: u64,
    arr_max: u64,
    items: Option<Box<Field>>,
}

#[derive(Default)]
struct Stats {
    docs: u64,
    fields: Vec<(String, Field)>,
}

impl Stats {
    fn add(&mut self, d: &Document) {
        self.docs += 1;
        for (k, v) in d {
            let i = match self.fields.iter().position(|(n, _)| n == k) {
                Some(i) => i,
                None => {
                    self.fields.push((k.clone(), Field::default()));
                    self.fields.len() - 1
                }
            };
            self.fields[i].1.add(v);
        }
    }
}

impl Field {
    fn add(&mut self, v: &Bson) {
        self.seen += 1;
        let num = |f: &mut Field, x: f64| {
            if f.ints + f.longs + f.doubles == 1 {
                (f.min, f.max) = (x, x);
            } else {
                f.min = f.min.min(x);
                f.max = f.max.max(x);
            }
        };
        match v {
            Bson::Null | Bson::Undefined => self.nulls += 1,
            Bson::Int32(i) => {
                self.ints += 1;
                num(self, f64::from(*i));
            }
            Bson::Int64(i) => {
                self.longs += 1;
                num(self, *i as f64);
            }
            Bson::Double(x) => {
                self.doubles += 1;
                num(self, *x);
            }
            Bson::Decimal128(d) => {
                self.doubles += 1;
                num(self, d.to_string().parse().unwrap_or(0.0));
            }
            Bson::String(s) => {
                self.strings += 1;
                self.str_len_max = self.str_len_max.max(s.chars().count());
                if self.distinct.len() <= 20 {
                    *self.distinct.entry(s.clone()).or_default() += 1;
                }
            }
            Bson::Boolean(b) => {
                self.bools += 1;
                self.trues += u64::from(*b);
            }
            Bson::DateTime(d) => {
                let ms = d.timestamp_millis();
                if self.dates == 0 {
                    (self.date_min, self.date_max) = (ms, ms);
                }
                self.dates += 1;
                self.date_min = self.date_min.min(ms);
                self.date_max = self.date_max.max(ms);
            }
            Bson::ObjectId(_) => self.oids += 1,
            Bson::Document(d) => {
                self.docs += 1;
                self.sub.get_or_insert_with(Default::default).add(d);
            }
            Bson::Array(a) => {
                let n = a.len() as u64;
                if self.arrays == 0 {
                    (self.arr_min, self.arr_max) = (n, n);
                }
                self.arrays += 1;
                self.arr_min = self.arr_min.min(n);
                self.arr_max = self.arr_max.max(n);
                let items = self.items.get_or_insert_with(Default::default);
                for x in a.iter().take(50) {
                    items.add(x);
                }
            }
            _ => self.other += 1,
        }
    }

    /// The template value for this field.
    fn template(&self, name: &str, total: u64, locale: Locale) -> Value {
        let absent = total.saturating_sub(self.seen) + self.nulls;
        let null = if total > 0 && absent > 0 {
            format!(" null={:.2}", absent as f64 / total as f64)
        } else {
            String::new()
        };
        let counts = [
            (self.strings, "s"),
            (self.ints + self.longs + self.doubles, "n"),
            (self.bools, "b"),
            (self.dates, "d"),
            (self.oids, "o"),
            (self.docs, "doc"),
            (self.arrays, "a"),
        ];
        let Some(&(c, kind)) = counts.iter().max_by_key(|(c, _)| *c) else {
            return Value::Null;
        };
        if c == 0 {
            return Value::Null;
        }
        let ph = |s: String| Value::String(format!("{{{{{s}{null}}}}}"));
        match kind {
            "o" => ph("objectId".into()),
            "b" => ph(format!(
                "bool {:.2}",
                self.trues as f64 / self.bools.max(1) as f64
            )),
            "d" => {
                let f = |ms: i64| {
                    super::gen::format_time(ms.div_euclid(1000), TimeKind::DateTime)
                        .replace(' ', "T")
                };
                // Sampled documents written at the same moment (an import) say little about
                // the range: then the two years before the latest one.
                let lo = if self.date_max - self.date_min < 86_400_000 {
                    self.date_max - 2 * 365 * 86_400_000
                } else {
                    self.date_min
                };
                ph(format!("date {} {}", f(lo), f(self.date_max)))
            }
            "n" => {
                if self.doubles > 0 {
                    ph(format!("double {} {} 2", self.min.floor(), self.max.ceil()))
                } else {
                    let k = if self.longs > 0 { "long" } else { "int" };
                    ph(format!("{k} {} {}", self.min as i64, self.max as i64))
                }
            }
            "doc" => match &self.sub {
                Some(s) => s.template(locale),
                None => Value::Object(Map::new()),
            },
            "a" => {
                let of = match &self.items {
                    Some(f) => f.template(name, f.seen, locale),
                    None => Value::String("{{word}}".into()),
                };
                serde_json::json!({"$array": [self.arr_min, self.arr_max.max(self.arr_min)], "of": of})
            }
            _ => {
                // Few distinct values over many documents: an enum.
                if self.distinct.len() <= 10
                    && self.strings >= 20
                    && self.distinct.len() * 3 <= self.strings as usize
                {
                    let vals: Vec<&str> = self
                        .distinct
                        .keys()
                        .map(String::as_str)
                        .filter(|v| !v.contains('|'))
                        .collect();
                    if !vals.is_empty() {
                        return ph(format!("choice {}", vals.join("|")));
                    }
                }
                let col = ColumnPlan {
                    name: name.to_owned(),
                    type_text: "string".into(),
                    nullable: true,
                    target: Target {
                        kind: Kind::String,
                        ..Default::default()
                    },
                    primary_key: false,
                    unique: false,
                    references: None,
                    auto: None,
                    generated: false,
                    default: None,
                    values: Vec::new(),
                    check: None,
                    suggested: Gen::Null,
                    suggested_null: 0.0,
                };
                ph(
                    match suggest(&col, &ColumnCheck::default(), false, false, locale) {
                        Gen::Name => "name".into(),
                        Gen::FirstName => "firstName".into(),
                        Gen::LastName => "lastName".into(),
                        Gen::Username => "username".into(),
                        Gen::Email => "email".into(),
                        Gen::Phone => "phone".into(),
                        Gen::Address => "address".into(),
                        Gen::City => "city".into(),
                        Gen::Company => "company".into(),
                        Gen::Url => "url".into(),
                        Gen::Ip => "ip".into(),
                        Gen::Uuid => "uuid".into(),
                        Gen::Choice { values } => format!("choice {}", values.join("|")),
                        _ => format!(
                            "text {} {}",
                            3.min(self.str_len_max.max(1)),
                            self.str_len_max.clamp(3, 200)
                        ),
                    },
                )
            }
        }
    }
}

impl Stats {
    fn template(&self, locale: Locale) -> Value {
        let mut m = Map::new();
        for (k, f) in &self.fields {
            if k == "_id" && f.oids == f.seen {
                // Made by the generator.
                continue;
            }
            m.insert(k.clone(), f.template(k, self.docs, locale));
        }
        Value::Object(m)
    }
}

/// Samples up to `size` documents and writes a template from what they hold.
pub async fn infer(
    client: Client,
    database: &str,
    collection: &str,
    size: u32,
    locale: Locale,
) -> DbResult<(String, u64)> {
    use futures_util::TryStreamExt;
    let coll = client.database(database).collection::<Document>(collection);
    let cursor = coll
        .aggregate(vec![
            doc! {"$sample": {"size": i64::from(size.clamp(1, 10_000))}},
        ])
        .await
        .map_err(map_err)?;
    let docs: Vec<Document> = cursor.try_collect().await.map_err(map_err)?;
    let mut stats = Stats::default();
    for d in &docs {
        stats.add(d);
    }
    if docs.is_empty() {
        let example = serde_json::json!({
            "name": "{{name}}",
            "email": "{{email}}",
            "age": "{{int 18 70}}",
            "tags": {"$array": [0, 3], "of": "{{word}}"},
            "address": {"city": "{{city}}", "street": "{{address}}"},
            "createdAt": "{{date}}",
        });
        return Ok((
            serde_json::to_string_pretty(&example).unwrap_or_default(),
            0,
        ));
    }
    Ok((
        serde_json::to_string_pretty(&stats.template(locale)).unwrap_or_default(),
        docs.len() as u64,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn templates_make_documents() {
        let text = r#"{
            "name": "{{name}}",
            "age": "{{int 18 70}}",
            "vip": "{{bool 0.3}}",
            "kind": "{{choice a|b|c null=0.5}}",
            "big": "{{long 1 9000000000}}",
            "fixed": 7,
            "at": "{{date 2024-01-01 2024-01-31}}",
            "tags": {"$array": [1, 3], "of": "{{word}}"},
            "addr": {"city": "{{city}}", "geo": {"lat": "{{double -90 90 4}}"}},
            "n": "{{seq 10}}"
        }"#;
        let mut t = Template::parse(text, Locale::Zh, 1).unwrap();
        let mut rng = Rng::new(1);
        let docs: Vec<Document> = (0..200).map(|_| t.make(&mut rng)).collect();
        let keys: Vec<&String> = docs[0].keys().collect();
        assert_eq!(
            keys,
            ["name", "age", "vip", "kind", "big", "fixed", "at", "tags", "addr", "n"]
        );
        for (i, d) in docs.iter().enumerate() {
            let age = d.get_i32("age").unwrap();
            assert!((18..=70).contains(&age));
            assert!(d.get_bool("vip").is_ok());
            assert!(matches!(d.get("big"), Some(Bson::Int64(_))));
            assert_eq!(d.get_i32("fixed").unwrap(), 7);
            let at = d.get_datetime("at").unwrap().timestamp_millis();
            assert!((1_704_067_200_000..1_706_745_600_000).contains(&at), "{at}");
            let tags = d.get_array("tags").unwrap();
            assert!((1..=3).contains(&tags.len()));
            let lat = d
                .get_document("addr")
                .unwrap()
                .get_document("geo")
                .unwrap()
                .get_f64("lat")
                .unwrap();
            assert!((-90.0..=90.0).contains(&lat));
            assert_eq!(d.get_i32("n").unwrap(), 10 + i as i32);
        }
        let nulls = docs
            .iter()
            .filter(|d| d.get("kind") == Some(&Bson::Null))
            .count();
        assert!((50..150).contains(&nulls), "{nulls}");
        // Same seed, same documents.
        let mut t2 = Template::parse(text, Locale::Zh, 1).unwrap();
        let mut rng2 = Rng::new(1);
        assert_eq!(t2.make(&mut rng2), docs[0]);
    }

    #[test]
    fn template_errors_are_clear() {
        assert!(Template::parse("[1]", Locale::Zh, 1).is_err());
        let e = Template::parse(r#"{"a": "{{nope}}"}"#, Locale::Zh, 1)
            .err()
            .unwrap();
        assert!(e.message.contains("不认识的生成器"), "{}", e.message);
        assert!(Template::parse(r#"{"a": {"$array": "x"}}"#, Locale::Zh, 1).is_err());
    }

    #[test]
    fn inferred_templates_follow_the_data() {
        let mut s = Stats::default();
        for i in 0..40 {
            let mut d = doc! {
                "_id": ObjectId::new(),
                "email": format!("u{i}@example.com"),
                "status": if i % 2 == 0 { "new" } else { "paid" },
                "qty": i,
                "price": 1.5 * f64::from(i),
                "tags": ["a", "b"],
                "addr": {"city": "x"},
                "at": mongodb::bson::DateTime::from_millis(1_700_000_000_000 + i64::from(i)),
            };
            if i % 4 == 0 {
                d.remove("qty");
            }
            s.add(&d);
        }
        let t = s.template(Locale::Zh);
        assert!(t.get("_id").is_none());
        assert_eq!(t["email"], "{{email}}");
        assert_eq!(t["status"], "{{choice new|paid}}");
        assert_eq!(t["qty"], "{{int 1 39 null=0.25}}");
        assert_eq!(t["price"], "{{double 0 59 2}}");
        assert_eq!(t["tags"]["$array"], serde_json::json!([2, 2]));
        assert_eq!(t["addr"]["city"], "{{choice x}}");
        // All samples at one moment: widened to the two years before it.
        assert!(
            t["at"].as_str().unwrap().starts_with("{{date 2021-11-14T"),
            "{}",
            t["at"]
        );
        // The inferred template compiles.
        Template::parse(&t.to_string(), Locale::Zh, 1).unwrap();
    }

    #[test]
    fn ids_of_a_run_are_one_range() {
        let mut m = IdMaker::new(1);
        let a = m.next();
        let b = m.next();
        assert!(a < b);
        assert_eq!(a.bytes()[..9], b.bytes()[..9]);
    }
}
