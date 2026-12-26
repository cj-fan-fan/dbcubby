//! Project folders and pasted connection strings (1.11.0).
//!
//! A scan reads a folder (see [`crate::project::scan`]) in the background. Passwords found
//! there stay here, in [`ProjectScans`], under the scan's id: the window gets each database
//! as a [`FoundView`] (`hasPassword` only) and refers to it by id. Creating a connection
//! writes its password from here straight into the keychain (dev builds: the 0600 file).
//! When the window closes the list, the scan is forgotten and the passwords are zeroed.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use tauri::State;
use zeroize::Zeroizing;

use crate::drivers::DbKind;
use crate::error::{DbError, DbResult};
use crate::commands::connections::{save_all, SecretInput, ToSave};
use crate::project::connstr::{self, ParseFailure, ParsedView};
use crate::project::diagnose::{self, Diagnosis};
use crate::project::providers::{self, ProviderInfo};
use crate::project::scan::{self, Change, ExistingRef, Found, FoundView, ScanError, ScanStats, Skipped, Status};
use crate::state::AppState;
use crate::store::config::{ConnectionConfig, Environment, SslMode, TlsFiles};
use crate::store::history::now_ms;
use crate::store::projects::{ProjectLink, ProjectRecord, Projects};

pub struct Slot {
    pub root: PathBuf,
    pub found: Vec<Found>,
}

/// Running scans (their cancel switches) and finished ones (their passwords).
#[derive(Default)]
pub struct ProjectScans {
    running: Mutex<HashMap<String, Arc<AtomicBool>>>,
    done: Mutex<HashMap<String, Slot>>,
}

impl ProjectScans {
    fn take(&self, id: &str) -> Option<Slot> {
        self.done.lock().unwrap_or_else(|e| e.into_inner()).remove(id)
    }

    pub fn forget(&self, id: &str) {
        drop(self.take(id));
    }

