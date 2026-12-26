//! Scheduled tasks (`schedule/`): the panel's commands and the app side of the scheduler
//! (running a task, events, notifications).
//!
//! Events: `schedule://changed` (tasks, states or running runs changed; the UI reloads),
//! `schedule://progress` ([`Progress`] with `jobId` = task id), `schedule://missed` (runs
//! missed while closed / asleep, to ask about), `schedule://failed` (a run failed; shown in
//! the window too, and as a notification when that is on).

use std::path::Path;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter, Manager, State};

use crate::drivers::DbKind;
use crate::error::{DbError, DbResult};
use crate::schedule::engine::{
    now_ms, Host, Missed, MissedPolicy, RunFuture, RunningInfo, Scheduler,
};
use crate::schedule::files::{self, Output};
use crate::schedule::model::{Action, RunRecord, ScriptSource, Task};
use crate::schedule::plan::Schedule;
use crate::schedule::run::{self, RunCtx};
use crate::schedule::time::{local_parts, LocalTz};
use crate::state::AppState;
use crate::store::config::Environment;
use crate::transfer::export;
use crate::transfer::job::{Job, Progress};

pub type SchedulerState = Arc<Scheduler>;

/// The app around the scheduler.
pub struct AppHost(pub AppHandle);

impl Host for AppHost {
    fn run(&self, task: Task, outputs: Vec<Output>, started: i64, job: Arc<Job>) -> RunFuture {
        let app = self.0.clone();
        Box::pin(async move {
            let state = app.state::<AppState>();
            let tz = LocalTz::current();
            let temp_dir = app
                .path()
                .temp_dir()
                .unwrap_or_else(|_| std::env::temp_dir())
                .join(if cfg!(debug_assertions) {
                    "db-client-schedule.dev"
                } else {
                    "db-client-schedule"
                });
            let ctx = RunCtx {
                task: &task,
                outputs: &outputs,
                started,
                tz: &tz,
                job,
                temp_dir,
            };
            run::execute(&state, &ctx).await
        })
    }

    fn held(&self) -> bool {
        self.0.state::<AppState>().folder.held()
    }

    fn changed(&self) {
        let _ = self.0.emit("schedule://changed", ());
    }

    fn progress(&self, p: &Progress) {
        let _ = self.0.emit("schedule://progress", p);
    }

    fn missed(&self, list: &[Missed]) {
        let _ = self.0.emit("schedule://missed", list);
    }

    fn failed(&self, task: &Task, record: &RunRecord) {
        let message = record
            .error
            .as_ref()
            .map(|e| e.message.clone())
            .unwrap_or_default();
        let _ = self.0.emit(
            "schedule://failed",
            serde_json::json!({ "taskId": task.id, "name": task.name, "message": message }),
        );
        let notify = self.0.state::<AppState>().settings.get().schedule_notify;
        if notify {
            crate::platform::notify(
                &tr!(COMMANDS_SCHEDULED_TASK_FAILED_NAME, name = task.name),
                &message,
            );
        }
    }

    fn policy(&self) -> MissedPolicy {
        self.0.state::<AppState>().settings.get().schedule_missed
    }
}

/// A task as the panel lists it.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskView {
    #[serde(flatten)]
    pub task: Task,
    /// Unix seconds.
    pub next_run: Option<i64>,
    pub last: Option<RunRecord>,
    pub running: bool,
    pub conn_name: Option<String>,
    pub kind: Option<DbKind>,
    pub prod: bool,
    /// Why it cannot run as it is (connection gone, no saved password, folder missing…).
    pub problems: Vec<String>,
    /// Production script that changed since it was confirmed.
    pub needs_confirm: bool,
}

async fn view(
    state: &AppState,
    task: Task,
    last: Option<RunRecord>,
    running: bool,
    now: i64,
) -> TaskView {
    let tz = LocalTz::current();
    let cfg = state.store.get(&task.conn_id).await.ok();
    let mut problems = Vec::new();
    let mut needs_confirm = false;
    match &cfg {
        None => problems.push(trs!(COMMANDS_CONNECTION_WAS_DELETED).to_owned()),
        Some(c) => {
            if let Err(e) = run::schedulable(c) {
                problems.push(e);
            }
            if let Action::Script { source, .. } = &task.action {
                match run::script_text(state, source) {
                    Ok((_, h)) => needs_confirm = run::check_confirmed(c, &task, &h).is_err(),
                    Err(e) => problems.push(e.message),
                }
            }
        }
    }
    if let Some(o) = &task.output {
        if !Path::new(&o.dir).is_dir() {
            problems.push(tr!(COMMANDS_OUTPUT_FOLDER_DOESNT_EXIST_DIR, dir = o.dir));
        }
    }
    TaskView {
        next_run: task
            .enabled
            .then(|| task.schedule.next_after(&tz, now))
            .flatten(),
        conn_name: cfg.as_ref().map(|c| c.name.clone()),
        kind: cfg.as_ref().map(|c| c.kind),
        prod: cfg
            .as_ref()
            .is_some_and(|c| c.environment == Environment::Prod),
        task,
        last,
        running,
        problems,
        needs_confirm,
    }
}

