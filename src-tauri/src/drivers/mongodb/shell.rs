//! The part of the mongo shell syntax the query tab understands. Not JavaScript: only
//! literals and a chain of calls.
//!
//! ```text
//! db.orders.find({status: "paid", total: {$gt: NumberDecimal("100")}}, {items: 0})
//!   .sort({orderedAt: -1}).limit(20)
//! db.getCollection("order items").aggregate([{$group: {_id: "$status", n: {$sum: 1}}}])
//! db.runCommand({ping: 1})          show collections          use shop
//! ```
//!
//! Values are JSON with the shell's conveniences: unquoted and single-quoted keys,
//! single-quoted strings, trailing commas, comments, `/regex/flags`, and the constructors
//! `ObjectId`, `ISODate` / `new Date`, `NumberLong`, `NumberInt`, `NumberDecimal`,
//! `Timestamp`, `BinData`, `UUID`, `MinKey`, `MaxKey`. Extended JSON (`{"$oid": "…"}`) works
//! too: values are turned into canonical Extended JSON first and then into BSON.

use mongodb::bson::{Bson, Document};
use serde_json::{json, Map, Value as Json};

#[derive(Debug, Clone, PartialEq)]
pub struct ParseError {
    pub message: String,
    /// Offset of the problem in UTF-16 code units (what the editor counts).
    pub offset: usize,
}

pub type ParseResult<T> = Result<T, ParseError>;

/// A call in a chain: `.sort({a: 1})`.
#[derive(Debug, Clone, PartialEq)]
pub struct Call {
    pub name: String,
    pub args: Vec<Json>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Statement {
    /// `show collections`, `show dbs`.
    Show(String),
    /// `use shop`.
    Use(String),
    /// `db.runCommand({...})`; `db` = `getSiblingDB("x")` when used.
    Database { db: Option<String>, call: Call },
    /// `db.coll.find(...).sort(...)`.
    Collection {
        db: Option<String>,
        collection: String,
        call: Call,
        chain: Vec<Call>,
    },
}

impl Statement {
    pub fn method(&self) -> &str {
        match self {
            Statement::Show(_) => "show",
            Statement::Use(_) => "use",
            Statement::Database { call, .. } | Statement::Collection { call, .. } => &call.name,
        }
    }
}

/// The database a statement works in, for the history: `database` (the tab's, or the shell's
/// default when none was chosen) unless the statement names another one (`use x`,
/// `getSiblingDB("x")`, `adminCommand` → admin) or touches none (`show dbs`).
pub fn statement_database(statement: &str, database: &str) -> Option<String> {
    let given = || (!database.is_empty()).then(|| database.to_owned());
    match parse_statement(statement) {
        Ok(Statement::Use(name)) => Some(name),
        Ok(Statement::Show(what)) if what == "dbs" || what == "databases" => None,
        Ok(Statement::Database { call, .. }) if call.name == "adminCommand" => {
            Some("admin".to_owned())
        }
        Ok(
            Statement::Database { db: Some(db), .. } | Statement::Collection { db: Some(db), .. },
        ) => Some(db),
        _ => given(),
    }
}

/// Parses one statement (trailing `;` allowed).
pub fn parse_statement(src: &str) -> ParseResult<Statement> {
    let mut p = Parser::new(src);
    let stmt = p.statement()?;
    p.ws();
    p.eat(';');
    p.ws();
    if !p.at_end() {
        return Err(p.error(trs!(DRIVERS_STATEMENT_SHOULD_END_HERE_RUN)));
    }
    Ok(stmt)
}

/// Parses a value (filter, sort, document being edited) into BSON.
pub fn parse_value(src: &str) -> ParseResult<Bson> {
    let mut p = Parser::new(src);
    p.ws();
    let start = p.pos;
    let v = p.value()?;
    p.ws();
    if !p.at_end() {
        return Err(p.error(trs!(DRIVERS_EXTRA_CONTENT_AFTER_VALUE)));
    }
    to_bson(v).map_err(|message| ParseError {
        message,
        offset: utf16_len(&src[..start]),
    })
}

/// Parses a value into its (canonical Extended) JSON form, before it becomes BSON.
pub fn parse_json_value(src: &str) -> ParseResult<Json> {
    let mut p = Parser::new(src);
    p.ws();
    let v = p.value()?;
    p.ws();
    if !p.at_end() {
        return Err(p.error(trs!(DRIVERS_EXTRA_CONTENT_AFTER_VALUE)));
    }
    Ok(v)
}

/// Parses a document; empty text is an empty document.
pub fn parse_document(src: &str, what: &str) -> ParseResult<Document> {
    if src.trim().is_empty() {
        return Ok(Document::new());
    }
    match parse_value(src)? {
        Bson::Document(d) => Ok(d),
        _ => Err(ParseError {
            message: tr!(DRIVERS_WHAT_MUST_DOCUMENT, what),
            offset: 0,
        }),
    }
}

/// Extended JSON value from the parser → BSON.
pub fn to_bson(v: Json) -> Result<Bson, String> {
    Bson::try_from(v).map_err(|e| tr!(DRIVERS_NOT_VALID_EXTENDED_JSON_E, e))
}

fn utf16_len(s: &str) -> usize {
    s.encode_utf16().count()
}

/// How deep values can be nested (MongoDB itself stores 100 levels). Each level is a call of
/// the parser on the stack, which must not run out.
const MAX_DEPTH: usize = 200;

struct Parser<'a> {
    src: &'a str,
    pos: usize,
    depth: usize,
}

