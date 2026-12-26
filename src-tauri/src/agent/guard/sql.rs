//! Read-only checks for SQL an agent sends (PostgreSQL, MySQL, SQLite).
//!
//! This is the second line of defence: every statement also runs where the database itself
//! refuses to write (a `READ ONLY` transaction, a read-only SQLite handle with an authorizer,
//! the agent's own read-only account when there is one). The check exists for what a
//! read-only transaction still allows (ending other sessions, reading server files, locks,
//! `set_config`, sleeping) and to give the agent a clear reason before anything runs.
//!
//! The statement is tokenized by a small lexer that knows each dialect's strings, quoted
//! names and comments, so a keyword inside a string or a comment is not a keyword and one
//! hidden behind a comment or odd casing still is. Where a server setting changes how text is
//! read (backslash escapes in MySQL strings, `standard_conforming_strings` in PostgreSQL) both
//! readings are checked and either one failing rejects the statement. Anything the lexer
//! cannot read with certainty (MySQL `/*! … */`, PostgreSQL `U&` names, invisible or
//! non-ASCII blank characters outside strings, unterminated strings or comments) is rejected.

use std::collections::HashSet;
use std::fmt;

/// The SQL dialects the guard reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dialect {
    Postgres,
    Mysql,
    Sqlite,
}

impl Dialect {
    pub fn of(kind: crate::drivers::DbKind) -> Option<Self> {
        use crate::drivers::DbKind;
        match kind {
            DbKind::Postgres => Some(Dialect::Postgres),
            DbKind::Mysql => Some(Dialect::Mysql),
            DbKind::Sqlite => Some(Dialect::Sqlite),
            _ => None,
        }
    }
}

/// Why a statement was refused: one sentence for the agent, and what to do instead.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rejection {
    pub message: String,
    pub hint: Option<String>,
}

impl Rejection {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            hint: None,
        }
    }

    pub fn hint(mut self, hint: impl Into<String>) -> Self {
        self.hint = Some(hint.into());
        self
    }
}

impl fmt::Display for Rejection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)?;
        if let Some(h) = &self.hint {
            write!(f, "{}", tra!(AGENT_MCP_H, h))?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Tok {
    /// A bare word (keyword or unquoted name), as written.
    Word(String),
    /// A quoted name's content (`"x"`, `` `x` ``, `[x]`).
    Quoted(String),
    /// A string literal (content not kept).
    Str,
    Number,
    /// `$1`, `?`, `:name`.
    Param,
    /// Operators and punctuation, as written (`(`, `)`, `.`, `,`, `*`, `::`, `:=`…).
    Punct(String),
    Semi,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Token {
    pub tok: Tok,
    pub start: usize,
    pub end: usize,
}

impl Token {
    /// The word upper-cased (ASCII), or `None` for anything else.
    pub fn keyword(&self) -> Option<String> {
        match &self.tok {
            Tok::Word(w) => Some(w.to_ascii_uppercase()),
            _ => None,
        }
    }

    pub fn is_word(&self, upper: &str) -> bool {
        matches!(&self.tok, Tok::Word(w) if w.eq_ignore_ascii_case(upper))
    }

    pub fn is_punct(&self, p: &str) -> bool {
        matches!(&self.tok, Tok::Punct(x) if x == p)
    }

    /// A name: a bare word or a quoted name, lower-cased.
    pub fn name(&self) -> Option<String> {
        match &self.tok {
            Tok::Word(w) | Tok::Quoted(w) => Some(w.to_lowercase()),
            _ => None,
        }
    }
}

/// Characters that could make the statement read differently from how it looks: zero-width
/// characters, direction overrides, non-ASCII blanks, controls.
pub fn suspicious_char(c: char) -> bool {
    matches!(c,
        '\u{0}'..='\u{8}' | '\u{b}' | '\u{c}' | '\u{e}'..='\u{1f}' | '\u{7f}'..='\u{9f}'
        | '\u{a0}' | '\u{ad}' | '\u{34f}' | '\u{61c}' | '\u{115f}' | '\u{1160}' | '\u{1680}'
        | '\u{17b4}' | '\u{17b5}' | '\u{180b}'..='\u{180f}' | '\u{2000}'..='\u{200f}'
        | '\u{2028}'..='\u{202f}' | '\u{205f}'..='\u{206f}' | '\u{3000}' | '\u{3164}'
        | '\u{fe00}'..='\u{fe0f}' | '\u{feff}' | '\u{ffa0}' | '\u{fff0}'..='\u{fffb}'
        | '\u{e0000}'..='\u{e0fff}')
}

/// How strings are read: with backslash escapes or not (see the module docs).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Backslash {
    Escapes,
    Literal,
    /// MySQL with `ANSI_QUOTES` only: `'…'` takes backslash escapes, `"…"` (a name) does not.
    SingleEscapes,
    /// `"…"` takes backslash escapes and `'…'` does not (the other mixed reading).
    DoubleEscapes,
}

impl Backslash {
    fn single(self) -> bool {
        matches!(self, Backslash::Escapes | Backslash::SingleEscapes)
    }
    fn double(self) -> bool {
        matches!(self, Backslash::Escapes | Backslash::DoubleEscapes)
    }
}

/// What [`lex_with`] lets through that [`lex`] rejects.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Leniency {
    /// MySQL optimizer hints `/*+ … */`, read as comments.
    pub hints: bool,
    /// A quote, quoted name or comment left open runs to the end of the text instead of
    /// rejecting: a reading other than the server's can see `'it\'s'` as an open quote, and
    /// what comes before it still counts.
    pub open_quotes: bool,
    /// MySQL executable comments `/*!…*/` (MariaDB `/*M!…*/`): what is inside is read as
    /// code, whatever the version number (the server may skip it; reading more is safe).
    pub versioned: bool,
}

/// Tokens of `src`. Comments and blanks are dropped.
pub fn lex(src: &str, dialect: Dialect, backslash: Backslash) -> Result<Vec<Token>, Rejection> {
    lex_with(src, dialect, backslash, Leniency::default())
}

/// [`lex`], letting through what `lenient` says.
pub fn lex_with(
    src: &str,
    dialect: Dialect,
    backslash: Backslash,
    lenient: Leniency,
) -> Result<Vec<Token>, Rejection> {
    let b = src.as_bytes();
    let mut out: Vec<Token> = Vec::new();
    let mut i = 0;
    let n = b.len();
    let push = |out: &mut Vec<Token>, tok: Tok, start: usize, end: usize| {
        out.push(Token { tok, start, end })
    };
    // Inside `/*!…*/` read as code (`lenient.versioned`).
    let mut versioned = false;
    while i < n {
        let c = b[i];
        if versioned && c == b'*' && b.get(i + 1) == Some(&b'/') {
            versioned = false;
            i += 2;
            continue;
        }
        // Non-ASCII: a letter of a name, unless it is one of the suspicious characters.
        if c >= 0x80 {
            let ch = src[i..].chars().next().unwrap_or('\u{fffd}');
            if suspicious_char(ch) || ch.is_whitespace() {
                return Err(Rejection::new(tra!(
                    AGENT_MCP_STATEMENT_HAS_INVISIBLE_SPECIAL_BLANK,
                    code = format!("{:04X}", ch as u32)
                ))
                .hint(tras!(AGENT_MCP_REWRITE_STATEMENT_ORDINARY_SPACES_LINE)));
            }
            let start = i;
            i = word_end(src, i);
            push(&mut out, Tok::Word(src[start..i].to_owned()), start, i);
            continue;
        }
        match c {
            b' ' | b'\t' | b'\n' | b'\r' => i += 1,
            b';' => {
                push(&mut out, Tok::Semi, i, i + 1);
                i += 1;
            }
            b'-' if b.get(i + 1) == Some(&b'-') && line_comment_dash(dialect, b.get(i + 2)) => {
                i = line_end(b, i, dialect);
            }
            b'#' if dialect == Dialect::Mysql => i = line_end(b, i, dialect),
            b'/' if b.get(i + 1) == Some(&b'*') => {
                let bang = b.get(i + 2) == Some(&b'!') || (b.get(i + 2) == Some(&b'M') && b.get(i + 3) == Some(&b'!'));
                if dialect == Dialect::Mysql && lenient.versioned && !versioned && bang {
                    versioned = true;
                    i += if b[i + 2] == b'M' { 4 } else { 3 };
                    while i < n && b[i].is_ascii_digit() {
                        i += 1;
                    }
                    continue;
                }
                // (A comment inside one: the server's reading isn't sure either.)
                if dialect == Dialect::Mysql && (bang || versioned) {
                    return Err(Rejection::new(tras!(
                        AGENT_MCP_MYSQL_EXECUTABLE_COMMENTS_ARENT_SUPPORTED
                    ))
                    .hint(tras!(AGENT_MCP_WRITE_WHAT_COMMENT_INTO_STATEMENT)));
                }
                // Optimizer hints change the server's behaviour (MAX_EXECUTION_TIME overrides
                // the agent's timeout, SET_VAR changes settings for the statement).
                if dialect == Dialect::Mysql && b.get(i + 2) == Some(&b'+') && !lenient.hints {
                    return Err(Rejection::new(tras!(
                        AGENT_MCP_MYSQL_OPTIMIZER_HINTS_ARENT_SUPPORTED
                    ))
                    .hint(tras!(AGENT_MCP_REMOVE_HINT_DB_CLIENT_DECIDES)));
                }
                i = match block_comment_end(b, i, dialect == Dialect::Postgres) {
                    Ok(e) => e,
                    Err(_) if lenient.open_quotes => n,
                    Err(r) => return Err(r),
                };
            }
            b'\'' => {
                // PostgreSQL E'…' strings always take backslash escapes.
                let e_prefix = dialect == Dialect::Postgres
                    && out.last().is_some_and(|t| {
                        t.end == i && matches!(&t.tok, Tok::Word(w) if w.eq_ignore_ascii_case("e"))
                    });
                let esc = match dialect {
                    Dialect::Sqlite => false,
                    _ => e_prefix || backslash.single(),
                };
                let start = i;
                i = match quoted_end(b, i, b'\'', esc, tras!(AGENT_MCP_STRING)) {
                    Ok(e) => e,
                    Err(_) if lenient.open_quotes => n,
                    Err(r) => return Err(r),
                };
                if e_prefix {
                    out.pop();
                }
                push(&mut out, Tok::Str, start, i);
            }
            b'"' => {
                let start = i;
                // MySQL without ANSI_QUOTES reads "…" as a string with backslash escapes;
                // as a name it would not take them. Either way its content is not code.
                let esc = dialect == Dialect::Mysql && backslash.double();
                let u_prefix = out.last().is_some_and(|t| {
                    t.end == i && matches!(&t.tok, Tok::Word(w) if w.eq_ignore_ascii_case("u&"))
                });
                if u_prefix {
                    return Err(
                        Rejection::new(tras!(AGENT_MCP_NAMES_WRITTEN_U_ARENT_SUPPORTED))
                            .hint(tras!(AGENT_MCP_WRITE_NAME_DIRECTLY)),
                    );
                }
                i = match quoted_end(b, i, b'"', esc, tras!(AGENT_MCP_QUOTED_NAME)) {
                    Ok(e) => e,
                    Err(_) if lenient.open_quotes => {
                        push(&mut out, Tok::Str, start, n);
                        break;
                    }
                    Err(r) => return Err(r),
                };
                let inner = unquote(&src[start + 1..i - 1], '"');
                push(&mut out, Tok::Quoted(inner), start, i);
            }
            b'`' if dialect != Dialect::Postgres => {
                let start = i;
                i = match quoted_end(b, i, b'`', false, tras!(AGENT_MCP_BACKQUOTED_NAME)) {
                    Ok(e) => e,
                    Err(_) if lenient.open_quotes => {
                        push(&mut out, Tok::Str, start, n);
                        break;
                    }
                    Err(r) => return Err(r),
                };
                let inner = unquote(&src[start + 1..i - 1], '`');
                push(&mut out, Tok::Quoted(inner), start, i);
            }
            b'[' if dialect == Dialect::Sqlite => {
                let start = i;
                let Some(end) = src[i + 1..].find(']') else {
                    if lenient.open_quotes {
                        push(&mut out, Tok::Str, start, n);
                        break;
                    }
                    return Err(Rejection::new(tras!(AGENT_MCP_BRACKETED_NAME_ISNT_CLOSED)));
                };
                i = i + 1 + end + 1;
                push(
                    &mut out,
                    Tok::Quoted(src[start + 1..i - 1].to_owned()),
                    start,
                    i,
                );
            }
            b'$' if dialect == Dialect::Postgres => {
                // $1 parameter, or a dollar-quoted string $tag$…$tag$.
                if b.get(i + 1).is_some_and(u8::is_ascii_digit) {
                    let start = i;
                    i += 1;
                    while i < n && b[i].is_ascii_digit() {
                        i += 1;
                    }
                    push(&mut out, Tok::Param, start, i);
                    continue;
                }
                let start = i;
                let mut j = i + 1;
                while j < n && (b[j].is_ascii_alphanumeric() || b[j] == b'_' || b[j] >= 0x80) {
                    j += 1;
                }
                if j < n && b[j] == b'$' {
                    let tag = &src[i..=j];
                    match src[j + 1..].find(tag) {
                        Some(k) => {
                            i = j + 1 + k + tag.len();
                            push(&mut out, Tok::Str, start, i);
                        }
                        None if lenient.open_quotes => {
                            push(&mut out, Tok::Str, start, n);
                            break;
                        }
                        None => return Err(Rejection::new(tras!(AGENT_MCP_STRING_ISNT_CLOSED))),
                    }
                } else {
                    push(&mut out, Tok::Punct("$".into()), i, i + 1);
                    i += 1;
                }
            }
            // MySQL / MariaDB: right after a name and a `.` comes a name, even one that starts
            // with a digit or `$` (`t.1e5`, `db.2fa_secret`, `t.$token`).
            b'.' if dialect == Dialect::Mysql
                && out.last().is_some_and(|t| t.end == i && matches!(t.tok, Tok::Word(_) | Tok::Quoted(_)))
                && b.get(i + 1).is_some_and(|c| c.is_ascii_digit() || *c == b'$') =>
            {
                push(&mut out, Tok::Punct(".".into()), i, i + 1);
                let start = i + 1;
                i = word_end(src, start);
                push(&mut out, Tok::Word(src[start..i].to_owned()), start, i);
            }
            // MySQL / MariaDB names may start with a digit or `$` (`2fa_secret`, `1e`, `0xZZ`,
            // `$token`): a number only where the server's own lexer reads one.
            b'0'..=b'9' if dialect == Dialect::Mysql => {
                let start = i;
                match mysql_number_end(b, i) {
                    Some(end) => {
                        i = end;
                        push(&mut out, Tok::Number, start, i);
                    }
                    None => {
                        i = word_end(src, i);
                        push(&mut out, Tok::Word(src[start..i].to_owned()), start, i);
                    }
                }
            }
            b'.' if dialect == Dialect::Mysql && b.get(i + 1).is_some_and(u8::is_ascii_digit) => {
                let start = i;
                i = mysql_fraction_end(b, i);
                push(&mut out, Tok::Number, start, i);
            }
            b'$' if dialect == Dialect::Mysql => {
                let start = i;
                i = word_end(src, i);
                push(&mut out, Tok::Word(src[start..i].to_owned()), start, i);
            }
            b'0'..=b'9' => {
                let start = i;
                while i < n && (b[i].is_ascii_alphanumeric() || b[i] == b'.' || b[i] == b'_') {
                    // 1e-5
                    if (b[i] == b'e' || b[i] == b'E')
                        && matches!(b.get(i + 1), Some(b'+') | Some(b'-'))
                    {
                        i += 1;
                    }
                    i += 1;
                }
                push(&mut out, Tok::Number, start, i);
            }
            b'.' if b.get(i + 1).is_some_and(u8::is_ascii_digit) => {
                let start = i;
                i += 1;
                while i < n && (b[i].is_ascii_alphanumeric() || b[i] == b'.') {
                    i += 1;
                }
                push(&mut out, Tok::Number, start, i);
            }
            b'?' if dialect != Dialect::Postgres => {
                push(&mut out, Tok::Param, i, i + 1);
                i += 1;
            }
            b'@' if dialect == Dialect::Mysql => {
                // @var, @@global.var: a word.
                let start = i;
                i += 1;
                if b.get(i) == Some(&b'@') {
                    i += 1;
                }
                i = word_end(src, i);
                push(&mut out, Tok::Word(src[start..i].to_owned()), start, i);
            }
            c if c.is_ascii_alphabetic() || c == b'_' => {
                let start = i;
                i = word_end(src, i);
                // PostgreSQL U&'…' / U&"…": escapes that spell other characters.
                if dialect == Dialect::Postgres
                    && i - start == 1
                    && (c == b'u' || c == b'U')
                    && b.get(i) == Some(&b'&')
                    && matches!(b.get(i + 1), Some(b'\'') | Some(b'"'))
                {
                    return Err(Rejection::new(tras!(AGENT_MCP_U_U_ARENT_SUPPORTED))
                        .hint(tras!(AGENT_MCP_WRITE_STRING_NAME_DIRECTLY)));
                }
                push(&mut out, Tok::Word(src[start..i].to_owned()), start, i);
            }
            c if c.is_ascii_control() => {
                return Err(Rejection::new(tra!(
                    AGENT_MCP_STATEMENT_HAS_CONTROL_CHARACTER_0X,
                    c = format!("{:02X}", c)
                )));
            }
            _ => {
                let start = i;
                let two = src.get(i..i + 2).unwrap_or("");
                let len = if ["::", ":=", "<=", ">=", "<>", "!=", "||", "->", "=>"].contains(&two) {
                    2
                } else {
                    1
                };
                if dialect != Dialect::Postgres
                    && c == b':'
                    && len == 1
                    && b.get(i + 1).is_some_and(|x| x.is_ascii_alphabetic())
                {
                    // :name parameter
                    i = word_end(src, i + 1);
                    push(&mut out, Tok::Param, start, i);
                    continue;
                }
                i += len;
                push(&mut out, Tok::Punct(src[start..i].to_owned()), start, i);
            }
        }
    }
    if versioned && !lenient.open_quotes {
        return Err(Rejection::new(tras!(AGENT_MCP_MYSQL_EXECUTABLE_COMMENTS_ARENT_SUPPORTED)));
    }
    Ok(out)
}

/// MySQL / MariaDB: where the number starting at `start` (a digit) ends, read the way the
/// server's lexer reads it, or `None` when it is a name instead. A name may start with digits
/// unless it is all digits: `2fa_secret`, `1_000`, `1e` and `1ex` are names, `1e5` and `1e+5`
/// are numbers (`1e5x` is `1e5` and an alias), `0x1F` and `0b01` are literals but `0xZZ`,
/// `0x1Fz`, `0b012` and `0X1F` are names.
fn mysql_number_end(b: &[u8], start: usize) -> Option<usize> {
    let n = b.len();
    let ident = |i: usize| i < n && (b[i].is_ascii_alphanumeric() || b[i] == b'_' || b[i] == b'$' || b[i] >= 0x80);
    let digit = |i: usize| i < n && b[i].is_ascii_digit();
    if b[start] == b'0' && matches!(b.get(start + 1), Some(b'x') | Some(b'b')) {
        let hex = b[start + 1] == b'x';
        let mut i = start + 2;
        while i < n && if hex { b[i].is_ascii_hexdigit() } else { matches!(b[i], b'0' | b'1') } {
            i += 1;
        }
        return (i > start + 2 && !ident(i)).then_some(i);
    }
    let mut i = start;
    while digit(i) {
        i += 1;
    }
    if !ident(i) {
        return Some(if i < n && b[i] == b'.' { mysql_fraction_end(b, i) } else { i });
    }
    if b[i] == b'e' || b[i] == b'E' {
        let mut j = i + 1;
        if j < n && (b[j] == b'+' || b[j] == b'-') {
            j += 1;
        }
        if digit(j) {
            while digit(j) {
                j += 1;
            }
            return Some(j);
        }
    }
    None
}

/// MySQL / MariaDB: where the fraction starting with the `.` at `dot` ends (`.5`, `1.5e3`). An
/// exponent without digits (`1.e`) is left out; the server rejects the statement.
fn mysql_fraction_end(b: &[u8], dot: usize) -> usize {
    let n = b.len();
    let digit = |i: usize| i < n && b[i].is_ascii_digit();
    let mut i = dot + 1;
    while digit(i) {
        i += 1;
    }
    if i < n && (b[i] == b'e' || b[i] == b'E') {
        let mut j = i + 1;
        if j < n && (b[j] == b'+' || b[j] == b'-') {
            j += 1;
        }
        if digit(j) {
            i = j;
            while digit(i) {
                i += 1;
            }
        }
    }
    i
}

fn word_end(src: &str, mut i: usize) -> usize {
    let b = src.as_bytes();
    while i < b.len() {
        let c = b[i];
        if c.is_ascii_alphanumeric() || c == b'_' || c == b'$' {
            i += 1;
        } else if c >= 0x80 {
            let ch = src[i..].chars().next().unwrap_or(' ');
            if suspicious_char(ch) || ch.is_whitespace() {
                break;
            }
            i += ch.len_utf8();
        } else {
            break;
        }
    }
    i
}

/// MySQL needs a blank (or the end) after `--` for a comment; elsewhere `--` always starts one.
fn line_comment_dash(dialect: Dialect, next: Option<&u8>) -> bool {
    dialect != Dialect::Mysql
        || next.is_none_or(|c| c.is_ascii_whitespace() || c.is_ascii_control())
}

/// Where a `--` (or MySQL `#`) comment ends: at a line feed; PostgreSQL's scanner also ends
/// it at a lone carriage return (`--[^\n\r]*`), MySQL and SQLite don't.
fn line_end(b: &[u8], mut i: usize, dialect: Dialect) -> usize {
    while i < b.len() && b[i] != b'\n' && !(dialect == Dialect::Postgres && b[i] == b'\r') {
        i += 1;
    }
    i
}

fn block_comment_end(b: &[u8], start: usize, nested: bool) -> Result<usize, Rejection> {
    let mut depth = 0usize;
    let mut i = start;
    while i + 1 < b.len() {
        if b[i] == b'/' && b[i + 1] == b'*' {
            if depth == 0 || nested {
                depth += 1;
            }
            i += 2;
        } else if b[i] == b'*' && b[i + 1] == b'/' {
            depth -= 1;
            i += 2;
            if depth == 0 {
                return Ok(i);
            }
        } else {
            i += 1;
        }
    }
    Err(Rejection::new(tras!(AGENT_MCP_COMMENT_ISNT_CLOSED)))
}

