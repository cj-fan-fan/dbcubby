//! Windows: may somebody else on this PC change the app's data? Asked before any of it is read.
//!
//! On Windows every file of the app is as private as the folder around it. The folder is made
//! private when the app creates it, but one that was moved to another place (with a link left
//! behind) often isn't, and the app's folder says what happens: where passwords are sent
//! (`connections.json`), what runs by itself (`schedules.json`, `backups/own`), what the window
//! loads (`EBWebView`).
//!
//! - Every start looks at the folders the app knows ([`FOLDERS`]), at where they really are, and
//!   at the few files right in the data folder ([`top_files`]). Not at the files further in: that
//!   takes as long as there are backups.
//! - Somebody else can get in: all that is inside is closed to others, one by one. Links inside
//!   aren't followed, only named. The web view's caches go.
//! - The web view's folder, or one of the two in it that hold the page's own storage, is a link:
//!   only the link goes ([`web_view_links`]). What it leads to may have the owner's files beside
//!   the web view's, so nothing there is deleted or closed; the web view makes a new folder.
//! - Then nothing that reaches a database happens by itself until the owner has said on the page
//!   that the addresses and tasks are theirs; that it is still to be said is kept in [`FILE`].
//! - It can't be closed (a network drive, FAT, somebody else's folder): a system dialog, every
//!   time. Opened all the same, nothing happens by itself in that run.
//!
//! macOS gives every file its own mode: none of this runs there, only its tests.

#![deny(clippy::indexing_slicing, clippy::string_slice, clippy::unwrap_used, clippy::expect_used)]

use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::error::DbResult;
use crate::platform::{self, DirAccess};
use crate::uninstall::{delete_all, gone, is_link, link_at, links_in, remove_link, Link};

/// In the data folder while the owner hasn't answered. (`novice::detect` leaves it out.)
pub const FILE: &str = "folder_check.json";

const WEB_VIEW: &str = "EBWebView";
/// In it, around what the page stored.
const WEB_STORAGE: [&str; 2] = ["Default", "Local Storage"];

/// The app's folders inside the data folder: any of them may be a link of its own.
const FOLDERS: &[&str] = &[
    "backups", "backups/own", "backups/data", "backups/state", "backups/catalog", "agent", "ai", "schedules", "qa", "notes", "health",
    "schema_snapshots", "samples", WEB_VIEW,
];

/// Of [`FOLDERS`], the ones the app won't use when they are (or are inside) a link: the backups
/// (`backup::store::mkdir_private`) and the agent's (`agent::paths::ensure_private_dir`).
const UNUSED_THROUGH_LINK: &[&str] = &["backups", "agent"];

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum State {
    #[default]
    Ok,
    /// Closed to others now; the owner hasn't said that what is in it is theirs.
    Unconfirmed,
    /// Others can still change it, and the owner opened the app all the same.
    Open,
}

/// For the page.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct View {
    pub state: State,
    /// Where the app's data really is.
    pub folder: String,
    /// Links inside: what they lead to wasn't looked at.
    pub links: Vec<String>,
    /// Links the web view's files were behind: removed, and nothing where they led to.
    pub unlinked: Vec<Link>,
    /// `backups`, `agent` (or a folder in them) as links: the app reads and writes nothing
    /// through them, so there are no backups. Named at every start.
    pub unused: Vec<String>,
    /// Files right in the data folder that are links, each `link → where it leads`: read and
    /// written there, which wasn't looked at. Named at every start.
    pub linked_files: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct Note {
    version: u32,
    /// Everything inside was closed. False: the app ended in the middle, so again.
    done: bool,
    folder: String,
    links: Vec<String>,
    unlinked: Vec<Link>,
}

/// What the rest of the app asks before it does something by itself.
#[derive(Debug, Default)]
pub struct FolderGuard {
    view: Mutex<View>,
    file: PathBuf,
}

impl FolderGuard {
    fn lock(&self) -> MutexGuard<'_, View> {
        self.view.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn view(&self) -> View {
        self.lock().clone()
    }

    /// Nothing may reach a database without the owner doing it.
    pub fn held(&self) -> bool {
        self.lock().state != State::Ok
    }

