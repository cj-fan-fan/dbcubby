//! Putting a new version in place on macOS (1.18.0).
//!
//! The new app is unpacked in a folder of its own on the same disk, checked there, and then
//! exchanged with the old one in one step (`renamex_np` with `RENAME_SWAP`): there is a whole app
//! in 应用程序 at every moment. The old one lies in the work folder afterwards; the new version
//! removes it when it starts.
//!
//! No administrator password is ever asked for: what this account can't change is said before
//! anything is downloaded. The app is signed ad hoc (no developer account), so macOS' own check
//! says "unchanged since it was made", not who made it; that is what `verify.rs` is for.

use std::fs;
use std::io::{self, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::Duration;

use super::hold::{self, Hold};
use super::problem::{Place, Problem};
use super::state::Installer;
use super::verify::Release;
use crate::platform;

/// What the unpacked app, the old one next to it and some air take, by the package's size.
const SPACE: u64 = 5;

pub struct Mac {
    /// The app this process runs from.
    app: Option<PathBuf>,
    identifier: String,
    data: PathBuf,
    /// Where an app may be to be updated.
    folders: Vec<PathBuf>,
    work: Mutex<Option<Work>>,
}

/// What `prepare` made: the unpacked app, alone in its folder, which is this process's for now.
struct Work {
    app: PathBuf,
    _held: Hold,
}

/// In the data folder.
const FOLDER: &str = "update";
/// The work folder's name there, and next to the app when the data folder is on another disk;
/// eight hexadecimal digits follow.
const NAME: &str = "new-";
const NAME_BESIDE: &str = ".dbcubby-update-";
/// The same two, for an old app that couldn't be put back: the only whole copy there is. The user
/// is told where it is and may open it, so it isn't cleared up before a month has passed.
const KEPT: &str = "old-";
const KEPT_BESIDE: &str = ".dbcubby-old-";
const KEEP: Duration = Duration::from_secs(30 * 24 * 3600);

impl Mac {
    pub fn new(data: &Path, identifier: &str) -> Self {
        let app = std::env::current_exe().ok().and_then(|e| platform::paths::bundle_of(&e));
        let mut folders = vec![PathBuf::from("/Applications"), platform::home().join("Applications")];
        folders.extend(super::config::EXTRA_FOLDER.map(PathBuf::from));
        Self { app, identifier: identifier.to_owned(), data: data.to_owned(), folders, work: Mutex::new(None) }
    }

    #[cfg(test)]
    pub fn at(app: &Path, data: &Path, identifier: &str, folder: &Path) -> Self {
        Self { app: Some(app.to_owned()), identifier: identifier.to_owned(), data: data.to_owned(), folders: vec![folder.to_owned()], work: Mutex::new(None) }
    }

    #[cfg(test)]
    pub fn nowhere(data: &Path, identifier: &str) -> Self {
        Self { app: None, identifier: identifier.to_owned(), data: data.to_owned(), folders: Vec::new(), work: Mutex::new(None) }
    }

    fn place(&self) -> Result<&Path, Place> {
        let app = self.app.as_deref().ok_or(Place::NoBundle)?;
        if app.components().any(|c| c.as_os_str() == "AppTranslocation") {
            return Err(Place::Translocated);
        }
        if read_only(app) {
            return Err(Place::ReadOnly);
        }
        // Where it is, whatever links the path went through.
        let real = app.canonicalize().map_err(|_| Place::Elsewhere { at: app.to_owned() })?;
        if !self.folders.iter().filter_map(|f| f.canonicalize().ok()).any(|f| real.starts_with(f)) {
            return Err(Place::Elsewhere { at: app.to_owned() });
        }
        // Both change: the folder gets another entry, the app another parent.
        for p in [real.parent().unwrap_or(&real), &real] {
            if !writable(p) {
                return Err(Place::NoAccess { at: p.to_owned() });
            }
        }
        Ok(app)
    }

    /// A folder on the app's disk that only this user can enter.
    fn make_work(&self, app: &Path) -> io::Result<PathBuf> {
        let parent = app.parent().ok_or(io::ErrorKind::NotFound)?;
        let own = self.data.join(FOLDER);
        let name = |prefix: &str| format!("{prefix}{}", &uuid::Uuid::new_v4().simple().to_string()[..8]);
        let same_disk = fs::metadata(&self.data)?.dev() == fs::metadata(parent)?.dev();
        let dir = if same_disk {
            if crate::uninstall::is_link(&own) {
                return Err(io::Error::other(format!("{} is a link", own.display())));
            }
            own.join(name(NAME))
        } else {
            parent.join(name(NAME_BESIDE))
        };
        platform::create_private_dir(&dir)?;
        Ok(dir)
    }

    fn work(&self) -> std::sync::MutexGuard<'_, Option<Work>> {
        self.work.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Which app it is, and whether macOS finds it whole.
    fn check(&self, app: &Path, release: &Release) -> Result<(), Problem> {
        let is = |key: &str, want: &str| match platform::bundle_text_at(app, key) {
            Some(v) if v == want => Ok(()),
            v => Err(Problem::Contents { why: format!("{key} = {}, {want}", v.unwrap_or_default()) }),
        };
        is("CFBundleIdentifier", &self.identifier)?;
        is("CFBundleShortVersionString", &release.version.to_string())?;
        codesign(app).map_err(|why| Problem::CodeSign { why })
    }

    fn unpack(&self, release: &Release, package: &[u8], work: &Path) -> Result<PathBuf, Problem> {
        let failed = |why: String| Problem::Unpack { why };
        let mut tar = Command::new("/usr/bin/tar")
            .args(["-xzf", "-", "-C"])
            .arg(work)
            .env_clear()
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| failed(format!("tar: {e}")))?;
        // It may stop reading before the end; what it says about it comes below.
        let written = tar.stdin.take().map_or(Ok(()), |mut i| i.write_all(package));
        let out = tar.wait_with_output().map_err(|e| failed(e.to_string()))?;
        if !out.status.success() {
            return Err(failed(first_line(&out.stderr)));
        }
        written.map_err(|e| failed(e.to_string()))?;
        // One app and nothing next to it.
        let names: Vec<_> = fs::read_dir(work).map_err(|e| failed(e.to_string()))?.flatten().collect();
        let [one] = names.as_slice() else {
            return Err(Problem::Contents { why: format!("{} entries", names.len()) });
        };
        let app = one.path();
        if !fs::symlink_metadata(&app).is_ok_and(|m| m.is_dir()) || app.extension().is_none_or(|e| e != "app") {
            return Err(Problem::Contents { why: one.file_name().to_string_lossy().into_owned() });
        }
        self.check(&app, release)?;
        // On the disk before anything is exchanged: a power cut afterwards leaves a whole app.
        sync_all(&app).map_err(|e| failed(e.to_string()))?;
        Ok(app)
    }
}

