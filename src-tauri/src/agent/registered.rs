//! Which AI tools have this app registered, and with what path (1.15.1).
//!
//! The tools remember the full path of the program they start. The app used to be
//! `/Applications/DB Client.app`; it is `DBCubby.app` now, so a registration made before the
//! rename keeps starting the old copy, and stops working once that is deleted. [`scan`] only
//! reads the tools' configuration files; [`update`] changes one registration, and only when the
//! owner clicks 「更新」 and confirms what is shown.
//!
//! These are other programs' files: whatever isn't certain is left to the owner.
//!
//! - A registration is ours only with our path, our one argument and our bundle ([`is_ours`]).
//!   The old app's path anywhere else is only pointed out ([`PathState::Mentioned`]).
//! - Claude Code: its own `claude mcp remove` / `add` (`~/.claude.json` is never written here).
//! - Codex, Cursor, Claude Desktop have no such command everywhere: the one `command` value in
//!   their file is replaced, everything else stays byte for byte. The result must parse and
//!   differ from before in nothing but that value, else nothing is written.

#![deny(clippy::indexing_slicing, clippy::string_slice, clippy::unwrap_used, clippy::expect_used)]

use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value as Json;

use super::clients::{self, Env};
use crate::error::{DbError, DbResult};
use crate::renamed;

