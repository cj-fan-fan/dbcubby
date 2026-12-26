//! What a statement is, for planning it: whether it can change data, whether the database can
//! explain it, and the EXPLAIN text sent for it.

use crate::drivers::{leading_keyword, DbKind};
use crate::error::{DbError, DbResult};

use super::ExplainMode;

/// The statement without trailing semicolons and whitespace (EXPLAIN takes one statement).
pub fn trim(sql: &str) -> &str {
    sql.trim()
        .trim_end_matches(|c: char| c == ';' || c.is_whitespace())
}

/// Upper-cased bare words outside strings, quoted names and comments.
fn words(sql: &str) -> Vec<String> {
    let b = sql.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        match c {
            b'\'' | b'"' | b'`' => {
                i += 1;
                while i < b.len() && b[i] != c {
                    if b[i] == b'\\' && c == b'\'' {
                        i += 1;
                    }
                    i += 1;
                }
                i += 1;
            }
            // A carriage return ends it too (PostgreSQL's does; elsewhere this only shows more
            // words, which is the careful side).
            b'-' if b.get(i + 1) == Some(&b'-') => {
                while i < b.len() && b[i] != b'\n' && b[i] != b'\r' {
                    i += 1;
                }
            }
            b'/' if b.get(i + 1) == Some(&b'*') => {
                i += 2;
                while i + 1 < b.len() && !(b[i] == b'*' && b[i + 1] == b'/') {
                    i += 1;
                }
                i += 2;
            }
            b'$' if b
                .get(i + 1)
                .is_some_and(|n| *n == b'$' || n.is_ascii_alphabetic()) =>
            {
                // PostgreSQL dollar quoting: $$…$$ / $tag$…$tag$.
                let end = sql[i + 1..].find('$').map(|e| i + 1 + e);
                match end {
                    Some(e) => {
                        let tag = &sql[i..=e];
                        match sql[e + 1..].find(tag) {
                            Some(close) => i = e + 1 + close + tag.len(),
                            None => i = b.len(),
                        }
                    }
                    None => i += 1,
                }
            }
            _ if c.is_ascii_alphabetic() || c == b'_' => {
                let start = i;
                while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_' || b[i] == b'$')
                {
                    i += 1;
                }
                out.push(sql[start..i].to_ascii_uppercase());
            }
            _ => i += 1,
        }
    }
    out
}

/// Whether `word` (upper case) appears in the statement as a keyword.
pub fn words_contain(sql: &str, word: &str) -> bool {
    words(sql).iter().any(|w| w == word)
}

/// Whether running the statement can change data: INSERT / UPDATE / DELETE / MERGE / REPLACE,
/// a data-modifying CTE (`WITH x AS (DELETE …) SELECT …`), `SELECT … INTO new_table`,
/// `CREATE TABLE … AS`. Row locks (`FOR UPDATE`) do not count.
pub fn is_write(sql: &str) -> bool {
    let w = words(sql);
    let first = w.first().map(String::as_str).unwrap_or("");
    match first {
        "INSERT" | "UPDATE" | "DELETE" | "MERGE" | "REPLACE" | "UPSERT" | "CREATE" | "EXECUTE"
        | "CALL" | "DO" => true,
        "WITH" | "SELECT" | "TABLE" | "VALUES" => {
            w.iter().enumerate().any(|(i, x)| match x.as_str() {
                "INSERT" | "DELETE" | "MERGE" => true,
                // FOR UPDATE / FOR NO KEY UPDATE / ON DUPLICATE KEY UPDATE are not writes of their own.
                "UPDATE" => !matches!(
                    w.get(i.wrapping_sub(1)).map(String::as_str),
                    Some("FOR" | "KEY")
                ),
                "INTO" => {
                    first == "SELECT"
                        && !w
                            .get(i + 1)
                            .is_some_and(|n| n == "OUTFILE" || n == "DUMPFILE")
                }
                _ => false,
            })
        }
        _ => false,
    }
}

