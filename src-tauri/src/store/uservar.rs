//! MySQL user variables that carry a password (1.17.0).
//!
//! `SET @p = '…'; CREATE USER u IDENTIFIED BY @p` is taken whole ([`super::loose`]: after
//! `IDENTIFIED BY` a variable means the password is elsewhere). But the query history keeps one
//! entry per statement (the editor runs them one by one), and `SET @p = '…'` on its own has no
//! password word: it was kept as typed, the password with it. Run one at a time, the same.
//!
//! So when a statement uses a user variable where a password goes ([`password_vars`]), the
//! entries of the same connection that set that variable ([`assigned_vars`]) are replaced by
//! [`super::secret::NOT_KEPT`] too: in the query history, the agent activity log, the Q&A
//! history and the backup records' statements, when the statement is recorded and when older
//! entries are read again. This only ever replaces more entries than before, never fewer:
//! what the rules took stays taken, and an entry is only added when it sets a variable that
//! another entry of its connection uses where a password goes.
//!
//! Where a password goes (every place the rules take a statement for its user variable, and
//! some more; `tests::taken_by_the_rules`):
//! - `IDENTIFIED BY @v`, `IDENTIFIED BY PASSWORD @v`, `IDENTIFIED WITH plugin BY | AS @v`,
//!   MariaDB's `IDENTIFIED VIA plugin USING @v`, and `REPLACE @v` after one of these;
//! - `SET PASSWORD [FOR user] = @v`, `= PASSWORD(@v)` (every variable after the `=`);
//! - `PASSWORD @v` in `CREATE` / `ALTER` `USER` / `ROLE` / `GROUP` (PostgreSQL's words; the
//!   rules read every text by every kind's rules);
//! - inside `PASSWORD(…)` / `OLD_PASSWORD(…)` anywhere;
//! - put together after text that ends where a password goes, the way a statement MySQL runs
//!   is built (it takes no variable after `IDENTIFIED BY`): `SET @s = CONCAT('CREATE USER x
//!   IDENTIFIED BY ''', @p, ''''); PREPARE st FROM @s; EXECUTE st`, `QUOTE(@p)`, `||`.
//!
//! Setting a variable: `SET @v = …`, `SET @v := …` (and each one of a list, `SET @a = 1, @v =
//! …`), `@v := …` anywhere (`SELECT @v := …`), `INTO @v` (`SELECT … INTO @a, @v`, `FETCH … INTO
//! @v`). Names as MySQL reads them: case doesn't matter, quoted or not (`@P`, `` @`p` ``,
//! `@'p'` are `@p`); `@@name` is a server variable, not one of these.
//!
//! Entries kept before 1.17.0: 1.16.0 hid a value without quotes where a password goes, from
//! there to the end (`IDENTIFIED BY ***`, `PASSWORD(***`, `CONCAT('… IDENTIFIED BY '***`), so
//! the variable's name is gone ([`old_hidden`]). On a connection with such an entry, every entry
//! setting a variable to a value with a string in it (`SET @v = '…'`, `@v := '…'`, `SELECT '…'
//! INTO @v`) is replaced; one setting a number (`SET @uid = 5`) is left: a password is set as
//! a string, and replacing numbers too would throw away ordinary history (ids, limits) to
//! cover the rare password set as a bare number (in the known limits below).
//!
//! Not linked (known limits): a variable set on one connection and used on another; set in a
//! way not listed here (a stored procedure's own variables, `EXECUTE s USING @v`); used where
//! the rules don't see a password (`password = @v` in an `UPDATE`, `MASTER_PASSWORD = @v`: a
//! placeholder there, see the changelog); in 1.16.0's entries, a variable set to a number or
//! read from a table.
//!
//! Drafts and what goes out (1.17.0): the tabs kept for
//! the next start (`open_tabs.json`) are not split by connection, nor are the texts asked about
//! before they are kept in the web view's storage, sent to an AI or attached to a report. For
//! those, [`Linked`] holds every variable used where a password goes this run, on any
//! connection (what the query history, the agent log and Q&A noted), and every one the open
//! tabs' texts use, run or not; a text setting one of them is taken as holding a password.
//!
//! The AI request log (1.18.0): `SET @p = '…'` sent to an AI before anything used `@p` where a
//! password goes was kept. Now a variable newly used there has the log read again
//! ([`Linked::listen_all`], [`sets_any_within`]), and a request that ends after that is checked
//! as it is recorded.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, Weak};

