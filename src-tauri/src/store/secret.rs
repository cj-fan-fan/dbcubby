//! Whether a text may hold a password (1.17.0): the one question asked before a text is kept
//! (query history, backup records, agent activity, Q&A history, scheduled runs, drafts, the
//! Redis console's ↑ / ↓ history) or sent (to an AI, in a report).
//!
//! The answer is all or nothing. A text that may hold a password isn't kept or sent at all
//! ([`NOT_KEPT`] in its place, or the request stops); a text kept or sent is exactly what was
//! typed. Nothing is hidden inside a text any more: where a password starts and ends is a guess,
//! and a wrong guess kept the rest of it (`{"smtp.password"***"Hq7zXv"}`).
//!
//! A text may hold one when any of these says so:
//! - the rules of any kind ([`super::redact::redact`]): they would change it — every kind's, not
//!   only those of the connection it was typed for;
//! - the loose rules ([`super::loose`]): plain text, any dialect, comments and prose too;
//!
//! each over the text as typed and over it normalized ([`normalized`]): Unicode NFKC (full-width
//! `ｐａｓｓｗｏｒｄ`, `：`, `＝` to ASCII, no-break spaces to spaces), zero-width characters
//! taken out, `%XX` escapes read. A wrong "yes" costs one history entry, one AI request, one
//! draft; so the rules would rather say yes.
//!
//! Once 1.17.0 is released, a change to these rules raises `SCRUB_RULES` in `store::history` and
//! `agent::log` by 1: what 1.17.0 kept as typed is read again then.
//!
//! A server's error message isn't read by these rules (its own words — `password authentication
//! failed`, `(using password: YES)` — aren't a password): see [`server_error`].

use std::borrow::Cow;

use unicode_normalization::UnicodeNormalization;

use super::loose;
pub use super::redact::NOT_KEPT;
use super::redact::{redact, MASK};
use crate::drivers::DbKind;

/// Every kind: each one's rules read every text.
const ALL: [DbKind; 5] = [DbKind::Postgres, DbKind::Mysql, DbKind::Sqlite, DbKind::Mongodb, DbKind::Redis];

/// Whether `text` may hold a password: the one check, by every kind's rules and the loose ones.
/// Anything may be pasted into any kind's editor (an ODBC line into MySQL's, a `db.auth(…)` into
/// PostgreSQL's), so what decides is the text alone, not the kind it was typed in (since 1.17.0;
/// before it, a kind's own rules only).
pub fn has_secret_any(text: &str) -> bool {
    if text.is_empty() || text == NOT_KEPT {
        return false;
    }
    let one = |t: &str| loose::looks_like_secret(t) || ALL.iter().any(|&k| changed_by(k, t));
    one(text) || normalized(text).is_some_and(|n| one(&n))
}

/// [`has_secret_any`]: `kind` is where `text` was typed, and no longer changes the answer (the
/// callers say it, and the answer is the same for every kind).
pub fn has_secret(_kind: DbKind, text: &str) -> bool {
    has_secret_any(text)
}

fn changed_by(kind: DbKind, text: &str) -> bool {
    let r = redact(kind, text);
    !r.secrets.is_empty() || r.text != text
}

/// `text` as it is, or [`NOT_KEPT`] when it may hold a password ([`has_secret_any`]).
pub fn kept_any(text: &str) -> String {
    if has_secret_any(text) { NOT_KEPT.to_owned() } else { text.to_owned() }
}

/// [`kept_any`] (`kind`: where it was typed; see [`has_secret`]).
pub fn kept(_kind: DbKind, text: &str) -> String {
    kept_any(text)
}

/// [`kept_any`] (the kind maybe unknown; see [`has_secret`]).
pub fn kept_of(_kind: Option<DbKind>, text: &str) -> String {
    kept_any(text)
}

/// Whether a text an earlier version kept is let stay: not when it may hold a password by
/// today's rules ([`has_secret_any`]), nor when it has a password word and `***` (that version
/// hid something there, and where it hid it was a guess). `kind`: where it was typed, maybe
/// unknown; see [`has_secret`].
pub fn old_has_secret(_kind: Option<DbKind>, text: &str) -> bool {
    text != NOT_KEPT && (has_secret_any(text) || old_masked(text))
}

/// A text an earlier version hid something in: `***` with a password word (`password=***`,
/// `IDENTIFIED BY '***'`, `AUTH ***`, `"smtp.password"***"…"`). Also for server messages, which
/// today's rules don't read.
pub fn old_masked(text: &str) -> bool {
    text.contains(MASK) && (loose::has_password_word(text) || normalized(text).is_some_and(|n| loose::has_password_word(&n)))
}

