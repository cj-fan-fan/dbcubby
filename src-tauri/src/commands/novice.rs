//! 新手界面 (1.15.0): the interface mode, 「用示例库试一试」, display rules and the names
//! foreign keys point at. See `crate::novice` and docs/novice.md.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tauri::{Manager, State};

use crate::agent::access::{ConnAccess, Sensitive};
use crate::agent::conns::Conns;
use crate::agent::sensitive::SensitiveSet;
use crate::ai::context::SchemaTable;
use crate::drivers::{AnyConnection, DbKind};
use crate::error::{DbError, DbResult};
use crate::novice::display::{Displays, TableDisplay};
use crate::novice::fklabels::{self, Refused};
use crate::novice::{DecidedBy, Novice, NoviceView, UiMode};
use crate::state::AppState;
use crate::store::config::{ConnectionConfig, Environment};
use crate::value::Cell;

/// The read-only connections behind 外键显示关联的是什么: one per connection and database
/// (opened on first use, gate-locked so requests never interleave), dropped when the
/// connection changes or is deleted, after a connection error or a timeout. Never a tab's
/// session, never the sidebar's metadata connection.
#[derive(Default)]
pub struct FkPool {
    pub conns: Conns,
    /// What may not name rows, per connection and database, for a minute.
    sens: Mutex<HashMap<(String, String), SensEntry>>,
}

/// When it was read, and what.
type SensEntry = (Instant, Arc<SensitiveSet>);

const SENS_TTL: Duration = Duration::from_secs(60);

impl FkPool {
    pub fn watch_store(self: &Arc<Self>, store: &crate::store::config::ConfigStore) {
        let me = Arc::downgrade(self);
        store.on_change(Arc::new(move |c: crate::store::config::StoreChange| {
            let me = me.clone();
            Box::pin(async move {
                if let Some(me) = me.upgrade() {
                    me.forget(&c.id).await;
                }
            })
        }));
    }

    pub async fn forget(&self, conn_id: &str) {
        self.conns.forget(Some(conn_id)).await;
        self.sens.lock().unwrap_or_else(|e| e.into_inner()).retain(|(c, _), _| c != conn_id);
    }
}

// ---- Mode ------------------------------------------------------------------------------

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct NoviceSetArgs {
    pub mode: Option<UiMode>,
    /// The answer to 「你熟悉数据库吗？」 (else a change from Settings, the menu or ⌘K).
    pub answered: bool,
    pub glossary: Option<bool>,
    pub plain_in_full: Option<bool>,
    pub confirm_summary_in_full: Option<bool>,
}

#[tauri::command]
pub fn novice_get(novice: State<'_, Novice>) -> NoviceView {
    novice.view()
}

/// Changes the mode or a switch. The native menu is rebuilt when the mode changes. Nothing
/// else in the backend looks at the mode.
#[tauri::command]
pub fn novice_set(app: tauri::AppHandle, novice: State<'_, Novice>, args: NoviceSetArgs) -> DbResult<NoviceView> {
    let before = novice.get().mode;
    let view = novice.update(|f| {
        if let Some(m) = args.mode.filter(|m| *m != UiMode::Unknown) {
            f.mode = m;
            f.decided_by = if args.answered { DecidedBy::Asked } else { DecidedBy::Settings };
        }
        if let Some(v) = args.glossary {
            f.glossary = v;
        }
        if let Some(v) = args.plain_in_full {
            f.plain_in_full = v;
        }
        if let Some(v) = args.confirm_summary_in_full {
            f.confirm_summary_in_full = v;
        }
    })?;
    if view.mode != before {
        crate::menu::refresh(&app);
    }
    Ok(view)
}

/// The names switch for one connection (`None`: back to the default — on in simple mode except
/// on production, off in full mode).
#[tauri::command]
pub fn novice_set_fk_labels(novice: State<'_, Novice>, conn_id: String, on: Option<bool>) -> DbResult<NoviceView> {
    novice.update(|f| match on {
        Some(v) => {
            f.fk_labels.insert(conn_id, v);
        }
        None => {
            f.fk_labels.remove(&conn_id);
        }
    })
}

