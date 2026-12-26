//! Editing query results (MySQL, PostgreSQL, SQLite). Which columns can be edited comes
//! from the drivers' column origins (never from parsing the SQL), checked in
//! [`crate::result_edit::analyze`]; saving reuses the table-edit save, one group per table.
//!
//! Lookups (table structures, planner shape, hex) use the metadata connection, so they
//! neither slow the tab's session nor end its unfinished result. Table structures are
//! cached per connection; a save reads them again in the session.

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use serde::Deserialize;
use tauri::State;

use super::edit::{hex_of, CellHex, GroupsOutcome, PreviewStatement, SaveGroup};
use super::meta_read;
use crate::drivers::{DbKind, TableRef};
use crate::edit::{self, CellValue, Param, TableMeta};
use crate::error::{DbError, DbResult};
use crate::result_edit::{self, QueryShape, Resolved, ResultColumn, ResultEditInfo};
use crate::state::{AppState, SessionInfo};
use crate::value::{Cell, ColumnOrigin};

/// How long the editability lookups may take before the result is shown read-only.
const LOOKUP_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResultColumnIn {
    pub name: String,
    #[serde(default)]
    pub origin: Option<ColumnOrigin>,
}

#[tauri::command]
pub async fn result_edit_info(
    state: State<'_, AppState>,
    session_id: String,
    sql: Option<String>,
    columns: Vec<ResultColumnIn>,
) -> DbResult<ResultEditInfo> {
    edit_info_in(&state, &session_id, sql.as_deref(), columns).await
}

/// [`result_edit_info`] without Tauri (integration tests). `sql`: the statement that made
/// the result, `None` when it came from a script of several statements (PostgreSQL and
/// SQLite then keep the result read-only: the planner check needs the one statement).
pub async fn edit_info_in(
    state: &AppState,
    session_id: &str,
    sql: Option<&str>,
    columns: Vec<ResultColumnIn>,
) -> DbResult<ResultEditInfo> {
    let (_, info) = state.session_entry(session_id).await?;
    if !matches!(info.kind, DbKind::Postgres | DbKind::Mysql | DbKind::Sqlite) {
        return Err(DbError::unsupported(trs!(
            COMMANDS_QUERY_RESULTS_KIND_DATABASE_CANT
        )));
    }
    let lookups = async {
        let resolved = resolve(state, &info, &columns).await?;
        let tables: HashSet<TableRef> =
            resolved.iter().flatten().map(|r| r.table.clone()).collect();
        let mut metas = HashMap::new();
        for t in tables {
            let meta = table_meta(state, &info, &t).await.map_err(|e| e.message);
            metas.insert(t, meta);
        }
        let shape = if result_edit::needs_shape(info.kind) && !metas.is_empty() {
            Some(match sql {
                Some(sql) => query_shape(state, &info, sql).await.map_err(|e| e.message),
                None => Err(trs!(COMMANDS_STATEMENT_RETURNING_SEVERAL_RESULTS).to_string()),
            })
        } else {
            None
        };
        DbResult::Ok((resolved, metas, shape))
    };
    let (resolved, metas, shape) = tokio::time::timeout(LOOKUP_TIMEOUT, lookups)
        .await
        .map_err(|_| DbError::query(trs!(COMMANDS_READING_TABLE_STRUCTURE_TIMED_OUT)))??;
    let columns: Vec<ResultColumn> = columns
        .into_iter()
        .zip(resolved)
        .map(|(c, origin)| ResultColumn {
            name: c.name,
            origin,
        })
        .collect();
    Ok(result_edit::analyze(&columns, &metas, shape.as_ref()))
}