/// The text the rules read a second time: NFKC, zero-width characters out, `%XX` read (when
/// it is a printable ASCII character). `None` when that changes nothing.
pub fn normalized(text: &str) -> Option<String> {
    let wide = !text.is_ascii();
    let pct = has_escape(text.as_bytes());
    if !wide && !pct {
        return None;
    }
    let mut s: Cow<str> = Cow::Borrowed(text);
    if wide {
        s = Cow::Owned(text.nfkc().filter(|&c| !zero_width(c)).collect());
    }
    if pct {
        s = Cow::Owned(unescape(&s));
    }
    (s != text).then(|| s.into_owned())
}

fn zero_width(c: char) -> bool {
    matches!(c, '\u{00ad}' | '\u{034f}' | '\u{180e}' | '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{2064}' | '\u{2066}'..='\u{2069}' | '\u{feff}')
}

fn hex(c: u8) -> Option<u8> {
    (c as char).to_digit(16).map(|d| d as u8)
}

/// `%XX` at `i` read as a printable ASCII character.
fn escape_at(b: &[u8], i: usize) -> Option<u8> {
    if b.get(i) != Some(&b'%') {
        return None;
    }
    let v = hex(*b.get(i + 1)?)? * 16 + hex(*b.get(i + 2)?)?;
    (0x20..0x7f).contains(&v).then_some(v)
}

fn has_escape(b: &[u8]) -> bool {
    (0..b.len()).any(|i| escape_at(b, i).is_some())
}

