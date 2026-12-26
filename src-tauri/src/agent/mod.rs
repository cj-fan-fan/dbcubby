//! Letting AI agents (Claude Code and others) use the owner's databases through MCP, within
//! limits the owner sets per connection (1.7.0). See docs/architecture.md, "AI agent".
//!
//! - `db-client --mcp` ([`shim`]) is what the agent's client starts: it passes lines between its
//!   stdin/stdout and the running app's local socket ([`server`], [`relay`]). It never sees a
//!   password and runs no query.
//! - The app serves MCP on that socket only while the owner's master switch is on; each call
//!   goes through [`Agent::call`]: the connection must be open to agents at a high enough
//!   level ([`access`]), statements are checked ([`guard`]) and run on the agents' own
//!   read-only connections ([`conns`]), values of sensitive columns are hidden
//!   ([`sensitive`]), results are cut to the limits ([`output`]), writes wait for the owner
//!   ([`approval`]), and every call is logged ([`log`]).

pub mod access;
pub mod account;
pub mod approval;
pub mod clients;
pub mod conns;
pub mod derive;
pub mod flavor;
pub mod guard;
pub mod log;
pub mod mongoexpr;
pub mod mongotools;
pub mod mongoviews;
pub mod notetools;
pub mod output;
pub mod paths;
pub mod qaread;
pub mod redismodules;
pub mod redistools;
pub mod registered;
pub mod relay;
pub mod sensitive;
pub mod server;
pub mod shim;
pub mod sqltools;
pub mod tools;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::Serialize;
use serde_json::{json, Map, Value as Json};

use self::access::{effective, AccessStore, ConnAccess, Level};
use self::conns::{Conns, Slot};
use self::guard::Rejection;
use self::log::{ActivityLog, Decision, NewActivity, Outcome};
use self::output::{Limits, ToolResult};
use self::sensitive::SensitiveSet;
use crate::drivers::DbKind;
use crate::error::{DbError, DbResult};
use crate::state::AppState;
use crate::store::config::{ConnectionConfig, Environment};
use crate::store::virtual_relations::VirtualRelations;

/// Error code of refusals (level, read-only rule, pause, the owner said no).
pub const DENIED: &str = "AGENT_DENIED";
/// Error code of statements stopped at the timeout.
pub const TIMEOUT: &str = "AGENT_TIMEOUT";
/// Error code of a read whose result the server cut short without an error (MariaDB's
/// recursion limit).
pub const INCOMPLETE: &str = "AGENT_INCOMPLETE";

/// Longest arguments of one call (a statement, a pipeline…), in bytes of JSON.
pub const MAX_ARGS: usize = 64 * 1024;

/// Frontend events.
pub const EVENT_ACTIVITY: &str = "agent-activity";
pub const EVENT_STATUS: &str = "agent-status";
pub const EVENT_APPROVAL: &str = "agent-approval";

pub fn denied(r: Rejection) -> DbError {
    let mut e = DbError::query(r.message).with_code(DENIED);
    if let Some(h) = r.hint {
        e = e.with_hint(h);
    }
    e
}

pub fn deny(message: impl Into<String>, hint: impl Into<String>) -> DbError {
    DbError::query(message).with_hint(hint).with_code(DENIED)
}

/// A string argument, trimmed; `None` when missing or blank.
pub fn arg_str(args: &Json, key: &str) -> Option<String> {
    match args.get(key) {
        Some(Json::String(s)) if !s.trim().is_empty() => Some(s.trim().to_owned()),
        Some(Json::Number(n)) => Some(n.to_string()),
        _ => None,
    }
}

pub fn req_str(args: &Json, key: &str) -> DbResult<String> {
    arg_str(args, key).ok_or_else(|| DbError::config(tra!(AGENT_MCP_MISSING_ARGUMENT_KEY, key)))
}

pub fn arg_int(args: &Json, key: &str) -> Option<i64> {
    match args.get(key) {
        Some(Json::Number(n)) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
        Some(Json::String(s)) => s.trim().parse().ok(),
        _ => None,
    }
}

/// What a tool produced.
#[derive(Debug, Clone)]
pub struct Reply {
    pub text: String,
    pub json: Json,
    pub rows: Option<u64>,
    /// Set by `request_write`.
    pub decision: Option<Decision>,
    pub final_statement: Option<String>,
    /// A refusal returned as a normal answer (the owner rejected the write).
    pub outcome: Option<Outcome>,
    pub message: Option<String>,
    /// The backup taken before an approved write (activity panel only, never sent).
    pub backup_id: Option<String>,
}

impl Reply {
    pub fn new(text: impl Into<String>, json: Json) -> Self {
        Self {
            text: text.into(),
            json,
            rows: None,
            decision: None,
            final_statement: None,
            outcome: None,
            message: None,
            backup_id: None,
        }
    }

    pub fn rows(mut self, n: usize) -> Self {
        self.rows = Some(n as u64);
        self
    }
}

/// What the app gives the agent service.
pub trait Host: Send + Sync + 'static {
    fn state(&self) -> &AppState;
    fn relations(&self) -> Option<Arc<VirtualRelations>>;
    /// The notes about databases (1.8.0); `None` where there are none (some tests).
    fn notes(&self) -> Option<Arc<crate::notes::Notes>> {
        None
    }
    /// Sends an event to the window.
    fn emit(&self, event: &str, payload: Json);
    /// An approval is waiting: bring the window forward and post a notification.
    fn present_approval(&self, title: &str, body: &str);
}

/// Everything one call needs about its connection.
pub struct Ctx<'a> {
    pub state: &'a AppState,
    pub agent: &'a Agent,
    pub host: &'a dyn Host,
    pub cfg: ConnectionConfig,
    pub access: ConnAccess,
    pub level: Level,
    pub limits: Limits,
    pub timeout: Duration,
    pub sens: SensitiveSet,
    pub relations: Option<Arc<VirtualRelations>>,
    pub conns: &'a Conns,
    pub client: String,
}

