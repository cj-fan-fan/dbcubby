//! Running one task: backups, scripts and query exports through the existing dump / export
//! / SQL file code, on a connection of the task's own opened with the saved password.
//!
//! Files are written under a hidden temporary name in the output folder, compressed when
//! asked, flushed to disk and only then renamed to the real name: a failed or stopped run (a
//! full disk included) leaves no file that looks like a finished backup. Afterwards the
//! retention policy removes old files, choosing only among the files this task recorded
//! writing whose names still fit the template.

use std::fs::File;
use std::io::{BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use sha2::{Digest, Sha256};

use super::files::{self, Output, Vars};
use super::model::{Action, ScriptSource, Task};
use super::time::{local_parts, Tz};
use crate::drivers::document::CollectionKind;
use crate::drivers::redis::dump::DumpMode;
use crate::drivers::{AnyConnection, DbKind};
use crate::error::{DbError, DbResult};
use crate::platform::{self, names::Distinct};
use crate::state::{AppState, SavedPair};
use crate::store::config::{ConnectionConfig, Environment};
use crate::store::secret;
use crate::transfer::dump::{self, Content, DumpRequest};
use crate::transfer::export::{self, Format, Output as ExportOutput, Source};
use crate::transfer::job::{self, Job};
use crate::transfer::mongo::{self, Ejson, MongoExport, MongoSource};
use crate::transfer::redis::{self as redis_file, RedisExport};
use crate::transfer::sqlfile::{self, SqlFileRequest};

/// Less free space than this in the output folder: do not start.
pub const MIN_FREE_BYTES: u64 = 16 * 1024 * 1024;

/// What a successful run produced.
#[derive(Debug, Default, Clone)]
pub struct Outcome {
    pub rows: Option<u64>,
    pub affected: Option<u64>,
    pub bytes: Option<u64>,
    /// New files, recorded for later retention.
    pub files: Vec<Output>,
    pub deleted: Vec<String>,
    /// Recorded before under another spelling of the name of a file written now (`Foo` and
    /// `foo` on a disk that ignores letter case): the old file is gone, only its record is left.
    pub replaced: Vec<String>,
    pub notes: Vec<String>,
}

impl Outcome {
    /// Brings the task's list of written files up to date.
    pub fn record(&self, outputs: &mut Vec<Output>) {
        outputs.retain(|f| {
            !self.deleted.contains(&f.path)
                && !self.replaced.contains(&f.path)
                && !self.files.iter().any(|n| n.path == f.path)
        });
        outputs.extend(self.files.iter().cloned());
    }
}

/// Whether a connection can have scheduled tasks: it must not need a password typed by hand.
pub fn schedulable(cfg: &ConnectionConfig) -> Result<(), String> {
    if cfg.kind == DbKind::Sqlite || cfg.save_password {
        Ok(())
    } else {
        Err(tr!(SCHEDULE_CONNECTION_NAME_HAS_NO_SAVED, name = cfg.name))
    }
}

/// SHA-256 of a script, hex.
pub fn hash(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// The script a task runs: its text and hash.
pub fn script_text(state: &AppState, source: &ScriptSource) -> DbResult<(Vec<u8>, String)> {
    let bytes = match source {
        ScriptSource::File { path } => std::fs::read(path)
            .map_err(|e| DbError::query(tr!(SCHEDULE_CANT_READ_SCRIPT_FILE_PATH, path, e)))?,
        ScriptSource::Favorite { id } => state
            .favorites
            .list()
            .into_iter()
            .find(|f| &f.id == id)
            .map(|f| f.statement.into_bytes())
            .ok_or_else(|| DbError::query(trs!(SCHEDULE_FAVORITE_QUERY_WAS_DELETED)))?,
    };
    let h = hash(&bytes);
    Ok((bytes, h))
}

/// The production check for scripts: the script must be the one the user confirmed.
pub fn check_confirmed(cfg: &ConnectionConfig, task: &Task, current_hash: &str) -> DbResult<()> {
    let Action::Script { confirmed_hash, .. } = &task.action else {
        return Ok(());
    };
    if cfg.environment != Environment::Prod {
        return Ok(());
    }
    if confirmed_hash.as_deref() != Some(current_hash) {
        let mut e = DbError::query(trs!(SCHEDULE_SCRIPT_CHANGED_MUST_CONFIRMED_AGAIN))
            .with_hint(trs!(SCHEDULE_OPEN_TASK_SCHEDULED_TASKS_REVIEW));
        e.code = Some("SCRIPT_CHANGED".into());
        return Err(e);
    }
    Ok(())
}

/// Free bytes on the volume of `dir`.
pub fn free_space(dir: &Path) -> Option<u64> {
    crate::platform::free_space(dir)
}

fn disk_full(e: &DbError, dir: &Path) -> bool {
    let text = format!("{} {}", e.message, e.detail.as_deref().unwrap_or(""));
    crate::platform::says_disk_full(&text)
        || free_space(dir).is_some_and(|f| f < MIN_FREE_BYTES)
}

fn disk_full_error(dir: &Path) -> DbError {
    let free = free_space(dir)
        .map(|f| {
            tr!(
                SCHEDULE_MB_LEFT,
                mb = format!("{:.1}", f as f64 / 1_048_576.0)
            )
        })
        .unwrap_or_default();
    let mut e = DbError::query(tr!(
        SCHEDULE_NOT_ENOUGH_DISK_SPACE_FREE,
        free,
        dir = dir.display()
    ));
    e.hint = Some(trs!(SCHEDULE_UNFINISHED_FILE_WAS_DELETED_SO).into());
    e.code = Some("DISK_FULL".into());
    e
}

/// A file being written: removed on drop unless finished.
struct Pending {
    tmp: PathBuf,
    gz_tmp: Option<PathBuf>,
    target: PathBuf,
    done: bool,
}

impl Pending {
    fn new(dir: &Path, name: &str, gzip: bool) -> Self {
        let tag = uuid::Uuid::new_v4().simple().to_string();
        let tmp = dir.join(format!(".{name}.{}.part", &tag[..8]));
        Self {
            gz_tmp: gzip.then(|| dir.join(format!(".{name}.{}.gz.part", &tag[..8]))),
            tmp,
            target: dir.join(name),
            done: false,
        }
    }

    /// Compresses (when asked), flushes and renames into place; returns the size.
    fn finish(mut self) -> DbResult<u64> {
        let io =
            |e: std::io::Error, what: &str| DbError::query(tr!(SCHEDULE_WHAT_FAILED_E, what, e));
        let ready = match &self.gz_tmp {
            Some(gz) => {
                let src = File::open(&self.tmp)
                    .map_err(|e| io(e, trs!(SCHEDULE_READING_TEMPORARY_FILE)))?;
                let out =
                    File::create(gz).map_err(|e| io(e, trs!(SCHEDULE_CREATING_COMPRESSED_FILE)))?;
                let mut enc = flate2::write::GzEncoder::new(
                    BufWriter::with_capacity(256 * 1024, out),
                    flate2::Compression::default(),
                );
                std::io::copy(&mut BufReader::with_capacity(256 * 1024, src), &mut enc)
                    .map_err(|e| io(e, trs!(SCHEDULE_COMPRESSING)))?;
                let w = enc
                    .finish()
                    .map_err(|e| io(e, trs!(SCHEDULE_COMPRESSING)))?;
                let f = w
                    .into_inner()
                    .map_err(|e| io(e.into_error(), trs!(SCHEDULE_WRITING_COMPRESSED_FILE)))?;
                f.sync_all()
                    .map_err(|e| io(e, trs!(SCHEDULE_WRITING_DISK)))?;
                let _ = std::fs::remove_file(&self.tmp);
                gz.clone()
            }
            None => {
                // Open for writing: Windows flushes no other handle.
                std::fs::OpenOptions::new()
                    .write(true)
                    .open(&self.tmp)
                    .and_then(|f| f.sync_all())
                    .map_err(|e| io(e, trs!(SCHEDULE_WRITING_DISK)))?;
                self.tmp.clone()
            }
        };
        crate::platform::replace_file(&ready, &self.target).map_err(|e| io(e, trs!(SCHEDULE_RENAMING)))?;
        self.done = true;
        Ok(std::fs::metadata(&self.target)
            .map(|m| m.len())
            .unwrap_or(0))
    }
}

impl Drop for Pending {
    fn drop(&mut self) {
        if !self.done {
            let _ = std::fs::remove_file(&self.tmp);
            if let Some(gz) = &self.gz_tmp {
                let _ = std::fs::remove_file(gz);
            }
        }
    }
}

/// Everything a run needs besides the app state.
pub struct RunCtx<'a> {
    pub task: &'a Task,
    /// Files this task wrote before (retention, and which existing names it may replace).
    pub outputs: &'a [Output],
    /// Unix seconds; names the files.
    pub started: i64,
    pub tz: &'a dyn Tz,
    pub job: Arc<Job>,
    /// Where a favorite is written for the SQL file runner.
    pub temp_dir: PathBuf,
}

/// Runs the task. Errors have passwords scrubbed.
pub async fn execute(state: &AppState, ctx: &RunCtx<'_>) -> DbResult<Outcome> {
    let task = ctx.task;
    let cfg = state
        .store
        .get(&task.conn_id)
        .await
        .map_err(|_| DbError::query(trs!(SCHEDULE_TASKS_CONNECTION_WAS_DELETED)))?;
    schedulable(&cfg).map_err(DbError::query)?;
    // Its settings and passwords as they are now, read together; everything below is about them.
    let failed = |mut e: DbError| {
        e.message = tr!(SCHEDULE_CONNECTION_FAILED_MESSAGE, message = secret::server_error(&e.message));
        e.detail = e.detail.map(|d| secret::server_error(&d));
        e
    };
    let saved = state.saved_with(&task.conn_id, false).await.map_err(failed)?;
    let cfg = &saved.0;
    schedulable(cfg).map_err(DbError::query)?;
    // Scripts: confirmed on production before anything is opened.
    let script = match &task.action {
        Action::Script { source, .. } => {
            let (bytes, h) = script_text(state, source)?;
            check_confirmed(cfg, task, &h)?;
            Some(bytes)
        }
        _ => None,
    };
    let out_dir = match &task.output {
        Some(o) => {
            let dir = PathBuf::from(&o.dir);
            if !dir.is_dir() {
                return Err(DbError::query(tr!(
                    SCHEDULE_OUTPUT_FOLDER_DOESNT_EXIST_DIR,
                    dir = o.dir
                )));
            }
            if free_space(&dir).is_some_and(|f| f < MIN_FREE_BYTES) {
                return Err(disk_full_error(&dir));
            }
            Some(dir)
        }
        None => None,
    };
    let (conn, secrets) = state
        .open_pair(&saved, task.action.database())
        .await
        .map_err(failed)?;
    let r = run_action(state, &saved, &conn, ctx, out_dir.as_deref(), script.as_deref()).await;
    let _ = conn.base().close().await;
    let mut outcome = r.map_err(|e| {
        let e = match &out_dir {
            Some(d) if !job::is_cancel(&e) && disk_full(&e, d) => {
                let mut full = disk_full_error(d);
                full.detail = Some(e.message.clone());
                full
            }
            _ => e,
        };
        let e = scrub(e, cfg.kind, &secrets);
        match &script {
            Some(bytes) => scrub_quoted(e, cfg.kind, bytes),
            None => e,
        }
    })?;
    if let (Some(o), Some(dir)) = (&task.output, &out_dir) {
        let template = files::effective(&o.template, task.action.gzip());
        retain(dir, &template, &vars_of(cfg, task), o.retention, ctx.started, ctx.outputs, &mut outcome);
    }
    Ok(outcome)
}

/// Retention: deletes the old `outputs` the policy gives up, never a file of this run.
fn retain(
    dir: &Path,
    template: &str,
    vars: &Vars,
    retention: files::Retention,
    started: i64,
    outputs: &[Output],
    outcome: &mut Outcome,
) {
    // Which files were written just now, by the files themselves: an old record can lead to
    // one of them under another spelling or through a link.
    let written: std::io::Result<Vec<_>> =
        outcome.files.iter().map(|f| platform::file_id(&f.path)).collect();
    let is_new = |old: &Output| {
        outcome.files.iter().any(|f| f.path == old.path)
            || matches!((&written, platform::file_id(&old.path)), (Ok(w), Ok(id)) if w.contains(&id))
    };
    let (replaced, mut all): (Vec<Output>, Vec<Output>) =
        outputs.iter().cloned().partition(is_new);
    outcome.replaced = replaced.into_iter().map(|f| f.path).collect();
    all.extend(outcome.files.iter().cloned());
    for old in files::expired(&all, retention, started) {
        if outcome.files.iter().any(|f| f.path == old.path) {
            continue;
        }
        if safe_to_delete(dir, template, vars, Path::new(&old.path)) {
            // Not known which file it is, so it may be the new one: left for next time.
            let unknown = written
                .as_ref()
                .err()
                .map(ToString::to_string)
                .or_else(|| platform::file_id(&old.path).err().map(|e| e.to_string()));
            if let Some(e) = unknown {
                outcome.notes.push(tr!(SCHEDULE_OLD_FILE_PATH_UNKNOWN, path = old.path, e));
                continue;
            }
            match std::fs::remove_file(&old.path) {
                Ok(()) => outcome.deleted.push(old.path.clone()),
                Err(e) => outcome.notes.push(tr!(
                    SCHEDULE_COULDNT_DELETE_OLD_FILE_PATH,
                    path = old.path,
                    e
                )),
            }
        } else if Path::new(&old.path).exists() {
            outcome
                .notes
                .push(tr!(SCHEDULE_OLD_FILE_PATH_NO_LONGER, path = old.path));
        }
    }
}

/// Only a regular file (not a link) directly in the output folder whose name this task's
/// template produces.
pub fn safe_to_delete(dir: &Path, template: &str, vars: &Vars, path: &Path) -> bool {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return false;
    };
    if !meta.file_type().is_file() {
        return false;
    }
    let (Some(parent), Some(name)) = (path.parent(), path.file_name().and_then(|n| n.to_str()))
    else {
        return false;
    };
    let same_dir = match (parent.canonicalize(), dir.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    };
    same_dir && files::matches(template, vars, name).is_some()
}

