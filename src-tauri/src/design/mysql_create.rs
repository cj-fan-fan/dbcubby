//! Reading MySQL's own `SHOW CREATE TABLE` text: each column's definition exactly as the
//! server writes it, the attributes `information_schema` does not give (SRID, COLUMN_FORMAT,
//! STORAGE), and the `COMMENT '…'` inside a definition (to replace only that).
//!
//! Expects the text the server returns with backquoted names and backslash escapes in strings
//! (the session runs without `ANSI_QUOTES` / `NO_BACKSLASH_ESCAPES`, see [`clean_sql_mode`]).

use crate::error::{DbError, DbResult};

/// One column of `SHOW CREATE TABLE`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColumnText {
    pub name: String,
    /// The whole definition: `` `a` int(5) unsigned zerofill DEFAULT NULL COMMENT 'x' ``.
    pub def: String,
}

/// Byte ranges of the text, skipping quoted strings, names and comments: calls `code` for
/// each byte that is SQL (outside quotes) with the current parenthesis depth.
fn scan(s: &str, mut code: impl FnMut(usize, u8, i32) -> bool) {
    let b = s.as_bytes();
    let mut i = 0;
    let mut depth = 0i32;
    while i < b.len() {
        match b[i] {
            q @ (b'\'' | b'"' | b'`') => {
                i += 1;
                while i < b.len() {
                    if b[i] == b'\\' && q != b'`' {
                        i += 2;
                        continue;
                    }
                    if b[i] == q {
                        if b.get(i + 1) == Some(&q) {
                            i += 2;
                            continue;
                        }
                        break;
                    }
                    i += 1;
                }
                i += 1;
                continue;
            }
            // Plain comments are skipped; versioned ones (`/*!80023 INVISIBLE */`) are SQL.
            b'/' if b.get(i + 1) == Some(&b'*') && b.get(i + 2) != Some(&b'!') => {
                match s[i + 2..].find("*/") {
                    Some(end) => i += end + 4,
                    None => return,
                }
                continue;
            }
            b'(' => depth += 1,
            b')' => depth -= 1,
            _ => {}
        }
        if !code(i, b[i], depth) {
            return;
        }
        i += 1;
    }
}

/// The columns of a `SHOW CREATE TABLE` text, in order.
pub fn columns(create: &str) -> DbResult<Vec<ColumnText>> {
    let mut open = None;
    let mut close = None;
    scan(create, |i, c, depth| {
        if c == b'(' && depth == 1 && open.is_none() {
            open = Some(i);
        }
        if c == b')' && depth == 0 && open.is_some() {
            close = Some(i);
            return false;
        }
        true
    });
    let (Some(open), Some(close)) = (open, close) else {
        return Err(DbError::internal(trs!(DESIGN_CANT_READ_SHOW_CREATE_TABLE)));
    };
    let body = &create[open + 1..close];
    let mut parts = Vec::new();
    let mut start = 0;
    scan(body, |i, c, depth| {
        if c == b',' && depth == 0 {
            parts.push(&body[start..i]);
            start = i + 1;
        }
        true
    });
    parts.push(&body[start..]);
    let mut out = Vec::new();
    for p in parts {
        let p = p.trim();
        if !p.starts_with('`') {
            continue;
        }
        let name = quoted_name(p)
            .ok_or_else(|| DbError::internal(trs!(DESIGN_CANT_READ_COLUMN_NAMES_SHOW)))?;
        out.push(ColumnText {
            name,
            def: p.to_owned(),
        });
    }
    Ok(out)
}

/// The leading `` `name` `` of a definition, unescaped.
fn quoted_name(def: &str) -> Option<String> {
    let rest = def.strip_prefix('`')?;
    let mut name = String::new();
    let mut it = rest.chars().peekable();
    while let Some(ch) = it.next() {
        if ch == '`' {
            if it.peek() == Some(&'`') {
                it.next();
                name.push('`');
                continue;
            }
            return Some(name);
        }
        name.push(ch);
    }
    None
}