#[derive(Debug, Clone, PartialEq, Eq)]
enum T {
    /// A bare word, upper-cased.
    Word(String),
    /// A user variable's name, lower-cased, unquoted.
    Var(String),
    /// A string literal, `'…'` or `"…"`: its text (doubled quotes and escapes read).
    Str(String),
    /// A quoted name, a `$$ … $$` string (content not needed).
    Quoted,
    /// `=`, `:=`, `(`, `)`, `,`, `||`.
    Punct(&'static str),
    Semi,
    /// Anything else (numbers, operators, `@@server.var`).
    Other,
}

fn ident(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '$'
}

/// The end of a quoted run starting at `i` (the quote itself), doubled quotes inside, a
/// backslash escaping the next character when `backslash`. Unclosed: the end of the text.
fn quoted_end(s: &[char], i: usize, backslash: bool) -> usize {
    quoted_run(s, i, backslash).0
}

/// [`quoted_end`], and whether the closing quote is there.
fn quoted_run(s: &[char], i: usize, backslash: bool) -> (usize, bool) {
    let q = s[i];
    let mut k = i + 1;
    while k < s.len() {
        if backslash && q != '`' && s[k] == '\\' {
            k += 2;
            continue;
        }
        if s[k] == q {
            if s.get(k + 1) == Some(&q) {
                k += 2;
                continue;
            }
            return (k + 1, true);
        }
        k += 1;
    }
    (s.len(), false)
}

/// The tokens of `text`, comments left out; `backslash`: whether strings take backslash
/// escapes (both readings are made, see [`password_vars`]). MySQL's `/*! … */` is read as code.
fn tokens(text: &str, backslash: bool) -> Vec<T> {
    let s: Vec<char> = text.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < s.len() {
        let c = s[i];
        let next = s.get(i + 1).copied();
        match c {
            _ if c.is_whitespace() => i += 1,
            '-' if next == Some('-') && s.get(i + 2).is_none_or(|d| d.is_whitespace() || d.is_control()) => {
                while i < s.len() && s[i] != '\n' {
                    i += 1;
                }
            }
            '#' => {
                while i < s.len() && s[i] != '\n' {
                    i += 1;
                }
            }
            '/' if next == Some('*') => {
                // `/*!40101 …*/`, `/*M!100000 …*/`: the inside is read.
                let mut k = i + 2;
                if s.get(k) == Some(&'M') && s.get(k + 1) == Some(&'!') {
                    k += 1;
                }
                if s.get(k) == Some(&'!') {
                    k += 1;
                    while s.get(k).is_some_and(|d| d.is_ascii_digit()) {
                        k += 1;
                    }
                    i = k;
                    continue;
                }
                let mut k = i + 2;
                while k + 1 < s.len() && !(s[k] == '*' && s[k + 1] == '/') {
                    k += 1;
                }
                i = (k + 2).min(s.len());
            }
            '*' if next == Some('/') => i += 2,
            '`' => {
                i = quoted_end(&s, i, backslash);
                out.push(T::Quoted);
            }
            '\'' | '"' => {
                let (e, closed) = quoted_run(&s, i, backslash);
                let end = if closed { e - 1 } else { e };
                let mut text = String::new();
                let mut k = i + 1;
                while k < end {
                    if backslash && s[k] == '\\' && k + 1 < end {
                        text.push(s[k + 1]);
                        k += 2;
                    } else if s[k] == c && s.get(k + 1) == Some(&c) {
                        text.push(c);
                        k += 2;
                    } else {
                        text.push(s[k]);
                        k += 1;
                    }
                }
                out.push(T::Str(text));
                i = e;
            }
            '$' if next.is_some_and(|d| d == '$' || d.is_alphabetic() || d == '_') => {
                // PostgreSQL's `$$ … $$` / `$tag$ … $tag$`; else a `$name` placeholder.
                let mut k = i + 1;
                while k < s.len() && ident(s[k]) && s[k] != '$' {
                    k += 1;
                }
                if s.get(k) == Some(&'$') {
                    let tag: Vec<char> = s[i..=k].to_vec();
                    let mut e = k + 1;
                    while e + tag.len() <= s.len() && s[e..e + tag.len()] != tag[..] {
                        e += 1;
                    }
                    i = (e + tag.len()).min(s.len());
                    out.push(T::Quoted);
                } else {
                    i = k;
                    out.push(T::Other);
                }
            }
            // `'app'@'%'`, `app@localhost`: an account's host, not a variable (right after a quote
            // or a name; after `BY`, `AS`, `REPLACE`, `PASSWORD`, `INTO`, `SET`, `SELECT` with no
            // space it is still a variable).
            '@' if i > 0
                && (matches!(s[i - 1], '\'' | '"' | '`')
                    || (ident(s[i - 1])
                        && !matches!(out.last(), Some(T::Word(w)) if matches!(w.as_str(), "BY" | "AS" | "REPLACE" | "PASSWORD" | "INTO" | "SET" | "SELECT")))) =>
            {
                let mut k = i + 1;
                if matches!(s.get(k), Some('\'' | '"' | '`')) {
                    k = quoted_end(&s, k, backslash);
                } else {
                    while k < s.len() && (ident(s[k]) || s[k] == '.' || s[k] == '%' || s[k] == '-') {
                        k += 1;
                    }
                }
                out.push(T::Other);
                i = k;
            }
            '@' => {
                if next == Some('@') {
                    // @@global.name: the server's.
                    let mut k = i + 2;
                    while k < s.len() && (ident(s[k]) || s[k] == '.') {
                        k += 1;
                    }
                    i = k;
                    out.push(T::Other);
                } else if matches!(next, Some('\'' | '"' | '`')) {
                    let e = quoted_end(&s, i + 1, backslash);
                    let inner: String = s[i + 2..e.saturating_sub(1).max(i + 2)].iter().collect();
                    let q = s[i + 1];
                    let name = inner.replace(&format!("{q}{q}"), &q.to_string());
                    out.push(T::Var(name.to_lowercase()));
                    i = e;
                } else {
                    let mut k = i + 1;
                    while k < s.len() && (ident(s[k]) || s[k] == '.') {
                        k += 1;
                    }
                    if k == i + 1 {
                        out.push(T::Other);
                        i += 1;
                    } else {
                        out.push(T::Var(s[i + 1..k].iter().collect::<String>().to_lowercase()));
                        i = k;
                    }
                }
            }
            ':' if next == Some('=') => {
                out.push(T::Punct(":="));
                i += 2;
            }
            '=' => {
                out.push(T::Punct("="));
                i += 1;
            }
            '(' => {
                out.push(T::Punct("("));
                i += 1;
            }
            ')' => {
                out.push(T::Punct(")"));
                i += 1;
            }
            ',' => {
                out.push(T::Punct(","));
                i += 1;
            }
            '|' if next == Some('|') => {
                out.push(T::Punct("||"));
                i += 2;
            }
            ';' => {
                out.push(T::Semi);
                i += 1;
            }
            _ if c.is_alphabetic() || c == '_' => {
                let mut k = i + 1;
                while k < s.len() && ident(s[k]) {
                    k += 1;
                }
                out.push(T::Word(s[i..k].iter().collect::<String>().to_uppercase()));
                i = k;
            }
            _ => {
                // Numbers and operators (`<=`, `!=`, `==` are not `=`).
                let mut k = i + 1;
                if c.is_ascii_digit() {
                    while k < s.len() && (s[k].is_ascii_alphanumeric() || s[k] == '.') {
                        k += 1;
                    }
                } else if matches!(c, '<' | '>' | '!') && next == Some('=') {
                    k += 1;
                }
                out.push(T::Other);
                i = k;
            }
        }
    }
    out
}

fn word(t: Option<&T>, w: &str) -> bool {
    matches!(t, Some(T::Word(x)) if x == w)
}

/// The statements of a text, each its tokens.
fn statements(tokens: &[T]) -> impl Iterator<Item = &[T]> {
    tokens.split(|t| *t == T::Semi).filter(|s| !s.is_empty())
}

/// A name no user variable has: stands for the value in [`at_a_password`].
const PROBE: &str = "__dbc_value_here__";

/// Whether a value written right after `sql` would be where a password goes (`CREATE USER x
/// IDENTIFIED BY '`, `SET PASSWORD = PASSWORD(`): the text a dynamic statement is put together
/// from (`CONCAT('… IDENTIFIED BY ''', @p, '''')`). An opening quote at the end is left out.
fn at_a_password(sql: &str) -> bool {
    let c = sql.trim_end();
    let c = c.strip_suffix(['\'', '"']).unwrap_or(c).trim_end();
    password_vars(&format!("{c} @{PROBE}")).iter().any(|v| v == PROBE)
}

fn uses_in(st: &[T], out: &mut Vec<String>) {
    let first = match st.first() {
        Some(T::Word(w)) => w.as_str(),
        _ => "",
    };
    let account = matches!(first, "CREATE" | "ALTER") && st.iter().any(|t| matches!(t, T::Word(w) if matches!(w.as_str(), "USER" | "ROLE" | "GROUP")));
    let var = |t: &T| match t {
        T::Var(v) => Some(v.clone()),
        _ => None,
    };
    // SET PASSWORD [FOR user] = @v | = PASSWORD(@v): every variable after the `=`.
    if first == "SET" && word(st.get(1), "PASSWORD") {
        if let Some(eq) = st.iter().position(|t| *t == T::Punct("=")) {
            out.extend(st[eq..].iter().filter_map(var));
        }
    }
    let var_at = |k: usize| st.get(k).and_then(var);
    let joins = |t: &T| matches!(t, T::Punct("," | "(" | "||")) || matches!(t, T::Word(w) if matches!(w.as_str(), "QUOTE" | "CONCAT" | "CONCAT_WS"));
    let mut identified = false;
    for (i, t) in st.iter().enumerate() {
        match t {
            T::Word(w) if w == "IDENTIFIED" => identified = true,
            // IDENTIFIED BY @v, IDENTIFIED BY PASSWORD @v, IDENTIFIED WITH plugin BY | AS @v,
            // MariaDB's IDENTIFIED VIA plugin USING @v (OR plugin USING @v); REPLACE @v.
            T::Word(w) if identified && matches!(w.as_str(), "BY" | "AS" | "USING" | "REPLACE") => {
                let k = if word(st.get(i + 1), "PASSWORD") && st.get(i + 2) != Some(&T::Punct("(")) { i + 2 } else { i + 1 };
                out.extend(var_at(k));
            }
            // PASSWORD(@v), OLD_PASSWORD(@v) anywhere: every variable inside.
            T::Word(w) if matches!(w.as_str(), "PASSWORD" | "OLD_PASSWORD") && st.get(i + 1) == Some(&T::Punct("(")) => {
                let mut depth = 0;
                for t in &st[i + 1..] {
                    match t {
                        T::Punct("(") => depth += 1,
                        T::Punct(")") => {
                            depth -= 1;
                            if depth == 0 {
                                break;
                            }
                        }
                        T::Var(v) => out.push(v.clone()),
                        _ => {}
                    }
                }
            }
            T::Word(w) if w == "PASSWORD" && account => out.extend(var_at(i + 1)),
            // Put together after text ending where a password goes: `CONCAT('… IDENTIFIED BY
            // ''', @v, '''')`, `CONCAT('… BY ', QUOTE(@v))`, `'… BY ''' || @v || ''''`.
            T::Var(v) => {
                let mut k = i;
                while k > 0 && joins(&st[k - 1]) {
                    k -= 1;
                }
                if k > 0 && k < i && matches!(&st[k - 1], T::Str(s) if at_a_password(s)) {
                    out.push(v.clone());
                }
            }
            _ => {}
        }
    }
}

fn sets_in(st: &[T], out: &mut Vec<String>) {
    let set = word(st.first(), "SET");
    for (i, t) in st.iter().enumerate() {
        match t {
            T::Var(v) if st.get(i + 1) == Some(&T::Punct(":=")) || (set && st.get(i + 1) == Some(&T::Punct("="))) => out.push(v.clone()),
            T::Word(w) if w == "INTO" => {
                let mut k = i + 1;
                while let Some(T::Var(v)) = st.get(k) {
                    out.push(v.clone());
                    if st.get(k + 1) != Some(&T::Punct(",")) {
                        break;
                    }
                    k += 2;
                }
            }
            _ => {}
        }
    }
}

/// The variables a statement sets to a value with a string in it (`SET @v = '…'`, `@v :=
/// CONCAT('…', …)`, `SELECT '…' INTO @v`): what a password set aside looks like.
fn sets_string_in(st: &[T], out: &mut Vec<String>) {
    let set = word(st.first(), "SET");
    for (i, t) in st.iter().enumerate() {
        match t {
            T::Var(v) if st.get(i + 1) == Some(&T::Punct(":=")) || (set && st.get(i + 1) == Some(&T::Punct("="))) => {
                let mut depth = 0i32;
                for t in &st[i + 2..] {
                    match t {
                        T::Punct("(") => depth += 1,
                        T::Punct(")") if depth == 0 => break,
                        T::Punct(")") => depth -= 1,
                        T::Punct(",") if depth == 0 => break,
                        T::Word(w) if depth == 0 && matches!(w.as_str(), "FROM" | "WHERE" | "INTO") => break,
                        T::Str(_) => {
                            out.push(v.clone());
                            break;
                        }
                        _ => {}
                    }
                }
            }
            T::Word(w) if w == "INTO" && st[..i].iter().any(|t| matches!(t, T::Str(_))) => {
                let mut k = i + 1;
                while let Some(T::Var(v)) = st.get(k) {
                    out.push(v.clone());
                    if st.get(k + 1) != Some(&T::Punct(",")) {
                        break;
                    }
                    k += 2;
                }
            }
            _ => {}
        }
    }
}

/// Both readings of the quotes (with and without backslash escapes), so a misread quote doesn't
/// hide a variable: the names either reading finds.
fn both(text: &str, f: fn(&[T], &mut Vec<String>)) -> Vec<String> {
    if !text.contains('@') {
        return Vec::new();
    }
    let mut out = Vec::new();
    for backslash in [true, false] {
        let t = tokens(text, backslash);
        for st in statements(&t) {
            f(st, &mut out);
        }
    }
    out.sort();
    out.dedup();
    out
}

/// The user variables `text` uses where a password goes (lower-cased names, without `@`).
pub fn password_vars(text: &str) -> Vec<String> {
    both(text, uses_in)
}

/// The user variables `text` sets.
pub fn assigned_vars(text: &str) -> Vec<String> {
    both(text, sets_in)
}

/// Stands, among a connection's variables, for one 1.16.0 hid the name of ([`old_hidden`]).
pub const HIDDEN: &str = "\u{0}hidden";

/// 1.16.0 hid an unquoted value where a password goes, from there to the end of the text:
/// `IDENTIFIED BY ***`, `PASSWORD(***`, `REPLACE ***`, `CONCAT('… IDENTIFIED BY '***`. A
/// password it hid in quotes kept them (`'***'`). The value, most likely a user variable,
/// can't be named any more.
pub fn old_hidden(text: &str) -> bool {
    let Some(before) = text.trim_end().strip_suffix("***") else {
        return false;
    };
    // Right there, or inside a string left open: after one of the last quotes.
    let mut at = vec![before];
    at.extend(before.char_indices().rev().filter(|(_, c)| matches!(c, '\'' | '"')).take(4).map(|(i, _)| &before[i + 1..]));
    at.into_iter().any(at_a_password)
}

/// [`password_vars`] of an entry kept before 1.17.0: [`HIDDEN`] too when [`old_hidden`].
pub fn old_password_vars(text: &str) -> Vec<String> {
    let mut v = password_vars(text);
    if old_hidden(text) {
        v.push(HIDDEN.to_owned());
    }
    v
}

/// Whether `text` sets one of `vars`; with [`HIDDEN`] among them, whether it sets any variable
/// to a value with a string in it (a number, `SET @uid = 5`, is left).
pub fn sets_any(text: &str, vars: &HashSet<String>) -> bool {
    !vars.is_empty()
        && (assigned_vars(text).iter().any(|v| vars.contains(v)) || vars.contains(HIDDEN) && !both(text, sets_string_in).is_empty())
}

/// [`sets_any`] for a text that isn't only SQL (1.18.0: a request sent to an AI and its answer:
/// instructions, JSON): a quote in the words before (`the user's`) would hide what comes after
/// it, so it is read again from every `SET`, `INTO` and `@`, and with the JSON escapes read.
pub fn sets_any_within(text: &str, vars: &HashSet<String>) -> bool {
    if !text.contains('@') || vars.is_empty() {
        return false;
    }
    let names = named(text, vars);
    if !names.is_empty() && (sets_any(text, vars) || read_from_words(text, &names, vars)) {
        return true;
    }
    if !text.contains('\\') {
        return false;
    }
    let text = unescaped(text);
    read_from_words(&text, &named(&text, vars), vars)
}

/// Where `text` may name one of `vars`: at an `@` with that name after it, or with a quote. All
/// that `tokens` could make a [`T::Var`] of. Any variable, for one whose name is gone.
fn named(text: &str, vars: &HashSet<String>) -> Vec<usize> {
    let any = vars.contains(HIDDEN);
    text.match_indices('@')
        .map(|(i, _)| i)
        .filter(|i| {
            let rest = &text[i + 1..];
            let name = rest.find(|c| !ident(c) && c != '.').map_or(rest, |e| &rest[..e]);
            any || rest.starts_with(['\'', '"', '`']) || vars.contains(&name.to_lowercase())
        })
        .collect()
}

/// [`sets_any`] from each `SET`, `INTO` and `@` in `text` on. Only where one of the variables is
/// named within reach (`names`, of [`named`]): a text with a thousand e-mail addresses has as many `@`, and
/// reading on from each took most of a second.
fn read_from_words(text: &str, names: &[usize], vars: &HashSet<String>) -> bool {
    /// A statement that sets a variable names it within this many bytes of its first word.
    const FAR: usize = 20_000;
    let near = |i: usize| names.get(names.partition_point(|n| *n < i)).is_some_and(|n| *n < i + FAR);
    let b = text.as_bytes();
    let word = |i: usize, w: &[u8]| {
        b.len() >= i + w.len()
            && b[i..i + w.len()].eq_ignore_ascii_case(w)
            && (i == 0 || !(b[i - 1].is_ascii_alphanumeric() || b[i - 1] == b'_'))
            && !b.get(i + w.len()).is_some_and(|c| c.is_ascii_alphanumeric() || *c == b'_')
    };
    (0..b.len()).filter(|&i| (b[i] == b'@' || word(i, b"set") || word(i, b"into")) && near(i)).any(|i| {
        let mut end = (i + FAR).min(text.len());
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        sets_any(&text[i..end], vars)
    })
}

/// `text` with JSON's escapes read (`\n`, `\"`, `\u0040`), as far as they matter here.
fn unescaped(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut it = text.chars();
    while let Some(c) = it.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match it.next() {
            Some('n' | 'r' | 't' | 'b' | 'f') => out.push('\n'),
            Some('u') => {
                let rest = it.as_str();
                match rest.get(..4).and_then(|h| u32::from_str_radix(h, 16).ok()).and_then(char::from_u32) {
                    Some(c) => {
                        out.push(c);
                        it = rest[4..].chars();
                    }
                    None => out.push('u'),
                }
            }
            Some(c) => out.push(c),
            None => {}
        }
    }
    out
}