    /// The owner looked at the addresses and tasks. An open folder stays as it is.
    pub fn confirm(&self) -> DbResult<()> {
        let mut v = self.lock();
        if v.state == State::Unconfirmed {
            if !gone(&self.file) {
                platform::remove_file(&self.file)?;
            }
            *v = View::default();
        }
        Ok(())
    }
}

/// How the system answers; replaced in tests.
pub struct System {
    pub access: fn(&Path) -> io::Result<DirAccess>,
    pub close: fn(&Path, bool) -> io::Result<()>,
    pub remote: fn(&Path) -> bool,
}

pub const SYSTEM: System = System { access: platform::dir_access, close: platform::close_to_others, remote: platform::is_remote };

/// Where a folder really is; `None`: there is no such folder.
fn real(p: &Path) -> Option<PathBuf> {
    if is_link(p) {
        return platform::canonicalize(p).ok().filter(|t| t.is_dir());
    }
    p.is_dir().then(|| p.to_owned())
}

/// The links to name at every start: the folders the app won't go through, and the files at the
/// top (see [`View`]). Each list in order.
fn named_links(dirs: &[PathBuf]) -> (Vec<String>, Vec<String>) {
    let (mut roots, mut unused, mut files): (Vec<PathBuf>, Vec<String>, Vec<String>) = Default::default();
    for d in dirs {
        let Some(root) = real(d) else { continue };
        if roots.contains(&root) {
            continue;
        }
        for f in FOLDERS.iter().filter(|f| UNUSED_THROUGH_LINK.iter().any(|u| *f == u || f.starts_with(&format!("{u}/")))) {
            let p: PathBuf = root.join(f).components().collect();
            if is_link(&p) {
                unused.push(p.display().to_string());
            }
        }
        let Ok(rd) = std::fs::read_dir(&root) else { continue };
        for e in rd.flatten() {
            let (p, name) = (e.path(), e.file_name());
            // (Folders among the known ones are followed and closed; other folders are named
            // with the links found inside.)
            if is_link(&p) && !p.is_dir() && !FOLDERS.iter().any(|f| name == *f) {
                // (Where it leads, for the owner to look at: see the banner.)
                files.push(format!("{} → {}", p.display(), link_at(&p).to.display()));
            }
        }
        roots.push(root);
    }
    unused.sort();
    files.sort();
    (unused, files)
}

/// Trees to close (the data folders and what links among the known folders lead to), and all
/// folders to look at.
fn places(dirs: &[PathBuf]) -> (Vec<PathBuf>, Vec<PathBuf>) {
    let (mut trees, mut all): (Vec<PathBuf>, Vec<PathBuf>) = (Vec::new(), Vec::new());
    for d in dirs {
        let Some(root) = real(d) else { continue };
        if trees.contains(&root) {
            continue;
        }
        trees.push(root.clone());
        all.push(root.clone());
        for f in FOLDERS {
            let p: PathBuf = root.join(f).components().collect();
            let Some(at) = real(&p) else { continue };
            // Never used through a link (the app refuses one): where it leads is somebody's
            // own folder, left as it is; the link is named with the others.
            if at != p && UNUSED_THROUGH_LINK.iter().any(|u| f == u || f.starts_with(&format!("{u}/"))) {
                continue;
            }
            // (Not where the web view's folder leads: that link goes instead.)
            if at != p && *f != WEB_VIEW && !trees.contains(&at) {
                trees.push(at.clone());
            }
            all.push(at);
        }
        all.extend(web_view_links(&root).iter().filter_map(|l| real(&l.at)));
        all.extend(top_files(&root));
    }
    (trees, all)
}

/// The files right in the data folder (`connections.json`, `schedules.json`, …), not links: one
/// moved back in from elsewhere keeps the permissions it had there. A few, so cheap.
fn top_files(root: &Path) -> Vec<PathBuf> {
    let Ok(rd) = std::fs::read_dir(root) else { return Vec::new() };
    rd.flatten().filter(|e| std::fs::symlink_metadata(e.path()).is_ok_and(|m| m.is_file())).map(|e| e.path()).collect()
}

/// The links among the web view's folder and the two in it, outermost first. What is behind one
/// of them isn't looked into for another.
fn web_view_links(root: &Path) -> Vec<Link> {
    let mut at = root.join(WEB_VIEW);
    for next in WEB_STORAGE {
        if is_link(&at) {
            break;
        }
        at.push(next);
    }
    if is_link(&at) { vec![link_at(&at)] } else { Vec::new() }
}

