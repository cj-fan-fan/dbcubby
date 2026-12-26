//! The terminal's keyboard, from the first question until the program ends.
//!
//! The backup of the key is pasted here, and a paste can be more than was meant: the note it was
//! kept in, with a title above it. A program that reads one line leaves the rest to the shell,
//! which shows it, runs it and writes it to its history. So:
//! - from [`Keyboard::take`] on the terminal shows nothing by itself, and what was typed before a
//!   question isn't an answer to it;
//! - an answer is everything until [`QUIET`] without a key after 回车, not one line;
//! - of a question whose answer may be seen only the first [`SHOWN`] characters are, which is
//!   less than the key's own beginning (`key::PREFIX`): a key pasted there isn't shown either;
//! - at the end (`leaving.rs`) what still comes in is thrown away first, then the terminal goes
//!   back to what it was.

use std::io::{IsTerminal, Write};
use std::time::{Duration, Instant, SystemTime};

use zeroize::{Zeroize, Zeroizing};

use crate::key;
use crate::leaving;

pub type Settings = libc::termios;

/// A paste is over when nothing came for this long.
const QUIET: Duration = Duration::from_millis(300);
/// While waiting for 回车, the clocks are looked at again this often.
const STEP: Duration = Duration::from_secs(1);
/// Somebody leaning on a key doesn't keep the program from ending.
const LONGEST_DRAIN: Duration = Duration::from_secs(20);
/// Longer than any word asked for here, shorter than `key::PREFIX`.
const SHOWN: usize = 12;
/// The most that is kept of an answer; a key is below 400. The rest is read and dropped.
const LIMIT: usize = 64 * 1024;

pub struct Keyboard(());

