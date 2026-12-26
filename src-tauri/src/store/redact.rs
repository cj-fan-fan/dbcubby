//! The rules of each kind for passwords in statements: one layer of [`super::secret`] (a text
//! they would change may hold a password, and isn't kept or sent at all), and what the users
//! panel shows of the statements it is about to run.
//!
//! Each language gets a small tokenizer, so a password is found by its position in the
//! statement (the string after `IDENTIFIED BY`, after `PASSWORD`, the argument of `AUTH`,
//! the value of `pwd:`) and quotes, comments and escapes cannot hide or fake one. Only the
//! secret's text is replaced (`'***'`); everything else stays as typed.
//!
//! A password that isn't a proper string (wrong or missing quotes) has no certain end: in the
//! statements that set one, everything from there to the end of the text is hidden.
//!
//! Inside any string, `scheme://user:secret@host` and `password=secret` (libpq / ODBC style
//! connection strings) are hidden too.
//!
//! Statements commented out are read by the same rules, once: a copy of the text as long as
//! it with only the comments' text in it (lines commented out one by one read together), and
//! what is found there stays inside its own comment. MySQL's `/*!50706 … */` is a statement.
//!
//! Once 1.17.0 is released, a change to these rules raises `SCRUB_RULES` in `store::history` and
//! `agent::log` by 1, or what 1.17.0 kept as typed isn't read again (see [`super::secret`]).

use crate::drivers::DbKind;

pub const MASK: &str = "***";

/// The statement with its secrets replaced, and the secrets themselves.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Redacted {
    pub text: String,
    pub secrets: Vec<String>,
}

pub fn redact(kind: DbKind, text: &str) -> Redacted {
    match kind {
        DbKind::Mysql | DbKind::Postgres | DbKind::Sqlite => redact_sql(kind, text),
        DbKind::Redis => redact_redis(text),
        DbKind::Mongodb => redact_mongo(text),
    }
}

/// What is stored instead of a text that may hold a password ([`super::secret`]): query
/// history, backup records, agent activity, Q&A history, scheduled runs. Fixed, in both
/// languages: it doesn't follow the language of the day it was written; the app shows its own
/// words for exactly this text.
pub const NOT_KEPT: &str = "\u{8fd9}\u{6761}\u{8bed}\u{53e5}\u{91cc}\u{6709}\u{5bc6}\u{7801}\u{ff0c}\u{6ca1}\u{6709}\u{8bb0}\u{4e0b} / Holds a password: not kept";

/// A span of the source to replace with a masked version.
struct Edit {
    start: usize,
    end: usize,
    with: String,
    secret: String,
    /// The closing quote is missing: the span runs to the end of the text.
    open: bool,
}

/// `src[start..end]`, or the mask when that isn't a piece of the text: what can't be cut
/// out cleanly is hidden, never shown.
fn cut(src: &str, start: usize, end: usize) -> &str {
    src.get(start..end).unwrap_or(MASK)
}

fn is_quote(c: char) -> bool {
    matches!(c, '\'' | '"' | '`')
}

/// The quotes of Chinese text, typed by mistake.
fn is_wrong_quote(c: char) -> bool {
    matches!(c, '‘' | '’' | '“' | '”' | '＇' | '＂' | '「' | '」')
}

/// How much of a hidden rest is taken apart to find its words in a message.
const TAIL_WORDS: usize = 4096;

/// Everything from `start` to the end of the text.
fn rest_of(src: &str, start: usize) -> Edit {
    Edit {
        start,
        end: src.len(),
        with: MASK.into(),
        secret: cut(src, start, src.len()).to_owned(),
        open: true,
    }
}

fn apply(src: &str, mut edits: Vec<Edit>) -> Redacted {
    edits.sort_by_key(|e| e.start);
    let mut text = String::with_capacity(src.len());
    let mut secrets: Vec<String> = Vec::new();
    let mut at = 0;
    for e in edits {
        if e.start < at {
            // Overlapping: its start is already hidden, the rest of it goes too.
            at = at.max(e.end);
        } else {
            text.push_str(cut(src, at, e.start));
            text.push_str(&e.with);
            at = e.end;
        }
        let mut add = |s: &str| {
            if !s.is_empty() && !secrets.iter().any(|x| x == s) {
                secrets.push(s.to_owned());
            }
        };
        add(&e.secret);
        if e.open {
            // The server's message may quote only a part of what follows the open quote.
            let trim = |s: &str| {
                s.trim_matches(|c: char| c.is_whitespace() || matches!(c, ';' | ')' | '}'))
                    .to_owned()
            };
            add(&trim(&e.secret));
            let words: String = e.secret.chars().take(TAIL_WORDS).collect();
            for piece in words.split(|c: char| is_quote(c) || is_wrong_quote(c)) {
                add(&trim(piece));
            }
            for word in words.split(|c: char| c.is_whitespace() || is_quote(c) || is_wrong_quote(c)) {
                add(&trim(word));
                for part in word.split(|c: char| !is_word(c)) {
                    add(part);
                }
            }
        }
    }
    text.push_str(cut(src, at, src.len()));
    Redacted { text, secrets }
}

/// For a text with an unclosed quote. One missing quote turns every later string inside out
/// (`'app@'%' IDENTIFIED BY 'secret'`), so the tokens can't say where the secret is. Every
/// place that looks like a password is hidden from its quote to the end of the text.
/// `prose`: the text of comments, where `don't` leaves a quote open and words like
/// "identified" mean nothing on their own.
fn unclosed(src: &str, out: &mut Vec<Edit>, prose: bool) {
    let lower = src.to_ascii_lowercase();
    let mut first = src.len();
    let mut hide = |quote: usize| first = first.min(quote + 1);
    let statement = |k: usize, key: &str| match key {
        "identified" => {
            let next = lower[k + key.len()..].trim_start();
            ["by", "with", "as", "via"].iter().any(|w| next.starts_with(w) && !next[w.len()..].starts_with(|c: char| is_word(c)))
        }
        "password for" => lower[..k].trim_end().ends_with("set"),
        _ => true,
    };
    // The secret is in one of the strings that follow.
    for key in ["identified", "password for", "changeuserpassword", "auth("] {
        if let Some(k) = lower.match_indices(key).map(|(k, _)| k).find(|&k| !prose || statement(k, key)) {
            let after = k + key.len();
            if let Some(q) = lower[after..].find(is_quote) {
                hide(after + q);
            }
        }
    }
    // PASSWORD '…', password = '…', PASSWORD('…'), "pwd": '…'
    for key in ["password", "pwd"] {
        for (k, _) in lower.match_indices(key) {
            let rest = &lower[k + key.len()..];
            let rest = rest.strip_prefix(is_quote).unwrap_or(rest);
            let rest = rest.trim_start();
            let rest = rest.strip_prefix(['=', ':', '(']).unwrap_or(rest);
            let rest = rest.trim_start();
            if rest.starts_with(is_quote) {
                hide(lower.len() - rest.len());
            }
        }
    }
    if first < src.len() {
        out.push(rest_of(src, first));
    }
}

/// Secrets inside a string's content: URI user info and `password=` pairs. `offset` is
/// where `content` starts in the source.
fn embedded(content: &str, offset: usize, out: &mut Vec<Edit>) {
    // scheme://user:secret@host
    let mut search = 0;
    while let Some(i) = content[search..].find("://") {
        let auth_start = search + i + 3;
        let rest = &content[auth_start..];
        let end = rest
            .find(|c: char| {
                c == '/' || c == '?' || c == '#' || c.is_whitespace() || c == '"' || c == '\''
            })
            .unwrap_or(rest.len());
        let authority = &rest[..end];
        if let Some(at) = authority.rfind('@') {
            if let Some(colon) = authority[..at].find(':') {
                let s = auth_start + colon + 1;
                let e = auth_start + at;
                if e > s {
                    out.push(Edit {
                        start: offset + s,
                        end: offset + e,
                        with: MASK.into(),
                        secret: content[s..e].to_owned(),
                        open: false,
                    });
                }
            }
        }
        search = auth_start;
    }
    // password=secret / pwd=secret (connection strings); the value ends at a space or `;`.
    let lower = content.to_ascii_lowercase();
    for key in ["password", "pwd"] {
        let mut from = 0;
        while let Some(i) = lower[from..].find(key) {
            let k = from + i;
            from = k + key.len();
            let before_ok = k == 0 || !is_word(lower.as_bytes()[k - 1] as char);
            let mut v = k + key.len();
            while lower.as_bytes().get(v) == Some(&b' ') {
                v += 1;
            }
            if !before_ok || lower.as_bytes().get(v) != Some(&b'=') {
                continue;
            }
            v += 1;
            while lower.as_bytes().get(v) == Some(&b' ') {
                v += 1;
            }
            // `password=)`, `password=, `: nothing given (a note about the key, not a value).
            if content[v..].chars().next().is_some_and(|c| matches!(c, ')' | ']' | '}' | ',') || (!c.is_ascii() && !c.is_alphanumeric())) {
                from = from.max(v);
                continue;
            }
            // `password=?`, `password=%s`, `password={{ x }}`, `password=NULL`, `password=MD5(?)`:
            // what the loose rules don't take as a value isn't one here either.
            if !crate::store::loose::value_follows(key, &content[v..]) {
                from = from.max(v);
                continue;
            }
            let end = content[v..]
                .find(|c: char| c.is_whitespace() || c == ';' || c == '&')
                .map(|e| v + e)
                .unwrap_or(content.len());
            // On after the value (a key inside it is hidden with it; looking again from each
            // would take the square of `password=password=…`).
            from = from.max(end);
            if end > v {
                out.push(Edit {
                    start: offset + v,
                    end: offset + end,
                    with: MASK.into(),
                    secret: content[v..end].to_owned(),
                    open: false,
                });
            }
        }
    }
}

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '$'
}