/// A whole drive, the home folder or something around it: others need to get in there, and
/// taking their access away breaks more than it protects.
fn too_wide(p: &Path) -> bool {
    let real_of = |p: PathBuf| platform::canonicalize(&p).unwrap_or(p);
    let p = &real_of(p.to_owned());
    p.parent().is_none() || [platform::home(), platform::app_support(), std::env::temp_dir()].into_iter().any(|h| real_of(h).starts_with(p))
}

impl System {
    fn is_closed(&self, p: &Path) -> bool {
        (self.access)(p).is_ok_and(|a| a.mine && a.private)
    }

    /// Closes `p` and everything in it; the folder first, so that nothing new gets in behind.
    fn close_tree(&self, p: &Path, left: &mut Vec<PathBuf>) {
        let m = match std::fs::symlink_metadata(p) {
            Ok(m) => m,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return,
            Err(_) => return left.push(p.to_owned()),
        };
        if m.file_type().is_symlink() {
            return;
        }
        if (self.close)(p, m.is_dir()).is_err() || !self.is_closed(p) {
            return left.push(p.to_owned());
        }
        if m.is_dir() {
            match std::fs::read_dir(p) {
                Ok(rd) => rd.for_each(|e| match e {
                    Ok(e) => self.close_tree(&e.path(), left),
                    Err(_) => left.push(p.to_owned()),
                }),
                Err(_) => left.push(p.to_owned()),
            }
        }
    }
}

/// The web view's files but what the page itself stored (`Local Storage`): somebody may have put
/// scripts there that the window would run. Only of folders that are none of them a link: those
/// are the web view's alone.
fn web_view_files(root: &Path) -> Vec<PathBuf> {
    let below = |d: &Path, keep: &str| -> Vec<PathBuf> {
        if !std::fs::symlink_metadata(d).is_ok_and(|m| m.is_dir()) {
            return Vec::new();
        }
        std::fs::read_dir(d).into_iter().flatten().flatten().filter(|e| e.file_name() != keep).map(|e| e.path()).collect()
    };
    let [default, storage] = WEB_STORAGE;
    let web = root.join(WEB_VIEW);
    if !web_view_links(root).is_empty() {
        return Vec::new();
    }
    let mut v = below(&web, default);
    v.extend(below(&web.join(default), storage));
    v
}

fn read_note(file: &Path) -> Option<Note> {
    if gone(file) {
        return None;
    }
    // Unreadable or damaged: it was there, so the question is still open.
    Some(std::fs::read(file).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default())
}

fn write_note(file: &Path, n: &Note) {
    if let Ok(b) = serde_json::to_vec_pretty(n) {
        if let Err(e) = crate::notes::store::write_atomic(file, &b) {
            eprintln!("db-client: {FILE}: {}", e.message);
        }
    }
}

