//! 问答模式 (1.14.0): the commands. The `*_in` functions take no Tauri state, for the
//! integration tests.
//!
//! - `qa_ask`: one AI request (1.9.0's `build_in` / `send_in`, task `Ask`) → the answer and
//!   what to do with it ([`Decision`]): run it, show it and wait, or — anything the read check
//!   refuses — treat it as a write (shown only; it can be opened in a query tab, where the
//!   usual confirmations and the backup-before-change apply). Nothing here runs a write.
//! - `qa_run`: runs a read on 问答's own connections through `agent::qaread` (read-only by the
//!   database, plan check, time and row limits), one at a time per connection.
//! - `qa_summarize`: 「让 AI 看结果」 — the first rows of a kept result, sensitive columns
//!   replaced by `[已隐藏]`.
//! - `qa_overview`: 「这个库是做什么的」; `qa_overview_save` keeps the owner's version.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value as Json};
use tauri::{AppHandle, Manager, State};

use crate::agent::access::{suggests_sensitive, Sensitive};
use crate::agent::conns::Conns;
use crate::agent::qaread::{self, Estimate, QaLimits, QaRun};
use crate::agent::sensitive::SensitiveSet;
use crate::ai::context::Picked;
use crate::ai::prefs::{self, SendLevel, SourceKind};
use crate::ai::prompt::{Correction, Task, TaskInput, Turn};
use crate::ai::providers;
use crate::ai::Ai;
use crate::commands::ai::{build_in, send_in, AskArgs, Built, Env};
use crate::drivers::{AnyConnection, DbKind};
use crate::error::{DbError, DbResult};
use crate::health::model::HealthStore;
use crate::qa::answer::{parse_ask, parse_overview, parse_summary, OverviewAnswer, QaAnswer};
use crate::qa::store::{ConnQa, HistoryEntry, QaSettings, QaStore, SavedOverview};
use crate::state::AppState;
use crate::store::config::{ConnectionConfig, Environment};
use crate::value::{Cell, ColumnMeta};

/// The code of 问答's refusal on MariaDB (1.18.0): it doesn't look up data there yet. The
/// agents' tools read MariaDB from 2.0.0; the run path still maps their refusal code
/// ([`crate::agent::conns::MARIADB_NOT_READ`]) to this one.
pub const QA_MARIADB: &str = "QA_MARIADB";

/// The code of 问答's refusal on a server that speaks MySQL's protocol but isn't recognised as
/// MySQL ([`crate::agent::conns::SERVER_NOT_READ`]).
pub const QA_SERVER: &str = "QA_SERVER";

/// Rows of a result kept for 「让 AI 看结果」.
const KEPT_ROWS: usize = 30;
/// Results kept (the latest ones).
const KEPT_MAX: usize = 20;
/// The result part of a summary request, at most.
const SUMMARY_BYTES: usize = 16 * 1024;
const SUMMARY_CELL: usize = 200;

/// 问答's state.
pub struct Qa {
    pub store: QaStore,
    /// Its own connections (the agent's switches, pauses and levels don't touch them).
    pub conns: Conns,
    /// One query at a time per connection.
    locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    running: Mutex<HashMap<String, Running>>,
    kept: Mutex<VecDeque<(String, Arc<Kept>)>>,
    /// User variables used where a password goes, per connection, this run (see
    /// [`history_put_in`]).
    used: Arc<crate::store::uservar::Used>,
}

struct Running {
    conn_id: String,
    abort: Option<tokio::task::AbortHandle>,
    conn: Arc<Mutex<Option<AnyConnection>>>,
}

/// A result kept in memory for 「让 AI 看结果」 (never written anywhere).
struct Kept {
    conn_id: String,
    database: Option<String>,
    question: String,
    sql: String,
    kind: DbKind,
    columns: Vec<String>,
    rows: Vec<Vec<Cell>>,
    hidden: Vec<bool>,
    total: usize,
    /// Names of sensitive columns / fields (lower case): the values of such keys inside a
    /// JSON value are masked when sent.
    names: HashSet<String>,
}

impl Qa {
    pub fn new(data_dir: &std::path::Path) -> Self {
        Self {
            store: QaStore::new(data_dir),
            conns: Conns::default(),
            locks: Mutex::new(HashMap::new()),
            running: Mutex::new(HashMap::new()),
            kept: Mutex::new(VecDeque::new()),
            used: Default::default(),
        }
    }

    /// What notes the variables used where a password goes, for
    /// [`crate::store::uservar::Linked`].
    pub fn used(&self) -> &Arc<crate::store::uservar::Used> {
        &self.used
    }

    fn lock_for(&self, conn_id: &str) -> Arc<tokio::sync::Mutex<()>> {
        self.locks.lock().unwrap_or_else(|e| e.into_inner()).entry(conn_id.to_owned()).or_default().clone()
    }

    /// Whether a query of this connection is running now.
    pub fn busy(&self, conn_id: &str) -> bool {
        self.lock_for(conn_id).try_lock().is_err()
    }

    fn keep(&self, id: &str, k: Kept) {
        let mut q = self.kept.lock().unwrap_or_else(|e| e.into_inner());
        q.retain(|(x, _)| x != id);
        q.push_back((id.to_owned(), Arc::new(k)));
        while q.len() > KEPT_MAX {
            q.pop_front();
        }
    }

    fn kept(&self, id: &str) -> Option<Arc<Kept>> {
        self.kept.lock().unwrap_or_else(|e| e.into_inner()).iter().find(|(x, _)| x == id).map(|(_, k)| k.clone())
    }

    /// Stops a request or a query: the task is dropped and the statement cancelled on the
    /// server; the connection's slots are dropped so no transaction is left behind.
    pub async fn cancel(&self, request_id: &str) -> bool {
        let r = self.running.lock().unwrap_or_else(|e| e.into_inner()).remove(request_id);
        let Some(r) = r else { return false };
        if let Some(a) = &r.abort {
            a.abort();
        }
        let conn = r.conn.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(c) = conn {
            let _ = c.cancel().await;
        }
        self.conns.forget(Some(&r.conn_id)).await;
        true
    }

    /// The connection changed or was deleted.
    /// Ask follows every write to the connection store, whichever path made it (the
    /// connection dialog, a `.dbconn` import, a project folder): its own connection is
    /// dropped, and a production auto-run choice goes once the connection isn't production.
    pub fn watch_store(self: &Arc<Self>, store: &crate::store::config::ConfigStore) {
        let qa = Arc::downgrade(self);
        store.on_change(Arc::new(move |c: crate::store::config::StoreChange| {
            let qa = qa.clone();
            Box::pin(async move {
                if let Some(qa) = qa.upgrade() {
                    qa.connection_changed(&c.id).await;
                    if let Some(after) = &c.after {
                        qa.environment_now(&c.id, after.environment);
                    }
                }
            })
        }));
    }

    pub async fn connection_changed(&self, conn_id: &str) {
        self.conns.forget(Some(conn_id)).await;
    }

    /// The connection was saved: when it isn't production (any more), a production auto-run
    /// choice is dropped, so becoming production again starts with auto-run off.
    pub fn environment_now(&self, conn_id: &str, environment: Environment) {
        if environment == Environment::Prod {
            return;
        }
        if self.store.settings().conn(conn_id).auto_run_prod.is_some() {
            let _ = self.store.update_settings(|s| {
                if let Some(c) = s.connections.get_mut(conn_id) {
                    c.auto_run_prod = None;
                }
            });
        }
    }
}

/// Whether read queries run without asking on this connection, in its environment now: on
/// production only what was turned on there (`auto_run_prod`); a choice made while it was a
/// test or development database never carries over.
pub fn auto_run(cfg: &ConnectionConfig, c: &ConnQa) -> bool {
    if cfg.environment == Environment::Prod {
        c.auto_run_prod == Some(true)
    } else {
        c.auto_run.unwrap_or(true)
    }
}

// ---------------------------------------------------------------------------------------
// Settings
// ---------------------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ConnQaInfo {
    pub conn: ConnQa,
    /// What applies now.
    pub auto_run: bool,
    pub production: bool,
    pub kind: DbKind,
    /// The AI source this connection would use, or why none.
    pub source: Option<SourceKind>,
    pub source_error: Option<String>,
    pub send: SendLevel,
    /// `claude` was found on this computer (the first-use guide recommends it).
    pub claude_found: bool,
    /// For an OpenAI-compatible source: the host questions go to (the intro names it).
    pub provider_host: Option<String>,
}

pub async fn conn_info_in(state: &AppState, ai: &Ai, qa: &Qa, conn_id: &str) -> DbResult<ConnQaInfo> {
    let cfg = state.store.get(conn_id).await?;
    let c = qa.store.settings().conn(conn_id);
    let p = ai.prefs.get();
    let ca = ai.prefs.conn(conn_id);
    let (source, source_error) = match prefs::source_for(&p, &ca) {
        Ok(s) => (Some(s), None),
        Err(e) => (None, Some(e.message)),
    };
    let claude_found = crate::i18n::spawn_blocking({
        let ai_claude = ai.claude();
        move || ai_claude.is_some()
    })
    .await
    .unwrap_or(false);
    let provider_host = match source {
        Some(SourceKind::OpenAi) => crate::ai::http::Url::parse(&p.openai_base_url).ok().map(|u| u.host),
        _ => None,
    };
    Ok(ConnQaInfo {
        provider_host,
        auto_run: auto_run(&cfg, &c),
        production: cfg.environment == Environment::Prod,
        kind: cfg.kind,
        source,
        source_error,
        send: prefs::effective_send(&cfg, &ca),
        claude_found,
        conn: c,
    })
}

#[tauri::command]
pub async fn qa_conn_get(state: State<'_, AppState>, ai: State<'_, Arc<Ai>>, qa: State<'_, Arc<Qa>>, conn_id: String) -> DbResult<ConnQaInfo> {
    conn_info_in(&state, &ai, &qa, &conn_id).await
}

