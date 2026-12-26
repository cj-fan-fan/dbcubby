//! MongoDB expressions over sensitive data (2.0.0). Masking hides a sensitive field by its path
//! and, anywhere in a document, by its name ([`super::sensitive::mask_doc`]: marking `email`
//! hides `Email`, `profile.email`, `contacts[].email` too). Some operators take a value out of
//! reach of its name: `$objectToArray` turns names into values, `$toString` / `$convert` on
//! MongoDB 8 turn a whole object or array into JSON text, `$toHashedIndexKey` hashes it. So while
//! anything is marked on what a read gives (a collection's fields, or the names a view carries
//! from the collections under it), the AI's filters, projections and pipelines:
//!
//! - only use the operators of [`OPERATORS`]: those of MongoDB 4.4 to 8.x that keep field names
//!   as names. One not on the list (a newer server's too) is refused;
//! - get `$toString` and `$convert` to text rewritten before they run, on MongoDB 8 and later:
//!   an object or an array gives [`HIDDEN`], anything else converts as before (7 and earlier
//!   refuse objects themselves);
//! - make no field, object key or variable named like a sensitive field ([`made_name`]): with one
//!   the query could compare a value it chooses with a field hidden by name
//!   (`{$gt: ["$alt", {email: "am"}]}`) and find it out one guess at a time.
//!
//! Hiding by name comes with marking a field, it isn't a mark of its own: the object holding such
//! a field (`alt`) can still be sorted or grouped on, or compared with objects that are already
//! there (other documents, another collection without marks), which shows whether two are the
//! same or which comes first. Marking the object itself, or the same name on the other
//! collection, stops that too.
//!
//! Collections with nothing marked are not affected.

use std::time::Duration;

use mongodb::bson::{doc, Bson, Document};

use super::guard::mongo::{READ_STAGES, SEARCH_STAGES};
use super::sensitive::HIDDEN;

/// The operators known here: query and projection operators, expression operators,
/// accumulators and window operators of MongoDB 4.4 to 8.x, less those that take values out of
/// reach of their names ([`AWAY`]), run JavaScript, hash or measure a whole object
/// (`$toHashedIndexKey`, `$bsonSize`), or test any field (`$jsonSchema`, `$text`).
pub const OPERATORS: &[&str] = &[
    // Query.
    "$eq", "$ne", "$gt", "$gte", "$lt", "$lte", "$in", "$nin", "$and", "$or", "$nor", "$not", "$exists", "$type",
    "$expr", "$mod", "$regex", "$options", "$all", "$elemMatch", "$size", "$bitsAllClear", "$bitsAllSet",
    "$bitsAnyClear", "$bitsAnySet", "$geoWithin", "$geoIntersects", "$near", "$nearSphere", "$box", "$center",
    "$centerSphere", "$geometry", "$maxDistance", "$minDistance", "$polygon", "$comment",
    // Projection and sort.
    "$slice", "$meta", "$natural",
    // Arithmetic.
    "$abs", "$add", "$ceil", "$divide", "$exp", "$floor", "$ln", "$log", "$log10", "$multiply", "$pow", "$round",
    "$sqrt", "$subtract", "$trunc",
    // Arrays.
    "$arrayElemAt", "$arrayToObject", "$concatArrays", "$filter", "$first", "$firstN", "$indexOfArray", "$isArray",
    "$last", "$lastN", "$map", "$maxN", "$minN", "$range", "$reduce", "$reverseArray", "$sortArray", "$zip",
    // Bits.
    "$bitAnd", "$bitNot", "$bitOr", "$bitXor",
    // Comparison and conditions.
    "$cmp", "$cond", "$ifNull", "$switch",
    // Sizes.
    "$binarySize",
    // Dates.
    "$dateAdd", "$dateDiff", "$dateFromParts", "$dateFromString", "$dateSubtract", "$dateToParts", "$dateToString",
    "$dateTrunc", "$dayOfMonth", "$dayOfWeek", "$dayOfYear", "$hour", "$isoDayOfWeek", "$isoWeek", "$isoWeekYear",
    "$millisecond", "$minute", "$month", "$second", "$toDate", "$week", "$year",
    // Literals, variables, random.
    "$literal", "$let", "$rand", "$sampleRate",
    // Objects and sets.
    "$mergeObjects", "$allElementsTrue", "$anyElementTrue", "$setDifference", "$setEquals", "$setIntersection",
    "$setIsSubset", "$setUnion",
    // Strings.
    "$concat", "$indexOfBytes", "$indexOfCP", "$ltrim", "$regexFind", "$regexFindAll", "$regexMatch", "$replaceOne",
    "$replaceAll", "$rtrim", "$split", "$strLenBytes", "$strLenCP", "$strcasecmp", "$substr", "$substrBytes",
    "$substrCP", "$toLower", "$toString", "$trim", "$toUpper",
    // Timestamps.
    "$tsIncrement", "$tsSecond",
    // Trigonometry.
    "$sin", "$cos", "$tan", "$asin", "$acos", "$atan", "$atan2", "$asinh", "$acosh", "$atanh", "$sinh", "$cosh",
    "$tanh", "$degreesToRadians", "$radiansToDegrees",
    // Types.
    "$convert", "$isNumber", "$toBool", "$toDecimal", "$toDouble", "$toInt", "$toLong", "$toObjectId", "$toUUID",
    // Accumulators.
    "$sum", "$avg", "$min", "$max", "$push", "$addToSet", "$count", "$stdDevPop", "$stdDevSamp", "$top", "$topN",
    "$bottom", "$bottomN", "$median", "$percentile",
    // Window operators.
    "$covariancePop", "$covarianceSamp", "$denseRank", "$derivative", "$documentNumber", "$expMovingAvg",
    "$integral", "$linearFill", "$locf", "$rank", "$shift",
];

/// Operators that give a value under a name worked out at run time, or a name as a value: the AI
/// can't use them on sensitive data; in a view they count as moving what they read.
pub const AWAY: &[&str] = &["$objectToArray", "$getField", "$setField", "$unsetField"];

/// What `{$meta: …}` may give: a score or the record's id, never a document's own values (an
/// index key or a sort key holds them under other names).
const META: &[&str] = &["textScore", "searchScore", "recordId", "geoNearDistance"];

/// The first operator in `v` not on [`OPERATORS`] (nor a stage of [`READ_STAGES`]), or a `$meta`
/// that gives values. A `$literal`'s contents are data, not operators.
pub fn unknown_operator(v: &Bson) -> Option<String> {
    unknown_in(v, &[], 0)
}

/// The same, with `also` known as well (a view's pipeline: [`AWAY`] is followed there).
pub fn unknown_operator_but(v: &Bson, also: &[&str]) -> Option<String> {
    unknown_in(v, also, 0)
}

fn unknown_in(v: &Bson, also: &[&str], depth: usize) -> Option<String> {
    if depth > 200 {
        return Some("…".into());
    }
    match v {
        Bson::Document(d) => d.iter().find_map(|(k, x)| {
            if k.starts_with('$') {
                // A search stage's options are Atlas Search's, not operators: what it searches is
                // checked on its own (nothing marked under it), before this.
                if k == "$literal" || SEARCH_STAGES.contains(&k.as_str()) {
                    return None;
                }
                if !OPERATORS.contains(&k.as_str()) && !READ_STAGES.contains(&k.as_str()) && !also.contains(&k.as_str()) {
                    return Some(k.clone());
                }
                if k == "$meta" && !matches!(x, Bson::String(s) if META.contains(&s.as_str())) {
                    let what = match x {
                        Bson::String(s) => format!("{{$meta: \"{s}\"}}"),
                        _ => "$meta".to_owned(),
                    };
                    return Some(what);
                }
            }
            unknown_in(x, also, depth + 1)
        }),
        Bson::Array(a) => a.iter().find_map(|x| unknown_in(x, also, depth + 1)),
        _ => None,
    }
}

