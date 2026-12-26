//! Native menu bar. Custom items are emitted to the UI as a `menu` event with the item id;
//! the UI also listens for the same shortcuts on keydown and de-duplicates.
//!
//! Windows has no menu bar here: the same menus open from the ☰ button, with their shortcuts
//! shown as text ([`popup`]). The keys themselves are the page's (`src/lib/keys.ts`), which has
//! the same rule as [`windows_accelerator`].

use tauri::menu::{AboutMetadata, CheckMenuItem, IsMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem, Submenu};
use tauri::{AppHandle, Emitter, Manager, Runtime};

use crate::platform::WINDOWS;

pub fn build<R: Runtime>(app: &AppHandle<R>) -> tauri::Result<Menu<R>> {
    let name = app.package_info().name.clone();
    // 新手界面 (1.15.0): in simple mode the professional items of 文件, 查询 and 工具 sit in a
    // 「更多」 submenu at the end of their menu, accelerators kept.
    let simple = crate::novice::menu_simple();
    let more = |items: &[&dyn IsMenuItem<R>]| Submenu::with_items(app, trs!(MENU_MORE), true, items);
    let sep = || PredefinedMenuItem::separator(app);
    // The menu strips `&` as a mnemonic marker ("Users & Privileges" would lose it): `&&` is
    // a literal `&`.
    let item = |id: &str, label: &str, accel: Option<&str>| {
        let accel = accel.map(|a| if WINDOWS { windows_accelerator(a) } else { a.to_owned() });
        MenuItem::with_id(app, id, label.replace('&', "&&"), true, accel)
    };

    let about = || {
        PredefinedMenuItem::about(
            app,
            Some(&tr!(MENU_ABOUT, name)),
            // macOS shows "版本 0.1.0 (构建 abc1234 · 2026-12-10)": compare the two machines.
            Some(AboutMetadata {
                name: Some(name.clone()),
                version: Some(app.package_info().version.to_string()),
                short_version: Some(tr!(MENU_BUILD, label = crate::commands::build_label())),
                ..Default::default()
            }),
        )
    };
    let settings = item("settings", trs!(MENU_SETTINGS), Some("CmdOrCtrl+,"))?;
    // Not the predefined item: that terminates at once, and quitting with an open
    // transaction must ask first (`library::request_quit`).
    let quit = item("quit", &tr!(MENU_QUIT, name), Some("CmdOrCtrl+Q"))?;
    // 报告问题 (1.17.0): a file to attach when asking for help; nothing is sent.
    let report = item("report_problem", trs!(MENU_REPORT_PROBLEM), None)?;
    // 1.18.0, in both modes.
    let updates = item("check_updates", trs!(MENU_CHECK_UPDATES), None)?;

    let f_new_connection = item("new_connection", trs!(MENU_NEW_CONNECTION), Some("CmdOrCtrl+N"))?;
    // A project folder (1.11.0): the databases its .env / ORM configs use.
    let f_open_project = item("open_project", trs!(MENU_OPEN_PROJECT_FOLDER), None)?;
    let f_new_query = item("new_query", trs!(MENU_NEW_QUERY), Some("CmdOrCtrl+T"))?;
    // Table designer (MySQL / PostgreSQL / SQLite): the selected database or the
    // active tab's table.
    let f_new_table = item("new_table", trs!(MENU_NEW_TABLE), Some("CmdOrCtrl+Shift+N"))?;
    let f_design_table = item("design_table", trs!(MENU_DESIGN_TABLE), Some("CmdOrCtrl+Alt+T"))?;
    // ER diagram of the selected table (centred), database or schema.
    let f_er = item("er_diagram", trs!(MENU_ER_DIAGRAM), Some("CmdOrCtrl+Alt+R"))?;
    // Import / export: the active tab, else the node selected in the sidebar.
    let f_export = item("export", trs!(MENU_EXPORT), Some("CmdOrCtrl+Shift+E"))?;
    let f_import = item("import_data", trs!(MENU_IMPORT_DATA), Some("CmdOrCtrl+Shift+I"))?;
    let f_sql_file = item("run_sql_file", trs!(MENU_RUN_SQL_FILE), Some("CmdOrCtrl+Shift+O"))?;
    let f_dump = item("dump_database", trs!(MENU_DUMP_DATABASE), None)?;
    // Test data for the selected tables / collection / Redis database (not on production).
    let f_datagen = item("generate_data", trs!(MENU_GENERATE_DATA), None)?;
    // Connection profiles to / from a .dbconn file (passwords encrypted).
    let f_import_conns = item("import_connections", trs!(MENU_IMPORT_CONNECTIONS), None)?;
    let f_export_conns = item("export_connections", trs!(MENU_EXPORT_CONNECTIONS), None)?;
    let f_close_tab = item("close_tab", trs!(MENU_CLOSE_TAB), Some("CmdOrCtrl+W"))?;
    let f_close_window = item("close_window", trs!(MENU_CLOSE_WINDOW), Some("CmdOrCtrl+Shift+W"))?;
    let file_menu = if simple {
        let m = more(&[
            &f_new_query,
            &f_new_table,
            &f_design_table,
            &f_er,
            &sep()?,
            &f_export,
            &f_import,
            &f_sql_file,
            &f_dump,
            &f_datagen,
            &sep()?,
            &f_import_conns,
            &f_export_conns,
        ])?;
        Submenu::with_items(
            app,
            trs!(MENU_FILE),
            true,
            &[&f_new_connection, &f_open_project, &sep()?, &f_close_tab, &f_close_window, &sep()?, &m],
        )?
    } else {
        Submenu::with_items(
            app,
            trs!(MENU_FILE),
            true,
            &[
                &f_new_connection,
                &f_open_project,
                &f_new_query,
                &f_new_table,
                &f_design_table,
                &f_er,
                &sep()?,
                &f_export,
                &f_import,
                &f_sql_file,
                &f_dump,
                &f_datagen,
                &sep()?,
                &f_import_conns,
                &f_export_conns,
                &sep()?,
                &f_close_tab,
                &f_close_window,
            ],
        )?
    };

    // Windows has no predefined items for these two, nor for full screen ([`handle`] does them).
    let undo: Box<dyn IsMenuItem<R>>;
    let redo: Box<dyn IsMenuItem<R>>;
    let fullscreen: Box<dyn IsMenuItem<R>>;
    if WINDOWS {
        undo = Box::new(item("edit_undo", trs!(MENU_UNDO), Some("Ctrl+Z"))?);
        redo = Box::new(item("edit_redo", trs!(MENU_REDO), Some("Ctrl+Y"))?);
        fullscreen = Box::new(item("fullscreen", trs!(MENU_FULLSCREEN), Some("F11"))?);
    } else {
        undo = Box::new(PredefinedMenuItem::undo(app, Some(trs!(MENU_UNDO)))?);
        redo = Box::new(PredefinedMenuItem::redo(app, Some(trs!(MENU_REDO)))?);
        fullscreen = Box::new(PredefinedMenuItem::fullscreen(app, Some(trs!(MENU_FULLSCREEN)))?);
    }
    let edit_menu = Submenu::with_items(
        app,
        trs!(MENU_EDIT),
        true,
        &[
            undo.as_ref(),
            redo.as_ref(),
            &sep()?,
            &PredefinedMenuItem::cut(app, Some(trs!(MENU_CUT)))?,
            &PredefinedMenuItem::copy(app, Some(trs!(MENU_COPY)))?,
            &PredefinedMenuItem::paste(app, Some(trs!(MENU_PASTE)))?,
            &PredefinedMenuItem::select_all(app, Some(trs!(MENU_SELECT_ALL)))?,
            &sep()?,
            // Multiple cursors in the SQL / Mongo editor. ⌘D is 复制行 in the 数据 menu, so the
            // next occurrence is ⌃G here (⌘D still works inside the editor).
            &item(
                "add_cursor_above",
                trs!(MENU_ADD_CURSOR_ABOVE),
                Some("CmdOrCtrl+Alt+ArrowUp"),
            )?,
            &item(
                "add_cursor_below",
                trs!(MENU_ADD_CURSOR_BELOW),
                Some("CmdOrCtrl+Alt+ArrowDown"),
            )?,
            &item(
                "select_next_occurrence",
                trs!(MENU_SELECT_NEXT),
                Some("Ctrl+G"),
            )?,
            &item(
                "select_all_occurrences",
                trs!(MENU_SELECT_ALL_OCCURRENCES),
                Some("CmdOrCtrl+Shift+L"),
            )?,
            &MenuItem::with_id(
                app,
                "rect_select_hint",
                trs!(MENU_RECT_SELECT_HINT),
                false,
                None::<&str>,
            )?,
        ],
    )?;

    let q_run = item("run", trs!(MENU_RUN), Some("CmdOrCtrl+Enter"))?;
    let q_run_all = item("run_all", trs!(MENU_RUN_ALL), Some("CmdOrCtrl+Shift+Enter"))?;
    let q_explain = item("explain", trs!(MENU_EXPLAIN), Some("CmdOrCtrl+E"))?;
    let q_explain_analyze = item("explain_analyze", trs!(MENU_EXPLAIN_ANALYZE), Some("Ctrl+Cmd+E"))?;
    let q_format = item("format_sql", trs!(MENU_FORMAT_SQL), Some("CmdOrCtrl+Alt+L"))?;
    // AI helpers (1.9.0). ⌘I in the editor asks too; the accelerator stays with 新增行
    // (the same key, by focus: the editor asks the AI, the result grid adds a row).
    let q_ai_ask = item("ai_ask", trs!(MENU_AI_ASK), None)?;
    let q_ai_explain = item("ai_explain", trs!(MENU_AI_EXPLAIN), None)?;
    let q_ai_slow = item("ai_slow", trs!(MENU_AI_SLOW), None)?;
    // Rule checks, no AI (1.9.0).
    let q_check = item("sql_check", trs!(MENU_SQL_CHECK), None)?;
    let q_commit = item("tx_commit", trs!(MENU_TX_COMMIT), Some("Ctrl+Cmd+C"))?;
    let q_rollback = item("tx_rollback", trs!(MENU_TX_ROLLBACK), Some("Ctrl+Cmd+R"))?;
    let q_commit_mode = item("toggle_commit_mode", trs!(MENU_TOGGLE_COMMIT_MODE), None)?;
    let q_favorite = item("save_favorite", trs!(MENU_SAVE_FAVORITE), Some("CmdOrCtrl+Shift+D"))?;
    let q_palette = item("command_palette", trs!(MENU_COMMAND_PALETTE), Some("CmdOrCtrl+K"))?;
    let query_items: [&dyn IsMenuItem<R>; 19] = [
        &q_run,
        &q_run_all,
        &sep()?,
        &q_explain,
        &q_explain_analyze,
        &q_format,
        &sep()?,
        &q_ai_ask,
        &q_ai_explain,
        &q_ai_slow,
        &q_check,
        &sep()?,
        &q_commit,
        &q_rollback,
        &q_commit_mode,
        &sep()?,
        &q_favorite,
        &sep()?,
        &q_palette,
    ];
    let query_menu = if simple {
        let m = more(&query_items[..17])?;
        Submenu::with_items(app, trs!(MENU_QUERY), true, &[&q_palette, &sep()?, &m])?
    } else {
        Submenu::with_items(app, trs!(MENU_QUERY), true, &query_items)?
    };

    // Table tabs (editing rows). The web view sees the keys first: text fields keep their
    // own meaning of ⌘⌫ / ⌘Z, other tabs leave the keys alone.
    let data_menu = Submenu::with_items(
        app,
        trs!(MENU_DATA),
        true,
        &[
            &item("save_edits", trs!(MENU_SAVE_EDITS), Some("CmdOrCtrl+S"))?,
            &item(
                "preview_edits",
                trs!(MENU_PREVIEW_EDITS),
                Some("CmdOrCtrl+Alt+P"),
            )?,
            &item("discard_edits", trs!(MENU_DISCARD_EDITS), None)?,
            &sep()?,
            &item("refresh", trs!(MENU_REFRESH), Some("CmdOrCtrl+R"))?,
            &sep()?,
            &item("add_row", trs!(MENU_ADD_ROW), Some("CmdOrCtrl+I"))?,
            &item(
                "duplicate_row",
                trs!(MENU_DUPLICATE_ROW),
                Some("CmdOrCtrl+D"),
            )?,
            &item(
                "delete_rows",
                trs!(MENU_DELETE_ROWS),
                Some("CmdOrCtrl+Backspace"),
            )?,
            &sep()?,
            &item("set_null", trs!(MENU_SET_NULL), Some("CmdOrCtrl+Alt+N"))?,
            &item(
                "set_default",
                trs!(MENU_SET_DEFAULT),
                Some("CmdOrCtrl+Alt+E"),
            )?,
            &sep()?,
            &item("follow_link", trs!(MENU_FOLLOW_LINK), Some("CmdOrCtrl+J"))?,
        ],
    )?;

    let view_menu = Submenu::with_items(
        app,
        trs!(MENU_VIEW),
        true,
        &[
            &item(
                "toggle_sidebar",
                trs!(MENU_TOGGLE_SIDEBAR),
                Some("CmdOrCtrl+Alt+S"),
            )?,
            &item("history", trs!(MENU_HISTORY), Some("CmdOrCtrl+Y"))?,
            &item("favorites", trs!(MENU_FAVORITES), Some("CmdOrCtrl+Alt+B"))?,
            &sep()?,
            // Query results and table pages: the grid or a chart of it.
            &item(
                "toggle_chart",
                trs!(MENU_TOGGLE_CHART),
                Some("CmdOrCtrl+Alt+C"),
            )?,
            &sep()?,
            // 新手界面 (1.15.0): the mode, and the glossary of database words.
            &CheckMenuItem::with_id(app, "toggle_simple_mode", trs!(MENU_SIMPLE_MODE), true, simple, Some(if WINDOWS { "Alt+0" } else { "CmdOrCtrl+Alt+0" }))?,
            &item("glossary", trs!(MENU_GLOSSARY), None)?,
            &sep()?,
            fullscreen.as_ref(),
        ],
    )?;

    // Structure and data comparison and sync, structure snapshots (MySQL, PostgreSQL, SQLite).
    let t_schema_diff = item("schema_diff", trs!(MENU_SCHEMA_DIFF), Some("CmdOrCtrl+Shift+M"))?;
    let t_data_diff = item("data_diff", trs!(MENU_DATA_DIFF), Some("CmdOrCtrl+Alt+Shift+M"))?;
    let t_save_snapshot = item("save_schema_snapshot", trs!(MENU_SAVE_SNAPSHOT), None)?;
    let t_snapshots = item("schema_snapshots", trs!(MENU_SNAPSHOTS), None)?;
    // Sessions, running statements, lock waits, sizes of the selected connection.
    let t_status = item("server_status", trs!(MENU_SERVER_STATUS), Some("CmdOrCtrl+Alt+A"))?;
    // Users, roles and privileges of the selected connection (not SQLite).
    let t_users = item("users", trs!(MENU_USERS), Some("CmdOrCtrl+Alt+U"))?;
    // Backups, scripts and exports on a timer, while the app is open (1.6.0).
    let t_schedules = item("schedules", trs!(MENU_SCHEDULES), Some("CmdOrCtrl+Alt+J"))?;
    // What AI agents called through MCP, with filters (1.7.0).
    let t_agent = item("agent_activity", trs!(MENU_AGENT_ACTIVITY), Some("CmdOrCtrl+Alt+K"))?;
    // Notes about the selected database: tables, columns, terms, agents' proposals (1.8.0).
    let t_notes = item("db_notes", trs!(MENU_DB_NOTES), Some("CmdOrCtrl+Alt+I"))?;
    // Read-only health check of the selected connection: access, RLS, accounts, backups (1.13.0).
    let t_health = item("health_check", trs!(MENU_HEALTH_CHECK), None)?;
    // A value in every table of the selected database, read-only (1.17.0). No shortcut: ⇧⌘F
    // means something else in the editor.
    let t_find = item("find_in_database", trs!(MENU_FIND_IN_DATABASE), None)?;
    // A question in one sentence → a conclusion, a table or chart (1.14.0).
    let t_qa = item("qa", trs!(MENU_QA), None)?;
    // Backups and restore of the selected connection (1.12.0), shown in simple mode.
    let t_backup = item("backup_restore", trs!(MENU_BACKUP_RESTORE), None)?;
    let tools_menu = if simple {
        let m = more(&[
            &t_schema_diff,
            &t_data_diff,
            &sep()?,
            &t_save_snapshot,
            &t_snapshots,
            &sep()?,
            &t_status,
            &t_users,
            &sep()?,
            &t_schedules,
            &t_agent,
        ])?;
        Submenu::with_items(
            app,
            trs!(MENU_TOOLS),
            true,
            &[&t_qa, &t_find, &t_health, &t_backup, &t_notes, &sep()?, &m],
        )?
    } else {
        Submenu::with_items(
            app,
            trs!(MENU_TOOLS),
            true,
            &[
                &t_schema_diff,
                &t_data_diff,
                &sep()?,
                &t_save_snapshot,
                &t_snapshots,
                &sep()?,
                &t_status,
                &t_users,
                &sep()?,
                &t_schedules,
                &t_agent,
                &t_notes,
                &t_find,
                &t_health,
                &t_qa,
            ],
        )?
    };

    if WINDOWS {
        // Not muda's About box: its labels are English whatever the language. The web view shows
        // name, version and build in the interface language (1.17.0).
        let about = item("about", &tr!(MENU_ABOUT, name), None)?;
        return Menu::with_items(
            app,
            &[&file_menu, &edit_menu, &query_menu, &data_menu, &view_menu, &tools_menu, &sep()?, &settings, &updates, &report, &about, &sep()?, &quit],
        );
    }

    let app_menu = Submenu::with_items(
        app,
        &name,
        true,
        &[
            &about()?,
            &updates,
            &sep()?,
            &settings,
            &sep()?,
            &PredefinedMenuItem::services(app, Some(trs!(MENU_SERVICES)))?,
            &sep()?,
            &PredefinedMenuItem::hide(app, Some(&tr!(MENU_HIDE, name)))?,
            &PredefinedMenuItem::hide_others(app, Some(trs!(MENU_HIDE_OTHERS)))?,
            &PredefinedMenuItem::show_all(app, Some(trs!(MENU_SHOW_ALL)))?,
            &sep()?,
            &quit,
        ],
    )?;
    let window_menu = Submenu::with_items(
        app,
        trs!(MENU_WINDOW),
        true,
        &[
            &PredefinedMenuItem::minimize(app, Some(trs!(MENU_MINIMIZE)))?,
            &PredefinedMenuItem::maximize(app, Some(trs!(MENU_ZOOM)))?,
        ],
    )?;
    // 开源组件 (2.0.0); on Windows it is a button in 关于.
    let licenses = item("open_source_licenses", trs!(MENU_OPEN_SOURCE), None)?;
    let help_menu = Submenu::with_items(app, trs!(MENU_HELP), true, &[&report, &licenses])?;

    Menu::with_items(
        app,
        &[
            &app_menu,
            &file_menu,
            &edit_menu,
            &query_menu,
            &data_menu,
            &view_menu,
            &tools_menu,
            &window_menu,
            &help_menu,
        ],
    )
}