fn word_end(src: &str, start: usize) -> usize {
    let rest = cut(src, start, src.len());
    start + rest.find(|c| !is_word(c)).unwrap_or(rest.len())
}

// ---------------------------------------------------------------------------------------
// SQL (MySQL, PostgreSQL, SQLite)
// ---------------------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tok {
    Word,
    /// String literal; `inner` is the span of its content.
    Str {
        inner: (usize, usize),
    },
    QuotedIdent,
    Punct(char),
}

#[derive(Debug, Clone, Copy)]
struct Token {
    tok: Tok,
    start: usize,
    end: usize,
    /// A string or quoted name without its closing quote.
    open: bool,
}

/// The text of a comment, without its markers.
#[derive(Debug, Clone, Copy)]
struct Comment {
    start: usize,
    end: usize,
    /// `--`, `#` or `//`, to the end of the line.
    line: bool,
}

/// Where a block comment's text ends, and the comment. PostgreSQL's nest.
fn block_end(src: &str, from: usize, nested: bool) -> (usize, usize) {
    let b = src.as_bytes();
    let mut depth = 1;
    let mut j = from;
    while j + 1 < b.len() {
        if b[j] == b'*' && b[j + 1] == b'/' {
            depth -= 1;
            if depth == 0 {
                return (j, j + 2);
            }
            j += 2;
        } else if nested && b[j] == b'/' && b[j + 1] == b'*' {
            depth += 1;
            j += 2;
        } else {
            j += 1;
        }
    }
    (b.len(), b.len())
}

/// The tokens, and the comments skipped. `loose`: quotes and comments are plain characters,
/// for a text whose quotes don't pair up. `inside`: the text is that of comments, where
/// comment markers are plain characters (a line commented out twice).
fn sql_scan(kind: DbKind, src: &str, loose: bool, inside: bool, mut comments: Option<&mut Vec<Comment>>) -> Vec<Token> {
    let b = src.as_bytes();
    let n = b.len();
    let mut out = Vec::new();
    let mut i = 0;
    let mysql = kind == DbKind::Mysql;
    // In MySQL's `/*!50706 … */`, which runs.
    let mut runs = false;
    while i < n {
        let c = b[i];
        let ch = src[i..].chars().next().unwrap_or(' ');
        if ch.is_whitespace() {
            i += ch.len_utf8();
        } else if loose && !is_word(ch) {
            out.push(Token {
                tok: Tok::Punct(ch),
                start: i,
                end: i + ch.len_utf8(),
                open: false,
            });
            i += ch.len_utf8();
        } else if inside {
            // (Below: markers are punctuation.)
            i = sql_plain(kind, src, i, &mut out);
        } else if mysql && runs && src[i..].starts_with("*/") {
            runs = false;
            i += 2;
        } else if mysql && (src[i..].starts_with("/*!") || src[i..].starts_with("/*M!")) {
            i += if b[i + 2] == b'!' { 3 } else { 4 };
            while i < n && b[i].is_ascii_digit() {
                i += 1;
            }
            runs = true;
        } else if c == b'-' && b.get(i + 1) == Some(&b'-') || (mysql && c == b'#') {
            let start = i + if c == b'#' { 1 } else { 2 };
            let end = src[i..].find('\n').map_or(n, |e| i + e);
            if let Some(cs) = comments.as_deref_mut() {
                cs.push(Comment { start, end, line: true });
            }
            i = (end + 1).min(n);
        } else if c == b'/' && b.get(i + 1) == Some(&b'*') {
            let (end, after) = block_end(src, i + 2, kind == DbKind::Postgres);
            if let Some(cs) = comments.as_deref_mut() {
                cs.push(Comment { start: i + 2, end, line: false });
            }
            i = after;
        } else {
            i = sql_plain(kind, src, i, &mut out);
        }
    }
    out
}

/// One token of [`sql_scan`] other than a comment; where the next one starts.
fn sql_plain(kind: DbKind, src: &str, mut i: usize, out: &mut Vec<Token>) -> usize {
    let b = src.as_bytes();
    let n = b.len();
    let mysql = kind == DbKind::Mysql;
    let c = b[i];
    let ch = src[i..].chars().next().unwrap_or(' ');
    {
        if c == b'\'' || (mysql && c == b'"') {
            let backslash = mysql || (i > 0 && matches!(b[i - 1], b'e' | b'E'));
            let q = quoted(b, i, c, backslash);
            out.push(Token {
                tok: Tok::Str { inner: q.inner },
                start: i,
                end: q.end,
                open: q.open,
            });
            i = q.end;
        } else if c == b'"' || c == b'`' || (kind == DbKind::Sqlite && c == b'[') {
            let close = if c == b'[' { b']' } else { c };
            let q = quoted(b, i, close, false);
            out.push(Token {
                tok: Tok::QuotedIdent,
                start: i,
                end: q.end,
                open: q.open,
            });
            i = q.end;
        } else if c == b'$' && kind == DbKind::Postgres && !(i > 0 && is_word(b[i - 1] as char)) {
            // $tag$ … $tag$
            let tag_end = src[i + 1..]
                .find(|ch: char| !(ch.is_alphanumeric() || ch == '_'))
                .map(|e| i + 1 + e);
            match tag_end {
                Some(t) if b[t] == b'$' && !b.get(i + 1).is_some_and(|d| d.is_ascii_digit()) => {
                    let tag = &src[i..=t];
                    let body = t + 1;
                    let found = src[body..].find(tag).map(|e| body + e);
                    let close = found.unwrap_or(n);
                    let end = (close + tag.len()).min(n);
                    out.push(Token {
                        tok: Tok::Str {
                            inner: (body, close),
                        },
                        start: i,
                        end,
                        open: found.is_none(),
                    });
                    i = end;
                }
                _ => {
                    out.push(Token {
                        tok: Tok::Punct('$'),
                        start: i,
                        end: i + 1,
                        open: false,
                    });
                    i += 1;
                }
            }
        } else if is_word(ch) {
            let start = i;
            i = word_end(src, i);
            // E'…' escape strings: the prefix is part of the literal.
            if kind == DbKind::Postgres
                && i - start == 1
                && matches!(b[start], b'e' | b'E')
                && b.get(i) == Some(&b'\'')
            {
                return i;
            }
            out.push(Token {
                tok: Tok::Word,
                start,
                end: i,
                open: false,
            });
        } else {
            out.push(Token {
                tok: Tok::Punct(ch),
                start: i,
                end: i + ch.len_utf8(),
                open: false,
            });
            i += ch.len_utf8();
        }
    }
    i
}

struct Quoted {
    /// The span of the content. Without a closing quote it runs to the end of the text.
    inner: (usize, usize),
    /// Exclusive, after the closing quote.
    end: usize,
    /// The closing quote is missing.
    open: bool,
}

/// The quoted run starting at `i`; doubled quotes escape (not in MongoDB's shell, see
/// `doubled`), and backslashes when `backslash`.
fn quoted(b: &[u8], i: usize, close: u8, backslash: bool) -> Quoted {
    quoted_run(b, i, close, backslash, true)
}

fn quoted_run(b: &[u8], i: usize, close: u8, backslash: bool, doubled: bool) -> Quoted {
    let mut j = i + 1;
    while j < b.len() {
        if backslash && b[j] == b'\\' {
            j += 2;
            continue;
        }
        if b[j] == close {
            if doubled && b.get(j + 1) == Some(&close) && close != b']' {
                j += 2;
                continue;
            }
            return Quoted {
                inner: (i + 1, j),
                end: j + 1,
                open: false,
            };
        }
        j += 1;
    }
    Quoted {
        inner: (i + 1, b.len()),
        end: b.len(),
        open: true,
    }
}

fn redact_sql(kind: DbKind, src: &str) -> Redacted {
    let mut edits = Vec::new();
    let mut comments = Vec::new();
    let toks = sql_scan(kind, src, false, false, Some(&mut comments));
    sql_edits(kind, src, &toks, false, &mut edits);
    // What is commented out, by the same rules, once (not the comments in a comment's text).
    if let Some((copy, groups)) = comment_copy(src, &comments) {
        let toks = sql_scan(kind, &copy, false, true, None);
        let mut inner = Vec::new();
        sql_edits(kind, &copy, &toks, true, &mut inner);
        clip(src, inner, &groups, &mut edits);
    }
    apply(src, edits)
}

/// A copy of `src` as long as it is with only the text of the comments in it: lines commented
/// out one by one read as one text, each other comment on its own (a `;` before each).
/// With the comments' groups.
fn comment_copy(src: &str, comments: &[Comment]) -> Option<(String, Vec<(usize, usize)>)> {
    if comments.is_empty() {
        return None;
    }
    let mut copy = vec![b' '; src.len()];
    let mut groups: Vec<(usize, usize)> = Vec::new();
    let mut last_line = false;
    for c in comments {
        let joined = c.line && last_line;
        match groups.last_mut() {
            Some(g) if joined && matches!(cut(src, g.1, c.start).trim_start(), "--" | "#" | "//") => g.1 = c.end,
            _ => {
                groups.push((c.start, c.end));
                if let Some(at) = c.start.checked_sub(1).and_then(|k| copy.get_mut(k)) {
                    *at = b';';
                }
            }
        }
        if let (Some(to), Some(from)) = (copy.get_mut(c.start..c.end), src.as_bytes().get(c.start..c.end)) {
            to.copy_from_slice(from);
        }
        last_line = c.line;
    }
    String::from_utf8(copy).ok().map(|s| (s, groups))
}

/// The edits found in a [`comment_copy`], each inside its own group of comments: what
/// stands outside them isn't touched.
/// (`groups` are in order and apart: found by halves.)
fn clip(src: &str, edits: Vec<Edit>, groups: &[(usize, usize)], out: &mut Vec<Edit>) {
    for mut e in edits {
        let at = groups.partition_point(|g| g.1 <= e.start);
        let Some(&(_, end)) = groups.get(at).filter(|g| g.0 <= e.start) else {
            continue;
        };
        e.end = e.end.min(end);
        if e.end > e.start {
            e.secret = cut(src, e.start, e.end).to_owned();
            out.push(e);
        }
    }
}

