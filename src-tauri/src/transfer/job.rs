//! Running transfers: progress, cancel and questions to the user, independent of Tauri so
//! the integration tests drive the same code (`commands/transfer.rs` wires it to events).

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tokio::sync::oneshot;

use crate::error::{DbError, DbResult};

/// Where a job stands; sent to the UI at most every [`PROGRESS_EVERY`].
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Progress {
    pub job_id: String,
    /// What is happening now, for people ("导出 users"、"执行"…).
    pub stage: String,
    /// Which part of a longer job `stage` belongs to, for code that must not read `stage`.
    pub phase: Phase,
    /// Rows written / imported, or statements run.
    pub rows: u64,
    pub total_rows: Option<u64>,
    /// Bytes of the input file read (imports, SQL files) or of the output written.
    pub bytes: u64,
    pub total_bytes: Option<u64>,
    /// Rows skipped / statements that failed and were skipped; Redis keys: those that went wrong.
    pub errors: u64,
    /// Redis test data: keys left as they were because they were there (apart from `errors`).
    #[serde(skip_serializing_if = "is_zero")]
    pub skipped: u64,
    /// Tables done and to do (multi-table exports, dumps).
    pub items_done: u32,
    pub items_total: u32,
}

/// The part of a job; only data sync has more than one.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Phase {
    #[default]
    Run,
    /// Data sync: writing the changes.
    Sync,
    /// Data sync: comparing the synced tables again after the commit.
    CompareAgain,
}

pub const PROGRESS_EVERY: Duration = Duration::from_millis(120);

/// A statement of a SQL file failed: what the user decides.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Decision {
    /// Skip this statement and go on.
    Skip,
    /// Skip this one and every later failure without asking.
    SkipAll,
    /// Stop here.
    Abort,
    /// A table too big for a whole-table backup (asked once per file run): back up only the
    /// rows each statement changes.
    RowsOnly,
    /// That table: no backup, go on. (Asked about a statement whose backup needs a
    /// decision: run it without one.)
    NoBackup,
    /// The statement changed tables the backup didn't cover (a trigger writes them): back
    /// those up too and run it again.
    BackUpAlso,
}

/// "This table is over the limit for a backup before changes": asked once per table in a
/// SQL file run.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BackupAsk {
    pub table: String,
    pub bytes: Option<u64>,
    pub limit_bytes: u64,
    /// The statement can be backed up row by row (a WHERE that can be read again, a key).
    pub rows_ok: bool,
}

/// Asked when a statement of a SQL file fails.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Question {
    pub job_id: String,
    /// 1-based statement number and line in the file.
    pub statement: u64,
    pub line: u64,
    /// The statement, shortened.
    pub sql: String,
    pub error: DbError,
    /// Not a failure: a table over the backup limit (the answer is RowsOnly / NoBackup / Abort).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backup: Option<BackupAsk>,
    /// A failure "changed tables the backup didn't cover": they can be backed up too and the
    /// statement run again (answer BackUpAlso).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub also_back_up: Option<Vec<String>>,
    /// The backup before this change needs a decision (it can't tell what the statement
    /// changes): it can run without one (answer NoBackup).
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub without_backup: bool,
}

/// Where a job reports to: Tauri events in the app, a recorder in tests.
pub trait Sink: Send + Sync {
    fn progress(&self, p: &Progress);
    /// Asks the user; the job waits for the answer. Dropping the sender means "abort".
    fn ask(&self, q: Question, answer: oneshot::Sender<Decision>);
}

/// A sink that ignores progress and answers every question with `decision`.
pub struct Quiet(pub Decision);

impl Sink for Quiet {
    fn progress(&self, _: &Progress) {}
    fn ask(&self, _: Question, answer: oneshot::Sender<Decision>) {
        let _ = answer.send(self.0);
    }
}

/// One running job: its cancel flag and its progress, throttled.
pub struct Job {
    pub id: String,
    cancelled: AtomicBool,
    cancel_notify: tokio::sync::Notify,
    sink: Arc<dyn Sink>,
    state: Mutex<(Progress, Instant)>,
}

impl Job {
    pub fn new(id: impl Into<String>, sink: Arc<dyn Sink>) -> Arc<Self> {
        let id = id.into();
        Arc::new(Self {
            cancelled: AtomicBool::new(false),
            cancel_notify: tokio::sync::Notify::new(),
            sink,
            state: Mutex::new((
                Progress {
                    job_id: id.clone(),
                    ..Default::default()
                },
                Instant::now() - PROGRESS_EVERY,
            )),
            id,
        })
    }

    /// A job for tests and internal use: no progress, questions answered with `Abort`.
    pub fn quiet() -> Arc<Self> {
        Self::new("job", Arc::new(Quiet(Decision::Abort)))
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
        self.cancel_notify.notify_waiters();
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }

    /// `Err(cancelled)` once the user has stopped the job.
    pub fn check(&self) -> DbResult<()> {
        if self.is_cancelled() {
            Err(cancelled())
        } else {
            Ok(())
        }
    }

