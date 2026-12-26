//! Text from outside in the `--` comments of SQL files this app writes (1.15.2).
//!
//! A name may hold a line break: the comment ends there and the rest of the name is a statement
//! that runs when the file is loaded ("x\nDROP TABLE orders;--"). Whoever made the names of a
//! database must not get to run anything in another one. So every name, message and definition
//! goes through here on its way into a comment; a test looks for comments that don't.

use crate::transfer::splitter::{split, Dialect};

/// Ends a line for some reader: PostgreSQL ends a comment at a lone `\r` too.
fn breaks(c: char) -> bool {
    c.is_control() || matches!(c, '\u{2028}' | '\u{2029}')
}

/// `text` on one line: line breaks and other control characters become spaces.
pub fn inline(text: &str) -> String {
    text.chars().map(|c| if breaks(c) { ' ' } else { c }).collect()
}

/// `text` as comment lines, `-- ` before each (none at the end).
pub fn block(text: &str) -> String {
    let text = text.replace("\r\n", "\n").replace('\r', "\n");
    let lines: Vec<String> = text.trim_end_matches('\n').split('\n').map(|l| format!("-- {}", inline(l)).trim_end().to_owned()).collect();
    lines.join("\n")
}

/// A statement as comment lines, with its `;`: the original text of something left out of a
/// file, its line breaks kept (each line its own `-- ` line, a lone `\r` too).
pub fn statement(sql: &str) -> String {
    block(&format!("{};", sql.trim().trim_end_matches(';').trim_end()))
}

/// Whether `file` is `sql` and nothing else, also for what follows it.
fn only(file: &str, sql: &str, dialect: Dialect) -> bool {
    split(&format!("{file}\nSELECT 1;\n"), dialect) == [sql.trim(), "SELECT 1"]
}

/// A definition a database gave out, with its `;`. `None`: where the file is loaded it wouldn't
/// be one statement, but several, or it would take in what comes after it. (A definition written
/// in a MySQL mode that reads `\` differently, or put into `sqlite_master` by hand.)
pub fn definition(sql: &str, dialect: Dialect) -> Option<String> {
    let sql = sql.trim();
    // (A line of its own for the `;` after a definition that ends in a comment.)
    [format!("{sql};"), format!("{sql}\n;")].into_iter().find(|f| only(f, sql, dialect))
}

/// [`definition`] of a MySQL routine or trigger, between `DELIMITER` lines. The delimiter is one
/// that isn't in the body. `mode`: the SQL mode it was written in and is kept with. Where a `\`
/// doesn't escape a quote, strings end elsewhere than where the file is loaded, and text from
/// inside one would run.
pub fn routine(body: &str, mode: &str) -> Option<String> {
    let body = body.trim();
    if body.contains('\\') && ["NO_BACKSLASH_ESCAPES", "ANSI"].iter().any(|m| mode.contains(m)) {
        return None;
    }
    let d = [";;", "$$", "//", "$dbc$", "$dbc1$", "$dbc2$"].into_iter().find(|d| !body.contains(d))?;
    ["", "\n"]
        .iter()
        .map(|nl| format!("DELIMITER {d}\n{body}{nl}{d}\nDELIMITER ;"))
        .find(|f| only(f, body, Dialect::Mysql))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_stays_in_its_comment() {
        for nl in ["\n", "\r", "\r\n", "\u{2028}", "\u{85}", "\u{b}"] {
            let bad = format!("x{nl}DROP TABLE victim;-- ");
            assert!(!inline(&bad).contains(breaks), "{nl:?}");
            for line in block(&bad).split(['\n', '\r', '\u{2028}', '\u{85}', '\u{b}']) {
                assert!(line.starts_with("--"), "{nl:?}: {line}");
            }
        }
        assert_eq!(block("a\r\nb\n\nc\n"), "-- a\n-- b\n--\n-- c");
        assert_eq!(inline("订单 a\tb"), "订单 a b");
    }

    #[test]
    fn a_definition_is_one_statement() {
        let my = |s| definition(s, Dialect::Mysql);
        assert_eq!(my("CREATE VIEW v AS SELECT ';' AS a").as_deref(), Some("CREATE VIEW v AS SELECT ';' AS a;"));
        assert_eq!(my("CREATE VIEW v AS SELECT 1 -- c").as_deref(), Some("CREATE VIEW v AS SELECT 1 -- c\n;"));
        // Written where `\` is an ordinary character; and a string left open for what follows.
        assert_eq!(my(r"CREATE VIEW v AS SELECT '\', '; DROP TABLE victim; -- '"), None);
        assert_eq!(my(r"CREATE VIEW v AS SELECT '\'"), None);
        assert_eq!(definition("CREATE TABLE t (a); DROP TABLE victim", Dialect::Sqlite), None);
        let trigger = "CREATE TRIGGER t AFTER INSERT ON a BEGIN INSERT INTO b VALUES (1); DELETE FROM c; END";
        assert_eq!(definition(trigger, Dialect::Sqlite), Some(format!("{trigger};")));

        let p = "CREATE PROCEDURE p()\nBEGIN\n  SELECT 1;\n  SELECT ';; DELIMITER x';\nEND";
        assert_eq!(routine(p, "STRICT_TRANS_TABLES"), Some(format!("DELIMITER $$\n{p}$$\nDELIMITER ;")));
        let p = "CREATE PROCEDURE p()\nBEGIN\n  SELECT 1;\nEND";
        assert_eq!(routine(p, "STRICT_TRANS_TABLES"), Some(format!("DELIMITER ;;\n{p};;\nDELIMITER ;")));
        for bad in [r"CREATE PROCEDURE p() SELECT '\', ';; DROP TABLE victim;; -- '", "CREATE PROCEDURE p() SELECT '\\', '\nDELIMITER ;\nDROP TABLE victim; -- '"] {
            assert_eq!(routine(bad, "NO_BACKSLASH_ESCAPES"), None, "{bad}");
            assert_eq!(routine(&bad.replace('\'', "\""), "REAL_AS_FLOAT,ANSI_QUOTES"), None, "{bad}");
        }
    }
}
