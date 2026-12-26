//! Normal forms for comparing: two structures that mean the same must compare equal, or the
//! comparison is useless. Everything here is pure and unit tested with pairs that look
//! different but are the same.
//!
//! - Expressions (defaults, checks, generated columns, index expressions and conditions,
//!   views): tokens, keywords and unquoted names lower-cased, needless quotes and
//!   parentheses dropped, PostgreSQL `::type` casts dropped, MySQL charset introducers
//!   (`_utf8mb4'…'`) dropped, `now()` / `CURRENT_TIMESTAMP()` / `LOCALTIMESTAMP` the same.
//! - Types: aliases folded (`int4` = `integer`, `character varying` = `varchar`), MySQL
//!   integer display widths (`int(11)`) and default precisions (`decimal` = `decimal(10,0)`)
//!   dropped, SQLite compared by affinity.
//! - Defaults: values and literal expressions alike (`'0'` = `0` on a number column,
//!   `DEFAULT ('abc')` = `DEFAULT 'abc'`, `DEFAULT NULL` = no default), PostgreSQL
//!   `nextval('…')` without the sequence's name.
//! - Collations: MySQL's effective one (the column's, else the table's), `utf8` = `utf8mb3`.

use crate::design::model::{Column, DefaultValue, TableDesign};
use crate::design::types;
use crate::drivers::DbKind;

// ---------------------------------------------------------------------------------------
// Tokens
// ---------------------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokKind {
    Word,
    /// `"x"`, `` `x` ``, `[x]`: `text` is the name without quotes.
    Quoted,
    /// `'…'`: `text` is the value (quotes and escapes resolved).
    Str,
    Num,
    Punct,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tok {
    pub kind: TokKind,
    pub text: String,
    pub word: bool,
    pub start: usize,
    pub end: usize,
    /// Whitespace (or a comment) before the token.
    pub spaced: bool,
}

fn is_word_start(c: char) -> bool {
    c.is_alphabetic() || c == '_'
}

fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '$'
}

/// `[name]` (SQLite, SQL Server) rather than an array subscript or `ARRAY[…]`: not after a
/// value, and a plain name up to the `]`.
fn bracket_name(rest: &[(usize, char)], prev: Option<&Tok>) -> bool {
    if prev.is_some_and(|p| {
        matches!(
            p.kind,
            TokKind::Word | TokKind::Quoted | TokKind::Str | TokKind::Num
        ) || p.text == ")"
            || p.text == "]"
    }) {
        return false;
    }
    let body: Vec<char> = rest.iter().map(|x| x.1).take_while(|&c| c != ']').collect();
    body.len() < rest.len()
        && !body.is_empty()
        && body
            .iter()
            .all(|&c| c.is_alphanumeric() || c == '_' || c == ' ' || c == '$')
}

/// Splits SQL into tokens; whitespace and comments go.
pub fn tokens(sql: &str) -> Vec<Tok> {
    let chars: Vec<(usize, char)> = sql.char_indices().collect();
    let n = chars.len();
    let at = |i: usize| chars.get(i).map(|x| x.1);
    let pos = |i: usize| chars.get(i).map(|x| x.0).unwrap_or(sql.len());
    let mut out = Vec::new();
    let mut i = 0;
    let mut spaced = false;
    while i < n {
        let c = chars[i].1;
        if c.is_whitespace() {
            spaced = true;
            i += 1;
            continue;
        }
        if c == '-' && at(i + 1) == Some('-') {
            while i < n && chars[i].1 != '\n' {
                i += 1;
            }
            spaced = true;
            continue;
        }
        if c == '/' && at(i + 1) == Some('*') {
            i += 2;
            while i < n && !(chars[i].1 == '*' && at(i + 1) == Some('/')) {
                i += 1;
            }
            i = (i + 2).min(n);
            spaced = true;
            continue;
        }
        let start = i;
        let (kind, text) = if c == '\'' {
            let mut v = String::new();
            i += 1;
            while i < n {
                let ch = chars[i].1;
                if ch == '\'' {
                    if at(i + 1) == Some('\'') {
                        v.push('\'');
                        i += 2;
                        continue;
                    }
                    i += 1;
                    break;
                }
                if ch == '\\' && i + 1 < n {
                    // MySQL escapes; PostgreSQL's standard strings have none, so the
                    // two sides of a comparison read the same either way.
                    let nx = chars[i + 1].1;
                    v.push(match nx {
                        'n' => '\n',
                        't' => '\t',
                        '0' => '\0',
                        other => other,
                    });
                    i += 2;
                    continue;
                }
                v.push(ch);
                i += 1;
            }
            (TokKind::Str, v)
        } else if c == '"' || c == '`' || (c == '[' && bracket_name(&chars[i + 1..], out.last())) {
            let close = if c == '[' { ']' } else { c };
            let mut v = String::new();
            i += 1;
            while i < n {
                let ch = chars[i].1;
                if ch == close {
                    if close != ']' && at(i + 1) == Some(close) {
                        v.push(close);
                        i += 2;
                        continue;
                    }
                    i += 1;
                    break;
                }
                v.push(ch);
                i += 1;
            }
            (TokKind::Quoted, v)
        } else if c.is_ascii_digit() || (c == '.' && at(i + 1).is_some_and(|d| d.is_ascii_digit()))
        {
            while i < n && (chars[i].1.is_ascii_digit() || chars[i].1 == '.') {
                i += 1;
            }
            if i < n
                && matches!(chars[i].1, 'e' | 'E')
                && at(i + 1).is_some_and(|d| d.is_ascii_digit() || d == '-' || d == '+')
            {
                i += 2;
                while i < n && chars[i].1.is_ascii_digit() {
                    i += 1;
                }
            }
            (TokKind::Num, sql[pos(start)..pos(i)].to_owned())
        } else if is_word_start(c) {
            while i < n && is_word_char(chars[i].1) {
                i += 1;
            }
            (TokKind::Word, sql[pos(start)..pos(i)].to_owned())
        } else if c == ':' && at(i + 1) == Some(':') {
            i += 2;
            (TokKind::Punct, "::".to_owned())
        } else if "<>=!|&~^%#@+-*/?".contains(c) {
            // Operators of several characters (`<>`, `||`, `->>`…); a sign is its own token.
            i += 1;
            while i < n && "<>=!|&~^%#@".contains(chars[i].1) && !(c == '-' || c == '+') {
                i += 1;
            }
            (TokKind::Punct, sql[pos(start)..pos(i)].to_owned())
        } else {
            i += 1;
            (TokKind::Punct, c.to_string())
        };
        out.push(Tok {
            word: kind == TokKind::Word,
            kind,
            text,
            start: pos(start),
            end: pos(i),
            spaced,
        });
        spaced = false;
    }
    out
}

