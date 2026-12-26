//! 报告问题 (1.17.0): a plain-text file the owner can attach when asking for help. It's shown in
//! full before it's saved, saved only where the owner says, and never sent anywhere.
//!
//! Only the fields written out below go in; no structure is printed whole. Never: passwords,
//! keys, hosts, ports, accounts, connection names, AI addresses or models. Database and table
//! names and the databases' own error texts only when the owner ticks them. Paths start at `~`
//! (Windows `%LOCALAPPDATA%`, `%USERPROFILE%`), and a folder named like the user is `<user>`.

#![deny(clippy::indexing_slicing, clippy::string_slice, clippy::unwrap_used, clippy::expect_used)]

pub mod crash;

use std::collections::HashMap;
use std::fmt::Write as _;

use serde::Deserialize;

use crate::ai::prefs::SourceKind;
use crate::drivers::DbKind;
use crate::folder_guard::{State as FolderState, View as FolderView};
use crate::i18n::{Lang, LangPref};
use crate::schedule::engine::MissedPolicy;
use crate::schedule::time::{local_parts, Tz};
use crate::store::recent_errors::Noted;
use crate::store::settings::AppSettings;

/// Errors listed at most (the window's and the app's together).
pub const MAX_ERRORS: usize = 50;
/// A database's own error text is cut here (characters).
const MAX_MESSAGE: usize = 600;

/// What the window adds: what it saw this session and the two boxes.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Input {
    /// 放进库名和表名.
    pub names: bool,
    /// 放进数据库原样的报错文字.
    pub raw: bool,
    /// Server versions seen this session, by connection id.
    pub versions: HashMap<String, String>,
    /// Databases open in tabs this session, by connection id (only with `names`).
    pub databases: HashMap<String, Vec<String>>,
    /// Commands that failed this session (`src/lib/report.ts`), newest first.
    pub errors: Vec<PageError>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct PageError {
    pub at_ms: u64,
    pub command: String,
    pub kind: String,
    pub code: Option<String>,
    /// The error's text (only with `raw`).
    pub message: Option<String>,
    /// The database / schema / table the command was about (only with `names`).
    pub place: Option<String>,
    /// The texts the command sent (its arguments', `src/lib/report.ts`): read by the password
    /// rules for [`raw_for`], never written out.
    pub sent: Vec<String>,
    /// Some of what it sent couldn't be read (too long, too many, a password too short to hide
    /// in the text): taken as holding a password.
    pub unchecked: bool,
}

/// Written in place of a database's own error text that may hold a password (1.17.0): the
/// statement sent held one, or the text holds one the rules can't hide exactly. Both languages:
/// the report is in English, the owner may read Chinese. "原文里可能有密码，没有附上".
pub const WITHHELD: &str =
    "\u{539f}\u{6587}\u{91cc}\u{53ef}\u{80fd}\u{6709}\u{5bc6}\u{7801}\u{ff0c}\u{6ca1}\u{6709}\u{9644}\u{4e0a} / The original text may hold a password: not attached";

/// One saved connection: its type, and what it names (shown with `names`).
#[derive(Debug, Clone)]
pub struct Conn {
    pub id: String,
    pub kind: DbKind,
    /// The configured database; for SQLite the file's name, without its folder.
    pub database: Option<String>,
}

/// Where the passwords are, and whether they can be read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PasswordStore {
    Keychain,
    DevFile,
    WindowsFile { trouble: Option<&'static str> },
}

/// How paths are shortened.
#[derive(Debug, Clone, Default)]
pub struct Places {
    pub home: String,
    /// Windows `%LOCALAPPDATA%`.
    pub local_app_data: Option<String>,
    pub user: Option<String>,
    pub windows: bool,
}

