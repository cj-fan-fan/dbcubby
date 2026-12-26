//! Query history, favorites, app settings, trusted SSH hosts, and quitting with open
//! transactions.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};

use serde::Serialize;
use tauri::{AppHandle, Emitter, Manager, State};

use crate::error::{DbError, DbResult};
use crate::ssh::known_hosts::{self, ListedKey};
use crate::state::AppState;
use crate::store::favorites::Favorite;
use crate::store::history::{HistoryEntry, HistoryQuery};
use crate::store::open_tabs::{Loaded, OpenTabs, Prefs, Put};
use crate::store::settings::AppSettings;
use std::sync::Arc;

// ---- History ---------------------------------------------------------------------------

#[tauri::command]
pub async fn history_list(
    state: State<'_, AppState>,
    query: HistoryQuery,
) -> DbResult<Vec<HistoryEntry>> {
    let h = state.history.clone();
    crate::i18n::spawn_blocking(move || h.list(&query)).await?
}

#[tauri::command]
pub async fn history_delete(state: State<'_, AppState>, id: i64) -> DbResult<()> {
    let h = state.history.clone();
    crate::i18n::spawn_blocking(move || h.delete(id)).await?
}

#[tauri::command]
pub async fn history_clear(state: State<'_, AppState>) -> DbResult<()> {
    let h = state.history.clone();
    crate::i18n::spawn_blocking(move || h.clear()).await?
}

/// Which of `texts` may hold a password ([`texts_with_secrets_by_rules`]), or set a user
/// variable used where a password goes, in an open tab or by a statement run this run
/// ([`crate::store::uservar::Linked`]): the web view keeps none of those in its own storage,
/// the Redis console's ↑ / ↓ history and remembered placeholder values (1.17.0; a placeholder's
/// value is asked about as the statement with `'?'` in its place, `SET @p = '?'`).
#[tauri::command]
pub fn texts_with_secrets(state: State<'_, AppState>, kind: crate::drivers::DbKind, texts: Vec<String>) -> Vec<bool> {
    let linked = state.linked.vars();
    texts.iter().map(|t| has_secret(kind, t) || crate::store::uservar::sets_any(t, &linked)).collect()
}

/// Empties the web view's local storage so that its files are written anew
/// ([`crate::platform::clear_web_storage`]); `src/lib/webStorage.ts` puts back what was in it.
/// Whether it did.
#[tauri::command]
pub async fn web_storage_clear(window: tauri::WebviewWindow) -> bool {
    let (tx, rx) = tokio::sync::oneshot::channel();
    crate::platform::clear_web_storage(&window, tx);
    matches!(tokio::time::timeout(std::time::Duration::from_secs(10), rx).await, Ok(Ok(true)))
}

/// Which of `texts` may hold a password by the rules alone ([`crate::store::secret::has_secret`]).
pub fn texts_with_secrets_by_rules(kind: crate::drivers::DbKind, texts: Vec<String>) -> Vec<bool> {
    texts.iter().map(|t| has_secret(kind, t)).collect()
}

/// Whether `text` may hold a password ([`crate::store::secret::has_secret`]).
pub fn has_secret(kind: crate::drivers::DbKind, text: &str) -> bool {
    crate::store::secret::has_secret(kind, text)
}

// ---- Settings --------------------------------------------------------------------------

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SettingsInfo {
    pub settings: AppSettings,
    /// Where history, favorites and settings live (release and development builds differ).
    pub data_dir: String,
    pub history_count: u64,
}

#[tauri::command]
pub async fn settings_get(state: State<'_, AppState>) -> DbResult<SettingsInfo> {
    let h = state.history.clone();
    let count = crate::i18n::spawn_blocking(move || h.count()).await??;
    Ok(SettingsInfo {
        settings: state.settings.get(),
        data_dir: state
            .history
            .path()
            .parent()
            .map(|p| p.display().to_string())
            .unwrap_or_default(),
        history_count: count,
    })
}

