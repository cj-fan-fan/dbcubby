//! The scheduler: one tokio task that sleeps until the earliest next run of all enabled
//! tasks (never polls), wakes early when a task changes, the Mac wakes from sleep or the
//! clock / time zone changes, and starts due runs — at most one per task at a time.
//!
//! `tick` is the whole decision for one moment; it takes `now` and the zone as arguments,
//! so the tests drive it with a fake clock. Running a task is the [`Host`]'s job (the app
//! wires it to `run::execute`, the tests to a stub).

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tokio::sync::Notify;

use super::files::Output;
use super::model::{RunError, RunRecord, Status, Store, Task, TaskState, Trigger, MAX_OUTPUTS};
use super::plan::{due, Due, Span};
use super::run::Outcome;
use super::time::{LocalTz, Tz};
use crate::error::{DbError, DbResult};
use crate::transfer::job::{self, Decision, Job, Progress, Question, Sink};

/// The longest the scheduler sleeps without looking again (a safety net; waking from sleep
/// and clock changes wake it at once).
pub const MAX_SLEEP: Duration = Duration::from_secs(15 * 60);

/// What to do about runs missed while the app was closed or the Mac asleep.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum MissedPolicy {
    /// Ask (one line per task), offer to run each once.
    #[default]
    Ask,
    /// Run each task once.
    RunOnce,
    /// Only record them.
    Skip,
}

pub type RunFuture = Pin<Box<dyn Future<Output = DbResult<Outcome>> + Send>>;

/// The app around the scheduler.
pub trait Host: Send + Sync + 'static {
    /// Runs a task (on the async runtime).
    fn run(&self, task: Task, outputs: Vec<Output>, started: i64, job: Arc<Job>) -> RunFuture;
    /// Tasks, states or running runs changed.
    fn changed(&self);
    fn progress(&self, p: &Progress);
    /// Missed runs to ask about.
    fn missed(&self, list: &[Missed]);
    /// A run failed (for a notification).
    fn failed(&self, task: &Task, record: &RunRecord);
    fn policy(&self) -> MissedPolicy;
    /// Nothing may start by itself for now (`folder_guard.rs`); what comes due meanwhile was
    /// missed, once this ends and the loop is woken.
    fn held(&self) -> bool {
        false
    }
}

/// Missed runs of one task, waiting for the user's answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Missed {
    pub task_id: String,
    pub name: String,
    pub span: Span,
}

/// A run in progress.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RunningInfo {
    pub task_id: String,
    pub name: String,
    pub trigger: Trigger,
    pub started_at: i64,
    pub progress: Progress,
}

struct Running {
    job: Arc<Job>,
    name: String,
    trigger: Trigger,
    started_ms: i64,
}

#[derive(Default)]
struct Inner {
    tasks: Vec<Task>,
    states: HashMap<String, TaskState>,
    running: HashMap<String, Running>,
    missed: Vec<Missed>,
}

pub struct Scheduler {
    store: Store,
    inner: Mutex<Inner>,
    wake: Notify,
    host: OnceLock<Arc<dyn Host>>,
    writing: Mutex<()>,
}

pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// What one tick decided to start.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Start {
    pub task_id: String,
    pub trigger: Trigger,
    pub scheduled_for: Option<i64>,
}