fn quoted_end(b: &[u8], start: usize, q: u8, esc: bool, what: &str) -> Result<usize, Rejection> {
    let mut i = start + 1;
    while i < b.len() {
        if esc && b[i] == b'\\' {
            i += 2;
            continue;
        }
        if b[i] == q {
            if b.get(i + 1) == Some(&q) {
                i += 2;
                continue;
            }
            return Ok(i + 1);
        }
        i += 1;
    }
    Err(Rejection::new(tra!(AGENT_MCP_WHAT_ISNT_CLOSED, what)))
}

fn unquote(s: &str, q: char) -> String {
    let doubled: String = [q, q].iter().collect();
    s.replace(&doubled, &q.to_string())
}

/// The statements of a token list (split at `;`, empty ones dropped).
pub fn statements(tokens: &[Token]) -> Vec<&[Token]> {
    tokens
        .split(|t| t.tok == Tok::Semi)
        .filter(|s| !s.is_empty())
        .collect()
}

/// Keywords that write even when nested inside a read: a data-modifying CTE
/// (`WITH x AS (DELETE …) SELECT`), `SELECT … INTO`. Statement-level commands (`CALL`, `DO`,
/// `LOCK`, `SET`, `COPY`…) cannot be nested and are caught by the first keyword, so names
/// like `start`, `comment` or `set` stay usable as column names.
const WRITE_WORDS: &[&str] = &["INSERT", "UPDATE", "DELETE", "MERGE", "UPSERT", "INTO"];

/// Write keywords that are also ordinary functions (MySQL `REPLACE()`, `TRUNCATE()`): only a
/// write when not called.
const WRITE_UNLESS_CALLED: &[&str] = &["REPLACE", "TRUNCATE"];

/// PostgreSQL functions that run SQL given as a string (no check of the text can see inside
/// it), or dump whole tables / schemas into one value: `ts_stat`, `ts_rewrite`, `crosstab*`,
/// `connectby`, the `*_to_xml*` family (`query_to_xml`, `table_to_xml`, `cursor_to_xml`…),
/// `dblink*`. `name` is lower case, without schema.
pub fn pg_runs_sql_text(name: &str) -> bool {
    const RUNS_SQL: &[&str] = &[
        "ts_stat",
        "ts_rewrite",
        "crosstab",
        "crosstab2",
        "crosstab3",
        "crosstab4",
        "connectby",
    ];
    RUNS_SQL.contains(&name) || name.contains("_to_xml") || name.starts_with("dblink")
}

/// MariaDB's sequence functions. `NEXTVAL` and `SETVAL` change the sequence, and a rollback
/// doesn't undo that; `LASTVAL` only reads, but there is nothing an agent needs it for.
const MYSQL_SEQUENCE_FUNCTIONS: &[&str] = &["nextval", "setval", "lastval"];

/// MariaDB syntax that moves a sequence without calling a function: `NEXT VALUE FOR s` and,
/// under `sql_mode=ORACLE`, `s.nextval`. `PREVIOUS VALUE FOR s` only reads. A column that
/// happens to be called `nextval` (`t.nextval`) is refused too: the text alone can't tell.
pub fn mysql_sequence_syntax(tokens: &[Token]) -> Option<&'static str> {
    tokens.iter().enumerate().find_map(|(i, t)| {
        let next = |k: usize| tokens.get(i + k);
        if t.is_word("NEXT") && next(1).is_some_and(|n| n.is_word("VALUE")) && next(2).is_some_and(|n| n.is_word("FOR")) {
            return Some("NEXT VALUE FOR");
        }
        (t.is_punct(".") && next(1).and_then(Token::name).as_deref() == Some("nextval")).then_some(".nextval")
    })
}

/// Functions with side effects, or that run SQL / read files on the server.
fn bad_function(dialect: Dialect, name: &str) -> Option<&'static str> {
    let n = name;
    match dialect {
        Dialect::Postgres => {
            const EXACT: &[&str] = &[
                "pg_terminate_backend",
                "pg_cancel_backend",
                "pg_reload_conf",
                "set_config",
                "pg_read_file",
                "pg_read_binary_file",
                "pg_ls_dir",
                "pg_ls_logdir",
                "pg_ls_waldir",
                "pg_ls_tmpdir",
                "pg_ls_archive_statusdir",
                "pg_stat_file",
                "pg_rotate_logfile",
                "pg_switch_wal",
                "pg_create_restore_point",
                "pg_promote",
                "pg_notify",
                "nextval",
                "setval",
                "pg_sleep",
                "pg_sleep_for",
                "pg_sleep_until",
                "query_to_xml",
                "query_to_xmlschema",
                "query_to_xml_and_xmlschema",
                "cursor_to_xml",
                "cursor_to_xmlschema",
                "pg_log_backend_memory_contexts",
                "pg_import_system_collations",
                "txid_current",
                "pg_current_xact_id",
                "pg_backup_start",
                "pg_backup_stop",
                "pg_start_backup",
                "pg_stop_backup",
                "pg_wal_replay_pause",
                "pg_wal_replay_resume",
                "pg_drop_replication_slot",
                "pg_copy_physical_replication_slot",
                "pg_copy_logical_replication_slot",
                "pg_stat_reset",
                "pg_stat_reset_shared",
                "pg_stat_reset_single_table_counters",
                "pg_stat_reset_single_function_counters",
                "pg_stat_reset_slru",
                "pg_stat_reset_replication_slot",
                "pg_stat_reset_subscription_stats",
                "pg_stat_statements_reset",
                "pg_prewarm",
                "pg_file_write",
                "pg_file_rename",
                "pg_file_unlink",
                "pg_file_sync",
                "pg_logdir_ls",
                "pg_replication_origin_create",
                "pg_replication_origin_drop",
                "pg_replication_origin_advance",
                "pg_replication_origin_session_setup",
                "pg_reload_conf",
                "binary_upgrade_set_next_pg_type_oid",
            ];
            if EXACT.contains(&n) {
                return Some(tras!(AGENT_MCP_HAS_SIDE_EFFECTS_READS_FILES_SERVER));
            }
            if pg_runs_sql_text(n) {
                return Some(tras!(AGENT_MCP_RUNS_SQL_STRING_EXPORTS_WHOLE));
            }
            if n.starts_with("pg_ls_") || n.starts_with("pg_read_") || n.starts_with("pg_file_") {
                return Some(tras!(AGENT_MCP_READS_FILES_DIRECTORIES_SERVER));
            }
            if n.starts_with("lo_") || n == "lowrite" || n == "loread" {
                return Some(tras!(AGENT_MCP_LARGE_OBJECT_FUNCTIONS_LO_READ));
            }
            if n.starts_with("dblink") {
                return Some(tras!(AGENT_MCP_DBLINK_RUNS_STATEMENTS_ANOTHER_CONNECTION));
            }
            if n.starts_with("pg_advisory") || n.starts_with("pg_try_advisory") {
                return Some(tras!(AGENT_MCP_ADVISORY_LOCKS_HELD_UNTIL_SESSION));
            }
            if n.starts_with("pg_create_") && n.ends_with("_replication_slot")
                || n.starts_with("pg_logical_")
                || n.starts_with("pg_replication_slot_")
            {
                return Some(tras!(AGENT_MCP_REPLICATION_SLOT_FUNCTIONS_CHANGE_SERVERS));
            }
            None
        }
        Dialect::Mysql => {
            const EXACT: &[&str] = &[
                "load_file",
                "sleep",
                "benchmark",
                "get_lock",
                "release_lock",
                "release_all_locks",
                "is_free_lock",
                "is_used_lock",
                "master_pos_wait",
                "source_pos_wait",
                "wait_for_executed_gtid_set",
                "wait_until_sql_thread_after_gtids",
                // MariaDB's waits for a replication position.
                "master_gtid_wait",
                "wsrep_sync_wait_upto_gtid",
                "sys_exec",
                "sys_eval",
                "uuid_short",
                "last_insert_id",
                "set_config",
            ];
            if MYSQL_SEQUENCE_FUNCTIONS.contains(&n) {
                return Some(tras!(AGENT_MCP_USES_SEQUENCE));
            }
            EXACT
                .contains(&n)
                .then_some(tras!(AGENT_MCP_HAS_SIDE_EFFECTS_READS_FILES))
        }
        Dialect::Sqlite => {
            const EXACT: &[&str] = &[
                "load_extension",
                "readfile",
                "writefile",
                "edit",
                "fts3_tokenizer",
                "zipfile",
                "sqlar_compress",
                "sqlar_uncompress",
                "lsdir",
                "fsdir",
            ];
            EXACT
                .contains(&n)
                .then_some(tras!(AGENT_MCP_LOADS_EXTENSIONS_READS_WRITES_FILES))
        }
    }
}

/// Statements a read query may start with.
fn read_starts(dialect: Dialect) -> &'static [&'static str] {
    match dialect {
        Dialect::Postgres => &["SELECT", "WITH", "VALUES", "TABLE", "EXPLAIN", "SHOW"],
        Dialect::Mysql => &[
            "SELECT", "WITH", "VALUES", "TABLE", "EXPLAIN", "SHOW", "DESCRIBE", "DESC",
        ],
        Dialect::Sqlite => &["SELECT", "WITH", "VALUES", "EXPLAIN", "PRAGMA"],
    }
}

/// SQLite pragmas that only read. Those taking a table or index take it in parentheses.
const SQLITE_READ_PRAGMAS: &[&str] = &[
    "table_info",
    "table_xinfo",
    "table_list",
    "index_list",
    "index_info",
    "index_xinfo",
    "foreign_key_list",
    "foreign_key_check",
    "database_list",
    "collation_list",
    "function_list",
    "module_list",
    "pragma_list",
    "compile_options",
    "encoding",
    "user_version",
    "application_id",
    "schema_version",
    "data_version",
    "page_count",
    "page_size",
    "freelist_count",
    "max_page_count",
    "journal_mode",
    "foreign_keys",
    "integrity_check",
    "quick_check",
    "auto_vacuum",
    "cache_size",
    "busy_timeout",
];

/// What the check learned about an accepted statement.
#[derive(Debug, Clone)]
pub struct Checked {
    /// The statement without the `;` and blanks after it.
    pub sql: String,
    /// Its first keyword, upper-cased.
    pub first: String,
    /// The tokens (one reading).
    pub tokens: Vec<Token>,
}

/// MySQL's quote readings: backslash escapes on or off (`NO_BACKSLASH_ESCAPES`), `"…"` a
/// string or a name (`ANSI_QUOTES`), and the two mixes.
pub const MYSQL_READINGS: [Backslash; 4] =
    [Backslash::Literal, Backslash::Escapes, Backslash::SingleEscapes, Backslash::DoubleEscapes];

/// The tokens of `src` under every MySQL quote reading ([`MYSQL_READINGS`] order), a quote
/// left open running to the end; `None` when one of them can't be read.
pub fn mysql_readings(src: &str) -> Option<Vec<Vec<Token>>> {
    let lenient = Leniency { hints: false, open_quotes: true, versioned: false };
    MYSQL_READINGS.iter().map(|&bs| lex_with(src, Dialect::Mysql, bs, lenient).ok()).collect()
}

/// MySQL: the text is the same tokens, in the same places, under every quote reading — or it
/// is refused (a problem since 1.7.0). Otherwise `'a\'' OR f() -- '` is a string under
/// one reading and a call under the server's, and every check after this one (own and
/// refused functions, `:=`, system tables, sensitive columns, the dry run's tables) reads one
/// set of tokens. Only texts where a backslash ends a quote differently differ; `'it\'s'`
/// was already refused (a string left open when backslashes don't escape).
pub fn mysql_same_every_reading(src: &str) -> Result<(), Rejection> {
    let differ = || {
        Rejection::new(tras!(AGENT_MCP_QUOTES_READ_DIFFERENTLY_SQL_MODE))
            .hint(tras!(AGENT_MCP_QUOTES_WRITE_QUOTE_TWICE))
    };
    let readings = mysql_readings(src).ok_or_else(differ)?;
    let places = |t: &Vec<Token>| t.iter().map(|x| (x.start, x.end)).collect::<Vec<_>>();
    let mut it = readings.iter().map(places);
    let first = it.next().ok_or_else(differ)?;
    if it.any(|p| p != first) {
        return Err(differ());
    }
    Ok(())
}

/// Whether MySQL or MariaDB may read `c` as an ASCII letter in a name: a character that isn't
/// ASCII and whose upper or lower case has an ASCII letter in it. MySQL takes `İ` (U+0130) for
/// `i` and the Kelvin sign for `k`; MariaDB also `ı` for `i` and `ſ` for `s`. Rust lower-cases
/// `İ` to `i` and a dot above, so `emaİl` was the sensitive `email` to the server and not to
/// the checks here (a problem since 1.7.0).
pub fn read_as_ascii(c: char) -> bool {
    !c.is_ascii() && c.to_lowercase().chain(c.to_uppercase()).any(|x| x.is_ascii_alphabetic())
}

/// MySQL: a name (column, table, database, alias, variable; quoted or not) with a character
/// the server may read as an ASCII letter ([`read_as_ascii`]) is refused, under every quote
/// reading. Names in other scripts (Chinese, Japanese…) and accented letters are not.
pub fn mysql_names(src: &str) -> Result<(), Rejection> {
    for tokens in mysql_readings(src).unwrap_or_default() {
        let found = tokens.iter().find_map(|t| match &t.tok {
            Tok::Word(w) | Tok::Quoted(w) => w.chars().find(|c| read_as_ascii(*c)),
            _ => None,
        });
        if let Some(c) = found {
            return Err(Rejection::new(tra!(
                AGENT_MCP_NAME_HAS_LETTER_READ_AS_ASCII,
                ch = c,
                code = format!("{:04X}", c as u32)
            ))
            .hint(tras!(AGENT_MCP_NAME_HAS_LETTER_READ_AS_ASCII_HINT)));
        }
    }
    Ok(())
}

/// Checks a statement an agent wants to run with read-only access. One statement only.
pub fn check_read(dialect: Dialect, src: &str) -> Result<Checked, Rejection> {
    let readings: &[Backslash] = match dialect {
        Dialect::Sqlite => &[Backslash::Literal],
        _ => &[Backslash::Literal, Backslash::Escapes],
    };
    if dialect == Dialect::Mysql {
        // Strict readings first (their own messages: a string not closed…), then the same
        // tokens under every reading.
        for &bs in readings {
            lex(src, dialect, bs)?;
        }
        mysql_same_every_reading(src)?;
        mysql_names(src)?;
    }
    let mut first_ok = None;
    for &bs in readings {
        let tokens = lex(src, dialect, bs)?;
        let stmts = statements(&tokens);
        match stmts.len() {
            0 => return Err(Rejection::new(tras!(AGENT_MCP_NO_STATEMENT))),
            1 => {}
            _ => {
                return Err(Rejection::new(tras!(AGENT_MCP_ONLY_ONE_STATEMENT_CAN_RUN))
                    .hint(tras!(AGENT_MCP_SPLIT_INTO_SEVERAL_CALLS_ONE)))
            }
        }
        let stmt = stmts[0];
        check_tokens(dialect, stmt)?;
        if first_ok.is_none() {
            let end = stmt.last().map(|t| t.end).unwrap_or(0);
            let start = stmt.first().map(|t| t.start).unwrap_or(0);
            first_ok = Some(Checked {
                sql: src[start..end].to_owned(),
                first: first_keyword(stmt).unwrap_or_default(),
                tokens: stmt.to_vec(),
            });
        }
    }
    // The text before the first token may hold comments; keep the statement from its
    // first token so nothing hidden in front of it reaches the server.
    first_ok.ok_or_else(|| Rejection::new(tras!(AGENT_MCP_NO_STATEMENT)))
}

/// What AI tools may not read that 问答 may show its owner (never sending it to the AI): other
/// sessions' statement text and settings that may hold a password. MySQL / MariaDB: a `SHOW`
/// off its list, `FOR CONNECTION`, `performance_schema` / `sys` off their lists. PostgreSQL:
/// the functions behind the statement-text and settings views called by name,
/// `pg_file_settings`, `SHOW ALL`, a setting read by a name that isn't a constant or is a
/// custom one (the text settings off [`PG_TEXT_SETTINGS`] need the server, see the read path).
/// Every reading, every statement; after [`check_read`].
pub fn check_agent_read(dialect: Dialect, src: &str) -> Result<(), Rejection> {
    if dialect == Dialect::Sqlite {
        return Ok(());
    }
    for bs in [Backslash::Literal, Backslash::Escapes] {
        let tokens = lex(src, dialect, bs)?;
        for stmt in statements(&tokens) {
            agent_only(dialect, src, stmt)?;
        }
    }
    Ok(())
}

fn agent_only(dialect: Dialect, src: &str, stmt: &[Token]) -> Result<(), Rejection> {
    match dialect {
        Dialect::Mysql => {
            if let Some(r) = mysql_show(stmt).or_else(|| mysql_system_schema(stmt)) {
                return Err(r);
            }
            // `EXPLAIN [FORMAT=…] FOR CONNECTION n`: another session's statement, its values in
            // the plan.
            if stmt.windows(2).any(|w| w[0].is_word("FOR") && w[1].is_word("CONNECTION")) {
                return Err(Rejection::new(tras!(AGENT_MCP_FOR_CONNECTION_NOT_ALLOWED)));
            }
        }
        Dialect::Postgres => {
            if let Some(name) = stmt.iter().filter_map(Token::name).find(|n| pg_statement_extension(n)) {
                return Err(Rejection::new(tra!(AGENT_MCP_PG_STATEMENT_EXTENSION, name))
                    .hint(tras!(AGENT_MCP_PG_STATEMENT_EXTENSION_HINT)));
            }
            let called = called_functions(stmt);
            if let Some(name) = called.iter().find(|n| PG_SESSION_TEXT_FUNCTIONS.contains(&n.as_str())) {
                return Err(Rejection::new(tra!(AGENT_MCP_SESSION_TEXT_FUNCTION, name))
                    .hint(tras!(AGENT_MCP_SESSION_TEXT_FUNCTION_HINT)));
            }
            // The functions behind pg_settings / pg_file_settings: the views are the way in.
            if called.iter().any(|n| n == "pg_show_all_settings") {
                return Err(Rejection::new(tra!(AGENT_MCP_PG_SETTINGS_FUNCTION, name = "pg_show_all_settings"))
                    .hint(tras!(AGENT_MCP_PG_SHOW_ALL_HINT)));
            }
            if called.iter().any(|n| n == "pg_show_all_file_settings")
                || stmt.iter().filter_map(Token::name).any(|n| n == "pg_file_settings")
            {
                return Err(Rejection::new(tras!(AGENT_MCP_PG_FILE_SETTINGS)).hint(tras!(AGENT_MCP_PG_SHOW_ALL_HINT)));
            }
            if let Some(name) = pg_settings_read(src, stmt)?.into_iter().find(|n| pg_custom_setting(n)) {
                return Err(Rejection::new(tra!(AGENT_MCP_PG_CUSTOM_SETTING, name))
                    .hint(tras!(AGENT_MCP_PG_SECRET_SETTING_HINT)));
            }
        }
        Dialect::Sqlite => {}
    }
    Ok(())
}