#[tauri::command]
pub async fn settings_save(state: State<'_, AppState>, mut settings: AppSettings) -> DbResult<()> {
    // The AI agent master switch is changed only by `agent_set_enabled` (it starts and stops
    // the service); a settings page saved with an older copy must not flip it.
    let current = state.settings.get().agent;
    settings.agent.enabled = current.enabled;
    settings.agent.intro_seen = current.intro_seen;
    // The language is changed only by `set_language` (it also switches the menu).
    settings.language = state.settings.get().language;
    state.settings.set(settings)?;
    // A copy of the backup limits where 1.11.0 won't drop them.
    let _ = state.backups.policy.set_limits(state.settings.get().backup);
    let h = state.history.clone();
    crate::i18n::spawn_blocking(move || h.prune()).await?
}

/// UI language (1.10.0): saves the setting and switches the backend's texts and the native
/// menu at once. Returns the language now used. AppKit's own panels follow at the next launch.
#[tauri::command]
pub fn set_language(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
    pref: crate::i18n::LangPref,
) -> DbResult<crate::i18n::Lang> {
    let mut s = state.settings.get();
    s.language = pref;
    state.settings.set(s)?;
    let lang = crate::i18n::resolve(pref);
    crate::i18n::set(lang);
    crate::i18n::apply_to_appkit(pref);
    crate::menu::refresh(&app);
    Ok(lang)
}

/// Windows: why the saved passwords can't be read, for the settings; `None` when they can.
#[tauri::command]
pub async fn secrets_trouble(state: State<'_, AppState>) -> DbResult<Option<crate::store::secrets::Trouble>> {
    let s = state.secrets.clone();
    crate::i18n::spawn_blocking(move || Ok(s.trouble())).await?
}

/// Windows: what `folder_guard.rs` found at the start.
#[tauri::command]
pub fn folder_check_get(state: State<'_, AppState>) -> crate::folder_guard::View {
    state.folder.view()
}

/// The owner checked the connections' addresses and the scheduled tasks: what was on hold goes on.
#[tauri::command]
pub async fn folder_check_confirm(state: State<'_, AppState>, scheduler: State<'_, super::schedule::SchedulerState>) -> DbResult<()> {
    let f = state.folder.clone();
    crate::i18n::spawn_blocking(move || f.confirm()).await??;
    scheduler.poke();
    Ok(())
}

/// Windows: puts the password file that can't be opened aside (the user confirmed what that
/// means) and returns its new place.
#[tauri::command]
pub async fn secrets_start_over(state: State<'_, AppState>) -> DbResult<String> {
    let s = state.secrets.clone();
    crate::i18n::spawn_blocking(move || s.start_over()).await?
}

// ---- Favorites -------------------------------------------------------------------------

#[tauri::command]
pub fn favorites_list(state: State<'_, AppState>) -> Vec<Favorite> {
    state.favorites.list()
}

#[tauri::command]
pub fn favorite_save(state: State<'_, AppState>, favorite: Favorite) -> DbResult<Favorite> {
    state.favorites.save(favorite)
}

#[tauri::command]
pub fn favorite_delete(state: State<'_, AppState>, id: String) -> DbResult<()> {
    state.favorites.delete(&id)
}