fn unescape(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if let Some(v) = escape_at(b, i) {
            out.push(v);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    // Only ASCII went in for `%XX`: the text stays UTF-8.
    String::from_utf8(out).unwrap_or_else(|_| s.to_owned())
}

/// A server's error message as it is kept (query history, scheduled runs, agent activity, the
/// report). Not read by the password rules; two exact things are done to it:
/// - the part where the server repeats what was typed is cut to `…`: MySQL's `near '…' at line
///   n`, PostgreSQL's / SQLite's `near "…"` (`在 "…" 或附近的`), PostgreSQL's `LINE n: …` and
///   its `^` line, Redis' `with args beginning with: …` and `ACL SETUSER modifier '…'` — a
///   statement whose password the rules don't see (a mistyped `IDENTIFED BY`, `AUHT`, `ACL
///   SETUSER u on hunter2` without its `>`) has it in there;
/// - `user:password@` of URLs and `password=…` hidden ([`crate::project::diagnose::mask_urls`]).
///
/// A message about a statement that may hold a password isn't kept at all: the caller keeps
/// [`NOT_KEPT`] (or only the error's code) instead.
pub fn server_error(msg: &str) -> String {
    crate::project::diagnose::mask_urls(&cut_echo(msg))
}

fn cut_echo(m: &str) -> String {
    let mut out: Vec<String> = Vec::new();
    let mut caret_next = false;
    for line in m.split('\n') {
        let t = line.strip_suffix('\r').unwrap_or(line);
        if caret_next && t.contains('^') && t.chars().all(|c| c == '^' || c.is_whitespace()) {
            caret_next = false;
            continue;
        }
        caret_next = false;
        if let Some(head) = line_n(t) {
            out.push(format!("{head}\u{2026}"));
            caret_next = true;
            continue;
        }
        out.push(cut_line(t));
    }
    out.join("\n")
}

/// `LINE 3: ` of `LINE 3: ALTER ROLE …` (PostgreSQL), with the spaces before it.
fn line_n(t: &str) -> Option<&str> {
    let lead = t.len() - t.trim_start().len();
    let rest = t[lead..].strip_prefix("LINE ")?;
    let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
    if digits == 0 || !rest[digits..].starts_with(':') {
        return None;
    }
    let end = lead + 5 + digits + 1;
    Some(&t[..if t[end..].starts_with(' ') { end + 1 } else { end }])
}

fn cut_line(t: &str) -> String {
    let mut t = t.to_owned();
    // Redis: `ERR unknown command 'AUHT', with args beginning with: 'hunter2' `
    const ARGS: &str = "with args beginning with:";
    if let Some(i) = t.to_ascii_lowercase().find(ARGS) {
        t = format!("{} \u{2026}", &t[..i + ARGS.len()]);
    }
    // Redis: `ERR Error in ACL SETUSER modifier 'hunter2': Syntax error` (`ACL SETUSER u on
    // hunter2`, the `>` left out)
    const ACL: &str = "ACL SETUSER modifier '";
    if let Some(i) = t.find(ACL) {
        let s = i + ACL.len();
        let end = t[s..].rfind("': ").map(|p| s + p);
        t = match end {
            Some(e) => format!("{}\u{2026}{}", &t[..s], &t[e..]),
            None => format!("{}\u{2026}", &t[..s]),
        };
    }
    // MySQL: `… near 'IDENTIFED BY 'hunter2'' at line 1`
    if let Some(i) = t.find("near '") {
        let s = i + 6;
        let end = t[s..].rfind("' at line ").map(|p| s + p).or_else(|| t[s..].rfind('\'').map(|p| s + p).filter(|&p| p > s));
        t = match end {
            Some(e) => format!("{}\u{2026}{}", &t[..s], &t[e..]),
            None => format!("{}\u{2026}", &t[..s]),
        };
    }
    // PostgreSQL, SQLite: `syntax error at or near "hunter2"`, `near "IDENTIFED": syntax error`
    if let Some(i) = t.find("near \"") {
        let s = i + 6;
        t = match t[s..].rfind('"').map(|p| s + p) {
            Some(e) => format!("{}\u{2026}{}", &t[..s], &t[e..]),
            None => format!("{}\u{2026}", &t[..s]),
        };
    }
    // PostgreSQL in Chinese: `语法错误 在 "hunter2" 或附近的`
    const NEAR_ZH: &str = "\u{6216}\u{9644}\u{8fd1}";
    if let Some(z) = t.find(NEAR_ZH) {
        let before = &t[..z];
        if let Some(close) = before.rfind('"') {
            if let Some(open) = before[..close].rfind('"') {
                t = format!("{}\u{2026}{}", &t[..open + 1], &t[close..]);
            }
        }
    }
    t
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalized_reads_wide_letters_zero_width_and_escapes() {
        assert_eq!(normalized("-- \u{ff50}\u{ff41}\u{ff53}\u{ff53}\u{ff57}\u{ff4f}\u{ff52}\u{ff44}\u{ff1d}x").as_deref(), Some("-- password=x"));
        assert_eq!(normalized("pass\u{200b}word\u{ff1a}x").as_deref(), Some("password:x"));
        assert_eq!(normalized("pass%77ord%3Dx").as_deref(), Some("password=x"));
        assert_eq!(normalized("SELECT 1"), None);
        // `%ab` isn't printable ASCII: left.
        assert_eq!(normalized("LIKE '%ab%'"), None);
        // 中文
        assert_eq!(normalized("-- 中文"), None);
    }

    #[test]
    fn not_kept_is_not_a_password() {
        assert!(!has_secret_any(NOT_KEPT));
        assert!(!old_has_secret(None, NOT_KEPT));
        assert_eq!(kept(DbKind::Mysql, NOT_KEPT), NOT_KEPT);
    }

    #[test]
    fn server_errors_lose_what_they_repeat() {
        assert_eq!(
            server_error("You have an error in your SQL syntax; check the manual for the right syntax to use near 'IDENTIFED BY 'hunter2'' at line 1"),
            "You have an error in your SQL syntax; check the manual for the right syntax to use near '\u{2026}' at line 1"
        );
        assert_eq!(server_error("syntax error at or near \"'hunter2'\""), "syntax error at or near \"\u{2026}\"");
        assert_eq!(server_error("near \"IDENTIFED\": syntax error"), "near \"\u{2026}\": syntax error");
        assert_eq!(server_error("ERR unknown command 'AUHT', with args beginning with: 'hunter2' "), "ERR unknown command 'AUHT', with args beginning with: \u{2026}");
        assert_eq!(server_error("ERR Error in ACL SETUSER modifier 'hunter2': Syntax error"), "ERR Error in ACL SETUSER modifier '\u{2026}': Syntax error");
        assert_eq!(server_error("ERR Error in ACL SETUSER modifier 'hun'ter2"), "ERR Error in ACL SETUSER modifier '\u{2026}");
        assert_eq!(
            server_error("syntax error at or near \"IDENTIFED\"\nLINE 1: ALTER ROLE app IDENTIFED 'hunter2'\n                       ^"),
            "syntax error at or near \"\u{2026}\"\nLINE 1: \u{2026}"
        );
        assert_eq!(server_error("\u{8bed}\u{6cd5}\u{9519}\u{8bef} \u{5728} \"hunter2\" \u{6216}\u{9644}\u{8fd1}\u{7684}"), "\u{8bed}\u{6cd5}\u{9519}\u{8bef} \u{5728} \"\u{2026}\" \u{6216}\u{9644}\u{8fd1}\u{7684}");
        assert_eq!(server_error("could not connect to postgres://app:hunter2@db/x"), "could not connect to postgres://app:****@db/x");
        // Its own words stay: 密码
        for m in ["password authentication failed for user \"app\"", "Access denied for user 'root'@'localhost' (using password: YES)", "NOAUTH Authentication required."] {
            assert_eq!(server_error(m), m);
        }
    }
}