/// Whether `v` converts something to text with `$toString` or `$convert` (outside `$literal`).
pub fn converts_to_text(v: &Bson) -> bool {
    text_operator(v).is_some()
}

/// The first `$toString` or `$convert` in `v` (outside `$literal`).
pub fn text_operator(v: &Bson) -> Option<&'static str> {
    match v {
        Bson::Document(d) => d.iter().find_map(|(k, x)| match k.as_str() {
            "$literal" => None,
            "$toString" => Some("$toString"),
            "$convert" => Some("$convert"),
            _ => text_operator(x),
        }),
        Bson::Array(a) => a.iter().find_map(text_operator),
        _ => None,
    }
}

/// `$convert`'s `to` names text: `Some(true)`; another type: `Some(false)`; not a constant (worked
/// out at run time, or not understood): `None`.
fn to_text(to: &Bson) -> Option<bool> {
    match to {
        // A field path or variable.
        Bson::String(s) if s.starts_with('$') => None,
        Bson::String(s) => Some(s == "string"),
        Bson::Int32(n) => Some(*n == 2),
        Bson::Int64(n) => Some(*n == 2),
        Bson::Double(n) => Some(*n == 2.0),
        // MongoDB 8: `{type: …, subtype: …}`.
        Bson::Document(d) if d.keys().all(|k| k == "type" || k == "subtype") => {
            if d.get("subtype").is_some_and(|s| !matches!(s, Bson::Int32(_) | Bson::Int64(_) | Bson::Double(_))) {
                return None;
            }
            d.get("type").and_then(to_text)
        }
        _ => None,
    }
}

/// The variable the rewrite below keeps the converted value in.
const TEXT_VAR: &str = "dbcText";

/// `{$let: {vars: {dbcText: x}, in: {$cond: {if: {$in: [{$type: "$$dbcText"}, ["object",
/// "array"]]}, then: HIDDEN, else: convert("$$dbcText")}}}}`: `x` is worked out once, and an
/// array written in (`[[1, 2]]`) stays one value.
fn hide_if_whole(x: Bson, convert: impl FnOnce(Bson) -> Bson) -> Bson {
    let var = Bson::String(format!("$${TEXT_VAR}"));
    Bson::Document(doc! {"$let": {
        "vars": {TEXT_VAR: x},
        "in": {"$cond": {
            "if": {"$in": [{"$type": var.clone()}, ["object", "array"]]},
            "then": HIDDEN,
            "else": convert(var),
        }},
    }})
}

/// Rewrites every `$toString` and `$convert` to text in `v`, nested ones too, so that an object
/// or array gives [`HIDDEN`] and anything else converts as before (`onNull`, `onError`, `format`
/// kept). Returns whether anything was rewritten; `Err` when `$convert`'s `to` isn't a constant
/// (what it converts to can't be told before it runs).
pub fn hide_objects_as_text(v: &mut Bson) -> Result<bool, String> {
    hide_in(v, 0)
}

fn hide_in(v: &mut Bson, depth: usize) -> Result<bool, String> {
    if depth > 200 {
        return Err("$toString".into());
    }
    match v {
        Bson::Document(d) => {
            if d.len() == 1 {
                if let Some(arg) = d.get_mut("$toString") {
                    // `{$toString: x}` or `{$toString: [x]}`.
                    let x = match arg {
                        Bson::Array(a) if a.len() == 1 => a.first_mut(),
                        Bson::Array(_) => None,
                        other => Some(other),
                    };
                    let Some(x) = x else { return Ok(false) };
                    hide_in(x, depth + 1)?;
                    let x = x.clone();
                    *v = hide_if_whole(x, |var| Bson::Document(doc! {"$toString": var}));
                    return Ok(true);
                }
                if let Some(Bson::Document(body)) = d.get_mut("$convert") {
                    let text = body.get("to").and_then(to_text).ok_or_else(|| "$convert".to_owned())?;
                    let mut any = false;
                    for k in ["input", "onError", "onNull"] {
                        if let Some(x) = body.get_mut(k) {
                            any |= hide_in(x, depth + 1)?;
                        }
                    }
                    if !text {
                        return Ok(any);
                    }
                    let x = body.get("input").cloned().unwrap_or(Bson::Null);
                    let mut body = body.clone();
                    *v = hide_if_whole(x, |var| {
                        body.insert("input", var);
                        Bson::Document(doc! {"$convert": body})
                    });
                    return Ok(true);
                }
                if d.contains_key("$convert") {
                    return Err("$convert".into());
                }
                if d.contains_key("$literal") {
                    return Ok(false);
                }
            }
            let mut any = false;
            for (k, x) in d.iter_mut() {
                if k == "$literal" {
                    continue;
                }
                any |= hide_in(x, depth + 1)?;
            }
            Ok(any)
        }
        Bson::Array(a) => {
            let mut any = false;
            for x in a.iter_mut() {
                any |= hide_in(x, depth + 1)?;
            }
            Ok(any)
        }
        _ => Ok(false),
    }
}

/// Whether `e` gives text it converts as it is, or only joins such text with `$concat`: a
/// `$toString` / `$convert` to text of something with no conversion in it, a field, a string
/// written in, a `$concat` of these. Whole objects and arrays keep their `{` / `[` in such text
/// (MongoDB 8), so it can be hidden by value ([`super::sensitive::by_value`]). Anything else
/// working on converted text (`$substrCP`, `$toUpper`, `$replaceAll`…) could cut them off.
pub fn direct_text(e: &Bson) -> bool {
    direct_in(e, 0)
}

fn direct_in(e: &Bson, depth: usize) -> bool {
    if depth > 64 {
        return false;
    }
    match e {
        Bson::String(_) => true,
        Bson::Document(d) if d.len() == 1 => {
            if let Some(x) = d.get("$toString") {
                let x = match x {
                    Bson::Array(a) if a.len() == 1 => a.first(),
                    Bson::Array(_) => None,
                    other => Some(other),
                };
                return x.is_some_and(|x| !converts_to_text(x));
            }
            if let Some(Bson::Document(body)) = d.get("$convert") {
                let input_ok = body.get("input").is_none_or(|x| !converts_to_text(x));
                let to_ok = body.get("to").and_then(to_text) == Some(true);
                let fallback_ok = ["onError", "onNull"].iter().all(|k| match body.get(*k) {
                    None | Some(Bson::Null | Bson::Int32(_) | Bson::Int64(_) | Bson::Double(_) | Bson::Boolean(_)) => true,
                    Some(x) => direct_in(x, depth + 1),
                });
                return input_ok && to_ok && fallback_ok;
            }
            if let Some(Bson::Array(parts)) = d.get("$concat") {
                return parts.iter().all(|p| direct_in(p, depth + 1));
            }
            false
        }
        _ => false,
    }
}

/// The server's major version (`buildInfo`), `None` when it doesn't say.
pub async fn server_major(client: &mongodb::Client, timeout: Duration) -> Option<i32> {
    let info = tokio::time::timeout(timeout, client.database("admin").run_command(doc! {"buildInfo": 1})).await.ok()?.ok()?;
    let first = info.get_array("versionArray").ok()?.first()?.clone();
    match first {
        Bson::Int32(n) => Some(n),
        Bson::Int64(n) => i32::try_from(n).ok(),
        Bson::Double(n) => Some(n as i32),
        _ => None,
    }
}