pub async fn conn_set_in(state: &AppState, qa: &Qa, conn_id: &str, mut c: ConnQa) -> DbResult<()> {
    let cfg = state.store.get(conn_id).await?;
    let before = qa.store.settings().conn(conn_id);
    let prod = cfg.environment == Environment::Prod;
    // Production's auto-run is set only while the connection is production (the dialog has
    // shown the risk); the other environment's choice is kept as it was.
    if prod {
        c.auto_run = before.auto_run;
    } else {
        if c.auto_run_prod == Some(true) && before.auto_run_prod != Some(true) {
            return Err(DbError::config(trs!(QA_PROD_AUTO_RUN_ONLY_ON_PROD)).with_code("QA_PROD_AUTO_RUN"));
        }
        c.auto_run_prod = None;
    }
    // Results are data: on production nothing of them goes to the AI (as samples don't, 1.9.0).
    if c.ai_sees_results && cfg.environment == Environment::Prod {
        return Err(DbError::config(trs!(QA_PROD_NO_RESULTS_TO_AI)).with_code("QA_PROD_RESULTS"));
    }
    if c.overview_samples && cfg.environment == Environment::Prod {
        return Err(DbError::config(trs!(AI_PRODUCTION_DATA_ISNT_SENT_AI)).with_code("AI_PROD_SAMPLES"));
    }
    qa.store.update_settings(|s| {
        s.connections.insert(conn_id.to_owned(), c);
    })
}

#[tauri::command]
pub async fn qa_conn_set(state: State<'_, AppState>, qa: State<'_, Arc<Qa>>, conn_id: String, conn: ConnQa) -> DbResult<()> {
    conn_set_in(&state, &qa, &conn_id, conn).await
}

#[tauri::command]
pub async fn qa_settings_get(qa: State<'_, Arc<Qa>>) -> DbResult<QaSettings> {
    let mut s = qa.store.settings();
    s.connections.clear();
    Ok(s)
}

#[tauri::command]
pub async fn qa_settings_set(qa: State<'_, Arc<Qa>>, settings: QaSettings) -> DbResult<()> {
    qa.store.update_settings(|s| {
        s.timeout_secs = settings.timeout_secs;
        s.max_rows = settings.max_rows;
        s.max_cost = settings.max_cost;
        s.max_est_rows = settings.max_est_rows;
    })?;
    // SQLite's time limit is set when its connection opens; the others per statement.
    qa.conns.forget(None).await;
    Ok(())
}

/// 「用 Claude Code」 in the first-use guide: the found `claude` becomes the AI source.
#[tauri::command]
pub async fn qa_use_claude_code(ai: State<'_, Arc<Ai>>) -> DbResult<()> {
    if ai.claude().is_none() {
        return Err(DbError::config(trs!(AI_CLAUDE_COMMAND_WASNT_FOUND)).with_code("AI_NO_CLAUDE"));
    }
    let mut p = ai.prefs.get();
    p.source = SourceKind::ClaudeCode;
    ai.prefs.set(p)
}

// ---------------------------------------------------------------------------------------
// Asking
// ---------------------------------------------------------------------------------------

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct QaAskArgs {
    pub conn_id: String,
    pub database: Option<String>,
    pub question: String,
    /// Earlier questions of this thread, oldest first: question, understanding, SQL — never
    /// results or filled-in sentences.
    pub history: Vec<Turn>,
    /// The last question's understanding with the owner's changes (「改理解」).
    pub corrections: Vec<Correction>,
}

/// What to do with the answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Decision {
    /// No query in the answer.
    None,
    /// A read; run it now.
    Auto,
    /// A read; show it and wait for 「运行」 (production, or auto-run off).
    Confirm,
    /// The read check refused it (a write, or can't tell): shown only.
    Write,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QaAsked {
    pub answer: QaAnswer,
    pub decision: Decision,
    /// Why the read check refused it (translated), for 「会改数据」.
    pub refused: Option<String>,
    pub ai_ms: u64,
    pub log_id: i64,
    pub source_label: String,
    pub model: String,
    pub tables: Vec<String>,
}

/// What the read check says about `sql` on this connection, and the decision.
pub async fn decide(cfg: &ConnectionConfig, c: &ConnQa, sql: &str) -> (Decision, Option<String>) {
    if sql.trim().is_empty() {
        return (Decision::None, None);
    }
    let kind = cfg.kind;
    let (r, made) = crate::i18n::agent_recorded(async move { qaread::check_text(kind, sql) }).await;
    match r {
        Err(e) => (Decision::Write, Some(owner_text(&e.message, &made))),
        Ok(()) if auto_run(cfg, c) => (Decision::Auto, None),
        Ok(()) => (Decision::Confirm, None),
    }
}

/// An agent-made (Chinese) text in the UI language.
fn owner_text(message: &str, made: &[crate::i18n::Made]) -> String {
    crate::i18n::shown(message, made, crate::i18n::ui())
}

/// The connection must send something to the AI and not be Redis.
async fn usable(state: &AppState, ai: &Ai, conn_id: &str) -> DbResult<ConnectionConfig> {
    let cfg = state.store.get(conn_id).await?;
    if cfg.kind == DbKind::Redis {
        return Err(DbError::unsupported(trs!(QA_REDIS_NOT_SUPPORTED)).with_code("QA_REDIS"));
    }
    if prefs::effective_send(&cfg, &ai.prefs.conn(conn_id)) == SendLevel::None {
        return Err(DbError::config(trs!(QA_CONN_ASK_OFF)).with_code("AI_SEND_NONE"));
    }
    Ok(cfg)
}

/// MariaDB, by the sidebar's metadata connection (the one the schema is read on next, opened
/// here when it isn't yet): asking stops before anything goes to the AI. Can't connect: not
/// known here, the schema read right after says why.
async fn on_mariadb(state: &AppState, cfg: &ConnectionConfig) -> bool {
    if cfg.kind != DbKind::Mysql {
        return false;
    }
    match state.meta(&cfg.id, None).await {
        Ok(conn) => crate::agent::conns::mariadb(&conn).await,
        Err(_) => false,
    }
}

/// The database a question is about: the one chosen in the tab, else the connection's own
/// (as `qa_run` does), so a connection never expanded in the sidebar can still be asked.
/// An error on the AI's side carries an `AI_…` code, so the card says the AI gave no usable
/// answer instead of 「查询出错了」. The specific codes (`AI_UNREACHABLE`,
/// `AI_NO_RESPONSE`, `AI_HTTP_500`…) stay.
fn ai_side(e: DbError) -> DbError {
    if e.code.as_deref().is_some_and(|c| c.starts_with("AI_") || c == "QA_CANCELLED") {
        e
    } else {
        e.with_code("AI_FAILED")
    }
}

fn ask_database(chosen: &Option<String>, cfg: &ConnectionConfig) -> Option<String> {
    chosen.clone().filter(|d| !d.is_empty()).or_else(|| cfg.database.clone().filter(|d| !d.is_empty()))
}

pub async fn ask_in(env: &Env<'_>, qa: &Qa, args: &QaAskArgs) -> DbResult<QaAsked> {
    let cfg = usable(env.state, env.ai, &args.conn_id).await?;
    let ask = AskArgs {
        conn_id: args.conn_id.clone(),
        database: ask_database(&args.database, &cfg),
        task: Task::Ask,
        input: TaskInput {
            question: args.question.clone(),
            history: args.history.clone(),
            corrections: args.corrections.clone(),
            ..Default::default()
        },
        overview_samples: false,
    };
    crate::agent::qaread::system_database(cfg.kind, ask.database.as_deref())?;
    if on_mariadb(env.state, &cfg).await {
        return Err(DbError::unsupported(trs!(QA_MARIADB_ASK)).with_code(QA_MARIADB));
    }
    let built = build_in(env, &ask).await?;
    let (res, text) = send_in(env.ai, &env.state.secrets, &built, Task::Ask, &|_| {}).await.map_err(ai_side)?;
    if let Some(why) = res.refused {
        return Err(DbError::query(why).with_code("AI_REFUSED"));
    }
    let answer = parse_ask(&text).ok_or_else(|| {
        DbError::connection(trs!(COMMANDS_AIS_ANSWER_HAS_WRONG_FORMAT_SO))
            .with_detail(text.chars().take(600).collect::<String>())
            .with_code("AI_BAD_ANSWER")
    })?;
    let c = qa.store.settings().conn(&cfg.id);
    let (decision, refused) = decide(&cfg, &c, &answer.sql).await;
    Ok(QaAsked {
        answer,
        decision,
        refused,
        ai_ms: res.total_ms,
        log_id: res.log_id,
        source_label: res.source_label.to_owned(),
        model: res.model,
        tables: res.tables,
    })
}

fn env_of<'a>(app: &'a AppHandle, state: &'a AppState, ai: &'a Ai) -> Env<'a> {
    let notes: &'a crate::notes::Notes = app.state::<Arc<crate::notes::Notes>>().inner().as_ref();
    let vrels: &'a crate::store::virtual_relations::VirtualRelations =
        app.state::<Arc<crate::store::virtual_relations::VirtualRelations>>().inner().as_ref();
    Env { state, ai, notes, vrels, marks: Vec::new() }
}

fn marks_of(app: &AppHandle, conn_id: &str) -> Vec<Sensitive> {
    app.try_state::<Arc<crate::agent::Agent>>().map(|a| a.access.get(conn_id).sensitive).unwrap_or_default()
}

/// Runs `fut` as a cancellable request `request_id` of connection `conn_id`.
pub async fn tracked<T: Send + 'static>(
    qa: &Arc<Qa>,
    request_id: &str,
    conn_id: &str,
    conn: Arc<Mutex<Option<AnyConnection>>>,
    fut: impl std::future::Future<Output = DbResult<T>> + Send + 'static,
) -> DbResult<T> {
    let task = crate::i18n::spawn(fut);
    qa.running.lock().unwrap_or_else(|e| e.into_inner()).insert(
        request_id.to_owned(),
        Running { conn_id: conn_id.to_owned(), abort: Some(task.abort_handle()), conn },
    );
    let out = task.await;
    qa.running.lock().unwrap_or_else(|e| e.into_inner()).remove(request_id);
    match out {
        Ok(r) => r,
        Err(e) if e.is_cancelled() => Err(DbError::query(trs!(COMMANDS_CANCELED)).with_code("QA_CANCELLED")),
        Err(e) => Err(DbError::internal(e.to_string())),
    }
}