/// Where the column's own `COMMENT '…'` is: from the space before `COMMENT` to the end of
/// the string.
pub fn comment_span(def: &str) -> Option<(usize, usize)> {
    let upper = def.to_ascii_uppercase();
    let mut found = None;
    scan(def, |i, _, depth| {
        if depth == 0 && upper.as_bytes()[i..].starts_with(b"COMMENT") {
            let before_ok = i == 0
                || !def.as_bytes()[i - 1].is_ascii_alphanumeric() && def.as_bytes()[i - 1] != b'_';
            let rest = &def[i + 7..];
            let trimmed = rest.trim_start();
            if before_ok && trimmed.starts_with('\'') && rest.len() > trimmed.len() {
                found = Some(i);
                return false;
            }
        }
        true
    });
    let at = found?;
    let lit_start = at + 7 + (def[at + 7..].len() - def[at + 7..].trim_start().len());
    let b = def.as_bytes();
    let mut i = lit_start + 1;
    while i < b.len() {
        if b[i] == b'\\' {
            i += 2;
            continue;
        }
        if b[i] == b'\'' {
            if b.get(i + 1) == Some(&b'\'') {
                i += 2;
                continue;
            }
            let from = def[..at].trim_end().len();
            return Some((from, i + 1));
        }
        i += 1;
    }
    None
}

/// The definition without its `COMMENT '…'` (for comparing two definitions).
pub fn without_comment(def: &str) -> String {
    match comment_span(def) {
        Some((a, b)) => format!("{}{}", &def[..a], &def[b..]),
        None => def.to_owned(),
    }
}

/// The definition with `CHARACTER SET cs` dropped where a `COLLATE` of that character set
/// follows: MySQL shows a column's collation as `COLLATE x` or as `CHARACTER SET cs COLLATE x`
/// depending on the table's default, and both mean the same.
fn canonical_charset(def: &str) -> String {
    let code = code_only(def);
    let words: Vec<(usize, usize)> = {
        let b = code.as_bytes();
        let mut out = Vec::new();
        let mut i = 0;
        while i < b.len() {
            if b[i].is_ascii_alphanumeric() || b[i] == b'_' {
                let st = i;
                while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_') {
                    i += 1;
                }
                out.push((st, i));
            } else {
                i += 1;
            }
        }
        out
    };
    let w = |k: usize| words.get(k).map(|&(a, b)| &code[a..b]);
    let mut cut: Vec<(usize, usize)> = Vec::new();
    for k in 0..words.len() {
        if w(k) == Some("character") && w(k + 1) == Some("set") && w(k + 3) == Some("collate") {
            let (Some(cs), Some(coll)) = (w(k + 2), w(k + 4)) else {
                continue;
            };
            // Only plain spacing between the words.
            let between = |x: usize, y: usize| code[words[x].1..words[y].0].trim().is_empty();
            if (coll == cs || coll.starts_with(&format!("{cs}_")))
                && between(k, k + 1)
                && between(k + 1, k + 2)
                && between(k + 2, k + 3)
            {
                cut.push((words[k].0, words[k + 3].0));
            }
        }
    }
    let mut out = def.to_owned();
    for (a, b) in cut.into_iter().rev() {
        out.replace_range(a..b, "");
    }
    out
}

/// Whether two definitions of a column are the same apart from their comments (and how
/// MySQL happens to show the collation).
pub fn same_apart_from_comment(a: &str, b: &str) -> bool {
    canonical_charset(&without_comment(a)) == canonical_charset(&without_comment(b))
}

/// The definition with `literal` as its comment: the old comment replaced, or one added at
/// the end. Nothing else of the text changes.
pub fn with_comment(def: &str, literal: &str) -> String {
    match comment_span(def) {
        Some((a, b)) => format!("{} COMMENT {literal}{}", &def[..a], &def[b..]),
        None => format!("{} COMMENT {literal}", def.trim_end()),
    }
}

/// The definition with strings and names blanked and lower-cased (for finding attributes).
fn code_only(def: &str) -> String {
    let mut out = vec![b' '; def.len()];
    scan(def, |i, c, _| {
        out[i] = c.to_ascii_lowercase();
        true
    });
    String::from_utf8_lossy(&out).into_owned()
}