    /// Resolves when the job is cancelled.
    pub async fn cancelled(&self) {
        loop {
            let notified = self.cancel_notify.notified();
            if self.is_cancelled() {
                return;
            }
            notified.await;
        }
    }

    /// Updates the progress and sends it if enough time has passed (or `force`).
    pub fn update(&self, force: bool, f: impl FnOnce(&mut Progress)) {
        let snapshot = {
            let mut st = self.state.lock().unwrap_or_else(|p| p.into_inner());
            f(&mut st.0);
            if !force && st.1.elapsed() < PROGRESS_EVERY {
                return;
            }
            st.1 = Instant::now();
            st.0.clone()
        };
        self.sink.progress(&snapshot);
    }

    pub fn snapshot(&self) -> Progress {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .0
            .clone()
    }

    /// Asks the user (SQL file errors) and waits; cancelling the job answers `Abort`.
    pub async fn ask(&self, mut q: Question) -> Decision {
        q.job_id = self.id.clone();
        let (tx, rx) = oneshot::channel();
        self.sink.ask(q, tx);
        tokio::select! {
            d = rx => d.unwrap_or(Decision::Abort),
            _ = self.cancelled() => Decision::Abort,
        }
    }
}

pub fn cancelled() -> DbError {
    let mut e = DbError::query(trs!(TRANSFER_CANCELED));
    e.code = Some("CANCELLED".into());
    e
}

pub fn is_cancel(e: &DbError) -> bool {
    e.code.as_deref() == Some("CANCELLED")
}

/// The notes a stopped run carries (`data.notes`: a SQL file, what its backups did by then).
pub fn stop_notes(e: &DbError) -> Vec<String> {
    let notes = e.data.as_deref().and_then(|d| d.get("notes")).and_then(|n| n.as_array());
    notes.into_iter().flatten().filter_map(|n| n.as_str().map(str::to_owned)).collect()
}

/// What a job works on, for the question before quitting.
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct About {
    /// The file or folder it writes (exports, dumps): incomplete until the job is done.
    pub writes: Option<String>,
    /// The file it reads (imports, SQL files).
    pub reads: Option<String>,
    /// The connection test data goes to.
    pub generates: Option<String>,
}

impl About {
    pub fn writes(path: &str) -> Self {
        Self { writes: Some(path.to_owned()), ..Default::default() }
    }
    pub fn reads(path: &str) -> Self {
        Self { reads: Some(path.to_owned()), ..Default::default() }
    }
    pub fn generates(conn: &str) -> Self {
        Self { generates: Some(conn.to_owned()), ..Default::default() }
    }
}

/// A running job as the page is told.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Running {
    pub job_id: String,
    #[serde(flatten)]
    pub about: About,
}

/// Running jobs by id, and the answers they wait for.
#[derive(Default)]
pub struct Jobs {
    jobs: Mutex<HashMap<String, (Arc<Job>, About)>>,
    answers: Mutex<HashMap<String, oneshot::Sender<Decision>>>,
}

impl Jobs {
    pub fn insert(&self, job: Arc<Job>, about: About) {
        self.jobs
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(job.id.clone(), (job, about));
    }

    pub fn remove(&self, id: &str) {
        self.jobs
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(id);
        self.answers
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(id);
    }

    pub fn cancel(&self, id: &str) -> bool {
        let job = self
            .jobs
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(id)
            .cloned();
        match job {
            Some((j, _)) => {
                j.cancel();
                true
            }
            None => false,
        }
    }

    /// The running jobs, in a steady order.
    pub fn list(&self) -> Vec<Running> {
        let mut out: Vec<Running> = self
            .jobs
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .map(|(id, (_, about))| Running { job_id: id.clone(), about: about.clone() })
            .collect();
        out.sort_by(|a, b| a.job_id.cmp(&b.job_id));
        out
    }