impl Keyboard {
    pub fn take() -> Result<Self, String> {
        if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
            return Err("这一步要在你自己的“终端”里运行，不能由别的程序代劳".into());
        }
        let mut held = leaving::held();
        // SAFETY: a structure of our own, filled by the first call.
        unsafe {
            let mut was: Settings = std::mem::zeroed();
            if libc::tcgetattr(0, &mut was) != 0 {
                return Err(format!("终端：{}", std::io::Error::last_os_error()));
            }
            let mut now = was;
            // Key by key: line by line the terminal cuts off what is longer than 1024.
            now.c_lflag &= !(libc::ECHO | libc::ECHONL | libc::ICANON);
            now.c_cc[libc::VMIN] = 1;
            now.c_cc[libc::VTIME] = 0;
            // Ctrl+Z would hand the rest of a paste to the shell; Ctrl+C is dealt with.
            for k in [libc::VSUSP, libc::VDSUSP, libc::VQUIT, libc::VSTATUS] {
                now.c_cc[k] = libc::_POSIX_VDISABLE;
            }
            held.keyboard = Some(was);
            if libc::tcsetattr(0, libc::TCSAFLUSH, &now) != 0 {
                return Err(format!("终端：{}", std::io::Error::last_os_error()));
            }
        }
        Ok(Keyboard(()))
    }

    /// A question whose answer isn't secret.
    pub fn ask(&self, question: &str) -> Result<String, String> {
        let typed = self.answer(question, true)?;
        if typed.contains(key::PREFIX) {
            return Err("粘贴进来的是密钥，这一步要的不是它，没有继续。粘贴的内容没有交给终端，也不在终端的历史里。\n屏幕上如果看得到密钥，请按 ⌘K 清屏".into());
        }
        Ok(one_line(&typed, "没有继续")?.to_owned())
    }

    /// The backup: nothing of it is shown.
    pub fn hidden(&self, question: &str) -> Result<Zeroizing<String>, String> {
        let typed = self.answer(question, false)?;
        one_line(&typed, "没有使用").map(|l| Zeroizing::new(l.to_owned()))
    }

    /// Waits for 回车, `limit` at most. What else is typed meanwhile, a paste too, goes nowhere.
    /// Whether 回车 came.
    pub fn enter_within(&self, question: &str, limit: Duration) -> Result<bool, String> {
        // SAFETY: no memory involved.
        unsafe { libc::tcflush(0, libc::TCIFLUSH) };
        let mut out = std::io::stdout();
        let mut say = |s: &str| out.write_all(s.as_bytes()).and_then(|()| out.flush()).map_err(|e| e.to_string());
        say(question)?;
        let (end, wall) = (Instant::now() + limit, SystemTime::now() + limit);
        let mut bytes = Zeroizing::new([0u8; 1024]);
        let entered = loop {
            let left = left_of(end, wall, Instant::now(), SystemTime::now());
            if left.is_zero() {
                break false;
            }
            if !comes(Some(left.min(STEP))) {
                continue;
            }
            let n = read(&mut bytes[..])?;
            if bytes[..n].iter().any(|b| matches!(b, b'\n' | b'\r')) {
                // The rest of a paste isn't an answer to what comes next either.
                while comes(Some(QUIET)) {
                    read(&mut bytes[..])?;
                }
                break true;
            }
        };
        leaving::unless_stopped();
        say("\n")?;
        Ok(entered)
    }

    /// All that was typed until 回车, and what came right after it.
    fn answer(&self, question: &str, show: bool) -> Result<Zeroizing<String>, String> {
        // SAFETY: no memory involved.
        unsafe { libc::tcflush(0, libc::TCIFLUSH) };
        let mut out = std::io::stdout();
        let mut say = |s: &str| out.write_all(s.as_bytes()).and_then(|()| out.flush()).map_err(|e| e.to_string());
        say(question)?;
        let mut line = Line::new();
        while !(line.entered && !comes(Some(QUIET))) {
            let mut bytes = Zeroizing::new([0u8; 1024]);
            let n = read(&mut bytes[..])?;
            for b in &bytes[..n] {
                line.key(*b)?;
            }
            if show {
                say(&line.shown())?;
            }
        }
        leaving::unless_stopped();
        say("\n")?;
        if line.long {
            return Err("粘贴的内容太长了，不是这里要的".into());
        }
        String::from_utf8(std::mem::take(&mut *line.text)).map(Zeroizing::new).map_err(|e| {
            e.into_bytes().zeroize();
            "输入的内容不是文字".into()
        })
    }
}

/// What is left of a wait that ends at `end`, and at `wall` on the wall clock: the sooner of the two.
/// `Instant` stands still while a Mac sleeps; the wall clock doesn't, so a lid closed and opened
/// again doesn't make it longer. A wall clock set back doesn't make it longer either.
fn left_of(end: Instant, wall: SystemTime, now: Instant, wall_now: SystemTime) -> Duration {
    let by_wall = wall.duration_since(wall_now).unwrap_or(Duration::ZERO);
    end.saturating_duration_since(now).min(by_wall)
}

/// The only line in `typed` with anything on it.
fn one_line<'a>(typed: &'a str, so: &str) -> Result<&'a str, String> {
    let mut lines = typed.lines().map(str::trim).filter(|l| !l.is_empty());
    match (lines.next(), lines.next()) {
        (Some(l), None) => Ok(l),
        (None, _) => Err(format!("什么都没有输入，{so}")),
        (Some(_), Some(_)) => Err(format!("粘贴了不止一行，{so}")),
    }
}

/// What has been typed, and how much of it is on the screen.
struct Line {
    text: Zeroizing<Vec<u8>>,
    entered: bool,
    /// The characters on the screen.
    seen: Vec<char>,
    /// Inside a key that isn't a character (arrows, the marks around a paste): `ESC [ … letter`.
    escape: Option<bool>,
    long: bool,
}

impl Line {
    fn new() -> Self {
        // Its whole length at once: growing would leave copies behind.
        Line { text: Zeroizing::new(Vec::with_capacity(LIMIT)), entered: false, seen: Vec::new(), escape: None, long: false }
    }

