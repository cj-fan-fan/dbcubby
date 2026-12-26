//! Manual-commit mode of query tabs: which statements open a transaction first.
//!
//! The UI's transaction state never comes from parsing SQL (the drivers report what the
//! server says, see `RelationalConnection::tx_status`). Parsing is only used to decide whether
//! to send `BEGIN` before a statement in manual-commit mode, and whether a successful
//! statement counts as "work inside the transaction".

use crate::drivers::{DbKind, RelationalConnection, TxStatus};

/// Statement that starts a transaction.
pub fn begin_sql(kind: DbKind) -> &'static str {
    match kind {
        DbKind::Mysql => "START TRANSACTION",
        _ => "BEGIN",
    }
}

/// First words of a statement, upper-cased, skipping comments and opening parentheses.
/// Stops at the first character that is not part of a word (a string, an operator…).
fn words(kind: DbKind, sql: &str, max: usize) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = sql;
    while out.len() < max {
        rest = rest.trim_start();
        if let Some(r) = rest.strip_prefix("--") {
            rest = r.split_once('\n').map(|(_, t)| t).unwrap_or("");
        } else if let Some(r) = rest.strip_prefix('#').filter(|_| kind == DbKind::Mysql) {
            rest = r.split_once('\n').map(|(_, t)| t).unwrap_or("");
        } else if let Some(r) = rest.strip_prefix("/*") {
            rest = r.split_once("*/").map(|(_, t)| t).unwrap_or("");
        } else if let Some(r) = rest.strip_prefix('(') {
            rest = r;
        } else {
            let len = rest
                .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                .unwrap_or(rest.len());
            if len == 0 {
                break;
            }
            out.push(rest[..len].to_ascii_uppercase());
            rest = &rest[len..];
        }
    }
    out
}

/// MySQL / MariaDB: the statement `sql` runs past MariaDB's `SET STATEMENT … FOR` (the text
/// from the statement after the FOR on, see [`crate::backup::scope::set_statement_body`]);
/// `sql` itself otherwise. Only a text starting with those two words is tokenized.
fn runs(kind: DbKind, sql: &str) -> &str {
    if kind != DbKind::Mysql || words(kind, sql, 2) != ["SET", "STATEMENT"] {
        return sql;
    }
    let Some(toks) = read_tokens(kind, sql) else { return sql };
    let first = crate::agent::guard::sql::statements(&toks).into_iter().next().unwrap_or_default();
    match crate::backup::scope::set_statement_body(first) {
        Some(body) => body.first().and_then(|t| sql.get(t.start..)).unwrap_or(""),
        None => sql,
    }
}

/// MySQL / MariaDB: `sql` starts with a block of statements, run as it is, rather than a
/// transaction: any `BEGIN` but `BEGIN`, `BEGIN WORK` and `BEGIN TRANSACTION` with nothing after
/// them (MariaDB's `BEGIN NOT ATOMIC …`, sql_mode=ORACLE's `BEGIN …`), and `DECLARE BEGIN …`. The
/// rule is [`crate::backup::scope::mysql_block`]'s; the plain forms are told by their words.
fn block(kind: DbKind, sql: &str) -> bool {
    if kind != DbKind::Mysql {
        return false;
    }
    let w = words(kind, sql, 3);
    let w: Vec<&str> = w.iter().map(String::as_str).collect();
    match w.as_slice() {
        ["BEGIN"] | ["BEGIN", "WORK" | "TRANSACTION"] if rest_after(kind, sql, w.len()).is_some_and(|r| r.is_empty() || r.starts_with(';')) => false,
        ["BEGIN", ..] | ["DECLARE", "BEGIN", ..] => read_tokens(kind, sql).is_some_and(|toks| {
            crate::agent::guard::sql::statements(&toks).first().is_some_and(|st| crate::backup::scope::mysql_block(st).is_some())
        }),
        _ => false,
    }
}

/// `BEGIN`, `START TRANSACTION`, `COMMIT`, `ROLLBACK`, `END`, `ABORT`: they change the
/// transaction instead of working inside it. MariaDB: `SET STATEMENT … FOR x` as x; a `BEGIN`
/// that starts a block ([`block`]) works inside it.
pub fn is_transaction_control(kind: DbKind, sql: &str) -> bool {
    let sql = runs(kind, sql);
    if block(kind, sql) {
        return false;
    }
    let w = words(kind, sql, 2);
    match w.first().map(String::as_str) {
        Some("BEGIN" | "COMMIT" | "ROLLBACK" | "END" | "ABORT") => true,
        Some("START") => w.get(1).map(String::as_str) == Some("TRANSACTION"),
        _ => false,
    }
}

