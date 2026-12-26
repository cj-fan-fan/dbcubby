//! `db-client --mcp`: what an agent's client (Claude Code…) starts. It runs before Tauri, opens
//! no window, holds no password and runs no query: it only connects stdin/stdout to the running
//! app's local socket (a named pipe on Windows), and to the next app when this one quit (1.18.0,
//! `relay.rs`). When the app is not running it starts it in the background (without
//! taking focus) and waits for the socket; when the owner's master switch is off, or anything
//! else stops it, a tiny MCP server in here answers, whose only tool explains what to ask the
//! owner, until a later request finds the app (1.18.0; it kept the first reason for ever before).

use std::cell::Cell;
use std::fs::File;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, ListToolsResult,
    PaginatedRequestParams, ServerCapabilities, ServerConfig, Tool,
};
use rmcp::service::{RequestContext, RoleServer};
use rmcp::{ErrorData as McpError, ServerHandler, ServiceExt};

use super::paths::{agent_dir, data_dir, lock_paths};
use super::relay::{self, STATUS_TOOL};
use crate::platform::{self, ipc};

/// The flag the shim starts the app with: stay hidden.
pub const BACKGROUND_FLAG: &str = "--agent-background";

/// Whether `db-client` was started as the MCP entry.
pub fn requested() -> bool {
    std::env::args().skip(1).any(|a| a == "--mcp")
}

/// The app's hold on its locks ([`hold_app_lock`]); released when dropped.
pub struct AppLock {
    held: Vec<File>,
}

impl Drop for AppLock {
    fn drop(&mut self) {
        self.held.iter().for_each(platform::unlock);
    }
}

/// Takes the app's locks (`lock_paths`) while the app runs: the shim and the uninstaller check
/// them to know whether it does. `None`: another copy holds one of them.
pub fn hold_app_lock(agent_dir: &Path) -> Option<AppLock> {
    // (A link isn't gone through: then only the data folder's lock is taken.)
    if !crate::uninstall::is_link(agent_dir) {
        let _ = super::paths::ensure_private_dir(agent_dir);
    }
    let mut held = Vec::new();
    for path in lock_paths(agent_dir) {
        // A lock file that can't be made doesn't keep the app from opening (as before).
        let Ok(f) = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(&path) else {
            continue;
        };
        if !platform::try_lock(&f) {
            return None;
        }
        held.push(f);
    }
    (!held.is_empty()).then_some(AppLock { held })
}

/// Whether an app instance holds one of the locks. Only "somebody has it" counts: a disk without
/// flock must not keep the app from opening (`renamed::ask_until_alone`).
pub fn app_running(agent_dir: &Path) -> bool {
    lock_paths(agent_dir).iter().any(|p| platform::is_locked(p))
}

fn switch_on(data_dir: &Path) -> bool {
    crate::store::settings::Settings::load(data_dir)
        .get()
        .agent
        .enabled
}

pub use crate::platform::paths::bundle_of;

/// The app under its old name is open (1.15.1, `renamed.rs`). Since 1.7.0 it serves agents on the
/// same socket, so this only matters when it didn't answer.
fn old_app_open() -> bool {
    crate::renamed::old_is_running(&super::paths::identifier())
}

fn old_app_message() -> String {
    let (old, app) = (crate::renamed::OLD_NAME, super::paths::product_name());
    format!("现在开着的是改名前的旧应用 {old}，它没有响应 agent。请告诉主人：退出 {old}，再打开 {app}（同一个应用的新名字，连接和设置都在），然后重试。")
}

/// For the agent to pass on, in both languages: the owner may read either. The folder is named
/// without the account's own folder (`C:\Users\<name>`): it goes to the AI client and on to the
/// model (second Windows recheck, later 3).
fn linked_message(dir: &Path) -> String {
    let app = super::paths::product_name();
    let at = shown_without_user(dir).map(|d| format!("（{d}）")).unwrap_or_default();
    let at_en = shown_without_user(dir).map(|d| format!(" ({d})")).unwrap_or_default();
    format!(
        "{app} 数据文件夹里的 agent 文件夹{at}指向了别的地方。为了安全，{app} 不会经过它工作，所以 AI agent 现在用不了。请告诉主人：先退出 {app}，再把这个 agent 文件夹改回普通文件夹：直接删掉它就行（删掉的只是这个链接，它指向的文件夹和里面的文件都不会动），{app} 下次打开时会自己新建一个。然后重新打开 {app}，再试一次。\n\n\
         The agent folder in {app}’s data folder{at_en} points to another place. For safety, {app} doesn’t work through it, so AI agents can’t use it right now. Please ask the owner to quit {app} and turn the agent folder back into an ordinary folder: just delete it (only the link goes; the folder it points to and the files in it stay as they are), and {app} makes a new one the next time it opens. Then open {app} again and retry."
    )
}