impl Ctx<'_> {
    pub async fn slot(&self, database: Option<&str>, write: bool) -> DbResult<Arc<Slot>> {
        let slot = self
            .conns
            .get(
                self.state,
                &self.cfg,
                &self.access,
                database,
                write,
                self.timeout,
            )
            .await?;
        // Connecting to a far or slow database takes a while, and the owner may have stopped
        // agents meanwhile. `Agent::pause` and the others first note it and then close the
        // connections they find: one that was not there yet is found here (1.18.0).
        if let Err(e) = self.still_open() {
            self.conns.forget(Some(&self.cfg.id)).await;
            return Err(e);
        }
        Ok(slot)
    }

    /// The owner has neither paused agents, turned the master switch off, nor lowered this
    /// connection's level since the call began.
    fn still_open(&self) -> DbResult<()> {
        self.agent.on(self.state)?;
        if effective(&self.cfg, &self.agent.access.get(&self.cfg.id)) < self.level {
            return Err(conns::just_changed());
        }
        Ok(())
    }

    pub fn head(&self, database: Option<&str>) -> Map<String, Json> {
        output::head(&self.cfg.name, database)
    }
}

/// One connected client (an MCP session).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ClientInfo {
    pub id: u64,
    pub name: String,
    pub version: Option<String>,
    pub connected_at: i64,
    pub last_call_at: Option<i64>,
    pub last_tool: Option<String>,
    pub calls: u64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentStatus {
    pub enabled: bool,
    pub listening: bool,
    pub paused: bool,
    pub socket: String,
    pub clients: Vec<ClientInfo>,
    pub pending: usize,
    pub last_call_at: Option<i64>,
    /// Connections open to agents (level above "不开放").
    pub open_connections: usize,
    pub error: Option<String>,
    /// Connections whose calls are being slowed down (unusually many in a short time).
    pub throttled: Vec<String>,
    /// Connections whose dedicated account's grants need a sync (new tables, changed marks).
    pub needs_sync: Vec<NeedsSync>,
    /// That pausing or resuming lasts only until DBCubby is quit, and why.
    pub pause_note: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NeedsSync {
    pub conn_id: String,
    pub name: String,
    pub changes: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub show_view_only: Option<account::ShowViewOnly>,
}

/// A connection's entry of [`Agent::needs_sync`]: its name, the statements a sync would run,
/// and whether they are only SHOW VIEW.
pub type NeedsSyncEntry = (String, usize, Option<account::ShowViewOnly>);

pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// `agent/paused` (1.18.0): the owner paused every agent, and that lasts until the owner resumes,
/// also over a restart or an update. AI tools connect again by themselves then, so without it a
/// restart would resume for the owner. 1.17.0 doesn't look at it and leaves it where it is.
const PAUSED: &str = "paused";

/// Whether the last run left every agent paused. Being there is what counts, not what is in it, and
/// what can't be told counts as paused. (With a link in the folder's place there is no service.)
fn left_paused(dir: &Path) -> bool {
    !crate::uninstall::is_link(dir) && !std::fs::symlink_metadata(dir.join(PAUSED)).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
}

/// The agent service's state, shared by the socket server, the Tauri commands and tests.
pub struct Agent {
    pub dir: PathBuf,
    pub access: AccessStore,
    pub log: ActivityLog,
    pub conns: Conns,
    pub approvals: approval::Approvals,
    paused: AtomicBool,
    /// Why [`PAUSED`] couldn't be written or removed, by the last pausing or resuming.
    pause_not_kept: Mutex<Option<String>>,
    listening: AtomicBool,
    clients: Mutex<HashMap<u64, ClientInfo>>,
    next_client: AtomicU64,
    last_call_at: Mutex<Option<i64>>,
    last_error: Mutex<Option<String>>,
    /// Redis `COMMAND INFO` flags, per connection and command.
    pub redis_flags: Mutex<HashMap<(String, String), Vec<String>>>,
    /// Bumped whenever which tools are visible may have changed.
    tools_epoch: AtomicU64,
    pub server: server::ServerHandle,
    /// Calls per connection, for slowing down bursts.
    pub rate: RateWatch,
    /// Status events after calls are held to a few a second.
    status_last: Mutex<Option<Instant>>,
    status_held: AtomicBool,
    status_flush: AtomicBool,
    throttle_told: Mutex<HashMap<String, Instant>>,
    calm_timer: AtomicBool,
    /// What each connection's sensitive marks imply in the database ([`derive`]), for a few
    /// seconds.
    pub derived: Mutex<HashMap<String, (Instant, Arc<derive::Derived>)>>,
    /// Connections whose dedicated account's grants need a sync (`conn_id` → (name, statements,
    /// whether only SHOW VIEW changes)).
    pub needs_sync: Mutex<HashMap<String, NeedsSyncEntry>>,
    /// Each connection's databases as last listed (`propose_notes` checks database names
    /// against it), for [`DATABASES_FRESH`].
    pub databases: Mutex<HashMap<String, ListedDatabases>>,
}

/// When a connection's databases were listed, and what they were.
pub type ListedDatabases = (Instant, Arc<Vec<String>>);

/// How long a listed set of databases is trusted before it is listed again.
pub const DATABASES_FRESH: Duration = Duration::from_secs(60);

/// Calls per connection: a token bucket — [`RATE_BURST`] calls at once, then
/// [`RATE_PER_SEC`] a second. A call past that waits for its turn; each call reserves its
/// own slot, so calls made at the same moment wait one after another, not together. The
/// status bar shows the slowdown until [`RATE_CALM`] after the last call that had to wait.
/// Structure tools ([`rate_counted`]) are not counted.
pub const RATE_PER_SEC: f64 = 5.0;
pub const RATE_BURST: f64 = 60.0;
pub const RATE_CALM: Duration = Duration::from_secs(30);

/// Whether a tool's calls count against the rate: the structure tools (names, columns,
/// indexes) do not — browsing a schema takes many calls and reveals no data.
pub fn rate_counted(tool: &str) -> bool {
    !(tool.starts_with("list_")
        || matches!(
            tool,
            "describe_table"
                | "search_schema"
                | "infer_schema"
                | "key_info"
                | "get_notes"
                | "get_glossary"
        ))
}

/// A connection's name (for the status bar), its tokens, when they were last counted, and
/// when a call last had to wait.
type RateEntry = (String, f64, Instant, Option<Instant>);

#[derive(Default)]
pub struct RateWatch {
    calls: Mutex<HashMap<String, RateEntry>>,
}

impl RateWatch {
    /// Notes a call on `conn_id`; returns how long it should wait first.
    pub fn note(&self, conn_id: &str, name: &str) -> Option<Duration> {
        let now = Instant::now();
        let mut map = self.calls.lock().unwrap();
        let e = map
            .entry(conn_id.to_owned())
            .or_insert_with(|| (name.to_owned(), RATE_BURST, now, None));
        e.0 = name.to_owned();
        let elapsed = now.duration_since(e.2).as_secs_f64();
        e.1 = (e.1 + elapsed * RATE_PER_SEC).min(RATE_BURST) - 1.0;
        e.2 = now;
        if e.1 >= 0.0 {
            return None;
        }
        // In debt: this call's turn comes when the bucket has refilled up to it.
        let wait = Duration::from_secs_f64(-e.1 / RATE_PER_SEC);
        e.3 = Some(now + wait);
        Some(wait)
    }

    /// Names of the connections being slowed down now.
    pub fn throttled(&self) -> Vec<String> {
        let now = Instant::now();
        let map = self.calls.lock().unwrap();
        let mut v: Vec<String> = map
            .values()
            .filter(|(_, _, _, over)| {
                over.is_some_and(|t| t > now || now.duration_since(t) < RATE_CALM)
            })
            .map(|(n, _, _, _)| n.clone())
            .collect();
        v.sort();
        v
    }
}

impl Agent {
    /// `dir`: the data directory's `agent` folder.
    pub fn open(dir: &Path) -> DbResult<Self> {
        // A link is not used (the stores below read and write nothing through it); the app opens
        // all the same, and the service refuses to start (`paths::ensure_private_dir`).
        if !crate::uninstall::is_link(dir) {
            paths::ensure_dir(dir)?;
        }
        Ok(Self {
            dir: dir.to_owned(),
            access: AccessStore::load(dir),
            log: ActivityLog::open(dir)?,
            conns: Conns::default(),
            approvals: approval::Approvals::default(),
            paused: AtomicBool::new(left_paused(dir)),
            pause_not_kept: Mutex::new(None),
            listening: AtomicBool::new(false),
            clients: Mutex::new(HashMap::new()),
            next_client: AtomicU64::new(1),
            last_call_at: Mutex::new(None),
            last_error: Mutex::new(None),
            redis_flags: Mutex::new(HashMap::new()),
            tools_epoch: AtomicU64::new(0),
            server: server::ServerHandle::default(),
            rate: RateWatch::default(),
            status_last: Mutex::new(None),
            status_held: AtomicBool::new(false),
            status_flush: AtomicBool::new(false),
            throttle_told: Mutex::new(HashMap::new()),
            calm_timer: AtomicBool::new(false),
            derived: Mutex::new(HashMap::new()),
            needs_sync: Mutex::new(HashMap::new()),
            databases: Mutex::new(HashMap::new()),
        })
    }

    pub fn socket_path(&self) -> PathBuf {
        paths::socket_path(&self.dir)
    }

    pub fn is_paused(&self) -> bool {
        self.paused.load(Ordering::SeqCst)
    }

    /// Refuses when the owner has paused agents or turned the master switch off.
    fn on(&self, state: &AppState) -> DbResult<()> {
        if self.is_paused() {
            return Err(deny(
                tras!(AGENT_MCP_OWNER_HAS_PAUSED_ALL_AGENT),
                tras!(AGENT_MCP_TELL_OWNER_ACCESS_RESUMED_AGENT),
            ));
        }
        if !state.settings.get().agent.enabled {
            return Err(deny(
                tras!(AGENT_MCP_DB_CLIENTS_AI_AGENT_MASTER),
                tras!(AGENT_MCP_ASK_OWNER_TURN_MASTER_SWITCH),
            ));
        }
        Ok(())
    }

    pub fn set_listening(&self, on: bool, error: Option<String>) {
        self.listening.store(on, Ordering::SeqCst);
        *self.last_error.lock().unwrap() = error;
    }

    /// Pauses every agent at once: refuses calls, cancels running statements and waiting
    /// approvals, closes the agents' connections. Works all the same when it can't be written down;
    /// the status says so then.
    pub async fn pause(&self, host: &dyn Host) {
        self.paused.store(true, Ordering::SeqCst);
        let kept = if crate::uninstall::is_link(&self.dir) {
            Err(DbError::internal(self.dir.display().to_string()))
        } else {
            crate::store::open_tabs::write_private_atomic(&self.dir.join(PAUSED), format!("{}\n", now_ms()).as_bytes())
        };
        *self.pause_not_kept.lock().unwrap() = kept.err().map(|e| e.message);
        self.approvals.cancel_all();
        self.conns.cancel_running().await;
        self.conns.forget(None).await;
        self.status_changed(host).await;
    }

    pub async fn resume(&self, host: &dyn Host) {
        self.paused.store(false, Ordering::SeqCst);
        let gone = if left_paused(&self.dir) { std::fs::remove_file(self.dir.join(PAUSED)) } else { Ok(()) };
        *self.pause_not_kept.lock().unwrap() = gone.err().map(|e| e.to_string());
        self.status_changed(host).await;
    }

    pub fn add_client(&self, name: String, version: Option<String>) -> u64 {
        let id = self.next_client.fetch_add(1, Ordering::SeqCst);
        self.clients.lock().unwrap().insert(
            id,
            ClientInfo {
                id,
                name,
                version,
                connected_at: now_ms(),
                last_call_at: None,
                last_tool: None,
                calls: 0,
            },
        );
        id
    }

    pub fn rename_client(&self, id: u64, name: String, version: Option<String>) {
        if let Some(c) = self.clients.lock().unwrap().get_mut(&id) {
            c.name = name;
            c.version = version;
        }
    }

    pub fn remove_client(&self, id: u64) {
        self.clients.lock().unwrap().remove(&id);
    }

    pub fn client_name(&self, id: u64) -> String {
        self.clients
            .lock()
            .unwrap()
            .get(&id)
            .map(|c| c.name.clone())
            .unwrap_or_else(|| trs!(AGENT_UNKNOWN_CLIENT).to_owned())
    }

    pub async fn status(&self, state: &AppState) -> AgentStatus {
        let enabled = state.settings.get().agent.enabled;
        let mut clients: Vec<ClientInfo> = self.clients.lock().unwrap().values().cloned().collect();
        clients.sort_by_key(|c| c.id);
        let all = self.access.all();
        let conns = state.store.list().await;
        let open_connections = conns
            .iter()
            .filter(|c| {
                all.get(&c.id)
                    .is_some_and(|a| effective(c, a) > Level::None)
            })
            .count();
        AgentStatus {
            enabled,
            listening: self.listening.load(Ordering::SeqCst),
            paused: self.is_paused(),
            socket: self.socket_path().display().to_string(),
            clients,
            pending: self.approvals.pending_count(),
            last_call_at: *self.last_call_at.lock().unwrap(),
            open_connections,
            error: self.last_error.lock().unwrap().clone(),
            throttled: self.rate.throttled(),
            pause_note: self.pause_not_kept.lock().unwrap().as_ref().map(|why| if self.is_paused() { tr!(AGENT_PAUSE_NOT_KEPT, why) } else { tr!(AGENT_RESUME_NOT_KEPT, why) }),
            needs_sync: {
                let mut v: Vec<NeedsSync> = self
                    .needs_sync
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|(id, _)| conns.iter().any(|c| &c.id == *id))
                    .map(|(id, (name, n, show_view_only))| NeedsSync {
                        conn_id: id.clone(),
                        name: name.clone(),
                        changes: *n,
                        show_view_only: *show_view_only,
                    })
                    .collect();
                v.sort_by(|a, b| a.name.cmp(&b.name));
                v
            },
        }
    }

    pub async fn status_changed(&self, host: &dyn Host) {
        *self.status_last.lock().unwrap() = Some(Instant::now());
        self.status_held.store(false, Ordering::SeqCst);
        let s = self.status(host.state()).await;
        host.emit(EVENT_STATUS, serde_json::to_value(s).unwrap_or(Json::Null));
    }

    /// The status after a call: sent at most every 250 ms, so a burst of calls does not flood
    /// the window; one held back is sent by [`Agent::flush_status_later`].
    async fn status_after_call(&self, host: &dyn Host) {
        let due = self
            .status_last
            .lock()
            .unwrap()
            .is_none_or(|t| t.elapsed() >= Duration::from_millis(250));
        if due {
            self.status_changed(host).await;
        } else {
            self.status_held.store(true, Ordering::SeqCst);
        }
    }

    /// Sends a held-back status a moment later (once, however many calls held one back).
    pub fn flush_status_later(self: &Arc<Self>, host: Arc<dyn Host>) {
        // A slowdown ends by itself: tell the window once it has.
        if !self.rate.throttled().is_empty() && !self.calm_timer.swap(true, Ordering::SeqCst) {
            let agent = self.clone();
            let host = host.clone();
            crate::i18n::spawn(async move {
                while !agent.rate.throttled().is_empty() {
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
                agent.calm_timer.store(false, Ordering::SeqCst);
                agent.status_changed(host.as_ref()).await;
            });
        }
        if !self.status_held.load(Ordering::SeqCst)
            || self.status_flush.swap(true, Ordering::SeqCst)
        {
            return;
        }
        let agent = self.clone();
        crate::i18n::spawn(async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            agent.status_flush.store(false, Ordering::SeqCst);
            if agent.status_held.load(Ordering::SeqCst) {
                agent.status_changed(host.as_ref()).await;
            }
        });
    }

    /// A connection's settings changed (saved, imported over, deleted): its agent connections
    /// are dropped (they reconnect with the new settings), clients are told the tools may have
    /// changed, and a write waiting for approval is cancelled when the connection no longer
    /// takes agent writes (now production, level lowered, gone).
    pub async fn connection_changed(&self, state: &AppState, conn_id: &str) {
        let now = state.store.get(conn_id).await.ok();
        self.connection_now(conn_id, now.as_ref()).await;
    }

    /// [`Self::connection_changed`] with the connection as it is now (`None`: deleted).
    pub async fn connection_now(&self, conn_id: &str, now: Option<&ConnectionConfig>) {
        self.conns.forget(Some(conn_id)).await;
        self.tools_changed();
        let level = match now {
            Some(c) => effective(c, &self.access.get(conn_id)),
            None => Level::None,
        };
        if level < Level::Write {
            self.approvals.cancel_conn(conn_id);
        }
    }

    /// Agents follow every write to the connection store, whichever path made it (1.14.0).
    pub fn watch_store(self: &Arc<Self>, store: &crate::store::config::ConfigStore) {
        let agent = Arc::downgrade(self);
        store.on_change(Arc::new(move |c: crate::store::config::StoreChange| {
            let agent = agent.clone();
            Box::pin(async move {
                if let Some(agent) = agent.upgrade() {
                    agent.connection_now(&c.id, c.after.as_ref()).await;
                }
            })
        }));
    }

    /// Whether the status bar was already told this connection is slowed down (the first
    /// slowed call sends the status at once).
    fn rate_was_throttled(&self, name: &str) -> bool {
        let mut seen = self.throttle_told.lock().unwrap();
        let now = Instant::now();
        seen.retain(|_, t| now.duration_since(*t) < RATE_CALM);
        seen.insert(name.to_owned(), now).is_some()
    }

    /// Which tools may be visible has changed (a level, a connection): clients are told.
    pub fn tools_changed(&self) {
        self.tools_epoch.fetch_add(1, Ordering::SeqCst);
        self.server.notify_tools_changed();
    }

    pub fn tools_epoch(&self) -> u64 {
        self.tools_epoch.load(Ordering::SeqCst)
    }

    /// Connections open to agents with their effective level.
    pub async fn open_connections(
        &self,
        state: &AppState,
    ) -> Vec<(ConnectionConfig, ConnAccess, Level)> {
        let all = self.access.all();
        state
            .store
            .list()
            .await
            .into_iter()
            .filter_map(|c| {
                let a = all.get(&c.id).cloned()?;
                let l = effective(&c, &a);
                (l > Level::None).then_some((c, a, l))
            })
            .collect()
    }

    /// Tools to list now.
    pub async fn visible_tools(&self, state: &AppState) -> Vec<tools::ToolDef> {
        if self.is_paused() || !state.settings.get().agent.enabled {
            return Vec::new();
        }
        let open: Vec<(DbKind, Level)> = self
            .open_connections(state)
            .await
            .into_iter()
            .map(|(c, _, l)| (c.kind, l))
            .collect();
        tools::visible(&open)
    }

    /// Handles one tool call from client `client_id`.
    pub async fn call(
        &self,
        host: &dyn Host,
        client_id: u64,
        tool: &str,
        args: Json,
    ) -> ToolResult {
        let started = Instant::now();
        let client = self.client_name(client_id);
        let state = host.state();
        let mut entry = NewActivity {
            client: client.clone(),
            conn_id: None,
            conn_name: None,
            kind: None,
            database: arg_str(&args, "database").or_else(|| arg_str(&args, "db")),
            tool: tool.to_owned(),
            statement: statement_of(tool, &args),
            outcome: Outcome::Ok,
            rows: None,
            elapsed_ms: 0.0,
            decision: None,
            final_statement: None,
            message: None,
            made: Vec::new(),
            backup_id: None,
        };
        // Everything made while the call runs is in Chinese, as in 1.9.0, whatever the UI
        // language; the parts the owner reads switch back with `i18n::owner`.
        let (result, made) =
            crate::i18n::agent_recorded(self.dispatch(host, &client, tool, &args, &mut entry))
                .await;
        entry.made = made;
        entry.elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
        let out = match result {
            Ok(r) => {
                entry.rows = r.rows;
                entry.decision = r.decision;
                entry.final_statement = r.final_statement.clone();
                entry.backup_id = r.backup_id.clone();
                entry.message = r.message.clone();
                entry.outcome = r.outcome.unwrap_or(Outcome::Ok);
                let mut tr = ToolResult::ok(r.text, r.json);
                tr.is_error = entry.outcome != Outcome::Ok;
                tr
            }
            Err(e) => {
                entry.outcome = match e.code.as_deref() {
                    Some(DENIED) => Outcome::Denied,
                    Some(TIMEOUT) => Outcome::Timeout,
                    _ => Outcome::Error,
                };
                let mut text = e.message.clone();
                if let Some(d) = &e.detail {
                    text.push_str(&tra!(AGENT_MCP_ERROR_DETAIL, d));
                    entry.made.push(crate::i18n::Made::of(
                        &crate::i18n::msg::AGENT_MCP_ERROR_DETAIL,
                        &[("d", d)],
                    ));
                }
                if let Some(h) = &e.hint {
                    text.push_str(&tra!(AGENT_MCP_ERROR_HINT, h));
                    entry.made.push(crate::i18n::Made::of(
                        &crate::i18n::msg::AGENT_MCP_ERROR_HINT,
                        &[("h", h)],
                    ));
                }
                entry.message = Some(text.clone());
                if let Some(id) = &entry.conn_id {
                    self.conns.note_error(id, &e).await;
                }
                let mut tr = ToolResult::error(text);
                tr.json = json!({"error": tr.text, "denied": entry.outcome == Outcome::Denied,
                                 "timeout": entry.outcome == Outcome::Timeout});
                tr
            }
        };
        let now = now_ms();
        *self.last_call_at.lock().unwrap() = Some(now);
        if let Some(c) = self.clients.lock().unwrap().get_mut(&client_id) {
            c.last_call_at = Some(now);
            c.last_tool = Some(tool.to_owned());
            c.calls += 1;
        }
        if let Some(conn) = &entry.conn_id {
            let st: Vec<&str> = [&entry.statement, &entry.final_statement].into_iter().flatten().map(String::as_str).collect();
            let mut known = self.log.used_vars(conn);
            known.extend(state.history.used_vars(conn));
            crate::commands::query::backups_forget_setting(state, conn, &st, known);
        }
        match self.log.insert(entry.clone()) {
            Ok(id) => host.emit(
                EVENT_ACTIVITY,
                json!({"id": id, "tool": tool, "client": client, "outcome": entry.outcome,
                       "connName": entry.conn_name, "at": now}),
            ),
            Err(e) => eprintln!("agent activity log: {e}"),
        }
        self.status_after_call(host).await;
        let _ = state;
        out
    }

    async fn dispatch(
        &self,
        host: &dyn Host,
        client: &str,
        tool: &str,
        args: &Json,
        entry: &mut NewActivity,
    ) -> DbResult<Reply> {
        let state = host.state();
        if self.is_paused() {
            return Err(deny(
                tras!(AGENT_MCP_OWNER_HAS_PAUSED_ALL_AGENT),
                tras!(AGENT_MCP_TELL_OWNER_ACCESS_RESUMED_AGENT),
            ));
        }
        if state.folder.held() {
            return Err(deny(tras!(AGENT_MCP_FOLDER_HELD), tras!(AGENT_MCP_FOLDER_HELD_HINT)));
        }
        let settings = state.settings.get().agent.clamped();
        if !settings.enabled {
            return Err(deny(
                tras!(AGENT_MCP_DB_CLIENTS_AI_AGENT_MASTER),
                tras!(AGENT_MCP_ASK_OWNER_TURN_MASTER_SWITCH),
            ));
        }
        let Some(def) = tools::find(tool) else {
            return Err(DbError::config(tra!(AGENT_MCP_NO_TOOL_TOOL, tool)));
        };
        if !args.is_object() && !args.is_null() {
            return Err(DbError::config(tras!(AGENT_MCP_ARGUMENTS_MUST_JSON_OBJECT)));
        }
        let size = serde_json::to_string(args).map(|s| s.len()).unwrap_or(0);
        if size > MAX_ARGS {
            return Err(deny(
                tra!(
                    AGENT_MCP_ARGUMENTS_TOO_LONG_KB_MOST,
                    kb = size / 1024,
                    max_kb = MAX_ARGS / 1024
                ),
                tras!(AGENT_MCP_SHORTEN_STATEMENT_SPLIT_INTO_SEVERAL),
            ));
        }
        let open = self.open_connections(state).await;
        if tool == "list_connections" {
            return Ok(list_connections(&open));
        }
        let wanted = req_str(args, "connection")?;
        let found = open
            .iter()
            .find(|(c, _, _)| c.name == wanted || c.id == wanted)
            .or_else(|| {
                open.iter()
                    .find(|(c, _, _)| c.name.eq_ignore_ascii_case(&wanted))
            });
        let Some((cfg, access, level)) = found.cloned() else {
            let names: Vec<&str> = open.iter().map(|(c, _, _)| c.name.as_str()).collect();
            return Err(deny(
                tra!(AGENT_MCP_NO_CONNECTION_WANTED_OPEN_AGENTS, wanted),
                if names.is_empty() {
                    tras!(AGENT_MCP_OWNER_HASNT_OPENED_ANY_CONNECTION_YET).to_owned()
                } else {
                    tra!(
                        AGENT_MCP_AVAILABLE_CONNECTIONS_NAMES_SEE_LIST,
                        names = names.join(tras!(AGENT_MCP_LIST_SEP))
                    )
                },
            ));
        };
        entry.conn_id = Some(cfg.id.clone());
        entry.conn_name = Some(cfg.name.clone());
        entry.kind = Some(cfg.kind);
        // Unusually many calls on one connection (working out a hidden value one guess at a
        // time looks like this): further calls take turns, and the status bar says so.
        if let Some(wait) = rate_counted(tool)
            .then(|| self.rate.note(&cfg.id, &cfg.name))
            .flatten()
        {
            let first = !self.rate_was_throttled(&cfg.name);
            if first {
                self.status_changed(host).await;
            }
            tokio::time::sleep(wait).await;
            self.on(state)?;
        }
        if !def.applies(cfg.kind) {
            return Err(DbError::config(tra!(
                AGENT_MCP_TOOL_DOESNT_APPLY_KIND_CONNECTIONS,
                tool,
                kind = kind_label(cfg.kind)
            ))
            .with_hint(match cfg.kind {
                DbKind::Mongodb => {
                    tras!(AGENT_MCP_MONGODB_USE_LIST_COLLECTIONS_INFER)
                }
                DbKind::Redis => tras!(AGENT_MCP_REDIS_USE_SCAN_KEYS_KEY),
                _ => tras!(AGENT_MCP_SQL_CONNECTIONS_USE_LIST_TABLES),
            }));
        }
        if level < def.min {
            return Err(deny(
                tra!(
                    AGENT_MCP_CONNECTION_NAME_OPEN_AGENTS_LEVEL,
                    name = cfg.name,
                    level = level.label(),
                    tool,
                    min = def.min.label()
                ),
                if def.min == Level::Write && cfg.environment == Environment::Prod {
                    tras!(AGENT_MCP_PRODUCTION_CONNECTIONS_DONT_ALLOW_AGENTS).to_owned()
                } else {
                    tras!(AGENT_MCP_IF_NEEDED_ASK_OWNER_RAISE).to_owned()
                },
            ));
        }
        // MySQL is told a database's name up to the first `\x00` only: `mysql\x00…` is `mysql` to it,
        // while here it is neither the system database nor one with sensitive columns.
        if let Some(c) = arg_str(args, "database").and_then(|d| d.chars().find(|c| c.is_control())) {
            return Err(deny(
                tra!(AGENT_MCP_DATABASE_NAME_HAS_INVISIBLE_CHARACTER, code = format!("{:04X}", c as u32)),
                tras!(AGENT_MCP_REMOVE_TRY_AGAIN),
            ));
        }
        // A letter MySQL reads as an ASCII one: the server's database is then not the one the
        // sensitive marks name here (`guard::sql::read_as_ascii`).
        if cfg.kind == DbKind::Mysql {
            if let Some(c) = arg_str(args, "database").and_then(|d| d.chars().find(|c| self::guard::sql::read_as_ascii(*c))) {
                return Err(deny(
                    tra!(AGENT_MCP_DATABASE_NAME_HAS_LETTER_READ_AS_ASCII, ch = c, code = format!("{:04X}", c as u32)),
                    tras!(AGENT_MCP_NAME_HAS_LETTER_READ_AS_ASCII_HINT),
                ));
            }
        }
        let mut ctx = Ctx {
            state,
            agent: self,
            host,
            sens: sqltools::with_statement_text(cfg.kind, SensitiveSet::new(&access.sensitive)),
            cfg,
            access,
            level,
            limits: Limits::from(settings),
            timeout: Duration::from_secs(settings.timeout_secs as u64),
            relations: host.relations(),
            conns: &self.conns,
            client: client.to_owned(),
        };
        let kind = ctx.cfg.kind;
        // Partitions, generated columns, FTS indexes: the other copies of the marked columns.
        if matches!(kind, DbKind::Postgres | DbKind::Mysql | DbKind::Sqlite)
            && !ctx.access.sensitive.is_empty()
            && matches!(
                tool,
                "run_query"
                    | "sample_rows"
                    | "explain_query"
                    | "describe_table"
                    | "search_schema"
                    | "get_notes"
            )
        {
            sqltools::expand_sensitive(&mut ctx, args).await?;
        }
        let r = match (tool, kind) {
            ("list_databases", _) => list_databases(&ctx).await,
            ("list_schemas", _) => sqltools::list_schemas(&ctx, args).await,
            ("list_tables", _) => sqltools::list_tables(&ctx, args).await,
            ("describe_table", _) => sqltools::describe_table(&ctx, args).await,
            ("search_schema", _) => sqltools::search_schema(&ctx, args).await,
            ("sample_rows", _) => sqltools::sample_rows(&ctx, args).await,
            ("explain_query", _) => sqltools::explain_query(&ctx, args).await,
            ("run_query", DbKind::Mongodb) => mongotools::run_query(&ctx, args).await,
            ("run_query", DbKind::Redis) => redistools::run_query(&ctx, args).await,
            ("run_query", _) => sqltools::run_query(&ctx, args, None).await,
            ("list_collections", _) => mongotools::list_collections(&ctx, args).await,
            ("infer_schema", _) => mongotools::infer_schema(&ctx, args).await,
            ("find", _) => mongotools::find(&ctx, args).await,
            ("aggregate", _) => mongotools::aggregate(&ctx, args).await,
            ("scan_keys", _) => redistools::scan_keys(&ctx, args).await,
            ("key_info", _) => redistools::key_info(&ctx, args).await,
            ("get_key", _) => redistools::get_key(&ctx, args).await,
            ("request_write", _) => approval::request_write(&ctx, args).await,
            ("get_notes", _) => notetools::get_notes(&ctx, args).await,
            ("get_glossary", _) => notetools::get_glossary(&ctx, args).await,
            ("propose_notes", _) => notetools::propose_notes(&ctx, args).await,
            _ => Err(DbError::config(tra!(AGENT_MCP_NO_TOOL_TOOL, tool))),
        };
        if let Ok(rep) = &r {
            if let Some(d) = rep.json.get("database").and_then(Json::as_str) {
                entry.database = Some(d.to_owned());
            }
        }
        // The dedicated account was refused: perhaps a table it was not granted yet (created
        // after the last sync). Check, so the status bar can say a sync is due.
        if let Err(e) = &r {
            let refused = e
                .code
                .as_deref()
                .is_some_and(|c| c == "42501" || c.starts_with("1142") || c.starts_with("1143"));
            if refused
                && ctx.access.account.is_some()
                && matches!(kind, DbKind::Postgres | DbKind::Mysql)
            {
                let before = self.needs_sync.lock().unwrap().contains_key(&ctx.cfg.id);
                let _ = account::sync_check(state, self, &ctx.cfg.id).await;
                if before != self.needs_sync.lock().unwrap().contains_key(&ctx.cfg.id) {
                    self.status_changed(host).await;
                }
            }
        }
        r
    }
}

