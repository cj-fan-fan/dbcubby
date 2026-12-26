//! DBCubby — Tauri backend.
//!
//! Layout (see docs/architecture.md):
//! - `drivers/`  — database drivers behind the `Driver` / `*Connection` traits
//! - `connect.rs` — opening a profile through its SSH tunnel; staged "test connection"
//! - `ssh/`      — SSH tunnels (russh): jump hosts, host keys, ~/.ssh/config, agent
//! - `tls.rs`    — rustls client configs for every driver, readable certificate errors
//! - `store/`    — connection profiles (JSON), passwords (keychain; a file in debug builds) and
//!   `.dbconn` export files (Argon2id + AES-256-GCM)
//! - `state.rs`  — live metadata connections, per-tab sessions and tunnels
//! - `commands/` — the IPC surface called by the frontend
//! - `transfer/` — import, export, dumps and `.sql` files, streamed (see its mod.rs)
//! - `er/`       — ER diagrams: whole-schema catalog reads, relations, guessed relations
//! - `menu.rs`   — native macOS menu; shortcuts are forwarded to the UI as `menu` events
//! - `schedule/` — scheduled tasks (backups, scripts, exports) while the app is open

// First: its `tr!` / `trs!` macros are used by every module after it.
#[macro_use]
pub mod i18n;

/// The program's version (2.0.0, `build.rs`): tauri.conf.json's, or the one the packaging gave.
/// The same as `package_info().version`, also where there is no app (`db-client --mcp`).
pub const VERSION: &str = env!("DBCUBBY_VERSION");

pub mod agent;
pub mod ai;
pub mod backup;
pub mod commands;
pub mod connect;
pub mod data_diff;
pub mod datagen;
pub mod design;
pub mod drivers;
pub mod edit;
pub mod er;
pub mod error;
pub mod explain;
pub mod find;
pub mod folder_guard;
pub mod health;
pub mod licenses;
pub mod notes;
pub mod novice;
pub mod project;
pub mod qa;
pub mod renamed;
pub mod report;
mod menu;
pub mod net;
pub mod place;
pub mod plain_strings;
pub mod platform;
pub mod result_edit;
pub mod schedule;
pub mod schema_diff;
pub mod server_status;
pub mod sql_comment;
pub mod ssh;
pub mod state;
pub mod store;
pub mod tls;
pub mod trace;
pub mod transaction;
pub mod transfer;
pub mod uninstall;
pub mod update;
pub mod users;
pub mod value;

use std::sync::Arc;
use std::time::Duration;

use tauri::{Emitter, Manager};