/// Statements in `sql` as the agent guard counts them (1.7.0), under every way the server can
/// read quotes: backslash escapes on or off (MySQL `NO_BACKSLASH_ESCAPES`, PostgreSQL
/// `standard_conforming_strings`), and for MySQL `"…"` as a string or as a name (`ANSI_QUOTES`)
/// in each combination. The most any reading sees. What the guard refuses outright — MySQL
/// executable comments `/*! … */`, `U&'…'`, invisible characters — is refused here too.
fn guard_count(kind: DbKind, sql: &str) -> DbResult<usize> {
    use crate::agent::guard::sql::{lex_with, statements, Backslash, Dialect, Leniency};
    let Some(dialect) = Dialect::of(kind) else {
        return Ok(1);
    };
    let readings: &[Backslash] = match dialect {
        Dialect::Sqlite => &[Backslash::Literal],
        Dialect::Postgres => &[Backslash::Literal, Backslash::Escapes],
        Dialect::Mysql => &[
            Backslash::Literal,
            Backslash::Escapes,
            Backslash::SingleEscapes,
            Backslash::DoubleEscapes,
        ],
    };
    let lenient = Leniency {
        hints: true,
        open_quotes: true,
        versioned: false,
    };
    let mut most = 0;
    for &r in readings {
        let tokens = lex_with(sql, dialect, r, lenient).map_err(|e| {
            let mut err = DbError::query(tr!(
                EXPLAIN_CANT_SHOW_PLAN_STATEMENT_MESSAGE,
                message = e.message
            ))
            .with_code("EXPLAIN_REFUSED");
            if let Some(h) = e.hint {
                err = err.with_hint(h);
            }
            err
        })?;
        most = most.max(statements(&tokens).len());
    }
    Ok(most)
}

/// Statements in `sql` as the SQL-file splitter and the agent guard count them, under every
/// way the server may read quotes (see [`guard_count`]): the most any reading sees. Text the
/// guard can't read at all (`/*! … */`, `U&'…'`, invisible characters) is an error. 问答
/// counts with it before anything AI-written goes to the database.
pub fn count_every_reading(kind: DbKind, sql: &str) -> DbResult<usize> {
    let parts = crate::transfer::splitter::split(sql, kind.into())
        .into_iter()
        .filter(|p| !words(p).is_empty())
        .count();
    Ok(parts.max(guard_count(kind, sql)?))
}

/// Refuses what the database cannot explain, with a reason.
pub fn check(kind: DbKind, sql: &str) -> DbResult<()> {
    let sql = trim(sql);
    if sql.is_empty() {
        return Err(DbError::query(trs!(EXPLAIN_NO_STATEMENT_EXPLAIN))
            .with_hint(trs!(EXPLAIN_PUT_CURSOR_SQL_STATEMENT_TRY)));
    }
    // Exactly one statement: `EXPLAIN SELECT 1; DELETE …` would run the DELETE (PostgreSQL's
    // simple query protocol and MySQL's multi-statements execute every one of them). The same
    // splitter as SQL files; parts that are only comments or blanks don't count.
    let parts = crate::transfer::splitter::split(sql, kind.into())
        .into_iter()
        .filter(|p| !words(p).is_empty())
        .count();
    let parts = parts.max(guard_count(kind, sql)?);
    if parts > 1 {
        return Err(
            DbError::query(tr!(EXPLAIN_THERE_PARTS_STATEMENTS_HERE_PLAN, parts))
                .with_code("EXPLAIN_MULTI")
                .with_hint(trs!(EXPLAIN_PUT_CURSOR_ONE_STATEMENTS_SELECT)),
        );
    }
    let first = leading_keyword(sql);
    if first == "EXPLAIN"
        || (first == "ANALYZE" && kind == DbKind::Mysql)
        || first == "DESCRIBE"
        || first == "DESC"
    {
        return Err(DbError::query(trs!(EXPLAIN_STATEMENT_ALREADY_EXPLAIN))
            .with_hint(trs!(EXPLAIN_REMOVE_EXPLAIN_START_SEE_PLAN)));
    }
    let ok: &[&str] = match kind {
        DbKind::Postgres => &[
            "SELECT", "INSERT", "UPDATE", "DELETE", "MERGE", "VALUES", "EXECUTE", "DECLARE",
            "CREATE", "WITH", "TABLE",
        ],
        DbKind::Mysql => &[
            "SELECT", "INSERT", "REPLACE", "UPDATE", "DELETE", "TABLE", "WITH", "VALUES",
        ],
        DbKind::Sqlite => &[
            "SELECT", "INSERT", "REPLACE", "UPDATE", "DELETE", "WITH", "VALUES",
        ],
        _ => &[],
    };
    if !ok.contains(&first.as_str()) {
        let what = if first.is_empty() {
            trs!(EXPLAIN_STATEMENT).to_owned()
        } else {
            tr!(EXPLAIN_FIRST_STATEMENTS, first)
        };
        return Err(DbError::query(tr!(EXPLAIN_WHAT_HAVE_NO_PLAN, what))
            .with_hint(trs!(EXPLAIN_PLANS_COVER_ONLY_QUERIES_DATA)));
    }
    if kind == DbKind::Postgres && first == "CREATE" {
        let w = words(sql);
        let as_query = w.contains(&"AS".to_owned())
            && (w
                .get(1)
                .is_some_and(|x| x == "TABLE" || x == "MATERIALIZED")
                || w.iter().take(4).any(|x| x == "TABLE"));
        if !as_query {
            return Err(DbError::query(trs!(EXPLAIN_CREATE_STATEMENTS_HAVE_NO_PLAN))
                .with_hint(trs!(EXPLAIN_ONLY_CREATE_TABLE_SELECT_CREATE)));
        }
    }
    Ok(())
}

