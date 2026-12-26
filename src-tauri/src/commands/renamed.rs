//! Tauri commands of the new name (1.15.1, `crate::renamed`).

use tauri::{AppHandle, Emitter, Manager};

use crate::error::DbResult;
use crate::renamed::{self, RenamedView};
use crate::state::AppState;

/// The old app was opened or quit while this one runs.
pub const EVENT_RUNNING: &str = "renamed-running";

#[tauri::command]
pub async fn renamed_get(app: AppHandle) -> DbResult<RenamedView> {
    let dir = app.state::<AppState>().settings.dir();
    let id = app.config().identifier.clone();
    crate::i18n::spawn_blocking(move || Ok(renamed::view(&dir, &id))).await?
}

#[tauri::command]
pub async fn renamed_dismiss(app: AppHandle) -> DbResult<()> {
    let dir = app.state::<AppState>().settings.dir();
    crate::i18n::spawn_blocking(move || renamed::dismiss(&dir)).await?
}

/// Tells the window when the old app is opened or quit next to this one.
pub fn watch(app: &AppHandle) {
    let handle = app.clone();
    let id = app.config().identifier.clone();
    let last = std::sync::atomic::AtomicBool::new(false);
    crate::platform::on_apps_change(move || {
        let now = renamed::old_is_running(&id);
        if last.swap(now, std::sync::atomic::Ordering::SeqCst) != now {
            let _ = handle.emit(EVENT_RUNNING, now);
        }
    });
}