pub fn kind_label(kind: DbKind) -> &'static str {
    match kind {
        DbKind::Postgres => "PostgreSQL",
        DbKind::Mysql => "MySQL",
        DbKind::Sqlite => "SQLite",
        DbKind::Mongodb => "MongoDB",
        DbKind::Redis => "Redis",
    }
}

fn env_label(e: Environment) -> &'static str {
    match e {
        Environment::Prod => "production",
        Environment::Test => "test",
        Environment::Dev => "development",
    }
}

/// The statement of a call as logged: the query / statement / command, else the arguments.
fn statement_of(tool: &str, args: &Json) -> Option<String> {
    for k in ["query", "statement"] {
        if let Some(s) = args.get(k).and_then(Json::as_str) {
            return Some(s.to_owned());
        }
    }
    let mut a = args.as_object().cloned().unwrap_or_default();
    a.remove("connection");
    a.remove("database");
    if a.is_empty() {
        return None;
    }
    let _ = tool;
    Some(Json::Object(a).to_string())
}

fn list_connections(open: &[(ConnectionConfig, ConnAccess, Level)]) -> Reply {
    let list: Vec<Json> = open
        .iter()
        .map(|(c, a, l)| {
            let mut o = json!({
                "name": c.name,
                "type": kind_label(c.kind),
                "environment": env_label(c.environment),
                "production": c.environment == Environment::Prod,
                "level": l.key(),
                "levelLabel": l.label(),
            });
            if let Some(d) = c.database.as_deref().filter(|d| !d.trim().is_empty()) {
                o["defaultDatabase"] = json!(d);
            }
            if c.kind == DbKind::Sqlite {
                o["defaultDatabase"] = json!("main");
            }
            if !a.sensitive.is_empty() {
                o["hasHiddenColumns"] = json!(true);
            }
            o
        })
        .collect();
    let text = if list.is_empty() {
        tras!(AGENT_MCP_OWNER_HASNT_OPENED_ANY_CONNECTION).to_owned()
    } else {
        let names: Vec<String> = open
            .iter()
            .map(|(c, _, l)| {
                tra!(
                    AGENT_MCP_NAME_KIND_LEVEL,
                    name = c.name,
                    kind = kind_label(c.kind),
                    level = l.label()
                )
            })
            .collect();
        tra!(
            AGENT_MCP_LIST_COUNT_PLURAL_ONE_CONNECTION,
            list_count = list.len(),
            names = names.join(tras!(AGENT_MCP_LIST_SEP))
        )
    };
    Reply::new(text, json!({ "connections": list })).rows(open.len())
}