/// PostgreSQL: `EXPLAIN (FORMAT JSON, …)`. `version_num`: `server_version_num` (170000).
pub fn pg(sql: &str, mode: ExplainMode, version_num: u32) -> String {
    let mut opts = vec!["FORMAT JSON"];
    if mode == ExplainMode::Analyze {
        opts.push("ANALYZE");
        opts.push("BUFFERS");
    }
    opts.push("VERBOSE");
    if version_num >= 120_000 {
        opts.push("SETTINGS");
    }
    format!("EXPLAIN ({}) {}", opts.join(", "), trim(sql))
}

/// Characters of `explain` before the user's statement, and of whitespace `sql` starts with
/// (dropped by [`trim`]): to point a server error position back into the user's text.
pub fn pg_offsets(sql: &str, explain: &str) -> (u32, u32) {
    let prefix = explain.chars().count() - trim(sql).chars().count();
    let lead = sql.chars().count() - sql.trim_start().chars().count();
    (prefix as u32, lead as u32)
}

/// An error position in the EXPLAIN text, moved into the user's statement (dropped when it
/// points into the EXPLAIN words).
pub fn shift_position(
    mut e: crate::error::DbError,
    prefix: u32,
    lead: u32,
) -> crate::error::DbError {
    e.position = e
        .position
        .and_then(|p| p.checked_sub(prefix))
        .filter(|p| *p > 0)
        .map(|p| p + lead);
    e
}

/// MySQL version as (major, minor, patch), and whether it is MariaDB.
pub fn mysql_version(v: &str) -> ((u32, u32, u32), bool) {
    let maria = v.to_ascii_lowercase().contains("mariadb");
    // "8.4.3", "5.5.5-10.11.6-MariaDB-…" (the real version after the 5.5.5- prefix).
    let v = if maria {
        v.strip_prefix("5.5.5-").unwrap_or(v)
    } else {
        v
    };
    let mut parts = v
        .split(|c: char| !c.is_ascii_digit())
        .filter(|p| !p.is_empty())
        .map(|p| p.parse::<u32>().unwrap_or(0));
    (
        (
            parts.next().unwrap_or(0),
            parts.next().unwrap_or(0),
            parts.next().unwrap_or(0),
        ),
        maria,
    )
}

/// How MySQL gives ANALYZE on this server.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MysqlAnalyze {
    /// 8.3+: `EXPLAIN ANALYZE FORMAT=JSON` with `explain_json_format_version = 2`.
    Json2,
    /// 8.0.18–8.2: `EXPLAIN ANALYZE` (TREE text).
    Tree,
    No,
}

