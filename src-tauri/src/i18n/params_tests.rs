//! `tr!` / `tra!` fill placeholders by name at run time, so a name that doesn't match (after
//! a rename, a typo, a missed argument) compiles and leaves `{name}` in the text. This test
//! reads every `tr!` / `tra!` / `trs!` / `tras!` call in `src/` and compares the arguments
//! with the entry's placeholders.
//!
//! - With arguments: the argument names are exactly the placeholders of the entry, in both
//!   languages. A literal brace in such an entry is written `{{` / `}}`.
//! - Without arguments (`trs!(X)`, `tr!(X)`): the text is shown as written, so it has no
//!   placeholders and no `{{` / `}}`. A literal `{name}` meant for the reader (a file name
//!   template field, say) is listed in [`LITERAL_BRACES`] with the reason.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

/// Entries shown as written whose `{name}` is text for the reader, not a placeholder.
const LITERAL_BRACES: &[(&str, &str)] = &[
    (
        "AGENT_MCP_VALUES_SHOULD_VALUE_LABEL_1_PENDING",
        "shows agents the JSON shape [{value, label}] of a notes argument",
    ),
    ("DATAGEN_KEY_PATTERN_NEEDS_SEQ_UUID", "names the {seq} and {uuid} fields of Redis key patterns"),
    ("DATAGEN_EXAMPLE_USER_SEQ_SESSION_UUID", "shows key patterns with the {seq} and {uuid} fields"),
];

/// The top-level placeholders of `text`: `{name}` and `{name, plural, …}`, not `{{`.
pub(super) fn placeholders(text: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    let b = text.as_bytes();
    let (mut i, mut depth) = (0, 0usize);
    while i < b.len() {
        match b[i] {
            b'{' if b.get(i + 1) == Some(&b'{') && depth == 0 => i += 2,
            b'}' if b.get(i + 1) == Some(&b'}') && depth == 0 => i += 2,
            b'{' => {
                if depth == 0 {
                    let rest = &text[i + 1..];
                    let n = rest
                        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                        .unwrap_or(rest.len());
                    let starts = rest.chars().next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_');
                    if n > 0 && starts && matches!(rest[n..].chars().next(), Some('}') | Some(',')) {
                        out.insert(rest[..n].to_owned());
                    }
                }
                depth += 1;
                i += 1;
            }
            b'}' => {
                depth = depth.saturating_sub(1);
                i += 1;
            }
            _ => i += 1,
        }
    }
    out
}

/// End of a string literal starting at `i` (`"…"` or `r#"…"#`), or `None`.
fn skip_string(s: &[u8], i: usize) -> Option<usize> {
    if s[i] == b'"' {
        let mut j = i + 1;
        while j < s.len() {
            match s[j] {
                b'\\' => j += 2,
                b'"' => return Some(j + 1),
                _ => j += 1,
            }
        }
        return Some(s.len());
    }
    if s[i] == b'r' && matches!(s.get(i + 1), Some(b'"') | Some(b'#')) {
        let mut j = i + 1;
        let mut hashes = 0;
        while s.get(j) == Some(&b'#') {
            hashes += 1;
            j += 1;
        }
        if s.get(j) != Some(&b'"') {
            return None;
        }
        let close: Vec<u8> = std::iter::once(b'"').chain(std::iter::repeat_n(b'#', hashes)).collect();
        let mut k = j + 1;
        while k + close.len() <= s.len() {
            if s[k..k + close.len()] == close[..] {
                return Some(k + close.len());
            }
            k += 1;
        }
        return Some(s.len());
    }
    None
}

/// A call: the macro, the entry, the arguments (each as written), its line.
struct Call {
    mac: &'static str,
    key: String,
    args: Vec<String>,
    line: usize,
}

fn calls(src: &str) -> Vec<Call> {
    let b = src.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        if let Some(end) = skip_string(b, i) {
            i = end;
            continue;
        }
        if b[i] == b'/' && b.get(i + 1) == Some(&b'/') {
            i = b[i..].iter().position(|&c| c == b'\n').map_or(b.len(), |n| i + n);
            continue;
        }
        let mac = ["tras!(", "tra!(", "trs!(", "tr!("]
            .into_iter()
            .find(|m| b[i..].starts_with(m.as_bytes()) && (i == 0 || !(b[i - 1].is_ascii_alphanumeric() || b[i - 1] == b'_')));
        let Some(mac) = mac else {
            i += 1;
            continue;
        };
        let line = src[..i].matches('\n').count() + 1;
        let start = i + mac.len();
        // The arguments, split at top-level commas.
        let (mut j, mut depth, mut cur, mut parts) = (start, 1usize, String::new(), Vec::new());
        while j < b.len() && depth > 0 {
            if let Some(end) = skip_string(b, j) {
                cur.push_str(&src[j..end]);
                j = end;
                continue;
            }
            let c = b[j];
            match c {
                b'(' | b'[' | b'{' => depth += 1,
                b')' | b']' | b'}' => depth -= 1,
                _ => {}
            }
            if depth == 0 {
                break;
            }
            if c == b',' && depth == 1 {
                parts.push(std::mem::take(&mut cur));
            } else {
                let ch = src[j..].chars().next().unwrap();
                cur.push(ch);
                j += ch.len_utf8() - 1;
            }
            j += 1;
        }
        if !cur.trim().is_empty() {
            parts.push(cur);
        }
        let mut parts = parts.into_iter().map(|p| p.trim().to_owned());
        let key = parts.next().unwrap_or_default();
        // `macro_rules!` bodies use `$m` and friends: not a call.
        if key.chars().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_') && !key.is_empty() {
            out.push(Call {
                mac: mac.trim_end_matches("!("),
                key,
                args: parts.filter(|p| !p.is_empty()).collect(),
                line,
            });
        }
        i = start;
    }
    out
}

