//! Setting up agent clients: the program path they start (`<app>/Contents/MacOS/db-client
//! --mcp`), Claude Code's `claude mcp add` / `remove` (run only after the owner confirms the
//! command shown), whether it is already added (read from `~/.claude.json`, never written), and
//! configuration snippets for Cursor, Codex and Claude Desktop.

use std::path::{Path, PathBuf};
use std::process::Command;

use serde::Serialize;
use serde_json::{json, Value as Json};

use super::registered::{self, PathState, Registered};
use crate::error::{DbError, DbResult};

/// The server name in the clients' configuration.
pub const SERVER_NAME: &str = "dbclient";

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ClientsInfo {
    /// The program clients start.
    pub program: String,
    /// The app is in /Applications or ~/Applications (clients and notifications need it).
    pub installed: bool,
    /// What to do first, when not.
    pub warning: Option<String>,
    pub claude_path: Option<String>,
    pub claude_added: bool,
    /// The commands shown before running.
    pub add_command: Option<String>,
    pub remove_command: Option<String>,
    pub cursor: String,
    pub codex: String,
    pub claude_desktop: String,
    /// A development build: the one-click add / remove is off (it would write the dev
    /// build's path into the owner's real Claude Code settings, or remove the release's).
    pub dev_build: bool,
    /// Where the app is registered now, and whether that path is still right (1.15.1).
    pub registered: Vec<Registered>,
}

/// Development builds never change Claude Code's settings by themselves.
fn dev_build() -> bool {
    cfg!(debug_assertions) && !cfg!(test) && dev_home().is_none()
}

/// Development builds only: `DBCLIENT_DEV_AGENT_HOME=<folder>` is the home folder the AI tools'
/// settings are read from and written to, so a walkthrough can use 「更新」 without touching the
/// owner's. Compiled out of release builds.
#[cfg(debug_assertions)]
fn dev_home() -> Option<PathBuf> {
    std::env::var_os("DBCLIENT_DEV_AGENT_HOME").filter(|v| !v.is_empty()).map(PathBuf::from)
}

#[cfg(not(debug_assertions))]
fn dev_home() -> Option<PathBuf> {
    None
}

/// Where things are; tests point them at temporary files.
#[derive(Debug, Clone)]
pub struct Env {
    pub home: PathBuf,
    pub exe: PathBuf,
    /// Found `claude`, or the one tests give.
    pub claude: Option<PathBuf>,
}

impl Env {
    pub fn current() -> Self {
        let claude = find_claude(&super::paths::home());
        Self { claude, ..Self::files_only() }
    }

    /// Without looking for `claude` (which may ask a login shell): enough to read the files.
    pub fn files_only() -> Self {
        Self {
            home: dev_home().unwrap_or_else(super::paths::home),
            exe: std::env::current_exe().unwrap_or_default(),
            claude: None,
        }
    }
}

/// `claude` in the usual install places, then the login shell's PATH, then the copies other
/// apps bring along (the Claude desktop app's, an agent manager's), newest version first.
pub fn find_claude(home: &Path) -> Option<PathBuf> {
    if crate::platform::WINDOWS {
        let var = |k: &str| std::env::var_os(k).map(PathBuf::from).filter(|p| p.is_absolute());
        let path: Vec<PathBuf> = std::env::var_os("PATH").map(|p| std::env::split_paths(&p).collect()).unwrap_or_default();
        let found = windows_claude(home, var("APPDATA"), var("LOCALAPPDATA"), &path);
        return found.into_iter().find(|p| is_executable(p));
    }
    let candidates = [
        home.join(".local/bin/claude"),
        home.join(".claude/local/claude"),
        PathBuf::from("/opt/homebrew/bin/claude"),
        PathBuf::from("/usr/local/bin/claude"),
        home.join(".npm-global/bin/claude"),
        home.join(".bun/bin/claude"),
    ];
    if let Some(p) = candidates.iter().find(|p| is_executable(p)) {
        return Some(p.clone());
    }
    let mut shells = vec!["/bin/zsh".to_owned()];
    if let Ok(sh) = std::env::var("SHELL") {
        if !sh.is_empty() && sh != "/bin/zsh" {
            shells.insert(0, sh);
        }
    }
    for shell in shells {
        if let Some(p) = Command::new(&shell)
            .args(["-l", "-c", "command -v claude"])
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .output()
            .ok()
            .filter(|o| o.status.success())
            .and_then(|o| {
                String::from_utf8_lossy(&o.stdout)
                    .lines()
                    .map(|l| PathBuf::from(l.trim()))
                    .find(|p| p.is_absolute() && is_executable(p))
            })
        {
            return Some(p);
        }
    }
    bundled_claude(home)
}