/// MariaDB: the built-in functions AI tools may call there, lower case, sorted. Only these: a
/// UDF, a storage engine's functions (Spider's run SQL on another server) and what a later
/// version adds are refused until listed. Left out on purpose: locks (`get_lock`…), waits
/// (`sleep`, `benchmark`, `master_gtid_wait`, `wsrep_sync_wait_upto_gtid`…), `load_file`,
/// sequences, `last_insert_id`, `uuid_short`, the password and DES functions, `binlog_gtid_pos`.
/// Some are new in later versions; where a server doesn't have one, the name calls a stored
/// function of the database, and those are refused on the server's word (own routines).
pub const MARIADB_FUNCTIONS: &[&str] = &[
    "abs", "acos", "add_months", "adddate", "addtime", "aes_decrypt", "aes_encrypt", "area",
    "asbinary", "ascii", "asin", "astext", "aswkb", "aswkt", "atan", "atan2", "avg", "bin", "bit_and",
    "bit_count", "bit_length", "bit_or", "bit_xor", "boundary", "buffer", "cast", "ceil", "ceiling",
    "centroid", "char", "char_length", "character_length", "chr", "coalesce", "coercibility",
    "collation", "column_add", "column_check", "column_create", "column_delete", "column_exists",
    "column_get", "column_json", "column_list", "compress", "concat", "concat_operator_oracle",
    "concat_ws", "connection_id", "contains", "conv", "convert", "convert_tz", "convexhull", "cos",
    "cot", "count", "crc32", "crc32c", "crosses", "cume_dist", "curdate", "current_date",
    "current_role", "current_time", "current_timestamp", "current_user", "curtime", "database", "date",
    "date_add", "date_format", "date_sub", "datediff", "day", "dayname", "dayofmonth", "dayofweek",
    "dayofyear", "decode", "decode_histogram", "decode_oracle", "degrees", "dense_rank", "dimension",
    "disjoint", "elt", "encode", "endpoint", "envelope", "equals", "exp", "export_set", "exteriorring",
    "extract", "extractvalue", "field", "find_in_set", "first_value", "floor", "format",
    "format_bytes", "format_pico_time", "found_rows", "from_base64", "from_days", "from_unixtime",
    "geomcollfromtext", "geomcollfromwkb", "geometrycollection", "geometrycollectionfromtext",
    "geometrycollectionfromwkb", "geometryfromtext", "geometryfromwkb", "geometryn", "geometrytype",
    "geomfromtext", "geomfromwkb", "get_format", "glength", "greatest", "group_concat", "hex", "hour",
    "if", "ifnull", "inet6_aton", "inet6_ntoa", "inet_aton", "inet_ntoa", "insert", "instr",
    "interiorringn", "intersects", "interval", "is_ipv4", "is_ipv4_compat", "is_ipv4_mapped",
    "is_ipv6", "isclosed", "isempty", "isnull", "isring", "issimple", "json_array",
    "json_array_append", "json_array_insert", "json_array_intersect", "json_arrayagg", "json_compact",
    "json_contains", "json_contains_path", "json_depth", "json_detailed", "json_equals", "json_exists",
    "json_extract", "json_insert", "json_key_value", "json_keys", "json_length", "json_loose",
    "json_merge", "json_merge_patch", "json_merge_preserve", "json_normalize", "json_object",
    "json_object_filter_keys", "json_object_to_array", "json_objectagg", "json_overlaps",
    "json_pretty", "json_query", "json_quote", "json_remove", "json_replace", "json_schema_valid",
    "json_search", "json_set", "json_table", "json_type", "json_unquote", "json_valid", "json_value",
    "kdf", "lag", "last_day", "last_value", "lcase", "lead", "least", "left", "length", "lengthb",
    "linefromtext", "linefromwkb", "linestring", "linestringfromtext", "linestringfromwkb", "ln",
    "localtime", "localtimestamp", "locate", "log", "log10", "log2", "lower", "lpad", "lpad_oracle",
    "ltrim", "ltrim_oracle", "make_set", "makedate", "maketime", "max", "mbrcontains", "mbrcoveredby",
    "mbrdisjoint", "mbrequal", "mbrequals", "mbrintersects", "mbroverlaps", "mbrtouches", "mbrwithin",
    "md5", "median", "microsecond", "mid", "min", "minute", "mlinefromtext", "mlinefromwkb", "mod",
    "month", "monthname", "months_between", "mpointfromtext", "mpointfromwkb", "mpolyfromtext",
    "mpolyfromwkb", "multilinestring", "multilinestringfromtext", "multilinestringfromwkb",
    "multipoint", "multipointfromtext", "multipointfromwkb", "multipolygon", "multipolygonfromtext",
    "multipolygonfromwkb", "name_const", "natural_sort_key", "now", "nth_value", "ntile", "nullif",
    "numgeometries", "numinteriorrings", "numpoints", "numtodsinterval", "numtoyminterval", "nvl",
    "nvl2", "oct", "octet_length", "ord", "overlaps", "percent_rank", "percentile_cont",
    "percentile_disc", "period_add", "period_diff", "pi", "point", "pointfromtext", "pointfromwkb",
    "pointn", "polyfromtext", "polyfromwkb", "polygon", "polygonfromtext", "polygonfromwkb",
    "position", "pow", "power", "quarter", "quote", "radians", "rand", "random_bytes", "rank",
    "regexp_instr", "regexp_replace", "regexp_substr", "repeat", "replace", "replace_oracle",
    "reverse", "right", "round", "row_count", "row_number", "rpad", "rpad_oracle", "rtrim",
    "rtrim_oracle", "schema", "schemas", "sec_to_time", "second", "session_user", "sformat", "sha",
    "sha1", "sha2", "sign", "sin", "soundex", "space", "sqrt", "srid", "st_area", "st_asbinary",
    "st_asgeojson", "st_astext", "st_aswkb", "st_aswkt", "st_boundary", "st_buffer", "st_centroid",
    "st_collect", "st_contains", "st_convexhull", "st_crosses", "st_difference", "st_dimension",
    "st_disjoint", "st_distance", "st_distance_sphere", "st_endpoint", "st_envelope", "st_equals",
    "st_exteriorring", "st_geohash", "st_geomcollfromtext", "st_geomcollfromwkb",
    "st_geometrycollectionfromtext", "st_geometrycollectionfromwkb", "st_geometryfromtext",
    "st_geometryfromwkb", "st_geometryn", "st_geometrytype", "st_geomfromgeojson", "st_geomfromtext",
    "st_geomfromwkb", "st_interiorringn", "st_intersection", "st_intersects", "st_isclosed",
    "st_isempty", "st_isring", "st_issimple", "st_isvalid", "st_latfromgeohash", "st_length",
    "st_linefromtext", "st_linefromwkb", "st_linestringfromtext", "st_linestringfromwkb",
    "st_longfromgeohash", "st_mlinefromtext", "st_mlinefromwkb", "st_mpointfromtext",
    "st_mpointfromwkb", "st_mpolyfromtext", "st_mpolyfromwkb", "st_multilinestringfromtext",
    "st_multilinestringfromwkb", "st_multipointfromtext", "st_multipointfromwkb",
    "st_multipolygonfromtext", "st_multipolygonfromwkb", "st_numgeometries", "st_numinteriorrings",
    "st_numpoints", "st_overlaps", "st_pointfromgeohash", "st_pointfromtext", "st_pointfromwkb",
    "st_pointn", "st_pointonsurface", "st_polyfromtext", "st_polyfromwkb", "st_polygonfromtext",
    "st_polygonfromwkb", "st_relate", "st_simplify", "st_srid", "st_startpoint", "st_symdifference",
    "st_touches", "st_union", "st_validate", "st_within", "st_x", "st_y", "startpoint", "std",
    "stddev", "stddev_pop", "stddev_samp", "str_to_date", "strcmp", "subdate", "substr",
    "substr_oracle", "substring", "substring_index", "subtime", "sum", "sys_guid", "sysdate",
    "system_user", "tan", "time", "time_format", "time_to_sec", "timediff", "timestamp",
    "timestampadd", "timestampdiff", "to_base64", "to_char", "to_date", "to_days", "to_number",
    "to_seconds", "touches", "trim", "trim_oracle", "trunc", "truncate", "ucase", "uncompress",
    "uncompressed_length", "unhex", "unix_timestamp", "updatexml", "upper", "user", "utc_date",
    "utc_time", "utc_timestamp", "uuid", "uuid_v4", "uuid_v7", "var_pop", "var_samp", "variance",
    "vec_distance", "vec_distance_cosine", "vec_distance_euclidean", "vec_fromtext", "vec_totext",
    "version", "week", "weekday", "weekofyear", "weight_string", "within", "x", "xxh3", "xxh32", "y",
    "year", "yearweek",
];

/// Words written before `(` that don't call a function: SQL syntax (`IN (`, `OVER (`,
/// `JSON_TABLE(… COLUMNS (`) and types (`CAST(x AS DECIMAL(10, 2))`). Sorted; only unquoted
/// (`` `select`(…) `` calls a stored function).
const MARIADB_NOT_CALLS: &[&str] = &[
    "against", "all", "and", "any", "as", "between", "bigint", "binary", "bit", "blob", "bool",
    "boolean", "by", "case", "char", "character", "columns", "date", "datetime", "dec", "decimal",
    "default", "distinct", "distinctrow", "div", "double", "else", "enum", "escape", "except",
    "exists", "fixed", "float", "for", "from", "group", "having", "in", "index", "inet4", "inet6",
    "int", "integer", "intersect", "is", "join", "json", "key", "lateral", "like", "limit", "longblob",
    "longtext", "match", "mediumblob", "mediumint", "mediumtext", "natural", "nchar", "nested", "not",
    "numeric", "of", "offset", "on", "or", "order", "over", "partition", "real", "recursive", "regexp",
    "rlike", "row", "select", "set", "signed", "smallint", "some", "sounds", "text", "then", "time",
    "timestamp", "tinyblob", "tinyint", "tinytext", "to", "union", "unsigned", "using", "uuid",
    "value", "values", "varbinary", "varchar", "vector", "when", "where", "window", "with", "within",
    "xor", "year",
];

/// MySQL / MariaDB `LAST_INSERT_ID()` at `i`, without an argument: the session's own last
/// AUTO_INCREMENT value, read. With one it sets that value (refused with the other functions
/// that change something).
fn last_insert_id_read(tokens: &[Token], i: usize) -> bool {
    matches!(&tokens[i].tok, Tok::Word(w) if w.eq_ignore_ascii_case("last_insert_id"))
        && tokens.get(i + 1).is_some_and(|t| t.is_punct("("))
        && tokens.get(i + 2).is_some_and(|t| t.is_punct(")"))
}

/// MariaDB: a `name(` in `tokens` that calls something off [`MARIADB_FUNCTIONS`], as written
/// (`f`, `db.f`): any function with a database or package name before it (the `sys` functions
/// on [`MYSQL_SYS_FUNCTIONS`] aside). Not calls: [`MARIADB_NOT_CALLS`], an alias's column list
/// (`AS d(a, b)`), a CTE's (`WITH c(a, b) AS (`).
pub fn mariadb_refused_call(tokens: &[Token]) -> Option<String> {
    for (i, t) in tokens.iter().enumerate() {
        if !tokens.get(i + 1).is_some_and(|n| n.is_punct("(")) {
            continue;
        }
        let quoted = matches!(t.tok, Tok::Quoted(_));
        let Some(name) = (match &t.tok {
            Tok::Word(_) | Tok::Quoted(_) => t.name(),
            _ => None,
        }) else {
            continue;
        };
        let before = |k: usize| i.checked_sub(k).and_then(|j| tokens.get(j));
        if before(1).is_some_and(|p| p.is_punct(".")) {
            let q = before(2).and_then(Token::name).unwrap_or_default();
            if q == "sys" && MYSQL_SYS_FUNCTIONS.contains(&name.as_str()) {
                continue;
            }
            return Some(format!("{q}.{name}"));
        }
        if before(1).is_some_and(|p| p.is_word("AS")) {
            continue;
        }
        if before(1).is_some_and(|p| p.is_word("WITH") || p.is_word("RECURSIVE") || p.is_punct(",")) && cte_columns(tokens, i + 1) {
            continue;
        }
        if MARIADB_FUNCTIONS.binary_search(&name.as_str()).is_ok()
            || (!quoted && MARIADB_NOT_CALLS.binary_search(&name.as_str()).is_ok())
            || last_insert_id_read(tokens, i)
        {
            continue;
        }
        return Some(name);
    }
    None
}

/// The `(` at `open` closes before `AS (`: a CTE's column list.
fn cte_columns(tokens: &[Token], open: usize) -> bool {
    let mut depth = 0usize;
    for (j, t) in tokens.iter().enumerate().skip(open) {
        if t.is_punct("(") {
            depth += 1;
        } else if t.is_punct(")") {
            depth -= 1;
            if depth == 0 {
                return tokens.get(j + 1).is_some_and(|a| a.is_word("AS")) && tokens.get(j + 2).is_some_and(|p| p.is_punct("("));
            }
        }
    }
    false
}

/// MySQL: the built-in functions a trigger body, or the definition of a view a write goes
/// through, may call for the write to be tried out first. Lower case, sorted. The functions of
/// MySQL 8.4's function index that the servers build in (checked on 5.7.44, 8.0.46, 8.4.13 and
/// 9.7.4: a stored function of the same name gets the "same name as a native function" note),
/// with the versions in [`MYSQL_FUNCTIONS_SINCE`] and [`MYSQL_FUNCTIONS_UNTIL`]. Left out:
/// what [`refused_function`] refuses (effects a rollback doesn't undo, waits, files) and what
/// only some versions build in. A name not here, on a server that doesn't build it in, calls a
/// stored function of the trigger's (or view's) database.
pub const MYSQL_FUNCTIONS: &[&str] = &[
    "abs", "acos", "adddate", "addtime", "aes_decrypt", "aes_encrypt", "any_value", "ascii", "asin",
    "atan", "atan2", "avg", "bin", "bin_to_uuid", "bit_and", "bit_count", "bit_length", "bit_or",
    "bit_xor", "cast", "ceil", "ceiling", "char", "char_length", "character_length", "charset",
    "coalesce", "coercibility", "collation", "compress", "concat", "concat_ws", "connection_id",
    "contains", "conv", "convert", "convert_tz", "cos", "cot", "count", "crc32", "cume_dist",
    "curdate", "current_date", "current_time", "current_timestamp", "current_user", "curtime",
    "database", "date", "date_add", "date_format", "date_sub", "datediff", "day", "dayname",
    "dayofmonth", "dayofweek", "dayofyear", "default", "degrees", "dense_rank", "elt", "exp",
    "export_set", "extract", "extractvalue", "field", "find_in_set", "first_value", "floor",
    "format", "format_bytes", "format_pico_time", "found_rows", "from_base64", "from_days",
    "from_unixtime", "geometrycollection", "get_format", "greatest", "group_concat", "grouping",
    "gtid_subset", "gtid_subtract", "hex", "hour", "if", "ifnull", "inet6_aton", "inet6_ntoa",
    "inet_aton", "inet_ntoa", "insert", "instr", "interval", "is_ipv4", "is_ipv4_compat",
    "is_ipv4_mapped", "is_ipv6", "is_uuid", "isnull", "json_array", "json_array_append",
    "json_array_insert", "json_arrayagg", "json_contains", "json_contains_path", "json_depth",
    "json_extract", "json_insert", "json_keys", "json_length", "json_merge", "json_merge_patch",
    "json_merge_preserve", "json_object", "json_objectagg", "json_overlaps", "json_pretty",
    "json_quote", "json_remove", "json_replace", "json_schema_valid",
    "json_schema_validation_report", "json_search", "json_set", "json_storage_free",
    "json_storage_size", "json_table", "json_type", "json_unquote", "json_valid", "json_value",
    "lag", "last_day", "last_value", "lcase", "lead", "least", "left", "length", "linestring", "ln",
    "localtime", "localtimestamp", "locate", "log", "log10", "log2", "lower", "lpad", "ltrim",
    "make_set", "makedate", "maketime", "max", "mbrcontains", "mbrcoveredby", "mbrcovers",
    "mbrdisjoint", "mbrequals", "mbrintersects", "mbroverlaps", "mbrtouches", "mbrwithin", "md5",
    "microsecond", "mid", "min", "minute", "mod", "month", "monthname", "multilinestring",
    "multipoint", "multipolygon", "name_const", "now", "nth_value", "ntile", "nullif", "oct",
    "octet_length", "ord", "percent_rank", "period_add", "period_diff", "pi", "point", "polygon",
    "position", "pow", "power", "quarter", "quote", "radians", "rand", "random_bytes", "rank",
    "regexp_instr", "regexp_like", "regexp_replace", "regexp_substr", "repeat", "replace",
    "reverse", "right", "round", "row_count", "row_number", "rpad", "rtrim", "schema", "schemas",
    "sec_to_time", "second", "session_user", "sha", "sha1", "sha2", "sign", "sin", "soundex",
    "space", "sqrt", "srid", "st_area", "st_asbinary", "st_asgeojson", "st_astext", "st_aswkb",
    "st_aswkt", "st_buffer", "st_buffer_strategy", "st_centroid", "st_contains", "st_convexhull",
    "st_crosses", "st_difference", "st_dimension", "st_disjoint", "st_distance",
    "st_distance_sphere", "st_endpoint", "st_envelope", "st_equals", "st_exteriorring",
    "st_geohash", "st_geomcollfromtext", "st_geomcollfromwkb", "st_geometrycollectionfromtext",
    "st_geometrycollectionfromwkb", "st_geometryfromtext", "st_geometryfromwkb", "st_geometryn",
    "st_geometrytype", "st_geomfromgeojson", "st_geomfromtext", "st_geomfromwkb",
    "st_interiorringn", "st_intersection", "st_intersects", "st_isclosed", "st_isempty",
    "st_issimple", "st_isvalid", "st_latfromgeohash", "st_length", "st_linefromtext",
    "st_linefromwkb", "st_linestringfromtext", "st_linestringfromwkb", "st_longfromgeohash",
    "st_makeenvelope", "st_mlinefromtext", "st_mlinefromwkb", "st_mpointfromtext",
    "st_mpointfromwkb", "st_mpolyfromtext", "st_mpolyfromwkb", "st_multilinestringfromtext",
    "st_multilinestringfromwkb", "st_multipointfromtext", "st_multipointfromwkb",
    "st_multipolygonfromtext", "st_multipolygonfromwkb", "st_numgeometries", "st_numinteriorrings",
    "st_numpoints", "st_overlaps", "st_pointfromgeohash", "st_pointfromtext", "st_pointfromwkb",
    "st_pointn", "st_polyfromtext", "st_polyfromwkb", "st_polygonfromtext", "st_polygonfromwkb",
    "st_simplify", "st_srid", "st_startpoint", "st_symdifference", "st_touches", "st_union",
    "st_validate", "st_within", "st_x", "st_y", "std", "stddev", "stddev_pop", "stddev_samp",
    "str_to_date", "strcmp", "subdate", "substr", "substring", "substring_index", "subtime", "sum",
    "sysdate", "system_user", "tan", "time", "time_format", "time_to_sec", "timediff", "timestamp",
    "timestampadd", "timestampdiff", "to_base64", "to_days", "to_seconds", "trim", "truncate",
    "ucase", "uncompress", "uncompressed_length", "unhex", "unix_timestamp", "updatexml", "upper",
    "user", "utc_date", "utc_time", "utc_timestamp", "uuid", "uuid_to_bin",
    "validate_password_strength", "values", "var_pop", "var_samp", "variance", "version", "week",
    "weekday", "weekofyear", "weight_string", "year", "yearweek",
];

/// [`MYSQL_FUNCTIONS`] that are built in only from this version on.
const MYSQL_FUNCTIONS_SINCE: &[(&str, (u32, u32, u32))] = &[
    ("bin_to_uuid", (8, 0, 0)),
    ("cume_dist", (8, 0, 2)),
    ("dense_rank", (8, 0, 2)),
    ("first_value", (8, 0, 2)),
    ("format_bytes", (8, 0, 16)),
    ("format_pico_time", (8, 0, 16)),
    ("grouping", (8, 0, 1)),
    ("is_uuid", (8, 0, 0)),
    ("json_arrayagg", (5, 7, 22)),
    ("json_merge_patch", (5, 7, 22)),
    ("json_merge_preserve", (5, 7, 22)),
    ("json_objectagg", (5, 7, 22)),
    ("json_overlaps", (8, 0, 17)),
    ("json_pretty", (5, 7, 22)),
    ("json_schema_valid", (8, 0, 17)),
    ("json_schema_validation_report", (8, 0, 17)),
    ("json_storage_free", (8, 0, 2)),
    ("json_storage_size", (5, 7, 22)),
    ("json_table", (8, 0, 4)),
    ("json_value", (8, 0, 21)),
    ("lag", (8, 0, 2)),
    ("last_value", (8, 0, 2)),
    ("lead", (8, 0, 2)),
    ("nth_value", (8, 0, 2)),
    ("ntile", (8, 0, 2)),
    ("percent_rank", (8, 0, 2)),
    ("rank", (8, 0, 2)),
    ("regexp_instr", (8, 0, 4)),
    ("regexp_like", (8, 0, 4)),
    ("regexp_replace", (8, 0, 4)),
    ("regexp_substr", (8, 0, 4)),
    ("row_number", (8, 0, 2)),
    ("uuid_to_bin", (8, 0, 0)),
];

/// [`MYSQL_FUNCTIONS`] that are built in only before this version (9.7 no longer has them).
const MYSQL_FUNCTIONS_UNTIL: &[(&str, (u32, u32, u32))] = &[("md5", (9, 0, 0)), ("sha", (9, 0, 0)), ("sha1", (9, 0, 0))];

/// [`MARIADB_FUNCTIONS`] that don't count for a dry run: a call with another number of
/// arguments than the built-in takes goes to a stored function of the same name
/// (`point()`, `json_table(1)`; checked on 10.6 to 13.1).
const MARIADB_NOT_FOR_DRY_RUN: &[&str] = &[
    "geometrycollection", "json_table", "linestring", "multilinestring", "multipoint",
    "multipolygon", "point", "polygon",
];

/// [`MARIADB_FUNCTIONS`] that are built in only from this version on (the first of 10.11,
/// 11.4, 11.8, 12.3 and 13.1 found to have them; 10.6 has the rest).
const MARIADB_FUNCTIONS_SINCE: &[(&str, (u32, u32, u32))] = &[
    ("crc32c", (10, 11, 0)),
    ("format_bytes", (11, 8, 0)),
    ("format_pico_time", (11, 4, 0)),
    ("json_array_intersect", (11, 4, 0)),
    ("json_equals", (10, 11, 0)),
    ("json_key_value", (11, 4, 0)),
    ("json_normalize", (10, 11, 0)),
    ("json_object_filter_keys", (11, 4, 0)),
    ("json_object_to_array", (11, 4, 0)),
    ("json_overlaps", (10, 11, 0)),
    ("json_schema_valid", (11, 4, 0)),
    ("kdf", (11, 4, 0)),
    ("mbrcoveredby", (12, 3, 0)),
    ("months_between", (12, 3, 0)),
    ("natural_sort_key", (10, 11, 0)),
    ("numtodsinterval", (13, 1, 0)),
    ("numtoyminterval", (13, 1, 0)),
    ("random_bytes", (10, 11, 0)),
    ("sformat", (10, 11, 0)),
    ("st_collect", (12, 3, 0)),
    ("st_geohash", (12, 3, 0)),
    ("st_isvalid", (12, 3, 0)),
    ("st_latfromgeohash", (12, 3, 0)),
    ("st_longfromgeohash", (12, 3, 0)),
    ("st_pointfromgeohash", (12, 3, 0)),
    ("st_simplify", (12, 3, 0)),
    ("st_validate", (12, 3, 0)),
    ("to_date", (12, 3, 0)),
    ("to_number", (12, 3, 0)),
    ("trunc", (12, 3, 0)),
    ("uuid_v4", (11, 8, 0)),
    ("uuid_v7", (11, 8, 0)),
    ("vec_distance", (11, 8, 0)),
    ("vec_distance_cosine", (11, 8, 0)),
    ("vec_distance_euclidean", (11, 8, 0)),
    ("vec_fromtext", (11, 8, 0)),
    ("vec_totext", (11, 8, 0)),
    ("xxh3", (13, 1, 0)),
    ("xxh32", (13, 1, 0)),
];

/// Names that call a stored function of the same name when a space, a line break or a comment
/// is between them and `(` (IGNORE_SPACE off), as each server does it. A trigger keeps the
/// `sql_mode` it was made under; these are taken as such calls whatever it was.
const MYSQL_SPACE_SENSITIVE: &[&str] = &[
    "adddate", "bit_and", "bit_or", "bit_xor", "cast", "count", "curdate", "curtime", "date_add",
    "date_sub", "extract", "group_concat", "json_arrayagg", "json_objectagg", "max", "mid", "min",
    "now", "position", "session_user", "st_collect", "std", "stddev", "stddev_pop", "stddev_samp",
    "subdate", "substr", "substring", "sum", "sysdate", "system_user", "trim", "var_pop",
    "var_samp", "variance",
];

