//! SQLite 写语句先数一数 (1.15.0): how many rows a single-table DELETE / UPDATE the AI wrote
//! would change, without running it. SQLite has no way to tell without executing (`EXPLAIN`
//! gives bytecode, `changes()` needs the write), so the statement's own condition is counted
//! with `SELECT count(*)`, behind three guards (docs/novice.md §6):
//!
//! 1. **A narrow shape** read from the guard's tokens (strings, comments and quoted names are
//!    single tokens): `DELETE FROM <name> [AS <alias>] [WHERE …]` and
//!    `UPDATE [OR ROLLBACK|ABORT|FAIL] <name> [AS <alias>] SET … [WHERE …]`. `WITH`,
//!    `RETURNING`, `ORDER BY`, `LIMIT`, `UPDATE … FROM`, `INDEXED BY`, parameters, several
//!    statements, anything else: no count. `UPDATE OR REPLACE` deletes the rows it collides
//!    with and `UPDATE OR IGNORE` skips them, so the condition's count isn't what changes: no
//!    count either. Without an `OR …` of its own, an UPDATE uses the conflict handling the
//!    table's constraints were declared with (`UNIQUE ON CONFLICT REPLACE`, `NOT NULL ON
//!    CONFLICT IGNORE`, …): a table whose definition has `ON CONFLICT REPLACE` or `IGNORE`
//!    gets no count unless the statement says `OR ROLLBACK / ABORT / FAIL` (which overrides
//!    the table's). A trigger on the table that can `RAISE(IGNORE)` skips rows: no count. A
//!    view (changed through `INSTEAD OF` triggers) is never counted.
//! 2. **Only the statement's own text**: the count is put together from slices of the source
//!    at token boundaries — never from anything the database returns — and must then pass
//!    every check 问答 gives a query it runs ([`crate::agent::qaread::check_text`]).
//! 3. **A connection that can't write**: opened with `SQLITE_OPEN_READONLY` and
//!    `PRAGMA query_only`, the agent authorizer (reads and harmless functions only), a time
//!    limit, and the prepared count must be read-only (`sqlite3_stmt_readonly`) with one
//!    column. Even if 1 and 2 were fooled, the file can't be written.
//!
//! The original statement is only ever prepared (never stepped), on another read-only
//! connection with an authorizer that records which tables it would write: the table must be
//! the one read from the shape; others (triggers, cascades) are listed as not counted. It is
//! prepared twice, with `foreign_keys` off and on: what a trigger writes is reported with the
//! trigger's name, and what only appears with foreign keys on is a foreign key action, so a
//! trigger or an action that writes **the same table** (a self reference, 「only one default」,
//! a chain back through another table) is told apart from the statement's own writes
//! ([`Counted::same_table`]).

#![deny(clippy::indexing_slicing, clippy::string_slice, clippy::unwrap_used, clippy::expect_used)]

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::agent::guard::sql::{lex, statements, Backslash, Dialect, Tok, Token};
use crate::drivers::DbKind;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Op {
    Delete,
    Update,
}

/// What the statement is, as read from its tokens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Shape {
    pub op: Op,
    /// The table's name (unquoted), for comparing with what SQLite says it writes.
    pub table: String,
    /// The count statement, from slices of the source only.
    pub count_sql: String,
    /// The statement says `OR ROLLBACK / ABORT / FAIL`, which overrides the conflict handling
    /// declared on the table's constraints.
    pub explicit_or: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Counted {
    pub rows: u64,
    pub table: String,
    /// Other tables the statement writes through triggers or foreign key actions: not counted.
    pub others: Vec<String>,
    /// A trigger or a foreign key action also writes this same table, so more of its rows may
    /// change than were counted.
    pub same_table: bool,
}

/// A name token's text as SQLite reads it.
fn name_of(t: &Token) -> Option<String> {
    match &t.tok {
        Tok::Word(w) => Some(w.clone()),
        Tok::Quoted(q) => Some(q.clone()),
        _ => None,
    }
}

/// Words that end a name or alias: never taken as an alias.
const STOP: &[&str] = &[
    "WHERE", "SET", "INDEXED", "NOT", "RETURNING", "ORDER", "LIMIT", "FROM", "AS", "ON", "USING", "JOIN",
];

fn is_stop(t: &Token) -> bool {
    t.keyword().is_some_and(|k| STOP.contains(&k.as_str()))
}

/// The source between two tokens (inclusive).
fn slice<'a>(src: &'a str, a: &Token, b: &Token) -> Option<&'a str> {
    src.get(a.start..b.end)
}

