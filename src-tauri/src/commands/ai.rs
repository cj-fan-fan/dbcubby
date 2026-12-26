//! AI helpers in the app (1.9.0): settings, what is sent (built here, shown in the preview,
//! then sent as is), the request with its answer streamed to the window, the request log, and
//! notes the AI suggests (into the same 「待确认的建议」 as agents'). The `*_in` functions take
//! no Tauri state, for the integration tests.
//!
//! What never goes to the AI: host, port, user name, passwords (the context is built from the
//! schema and notes, never from the connection's settings; editor text that may hold a
//! password stops the request, `store::secret`), sample rows of production connections, values
//! of sensitive columns (and of columns computed from them).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::json;
use tauri::ipc::Channel;
use tauri::{AppHandle, Emitter, Manager, State};

use crate::agent::access::Sensitive;
use crate::agent::sensitive::SensitiveSet;
use crate::agent::Agent;
use crate::ai::answer::{parse_answer, parse_object, partial_string, Answer, NotesAnswer};
use crate::ai::context::{
    self, Ask, DbSchema, Picked, SchemaColumn, SchemaLink, SchemaTable, SensitiveCols,
};
use crate::ai::log::{Content, Entry};
use crate::ai::prefs::{self, AiPrefs, ConnAi, SendLevel, SourceKind};
use crate::ai::prompt::{self, Task, TaskInput};
use crate::ai::providers::{self, Prepared, Usage};
use crate::ai::Ai;
use crate::drivers::DbKind;
use crate::error::{DbError, DbResult};
use crate::notes::proposals::{self, Fields, Proposal, Target};
use crate::notes::{DbNotes, Notes, TargetKind, ValueNote};
use crate::state::AppState;
use crate::store::config::{ConnectionConfig, Environment};
use crate::store::history::now_ms;
use crate::store::virtual_relations::VirtualRelations;

// ---------------------------------------------------------------------------------------
// Settings
// ---------------------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PrefsInfo {
    pub prefs: AiPrefs,
    pub has_anthropic_key: bool,
    pub has_openai_key: bool,
    /// `claude` that will run (set or found).
    pub claude_path: Option<String>,
    pub models: Vec<&'static str>,
    pub efforts: Vec<&'static str>,
}

fn prefs_info(state: &AppState, ai: &Ai) -> DbResult<PrefsInfo> {
    let mut p = ai.prefs.get();
    p.connections.clear();
    Ok(PrefsInfo {
        prefs: p,
        has_anthropic_key: state
            .secrets
            .get_password(prefs::ANTHROPIC_SLOT)?
            .is_some_and(|k| !k.is_empty()),
        has_openai_key: state
            .secrets
            .get_password(prefs::OPENAI_SLOT)?
            .is_some_and(|k| !k.is_empty()),
        claude_path: ai.claude().map(|p| p.display().to_string()),
        models: prefs::ANTHROPIC_MODELS.to_vec(),
        efforts: prefs::EFFORTS.to_vec(),
    })
}

#[tauri::command]
pub async fn ai_prefs_get(
    state: State<'_, AppState>,
    ai: State<'_, Arc<Ai>>,
) -> DbResult<PrefsInfo> {
    let ai = ai.inner().clone();
    let state = state.inner();
    prefs_info(state, &ai)
}

#[tauri::command]
pub async fn ai_prefs_set(
    state: State<'_, AppState>,
    ai: State<'_, Arc<Ai>>,
    prefs: AiPrefs,
) -> DbResult<PrefsInfo> {
    ai.prefs.set(prefs)?;
    prefs_info(state.inner(), &ai)
}

#[tauri::command]
pub async fn ai_detect_claude(
    state: State<'_, AppState>,
    ai: State<'_, Arc<Ai>>,
) -> DbResult<PrefsInfo> {
    let a = ai.inner().clone();
    crate::i18n::spawn_blocking(move || a.redetect_claude())
        .await
        .map_err(|e| DbError::internal(e.to_string()))?;
    prefs_info(state.inner(), &ai)
}

/// Saves (or with an empty key, deletes) the Claude API key / the OpenAI-compatible key.
#[tauri::command]
pub async fn ai_key_set(
    state: State<'_, AppState>,
    ai: State<'_, Arc<Ai>>,
    which: String,
    key: String,
) -> DbResult<PrefsInfo> {
    let slot = match which.as_str() {
        "anthropic" => prefs::ANTHROPIC_SLOT,
        "openai" => prefs::OPENAI_SLOT,
        _ => return Err(DbError::config(trs!(COMMANDS_UNKNOWN_KEY))),
    };
    let key = key.trim();
    if key.contains(char::is_whitespace) || key.len() > 400 {
        return Err(DbError::config(trs!(COMMANDS_INVALID_KEY_FORMAT)));
    }
    if key.is_empty() {
        state.secrets.delete_password(slot)?;
    } else {
        state.secrets.set_password(slot, key)?;
    }
    prefs_info(state.inner(), &ai)
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ConnAiInfo {
    pub conn: ConnAi,
    /// What really applies (production caps at structure).
    pub effective: SendLevel,
    pub production: bool,
    /// The source requests for this connection go to (`None` = none set up).
    pub source: Option<SourceKind>,
    pub source_error: Option<String>,
}

fn conn_info(cfg: &ConnectionConfig, ai: &Ai) -> ConnAiInfo {
    let c = ai.prefs.conn(&cfg.id);
    let p = ai.prefs.get();
    let (source, source_error) = match prefs::source_for(&p, &c) {
        Ok(s) => (Some(s), None),
        Err(e) => (None, Some(e.message)),
    };
    ConnAiInfo {
        effective: prefs::effective_send(cfg, &c),
        production: cfg.environment == Environment::Prod,
        conn: c,
        source,
        source_error,
    }
}

#[tauri::command]
pub async fn ai_conn_get(
    state: State<'_, AppState>,
    ai: State<'_, Arc<Ai>>,
    conn_id: String,
) -> DbResult<ConnAiInfo> {
    let cfg = state.store.get(&conn_id).await?;
    Ok(conn_info(&cfg, &ai))
}

#[tauri::command]
pub async fn ai_conn_set(
    state: State<'_, AppState>,
    ai: State<'_, Arc<Ai>>,
    conn_id: String,
    conn: ConnAi,
) -> DbResult<ConnAiInfo> {
    let cfg = state.store.get(&conn_id).await?;
    prefs::validate_conn(&cfg, &conn)?;
    ai.prefs.set_conn(&conn_id, conn)?;
    Ok(conn_info(&cfg, &ai))
}

#[tauri::command]
pub async fn ai_log_list(ai: State<'_, Arc<Ai>>, limit: Option<u32>) -> DbResult<Vec<Entry>> {
    let ai = ai.inner().clone();
    crate::i18n::spawn_blocking(move || ai.log.list(limit.unwrap_or(500).min(5000)))
        .await
        .map_err(|e| DbError::internal(e.to_string()))?
}

#[tauri::command]
pub async fn ai_log_content(ai: State<'_, Arc<Ai>>, id: i64) -> DbResult<Content> {
    ai.log.content(id)
}

#[tauri::command]
pub async fn ai_log_clear(ai: State<'_, Arc<Ai>>) -> DbResult<()> {
    ai.log.clear()
}

// ---------------------------------------------------------------------------------------
// Database information (version; MySQL's sql_mode for the checks)
// ---------------------------------------------------------------------------------------

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DbInfo {
    pub version: Option<String>,
    /// MySQL `@@sql_mode`.
    pub sql_mode: Option<String>,
}

pub async fn db_info_in(
    state: &AppState,
    conn_id: &str,
    database: Option<&str>,
) -> DbResult<DbInfo> {
    let cfg = state.store.get(conn_id).await?;
    let sql = match cfg.kind {
        DbKind::Postgres => "SHOW server_version",
        DbKind::Mysql => "SELECT VERSION(), @@sql_mode",
        DbKind::Sqlite => "SELECT sqlite_version()",
        _ => return Ok(DbInfo::default()),
    };
    let id = conn_id.to_owned();
    let r = crate::commands::meta_read!(state, id, database, |c| async {
        let rel = c.relational()?;
        rel.execute(sql, 2).await
    })?;
    let row = r
        .first()
        .and_then(|q| q.rows.first())
        .cloned()
        .unwrap_or_default();
    let cell = |i: usize| match row.get(i) {
        Some(crate::value::Cell::Text(s)) => Some(s.clone()),
        _ => None,
    };
    Ok(DbInfo {
        version: cell(0),
        sql_mode: if cfg.kind == DbKind::Mysql {
            cell(1)
        } else {
            None
        },
    })
}

#[tauri::command]
pub async fn ai_db_info(
    state: State<'_, AppState>,
    conn_id: String,
    database: Option<String>,
) -> DbResult<DbInfo> {
    db_info_in(&state, &conn_id, database.as_deref()).await
}

/// Structure for the 核对 rules (no AI involved): tables with keys, nullability and row
/// estimates, real and virtual relations, MySQL's sql_mode.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LintSchema {
    pub schema: Arc<DbSchema>,
    pub sql_mode: Option<String>,
}