/// The 「值的含义」 switch for one connection (`None`: back to the default — on in simple mode,
/// off in full mode).
#[tauri::command]
pub fn novice_set_plain_values(novice: State<'_, Novice>, conn_id: String, on: Option<bool>) -> DbResult<NoviceView> {
    novice.update(|f| match on {
        Some(v) => {
            f.plain_values.insert(conn_id, v);
        }
        None => {
            f.plain_values.remove(&conn_id);
        }
    })
}

// ---- Sample database -------------------------------------------------------------------

/// 「用示例库试一试」: the sample connection made before when it still exists, else a new copy
/// built in the app's own folder, a development SQLite connection to it, and its notes and
/// display rules.
#[tauri::command]
pub async fn novice_sample(
    state: State<'_, AppState>,
    novice: State<'_, Novice>,
    notes: State<'_, Arc<crate::notes::Notes>>,
    displays: State<'_, Arc<Displays>>,
) -> DbResult<ConnectionConfig> {
    sample_in(&state.store, &state.settings.dir(), novice.inner(), notes.inner(), displays.inner()).await
}

/// [`novice_sample`] with its dependencies (the tests pass their own).
pub async fn sample_in(
    store: &crate::store::config::ConfigStore,
    data_dir: &std::path::Path,
    novice: &Novice,
    notes: &crate::notes::Notes,
    displays: &Displays,
) -> DbResult<ConnectionConfig> {
    // The connection made before: used as it is while its file is there; when the file was
    // deleted, a new copy is built for that same connection (no second, broken entry).
    let earlier = match novice.get().sample_conn {
        Some(id) => store.get(&id).await.ok().filter(|c| c.kind == DbKind::Sqlite),
        None => None,
    };
    if let Some(c) = &earlier {
        if c.file_path.as_deref().is_some_and(|p| std::path::Path::new(p).is_file()) {
            return Ok(c.clone());
        }
    }
    let dir = data_dir.join("samples");
    // Never the deleted file's name: the connection's open sessions may still be reading the
    // deleted file, so the new copy is a different file (the app then reconnects).
    let avoid = earlier.as_ref().and_then(|c| c.file_path.clone()).map(std::path::PathBuf::from);
    let path = crate::i18n::spawn_blocking(move || crate::novice::sample::build_avoiding(&dir, avoid.as_deref())).await??;
    if let Some(mut c) = earlier {
        c.file_path = Some(path.to_string_lossy().into_owned());
        let saved = store.upsert(c).await?;
        fill_sample(&saved.id, notes, displays);
        return Ok(saved);
    }
    let cfg = ConnectionConfig {
        id: String::new(),
        name: trs!(NOVICE_SAMPLE_CONNECTION_NAME).to_owned(),
        kind: DbKind::Sqlite,
        color: Some("green".into()),
        environment: Environment::Dev,
        host: None,
        port: None,
        user: None,
        database: None,
        ssl_mode: None,
        save_password: false,
        show_system_databases: false,
        file_path: Some(path.to_string_lossy().into_owned()),
        uri: None,
        auth_source: None,
        key_separator: None,
        redis: None,
        ssh: None,
        tls: None,
        connect_timeout_secs: None,
        manual_commit: None,
        transaction_pool: None,
    };
    let saved = store.upsert(cfg).await?;
    fill_sample(&saved.id, notes, displays);
    let id = saved.id.clone();
    // The sample is there to show names and plain values: both on for it, in either mode.
    novice.update(|f| {
        f.fk_labels.insert(id.clone(), true);
        f.plain_values.insert(id.clone(), true);
        f.sample_conn = Some(id);
    })?;
    Ok(saved)
}

/// The sample's notes and display rules.
fn fill_sample(conn_id: &str, notes: &crate::notes::Notes, displays: &Displays) {
    let db = crate::novice::sample::DB;
    let _ = notes.update(conn_id, db, |n, now| {
        crate::novice::sample::fill_notes(n, now);
        Ok(())
    });
    for t in crate::novice::sample::displays() {
        let _ = displays.set_table(conn_id, db, t);
    }
}

type Ai = Arc<crate::ai::Ai>;
type Vrels = Arc<crate::store::virtual_relations::VirtualRelations>;

fn marks_of(app: &tauri::AppHandle, conn_id: &str) -> Vec<Sensitive> {
    app.try_state::<Arc<crate::agent::Agent>>().map(|a| a.access.get(conn_id).sensitive).unwrap_or_default()
}

