//! Schema tree and autocompletion, served by the metadata connection.

use tauri::State;

use crate::drivers::{ColumnInfo, CompletionTable, DbKind, TableInfo, TableRef};
use crate::edit::Param;
use crate::error::{DbResult, ErrorKind};
use crate::state::AppState;
use crate::value::Cell;

/// Runs `$body` with `$conn` bound to the relational metadata connection and drops the
/// connection when it fails at the connection level. Metadata reads are safe to repeat, so
/// when an already-open connection turns out to be dead (server restarted, idle timeout)
/// the read is retried once on a fresh one instead of surfacing the error.
macro_rules! with_meta {
    ($state:expr, $id:expr, $db:expr, |$conn:ident| $body:expr) => {{
        let mut retried = false;
        loop {
            let reused = $state.has_meta(&$id, $db).await;
            let result = async {
                let any = $state.meta(&$id, $db).await?;
                let $conn = any.relational()?;
                $body.await
            }
            .await;
            if let Err(e) = &result {
                $state.note_error(&$id, e).await;
                if e.kind == ErrorKind::Connection && reused && !retried {
                    retried = true;
                    continue;
                }
            }
            break result;
        }
    }};
}

#[tauri::command]
pub async fn list_databases(state: State<'_, AppState>, id: String) -> DbResult<Vec<String>> {
    with_meta!(state, id, None, |c| c.list_databases())
}

#[tauri::command]
pub async fn list_schemas(
    state: State<'_, AppState>,
    id: String,
    database: String,
) -> DbResult<Vec<String>> {
    with_meta!(state, id, Some(&database), |c| c.list_schemas(&database))
}

#[tauri::command]
pub async fn list_tables(
    state: State<'_, AppState>,
    id: String,
    database: String,
    schema: Option<String>,
) -> DbResult<Vec<TableInfo>> {
    with_meta!(state, id, Some(&database), |c| c
        .list_tables(&database, schema.as_deref()))
}

#[tauri::command]
pub async fn list_columns(
    state: State<'_, AppState>,
    id: String,
    table: TableRef,
) -> DbResult<Vec<ColumnInfo>> {
    with_meta!(state, id, Some(&table.database), |c| c.list_columns(&table))
}

#[tauri::command]
pub async fn completion_schema(
    state: State<'_, AppState>,
    id: String,
    database: String,
) -> DbResult<Vec<CompletionTable>> {
    with_meta!(state, id, Some(&database), |c| c
        .completion_schema(&database))
}

/// Row estimates from the table statistics (never `COUNT(*)`), for the confirmation before a
/// statement that touches a whole table: PostgreSQL `pg_class.reltuples` (unknown before the
/// first ANALYZE), MySQL `information_schema.TABLES.TABLE_ROWS`, SQLite `sqlite_stat1` (only
/// after ANALYZE). `None` where the statistics say nothing; errors give `None` too.
#[tauri::command]
pub async fn table_row_estimates(
    state: State<'_, AppState>,
    id: String,
    database: String,
    tables: Vec<TableRef>,
) -> DbResult<Vec<Option<u64>>> {
    table_row_estimates_in(&state, id, database, tables).await
}

/// [`table_row_estimates`] without Tauri (integration tests).
pub async fn table_row_estimates_in(
    state: &AppState,
    id: String,
    database: String,
    tables: Vec<TableRef>,
) -> DbResult<Vec<Option<u64>>> {
    let kind = state.store.get(&id).await?.kind;
    let sql = match kind {
        DbKind::Postgres => {
            "SELECT CASE WHEN c.reltuples >= 0 THEN c.reltuples::bigint::text END FROM pg_class c \
             JOIN pg_namespace n ON n.oid = c.relnamespace WHERE n.nspname = $1 AND c.relname = $2"
        }
        DbKind::Mysql => "SELECT TABLE_ROWS FROM information_schema.TABLES WHERE TABLE_SCHEMA = ? AND TABLE_NAME = ?",
        DbKind::Sqlite => "SELECT CAST(stat AS TEXT) FROM sqlite_stat1 WHERE ?1 IS NOT NULL AND tbl = ?2 ORDER BY idx IS NOT NULL LIMIT 1",
        _ => return Ok(vec![None; tables.len()]),
    };
    let mut out = Vec::with_capacity(tables.len());
    for t in &tables {
        let scope = match kind {
            DbKind::Postgres => t.schema.clone().unwrap_or_else(|| "public".into()),
            _ => t.database.clone(),
        };
        let params = vec![Param::Text(scope), Param::Text(t.name.clone())];
        let r = with_meta!(state, id, Some(&database), |c| c
            .exec_params(sql, params.clone()));
        let n = r.ok().and_then(|r| {
            let first = r.rows.into_iter().next()?.into_iter().next()?;
            match first {
                Cell::Text(s) => s.split_whitespace().next()?.parse::<u64>().ok(),
                _ => None,
            }
        });
        out.push(n);
    }
    Ok(out)
}
