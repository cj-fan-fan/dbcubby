//! No Chinese in string or char literals of `src/` outside the dictionaries (`i18n/msg/`),
//! tests and [`ALLOWLIST`]. Human-facing text goes through `tr!` / `trs!`.

use std::collections::BTreeMap;
use std::path::Path;

/// Files that may keep Chinese literals, how many, and why. Only text that must stay Chinese:
/// words matched against data, generated sample data, and some of what agents read (tool
/// descriptions, constants). MCP replies and refusals are in `msg/agent_mcp.rs` and made with
/// `tra!` / `tras!`: always Chinese, as in 1.9.0, and shown translated in the activity panel.
/// The count is exact, so a new literal (or a removed one) fails the test until this list is
/// updated.
const ALLOWLIST: &[(&str, usize, &str)] = &[
    ("datagen/words.rs", 473, "word lists for generated Chinese sample data (names, cities, sentences)"),
    ("datagen/gen.rs", 6, "formats generated Chinese addresses and company names; parses 是/否 in sample values"),
    ("datagen/plan.rs", 16, "matches Chinese table and column names (商品, 手机, 性别…) to pick a generator; 男/女 are generated values"),
    ("ai/mask.rs", 4, "函数 and the 「」 quotes in error messages from servers that answer in Chinese: such errors are hidden like English ones"),
    ("notes/markdown.rs", 2, "、 and ： separators in notes Markdown exported in Chinese (1.9.0 files and Chinese-UI exports), read back in any UI language"),
    ("find/mod.rs", 1, "the full-width comma typed between table name patterns (Chinese input method), read like a comma"),
    ("store/loose.rs", 120, "the words for a password (mima, kouling, miyao), the words between one and its value (shi, wei, dou shi, gai cheng, she wei, tong yi yong…), the full-width punctuation around one, and the units and ranges after a number that make it a length (wei, ge, zi fu, yi shang, dao…, hou liu wei), so that a password written in Chinese prose is found too and a rule about one is not"),
    ("store/secret.rs", 1, "或附近 of PostgreSQL's errors in Chinese (`在 \"…\" 或附近的`): the part that repeats the statement is cut there too, like `at or near \"…\"`"),
    ("update/kind.rs", 2, "errors printed while building, by build.rs, which include!s this file: for whoever runs the packaging scripts, like build.rs's own messages"),
    ("report/mod.rs", 1, "WITHHELD, written in the report (which is in English) in both languages in place of an error text that may hold a password"),
    ("store/redact.rs", 11, "full-width quotes, colons, commas and brackets typed by mistake around a password, so that it is hidden all the same; NOT_KEPT, stored in both languages so it doesn't follow the language of the day it was written"),
    ("transfer/infer.rs", 7, "recognises Chinese booleans and dates (是/否/真/假, 年月日) in imported files"),
    ("agent/access.rs", 9, "level labels sent to agents; Chinese column-name hints for sensitive columns (身份证, 手机…)"),
    ("agent/guard/sql.rs", 2, "U+3000 and U+FFA0 are blanks the statement check refuses (written as escapes: they are invisible)"),
    ("agent/notetools.rs", 1, "the note on notes data added to MCP results for agents (a const; MCP text stays Chinese)"),
    ("agent/output.rs", 3, "notes added to MCP results for agents"),
    ("agent/sensitive.rs", 4, "[已隐藏] is the value agents see; 「」 are quotes the statement check pairs up, and 「 starts a value MongoDB error messages lose"),
    ("agent/server.rs", 1, "MCP server instructions for agents"),
    ("agent/relay.rs", 4, "MCP answers for agents when DBCubby quit, was updated or came back under them, each in both languages"),
    ("agent/shim.rs", 14, "MCP errors for agents when DBCubby isn’t reachable"),
    ("i18n/mod.rs", 13, "join_sentences: no space after the full-width stops and brackets only Chinese text ends with; as_sentence: no stop added after a full-width one (written as escapes)"),
    ("agent/tools.rs", 55, "MCP tool and parameter descriptions for agents"),
    ("health/classify.rs", 8, "health check (1.13.0): Chinese column names matched to pick columns to sample (密码, 手机, 身份证, 卡号, 邮箱…) and to leave out password hint columns (提示)"),
    ("health/sample.rs", 1, "health check (1.13.0): the same Chinese column-name words in the pattern that picks sampled columns"),
];