pub fn mysql_analyze(version: (u32, u32, u32), maria: bool) -> MysqlAnalyze {
    if maria {
        return MysqlAnalyze::No;
    }
    match version {
        (m, n, _) if m > 8 || (m == 8 && n >= 3) => MysqlAnalyze::Json2,
        (8, 0, p) if p >= 18 => MysqlAnalyze::Tree,
        (8, 1..=2, _) => MysqlAnalyze::Tree,
        _ => MysqlAnalyze::No,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A second statement after the one explained would be executed, so it is refused.
    #[test]
    fn more_than_one_statement_is_refused() {
        for kind in [DbKind::Postgres, DbKind::Mysql, DbKind::Sqlite] {
            for sql in [
                "SELECT 1; DELETE FROM t",
                "SELECT 1;\nDELETE FROM t;",
                "SELECT * FROM t WHERE id = 1; DELETE FROM t WHERE id = 2",
                "select 1;update t set a = 1",
            ] {
                let e = check(kind, sql).unwrap_err();
                assert_eq!(e.code.as_deref(), Some("EXPLAIN_MULTI"), "{kind:?} {sql}");
            }
            // One statement, with a trailing semicolon, comment or blank part: fine.
            for sql in [
                "SELECT 1;",
                "SELECT 1; -- 注释",
                "SELECT 1 /* a; b */ ;",
                "SELECT ';' AS x;  ;",
                "SELECT 1;\n\n",
            ] {
                check(kind, sql).unwrap_or_else(|e| panic!("{kind:?} {sql}: {}", e.message));
            }
        }
        // Semicolons inside a PostgreSQL dollar-quoted body are not separators.
        check(DbKind::Postgres, "SELECT $$a; DELETE FROM t$$ AS x").unwrap();
    }

    /// A splitter that reads `\'` one way only isn't enough; the guard's readings count
    /// every way MySQL can read the quotes (NO_BACKSLASH_ESCAPES, ANSI_QUOTES).
    #[test]
    fn every_quote_reading_counts() {
        for sql in [
            r#"SELECT 'a\'; DELETE FROM t; -- '"#,
            r#"SELECT 1 AS "a\"; DELETE FROM t; -- ""#,
            r#"SELECT "a\"; DELETE FROM t; -- ""#,
        ] {
            let e = check(DbKind::Mysql, sql).unwrap_err();
            assert_eq!(e.code.as_deref(), Some("EXPLAIN_MULTI"), "{sql}");
        }
        let e = check(DbKind::Postgres, r#"SELECT 'a\'; DELETE FROM t; -- '"#).unwrap_err();
        assert_eq!(e.code.as_deref(), Some("EXPLAIN_MULTI"));
        // Executable comments are refused like the agent guard does.
        for sql in [
            "SELECT 1; /*! DELETE FROM t */",
            "SELECT 1 /*! ; DELETE FROM t */",
            "SELECT /*M!100000 1 */ 1",
        ] {
            let e = check(DbKind::Mysql, sql).unwrap_err();
            assert!(
                e.code.as_deref() == Some("EXPLAIN_REFUSED")
                    || e.code.as_deref() == Some("EXPLAIN_MULTI"),
                "{sql}"
            );
        }
        assert_eq!(
            check(DbKind::Mysql, "SELECT 1 /*! FROM t */")
                .unwrap_err()
                .code
                .as_deref(),
            Some("EXPLAIN_REFUSED")
        );
        // Still fine: one statement in every reading, optimizer hints, quotes that close in
        // every reading.
        for sql in [
            "SELECT /*+ MAX_EXECUTION_TIME(1000) */ * FROM t",
            r#"SELECT 'a\'s' FROM t"#,
            r#"SELECT 'it''s; fine', "x; y" FROM t"#,
            "SELECT `a;b` FROM t WHERE x = 'c\\'",
        ] {
            check(DbKind::Mysql, sql).unwrap_or_else(|e| panic!("{sql}: {}", e.message));
        }
        // standard_conforming_strings off reads `\'` as a quote; E'…' always does.
        check(DbKind::Postgres, r#"SELECT 'a\'; b', 'c' FROM t"#).unwrap_err();
        check(DbKind::Postgres, r#"SELECT E'a\'; b', 'c' FROM t"#).unwrap();
        check(DbKind::Postgres, r#"SELECT 'a;b', "c;d", $x$;$x$ FROM t"#).unwrap();
        check(DbKind::Sqlite, r#"SELECT 'a\', [b;c] FROM t"#).unwrap();
    }

    #[test]
    fn error_positions_point_into_the_statement() {
        let sql = "  SELEC * FROM t;";
        let explain = pg(sql, ExplainMode::Estimate, 170_000);
        let (prefix, lead) = pg_offsets(sql, &explain);
        // The server's position of "SELEC" in the EXPLAIN text.
        let at = explain.find("SELEC").unwrap() as u32 + 1;
        let mut e = crate::error::DbError::query("syntax error");
        e.position = Some(at);
        assert_eq!(shift_position(e, prefix, lead).position, Some(3));
        let mut e = crate::error::DbError::query("bad option");
        e.position = Some(3);
        assert_eq!(shift_position(e, prefix, lead).position, None);
    }

    #[test]
    fn writes() {
        for w in [
            "insert into t values (1)",
            "  UPDATE t SET a = 1",
            "delete from t",
            "with d as (delete from t returning *) select * from d",
            "WITH x AS (SELECT 1) INSERT INTO t SELECT * FROM x",
            "select * into new_t from t",
            "merge into t using s on t.id = s.id when matched then delete",
            "create table t2 as select * from t",
            "/* c */ replace into t values (1)",
        ] {
            assert!(is_write(w), "{w}");
        }
        for r in [
            "select * from t for update",
            "select * from t for no key update",
            "select 'delete from t'",
            "select \"update\" from t",
            "-- delete\nselect 1",
            "select $$ insert $$",
            "values (1)",
            "select * from t into outfile '/tmp/x'",
        ] {
            assert!(!is_write(r), "{r}");
        }
    }

    #[test]
    fn explainable() {
        assert!(check(DbKind::Postgres, "select 1;").is_ok());
        assert!(check(DbKind::Postgres, "create table x as select 1").is_ok());
        assert!(check(DbKind::Postgres, "create index i on t (a)").is_err());
        assert!(check(DbKind::Mysql, "show tables").is_err());
        assert!(check(DbKind::Mysql, "explain select 1")
            .unwrap_err()
            .message
            .contains("已经是 EXPLAIN"));
        assert!(check(DbKind::Sqlite, "  ").is_err());
        assert!(check(DbKind::Sqlite, "pragma table_info(t)").is_err());
    }

    #[test]
    fn explain_text() {
        assert_eq!(
            pg("select 1;  ", ExplainMode::Estimate, 170_000),
            "EXPLAIN (FORMAT JSON, VERBOSE, SETTINGS) select 1"
        );
        assert_eq!(
            pg("select 1", ExplainMode::Analyze, 110_000),
            "EXPLAIN (FORMAT JSON, ANALYZE, BUFFERS, VERBOSE) select 1"
        );
    }

    #[test]
    fn mysql_versions() {
        assert_eq!(mysql_version("8.4.13"), ((8, 4, 13), false));
        assert_eq!(
            mysql_version("5.5.5-10.11.6-MariaDB-1"),
            ((10, 11, 6), true)
        );
        assert_eq!(mysql_analyze((8, 4, 13), false), MysqlAnalyze::Json2);
        assert_eq!(mysql_analyze((8, 0, 36), false), MysqlAnalyze::Tree);
        assert_eq!(mysql_analyze((8, 0, 17), false), MysqlAnalyze::No);
        assert_eq!(mysql_analyze((5, 7, 44), false), MysqlAnalyze::No);
        assert_eq!(mysql_analyze((10, 11, 6), true), MysqlAnalyze::No);
    }

    /// PostgreSQL ends a `--` comment at a lone carriage return too; MySQL and
    /// SQLite don't.
    #[test]
    fn n114_carriage_return_ends_pg_comment() {
        assert_eq!(count_every_reading(DbKind::Postgres, "SELECT 1 -- x\r; SELECT 2").unwrap(), 2);
        assert_eq!(count_every_reading(DbKind::Postgres, "SELECT 1 -- x\r\n; SELECT 2").unwrap(), 2);
        assert_eq!(count_every_reading(DbKind::Postgres, "SELECT 1 -- x; SELECT 2").unwrap(), 1);
        assert_eq!(count_every_reading(DbKind::Mysql, "SELECT 1 #x\r; SELECT 2").unwrap(), 1);
        assert_eq!(count_every_reading(DbKind::Mysql, "SELECT 1 -- x\r; SELECT 2").unwrap(), 1);
        assert_eq!(count_every_reading(DbKind::Sqlite, "SELECT 1 -- x\r; SELECT 2").unwrap(), 1);
        assert_eq!(count_every_reading(DbKind::Mysql, "SELECT 1 -- x\n; SELECT 2").unwrap(), 2);
    }
}
