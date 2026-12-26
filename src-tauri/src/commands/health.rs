//! The database health check (1.13.0): start, stop, results, ignore, fix statements.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use serde::Serialize;
use tauri::{AppHandle, Emitter, Manager, State};

use crate::drivers::DbKind;
use crate::error::{DbError, DbResult};
use crate::health::fix::{self, FixPlan};
use crate::health::model::{Finding, HealthFile, HealthStore, Ignored, Run, Target};
use crate::health::{self, ProjectCtx};
use crate::state::AppState;
use crate::store::config::Environment;
use crate::store::projects::Projects;

/// Progress and the end of a run.
pub const EVENT_HEALTH: &str = "health-progress";

/// Running checks: connection → (job, stop flag).
#[derive(Default)]
pub struct HealthJobs(Mutex<HashMap<String, (String, Arc<AtomicBool>)>>);

/// The project folder a connection was created from (1.11.0), if it is remembered.
pub fn project_of(projects: &Projects, conn_id: &str) -> Option<ProjectCtx> {
    for p in projects.list() {
        if let Some(l) = p.links.iter().find(|l| l.conn_id == conn_id) {
            let root = PathBuf::from(&p.path);
            let file = l.source_key.split(':').next().unwrap_or_default().to_ascii_lowercase();
            let production = l.judged == Some(Environment::Prod) || file.contains("production") || file.ends_with(".prod");
            let migrations = if root.is_dir() { health::project::migration_tools(&root) } else { Vec::new() };
            return Some(ProjectCtx { root, source: l.source_key.clone(), production, migrations });
        }
    }
    None
}