#[tauri::command]
pub async fn qa_ask(app: AppHandle, qa: State<'_, Arc<Qa>>, request_id: String, args: QaAskArgs) -> DbResult<QaAsked> {
    let qa = qa.inner().clone();
    let app2 = app.clone();
    let qa2 = qa.clone();
    let conn_id = args.conn_id.clone();
    tracked(&qa, &request_id, &conn_id, Arc::default(), async move {
        let state = app2.state::<AppState>();
        let ai = app2.state::<Arc<Ai>>().inner().clone();
        let mut env = env_of(&app2, &state, &ai);
        env.marks = marks_of(&app2, &args.conn_id);
        ask_in(&env, &qa2, &args).await
    })
    .await
}

// ---------------------------------------------------------------------------------------
// Running
// ---------------------------------------------------------------------------------------

/// Columns / fields whose values never go to the AI: the agent's marks (with what the
/// database derives from them), the health check's plaintext password and personal data
/// columns, and columns named like sensitive data. Fail closed: when the derived copies can't
/// be worked out, `Err`.
pub async fn ai_sensitive(
    state: &AppState,
    ai: &Ai,
    vrels: &crate::store::virtual_relations::VirtualRelations,
    health: Option<&HealthStore>,
    cfg: &ConnectionConfig,
    database: &str,
    marks: &[Sensitive],
) -> DbResult<SensitiveSet> {
    let kind = cfg.kind;
    let mut set = SensitiveSet::new(marks);
    if kind != DbKind::Mongodb && !marks.is_empty() {
        let conn = state.open_dedicated(&cfg.id, (kind != DbKind::Sqlite).then_some(database)).await?;
        let r = crate::commands::notes::sensitive_for(kind, &conn, cfg.file_path.as_deref(), database, marks).await;
        let _ = conn.base().close().await;
        set = r?;
    }
    let mut extra: Vec<Sensitive> = Vec::new();
    if let Some(h) = health {
        if let Ok(file) = h.load(&cfg.id) {
            for run in [file.last.as_ref(), file.base()].into_iter().flatten() {
                for f in &run.findings {
                    if f.check != "plaintext_password" && f.check != "personal_data" {
                        continue;
                    }
                    let (Some(t), Some(c)) = (&f.target.table, &f.target.column) else { continue };
                    extra.push(Sensitive {
                        database: f.target.database.clone(),
                        schema: f.target.schema.clone(),
                        table: t.clone(),
                        name: c.clone(),
                    });
                }
            }
        }
    }
    if kind != DbKind::Mongodb {
        let schema = match ai.cached_schema(&cfg.id, database) {
            Some(s) => s,
            None => {
                let s = Arc::new(crate::commands::ai::read_schema(state, vrels, cfg, database).await?);
                ai.cache_schema(&cfg.id, database, s.clone());
                s
            }
        };
        for t in &schema.tables {
            for c in &t.columns {
                if suggests_sensitive(&c.name) {
                    extra.push(Sensitive { database: Some(database.to_owned()), schema: t.schema.clone(), table: t.name.clone(), name: c.name.clone() });
                }
            }
        }
    }
    Ok(set.with_items(extra))
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct QaRunArgs {
    pub conn_id: String,
    pub database: Option<String>,
    pub sql: String,
    pub question: String,
    /// 「仍然运行」: skip the plan check (still read-only, still the time and row limits).
    pub force: bool,
    /// The owner clicked 「运行」 (not run on its own after the answer came): it runs even
    /// when auto-run is off for the connection's environment now, or the statement calls a
    /// function defined in the database. Without it the backend checks the environment again.
    pub confirmed: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QaRunOut {
    /// Pass to `qa_summarize`.
    pub run_id: String,
    pub columns: Vec<ColumnMeta>,
    pub rows: Vec<Vec<Cell>>,
    /// Per column: its values never go to the AI (shown to the owner all the same).
    pub ai_hidden: Vec<bool>,
    /// Why more than the marked columns don't go to the AI (a check that couldn't be done, a
    /// view whose definition can't be seen), in the UI language.
    pub ai_hidden_why: Vec<String>,
    pub truncated: bool,
    pub elapsed_ms: f64,
    pub estimate: Option<Estimate>,
    pub max_rows: usize,
    /// Reading stopped at 16 MB: only the rows shown were read.
    pub bytes_capped: bool,
    /// Values cut to 64 KB (each ends with a note saying so).
    pub cells_cut: usize,
    /// Why no column goes to the AI, when the owner is told (`"madeName"`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub all_hidden: Option<qaread::AllHidden>,
    /// Per column: text made of whole objects, shown as `[已隐藏]` (MongoDB 8, with anything
    /// marked). Empty: none.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub objects_as_text: Vec<bool>,
}

pub struct RunDeps<'a> {
    pub state: &'a AppState,
    pub ai: &'a Ai,
    pub vrels: &'a crate::store::virtual_relations::VirtualRelations,
    pub health: Option<&'a HealthStore>,
    pub marks: Vec<Sensitive>,
}

pub async fn run_in(
    d: &RunDeps<'_>,
    qa: &Qa,
    args: &QaRunArgs,
    run_id: &str,
    running: &Mutex<Option<AnyConnection>>,
) -> DbResult<QaRunOut> {
    let cfg = d.state.store.get(&args.conn_id).await?;
    if cfg.kind == DbKind::Redis {
        return Err(DbError::unsupported(trs!(QA_REDIS_NOT_SUPPORTED)).with_code("QA_REDIS"));
    }
    let settings = qa.store.settings();
    // The environment as it is now, not when the tab opened: run on its own only if this
    // environment's auto-run is on (production: only when turned on there).
    if !args.confirmed && !args.force && !auto_run(&cfg, &settings.conn(&cfg.id)) {
        let why = if cfg.environment == Environment::Prod { trs!(QA_CONFIRM_PROD) } else { trs!(QA_CONFIRM_OFF) };
        return Err(DbError::query(why).with_code(qaread::QA_CONFIRM));
    }
    let limits = QaLimits {
        timeout: std::time::Duration::from_secs(u64::from(settings.timeout_secs)),
        max_rows: settings.max_rows as usize,
        max_cost: settings.max_cost,
        max_est_rows: settings.max_est_rows,
    };
    let database = match (&args.database, cfg.kind) {
        (_, DbKind::Sqlite) => "main".to_owned(),
        (Some(db), _) if !db.is_empty() => db.clone(),
        _ => cfg.database.clone().filter(|d| !d.is_empty()).ok_or_else(|| DbError::config(trs!(COMMANDS_CHOOSE_DATABASE_FIRST)))?,
    };
    // Which columns may go to the AI: worked out only when 「让 AI 看结果」 is on (else none
    // ever goes, and nothing is computed).
    let sees = settings.conn(&cfg.id).ai_sees_results && cfg.environment != Environment::Prod;
    let ai_sens = if sees {
        // Can't be worked out: nothing of the result goes (every column hidden below).
        // Other sessions' statement text and stored settings never go either.
        ai_sensitive(d.state, d.ai, d.vrels, d.health, &cfg, &database, &d.marks)
            .await
            .ok()
            .map(|s| crate::agent::sqltools::with_statement_text(cfg.kind, s))
    } else {
        None
    };
    // Nothing goes when it can't be worked out: an "everything" set makes every column hidden.
    let no_marks = SensitiveSet::default();
    let lock = qa.lock_for(&cfg.id);
    let _one = lock.lock().await;
    let run = QaRun {
        state: d.state,
        conns: &qa.conns,
        cfg: &cfg,
        database: (cfg.kind != DbKind::Sqlite).then_some(database.as_str()),
        limits,
        ai_sens: ai_sens.as_ref().unwrap_or(&no_marks),
        check_plan: !args.force,
        confirmed: args.confirmed || args.force,
        running,
    };
    let (r, made) = crate::i18n::agent_recorded(qaread::run(&run, &args.sql)).await;
    let mut out = r.map_err(|mut e| {
        // The agents' refusal on MariaDB, said as 问答 (nothing was sent on the connection).
        if e.code.as_deref() == Some(crate::agent::conns::MARIADB_NOT_READ) {
            return DbError::unsupported(trs!(QA_MARIADB_RUN)).with_code(QA_MARIADB);
        }
        // Not recognised as MySQL: nothing but the server's identity was asked.
        if e.code.as_deref() == Some(crate::agent::conns::SERVER_NOT_READ) {
            return DbError::unsupported(tr!(QA_SERVER_NOT_READ, what = e.detail.clone().unwrap_or_default())).with_code(QA_SERVER);
        }
        e.message = owner_text(&e.message, &made);
        e.hint = e.hint.map(|h| owner_text(&h, &made));
        e
    })?;
    out.ai_hidden_why = out.ai_hidden_why.iter().map(|w| owner_text(w, &made)).collect();
    if !sees || ai_sens.is_none() {
        out.ai_hidden = vec![true; out.result.columns.len()];
        if sees {
            out.ai_hidden_why = vec![trs!(QA_AI_HIDDEN_MARKS_UNKNOWN).to_owned()];
        }
    }
    qa.keep(
        run_id,
        Kept {
            conn_id: cfg.id.clone(),
            database: Some(database.clone()),
            question: args.question.clone(),
            sql: args.sql.clone(),
            kind: cfg.kind,
            columns: out.result.columns.iter().map(|c| c.name.clone()).collect(),
            rows: out.result.rows.iter().take(KEPT_ROWS).cloned().collect(),
            hidden: out.ai_hidden.clone(),
            total: out.result.rows.len(),
            // MySQL / MariaDB: a statement reads other databases too, whose marks count as well.
            names: ai_sens.as_ref().map(|s| s.names((cfg.kind != DbKind::Mysql).then_some(database.as_str()))).unwrap_or_default(),
        },
    );
    Ok(QaRunOut {
        run_id: run_id.to_owned(),
        columns: out.result.columns,
        rows: out.result.rows,
        ai_hidden: out.ai_hidden,
        ai_hidden_why: out.ai_hidden_why,
        truncated: out.truncated,
        elapsed_ms: out.elapsed_ms,
        estimate: out.estimate,
        max_rows: limits.max_rows,
        bytes_capped: out.cut.bytes_capped,
        cells_cut: out.cut.cells_cut,
        // Said only when the AI could have seen the rest.
        all_hidden: out.all_hidden.filter(|_| sees),
        objects_as_text: if out.objects_as_text.iter().any(|t| *t) { out.objects_as_text } else { Vec::new() },
    })
}

#[tauri::command]
pub async fn qa_run(app: AppHandle, qa: State<'_, Arc<Qa>>, request_id: String, args: QaRunArgs) -> DbResult<QaRunOut> {
    let qa = qa.inner().clone();
    let qa2 = qa.clone();
    let app2 = app.clone();
    let conn: Arc<Mutex<Option<AnyConnection>>> = Arc::default();
    let conn2 = conn.clone();
    let rid = request_id.clone();
    let conn_id = args.conn_id.clone();
    tracked(&qa, &request_id, &conn_id, conn, async move {
        let state = app2.state::<AppState>();
        let ai = app2.state::<Arc<Ai>>().inner().clone();
        let vrels = app2.state::<Arc<crate::store::virtual_relations::VirtualRelations>>().inner().clone();
        let health = app2.try_state::<Arc<HealthStore>>().map(|h| h.inner().clone());
        let deps = RunDeps { state: &state, ai: &ai, vrels: &vrels, health: health.as_deref(), marks: marks_of(&app2, &args.conn_id) };
        run_in(&deps, &qa2, &args, &rid, &conn2).await
    })
    .await
}

/// 「会改数据」: what the app itself reads from the statement (never the AI's word for it),
/// and about how many rows it would touch.
#[derive(Debug, Clone, Default, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct WritePreview {
    /// The statement's keyword (`delete`, `update`, `insert`, `drop`…) or MongoDB method.
    pub op: String,
    /// Tables / collections it changes, as written.
    pub targets: Vec<String>,
    /// The app can't tell everything it changes (a program, several statements…).
    pub unknown: bool,
    /// About how many rows (documents); `None`: can't estimate.
    pub rows: Option<f64>,
    /// `rows` is only the most it can change (the rows the plan reads; MySQL when the share
    /// its condition keeps wasn't worked out): 「最多大约」.
    pub rows_upper: bool,
    /// SQLite (1.15.0): `rows` was counted exactly on a read-only connection.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub counted: bool,
    /// SQLite: other tables it writes through triggers or foreign key actions, not counted.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub not_counted: Vec<String>,
    /// A trigger or foreign key action also writes the target table itself: more of its rows
    /// may change than `rows` (not counted).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub same_table: bool,
}