/// Whether manual-commit mode sends `BEGIN` before `sql` when no transaction is open.
///
/// Not for: transaction control itself; statements that cannot run inside a transaction
/// (PostgreSQL `VACUUM`, `CREATE DATABASE`, `… CONCURRENTLY`; SQLite `VACUUM`, `ATTACH`);
/// session settings and inspection (`SET`, `SHOW`, `USE`, `PRAGMA`), which would otherwise
/// be undone by a rollback. PostgreSQL `SET LOCAL` / `SET TRANSACTION` / `SET CONSTRAINTS`
/// only work inside a transaction, so they do open one. MariaDB: `SET STATEMENT … FOR x` as x;
/// a block (`BEGIN NOT ATOMIC …`, [`block`]) opens one, as a CALL does.
pub fn opens_transaction(kind: DbKind, sql: &str) -> bool {
    let sql = runs(kind, sql);
    let w = words(kind, sql, 8);
    let at = |i: usize| w.get(i).map(String::as_str).unwrap_or("");
    let pg = kind == DbKind::Postgres;
    match at(0) {
        "" => false,
        "BEGIN" if block(kind, sql) => true,
        "BEGIN" | "START" | "COMMIT" | "ROLLBACK" | "END" | "ABORT" => false,
        // MySQL's LOAD DATA / LOAD XML write rows; LOAD INDEX INTO CACHE and PostgreSQL's LOAD
        // (a library) don't.
        "LOAD" if kind == DbKind::Mysql && matches!(at(1), "DATA" | "XML") => true,
        "SHOW" | "USE" | "DESCRIBE" | "DESC" | "RESET" | "DISCARD" | "LISTEN" | "UNLISTEN"
        | "LOAD" => false,
        "SET" => pg && matches!(at(1), "LOCAL" | "TRANSACTION" | "CONSTRAINTS"),
        "PRAGMA" | "ATTACH" | "DETACH" | "VACUUM" | "CHECKPOINT" => false,
        // PostgreSQL's LOCK TABLE only works inside a transaction; MySQL's LOCK TABLES commits.
        "LOCK" => kind != DbKind::Mysql,
        "KILL" | "FLUSH" | "XA" | "UNLOCK" | "HELP" if kind == DbKind::Mysql => false,
        "CREATE" | "DROP" if pg && matches!(at(1), "DATABASE" | "TABLESPACE" | "SUBSCRIPTION") => {
            false
        }
        "ALTER" if pg && matches!(at(1), "SYSTEM" | "SUBSCRIPTION") => false,
        "CREATE" | "DROP" | "REINDEX" if pg && w.iter().any(|x| x == "CONCURRENTLY") => false,
        "REINDEX" if pg && matches!(at(1), "DATABASE" | "SYSTEM") => false,
        "CLUSTER" if pg && w.len() == 1 => false,
        _ => true,
    }
}

/// The PostgreSQL check after a backed-up statement wraps it in a transaction (or a
/// savepoint): whether `sql` can be wrapped. Decided by the kind of
/// statement only (its leading words, comments skipped), never by words further in: an
/// `END` closing a `CASE`, a column named `database` or `'COMMIT'` in a string don't count.
/// Not wrapped: transaction control (`BEGIN`, `COMMIT`, `ROLLBACK`, `END`, `ABORT`,
/// `SAVEPOINT`, `RELEASE`, `PREPARE TRANSACTION`), what can't run inside a transaction block
/// (`VACUUM`, `CREATE DATABASE`, `… CONCURRENTLY`, `ALTER SYSTEM`…, see [`opens_transaction`]),
/// session statements, and `CALL` / `DO`, whose bodies may commit themselves.
///
/// Several statements sent at once: each one counts. Wrapped when at least
/// one would be and every other one can run inside a transaction block (session statements
/// such as `SET search_path` can; transaction control, `VACUUM`, `CALL` / `DO` can't).
pub fn wraps_in_transaction(kind: DbKind, sql: &str) -> bool {
    if kind != DbKind::Postgres {
        return false;
    }
    let parts = split_statements(kind, sql);
    if parts.len() <= 1 {
        return wraps_one(kind, sql);
    }
    let mut any = false;
    for p in parts {
        if wraps_one(kind, p) {
            any = true;
            continue;
        }
        let w = words(kind, p, 1);
        let inside_ok = matches!(w.first().map(String::as_str), Some("SET" | "SHOW" | "RESET" | "LISTEN" | "UNLISTEN"));
        if !inside_ok {
            return false;
        }
    }
    any
}

fn wraps_one(kind: DbKind, sql: &str) -> bool {
    if !opens_transaction(kind, sql) {
        return false;
    }
    let w = words(kind, sql, 2);
    let at = |i: usize| w.get(i).map(String::as_str).unwrap_or("");
    !matches!(at(0), "SAVEPOINT" | "RELEASE" | "CALL" | "DO") && !(at(0) == "PREPARE" && at(1) == "TRANSACTION")
}

/// A script that is one transaction: `BEGIN` (or `START TRANSACTION`) first, `COMMIT` last,
/// at least one statement between and no other transaction control among them (fourth
/// review M1). Returns the statements between, joined; the caller runs them in a transaction
/// of its own, so the backup and the check before the commit still apply. `None` for
/// anything else: a `COMMIT`, `ROLLBACK`, `SAVEPOINT` or `BEGIN` in the middle, a trailing
/// `ROLLBACK`, `COMMIT AND CHAIN`, a single statement.
pub fn single_transaction_body(kind: DbKind, sql: &str) -> Option<String> {
    let parts = split_statements(kind, sql);
    if parts.len() < 3 {
        return None;
    }
    let (first, rest) = parts.split_first()?;
    let (last, middle) = rest.split_last()?;
    // Only the plain forms: `BEGIN READ ONLY`, `… ISOLATION LEVEL …`,
    // `… DEFERRABLE`, `WITH CONSISTENT SNAPSHOT` and the like carry settings our own
    // transaction wouldn't have; those stay "can't tell".
    let w = words(kind, first, 3);
    let at = |i: usize| w.get(i).map(String::as_str);
    let begins = matches!((at(0), at(1), at(2)), (Some("BEGIN"), None | Some("WORK" | "TRANSACTION"), None) | (Some("START"), Some("TRANSACTION"), None));
    // `words` stops at the first non-word character: anything after the words read means
    // more than the plain form (`BEGIN; …` has nothing after them).
    if !begins || !rest_is_empty(kind, first, w.len()) {
        return None;
    }
    let w = words(kind, last, 3);
    let commits = w.first().map(String::as_str) == Some("COMMIT")
        && matches!(w.get(1).map(String::as_str), None | Some("WORK" | "TRANSACTION"))
        && w.len() <= 2;
    if !commits {
        return None;
    }
    for p in middle {
        let w = words(kind, p, 2);
        let at = |i: usize| w.get(i).map(String::as_str).unwrap_or("");
        let control = matches!(at(0), "BEGIN" | "COMMIT" | "ROLLBACK" | "END" | "ABORT" | "SAVEPOINT" | "RELEASE" | "XA")
            || (at(0) == "START" && at(1) == "TRANSACTION")
            || (at(0) == "PREPARE" && at(1) == "TRANSACTION");
        if control || at(0).is_empty() {
            return None;
        }
    }
    Some(middle.join(";\n"))
}