/// `names`: the words of the SQL being checked; only tables called one of them (and the
/// relations between those) are returned, so a database of 5000 tables does not cross over
/// to the UI for every check. `None` = all tables. Views are left out: the rules know nothing
/// about their keys and would only guess.
pub async fn lint_schema_in(
    state: &AppState,
    ai: &Ai,
    vrels: &VirtualRelations,
    conn_id: &str,
    database: &str,
    names: Option<&[String]>,
) -> DbResult<LintSchema> {
    let cfg = state.store.get(conn_id).await?;
    if !matches!(cfg.kind, DbKind::Postgres | DbKind::Mysql | DbKind::Sqlite) {
        return Err(DbError::unsupported(trs!(COMMANDS_CHECK_LOOKS_SQL_ONLY)));
    }
    let schema = match ai.cached_schema(conn_id, database) {
        Some(s) => s,
        None => {
            let s = Arc::new(read_schema(state, vrels, &cfg, database).await?);
            ai.cache_schema(conn_id, database, s.clone());
            s
        }
    };
    let sql_mode = if cfg.kind == DbKind::Mysql {
        db_info_in(state, conn_id, Some(database))
            .await
            .ok()
            .and_then(|i| i.sql_mode)
    } else {
        None
    };
    let wanted: Option<HashSet<String>> =
        names.map(|n| n.iter().map(|x| x.to_lowercase()).collect());
    let keep = |t: &SchemaTable| {
        !t.view
            && wanted
                .as_ref()
                .is_none_or(|w| w.contains(&t.name.to_lowercase()))
    };
    let tables: Vec<SchemaTable> = schema.tables.iter().filter(|t| keep(t)).cloned().collect();
    let kept: HashSet<String> = tables.iter().map(|t| t.display()).collect();
    let links = schema
        .links
        .iter()
        .filter(|l| kept.contains(&l.from) || kept.contains(&l.to))
        .cloned()
        .collect();
    let schema = Arc::new(DbSchema {
        tables,
        links,
        ..(*schema).clone()
    });
    Ok(LintSchema { schema, sql_mode })
}

#[tauri::command]
pub async fn ai_lint_schema(
    state: State<'_, AppState>,
    ai: State<'_, Arc<Ai>>,
    vrels: State<'_, Arc<VirtualRelations>>,
    conn_id: String,
    database: String,
    refresh: Option<bool>,
    names: Option<Vec<String>>,
) -> DbResult<LintSchema> {
    if refresh.unwrap_or(false) {
        ai.forget_schemas(&conn_id);
    }
    lint_schema_in(&state, &ai, &vrels, &conn_id, &database, names.as_deref()).await
}

// ---------------------------------------------------------------------------------------
// Building what is sent
// ---------------------------------------------------------------------------------------

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AskArgs {
    pub conn_id: String,
    pub database: Option<String>,
    pub task: Task,
    #[serde(default)]
    pub input: TaskInput,
    /// 问答's 「这个库是做什么的」 with 「用样本数据」 on (never from the window's AI bar).
    #[serde(skip)]
    pub overview_samples: bool,
}

/// A request ready to send, and what the preview shows of it.
pub struct Built {
    pub prepared: Prepared,
    pub picked: Picked,
    pub send: SendLevel,
    pub cfg: ConnectionConfig,
    pub database: String,
    pub sample_tables: usize,
    pub kind: DbKind,
    pub schema: Arc<DbSchema>,
    pub sensitive: SensitiveCols,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Preview {
    pub source: SourceKind,
    pub source_label: &'static str,
    pub model: String,
    pub send: SendLevel,
    pub production: bool,
    pub tables: Vec<String>,
    pub reasons: BTreeMap<String, String>,
    pub sample_tables: usize,
    /// Exactly what goes out (keys are never in it).
    pub text: String,
    /// Pass to `ai_run` to send this very request (not one built again).
    pub id: String,
}

impl Built {
    fn preview(&self) -> Preview {
        Preview {
            source: self.prepared.source,
            source_label: self.prepared.source.label(),
            model: self.prepared.model.clone(),
            send: self.send,
            production: self.cfg.environment == Environment::Prod,
            tables: self.picked.tables.clone(),
            reasons: self.picked.reasons.clone(),
            sample_tables: self.sample_tables,
            text: self.prepared.preview(),
            id: String::new(),
        }
    }
}

/// Everything building a request needs that lives in the app.
pub struct Env<'a> {
    pub state: &'a AppState,
    pub ai: &'a Ai,
    pub notes: &'a Notes,
    pub vrels: &'a VirtualRelations,
    /// Sensitive marks of the connection (`agent/access.json`).
    pub marks: Vec<Sensitive>,
}

/// What is sent to an AI holds no password (1.17.0): a text that may hold one
/// ([`crate::store::secret`]) stops the request, nothing of it is sent (a comment's password
/// doesn't go out since 1.15.2). Nothing is hidden inside a text and then sent.
pub(crate) fn holds_password() -> DbError {
    DbError::config(trs!(AI_HOLDS_PASSWORD_NOT_SENT)).with_code("AI_HOLDS_PASSWORD")
}

/// Nor is a text setting a user variable used where a password goes, in another tab or by a
/// statement run this run (1.17.0, [`crate::store::uservar::Linked`]): `SET @p = '…'` sent from
/// one tab while another has `CREATE USER x IDENTIFIED BY @p`.
pub(crate) fn not_linked(linked: &crate::store::uservar::Linked, texts: &[&str]) -> DbResult<()> {
    let vars = linked.vars();
    if texts.iter().any(|t| crate::store::uservar::sets_any(t, &vars)) {
        return Err(holds_password());
    }
    Ok(())
}

/// A statement (or anything typed in the editor) as it is sent: an error when it may hold a
/// password; user names of connection strings taken out.
pub(crate) fn mask(kind: DbKind, text: &str) -> DbResult<String> {
    if text.is_empty() {
        return Ok(String::new());
    }
    if crate::store::secret::has_secret(kind, text) {
        return Err(holds_password());
    }
    Ok(crate::ai::mask::strip_userinfo(text))
}

/// Prose (a question, a plan): every kind's rules.
pub(crate) fn mask_prose(text: &str) -> DbResult<String> {
    if text.is_empty() {
        return Ok(String::new());
    }
    if crate::store::secret::has_secret_any(text) {
        return Err(holds_password());
    }
    Ok(crate::ai::mask::strip_userinfo(text))
}

/// The input as it is sent, or an error when any of it may hold a password: the statement,
/// the selection, the editor, the question, earlier turns, the plan. The server's message
/// isn't read by the password rules (its own words aren't one; it repeats only what was typed,
/// which is read): user names and passwords of connection strings in it hidden
/// ([`crate::project::diagnose::mask_urls`]).
fn masked(kind: DbKind, t: &TaskInput) -> DbResult<TaskInput> {
    let mut history = Vec::with_capacity(t.history.len());
    for h in &t.history {
        history.push(prompt::Turn { question: mask_prose(&h.question)?, sql: mask(kind, &h.sql)?, assumptions: h.assumptions.clone() });
    }
    Ok(TaskInput {
        sql: mask(kind, &t.sql)?,
        selection: mask(kind, &t.selection)?,
        editor: mask(kind, &t.editor)?,
        question: mask_prose(&t.question)?,
        history,
        error: crate::ai::mask::strip_userinfo(&crate::project::diagnose::mask_urls(&t.error)),
        plan: mask_prose(&t.plan.chars().take(30_000).collect::<String>())?,
        table: t.table.clone(),
        corrections: t.corrections.clone(),
    })
}

