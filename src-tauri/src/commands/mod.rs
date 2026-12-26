//! Tauri commands: the IPC surface used by the frontend (`src/lib/api.ts`).
//!
//! Commands are thin: look up the right connection in [`AppState`](crate::state::AppState),
//! call the driver trait, time it, and return `Result<T, DbError>`.

pub mod agent;
pub mod backup;
pub mod ai;
pub mod clipboard;
pub mod compared;
pub mod connections;
pub mod connfile;
pub mod data_diff;
pub mod datagen;
pub mod design;
pub mod document;
pub mod edit;
pub mod er;
pub mod explain;
pub mod find;
pub mod health;
pub mod keyvalue;
pub mod library;
pub mod metadata;
pub mod notes;
pub mod novice;
pub mod project;
pub mod qa;
pub mod query;
pub mod renamed;
pub mod report;
pub mod result_edit;
pub mod schedule;
pub mod schema_diff;
pub mod schema_snapshot;
pub mod server_status;
pub mod ssh;
pub mod transfer;
pub mod users;

use serde::Serialize;

use crate::drivers::{Category, DbKind};

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AppInfo {
    pub name: String,
    pub version: String,
    /// "abc1234 · 2026-12-10": the last commit that changed the app (`build.rs`).
    pub build: String,
    pub identifier: String,
    pub drivers: Vec<DriverInfo>,
    /// Started by `db-client --mcp` in the background (1.7.0): the window stays hidden until
    /// the owner opens it from the Dock.
    pub start_hidden: bool,
    /// 新手界面 (1.15.0): the mode and its switches, with the window's first data (no
    /// round trip of its own at start).
    pub novice: Option<crate::novice::NoviceView>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DriverInfo {
    pub kind: DbKind,
    pub name: &'static str,
    pub category: Category,
    pub implemented: bool,
    pub default_port: Option<u16>,
    /// Hidden in the tree unless the profile's "show system databases" is on.
    pub system_databases: &'static [&'static str],
}

#[tauri::command]
pub fn app_info(app: tauri::AppHandle) -> AppInfo {
    use crate::drivers::{mongodb, mysql, postgres, redis};
    let kinds = [
        (DbKind::Mysql, Some(mysql::DEFAULT_PORT)),
        (DbKind::Postgres, Some(postgres::DEFAULT_PORT)),
        (DbKind::Sqlite, None),
        (DbKind::Mongodb, Some(mongodb::DEFAULT_PORT)),
        (DbKind::Redis, Some(redis::DEFAULT_PORT)),
    ];
    AppInfo {
        name: app.package_info().name.clone(),
        version: app.package_info().version.to_string(),
        build: build_label(),
        identifier: app.config().identifier.clone(),
        drivers: kinds
            .into_iter()
            .map(|(kind, port)| DriverInfo {
                kind,
                name: kind.display_name(),
                category: kind.category(),
                implemented: true,
                default_port: port,
                system_databases: kind.system_databases(),
            })
            .collect(),
        start_hidden: std::env::args().any(|a| a == crate::agent::shim::BACKGROUND_FLAG),
        novice: {
            use tauri::Manager;
            app.try_state::<crate::novice::Novice>().map(|n| n.view())
        },
    }
}

/// Windows: the menu under the ☰ button (macOS has its menu bar and no such button).
#[tauri::command]
pub async fn app_menu(window: tauri::WebviewWindow, x: f64, y: f64) -> crate::error::DbResult<()> {
    crate::menu::popup(&window, x, y).map_err(|e| crate::error::DbError::internal(e.to_string()))
}

/// Windows: a key of the menu pressed in the web view (Ctrl+Q, Ctrl+Shift+W, F11) runs that
/// menu item, the same as choosing it under ☰ (1.17.0). Only those of [`crate::menu::FROM_KEYS`].
#[tauri::command]
pub fn menu_key(app: tauri::AppHandle, id: String) -> crate::error::DbResult<()> {
    if !crate::menu::FROM_KEYS.contains(&id.as_str()) {
        return Err(crate::error::DbError::internal(format!("not a menu key: {id}")));
    }
    crate::menu::run(&app, &id);
    Ok(())
}