/// Whether MongoDB `major` (or a server that didn't say) turns objects and arrays into text.
pub fn objects_become_text(major: Option<i32>) -> bool {
    major.is_none_or(|m| m >= 8)
}

// ---- Fields made with sensitive names -----------------------------------------------------------

/// Operators whose argument is an object of named parameters, with the names they take: those
/// keys are parameters, not fields the query makes. Any other key there counts as one.
const PARAMS: &[(&str, &[&str])] = &[
    ("$dateToString", &["date", "format", "timezone", "onNull"]),
    ("$dateFromString", &["dateString", "format", "timezone", "onError", "onNull"]),
    (
        "$dateFromParts",
        &["year", "month", "day", "hour", "minute", "second", "millisecond", "isoWeekYear", "isoWeek", "isoDayOfWeek", "timezone"],
    ),
    ("$dateToParts", &["date", "timezone", "iso8601"]),
    ("$dateAdd", &["startDate", "unit", "amount", "timezone"]),
    ("$dateSubtract", &["startDate", "unit", "amount", "timezone"]),
    ("$dateDiff", &["startDate", "endDate", "unit", "timezone", "startOfWeek"]),
    ("$dateTrunc", &["date", "unit", "binSize", "timezone", "startOfWeek"]),
    ("$map", &["input", "as", "in"]),
    ("$filter", &["input", "as", "cond", "limit"]),
    ("$reduce", &["input", "initialValue", "in"]),
    ("$let", &["vars", "in"]),
    ("$cond", &["if", "then", "else"]),
    ("$switch", &["branches", "default"]),
    ("$convert", &["input", "to", "onError", "onNull", "format", "byteOrder"]),
    ("$regexMatch", &["input", "regex", "options"]),
    ("$regexFind", &["input", "regex", "options"]),
    ("$regexFindAll", &["input", "regex", "options"]),
    ("$replaceOne", &["input", "find", "replacement"]),
    ("$replaceAll", &["input", "find", "replacement"]),
    ("$trim", &["input", "chars"]),
    ("$ltrim", &["input", "chars"]),
    ("$rtrim", &["input", "chars"]),
    ("$sortArray", &["input", "sortBy"]),
    ("$zip", &["inputs", "useLongestLength", "defaults"]),
    ("$firstN", &["input", "n"]),
    ("$lastN", &["input", "n"]),
    ("$maxN", &["input", "n"]),
    ("$minN", &["input", "n"]),
    ("$topN", &["n", "sortBy", "output"]),
    ("$bottomN", &["n", "sortBy", "output"]),
    ("$top", &["sortBy", "output"]),
    ("$bottom", &["sortBy", "output"]),
    ("$median", &["input", "method"]),
    ("$percentile", &["input", "p", "method"]),
    ("$shift", &["output", "by", "default"]),
    ("$derivative", &["input", "unit"]),
    ("$integral", &["input", "unit"]),
    ("$expMovingAvg", &["input", "N", "alpha"]),
    ("$getField", &["field", "input"]),
    ("$setField", &["field", "input", "value"]),
    ("$unsetField", &["field", "input"]),
    ("$rand", &[]),
];

/// Fields an operator gives under names of its own, from values the query chooses.
const FIXED: &[(&str, &[&str])] = &[
    (
        "$dateToParts",
        &["year", "month", "day", "hour", "minute", "second", "millisecond", "isoWeekYear", "isoWeek", "isoDayOfWeek"],
    ),
    ("$regexFind", &["match", "idx", "captures"]),
    ("$regexFindAll", &["match", "idx", "captures"]),
    ("$objectToArray", &["k", "v"]),
];

/// Names the server itself uses in its messages: parameters, BSON types, and characters it quotes.
const SERVER_WORDS: &[&str] = &[
    "newRoot", "as", "in", "input", "cond", "vars", "if", "then", "else", "branches", "case", "default", "from",
    "localField", "foreignField", "let", "pipeline", "coll", "db", "path", "includeArrayIndex",
    "preserveNullAndEmptyArrays", "startWith", "connectFromField", "connectToField", "maxDepth", "depthField",
    "restrictSearchWithMatch", "groupBy", "boundaries", "buckets", "output", "granularity", "sortBy", "partitionBy",
    "partitionByFields", "window", "documents", "range", "unit", "bounds", "step", "n", "N", "date", "format",
    "timezone", "onError", "onNull", "to", "dateString", "regex", "options", "find", "replacement", "chars", "inputs",
    "useLongestLength", "defaults", "field", "value", "initialValue", "startDate", "endDate", "amount", "binSize",
    "startOfWeek", "year", "month", "day", "hour", "minute", "second", "millisecond", "isoWeekYear", "isoWeek",
    "isoDayOfWeek", "iso8601", "k", "v", "size", "key", "near", "distanceField", "includeLocs", "spherical", "query",
    "limit", "method", "p", "alpha", "by", "subtype", "type", "byteOrder", "match", "idx", "captures",
    // BSON types.
    "double", "string", "object", "array", "binData", "undefined", "objectId", "bool", "null", "regex", "dbPointer",
    "javascript", "symbol", "javascriptWithScope", "int", "timestamp", "long", "decimal", "minKey", "maxKey",
    "missing", "number",
    "$", ".",
];

/// Stages that are not read here but that MongoDB names in its messages.
const OTHER_STAGES: &[&str] = &["$out", "$merge", "$changeStream", "$currentOp", "$listSessions", "$planCacheStats"];

/// Whether `w` is a word of MongoDB's own: an operator or stage name known here, a parameter
/// name, a BSON type. Error messages keep such words in quotes ([`super::sensitive::scrub_mongo_error`]).
pub fn known_word(w: &str) -> bool {
    SERVER_WORDS.contains(&w)
        || OPERATORS.contains(&w)
        || READ_STAGES.contains(&w)
        || SEARCH_STAGES.contains(&w)
        || AWAY.contains(&w)
        || OTHER_STAGES.contains(&w)
        || matches!(w, "$where" | "$function" | "$accumulator" | "$text" | "$jsonSchema" | "$bsonSize" | "$toHashedIndexKey")
}

/// A stage's or operator's own parameter as MongoDB 8 names it in its messages
/// (`BSON field '$lookup.as' is missing …`): a stage or operator known here, a dot, one of the
/// server's parameter names. A field path (no `$` in front) isn't one.
pub fn known_parameter(w: &str) -> bool {
    w.split_once('.').is_some_and(|(op, p)| {
        op.len() > 1 && op.starts_with('$') && known_word(op) && p.chars().all(char::is_alphanumeric) && SERVER_WORDS.contains(&p)
    })
}

/// What [`made_name`] found.
#[derive(Debug, Clone, PartialEq)]
pub enum Made {
    /// A field or variable named like a sensitive field: an object's key, an output name, a
    /// parameter that names a field (`as`, `$count`…).
    Name(String),
    /// An operator that gives a field of a sensitive name itself: (operator, name).
    Fixed(String, String),
    /// `$arrayToObject` with keys worked out at run time, or written in a way not read here.
    Keys,
    /// Sorted on a field of a sensitive name (`sortBy` of `$sortArray`, `$top`…).
    Sorted(String),
    /// Nested deeper than is followed.
    TooDeep,
}

/// What a part of a query is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Part {
    Filter,
    Projection,
    Sort,
    Pipeline,
}