/// Names a text uses (words and quoted names), for guessing what a view reads.
pub fn identifiers(sql: &str) -> Vec<String> {
    tokens(sql)
        .into_iter()
        .filter(|t| matches!(t.kind, TokKind::Word | TokKind::Quoted))
        .map(|t| t.text)
        .collect()
}

// ---------------------------------------------------------------------------------------
// Expressions
// ---------------------------------------------------------------------------------------

/// Words that may continue a type name after `::` (`character varying`, `double precision`,
/// `timestamp with time zone`).
const TYPE_TAIL: &[&str] = &["varying", "precision", "with", "without", "time", "zone"];

fn is_simple_ident(s: &str) -> bool {
    let mut cs = s.chars();
    cs.next()
        .is_some_and(|c| c.is_ascii_lowercase() || c == '_')
        && cs.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
}

#[cfg(test)]
/// Index of the `)` closing the `(` at `open`.
fn closing(toks: &[Tok], open: usize) -> Option<usize> {
    let mut depth = 0;
    for (i, t) in toks.iter().enumerate().skip(open) {
        if t.kind == TokKind::Punct {
            match t.text.as_str() {
                "(" => depth += 1,
                ")" => {
                    depth -= 1;
                    if depth == 0 {
                        return Some(i);
                    }
                }
                _ => {}
            }
        }
    }
    None
}

fn punct(t: &Tok, p: &str) -> bool {
    t.kind == TokKind::Punct && t.text == p
}

/// Drops `::type` casts (PostgreSQL).
fn drop_casts(toks: Vec<Tok>) -> Vec<Tok> {
    let close = closings(&toks);
    let mut out: Vec<Tok> = Vec::with_capacity(toks.len());
    let mut i = 0;
    while i < toks.len() {
        if !punct(&toks[i], "::") {
            out.push(toks[i].clone());
            i += 1;
            continue;
        }
        i += 1;
        // name, schema-qualified names
        if i < toks.len() && matches!(toks[i].kind, TokKind::Word | TokKind::Quoted) {
            i += 1;
            while i + 1 < toks.len()
                && punct(&toks[i], ".")
                && matches!(toks[i + 1].kind, TokKind::Word | TokKind::Quoted)
            {
                i += 2;
            }
        }
        while i < toks.len()
            && toks[i].word
            && TYPE_TAIL
                .iter()
                .any(|w| toks[i].text.eq_ignore_ascii_case(w))
        {
            i += 1;
        }
        if i < toks.len() && punct(&toks[i], "(") {
            if let Some(c) = close[i] {
                i = c + 1;
            }
        }
        while i + 1 < toks.len() && punct(&toks[i], "[") && punct(&toks[i + 1], "]") {
            i += 2;
        }
    }
    out
}

/// A token as written in the normal form.
fn render(t: &Tok) -> String {
    match t.kind {
        TokKind::Str => format!("'{}'", t.text.replace('\'', "''")),
        TokKind::Quoted => format!("\"{}\"", t.text),
        _ => t.text.clone(),
    }
}

/// Each `(`'s `)`, as [`closing`] finds it, for all of them in one pass.
fn closings(toks: &[Tok]) -> Vec<Option<usize>> {
    let mut close = vec![None; toks.len()];
    let mut open: Vec<usize> = Vec::new();
    for (i, t) in toks.iter().enumerate() {
        if punct(t, "(") {
            open.push(i);
        } else if punct(t, ")") {
            if let Some(o) = open.pop() {
                close[o] = Some(i);
            }
        }
    }
    close
}

/// The tokens still there, in order: taking one out costs the same wherever it is.
struct Linked {
    next: Vec<usize>,
    prev: Vec<usize>,
    head: usize,
    tail: usize,
}

impl Linked {
    const NONE: usize = usize::MAX;

    fn new(n: usize) -> Self {
        let none = Self::NONE;
        Linked {
            next: (1..=n).map(|i| if i < n { i } else { none }).collect(),
            prev: (0..n).map(|i| if i > 0 { i - 1 } else { none }).collect(),
            head: if n > 0 { 0 } else { none },
            tail: if n > 0 { n - 1 } else { none },
        }
    }

