//! Scheduled tasks: what they are (`schedules.json`) and what happened to them
//! (`schedules/<id>.json`: the last run time dealt with, files written, the last 200 runs).
//! No passwords anywhere: a task names a connection and the run reads its saved password.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::files::{Output, Retention};
use super::plan::{Schedule, Span};
use crate::error::{DbError, DbResult};
use crate::transfer::export::Format;

pub const MAX_RUNS: usize = 200;
/// Recorded outputs per task beyond which the oldest are forgotten (not deleted).
pub const MAX_OUTPUTS: usize = 5000;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Task {
    #[serde(default)]
    pub id: String,
    pub name: String,
    pub enabled: bool,
    pub conn_id: String,
    pub action: Action,
    pub schedule: Schedule,
    /// Backups and exports; `None` for scripts.
    #[serde(default)]
    pub output: Option<OutputSpec>,
    #[serde(default)]
    pub created_at: i64,
    #[serde(default)]
    pub updated_at: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum Action {
    /// SQL: a dump (structure and data, or structure only; some tables or all). MongoDB:
    /// collections to JSON Lines (canonical Extended JSON). Redis: keys in DUMP format.
    Backup {
        /// Database (SQL, MongoDB); empty for Redis.
        #[serde(default)]
        database: String,
        /// PostgreSQL schema.
        #[serde(default)]
        schema: Option<String>,
        /// Tables / collections; `None` = all.
        #[serde(default)]
        tables: Option<Vec<String>>,
        #[serde(default)]
        structure_only: bool,
        /// Redis database number and `SCAN MATCH` pattern (empty = all keys).
        #[serde(default)]
        redis_db: Option<u32>,
        #[serde(default)]
        pattern: Option<String>,
        #[serde(default)]
        gzip: bool,
    },
    /// Runs a `.sql` file or a favorite on the connection.
    Script {
        #[serde(default)]
        database: Option<String>,
        source: ScriptSource,
        /// Go on after a failing statement (otherwise stop there).
        #[serde(default)]
        continue_on_error: bool,
        /// Production connections: the SHA-256 of the script the user confirmed. A different
        /// script stops the task until confirmed again.
        #[serde(default)]
        confirmed_hash: Option<String>,
        /// Dangerous statements found when it was confirmed, one line each as worded then.
        /// 1.9.0 and earlier read and show only these, so they stay plain strings: an older
        /// version must be able to load a file this version wrote.
        #[serde(default, deserialize_with = "danger_lines")]
        dangers: Vec<String>,
        /// 1.10.0 on: the same dangers as what was found, worded when shown (in the language
        /// of the moment). Shown instead of `dangers` when present; older versions ignore it.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        danger_items: Vec<DangerItem>,
        /// 1.12.0 on: a statement that can't be backed up first (tables can't be told, over
        /// the size limit, the backup failed) doesn't run. Tasks made from 1.12.0 on have it
        /// on; older tasks (field missing) off: they run as before, and the run record says
        /// what wasn't backed up either way. Older versions ignore it.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        require_backup: bool,
    },
    /// Runs a query and saves the result.
    Export {
        #[serde(default)]
        database: Option<String>,
        sql: String,
        format: Format,
        #[serde(default)]
        gzip: bool,
    },
}

/// A dangerous statement of a confirmed script, as found (1.10.0 on). The app only stores
/// and returns it; the UI words it (lib/scheduleScript.ts).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DangerItem {
    /// `update`, `delete`, `truncate`, `drop`.
    pub kind: String,
    /// `noWhere`, `alwaysTrue`, `truncate`, `dropTable`, `dropDatabase`, `dropSchema`.
    pub why: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub condition: Option<String>,
    #[serde(default)]
    pub targets: Vec<String>,
}