/// [`MYSQL_SPACE_SENSITIVE`] on MariaDB (10.6 to 13.1).
const MARIADB_SPACE_SENSITIVE: &[&str] = &[
    "adddate", "auto_increment", "bit_and", "bit_or", "bit_xor", "cast", "count", "cume_dist",
    "curdate", "curtime", "date_add", "date_sub", "dense_rank", "diagnostics", "extract",
    "first_value", "geometry", "geometrycollection", "goto", "group_concat", "inet4", "inet6",
    "json_arrayagg", "json_objectagg", "json_table", "lag", "lead", "linestring", "max", "median",
    "merge", "mid", "min", "minus", "multilinestring", "multipoint", "multipolygon", "now",
    "nth_value", "ntile", "numtodsinterval", "numtoyminterval", "percent_rank", "percentile_cont",
    "percentile_disc", "plugins", "point", "polygon", "position", "rank", "restart", "row_number",
    "serializable", "session_user", "st_collect", "std", "stddev", "stddev_pop", "stddev_samp",
    "subdate", "substr", "substring", "sum", "system_user", "to_date", "trim", "trim_oracle",
    "var_pop", "var_samp", "variance", "xmltype",
];

/// Words written before `(` in a trigger body that don't call anything: control flow, beyond
/// [`MARIADB_NOT_CALLS`]. Sorted.
const BODY_NOT_CALLS: &[&str] = &["constraint", "do", "elseif", "into", "key", "return", "table", "until", "while"];

/// Words of [`MARIADB_NOT_CALLS`] and [`BODY_NOT_CALLS`] that call a stored function of that
/// name when one is written before `(` (`of(1)`): on MySQL 8.0.46 and later, and on MariaDB.
const MYSQL_CALLABLE_WORDS: &[&str] = &["inet4", "inet6", "vector", "within"];
const MARIADB_CALLABLE_WORDS: &[&str] = &[
    "against", "columns", "escape", "inet4", "inet6", "lateral", "nested", "of", "until", "vector",
];
/// [`MYSQL_CALLABLE_WORDS`] before 8.0.46 (5.7 has these too; when each 8.0 version reserved
/// them wasn't checked).
const MYSQL_CALLABLE_WORDS_OLD: &[&str] = &[
    "except", "inet4", "inet6", "intersect", "lateral", "nested", "of", "over", "recursive", "vector",
    "window", "within",
];

/// The oldest versions whose built-in functions were checked: below them no call is known to
/// be built in. MySQL 5.7.9 is 5.7's first release for production; MariaDB 10.6, the oldest
/// tried. The newest: MySQL 9.7 (9.x releases have taken functions out), MariaDB
/// [`MARIADB_NEWEST_DRY_RUN`].
const MYSQL_OLDEST: (u32, u32, u32) = (5, 7, 9);
const MYSQL_NEWEST: (u32, u32) = (9, 7);
const MARIADB_OLDEST: (u32, u32, u32) = (10, 6, 0);
const MARIADB_NEWEST_DRY_RUN: u32 = 13;

/// A call in a trigger body or a view definition that stops a dry run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DryRunCall {
    /// Not known to be built in, as written (`f()`, `db.f()`, `` `now`() ``, `now ()`): a stored
    /// function this login may not see, or a loadable function.
    Unknown(String),
    /// Built in, but with an effect a rollback doesn't undo, or a wait ([`refused_function`]).
    Refused(String),
}

/// Whether `name` is built in on this server, for a dry run.
fn dry_run_builtin(name: &str, mariadb: bool, version: (u32, u32, u32)) -> bool {
    let within = |list: &[(&str, (u32, u32, u32))], newer: bool| {
        list.iter().find(|(n, _)| *n == name).is_none_or(|(_, v)| if newer { version >= *v } else { version < *v })
    };
    if mariadb {
        version >= MARIADB_OLDEST
            && version.0 <= MARIADB_NEWEST_DRY_RUN
            && MARIADB_FUNCTIONS.binary_search(&name).is_ok()
            && MARIADB_NOT_FOR_DRY_RUN.binary_search(&name).is_err()
            && within(MARIADB_FUNCTIONS_SINCE, true)
    } else {
        version >= MYSQL_OLDEST
            && (version.0, version.1) <= MYSQL_NEWEST
            && MYSQL_FUNCTIONS.binary_search(&name).is_ok()
            && within(MYSQL_FUNCTIONS_SINCE, true)
            && within(MYSQL_FUNCTIONS_UNTIL, false)
    }
}

/// The first call in `tokens` (one reading of a trigger body or a view definition) that a dry
/// run can't go past: one written in a way that calls a stored function whatever its name
/// (with a database before it, in quotes, a [space-sensitive](MYSQL_SPACE_SENSITIVE) name
/// apart from its `(`), one not [built in](dry_run_builtin) on this server, or one
/// [`refused_function`] refuses. Not calls: syntax and types (`IN (`, `CAST(x AS CHAR(10))`),
/// the table of `INSERT INTO t (a, b)`, an alias's or a CTE's column list.
pub fn dry_run_call(tokens: &[Token], mariadb: bool, version: (u32, u32, u32)) -> Option<DryRunCall> {
    let space = if mariadb { MARIADB_SPACE_SENSITIVE } else { MYSQL_SPACE_SENSITIVE };
    let callable: &[&str] = match (mariadb, version >= (8, 0, 46)) {
        (true, _) => MARIADB_CALLABLE_WORDS,
        (false, true) => MYSQL_CALLABLE_WORDS,
        (false, false) => MYSQL_CALLABLE_WORDS_OLD,
    };
    let tables = insert_tables(tokens);
    for (i, t) in tokens.iter().enumerate() {
        let Some(open) = tokens.get(i + 1).filter(|n| n.is_punct("(")) else { continue };
        let quoted = matches!(t.tok, Tok::Quoted(_));
        let Some(name) = (match &t.tok {
            Tok::Word(_) | Tok::Quoted(_) => t.name(),
            _ => None,
        }) else {
            continue;
        };
        if tables.contains(&i) {
            continue;
        }
        let before = |k: usize| i.checked_sub(k).and_then(|j| tokens.get(j));
        if before(1).is_some_and(|p| p.is_punct(".")) {
            let q = before(2).and_then(Token::name).unwrap_or_default();
            return Some(DryRunCall::Unknown(format!("{q}.{name}()")));
        }
        if before(1).is_some_and(|p| p.is_word("AS"))
            || (before(1).is_some_and(|p| p.is_word("WITH") || p.is_word("RECURSIVE") || p.is_punct(",")) && cte_columns(tokens, i + 1))
        {
            continue;
        }
        if quoted {
            return Some(DryRunCall::Unknown(format!("`{name}`()")));
        }
        if refused_function(Dialect::Mysql, &name).is_some() {
            return Some(DryRunCall::Refused(name));
        }
        if t.end != open.start && space.binary_search(&name.as_str()).is_ok() {
            return Some(DryRunCall::Unknown(format!("{name} ()")));
        }
        if dry_run_builtin(&name, mariadb, version) {
            continue;
        }
        let syntax = MARIADB_NOT_CALLS.binary_search(&name.as_str()).is_ok() || BODY_NOT_CALLS.binary_search(&name.as_str()).is_ok();
        if syntax && !callable.contains(&name.as_str()) {
            continue;
        }
        return Some(DryRunCall::Unknown(format!("{name}()")));
    }
    None
}

/// Positions of the table names an INSERT or REPLACE names before its column list
/// (`INSERT INTO t (a)`, `REPLACE db.t (a)`): the `(` after them isn't a call.
fn insert_tables(tokens: &[Token]) -> HashSet<usize> {
    let mut out = HashSet::new();
    for (i, t) in tokens.iter().enumerate() {
        let mut j = i + 1;
        if t.is_word("INSERT") || t.is_word("REPLACE") {
            while tokens.get(j).is_some_and(|x| ["LOW_PRIORITY", "DELAYED", "HIGH_PRIORITY", "IGNORE"].iter().any(|w| x.is_word(w))) {
                j += 1;
            }
            if tokens.get(j).is_some_and(|x| x.is_word("INTO") || x.is_punct("(")) {
                continue;
            }
        } else if !t.is_word("INTO") {
            continue;
        }
        if tokens.get(j).and_then(Token::name).is_none() {
            continue;
        }
        if tokens.get(j + 1).is_some_and(|x| x.is_punct(".")) {
            j += 2;
        }
        out.insert(j);
    }
    out
}

/// MariaDB: what AI tools may not read there beyond what [`check_read`] and
/// [`check_agent_read`] refuse on MySQL: a call [`mariadb_refused_call`] finds, `PROCEDURE`
/// (`SELECT … PROCEDURE ANALYSE()` lists each column's values) and `SHOW GRANTS` (MariaDB
/// prints the password hash). Every reading, every statement; after both.
pub fn check_mariadb_read(src: &str) -> Result<(), Rejection> {
    for bs in [Backslash::Literal, Backslash::Escapes] {
        let tokens = lex(src, Dialect::Mysql, bs)?;
        for stmt in statements(&tokens) {
            let start = stmt.iter().position(|t| !t.is_punct("(")).unwrap_or(0);
            if stmt.get(start).is_some_and(|t| t.is_word("SHOW")) {
                if stmt.get(start + 1).is_some_and(|t| t.is_word("GRANTS")) {
                    return Err(Rejection::new(tras!(AGENT_MCP_MARIADB_SHOW_GRANTS)).hint(tras!(AGENT_MCP_MARIADB_SHOW_GRANTS_HINT)));
                }
            } else if stmt.iter().any(|t| t.is_word("PROCEDURE")) {
                return Err(Rejection::new(tras!(AGENT_MCP_MARIADB_PROCEDURE)).hint(tras!(AGENT_MCP_MARIADB_PROCEDURE_HINT)));
            }
            if let Some(name) = mariadb_refused_call(stmt) {
                return Err(Rejection::new(tra!(AGENT_MCP_MARIADB_FUNCTION_NOT_LISTED, name))
                    .hint(tras!(AGENT_MCP_MARIADB_FUNCTION_NOT_LISTED_HINT)));
            }
        }
    }
    Ok(())
}

/// The first keyword, skipping opening parentheses.
pub fn first_keyword(stmt: &[Token]) -> Option<String> {
    stmt.iter()
        .find(|t| !t.is_punct("("))
        .and_then(Token::keyword)
}

fn check_tokens(dialect: Dialect, stmt: &[Token]) -> Result<(), Rejection> {
    let Some(first) = first_keyword(stmt) else {
        return Err(Rejection::new(tras!(
            AGENT_MCP_STATEMENT_MUST_START_KEYWORD_READS
        )));
    };
    if !read_starts(dialect).contains(&first.as_str()) {
        let what = match dialect {
            Dialect::Postgres => tras!(AGENT_MCP_SELECT_VALUES_TABLE_EXPLAIN_SHOW),
            Dialect::Mysql => tras!(AGENT_MCP_SELECT_VALUES_TABLE_SHOW_DESCRIBE),
            Dialect::Sqlite => tras!(AGENT_MCP_SELECT_VALUES_EXPLAIN_READ_ONLY),
        };
        return Err(
            Rejection::new(tra!(AGENT_MCP_READ_ONLY_QUERIES_CANT_RUN_FIRST, first))
                .hint(tra!(AGENT_MCP_ONLY_WHAT_CAN_USED_CHANGE, what)),
        );
    }
    if dialect == Dialect::Sqlite && first == "PRAGMA" {
        check_sqlite_pragma(stmt)?;
    }
    if let Some(r) = internal_relation(stmt) {
        return Err(r);
    }
    if let Some(r) = secret_relation(dialect, stmt) {
        return Err(r);
    }
    if dialect == Dialect::Mysql {
        if let Some(what) = mysql_sequence_syntax(stmt) {
            return Err(Rejection::new(tra!(AGENT_MCP_READ_ONLY_QUERIES_CANT_USE_SEQUENCE, what)));
        }
    }
    for (i, t) in stmt.iter().enumerate() {
        let next = stmt.get(i + 1);
        if let Some(kw) = t.keyword() {
            let kw_s = kw.as_str();
            let called = next.is_some_and(|n| n.is_punct("("));
            if WRITE_WORDS.contains(&kw_s) || (WRITE_UNLESS_CALLED.contains(&kw_s) && !called) {
                return Err(match kw_s {
                    "INTO" => Rejection::new(tras!(AGENT_MCP_READ_ONLY_QUERIES_CANT_HAVE_INTO)),
                    _ => Rejection::new(tra!(AGENT_MCP_READ_ONLY_QUERIES_CANT_HAVE, kw_s)),
                }
                .hint(tras!(AGENT_MCP_CONNECTION_READ_ONLY_AGENTS_CHANGE)));
            }
            // Row locks: FOR UPDATE / FOR SHARE / FOR NO KEY UPDATE / FOR KEY SHARE.
            if kw_s == "FOR" {
                if let Some(n) = next.and_then(Token::keyword) {
                    if matches!(n.as_str(), "UPDATE" | "SHARE" | "NO" | "KEY") {
                        return Err(Rejection::new(tras!(
                            AGENT_MCP_READ_ONLY_QUERIES_CANT_LOCK_ROWS
                        )));
                    }
                }
            }
            if dialect == Dialect::Mysql && kw_s == "IN" && next.is_some_and(|n| n.is_word("SHARE"))
            {
                return Err(Rejection::new(tras!(AGENT_MCP_READ_ONLY_QUERIES_CANT_LOCK)));
            }
        }
        // Function calls: a name followed by `(`.
        if next.is_some_and(|n| n.is_punct("(")) && !(dialect == Dialect::Mysql && last_insert_id_read(stmt, i)) {
            if let Some(name) = t.name() {
                if let Some(why) = bad_function(dialect, &name) {
                    return Err(Rejection::new(tra!(
                        AGENT_MCP_NAME_ISNT_ALLOWED_WHY,
                        name,
                        why
                    )));
                }
            }
        }
        if t.is_punct(":=") {
            return Err(Rejection::new(tras!(
                AGENT_MCP_READ_ONLY_QUERIES_CANT_ASSIGN
            )));
        }
    }
    Ok(())
}

/// PostgreSQL catalogs holding password hashes or plain-text passwords (user mappings,
/// subscriptions' connection strings).
pub const PG_SECRET_RELATIONS: &[&str] = &[
    "pg_authid",
    "pg_shadow",
    "pg_user_mapping",
    "pg_user_mappings",
    "pg_subscription",
];

/// Catalogs with password hashes or stored passwords: refused whatever the account may read.
/// PostgreSQL: [`PG_SECRET_RELATIONS`]. MySQL: the whole `mysql` schema (`mysql.user`,
/// `*_master_info`, `servers`…) and `SHOW CREATE USER`.
pub fn secret_relation(dialect: Dialect, stmt: &[Token]) -> Option<Rejection> {
    let hint = tras!(AGENT_MCP_SYSTEM_TABLES_ABOUT_ACCOUNTS_PASSWORDS);
    match dialect {
        Dialect::Postgres => stmt
            .iter()
            .filter_map(Token::name)
            .find(|n| PG_SECRET_RELATIONS.contains(&n.as_str()))
            .map(|n| Rejection::new(tra!(AGENT_MCP_N_CANT_READ_HOLDS_ACCOUNT, n)).hint(hint)),
        Dialect::Mysql => {
            for (i, t) in stmt.iter().enumerate() {
                if t.name().as_deref() == Some("mysql")
                    && stmt.get(i + 1).is_some_and(|n| n.is_punct("."))
                {
                    return Some(
                        Rejection::new(tras!(AGENT_MCP_MYSQL_SYSTEM_DATABASE_CANT_READ)).hint(hint),
                    );
                }
                if t.is_word("SHOW")
                    && stmt.get(i + 1).is_some_and(|n| n.is_word("CREATE"))
                    && stmt.get(i + 2).is_some_and(|n| n.is_word("USER"))
                {
                    return Some(
                        Rejection::new(tras!(AGENT_MCP_SHOW_CREATE_USER_CANT_RUN)).hint(hint),
                    );
                }
            }
            None
        }
        Dialect::Sqlite => None,
    }
}

/// MySQL / MariaDB `SHOW` statements AI tools may run: structure, settings, counters and the
/// account's grants. Everything else is refused: `PROCESSLIST`, `ENGINE … STATUS`,
/// `BINLOG EVENTS`, `RELAYLOG EVENTS`, `PROFILES`, MariaDB's `SHOW EXPLAIN FOR` and
/// `SHOW ANALYZE FOR` show what other sessions run or wrote, values included.
const MYSQL_SHOW: &[&str] = &[
    "DATABASES", "SCHEMAS", "TABLES", "COLUMNS", "FIELDS", "INDEX", "INDEXES", "KEYS", "VARIABLES",
    "STATUS", "GRANTS", "WARNINGS", "ERRORS", "CHARSET", "COLLATION", "ENGINES", "PLUGINS",
    "TRIGGERS", "EVENTS", "PRIVILEGES",
];

/// Words that may stand between `SHOW` and what it shows (`SHOW FULL TABLES`,
/// `SHOW GLOBAL STATUS`, `SHOW STORAGE ENGINES`).
const MYSQL_SHOW_MODIFIERS: &[&str] = &["FULL", "EXTENDED", "GLOBAL", "SESSION", "LOCAL", "STORAGE"];

/// `SHOW CREATE …` for definitions. `SHOW CREATE USER` is refused with the account tables.
const MYSQL_SHOW_CREATE: &[&str] = &[
    "TABLE", "VIEW", "DATABASE", "SCHEMA", "PROCEDURE", "FUNCTION", "TRIGGER", "EVENT", "SEQUENCE",
];

/// MySQL / MariaDB: a `SHOW` that isn't on the list ([`MYSQL_SHOW`], `CHARACTER SET`,
/// `TABLE STATUS`, `PROCEDURE STATUS`, `FUNCTION STATUS`, `COUNT(*) WARNINGS`, the
/// `SHOW CREATE` kinds).
fn mysql_show(stmt: &[Token]) -> Option<Rejection> {
    let start = stmt.iter().position(|t| !t.is_punct("("))?;
    if !stmt[start].is_word("SHOW") {
        return None;
    }
    let mut i = start + 1;
    while stmt.get(i).is_some_and(|t| MYSQL_SHOW_MODIFIERS.iter().any(|m| t.is_word(m))) {
        i += 1;
    }
    let what = stmt.get(i).and_then(Token::keyword).unwrap_or_default();
    let next = stmt.get(i + 1).and_then(Token::keyword).unwrap_or_default();
    let allowed = match what.as_str() {
        "CHARACTER" => next == "SET",
        "TABLE" | "PROCEDURE" | "FUNCTION" => next == "STATUS",
        "CREATE" => MYSQL_SHOW_CREATE.contains(&next.as_str()),
        "COUNT" => {
            matches!(stmt.get(i + 1..i + 4), Some([a, b, c]) if a.is_punct("(") && b.is_punct("*") && c.is_punct(")"))
                && stmt.get(i + 4).is_some_and(|t| t.is_word("WARNINGS") || t.is_word("ERRORS"))
        }
        w => MYSQL_SHOW.contains(&w),
    };
    if allowed {
        return None;
    }
    // The whole name (`OPEN TABLES`, `ENGINE INNODB STATUS`), up to what it is about.
    let words: Vec<String> = stmt[start + 1..]
        .iter()
        .map_while(|t| t.keyword().filter(|k| !["FROM", "IN", "LIKE", "WHERE", "FOR", "LIMIT"].contains(&k.as_str())))
        .take(6)
        .collect();
    let shown = if words.is_empty() { "…".to_owned() } else { words.join(" ") };
    Some(
        Rejection::new(tra!(AGENT_MCP_SHOW_NOT_ON_LIST, what = shown))
            .hint(tras!(AGENT_MCP_SHOW_ON_LIST)),
    )
}

/// MySQL / MariaDB `performance_schema` tables AI tools may read, each with the text columns
/// they may see; its numbers, times and enums are always shown. A text column not listed is
/// hidden like a sensitive column (so one a later server version adds is hidden too), and
/// every other table is refused: `threads`, `processlist`, `events_statements_*`,
/// `prepared_statements_instances`, `data_locks` and the like hold other sessions' statement
/// text or the values they locked. `DIGEST_TEXT` is the statement with every value replaced
/// by `?`; `QUERY_SAMPLE_TEXT` (the statement as run) is not listed.
pub const MYSQL_PS_READABLE: &[(&str, &[&str])] = &[
    ("table_io_waits_summary_by_index_usage", &["object_type", "object_schema", "object_name", "index_name"]),
    ("table_io_waits_summary_by_table", &["object_type", "object_schema", "object_name"]),
    ("table_lock_waits_summary_by_table", &["object_type", "object_schema", "object_name"]),
    ("objects_summary_global_by_type", &["object_type", "object_schema", "object_name"]),
    ("events_statements_summary_by_digest", &["schema_name", "digest", "digest_text"]),
    ("events_statements_summary_global_by_event_name", &["event_name"]),
    ("events_waits_summary_global_by_event_name", &["event_name"]),
    ("file_summary_by_event_name", &["event_name"]),
    ("file_summary_by_instance", &["file_name", "event_name"]),
    ("memory_summary_global_by_event_name", &["event_name"]),
    ("global_status", &["variable_name", "variable_value"]),
    ("session_status", &["variable_name", "variable_value"]),
    ("global_variables", &["variable_name", "variable_value"]),
    ("session_variables", &["variable_name", "variable_value"]),
];