/// Looks, closes, and asks where that isn't possible. `dirs`: the data folder first. `None`: the
/// owner chose not to open the app.
pub fn at_start(sys: &System, dirs: &[PathBuf], open_anyway: impl Fn(&[PathBuf]) -> bool) -> Option<FolderGuard> {
    let file = dirs.first().map(|d| d.join(FILE)).unwrap_or_default();
    let note = read_note(&file);
    let (trees, all) = places(dirs);
    let bad: Vec<PathBuf> = all.iter().filter(|p| !sys.is_closed(p)).cloned().collect();
    let folder = trees.first().map(|p| p.display().to_string()).unwrap_or_default();
    let (unused, linked_files) = named_links(dirs);
    let guard = |state, folder: String, links: Vec<String>, unlinked: Vec<Link>| {
        let links = links.into_iter().filter(|l| !unused.contains(l)).collect();
        let view = View { state, folder, links, unlinked, unused: unused.clone(), linked_files: linked_files.clone() };
        Some(FolderGuard { view: Mutex::new(view), file: file.clone() })
    };
    // Nothing was closed; the links are still to be looked at.
    let ok = || guard(if unused.is_empty() && linked_files.is_empty() { State::Ok } else { State::Unconfirmed }, String::new(), Vec::new(), Vec::new());
    // Links that went before the app ended in the middle: still to be said.
    let mut unlinked: Vec<Link> = note.iter().flat_map(|n| n.unlinked.clone()).collect();
    if bad.is_empty() {
        match note {
            None => return ok(),
            Some(n) if n.done => return guard(State::Unconfirmed, n.folder, n.links, n.unlinked),
            Some(_) => {}
        }
    }
    let empty = trees.iter().all(|t| std::fs::read_dir(t).is_ok_and(|mut d| d.next().is_none()));

    // Every part that isn't closed in the end.
    let mut left: Vec<PathBuf> = trees.iter().filter(|t| too_wide(t) || (sys.remote)(t)).cloned().collect();
    let mut links = Vec::new();
    if left.is_empty() {
        for t in &trees {
            // The folder itself first: from here on nobody else can take the note away.
            if (sys.close)(t, true).is_err() {
                left.push(t.clone());
            }
        }
        let web_links: Vec<Link> = trees.iter().flat_map(|t| web_view_links(t)).collect();
        unlinked.retain(|l| !web_links.iter().any(|w| w.at == l.at));
        unlinked.extend(web_links.iter().cloned());
        if !empty {
            write_note(&file, &Note { version: 1, done: false, folder: folder.clone(), links: Vec::new(), unlinked: unlinked.clone() });
        }
        for l in &web_links {
            if remove_link(&l.at).is_err() && !gone(&l.at) {
                left.push(l.at.clone());
            }
        }
        unlinked.retain(|l| !is_link(&l.at));
        for t in &trees {
            sys.close_tree(t, &mut left);
            links_in(t, &mut links);
        }
        let web: Vec<PathBuf> = trees.iter().flat_map(|t| web_view_files(t)).collect();
        left.extend(delete_all(&web, Duration::from_secs(10), || true).left);
        left.extend(places(dirs).1.into_iter().filter(|p| !sys.is_closed(p)));
    } else if !empty {
        write_note(&file, &Note { version: 1, done: false, folder: folder.clone(), links: Vec::new(), unlinked: unlinked.clone() });
    }
    if !left.is_empty() {
        // Outermost first; what is inside one of them needs no line of its own.
        left.sort();
        let mut outer: Vec<PathBuf> = Vec::new();
        for p in left {
            if !outer.iter().any(|o| p.starts_with(o)) {
                outer.push(p);
            }
        }
        let left = outer;
        return if open_anyway(&left) { guard(State::Open, folder, Vec::new(), unlinked) } else { None };
    }
    if empty {
        return ok();
    }
    // The known folders that are links were followed.
    let links: Vec<String> =
        links.into_iter().filter(|l| !trees.contains(&platform::canonicalize(&l.at).unwrap_or_default())).map(|l| l.at.display().to_string()).collect();
    write_note(&file, &Note { version: 1, done: true, folder: folder.clone(), links: links.clone(), unlinked: unlinked.clone() });
    guard(State::Unconfirmed, folder, links, unlinked)
}

/// The dialog for a folder that stays open to others. `false`, also when it can't be shown: quit.
pub fn ask(app: &str, left: &[PathBuf]) -> bool {
    let list = crate::uninstall::some_of(left.iter().map(|p| p.display().to_string()).collect());
    platform::warn_yes_no(app, &tr!(PLATFORM_FOLDER_OPEN_TO_OTHERS, app, list))
}