/// Where the query makes a field, an object key or a variable named like a sensitive field.
/// Hiding by name hides every field of a marked name; a guess at its value needs an object with
/// a key of that name and a value the query chooses (`{$gt: ["$alt", {email: "am"}]}`), however it
/// is made: written in (`$literal` too), set by an earlier stage (`$addFields`, `$group`…), named
/// by a parameter (`as`, `includeArrayIndex`, `$count`, `depthField`, `distanceField`…), put
/// together at run time (`$arrayToObject`, whose keys must be written in and not of such a name),
/// or given by an operator under its own names (`$dateToParts`' `year`). None of it is needed: a
/// field of that name would be hidden in the result anyway, and another name does the same. Keys
/// split at dots count part by part. A projection's or sort's `0` / `1` / `-1` / `true` /
/// `false` makes nothing; a filter's field paths read fields, not make them. `named` says whether
/// a name (lower case or not) is sensitive.
pub fn made_name(v: &Bson, part: Part, named: &dyn Fn(&str) -> bool) -> Option<Made> {
    let mut w = Make { named, depth: 0 };
    match part {
        Part::Filter => w.filter(v),
        Part::Projection => v.as_document().and_then(|d| w.projection(d)),
        Part::Sort => None,
        Part::Pipeline => match v {
            Bson::Array(stages) => w.pipeline(stages, false),
            _ => None,
        },
    }
}

/// A projection's or sort's switch: `0`, `1`, `-1`, `true`, `false`.
fn switch(v: &Bson) -> bool {
    match v {
        Bson::Boolean(_) => true,
        Bson::Int32(n) => (-1..=1).contains(n),
        Bson::Int64(n) => (-1..=1).contains(n),
        Bson::Double(x) => *x == 0.0 || *x == 1.0 || *x == -1.0,
        _ => false,
    }
}

struct Make<'a> {
    named: &'a dyn Fn(&str) -> bool,
    depth: usize,
}

