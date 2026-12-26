//! `db-client --uninstall-delete-data [--quiet]`, Windows only: what the uninstaller runs after
//! the owner chose to delete the data too (`windows/hooks.nsh`). NSIS's own `RmDir /r` walks
//! through links and empties the folders they lead to.
//!
//! - It deletes the app's two fixed folders and takes no path.
//! - A link (junction, symbolic link, mounted folder) is removed and what it leads to stays,
//!   also when the data folder itself is one. A cloud placeholder is no link: the standard
//!   library goes by the tag's name-surrogate bit.
//! - What can't be deleted doesn't stop the rest. At the end a message says which links went and
//!   what is left, and where.
//! - The key of the password file goes only once that file is gone.
//!
//! The deleting itself is tested on macOS too.

#![deny(clippy::indexing_slicing, clippy::string_slice, clippy::unwrap_used, clippy::expect_used)]

use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// A link that was inside (or was) the folder, and what it leads to.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Link {
    #[serde(serialize_with = "as_shown")]
    pub at: PathBuf,
    #[serde(serialize_with = "as_shown")]
    pub to: PathBuf,
}

/// A name that isn't text is shown, not an error.
fn as_shown<S: serde::Serializer>(p: &Path, s: S) -> Result<S::Ok, S::Error> {
    s.collect_str(&p.display())
}

#[derive(Debug, Default)]
pub struct Outcome {
    /// Removed; what they lead to wasn't touched.
    pub links: Vec<Link>,
    /// Still there: files, links, and folders that couldn't be read or removed.
    pub left: Vec<PathBuf>,
}

fn not_found(e: &io::Error) -> bool {
    e.kind() == io::ErrorKind::NotFound
}

/// Nothing is there. Any other answer (no access, the drive doesn't answer) is not "gone".
pub(crate) fn gone(p: &Path) -> bool {
    std::fs::symlink_metadata(p).is_err_and(|e| not_found(&e))
}

pub(crate) fn is_link(p: &Path) -> bool {
    std::fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_symlink())
}

pub(crate) fn link_at(p: &Path) -> Link {
    let to = std::fs::read_link(p).unwrap_or_default();
    Link { at: p.to_owned(), to: crate::platform::paths::strip_verbatim(&to.to_string_lossy()).into() }
}

/// Every link in `root`, itself included; none is followed.
pub(crate) fn links_in(root: &Path, out: &mut Vec<Link>) {
    let Ok(m) = std::fs::symlink_metadata(root) else { return };
    if m.file_type().is_symlink() {
        out.push(link_at(root));
    } else if m.is_dir() {
        for e in std::fs::read_dir(root).into_iter().flatten().flatten() {
            links_in(&e.path(), out);
        }
    }
}

/// A link to a folder is removed like a folder, one to a file like a file.
pub(crate) fn remove_link(p: &Path) -> io::Result<()> {
    std::fs::remove_file(p).or_else(|e| std::fs::remove_dir(p).map_err(|_| e))
}

/// The read-only mark keeps Windows from deleting. Never called for a link.
fn writable(p: &Path) {
    #[cfg(windows)]
    if let Ok(m) = std::fs::metadata(p) {
        let mut perms = m.permissions();
        #[allow(clippy::permissions_set_readonly_false)]
        perms.set_readonly(false);
        let _ = std::fs::set_permissions(p, perms);
    }
    #[cfg(not(windows))]
    let _ = p;
}

/// Deletes all it can of `p`; the rest goes into `left`.
fn delete(p: &Path, left: &mut Vec<PathBuf>) {
    let m = match std::fs::symlink_metadata(p) {
        Ok(m) => m,
        Err(e) if not_found(&e) => return,
        Err(_) => return left.push(p.to_owned()),
    };
    if m.file_type().is_symlink() {
        if remove_link(p).is_err() && !gone(p) {
            left.push(p.to_owned());
        }
        return;
    }
    if !m.is_dir() {
        if std::fs::remove_file(p).is_err() {
            writable(p);
            if std::fs::remove_file(p).is_err() && !gone(p) {
                left.push(p.to_owned());
            }
        }
        return;
    }
    // The standard library's way holds on to each folder while it works, so that nobody can put
    // a link in its place meanwhile. It stops at the first thing it can't delete; only then is
    // what is inside taken one by one.
    if std::fs::remove_dir_all(p).is_ok() {
        return;
    }
    let before = left.len();
    match std::fs::read_dir(p) {
        Ok(entries) => {
            for e in entries {
                match e {
                    Ok(e) => delete(&e.path(), left),
                    Err(_) => break,
                }
            }
        }
        Err(e) if not_found(&e) => return,
        Err(_) => return left.push(p.to_owned()),
    }
    if std::fs::remove_dir(p).is_err() {
        writable(p);
        if std::fs::remove_dir(p).is_err() && !gone(p) && left.len() == before {
            left.push(p.to_owned());
        }
    }
}