/// What the app knows, gathered by the command (`commands/report.rs`).
pub struct Facts<'a> {
    pub now_ms: u64,
    pub tz: &'a dyn Tz,
    pub app_name: String,
    pub version: String,
    pub build: String,
    pub os: String,
    pub arch: String,
    pub lang: Lang,
    pub lang_pref: LangPref,
    pub simple: bool,
    pub data_dir: String,
    /// Windows' check of the data folder; `None` on macOS.
    pub folder: Option<FolderView>,
    pub passwords: PasswordStore,
    pub connections: Vec<Conn>,
    pub settings: AppSettings,
    pub reopen_tabs: bool,
    pub ai_source: SourceKind,
    pub tasks: (usize, usize),
    pub crash: Option<crash::Crash>,
    pub app_errors: Vec<Noted>,
    pub places: Places,
}

pub fn text(f: &Facts<'_>, input: &Input) -> String {
    let mut o = String::new();
    let _ = writeln!(o, "{} problem report", f.app_name);
    let _ = writeln!(o, "Generated: {}", when(f.tz, f.now_ms, true));
    o.push('\n');

    o.push_str("[App]\n");
    let _ = writeln!(o, "Version: {}", f.version);
    let kind = if cfg!(debug_assertions) {
        " (development build)"
    } else if crate::update::config::SELF_BUILT {
        " (self-built)"
    } else {
        ""
    };
    let _ = writeln!(o, "Build: {}{kind}", f.build);
    let _ = writeln!(o, "System: {} ({})", f.os, f.arch);
    let pref = match f.lang_pref {
        LangPref::System => "follow system",
        LangPref::Zh => "Chinese",
        LangPref::En => "English",
    };
    let _ = writeln!(o, "Interface language: {} (setting: {pref})", if f.lang == Lang::Zh { "zh" } else { "en" });
    let _ = writeln!(o, "Interface: {}", if f.simple { "simple" } else { "full" });
    o.push('\n');

    o.push_str("[Data folder]\n");
    let _ = writeln!(o, "Location: {}", f.data_dir);
    match &f.folder {
        None => o.push_str("Check: not needed on macOS (each file has its own permissions)\n"),
        Some(v) => folder_lines(&mut o, v, &f.places),
    }
    let _ = writeln!(
        o,
        "Password store: {}",
        match &f.passwords {
            PasswordStore::Keychain => "macOS Keychain".to_owned(),
            PasswordStore::DevFile => "development build's file".to_owned(),
            PasswordStore::WindowsFile { trouble: None } => "password file, ok".to_owned(),
            PasswordStore::WindowsFile { trouble: Some(t) } => format!("password file, can't be opened ({t})"),
        }
    );
    o.push('\n');

    let _ = writeln!(o, "[Connections] ({})", f.connections.len());
    if f.connections.is_empty() {
        o.push_str("none\n");
    }
    for (i, c) in f.connections.iter().enumerate() {
        let version = input.versions.get(&c.id).map(|v| one_line(v, 80));
        match version {
            Some(v) if !v.is_empty() => {
                let _ = writeln!(o, "{}. {} {v}", i + 1, c.kind.display_name());
            }
            _ => {
                let _ = writeln!(o, "{}. {} (not opened in the sidebar this session)", i + 1, c.kind.display_name());
            }
        }
        if input.names {
            let mut dbs: Vec<String> = c.database.iter().cloned().collect();
            for d in input.databases.get(&c.id).into_iter().flatten() {
                if !dbs.contains(d) {
                    dbs.push(d.clone());
                }
            }
            let dbs: Vec<String> = dbs.iter().filter(|d| !d.is_empty()).take(20).map(|d| one_line(d, 80)).collect();
            if !dbs.is_empty() {
                let _ = writeln!(o, "   databases: {}", dbs.join(", "));
            }
        }
    }
    o.push('\n');

    let s = &f.settings;
    o.push_str("[Settings]\n");
    let _ = writeln!(o, "Query history: {} entries / {} days (0 = no limit)", s.history_max_entries, s.history_max_days);
    let _ = writeln!(o, "Preview before save: {}", on(s.preview_before_save));
    let _ = writeln!(o, "Snapshot before structure changes: {}", on(s.auto_snapshot));
    let _ = writeln!(o, "Confirm dangerous statements on every connection: {}", on(s.confirm_dangerous_all));
    let _ = writeln!(o, "Fill in placeholders before running: {}", on(s.placeholders));
    let missed = match s.schedule_missed {
        MissedPolicy::Ask => "ask",
        MissedPolicy::RunOnce => "run once",
        MissedPolicy::Skip => "skip",
    };
    let _ = writeln!(
        o,
        "Scheduled tasks: {} ({} enabled); missed runs: {missed}; notify on failure: {}",
        f.tasks.0,
        f.tasks.1,
        on(s.schedule_notify)
    );
    let a = s.agent;
    let _ = writeln!(o, "AI agents: {} (rows {}, {} KB, {} s)", on(a.enabled), a.max_rows, a.max_kb, a.timeout_secs);
    let b = s.backup;
    let _ = writeln!(o, "Backups: at most {} MB in all, {} MB before a change, {} MB per snapshot", b.max_total_mb, b.max_before_mb, b.max_snapshot_mb);
    let _ = writeln!(o, "Reopen tabs on launch: {}", on(f.reopen_tabs));
    let ai = match f.ai_source {
        SourceKind::None => "not set",
        SourceKind::ClaudeCode => "Claude Code",
        SourceKind::Anthropic => "Claude API",
        SourceKind::OpenAi => "OpenAI-compatible server",
    };
    let _ = writeln!(o, "AI source: {ai}");
    o.push('\n');

    o.push_str("[Last crash]\n");
    match &f.crash {
        None => o.push_str("none in the last 30 days\n"),
        Some(c) => {
            let _ = writeln!(
                o,
                "{}, version {} (build {}), at {} (thread: {})",
                when(f.tz, c.at_ms, true),
                one_line(&c.version, 40),
                one_line(&c.build, 60),
                one_line(&c.location, 200),
                one_line(&c.thread, 60)
            );
        }
    }
    o.push('\n');

    o.push_str("[Recent errors] (newest first, this session only)\n");
    let mut lines: Vec<(u64, String)> = Vec::new();
    for e in &input.errors {
        let mut l = format!("{}  {}  {}", when(f.tz, e.at_ms, false), word(&e.command), word(&e.kind));
        if let Some(c) = e.code.as_deref().filter(|c| !c.is_empty()) {
            l.push_str("  ");
            l.push_str(&code(c));
        }
        if input.names {
            if let Some(p) = e.place.as_deref().filter(|p| !p.is_empty()) {
                let _ = write!(l, "\n   on {}", one_line(p, 200));
            }
        }
        if input.raw {
            if let Some(m) = raw_for(e, &f.places) {
                let _ = write!(l, "\n   {}", m.replace('\n', "\n   "));
            }
        }
        lines.push((e.at_ms, l));
    }
    for n in &f.app_errors {
        lines.push((n.at_ms, format!("{}  (app) {}  {}", when(f.tz, n.at_ms, false), word(&n.feature), word(&n.code))));
    }
    lines.sort_by_key(|(at, _)| std::cmp::Reverse(*at));
    if lines.is_empty() {
        o.push_str("none\n");
    }
    for (_, l) in lines.iter().take(MAX_ERRORS) {
        o.push_str(l);
        o.push('\n');
    }
    if lines.len() > MAX_ERRORS {
        let _ = writeln!(o, "… and {} older", lines.len() - MAX_ERRORS);
    }
    o
}

