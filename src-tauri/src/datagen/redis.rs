//! Generating Redis keys: a key pattern (`user:{seq}`), a type, elements per key, TTLs, and
//! values from the same placeholders as MongoDB templates (`{{name}}`, `{{int 1 100}}`; an
//! object template gives hash fields / stream entry fields). Written in batches through the
//! key import (`restore_keys`), which in a cluster sends each key to the node that owns its
//! slot.

use std::sync::Arc;
use std::time::Instant;

use mongodb::bson::Bson;
use serde::{Deserialize, Serialize};

use super::gen::{Compiled, Gen, Kind, Locale, Target};
use super::mongo::Template;
use super::rng::{mix, Rng};
use crate::drivers::redis::cluster::key_slot;
use crate::drivers::redis::dump::{Body, KeyRecord, StreamMeta};
use crate::drivers::KeyValueConnection;
use crate::error::{DbError, DbResult};
use crate::transfer::job::{self, Job, Summary};
use crate::transfer::redis::KeyTally;

pub const MAX_KEYS: u64 = 10_000_000;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum KeyType {
    #[default]
    String,
    Hash,
    List,
    Set,
    Zset,
    Stream,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RedisRequest {
    pub db: u32,
    pub key_type: KeyType,
    /// `user:{seq}`, `session:{uuid}`; `{rand}` is 8 random hex digits.
    pub pattern: String,
    pub count: u64,
    #[serde(default = "one")]
    pub start: u64,
    /// Elements per key (list items, set / zset members, stream entries, hash fields when the
    /// value is not an object template).
    #[serde(default = "one_u32")]
    pub members_min: u32,
    #[serde(default = "one_u32")]
    pub members_max: u32,
    /// Seconds; 0 / 0: no TTL.
    #[serde(default)]
    pub ttl_min: u64,
    #[serde(default)]
    pub ttl_max: u64,
    /// A placeholder (`{{name}}`), plain text, or an object template (hash / stream fields;
    /// JSON text for the other types).
    pub value: String,
    #[serde(default)]
    pub locale: Locale,
    #[serde(default)]
    pub seed: Option<u64>,
    /// Overwrite keys that exist (otherwise they are skipped).
    #[serde(default)]
    pub replace: bool,
    #[serde(default)]
    pub batch_size: Option<u32>,
}

fn one() -> u64 {
    1
}
fn one_u32() -> u32 {
    1
}

enum Value {
    Doc(Template),
    One(Template),
    Text(String),
}

/// Makes the keys of a request.
pub struct KeyMaker {
    req: RedisRequest,
    value: Value,
    rng: Rng,
    uuid: Compiled,
    next: u64,
}

impl KeyMaker {
    pub fn new(req: &RedisRequest, seed: u64) -> DbResult<Self> {
        let p = &req.pattern;
        if p.trim().is_empty() {
            return Err(DbError::query(trs!(DATAGEN_KEY_PATTERN_CANT_EMPTY)));
        }
        if req.count > 1 && !p.contains("{seq}") && !p.contains("{uuid}") {
            return Err(DbError::query(trs!(DATAGEN_KEY_PATTERN_NEEDS_SEQ_UUID))
                .with_hint(trs!(DATAGEN_EXAMPLE_USER_SEQ_SESSION_UUID)));
        }
        if req.members_min > req.members_max {
            return Err(DbError::query(trs!(
                DATAGEN_ELEMENTS_PER_KEY_MINIMUM_LARGER
            )));
        }
        if req.ttl_max > 0 && req.ttl_min > req.ttl_max {
            return Err(DbError::query(trs!(
                DATAGEN_TTL_SHORTEST_LONGER_THAN_LONGEST
            )));
        }
        let v = req.value.trim();
        let value = if v.starts_with('{') && !v.starts_with("{{") {
            Value::Doc(Template::parse(v, req.locale, seed)?)
        } else if v.starts_with("{{") {
            // A one-field template: {"v": "{{…}}"}.
            let t = serde_json::json!({ "v": v }).to_string();
            Value::One(Template::parse(&t, req.locale, seed)?)
        } else {
            Value::Text(v.to_owned())
        };
        Ok(KeyMaker {
            req: req.clone(),
            value,
            rng: Rng::new(seed),
            uuid: Compiled::new(
                &Gen::Uuid,
                &Target {
                    kind: Kind::Uuid,
                    ..Default::default()
                },
                Locale::En,
                mix(seed),
            )?,
            next: req.start,
        })
    }

    fn key(&mut self) -> Vec<u8> {
        let seq = self.next;
        self.next += 1;
        let mut k = self.req.pattern.replace("{seq}", &seq.to_string());
        if k.contains("{uuid}") {
            let u = self
                .uuid
                .nth(seq, &mut self.rng)
                .as_text()
                .unwrap_or_default();
            k = k.replace("{uuid}", &u);
        }
        while k.contains("{rand}") {
            let r = format!("{:08x}", self.rng.next_u64() as u32);
            k = k.replacen("{rand}", &r, 1);
        }
        k.into_bytes()
    }

    fn text(&mut self) -> Vec<u8> {
        match &mut self.value {
            Value::Text(t) => t.clone().into_bytes(),
            Value::One(t) => bson_text(t.make(&mut self.rng).get("v").unwrap_or(&Bson::Null)),
            Value::Doc(t) => Bson::Document(t.make(&mut self.rng))
                .into_relaxed_extjson()
                .to_string()
                .into_bytes(),
        }
    }

    fn fields(&mut self) -> Vec<(Vec<u8>, Vec<u8>)> {
        if let Value::Doc(t) = &mut self.value {
            return t
                .make(&mut self.rng)
                .iter()
                .map(|(k, v)| (k.clone().into_bytes(), bson_text(v)))
                .collect();
        }
        let n = self.members();
        (1..=n)
            .map(|i| (format!("field{i}").into_bytes(), self.text()))
            .collect()
    }

    fn members(&mut self) -> u64 {
        self.rng
            .range_i64(
                i64::from(self.req.members_min),
                i64::from(self.req.members_max),
            )
            .max(0) as u64
    }

    pub fn next_record(&mut self) -> KeyRecord {
        let key = self.key();
        let ttl_ms = if self.req.ttl_max == 0 {
            -1
        } else {
            self.rng
                .range_i64(self.req.ttl_min.max(1) as i64, self.req.ttl_max as i64)
                * 1000
        };
        let (key_type, body) = match self.req.key_type {
            KeyType::String => ("string", Body::String(self.text())),
            KeyType::Hash => ("hash", Body::Hash(self.fields())),
            KeyType::List => {
                let n = self.members();
                ("list", Body::List((0..n).map(|_| self.text()).collect()))
            }
            KeyType::Set => {
                let n = self.members();
                ("set", Body::Set((0..n).map(|_| self.text()).collect()))
            }
            KeyType::Zset => {
                let n = self.members();
                let members = (0..n)
                    .map(|_| {
                        let score = self.rng.below(100_000) as f64 / 100.0;
                        (self.text(), score.to_string())
                    })
                    .collect();
                ("zset", Body::Zset(members))
            }
            KeyType::Stream => {
                let n = self.members().max(1);
                let entries = (0..n).map(|_| ("*".to_owned(), self.fields())).collect();
                (
                    "stream",
                    Body::Stream {
                        entries,
                        meta: StreamMeta::default(),
                        groups: Vec::new(),
                    },
                )
            }
        };
        KeyRecord {
            key,
            key_type: key_type.into(),
            ttl_ms,
            body,
        }
    }
}

fn bson_text(v: &Bson) -> Vec<u8> {
    match v {
        Bson::String(s) => s.clone().into_bytes(),
        Bson::Null => Vec::new(),
        Bson::Int32(i) => i.to_string().into_bytes(),
        Bson::Int64(i) => i.to_string().into_bytes(),
        Bson::Double(f) => f.to_string().into_bytes(),
        Bson::Boolean(b) => b.to_string().into_bytes(),
        Bson::DateTime(d) => d.try_to_rfc3339_string().unwrap_or_default().into_bytes(),
        Bson::ObjectId(o) => o.to_hex().into_bytes(),
        other => other
            .clone()
            .into_relaxed_extjson()
            .to_string()
            .into_bytes(),
    }
}

/// A few keys as `type key [ttl] → value` text (preview).
pub fn preview(req: &RedisRequest, n: usize) -> DbResult<Vec<String>> {
    let mut m = KeyMaker::new(req, req.seed.unwrap_or(1))?;
    let show = |b: &[u8]| job::excerpt(&String::from_utf8_lossy(b), 80);
    Ok((0..n.min(req.count.max(1) as usize))
        .map(|_| {
            let r = m.next_record();
            let ttl = if r.ttl_ms > 0 {
                tr!(DATAGEN_TTL_SECONDS_S, seconds = r.ttl_ms / 1000)
            } else {
                String::new()
            };
            let body = match &r.body {
                Body::String(v) => show(v),
                Body::Hash(f) => f
                    .iter()
                    .map(|(k, v)| format!("{} = {}", show(k), show(v)))
                    .collect::<Vec<_>>()
                    .join(trs!(DATAGEN_LIST_SEP)),
                Body::List(v) | Body::Set(v) => v
                    .iter()
                    .map(|x| show(x))
                    .collect::<Vec<_>>()
                    .join(trs!(DATAGEN_LIST_SEP)),
                Body::Zset(v) => v
                    .iter()
                    .map(|(m, s)| format!("{} ({s})", show(m)))
                    .collect::<Vec<_>>()
                    .join(trs!(DATAGEN_LIST_SEP)),
                Body::Stream { entries, .. } => tr!(
                    DATAGEN_ENTRIES_COUNT_FIELDS,
                    entries_count = entries.len(),
                    fields = entries
                        .first()
                        .map(|(_, f)| f
                            .iter()
                            .map(|(k, v)| format!("{} = {}", show(k), show(v)))
                            .collect::<Vec<_>>()
                            .join(trs!(DATAGEN_LIST_SEP)))
                        .unwrap_or_default()
                ),
                Body::Dump(_) => String::new(),
            };
            format!("{}{ttl}\n{}", show(&r.key), job::excerpt(&body, 300))
        })
        .collect())
}

pub async fn run(
    kv: Arc<dyn KeyValueConnection>,
    req: &RedisRequest,
    job: &Arc<Job>,
) -> DbResult<Summary> {
    let started = Instant::now();
    if req.count > MAX_KEYS {
        return Err(DbError::query(trs!(DATAGEN_MOST_10_MILLION_KEYS_CAN)));
    }
    let seed = req.seed.unwrap_or_else(super::sql::random_seed);
    let mut maker = KeyMaker::new(req, seed)?;
    let batch = req.batch_size.unwrap_or(1_000).clamp(1, 50_000) as u64;
    let cluster = kv.redis().and_then(|r| r.cluster().cloned());
    let mut per_node: std::collections::BTreeMap<String, u64> = Default::default();
    job.update(true, |p| {
        p.stage = tr!(DATAGEN_GENERATING_PATTERN, pattern = req.pattern);
        p.total_rows = Some(req.count);
    });
    let mut tally = KeyTally::default();
    let mut done = 0u64;
    while done < req.count {
        job.check()?;
        let n = (req.count - done).min(batch);
        let records: Vec<KeyRecord> = (0..n).map(|_| maker.next_record()).collect();
        if let Some(cl) = &cluster {
            for r in &records {
                let addr = cl.owner_addr(key_slot(&r.key)).unwrap_or_default();
                *per_node.entry(addr).or_default() += 1;
            }
        }
        let outcomes = tokio::select! {
            // Cut short by the connection: with what the batches before did.
            r = kv.restore_keys(req.db, &records, req.replace) => r.map_err(|e| tally.earlier.told(e))?,
            _ = job.cancelled() => return Err(job::cancelled()),
        };
        for (r, o) in records.iter().zip(outcomes) {
            tally.add(&r.key, o, SHOWN_KEYS);
        }
        done += n;
        job.update(false, |p| {
            p.rows = tally.written;
            p.skipped = tally.skipped;
            p.errors = tally.errors();
        });
    }
    let mut notes = key_notes(&tally);
    if !per_node.is_empty() {
        let parts: Vec<String> = per_node
            .iter()
            .map(|(a, n)| format!("{a} {}", job::count(*n)))
            .collect();
        notes.push(tr!(
            DATAGEN_SPREAD_SLOT_ACROSS_PER_NODE,
            per_node_count = per_node.len(),
            parts = parts.join(trs!(DATAGEN_LIST_SEP))
        ));
    }
    notes.push(tr!(DATAGEN_SEED_SEED_SAME_SEED_SETTINGS, seed));
    job.update(true, |p| p.rows = tally.written);
    Ok(tally.summary(started, notes))
}

/// Keys of each kind that went wrong named in the summary; the others are counted.
const SHOWN_KEYS: usize = 10;

/// The notes about the keys: how many were written, then those skipped because they were there,
/// not generated, maybe written in part, and gone, each kind apart.
fn key_notes(t: &KeyTally) -> Vec<String> {
    let sep = trs!(TRANSFER_CLAUSE_SEP);
    let mut notes = vec![tr!(DATAGEN_WROTE_WRITTEN, written = job::count(t.written))];
    if t.skipped > 0 {
        notes.push(tr!(DATAGEN_SKIPPED_NOT_WRITTEN_KEYS_ALREADY, skipped = job::count(t.skipped), hint = trs!(DATAGEN_CHOOSE_OVERWRITE_EXISTING_KEYS_SAME)));
    }
    // The keys that are gone first, then those maybe written in part, then those not generated,
    // as a restore's card lists them.
    if t.lost.count > 0 {
        notes.push(tr!(DATAGEN_KEYS_LOST, count = job::count(t.lost.count), keys = t.lost.text(sep)));
    }
    if t.partly.count > 0 {
        let keys = t.partly.text(sep);
        notes.push(tr!(DATAGEN_KEYS_PARTLY_WRITTEN, count = job::count(t.partly.count), end = job::stop_after(&keys), keys));
    }
    if t.failed.count > 0 {
        notes.push(tr!(DATAGEN_KEYS_NOT_GENERATED, count = job::count(t.failed.count), keys = t.failed.text(sep)));
    }
    notes
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::drivers::redis::dump::Outcome;
    use crate::i18n::{with_lang, Lang};

    /// Test data whose keys went wrong in every way: each kind apart (keys not generated were
    /// counted as skipped before 2.0.0, with "or failed" in the skipped line), the keys gone named
    /// first (their old values weren't backed up), then those maybe written in part, then those not
    /// generated; the first ten of each, then how many more, and nothing of ours after a server's
    /// full stop.
    #[test]
    fn test_datas_notes_tell_each_kind_apart() {
        let oom = "OOM command not allowed when used memory > 'maxmemory'.";
        // As a run makes them: the names in the language of the notes.
        let tally = || {
            let mut t = KeyTally::default();
            for i in 0..12 {
                t.add(format!("g{i}").as_bytes(), Outcome::Lost(oom.into()), SHOWN_KEYS);
            }
            t.add(b"f", Outcome::Failed(oom.into()), SHOWN_KEYS);
            t.add(b"p", Outcome::PartlyWritten(oom.into()), SHOWN_KEYS);
            t.add(b"s", Outcome::Skipped, SHOWN_KEYS);
            t
        };
        let ten = |sep: &str| (0..10).map(|i| format!("g{i}{sep}{oom}")).collect::<Vec<_>>().join(" ");
        assert_eq!(
            with_lang(Lang::Zh, || key_notes(&tally())),
            [
                "写入 0 个 key".to_owned(),
                "1 个没写：已存在的 key（选“覆盖”可以覆盖）".to_owned(),
                format!("12 个 key 原来的已经删掉，新的没写进去，现在库里没有了，原来的值也没有备份：{} 还有 2 个没有列出来", ten("：")),
                format!("1 个 key 可能只写了一部分：p：{oom} 再生成一次时请选“覆盖”；不选的话，它们会被当成已经存在而跳过"),
                format!("1 个 key 没有生成：f：{oom}"),
            ]
        );
        assert_eq!(
            with_lang(Lang::En, || key_notes(&tally())),
            [
                "Wrote 0 keys".to_owned(),
                "1 not written: keys that already exist (choose “Overwrite existing keys with the same name” to overwrite them)".to_owned(),
                format!("12 keys are no longer in the database (the old value was deleted and the new one wasn’t written; the old values weren’t backed up): {} 2 more not listed", ten(": ")),
                format!("1 key may be only partly written: p: {oom} When you generate again, choose “Overwrite existing keys with the same name”; otherwise they are skipped as already there"),
                format!("1 key wasn’t generated: f: {oom}"),
            ]
        );
        let s = tally().summary(Instant::now(), Vec::new());
        assert_eq!((s.rows, s.skipped, s.failed, s.partly, s.lost), (0, 1, 1, 1, 12));
    }

    fn req(t: KeyType, value: &str) -> RedisRequest {
        RedisRequest {
            db: 0,
            key_type: t,
            pattern: "user:{seq}".into(),
            count: 10,
            start: 1,
            members_min: 2,
            members_max: 4,
            ttl_min: 60,
            ttl_max: 120,
            value: value.into(),
            locale: Locale::Zh,
            seed: Some(5),
            replace: false,
            batch_size: None,
        }
    }

    #[test]
    fn keys_follow_the_pattern_and_types() {
        let mut m = KeyMaker::new(
            &req(
                KeyType::Hash,
                r#"{"name": "{{name}}", "age": "{{int 18 70}}"}"#,
            ),
            5,
        )
        .unwrap();
        let r = m.next_record();
        assert_eq!(r.key, b"user:1");
        assert!((60_000..=120_000).contains(&r.ttl_ms));
        let Body::Hash(f) = &r.body else { panic!() };
        assert_eq!(
            f.iter().map(|(k, _)| k.as_slice()).collect::<Vec<_>>(),
            [b"name".as_slice(), b"age"]
        );
        assert_eq!(m.next_record().key, b"user:2");

        for t in [KeyType::List, KeyType::Set, KeyType::Zset, KeyType::Stream] {
            let mut m = KeyMaker::new(&req(t, "{{email}}"), 5).unwrap();
            let r = m.next_record();
            let n = match &r.body {
                Body::List(v) | Body::Set(v) => v.len(),
                Body::Zset(v) => v.len(),
                Body::Stream { entries, .. } => entries.len(),
                _ => 0,
            };
            assert!((2..=4).contains(&n), "{t:?} {n}");
        }
        let mut m = KeyMaker::new(&req(KeyType::String, "{{int 5 5}}"), 5).unwrap();
        assert_eq!(m.next_record().body, Body::String(b"5".to_vec()));
        let mut uu = req(KeyType::String, "x");
        uu.pattern = "s:{uuid}".into();
        uu.ttl_max = 0;
        let mut m = KeyMaker::new(&uu, 5).unwrap();
        let a = m.next_record();
        assert_eq!(a.ttl_ms, -1);
        assert_ne!(a.key, m.next_record().key);
    }

    #[test]
    fn patterns_without_a_counter_are_refused() {
        let mut r = req(KeyType::String, "x");
        r.pattern = "same".into();
        assert!(KeyMaker::new(&r, 1).is_err());
        r.count = 1;
        assert!(KeyMaker::new(&r, 1).is_ok());
    }
}