impl Installer for Mac {
    fn blocked(&self, release: &Release) -> Option<Problem> {
        let app = match self.place() {
            Ok(a) => a,
            Err(p) => return Some(Problem::Place(p)),
        };
        let needs = release.size.saturating_mul(SPACE);
        let free = app.parent().and_then(platform::free_space)?;
        (free < needs).then_some(Problem::Space { needs, free })
    }

    fn prepare(&self, release: &Release, package: &[u8]) -> Result<(), Problem> {
        self.put_back();
        let app = self.place().map_err(Problem::Place)?;
        let failed = |e: io::Error| Problem::Unpack { why: e.to_string() };
        let (work, held) = hold::make_held(|| self.make_work(app)).map_err(failed)?;
        let r = self.unpack(release, package, &work).map(|app| Work { app, _held: held });
        if r.is_err() {
            let _ = fs::remove_dir_all(&work);
        }
        *self.work() = Some(r?);
        Ok(())
    }

    fn put_back(&self) {
        if let Some(folder) = self.work().take().as_ref().and_then(|w| w.app.parent()) {
            let _ = fs::remove_dir_all(folder);
        }
    }

    fn install(&self, release: &Release) -> Result<(), Problem> {
        self.install_opening(release, |app| open_after(std::process::id(), app))
    }