/// Whether nothing but comments and whitespace follows the first `n` words of `sql`.
fn rest_is_empty(kind: DbKind, sql: &str, n: usize) -> bool {
    rest_after(kind, sql, n).is_some_and(|r| r.trim_end_matches(';').trim().is_empty())
}

/// What follows the first `n` words of `sql`, comments and whitespace skipped; `None` when
/// there are fewer.
fn rest_after(kind: DbKind, sql: &str, n: usize) -> Option<&str> {
    let mut rest = sql;
    let mut seen = 0;
    loop {
        rest = rest.trim_start();
        if let Some(r) = rest.strip_prefix("--") {
            rest = r.split_once('\n').map(|(_, t)| t).unwrap_or("");
        } else if let Some(r) = rest.strip_prefix('#').filter(|_| kind == DbKind::Mysql) {
            rest = r.split_once('\n').map(|(_, t)| t).unwrap_or("");
        } else if let Some(r) = rest.strip_prefix("/*") {
            rest = r.split_once("*/").map(|(_, t)| t).unwrap_or("");
        } else if seen < n {
            let len = rest.find(|c: char| !(c.is_ascii_alphanumeric() || c == '_')).unwrap_or(rest.len());
            if len == 0 {
                return None;
            }
            rest = rest.get(len..).unwrap_or("");
            seen += 1;
        } else {
            return Some(rest);
        }
    }
}

/// MySQL: statements of `sql` that commit the transaction on their own (DDL, `LOCK TABLES`,
/// account statements…): anything but plain reads and row changes, MariaDB's
/// `SET STATEMENT … FOR x` as x. A block (`BEGIN NOT ATOMIC …`) may, as a CALL may. PostgreSQL
/// and SQLite run DDL inside the transaction.
pub fn commits_midway(kind: DbKind, sql: &str) -> bool {
    kind == DbKind::Mysql
        && split_statements(kind, sql).into_iter().any(|p| {
            let w = words(kind, runs(kind, p), 1);
            !matches!(w.first().map(String::as_str), Some("INSERT" | "UPDATE" | "DELETE" | "REPLACE" | "SELECT" | "WITH" | "VALUES" | "TABLE" | "SET" | "DO"))
        })
}

/// Nothing but INSERT, UPDATE, DELETE and REPLACE, also after `WITH`: what a transaction that
/// ends early takes back for certain. Text the tokenizer can't read isn't.
pub fn changes_rows_only(kind: DbKind, sql: &str) -> bool {
    let verbs = statement_verbs(kind, sql).unwrap_or_default();
    !verbs.is_empty() && verbs.iter().all(|v| matches!(v.as_str(), "INSERT" | "UPDATE" | "DELETE" | "REPLACE"))
}

/// MySQL: `sql` is one statement that the server refused as a syntax error (1064), so none of it
/// ran. Only kinds of statement that run nothing else: a `CALL` may have changed rows, and
/// committed, before a statement its procedure prepares fails that way, and so may a block
/// (`BEGIN NOT ATOMIC`, `IF`, loops) or `EXECUTE`. MariaDB's `SET STATEMENT … FOR x` as x. Text
/// the tokenizer can't read isn't.
pub fn never_ran(kind: DbKind, sql: &str, e: &crate::error::DbError) -> bool {
    kind == DbKind::Mysql
        && crate::drivers::mysql::error_number(e) == Some(1064)
        && statement_verbs(kind, sql).is_some_and(|v| {
            matches!(
                v.as_slice(),
                [one] if matches!(
                    one.as_str(),
                    "INSERT" | "UPDATE" | "DELETE" | "REPLACE" | "SELECT" | "WITH" | "VALUES" | "TABLE" | "ALTER" | "CREATE"
                        | "DROP" | "RENAME" | "TRUNCATE" | "SET" | "GRANT" | "REVOKE" | "ANALYZE" | "OPTIMIZE" | "DO"
                )
            )
        })
}

/// Each statement's verb, upper-cased: its first word, past opening parentheses; after `WITH`,
/// the first statement word outside the parentheses of the named subqueries
/// (`WITH c AS (SELECT …) UPDATE …` is an UPDATE). `None` when the tokenizer can't read the text.
fn statement_verbs(kind: DbKind, sql: &str) -> Option<Vec<String>> {
    let toks = read_tokens(kind, sql)?;
    let verbs = crate::agent::guard::sql::statements(&toks).into_iter().map(|st| {
        // MariaDB `SET STATEMENT … FOR x`: x's.
        let st = if kind == DbKind::Mysql { crate::backup::scope::set_statement_body(st).unwrap_or(st) } else { st };
        let mut rest = st.iter().skip_while(|t| t.is_punct("("));
        let first = rest.next().and_then(|t| t.keyword()).unwrap_or_default();
        if first != "WITH" {
            return first;
        }
        let mut depth = 0usize;
        for t in rest {
            if t.is_punct("(") {
                depth += 1;
            } else if t.is_punct(")") {
                depth = depth.saturating_sub(1);
            } else if depth == 0 {
                if let Some(k) = t.keyword().filter(|k| matches!(k.as_str(), "SELECT" | "INSERT" | "UPDATE" | "DELETE" | "REPLACE" | "TABLE" | "VALUES")) {
                    return k;
                }
            }
        }
        first
    });
    Some(verbs.collect())
}

/// What came of rolling back a statement that failed ([`undo`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Undone {
    /// The ROLLBACK got through: the connection still works.
    pub connected: bool,
    /// Nothing of the statement is left.
    pub certain: bool,
}

