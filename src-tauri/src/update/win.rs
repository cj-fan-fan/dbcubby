//! Putting a new version in place on Windows (1.18.0): the package is DBCubby's own installer,
//! which does it (`windows/hooks.nsh`), without a question, for this user, without the old
//! version's uninstaller. This side writes it down, starts it, and lets the app end only once the
//! installer has reported in: one that a virus scanner or a company's rules stopped never does,
//! and then the app stays open and says why (补 7).
//!
//! `/WAITFOR=<pid>` tells the installer who started it. It waits for that process to end, puts
//! the files in place, and opens the new version; when it can't, it leaves a word in `failed`
//! next to itself and opens the old one (补 8).

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use super::hold::{self, Hold};
use super::pending::{self, FAILED, FOLDER};
use super::problem::{Place, Problem};
use super::state::Installer;
use super::verify::Release;
use crate::platform;

/// The installer, what it unpacks, the new program next to the old one.
const SPACE: u64 = 6;
/// Followed by eight hexadecimal digits: one update's folder, below `FOLDER`.
const NAME: &str = "new-";
/// Written by the installer, next to itself.
const STARTED: &str = "started";
/// A virus scanner may look at a program it hasn't seen for half a minute before it runs.
const REPORT: Duration = Duration::from_secs(90);
/// Setup isn't left open longer than this with its files half in place.
const SETUP: Duration = Duration::from_secs(60 * 60);

pub struct Win {
    exe: Option<PathBuf>,
    data: PathBuf,
    product: String,
    setup: Mutex<Option<Setup>>,
}

/// What `prepare` made: the installer in its folder, which is this process's for now.
#[derive(Clone)]
struct Setup {
    path: PathBuf,
    package: Arc<Vec<u8>>,
    _held: Arc<Hold>,
}