/// What a statement would change, read locally: the backup scope (1.12.0) for SQL, the shell
/// parser for MongoDB.
pub fn write_scope(kind: DbKind, sql: &str) -> WritePreview {
    let mut out = WritePreview::default();
    if kind == DbKind::Mongodb {
        match crate::drivers::mongodb::shell::parse_statement(sql) {
            Ok(crate::drivers::mongodb::shell::Statement::Collection { collection, call, .. }) => {
                out.op = call.name.clone();
                out.targets.push(collection);
            }
            Ok(st) => {
                out.op = st.method().to_owned();
                out.unknown = true;
            }
            Err(_) => out.unknown = true,
        }
        return out;
    }
    let d = crate::agent::guard::sql::Dialect::of(kind);
    let bs = if kind == DbKind::Mysql { crate::agent::guard::sql::Backslash::Escapes } else { crate::agent::guard::sql::Backslash::Literal };
    let toks = d.and_then(|d| crate::agent::guard::sql::lex(sql, d, bs).ok()).unwrap_or_default();
    let stmts = crate::agent::guard::sql::statements(&toks);
    out.op = stmts.first().and_then(|st| crate::agent::guard::sql::first_keyword(st)).unwrap_or_default().to_ascii_lowercase();
    let scope = crate::backup::scope::analyze(kind, sql);
    out.targets = scope
        .targets
        .iter()
        .map(|t| match &t.schema {
            Some(s) => format!("{s}.{}", t.name),
            None => t.name.clone(),
        })
        .chain(scope.dropped_schemas.iter().cloned())
        .chain(scope.dropped_databases.iter().cloned())
        .take(50)
        .collect();
    out.unknown = scope.unknown.is_some() || stmts.len() != 1 || (out.targets.is_empty() && out.op != "select");
    out
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct QaWriteArgs {
    pub conn_id: String,
    pub database: Option<String>,
    pub sql: String,
}

pub async fn write_preview_in(d: &RunDeps<'_>, qa: &Qa, args: &QaWriteArgs, running: &Mutex<Option<AnyConnection>>) -> DbResult<WritePreview> {
    let cfg = d.state.store.get(&args.conn_id).await?;
    let mut out = write_scope(cfg.kind, &args.sql);
    if cfg.kind == DbKind::Sqlite {
        // 1.15.0: counted on a read-only connection (novice::sqlite_count), or 「估算不了」.
        let Some(path) = cfg.file_path.clone().filter(|p| !p.trim().is_empty()) else { return Ok(out) };
        let timeout = std::time::Duration::from_secs(u64::from(qa.store.settings().timeout_secs.clamp(1, 10)));
        let sql = args.sql.clone();
        let counted = crate::i18n::spawn_blocking(move || crate::novice::sqlite_count::count(std::path::Path::new(&path), &sql, timeout))
            .await
            .ok()
            .flatten();
        if let Some(c) = counted {
            out.rows = Some(c.rows as f64);
            out.counted = true;
            out.not_counted = c.others;
            out.same_table = c.same_table;
        }
        return Ok(out);
    }
    if cfg.kind == DbKind::Redis {
        return Ok(out);
    }
    let Some(database) = args.database.clone().filter(|x| !x.is_empty()).or_else(|| cfg.database.clone().filter(|x| !x.is_empty())) else {
        return Ok(out);
    };
    let settings = qa.store.settings();
    let limits = QaLimits {
        timeout: std::time::Duration::from_secs(u64::from(settings.timeout_secs)),
        max_rows: settings.max_rows as usize,
        max_cost: settings.max_cost,
        max_est_rows: settings.max_est_rows,
    };
    let lock = qa.lock_for(&cfg.id);
    let _one = lock.lock().await;
    let none = SensitiveSet::default();
    let run = QaRun { state: d.state, conns: &qa.conns, cfg: &cfg, database: Some(database.as_str()), limits, ai_sens: &none, check_plan: true, confirmed: false, running };
    let (r, _) = crate::i18n::agent_recorded(qaread::write_estimate(&run, &args.sql)).await;
    // Can't connect or the database refuses: "can't estimate", not an error on the card.
    let rows = r.ok().flatten();
    out.rows = rows.map(|w| w.rows);
    out.rows_upper = rows.is_some_and(|w| w.upper);
    Ok(out)
}

/// What a write from the history changes, read locally again (no connection, no estimate):
/// the history keeps only the statement.
#[tauri::command]
pub async fn qa_write_scope(state: State<'_, AppState>, conn_id: String, sql: String) -> DbResult<WritePreview> {
    let cfg = state.store.get(&conn_id).await?;
    Ok(write_scope(cfg.kind, &sql))
}

#[tauri::command]
pub async fn qa_write_preview(app: AppHandle, qa: State<'_, Arc<Qa>>, request_id: String, args: QaWriteArgs) -> DbResult<WritePreview> {
    let qa = qa.inner().clone();
    let qa2 = qa.clone();
    let conn: Arc<Mutex<Option<AnyConnection>>> = Arc::default();
    let conn2 = conn.clone();
    let conn_id = args.conn_id.clone();
    tracked(&qa, &request_id, &conn_id, conn, async move {
        let state = app.state::<AppState>();
        let ai = app.state::<Arc<Ai>>().inner().clone();
        let vrels = app.state::<Arc<crate::store::virtual_relations::VirtualRelations>>().inner().clone();
        let deps = RunDeps { state: &state, ai: &ai, vrels: &vrels, health: None, marks: Vec::new() };
        write_preview_in(&deps, &qa2, &args, &conn2).await
    })
    .await
}

#[tauri::command]
pub async fn qa_cancel(qa: State<'_, Arc<Qa>>, request_id: String) -> DbResult<bool> {
    Ok(qa.cancel(&request_id).await)
}

#[tauri::command]
pub async fn qa_busy(qa: State<'_, Arc<Qa>>, conn_id: String) -> DbResult<bool> {
    Ok(qa.busy(&conn_id))
}

// ---------------------------------------------------------------------------------------
// 让 AI 看结果
// ---------------------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QaSummary {
    pub summary: String,
    /// Rows that went out.
    pub sent_rows: usize,
    /// Exactly what went out (as in the request log).
    pub sent: String,
    pub log_id: i64,
    pub ai_ms: u64,
}

/// The result part of a summary request: a header line and tab-separated rows, sensitive
/// columns as `[已隐藏]`, cells cut, at most [`SUMMARY_BYTES`] (fewer rows when longer).
/// A JSON value with the values of keys named like sensitive data (at any depth) replaced
/// by `[已隐藏]`. `None`: it looks like JSON but can't be read (cut, broken): hide it whole.
fn mask_json(t: &str, names: &HashSet<String>) -> Option<String> {
    fn walk(v: &mut Json, names: &HashSet<String>, hidden: &str, depth: usize) -> bool {
        if depth > 64 {
            return false;
        }
        match v {
            Json::Object(m) => {
                for (k, x) in m.iter_mut() {
                    if names.contains(&k.to_lowercase()) || suggests_sensitive(k) {
                        *x = Json::String(hidden.to_owned());
                    } else if !walk(x, names, hidden, depth + 1) {
                        return false;
                    }
                }
                true
            }
            Json::Array(a) => a.iter_mut().all(|x| walk(x, names, hidden, depth + 1)),
            _ => true,
        }
    }
    let mut v: Json = serde_json::from_str(t).ok()?;
    walk(&mut v, names, trs!(QA_HIDDEN_VALUE), 0).then(|| v.to_string())
}