/// The `sys` views AI tools may read, like [`MYSQL_PS_READABLE`]. Their `query` columns are
/// built from `DIGEST_TEXT` (values replaced by `?`). Not listed: `processlist`, `session`,
/// `innodb_lock_waits`, `schema_table_lock_waits` and the like (the statements sessions are
/// running or waiting on).
pub const MYSQL_SYS_READABLE: &[(&str, &[&str])] = &[
    ("schema_unused_indexes", &["object_schema", "object_name", "index_name"]),
    (
        "schema_redundant_indexes",
        &[
            "table_schema", "table_name", "redundant_index_name", "redundant_index_columns",
            "dominant_index_name", "dominant_index_columns", "sql_drop_index",
        ],
    ),
    (
        "schema_index_statistics",
        &["table_schema", "table_name", "index_name", "select_latency", "insert_latency", "update_latency", "delete_latency"],
    ),
    ("x$schema_index_statistics", &["table_schema", "table_name", "index_name"]),
    (
        "schema_table_statistics",
        &[
            "table_schema", "table_name", "total_latency", "fetch_latency", "insert_latency", "update_latency",
            "delete_latency", "io_read", "io_read_latency", "io_write", "io_write_latency", "io_misc_latency",
        ],
    ),
    ("x$schema_table_statistics", &["table_schema", "table_name"]),
    ("schema_tables_with_full_table_scans", &["object_schema", "object_name", "latency"]),
    ("x$schema_tables_with_full_table_scans", &["object_schema", "object_name"]),
    ("schema_auto_increment_columns", &["table_schema", "table_name", "column_name", "data_type", "column_type"]),
    ("schema_object_overview", &["db", "object_type"]),
    (
        "statement_analysis",
        &[
            "query", "db", "full_scan", "total_latency", "max_latency", "avg_latency", "lock_latency", "cpu_latency",
            "max_controlled_memory", "max_total_memory", "digest",
        ],
    ),
    ("x$statement_analysis", &["query", "db", "full_scan", "digest"]),
    ("statements_with_full_table_scans", &["query", "db", "total_latency", "digest"]),
    ("x$statements_with_full_table_scans", &["query", "db", "digest"]),
    ("statements_with_errors_or_warnings", &["query", "db", "digest"]),
    ("x$statements_with_errors_or_warnings", &["query", "db", "digest"]),
    (
        "statements_with_runtimes_in_95th_percentile",
        &["query", "db", "full_scan", "total_latency", "max_latency", "avg_latency", "digest"],
    ),
    ("x$statements_with_runtimes_in_95th_percentile", &["query", "db", "full_scan", "digest"]),
    ("statements_with_sorting", &["query", "db", "total_latency", "digest"]),
    ("x$statements_with_sorting", &["query", "db", "digest"]),
    ("statements_with_temp_tables", &["query", "db", "total_latency", "digest"]),
    ("x$statements_with_temp_tables", &["query", "db", "digest"]),
    ("metrics", &["variable_name", "variable_value", "type", "enabled"]),
    ("version", &["sys_version", "mysql_version"]),
    ("memory_global_total", &["total_allocated"]),
    ("x$memory_global_total", &[]),
];

/// `sys` functions AI tools may call: formatting and version numbers. Not
/// `ps_thread_trx_info` / `ps_thread_stack` (statements of other threads) or the rest.
pub const MYSQL_SYS_FUNCTIONS: &[&str] = &[
    "format_bytes",
    "format_time",
    "format_path",
    "version_major",
    "version_minor",
    "version_patch",
    "quote_identifier",
    "extract_schema_from_file_name",
    "extract_table_from_file_name",
];

/// The text columns AI tools may see of a `performance_schema` / `sys` relation, `None` for
/// one not on the lists. `schema` and `name` in lower case.
pub fn mysql_system_readable(schema: &str, name: &str) -> Option<&'static [&'static str]> {
    let list = match schema {
        "performance_schema" => MYSQL_PS_READABLE,
        "sys" => MYSQL_SYS_READABLE,
        _ => return None,
    };
    list.iter().find(|(n, _)| *n == name).map(|(_, cols)| *cols)
}

/// `performance_schema.x` / `sys.x` in tokens (lower case): (schema, name, called as a function).
/// `x.sys.y` is a column, not a schema; `sys.` with no name after it comes back with an empty
/// name.
pub fn mysql_system_refs(stmt: &[Token]) -> Vec<(String, String, bool)> {
    let mut out = Vec::new();
    for (i, t) in stmt.iter().enumerate() {
        let Some(n) = t.name().filter(|n| n == "performance_schema" || n == "sys") else {
            continue;
        };
        if !stmt.get(i + 1).is_some_and(|d| d.is_punct(".")) {
            continue;
        }
        if i > 0 && stmt[i - 1].is_punct(".") {
            continue;
        }
        let obj = stmt.get(i + 2).and_then(Token::name).unwrap_or_default();
        let called = stmt.get(i + 3).is_some_and(|p| p.is_punct("("));
        out.push((n, obj, called));
    }
    out
}

/// MySQL / MariaDB: a `performance_schema` table or `sys` view / function that isn't on the
/// lists ([`MYSQL_PS_READABLE`], [`MYSQL_SYS_READABLE`], [`MYSQL_SYS_FUNCTIONS`]).
pub fn mysql_system_schema(stmt: &[Token]) -> Option<Rejection> {
    mysql_system_refs(stmt).into_iter().find_map(|(schema, obj, called)| {
        let ok = match (schema.as_str(), called) {
            ("sys", true) => MYSQL_SYS_FUNCTIONS.contains(&obj.as_str()),
            (_, true) => false,
            (s, false) => mysql_system_readable(s, &obj).is_some(),
        };
        (!ok).then(|| {
            Rejection::new(tra!(AGENT_MCP_SYSTEM_OBJECT_NOT_ON_LIST, schema = schema.clone(), name = obj))
                .hint(tras!(AGENT_MCP_SYSTEM_OBJECTS_ON_LIST))
        })
    })
}

/// PostgreSQL text settings AI tools may read, lower case, checked one by one on PostgreSQL 12
/// to 18: paths, locale, libraries, logging and client settings. Not listed, so refused:
/// `primary_conninfo`, `restore_command`, `archive_command`, `archive_cleanup_command`,
/// `recovery_end_command`, `ssl_passphrase_command` (a connection string or a command can hold a
/// password), and any text setting a later version adds, until it is looked at. Boolean,
/// number and enum settings can't hold a password and are always readable.
pub const PG_TEXT_SETTINGS: &[&str] = &[
    "application_name", "archive_library", "backtrace_functions", "bonjour_name", "client_encoding",
    "cluster_name", "config_file", "createrole_self_grant", "data_directory", "datestyle",
    "debug_io_direct", "default_table_access_method", "default_tablespace", "default_text_search_config",
    "dynamic_library_path", "event_source", "extension_control_path", "external_pid_file", "hba_file",
    "ident_file", "is_superuser", "jit_provider", "krb_server_keyfile", "lc_collate", "lc_ctype",
    "lc_messages", "lc_monetary", "lc_numeric", "lc_time", "listen_addresses", "local_preload_libraries",
    "log_connections", "log_destination", "log_directory", "log_filename", "log_line_prefix",
    "log_timezone", "oauth_validator_libraries", "output_plugin_libraries", "primary_slot_name",
    "promote_trigger_file", "recovery_target", "recovery_target_lsn", "recovery_target_name",
    "recovery_target_time", "recovery_target_timeline", "recovery_target_xid",
    "restrict_nonsystem_relation_kind", "role", "search_path", "server_encoding", "server_version",
    "session_authorization", "session_preload_libraries", "shared_preload_libraries", "ssl_ca_file",
    "ssl_cert_file", "ssl_ciphers", "ssl_crl_dir", "ssl_crl_file", "ssl_dh_params_file", "ssl_ecdh_curve",
    "ssl_groups", "ssl_key_file", "ssl_library", "ssl_tls13_ciphers", "stats_temp_directory",
    "synchronized_standby_slots", "synchronous_standby_names", "syslog_ident", "temp_tablespaces",
    "timezone", "timezone_abbreviations", "unix_socket_directories", "unix_socket_group",
    "wal_consistency_checking",
];

/// Extension settings (a dot in the name) AI tools may read. Every other dotted name is a
/// custom setting, where projects keep keys (`app.settings.jwt_secret`), readable by any
/// account: refused. (The server leaves custom settings out of `pg_settings` and `SHOW ALL`
/// until a library defines them; plpgsql's appear in every session that ran a plpgsql
/// function.)
pub const PG_EXTENSION_SETTINGS: &[&str] = &[
    "plpgsql.variable_conflict",
    "plpgsql.print_strict_params",
    "plpgsql.check_asserts",
    "plpgsql.extra_warnings",
    "plpgsql.extra_errors",
    "pg_stat_statements.max",
    "pg_stat_statements.track",
    "pg_stat_statements.track_utility",
    "pg_stat_statements.track_planning",
    "pg_stat_statements.save",
    "auto_explain.log_min_duration",
    "auto_explain.log_analyze",
    "auto_explain.log_buffers",
    "auto_explain.log_timing",
    "auto_explain.log_nested_statements",
    "auto_explain.sample_rate",
];

/// The settings a PostgreSQL statement reads by name, lower case: `SHOW name` (and
/// `SHOW TIME ZONE`, `SHOW TRANSACTION ISOLATION LEVEL`, `SHOW SESSION AUTHORIZATION`) and
/// `current_setting('name')`, also as a plan writes it (`current_setting('name'::text)`).
/// Refused when it can't be told which: `SHOW ALL`, or `current_setting()` of anything but a
/// plain string constant. `src` is the text `stmt` was lexed from.
pub fn pg_settings_read(src: &str, stmt: &[Token]) -> Result<Vec<String>, Rejection> {
    let mut out = Vec::new();
    let start = stmt.iter().position(|t| !t.is_punct("("));
    if let Some(s) = start.filter(|&s| stmt[s].is_word("SHOW")) {
        let w = |k: usize| stmt.get(s + k);
        let name = if w(1).is_some_and(|t| t.is_word("ALL")) {
            return Err(Rejection::new(tras!(AGENT_MCP_PG_SHOW_ALL)).hint(tras!(AGENT_MCP_PG_SHOW_ALL_HINT)));
        } else if w(1).is_some_and(|t| t.is_word("TIME")) && w(2).is_some_and(|t| t.is_word("ZONE")) {
            "timezone".to_owned()
        } else if w(1).is_some_and(|t| t.is_word("TRANSACTION")) {
            "transaction_isolation".to_owned()
        } else if w(1).is_some_and(|t| t.is_word("SESSION")) && w(2).is_some_and(|t| t.is_word("AUTHORIZATION")) {
            "session_authorization".to_owned()
        } else {
            let mut parts = Vec::new();
            let mut k = 1;
            while let Some(n) = w(k).and_then(Token::name) {
                parts.push(n);
                if w(k + 1).is_some_and(|t| t.is_punct(".")) {
                    k += 2;
                } else {
                    break;
                }
            }
            parts.join(".")
        };
        out.push(name);
    }
    let not_constant = || Rejection::new(tras!(AGENT_MCP_PG_SETTING_NOT_CONSTANT));
    for (i, t) in stmt.iter().enumerate() {
        if t.name().as_deref() != Some("current_setting") || !stmt.get(i + 1).is_some_and(|p| p.is_punct("(")) {
            continue;
        }
        let Some(arg) = stmt.get(i + 2).filter(|a| matches!(a.tok, Tok::Str)) else {
            return Err(not_constant());
        };
        let mut after = i + 3;
        if stmt.get(after).is_some_and(|p| p.is_punct("::")) && stmt.get(after + 1).is_some_and(|n| n.is_word("text")) {
            after += 2;
        }
        if !stmt.get(after).is_some_and(|p| p.is_punct(")") || p.is_punct(",")) {
            return Err(not_constant());
        }
        let raw = src.get(arg.start..arg.end).unwrap_or_default();
        let inner = raw.strip_prefix('\'').and_then(|r| r.strip_suffix('\'')).unwrap_or_default();
        if inner.is_empty() || !inner.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.') {
            return Err(not_constant());
        }
        out.push(inner.to_ascii_lowercase());
    }
    Ok(out)
}

/// The functions `pg_get_functiondef()` is asked about in a PostgreSQL plan expression, one entry
/// per call: the oid when the argument is a constant (the planner writes a constant
/// `'name'::regproc`, `'f(int)'::regprocedure` or number as `'16391'::oid`), `None` when it
/// isn't (`pg_get_functiondef(p.oid)` over `pg_proc`).
pub fn pg_functiondef_args(src: &str, toks: &[Token]) -> Vec<Option<String>> {
    let mut out = Vec::new();
    for (i, t) in toks.iter().enumerate() {
        if t.name().as_deref() != Some("pg_get_functiondef") || !toks.get(i + 1).is_some_and(|p| p.is_punct("(")) {
            continue;
        }
        let digits = |raw: &str| Some(raw.to_owned()).filter(|r| !r.is_empty() && r.len() <= 10 && r.chars().all(|c| c.is_ascii_digit()));
        let arg = toks.get(i + 2).and_then(|a| {
            let raw = src.get(a.start..a.end).unwrap_or_default();
            match a.tok {
                Tok::Str if toks.get(i + 3).is_some_and(|p| p.is_punct("::"))
                    && toks.get(i + 4).is_some_and(|n| n.is_word("oid"))
                    && toks.get(i + 5).is_some_and(|p| p.is_punct(")")) =>
                {
                    digits(raw.strip_prefix('\'').and_then(|r| r.strip_suffix('\'')).unwrap_or_default())
                }
                _ if toks.get(i + 3).is_some_and(|p| p.is_punct(")")) => digits(raw),
                _ => None,
            }
        });
        out.push(arg);
    }
    out
}

/// A custom setting (a dot in its name, not on [`PG_EXTENSION_SETTINGS`]).
pub fn pg_custom_setting(name: &str) -> bool {
    name.contains('.') && !PG_EXTENSION_SETTINGS.contains(&name)
}

/// PostgreSQL extensions that keep other sessions' statements, their plans or the constants in
/// them: pg_stat_monitor, pg_qualstats, pg_store_plans. Every view and function of theirs
/// starts with the extension's name ([`pg_statement_extension`]).
pub const PG_STATEMENT_EXTENSIONS: &[&str] = &["pg_stat_monitor", "pg_qualstats", "pg_store_plans"];

/// A view or function of one of [`PG_STATEMENT_EXTENSIONS`], by its name (lower case):
/// `pg_stat_monitor`, `pg_qualstats_pretty`, `pg_store_plans_textplan()`…
pub fn pg_statement_extension(name: &str) -> bool {
    PG_STATEMENT_EXTENSIONS.iter().any(|e| name.starts_with(e))
}

/// PostgreSQL functions that return other sessions' statement text (or a backend's prepared
/// statements and cursors, another client's behind a transaction pool). Called by name they
/// are refused; the views over them (`pg_stat_activity`, `pg_stat_statements`,
/// `pg_prepared_statements`, `pg_cursors`, `pg_backend_memory_contexts`) can be read with the
/// text column hidden.
pub const PG_SESSION_TEXT_FUNCTIONS: &[&str] = &[
    "pg_stat_get_activity",
    "pg_stat_get_backend_activity",
    "pg_stat_statements",
    "pg_prepared_statement",
    "pg_cursor",
    "pg_get_backend_memory_contexts",
];

/// Tables DBCubby makes while restoring a backup (MySQL: real tables for a moment, with a
/// copy of the rows): never for agents, whatever the access mode or the account's grants.
pub const INTERNAL_PREFIX: &str = "__dbc_";

pub fn internal_relation(stmt: &[Token]) -> Option<Rejection> {
    stmt.iter()
        .filter_map(Token::name)
        .find(|n| n.to_ascii_lowercase().starts_with(INTERNAL_PREFIX))
        .map(|n| Rejection::new(tra!(AGENT_MCP_N_INTERNAL_RESTORE_TABLE, n)))
}

/// Names called as functions (`name(`), lower case, without duplicates.
pub fn called_functions(tokens: &[Token]) -> Vec<String> {
    let mut v: Vec<String> = tokens
        .windows(2)
        .filter(|w| w[1].is_punct("("))
        .filter_map(|w| match &w[0].tok {
            Tok::Word(_) | Tok::Quoted(_) => w[0].name(),
            _ => None,
        })
        .collect();
    v.sort();
    v.dedup();
    v
}

/// Whether `name` is refused as a function in `dialect` (side effects, runs SQL, reads files).
pub fn refused_function(dialect: Dialect, name: &str) -> Option<&'static str> {
    bad_function(dialect, name)
}

fn check_sqlite_pragma(stmt: &[Token]) -> Result<(), Rejection> {
    // PRAGMA [schema.]name [(arg)] — never `= value`.
    let mut i = 1;
    let mut name = stmt.get(i).and_then(Token::name).unwrap_or_default();
    if stmt.get(i + 1).is_some_and(|t| t.is_punct(".")) {
        i += 2;
        name = stmt.get(i).and_then(Token::name).unwrap_or_default();
    }
    if !SQLITE_READ_PRAGMAS.contains(&name.as_str()) {
        return Err(
            Rejection::new(tra!(AGENT_MCP_PRAGMA_NAME_ISNT_ALLOWED, name))
                .hint(tras!(AGENT_MCP_ONLY_PRAGMAS_READ_INFORMATION_CAN)),
        );
    }
    if stmt.iter().any(|t| t.is_punct("=")) {
        return Err(Rejection::new(tras!(AGENT_MCP_PRAGMA_CANT_SET_VALUES)));
    }
    Ok(())
}

/// Statement kinds an approved write may be.
pub fn check_write(dialect: Dialect, src: &str) -> Result<Checked, Rejection> {
    if let Some(c) = src.chars().find(|c| suspicious_char(*c)) {
        return Err(Rejection::new(tra!(
            AGENT_MCP_STATEMENT_HAS_INVISIBLE_SPECIAL_CHARACTER,
            code = format!("{:04X}", c as u32)
        )));
    }
    let tokens = lex(src, dialect, Backslash::Literal)?;
    let alt = match dialect {
        Dialect::Sqlite => None,
        _ => Some(lex(src, dialect, Backslash::Escapes)?),
    };
    if dialect == Dialect::Mysql {
        mysql_same_every_reading(src)?;
        mysql_names(src)?;
    }
    for t in std::iter::once(&tokens).chain(alt.as_ref()) {
        if statements(t).len() != 1 {
            return Err(
                Rejection::new(tras!(AGENT_MCP_ONLY_ONE_WRITE_STATEMENT_CAN))
                    .hint(tras!(AGENT_MCP_SPLIT_INTO_SEVERAL_REQUEST_WRITE)),
            );
        }
    }
    let stmt = statements(&tokens)[0];
    let first = first_keyword(stmt).unwrap_or_default();
    const TX: &[&str] = &[
        "BEGIN",
        "START",
        "COMMIT",
        "ROLLBACK",
        "SAVEPOINT",
        "RELEASE",
        "END",
        "ABORT",
    ];
    if TX.contains(&first.as_str()) {
        return Err(Rejection::new(tras!(
            AGENT_MCP_TRANSACTIONS_CANT_CONTROLLED_AGENT_ONCE
        )));
    }
    if first.is_empty() {
        return Err(Rejection::new(tras!(AGENT_MCP_NO_STATEMENT)));
    }
    for t in std::iter::once(&tokens).chain(alt.as_ref()) {
        if let Some(r) = statements(t).first().and_then(|s| internal_relation(s)) {
            return Err(r);
        }
    }
    let start = stmt.first().map(|t| t.start).unwrap_or(0);
    let end = stmt.last().map(|t| t.end).unwrap_or(0);
    Ok(Checked {
        sql: src[start..end].to_owned(),
        first,
        tokens: stmt.to_vec(),
    })
}

/// PostgreSQL: what in an agent write keeps state in the session past its transaction —
/// meaningless behind a transaction pool and left on a backend other clients get next.
/// `None` when nothing does. `src` is the text `stmt` was lexed from.
/// The agent also refuses every DECLARE (a cursor isn't something it needs); the rest is
/// [`pg_keeps_session_state`], shared with the query editor and "Run SQL File".
pub fn pg_session_state(src: &str, stmt: &[Token]) -> Option<String> {
    if first_keyword(stmt).as_deref() == Some("DECLARE") {
        return Some("DECLARE".to_owned());
    }
    pg_keeps_session_state(src, stmt)
}

/// PostgreSQL: what in one statement keeps state in the session past its transaction.
/// Read from tokens, so strings and comments don't count and
/// functions count only when called:
/// - `SET` without `LOCAL` / `TRANSACTION` / `CONSTRAINTS`, `RESET`, `DISCARD`, `LISTEN`,
///   `UNLISTEN`, `PREPARE`, `DEALLOCATE`, `LOAD`, `DECLARE … WITH HOLD`;
/// - a temporary table, view or sequence (`CREATE TEMP …` unless `ON COMMIT DROP`,
///   `SELECT … INTO TEMP`);
/// - a call of a session-level advisory lock function, of `set_config` whose third argument
///   isn't the literal `true`, of `dblink_connect`;
/// - inside a `DO` block, any of these as one of its statements, in a called function, or in
///   a string it runs (`EXECUTE 'SET …'`).
///
/// A function body being created (`CREATE FUNCTION … AS $$ … $$`) is only stored, and isn't
/// looked into. Known limitation: a user's own function that takes a session-level lock
/// inside can't be seen from its call.
pub fn pg_keeps_session_state(src: &str, stmt: &[Token]) -> Option<String> {
    let first = first_keyword(stmt)?;
    if let Some(w) = session_head(stmt) {
        return Some(w);
    }
    if let Some(w) = session_parts(stmt) {
        return Some(w);
    }
    if first == "DO" {
        for t in stmt.iter().filter(|t| t.tok == Tok::Str) {
            if let Some(w) = body_session_state(string_content(&src[t.start..t.end]), 0) {
                return Some(w);
            }
        }
    }
    None
}

/// A statement's head: `SET …`, `RESET`… `None` when it is none of these.
fn session_head(stmt: &[Token]) -> Option<String> {
    let first = first_keyword(stmt)?;
    let second = stmt.iter().skip_while(|t| t.is_punct("(")).nth(1).and_then(Token::keyword);
    match first.as_str() {
        "SET" if !matches!(second.as_deref(), Some("LOCAL" | "TRANSACTION" | "CONSTRAINTS")) => {
            Some(first)
        }
        "RESET" | "LISTEN" | "UNLISTEN" | "PREPARE" | "DEALLOCATE" | "DISCARD" | "LOAD" => {
            Some(first)
        }
        "DECLARE"
            if stmt
                .windows(2)
                .any(|w| w[0].is_word("WITH") && w[1].is_word("HOLD")) =>
        {
            Some("DECLARE … WITH HOLD".to_owned())
        }
        _ => None,
    }
}

/// Anywhere in a statement: a temporary object, a session function call.
fn session_parts(stmt: &[Token]) -> Option<String> {
    let on_commit_drop = stmt
        .windows(3)
        .any(|w| w[0].is_word("ON") && w[1].is_word("COMMIT") && w[2].is_word("DROP"));
    for w in stmt.windows(2) {
        if let [a, b] = w {
            if (b.is_word("TEMP") || b.is_word("TEMPORARY"))
                && (a.is_word("INTO")
                    || ((a.is_word("CREATE")
                        || a.is_word("REPLACE")
                        || a.is_word("GLOBAL")
                        || a.is_word("LOCAL"))
                        && !on_commit_drop))
            {
                return Some("TEMPORARY".to_owned());
            }
        }
    }
    for (i, t) in stmt.iter().enumerate() {
        if !stmt.get(i + 1).is_some_and(|n| n.is_punct("(")) {
            continue;
        }
        let Some(f) = (match &t.tok {
            Tok::Word(_) | Tok::Quoted(_) => t.name(),
            _ => None,
        }) else {
            continue;
        };
        let advisory = f.starts_with("pg_advisory") || f.starts_with("pg_try_advisory");
        if (advisory && !f.contains("xact"))
            || f == "dblink_connect"
            || f == "dblink_connect_u"
            || (f == "set_config" && !local_set_config(&stmt[i + 1..]))
        {
            return Some(f);
        }
    }
    None
}

