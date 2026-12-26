//! The app was called "DB Client" up to 1.15.0 and is DBCubby since 1.15.1. Only the name (and
//! the icon) changed: bundle identifier, data directory, keychain item, executable name and file
//! formats are the same, so the two apps share everything — and must not run together. Every
//! store reads its file once and later writes all of it (`connections.json`, the keychain's one
//! item, `settings.json`…), so whichever app saves last drops what the other one added.
//!
//! - [`ask_until_alone`]: at launch, before any store is read, asks the owner to quit the other
//!   one first. (Versions before 1.15.1 don't look; the window then warns, [`RenamedView::running`].)
//! - [`view`] / [`dismiss`]: says once that the old app can be deleted. Never deletes it.
//! - `agent::registered`: the AI tools that still start the old path.

#![deny(clippy::indexing_slicing, clippy::string_slice, clippy::unwrap_used, clippy::expect_used)]

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::DbResult;

/// The name before 1.15.1. The only place it is written for the interface.
pub const OLD_NAME: &str = "DB Client";

/// `renamed.json` in the data directory: a file of its own, so 1.15.0 neither reads nor rewrites
/// it. Missing or unreadable: the note shows (again).
pub const FILE_NAME: &str = "renamed.json";
const MAX_FILE_BYTES: u64 = 64 * 1024;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct RenamedFile {
    pub version: u32,
    /// The note about the old app was closed.
    pub dismissed: bool,
}

/// `…/DB Client.app`, also the numbered copies Finder makes (`DB Client 2.app`).
pub fn is_old_bundle(bundle: &Path) -> bool {
    is_bundle_named(bundle, OLD_NAME)
}

/// `…/<name>.app` or `…/<name> 2.app`.
pub fn is_bundle_named(bundle: &Path, name: &str) -> bool {
    bundle
        .file_name()
        .and_then(|n| n.to_str())
        .and_then(|n| n.strip_suffix(".app"))
        .and_then(|n| n.strip_prefix(name))
        .is_some_and(|rest| rest.is_empty() || rest.strip_prefix(' ').is_some_and(|d| !d.is_empty() && d.bytes().all(|b| b.is_ascii_digit())))
}

/// The old app in /Applications and ~/Applications. `id_of` reads a bundle's identifier: another
/// program that happens to be called "DB Client" isn't ours. `own`: this app's bundle, in case
/// somebody named it back.
pub fn old_apps(folders: &[PathBuf], own: Option<&Path>, identifier: &str, id_of: impl Fn(&Path) -> Option<String>) -> Vec<PathBuf> {
    folders
        .iter()
        .map(|f| f.join(format!("{OLD_NAME}.app")))
        .filter(|p| p.is_dir() && own != Some(p.as_path()) && id_of(p).as_deref() == Some(identifier))
        .collect()
}

/// The app never had another name on Windows.
fn application_folders() -> Vec<PathBuf> {
    if crate::platform::WINDOWS {
        return Vec::new();
    }
    vec![PathBuf::from("/Applications"), crate::agent::paths::home().join("Applications")]
}

fn load(data_dir: &Path) -> RenamedFile {
    let path = data_dir.join(FILE_NAME);
    match std::fs::metadata(&path) {
        Ok(m) if m.len() <= MAX_FILE_BYTES => crate::platform::read_file(&path)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default(),
        _ => RenamedFile::default(),
    }
}

pub fn dismiss(data_dir: &Path) -> DbResult<()> {
    let file = RenamedFile { version: 1, dismissed: true };
    crate::notes::store::write_atomic(&data_dir.join(FILE_NAME), &serde_json::to_vec_pretty(&file)?)
}

/// What the window shows about the old app.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RenamedView {
    pub old_name: &'static str,
    /// The old app's places; empty when there is none or the note was closed.
    pub paths: Vec<String>,
    /// The AI tools whose configuration has the old app's path: they may stop working when it is
    /// deleted.
    pub tools: Vec<crate::agent::registered::Tool>,
    /// The old app is running next to this one.
    pub running: bool,
}

pub fn view(data_dir: &Path, identifier: &str) -> RenamedView {
    let mut out = RenamedView { old_name: OLD_NAME, running: old_is_running(identifier), ..Default::default() };
    if load(data_dir).dismissed {
        return out;
    }
    let exe = std::env::current_exe().unwrap_or_default();
    let own = crate::platform::paths::bundle_of(&exe);
    out.paths = old_apps(&application_folders(), own.as_deref(), identifier, bundle_id_at)
        .iter()
        .map(|p| p.display().to_string())
        .collect();
    if !out.paths.is_empty() {
        for r in crate::agent::clients::registered_now(&crate::agent::clients::Env::files_only()) {
            use crate::agent::registered::PathState::{Mentioned, OldApp};
            if matches!(r.state, OldApp | Mentioned) && !out.tools.contains(&r.tool) {
                out.tools.push(r.tool);
            }
        }
    }
    out
}