/// Origins as tables and column names. PostgreSQL reports ids, read from the catalog.
async fn resolve(
    state: &AppState,
    info: &SessionInfo,
    columns: &[ResultColumnIn],
) -> DbResult<Vec<Option<Resolved>>> {
    if info.kind != DbKind::Postgres {
        return Ok(columns
            .iter()
            .map(|c| {
                let o = c.origin.as_ref()?;
                let table = TableRef {
                    database: o.database.clone()?,
                    schema: None,
                    name: o.table.clone()?,
                };
                Some(Resolved {
                    table,
                    column: o.column.clone(),
                    alias: o.alias.clone(),
                })
            })
            .collect());
    }
    let oids: Vec<u32> = {
        let set: HashSet<u32> = columns
            .iter()
            .filter_map(|c| c.origin.as_ref()?.table_oid)
            .collect();
        set.into_iter().collect()
    };
    if oids.is_empty() {
        return Ok(columns.iter().map(|_| None).collect());
    }
    let list = oids
        .iter()
        .map(u32::to_string)
        .collect::<Vec<_>>()
        .join(",");
    let db = info.database.as_deref();
    let rows = meta_read!(state, info.conn_id, db, |c| async {
        let rel = c.relational()?;
        let tables = rel
            .exec_params(
                "SELECT c.oid::text, n.nspname::text, c.relname::text FROM pg_catalog.pg_class c \
                 JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
                 WHERE c.oid = ANY(string_to_array($1, ',')::oid[])",
                vec![Param::Text(list.clone())],
            )
            .await?;
        let attrs = rel
            .exec_params(
                "SELECT a.attrelid::text, a.attnum::text, a.attname::text FROM pg_catalog.pg_attribute a \
                 WHERE a.attrelid = ANY(string_to_array($1, ',')::oid[]) AND a.attnum > 0 AND NOT a.attisdropped",
                vec![Param::Text(list.clone())],
            )
            .await?;
        DbResult::Ok((tables.rows, attrs.rows))
    })?;
    let text = |row: &[Cell], i: usize| match row.get(i) {
        Some(Cell::Text(t)) => Some(t.clone()),
        _ => None,
    };
    let mut tables: HashMap<u32, TableRef> = HashMap::new();
    for row in &rows.0 {
        if let (Some(oid), Some(schema), Some(name)) = (text(row, 0), text(row, 1), text(row, 2)) {
            if let Ok(oid) = oid.parse() {
                let database = info.database.clone().unwrap_or_default();
                tables.insert(
                    oid,
                    TableRef {
                        database,
                        schema: Some(schema),
                        name,
                    },
                );
            }
        }
    }
    let mut names: HashMap<(u32, i16), String> = HashMap::new();
    for row in &rows.1 {
        if let (Some(oid), Some(num), Some(name)) = (text(row, 0), text(row, 1), text(row, 2)) {
            if let (Ok(oid), Ok(num)) = (oid.parse(), num.parse()) {
                names.insert((oid, num), name);
            }
        }
    }
    Ok(columns
        .iter()
        .map(|c| {
            let o = c.origin.as_ref()?;
            let oid = o.table_oid?;
            let table = tables.get(&oid)?.clone();
            let column = o.attnum.and_then(|n| names.get(&(oid, n)).cloned());
            Some(Resolved {
                table,
                column,
                alias: None,
            })
        })
        .collect())
}

/// A table's structure from the cache, else the metadata connection.
async fn table_meta(state: &AppState, info: &SessionInfo, table: &TableRef) -> DbResult<TableMeta> {
    if let Some(m) = state.cached_table_meta(&info.conn_id, table) {
        return Ok(m);
    }
    let db = meta_database(info, table);
    let meta = meta_read!(state, info.conn_id, db.as_deref(), |c| async {
        c.relational()?.table_meta(table).await
    })?;
    state.cache_table_meta(&info.conn_id, table.clone(), meta.clone());
    Ok(meta)
}

/// The database the metadata connection must be on: PostgreSQL connects per database.
fn meta_database(info: &SessionInfo, table: &TableRef) -> Option<String> {
    match info.kind {
        DbKind::Postgres => info.database.clone(),
        DbKind::Mysql => Some(table.database.clone()),
        _ => info.database.clone(),
    }
}

async fn query_shape(state: &AppState, info: &SessionInfo, sql: &str) -> DbResult<QueryShape> {
    let db = info.database.as_deref();
    meta_read!(state, info.conn_id, db, |c| async {
        c.relational()?.query_shape(sql).await
    })
}