/// Per connection, the variables used where a password goes in this run: an entry that sets
/// one is recorded after the one that uses it (out of order) is still replaced.
#[derive(Default)]
pub struct Used {
    by_conn: Mutex<HashMap<String, HashSet<String>>>,
    /// Told when a variable is noted for the first time on a connection ([`Linked::add`]).
    linked: Mutex<Option<Weak<Linked>>>,
}

impl Used {
    /// Notes `uses` for `conn`; whether `text` sets one of the connection's. A variable new to
    /// the connection is told to [`Linked`]'s listeners, on this thread, after the note.
    pub fn note(&self, conn: &str, uses: &[String], text: &str) -> bool {
        let (sets, new) = {
            let mut m = self.by_conn.lock().unwrap_or_else(|e| e.into_inner());
            let known = m.entry(conn.to_owned()).or_default();
            let mut new = false;
            for u in uses {
                new |= known.insert(u.clone());
            }
            (sets_any(text, known), new)
        };
        if new {
            let linked = self.linked.lock().unwrap_or_else(|e| e.into_inner()).as_ref().and_then(Weak::upgrade);
            if let Some(l) = linked {
                l.noted();
            }
        }
        sets
    }

    /// The variables noted so far, over every connection.
    pub fn all(&self) -> HashSet<String> {
        self.by_conn.lock().unwrap_or_else(|e| e.into_inner()).values().flatten().cloned().collect()
    }