fn is_ours(name: &str) -> bool {
    name.strip_prefix(NAME).is_some_and(|r| r.len() == 8 && r.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
}

/// `new-…` folders (no links) in `data`.
fn folders(data: &Path) -> Vec<PathBuf> {
    let own = data.join(FOLDER);
    if crate::uninstall::is_link(&own) {
        return Vec::new();
    }
    let all = fs::read_dir(&own).into_iter().flatten().flatten();
    all.filter(|e| e.file_name().to_str().is_some_and(is_ours) && fs::symlink_metadata(e.path()).is_ok_and(|m| m.is_dir())).map(|e| e.path()).collect()
}

/// What the installer left word of. None: it was stopped in the middle.
fn failure(data: &Path) -> Option<String> {
    let word = folders(data).iter().find_map(|d| platform::read_file(d.join(FAILED)).ok())?;
    let text = match String::from_utf8_lossy(&word).trim() {
        "open" => trs!(UPDATE_WIN_STILL_OPEN),
        "held" => trs!(UPDATE_WIN_HELD),
        "write" => trs!(UPDATE_WIN_WRITE),
        _ => trs!(UPDATE_WIN_ABORTED),
    };
    Some(text.into())
}

impl Win {
    pub fn new(data: &Path, product: &str) -> Self {
        Self { exe: std::env::current_exe().ok(), data: data.to_owned(), product: product.to_owned(), setup: Mutex::new(None) }
    }

    /// The folder DBCubby's installer put this program in; any other copy isn't its to change.
    fn place(&self) -> Result<&Path, Place> {
        let exe = self.exe.as_deref().ok_or(Place::NoBundle)?;
        let dir = exe.parent().ok_or(Place::NoBundle)?;
        let real = |p: &Path| p.canonicalize().ok();
        let installed = platform::installed_folder(&self.product).and_then(|p| real(&p));
        if installed.is_none() || installed != real(dir) || !dir.join("uninstall.exe").is_file() {
            return Err(Place::NotInstalled { at: dir.to_owned() });
        }
        Ok(dir)
    }

    fn setup(&self) -> std::sync::MutexGuard<'_, Option<Setup>> {
        self.setup.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn write(&self, release: &Release, package: &[u8], dir: &Path) -> Result<PathBuf, Problem> {
        let failed = |e: io::Error| Problem::Unpack { why: e.to_string() };
        let path = dir.join(format!("{}_{}_x64-setup.exe", self.product, release.version));
        let mut f = platform::create_private(&path).map_err(failed)?;
        f.write_all(package).and_then(|()| f.sync_all()).map_err(failed)?;
        drop(f);
        // A virus scanner may have taken it away, or part of it.
        is_still(&path, package)?;
        // Signed as this version; is it what it says itself?
        let want = [("ProductName", self.product.clone()), ("ProductVersion", release.version.to_string())];
        for (key, want) in want {
            let is = platform::version_text(&path, key).unwrap_or_default();
            if is != want {
                return Err(Problem::Contents { why: format!("{key} = {is}, {want}") });
            }
        }
        Ok(path)
    }
}

impl Installer for Win {
    fn blocked(&self, release: &Release) -> Option<Problem> {
        let dir = match self.place() {
            Ok(d) => d,
            Err(p) => return Some(Problem::Place(p)),
        };
        let needs = release.size.saturating_mul(SPACE);
        let free = [dir, &self.data].into_iter().filter_map(platform::free_space).min()?;
        (free < needs).then_some(Problem::Space { needs, free })
    }

    fn prepare(&self, release: &Release, package: &[u8]) -> Result<(), Problem> {
        self.put_back();
        self.place().map_err(Problem::Place)?;
        let own = self.data.join(FOLDER);
        if crate::uninstall::is_link(&own) {
            return Err(Problem::Unpack { why: format!("{} → …", own.display()) });
        }
        let failed = |e: io::Error| Problem::Unpack { why: e.to_string() };
        let make = || {
            let dir = own.join(format!("{NAME}{}", &uuid::Uuid::new_v4().simple().to_string()[..8]));
            platform::create_private_dir(&dir).map(|()| dir)
        };
        let (dir, held) = hold::make_held(make).map_err(failed)?;
        let r = self.write(release, package, &dir).map(|path| Setup { path, package: Arc::new(package.to_vec()), _held: Arc::new(held) });
        if r.is_err() {
            remove(&dir);
        }
        *self.setup() = Some(r?);
        Ok(())
    }

    fn put_back(&self) {
        // (Let go of before it is removed: Windows doesn't delete what is open.)
        if let Some(dir) = self.setup().take().and_then(|s| s.path.parent().map(Path::to_owned)) {
            remove(&dir);
        }
    }

    fn install(&self, release: &Release) -> Result<(), Problem> {
        self.place().map_err(Problem::Place)?;
        let Setup { path: setup, package, _held } = self.setup().clone().ok_or_else(|| Problem::Start { why: "not prepared".into() })?;
        let dir = setup.parent().unwrap_or(&self.data).to_owned();
        // It lay on the disk while the user was asked about unsaved work, for as long as that took.
        is_still(&setup, &package)?;
        let mut child = start(&setup, &["/P", "/UPDATE", "/R", &format!("/WAITFOR={}", std::process::id())]).map_err(|e| Problem::Start { why: start_text(&e) })?;
        // Until it says so itself.
        let began = Instant::now();
        loop {
            if let Ok(Some(status)) = child.try_wait() {
                return Err(Problem::Start { why: tr!(UPDATE_WIN_ENDED, code = status.code().unwrap_or(-1)) });
            }
            if dir.join(STARTED).exists() {
                break;
            }
            if began.elapsed() > REPORT {
                stop(&mut child);
                return Err(Problem::Start { why: trs!(UPDATE_WIN_SILENT).into() });
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        // (Without the mark an AI tool may open the old version again; that isn't worth staying.)
        if let Some(started) = platform::process_started(child.id()) {
            let folder = dir.file_name().unwrap_or_default().to_string_lossy().into_owned();
            let _ = pending::write(&self.data, &pending::Installing { to: release.version.to_string(), pid: child.id(), started, at: crate::store::history::now_ms(), folder });
        }
        Ok(())
    }

    fn last_failure(&self) -> Option<String> {
        failure(&self.data)
    }

    fn clean(&self) {
        // The installer may still be closing, or be waiting for an answer.
        if pending::under_way(&self.data, "").is_none() {
            for d in folders(&self.data).iter().filter(|d| !hold::is_held(d) && !hold::being_made(d)) {
                remove(d);
            }
            // The folder itself stays, even empty (2.0.0): another copy may be making a work folder
            // in it right now. Uninstalling with "delete my data" takes it along.
        }
        if let Ok(dir) = self.place() {
            tidy(dir, SETUP);
        }
    }
}

/// The program's folder: programs that ran while the new ones took their names (`hooks.nsh`), once
/// they ended, and new files that never took theirs because Setup was killed. Those only when they
/// have been there for longer than `setup`: it may be waiting for an answer.
fn tidy(dir: &Path, setup: Duration) {
    for e in fs::read_dir(dir).into_iter().flatten().flatten() {
        let (Some(name), Ok(m)) = (e.file_name().to_str().map(str::to_owned), e.metadata()) else { continue };
        let old = m.created().ok().and_then(|t| t.elapsed().ok()).is_some_and(|t| t >= setup);
        if m.is_file() && (is_aside(&name) || (is_new(&name) && old)) {
            let _ = fs::remove_file(e.path());
        }
    }
}

const PROGRAMS: [&str; 2] = ["db-client.exe", "WebView2Loader.dll"];

/// `db-client.exe.dbcubby-old-0a1b2c3d`. The owner's own `db-client.exe.old-20261221` isn't one: a
/// date is eight digits too.
fn is_aside(name: &str) -> bool {
    PROGRAMS
        .iter()
        .filter_map(|n| name.strip_prefix(n)?.strip_prefix(".dbcubby-old-"))
        .any(|r| r.len() == 8 && r.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// `db-client.exe.new`.
fn is_new(name: &str) -> bool {
    PROGRAMS.iter().any(|n| name.strip_prefix(n) == Some(".new"))
}

/// The file has what was checked, byte by byte.
fn is_still(path: &Path, package: &[u8]) -> Result<(), Problem> {
    let there = platform::read_file(path).map_err(|e| Problem::Unpack { why: e.to_string() })?;
    if there == package { Ok(()) } else { Err(Problem::Contents { why: "written ≠ read".into() }) }
}

/// Our installer and its notes, then the folder if that was all.
fn remove(dir: &Path) {
    for e in fs::read_dir(dir).into_iter().flatten().flatten() {
        let name = e.file_name();
        let ours = name.to_str().is_some_and(|n| n == STARTED || n == FAILED || n == hold::FILE || n.ends_with("_x64-setup.exe"));
        if ours && e.file_type().is_ok_and(|t| t.is_file()) {
            // A virus scanner may hold a new program for a moment.
            let _ = platform::remove_file(e.path());
        }
    }
    let _ = fs::remove_dir(dir);
}

/// Not before it has reported in: it hasn't touched anything yet, it only waits for this process.
fn stop(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

fn start(setup: &Path, args: &[&str]) -> io::Result<Child> {
    let go = |job: u32| {
        use std::os::windows::process::CommandExt;
        Command::new(setup).args(args).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).creation_flags(job).spawn()
    };
    // Out of the job of an AI tool that started this app in the background, so that the
    // installer doesn't end with it; some jobs don't allow that.
    match go(windows_sys::Win32::System::Threading::CREATE_BREAKAWAY_FROM_JOB) {
        Err(e) if e.raw_os_error() == Some(5) => go(0),
        r => r,
    }
}

/// What Windows says, and what it means when that is known.
fn start_text(e: &io::Error) -> String {
    let hint = match e.raw_os_error() {
        // ERROR_VIRUS_INFECTED, ERROR_VIRUS_DELETED; gone right after it was written.
        Some(225 | 226 | 2) => Some(trs!(UPDATE_WIN_SCANNER)),
        // ERROR_ACCESS_DISABLED_BY_POLICY, …_NO_SAFER_UI, ERROR_SYSTEM_INTEGRITY_POLICY_VIOLATION
        // (Smart App Control, a company's rules).
        Some(1260 | 786 | 4551) => Some(trs!(UPDATE_WIN_POLICY)),
        _ => None,
    };
    hint.map_or_else(|| e.to_string(), |h| format!("{h}\n{e}"))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    fn dir() -> PathBuf {
        let d = std::env::temp_dir().join(format!("v118_win_{}", uuid::Uuid::new_v4().simple()));
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn only_its_own_files_are_removed() {
        let d = dir();
        let one = d.join(FOLDER).join("new-0a1b2c3d");
        fs::create_dir_all(&one).unwrap();
        for f in ["DBCubby_1.19.0_x64-setup.exe", STARTED, FAILED, "mine.txt"] {
            fs::write(one.join(f), "held").unwrap();
        }
        let two = d.join(FOLDER).join("new-ffffffff");
        fs::create_dir_all(&two).unwrap();
        // (Not empty: an empty one may be one that is being made, `a_work_folder_being_made_is_left_alone`.)
        fs::write(two.join(STARTED), "").unwrap();
        let other = d.join(FOLDER).join("new-things");
        fs::create_dir_all(&other).unwrap();
        assert!(failure(&d).is_some());
        let w = Win { exe: None, data: d.clone(), product: "DBCubby".into(), setup: Mutex::new(None) };
        w.clean();
        assert!(!two.exists() && other.exists());
        assert_eq!(fs::read_dir(&one).unwrap().flatten().map(|e| e.file_name()).collect::<Vec<_>>(), ["mine.txt"]);
        fs::remove_dir_all(&d).unwrap();
    }

    /// Another DBCubby clears up just as this one has made its work folder and not yet made and
    /// locked the file in it (two steps): it leaves the folder alone. One left empty by a copy that
    /// ended right then goes the next time, once it is a minute old.
    #[test]
    fn a_work_folder_being_made_is_left_alone() {
        let d = dir();
        let one = d.join(FOLDER).join("new-0a1b2c3d");
        fs::create_dir_all(&one).unwrap();
        let w = Win { exe: None, data: d.clone(), product: "DBCubby".into(), setup: Mutex::new(None) };
        w.clean();
        assert!(one.exists());
        hold::tests::set_created(&one, std::time::SystemTime::now() - Duration::from_secs(120));
        w.clean();
        assert!(!one.exists());
        fs::remove_dir_all(&d).unwrap();
    }

    /// Another copy of DBCubby starts while the user is asked about unsaved work here.
    #[test]
    fn another_copy_leaves_a_prepared_one_alone() {
        let d = dir();
        let one = d.join(FOLDER).join("new-0a1b2c3d");
        fs::create_dir_all(&one).unwrap();
        let path = one.join("DBCubby_1.19.0_x64-setup.exe");
        fs::write(&path, "setup").unwrap();
        let win = |setup| Win { exe: None, data: d.clone(), product: "DBCubby".into(), setup: Mutex::new(setup) };
        let first = win(Some(Setup { path: path.clone(), package: Arc::new(b"setup".to_vec()), _held: Arc::new(Hold::on(&one).unwrap()) }));
        win(None).clean();
        assert!(path.exists());
        // Its own way back, and one that ended without it.
        first.put_back();
        assert!(!one.exists());
        fs::create_dir_all(&one).unwrap();
        fs::write(&path, "setup").unwrap();
        drop(Hold::on(&one).unwrap());
        win(None).clean();
        assert!(!one.exists());
        fs::remove_dir_all(&d).unwrap();
    }

    /// Looked at once more right before it is started.
    #[test]
    fn a_setup_that_was_changed_since_is_not_started() {
        let d = dir();
        let p = d.join("x_x64-setup.exe");
        fs::write(&p, b"as checked").unwrap();
        is_still(&p, b"as checked").unwrap();
        fs::write(&p, b"as checkeD").unwrap();
        assert_eq!(is_still(&p, b"as checked").unwrap_err().code(), "contents");
        fs::remove_file(&p).unwrap();
        assert_eq!(is_still(&p, b"as checked").unwrap_err().code(), "unpack");
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn names_of_programs_put_aside() {
        assert!(is_aside("db-client.exe.dbcubby-old-00ab12CD") && is_aside("WebView2Loader.dll.dbcubby-old-12345678"));
        for n in ["db-client.exe", "db-client.exe.dbcubby-old-", "db-client.exe.dbcubby-old-1234567x", "db-client.exe.dbcubby-old-mine", "db-client.exe.old-20261221", "db-client.exe.new", "x.dbcubby-old-12345678"] {
            assert!(!is_aside(n), "{n}");
        }
    }

    /// Setup was killed, or the disk was full: its new files go, once it can't be at work any more.
    #[test]
    fn the_programs_folder_is_tidied() {
        let d = dir();
        for n in ["db-client.exe", "uninstall.exe", "db-client.exe.dbcubby-old-0a1b2c3d", "db-client.exe.old-20261221", "db-client.exe.new", "WebView2Loader.dll.new", "mine.new"] {
            fs::write(d.join(n), "x").unwrap();
        }
        let left = || {
            let mut n: Vec<_> = fs::read_dir(&d).unwrap().flatten().map(|e| e.file_name().into_string().unwrap()).collect();
            n.sort();
            n
        };
        tidy(&d, SETUP);
        assert_eq!(left(), ["WebView2Loader.dll.new", "db-client.exe", "db-client.exe.new", "db-client.exe.old-20261221", "mine.new", "uninstall.exe"]);
        tidy(&d, Duration::ZERO);
        assert_eq!(left(), ["db-client.exe", "db-client.exe.old-20261221", "mine.new", "uninstall.exe"]);
        fs::remove_dir_all(&d).unwrap();
    }

    /// 补 7: what can't start is said with the system's words; nothing waits for it.
    #[test]
    fn a_program_that_does_not_start_is_said() {
        let d = dir();
        let p = d.join("x_x64-setup.exe");
        fs::write(&p, b"not a program").unwrap();
        let e = start(&p, &[]).unwrap_err();
        assert!(!start_text(&e).is_empty());
        assert!(start_text(&io::Error::from_raw_os_error(4551)).lines().count() > 1);
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn reads_a_programs_own_version() {
        let cmd = PathBuf::from(std::env::var_os("ComSpec").unwrap());
        assert!(platform::version_text(&cmd, "ProductVersion").is_some_and(|v| v.starts_with("10.")));
        assert_eq!(platform::version_text(&cmd, "Nothing"), None);
    }
}
