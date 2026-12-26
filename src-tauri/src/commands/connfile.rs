//! Exporting and importing connection profiles (`.dbconn` files, see `store::connfile`).
//!
//! The decrypted contents of a file being imported stay in the backend between the preview
//! and the import ([`PendingImports`]); passwords never go to the UI.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use tauri::{AppHandle, State};
use zeroize::Zeroizing;

use crate::agent::access::Sensitive;
use crate::error::{DbError, DbResult};
use crate::notes::Notes;
use crate::state::AppState;
use crate::store::config::ConnectionConfig;
use crate::store::connfile::{
    self, Choice, ImportReport, KdfParams, MissingFile, Payload, PreviewItem,
};
use crate::store::virtual_relations::VirtualRelations;
use std::sync::Arc;

/// Files opened for import, waiting for the user's choices. Only the latest one is kept;
/// dropping an entry wipes its passwords from memory.
#[derive(Default)]
pub struct PendingImports(Mutex<HashMap<String, Pending>>);

struct Pending {
    payload: Payload,
    encrypted: bool,
}

impl PendingImports {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, Pending>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportRequest {
    /// Connections to export (in the order of the connection list).
    pub ids: Vec<String>,
    /// Set: include the stored passwords and encrypt the whole file with this passphrase.
    pub passphrase: Option<String>,
    pub path: String,
    /// Include the connections' virtual relations (ER diagram).
    #[serde(default)]
    pub virtual_relations: bool,
    /// Include the connections' notes (1.8.0).
    #[serde(default)]
    pub notes: bool,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportSummary {
    pub path: String,
    pub connections: usize,
    pub secrets: usize,
    pub host_keys: usize,
    pub encrypted: bool,
    pub virtual_relations: usize,
    pub notes: usize,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportPreview {
    pub token: String,
    pub encrypted: bool,
    pub exported_at: String,
    pub exported_by: String,
    pub items: Vec<PreviewItem>,
    /// SSH server keys in the file.
    pub host_keys: usize,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChoiceInput {
    pub index: usize,
    pub choice: Choice,
}

/// "DBCubby 0.1.0（构建 abc1234 · 2026-12-10）", written into exported files.
pub fn exported_by(app: &AppHandle) -> String {
    tr!(
        COMMANDS_APP_NAME_VERSION_BUILD,
        app_name = app.package_info().name,
        version = app.package_info().version,
        build = super::build_label()
    )
}

pub async fn export_in(
    state: &AppState,
    request: ExportRequest,
    exported_by: &str,
    kdf: KdfParams,
    vrels: Option<Arc<VirtualRelations>>,
    notes: Option<Arc<Notes>>,
    marks: &(dyn Fn(&str) -> Vec<Sensitive> + Sync),
) -> DbResult<ExportSummary> {
    let ExportRequest {
        ids,
        passphrase,
        path,
        virtual_relations,
        notes: with_notes,
    } = request;
    let vrels = vrels.filter(|_| virtual_relations);
    let notes = notes.filter(|_| with_notes);
    let passphrase = passphrase.map(Zeroizing::new);
    if let Some(p) = &passphrase {
        connfile::check_passphrase(p)?;
    }
    let configs: Vec<ConnectionConfig> = state
        .store
        .list()
        .await
        .into_iter()
        .filter(|c| ids.contains(&c.id))
        .collect();
    if configs.is_empty() {
        return Err(DbError::config(trs!(COMMANDS_CHOOSE_LEAST_ONE_CONNECTION)));
    }
    // Sensitive marks by connection, read now: the notes of sensitive columns go without
    // their value meanings, as in the Markdown export's default.
    let marks: HashMap<String, Vec<Sensitive>> = configs
        .iter()
        .map(|c| (c.id.clone(), marks(&c.id)))
        .collect();
    let secrets = state.secrets.clone();
    let env = state.tunnels.env.clone();
    let by = exported_by.to_owned();
    crate::i18n::spawn_blocking(move || {
        // Reading the store may ask for the keychain once (release builds).
        let store = passphrase.is_some().then_some(&secrets);
        let mut payload =
            connfile::collect(&configs, store, vrels.as_deref(), &env.known_hosts, &by)?;
        if let Some(n) = &notes {
            for e in &mut payload.connections {
                e.notes = n.of_connection(&e.config.id);
                let m = marks
                    .get(&e.config.id)
                    .map(Vec::as_slice)
                    .unwrap_or_default();
                if !m.is_empty() {
                    for (db, dn) in e.notes.iter_mut() {
                        super::notes::strip_sensitive_values(dn, e.config.kind, m, db);
                    }
                }
            }
        }
        let bytes = connfile::encode(&payload, passphrase.as_deref().map(String::as_str), kdf)?;
        connfile::write_file(&PathBuf::from(&path), &bytes)?;
        Ok(ExportSummary {
            path,
            connections: payload.connections.len(),
            secrets: payload.secret_count(),
            host_keys: payload.known_hosts.len(),
            encrypted: passphrase.is_some(),
            virtual_relations: payload
                .connections
                .iter()
                .flat_map(|e| e.virtual_relations.values())
                .map(|s| s.relations.len())
                .sum(),
            notes: payload
                .connections
                .iter()
                .flat_map(|e| e.notes.values())
                .map(|n| n.tables.len() + n.terms.len() + n.examples.len())
                .sum(),
        })
    })
    .await?
}

pub async fn import_open_in(
    state: &AppState,
    pending: &PendingImports,
    path: String,
    passphrase: Option<String>,
) -> DbResult<ImportPreview> {
    let passphrase = passphrase.map(Zeroizing::new);
    let decoded = crate::i18n::spawn_blocking(move || {
        connfile::read_file(
            &PathBuf::from(path),
            passphrase.as_deref().map(String::as_str),
        )
    })
    .await??;
    let existing = state.store.list().await;
    let items = connfile::preview(&decoded.payload, &existing);
    let token = uuid::Uuid::new_v4().to_string();
    let preview = ImportPreview {
        token: token.clone(),
        encrypted: decoded.encrypted,
        exported_at: decoded.payload.exported_at.clone(),
        exported_by: decoded.payload.exported_by.clone(),
        host_keys: decoded.payload.known_hosts.len(),
        items,
    };
    let mut map = pending.lock();
    map.clear();
    map.insert(
        token,
        Pending {
            payload: decoded.payload,
            encrypted: decoded.encrypted,
        },
    );
    Ok(preview)
}

/// Imports the file opened as `token`: all of it (by the choices) or, on any failure,
/// nothing. Overwritten connections that are open reconnect with their new settings.
pub async fn import_apply_in(
    state: &AppState,
    pending: &PendingImports,
    token: &str,
    choices: Vec<ChoiceInput>,
    vrels: Option<&VirtualRelations>,
    notes: Option<&Notes>,
) -> DbResult<ImportReport> {
    let entry = pending
        .lock()
        .remove(token)
        .ok_or_else(|| DbError::config(trs!(COMMANDS_IMPORT_NO_LONGER_VALID_CHOOSE)))?;
    let choices: HashMap<usize, Choice> =
        choices.into_iter().map(|c| (c.index, c.choice)).collect();
    let existing = state.store.list().await;
    let secrets = state.secrets.clone();
    let env = state.tunnels.env.clone();
    let (entry, existing, planned) = crate::i18n::spawn_blocking(move || {
        // Looking up an overwritten connection's stored secrets may ask for the keychain.
        let mut stored = |id: &str| secrets.keys_of(id);
        let planned = connfile::plan(
            &entry.payload,
            entry.encrypted,
            &existing,
            &choices,
            &mut stored,
            &env.known_hosts,
        );
        (entry, existing, planned)
    })
    .await?;
    let plan = match planned {
        Ok(plan) => plan,
        Err(e) => {
            pending.lock().insert(token.to_owned(), entry);
            return Err(e);
        }
    };
    let replaced = plan.replaced.clone();
    let imported_notes = plan.notes.clone();
    match connfile::apply(
        plan,
        &existing,
        &state.store,
        &state.secrets,
        &state.tunnels.env,
        vrels,
        &|id| state.forget_password(id),
    )
    .await
    {
        Ok(mut report) => {
            for id in replaced {
                state.disconnect(&id).await;
            }
            // Notes go in after the connections; a failure here leaves the connections
            // imported and says so.
            if let (Some(n), false) = (notes, imported_notes.is_empty()) {
                match n.import(&imported_notes) {
                    Ok((_, count)) => report.notes = count,
                    Err(e) => report.notes_error = Some(e.message),
                }
            }
            Ok(report)
        }
        Err(e) => {
            // The connections are as before: the same file can be imported again without the
            // passphrase. (Also when the passwords couldn't go back: importing again writes
            // both.)
            pending.lock().insert(token.to_owned(), entry);
            Err(e)
        }
    }
}

#[tauri::command]
pub async fn conn_export(
    app: AppHandle,
    state: State<'_, AppState>,
    vrels: State<'_, Arc<VirtualRelations>>,
    notes: State<'_, Arc<Notes>>,
    request: ExportRequest,
) -> DbResult<ExportSummary> {
    export_in(
        &state,
        request,
        &exported_by(&app),
        KdfParams::DEFAULT,
        Some(vrels.inner().clone()),
        Some(notes.inner().clone()),
        &|id| super::notes::sensitive_marks(&app, id),
    )
    .await
}

/// Reads a `.dbconn` file and returns what an import would do. An encrypted file without
/// `passphrase` fails with `CONN_FILE_NEED_PASSPHRASE` (the UI then asks for it).
#[tauri::command]
pub async fn conn_import_open(
    state: State<'_, AppState>,
    pending: State<'_, PendingImports>,
    path: String,
    passphrase: Option<String>,
) -> DbResult<ImportPreview> {
    import_open_in(&state, &pending, path, passphrase).await
}

#[tauri::command]
pub async fn conn_import_apply(
    app: AppHandle,
    state: State<'_, AppState>,
    pending: State<'_, PendingImports>,
    vrels: State<'_, Arc<VirtualRelations>>,
    notes: State<'_, Arc<Notes>>,
    token: String,
    choices: Vec<ChoiceInput>,
) -> DbResult<ImportReport> {
    let before = state.store.list().await;
    let report = import_apply_in(
        &state,
        &pending,
        &token,
        choices,
        Some(&vrels),
        Some(&notes),
    )
    .await?;
    access_after_import(&app, &state, &before).await;
    Ok(report)
}

/// Connections an import overwrote: agents and Ask were told by the store (`watch_store`).
/// One that now points somewhere else (another server, database or file) is closed to
/// agents again, as a new connection would be.
async fn access_after_import(
    app: &AppHandle,
    state: &AppState,
    before: &[crate::store::config::ConnectionConfig],
) {
    use tauri::Manager;
    let Some(agent) = app.try_state::<Arc<crate::agent::Agent>>() else {
        return;
    };
    for old in before {
        let Ok(new) = state.store.get(&old.id).await else {
            continue;
        };
        if !old.same_connection(&new) {
            let _ = agent.access.remove(&old.id);
            agent.connection_changed(state, &old.id).await;
        }
    }
}

/// The import dialog was closed: forget the file (and its passwords).
#[tauri::command]
pub fn conn_import_cancel(pending: State<'_, PendingImports>, token: String) {
    pending.lock().remove(&token);
}

/// Saved connections that refer to files missing on this machine (SQLite database, SSH
/// keys, certificates), by connection id.
#[tauri::command]
pub async fn connection_missing_files(
    state: State<'_, AppState>,
) -> DbResult<HashMap<String, Vec<MissingFile>>> {
    let list = state.store.list().await;
    Ok(crate::i18n::spawn_blocking(move || {
        list.iter()
            .filter_map(|c| {
                let missing = connfile::missing_files(c);
                (!missing.is_empty()).then(|| (c.id.clone(), missing))
            })
            .collect()
    })
    .await?)
}

/// Missing files of a profile being edited (the connection dialog's warnings).
#[tauri::command]
pub async fn missing_files_of(config: ConnectionConfig) -> DbResult<Vec<MissingFile>> {
    Ok(crate::i18n::spawn_blocking(move || connfile::missing_files(&config)).await?)
}