/// Rolls back the transaction `sql` ran in and failed. PostgreSQL and SQLite take all of it back,
/// also by themselves when the connection is gone. MySQL and MariaDB don't always, and only what
/// is certain is called undone (docs/backup.md 14.3, 14.8): DDL and what a procedure committed
/// stay, tables like MyISAM can't be rolled back, and what a statement went on to do after its
/// connection broke nobody knows.
pub async fn undo(rel: &dyn RelationalConnection, kind: DbKind, sql: &str) -> Undone {
    if kind != DbKind::Mysql {
        return Undone { connected: rel.execute("ROLLBACK", 0).await.is_ok(), certain: true };
    }
    // The server ended the transaction itself (a deadlock): what it says about that is said now,
    // the ROLLBACK then has nothing to take back.
    let ended = rel.tx_status() != TxStatus::Active && not_all_undone(rel).await;
    let connected = rel.execute("ROLLBACK", 0).await.is_ok();
    let certain = connected && !ended && changes_rows_only(kind, sql) && (rel.warnings() == 0 || !not_all_undone(rel).await);
    Undone { connected, certain }
}

/// MySQL, right after a transaction was rolled back: tables that can't be stay changed (warning
/// 1196). Not being told (`max_error_count = 0` keeps no warnings) counts as that.
async fn not_all_undone(rel: &dyn RelationalConnection) -> bool {
    const NOT_COMPLETE: &str = "1196";
    match rel.text_rows("SHOW WARNINGS").await {
        Ok(rows) => rows.is_empty() || rows.iter().any(|r| r.get(1).and_then(Option::as_deref) == Some(NOT_COMPLETE)),
        Err(_) => true,
    }
}

/// How many statements `sql` holds at the top level (quotes, comments and dollar quotes read
/// with the agent's tokenizer).
pub fn statement_count(kind: DbKind, sql: &str) -> usize {
    split_statements(kind, sql).len()
}

/// The statements of `sql` as text (the agent's tokenizer; the whole text when it can't be
/// read).
fn split_statements(kind: DbKind, sql: &str) -> Vec<&str> {
    read_statements(kind, sql).unwrap_or_else(|| vec![sql])
}

fn read_statements(kind: DbKind, sql: &str) -> Option<Vec<&str>> {
    let toks = read_tokens(kind, sql)?;
    let parts = crate::agent::guard::sql::statements(&toks).into_iter().filter_map(|st| {
        let (a, b) = (st.first()?, st.last()?);
        sql.get(a.start..b.end)
    });
    Some(parts.collect())
}

/// The tokens of `sql` (the agent's tokenizer).
fn read_tokens(kind: DbKind, sql: &str) -> Option<Vec<crate::agent::guard::sql::Token>> {
    use crate::agent::guard::sql::{self as g, Backslash, Dialect, Leniency};
    let d = Dialect::of(kind)?;
    let bs = if d == Dialect::Mysql { Backslash::Escapes } else { Backslash::Literal };
    let lenient = Leniency { hints: false, open_quotes: true, versioned: false };
    g::lex_with(sql, d, bs, lenient).ok()
}

/// PostgreSQL behind a transaction pool: a statement whose effect stays on the server
/// connection after its transaction ends (`SET` without `LOCAL`, `RESET`, `DISCARD`,
/// `LISTEN`, `PREPARE`, `LOAD`, a temporary table that outlives the transaction…). The next
/// statement may get another server connection, and that one goes to some other client with
/// the state on it. Read with the agent's tokenizer, the same rules as
/// the agent's writes (see
/// [`crate::agent::guard::sql::pg_keeps_session_state`]). Returns what was found for the
/// message.
pub fn keeps_session_state(kind: DbKind, sql: &str) -> Option<String> {
    use crate::agent::guard::sql::{self as g, Backslash, Dialect, Leniency};
    if kind != DbKind::Postgres {
        return None;
    }
    let lenient = Leniency { hints: false, open_quotes: true, versioned: false };
    // Text the tokenizer refuses (invisible characters…) goes to the server as it is.
    let toks = g::lex_with(sql, Dialect::Postgres, Backslash::Literal, lenient).ok()?;
    g::statements(&toks).into_iter().find_map(|st| g::pg_keeps_session_state(sql, st))
}

#[cfg(test)]
mod tests {
    use super::*;
    use DbKind::{Mysql, Postgres, Sqlite};

    /// Words further in the statement don't switch the check off.
    #[test]
    fn wraps_by_statement_kind_only() {
        for sql in [
            "UPDATE t SET x = CASE WHEN y > 0 THEN 1 ELSE 2 END WHERE id = 1",
            "UPDATE r112_w1 SET database = 'y' WHERE id = 1",
            "UPDATE t SET note = 'COMMIT; ROLLBACK; BEGIN; VACUUM' WHERE id = 1",
            "DELETE FROM \"end\" WHERE \"system\" = 1",
            "-- VACUUM\nDELETE FROM t WHERE tablespace = 'x'",
            "/* BEGIN */ INSERT INTO t SELECT * FROM s WHERE release IS NULL",
            "WITH d AS (DELETE FROM t RETURNING *) SELECT count(*) FROM d",
            "TRUNCATE concurrently_named",
            "MERGE INTO t USING s ON t.id = s.id WHEN MATCHED THEN UPDATE SET savepoint = 1",
        ] {
            assert!(wraps_in_transaction(Postgres, sql), "{sql}");
        }
        for sql in [
            "BEGIN", "COMMIT", "END", "ABORT", "ROLLBACK", "ROLLBACK TO SAVEPOINT a", "SAVEPOINT a", "RELEASE SAVEPOINT a",
            "PREPARE TRANSACTION 'x'", "COMMIT PREPARED 'x'", "VACUUM t", "VACUUM FULL", "CREATE DATABASE d", "DROP DATABASE d",
            "CREATE INDEX CONCURRENTLY i ON t (x)", "DROP INDEX CONCURRENTLY i", "REINDEX TABLE CONCURRENTLY t", "ALTER SYSTEM SET x = 1",
            "CREATE TABLESPACE s LOCATION '/x'", "CALL p()", "DO $$ BEGIN COMMIT; END $$", "SET search_path = x",
        ] {
            assert!(!wraps_in_transaction(Postgres, sql), "{sql}");
        }
        assert!(!wraps_in_transaction(Mysql, "UPDATE t SET x = 1"));
        assert!(!wraps_in_transaction(Sqlite, "UPDATE t SET x = 1"));
    }