    fn unlink(&mut self, x: usize) {
        let (p, q) = (self.prev[x], self.next[x]);
        if p == Self::NONE {
            self.head = q;
        } else {
            self.next[p] = q;
        }
        if q == Self::NONE {
            self.tail = p;
        } else {
            self.prev[q] = p;
        }
    }
}

/// Drops `( x )` around one token that is not a function's argument list, and a pair that
/// only wraps another pair: `((a > 0))` → `(a > 0)`.
///
/// In time with the length however deep it nests: pairs found once (dropping a pair leaves the
/// others' pairs as they are), tokens taken out of a linked list.
fn drop_parens(toks: Vec<Tok>) -> Vec<Tok> {
    const NONE: usize = Linked::NONE;
    let close = closings(&toks);
    let mut l = Linked::new(toks.len());
    loop {
        let mut changed = false;
        let mut i = l.head;
        while i != NONE {
            if let (true, Some(c)) = (punct(&toks[i], "("), close[i]) {
                let (p, a) = (l.prev[i], l.next[i]);
                let call = p != NONE
                    && (matches!(toks[p].kind, TokKind::Word | TokKind::Quoted) && !is_operator_word(&toks[p].text) || punct(&toks[p], "]"));
                let single = a != c
                    && l.next[a] == c
                    && matches!(toks[a].kind, TokKind::Word | TokKind::Quoted | TokKind::Str | TokKind::Num);
                let wraps_pair = a != c && punct(&toks[a], "(") && close[a].is_some_and(|ca| l.next[ca] == c);
                if (single && !call) || wraps_pair {
                    l.unlink(c);
                    l.unlink(i);
                    changed = true;
                    // What followed the dropped `(` is looked at next, with its new neighbours.
                    i = a;
                    continue;
                }
            }
            i = l.next[i];
        }
        // The whole expression in one pair.
        let (h, t) = (l.head, l.tail);
        if h != NONE && h != t && punct(&toks[h], "(") && close[h] == Some(t) {
            l.unlink(t);
            l.unlink(h);
            changed = true;
        }
        if !changed {
            break;
        }
    }
    let mut keep = vec![false; toks.len()];
    let mut i = l.head;
    while i != NONE {
        keep[i] = true;
        i = l.next[i];
    }
    toks.into_iter().zip(keep).filter_map(|(t, k)| k.then_some(t)).collect()
}

/// Words after which `(` opens a group, not an argument list.
fn is_operator_word(w: &str) -> bool {
    matches!(
        w.to_ascii_lowercase().as_str(),
        "and"
            | "or"
            | "not"
            | "in"
            | "is"
            | "like"
            | "between"
            | "when"
            | "then"
            | "else"
            | "case"
            | "select"
            | "where"
            | "on"
            | "as"
            | "any"
            | "all"
            | "exists"
            | "return"
            | "returns"
    )
}

/// Normal form of an expression: tokens joined by single spaces.
pub fn expr(d: DbKind, e: &str) -> String {
    expr_tokens(d, e)
        .iter()
        .map(render)
        .collect::<Vec<_>>()
        .join(" ")
}

pub fn expr_tokens(d: DbKind, e: &str) -> Vec<Tok> {
    // MySQL shows the quotes of generated columns and checks escaped: `_utf8mb4\'a\'`.
    let unescaped;
    let e = if d == DbKind::Mysql && e.contains("\\'") && !e.replace("\\'", "").contains('\'') {
        unescaped = e.replace("\\'", "'");
        unescaped.as_str()
    } else {
        e
    };
    let mut toks = tokens(e);
    // MySQL charset introducers: `_utf8mb4'abc'`.
    toks = {
        let mut out: Vec<Tok> = Vec::with_capacity(toks.len());
        for (i, t) in toks.iter().enumerate() {
            let next_is_str = toks
                .get(i + 1)
                .is_some_and(|n| n.kind == TokKind::Str && !n.spaced);
            if t.word && t.text.starts_with('_') && next_is_str {
                continue;
            }
            out.push(t.clone());
        }
        out
    };
    if d == DbKind::Postgres {
        toks = drop_casts(toks);
    }
    for t in &mut toks {
        match t.kind {
            TokKind::Word => t.text = t.text.to_lowercase(),
            TokKind::Quoted => {
                let folded = if d == DbKind::Postgres {
                    t.text.clone()
                } else {
                    t.text.to_lowercase()
                };
                if is_simple_ident(&folded) {
                    t.kind = TokKind::Word;
                    t.word = true;
                }
                t.text = folded;
            }
            TokKind::Punct if t.text == "!=" => t.text = "<>".into(),
            _ => {}
        }
    }
    // Synonyms of the current time.
    let mut out: Vec<Tok> = Vec::with_capacity(toks.len());
    let mut i = 0;
    while i < toks.len() {
        let t = &toks[i];
        let now_like = t.word
            && (t.text == "now"
                || t.text == "current_timestamp"
                || (d == DbKind::Mysql
                    && matches!(t.text.as_str(), "localtimestamp" | "localtime")));
        if now_like {
            let mut tok = t.clone();
            tok.text = "current_timestamp".into();
            out.push(tok);
            // `()` adds nothing; `(3)` is a precision and stays.
            if toks.get(i + 1).is_some_and(|x| punct(x, "("))
                && toks.get(i + 2).is_some_and(|x| punct(x, ")"))
            {
                i += 3;
                continue;
            }
            i += 1;
            continue;
        }
        out.push(t.clone());
        i += 1;
    }
    drop_parens(out)
}

