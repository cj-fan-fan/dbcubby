//! A prepared update belongs to the DBCubby that prepared it, for as long as that one runs
//! (1.18.0). Another copy that starts meanwhile, with the same data folder, clears up what updates
//! left behind and must not take this for a leftover. The system lets go of the lock when the
//! process ends, however it ends, so nothing stays because of it.

use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use crate::platform;

/// Windows: a folder can't be locked there, so a file in it is.
#[cfg(windows)]
pub const FILE: &str = "held";

fn what(folder: &Path) -> PathBuf {
    #[cfg(windows)]
    return folder.join(FILE);
    #[cfg(not(windows))]
    return folder.to_owned();
}

/// Let go when dropped.
#[derive(Debug)]
pub struct Hold(File);

impl Drop for Hold {
    fn drop(&mut self) {
        platform::unlock(&self.0);
    }
}

impl Hold {
    pub fn on(folder: &Path) -> io::Result<Self> {
        #[cfg(windows)]
        let f = platform::create_private(&what(folder))?;
        #[cfg(not(windows))]
        let f = File::open(what(folder))?;
        // Another copy that looks has it for a moment itself. On a disk without locks it goes on
        // without: then it is as safe as it was before.
        for _ in 0..20 {
            if platform::try_lock(&f) {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        Ok(Hold(f))
    }

    /// Whether what is locked is still the folder at this path: another copy may have taken the
    /// folder away after it was opened.
    fn still_at(&self, folder: &Path) -> io::Result<()> {
        #[cfg(unix)]
        let there = {
            use std::os::unix::fs::MetadataExt;
            let (locked, now) = (self.0.metadata()?, std::fs::symlink_metadata(folder)?);
            (locked.dev(), locked.ino()) == (now.dev(), now.ino())
        };
        #[cfg(windows)]
        let there = what(folder).is_file();
        if there {
            Ok(())
        } else {
            Err(io::Error::new(io::ErrorKind::NotFound, format!("{} was taken away", folder.display())))
        }
    }
}

/// How many times a work folder is made and locked before giving up.
const TRIES: usize = 3;

/// How long a copy that looked just before the lock is given to finish taking the folder away.
const SETTLE: Duration = Duration::from_millis(50);

/// Makes a work folder with `make` and locks it (2.0.0). Another DBCubby of the same user that
/// clears up at that moment can take the folder away between the steps: one that is older than
/// 2.0.0 doesn't leave a new, empty one alone, and on Windows the locked file is in it a moment
/// before it is locked. That shows as "not found" or "invalid argument", and then it is all done
/// again with a new folder, up to three times. Any other error is told at once. Once it is locked,
/// a copy that looked just before may still be taking it away: after a moment it has to be there.
pub fn make_held(make: impl Fn() -> io::Result<PathBuf>) -> io::Result<(PathBuf, Hold)> {
    let mut tries = 0;
    loop {
        tries += 1;
        let r = make().and_then(|dir| match lock_made(&dir) {
            Ok(held) => Ok((dir, held)),
            Err(e) => {
                let _ = std::fs::remove_dir_all(&dir);
                Err(e)
            }
        });
        match r {
            Err(e) if tries < TRIES && matches!(e.kind(), io::ErrorKind::NotFound | io::ErrorKind::InvalidInput) => {}
            r => return r,
        }
    }
}

fn lock_made(dir: &Path) -> io::Result<Hold> {
    #[cfg(test)]
    tests::between(tests::Step::Made, dir);
    let held = Hold::on(dir)?;
    std::thread::sleep(SETTLE);
    #[cfg(test)]
    tests::between(tests::Step::Locked, dir);
    held.still_at(dir)?;
    Ok(held)
}

pub fn is_held(folder: &Path) -> bool {
    platform::is_locked(&what(folder))
}

/// How long a work folder may be empty before it counts as left behind.
const MAKING: Duration = Duration::from_secs(60);

/// A work folder that another copy has only just made and not locked yet (2.0.0): empty, and made
/// less than a minute ago. Making it and locking it are two steps, and one that clears up in
/// between must not take it away. (Renaming it once it is locked doesn't work on Windows: a folder
/// with an open file in it can't be renamed.) Anything in it, and the lock decides as before. One
/// left empty by a copy that ended right then goes the next time; so does one made "in the future",
/// after the clock was set back.
pub fn being_made(folder: &Path) -> bool {
    let Ok(m) = std::fs::symlink_metadata(folder) else { return false };
    let made = m.created().or_else(|_| m.modified());
    let young = made.is_ok_and(|t| SystemTime::now().duration_since(t).is_ok_and(|age| age < MAKING));
    young && m.is_dir() && std::fs::read_dir(folder).is_ok_and(|mut d| d.next().is_none())
}

#[cfg(test)]
pub mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use std::cell::{Cell, RefCell};

    /// Between which steps of `make_held` another copy may clear up.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Step {
        Made,
        Locked,
    }