pub(crate) async fn read_schema(
    state: &AppState,
    vrels: &VirtualRelations,
    cfg: &ConnectionConfig,
    database: &str,
) -> DbResult<DbSchema> {
    let mut s = DbSchema {
        kind: Some(cfg.kind),
        database: database.to_owned(),
        ..Default::default()
    };
    match cfg.kind {
        DbKind::Postgres | DbKind::Mysql | DbKind::Sqlite => {
            let model = crate::commands::er::er_model_in(state, &cfg.id, database, None).await?;
            let links = crate::er::links::links(&model, &vrels.get(&cfg.id, database));
            for t in model.tables.iter().filter(|t| !t.external) {
                s.tables.push(SchemaTable {
                    schema: t.key.schema.clone(),
                    name: t.key.name.clone(),
                    comment: t.comment.clone(),
                    rows: t.rows,
                    primary_key: t.primary_key.clone(),
                    uniques: t.uniques.clone(),
                    columns: t
                        .columns
                        .iter()
                        .map(|c| SchemaColumn {
                            name: c.name.clone(),
                            data_type: c.data_type.clone(),
                            nullable: c.nullable,
                            pk: c.pk,
                            unique: c.unique,
                            comment: c.comment.clone(),
                        })
                        .collect(),
                    view: false,
                });
            }
            // Views: their names and column names (the ER model has tables only). Best effort:
            // without them the AI only knows less.
            if let Ok(views) = views_of(state, cfg, database).await {
                s.tables.extend(views);
            }
            s.links = links
                .into_iter()
                .map(|l| SchemaLink {
                    from: l.from.display(),
                    from_columns: l.from_columns,
                    to: l.to.display(),
                    to_columns: l.to_columns,
                    is_virtual: l.is_virtual,
                    note: if l.is_virtual { l.name } else { String::new() },
                })
                .collect();
            s.version = db_info_in(state, &cfg.id, Some(database))
                .await
                .ok()
                .and_then(|i| i.version);
        }
        DbKind::Mongodb => {
            let id = cfg.id.clone();
            let colls = crate::commands::meta_read!(state, id, None, |c| async {
                let doc = c.document()?;
                doc.list_collections(database, true).await
            })?;
            for c in colls.into_iter().take(2000) {
                s.tables.push(SchemaTable {
                    name: c.name,
                    rows: c.count,
                    ..Default::default()
                });
            }
        }
        DbKind::Redis => {
            return Err(
                DbError::unsupported(trs!(COMMANDS_VERSION_CANT_GENERATE_REDIS_COMMANDS))
                    .with_code("AI_REDIS"),
            );
        }
    }
    Ok(s)
}

/// The views of `database` (materialized ones too on PostgreSQL), with column names from
/// `completion_schema`. At most 500.
async fn views_of(
    state: &AppState,
    cfg: &ConnectionConfig,
    database: &str,
) -> DbResult<Vec<SchemaTable>> {
    let lit = |v: &str| format!("'{}'", v.replace('\\', "\\\\").replace('\'', "''"));
    let sql = match cfg.kind {
        DbKind::Postgres => "SELECT table_schema, table_name FROM information_schema.views \
             WHERE table_schema NOT IN ('pg_catalog', 'information_schema') \
             UNION ALL SELECT schemaname, matviewname FROM pg_matviews"
            .to_owned(),
        DbKind::Mysql => format!(
            "SELECT TABLE_SCHEMA, TABLE_NAME FROM information_schema.VIEWS WHERE TABLE_SCHEMA = {}",
            lit(database)
        ),
        DbKind::Sqlite => format!(
            "SELECT NULL, name FROM {}.sqlite_master WHERE type = 'view'",
            crate::transfer::sqlgen::quote(DbKind::Sqlite, database)
        ),
        _ => return Ok(Vec::new()),
    };
    let id = cfg.id.clone();
    let kind = cfg.kind;
    let db = (kind != DbKind::Sqlite).then_some(database);
    let (names, columns) = crate::commands::meta_read!(state, id, db, |c| async {
        let rel = c.relational()?;
        let r = rel.execute(&sql, 500).await?;
        let names: Vec<(Option<String>, String)> = r
            .into_iter()
            .next()
            .map(|res| {
                res.rows
                    .iter()
                    .filter_map(|row| {
                        let text = |c: &crate::value::Cell| match c {
                            crate::value::Cell::Text(t) => Some(t.clone()),
                            _ => None,
                        };
                        let name = text(row.get(1)?)?;
                        Some((
                            if kind == DbKind::Postgres {
                                row.first().and_then(text)
                            } else {
                                None
                            },
                            name,
                        ))
                    })
                    .collect()
            })
            .unwrap_or_default();
        if names.is_empty() {
            return Ok((names, Vec::new()));
        }
        let cols = rel.completion_schema(database).await?;
        Ok::<_, DbError>((names, cols))
    })?;
    Ok(names
        .into_iter()
        .map(|(schema, name)| {
            let cols = columns
                .iter()
                .find(|t| t.name == name && (kind != DbKind::Postgres || t.schema == schema))
                .map(|t| t.columns.clone())
                .unwrap_or_default();
            SchemaTable {
                schema,
                name,
                columns: cols
                    .into_iter()
                    .map(|c| SchemaColumn {
                        name: c,
                        nullable: true,
                        ..Default::default()
                    })
                    .collect(),
                view: true,
                ..Default::default()
            }
        })
        .collect())
}

/// What a view reads, as found in the catalog.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum ViewRef {
    /// A table or view of this database (lower-case display name).
    Rel(String),
    /// Something whose data cannot be told: a user function, another database.
    Opaque,
}

/// Rows of a catalog query, as text.
async fn catalog_rows(
    state: &AppState,
    cfg: &ConnectionConfig,
    database: &str,
    sql: &str,
) -> DbResult<Vec<Vec<Option<String>>>> {
    let id = cfg.id.clone();
    let db = (cfg.kind != DbKind::Sqlite).then_some(database);
    let sql = sql.to_owned();
    crate::commands::meta_read!(state, id, db, |c| async {
        let r = c.relational()?.execute(&sql, 100_000).await?;
        Ok::<_, DbError>(
            r.into_iter()
                .next()
                .map(|res| {
                    res.rows
                        .iter()
                        .map(|row| {
                            row.iter()
                                .map(|c| match c {
                                    crate::value::Cell::Text(t) => Some(t.clone()),
                                    _ => None,
                                })
                                .collect()
                        })
                        .collect()
                })
                .unwrap_or_default(),
        )
    })
}

/// Which relations each view reads: PostgreSQL from pg_depend (via the view's rewrite rule),
/// MySQL from information_schema.VIEW_TABLE_USAGE / VIEW_ROUTINE_USAGE, SQLite by the names
/// in the view's definition. Keys and names are lower-case display names.
/// Whether a PostgreSQL view definition calls a function that runs SQL written in a string
/// (or cannot be read by the agent guard's lexer).
fn pg_def_runs_sql_text(def: &str) -> bool {
    use crate::agent::guard::sql::{lex, pg_runs_sql_text, Backslash, Dialect, Tok};
    let Ok(tokens) = lex(def, Dialect::Postgres, Backslash::Literal) else {
        return true;
    };
    tokens.windows(2).any(|w| {
        let name = match &w[0].tok {
            Tok::Word(n) | Tok::Quoted(n) => n.to_lowercase(),
            _ => return false,
        };
        matches!(&w[1].tok, Tok::Punct(p) if p == "(") && pg_runs_sql_text(&name)
    })
}