/// Removes `<qualifier>.` before names (a view or routine of schema `a` and one of schema
/// `b` that read their own tables).
pub fn unqualify(text: &str, qualifier: &str) -> String {
    let toks = tokens(text);
    let mut out = String::with_capacity(text.len());
    let mut last = 0;
    let mut i = 0;
    while i + 1 < toks.len() {
        let t = &toks[i];
        if matches!(t.kind, TokKind::Word | TokKind::Quoted)
            && t.text == qualifier
            && punct(&toks[i + 1], ".")
            && toks[i + 1].start == t.end
        {
            out.push_str(&text[last..t.start]);
            last = toks[i + 1].end;
            i += 2;
            continue;
        }
        i += 1;
    }
    out.push_str(&text[last..]);
    out
}

// ---------------------------------------------------------------------------------------
// Types
// ---------------------------------------------------------------------------------------

/// SQLite type affinity of a declared type (<https://www.sqlite.org/datatype3.html>).
pub fn sqlite_affinity(declared: &str) -> &'static str {
    let u = declared.to_ascii_uppercase();
    if u.contains("INT") {
        "INTEGER"
    } else if u.contains("CHAR") || u.contains("CLOB") || u.contains("TEXT") {
        "TEXT"
    } else if u.contains("BLOB") || u.trim().is_empty() {
        "BLOB"
    } else if u.contains("REAL") || u.contains("FLOA") || u.contains("DOUB") {
        "REAL"
    } else {
        "NUMERIC"
    }
}

fn arg(s: &Option<String>) -> Option<String> {
    s.as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_ascii_lowercase())
}

/// Normal form of a column's type.
pub fn column_type(d: DbKind, c: &Column) -> String {
    match d {
        DbKind::Sqlite => {
            let declared = types::render(d, c);
            sqlite_affinity(&declared).to_owned()
        }
        DbKind::Postgres => {
            let raw = c.data_type.trim();
            let base = if raw.contains('"') {
                raw.to_owned()
            } else {
                types::canonical(d, raw)
            };
            let (mut len, mut scale) = (arg(&c.length), arg(&c.scale));
            match base.as_str() {
                "char" | "bit" if len.is_none() => len = Some("1".into()),
                "timestamp" | "timestamptz" | "time" | "timetz" | "interval"
                    if len.as_deref() == Some("6") =>
                {
                    len = None
                }
                "numeric" if len.is_some() && scale.is_none() => scale = Some("0".into()),
                _ => {}
            }
            let mut out = base;
            if let Some(l) = len {
                out.push_str(&format!(
                    "({l}{})",
                    scale.map(|s| format!(",{s}")).unwrap_or_default()
                ));
            }
            if c.array {
                out.push_str("[]");
            }
            out
        }
        _ => {
            let base = types::canonical(d, &c.data_type);
            let (mut len, mut scale) = (arg(&c.length), arg(&c.scale));
            match base.as_str() {
                "tinyint" | "smallint" | "mediumint" | "int" | "bigint" => len = None,
                "decimal" => {
                    len = Some(len.unwrap_or_else(|| "10".into()));
                    scale = Some(scale.unwrap_or_else(|| "0".into()));
                }
                "char" | "binary" | "bit" if len.is_none() => len = Some("1".into()),
                "datetime" | "timestamp" | "time" if len.as_deref() == Some("0") => len = None,
                "year" => len = None,
                _ => {}
            }
            let mut out = base.clone();
            if matches!(base.as_str(), "enum" | "set") {
                out.push_str(&format!(
                    "({})",
                    c.values
                        .iter()
                        .map(|v| format!("'{}'", v.replace('\'', "''")))
                        .collect::<Vec<_>>()
                        .join(",")
                ));
            } else if let Some(l) = len {
                out.push_str(&format!(
                    "({l}{})",
                    scale.map(|s| format!(",{s}")).unwrap_or_default()
                ));
            }
            if c.unsigned && !matches!(base.as_str(), "enum" | "set") {
                out.push_str(" unsigned");
            }
            out
        }
    }
}

// ---------------------------------------------------------------------------------------
// Defaults
// ---------------------------------------------------------------------------------------

/// `0.50` → `0.5`, `+007` → `7`, `1e3` → `1000`; `None` when not a number.
pub fn number(s: &str) -> Option<String> {
    let t = s.trim();
    let (neg, body) = match t.strip_prefix('-') {
        Some(b) => (true, b.trim_start()),
        None => (false, t.strip_prefix('+').unwrap_or(t).trim_start()),
    };
    if body.is_empty()
        || !body
            .chars()
            .all(|c| c.is_ascii_digit() || matches!(c, '.' | 'e' | 'E' | '+' | '-'))
    {
        return None;
    }
    if !body
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_digit() || c == '.')
    {
        return None;
    }
    let canon = if body.contains(['e', 'E']) {
        let v: f64 = body.parse().ok()?;
        format!("{v}")
    } else {
        if body.matches('.').count() > 1 || body.contains(['+', '-']) {
            return None;
        }
        let (int, frac) = body.split_once('.').unwrap_or((body, ""));
        let int = int.trim_start_matches('0');
        let frac = frac.trim_end_matches('0');
        let int = if int.is_empty() { "0" } else { int };
        if frac.is_empty() {
            int.to_owned()
        } else {
            format!("{int}.{frac}")
        }
    };
    Some(if neg && canon != "0" {
        format!("-{canon}")
    } else {
        canon
    })
}