#[tauri::command]
pub async fn result_preview(
    state: State<'_, AppState>,
    session_id: String,
    groups: Vec<SaveGroup>,
) -> DbResult<Vec<PreviewStatement>> {
    result_preview_in(&state, &session_id, &groups).await
}

/// [`result_preview`] without Tauri (integration tests). Uses the cached structures: the
/// session may hold an unfinished result that a catalog read would end.
pub async fn result_preview_in(
    state: &AppState,
    session_id: &str,
    groups: &[SaveGroup],
) -> DbResult<Vec<PreviewStatement>> {
    let (_, info) = state.session_entry(session_id).await?;
    let mut out = Vec::new();
    for (g, group) in groups.iter().enumerate() {
        let meta = table_meta(state, &info, &group.table).await?;
        let plan = edit::plan(info.kind, &group.table, &meta, &group.changes)?;
        out.extend(plan.statements.into_iter().map(|s| PreviewStatement {
            sql: s.readable,
            op: s.op,
            change: s.change,
            group: g,
        }));
    }
    Ok(out)
}

#[tauri::command]
pub async fn result_save(
    state: State<'_, AppState>,
    session_id: String,
    groups: Vec<SaveGroup>,
    manual_commit: Option<bool>,
    database: Option<String>,
    backup: Option<crate::backup::before::Choice>,
    from: crate::place::Seen,
) -> DbResult<GroupsOutcome> {
    state.session_at(&session_id, &from).await?;
    result_save_with(
        &state,
        &session_id,
        &groups,
        manual_commit.unwrap_or(false),
        database,
        backup.unwrap_or_default(),
    )
    .await
}

/// [`result_save`] without Tauri (integration tests).
pub async fn result_save_in(
    state: &AppState,
    session_id: &str,
    groups: &[SaveGroup],
    manual_commit: bool,
    database: Option<String>,
) -> DbResult<GroupsOutcome> {
    result_save_with(state, session_id, groups, manual_commit, database, crate::backup::before::Choice::Skip).await
}

/// [`result_save_in`] with the backup of the changed rows first (1.12.0).
pub async fn result_save_with(
    state: &AppState,
    session_id: &str,
    groups: &[SaveGroup],
    manual_commit: bool,
    database: Option<String>,
    backup: crate::backup::before::Choice,
) -> DbResult<GroupsOutcome> {
    if groups.iter().any(|g| g.key.is_none()) {
        return Err(DbError::config(trs!(COMMANDS_MISSING_KEY_USED_LOCATE_ROWS)));
    }
    let (_, info) = state.session_entry(session_id).await?;
    let out = super::edit::save_groups_with(state, session_id, groups, manual_commit, database, backup).await;
    if out.is_err() {
        // The structure may have changed: the next check reads it again.
        state.forget_table_metas(&info.conn_id);
    }
    out
}

#[tauri::command]
pub async fn result_cell_hex(
    state: State<'_, AppState>,
    session_id: String,
    table: TableRef,
    key: Vec<CellValue>,
    column: String,
) -> DbResult<CellHex> {
    result_cell_hex_in(&state, &session_id, &table, key, &column).await
}

/// [`result_cell_hex`] without Tauri. Read on the metadata connection (committed data).
pub async fn result_cell_hex_in(
    state: &AppState,
    session_id: &str,
    table: &TableRef,
    key: Vec<CellValue>,
    column: &str,
) -> DbResult<CellHex> {
    let (_, info) = state.session_entry(session_id).await?;
    let meta = table_meta(state, &info, table).await?;
    let db = meta_database(&info, table);
    meta_read!(state, info.conn_id, db.as_deref(), |c| async {
        hex_of(
            c.relational()?.as_ref(),
            info.kind,
            table,
            &meta,
            key.clone(),
            column,
        )
        .await
    })
}

/// Forgets cached table structures (the UI refreshed or changed a table).
#[tauri::command]
pub async fn forget_table_metas(state: State<'_, AppState>, conn_id: String) -> DbResult<()> {
    state.forget_table_metas(&conn_id);
    Ok(())
}