async fn view_refs(
    state: &AppState,
    cfg: &ConnectionConfig,
    database: &str,
    schema: &DbSchema,
) -> DbResult<Vec<(String, ViewRef)>> {
    let lit = |v: &str| format!("'{}'", v.replace('\\', "\\\\").replace('\'', "''"));
    let key = |schema: Option<&str>, name: &str| match schema {
        Some(s) => format!("{s}.{name}").to_lowercase(),
        None => name.to_lowercase(),
    };
    let mut out = Vec::new();
    match cfg.kind {
        DbKind::Postgres => {
            let rels = catalog_rows(
                state,
                cfg,
                database,
                "SELECT DISTINCT vn.nspname, v.relname, tn.nspname, t.relname \
                 FROM pg_rewrite r JOIN pg_class v ON v.oid = r.ev_class JOIN pg_namespace vn ON vn.oid = v.relnamespace \
                 JOIN pg_depend d ON d.classid = 'pg_rewrite'::regclass AND d.objid = r.oid AND d.refclassid = 'pg_class'::regclass \
                 JOIN pg_class t ON t.oid = d.refobjid JOIN pg_namespace tn ON tn.oid = t.relnamespace \
                 WHERE v.relkind IN ('v', 'm') AND t.oid <> v.oid AND tn.nspname NOT IN ('pg_catalog', 'information_schema')",
            )
            .await?;
            for r in rels {
                if let [Some(vs), Some(v), Some(ts), Some(t)] = &r[..] {
                    out.push((key(Some(vs), v), ViewRef::Rel(key(Some(ts), t))));
                }
            }
            // Functions outside the system schemas can read anything: opaque.
            let funcs = catalog_rows(
                state,
                cfg,
                database,
                "SELECT DISTINCT vn.nspname, v.relname \
                 FROM pg_rewrite r JOIN pg_class v ON v.oid = r.ev_class JOIN pg_namespace vn ON vn.oid = v.relnamespace \
                 JOIN pg_depend d ON d.classid = 'pg_rewrite'::regclass AND d.objid = r.oid AND d.refclassid = 'pg_proc'::regclass \
                 JOIN pg_proc p ON p.oid = d.refobjid JOIN pg_namespace pn ON pn.oid = p.pronamespace \
                 WHERE v.relkind IN ('v', 'm') AND pn.nspname NOT IN ('pg_catalog', 'information_schema')",
            )
            .await?;
            for r in funcs {
                if let [Some(vs), Some(v)] = &r[..] {
                    out.push((key(Some(vs), v), ViewRef::Opaque));
                }
            }
            // Built-in functions that run SQL written in a string (`query_to_xml('select email
            // from t', …)`, the 1.7.0 agent list): the table is not a dependency, and built-in
            // functions have no pg_depend rows either, so the definition is read. A definition
            // that cannot be read is opaque. Only the views in the context (a view dropped
            // elsewhere meanwhile would fail the whole query).
            let views: Vec<(&str, &str)> = schema
                .tables
                .iter()
                .filter(|t| t.view)
                .map(|t| (t.schema.as_deref().unwrap_or("public"), t.name.as_str()))
                .collect();
            let wanted: Vec<String> = views
                .iter()
                .map(|(s, n)| format!("(E{}, E{})", lit(s), lit(n)))
                .collect();
            let defs = if wanted.is_empty() {
                Vec::new()
            } else {
                catalog_rows(
                    state,
                    cfg,
                    database,
                    &format!(
                        "SELECT vn.nspname, v.relname, pg_get_viewdef(v.oid) FROM pg_class v \
                         JOIN pg_namespace vn ON vn.oid = v.relnamespace \
                         WHERE v.relkind IN ('v', 'm') AND (vn.nspname::text, v.relname::text) IN (VALUES {})",
                        wanted.join(", ")
                    ),
                )
                .await?
            };
            let mut read = HashSet::new();
            for r in defs {
                if let [Some(vs), Some(v), def] = &r[..] {
                    read.insert(key(Some(vs), v));
                    if def.as_deref().is_none_or(pg_def_runs_sql_text) {
                        out.push((key(Some(vs), v), ViewRef::Opaque));
                    }
                }
            }
            // A view whose definition did not come back cannot be told.
            for (s, n) in views {
                if !read.contains(&key(Some(s), n)) {
                    out.push((key(Some(s), n), ViewRef::Opaque));
                }
            }
        }
        DbKind::Mysql => {
            let rels = catalog_rows(
                state,
                cfg,
                database,
                &format!(
                    "SELECT VIEW_NAME, TABLE_SCHEMA, TABLE_NAME FROM information_schema.VIEW_TABLE_USAGE WHERE VIEW_SCHEMA = {}",
                    lit(database)
                ),
            )
            .await?;
            for r in rels {
                if let [Some(v), Some(ts), Some(t)] = &r[..] {
                    let to = if ts == database {
                        ViewRef::Rel(key(None, t))
                    } else {
                        ViewRef::Opaque
                    };
                    out.push((key(None, v), to));
                }
            }
            let funcs = catalog_rows(
                state,
                cfg,
                database,
                &format!("SELECT DISTINCT TABLE_NAME FROM information_schema.VIEW_ROUTINE_USAGE WHERE TABLE_SCHEMA = {}", lit(database)),
            )
            .await?;
            for r in funcs {
                if let [Some(v)] = &r[..] {
                    out.push((key(None, v), ViewRef::Opaque));
                }
            }
        }
        DbKind::Sqlite => {
            let defs = catalog_rows(
                state,
                cfg,
                database,
                &format!(
                    "SELECT name, sql FROM {}.sqlite_master WHERE type = 'view'",
                    crate::transfer::sqlgen::quote(DbKind::Sqlite, database)
                ),
            )
            .await?;
            let names: HashSet<String> = schema
                .tables
                .iter()
                .map(|t| t.name.to_lowercase())
                .collect();
            for r in defs {
                let (Some(v), sql) = (r.first().cloned().flatten(), r.get(1).cloned().flatten())
                else {
                    continue;
                };
                // No definition to read: cannot tell.
                let Some(sql) = sql else {
                    out.push((key(None, &v), ViewRef::Opaque));
                    continue;
                };
                // Every name in the definition that is a table or view here: bare words and
                // names in "…", `…`, […], and '…' too (SQLite takes a string where a name is
                // expected), read by the agent guard's lexer: more than it reads, never less.
                // A definition the lexer refuses cannot be read: opaque.
                use crate::agent::guard::sql::{lex, Backslash, Dialect, Tok};
                let Ok(tokens) = lex(&sql, Dialect::Sqlite, Backslash::Literal) else {
                    out.push((key(None, &v), ViewRef::Opaque));
                    continue;
                };
                let me = v.to_lowercase();
                for t in tokens {
                    let name = match &t.tok {
                        Tok::Word(w) => w.to_lowercase(),
                        Tok::Quoted(q) => q.to_lowercase(),
                        Tok::Str => sql[t.start + 1..t.end - 1]
                            .replace("''", "'")
                            .to_lowercase(),
                        _ => continue,
                    };
                    if name != me && names.contains(&name) {
                        out.push((key(None, &v), ViewRef::Rel(name)));
                    }
                }
            }
        }
        _ => {}
    }
    Ok(out)
}

/// The views (display names) that show data of a table with sensitive columns: marked ones,
/// their copies, and columns whose names look sensitive — directly or through other views, or
/// through something that cannot be told (a user function, another database). When what the
/// views read cannot be read, every view counts. Such a view is treated as a copy: no samples,
/// and its columns as sensitive.
async fn sensitive_views(
    state: &AppState,
    cfg: &ConnectionConfig,
    database: &str,
    schema: &DbSchema,
    sens: &SensitiveSet,
) -> HashSet<String> {
    let views: Vec<&SchemaTable> = schema.tables.iter().filter(|t| t.view).collect();
    if views.is_empty() {
        return HashSet::new();
    }
    // Once more on failure: a view dropped by someone else while its definition is read
    // fails the whole catalog query. Still failing: every view counts (fail closed).
    let refs = match view_refs(state, cfg, database, schema).await {
        Ok(r) => r,
        Err(_) => match view_refs(state, cfg, database, schema).await {
            Ok(r) => r,
            Err(_) => return views.iter().map(|t| t.display()).collect(),
        },
    };
    let lower = |t: &SchemaTable| t.display().to_lowercase();
    let mut bad: HashSet<String> = schema
        .tables
        .iter()
        .filter(|t| !t.view)
        .filter(|t| {
            sens.table_blocked(&t.name)
                || t.columns.iter().any(|c| {
                    sens.column(Some(database), t.schema.as_deref(), &t.name, &c.name)
                        || crate::agent::access::suggests_sensitive(&c.name)
                })
        })
        .map(lower)
        .collect();
    let known: HashSet<String> = schema.tables.iter().map(lower).collect();
    loop {
        let before = bad.len();
        for (v, r) in &refs {
            let tainted = match r {
                ViewRef::Opaque => true,
                // A relation the structure does not list (a table added since, another
                // schema's): cannot tell.
                ViewRef::Rel(t) => bad.contains(t) || !known.contains(t),
            };
            if tainted {
                bad.insert(v.clone());
            }
        }
        if bad.len() == before {
            break;
        }
    }
    views
        .iter()
        .filter(|t| bad.contains(&lower(t)))
        .map(|t| t.display())
        .collect()
}

/// Field paths and types of a collection, from a few documents (structure only).
fn mongo_fields(docs: &[String]) -> Vec<SchemaColumn> {
    fn walk(prefix: &str, v: &serde_json::Value, depth: usize, out: &mut BTreeMap<String, String>) {
        let serde_json::Value::Object(m) = v else {
            return;
        };
        // Extended JSON wrappers are values, not sub-documents.
        if m.len() == 1 && m.keys().next().is_some_and(|k| k.starts_with('$')) {
            return;
        }
        for (k, val) in m {
            let path = if prefix.is_empty() {
                k.clone()
            } else {
                format!("{prefix}.{k}")
            };
            let ty = match val {
                serde_json::Value::Null => "null".to_string(),
                serde_json::Value::Bool(_) => "bool".into(),
                serde_json::Value::Number(_) => "number".into(),
                serde_json::Value::String(_) => "string".into(),
                serde_json::Value::Array(_) => "array".into(),
                serde_json::Value::Object(o) => match o.keys().next().map(String::as_str) {
                    Some("$oid") => "ObjectId".into(),
                    Some("$date") => "date".into(),
                    Some("$numberLong") | Some("$numberInt") => "int".into(),
                    Some("$numberDecimal") => "decimal".into(),
                    Some("$numberDouble") => "double".into(),
                    _ => "object".into(),
                },
            };
            out.entry(path.clone()).or_insert(ty);
            if depth < 2 {
                walk(&path, val, depth + 1, out);
            }
        }
    }
    let mut out = BTreeMap::new();
    for d in docs {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(d) {
            walk("", &v, 0, &mut out);
        }
        if out.len() > 120 {
            break;
        }
    }
    out.into_iter()
        .map(|(name, data_type)| SchemaColumn {
            pk: name == "_id",
            nullable: true,
            name,
            data_type,
            ..Default::default()
        })
        .collect()
}