    /// The variables noted for `conn` so far.
    pub fn known(&self, conn: &str) -> HashSet<String> {
        self.by_conn.lock().unwrap_or_else(|e| e.into_inner()).get(conn).cloned().unwrap_or_default()
    }
}

/// This run's user variables used where a password goes, over every connection and the open
/// tabs (1.17.0): what [`Used`] noted in the query history, the agent log and Q&A, and what the
/// open tabs' texts use ([`Linked::set_open`]). Asked about texts kept or sent outside those
/// three stores: the reopened tabs, the web view's storage, the AI (and, 1.18.0, the requests
/// already in its log), the report.
#[derive(Default)]
pub struct Linked {
    sources: Mutex<Vec<Arc<Used>>>,
    open: Mutex<HashSet<String>>,
    listeners: Mutex<Vec<Arc<dyn Fn() + Send + Sync>>>,
    /// Also told when an open tab's text uses one not known before ([`Linked::listen_all`]).
    all_listeners: Mutex<Vec<Arc<dyn Fn() + Send + Sync>>>,
}

impl Linked {
    /// Takes `used`'s variables in; a new one noted there is told to the listeners.
    pub fn add(self: &Arc<Self>, used: &Arc<Used>) {
        *used.linked.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::downgrade(self));
        self.sources.lock().unwrap_or_else(|e| e.into_inner()).push(used.clone());
    }

    /// The variables the open tabs' texts use where a password goes. Not told to
    /// [`Linked::listen`]'s listeners (the tabs set it while checking themselves); a new one is
    /// told to [`Linked::listen_all`]'s, on a thread of its own.
    pub fn set_open(&self, vars: HashSet<String>) {
        let new = {
            let mut open = self.open.lock().unwrap_or_else(|e| e.into_inner());
            let new = vars.iter().any(|v| !open.contains(v));
            *open = vars;
            new
        };
        let listeners = self.all_listeners.lock().unwrap_or_else(|e| e.into_inner()).clone();
        if new && !listeners.is_empty() {
            // Not here: a listener takes locks of its own. It writes no text, so the language of
            // this task doesn't have to go along.
            #[allow(clippy::disallowed_methods)]
            std::thread::spawn(move || listeners.iter().for_each(|f| f()));
        }
    }

    /// Called (on the thread that noted it) when a variable is noted used where a password goes
    /// for the first time on a connection.
    pub fn listen(&self, f: Arc<dyn Fn() + Send + Sync>) {
        self.listeners.lock().unwrap_or_else(|e| e.into_inner()).push(f);
    }

    /// Called as [`Linked::listen`]'s are, and (on a thread of its own) when an open tab's text
    /// uses a variable where a password goes that none did before, run or not.
    pub fn listen_all(&self, f: Arc<dyn Fn() + Send + Sync>) {
        self.listen(f.clone());
        self.all_listeners.lock().unwrap_or_else(|e| e.into_inner()).push(f);
    }

    /// Every variable used where a password goes, this run and in the open tabs.
    pub fn vars(&self) -> HashSet<String> {
        let mut out = self.open.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let sources = self.sources.lock().unwrap_or_else(|e| e.into_inner()).clone();
        for u in sources {
            out.extend(u.all());
        }
        out
    }

    /// Whether `text` sets one of [`Linked::vars`].
    pub fn sets_one(&self, text: &str) -> bool {
        text.contains('@') && sets_any(text, &self.vars())
    }

    fn noted(&self) {
        let listeners = self.listeners.lock().unwrap_or_else(|e| e.into_inner()).clone();
        for f in listeners {
            f();
        }
    }
}