impl<'a> Parser<'a> {
    fn new(src: &'a str) -> Self {
        Self { src, pos: 0, depth: 0 }
    }

    fn rest(&self) -> &'a str {
        &self.src[self.pos..]
    }

    fn at_end(&self) -> bool {
        self.pos >= self.src.len()
    }

    fn peek(&self) -> Option<char> {
        self.rest().chars().next()
    }

    fn bump(&mut self) -> Option<char> {
        let c = self.peek()?;
        self.pos += c.len_utf8();
        Some(c)
    }

    fn error(&self, message: impl Into<String>) -> ParseError {
        self.error_at(self.pos, message)
    }

    fn error_at(&self, pos: usize, message: impl Into<String>) -> ParseError {
        ParseError {
            message: message.into(),
            offset: utf16_len(&self.src[..pos]),
        }
    }

    /// Skips whitespace and `//` / `/* */` comments.
    fn ws(&mut self) {
        loop {
            let r = self.rest();
            let trimmed = r.trim_start();
            self.pos += r.len() - trimmed.len();
            if let Some(after) = trimmed.strip_prefix("//") {
                let skip = after.find('\n').map(|i| i + 1).unwrap_or(after.len());
                self.pos += 2 + skip;
            } else if let Some(after) = trimmed.strip_prefix("/*") {
                let skip = after.find("*/").map(|i| i + 2).unwrap_or(after.len());
                self.pos += 2 + skip;
            } else {
                return;
            }
        }
    }

    fn eat(&mut self, c: char) -> bool {
        if self.peek() == Some(c) {
            self.pos += c.len_utf8();
            true
        } else {
            false
        }
    }

    fn expect(&mut self, c: char, what: &str) -> ParseResult<()> {
        self.ws();
        if self.eat(c) {
            Ok(())
        } else {
            Err(self.error(tr!(DRIVERS_EXPECTED_WHAT_HERE, what)))
        }
    }

    fn ident(&mut self) -> Option<&'a str> {
        let r = self.rest();
        let mut end = 0;
        for (i, c) in r.char_indices() {
            let ok = if i == 0 {
                c.is_alphabetic() || c == '_' || c == '$'
            } else {
                c.is_alphanumeric() || c == '_' || c == '$'
            };
            if !ok {
                break;
            }
            end = i + c.len_utf8();
        }
        if end == 0 {
            return None;
        }
        self.pos += end;
        Some(&r[..end])
    }

    fn statement(&mut self) -> ParseResult<Statement> {
        self.ws();
        let start = self.pos;
        let Some(word) = self.ident() else {
            return Err(self.error(trs!(DRIVERS_STATEMENT_SHOULD_START_DB_SHOW)));
        };
        match word {
            "show" | "use" => {
                self.ws();
                let r = self.rest();
                let end = r
                    .find(|c: char| c.is_whitespace() || c == ';')
                    .unwrap_or(r.len());
                if end == 0 {
                    return Err(self.error(tr!(DRIVERS_NAME_SHOULD_FOLLOW_WORD, word)));
                }
                let name = r[..end].trim_matches(|c| c == '"' || c == '\'').to_owned();
                self.pos += end;
                Ok(if word == "show" {
                    Statement::Show(name.to_ascii_lowercase())
                } else {
                    Statement::Use(name)
                })
            }
            "db" => self.db_chain(),
            _ => Err(self.error_at(start, trs!(DRIVERS_STATEMENT_SHOULD_START_DB_SHOW))),
        }
    }

    fn db_chain(&mut self) -> ParseResult<Statement> {
        let mut db: Option<String> = None;
        let mut segments: Vec<String> = Vec::new();
        loop {
            self.ws();
            if self.eat('[') {
                self.ws();
                let at = self.pos;
                match self.value()? {
                    Json::String(s) => segments.push(s),
                    _ => {
                        return Err(
                            self.error_at(at, trs!(DRIVERS_DB_SHOULD_CONTAIN_COLLECTION_NAME))
                        )
                    }
                }
                self.expect(']', "]")?;
                continue;
            }
            if !self.eat('.') {
                return Err(self.error(trs!(DRIVERS_EXPECTED_COLLECTION_METHOD_HERE)));
            }
            self.ws();
            let at = self.pos;
            let Some(name) = self.ident() else {
                return Err(self.error(trs!(DRIVERS_EXPECTED_COLLECTION_METHOD_NAME_HERE)));
            };
            let name = name.to_owned();
            self.ws();
            if self.peek() != Some('(') {
                segments.push(name);
                continue;
            }
            let args = self.args()?;
            match name.as_str() {
                "getCollection" if segments.is_empty() => {
                    segments.push(
                        string_arg(&args, "getCollection").map_err(|m| self.error_at(at, m))?,
                    );
                }
                "getSiblingDB" | "getSisterDB" if segments.is_empty() => {
                    db = Some(string_arg(&args, &name).map_err(|m| self.error_at(at, m))?);
                }
                _ if segments.is_empty() => {
                    return Ok(Statement::Database {
                        db,
                        call: Call { name, args },
                    });
                }
                _ => {
                    let call = Call { name, args };
                    let chain = self.chain()?;
                    return Ok(Statement::Collection {
                        db,
                        collection: segments.join("."),
                        call,
                        chain,
                    });
                }
            }
        }
    }

    /// `.sort({…}).limit(10)` after the first call.
    fn chain(&mut self) -> ParseResult<Vec<Call>> {
        let mut out = Vec::new();
        loop {
            self.ws();
            if self.peek() != Some('.') {
                return Ok(out);
            }
            self.bump();
            self.ws();
            let Some(name) = self.ident() else {
                return Err(self.error(trs!(DRIVERS_EXPECTED_METHOD_NAME_HERE)));
            };
            let name = name.to_owned();
            self.ws();
            if self.peek() != Some('(') {
                return Err(self.error(tr!(DRIVERS_NAME_SHOULD_FOLLOWED, name)));
            }
            let args = self.args()?;
            out.push(Call { name, args });
        }
    }

    /// `( value, value, … )`
    fn args(&mut self) -> ParseResult<Vec<Json>> {
        self.expect('(', "(")?;
        let mut out = Vec::new();
        loop {
            self.ws();
            if self.eat(')') {
                return Ok(out);
            }
            out.push(self.value()?);
            self.ws();
            if self.eat(',') {
                continue;
            }
            self.ws();
            if self.eat(')') {
                return Ok(out);
            }
            return Err(self.error(trs!(DRIVERS_EXPECTED_COMMA_OR_PAREN)));
        }
    }

    fn value(&mut self) -> ParseResult<Json> {
        if self.depth >= MAX_DEPTH {
            return Err(self.error(tr!(DRIVERS_VALUE_NESTED_TOO_DEEP, max = MAX_DEPTH)));
        }
        self.depth += 1;
        let v = self.value_inside();
        self.depth -= 1;
        v
    }

    fn value_inside(&mut self) -> ParseResult<Json> {
        self.ws();
        let start = self.pos;
        match self.peek() {
            None => Err(self.error(trs!(DRIVERS_VALUE_MISSING_HERE))),
            Some('{') => self.object(),
            Some('[') => self.array(),
            Some(q @ ('"' | '\'')) => Ok(Json::String(self.string(q)?)),
            Some('/') => self.regex(),
            Some(c) if c == '-' || c == '+' || c == '.' || c.is_ascii_digit() => self.number(),
            Some(_) => {
                let Some(word) = self.ident() else {
                    return Err(self.error(trs!(DRIVERS_CANT_UNDERSTAND_VALUE_HERE)));
                };
                match word {
                    "true" => Ok(Json::Bool(true)),
                    "false" => Ok(Json::Bool(false)),
                    "null" | "undefined" => Ok(Json::Null),
                    "Infinity" => Ok(json!({"$numberDouble": "Infinity"})),
                    "NaN" => Ok(json!({"$numberDouble": "NaN"})),
                    "MinKey" | "MaxKey" => {
                        self.ws();
                        if self.peek() == Some('(') {
                            self.args()?;
                        }
                        Ok(if word == "MinKey" {
                            json!({"$minKey": 1})
                        } else {
                            json!({"$maxKey": 1})
                        })
                    }
                    "new" => {
                        self.ws();
                        let at = self.pos;
                        let Some(name) = self.ident() else {
                            return Err(self.error(trs!(DRIVERS_NEW_SHOULD_FOLLOWED_TYPE_NAME)));
                        };
                        let name = name.to_owned();
                        self.constructor(&name, at)
                    }
                    other => {
                        let name = other.to_owned();
                        self.constructor(&name, start)
                    }
                }
            }
        }
    }

    fn constructor(&mut self, name: &str, at: usize) -> ParseResult<Json> {
        self.ws();
        if self.peek() != Some('(') {
            return Err(self.error_at(at, tr!(DRIVERS_UNKNOWN_VALUE_NAME_STRINGS_NEED, name)));
        }
        let args = self.args()?;
        build(name, &args).map_err(|m| self.error_at(at, m))
    }

    fn object(&mut self) -> ParseResult<Json> {
        self.bump(); // {
        let mut map = Map::new();
        loop {
            self.ws();
            if self.eat('}') {
                return Ok(Json::Object(map));
            }
            let key = match self.peek() {
                Some(q @ ('"' | '\'')) => self.string(q)?,
                Some(c) if c.is_ascii_digit() => {
                    let s = self.rest();
                    let end = s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len());
                    self.pos += end;
                    s[..end].to_owned()
                }
                _ => match self.ident() {
                    Some(k) => {
                        // Dotted paths without quotes: {address.city: "x"} is not JS, but
                        // easy to type; accept it.
                        let mut k = k.to_owned();
                        while self.peek() == Some('.') {
                            self.bump();
                            match self.ident() {
                                Some(more) => {
                                    k.push('.');
                                    k.push_str(more);
                                }
                                None => {
                                    return Err(self.error(trs!(DRIVERS_EXPECTED_FIELD_NAME)))
                                }
                            }
                        }
                        k
                    }
                    None => return Err(self.error(trs!(DRIVERS_EXPECTED_FIELD_NAME_HERE))),
                },
            };
            self.expect(':', ":")?;
            let v = self.value()?;
            map.insert(key, v);
            self.ws();
            if self.eat(',') {
                continue;
            }
            if self.eat('}') {
                return Ok(Json::Object(map));
            }
            return Err(self.error(trs!(DRIVERS_EXPECTED_COMMA_OR_BRACE)));
        }
    }

    fn array(&mut self) -> ParseResult<Json> {
        self.bump(); // [
        let mut items = Vec::new();
        loop {
            self.ws();
            if self.eat(']') {
                return Ok(Json::Array(items));
            }
            items.push(self.value()?);
            self.ws();
            if self.eat(',') {
                continue;
            }
            if self.eat(']') {
                return Ok(Json::Array(items));
            }
            return Err(self.error(trs!(DRIVERS_EXPECTED_HERE)));
        }
    }

    fn string(&mut self, quote: char) -> ParseResult<String> {
        let start = self.pos;
        self.bump();
        let mut out = String::new();
        loop {
            let Some(c) = self.bump() else {
                return Err(self.error_at(start, trs!(DRIVERS_STRING_HAS_NO_CLOSING_QUOTE)));
            };
            if c == quote {
                return Ok(out);
            }
            if c != '\\' {
                out.push(c);
                continue;
            }
            let at = self.pos;
            let Some(e) = self.bump() else {
                return Err(self.error_at(start, trs!(DRIVERS_STRING_HAS_NO_CLOSING_QUOTE)));
            };
            match e {
                'n' => out.push('\n'),
                'r' => out.push('\r'),
                't' => out.push('\t'),
                'b' => out.push('\u{8}'),
                'f' => out.push('\u{c}'),
                'v' => out.push('\u{b}'),
                '0' => out.push('\0'),
                'x' => {
                    let h = self.rest().get(..2).unwrap_or("");
                    let n = u32::from_str_radix(h, 16)
                        .map_err(|_| self.error_at(at, trs!(DRIVERS_X_SHOULD_FOLLOWED_TWO_HEX)))?;
                    self.pos += 2;
                    out.push(char::from_u32(n).unwrap_or('\u{fffd}'));
                }
                'u' => {
                    let unit = |p: &mut Self| -> ParseResult<u32> {
                        let h = p.rest().get(..4).unwrap_or("");
                        let n = u32::from_str_radix(h, 16).map_err(|_| {
                            p.error_at(at, trs!(DRIVERS_U_SHOULD_FOLLOWED_FOUR_HEX))
                        })?;
                        p.pos += 4;
                        Ok(n)
                    };
                    let hi = unit(self)?;
                    let c = if (0xD800..0xDC00).contains(&hi) && self.rest().starts_with("\\u") {
                        self.pos += 2;
                        let lo = unit(self)?;
                        char::from_u32(0x10000 + ((hi - 0xD800) << 10) + (lo.wrapping_sub(0xDC00)))
                    } else {
                        char::from_u32(hi)
                    };
                    out.push(c.unwrap_or('\u{fffd}'));
                }
                '\n' => {}
                other => out.push(other),
            }
        }
    }

    fn number(&mut self) -> ParseResult<Json> {
        let start = self.pos;
        let r = self.rest();
        let neg = r.starts_with('-');
        let body_start = usize::from(neg || r.starts_with('+'));
        let body = &r[body_start..];
        if let Some(rest) = body.strip_prefix("Infinity") {
            let _ = rest;
            self.pos += body_start + "Infinity".len();
            return Ok(json!({"$numberDouble": if neg { "-Infinity" } else { "Infinity" }}));
        }
        if body.starts_with("0x") || body.starts_with("0X") {
            let hex = &body[2..];
            let end = hex
                .find(|c: char| !c.is_ascii_hexdigit())
                .unwrap_or(hex.len());
            let n = i64::from_str_radix(&hex[..end], 16)
                .map_err(|_| self.error_at(start, trs!(DRIVERS_HEX_NUMBER_TOO_BIG)))?;
            self.pos += body_start + 2 + end;
            return Ok(Json::from(if neg { -n } else { n }));
        }
        let end = body
            .char_indices()
            .find(|&(i, c)| {
                !(c.is_ascii_digit()
                    || c == '.'
                    || c == 'e'
                    || c == 'E'
                    || ((c == '-' || c == '+')
                        && i > 0
                        && matches!(body.as_bytes()[i - 1], b'e' | b'E')))
            })
            .map(|(i, _)| i)
            .unwrap_or(body.len());
        let text = &r[..body_start + end];
        self.pos += body_start + end;
        let clean = text.trim_start_matches('+');
        let is_float = clean.contains(['.', 'e', 'E']);
        if !is_float {
            if let Ok(i) = clean.parse::<i64>() {
                return Ok(Json::from(i));
            }
        }
        match clean.parse::<f64>() {
            Ok(f) if f.is_finite() => Ok(serde_json::Number::from_f64(f)
                .map(Json::Number)
                .unwrap_or(Json::Null)),
            _ => Err(self.error_at(start, tr!(DRIVERS_NOT_VALID_NUMBER, text))),
        }
    }

    fn regex(&mut self) -> ParseResult<Json> {
        let start = self.pos;
        self.bump(); // /
        let mut pattern = String::new();
        let mut in_class = false;
        loop {
            let Some(c) = self.bump() else {
                return Err(self.error_at(start, trs!(DRIVERS_REGULAR_EXPRESSION_HAS_NO_CLOSING)));
            };
            match c {
                '\\' => {
                    pattern.push(c);
                    if let Some(n) = self.bump() {
                        pattern.push(n);
                    }
                }
                '[' => {
                    in_class = true;
                    pattern.push(c);
                }
                ']' => {
                    in_class = false;
                    pattern.push(c);
                }
                '/' if !in_class => break,
                '\n' => {
                    return Err(
                        self.error_at(start, trs!(DRIVERS_REGULAR_EXPRESSION_HAS_NO_CLOSING))
                    )
                }
                _ => pattern.push(c),
            }
        }
        let r = self.rest();
        let end = r
            .find(|c: char| !c.is_ascii_alphabetic())
            .unwrap_or(r.len());
        let mut flags: Vec<char> = r[..end].chars().filter(|c| *c != 'g').collect();
        self.pos += end;
        flags.sort_unstable();
        flags.dedup();
        Ok(
            json!({"$regularExpression": {"pattern": pattern, "options": flags.into_iter().collect::<String>()}}),
        )
    }
}