/// Up to 3 rows of each picked table (at most 5 tables), without sensitive columns, columns
/// computed from them, or tables over sensitive data. Read on a connection of its own.
async fn sql_samples(
    state: &AppState,
    cfg: &ConnectionConfig,
    database: &str,
    schema: &DbSchema,
    picked: &Picked,
    sens: &SensitiveSet,
    copies: &HashSet<String>,
) -> DbResult<Vec<context::Sample>> {
    let conn = state
        .open_dedicated(&cfg.id, (cfg.kind != DbKind::Sqlite).then_some(database))
        .await?;
    let out = async {
        let rel = conn.relational()?.clone();
        let mut out = Vec::new();
        for name in &picked.tables {
            // Five tables with samples at most; the ones skipped do not count.
            if out.len() >= 5 {
                break;
            }
            let Some(t) = schema.tables.iter().find(|t| &t.display() == name) else {
                continue;
            };
            // A view of sensitive data shows the values under other names: names only.
            if sens.table_blocked(&t.name) || copies.contains(&t.display()) {
                continue;
            }
            let cols: Vec<&SchemaColumn> = t
                .columns
                .iter()
                .filter(|c| !sens.column(Some(database), t.schema.as_deref(), &t.name, &c.name))
                .filter(|c| !crate::agent::access::suggests_sensitive(&c.name))
                .collect();
            if cols.is_empty() {
                continue;
            }
            let q = |s: &str| crate::transfer::sqlgen::quote(cfg.kind, s);
            let table = match &t.schema {
                Some(s) => format!("{}.{}", q(s), q(&t.name)),
                None => q(&t.name),
            };
            let sql = format!(
                "SELECT {} FROM {table} LIMIT 3",
                cols.iter()
                    .map(|c| q(&c.name))
                    .collect::<Vec<_>>()
                    .join(", ")
            );
            let r = match tokio::time::timeout(Duration::from_secs(5), rel.execute(&sql, 3)).await {
                Ok(Ok(r)) => r,
                Ok(Err(_)) => continue,
                Err(_) => {
                    let _ = conn.cancel().await;
                    continue;
                }
            };
            let Some(res) = r.into_iter().next() else {
                continue;
            };
            let rows = res
                .rows
                .iter()
                .map(|row| {
                    row.iter()
                        .map(|c| match c {
                            crate::value::Cell::Null => "NULL".to_string(),
                            crate::value::Cell::Text(s) => s.chars().take(80).collect(),
                            crate::value::Cell::Blob { blob } => {
                                tr!(COMMANDS_BINARY_LEN_BYTES, len = blob.len)
                            }
                        })
                        .collect()
                })
                .collect();
            out.push((
                name.clone(),
                cols.iter().map(|c| c.name.clone()).collect(),
                rows,
            ));
        }
        Ok::<_, DbError>(out)
    }
    .await;
    let _ = conn.base().close().await;
    out
}

/// How long looking up which MongoDB collections are views may take.
const MONGO_LOOKUP_TIMEOUT: Duration = Duration::from_secs(10);

async fn mongo_docs(
    state: &AppState,
    cfg: &ConnectionConfig,
    database: &str,
    collection: &str,
    n: u32,
) -> DbResult<Vec<String>> {
    let id = cfg.id.clone();
    let req = crate::drivers::document::FindRequest {
        database: database.to_owned(),
        collection: collection.to_owned(),
        filter: None,
        sort: None,
        projection: None,
        skip: 0,
        limit: n,
    };
    let page = crate::commands::meta_read!(state, id, None, |c| async {
        let doc = c.document()?;
        doc.find(&req).await
    })?;
    Ok(page.docs)
}