    /// Several statements at once; each one counts, not only the first.
    #[test]
    fn several_statements_each_count() {
        for sql in [
            "SET search_path = public; DELETE FROM t WHERE id = 1",
            "SET lock_timeout = '1s'; UPDATE t SET x = 1",
            "SELECT 1; DELETE FROM t",
            "DELETE FROM t; SHOW search_path",
        ] {
            assert!(wraps_in_transaction(Postgres, sql), "{sql}");
        }
        for sql in [
            "COMMIT; DELETE FROM t WHERE id = 1",
            "DELETE FROM t; COMMIT",
            "BEGIN; DELETE FROM t; COMMIT",
            "DELETE FROM t; VACUUM t",
            "CALL p(); DELETE FROM t",
            "SET search_path = x; SHOW search_path",
        ] {
            assert!(!wraps_in_transaction(Postgres, sql), "{sql}");
        }
    }

    /// `BEGIN; …; COMMIT;` is one transaction; anything else isn't.
    #[test]
    fn single_transaction_script() {
        for kind in [Postgres, Mysql, Sqlite] {
            assert_eq!(single_transaction_body(kind, "BEGIN; UPDATE t SET x = 1 WHERE id = 1; COMMIT;").as_deref(), Some("UPDATE t SET x = 1 WHERE id = 1"));
            assert_eq!(
                single_transaction_body(kind, "begin;\nupdate t set note = 'COMMIT; ROLLBACK' where id = 1;\ndelete from s where id = 2;\ncommit").as_deref(),
                Some("update t set note = 'COMMIT; ROLLBACK' where id = 1;\ndelete from s where id = 2")
            );
            assert!(single_transaction_body(kind, "BEGIN; UPDATE t SET x = 1; COMMIT; DELETE FROM t").is_none());
            assert!(single_transaction_body(kind, "BEGIN; UPDATE t SET x = 1; ROLLBACK").is_none());
            assert!(single_transaction_body(kind, "BEGIN; UPDATE t SET x = 1; COMMIT; BEGIN; DELETE FROM t; COMMIT").is_none());
            assert!(single_transaction_body(kind, "BEGIN; UPDATE t SET x = 1; SAVEPOINT a; DELETE FROM t; COMMIT").is_none());
            assert!(single_transaction_body(kind, "BEGIN; UPDATE t SET x = 1; ROLLBACK; DELETE FROM t; COMMIT").is_none());
            assert!(single_transaction_body(kind, "BEGIN; COMMIT").is_none());
            assert!(single_transaction_body(kind, "UPDATE t SET x = 1; COMMIT").is_none());
            assert!(single_transaction_body(kind, "BEGIN; UPDATE t SET x = 1").is_none());
            assert!(single_transaction_body(kind, "UPDATE t SET x = 1").is_none());
        }
        assert!(single_transaction_body(Mysql, "START TRANSACTION; DELETE FROM t WHERE id = 1; COMMIT WORK").is_some());
        // A BEGIN with settings isn't the plain transaction ours would be.
        for kind in [Postgres, Mysql, Sqlite] {
            for begin in ["BEGIN", "BEGIN WORK", "BEGIN TRANSACTION", "begin /* c */", "START TRANSACTION"] {
                assert!(single_transaction_body(kind, &format!("{begin}; DELETE FROM t; COMMIT")).is_some(), "{begin}");
            }
        }
        for begin in [
            "BEGIN READ ONLY",
            "BEGIN READ WRITE",
            "BEGIN ISOLATION LEVEL SERIALIZABLE",
            "BEGIN TRANSACTION ISOLATION LEVEL REPEATABLE READ",
            "BEGIN TRANSACTION READ ONLY",
            "BEGIN DEFERRABLE",
            "BEGIN NOT DEFERRABLE",
            "START TRANSACTION READ ONLY",
            "START TRANSACTION ISOLATION LEVEL SERIALIZABLE",
            "START TRANSACTION WITH CONSISTENT SNAPSHOT",
            "START TRANSACTION, READ ONLY",
            "BEGIN IMMEDIATE",
            "BEGIN EXCLUSIVE",
            "BEGIN DEFERRED",
        ] {
            for kind in [Postgres, Mysql, Sqlite] {
                assert!(single_transaction_body(kind, &format!("{begin}; UPDATE t SET x = 1; COMMIT")).is_none(), "{kind:?} {begin}");
            }
        }
        assert!(single_transaction_body(Mysql, "START TRANSACTION; DELETE FROM t; COMMIT AND CHAIN").is_none());
        assert!(single_transaction_body(Postgres, "BEGIN; DELETE FROM t; PREPARE TRANSACTION 'x'; COMMIT").is_none());
        assert!(single_transaction_body(Postgres, "BEGIN; DELETE FROM t; END").is_none());
        assert!(!commits_midway(Mysql, "UPDATE t SET x = 1; DELETE FROM s"));
        assert!(commits_midway(Mysql, "UPDATE t SET x = 1; ALTER TABLE t DROP COLUMN y"));
        assert!(!commits_midway(Postgres, "ALTER TABLE t DROP COLUMN y"));
        for sql in ["UPDATE t SET x = 1", "/* c */ insert into t values (1); DELETE FROM s;", "REPLACE INTO t VALUES ('COMMIT')"] {
            assert!(changes_rows_only(Mysql, sql), "{sql}");
        }
        for sql in [
            "WITH a AS (SELECT 1) DELETE FROM t",
            "with a (x) as (select (1)), b as (select x from a) update t join b on t.id = b.x set t.n = 0",
            "WITH RECURSIVE c (n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM c WHERE n < 3) DELETE FROM t WHERE id IN (SELECT n FROM c)",
            "(WITH a AS (SELECT 1) UPDATE t SET x = 1)",
        ] {
            assert!(changes_rows_only(Mysql, sql), "{sql}");
        }
        for sql in [
            "", "DROP TABLE t", "DELETE FROM t; COMMIT", "DELETE FROM t; /*! COMMIT */", "DELETE FROM t /*!; DROP TABLE t */", "CALL p()",
            "WITH a AS (SELECT 1) SELECT * FROM a", "WITH a AS (UPDATE t SET x = 1)", "WITH a AS (SELECT 1) DELETE FROM t; DROP TABLE t",
        ] {
            assert!(!changes_rows_only(Mysql, sql), "{sql}");
        }
    }