fn has_cjk(s: &str) -> bool {
    s.chars().any(|c| {
        ('\u{4e00}'..='\u{9fff}').contains(&c)
            || ('\u{3000}'..='\u{303f}').contains(&c)
            || ('\u{ff00}'..='\u{ffef}').contains(&c)
    })
}

/// `\u{…}` escapes in `text` (a literal's source, not raw) that stand for Chinese: writing
/// a character as an escape must not get it past the scan.
fn escaped_cjk(text: &str) -> bool {
    let mut rest = text;
    while let Some(i) = rest.find("\\u{") {
        rest = &rest[i + 3..];
        let Some(end) = rest.find('}') else { break };
        let c = u32::from_str_radix(&rest[..end].replace('_', ""), 16)
            .ok()
            .and_then(char::from_u32);
        if c.is_some_and(|c| has_cjk(&c.to_string())) {
            return true;
        }
    }
    false
}

/// String and char literals with Chinese in them, as (line, text), outside comments and
/// `#[cfg(test)]` items.
fn chinese_literals(src: &str) -> Vec<(usize, String)> {
    literals(src, |text, raw| has_cjk(text) || (!raw && escaped_cjk(text)))
}

/// The literals `wanted(text, is raw)` picks.
fn literals(src: &str, wanted: impl Fn(&str, bool) -> bool) -> Vec<(usize, String)> {
    let b: Vec<char> = src.chars().collect();
    let mut out = Vec::new();
    let (mut i, mut line) = (0, 1);
    // `#[cfg(test)]` seen: skip the next item (up to its `;`, or its `{ … }`).
    let mut pending = false;
    let mut skip_depth = 0usize;
    let ident = |c: char| c.is_alphanumeric() || c == '_';
    while i < b.len() {
        let c = b[i];
        let next = b.get(i + 1).copied();
        let mut literal: Option<(usize, String)> = None;
        let mut raw = false;
        if c == '\n' {
            line += 1;
            i += 1;
            continue;
        }
        if c == '/' && next == Some('/') {
            while i < b.len() && b[i] != '\n' {
                i += 1;
            }
            continue;
        }
        if c == '/' && next == Some('*') {
            let mut depth = 0;
            while i < b.len() {
                if b[i] == '/' && b.get(i + 1) == Some(&'*') {
                    depth += 1;
                    i += 2;
                } else if b[i] == '*' && b.get(i + 1) == Some(&'/') {
                    depth -= 1;
                    i += 2;
                    if depth == 0 {
                        break;
                    }
                } else {
                    if b[i] == '\n' {
                        line += 1;
                    }
                    i += 1;
                }
            }
            continue;
        }
        let prefix_ok = i == 0 || !ident(b[i - 1]);
        // Raw strings: r"…", r#"…"#, br"…".
        let raw_at = if prefix_ok && c == 'r' {
            Some(i + 1)
        } else if prefix_ok && c == 'b' && next == Some('r') {
            Some(i + 2)
        } else {
            None
        };
        if let Some(mut j) = raw_at {
            let mut hashes = 0;
            while b.get(j) == Some(&'#') {
                hashes += 1;
                j += 1;
            }
            if b.get(j) == Some(&'"') {
                let start_line = line;
                let mut k = j + 1;
                let mut text = String::new();
                loop {
                    if k >= b.len() {
                        break;
                    }
                    if b[k] == '"' && (0..hashes).all(|h| b.get(k + 1 + h) == Some(&'#')) {
                        k += 1 + hashes;
                        break;
                    }
                    if b[k] == '\n' {
                        line += 1;
                    }
                    text.push(b[k]);
                    k += 1;
                }
                literal = Some((start_line, text));
                raw = true;
                i = k;
            }
        }
        if literal.is_none() && (c == '"' || (prefix_ok && c == 'b' && next == Some('"'))) {
            let start_line = line;
            let mut k = if c == 'b' { i + 2 } else { i + 1 };
            let mut text = String::new();
            while k < b.len() && b[k] != '"' {
                if b[k] == '\\' {
                    text.push(b[k]);
                    k += 1;
                }
                if k < b.len() {
                    if b[k] == '\n' {
                        line += 1;
                    }
                    text.push(b[k]);
                    k += 1;
                }
            }
            literal = Some((start_line, text));
            i = k + 1;
        }
        if literal.is_none() && c == '\'' {
            // A char literal ('x', '\n', '\u{…}'), or a lifetime / label ('a).
            if next == Some('\\') {
                let mut k = i + 2;
                while k < b.len() && b[k] != '\'' {
                    k += 1;
                }
                literal = Some((line, b[i + 1..k].iter().collect()));
                i = k + 1;
            } else if b.get(i + 2) == Some(&'\'') {
                literal = Some((line, b[i + 1].to_string()));
                i += 3;
            } else {
                i += 1;
                continue;
            }
        }
        if let Some((l, text)) = literal {
            if skip_depth == 0 && wanted(&text, raw) {
                out.push((l, text));
            }
            continue;
        }
        if c == '#'
            && b[i..].starts_with(&['#', '[', 'c', 'f', 'g', '(', 't', 'e', 's', 't', ')', ']'])
        {
            if skip_depth == 0 {
                pending = true;
            }
            i += 12;
            continue;
        }
        match c {
            '{' if skip_depth > 0 => skip_depth += 1,
            '}' if skip_depth > 0 => skip_depth -= 1,
            '{' if pending => {
                pending = false;
                skip_depth = 1;
            }
            ';' if pending => pending = false,
            _ => {}
        }
        i += 1;
    }
    out
}

