//! What the window asks of [`Updates`] (1.18.0). Every change of it is told with
//! `update://changed`; the window then reads the whole [`View`] anew.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use tauri::{AppHandle, Emitter, Manager, State};

use super::config;
use super::prefs::Store;
use super::state::{Env, Updates, View};
use super::verify::Target;
use crate::error::DbResult;
use crate::platform;

/// Sets updates up and starts looking for them, once the window shows. Reads one small file;
/// everything else happens later.
pub fn start(app: &AppHandle, data_dir: &Path) {
    let handle = app.clone();
    // Says what this build is, in the program itself (the packaging scripts read it there).
    config::stamp();
    let env = Env {
        enabled: config::has_updates(),
        version: app.package_info().version.to_string(),
        target: if platform::WINDOWS { Target::WindowsX64 } else { Target::MacArm64 },
        system: platform::system_version(),
        system_name: if platform::WINDOWS { "Windows " } else { "macOS " },
        source: Box::new(config::source),
        proxy: Box::new(platform::proxy_settings),
        now: Box::new(crate::store::history::now_ms),
        changed: Box::new(move || {
            let _ = handle.emit("update://changed", ());
        }),
        installer: super::installer(app, data_dir),
    };
    let updates = Arc::new(Updates::new(env, Store::load(data_dir)));
    app.manage(updates.clone());
    let window = app.get_webview_window("main");
    let clean = updates.clone();
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(Duration::from_secs(8)).await;
        let _ = crate::i18n::spawn_blocking(move || clean.clean()).await;
    });
    tauri::async_runtime::spawn(updates.run(move || window.as_ref().is_some_and(|w| w.is_visible().unwrap_or(false))));
}

type U<'a> = State<'a, Arc<Updates>>;

#[tauri::command]
pub fn update_state(updates: U<'_>) -> View {
    updates.view()
}

#[tauri::command]
pub async fn update_check(updates: U<'_>) -> DbResult<View> {
    updates.check(true).await;
    Ok(updates.view())
}

#[tauri::command]
pub fn update_set_auto(updates: U<'_>, on: bool) -> DbResult<()> {
    updates.set_auto(on)
}

#[tauri::command]
pub fn update_later(updates: U<'_>) {
    updates.later();
}

#[tauri::command]
pub fn update_skip(updates: U<'_>) -> DbResult<()> {
    updates.skip()
}

#[tauri::command]
pub fn update_closed(updates: U<'_>) {
    updates.closed();
}

#[tauri::command]
pub fn update_shown(updates: U<'_>) {
    updates.shown();
}

#[tauri::command]
pub fn update_seen(updates: U<'_>) {
    updates.seen();
}

#[tauri::command]
pub async fn update_download(updates: U<'_>) -> DbResult<View> {
    updates.download().await;
    Ok(updates.view())
}

#[tauri::command]
pub fn update_cancel(updates: U<'_>) {
    updates.cancel();
}

/// Before the questions the app asks when it quits: is there something to install at all?
#[tauri::command]
pub async fn update_prepare(updates: U<'_>) -> DbResult<bool> {
    Ok(updates.inner().prepare().await)
}

/// The user stayed at one of them.
#[tauri::command]
pub async fn update_put_back(updates: U<'_>) -> DbResult<()> {
    updates.inner().put_back().await;
    Ok(())
}

/// After them: everything is saved, committed or stopped. The app ends when this worked.
#[tauri::command]
pub async fn update_install(app: AppHandle, updates: U<'_>) -> DbResult<bool> {
    let done = updates.inner().install().await;
    if done {
        crate::commands::library::quit_app(app);
    }
    Ok(done)
}