    /// Stops every job, one that starts meanwhile too, and waits until they are gone: a job
    /// leaves the list only after it rolled back and removed its unfinished file. Returns those
    /// still there after `wait`.
    pub async fn stop_all(&self, wait: Duration) -> Vec<Running> {
        let until = Instant::now() + wait;
        loop {
            let left = self.list();
            if left.is_empty() || Instant::now() >= until {
                return left;
            }
            for j in &left {
                self.cancel(&j.job_id);
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    }

    pub fn running(&self) -> usize {
        self.jobs.lock().unwrap_or_else(|p| p.into_inner()).len()
    }

    /// Keeps the sender of a question until the UI answers.
    pub fn wait_answer(&self, id: &str, tx: oneshot::Sender<Decision>) {
        self.answers
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(id.to_owned(), tx);
    }

    pub fn answer(&self, id: &str, d: Decision) -> bool {
        match self
            .answers
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(id)
        {
            Some(tx) => tx.send(d).is_ok(),
            None => false,
        }
    }
}

/// What a finished job reports.
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Summary {
    /// Rows exported / imported, statements run.
    pub rows: u64,
    /// Rows skipped (imports) / statements skipped (SQL files): not written. Redis keys (test
    /// data, imports): only those left as they were because they were there.
    pub skipped: u64,
    /// Redis keys that may be only partly written (test data, imports), apart from `skipped`.
    #[serde(skip_serializing_if = "is_zero")]
    pub partly: u64,
    /// Redis keys the server refused to write (test data, imports).
    #[serde(skip_serializing_if = "is_zero")]
    pub failed: u64,
    /// Redis keys that were there, were deleted to be overwritten and weren't written again.
    #[serde(skip_serializing_if = "is_zero")]
    pub lost: u64,
    pub elapsed_ms: f64,
    /// Files written (exports) or the error file of an import.
    pub files: Vec<String>,
    /// Things worth knowing ("12 个大数按文本写入"、"拆成了 2 个工作表"…).
    pub notes: Vec<String>,
    /// Rows the statements changed (SQL files), as the database reported them.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub affected: Option<u64>,
    /// A Redis import that left keys gone (`lost`): the backup made before it, which has their old
    /// values; none when no backup was made.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub before: Option<crate::backup::model::BackupName>,
}

fn is_zero(n: &u64) -> bool {
    *n == 0
}

/// A count for summary notes, with thousands separators like the panel shows ("1,000,000").
pub fn count(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// Things that went wrong, counted, the first few named (`key: what the server answered`), for a
/// note of a summary.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Listed {
    pub count: u64,
    pub named: Vec<String>,
}

impl Listed {
    /// Counts one more; names it while fewer than `shown` are named.
    pub fn add(&mut self, shown: usize, name: impl FnOnce() -> String) {
        self.count += 1;
        if self.named.len() < shown {
            self.named.push(name());
        }
    }

    /// The named ones, then how many more there are. Each is followed by `sep`, except one that
    /// ends a sentence of its own (a server's answer often does): a space then, as "'maxmemory'.；"
    /// reads as a slip.
    pub fn text(&self, sep: &str) -> String {
        let more = self.count.saturating_sub(self.named.len() as u64);
        let more = (more > 0).then(|| tr!(TRANSFER_MORE_NOT_LISTED, count = count(more)));
        let mut out = String::new();
        for item in self.named.iter().chain(more.as_ref()) {
            if !out.is_empty() {
                out.push_str(if ends_sentence(&out) { " " } else { sep });
            }
            out.push_str(item);
        }
        out
    }
}

/// `text` ends with a full stop (or a question or exclamation mark) of its own, as servers' answers
/// in English often do.
pub fn ends_sentence(text: &str) -> bool {
    text.trim_end().ends_with(['.', '!', '?'])
}

/// What goes between a sentence that ends with `text` and the next one: our own full stop, or only
/// a space when `text` has a stop of its own ("'maxmemory'.。" reads as a slip).
pub fn stop_after(text: &str) -> &'static str {
    if ends_sentence(text) {
        " "
    } else {
        trs!(TRANSFER_STOP)
    }
}

/// Shortens a statement for messages.
pub fn excerpt(sql: &str, max: usize) -> String {
    let one_line: String = sql.split_whitespace().collect::<Vec<_>>().join(" ");
    if one_line.chars().count() <= max {
        one_line
    } else {
        let mut s: String = one_line.chars().take(max).collect();
        s.push('…');
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_have_thousands_separators() {
        assert_eq!(count(0), "0");
        assert_eq!(count(999), "999");
        assert_eq!(count(1000), "1,000");
        assert_eq!(count(60_001), "60,001");
        assert_eq!(count(1_000_000), "1,000,000");
        assert_eq!(count(u64::MAX), "18,446,744,073,709,551,615");
    }

    /// Quitting after the page was loaded again (1.15.2): the jobs are known here, whoever
    /// started them, and nothing quits before they have cleaned up.
    #[tokio::test]
    async fn stopping_all_waits_for_the_clean_up_and_names_what_is_left() {
        let jobs = Arc::new(Jobs::default());
        let start = |id: &str, about: About, cleans_up: bool| {
            let job = Job::new(id, Arc::new(Quiet(Decision::Abort)));
            jobs.insert(job.clone(), about);
            let jobs = jobs.clone();
            let id = id.to_owned();
            crate::i18n::spawn(async move {
                job.cancelled().await;
                if !cleans_up {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(200)).await;
                jobs.remove(&id);
            });
        };
        start("a", About::writes("/tmp/a.csv"), true);
        start("b", About::reads("/tmp/b.sql"), true);
        let started = Instant::now();
        assert!(jobs.stop_all(Duration::from_secs(5)).await.is_empty());
        assert!(started.elapsed() >= Duration::from_millis(200), "waited for the clean-up");
        assert!(started.elapsed() < Duration::from_secs(4));

        start("stuck", About::writes("/tmp/half.csv"), false);
        start("c", About::reads("/tmp/b.sql"), true);
        let left = jobs.stop_all(Duration::from_millis(600)).await;
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].about.writes.as_deref(), Some("/tmp/half.csv"));
    }

    #[test]
    fn excerpts_are_one_line_and_bounded() {
        assert_eq!(excerpt("SELECT  1\n FROM t", 100), "SELECT 1 FROM t");
        assert_eq!(excerpt("零一二三四五", 3), "零一二…");
    }
}