impl Make<'_> {
    fn deeper(&mut self) -> bool {
        self.depth += 1;
        self.depth > 2000
    }

    /// Whether `k` (a key or a name, split at dots, parts joined again too) is a sensitive name.
    fn hits(&self, k: &str) -> bool {
        let parts: Vec<&str> = k.split('.').collect();
        (0..parts.len()).any(|i| (i + 1..=parts.len()).any(|j| (self.named)(&parts.get(i..j).unwrap_or_default().join("."))))
    }

    fn name(&self, k: &str) -> Option<Made> {
        self.hits(k).then(|| Made::Name(k.to_owned()))
    }

    /// A parameter whose string value names a field or variable.
    fn naming(&self, v: Option<&Bson>) -> Option<Made> {
        match v {
            Some(Bson::String(s)) => self.name(s),
            _ => None,
        }
    }

    fn fixed(&self, op: &str, names: &[&str]) -> Option<Made> {
        names.iter().find(|n| self.hits(n)).map(|n| Made::Fixed(op.to_owned(), (*n).to_owned()))
    }

    /// `nested`: the documents end up in an array of the outer ones (`$lookup`, `$facet`), where
    /// even `_id` and `count` can be compared with as part of an object.
    fn pipeline(&mut self, stages: &[Bson], nested: bool) -> Option<Made> {
        if self.deeper() {
            return Some(Made::TooDeep);
        }
        for st in stages {
            match st {
                Bson::Document(st) => {
                    for (name, body) in st {
                        if let Some(hit) = self.stage(name, body, nested) {
                            return Some(hit);
                        }
                    }
                }
                other => {
                    if let Some(hit) = self.constant(other) {
                        return Some(hit);
                    }
                }
            }
        }
        None
    }

    fn stage(&mut self, name: &str, body: &Bson, nested: bool) -> Option<Made> {
        let d = body.as_document();
        let get = |k: &str| d.and_then(|d| d.get(k));
        let top = |w: &Self, names: &[&str]| if nested { w.fixed(name, names) } else { None };
        match name {
            "$match" => self.filter(body),
            "$project" => match d {
                Some(d) => self.projection(d),
                None => self.constant(body),
            },
            "$addFields" | "$set" => match d {
                Some(d) => self.set(d),
                None => self.constant(body),
            },
            "$unset" | "$sort" | "$limit" | "$skip" | "$sample" | "$collStats" | "$indexStats" => None,
            "$group" => {
                let hit = top(self, &["_id"]);
                hit.or_else(|| {
                    d.and_then(|d| {
                        d.iter().find_map(|(k, x)| if k == "_id" { self.expr(x) } else { self.name(k).or_else(|| self.expr(x)) })
                    })
                })
            }
            "$bucket" => {
                let mut hit = top(self, &["_id", "count"]);
                hit = hit.or_else(|| get("groupBy").and_then(|x| self.expr(x)));
                for k in ["boundaries", "default"] {
                    hit = hit.or_else(|| get(k).and_then(|x| self.constant(x)));
                }
                hit.or_else(|| self.outputs(get("output")))
            }
            "$bucketAuto" => {
                // `_id: {min, max}` holds the bounds as an object, wherever it is.
                let mut hit = self.fixed(name, &["min", "max"]).or_else(|| top(self, &["_id", "count"]));
                hit = hit.or_else(|| get("groupBy").and_then(|x| self.expr(x)));
                hit.or_else(|| self.outputs(get("output")))
            }
            "$sortByCount" => top(self, &["_id", "count"]).or_else(|| self.expr(body)),
            "$count" => self.naming(Some(body)),
            "$replaceRoot" => get("newRoot").and_then(|x| self.expr(x)),
            "$replaceWith" | "$redact" | "$documents" => self.expr(body),
            "$unwind" => self.naming(get("includeArrayIndex")),
            "$lookup" => {
                let mut hit = self.naming(get("as"));
                hit = hit.or_else(|| get("let").and_then(|l| self.vars(l)));
                hit.or_else(|| match get("pipeline") {
                    Some(Bson::Array(p)) => self.pipeline(p, true),
                    _ => None,
                })
            }
            "$graphLookup" => {
                let mut hit = self.naming(get("as")).or_else(|| self.naming(get("depthField")));
                hit = hit.or_else(|| get("startWith").and_then(|x| self.expr(x)));
                hit.or_else(|| get("restrictSearchWithMatch").and_then(|x| self.filter(x)))
            }
            "$unionWith" => match get("pipeline") {
                Some(Bson::Array(p)) => self.pipeline(p, nested),
                _ => None,
            },
            "$facet" => d.and_then(|d| {
                d.iter().find_map(|(k, p)| {
                    self.name(k).or_else(|| match p {
                        Bson::Array(p) => self.pipeline(p, true),
                        other => self.constant(other),
                    })
                })
            }),
            "$setWindowFields" => {
                let hit = get("partitionBy").and_then(|x| self.expr(x));
                hit.or_else(|| {
                    get("output").and_then(Bson::as_document).and_then(|o| {
                        o.iter().find_map(|(k, w)| self.name(k).or_else(|| self.window(w)))
                    })
                })
            }
            "$fill" => {
                let hit = get("partitionBy").and_then(|x| self.expr(x));
                hit.or_else(|| {
                    get("output").and_then(Bson::as_document).and_then(|o| {
                        o.iter().find_map(|(k, f)| {
                            self.name(k).or_else(|| match f {
                                Bson::Document(f) => f.iter().find_map(|(p, x)| match p.as_str() {
                                    "value" => self.expr(x),
                                    "method" => None,
                                    other => self.name(other),
                                }),
                                other => self.expr(other),
                            })
                        })
                    })
                })
            }
            "$densify" => self.naming(get("field")),
            "$geoNear" => {
                let hit = self.naming(get("distanceField")).or_else(|| self.naming(get("includeLocs")));
                hit.or_else(|| get("query").and_then(|q| self.filter(q)))
            }
            // What they search has nothing marked under it (checked apart); what they give comes
            // from there.
            s if SEARCH_STAGES.contains(&s) => None,
            // Not known here: every key counts.
            _ => self.constant(body),
        }
    }

    /// `$group` / `$bucket` outputs: names and accumulators.
    fn outputs(&mut self, o: Option<&Bson>) -> Option<Made> {
        o.and_then(Bson::as_document).and_then(|o| o.iter().find_map(|(k, x)| self.name(k).or_else(|| self.expr(x))))
    }

    /// A `$setWindowFields` output: an operator and its `window`.
    fn window(&mut self, w: &Bson) -> Option<Made> {
        match w {
            Bson::Document(w) => w.iter().find_map(|(k, x)| {
                if k.starts_with('$') {
                    self.op(k, x)
                } else if k == "window" {
                    None
                } else {
                    self.name(k).or_else(|| self.expr(x))
                }
            }),
            other => self.expr(other),
        }
    }

    /// `$let`'s `vars` or `$lookup`'s `let`: variable names and their values.
    fn vars(&mut self, v: &Bson) -> Option<Made> {
        match v {
            Bson::Document(vars) => vars.iter().find_map(|(k, x)| self.name(k).or_else(|| self.expr(x))),
            other => self.expr(other),
        }
    }

    /// A filter (`find`, `$match`, `count`, `distinct`): field paths read fields; the values
    /// compared with are what the query makes.
    fn filter(&mut self, v: &Bson) -> Option<Made> {
        if self.deeper() {
            return Some(Made::TooDeep);
        }
        match v {
            Bson::Document(d) => d.iter().find_map(|(k, x)| match k.as_str() {
                "$expr" => self.expr(x),
                "$and" | "$or" | "$nor" => match x {
                    Bson::Array(a) => a.iter().find_map(|f| self.filter(f)),
                    other => self.filter(other),
                },
                "$where" | "$text" | "$jsonSchema" | "$comment" => None,
                _ => self.compared(x),
            }),
            Bson::Array(a) => a.iter().find_map(|f| self.filter(f)),
            _ => None,
        }
    }

    /// What a field is compared with in a filter: operators, or a value written in.
    fn compared(&mut self, x: &Bson) -> Option<Made> {
        if self.deeper() {
            return Some(Made::TooDeep);
        }
        match x {
            Bson::Document(d) if d.keys().any(|k| k.starts_with('$')) => d.iter().find_map(|(op, y)| match op.as_str() {
                "$elemMatch" => match y {
                    Bson::Document(e) if e.keys().any(|k| k.starts_with('$')) => self.compared(y),
                    Bson::Document(_) => self.filter(y),
                    other => self.constant(other),
                },
                "$not" => self.compared(y),
                // Shapes, not documents.
                "$geoWithin" | "$geoIntersects" | "$near" | "$nearSphere" => None,
                _ if op.starts_with('$') => self.constant(y),
                other => self.name(other).or_else(|| self.constant(y)),
            }),
            other => self.constant(other),
        }
    }

    /// Data written into the query: every key of every object in it.
    fn constant(&mut self, v: &Bson) -> Option<Made> {
        if self.deeper() {
            return Some(Made::TooDeep);
        }
        match v {
            Bson::Document(d) => d.iter().find_map(|(k, x)| self.name(k).or_else(|| self.constant(x))),
            Bson::Array(a) => a.iter().find_map(|x| self.constant(x)),
            _ => None,
        }
    }

    /// A projection (`find`'s, `$project`): keys name the fields given; a switch keeps or leaves
    /// one out, anything else sets it.
    fn projection(&mut self, d: &Document) -> Option<Made> {
        if self.deeper() {
            return Some(Made::TooDeep);
        }
        for (k, x) in d {
            let hit = match x {
                x if switch(x) => None,
                Bson::Document(sub) if !sub.is_empty() && !sub.keys().any(|s| s.starts_with('$')) => {
                    let sets = {
                        let mut leaves = Vec::new();
                        spec_leaves(sub, &mut leaves);
                        leaves.iter().any(|l| !switch(l))
                    };
                    let hit = if sets { self.name(k) } else { None };
                    hit.or_else(|| self.projection(sub))
                }
                Bson::Document(sub) if sub.len() == 1 && sub.contains_key("$elemMatch") => {
                    sub.get("$elemMatch").and_then(|f| self.filter(f))
                }
                // Anything else sets the field: `$slice` (whose first argument can be any
                // expression), `$meta` (a value the query may steer: `geoNearDistance` follows
                // `$geoNear`'s point).
                other => self.name(k).or_else(|| self.expr(other)),
            };
            if hit.is_some() {
                return hit;
            }
        }
        None
    }

    /// `$addFields` / `$set`: every key names a field set.
    fn set(&mut self, d: &Document) -> Option<Made> {
        if self.deeper() {
            return Some(Made::TooDeep);
        }
        d.iter().find_map(|(k, x)| {
            self.name(k).or_else(|| match x {
                Bson::Document(sub) if !sub.is_empty() && !sub.keys().any(|s| s.starts_with('$')) => self.set(sub),
                other => self.expr(other),
            })
        })
    }

    /// An expression.
    fn expr(&mut self, v: &Bson) -> Option<Made> {
        if self.deeper() {
            return Some(Made::TooDeep);
        }
        match v {
            Bson::Document(d) => d.iter().find_map(|(k, x)| {
                if k.starts_with('$') {
                    self.op(k, x)
                } else {
                    // An object made by the query.
                    self.name(k).or_else(|| self.expr(x))
                }
            }),
            Bson::Array(a) => a.iter().find_map(|x| self.expr(x)),
            _ => None,
        }
    }

    fn op(&mut self, op: &str, x: &Bson) -> Option<Made> {
        let hit = FIXED.iter().find(|(o, _)| *o == op).and_then(|(_, names)| self.fixed(op, names));
        if hit.is_some() {
            return hit;
        }
        match op {
            "$literal" => self.constant(x),
            "$arrayToObject" => self.array_to_object(x),
            "$meta" => None,
            _ => match (PARAMS.iter().find(|(o, _)| *o == op), x) {
                (Some((_, known)), Bson::Document(params)) => self.params(op, known, params),
                _ => self.expr(x),
            },
        }
    }

    fn params(&mut self, op: &str, known: &[&str], params: &Document) -> Option<Made> {
        params.iter().find_map(|(k, x)| {
            if !known.contains(&k.as_str()) {
                return self.name(k).or_else(|| self.expr(x));
            }
            match (op, k.as_str()) {
                ("$map" | "$filter", "as") | ("$getField" | "$setField" | "$unsetField", "field") => {
                    self.naming(Some(x)).or_else(|| if x.as_str().is_some() { None } else { self.expr(x) })
                }
                ("$let", "vars") => self.vars(x),
                ("$switch", "branches") => match x {
                    Bson::Array(b) => b.iter().find_map(|br| match br {
                        Bson::Document(br) => br.iter().find_map(|(bk, bx)| match bk.as_str() {
                            "case" | "then" => self.expr(bx),
                            other => self.name(other).or_else(|| self.expr(bx)),
                        }),
                        other => self.expr(other),
                    }),
                    other => self.expr(other),
                },
                // Sorting on a field of a sensitive name gives its order.
                (_, "sortBy") => match x {
                    Bson::Document(s) => s.keys().find(|f| self.hits(f)).map(|f| Made::Sorted(f.clone())),
                    _ => None,
                },
                ("$convert", "to") => None,
                _ => self.expr(x),
            }
        })
    }

    /// `$arrayToObject`: passes only on pairs written in, with keys written as text and none of
    /// a sensitive name.
    fn array_to_object(&mut self, x: &Bson) -> Option<Made> {
        let arg = match x {
            Bson::Array(a) if a.len() == 1 => a.first(),
            Bson::Array(_) => None,
            other => Some(other),
        };
        match arg {
            Some(Bson::Array(pairs)) => self.pairs(pairs, false),
            Some(Bson::Document(d)) if d.len() == 1 => match d.get("$literal") {
                Some(Bson::Array(pairs)) => self.pairs(pairs, true),
                _ => Some(Made::Keys),
            },
            _ => Some(Made::Keys),
        }
    }

    fn pairs(&mut self, pairs: &[Bson], literal: bool) -> Option<Made> {
        for p in pairs {
            let (k, v) = match p {
                Bson::Array(kv) if kv.len() == 2 => (kv.first(), kv.get(1)),
                Bson::Document(kv) if kv.len() == 2 && kv.contains_key("k") && kv.contains_key("v") => (kv.get("k"), kv.get("v")),
                _ => return Some(Made::Keys),
            };
            let Some(Bson::String(k)) = k else { return Some(Made::Keys) };
            if !literal && k.starts_with('$') {
                return Some(Made::Keys);
            }
            if let Some(hit) = self.name(k) {
                return Some(hit);
            }
            let hit = match v {
                Some(v) if literal => self.constant(v),
                Some(v) => self.expr(v),
                None => None,
            };
            if hit.is_some() {
                return hit;
            }
        }
        None
    }
}