fn folder_lines(o: &mut String, v: &FolderView, places: &Places) {
    let state = match v.state {
        FolderState::Ok => "ok",
        FolderState::Unconfirmed => "closed to others, waiting for the owner to confirm",
        FolderState::Open => "others can still change it (opened anyway)",
    };
    let _ = writeln!(o, "Check: {state}");
    // Only a folder with something to say has its place filled in.
    if !v.folder.is_empty() {
        let _ = writeln!(o, "Folder: {}", shorten(&v.folder, places));
    }
    let names = |list: &[String]| list.iter().map(|l| link_name(l)).collect::<Vec<_>>().join(", ");
    if !v.links.is_empty() {
        let _ = writeln!(o, "Links inside (not followed): {}", names(&v.links));
    }
    if !v.unused.is_empty() {
        let _ = writeln!(o, "Not used through a link: {}", names(&v.unused));
    }
    if !v.linked_files.is_empty() {
        let _ = writeln!(o, "Files that are links: {}", names(&v.linked_files));
    }
    if !v.unlinked.is_empty() {
        let _ = writeln!(o, "Web view links removed: {}", v.unlinked.len());
    }
}

/// A link's own name, not where it leads (`backups → D:\…` → `backups`).
fn link_name(l: &str) -> String {
    let own = l.split(" → ").next().unwrap_or(l).trim();
    let own = own.replace('\\', "/");
    one_line(own.rsplit('/').next().unwrap_or(&own), 80)
}