/// The argument's name: `name = expr` or `name`.
fn arg_name(arg: &str) -> Option<&str> {
    let n = arg
        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .unwrap_or(arg.len());
    let (name, rest) = arg.split_at(n);
    let rest = rest.trim_start();
    let ok = !name.is_empty() && (rest.is_empty() || (rest.starts_with('=') && !rest.starts_with("==")));
    ok.then_some(name)
}

fn rs_files(dir: &Path, out: &mut Vec<std::path::PathBuf>) {
    for e in std::fs::read_dir(dir).unwrap().flatten() {
        let p = e.path();
        if p.is_dir() {
            if !p.ends_with("i18n/msg") {
                rs_files(&p, out);
            }
        } else if p.extension().is_some_and(|x| x == "rs") {
            out.push(p);
        }
    }
}

#[test]
fn placeholders_are_read_like_format_does() {
    let p = |t: &str| placeholders(t).into_iter().collect::<Vec<_>>();
    assert_eq!(p("a {x} b {y_2}"), ["x", "y_2"]);
    assert_eq!(p("{n, plural, one {# row} other {# rows}} in {t}"), ["n", "t"]);
    assert_eq!(p("字段 {{{other}}}"), ["other"]);
    assert_eq!(p("{{a}} {\"$array\": 1} {类型} {int 1 100}"), Vec::<String>::new());
}

#[test]
fn calls_are_read_with_their_arguments() {
    let src = r#"
        let a = tr!(K_ONE, name, count = n.len(), what = f("x, y"));
        // tr!(K_COMMENTED, x)
        let s = "tr!(K_IN_STRING, x)";
        let b = trs!(K_TWO);
        let c = tra!(
            K_THREE,
            items = list.iter().map(|x| (x, 1)).collect::<Vec<_>>().join(", ")
        );
    "#;
    let cs = calls(src);
    let seen: Vec<(String, Vec<String>)> = cs
        .iter()
        .map(|c| (format!("{}!{}", c.mac, c.key), c.args.iter().map(|a| arg_name(a).unwrap_or("?").to_owned()).collect()))
        .collect();
    assert_eq!(
        seen,
        [
            ("tr!K_ONE".to_owned(), vec!["name".to_owned(), "count".into(), "what".into()]),
            ("trs!K_TWO".to_owned(), vec![]),
            ("tra!K_THREE".to_owned(), vec!["items".to_owned()]),
        ]
    );
}

#[test]
fn every_call_fills_exactly_the_placeholders_of_its_entry() {
    let entries: BTreeMap<&str, &crate::i18n::Msg> = super::msg::all().into_iter().map(|m| (m.key, m)).collect();
    let literal: BTreeMap<&str, &str> = LITERAL_BRACES.iter().copied().collect();
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    rs_files(&root, &mut files);
    let mut problems = Vec::new();
    let mut used_literal = BTreeSet::new();
    let mut n = 0;
    for f in files {
        let rel = f.strip_prefix(&root).unwrap().display().to_string();
        let src = std::fs::read_to_string(&f).unwrap();
        for c in calls(&src) {
            let at = format!("{rel}:{} {}!({})", c.line, c.mac, c.key);
            let Some(m) = entries.get(c.key.as_str()) else {
                problems.push(format!("{at}: no such entry"));
                continue;
            };
            n += 1;
            let (zh, en) = (placeholders(m.zh), placeholders(m.en));
            if zh != en {
                problems.push(format!("{at}: placeholders differ: zh {zh:?}, en {en:?}"));
            }
            if c.args.is_empty() {
                if m.zh.contains("{{") || m.zh.contains("}}") || m.en.contains("{{") || m.en.contains("}}") {
                    problems.push(format!("{at}: shown as written, so {{{{ / }}}} would show doubled"));
                }
                if !zh.is_empty() || !en.is_empty() {
                    if literal.contains_key(m.key) {
                        used_literal.insert(m.key);
                    } else {
                        problems.push(format!(
                            "{at}: no arguments for {:?} (pass them, or list the entry in LITERAL_BRACES with the reason)",
                            zh.union(&en).collect::<Vec<_>>()
                        ));
                    }
                }
                continue;
            }
            let mut names = BTreeSet::new();
            for a in &c.args {
                match arg_name(a) {
                    Some(name) => {
                        names.insert(name.to_owned());
                    }
                    None => problems.push(format!("{at}: argument `{a}` has no name")),
                }
            }
            let want: BTreeSet<String> = zh.union(&en).cloned().collect();
            if names != want {
                problems.push(format!(
                    "{at}: arguments {:?}, placeholders {:?}",
                    names.iter().collect::<Vec<_>>(),
                    want.iter().collect::<Vec<_>>()
                ));
            }
        }
    }
    for (key, _) in LITERAL_BRACES {
        if !used_literal.contains(key) {
            problems.push(format!("LITERAL_BRACES lists {key}, which no call shows as written with a {{name}}"));
        }
    }
    assert!(n > 2000, "only {n} calls found: is the scan reading the files?");
    assert!(problems.is_empty(), "{} problems:\n{}", problems.len(), problems.join("\n"));
}