/// Windows: the places `claude` may be, best first: the installer's, npm's, winget's, the folders
/// of PATH (absolute ones only), the Claude desktop app's newest. Programs before npm's `.cmd`
/// scripts: a script can't be given arguments with line breaks (`ai::providers` needs them).
fn windows_claude(home: &Path, roaming: Option<PathBuf>, local: Option<PathBuf>, path: &[PathBuf]) -> Vec<PathBuf> {
    let roaming = roaming.unwrap_or_else(|| home.join("AppData/Roaming"));
    let local = local.unwrap_or_else(|| home.join("AppData/Local"));
    let path = || path.iter().filter(|p| p.is_absolute());
    let npm = roaming.join("npm");
    let mut out = vec![
        home.join(".local/bin/claude.exe"),
        home.join(".claude/local/claude.exe"),
        npm.join("node_modules/@anthropic-ai/claude-code/bin/claude.exe"),
        local.join("Microsoft/WinGet/Links/claude.exe"),
        home.join(".bun/bin/claude.exe"),
    ];
    out.extend(path().map(|d| d.join("claude.exe")));
    out.extend(newest_claude(&roaming.join("Claude/claude-code")));
    out.push(npm.join("claude.cmd"));
    out.extend(path().map(|d| d.join("claude.cmd")));
    out
}

/// `<version>/claude.exe`, or one folder deeper, newest version first.
fn newest_claude(dir: &Path) -> Vec<PathBuf> {
    let dirs = |p: &Path| -> Vec<PathBuf> {
        std::fs::read_dir(p).map(|r| r.flatten().map(|e| e.path()).filter(|p| p.is_dir()).collect()).unwrap_or_default()
    };
    let mut versions: Vec<(Vec<u64>, PathBuf)> = dirs(dir)
        .into_iter()
        .map(|p| {
            let name = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            (name.split(['.', '-']).map(|x| x.parse().unwrap_or(0)).collect(), p)
        })
        .collect();
    versions.sort_by(|a, b| b.0.cmp(&a.0));
    let places = versions.iter().flat_map(|(_, v)| std::iter::once(v.clone()).chain(dirs(v)));
    places.map(|d| d.join("claude.exe")).filter(|p| p.is_file()).collect()
}

/// Copies of `claude` other apps keep: the Claude desktop app's
/// (`~/Library/Application Support/Claude/claude-code/<version>/<id>/claude.app/Contents/MacOS/claude`)
/// and agent managers' (`~/Library/Application Support/<app>/agent-runtimes/claude/<version>/claude`).
pub fn bundled_claude(home: &Path) -> Option<PathBuf> {
    let support = home.join("Library/Application Support");
    let mut found: Vec<(Vec<u64>, PathBuf)> = Vec::new();
    let dirs = |p: &Path| -> Vec<PathBuf> {
        std::fs::read_dir(p)
            .map(|r| {
                r.flatten()
                    .map(|e| e.path())
                    .filter(|p| p.is_dir())
                    .collect()
            })
            .unwrap_or_default()
    };
    let version = |p: &Path| -> Vec<u64> {
        p.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("")
            .split(['.', '-'])
            .map(|x| x.parse().unwrap_or(0))
            .collect()
    };
    for v in dirs(&support.join("Claude/claude-code")) {
        for id in dirs(&v) {
            let p = id.join("claude.app/Contents/MacOS/claude");
            if is_executable(&p) {
                found.push((version(&v), p));
            }
        }
    }
    for app in dirs(&support) {
        for v in dirs(&app.join("agent-runtimes/claude")) {
            let p = v.join("claude");
            if is_executable(&p) {
                found.push((version(&v), p));
            }
        }
    }
    found.sort_by(|a, b| b.0.cmp(&a.0));
    found.into_iter().next().map(|(_, p)| p)
}