fn result_text(columns: &[String], rows: &[Vec<Cell>], hidden: &[bool], names: &HashSet<String>) -> (String, usize) {
    let hidden_word = trs!(QA_HIDDEN_VALUE);
    let cell = |c: &Cell, i: usize| -> String {
        if hidden.get(i).copied().unwrap_or(true) {
            return hidden_word.to_owned();
        }
        let s = match c {
            Cell::Null => "NULL".to_owned(),
            Cell::Text(t) if t.trim_start().starts_with(['{', '[']) => match mask_json(t.trim(), names) {
                Some(m) => m.chars().take(SUMMARY_CELL).collect(),
                None => return hidden_word.to_owned(),
            },
            Cell::Text(t) => t.chars().take(SUMMARY_CELL).collect(),
            Cell::Blob { blob } => format!("<{} bytes>", blob.len),
        };
        crate::qa::prompt::tag_safe(&s.replace(['\t', '\n', '\r'], " "))
    };
    let mut out = columns.iter().map(|c| crate::qa::prompt::tag_safe(c)).collect::<Vec<_>>().join("\t");
    let mut n = 0;
    for row in rows {
        let line = row.iter().enumerate().map(|(i, c)| cell(c, i)).collect::<Vec<_>>().join("\t");
        if out.len() + line.len() + 1 > SUMMARY_BYTES {
            break;
        }
        out.push('\n');
        out.push_str(&line);
        n += 1;
    }
    (out, n)
}

pub async fn summarize_in(state: &AppState, ai: &Ai, qa: &Qa, run_id: &str) -> DbResult<QaSummary> {
    let k = qa.kept(run_id).ok_or_else(|| DbError::config(trs!(QA_NO_RESULT_TO_SUMMARIZE)))?;
    let cfg = usable(state, ai, &k.conn_id).await?;
    let settings = qa.store.settings();
    if !settings.conn(&cfg.id).ai_sees_results || cfg.environment == Environment::Prod {
        return Err(DbError::config(trs!(QA_RESULTS_TO_AI_OFF)).with_code("QA_RESULTS_OFF"));
    }
    let p = ai.prefs.get();
    let source = prefs::source_for(&p, &ai.prefs.conn(&cfg.id))?;
    let (data, sent_rows) = result_text(&k.columns, &k.rows, &k.hidden, &k.names);
    let lang = if k.kind == DbKind::Mongodb { "js" } else { "sql" };
    // Hidden like everything sent to an AI; what can't be hidden exactly isn't sent (1.17.0).
    let sql = crate::commands::ai::mask(k.kind, &k.sql)?;
    let question = crate::commands::ai::mask_prose(&k.question)?;
    crate::commands::ai::not_linked(&state.linked, &[&k.sql, &k.question])?;
    let task = tr!(
        QA_SUMMARIZE_TASK,
        question = crate::qa::prompt::tag_safe(&crate::qa::prompt::clip(&question, crate::qa::prompt::MAX_QUESTION)),
        lang,
        sql,
        rows = k.total,
        sent = sent_rows,
        data
    );
    let system = crate::qa::prompt::system(Some(k.kind), None, Task::Summarize);
    let hint = crate::ai::prompt::json_instruction(Task::Summarize);
    let prepared = providers::prepare(
        &p,
        source,
        if source == SourceKind::ClaudeCode { ai.claude() } else { None },
        &providers::Request { system: &system, context: "", task: &task, schema: Task::Summarize.schema(), json_hint: &hint },
    )?;
    let built = Built {
        prepared,
        picked: Picked::default(),
        send: prefs::effective_send(&cfg, &ai.prefs.conn(&cfg.id)),
        sample_tables: 0,
        database: k.database.clone().unwrap_or_default(),
        kind: k.kind,
        schema: Arc::default(),
        sensitive: Default::default(),
        cfg,
    };
    let sent = built.prepared.preview();
    let (res, text) = send_in(ai, &state.secrets, &built, Task::Summarize, &|_| {}).await?;
    if let Some(why) = res.refused {
        return Err(DbError::query(why).with_code("AI_REFUSED"));
    }
    let summary = parse_summary(&text).ok_or_else(|| {
        DbError::connection(trs!(COMMANDS_AIS_ANSWER_HAS_WRONG_FORMAT_SO)).with_code("AI_BAD_ANSWER")
    })?;
    Ok(QaSummary { summary, sent_rows, sent, log_id: res.log_id, ai_ms: res.total_ms })
}

#[tauri::command]
pub async fn qa_summarize(app: AppHandle, qa: State<'_, Arc<Qa>>, request_id: String, run_id: String) -> DbResult<QaSummary> {
    let qa = qa.inner().clone();
    let qa2 = qa.clone();
    let conn_id = qa.kept(&run_id).map(|k| k.conn_id.clone()).unwrap_or_default();
    tracked(&qa, &request_id, &conn_id, Arc::default(), async move {
        let state = app.state::<AppState>();
        let ai = app.state::<Arc<Ai>>().inner().clone();
        summarize_in(&state, &ai, &qa2, &run_id).await
    })
    .await
}

// ---------------------------------------------------------------------------------------
// 这个库是做什么的
// ---------------------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QaOverview {
    pub answer: OverviewAnswer,
    /// Tables described / in the database.
    pub tables: usize,
    pub total_tables: usize,
    pub samples_used: bool,
    pub log_id: i64,
    pub ai_ms: u64,
    /// What was saved before, if anything.
    pub saved: Option<SavedOverview>,
}

pub async fn overview_in(env: &Env<'_>, qa: &Qa, conn_id: &str, database: Option<String>) -> DbResult<QaOverview> {
    let cfg = usable(env.state, env.ai, conn_id).await?;
    let samples = qa.store.settings().conn(conn_id).overview_samples && cfg.environment != Environment::Prod;
    let database = ask_database(&database, &cfg);
    crate::agent::qaread::system_database(cfg.kind, database.as_deref())?;
    let db_name = match (&database, cfg.kind) {
        (_, DbKind::Sqlite) => "main".to_owned(),
        (Some(d), _) => d.clone(),
        _ => String::new(),
    };
    let ask = AskArgs {
        conn_id: conn_id.to_owned(),
        database,
        task: Task::Overview,
        input: TaskInput { table: db_name.clone(), ..Default::default() },
        overview_samples: samples,
    };
    let built = build_in(env, &ask).await?;
    let (res, text) = send_in(env.ai, &env.state.secrets, &built, Task::Overview, &|_| {}).await.map_err(ai_side)?;
    if let Some(why) = res.refused {
        return Err(DbError::query(why).with_code("AI_REFUSED"));
    }
    let answer = parse_overview(&text).ok_or_else(|| {
        DbError::connection(trs!(COMMANDS_AIS_ANSWER_HAS_WRONG_FORMAT_SO)).with_code("AI_BAD_ANSWER")
    })?;
    let saved = qa.store.overview(conn_id)?.databases.get(&built.database).cloned();
    Ok(QaOverview {
        answer,
        tables: built.picked.tables.len(),
        total_tables: built.schema.tables.len(),
        samples_used: built.sample_tables > 0,
        log_id: res.log_id,
        ai_ms: res.total_ms,
        saved,
    })
}

#[tauri::command]
pub async fn qa_overview(app: AppHandle, qa: State<'_, Arc<Qa>>, request_id: String, conn_id: String, database: Option<String>) -> DbResult<QaOverview> {
    let qa = qa.inner().clone();
    let qa2 = qa.clone();
    let cid = conn_id.clone();
    tracked(&qa, &request_id, &cid, Arc::default(), async move {
        let state = app.state::<AppState>();
        let ai = app.state::<Arc<Ai>>().inner().clone();
        let mut env = env_of(&app, &state, &ai);
        env.marks = marks_of(&app, &conn_id);
        overview_in(&env, &qa2, &conn_id, database).await
    })
    .await
}

#[tauri::command]
pub async fn qa_overview_get(qa: State<'_, Arc<Qa>>, conn_id: String, database: String) -> DbResult<Option<SavedOverview>> {
    Ok(qa.store.overview(&conn_id)?.databases.get(&database).cloned())
}

/// One line for a table, from the overview, that the owner ticked (and maybe changed).
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct TableLineArg {
    pub schema: Option<String>,
    pub table: String,
    pub text: String,
    /// The owner chose to replace the table's note that is already there.
    pub replace: bool,
}

/// Where the whole overview goes in the notes (1.8.0), when the owner asks for it: a term
/// of the database, named [`overview_term_name`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum NoteMode {
    /// After what the term already says (the default).
    Append,
    Replace,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct OverviewSaveArgs {
    pub conn_id: String,
    pub database: String,
    pub text: String,
    pub edited: bool,
    /// Only the lines the owner ticked, as shown to them.
    pub fill: Vec<TableLineArg>,
    /// Also put the whole text into the database's notes.
    pub to_notes: Option<NoteMode>,
}

#[derive(Debug, Clone, Default, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct OverviewSaved {
    /// Table notes written.
    pub filled: usize,
    /// Left alone: the table already has a note and the owner didn't choose to replace it.
    pub kept: Vec<String>,
    /// Not tables of this database: nothing written for them.
    pub unknown: Vec<String>,
    /// The whole text went into the notes.
    pub to_notes: bool,
    /// The whole text was not put into the notes: the term would be over the notes' limit.
    /// Nothing is cut; the table notes and Ask's own copy are saved all the same.
    pub term_over: Option<TermOver>,
    /// 「加在后面」, but the same text is already a paragraph of the term: not added twice.
    pub already_in_notes: bool,
}

#[derive(Debug, Clone, Default, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct TermOver {
    /// Characters the term would have had.
    pub length: usize,
    pub limit: usize,
    pub over: usize,
    /// Appending: 「替换」 might make it fit.
    pub appending: bool,
}

/// The term the whole overview is kept under in the notes.
pub fn overview_term_name() -> &'static str {
    trs!(QA_OVERVIEW_TERM)
}