/// Shows the menu's texts in the language and mode (新手界面) of now.
pub fn refresh(app: &AppHandle) {
    if !WINDOWS {
        if let Ok(menu) = build(app) {
            let _ = app.set_menu(menu);
        }
    }
    // Windows makes its menu each time it opens; the icon next to the clock keeps one.
    crate::platform::refresh_texts(app);
}

/// Windows: the menu under the ☰ button, at `x`, `y` of the page.
pub fn popup(window: &tauri::WebviewWindow, x: f64, y: f64) -> tauri::Result<()> {
    window.popup_menu_at(&build(window.app_handle())?, tauri::LogicalPosition::new(x, y))
}

/// The keys of a macOS shortcut on Windows. Ctrl+Alt is never used: it is AltGr, which types
/// characters on many keyboards.
///
/// ⌘X → Ctrl+X, ⇧⌘X → Ctrl+Shift+X, ⌥⌘X → Alt+X, ⌃⌘X and ⌥⇧⌘X → Shift+Alt+X; the few that are
/// taken there (Ctrl+Y is "redo") are listed first. `src/lib/keys.ts` has the same rule; a test
/// there reads this file. Written Shift+Alt, as the menu library writes it whatever the order
/// here (1.18.0: the page said Alt+Shift+M where the menu says Shift+Alt+M).
pub fn windows_accelerator(mac: &str) -> String {
    match mac {
        "CmdOrCtrl+Y" => return "Ctrl+H".into(),
        "CmdOrCtrl+Backspace" => return "Ctrl+Delete".into(),
        // Alt+↑ / ↓ move lines in the editor.
        "CmdOrCtrl+Alt+ArrowUp" => return "Shift+Alt+ArrowUp".into(),
        "CmdOrCtrl+Alt+ArrowDown" => return "Shift+Alt+ArrowDown".into(),
        // Ctrl+G is "find next".
        "Ctrl+G" => return "Shift+Alt+G".into(),
        _ => {}
    }
    if let Some(k) = mac.strip_prefix("CmdOrCtrl+Alt+Shift+").or_else(|| mac.strip_prefix("Ctrl+Cmd+")) {
        format!("Shift+Alt+{k}")
    } else if let Some(k) = mac.strip_prefix("CmdOrCtrl+Alt+") {
        format!("Alt+{k}")
    } else if let Some(k) = mac.strip_prefix("CmdOrCtrl+") {
        format!("Ctrl+{k}")
    } else {
        mac.to_owned()
    }
}