fn numeric_column(d: DbKind, c: &Column) -> bool {
    if d == DbKind::Sqlite {
        return matches!(
            sqlite_affinity(&types::render(d, c)),
            "INTEGER" | "REAL" | "NUMERIC"
        );
    }
    matches!(
        types::category(d, &c.data_type),
        "integer" | "decimal" | "float"
    ) && !c.array
}

fn bool_column(d: DbKind, c: &Column) -> bool {
    types::category(d, &c.data_type) == "bool" && !c.array
}

fn literal(d: DbKind, c: &Column, v: &str) -> String {
    if numeric_column(d, c) || bool_column(d, c) && d != DbKind::Postgres {
        if let Some(n) = number(v) {
            return n;
        }
    }
    if bool_column(d, c) || d == DbKind::Mysql && types::canonical(d, &c.data_type) == "tinyint" {
        match v.trim().to_ascii_lowercase().as_str() {
            "t" | "true" | "y" | "yes" | "on" | "1" => return "true".into(),
            "f" | "false" | "n" | "no" | "off" | "0" => return "false".into(),
            _ => {}
        }
    }
    format!("'{}'", v.replace('\'', "''"))
}

/// Normal form of a column's default; `None` = no default (an explicit `DEFAULT NULL` too).
pub fn default(d: DbKind, c: &Column) -> Option<String> {
    let dv = c.default.as_ref()?;
    let e = match dv {
        DefaultValue::Value(v) => return Some(literal(d, c, v)),
        DefaultValue::Expression(e) => e,
    };
    let toks = expr_tokens(d, e);
    match toks.as_slice() {
        [] => None,
        [t] if t.word && t.text == "null" => None,
        [t] if t.kind == TokKind::Str => Some(literal(d, c, &t.text)),
        [t] if t.kind == TokKind::Num => Some(literal(d, c, &t.text)),
        [s, t] if punct(s, "-") && t.kind == TokKind::Num => {
            Some(literal(d, c, &format!("-{}", t.text)))
        }
        [t] if t.word && matches!(t.text.as_str(), "true" | "false") => {
            Some(literal(d, c, &t.text))
        }
        // PostgreSQL: nextval('seq'): the sequence is compared on its own.
        [f, ..] if d == DbKind::Postgres && f.word && f.text == "nextval" => {
            Some("nextval(…)".into())
        }
        _ => Some(toks.iter().map(render).collect::<Vec<_>>().join(" ")),
    }
}

/// MySQL `ON UPDATE CURRENT_TIMESTAMP` and friends.
pub fn on_update(d: DbKind, c: &Column) -> Option<String> {
    c.on_update
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| expr(d, s))
}

// ---------------------------------------------------------------------------------------
// Collations, names, comments
// ---------------------------------------------------------------------------------------

/// MySQL aliases: `utf8` is `utf8mb3`.
pub fn mysql_collation(s: &str) -> String {
    let l = s.trim().to_ascii_lowercase();
    if l == "utf8" {
        return "utf8mb3".into();
    }
    match l.strip_prefix("utf8_") {
        Some(rest) => format!("utf8mb3_{rest}"),
        None => l,
    }
}

/// What a column's text is compared with: MySQL the column's collation, else the table's;
/// PostgreSQL / SQLite the column's (`None` = the default).
pub fn column_collation(d: DbKind, t: &TableDesign, c: &Column) -> Option<String> {
    match d {
        DbKind::Mysql => {
            if !types::takes_charset(d, &c.data_type) {
                return None;
            }
            let own = c
                .collation
                .as_deref()
                .or(c.charset.as_deref())
                .filter(|s| !s.trim().is_empty());
            own.or(t.options.collation.as_deref())
                .or(t.options.charset.as_deref())
                .map(mysql_collation)
        }
        DbKind::Postgres => {
            let co = c
                .collation
                .as_deref()?
                .trim()
                .replace('"', "")
                .to_lowercase();
            (!co.is_empty() && co != "default" && co != "pg_catalog.default").then_some(co)
        }
        _ => {
            let co = c.collation.as_deref()?.trim().to_ascii_uppercase();
            (!co.is_empty() && co != "BINARY").then_some(co)
        }
    }
}