fn switch_of(app: &tauri::AppHandle, conn_id: &str) -> (Option<bool>, bool) {
    app.try_state::<Novice>().map_or((None, false), |n| {
        let f = n.get();
        (f.fk_labels.get(conn_id).copied(), f.mode.simple())
    })
}

/// The app's states as [`LabelDeps`] (a macro: the borrows live in the command's frame).
macro_rules! label_deps {
    ($app:expr, $conn:expr, $state:expr, $ai:expr, $vrels:expr, $pool:expr, $displays:expr, $health:ident) => {{
        $health = $app.try_state::<Arc<crate::health::model::HealthStore>>();
        let (switch, simple) = switch_of(&$app, $conn);
        LabelDeps {
            state: $state.inner(),
            ai: $ai.inner().as_ref(),
            vrels: $vrels.inner().as_ref(),
            health: $health.as_deref().map(|h| h.as_ref()),
            marks: marks_of(&$app, $conn),
            pool: $pool.inner().as_ref(),
            displays: $displays.inner().as_ref(),
            switch,
            simple,
        }
    }};
}

// ---- Display rules ---------------------------------------------------------------------

#[tauri::command]
pub fn display_get(displays: State<'_, Arc<Displays>>, conn_id: String, database: String) -> Vec<TableDisplay> {
    displays.get(&conn_id, &database)
}

/// Saves a table's display entry. A name column the owner picks must be allowed: text, not
/// sensitive (the same judgement as the names themselves), not the key.
#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub async fn display_set_table(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
    ai: State<'_, Ai>,
    vrels: State<'_, Vrels>,
    pool: State<'_, Arc<FkPool>>,
    displays: State<'_, Arc<Displays>>,
    conn_id: String,
    database: String,
    entry: TableDisplay,
) -> DbResult<Vec<TableDisplay>> {
    let health;
    let deps = label_deps!(app, &conn_id, state, ai, vrels, pool, displays, health);
    set_table_in(&deps, &conn_id, &database, entry).await
}

/// Saves a table's display entry after checking a chosen name column.
pub async fn set_table_in(deps: &LabelDeps<'_>, conn_id: &str, database: &str, entry: TableDisplay) -> DbResult<Vec<TableDisplay>> {
    if let Some(label) = &entry.label_column {
        let cfg = deps.state.store.get(conn_id).await?;
        let (schema, sens) = schema_and_sensitive(deps, &cfg, database).await?;
        let t = find_table(&schema, entry.schema.as_deref(), &entry.table).ok_or_else(|| DbError::config(trs!(NOVICE_TABLE_NOT_FOUND)))?;
        let key = t.primary_key.first().cloned().unwrap_or_default();
        let is_sens = |c: &str| sensitive(&sens, database, t, c);
        if let Some(why) = fklabels::check_column(t, label, &key, &is_sens) {
            return Err(DbError::config(refused_text(why)).with_code("NOVICE_LABEL_REFUSED"));
        }
    }
    deps.displays.set_table(conn_id, database, entry)
}

fn refused_text(why: Refused) -> &'static str {
    match why {
        Refused::Missing => trs!(NOVICE_LABEL_MISSING),
        Refused::NotText => trs!(NOVICE_LABEL_NOT_TEXT),
        Refused::Sensitive => trs!(NOVICE_LABEL_SENSITIVE),
        Refused::IsKey => trs!(NOVICE_LABEL_IS_KEY),
    }
}

// ---- Names foreign keys point at -------------------------------------------------------

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LabelRequest {
    pub schema: Option<String>,
    pub table: String,
    pub key_column: String,
    pub values: Vec<serde_json::Value>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum LabelStatus {
    Ok,
    /// Switched off for this connection (production by default).
    Off,
    /// No column may name the rows.
    NoLabelColumn,
    /// Timed out, refused, not found: shown as nothing.
    Unavailable,
    /// The account may not read the referenced table (1.15.0: said so in the header's tip).
    Denied,
}

/// A "no privilege" error from any of the three databases.
fn permission_denied(e: &DbError) -> bool {
    let code = e.code.as_deref().unwrap_or("");
    code == "42501" || code == "SQLITE_AUTH" || code.starts_with("1142") || code.starts_with("1143")
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LabelsOut {
    pub schema: Option<String>,
    pub table: String,
    pub key_column: String,
    pub label_column: Option<String>,
    /// Value as text → name.
    pub labels: BTreeMap<String, String>,
    pub status: LabelStatus,
}

/// Most referenced tables per call (a page with this many foreign key targets).
const MAX_REQUESTS: usize = 12;

fn find_table<'a>(schema: &'a crate::ai::context::DbSchema, s: Option<&str>, name: &str) -> Option<&'a SchemaTable> {
    schema.tables.iter().find(|t| t.name == name && (s.is_none() || t.schema.as_deref() == s) && !t.view)
}