    #[test]
    fn syntax_errors_of_one_statement_never_ran() {
        use crate::error::DbError;
        let err = |code: &str| {
            let mut e = DbError::query("You have an error in your SQL syntax");
            e.code = Some(code.to_owned());
            e
        };
        let syntax = err("1064 (42000)");
        for sql in ["WITH a AS (SELECT 1) UPDATE t SET x = 1", "ALTER TABLE t ADD", "update t set x = where id = 1", "CREATE TABLE t (id int"] {
            assert!(never_ran(Mysql, sql, &syntax), "{sql}");
        }
        // A procedure body reads as several statements: said as before, to be safe.
        for sql in ["CREATE PROCEDURE p() BEGIN UPDATE t SET x = 1; bad; END", "CALL p()", "EXECUTE s", "BEGIN NOT ATOMIC UPDATE t SET x = 1; PREPARE s FROM 'bad'; EXECUTE s; END", "UPDATE t SET x = 1; ALTER TABLE t ADD", "IF 1 THEN UPDATE t SET x = 1; END IF", ""] {
            assert!(!never_ran(Mysql, sql, &syntax), "{sql}");
        }
        assert!(!never_ran(Mysql, "ALTER TABLE t ADD", &err("1062 (23000)")));
        assert!(!never_ran(Postgres, "ALTER TABLE t ADD", &syntax));
    }