pub fn vars_of(cfg: &ConnectionConfig, task: &Task) -> Vars {
    let db = match &task.action {
        Action::Backup {
            redis_db: Some(n), ..
        } if cfg.kind == DbKind::Redis => format!("db{n}"),
        a => a
            .database()
            .map(str::to_owned)
            .or_else(|| cfg.database.clone())
            .or_else(|| {
                cfg.file_path.as_deref().map(|p| {
                    Path::new(p)
                        .file_stem()
                        .map(|s| s.to_string_lossy().into_owned())
                        .unwrap_or_default()
                })
            })
            .unwrap_or_default(),
    };
    Vars {
        conn: cfg.name.clone(),
        db,
        task: task.name.clone(),
    }
}

/// A run's error as it is kept: none of its text when it holds one of the connection's own
/// passwords (`secrets`), only its code; else the server's words without what they repeat of
/// the input ([`secret::server_error`]). The password rules don't read a server's words.
fn scrub(mut e: DbError, _kind: DbKind, secrets: &[String]) -> DbError {
    let holds = |t: &str| secrets.iter().any(|s| s.chars().count() >= 3 && t.contains(s.as_str()));
    if holds(&e.message) || e.detail.as_deref().is_some_and(holds) || e.hint.as_deref().is_some_and(holds) {
        return not_kept(e);
    }
    e.message = secret::server_error(&e.message);
    e.detail = e.detail.map(|d| secret::server_error(&d));
    e.hint = e.hint.map(|h| secret::server_error(&h));
    e
}