fn sensitive(sens: &SensitiveSet, database: &str, t: &SchemaTable, column: &str) -> bool {
    crate::agent::access::suggests_sensitive(column)
        || sens.column(Some(database), t.schema.as_deref(), &t.name, column)
        || sens.table_blocked(&t.name)
}

/// The database's structure (cached like the AI's) and what may not name rows: 1.14.0's
/// judgement for 「让 AI 看结果」 — marks plus what the database derives from them, the health
/// check's personal data, names that look sensitive.
async fn schema_and_sensitive(deps: &LabelDeps<'_>, cfg: &ConnectionConfig, database: &str) -> DbResult<(Arc<crate::ai::context::DbSchema>, Arc<SensitiveSet>)> {
    let schema = match deps.ai.cached_schema(&cfg.id, database) {
        Some(s) => s,
        None => {
            let s = Arc::new(crate::commands::ai::read_schema(deps.state, deps.vrels, cfg, database).await?);
            deps.ai.cache_schema(&cfg.id, database, s.clone());
            s
        }
    };
    let key = (cfg.id.clone(), database.to_owned());
    let cached = deps.pool.sens.lock().unwrap_or_else(|e| e.into_inner()).get(&key).filter(|(at, _)| at.elapsed() < SENS_TTL).map(|(_, s)| s.clone());
    let sens = match cached {
        Some(s) => s,
        None => {
            let s = Arc::new(crate::commands::qa::ai_sensitive(deps.state, deps.ai, deps.vrels, deps.health, cfg, database, &deps.marks).await?);
            deps.pool.sens.lock().unwrap_or_else(|e| e.into_inner()).insert(key, (Instant::now(), s.clone()));
            s
        }
    };
    Ok((schema, sens))
}

/// What looking up names needs (the app's states; tests build their own).
pub struct LabelDeps<'a> {
    pub state: &'a AppState,
    pub ai: &'a crate::ai::Ai,
    pub vrels: &'a crate::store::virtual_relations::VirtualRelations,
    pub health: Option<&'a crate::health::model::HealthStore>,
    /// The connection's sensitive marks (1.7.0 agent access list).
    pub marks: Vec<Sensitive>,
    pub pool: &'a FkPool,
    pub displays: &'a Displays,
    /// The connection's switch (`None`: the default, see [`crate::novice::fk_labels_default`]).
    pub switch: Option<bool>,
    /// The interface is in simple mode (for the default).
    pub simple: bool,
}

/// Candidate name columns of a table, each with why it can't be used (for 「显示名用…」).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LabelCandidate {
    pub name: String,
    pub refused: Option<Refused>,
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub async fn fk_label_candidates(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
    ai: State<'_, Ai>,
    vrels: State<'_, Vrels>,
    pool: State<'_, Arc<FkPool>>,
    displays: State<'_, Arc<Displays>>,
    conn_id: String,
    database: String,
    schema: Option<String>,
    table: String,
) -> DbResult<Vec<LabelCandidate>> {
    let health;
    let deps = label_deps!(app, &conn_id, state, ai, vrels, pool, displays, health);
    candidates_in(&deps, &conn_id, &database, schema.as_deref(), &table).await
}

pub async fn candidates_in(deps: &LabelDeps<'_>, conn_id: &str, database: &str, schema: Option<&str>, table: &str) -> DbResult<Vec<LabelCandidate>> {
    let cfg = deps.state.store.get(conn_id).await?;
    let database = if cfg.kind == DbKind::Sqlite { "main" } else { database };
    let (db_schema, sens) = schema_and_sensitive(deps, &cfg, database).await?;
    let t = find_table(&db_schema, schema, table).ok_or_else(|| DbError::config(trs!(NOVICE_TABLE_NOT_FOUND)))?;
    let key = t.primary_key.first().cloned().unwrap_or_default();
    let is_sens = |c: &str| sensitive(&sens, database, t, c);
    Ok(t.columns.iter().map(|c| LabelCandidate { name: c.name.clone(), refused: fklabels::check_column(t, &c.name, &key, &is_sens) }).collect())
}