/// The secrets of one text. `inside`: a [`comment_copy`].
fn sql_edits(kind: DbKind, src: &str, toks: &[Token], inside: bool, out: &mut Vec<Edit>) {
    let word = |t: &Token| -> Option<String> {
        (t.tok == Tok::Word).then(|| cut(src, t.start, t.end).to_ascii_uppercase())
    };
    let mut edits = Vec::new();
    let mut masked = vec![false; toks.len()];
    let mask_at = |idx: usize, edits: &mut Vec<Edit>, masked: &mut Vec<bool>| {
        if let Tok::Str { inner: (s, e) } = toks[idx].tok {
            masked[idx] = true;
            // `password = ''`: empty, no password.
            if e == s {
                return;
            }
            edits.push(Edit {
                start: s,
                end: e,
                with: MASK.into(),
                secret: cut(src, s, e).to_owned(),
                open: toks[idx].open,
            });
        }
    };
    // Index of the string a secret keyword at `i` refers to: skips `=`, `(`, and the
    // `PASSWORD(…)` function of old MySQL. The last answer is kept: a keyword among the tokens
    // it skipped gets the same one (else `password(password(…` takes the square of its length).
    let last_after: std::cell::Cell<Option<(usize, usize, Option<usize>)>> = std::cell::Cell::new(None);
    let secret_after = |from: usize| -> Option<usize> {
        if let Some((f, stop, got)) = last_after.get() {
            if f <= from && from < stop {
                return got;
            }
        }
        let mut i = from + 1;
        let got = loop {
            if i >= toks.len() {
                break None;
            }
            match toks[i].tok {
                Tok::Str { .. } => break Some(i),
                Tok::Punct('=') | Tok::Punct('(') => i += 1,
                Tok::Word if word(&toks[i]).as_deref() == Some("PASSWORD") => i += 1,
                _ => break None,
            }
        };
        last_after.set(Some((from, i, got)));
        got
    };
    // Where `SET PASSWORD FOR …` reached, kept the same way: (from, where).
    let mut last_for: Option<(usize, usize)> = None;

    let mut i = 0;
    let mut in_identified = false;
    let mut query = false;
    while i < toks.len() {
        if i == 0 || toks[i - 1].tok == Tok::Punct(';') {
            query = matches!(word(&toks[i]).as_deref(), Some("SELECT" | "WITH"));
        }
        let Some(w) = word(&toks[i]) else {
            if matches!(toks[i].tok, Tok::Punct(';')) {
                in_identified = false;
            }
            i += 1;
            continue;
        };
        // Another statement after a SELECT without its `;` (`SELECT 1 CREATE SERVER … OPTIONS
        // (password '…')`): no alias there. (Only ever hides more.)
        if query && matches!(w.as_str(), "CREATE" | "ALTER" | "OPTIONS" | "GRANT" | "IDENTIFIED" | "SET" | "INSERT" | "UPDATE" | "DROP") {
            query = false;
        }
        if w.ends_with("PASSWORD") {
            let mut j = i;
            // SET PASSWORD FOR 'user'@'host' = '…': the account is not the secret.
            if toks.get(i + 1).and_then(word).as_deref() == Some("FOR") {
                let mut k = i + 2;
                let mut from = k;
                if let Some((f, stop)) = last_for.filter(|&(f, stop)| f <= k && k <= stop) {
                    (from, k) = (f, stop);
                }
                while k < toks.len()
                    && !matches!(toks[k].tok, Tok::Punct('=') | Tok::Punct(';'))
                    && word(&toks[k]).as_deref() != Some("TO")
                {
                    k += 1;
                }
                last_for = Some((from, k));
                if k < toks.len() && word(&toks[k]).as_deref() == Some("TO") {
                    i = k + 1; // TO RANDOM
                    continue;
                }
                j = k;
            }
            // `SELECT password "密码"`: the column's alias.
            if let Some(s) = secret_after(j).filter(|&s| !query || s > j + 1) {
                mask_at(s, &mut edits, &mut masked);
                i = s + 1;
                continue;
            }
        } else if w == "IDENTIFIED" {
            in_identified = true;
            // IDENTIFIED BY '…' | IDENTIFIED WITH plugin [BY '…' | AS 'hash']
            let mut j = i + 1;
            if toks.get(j).and_then(word).as_deref() == Some("WITH") {
                j += 2; // the plugin name (word or string)
            }
            if matches!(toks.get(j).and_then(word).as_deref(), Some("BY" | "AS")) {
                if let Some(s) = secret_after(j) {
                    mask_at(s, &mut edits, &mut masked);
                    i = s + 1;
                    continue;
                }
            }
        } else if w == "REPLACE" && in_identified {
            // ALTER USER … IDENTIFIED BY 'new' REPLACE 'current'
            if let Some(s) = secret_after(i) {
                mask_at(s, &mut edits, &mut masked);
                i = s + 1;
                continue;
            }
        }
        i += 1;
    }
    // Connection strings and URIs inside the remaining string literals.
    for (idx, t) in toks.iter().enumerate() {
        if let (Tok::Str { inner: (s, e) }, false) = (t.tok, masked[idx]) {
            if e > s {
                embedded(cut(src, s, e), s, &mut edits);
            }
        }
    }
    account_passwords(src, toks, &mut edits);
    let open = toks.iter().any(|t| t.open);
    if open {
        unclosed(src, &mut edits, inside);
    }
    if open || mispaired(src, toks, &masked) {
        account_passwords(src, &sql_scan(kind, src, true, inside, None), &mut edits);
    }
    out.extend(edits);
}

/// The quotes are closed but around the wrong text (`'app IDENTIFIED BY 'secret`): a string
/// touches the next word, or has the password's keyword in it.
fn mispaired(src: &str, toks: &[Token], masked: &[bool]) -> bool {
    toks.iter().enumerate().any(|(k, t)| {
        let Tok::Str { inner: (s, e) } = t.tok else {
            return false;
        };
        let touches = toks.get(k + 1).is_some_and(|n| {
            n.start == t.end && matches!(n.tok, Tok::Word | Tok::Str { .. } | Tok::QuotedIdent)
        });
        let keyword = || {
            let text = cut(src, s, e).to_ascii_lowercase();
            text.contains("identified ") || text.contains("password ")
        };
        touches || (!masked[k] && keyword())
    })
}