/// The values at the ends of a nested projection (`{a: {b: 1, c: {d: 0}}}` → `1`, `0`).
fn spec_leaves<'a>(d: &'a Document, out: &mut Vec<&'a Bson>) {
    for v in d.values() {
        match v {
            Bson::Document(sub) if !sub.is_empty() && !sub.keys().any(|k| k.starts_with('$')) => spec_leaves(sub, out),
            other => out.push(other),
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use mongodb::bson::bson;

    #[test]
    fn operators_known_and_not() {
        for ok in [
            bson!([{"$match": {"$expr": {"$eq": [{"$toString": "$_id"}, "x"]}}}]),
            bson!([{"$project": {"d": {"$dateToString": {"format": "%Y", "date": "$at"}}, "n": {"$size": "$tags"}}}]),
            bson!([{"$group": {"_id": "$city", "n": {"$sum": 1}, "a": {"$avg": "$age"}, "t": {"$push": "$tags"}}}]),
            bson!([{"$sort": {"score": {"$meta": "textScore"}}}]),
            bson!([{"$project": {"x": {"$literal": {"$toHashedIndexKey": 1}}}}]),
            bson!({"name": {"$regex": "^a", "$options": "i"}, "$or": [{"a": {"$exists": true}}, {"b": {"$in": [1, 2]}}]}),
            // Checked apart: what it searches has nothing marked under it.
            bson!([{"$unionWith": {"coll": "notes", "pipeline": [{"$search": {"text": {"query": "tea", "path": "bio"}}}]}}]),
        ] {
            assert_eq!(unknown_operator(&ok), None, "{ok}");
        }
        for (bad, op) in [
            (bson!([{"$project": {"h": {"$toHashedIndexKey": "$alt"}}}]), "$toHashedIndexKey"),
            (bson!([{"$project": {"kv": {"$objectToArray": "$alt"}}}]), "$objectToArray"),
            (bson!([{"$project": {"s": {"$bsonSize": "$alt"}}}]), "$bsonSize"),
            (bson!([{"$project": {"k": {"$meta": "indexKey"}}}]), "{$meta: \"indexKey\"}"),
            (bson!([{"$project": {"x": {"$someFutureOperator": "$alt"}}}]), "$someFutureOperator"),
            (bson!({"$jsonSchema": {}}), "$jsonSchema"),
        ] {
            assert_eq!(unknown_operator(&bad).as_deref(), Some(op), "{bad}");
        }
        assert_eq!(unknown_operator_but(&bson!([{"$project": {"x": {"$getField": "a"}}}]), AWAY), None);
    }

    /// The rewrite: `{$let: {vars: {dbcText: x}, in: {$cond: …}}}`.
    fn hidden(x: Bson, convert: impl FnOnce(Bson) -> Bson) -> Bson {
        let var = bson!("$$dbcText");
        bson!({"$let": {"vars": {"dbcText": x}, "in": {"$cond": {"if": {"$in": [{"$type": var.clone()}, ["object", "array"]]}, "then": HIDDEN, "else": convert(var)}}}})
    }

    #[test]
    fn text_conversion_is_rewritten() {
        let mut v = bson!([{"$project": {"s": {"$toString": "$alt"}}}]);
        assert!(hide_objects_as_text(&mut v).unwrap());
        assert_eq!(v, bson!([{"$project": {"s": hidden(bson!("$alt"), |x| bson!({"$toString": x}))}}]));
        // The array form, and one nested in another.
        let mut v = bson!({"$toString": [{"$toString": "$a"}]});
        assert!(hide_objects_as_text(&mut v).unwrap());
        let inner = hidden(bson!("$a"), |x| bson!({"$toString": x}));
        assert_eq!(v, hidden(inner, |x| bson!({"$toString": x})));
        // An array written in stays one value (it used to become two arguments of $type).
        let mut v = bson!({"$toString": [[1, 2]]});
        assert!(hide_objects_as_text(&mut v).unwrap());
        assert_eq!(v, hidden(bson!([1, 2]), |x| bson!({"$toString": x})));
        // $convert keeps its options; to another type it isn't wrapped.
        let mut v = bson!({"$convert": {"input": "$a", "to": "string", "onError": "e", "onNull": "n"}});
        assert!(hide_objects_as_text(&mut v).unwrap());
        assert_eq!(v, hidden(bson!("$a"), |x| bson!({"$convert": {"input": x, "to": "string", "onError": "e", "onNull": "n"}})));
        for to in [bson!(2), bson!({"type": "string"}), bson!({"type": 2})] {
            let mut v = bson!({"$convert": {"input": "$a", "to": to.clone()}});
            assert!(hide_objects_as_text(&mut v).unwrap(), "{to}");
        }
        let mut v = bson!({"$convert": {"input": "$a", "to": "int"}});
        assert!(!hide_objects_as_text(&mut v).unwrap());
        assert_eq!(v, bson!({"$convert": {"input": "$a", "to": "int"}}));
        // What it converts to, worked out at run time: refused.
        for to in [bson!("$t"), bson!({"$concat": ["str", "ing"]}), bson!({"type": "$t"})] {
            let mut v = bson!({"$convert": {"input": "$a", "to": to.clone()}});
            assert_eq!(hide_objects_as_text(&mut v), Err("$convert".to_owned()), "{to}");
        }
        // Text in a $literal is data.
        let mut v = bson!({"$literal": {"$toString": "$a"}});
        assert!(!hide_objects_as_text(&mut v).unwrap());
        assert!(!converts_to_text(&v));
        assert!(converts_to_text(&bson!([{"$match": {"$expr": {"$eq": [{"$convert": {"input": "$a", "to": "string"}}, "x"]}}}])));
        assert!(objects_become_text(Some(8)) && objects_become_text(None) && !objects_become_text(Some(7)));
    }

    #[test]
    fn text_given_as_it_is() {
        for direct in [
            bson!({"$toString": "$alt"}),
            bson!({"$toString": ["$_id"]}),
            bson!({"$concat": ["$name", " #", {"$toString": "$uid"}]}),
            bson!({"$concat": [{"$concat": ["#", {"$toString": "$uid"}]}, "!"]}),
            bson!({"$convert": {"input": "$alt", "to": "string", "onError": "e", "onNull": {"$toString": "$x"}}}),
            bson!({"$toString": {"$add": ["$uid", 1]}}),
        ] {
            assert!(direct_text(&direct), "{direct}");
        }
        for worked_on in [
            bson!({"$substrCP": [{"$toString": "$alt"}, 0, 14]}),
            bson!({"$toUpper": {"$toString": "$alt"}}),
            bson!({"$toString": {"$substrCP": [{"$toString": "$alt"}, 1, 50]}}),
            bson!({"$concat": [{"$replaceAll": {"input": {"$toString": "$alt"}, "find": "{", "replacement": ""}}]}),
            bson!({"$let": {"vars": {"x": {"$toString": "$alt"}}, "in": "$$x"}}),
            bson!({"$convert": {"input": "$alt", "to": "int"}}),
            bson!({"$convert": {"input": "$alt", "to": "string", "onError": {"$substrCP": ["$x", 0, 2]}}}),
        ] {
            assert!(!direct_text(&worked_on), "{worked_on}");
        }
    }

    fn email(k: &str) -> bool {
        k.eq_ignore_ascii_case("email") || k.eq_ignore_ascii_case("year")
    }

    fn made(p: Bson) -> Option<Made> {
        made_name(&p, Part::Pipeline, &email)
    }

    /// An object with a key of a sensitive name and a value the query chooses, however it is
    /// made: refused.
    #[test]
    fn fields_of_sensitive_names_made_by_the_query() {
        let a2o = |k: &str, v: &str| bson!({"$arrayToObject": [[[k, v]]]});
        for bad in [
            bson!([{"$project": {"x": {"$gt": ["$alt", {"email": "am"}]}}}]),
            bson!([{"$project": {"x": {"$gt": ["$alt", {"Email": "am"}]}}}]),
            bson!([{"$addFields": {"p": {"email": "am"}}}, {"$project": {"x": {"$gt": ["$alt", "$p"]}}}]),
            bson!([{"$addFields": {"p.email": "am"}}]),
            bson!([{"$set": {"p": {"$literal": {"email": "am"}}}}]),
            bson!([{"$project": {"x": {"$gt": ["$alt", a2o("email", "am")]}}}]),
            bson!([{"$project": {"x": {"$gt": ["$alt", {"$arrayToObject": [[{"k": "email", "v": "am"}]]}]}}}]),
            bson!([{"$project": {"x": {"$gt": ["$alt", {"$arrayToObject": {"$literal": [["email", "am"]]}}]}}}]),
            bson!([{"$project": {"x": {"$cmp": ["$alt", {"$mergeObjects": [a2o("e.Email", "am")]}]}}}]),
            bson!([{"$project": {"x": {"$let": {"vars": {"c": a2o("email", "am")}, "in": {"$gt": ["$alt", "$$c"]}}}}}]),
            bson!([{"$project": {"x": {"$switch": {"branches": [{"case": {"$gt": ["$alt", a2o("email", "am")]}, "then": 1}], "default": 0}}}}]),
            bson!([{"$group": {"_id": {"email": "$name"}}}]),
            bson!([{"$group": {"_id": null, "email": {"$first": "$name"}}}]),
            bson!([{"$bucket": {"groupBy": "$alt", "boundaries": [{"email": "a"}, {"email": "n"}], "default": "z"}}]),
            bson!([{"$bucket": {"groupBy": "$n", "boundaries": [0, 5], "output": {"email": {"$sum": 1}}}}]),
            bson!([{"$setWindowFields": {"sortBy": {"n": 1}, "output": {"email": {"$sum": 1, "window": {"documents": ["unbounded", "current"]}}}}}]),
            bson!([{"$fill": {"output": {"email": {"value": "x"}}}}]),
            bson!([{"$replaceRoot": {"newRoot": {"email": "$name"}}}]),
            bson!([{"$documents": [{"p": {"email": "am"}}]}]),
            bson!([{"$lookup": {"from": "o", "localField": "a", "foreignField": "b", "as": "email"}}]),
            bson!([{"$lookup": {"from": "o", "let": {"email": "$x"}, "pipeline": [], "as": "o"}}]),
            bson!([{"$lookup": {"from": "o", "pipeline": [{"$set": {"k": {"email": "x"}}}], "as": "o"}}]),
            bson!([{"$graphLookup": {"from": "o", "startWith": "$a", "connectFromField": "a", "connectToField": "b", "as": "g", "depthField": "x.email"}}]),
            bson!([{"$unwind": {"path": "$tags", "includeArrayIndex": "p.email"}}]),
            bson!([{"$count": "email"}]),
            bson!([{"$densify": {"field": "email", "range": {"step": 1, "bounds": "full"}}}]),
            bson!([{"$geoNear": {"near": {"type": "Point", "coordinates": [0, 0]}, "distanceField": "email"}}]),
            bson!([{"$facet": {"email": [{"$count": "n"}]}}]),
            bson!([{"$project": {"m": {"$map": {"input": "$contacts", "as": "email", "in": 1}}}}]),
            bson!([{"$project": {"d": {"$dateToParts": {"date": "$at"}}}}]),
            bson!([{"$project": {"x": {"$sortArray": {"input": "$contacts", "sortBy": {"email": 1}}}}}]),
            bson!([{"$group": {"_id": null, "t": {"$top": {"sortBy": {"alt.email": 1}, "output": "$name"}}}}]),
            bson!([{"$someStage": {"email": 1}}]),
        ] {
            assert!(made(bad.clone()).is_some(), "{bad}");
        }
        // In a joined pipeline, a group's own `_id` and `count` are part of an object too; the
        // bounds of `$bucketAuto` are one wherever it is.
        let auto = bson!({"$bucketAuto": {"groupBy": "$n", "buckets": 2}});
        let count = |k: &str| k == "count";
        let min = |k: &str| k == "min";
        let joined = bson!([{"$lookup": {"from": "o", "pipeline": [auto.clone()], "as": "o"}}]);
        assert_eq!(made_name(&joined, Part::Pipeline, &count), Some(Made::Fixed("$bucketAuto".into(), "count".into())));
        assert_eq!(made_name(&bson!([auto.clone()]), Part::Pipeline, &count), None);
        assert_eq!(made_name(&bson!([auto]), Part::Pipeline, &min), Some(Made::Fixed("$bucketAuto".into(), "min".into())));
        let grouped = bson!([{"$facet": {"a": [{"$group": {"_id": "$n"}}]}}]);
        assert_eq!(made_name(&grouped, Part::Pipeline, &|k: &str| k == "_id"), Some(Made::Fixed("$group".into(), "_id".into())));
        // Keys worked out at run time.
        for keys in [
            bson!([{"$project": {"x": {"$arrayToObject": [[[{"$concat": ["em", "ail"]}, "am"]]]}}}]),
            bson!([{"$project": {"x": {"$arrayToObject": [[[{"$substrCP": ["xemail", 1, 5]}, "am"]]]}}}]),
            bson!([{"$project": {"x": {"$arrayToObject": "$pairs"}}}]),
            bson!([{"$project": {"x": {"$arrayToObject": [[["$k", "am"]]]}}}]),
            bson!([{"$project": {"x": {"$arrayToObject": [[{"k": "$k", "v": 1}]]}}}]),
            bson!([{"$project": {"x": {"$arrayToObject": [{"$zip": {"inputs": [["e"], ["v"]]}}]}}}]),
        ] {
            assert_eq!(made(keys.clone()), Some(Made::Keys), "{keys}");
        }
        assert_eq!(
            made(bson!([{"$project": {"d": {"$dateToParts": {"date": "$at"}}}}])),
            Some(Made::Fixed("$dateToParts".into(), "year".into()))
        );
        // Filters and projections of find: what is compared with or set.
        for (part, bad) in [
            (Part::Filter, bson!({"alt": {"email": "ann-alt@x"}})),
            (Part::Filter, bson!({"alt": {"$gt": {"email": "am"}}})),
            (Part::Filter, bson!({"alt": {"$in": [{"email": "am"}]}})),
            (Part::Filter, bson!({"$or": [{"alt": {"$not": {"$lt": {"email": "am"}}}}]})),
            (Part::Filter, bson!({"$expr": {"$gt": ["$alt", a2o("email", "am")]}})),
            (Part::Filter, bson!({"contacts": {"$elemMatch": {"$eq": {"email": "x"}}}})),
            (Part::Projection, bson!({"x": {"$eq": ["$alt", {"email": "a"}]}})),
            (Part::Projection, bson!({"email": "$name"})),
            (Part::Projection, bson!({"p": {"email": "x"}})),
        ] {
            assert!(made_name(&bad, part, &email).is_some(), "{part:?} {bad}");
        }
        // `$slice`'s arguments in a projection are an expression like any other.
        let sliced = bson!({"x": {"$slice": [[{"email": "am"}], 1]}});
        assert_eq!(made_name(&sliced, Part::Projection, &email), Some(Made::Name("email".into())));
        assert_eq!(made(bson!([{"$project": sliced}])), Some(Made::Name("email".into())));
        // A field set to a `$meta` value is set all the same (`geoNearDistance` follows `near`).
        for meta in [bson!({"p": {"email": {"$meta": "geoNearDistance"}}}), bson!({"email": {"$meta": "textScore"}})] {
            assert_eq!(made_name(&meta, Part::Projection, &email), Some(Made::Name("email".into())), "{meta}");
            assert_eq!(made(bson!([{"$project": meta.clone()}])), Some(Made::Name("email".into())), "{meta}");
        }
    }

    /// What people write every day makes no field of a sensitive name: passes.
    #[test]
    fn everyday_queries_make_no_such_field() {
        for fine in [
            bson!([{"$project": {"email": 1, "name": 1, "_id": 0}}]),
            bson!([{"$project": {"alt.email": 0, "profile": {"city": 1}}}]),
            bson!([{"$match": {"email": {"$exists": true}, "name": {"$in": ["a", "b"]}}}]),
            bson!([{"$group": {"_id": "$city", "n": {"$sum": 1}, "avg": {"$avg": "$age"}}}]),
            bson!([{"$sort": {"email": 1}}, {"$limit": 5}]),
            bson!([{"$project": {"d": {"$dateToString": {"format": "%Y", "date": "$at"}}, "y": {"$year": "$at"}}}]),
            bson!([{"$project": {"x": {"$eq": ["$city", "Oslo"]}, "t": {"$in": ["$tag", ["a", "b"]]}}}]),
            bson!([{"$project": {"x": {"$mergeObjects": ["$profile", {"k": 1}]}}}]),
            bson!([{"$project": {"x": {"$arrayToObject": [[["e_mail", "$name"], {"k": "n", "v": 1}]]}}}]),
            bson!([{"$project": {"x": {"$arrayToObject": {"$literal": [["a", 1]]}}}}]),
            bson!([{"$lookup": {"from": "orders", "localField": "uid", "foreignField": "uid", "as": "o"}}, {"$unwind": "$o"}]),
            bson!([{"$lookup": {"from": "orders", "let": {"u": "$uid"}, "pipeline": [{"$match": {"$expr": {"$eq": ["$uid", "$$u"]}}}, {"$group": {"_id": "$item"}}], "as": "o"}}]),
            bson!([{"$bucket": {"groupBy": "$age", "boundaries": [0, 30, 60], "default": "other"}}]),
            bson!([{"$bucketAuto": {"groupBy": "$age", "buckets": 3}}, {"$sortByCount": "$city"}]),
            bson!([{"$setWindowFields": {"sortBy": {"at": 1}, "output": {"n": {"$sum": 1, "window": {"documents": ["unbounded", "current"]}}}}}]),
            bson!([{"$project": {"r": {"$reduce": {"input": "$tags", "initialValue": "", "in": {"$concat": ["$$value", "$$this"]}}}}}]),
            bson!([{"$project": {"c": {"$cond": {"if": {"$gt": ["$age", 30]}, "then": "old", "else": "young"}}}}]),
            bson!([{"$project": {"f": {"$filter": {"input": "$tags", "as": "t", "cond": {"$eq": ["$$t", "a"]}}}}}]),
            bson!([{"$project": {"d": {"$dateFromParts": {"year": 2024, "month": 1}}}}]),
            bson!([{"$geoNear": {"near": {"type": "Point", "coordinates": [0, 0]}, "distanceField": "dist"}}]),
            bson!([{"$count": "n"}]),
            bson!([{"$unwind": {"path": "$tags", "includeArrayIndex": "i"}}]),
            bson!([{"$unionWith": {"coll": "notes", "pipeline": [{"$search": {"text": {"query": "tea", "path": "email"}}}]}}]),
            bson!([{"$project": {"tags": {"$slice": 2}}}]),
            bson!([{"$project": {"tags": {"$slice": [1, 2]}}}]),
            bson!([{"$project": {"first": {"$slice": ["$tags", 2]}}}]),
            bson!([{"$geoNear": {"near": {"type": "Point", "coordinates": [0, 0]}, "distanceField": "d"}}, {"$project": {"dist": {"$meta": "geoNearDistance"}, "name": 1}}]),
        ] {
            assert_eq!(made(fine.clone()), None, "{fine}");
        }
        for (part, fine) in [
            (Part::Filter, bson!({"email": null, "name": "ann", "age": {"$gt": 3}})),
            (Part::Filter, bson!({"_id": {"$oid": "6500a0a0a0a0a0a0a0a0a0a0"}})),
            (Part::Filter, bson!({"contacts.email": {"$exists": true}})),
            (Part::Projection, bson!({"email": 1, "profile": {"city": 1}, "alt": 0})),
            (Part::Projection, bson!({"tags": {"$slice": 2}, "score": {"$meta": "textScore"}})),
            (Part::Projection, bson!({"tags": {"$slice": [1, 2]}})),
            (Part::Projection, bson!({"first": {"$slice": ["$tags", 2]}})),
            (Part::Sort, bson!({"email": 1})),
        ] {
            assert_eq!(made_name(&fine, part, &email), None, "{part:?} {fine}");
        }
    }

    #[test]
    fn words_of_the_server() {
        for w in ["newRoot", "$setWindowFields", "$top", "$bottomN", "array", "string", "to", "k", "$", "$facet", "$out"] {
            assert!(known_word(w), "{w}");
        }
        for w in ["ann@leak.example", "$frobnicate", "pen", "users", "email"] {
            assert!(!known_word(w), "{w}");
        }
        for w in ["$lookup.as", "$unwind.path", "$graphLookup.connectToField"] {
            assert!(known_parameter(w), "{w}");
        }
        for w in ["$lookup.email", "lookup.as", "users.as", "$nope.as", "$lookup.as.x", "$.as", "$lookup.", "$lookup"] {
            assert!(!known_parameter(w), "{w}");
        }
    }
}
