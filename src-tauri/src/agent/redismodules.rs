//! How much a Redis module's read may return, settled before it runs (the module commands an AI
//! tool may run as a read: [`super::guard::redis::known_module_read`]). Reading the reply first
//! and cutting it afterwards would already have cost the server and the app the memory.
//!
//! - A search, an aggregation, a range, a vector query: its count is lowered to the row limit, or
//!   added when the module's own default is higher. `TS.MRANGE` and `TS.MGET` first count the
//!   series their filter matches.
//! - JSON: by the memory the document takes, or the part a path names.
//! - A list with no count (`FT.TAGVALS`, `TOPK.LIST`, …): by what the module says of its size.
//!   The lists nothing can size well beforehand are cut to the row limit when they come
//!   ([`cut_rows`]).
//!
//! The arguments are read the way the module reads them. When that can't be done for sure (an
//! option DBCubby doesn't know, a keyword with a `\x00` in it, a count that isn't a plain number)
//! the command isn't run.

use super::redistools::quote_arg;
use super::{deny, Ctx};
use crate::drivers::keyvalue::{KvBytes, Resp};
use crate::drivers::KeyValueConnection;
use crate::error::DbResult;

/// What [`bound`] decided.
pub(super) enum Bounded {
    /// The command to send, and what was changed in it.
    Run(Vec<Vec<u8>>, Option<String>),
    /// It returns whole keys it names (`FT.GET`, `FT.MGET`): their sizes decide, as for Redis's
    /// own commands.
    ByKeys(Vec<Vec<u8>>),
}

/// Module reads whose reply stays small whatever they read: one value for each argument given,
/// one element, or a summary.
const SMALL: &[&str] = &[
    "FT.SUGLEN",
    "FT.EXPLAIN",
    "FT.EXPLAINCLI",
    "FT.INFO",
    "FT._LIST",
    "FT.ALIASLIST",
    "FT.CONFIG",
    "TS.GET",
    "BF.EXISTS",
    "BF.MEXISTS",
    "BF.INFO",
    "BF.CARD",
    "CF.EXISTS",
    "CF.MEXISTS",
    "CF.COUNT",
    "CF.INFO",
    "CMS.QUERY",
    "CMS.INFO",
    "TOPK.QUERY",
    "TOPK.COUNT",
    "TOPK.INFO",
    "TDIGEST.INFO",
    "TDIGEST.MIN",
    "TDIGEST.MAX",
    "TDIGEST.QUANTILE",
    "TDIGEST.CDF",
    "TDIGEST.RANK",
    "TDIGEST.REVRANK",
    "TDIGEST.BYRANK",
    "TDIGEST.BYREVRANK",
    "TDIGEST.TRIMMED_MEAN",
    "VCARD",
    "VDIM",
    "VINFO",
    "VEMB",
    "VISMEMBER",
    "VGETATTR",
    "VLINKS",
];

/// Module reads with no count, where nothing says beforehand how much they return: the words of
/// the dictionaries and synonym groups the owner added to RediSearch, the names of the time series
/// a filter matches. Run as they are; the reply is cut to the limits ([`cut_rows`]).
const NOT_COUNTED: &[&str] = &["FT.DICTDUMP", "FT.SYNDUMP", "TS.QUERYINDEX"];

/// Up to this many documents in its index, `FT.TAGVALS` runs and its list is cut to the row limit
/// when it comes: listing the values of a tag field takes the server about as long as the index
/// has different values, a few thousand at most here. Over it, the different values are counted
/// first.
const TAGVALS_DOCS: i64 = 10_000;

/// The name of the number `FT.AGGREGATE … GROUPBY 0 REDUCE COUNT 0 AS …` answers with, when the
/// different values of a field are counted.
const COUNTED: &str = "dbc_values";

/// The lowest `EF` (how many candidates `VSIM` explores) that is lowered; the server takes up to a
/// million. `FILTER-EF` is lowered over a hundred candidates a row, `VSIM`'s own default.
const VSIM_EF: i64 = 1000;

/// The field of `FT.SEARCH … LIMIT 0 0`'s reply with the number of documents the query matches
/// (RESP3; the first element of the reply in RESP2).
const TOTAL: &str = "total_results";

/// The type `TYPE` gives a JSON document.
const JSON_TYPE: &str = "ReJSON-RL";

/// A JSON document takes more memory than its text: several times more for small values in
/// objects and arrays, about the same for long strings. A document, or the part a path names, is
/// read when it takes at most this many times the byte limit.
const JSON_MEMORY_PER_BYTE: i64 = 8;

/// Most places (keys × paths) one JSON command may read.
const MAX_PLACES: usize = 50;

/// Arguments that can't be read for sure.
#[derive(Debug, PartialEq)]
struct Unreadable;

/// Whether `a` is the keyword `word`, upper or lower case. The modules written in C compare up to
/// the first `\x00`, the JSON module the whole argument: `Err` when the two differ.
fn is(a: &[u8], word: &str) -> Result<bool, Unreadable> {
    let whole = a.eq_ignore_ascii_case(word.as_bytes());
    let cut = a.split(|b| *b == 0).next().unwrap_or_default().eq_ignore_ascii_case(word.as_bytes());
    if whole == cut {
        Ok(whole)
    } else {
        Err(Unreadable)
    }
}

/// A plain number: digits, maybe a minus. Anything else (spaces, `+`, `0x`, a `\x00`) may be read
/// differently by different modules.
fn int(a: &[u8]) -> Option<i64> {
    let digits = a.strip_prefix(b"-").unwrap_or(a);
    if digits.is_empty() || digits.len() > 18 || !digits.iter().all(u8::is_ascii_digit) {
        return None;
    }
    std::str::from_utf8(a).ok()?.parse().ok()
}

/// Reads arguments from left to right.
struct Args<'a> {
    argv: &'a [Vec<u8>],
    at: usize,
}

impl<'a> Args<'a> {
    fn new(argv: &'a [Vec<u8>], at: usize) -> Self {
        Self { argv, at }
    }

    fn done(&self) -> bool {
        self.at >= self.argv.len()
    }