    fn clean(&self) {
        let own = self.data.join(FOLDER);
        if !crate::uninstall::is_link(&own) {
            self.remove_leftovers(&own, NAME, Duration::ZERO);
            self.remove_leftovers(&own, KEPT, KEEP);
            // The folder itself stays, even empty (2.0.0): another copy may be making a work folder
            // in it right now.
        }
        // Next to an app that could have been updated there, not in any folder it runs from.
        if let Some(parent) = self.place().ok().and_then(Path::parent) {
            self.remove_leftovers(parent, NAME_BESIDE, Duration::ZERO);
            self.remove_leftovers(parent, KEPT_BESIDE, KEEP);
        }
    }
}

impl Mac {
    /// `open`: gets the new version started once this process is gone.
    pub(super) fn install_opening(&self, release: &Release, open: impl Fn(&Path) -> io::Result<()>) -> Result<(), Problem> {
        let swap_failed = |e: io::Error| Problem::Swap { why: e.to_string() };
        let app = self.place().map_err(Problem::Place)?;
        let other = self.work().as_ref().map(|w| w.app.clone()).ok_or_else(|| Problem::Swap { why: "not prepared".into() })?;
        exchange(&other, app).map_err(swap_failed)?;
        // Finder and the Dock look at the time to see that it is another app now.
        let _ = fs::File::open(app).and_then(|f| f.set_modified(std::time::SystemTime::now()));
        let opened = self.check(app, release).and_then(|_| open(app).map_err(swap_failed));
        let Err(p) = opened else { return Ok(()) };
        let why = match &p {
            Problem::Swap { why } | Problem::CodeSign { why } | Problem::Contents { why } => why.clone(),
            p => p.text(),
        };
        Err(match exchange(&other, app) {
            Ok(()) => Problem::SwappedBack { why },
            Err(e) => Problem::Stuck { old: self.keep(other), why: format!("{why}; {e}") },
        })
    }

    /// The app that was here, under a name [`Installer::clean`] and [`Installer::put_back`] leave
    /// alone. Returns where it is now.
    fn keep(&self, old: PathBuf) -> PathBuf {
        // Whatever becomes of the renaming: this folder isn't to be put back any more.
        let _work = self.work().take();
        let to = || {
            let folder = old.parent()?;
            let name = folder.file_name()?.to_str()?;
            let kept = match name.strip_prefix(NAME) {
                Some(n) => format!("{KEPT}{n}"),
                None => format!("{KEPT_BESIDE}{}", name.strip_prefix(NAME_BESIDE)?),
            };
            let to = folder.with_file_name(kept);
            fs::rename(folder, &to).ok()?;
            // The month begins now.
            let _ = fs::File::open(&to).and_then(|f| f.set_modified(std::time::SystemTime::now()));
            Some(to.join(old.file_name()?))
        };
        to().unwrap_or(old)
    }