type Found = BTreeMap<String, Vec<(usize, String)>>;

fn walk(dir: &Path, root: &Path, found: &mut Found) {
    walk_for(dir, root, found, &chinese_literals, true)
}

fn walk_for(dir: &Path, root: &Path, found: &mut Found, pick: &dyn Fn(&str) -> Vec<(usize, String)>, skip_msg: bool) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        let rel = path
            .strip_prefix(root)
            .unwrap()
            .to_string_lossy()
            .replace('\\', "/");
        if path.is_dir() {
            if rel != "i18n/msg" || !skip_msg {
                walk_for(&path, root, found, pick, skip_msg);
            }
            continue;
        }
        let name = path.file_name().unwrap().to_string_lossy();
        if !name.ends_with(".rs")
            || name == "tests.rs"
            || name.ends_with("_tests.rs")
            || rel == "i18n/scan.rs"
        {
            continue;
        }
        let lits = pick(&std::fs::read_to_string(&path).unwrap());
        if !lits.is_empty() {
            found.insert(rel, lits);
        }
    }
}

#[test]
fn no_chinese_outside_the_dictionaries() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut found = BTreeMap::new();
    walk(&root, &root, &mut found);
    let mut problems = Vec::new();
    for (file, lits) in &found {
        match ALLOWLIST.iter().find(|(f, _, _)| f == file) {
            Some((_, n, _)) if *n == lits.len() => {}
            Some((_, n, _)) => problems.push(format!(
                "{file}: {} Chinese literals, the allowlist says {n}:\n{}",
                lits.len(),
                lits.iter()
                    .map(|(l, t)| format!("  {l}: {t}"))
                    .collect::<Vec<_>>()
                    .join("\n")
            )),
            None => problems.extend(lits.iter().map(|(l, t)| format!("{file}:{l}: {t}"))),
        }
    }
    for (file, _, reason) in ALLOWLIST {
        assert!(
            !reason.trim().is_empty(),
            "{file}: allowlist entry without a reason"
        );
        if !found.contains_key(*file) {
            problems.push(format!(
                "{file}: in the allowlist but has no Chinese literals any more"
            ));
        }
    }
    assert!(
        problems.is_empty(),
        "Chinese text outside src/i18n/msg (use tr!/trs!, or add a reasoned ALLOWLIST entry):\n{}",
        problems.join("\n")
    );
}

#[test]
fn scanner_finds_literals_and_skips_tests_and_comments() {
    let src = "let a = \"\u{4e2d}\"; // \"\u{6587}\"\n/* \"\u{6587}\" */ let c = '\u{3001}'; let r = r#\"\u{4e2d}\"#;\nfn f<'a>(x: &'a str) {}\n#[cfg(test)]\nmod tests { fn t() { let _ = \"\u{4e2d}\"; } }\nlet d = \"\\u{4e2d}\";\n";
    let found = chinese_literals(src);
    assert_eq!(
        found,
        vec![
            (1, "\u{4e2d}".to_string()),
            (2, "\u{3001}".to_string()),
            (2, "\u{4e2d}".to_string()),
            (6, "\\u{4e2d}".to_string())
        ]
    );
}