/// The web view's folders behind links, on both systems (junctions, symbolic links).
#[cfg(test)]
mod link_tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]
    use super::*;

    const HERE: System = System { access: platform::dir_access, close: platform::close_to_others, remote: |_| false };

    struct Tmp(PathBuf);
    impl Drop for Tmp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn put(p: PathBuf, text: &str) {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
    }

    #[cfg(unix)]
    fn link(to: &Path, at: &Path) {
        std::os::unix::fs::symlink(to, at).unwrap();
    }
    #[cfg(windows)]
    fn system(program: &str) -> std::process::Command {
        std::process::Command::new(PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join("System32").join(program))
    }
    #[cfg(windows)]
    fn link(to: &Path, at: &Path) {
        assert!(system("cmd.exe").args(["/c", "mklink", "/J"]).arg(at).arg(to).output().unwrap().status.success());
    }

    #[cfg(unix)]
    fn open_to_all(p: &Path) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o777)).unwrap();
    }
    #[cfg(windows)]
    fn open_to_all(p: &Path) {
        assert!(system("icacls.exe").arg(p).args(["/grant", "*S-1-1-0:(OI)(CI)F"]).output().unwrap().status.success());
    }

    /// Who may do what there.
    #[cfg(unix)]
    fn rights(p: &Path) -> String {
        use std::os::unix::fs::PermissionsExt;
        format!("{:o}", std::fs::metadata(p).unwrap().permissions().mode())
    }
    #[cfg(windows)]
    fn rights(p: &Path) -> String {
        String::from_utf8_lossy(&system("icacls.exe").arg(p).output().unwrap().stdout).into_owned()
    }

    fn all(p: &Path, out: &mut Vec<(PathBuf, Option<Vec<u8>>, String)>) {
        out.push((p.to_owned(), std::fs::read(p).ok(), rights(p)));
        if p.is_dir() {
            let mut v: Vec<PathBuf> = std::fs::read_dir(p).unwrap().map(|e| e.unwrap().path()).collect();
            v.sort();
            v.iter().for_each(|p| all(p, out));
        }
    }

    #[test]
    fn only_the_link_goes() {
        for (layer, inside) in [("", ["Cache/c", "Local State"]), ("Default", ["Cache/c", "Preferences"]), ("Default/Local Storage", ["leveldb/1", "Cache/c"])] {
            for own_open in [true, false] {
                let t = Tmp(platform::canonicalize(&std::env::temp_dir()).unwrap().join(format!("win_guard_{}", uuid::Uuid::new_v4().simple())));
                let (app, out) = (t.0.join("app"), t.0.join("out"));
                platform::create_private_dir(&app).unwrap();
                put(app.join("connections.json"), "[]");
                for f in ["my_notes.txt", "my_photos/a.jpg", "Default/mine", inside[0], inside[1]] {
                    put(out.join(f), f);
                }
                open_to_all(&out);
                let web: PathBuf = app.join(WEB_VIEW).join(layer).components().collect();
                put(web.parent().unwrap().join("own"), "x");
                link(&out, &web);
                if own_open {
                    open_to_all(&app);
                }
                let mut before = Vec::new();
                all(&out, &mut before);

                let g = at_start(&HERE, std::slice::from_ref(&app), |l| panic!("asked about {l:?}")).unwrap();
                let mut after = Vec::new();
                all(&out, &mut after);
                assert_eq!(after, before, "{layer}: outside nothing changes");
                assert!(gone(&web), "{layer}: the link is gone");
                assert!(app.join("connections.json").exists());
                let v = g.view();
                assert_eq!((v.state, v.links.len(), v.unlinked.len()), (State::Unconfirmed, 0, 1), "{layer}: {v:?}");
                assert_eq!((&v.unlinked[0].at, platform::canonicalize(&v.unlinked[0].to).unwrap()), (&web, platform::canonicalize(&out).unwrap()), "{layer}");
                // Said again until it is confirmed, and then everything is as it should be.
                assert_eq!(at_start(&HERE, std::slice::from_ref(&app), |_| false).unwrap().view(), v);
                g.confirm().unwrap();
                platform::create_private_dir(&web).unwrap();
                assert!(!at_start(&HERE, std::slice::from_ref(&app), |_| false).unwrap().held());
            }
        }
    }

    /// Nobody else can change what it leads to: it is the owner's own arrangement.
    #[test]
    fn a_link_to_a_private_folder_stays() {
        let t = Tmp(platform::canonicalize(&std::env::temp_dir()).unwrap().join(format!("win_guard_{}", uuid::Uuid::new_v4().simple())));
        let (app, out) = (t.0.join("app"), t.0.join("out"));
        platform::create_private_dir(&app).unwrap();
        platform::create_private_dir(&out).unwrap();
        put(out.join("Default/Cache/c"), "x");
        link(&out, &app.join(WEB_VIEW));
        assert!(!at_start(&HERE, std::slice::from_ref(&app), |_| false).unwrap().held());
        assert!(is_link(&app.join(WEB_VIEW)) && out.join("Default/Cache/c").exists());
    }

    /// The link can't be removed: asked about, and what it leads to stays as it is.
    #[cfg(unix)]
    #[test]
    fn a_link_that_stays_is_asked_about() {
        use std::os::unix::fs::PermissionsExt;
        let t = Tmp(std::env::temp_dir().canonicalize().unwrap().join(format!("win_guard_{}", uuid::Uuid::new_v4().simple())));
        let (app, out) = (t.0.join("app"), t.0.join("out"));
        platform::create_private_dir(&app.join(WEB_VIEW)).unwrap();
        put(out.join("mine"), "x");
        open_to_all(&out);
        link(&out, &app.join(WEB_VIEW).join("Default"));
        put(app.join("connections.json"), "[]");
        // Nothing can be removed from a folder that can't be written to.
        let mode = |m| std::fs::set_permissions(app.join(WEB_VIEW), std::fs::Permissions::from_mode(m)).unwrap();
        mode(0o500);
        let asked = std::cell::RefCell::new(Vec::new());
        let g = at_start(&HERE, std::slice::from_ref(&app), |l| { asked.borrow_mut().extend(l.to_vec()); false });
        mode(0o700);
        assert!(g.is_none());
        assert!(asked.borrow().contains(&app.join(WEB_VIEW).join("Default")), "{asked:?}");
        assert!(is_link(&app.join(WEB_VIEW).join("Default")) && out.join("mine").exists());
    }
}

