//! Sizes and row counts from each database's statistics (never `COUNT(*)` on a big table).

use std::collections::HashMap;
use std::time::Duration;

use super::capture::Tbl;
use crate::drivers::{DbKind, RelationalConnection};
use crate::error::DbResult;
use crate::transfer::dump::{get, query};
use crate::transfer::sqlgen::{quote, string_literal};

/// Estimated bytes and rows of one table; `None` when the statistics say nothing.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Est {
    pub bytes: Option<u64>,
    pub rows: Option<u64>,
    /// Rows counted exactly (small SQLite tables).
    pub exact: bool,
}

/// How long the statistics may take before we give up ("size unknown").
pub const TIMEOUT: Duration = Duration::from_millis(1500);

pub async fn tables(conn: &dyn RelationalConnection, kind: DbKind, list: &[Tbl]) -> HashMap<Tbl, Est> {
    tables_why(conn, kind, list).await.0
}

/// [`tables`], and why the statistics couldn't be read: the error's code (a lock or a timeout
/// the window explains as "the table is busy") or `"TIMEOUT"` when they took too long — on
/// PostgreSQL that is what a table held with ACCESS EXCLUSIVE looks like (1.15.0).
pub async fn tables_why(conn: &dyn RelationalConnection, kind: DbKind, list: &[Tbl]) -> (HashMap<Tbl, Est>, Option<String>) {
    match tokio::time::timeout(TIMEOUT, tables_inner(conn, kind, list)).await {
        Ok(Ok(m)) => (m, None),
        Ok(Err(e)) => (HashMap::new(), Some(e.code.unwrap_or_else(|| "ERROR".to_owned()))),
        Err(_) => (HashMap::new(), Some("TIMEOUT".to_owned())),
    }
}

async fn tables_inner(conn: &dyn RelationalConnection, kind: DbKind, list: &[Tbl]) -> DbResult<HashMap<Tbl, Est>> {
    let mut out = HashMap::new();
    if list.is_empty() {
        return Ok(out);
    }
    match kind {
        DbKind::Postgres => {
            let names: Vec<String> = list
                .iter()
                .map(|t| {
                    string_literal(
                        kind,
                        &crate::transfer::sqlgen::table_name(kind, Some(t.schema.as_deref().unwrap_or("public")), &t.name),
                    )
                })
                .collect();
            // to_regclass: a missing table is NULL, not an error.
            let rows = query(
                conn,
                &format!(
                    "SELECT x.n, pg_total_relation_size(c.oid), c.reltuples::bigint, coalesce(s.n_live_tup, -1) \
                     FROM unnest(ARRAY[{}]::text[]) x(n) JOIN pg_class c ON c.oid = to_regclass(x.n) \
                     LEFT JOIN pg_stat_user_tables s ON s.relid = c.oid",
                    names.join(", ")
                ),
            )
            .await?;
            for (t, n) in list.iter().zip(names.iter()) {
                if let Some(r) = rows.iter().find(|r| &string_literal(kind, &get(r, 0)) == n) {
                    let rel: i64 = get(r, 2).parse().unwrap_or(-1);
                    let live: i64 = get(r, 3).parse().unwrap_or(-1);
                    let rows = if live >= 0 { Some(live as u64) } else if rel >= 0 { Some(rel as u64) } else { None };
                    out.insert(t.clone(), Est { bytes: get(r, 1).parse().ok(), rows, exact: false });
                }
            }
        }
        DbKind::Mysql => {
            let db = list.first().map(|t| t.database.clone()).unwrap_or_default();
            let names: Vec<String> = list.iter().map(|t| string_literal(kind, &t.name)).collect();
            let rows = query(
                conn,
                &format!(
                    "SELECT TABLE_NAME, DATA_LENGTH + INDEX_LENGTH, TABLE_ROWS FROM information_schema.TABLES \
                     WHERE TABLE_SCHEMA = {} AND TABLE_NAME IN ({})",
                    string_literal(kind, &db),
                    names.join(", ")
                ),
            )
            .await?;
            for t in list {
                if let Some(r) = rows.iter().find(|r| get(r, 0) == t.name) {
                    out.insert(t.clone(), Est { bytes: get(r, 1).parse().ok(), rows: get(r, 2).parse().ok(), exact: false });
                }
            }
        }
        DbKind::Sqlite => {
            for t in list {
                let db = if t.database.is_empty() { "main".to_owned() } else { t.database.clone() };
                let bytes = query(
                    conn,
                    &format!(
                        "SELECT sum(pgsize) FROM dbstat({}) WHERE name = {} OR name IN (SELECT name FROM {}.sqlite_master WHERE tbl_name = {} AND type = 'index')",
                        string_literal(kind, &db),
                        string_literal(kind, &t.name),
                        quote(kind, &db),
                        string_literal(kind, &t.name)
                    ),
                )
                .await
                .ok()
                .and_then(|r| r.first().map(|x| get(x, 0)))
                .and_then(|s| s.parse::<u64>().ok());
                // Local file: an exact count is cheap enough for the sizes we back up.
                let rows = query(conn, &format!("SELECT count(*) FROM {}", t.qualified(kind)))
                    .await
                    .ok()
                    .and_then(|r| r.first().map(|x| get(x, 0)))
                    .and_then(|s| s.parse::<u64>().ok());
                let bytes = match bytes {
                    Some(b) => Some(b),
                    None => file_share(conn, &db, rows).await,
                };
                out.insert(t.clone(), Est { bytes, rows, exact: rows.is_some() });
            }
        }
        _ => {}
    }
    Ok(out)
}

/// Without `dbstat`: the whole file as an upper bound.
async fn file_share(conn: &dyn RelationalConnection, db: &str, _rows: Option<u64>) -> Option<u64> {
    let q = |p: &str| format!("PRAGMA {}.{p}", quote(DbKind::Sqlite, db));
    let pages = query(conn, &q("page_count")).await.ok()?.first().map(|r| get(r, 0))?.parse::<u64>().ok()?;
    let size = query(conn, &q("page_size")).await.ok()?.first().map(|r| get(r, 0))?.parse::<u64>().ok()?;
    Some(pages * size)
}

/// The whole database / schema: bytes, from the cheapest statistic.
pub async fn database(conn: &dyn RelationalConnection, kind: DbKind, database: &str) -> Option<u64> {
    let fut = async {
        let sql = match kind {
            DbKind::Postgres => "SELECT pg_database_size(current_database())".to_owned(),
            DbKind::Mysql => format!(
                "SELECT coalesce(sum(DATA_LENGTH + INDEX_LENGTH), 0) FROM information_schema.TABLES WHERE TABLE_SCHEMA = {}",
                string_literal(kind, database)
            ),
            DbKind::Sqlite => {
                let db = if database.is_empty() { "main" } else { database };
                return file_share(conn, db, None).await;
            }
            _ => return None,
        };
        query(conn, &sql).await.ok()?.first().map(|r| get(r, 0))?.parse::<u64>().ok()
    };
    tokio::time::timeout(TIMEOUT, fut).await.ok().flatten()
}
