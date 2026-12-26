//! Tauri commands of the AI agent service (1.7.0): master switch, per-connection access, the
//! approval window, the activity log, the agent account and client setup.

use std::sync::Arc;
use std::time::Duration;

use serde::Serialize;
use serde_json::Value as Json;
use tauri::{AppHandle, Emitter, Manager, State};

use crate::agent::access::{effective, suggests_sensitive, validate, ConnAccess, Level, Sensitive};
use crate::agent::account::{self, AccountPlan, Drafts};
use crate::agent::approval::{Answer, ApprovalView, Estimate};
use crate::agent::log::{Activity, ActivityQuery};
use crate::agent::output::Limits;
use crate::agent::sensitive::SensitiveSet;
use crate::agent::{clients, server, Agent, AgentStatus, Ctx, Host};
use crate::commands::users::UserPages;
use crate::drivers::DbKind;
use crate::error::{DbError, DbResult};
use crate::state::AppState;
use crate::store::config::Environment;
use crate::store::virtual_relations::VirtualRelations;

/// The app as the agent service sees it.
pub struct TauriHost(pub AppHandle);

impl Host for TauriHost {
    fn state(&self) -> &AppState {
        self.0.state::<AppState>().inner()
    }

    fn relations(&self) -> Option<Arc<VirtualRelations>> {
        self.0
            .try_state::<Arc<VirtualRelations>>()
            .map(|s| s.inner().clone())
    }

    fn notes(&self) -> Option<Arc<crate::notes::Notes>> {
        self.0
            .try_state::<Arc<crate::notes::Notes>>()
            .map(|s| s.inner().clone())
    }

    fn emit(&self, event: &str, payload: Json) {
        let _ = self.0.emit(event, payload);
    }

    fn present_approval(&self, title: &str, body: &str) {
        if let Some(w) = self.0.get_webview_window("main") {
            let _ = w.show();
            let _ = w.unminimize();
            let _ = w.set_focus();
        }
        crate::platform::notify(title, body);
    }
}

pub fn host(app: &AppHandle) -> Arc<dyn Host> {
    Arc::new(TauriHost(app.clone()))
}

/// Starts or stops listening to match the master switch.
pub fn sync_server(app: &AppHandle) {
    let agent = app.state::<Arc<Agent>>().inner().clone();
    let enabled = app.state::<AppState>().settings.get().agent.enabled;
    if enabled {
        match server::start(agent.clone(), host(app)) {
            Ok(()) => agent.set_listening(true, None),
            Err(e) => {
                eprintln!("db-client: agent service: {}", e.message);
                agent.set_listening(false, Some(e.message));
            }
        }
    } else {
        agent.server.stop();
        agent.set_listening(false, None);
    }
}

#[tauri::command]
pub async fn agent_status(
    state: State<'_, AppState>,
    agent: State<'_, Arc<Agent>>,
) -> DbResult<AgentStatus> {
    Ok(agent.status(&state).await)
}

/// The master switch. Turning it off also closes every agent connection and cancels waiting
/// approvals.
#[tauri::command]
pub async fn agent_set_enabled(app: AppHandle, enabled: bool) -> DbResult<AgentStatus> {
    let state = app.state::<AppState>();
    let agent = app.state::<Arc<Agent>>().inner().clone();
    let mut s = state.settings.get();
    s.agent.enabled = enabled;
    if enabled {
        s.agent.intro_seen = true;
    }
    state.settings.set(s)?;
    if !enabled {
        agent.approvals.cancel_all();
        agent.conns.forget(None).await;
    }
    sync_server(&app);
    let h = host(&app);
    agent.status_changed(h.as_ref()).await;
    Ok(agent.status(&state).await)
}