#[tauri::command]
pub fn favorites_export(
    app: AppHandle,
    state: State<'_, AppState>,
    path: String,
) -> DbResult<usize> {
    state
        .favorites
        .export(&PathBuf::from(path), &app.package_info().name)
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportResult {
    pub added: usize,
    pub skipped: usize,
}

/// Connections are matched by id, then by name; favorites of unknown connections become
/// global.
#[tauri::command]
pub async fn favorites_import(state: State<'_, AppState>, path: String) -> DbResult<ImportResult> {
    let conns = state.store.list().await;
    let (added, skipped) = state.favorites.import(&PathBuf::from(path), |id, name| {
        id.and_then(|id| conns.iter().find(|c| c.id == id))
            .or_else(|| name.and_then(|n| conns.iter().find(|c| c.name == n)))
            .map(|c| c.id.clone())
    })?;
    Ok(ImportResult { added, skipped })
}

// ---- Trusted SSH hosts -----------------------------------------------------------------

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct KnownHostsFile {
    pub path: String,
    /// Only the app's own file can be changed from the app.
    pub editable: bool,
    pub exists: bool,
    pub keys: Vec<ListedKey>,
}

#[tauri::command]
pub async fn known_hosts_list(state: State<'_, AppState>) -> DbResult<Vec<KnownHostsFile>> {
    let env = state.tunnels.env.clone();
    crate::i18n::spawn_blocking(move || {
        let kh = &env.known_hosts;
        let mut out = vec![KnownHostsFile {
            path: kh.app_file.display().to_string(),
            editable: true,
            exists: kh.app_file.exists(),
            keys: known_hosts::list(&kh.app_file),
        }];
        for f in &kh.read_only {
            if f.exists() {
                out.push(KnownHostsFile {
                    path: f.display().to_string(),
                    editable: false,
                    exists: true,
                    keys: known_hosts::list(f),
                });
            }
        }
        Ok(out)
    })
    .await?
}

/// Removes one entry of the app's own known_hosts (never another file). The next connection
/// to that host asks for its fingerprint again.
#[tauri::command]
pub async fn known_hosts_remove(
    state: State<'_, AppState>,
    line: usize,
    fingerprint: String,
) -> DbResult<()> {
    let env = state.tunnels.env.clone();
    crate::i18n::spawn_blocking(move || {
        let path = &env.known_hosts.app_file;
        match known_hosts::remove(path, line, &fingerprint) {
            Ok(true) => Ok(()),
            Ok(false) => Err(DbError::config(trs!(
                COMMANDS_ENTRY_CHANGED_NO_LONGER_EXISTS
            ))),
            Err(e) => Err(DbError::internal(tr!(
                COMMANDS_COULDNT_WRITE_PATH_E,
                path = path.display(),
                e
            ))),
        }
    })
    .await?
}

// ---- Quitting --------------------------------------------------------------------------

/// Whether quitting needs the UI to ask first: some session has an open transaction (or the
/// session table is busy and that cannot be ruled out right now), a table tab has edits that
/// are not saved, or an import / export is running (the UI stops it: rollback, partial file
/// removed), or a scheduled task is running.
pub fn must_confirm_quit<R: tauri::Runtime>(app: &AppHandle<R>) -> bool {
    if QUIT_APPROVED.load(Ordering::SeqCst) {
        return false;
    }
    let busy = app
        .try_state::<AppState>()
        .is_some_and(|s| s.open_transactions() != Some(0) || s.unsaved_edits() > 0);
    busy || app
        .try_state::<crate::transfer::job::Jobs>()
        .is_some_and(|j| j.running() > 0)
        || app
            .try_state::<crate::commands::schedule::SchedulerState>()
            .is_some_and(|s| s.running_count() > 0)
}

/// Set once the UI has resolved everything and quits: nothing is asked again.
static QUIT_APPROVED: AtomicBool = AtomicBool::new(false);

/// The UI reports how many table edits are not saved yet (all tabs together).
#[tauri::command]
pub fn set_unsaved_edits(state: State<'_, AppState>, count: u32) {
    state.set_unsaved_edits(count);
}

/// ⌘Q / closing the window: quit now, or ask the UI (`quit-requested`) when a transaction is
/// open. The UI commits or rolls back, then calls [`quit_app`].
///
/// 1.17.0: quitting now first asks the web view for its tabs as they are (`flush-open-tabs`),
/// waiting at most 400 ms, so the last half second of typing comes back at the next start.
pub fn request_quit<R: tauri::Runtime>(app: &AppHandle<R>) {
    if must_confirm_quit(app) {
        let _ = app.emit("quit-requested", ());
        return;
    }
    let tabs = app.try_state::<Arc<OpenTabs>>().map(|s| s.inner().clone()).filter(|t| t.prefs().restore_tabs);
    let Some(tabs) = tabs else {
        app.exit(0);
        return;
    };
    let seen = tabs.finals();
    let _ = app.emit("flush-open-tabs", ());
    let app = app.clone();
    // Not on the thread that delivers the web view's answer.
    #[allow(clippy::disallowed_methods)]
    std::thread::spawn(move || {
        tabs.wait_final(seen, std::time::Duration::from_millis(400));
        app.exit(0);
    });
}

// ---- Passwords kept by older versions (1.17.0) --------------------------------------------

/// What [`stored_passwords_scrub`] changed, per store.
#[derive(Debug, Default, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Scrubbed {
    pub history: usize,
    pub backups: usize,
    pub agent: usize,
    pub ai: usize,
    pub qa: usize,
    pub schedules: usize,
}

