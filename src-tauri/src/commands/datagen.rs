//! Test data generation (`datagen/`): the dialog's plan, previews, and the job that inserts
//! (reported like an import: `transfer://progress` / `transfer://done`).
//!
//! Never on a production connection: every command checks the profile's environment first,
//! whatever the UI shows.

use serde::Serialize;
use serde_json::Value;
use tauri::{AppHandle, State};

use super::transfer::{close, open, spawn};
use crate::transfer::job::About;
use crate::datagen::gen::Locale;
use crate::datagen::mongo::{self, MongoRequest};
use crate::datagen::redis::{self as redis_gen, RedisRequest};
use crate::datagen::sql::{self, PreviewTable, SqlRequest, TablePlan};
use crate::drivers::{AnyConnection, DbKind, TableRef};
use crate::error::{DbError, DbResult};
use crate::state::AppState;
use crate::store::config::{ConnectionConfig, Environment};
use crate::store::datagen_prefs::DatagenPrefs;

/// Rows shown before inserting.
pub const PREVIEW_ROWS: usize = 20;

/// The profile, unless it is a production connection.
pub async fn guard(state: &AppState, conn_id: &str) -> DbResult<ConnectionConfig> {
    allowed(state.store.get(conn_id).await?)
}

/// [`guard`], and the connection to write through, from the same settings.
pub async fn guarded_open(state: &AppState, conn_id: &str, database: Option<&str>) -> DbResult<(AnyConnection, DbKind)> {
    guarded_open_at(state, conn_id, database, None).await
}

/// [`guarded_open`] for a table, collection or database listed at `from`.
pub async fn guarded_open_at(state: &AppState, conn_id: &str, database: Option<&str>, from: Option<&crate::place::Seen>) -> DbResult<(AnyConnection, DbKind)> {
    let saved = state.saved_at(conn_id, from).await?;
    let kind = allowed(saved.0.clone())?.kind;
    let conn = state.open_saved(&saved, database).await?;
    if let Ok(rel) = conn.relational() {
        crate::plain_strings::mysql(&**rel, kind).await?;
    }
    Ok((conn, kind))
}

fn allowed(cfg: ConnectionConfig) -> DbResult<ConnectionConfig> {
    if cfg.environment == Environment::Prod {
        return Err(
            DbError::config(trs!(COMMANDS_TEST_DATA_CANT_GENERATED_PRODUCTION))
                .with_hint(trs!(COMMANDS_TEST_DATA_CAN_ONLY_WRITTEN)),
        );
    }
    Ok(cfg)
}

fn relational(kind: DbKind) -> DbResult<()> {
    match kind {
        DbKind::Postgres | DbKind::Mysql | DbKind::Sqlite => Ok(()),
        _ => Err(DbError::unsupported(trs!(
            COMMANDS_KIND_DATABASE_ISNT_GENERATED_TABLE
        ))),
    }
}

pub async fn plan_in(
    state: &AppState,
    conn_id: &str,
    database: &str,
    tables: &[TableRef],
    locale: Locale,
) -> DbResult<Vec<TablePlan>> {
    let cfg = guard(state, conn_id).await?;
    relational(cfg.kind)?;
    let (conn, kind) = open(state, conn_id, Some(database)).await?;
    let r = sql::plans(&**conn.relational()?, kind, tables, locale).await;
    close(conn).await;
    r
}

pub async fn preview_in(
    state: &AppState,
    conn_id: &str,
    database: &str,
    request: &SqlRequest,
) -> DbResult<Vec<PreviewTable>> {
    let cfg = guard(state, conn_id).await?;
    relational(cfg.kind)?;
    let (conn, kind) = open(state, conn_id, Some(database)).await?;
    let r = sql::preview(&**conn.relational()?, kind, request, PREVIEW_ROWS).await;
    close(conn).await;
    r
}

#[tauri::command]
pub async fn datagen_plan(
    state: State<'_, AppState>,
    conn_id: String,
    database: String,
    tables: Vec<TableRef>,
    locale: Option<Locale>,
) -> DbResult<Vec<TablePlan>> {
    plan_in(
        &state,
        &conn_id,
        &database,
        &tables,
        locale.unwrap_or_default(),
    )
    .await
}

#[tauri::command]
pub async fn datagen_preview(
    state: State<'_, AppState>,
    conn_id: String,
    database: String,
    request: SqlRequest,
) -> DbResult<Vec<PreviewTable>> {
    preview_in(&state, &conn_id, &database, &request).await
}

