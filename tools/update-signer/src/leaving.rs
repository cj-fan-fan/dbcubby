//! Every way out of this program goes through [`leave`]: done, an error, a panic, Ctrl+C, the
//! window closed. What was put somewhere for a while is taken away again there (a mounted dmg,
//! folders in /tmp, the key on the clipboard), and the terminal goes back last (`keyboard.rs`),
//! after what is still coming in has been thrown away: the shell would run it as a command and
//! keep it in its history.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};

use crate::{clipboard, keyboard};

#[derive(Default)]
pub struct Held {
    pub keyboard: Option<keyboard::Settings>,
    /// Where a dmg is mounted.
    pub mounted: Vec<PathBuf>,
    pub folders: Vec<PathBuf>,
    /// The key, on the clipboard for the password manager.
    pub clipboard: Option<clipboard::Put>,
}

static HELD: Mutex<Held> = Mutex::new(Held { keyboard: None, mounted: Vec::new(), folders: Vec::new(), clipboard: None });

/// While this is held nothing leaves: Ctrl+C waits for it. For steps that can't be left half done.
pub fn held() -> MutexGuard<'static, Held> {
    HELD.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Whether something holds it now.
#[cfg(test)]
pub fn busy() -> bool {
    HELD.try_lock().is_err()
}

static STOPPED: AtomicBool = AtomicBool::new(false);

/// After Ctrl+C the thread that asks the questions doesn't get any further: what is still coming
/// in is no answer, and it isn't read by two at once.
pub fn unless_stopped() {
    while STOPPED.load(Ordering::SeqCst) {
        std::thread::park();
    }
}

const SIGNALS: [libc::c_int; 4] = [libc::SIGINT, libc::SIGTERM, libc::SIGHUP, libc::SIGQUIT];

/// Signals come to a thread of their own, where cleaning up may take as long as it needs. Before
/// any other thread. (Programs started from here don't inherit this: `Command` clears the mask.)
pub fn watch() {
    // SAFETY: a set of our own, filled before it is used.
    let set = unsafe {
        let mut set = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        for s in SIGNALS {
            libc::sigaddset(&mut set, s);
        }
        libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());
        set
    };
    std::thread::spawn(move || {
        let mut signal = 0;
        // SAFETY: as above; `signal` is written before it is read.
        while unsafe { libc::sigwait(&set, &mut signal) } != 0 {}
        STOPPED.store(true, Ordering::SeqCst);
        let _ = writeln!(std::io::stderr(), "\n已取消");
        leave(128 + signal)
    });
}

pub fn leave(code: i32) -> ! {
    // Never given back: whoever comes second waits here until the program is gone.
    let mut h = held();
    for at in h.mounted.drain(..) {
        let _ = detach(&at);
    }
    for f in h.folders.drain(..) {
        let _ = std::fs::remove_dir_all(f);
    }
    if let Some(put) = h.clipboard.take() {
        put.take_back();
    }
    if let Some(was) = h.keyboard.take() {
        keyboard::give_back(&was);
    }
    let _ = std::io::stdout().flush();
    // SAFETY: nothing runs after it. (`exit` would run the end of libraries another thread is in.)
    unsafe { libc::_exit(code) }
}

pub fn detach(at: &Path) -> Result<(), String> {
    let mut why = String::new();
    for force in [None, Some("-force")] {
        match Command::new("/usr/bin/hdiutil").args(["detach", "-quiet"]).args(force).arg(at).stdin(Stdio::null()).output() {
            Ok(o) if o.status.success() => return Ok(()),
            Ok(o) => why = String::from_utf8_lossy(&o.stderr).trim().to_owned(),
            Err(e) => why = e.to_string(),
        }
    }
    Err(format!("推出 {} 没有成功：{why}", at.display()))
}