pub use crate::platform::bundle_id_at;

/// Bundles of the other running apps with this identifier (`None`: the place is unknown).
/// Development builds look at nobody: they have a data directory of their own, and the owner's
/// app is usually open next to them.
pub fn others(identifier: &str) -> Vec<Option<PathBuf>> {
    if cfg!(debug_assertions) {
        return Vec::new();
    }
    crate::platform::other_instances(identifier)
}

pub fn old_is_running(identifier: &str) -> bool {
    others(identifier).iter().flatten().any(|b| is_old_bundle(b))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Conflict {
    /// The app under its old name is open.
    Old,
    /// Another copy of this app is.
    Same,
}

/// `locked`: some process holds the app's lock (`agent/app.lock` since 1.7.0, `lock_paths`).
pub fn conflict(others: &[Option<PathBuf>], locked: bool) -> Option<Conflict> {
    if others.iter().flatten().any(|b| is_old_bundle(b)) {
        Some(Conflict::Old)
    } else if !others.is_empty() || locked {
        Some(Conflict::Same)
    } else {
        None
    }
}

/// Release builds, before anything in the data directory is read: while another copy is open,
/// asks to quit it first. `false`: this one should quit. Creates no file (a fresh install is
/// recognized by its empty data directory, `novice::detect`).
///
/// Windows: the other copy's window is shown instead, and this one quits; the question is for
/// one that doesn't answer.
pub fn ask_until_alone(identifier: &str, data_dir: &Path, app: &str) -> bool {
    let dir = crate::agent::paths::agent_dir(data_dir);
    until_alone(
        || crate::agent::shim::app_running(&dir) && crate::platform::show_running_copy(&dir, crate::agent::shim::BACKGROUND_FLAG),
        || conflict(&others(identifier), crate::agent::shim::app_running(&dir)),
        |kind| {
            let old = OLD_NAME;
            let (title, body) = match kind {
                Conflict::Old => (tr!(RENAMED_OLD_IS_OPEN, old), tr!(RENAMED_QUIT_OLD_FIRST, old, app)),
                // Windows: "isn't responding" only when it was asked to show its window and didn't
                // (1.17.0); one that couldn't be asked is only said to be open.
                Conflict::Same if crate::platform::running_copy_found(&dir) => (tr!(RENAMED_APP_IS_OPEN, app), tr!(RENAMED_OTHER_NOT_ANSWERING, app)),
                Conflict::Same => (tr!(RENAMED_APP_IS_OPEN, app), tr!(RENAMED_QUIT_OTHER_FIRST, app)),
            };
            // No answer possible (no window server): better not to open than to overwrite.
            crate::platform::alert(&title, &body, trs!(RENAMED_CONTINUE), &tr!(MENU_QUIT, name = app)) == Some(true)
        },
        std::time::Duration::from_secs(3),
    )
}

/// [`ask_until_alone`]'s order. `shown`: the other copy was asked to show its window and did.
/// `ask`: Retry (or Continue) was chosen. The other copy is asked again after each of them
/// (1.18.0): one that was stuck and answers by then shows its window, where it was still called
/// "not responding" before. `closing`: how long one that is quitting may take.
fn until_alone(shown: impl Fn() -> bool, now: impl Fn() -> Option<Conflict>, ask: impl Fn(Conflict) -> bool, closing: std::time::Duration) -> bool {
    loop {
        if shown() {
            return false;
        }
        // Quit and opened again at once: the earlier process may still be closing.
        let started = std::time::Instant::now();
        let kind = loop {
            let Some(kind) = now() else { return true };
            if started.elapsed() > closing {
                break kind;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        };
        if !ask(kind) {
            return false;
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]
    use super::*;

    fn tmp() -> PathBuf {
        let d = std::env::temp_dir().join(format!("n1151a_renamed_{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// 1.17.0's Windows walk, list 5: the copy that was open hung (suspended), the question came,
    /// it went on, Retry was clicked, and the same question said again that it isn't responding.
    #[test]
    fn retry_asks_the_other_copy_again() {
        use std::cell::Cell;
        let quick = std::time::Duration::from_millis(1);
        let (stuck, shows, asked) = (Cell::new(true), Cell::new(0), Cell::new(0));
        let alone = until_alone(
            || {
                shows.set(shows.get() + 1);
                !stuck.get()
            },
            || Some(Conflict::Same),
            |_| {
                asked.set(asked.get() + 1);
                stuck.set(false);
                asked.get() < 5
            },
            quick,
        );
        assert_eq!((alone, asked.get(), shows.get()), (false, 1, 2), "asked once; then its window shows and this one quits");
        // The other one quit: this one opens. Cancel: it doesn't.
        assert!(until_alone(|| false, || None, |_| unreachable!(), quick));
        assert!(!until_alone(|| false, || Some(Conflict::Old), |k| k != Conflict::Old, quick));
    }

    /// List 17: the buttons are named as everywhere else, with 「」, which also keep a button's
    /// name on one line.
    #[test]
    fn the_questions_name_buttons_as_elsewhere() {
        for (file, names) in [(include_str!("i18n/msg/win.rs"), ["RENAMED_QUIT_OTHER_FIRST", "RENAMED_OTHER_NOT_ANSWERING"].as_slice()), (include_str!("i18n/msg/renamed.rs"), ["RENAMED_QUIT_OLD_FIRST", "RENAMED_QUIT_OTHER_FIRST", "RENAMED_OTHER_NOT_ANSWERING"].as_slice())] {
            for n in names {
                let line = file.lines().find(|l| l.trim_start().starts_with(&format!("{n}:"))).unwrap();
                let chinese = line.split("\", \"").next().unwrap();
                assert!(!chinese.contains(['\u{201c}', '\u{201d}']) && chinese.contains('「'), "{line}");
            }
        }
    }

    #[test]
    fn old_bundle_names() {
        for yes in ["/Applications/DB Client.app", "/x/DB Client 2.app"] {
            assert!(is_old_bundle(Path::new(yes)), "{yes}");
        }
        for no in ["/Applications/DBCubby.app", "/Applications/DB Clients.app", "/Applications/DB Client Pro.app", "/Applications/DB Client", "/"] {
            assert!(!is_old_bundle(Path::new(no)), "{no}");
        }
    }

    #[test]
    fn finds_only_our_old_app() {
        let d = tmp();
        let (a, b) = (d.join("A"), d.join("B"));
        std::fs::create_dir_all(a.join("DB Client.app")).unwrap();
        std::fs::create_dir_all(b.join("DB Client.app")).unwrap();
        let both = [a.clone(), b.clone(), d.join("missing")];
        let ours = |_: &Path| Some("dev.x".to_owned());
        assert_eq!(old_apps(&both, None, "dev.x", ours).len(), 2);
        // This very app under the old name; somebody else's "DB Client".
        assert_eq!(old_apps(&both, Some(&a.join("DB Client.app")), "dev.x", ours), [b.join("DB Client.app")]);
        assert!(old_apps(&both, None, "dev.y", ours).is_empty());
        assert!(old_apps(&both, None, "dev.x", |_| None).is_empty());
        std::fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn closing_the_note_is_remembered() {
        let d = tmp();
        assert!(!load(&d).dismissed);
        dismiss(&d).unwrap();
        assert!(load(&d).dismissed);
        std::fs::write(d.join(FILE_NAME), "{damaged").unwrap();
        assert!(!load(&d).dismissed);
        std::fs::write(d.join(FILE_NAME), r#"{"version": 9, "dismissed": true, "more": [1]}"#).unwrap();
        assert!(load(&d).dismissed, "a later version's file");
        std::fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn who_else_is_open() {
        let old = Some(PathBuf::from("/Applications/DB Client.app"));
        let new = Some(PathBuf::from("/Applications/DBCubby.app"));
        assert_eq!(conflict(&[], false), None);
        // 0.1.0 – 1.6.0 hold no lock.
        assert_eq!(conflict(&[new.clone(), old.clone()], false), Some(Conflict::Old));
        assert_eq!(conflict(&[old], true), Some(Conflict::Old));
        assert_eq!(conflict(&[new], true), Some(Conflict::Same));
        assert_eq!(conflict(&[None], false), Some(Conflict::Same));
        assert_eq!(conflict(&[], true), Some(Conflict::Same));
    }

    /// Why two copies must not run together: each keeps the list it read at its start and
    /// writes all of it.
    #[tokio::test]
    async fn two_copies_overwrite_each_other() {
        let d = tmp();
        let make = |name: &str| -> crate::store::config::ConnectionConfig {
            serde_json::from_value(serde_json::json!({"id": "", "name": name, "kind": "sqlite", "filePath": "/tmp/n1151a"})).unwrap()
        };
        let one = crate::store::config::ConfigStore::load(&d).unwrap();
        let two = crate::store::config::ConfigStore::load(&d).unwrap();
        one.upsert(make("n1151a_one")).await.unwrap();
        two.upsert(make("n1151a_two")).await.unwrap();
        let left: Vec<String> = crate::store::config::ConfigStore::load(&d).unwrap().list().await.into_iter().map(|c| c.name).collect();
        assert_eq!(left, ["n1151a_two"], "if this ever keeps both, the question at launch can go");
        std::fs::remove_dir_all(d).unwrap();
    }
}
