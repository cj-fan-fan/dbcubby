//! The last check before a change is committed (since 1.15.0): it changed no more rows
//! than its rows backup has. It doesn't rely on the planning being right; what it finds is
//! undone and the user is asked.

use crate::drivers::{DbKind, RelationalConnection};
use crate::error::{DbError, DbResult};
use crate::transfer::dump::{get, query};
use crate::transfer::sqlgen::string_literal;

/// What a rows backup expects of the change.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Expect {
    /// Rows the change itself names that are in the backup.
    pub named: u64,
    /// Row changes in all, foreign keys included (what SQLite's `total_changes()` counts).
    pub changes: u64,
}

/// SQLite: rows changed on this connection so far, foreign key actions and triggers included
/// (rows `REPLACE` pushes out are not; see `docs/backup.md` 19). `None` elsewhere.
pub async fn total_changes(conn: &dyn RelationalConnection, kind: DbKind) -> DbResult<Option<u64>> {
    if kind != DbKind::Sqlite {
        return Ok(None);
    }
    let rows = query(conn, "SELECT total_changes()").await?;
    let n = rows.first().and_then(|r| get(r, 0).parse().ok());
    n.map(Some).ok_or_else(|| DbError::internal("no total_changes()"))
}

/// More rows changed than the backup has: how many. `affected`: what the server said the
/// statement changed; `base`: [`total_changes`] before it; `tables`: the tables changed.
/// Triggers on them (and virtual tables) write rows of their own: those are told about before
/// the change, so there only the rows the statement names count.
pub async fn unexpected(conn: &dyn RelationalConnection, kind: DbKind, e: Expect, affected: Option<u64>, base: Option<u64>, tables: &[String]) -> DbResult<Option<u64>> {
    if let Some(n) = affected.filter(|n| *n > e.named) {
        return Ok(Some(n));
    }
    let Some(base) = base else { return Ok(None) };
    let Some(now) = total_changes(conn, kind).await? else { return Ok(None) };
    let n = now.saturating_sub(base);
    if n <= e.changes || writes_more(conn, kind, tables).await? {
        return Ok(None);
    }
    Ok(Some(n))
}

async fn writes_more(conn: &dyn RelationalConnection, kind: DbKind, tables: &[String]) -> DbResult<bool> {
    let names: Vec<String> = tables.iter().map(|t| string_literal(kind, &t.to_ascii_lowercase())).collect();
    let sql = format!(
        "SELECT count(*) FROM (SELECT type, lower(tbl_name) AS t, sql FROM main.sqlite_master \
         UNION ALL SELECT type, lower(tbl_name), sql FROM temp.sqlite_master) \
         WHERE t IN ({}) AND (type = 'trigger' OR type = 'table' AND sql LIKE 'create virtual%')",
        names.join(", ")
    );
    Ok(query(conn, &sql).await?.first().is_some_and(|r| get(r, 0) != "0"))
}

/// The server stopped the query because the user asked it to. (MySQL's code comes with its
/// SQL state: `1317 (70100)`.)
pub fn was_stopped(e: &DbError) -> bool {
    let code = e.code.as_deref().and_then(|c| c.split(' ').next());
    matches!(code, Some("57014" | "70100" | "1317" | "SQLITE_INTERRUPT" | "CANCELLED"))
}
