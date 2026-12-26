//! 报告问题 (1.17.0): the report's text (`report/mod.rs`) and saving it where the owner chose.
//! Nothing here connects to a database or the network.

use std::path::PathBuf;
use std::sync::Arc;

use tauri::{AppHandle, State};

use crate::ai::Ai;
use crate::error::DbResult;
use crate::novice::Novice;
use crate::report::{self, Conn, Facts, Input, PasswordStore, Places};
use crate::schedule::time::LocalTz;
use crate::state::AppState;
use crate::store::open_tabs::OpenTabs;

use super::schedule::SchedulerState;

/// The data folder of this run (`DBCLIENT_DEV_DATA_ROOT` included), for the report and the
/// crash file.
pub struct ReportDirs {
    pub data_dir: PathBuf,
}

pub fn places() -> Places {
    let windows = crate::platform::WINDOWS;
    Places {
        home: crate::platform::home().to_string_lossy().into_owned(),
        local_app_data: if windows { std::env::var("LOCALAPPDATA").ok() } else { None },
        user: crate::platform::user_name(),
        windows,
    }
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub async fn report_text(
    app: AppHandle,
    state: State<'_, AppState>,
    novice: State<'_, Novice>,
    sched: State<'_, SchedulerState>,
    ai: State<'_, Arc<Ai>>,
    tabs: State<'_, Arc<OpenTabs>>,
    dirs: State<'_, ReportDirs>,
    mut input: Input,
) -> DbResult<String> {
    // 1.17.0: a command that sent a text setting a user variable used where a password goes (in
    // a tab, or by a statement run this run) is taken as having sent a password: its error's own
    // text isn't attached.
    let vars = state.linked.vars();
    for e in &mut input.errors {
        if e.sent.iter().any(|t| crate::store::uservar::sets_any(t, &vars)) {
            e.unchecked = true;
        }
    }
    let places = places();
    let connections = state
        .store
        .list()
        .await
        .into_iter()
        .map(|c| {
            let database = if c.kind == crate::drivers::DbKind::Sqlite {
                // The file's name only: its folder can say whose computer it is.
                c.file_path.as_deref().and_then(|p| p.replace('\\', "/").rsplit('/').next().map(str::to_owned))
            } else {
                c.database.clone()
            };
            Conn { id: c.id, kind: c.kind, database }
        })
        .collect();
    let passwords = if cfg!(debug_assertions) {
        PasswordStore::DevFile
    } else if crate::platform::WINDOWS {
        let s = state.secrets.clone();
        let trouble = crate::i18n::spawn_blocking(move || s.trouble()).await?;
        PasswordStore::WindowsFile { trouble: trouble.map(|t| t.code) }
    } else {
        // The keychain isn't asked anything for the report.
        PasswordStore::Keychain
    };
    let tasks = sched.tasks();
    let enabled = tasks.iter().filter(|(t, _)| t.enabled).count();
    let data_dir = dirs.data_dir.clone();
    let crash = crate::i18n::spawn_blocking(move || report::crash::read(&data_dir)).await?;
    let tz = LocalTz::current();
    let facts = Facts {
        now_ms: std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0),
        tz: &tz,
        app_name: app.package_info().name.clone(),
        version: app.package_info().version.to_string(),
        build: super::build_line(),
        os: crate::platform::os_version(),
        arch: crate::platform::arch(),
        lang: crate::i18n::current(),
        lang_pref: state.settings.get().language,
        simple: novice.get().mode.simple(),
        data_dir: report::shorten(&dirs.data_dir.to_string_lossy(), &places),
        folder: crate::platform::WINDOWS.then(|| state.folder.view()),
        passwords,
        connections,
        settings: state.settings.get(),
        reopen_tabs: tabs.prefs().restore_tabs,
        ai_source: ai.prefs.get().source,
        tasks: (tasks.len(), enabled),
        crash,
        app_errors: crate::store::recent_errors::list(),
        places,
    };
    Ok(report::text(&facts, &input))
}

/// Writes the text the owner saw to the file they chose in the save panel (readable by them
/// only).
#[tauri::command]
pub async fn report_save(path: String, text: String) -> DbResult<()> {
    crate::i18n::spawn_blocking(move || crate::store::connfile::write_file(std::path::Path::new(&path), text.as_bytes())).await?
}