/// The error of a script that may hold a password ([`secret::has_secret`]) keeps only its code:
/// the server's message may quote any part of the script (`near "…"`).
fn scrub_quoted(e: DbError, kind: DbKind, script: &[u8]) -> DbError {
    let text = crate::transfer::encoding::of_bytes(script).decode(script).0;
    if secret::has_secret(kind, &text) {
        return not_kept(e);
    }
    e
}

fn not_kept(mut e: DbError) -> DbError {
    e.message = secret::NOT_KEPT.to_owned();
    e.detail = None;
    e.hint = None;
    e.data = None;
    e
}

/// The target file of one output, refusing to replace a file this task did not write.
fn target(
    dir: &Path,
    ctx: &RunCtx<'_>,
    vars: &Vars,
    coll: Option<&str>,
    gzip: bool,
    names: &mut Distinct,
) -> DbResult<(String, Pending)> {
    let o = ctx.task.output.as_ref().expect("output");
    let name = files::render_distinct(
        &files::effective(&o.template, gzip),
        vars,
        coll,
        &local_parts(ctx.tz, ctx.started),
        names,
    )
    .map_err(DbError::query)?;
    let path = dir.join(&name);
    if path.exists() && !ctx.outputs.iter().any(|f| Path::new(&f.path) == path) {
        return Err(DbError::query(tr!(
            SCHEDULE_OUTPUT_FOLDER_ALREADY_HAS_NAME,
            name
        )));
    }
    Ok((name.clone(), Pending::new(dir, &name, gzip)))
}