/// Reads the shape of `src`; `None` for anything outside it.
pub fn shape(src: &str) -> Option<Shape> {
    let tokens = lex(src, Dialect::Sqlite, Backslash::Literal).ok()?;
    let stmts = statements(&tokens);
    let [stmt] = stmts.as_slice() else { return None };
    let stmt: Vec<&Token> = stmt.iter().filter(|t| t.tok != Tok::Semi).collect();
    if stmt.iter().any(|t| t.tok == Tok::Param) {
        return None;
    }
    let mut i: usize;
    let mut explicit_or = false;
    let at = |i: usize| stmt.get(i).copied();
    let op = match at(0)?.keyword()?.as_str() {
        "DELETE" => {
            if !at(1)?.is_word("FROM") {
                return None;
            }
            i = 2;
            Op::Delete
        }
        "UPDATE" => {
            i = 1;
            if at(1)?.is_word("OR") {
                explicit_or = true;
                let k = at(2)?.keyword()?;
                // OR REPLACE / OR IGNORE change other rows or fewer rows than the condition.
                if !["ROLLBACK", "ABORT", "FAIL"].contains(&k.as_str()) {
                    return None;
                }
                i = 3;
            }
            Op::Update
        }
        _ => return None,
    };
    // The table: name or main.name.
    let first = at(i)?;
    let mut table = name_of(first)?;
    if is_stop(first) && matches!(first.tok, Tok::Word(_)) {
        return None;
    }
    let mut last = first;
    i += 1;
    if at(i).is_some_and(|t| t.is_punct(".")) {
        if !table.eq_ignore_ascii_case("main") {
            return None;
        }
        let t = at(i + 1)?;
        table = name_of(t)?;
        last = t;
        i += 2;
    }
    let table_src = slice(src, first, last)?;
    // Optional alias.
    let mut alias_src: Option<&str> = None;
    if at(i).is_some_and(|t| t.is_word("AS")) {
        let a = at(i + 1)?;
        name_of(a)?;
        alias_src = Some(slice(src, a, a)?);
        i += 2;
    } else if let Some(a) = at(i).filter(|t| !is_stop(t) && name_of(t).is_some()) {
        alias_src = Some(slice(src, a, a)?);
        i += 1;
    }
    // Up to the condition.
    if op == Op::Update {
        if !at(i)?.is_word("SET") {
            return None;
        }
        i += 1;
        let mut depth = 0i32;
        let mut found = false;
        while let Some(t) = at(i) {
            if t.is_punct("(") {
                depth += 1;
            } else if t.is_punct(")") {
                depth -= 1;
            } else if depth == 0 {
                if t.is_word("WHERE") {
                    found = true;
                    break;
                }
                if t.is_word("FROM") || t.is_word("RETURNING") || t.is_word("ORDER") || t.is_word("LIMIT") {
                    return None;
                }
            }
            i += 1;
        }
        if depth != 0 {
            return None;
        }
        if !found {
            i = stmt.len();
        }
    }
    let mut cond: Option<&str> = None;
    if let Some(t) = at(i) {
        if !t.is_word("WHERE") {
            return None;
        }
        let a = at(i + 1)?;
        let b = *stmt.last()?;
        let mut depth = 0i32;
        for t in stmt.iter().skip(i + 1) {
            if t.is_punct("(") {
                depth += 1;
            } else if t.is_punct(")") {
                depth -= 1;
            } else if depth == 0 && (t.is_word("RETURNING") || t.is_word("ORDER") || t.is_word("LIMIT")) {
                return None;
            }
            if depth < 0 {
                return None;
            }
        }
        if depth != 0 {
            return None;
        }
        cond = Some(slice(src, a, b)?);
    }
    let mut count_sql = format!("SELECT count(*) FROM {table_src}");
    if let Some(a) = alias_src {
        count_sql.push_str(" AS ");
        count_sql.push_str(a);
    }
    if let Some(c) = cond {
        count_sql.push_str(" WHERE ");
        count_sql.push_str(c);
    }
    Some(Shape { op, table, count_sql, explicit_or })
}

fn open_read_only(path: &Path) -> Option<rusqlite::Connection> {
    use rusqlite::OpenFlags;
    if !path.is_file() {
        return None;
    }
    let conn = crate::drivers::sqlite::open_connection(path, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX).ok()?;
    conn.busy_timeout(Duration::from_millis(500)).ok()?;
    conn.execute_batch("PRAGMA query_only = ON").ok()?;
    Some(conn)
}

/// One write SQLite reports while compiling a statement.
struct Write {
    /// Lower case.
    table: String,
    /// Inside a trigger (not a foreign key action: SQLite gives those no name).
    in_trigger: bool,
}

/// What `stmt` would write (prepared only, never stepped), with foreign key actions on or
/// off; `None` when it doesn't prepare.
fn written(path: &Path, stmt: &str, foreign_keys: bool) -> Option<Vec<Write>> {
    use rusqlite::hooks::{AuthAction as A, Authorization};
    let mut conn = open_read_only(path)?;
    conn.execute_batch(if foreign_keys { "PRAGMA foreign_keys = ON" } else { "PRAGMA foreign_keys = OFF" }).ok()?;
    let seen: Arc<Mutex<Vec<Write>>> = Arc::default();
    let rec = seen.clone();
    conn.authorizer(Some(move |ctx: rusqlite::hooks::AuthContext<'_>| {
        let t = match ctx.action {
            A::Delete { table_name } | A::Insert { table_name } => Some(table_name),
            A::Update { table_name, .. } => Some(table_name),
            _ => None,
        };
        if let Some(t) = t {
            let w = Write { table: t.to_lowercase(), in_trigger: ctx.accessor.is_some() };
            rec.lock().unwrap_or_else(|e| e.into_inner()).push(w);
        }
        Authorization::Allow
    }))
    .ok()?;
    // Prepared and dropped: compiling records the writes, nothing is executed.
    let ok = conn.prepare(stmt).is_ok();
    drop(conn);
    if !ok {
        return None;
    }
    let v = std::mem::take(&mut *seen.lock().unwrap_or_else(|e| e.into_inner()));
    Some(v)
}