use crate::ssh::known_hosts::{self, KnownHosts};
use crate::ssh::SshEnv;
use crate::state::AppState;
use crate::store::config::ConfigStore;
use crate::store::er_layouts::ErLayouts;
use crate::store::favorites::Favorites;
use crate::store::history::History;
use crate::store::secrets::Secrets;
use crate::store::settings::Settings;

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    trace::mark("main");
    install_crypto_provider();
    let context = tauri::generate_context!();
    // The language first: the menu (built with the app) and the page's first render use it.
    let identifier = context.config().identifier.clone();
    if platform::WINDOWS {
        // Nothing of the data folder is read before `folder_guard` has looked at it.
        i18n::set(i18n::resolve(i18n::LangPref::System));
    } else {
        i18n::init(&startup_data_dir(&identifier));
    }
    if !platform::can_start(&context.package_info().name) {
        return;
    }
    // Its installer is at work (Windows): this is the old version, started again under it.
    #[cfg(windows)]
    if let Some(to) = update::pending::under_way(&startup_data_dir(&identifier), &context.package_info().version.to_string()) {
        platform::notice(&context.package_info().name, &tr!(UPDATE_WIN_UNDER_WAY, to));
        return;
    }
    // The app under its old name (or a second copy) is open: both would write the same files.
    if !cfg!(debug_assertions) && !renamed::ask_until_alone(&identifier, &startup_data_dir(&identifier), &context.package_info().name) {
        return;
    }
    let mut folder = folder_guard::FolderGuard::default();
    if platform::WINDOWS {
        trace::mark("checking the data folder");
        let dirs = [startup_data_dir(&identifier), startup_config_dir(&identifier)];
        let name = context.package_info().name.clone();
        match folder_guard::at_start(&folder_guard::SYSTEM, &dirs, |left| folder_guard::ask(&name, left)) {
            Some(g) => folder = g,
            None => return,
        }
        trace::mark("data folder checked");
        i18n::init(&startup_data_dir(&identifier));
    }
    // 新手界面 (1.15.0): first launch or not, decided before any store creates a file; the
    // menu below is built for the mode.
    let novice_start = novice::detect(&startup_config_dir(&identifier), &startup_data_dir(&identifier));
    let agent_lock = match hold_lock_early(&startup_data_dir(&identifier)) {
        Ok(l) => l,
        // Another start was faster.
        Err(()) => return,
    };
    // 报告问题 (1.17.0): where and when the last crash happened, never its message.
    report::crash::install(&startup_data_dir(&identifier), context.package_info().version.to_string(), commands::build_line());
    let novice_store = novice::Novice::new(&startup_data_dir(&identifier), novice_start);
    let app = tauri::Builder::default()
        .manage(novice_store)
        .plugin(i18n_plugin())
        .plugin(tauri_plugin_dialog::init())
        .plugin(trace::plugin());
    // Given to the builder, not set in `setup`: otherwise Tauri first builds its default menu and
    // then this one replaces it. Windows: no menu bar, the ☰ button opens it (`menu::popup`).
    let app = if platform::WINDOWS { app } else { app.menu(menu::build) };
    let app = app
        .on_page_load(|_, payload| {
            trace::mark(match payload.event() {
                tauri::webview::PageLoadEvent::Started => "page load started",
                tauri::webview::PageLoadEvent::Finished => "page load finished",
            })
        })
        .setup(move |app| {
            trace::mark("setup");
            let identifier = app.config().identifier.clone();
            // Development builds may put everything under DBCLIENT_DEV_DATA_ROOT (walkthroughs
            // of a first launch without touching the shared connections.json); release builds
            // have no such switch.
            let config_dir = match dev_data_root() {
                Some(root) => root.join(&identifier),
                // Windows: with the other files, not in the folder that roams to other PCs.
                None if platform::WINDOWS => startup_config_dir(&identifier),
                None => app.path().app_config_dir()?,
            };
            let store = ConfigStore::load(&config_dir)?;
            // History, favorites, settings (and the development build's passwords) live in a
            // data directory of their own per build type: release uses the app's directory,
            // development builds a sibling `<identifier>.dev` (never inside the repository).
            let data_dir = startup_data_dir(&identifier);
            let secrets = if cfg!(debug_assertions) || (update::config::TEST && !platform::WINDOWS) {
                // Development builds never touch the keychain (docs/development.md "签名与钥匙串"): a
                // plain file next to, not inside, the release app's data directory. Nor do the
                // ones made to test updates: macOS would ask about each new version's.
                let path = data_dir.join("passwords.json");
                eprintln!(
                    "db-client (test build): passwords, history and favorites in {}",
                    data_dir.display()
                );
                Secrets::dev_file(path)
            } else {
                Secrets::new(identifier, &data_dir)
            };
            let settings = Settings::load(&data_dir);
            let history = History::open(&data_dir, settings.clone())?;
            let favorites = Favorites::load(&data_dir);
            let er_layouts = ErLayouts::load(&data_dir);
            let virtual_relations =
                Arc::new(store::virtual_relations::VirtualRelations::load(&data_dir));
            let diff_prefs = store::diff_prefs::DiffPrefs::load(&data_dir);
            // `~/.ssh/known_hosts` is read only; keys the user confirms go to our own file.
            let ssh = Arc::new(SshEnv::new(KnownHosts::standard(
                known_hosts::app_file(&config_dir),
                Vec::new(),
            )));
            let mut state = AppState::new(store, secrets, ssh, history, favorites, settings);
            state.folder = Arc::new(folder);
            let handle = app.handle().clone();
            state.tunnels.set_notifier(Arc::new(move |event| {
                let _ = handle.emit("tunnel", event);
            }));
            let handle = app.handle().clone();
            drivers::redis::sentinel::set_notifier(move |event| {
                let _ = handle.emit("redis://failover", event);
            });
            app.manage(state);
            app.manage(transfer::job::Jobs::default());
            app.manage(er_layouts);
            app.manage(virtual_relations);
            app.manage(Arc::new(notes::Notes::new(&data_dir)));
            // 1.17.0: a tab setting a user variable used where a password goes isn't kept.
            let open_tabs = store::open_tabs::OpenTabs::new(&data_dir);
            open_tabs.link(app.state::<AppState>().linked.clone());
            app.manage(open_tabs);
            app.manage(Arc::new(novice::display::Displays::new(&data_dir)));
            let fk_pool = Arc::new(commands::novice::FkPool::default());
            fk_pool.watch_store(&app.state::<AppState>().store);
            app.manage(fk_pool);
            app.manage(commands::notes::FactsJobs::default());
            app.manage(commands::notes::NotesImports::default());
            app.manage(commands::notes::CommentPlans::default());
            app.manage(commands::notes::FactsPlans::default());
            app.manage(diff_prefs);
            app.manage(commands::schema_diff::SchemaDiffs::default());
            app.manage(commands::data_diff::DataDiffPrefs(
                store::diff_prefs::DiffPrefs::load_named(&data_dir, "data_diff.json"),
            ));
            app.manage(commands::data_diff::DataDiffs::new(
                app.path().temp_dir()?.join(if cfg!(debug_assertions) {
                    "db-client-datadiff.dev"
                } else {
                    "db-client-datadiff"
                }),
            ));
            app.manage(commands::connfile::PendingImports::default());
            app.manage(commands::server_status::Monitors::default());
            app.manage(commands::users::UserPages::default());
            // Project folders (1.11.0): remembered folders, and the passwords of open scans.
            app.manage(store::projects::Projects::load(&data_dir));
            app.manage(Arc::new(health::model::HealthStore::new(&data_dir)));
            app.manage(commands::health::HealthJobs::default());
            app.manage(commands::find::FindJobs::default());
            app.manage(commands::report::ReportDirs { data_dir: data_dir.clone() });
            let qa = Arc::new(commands::qa::Qa::new(&data_dir));
            qa.watch_store(&app.state::<AppState>().store);
            app.state::<AppState>().linked.add(qa.used());
            app.manage(qa);
            app.manage(commands::project::ProjectScans::default());
            app.manage(store::datagen_prefs::DatagenPrefs::load(&data_dir));
            // AI agents (1.7.0): the lock tells `db-client --mcp` the app runs; the service
            // listens only while the master switch is on.
            let agent_dir = agent::paths::agent_dir(&data_dir);
            app.manage(AgentLock(agent_lock.or_else(|| agent::shim::hold_app_lock(&agent_dir))));
            let agent = Arc::new(agent::Agent::open(&agent_dir)?);
            agent.watch_store(&app.state::<AppState>().store);
            app.state::<AppState>().linked.add(agent.log.used());
            app.manage(agent);
            let ai_state = Arc::new(ai::Ai::open(&data_dir)?);
            ai_state.link(app.state::<AppState>().linked.clone());
            app.manage(ai_state.clone());
            // Request content is kept 7 days: pruned at start (in `open`) and once a day.
            tauri::async_runtime::spawn(async move {
                let mut day = tokio::time::interval(std::time::Duration::from_secs(24 * 3600));
                day.tick().await;
                loop {
                    day.tick().await;
                    let _ = ai_state.log.prune(store::history::now_ms());
                }
            });
            app.manage(agent::account::Drafts::default());
            if app.state::<AppState>().settings.get().agent.enabled {
                let handle = app.handle().clone();
                tauri::async_runtime::spawn(async move {
                    commands::agent::sync_server(&handle);
                });
            }
            // Scheduled tasks: a timer set to the next run, only while the app is open.
            let scheduler =
                schedule::engine::Scheduler::new(schedule::model::Store::new(&data_dir));
            app.manage::<commands::schedule::SchedulerState>(scheduler.clone());
            scheduler.start(Arc::new(commands::schedule::AppHost(app.handle().clone())));
            // The old app opened next to this one (1.15.1).
            commands::renamed::watch(app.handle());

            // Safety net (1.12.0): scheduled snapshots, starting a minute after start.
            backup::snapshot::start(app.handle().clone());
            // Updates (1.18.0): looks ten seconds after the window shows, then once a day.
            update::commands::start(app.handle(), &data_dir);

            app.on_menu_event(menu::handle);
            // Waking up and clock changes re-plan the scheduled tasks; the system's own ways to
            // quit ask first too.
            platform::set_up(app.handle(), &agent_dir, move || scheduler.poke());

            if let Some(window) = app.get_webview_window("main") {
                // Closing the window quits the app: with a transaction open, the UI asks
                // first (commit / roll back / cancel).
                let handle = app.handle().clone();
                let win = window.clone();
                window.on_window_event(move |event| match event {
                    tauri::WindowEvent::CloseRequested { api, .. } => {
                        // With scheduled tasks on, the app stays in the Dock: the window
                        // is only hidden (tabs and sessions kept); the Dock icon shows it.
                        if handle
                            .try_state::<commands::schedule::SchedulerState>()
                            .is_some_and(|s| s.has_enabled())
                        {
                            api.prevent_close();
                            let _ = win.hide();
                        } else {
                            // As Quit: the UI asks first when something is open;
                            // otherwise the tabs as they are now are kept (the last half second
                            // of typing too), then the app quits. The window's ×, ⌘W, Ctrl+Shift+W
                            // and Alt+F4 all come here.
                            api.prevent_close();
                            commands::library::request_quit(&handle);
                        }
                    }
                    tauri::WindowEvent::ThemeChanged(theme) => set_background(&win, *theme),
                    _ => {}
                });
            }

            // Dev builds, opt-in: keep the web view painting while other windows cover it,
            // for walkthroughs driven in the background (WebKit stops drawing occluded
            // windows, so screenshots froze).
            #[cfg(debug_assertions)]
            if std::env::var_os("DBCLIENT_KEEP_PAINTING").is_some() {
                if let Some(window) = app.get_webview_window("main") {
                    platform::keep_painting(&window);
                }
            }

            if let Some(window) = app.get_webview_window("main") {
                // The product name lives in tauri.conf.json only.
                let _ = window.set_title(&app.package_info().name);
                set_background(&window, window.theme().unwrap_or(tauri::Theme::Light));
                // The UI shows the window after its first render (App.tsx), ~0.4 s after
                // launch. Fallback in case the page fails to load.
                let hidden = std::env::args().any(|a| a == agent::shim::BACKGROUND_FLAG);
                tauri::async_runtime::spawn(async move {
                    tokio::time::sleep(Duration::from_secs(3)).await;
                    // Started in the background for an agent: stays hidden until the Dock
                    // icon is clicked.
                    if !hidden && !window.is_visible().unwrap_or(true) {
                        trace::mark("fallback show (the UI did not show the window)");
                        let _ = window.show();
                    }
                });
            }
            trace::mark("setup done");
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            commands::app_info,
            commands::app_menu,
            commands::menu_key,
            commands::library::secrets_trouble,
            commands::library::secrets_start_over,
            commands::library::folder_check_get,
            commands::library::folder_check_confirm,
            commands::clipboard::clipboard_write_text,
            commands::clipboard::clipboard_write_secret,
            commands::clipboard::clipboard_read_text,
            trace::trace_on,
            trace::trace_mark,
            commands::connections::list_connections,
            place::connection_places,
            commands::connections::typed_passwords,
            commands::project::project_scan,
            commands::project::project_scan_cancel,
            commands::project::project_scan_forget,
            commands::project::project_create,
            commands::project::project_update,
            commands::project::project_path_kind,
            commands::project::project_list,
            commands::project::project_remove,
            commands::project::parse_connection_string,
            commands::project::connection_hints,
            commands::project::diagnose_connection_error,
            commands::project::open_provider_docs,
            commands::connections::save_connection,
            commands::connections::delete_connection,
            commands::connections::test_connection,
            commands::connections::connect,
            commands::connections::disconnect,
            commands::connfile::conn_export,
            commands::connfile::conn_import_open,
            commands::connfile::conn_import_apply,
            commands::connfile::conn_import_cancel,
            commands::connfile::connection_missing_files,
            commands::connfile::missing_files_of,
            commands::ssh::ssh_config_hosts,
            commands::ssh::ssh_agent_status,
            commands::ssh::trust_host_key,
            commands::ssh::tunnel_states,
            commands::metadata::list_databases,
            commands::metadata::list_schemas,
            commands::metadata::list_tables,
            commands::metadata::list_columns,
            commands::metadata::completion_schema,
            commands::metadata::table_row_estimates,
            commands::query::open_session,
            commands::query::close_session,
            commands::query::page_started,
            commands::query::cancel,
            commands::query::execute,
            commands::novice::novice_get,
            commands::novice::novice_set,
            commands::novice::novice_set_fk_labels,
            commands::novice::novice_set_plain_values,
            commands::novice::novice_sample,
            commands::novice::display_get,
            commands::novice::display_set_table,
            commands::novice::fk_labels,
            commands::novice::fk_label_candidates,
            commands::qa::qa_conn_get,
            commands::qa::qa_conn_set,
            commands::qa::qa_settings_get,
            commands::qa::qa_settings_set,
            commands::qa::qa_use_claude_code,
            commands::qa::qa_ask,
            commands::qa::qa_run,
            commands::qa::qa_cancel,
            commands::qa::qa_busy,
            commands::qa::qa_summarize,
            commands::qa::qa_overview,
            commands::qa::qa_overview_get,
            commands::qa::qa_overview_save,
            commands::qa::qa_overview_export_md,
            commands::qa::qa_overview_md_name,
            commands::qa::qa_write_preview,
            commands::qa::qa_write_scope,
            commands::qa::qa_history_list,
            commands::qa::qa_history_put,
            commands::qa::qa_history_delete,
            commands::health::health_load,
            commands::health::health_start,
            commands::find::find_start,
            commands::find::find_stop,
            commands::report::report_text,
            commands::report::report_save,
            licenses::open_source_licenses,
            update::site::open_site_page,
            update::commands::update_state,
            update::commands::update_check,
            update::commands::update_set_auto,
            update::commands::update_later,
            update::commands::update_skip,
            update::commands::update_closed,
            update::commands::update_shown,
            update::commands::update_seen,
            update::commands::update_download,
            update::commands::update_cancel,
            update::commands::update_prepare,
            update::commands::update_put_back,
            update::commands::update_install,
            commands::health::health_cancel,
            commands::health::health_ignore,
            commands::health::health_fix,
            commands::backup::backup_plan,
            commands::backup::backup_plan_tables,
            commands::backup::backup_plan_rows,
            commands::backup::backup_plan_docs,
            commands::backup::backup_list,
            commands::backup::backup_delete,
            commands::backup::backup_preview,
            commands::backup::backup_restore,
            commands::backup::backup_undo,
            commands::backup::backup_undo_preview,
            commands::backup::backup_key_state,
            commands::backup::backup_start_over,
            commands::backup::backup_set_aside_delete,
            commands::backup::backup_recover_set_aside,
            commands::backup::backup_snapshot_now,
            commands::backup::backup_cancel,
            commands::backup::backup_policy_get,
            commands::backup::backup_retry_leftovers,
            commands::backup::backup_dismiss_repaired,
            commands::backup::backup_policy_set,
            commands::backup::backup_usage,
            commands::backup::backup_drift_check,
            commands::backup::backup_drift_log,
            commands::backup::backup_export,
            commands::explain::explain,
            commands::explain::mongo_explain,
            commands::explain::explain_save,
            commands::query::tx_end,
            commands::query::tx_status,
            commands::query::fetch_more,
            commands::query::fetch_page,
            commands::query::count_rows,
            commands::edit::table_meta,
            commands::edit::table_preview,
            commands::edit::table_save,
            commands::edit::table_cell_hex,
            commands::result_edit::result_edit_info,
            commands::result_edit::result_preview,
            commands::result_edit::result_save,
            commands::result_edit::result_cell_hex,
            commands::result_edit::forget_table_metas,
            commands::design::design_load,
            commands::design::design_catalog,
            commands::design::design_ref_columns,
            commands::design::design_plan,
            commands::design::design_precheck,
            commands::design::design_apply,
            commands::design::design_ddl,
            commands::design::table_op_preview,
            commands::design::table_op_run,
            commands::server_status::status_open,
            commands::server_status::status_snapshot,
            commands::server_status::status_sizes,
            commands::server_status::status_kill,
            commands::server_status::status_sqlite,
            commands::server_status::status_close,
            commands::users::users_open,
            commands::users::users_moved,
            commands::users::users_list,
            commands::users::users_catalog,
            commands::users::users_columns,
            commands::users::users_effective,
            commands::users::users_plan,
            commands::users::users_apply,
            commands::users::users_drop_check,
            commands::users::users_acl_save,
            commands::users::users_dry_run,
            commands::users::users_close,
            commands::er::er_model,
            commands::er::er_links,
            commands::er::er_table_ddl,
            commands::er::er_layout_get,
            commands::er::er_layout_save,
            commands::er::er_layout_reset,
            commands::er::vrel_get,
            commands::er::vrel_save,
            commands::er::vrel_delete,
            commands::er::vrel_dismiss,
            commands::er::er_export_save,
            commands::schema_diff::schema_diff_compare,
            commands::schema_diff::schema_diff_refresh,
            commands::schema_diff::schema_diff_script,
            commands::schema_diff::schema_diff_confirm_name,
            commands::schema_diff::schema_diff_moved,
            commands::schema_diff::schema_diff_apply,
            commands::schema_diff::schema_diff_prefs_get,
            commands::schema_diff::schema_diff_prefs_save,
            commands::schema_diff::schema_diff_cancel,
            commands::schema_snapshot::schema_snapshot_save,
            commands::schema_snapshot::schema_snapshot_list,
            commands::schema_snapshot::schema_snapshot_rename,
            commands::schema_snapshot::schema_snapshot_delete,
            commands::schema_snapshot::schema_snapshot_export,
            commands::schema_snapshot::schema_snapshot_import,
            commands::data_diff::data_diff_tables,
            commands::data_diff::data_diff_compare,
            commands::data_diff::data_diff_cancel,
            commands::data_diff::data_diff_close,
            commands::data_diff::data_diff_rows,
            commands::data_diff::data_diff_pick,
            commands::data_diff::data_diff_script,
            commands::data_diff::data_diff_script_save,
            commands::data_diff::data_diff_script_text,
            commands::data_diff::data_diff_confirm_name,
            commands::data_diff::data_diff_moved,
            commands::data_diff::data_diff_apply,
            commands::data_diff::data_diff_prefs_get,
            commands::data_diff::data_diff_prefs_save,
            commands::datagen::datagen_plan,
            commands::datagen::datagen_preview,
            commands::datagen::datagen_start,
            commands::datagen::datagen_mongo_infer,
            commands::datagen::datagen_mongo_preview,
            commands::datagen::datagen_mongo_start,
            commands::datagen::datagen_redis_preview,
            commands::datagen::datagen_redis_start,
            commands::datagen::datagen_prefs_get,
            commands::datagen::datagen_prefs_save,
            commands::document::mongo_list_collections,
            commands::document::mongo_find,
            commands::document::mongo_count,
            commands::document::mongo_execute,
            commands::document::mongo_fetch_more,
            commands::document::mongo_check,
            commands::document::mongo_doc_preview,
            commands::document::mongo_doc_save,
            commands::document::mongo_normalize,
            commands::keyvalue::redis_databases,
            commands::keyvalue::redis_scan,
            commands::keyvalue::redis_key_info,
            commands::keyvalue::redis_read,
            commands::keyvalue::redis_write,
            commands::keyvalue::redis_check,
            commands::keyvalue::redis_command,
            commands::keyvalue::redis_nodes,
            commands::library::history_list,
            commands::library::history_delete,
            commands::library::texts_with_secrets,
            commands::library::web_storage_clear,
            commands::library::stored_passwords_scrub,
            commands::library::open_tabs_load,
            commands::library::open_tabs_put,
            commands::library::app_prefs_get,
            commands::library::app_prefs_set,
            commands::library::history_clear,
            commands::library::settings_get,
            commands::library::settings_save,
            commands::library::set_language,
            commands::library::favorites_list,
            commands::library::favorite_save,
            commands::library::favorite_delete,
            commands::library::favorites_export,
            commands::library::favorites_import,
            commands::library::known_hosts_list,
            commands::library::known_hosts_remove,
            commands::library::quit_app,
            commands::library::set_unsaved_edits,
            commands::transfer::export_start,
            commands::transfer::mongo_export_start,
            commands::transfer::dump_start,
            commands::transfer::import_preview,
            commands::transfer::import_start,
            commands::transfer::mongo_import_start,
            commands::transfer::redis_export_start,
            commands::transfer::redis_import_inspect,
            commands::transfer::redis_import_start,
            commands::transfer::sql_file_start,
            commands::transfer::transfer_cancel,
            commands::transfer::transfer_running,
            commands::transfer::transfer_stop_all,
            commands::transfer::transfer_answer,
            commands::transfer::transfer_copy,
            commands::transfer::reveal_in_finder,
            commands::schedule::schedule_list,
            commands::schedule::schedule_detail,
            commands::schedule::schedule_save,
            commands::schedule::schedule_delete,
            commands::schedule::schedule_set_enabled,
            commands::schedule::schedule_run_now,
            commands::schedule::schedule_cancel,
            commands::schedule::schedule_running,
            commands::schedule::schedule_missed,
            commands::schedule::schedule_answer_missed,
            commands::schedule::schedule_preview,
            commands::schedule::schedule_name_preview,
            commands::schedule::schedule_script,
            commands::schedule::schedule_reconfirm,
            commands::schedule::schedule_test_notification,
            commands::schedule::open_notification_settings,
            commands::agent::agent_status,
            commands::agent::agent_set_enabled,
            commands::agent::agent_pause,
            commands::agent::agent_access_get,
            commands::agent::agent_access_list,
            commands::agent::agent_access_set,
            commands::agent::agent_sensitive_suggest,
            commands::agent::agent_activity_list,
            commands::agent::agent_activity_clients,
            commands::agent::agent_activity_clear,
            commands::agent::agent_approvals,
            commands::agent::agent_approval_answer,
            commands::agent::agent_approval_backup,
            commands::agent::agent_approval_estimate,
            commands::agent::agent_account_plan,
            commands::agent::agent_account_apply,
            commands::agent::agent_account_cancel,
            commands::agent::agent_account_set,
            commands::agent::agent_account_clear,
            commands::agent::agent_account_power,
            commands::agent::agent_account_sync_check,
            commands::agent::agent_account_sync_scan,
            commands::agent::agent_sensitive_derived,
            commands::agent::agent_account_sync_plan,
            commands::agent::agent_clients_info,
            commands::agent::agent_claude_add,
            commands::agent::agent_claude_remove,
            commands::agent::agent_registration_update,
            commands::renamed::renamed_get,
            commands::renamed::renamed_dismiss,
            commands::notes::notes_table,
            commands::notes::notes_brief,
            commands::notes::notes_overview,
            commands::notes::notes_has,
            commands::notes::notes_save_table,
            commands::notes::notes_save_column,
            commands::notes::notes_save_term,
            commands::notes::notes_delete_term,
            commands::notes::notes_save_example,
            commands::notes::notes_delete_example,
            commands::notes::notes_favorite_examples,
            commands::notes::notes_set_sensitive,
            commands::notes::notes_sensitive_marks,
            commands::notes::notes_facts_plan,
            commands::notes::notes_facts_start,
            commands::notes::notes_facts_cancel,
            commands::notes::notes_export_md,
            commands::notes::notes_md_file_name,
            commands::notes::notes_import_md_preview,
            commands::notes::notes_import_md_apply,
            commands::notes::notes_import_comments,
            commands::notes::notes_comments_plan,
            commands::notes::notes_comments_apply,
            commands::notes::notes_comments_cancel,
            commands::notes::notes_proposals,
            commands::ai::ai_prefs_get,
            commands::ai::ai_prefs_set,
            commands::ai::ai_detect_claude,
            commands::ai::ai_key_set,
            commands::ai::ai_conn_get,
            commands::ai::ai_conn_set,
            commands::ai::ai_log_list,
            commands::ai::ai_log_content,
            commands::ai::ai_log_clear,
            commands::ai::ai_db_info,
            commands::ai::ai_lint_schema,
            commands::ai::ai_preview,
            commands::ai::ai_run,
            commands::ai::ai_cancel,
            commands::notes::notes_proposal_accept,
            commands::notes::notes_proposal_reject,
            commands::notes::notes_proposal_count,
        ])
        .build(context)
        .expect("error while building the application");
    trace::mark("app built");
    app.run(|app, event| {
        // `setup`, which can fail, is done.
        if matches!(event, tauri::RunEvent::Ready) {
            platform::started();
        }
        // The reopened tabs: written a last time, saying the app quit properly (1.17.0).
        if matches!(event, tauri::RunEvent::Exit) {
            if let Some(t) = tauri::Manager::try_state::<Arc<store::open_tabs::OpenTabs>>(app) {
                t.write_now(true);
            }
        }
        platform::on_run_event(app, &event)
    });
}