/// Attributes `information_schema.COLUMNS` does not have, read from a definition.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExtraAttributes {
    pub srid: Option<u32>,
    pub column_format: Option<String>,
    pub storage: Option<String>,
    pub invisible: bool,
    pub zerofill: bool,
}

pub fn attributes(def: &str) -> ExtraAttributes {
    let code = code_only(def);
    let words: Vec<&str> = code
        .split(|c: char| c.is_whitespace() || c == '(' || c == ')' || c == ',')
        .filter(|w| !w.is_empty() && !w.starts_with("/*!") && *w != "*/")
        .collect();
    let after = |key: &str| {
        words
            .iter()
            .position(|w| *w == key)
            .and_then(|i| words.get(i + 1))
            .map(|s| s.to_string())
    };
    ExtraAttributes {
        srid: after("srid").and_then(|s| s.parse().ok()),
        column_format: after("column_format").map(|s| s.to_ascii_uppercase()),
        storage: after("storage").map(|s| s.to_ascii_uppercase()),
        invisible: words.contains(&"invisible"),
        zerofill: words.contains(&"zerofill"),
    }
}

/// The session `sql_mode` without what changes how `SHOW CREATE TABLE` and string literals
/// are written (`ANSI_QUOTES`, `NO_BACKSLASH_ESCAPES`, `ANSI`); `None` when nothing needs to
/// change.
pub fn clean_sql_mode(mode: &str) -> Option<String> {
    let parts: Vec<&str> = mode
        .split(',')
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .collect();
    let kept: Vec<&str> = parts
        .iter()
        .copied()
        .filter(|p| {
            !matches!(
                p.to_ascii_uppercase().as_str(),
                "ANSI_QUOTES" | "NO_BACKSLASH_ESCAPES" | "ANSI"
            )
        })
        .collect();
    (kept.len() != parts.len()).then(|| kept.join(","))
}

#[cfg(test)]
mod tests {
    use super::*;

    const CREATE: &str = "CREATE TABLE `t``x` (\n  \
        `id` bigint unsigned NOT NULL AUTO_INCREMENT,\n  \
        `a` int(5) unsigned zerofill DEFAULT NULL,\n  \
        `b` varchar(30) CHARACTER SET latin1 COLLATE latin1_bin NOT NULL DEFAULT 'x''y\\\\z, (',\n  \
        `h` varchar(80) GENERATED ALWAYS AS (concat(`b`,_utf8mb4'\\\\',`c`)) STORED,\n  \
        `i` int DEFAULT NULL /*!80023 INVISIBLE */,\n  \
        `n` point NOT NULL /*!80003 SRID 4326 */,\n  \
        `r` varchar(20) DEFAULT NULL COMMENT 'it''s, \\'q\\' (x)',\n  \
        `x` int NOT NULL /*!50606 COLUMN_FORMAT DYNAMIC */ DEFAULT '0',\n  \
        `y` varchar(10) NOT NULL /*!50606 STORAGE DISK */ DEFAULT 'q',\n  \
        `we``ird, name` int DEFAULT NULL,\n  \
        PRIMARY KEY (`id`),\n  \
        SPATIAL KEY `sp` (`n`)\n\
        ) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COMMENT='old (table), x'";

    #[test]
    fn columns_come_out_whole() {
        let cols = columns(CREATE).unwrap();
        let names: Vec<&str> = cols.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(
            names,
            ["id", "a", "b", "h", "i", "n", "r", "x", "y", "we`ird, name"]
        );
        assert_eq!(cols[2].def, "`b` varchar(30) CHARACTER SET latin1 COLLATE latin1_bin NOT NULL DEFAULT 'x''y\\\\z, ('");
        assert_eq!(
            cols[3].def,
            "`h` varchar(80) GENERATED ALWAYS AS (concat(`b`,_utf8mb4'\\\\',`c`)) STORED"
        );
    }