#[tauri::command]
pub async fn schedule_list(
    state: State<'_, AppState>,
    sched: State<'_, SchedulerState>,
) -> DbResult<Vec<TaskView>> {
    let now = now_ms() / 1000;
    let running: Vec<String> = sched.running().into_iter().map(|r| r.task_id).collect();
    let mut out = Vec::new();
    for (t, st) in sched.tasks() {
        let is_running = running.contains(&t.id);
        out.push(view(&state, t, st.last_run().cloned(), is_running, now).await);
    }
    Ok(out)
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskDetail {
    pub view: TaskView,
    /// Newest first.
    pub runs: Vec<RunRecord>,
    pub outputs: usize,
}

#[tauri::command]
pub async fn schedule_detail(
    state: State<'_, AppState>,
    sched: State<'_, SchedulerState>,
    id: String,
) -> DbResult<TaskDetail> {
    let (t, st) = sched
        .task(&id)
        .ok_or_else(|| DbError::query(trs!(COMMANDS_TASK_DOESNT_EXIST)))?;
    let running = sched.running().iter().any(|r| r.task_id == id);
    let mut runs = st.runs.clone();
    runs.reverse();
    Ok(TaskDetail {
        view: view(&state, t, st.last_run().cloned(), running, now_ms() / 1000).await,
        runs,
        outputs: st.outputs.len(),
    })
}

/// Checks a task before it is saved; errors are for people.
pub async fn validate(state: &AppState, task: &Task) -> DbResult<()> {
    if task.name.trim().is_empty() {
        return Err(DbError::query(trs!(COMMANDS_TASK_NAME_CANT_EMPTY)));
    }
    let cfg = state
        .store
        .get(&task.conn_id)
        .await
        .map_err(|_| DbError::query(trs!(COMMANDS_CHOSEN_CONNECTION_DOESNT_EXIST)))?;
    run::schedulable(&cfg).map_err(DbError::query)?;
    task.schedule.validate().map_err(DbError::query)?;
    let relational = matches!(cfg.kind, DbKind::Postgres | DbKind::Mysql | DbKind::Sqlite);
    let mut needs_coll = false;
    match &task.action {
        Action::Backup {
            database, tables, ..
        } => match cfg.kind {
            DbKind::Redis => {}
            DbKind::Mongodb => {
                if database.is_empty() {
                    return Err(DbError::query(trs!(COMMANDS_CHOOSE_DATABASE)));
                }
                needs_coll = tables.as_ref().is_none_or(|t| t.len() != 1);
            }
            _ => {
                if database.is_empty() {
                    return Err(DbError::query(trs!(COMMANDS_CHOOSE_DATABASE)));
                }
            }
        },
        Action::Script {
            source,
            confirmed_hash,
            ..
        } => {
            if !relational {
                return Err(DbError::query(trs!(COMMANDS_RUN_SCRIPT_WORKS_ONLY_MYSQL)));
            }
            let (_, h) = run::script_text(state, source)?;
            if cfg.environment == Environment::Prod && confirmed_hash.as_deref() != Some(h.as_str())
            {
                let mut e =
                    DbError::query(trs!(COMMANDS_SCRIPTS_PRODUCTION_CONNECTIONS_MUST_CONFIRMED));
                e.code = Some("NEEDS_CONFIRM".into());
                return Err(e);
            }
            if let ScriptSource::File { path } = source {
                if !path.to_ascii_lowercase().ends_with(".sql") {
                    return Err(DbError::query(trs!(COMMANDS_SCRIPT_FILE_MUST_SQL_FILE)));
                }
            }
        }
        Action::Export { sql, .. } => {
            if !relational {
                return Err(DbError::query(trs!(
                    COMMANDS_EXPORT_QUERY_RESULTS_WORKS_ONLY
                )));
            }
            export::check_rerunnable(cfg.kind, sql)?;
        }
    }
    match (&task.action, &task.output) {
        (Action::Script { .. }, _) => {}
        (_, None) => return Err(DbError::query(trs!(COMMANDS_CHOOSE_OUTPUT_FOLDER))),
        (a, Some(o)) => {
            if !Path::new(&o.dir).is_dir() {
                return Err(DbError::query(tr!(
                    COMMANDS_OUTPUT_FOLDER_DOESNT_EXIST_DIR,
                    dir = o.dir
                )));
            }
            files::validate(&o.template, needs_coll).map_err(DbError::query)?;
            files::validate(&files::effective(&o.template, a.gzip()), needs_coll)
                .map_err(DbError::query)?;
        }
    }
    Ok(())
}

#[tauri::command]
pub async fn schedule_save(
    state: State<'_, AppState>,
    sched: State<'_, SchedulerState>,
    task: Task,
) -> DbResult<Task> {
    validate(&state, &task).await?;
    let mut task = task;
    if !matches!(task.action, Action::Script { .. }) {
        if let Some(o) = &mut task.output {
            o.template = o.template.trim().to_owned();
        }
    } else {
        task.output = None;
    }
    task.name = task.name.trim().to_owned();
    sched.upsert(task, now_ms() / 1000)
}

#[tauri::command]
pub fn schedule_delete(sched: State<'_, SchedulerState>, id: String) -> DbResult<()> {
    sched.delete(&id)
}

#[tauri::command]
pub async fn schedule_set_enabled(
    state: State<'_, AppState>,
    sched: State<'_, SchedulerState>,
    id: String,
    enabled: bool,
) -> DbResult<()> {
    if enabled {
        let (t, _) = sched
            .task(&id)
            .ok_or_else(|| DbError::query(trs!(COMMANDS_TASK_DOESNT_EXIST)))?;
        validate(&state, &t).await?;
    }
    sched.set_enabled(&id, enabled, now_ms() / 1000)
}

#[tauri::command]
pub fn schedule_run_now(sched: State<'_, SchedulerState>, id: String) -> DbResult<()> {
    if sched.running().iter().any(|r| r.task_id == id) {
        return Err(DbError::query(trs!(COMMANDS_TASK_RUNNING)));
    }
    if sched.task(&id).is_none() {
        return Err(DbError::query(trs!(COMMANDS_TASK_DOESNT_EXIST)));
    }
    sched.start_run(crate::schedule::engine::Start {
        task_id: id,
        trigger: crate::schedule::model::Trigger::Manual,
        scheduled_for: None,
    });
    Ok(())
}

#[tauri::command]
pub fn schedule_cancel(sched: State<'_, SchedulerState>, id: String) -> bool {
    sched.cancel(&id)
}

#[tauri::command]
pub fn schedule_running(sched: State<'_, SchedulerState>) -> Vec<RunningInfo> {
    sched.running()
}

#[tauri::command]
pub fn schedule_missed(sched: State<'_, SchedulerState>) -> Vec<Missed> {
    sched.missed()
}

#[tauri::command]
pub fn schedule_answer_missed(sched: State<'_, SchedulerState>, run: Vec<String>) {
    sched.answer_missed(&run);
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Preview {
    /// Unix seconds.
    pub runs: Vec<i64>,
    pub error: Option<String>,
}

/// The next five runs of a schedule (the editor shows them while it is typed).
#[tauri::command]
pub fn schedule_preview(schedule: Schedule) -> Preview {
    match schedule.validate() {
        Ok(()) => Preview {
            runs: schedule.upcoming(&LocalTz::current(), now_ms() / 1000, 5),
            error: None,
        },
        Err(e) => Preview {
            runs: Vec::new(),
            error: Some(e),
        },
    }
}

/// The file name a run now would write (the editor shows it under the template).
#[tauri::command]
pub async fn schedule_name_preview(state: State<'_, AppState>, task: Task) -> DbResult<String> {
    let cfg = state.store.get(&task.conn_id).await?;
    let o = task
        .output
        .as_ref()
        .ok_or_else(|| DbError::query(trs!(COMMANDS_NO_OUTPUT)))?;
    let tz = LocalTz::current();
    let coll = match &task.action {
        Action::Backup { tables, .. } if cfg.kind == DbKind::Mongodb => Some(
            tables
                .as_ref()
                .and_then(|t| t.first().cloned())
                .unwrap_or_else(|| trs!(COMMANDS_COLLECTION_NAME).into()),
        ),
        _ => None,
    };
    files::render(
        &files::effective(&o.template, task.action.gzip()),
        &run::vars_of(&cfg, &task),
        coll.as_deref(),
        &local_parts(&tz, now_ms() / 1000),
    )
    .map_err(DbError::query)
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ScriptInfo {
    pub hash: String,
    pub size: u64,
    /// The text for the dangerous-statement check (the first 8 MiB).
    pub text: String,
    pub truncated: bool,
}

/// A task's script, for the dangerous-statement check and its confirmation.
#[tauri::command]
pub async fn schedule_script(
    state: State<'_, AppState>,
    source: ScriptSource,
) -> DbResult<ScriptInfo> {
    let (bytes, hash) = run::script_text(&state, &source)?;
    const MAX: usize = 8 * 1024 * 1024;
    let truncated = bytes.len() > MAX;
    let text = String::from_utf8_lossy(&bytes[..bytes.len().min(MAX)]).into_owned();
    Ok(ScriptInfo {
        hash,
        size: bytes.len() as u64,
        text,
        truncated,
    })
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Reconfirm {
    pub id: String,
    pub hash: String,
    /// One line each, as worded now (older versions show these).
    #[serde(default)]
    pub dangers: Vec<String>,
    /// The same, as found (shown in the language of the moment).
    #[serde(default)]
    pub danger_items: Vec<crate::schedule::model::DangerItem>,
}

/// The user looked at the changed script again and confirmed it.
#[tauri::command]
pub async fn schedule_reconfirm(
    state: State<'_, AppState>,
    sched: State<'_, SchedulerState>,
    confirm: Reconfirm,
) -> DbResult<()> {
    let (mut t, _) = sched
        .task(&confirm.id)
        .ok_or_else(|| DbError::query(trs!(COMMANDS_TASK_DOESNT_EXIST)))?;
    let Action::Script {
        source,
        confirmed_hash,
        dangers,
        danger_items,
        ..
    } = &mut t.action
    else {
        return Err(DbError::query(trs!(COMMANDS_NOT_RUN_SCRIPT_TASK)));
    };
    let (_, current) = run::script_text(&state, source)?;
    if current != confirm.hash {
        return Err(DbError::query(trs!(
            COMMANDS_SCRIPT_CHANGED_AGAIN_WHILE_CONFIRMING
        )));
    }
    *confirmed_hash = Some(current);
    *dangers = confirm.dangers;
    *danger_items = confirm.danger_items;
    sched.upsert(t, now_ms() / 1000).map(|_| ())
}

/// What the "发送测试通知" button found (1.6.1).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NotifyTest {
    /// `delivered` (in Notification Center now), `sent` (accepted, could not check),
    /// `notListed` (accepted but not in Notification Center), `denied`, `unbundled`,
    /// `error`.
    pub outcome: String,
    /// macOS was asked for permission this time (its dialog was shown).
    pub asked: bool,
    /// The system's error, as it said it.
    pub error: Option<String>,
    pub status: crate::platform::NotifyStatus,
}

/// Sends a test notification: asks macOS for permission first when it never has (its dialog
/// waits for the user), and checks that the notification really arrived. Never reports
/// "sent" for something the system refused.
#[tauri::command]
pub async fn schedule_test_notification() -> DbResult<NotifyTest> {
    use crate::platform;
    tauri::async_runtime::spawn_blocking(|| {
        let mut asked = false;
        let mut status = platform::notify_status();
        let done = |outcome: &str, asked: bool, error: Option<String>, status| NotifyTest {
            outcome: outcome.into(),
            asked,
            error,
            status,
        };
        if status.state == "unbundled" {
            return done("unbundled", false, None, status);
        }
        if status.state == "notDetermined" {
            asked = true;
            let r = platform::request_notify_permission(900);
            status = platform::notify_status();
            match r {
                Err(e) => return done("error", asked, Some(e), status),
                Ok(false) => return done("denied", asked, None, status),
                Ok(true) => {}
            }
        }
        if status.state == "denied" {
            return done("denied", asked, None, status);
        }
        match platform::send_notification(
            trs!(COMMANDS_DB_CLIENT_TEST_NOTIFICATION),
            trs!(COMMANDS_HOW_YOULL_NOTIFIED_WHEN_SCHEDULED),
        ) {
            Err(e) => done("error", asked, Some(e), status),
            Ok(id) => {
                std::thread::sleep(std::time::Duration::from_millis(800));
                let outcome = match platform::notification_delivered(&id) {
                    Some(true) => "delivered",
                    Some(false) => "notListed",
                    None => "sent",
                };
                done(outcome, asked, None, status)
            }
        }
    })
    .await
    .map_err(|e| DbError::internal(e.to_string()))
}

/// Opens System Settings › Notifications (on this app's page when macOS supports it).
#[tauri::command]
pub fn open_notification_settings() -> DbResult<()> {
    crate::platform::open_notification_settings()
        .map_err(|e| DbError::internal(tr!(COMMANDS_CANT_OPEN_SYSTEM_SETTINGS_E, e)))
}