#[cfg(all(test, unix))]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]
    use std::cell::RefCell;
    use std::os::unix::fs::{symlink, PermissionsExt};

    use super::*;

    const NEVER: fn(&[PathBuf]) -> bool = |l| panic!("asked about {l:?}");
    const HERE: System = System { access: platform::dir_access, close: platform::close_to_others, remote: |_| false };

    struct Tmp(PathBuf);
    impl Drop for Tmp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    /// `too_wide` looks at the temporary folder: its own folder is inside, not around it.
    fn tmp() -> Tmp {
        let d = std::env::temp_dir().canonicalize().unwrap().join(format!("win_guard_{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&d).unwrap();
        Tmp(d)
    }
    fn mode(p: &Path, m: u32) {
        std::fs::set_permissions(p, std::fs::Permissions::from_mode(m)).unwrap();
    }
    fn mode_of(p: &Path) -> u32 {
        std::fs::metadata(p).unwrap().permissions().mode() & 0o777
    }
    fn put(p: PathBuf) -> PathBuf {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, "x").unwrap();
        mode(&p, 0o666);
        p
    }
    /// A data folder moved to a place everybody may write in.
    fn moved(t: &Tmp) -> (PathBuf, PathBuf) {
        let (app, at) = (t.0.join("app"), t.0.join("moved"));
        for f in ["connections.json", "schedules.json", "backups/own/c.leftovers.json", "EBWebView/Default/Cache/x", "EBWebView/Default/Local Storage/leveldb/1", "EBWebView/Local State", "other/deep/f"] {
            put(at.join(f));
        }
        for d in ["", "backups", "backups/own", "EBWebView", "EBWebView/Default", "other", "other/deep"] {
            mode(&at.join(d), 0o777);
        }
        symlink(&at, &app).unwrap();
        (app, at)
    }

    #[test]
    fn a_folder_of_its_own_is_left_as_it_is() {
        let t = tmp();
        let app = t.0.join("app");
        assert!(!at_start(&HERE, std::slice::from_ref(&app), NEVER).unwrap().held(), "a first start");
        assert!(gone(&app), "nothing is made");
        platform::create_private_dir(&app).unwrap();
        let f = app.join("connections.json");
        std::fs::write(&f, "x").unwrap();
        mode(&f, 0o600);
        let deep = put(app.join("backups/own/x.json"));
        mode(&app.join("backups"), 0o700);
        mode(&app.join("backups/own"), 0o700);
        let g = at_start(&HERE, &[app.clone(), app.clone()], NEVER).unwrap();
        assert_eq!(g.view(), View::default());
        assert_eq!(mode_of(&deep), 0o666, "files below the top aren't looked at");
        assert!(gone(&app.join(FILE)));
    }

    /// The app never uses `backups` or `agent` through a link (it refuses one), so what
    /// such a link leads to is left as it is; the link is named.
    #[test]
    fn where_an_unused_link_leads_is_left_alone() {
        let t = tmp();
        let (app, at) = moved(&t);
        let family = t.0.join("family");
        let photo = put(family.join("album/p.txt"));
        mode(&family, 0o777);
        mode(&family.join("album"), 0o777);
        std::fs::remove_dir_all(at.join("backups")).unwrap();
        symlink(&family, at.join("backups")).unwrap();
        let elsewhere = t.0.join("elsewhere");
        put(elsewhere.join("x"));
        mode(&elsewhere, 0o777);
        symlink(&elsewhere, at.join("agent")).unwrap();
        let g = at_start(&HERE, std::slice::from_ref(&app), NEVER).unwrap();
        let v = g.view();
        assert_eq!(v.state, State::Unconfirmed);
        assert_eq!((mode_of(&family), mode_of(&family.join("album")), mode_of(&photo)), (0o777, 0o777, 0o666), "nothing of theirs changes");
        assert_eq!(mode_of(&elsewhere), 0o777);
        assert_eq!(v.unused, ["agent", "backups"].map(|l| at.join(l).display().to_string()), "named: {v:?}");
        assert!(!v.links.iter().any(|l| l.ends_with("backups") || l.ends_with("agent")), "once: {v:?}");
        assert_eq!(mode_of(&at.join("connections.json")) & 0o077, 0, "the rest is closed as before");
    }

    /// A file moved back in keeps its own permissions; the folder around it is fine.
    #[test]
    fn a_loose_file_at_the_top_is_closed_and_held() {
        let t = tmp();
        let app = t.0.join("app");
        platform::create_private_dir(&app).unwrap();
        let kept = app.join("settings.json");
        std::fs::write(&kept, "x").unwrap();
        mode(&kept, 0o600);
        let f = put(app.join("connections.json"));
        let g = at_start(&HERE, std::slice::from_ref(&app), NEVER).unwrap();
        assert!(g.held(), "somebody else may have changed where passwords go");
        assert_eq!(mode_of(&f) & 0o077, 0);
        assert_eq!(mode_of(&kept), 0o600);
        g.confirm().unwrap();
        assert!(!at_start(&HERE, std::slice::from_ref(&app), NEVER).unwrap().held());
        // A link at the top is named and asked about, not followed.
        let outside = put(t.0.join("outside.json"));
        symlink(&outside, app.join("schedules.json")).unwrap();
        let g = at_start(&HERE, std::slice::from_ref(&app), NEVER).unwrap();
        assert!(g.held(), "{:?}", g.view());
        assert_eq!(g.view().linked_files, [format!("{} → {}", app.join("schedules.json").display(), outside.display())]);
        assert_eq!(mode_of(&outside), 0o666);
    }

    /// Only `backups` or `agent` is a link (to a folder others may write
    /// in), all else is closed. The app goes through neither, and says so until the owner has
    /// looked: at every start while they are links.
    #[test]
    fn unused_links_alone_are_named_and_held() {
        let t = tmp();
        let app = t.0.join("app");
        platform::create_private_dir(&app).unwrap();
        let shared = t.0.join("shared");
        let theirs = put(shared.join("policy.json"));
        mode(&shared, 0o777);
        symlink(&shared, app.join("backups")).unwrap();
        symlink(&shared, app.join("agent")).unwrap();
        for _ in 0..2 {
            let g = at_start(&HERE, std::slice::from_ref(&app), NEVER).unwrap();
            let v = g.view();
            assert!(g.held(), "{v:?}");
            assert_eq!(v.unused, ["agent", "backups"].map(|l| app.join(l).display().to_string()));
            assert!(v.links.is_empty() && v.linked_files.is_empty(), "{v:?}");
            assert_eq!((mode_of(&shared), mode_of(&theirs)), (0o777, 0o666), "nothing of theirs changes");
            g.confirm().unwrap();
            assert!(!g.held());
        }
        std::fs::remove_file(app.join("backups")).unwrap();
        std::fs::remove_file(app.join("agent")).unwrap();
        assert!(!at_start(&HERE, std::slice::from_ref(&app), NEVER).unwrap().held());
    }

    #[test]
    fn a_moved_folder_is_closed_all_the_way_and_held_until_confirmed() {
        let t = tmp();
        let (app, at) = moved(&t);
        let outside = put(t.0.join("outside/f"));
        mode(outside.parent().unwrap(), 0o777);
        symlink(outside.parent().unwrap(), at.join("other/link")).unwrap();
        let g = at_start(&HERE, std::slice::from_ref(&app), NEVER).unwrap();
        assert!(g.held());
        let v = g.view();
        assert_eq!((v.state, v.folder.as_str()), (State::Unconfirmed, at.to_str().unwrap()));
        assert_eq!(v.links, [at.join("other/link").display().to_string()]);
        for f in ["", "connections.json", "backups/own/c.leftovers.json", "other/deep", "other/deep/f", "EBWebView/Default/Local Storage/leveldb/1"] {
            assert_eq!(mode_of(&at.join(f)) & 0o077, 0, "{f}");
        }
        assert_eq!((mode_of(&outside), mode_of(outside.parent().unwrap())), (0o666, 0o777), "behind a link nothing changes");
        assert!(gone(&at.join("EBWebView/Default/Cache")) && gone(&at.join("EBWebView/Local State")));

        // Quit without an answer: still held, and said again.
        let g = at_start(&HERE, std::slice::from_ref(&app), NEVER).unwrap();
        assert!(g.held());
        assert_eq!(g.view(), v);
        g.confirm().unwrap();
        assert!(!g.held());
        assert!(!at_start(&HERE, std::slice::from_ref(&app), NEVER).unwrap().held());
    }

    #[test]
    fn one_folder_moved_out_is_enough() {
        let t = tmp();
        let app = t.0.join("app");
        platform::create_private_dir(&app).unwrap();
        let f = put(app.join("connections.json"));
        let at = t.0.join("big-drive");
        let notes = put(at.join("n.json"));
        mode(&at, 0o777);
        symlink(&at, app.join("notes")).unwrap();
        let g = at_start(&HERE, std::slice::from_ref(&app), NEVER).unwrap();
        assert!(g.held() && g.view().links.is_empty());
        for p in [&at, &notes, &f] {
            assert_eq!(mode_of(p) & 0o077, 0);
        }
    }

    #[test]
    fn what_cant_be_closed_is_asked_about_every_time() {
        let t = tmp();
        let (app, at) = moved(&t);
        let fat = System { close: |_, _| Ok(()), ..HERE };
        let net = System { remote: |_| true, close: |_, _| panic!("not on a server"), ..HERE };
        for sys in [&fat, &net] {
            let asked = RefCell::new(Vec::new());
            assert!(at_start(sys, std::slice::from_ref(&app), |l| { asked.borrow_mut().extend(l.to_vec()); false }).is_none());
            assert_eq!(asked.borrow().as_slice(), std::slice::from_ref(&at));
            let g = at_start(sys, std::slice::from_ref(&app), |_| true).unwrap();
            assert_eq!(g.view().state, State::Open);
            g.confirm().unwrap();
            assert!(g.held(), "no answer makes it safe");
        }
        // It can be closed again (moved back): what was open meanwhile has to be looked at.
        assert_eq!(at_start(&HERE, std::slice::from_ref(&app), NEVER).unwrap().view().state, State::Unconfirmed);
    }

    #[test]
    fn ended_in_the_middle_it_begins_again() {
        let t = tmp();
        let (app, at) = moved(&t);
        mode(&at, 0o700);
        for d in ["backups", "backups/own", "EBWebView"] {
            mode(&at.join(d), 0o700);
        }
        write_note(&at.join(FILE), &Note::default());
        assert!(at_start(&HERE, std::slice::from_ref(&app), NEVER).unwrap().held());
        assert_eq!(mode_of(&at.join("other/deep/f")) & 0o077, 0);
    }

    #[test]
    fn an_empty_folder_is_closed_without_a_word() {
        let t = tmp();
        let (app, at) = (t.0.join("app"), t.0.join("at"));
        std::fs::create_dir(&at).unwrap();
        mode(&at, 0o777);
        symlink(&at, &app).unwrap();
        assert!(!at_start(&HERE, std::slice::from_ref(&app), NEVER).unwrap().held());
        assert_eq!(mode_of(&at), 0o700);
        assert!(std::fs::read_dir(&at).unwrap().next().is_none());
    }

    #[test]
    fn never_the_home_folder_or_a_drive() {
        assert!(too_wide(Path::new("/")) && too_wide(&platform::home()) && too_wide(platform::home().parent().unwrap()));
        assert!(!too_wide(&platform::home().join("x")));
    }
}