#[tauri::command]
pub async fn agent_pause(app: AppHandle, paused: bool) -> DbResult<AgentStatus> {
    let agent = app.state::<Arc<Agent>>().inner().clone();
    let h = host(&app);
    if paused {
        agent.pause(h.as_ref()).await;
    } else {
        agent.resume(h.as_ref()).await;
    }
    agent.tools_changed();
    Ok(agent.status(h.state()).await)
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ConnAgentInfo {
    pub conn_id: String,
    pub name: String,
    pub kind: DbKind,
    pub environment: Environment,
    pub color: Option<String>,
    pub access: ConnAccess,
    /// What the agent really gets (production caps at read).
    pub effective: Level,
    pub has_account_password: bool,
}

async fn info_of(state: &AppState, agent: &Agent, conn_id: &str) -> DbResult<ConnAgentInfo> {
    let cfg = state.store.get(conn_id).await?;
    let access = agent.access.get(conn_id);
    let has_pw = if access.account.is_some() {
        let secrets = state.secrets.clone();
        let slot = crate::agent::access::account_slot(conn_id);
        crate::i18n::spawn_blocking(move || secrets.get_password(&slot))
            .await??
            .is_some()
    } else {
        false
    };
    Ok(ConnAgentInfo {
        conn_id: cfg.id.clone(),
        name: cfg.name.clone(),
        kind: cfg.kind,
        environment: cfg.environment,
        color: cfg.color.clone(),
        effective: effective(&cfg, &access),
        access,
        has_account_password: has_pw,
    })
}

#[tauri::command]
pub async fn agent_access_get(
    state: State<'_, AppState>,
    agent: State<'_, Arc<Agent>>,
    conn_id: String,
) -> DbResult<ConnAgentInfo> {
    info_of(&state, &agent, &conn_id).await
}

#[tauri::command]
pub async fn agent_access_list(
    state: State<'_, AppState>,
    agent: State<'_, Arc<Agent>>,
) -> DbResult<Vec<ConnAgentInfo>> {
    let all = agent.access.all();
    Ok(state
        .store
        .list()
        .await
        .into_iter()
        .map(|cfg| {
            let access = all.get(&cfg.id).cloned().unwrap_or_default();
            ConnAgentInfo {
                conn_id: cfg.id.clone(),
                name: cfg.name.clone(),
                kind: cfg.kind,
                environment: cfg.environment,
                color: cfg.color.clone(),
                effective: effective(&cfg, &access),
                has_account_password: access.account.is_some(),
                access,
            }
        })
        .collect())
}

/// Changes a connection's level / sensitive items. The account is changed by its own commands.
#[tauri::command]
pub async fn agent_access_set(
    app: AppHandle,
    conn_id: String,
    level: Level,
    sensitive: Vec<Sensitive>,
    dismissed: Option<Vec<String>>,
) -> DbResult<ConnAgentInfo> {
    let state = app.state::<AppState>();
    let agent = app.state::<Arc<Agent>>().inner().clone();
    let cfg = state.store.get(&conn_id).await?;
    // Production: never above read-only, whatever the window sent.
    validate(&cfg, level)?;
    let mut a = agent.access.get(&conn_id);
    let lowered = level < a.level;
    a.level = level;
    a.sensitive = sensitive;
    if let Some(d) = dismissed {
        a.dismissed = d;
    }
    let marks = a.sensitive.clone();
    agent.access.set(&conn_id, a)?;
    // Values collected before a column was marked are dropped from the facts on disk.
    if let Some(notes) = app.try_state::<Arc<crate::notes::Notes>>() {
        let notes = notes.inner().clone();
        let id = conn_id.clone();
        let _ = crate::i18n::spawn_blocking(move || {
            crate::commands::notes::scrub_marked(&notes, &id, &marks)
        })
        .await;
    }
    if lowered || level == Level::None {
        agent.conns.forget(Some(&conn_id)).await;
    }
    agent.tools_changed();
    agent.status_changed(host(&app).as_ref()).await;
    info_of(&state, &agent, &conn_id).await
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SensitiveSuggestion {
    pub item: Sensitive,
}

/// Columns / fields whose names suggest personal or secret data (password, token, phone,
/// email, 身份证…), not marked yet and not dismissed before. Nothing is applied until the
/// owner confirms in the window.
#[tauri::command]
pub async fn agent_sensitive_suggest(
    state: State<'_, AppState>,
    agent: State<'_, Arc<Agent>>,
    conn_id: String,
) -> DbResult<Vec<Sensitive>> {
    let cfg = state.store.get(&conn_id).await?;
    let access = agent.access.get(&conn_id);
    let set = SensitiveSet::new(&access.sensitive);
    let database = cfg
        .database
        .clone()
        .filter(|d| !d.trim().is_empty())
        .or_else(|| match cfg.kind {
            DbKind::Postgres => Some("postgres".into()),
            DbKind::Sqlite => Some("main".into()),
            _ => None,
        });
    let mut out = Vec::new();
    match cfg.kind {
        DbKind::Postgres | DbKind::Mysql | DbKind::Sqlite => {
            let Some(db) = database.clone() else {
                return Ok(out);
            };
            let conn = state.open_dedicated(&conn_id, Some(&db)).await?;
            let r = conn.relational()?.completion_schema(&db).await;
            let _ = conn.base().close().await;
            for t in r? {
                for c in &t.columns {
                    if !suggests_sensitive(c) {
                        continue;
                    }
                    let item = Sensitive {
                        database: (cfg.kind != DbKind::Sqlite).then(|| db.clone()),
                        schema: t.schema.clone(),
                        table: t.name.clone(),
                        name: c.clone(),
                    };
                    let key = format!("{}.{}", t.name, c);
                    if !set.column(item.database.as_deref(), item.schema.as_deref(), &t.name, c)
                        && !access.dismissed.contains(&key)
                    {
                        out.push(item);
                    }
                }
            }
        }
        DbKind::Mongodb => {
            let Some(db) = database.clone() else {
                return Ok(out);
            };
            let conn = state.open_dedicated(&conn_id, None).await?;
            let doc = conn.document()?;
            let colls = doc.list_collections(&db, false).await;
            if let (Ok(colls), Some(client)) = (colls, doc.mongo_client()) {
                for c in colls.iter().take(200) {
                    let docs: Vec<mongodb::bson::Document> = match client
                        .database(&db)
                        .collection::<mongodb::bson::Document>(&c.name)
                        .find(mongodb::bson::doc! {})
                        .limit(20)
                        .max_time(Duration::from_secs(5))
                        .await
                    {
                        Ok(cur) => {
                            use futures_util::TryStreamExt;
                            cur.try_collect().await.unwrap_or_default()
                        }
                        Err(_) => continue,
                    };
                    let mut seen = std::collections::BTreeSet::new();
                    for d in &docs {
                        collect_paths("", d, &mut seen, 0);
                    }
                    for p in seen {
                        let last = p.rsplit('.').next().unwrap_or(&p).to_owned();
                        let key = format!("{}.{}", c.name, p);
                        if suggests_sensitive(&last)
                            && set.fields(Some(&db), &c.name).iter().all(|f| f != &p)
                            && !access.dismissed.contains(&key)
                        {
                            out.push(Sensitive {
                                database: Some(db.clone()),
                                schema: None,
                                table: c.name.clone(),
                                name: p,
                            });
                        }
                    }
                }
            }
            let _ = conn.base().close().await;
        }
        DbKind::Redis => {}
    }
    out.truncate(500);
    Ok(out)
}

fn collect_paths(
    prefix: &str,
    d: &mongodb::bson::Document,
    out: &mut std::collections::BTreeSet<String>,
    depth: usize,
) {
    for (k, v) in d {
        let p = if prefix.is_empty() {
            k.clone()
        } else {
            format!("{prefix}.{k}")
        };
        out.insert(p.clone());
        if depth < 4 {
            if let mongodb::bson::Bson::Document(sub) = v {
                collect_paths(&p, sub, out, depth + 1);
            }
        }
    }
}

#[tauri::command]
pub async fn agent_activity_list(
    agent: State<'_, Arc<Agent>>,
    query: ActivityQuery,
) -> DbResult<Vec<Activity>> {
    let log = agent.log.clone();
    crate::i18n::spawn_blocking(move || log.list(&query)).await?
}

#[tauri::command]
pub async fn agent_activity_clients(agent: State<'_, Arc<Agent>>) -> DbResult<Vec<String>> {
    let log = agent.log.clone();
    crate::i18n::spawn_blocking(move || log.clients()).await?
}

#[tauri::command]
pub async fn agent_activity_clear(agent: State<'_, Arc<Agent>>) -> DbResult<()> {
    let log = agent.log.clone();
    crate::i18n::spawn_blocking(move || log.clear()).await?
}

#[tauri::command]
pub async fn agent_approvals(agent: State<'_, Arc<Agent>>) -> DbResult<Vec<ApprovalView>> {
    Ok(agent.approvals.list())
}

#[tauri::command]
pub async fn agent_approval_answer(
    agent: State<'_, Arc<Agent>>,
    id: u64,
    answer: Answer,
    backup: Option<crate::backup::before::Choice>,
) -> DbResult<()> {
    if let Some(c) = backup {
        agent.approvals.backup_choices.lock().unwrap_or_else(|e| e.into_inner()).insert(id, c);
    }
    agent.approvals.answer(id, answer)
}

/// The backup that runs after the owner approves this request (1.12.0).
#[tauri::command]
pub fn agent_approval_backup(agent: State<'_, Arc<Agent>>, id: u64) -> Option<crate::backup::before::Plan> {
    agent.approvals.backup_plans.lock().unwrap_or_else(|e| e.into_inner()).get(&id).cloned()
}

/// The estimate of an edited statement (the window shows it before the owner approves).
#[tauri::command]
pub async fn agent_approval_estimate(
    app: AppHandle,
    id: u64,
    statement: String,
) -> DbResult<Estimate> {
    let agent = app.state::<Arc<Agent>>().inner().clone();
    let view = agent
        .approvals
        .get(id)
        .ok_or_else(|| DbError::config(trs!(COMMANDS_REQUEST_HAS_ALREADY_ENDED)))?;
    let h = host(&app);
    let state = h.state();
    let cfg = state.store.get(&view.conn_id).await?;
    let access = agent.access.get(&view.conn_id);
    let settings = state.settings.get().agent.clamped();
    let level = effective(&cfg, &access);
    let ctx = Ctx {
        state,
        agent: &agent,
        host: h.as_ref(),
        sens: SensitiveSet::new(&access.sensitive),
        cfg,
        access,
        level,
        limits: Limits::from(settings),
        timeout: Duration::from_secs(settings.timeout_secs as u64),
        relations: h.relations(),
        conns: &agent.conns,
        client: view.client.clone(),
    };
    crate::agent::approval::estimate_for(&ctx, view.database.as_deref(), &statement).await
}

#[tauri::command]
pub async fn agent_account_plan(
    state: State<'_, AppState>,
    pages: State<'_, UserPages>,
    drafts: State<'_, Drafts>,
    agent: State<'_, Arc<Agent>>,
    conn_id: String,
    user: String,
) -> DbResult<AccountPlan> {
    let sensitive = agent.access.get(&conn_id).sensitive;
    account::plan(&state, &pages, &drafts, &conn_id, user.trim(), &sensitive).await
}

/// Whether the agent account's grants match the sensitive columns now (`None`: no account,
/// or a kind without column grants).
#[tauri::command]
pub async fn agent_account_sync_check(
    app: AppHandle,
    state: State<'_, AppState>,
    agent: State<'_, Arc<Agent>>,
    conn_id: String,
) -> DbResult<Option<account::SyncInfo>> {
    let r = account::sync_check(&state, &agent, &conn_id).await;
    agent.status_changed(host(&app).as_ref()).await;
    r
}

/// Checks every dedicated account's grants (the status bar shows the ones needing a sync).
#[tauri::command]
pub async fn agent_account_sync_scan(
    app: AppHandle,
    state: State<'_, AppState>,
    agent: State<'_, Arc<Agent>>,
) -> DbResult<()> {
    account::sync_scan(&state, &agent).await;
    agent.status_changed(host(&app).as_ref()).await;
    Ok(())
}

/// What the connection's sensitive marks imply in the database: partitions and children,
/// generated columns computed from them, SQLite FTS indexes over them (hidden automatically,
/// listed in the connection's agent tab).
#[tauri::command]
pub async fn agent_sensitive_derived(
    state: State<'_, AppState>,
    agent: State<'_, Arc<Agent>>,
    conn_id: String,
) -> DbResult<crate::agent::derive::Derived> {
    account::derived_for(&state, &agent, &conn_id).await
}

/// The statements that bring the agent account's grants up to date (applied with
/// `agent_account_apply` once the owner confirms).
#[tauri::command]
pub async fn agent_account_sync_plan(
    state: State<'_, AppState>,
    pages: State<'_, UserPages>,
    drafts: State<'_, Drafts>,
    agent: State<'_, Arc<Agent>>,
    conn_id: String,
) -> DbResult<AccountPlan> {
    account::sync_plan(&state, &pages, &drafts, &agent, &conn_id).await
}

#[tauri::command]
pub async fn agent_account_apply(
    state: State<'_, AppState>,
    pages: State<'_, UserPages>,
    drafts: State<'_, Drafts>,
    agent: State<'_, Arc<Agent>>,
    token: String,
    optional: Option<Vec<usize>>,
) -> DbResult<account::AccountApplied> {
    account::apply(
        &state,
        &pages,
        &drafts,
        &agent,
        &token,
        &optional.unwrap_or_default(),
    )
    .await
}

#[tauri::command]
pub async fn agent_account_cancel(
    pages: State<'_, UserPages>,
    drafts: State<'_, Drafts>,
    token: String,
) -> DbResult<()> {
    account::cancel(&pages, &drafts, &token).await;
    Ok(())
}

/// Uses an existing account (typed by the owner) for agents.
#[tauri::command]
pub async fn agent_account_set(
    state: State<'_, AppState>,
    agent: State<'_, Arc<Agent>>,
    conn_id: String,
    user: String,
    password: String,
) -> DbResult<()> {
    if user.trim().is_empty() || password.is_empty() {
        return Err(DbError::config(trs!(COMMANDS_FILL_ACCOUNT_PASSWORD)));
    }
    account::use_account(&state, &agent, &conn_id, user.trim(), &password).await
}

#[tauri::command]
pub async fn agent_account_clear(
    state: State<'_, AppState>,
    agent: State<'_, Arc<Agent>>,
    conn_id: String,
) -> DbResult<()> {
    account::clear_account(&state, &agent, &conn_id).await
}

/// Whether the connection's own account — what agents use without a dedicated one — is
/// more powerful than reading needs (superuser, the database's owner, can write): then the
/// connection tab recommends a dedicated read-only account. `None`: nothing to say (or the
/// check could not tell).
#[tauri::command]
pub async fn agent_account_power(
    state: State<'_, AppState>,
    conn_id: String,
) -> DbResult<Option<String>> {
    let cfg = state.store.get(&conn_id).await?;
    let why = |s: &str| Ok(Some(tr!(COMMANDS_AGENT_NOW_USES_CONNECTIONS_OWN, s)));
    match cfg.kind {
        DbKind::Postgres | DbKind::Mysql => {
            let Ok(conn) = state.open_dedicated(&conn_id, None).await else {
                return Ok(None);
            };
            let rel = conn.relational()?;
            let me = "CONCAT(CHAR(39), SUBSTRING_INDEX(CURRENT_USER(), '@', 1), CHAR(39), '@', CHAR(39), \
                      SUBSTRING_INDEX(CURRENT_USER(), '@', -1), CHAR(39))";
            let sql = if cfg.kind == DbKind::Postgres {
                "SELECT CASE WHEN r.rolsuper THEN 'super' WHEN d.datdba = r.oid THEN 'owner' \
                 WHEN r.rolcreaterole OR r.rolcreatedb OR r.rolbypassrls THEN 'admin' ELSE '' END \
                 FROM pg_roles r, pg_database d WHERE r.rolname = current_user AND d.datname = current_database()"
                    .to_owned()
            } else {
                format!(
                    "SELECT CASE WHEN EXISTS (SELECT 1 FROM information_schema.USER_PRIVILEGES WHERE GRANTEE = {me} \
                     AND PRIVILEGE_TYPE IN ('SUPER', 'CREATE USER', 'INSERT', 'UPDATE', 'DELETE', 'DROP')) THEN 'super' \
                     WHEN EXISTS (SELECT 1 FROM information_schema.SCHEMA_PRIVILEGES WHERE GRANTEE = {me} \
                     AND PRIVILEGE_TYPE IN ('INSERT', 'UPDATE', 'DELETE', 'DROP')) THEN 'write' ELSE '' END"
                )
            };
            let r = rel.execute(&sql, 1).await;
            let _ = conn.base().close().await;
            let v = r
                .ok()
                .and_then(|v| v.into_iter().next())
                .and_then(|q| q.rows.into_iter().next())
                .and_then(|row| row.into_iter().next())
                .and_then(|c| match c {
                    crate::value::Cell::Text(s) => Some(s),
                    _ => None,
                })
                .unwrap_or_default();
            match v.as_str() {
                "super" if cfg.kind == DbKind::Postgres => why(trs!(COMMANDS_SUPERUSER)),
                "super" => why(trs!(COMMANDS_HAS_GLOBAL_WRITE_ADMIN_PRIVILEGES)),
                "owner" => why(trs!(COMMANDS_OWNER_DATABASE)),
                "admin" => why(trs!(COMMANDS_CAN_CREATE_ACCOUNTS_DATABASES)),
                "write" => why(trs!(COMMANDS_CAN_CHANGE_DATABASES_DATA)),
                _ => Ok(None),
            }
        }
        DbKind::Mongodb | DbKind::Redis => why(trs!(COMMANDS_CAN_USUALLY_READ_WRITE_ALL)),
        DbKind::Sqlite => Ok(None),
    }
}

#[tauri::command]
pub async fn agent_clients_info() -> DbResult<clients::ClientsInfo> {
    crate::i18n::spawn_blocking(|| clients::info(&clients::Env::current()))
        .await
        .map_err(|e| DbError::internal(e.to_string()))
}

/// Runs `claude mcp add` (the window showed the command and the owner confirmed).
#[tauri::command]
pub async fn agent_claude_add() -> DbResult<String> {
    crate::i18n::spawn_blocking(|| clients::add_to_claude(&clients::Env::current())).await?
}

#[tauri::command]
pub async fn agent_claude_remove() -> DbResult<String> {
    crate::i18n::spawn_blocking(|| clients::remove_from_claude(&clients::Env::current())).await?
}

/// Points one tool's registration at this program (1.15.1); the owner confirmed the old and the
/// new path.
#[tauri::command]
pub async fn agent_registration_update(
    tool: crate::agent::registered::Tool,
    server: String,
    program: String,
) -> DbResult<()> {
    crate::i18n::spawn_blocking(move || {
        crate::agent::registered::update(&clients::Env::current(), tool, &server, &program)
    })
    .await?
}