    fn put(&self, id: &str, slot: Slot) {
        self.done.lock().unwrap_or_else(|e| e.into_inner()).insert(id.to_owned(), slot);
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectScanView {
    pub scan_id: String,
    pub root: String,
    pub name: String,
    pub found: Vec<FoundView>,
    pub skipped: Vec<Skipped>,
    pub stats: ScanStats,
    /// The folder was opened before (its connections are matched to what was found).
    pub remembered: bool,
}

fn folder_name(root: &Path) -> String {
    root.file_name().and_then(|n| n.to_str()).unwrap_or("project").to_owned()
}

/// Scans a project folder in the background. `scan_id` comes from the window, so it can
/// cancel the scan before it ends.
#[tauri::command]
pub async fn project_scan(
    state: State<'_, AppState>,
    scans: State<'_, ProjectScans>,
    projects: State<'_, Projects>,
    scan_id: String,
    path: String,
) -> DbResult<ProjectScanView> {
    scan_in(&state, &scans, &projects, scan_id, path).await
}

/// What a dropped or chosen path is: a folder to scan, too broad, a personal folder to
/// confirm, or a SQLite file (by its header) to connect to.
#[tauri::command]
pub async fn project_path_kind(path: String) -> scan::PathKind {
    crate::i18n::spawn_blocking(move || {
        let home = Some(crate::platform::home());
        scan::path_kind(Path::new(&path), home.as_deref())
    })
    .await
    .unwrap_or(scan::PathKind::Other)
}

/// [`project_scan`] without Tauri (tests).
pub async fn scan_in(state: &AppState, scans: &ProjectScans, projects: &Projects, scan_id: String, path: String) -> DbResult<ProjectScanView> {
    let cancel = Arc::new(AtomicBool::new(false));
    scans.running.lock().unwrap_or_else(|e| e.into_inner()).insert(scan_id.clone(), cancel.clone());
    let root = PathBuf::from(&path);
    let result = crate::i18n::spawn_blocking(move || scan::scan(&root, &cancel)).await;
    scans.running.lock().unwrap_or_else(|e| e.into_inner()).remove(&scan_id);
    let result = match result? {
        Ok(r) => r,
        Err(ScanError::Cancelled) => return Err(DbError::config(trs!(COMMANDS_CANCELED))),
        Err(ScanError::NotADirectory) => return Err(DbError::config(trs!(COMMANDS_PROJECT_NOT_A_FOLDER))),
        Err(ScanError::TooBroad) => return Err(DbError::config(trs!(COMMANDS_PROJECT_TOO_BROAD))),
        Err(ScanError::Io(e)) => return Err(e.into()),
    };
    let root_text = result.root.to_string_lossy().into_owned();
    let name = folder_name(&result.root);
    let record = projects.get(&root_text);
    let remembered = record.is_some();
    projects.opened(&root_text, &name, now_ms())?;
    let conns = state.store.list().await;
    let ids: Vec<String> = conns.iter().map(|c| c.id.clone()).collect();
    let _ = projects.prune(&ids);
    let record = projects.get(&root_text).or(record);
    let mut views: Vec<FoundView> = result.found.iter().map(Found::view).collect();
    annotate(state, &mut views, &result.found, &conns, record.as_ref()).await;
    scans.put(&scan_id, Slot { root: result.root.clone(), found: result.found });
    Ok(ProjectScanView { scan_id, root: root_text, name, found: views, skipped: result.skipped, stats: result.stats, remembered })
}

/// Marks what is already a saved connection, and what changed since a remembered project
/// created its connections. Passwords are compared here; only "changed" goes to the window.
async fn annotate(state: &AppState, views: &mut [FoundView], found: &[Found], conns: &[ConnectionConfig], record: Option<&ProjectRecord>) {
    for (v, f) in views.iter_mut().zip(found) {
        let fp = f.fingerprint();
        let linked = record
            .and_then(|r| r.links.iter().find(|l| l.source_key == f.source_key))
            .and_then(|l| conns.iter().find(|c| c.id == l.conn_id).map(|c| (l, c)));
        if let Some((link, c)) = linked {
            let judged = scan::classify(f).0;
            let stricter = (scan::env_rank(judged) > scan::env_rank(c.environment)).then_some(judged);
            // Asked again only when the judgment itself got stricter since the link was made,
            // so a kept choice is not asked about on every scan.
            let newly_stricter = stricter.is_some() && link.judged.is_none_or(|j| scan::env_rank(judged) > scan::env_rank(j));
            let manual_environment = link.judged.is_some_and(|j| j != c.environment);
            let address_changed = conn_fingerprint(c) != fp;
            let mut password_changed = false;
            if let (Some(pw), true) = (f.password.as_ref(), c.save_password && c.kind != DbKind::Sqlite) {
                let secrets = state.secrets.clone();
                let id = c.id.clone();
                let stored = crate::i18n::spawn_blocking(move || secrets.get_password(&id).map(|p| p.map(Zeroizing::new))).await;
                if let Ok(Ok(stored)) = stored {
                    password_changed = stored.as_deref().map(String::as_str) != Some(pw.as_str());
                }
            }
            if address_changed || password_changed || newly_stricter {
                v.change = Some(Change {
                    conn_id: c.id.clone(),
                    conn_name: c.name.clone(),
                    address_changed,
                    password_changed,
                    environment_from: c.environment,
                    environment_to: stricter,
                    manual_environment,
                });
            } else {
                v.existing = Some(ExistingRef { id: c.id.clone(), name: c.name.clone() });
            }
            continue;
        }
        if f.status == Status::Ready {
            if let Some(c) = conns.iter().find(|c| conn_fingerprint(c) == fp) {
                v.existing = Some(ExistingRef { id: c.id.clone(), name: c.name.clone() });
            }
        }
    }
}

/// [`scan::fingerprint`] of a saved connection (MongoDB by connection string: its host).
fn conn_fingerprint(c: &ConnectionConfig) -> String {
    let (host, port, user) = match (c.kind, c.uri.as_deref()) {
        (DbKind::Mongodb, Some(uri)) => match connstr::parse(uri) {
            Ok(p) => (p.host, p.port, p.user),
            Err(_) => (c.host.clone(), c.port, c.user.clone()),
        },
        _ => (c.host.clone(), c.port, c.user.clone()),
    };
    scan::fingerprint(Some(c.kind), host.as_deref(), port, user.as_deref(), c.database.as_deref(), c.file_path.as_deref())
}

#[tauri::command]
pub fn project_scan_cancel(scans: State<'_, ProjectScans>, scan_id: String) {
    if let Some(c) = scans.running.lock().unwrap_or_else(|e| e.into_inner()).get(&scan_id) {
        c.store(true, Ordering::SeqCst);
    }
}

/// The window closed the list: the passwords read by this scan are dropped (zeroed).
#[tauri::command]
pub fn project_scan_forget(scans: State<'_, ProjectScans>, scan_id: String) {
    scans.forget(&scan_id);
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateItem {
    /// [`FoundView::id`].
    pub id: String,
    pub name: String,
    pub environment: Environment,
}

/// The profile for a database found in a project. TLS follows the provider's rule (never
/// weaker than what the file asked for).
pub fn config_from_found(f: &Found, root: &Path, name: &str, environment: Environment) -> DbResult<ConnectionConfig> {
    let kind = f.kind.ok_or_else(|| DbError::config(trs!(COMMANDS_PROJECT_ITEM_NOT_READY)))?;
    if f.status != Status::Ready {
        return Err(DbError::config(trs!(COMMANDS_PROJECT_ITEM_NOT_READY)));
    }
    let file_path = f.file_path.as_ref().map(|p| {
        let path = Path::new(p);
        if path.is_absolute() { p.clone() } else { root.join(path).to_string_lossy().into_owned() }
    });
    Ok(ConnectionConfig {
        id: String::new(),
        name: name.trim().to_owned(),
        kind,
        color: None,
        environment,
        host: if f.uri.is_some() { None } else { f.host.clone() },
        port: if f.uri.is_some() { None } else { f.port },
        user: if f.uri.is_some() { None } else { f.user.clone() },
        database: f.database.clone(),
        ssl_mode: f.ssl_mode(),
        save_password: f.password.is_some() && kind != DbKind::Sqlite,
        show_system_databases: false,
        file_path,
        uri: f.uri.clone(),
        auth_source: if f.uri.is_some() { None } else { f.auth_source.clone() },
        key_separator: None,
        ssh: None,
        tls: None,
        connect_timeout_secs: f.connect_timeout_secs,
        manual_commit: None,
        transaction_pool: f.pgbouncer.then_some(true),
        redis: None,
    })
}

/// Creates connections for the checked databases of a scan. Passwords go straight from
/// the scan into the keychain.
#[tauri::command]
pub async fn project_create(
    state: State<'_, AppState>,
    scans: State<'_, ProjectScans>,
    projects: State<'_, Projects>,
    scan_id: String,
    items: Vec<CreateItem>,
) -> DbResult<Vec<ConnectionConfig>> {
    let created = create_from_scan(&state, &scans, &projects, &scan_id, &items).await?;
    // Agents and Ask were told by the store (`watch_store`).
    Ok(created)
}

/// [`project_create`] without Tauri (tests).
pub async fn create_from_scan(state: &AppState, scans: &ProjectScans, projects: &Projects, scan_id: &str, items: &[CreateItem]) -> DbResult<Vec<ConnectionConfig>> {
    let slot = scans.take(scan_id).ok_or_else(|| DbError::config(trs!(COMMANDS_PROJECT_SCAN_EXPIRED)))?;
    let result = create_in(state, projects, &slot, items).await;
    scans.put(scan_id, slot);
    result
}

async fn create_in(state: &AppState, projects: &Projects, slot: &Slot, items: &[CreateItem]) -> DbResult<Vec<ConnectionConfig>> {
    // Everything is checked before anything is saved.
    let mut todo = Vec::new();
    for item in items {
        let f = slot.found.iter().find(|f| f.id == item.id).ok_or_else(|| DbError::config(trs!(COMMANDS_PROJECT_SCAN_EXPIRED)))?;
        todo.push((f, config_from_found(f, &slot.root, &item.name, item.environment)?));
    }
    let items = todo.iter().map(|(f, cfg)| to_save(f, cfg.clone())).collect();
    let created: Vec<ConnectionConfig> = save_all(state, items).await?.into_iter().map(|s| s.config).collect();
    let links = todo
        .iter()
        .zip(&created)
        .map(|((f, _), c)| ProjectLink { conn_id: c.id.clone(), source_key: f.source_key.clone(), judged: Some(scan::classify(f).0) })
        .collect();
    projects.link(&slot.root.to_string_lossy(), links)?;
    Ok(created)
}

/// Updates the linked connections of a remembered project with what the scan found (new
/// address and/or password), after the owner confirmed it in the list.
#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub async fn project_update(
    state: State<'_, AppState>,
    scans: State<'_, ProjectScans>,
    projects: State<'_, Projects>,
    scan_id: String,
    items: Vec<String>,
    conn_ids: Vec<String>,
    keep_environment: Vec<String>,
) -> DbResult<Vec<ConnectionConfig>> {
    let updated = update_from_scan(&state, &scans, &projects, &scan_id, &items, &conn_ids, &keep_environment).await?;
    // Agents and Ask were told by the store (`watch_store`).
    Ok(updated)
}

/// [`project_update`] without Tauri (tests).
/// `keep_environment`: connections whose environment stays even though the scan judged
/// stricter (the owner unticked the upgrade). Otherwise a stricter judgment is applied; a
/// looser one never is.
pub async fn update_from_scan(
    state: &AppState,
    scans: &ProjectScans,
    projects: &Projects,
    scan_id: &str,
    items: &[String],
    conn_ids: &[String],
    keep_environment: &[String],
) -> DbResult<Vec<ConnectionConfig>> {
    let slot = scans.take(scan_id).ok_or_else(|| DbError::config(trs!(COMMANDS_PROJECT_SCAN_EXPIRED)))?;
    let result = update_in(state, projects, &slot, items, conn_ids, keep_environment).await;
    scans.put(scan_id, slot);
    result
}

/// The password found goes into the password store, never into the profile.
fn to_save(f: &Found, config: ConnectionConfig) -> ToSave {
    let password = f.password.as_ref().filter(|_| config.save_password).map(|p| String::clone(p));
    ToSave { config, password, secrets: SecretInput::default() }
}

async fn update_in(
    state: &AppState,
    projects: &Projects,
    slot: &Slot,
    items: &[String],
    conn_ids: &[String],
    keep_environment: &[String],
) -> DbResult<Vec<ConnectionConfig>> {
    let mut todo = Vec::new();
    let mut links = Vec::new();
    for (id, conn_id) in items.iter().zip(conn_ids) {
        let f = slot.found.iter().find(|f| &f.id == id).ok_or_else(|| DbError::config(trs!(COMMANDS_PROJECT_SCAN_EXPIRED)))?;
        let old = state.store.get(conn_id).await?;
        let judged = scan::classify(f).0;
        // Stricter is applied unless the user kept the old one; looser never is.
        let environment = if scan::env_rank(judged) > scan::env_rank(old.environment) && !keep_environment.contains(conn_id) {
            judged
        } else {
            old.environment
        };
        let fresh = config_from_found(f, &slot.root, &old.name, environment)?;
        // Address, TLS and password change, and a stricter environment; name, color and the rest stay.
        let next = ConnectionConfig {
            host: fresh.host,
            port: fresh.port,
            user: fresh.user,
            database: fresh.database,
            uri: fresh.uri,
            auth_source: fresh.auth_source,
            file_path: fresh.file_path,
            ssl_mode: match (old.ssl_mode, fresh.ssl_mode) {
                // Never weaker than what the owner had set.
                (Some(o), Some(n)) => Some(stronger(o, n)),
                (o, n) => n.or(o),
            },
            save_password: old.save_password || fresh.save_password,
            transaction_pool: fresh.transaction_pool.or(old.transaction_pool),
            environment,
            ..old.clone()
        };
        links.push(ProjectLink { conn_id: old.id.clone(), source_key: f.source_key.clone(), judged: Some(judged) });
        todo.push(to_save(f, next));
    }
    let updated: Vec<ConnectionConfig> = save_all(state, todo).await?.into_iter().map(|s| s.config).collect();
    for c in &updated {
        state.disconnect(&c.id).await;
    }
    projects.link(&slot.root.to_string_lossy(), links)?;
    Ok(updated)
}

fn rank(m: SslMode) -> u8 {
    match m {
        SslMode::Disable => 0,
        SslMode::Prefer => 1,
        SslMode::Require => 2,
        SslMode::VerifyCa => 3,
        SslMode::VerifyFull => 4,
    }
}

fn stronger(a: SslMode, b: SslMode) -> SslMode {
    if rank(a) >= rank(b) { a } else { b }
}

#[tauri::command]
pub fn project_list(projects: State<'_, Projects>) -> Vec<ProjectRecord> {
    projects.list()
}

#[tauri::command]
pub fn project_remove(projects: State<'_, Projects>, path: String) -> DbResult<()> {
    projects.remove(&path)
}

// ---------------------------------------------------------------------------------------
// Pasted connection strings
// ---------------------------------------------------------------------------------------

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Pasted {
    /// A draft profile (no id, no name) for the connection dialog.
    pub config: Option<ConnectionConfig>,
    /// The password from the string, for the dialog's (masked) password field: the owner
    /// pasted it there, it goes to the keychain on save like a typed one.
    pub password: Option<String>,
    pub parsed: Option<ParsedView>,
    pub hints: Option<Hints>,
    pub failure: Option<ParseFailure>,
    /// A known unsupported type (`sqlserver`, `libsql`…), for "not supported".
    pub scheme: Option<String>,
}

/// Reads a pasted connection string into a draft profile.
#[tauri::command]
pub fn parse_connection_string(text: String) -> Pasted {
    let text = Zeroizing::new(text);
    // Only a known type name goes back, never other text from the string.
    let scheme = connstr::unsupported_name(&text).map(str::to_string);
    let p = match connstr::parse(&text) {
        Ok(p) => p,
        Err(failure) => return Pasted { config: None, password: None, parsed: None, hints: None, failure: Some(failure), scheme },
    };
    let Some(view) = p.view() else {
        return Pasted { config: None, password: None, parsed: None, hints: None, failure: Some(ParseFailure::NotRecognized), scheme };
    };
    let kind = view.kind;
    let info = view.host.as_deref().and_then(|h| providers::detect(kind, h, view.port));
    let ssl_mode = match (kind, info.and_then(|i| i.tls)) {
        (DbKind::Sqlite, _) => None,
        (_, Some(policy)) => Some(providers::ssl_for(policy, view.ssl_mode)),
        (_, None) => view.ssl_mode,
    };
    let tls = TlsFiles { ca_file: view.ca_file.clone(), cert_file: view.cert_file.clone(), key_file: view.key_file.clone() };
    let password = p
        .password
        .as_ref()
        .filter(|_| !view.notes.contains(&connstr::ParseNote::PlaceholderPassword))
        .map(|s| s.to_string());
    let config = ConnectionConfig {
        id: String::new(),
        name: String::new(),
        kind,
        color: None,
        environment: Environment::Dev,
        host: if view.uri.is_some() { None } else { view.host.clone() },
        port: if view.uri.is_some() { None } else { view.port },
        user: if view.uri.is_some() { None } else { view.user.clone() },
        database: view.database.clone(),
        ssl_mode,
        save_password: kind != DbKind::Sqlite,
        show_system_databases: false,
        file_path: view.file_path.clone(),
        uri: view.uri.clone(),
        auth_source: if view.uri.is_some() { None } else { view.auth_source.clone() },
        key_separator: None,
        ssh: None,
        tls: (!tls.is_empty()).then_some(tls),
        connect_timeout_secs: view.connect_timeout_secs,
        manual_commit: None,
        transaction_pool: view.pgbouncer.then_some(true),
        redis: None,
    };
    let hints = hints_for(kind, view.host.as_deref(), view.port, view.ssl_mode, config.transaction_pool);
    Pasted { config: Some(config), password, parsed: Some(view), hints: Some(hints), failure: None, scheme }
}

/// What the connection dialog points out for an address.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Hints {
    pub provider: Option<ProviderInfo>,
    /// The TLS level the provider needs (when stronger than what is set).
    pub recommended_ssl: Option<SslMode>,
    /// Treated as a transaction pooler (setting or address).
    pub transaction_pool: bool,
    /// The address alone says transaction pooler (Supabase 6543, Neon `-pooler`).
    pub transaction_pool_auto: bool,
    /// Neon: may take a few seconds to wake up; the default timeout is longer.
    pub wakes: bool,
}

pub fn hints_for(kind: DbKind, host: Option<&str>, port: Option<u16>, ssl: Option<SslMode>, transaction_pool: Option<bool>) -> Hints {
    let host = host.map(str::trim).filter(|h| !h.is_empty());
    let provider = host.and_then(|h| providers::detect(kind, h, port));
    let recommended_ssl = provider.and_then(|p| p.tls).map(|t| providers::ssl_for(t, ssl)).filter(|r| ssl != Some(*r));
    Hints {
        provider,
        recommended_ssl,
        transaction_pool: providers::transaction_pooled(kind, host, port, transaction_pool),
        transaction_pool_auto: providers::transaction_pooled(kind, host, port, None),
        wakes: providers::wakes_on_connect(kind, host),
    }
}

#[tauri::command]
pub fn connection_hints(kind: DbKind, host: Option<String>, port: Option<u16>, ssl_mode: Option<SslMode>, transaction_pool: Option<bool>) -> Hints {
    hints_for(kind, host.as_deref(), port, ssl_mode, transaction_pool)
}

/// The error the window got (`DbError` as it crossed the IPC boundary).
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ErrorInput {
    pub message: String,
    #[serde(default)]
    pub detail: Option<String>,
    #[serde(default)]
    pub code: Option<String>,
}

/// Explains a failed connection in plain words. `id`: a saved connection; `config`: the
/// dialog's unsaved settings (then `password` is what was typed, for masking).
#[tauri::command]
pub async fn diagnose_connection_error(
    state: State<'_, AppState>,
    id: Option<String>,
    config: Option<ConnectionConfig>,
    password: Option<String>,
    error: ErrorInput,
) -> DbResult<Option<Diagnosis>> {
    let mut e = DbError::connection(error.message);
    e.detail = error.detail;
    e.code = error.code;
    let password = password.map(Zeroizing::new);
    let cfg = match (config, id) {
        (Some(c), _) => c,
        (None, Some(id)) => state.store.get(&id).await?,
        (None, None) => return Ok(None),
    };
    let mut secrets: Vec<Zeroizing<String>> = password.into_iter().collect();
    if !cfg.id.is_empty() {
        if let Ok(Some(pw)) = state.password_for(&cfg).await {
            secrets.push(Zeroizing::new(pw));
        }
    }
    let refs: Vec<&str> = secrets.iter().map(|s| s.as_str()).collect();
    Ok(diagnose::diagnose(&cfg, &e, &refs))
}

/// Opens a provider's documentation page from a diagnosis in the browser. Only the links
/// the diagnosis gives ([`diagnose::DOC_LINKS`]) and the built-in backup pages of the backup
/// tab ([`crate::project::providers::BACKUP_DOC_LINKS`]) are opened.
#[tauri::command]
pub fn open_provider_docs(url: String) -> DbResult<()> {
    let url_ref = url.as_str();
    if !diagnose::DOC_LINKS.contains(&url_ref) && !crate::project::providers::BACKUP_DOC_LINKS.contains(&url_ref) {
        return Err(DbError::config(trs!(COMMANDS_PROJECT_UNKNOWN_LINK)));
    }
    crate::platform::open_url(&url).map_err(|e| DbError::internal(e.to_string()))
}