/// The variables a backup record's statement must not keep the setting of, for `statements`
/// just run on a connection: those they use where a password goes, and those they set that
/// `known` (noted for the connection so far this run) has.
pub fn to_forget(statements: &[&str], known: &HashSet<String>) -> HashSet<String> {
    let mut vars = HashSet::new();
    for s in statements {
        vars.extend(password_vars(s));
        vars.extend(assigned_vars(s).into_iter().filter(|v| known.contains(v)));
    }
    vars
}

/// The variables used where a password goes, per connection, over `texts` (`(conn, text)`).
pub fn uses_by_conn<'a>(texts: impl IntoIterator<Item = (&'a str, &'a str)>) -> HashMap<String, HashSet<String>> {
    let mut m: HashMap<String, HashSet<String>> = HashMap::new();
    for (conn, text) in texts {
        let v = old_password_vars(text);
        if !v.is_empty() {
            m.entry(conn.to_owned()).or_default().extend(v);
        }
    }
    m
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn where_a_password_goes() {
        for (t, want) in [
            ("CREATE USER x IDENTIFIED BY @p", set(&["p"])),
            ("create user x identified by @P", set(&["p"])),
            ("ALTER USER x IDENTIFIED WITH mysql_native_password BY @p", set(&["p"])),
            ("ALTER USER x IDENTIFIED WITH 'caching_sha2_password' AS @h", set(&["h"])),
            ("ALTER USER x IDENTIFIED BY @new REPLACE @old", set(&["new", "old"])),
            ("ALTER USER x IDENTIFIED BY 'n' REPLACE @old", set(&["old"])),
            ("GRANT ALL ON *.* TO x IDENTIFIED BY @p", set(&["p"])),
            ("CREATE USER x IDENTIFIED BY PASSWORD @h", set(&["h"])),
            ("SET PASSWORD = @p", set(&["p"])),
            ("SET PASSWORD FOR 'x'@'%' = @p", set(&["p"])),
            ("SET PASSWORD FOR x = PASSWORD(@p)", set(&["p"])),
            ("CREATE USER x PASSWORD @p", set(&["p"])),
            ("ALTER ROLE x WITH PASSWORD @p", set(&["p"])),
            ("CREATE USER x IDENTIFIED BY @`My Var`", set(&["my var"])),
            ("CREATE USER x IDENTIFIED BY @'p'", set(&["p"])),
            ("CREATE USER x IDENTIFIED BY @\"p\"", set(&["p"])),
            ("/*!50706 CREATE USER x IDENTIFIED BY @p */", set(&["p"])),
            ("SET @a = 1, @p = 'x'; CREATE USER x IDENTIFIED BY @p", set(&["p"])),
            // Not where a password goes.
            ("CREATE USER x IDENTIFIED BY @@p", set(&[])),
            ("SELECT * FROM t WHERE id = @uid", set(&[])),
            ("UPDATE users SET password = @p WHERE id = 1", set(&[])),
            ("CHANGE MASTER TO MASTER_PASSWORD = @p", set(&[])),
            ("SELECT 'IDENTIFIED BY @p'", set(&[])),
            ("-- IDENTIFIED BY @p\nSELECT 1", set(&[])),
            ("SELECT @p", set(&[])),
            // An account's host is not a variable.
            ("CREATE USER 'x'@'%' IDENTIFIED BY @p", set(&["p"])),
            ("CREATE USER x@localhost IDENTIFIED BY @p", set(&["p"])),
            ("SET PASSWORD FOR 'u'@'%' = @p", set(&["p"])),
            ("CREATE USER 'x'@'%' IDENTIFIED BY 'lit'", set(&[])),
            // PASSWORD(…) anywhere; MariaDB's IDENTIFIED VIA plugin USING.
            ("SELECT PASSWORD(@p)", set(&["p"])),
            ("SELECT OLD_PASSWORD(CONCAT(@a, @b))", set(&["a", "b"])),
            ("ALTER USER x IDENTIFIED VIA ed25519 USING PASSWORD(@p)", set(&["p"])),
            ("CREATE USER x IDENTIFIED VIA mysql_native_password USING @h", set(&["h"])),
            ("CREATE USER x IDENTIFIED VIA a USING @h OR b USING PASSWORD(@p)", set(&["h", "p"])),
            // A statement put together, for PREPARE … FROM @s.
            ("SET @s = CONCAT('CREATE USER x IDENTIFIED BY ''', @p, '''')", set(&["p"])),
            ("SET @s = CONCAT(\"ALTER USER x IDENTIFIED BY '\", @p, \"'\")", set(&["p"])),
            ("SET @s = CONCAT('CREATE USER x IDENTIFIED BY ', QUOTE(@p))", set(&["p"])),
            ("SET @s = CONCAT('SET PASSWORD FOR x = ''', @p, '''')", set(&["p"])),
            ("SET @s = CONCAT('SET PASSWORD = PASSWORD(''', @p, ''')')", set(&["p"])),
            ("SET @s = CONCAT('ALTER ROLE x PASSWORD ''', @p, '''')", set(&["p"])),
            ("SET @s = 'CREATE USER x IDENTIFIED BY ''' || @p || ''''", set(&["p"])),
            (r"SET @s = CONCAT('CREATE USER x IDENTIFIED BY \'', @p, '\'')", set(&["p"])),
            ("SELECT CONCAT('SELECT * FROM t WHERE id = ', @uid)", set(&[])),
            ("SET @s = CONCAT('name: ', @n, ' IDENTIFIED BY')", set(&[])),
            ("SET @s = CONCAT('IDENTIFIED BY is a phrase ', @x)", set(&[])),
            ("PREPARE st FROM @s", set(&[])),
        ] {
            assert_eq!(password_vars(t), want, "{t}");
        }
    }

    #[test]
    fn setting_a_variable() {
        for (t, want) in [
            ("SET @p = 'x'", set(&["p"])),
            ("SET @p := 'x'", set(&["p"])),
            ("set @P='x'", set(&["p"])),
            ("SET @a = 1, @p = 'x'", set(&["a", "p"])),
            ("SELECT @p := 'x'", set(&["p"])),
            ("SELECT secret INTO @p FROM vault LIMIT 1", set(&["p"])),
            ("SELECT a, b INTO @a, @p FROM t", set(&["a", "p"])),
            ("SET @`p` = 'x'", set(&["p"])),
            ("SET @'p' = 'x'", set(&["p"])),
            // Not setting one.
            ("SELECT * FROM t WHERE id = @uid", set(&[])),
            ("SET PASSWORD = @p", set(&[])),
            ("SET @@session.sql_mode = ''", set(&[])),
            ("INSERT INTO t VALUES (@p)", set(&[])),
            ("SELECT 'SET @p = 1'", set(&[])),
            ("SELECT @a = @p", set(&[])),
            ("SET PASSWORD FOR 'u'@'%' = 'x'", set(&[])),
            ("GRANT SELECT ON *.* TO 'u'@'h' IDENTIFIED BY 'x'", set(&[])),
        ] {
            assert_eq!(assigned_vars(t), want, "{t}");
        }
    }

    #[test]
    fn taken_by_the_rules() {
        // A statement is linked to the entries setting its variable exactly when the rules take
        // it for that variable: every position listed here is one the rules already take, and
        // the rules take no statement for a short variable name somewhere not listed. (A longer
        // name like `@hash2` can be taken for looking like a password itself, decision b; and
        // the rules read inside strings too, `SELECT 'IDENTIFIED BY @p'`: such a statement is
        // replaced, nothing is linked.)
        let mut wrong = Vec::new();
        for t in [
            "CREATE USER x IDENTIFIED BY @p",
            "create user x identified by @P",
            "CREATE USER 'x'@'%' IDENTIFIED BY @p",
            "CREATE USER x@localhost IDENTIFIED BY @p",
            "ALTER USER x IDENTIFIED WITH mysql_native_password BY @p",
            "ALTER USER x IDENTIFIED WITH caching_sha2_password AS @p",
            "ALTER USER x IDENTIFIED BY @new REPLACE @old",
            "GRANT ALL ON *.* TO x IDENTIFIED BY @p",
            "CREATE USER x IDENTIFIED BY PASSWORD @h",
            "SET PASSWORD = @p",
            "SET PASSWORD FOR x = @p",
            "SET PASSWORD FOR 'x'@'%' = @p",
            "SET PASSWORD = PASSWORD(@p)",
            "CREATE USER x PASSWORD @p",
            "CREATE USER x WITH PASSWORD @p",
            "ALTER ROLE x PASSWORD @p",
            "ALTER ROLE x WITH PASSWORD @p",
            "CREATE USER x IDENTIFIED BY @`p`",
            "CREATE USER x IDENTIFIED BY @'p'",
            "CREATE USER x IDENTIFIED BY @\"p\"",
            "SET @a = 1; CREATE USER x IDENTIFIED BY @p",
            // Not linked, and not taken either.
            "SET @p = 'x9'",
            "SELECT @p := 'x9'",
            "SELECT * FROM t WHERE id = @uid",
            "SET @uid = 5; SELECT * FROM t WHERE id = @uid",
            "UPDATE users SET password = @p WHERE id = 1",
            "CHANGE MASTER TO MASTER_PASSWORD = @p",
            "CHANGE REPLICATION SOURCE TO SOURCE_PASSWORD = @p",
            "CREATE SERVER s FOREIGN DATA WRAPPER mysql OPTIONS (PASSWORD @p)",
        ] {
            let linked = !password_vars(t).is_empty();
            if linked != super::super::secret::has_secret_any(t) {
                wrong.push((linked, t));
            }
        }
        assert!(wrong.is_empty(), "linked, but not taken (true) or taken, not linked (false): {wrong:?}");
        // Linked as well, whether or not the rules take the statement itself: the variable is
        // used where a password goes, so the entry that set it holds the password and is
        // replaced; the statement holds only the variable's name.
        let mut taken = Vec::new();
        for t in [
            "SELECT PASSWORD(@p)",
            "ALTER USER x IDENTIFIED VIA ed25519 USING PASSWORD(@p)",
            "CREATE USER x IDENTIFIED VIA mysql_native_password USING @h",
            "SET @s = CONCAT('CREATE USER x IDENTIFIED BY ''', @p, '''')",
            "SET @s = CONCAT('CREATE USER x IDENTIFIED BY ', QUOTE(@p))",
            "SET @s = CONCAT('SET PASSWORD FOR x = ''', @p, '''')",
            "SET @s = 'CREATE USER x IDENTIFIED BY ''' || @p || ''''",
        ] {
            assert!(!password_vars(t).is_empty(), "{t}");
            taken.push((super::super::secret::has_secret_any(t), t));
        }
        println!("taken by the rules: {taken:?}");
    }

    /// A request with a thousand e-mail addresses and a short name that is all over the
    /// text. It took 0.6 s (ten times that in a test build), with the log locked.
    #[test]
    fn many_addresses_are_no_variables() {
        let vars: HashSet<String> = ["p".to_owned()].into();
        let rows: String = (0..1000).map(|i| format!("{{\"id\":{i},\"email\":\"user{i}@pexample.com\",\"note\":\"set aside into the box\"}},\n")).collect();
        let text = format!("the user's data:\n{rows}");
        let started = std::time::Instant::now();
        assert!(!sets_any_within(&text, &vars));
        assert!(started.elapsed() < std::time::Duration::from_secs(1), "{:?}", started.elapsed());
        // Found all the same, however it is written.
        for set in ["SET @p = 'x'", "select 'x' into @P", "SELECT @`p` := 'x'", "set @'p'='x'", "SET @a=1, @\"p\"='x'", "SET\\n@\\u0070 = 'x'", "SET @\\\"p\\\" = 'x'"] {
            assert!(sets_any_within(&format!("{text}{set}"), &vars), "{set}");
            assert!(sets_any_within(&format!("{set}; {text}"), &vars), "{set}");
        }
        assert!(sets_any_within("the user's SET @other = 'x'", &[HIDDEN.to_owned()].into()));
    }

    #[test]
    fn hidden_by_1_16() {
        // What 1.16.0 kept (read with its own code): a value without quotes hidden to the
        // end; with quotes, the quotes kept.
        for t in [
            "CREATE USER x IDENTIFIED BY ***",
            "SET @a = 1; CREATE USER x IDENTIFIED BY ***",
            "CREATE USER x IDENTIFIED WITH caching_sha2_password BY ***",
            "GRANT ALL ON *.* TO x IDENTIFIED BY ***",
            "ALTER USER x IDENTIFIED BY ***",
            "ALTER USER x IDENTIFIED BY '***' REPLACE ***",
            "ALTER ROLE x WITH PASSWORD ***",
            "SET PASSWORD = PASSWORD(***",
            "SET PASSWORD FOR 'x'@'%' = PASSWORD(***",
            "ALTER USER x IDENTIFIED VIA ed25519 USING PASSWORD(***",
            "SET @s = CONCAT('CREATE USER x IDENTIFIED BY '***",
            "SET @s = CONCAT(\"ALTER USER x IDENTIFIED BY '***",
            "SET @s = CONCAT('ALTER ROLE x PASSWORD '***",
            "SET @s = 'CREATE USER x IDENTIFIED BY '***",
            "SET PASSWORD = ***  ",
        ] {
            assert!(old_hidden(t), "{t}");
            assert_eq!(old_password_vars(t), set(&[HIDDEN]), "{t}");
        }
        for t in [
            "CREATE USER x IDENTIFIED BY '***'",
            "SET PASSWORD = '***'",
            "ALTER USER x IDENTIFIED BY '***' REPLACE '***'",
            "AUTH ***",
            "SELECT '***'",
            "SELECT 1 -- ***",
            "SELECT a *** b",
            "CREATE USER x IDENTIFIED BY @p",
        ] {
            assert!(!old_hidden(t), "{t}");
        }
        // With one of them hidden: every variable set to a value with a string in it.
        let hidden: HashSet<String> = [HIDDEN.to_owned()].into();
        for (t, want) in [
            ("SET @p = 'x'", true),
            ("set @P := \"x\"", true),
            ("SET @a = 1, @p = CONCAT('x', @b)", true),
            ("SELECT @p := 'x'", true),
            ("SELECT 'x' INTO @p", true),
            // A value read from a table is not a string written there.
            ("SELECT secret INTO @p FROM vault WHERE name = 'db'", false),
            ("SET @uid = 5", false),
            ("SET @a = @b", false),
            ("SELECT id INTO @uid FROM t WHERE id = 5", false),
            ("SELECT @n := COUNT(*) FROM t WHERE name = 'x'", false),
            ("SELECT * FROM t WHERE name = 'x' AND id = @uid", false),
            ("SET PASSWORD = 'x'", false),
        ] {
            assert_eq!(sets_any(t, &hidden), want, "{t}");
        }
        assert!(!sets_any("SET @p = 'x'", &["q".to_owned()].into()));
    }

    #[test]
    fn a_quote_read_both_ways() {
        // NO_BACKSLASH_ESCAPES ends the string at the second quote, the default reading at the
        // third: either way the variable is found.
        assert_eq!(password_vars(r"SELECT 'a\'; CREATE USER x IDENTIFIED BY @p; -- '"), set(&["p"]));
        assert_eq!(assigned_vars(r"SELECT 'a\'; SET @p = 'x'; -- '"), set(&["p"]));
    }

    #[test]
    fn noted_per_connection() {
        let u = Used::default();
        assert!(!u.note("c1", &[], "SET @p = 'x'"));
        assert!(!u.note("c1", &set(&["p"]), "CREATE USER x IDENTIFIED BY @p"));
        assert!(u.note("c1", &[], "SET @P = 'y'"), "set after it was used: still taken");
        assert!(!u.note("c2", &[], "SET @p = 'y'"), "another connection");
        assert!(!u.note("c1", &[], "SET @uid = 5"));
        assert_eq!(u.known("c1"), HashSet::from(["p".to_owned()]));
        assert!(u.known("c3").is_empty());
        // For the backup records: used here, or set here and used before.
        let none = HashSet::new();
        assert_eq!(to_forget(&["CREATE USER x IDENTIFIED BY @a"], &none), HashSet::from(["a".to_owned()]));
        assert_eq!(to_forget(&["UPDATE t SET a = (@p := 1)", "UPDATE t SET b = (@uid := 1)"], &u.known("c1")), HashSet::from(["p".to_owned()]));
        assert!(to_forget(&["UPDATE t SET a = (@p := 1)"], &none).is_empty());
    }
}