fn on(b: bool) -> &'static str {
    if b {
        "on"
    } else {
        "off"
    }
}

/// `2026-12-18 14:03 (+11:00)`, or `14:03:22` for a line of the list.
fn when(tz: &dyn Tz, at_ms: u64, full: bool) -> String {
    let utc = (at_ms / 1000) as i64;
    let p = local_parts(tz, utc);
    if !full {
        return format!("{:02}:{:02}:{:02}", p.hour, p.minute, p.second);
    }
    let off = tz.offset(utc);
    let sign = if off < 0 { '-' } else { '+' };
    let off = off.abs();
    format!("{:04}-{:02}-{:02} {:02}:{:02} ({sign}{:02}:{:02})", p.year, p.month, p.day, p.hour, p.minute, off / 3600, off % 3600 / 60)
}

/// A command name, kind or code: letters, digits and `_-.:|` only.
fn word(s: &str) -> String {
    s.chars().filter(|c| c.is_ascii_alphanumeric() || "_-.:|".contains(*c)).take(80).collect()
}

/// An error code: as [`word`], with MySQL's SQLSTATE beside its number kept readable
/// (`1064 (42000)`; until 1.18.0 it came out as `106442000`).
fn code(s: &str) -> String {
    if let Some((n, state)) = s.strip_suffix(')').and_then(|s| s.split_once(" (")) {
        let number = !n.is_empty() && n.len() <= 6 && n.bytes().all(|b| b.is_ascii_digit());
        if number && state.len() == 5 && state.bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit()) {
            return s.to_owned();
        }
    }
    word(s)
}

/// One line, at most `max` characters.
fn one_line(s: &str, max: usize) -> String {
    let flat: String = s.chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
    cut(flat.trim(), max)
}

fn cut(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_owned();
    }
    let mut out: String = s.chars().take(max).collect();
    out.push('…');
    out
}

/// A failed command's error text as the report shows it (with `raw`; `None` when it has none):
/// [`WITHHELD`] when what the command sent may hold a password by today's rules (a server's
/// error may quote any part of it: `syntax error at or near "…"`), or wasn't all checked;
/// else the server's words, without what they repeat of the input
/// ([`crate::store::secret::server_error`]: a mistyped `AUHT hunter2` has its password there),
/// then [`raw_message`]. The password rules don't read the message itself: its own words
/// (`password authentication failed`, `(using password: YES)`) aren't one.
pub fn raw_for(e: &PageError, places: &Places) -> Option<String> {
    let m = e.message.as_deref().filter(|m| !m.trim().is_empty())?;
    if e.unchecked || e.sent.iter().any(|t| crate::store::secret::has_secret_any(t)) {
        return Some(WITHHELD.to_owned());
    }
    Some(raw_message(&crate::store::secret::server_error(m), places))
}

/// A database's own error text: no passwords in connection strings, paths shortened, cut.
pub fn raw_message(m: &str, places: &Places) -> String {
    let m = crate::project::diagnose::mask_urls(m);
    let m = shorten_in_text(&m, places);
    let lines: Vec<String> = m.lines().map(|l| l.chars().filter(|c| !c.is_control() || *c == '\t').collect()).collect();
    cut(lines.join("\n").trim(), MAX_MESSAGE)
}

/// A path as the report shows it.
pub fn shorten(path: &str, places: &Places) -> String {
    shorten_in_text(path, places)
}