/// A connection's databases (Redis: the database numbers), from the cache when it is fresh;
/// `refresh` lists them again whatever the cache holds.
pub async fn databases_of(ctx: &Ctx<'_>, refresh: bool) -> DbResult<Arc<Vec<String>>> {
    if !refresh {
        if let Some((at, dbs)) = ctx.agent.databases.lock().unwrap().get(&ctx.cfg.id) {
            if at.elapsed() < DATABASES_FRESH {
                return Ok(dbs.clone());
            }
        }
    }
    let slot = ctx.slot(None, false).await?;
    let dbs: Vec<String> = {
        let _g = slot.gate.lock().await;
        if ctx.cfg.kind == DbKind::Redis {
            slot.conn
                .key_value()?
                .databases()
                .await?
                .iter()
                .map(|d| d.index.to_string())
                .collect()
        } else {
            slot.conn.base().list_databases().await?
        }
    };
    let dbs = Arc::new(dbs);
    ctx.agent
        .databases
        .lock()
        .unwrap()
        .insert(ctx.cfg.id.clone(), (Instant::now(), dbs.clone()));
    Ok(dbs)
}

async fn list_databases(ctx: &Ctx<'_>) -> DbResult<Reply> {
    let kind = ctx.cfg.kind;
    let slot = ctx.slot(None, false).await?;
    let _g = slot.gate.lock().await;
    let mut m = ctx.head(None);
    let n;
    if kind == DbKind::Redis {
        let kv = slot.conn.key_value()?;
        let dbs = kv.databases().await?;
        n = dbs.len();
        let list: Vec<Json> = dbs
            .iter()
            .map(|d| json!({"db": d.index, "keys": d.keys}))
            .collect();
        m.insert("databases".into(), json!(list));
    } else {
        let mut dbs = slot.conn.base().list_databases().await?;
        // MongoDB's own databases can't be read by an AI tool anyway.
        if !ctx.cfg.show_system_databases || kind == DbKind::Mongodb {
            let sys = kind.system_databases();
            dbs.retain(|d| !sys.contains(&d.as_str()));
        }
        n = dbs.len();
        m.insert("databases".into(), json!(dbs));
    }
    Ok(Reply::new(
        tra!(AGENT_MCP_N_PLURAL_ONE_DATABASE_OTHER, n),
        Json::Object(m),
    )
    .rows(n))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What can't be told is a pause; only a file that isn't there is none.
    #[test]
    fn paused_unless_it_is_sure_that_not() {
        let d = std::env::temp_dir().join(format!("v118_paused_{}", uuid::Uuid::new_v4().simple()));
        assert!(!left_paused(&d));
        std::fs::create_dir_all(&d).unwrap();
        assert!(!left_paused(&d));
        std::fs::write(d.join(PAUSED), "").unwrap();
        assert!(left_paused(&d));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::remove_file(d.join(PAUSED)).unwrap();
            std::os::unix::fs::symlink("/nowhere/at/all", d.join(PAUSED)).unwrap();
            assert!(left_paused(&d));
            std::fs::remove_file(d.join(PAUSED)).unwrap();
            std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o000)).unwrap();
            assert!(left_paused(&d));
            std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn calls_past_the_burst_take_turns() {
        let r = RateWatch::default();
        for _ in 0..RATE_BURST as usize {
            assert_eq!(r.note("c", "conn"), None);
        }
        assert!(r.throttled().is_empty());
        // Ten calls at the same moment: each waits for its own slot, 1/5 s apart.
        let waits: Vec<Duration> = (0..10).map(|_| r.note("c", "conn").unwrap()).collect();
        for (k, w) in waits.iter().enumerate() {
            let want = (k as f64 + 1.0) / RATE_PER_SEC;
            assert!((w.as_secs_f64() - want).abs() < 0.05, "{k}: {w:?}");
        }
        assert_eq!(r.throttled(), ["conn"]);
        // Another connection has its own bucket.
        assert_eq!(r.note("d", "other"), None);
    }

    #[test]
    fn concurrent_calls_are_not_let_through_together() {
        // 80 calls from 8 threads at once: 60 pass, the other 20 each get their own turn,
        // 1/5 s apart (none share a wait, so none are let through together).
        let r = std::sync::Arc::new(RateWatch::default());
        let threads: Vec<_> = (0..8)
            .map(|_| {
                let r = r.clone();
                // A test of the rate limit from plain threads; no text involved.
                #[allow(clippy::disallowed_methods)]
                std::thread::spawn(move || (0..10).map(|_| r.note("c", "conn")).collect::<Vec<_>>())
            })
            .collect();
        let all: Vec<Option<Duration>> = threads
            .into_iter()
            .flat_map(|t| t.join().unwrap())
            .collect();
        assert_eq!(
            all.iter().filter(|w| w.is_none()).count(),
            RATE_BURST as usize
        );
        let mut waits: Vec<f64> = all.iter().flatten().map(Duration::as_secs_f64).collect();
        waits.sort_by(|a, b| a.partial_cmp(b).unwrap());
        assert_eq!(waits.len(), 20);
        for pair in waits.windows(2) {
            assert!(pair[1] - pair[0] > 0.15, "{waits:?}");
        }
        assert!(waits[19] > 3.5, "{waits:?}");
    }

    #[test]
    fn structure_tools_are_not_counted() {
        for t in [
            "list_tables",
            "list_connections",
            "describe_table",
            "search_schema",
            "infer_schema",
            "key_info",
        ] {
            assert!(!rate_counted(t), "{t}");
        }
        for t in [
            "run_query",
            "sample_rows",
            "find",
            "aggregate",
            "get_key",
            "scan_keys",
            "explain_query",
        ] {
            assert!(rate_counted(t), "{t}");
        }
    }
}