/// The statements that create or change an account or its password. Where the password belongs
/// but no proper string stands there, the rest of the text is hidden.
fn account_passwords(src: &str, toks: &[Token], out: &mut Vec<Edit>) {
    let up = |k: usize| -> String {
        match toks.get(k) {
            Some(t) if t.tok == Tok::Word => cut(src, t.start, t.end).to_ascii_uppercase(),
            _ => String::new(),
        }
    };
    let is = |k: usize, words: &[&str]| words.contains(&up(k).as_str());
    let punct = |k: usize, c: char| toks.get(k).is_some_and(|t| t.tok == Tok::Punct(c));
    let touches = |k: usize| k > 0 && toks.get(k).is_some_and(|t| t.start == toks[k - 1].end);
    // A word standing alone: not `null'` or `expire-1`.
    let alone = |k: usize| !touches(k + 1) || [';', ',', ')'].iter().any(|&c| punct(k + 1, c));
    // Hides the value at token `k`; true when everything after it is hidden, too.
    let value = |k: usize, out: &mut Vec<Edit>| -> bool {
        // The text ends before the value.
        let Some(from) = toks.get(k - 1).map(|t| t.end) else {
            return false;
        };
        let gap = cut(src, from, toks.get(k).map_or(src.len(), |t| t.start));
        // `BY #secret`: read as a comment. (An `E` before its quote isn't one.)
        if !matches!(gap.trim(), "" | "e" | "E") {
            out.push(rest_of(src, from + gap.len() - gap.trim_start().len()));
            return true;
        }
        let Some(t) = toks.get(k) else { return false };
        // A placeholder (`?`, `$1`, `:name`): its value is given apart, with its own rules.
        let bound = toks.get(k + 1).is_some_and(|n| n.tok == Tok::Word && n.start == t.end);
        let placeholder = match t.tok {
            Tok::Punct('?') => !touches(k + 1) || [';', ',', ')'].iter().any(|&c| punct(k + 1, c)),
            Tok::Punct(':') => bound,
            Tok::Punct('$') => bound && toks.get(k + 1).is_some_and(|n| cut(src, n.start, n.end).bytes().all(|b| b.is_ascii_digit())),
            _ => false,
        };
        if placeholder {
            return false;
        }
        let string_follows = toks
            .get(k + 1)
            .is_some_and(|n| matches!(n.tok, Tok::Str { .. }) || n.start == t.end && n.tok == Tok::Word);
        match t.tok {
            Tok::Str { inner: (s, e) } if !string_follows => {
                if e > s {
                    out.push(Edit {
                        start: s,
                        end: e,
                        with: MASK.into(),
                        secret: cut(src, s, e).to_owned(),
                        open: t.open,
                    });
                }
                t.open
            }
            // Nothing there.
            Tok::Punct(';' | ',' | ')') if !touches(k + 1) => false,
            _ => {
                // After the opening quote, if there is one (`E'`, `$$`).
                let mut start = t.start;
                let rest = cut(src, start, src.len());
                let body = rest.strip_prefix(['e', 'E']).unwrap_or(rest);
                if body.starts_with(is_quote) {
                    start = src.len() - body.len() + 1;
                } else if rest.starts_with("$$") {
                    start += 2;
                }
                if start < src.len() {
                    out.push(rest_of(src, start));
                }
                true
            }
        }
    };
    // `PASSWORD('…')`, `IDENTIFIED BY PASSWORD '…'` of old MySQL.
    let function = |k: usize| -> usize {
        let call = punct(k + 1, '(');
        let hash = up(k) == "PASSWORD" && matches!(toks.get(k + 1), Some(t) if matches!(t.tok, Tok::Str { .. }));
        if up(k).ends_with("PASSWORD") && (call || hash) {
            k + 1 + usize::from(call)
        } else {
            k
        }
    };

    #[derive(PartialEq)]
    enum Scope {
        No,
        /// CREATE / ALTER USER and SET PASSWORD.
        Account,
        /// GRANT … IDENTIFIED BY: PASSWORD is a column or table there.
        Grant,
    }
    let mut scope = Scope::No;
    let mut identified = false;
    let mut k = 0;
    while k < toks.len() {
        let first = k == 0 || punct(k - 1, ';');
        if first {
            scope = Scope::No;
            identified = false;
        }
        if is(k, &["CREATE", "ALTER"]) {
            let or_replace = if up(k + 1) == "OR" && up(k + 2) == "REPLACE" { 2 } else { 0 };
            let what = k + 1 + or_replace;
            if is(what, &["USER", "ROLE", "GROUP"]) {
                scope = Scope::Account;
                // The account's name comes next, whatever it is called.
                k = what + 1;
                while is(k, &["IF", "NOT", "EXISTS"]) {
                    k += 1;
                }
                if up(k) == "PASSWORD" {
                    k += 1;
                }
                continue;
            }
        }
        if first && up(k) == "GRANT" {
            scope = Scope::Grant;
        } else if first && up(k) == "SET" && up(k + 1) == "PASSWORD" {
            scope = Scope::Account;
        }
        if scope == Scope::No {
            k += 1;
            continue;
        }
        let word = up(k);
        let mut at = None;
        if word == "IDENTIFIED" {
            identified = true;
            let mut j = k + 1;
            while is(j, &["WITH", "VIA", "OR"]) {
                // The plugin: a word, or a quoted name (several tokens when `loose`).
                j += 2;
                while j < toks.len() && touches(j) && !punct(j, ';') {
                    j += 1;
                }
            }
            if is(j, &["BY", "AS", "USING"]) && !(up(j + 1) == "RANDOM" && up(j + 2) == "PASSWORD") {
                at = Some(function(j + 1));
            }
        } else if word == "REPLACE" && identified {
            at = Some(k + 1);
        } else if word == "PASSWORD" && scope == Scope::Account {
            let before = (k >= 2).then(|| (up(k - 2), up(k - 1)));
            let clause = matches!(
                before.as_ref().map(|(a, b)| (a.as_str(), b.as_str())),
                Some(("RETAIN", "CURRENT") | ("DISCARD", "OLD") | ("BY" | "TO", "RANDOM"))
            );
            let mut j = k + 1;
            if up(j) == "FOR" {
                // The account: 'user'@'host', CURRENT_USER().
                j += 2;
                while j < toks.len()
                    && !punct(j, '=')
                    && !punct(j, ';')
                    && (touches(j) || punct(j, '@') || punct(j - 1, '@'))
                {
                    j += 1;
                }
            }
            let kept = (j == k + 1 && is(j, &["EXPIRE", "HISTORY", "REUSE", "REQUIRE"]) || up(j) == "NULL") && alone(j);
            let random = up(j) == "TO" && up(j + 1) == "RANDOM" && alone(j + 1);
            if !clause && !kept && !random {
                if punct(j, '=') || punct(j, '(') || up(j) == "TO" {
                    j += 1;
                }
                at = Some(function(j));
            }
        }
        if let Some(v) = at {
            if value(v, out) {
                return; // hidden to the end
            }
            k = v.max(k + 1);
        } else {
            k += 1;
        }
    }
}

// ---------------------------------------------------------------------------------------
// Redis console
// ---------------------------------------------------------------------------------------

struct Arg {
    /// Unquoted value.
    value: String,
    /// The span of the value, without its quotes.
    inner: (usize, usize),
    /// Quoted, without its closing quote.
    open: bool,
}

fn redis_args(src: &str) -> Vec<Arg> {
    let b = src.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        if b[i].is_ascii_whitespace() {
            i += 1;
            continue;
        }
        let start = i;
        if b[i] == b'"' || b[i] == b'\'' {
            let q = quoted(b, i, b[i], b[i] == b'"');
            out.push(Arg {
                value: cut(src, q.inner.0, q.inner.1).to_owned(),
                inner: q.inner,
                open: q.open,
            });
            i = q.end;
        } else {
            while i < b.len() && !b[i].is_ascii_whitespace() {
                i += 1;
            }
            out.push(Arg {
                value: cut(src, start, i).to_owned(),
                inner: (start, i),
                open: false,
            });
        }
    }
    out
}

fn redact_redis(src: &str) -> Redacted {
    let args = redis_args(src);
    let mut edits = Vec::new();
    let mask = |a: &Arg, keep_prefix: usize, edits: &mut Vec<Edit>| {
        let (s, e) = a.inner;
        let s = (s + keep_prefix).min(e);
        if e > s {
            edits.push(Edit {
                start: s,
                end: e,
                with: MASK.into(),
                secret: a.value.get(keep_prefix..).unwrap_or("").to_owned(),
                open: a.open,
            });
        }
    };
    let up = |k: usize| {
        args.get(k)
            .map(|a| a.value.to_ascii_uppercase())
            .unwrap_or_default()
    };
    match up(0).as_str() {
        // AUTH password | AUTH username password
        "AUTH" => {
            if let Some(last) = args.last().filter(|_| args.len() >= 2) {
                mask(last, 0, &mut edits);
            }
        }
        "HELLO" | "MIGRATE" => {
            for k in 1..args.len() {
                match up(k).as_str() {
                    // HELLO … AUTH username password; MIGRATE … AUTH password
                    "AUTH" if up(0) == "HELLO" => {
                        if let Some(a) = args.get(k + 2) {
                            mask(a, 0, &mut edits);
                        }
                    }
                    "AUTH" => {
                        if let Some(a) = args.get(k + 1) {
                            mask(a, 0, &mut edits);
                        }
                    }
                    "AUTH2" => {
                        if let Some(a) = args.get(k + 2) {
                            mask(a, 0, &mut edits);
                        }
                    }
                    _ => {}
                }
            }
        }
        // ACL SETUSER name on >password <password #sha256 !sha256
        "ACL" if up(1) == "SETUSER" => {
            for a in args.iter().skip(3) {
                if a.value.starts_with(['>', '<', '#', '!']) {
                    mask(a, 1, &mut edits);
                }
            }
        }
        // CONFIG SET requirepass … masterauth … (several pairs allowed)
        "CONFIG" if up(1) == "SET" => {
            let mut k = 2;
            while k + 1 < args.len() {
                if matches!(
                    up(k).to_ascii_lowercase().as_str(),
                    "requirepass" | "masterauth" | "tls-key-file-pass" | "tls-client-key-file-pass"
                ) {
                    mask(&args[k + 1], 0, &mut edits);
                }
                k += 2;
            }
        }
        // SENTINEL SET master auth-pass …; SENTINEL CONFIG SET sentinel-pass …
        "SENTINEL" => {
            for k in 1..args.len() {
                if matches!(
                    up(k).to_ascii_lowercase().as_str(),
                    "auth-pass" | "sentinel-pass"
                ) {
                    if let Some(a) = args.get(k + 1) {
                        mask(a, 0, &mut edits);
                    }
                }
            }
        }
        _ => {}
    }
    // `HELLO 3 AUTH "default secret`: the open quote took the password in with it.
    if let Some(last) = args.last().filter(|a| a.open) {
        if matches!(
            up(0).as_str(),
            "AUTH" | "HELLO" | "MIGRATE" | "ACL" | "CONFIG" | "SENTINEL"
        ) {
            mask(last, 0, &mut edits);
        }
    }
    // Each hides a part of one argument: apart, sorted, looked up.
    let mut covered: Vec<(usize, usize)> = edits.iter().map(|e| (e.start, e.end)).collect();
    covered.sort_unstable();
    for a in &args {
        let (s, e) = a.inner;
        let before = covered.partition_point(|&(cs, _)| cs < e);
        if e > s && !(before > 0 && covered[before - 1].1 > s) {
            embedded(cut(src, s, e), s, &mut edits);
        }
    }
    apply(src, edits)
}

// ---------------------------------------------------------------------------------------
// MongoDB shell
// ---------------------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum JsTok {
    Ident,
    Str { inner: (usize, usize) },
    Punct(char),
}

/// The tokens, and whether a string is missing its closing quote (then it is the last one).
/// `loose`: quotes and comments are plain characters, as in [`sql_scan`].
/// And the comments skipped; `inside` as in [`sql_scan`].
fn js_scan(src: &str, loose: bool, inside: bool, mut comments: Option<&mut Vec<Comment>>) -> (Vec<(JsTok, usize, usize)>, bool) {
    let b = src.as_bytes();
    let mut out = Vec::new();
    let mut open = false;
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        let ch = src[i..].chars().next().unwrap_or(' ');
        if ch.is_whitespace() {
            i += ch.len_utf8();
        } else if loose && !is_word(ch) {
            out.push((JsTok::Punct(ch), i, i + ch.len_utf8()));
            i += ch.len_utf8();
        } else if !inside && c == b'/' && b.get(i + 1) == Some(&b'/') {
            let end = src[i..].find('\n').map_or(b.len(), |e| i + e);
            if let Some(cs) = comments.as_deref_mut() {
                cs.push(Comment { start: i + 2, end, line: true });
            }
            i = (end + 1).min(b.len());
        } else if !inside && c == b'/' && b.get(i + 1) == Some(&b'*') {
            let (end, after) = block_end(src, i + 2, false);
            if let Some(cs) = comments.as_deref_mut() {
                cs.push(Comment { start: i + 2, end, line: false });
            }
            i = after;
        } else if c == b'"' || c == b'\'' || c == b'`' {
            let q = quoted_run(b, i, c, true, false);
            out.push((JsTok::Str { inner: q.inner }, i, q.end));
            open = q.open;
            i = q.end;
        } else if is_word(ch) {
            let s = i;
            i = word_end(src, i);
            out.push((JsTok::Ident, s, i));
        } else {
            out.push((JsTok::Punct(ch), i, i + ch.len_utf8()));
            i += ch.len_utf8();
        }
    }
    (out, open)
}