/// The connection the count runs on: read-only file, `query_only`, the agent authorizer
/// (reads and harmless functions only) and a time limit. Whatever runs on it can't write.
fn guarded(path: &Path, limit: Duration) -> Option<rusqlite::Connection> {
    let mut conn = open_read_only(path)?;
    let guard = crate::drivers::sqlite::AgentGuard::default().lower();
    conn.authorizer(Some(move |ctx: rusqlite::hooks::AuthContext<'_>| crate::drivers::sqlite::agent_authorizer(ctx, &guard)))
        .ok()?;
    let started = Instant::now();
    conn.progress_handler(1000, Some(move || started.elapsed() > limit)).ok()?;
    Some(conn)
}

/// Whether `name` in the main schema is a table (not a view or anything else).
fn is_table(path: &Path, name: &str) -> bool {
    let Some(conn) = open_read_only(path) else { return false };
    conn.query_row(
        "SELECT type FROM main.sqlite_schema WHERE name = ?1 COLLATE NOCASE AND type IN ('table', 'view')",
        [name],
        |r| r.get::<_, String>(0),
    )
    .is_ok_and(|t| t == "table")
}

/// Whether what is declared on `table` can make the statement change other rows or fewer rows
/// than its condition: an `ON CONFLICT REPLACE / IGNORE` in the table's (or its indexes')
/// definition for an UPDATE without its own `OR …`, or a trigger on the table that can
/// `RAISE(IGNORE)`. Anything that can't be read: yes (no count).
fn declared_otherwise(path: &Path, table: &str, op: Op, explicit_or: bool) -> bool {
    let Some(conn) = open_read_only(path) else { return true };
    let Ok(mut st) = conn.prepare("SELECT type, sql FROM main.sqlite_schema WHERE tbl_name = ?1 COLLATE NOCASE AND sql IS NOT NULL") else {
        return true;
    };
    let Ok(rows) = st.query_map([table], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))).map(|rows| rows.collect::<Result<Vec<_>, _>>()) else {
        return true;
    };
    let Ok(rows) = rows else { return true };
    for (kind, sql) in rows {
        let Ok(tokens) = lex(&sql, Dialect::Sqlite, Backslash::Literal) else { return true };
        let words: Vec<&Token> = tokens.iter().collect();
        let hit = match kind.as_str() {
            // The statement's own OR … overrides the table's; DELETE has no conflicts.
            "table" | "index" => op == Op::Update && !explicit_or && conflict_clause(&words),
            "trigger" => raise_ignore(&words),
            _ => false,
        };
        if hit {
            return true;
        }
    }
    false
}

/// `ON CONFLICT REPLACE` / `ON CONFLICT IGNORE` among a definition's tokens.
fn conflict_clause(t: &[&Token]) -> bool {
    on_conflict(t, &["REPLACE", "IGNORE"])
}

fn on_conflict(t: &[&Token], what: &[&str]) -> bool {
    t.windows(3).any(|w| match w {
        [a, b, c] => a.is_word("ON") && b.is_word("CONFLICT") && what.iter().any(|x| c.is_word(x)),
        _ => false,
    })
}

/// Whether a `CREATE TABLE` declares a constraint `ON CONFLICT REPLACE`: an INSERT or UPDATE
/// without an `OR …` of its own then deletes the rows it collides with. Can't be read: yes.
pub fn declares_replace(create: &str) -> bool {
    match lex(create, Dialect::Sqlite, Backslash::Literal) {
        Ok(tokens) => on_conflict(&tokens.iter().collect::<Vec<_>>(), &["REPLACE"]),
        Err(_) => true,
    }
}

/// `RAISE ( IGNORE` among a trigger's tokens.
fn raise_ignore(t: &[&Token]) -> bool {
    t.windows(3).any(|w| match w {
        [a, b, c] => a.is_word("RAISE") && b.is_punct("(") && c.is_word("IGNORE"),
        _ => false,
    })
}