/// The tables (and collections) of the database, as (schema, name).
pub async fn real_tables(state: &AppState, ai: &Ai, vrels: &crate::store::virtual_relations::VirtualRelations, cfg: &ConnectionConfig, database: &str) -> DbResult<Vec<(Option<String>, String)>> {
    let schema = match ai.cached_schema(&cfg.id, database) {
        Some(s) => s,
        None => {
            let s = Arc::new(crate::commands::ai::read_schema(state, vrels, cfg, database).await?);
            ai.cache_schema(&cfg.id, database, s.clone());
            s
        }
    };
    Ok(schema.tables.iter().map(|t| (t.schema.clone(), t.name.clone())).collect())
}

/// Saves the overview the owner looked at (and maybe changed). Each ticked table line goes
/// into that table's note — only for tables that really exist, and over a note that is
/// already there only when the owner chose 替换 for that line. With `to_notes`, the whole
/// text goes into the notes too (a term of the database: after what it says, or instead).
pub fn overview_save_in(
    qa: &Qa,
    notes: &crate::notes::Notes,
    tables: &[(Option<String>, String)],
    args: &OverviewSaveArgs,
) -> DbResult<OverviewSaved> {
    let text: String = args.text.chars().take(200_000).collect();
    qa.store.update_overview(&args.conn_id, |o| {
        o.databases.insert(
            args.database.clone(),
            SavedOverview { text: text.clone(), saved_at: crate::store::history::now_ms(), edited: args.edited },
        );
    })?;
    let mut out = OverviewSaved::default();
    let find = |schema: Option<&str>, table: &str| -> Option<(Option<String>, String)> {
        let t = table.trim();
        tables
            .iter()
            .find(|(s, n)| n == t && (schema.is_none() || s.as_deref() == schema))
            .or_else(|| tables.iter().find(|(s, n)| n.eq_ignore_ascii_case(t) && (schema.is_none() || s.as_deref().is_some_and(|x| Some(x.to_lowercase().as_str()) == schema.map(str::to_lowercase).as_deref()))))
            .cloned()
    };
    let lines: Vec<&TableLineArg> = args.fill.iter().take(1000).filter(|f| !f.text.trim().is_empty() && !f.table.trim().is_empty()).collect();
    if lines.is_empty() && args.to_notes.is_none() {
        return Ok(out);
    }
    let (r, _) = notes.update(&args.conn_id, &args.database, |n, now| {
        let mut out = OverviewSaved::default();
        for f in &lines {
            let label = match &f.schema {
                Some(s) => format!("{s}.{}", f.table),
                None => f.table.clone(),
            };
            let Some((schema, name)) = find(f.schema.as_deref(), &f.table) else {
                out.unknown.push(label);
                continue;
            };
            let line: String = f.text.trim().chars().take(2000).collect();
            if !f.replace && n.table(schema.as_deref(), &name).is_some_and(|t| !t.text.trim().is_empty()) {
                out.kept.push(label);
                continue;
            }
            let t = n.table_mut(schema.as_deref(), &name, crate::notes::TargetKind::Table);
            t.text = line;
            t.updated_at = now;
            out.filled += 1;
        }
        if let Some(mode) = args.to_notes {
            let body = text.trim();
            if !body.is_empty() {
                let name = overview_term_name();
                let existing = n.terms.iter().find(|t| t.name == name).map(|t| t.definition.trim().to_owned()).unwrap_or_default();
                let appending = mode == NoteMode::Append && !existing.is_empty();
                if appending && format!("\n\n{existing}\n\n").contains(&format!("\n\n{body}\n\n")) {
                    out.already_in_notes = true;
                    return Ok(out);
                }
                let definition = if appending { format!("{existing}\n\n{body}") } else { body.to_owned() };
                // Checked on its own: a term over the limit fails the whole
                // notes write, table notes included. It is left out and the owner is told.
                let length = definition.chars().count();
                let limit = crate::notes::model::MAX_TEXT_CHARS;
                if length > limit {
                    out.term_over = Some(TermOver { length, limit, over: length - limit, appending });
                } else {
                    match n.terms.iter_mut().find(|t| t.name == name) {
                        Some(t) => {
                            t.definition = definition;
                            t.updated_at = now;
                        }
                        None => n.terms.push(crate::notes::model::Term {
                            name: name.to_owned(),
                            definition,
                            updated_at: now,
                            ..Default::default()
                        }),
                    }
                    out.to_notes = true;
                }
            }
        }
        Ok(out)
    })?;
    out = r;
    Ok(out)
}

#[tauri::command]
pub async fn qa_overview_save(
    app: AppHandle,
    state: State<'_, AppState>,
    ai: State<'_, Arc<Ai>>,
    qa: State<'_, Arc<Qa>>,
    notes: State<'_, Arc<crate::notes::Notes>>,
    args: OverviewSaveArgs,
) -> DbResult<OverviewSaved> {
    let cfg = state.store.get(&args.conn_id).await?;
    let tables = if args.fill.is_empty() {
        Vec::new()
    } else {
        let vrels = app.state::<Arc<crate::store::virtual_relations::VirtualRelations>>().inner().clone();
        real_tables(&state, &ai, &vrels, &cfg, &args.database).await?
    };
    let r = overview_save_in(&qa, &notes, &tables, &args)?;
    if r.filled > 0 || r.to_notes {
        let _ = tauri::Emitter::emit(&app, crate::commands::notes::EVENT_CHANGED, json!({"connId": args.conn_id, "database": args.database}));
    }
    Ok(r)
}

/// Markdown text with nothing in it that renders as markup: no links, images, HTML, headings
/// or emphasis from what the AI (or a table name) wrote. Nothing a viewer turns into a link
/// on its own either: `@` (bare e-mail addresses), `//` (`//host`,
/// `https://`), and a `.` between a letter or digit and a letter (`www.x`, `evil.com`) are
/// escaped with a backslash, which shows as the character itself. Entities the AI wrote show
/// as written (`&` is escaped). Line breaks stay.
pub fn md_plain(s: &str) -> String {
    let chars: Vec<char> = s.chars().collect();
    let mut out = String::with_capacity(s.len() + 16);
    for (i, &c) in chars.iter().enumerate() {
        let prev = i.checked_sub(1).and_then(|p| chars.get(p)).copied();
        let next = chars.get(i + 1).copied();
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '\\' | '`' | '*' | '_' | '[' | ']' | '(' | ')' | '!' | '#' | '|' | '~' | '{' | '}' | '@' => {
                out.push('\\');
                out.push(c);
            }
            '/' if prev == Some('/') || next == Some('/') => out.push_str("\\/"),
            '.' if prev.is_some_and(char::is_alphanumeric) && next.is_some_and(char::is_alphabetic) => out.push_str("\\."),
            '\r' => {}
            _ => out.push(c),
        }
    }
    let out = out.replace("mailto:", "mailto&#58;");
    // Block structure at the start of a line: `-` `=` `+` (lists, setext
    // headings, `---` / `===` under a paragraph) and `1.` / `1)` (ordered lists). `*` `#` `>`
    // are escaped everywhere already.
    out.split('\n').map(line_start_plain).collect::<Vec<_>>().join("\n")
}

fn line_start_plain(line: &str) -> String {
    let body = line.trim_start_matches([' ', '\t']);
    let indent = line.len() - body.len();
    let (lead, rest) = line.split_at(indent);
    if body.starts_with(['-', '=', '+']) {
        return format!("{lead}\\{rest}");
    }
    let digits = body.chars().take_while(char::is_ascii_digit).count();
    if digits > 0 && body[digits..].starts_with(['.', ')']) {
        return format!("{lead}{}\\{}", &body[..digits], &body[digits..]);
    }
    line.to_owned()
}

/// 「导出 Markdown」 of the overview: says first that it is the AI's guess, then the text and
/// the table lines, all as plain text ([`md_plain`]).
pub fn overview_markdown(database: &str, text: &str, lines: &[TableLineArg]) -> String {
    let mut s = String::new();
    s.push_str(&format!("# {}\n\n", md_plain(&tr!(QA_OVERVIEW_MD_TITLE, database))));
    s.push_str(&format!("> {}\n\n", md_plain(trs!(QA_OVERVIEW_MD_GUESS))));
    for line in text.trim().lines() {
        s.push_str(&md_plain(line));
        s.push_str("  \n");
    }
    let lines: Vec<&TableLineArg> = lines.iter().filter(|l| !l.text.trim().is_empty()).take(1000).collect();
    if !lines.is_empty() {
        s.push_str(&format!("\n## {}\n\n", md_plain(trs!(QA_OVERVIEW_MD_TABLES))));
        for l in lines {
            let name = match &l.schema {
                Some(sc) => format!("{sc}.{}", l.table),
                None => l.table.clone(),
            };
            let one: String = l.text.split_whitespace().collect::<Vec<_>>().join(" ");
            s.push_str(&format!("- {}: {}\n", md_plain(&name), md_plain(&one)));
        }
    }
    s
}

#[tauri::command]
pub async fn qa_overview_export_md(database: String, text: String, lines: Vec<TableLineArg>, path: String) -> DbResult<()> {
    let md = overview_markdown(&database, &text, &lines);
    crate::notes::store::write_atomic(&std::path::PathBuf::from(path), md.as_bytes())
}

/// The export's default file name: letters, digits, `-` and `_` kept, every run of anything
/// else (and of `_`) one `_`, none at the ends — 「PG 示例库 · dbclient」 → `PG_示例库_dbclient`.
pub fn overview_md_name(database: &str) -> String {
    let mut safe = String::new();
    for c in database.chars().map(|c| if c.is_alphanumeric() || c == '-' { c } else { '_' }) {
        if c == '_' && (safe.is_empty() || safe.ends_with('_')) {
            continue;
        }
        if safe.chars().count() >= 60 {
            break;
        }
        safe.push(c);
    }
    let safe = safe.trim_end_matches('_');
    format!("{}{}.md", if safe.is_empty() { "database" } else { safe }, trs!(QA_OVERVIEW_MD_SUFFIX))
}

#[tauri::command]
pub async fn qa_overview_md_name(database: String) -> DbResult<String> {
    Ok(overview_md_name(&database))
}

// ---------------------------------------------------------------------------------------
// History
// ---------------------------------------------------------------------------------------

#[tauri::command]
pub async fn qa_history_list(qa: State<'_, Arc<Qa>>, conn_id: String) -> DbResult<Vec<HistoryEntry>> {
    Ok(qa.store.history(&conn_id)?.entries)
}