/// The names the visible page's foreign key values point at: one read-only, parameterized,
/// time-limited query per referenced table. Nothing that goes wrong is an error — the names
/// are just not shown.
#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub async fn fk_labels(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
    ai: State<'_, Ai>,
    vrels: State<'_, Vrels>,
    pool: State<'_, Arc<FkPool>>,
    displays: State<'_, Arc<Displays>>,
    conn_id: String,
    database: String,
    requests: Vec<LabelRequest>,
) -> DbResult<Vec<LabelsOut>> {
    let health;
    let deps = label_deps!(app, &conn_id, state, ai, vrels, pool, displays, health);
    labels_in(&deps, &conn_id, database, requests).await
}

/// The lookup itself (see [`fk_labels`]).
pub async fn labels_in(deps: &LabelDeps<'_>, conn_id: &str, database: String, requests: Vec<LabelRequest>) -> DbResult<Vec<LabelsOut>> {
    let state = deps.state;
    let cfg = state.store.get(conn_id).await?;
    let blank = |r: &LabelRequest, status: LabelStatus| LabelsOut {
        schema: r.schema.clone(),
        table: r.table.clone(),
        key_column: r.key_column.clone(),
        label_column: None,
        labels: BTreeMap::new(),
        status,
    };
    let requests: Vec<LabelRequest> = requests.into_iter().take(MAX_REQUESTS).collect();
    // The switch, checked here too: full mode and production only when turned on for the
    // connection.
    let on = deps.switch.unwrap_or_else(|| crate::novice::fk_labels_default(deps.simple, cfg.environment == Environment::Prod));
    if !on || !matches!(cfg.kind, DbKind::Postgres | DbKind::Mysql | DbKind::Sqlite) {
        return Ok(requests.iter().map(|r| blank(r, LabelStatus::Off)).collect());
    }
    let database = if cfg.kind == DbKind::Sqlite { "main".to_owned() } else { database };
    let Ok((schema, sens)) = schema_and_sensitive(deps, &cfg, &database).await else {
        return Ok(requests.iter().map(|r| blank(r, LabelStatus::Unavailable)).collect());
    };
    let chosen = deps.displays.get(&cfg.id, &database);
    // The owner's own account; the marks only hide columns from the SQLite authorizer.
    let access = ConnAccess { sensitive: deps.marks.clone(), ..Default::default() };
    let mut out = Vec::new();
    for r in &requests {
        // MySQL names the referenced database in `schema`: a table in another database is not
        // looked up (the structure read here is this database's; a same-named table here would
        // give wrong names).
        let wanted = if cfg.kind == DbKind::Mysql {
            if r.schema.as_deref().is_some_and(|s| s != database) {
                out.push(blank(r, LabelStatus::Unavailable));
                continue;
            }
            None
        } else {
            r.schema.as_deref()
        };
        let Some(t) = find_table(&schema, wanted, &r.table) else {
            out.push(blank(r, LabelStatus::Unavailable));
            continue;
        };
        let Some(key) = t.columns.iter().find(|c| c.name == r.key_column) else {
            out.push(blank(r, LabelStatus::Unavailable));
            continue;
        };
        let pick = chosen.iter().find(|d| d.table == t.name && d.schema == t.schema).and_then(|d| d.label_column.as_deref());
        let is_sens = |c: &str| sensitive(&sens, &database, t, c);
        let Some(label) = fklabels::label_column(t, &key.name, pick, &is_sens) else {
            out.push(blank(r, LabelStatus::NoLabelColumn));
            continue;
        };
        let (texts, params) = fklabels::params(&r.values, fklabels::int_type(&key.data_type));
        if params.is_empty() {
            out.push(LabelsOut { label_column: Some(label.name.clone()), ..blank(r, LabelStatus::Ok) });
            continue;
        }
        let sql = fklabels::statement(cfg.kind, t.schema.as_deref(), &t.name, &key.name, &label.name, params.len());
        let rows = match run_read_result(state, deps.pool, &cfg, &access, &database, &sql, params).await {
            Ok(rows) => rows,
            Err(e) => {
                let status = if permission_denied(&e) { LabelStatus::Denied } else { LabelStatus::Unavailable };
                out.push(LabelsOut { label_column: Some(label.name.clone()), ..blank(r, status) });
                continue;
            }
        };
        let mut labels = BTreeMap::new();
        for row in rows {
            let (Some(Cell::Text(k)), Some(Cell::Text(v))) = (row.first(), row.get(1)) else { continue };
            if texts.iter().any(|t| t == k) && !v.trim().is_empty() {
                labels.insert(k.clone(), fklabels::clip(v));
            }
        }
        out.push(LabelsOut { label_column: Some(label.name.clone()), labels, ..blank(r, LabelStatus::Ok) });
    }
    Ok(out)
}