#[tauri::command]
pub async fn datagen_start(
    app: AppHandle,
    state: State<'_, AppState>,
    conn_id: String,
    database: String,
    request: SqlRequest,
    from: crate::place::Seen,
) -> DbResult<String> {
    let cfg = guard(&state, &conn_id).await?;
    relational(cfg.kind)?;
    let (conn, kind) = guarded_open_at(&state, &conn_id, Some(&database), Some(&from)).await?;
    let rel = conn.relational()?.clone();
    Ok(spawn(&app, About::generates(&cfg.name), move |job| async move {
        let r = sql::run(rel, kind, &request, &job).await;
        close(conn).await;
        r
    }))
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Inferred {
    pub template: String,
    /// Documents sampled (0: the collection is empty; the template is an example).
    pub sampled: u64,
}

pub async fn mongo_infer_in(
    state: &AppState,
    conn_id: &str,
    database: &str,
    collection: &str,
    locale: Locale,
) -> DbResult<Inferred> {
    guard(state, conn_id).await?;
    let (conn, _) = open(state, conn_id, None).await?;
    let client = conn
        .document()?
        .mongo_client()
        .ok_or_else(|| DbError::unsupported(trs!(COMMANDS_NOT_MONGODB_CONNECTION)))?;
    let r = mongo::infer(client, database, collection, 200, locale).await;
    close(conn).await;
    let (template, sampled) = r?;
    Ok(Inferred { template, sampled })
}

#[tauri::command]
pub async fn datagen_mongo_infer(
    state: State<'_, AppState>,
    conn_id: String,
    database: String,
    collection: String,
    locale: Option<Locale>,
) -> DbResult<Inferred> {
    mongo_infer_in(
        &state,
        &conn_id,
        &database,
        &collection,
        locale.unwrap_or_default(),
    )
    .await
}

#[tauri::command]
pub async fn datagen_mongo_preview(
    state: State<'_, AppState>,
    conn_id: String,
    request: MongoRequest,
) -> DbResult<Vec<String>> {
    guard(&state, &conn_id).await?;
    mongo::preview(&request, PREVIEW_ROWS)
}

#[tauri::command]
pub async fn datagen_mongo_start(
    app: AppHandle,
    state: State<'_, AppState>,
    conn_id: String,
    request: MongoRequest,
    from: crate::place::Seen,
) -> DbResult<String> {
    let cfg = guard(&state, &conn_id).await?;
    // Checked before the job starts, so a bad template is an error in the dialog.
    mongo::Template::parse(&request.template, request.locale, 1)?;
    let (conn, _) = guarded_open_at(&state, &conn_id, None, Some(&from)).await?;
    let client = conn
        .document()?
        .mongo_client()
        .ok_or_else(|| DbError::unsupported(trs!(COMMANDS_NOT_MONGODB_CONNECTION)))?;
    Ok(spawn(&app, About::generates(&cfg.name), move |job| async move {
        let r = mongo::run(client, &request, &job).await;
        close(conn).await;
        r
    }))
}

#[tauri::command]
pub async fn datagen_redis_preview(
    state: State<'_, AppState>,
    conn_id: String,
    request: RedisRequest,
) -> DbResult<Vec<String>> {
    guard(&state, &conn_id).await?;
    redis_gen::preview(&request, PREVIEW_ROWS)
}

#[tauri::command]
pub async fn datagen_redis_start(
    app: AppHandle,
    state: State<'_, AppState>,
    conn_id: String,
    request: RedisRequest,
    from: crate::place::Seen,
) -> DbResult<String> {
    let cfg = guard(&state, &conn_id).await?;
    redis_gen::KeyMaker::new(&request, 1)?;
    let (conn, _) = guarded_open_at(&state, &conn_id, None, Some(&from)).await?;
    let kv = conn.key_value()?.clone();
    Ok(spawn(&app, About::generates(&cfg.name), move |job| async move {
        let r = redis_gen::run(kv, &request, &job).await;
        close(conn).await;
        r
    }))
}

#[tauri::command]
pub fn datagen_prefs_get(
    prefs: State<'_, DatagenPrefs>,
    conn_id: String,
    place: String,
) -> Option<Value> {
    prefs.get(&conn_id, &place)
}

#[tauri::command]
pub fn datagen_prefs_save(
    prefs: State<'_, DatagenPrefs>,
    conn_id: String,
    place: String,
    value: Value,
) -> DbResult<()> {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    prefs.save(&conn_id, &place, value, now)
}