static SCRUBBED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Reads what older versions kept by today's rules (`store::secret`): the query history, the
/// statements of backup records, the agent's activity log, the AI request log, the Q&A
/// history and the errors of scheduled runs. A text that may hold a password, or that an
/// earlier version hid something in (`***` by a password word), becomes
/// [`crate::store::secret::NOT_KEPT`]. Once a start, after the window shows, in the background;
/// each store's format stays as it was (1.16.0 reads them).
#[tauri::command]
pub async fn stored_passwords_scrub(
    state: State<'_, AppState>,
    agent: State<'_, Arc<crate::agent::Agent>>,
    ai: State<'_, Arc<crate::ai::Ai>>,
    qa: State<'_, Arc<crate::commands::qa::Qa>>,
    scheduler: State<'_, crate::commands::schedule::SchedulerState>,
) -> DbResult<Scrubbed> {
    if SCRUBBED.swap(true, std::sync::atomic::Ordering::SeqCst) {
        return Ok(Scrubbed::default());
    }
    let kinds: std::collections::HashMap<String, crate::drivers::DbKind> = state.store.list().await.into_iter().map(|c| (c.id, c.kind)).collect();
    let (history, backups, log, ai, qa, scheduler) =
        (state.history.clone(), state.backups.clone(), agent.log.clone(), ai.inner().clone(), qa.inner().clone(), scheduler.inner().clone());
    crate::i18n::spawn_blocking(move || {
        let kind_of = |id: &str| kinds.get(id).copied();
        // User variables used where a password goes, read before the history and the log are:
        // backup statements setting them go too (`store::uservar`).
        let mut uses = history.password_uses().unwrap_or_default();
        for (c, v) in log.password_uses().unwrap_or_default() {
            uses.entry(c).or_default().extend(v);
        }
        // Counted first, in memory, and noted (numbers only) before anything is written: what a
        // start changed can be looked up later.
        let planned = Scrubbed {
            history: history.count_old().unwrap_or(0),
            backups: backups.store.count_statements(&uses),
            agent: log.count_old().unwrap_or(0),
            ai: ai.log.count_old().unwrap_or(0),
            qa: crate::commands::qa::count_old_history(&qa, &kind_of),
            schedules: scheduler.count_old_errors(),
        };
        if let Some(dir) = history.path().parent() {
            note_scrub(dir, &planned);
        }
        let mut out = Scrubbed::default();
        match history.scrub_old() {
            Ok(c) => out.history = c,
            Err(e) => eprintln!("db-client: query history not read again: {}", e.message),
        }
        out.backups = backups.store.scrub_statements(&uses);
        out.agent = log.scrub_old().unwrap_or_else(|e| {
            eprintln!("db-client: agent activity not read again: {}", e.message);
            0
        });
        out.ai = ai.log.scrub_old().unwrap_or(0);
        out.qa = crate::commands::qa::scrub_old_history(&qa, &kind_of);
        out.schedules = scheduler.scrub_old_errors();
        out
    })
    .await
    .map_err(|e| DbError::internal(e.to_string()))
}

/// The file [`note_scrub`] writes, in the data folder.
pub const SCRUB_LOG: &str = "stored-passwords-scrub.log";

/// Notes what a start's [`stored_passwords_scrub`] is about to change: one line of JSON, the
/// time, the version and how many entries per store; never a text. Only when something
/// changes; the last 50 lines kept. Not written into a data folder that is a link (kept in
/// memory then, see `store::open_own_db`).
pub fn note_scrub(dir: &std::path::Path, planned: &Scrubbed) {
    let total = planned.history + planned.backups + planned.agent + planned.ai + planned.qa + planned.schedules;
    if total == 0 || crate::uninstall::is_link(dir) {
        return;
    }
    let path = dir.join(SCRUB_LOG);
    if crate::uninstall::is_link(&path) {
        return;
    }
    let at = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0);
    let line = serde_json::json!({ "at": at, "version": crate::VERSION, "planned": planned }).to_string();
    let old = std::fs::read_to_string(&path).unwrap_or_default();
    let mut lines: Vec<&str> = old.lines().filter(|l| !l.trim().is_empty()).collect();
    let skip = lines.len().saturating_sub(49);
    lines.drain(..skip);
    lines.push(&line);
    let _ = crate::notes::store::write_atomic(&path, format!("{}\n", lines.join("\n")).as_bytes());
}

// ---- Reopened tabs (1.17.0) ------------------------------------------------------------