/// `dir` as `%LOCALAPPDATA%\…` (Windows) or `~/…` (macOS); `None` when it is elsewhere.
fn shown_without_user(dir: &Path) -> Option<String> {
    let (base, name) = if platform::WINDOWS { (platform::app_support(), "%LOCALAPPDATA%") } else { (platform::home(), "~") };
    let rest = dir.strip_prefix(&base).ok()?;
    Some(Path::new(name).join(rest).display().to_string())
}

/// Windows only: elsewhere an update leaves no moment without an app.
fn updating_message(to: &str) -> String {
    let app = super::paths::product_name();
    format!(
        "{app} 正在更新到 {to}，还没有装好。请过一分钟再试；这个 AI 工具不用重启。如果一直这样，请主人看一下屏幕上的安装窗口。\n\n\
         {app} is being updated to {to} and isn’t ready yet. Try again in a minute; this AI tool doesn’t need a restart. If it stays like this, please ask the owner to look at the Setup window on the screen."
    )
}

/// The same however often it is asked: the AI tool passes on what it hears last.
const SWITCHED_OFF: &str = "DBCubby 的 AI agent 总开关是关闭的。请告诉主人：在 DBCubby › 设置 › AI agent 里打开「允许 AI agent 访问」，并给需要的连接开放权限。";

const WAIT: Duration = Duration::from_secs(25);

/// Why the shim could not reach the app, for the agent.
async fn reach(data: &Path) -> Result<ipc::Stream, String> {
    let dir = agent_dir(data);
    // Nothing of the agent goes through a link, so the app can't serve it: say so rather than
    // start a copy that can't either (third Windows recheck 1).
    if crate::uninstall::is_link(&dir) {
        return Err(linked_message(&dir));
    }
    if let Some(s) = ipc::connect(&dir).await {
        return Ok(s);
    }
    if !switch_on(data) {
        return Err(SWITCHED_OFF.into());
    }
    // The app ended for its update: opening it now would open the old one again.
    let updating = crate::update::pending::under_way(data, crate::VERSION);
    if !app_running(&dir) && updating.is_none() {
        if cfg!(debug_assertions) {
            return Err(
                "DBCubby（开发版）没有运行。请主人启动开发版（npm run tauri dev）后再试。".into(),
            );
        }
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        if !platform::can_start_in_background(&exe) {
            return Err(
                "找不到 DBCubby.app。请主人把 DBCubby 拖进“应用程序”文件夹后重新添加。".into(),
            );
        }
        // Up to 1.6.0 the old app has no agent service and holds no lock; opening this one next
        // to it would only raise the question to quit it.
        if old_app_open() {
            return Err(old_app_message());
        }
        if !platform::start_in_background(&exe, BACKGROUND_FLAG) {
            return Err("无法在后台启动 DBCubby。请主人手动打开 DBCubby 后再试。".into());
        }
    }
    let started = Instant::now();
    while started.elapsed() < WAIT {
        if let Some(s) = ipc::connect(&dir).await {
            return Ok(s);
        }
        if !switch_on(data) {
            return Err(SWITCHED_OFF.into());
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
    if old_app_open() {
        return Err(old_app_message());
    }
    if let Some(to) = updating {
        return Err(updating_message(&to));
    }
    Err("DBCubby 在运行，但 agent 服务没有响应。请主人检查 DBCubby › 设置 › AI agent 的状态（是否暂停或出错）；屏幕上可能有个提示框在等主人点。".into())
}

/// The whole `--mcp` process. Returns the exit code.
pub fn run() -> i32 {
    let rt = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("db-client --mcp: {e}");
            return 1;
        }
    };
    rt.block_on(async {
        let data = data_dir();
        let first = reach(&data).await;
        if let Err(why) = &first {
            eprintln!("db-client --mcp: {why}");
        }
        let silent = Cell::new(false);
        relay::run(tokio::io::stdin(), tokio::io::stdout(), first, |wait| reach_again(&data, wait, &TIMES, &silent), alone).await;
    });
    // (A read of stdin that nobody answers any more would keep it from ending.)
    rt.shutdown_background();
    0
}