async fn run_action(
    state: &AppState,
    saved: &SavedPair,
    conn: &AnyConnection,
    ctx: &RunCtx<'_>,
    dir: Option<&Path>,
    script: Option<&[u8]>,
) -> DbResult<Outcome> {
    let cfg = &saved.0;
    let task = ctx.task;
    let job = &ctx.job;
    let vars = vars_of(cfg, task);
    let mut outcome = Outcome::default();
    let mut names = Distinct::default();
    let finish = |pending: Pending, group: &str, outcome: &mut Outcome| -> DbResult<()> {
        let path = pending.target.to_string_lossy().into_owned();
        let size = pending.finish()?;
        outcome.bytes = Some(outcome.bytes.unwrap_or(0) + size);
        outcome.files.push(Output {
            path,
            at: ctx.started,
            group: group.to_owned(),
            size,
        });
        Ok(())
    };
    match &task.action {
        Action::Backup {
            database,
            schema,
            tables,
            structure_only,
            redis_db,
            pattern,
            gzip,
        } => {
            let dir = dir.ok_or_else(|| DbError::query(trs!(SCHEDULE_NO_OUTPUT_FOLDER_CHOSEN)))?;
            match cfg.kind {
                DbKind::Postgres | DbKind::Mysql | DbKind::Sqlite => {
                    let rel = conn.relational()?.clone();
                    let (_, pending) = target(dir, ctx, &vars, None, *gzip, &mut names)?;
                    let req = DumpRequest {
                        database: database.clone(),
                        schema: schema.clone(),
                        tables: tables.clone().filter(|t| !t.is_empty()),
                        content: if *structure_only {
                            Content::Structure
                        } else {
                            Content::Both
                        },
                        path: pending.tmp.to_string_lossy().into_owned(),
                        drop_existing: false,
                        rows_per_insert: 100,
                    };
                    let s = dump::run_scheduled(rel, cfg.kind, &req, job).await?;
                    outcome.rows = Some(s.rows);
                    outcome.notes.extend(s.notes);
                    finish(pending, "", &mut outcome)?;
                }
                DbKind::Mongodb => {
                    let doc = conn.document()?;
                    let client = doc.mongo_client().ok_or_else(|| {
                        DbError::unsupported(trs!(SCHEDULE_NOT_MONGODB_CONNECTION))
                    })?;
                    let colls: Vec<String> = match tables.as_ref().filter(|t| !t.is_empty()) {
                        Some(t) => t.clone(),
                        None => doc
                            .list_collections(database, false)
                            .await?
                            .into_iter()
                            .filter(|c| {
                                c.kind != CollectionKind::View && !c.name.starts_with("system.")
                            })
                            .map(|c| c.name)
                            .collect(),
                    };
                    if colls.is_empty() {
                        return Err(DbError::query(tr!(
                            SCHEDULE_DATABASE_DATABASE_HAS_NO_COLLECTIONS,
                            database
                        )));
                    }
                    let mut rows = 0;
                    // Write every collection first, then rename them all: a failure halfway
                    // leaves none of this run's files.
                    let mut ready = Vec::new();
                    for (i, coll) in colls.iter().enumerate() {
                        job.update(true, |p| {
                            p.items_done = i as u32;
                            p.items_total = colls.len() as u32;
                        });
                        let (_, pending) = target(dir, ctx, &vars, Some(coll), *gzip, &mut names)?;
                        let req = MongoExport {
                            source: MongoSource::Collection {
                                database: database.clone(),
                                collection: coll.clone(),
                                filter: None,
                                sort: None,
                                projection: None,
                            },
                            format: Format::Jsonl,
                            path: pending.tmp.to_string_lossy().into_owned(),
                            ejson: Ejson::Canonical,
                            csv: None,
                        };
                        let s = mongo::export(client.clone(), &req, job).await?;
                        rows += s.rows;
                        ready.push((pending, coll.clone()));
                    }
                    for (pending, coll) in ready {
                        finish(pending, &coll, &mut outcome)?;
                    }
                    outcome.rows = Some(rows);
                }
                DbKind::Redis => {
                    let kv = conn.key_value()?.clone();
                    let (_, pending) = target(dir, ctx, &vars, None, *gzip, &mut names)?;
                    let version = conn.base().server_version().await.unwrap_or_default();
                    let req = RedisExport {
                        db: redis_db.unwrap_or(0),
                        keys: Vec::new(),
                        pattern: pattern.clone().filter(|p| !p.is_empty()),
                        mode: DumpMode::Dump,
                        path: pending.tmp.to_string_lossy().into_owned(),
                    };
                    let s = redis_file::export(kv, format!("{} · {version}", cfg.name), &req, job)
                        .await?;
                    outcome.rows = Some(s.rows);
                    outcome.notes.extend(s.notes);
                    finish(pending, "", &mut outcome)?;
                }
            }
        }
        Action::Script {
            source,
            continue_on_error,
            database,
            require_backup,
            ..
        } => {
            let rel = conn.relational()?.clone();
            let bytes = script.unwrap_or_default();
            // A favorite goes through the same file runner.
            let (path, temp) = match source {
                ScriptSource::File { path } => (path.clone(), None),
                ScriptSource::Favorite { .. } => {
                    std::fs::create_dir_all(&ctx.temp_dir)?;
                    let p = ctx
                        .temp_dir
                        .join(format!("favorite-{}.sql", uuid::Uuid::new_v4().simple()));
                    let mut f = File::create(&p)?;
                    f.write_all(bytes)?;
                    (p.to_string_lossy().into_owned(), Some(p))
                }
            };
            let file = match source {
                ScriptSource::File { path } => Path::new(path).file_name().map(|f| f.to_string_lossy().into_owned()).unwrap_or_default(),
                ScriptSource::Favorite { .. } => task.name.clone(),
            };
            let req = SqlFileRequest {
                path,
                encoding: None,
                skip_errors: *continue_on_error,
                ask_encoding: false,
            };
            // The backup before changes, as for "Run SQL File": nobody to
            // ask, so the task's setting decides; what wasn't backed up goes in the record.
            let hook = crate::commands::backup::FileHook::new(
                state,
                saved.clone(),
                rel.clone(),
                database.clone(),
                crate::backup::before::Choice::Auto,
                file,
                Some(job.clone()),
                false,
                *require_backup,
            )
            .for_task(&task.id);
            let r = sqlfile::run_hooked(rel, cfg.kind, &req, job, Some(&hook)).await;
            if let Some(t) = temp {
                let _ = std::fs::remove_file(t);
            }
            let s = r?;
            outcome.rows = Some(s.rows);
            outcome.affected = s.affected;
            outcome.notes.extend(s.notes);
        }
        Action::Export {
            sql, format, gzip, ..
        } => {
            let dir = dir.ok_or_else(|| DbError::query(trs!(SCHEDULE_NO_OUTPUT_FOLDER_CHOSEN)))?;
            export::check_rerunnable(cfg.kind, sql)?;
            let rel = conn.relational()?.clone();
            let (_, pending) = target(dir, ctx, &vars, None, *gzip, &mut names)?;
            let out = ExportOutput {
                format: *format,
                path: pending.tmp.to_string_lossy().into_owned(),
                csv: None,
                json: None,
                sql: None,
            };
            let s = export::run(
                rel,
                cfg.kind,
                &Source::Query { sql: sql.clone() },
                &out,
                job,
            )
            .await?;
            outcome.rows = Some(s.rows);
            outcome.notes.extend(s.notes);
            finish(pending, "", &mut outcome)?;
        }
    }
    Ok(outcome)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pending_files_never_survive_a_failure() {
        let dir = std::env::temp_dir().join(format!("dbclient-pend-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        {
            let p = Pending::new(&dir, "a.sql", true);
            std::fs::write(&p.tmp, b"half a dump").unwrap();
        }
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
        let p = Pending::new(&dir, "b.sql.gz", true);
        std::fs::write(&p.tmp, b"SELECT 1;\n".repeat(1000)).unwrap();
        let size = p.finish().unwrap();
        let names: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, ["b.sql.gz"]);
        let mut text = String::new();
        use std::io::Read;
        flate2::read::GzDecoder::new(File::open(dir.join("b.sql.gz")).unwrap())
            .read_to_string(&mut text)
            .unwrap();
        assert_eq!(text, "SELECT 1;\n".repeat(1000));
        assert!(size > 0 && size < 1000);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn deletes_only_matching_regular_files_in_the_folder() {
        let dir = std::env::temp_dir().join(format!("dbclient-ret-{}", uuid::Uuid::new_v4()));
        let other = dir.join("sub");
        std::fs::create_dir_all(&other).unwrap();
        let vars = Vars {
            conn: "pg".into(),
            db: "shop".into(),
            task: "t".into(),
        };
        let tpl = "{conn}_{db}_{yyyyMMdd_HHmm}.sql.gz";
        let ok = dir.join("pg_shop_20261211_0300.sql.gz");
        let foreign = dir.join("notes_20261211_0300.sql.gz");
        let nested = other.join("pg_shop_20261211_0300.sql.gz");
        for p in [&ok, &foreign, &nested] {
            std::fs::write(p, b"x").unwrap();
        }
        let link = dir.join("pg_shop_20261211_0400.sql.gz");
        // Windows lets only administrators make links; the missing file isn't deletable either.
        #[cfg(unix)]
        std::os::unix::fs::symlink(&foreign, &link).unwrap();
        assert!(safe_to_delete(&dir, tpl, &vars, &ok));
        assert!(!safe_to_delete(&dir, tpl, &vars, &foreign));
        assert!(!safe_to_delete(&dir, tpl, &vars, &nested));
        assert!(!safe_to_delete(&dir, tpl, &vars, &link));
        assert!(!safe_to_delete(
            &dir,
            tpl,
            &vars,
            &dir.join("pg_shop_20261211_0500.sql.gz")
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 1.17.0: the error of a script that may hold a password keeps only its code; other
    /// errors lose what the server repeats of the input.
    #[test]
    fn a_password_the_server_quotes_is_masked() {
        let not_kept = |e: &DbError| e.message == secret::NOT_KEPT && e.detail.is_none() && e.hint.is_none();
        let e = DbError::query("syntax error at or near \"hunter77\"").with_code("42601");
        let script = "SELECT '客户';\nALTER USER a PASSWORD hunter77;";
        let e = scrub_quoted(e, DbKind::Postgres, script.as_bytes());
        assert!(not_kept(&e) && e.code.as_deref() == Some("42601"), "{e:?}");
        // Commented out (1.15.2): MySQL runs `/*!…*/`; a password in a comment is one, too.
        let script = "SELECT 1;\n/*!50706 CREATE USER a IDENTIFIED BY 'hunter78' */;\n# SET PASSWORD = 'hunter79'";
        let e = DbError::query("near 'hunter78' at line 2; hunter79").with_detail("hunter79");
        assert!(not_kept(&scrub_quoted(e, DbKind::Mysql, script.as_bytes())));
        // A mistyped keyword: the rules don't see the password, the echo is cut all the same.
        let e = scrub(DbError::query("syntax error at or near \"IDENTIFED\""), DbKind::Postgres, &[]);
        let e = scrub_quoted(e, DbKind::Postgres, b"ALTER ROLE app IDENTIFED 'hunter80'");
        assert_eq!(e.message, "syntax error at or near \"\u{2026}\"");
        // The server's own words stay.
        let e = scrub(DbError::query("password authentication failed for user \"app\""), DbKind::Postgres, &[]);
        assert_eq!(e.message, "password authentication failed for user \"app\"");
    }

    #[test]
    fn hashes_and_password_rules() {
        assert_eq!(
            hash(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        let mut cfg: ConnectionConfig = serde_json::from_value(serde_json::json!({
            "id": "c", "name": "pg", "kind": "postgres"
        }))
        .unwrap();
        assert!(schedulable(&cfg).unwrap_err().contains("没有保存密码"));
        cfg.save_password = true;
        assert!(schedulable(&cfg).is_ok());
        // One of the connection's own passwords in the text: none of it is kept.
        let e = scrub(
            DbError::query(
                "password authentication failed: s3cret-pw; ALTER USER u PASSWORD 'other1'",
            ),
            DbKind::Postgres,
            &["s3cret-pw".into()],
        );
        assert_eq!(e.message, secret::NOT_KEPT);
    }
}

#[cfg(test)]
mod retention_tests {
    use super::*;
    use crate::schedule::files::Retention;

    const DAY: i64 = 86_400;
    const TEMPLATE: &str = "{db}_{coll}_{yyyyMMdd}.jsonl";

    struct Folder(PathBuf);

    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    impl Folder {
        fn new() -> Self {
            let d = std::env::temp_dir().join(format!("win_retain_{}", uuid::Uuid::new_v4().simple()));
            std::fs::create_dir_all(&d).unwrap();
            Self(d)
        }

        fn out(&self, coll: &str, day: i64) -> Output {
            let p = self.0.join(format!("shop_{coll}_2026010{day}.jsonl"));
            Output { path: p.to_string_lossy().into_owned(), at: day * DAY, group: coll.into(), size: 1 }
        }

        /// A run that wrote these files; keeps the records like the scheduler does.
        fn run(&self, files: &[Output], keep: Retention, outputs: &mut Vec<Output>) -> Outcome {
            for f in files {
                std::fs::write(&f.path, format!("{} {}", f.group, f.at)).unwrap();
            }
            let mut o = Outcome { files: files.to_vec(), ..Default::default() };
            self.retain(files[0].at, keep, outputs, &mut o);
            o.record(outputs);
            o
        }

        fn retain(&self, at: i64, keep: Retention, outputs: &[Output], o: &mut Outcome) {
            let vars = Vars { conn: "m".into(), db: "shop".into(), task: "t".into() };
            super::retain(&self.0, TEMPLATE, &vars, keep, at, outputs, o);
        }
    }

    fn text(o: &Output) -> Option<String> {
        std::fs::read_to_string(&o.path).ok()
    }

    /// 1.15 wrote `Foo` and `foo` into one file and recorded it twice.
    #[test]
    fn another_spelling_of_a_new_files_name_is_not_an_old_file() {
        for (a, b) in [("Foo", "foo"), ("caf\u{e9}", "cafe\u{301}"), ("\u{e9}", "E\u{301}")] {
            let d = Folder::new();
            let (new, old) = (d.out(a, 1), d.out(b, 1));
            std::fs::write(&new.path, "x").unwrap();
            if !Path::new(&old.path).exists() {
                continue; // a disk that takes them for two names
            }
            let keep = Retention::Count { n: 1 };
            let mut outputs = vec![new.clone(), old.clone()];
            // The same day again: now the second collection has a file of its own.
            let second = |day| Output { group: b.into(), ..d.out(&format!("{b} (2)"), day) };
            let mut again = [new.clone(), second(1)];
            again.iter_mut().for_each(|f| f.at += 300);
            let o = d.run(&again, keep, &mut outputs);
            assert_eq!((o.deleted.len(), o.notes.len()), (0, 0), "{a} {b}: {o:?}");
            assert!(again.iter().all(|f| text(f).is_some()), "{a} {b}: a file just written is gone");
            assert_eq!(outputs, again, "the old record is gone, not counted twice");
            // The next day as ever.
            let next = [d.out(a, 2), second(2)];
            let o = d.run(&next, keep, &mut outputs);
            assert_eq!((o.deleted.len(), o.notes.len()), (2, 0), "{o:?}");
            assert!(again.iter().all(|f| text(f).is_none()) && next.iter().all(|f| text(f).is_some()));
            assert_eq!(outputs, next);
        }
    }

    #[test]
    fn a_link_to_a_new_file_stays() {
        for keep in [Retention::Count { n: 1 }, Retention::Days { n: 1 }] {
            for hard in [true, false] {
                let d = Folder::new();
                let (old, new) = (d.out("a", 1), d.out("a", 4));
                std::fs::write(&new.path, "new").unwrap();
                if hard {
                    std::fs::hard_link(&new.path, &old.path).unwrap();
                } else {
                    #[cfg(unix)]
                    std::os::unix::fs::symlink(&new.path, &old.path).unwrap();
                    // Windows wants a privilege for these.
                    #[cfg(not(unix))]
                    continue;
                }
                let mut o = Outcome { files: vec![new.clone()], ..Default::default() };
                d.retain(new.at, keep, std::slice::from_ref(&old), &mut o);
                assert!(o.deleted.is_empty() && o.notes.is_empty(), "{o:?}");
                assert_eq!((text(&old).as_deref(), text(&new).as_deref()), (Some("new"), Some("new")));
            }
        }
    }

    /// Which file it is can't be found out: nothing is deleted, the record stays for next time.
    #[test]
    fn an_unknown_file_is_left_for_next_time() {
        let d = Folder::new();
        let (old, new) = (d.out("a", 1), d.out("a", 2));
        std::fs::write(&old.path, "old").unwrap();
        // The new file is gone already, so it has no number.
        let mut outputs = vec![old.clone()];
        let mut o = Outcome { files: vec![new.clone()], ..Default::default() };
        let keep = Retention::Count { n: 1 };
        d.retain(new.at, keep, &outputs, &mut o);
        o.record(&mut outputs);
        assert!(o.deleted.is_empty() && text(&old).is_some());
        assert!(o.notes.len() == 1 && o.notes[0].contains("留到下次"), "{o:?}");
        assert_eq!(outputs, [old.clone(), new]);
        let o = d.run(&[d.out("a", 3)], keep, &mut outputs);
        assert_eq!(o.deleted, [old.path]);
    }
}