    /// Folders (no links) named `prefix` and eight hexadecimal digits, directly in `dir`, this
    /// user's, not changed for `age`. Not one that another DBCubby has in use, and not the one this
    /// app runs from: it would delete itself.
    fn remove_leftovers(&self, dir: &Path, prefix: &str, age: Duration) {
        // SAFETY: geteuid has no preconditions.
        let me = unsafe { libc::geteuid() };
        let here = self.app.as_deref().and_then(|a| a.canonicalize().ok());
        for e in fs::read_dir(dir).into_iter().flatten().flatten() {
            let name = e.file_name();
            let ours = name.to_str().and_then(|n| n.strip_prefix(prefix)).is_some_and(|r| r.len() == 8 && r.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')));
            let old = |m: &fs::Metadata| age.is_zero() || m.modified().ok().and_then(|t| t.elapsed().ok()).is_some_and(|t| t >= age);
            if !ours || !fs::symlink_metadata(e.path()).is_ok_and(|m| m.is_dir() && m.uid() == me && old(&m)) {
                continue;
            }
            let from_here = here.as_deref().zip(e.path().canonicalize().ok()).is_some_and(|(h, d)| h.starts_with(d));
            if !from_here && !hold::is_held(&e.path()) && !hold::being_made(&e.path()) {
                // (Links inside are removed, not followed.)
                let _ = fs::remove_dir_all(e.path());
            }
        }
    }

    /// As when this process ends.
    #[cfg(test)]
    pub fn end(&self) {
        *self.work() = None;
    }
}

fn c_path(p: &Path) -> io::Result<std::ffi::CString> {
    std::ffi::CString::new(p.as_os_str().as_bytes()).map_err(|_| io::ErrorKind::InvalidInput.into())
}

fn read_only(p: &Path) -> bool {
    let Ok(c) = c_path(p) else { return false };
    // SAFETY: statfs writes into `st` only.
    let mut st: libc::statfs = unsafe { std::mem::zeroed() };
    unsafe { libc::statfs(c.as_ptr(), &mut st) == 0 && st.f_flags & libc::MNT_RDONLY as u32 != 0 }
}

fn writable(p: &Path) -> bool {
    // SAFETY: a plain call with a NUL-terminated path.
    c_path(p).is_ok_and(|c| unsafe { libc::access(c.as_ptr(), libc::W_OK) } == 0)
}

/// `a` and `b` change places in one step. A disk that can't (not APFS): the one at `b` is moved
/// aside first and comes back when the other can't take its place.
fn exchange(a: &Path, b: &Path) -> io::Result<()> {
    let (ca, cb) = (c_path(a)?, c_path(b)?);
    // SAFETY: NUL-terminated paths.
    if unsafe { libc::renamex_np(ca.as_ptr(), cb.as_ptr(), libc::RENAME_SWAP) } == 0 {
        return Ok(());
    }
    let e = io::Error::last_os_error();
    if !matches!(e.raw_os_error(), Some(libc::ENOTSUP | libc::EINVAL)) {
        return Err(e);
    }
    exchange_in_steps(a, b)
}

pub(super) fn exchange_in_steps(a: &Path, b: &Path) -> io::Result<()> {
    let aside = a.with_extension("aside");
    fs::rename(b, &aside)?;
    if let Err(e) = fs::rename(a, b) {
        fs::rename(&aside, b)?;
        return Err(e);
    }
    fs::rename(&aside, a)
}

/// `codesign --verify --deep --strict`; what it says when it isn't content.
pub fn codesign(app: &Path) -> Result<(), String> {
    let out = Command::new("/usr/bin/codesign")
        .args(["--verify", "--deep", "--strict"])
        .arg(app)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("codesign: {e}"))?;
    if out.status.success() {
        Ok(())
    } else {
        // "<path>: a sealed resource is missing or invalid": the path says nothing here.
        let line = first_line(&out.stderr);
        Err(line.strip_prefix(&format!("{}: ", app.display())).map_or(line.clone(), str::to_owned))
    }
}

fn first_line(stderr: &[u8]) -> String {
    String::from_utf8_lossy(stderr).lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("?").chars().take(300).collect()
}

/// Every file below `dir` written to the disk.
fn sync_all(dir: &Path) -> io::Result<()> {
    for e in fs::read_dir(dir)? {
        let e = e?;
        let t = e.file_type()?;
        if t.is_dir() {
            sync_all(&e.path())?;
        } else if t.is_file() {
            fs::File::open(e.path())?.sync_all()?;
        }
    }
    platform::sync_dir(dir);
    Ok(())
}

/// Opens `app` once the process `pid` is gone, from a process that outlives this one. Not
/// before: macOS would only bring the running one forward.
fn open_after(pid: u32, app: &Path) -> io::Result<()> {
    const WAIT: &str = r#"i=0
while kill -0 "$1" 2>/dev/null && [ $i -lt 600 ]; do sleep 0.1; i=$((i+1)); done
exec /usr/bin/open "$2""#;
    Command::new("/bin/sh")
        .args(["-c", WAIT, "dbcubby-update"])
        .arg(pid.to_string())
        .arg(app)
        .current_dir("/")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
        .map(|_| ())
}