    type Between = Box<dyn FnMut(Step, &Path)>;

    thread_local! {
        static BETWEEN: RefCell<Option<Between>> = const { RefCell::new(None) };
    }

    /// Runs `f` between the steps of making a work folder on this thread, as if another copy
    /// cleared up right then; `None` stops it.
    pub fn set_between(f: Option<Between>) {
        BETWEEN.with(|b| *b.borrow_mut() = f);
    }

    pub(super) fn between(step: Step, dir: &Path) {
        BETWEEN.with(|b| {
            if let Some(f) = b.borrow_mut().as_mut() {
                f(step, dir);
            }
        });
    }

    /// Another copy takes the work folder away right after it is made (one older than 2.0.0 does
    /// that), or right after it is locked: it is made again, and held. Taken away every time, it
    /// gives up after three tries; any other error is told at once.
    #[test]
    fn a_work_folder_taken_away_while_being_made_is_made_again() {
        let d = std::env::temp_dir().join(format!("v2_hold_{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&d).unwrap();
        let made = Cell::new(0);
        let make = || {
            made.set(made.get() + 1);
            let dir = d.join(format!("new-{}", made.get()));
            platform::create_private_dir(&dir).map(|()| dir)
        };
        let steps: Vec<Step> = if cfg!(unix) { vec![Step::Made, Step::Locked] } else { vec![Step::Made] };
        for at in steps {
            made.set(0);
            let mut once = true;
            set_between(Some(Box::new(move |step, dir| {
                if step == at && std::mem::take(&mut once) {
                    std::fs::remove_dir_all(dir).unwrap();
                }
            })));
            let (dir, held) = make_held(make).unwrap();
            assert_eq!(made.get(), 2, "{at:?}");
            assert!(dir.is_dir() && is_held(&dir), "{at:?}");
            drop(held);
            std::fs::remove_dir_all(&dir).unwrap();
        }
        made.set(0);
        set_between(Some(Box::new(|step, dir| {
            if step == Step::Made {
                std::fs::remove_dir_all(dir).unwrap();
            }
        })));
        assert_eq!(make_held(make).unwrap_err().kind(), io::ErrorKind::NotFound);
        assert_eq!(made.get(), TRIES);
        set_between(None);
        made.set(0);
        let refused = || -> io::Result<PathBuf> {
            made.set(made.get() + 1);
            Err(io::ErrorKind::PermissionDenied.into())
        };
        assert_eq!(make_held(refused).unwrap_err().kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(made.get(), 1);
        assert_eq!(std::fs::read_dir(&d).unwrap().count(), 0, "nothing is left of the tries");
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn held_until_let_go() {
        let d = std::env::temp_dir().join(format!("v118_hold_{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&d).unwrap();
        assert!(!is_held(&d));
        let h = Hold::on(&d).unwrap();
        assert!(is_held(&d));
        drop(h);
        assert!(!is_held(&d));
        std::fs::remove_dir_all(&d).unwrap();
        assert!(!is_held(&d) && Hold::on(&d).is_err());
    }

    /// When a folder was made, as the system tells it.
    pub fn set_created(folder: &Path, t: SystemTime) {
        #[cfg(target_os = "macos")]
        use std::os::darwin::fs::FileTimesExt;
        #[cfg(windows)]
        use std::os::windows::fs::{FileTimesExt, OpenOptionsExt};
        let mut open = std::fs::OpenOptions::new();
        open.read(true);
        // FILE_WRITE_ATTRIBUTES, FILE_FLAG_BACKUP_SEMANTICS: a folder's times can be set only so.
        #[cfg(windows)]
        open.access_mode(0x100).custom_flags(0x0200_0000);
        let f = open.open(folder).unwrap();
        f.set_times(std::fs::FileTimes::new().set_created(t)).unwrap();
        assert_eq!(std::fs::metadata(folder).unwrap().created().unwrap(), t);
    }

    /// Empty and made less than a minute ago: left alone. With something in it, made a minute ago
    /// or "in the future": not.
    #[test]
    fn a_folder_being_made() {
        let d = std::env::temp_dir().join(format!("v2_hold_{}", uuid::Uuid::new_v4().simple()));
        assert!(!being_made(&d));
        std::fs::create_dir_all(&d).unwrap();
        assert!(being_made(&d));
        std::fs::write(d.join("x"), "x").unwrap();
        assert!(!being_made(&d));
        std::fs::remove_file(d.join("x")).unwrap();
        assert!(being_made(&d));
        let made = |t: SystemTime| set_created(&d, t);
        made(SystemTime::now() - Duration::from_secs(61));
        assert!(!being_made(&d));
        made(SystemTime::now() - Duration::from_secs(50));
        assert!(being_made(&d));
        // The clock set back after it was made.
        made(SystemTime::now() + Duration::from_secs(3600));
        assert!(!being_made(&d));
        std::fs::remove_dir_all(&d).unwrap();
        let file = d.with_extension("file");
        std::fs::write(&file, "").unwrap();
        assert!(!being_made(&file));
        std::fs::remove_file(&file).unwrap();
    }

    /// A program that is being started has a copy of every open file until it runs, and whoever
    /// looks takes the lock for a moment: neither may leave a prepared update without its lock, or
    /// a lock behind. As in the app, each one has a folder of its own.
    #[test]
    fn held_whatever_happens_at_that_moment() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        const ROUNDS: usize = 500;
        let d = std::env::temp_dir().join(format!("v118_hold_{}", uuid::Uuid::new_v4().simple()));
        let folder = |n: usize| d.join(n.to_string());
        (0..ROUNDS).for_each(|n| std::fs::create_dir_all(folder(n)).unwrap());
        let (end, now) = (AtomicBool::new(false), AtomicUsize::new(0));
        let (mut without, mut left) = (0, 0);
        std::thread::scope(|s| {
            for _ in 0..3 {
                s.spawn(|| {
                    while !end.load(Ordering::Relaxed) {
                        let program = if platform::WINDOWS { "hostname" } else { "/usr/bin/true" };
                        std::process::Command::new(program).stdout(std::process::Stdio::null()).status().unwrap();
                    }
                });
            }
            s.spawn(|| {
                while !end.load(Ordering::Relaxed) {
                    is_held(&folder(now.load(Ordering::Relaxed)));
                    std::thread::sleep(Duration::from_micros(200));
                }
            });
            for n in 0..ROUNDS {
                now.store(n, Ordering::Relaxed);
                std::thread::sleep(Duration::from_millis(1));
                let h = Hold::on(&folder(n));
                without += usize::from(h.is_err() || !is_held(&folder(n)));
                drop(h);
                left += usize::from(is_held(&folder(n)));
            }
            end.store(true, Ordering::Relaxed);
        });
        std::fs::remove_dir_all(&d).unwrap();
        assert_eq!((without, left), (0, 0), "of {ROUNDS}: without a lock, and with one left behind");
    }
}