fn string_arg(args: &[Json], what: &str) -> Result<String, String> {
    match args.first() {
        Some(Json::String(s)) => Ok(s.clone()),
        _ => Err(tr!(DRIVERS_WHAT_NEEDS_STRING_ARGUMENT, what)),
    }
}

/// Shell constructors → canonical Extended JSON.
fn build(name: &str, args: &[Json]) -> Result<Json, String> {
    let str_or_num = |what: &str| -> Result<String, String> {
        match args.first() {
            Some(Json::String(s)) => Ok(s.trim().to_owned()),
            Some(Json::Number(n)) => Ok(n.to_string()),
            _ => Err(tr!(DRIVERS_WHAT_NEEDS_NUMBER_STRING_ARGUMENT, what)),
        }
    };
    match name {
        "ObjectId" | "ObjectID" => match args.first() {
            None => Ok(json!({"$oid": mongodb::bson::oid::ObjectId::new().to_hex()})),
            Some(Json::String(s)) => {
                let s = s.trim();
                if s.len() == 24 && s.chars().all(|c| c.is_ascii_hexdigit()) {
                    Ok(json!({"$oid": s.to_ascii_lowercase()}))
                } else {
                    Err(tr!(DRIVERS_OBJECTID_SHOULD_24_HEX_DIGITS, s))
                }
            }
            _ => Err(trs!(DRIVERS_OBJECTID_NEEDS_STRING_ARGUMENT).into()),
        },
        "ISODate" | "Date" => match args.first() {
            None => Ok(
                json!({"$date": {"$numberLong": mongodb::bson::DateTime::now().timestamp_millis().to_string()}}),
            ),
            Some(Json::Number(n)) => match n.as_i64() {
                Some(ms) => Ok(json!({"$date": {"$numberLong": ms.to_string()}})),
                None => Err(trs!(DRIVERS_DATE_MILLISECONDS_MUST_WHOLE_NUMBER).into()),
            },
            Some(Json::String(s)) => {
                let ms = parse_date(s)?;
                Ok(json!({"$date": {"$numberLong": ms.to_string()}}))
            }
            _ => Err(tr!(DRIVERS_NAME_NEEDS_DATE_STRING, name)),
        },
        "NumberLong" | "Long" => {
            let s = str_or_num("NumberLong")?;
            s.parse::<i64>()
                .map(|n| json!({"$numberLong": n.to_string()}))
                .map_err(|_| tr!(DRIVERS_NUMBERLONG_OUT_RANGE_NOT_WHOLE, s))
        }
        "NumberInt" | "Int32" => {
            let s = str_or_num("NumberInt")?;
            s.parse::<i32>()
                .map(|n| json!({"$numberInt": n.to_string()}))
                .map_err(|_| tr!(DRIVERS_NUMBERINT_OUT_RANGE_NOT_WHOLE, s))
        }
        "Double" => {
            let s = str_or_num("Double")?;
            s.parse::<f64>()
                .map(|f| json!({"$numberDouble": f.to_string()}))
                .map_err(|_| tr!(DRIVERS_NOT_VALID_NUMBER_S, s))
        }
        "NumberDecimal" | "Decimal128" => {
            let s = str_or_num("NumberDecimal")?;
            s.parse::<mongodb::bson::Decimal128>()
                .map_err(|_| tr!(DRIVERS_NOT_VALID_DECIMAL128_S, s))?;
            Ok(json!({"$numberDecimal": s}))
        }
        "Timestamp" => {
            let (t, i) = match args {
                [Json::Number(t), Json::Number(i)] => (t.as_u64(), i.as_u64()),
                [Json::Object(o)] => (
                    o.get("t").and_then(Json::as_u64),
                    o.get("i").and_then(Json::as_u64),
                ),
                [] => (Some(0), Some(0)),
                _ => (None, None),
            };
            match (t, i) {
                (Some(t), Some(i)) if t <= u32::MAX as u64 && i <= u32::MAX as u64 => {
                    Ok(json!({"$timestamp": {"t": t, "i": i}}))
                }
                _ => Err(trs!(DRIVERS_TIMESTAMP_SECONDS_INCREMENT_NEEDS_TWO).into()),
            }
        }
        "BinData" => match args {
            [Json::Number(sub), Json::String(b64)] => {
                let sub = sub
                    .as_u64()
                    .filter(|s| *s <= 255)
                    .ok_or(trs!(DRIVERS_BINDATA_SUBTYPE_SHOULD_0_255))?;
                Ok(json!({"$binary": {"base64": b64, "subType": format!("{sub:02x}")}}))
            }
            _ => Err(trs!(DRIVERS_BINDATA_SUBTYPE_BASE64_NEEDS_TWO).into()),
        },
        "UUID" => {
            let s = match args.first() {
                Some(Json::String(s)) => s.replace('-', ""),
                None => uuid::Uuid::new_v4().simple().to_string(),
                _ => return Err(trs!(DRIVERS_UUID_NEEDS_STRING_ARGUMENT).into()),
            };
            let u = uuid::Uuid::parse_str(&s).map_err(|_| tr!(DRIVERS_NOT_VALID_UUID_S, s))?;
            let bin = Bson::Binary(mongodb::bson::Binary {
                subtype: mongodb::bson::spec::BinarySubtype::Uuid,
                bytes: u.as_bytes().to_vec(),
            });
            Ok(bin.into_canonical_extjson())
        }
        "RegExp" => match args {
            [Json::String(p)] => Ok(json!({"$regularExpression": {"pattern": p, "options": ""}})),
            [Json::String(p), Json::String(f)] => {
                let mut flags: Vec<char> = f.chars().filter(|c| *c != 'g').collect();
                flags.sort_unstable();
                Ok(
                    json!({"$regularExpression": {"pattern": p, "options": flags.into_iter().collect::<String>()}}),
                )
            }
            _ => Err(trs!(DRIVERS_REGEXP_PATTERN_FLAGS).into()),
        },
        _ => Err(tr!(DRIVERS_NAME_ISNT_SUPPORTED_ONLY_LITERALS, name)),
    }
}

