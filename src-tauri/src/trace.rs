//! Timeline for measuring (docs/performance.md): launch until the window is usable, and in the UI
//! query results, table pages, sidebar lists and scrolling frames.
//!
//! Off unless `DB_CLIENT_TRACE=<file>` is set: then every mark appends
//! `<unix time in µs> <label>` to that file. The frontend adds its own marks through the
//! `trace_mark` command. Nothing is recorded or written otherwise.

use std::io::Write;
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

fn target() -> Option<&'static str> {
    static PATH: OnceLock<Option<String>> = OnceLock::new();
    PATH.get_or_init(|| {
        std::env::var("DB_CLIENT_TRACE")
            .ok()
            .filter(|p| !p.is_empty())
    })
    .as_deref()
}

/// Appends one mark when tracing is on.
pub fn mark(label: &str) {
    let us = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_micros())
        .unwrap_or(0);
    write(us, label);
}

fn write(us: u128, label: &str) {
    let Some(path) = target() else { return };
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let _ = writeln!(f, "{us} {}", label.replace(['\n', '\r'], " "));
    }
}

/// Whether the frontend should send its marks (saves the calls otherwise).
#[tauri::command]
pub fn trace_on() -> bool {
    target().is_some()
}

/// A mark from the UI, at the time it happened there (`at_ms`: Unix time in ms, fractional).
#[tauri::command]
pub fn trace_mark(label: String, at_ms: f64) {
    write((at_ms * 1000.0) as u128, &format!("ui: {label}"));
}

/// Marks the steps between `main` and the app's own setup: plugins initialized (the builder),
/// the main web view created (event loop running, window built).
pub fn plugin<R: tauri::Runtime>() -> tauri::plugin::TauriPlugin<R> {
    tauri::plugin::Builder::new("trace")
        .setup(|_, _| {
            mark("plugins initialized");
            Ok(())
        })
        .on_webview_ready(|_| mark("web view created"))
        .build()
}