fn redact_mongo(src: &str) -> Redacted {
    let mut edits = Vec::new();
    let mut comments = Vec::new();
    let (toks, open) = js_scan(src, false, false, Some(&mut comments));
    mongo_edits(src, &toks, open, false, &mut edits);
    if let Some((copy, groups)) = comment_copy(src, &comments) {
        let (toks, open) = js_scan(&copy, false, true, None);
        let mut inner = Vec::new();
        mongo_edits(&copy, &toks, open, true, &mut inner);
        clip(src, inner, &groups, &mut edits);
    }
    apply(src, edits)
}

/// The secrets of one text; `inside` as in [`sql_edits`].
fn mongo_edits(src: &str, toks: &[(JsTok, usize, usize)], open: bool, inside: bool, out: &mut Vec<Edit>) {
    let mut edits = Vec::new();
    let mut masked = vec![false; toks.len()];
    let name = |k: usize| -> Option<&str> {
        match toks.get(k)?.0 {
            JsTok::Ident => Some(cut(src, toks[k].1, toks[k].2)),
            JsTok::Str { inner: (s, e) } => Some(cut(src, s, e)),
            _ => None,
        }
    };
    let mask_str = |k: usize, edits: &mut Vec<Edit>, masked: &mut Vec<bool>| {
        if let Some((JsTok::Str { inner: (s, e) }, _, _)) = toks.get(k) {
            masked[k] = true;
            // `{$unset: {password: ""}}`: nothing to hide (a closed empty string).
            if s == e && !(open && k + 1 == toks.len()) {
                return;
            }
            edits.push(Edit {
                start: *s,
                end: *e,
                with: MASK.into(),
                secret: cut(src, *s, *e).to_owned(),
                open: open && k + 1 == toks.len(),
            });
        }
    };
    for k in 0..toks.len() {
        let Some(n) = name(k) else { continue };
        // { pwd: "…" } / { "password": "…" } (createUser, updateUser, runCommand, auth)
        if matches!(n, "pwd" | "password" | "newPassword")
            && toks.get(k + 1).map(|t| t.0) == Some(JsTok::Punct(':'))
        {
            mask_str(k + 2, &mut edits, &mut masked);
            continue;
        }
        // db.changeUserPassword("user", "…"), db.auth("user", "…"): methods (a word `auth`
        // with `(` after it but no `.` before is a name: `INSERT INTO auth (user_id, method)`).
        if toks[k].0 == JsTok::Ident
            && matches!(n, "changeUserPassword" | "auth")
            && k > 0
            && toks[k - 1].0 == JsTok::Punct('.')
            && toks.get(k + 1).map(|t| t.0) == Some(JsTok::Punct('('))
        {
            let mut depth = 0;
            let mut j = k + 2;
            // The first argument is a user's name: a few tokens. (Unbounded, `auth(auth(…`
            // would take the square of its length.)
            while j < toks.len().min(k + 2 + 256) {
                match toks[j].0 {
                    JsTok::Punct('(' | '[' | '{') => depth += 1,
                    JsTok::Punct(')' | ']' | '}') if depth == 0 => break,
                    JsTok::Punct(')' | ']' | '}') => depth -= 1,
                    JsTok::Punct(',') if depth == 0 => {
                        mask_str(j + 1, &mut edits, &mut masked);
                        break;
                    }
                    _ => {}
                }
                j += 1;
            }
        }
    }
    for (k, t) in toks.iter().enumerate() {
        if let (JsTok::Str { inner: (s, e) }, false) = (t.0, masked[k]) {
            if e > s {
                embedded(cut(src, s, e), s, &mut edits);
            }
        }
    }
    account_values(src, toks, &mut edits);
    if open {
        unclosed(src, &mut edits, inside);
    }
    let touching = toks
        .windows(2)
        .any(|w| matches!(w[0].0, JsTok::Str { .. }) && w[0].2 == w[1].1 && !matches!(w[1].0, JsTok::Punct(_)));
    if open || touching {
        account_values(src, &js_scan(src, true, inside, None).0, &mut edits);
    }
    out.extend(edits);
}