/// Windows: the lock that says the app runs, taken before anything is read, so that of two
/// starts at the same moment only one goes on (`Err`: the other one has it). macOS opens a
/// second copy only on purpose and takes the lock in `setup`.
fn hold_lock_early(data_dir: &std::path::Path) -> Result<Option<agent::shim::AppLock>, ()> {
    if !platform::WINDOWS {
        return Ok(None);
    }
    let _ = platform::create_private_dir(data_dir);
    let dir = agent::paths::agent_dir(data_dir);
    // `--mcp` looks at the lock for a moment by taking it.
    for _ in 0..20 {
        if let Some(f) = agent::shim::hold_app_lock(&dir) {
            return Ok(Some(f));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    if agent::shim::app_running(&dir) {
        platform::show_running_copy(&dir, agent::shim::BACKGROUND_FLAG);
        return Err(());
    }
    // No lock on this disk: the app opens all the same, as on macOS.
    Ok(None)
}

/// Development builds only: `DBCLIENT_DEV_DATA_ROOT=<folder>` puts the shared
/// `connections.json` and the build's data directory under that folder instead of
/// `~/Library/Application Support`, so a walkthrough can start as a fresh install without
/// touching the owner's connections. Compiled out of release builds.
#[cfg(debug_assertions)]
fn dev_data_root() -> Option<std::path::PathBuf> {
    std::env::var_os("DBCLIENT_DEV_DATA_ROOT")
        .filter(|v| !v.is_empty())
        .map(std::path::PathBuf::from)
}

#[cfg(not(debug_assertions))]
fn dev_data_root() -> Option<std::path::PathBuf> {
    None
}

fn app_support_dir() -> std::path::PathBuf {
    if let Some(root) = dev_data_root() {
        return root;
    }
    platform::app_support()
}

/// Where `connections.json` lives (`setup`'s `app_config_dir`), known before the app exists.
fn startup_config_dir(identifier: &str) -> std::path::PathBuf {
    app_support_dir().join(identifier)
}

/// The data directory `setup` uses (`settings.json` is there), known before the app exists:
/// `~/Library/Application Support/<identifier>` (release) or `<identifier>.dev` (debug).
fn startup_data_dir(identifier: &str) -> std::path::PathBuf {
    let base = app_support_dir();
    if cfg!(debug_assertions) {
        base.join(format!("{identifier}.dev"))
    } else {
        base.join(identifier)
    }
}

/// Tells the page the UI language before its scripts run (`window.__DBC_LANG__`), so it loads
/// that dictionary at once instead of asking first.
fn i18n_plugin<R: tauri::Runtime>() -> tauri::plugin::TauriPlugin<R> {
    let lang = match i18n::current() {
        i18n::Lang::Zh => "zh",
        i18n::Lang::En => "en",
    };
    // macOS is what the page assumes.
    let platform = if platform::WINDOWS { "window.__DBC_PLATFORM__ = \"windows\";" } else { "" };
    tauri::plugin::Builder::new("i18n")
        .js_init_script(format!("window.__DBC_LANG__ = \"{lang}\";{platform}"))
        .build()
}

/// The app's hold on its locks, `agent::paths::lock_paths` (released when the app exits).
#[allow(dead_code)]
struct AgentLock(Option<agent::shim::AppLock>);

/// The page's background color (`--background` in index.css) behind the web view, so the
/// window never shows white before the page paints, in dark mode included.
fn set_background(window: &tauri::WebviewWindow, theme: tauri::Theme) {
    let color = match theme {
        tauri::Theme::Dark => tauri::window::Color(0x1d, 0x1d, 0x1f, 0xff),
        _ => tauri::window::Color(0xff, 0xff, 0xff, 0xff),
    };
    let _ = window.set_background_color(Some(color));
}

/// rustls is built with `ring` only; make it the process default so every library that asks
/// for the default provider (the database drivers) gets it.
pub fn install_crypto_provider() {
    let _ = tls::crypto().as_ref().clone().install_default();
}