/// Builds the request: picks the tables, renders the context (and samples when allowed),
/// prepares it for the source. Nothing is sent.
pub async fn build_in(env: &Env<'_>, args: &AskArgs) -> DbResult<Built> {
    let state = env.state;
    let cfg = state.store.get(&args.conn_id).await?;
    let kind = cfg.kind;
    if kind == DbKind::Redis {
        return Err(
            DbError::unsupported(trs!(COMMANDS_VERSION_HAS_NO_AI_HELPER)).with_code("AI_REDIS"),
        );
    }
    let p = env.ai.prefs.get();
    let c = env.ai.prefs.conn(&cfg.id);
    let send = prefs::effective_send(&cfg, &c);
    if send == SendLevel::None {
        return Err(DbError::config(trs!(COMMANDS_CONNECTION_SET_DONT_SEND_AI))
            .with_code("AI_SEND_NONE")
            .with_hint(trs!(COMMANDS_CAN_CHANGE_UNDER_AI_ASSISTANT)));
    }
    let source = prefs::source_for(&p, &c)?;
    let database = match &args.database {
        Some(d) if !d.is_empty() => d.clone(),
        _ if kind == DbKind::Sqlite => "main".to_owned(),
        _ => return Err(DbError::config(trs!(COMMANDS_CHOOSE_DATABASE_FIRST))),
    };
    let mut input = masked(kind, &args.input)?;
    let t = &args.input;
    let mut texts = vec![t.sql.as_str(), t.selection.as_str(), t.editor.as_str(), t.question.as_str(), t.plan.as_str()];
    texts.extend(t.history.iter().flat_map(|h| [h.question.as_str(), h.sql.as_str()]));
    not_linked(&env.state.linked, &texts)?;
    // Errors carry data (`Key (email)=(…) already exists`, `invalid input syntax: "…"`). Unless
    // samples may be sent and nothing is marked sensitive, the values in them are hidden.
    if send != SendLevel::Samples || !env.marks.is_empty() {
        input.error = crate::ai::mask::hide_error_values(&input.error, &input.sql);
    }
    let schema = match env.ai.cached_schema(&cfg.id, &database) {
        Some(s) => s,
        None => {
            let s = Arc::new(read_schema(state, env.vrels, &cfg, &database).await?);
            env.ai.cache_schema(&cfg.id, &database, s.clone());
            s
        }
    };
    let notes = env.notes.get(&cfg.id, &database);
    let question = match args.task {
        Task::Generate | Task::Ask => input.question.clone(),
        Task::Notes => input.table.clone(),
        _ => input.sql.clone(),
    };
    let history_sql: String = input
        .history
        .iter()
        .map(|h| h.sql.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    let editor = format!("{}\n{}\n{}", input.editor, input.sql, history_sql);
    let ask = Ask {
        question: &question,
        editor: &editor,
        selection: &input.selection,
    };
    let mut picked = context::pick(&schema, &notes, &ask, p.max_tables as usize);
    if args.task == Task::Overview {
        picked = overview_pick(&schema);
    }
    if args.task == Task::Notes {
        // The table itself first, whatever the scores say.
        if let Some(t) = schema
            .tables
            .iter()
            .find(|t| t.display() == input.table || t.name == input.table)
        {
            let d = t.display();
            if !picked.tables.contains(&d) {
                picked.tables.push(d.clone());
                picked.tables.sort();
            }
            picked
                .reasons
                .insert(d, trs!(COMMANDS_TABLE_WRITE_NOTES).into());
        }
    }
    // Sensitive marks as they apply in this database, with the columns computed from them
    // (generated columns, views, partitions: `agent::derive`), at every level that sends
    // anything: the value meanings of a copy are as sensitive as the column's own. Fail
    // closed: when the copies cannot be worked out, nothing is sent.
    let marks = env.marks.clone();
    let mut schema_now = (*schema).clone();
    let mut samples = Vec::new();
    let mut sens_set = SensitiveSet::new(&marks);
    if kind != DbKind::Mongodb && !marks.is_empty() {
        let conn = state
            .open_dedicated(
                &cfg.id,
                (kind != DbKind::Sqlite).then_some(database.as_str()),
            )
            .await?;
        let r = crate::commands::notes::sensitive_for(
            kind,
            &conn,
            cfg.file_path.as_deref(),
            &database,
            &marks,
        )
        .await;
        let _ = conn.base().close().await;
        sens_set = r.map_err(|e| {
            DbError::config(tr!(
                COMMANDS_CANT_TELL_WHICH_COLUMNS_SENSITIVE,
                message = e.message
            ))
            .with_code("AI_SENSITIVE_UNKNOWN")
        })?;
    }
    // Views over sensitive data are copies too. With no marks only the samples need it (columns
    // whose names look sensitive are left out of samples, and so are views over them).
    let overview_samples =
        args.task == Task::Overview && args.overview_samples && cfg.environment != Environment::Prod;
    let copies = if kind != DbKind::Mongodb
        && (!marks.is_empty() || send == SendLevel::Samples || overview_samples)
    {
        sensitive_views(state, &cfg, &database, &schema_now, &sens_set).await
    } else {
        HashSet::new()
    };
    // MongoDB views are read with the sensitive fields of what they read (agent::mongoviews):
    // the field paths each collection gives, or nothing read at all for a view the AI tools
    // wouldn't read (one that reads a system collection, or moves a sensitive value).
    let mut view_paths: HashMap<String, Vec<String>> = HashMap::new();
    if kind == DbKind::Mongodb {
        let names: Vec<(String, String)> = picked.tables.iter().map(|n| (database.clone(), n.clone())).collect();
        let id = cfg.id.clone();
        // No connection: nothing can be looked up, and nothing is read.
        let cat = crate::commands::meta_read!(state, id, None, |c| async {
            let client = c
                .document()?
                .mongo_client()
                .ok_or_else(|| DbError::internal(trs!(AGENT_NO_MONGODB_CLIENT)))?;
            Ok::<_, DbError>(crate::agent::mongoviews::Catalog::look_up(&client, &names, MONGO_LOOKUP_TIMEOUT).await)
        })
        .unwrap_or_default();
        let fields_of = |d: &str, c: &str| sens_set.fields(Some(d), c);
        let rules = crate::agent::mongoviews::Rules::new(&cat, &fields_of, !marks.is_empty(), MONGO_LOOKUP_TIMEOUT);
        for name in &picked.tables {
            if let Ok(p) = rules.read(&database, name) {
                view_paths.insert(name.clone(), p.all());
            }
        }
    }
    if kind == DbKind::Mongodb {
        for name in &picked.tables {
            let Some(paths) = view_paths.get(name) else { continue };
            if let Some(t) = schema_now.tables.iter_mut().find(|t| &t.name == name) {
                let docs = mongo_docs(state, &cfg, &database, name, 20)
                    .await
                    .unwrap_or_default();
                t.columns = mongo_fields(&docs);
                if send == SendLevel::Samples {
                    // The marked fields, and (like the samples of SQL tables) every field whose
                    // name looks sensitive (`password`, `token`, `phone`…) even if not marked.
                    let mut fields = paths.clone();
                    for c in &t.columns {
                        let leaf = c.name.rsplit('.').next().unwrap_or(&c.name);
                        if crate::agent::access::suggests_sensitive(leaf)
                            && !fields.contains(&c.name)
                        {
                            fields.push(c.name.clone());
                        }
                    }
                    let mut rows = Vec::new();
                    for d in docs.iter().take(2) {
                        if let Ok(mut v) = serde_json::from_str::<serde_json::Value>(d) {
                            crate::agent::sensitive::mask_doc(&mut v, &fields);
                            let text = v.to_string();
                            rows.push(vec![text.chars().take(600).collect()]);
                        }
                    }
                    if !rows.is_empty() {
                        samples.push((
                            name.clone(),
                            vec![trs!(COMMANDS_DOCUMENT).to_string()],
                            rows,
                        ));
                    }
                }
            }
        }
    } else if send == SendLevel::Samples || overview_samples {
        samples = sql_samples(
            state,
            &cfg,
            &database,
            &schema_now,
            &picked,
            &sens_set,
            &copies,
        )
        .await?;
    }
    let mut sensitive = SensitiveCols::new();
    for t in &schema_now.tables {
        for col in &t.columns {
            if sens_set.column(Some(&database), t.schema.as_deref(), &t.name, &col.name)
                || (!marks.is_empty() && copies.contains(&t.display()))
                || (kind == DbKind::Mongodb
                    && sens_set
                        .fields(Some(&database), &t.name)
                        .iter()
                        .chain(view_paths.get(&t.name).into_iter().flatten())
                        .any(|f| f == &col.name))
            {
                sensitive.insert((t.display(), col.name.clone()));
            }
        }
    }
    let mut ctx = context::render(&schema_now, &notes, &picked, &sensitive);
    ctx.push_str(&context::render_samples(&samples));
    let system = prompt::system(Some(kind), schema_now.version.as_deref(), args.task);
    let task = prompt::task_text(Some(kind), args.task, &input);
    let hint = prompt::json_instruction(args.task);
    let prepared = providers::prepare(
        &p,
        source,
        if source == SourceKind::ClaudeCode {
            env.ai.claude()
        } else {
            None
        },
        &providers::Request {
            system: &system,
            context: &ctx,
            task: &task,
            schema: args.task.schema(),
            json_hint: &hint,
        },
    )?;
    Ok(Built {
        prepared,
        picked,
        send,
        sample_tables: samples.len(),
        database,
        kind,
        cfg,
        schema: Arc::new(schema_now),
        sensitive,
    })
}

/// 「这个库是做什么的」: every table, up to [`OVERVIEW_TABLES`] — the biggest and the most
/// referenced first when there are more — rendered by name.
pub const OVERVIEW_TABLES: usize = 300;

fn overview_pick(schema: &DbSchema) -> Picked {
    let mut scored: Vec<(u64, usize, String)> = schema
        .tables
        .iter()
        .map(|t| {
            let d = t.display();
            let refs = schema.links.iter().filter(|l| l.to == d || l.from == d).count();
            (t.rows.unwrap_or(0), refs, d)
        })
        .collect();
    scored.sort_by(|a, b| b.1.cmp(&a.1).then(b.0.cmp(&a.0)).then(a.2.cmp(&b.2)));
    let mut tables: Vec<String> = scored.into_iter().take(OVERVIEW_TABLES).map(|x| x.2).collect();
    tables.sort();
    Picked { tables, reasons: BTreeMap::new() }
}

fn env_of<'a>(app: &'a AppHandle, state: &'a AppState, ai: &'a Ai) -> Env<'a> {
    let notes: &'a Notes = app.state::<Arc<Notes>>().inner().as_ref();
    let vrels: &'a VirtualRelations = app.state::<Arc<VirtualRelations>>().inner().as_ref();
    Env {
        state,
        ai,
        notes,
        vrels,
        marks: Vec::new(),
    }
}

fn marks_of(app: &AppHandle, conn_id: &str) -> Vec<Sensitive> {
    app.try_state::<Arc<Agent>>()
        .map(|a| a.access.get(conn_id).sensitive)
        .unwrap_or_default()
}

/// The request last shown in 预览, so sending after it sends exactly that (samples are read
/// again on every build and the editor may change, so a second build can differ).
struct Previewed {
    id: String,
    /// What it was built from: the arguments, marks and settings.
    key: String,
    at: Instant,
    built: Arc<Built>,
}

static PREVIEWED: std::sync::Mutex<Option<Previewed>> = std::sync::Mutex::new(None);
/// How long a preview stays the one that is sent.
const PREVIEW_FRESH: Duration = Duration::from_secs(10 * 60);

fn build_key(ai: &Ai, args: &AskArgs, marks: &[Sensitive]) -> String {
    format!(
        "{args:?}|{marks:?}|{:?}|{:?}",
        ai.prefs.get(),
        ai.prefs.conn(&args.conn_id)
    )
}

/// Keeps `built` as the previewed request; returns its id.
pub fn remember_preview(ai: &Ai, args: &AskArgs, marks: &[Sensitive], built: Arc<Built>) -> String {
    let id = crate::notes::model::new_id("pv");
    *PREVIEWED.lock().unwrap_or_else(|e| e.into_inner()) = Some(Previewed {
        id: id.clone(),
        key: build_key(ai, args, marks),
        at: Instant::now(),
        built,
    });
    id
}

/// The previewed request `id`, if it was built from the same arguments and settings.
pub fn take_preview(ai: &Ai, id: &str, args: &AskArgs, marks: &[Sensitive]) -> Option<Arc<Built>> {
    let g = PREVIEWED.lock().unwrap_or_else(|e| e.into_inner());
    let p = g.as_ref()?;
    (p.id == id && p.at.elapsed() < PREVIEW_FRESH && p.key == build_key(ai, args, marks))
        .then(|| p.built.clone())
}

#[tauri::command]
pub async fn ai_preview(
    app: AppHandle,
    state: State<'_, AppState>,
    ai: State<'_, Arc<Ai>>,
    args: AskArgs,
) -> DbResult<Preview> {
    let mut env = env_of(&app, &state, &ai);
    env.marks = marks_of(&app, &args.conn_id);
    let built = Arc::new(build_in(&env, &args).await?);
    let mut preview = built.preview();
    preview.id = remember_preview(&ai, &args, &env.marks, built);
    Ok(preview)
}