/// Literals that may still say "DB Client", the name before 1.15.1, and why.
const OLD_NAME_ALLOWED: &[(&str, &str, &str)] = &[(
    "renamed.rs",
    "DB Client",
    "finds the old app next to this one and names it in the texts about the new name",
)];

/// 1.15.1: no text of the app says the old name any more — dictionaries and what agents and
/// AI models read included.
#[test]
fn the_old_name_is_gone() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut found = Found::new();
    // As a word of its own: "MongoDB client" is something else.
    let says = |text: &str| {
        let t = text.to_lowercase();
        t.match_indices("db client")
            .any(|(i, _)| !t[..i].ends_with(|c: char| c.is_alphanumeric()))
    };
    let pick = |src: &str| literals(src, |text, _| says(text));
    walk_for(&root, &root, &mut found, &pick, false);
    let mut left: Vec<(String, String)> = found
        .into_iter()
        .flat_map(|(f, l)| l.into_iter().map(move |(_, t)| (f.clone(), t)))
        .collect();
    for (file, text, reason) in OLD_NAME_ALLOWED {
        assert!(!reason.is_empty());
        let at = left.iter().position(|(f, t)| f == file && t == text);
        left.remove(at.unwrap_or_else(|| panic!("{file}: no longer has {text}")));
    }
    assert!(left.is_empty(), "the app is called DBCubby: {left:#?}");
    assert_eq!(crate::agent::paths::product_name(), "DBCubby");
}

/// What must keep its old spelling: changing any of these would lose the owner's connections,
/// passwords, backups or AI tools, or make files from earlier versions unreadable.
#[test]
fn names_that_must_not_change() {
    assert_eq!(crate::agent::paths::identifier(), "dev.dbclient.desktop");
    assert_eq!(env!("CARGO_PKG_NAME"), "db-client");
    assert_eq!(crate::agent::clients::SERVER_NAME, "dbclient");
    assert_eq!(crate::store::connfile::FORMAT, "db-client-connections");
    assert_eq!(crate::store::schema_snapshots::FORMAT, "dbclient-schema-snapshot");
    assert_eq!(crate::renamed::OLD_NAME, "DB Client");
}

/// Comments (`-- …`) of generated SQL that take something in without `sql_comment`, and why it
/// can't hold a line break.
const PLAIN_IN_COMMENTS: &[(&str, &str)] = &[
    ("COMMANDS_DATA_SYNC_INSERTED_INSERTED_UPDATED", "numbers"),
    ("COMMANDS_DATA_SYNC_ROLLED_BACK_PLANNED", "numbers"),
    ("COMMANDS_EACH_TABLE_BEGIN_READ_ONLY", "a number"),
    ("TRANSFER_DB_CLIENT_DATABASE_DUMP_SOURCE.dialect", "our own name for it"),
    ("TRANSFER_DB_CLIENT_DATABASE_DUMP_SOURCE.time", "a time"),
    ("TRANSFER_DB_CLIENT_DATABASE_DUMP_SOURCE.content", "our own words"),
    ("TRANSFER_DB_CLIENT_DATABASE_DUMP_SOURCE.tables", "a number"),
    ("TRANSFER_DB_CLIENT_DATABASE_DUMP_SOURCE.tool", "our own words"),
    ("TRANSFER_WHAT_EXPORTED_DB_CLIENT_TIME.time", "a time"),
    ("TRANSFER_WHAT_EXPORTED_DB_CLIENT_TIME.dialect", "our own name for it"),
    ("TRANSFER_KIND_NAME.kind", "our own words"),
    ("TRANSFER_LABEL_NAME_SQL.label", "our own words"),
    ("TRANSFER_DEFINITION_LEFT_OUT.kind", "our own words"),
    ("TRANSFER_NO_PERMISSION_READ_DEFINITION_KIND.kind", "our own words"),
];

