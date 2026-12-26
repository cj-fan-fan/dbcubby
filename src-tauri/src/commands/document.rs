//! MongoDB: collections in the tree (metadata connection); collection pages, document edits
//! and the query tab (per-tab sessions).

use std::time::Instant;

use tauri::State;

use super::edit::PreviewStatement;
use super::meta_read;
use super::query::with_session;
use crate::drivers::document::DocResultKind;
use crate::drivers::document::{CollectionInfo, DocPage, DocResult, FindRequest, StatementCheck};
use crate::drivers::mongodb::edit::{self as doc_edit, DocChange, DocSaveOutcome};
use crate::drivers::mongodb::shell::{parse_document, parse_value};
use crate::drivers::{mongodb, DEFAULT_MAX_ROWS};
use crate::error::{DbError, DbResult};
use crate::state::{AppState, By};
use crate::store::history::{now_ms, NewEntry};

/// Upper bound for one page / "load more", whatever the UI asks for.
const MAX_DOCS: usize = 5_000;

fn clamp(max: Option<usize>) -> usize {
    max.unwrap_or(DEFAULT_MAX_ROWS).clamp(1, MAX_DOCS)
}

fn ms(started: Instant) -> f64 {
    started.elapsed().as_secs_f64() * 1000.0
}

#[tauri::command]
pub async fn mongo_list_collections(
    state: State<'_, AppState>,
    id: String,
    database: String,
    counts: bool,
) -> DbResult<Vec<CollectionInfo>> {
    meta_read!(state, id, None, |c| c
        .document()?
        .list_collections(&database, counts))
}

#[tauri::command]
pub async fn mongo_find(
    state: State<'_, AppState>,
    session_id: String,
    request: FindRequest,
) -> DbResult<DocPage> {
    with_session(&state, &session_id, async |c| {
        let started = Instant::now();
        let mut page = c.document()?.find(&request).await?;
        page.elapsed_ms = ms(started);
        Ok(page)
    })
    .await
}