/// Deletes `roots`. The web view's processes end a few seconds after the app, so what is left is
/// tried again for `patience`, while `go_on` agrees.
pub fn delete_all(roots: &[PathBuf], patience: Duration, mut go_on: impl FnMut() -> bool) -> Outcome {
    let mut out = Outcome::default();
    for r in roots {
        links_in(r, &mut out.links);
    }
    let started = Instant::now();
    loop {
        out.left.clear();
        for r in roots {
            delete(r, &mut out.left);
        }
        if out.left.is_empty() || started.elapsed() >= patience || !go_on() {
            break;
        }
        std::thread::sleep(Duration::from_millis(300));
    }
    out.links.retain(|l| gone(&l.at));
    out
}

/// Where the password file really is, asked before anything is deleted: it may be behind a link,
/// and then it stays. `None`: a link leads nowhere at the moment (a drive that isn't connected),
/// so nobody knows.
pub fn really_at(dir: &Path, name: &str) -> Option<PathBuf> {
    let dir = if is_link(dir) { std::fs::canonicalize(dir).ok()? } else { dir.to_owned() };
    let file = dir.join(name);
    if is_link(&file) {
        return std::fs::canonicalize(&file).ok();
    }
    Some(file)
}

/// Whether its key may go: only when the password file is certainly gone.
pub fn key_may_go(password_file: Option<&Path>) -> bool {
    password_file.is_some_and(gone)
}

/// How many places a message names; a message box grows past the screen otherwise.
const SHOWN: usize = 8;

pub(crate) fn some_of(mut lines: Vec<String>) -> String {
    let more = lines.len().saturating_sub(SHOWN);
    lines.truncate(SHOWN);
    if more > 0 {
        lines.push(tr!(PLATFORM_UNINSTALL_MORE, n = more));
    }
    lines.join("\n")
}

/// What to tell the owner; `None` when everything went and nothing is elsewhere.
pub fn report(out: &Outcome, key_gone: bool, key_name: &str) -> Option<String> {
    let mut parts = Vec::new();
    if !out.links.is_empty() {
        let list = some_of(out.links.iter().map(|l| format!("{}\n    → {}", l.at.display(), l.to.display())).collect());
        parts.push(tr!(PLATFORM_UNINSTALL_LINKS, list));
    }
    if !out.left.is_empty() {
        let list = some_of(out.left.iter().map(|p| p.display().to_string()).collect());
        parts.push(tr!(PLATFORM_UNINSTALL_LEFT, list));
    }
    if parts.is_empty() {
        return None;
    }
    parts.push(if key_gone { trs!(PLATFORM_UNINSTALL_KEY_GONE).to_owned() } else { tr!(PLATFORM_UNINSTALL_KEY_KEPT, key = key_name) });
    Some(parts.join("\n\n"))
}

#[cfg(windows)]
pub use entry::{requested, run};

#[cfg(windows)]
mod entry {
    use super::*;
    use crate::agent::{paths, shim};
    use crate::platform;

    const FLAG: &str = "--uninstall-delete-data";
    const QUIET: &str = "--quiet";

    pub fn requested() -> bool {
        std::env::args_os().nth(1).is_some_and(|a| a == FLAG)
    }

    /// The exit code: 0 all gone, 1 something is left (said already, unless quiet), 2 nothing was
    /// done. `hooks.nsh` takes any other for "it didn't work" and says so itself.
    pub fn run() -> i32 {
        let more: Vec<_> = std::env::args_os().skip(2).collect();
        let quiet = more.first().is_some_and(|a| a == QUIET);
        if more.len() > usize::from(quiet) {
            return 2;
        }
        let id = paths::identifier();
        let data = crate::startup_data_dir(&id);
        crate::i18n::init(&data);
        let app = paths::product_name();
        let agent = paths::agent_dir(&data);
        if shim::app_running(&agent) {
            if !quiet {
                platform::notice(&app, &tr!(PLATFORM_UNINSTALL_APP_OPEN, app, dir = data.display()));
            }
            return 2;
        }
        // Keeps the app from starting in the middle. A data folder that is a link is left as it
        // is, without even a lock file.
        let mut lock = if data.is_dir() && !is_link(&data) { shim::hold_app_lock(&agent) } else { None };
        let mut roots = vec![data.clone()];
        // The app keeps nothing there (the folder isn't copied to other PCs), Tauri's uninstaller
        // deletes it all the same.
        if !cfg!(debug_assertions) {
            roots.push(platform::roaming_app_support().join(&id));
        }
        let passwords = really_at(&data, crate::store::vault::FILE_NAME);
        let out = delete_all(&roots, Duration::from_secs(10), || {
            drop(lock.take());
            !shim::app_running(&agent)
        });
        let key = crate::store::secrets::master_key_name(&id);
        let key_gone = key_may_go(passwords.as_deref());
        // Development builds have no key of their own.
        if key_gone && !cfg!(debug_assertions) {
            let _ = platform::CredentialKey::new(key.clone()).delete();
        }
        if !quiet {
            if let Some(text) = report(&out, key_gone, &key) {
                platform::notice(&app, &text);
            }
        }
        i32::from(!out.left.is_empty())
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]
    use super::*;