/// The placeholders of `text` (as written in the source) that are in a comment line: `{name}`
/// and `{name, plural, …}`, not the words a plural's branch starts with (`{is a …}`).
fn in_comment_lines(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for line in text.split("\\n").filter(|l| l.trim_start().starts_with("--")) {
        for part in line.split('{').skip(1) {
            let name: String = part.chars().take_while(|c| c.is_alphanumeric() || *c == '_').collect();
            let placeholder = matches!(part[name.len()..].chars().next(), Some('}' | ','));
            if placeholder && !name.is_empty() && !name.starts_with(|c: char| c.is_ascii_digit()) {
                out.push(name);
            }
        }
    }
    out
}

/// What `tr!(KEY, …)` at `from` passes for `name`.
fn passed(src: &str, from: usize, name: &str) -> Option<String> {
    let (mut depth, mut args, mut quoted) = (0, vec![String::new()], false);
    for c in src[from..].chars() {
        match c {
            '"' => quoted = !quoted,
            '(' | '[' | '{' if !quoted => depth += 1,
            ')' | ']' | '}' if !quoted => depth -= 1,
            ',' if !quoted && depth == 1 => {
                args.push(String::new());
                continue;
            }
            _ => {}
        }
        if depth == 0 && c == ')' {
            break;
        }
        if let Some(a) = args.last_mut() {
            a.push(c);
        }
    }
    args.iter().skip(1).map(|a| a.trim()).find_map(|a| match a.split_once('=') {
        Some((n, v)) if n.trim() == name => Some(v.trim().to_owned()),
        None if a == name => Some(a.to_owned()),
        _ => None,
    })
}

/// 1.15.2: a name with a line break in it must not end a comment of an SQL file and go on as a
/// statement. Everything put into one goes through `sql_comment`.
#[test]
fn nothing_gets_into_an_sql_comment_unchecked() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files: Vec<(String, String)> = Vec::new();
    let mut dirs = vec![root.clone()];
    while let Some(d) = dirs.pop() {
        for e in std::fs::read_dir(&d).unwrap().flatten() {
            let p = e.path();
            if p.is_dir() {
                dirs.push(p);
            } else if p.extension().is_some_and(|x| x == "rs") {
                files.push((p.strip_prefix(&root).unwrap().to_string_lossy().replace('\\', "/"), std::fs::read_to_string(&p).unwrap()));
            }
        }
    }
    let mut problems = Vec::new();
    let mut used = 0;
    let plain = |what: &str| PLAIN_IN_COMMENTS.iter().any(|(k, why)| *k == what && !why.is_empty());
    for (file, text) in files.iter().filter(|(f, _)| f.starts_with("i18n/msg/")) {
        for line in text.lines() {
            let Some((key, rest)) = line.trim().split_once(": \"") else { continue };
            for name in in_comment_lines(&rest.replace("\", \"", "\\n")) {
                if plain(key) || plain(&format!("{key}.{name}")) {
                    continue;
                }
                let call = format!("{key},");
                let mut found = false;
                for (f, src) in files.iter().filter(|(f, _)| f != file && f != "i18n/scan.rs") {
                    for (at, _) in src.match_indices(&call) {
                        let Some(open) = src[..at].rfind('(') else { continue };
                        found = true;
                        used += 1;
                        let arg = passed(src, open, &name).unwrap_or_default();
                        if !["inline(", "block(", "crate::sql_comment::inline("].iter().any(|w| arg.starts_with(w)) {
                            problems.push(format!("{f}: {key} puts {name} = {arg:?} into a comment"));
                        }
                    }
                }
                assert!(found, "{key} isn't used");
            }
        }
    }
    assert!(used > 10, "{used}");
    // And text put together by hand.
    for (f, src) in files.iter().filter(|(f, _)| !f.starts_with("i18n/") && f != "sql_comment.rs") {
        let by_hand = |t: &str, _: bool| t.split("\\n").any(|l| l.trim_start().starts_with("-- ") && l.contains('{')) || t.split("\\n").last().is_some_and(|l| l == "-- ");
        for (line, t) in literals(src, by_hand) {
            // (Only read by an AI model, in one line each.)
            if f != "ai/context.rs" {
                problems.push(format!("{f}:{line}: {t:?}"));
            }
        }
    }
    assert!(problems.is_empty(), "use sql_comment::inline or ::block:\n{}", problems.join("\n"));
}
