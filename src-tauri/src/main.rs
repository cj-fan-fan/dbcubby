// Prevents an extra console window on Windows in release builds.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() {
    // `db-client --mcp`: the MCP entry agents' clients start (1.7.0). Decided before Tauri
    // starts: no window, no Dock icon, only a pipe to the running app.
    if db_client_lib::agent::shim::requested() {
        std::process::exit(db_client_lib::agent::shim::run());
    }
    // The uninstaller, deleting the data folder (`uninstall.rs`).
    #[cfg(windows)]
    if db_client_lib::uninstall::requested() {
        std::process::exit(db_client_lib::uninstall::run());
    }
    db_client_lib::run()
}