pub fn handle<R: Runtime>(app: &AppHandle<R>, event: MenuEvent) {
    run(app, event.id().as_ref());
}

/// What the web view may run of the menu itself (1.17.0, Windows): its keys aren't registered
/// as accelerators there, so Ctrl+Q, Ctrl+Shift+W and F11 arrive as key events and come here,
/// to the very code the ☰ menu's items run.
pub const FROM_KEYS: [&str; 3] = ["quit", "close_window", "fullscreen"];

/// Runs the menu item `id`.
pub fn run<R: Runtime>(app: &AppHandle<R>, id: &str) {
    match id {
        "close_window" => {
            if let Some(w) = app.get_webview_window("main") {
                let _ = w.close();
            }
        }
        "quit" => crate::commands::library::request_quit(app),
        // Windows only: see `build`, and the icon next to the clock.
        "edit_undo" => crate::platform::press_ctrl('z'),
        "edit_redo" => crate::platform::press_ctrl('y'),
        "fullscreen" => {
            if let Some(w) = app.get_webview_window("main") {
                let _ = w.set_fullscreen(!w.is_fullscreen().unwrap_or(false));
            }
        }
        "show_window" => {
            if let Some(w) = app.get_webview_window("main") {
                let _ = w.show();
                let _ = w.unminimize();
                let _ = w.set_focus();
            }
        }
        id => {
            let _ = app.emit("menu", id.to_owned());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::windows_accelerator;

    /// Every shortcut of the menu has keys of its own on Windows, and none is Ctrl+Alt.
    #[test]
    fn windows_shortcuts_are_distinct() {
        let source = include_str!("menu.rs").split("#[cfg(test)]").next().unwrap_or_default();
        let mut seen = std::collections::HashMap::new();
        let mut count = 0;
        for part in source.split("Some(\"").skip(1) {
            let mac = part.split('"').next().unwrap_or_default();
            if !(mac.contains('+') && (mac.starts_with("CmdOrCtrl+") || mac.starts_with("Ctrl+"))) {
                continue;
            }
            // Undo and redo are Windows' own.
            if ["Ctrl+Z", "Ctrl+Y"].contains(&mac) {
                continue;
            }
            count += 1;
            let win = windows_accelerator(mac);
            assert!(!win.contains("Cmd") && !win.contains("Ctrl+Alt"), "{mac} → {win}");
            assert!(!["Ctrl+Z", "Ctrl+Y", "Ctrl+A", "Ctrl+C", "Ctrl+X", "Ctrl+V", "Alt+F4"].contains(&win.as_str()), "{mac} → {win}");
            if let Some(other) = seen.insert(win.clone(), mac) {
                panic!("{win}: {mac} and {other}");
            }
        }
        assert!(count > 30, "{count}");
    }
}