// ---------------------------------------------------------------------------------------
// Running a request
// ---------------------------------------------------------------------------------------

/// What the window hears while a request runs.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase", tag = "type")]
pub enum AiEvent {
    /// Built; about to send.
    Sending {
        source: SourceKind,
        source_label: &'static str,
        model: String,
        tables: Vec<String>,
    },
    /// The explanation so far.
    Delta { explanation: String },
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AiResult {
    pub answer: Option<Answer>,
    /// 帮我补说明: how many suggestions went to 「待确认的建议」.
    pub proposed: Option<usize>,
    pub refused: Option<String>,
    pub source: SourceKind,
    pub source_label: &'static str,
    pub model: String,
    pub tables: Vec<String>,
    pub usage: Usage,
    pub first_ms: Option<u64>,
    pub total_ms: u64,
    pub log_id: i64,
}

/// Sends a built request and logs it. `on_event` hears the explanation as it arrives.
pub async fn send_in(
    ai: &Ai,
    secrets: &crate::store::secrets::Secrets,
    built: &Built,
    task: Task,
    on_event: &(dyn Fn(AiEvent) + Send + Sync),
) -> DbResult<(AiResult, String)> {
    let started = Instant::now();
    let key = match built.prepared.source {
        SourceKind::Anthropic => secrets.get_password(prefs::ANTHROPIC_SLOT)?,
        SourceKind::OpenAi => secrets.get_password(prefs::OPENAI_SLOT)?,
        _ => None,
    }
    .filter(|k| !k.is_empty());
    on_event(AiEvent::Sending {
        source: built.prepared.source,
        source_label: built.prepared.source.label(),
        model: built.prepared.model.clone(),
        tables: built.picked.tables.clone(),
    });
    let mut last = String::new();
    let mut on_text = |t: &str| {
        if let Some(e) = partial_string(t, "explanation") {
            if e != last {
                last = e.clone();
                on_event(AiEvent::Delta { explanation: e });
            }
        }
    };
    let mut sent = None;
    let result = tokio::time::timeout(
        providers::TOTAL_TIMEOUT,
        built
            .prepared
            .send_with(key.as_deref(), &mut on_text, &mut sent),
    )
    .await
    .unwrap_or_else(|_| {
        Err(DbError::connection(tr!(
            COMMANDS_NO_COMPLETE_ANSWER_WITHIN_SECONDS,
            seconds = providers::TOTAL_TIMEOUT.as_secs()
        ))
        .with_code("AI_TIMEOUT"))
    });
    let total_ms = started.elapsed().as_millis() as u64;
    let secrets_list: Vec<String> = key.iter().cloned().collect();
    let mut entry = Entry {
        at: now_ms(),
        task: task.key().into(),
        source: built.prepared.source.label().into(),
        model: built.prepared.model.clone(),
        conn_id: built.cfg.id.clone(),
        conn_name: built.cfg.name.clone(),
        database: built.database.clone(),
        total_ms,
        ..Default::default()
    };
    // The last attempt as it went out (a part the server refused is not in it).
    let sent = sent.unwrap_or_else(|| built.prepared.preview());
    match result {
        Err(e) => {
            entry.status = "error".into();
            entry.error = Some(e.message.clone());
            let _ = ai.log.add(
                &entry,
                &Content {
                    sent: Some(sent),
                    answer: None,
                },
                &secrets_list,
            );
            let mut e = e;
            e.message = crate::ai::log::scrub(&e.message, &secrets_list);
            e.detail = e.detail.map(|d| crate::ai::log::scrub(&d, &secrets_list));
            Err(e)
        }
        Ok(done) => {
            if let Some(m) = &done.model {
                if built.prepared.source != SourceKind::Anthropic || !m.is_empty() {
                    entry.model = m.clone();
                }
            }
            entry.input_tokens = done.usage.input_tokens;
            entry.output_tokens = done.usage.output_tokens;
            entry.cache_read_tokens = done.usage.cache_read_tokens;
            entry.cache_write_tokens = done.usage.cache_write_tokens;
            entry.first_ms = done.first_ms;
            let answer = if done.refused.is_some() {
                None
            } else {
                parse_answer(&done.text)
            };
            entry.status = if done.refused.is_some() {
                "refused".into()
            } else if task != Task::Notes && !task.is_qa() && answer.is_none() {
                entry.error = Some(trs!(COMMANDS_ANSWERS_FORMAT_WRONG).into());
                "error".into()
            } else {
                "ok".into()
            };
            let log_id = ai
                .log
                .add(
                    &entry,
                    &Content {
                        sent: Some(sent),
                        answer: Some(done.text.clone()),
                    },
                    &secrets_list,
                )
                .unwrap_or(0);
            if task != Task::Notes && !task.is_qa() && done.refused.is_none() && answer.is_none() {
                return Err(
                    DbError::connection(trs!(COMMANDS_AIS_ANSWER_HAS_WRONG_FORMAT_SO))
                        .with_detail(done.text.chars().take(600).collect::<String>())
                        .with_code("AI_BAD_ANSWER")
                        .with_hint(trs!(COMMANDS_TRY_AGAIN_LOCAL_MODEL_TRY)),
                );
            }
            Ok((
                AiResult {
                    answer,
                    proposed: None,
                    refused: done.refused,
                    source: built.prepared.source,
                    source_label: built.prepared.source.label(),
                    model: entry.model.clone(),
                    tables: built.picked.tables.clone(),
                    usage: done.usage,
                    first_ms: done.first_ms,
                    total_ms,
                    log_id,
                },
                done.text,
            ))
        }
    }
}

/// Turns notes the AI suggested into proposals (the owner accepts each in 库的说明). Value
/// meanings of sensitive columns are left out; only columns that exist are kept.
pub fn notes_proposals(
    built: &Built,
    table: &str,
    text: &str,
    client: &str,
    current: &DbNotes,
) -> DbResult<Vec<Proposal>> {
    let v = parse_object(text).ok_or_else(|| {
        DbError::connection(trs!(COMMANDS_AIS_ANSWER_HAS_WRONG_FORMAT)).with_code("AI_BAD_ANSWER")
    })?;
    let a: NotesAnswer = serde_json::from_value(v).map_err(|_| {
        DbError::connection(trs!(COMMANDS_AIS_ANSWER_HAS_WRONG_FORMAT)).with_code("AI_BAD_ANSWER")
    })?;
    let t = built
        .schema
        .tables
        .iter()
        .find(|t| t.display() == table || t.name == table)
        .ok_or_else(|| DbError::config(tr!(COMMANDS_TABLE_TABLE_NOT_FOUND, table)))?;
    let kind = if built.kind == DbKind::Mongodb {
        TargetKind::Collection
    } else {
        TargetKind::Table
    };
    let now = now_ms();
    let reason = a
        .explanation
        .chars()
        .take(proposals::MAX_REASON_CHARS)
        .collect::<String>();
    let mut out = Vec::new();
    let mk = |column: Option<String>, fields: Fields| Proposal {
        id: crate::notes::model::new_id("p"),
        conn_id: built.cfg.id.clone(),
        conn_name: built.cfg.name.clone(),
        database: built.database.clone(),
        client: client.to_owned(),
        created_at: now,
        target: Target {
            kind,
            schema: t.schema.clone(),
            table: t.name.clone(),
            column,
            term: None,
        },
        fields,
        reason: reason.clone(),
    };
    let existing = current.table(t.schema.as_deref(), &t.name);
    if !a.table_text.trim().is_empty()
        && existing.is_none_or(|n| n.text.trim() != a.table_text.trim())
    {
        out.push(mk(
            None,
            Fields {
                text: Some(a.table_text.trim().to_owned()),
                ..Default::default()
            },
        ));
    }
    let cols: HashSet<&str> = t.columns.iter().map(|c| c.name.as_str()).collect();
    for c in a.columns.iter().filter(|c| cols.contains(c.name.as_str())) {
        let sens = built.sensitive.contains(&(t.display(), c.name.clone()));
        let mut f = Fields::default();
        if !c.meaning.trim().is_empty() {
            f.meaning = Some(c.meaning.trim().to_owned());
        }
        if !c.unit.trim().is_empty() {
            f.unit = Some(c.unit.trim().to_owned());
        }
        if !sens && !c.values.is_empty() {
            let mut seen = HashSet::new();
            f.values = Some(
                c.values
                    .iter()
                    .filter(|v| {
                        !v.value.is_empty()
                            && !v.label.trim().is_empty()
                            && seen.insert(v.value.clone())
                    })
                    .take(crate::notes::model::MAX_VALUES)
                    .map(|v| ValueNote {
                        value: v.value.clone(),
                        label: v.label.trim().to_owned(),
                    })
                    .collect(),
            );
        }
        if f.is_empty() {
            continue;
        }
        if let Some(cur) = existing.and_then(|n| n.column(&c.name)) {
            if f.meaning.as_deref().is_none_or(|m| m == cur.meaning)
                && f.unit.as_deref().is_none_or(|u| u == cur.unit)
                && f.values.as_ref().is_none_or(|v| *v == cur.values)
            {
                continue;
            }
        }
        out.push(mk(Some(c.name.clone()), f));
    }
    // Checked on a copy, as agents' proposals are.
    let mut scratch = current.clone();
    out.retain(|p| {
        let mut s = scratch.clone();
        let ok = proposals::apply(&mut s, &p.target, &p.fields, now).is_ok()
            && s.normalize().is_ok()
            && p.size() <= proposals::MAX_ITEM_CHARS;
        if ok {
            scratch = s;
        }
        ok
    });
    Ok(out)
}

#[tauri::command]
pub async fn ai_run(
    app: AppHandle,
    ai: State<'_, Arc<Ai>>,
    request_id: String,
    args: AskArgs,
    preview_id: Option<String>,
    on_event: Channel<AiEvent>,
) -> DbResult<AiResult> {
    let ai = ai.inner().clone();
    let app2 = app.clone();
    let rid = request_id.clone();
    let ai2 = ai.clone();
    // The source this request goes to, for the log if it is cancelled: the connection's own
    // setting (「只用本机或局域网模型」) can differ from the global one.
    let source: Arc<std::sync::Mutex<Option<&'static str>>> = Arc::new(std::sync::Mutex::new(None));
    let source2 = source.clone();
    {
        let p = ai.prefs.get();
        let c = ai.prefs.conn(&args.conn_id);
        *source.lock().unwrap_or_else(|e| e.into_inner()) =
            prefs::source_for(&p, &c).ok().map(|s| s.label());
    }
    // Registered before it starts, so a 取消 that comes at once is not missed.
    let (go_tx, go_rx) = tokio::sync::oneshot::channel::<()>();
    let task = crate::i18n::spawn(async move {
        let _ = go_rx.await;
        let state = app2.state::<AppState>();
        let mut env = env_of(&app2, &state, &ai2);
        env.marks = marks_of(&app2, &args.conn_id);
        let built = match preview_id
            .as_deref()
            .and_then(|id| take_preview(&ai2, id, &args, &env.marks))
        {
            Some(b) => b,
            None => Arc::new(build_in(&env, &args).await?),
        };
        *source2.lock().unwrap_or_else(|e| e.into_inner()) = Some(built.prepared.source.label());
        let emit = move |e: AiEvent| {
            let _ = on_event.send(e);
        };
        let (mut result, text) = send_in(&ai2, &state.secrets, &built, args.task, &emit).await?;
        if args.task == Task::Notes && result.refused.is_none() {
            let notes = app2.state::<Arc<Notes>>().inner().clone();
            let current = notes.get(&built.cfg.id, &built.database);
            let client = tr!(COMMANDS_DB_CLIENT_AI_SOURCE, source = built.prepared.source.label());
            let list = notes_proposals(&built, &args.input.table, &text, &client, &current)?;
            let n = list.len();
            if n > 0 {
                let notes2 = notes.clone();
                crate::i18n::spawn_blocking(move || notes2.add_proposals(list))
                    .await
                    .map_err(|e| DbError::internal(e.to_string()))??;
                let _ = app2.emit(
                    crate::commands::notes::EVENT_PROPOSALS,
                    json!({"connId": built.cfg.id, "database": built.database, "added": n}),
                );
            }
            result.proposed = Some(n);
        }
        Ok::<_, DbError>(result)
    });
    ai.track(&rid, task.abort_handle());
    let _ = go_tx.send(());
    let out = task.await;
    ai.untrack(&rid);
    match out {
        Ok(r) => r,
        Err(e) if e.is_cancelled() => {
            let _ = ai.log.add(
                &Entry {
                    at: now_ms(),
                    task: "cancelled".into(),
                    source: source
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .unwrap_or("")
                        .into(),
                    status: "cancelled".into(),
                    ..Default::default()
                },
                &Content::default(),
                &[],
            );
            Err(
                DbError::new(crate::error::ErrorKind::Query, trs!(COMMANDS_CANCELED))
                    .with_code("AI_CANCELLED"),
            )
        }
        Err(e) => Err(DbError::internal(tr!(COMMANDS_AI_REQUEST_ERROR_E, e))),
    }
}

#[tauri::command]
pub async fn ai_cancel(ai: State<'_, Arc<Ai>>, request_id: String) -> DbResult<bool> {
    Ok(ai.cancel(&request_id))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mongo_field_paths() {
        let docs = vec![
            r#"{"_id":{"$oid":"64b7f0c2a1b2c3d4e5f60718"},"name":"a","addr":{"city":"x","geo":{"lat":1}},"at":{"$date":"2024-01-01T00:00:00Z"},"tags":["a"]}"#.to_string(),
            r#"{"_id":{"$oid":"64b7f0c2a1b2c3d4e5f60719"},"qty":{"$numberLong":"3"}}"#.to_string(),
        ];
        let f = mongo_fields(&docs);
        let get = |n: &str| f.iter().find(|c| c.name == n).map(|c| c.data_type.clone());
        assert_eq!(get("_id").as_deref(), Some("ObjectId"));
        assert_eq!(get("addr.city").as_deref(), Some("string"));
        assert_eq!(get("addr.geo.lat").as_deref(), Some("number"));
        assert_eq!(get("at").as_deref(), Some("date"));
        assert_eq!(get("qty").as_deref(), Some("int"));
        assert_eq!(get("tags").as_deref(), Some("array"));
        assert!(get("_id.$oid").is_none());
    }

    #[test]
    fn inputs_are_masked() {
        // 1.17.0: all or nothing. Any field that may hold a password stops the request.
        let base = TaskInput { sql: "SELECT 1".into(), editor: "select 1".into(), ..Default::default() };
        let holds = |t: TaskInput, kind: DbKind| matches!(masked(kind, &t), Err(e) if e.code.as_deref() == Some("AI_HOLDS_PASSWORD"));
        assert!(holds(TaskInput { sql: "ALTER USER bob PASSWORD 'hunter2secret'".into(), ..base.clone() }, DbKind::Postgres));
        assert!(holds(TaskInput { editor: "CREATE USER bob WITH PASSWORD 'hunter2secret';\nselect 1".into(), ..base.clone() }, DbKind::Postgres));
        assert!(holds(TaskInput { selection: "-- password: hunter2secret".into(), ..base.clone() }, DbKind::Postgres));
        assert!(holds(TaskInput { question: "why does password = Hq7zXv fail".into(), ..base.clone() }, DbKind::Postgres));
        assert!(holds(TaskInput { history: vec![prompt::Turn { question: "q".into(), sql: "AUTH hunter2secret".into(), assumptions: vec![] }], ..base.clone() }, DbKind::Redis));
        // Commented out (1.15.2), and forms an earlier rule hid at the wrong place.
        for (kind, sql) in [
            (DbKind::Mysql, "select 1;\n-- CREATE USER bob\n--   IDENTIFIED BY 'hunter3secret'"),
            (DbKind::Mysql, "/*!50706 CREATE USER a IDENTIFIED BY 'hunter3secret' */ SELEC 1"),
            (DbKind::Mongodb, r#"db.u.updateOne({}, {$set: {"smtp.password": "Hq7zXv"}})"#),
            (DbKind::Mysql, "UPDATE cfg SET v = JSON_SET(v, '$.smtp.password', 'Hq7zXv')"),
            (DbKind::Postgres, "DO $$ BEGIN EXECUTE 'ALTER ROLE app PASSWORD ' || quote_literal('Hq7zXv'); END $$;"),
            (DbKind::Mysql, "-- pwd=Hq7z,Xv91\nSELECT 1"),
        ] {
            assert!(holds(TaskInput { sql: sql.into(), ..base.clone() }, kind), "{sql}");
        }
        // Nothing that may be one: sent exactly as typed; the server's message isn't read by the
        // password rules (its own words aren't one), connection strings in it are hidden.
        let t = TaskInput {
            sql: "SELECT password_hash FROM users WHERE id = $1".into(),
            error: "password authentication failed for user \"app\" (postgres://app:hunter2@db/x)".into(),
            ..base.clone()
        };
        let m = masked(DbKind::Postgres, &t).unwrap();
        assert_eq!(m.sql, t.sql);
        assert!(m.error.starts_with("password authentication failed for user \"app\""), "{}", m.error);
        assert!(!m.error.contains("hunter2"), "{}", m.error);
    }
}
