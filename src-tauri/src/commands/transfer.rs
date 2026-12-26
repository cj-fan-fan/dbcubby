//! Import / export / dump / SQL file jobs (`transfer/`), copy as, and "show in Finder".
//!
//! A job runs on a connection of its own (so a long export never blocks the tab, and a tab's
//! uncommitted changes are not part of it) and reports through events:
//! - `transfer://progress` — [`Progress`], a few times a second;
//! - `transfer://ask` — [`Question`]: a statement of a SQL file failed (answer with
//!   `transfer_answer`);
//! - `transfer://done` — [`Done`].

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter, Manager, State};
use tokio::sync::oneshot;

use crate::drivers::{AnyConnection, DbKind};
use crate::error::{DbError, DbResult};
use crate::state::{AppState, By};
use crate::transfer::copy::{self, CopyRequest, CopyResult};
use crate::transfer::dump::{self, DumpRequest};
use crate::transfer::export::{self, Output, Source};
use crate::transfer::import::{self, ImportRequest};
use crate::transfer::infer::{self, DateFormat};
use crate::transfer::job::{self, About, Decision, Job, Jobs, Progress, Question, Running, Sink, Summary};
use crate::transfer::mongo::{self, MongoExport, MongoImport};
use crate::transfer::redis::{
    self as redis_file, FileInfo as RedisFileInfo, RedisExport, RedisImport,
};
use crate::transfer::source::{self, FileSpec, Preview};
use crate::transfer::sqlfile::{self, SqlFileRequest};

/// A finished job.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Done {
    pub job_id: String,
    pub ok: bool,
    pub cancelled: bool,
    pub summary: Option<Summary>,
    pub error: Option<DbError>,
}

struct EventSink(AppHandle);

impl Sink for EventSink {
    fn progress(&self, p: &Progress) {
        let _ = self.0.emit("transfer://progress", p);
    }
    fn ask(&self, q: Question, answer: oneshot::Sender<Decision>) {
        self.0.state::<Jobs>().wait_answer(&q.job_id, answer);
        let _ = self.0.emit("transfer://ask", q);
    }
}

/// Starts `f` as a job and returns its id at once. `about`: what is said about it when the page
/// that started it is gone.
pub(crate) fn spawn<F, Fut>(app: &AppHandle, about: About, f: F) -> String
where
    F: FnOnce(Arc<Job>) -> Fut + Send + 'static,
    Fut: Future<Output = DbResult<Summary>> + Send + 'static,
{
    let id = uuid::Uuid::new_v4().to_string();
    let job = Job::new(id.clone(), Arc::new(EventSink(app.clone())));
    app.state::<Jobs>().insert(job.clone(), about);
    let app = app.clone();
    let out = id.clone();
    tauri::async_runtime::spawn(async move {
        let r = f(job.clone()).await;
        let cancelled = job.is_cancelled() || r.as_ref().err().is_some_and(job::is_cancel);
        let done = match r {
            Ok(summary) => Done {
                job_id: id.clone(),
                ok: true,
                cancelled: false,
                summary: Some(summary),
                error: None,
            },
            Err(e) => Done {
                job_id: id.clone(),
                ok: false,
                cancelled,
                summary: None,
                // Stopped: only what the stop has to say (a SQL file: the hint of the statement
                // stopped half way, the notes on its backups).
                error: (!cancelled || job::is_cancel(&e) && (e.hint.is_some() || e.data.is_some())).then_some(e),
            },
        };
        // The last progress first, so the panel shows final numbers.
        job.update(true, |_| {});
        app.state::<Jobs>().remove(&id);
        let _ = app.emit("transfer://done", done);
    });
    out
}

/// Opens a connection of the job's own, to read; closed when the job ends. What writes opens it
/// with the settings it was judged by ([`AppState::open_saved`]).
pub(crate) async fn open(
    state: &AppState,
    conn_id: &str,
    database: Option<&str>,
) -> DbResult<(AnyConnection, DbKind)> {
    let cfg = state.store.get(conn_id).await?;
    let conn = state.open_dedicated(conn_id, database).await?;
    Ok((conn, cfg.kind))
}