    /// The query editor / "Run SQL File" and the
    /// agent's writes give the same answer.
    #[test]
    fn session_state_behind_a_pool() {
        use crate::agent::guard::sql::{check_write, pg_session_state, Dialect};
        let must_pass = [
            "UPDATE t SET x = 1",
            "update t set x = 1 where id = 2",
            "INSERT INTO t VALUES (1) ON CONFLICT (id) DO UPDATE SET x = excluded.x",
            "ALTER TABLE t ALTER COLUMN x SET DEFAULT 0",
            "ALTER TABLE t SET SCHEMA app",
            "ALTER TABLE t SET (fillfactor = 70)",
            "ALTER ROLE r SET search_path = app",
            "ALTER DATABASE d SET timezone = 'UTC'",
            "SELECT 'SET search_path = x'",
            "SELECT 1 -- SET search_path = x",
            "SELECT 1 /* RESET ALL */",
            "INSERT INTO log(msg) VALUES ('pg_advisory_lock called')",
            "SELECT 'set_config(a,b,false)'",
            "SELECT 1 -- pg_advisory_lock(1)",
            "SET LOCAL search_path = app",
            "set local statement_timeout = 0",
            "SET TRANSACTION READ ONLY",
            "SET TRANSACTION ISOLATION LEVEL SERIALIZABLE",
            "SET CONSTRAINTS ALL DEFERRED",
            "SELECT set_config('search_path', 'app', true)",
            "SELECT set_config('search_path', 'app', true )",
            "SELECT set_config('search_path', 'app', TRUE)",
            "SELECT pg_catalog.set_config('search_path', 'app', true)",
            "SELECT set_config('a', 'b', is_local => true)",
            "SELECT pg_advisory_xact_lock(1)",
            "SELECT pg_try_advisory_xact_lock(1)",
            "CREATE FUNCTION f() RETURNS void LANGUAGE plpgsql AS $$ BEGIN SET LOCAL x.y = 1; END $$",
            "CREATE FUNCTION f() RETURNS void LANGUAGE sql AS $$ SELECT pg_advisory_lock(1) $$",
            "CREATE FUNCTION f() RETURNS text LANGUAGE sql AS $f$ SELECT set_config('a','b',false) $f$",
            "CREATE OR REPLACE FUNCTION q() RETURNS void LANGUAGE plpgsql AS 'BEGIN PERFORM pg_advisory_lock(1); END'",
            "CREATE TEMP TABLE t (x int) ON COMMIT DROP",
            "CREATE UNLOGGED TABLE t (x int)",
            "COMMENT ON TABLE t IS 'SET search_path'",
            "WITH s AS (UPDATE t SET x = 1 RETURNING *) SELECT * FROM s",
            "DO $$ BEGIN UPDATE t SET x = 1; END $$",
            "DO $$ BEGIN SET LOCAL search_path = app; PERFORM set_config('a', 'b', true); END $$",
            "DO $$ BEGIN PERFORM pg_advisory_xact_lock(1); RAISE NOTICE 'SET search_path = x'; END $$",
            "SELECT 1",
        ];
        let must_block = [
            "SET search_path = app",
            "set search_path to app",
            "Set Search_Path = app",
            "/* hi */ SET search_path = app",
            "-- note\nSET search_path = app",
            "SET SESSION search_path = app",
            "SET ROLE other",
            "SET SESSION AUTHORIZATION other",
            "SET TIME ZONE 'UTC'",
            "RESET search_path",
            "RESET ALL",
            "DISCARD ALL",
            "LISTEN ch",
            "UNLISTEN *",
            "PREPARE q AS SELECT 1",
            "DEALLOCATE q",
            "DECLARE c CURSOR WITH HOLD FOR SELECT 1",
            "LOAD 'auto_explain'",
            "CREATE TEMP TABLE t (x int)",
            "CREATE TEMPORARY TABLE t AS SELECT 1",
            "CREATE GLOBAL TEMPORARY TABLE t (x int)",
            "CREATE TEMP VIEW v AS SELECT 1",
            "CREATE OR REPLACE TEMP VIEW v AS SELECT 1",
            "CREATE TEMP SEQUENCE s",
            "CREATE TEMP TABLE t (x int) ON COMMIT DELETE ROWS",
            "SELECT 1 INTO TEMP t",
            "SELECT * INTO TEMPORARY TABLE t FROM pg_class",
            "SELECT pg_advisory_lock(1)",
            "select PG_ADVISORY_LOCK(1)",
            "SELECT pg_catalog.pg_advisory_lock(1)",
            "SELECT pg_advisory_lock_shared(1)",
            "SELECT pg_try_advisory_lock(1)",
            "SELECT pg_try_advisory_lock_shared(1)",
            "SELECT pg_advisory_unlock_all()",
            "WITH l AS (SELECT pg_advisory_lock(42)) SELECT * FROM l",
            "SELECT * FROM (SELECT pg_advisory_lock(42)) s",
            "SELECT pg_advisory_lock /* x */ (1)",
            "SELECT \"pg_advisory_lock\"(1)",
            "SELECT set_config('search_path', 'app', false)",
            "SELECT set_config('search_path', 'app', 'f')",
            "SELECT set_config('search_path', 'app', 'true')",
            "SELECT set_config('search_path', 'app', 0 = 1)",
            "SELECT set_config('search_path', 'app')",
            "SELECT set_config('a', 'b', false), set_config('c', 'd', true)",
            "SELECT set_config('c', 'd', true), set_config('a', 'b', false)",
            "SELECT pg_catalog.set_config('search_path', '', false)",
            "SELECT set_config('a','b', is_local => false)",
            "DO $$ BEGIN SET search_path = app; END $$",
            "DO $$ BEGIN PERFORM set_config('search_path','app',false); END $$",
            "DO $$ BEGIN EXECUTE 'SET search_path = app'; END $$",
            "DO $$ BEGIN PERFORM pg_advisory_lock(1); END $$",
            "DO $$ BEGIN IF true THEN RESET ALL; END IF; END $$",
            "DO 'BEGIN EXECUTE ''LISTEN ch''; END'",
            "DO LANGUAGE plpgsql $b$ BEGIN EXECUTE $q$CREATE TEMP TABLE t (x int)$q$; END $b$",
            "EXPLAIN ANALYZE SELECT pg_advisory_lock(1)",
            "SELECT dblink_connect('x')",
        ];
        let agent = |s: &str| match check_write(Dialect::Postgres, s) {
            Ok(c) => pg_session_state(s, &c.tokens),
            Err(e) => Some(format!("refused: {}", e.message)),
        };
        for s in must_pass {
            assert_eq!(keeps_session_state(Postgres, s), None, "editor: {s}");
            if let Ok(c) = check_write(crate::agent::guard::sql::Dialect::Postgres, s) {
                assert_eq!(pg_session_state(s, &c.tokens), None, "agent: {s}");
            }
        }
        for s in must_block {
            assert!(keeps_session_state(Postgres, s).is_some(), "editor: {s}");
            assert!(agent(s).is_some(), "agent: {s}");
        }
        // The agent never needs a cursor; the editor only minds one that outlives the
        // transaction.
        assert_eq!(keeps_session_state(Postgres, "DECLARE c CURSOR FOR SELECT 1"), None);
        assert!(agent("DECLARE c CURSOR FOR SELECT 1").is_some());
        // Known limitation: a user's own function that takes a lock inside.
        assert_eq!(keeps_session_state(Postgres, "SELECT n111_takes_lock()"), None);
        // Several statements in the editor: any one counts.
        assert!(keeps_session_state(Postgres, "SELECT 1; SET search_path = app").is_some());
        assert_eq!(keeps_session_state(Mysql, "SET autocommit = 0"), None);
    }

