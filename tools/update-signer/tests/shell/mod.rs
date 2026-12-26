//! A real terminal (a pty) with a real zsh in it, to see what the owner's would show, run and
//! remember. The shell has a home folder of its own below /tmp: no history or settings of the
//! person whose computer this is.

// Each test program uses some of it.
#![allow(dead_code)]

use std::fs;
use std::io::{ErrorKind, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, Once, PoisonError};
use std::time::{Duration, Instant};

pub const TOOL: &str = env!("CARGO_BIN_EXE_update-signer");
const PROMPT: &str = "READY> ";

/// A folder below /tmp of one test's own.
pub fn folder(what: &str) -> PathBuf {
    static N: AtomicUsize = AtomicUsize::new(0);
    let d = PathBuf::from(format!("/private/tmp/v118-{what}-{}-{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed)));
    fs::create_dir_all(&d).unwrap();
    d
}

/// What cargo and node need of this computer when HOME is another.
pub fn cargo_env() -> Vec<(String, String)> {
    let var = |v: &str| std::env::var(v).unwrap_or_default();
    let below_home = |v: &str, name: &str| Some(var(v)).filter(|s| !s.is_empty()).unwrap_or_else(|| format!("{}/{name}", var("HOME")));
    vec![("PATH".into(), var("PATH")), ("CARGO_HOME".into(), below_home("CARGO_HOME", ".cargo")), ("RUSTUP_HOME".into(), below_home("RUSTUP_HOME", ".rustup"))]
}

pub struct Shell {
    pty: fs::File,
    zsh: Child,
    pub home: PathBuf,
    /// The home folder goes with it.
    own: bool,
    all: Vec<u8>,
    /// Up to where [`Shell::until`] has looked.
    seen: usize,
}

impl Shell {
    pub fn new() -> Self {
        let mut s = Shell::at(folder("shell"), None);
        s.own = true;
        s
    }

    /// In the home folder `home`, with the programs in `first` before any others.
    pub fn at(home: PathBuf, first: Option<&Path>) -> Self {
        fs::write(home.join(".zshrc"), format!("PS1='{PROMPT}'\nPROMPT_EOL_MARK=\nHISTSIZE=100\nSAVEHIST=100\nHISTFILE=$ZDOTDIR/.zsh_history\nsetopt INC_APPEND_HISTORY\n")).unwrap();
        // One shell at a time from opening its terminal to starting zsh. openpty gives both ends
        // without close-on-exec: a zsh another test started in between would keep them, and with
        // them this terminal, open as long as it runs.
        static STARTING: Mutex<()> = Mutex::new(());
        let starting = STARTING.lock().unwrap_or_else(PoisonError::into_inner);
        notifications_set_up();
        let (mut ours, mut theirs) = (0, 0);
        // SAFETY: two descriptors to fill in, each wrapped once.
        let (ours, theirs) = unsafe {
            let mut size = libc::winsize { ws_row: 40, ws_col: 200, ws_xpixel: 0, ws_ypixel: 0 };
            assert_eq!(libc::openpty(&mut ours, &mut theirs, std::ptr::null_mut(), std::ptr::null_mut(), &mut size), 0);
            libc::fcntl(ours, libc::F_SETFL, libc::O_NONBLOCK);
            libc::fcntl(ours, libc::F_SETFD, libc::FD_CLOEXEC);
            // zsh still gets it: its 0, 1 and 2 are copies made for it.
            libc::fcntl(theirs, libc::F_SETFD, libc::FD_CLOEXEC);
            (fs::File::from_raw_fd(ours), OwnedFd::from_raw_fd(theirs))
        };
        let mut c = Command::new("/bin/zsh");
        c.arg("-i").current_dir(&home).env_clear().env("HOME", &home).env("ZDOTDIR", &home).envs(cargo_env()).env("TERM", "xterm").env("LANG", "zh_CN.UTF-8").env("TOOL", TOOL);
        if let Some(d) = first {
            c.env("PATH", format!("{}:{}", d.display(), std::env::var("PATH").unwrap()));
        }
        c.stdin(theirs.try_clone().unwrap()).stdout(theirs.try_clone().unwrap()).stderr(theirs.try_clone().unwrap());
        // SAFETY: two calls that may be made between fork and exec.
        unsafe {
            c.pre_exec(|| {
                libc::setsid();
                libc::ioctl(0, u64::from(libc::TIOCSCTTY), 0);
                Ok(())
            });
        }
        let zsh = c.spawn().unwrap();
        drop((c, theirs, starting));
        let mut s = Shell { pty: ours, zsh, home, own: false, all: Vec::new(), seen: 0 };
        s.until(PROMPT);
        s
    }

    /// Reads what there is within `wait`. False: the shell is gone.
    fn read(&mut self, wait: Duration) -> bool {
        let until = Instant::now() + wait;
        let mut b = [0u8; 65536];
        loop {
            match self.pty.read(&mut b) {
                Ok(0) => return false,
                Ok(n) => {
                    self.all.extend(&b[..n]);
                    return true;
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => {}
                Err(_) => return false,
            }
            if Instant::now() > until {
                return true;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Everything the terminal was sent, without the colours and cursor movements.
    pub fn screen(&self) -> String {
        let (mut out, mut it) = (Vec::new(), self.all.iter().copied().peekable());
        while let Some(b) = it.next() {
            if b != 0x1b {
                out.push(b);
            } else if it.next() == Some(b'[') {
                while it.next().is_some_and(|b| !(0x40..=0x7e).contains(&b)) {}
            }
        }
        String::from_utf8_lossy(&out).replace('\r', "")
    }

    /// The same with nothing left out.
    pub fn raw(&self) -> &[u8] {
        &self.all
    }

    /// `signal` for what runs now, all of it, as a key would send it.
    pub fn signal(&self, signal: i32) {
        // SAFETY: no memory involved.
        unsafe {
            let group = libc::tcgetpgrp(self.pty.as_raw_fd());
            assert!(group > 1 && group != self.zsh.id() as i32, "{group}");
            assert_eq!(libc::kill(-group, signal), 0);
        }
    }

    /// Waits for `text` after what was waited for before.
    pub fn until(&mut self, text: &str) {
        // (The tool may have to be built first.)
        let end = Instant::now() + Duration::from_secs(90);
        loop {
            let screen = self.screen();
            if let Some(i) = screen.get(self.seen..).and_then(|s| s.find(text)) {
                self.seen += i + text.len();
                return;
            }
            assert!(Instant::now() < end && self.read(Duration::from_millis(50)), "没有等到 {text:?}，屏幕上是：\n{screen}");
        }
    }

    /// Reads what has come in, without waiting: whether anything did.
    pub fn read_now(&mut self) -> bool {
        let mut b = [0u8; 65536];
        match self.pty.read(&mut b) {
            Ok(n) if n > 0 => {
                self.all.extend(&b[..n]);
                true
            }
            _ => false,
        }
    }

    pub fn wait(&mut self, ms: u64) {
        let end = Instant::now() + Duration::from_millis(ms);
        while Instant::now() < end && self.read(end - Instant::now()) {}
    }

    /// As a terminal sends it: 回车 for every new line.
    pub fn paste(&mut self, text: &str) {
        let bytes = text.replace('\n', "\r").into_bytes();
        let mut at = 0;
        let end = Instant::now() + Duration::from_secs(30);
        while at < bytes.len() {
            match self.pty.write(&bytes[at..]) {
                Ok(n) => at += n,
                Err(e) if e.kind() == ErrorKind::WouldBlock => {
                    self.read(Duration::from_millis(5));
                }
                Err(e) => panic!("{e}"),
            }
            assert!(Instant::now() < end, "终端不收了");
        }
    }

    /// A command, up to the question it asks.
    pub fn command(&mut self, line: &str, question: &str) {
        self.paste(&format!("{line}\n"));
        self.until(question);
    }

    /// Until all that was pasted has run: the prompt is the last thing there, and stays that.
    pub fn idle(&mut self) {
        let end = Instant::now() + Duration::from_secs(120);
        loop {
            self.wait(300);
            let (at, before) = (self.all.len(), self.screen());
            self.wait(300);
            if self.all.len() == at && before.ends_with(PROMPT) {
                self.seen = before.len() - PROMPT.len();
                return;
            }
            assert!(Instant::now() < end, "没有做完：\n{before}");
        }
    }

    /// The next prompt; then the shell is asked for the last exit code.
    pub fn back(&mut self) -> i32 {
        self.until(PROMPT);
        self.paste("echo code=$?.\n");
        // Once as it is typed, once as it is answered.
        self.until("code=$?.");
        self.until("code=");
        self.until(".");
        let s = self.screen();
        let code = s[..self.seen - 1].rsplit("code=").next().unwrap().parse().unwrap();
        self.until(PROMPT);
        code
    }

    /// Ends the shell: everything that was on the screen, and its history.
    pub fn end(mut self) -> (String, String) {
        self.paste("exit\n");
        while self.read(Duration::from_millis(200)) && self.zsh.try_wait().unwrap().is_none() {}
        self.wait(50);
        self.zsh.wait().unwrap();
        let history = fs::read(self.home.join(".zsh_history")).map(|h| String::from_utf8_lossy(&h).into_owned()).unwrap_or_default();
        if self.own {
            let _ = fs::remove_dir_all(&self.home);
        }
        (self.screen(), history)
    }

    /// Whether the terminal itself shows what is typed (never while zsh waits for a command).
    pub fn shows_typing(&self) -> bool {
        // SAFETY: a structure of our own; the pty's settings are the terminal's.
        unsafe {
            let mut t: libc::termios = std::mem::zeroed();
            assert_eq!(libc::tcgetattr(self.pty.as_raw_fd(), &mut t), 0);
            t.c_lflag & libc::ECHO != 0
        }
    }
}

impl Drop for Shell {
    fn drop(&mut self) {
        let _ = self.zsh.kill();
        let _ = self.zsh.wait();
    }
}

/// macOS sets up its notification library (libnotify) in a process the first time something
/// needs it, and again in every child of a fork, before the child can run another program. When
/// two tests start their shells at the same moment, the first setup can be under way at the
/// moment of the fork: the child then finds it half done and is killed before it runs zsh (its
/// crash report says "crashed on child side of fork pre-exec", in `_notify_fork_child`), and the
/// test sees a shell that ends without a prompt. Set up here, before the first shell, it is done
/// by the time any fork comes.
fn notifications_set_up() {
    extern "C" {
        fn notify_register_check(name: *const libc::c_char, token: *mut libc::c_int) -> u32;
        fn notify_cancel(token: libc::c_int) -> u32;
    }
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let mut token = 0;
        // SAFETY: a C string, and a token of our own that is given back at once.
        unsafe {
            if notify_register_check(c"update-signer.tests".as_ptr(), &mut token) == 0 {
                notify_cancel(token);
            }
        }
    });
}

/// A key as `update-signer create` makes one, but of this test's own: the line, the public key.
pub fn key() -> (String, String) {
    let pair = minisign::KeyPair::generate_encrypted_keypair(minisign::KeyAlgorithm::Ed25519, Some("fakepassphrase".into())).unwrap();
    let text = pair.sk.to_box(None).unwrap().into_string();
    (format!("dbcubby-update-key-1:{}:fakepassphrase", text.lines().nth(1).unwrap()), pair.pk.to_base64())
}

/// Nothing of the key, in pieces short enough to survive a line break.
pub fn has_none_of(text: &str, line: &str) {
    let secret = &line["dbcubby-update-key-1:".len()..];
    let chars: Vec<char> = secret.chars().collect();
    for piece in chars.chunks(10) {
        let piece: String = piece.iter().collect();
        assert!(piece.len() < 5 || !text.contains(&piece), "有密钥里的 {piece:?}：\n{text}");
    }
}
