//! ER diagram commands (MySQL, PostgreSQL, SQLite). The model is a metadata read, served by
//! the connection's metadata connection (no session per diagram); dragged positions and
//! display options live in `er_layouts.json` ([`ErLayouts`]).

use tauri::State;

use super::meta_read;
use crate::design::ops;
use crate::drivers::{DbKind, TableRef};
use crate::er::model::ErModel;
use crate::er::read;
use crate::error::{DbError, DbResult};
use crate::state::AppState;
use crate::store::er_layouts::{ErLayout, ErLayouts};
use crate::store::history::now_ms;
use crate::store::virtual_relations::{VirtualRelation, VirtualRelations, VirtualSet};
use std::sync::Arc;

fn er_kind(kind: DbKind) -> DbResult<()> {
    match kind {
        DbKind::Mysql | DbKind::Postgres | DbKind::Sqlite => Ok(()),
        _ => Err(DbError::unsupported(trs!(
            COMMANDS_ONLY_MYSQL_POSTGRESQL_SQLITE_HAVE
        ))),
    }
}

/// Every table of `database` (PostgreSQL: of `schema`, or of every schema when `None`), its
/// columns, keys and relations, declared and guessed.
#[tauri::command]
pub async fn er_model(
    state: State<'_, AppState>,
    conn_id: String,
    database: String,
    schema: Option<String>,
) -> DbResult<ErModel> {
    er_model_in(&state, &conn_id, &database, schema.as_deref()).await
}

/// [`er_model`] without Tauri (integration tests).
pub async fn er_model_in(
    state: &AppState,
    conn_id: &str,
    database: &str,
    schema: Option<&str>,
) -> DbResult<ErModel> {
    let kind = state.store.get(conn_id).await?.kind;
    er_kind(kind)?;
    let id = conn_id.to_owned();
    meta_read!(state, id, Some(database), |c| async {
        let rel = c.relational()?;
        read::load(rel.as_ref(), kind, database, schema).await
    })
}

/// Foreign keys and virtual relations of a whole database: JOIN completion in the SQL editor
/// and "跳到关联行" in the data grid. Columns are not sent.
#[tauri::command]
pub async fn er_links(
    state: State<'_, AppState>,
    vrels: State<'_, Arc<VirtualRelations>>,
    conn_id: String,
    database: String,
) -> DbResult<Vec<crate::er::links::Link>> {
    let model = er_model_in(&state, &conn_id, &database, None).await?;
    Ok(crate::er::links::links(
        &model,
        &vrels.get(&conn_id, &database),
    ))
}

/// A table's DDL as the database prints it (the diagram's "查看 DDL").
#[tauri::command]
pub async fn er_table_ddl(
    state: State<'_, AppState>,
    conn_id: String,
    table: TableRef,
) -> DbResult<String> {
    let kind = state.store.get(&conn_id).await?.kind;
    er_kind(kind)?;
    meta_read!(state, conn_id, Some(&table.database), |c| async {
        let rel = c.relational()?;
        ops::table_ddl(rel.as_ref(), kind, &table).await
    })
}

// Async so the file is read and written off the main thread (sync commands run on it).
#[tauri::command]
pub async fn er_layout_get(
    layouts: State<'_, ErLayouts>,
    key: String,
) -> DbResult<Option<ErLayout>> {
    Ok(layouts.get(&key))
}

#[tauri::command]
pub async fn er_layout_save(
    layouts: State<'_, ErLayouts>,
    key: String,
    layout: ErLayout,
) -> DbResult<()> {
    layouts.save(&key, layout, now_ms())
}

#[tauri::command]
pub async fn er_layout_reset(layouts: State<'_, ErLayouts>, key: String) -> DbResult<()> {
    layouts.reset(&key)
}

/// Writes an export to the file the user picked: text (SVG, Mermaid) or base64 bytes (PNG).
#[tauri::command]
pub async fn er_export_save(
    path: String,
    text: Option<String>,
    base64: Option<String>,
) -> DbResult<()> {
    let bytes = match (text, base64) {
        (Some(t), _) => t.into_bytes(),
        (None, Some(b)) => data_encoding::BASE64
            .decode(b.as_bytes())
            .map_err(|e| DbError::internal(tr!(COMMANDS_EXPORTED_DATA_WRONG_E, e)))?,
        (None, None) => return Err(DbError::internal(trs!(COMMANDS_NOTHING_WRITE))),
    };
    std::fs::write(&path, bytes)
        .map_err(|e| DbError::internal(tr!(COMMANDS_COULDNT_WRITE_PATH_E, path, e)))
}

// ---- Virtual relations (app data only; nothing is sent to the database) ------------------------

/// The virtual relations and dismissed suggestions of a connection's database.
#[tauri::command]
pub async fn vrel_get(
    vrels: State<'_, Arc<VirtualRelations>>,
    conn_id: String,
    database: String,
) -> DbResult<VirtualSet> {
    Ok(vrels.get(&conn_id, &database))
}

/// Adds a virtual relation (no id) or changes one; returns the database's set.
#[tauri::command]
pub async fn vrel_save(
    vrels: State<'_, Arc<VirtualRelations>>,
    conn_id: String,
    database: String,
    relation: VirtualRelation,
) -> DbResult<VirtualSet> {
    vrels.upsert(&conn_id, &database, relation, now_ms())
}

#[tauri::command]
pub async fn vrel_delete(
    vrels: State<'_, Arc<VirtualRelations>>,
    conn_id: String,
    database: String,
    id: String,
) -> DbResult<VirtualSet> {
    vrels.delete(&conn_id, &database, &id)
}

/// Dismisses suggestions by signature (`dismissed: false` offers them again).
#[tauri::command]
pub async fn vrel_dismiss(
    vrels: State<'_, Arc<VirtualRelations>>,
    conn_id: String,
    database: String,
    signatures: Vec<String>,
    dismissed: bool,
) -> DbResult<VirtualSet> {
    vrels.dismiss(&conn_id, &database, &signatures, dismissed)
}