    /// Dynamic SQL the check can't read is refused, in the editor
    /// and in the agent's writes, with its own message.
    #[test]
    fn dynamic_sql_behind_a_pool_is_refused() {
        use crate::agent::guard::sql::{check_write, pg_session_state, Dialect, DYNAMIC_SQL};
        let agent = |s: &str| pg_session_state(s, &check_write(Dialect::Postgres, s).unwrap().tokens);
        let mut nested = "SET search_path = app".to_owned();
        for _ in 0..5 {
            nested = format!("EXECUTE '{}'", nested.replace('\'', "''"));
        }
        let mut nested_select = "SELECT 1".to_owned();
        for _ in 0..5 {
            nested_select = format!("EXECUTE '{}'", nested_select.replace('\'', "''"));
        }
        for s in [
            "DO $$ BEGIN EXECUTE 'SE' || 'T search_path = app'; END $$".to_owned(),
            "DO $$ DECLARE q text := 'SET search_path = app'; BEGIN EXECUTE q; END $$".to_owned(),
            "DO $$ BEGIN EXECUTE format('%s search_path = app', 'SET'); END $$".to_owned(),
            "DO $$ BEGIN FOR r IN EXECUTE q LOOP NULL; END LOOP; END $$".to_owned(),
            format!("DO $$ BEGIN {nested}; END $$"),
            // Nested too deep is refused even when the innermost string is harmless.
            format!("DO $$ BEGIN {nested_select}; END $$"),
        ] {
            assert_eq!(keeps_session_state(Postgres, &s).as_deref(), Some(DYNAMIC_SQL), "editor: {s}");
            assert_eq!(agent(&s).as_deref(), Some(DYNAMIC_SQL), "agent: {s}");
        }
        // A DO run from a string: its body is read too.
        for s in [
            "DO $a$ BEGIN EXECUTE $b$ DO $c$ BEGIN SET search_path = app; END $c$ $b$; END $a$",
            "DO $a$ BEGIN EXECUTE 'DO $c$ BEGIN PERFORM pg_advisory_lock(1); END $c$'; END $a$",
        ] {
            assert!(keeps_session_state(Postgres, s).is_some(), "editor: {s}");
            assert!(agent(s).is_some(), "agent: {s}");
        }
        // Still fine: one string literal (with INTO / USING), static trigger and grant syntax.
        for s in [
            "DO $$ BEGIN EXECUTE 'UPDATE t SET x = 1'; END $$",
            "DO $$ DECLARE n int; BEGIN EXECUTE 'SELECT count(*) FROM t WHERE x = $1' INTO n USING 1; END $$",
            "DO $$ BEGIN FOR r IN EXECUTE 'SELECT 1' LOOP NULL; END LOOP; END $$",
            "DO $$ BEGIN CREATE TRIGGER g AFTER INSERT ON t FOR EACH ROW EXECUTE FUNCTION f(); END $$",
            "DO $$ BEGIN GRANT EXECUTE ON FUNCTION f() TO r; END $$",
            "DO $a$ BEGIN EXECUTE $b$ DO $c$ BEGIN UPDATE t SET x = 1; END $c$ $b$; END $a$",
        ] {
            assert_eq!(keeps_session_state(Postgres, s), None, "editor: {s}");
            assert_eq!(agent(s), None, "agent: {s}");
        }
    }

    /// Reading a DO block is linear. Inputs that once took long, each
    /// under 100 ms in a release build (debug builds get more room).
    #[test]
    fn long_do_blocks_are_read_in_linear_time() {
        use crate::agent::guard::sql::{check_write, pg_session_state, Dialect};
        let mut case = String::from("DO $$ DECLARE v int; BEGIN v := CASE ");
        for i in 0..10_000 {
            case.push_str(&format!("WHEN v = {i} THEN {i} "));
        }
        case.push_str("END; END $$");
        let inputs = [
            format!("DO $$ {} END $$", "BEGIN ".repeat(20_000)),
            format!("DO $$ {} END $$", "BEGIN ".repeat(100_000)),
            format!("DO $$ {} END $$", "THEN x ".repeat(100_000)),
            case,
        ];
        let limit = if cfg!(debug_assertions) { 2_000 } else { 100 };
        for s in &inputs {
            let t = std::time::Instant::now();
            assert_eq!(keeps_session_state(Postgres, s), None);
            let editor = t.elapsed().as_millis();
            let t = std::time::Instant::now();
            if let Ok(c) = check_write(Dialect::Postgres, s) {
                assert_eq!(pg_session_state(s, &c.tokens), None);
            }
            let agent = t.elapsed().as_millis();
            eprintln!("{} KB: editor {editor} ms, agent {agent} ms", s.len() / 1024);
            assert!(editor < limit && agent < limit, "{} KB: {editor} / {agent} ms", s.len() / 1024);
        }
    }

    #[test]
    fn control_statements() {
        for s in [
            "BEGIN",
            "begin;",
            "START TRANSACTION READ ONLY",
            "commit",
            "ROLLBACK TO SAVEPOINT a",
            "END",
            "/* x */ abort",
        ] {
            assert!(is_transaction_control(Postgres, s), "{s}");
        }
        for s in ["SELECT 1", "START REPLICA", "SAVEPOINT a", "begin_date", ""] {
            assert!(!is_transaction_control(Mysql, s), "{s}");
        }
    }

    #[test]
    fn what_opens_a_transaction() {
        for (k, s) in [
            (Postgres, "SELECT 1"),
            (Postgres, "-- c\n(SELECT 1) UNION (SELECT 2)"),
            (Postgres, "insert into t values (1)"),
            (Postgres, "SET LOCAL statement_timeout = 0"),
            (Postgres, "SET TRANSACTION ISOLATION LEVEL SERIALIZABLE"),
            (Postgres, "SAVEPOINT s1"),
            (Postgres, "CREATE INDEX i ON t (a)"),
            (Postgres, "LOCK TABLE t IN EXCLUSIVE MODE"),
            (Postgres, "EXPLAIN ANALYZE DELETE FROM t"),
            (Mysql, "UPDATE t SET a = 1"),
            (Mysql, "# note\nDELETE FROM t"),
            (Mysql, "CALL p()"),
            (Sqlite, "WITH x AS (SELECT 1) SELECT * FROM x"),
        ] {
            assert!(opens_transaction(k, s), "{s}");
        }
        for (k, s) in [
            (Postgres, "BEGIN"),
            (Postgres, "VACUUM ANALYZE t"),
            (Postgres, "CREATE DATABASE x"),
            (Postgres, "create unique index concurrently i on t (a)"),
            (Postgres, "DROP INDEX CONCURRENTLY i"),
            (Postgres, "REINDEX DATABASE x"),
            (Postgres, "ALTER SYSTEM SET work_mem = '64MB'"),
            (Postgres, "SET search_path = app"),
            (Postgres, "SHOW work_mem"),
            (Mysql, "SET autocommit = 0"),
            (Mysql, "SET TRANSACTION ISOLATION LEVEL READ COMMITTED"),
            (Mysql, "USE shop"),
            (Mysql, "LOCK TABLES t WRITE"),
            (Mysql, "KILL 12"),
            (Sqlite, "PRAGMA journal_mode = WAL"),
            (Sqlite, "VACUUM"),
            (Sqlite, "ATTACH 'x.db' AS x"),
            (Sqlite, "  "),
        ] {
            assert!(!opens_transaction(k, s), "{s}");
        }
    }
}