/// `2024-05-01`, `2024-05-01T08:30`, `2024-05-01 08:30:00.123+08:00`, … → milliseconds.
/// Without a time zone the time is UTC, like the mongo shell.
pub fn parse_date(s: &str) -> Result<i64, String> {
    let mut t = s.trim().replacen(' ', "T", 1);
    let bad = || tr!(DRIVERS_CANT_UNDERSTAND_DATE_S_E, s);
    if t.len() == 10 {
        t.push_str("T00:00:00Z");
    } else {
        let Some(time_start) = t.find('T') else {
            return Err(bad());
        };
        let time = &t[time_start + 1..];
        let zone_at = time.find(['Z', 'z', '+', '-']);
        let (clock, zone) = match zone_at {
            Some(i) => (time[..i].to_owned(), time[i..].to_ascii_uppercase()),
            None => (time.to_owned(), "Z".to_owned()),
        };
        let clock = if clock.len() == 5 {
            format!("{clock}:00")
        } else {
            clock
        };
        // `+0800` → `+08:00`
        let zone = if zone.len() == 5 && !zone.contains(':') {
            let (hours, minutes) = zone.split_at_checked(3).ok_or_else(bad)?;
            format!("{hours}:{minutes}")
        } else {
            zone
        };
        t = format!("{}T{clock}{zone}", &t[..time_start]);
    }
    mongodb::bson::DateTime::parse_rfc3339_str(&t)
        .map(|d| d.timestamp_millis())
        .map_err(|_| bad())
}