/// Every path in `text` from the home folder (and Windows' app data folder) on, and any folder
/// named like the user.
pub fn shorten_in_text(text: &str, places: &Places) -> String {
    let mut out = text.to_owned();
    let mut froms: Vec<(String, &str)> = Vec::new();
    if let Some(l) = places.local_app_data.as_deref().filter(|l| !l.is_empty()) {
        froms.push((l.to_owned(), "%LOCALAPPDATA%"));
    }
    if !places.home.is_empty() {
        froms.push((places.home.clone(), if places.windows { "%USERPROFILE%" } else { "~" }));
    }
    for (from, to) in froms {
        let from = from.trim_end_matches(['/', '\\']).to_owned();
        if from.len() < 2 {
            continue;
        }
        out = replace_path_prefix(&out, &from, to, places.windows);
    }
    if let Some(u) = places.user.as_deref().filter(|u| u.chars().count() >= 2) {
        out = replace_segment(&out, u, "<user>", places.windows);
    }
    out
}

/// `from` where it starts a path (followed by a separator, the end, or a non-name character).
/// Windows compares without case.
fn replace_path_prefix(text: &str, from: &str, to: &str, windows: bool) -> String {
    // Lower-casing can change a letter's length (İ, the ohm sign), so the lower-cased text keeps,
    // for each of its bytes, where it came from in `text`.
    let (hay, at) = if windows {
        let mut low = String::with_capacity(text.len());
        let mut at = Vec::with_capacity(text.len() + 1);
        for (i, c) in text.char_indices() {
            for l in c.to_lowercase() {
                at.extend(std::iter::repeat_n(i, l.len_utf8()));
                low.push(l);
            }
        }
        at.push(text.len());
        (low, at)
    } else {
        (text.to_owned(), Vec::new())
    };
    let pos = |b: usize| if windows { at.get(b).copied().unwrap_or(text.len()) } else { b };
    let needle = if windows { from.to_lowercase() } else { from.to_owned() };
    let mut out = String::with_capacity(text.len());
    let (mut i, mut h) = (0, 0);
    while let Some(rel) = hay.get(h..).and_then(|x| x.find(&needle)) {
        let (hs, he) = (h + rel, h + rel + needle.len());
        let (start, end) = (pos(hs), pos(he));
        let next = text.get(end..).and_then(|t| t.chars().next());
        let ends_here = match next {
            None => true,
            Some(c) => c == '/' || c == '\\' || !(c.is_alphanumeric() || c == '_' || c == '-' || c == '.'),
        };
        out.push_str(text.get(i..start).unwrap_or_default());
        if ends_here {
            out.push_str(to);
        } else {
            out.push_str(text.get(start..end).unwrap_or_default());
        }
        i = end;
        h = he;
    }
    out.push_str(text.get(i..).unwrap_or_default());
    out
}