/// How long [`reach_again`] waits for the app.
struct Times {
    /// After a restart it is there again in seconds.
    restart: Duration,
    /// Windows looks at a program it has never seen for some seconds before it lets it run, and
    /// an update has two: the installer and the new version (measured: 14 seconds without an
    /// app, 5 when Windows knew them).
    update: Duration,
    /// More for an app that runs but doesn't answer yet: it is just starting.
    starting: Duration,
}

const TIMES: Times = Times { restart: Duration::from_secs(10), update: Duration::from_secs(30), starting: Duration::from_secs(6) };

/// The app that runs now, for a process whose app quit or was never there ([`relay`]). Doesn't
/// start one: the owner quit it, or an update is putting the next one in place. `wait`: for as long
/// as an app takes to be there again; otherwise it only looks. `silent`: an app ran all through
/// the last wait and never answered.
async fn reach_again(data: &Path, wait: bool, times: &Times, silent: &Cell<bool>) -> Result<ipc::Stream, String> {
    let dir = agent_dir(data);
    if crate::uninstall::is_link(&dir) {
        return Err(linked_message(&dir));
    }
    let started = Instant::now();
    let mut until = started + times.restart;
    let (mut updating, mut starting) = (false, false);
    if wait {
        silent.set(false);
    }
    loop {
        if let Some(s) = ipc::connect(&dir).await {
            silent.set(false);
            return Ok(s);
        }
        if !switch_on(data) {
            return Err(SWITCHED_OFF.into());
        }
        if !wait {
            break;
        }
        if !updating && crate::update::pending::lately(data, crate::VERSION) {
            updating = true;
            until = until.max(started + times.update);
        }
        if Instant::now() >= until {
            if starting || !app_running(&dir) {
                silent.set(starting);
                break;
            }
            starting = true;
            until = Instant::now() + times.starting;
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
    if let Some(to) = crate::update::pending::under_way(data, crate::VERSION) {
        return Err(updating_message(&to));
    }
    let app = super::paths::product_name();
    Err(match app_running(&dir) {
        // Seen for the first time, by a look alone.
        true if !silent.get() => format!("{app} 刚打开，还没有准备好。请过几秒再试；这个 AI 工具不用重启。\n\n{app} has just opened and isn’t ready yet. Try again in a few seconds; this AI tool doesn’t need a restart."),
        true => format!("{app} 在运行，但 agent 服务没有响应。请主人检查 {app} › 设置 › AI agent 的状态（是否暂停或出错）。\n\n{app} is running, but its agent service doesn’t answer. Please ask the owner to look at {app} › Settings › AI agents."),
        false => format!("{app} 已经退出，或者正在更新。请主人打开 {app}（更新的话等它自己重新打开），然后再试一次；这个 AI 工具不用重启。\n\n{app} has quit or is being updated. Please ask the owner to open {app} (after an update it opens by itself), then try again; this AI tool doesn’t need a restart."),
    })
}

/// A minimal MCP server for as long as DBCubby was never reached (`relay::run`): it says why. The
/// AI tool keeps its first answer for the whole session, so that has what the app's would have.
#[derive(Clone)]
struct Alone {
    why: Arc<Mutex<String>>,
}

impl Alone {
    fn why(&self) -> String {
        self.why.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

impl ServerHandler for Alone {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().enable_tool_list_changed().build())
            .with_server_info(rmcp::model::Implementation::new(
                "db-client",
                crate::VERSION,
            ))
            .with_instructions(format!("{}\n\n这个 AI 工具打开时 DBCubby 还没连上，现在只有 {STATUS_TOOL} 一个工具。调用它会再连一次：连上以后别的工具就都有了，没连上会说原因。当时的原因：{}", super::server::INSTRUCTIONS, self.why()))
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, McpError> {
        let schema = serde_json::json!({"type": "object", "properties": {}});
        let serde_json::Value::Object(schema) = schema else {
            unreachable!()
        };
        Ok(ListToolsResult::with_all_items(vec![Tool::new(
            STATUS_TOOL,
            "DBCubby 现在没连上。调用它会再连一次：连上了就可以用；没连上会说原因和需要主人做什么。",
            Arc::new(schema),
        )]))
    }

    async fn call_tool(
        &self,
        _request: CallToolRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, McpError> {
        Ok(CallToolResult::error(vec![ContentBlock::text(self.why())]).into())
    }
}

fn alone(why: Arc<Mutex<String>>) -> tokio::io::DuplexStream {
    let (ours, its) = tokio::io::duplex(64 * 1024);
    crate::i18n::spawn(async move {
        if let Ok(running) = (Alone { why }).serve(tokio::io::split(its)).await {
            let _ = running.waiting().await;
        }
    });
    ours
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    /// Recheck 1: with the agent folder a link nothing is started; the agent is told why, in both
    /// languages, in words the owner can act on.
    #[tokio::test]
    async fn an_agent_folder_that_is_a_link_is_said_not_started() {
        let root = std::env::temp_dir().join(format!("shim_link_{}", uuid::Uuid::new_v4().simple()));
        let (data, there) = (root.join("data"), root.join("there"));
        std::fs::create_dir_all(&data).unwrap();
        std::fs::create_dir_all(&there).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&there, data.join("agent")).unwrap();
        #[cfg(windows)]
        assert!(std::process::Command::new("cmd").args(["/c", "mklink", "/J"]).arg(data.join("agent")).arg(&there).output().unwrap().status.success());
        let Err(why) = reach(&data).await else { panic!("reached") };
        assert!(why.contains("指向") && why.contains("普通文件夹"), "{why}");
        assert!(why.contains("points to another place") && why.contains("ordinary folder"), "{why}");
        assert!(!why.contains(&*data.to_string_lossy()), "the full path goes to the model: {why}");
        assert_eq!(std::fs::read_dir(&there).unwrap().count(), 0);
        let _ = std::fs::remove_dir(data.join("agent"));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Later 3: the agent is told where the folder is without the account's folder in it.
    #[test]
    fn the_message_names_no_user_folder() {
        let id = "dev.dbclient.desktop";
        let under = if platform::WINDOWS { platform::app_support() } else { platform::home().join("Library").join("Application Support") };
        let why = linked_message(&under.join(id).join("agent"));
        let short = if platform::WINDOWS { r"%LOCALAPPDATA%\dev.dbclient.desktop\agent" } else { "~/Library/Application Support/dev.dbclient.desktop/agent" };
        assert!(why.contains(&format!("（{short}）")) && why.contains(&format!(" ({short})")), "{why}");
        assert!(!why.contains(&*platform::home().to_string_lossy()), "{why}");
    }

    const SHORT: Times = Times { restart: Duration::from_millis(600), update: Duration::from_millis(2500), starting: Duration::from_millis(1200) };

    /// A data folder with agents turned on and no app.
    fn data_folder() -> PathBuf {
        // (Short: the socket's path has a limit.)
        let short = if platform::WINDOWS { std::env::temp_dir() } else { "/tmp".into() };
        let data = short.join(format!("v118r{}", &uuid::Uuid::new_v4().simple().to_string()[..8]));
        std::fs::create_dir_all(&data).unwrap();
        let settings = crate::store::settings::Settings::load(&data);
        let mut s = settings.get();
        s.agent.enabled = true;
        settings.set(s).unwrap();
        crate::agent::paths::ensure_private_dir(&agent_dir(&data)).unwrap();
        data
    }

    /// `reach_again`, with an app whose service is there after `at` milliseconds.
    async fn asked(data: &Path, wait: bool, silent: &Cell<bool>, at: Option<u64>) -> (Result<(), String>, Duration) {
        let began = Instant::now();
        let app = async {
            if let Some(at) = at {
                tokio::time::sleep(Duration::from_millis(at)).await;
                let mut l = ipc::listen(&agent_dir(data)).unwrap();
                let _s = l.accept().await;
                std::future::pending::<()>().await;
            }
            std::future::pending::<()>().await;
        };
        let r = tokio::select! { r = reach_again(data, wait, &SHORT, silent) => r.map(|_| ()), _ = app => unreachable!() };
        let took = began.elapsed();
        ipc::remove(&agent_dir(data));
        (r, took)
    }

    /// During an update the app may be away for half a minute, not only ten
    /// seconds, also when the installer has already ended and Windows still looks at the new one.
    #[tokio::test]
    async fn an_update_is_waited_for_longer() {
        let data = data_folder();
        let silent = Cell::new(false);
        // Without one: as long as a restart takes.
        let (r, took) = asked(&data, true, &silent, Some(1500)).await;
        assert!(r.unwrap_err().contains("已经退出") && took < Duration::from_millis(1400), "{took:?}");
        let mark = crate::update::pending::Installing { to: "9.9.9".into(), pid: u32::MAX, started: 1, at: crate::store::history::now_ms(), folder: "new-0a1b2c3d".into() };
        std::fs::create_dir_all(data.join(crate::update::pending::FOLDER)).unwrap();
        crate::update::pending::write(&data, &mark).unwrap();
        let (r, took) = asked(&data, true, &silent, Some(1500)).await;
        assert!(r.is_ok(), "{took:?}: {r:?}");
        // It doesn't wait for ever, and a look doesn't wait at all.
        crate::update::pending::write(&data, &mark).unwrap();
        let (r, took) = asked(&data, true, &silent, None).await;
        assert!(r.is_err() && took >= SHORT.update && took < SHORT.update * 2, "{took:?}");
        crate::update::pending::write(&data, &mark).unwrap();
        let (r, took) = asked(&data, false, &silent, None).await;
        assert!(r.is_err() && took < Duration::from_millis(400), "{took:?}");
        std::fs::remove_dir_all(&data).unwrap();
    }

    /// An app that runs and doesn't answer yet has just been opened. The owner is only sent to look
    /// for a fault once it had time for that.
    #[tokio::test]
    async fn an_app_that_is_starting_is_given_a_moment() {
        let data = data_folder();
        let silent = Cell::new(false);
        let held = hold_app_lock(&agent_dir(&data)).unwrap();
        // Only looked for, right after another try.
        let (r, _) = asked(&data, false, &silent, None).await;
        let why = r.unwrap_err();
        assert!(why.contains("过几秒再试") && why.contains("in a few seconds") && !why.contains("检查"), "{why}");
        let (r, took) = asked(&data, true, &silent, Some(1100)).await;
        assert!(r.is_ok(), "{took:?}: {r:?}");
        let (r, took) = asked(&data, true, &silent, None).await;
        let why = r.unwrap_err();
        assert!(why.contains("请主人检查") && took >= SHORT.restart + SHORT.starting, "{took:?} {why}");
        // Said the same to those that were sent together with it.
        let (r, _) = asked(&data, false, &silent, None).await;
        assert_eq!(r.unwrap_err(), why);
        drop(held);
        let (r, _) = asked(&data, false, &silent, None).await;
        assert!(r.unwrap_err().contains("已经退出"));
        std::fs::remove_dir_all(&data).unwrap();
    }

    #[test]
    fn bundle_is_found_from_the_binary() {
        assert_eq!(
            bundle_of(Path::new(
                "/Applications/DBCubby.app/Contents/MacOS/db-client"
            )),
            Some(PathBuf::from("/Applications/DBCubby.app"))
        );
        assert_eq!(bundle_of(Path::new("/tmp/target/debug/db-client")), None);
    }

    #[test]
    fn lock_tells_whether_the_app_runs() {
        // (One of the locks is in the folder above.)
        let data = std::env::temp_dir().join(format!("dbc-lock-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&data);
        let dir = data.join("agent");
        assert!(!app_running(&dir));
        let held = hold_app_lock(&dir).unwrap();
        assert!(app_running(&dir));
        drop(held);
        assert!(!app_running(&dir));
        let _ = std::fs::remove_dir_all(&data);
    }

    /// The app takes its lock once when it opens. An AI tool that looked just before must have let
    /// go, even with a program being started at that moment (it has a copy of the open file).
    #[test]
    fn a_look_leaves_the_lock_free() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let data = std::env::temp_dir().join(format!("dbc-look-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&data);
        let dir = data.join("agent");
        drop(hold_app_lock(&dir).unwrap());
        let end = AtomicBool::new(false);
        let mut refused = 0;
        std::thread::scope(|s| {
            for _ in 0..3 {
                s.spawn(|| {
                    while !end.load(Ordering::Relaxed) {
                        let program = if platform::WINDOWS { "hostname" } else { "/usr/bin/true" };
                        std::process::Command::new(program).stdout(std::process::Stdio::null()).status().unwrap();
                    }
                });
            }
            for _ in 0..500 {
                app_running(&dir);
                refused += usize::from(hold_app_lock(&dir).is_none());
                std::thread::sleep(Duration::from_millis(1));
            }
            end.store(true, Ordering::Relaxed);
        });
        let _ = std::fs::remove_dir_all(&data);
        assert_eq!(refused, 0, "of 500");
    }
}
