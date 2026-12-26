//! 1.17.0: errors of the app's own background work (writing the reopened tabs…), for 报告问题.
//! In memory only, at most 50, gone at quit; a feature and a short code, never a message or a
//! path (those can hold data). Errors of commands are kept by the web view (`src/lib/report.ts`).

use std::collections::VecDeque;
use std::sync::Mutex;

use serde::Serialize;

const KEEP: usize = 50;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Noted {
    pub at_ms: u64,
    pub feature: String,
    pub code: String,
}

static NOTED: Mutex<VecDeque<Noted>> = Mutex::new(VecDeque::new());

/// Keeps one: `code` is a fixed word (`"write"`), not an error's text.
pub fn note(feature: &str, code: &str) {
    let at_ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0);
    let mut v = NOTED.lock().unwrap_or_else(|e| e.into_inner());
    v.push_front(Noted { at_ms, feature: feature.into(), code: code.into() });
    v.truncate(KEEP);
}

/// Newest first.
pub fn list() -> Vec<Noted> {
    NOTED.lock().unwrap_or_else(|e| e.into_inner()).iter().cloned().collect()
}