use crate::platform::is_executable;
pub use crate::platform::installed_at;

/// Shell-style quoting for showing a command.
pub fn shell_quote(s: &str) -> String {
    if crate::platform::WINDOWS {
        return crate::platform::paths::quote_windows(s);
    }
    if !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_./=:@".contains(c))
    {
        s.to_owned()
    } else {
        format!("'{}'", s.replace('\'', r"'\''"))
    }
}

pub fn add_args(program: &str) -> Vec<String> {
    add_args_as(SERVER_NAME, program)
}

fn add_args_as(server: &str, program: &str) -> Vec<String> {
    [
        "mcp",
        "add",
        "--scope",
        "user",
        server,
        "--",
        program,
        "--mcp",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect()
}

pub fn remove_args() -> Vec<String> {
    remove_args_as(SERVER_NAME)
}

fn remove_args_as(server: &str) -> Vec<String> {
    ["mcp", "remove", "--scope", "user", server]
        .iter()
        .map(|s| s.to_string())
        .collect()
}

fn show(claude: &Path, args: &[String]) -> String {
    if crate::platform::WINDOWS {
        let program = shell_quote(&claude.display().to_string());
        // PowerShell takes a quoted path for a text unless told to run it.
        let program = if program.starts_with('"') { format!("& {program}") } else { program };
        return std::iter::once(program).chain(args.iter().map(|a| shell_quote(a))).collect::<Vec<_>>().join(" ");
    }
    std::iter::once(claude.display().to_string())
        .chain(args.iter().cloned())
        .map(|a| shell_quote(&a))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Whether Claude Code already has the server (user scope), from `~/.claude.json` (read only).
pub fn claude_added(home: &Path) -> bool {
    std::fs::read(home.join(".claude.json"))
        .ok()
        .and_then(|b| serde_json::from_slice::<Json>(&b).ok())
        .is_some_and(|v| {
            v.get("mcpServers")
                .and_then(|m| m.get(SERVER_NAME))
                .is_some()
        })
}

pub fn info(env: &Env) -> ClientsInfo {
    let program = env.exe.display().to_string();
    let installed = installed_at(&env.exe, &env.home);
    let warning = if cfg!(debug_assertions) {
        Some(trs!(AGENT_DEVELOPMENT_BUILD_CLIENT_USE_PATH).to_owned())
    } else if !installed {
        Some(trs!(AGENT_DRAG_DB_CLIENT_INTO_APPLICATIONS_FOLDER).to_owned())
    } else {
        None
    };
    let entry = json!({"command": program, "args": ["--mcp"]});
    let cursor = serde_json::to_string_pretty(&json!({"mcpServers": {SERVER_NAME: entry}}))
        .unwrap_or_default();
    let codex = format!(
        "[mcp_servers.{SERVER_NAME}]\ncommand = {}\nargs = [\"--mcp\"]\n",
        serde_json::to_string(&program).unwrap_or_default()
    );
    ClientsInfo {
        add_command: env.claude.as_ref().map(|c| show(c, &add_args(&program))),
        remove_command: env.claude.as_ref().map(|c| show(c, &remove_args())),
        claude_path: env.claude.as_ref().map(|c| c.display().to_string()),
        claude_added: claude_added(&env.home),
        program,
        installed,
        warning,
        claude_desktop: cursor.clone(),
        cursor,
        codex,
        dev_build: dev_build(),
        registered: registered_now(env),
    }
}

/// Registrations as the settings show them. A development build isn't what they should point at,
/// so it only reports the ones that are wrong for any build.
pub fn registered_now(env: &Env) -> Vec<Registered> {
    let mut list = registered::scan(&env.home, &env.exe);
    if dev_build() {
        list.retain(|r| r.state != PathState::Other);
    }
    list
}

/// Refuses to write this program's path into another tool's settings when it isn't a path to
/// rely on: a development build, or a copy not in the Applications folder.
pub fn can_register(env: &Env) -> DbResult<()> {
    if dev_build() {
        return Err(
            DbError::config(trs!(AGENT_DEVELOPMENT_BUILDS_CANT_ADDED_CLAUDE))
                .with_hint(trs!(AGENT_ADD_RELEASE_BUILD_DB_CLIENT)),
        );
    }
    if !cfg!(debug_assertions) && !installed_at(&env.exe, &env.home) && !cfg!(test) {
        return Err(DbError::config(trs!(
            AGENT_DRAG_DB_CLIENT_INTO_APPLICATIONS
        )));
    }
    Ok(())
}

/// What Claude Code's user configuration says about one server right now.
#[derive(PartialEq)]
enum Entry {
    Absent,
    /// Its program; empty for an entry without one.
    Program(String),
    /// The file couldn't be read: it may be there or not.
    Unknown,
}

fn claude_entry(home: &Path, server: &str) -> Entry {
    let file = std::fs::read(home.join(".claude.json")).ok();
    let Some(Json::Object(v)) = file.and_then(|b| serde_json::from_slice(&b).ok()) else {
        return Entry::Unknown;
    };
    match v.get("mcpServers").and_then(|m| m.get(server)) {
        None => Entry::Absent,
        Some(s) => Entry::Program(s.get("command").and_then(Json::as_str).unwrap_or_default().to_owned()),
    }
}

/// Claude Code has no "change": removes `server` and adds it with the new path; when that fails,
/// the old one again. What is said afterwards is what its file says then, not what the commands
/// returned: `add` can fail after writing.
pub fn replace_in_claude(env: &Env, server: &str, old: &str, new: &str) -> DbResult<()> {
    check_help(env)?;
    let claude = env
        .claude
        .as_ref()
        .ok_or_else(|| DbError::config(trs!(AGENT_CLAUDE_COMMAND_WASNT_FOUND)))?;
    let now = || claude_entry(&env.home, server);
    let add = add_args_as(server, new);
    let mut done = run(claude, &remove_args_as(server), &env.home);
    if done.is_ok() {
        done = run(claude, &add, &env.home);
        if now() == Entry::Absent {
            let _ = run(claude, &add_args_as(server, old), &env.home);
        }
    }
    let said = done.err().map(|e| e.detail.unwrap_or(e.message)).unwrap_or_default();
    match now() {
        Entry::Program(p) if p == new => Ok(()),
        Entry::Program(p) if p == old => Err(DbError::config(trs!(AGENT_REGISTRATION_KEPT)).with_detail(said)),
        Entry::Absent => Err(DbError::config(tr!(AGENT_REGISTRATION_LOST, server))
            .with_detail(said)
            .with_hint(tr!(AGENT_REGISTRATION_ADD_AGAIN, command = show(claude, &add)))),
        // Somebody else's path by now, or not readable: no command, the name may be taken.
        _ => Err(DbError::config(trs!(AGENT_REGISTRATION_UNCLEAR)).with_detail(said)),
    }
}

fn run(claude: &Path, args: &[String], home: &Path) -> DbResult<String> {
    let dir = claude
        .parent()
        .map(|p| p.display().to_string())
        .unwrap_or_default();
    let mut cmd = Command::new(claude);
    if crate::platform::WINDOWS {
        let path = std::env::var("PATH").unwrap_or_default();
        cmd.env("USERPROFILE", home).env("PATH", format!("{dir};{path}"));
        // npm's `claude.cmd` starts `node`, which Windows looks for in the current folder first:
        // that may be a project somebody else filled.
        if let Some(d) = claude.parent() {
            cmd.current_dir(d);
        }
    } else {
        cmd.env("PATH", format!("{dir}:/usr/local/bin:/opt/homebrew/bin:/usr/bin:/bin"));
    }
    let out = crate::platform::no_window(&mut cmd)
        .args(args)
        .env("HOME", home)
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(|e| DbError::internal(tr!(AGENT_CANT_RUN_CLAUDE_E, e)))?;
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    if out.status.success() {
        Ok(text.trim().to_owned())
    } else {
        Err(DbError::internal(trs!(AGENT_CLAUDE_COMMAND_FAILED))
            .with_detail(text.trim().to_owned()))
    }
}

/// `claude mcp add --help` must know the options used.
pub fn check_help(env: &Env) -> DbResult<()> {
    let claude = env
        .claude
        .as_ref()
        .ok_or_else(|| DbError::config(trs!(AGENT_CLAUDE_COMMAND_WASNT_FOUND)))?;
    let help = run(
        claude,
        &["mcp".into(), "add".into(), "--help".into()],
        &env.home,
    )?;
    if !help.contains("--scope") {
        return Err(
            DbError::config(trs!(AGENT_VERSION_CLAUDE_DOESNT_SUPPORT_MCP))
                .with_hint(trs!(AGENT_UPGRADE_CLAUDE_CODE_ADD_HAND)),
        );
    }
    Ok(())
}

pub fn add_to_claude(env: &Env) -> DbResult<String> {
    can_register(env)?;
    check_help(env)?;
    let claude = env
        .claude
        .as_ref()
        .ok_or_else(|| DbError::config(trs!(AGENT_CLAUDE_COMMAND_WASNT_FOUND)))?;
    run(claude, &add_args(&env.exe.display().to_string()), &env.home)
}

pub fn remove_from_claude(env: &Env) -> DbResult<String> {
    if dev_build() {
        return Err(
            DbError::config(trs!(AGENT_DEVELOPMENT_BUILDS_CANT_CHANGE_CLAUDE))
                .with_hint(trs!(AGENT_REMOVE_RELEASE_BUILD)),
        );
    }
    let claude = env
        .claude
        .as_ref()
        .ok_or_else(|| DbError::config(trs!(AGENT_CLAUDE_COMMAND_WASNT_FOUND)))?;
    run(claude, &remove_args(), &env.home)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claude_on_windows_newest_first_and_never_from_a_relative_folder() {
        let dir = std::env::temp_dir().join(format!("win_claude_{}", uuid::Uuid::new_v4().simple()));
        for v in ["2.1.9", "2.1.341", "1.0.0"] {
            let d = dir.join("Claude/claude-code").join(v);
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join("claude.exe"), "x").unwrap();
        }
        let abs = dir.join("bin");
        let found = windows_claude(&dir, Some(dir.clone()), None, &[PathBuf::from("."), PathBuf::from("rel"), abs.clone()]);
        assert!(found.iter().all(|p| p.is_absolute()), "{found:?}");
        let at = |p: PathBuf| found.iter().position(|x| *x == p).unwrap();
        assert_eq!(at(dir.join(".local/bin/claude.exe")), 0);
        assert!(at(abs.join("claude.exe")) < at(abs.join("claude.cmd")));
        let versions: Vec<_> = found.iter().filter(|p| p.starts_with(dir.join("Claude"))).cloned().collect();
        assert_eq!(versions, ["2.1.341", "2.1.9", "1.0.0"].map(|v| dir.join("Claude/claude-code").join(v).join("claude.exe")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The way npm's script starts `node`: never the one lying in the app's current folder.
    #[cfg(windows)]
    #[test]
    fn claude_runs_in_its_own_folder() {
        let dir = std::env::temp_dir().join(format!("win_claude_{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("claude.cmd"), "@echo off\r\necho %CD%\r\nnode\r\n").unwrap();
        std::fs::write(dir.join("node.cmd"), "@echo right node\r\n").unwrap();
        let said = run(&dir.join("claude.cmd"), &[], &dir).unwrap();
        let mut lines = said.lines();
        assert_eq!(crate::platform::canonicalize(Path::new(lines.next().unwrap())).unwrap(), crate::platform::canonicalize(&dir).unwrap());
        assert_eq!(lines.next(), Some("right node"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    /// A fake `claude` that records its arguments and edits the fake home's `.claude.json`.
    #[cfg(unix)]
    fn fake(dir: &Path) -> PathBuf {
        let p = dir.join("claude");
        std::fs::write(
            &p,
            r#"#!/bin/sh
echo "$@" >> "$HOME/calls.txt"
if [ "$1 $2 $3" = "mcp add --help" ]; then echo "Usage: claude mcp add [options] <name> <commandOrUrl> [args...]  -s, --scope <scope>"; exit 0; fi
if [ "$1 $2" = "mcp add" ]; then echo '{"mcpServers":{"dbclient":{"command":"x"}}}' > "$HOME/.claude.json"; echo "Added"; exit 0; fi
if [ "$1 $2" = "mcp remove" ]; then echo '{"mcpServers":{}}' > "$HOME/.claude.json"; echo "Removed"; exit 0; fi
exit 1
"#,
        )
        .unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        p
    }

    #[cfg(unix)]
    #[test]
    fn add_and_remove_with_a_fake_claude() {
        let dir = std::env::temp_dir().join(format!("dbc-claude-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let env = Env {
            home: dir.clone(),
            exe: PathBuf::from("/Applications/DBCubby 2.app/Contents/MacOS/db-client"),
            claude: Some(fake(&dir)),
        };
        let i = info(&env);
        assert!(i.installed);
        assert!(!i.claude_added);
        assert_eq!(
            i.add_command.as_deref().unwrap(),
            format!(
                "{} mcp add --scope user dbclient -- '/Applications/DBCubby 2.app/Contents/MacOS/db-client' --mcp",
                dir.join("claude").display()
            )
        );
        assert!(i
            .codex
            .contains("command = \"/Applications/DBCubby 2.app/Contents/MacOS/db-client\""));
        add_to_claude(&env).unwrap();
        assert!(claude_added(&dir));
        let calls = std::fs::read_to_string(dir.join("calls.txt")).unwrap();
        assert!(calls.contains("mcp add --help"));
        assert!(calls.contains("mcp add --scope user dbclient -- /Applications/DBCubby 2.app/Contents/MacOS/db-client --mcp"));
        remove_from_claude(&env).unwrap();
        assert!(!claude_added(&dir));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn install_location() {
        let home = PathBuf::from("/Users/x");
        assert!(installed_at(
            Path::new("/Applications/DBCubby.app/Contents/MacOS/db-client"),
            &home
        ));
        assert!(installed_at(
            Path::new("/Users/x/Applications/DBCubby.app/Contents/MacOS/db-client"),
            &home
        ));
        assert!(!installed_at(
            Path::new("/private/tmp/DBCubby.app/Contents/MacOS/db-client"),
            &home
        ));
        assert!(!installed_at(Path::new("/x/target/debug/db-client"), &home));
    }

    #[cfg(unix)]
    #[test]
    fn claude_other_apps_bring_is_found_newest_first() {
        let home = std::env::temp_dir().join(format!("dbc-claude-home-{}", uuid::Uuid::new_v4()));
        let support = home.join("Library/Application Support");
        let mk = |p: PathBuf| {
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, "#!/bin/sh\n").unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
            p
        };
        assert_eq!(bundled_claude(&home), None);
        mk(support.join("SomeAgentApp/agent-runtimes/claude/2.1.9/claude"));
        let desktop = mk(support
            .join("Claude/claude-code/2.1.345/e2e7c90ab5e3/claude.app/Contents/MacOS/claude"));
        mk(support
            .join("Claude/claude-code/2.1.341/72587d5a165a/claude.app/Contents/MacOS/claude"));
        assert_eq!(bundled_claude(&home), Some(desktop));
        let newer = mk(support.join("SomeAgentApp/agent-runtimes/claude/2.1.400/claude"));
        assert_eq!(bundled_claude(&home), Some(newer));
        // Not executable: skipped.
        let plain = support.join("Other/agent-runtimes/claude/9.0.0/claude");
        std::fs::create_dir_all(plain.parent().unwrap()).unwrap();
        std::fs::write(&plain, "").unwrap();
        assert!(!bundled_claude(&home)
            .unwrap()
            .to_string_lossy()
            .contains("9.0.0"));
        let _ = std::fs::remove_dir_all(&home);
    }
}