#[cfg(test)]
mod tests {
    use super::*;
    use mongodb::bson::{doc, spec::ElementType};

    #[test]
    fn database_of_statements() {
        let d = |s: &str, db: &str| statement_database(s, db);
        assert_eq!(d("show dbs", "test"), None);
        assert_eq!(d("show databases;", ""), None);
        assert_eq!(d("show collections", "shop"), Some("shop".into()));
        assert_eq!(d("use shop", "test"), Some("shop".into()));
        assert_eq!(
            d("db.adminCommand({listDatabases: 1})", "test"),
            Some("admin".into())
        );
        assert_eq!(
            d("db.getSiblingDB('logs').runCommand({ping: 1})", "test"),
            Some("logs".into())
        );
        assert_eq!(
            d("db.getSiblingDB('logs').events.find()", "shop"),
            Some("logs".into())
        );
        assert_eq!(d("db.orders.find()", "shop"), Some("shop".into()));
        assert_eq!(d("db.orders.find()", ""), None);
        // Not parsed: where it was sent.
        assert_eq!(d("db.orders.find(", "shop"), Some("shop".into()));
        assert_eq!(d("nonsense", ""), None);
    }

    fn v(s: &str) -> Bson {
        parse_value(s).unwrap_or_else(|e| panic!("{s}: {e:?}"))
    }