    #[test]
    fn comments_are_replaced_and_nothing_else() {
        let cols = columns(CREATE).unwrap();
        let r = &cols[6];
        assert_eq!(without_comment(&r.def), "`r` varchar(20) DEFAULT NULL");
        assert_eq!(
            with_comment(&r.def, "'new'"),
            "`r` varchar(20) DEFAULT NULL COMMENT 'new'"
        );
        let i = &cols[4];
        let w = with_comment(&i.def, "'c'");
        assert_eq!(w, "`i` int DEFAULT NULL /*!80023 INVISIBLE */ COMMENT 'c'");
        assert_eq!(without_comment(&w), i.def);
        // A default that says COMMENT is not a comment.
        let d = "`z` varchar(9) DEFAULT ' COMMENT ''x'''";
        assert_eq!(comment_span(d), None);
        assert_eq!(without_comment(&with_comment(d, "'k'")), d);
        for c in &cols {
            assert_eq!(
                without_comment(&with_comment(&c.def, "'it''s \\\\ x'")),
                without_comment(&c.def),
                "{}",
                c.name
            );
        }
    }

    #[test]
    fn attributes_from_the_text() {
        let cols = columns(CREATE).unwrap();
        let a = |n: &str| attributes(&cols.iter().find(|c| c.name == n).unwrap().def);
        assert!(a("a").zerofill);
        assert!(a("i").invisible);
        assert_eq!(a("n").srid, Some(4326));
        assert_eq!(a("x").column_format.as_deref(), Some("DYNAMIC"));
        assert_eq!(a("y").storage.as_deref(), Some("DISK"));
        assert_eq!(a("r"), ExtraAttributes::default());
        // Words inside strings do not count.
        assert_eq!(
            attributes("`s` varchar(9) DEFAULT 'storage disk invisible'"),
            ExtraAttributes::default()
        );
    }

    #[test]
    fn sql_mode() {
        assert_eq!(
            clean_sql_mode("STRICT_TRANS_TABLES,NO_ENGINE_SUBSTITUTION"),
            None
        );
        assert_eq!(
            clean_sql_mode(
                "REAL_AS_FLOAT,PIPES_AS_CONCAT,ANSI_QUOTES,IGNORE_SPACE,ANSI,NO_BACKSLASH_ESCAPES"
            )
            .as_deref(),
            Some("REAL_AS_FLOAT,PIPES_AS_CONCAT,IGNORE_SPACE")
        );
        assert_eq!(clean_sql_mode("ANSI_QUOTES").as_deref(), Some(""));
    }

    #[test]
    fn collation_shown_with_or_without_its_character_set_is_the_same() {
        // MySQL may show `COLLATE x` before and `CHARACTER SET cs COLLATE x` after.
        let a = "`g` varchar(10) COLLATE utf8mb4_unicode_ci DEFAULT NULL COMMENT 'old'";
        let b = "`g` varchar(10) CHARACTER SET utf8mb4 COLLATE utf8mb4_unicode_ci DEFAULT NULL COMMENT 'new'";
        assert!(same_apart_from_comment(a, b));
        assert!(same_apart_from_comment(
            "`b` varbinary(4) CHARACTER SET binary COLLATE binary",
            "`b` varbinary(4) COLLATE binary"
        ));
        // A real change is still one.
        assert!(!same_apart_from_comment(
            a,
            "`g` varchar(10) CHARACTER SET latin1 COLLATE latin1_swedish_ci DEFAULT NULL"
        ));
        assert!(!same_apart_from_comment(
            a,
            "`g` varchar(10) COLLATE utf8mb4_bin DEFAULT NULL"
        ));
        assert!(!same_apart_from_comment(
            a,
            "`g` varchar(20) CHARACTER SET utf8mb4 COLLATE utf8mb4_unicode_ci DEFAULT NULL"
        ));
        // Text inside strings is left alone.
        assert!(!same_apart_from_comment(
            "`d` varchar(9) DEFAULT 'CHARACTER SET utf8mb4 COLLATE utf8mb4_bin'",
            "`d` varchar(9) DEFAULT 'COLLATE utf8mb4_bin'"
        ));
    }
}