pub fn comment(s: &Option<String>) -> Option<String> {
    s.as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

/// Column and table names: PostgreSQL is exact, MySQL and SQLite ignore case.
pub fn name_key(d: DbKind, s: &str) -> String {
    if d == DbKind::Postgres {
        s.to_owned()
    } else {
        s.to_lowercase()
    }
}

/// `*` and `?` wildcards, case-insensitive.
pub fn wildcard(pattern: &str, name: &str) -> bool {
    let p: Vec<char> = pattern.trim().to_lowercase().chars().collect();
    let s: Vec<char> = name.to_lowercase().chars().collect();
    let (mut pi, mut si) = (0, 0);
    let (mut star, mut mark) = (None, 0);
    while si < s.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == s[si]) {
            pi += 1;
            si += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some(pi);
            mark = si;
            pi += 1;
        } else if let Some(st) = star {
            pi = st + 1;
            mark += 1;
            si = mark;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

/// Whether the include / exclude patterns keep `name`.
pub fn kept(include: &[String], exclude: &[String], name: &str) -> bool {
    let inc: Vec<&String> = include.iter().filter(|p| !p.trim().is_empty()).collect();
    (inc.is_empty() || inc.iter().any(|p| wildcard(p, name)))
        && !exclude
            .iter()
            .filter(|p| !p.trim().is_empty())
            .any(|p| wildcard(p, name))
}

/// Light normal form for whole statements (routines, triggers): tokens, words lower-cased.
pub fn statement(text: &str) -> String {
    tokens(text)
        .iter()
        .map(|t| match t.kind {
            TokKind::Word => t.text.to_lowercase(),
            _ => render(t),
        })
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::design::model::{DefaultValue, TableOptions};

    /// The way pairs were dropped before 1.15.3 (one search for each `(`): the reference.
    fn drop_parens_slow(mut toks: Vec<Tok>) -> Vec<Tok> {
        loop {
            let mut changed = false;
            let mut i = 0;
            while i < toks.len() {
                if punct(&toks[i], "(") {
                    if let Some(c) = closing(&toks, i) {
                        let call = i > 0
                            && matches!(toks[i - 1].kind, TokKind::Word | TokKind::Quoted)
                            && !is_operator_word(&toks[i - 1].text)
                            || i > 0 && punct(&toks[i - 1], "]");
                        let single = c == i + 2
                            && matches!(
                                toks[i + 1].kind,
                                TokKind::Word | TokKind::Quoted | TokKind::Str | TokKind::Num
                            );
                        let wraps_pair = c > i + 1
                            && punct(&toks[i + 1], "(")
                            && closing(&toks, i + 1) == Some(c - 1);
                        if (single && !call) || wraps_pair {
                            toks.remove(c);
                            toks.remove(i);
                            changed = true;
                            continue;
                        }
                    }
                }
                i += 1;
            }
            // The whole expression in one pair.
            if toks.len() >= 2 && punct(&toks[0], "(") && closing(&toks, 0) == Some(toks.len() - 1) {
                toks.pop();
                toks.remove(0);
                changed = true;
            }
            if !changed {
                return toks;
            }
        }
    }

    /// v1.15.2 sweep: 30,000 levels took seconds (each `(` searched for its `)`). The same
    /// answers as before, for any order of parentheses, words and calls, in time with the length.
    #[test]
    fn deep_parentheses_in_linear_time() {
        let words = ["(", ")", "a", "f", "and", "'s'", "1", "]", "+", "("];
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let mut rnd = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for _ in 0..20_000 {
            let len = (rnd() % 14) as usize;
            let src: Vec<&str> = (0..len).map(|_| words[(rnd() % words.len() as u64) as usize]).collect();
            let toks = tokens(&src.join(" "));
            let close = closings(&toks);
            for (i, t) in toks.iter().enumerate() {
                if punct(t, "(") {
                    assert_eq!(close[i], closing(&toks, i), "{src:?}");
                }
            }
            let a: Vec<String> = drop_parens(toks.clone()).iter().map(render).collect();
            let b: Vec<String> = drop_parens_slow(toks).iter().map(render).collect();
            assert_eq!(a, b, "{src:?}");
        }
        let n = 30_000;
        for e in [format!("{}a{}", "(".repeat(n), ")".repeat(n)), format!("{}a{}", "f(".repeat(n), ")".repeat(n)), "(a)+".repeat(n), format!("{}1{}", "(x::numeric(".repeat(n / 2), "))".repeat(n / 2))] {
            let t = std::time::Instant::now();
            let _ = expr(DbKind::Postgres, &e);
            assert!(t.elapsed() < std::time::Duration::from_secs(2), "{:?} for {}…", t.elapsed(), &e[..20]);
        }
        assert_eq!(expr(DbKind::Postgres, &format!("{}a{}", "(".repeat(n), ")".repeat(n))), "a");
    }

    fn col(t: &str) -> Column {
        let (data_type, length, scale) = types::split_args(t);
        Column {
            id: "c1".into(),
            name: "c".into(),
            data_type,
            length,
            scale,
            nullable: true,
            ..Default::default()
        }
    }

    fn with_default(t: &str, dv: DefaultValue) -> Column {
        Column {
            default: Some(dv),
            ..col(t)
        }
    }

    fn v(s: &str) -> DefaultValue {
        DefaultValue::Value(s.into())
    }
    fn e(s: &str) -> DefaultValue {
        DefaultValue::Expression(s.into())
    }

    // ---- PostgreSQL ----

    #[test]
    fn pg_type_aliases() {
        let d = DbKind::Postgres;
        assert_eq!(
            column_type(d, &col("int4")),
            column_type(d, &col("integer"))
        );
        assert_eq!(column_type(d, &col("int")), column_type(d, &col("integer")));
        assert_eq!(
            column_type(d, &col("character varying(20)")),
            column_type(d, &col("varchar(20)"))
        );
        assert_eq!(
            column_type(d, &col("float8")),
            column_type(d, &col("double precision"))
        );
        assert_eq!(
            column_type(d, &col("bool")),
            column_type(d, &col("boolean"))
        );
        assert_eq!(
            column_type(d, &col("timestamp with time zone")),
            column_type(d, &col("timestamptz"))
        );
        assert_eq!(
            column_type(d, &col("timestamptz(6)")),
            column_type(d, &col("timestamptz"))
        );
        assert_eq!(
            column_type(d, &col("decimal(10)")),
            column_type(d, &col("numeric(10,0)"))
        );
        assert_eq!(
            column_type(d, &col("bpchar")),
            column_type(d, &col("character(1)"))
        );
        assert_ne!(
            column_type(d, &col("varchar(20)")),
            column_type(d, &col("varchar(30)"))
        );
        assert_ne!(
            column_type(d, &col("integer")),
            column_type(d, &col("bigint"))
        );
    }

    #[test]
    fn pg_default_casts() {
        let d = DbKind::Postgres;
        let text = |dv| with_default("text", dv);
        assert_eq!(
            default(d, &text(e("'abc'::text"))),
            default(d, &text(v("abc")))
        );
        assert_eq!(
            default(d, &text(e("'abc'::character varying"))),
            default(d, &text(e("'abc'::text")))
        );
        assert_eq!(
            default(d, &text(e("('a'::text || 'b'::character varying)"))),
            default(d, &text(e("'a' || 'b'")))
        );
        let n = |dv| with_default("numeric(10,2)", dv);
        assert_eq!(default(d, &n(e("0.00"))), default(d, &n(v("0"))));
        assert_eq!(default(d, &n(e("'-1'::integer"))), default(d, &n(v("-1"))));
        let ts = |dv| with_default("timestamptz", dv);
        assert_eq!(
            default(d, &ts(e("now()"))),
            default(d, &ts(e("CURRENT_TIMESTAMP")))
        );
        let b = |dv| with_default("boolean", dv);
        assert_eq!(default(d, &b(v("true"))), default(d, &b(e("TRUE"))));
        assert_ne!(default(d, &b(v("true"))), default(d, &b(v("false"))));
        // Serial-like defaults: the sequence's name and schema do not matter.
        let i = |dv| with_default("integer", dv);
        assert_eq!(
            default(d, &i(e("nextval('t_id_seq'::regclass)"))),
            default(d, &i(e("nextval('public.other_seq'::regclass)")))
        );
        assert_eq!(default(d, &i(e("NULL::integer"))), None);
    }

    #[test]
    fn pg_identifiers_and_quotes() {
        let d = DbKind::Postgres;
        assert_eq!(expr(d, "\"price\" > 0"), expr(d, "PRICE > 0"));
        assert_eq!(expr(d, "((price > (0)::numeric))"), expr(d, "price > 0"));
        assert_ne!(expr(d, "\"Price\" > 0"), expr(d, "price > 0"));
        assert_eq!(expr(d, "status::text = ANY (ARRAY['a'::character varying, 'b'::character varying]::text[])"), expr(d, "(status)::text = ANY ((ARRAY['a'::varchar, 'b'::varchar])::text[])"));
        assert_eq!(
            unqualify("SELECT a.id FROM shop.a JOIN \"shop\".b ON true", "shop"),
            "SELECT a.id FROM a JOIN b ON true"
        );
    }

    // ---- MySQL ----

    #[test]
    fn mysql_display_widths() {
        let d = DbKind::Mysql;
        assert_eq!(column_type(d, &col("int(11)")), column_type(d, &col("int")));
        assert_eq!(
            column_type(d, &col("bigint(20)")),
            column_type(d, &col("bigint"))
        );
        assert_eq!(
            column_type(d, &col("tinyint(4)")),
            column_type(d, &col("tinyint"))
        );
        assert_eq!(column_type(d, &col("integer")), column_type(d, &col("int")));
        assert_eq!(
            column_type(d, &col("decimal")),
            column_type(d, &col("decimal(10,0)"))
        );
        assert_eq!(
            column_type(d, &col("numeric(12)")),
            column_type(d, &col("decimal(12,0)"))
        );
        assert_eq!(
            column_type(d, &col("datetime(0)")),
            column_type(d, &col("datetime"))
        );
        assert_eq!(
            column_type(d, &col("year(4)")),
            column_type(d, &col("year"))
        );
        assert_ne!(
            column_type(d, &col("decimal(10,2)")),
            column_type(d, &col("decimal(12,2)"))
        );
        let mut u = col("int(10)");
        u.unsigned = true;
        assert_ne!(column_type(d, &u), column_type(d, &col("int")));
    }

    #[test]
    fn mysql_defaults() {
        let d = DbKind::Mysql;
        let i = |dv| with_default("int", dv);
        assert_eq!(default(d, &i(v("0"))), default(d, &i(e("'0'"))));
        assert_eq!(default(d, &i(v("0"))), default(d, &i(e("(0)"))));
        let dec = |dv| with_default("decimal(10,2)", dv);
        assert_eq!(default(d, &dec(v("0.00"))), default(d, &dec(v("0"))));
        let t = |dv| with_default("text", dv);
        // TEXT defaults are expressions: DEFAULT ('abc'), shown as _utf8mb4'abc'.
        assert_eq!(default(d, &t(e("_utf8mb4'abc'"))), default(d, &t(v("abc"))));
        assert_eq!(default(d, &t(e("('abc')"))), default(d, &t(v("abc"))));
        let ts = |dv| with_default("timestamp", dv);
        assert_eq!(
            default(d, &ts(e("CURRENT_TIMESTAMP"))),
            default(d, &ts(e("current_timestamp()")))
        );
        assert_eq!(
            default(d, &ts(e("now()"))),
            default(d, &ts(e("CURRENT_TIMESTAMP")))
        );
        assert_eq!(
            default(d, &ts(e("LOCALTIMESTAMP"))),
            default(d, &ts(e("CURRENT_TIMESTAMP")))
        );
        let ts3 = |dv| with_default("datetime(3)", dv);
        assert_eq!(
            default(d, &ts3(e("CURRENT_TIMESTAMP(3)"))),
            default(d, &ts3(e("now(3)")))
        );
        assert_ne!(
            default(d, &ts3(e("CURRENT_TIMESTAMP(3)"))),
            default(d, &ts3(e("CURRENT_TIMESTAMP")))
        );
        assert_eq!(default(d, &i(e("NULL"))), None);
        let mut on = col("timestamp");
        on.on_update = Some("CURRENT_TIMESTAMP".into());
        let mut on2 = col("timestamp");
        on2.on_update = Some("current_timestamp()".into());
        assert_eq!(on_update(d, &on), on_update(d, &on2));
        assert_eq!(expr(d, "(`price` > 0)"), expr(d, "price > 0"));
        assert_eq!(
            expr(d, "concat(_utf8mb4\\'a\\',`b`)"),
            expr(d, "CONCAT('a', b)")
        );
    }

    #[test]
    fn mysql_charsets() {
        let d = DbKind::Mysql;
        let table = |co: &str| TableDesign {
            options: TableOptions {
                charset: Some("utf8mb4".into()),
                collation: Some(co.into()),
                ..Default::default()
            },
            ..Default::default()
        };
        // A column that states the table's collation is the same as one that inherits it.
        let mut explicit = col("varchar(20)");
        explicit.charset = Some("utf8mb4".into());
        explicit.collation = Some("utf8mb4_0900_ai_ci".into());
        let inherited = col("varchar(20)");
        assert_eq!(
            column_collation(d, &table("utf8mb4_0900_ai_ci"), &explicit),
            column_collation(d, &table("utf8mb4_0900_ai_ci"), &inherited)
        );
        assert_ne!(
            column_collation(d, &table("utf8mb4_general_ci"), &inherited),
            column_collation(d, &table("utf8mb4_0900_ai_ci"), &inherited)
        );
        assert_eq!(
            mysql_collation("utf8_general_ci"),
            mysql_collation("utf8mb3_general_ci")
        );
        assert_eq!(mysql_collation("UTF8"), "utf8mb3");
        assert_eq!(column_collation(d, &table("x"), &col("int")), None);
    }

    // ---- SQLite ----

    #[test]
    fn sqlite_affinities() {
        let d = DbKind::Sqlite;
        assert_eq!(column_type(d, &col("INT")), column_type(d, &col("INTEGER")));
        assert_eq!(
            column_type(d, &col("varchar ( 20 )")),
            column_type(d, &col("TEXT"))
        );
        assert_eq!(
            column_type(d, &col("NVARCHAR(100)")),
            column_type(d, &col("text"))
        );
        assert_eq!(column_type(d, &col("DOUBLE")), column_type(d, &col("REAL")));
        assert_eq!(
            column_type(d, &col("DECIMAL(10,2)")),
            column_type(d, &col("NUMERIC"))
        );
        assert_eq!(column_type(d, &col("")), column_type(d, &col("BLOB")));
        assert_ne!(
            column_type(d, &col("TEXT")),
            column_type(d, &col("INTEGER"))
        );
    }

    #[test]
    fn sqlite_defaults_and_text() {
        let d = DbKind::Sqlite;
        let i = |dv| with_default("INTEGER", dv);
        assert_eq!(default(d, &i(e("'0'"))), default(d, &i(v("0"))));
        assert_eq!(default(d, &i(e("(0)"))), default(d, &i(v("0"))));
        let t = |dv| with_default("TEXT", dv);
        assert_eq!(
            default(d, &t(e("current_timestamp"))),
            default(d, &t(e("CURRENT_TIMESTAMP")))
        );
        assert_eq!(
            default(d, &t(e("(datetime( 'now' ))"))),
            default(d, &t(e("datetime('now')")))
        );
        assert_ne!(default(d, &t(e("'0'"))), default(d, &t(e("'1'"))));
        assert_eq!(default(d, &t(e("NULL"))), None);
        assert_eq!(expr(d, "\"qty\"   >=0"), expr(d, "QTY >= 0"));
        assert_eq!(expr(d, "[qty] > 0 -- positive"), expr(d, "`qty`>0"));
        assert_eq!(
            statement("CREATE VIEW v AS\n  SELECT  a FROM t"),
            statement("create view v as select a from t")
        );
    }

    #[test]
    fn numbers_and_wildcards() {
        assert_eq!(number("0.50").as_deref(), Some("0.5"));
        assert_eq!(number("+007").as_deref(), Some("7"));
        assert_eq!(number("-0.0").as_deref(), Some("0"));
        assert_eq!(number("1e3").as_deref(), Some("1000"));
        assert_eq!(number("abc"), None);
        assert!(wildcard("order*", "orders"));
        assert!(wildcard("*_log", "access_LOG"));
        assert!(wildcard("t?", "t1"));
        assert!(!wildcard("t?", "t12"));
        assert!(kept(&[], &["tmp_*".into()], "orders"));
        assert!(!kept(&[], &["tmp_*".into()], "tmp_x"));
        assert!(!kept(&["a*".into()], &[], "b"));
    }
}