    #[test]
    fn values_nested_too_deep_are_refused() {
        let nest = |open: &str, close: &str, n: usize| format!("{}1{}", open.repeat(n), close.repeat(n));
        // Unoptimized, the conversion to BSON needs more than a test's 2 MB of stack; the
        // release build needs about 0.4 MB.
        std::thread::Builder::new()
            .stack_size(16 << 20)
            .spawn(move || {
                assert!(parse_value(&nest("[", "]", 199)).is_ok());
                assert!(parse_value(&nest("{a:", "}", 199)).is_ok());
            })
            .unwrap()
            .join()
            .unwrap();
        for n in [201, 100_000] {
            for (open, close) in [("[", "]"), ("{a:", "}"), ("{a:[", "]}"), ("NumberInt(", ")"), ("new Date(", ")"), ("MinKey(", ")")] {
                for s in [nest(open, close, n), open.repeat(n)] {
                    let e = parse_value(&s).unwrap_err();
                    assert!(e.message.contains("200"), "{}", e.message);
                    let e = parse_statement(&format!("db.a.find({s})")).unwrap_err();
                    assert!(e.message.contains("200"), "{}", e.message);
                }
            }
        }
        // Side by side is no nesting.
        assert!(parse_value(&format!("[{}]", "[1],".repeat(5000))).is_ok());
    }