/// [`open`] for running a statement again whose result was read at `from`: not when the connection
/// leads elsewhere by now (the statement may do more than read).
pub async fn open_at(
    state: &AppState,
    conn_id: &str,
    database: Option<&str>,
    from: Option<&crate::place::Seen>,
) -> DbResult<(AnyConnection, DbKind)> {
    if from.is_none() {
        return open(state, conn_id, database).await;
    }
    let saved = state.saved_at(conn_id, from).await?;
    Ok((state.open_saved(&saved, database).await?, saved.0.kind))
}

pub(crate) async fn close(conn: AnyConnection) {
    let _ = conn.base().close().await;
}

#[tauri::command]
pub async fn export_start(
    app: AppHandle,
    state: State<'_, AppState>,
    conn_id: String,
    database: Option<String>,
    source: Source,
    output: Output,
    from: Option<crate::place::Seen>,
) -> DbResult<String> {
    let (conn, kind) = open_at(&state, &conn_id, database.as_deref(), from.as_ref()).await?;
    let rel = conn.relational()?.clone();
    Ok(spawn(&app, About::writes(&output.path), move |job| async move {
        let r = export::run(rel, kind, &source, &output, &job).await;
        close(conn).await;
        r
    }))
}

#[tauri::command]
pub async fn mongo_export_start(
    app: AppHandle,
    state: State<'_, AppState>,
    conn_id: String,
    request: MongoExport,
    from: Option<crate::place::Seen>,
) -> DbResult<String> {
    let (conn, _) = open_at(&state, &conn_id, None, from.as_ref()).await?;
    let client = conn
        .document()?
        .mongo_client()
        .ok_or_else(|| DbError::unsupported(trs!(COMMANDS_NOT_MONGODB_CONNECTION)))?;
    Ok(spawn(&app, About::writes(&request.path), move |job| async move {
        let r = mongo::export(client, &request, &job).await;
        close(conn).await;
        r
    }))
}