    fn key(&mut self, b: u8) -> Result<(), String> {
        match (self.escape, b) {
            (Some(false), b'[') => self.escape = Some(true),
            (Some(false), _) => self.escape = None,
            (Some(true), 0x40..=0x7e) => self.escape = None,
            (Some(true), _) => {}
            (None, 0x1b) => self.escape = Some(false),
            (None, b'\n' | b'\r') => {
                self.entered = true;
                self.put(b'\n');
            }
            // Ctrl+D. After 回车, or in the middle of a paste, it is only one more character.
            (None, 0x04) if self.text.is_empty() => return Err("没有继续".into()),
            (None, 0x08 | 0x7f) if !self.entered => while self.text.pop().is_some_and(|b| b & 0xc0 == 0x80) {},
            // Ctrl+U: the whole line.
            (None, 0x15) if !self.entered => self.text.zeroize(),
            (None, b'\t' | 0x20..) => self.put(b),
            (None, _) => {}
        }
        Ok(())
    }

    fn put(&mut self, b: u8) {
        if self.text.len() < LIMIT {
            self.text.push(b);
        } else {
            self.long = true;
        }
    }

    /// What to print so that the screen has the beginning of the line, and only that.
    fn shown(&mut self) -> String {
        let first = self.text.split(|b| *b == b'\n').next().unwrap_or_default();
        let whole = std::str::from_utf8(first).unwrap_or_else(|e| std::str::from_utf8(&first[..e.valid_up_to()]).unwrap_or_default());
        let want: Vec<char> = whole.chars().filter(|c| !c.is_control()).take(SHOWN).collect();
        let same = want.iter().zip(&self.seen).take_while(|(a, b)| a == b).count();
        let mut out = String::new();
        for c in self.seen.drain(same..).rev() {
            // Chinese characters are two columns wide.
            out += if c.is_ascii() { "\x08 \x08" } else { "\x08\x08  \x08\x08" };
        }
        out.extend(&want[same..]);
        self.seen = want;
        out
    }
}

/// Whether something can be read, now or within `wait`; `None`: until there is.
fn comes(wait: Option<Duration>) -> bool {
    loop {
        // SAFETY: structures of our own; descriptor 0 is far below the set's size.
        let n = unsafe {
            let mut set: libc::fd_set = std::mem::zeroed();
            libc::FD_SET(0, &mut set);
            let mut t = wait.map(|w| libc::timeval { tv_sec: w.as_secs() as _, tv_usec: w.subsec_micros() as _ });
            libc::select(1, &mut set, std::ptr::null_mut(), std::ptr::null_mut(), t.as_mut().map_or(std::ptr::null_mut(), |t| t))
        };
        if n >= 0 || std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
            return n > 0;
        }
    }
}

fn read(into: &mut [u8]) -> Result<usize, String> {
    comes(None);
    leaving::unless_stopped();
    // SAFETY: into a slice of ours, no longer than it is.
    match unsafe { libc::read(0, into.as_mut_ptr().cast(), into.len()) } {
        n if n > 0 => Ok(n as usize),
        _ => Err("终端关掉了，没有继续".into()),
    }
}