    #[test]
    fn dates_with_other_characters_are_refused() {
        assert!(parse_date("2024-05-01T08:30+0800").is_ok());
        for s in [
            "2024-05-01T08:30+中a",
            "2024-05-01T08:30+a中",
            "2024-05-01T08:30+é12",
            "2024-05-01T中文+0800",
            "2024年5月",
            "T🙂",
            "中T中Z中",
            "",
        ] {
            assert!(parse_date(s).is_err(), "{s}");
        }
        assert!(parse_value(r#"{d: ISODate("2024-05-01T08:30+中a")}"#).is_err());
    }

    #[test]
    fn shell_literals() {
        let d = v(
            r#"{ name: 'Ann', "age": 30, 'tags': ["a", 'b',], nested: {x: 1.0, y: -2.5e3}, n: null }"#,
        );
        let d = d.as_document().unwrap();
        assert_eq!(d.get_str("name").unwrap(), "Ann");
        assert_eq!(d.get("age"), Some(&Bson::Int32(30)));
        assert_eq!(d.get_array("tags").unwrap().len(), 2);
        let nested = d.get_document("nested").unwrap();
        assert_eq!(nested.get("x"), Some(&Bson::Double(1.0)));
        assert_eq!(nested.get("y"), Some(&Bson::Double(-2500.0)));
        assert_eq!(d.get("n"), Some(&Bson::Null));
        // Key order is kept.
        assert_eq!(
            d.keys().collect::<Vec<_>>(),
            ["name", "age", "tags", "nested", "n"]
        );
    }

    #[test]
    fn numbers_keep_their_width() {
        assert_eq!(v("2147483647"), Bson::Int32(i32::MAX));
        assert_eq!(v("2147483648"), Bson::Int64(2147483648));
        assert_eq!(v("9007199254740993"), Bson::Int64(9007199254740993));
        assert_eq!(v("NumberLong(5)"), Bson::Int64(5));
        assert_eq!(
            v("NumberLong(\"9223372036854775807\")"),
            Bson::Int64(i64::MAX)
        );
        assert_eq!(v("NumberInt('7')"), Bson::Int32(7));
        assert_eq!(v("-0x10"), Bson::Int32(-16));
        assert!(matches!(v("Infinity"), Bson::Double(f) if f.is_infinite()));
    }

    #[test]
    fn constructors() {
        let d = v(
            r#"{_id: ObjectId("64b7f0c2a1b2c3d4e5f60718"), at: ISODate("2024-05-01T08:30:00Z"),
                    day: new Date("2024-05-01"), price: NumberDecimal("19.99"),
                    ts: Timestamp(1700000000, 3), bin: BinData(0, "AQID"), u: UUID("123e4567-e89b-12d3-a456-426614174000"),
                    lo: MinKey, hi: MaxKey(), re: /^ab+c/i}"#,
        );
        let d = d.as_document().unwrap();
        assert_eq!(
            d.get_object_id("_id").unwrap().to_hex(),
            "64b7f0c2a1b2c3d4e5f60718"
        );
        assert_eq!(
            d.get_datetime("at").unwrap().timestamp_millis(),
            1714552200000
        );
        assert_eq!(
            d.get_datetime("day").unwrap().timestamp_millis(),
            1714521600000
        );
        assert_eq!(
            d.get("price").unwrap().element_type(),
            ElementType::Decimal128
        );
        assert_eq!(d.get("price").unwrap().to_string(), "19.99");
        assert_eq!(d.get("ts").unwrap().element_type(), ElementType::Timestamp);
        assert_eq!(d.get("bin").unwrap().element_type(), ElementType::Binary);
        match d.get("u").unwrap() {
            Bson::Binary(b) => assert_eq!(b.bytes.len(), 16),
            other => panic!("{other:?}"),
        }
        assert_eq!(d.get("lo"), Some(&Bson::MinKey));
        assert_eq!(d.get("hi"), Some(&Bson::MaxKey));
        match d.get("re").unwrap() {
            Bson::RegularExpression(r) => {
                assert_eq!(r.pattern, "^ab+c");
                assert_eq!(r.options, "i");
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn extended_json_and_operators() {
        let d = v(
            r#"{"_id": {"$oid": "64b7f0c2a1b2c3d4e5f60718"}, "n": {"$numberLong": "12"}, age: {$gt: 30, $type: "int"}, "a.b": {$in: [1, 2]}}"#,
        );
        let d = d.as_document().unwrap();
        assert!(d.get_object_id("_id").is_ok());
        assert_eq!(d.get("n"), Some(&Bson::Int64(12)));
        assert_eq!(
            d.get_document("age").unwrap(),
            &doc! {"$gt": 30, "$type": "int"}
        );
        assert!(d.get_document("a.b").is_ok());
        // Unquoted dotted path.
        let d = v("{address.city: 'Paris'}");
        assert_eq!(
            d.as_document().unwrap().get_str("address.city").unwrap(),
            "Paris"
        );
    }

    #[test]
    fn dates() {
        assert_eq!(parse_date("1970-01-01").unwrap(), 0);
        assert_eq!(parse_date("1970-01-01T00:01").unwrap(), 60_000);
        assert_eq!(parse_date("1970-01-01 08:00:00+08:00").unwrap(), 0);
        assert_eq!(parse_date("1970-01-01T08:00:00.5+0800").unwrap(), 500);
        assert!(parse_date("yesterday").is_err());
    }

    #[test]
    fn errors_point_at_the_problem() {
        let e = parse_value("{a: 1, b: }").unwrap_err();
        assert_eq!(e.offset, 10);
        let e = parse_value("{a: foo}").unwrap_err();
        assert!(e.message.contains("foo"), "{}", e.message);
        let e = parse_value("{a: ObjectId('xyz')}").unwrap_err();
        assert!(e.message.contains("24"), "{}", e.message);
        assert!(parse_value("{a: 1} x").is_err());
        assert!(parse_value("'unterminated").is_err());
        // Offsets count UTF-16 units, like the editor.
        assert_eq!(parse_value("{名字: }").unwrap_err().offset, 5);
    }

    #[test]
    fn statements() {
        let s = parse_statement(
            "db.orders.find({status: 'paid'}, {items: 0})\n  .sort({orderedAt: -1})\n  .limit(5);",
        )
        .unwrap();
        match s {
            Statement::Collection {
                db,
                collection,
                call,
                chain,
            } => {
                assert_eq!(db, None);
                assert_eq!(collection, "orders");
                assert_eq!(call.name, "find");
                assert_eq!(call.args.len(), 2);
                let names: Vec<_> = chain.iter().map(|c| c.name.as_str()).collect();
                assert_eq!(names, ["sort", "limit"]);
            }
            other => panic!("{other:?}"),
        }
        match parse_statement("db.getCollection('order items').countDocuments()").unwrap() {
            Statement::Collection { collection, .. } => assert_eq!(collection, "order items"),
            other => panic!("{other:?}"),
        }
        match parse_statement("db.system.views.find()").unwrap() {
            Statement::Collection { collection, .. } => assert_eq!(collection, "system.views"),
            other => panic!("{other:?}"),
        }
        match parse_statement("db['a-b'].find()").unwrap() {
            Statement::Collection { collection, .. } => assert_eq!(collection, "a-b"),
            other => panic!("{other:?}"),
        }
        match parse_statement("db.getSiblingDB('admin').runCommand({ping: 1})").unwrap() {
            Statement::Database { db, call } => {
                assert_eq!(db.as_deref(), Some("admin"));
                assert_eq!(call.name, "runCommand");
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(
            parse_statement("show collections").unwrap(),
            Statement::Show("collections".into())
        );
        assert_eq!(
            parse_statement("use shop;").unwrap(),
            Statement::Use("shop".into())
        );
        assert!(parse_statement("select * from t").is_err());
        assert!(parse_statement("db.a.find() db.b.find()").is_err());
        // Comments anywhere.
        assert!(parse_statement("// all\ndb.a.find({/* none */})").is_ok());
    }
}