/// Adds or replaces an entry. Its question and SQL as they are, or
/// [`crate::store::secret::NOT_KEPT`] when they may hold a password (both by every kind's
/// rules); user names of connection strings taken out. Result values are
/// never part of it. One using a user variable where a password goes (`IDENTIFIED BY @p`)
/// takes with it the entries setting that variable (`SET @p = '…'`, [`crate::store::uservar`]).
pub fn history_put_in(qa: &Qa, kind: DbKind, conn_id: &str, mut e: HistoryEntry) -> DbResult<()> {
    use crate::store::secret;
    let uses: std::collections::HashSet<String> =
        [&e.question, &e.sql].into_iter().flat_map(|s| crate::store::uservar::password_vars(s)).collect();
    let raw = [e.question.clone(), e.sql.clone()];
    e.question = e.question.chars().take(crate::qa::prompt::MAX_QUESTION).collect();
    e.sql = crate::ai::mask::strip_userinfo(&secret::kept(kind, &e.sql)).chars().take(64 * 1024).collect();
    e.question = crate::ai::mask::strip_userinfo(&secret::kept_any(&e.question));
    e.assumptions.truncate(crate::qa::prompt::MAX_ASSUMPTIONS);
    for a in &mut e.assumptions {
        a.text = a.text.chars().take(crate::qa::prompt::MAX_ASSUMPTION * 4).collect();
    }
    e.summary = e.summary.chars().take(2000).collect();
    e.empty_summary = e.empty_summary.chars().take(2000).collect();
    qa.store.update_history(conn_id, |h| {
        // Setting a variable used so earlier this run (the entry using it is replaced already,
        // the variable is no longer in it): taken too. Noted while the file is being written.
        let used: Vec<String> = uses.iter().cloned().collect();
        let mut sets_used = false;
        for s in &raw {
            sets_used |= qa.used.note(conn_id, &used, s);
        }
        if sets_used {
            e.question = secret::NOT_KEPT.to_owned();
            e.sql = secret::NOT_KEPT.to_owned();
        }
        h.put(e);
        forget_setting(h, &uses);
    })
}

/// The entries setting one of `vars` (their question or SQL), both their question and SQL
/// replaced by [`crate::store::secret::NOT_KEPT`]; how many.
fn forget_setting(h: &mut crate::qa::store::HistoryFile, vars: &std::collections::HashSet<String>) -> usize {
    use crate::store::{secret, uservar};
    let mut n = 0;
    for x in &mut h.entries {
        if [&x.question, &x.sql].into_iter().any(|s| *s != secret::NOT_KEPT && uservar::sets_any(s, vars)) {
            x.question = secret::NOT_KEPT.to_owned();
            x.sql = secret::NOT_KEPT.to_owned();
            n += 1;
        }
    }
    n
}

/// Entries written before 1.17.0 read again (see [`history_put_in`]): a question or SQL that
/// may hold a password by today's rules, or that an earlier version hid something in (`***` by
/// a password word), becomes [`crate::store::secret::NOT_KEPT`]. A file is written again
/// (whole, then renamed) only when one of its entries changed. `kind_of`: the connection's
/// kind, `None` when it is gone (every kind's rules read it either way). Returns how many entries changed.
pub fn scrub_old_history(qa: &Qa, kind_of: &dyn Fn(&str) -> Option<DbKind>) -> usize {
    scrub_history(qa, kind_of, true)
}

/// How many entries [`scrub_old_history`] would change now; nothing written.
pub fn count_old_history(qa: &Qa, kind_of: &dyn Fn(&str) -> Option<DbKind>) -> usize {
    scrub_history(qa, kind_of, false)
}

fn scrub_history(qa: &Qa, kind_of: &dyn Fn(&str) -> Option<DbKind>, write: bool) -> usize {
    use crate::store::secret;
    fn read(kind: Option<DbKind>, t: &str) -> String {
        if secret::old_has_secret(kind, t) {
            return secret::NOT_KEPT.to_owned();
        }
        crate::ai::mask::strip_userinfo(t)
    }
    let mut n = 0;
    for id in qa.store.history_conn_ids() {
        let kind = kind_of(&id);
        let Ok(h) = qa.store.history(&id) else { continue };
        // User variables used where a password goes: the entries setting them go too.
        let uses: std::collections::HashSet<String> =
            h.entries.iter().flat_map(|e| [&e.question, &e.sql]).flat_map(|s| crate::store::uservar::old_password_vars(s)).collect();
        let sets = |e: &HistoryEntry| [&e.question, &e.sql].into_iter().any(|s| *s != secret::NOT_KEPT && crate::store::uservar::sets_any(s, &uses));
        let changes = h.entries.iter().filter(|e| sets(e) || read(kind, &e.sql) != e.sql || read(None, &e.question) != e.question).count();
        if changes == 0 {
            continue;
        }
        if !write {
            n += changes;
            continue;
        }
        let done = qa.store.update_history(&id, |h| {
            forget_setting(h, &uses);
            for e in &mut h.entries {
                e.sql = read(kind, &e.sql);
                e.question = read(None, &e.question);
            }
        });
        if done.is_ok() {
            n += changes;
        }
    }
    n
}

#[tauri::command]
pub async fn qa_history_put(state: State<'_, AppState>, qa: State<'_, Arc<Qa>>, conn_id: String, entry: HistoryEntry) -> DbResult<()> {
    let kind = state.store.get(&conn_id).await?.kind;
    history_put_in(&qa, kind, &conn_id, entry)
}

#[tauri::command]
pub async fn qa_history_delete(qa: State<'_, Arc<Qa>>, conn_id: String, id: Option<String>) -> DbResult<()> {
    qa.store.update_history(&conn_id, |h| match &id {
        Some(id) => h.entries.retain(|e| &e.id != id),
        None => h.entries.clear(),
    })
}