#[tauri::command]
pub async fn dump_start(
    app: AppHandle,
    state: State<'_, AppState>,
    conn_id: String,
    request: DumpRequest,
) -> DbResult<String> {
    let (conn, kind) = open(&state, &conn_id, Some(&request.database)).await?;
    let rel = conn.relational()?.clone();
    Ok(spawn(&app, About::writes(&request.path), move |job| async move {
        let r = dump::run(rel, kind, &request, &job).await;
        close(conn).await;
        r
    }))
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PreviewOut {
    #[serde(flatten)]
    pub preview: Preview,
    /// Column types for a new table in the target's dialect, from the inference.
    pub type_names: Vec<String>,
    /// JSON / JSON Lines into MongoDB: the documents as the import reads them (1.17.0).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub docs: Option<crate::transfer::mongo::DocPreview>,
}

#[tauri::command]
pub async fn import_preview(
    spec: FileSpec,
    date_format: Option<DateFormat>,
    guess: bool,
    dialect: Option<DbKind>,
) -> DbResult<PreviewOut> {
    crate::i18n::spawn_blocking(move || {
        let mut preview = source::preview(spec, date_format.unwrap_or_default(), guess)?;
        let type_names = match dialect {
            Some(d @ (DbKind::Postgres | DbKind::Mysql | DbKind::Sqlite)) => preview
                .columns
                .iter()
                .map(|c| infer::type_name_for(d, c.inferred, preview.sampled_all))
                .collect(),
            _ => Vec::new(),
        };
        let json = matches!(preview.spec.format, source::FileFormat::Json | source::FileFormat::Jsonl);
        let docs = match dialect {
            Some(DbKind::Mongodb) if json => {
                match crate::transfer::mongo::preview_documents(&preview.spec, source::PREVIEW_ROWS, 1000) {
                    Ok(d) => Some(d),
                    // The import stops at the same document: say so now.
                    Err(e) => {
                        preview.warnings.push(e.message);
                        None
                    }
                }
            }
            _ => None,
        };
        Ok(PreviewOut {
            preview,
            type_names,
            docs,
        })
    })
    .await?
}

#[tauri::command]
pub async fn import_start(
    app: AppHandle,
    state: State<'_, AppState>,
    conn_id: String,
    database: Option<String>,
    request: ImportRequest,
    backup: Option<crate::backup::before::Choice>,
    from: crate::place::Seen,
) -> DbResult<String> {
    let (conn, kind) = import_ready(&state, &conn_id, database.as_deref(), &request, backup.unwrap_or_default(), Some(&from)).await?;
    let rel = conn.relational()?.clone();
    Ok(spawn(&app, About::reads(&request.file.path), move |job| async move {
        let r = import::run(rel, kind, &request, &job).await;
        close(conn).await;
        r
    }))
}

/// The backup an import needs first and the connection it then writes through, both from the
/// same settings.
pub async fn import_ready(
    state: &AppState,
    conn_id: &str,
    database: Option<&str>,
    request: &ImportRequest,
    backup: crate::backup::before::Choice,
    from: Option<&crate::place::Seen>,
) -> DbResult<(AnyConnection, DbKind)> {
    let saved = state.saved_at(conn_id, from).await?;
    let kind = saved.0.kind;
    // Noted for the outside-changes check (a new table included).
    super::backup::own(state, conn_id, database, Some(vec![request.target.name.clone()]));
    // Overwriting an existing table ("delete all rows first", or updating rows with the same
    // key): it is backed up first (1.12.0); a failed backup stops the import.
    if request.create.is_none() && matches!(request.mode, import::Mode::Truncate | import::Mode::Upsert) {
        let target = crate::backup::scope::Target {
            schema: (kind == DbKind::Postgres).then(|| request.target.schema.clone().unwrap_or_else(|| "public".into())),
            name: request.target.name.clone(),
            effect: crate::backup::scope::Effect::Data,
            inserted: false,
        };
        let db = database.map(str::to_owned).filter(|d| !d.is_empty()).or_else(|| Some(request.target.database.clone()).filter(|d| !d.is_empty()));
        super::backup::before_tables(state, By::Saved(&saved), db.as_deref(), crate::backup::model::Op::Import, vec![target], backup)
            .await?;
    }
    Ok((state.open_saved(&saved, database).await?, kind))
}

#[tauri::command]
pub async fn mongo_import_start(
    app: AppHandle,
    state: State<'_, AppState>,
    conn_id: String,
    request: MongoImport,
    backup: Option<crate::backup::before::Choice>,
    from: crate::place::Seen,
) -> DbResult<String> {
    let conn = mongo_import_ready(&state, &conn_id, &request, backup.unwrap_or_default(), Some(&from)).await?;
    let client = conn
        .document()?
        .mongo_client()
        .ok_or_else(|| DbError::unsupported(trs!(COMMANDS_NOT_MONGODB_CONNECTION)))?;
    Ok(spawn(&app, About::reads(&request.file.path), move |job| async move {
        let r = mongo::import(client, &request, &job).await;
        close(conn).await;
        r
    }))
}

/// [`import_ready`] for a collection.
pub async fn mongo_import_ready(
    state: &AppState,
    conn_id: &str,
    request: &MongoImport,
    backup: crate::backup::before::Choice,
    from: Option<&crate::place::Seen>,
) -> DbResult<AnyConnection> {
    let saved = state.saved_at(conn_id, from).await?;
    // Emptying or updating an existing collection: backed up first.
    if matches!(request.mode, import::Mode::Truncate | import::Mode::Upsert) {
        super::backup::backup_colls(
            state,
            By::Saved(&saved),
            &request.database,
            Some(vec![request.collection.clone()]),
            crate::backup::model::Op::Import,
            None,
            backup,
        )
        .await?;
    } else {
        super::backup::own(state, conn_id, Some(&request.database), Some(vec![request.collection.clone()]));
    }
    state.open_saved(&saved, None).await
}

/// Exports Redis keys (chosen ones or a pattern) to a `.jsonl` file.
#[tauri::command]
pub async fn redis_export_start(
    app: AppHandle,
    state: State<'_, AppState>,
    conn_id: String,
    request: RedisExport,
) -> DbResult<String> {
    let cfg = state.store.get(&conn_id).await?;
    let (conn, _) = open(&state, &conn_id, None).await?;
    let kv = conn.key_value()?.clone();
    let version = conn.base().server_version().await.unwrap_or_default();
    let source = format!("{} · {version}", cfg.name);
    Ok(spawn(&app, About::writes(&request.path), move |job| async move {
        let r = redis_file::export(kv, source, &request, &job).await;
        close(conn).await;
        r
    }))
}

/// Header and key count of a Redis export file, for the import dialog.
#[tauri::command]
pub async fn redis_import_inspect(path: String) -> DbResult<RedisFileInfo> {
    crate::i18n::spawn_blocking(move || redis_file::inspect(&path)).await?
}

/// Imports a Redis export file.
#[tauri::command]
pub async fn redis_import_start(
    app: AppHandle,
    state: State<'_, AppState>,
    conn_id: String,
    request: RedisImport,
    backup: Option<crate::backup::before::Choice>,
    from: crate::place::Seen,
) -> DbResult<String> {
    let saved = state.saved_at(&conn_id, Some(&from)).await?;
    let conn = state.open_saved(&saved, None).await?;
    let kv = conn.key_value()?.clone();
    // Replacing keys that exist: the database is backed up first (keys the import leaves gone
    // name that backup).
    let mut before = None;
    if request.conflict == crate::transfer::redis::Conflict::Replace {
        match super::backup::before_redis(
            &state,
            &saved.0,
            &kv,
            request.db,
            None,
            false,
            crate::backup::model::Op::Import,
            None,
            backup.unwrap_or_default(),
        )
        .await
        {
            Ok(entry) => before = entry,
            Err(e) => {
                close(conn).await;
                return Err(e);
            }
        }
    } else {
        super::backup::own(&state, &conn_id, None, Some(vec![format!("db{}", request.db)]));
    }
    Ok(spawn(&app, About::reads(&request.path), move |job| async move {
        let r = redis_file::import_after(kv, &request, before.as_ref(), &job).await;
        close(conn).await;
        r
    }))
}

#[tauri::command]
pub async fn sql_file_start(
    app: AppHandle,
    state: State<'_, AppState>,
    conn_id: String,
    database: Option<String>,
    mut request: SqlFileRequest,
    backup: Option<crate::backup::before::Choice>,
    from: crate::place::Seen,
) -> DbResult<String> {
    request.ask_encoding = true;
    let saved = state.saved_at(&conn_id, Some(&from)).await?;
    let kind = saved.0.kind;
    let conn = state.open_saved(&saved, database.as_deref()).await?;
    let rel = conn.relational()?.clone();
    let handle = app.clone();
    Ok(spawn(&app, About::reads(&request.path), move |job| async move {
        // The backup before changes: each table once per run.
        let st = handle.state::<AppState>();
        let file = std::path::Path::new(&request.path).file_name().map(|f| f.to_string_lossy().into_owned()).unwrap_or_default();
        let hook = super::backup::FileHook::new(&st, saved, rel.clone(), database, backup.unwrap_or_default(), file, Some(job.clone()), true, false);
        let r = sqlfile::run_hooked(rel, kind, &request, &job, Some(&hook)).await;
        close(conn).await;
        r
    }))
}

#[tauri::command]
pub fn transfer_cancel(jobs: State<'_, Jobs>, job_id: String) -> bool {
    jobs.cancel(&job_id)
}

/// The jobs running now, whichever page started them (it may have been loaded again since).
#[tauri::command]
pub fn transfer_running(jobs: State<'_, Jobs>) -> Vec<Running> {
    jobs.list()
}

/// How long [`transfer_stop_all`] waits for the jobs to roll back and remove their files.
const STOP_WAIT: Duration = Duration::from_secs(10);

/// Before quitting: stops every job and waits until each has cleaned up after itself. Returns
/// those that have not after [`STOP_WAIT`]: an unfinished file of theirs stays.
#[tauri::command]
pub async fn transfer_stop_all(jobs: State<'_, Jobs>) -> DbResult<Vec<Running>> {
    Ok(jobs.stop_all(STOP_WAIT).await)
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Answer {
    pub job_id: String,
    pub decision: Decision,
}

#[tauri::command]
pub fn transfer_answer(jobs: State<'_, Jobs>, answer: Answer) -> bool {
    jobs.answer(&answer.job_id, answer.decision)
}

#[tauri::command]
pub fn transfer_copy(request: CopyRequest) -> DbResult<CopyResult> {
    copy::format(&request)
}

/// Selects the file in Finder / Explorer.
#[tauri::command]
pub fn reveal_in_finder(path: String) -> DbResult<()> {
    if !std::path::Path::new(&path).exists() {
        return Err(DbError::query(tr!(COMMANDS_FILE_DOESNT_EXIST_PATH, path)));
    }
    crate::platform::reveal(std::path::Path::new(&path)).map_err(|e| DbError::internal(tr!(COMMANDS_CANT_SHOW_FINDER_E, e)))
}