    /// Steps over the keyword `word` if it comes next.
    fn word(&mut self, word: &str) -> Result<bool, Unreadable> {
        match self.argv.get(self.at) {
            Some(a) if is(a, word)? => {
                self.at += 1;
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    fn one_of(&mut self, words: &[&str]) -> Result<bool, Unreadable> {
        for w in words {
            if self.word(w)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn skip(&mut self, n: usize) -> Result<(), Unreadable> {
        if self.at + n > self.argv.len() {
            return Err(Unreadable);
        }
        self.at += n;
        Ok(())
    }

    /// A plain number, and where it is.
    fn int(&mut self) -> Result<usize, Unreadable> {
        self.argv.get(self.at).and_then(|a| int(a)).ok_or(Unreadable)?;
        self.at += 1;
        Ok(self.at - 1)
    }

    /// A count, then that many arguments.
    fn counted(&mut self) -> Result<(), Unreadable> {
        let n = int(&self.argv[self.int()?]).unwrap_or(-1);
        self.skip(usize::try_from(n).map_err(|_| Unreadable)?)
    }
}

/// `FT.SEARCH`'s options from `from` on: where the count of each `LIMIT` is.
fn search_limits(argv: &[Vec<u8>], from: usize) -> Result<Vec<usize>, Unreadable> {
    let mut a = Args::new(argv, from);
    let mut limits = Vec::new();
    while !a.done() {
        if a.one_of(&["NOCONTENT", "VERBATIM", "NOSTOPWORDS", "WITHSCORES", "WITHPAYLOADS", "WITHSORTKEYS", "INORDER", "EXPLAINSCORE"])? {
        } else if a.one_of(&["SLOP", "TIMEOUT", "LANGUAGE", "EXPANDER", "SCORER", "PAYLOAD", "DIALECT", "FORMAT"])? {
            a.skip(1)?;
        } else if a.word("FILTER")? {
            a.skip(3)?;
        } else if a.word("GEOFILTER")? {
            a.skip(5)?;
        } else if a.one_of(&["INKEYS", "INFIELDS", "RETURN", "PARAMS"])? {
            a.counted()?;
        } else if a.word("SUMMARIZE")? {
            loop {
                if a.word("FIELDS")? {
                    a.counted()?;
                } else if a.one_of(&["FRAGS", "LEN", "SEPARATOR"])? {
                    a.skip(1)?;
                } else {
                    break;
                }
            }
        } else if a.word("HIGHLIGHT")? {
            loop {
                if a.word("FIELDS")? {
                    a.counted()?;
                } else if a.word("TAGS")? {
                    a.skip(2)?;
                } else {
                    break;
                }
            }
        } else if a.word("SORTBY")? {
            a.skip(1)?;
            a.one_of(&["ASC", "DESC"])?;
            a.word("WITHCOUNT")?;
        } else if a.word("LIMIT")? {
            a.int()?;
            limits.push(a.int()?);
        } else {
            return Err(Unreadable);
        }
    }
    Ok(limits)
}

/// What [`aggregate_limits`] read of `FT.AGGREGATE`'s steps.
#[derive(Debug, Default, PartialEq)]
struct Steps {
    /// Where the count of each `LIMIT` is.
    limits: Vec<usize>,
    /// Where the count of each `SORTBY … MAX` is.
    maxes: Vec<usize>,
    /// Whether one of them comes after the last `GROUPBY` (one group per value of a field can be
    /// more rows than went in).
    last: bool,
    /// Where the size of each `REDUCE RANDOM_SAMPLE` is.
    samples: Vec<usize>,
    /// Whether a `REDUCE TOLIST` puts a value of each document into one row, however few rows
    /// there are.
    tolist: bool,
    /// The options that decide which documents the query matches (`VERBATIM`, `TIMEOUT`,
    /// `PARAMS`, `DIALECT`), to count them with the same query.
    query: Vec<std::ops::Range<usize>>,
}

/// `FT.AGGREGATE`'s steps from `from` on.
fn aggregate_limits(argv: &[Vec<u8>], from: usize) -> Result<Steps, Unreadable> {
    let mut a = Args::new(argv, from);
    let mut s = Steps::default();
    while !a.done() {
        let at = a.at;
        if a.word("VERBATIM")? {
            s.query.push(at..a.at);
        } else if a.word("ADDSCORES")? {
        } else if a.one_of(&["TIMEOUT", "DIALECT"])? {
            a.skip(1)?;
            s.query.push(at..a.at);
        } else if a.one_of(&["SCORER", "FORMAT", "FILTER"])? {
            a.skip(1)?;
        } else if a.word("LOAD")? {
            if a.argv.get(a.at).is_some_and(|w| w.as_slice() == b"*") {
                a.skip(1)?;
            } else {
                a.counted()?;
            }
        } else if a.word("GROUPBY")? {
            a.counted()?;
            s.last = false;
            while a.word("REDUCE")? {
                let function = argv.get(a.at).ok_or(Unreadable)?;
                a.skip(1)?;
                if is(function, "TOLIST")? {
                    s.tolist = true;
                    a.counted()?;
                } else if is(function, "RANDOM_SAMPLE")? {
                    // `RANDOM_SAMPLE 2 @field size`.
                    if int(&argv[a.int()?]) != Some(2) {
                        return Err(Unreadable);
                    }
                    a.skip(1)?;
                    s.samples.push(a.int()?);
                } else {
                    a.counted()?;
                }
                if a.word("AS")? {
                    a.skip(1)?;
                }
            }
        } else if a.word("SORTBY")? {
            a.counted()?;
            loop {
                if a.word("MAX")? {
                    s.maxes.push(a.int()?);
                    s.last = true;
                } else if !a.word("WITHCOUNT")? {
                    break;
                }
            }
        } else if a.word("APPLY")? {
            a.skip(1)?;
            if a.word("AS")? {
                a.skip(1)?;
            }
        } else if a.word("LIMIT")? {
            a.int()?;
            s.limits.push(a.int()?);
            s.last = true;
        } else if a.word("WITHCURSOR")? {
            while a.one_of(&["COUNT", "MAXIDLE"])? {
                a.int()?;
            }
        } else if a.word("PARAMS")? {
            a.counted()?;
            s.query.push(at..a.at);
        } else {
            return Err(Unreadable);
        }
    }
    Ok(s)
}

/// `FT.PROFILE index SEARCH|AGGREGATE [LIMITED] QUERY query …`: whether it profiles an
/// aggregation, and where the options of the search or aggregation start.
fn profiled(argv: &[Vec<u8>]) -> Result<(bool, usize), Unreadable> {
    let mut a = Args::new(argv, 2);
    let aggregate = if a.word("SEARCH")? {
        false
    } else if a.word("AGGREGATE")? {
        true
    } else {
        return Err(Unreadable);
    };
    a.word("LIMITED")?;
    if !a.word("QUERY")? {
        return Err(Unreadable);
    }
    a.skip(1)?;
    Ok((aggregate, a.at))
}

/// The words of the time series commands' options.
const TS_WORDS: &[&str] = &[
    "LATEST",
    "FILTER_BY_TS",
    "FILTER_BY_VALUE",
    "COUNT",
    "ALIGN",
    "AGGREGATION",
    "BUCKETTIMESTAMP",
    "EMPTY",
    "WITHLABELS",
    "SELECTED_LABELS",
    "FILTER",
    "GROUPBY",
    "REDUCE",
];

/// What [`ts_options`] read.
#[derive(Debug, Default, PartialEq)]
struct TsOptions {
    /// Where `COUNT`'s number is.
    count: Option<usize>,
    /// Where `FILTER` is, and its expressions.
    filter: Option<(usize, std::ops::Range<usize>)>,
}

fn ts_word(a: &[u8]) -> Result<Option<&'static str>, Unreadable> {
    for w in TS_WORDS {
        if is(a, w)? {
            return Ok(Some(w));
        }
    }
    Ok(None)
}

/// The options of `TS.RANGE`, `TS.MRANGE` and `TS.MGET` (`multi`: the last two) from `from` on.
/// Redis Stack's time series module finds an option by looking for its word anywhere among the
/// arguments, Redis 8's reads them in order: they agree only when each word stands where it is
/// read as one, so a word anywhere else (a key, a label, a value called `COUNT`) is refused. The
/// aggregation and the reducer `count` are the exception both modules make.
fn ts_options(argv: &[Vec<u8>], from: usize, multi: bool) -> Result<TsOptions, Unreadable> {
    let mut out = TsOptions::default();
    let mut words = Vec::new();
    let mut seen = Vec::new();
    let mut may_say_count = Vec::new();
    let mut at = from;
    while at < argv.len() {
        let Some(w) = ts_word(&argv[at])? else {
            return Err(Unreadable);
        };
        if seen.contains(&w) {
            return Err(Unreadable);
        }
        seen.push(w);
        words.push(at);
        at += 1;
        let value = |at: usize| argv.get(at).ok_or(Unreadable);
        match w {
            "LATEST" | "EMPTY" | "WITHLABELS" => {}
            "FILTER_BY_TS" => {
                int(value(at)?).ok_or(Unreadable)?;
                while argv.get(at).and_then(|a| int(a)).is_some() {
                    at += 1;
                }
            }
            "FILTER_BY_VALUE" => {
                value(at + 1)?;
                at += 2;
            }
            "COUNT" => {
                int(value(at)?).ok_or(Unreadable)?;
                out.count = Some(at);
                at += 1;
            }
            "ALIGN" | "BUCKETTIMESTAMP" => {
                value(at)?;
                at += 1;
            }
            "AGGREGATION" => {
                value(at + 1)?;
                may_say_count.push(at);
                at += 2;
            }
            "SELECTED_LABELS" if multi => {
                value(at)?;
                while argv.get(at).is_some_and(|a| ts_word(a).is_ok_and(|w| w.is_none())) {
                    at += 1;
                }
            }
            "FILTER" if multi => {
                let start = at;
                while argv.get(at).is_some_and(|a| ts_word(a).is_ok_and(|w| w.is_none())) {
                    if !argv[at].contains(&b'=') {
                        return Err(Unreadable);
                    }
                    at += 1;
                }
                if at == start {
                    return Err(Unreadable);
                }
                out.filter = Some((start - 1, start..at));
                if at < argv.len() {
                    let mut a = Args::new(argv, at);
                    if !a.word("GROUPBY")? {
                        return Err(Unreadable);
                    }
                    a.skip(1)?;
                    if !a.word("REDUCE")? {
                        return Err(Unreadable);
                    }
                    words.extend([at, at + 2]);
                    may_say_count.push(at + 3);
                    a.skip(1)?;
                    if !a.done() {
                        return Err(Unreadable);
                    }
                    at = a.at;
                }
            }
            _ => return Err(Unreadable),
        }
    }
    if multi && out.filter.is_none() {
        return Err(Unreadable);
    }
    for (i, a) in argv.iter().enumerate().skip(1) {
        let named = ts_word(a)?;
        let fine = words.contains(&i) || (named == Some("COUNT") && may_say_count.contains(&i));
        if named.is_some() && !fine {
            return Err(Unreadable);
        }
    }
    Ok(out)
}

/// Where the numbers of `VSIM`'s options are.
#[derive(Debug, Default, PartialEq)]
struct VsimOptions {
    count: Vec<usize>,
    ef: Vec<usize>,
    filter_ef: Vec<usize>,
}

/// `VSIM key ELE|FP32|VALUES … [options]`.
fn vsim_counts(argv: &[Vec<u8>]) -> Result<VsimOptions, Unreadable> {
    let mut a = Args::new(argv, 2);
    if a.one_of(&["ELE", "FP32"])? {
        a.skip(1)?;
    } else if a.word("VALUES")? {
        a.counted()?;
    } else {
        return Err(Unreadable);
    }
    let mut o = VsimOptions::default();
    while !a.done() {
        if a.one_of(&["WITHSCORES", "WITHATTRIBS", "TRUTH", "NOTHREAD"])? {
        } else if a.word("COUNT")? {
            o.count.push(a.int()?);
        } else if a.word("EF")? {
            o.ef.push(a.int()?);
        } else if a.word("FILTER-EF")? {
            o.filter_ef.push(a.int()?);
        } else if a.one_of(&["FILTER", "EPSILON"])? {
            a.skip(1)?;
        } else {
            return Err(Unreadable);
        }
    }
    Ok(o)
}

/// What a JSON command returns for each place it reads.
#[derive(Debug, PartialEq)]
enum JsonReply {
    /// The values themselves (`JSON.GET`, `JSON.MGET`, `JSON.RESP`).
    Values,
    /// The names in an object (`JSON.OBJKEYS`).
    Names,
    /// One small value for each match (`JSON.TYPE`, `JSON.STRLEN`, …).
    PerMatch,
}

/// The keys a JSON command reads, the paths it reads in each, and its kind of reply.
type JsonParts<'a> = (Vec<&'a [u8]>, Vec<&'a [u8]>, JsonReply);

/// The keys, the paths and the kind of reply of a JSON command.
fn json_parts<'a>(name: &str, argv: &'a [Vec<u8>]) -> Result<JsonParts<'a>, Unreadable> {
    let key = |i: usize| argv.get(i).map(Vec::as_slice).ok_or(Unreadable);
    let optional = |from: usize, most: usize| -> Result<Vec<&'a [u8]>, Unreadable> {
        if argv.len() > from + most {
            return Err(Unreadable);
        }
        Ok(argv.get(from).map(Vec::as_slice).into_iter().collect())
    };
    let (keys, mut paths, reply) = match name {
        "JSON.GET" => {
            let mut paths = Vec::new();
            let mut i = 2;
            while let Some(a) = argv.get(i) {
                if is(a, "INDENT")? || is(a, "NEWLINE")? || is(a, "SPACE")? {
                    // Written before each value: a long one makes the reply many times the
                    // document.
                    if argv.get(i + 1).is_none_or(|v| v.len() > 8) {
                        return Err(Unreadable);
                    }
                    i += 2;
                } else if is(a, "FORMAT")? {
                    key(i + 1)?;
                    i += 2;
                } else if is(a, "NOESCAPE")? {
                    i += 1;
                } else {
                    paths.push(a.as_slice());
                    i += 1;
                }
            }
            (vec![key(1)?], paths, JsonReply::Values)
        }
        "JSON.MGET" => {
            if argv.len() < 3 {
                return Err(Unreadable);
            }
            let last = argv.len() - 1;
            (argv[1..last].iter().map(Vec::as_slice).collect(), vec![argv[last].as_slice()], JsonReply::Values)
        }
        "JSON.RESP" => (vec![key(1)?], optional(2, 1)?, JsonReply::Values),
        "JSON.OBJKEYS" => (vec![key(1)?], optional(2, 1)?, JsonReply::Names),
        "JSON.TYPE" | "JSON.STRLEN" | "JSON.OBJLEN" | "JSON.ARRLEN" => (vec![key(1)?], optional(2, 1)?, JsonReply::PerMatch),
        "JSON.ARRINDEX" => {
            key(3)?;
            optional(2, 4)?;
            (vec![key(1)?], vec![key(2)?], JsonReply::PerMatch)
        }
        "JSON.DEBUG" => (vec![key(2)?], optional(3, 1)?, JsonReply::PerMatch),
        _ => return Err(Unreadable),
    };
    if paths.is_empty() {
        paths.push(b".");
    }
    Ok((keys, paths, reply))
}

/// Whether a JSON path names one place at most. A legacy path (not starting with `$`) always
/// returns a single value; a `$` path with a wildcard, `..`, a filter, a slice or a union may
/// return many.
fn one_place(path: &[u8]) -> bool {
    !path.starts_with(b"$") || !(path.windows(2).any(|w| w == b"..") || path.iter().any(|b| b"*?:,".contains(b)))
}

/// A number in an `…INFO` reply (`FT.INFO`, `TS.INFO`, `TOPK.INFO`): pairs of a name and its value.
fn field_number(reply: &Resp, field: &str) -> Option<i64> {
    let text = |r: &Resp| match r {
        Resp::Str { v } => v.to_vec().ok().map(|b| String::from_utf8_lossy(&b).into_owned()),
        Resp::Status { v } | Resp::Int { v } | Resp::Double { v } => Some(v.clone()),
        _ => None,
    };
    let pairs: Vec<(&Resp, &Resp)> = match reply {
        Resp::Array { items, .. } => items.chunks(2).filter(|c| c.len() == 2).map(|c| (&c[0], &c[1])).collect(),
        Resp::Map { entries, .. } => entries.iter().map(|(k, v)| (k, v)).collect(),
        _ => return None,
    };
    let (_, value) = pairs.into_iter().find(|(k, _)| text(k).is_some_and(|t| t.eq_ignore_ascii_case(field)))?;
    let n = text(value)?.trim().parse::<f64>().ok()?;
    n.is_finite().then_some(n as i64)
}

/// The number `field` of an aggregation's one row (`[1, [field, n]]` in RESP2; in RESP3 a map
/// with `results: [{extra_attributes: {field: n}}]`). No row: 0.
fn aggregated(reply: &Resp, field: &str) -> Option<i64> {
    let text = |r: &Resp| match r {
        Resp::Str { v } => v.to_vec().ok().map(|b| String::from_utf8_lossy(&b).into_owned()),
        Resp::Status { v } => Some(v.clone()),
        _ => None,
    };
    let row = match reply {
        Resp::Array { items, .. } => match items.as_slice() {
            [_] => return Some(0),
            [_, row] => row,
            _ => return None,
        },
        Resp::Map { entries, .. } => {
            let (_, results) = entries.iter().find(|(k, _)| text(k).as_deref() == Some("results"))?;
            let Resp::Array { items, .. } = results else { return None };
            let Some(Resp::Map { entries, .. }) = items.first() else {
                return items.is_empty().then_some(0);
            };
            let (_, extra) = entries.iter().find(|(k, _)| text(k).as_deref() == Some("extra_attributes"))?;
            extra
        }
        _ => return None,
    };
    field_number(row, field)
}

/// A list with nothing to size it beforehand ([`NOT_COUNTED`], `FT.TAGVALS`) cut to `max` rows:
/// the number of rows it had, when it was cut. `FT.SYNDUMP` gives a word and its groups, two
/// elements a row in RESP2.
pub(super) fn cut_rows(name: &str, reply: &mut Resp, max: usize) -> Option<usize> {
    if !NOT_COUNTED.contains(&name) && name != "FT.TAGVALS" {
        return None;
    }
    let per = if name == "FT.SYNDUMP" { 2 } else { 1 };
    match reply {
        Resp::Array { items, omitted } | Resp::Set { items, omitted } => {
            let rows = (items.len() + *omitted).div_ceil(per);
            (rows > max).then(|| {
                items.truncate(max * per);
                *omitted = 0;
                rows
            })
        }
        Resp::Map { entries, omitted } => {
            let rows = entries.len() + *omitted;
            (rows > max).then(|| {
                entries.truncate(max);
                *omitted = 0;
                rows
            })
        }
        _ => None,
    }
}

/// The number of documents in `FT.SEARCH … LIMIT 0 0`'s reply.
fn matched(reply: &Resp) -> Option<i64> {
    match reply {
        Resp::Array { items, .. } => items.first().and_then(sum_of),
        r => field_number(r, TOTAL),
    }
}

/// The sum of the numbers in a reply: one, or an array of them (`JSON.DEBUG MEMORY`,
/// `JSON.OBJLEN` with a `$` path; `nil` where a match isn't of the kind asked about).
fn sum_of(reply: &Resp) -> Option<i64> {
    match reply {
        Resp::Nil => Some(0),
        Resp::Int { v } => v.parse().ok(),
        Resp::Array { items, omitted: 0 } => items.iter().map(sum_of).sum(),
        _ => None,
    }
}

/// Lowers each count at `at` to `max` unless `fits`. Whether one was changed.
fn lower(argv: &mut [Vec<u8>], at: &[usize], max: i64, fits: impl Fn(i64) -> bool) -> bool {
    let mut changed = false;
    for &i in at {
        if int(&argv[i]).is_none_or(|n| !fits(n)) {
            argv[i] = max.to_string().into_bytes();
            changed = true;
        }
    }
    changed
}

fn words(list: &[&str]) -> Vec<Vec<u8>> {
    list.iter().map(|w| w.as_bytes().to_vec()).collect()
}

/// Sets what a module's read may return before it runs (see the module's description). `name`:
/// the command's name in upper case, one [`super::guard::redis::known_module_read`] knows.
pub(super) async fn bound(ctx: &Ctx<'_>, kv: &dyn KeyValueConnection, db: u32, name: &str, mut argv: Vec<Vec<u8>>) -> DbResult<Bounded> {
    let max = ctx.limits.max_rows.max(1) as i64;
    let max_bytes = ctx.limits.max_bytes as i64;
    let unreadable = |_| deny(tra!(AGENT_MCP_CANT_READ_MODULE_ARGUMENTS, name), tras!(AGENT_MCP_CANT_READ_MODULE_ARGUMENTS_HINT));
    let too_much = |what: String, hint: &str| {
        deny(
            tra!(AGENT_MCP_WHAT_MORE_THAN_AGENTS_CAN, what, max, max_kb = max_bytes / 1024),
            hint,
        )
    };
    let lowered = |what: &str| Some(tra!(AGENT_MCP_WHAT_WAS_LOWERED_LIMIT_MAX, what, max));
    // Asks the server a question whose answer is a number; refused when it doesn't give one.
    let ask = |line: String, field: Option<&'static str>| async move {
        let reply = kv.command(db, &line).await?.reply;
        let ask = line.split(' ').take(2).collect::<Vec<_>>().join(" ");
        let n = match (&reply, field) {
            (Resp::Error { v }, _) => return Err(deny(tra!(AGENT_MCP_CANT_TELL_HOW_MUCH, name, ask, error = v), tras!(AGENT_MCP_CANT_TELL_HOW_MUCH_HINT))),
            (r, Some(TOTAL)) => matched(r),
            (r, Some(COUNTED)) => aggregated(r, COUNTED),
            (Resp::Array { items, omitted } | Resp::Set { items, omitted }, None) => Some((items.len() + omitted) as i64),
            (r, Some(f)) => field_number(r, f),
            (r, None) => sum_of(r),
        };
        n.ok_or_else(|| deny(tra!(AGENT_MCP_CANT_TELL_HOW_MUCH, name, ask, error = "?"), tras!(AGENT_MCP_CANT_TELL_HOW_MUCH_HINT)))
    };
    if SMALL.contains(&name) || NOT_COUNTED.contains(&name) {
        return Ok(Bounded::Run(argv, None));
    }
    let note = match name {
        "FT.GET" | "FT.MGET" => return Ok(Bounded::ByKeys(argv)),
        "FT.SEARCH" | "FT.AGGREGATE" | "FT.PROFILE" => {
            let (aggregate, from) = match name {
                "FT.PROFILE" => profiled(&argv).map_err(unreadable)?,
                n => (n == "FT.AGGREGATE", 3),
            };
            if aggregate {
                let s = aggregate_limits(&argv, from).map_err(unreadable)?;
                if s.tolist {
                    // One row can hold a value of every document the query matches: counted
                    // first, by the same query with the options that decide what it matches.
                    let mut line = vec!["FT.SEARCH".to_owned(), quote_arg(&argv[1]), quote_arg(&argv[from - 1])];
                    line.extend(s.query.iter().flat_map(|r| argv[r.clone()].iter().map(|a| quote_arg(a))));
                    line.extend(["LIMIT", "0", "0"].map(str::to_owned));
                    let docs = ask(line.join(" "), Some(TOTAL)).await?;
                    if docs > max {
                        return Err(too_much(tra!(AGENT_MCP_QUERY_MATCHES_DOCS_TOLIST, docs, name), tras!(AGENT_MCP_TOLIST_HINT)));
                    }
                }
                // `MAX 0` sorts everything. The server refuses a sample size under 0.
                let mut changed = lower(&mut argv, &s.limits, max, |n| (0..=max).contains(&n));
                changed |= lower(&mut argv, &s.maxes, max, |n| (1..=max).contains(&n));
                if !s.last {
                    argv.extend(words(&["LIMIT", "0"]));
                    argv.push(max.to_string().into_bytes());
                    changed = true;
                }
                let sampled = lower(&mut argv, &s.samples, max, |n| n <= max);
                match (changed, sampled) {
                    (_, false) => changed.then(|| lowered("LIMIT ")).flatten(),
                    (false, true) => lowered("RANDOM_SAMPLE "),
                    (true, true) => lowered("LIMIT / RANDOM_SAMPLE "),
                }
            } else {
                let limits = search_limits(&argv, from).map_err(unreadable)?;
                // Ten results without a LIMIT.
                let changed = if limits.is_empty() && max < 10 {
                    argv.extend(words(&["LIMIT", "0"]));
                    argv.push(max.to_string().into_bytes());
                    true
                } else {
                    lower(&mut argv, &limits, max, |n| (0..=max).contains(&n))
                };
                changed.then(|| lowered("LIMIT ")).flatten()
            }
        }
        "FT.CURSOR" => {
            // `FT.CURSOR READ index cursor [COUNT n]`: without a count, as many as the
            // aggregation that made the cursor asked for.
            let changed = match argv.len() {
                4 => {
                    argv.push(b"COUNT".to_vec());
                    argv.push(max.to_string().into_bytes());
                    true
                }
                6 if is(&argv[4], "COUNT").map_err(unreadable)? && int(&argv[5]).is_some() => lower(&mut argv, &[5], max, |n| (1..=max).contains(&n)),
                _ => return Err(unreadable(Unreadable)),
            };
            changed.then(|| lowered("COUNT ")).flatten()
        }
        "FT.SUGGET" => {
            let mut a = Args::new(&argv, 3);
            let mut at = Vec::new();
            while !a.done() {
                if a.word("MAX").map_err(unreadable)? {
                    at.push(a.int().map_err(unreadable)?);
                } else if !a.one_of(&["FUZZY", "WITHSCORES", "WITHPAYLOADS"]).map_err(unreadable)? {
                    return Err(unreadable(Unreadable));
                }
            }
            // Five suggestions without a MAX.
            let changed = if at.is_empty() && max < 5 {
                argv.push(b"MAX".to_vec());
                argv.push(max.to_string().into_bytes());
                true
            } else {
                lower(&mut argv, &at, max, |n| (1..=max).contains(&n))
            };
            changed.then(|| lowered("MAX ")).flatten()
        }
        "FT.TAGVALS" => {
            if argv.len() != 3 {
                return Err(unreadable(Unreadable));
            }
            let docs = ask(format!("FT.INFO {}", quote_arg(&argv[1])), Some("num_docs")).await?;
            if docs > TAGVALS_DOCS {
                // Counted by whole values of the field: a document's "a,b" is one. TAGVALS lists
                // "a" and "b", so the list can be longer; it is cut when it comes.
                let field = [b"@".as_slice(), &argv[2]].concat();
                let line = format!("FT.AGGREGATE {} * GROUPBY 1 {} GROUPBY 0 REDUCE COUNT 0 AS {COUNTED}", quote_arg(&argv[1]), quote_arg(&field));
                let values = ask(line, Some(COUNTED)).await?;
                if values > max {
                    let field = String::from_utf8_lossy(&argv[2]).into_owned();
                    return Err(too_much(tra!(AGENT_MCP_FIELD_HAS_VALUES, field, values, name), tras!(AGENT_MCP_TAGVALS_HINT)));
                }
            }
            None
        }
        "FT.SPELLCHECK" => {
            let mut a = Args::new(&argv, 3);
            let mut distance = 1;
            while !a.done() {
                if a.word("DISTANCE").map_err(unreadable)? {
                    distance = int(&argv[a.int().map_err(unreadable)?]).unwrap_or(0);
                } else if a.word("TERMS").map_err(unreadable)? {
                    if !a.one_of(&["INCLUDE", "EXCLUDE"]).map_err(unreadable)? {
                        return Err(unreadable(Unreadable));
                    }
                    a.skip(1).map_err(unreadable)?;
                } else if a.word("DIALECT").map_err(unreadable)? {
                    a.skip(1).map_err(unreadable)?;
                } else {
                    return Err(unreadable(Unreadable));
                }
            }
            // One edit away from a word is a few dozen words at most; four away can be every
            // word of the index.
            if distance > 1 {
                let terms = ask(format!("FT.INFO {}", quote_arg(&argv[1])), Some("num_terms")).await?;
                if terms > max {
                    return Err(too_much(tra!(AGENT_MCP_INDEX_HAS_TERMS, terms, name), tras!(AGENT_MCP_SPELLCHECK_HINT)));
                }
            }
            None
        }
        "TS.RANGE" | "TS.REVRANGE" => {
            let o = ts_options(&argv, 4, false).map_err(unreadable)?;
            let changed = match o.count {
                Some(at) => lower(&mut argv, &[at], max, |n| (1..=max).contains(&n)),
                None => {
                    argv.push(b"COUNT".to_vec());
                    argv.push(max.to_string().into_bytes());
                    true
                }
            };
            changed.then(|| lowered("COUNT ")).flatten()
        }
        "TS.MRANGE" | "TS.MREVRANGE" | "TS.MGET" => {
            let multi_range = name != "TS.MGET";
            let o = ts_options(&argv, if multi_range { 3 } else { 1 }, true).map_err(unreadable)?;
            let Some((filter, exprs)) = o.filter else {
                return Err(unreadable(Unreadable));
            };
            let line = std::iter::once("TS.QUERYINDEX".to_owned()).chain(argv[exprs].iter().map(|a| quote_arg(a))).collect::<Vec<_>>().join(" ");
            let series = ask(line, None).await?;
            if series > max {
                return Err(too_much(tra!(AGENT_MCP_NAME_WOULD_READ_SERIES, name, series), tras!(AGENT_MCP_NARROW_FILTER_HINT)));
            }
            if !multi_range || series == 0 {
                None
            } else {
                let each = (max / series).max(1);
                let changed = match o.count {
                    Some(at) => lower(&mut argv, &[at], each, |n| (1..=each).contains(&n)),
                    None => {
                        argv.splice(filter..filter, [b"COUNT".to_vec(), each.to_string().into_bytes()]);
                        true
                    }
                };
                changed.then(|| tra!(AGENT_MCP_COUNT_PER_SERIES, count = each, series, max))
            }
        }
        "TS.INFO" => {
            match argv.len() {
                2 => {}
                3 if is(&argv[2], "DEBUG").map_err(unreadable)? => {
                    let chunks = ask(format!("TS.INFO {}", quote_arg(&argv[1])), Some("chunkCount")).await?;
                    if chunks > max {
                        return Err(too_much(tra!(AGENT_MCP_NAME_WOULD_RETURN_ITEMS_ITEMS, name, items = chunks), tras!(AGENT_MCP_TS_INFO_WITHOUT_DEBUG)));
                    }
                }
                _ => return Err(unreadable(Unreadable)),
            }
            None
        }
        "TOPK.LIST" => {
            match argv.len() {
                2 => {}
                3 if is(&argv[2], "WITHCOUNT").map_err(unreadable)? => {}
                _ => return Err(unreadable(Unreadable)),
            }
            let k = ask(format!("TOPK.INFO {}", quote_arg(&argv[1])), Some("k")).await?;
            if k > max {
                return Err(too_much(tra!(AGENT_MCP_NAME_WOULD_RETURN_ITEMS_ITEMS, name, items = k), tras!(AGENT_MCP_TOPK_QUERY_HINT)));
            }
            None
        }
        "VSIM" => {
            let o = vsim_counts(&argv).map_err(unreadable)?;
            let mut notes = Vec::new();
            // Ten elements without a COUNT.
            let changed = if o.count.is_empty() && max < 10 {
                argv.push(b"COUNT".to_vec());
                argv.push(max.to_string().into_bytes());
                true
            } else {
                lower(&mut argv, &o.count, max, |n| (1..=max).contains(&n))
            };
            if changed {
                notes.extend(lowered("COUNT "));
            }
            let ef = VSIM_EF.max(max);
            if lower(&mut argv, &o.ef, ef, |n| (1..=ef).contains(&n)) {
                notes.push(tra!(AGENT_MCP_OPTION_LOWERED_TO, option = "EF", to = ef));
            }
            let filter_ef = max * 100;
            if lower(&mut argv, &o.filter_ef, filter_ef, |n| (1..=filter_ef).contains(&n)) {
                notes.push(tra!(AGENT_MCP_OPTION_LOWERED_TO, option = "FILTER-EF", to = filter_ef));
            }
            (!notes.is_empty()).then(|| notes.join(tras!(AGENT_MCP_LIST_SEP)))
        }
        "VRANGE" => {
            // Every element in the range without a count, or with a negative one.
            let changed = match argv.len() {
                4 => {
                    argv.push(max.to_string().into_bytes());
                    true
                }
                5 if int(&argv[4]).is_some() => lower(&mut argv, &[4], max, |n| (0..=max).contains(&n)),
                _ => return Err(unreadable(Unreadable)),
            };
            changed.then(|| lowered("COUNT ")).flatten()
        }
        "VRANDMEMBER" => {
            let changed = match argv.len() {
                2 => false,
                3 => {
                    let n = int(&argv[2]).ok_or(Unreadable).map_err(unreadable)?;
                    if n.abs() > max {
                        argv[2] = (if n < 0 { -max } else { max }).to_string().into_bytes();
                    }
                    n.abs() > max
                }
                _ => return Err(unreadable(Unreadable)),
            };
            changed.then(|| lowered("COUNT ")).flatten()
        }
        n if n.starts_with("JSON.") => {
            json_bound(ctx, kv, db, name, &argv).await?;
            None
        }
        _ => return Err(unreadable(Unreadable)),
    };
    Ok(Bounded::Run(argv, note))
}