/// Runs a whole check (without Tauri: the integration tests call this).
pub async fn run_in(
    state: &AppState,
    project: Option<ProjectCtx>,
    conn_id: &str,
    database: Option<String>,
    cancel: &AtomicBool,
    progress: &(dyn Fn(health::Progress) + Send + Sync),
) -> DbResult<Run> {
    let cfg = state.store.get(conn_id).await?;
    let database = database.filter(|d| !d.is_empty()).or_else(|| cfg.database.clone()).unwrap_or_default();
    let database = match cfg.kind {
        DbKind::Postgres if database.is_empty() => "postgres".to_owned(),
        DbKind::Redis | DbKind::Sqlite => String::new(),
        _ => database,
    };
    let then = cfg.clone();
    let ctx = health::prepare(state, cfg, database, project).await;
    let mut run = health::run(state, ctx, cancel, progress).await;
    // Pointed elsewhere on the way: the findings may be of both.
    run.place = state.still(&then).await.is_ok().then(|| crate::place::of(&then));
    Ok(run)
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HealthView {
    pub file: HealthFile,
    /// The job running on this connection, if any.
    pub running: Option<String>,
    /// The connection was created from a project folder.
    pub project: bool,
}

#[tauri::command]
pub async fn health_load(
    store: State<'_, Arc<HealthStore>>,
    jobs: State<'_, HealthJobs>,
    projects: State<'_, Projects>,
    conn_id: String,
) -> DbResult<HealthView> {
    let s = store.inner().clone();
    let id = conn_id.clone();
    let file = crate::i18n::spawn_blocking(move || s.load(&id)).await??;
    let running = jobs.0.lock().unwrap_or_else(|e| e.into_inner()).get(&conn_id).map(|j| j.0.clone());
    let project = projects.list().iter().any(|p| p.links.iter().any(|l| l.conn_id == conn_id));
    Ok(HealthView { file, running, project })
}

#[tauri::command]
pub async fn health_start(
    app: AppHandle,
    jobs: State<'_, HealthJobs>,
    conn_id: String,
    database: Option<String>,
) -> DbResult<String> {
    let job = uuid::Uuid::new_v4().to_string();
    let cancel = Arc::new(AtomicBool::new(false));
    {
        let mut map = jobs.0.lock().unwrap_or_else(|e| e.into_inner());
        if map.contains_key(&conn_id) {
            return Err(DbError::config(trs!(HEALTH_ALREADY_RUNNING)));
        }
        map.insert(conn_id.clone(), (job.clone(), cancel.clone()));
    }
    let app2 = app.clone();
    let job2 = job.clone();
    crate::i18n::spawn(async move {
        let state = app2.state::<AppState>();
        let project = project_of(&app2.state::<Projects>(), &conn_id);
        let emit_app = app2.clone();
        let (j, c) = (job2.clone(), conn_id.clone());
        let progress = move |p: health::Progress| {
            let _ = emit_app.emit(EVENT_HEALTH, serde_json::json!({"job": j, "connId": c, "progress": p}));
        };
        let r = run_in(&state, project, &conn_id, database, &cancel, &progress).await;
        let store = app2.state::<Arc<HealthStore>>().inner().clone();
        let payload = match r {
            Ok(run) => {
                let id = conn_id.clone();
                let run2 = run.clone();
                let saved = crate::i18n::spawn_blocking(move || store.update(&id, |f| f.record(run2))).await;
                let file = match saved {
                    Ok(Ok(())) => None,
                    Ok(Err(e)) => Some(e),
                    Err(e) => Some(DbError::from(e)),
                };
                serde_json::json!({"job": job2, "connId": conn_id, "finished": true, "run": run, "saveError": file})
            }
            Err(e) => serde_json::json!({"job": job2, "connId": conn_id, "finished": true, "error": e}),
        };
        app2.state::<HealthJobs>().0.lock().unwrap_or_else(|e| e.into_inner()).remove(&conn_id);
        let _ = app2.emit(EVENT_HEALTH, payload);
    });
    Ok(job)
}

#[tauri::command]
pub async fn health_cancel(jobs: State<'_, HealthJobs>, conn_id: String) -> DbResult<()> {
    if let Some((_, c)) = jobs.0.lock().unwrap_or_else(|e| e.into_inner()).get(&conn_id) {
        c.store(true, Ordering::SeqCst);
    }
    Ok(())
}

/// Marks a finding "I know, ignore it" (or shows it again).
#[tauri::command]
pub async fn health_ignore(
    store: State<'_, Arc<HealthStore>>,
    conn_id: String,
    check: String,
    target: Target,
    ignore: bool,
) -> DbResult<HealthFile> {
    let s = store.inner().clone();
    crate::i18n::spawn_blocking(move || {
        s.update(&conn_id, |f| {
            f.ignored.retain(|i| !(i.check == check && i.target == target));
            if ignore {
                f.ignored.push(Ignored { check, target, at: crate::schedule::engine::now_ms() });
            }
            f.clone()
        })
    })
    .await?
}

/// The fix statement(s) of a finding, to preview; `None` when SQL can't fix it.
#[tauri::command]
pub async fn health_fix(
    state: State<'_, AppState>,
    store: State<'_, Arc<HealthStore>>,
    conn_id: String,
    finding: Finding,
) -> DbResult<Option<FixPlan>> {
    let cfg = state.store.get(&conn_id).await?;
    // The finding must be one of the stored run's (the window can't make up statements).
    let s = store.inner().clone();
    let id = conn_id.clone();
    let file = crate::i18n::spawn_blocking(move || s.load(&id)).await??;
    let known = file.last.as_ref().is_some_and(|r| r.findings.iter().any(|f| f.check == finding.check && f.target == finding.target));
    if !known {
        return Err(DbError::config(trs!(HEALTH_FIX_NOT_AVAILABLE)));
    }
    let stored = file
        .last
        .as_ref()
        .and_then(|r| r.findings.iter().find(|f| f.check == finding.check && f.target == finding.target).cloned())
        .unwrap_or(finding);
    let pooled = crate::project::providers::transaction_pooled(cfg.kind, cfg.host.as_deref(), cfg.port, cfg.transaction_pool);
    let version = file.last.as_ref().and_then(|r| r.version_num).unwrap_or(0);
    Ok(fix::plan(cfg.kind, &stored, version, pooled))
}