/// Configuration files above this are not read (`~/.claude.json` grows to some MB).
const MAX_BYTES: u64 = 64 * 1024 * 1024;
/// The end of the program's path; the same before and after the rename.
const TAIL: &str = ".app/Contents/MacOS/db-client";
/// Its only argument.
const ARG: &str = "--mcp";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Tool {
    ClaudeCode,
    Codex,
    Cursor,
    ClaudeDesktop,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum PathState {
    /// The program running now.
    Current,
    /// The app under its old name, still there.
    OldApp,
    /// Nothing at that path any more.
    Missing,
    /// Another copy of the app.
    Other,
    /// The file has the old app's path somewhere that isn't a registration this module knows:
    /// `server` and `program` are empty.
    Mentioned,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Registered {
    pub tool: Tool,
    /// The configuration file.
    pub file: String,
    /// The server's name there (`dbclient` unless the owner chose another).
    pub server: String,
    /// Claude Code: registered for this project folder only.
    pub project: Option<String>,
    pub program: String,
    pub state: PathState,
    /// [`update`] can change it, or for a project the same two `claude` commands run in its
    /// folder can; otherwise the owner edits the file.
    pub simple: bool,
}

fn file_of(tool: Tool, home: &Path) -> PathBuf {
    if crate::platform::WINDOWS && tool == Tool::ClaudeDesktop {
        return claude_desktop_windows(home);
    }
    match tool {
        Tool::ClaudeCode => home.join(".claude.json"),
        Tool::Codex => home.join(".codex/config.toml"),
        Tool::Cursor => home.join(".cursor/mcp.json"),
        Tool::ClaudeDesktop => home.join("Library/Application Support/Claude/claude_desktop_config.json"),
    }
}

/// `%APPDATA%\Claude`; the Store version of the app reads its own copy of that folder first (both
/// may be there: its "Edit Config" opens the other one).
fn claude_desktop_windows(home: &Path) -> PathBuf {
    let at = |folder: &str| home.join("AppData").join(folder).join("Claude").join("claude_desktop_config.json");
    Some(at("Local/Packages/Claude_pzs8sxrjxfjjc/LocalCache/Roaming")).filter(|p| p.is_file()).unwrap_or_else(|| at("Roaming"))
}

fn read(path: &Path) -> Option<String> {
    let m = std::fs::metadata(path).ok()?;
    if !m.is_file() || m.len() > MAX_BYTES {
        return None;
    }
    String::from_utf8(std::fs::read(path).ok()?).ok()
}

/// Our path, and our bundle: by its identifier, or by its name once it is gone.
fn is_ours(program: &str) -> bool {
    if crate::platform::WINDOWS {
        return is_ours_windows(program, |p| p.join("uninstall.exe").is_file(), |p| p.is_file());
    }
    let Some(app) = program.strip_suffix(TAIL).filter(|p| p.starts_with('/')) else {
        return false;
    };
    let app = PathBuf::from(format!("{app}.app"));
    if app.exists() {
        renamed::bundle_id_at(&app).is_some_and(|id| id == super::paths::identifier())
    } else {
        renamed::is_old_bundle(&app) || renamed::is_bundle_named(&app, &super::paths::product_name())
    }
}

/// `…\db-client.exe` next to our uninstaller, or in a folder with our name once it is gone.
fn is_ours_windows(program: &str, installed_in: impl Fn(&Path) -> bool, exists: impl Fn(&Path) -> bool) -> bool {
    let p = program.replace('/', r"\");
    let Some((dir, name)) = p.rsplit_once('\\') else { return false };
    if !name.eq_ignore_ascii_case("db-client.exe") || !(crate::platform::paths::is_drive(dir) || dir.starts_with(r"\\")) {
        return false;
    }
    if exists(Path::new(&p)) {
        installed_in(Path::new(dir))
    } else {
        dir.rsplit('\\').next().is_some_and(|d| d.eq_ignore_ascii_case(&super::paths::product_name()))
    }
}

pub fn state_of(program: &Path, exe: &Path) -> PathState {
    let same = program == exe
        || matches!((program.canonicalize(), exe.canonicalize()), (Ok(a), Ok(b)) if a == b);
    if same {
        PathState::Current
    } else if !program.is_file() {
        PathState::Missing
    } else if crate::platform::paths::bundle_of(program).is_some_and(|b| renamed::is_old_bundle(&b)) {
        PathState::OldApp
    } else {
        PathState::Other
    }
}

/// The old app's path in a text, outside of comment lines.
fn mentions_old(text: &str) -> bool {
    // It never had another name on Windows.
    if crate::platform::WINDOWS {
        return false;
    }
    text.lines().filter(|l| !["#", "//"].iter().any(|c| l.trim_start().starts_with(c))).any(|line| {
        // `\/` in JSON, `\ ` in a shell command.
        let line = line.replace('\\', "");
        let mut heads: Vec<&str> = line.split(TAIL).collect();
        heads.pop();
        heads.iter().any(|h| {
            let h = h.rsplit(['"', '\'']).next().unwrap_or("");
            let app = h.find('/').and_then(|at| h.get(at..)).unwrap_or("");
            renamed::is_old_bundle(Path::new(&format!("{app}.app"))) && is_ours(&format!("{app}{TAIL}"))
        })
    })
}

/// One registration in a configuration file.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Found {
    server: String,
    project: Option<String>,
    program: String,
    simple: bool,
}

/// Exactly what 「添加到 Claude Code」 writes, under a name `claude mcp add` takes: nothing is
/// lost by removing and adding.
fn plain_for_claude(name: &str, server: &Json) -> bool {
    !name.is_empty()
        && !name.starts_with('-')
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        && server.as_object().is_some_and(|o| {
            o.iter().all(|(k, v)| match k.as_str() {
                "command" | "args" => true,
                "env" => v.as_object().is_some_and(|e| e.is_empty()),
                "type" => v.as_str() == Some("stdio"),
                _ => false,
            })
        })
}

/// Adds the registrations in one `mcpServers`; true when another entry there has the old path.
fn json_servers(tool: Tool, servers: Option<&Json>, project: Option<&str>, out: &mut Vec<Found>) -> bool {
    let mut mentioned = false;
    for (name, s) in servers.and_then(Json::as_object).into_iter().flatten() {
        let only_arg = s.get("args").and_then(Json::as_array).is_some_and(|a| a.len() == 1 && a.iter().all(|v| v == ARG));
        match s.get("command").and_then(Json::as_str) {
            Some(program) if only_arg && is_ours(program) => out.push(Found {
                server: name.clone(),
                project: project.map(str::to_owned),
                program: program.to_owned(),
                simple: tool != Tool::ClaudeCode || plain_for_claude(name, s),
            }),
            _ => mentioned |= mentions_old(&s.to_string()),
        }
    }
    mentioned
}

/// A one-line TOML string at the start of `s` (basic or literal) and what follows it.
fn toml_string(s: &str) -> Option<(String, &str)> {
    if let Some(body) = s.strip_prefix('\'') {
        return body.split_once('\'').map(|(v, rest)| (v.to_owned(), rest));
    }
    let body = s.strip_prefix('"')?;
    let mut escaped = false;
    let end = body.find(|c| {
        let ends = c == '"' && !escaped;
        escaped = c == '\\' && !escaped;
        ends
    })?;
    // The escapes a path can need are JSON's; `\U…` and `\e` are not read.
    let v = serde_json::from_str(&format!("\"{}\"", body.get(..end)?)).ok()?;
    Some((v, body.get(end + 1..)?))
}

fn only_comment(s: &str) -> bool {
    let s = s.trim();
    s.is_empty() || s.starts_with('#')
}

/// `[mcp_servers.<name>]` → the name.
fn toml_server(line: &str) -> Option<String> {
    let s = line.trim_start().strip_prefix('[')?;
    let s = s.trim_start().strip_prefix("mcp_servers")?;
    let s = s.trim_start().strip_prefix('.')?.trim_start();
    let (name, rest) = if s.starts_with(['"', '\'']) {
        toml_string(s)?
    } else {
        let end = s.find(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '-'))?;
        (s.get(..end)?.to_owned(), s.get(end..)?)
    };
    let rest = rest.trim_start().strip_prefix(']')?;
    (!name.is_empty() && only_comment(rest)).then_some(name)
}

/// `<key> = <value>` → the rest of the line from the value on.
fn toml_value<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    Some(line.trim_start().strip_prefix(key)?.trim_start().strip_prefix('=')?.trim_start())
}