/// Counts the rows `src` would change on the SQLite file at `path`. `None`: can't tell (the
/// card says 「估算不了」 as before). Blocking: run it off the async threads.
pub fn count(path: &Path, src: &str, limit: Duration) -> Option<Counted> {
    let shape = shape(src)?;
    // 2. Every check 问答 gives a query it runs, on the statement put together.
    crate::agent::qaread::check_text(DbKind::Sqlite, &shape.count_sql).ok()?;
    // The original statement, from its first token (what was read above).
    let tokens = lex(src, Dialect::Sqlite, Backslash::Literal).ok()?;
    let stmts = statements(&tokens);
    let [stmt] = stmts.as_slice() else { return None };
    let (a, b) = (stmt.first()?, stmt.iter().rfind(|t| t.tok != Tok::Semi)?);
    let original = src.get(a.start..b.end)?;
    let plain = written(path, original, false)?;
    // With foreign keys on (a connection may switch them on): SQLite compiles the actions too,
    // through every table they reach, and only those the changed columns set off.
    let full = written(path, original, true)?;
    let table = shape.table.to_lowercase();
    let own = |v: &[Write]| v.iter().filter(|w| w.table == table && !w.in_trigger).count();
    if own(&plain) == 0 || !is_table(path, &shape.table) {
        return None;
    }
    if declared_otherwise(path, &shape.table, shape.op, shape.explicit_or) {
        return None;
    }
    // 3. The count, on a connection that can't write.
    let conn = guarded(path, limit)?;
    let mut st = conn.prepare(&shape.count_sql).ok()?;
    if !st.readonly() || st.column_count() != 1 {
        return None;
    }
    let rows: i64 = st.query_row([], |r| r.get(0)).ok()?;
    drop(st);
    drop(conn);
    let same_table = full.iter().any(|w| w.table == table && w.in_trigger) || own(&full) > own(&plain);
    let mut others: Vec<String> = full.into_iter().map(|w| w.table).filter(|t| *t != table).collect();
    others.sort();
    others.dedup();
    Some(Counted { rows: u64::try_from(rows).ok()?, table: shape.table, others, same_table })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]
    use super::*;

    #[test]
    fn shapes_read() {
        let s = shape("DELETE FROM orders WHERE status = 'cancelled';").unwrap();
        assert_eq!((s.op, s.table.as_str()), (Op::Delete, "orders"));
        assert_eq!(s.count_sql, "SELECT count(*) FROM orders WHERE status = 'cancelled'");
        let s = shape("update main.\"Order Items\" as oi set quantity = quantity + 1, note = 'x; DELETE FROM t' where oi.order_id in (select id from orders where total > 10)").unwrap();
        assert_eq!(s.table, "Order Items");
        assert_eq!(s.count_sql, "SELECT count(*) FROM main.\"Order Items\" AS oi WHERE oi.order_id in (select id from orders where total > 10)");
        let s = shape("UPDATE OR ABORT [products] SET stock = 0").unwrap();
        assert_eq!(s.count_sql, "SELECT count(*) FROM [products]");
        for ok in ["UPDATE OR ROLLBACK t SET a = 1", "UPDATE OR FAIL t SET a = 1", "update or abort t set a = 1"] {
            assert!(shape(ok).is_some(), "{ok}");
        }
        let s = shape("DELETE FROM t x WHERE x.a = 1").unwrap();
        assert_eq!(s.count_sql, "SELECT count(*) FROM t AS x WHERE x.a = 1");
        // SET with a sub-select holding FROM / WHERE.
        let s = shape("UPDATE t SET a = (SELECT max(b) FROM u WHERE u.id = t.id) WHERE t.c = 2").unwrap();
        assert_eq!(s.count_sql, "SELECT count(*) FROM t WHERE t.c = 2");
    }

    #[test]
    fn shapes_refused() {
        for bad in [
            "WITH x AS (SELECT 1) DELETE FROM t WHERE a IN x",
            "DELETE FROM t WHERE a = 1 RETURNING *",
            "DELETE FROM t WHERE a = 1 ORDER BY a LIMIT 3",
            "DELETE FROM t LIMIT 1",
            "UPDATE t SET a = 1 FROM u WHERE u.id = t.id",
            "UPDATE t SET a = 1 RETURNING a",
            "DELETE FROM t INDEXED BY i WHERE a = 1",
            "DELETE FROM t NOT INDEXED WHERE a = 1",
            "DELETE FROM t WHERE a = ?",
            "DELETE FROM t WHERE a = :id",
            "DELETE FROM t WHERE a = 1; DELETE FROM u",
            "DELETE FROM other.t WHERE a = 1",
            "INSERT INTO t VALUES (1)",
            "SELECT * FROM t",
            "DELETE FROM t WHERE (a = 1",
            "UPDATE t SET a = (1 WHERE b = 2",
            "REPLACE INTO t VALUES (1)",
            // OR REPLACE deletes the rows it collides with, OR IGNORE skips some.
            "UPDATE OR REPLACE t SET a = 1",
            "UPDATE OR IGNORE t SET a = 1 WHERE b = 2",
            "update or replace t set a = 1",
            "DROP TABLE t",
        ] {
            assert!(shape(bad).is_none(), "{bad}");
        }
    }

    fn db() -> (std::path::PathBuf, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("n115_count_{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("t.sqlite");
        let c = rusqlite::Connection::open(&p).unwrap();
        c.execute_batch(
            "CREATE TABLE orders (id INTEGER PRIMARY KEY, status TEXT, total REAL, note TEXT);
             WITH RECURSIVE s(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM s WHERE i < 100)
             INSERT INTO orders SELECT i, CASE WHEN i % 4 = 0 THEN 'cancelled' ELSE 'paid' END, i, 'n' FROM s;
             CREATE TABLE log (id INTEGER PRIMARY KEY, what TEXT);
             CREATE TABLE items (id INTEGER PRIMARY KEY, order_id INTEGER REFERENCES orders(id) ON DELETE CASCADE);
             CREATE TRIGGER orders_del AFTER DELETE ON orders BEGIN INSERT INTO log (what) VALUES ('deleted'); END;",
        )
        .unwrap();
        drop(c);
        (dir, p)
    }

    fn bytes(p: &Path) -> Vec<u8> {
        let mut out = std::fs::read(p).unwrap();
        for suffix in ["-wal", "-shm", "-journal"] {
            let mut s = p.as_os_str().to_owned();
            s.push(suffix);
            if let Ok(b) = std::fs::read(std::path::PathBuf::from(s)) {
                out.extend(b);
            }
        }
        out
    }

    #[test]
    fn counts_and_never_writes() {
        let (dir, p) = db();
        let before = bytes(&p);
        let t = Duration::from_secs(3);
        let c = count(&p, "DELETE FROM orders WHERE status = 'cancelled'", t).unwrap();
        assert_eq!(c.rows, 25);
        assert_eq!(c.table, "orders");
        // The trigger's insert and the cascade are listed, not counted.
        assert_eq!(c.others, vec!["items", "log"]);
        assert_eq!(count(&p, "UPDATE orders SET total = total * 2 WHERE total > 90", t).unwrap().rows, 10);
        assert_eq!(count(&p, "update orders set note = 'x' where id in (select id from orders where id <= 7);", t).unwrap().rows, 7);
        assert_eq!(count(&p, "DELETE FROM orders", t).unwrap().rows, 100);
        // Keywords inside strings and comments don't change the count.
        assert_eq!(count(&p, "DELETE FROM orders WHERE note = 'x; DROP TABLE orders; --' /* LIMIT 1 */", t).unwrap().rows, 0);
        assert_eq!(bytes(&p), before);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn hidden_writes_never_run() {
        let (dir, p) = db();
        let before = bytes(&p);
        let t = Duration::from_secs(3);
        for src in [
            "DELETE FROM orders WHERE id = 1; DELETE FROM orders",
            "DELETE FROM orders WHERE id = 1 RETURNING (SELECT 1)",
            "DELETE FROM orders WHERE id IN (SELECT id FROM orders) LIMIT 1",
            "DELETE FROM orders WHERE load_extension('x') IS NULL",
            "DELETE FROM orders WHERE writefile('/tmp/n115_pwn', 'x') > 0",
            "DELETE FROM orders WHERE id = (SELECT 1); ATTACH 'x.db' AS x",
            "DELETE FROM orders WHERE id = 1 --'\n; DELETE FROM log",
            "DELETE FROM orders WHERE id = 1 /* ; */ ; INSERT INTO log VALUES (9, 'x')",
            "WITH d AS (DELETE FROM log RETURNING id) DELETE FROM orders",
            "UPDATE orders SET note = 'a' FROM log WHERE log.id = orders.id",
            "DELETE FROM sqlite_schema WHERE name = 'orders'",
            "DELETE FROM orders WHERE id = \"1\"); DROP TABLE log; --",
            "UPDATE orders SET note = 1 WHERE id = 1); DELETE FROM log; (",
        ] {
            let _ = count(&p, src, t);
        }
        assert!(!Path::new("/tmp/n115_pwn").exists());
        assert_eq!(bytes(&p), before);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn statements_that_dont_prepare_or_differ_give_nothing() {
        let (dir, p) = db();
        let t = Duration::from_secs(3);
        assert!(count(&p, "DELETE FROM nope WHERE a = 1", t).is_none());
        assert!(count(&p, "DELETE FROM orders WHERE nope = 1", t).is_none());
        assert!(count(&dir.join("missing.sqlite"), "DELETE FROM orders", t).is_none());
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Without an `OR …` of its own, an UPDATE uses the
    /// conflict handling declared on the table's constraints, so `ON CONFLICT REPLACE / IGNORE`
    /// in the definition gets no count either (three cases below), unless the
    /// statement's `OR ROLLBACK / ABORT / FAIL` overrides it. A trigger that can
    /// `RAISE(IGNORE)` skips rows: no count.
    #[test]
    fn r115_table_level_conflict_clause() {
        let dir = std::env::temp_dir().join(format!("n115_count_{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("a.sqlite");
        let c = rusqlite::Connection::open(&p).unwrap();
        c.execute_batch(
            "CREATE TABLE u (id INTEGER PRIMARY KEY, email TEXT UNIQUE ON CONFLICT REPLACE); INSERT INTO u VALUES (1,'a'),(2,'b'),(3,'c');
             CREATE TABLE g (id INTEGER PRIMARY KEY, n INT NOT NULL ON CONFLICT IGNORE); INSERT INTO g VALUES (1,1),(2,2);
             CREATE TABLE k (id INTEGER PRIMARY KEY ON CONFLICT REPLACE, v); INSERT INTO k VALUES (1,'x'),(2,'y');
             CREATE TABLE w (id INTEGER PRIMARY KEY, a TEXT, UNIQUE (a) ON   CONFLICT   /* c */ ignore); INSERT INTO w VALUES (1,'p'),(2,'q');
             CREATE TABLE r (id INTEGER PRIMARY KEY, v INT); INSERT INTO r VALUES (1,1),(2,2);
             CREATE TRIGGER r_skip BEFORE UPDATE ON r WHEN NEW.v < 0 BEGIN SELECT RAISE(IGNORE); END;
             CREATE TABLE plain (id INTEGER PRIMARY KEY, email TEXT UNIQUE ON CONFLICT ABORT, note TEXT DEFAULT 'on conflict replace'); INSERT INTO plain VALUES (1,'a','x'),(2,'b','y');",
        )
        .unwrap();
        drop(c);
        let before = bytes(&p);
        let t = Duration::from_secs(3);
        // The cases: 3 rows become 2 / no row changes / 2 rows become 1.
        assert_eq!(count(&p, "UPDATE u SET email = 'a' WHERE id = 2", t), None);
        assert_eq!(count(&p, "UPDATE g SET n = NULL WHERE id >= 1", t), None);
        assert_eq!(count(&p, "UPDATE k SET id = 1 WHERE id = 2", t), None);
        // A table-level constraint, spaced and commented, lower case.
        assert_eq!(count(&p, "UPDATE w SET a = 'p' WHERE id = 2", t), None);
        // RAISE(IGNORE) in a trigger skips rows; for DELETE too.
        assert_eq!(count(&p, "UPDATE r SET v = -1", t), None);
        assert_eq!(count(&p, "DELETE FROM u WHERE id = 1", t).unwrap().rows, 1);
        // The statement's own OR ROLLBACK / ABORT / FAIL overrides the table's.
        assert_eq!(count(&p, "UPDATE OR ABORT u SET email = 'x' WHERE id >= 2", t).unwrap().rows, 2);
        assert_eq!(count(&p, "UPDATE OR FAIL g SET n = 5 WHERE id = 1", t).unwrap().rows, 1);
        // ABORT declared, and the words only inside a string: counted.
        assert_eq!(count(&p, "UPDATE plain SET note = 'z' WHERE id >= 1", t).unwrap().rows, 2);
        assert_eq!(bytes(&p), before);
        // Why: what SQLite really does without OR.
        let c = rusqlite::Connection::open(&p).unwrap();
        assert_eq!(c.execute("UPDATE u SET email = 'a' WHERE id = 2", []).unwrap(), 1);
        assert_eq!(c.query_row("SELECT count(*) FROM u", [], |r| r.get::<_, i64>(0)).unwrap(), 2);
        assert_eq!(c.execute("UPDATE g SET n = NULL WHERE id >= 1", []).unwrap(), 0);
        assert_eq!(c.execute("UPDATE k SET id = 1 WHERE id = 2", []).unwrap(), 1);
        assert_eq!(c.query_row("SELECT count(*) FROM k", [], |r| r.get::<_, i64>(0)).unwrap(), 1);
        assert_eq!(c.execute("UPDATE r SET v = -1", []).unwrap(), 0);
        drop(c);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Rows of the same table that a trigger or a foreign key
    /// action also changes aren't in the count, so the card says so. Each case is counted,
    /// then really run, and the rows compared.
    #[test]
    fn r115_same_table_changed_along() {
        let dir = std::env::temp_dir().join(format!("n115_count_{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        // (case, schema, statement, rows counted, rows really changed, same table, others)
        type Case = (&'static str, &'static str, &'static str, u64, usize, bool, &'static [&'static str]);
        let cases: &[Case] = &[
            ("self trigger", "CREATE TABLE a(id INTEGER PRIMARY KEY, is_default INT); INSERT INTO a VALUES(1,1),(2,0),(3,0),(4,0); CREATE TRIGGER one AFTER UPDATE OF is_default ON a WHEN NEW.is_default=1 BEGIN UPDATE a SET is_default=0 WHERE id<>NEW.id; END;", "UPDATE a SET is_default=1 WHERE id=3", 1, 2, true, &[]),
            ("self trigger delete", "CREATE TABLE a(id INTEGER PRIMARY KEY, grp INT); INSERT INTO a VALUES(1,1),(2,1),(3,1),(4,2); CREATE TRIGGER d AFTER DELETE ON a BEGIN DELETE FROM a WHERE grp=OLD.grp; END;", "DELETE FROM a WHERE id=1", 1, 3, true, &[]),
            ("self cascade delete", "CREATE TABLE a(id INTEGER PRIMARY KEY, parent_id INT REFERENCES a(id) ON DELETE CASCADE); INSERT INTO a VALUES(1,NULL),(2,1),(3,2),(4,3),(5,NULL);", "DELETE FROM a WHERE id=1", 1, 4, true, &[]),
            ("self cascade update", "CREATE TABLE a(id INTEGER PRIMARY KEY, parent_id INT REFERENCES a(id) ON UPDATE CASCADE); INSERT INTO a VALUES(1,NULL),(2,1),(3,1),(4,1);", "UPDATE a SET id=100 WHERE id=1", 1, 4, true, &[]),
            ("self cascade update by rowid", "CREATE TABLE a(id INTEGER PRIMARY KEY, parent_id INT REFERENCES a(id) ON UPDATE CASCADE); INSERT INTO a VALUES(1,NULL),(2,1);", "UPDATE a SET rowid=100 WHERE id=1", 1, 2, true, &[]),
            ("self set null", "CREATE TABLE a(id INTEGER PRIMARY KEY, parent_id INT REFERENCES a ON DELETE SET NULL); INSERT INTO a VALUES(1,NULL),(2,1),(3,1);", "DELETE FROM a WHERE id=1", 1, 3, true, &[]),
            ("triggers back through b", "CREATE TABLE a(id INTEGER PRIMARY KEY, v INT); CREATE TABLE b(id INTEGER PRIMARY KEY, v INT); INSERT INTO a VALUES(1,1),(2,2); INSERT INTO b VALUES(1,1); CREATE TRIGGER t1 AFTER DELETE ON a BEGIN UPDATE b SET v=v+1; END; CREATE TRIGGER t2 AFTER UPDATE ON b BEGIN UPDATE a SET v=0; END;", "DELETE FROM a WHERE id=1", 1, 2, true, &["b"]),
            ("cascades back through b", "CREATE TABLE a(id INTEGER PRIMARY KEY, b INT REFERENCES b(id) ON DELETE CASCADE); CREATE TABLE b(id INTEGER PRIMARY KEY, a INT REFERENCES a(id) ON DELETE CASCADE); PRAGMA foreign_keys=OFF; INSERT INTO a VALUES(1,NULL),(2,10),(3,NULL); INSERT INTO b VALUES(10,1);", "DELETE FROM a WHERE id=1", 1, 2, true, &["b"]),
            ("cascade to b, its trigger back", "CREATE TABLE a(id INTEGER PRIMARY KEY, v INT); CREATE TABLE b(id INTEGER PRIMARY KEY, a INT REFERENCES a(id) ON DELETE CASCADE); INSERT INTO a VALUES(1,1),(2,2); INSERT INTO b VALUES(1,1); CREATE TRIGGER t AFTER DELETE ON b BEGIN UPDATE a SET v=0; END;", "DELETE FROM a WHERE id=1", 1, 2, true, &["b"]),
            ("before trigger deletes same", "CREATE TABLE a(id INTEGER PRIMARY KEY, c INT); INSERT INTO a VALUES(1,1),(2,2),(3,3); CREATE TRIGGER i BEFORE UPDATE ON a BEGIN DELETE FROM a WHERE id=3; END;", "UPDATE a SET c=9 WHERE id=1", 1, 2, true, &[]),
            // Nothing else of the table changes: not said.
            ("self reference, plain column", "CREATE TABLE a(id INTEGER PRIMARY KEY, parent_id INT REFERENCES a(id) ON DELETE CASCADE ON UPDATE CASCADE, v INT); INSERT INTO a VALUES(1,NULL,1),(2,1,2);", "UPDATE a SET v=9 WHERE id=1", 1, 1, false, &[]),
            ("self reference, update cascade, delete", "CREATE TABLE a(id INTEGER PRIMARY KEY, parent_id INT REFERENCES a(id) ON UPDATE CASCADE); INSERT INTO a VALUES(1,NULL),(2,NULL);", "DELETE FROM a WHERE id=1", 1, 1, false, &[]),
            ("trigger for another action", "CREATE TABLE a(id INTEGER PRIMARY KEY, v INT); INSERT INTO a VALUES(1,1),(2,2); CREATE TRIGGER t AFTER DELETE ON a BEGIN UPDATE a SET v=0; END;", "UPDATE a SET v=5 WHERE id=1", 1, 1, false, &[]),
            ("trigger on another column", "CREATE TABLE a(id INTEGER PRIMARY KEY, v INT, w INT); INSERT INTO a VALUES(1,1,1),(2,2,2); CREATE TRIGGER t AFTER UPDATE OF w ON a BEGIN UPDATE a SET v=0; END;", "UPDATE a SET v=5 WHERE id=1", 1, 1, false, &[]),
            ("trigger to a log", "CREATE TABLE a(id INTEGER PRIMARY KEY, v INT); CREATE TABLE log(x); INSERT INTO a VALUES(1,1),(2,2); CREATE TRIGGER t AFTER UPDATE ON a BEGIN INSERT INTO log VALUES(NEW.id); END;", "UPDATE a SET v=5 WHERE id=1", 1, 1, false, &["log"]),
            ("two levels of other tables", "CREATE TABLE a(id INTEGER PRIMARY KEY); CREATE TABLE b(id INTEGER PRIMARY KEY, a INT REFERENCES a ON DELETE CASCADE); CREATE TABLE c(id INTEGER PRIMARY KEY, b INT REFERENCES b ON DELETE SET NULL); INSERT INTO a VALUES(1),(2); INSERT INTO b VALUES(1,1); INSERT INTO c VALUES(1,1);", "DELETE FROM a WHERE id=1", 1, 1, false, &["b", "c"]),
            ("plain", "CREATE TABLE a(k TEXT PRIMARY KEY, v) WITHOUT ROWID; INSERT INTO a VALUES('1','a'),('2','b');", "UPDATE a SET v='1' WHERE k='2'", 1, 1, false, &[]),
        ];
        for (i, (name, ddl, stmt, counted, changed, same, others)) in cases.iter().enumerate() {
            let p = dir.join(format!("{i}.sqlite"));
            let c = rusqlite::Connection::open(&p).unwrap();
            c.execute_batch(ddl).unwrap();
            drop(c);
            let before = bytes(&p);
            let got = count(&p, stmt, Duration::from_secs(3)).unwrap_or_else(|| panic!("{name}: no count"));
            assert_eq!(bytes(&p), before, "{name}");
            let c = rusqlite::Connection::open(&p).unwrap();
            c.execute_batch("PRAGMA foreign_keys=ON").unwrap();
            let dump = || -> Vec<String> {
                let mut st = c.prepare("SELECT * FROM a").unwrap();
                let n = st.column_count();
                let rows = st.query_map([], |r| Ok((0..n).map(|i| format!("{:?}", r.get::<_, rusqlite::types::Value>(i).unwrap())).collect::<Vec<_>>().join(","))).unwrap();
                rows.flatten().collect()
            };
            let was = dump();
            c.execute(stmt, []).unwrap();
            let is = dump();
            assert_eq!(was.iter().filter(|x| !is.contains(x)).count(), *changed, "{name}: rows really changed");
            assert_eq!((got.rows, got.same_table), (*counted, *same), "{name}");
            assert_eq!(got.others, others.to_vec(), "{name}");
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// The count stops at its time limit (a condition that would
    /// run for minutes gives 「估算不了」 near the limit).
    #[test]
    fn r115_count_time_limit() {
        let (dir, p) = db();
        let slow = "DELETE FROM orders WHERE id IN (WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c WHERE x < 20000000) SELECT x FROM c WHERE x < 0)";
        let started = Instant::now();
        assert_eq!(count(&p, slow, Duration::from_millis(300)), None);
        let took = started.elapsed();
        assert!(took < Duration::from_secs(3), "the count ran {took:?}");
        // The same shape with a quick condition is counted (so it was the limit, not the shape).
        let quick = "DELETE FROM orders WHERE id IN (WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c WHERE x < 3) SELECT x FROM c)";
        assert!(count(&p, quick, Duration::from_secs(3)).is_some());
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// `UPDATE OR REPLACE` deletes the row it collides with and
    /// `UPDATE OR IGNORE` skips conflicting rows, so neither gets a count.
    #[test]
    fn r115_or_replace_and_ignore() {
        let dir = std::env::temp_dir().join(format!("n115_count_{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("a.sqlite");
        let c = rusqlite::Connection::open(&p).unwrap();
        c.execute_batch("CREATE TABLE u (id INTEGER PRIMARY KEY, email TEXT UNIQUE); INSERT INTO u VALUES (1,'a'),(2,'b'),(3,'c');").unwrap();
        drop(c);
        let before = bytes(&p);
        let t = Duration::from_secs(3);
        assert_eq!(count(&p, "UPDATE OR REPLACE u SET email = 'a' WHERE id = 2", t), None);
        assert_eq!(count(&p, "UPDATE OR IGNORE u SET email = 'a' WHERE id >= 2", t), None);
        // The forms that stop at a conflict are still counted.
        assert_eq!(count(&p, "UPDATE OR ABORT u SET email = 'x' WHERE id >= 2", t).unwrap().rows, 2);
        assert_eq!(count(&p, "UPDATE OR FAIL u SET email = 'x' WHERE id = 3", t).unwrap().rows, 1);
        assert_eq!(count(&p, "UPDATE OR ROLLBACK u SET email = 'x'", t).unwrap().rows, 3);
        assert_eq!(bytes(&p), before);
        // Why: what OR REPLACE really does (3 rows become 2).
        let c = rusqlite::Connection::open(&p).unwrap();
        c.execute("UPDATE OR REPLACE u SET email = 'a' WHERE id = 2", []).unwrap();
        let left: i64 = c.query_row("SELECT count(*) FROM u", [], |r| r.get(0)).unwrap();
        assert_eq!(left, 2);
        drop(c);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A view changes through its INSTEAD OF triggers, not its rows.
    #[test]
    fn r115_view_instead_of() {
        let dir = std::env::temp_dir().join(format!("n115_count_{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("v.sqlite");
        let c = rusqlite::Connection::open(&p).unwrap();
        c.execute_batch(
            "CREATE TABLE t (id INTEGER PRIMARY KEY, a INT); INSERT INTO t VALUES (1,1),(2,2),(3,3);
             CREATE TABLE audit (x);
             CREATE VIEW v AS SELECT * FROM t;
             CREATE TRIGGER v_del INSTEAD OF DELETE ON v BEGIN INSERT INTO audit VALUES (old.id); END;
             CREATE TRIGGER v_upd INSTEAD OF UPDATE ON v BEGIN UPDATE t SET a = new.a WHERE id = old.id; END;",
        )
        .unwrap();
        drop(c);
        let before = bytes(&p);
        let t = Duration::from_secs(3);
        assert_eq!(count(&p, "DELETE FROM v WHERE a >= 2", t), None);
        assert_eq!(count(&p, "UPDATE V SET a = 0 WHERE a = 1", t), None);
        // The table itself still is.
        assert_eq!(count(&p, "DELETE FROM t WHERE a >= 2", t).unwrap().rows, 2);
        assert_eq!(bytes(&p), before);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// The connection the count runs on can't write by itself,
    /// whatever statement reaches it (the shape and prepare checks aside).
    #[test]
    fn the_count_connection_cannot_write() {
        let (dir, p) = db();
        let before = bytes(&p);
        let conn = guarded(&p, Duration::from_secs(3)).unwrap();
        for w in [
            "DELETE FROM orders",
            "UPDATE orders SET note = 'x'",
            "INSERT INTO log (what) VALUES ('x')",
            "CREATE TABLE n115_new (a)",
            "DROP TABLE log",
            "PRAGMA query_only = OFF",
            "PRAGMA user_version = 7",
            "ATTACH DATABASE ':memory:' AS n115_x",
            "VACUUM",
        ] {
            assert!(conn.execute_batch(w).is_err(), "{w} ran on the count connection");
        }
        // Still refused after the attempts; reads still work.
        let n: i64 = conn.query_row("SELECT count(*) FROM orders", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 100);
        assert!(conn.execute_batch("DELETE FROM orders WHERE id = 1").is_err());
        drop(conn);
        assert_eq!(bytes(&p), before);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