/// `set_config(name, value, true)`: the third argument is the literal `true` (or
/// `is_local => true`). `args` starts at the `(`.
fn local_set_config(args: &[Token]) -> bool {
    let mut depth = 0usize;
    let mut parts: Vec<Vec<&Token>> = vec![Vec::new()];
    for t in args {
        if t.is_punct("(") {
            depth += 1;
            if depth == 1 {
                continue;
            }
        } else if t.is_punct(")") {
            depth = depth.saturating_sub(1);
            if depth == 0 {
                break;
            }
        } else if depth == 1 && t.is_punct(",") {
            parts.push(Vec::new());
            continue;
        }
        if let Some(p) = parts.last_mut() {
            p.push(t);
        }
    }
    if parts.len() != 3 {
        return false;
    }
    let third = &parts[2];
    let named = |n: usize| {
        third.len() == n && third[0].is_word("is_local") && third[n - 1].is_word("TRUE")
    };
    match third.len() {
        1 => third[0].is_word("TRUE"),
        // is_local => true, read as one `=>` or as `=` `>`.
        3 => named(3) && third[1].is_punct("=>"),
        4 => named(4) && third[1].is_punct("=") && third[2].is_punct(">"),
        _ => false,
    }
}

/// The text inside a string literal: `$tag$…$tag$`, `'…'` (with `''`), `E'…'`.
fn string_content(lit: &str) -> std::borrow::Cow<'_, str> {
    if let Some(rest) = lit.strip_prefix('$') {
        if let Some(e) = rest.find('$') {
            let tag = &lit[..e + 2];
            if lit.len() >= tag.len() * 2 && lit.ends_with(tag) {
                return lit[tag.len()..lit.len() - tag.len()].into();
            }
        }
        return lit.into();
    }
    let l = lit.trim_start_matches(['E', 'e']);
    if l.len() >= 2 && l.starts_with('\'') && l.ends_with('\'') {
        return l[1..l.len() - 1].replace("''", "'").into();
    }
    lit.into()
}

/// What [`pg_keeps_session_state`] gives for dynamic SQL it can't read: `EXECUTE` of anything
/// other than one string literal (a concatenation, a variable, `format(…)`), or strings run
/// inside strings deeper than it looks. Not seeing what it runs,
/// it can't say the session is left clean, so the statement is refused like one that isn't.
pub const DYNAMIC_SQL: &str = "EXECUTE …";

/// How deep strings run by strings (`EXECUTE '… EXECUTE ''…'' …'`, a DO inside one) are
/// read; deeper is [`DYNAMIC_SQL`].
const MAX_DEPTH: usize = 4;

/// The body of a DO block (PL/pgSQL), or a string it runs: any statement in it that keeps
/// session state, any session function called, and the same inside the strings it
/// `EXECUTE`s and in the bodies of DO blocks those run. One pass over the tokens (third
/// review r3-1: looking ahead to the next `;` from every block word was quadratic).
fn body_session_state(body: std::borrow::Cow<'_, str>, depth: usize) -> Option<String> {
    if depth > MAX_DEPTH {
        return Some(DYNAMIC_SQL.to_owned());
    }
    let lenient = Leniency { hints: false, open_quotes: true, versioned: false };
    let Ok(toks) = lex_with(&body, Dialect::Postgres, Backslash::Literal, lenient) else {
        return Some(DYNAMIC_SQL.to_owned());
    };
    // Where each statement ends: the next `;` after each token, computed backwards once.
    let mut next_semi = vec![toks.len(); toks.len() + 1];
    for i in (0..toks.len()).rev() {
        next_semi[i] = if toks[i].tok == Tok::Semi { i } else { next_semi[i + 1] };
    }
    let boundary = |i: usize| {
        i == 0
            || toks[i - 1].tok == Tok::Semi
            || ["BEGIN", "THEN", "ELSE", "LOOP", "EXCEPTION"]
                .iter()
                .any(|k| toks[i - 1].is_word(k))
    };
    for i in 0..toks.len() {
        if boundary(i) {
            let st = &toks[i..next_semi[i]];
            if !first_keyword(st).is_some_and(|f| f == "DECLARE") {
                if let Some(w) = session_head(st) {
                    return Some(w);
                }
            }
        }
    }
    if let Some(w) = session_parts(&toks) {
        return Some(w);
    }
    // Strings it runs. `EXECUTE` in PL/pgSQL takes an expression up to `INTO` / `USING` /
    // the `LOOP` of `FOR … IN EXECUTE` / `;`: one string literal is read like a body, anything
    // else is dynamic SQL. `EXECUTE FUNCTION` (triggers) and `GRANT EXECUTE ON` aren't it.
    // A `DO` run from a string has its own body strings, read the same way.
    let mut do_stmt_until = None;
    let mut i = 0;
    while i < toks.len() {
        let t = &toks[i];
        if do_stmt_until.is_some_and(|end| i >= end) {
            do_stmt_until = None;
        }
        if boundary(i) && t.is_word("DO") {
            do_stmt_until = Some(next_semi[i]);
        } else if do_stmt_until.is_some() && t.tok == Tok::Str {
            if let Some(w) = body_session_state(string_content(&body[t.start..t.end]), depth + 1) {
                return Some(w);
            }
        } else if t.is_word("EXECUTE")
            && !toks.get(i + 1).is_some_and(|n| {
                ["FUNCTION", "PROCEDURE", "ON"].iter().any(|k| n.is_word(k)) || n.is_punct(",")
            })
            && !toks.get(i.wrapping_sub(1)).is_some_and(|p| p.is_punct(","))
        {
            let end = toks[i + 1..next_semi[i]]
                .iter()
                .position(|n| ["INTO", "USING", "LOOP"].iter().any(|k| n.is_word(k)))
                .map_or(next_semi[i], |p| i + 1 + p);
            match &toks[i + 1..end] {
                [s] if s.tok == Tok::Str => {
                    let inner = string_content(&body[s.start..s.end]);
                    if let Some(w) = body_session_state(inner, depth + 1) {
                        return Some(w);
                    }
                }
                _ => return Some(DYNAMIC_SQL.to_owned()),
            }
            i = end;
            continue;
        }
        i += 1;
    }
    None
}

/// Whether a write statement only changes rows (so it can be tried and rolled back): DDL in
/// MySQL commits by itself.
pub fn is_dml(first: &str) -> bool {
    matches!(
        first,
        "INSERT" | "UPDATE" | "DELETE" | "MERGE" | "REPLACE" | "WITH" | "UPSERT"
    )
}

/// Whether a write may be tried in a transaction and rolled back for the approval window's
/// estimate: plain DML (DDL commits by itself in MySQL, and nothing outside rows may run
/// before the owner says yes) with no side-effect function anywhere.
pub fn dry_run_ok(dialect: Dialect, c: &Checked) -> bool {
    if !matches!(
        c.first.as_str(),
        "INSERT" | "UPDATE" | "DELETE" | "MERGE" | "WITH"
    ) {
        return false;
    }
    if dialect == Dialect::Mysql && c.first == "WITH" {
        return false;
    }
    for t in &c.tokens {
        if let Some(k) = t.keyword() {
            // COPY … PROGRAM, INTO OUTFILE, CALL / DO blocks.
            if matches!(
                k.as_str(),
                "OUTFILE" | "DUMPFILE" | "PROGRAM" | "CALL" | "DO" | "COPY" | "LOAD" | "ATTACH"
            ) {
                return false;
            }
        }
    }
    if dialect == Dialect::Mysql && mysql_sequence_syntax(&c.tokens).is_some() {
        return false;
    }
    dry_run_refused_function(dialect, &c.tokens).is_none()
}

/// What in a write moves a sequence (`NEXTVAL()`, `NEXT VALUE FOR`…), for saying why there is no
/// dry run: a rollback doesn't undo it, so trying the write would change the database even if
/// the owner then rejects it.
pub fn dry_run_sequence(dialect: Dialect, tokens: &[Token]) -> Option<String> {
    let called = tokens.iter().enumerate().find_map(|(i, t)| {
        let name = t.name()?;
        if !tokens.get(i + 1).is_some_and(|n| n.is_punct("(")) {
            return None;
        }
        match dialect {
            Dialect::Mysql if MYSQL_SEQUENCE_FUNCTIONS.contains(&name.as_str()) => Some(format!("{}()", name.to_ascii_uppercase())),
            Dialect::Postgres if matches!(name.as_str(), "nextval" | "setval") => Some(format!("{name}()")),
            _ => None,
        }
    });
    match dialect {
        Dialect::Mysql => called.or_else(|| mysql_sequence_syntax(tokens).map(str::to_owned)),
        _ => called,
    }
}