/// `["…", "…"]` finished on its line → the strings.
fn toml_strings(value: &str) -> Option<Vec<String>> {
    let mut rest = value.strip_prefix('[')?.trim_start();
    let mut out = Vec::new();
    while !rest.starts_with(']') {
        let (v, after) = toml_string(rest)?;
        out.push(v);
        rest = after.trim_start();
        match rest.strip_prefix(',') {
            Some(after) => rest = after.trim_start(),
            None if rest.starts_with(']') => {}
            None => return None,
        }
    }
    only_comment(rest.strip_prefix(']')?).then_some(out)
}

/// The registrations in `[mcp_servers.…]` tables, each with the line of its `command`. Read line
/// by line, which only holds without multi-line strings: a file with `"""` or `'''` anywhere, be
/// it in a comment, is the owner's to edit.
fn toml_servers(text: &str) -> Vec<(usize, Found)> {
    let multi = text.contains("\"\"\"") || text.contains("'''");
    let mut out = Vec::new();
    let mut server: Option<String> = None;
    let mut command: Option<(usize, String)> = None;
    // `None` inside: not finished on its line, so this can't tell what they are.
    let mut args: Option<Option<Vec<String>>> = None;
    // The last table ends like the others, at a `[`. An array's continuation line can start with
    // one too: the table ends early there, and what follows it is at most mentioned.
    for (i, line) in text.lines().chain(["["]).enumerate() {
        if line.trim_start().starts_with('[') {
            if let (Some(server), Some((at, program)), Some(args)) = (server.take(), command.take(), args.take()) {
                if args.as_ref().is_none_or(|a| *a == [ARG]) && is_ours(&program) {
                    out.push((at, Found { server, project: None, program, simple: args.is_some() && !multi }));
                }
            }
            (server, command, args) = (toml_server(line), None, None);
        } else if let Some(v) = toml_value(line, "args") {
            args = Some(toml_strings(v));
        } else if let Some((program, rest)) = toml_value(line, "command").and_then(toml_string) {
            command = only_comment(rest).then_some((i, program));
        }
    }
    out
}

/// The registrations in a file, and whether the old app's path is also somewhere else in it.
fn found_in(tool: Tool, text: &str) -> (Vec<Found>, bool) {
    if tool == Tool::Codex {
        let all = toml_servers(text);
        let mentioned = text.lines().enumerate().any(|(i, l)| !all.iter().any(|(at, _)| *at == i) && mentions_old(l));
        return (all.into_iter().map(|(_, f)| f).collect(), mentioned);
    }
    let mut out = Vec::new();
    let Ok(v) = serde_json::from_str::<Json>(text) else {
        // Comments in it, or damaged. Claude Code's also holds what was typed: not searched.
        return (out, tool != Tool::ClaudeCode && mentions_old(text));
    };
    let mut mentioned = json_servers(tool, v.get("mcpServers"), None, &mut out);
    if tool == Tool::ClaudeCode {
        for (dir, p) in v.get("projects").and_then(Json::as_object).into_iter().flatten() {
            mentioned |= json_servers(tool, p.get("mcpServers"), Some(dir), &mut out);
        }
    }
    (out, mentioned)
}

