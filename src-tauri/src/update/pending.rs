//! "An update is being installed" (1.18.0, Windows): between the app's end and the new version's
//! start the installer works alone. `--mcp` and a second start look here, so that neither opens
//! the old version again under it.
//!
//! The mark names the installer's process and when it started, and is believed only while that
//! very process runs, for ten minutes at most: after a power cut or a killed installer nobody is
//! kept out (补 6). Nor once the installer has left word that it failed: it opens the old version
//! itself then, and ends only afterwards (补 8). On macOS the new version is in place before the app quits; nothing marks it.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Below the data folder: what an update puts there.
pub const FOLDER: &str = "update";
const FILE: &str = "installing.json";
/// Written by the installer next to itself: why it didn't install.
pub const FAILED: &str = "failed";
const LONGEST: i64 = 10 * 60 * 1000;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Installing {
    /// The version being installed.
    pub to: String,
    pub pid: u32,
    /// The process's own start, in the system's units: a number used again is another process.
    pub started: u64,
    /// When this was written (Unix, milliseconds).
    pub at: i64,
    /// The installer's own folder, below [`FOLDER`].
    pub folder: String,
}

fn file(data: &Path) -> PathBuf {
    data.join(FOLDER).join(FILE)
}

pub fn write(data: &Path, i: &Installing) -> std::io::Result<()> {
    std::fs::write(file(data), serde_json::to_vec(i)?)
}

pub fn remove(data: &Path) {
    let _ = std::fs::remove_file(file(data));
}

/// The version being installed right now, for a program of version `current`: the new version is
/// started by the installer itself and isn't kept out by it.
pub fn under_way(data: &Path, current: &str) -> Option<String> {
    under_way_at(data, current, crate::store::history::now_ms(), crate::platform::process_started)
}

fn under_way_at(data: &Path, current: &str, now: i64, started: impl Fn(u32) -> Option<u64>) -> Option<String> {
    // Not through a link that took the folder's place.
    if crate::uninstall::is_link(&data.join(FOLDER)) {
        return None;
    }
    let bytes = crate::platform::read_file(file(data)).ok()?;
    let mark = serde_json::from_slice::<Installing>(&bytes).ok().filter(|i| {
        let age = now.saturating_sub(i.at);
        let failed = data.join(FOLDER).join(&i.folder).join(FAILED);
        (0..=LONGEST).contains(&age) && started(i.pid) == Some(i.started) && !failed.exists()
    });
    let Some(mark) = mark else {
        remove(data);
        return None;
    };
    (mark.to != current).then_some(mark.to)
}

/// How long after it began an update may still be bringing up the new version.
const LATELY: i64 = 2 * 60 * 1000;

/// Whether an update began a short while ago and hasn't failed: its installer runs, or has ended
/// and the new version is on its way up. Windows takes seconds to look at a program it has never
/// seen before that one says a word. Only for how long to wait ([`under_way`] is for keeping
/// others out), and only a look: the mark stays.
pub fn lately(data: &Path, current: &str) -> bool {
    lately_at(data, current, crate::store::history::now_ms())
}

fn lately_at(data: &Path, current: &str, now: i64) -> bool {
    if crate::uninstall::is_link(&data.join(FOLDER)) {
        return false;
    }
    let mark = crate::platform::read_file(file(data)).ok().and_then(|b| serde_json::from_slice::<Installing>(&b).ok());
    mark.is_some_and(|i| i.to != current && (0..=LATELY).contains(&now.saturating_sub(i.at)) && !data.join(FOLDER).join(&i.folder).join(FAILED).exists())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    /// 补 6: only while that very process runs, and not for ever.
    #[test]
    fn believed_while_the_installer_runs() {
        let d = std::env::temp_dir().join(format!("v118_pending_{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(d.join(FOLDER)).unwrap();
        let now = 1_800_000_000_000;
        let i = Installing { to: "1.19.0".into(), pid: 7, started: 99, at: now, folder: "new-0a1b2c3d".into() };
        let put = || write(&d, &i).unwrap();
        let there = |_| Some(99);
        assert_eq!(under_way_at(&d, "1.18.0", now, there), None, "no mark");
        put();
        assert_eq!(under_way_at(&d, "1.18.0", now, there).as_deref(), Some("1.19.0"));
        assert_eq!(under_way_at(&d, "1.18.0", now + LONGEST, there).as_deref(), Some("1.19.0"));
        // The version it installed may start while the installer is still closing.
        assert_eq!(under_way_at(&d, "1.19.0", now, there), None);
        assert!(file(&d).exists());
        type Case = (&'static str, i64, fn(u32) -> Option<u64>);
        let cases: [Case; 4] = [
            ("the installer was stopped", now, |_| None),
            ("another process has its number", now, |_| Some(100)),
            ("ten minutes", now + LONGEST + 1, |_| Some(99)),
            ("the clock was set back", now - 1, |_| Some(99)),
        ];
        for (why, now, started) in cases {
            put();
            assert_eq!(under_way_at(&d, "1.18.0", now, started), None, "{why}");
            assert!(!file(&d).exists(), "{why}: the mark goes");
        }
        // It failed and opens the old version before it ends itself.
        put();
        let own = d.join(FOLDER).join(&i.folder);
        std::fs::create_dir_all(&own).unwrap();
        std::fs::write(own.join("started"), "1.19.0").unwrap();
        assert_eq!(under_way_at(&d, "1.18.0", now, there).as_deref(), Some("1.19.0"));
        std::fs::write(own.join(FAILED), "held").unwrap();
        assert_eq!(under_way_at(&d, "1.18.0", now, there), None, "it failed");
        assert!(!file(&d).exists());
        std::fs::remove_dir_all(&own).unwrap();
        std::fs::write(file(&d), b"{\"to\":\"1.1").unwrap();
        assert_eq!(under_way_at(&d, "1.18.0", now, there), None);
        assert!(!file(&d).exists());
        std::fs::remove_dir_all(&d).unwrap();
    }

    /// Waited for longer also when the installer has ended; not after a failed one, an old one, or
    /// by the new version itself. A look leaves the mark.
    #[test]
    fn an_update_that_began_lately() {
        let d = std::env::temp_dir().join(format!("v118_lately_{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(d.join(FOLDER)).unwrap();
        let now = 1_800_000_000_000;
        assert!(!lately_at(&d, "1.18.0", now), "no mark");
        let i = Installing { to: "1.19.0".into(), pid: 7, started: 99, at: now, folder: "new-0a1b2c3d".into() };
        write(&d, &i).unwrap();
        for (current, at, expected) in [("1.18.0", now, true), ("1.18.0", now + LATELY, true), ("1.18.0", now + LATELY + 1, false), ("1.18.0", now - 1, false), ("1.19.0", now, false)] {
            assert_eq!(lately_at(&d, current, at), expected, "{current} {at}");
        }
        let own = d.join(FOLDER).join(&i.folder);
        std::fs::create_dir_all(&own).unwrap();
        std::fs::write(own.join(FAILED), "held").unwrap();
        assert!(!lately_at(&d, "1.18.0", now), "it failed");
        assert!(file(&d).exists());
        std::fs::remove_dir_all(&d).unwrap();
    }
}