/// A JSON command runs when what it reads is small enough: the documents by the memory they take,
/// or, for a big one, the parts its paths name.
async fn json_bound(ctx: &Ctx<'_>, kv: &dyn KeyValueConnection, db: u32, name: &str, argv: &[Vec<u8>]) -> DbResult<()> {
    let max = ctx.limits.max_rows.max(1) as i64;
    let max_bytes = ctx.limits.max_bytes as i64;
    let budget = max_bytes.saturating_mul(JSON_MEMORY_PER_BYTE);
    let (keys, paths, reply) = json_parts(name, argv)
        .map_err(|_| deny(tra!(AGENT_MCP_CANT_READ_MODULE_ARGUMENTS, name), tras!(AGENT_MCP_CANT_READ_MODULE_ARGUMENTS_HINT)))?;
    let places = keys.len() * paths.len();
    if places > MAX_PLACES {
        return Err(deny(tra!(AGENT_MCP_NAME_READS_PLACES, name, places, most = MAX_PLACES), tras!(AGENT_MCP_SPLIT_INTO_SEVERAL_CALLS)));
    }
    let too_big = |kb: i64| {
        deny(
            tra!(AGENT_MCP_WHAT_MORE_THAN_AGENTS_CAN, what = tra!(AGENT_MCP_NAME_WOULD_READ_JSON_KB, name, kb), max, max_kb = max_bytes / 1024),
            tras!(AGENT_MCP_JSON_READ_PART_HINT),
        )
    };
    let ask = |line: String| async move {
        let reply = kv.command(db, &line).await?.reply;
        let ask = line.split(' ').take(2).collect::<Vec<_>>().join(" ");
        match (&reply, sum_of(&reply)) {
            (_, Some(n)) => Ok(n),
            (Resp::Error { v }, _) => Err(deny(tra!(AGENT_MCP_CANT_TELL_HOW_MUCH, name, ask, error = v), tras!(AGENT_MCP_CANT_TELL_HOW_MUCH_HINT))),
            _ => Err(deny(tra!(AGENT_MCP_CANT_TELL_HOW_MUCH, name, ask, error = "?"), tras!(AGENT_MCP_CANT_TELL_HOW_MUCH_HINT))),
        }
    };
    let mut total = 0i64;
    for key in keys {
        let info = kv.key_info(db, &KvBytes::from_vec(key.to_vec())).await?;
        // Missing, or not a document: the command returns nothing, or an error.
        if info.key_type != JSON_TYPE {
            continue;
        }
        let memory = match info.memory {
            Some(m) => i64::try_from(m).unwrap_or(i64::MAX),
            None => ask(format!("JSON.DEBUG MEMORY {}", quote_arg(key))).await?,
        };
        for path in &paths {
            let one = one_place(path);
            // Many places in a big document: even the sizes of all of them are a long reply.
            if !one && memory > max_bytes {
                return Err(too_big(memory / 1024));
            }
            match reply {
                JsonReply::PerMatch => {}
                JsonReply::Names if one => {
                    let names = ask(format!("JSON.OBJLEN {} {}", quote_arg(key), quote_arg(path))).await?;
                    if names > max {
                        return Err(deny(
                            tra!(AGENT_MCP_WHAT_MORE_THAN_AGENTS_CAN, what = tra!(AGENT_MCP_NAME_WOULD_RETURN_ITEMS_ITEMS, name, items = names), max, max_kb = max_bytes / 1024),
                            tras!(AGENT_MCP_JSON_READ_PART_HINT),
                        ));
                    }
                }
                JsonReply::Names => {}
                JsonReply::Values if one && places == 1 && memory <= budget => total += memory,
                JsonReply::Values => total += ask(format!("JSON.DEBUG MEMORY {} {}", quote_arg(key), quote_arg(path))).await?,
            }
        }
    }
    if total > budget {
        return Err(too_big(total / 1024));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn argv(line: &str) -> Vec<Vec<u8>> {
        crate::drivers::redis::split_args(line).unwrap()
    }

    #[test]
    fn keywords_and_numbers() {
        assert_eq!(is(b"limit", "LIMIT"), Ok(true));
        assert_eq!(is(b"LIMITS", "LIMIT"), Ok(false));
        assert_eq!(is(b"LIMIT\x00", "LIMIT"), Err(Unreadable));
        assert_eq!(is(b"x\x00LIMIT", "LIMIT"), Ok(false));
        assert_eq!(int(b"20"), Some(20));
        assert_eq!(int(b"-1"), Some(-1));
        for odd in [&b"+1"[..], b" 1", b"1 ", b"0x10", b"1\x00", b"", b"-", b"1e3"] {
            assert_eq!(int(odd), None, "{odd:?}");
        }
    }

    #[test]
    fn search_options() {
        let limits = |line: &str| search_limits(&argv(line), 3);
        assert_eq!(limits("FT.SEARCH i *"), Ok(vec![]));
        assert_eq!(limits("FT.SEARCH i * LIMIT 0 5000"), Ok(vec![5]));
        assert_eq!(limits("FT.SEARCH i * limit 0 1 LIMIT 0 2"), Ok(vec![5, 8]));
        assert_eq!(
            limits("FT.SEARCH i @t:{a} RETURN 3 a AS b SORTBY n DESC LIMIT 0 10 PARAMS 2 v x DIALECT 2"),
            Ok(vec![13])
        );
        assert_eq!(limits("FT.SEARCH i * SUMMARIZE FIELDS 1 body FRAGS 3 LEN 20 LIMIT 0 9"), Ok(vec![13]));
        assert_eq!(limits("FT.SEARCH i * HIGHLIGHT TAGS <b> </b> FILTER n 1 2 GEOFILTER g 1 2 3 km"), Ok(vec![]));
        // RETURN 5 swallows the LIMIT that follows… and wants more.
        for odd in [
            "FT.SEARCH i * RETURN 5 body LIMIT 0 5000",
            "FT.SEARCH i * \"LIMIT\\x00\" 0 5000",
            "FT.SEARCH i * LIMIT 0",
            "FT.SEARCH i * LIMIT 0 +5",
            "FT.SEARCH i * NOSUCHOPTION",
        ] {
            assert_eq!(limits(odd), Err(Unreadable), "{odd}");
        }
    }

    #[test]
    fn aggregate_steps() {
        let steps = |line: &str| aggregate_limits(&argv(line), 3).map(|s| (s.limits, s.maxes, s.last));
        assert_eq!(steps("FT.AGGREGATE i * LOAD 1 @body"), Ok((vec![], vec![], false)));
        assert_eq!(steps("FT.AGGREGATE i * LOAD 3 @body LIMIT 0"), Ok((vec![], vec![], false)));
        assert_eq!(
            steps("FT.AGGREGATE i * GROUPBY 1 @t REDUCE COUNT 0 AS n SORTBY 2 @n DESC MAX 10"),
            Ok((vec![], vec![16], true))
        );
        assert_eq!(steps("FT.AGGREGATE i * LIMIT 0 5 GROUPBY 1 @t"), Ok((vec![5], vec![], false)));
        assert_eq!(steps("FT.AGGREGATE i * LOAD * APPLY upper(@a) AS b FILTER @n>1 LIMIT 0 5 WITHCURSOR COUNT 2"), Ok((vec![13], vec![], true)));
        // The reducers that put many values into one row.
        let all = |line: &str| aggregate_limits(&argv(line), 3);
        let s = all("FT.AGGREGATE i @t:{$v} VERBATIM PARAMS 2 v x DIALECT 2 GROUPBY 1 @a REDUCE ToList 1 @t AS l REDUCE RANDOM_SAMPLE 2 @t 50 AS s").unwrap();
        assert!(s.tolist);
        assert_eq!(s.samples, vec![23]);
        assert_eq!(s.query, vec![3..4, 4..8, 8..10]);
        assert!(!all("FT.AGGREGATE i * GROUPBY 1 @a REDUCE COUNT 0 AS n REDUCE FIRST_VALUE 1 @t").unwrap().tolist);
        for odd in ["FT.AGGREGATE i * GROUPBY 0 REDUCE RANDOM_SAMPLE 3 @t 5 x", "FT.AGGREGATE i * GROUPBY 0 REDUCE RANDOM_SAMPLE 2 @t +5", "FT.AGGREGATE i * GROUPBY 0 REDUCE \"TOLIST\\x00\" 1 @t"] {
            assert_eq!(all(odd), Err(Unreadable), "{odd}");
        }
        for odd in ["FT.AGGREGATE i * LOAD 1 @body \"LIMIT\\x00\" 0 5000", "FT.AGGREGATE i * GROUPBY 1 @t REDUCE COUNT", "FT.AGGREGATE i * NOSUCHSTEP"] {
            assert_eq!(steps(odd), Err(Unreadable), "{odd}");
        }
        assert_eq!(profiled(&argv("FT.PROFILE i SEARCH LIMITED QUERY * LIMIT 0 1")), Ok((false, 6)));
        assert_eq!(profiled(&argv("FT.PROFILE i AGGREGATE QUERY *")), Ok((true, 5)));
        assert_eq!(profiled(&argv("FT.PROFILE i HYBRID QUERY *")), Err(Unreadable));
    }

    #[test]
    fn time_series_options() {
        let range = |line: &str| ts_options(&argv(line), 4, false);
        let multi = |line: &str| ts_options(&argv(line), 3, true);
        assert_eq!(range("TS.RANGE k - +"), Ok(TsOptions::default()));
        assert_eq!(range("TS.RANGE k - + COUNT 5").map(|o| o.count), Ok(Some(5)));
        assert_eq!(range("TS.RANGE k - + LATEST FILTER_BY_TS 1 2 3 FILTER_BY_VALUE 0 9 ALIGN start AGGREGATION count 10 BUCKETTIMESTAMP mid EMPTY").map(|o| o.count), Ok(None));
        assert_eq!(multi("TS.MRANGE - + FILTER a=b").map(|o| o.filter), Ok(Some((3, 4..5))));
        assert_eq!(multi("TS.MRANGE - + WITHLABELS COUNT 2 FILTER a=b c!= GROUPBY a REDUCE count").map(|o| (o.count, o.filter)), Ok((Some(5), Some((6, 7..9)))));
        assert_eq!(multi("TS.MRANGE - + SELECTED_LABELS a b FILTER a=b").map(|o| o.filter), Ok(Some((6, 7..8))));
        for odd in [
            "TS.RANGE k - + COUNT",
            "TS.RANGE k - + COUNT 1 COUNT 2",
            "TS.RANGE k - + ALIGN COUNT 1000",
            "TS.RANGE count - +",
            "TS.RANGE k - + NOSUCH",
            "TS.RANGE k - + \"COUNT\\x00\" 5",
        ] {
            assert_eq!(range(odd), Err(Unreadable), "{odd}");
        }
        for odd in ["TS.MRANGE - +", "TS.MRANGE - + FILTER a=b COUNT 1000", "TS.MRANGE - + FILTER nolabel", "TS.MRANGE - + SELECTED_LABELS count FILTER a=b", "TS.MRANGE - + FILTER a=b GROUPBY a REDUCE"] {
            assert_eq!(multi(odd), Err(Unreadable), "{odd}");
        }
        assert!(ts_options(&argv("TS.MGET WITHLABELS FILTER a=b"), 1, true).is_ok());
    }

    #[test]
    fn vector_queries() {
        assert_eq!(vsim_counts(&argv("VSIM v ELE e")), Ok(VsimOptions::default()));
        assert_eq!(
            vsim_counts(&argv("VSIM v VALUES 2 0.1 0.2 WITHSCORES COUNT 5 FILTER '.a == 1' EF 50 FILTER-EF 900")),
            Ok(VsimOptions { count: vec![8], ef: vec![12], filter_ef: vec![14] })
        );
        assert_eq!(vsim_counts(&argv("VSIM v ELE e EF 1e6")), Err(Unreadable));
        assert_eq!(vsim_counts(&argv("VSIM v VALUES 3 0.1 0.2")), Err(Unreadable));
        assert_eq!(vsim_counts(&argv("VSIM v ELE e NOSUCH")), Err(Unreadable));
    }

    #[test]
    fn json_places() {
        let parts = |line: &str| {
            let a = argv(line);
            let name = String::from_utf8(a[0].clone()).unwrap();
            json_parts(&name, &a).map(|(k, p, r)| (k.into_iter().map(<[u8]>::to_vec).collect::<Vec<_>>(), p.into_iter().map(<[u8]>::to_vec).collect::<Vec<_>>(), r))
        };
        let v = |s: &[&str]| s.iter().map(|s| s.as_bytes().to_vec()).collect::<Vec<_>>();
        assert_eq!(parts("JSON.GET k"), Ok((v(&["k"]), v(&["."]), JsonReply::Values)));
        assert_eq!(parts("JSON.GET k INDENT \"\\t\" NEWLINE \"\\n\" SPACE \" \" $.a $.b"), Ok((v(&["k"]), v(&["$.a", "$.b"]), JsonReply::Values)));
        assert_eq!(parts("JSON.MGET a b $.x"), Ok((v(&["a", "b"]), v(&["$.x"]), JsonReply::Values)));
        assert_eq!(parts("JSON.ARRINDEX k $.n 2 0 -1"), Ok((v(&["k"]), v(&["$.n"]), JsonReply::PerMatch)));
        assert_eq!(parts("JSON.DEBUG MEMORY k"), Ok((v(&["k"]), v(&["."]), JsonReply::PerMatch)));
        for odd in ["JSON.GET k INDENT 123456789", "JSON.GET k \"INDENT\\x00\" x", "JSON.TYPE k $ extra", "JSON.MGET k"] {
            assert_eq!(parts(odd), Err(Unreadable), "{odd}");
        }
        for one in [&b"."[..], b".a.b", b"..a", b"$", b"$.a[0]", b"$[\"a b\"]"] {
            assert!(one_place(one), "{one:?}");
        }
        for many in [&b"$..a"[..], b"$.*", b"$.a[*]", b"$.a[0:2]", b"$.a[0,1]", b"$.a[?(@.x>1)]"] {
            assert!(!one_place(many), "{many:?}");
        }
    }

    #[test]
    fn numbers_in_replies() {
        let s = |t: &str| Resp::Str { v: KvBytes::text(t) };
        let i = |n: i64| Resp::Int { v: n.to_string() };
        let info = Resp::Array { items: vec![s("index_name"), s("i"), s("num_docs"), s("60"), s("k"), i(50)], omitted: 0 };
        assert_eq!(field_number(&info, "num_docs"), Some(60));
        assert_eq!(field_number(&info, "K"), Some(50));
        assert_eq!(field_number(&info, "num_terms"), None);
        assert_eq!(sum_of(&Resp::Array { items: vec![i(3), Resp::Nil, i(4)], omitted: 0 }), Some(7));
        assert_eq!(sum_of(&s("x")), None);
        // How many documents a search matches, in RESP2 and RESP3.
        assert_eq!(matched(&Resp::Array { items: vec![i(60)], omitted: 0 }), Some(60));
        let resp3 = Resp::Map { entries: vec![(s("attributes"), Resp::Array { items: vec![], omitted: 0 }), (s("total_results"), i(60)), (s("results"), Resp::Array { items: vec![], omitted: 0 })], omitted: 0 };
        assert_eq!(matched(&resp3), Some(60));
        assert_eq!(matched(&s("x")), None);
        // The one row of an aggregation that counts.
        let row = Resp::Array { items: vec![i(1), Resp::Array { items: vec![s("dbc_values"), s("3")], omitted: 0 }], omitted: 0 };
        assert_eq!(aggregated(&row, COUNTED), Some(3));
        assert_eq!(aggregated(&Resp::Array { items: vec![i(0)], omitted: 0 }, COUNTED), Some(0));
        let extra = Resp::Map { entries: vec![(s("extra_attributes"), Resp::Map { entries: vec![(s("dbc_values"), s("3"))], omitted: 0 }), (s("values"), Resp::Array { items: vec![], omitted: 0 })], omitted: 0 };
        let resp3 = Resp::Map { entries: vec![(s("results"), Resp::Array { items: vec![extra], omitted: 0 }), (s("total_results"), i(1))], omitted: 0 };
        assert_eq!(aggregated(&resp3, COUNTED), Some(3));
        assert_eq!(aggregated(&s("x"), COUNTED), None);
    }

    #[test]
    fn lists_cut_to_the_row_limit() {
        let s = |t: &str| Resp::Str { v: KvBytes::text(t) };
        let list = |n: usize| Resp::Array { items: (0..n).map(|i| s(&format!("v{i}"))).collect(), omitted: 0 };
        let len = |r: &Resp| match r {
            Resp::Array { items, .. } | Resp::Set { items, .. } => items.len(),
            Resp::Map { entries, .. } => entries.len(),
            _ => 0,
        };
        for name in ["FT.TAGVALS", "FT.DICTDUMP", "TS.QUERYINDEX"] {
            let mut r = list(30);
            assert_eq!(cut_rows(name, &mut r, 20), Some(30), "{name}");
            assert_eq!(len(&r), 20);
            let mut r = list(20);
            assert_eq!(cut_rows(name, &mut r, 20), None, "{name}");
        }
        // A word and its groups make a row.
        let mut r = list(60);
        assert_eq!(cut_rows("FT.SYNDUMP", &mut r, 20), Some(30));
        assert_eq!(len(&r), 40);
        let mut r = Resp::Map { entries: (0..30).map(|i| (s(&format!("w{i}")), list(1))).collect(), omitted: 0 };
        assert_eq!(cut_rows("FT.SYNDUMP", &mut r, 20), Some(30));
        assert_eq!(len(&r), 20);
        let mut r = Resp::Set { items: (0..30).map(|i| s(&format!("t{i}"))).collect(), omitted: 0 };
        assert_eq!(cut_rows("FT.TAGVALS", &mut r, 20), Some(30));
        // Commands with a count of their own aren't cut here.
        let mut r = list(30);
        assert_eq!(cut_rows("FT.SEARCH", &mut r, 20), None);
        assert_eq!(len(&r), 30);
    }
}