/// Throws away what is still coming in, then gives the terminal back as it was.
pub fn give_back(was: &Settings) {
    let from = Instant::now();
    let mut bytes = Zeroizing::new([0u8; 4096]);
    let mut nothing = 0;
    // SAFETY: structures and an array of ours. MIN 0: `read` never waits, also when the other
    // thread (stopped by Ctrl+C just now) was faster.
    unsafe {
        let mut now: Settings = std::mem::zeroed();
        if libc::tcgetattr(0, &mut now) == 0 {
            now.c_cc[libc::VMIN] = 0;
            now.c_cc[libc::VTIME] = 0;
            libc::tcsetattr(0, libc::TCSANOW, &now);
        }
        // Something to read that is nothing, again and again: the terminal is gone.
        while from.elapsed() < LONGEST_DRAIN && nothing < 100 && comes(Some(QUIET)) {
            nothing = if libc::read(0, bytes.as_mut_ptr().cast(), bytes.len()) > 0 { 0 } else { nothing + 1 };
        }
        // FLUSH: what came since the last look goes too.
        libc::tcsetattr(0, libc::TCSAFLUSH, was);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Ten seconds of a minute gone; then the Mac slept for an hour in between (the wall clock went
    /// on, `Instant` didn't); then the wall clock was set back an hour.
    #[test]
    fn a_minute_is_a_minute_on_the_wall_clock_too() {
        let (start, wall) = (Instant::now(), SystemTime::now());
        let (end, wall_end) = (start + Duration::from_secs(60), wall + Duration::from_secs(60));
        let ten = Duration::from_secs(10);
        assert_eq!(left_of(end, wall_end, start + ten, wall + ten), Duration::from_secs(50));
        assert_eq!(left_of(end, wall_end, start + ten, wall + Duration::from_secs(3600)), Duration::ZERO);
        assert_eq!(left_of(end, wall_end, start + ten, wall - Duration::from_secs(3600)), Duration::from_secs(50));
        assert_eq!(left_of(end, wall_end, start + Duration::from_secs(61), wall), Duration::ZERO);
    }

    fn typed(keys: &[u8]) -> (String, String) {
        let (mut l, mut screen) = (Line::new(), String::new());
        for k in keys.chunks(5) {
            for b in k {
                l.key(*b).unwrap();
            }
            screen += &l.shown();
        }
        (String::from_utf8(l.text.to_vec()).unwrap(), screen)
    }

    #[test]
    fn keys_make_a_line() {
        let word = |keys: &str| typed(keys.as_bytes()).0;
        assert_eq!(word("1.18.0\r"), "1.18.0\n");
        assert_eq!(word("生成密钥\r"), "生成密钥\n");
        assert_eq!(word("1.18.x\x7f0\r"), "1.18.0\n");
        assert_eq!(word("生成密码\x7f钥\r"), "生成密钥\n");
        assert_eq!(word("abc\x15生成\r"), "生成\n");
        assert_eq!(word("\x7f\x7fa\r"), "a\n");
        // Arrows, and the marks some programs leave around a paste.
        assert_eq!(word("\x1b[D\x1b[200~abc\x1b[201~\x1bOAd\r"), "abcAd\n");
        assert!(Line::new().key(4).is_err());
    }

    #[test]
    fn the_screen_has_the_beginning_only() {
        let screen = |keys: &str| typed(keys.as_bytes()).1;
        assert_eq!(screen("生成密钥\r"), "生成密钥");
        assert_eq!(screen("ab\x7fc\r"), "ac");
        let key = format!("{}:SECRETSECRETSECRET:passphrase\r", key::PREFIX);
        assert_eq!(screen(&key), key[..SHOWN]);
        // The second line of a paste isn't shown at all.
        assert_eq!(screen(&format!("title\r{key}")), "title");
        assert!(SHOWN < key::PREFIX.len());
        // Taken back from the screen when deleted, two columns for a Chinese character.
        let mut l = Line::new();
        for b in "a生".bytes() {
            l.key(b).unwrap();
        }
        assert_eq!(l.shown(), "a生");
        l.key(0x7f).unwrap();
        assert_eq!(l.shown(), "\x08\x08  \x08\x08");
        l.key(0x7f).unwrap();
        assert_eq!(l.shown(), "\x08 \x08");
    }

    #[test]
    fn one_line_is_one_line() {
        for ok in ["x", "x\n", "\n\n x \n\n"] {
            assert_eq!(one_line(ok, "").unwrap(), "x");
        }
        assert!(one_line("", "没有使用").unwrap_err().contains("什么都没有输入，没有使用"));
        for bad in ["x\ny", "title\n\nx\n", "x\n\ny"] {
            assert_eq!(one_line(bad, "没有使用").unwrap_err(), "粘贴了不止一行，没有使用");
        }
    }
}