/// What the last run left open (once a start; after the window shows).
#[tauri::command]
pub async fn open_tabs_load(tabs: State<'_, Arc<OpenTabs>>) -> DbResult<Loaded> {
    let t = tabs.inner().clone();
    crate::i18n::spawn_blocking(move || t.load()).await.map_err(|e| DbError::internal(e.to_string()))
}

/// The tabs as they are now; `final`: the last hand-over before quitting. Off the main thread
/// (the password check of a large draft takes milliseconds); the web view sends one
/// at a time (`src/lib/openTabs.ts`), so they come in order.
#[tauri::command]
pub async fn open_tabs_put(tabs: State<'_, Arc<OpenTabs>>, put: Put, r#final: Option<bool>) -> DbResult<()> {
    let t = tabs.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        t.put(put);
        if r#final == Some(true) {
            t.write_now(false);
            t.final_came();
        }
    })
    .await
    .map_err(|e| DbError::internal(e.to_string()))
}

#[tauri::command]
pub fn app_prefs_get(tabs: State<'_, Arc<OpenTabs>>) -> Prefs {
    tabs.prefs()
}

#[tauri::command]
pub fn app_prefs_set(tabs: State<'_, Arc<OpenTabs>>, prefs: Prefs) -> DbResult<()> {
    tabs.set_prefs(prefs)
}

#[tauri::command]
pub fn quit_app(app: AppHandle) {
    QUIT_APPROVED.store(true, Ordering::SeqCst);
    app.exit(0);
}

#[cfg(test)]
mod secret_tests {
    use super::*;
    use crate::drivers::DbKind;

    #[test]
    fn finds_passwords_as_history_does() {
        let got = texts_with_secrets_by_rules(
            DbKind::Redis,
            ["AUTH s3cret", "AUTH default s3cret", "GET k", "CONFIG SET requirepass x9y8", "SET u redis://:pw1@h:6379", "HELLO 3 AUTH default \"open", "GET 客户😀"]
                .map(String::from)
                .to_vec(),
        );
        assert_eq!(got, [true, true, false, true, true, true, false]);
        let sql = texts_with_secrets_by_rules(
            DbKind::Mysql,
            ["SELECT 'x'", "ALTER USER bob IDENTIFIED BY 'p'", "-- CREATE USER a IDENTIFIED BY 'p'\nSELECT 1", "SELECT 'postgres://u:pw@h/db'", "SELECT '客户ID'"]
                .map(String::from)
                .to_vec(),
        );
        assert_eq!(sql, [false, true, true, true, false]);
        // A placeholder where a password goes, as the web view asks (sqlParams `probeStatements`).
        let probes = texts_with_secrets_by_rules(DbKind::Postgres, ["ALTER ROLE r PASSWORD '?'", "SELECT * FROM t WHERE id = '?'"].map(String::from).to_vec());
        assert_eq!(probes, [true, false]);
        assert_eq!(texts_with_secrets_by_rules(DbKind::Mysql, vec!["CREATE USER u IDENTIFIED BY '?'".into()]), [true]);
    }

    /// What a start's cleanup is about to change is noted first: numbers per store, never a
    /// text; nothing when nothing changes; the last 50 lines kept. 完
    #[test]
    fn the_cleanup_notes_its_numbers_only() {
        let dir = std::env::temp_dir().join(format!("v117-scrublog-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        note_scrub(&dir, &Scrubbed::default());
        assert!(!dir.join(SCRUB_LOG).exists(), "nothing to change, nothing noted");
        let planned = Scrubbed { history: 3, backups: 0, agent: 1, ai: 0, qa: 2, schedules: 0 };
        for _ in 0..60 {
            note_scrub(&dir, &planned);
        }
        let text = std::fs::read_to_string(dir.join(SCRUB_LOG)).unwrap();
        assert_eq!(text.lines().count(), 50);
        let last: serde_json::Value = serde_json::from_str(text.lines().last().unwrap()).unwrap();
        assert_eq!(last["planned"], serde_json::json!({ "history": 3, "backups": 0, "agent": 1, "ai": 0, "qa": 2, "schedules": 0 }));
        assert_eq!(last["version"], crate::VERSION);
        let mut keys: Vec<&str> = last.as_object().unwrap().keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(keys, ["at", "planned", "version"]);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