impl Scheduler {
    pub fn new(store: Store) -> Arc<Self> {
        let (tasks, states) = store.load();
        Arc::new(Self {
            store,
            inner: Mutex::new(Inner {
                tasks,
                states,
                ..Default::default()
            }),
            wake: Notify::new(),
            host: OnceLock::new(),
            writing: Mutex::new(()),
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn host(&self) -> Option<&Arc<dyn Host>> {
        self.host.get()
    }

    /// Starts the loop (once).
    pub fn start(self: &Arc<Self>, host: Arc<dyn Host>) {
        if self.host.set(host).is_err() {
            return;
        }
        let me = self.clone();
        tauri::async_runtime::spawn(async move { me.run_loop().await });
    }

    /// Look again now (task edited, Mac woke, clock changed).
    pub fn poke(&self) {
        self.wake.notify_one();
    }

    async fn run_loop(self: Arc<Self>) {
        loop {
            let now = now_ms();
            let tz = LocalTz::current();
            let held = self.host().is_some_and(|h| h.held());
            let (starts, next) = if held { (Vec::new(), None) } else { self.tick(now / 1000, &tz) };
            for s in starts {
                self.start_run(s);
            }
            let wait = match next {
                Some(n) => {
                    Duration::from_millis((n * 1000 - now).max(0) as u64 + 50).min(MAX_SLEEP)
                }
                None => MAX_SLEEP,
            };
            let notified = self.wake.notified();
            tokio::select! {
                _ = tokio::time::sleep(wait) => {}
                _ = notified => {}
            }
        }
    }

    /// The decision for `now` (seconds): records missed runs, advances cursors, and returns
    /// the runs to start and the earliest next run.
    pub fn tick(&self, now: i64, tz: &dyn Tz) -> (Vec<Start>, Option<i64>) {
        let policy = self.host().map(|h| h.policy()).unwrap_or_default();
        let mut starts = Vec::new();
        let mut next: Option<i64> = None;
        let mut new_missed = Vec::new();
        let mut dirty = Vec::new();
        {
            let mut g = self.lock();
            let Inner {
                tasks,
                states,
                missed,
                ..
            } = &mut *g;
            for t in tasks.iter().filter(|t| t.enabled) {
                let st = states.entry(t.id.clone()).or_default();
                if st.cursor <= 0 {
                    // No saved state (lost or reset after damage): count from the last edit,
                    // not from 1970.
                    st.cursor = if t.updated_at > 0 {
                        t.updated_at.min(now)
                    } else {
                        now
                    };
                }
                match due(&t.schedule, tz, st.cursor, now) {
                    Due::Wait(n) => {
                        if let Some(n) = n {
                            next = Some(next.map_or(n, |x| x.min(n)));
                        }
                        continue;
                    }
                    Due::Run { at, missed: m } => {
                        if let Some(span) = m {
                            st.push_run(missed_record(now, span));
                        }
                        starts.push(Start {
                            task_id: t.id.clone(),
                            trigger: Trigger::Schedule,
                            scheduled_for: Some(at),
                        });
                    }
                    Due::Missed(span) => {
                        st.push_run(missed_record(now, span));
                        match policy {
                            MissedPolicy::Ask => {
                                missed.retain(|m| m.task_id != t.id);
                                let m = Missed {
                                    task_id: t.id.clone(),
                                    name: t.name.clone(),
                                    span,
                                };
                                missed.push(m.clone());
                                new_missed.push(m);
                            }
                            MissedPolicy::RunOnce => starts.push(Start {
                                task_id: t.id.clone(),
                                trigger: Trigger::CatchUp,
                                scheduled_for: Some(span.last),
                            }),
                            MissedPolicy::Skip => {}
                        }
                    }
                }
                st.cursor = now;
                dirty.push(t.id.clone());
                if let Some(n) = t.schedule.next_after(tz, now) {
                    next = Some(next.map_or(n, |x| x.min(n)));
                }
            }
        }
        for id in &dirty {
            self.persist_state(id);
        }
        if let Some(h) = self.host() {
            if !new_missed.is_empty() {
                h.missed(&self.lock().missed);
            }
            if !dirty.is_empty() {
                h.changed();
            }
        }
        (starts, next)
    }

    /// Errors of runs recorded before 1.17.0 read again: one an earlier version hid something
    /// in (`***` by a password word) becomes [`crate::store::secret::NOT_KEPT`]; others lose what
    /// the server repeats of the input ([`crate::store::secret::server_error`]). The password
    /// rules don't read a server's words. A task whose records changed is saved (written whole,
    /// then renamed). Returns how many runs changed.
    pub fn scrub_old_errors(&self) -> usize {
        self.scrub(true)
    }

    /// How many runs [`Self::scrub_old_errors`] would change now; nothing written.
    pub fn count_old_errors(&self) -> usize {
        self.scrub(false)
    }

    fn scrub(&self, write: bool) -> usize {
        fn hide(t: &str) -> String {
            use crate::store::secret;
            if secret::old_masked(t) { secret::NOT_KEPT.to_owned() } else { secret::server_error(t) }
        }
        let mut changed_ids = Vec::new();
        let mut n = 0;
        {
            let mut g = self.lock();
            for (id, st) in g.states.iter_mut() {
                let mut changed = false;
                for r in &mut st.runs {
                    let Some(e) = r.error.as_mut() else { continue };
                    let (m, d, h) = (hide(&e.message), e.detail.as_deref().map(hide), e.hint.as_deref().map(hide));
                    if m != e.message || d != e.detail || h != e.hint {
                        if write {
                            (e.message, e.detail, e.hint) = (m, d, h);
                        }
                        changed = true;
                        n += 1;
                    }
                }
                if changed {
                    changed_ids.push(id.clone());
                }
            }
        }
        if write {
            for id in changed_ids {
                self.persist_state(&id);
            }
        }
        n
    }

    fn persist_state(&self, id: &str) {
        // One writer at a time, and the copy taken under the same lock: the newest state is
        // what ends up on disk.
        let _w = self.writing.lock().unwrap_or_else(|e| e.into_inner());
        let st = self.lock().states.get(id).cloned();
        if let Some(st) = st {
            if let Err(e) = self.store.save_state(id, &st) {
                eprintln!("db-client: saving schedule state failed: {}", e.message);
            }
        }
    }

    /// Starts a run unless one of the same task is going (then records it as skipped).
    pub fn start_run(self: &Arc<Self>, s: Start) -> bool {
        let Some(host) = self.host().cloned() else {
            return false;
        };
        let now = now_ms();
        let (task, outputs) = {
            let mut g = self.lock();
            let Some(task) = g.tasks.iter().find(|t| t.id == s.task_id).cloned() else {
                return false;
            };
            if g.running.contains_key(&task.id) {
                let st = g.states.entry(task.id.clone()).or_default();
                st.push_run(RunRecord {
                    id: uuid::Uuid::new_v4().to_string(),
                    trigger: s.trigger,
                    status: Status::Skipped,
                    started_at: now,
                    finished_at: now,
                    elapsed_ms: 0.0,
                    scheduled_for: s.scheduled_for,
                    bytes: None,
                    rows: None,
                    affected: None,
                    files: vec![],
                    deleted: vec![],
                    notes: vec![trs!(SCHEDULE_PREVIOUS_RUN_HASNT_FINISHED_SO).into()],
                    error: None,
                    missed: None,
                });
                drop(g);
                self.persist_state(&s.task_id);
                host.changed();
                return false;
            }
            let job = Job::new(task.id.clone(), Arc::new(ProgressSink(host.clone())));
            g.running.insert(
                task.id.clone(),
                Running {
                    job: job.clone(),
                    name: task.name.clone(),
                    trigger: s.trigger,
                    started_ms: now,
                },
            );
            let outputs = g
                .states
                .get(&task.id)
                .map(|st| st.outputs.clone())
                .unwrap_or_default();
            (task, outputs)
        };
        host.changed();
        let job = self.lock().running[&task.id].job.clone();
        let me = self.clone();
        tauri::async_runtime::spawn(async move {
            let clock = Instant::now();
            let r = host
                .run(task.clone(), outputs, now / 1000, job.clone())
                .await;
            let record = me.finish(&task, s, now, clock.elapsed(), &job, r);
            if record.status == Status::Failed || record.status == Status::Blocked {
                host.failed(&task, &record);
            }
            host.changed();
        });
        true
    }

    /// Records a finished run; returns the record.
    pub fn finish(
        &self,
        task: &Task,
        s: Start,
        started_ms: i64,
        elapsed: Duration,
        job: &Job,
        r: DbResult<Outcome>,
    ) -> RunRecord {
        let cancelled = job.is_cancelled() || r.as_ref().err().is_some_and(job::is_cancel);
        let mut rec = RunRecord {
            id: uuid::Uuid::new_v4().to_string(),
            trigger: s.trigger,
            status: Status::Ok,
            started_at: started_ms,
            finished_at: now_ms(),
            elapsed_ms: elapsed.as_secs_f64() * 1000.0,
            scheduled_for: s.scheduled_for,
            bytes: None,
            rows: None,
            affected: None,
            files: vec![],
            deleted: vec![],
            notes: vec![],
            error: None,
            missed: None,
        };
        let mut g = self.lock();
        g.running.remove(&task.id);
        let st = g.states.entry(task.id.clone()).or_default();
        match r {
            Ok(o) => {
                rec.rows = o.rows;
                rec.affected = o.affected;
                rec.bytes = o.bytes;
                rec.files = o.files.iter().map(|f| f.path.clone()).collect();
                rec.deleted = o.deleted.clone();
                o.record(&mut st.outputs);
                rec.notes = o.notes;
                if st.outputs.len() > MAX_OUTPUTS {
                    let extra = st.outputs.len() - MAX_OUTPUTS;
                    st.outputs.drain(..extra);
                }
            }
            Err(e) => {
                rec.status = if cancelled {
                    Status::Cancelled
                } else if e.code.as_deref() == Some("SCRIPT_CHANGED") {
                    Status::Blocked
                } else {
                    Status::Failed
                };
                rec.error = (!cancelled).then(|| RunError::from(&e));
                // Stopped: what the stop has to say goes in the notes (a SQL script: the hint of
                // the statement stopped half way, then the notes on its backups).
                if cancelled && job::is_cancel(&e) {
                    rec.notes.extend(e.hint.clone());
                    rec.notes.extend(job::stop_notes(&e));
                }
                let p = job.snapshot();
                if p.rows > 0 {
                    rec.rows = Some(p.rows);
                }
            }
        }
        st.push_run(rec.clone());
        drop(g);
        self.persist_state(&task.id);
        rec
    }

    // ---- For the commands -----------------------------------------------------------------

    pub fn tasks(&self) -> Vec<(Task, TaskState)> {
        let g = self.lock();
        g.tasks
            .iter()
            .map(|t| (t.clone(), g.states.get(&t.id).cloned().unwrap_or_default()))
            .collect()
    }

    pub fn task(&self, id: &str) -> Option<(Task, TaskState)> {
        let g = self.lock();
        let t = g.tasks.iter().find(|t| t.id == id)?.clone();
        let st = g.states.get(id).cloned().unwrap_or_default();
        Some((t, st))
    }

    /// Adds or replaces a task. A new task, a changed schedule or a task switched on starts
    /// counting from now (nothing is "missed" before it existed).
    pub fn upsert(&self, mut task: Task, now: i64) -> DbResult<Task> {
        let mut g = self.lock();
        // A copy, kept once written: when the file can't be written, nothing changes.
        let mut tasks = g.tasks.clone();
        let mut from_now = true;
        let old = tasks
            .iter()
            .position(|t| t.id == task.id && !task.id.is_empty());
        task.updated_at = now;
        match old {
            Some(i) => {
                let prev = &tasks[i];
                task.created_at = prev.created_at;
                from_now = prev.schedule != task.schedule || (!prev.enabled && task.enabled);
                tasks[i] = task.clone();
            }
            None => {
                task.id = uuid::Uuid::new_v4().to_string();
                task.created_at = now;
                tasks.push(task.clone());
            }
        }
        self.store.save_tasks(&tasks)?;
        g.tasks = tasks;
        if from_now {
            g.states.entry(task.id.clone()).or_default().cursor = now;
        }
        drop(g);
        self.persist_state(&task.id);
        self.poke();
        if let Some(h) = self.host() {
            h.changed();
        }
        Ok(task)
    }

    pub fn delete(&self, id: &str) -> DbResult<()> {
        let mut g = self.lock();
        if g.running.contains_key(id) {
            return Err(DbError::query(trs!(
                SCHEDULE_TASK_RUNNING_STOP_BEFORE_DELETING
            )));
        }
        let mut tasks = g.tasks.clone();
        tasks.retain(|t| t.id != id);
        self.store.save_tasks(&tasks)?;
        g.tasks = tasks;
        g.states.remove(id);
        g.missed.retain(|m| m.task_id != id);
        drop(g);
        self.store.delete_state(id);
        self.poke();
        if let Some(h) = self.host() {
            h.changed();
        }
        Ok(())
    }

    pub fn set_enabled(&self, id: &str, enabled: bool, now: i64) -> DbResult<()> {
        let task = self
            .lock()
            .tasks
            .iter()
            .find(|t| t.id == id)
            .cloned()
            .ok_or_else(|| DbError::query(trs!(SCHEDULE_TASK_DOESNT_EXIST)))?;
        self.upsert(Task { enabled, ..task }, now).map(|_| ())
    }

    pub fn cancel(&self, id: &str) -> bool {
        match self.lock().running.get(id) {
            Some(r) => {
                r.job.cancel();
                true
            }
            None => false,
        }
    }

    pub fn cancel_all(&self) {
        for r in self.lock().running.values() {
            r.job.cancel();
        }
    }

    pub fn running(&self) -> Vec<RunningInfo> {
        let mut list: Vec<RunningInfo> = self
            .lock()
            .running
            .iter()
            .map(|(id, r)| RunningInfo {
                task_id: id.clone(),
                name: r.name.clone(),
                trigger: r.trigger,
                started_at: r.started_ms,
                progress: r.job.snapshot(),
            })
            .collect();
        list.sort_by_key(|r| r.started_at);
        list
    }

    pub fn running_count(&self) -> usize {
        self.lock().running.len()
    }

    pub fn has_enabled(&self) -> bool {
        self.lock().tasks.iter().any(|t| t.enabled)
    }

    pub fn missed(&self) -> Vec<Missed> {
        self.lock().missed.clone()
    }

    /// The user answered the missed-runs prompt: run these once, forget the rest.
    pub fn answer_missed(self: &Arc<Self>, run: &[String]) {
        let list = std::mem::take(&mut self.lock().missed);
        for m in list {
            if run.contains(&m.task_id) {
                self.start_run(Start {
                    task_id: m.task_id,
                    trigger: Trigger::CatchUp,
                    scheduled_for: Some(m.span.last),
                });
            }
        }
        if let Some(h) = self.host() {
            h.changed();
        }
    }

    /// The connection was deleted: its tasks are switched off (they would only fail).
    pub fn connection_deleted(&self, conn_id: &str, now: i64) {
        let ids: Vec<String> = self
            .lock()
            .tasks
            .iter()
            .filter(|t| t.conn_id == conn_id && t.enabled)
            .map(|t| t.id.clone())
            .collect();
        for id in ids {
            let _ = self.set_enabled(&id, false, now);
        }
    }
}

fn missed_record(now: i64, span: Span) -> RunRecord {
    RunRecord {
        id: uuid::Uuid::new_v4().to_string(),
        trigger: Trigger::Schedule,
        status: Status::Missed,
        started_at: now * 1000,
        finished_at: now * 1000,
        elapsed_ms: 0.0,
        scheduled_for: Some(span.last),
        bytes: None,
        rows: None,
        affected: None,
        files: vec![],
        deleted: vec![],
        notes: vec![],
        error: None,
        missed: Some(span),
    }
}

/// Progress of scheduled runs goes to the host; they never ask (scripts stop or skip by
/// their own setting).
struct ProgressSink(Arc<dyn Host>);

impl Sink for ProgressSink {
    fn progress(&self, p: &Progress) {
        self.0.progress(p);
    }
    fn ask(&self, _: Question, answer: tokio::sync::oneshot::Sender<Decision>) {
        let _ = answer.send(Decision::Abort);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schedule::files::Retention;
    use crate::schedule::model::{Action, OutputSpec};
    use crate::schedule::plan::{IntervalUnit, Schedule};
    use crate::schedule::time::{local_secs, TableTz};

    struct Stub {
        policy: MissedPolicy,
        missed: Mutex<Vec<Vec<Missed>>>,
    }

    impl Host for Stub {
        fn run(&self, _: Task, _: Vec<Output>, _: i64, _: Arc<Job>) -> RunFuture {
            Box::pin(async { Ok(Outcome::default()) })
        }
        fn changed(&self) {}
        fn progress(&self, _: &Progress) {}
        fn missed(&self, list: &[Missed]) {
            self.missed.lock().unwrap().push(list.to_vec());
        }
        fn failed(&self, _: &Task, _: &RunRecord) {}
        fn policy(&self) -> MissedPolicy {
            self.policy
        }
    }

    fn scheduler(policy: MissedPolicy) -> (Arc<Scheduler>, Arc<Stub>, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("dbclient-eng-{}", uuid::Uuid::new_v4()));
        let s = Scheduler::new(Store::new(&dir));
        let stub = Arc::new(Stub {
            policy,
            missed: Mutex::new(vec![]),
        });
        // Not `start`: no loop, the tests call tick themselves.
        let _ = s.host.set(stub.clone());
        (s, stub, dir)
    }

    fn task(name: &str, schedule: Schedule) -> Task {
        Task {
            id: String::new(),
            name: name.into(),
            enabled: true,
            conn_id: "c".into(),
            action: Action::Export {
                database: None,
                sql: "select 1".into(),
                format: crate::transfer::export::Format::Csv,
                gzip: false,
            },
            schedule,
            output: Some(OutputSpec {
                dir: "/tmp".into(),
                template: "{yyyyMMdd_HHmm}.csv".into(),
                retention: Retention::All,
            }),
            created_at: 0,
            updated_at: 0,
        }
    }

    const H: i64 = 3600;

    /// 1.17.0: errors of runs an older version recorded are read again by the loose rules and
    /// the task's records saved again; read again, nothing changes.
    #[test]
    fn old_run_errors_are_read_again() {
        let (s, _, dir) = scheduler(MissedPolicy::RunOnce);
        let every = Schedule::Interval { every: 1, unit: IntervalUnit::Hours, anchor: 0 };
        let t = s.upsert(task("a", every), now_ms() / 1000).unwrap();
        let run = |message: &str, detail: Option<&str>| -> RunRecord {
            serde_json::from_value(serde_json::json!({
                "id": uuid::Uuid::new_v4().to_string(), "trigger": "schedule", "status": "failed",
                "startedAt": 1, "finishedAt": 2, "elapsedMs": 1.0,
                "error": { "message": message, "detail": detail },
            }))
            .unwrap()
        };
        s.lock().states.entry(t.id.clone()).or_default().runs = vec![
            // Hidden by an earlier 1.17.0 build (and at the wrong place): not trusted.
            run("password *** failed for user \"app\": hunter2", None),
            // The server repeating a mistyped statement.
            run("syntax error at or near \"hunter2\"", Some("near 'IDENTIFED BY 'hunter2'' at line 1")),
            run("timeout", None),
            run("password authentication failed for user \"app\"", None),
        ];
        s.persist_state(&t.id);
        // Counted first, nothing changed by counting.
        assert_eq!((s.count_old_errors(), s.count_old_errors()), (2, 2));
        assert_eq!(s.scrub_old_errors(), 2);
        let runs = s.lock().states[&t.id].runs.clone();
        assert_eq!(runs[0].error.as_ref().unwrap().message, crate::store::secret::NOT_KEPT);
        assert_eq!(runs[1].error.as_ref().unwrap().message, "syntax error at or near \"\u{2026}\"");
        assert_eq!(runs[1].error.as_ref().unwrap().detail.as_deref(), Some("near '\u{2026}' at line 1"));
        assert_eq!(runs[2].error.as_ref().unwrap().message, "timeout");
        assert_eq!(runs[3].error.as_ref().unwrap().message, "password authentication failed for user \"app\"");
        assert_eq!(s.scrub_old_errors(), 0);
        // And on disk: read back by a new scheduler.
        let again = Scheduler::new(Store::new(&dir));
        let text = serde_json::to_string(&again.lock().states.get(&t.id).cloned().unwrap_or_default()).unwrap();
        assert!(text.contains("timeout") && !text.contains("hunter2"), "{text}");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Held at the start (`folder_guard.rs`): nothing runs, not even when it is due or missed,
    /// until the owner has answered.
    #[tokio::test]
    async fn held_starts_nothing_until_released() {
        struct Held(std::sync::atomic::AtomicBool, std::sync::atomic::AtomicU32);
        use std::sync::atomic::Ordering::SeqCst;
        impl Host for Held {
            fn run(&self, _: Task, _: Vec<Output>, _: i64, _: Arc<Job>) -> RunFuture {
                self.1.fetch_add(1, SeqCst);
                Box::pin(async { Ok(Outcome::default()) })
            }
            fn changed(&self) {}
            fn progress(&self, _: &Progress) {}
            fn missed(&self, _: &[Missed]) {}
            fn failed(&self, _: &Task, _: &RunRecord) {}
            fn policy(&self) -> MissedPolicy {
                MissedPolicy::RunOnce
            }
            fn held(&self) -> bool {
                self.0.load(SeqCst)
            }
        }
        let dir = std::env::temp_dir().join(format!("dbclient-eng-{}", uuid::Uuid::new_v4()));
        let s = Scheduler::new(Store::new(&dir));
        let every = Schedule::Interval { every: 1, unit: IntervalUnit::Minutes, anchor: 0 };
        s.upsert(task("a", every), now_ms() / 1000 - 3600).unwrap();
        let host = Arc::new(Held(true.into(), 0.into()));
        s.start(host.clone());
        for _ in 0..3 {
            s.poke();
            tokio::time::sleep(Duration::from_millis(60)).await;
        }
        assert_eq!(host.1.load(SeqCst), 0);
        host.0.store(false, SeqCst);
        s.poke();
        for _ in 0..100 {
            if host.1.load(SeqCst) > 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(host.1.load(SeqCst), 1);
        s.poke();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn fake_clock_runs_on_time_and_sleeps_until_the_next_run() {
        let tz = TableTz::fixed(0);
        let (s, _, dir) = scheduler(MissedPolicy::Ask);
        let t0 = local_secs(2026, 12, 11, 0, 0);
        let every = Schedule::Interval {
            every: 1,
            unit: IntervalUnit::Minutes,
            anchor: t0,
        };
        let a = s.upsert(task("a", every), t0).unwrap();
        let b = s
            .upsert(task("b", Schedule::Daily { hour: 3, minute: 0 }), t0)
            .unwrap();
        // Nothing due yet; wake at the first minute.
        assert_eq!(s.tick(t0 + 10, &tz), (vec![], Some(t0 + 60)));
        // A second late is on time.
        let (starts, next) = s.tick(t0 + 61, &tz);
        assert_eq!(starts.len(), 1);
        assert_eq!(starts[0].task_id, a.id);
        assert_eq!(starts[0].scheduled_for, Some(t0 + 60));
        assert_eq!(next, Some(t0 + 120));
        // Disabled tasks are not considered; the daily one is next at 03:00.
        s.set_enabled(&a.id, false, t0 + 62).unwrap();
        assert_eq!(s.tick(t0 + 63, &tz), (vec![], Some(t0 + 3 * H)));
        let (starts, _) = s.tick(t0 + 3 * H + 2, &tz);
        assert_eq!(starts[0].task_id, b.id);
        // Switched on again: counts from then, nothing missed in between.
        s.set_enabled(&a.id, true, t0 + 5 * H).unwrap();
        assert_eq!(s.tick(t0 + 5 * H + 1, &tz).0, vec![]);
        assert!(s.missed().is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn missed_runs_are_asked_about_once_per_task() {
        let tz = TableTz::fixed(8 * H);
        let (s, stub, dir) = scheduler(MissedPolicy::Ask);
        let t0 = local_secs(2026, 12, 8, 14, 0); // 22:00 local
        let a = s
            .upsert(task("nightly", Schedule::Daily { hour: 3, minute: 0 }), t0)
            .unwrap();
        // The app reopens three days later at 09:00 local.
        let reopened = t0 + 2 * 24 * H + 11 * H;
        let (starts, next) = s.tick(reopened, &tz);
        assert!(starts.is_empty());
        assert_eq!(next, Some(reopened + 18 * H));
        let missed = s.missed();
        assert_eq!(missed.len(), 1);
        assert_eq!(missed[0].span.count, 3);
        assert_eq!(stub.missed.lock().unwrap().len(), 1);
        // Recorded once, not again on the next tick.
        assert_eq!(s.tick(reopened + 60, &tz).0, vec![]);
        let (_, st) = s.task(&a.id).unwrap();
        assert_eq!(
            st.runs
                .iter()
                .filter(|r| r.status == Status::Missed)
                .count(),
            1
        );
        // The cursor was saved: a restart does not ask again.
        let again = Scheduler::new(Store::new(&dir));
        let _ = again.host.set(stub.clone());
        assert_eq!(again.tick(reopened + 120, &tz).0, vec![]);
        assert!(again.missed().is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn missed_policies() {
        let tz = TableTz::fixed(0);
        let t0 = local_secs(2026, 12, 1, 12, 0);
        for (policy, want) in [
            (MissedPolicy::RunOnce, vec![Trigger::CatchUp]),
            (MissedPolicy::Skip, vec![]),
        ] {
            let (s, _, dir) = scheduler(policy);
            s.upsert(task("x", Schedule::Daily { hour: 3, minute: 0 }), t0)
                .unwrap();
            let (starts, _) = s.tick(t0 + 5 * 24 * H, &tz);
            assert_eq!(starts.iter().map(|s| s.trigger).collect::<Vec<_>>(), want);
            assert!(s.missed().is_empty());
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[tokio::test]
    async fn one_run_per_task_at_a_time() {
        let (s, _, dir) = scheduler(MissedPolicy::Ask);
        let t = s
            .upsert(task("x", Schedule::Daily { hour: 3, minute: 0 }), 0)
            .unwrap();
        // Simulate a run in progress.
        s.lock().running.insert(
            t.id.clone(),
            Running {
                job: Job::quiet(),
                name: "x".into(),
                trigger: Trigger::Manual,
                started_ms: 0,
            },
        );
        assert_eq!(s.running_count(), 1);
        let start = Start {
            task_id: t.id.clone(),
            trigger: Trigger::Schedule,
            scheduled_for: Some(10_800),
        };
        assert!(!s.start_run(start.clone()));
        let (_, st) = s.task(&t.id).unwrap();
        assert_eq!(st.runs.last().unwrap().status, Status::Skipped);
        assert!(s.delete(&t.id).is_err());
        // Finishing records the run and frees the slot.
        let rec = s.finish(
            &t,
            start,
            0,
            Duration::from_millis(5),
            &Job::quiet(),
            Err(DbError::query("boom")),
        );
        assert_eq!(rec.status, Status::Failed);
        assert_eq!(rec.error.unwrap().message, "boom");
        assert_eq!(s.running_count(), 0);
        s.delete(&t.id).unwrap();
        assert!(s.tasks().is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A save that fails leaves memory as the file is (tasks and when they count from); trying
    /// again works.
    #[test]
    fn a_failed_write_changes_nothing() {
        let (s, _, dir) = scheduler(MissedPolicy::Ask);
        let t0 = local_secs(2026, 12, 11, 0, 0);
        let daily = Schedule::Daily { hour: 3, minute: 0 };
        let a = s.upsert(task("a", daily.clone()), t0).unwrap();
        let stuck = crate::store::Stuck::new(&s.store.tasks_path());
        assert!(s.upsert(task("b", daily.clone()), t0 + 1).is_err());
        assert!(s.upsert(Task { schedule: Schedule::Daily { hour: 4, minute: 0 }, ..a.clone() }, t0 + 1).is_err());
        assert!(s.set_enabled(&a.id, false, t0 + 1).is_err());
        assert!(s.delete(&a.id).is_err());
        let one = |s: &Scheduler| { let l = s.tasks(); assert_eq!(l.len(), 1); (l[0].0.clone(), l[0].1.cursor) };
        assert_eq!(one(&s), (a.clone(), t0));
        stuck.free();
        assert_eq!(one(&Scheduler::new(Store::new(&dir))), (a.clone(), t0));
        s.set_enabled(&a.id, false, t0 + 2).unwrap();
        s.set_enabled(&a.id, true, t0 + 3).unwrap();
        assert_eq!(one(&s).1, t0 + 3);
        assert_eq!(one(&Scheduler::new(Store::new(&dir))), one(&s));
        s.delete(&a.id).unwrap();
        assert!(s.tasks().is_empty() && Scheduler::new(Store::new(&dir)).tasks().is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }
}