    struct Tmp(PathBuf);
    impl Drop for Tmp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    fn tmp() -> Tmp {
        let d = std::env::temp_dir().join(format!("win_uninstall_{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&d).unwrap();
        Tmp(d)
    }

    fn put(p: PathBuf) -> PathBuf {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, "x").unwrap();
        p
    }

    /// A junction on Windows (symbolic links need a right there).
    fn link_dir(to: &Path, at: &Path) {
        let at: PathBuf = at.components().collect();
        #[cfg(unix)]
        std::os::unix::fs::symlink(to, &at).unwrap();
        #[cfg(windows)]
        assert!(std::process::Command::new("cmd").args(["/c", "mklink", "/J"]).arg(&at).arg(to).status().unwrap().success());
    }

    /// False where the user may not make symbolic links.
    fn link_file(to: &Path, at: &Path) -> bool {
        #[cfg(unix)]
        return std::os::unix::fs::symlink(to, at).is_ok();
        #[cfg(windows)]
        std::os::windows::fs::symlink_file(to, at).is_ok()
    }

    fn all(root: &Path) -> Outcome {
        delete_all(&[root.to_owned()], Duration::ZERO, || true)
    }

    /// Can't be deleted: on Windows somebody has it open, here its folder may not be changed.
    #[cfg(windows)]
    fn hold(p: &Path) -> std::fs::File {
        use std::os::windows::fs::OpenOptionsExt;
        std::fs::OpenOptions::new().read(true).share_mode(0).open(p).unwrap()
    }
    #[cfg(unix)]
    fn hold(p: &Path) -> Held {
        let h = Held(p.parent().unwrap().to_owned());
        h.mode(0o555);
        h
    }
    #[cfg(unix)]
    struct Held(PathBuf);
    #[cfg(unix)]
    impl Held {
        fn mode(&self, m: u32) {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(m));
        }
    }
    #[cfg(unix)]
    impl Drop for Held {
        fn drop(&mut self) {
            self.mode(0o755);
        }
    }

    #[test]
    fn what_links_lead_to_stays() {
        let t = tmp();
        let (root, out) = (t.0.join("app"), t.0.join("outside"));
        let precious = put(out.join("a/precious.txt"));
        let single = put(out.join("b/single.txt"));
        put(root.join("connections.json"));
        put(root.join("backups/own/x"));
        link_dir(&out.join("a"), &root.join("backups/data"));
        let files = link_file(&single, &root.join("settings.json"));
        let r = all(&root);
        assert!(gone(&root) && r.left.is_empty(), "{r:?}");
        assert!(precious.is_file() && single.is_file());
        assert_eq!(r.links.len(), if files { 2 } else { 1 });
        let l = r.links.iter().find(|l| l.at.ends_with("data")).unwrap();
        assert_eq!(l.to, out.join("a"));
    }

    /// Updating leaves the update folder in the data folder, even empty (2.0.0): it goes with the rest.
    #[test]
    fn an_empty_update_folder_goes_too() {
        let t = tmp();
        let root = t.0.join("app");
        put(root.join("connections.json"));
        std::fs::create_dir_all(root.join("update")).unwrap();
        let r = all(&root);
        assert!(gone(&root) && r.left.is_empty(), "{r:?}");
    }

    #[test]
    fn a_data_folder_that_is_a_link_only_loses_the_link() {
        let t = tmp();
        let (root, out) = (t.0.join("app"), t.0.join("moved"));
        put(out.join("connections.json"));
        put(out.join("mine.txt"));
        link_dir(&out, &root);
        let r = all(&root);
        assert!(gone(&root) && r.left.is_empty());
        assert!(out.join("connections.json").is_file() && out.join("mine.txt").is_file());
        assert_eq!(r.links, [Link { at: root, to: out }]);
    }