/// One read on the pool's connection, read-only and time-limited; `None` for any failure.
/// Public for the integration tests (which check that a write through it is refused).
#[doc(hidden)]
pub async fn run_read(
    state: &AppState,
    pool: &FkPool,
    cfg: &ConnectionConfig,
    access: &ConnAccess,
    database: &str,
    sql: &str,
    params: Vec<crate::edit::Param>,
) -> Option<Vec<Vec<Cell>>> {
    run_read_result(state, pool, cfg, access, database, sql, params).await.ok()
}

/// [`run_read`] with the error (the tests check which one a write gets).
#[doc(hidden)]
pub async fn run_read_result(
    state: &AppState,
    pool: &FkPool,
    cfg: &ConnectionConfig,
    access: &ConnAccess,
    database: &str,
    sql: &str,
    params: Vec<crate::edit::Param>,
) -> DbResult<Vec<Vec<Cell>>> {
    let limit = Duration::from_millis(fklabels::TIMEOUT_MS);
    let db = (cfg.kind != DbKind::Sqlite).then_some(database);
    let slot = match pool.conns.get(state, cfg, access, db, false, limit).await {
        Ok(s) => s,
        Err(e) => {
            pool.conns.note_error(&cfg.id, &e).await;
            return Err(e);
        }
    };
    let AnyConnection::Relational(rel) = &slot.conn else { return Err(DbError::config(trs!(NOVICE_TABLE_NOT_FOUND))) };
    let rel = rel.clone();
    let n = params.len();
    fklabels::STATEMENTS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let work = async {
        let _g = slot.gate.lock().await;
        let _busy = slot.running();
        let (begin, locals): (&str, Vec<String>) = match cfg.kind {
            DbKind::Postgres => (
                "BEGIN READ ONLY",
                vec![format!("SET LOCAL statement_timeout = {}", fklabels::TIMEOUT_MS), "SET LOCAL lock_timeout = 500".to_owned()],
            ),
            DbKind::Mysql => ("START TRANSACTION READ ONLY", Vec::new()),
            _ => ("", Vec::new()),
        };
        if !begin.is_empty() {
            rel.execute(begin, 0).await?;
        }
        let res = async {
            for s in &locals {
                rel.execute(s, 0).await?;
            }
            // Recorded from the very arguments the driver gets (the tests check no value is in
            // the SQL and every value is a parameter).
            *fklabels::LAST_SENT.lock().unwrap_or_else(|e| e.into_inner()) = Some((sql.to_owned(), params.len()));
            rel.execute_params(sql, params, n).await
        }
        .await;
        if !begin.is_empty() {
            if let Err(e) = rel.execute("ROLLBACK", 0).await {
                return Err::<Vec<crate::value::QueryResult>, DbError>(e.with_code("NOVICE_ROLLBACK_FAILED"));
            }
        }
        res
    };
    match tokio::time::timeout(limit + Duration::from_secs(1), work).await {
        Ok(Ok(sets)) => Ok(sets.into_iter().next().map(|q| q.rows).unwrap_or_default()),
        Ok(Err(e)) => {
            if e.code.as_deref() == Some("NOVICE_ROLLBACK_FAILED") {
                pool.forget(&cfg.id).await;
            } else {
                pool.conns.note_error(&cfg.id, &e).await;
            }
            Err(e)
        }
        Err(_) => {
            // Still running on the server: cancelled there, and the connection dropped.
            pool.forget(&cfg.id).await;
            Err(DbError::query(trs!(NOVICE_LOOKUP_TIMED_OUT)).with_code("NOVICE_TIMEOUT"))
        }
    }
}