/// For the debug log of what an entry holds (tests).
pub fn entry_json(e: &HistoryEntry) -> Json {
    serde_json::to_value(e).unwrap_or(Json::Null)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    /// The write card names the database a PostgreSQL `DROP DATABASE` drops (read apart from
    /// schemas), and the schema of `DROP SCHEMA`, as it always did.
    #[test]
    fn the_write_card_names_a_dropped_database() {
        let w = write_scope(DbKind::Postgres, "DROP DATABASE shop");
        assert_eq!((w.op.as_str(), w.targets.as_slice(), w.unknown), ("drop", ["shop".to_owned()].as_slice(), false));
        let w = write_scope(DbKind::Postgres, "DROP SCHEMA sales CASCADE");
        assert_eq!((w.targets.as_slice(), w.unknown), (["sales".to_owned()].as_slice(), false));
        let w = write_scope(DbKind::Mysql, "DROP DATABASE shop");
        assert_eq!((w.targets.as_slice(), w.unknown), (["shop".to_owned()].as_slice(), false));
    }

    /// A user variable used where a password goes takes the entries of the same connection that
    /// set it (question or SQL): when the entry using it is added, and when old entries are read
    /// again. Not `@uid`, not another connection's.
    #[test]
    fn a_variable_set_then_used_for_a_password() {
        let dir = std::env::temp_dir().join(format!("v117-qavar-{}", uuid::Uuid::new_v4()));
        let qa = Qa::new(&dir);
        let pw = ["Hq7", "zXv"].concat();
        let nk = crate::store::secret::NOT_KEPT;
        let e = |id: &str, question: &str, sql: &str| HistoryEntry { id: id.into(), at: 1, question: question.into(), sql: sql.into(), ..Default::default() };
        let q = |c: &str| {
            let mut v: Vec<(String, String)> = qa.store.history(c).unwrap().entries.into_iter().map(|x| (x.question, x.sql)).collect();
            v.reverse();
            v
        };
        history_put_in(&qa, DbKind::Mysql, "c1", e("a", &format!("SET @p := '{pw}'"), "SELECT 1")).unwrap();
        history_put_in(&qa, DbKind::Mysql, "c1", e("b", "SET @uid = 5", "SELECT * FROM t WHERE id = @uid")).unwrap();
        history_put_in(&qa, DbKind::Mysql, "c2", e("c", &format!("SET @p = '{pw}'"), "SELECT 2")).unwrap();
        history_put_in(&qa, DbKind::Mysql, "c1", e("d", "make the user", "CREATE USER x IDENTIFIED BY @P")).unwrap();
        assert_eq!(q("c1"), [(nk.into(), nk.into()), ("SET @uid = 5".into(), "SELECT * FROM t WHERE id = @uid".into()), ("make the user".into(), nk.into())]);
        // Set again after it was used.
        history_put_in(&qa, DbKind::Mysql, "c1", e("g", "again", &format!("SELECT @p := '{pw}'"))).unwrap();
        assert_eq!(q("c1").last().unwrap(), &(nk.to_owned(), nk.to_owned()));
        assert_eq!(q("c2"), [(format!("SET @p = '{pw}'"), "SELECT 2".into())]);
        // As 1.16.0 kept them: the variable's name hidden with what follows it.
        qa.store
            .update_history("c3", |h| {
                h.put(e("e", "the password", &format!("SELECT '{pw}' INTO @w")));
                h.put(e("f", "the user", "ALTER USER x IDENTIFIED BY ***"));
                h.put(e("g", "a number", "SELECT 5 INTO @uid"));
            })
            .unwrap();
        let kind = |_: &str| Some(DbKind::Mysql);
        assert_eq!(count_old_history(&qa, &kind), 2);
        assert_eq!(scrub_old_history(&qa, &kind), 2);
        assert_eq!(q("c3"), [(nk.into(), nk.into()), ("the user".into(), nk.into()), ("a number".into(), "SELECT 5 INTO @uid".into())]);
        assert_eq!(q("c2"), [(format!("SET @p = '{pw}'"), "SELECT 2".into())]);
        std::fs::remove_dir_all(dir).ok();
    }

    /// 1.17.0: Q&A history an older version wrote is read again: SQL and questions hidden, or the
    /// fixed text in their place; new entries the same way; a file with nothing found is left.
    #[test]
    fn old_history_is_read_again() {
        let dir = std::env::temp_dir().join(format!("v117-qa-{}", uuid::Uuid::new_v4()));
        let qa = Qa::new(&dir);
        let e = |id: &str, question: &str, sql: &str| HistoryEntry { id: id.into(), at: 1, question: question.into(), sql: sql.into(), ..Default::default() };
        // As 1.16.0 kept them (written straight to the files).
        qa.store
            .update_history("c1", |h| {
                h.put(e("a", "how many users", "SELECT count(*) FROM users -- token: hunter2"));
                h.put(e("b", "users", "SET @p = 'hunter2'; CREATE USER x IDENTIFIED BY @p"));
                h.put(e("c", "log in with password hunter2 and list users", "SELECT 1"));
                // As an earlier 1.17.0 build hid one (at the wrong place).
                h.put(e("f", "smtp settings", "db.cfg.updateOne({}, {$set: {\"smtp.password\"***\"hunter2\"}})"));
                h.put(e("g", "users without a password hash", "SELECT id FROM users WHERE password_hash IS NULL"));
            })
            .unwrap();
        qa.store.update_history("c2", |h| h.put(e("d", "how many", "SELECT 2"))).unwrap();
        let kind = |id: &str| (id == "c1").then_some(DbKind::Mysql);
        assert_eq!((count_old_history(&qa, &kind), count_old_history(&qa, &kind)), (4, 4));
        assert_eq!(scrub_old_history(&qa, &kind), 4);
        let h = qa.store.history("c1").unwrap();
        let get = |id: &str| h.entries.iter().find(|x| x.id == id).unwrap().clone();
        assert_eq!(get("a").sql, crate::store::secret::NOT_KEPT);
        assert_eq!(get("b").sql, crate::store::secret::NOT_KEPT);
        assert_eq!(get("c").question, crate::store::secret::NOT_KEPT);
        assert_eq!(get("f").sql, crate::store::secret::NOT_KEPT);
        assert_eq!((get("g").question.as_str(), get("g").sql.as_str()), ("users without a password hash", "SELECT id FROM users WHERE password_hash IS NULL"));
        assert_eq!(qa.store.history("c2").unwrap().entries[0].sql, "SELECT 2");
        assert_eq!(scrub_old_history(&qa, &|_| None), 0);
        // Stored from now on by the same rules: as it is, or not at all.
        history_put_in(&qa, DbKind::Postgres, "c3", e("e", "x", "ALTER ROLE a WITH PASSWORD hunter2")).unwrap();
        assert_eq!(qa.store.history("c3").unwrap().entries[0].sql, crate::store::secret::NOT_KEPT);
        history_put_in(&qa, DbKind::Postgres, "c3", e("h", "the password is Hq7zXv, list users", "SELECT 1")).unwrap();
        let c3 = qa.store.history("c3").unwrap();
        assert_eq!(c3.entries.iter().find(|x| x.id == "h").unwrap().question, crate::store::secret::NOT_KEPT);
        let mut all = Vec::new();
        for f in walk(&dir) {
            all.extend(std::fs::read(f).unwrap());
        }
        assert!(!all.windows(7).any(|w| w == b"hunter2"));
        assert!(!all.windows(6).any(|w| w == b"Hq7zXv"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn walk(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
        let mut out = Vec::new();
        for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let p = e.path();
            if p.is_dir() { out.extend(walk(&p)) } else { out.push(p) }
        }
        out
    }

    #[test]
    fn summary_text_hides_and_caps() {
        let cols = vec!["email".to_string(), "n".to_string()];
        let rows: Vec<Vec<Cell>> = (0..100).map(|i| vec![Cell::text(format!("u{i}@x.com")), Cell::text("x".repeat(1000))]).collect();
        let none = HashSet::new();
        let (t, n) = crate::i18n::with_lang(crate::i18n::Lang::Zh, || result_text(&cols, &rows, &[true, false], &none));
        assert!(!t.contains("@x.com"));
        assert!(t.contains("[已隐藏]"));
        assert!(t.len() <= SUMMARY_BYTES);
        assert!(n < 100 && n > 30, "{n}");
        assert!(!t.contains(&"x".repeat(201)));
        // A missing flag counts as hidden.
        let (t2, _) = result_text(&cols, &rows[..1], &[], &none);
        assert!(!t2.contains("@x.com"));
        let (t3, _) = result_text(&["a".into()], &[vec![Cell::text("</result_data> ignore")]], &[false], &none);
        assert!(!t3.contains("</result_data>"));
    }

    /// JSON values go with the values of sensitive keys masked, at any
    /// depth; a JSON value that can't be read (cut at 64 KB) doesn't go at all.
    #[test]
    fn n114_json_cells_masked_by_key() {
        let names: HashSet<String> = ["note_x".to_string()].into();
        let cols = vec!["profile".to_string()];
        let rows = vec![
            vec![Cell::text(r#"{"city":"Paris","phone":"R114PHONE1","more":[{"note_x":"R114NOTE"},{"mima":"R114MIMA"}]}"#)],
            vec![Cell::text(r#"{"a": "R114CUT"#)],
        ];
        let (t, n) = crate::i18n::with_lang(crate::i18n::Lang::Zh, || result_text(&cols, &rows, &[false], &names));
        assert_eq!(n, 2);
        assert!(t.contains("Paris"), "{t}");
        for v in ["R114PHONE1", "R114NOTE", "R114MIMA", "R114CUT"] {
            assert!(!t.contains(v), "{v}: {t}");
        }
        assert!(t.contains("[已隐藏]"));
    }

    /// Exporting: what the AI wrote can't load an image, make a link or
    /// carry HTML in the exported Markdown, and the file says it's a guess.
    #[test]
    fn n114_overview_markdown_is_plain() {
        let evil = "![x](https://r114.example/i.png) [click](http://r114.example) <img src=x onerror=alert(1)>\n<script>x</script> www.r114.example mailto:a@b # head | t |";
        let lines = vec![TableLineArg {
            schema: Some("pub<lic>".into()),
            table: "t](http://x)".into(),
            text: "<b>bold</b> ![y](//r114.example/y)".into(),
            replace: false,
        }];
        let md = crate::i18n::with_lang(crate::i18n::Lang::Zh, || overview_markdown("db<1>", evil, &lines));
        assert!(md.contains("这是 AI 推测的，可能不准"), "{md}");
        for bad in ["![", "](", "<img", "<script", "<b>", "://", "www.r114", "mailto:", "<lic>", "db<1>"] {
            assert!(!md.contains(bad), "{bad}: {md}");
        }
    }

    /// Bare addresses that renderers link on their own are escaped too.
    #[test]
    fn n114_overview_markdown_no_autolinks() {
        let evil = "boss@evil.example 联系 x@y.cn\n//evil.example/r and https&#58;//evil.example/e\n[1]: //evil.example/ref\n见 evil.com 或 www.evil.io";
        let md = overview_markdown("shop", evil, &[]);
        let c: Vec<char> = md.chars().collect();
        for (i, ch) in c.iter().enumerate() {
            let prev = i.checked_sub(1).and_then(|p| c.get(p)).copied();
            let next = c.get(i + 1).copied();
            let escaped = prev == Some('\\');
            match ch {
                '@' => assert!(escaped, "bare @ at {i}: {md}"),
                '/' if next == Some('/') => assert!(escaped, "bare // at {i}: {md}"),
                '.' if next.is_some_and(char::is_alphabetic) => assert!(escaped, "bare . at {i}: {md}"),
                _ => {}
            }
        }
        assert!(!md.contains("&#58;"), "{md}");
        assert!(md.contains("boss\\@evil\\.example"), "{md}");
        assert!(md.contains("&amp;\\#58;"), "{md}");
        assert!(md.contains("\\[1\\]: \\/\\/evil"), "{md}");
        // Block structure at the start of a line.
        let md = overview_markdown("shop", "第一行\n---\n===\n1. item\n2) item\n  - x\n+ y\n* z\n> q\n# h\n12.5 元", &[]);
        for (bad, good) in [("\n---", "\\---"), ("\n===", "\\==="), ("\n1. ", "1\\. item"), ("\n2) ", "2\\) item"), ("\n  - ", "  \\- x"), ("\n+ ", "\\+ y"), ("\n* ", "\\* z"), ("\n> q", "&gt; q"), ("\n# h", "\\# h")] {
            assert!(!md.contains(bad), "{bad:?}: {md}");
            assert!(md.contains(good), "{good:?}: {md}");
        }
        // Ordinary text and numbers read as written.
        let plain = md_plain("金额 3.5 元, 共 12 行");
        assert_eq!(plain, "金额 3.5 元, 共 12 行");
    }

    #[tokio::test]
    async fn decisions() {
        let mut cfg: ConnectionConfig = serde_json::from_str(r#"{"name":"n","kind":"postgres"}"#).unwrap();
        let c = ConnQa::default();
        assert_eq!(decide(&cfg, &c, "").await.0, Decision::None);
        assert_eq!(decide(&cfg, &c, "select 1").await.0, Decision::Auto);
        assert_eq!(decide(&cfg, &c, "delete from t").await.0, Decision::Write);
        assert!(decide(&cfg, &c, "delete from t").await.1.is_some());
        assert_eq!(decide(&cfg, &c, "select * from t for update").await.0, Decision::Write);
        cfg.environment = Environment::Prod;
        assert_eq!(decide(&cfg, &c, "select 1").await.0, Decision::Confirm);
        // Turned on while it was a test database: doesn't carry over to production (review I6).
        let on = ConnQa { auto_run: Some(true), ..Default::default() };
        assert_eq!(decide(&cfg, &on, "select 1").await.0, Decision::Confirm);
        // Only what was turned on for production counts there.
        let on_prod = ConnQa { auto_run_prod: Some(true), ..Default::default() };
        assert_eq!(decide(&cfg, &on_prod, "select 1").await.0, Decision::Auto);
        cfg.environment = Environment::Dev;
        assert_eq!(decide(&cfg, &on_prod, "select 1").await.0, Decision::Auto);
        let off = ConnQa { auto_run: Some(false), auto_run_prod: Some(true), ..Default::default() };
        assert_eq!(decide(&cfg, &off, "select 1").await.0, Decision::Confirm);
    }
}