    #[test]
    fn the_rest_goes_when_one_file_cant() {
        let t = tmp();
        let root = t.0.join("app");
        let held = put(root.join("backups/data/held.zst"));
        let others = [put(root.join("backups/state/a")), put(root.join("a.json")), put(root.join("z/z.json"))];
        let _hold = hold(&held);
        let r = all(&root);
        assert_eq!(r.left, [held]);
        assert!(others.iter().all(|p| gone(p)));
    }

    #[test]
    fn tries_again_for_a_while() {
        let t = tmp();
        let root = t.0.join("app");
        let held = put(root.join("EBWebView/lock"));
        let mut hold = Some(hold(&held));
        let mut asked = 0;
        let r = delete_all(std::slice::from_ref(&root), Duration::from_secs(20), || {
            asked += 1;
            hold.take();
            true
        });
        assert!(r.left.is_empty() && gone(&root) && asked == 1, "{r:?} {asked}");
    }

    #[test]
    fn stops_trying_when_the_app_opens() {
        let t = tmp();
        let root = t.0.join("app");
        let held = put(root.join("sub/held"));
        let _hold = hold(&held);
        let started = Instant::now();
        let r = delete_all(&[root], Duration::from_secs(60), || false);
        assert!(r.left == [held] && started.elapsed() < Duration::from_secs(20));
    }

    #[test]
    fn read_only_and_long_paths_go_and_neighbours_stay() {
        let t = tmp();
        let root = t.0.join("dev.dbclient.desktop");
        let neighbour = put(t.0.join("dev.dbclient.desktop.other/a"));
        let ro = put(root.join("ro/a"));
        let mut p = std::fs::metadata(&ro).unwrap().permissions();
        p.set_readonly(true);
        std::fs::set_permissions(&ro, p).unwrap();
        let mut long = root.clone();
        for _ in 0..12 {
            long.push("一二三四五六七八九十".repeat(2));
        }
        put(long.join("a"));
        // A held file makes it take everything one by one; read-only and long ones as well.
        let held = put(root.join("sub/held"));
        let _hold = hold(&held);
        assert_eq!(all(&root).left, [held]);
        assert!(gone(&ro) && gone(&long));
        assert!(neighbour.is_file());
        let again = tmp();
        let root = again.0.join("app");
        put(root.join("sub").join("九".repeat(60)).join("x".repeat(200)).join("a"));
        assert!(all(&root).left.is_empty() && gone(&root));
        assert!(all(&root).left.is_empty(), "nothing there is fine");
    }

    /// Deletes the folder and says whether the key may go then.
    fn key_after(root: &Path) -> bool {
        let file = really_at(root, "secrets.dbcs");
        all(root);
        key_may_go(file.as_deref())
    }

    #[test]
    fn the_key_stays_as_long_as_the_password_file() {
        let t = tmp();
        let plain = t.0.join("plain");
        put(plain.join("secrets.dbcs"));
        assert!(key_after(&plain));
        assert!(key_after(&t.0.join("never")));

        let held = t.0.join("held");
        let f = put(held.join("sub/../secrets.dbcs"));
        let _hold = hold(&f);
        assert!(!key_after(&held));

        // The folder is elsewhere, with the file in it and without.
        for (name, file) in [("with", true), ("without", false)] {
            let (root, out) = (t.0.join(name), t.0.join(format!("{name}-out")));
            put(out.join("x"));
            if file {
                put(out.join("secrets.dbcs"));
            }
            link_dir(&out, &root);
            assert_eq!(key_after(&root), !file);
            assert!(gone(&root));
        }

        // It leads to a place that isn't there now.
        let (root, out) = (t.0.join("unplugged"), t.0.join("drive"));
        std::fs::create_dir(&out).unwrap();
        link_dir(&out, &root);
        std::fs::remove_dir(&out).unwrap();
        assert!(!key_after(&root) && gone(&root));
    }

    #[test]
    fn the_message_names_what_stays_and_where() {
        assert!(report(&Outcome::default(), true, "K").is_none());
        let link = |i: usize| Link { at: format!("/app/l{i}").into(), to: format!("/out/{i}").into() };
        let out = Outcome { links: vec![link(1)], left: (0..20).map(|i| format!("/app/f{i}").into()).collect() };
        let text = report(&out, false, "the key").unwrap();
        assert!(text.contains("/app/l1") && text.contains("/out/1") && text.contains("/app/f7") && !text.contains("/app/f8"));
        assert!(text.contains("12") && text.contains("the key"));
        assert!(!report(&out, true, "the key").unwrap().contains("the key"));
    }
}