/// Every registration of the app in the tools' user configuration. Reads only.
pub fn scan(home: &Path, exe: &Path) -> Vec<Registered> {
    let mut out = Vec::new();
    for tool in [Tool::ClaudeCode, Tool::Codex, Tool::Cursor, Tool::ClaudeDesktop] {
        let path = file_of(tool, home);
        let Some(text) = read(&path) else { continue };
        let (found, mentioned) = found_in(tool, &text);
        let (file, writable) = (path.display().to_string(), writable(&path));
        out.extend(found.into_iter().map(|f| Registered {
            tool,
            file: file.clone(),
            state: state_of(Path::new(&f.program), exe),
            simple: f.simple && writable,
            server: f.server,
            project: f.project,
            program: f.program,
        }));
        if mentioned {
            let (server, program) = (String::new(), String::new());
            out.push(Registered { tool, file, server, project: None, program, state: PathState::Mentioned, simple: false });
        }
    }
    out
}

/// A file the owner made read-only (or locked in Finder), or one in such a folder, is theirs to
/// edit. Changes nothing.
fn writable(path: &Path) -> bool {
    crate::platform::folder_writable(path) && std::fs::OpenOptions::new().write(true).open(path).is_ok()
}

fn by_hand() -> DbError {
    DbError::config(trs!(AGENT_REGISTRATION_CHANGED)).with_hint(trs!(AGENT_REGISTRATION_BY_HAND))
}

/// `text` with the `command` of `server` changed from `old` to `new`; `None` when that can't be
/// done while keeping everything else as it is.
fn replace_json(text: &str, server: &str, old: &str, new: &str) -> Option<String> {
    let mut want: Json = serde_json::from_str(text).ok()?;
    let slot = want.get_mut("mcpServers")?.get_mut(server)?.get_mut("command")?;
    if slot.as_str() != Some(old) {
        return None;
    }
    *slot = Json::String(new.to_owned());
    let quoted = serde_json::to_string(old).ok()?;
    let new_quoted = serde_json::to_string(new).ok()?;
    // `\/` is a legal way to write `/`.
    for old_text in [quoted.clone(), quoted.replace('/', "\\/")] {
        for (at, _) in text.match_indices(old_text.as_str()) {
            let (head, tail) = (text.get(..at)?, text.get(at + old_text.len()..)?);
            let next = format!("{head}{new_quoted}{tail}");
            if serde_json::from_str::<Json>(&next).is_ok_and(|v| v == want) {
                return Some(next);
            }
        }
    }
    None
}

fn replace_toml(text: &str, server: &str, old: &str, new: &str) -> Option<String> {
    let mut want = toml_servers(text);
    let mut hits = want.iter_mut().filter(|(_, f)| f.server == server && f.program == old);
    let (at, found) = hits.next()?;
    if hits.next().is_some() {
        return None;
    }
    found.program = new.to_owned();
    let line = text.split_inclusive('\n').nth(*at)?;
    let value = toml_value(line, "command")?;
    let (_, rest) = toml_string(value)?;
    let start: usize = text.split_inclusive('\n').take(*at).map(str::len).sum::<usize>() + line.len() - value.len();
    let end = start + value.len() - rest.len();
    let next = format!("{}{}{}", text.get(..start)?, serde_json::to_string(new).ok()?, text.get(end..)?);
    // Read back: the same tables, with only this value changed.
    (toml_servers(&next) == want).then_some(next)
}