/// Short hash of the last commit that changed the app (`build.rs`).
pub const BUILD_HASH: &str = env!("DB_CLIENT_GIT_HASH");
/// Its date, `YYYY-MM-DD` (empty when built outside git).
pub const BUILD_DATE: &str = env!("DB_CLIENT_GIT_DATE");

/// "abc1234 · 2026-12-10", the same in every language: for the problem report and the crash
/// record, whose text is English and which mark a development build in English themselves.
pub fn build_line() -> String {
    let mut out = BUILD_HASH.to_owned();
    if !BUILD_DATE.is_empty() {
        out.push_str(" · ");
        out.push_str(BUILD_DATE);
    }
    out
}

/// "abc1234 · 2026-12-10" (and "· 开发版" for development builds, "· 自己编译" for other builds not
/// made by the packaging scripts, "· 更新测试版" for the ones that test updating), for 关于 DBCubby.
pub fn build_label() -> String {
    label(build_line(), cfg!(debug_assertions), crate::update::config::SELF_BUILT, crate::update::config::TEST)
}

fn label(mut out: String, debug: bool, self_built: bool, update_test: bool) -> String {
    if debug {
        out.push_str(trs!(COMMANDS_DEVELOPMENT_BUILD));
    } else if self_built {
        // 2.0.0: built from the source by somebody; it doesn't update itself.
        out.push_str(trs!(COMMANDS_SELF_BUILT));
    }
    // 1.18.0: a build that takes updates from a test server on this computer.
    if update_test {
        out.push_str(trs!(COMMANDS_UPDATE_TEST_BUILD));
    }
    out
}

/// Runs a read on the metadata connection of `id` (and `database` where that matters),
/// with `$conn` bound to the `AnyConnection`. A connection-level failure drops the
/// connection; when it was an already-open one (server restarted, idle timeout) the read is
/// retried once on a fresh connection. (A macro: the body is re-evaluated on retry.)
macro_rules! meta_read {
    ($state:expr, $id:expr, $db:expr, |$conn:ident| $body:expr) => {{
        let mut retried = false;
        loop {
            let reused = $state.has_meta(&$id, $db).await;
            let result = async {
                let $conn = $state.meta(&$id, $db).await?;
                $body.await
            }
            .await;
            if let Err(e) = &result {
                $state.note_error(&$id, e).await;
                if e.kind == $crate::error::ErrorKind::Connection && reused && !retried {
                    retried = true;
                    continue;
                }
            }
            break result;
        }
    }};
}
pub(crate) use meta_read;

#[cfg(test)]
mod tests {
    use crate::i18n::{with_lang, Lang};

    /// 报告问题 (1.17.0 walk): the report is English and says "(development build)" itself; the
    /// build line in it was the About label, so a development build read "Development Build
    /// (development build)", or "开发版" in the middle of the English text.
    #[test]
    fn the_reports_build_line_has_no_translated_words() {
        for lang in [Lang::Zh, Lang::En] {
            let line = with_lang(lang, super::build_line);
            assert!(!line.contains("开发版") && !line.contains("Development"), "{line}");
            assert!(with_lang(lang, super::build_label).starts_with(&line));
        }
    }

    /// 关于 says which kind of program it is: nothing for the official one, 自己编译 for one built
    /// from the source without the packaging scripts (which doesn't update itself), 开发版 for a
    /// development build.
    #[test]
    fn about_says_what_kind_of_program_it_is() {
        let label = |lang, debug, self_built, test| with_lang(lang, || super::label("abc1234 · 2026-12-24".into(), debug, self_built, test));
        assert_eq!(label(Lang::Zh, false, false, false), "abc1234 · 2026-12-24");
        assert_eq!(label(Lang::Zh, false, true, false), "abc1234 · 2026-12-24 · 自己编译");
        assert_eq!(label(Lang::En, false, true, false), "abc1234 · 2026-12-24 · Self-built");
        assert_eq!(label(Lang::Zh, true, true, false), "abc1234 · 2026-12-24 · 开发版");
        assert_eq!(label(Lang::En, false, false, true), "abc1234 · 2026-12-24 · Update Test Build");
    }
}