/// createUser, updateUser, changeUserPassword and auth: where the password belongs but no
/// proper string stands there, the rest of the text is hidden. `passwordPrompt()` stays.
fn account_values(src: &str, toks: &[(JsTok, usize, usize)], out: &mut Vec<Edit>) {
    let punct = |k: usize, of: &[char]| matches!(toks.get(k), Some((JsTok::Punct(c), _, _)) if of.contains(c));
    let name = |k: usize| match toks.get(k) {
        Some((JsTok::Ident, s, e)) => cut(src, *s, *e),
        Some((JsTok::Str { inner: (s, e) }, _, _)) => cut(src, *s, *e),
        _ => "",
    };
    let ends = |k: usize| k >= toks.len() || punct(k, &[',', ')', '}', ']', ';']);
    // Where to hide from, when the value at `k` isn't a proper one.
    let wrong = |k: usize| -> Option<usize> {
        let &(tok, s, _) = toks.get(k)?;
        match tok {
            JsTok::Str { .. } if ends(k + 1) => None,
            JsTok::Ident if name(k) == "passwordPrompt" && punct(k + 1, &['(']) => None,
            _ if cut(src, s, src.len()).starts_with(is_quote) => Some(s + 1),
            _ => Some(s),
        }
    };
    // How far a createUser / updateUser was read: one inside it was read with it (its `pwd`
    // keys are looked for at any depth). Reading each again would take the square of
    // `createUser(createUser(…`.
    let mut read_to = 0;
    for k in 0..toks.len() {
        let call = toks[k].0 == JsTok::Ident && punct(k + 1, &['(', '（']);
        let command = punct(k + 1, &[':', '：']) || punct(k + 2, &[':', '：']);
        let (creates, second) = match name(k) {
            "createUser" | "updateUser" => (call || command, false),
            "auth" | "changeUserPassword" => (call && k > 0 && punct(k - 1, &['.']), true),
            _ => continue,
        };
        if !creates || (!second && k < read_to) {
            continue;
        }
        // The second argument; without its comma, what stands right after the first one.
        let mut depth = 0;
        let mut j = k + 2;
        let mut value = false;
        // auth / changeUserPassword: the user's name and the password, a few tokens.
        let stop = if second { toks.len().min(k + 2 + 256) } else { toks.len() };
        if second && matches!(toks.get(j), Some((JsTok::Str { .. }, ..))) && !ends(j + 1) && !punct(j + 1, &['，', '.', '+']) {
            out.push(rest_of(src, toks[j + 1].1));
            return;
        }
        while j < stop {
            if value {
                if let Some(s) = wrong(j) {
                    if s < src.len() {
                        out.push(rest_of(src, s));
                    }
                    return;
                }
                value = false;
            }
            if matches!(name(j), "pwd" | "password" | "newPassword") {
                // A quote after the name is the key's own.
                let colon = j + 1 + usize::from(punct(j + 1, &['\'', '"', '`']));
                if punct(colon, &[':', '：', '=']) {
                    value = true;
                    j = colon + 1;
                    continue;
                }
            }
            match toks[j].0 {
                JsTok::Punct('(' | '[' | '{') => depth += 1,
                JsTok::Punct(')' | ']' | '}') if depth == 0 => break,
                JsTok::Punct(')' | ']' | '}') => depth -= 1,
                JsTok::Punct(',' | '，') if depth == 0 && second => {
                    value = true;
                }
                _ => {}
            }
            j += 1;
        }
        if !second {
            read_to = read_to.max(j);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn my(s: &str) -> String {
        redact(DbKind::Mysql, s).text
    }
    fn pg(s: &str) -> String {
        redact(DbKind::Postgres, s).text
    }
    fn rd(s: &str) -> String {
        redact(DbKind::Redis, s).text
    }
    fn mg(s: &str) -> String {
        redact(DbKind::Mongodb, s).text
    }

    /// 1.17.0: the text kept in a password's place is itself nothing the rules hide, under every
    /// kind, so reading old entries again leaves it as it is (and the UI knows it by equality).
    #[test]
    fn not_kept_is_left_as_it_is() {
        assert!(!crate::store::loose::looks_like_secret(NOT_KEPT));
        for kind in [DbKind::Sqlite, DbKind::Postgres, DbKind::Mysql, DbKind::Mongodb, DbKind::Redis] {
            assert_eq!(redact(kind, NOT_KEPT).text, NOT_KEPT, "{kind:?}");
            assert!(!crate::store::secret::has_secret(kind, NOT_KEPT), "{kind:?}");
        }
    }

    /// How long many comments take, each with a password and a statement between them (80 000,
    /// 3.4 MB): `cargo test --release --lib many_comments -- --ignored --nocapture`.
    #[test]
    #[ignore = "a measurement"]
    fn many_comments() {
        let text = "-- ALTER USER a PASSWORD 'pw'\nSELECT 1;\n".repeat(80_000);
        for kind in [DbKind::Postgres, DbKind::Mysql] {
            let at = std::time::Instant::now();
            let r = redact(kind, &text);
            eprintln!("{kind:?}: {} MB, {:?}", text.len() as f64 / 1e6, at.elapsed());
            assert!(!r.text.contains("'pw'"));
        }
    }

    /// A SELECT without its `;`, then a statement with a password: hidden, as by
    /// 1.15.1 (the alias of `SELECT password '…'` is only in the SELECT).
    #[test]
    fn a_select_without_its_semicolon() {
        for sql in [
            "SELECT 1\nCREATE SERVER s FOREIGN DATA WRAPPER postgres_fdw OPTIONS (host 'h', password 'pw1')",
            "SELECT 1\nALTER SERVER s OPTIONS (SET password 'pw1')",
            "SELECT 1 CREATE USER MAPPING FOR bob SERVER s OPTIONS (user 'bob', password 'pw1')",
            "WITH a AS (SELECT 1) SELECT * FROM a\nCREATE SERVER s FOREIGN DATA WRAPPER x OPTIONS (password 'pw1')",
        ] {
            let r = pg(sql);
            assert!(!r.contains("pw1") && r.contains("password '***'"), "{r}");
        }
        assert_eq!(pg("SELECT password '密码' FROM users"), "SELECT password '密码' FROM users");
        assert_eq!(pg("SELECT id, password \"密码\" FROM users"), "SELECT id, password \"密码\" FROM users");
    }

    /// 1.15.2: account statements commented out are hidden by the same rules, once; the text
    /// around them and ordinary comments stay as typed.
    #[test]
    fn passwords_in_comments() {
        assert_eq!(pg("-- ALTER USER bob PASSWORD '密码'"), "-- ALTER USER bob PASSWORD '***'");
        assert_eq!(my("SELECT 1; /* CREATE USER a IDENTIFIED BY '密码' */ SELECT 2"), "SELECT 1; /* CREATE USER a IDENTIFIED BY '***' */ SELECT 2");
        assert_eq!(my("/*!50706 CREATE USER a IDENTIFIED BY '密码' */"), "/*!50706 CREATE USER a IDENTIFIED BY '***' */");
        assert_eq!(my("/*M!100500 ALTER USER a IDENTIFIED BY 'pw1' */; SELECT 'k'"), "/*M!100500 ALTER USER a IDENTIFIED BY '***' */; SELECT 'k'");
        assert_eq!(mg("// db.createUser({user: 'a', pwd: '密码', roles: []})"), "// db.createUser({user: 'a', pwd: '***', roles: []})");
        assert_eq!(mg("db.x.find() /* db.changeUserPassword('a', 'pw1') */"), "db.x.find() /* db.changeUserPassword('a', '***') */");
        // Lines commented out one by one ("comment out" in the editor) read as one text.
        assert_eq!(my("-- CREATE USER a\n--   IDENTIFIED BY\n--   'pw1';\nSELECT 'keep'"), "-- CREATE USER a\n--   IDENTIFIED BY\n--   '***';\nSELECT 'keep'");
        assert_eq!(pg("  -- ALTER USER bob\n  -- PASSWORD 'pw1'"), "  -- ALTER USER bob\n  -- PASSWORD '***'");
        assert_eq!(mg("// db.createUser({user: 'a',\n//   pwd: 'pw1'})"), "// db.createUser({user: 'a',\n//   pwd: '***'})");
        // Not across a statement in between.
        assert_eq!(my("-- CREATE USER a IDENTIFIED BY\nSELECT 1;\n-- 'not a password'"), "-- CREATE USER a IDENTIFIED BY\nSELECT 1;\n-- 'not a password'");
        // MySQL's # and a line commented out twice.
        assert_eq!(my("# SET PASSWORD = 'pw1'\nSELECT 1"), "# SET PASSWORD = '***'\nSELECT 1");
        assert_eq!(pg("SELECT 1 # 2"), "SELECT 1 # 2");
        assert_eq!(my("-- -- ALTER USER a IDENTIFIED BY 'pw1'"), "-- -- ALTER USER a IDENTIFIED BY '***'");
        // PostgreSQL's comments nest; what follows the outer one is a statement.
        assert_eq!(pg("/* a /* b */ c */ ALTER USER bob PASSWORD 'pw1'"), "/* a /* b */ c */ ALTER USER bob PASSWORD '***'");
        assert_eq!(pg("/* a /* b */ ALTER USER bob PASSWORD 'pw1' */ SELECT 'k'"), "/* a /* b */ ALTER USER bob PASSWORD '***' */ SELECT 'k'");
        assert_eq!(my("/* a /* b */ ALTER USER bob IDENTIFIED BY 'pw1'"), "/* a /* b */ ALTER USER bob IDENTIFIED BY '***'");
        // A lone apostrophe in a comment: the statements outside are read as before, ordinary
        // comments stay.
        for s in [
            "-- don't\nSELECT 'a', \"b\" FROM t",
            "SELECT 1 -- it's identified this way\n, 'x'",
            "/* reset the password for bob, don't forget */ SELECT 'x'",
            "-- the user's password: see the wiki\nSELECT password FROM t",
        ] {
            for kind in [DbKind::Mysql, DbKind::Postgres, DbKind::Sqlite] {
                assert_eq!(redact(kind, s).text, s, "{kind:?}");
            }
        }
        assert_eq!(mg("// don't\ndb.x.find({a: 'b'})"), "// don't\ndb.x.find({a: 'b'})");
        assert_eq!(my("-- don't\nALTER USER a IDENTIFIED BY 'pw1'; SELECT 'k'"), "-- don't\nALTER USER a IDENTIFIED BY '***'; SELECT 'k'");
        assert_eq!(my("ALTER USER a IDENTIFIED BY 'pw1'; -- it's done\nSELECT 'k'"), "ALTER USER a IDENTIFIED BY '***'; -- it's done\nSELECT 'k'");
        // An open quote inside a comment hides to the comment's end, not beyond.
        assert_eq!(my("-- ALTER USER a IDENTIFIED BY 'pw1\nSELECT 'k'"), "-- ALTER USER a IDENTIFIED BY '***\nSELECT 'k'");
        assert_eq!(pg("/* ALTER USER a PASSWORD pw1 */ SELECT 'k'"), "/* ALTER USER a PASSWORD ****/ SELECT 'k'");
        // The secret is known, for an error that quotes the statement.
        let r = redact(DbKind::Mysql, "-- CREATE USER a IDENTIFIED BY\n-- 'pw-in-comment'\nSELEC 1");
        assert!(r.secrets.contains(&"pw-in-comment".to_owned()), "{:?}", r.secrets);
    }

    const KINDS: [DbKind; 5] = [
        DbKind::Mysql,
        DbKind::Postgres,
        DbKind::Sqlite,
        DbKind::Redis,
        DbKind::Mongodb,
    ];

    /// A missing closing quote: the statement comes back as typed, whatever it ends with.
    #[test]
    fn an_unclosed_quote_is_kept_as_typed() {
        for kind in KINDS {
            for q in ["'", "\"", "`", "["] {
                for end in ["客户", "a🙂", "é", "abc", "a\\", "\\", "", "中''", "中\"\""] {
                    for start in [
                        "SELECT * FROM t WHERE name = ",
                        "SET k ",
                        "db.a.find({n: ",
                        "can",
                        "",
                        "E",
                    ] {
                        let s = format!("{start}{q}{end}");
                        let r = redact(kind, &s);
                        assert_eq!(r.text, s, "{kind:?}");
                        assert!(r.secrets.is_empty(), "{kind:?} {s}");
                    }
                }
            }
        }
        // Dollar quotes and comments.
        for s in ["SELECT $$客户", "SELECT $客$户", "SELECT $客", "SELECT /* 客户", "-- 客户"] {
            for kind in KINDS {
                assert_eq!(redact(kind, s).text, s);
            }
        }
    }

    /// All of a password without its closing quote is hidden, in the message too.
    #[test]
    fn an_unclosed_password_is_hidden_whole() {
        for pw in ["secret", "密码客户", "abc🙂", "café", "abc\\", "s3c;ret"] {
            for (kind, start) in [
                (DbKind::Mysql, "CREATE USER u IDENTIFIED BY '"),
                (DbKind::Mysql, "ALTER USER u IDENTIFIED WITH x BY \""),
                (DbKind::Mysql, "SET PASSWORD FOR 'a'@'b' = '"),
                (DbKind::Postgres, "CREATE ROLE a PASSWORD '"),
                (DbKind::Postgres, "CREATE ROLE a PASSWORD E'"),
                (DbKind::Postgres, "CREATE ROLE a PASSWORD $$"),
                (DbKind::Postgres, "CREATE ROLE a PASSWORD \""),
                (DbKind::Sqlite, "PRAGMA password = '"),
                (DbKind::Redis, "AUTH \""),
                (DbKind::Redis, "AUTH me '"),
                (DbKind::Redis, "HELLO 3 AUTH me \""),
                (DbKind::Redis, "CONFIG SET requirepass '"),
                (DbKind::Mongodb, "db.auth(me, '"),
                (DbKind::Mongodb, "db.createUser({user: 'me', pwd: \""),
                (DbKind::Mongodb, "db.createUser({user: 'me', \"password\": `"),
            ] {
                let s = format!("{start}{pw}");
                let r = redact(kind, &s);
                // `SET PASSWORD FOR` hides from the account on.
                let shown = match start.strip_suffix("a'@'b' = '") {
                    Some(s) => format!("{s}{MASK}"),
                    None => format!("{start}{MASK}"),
                };
                assert_eq!(r.text, shown, "{kind:?}");
                assert!(r.secrets.iter().any(|x| x.contains(pw)), "{kind:?} {s}");
            }
        }
    }

    /// The missing quote is an earlier one: the password is then outside every string.
    #[test]
    fn a_password_after_an_unclosed_quote_is_hidden() {
        for (kind, s) in [
            (DbKind::Mysql, "CREATE USER 'app@'%' IDENTIFIED BY '密码secret'"),
            (DbKind::Mysql, "SET PASSWORD FOR 'app@'%' = '密码secret'"),
            (DbKind::Postgres, "SELECT 'a; ALTER ROLE b PASSWORD '密码secret'"),
            (DbKind::Redis, "HELLO 3 AUTH \"default 密码secret"),
            (DbKind::Redis, "CONFIG SET 'requirepass 密码secret"),
            (DbKind::Mongodb, "db.auth('me, '密码secret')"),
            (DbKind::Mongodb, "db.createUser({user: 'me, pwd: '密码secret'})"),
        ] {
            let r = redact(kind, s);
            assert!(!r.text.contains("secret"), "{}", r.text);
            assert!(r.text.contains(MASK), "{}", r.text);
        }
        // Nothing to hide: the statement stays readable.
        let s = "SELECT \"password\" FROM t WHERE a = '客户";
        assert_eq!(pg(s), s);
    }

    /// Wrong or missing quotes around a password: hidden to the end, in the message too.
    #[test]
    fn a_password_without_proper_quotes_is_hidden() {
        for (kind, start) in [
            (DbKind::Postgres, "CREATE ROLE a LOGIN PASSWORD "),
            (DbKind::Postgres, "ALTER USER a WITH ENCRYPTED PASSWORD "),
            (DbKind::Postgres, "CREATE USER a PASSWORD = "),
            (DbKind::Postgres, "SELECT 1; ALTER ROLE password PASSWORD "),
            (DbKind::Sqlite, "CREATE USER a PASSWORD "),
            (DbKind::Mysql, "CREATE USER 'a'@'%' IDENTIFIED BY "),
            (DbKind::Mysql, "CREATE USER IF NOT EXISTS a IDENTIFIED WITH 'p' BY "),
            (DbKind::Mysql, "CREATE OR REPLACE USER a IDENTIFIED VIA x USING "),
            (DbKind::Mysql, "ALTER USER a IDENTIFIED WITH mysql_native_password AS "),
            (DbKind::Mysql, "GRANT ALL ON d.* TO a IDENTIFIED BY "),
            (DbKind::Mysql, "SET PASSWORD = "),
            (DbKind::Mysql, "SET PASSWORD FOR 'a'@'h' = "),
            (DbKind::Mysql, "SET PASSWORD FOR a@10.0.0.1 TO "),
            (DbKind::Mysql, "SET PASSWORD FOR a = PASSWORD("),
            (DbKind::Mysql, "SET PASSWORD "),
        ] {
            for pw in [
                "‘secret’", "“secret”", "secret", "secret'", "secret\"", "`secret`", "密secret码",
                "se-secret", "1secret", "#secret", "--secret", "/*secret", "null'secret", "＇secret＇",
                "'se'secret'", "x'secret'",
            ] {
                for tail in ["", ";", " VALID UNTIL 'infinity'", ")"] {
                    let s = format!("{start}{pw}{tail}");
                    let r = redact(kind, &s);
                    assert!(!r.text.contains("secret"), "{s} -> {}", r.text);
                    assert!(r.text.ends_with(MASK), "{s} -> {}", r.text);
                    // With an odd number of quotes it starts at an earlier one.
                    let even = pw.matches(['\'', '"', '`']).count() % 2 == 0;
                    assert!(!even || r.text.starts_with(start), "{s} -> {}", r.text);
                }
            }
        }
        assert_eq!(pg("ALTER USER a PASSWORD \"secret\" LOGIN"), "ALTER USER a PASSWORD \"***");
        // No space before the quote, full-width signs, a wide space.
        for s in ["ALTER USER a PASSWORD‘secret’", "SET PASSWORD＝secret", "ALTER USER a IDENTIFIED BY“secret”", "ALTER USER a PASSWORD　secret"] {
            assert!(!my(s).contains("secret") && !pg(s).contains("secret"), "{s}");
        }
        // Quotes that pair up around the wrong text.
        for s in [
            "CREATE USER 'a IDENTIFIED BY 'secret",
            "CREATE USER 'a IDENTIFIED BY secret",
            "CREATE USER 'a'@'% IDENTIFIED BY ' secret",
            "CREATE USER 'a@'%' IDENTIFIED BY 's'secret'",
            "ALTER USER a IDENTIFIED BY 'x' REPLACE secret",
        ] {
            assert!(!my(s).contains("secret"), "{s} -> {}", my(s));
        }
    }

    #[test]
    fn statements_without_a_password_stay_as_typed() {
        for s in [
            "ALTER USER a PASSWORD NULL",
            "ALTER USER a PASSWORD null;",
            "ALTER USER a PASSWORD EXPIRE",
            "ALTER USER a PASSWORD EXPIRE INTERVAL 90 DAY ACCOUNT LOCK",
            "ALTER USER a PASSWORD HISTORY 5 PASSWORD REUSE INTERVAL 365 DAY PASSWORD REQUIRE CURRENT OPTIONAL",
            "CREATE USER a IDENTIFIED BY RANDOM PASSWORD REQUIRE SSL",
            "CREATE USER a IDENTIFIED WITH x BY RANDOM PASSWORD, b IDENTIFIED WITH y",
            "SET PASSWORD TO RANDOM",
            "SET PASSWORD FOR 'a'@'%' TO RANDOM;",
            "SET PASSWORD FOR a@h TO RANDOM RETAIN CURRENT PASSWORD",
            "CREATE USER a IDENTIFIED WITH auth_socket",
            "CREATE USER a IDENTIFIED WITH 'auth_socket' REQUIRE SSL",
            "ALTER USER a DISCARD OLD PASSWORD",
            "CREATE ROLE password LOGIN",
            "ALTER ROLE password RENAME TO b",
            "ALTER USER a FAILED_LOGIN_ATTEMPTS 3 PASSWORD_LOCK_TIME 2",
            "GRANT SELECT (id, password), UPDATE (password) ON users TO bob",
            "GRANT SELECT ON password TO bob",
            "SHOW CREATE USER a",
            "SELECT password \"密码\" FROM users",
            "SELECT password ‘密码’ FROM users",
            "SELECT password '密码' FROM users",
            "SELECT password FROM t",
            "SELECT * FROM t WHERE password = other_col",
            "SELECT * FROM t WHERE password = \"other_col\" AND a = `b`",
            "CREATE TABLE u (password text)",
            "ALTER TABLE u ADD password varchar(20) NOT NULL",
            "UPDATE users SET password = other_col WHERE id = 1",
            "UPDATE users SET password = NULL",
            "SELECT 'a'b, password FROM t",
            "SELECT * FROM t -- don't",
        ] {
            for kind in [DbKind::Mysql, DbKind::Postgres, DbKind::Sqlite] {
                // A double-quoted text is a string in MySQL, and hidden as one.
                if kind == DbKind::Mysql && s.contains("\"other_col\"") {
                    continue;
                }
                assert_eq!(redact(kind, s).text, s, "{kind:?}");
            }
        }
        // What follows a proper string stays, too.
        assert_eq!(
            my("CREATE USER a IDENTIFIED BY 'password' REQUIRE SSL PASSWORD EXPIRE; SELECT password FROM t"),
            "CREATE USER a IDENTIFIED BY '***' REQUIRE SSL PASSWORD EXPIRE; SELECT password FROM t"
        );
        assert_eq!(
            my("ALTER USER a IDENTIFIED BY '' , b IDENTIFIED BY 'x'"),
            "ALTER USER a IDENTIFIED BY '' , b IDENTIFIED BY '***'"
        );
    }

    #[test]
    fn mongo_passwords_without_proper_quotes() {
        for start in [
            "db.createUser({user: 'a', pwd: ",
            "db.createUser({user: 'a', \"pwd\" : ",
            "db.createUser({user: 'a', pwd：",
            "db.updateUser('a', {roles: [{role: 'r', db: 'd'}], pwd: ",
            "db.runCommand({createUser: 'a', pwd: ",
            "db.getSiblingDB('admin').auth('a', ",
            "db.auth({user: 'a', pwd: ",
            "db.changeUserPassword('a', ",
            "db.changeUserPassword(getName('x', 1), ",
        ] {
            for pw in ["‘secret’", "“secret”", "secret", "secret'", "12secret", "'se'secret'", "null || 'secret'"] {
                for tail in ["", ")", ", roles: []})"] {
                    let s = format!("{start}{pw}{tail}");
                    let r = redact(DbKind::Mongodb, &s);
                    assert!(!r.text.contains("secret"), "{s} -> {}", r.text);
                    let even = pw.matches('\'').count() % 2 == 0;
                    assert!(!even || r.text.starts_with(start), "{s} -> {}", r.text);
                }
            }
        }
        for s in ["db.createUser({user: 'a, pwd: secret})", "db.auth('a' 'secret')", "db.auth('a''secret')"] {
            assert!(!mg(s).contains("secret"), "{s} -> {}", mg(s));
        }
        for s in [
            "db.createUser({user: 'a', pwd: passwordPrompt(), roles: ['r']})",
            "db.changeUserPassword('a', passwordPrompt())",
            "db.auth('a', passwordPrompt())",
            "db.updateUser('a', {roles: []})",
            "db.t.find({password: null})",
            "db.t.find({pwd: other, password: {$exists: true}})",
            "db.auth.find({a: 1, b: 2})",
            "db.createUser({user: 'pwd', roles: []})",
        ] {
            assert_eq!(mg(s), s);
        }
    }

    /// Pieces put together at random: nothing crashes, and a second pass finds nothing more to
    /// cut wrongly.
    #[test]
    fn any_text_is_redacted_without_a_crash() {
        let pieces = [
            "'", "\"", "`", "“", "’", "\\", "$$", "$t$", "[", "]", "(", ")", "{", "}", ",", ";", ":", "：", "=", "@", "#",
            "--", "/*", "*/", "//", "\n", " ", "　", "客户", "🙂", "é", "e\u{301}", "E'", "x", "1", "***", "CREATE USER ",
            "ALTER ROLE ", "SET PASSWORD ", "GRANT ", "IDENTIFIED ", "WITH ", "BY ", "FOR ", "TO ", "RANDOM ", "PASSWORD ",
            "PASSWORD(", "NULL", "REPLACE ", "SELECT ", "AUTH ", "HELLO 3 ", "auth(", "createUser(", "pwd:", "passwordPrompt(",
            "://", "password=",
        ];
        let mut seed = 7u64;
        let mut next = || {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (seed >> 33) as usize
        };
        for _ in 0..40_000 {
            let s: String = (0..1 + next() % 14).map(|_| pieces[next() % pieces.len()]).collect();
            for kind in KINDS {
                let r = redact(kind, &s);
                redact(kind, &r.text);
                crate::store::secret::has_secret(kind, &s);
            }
        }
    }

    /// A long script with a bad statement near its start, and many good ones.
    #[test]
    fn a_long_script_takes_no_time() {
        let s = format!(
            "{}ALTER USER a PASSWORD secret;\n{}'",
            "ALTER USER a PASSWORD 'x';\n".repeat(20_000),
            "SELECT password = '客户' FROM t WHERE identified = 'b';\n".repeat(40_000)
        );
        let at = std::time::Instant::now();
        for kind in KINDS {
            redact(kind, &s);
        }
        assert!(at.elapsed().as_secs() < 20, "{:?}", at.elapsed());
        eprintln!("{:?}", at.elapsed());
    }

    #[test]
    fn mysql_users() {
        assert_eq!(
            my("CREATE USER 'app'@'%' IDENTIFIED BY 'S3cret!';"),
            "CREATE USER 'app'@'%' IDENTIFIED BY '***';"
        );
        assert_eq!(
            my("create user bob identified with caching_sha2_password by \"pa'ss\""),
            "create user bob identified with caching_sha2_password by \"***\""
        );
        assert_eq!(
            my("ALTER USER 'a'@'localhost' IDENTIFIED BY 'new' REPLACE 'old' RETAIN CURRENT PASSWORD"),
            "ALTER USER 'a'@'localhost' IDENTIFIED BY '***' REPLACE '***' RETAIN CURRENT PASSWORD"
        );
        assert_eq!(
            my("ALTER USER x IDENTIFIED WITH mysql_native_password AS '*6C8989366EAF75BB670AD8EA7A7FC1176A95CEF4'"),
            "ALTER USER x IDENTIFIED WITH mysql_native_password AS '***'"
        );
        assert_eq!(
            my("GRANT SELECT ON db.* TO 'app'@'%'"),
            "GRANT SELECT ON db.* TO 'app'@'%'"
        );
        // Backslash escapes in MySQL strings: the quote inside is part of the password.
        assert_eq!(
            my(r"CREATE USER u IDENTIFIED BY 'it\'s; secret' -- note"),
            r"CREATE USER u IDENTIFIED BY '***' -- note"
        );
        assert_eq!(
            my("CREATE USER u IDENTIFIED BY RANDOM PASSWORD"),
            "CREATE USER u IDENTIFIED BY RANDOM PASSWORD"
        );
    }

    #[test]
    fn mysql_set_password_and_replication() {
        assert_eq!(my("SET PASSWORD = 'abc123'"), "SET PASSWORD = '***'");
        assert_eq!(
            my("SET PASSWORD FOR 'jeff'@'localhost' = 'xyzzy'"),
            "SET PASSWORD FOR 'jeff'@'localhost' = '***'"
        );
        assert_eq!(
            my("SET PASSWORD FOR 'jeff'@'localhost' = PASSWORD('xyzzy')"),
            "SET PASSWORD FOR 'jeff'@'localhost' = PASSWORD('***')"
        );
        assert_eq!(
            my("SET PASSWORD FOR u TO RANDOM"),
            "SET PASSWORD FOR u TO RANDOM"
        );
        assert_eq!(
            my("CHANGE REPLICATION SOURCE TO SOURCE_USER='repl', SOURCE_PASSWORD='replpw'"),
            "CHANGE REPLICATION SOURCE TO SOURCE_USER='repl', SOURCE_PASSWORD='***'"
        );
        // Strings that only look like the keywords stay untouched; a password commented out
        // is hidden as one (1.15.2).
        assert_eq!(
            my("SELECT 'IDENTIFIED BY x' AS a /* PASSWORD 'no' */, `password` FROM t"),
            "SELECT 'IDENTIFIED BY x' AS a /* PASSWORD '***' */, `password` FROM t"
        );
    }

    #[test]
    fn postgres_roles() {
        assert_eq!(
            pg("CREATE ROLE app LOGIN PASSWORD 'pw1' VALID UNTIL 'infinity'"),
            "CREATE ROLE app LOGIN PASSWORD '***' VALID UNTIL 'infinity'"
        );
        assert_eq!(
            pg("ALTER USER app WITH ENCRYPTED PASSWORD 'pw2';"),
            "ALTER USER app WITH ENCRYPTED PASSWORD '***';"
        );
        assert_eq!(
            pg("ALTER USER app PASSWORD NULL"),
            "ALTER USER app PASSWORD NULL"
        );
        assert_eq!(
            pg("CREATE USER u PASSWORD $$p'w$$"),
            "CREATE USER u PASSWORD $$***$$"
        );
        assert_eq!(
            pg("ALTER ROLE u PASSWORD E'a\\'b'"),
            "ALTER ROLE u PASSWORD E'***'"
        );
        // Standard strings: a backslash does not escape the quote.
        assert_eq!(
            pg(r"CREATE USER u PASSWORD 'C:\' ; SELECT 'x'"),
            r"CREATE USER u PASSWORD '***' ; SELECT 'x'"
        );
        assert_eq!(
            pg("CREATE USER MAPPING FOR bob SERVER foo OPTIONS (user 'bob', password 'secret')"),
            "CREATE USER MAPPING FOR bob SERVER foo OPTIONS (user 'bob', password '***')"
        );
    }

    #[test]
    fn connection_strings_in_literals() {
        assert_eq!(
            pg("SELECT dblink_connect('host=db user=u password=hunter2 dbname=x')"),
            "SELECT dblink_connect('host=db user=u password=*** dbname=x')"
        );
        assert_eq!(
            pg("SELECT * FROM dblink('postgres://u:hunter2@db:5432/x', 'select 1')"),
            "SELECT * FROM dblink('postgres://u:***@db:5432/x', 'select 1')"
        );
        assert_eq!(
            pg("SELECT 'https://example.com/a:b@c'"),
            "SELECT 'https://example.com/a:b@c'"
        );
    }

    #[test]
    fn redis_commands() {
        assert_eq!(rd("AUTH hunter2"), "AUTH ***");
        assert_eq!(rd("auth default \"p w\""), "auth default \"***\"");
        assert_eq!(
            rd("HELLO 3 AUTH alice s3cr3t SETNAME cli"),
            "HELLO 3 AUTH alice *** SETNAME cli"
        );
        assert_eq!(
            rd("ACL SETUSER alice on >p1 >p2 ~cache:* +get #e3b0c44298fc1c149afbf4c8996fb924 nopass"),
            "ACL SETUSER alice on >*** >*** ~cache:* +get #*** nopass"
        );
        assert_eq!(rd("ACL SETUSER bob <oldpw"), "ACL SETUSER bob <***");
        assert_eq!(
            rd("CONFIG SET requirepass abc maxmemory 1gb"),
            "CONFIG SET requirepass *** maxmemory 1gb"
        );
        assert_eq!(
            rd("MIGRATE h 6379 \"\" 0 5000 AUTH2 u pw KEYS a b"),
            "MIGRATE h 6379 \"\" 0 5000 AUTH2 u *** KEYS a b"
        );
        assert_eq!(rd("SET auth hunter2"), "SET auth hunter2");
        assert_eq!(rd("GET user:1"), "GET user:1");
        assert_eq!(
            rd("SET url redis://u:pw@h:6379"),
            "SET url redis://u:***@h:6379"
        );
    }

    #[test]
    fn mongo_users() {
        assert_eq!(
            mg(r#"db.createUser({ user: "app", pwd: "s3cret", roles: ["readWrite"] })"#),
            r#"db.createUser({ user: "app", pwd: "***", roles: ["readWrite"] })"#
        );
        assert_eq!(
            mg("db.updateUser('app', { 'pwd': 'n3w', customData: {} })"),
            "db.updateUser('app', { 'pwd': '***', customData: {} })"
        );
        assert_eq!(
            mg(r#"db.runCommand({ createUser: "x", pwd: "y", roles: [] })"#),
            r#"db.runCommand({ createUser: "x", pwd: "***", roles: [] })"#
        );
        assert_eq!(
            mg("db.changeUserPassword('app', \"pw\")"),
            "db.changeUserPassword('app', \"***\")"
        );
        assert_eq!(mg("db.auth('app', 'pw2')"), "db.auth('app', '***')");
        assert_eq!(
            mg("db.createUser({user: 'a', pwd: passwordPrompt(), roles: []})"),
            "db.createUser({user: 'a', pwd: passwordPrompt(), roles: []})"
        );
        assert_eq!(
            mg("db.users.find({ name: 'pwd' })"),
            "db.users.find({ name: 'pwd' })"
        );
    }

    #[test]
    fn secrets_are_reported() {
        let r = redact(DbKind::Mysql, "CREATE USER u IDENTIFIED BY 'topsecret'");
        assert_eq!(r.secrets, vec!["topsecret".to_owned()]);
    }

    #[test]
    fn sqlite_and_unicode() {
        assert_eq!(
            redact(
                DbKind::Sqlite,
                "SELECT '密码' AS \"password\", [password] FROM t"
            )
            .text,
            "SELECT '密码' AS \"password\", [password] FROM t"
        );
        assert_eq!(
            my("CREATE USER 中 IDENTIFIED BY '密码一二三'"),
            "CREATE USER 中 IDENTIFIED BY '***'"
        );
    }
}