/// Replaces the file's content in one step, keeping its permissions; a link stays a link. The
/// file may hold keys: the temporary one is the owner's alone from the start.
fn write_back(path: &Path, text: &str) -> DbResult<()> {
    let real = path.canonicalize()?;
    let perms = std::fs::metadata(&real)?.permissions();
    let id = uuid::Uuid::new_v4().simple().to_string();
    let tmp = real.with_extension(format!("dbc-{id}"));
    let mut f = crate::platform::create_private(&tmp)?;
    let done = f
        .write_all(text.as_bytes())
        .and_then(|()| f.sync_all())
        .and_then(|()| f.set_permissions(perms))
        .and_then(|()| crate::platform::replace_file(&tmp, &real));
    if done.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    Ok(done?)
}

/// Points the registration `server` of `tool`, which now says `old`, at this program. The owner
/// has seen the old and the new path. Everything is looked at again here: refused when the file
/// says something else by now, or isn't certain.
pub fn update(env: &Env, tool: Tool, server: &str, old: &str) -> DbResult<()> {
    clients::can_register(env)?;
    let new = env.exe.display().to_string();
    let file = file_of(tool, &env.home);
    let text = read(&file).filter(|_| writable(&file)).ok_or_else(by_hand)?;
    let (found, _) = found_in(tool, &text);
    if !found.iter().any(|f| f.simple && f.project.is_none() && f.server == server && f.program == old) {
        return Err(by_hand());
    }
    if tool == Tool::ClaudeCode {
        return clients::replace_in_claude(env, server, old, &new);
    }
    let next = match tool {
        Tool::Codex => replace_toml(&text, server, old, &new),
        _ => replace_json(&text, server, old, &new),
    }
    .ok_or_else(by_hand)?;
    // The tool may have written its file since.
    if read(&file).as_deref() != Some(text.as_str()) {
        return Err(by_hand());
    }
    write_back(&file, &next)
}

#[cfg(test)]
#[cfg(unix)]
#[path = "registered_tests.rs"]
mod cases;

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod windows_tests {
    use super::*;

    /// The Store version's own copy is the one it reads, also when the usual one is there.
    #[test]
    fn the_store_version_reads_its_own_copy() {
        let h = std::env::temp_dir().join(format!("win_reg_{}", uuid::Uuid::new_v4().simple()));
        let put = |p: &Path| {
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, "{}").unwrap();
        };
        let usual = h.join("AppData").join("Roaming").join("Claude").join("claude_desktop_config.json");
        let store = h.join("AppData/Local/Packages/Claude_pzs8sxrjxfjjc/LocalCache/Roaming/Claude/claude_desktop_config.json");
        assert_eq!(claude_desktop_windows(&h), usual);
        put(&usual);
        assert_eq!(claude_desktop_windows(&h), usual);
        put(&store);
        assert_eq!(claude_desktop_windows(&h), store);
        std::fs::remove_dir_all(h).unwrap();
    }

    #[test]
    fn our_program_on_windows() {
        let ours = |p: &str, installed: bool, there: bool| is_ours_windows(p, |_| installed, |_| there);
        for yes in [r"C:\Users\x\AppData\Local\DBCubby\db-client.exe", r"c:/users/x/appdata/local/dbcubby/DB-Client.EXE", r"\\srv\apps\DBCubby\db-client.exe"] {
            assert!(ours(yes, true, true) && ours(yes, false, false), "{yes}");
            assert!(!ours(yes, false, true), "somebody else's program of that name: {yes}");
        }
        assert!(ours(r"D:\tools\db-client.exe", true, true));
        for no in [r"D:\tools\db-client.exe", "db-client.exe", r"DBCubby\db-client.exe", r"C:\x\DBCubby\other.exe", "/Applications/DBCubby.app/Contents/MacOS/db-client"] {
            assert!(!ours(no, true, false), "{no}");
        }
    }

    /// Backslashes are written as JSON and TOML want them, and read back as the same path.
    #[cfg(windows)]
    #[test]
    fn a_moved_program_is_changed_in_each_file() {
        let h = std::env::temp_dir().join(format!("win_reg_{}", uuid::Uuid::new_v4().simple()));
        let old = r"C:\Old Place\DBCubby\db-client.exe";
        let new = r"C:\Users\A B\AppData\Local\DBCubby\db-client.exe";
        let env = Env { home: h.clone(), exe: PathBuf::from(new), claude: None };
        let json = format!("{{\n  \"mcpServers\": {{\"dbclient\": {{\"command\": {}, \"args\": [\"--mcp\"]}}}}\n}}\n", serde_json::to_string(old).unwrap());
        let toml = format!("# mine\r\n[mcp_servers.dbclient]\r\ncommand = '{old}'\r\nargs = [\"--mcp\"]\r\n");
        for (tool, text) in [(Tool::Cursor, &json), (Tool::ClaudeDesktop, &json), (Tool::Codex, &toml)] {
            let p = file_of(tool, &h);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, text).unwrap();
            update(&env, tool, "dbclient", old).unwrap();
            let after = std::fs::read_to_string(&p).unwrap();
            assert!(after.contains(&serde_json::to_string(new).unwrap()), "{after}");
            let found = scan(&h, Path::new(new));
            assert!(found.iter().any(|r| r.tool == tool && r.program == new && r.state == PathState::Current), "{found:?}");
        }
        std::fs::remove_dir_all(h).unwrap();
    }
}