/// The first called function `dry_run_ok` refuses (locks, sleeps, files: not undone by the
/// rollback), for saying why there is no dry run.
pub fn dry_run_refused_function(dialect: Dialect, tokens: &[Token]) -> Option<String> {
    tokens.iter().enumerate().find_map(|(i, t)| {
        let name = t.name()?;
        (tokens.get(i + 1).is_some_and(|n| n.is_punct("(")) && bad_function(dialect, &name).is_some()).then_some(name)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use Dialect::*;

    /// MySQL and MariaDB read a word that starts with a digit or `$` as a name unless it is a
    /// number to the server's own lexer (checked on MySQL 5.7 and 8.4, MariaDB 10.11 and 11.8).
    /// In 1.18.0 and earlier `2fa_secret` was one number token and `$token` a `$` and `token`, so
    /// the rules for sensitive columns never saw those names. PostgreSQL and SQLite read as before.
    #[test]
    fn mysql_names_may_start_with_digits_or_dollar() {
        let kinds = |d: Dialect, src: &str| {
            lex(src, d, Backslash::Escapes)
                .unwrap()
                .iter()
                .map(|t| {
                    let text = &src[t.start..t.end];
                    match &t.tok {
                        Tok::Word(_) => format!("w:{text}"),
                        Tok::Number => format!("n:{text}"),
                        Tok::Punct(_) => text.to_owned(),
                        _ => format!("?:{text}"),
                    }
                })
                .collect::<Vec<_>>()
                .join(" ")
        };
        let my = |src: &str| kinds(Mysql, src);
        // Names.
        for name in ["2fa_secret", "$token", "1e", "1ex", "1x", "1_000", "0x", "0b", "0xZZ", "0x1Fz", "0b012", "0X1F", "0B01", "x$", "$", "1é"] {
            assert_eq!(my(name), format!("w:{name}"), "{name}");
        }
        // Numbers, and a number followed by an alias.
        for num in ["1", "10", "1.5", "1.", ".5", "1e5", "1E5", "1e+5", "1e-5", "1.5e3", ".5e1", "0x1F", "0xabcdef", "0b01", "0e5"] {
            assert_eq!(my(num), format!("n:{num}"), "{num}");
        }
        assert_eq!(my("1e5x"), "n:1e5 w:x");
        assert_eq!(my("1e5e"), "n:1e5 w:e");
        assert_eq!(my("1.x"), "n:1. w:x");
        assert_eq!(my("1.5x"), "n:1.5 w:x");
        assert_eq!(my(".5x"), "n:.5 w:x");
        assert_eq!(my("1e+x"), "w:1e + w:x");
        // `1.e` is a syntax error to the server; the number ends before the `e`.
        assert_eq!(my("1.e"), "n:1. w:e");
        // After `name.` comes a name.
        assert_eq!(my("t.1e5"), "w:t . w:1e5");
        assert_eq!(my("t.5"), "w:t . w:5");
        assert_eq!(my("db.t.1"), "w:db . w:t . w:1");
        assert_eq!(my("t.$token"), "w:t . w:$token");
        assert_eq!(my("1d.email"), "w:1d . w:email");
        assert_eq!(my("`t`.2fa_secret"), "?:`t` . w:2fa_secret");
        assert_eq!(my("t. 5"), "w:t . n:5");
        assert_eq!(my("1.5.5"), "n:1.5 n:.5");
        // What people write keeps reading the same.
        assert_eq!(my("LIMIT 10"), "w:LIMIT n:10");
        assert_eq!(my("INTERVAL 1 DAY"), "w:INTERVAL n:1 w:DAY");
        assert_eq!(my("t1.id"), "w:t1 . w:id");
        assert_eq!(my("x*1.0-2"), "w:x * n:1.0 - n:2");
        assert_eq!(my("ROUND(x,2)"), "w:ROUND ( w:x , n:2 )");
        assert_eq!(my("1+1"), "n:1 + n:1");
        assert_eq!(my("DATE '2024-01-01'"), "w:DATE ?:'2024-01-01'");
        assert_eq!(my("X'1F'"), "w:X ?:'1F'");
        // PostgreSQL and SQLite: as before.
        assert_eq!(kinds(Postgres, "2fa_secret"), "n:2fa_secret");
        assert_eq!(kinds(Sqlite, "2fa_secret"), "n:2fa_secret");
        assert_eq!(kinds(Postgres, "t.5"), "w:t n:.5");
        // The rules see the names.
        let marked = |sql: &str| {
            let toks = lex(sql, Mysql, Backslash::Escapes).unwrap();
            toks.iter().filter_map(Token::name).collect::<Vec<_>>()
        };
        assert!(marked("SELECT CONCAT(2fa_secret) FROM t").contains(&"2fa_secret".to_owned()));
        assert!(marked("SELECT CONCAT($token) FROM t").contains(&"$token".to_owned()));
        assert!(marked("SELECT 1 FROM (SELECT * FROM users) 1d WHERE 1d.email LIKE 'a%'").contains(&"email".to_owned()));
        assert!(check_read(Mysql, "SELECT id FROM t LIMIT 10").is_ok());
        assert!(check_read(Mysql, "SELECT 1.5, 1e3, 0x1F, X'1F', b'01', 0b01, DATE '2024-01-01', NOW() - INTERVAL 1 DAY").is_ok());
        // The backup taken before a change reads the same tokens: it backs up `$log` (1.18.0 took
        // it for `log`) and `1log` (1.18.0 couldn't read the statement).
        use crate::backup::scope::analyze;
        let names = |sql: &str| analyze(crate::drivers::DbKind::Mysql, sql).targets.into_iter().map(|t| t.name).collect::<Vec<_>>();
        assert_eq!(names("DELETE FROM $log WHERE id = 1"), ["$log"]);
        assert_eq!(names("UPDATE 1log SET id = 2 WHERE id = 1"), ["1log"]);
    }

    /// S6: `/*!…*/` opened only where asked (the backup's reading); the agent's checks still
    /// refuse it.
    #[test]
    fn versioned_comments_only_when_asked_s6() {
        let words = |src: &str| {
            let lenient = Leniency { versioned: true, ..Default::default() };
            lex_with(src, Mysql, Backslash::Escapes, lenient).map(|t| t.iter().map(|t| src[t.start..t.end].to_owned()).collect::<Vec<_>>())
        };
        assert_eq!(words("/*!40101 SET NAMES utf8mb4 */;").unwrap(), ["SET", "NAMES", "utf8mb4", ";"]);
        assert_eq!(words("/*M!100100 DELETE*/ x").unwrap(), ["DELETE", "x"]);
        assert!(words("/*!40101 SET /* c */ x */").is_err());
        assert!(words("/*!40101 SET x").is_err());
        assert!(lex("/*!40101 SET NAMES utf8mb4 */", Mysql, Backslash::Escapes).is_err());
        assert!(check_read(Mysql, "SELECT 1 /*!; DELETE FROM t */").is_err());
    }

    /// A problem since 1.7.0: a statement whose tokens differ between MySQL's quote
    /// readings is refused for reads and writes; ordinary quoting is not.
    #[test]
    fn double_quote_hint_and_dry_run_reason() {
        // `\"` inside a double-quoted string is refused like `\'`; the hint says how to
        // write it.
        let r = check_read(Mysql, r#"SELECT "say \"hi\"" AS s"#).unwrap_err();
        let hint = r.hint.clone().unwrap_or_default();
        assert!(hint.contains("\"\"") && hint.contains("'it''s'"), "{r:?}");
        assert!(check_write(Mysql, r#"UPDATE t SET note = "say \"hi\"" WHERE id = 1"#).is_err());
        // Both rewrites the hint names are accepted.
        assert!(check_read(Mysql, r#"SELECT "say ""hi""" AS s"#).is_ok());
        assert!(check_read(Mysql, r#"SELECT 'say "hi"' AS s"#).is_ok());
        // The function that stops the dry run is named (it is not DDL).
        let c = check_write(Mysql, "DELETE FROM t WHERE GET_LOCK('k', 0) = 1").unwrap();
        assert!(!dry_run_ok(Mysql, &c));
        assert_eq!(dry_run_refused_function(Mysql, &c.tokens).as_deref(), Some("get_lock"));
        let c = check_write(Mysql, "DELETE FROM t WHERE note = 'get_lock(1)'").unwrap();
        assert!(dry_run_ok(Mysql, &c));
        assert_eq!(dry_run_refused_function(Mysql, &c.tokens), None);
        let c = check_write(Postgres, "DELETE FROM t WHERE pg_advisory_lock(1) IS NULL").unwrap();
        assert_eq!(dry_run_refused_function(Postgres, &c.tokens).as_deref(), Some("pg_advisory_lock"));
        // DDL keeps its own reason.
        let c = check_write(Mysql, "ALTER TABLE t ADD COLUMN x int").unwrap();
        assert!(!dry_run_ok(Mysql, &c));
        assert_eq!(dry_run_refused_function(Mysql, &c.tokens), None);
    }

    #[test]
    fn n114_mysql_readings_must_agree() {
        let differ = [
            r"SELECT 'a\'' AS s, g() AS z -- '",
            r"SELECT 'a\'' , GET_LOCK('k', 0) -- '",
            r"DELETE FROM t WHERE CAST(id AS CHAR) = 'a\'' OR f() = 0 -- '",
            r"UPDATE t SET note = 'z\' , note = (SELECT @v := 42) -- ' WHERE id = 1",
            // Code only with ANSI_QUOTES (single quotes escape, double ones don't).
            r#"SELECT '\'' AS a, "\" , GET_LOCK('k',0) AS z, "x" -- ""#,
        ];
        for sql in differ {
            let r = mysql_same_every_reading(sql);
            assert!(r.is_err(), "{sql}");
            if sql.starts_with("SELECT") {
                assert!(check_read(Mysql, sql).is_err(), "read {sql}");
            } else {
                assert!(check_write(Mysql, sql).is_err(), "write {sql}");
            }
        }
        let same = [
            r"SELECT 'call fn() later' AS s",
            r"SELECT 'a\\b' AS s, 'it''s' AS t",
            r#"SELECT "x" AS s, 'say \"hi\"' AS t, "it's" AS u"#,
            r"SELECT '%\_%' AS s, `we'ird` AS t",
            r"SELECT 1 -- it\'s a comment",
        ];
        for sql in same {
            assert!(mysql_same_every_reading(sql).is_ok(), "{sql}");
            assert!(check_read(Mysql, sql).is_ok(), "read {sql}");
        }
        for sql in [
            r"DELETE FROM r WHERE note = 'call fn() later'",
            r"UPDATE r SET note = 'a\\b' WHERE id = 1",
            r"DELETE FROM r WHERE note = 'r114_fnm() later'",
        ] {
            assert!(check_write(Mysql, sql).is_ok(), "write {sql}");
        }
        // Known (older) limitation: `'it\'s'` stays refused as a string left open.
        assert!(check_read(Mysql, r"SELECT 'it\'s' AS s").is_err());
        // PostgreSQL / SQLite are not affected.
        assert!(check_read(Sqlite, r"SELECT 'a\' AS s").is_ok());
    }

    fn ok(d: Dialect, sql: &str) {
        if let Err(e) = check_read(d, sql) {
            panic!("{d:?} should accept {sql:?}: {e}");
        }
    }

    fn no(d: Dialect, sql: &str) {
        assert!(check_read(d, sql).is_err(), "{d:?} should reject {sql:?}");
    }

    /// What an AI tool may read: [`check_read`] and [`check_agent_read`].
    fn agent_ok(d: Dialect, sql: &str) {
        if let Err(e) = check_read(d, sql).and_then(|_| check_agent_read(d, sql)) {
            panic!("{d:?} should let AI tools read {sql:?}: {e}");
        }
    }

    fn agent_no(d: Dialect, sql: &str) {
        assert!(
            check_read(d, sql).and_then(|_| check_agent_read(d, sql)).is_err(),
            "{d:?} should refuse AI tools {sql:?}"
        );
    }

    #[test]
    fn mysql_names_with_letters_read_as_ascii() {
        // MySQL takes U+0130 for `i` and the Kelvin sign for `k`, MariaDB also U+0131 and U+017F.
        for sql in [
            "SELECT CONCAT(ema\u{130}l) AS x FROM users",
            "SELECT u.`ema\u{130}l` FROM users u",
            "SELECT \"ema\u{130}l\" FROM users",
            "SELECT id FROM users WHERE ema\u{130}l LIKE 't%'",
            "SELECT id FROM users ORDER BY ema\u{130}l",
            "SELECT CONCAT(pa\u{17f}\u{17f}word) AS x FROM users",
            "SELECT CONCAT(ema\u{131}l) AS x FROM users",
            "SELECT CONCAT(api_\u{212a}ey) AS x FROM users",
            "SELECT email AS \u{130}d FROM users",
            "SELECT id FROM us\u{130}rs",
            "SELECT id FROM sh\u{130}p.users",
            "SELECT @var\u{130}",
            "SELECT stra\u{df}e FROM t",
            "SELECT \u{fb01}eld FROM t",
        ] {
            let r = check_read(Dialect::Mysql, sql).expect_err(sql);
            assert!(r.message.contains("U+"), "{sql}: {r}");
            assert!(check_write(Dialect::Mysql, &format!("DELETE FROM t WHERE id IN ({sql})")).is_err(), "{sql}");
        }
        let r = check_read(Dialect::Mysql, "SELECT CONCAT(ema\u{130}l) FROM users").unwrap_err();
        assert!(r.message.contains("U+0130") && r.message.contains('\u{130}'), "{r}");
        assert!(check_write(Dialect::Mysql, "UPDATE users SET ema\u{130}l = 'x' WHERE id = 1").is_err());
        // Other scripts, accents, full-width letters, and what is in strings and comments.
        for sql in [
            "SELECT 姓名, `电话号码` FROM 用户",
            "SELECT 名前 FROM ユーザー",
            "SELECT café, Ölstand, ñandú FROM t",
            "SELECT ｅｍａｉｌ FROM t",
            "SELECT 'ema\u{130}l' AS x FROM t",
            "SELECT 1 FROM t -- ema\u{130}l",
            "SELECT 1 FROM t /* \u{212a} */",
        ] {
            check_read(Dialect::Mysql, sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
        }
        assert!(check_write(Dialect::Mysql, "UPDATE 用户 SET 姓名 = 'İ' WHERE id = 1").is_ok());
        // PostgreSQL and SQLite only fold ASCII letters.
        assert!(check_read(Dialect::Postgres, "SELECT ema\u{130}l FROM users").is_ok());
        assert!(check_read(Dialect::Sqlite, "SELECT ema\u{130}l FROM users").is_ok());
        let letters = ['\u{130}', '\u{131}', '\u{17f}', '\u{212a}', '\u{df}', '\u{fb01}'];
        assert!(letters.iter().all(|c| read_as_ascii(*c)));
        assert!(!['é', 'ä', '中', 'ｅ', 'Ω', 'ǅ', 'a'].iter().any(|c| read_as_ascii(*c)));
    }

    #[test]
    fn plain_reads_pass() {
        for d in [Postgres, Mysql, Sqlite] {
            ok(d, "SELECT 1");
            ok(d, "select * from t where a = 'x' order by b limit 10;");
            ok(d, "WITH x AS (SELECT 1 AS a) SELECT a FROM x");
            ok(d, "(SELECT 1) UNION (SELECT 2)");
            ok(d, "SELECT 'DELETE FROM t; DROP TABLE x' AS s");
            ok(d, "SELECT 1 -- DELETE FROM t\n");
            ok(d, "/* UPDATE t SET a = 1 */ SELECT 1");
            ok(d, "SELECT count(*) FROM orders WHERE note LIKE '%update%'");
        }
        ok(Postgres, "SELECT $$ DROP TABLE x $$");
        ok(Postgres, "EXPLAIN SELECT * FROM t");
        ok(Postgres, "EXPLAIN (ANALYZE, BUFFERS) SELECT * FROM t");
        ok(Postgres, "SHOW search_path");
        ok(Postgres, "TABLE users");
        ok(Postgres, "SELECT now()::date, '{1,2}'::int[]");
        ok(Postgres, "SELECT \"select\" FROM \"t\"");
        ok(Mysql, "SHOW CREATE TABLE t");
        ok(Mysql, "DESCRIBE t");
        ok(Mysql, "SELECT `x` FROM `db`.`t`");
        ok(Mysql, "SELECT @@version");
        ok(
            Mysql,
            "SELECT REPLACE(name, 'a', 'b'), TRUNCATE(price, 1), comment, start FROM t",
        );
        ok(Sqlite, "PRAGMA table_info(users)");
        ok(Sqlite, "PRAGMA main.index_list('users')");
        ok(Sqlite, "SELECT [a b] FROM t");
        ok(Postgres, "SELECT 名字 FROM 用户");
    }

    #[test]
    fn writes_are_rejected() {
        for d in [Postgres, Mysql, Sqlite] {
            no(d, "DELETE FROM t");
            no(d, "delete from t");
            no(d, "DeLeTe FROM t");
            no(d, "UPDATE t SET a = 1");
            no(d, "INSERT INTO t VALUES (1)");
            no(d, "DROP TABLE t");
            no(d, "CREATE TABLE x (a int)");
            no(d, "ALTER TABLE t ADD COLUMN b int");
            no(d, "/* hi */ DELETE FROM t");
            no(d, "-- SELECT\nDELETE FROM t");
            no(d, "SELECT 1; DELETE FROM t");
            no(d, "SELECT 1;DELETE FROM t;");
            no(d, "BEGIN");
            no(d, "");
            no(d, "  ;  ");
        }
        // Data-modifying CTE.
        no(
            Postgres,
            "WITH x AS (DELETE FROM t RETURNING *) SELECT * FROM x",
        );
        no(
            Postgres,
            "WITH x AS (UPDATE t SET a=1 RETURNING a) SELECT 1",
        );
        no(Postgres, "SELECT * INTO newt FROM t");
        no(Postgres, "COPY t TO '/tmp/x'");
        no(Postgres, "CALL p()");
        no(Postgres, "DO $$ BEGIN DELETE FROM t; END $$");
        no(Postgres, "LOCK TABLE t");
        no(Postgres, "SELECT * FROM t FOR UPDATE");
        no(Postgres, "SELECT * FROM t FOR SHARE");
        no(Postgres, "SELECT * FROM t FOR NO KEY UPDATE");
        no(Postgres, "SET statement_timeout = 0");
        no(Postgres, "VACUUM t");
        no(Mysql, "SELECT * FROM t INTO OUTFILE '/tmp/x'");
        no(Mysql, "SELECT * FROM t INTO DUMPFILE '/tmp/x'");
        no(Mysql, "SELECT a INTO @x FROM t");
        no(Mysql, "SELECT * FROM t LOCK IN SHARE MODE");
        no(Mysql, "SELECT * FROM t FOR UPDATE");
        no(Mysql, "HANDLER t OPEN");
        no(Mysql, "CALL p()");
        no(Mysql, "DO SLEEP(1)");
        no(Mysql, "REPLACE INTO t VALUES (1)");
        no(Mysql, "SELECT @a := 1");
        no(Sqlite, "ATTACH 'x.db' AS x");
        no(Sqlite, "PRAGMA writable_schema = 1");
        no(Sqlite, "PRAGMA user_version = 3");
        no(Sqlite, "PRAGMA journal_mode = WAL");
        no(Sqlite, "VACUUM");
        no(Sqlite, "REPLACE INTO t VALUES (1)");
    }

    #[test]
    fn side_effect_functions_are_rejected() {
        for f in [
            "pg_terminate_backend(1)",
            "pg_cancel_backend(1)",
            "pg_reload_conf()",
            "set_config('a','b',false)",
            "lo_import('/etc/passwd')",
            "lo_export(1,'/tmp/x')",
            "lo_unlink(1)",
            "dblink('x','select 1')",
            "dblink_exec('x','drop table t')",
            "pg_read_file('/etc/passwd')",
            "pg_read_binary_file('x')",
            "pg_ls_dir('.')",
            "pg_sleep(10)",
            "nextval('s')",
            "pg_advisory_lock(1)",
            "query_to_xml('select pg_terminate_backend(1)', true, true, '')",
        ] {
            no(Postgres, &format!("SELECT {f}"));
            no(Postgres, &format!("SELECT pg_catalog.{f}"));
            no(Postgres, &format!("SELECT * FROM {f}"));
        }
        no(Postgres, "SELECT pg_catalog.\"pg_terminate_backend\"(1)");
        no(Postgres, "SELECT PG_TERMINATE_BACKEND(1)");
        no(Postgres, "SELECT pg_terminate_backend /* x */ (1)");
        no(Postgres, "SELECT U&\"\\0070g_terminate_backend\"(1)");
        for f in [
            "LOAD_FILE('/etc/passwd')",
            "SLEEP(5)",
            "BENCHMARK(1000000, md5('a'))",
            "GET_LOCK('a', 10)",
            "release_lock('a')",
        ] {
            no(Mysql, &format!("SELECT {f}"));
        }
        no(Mysql, "SELECT `sleep`(1)");
        no(Sqlite, "SELECT load_extension('x')");
        no(Sqlite, "SELECT writefile('/tmp/x', 'y')");
    }

    #[test]
    fn hiding_tricks_are_seen() {
        // MySQL executable comments run their content.
        no(Mysql, "SELECT 1 /*!50000 , SLEEP(5) */");
        no(Mysql, "SELECT 1 /*M! , SLEEP(5) */");
        // MySQL `--` needs a blank: here it is minus minus, and the rest is code.
        no(Mysql, "SELECT 1 --1\n; DELETE FROM t");
        // A backslash in a MySQL string: with escapes one string, without two statements.
        no(Mysql, r"SELECT 'a\' ; DELETE FROM t; -- '");
        // PostgreSQL with standard_conforming_strings off reads the same way.
        no(Postgres, r"SELECT 'a\' ; DELETE FROM t; -- '");
        // Nested comments in PostgreSQL.
        ok(Postgres, "SELECT 1 /* a /* b */ DELETE */");
        // Zero-width space and other invisible characters.
        no(Postgres, "SELECT 1;\u{200b}DELETE FROM t");
        no(Postgres, "SEL\u{200b}ECT 1");
        no(Mysql, "SELECT\u{3000}1");
        no(Sqlite, "SELECT 1\u{202e}");
        // Unterminated things.
        no(Postgres, "SELECT 'abc");
        no(Postgres, "SELECT 1 /* x");
        no(Postgres, "SELECT $a$ x");
        // E'' strings take backslashes in any setting.
        ok(Postgres, r"SELECT E'it\'s'");
        // Statement after a comment ending at the line end.
        no(Postgres, "SELECT 1 -- x\n; DROP TABLE t");
        // Mixed case and odd spacing.
        no(Postgres, "WiTh x As (dElEtE FrOm t ReTuRnInG 1) sElEcT 1");
    }

    #[test]
    fn write_check() {
        assert!(check_write(Postgres, "UPDATE t SET a = 1 WHERE id = 2").is_ok());
        assert!(check_write(Postgres, "UPDATE t SET a = 1; DELETE FROM t").is_err());
        assert!(check_write(Postgres, "BEGIN").is_err());
        assert!(check_write(Mysql, "COMMIT").is_err());
        assert!(check_write(Postgres, "DELETE FROM t WHERE a = '\u{200b}'").is_err());
        assert_eq!(
            check_write(Mysql, " INSERT INTO t VALUES (1); ")
                .unwrap()
                .sql,
            "INSERT INTO t VALUES (1)"
        );
        assert!(is_dml("UPDATE"));
        assert!(!is_dml("ALTER"));
    }

    #[test]
    fn accepted_text_starts_at_the_first_token() {
        let c = check_read(Postgres, "/* note */  SELECT 1 ;  ").unwrap();
        assert_eq!(c.sql, "SELECT 1");
        assert_eq!(c.first, "SELECT");
    }

    #[test]
    fn bypasses_are_refused() {
        // Functions that run SQL from a string, or dump whole tables.
        for q in [
            "SELECT * FROM ts_stat('SELECT to_tsvector(pg_terminate_backend(1)::text)')",
            "SELECT ts_rewrite('a'::tsquery, 'SELECT ''a''::tsquery, to_tsquery(''b'')')",
            "SELECT table_to_xml('s.users', true, false, '')",
            "SELECT schema_to_xml('s', true, false, '')",
            "SELECT database_to_xml(true, false, '') IS NOT NULL",
            "SELECT query_to_xml('select 1', true, false, '')",
            "SELECT * FROM crosstab('select 1')",
            "SELECT * FROM pg_ls_logicalsnapdir()",
            // Password hashes and stored passwords (I4).
            "SELECT rolname, rolpassword FROM pg_authid",
            "SELECT * FROM pg_catalog.pg_shadow",
            "SELECT umoptions FROM pg_user_mapping",
            "SELECT subconninfo FROM pg_subscription",
        ] {
            no(Postgres, q);
        }
        for q in [
            "SELECT user, authentication_string FROM mysql.user",
            "SELECT * FROM `mysql`.`slave_master_info`",
            "SHOW CREATE USER root",
            // Optimizer hints override the timeout (minor 2).
            "SELECT /*+ MAX_EXECUTION_TIME(100000) */ COUNT(*) FROM t",
            "SELECT /*+ SET_VAR(sql_mode='') */ 1",
        ] {
            no(Mysql, q);
        }
        ok(Postgres, "SELECT rolname FROM pg_roles");
        ok(Mysql, "SHOW GRANTS");
        ok(Mysql, "SELECT /* a comment */ 1");
    }

    /// MariaDB sequences: `NEXTVAL()`, `SETVAL()`, `NEXT VALUE FOR s` and, under
    /// `sql_mode=ORACLE`, `s.nextval` change the sequence, and a rollback doesn't undo that. A
    /// read refuses them; a write that uses them is not dry-run (the owner's "reject" must leave
    /// the database as it was).
    #[test]
    fn extensions_that_keep_statements_are_refused_by_name() {
        for sql in [
            "SELECT query, calls FROM pg_stat_monitor",
            "SELECT bucket, query FROM public.pg_stat_monitor ORDER BY total_exec_time DESC",
            "SELECT * FROM pg_stat_monitor_internal(true)",
            "SELECT pg_stat_monitor_version()",
            "SELECT * FROM pg_stat_monitor_errors",
            "SELECT * FROM pg_qualstats",
            "SELECT * FROM pg_qualstats_pretty",
            "SELECT * FROM pg_qualstats_all",
            "SELECT pg_qualstats_example_query(123)",
            "SELECT * FROM pg_qualstats_example_queries()",
            "SELECT * FROM pg_qualstats_index_advisor()",
            "SELECT queryid, plan FROM pg_store_plans",
            "SELECT pg_store_plans_textplan(plan) FROM pg_store_plans",
            "SELECT * FROM \"PG_STORE_PLANS\"",
            "WITH m AS (SELECT * FROM pg_stat_monitor) SELECT count(*) FROM m",
        ] {
            agent_no(Postgres, sql);
        }
        // pg_stat_statements stays readable (its text column hidden).
        agent_ok(Postgres, "SELECT queryid, calls, mean_exec_time FROM pg_stat_statements ORDER BY mean_exec_time DESC LIMIT 10");
        assert!(pg_statement_extension("pg_qualstats_indexes_ddl"));
        assert!(!pg_statement_extension("pg_stat_statements"));
        assert!(!pg_statement_extension("pg_stat_activity"));
    }

    #[test]
    fn function_definitions_asked_about_by_constant_or_not() {
        let args = |e: &str| pg_functiondef_args(e, &lex(e, Postgres, Backslash::Literal).unwrap());
        assert_eq!(args("pg_get_functiondef('870'::oid)"), [Some("870".to_owned())]);
        assert_eq!(args("(pg_get_functiondef('1299'::oid))"), [Some("1299".to_owned())]);
        assert_eq!(args("pg_get_functiondef(1234)"), [Some("1234".to_owned())]);
        assert_eq!(args("pg_catalog.pg_get_functiondef('1'::oid) || pg_get_functiondef(oid)"), [Some("1".to_owned()), None]);
        for e in [
            "pg_get_functiondef(oid)",
            "pg_get_functiondef(p.oid)",
            "pg_get_functiondef((SELECT max(oid) FROM pg_proc))",
            "pg_get_functiondef(('870'::oid))",
            "pg_get_functiondef('870'::regproc)",
            "pg_get_functiondef('99999999999'::oid)",
            "pg_get_functiondef('870 '::oid)",
        ] {
            assert_eq!(args(e), [None], "{e}");
        }
        assert!(args("pg_get_function_arguments('870'::oid)").is_empty());
    }

    #[test]
    fn settings_are_read_by_constant_name_only() {
        // (The lexer already refuses some spellings, such as U&'…'.)
        let names = |sql: &str| lex(sql, Postgres, Backslash::Literal).and_then(|toks| pg_settings_read(sql, &toks));
        assert_eq!(names("SHOW search_path").unwrap(), ["search_path"]);
        assert_eq!(names("show TIME ZONE").unwrap(), ["timezone"]);
        assert_eq!(names("SHOW TRANSACTION ISOLATION LEVEL").unwrap(), ["transaction_isolation"]);
        assert_eq!(names("SHOW app.settings.jwt_secret").unwrap(), ["app.settings.jwt_secret"]);
        assert_eq!(names("SHOW \"primary_conninfo\"").unwrap(), ["primary_conninfo"]);
        assert_eq!(
            names("SELECT current_setting('Work_Mem'), pg_catalog.current_setting('TimeZone', true)").unwrap(),
            ["work_mem", "timezone"]
        );
        // As a plan writes it.
        assert_eq!(names("current_setting('primary_conninfo'::text)").unwrap(), ["primary_conninfo"]);
        assert!(names("SELECT name FROM pg_settings").unwrap().is_empty());
        // Which setting is read must be plain to see.
        for sql in [
            "SHOW ALL",
            "SELECT current_setting(name) FROM pg_settings",
            "SELECT current_setting('app.' || 'settings.jwt_secret')",
            "SELECT current_setting(E'primary\\x5fconninfo')",
            "SELECT current_setting(U&'primary\\005fconninfo')",
            "SELECT current_setting($$primary_conninfo$$)",
            "SELECT current_setting(('work_mem'))",
            "SELECT current_setting(lower('PRIMARY_CONNINFO'))",
            "SELECT current_setting('work mem')",
            "SELECT \"current_setting\"(s) FROM (VALUES ('primary_conninfo')) v(s)",
        ] {
            assert!(names(sql).is_err(), "{sql}");
        }
        // AI tools: no custom setting (where projects keep keys), no SHOW ALL, not the settings
        // file nor the function behind pg_settings; the type of a core setting is checked
        // against the server.
        for sql in [
            "SHOW app.settings.jwt_secret",
            "SHOW request.jwt.claims",
            "SELECT current_setting('app.settings.jwt_secret', true)",
            "SELECT current_setting('APP.SETTINGS.JWT_SECRET')",
            "SHOW ALL",
            "SELECT current_setting(name) FROM pg_settings",
            "SELECT * FROM pg_show_all_settings()",
            "SELECT * FROM pg_catalog.pg_show_all_file_settings()",
            "SELECT * FROM pg_file_settings",
            "SELECT name FROM pg_catalog.\"pg_file_settings\"",
        ] {
            agent_no(Postgres, sql);
        }
        for sql in [
            "SHOW search_path",
            "SHOW work_mem",
            "SHOW TimeZone",
            "SHOW primary_conninfo",
            "SHOW pg_stat_statements.max",
            "SHOW plpgsql.extra_warnings",
            "SELECT current_setting('work_mem')",
            "SELECT current_setting('server_version_num')::int",
            "SELECT name, setting FROM pg_settings",
            "SELECT name, vartype FROM pg_settings WHERE name LIKE 'log%'",
        ] {
            agent_ok(Postgres, sql);
        }
        assert!(pg_custom_setting("app.settings.jwt_secret"));
        assert!(!pg_custom_setting("pg_stat_statements.max"));
        assert!(!pg_custom_setting("work_mem"));
    }

    /// `LAST_INSERT_ID()` reads the session's own last AUTO_INCREMENT value; with an argument
    /// it sets it.
    #[test]
    fn last_insert_id_without_an_argument_is_read() {
        for sql in ["SELECT LAST_INSERT_ID()", "SELECT last_insert_id ( ) AS id", "SELECT id FROM t WHERE id = LAST_INSERT_ID()"] {
            agent_ok(Mysql, sql);
            assert_eq!(mariadb_refused_call(&lex(sql, Mysql, Backslash::Escapes).unwrap()), None, "{sql}");
        }
        for sql in ["SELECT LAST_INSERT_ID(5)", "SELECT LAST_INSERT_ID(id) FROM t", "SELECT `last_insert_id`()"] {
            agent_no(Mysql, sql);
        }
        for sql in ["SELECT LAST_INSERT_ID(5)", "SELECT `last_insert_id`()"] {
            assert!(mariadb_refused_call(&lex(sql, Mysql, Backslash::Escapes).unwrap()).is_some(), "{sql}");
        }
    }

    /// A `SHOW` or system relation off the lists is refused as such, the whole name written out
    /// (not only its first word, and not with a reason that may not hold).
    #[test]
    fn refusals_off_the_lists_name_the_whole_thing() {
        let why = |sql: &str| {
            let e = check_read(Mysql, sql).and_then(|_| check_agent_read(Mysql, sql)).expect_err(sql);
            e.to_string()
        };
        for (sql, name) in [
            ("SHOW OPEN TABLES FROM db LIKE 't%'", "SHOW OPEN TABLES"),
            ("SHOW MASTER STATUS", "SHOW MASTER STATUS"),
            ("SHOW BINARY LOG STATUS", "SHOW BINARY LOG STATUS"),
            ("SHOW ENGINE INNODB STATUS", "SHOW ENGINE INNODB STATUS"),
            ("SHOW FULL PROCESSLIST", "SHOW FULL PROCESSLIST"),
            ("SHOW SLAVE STATUS FOR CHANNEL 'c'", "SHOW SLAVE STATUS"),
            ("SHOW BINLOG EVENTS IN 'f'", "SHOW BINLOG EVENTS"),
            ("SELECT * FROM sys.host_summary", "sys.host_summary"),
            ("SELECT * FROM performance_schema.threads", "performance_schema.threads"),
        ] {
            let w = why(sql);
            assert!(w.contains(name), "{sql}: {w}");
            assert!(w.contains("名单") || w.contains("list"), "{sql}: {w}");
            assert!(!w.contains("别的会话") && !w.contains("other sessions"), "{sql}: {w}");
        }
    }

    #[test]
    fn other_sessions_statements_are_not_on_the_lists() {
        // MySQL / MariaDB: `SHOW` only from its list, no `FOR CONNECTION`, and
        // performance_schema / sys only what is listed, however it is written.
        for sql in [
            "SHOW PROCESSLIST",
            "SHOW FULL PROCESSLIST",
            "show full processlist",
            "SHOW ENGINE INNODB STATUS",
            "SHOW ENGINE INNODB MUTEX",
            "SHOW BINLOG EVENTS",
            "SHOW RELAYLOG EVENTS",
            "SHOW PROFILE",
            "SHOW PROFILES",
            "SHOW MASTER STATUS",
            "SHOW SLAVE STATUS",
            "SHOW REPLICA STATUS",
            "SHOW BINARY LOG STATUS",
            "SHOW EXPLAIN FOR 5",
            "SHOW ANALYZE FOR 5",
            "SHOW OPEN TABLES",
            "SHOW PROCEDURE CODE p",
            "SHOW USER_STATISTICS",
            "SHOW COUNT(*) PROCESSLIST",
            "SHOW",
            "EXPLAIN FOR CONNECTION 5",
            "EXPLAIN FORMAT=JSON FOR CONNECTION 5",
            "DESC FOR CONNECTION 5",
            "DESCRIBE FORMAT=TREE FOR CONNECTION 5",
            "SELECT * FROM performance_schema.threads",
            "SELECT SQL_TEXT FROM `performance_schema`.`events_statements_history`",
            "SELECT * FROM PERFORMANCE_SCHEMA.THREADS",
            "SELECT * FROM performance_schema . threads",
            "SELECT * FROM performance_schema /* x */ . processlist",
            "SELECT LOCK_DATA FROM performance_schema.data_locks",
            "SELECT * FROM performance_schema.prepared_statements_instances",
            "SELECT * FROM t JOIN performance_schema.events_statements_current c ON 1 = 1",
            "SELECT (SELECT SQL_TEXT FROM performance_schema.events_statements_current LIMIT 1)",
            "SHOW COLUMNS FROM performance_schema.threads",
            "SELECT * FROM sys.processlist",
            "SELECT * FROM sys.x$processlist",
            "SELECT last_statement FROM sys.session",
            "SELECT * FROM `sys`.`innodb_lock_waits`",
            "SELECT * FROM sys.schema_table_lock_waits",
            "SELECT sys.ps_thread_trx_info(1)",
            "SELECT sys.ps_thread_stack(1, FALSE)",
            "SELECT sys.format_statement('x')",
            "SELECT performance_schema.f()",
            "SELECT sys.* FROM t sys",
        ] {
            agent_no(Mysql, sql);
        }
        // What people write for structure, settings and statistics still works.
        for sql in [
            "SHOW TABLES",
            "SHOW FULL TABLES FROM db",
            "SHOW TABLES LIKE 'user%'",
            "SHOW DATABASES",
            "SHOW SCHEMAS",
            "SHOW COLUMNS FROM t",
            "SHOW FULL COLUMNS FROM t",
            "SHOW EXTENDED FULL COLUMNS FROM t",
            "SHOW FIELDS FROM t FROM db",
            "SHOW INDEX FROM t",
            "SHOW INDEXES FROM t",
            "SHOW KEYS FROM t",
            "SHOW EXTENDED INDEX FROM t",
            "SHOW CREATE TABLE t",
            "SHOW CREATE VIEW v",
            "SHOW CREATE DATABASE d",
            "SHOW CREATE SCHEMA d",
            "SHOW CREATE PROCEDURE p",
            "SHOW CREATE FUNCTION f",
            "SHOW CREATE TRIGGER tr",
            "SHOW CREATE EVENT e",
            "SHOW CREATE SEQUENCE s",
            "SHOW TABLE STATUS",
            "SHOW TABLE STATUS LIKE 't'",
            "SHOW VARIABLES LIKE 'max_connections'",
            "SHOW GLOBAL VARIABLES",
            "SHOW SESSION STATUS",
            "SHOW LOCAL STATUS",
            "SHOW STATUS WHERE Variable_name = 'Uptime'",
            "SHOW GRANTS",
            "SHOW GRANTS FOR CURRENT_USER",
            "SHOW WARNINGS",
            "SHOW WARNINGS LIMIT 5",
            "SHOW ERRORS",
            "SHOW COUNT(*) WARNINGS",
            "SHOW COUNT(*) ERRORS",
            "SHOW CHARACTER SET",
            "SHOW CHARSET",
            "SHOW COLLATION LIKE 'utf8mb4%'",
            "SHOW ENGINES",
            "SHOW STORAGE ENGINES",
            "SHOW PLUGINS",
            "SHOW TRIGGERS",
            "SHOW EVENTS",
            "SHOW PROCEDURE STATUS WHERE Db = 'x'",
            "SHOW FUNCTION STATUS",
            "SHOW PRIVILEGES",
            "SHOW TABLES FROM performance_schema",
            "SHOW TABLES FROM sys",
            "DESCRIBE t",
            "DESC t",
            "EXPLAIN t",
            "EXPLAIN SELECT 1",
            "EXPLAIN FORMAT=JSON SELECT * FROM t",
            "SELECT * FROM performance_schema.table_io_waits_summary_by_index_usage WHERE OBJECT_SCHEMA = 'x'",
            "SELECT DIGEST_TEXT FROM `performance_schema`.`events_statements_summary_by_digest`",
            "SELECT VARIABLE_VALUE FROM performance_schema.global_status WHERE VARIABLE_NAME = 'Uptime'",
            "SELECT * FROM sys.schema_unused_indexes",
            "SELECT * FROM sys.x$statement_analysis",
            "SELECT * FROM SYS.VERSION",
            "SELECT sys.format_bytes(1024)",
            "SELECT t.sys, sys FROM t",
            "SELECT * FROM mydb.sys_log",
            "SELECT `connection`, c.connection FROM t c",
        ] {
            agent_ok(Mysql, sql);
        }
        // PostgreSQL: the functions behind the statement-text views can't be called by name;
        // the views themselves can be read (their text column is hidden when the query runs).
        for sql in [
            "SELECT * FROM pg_stat_get_activity(NULL)",
            "SELECT pg_catalog.pg_stat_get_backend_activity(1)",
            "SELECT * FROM pg_stat_statements(true)",
            "SELECT * FROM pg_prepared_statement()",
            "SELECT * FROM pg_cursor()",
            "SELECT * FROM pg_get_backend_memory_contexts()",
        ] {
            agent_no(Postgres, sql);
        }
        for sql in [
            "SELECT * FROM pg_stat_activity",
            "SELECT query, calls FROM pg_stat_statements",
            "SELECT * FROM pg_prepared_statements",
            "SELECT * FROM pg_cursors",
            "SELECT pg_stat_get_backend_idset()",
            "SHOW search_path",
        ] {
            agent_ok(Postgres, sql);
        }
        // 问答 shows these to its owner (never to the AI): the shared check still takes them.
        ok(Mysql, "SHOW FULL PROCESSLIST");
        ok(Mysql, "SELECT SQL_TEXT FROM performance_schema.events_statements_history");
        ok(Postgres, "SELECT pg_stat_get_backend_activity(s) FROM pg_stat_get_backend_idset() s");
    }

    #[test]
    fn sequences_are_not_read_nor_dry_run() {
        for sql in [
            "SELECT NEXTVAL(s)",
            "SELECT nextval(s) AS n FROM dual",
            "SELECT SETVAL(s, 100)",
            "SELECT LASTVAL(s)",
            "SELECT NEXT VALUE FOR s",
            "SELECT next   value  for db.s AS n",
            "SELECT s.nextval",
            "SELECT db.s.NEXTVAL FROM dual",
            "SELECT s.`nextval`",
            "SELECT id FROM t WHERE id = (SELECT NEXT VALUE FOR s)",
        ] {
            no(Mysql, sql);
        }
        // What people write around sequences and ordinary words stays readable.
        for sql in [
            "SELECT PREVIOUS VALUE FOR s",
            "SELECT * FROM s",
            "SELECT next_not_cached_value, increment FROM s",
            "SELECT `next`, `value` FROM t",
            "SELECT t.next_value, t.nextval_at FROM t",
            "SELECT 'NEXT VALUE FOR s' AS note",
            "SELECT id FROM t WHERE note = 'nextval(s)'",
        ] {
            ok(Mysql, sql);
        }
        let refused = |sql: &str| {
            let c = check_write(Mysql, sql).unwrap();
            assert!(!dry_run_ok(Mysql, &c), "dry run allowed for {sql}");
            dry_run_sequence(Mysql, &c.tokens)
        };
        assert_eq!(refused("UPDATE t SET v = NEXTVAL(s) WHERE id = 1").as_deref(), Some("NEXTVAL()"));
        assert_eq!(refused("UPDATE t SET v = 1 WHERE id = SETVAL(s, 9223372036854775000)").as_deref(), Some("SETVAL()"));
        assert_eq!(refused("INSERT INTO t VALUES (NEXT VALUE FOR s, 2)").as_deref(), Some("NEXT VALUE FOR"));
        assert_eq!(refused("DELETE FROM t WHERE id = (SELECT SETVAL(s, 5))").as_deref(), Some("SETVAL()"));
        assert_eq!(refused("UPDATE t SET v = s.nextval WHERE id = 1").as_deref(), Some(".nextval"));
        for sql in [
            "UPDATE t SET v = PREVIOUS VALUE FOR s WHERE id = 1",
            "UPDATE t SET note = 'NEXT VALUE FOR s' WHERE id = 1",
            "UPDATE t SET next_value = 1 WHERE id = 1",
        ] {
            let c = check_write(Mysql, sql).unwrap();
            assert!(dry_run_ok(Mysql, &c), "{sql}");
            assert_eq!(dry_run_sequence(Mysql, &c.tokens), None, "{sql}");
        }
        // PostgreSQL's own sequence functions were already refused; they now say "sequence".
        let c = check_write(Postgres, "UPDATE t SET v = nextval('s') WHERE id = 1").unwrap();
        assert!(!dry_run_ok(Postgres, &c));
        assert_eq!(dry_run_sequence(Postgres, &c.tokens).as_deref(), Some("nextval()"));
    }

    /// A dry run goes past a trigger body or a view definition only when every call in it is a
    /// built-in function of that server without effects a rollback doesn't undo. A stored
    /// function this login can't see is not listed anywhere it may read, so a name off the
    /// list, or one written the ways that reach a stored function of the same name (with a
    /// database, in quotes, a space-sensitive name apart from its `(`), stops it. What triggers
    /// usually do doesn't.
    #[test]
    fn dry_runs_go_past_listed_builtins_only() {
        for list in [MYSQL_FUNCTIONS, MARIADB_NOT_FOR_DRY_RUN, MYSQL_SPACE_SENSITIVE, MARIADB_SPACE_SENSITIVE, BODY_NOT_CALLS] {
            assert!(list.windows(2).all(|w| w[0] < w[1]), "sorted, no duplicates");
        }
        // Nothing the refused list holds is on a list of built-ins a dry run goes past.
        for f in MYSQL_FUNCTIONS.iter().chain(MARIADB_FUNCTIONS.iter().filter(|f| MARIADB_NOT_FOR_DRY_RUN.binary_search(f).is_err())) {
            assert!(refused_function(Mysql, f).is_none(), "{f}");
        }
        // Locks, waits, files and sequences: refused, so never gone past.
        for f in [
            "get_lock",
            "release_lock",
            "release_all_locks",
            "is_free_lock",
            "is_used_lock",
            "sleep",
            "benchmark",
            "load_file",
            "master_pos_wait",
            "source_pos_wait",
            "master_gtid_wait",
            "wait_for_executed_gtid_set",
            "wait_until_sql_thread_after_gtids",
            "wsrep_sync_wait_upto_gtid",
            "nextval",
            "setval",
            "lastval",
        ] {
            assert!(refused_function(Mysql, f).is_some(), "{f}");
            for (mariadb, v) in [(false, (8, 4, 13)), (false, (5, 7, 44)), (true, (11, 8, 10))] {
                assert!(!dry_run_builtin(f, mariadb, v), "{f}");
            }
        }
        for (f, _) in MYSQL_FUNCTIONS_SINCE.iter().chain(MYSQL_FUNCTIONS_UNTIL) {
            assert!(MYSQL_FUNCTIONS.binary_search(f).is_ok(), "{f}");
        }
        for (f, _) in MARIADB_FUNCTIONS_SINCE {
            assert!(MARIADB_FUNCTIONS.binary_search(f).is_ok(), "{f}");
        }
        let call = |src: &str, mariadb: bool, v: (u32, u32, u32)| {
            let readings = mysql_readings(src).unwrap();
            readings.iter().find_map(|t| dry_run_call(t, mariadb, v))
        };
        let unknown = |s: &str| Some(DryRunCall::Unknown(s.to_owned()));
        let refused = |s: &str| Some(DryRunCall::Refused(s.to_owned()));
        let servers = [(false, (5, 7, 44)), (false, (8, 0, 46)), (false, (8, 4, 13)), (false, (9, 7, 4)), (true, (10, 6, 28)), (true, (10, 11, 20)), (true, (11, 8, 10)), (true, (13, 1, 2))];
        for (mariadb, v) in servers {
            for ok in [
                "SET NEW.updated_at = NOW()",
                "SET NEW.updated_at = CURRENT_TIMESTAMP(6), NEW.d = CURDATE()",
                "SET NEW.u = UUID(), NEW.c = COALESCE(NEW.c, CONCAT('a', NEW.b)), NEW.j = JSON_OBJECT('a', NEW.a)",
                "SET NEW.k = IF(NEW.x > 0, 1, 2), NEW.l = CASE WHEN NEW.x THEN 1 ELSE 2 END, NEW.m = IFNULL(NEW.m, '')",
                "SET NEW.s = concat ('a', NEW.b), NEW.t = LOWER(TRIM(NEW.t)), NEW.n = CAST(NEW.n AS DECIMAL(10, 2))",
                "BEGIN IF (NEW.a > 0) THEN SET NEW.b = 1; ELSEIF (NEW.a < 0) THEN SET NEW.b = 2; END IF; \
                 INSERT INTO audit (id, at, who) VALUES (NEW.id, NOW(), CURRENT_USER()); \
                 INSERT INTO d.audit2 (id) VALUES (1); REPLACE audit3 (id) VALUES (2); \
                 INSERT IGNORE INTO audit4(id) SELECT id FROM t WHERE id IN (SELECT id FROM u); END",
                "BEGIN DECLARE x VARCHAR(20) DEFAULT ''; WHILE (LENGTH(x) < 3) DO SET x = CONCAT(x, 'a'); END WHILE; END",
                "INSERT INTO audit (id) VALUES (NEW.id) ON DUPLICATE KEY UPDATE id = VALUES(id)",
                "select `t`.`id` AS `id`,(case when (`t`.`a` > 0) then 'y' else 'n' end) AS `c`, cast(`t`.`a` as char(10) charset utf8mb4) AS `s` from `d`.`t` where exists(select 1 from `d`.`u` where (`u`.`id` = `t`.`id`))",
                "WITH c(a) AS (SELECT 1) SELECT a FROM c",
                "SELECT d.a FROM (SELECT 1) AS d(a)",
            ] {
                assert_eq!(call(ok, mariadb, v), None, "{v:?}: {ok}");
            }
            assert_eq!(call("SET NEW.n = f()", mariadb, v), unknown("f()"), "{v:?}");
            assert_eq!(call("SET NEW.n = now ()", mariadb, v), unknown("now ()"), "{v:?}");
            assert_eq!(call("SET NEW.n = now/* x */()", mariadb, v), unknown("now ()"), "{v:?}");
            assert_eq!(call("SET NEW.n = now\n()", mariadb, v), unknown("now ()"), "{v:?}");
            assert_eq!(call("SET NEW.n = `now`()", mariadb, v), unknown("`now`()"), "{v:?}");
            assert_eq!(call("SET NEW.n = d.now()", mariadb, v), unknown("d.now()"), "{v:?}");
            assert_eq!(call("SET NEW.n = `d`.`now`()", mariadb, v), unknown("d.now()"), "{v:?}");
            // Under ANSI_QUOTES a double-quoted name is a name (a trigger keeps its sql_mode).
            assert_eq!(call("SET NEW.n = \"now\"()", mariadb, v), unknown("`now`()"), "{v:?}");
            assert_eq!(call("SET NEW.n = 1 + of(1)", mariadb, v), if mariadb || v < (8, 0, 46) { unknown("of()") } else { None }, "{v:?}");
            assert_eq!(call("INSERT INTO t (a) VALUES (1); SET NEW.n = d.t(1)", mariadb, v), unknown("d.t()"), "{v:?}");
            assert_eq!(call("SET NEW.n = GET_LOCK('x', 1)", mariadb, v), refused("get_lock"), "{v:?}");
            assert_eq!(call("SET NEW.n = SLEEP(1)", mariadb, v), refused("sleep"), "{v:?}");
            assert_eq!(call("SET NEW.n = LAST_INSERT_ID()", mariadb, v), refused("last_insert_id"), "{v:?}");
            assert_eq!(call("SET NEW.n = NEXTVAL(s)", mariadb, v), refused("nextval"), "{v:?}");
            assert_eq!(call("select (`d`.`f`() = 1) AS `x`", mariadb, v), unknown("d.f()"), "{v:?}");
        }
        // Only where the server builds them in.
        assert_eq!(call("SET NEW.h = md5(NEW.a)", false, (8, 4, 13)), None);
        assert_eq!(call("SET NEW.h = md5(NEW.a)", false, (9, 7, 4)), unknown("md5()"));
        assert_eq!(call("SET NEW.h = REGEXP_LIKE(NEW.a, 'x')", false, (8, 0, 46)), None);
        assert_eq!(call("SET NEW.h = REGEXP_LIKE(NEW.a, 'x')", false, (5, 7, 44)), unknown("regexp_like()"));
        assert_eq!(call("SET NEW.h = JSON_ARRAYAGG(1)", false, (5, 7, 21)), unknown("json_arrayagg()"));
        assert_eq!(call("SET NEW.u = uuid_v7()", true, (11, 8, 10)), None);
        assert_eq!(call("SET NEW.u = uuid_v7()", true, (10, 11, 20)), unknown("uuid_v7()"));
        // MariaDB takes a call with another number of arguments to a stored function.
        assert_eq!(call("SET NEW.p = point(1, 2)", true, (11, 8, 10)), unknown("point()"));
        assert_eq!(call("SET NEW.p = point(1, 2)", false, (8, 4, 13)), None);
        // Versions whose built-ins weren't checked: no call is known.
        for (mariadb, v) in [(false, (5, 6, 51)), (false, (9, 8, 0)), (false, (10, 0, 0)), (true, (10, 5, 27)), (true, (14, 0, 0)), (false, (0, 0, 0))] {
            assert_eq!(call("SET NEW.updated_at = NOW()", mariadb, v), unknown("now()"), "{v:?}");
            assert_eq!(call("SET NEW.a = 1", mariadb, v), None, "{v:?}");
        }
        // A window in a view definition: OVER is syntax on 8.0.46 and later; before, it may name a
        // stored function.
        let ranked = "select row_number() OVER (ORDER BY `t`.`id` ) AS `r` from `d`.`t`";
        assert_eq!(call(ranked, false, (8, 4, 13)), None);
        assert_eq!(call(ranked, false, (8, 0, 30)), unknown("over()"));
    }

    /// MariaDB: only listed built-ins are called; a database or package name before a function,
    /// `PROCEDURE` and `SHOW GRANTS` are refused; what people write is not.
    #[test]
    fn mariadb_reads_call_listed_functions_only() {
        for list in [MARIADB_FUNCTIONS, MARIADB_NOT_CALLS] {
            assert!(list.windows(2).all(|w| w[0] < w[1]), "sorted, no duplicates");
        }
        for f in [
            "sleep", "benchmark", "get_lock", "release_lock", "release_all_locks", "is_free_lock", "is_used_lock", "load_file",
            "master_pos_wait", "master_gtid_wait", "wsrep_sync_wait_upto_gtid", "nextval", "setval", "lastval", "last_insert_id",
            "uuid_short", "password", "old_password", "des_encrypt", "des_decrypt", "encrypt", "binlog_gtid_pos", "spider_direct_sql",
            "sys_exec", "sys_eval",
        ] {
            assert!(MARIADB_FUNCTIONS.binary_search(&f).is_err() && MARIADB_NOT_CALLS.binary_search(&f).is_err(), "{f}");
        }
        for sql in [
            "SELECT JSON_VALUE(j, '$.a') AS a, JSON_EXTRACT(j, '$[0]') FROM t",
            "SELECT * FROM JSON_TABLE(j, '$[*]' COLUMNS (v INT PATH '$', NESTED PATH '$.b[*]' COLUMNS (w VARCHAR(10) PATH '$'))) jt",
            "SELECT CAST(a AS DECIMAL(10, 2)), CONVERT(b, CHAR(3)), CHAR(65 USING utf8mb4) FROM t",
            "SELECT ROW_NUMBER() OVER (PARTITION BY a ORDER BY b) FROM t",
            "SELECT percentile_cont(0.5) WITHIN GROUP (ORDER BY a) OVER () FROM t",
            "WITH c(a, b) AS (SELECT 1, 2) SELECT a FROM c",
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 9), m(j) AS (SELECT 2) SELECT * FROM n, m",
            "SELECT a FROM (SELECT 1 a) AS d(a)",
            "SELECT IF(a, LEFT(b, 1), RIGHT(b, 1)), REPLACE(b, 'x', 'y'), INSERT(b, 1, 1, 'z') FROM t",
            "SELECT a FROM t WHERE a IN (1, 2) AND EXISTS (SELECT 1) AND a = ANY (SELECT 1) AND NOT (a > 1)",
            "SELECT a FROM t USE INDEX (k) WHERE MATCH (b) AGAINST ('x' IN BOOLEAN MODE)",
            "SELECT `concat`('a', 'b'), sys.format_bytes(10)",
            "SELECT a FROM t FOR SYSTEM_TIME FROM (NOW() - INTERVAL 1 DAY) TO (NOW())",
            "SHOW PROCEDURE STATUS",
            "SHOW CREATE PROCEDURE p",
            "SHOW TABLES",
            "VALUES (1), (2)",
        ] {
            check_mariadb_read(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
        }
        for (sql, said) in [
            ("SELECT spider_direct_sql('x', 'y', 'z')", "spider_direct_sql"),
            ("SELECT master_gtid_wait('0-1-1', 1)", "master_gtid_wait"),
            ("SELECT WSREP_SYNC_WAIT_UPTO_GTID('0-1-1')", "wsrep_sync_wait_upto_gtid"),
            ("SELECT db.f(1)", "db.f"),
            ("SELECT `db`.`f`(1)", "db.f"),
            ("SELECT pkg.f()", "pkg.f"),
            ("SELECT sys.ps_thread_id(1)", "sys.ps_thread_id"),
            ("SELECT `select`(1)", "select"),
            ("SELECT f(1) AS x FROM t", "f"),
            ("SELECT 1 FROM t WHERE a = my_udf(b)", "my_udf"),
            ("SELECT f(a) AS (SELECT 1)", "f"),
        ] {
            let e = check_mariadb_read(sql).expect_err(sql);
            assert!(e.message.contains(said), "{sql}: {e}");
        }
        for sql in ["SELECT a FROM t PROCEDURE ANALYSE()", "SELECT a FROM t PROCEDURE ANALYSE(10, 2000)", "EXPLAIN SELECT a FROM t PROCEDURE ANALYSE()"] {
            assert!(check_mariadb_read(sql).expect_err(sql).message.contains("PROCEDURE"), "{sql}");
        }
        for sql in ["SHOW GRANTS", "show grants for root", "SHOW GRANTS FOR CURRENT_USER()", "(SHOW GRANTS)"] {
            assert!(check_mariadb_read(sql).expect_err(sql).message.contains("SHOW GRANTS"), "{sql}");
        }
    }
}
