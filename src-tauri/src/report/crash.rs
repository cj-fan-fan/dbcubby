//! The last crash (1.17.0, 报告问题): a panic hook writes `last_crash.json` in the data folder
//! with the time, version, build, the source location and the thread's name. Never the panic's
//! message: it can quote data (a database error that was unwrapped, a value). Release builds
//! abort on a panic, so in them each one is a crash; only the newest is kept, for 30 days.

#![deny(clippy::indexing_slicing, clippy::string_slice, clippy::unwrap_used, clippy::expect_used)]

use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

pub const FILE: &str = "last_crash.json";
/// Older ones are deleted when read.
const KEEP_MS: u64 = 30 * 24 * 3600 * 1000;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Crash {
    pub at_ms: u64,
    pub version: String,
    pub build: String,
    /// `file:line:column`, the file without the folders of the machine it was built on.
    pub location: String,
    pub thread: String,
}

/// Chains a hook in front of the one there is (Windows' "couldn't start" dialog stays).
pub fn install(data_dir: &Path, version: String, build: String) {
    let file = data_dir.join(FILE);
    let before = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let location = info.location().map(|l| format!("{}:{}:{}", source_file(l.file()), l.line(), l.column())).unwrap_or_default();
        let thread = std::thread::current().name().unwrap_or("unnamed").to_owned();
        let crash = Crash { at_ms: now_ms(), version: version.clone(), build: build.clone(), location, thread };
        write(&file, &crash);
        before(info);
    }));
}

fn write(file: &Path, crash: &Crash) {
    let Ok(bytes) = serde_json::to_vec(crash) else { return };
    // Straight into the file: the process is about to end, a rename may not happen.
    if let Ok(mut f) = crate::platform::rewrite_private(file) {
        let _ = f.write_all(&bytes);
        let _ = f.sync_all();
    }
}

/// The last crash, if it is less than 30 days old (an older file is deleted).
pub fn read(data_dir: &Path) -> Option<Crash> {
    let file = data_dir.join(FILE);
    let bytes = std::fs::read(&file).ok()?;
    let crash = serde_json::from_slice::<Crash>(&bytes).ok();
    match crash {
        Some(c) if now_ms().saturating_sub(c.at_ms) <= KEEP_MS => Some(c),
        _ => {
            let _ = crate::platform::remove_file(&file);
            None
        }
    }
}

pub fn path(data_dir: &Path) -> PathBuf {
    data_dir.join(FILE)
}

fn now_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

/// A panic's source file without the build machine's folders: the app's own files are already
/// relative (`src/…`); a dependency's keeps `crate-1.2.3/src/…`, the standard library's
/// `library/…`; any other full path only its file name.
pub fn source_file(file: &str) -> String {
    let f = file.replace('\\', "/");
    if let Some((_, rest)) = f.split_once("/registry/src/") {
        // `index.crates.io-…/crate-1.2.3/src/x.rs`
        return rest.split_once('/').map_or(rest, |(_, r)| r).to_owned();
    }
    if let Some((_, rest)) = f.split_once("/git/checkouts/") {
        return rest.split_once('/').map_or(rest, |(_, r)| r).to_owned();
    }
    if let Some((_, rest)) = f.split_once("/rustc/") {
        // `<commit>/library/core/src/…`
        return rest.split_once('/').map_or(rest, |(_, r)| r).to_owned();
    }
    let absolute = f.starts_with('/') || f.chars().nth(1) == Some(':');
    if absolute {
        return f.rsplit('/').next().unwrap_or_default().to_owned();
    }
    f
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    #[test]
    fn source_files_lose_the_build_machines_folders() {
        assert_eq!(source_file("src/backup/restore.rs"), "src/backup/restore.rs");
        assert_eq!(
            source_file("/Users/someone/.cargo/registry/src/index.crates.io-1949cf8c6b5b557f/tokio-1.48.0/src/runtime/task.rs"),
            "tokio-1.48.0/src/runtime/task.rs"
        );
        assert_eq!(source_file(r"C:\Users\someone\.cargo\registry\src\index.crates.io-1949\serde-1.0.0\src\de.rs"), "serde-1.0.0/src/de.rs");
        assert_eq!(source_file("/rustc/abc123/library/core/src/option.rs"), "library/core/src/option.rs");
        assert_eq!(source_file("/home/someone/elsewhere/x.rs"), "x.rs");
        assert_eq!(source_file(r"D:\work\y.rs"), "y.rs");
    }

    #[test]
    fn written_read_and_forgotten_after_30_days() {
        let dir = std::env::temp_dir().join(format!("v117_crash_{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let c = Crash { at_ms: now_ms(), version: "1.17.0".into(), build: "abc".into(), location: "src/x.rs:1:2".into(), thread: "main".into() };
        write(&path(&dir), &c);
        assert!(crate::platform::is_private_file(&path(&dir)));
        assert_eq!(read(&dir), Some(c.clone()));
        write(&path(&dir), &Crash { at_ms: now_ms() - KEEP_MS - 1000, ..c });
        assert_eq!(read(&dir), None);
        assert!(!path(&dir).exists(), "an old one is deleted");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