/// `dangers` holds strings. Builds of 1.10.0 before release stored objects there; those are
/// read as a short line (`DELETE t`) instead of making the whole file unreadable.
fn danger_lines<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<String>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Line {
        Text(String),
        Item(DangerItem),
    }
    let lines: Vec<Line> = Deserialize::deserialize(d)?;
    Ok(lines
        .into_iter()
        .map(|l| match l {
            Line::Text(t) => t,
            Line::Item(i) => {
                let verb = i.kind.to_uppercase();
                if i.targets.is_empty() {
                    verb
                } else {
                    format!("{verb} {}", i.targets.join(", "))
                }
            }
        })
        .collect())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum ScriptSource {
    File { path: String },
    Favorite { id: String },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OutputSpec {
    pub dir: String,
    pub template: String,
    pub retention: Retention,
}

impl Action {
    pub fn gzip(&self) -> bool {
        match self {
            Action::Backup { gzip, .. } | Action::Export { gzip, .. } => *gzip,
            Action::Script { .. } => false,
        }
    }

    pub fn database(&self) -> Option<&str> {
        match self {
            Action::Backup { database, .. } => Some(database.as_str()),
            Action::Script { database, .. } | Action::Export { database, .. } => {
                database.as_deref()
            }
        }
        .filter(|d| !d.is_empty())
    }

    pub fn label(&self) -> &'static str {
        match self {
            Action::Backup { .. } => trs!(SCHEDULE_BACKUP),
            Action::Script { .. } => trs!(SCHEDULE_RUN_SCRIPT),
            Action::Export { .. } => trs!(SCHEDULE_EXPORT_QUERY_RESULTS),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Trigger {
    Schedule,
    /// "立即运行".
    Manual,
    /// Catching up a missed run.
    CatchUp,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Status {
    Ok,
    Failed,
    Cancelled,
    /// The previous run was still going.
    Skipped,
    /// Due while the app was closed or the Mac asleep.
    Missed,
    /// Did not start: the script changed and needs confirming, the connection lost its saved
    /// password…
    Blocked,
}

/// An error as recorded (passwords scrubbed).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunError {
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
}

impl From<&DbError> for RunError {
    fn from(e: &DbError) -> Self {
        Self {
            message: e.message.clone(),
            detail: e.detail.clone(),
            hint: e.hint.clone(),
            code: e.code.clone(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunRecord {
    pub id: String,
    pub trigger: Trigger,
    pub status: Status,
    /// Unix milliseconds.
    pub started_at: i64,
    pub finished_at: i64,
    pub elapsed_ms: f64,
    /// The schedule time it was for (seconds), when it came from the schedule.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scheduled_for: Option<i64>,
    /// Bytes written (all files).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bytes: Option<u64>,
    /// Rows exported, statements run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rows: Option<u64>,
    /// Rows changed (scripts).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub affected: Option<u64>,
    #[serde(default)]
    pub files: Vec<String>,
    /// Old files removed by the retention policy.
    #[serde(default)]
    pub deleted: Vec<String>,
    #[serde(default)]
    pub notes: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<RunError>,
    /// Missed runs this record reports.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub missed: Option<Span>,
}

/// What the scheduler keeps per task.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskState {
    /// The last schedule time dealt with (run, skipped or reported missed), Unix seconds.
    pub cursor: i64,
    #[serde(default)]
    pub outputs: Vec<Output>,
    /// Newest last, at most [`MAX_RUNS`].
    #[serde(default)]
    pub runs: Vec<RunRecord>,
}

impl TaskState {
    pub fn push_run(&mut self, r: RunRecord) {
        self.runs.push(r);
        if self.runs.len() > MAX_RUNS {
            let extra = self.runs.len() - MAX_RUNS;
            self.runs.drain(..extra);
        }
    }

    pub fn last_run(&self) -> Option<&RunRecord> {
        self.runs
            .iter()
            .rev()
            .find(|r| !matches!(r.status, Status::Missed | Status::Skipped))
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct TasksFile {
    #[serde(default)]
    format: String,
    #[serde(default)]
    version: u32,
    #[serde(default)]
    tasks: Vec<Task>,
}

const FORMAT: &str = "db-client-schedules";

/// The files on disk. Writes go to a temporary file renamed over the old one.
pub struct Store {
    dir: PathBuf,
}

impl Store {
    pub fn new(data_dir: &Path) -> Self {
        Self {
            dir: data_dir.to_path_buf(),
        }
    }

    pub(super) fn tasks_path(&self) -> PathBuf {
        self.dir.join("schedules.json")
    }

    fn state_path(&self, id: &str) -> PathBuf {
        self.dir.join("schedules").join(format!("{id}.json"))
    }

    /// Tasks and their states. A damaged tasks file is kept aside as `.bak`.
    pub fn load(&self) -> (Vec<Task>, HashMap<String, TaskState>) {
        let path = self.tasks_path();
        let tasks = match crate::platform::read_file(&path) {
            Ok(b) => match serde_json::from_slice::<TasksFile>(&b) {
                Ok(f) => f.tasks,
                Err(e) => {
                    eprintln!("db-client: schedules.json unreadable ({e}); kept as .bak");
                    let _ = crate::platform::replace_file(&path, path.with_extension("json.bak"));
                    Vec::new()
                }
            },
            Err(_) => Vec::new(),
        };
        let states = tasks
            .iter()
            .map(|t| {
                let st = crate::platform::read_file(self.state_path(&t.id))
                    .ok()
                    .and_then(|b| serde_json::from_slice::<TaskState>(&b).ok())
                    .unwrap_or_else(|| TaskState {
                        cursor: t.updated_at.max(t.created_at),
                        ..Default::default()
                    });
                (t.id.clone(), st)
            })
            .collect();
        (tasks, states)
    }

    pub fn save_tasks(&self, tasks: &[Task]) -> DbResult<()> {
        let file = TasksFile {
            format: FORMAT.into(),
            version: 1,
            tasks: tasks.to_vec(),
        };
        write_atomic(&self.tasks_path(), &serde_json::to_vec_pretty(&file)?)
    }

    pub fn save_state(&self, id: &str, st: &TaskState) -> DbResult<()> {
        write_atomic(&self.state_path(id), &serde_json::to_vec(st)?)
    }

    pub fn delete_state(&self, id: &str) {
        let _ = std::fs::remove_file(self.state_path(id));
    }
}

fn write_atomic(path: &Path, bytes: &[u8]) -> DbResult<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension(format!(
        "{}.tmp",
        &uuid::Uuid::new_v4().simple().to_string()[..8]
    ));
    std::fs::write(&tmp, bytes)?;
    crate::platform::replace_file(&tmp, path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schedule::plan::IntervalUnit;

    #[test]
    fn script_dangers_old_and_new() {
        // 1.9.0 saved lines only; they load as they are and are written back the same way.
        let old = r#"{"type":"script","source":{"type":"file","path":"/a.sql"},"continueOnError":false,"confirmedHash":"h","dangers":["DELETE t：没有 WHERE 条件，会删除整张表"]}"#;
        let a: Action = serde_json::from_str(old).unwrap();
        let Action::Script {
            dangers,
            danger_items,
            ..
        } = &a
        else {
            panic!()
        };
        assert_eq!(dangers, &vec!["DELETE t：没有 WHERE 条件，会删除整张表".to_string()]);
        assert!(danger_items.is_empty());
        let back = serde_json::to_string(&a).unwrap();
        assert!(back.contains("\"dangers\":[\"DELETE t："), "{back}");
        assert!(!back.contains("dangerItems"), "{back}");

        // 1.10.0: the lines plus what was found.
        let new = r#"{"type":"script","source":{"type":"file","path":"/a.sql"},"continueOnError":false,"dangers":["UPDATE t: the condition 1=1 is always true","DROP s.x: drops the table"],"dangerItems":[{"kind":"update","why":"alwaysTrue","condition":"1=1","targets":["t"]},{"kind":"drop","why":"dropTable","targets":["s.x"]}]}"#;
        let b: Action = serde_json::from_str(new).unwrap();
        let Action::Script {
            dangers,
            danger_items,
            ..
        } = &b
        else {
            panic!()
        };
        assert_eq!(dangers.len(), 2);
        assert_eq!(
            danger_items[0],
            DangerItem {
                kind: "update".into(),
                why: "alwaysTrue".into(),
                condition: Some("1=1".into()),
                targets: vec!["t".into()]
            }
        );
        assert_eq!(danger_items[1].condition, None);
        let back: Action = serde_json::from_str(&serde_json::to_string(&b).unwrap()).unwrap();
        assert_eq!(back, b);

        // Builds before release stored objects in `dangers`: still readable, as short lines.
        let pre = r#"{"type":"script","source":{"type":"file","path":"/a.sql"},"dangers":[{"kind":"delete","why":"noWhere","targets":["t","u"]},{"kind":"truncate","why":"truncate","targets":[]}]}"#;
        let c: Action = serde_json::from_str(pre).unwrap();
        let Action::Script { dangers, .. } = &c else {
            panic!()
        };
        assert_eq!(dangers, &vec!["DELETE t, u".to_string(), "TRUNCATE".to_string()]);
    }

    /// The task file as 1.9.0 reads it: `schedule/model.rs` there, with `dangers` as
    /// strings. The other types it uses (schedule, output, retention, export format) have not
    /// changed their saved form since, so the current ones stand in for them.
    mod v190 {
        use super::super::{OutputSpec, Schedule, ScriptSource};
        use crate::transfer::export::Format;
        use serde::Deserialize;

        #[derive(Debug, Deserialize)]
        pub struct TasksFile {
            #[serde(default)]
            pub format: String,
            #[serde(default)]
            pub version: u32,
            #[serde(default)]
            pub tasks: Vec<Task>,
        }

        #[derive(Debug, Deserialize)]
        #[serde(rename_all = "camelCase")]
        #[allow(dead_code)]
        pub struct Task {
            #[serde(default)]
            pub id: String,
            pub name: String,
            pub enabled: bool,
            pub conn_id: String,
            pub action: Action,
            pub schedule: Schedule,
            #[serde(default)]
            pub output: Option<OutputSpec>,
            #[serde(default)]
            pub created_at: i64,
            #[serde(default)]
            pub updated_at: i64,
        }

        #[derive(Debug, Deserialize)]
        #[serde(
            tag = "type",
            rename_all = "camelCase",
            rename_all_fields = "camelCase"
        )]
        #[allow(dead_code)]
        pub enum Action {
            Backup {
                #[serde(default)]
                database: String,
                #[serde(default)]
                schema: Option<String>,
                #[serde(default)]
                tables: Option<Vec<String>>,
                #[serde(default)]
                structure_only: bool,
                #[serde(default)]
                redis_db: Option<u32>,
                #[serde(default)]
                pattern: Option<String>,
                #[serde(default)]
                gzip: bool,
            },
            Script {
                #[serde(default)]
                database: Option<String>,
                source: ScriptSource,
                #[serde(default)]
                continue_on_error: bool,
                #[serde(default)]
                confirmed_hash: Option<String>,
                #[serde(default)]
                dangers: Vec<String>,
            },
            Export {
                #[serde(default)]
                database: Option<String>,
                sql: String,
                format: Format,
                #[serde(default)]
                gzip: bool,
            },
        }
    }

    /// 1.11.0: the script action as 1.10.0 left it (`danger_items` added); it
    /// doesn't know `requireBackup` (1.12.0).
    mod v111 {
        use super::super::{DangerItem, ScriptSource};
        use serde::Deserialize;

        #[derive(Debug, Deserialize)]
        pub struct TasksFile {
            #[serde(default)]
            pub tasks: Vec<Task>,
        }

        #[derive(Debug, Deserialize)]
        #[serde(rename_all = "camelCase")]
        #[allow(dead_code)]
        pub struct Task {
            #[serde(default)]
            pub id: String,
            pub name: String,
            pub enabled: bool,
            pub conn_id: String,
            pub action: Action,
        }

        #[derive(Debug, Deserialize)]
        #[serde(tag = "type", rename_all = "camelCase", rename_all_fields = "camelCase")]
        #[allow(dead_code)]
        pub enum Action {
            Backup {},
            Script {
                #[serde(default)]
                database: Option<String>,
                source: ScriptSource,
                #[serde(default)]
                continue_on_error: bool,
                #[serde(default)]
                confirmed_hash: Option<String>,
                #[serde(default)]
                dangers: Vec<String>,
                #[serde(default)]
                danger_items: Vec<DangerItem>,
            },
            Export {},
        }
    }

    #[test]
    fn version_1_11_0_reads_require_backup_and_old_tasks_keep_running() {
        let dir = std::env::temp_dir().join(format!("dbclient-sched111-{}", uuid::Uuid::new_v4()));
        let store = Store::new(&dir);
        let mut script = task("n112_script");
        script.action = Action::Script {
            database: None,
            source: ScriptSource::File { path: "/n112/a.sql".into() },
            continue_on_error: true,
            confirmed_hash: None,
            dangers: vec![],
            danger_items: vec![],
            require_backup: true,
        };
        store.save_tasks(&[script.clone()]).unwrap();
        let raw = std::fs::read_to_string(dir.join("schedules.json")).unwrap();
        let mut v: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(v["tasks"][0]["action"]["requireBackup"], true, "{raw}");
        let old: v111::TasksFile = serde_json::from_str(&raw).unwrap_or_else(|e| panic!("1.11.0 can't read schedules.json: {e}"));
        let v111::Action::Script { continue_on_error, .. } = &old.tasks[0].action else { panic!("{:?}", old.tasks[0].action) };
        assert!(*continue_on_error);
        // A task 1.11.0 wrote (no field): off, it runs as before.
        if let Some(a) = v["tasks"][0]["action"].as_object_mut() {
            a.remove("requireBackup");
        }
        std::fs::write(dir.join("schedules.json"), serde_json::to_vec(&v).unwrap()).unwrap();
        let (again, _) = store.load();
        let Action::Script { require_backup, .. } = &again[0].action else { panic!() };
        assert!(!require_backup);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn version_1_9_0_reads_what_this_version_writes() {
        let dir = std::env::temp_dir().join(format!("dbclient-sched190-{}", uuid::Uuid::new_v4()));
        let store = Store::new(&dir);
        let mut script = task("n110_script");
        script.action = Action::Script {
            database: Some("shop".into()),
            source: ScriptSource::File {
                path: "/n110/a.sql".into(),
            },
            continue_on_error: false,
            confirmed_hash: Some("h".into()),
            dangers: vec!["DELETE t: no WHERE condition".into()],
            danger_items: vec![DangerItem {
                kind: "delete".into(),
                why: "noWhere".into(),
                condition: None,
                targets: vec!["t".into()],
            }],
            require_backup: true,
        };
        let mut export = task("n110_export");
        export.action = Action::Export {
            database: None,
            sql: "select 1".into(),
            format: Format::Csv,
            gzip: false,
        };
        let tasks = vec![task("n110_backup"), script, export];
        store.save_tasks(&tasks).unwrap();

        let bytes = std::fs::read(dir.join("schedules.json")).unwrap();
        let old: v190::TasksFile = serde_json::from_slice(&bytes)
            .unwrap_or_else(|e| panic!("1.9.0 can't read schedules.json: {e}"));
        assert_eq!(old.format, "db-client-schedules");
        assert_eq!(old.version, 1);
        let ids: Vec<&str> = old.tasks.iter().map(|t| t.id.as_str()).collect();
        assert_eq!(ids, ["n110_backup", "n110_script", "n110_export"]);
        let v190::Action::Script { dangers, .. } = &old.tasks[1].action else {
            panic!("{:?}", old.tasks[1].action)
        };
        assert_eq!(dangers, &vec!["DELETE t: no WHERE condition".to_string()]);

        // And this version loads it back with the structured part intact.
        let (again, _) = store.load();
        assert_eq!(again, tasks);
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn task(id: &str) -> Task {
        Task {
            id: id.into(),
            name: "nightly".into(),
            enabled: true,
            conn_id: "c1".into(),
            action: Action::Backup {
                database: "shop".into(),
                schema: None,
                tables: None,
                structure_only: false,
                redis_db: None,
                pattern: None,
                gzip: true,
            },
            schedule: Schedule::Interval {
                every: 1,
                unit: IntervalUnit::Minutes,
                anchor: 0,
            },
            output: Some(OutputSpec {
                dir: "/tmp/x".into(),
                template: "{db}_{yyyyMMdd_HHmm}.sql".into(),
                retention: Retention::Count { n: 7 },
            }),
            created_at: 5,
            updated_at: 6,
        }
    }

    fn record(i: usize) -> RunRecord {
        RunRecord {
            id: i.to_string(),
            trigger: Trigger::Schedule,
            status: Status::Ok,
            started_at: i as i64,
            finished_at: i as i64,
            elapsed_ms: 1.0,
            scheduled_for: None,
            bytes: None,
            rows: None,
            affected: None,
            files: vec![],
            deleted: vec![],
            notes: vec![],
            error: None,
            missed: None,
        }
    }

    #[test]
    fn keeps_200_runs() {
        let mut st = TaskState::default();
        for i in 0..250 {
            st.push_run(record(i));
        }
        assert_eq!(st.runs.len(), MAX_RUNS);
        assert_eq!(st.runs[0].id, "50");
        assert_eq!(st.last_run().unwrap().id, "249");
    }

    #[test]
    fn round_trips_and_survives_damage() {
        let dir = std::env::temp_dir().join(format!("dbclient-sched-{}", uuid::Uuid::new_v4()));
        let store = Store::new(&dir);
        let t = task("a");
        store.save_tasks(std::slice::from_ref(&t)).unwrap();
        let mut st = TaskState {
            cursor: 42,
            ..Default::default()
        };
        st.push_run(record(1));
        store.save_state("a", &st).unwrap();
        let (tasks, states) = store.load();
        assert_eq!(tasks, vec![t.clone()]);
        assert_eq!(states["a"], st);
        // No password field anywhere in the file.
        let text = std::fs::read_to_string(dir.join("schedules.json")).unwrap();
        assert!(!text.to_lowercase().contains("password"));
        assert!(text.contains("\"format\": \"db-client-schedules\""));
        // A task without a state file starts from its last change.
        store.delete_state("a");
        assert_eq!(store.load().1["a"].cursor, 6);
        std::fs::write(dir.join("schedules.json"), b"{ not json").unwrap();
        assert!(store.load().0.is_empty());
        assert!(dir.join("schedules.json.bak").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