#[tauri::command]
pub async fn mongo_count(
    state: State<'_, AppState>,
    session_id: String,
    database: String,
    collection: String,
    filter: Option<String>,
) -> DbResult<u64> {
    with_session(&state, &session_id, async |c| {
        c.document()?
            .count(&database, &collection, filter.as_deref())
            .await
    })
    .await
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub async fn mongo_execute(
    state: State<'_, AppState>,
    session_id: String,
    database: String,
    statement: String,
    max_docs: Option<usize>,
    backup: Option<crate::backup::before::Choice>,
    from: crate::place::Seen,
    run: Option<crate::place::Seen>,
) -> DbResult<DocResult> {
    let place = crate::place::statement(&state, &session_id, &from, run.as_ref()).await?;
    let info = state.session_entry(&session_id).await?.1;
    // Deleting, updating or dropping: the collection is backed up first (1.12.0).
    info.take_stop();
    let cfg = state.still(&info.cfg).await?;
    let backed = super::backup::before_mongo(&state, By::Open(&cfg), &database, &statement, backup.unwrap_or_default()).await;
    // "Stop" pressed during the backup: the statement doesn't run, nothing is asked.
    if info.take_stop() {
        return Err(super::backup::stopped());
    }
    backed?;
    let at = now_ms();
    let started = Instant::now();
    let result = with_session(&state, &session_id, async |c| {
        let mut r = c
            .document()?
            .execute(&database, &statement, clamp(max_docs))
            .await?;
        r.elapsed_ms = ms(started);
        Ok(r)
    })
    .await;
    let (rows, has_more) = match &result {
        Ok(r) if r.kind == DocResultKind::Documents => (Some(r.docs.len() as u64), r.has_more),
        _ => (None, false),
    };
    state.history.record(NewEntry {
        conn_id: info.conn_id.clone(),
        conn_name: info.conn_name.clone(),
        kind: info.kind,
        // The database the statement used: not the shell's default for `show dbs` and the like.
        database: crate::drivers::mongodb::shell::statement_database(&statement, &database),
        statement: statement.clone(),
        executed_at: at,
        elapsed_ms: ms(started),
        rows,
        has_more,
        affected: None,
        error: result.as_ref().err().map(|e| e.message.clone()),
    });
    result.map(|r| DocResult { place: Some(place), ..r })
}

#[tauri::command]
pub async fn mongo_fetch_more(
    state: State<'_, AppState>,
    session_id: String,
    max_docs: Option<usize>,
) -> DbResult<DocResult> {
    with_session(&state, &session_id, async |c| {
        let started = Instant::now();
        let mut r = c.document()?.fetch_more(clamp(max_docs)).await?;
        r.elapsed_ms = ms(started);
        Ok(r)
    })
    .await
}

/// What a statement would do, without running it (parse only).
#[tauri::command]
pub fn mongo_check(statement: String) -> DbResult<StatementCheck> {
    mongodb::check_statement(&statement)
}

// ---- Editing documents in the grid (collection pages, find results) ----------------------

/// The commands a save of grid edits would run, as mongo-shell text.
#[tauri::command]
pub fn mongo_doc_preview(
    collection: String,
    changes: Vec<DocChange>,
) -> DbResult<Vec<PreviewStatement>> {
    Ok(doc_edit::plan(&collection, &changes)?
        .into_iter()
        .map(|c| PreviewStatement {
            sql: c.readable,
            op: c.op,
            change: c.change,
            group: 0,
        })
        .collect())
}

/// Saves grid edits: one guarded `updateOne` / `insertOne` / `deleteOne` per document, in
/// order, each recorded in the history. See [`doc_edit`].
#[tauri::command]
pub async fn mongo_doc_save(
    state: State<'_, AppState>,
    session_id: String,
    database: String,
    collection: String,
    changes: Vec<DocChange>,
    backup: Option<crate::backup::before::Choice>,
    from: crate::place::Seen,
) -> DbResult<DocSaveOutcome> {
    state.session_at(&session_id, &from).await?;
    doc_save_in(&state, &session_id, &database, &collection, &changes, backup.unwrap_or_default()).await
}

/// [`mongo_doc_save`] without Tauri (integration tests).
pub async fn doc_save_in(
    state: &AppState,
    session_id: &str,
    database: &str,
    collection: &str,
    changes: &[DocChange],
    backup: crate::backup::before::Choice,
) -> DbResult<DocSaveOutcome> {
    let cmds = doc_edit::plan(collection, changes)?;
    let info = state.session_entry(session_id).await?.1;
    info.take_stop();
    // The documents as they are before the save (1.15.0); a decision, a failure or "Stop" here
    // means nothing was changed.
    let mut saved = None;
    let r = with_session(state, session_id, async |c| {
        let client = c
            .document()?
            .mongo_client()
            .ok_or_else(|| DbError::unsupported(trs!(COMMANDS_CONNECTION_CANT_EDIT_DOCUMENTS)))?;
        let entry = super::backup::before_docs(state, &info, &client, database, collection, &cmds, backup).await;
        if info.take_stop() {
            if let Ok(Some(e)) = entry {
                state.backups.store.drop_unused(&info.conn_id, std::slice::from_ref(&e.id));
            }
            return Err(super::backup::stopped());
        }
        saved = entry?;
        doc_edit::apply(
            &client,
            database,
            collection,
            &cmds,
            |cmd, elapsed_ms, affected, error| {
                state.history.record(NewEntry {
                    conn_id: info.conn_id.clone(),
                    conn_name: info.conn_name.clone(),
                    kind: info.kind,
                    database: Some(database.to_owned()),
                    statement: cmd.readable.clone(),
                    executed_at: now_ms(),
                    elapsed_ms,
                    rows: None,
                    has_more: false,
                    affected,
                    error: error.map(str::to_owned),
                })
            },
        )
        .await
    })
    .await;
    // Refused before anything changed (someone else changed or deleted the first document):
    // the backup is of no use.
    if let (Some(b), Err(e)) = (&saved, &r) {
        let none = e.data.as_ref().and_then(|d| d.get("applied")).and_then(|a| a.as_array()).is_some_and(Vec::is_empty);
        if none && matches!(e.code.as_deref(), Some("DOC_CONFLICT" | "DOC_GONE")) {
            state.backups.store.drop_unused(&info.conn_id, std::slice::from_ref(&b.id));
        }
    }
    r
}

/// Shell or Extended JSON text of a value (a document when `document`) → the Extended JSON
/// the grid keeps. Errors carry the position.
#[tauri::command]
pub fn mongo_normalize(text: String, document: bool) -> DbResult<String> {
    if document {
        if text.trim().is_empty() {
            return Err(DbError::query(trs!(
                COMMANDS_DOCUMENT_CANT_EMPTY_WRITE_LEAST
            )));
        }
        parse_document(&text, trs!(COMMANDS_DOCUMENT))
            .map(|d| mongodb::doc_text(&d))
            .map_err(mongodb::parse_err)
    } else {
        parse_value(&text)
            .map(|b| mongodb::bson_text(&b))
            .map_err(mongodb::parse_err)
    }
}