#[cfg(test)]
#[cfg(unix)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    const OLD: &str = "/Applications/DB Client.app/Contents/MacOS/db-client";
    const NEW: &str = "/Applications/DBCubby.app/Contents/MacOS/db-client";

    pub fn home() -> PathBuf {
        let d = std::env::temp_dir().join(format!("n1151a_reg_{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    pub fn put(home: &Path, tool: Tool, text: impl AsRef<[u8]>) -> PathBuf {
        let p = file_of(tool, home);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, text).unwrap();
        p
    }

    /// A bundle with an executable file, `<dir>/<name>.app/Contents/MacOS/db-client`.
    pub fn app(dir: &Path, name: &str, identifier: &str) -> PathBuf {
        let p = dir.join(format!("{name}.app/Contents/MacOS/db-client"));
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, "x").unwrap();
        let plist = format!("<?xml version=\"1.0\"?><plist version=\"1.0\"><dict><key>CFBundleIdentifier</key><string>{identifier}</string></dict></plist>");
        std::fs::write(dir.join(format!("{name}.app/Contents/Info.plist")), plist).unwrap();
        p
    }

    #[test]
    fn path_states() {
        let h = home();
        let (old, new, copy) = (app(&h, "DB Client", "x"), app(&h, "DBCubby", "x"), app(&h, "DBCubby 2", "x"));
        assert_eq!(state_of(&new, &new), PathState::Current);
        assert_eq!(state_of(&old, &new), PathState::OldApp);
        assert_eq!(state_of(&copy, &new), PathState::Other);
        std::fs::remove_dir_all(h.join("DB Client.app")).unwrap();
        assert_eq!(state_of(&old, &new), PathState::Missing);
        // A link to the running program is the running program.
        std::os::unix::fs::symlink(&new, h.join("db-client")).unwrap();
        assert_eq!(state_of(&h.join("db-client"), &new), PathState::Current);
        std::fs::remove_dir_all(h).unwrap();
    }

    #[test]
    fn scans_every_tool() {
        let h = home();
        assert!(scan(&h, Path::new(NEW)).is_empty());
        put(&h, Tool::ClaudeCode, format!(r#"{{"numStartups": 3, "mcpServers": {{"dbclient": {{"type": "stdio", "command": "{OLD}", "args": ["--mcp"], "env": {{}}}}, "other": {{"command": "npx", "args": ["x"]}}}}, "projects": {{"/p": {{"mcpServers": {{"db": {{"command": "{OLD}", "args": ["--mcp"]}}}}}}, "/q": {{}}}}}}"#));
        put(&h, Tool::Codex, format!("[mcp_servers.dbclient]\ncommand = \"{OLD}\"\nargs = [\"--mcp\"]\n"));
        put(&h, Tool::Cursor, format!(r#"{{"mcpServers": {{"my-db": {{"command": "{NEW}", "args": ["--mcp"]}}}}}}"#));
        // Comments: not JSON, still pointed out.
        put(&h, Tool::ClaudeDesktop, format!("{{\n  // mine\n  \"mcpServers\": {{\"dbclient\": {{\"command\": \"{OLD}\"}}}}\n}}"));
        let r = scan(&h, Path::new(NEW));
        let brief: Vec<_> = r.iter().map(|x| (x.tool, x.server.as_str(), x.project.as_deref(), x.program.as_str(), x.simple)).collect();
        assert_eq!(
            brief,
            [
                (Tool::ClaudeCode, "dbclient", None, OLD, true),
                (Tool::ClaudeCode, "db", Some("/p"), OLD, true),
                (Tool::Codex, "dbclient", None, OLD, true),
                (Tool::Cursor, "my-db", None, NEW, true),
                (Tool::ClaudeDesktop, "", None, "", false),
            ]
        );
        assert_eq!((r[3].state, r[4].state), (PathState::Current, PathState::Mentioned));
        std::fs::remove_dir_all(h).unwrap();
    }

    #[test]
    fn only_our_program_with_our_argument() {
        let h = home();
        let id = crate::agent::paths::identifier();
        let ours = app(&h, "Renamed by me", &id);
        let theirs = app(&h, "DB Client", "com.example.other");
        let path = |p: &Path| p.display().to_string();
        assert!(is_ours(&path(&ours)) && !is_ours(&path(&theirs)));
        // Gone: by the name.
        for (name, yes) in [("DB Client", true), ("DB Client 2", true), ("DBCubby", true), ("DBCubby 12", true), ("DBCubby Pro", false), ("PG Tool", false)] {
            assert_eq!(is_ours(&format!("/gone/{name}{TAIL}")), yes, "{name}");
        }
        assert!(!is_ours("db-client") && !is_ours("/usr/local/bin/db-client") && !is_ours(&format!("x/DB Client{TAIL}")));
        // Only `--mcp`, and nothing but `--mcp`.
        for args in ["", r#", "args": []"#, r#", "args": ["serve"]"#, r#", "args": ["--mcp", "--x"]"#, r#", "args": "--mcp""#] {
            for (p, mentioned) in [(OLD.to_owned(), true), (path(&ours), false), (path(&theirs), false)] {
                let t = format!(r#"{{"mcpServers": {{"dbclient": {{"command": "{p}"{args}}}}}}}"#);
                assert_eq!(found_in(Tool::Cursor, &t), (vec![], mentioned), "{t}");
                assert_eq!(found_in(Tool::ClaudeCode, &t), (vec![], mentioned), "{t}");
            }
        }
        std::fs::remove_dir_all(h).unwrap();
    }

    #[test]
    fn what_claude_code_would_lose_is_not_added_again() {
        for (name, more, simple) in [("db-1_a", "", true), ("dbclient", r#", "env": {}, "type": "stdio""#, true), ("dbclient", r#", "env": {"A": "1"}"#, false), ("dbclient", r#", "timeout": 5"#, false), ("my db", "", false), ("db.client", "", false), ("-x", "", false), ("é", "", false)] {
            let t = format!(r#"{{"mcpServers": {{"{name}": {{"command": "{OLD}", "args": ["--mcp"]{more}}}}}}}"#);
            assert_eq!(found_in(Tool::ClaudeCode, &t).0[0].simple, simple, "{t}");
        }
    }

    #[test]
    fn toml_forms() {
        let one = |t: &str| {
            let (found, mentioned) = found_in(Tool::Codex, &t.replace("OLD", OLD));
            (found.into_iter().map(|f| (f.server, f.program, f.simple)).collect::<Vec<_>>(), mentioned)
        };
        let hit = |s: &str, simple: bool| (vec![(s.to_owned(), OLD.to_owned(), simple)], false);
        assert_eq!(one("[mcp_servers.dbclient]\ncommand = \"OLD\" # old\nargs = [\"--mcp\"]\n"), hit("dbclient", true));
        assert_eq!(one("[ mcp_servers . \"my db\" ] # x\n  args=[ '--mcp', ] # y\r\n  command='OLD'\r\n"), hit("my db", true));
        // Arguments over several lines: theirs to edit. Others, or none: not ours.
        assert_eq!(one("[mcp_servers.dbclient]\ncommand = \"OLD\"\nargs = [\n  \"--mcp\",\n]\n"), hit("dbclient", false));
        for args in ["", "args = []", "args = [\"serve\"]", "args = [\"--mcp\", \"-v\"]"] {
            assert_eq!(one(&format!("[mcp_servers.dbclient]\ncommand = \"OLD\"\n{args}\n")), (vec![], true), "{args}");
        }
        // Written another way, in another table, in a value or after one: pointed out.
        for t in ["[mcp_servers]\ndbclient = { command = \"OLD\", args = [\"--mcp\"] }\n", "mcp_servers.dbclient.command = \"OLD\"\n", "[mcp_servers.dbclient.env]\ncommand = \"OLD\"\nargs = [\"--mcp\"]\n", "notify = [\"OLD\", \"--x\"]\n", "model = \"x\" # was 'OLD'\n"] {
            assert_eq!(one(t), (vec![], true), "{t}");
        }
        assert_eq!(one("# command = \"OLD\"\n[mcp_servers.dbclient]\n"), (vec![], false));
        for odd in ["[", "[mcp_servers.", "[mcp_servers.\"", "command", "args = [", "[mcp_servers.a]\ncommand = \"\\", "[mcp_servers.a]\ncommand = \"/é", "'''", "[mcp_servers.é]"] {
            let _ = one(odd);
        }
    }

    pub fn env(home: &Path) -> Env {
        Env { home: home.to_owned(), exe: PathBuf::from(NEW), claude: None }
    }

    #[test]
    fn codex_update_changes_one_value() {
        let h = home();
        let before = format!("# my settings\r\nmodel = \"gpt\"\n\n[mcp_servers.other]\ncommand = \"npx\"\nargs = [\n  \"a\",\n]\n\n[mcp_servers.dbclient]\ncommand   = '{OLD}'   # db\nargs = [\"--mcp\"]\nstartup_timeout_sec = 20\n\n[mcp_servers.copy]\ncommand = \"{OLD}\"\nargs = [\"--mcp\"]\n");
        let p = put(&h, Tool::Codex, &before);
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600)).unwrap();
        update(&env(&h), Tool::Codex, "dbclient", OLD).unwrap();
        let after = std::fs::read_to_string(&p).unwrap();
        assert_eq!(after, before.replace(&format!("'{OLD}'"), &format!("\"{NEW}\"")));
        assert_eq!(std::fs::metadata(&p).unwrap().permissions().mode() & 0o777, 0o600);
        // Only one file is left behind.
        assert_eq!(std::fs::read_dir(p.parent().unwrap()).unwrap().count(), 1);
        // Clicked again: the file no longer says the old path.
        assert!(update(&env(&h), Tool::Codex, "dbclient", OLD).is_err());
        assert_eq!(std::fs::read_to_string(&p).unwrap(), after);
        std::fs::remove_dir_all(h).unwrap();
    }

    #[test]
    fn json_update_changes_one_value() {
        let h = home();
        // The same text also appears earlier, in another server's arguments; `\/` in the value.
        let esc = OLD.replace('/', "\\/");
        let before = format!("{{\n\t\"theme\": \"{OLD}\",\n\t\"mcpServers\": {{\n\t\t\"b\": {{\"command\": \"sh\", \"args\": [\"{OLD}\"]}},\n\t\t\"dbclient\": {{ \"args\": [\"--mcp\"], \"command\": \"{esc}\" , \"env\": {{\"A\": \"1\"}}}}\n\t}},\n\t\"n\": 1.50\n}}\n");
        let real = h.join("dotfiles.json");
        std::fs::write(&real, &before).unwrap();
        let p = file_of(Tool::Cursor, &h);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&real, &p).unwrap();
        update(&env(&h), Tool::Cursor, "dbclient", OLD).unwrap();
        assert!(std::fs::symlink_metadata(&p).unwrap().file_type().is_symlink(), "the link stays");
        assert_eq!(std::fs::read_to_string(&real).unwrap(), before.replace(&esc, NEW));
        // The plain form, with the same text first elsewhere.
        let t = before.replace(&esc, OLD);
        let n = replace_json(&t, "dbclient", OLD, NEW).unwrap();
        assert_eq!(n.matches(NEW).count(), 1);
        assert!(n.contains(&format!("\"command\": \"{NEW}\"")));
        std::fs::remove_dir_all(h).unwrap();
    }
}