/// A path segment that is exactly `name`.
fn replace_segment(text: &str, name: &str, to: &str, windows: bool) -> String {
    let mut out = String::with_capacity(text.len());
    let mut seg = String::new();
    let flush = |seg: &mut String, out: &mut String| {
        let same = if windows { seg.to_lowercase() == name.to_lowercase() } else { seg == name };
        if same && !seg.is_empty() {
            out.push_str(to);
        } else {
            out.push_str(seg);
        }
        seg.clear();
    };
    let mut in_path = false;
    for c in text.chars() {
        if c == '/' || c == '\\' {
            if in_path {
                flush(&mut seg, &mut out);
            } else {
                out.push_str(&seg);
                seg.clear();
            }
            in_path = true;
            out.push(c);
        } else if c.is_whitespace() || "\"'`()[]{}<>,;".contains(c) {
            if in_path {
                flush(&mut seg, &mut out);
            } else {
                out.push_str(&seg);
                seg.clear();
            }
            in_path = false;
            out.push(c);
        } else {
            seg.push(c);
        }
    }
    if in_path {
        flush(&mut seg, &mut out);
    } else {
        out.push_str(&seg);
    }
    out
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;
    use crate::schedule::time::TableTz;

    fn places_mac() -> Places {
        Places { home: "/Users/someone".into(), local_app_data: None, user: Some("someone".into()), windows: false }
    }

    fn places_win() -> Places {
        Places {
            home: r"C:\Users\Someone".into(),
            local_app_data: Some(r"C:\Users\Someone\AppData\Local".into()),
            user: Some("Someone".into()),
            windows: true,
        }
    }

    #[test]
    fn paths_start_at_home_and_lose_the_user() {
        let m = places_mac();
        assert_eq!(shorten("/Users/someone/Library/Application Support/x", &m), "~/Library/Application Support/x");
        assert_eq!(shorten("/Users/someoneelse/x", &m), "/Users/someoneelse/x", "only the whole folder name");
        assert_eq!(shorten("/Volumes/someone/data.sqlite", &m), "/Volumes/<user>/data.sqlite");
        assert_eq!(shorten("someone wrote this", &m), "someone wrote this", "words outside paths stay");
        let w = places_win();
        assert_eq!(shorten(r"C:\Users\someone\AppData\Local\dev.dbclient.desktop", &w), r"%LOCALAPPDATA%\dev.dbclient.desktop");
        assert_eq!(shorten(r"C:\Users\Someone\.ssh\config", &w), r"%USERPROFILE%\.ssh\config");
        assert_eq!(shorten(r"D:\Backups\SOMEONE\x", &w), r"D:\Backups\<user>\x");
    }

    /// Windows compares paths without case. Letters whose lower case is longer or shorter (İ,
    /// the ohm sign) elsewhere in the text don't move where the path is found.
    #[test]
    fn paths_found_beside_letters_whose_lower_case_changes_length() {
        let w = places_win();
        // İ (U+0130) lower-cases to two letters, one byte longer; the ohm sign (U+2126) to ω, one
        // byte shorter: the text's length stays the same.
        assert_eq!(shorten_in_text("\u{130} C:\\Users\\Someone\\.ssh\\config \u{2126}", &w), "\u{130} %USERPROFILE%\\.ssh\\config \u{2126}");
        assert_eq!(shorten_in_text("\u{2126} c:\\users\\someone\\x \u{130}", &w), "\u{2126} %USERPROFILE%\\x \u{130}");
    }

    #[test]
    fn raw_messages_hide_passwords_and_paths() {
        let m = raw_message("could not open postgres://app:s3cret@db/x and /Users/someone/a.sqlite\npassword=hunter2;", &places_mac());
        assert!(!m.contains("s3cret") && !m.contains("hunter2"), "{m}");
        assert!(m.contains("~/a.sqlite"), "{m}");
        // Cut by characters: a long message ending in Chinese or emoji doesn't split one.
        let long = format!("{}客户😀", "x".repeat(MAX_MESSAGE - 1));
        let cut = raw_message(&long, &places_mac());
        assert!(cut.ends_with('…') && cut.chars().count() == MAX_MESSAGE + 1, "{cut}");
    }

    /// 1.17.0 (second blocking issue): a failed command that sent a password, or whose error
    /// holds one the rules can't hide, has no text attached; what they can hide is hidden;
    /// Redis' quoted arguments go.
    #[test]
    fn raw_text_with_a_password_is_withheld() {
        let pe = |message: &str, sent: &[&str]| PageError { message: Some(message.into()), sent: sent.iter().map(|s| s.to_string()).collect(), ..Default::default() };
        let m = places_mac();
        for (message, sent) in [
            ("syntax error at or near \"hunter2\"", "ALTER ROLE r117_x WITH PASSWORD hunter2"),
            ("You have an error in your SQL syntax; check the manual near 'USR r117_nobody IDENTIFIED BY 'hunter2'' at line 1", "ALTER USR r117_nobody IDENTIFIED BY 'hunter2'"),
            ("WRONGPASS invalid username-password pair or user is disabled.", "AUTH hunter2"),
            ("No role named nope@admin", "db.createUser({user: 'x', pwd: 'hunter2', roles: ['nope']})"),
            ("Command failed", "{\"createUser\":\"x\",\"pwd\":\"hunter2\"}"),
            ("near \"x\"", "postgres://app:hunter2@db/x"),
        ] {
            assert_eq!(raw_for(&pe(message, &[sent]), &m).as_deref(), Some(WITHHELD), "{sent}");
        }
        // Couldn't be read: withheld too.
        assert_eq!(raw_for(&PageError { unchecked: true, ..pe("timeout", &[]) }, &m).as_deref(), Some(WITHHELD));
        // 1.17.0: the text itself isn't read by the password rules (its own words aren't one);
        // what it repeats of the input is cut: a keyword mistyped further than the rules read
        // (two letters) hides a password from them, not from the server's echo.
        let got = raw_for(&pe("You have an error in your SQL syntax; check the manual near 'IDNETIFEID BY 'hunter2'' at line 1", &["ALTER USER u IDNETIFEID BY 'hunter2'"]), &m).unwrap();
        assert_eq!(got, "You have an error in your SQL syntax; check the manual near '\u{2026}' at line 1");
        let got = raw_for(&pe("syntax error at or near \"IDNETIFEID\"", &["ALTER ROLE app IDNETIFEID 'hunter2'"]), &m).unwrap();
        assert_eq!(got, "syntax error at or near \"\u{2026}\"");
        // Redis: a mistyped command's arguments (the password of a mistyped AUTH).
        let got = raw_for(&pe("ERR unknown command 'AHTU', with args beginning with: 'hunter2' ", &["AHTU hunter2"]), &m).unwrap();
        assert_eq!(got, "ERR unknown command 'AHTU', with args beginning with: \u{2026}");
        for message in [
            "password authentication failed for user \"app\"",
            "Access denied for user 'root'@'localhost' (using password: YES)",
            "NOAUTH Authentication required.",
            "column \"token\" does not exist",
        ] {
            assert_eq!(raw_for(&pe(message, &["SELECT 1"]), &m).as_deref(), Some(message));
        }
        // Nothing to hide: as before.
        assert_eq!(raw_for(&pe("relation \"users\" does not exist", &["SELECT * FROM users"]), &m).as_deref(), Some("relation \"users\" does not exist"));
        assert_eq!(raw_for(&pe("  ", &["AUTH hunter2"]), &m), None);
    }

    fn facts(tz: &TableTz) -> Facts<'_> {
        Facts {
            now_ms: 1_797_000_000_000,
            tz,
            app_name: "DBCubby".into(),
            version: "1.17.0".into(),
            build: "abc1234 · 2026-12-18".into(),
            os: "macOS 27.2".into(),
            arch: "arm64".into(),
            lang: Lang::Zh,
            lang_pref: LangPref::System,
            simple: true,
            data_dir: "~/Library/Application Support/dev.dbclient.desktop".into(),
            folder: None,
            passwords: PasswordStore::Keychain,
            connections: vec![
                Conn { id: "a".into(), kind: DbKind::Postgres, database: Some("shop".into()) },
                Conn { id: "b".into(), kind: DbKind::Sqlite, database: Some("客户.sqlite".into()) },
            ],
            settings: AppSettings::default(),
            reopen_tabs: true,
            ai_source: SourceKind::ClaudeCode,
            tasks: (2, 1),
            crash: Some(crash::Crash { at_ms: 1_796_900_000_000, version: "1.17.0".into(), build: "abc".into(), location: "src/x.rs:3:4".into(), thread: "main".into() }),
            app_errors: vec![Noted { at_ms: 1_796_999_000_000, feature: "openTabs".into(), code: "write".into() }],
            places: places_mac(),
        }
    }

    fn input(names: bool, raw: bool) -> Input {
        Input {
            names,
            raw,
            versions: HashMap::from([("a".to_owned(), "17.2".to_owned())]),
            databases: HashMap::from([("a".to_owned(), vec!["analytics".to_owned()])]),
            errors: vec![PageError {
                at_ms: 1_796_999_500_000,
                command: "table_save".into(),
                kind: "query".into(),
                code: Some("23505".into()),
                message: Some("duplicate key value (email)=(someone@example.com)".into()),
                place: Some("shop.public.orders".into()),
                sent: vec!["UPDATE orders SET email = 'someone@example.com' WHERE id = 1".into()],
                unchecked: false,
            }],
        }
    }

    #[test]
    fn names_and_raw_texts_only_when_ticked() {
        let tz = TableTz::fixed(11 * 3600);
        let f = facts(&tz);
        let plain = text(&f, &input(false, false));
        assert!(plain.contains("1. PostgreSQL 17.2"), "{plain}");
        // Not "not connected": Find in Database may have opened it on connections of its own.
        assert!(plain.contains("2. SQLite (not opened in the sidebar this session)"), "{plain}");
        assert!(plain.contains("table_save  query  23505"), "{plain}");
        assert!(plain.contains("(app) openTabs  write"), "{plain}");
        assert!(plain.contains("Interface: simple") && plain.contains("AI source: Claude Code"), "{plain}");
        assert!(plain.contains("at src/x.rs:3:4 (thread: main)"), "{plain}");
        assert!(plain.contains("(+11:00)"), "{plain}");
        for hidden in ["shop", "analytics", "客户", "orders", "someone@example.com"] {
            assert!(!plain.contains(hidden), "{hidden} without the boxes:\n{plain}");
        }
        let named = text(&f, &input(true, false));
        assert!(named.contains("databases: shop, analytics") && named.contains("databases: 客户.sqlite") && named.contains("on shop.public.orders"), "{named}");
        assert!(!named.contains("someone@example.com"));
        let raw = text(&f, &input(false, true));
        assert!(raw.contains("someone@example.com") && !raw.contains("shop.public.orders"), "{raw}");
    }

    /// 1.17.0's walks (Mac 4, Windows 14 and 19).
    #[test]
    fn codes_stay_readable_and_nothing_is_left_empty() {
        assert_eq!(code("1064 (42000)"), "1064 (42000)");
        assert_eq!(code("1054 (42S22)"), "1054 (42S22)");
        assert_eq!(code("23505"), "23505");
        assert_eq!(code("BACKUP_FAILED"), "BACKUP_FAILED");
        // Anything else is still cut down to a word: no text of a statement gets in this way.
        assert_eq!(code("1064 (secret words)"), "1064secretwords");
        assert_eq!(code("near 'hunter2' (42000)"), "nearhunter242000");
        let mut o = String::new();
        folder_lines(&mut o, &FolderView::default(), &places_mac());
        assert!(!o.contains("Folder:"), "{o}");
        let there = FolderView { folder: "/Users/ann/data".into(), ..Default::default() };
        folder_lines(&mut o, &there, &places_mac());
        assert!(o.contains("Folder: ~/data") || o.contains("Folder: /"), "{o}");
    }

    #[test]
    fn errors_newest_first_and_at_most_fifty() {
        let tz = TableTz::fixed(0);
        let f = facts(&tz);
        let mut inp = input(false, false);
        inp.errors = (0..60).map(|i| PageError { at_ms: 1_000_000 + i * 1000, command: format!("c{i}"), kind: "query".into(), ..Default::default() }).collect();
        let t = text(&f, &inp);
        let first = t.find("(app) openTabs").unwrap();
        assert!(first < t.find("  c59  ").unwrap(), "the app's error is newer");
        assert!(!t.contains("  c0  ") && t.contains("… and 11 older"), "{t}");
    }

    #[test]
    fn odd_text_from_the_window_stays_on_its_line() {
        let tz = TableTz::fixed(0);
        let f = facts(&tz);
        let mut inp = input(true, false);
        inp.errors[0].command = "x\n[Settings]\nfake".into();
        inp.errors[0].place = Some("a\nb".into());
        inp.versions.insert("a".into(), "17\n[Connections]".into());
        let t = text(&f, &inp);
        // Sections start a line; what the window sent can't start one.
        let sections: Vec<&str> = t.lines().filter(|l| l.starts_with('[')).collect();
        assert_eq!(sections.len(), 6, "{t}");
        assert!(t.contains("  xSettingsfake  "), "command names keep letters and digits only: {t}");
    }
}
