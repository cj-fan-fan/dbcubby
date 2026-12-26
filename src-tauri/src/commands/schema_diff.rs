//! Structure comparison commands. Both sides are read on the metadata connections (a fixed
//! number of catalog queries each); the snapshots stay in memory under the result's id so
//! marking a rename, picking objects and writing the script do not read again. Running the
//! script uses a dedicated connection to the target, records every statement in the query
//! history, then compares again.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use serde::{Deserialize, Serialize};
use tauri::State;

use super::design::{apply_hint, limit_lock_wait, pg_needs_using};
use super::compared::Compared;
use super::meta_read;
use crate::design::apply::{self, ApplyOutcome};
use crate::design::check;
use crate::drivers::{DbKind, TableRef};
use crate::error::{DbError, DbResult};
use crate::schema_diff::model::*;
use crate::schema_diff::sync::{self, Script, TableCheck};
use crate::schema_diff::{compare, read};
use crate::state::{AppState, By};
use crate::store::config::Environment;
use crate::store::diff_prefs::DiffPrefs;
use crate::store::history::{now_ms, NewEntry};
use crate::store::schema_snapshots::SnapshotMeta;
use crate::transfer::job::Job;

use super::schema_snapshot::{auto_before, sql_snapshot, SqlLoad};
use crate::schema_diff::sqlfile;

/// Rows counted before dropping a table (more shows as “超过”).
const DROP_COUNT_LIMIT: u64 = 1_000_000;

struct Cached {
    source: Side,
    target: Side,
    /// The settings of both connections when they were compared.
    then: Compared,
    src: Snapshot,
    tgt: Snapshot,
    options: DiffOptions,
}

/// The latest comparisons, by result id; comparisons running a `.sql` file, by run id (to
/// cancel them).
#[derive(Default)]
pub struct SchemaDiffs {
    list: Mutex<Vec<(String, Arc<Cached>)>>,
    runs: Mutex<HashMap<String, Arc<Job>>>,
}

impl SchemaDiffs {
    fn put(&self, id: &str, c: Cached) {
        let mut v = self.list.lock().unwrap_or_else(|e| e.into_inner());
        v.retain(|(k, _)| k != id);
        v.push((id.to_owned(), Arc::new(c)));
        let n = v.len();
        if n > 6 {
            v.drain(..n - 6);
        }
    }

    fn get(&self, id: &str) -> DbResult<Arc<Cached>> {
        self.list
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .find(|(k, _)| k == id)
            .map(|(_, c)| c.clone())
            .ok_or_else(|| {
                DbError::config(trs!(COMMANDS_COMPARISON_OUT_DATE))
                    .with_hint(trs!(COMMANDS_COMPARE_AGAIN))
            })
    }
}

/// Reads a live database or schema (the metadata connection, a few catalog queries).
pub(crate) async fn read_live(state: &AppState, side: &Side) -> DbResult<(DbKind, Snapshot)> {
    let cfg = state.store.get(&side.conn_id).await?;
    let kind = cfg.kind;
    if !matches!(kind, DbKind::Mysql | DbKind::Postgres | DbKind::Sqlite) {
        return Err(DbError::unsupported(trs!(
            COMMANDS_ONLY_MYSQL_POSTGRESQL_SQLITE_SCHEMAS
        )));
    }
    let db = Some(side.database.as_str()).filter(|d| !d.is_empty());
    let schema = side.schema.clone();
    let database = side.database.clone();
    let snap = meta_read!(state, side.conn_id, db, |conn| async {
        let rel = conn.relational()?;
        let mut s = read::snapshot(rel.as_ref(), kind, &database, schema.as_deref()).await?;
        if s.server_version.is_empty() {
            s.server_version = rel.server_version().await.unwrap_or_default();
        }
        Ok::<_, DbError>(s)
    })?;
    Ok((kind, snap))
}

/// A side before reading: its kind, and a saved snapshot already loaded.
enum Resolved {
    Live(DbKind),
    Saved(Box<Snapshot>),
    File(DbKind),
}

impl Resolved {
    fn kind(&self) -> DbKind {
        match self {
            Resolved::Live(k) | Resolved::File(k) => *k,
            Resolved::Saved(s) => s.kind.unwrap_or(DbKind::Postgres),
        }
    }
}

async fn resolve(state: &AppState, side: &Side) -> DbResult<Resolved> {
    if let Some(id) = &side.snapshot {
        return Ok(Resolved::Saved(Box::new(
            state.snapshots.load(id)?.snapshot,
        )));
    }
    if let Some(f) = &side.sql_file {
        return Ok(Resolved::File(match &f.runner {
            None => DbKind::Sqlite,
            Some(id) => state.store.get(id).await?.kind,
        }));
    }
    Ok(Resolved::Live(state.store.get(&side.conn_id).await?.kind))
}

/// One side's structure. `other`: the other side, for what a `.sql` file leaves unsaid
/// (its database / schema).
async fn read_side(
    state: &AppState,
    side: &Side,
    resolved: Resolved,
    other: &Side,
    other_snap: Option<&Snapshot>,
    job: &Arc<Job>,
) -> DbResult<Snapshot> {
    match resolved {
        Resolved::Saved(s) => Ok(*s),
        Resolved::Live(_) => Ok(read_live(state, side).await?.1),
        Resolved::File(kind) => {
            let f = side
                .sql_file
                .as_ref()
                .ok_or_else(|| DbError::internal(trs!(COMMANDS_NO_FILE)))?;
            let (other_db, other_schema) = match other_snap {
                Some(s) => (Some(s.database.clone()), s.schema.clone()),
                None if other.sql_file.is_none() => {
                    (Some(other.database.clone()), other.schema.clone())
                }
                None => (None, None),
            };
            let load = SqlLoad {
                path: f.path.clone(),
                runner: f.runner.clone(),
                database_hint: other_db.filter(|_| kind == DbKind::Mysql),
                schema_hint: side
                    .schema
                    .clone()
                    .or(other_schema)
                    .filter(|_| kind == DbKind::Postgres),
                temp: sqlfile::temp_name(),
                force_schema: false,
            };
            sql_snapshot(state, &load, job).await
        }
    }
}

async fn read_both(
    state: &AppState,
    source: &Side,
    target: &Side,
    job: &Arc<Job>,
) -> DbResult<(Snapshot, Snapshot)> {
    let (rs, rt) = tokio::join!(resolve(state, source), resolve(state, target));
    let (rs, rt) = (
        rs.map_err(|e| e.with_hint(trs!(COMMANDS_COULDNT_READ_SOURCE)))?,
        rt.map_err(|e| e.with_hint(trs!(COMMANDS_COULDNT_READ_TARGET)))?,
    );
    let (ks, kt) = (rs.kind(), rt.kind());
    if ks != kt {
        return Err(DbError::unsupported(tr!(
            COMMANDS_SOURCE_KS_TARGET_KT_ONLY,
            ks = format!("{:?}", ks),
            kt = format!("{:?}", kt)
        )));
    }
    if !matches!(ks, DbKind::Mysql | DbKind::Postgres | DbKind::Sqlite) {
        return Err(DbError::unsupported(trs!(
            COMMANDS_ONLY_MYSQL_POSTGRESQL_SQLITE_SCHEMAS
        )));
    }
    // A saved snapshot tells a `.sql` file on the other side its database / schema.
    let saved_s = if let Resolved::Saved(s) = &rs {
        Some((**s).clone())
    } else {
        None
    };
    let saved_t = if let Resolved::Saved(s) = &rt {
        Some((**s).clone())
    } else {
        None
    };
    let (a, b) = tokio::join!(
        read_side(state, source, rs, target, saved_t.as_ref(), job),
        read_side(state, target, rt, source, saved_s.as_ref(), job)
    );
    let (s, t) = (
        a.map_err(|e| e.with_hint(trs!(COMMANDS_COULDNT_READ_SOURCE_SCHEMA)))?,
        b.map_err(|e| e.with_hint(trs!(COMMANDS_COULDNT_READ_TARGET_SCHEMA)))?,
    );
    Ok((s, t))
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub async fn schema_diff_compare(
    state: State<'_, AppState>,
    diffs: State<'_, SchemaDiffs>,
    source: Side,
    target: Side,
    options: DiffOptions,
    renames: Option<Vec<ColumnRename>>,
    run_id: Option<String>,
) -> DbResult<DiffResult> {
    let job = Job::quiet();
    if let Some(r) = &run_id {
        diffs
            .runs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(r.clone(), job.clone());
    }
    let out = compare_with(
        &state,
        &diffs,
        source,
        target,
        options,
        renames.unwrap_or_default(),
        None,
        &job,
    )
    .await;
    if let Some(r) = &run_id {
        diffs
            .runs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(r);
    }
    out
}

/// Stops a comparison that is running a `.sql` file (the temporary database is dropped).
#[tauri::command]
pub async fn schema_diff_cancel(diffs: State<'_, SchemaDiffs>, run_id: String) -> DbResult<bool> {
    let job = diffs
        .runs
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&run_id)
        .cloned();
    Ok(job.map(|j| j.cancel()).is_some())
}

pub async fn compare_in(
    state: &AppState,
    diffs: &SchemaDiffs,
    source: Side,
    target: Side,
    options: DiffOptions,
    renames: Vec<ColumnRename>,
) -> DbResult<DiffResult> {
    compare_with(
        state,
        diffs,
        source,
        target,
        options,
        renames,
        None,
        &Job::quiet(),
    )
    .await
}

/// `keep_source`: the source's structure as already read (a snapshot or a file does not
/// change; comparing again after a sync only reads the target).
#[allow(clippy::too_many_arguments)]
pub async fn compare_with(
    state: &AppState,
    diffs: &SchemaDiffs,
    source: Side,
    target: Side,
    options: DiffOptions,
    renames: Vec<ColumnRename>,
    keep_source: Option<Snapshot>,
    job: &Arc<Job>,
) -> DbResult<DiffResult> {
    let started = Instant::now();
    let then = Compared::read(state, &source, &target).await?;
    let (src, tgt) = match keep_source {
        Some(src) => (src, read_live(state, &target).await?.1),
        None => read_both(state, &source, &target, job).await?,
    };
    // Both were read from where they led at the start.
    then.check(state).await?;
    let id = uuid::Uuid::new_v4().to_string();
    let result = compare::result(id.clone(), &src, &tgt, &options, &renames, started);
    diffs.put(
        &id,
        Cached {
            source,
            target,
            then,
            src,
            tgt,
            options,
        },
    );
    Ok(result)
}

/// Compares the kept snapshots again (other options, renames marked) without reading.
#[tauri::command]
pub async fn schema_diff_refresh(
    diffs: State<'_, SchemaDiffs>,
    id: String,
    options: DiffOptions,
    renames: Vec<ColumnRename>,
) -> DbResult<DiffResult> {
    let c = diffs.get(&id)?;
    let r = compare::result(
        id.clone(),
        &c.src,
        &c.tgt,
        &options,
        &renames,
        Instant::now(),
    );
    diffs.put(
        &id,
        Cached {
            source: c.source.clone(),
            target: c.target.clone(),
            then: c.then.clone(),
            src: c.src.clone(),
            tgt: c.tgt.clone(),
            options,
        },
    );
    Ok(r)
}

/// The script for the picked objects, with data checks of the tables it changes.
#[tauri::command]
pub async fn schema_diff_script(
    state: State<'_, AppState>,
    diffs: State<'_, SchemaDiffs>,
    id: String,
    selection: Selection,
) -> DbResult<Script> {
    script_by_id(&state, &diffs, &id, &selection).await
}

pub async fn script_by_id(
    state: &AppState,
    diffs: &SchemaDiffs,
    id: &str,
    selection: &Selection,
) -> DbResult<Script> {
    let c = diffs.get(id)?;
    c.then.check(state).await?;
    script_in(state, &c, selection).await
}

async fn script_in(state: &AppState, c: &Cached, selection: &Selection) -> DbResult<Script> {
    let kind = c.tgt.kind.unwrap_or(DbKind::Postgres);
    if !c.target.is_live() {
        // Nothing to look at: the script is for reading or saving only.
        let mut script = sync::build(
            &c.src,
            &c.tgt,
            &c.options,
            selection,
            &HashMap::new(),
            Vec::new(),
        );
        script
            .notes
            .insert(0, trs!(COMMANDS_TARGET_SCHEMA_SNAPSHOT_SQL_FILE_SCRIPT).into());
        return Ok(script);
    }
    let changes = sync::table_changes(&c.src, &c.tgt, &c.options, selection);
    let db = Some(c.target.database.as_str()).filter(|d| !d.is_empty());
    let tgt = &c.tgt;
    let (needs, checks, counts) = meta_read!(state, c.target.conn_id, db, |conn| async {
        let rel = conn.relational()?;
        let mut needs: HashMap<String, Vec<String>> = HashMap::new();
        let mut checks: Vec<TableCheck> = Vec::new();
        for ch in &changes {
            if kind == DbKind::Postgres {
                let ids = pg_needs_using(rel.as_ref(), &ch.target, &ch.desired).await;
                if !ids.is_empty() {
                    needs.insert(ch.target.name.clone(), ids);
                }
            }
            let table = TableRef {
                database: tgt.database.clone(),
                schema: tgt.schema.clone(),
                name: ch.target.name.clone(),
            };
            let results = check::precheck(rel.as_ref(), kind, &table, &ch.target, &ch.desired)
                .await
                .unwrap_or_default();
            let results: Vec<_> = results
                .into_iter()
                .filter(|r| r.count > 0 || r.error.is_some())
                .collect();
            if !results.is_empty() {
                checks.push(TableCheck {
                    table: ch.target.name.clone(),
                    object: ch.key.clone(),
                    results,
                });
            }
        }
        // Tables to drop: how many rows go with them (counted, up to a limit).
        let mut counts: Vec<(String, u64)> = Vec::new();
        for t in &tgt.tables {
            let key = compare::object_key(ObjectKind::Table, &t.name);
            let in_source = c.src.tables.iter().any(|s| {
                crate::schema_diff::normalize::name_key(kind, &s.name)
                    == crate::schema_diff::normalize::name_key(kind, &t.name)
            });
            if in_source || !selection.objects.contains(&key) {
                continue;
            }
            let q = |n: &str| {
                crate::drivers::quote_ident(n, if kind == DbKind::Mysql { '`' } else { '"' })
            };
            let name = match kind {
                DbKind::Postgres => format!(
                    "{}.{}",
                    q(tgt.schema.as_deref().unwrap_or("public")),
                    q(&t.name)
                ),
                DbKind::Mysql => format!("{}.{}", q(&tgt.database), q(&t.name)),
                _ => q(&t.name),
            };
            let sql = format!(
                "SELECT count(*) FROM (SELECT 1 FROM {name} LIMIT {}) x",
                DROP_COUNT_LIMIT + 1
            );
            if let Ok(rows) = crate::transfer::dump::query(rel.as_ref(), &sql).await {
                if let Some(n) = rows
                    .first()
                    .and_then(|r| r.first().cloned().flatten())
                    .and_then(|v| v.parse().ok())
                {
                    counts.push((t.name.clone(), n));
                }
            }
        }
        Ok::<_, DbError>((needs, checks, counts))
    })?;
    let mut tgt = c.tgt.clone();
    for (name, n) in counts {
        tgt.rows.retain(|(k, _)| k != &name);
        tgt.rows.push((name, n));
    }
    Ok(sync::build(
        &c.src, &tgt, &c.options, selection, &needs, checks,
    ))
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncOutcome {
    pub script: Script,
    pub outcome: ApplyOutcome,
    /// The snapshot saved automatically before running (when that setting is on).
    pub snapshot: Option<SnapshotMeta>,
    pub snapshot_error: Option<String>,
    /// The comparison after running (normally: no differences).
    pub after: Option<DiffResult>,
    pub after_error: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ApplyRequest {
    pub id: String,
    pub selection: Selection,
    /// Production targets: the target database's name, typed by the user.
    #[serde(default)]
    pub confirm: Option<String>,
}

/// What the user must type to run against the target: its database (PostgreSQL: and
/// schema) name when the connection is marked production; `None` otherwise.
#[tauri::command]
pub async fn schema_diff_confirm_name(
    state: State<'_, AppState>,
    target: Side,
) -> DbResult<Option<String>> {
    let cfg = state.store.get(&target.conn_id).await?;
    Ok((cfg.environment == Environment::Prod).then(|| confirm_name(&target)))
}

fn confirm_name(t: &Side) -> String {
    t.database.clone()
}

/// Whether either connection was pointed elsewhere since the comparison (see
/// [`super::data_diff::data_diff_moved`]).
#[tauri::command]
pub async fn schema_diff_moved(state: State<'_, AppState>, diffs: State<'_, SchemaDiffs>, id: String) -> DbResult<bool> {
    Ok(diffs.get(&id)?.then.check(&state).await.is_err())
}

#[tauri::command]
pub async fn schema_diff_apply(
    state: State<'_, AppState>,
    diffs: State<'_, SchemaDiffs>,
    request: ApplyRequest,
    backup: Option<crate::backup::before::Choice>,
) -> DbResult<SyncOutcome> {
    apply_with(&state, &diffs, request, backup.unwrap_or_default()).await
}

/// Without the backup before the change (other features' tests).
pub async fn apply_in(
    state: &AppState,
    diffs: &SchemaDiffs,
    request: ApplyRequest,
) -> DbResult<SyncOutcome> {
    apply_with(state, diffs, request, crate::backup::before::Choice::Skip).await
}

pub async fn apply_with(
    state: &AppState,
    diffs: &SchemaDiffs,
    request: ApplyRequest,
    backup: crate::backup::before::Choice,
) -> DbResult<SyncOutcome> {
    let c = diffs.get(&request.id)?;
    if !c.target.is_live() {
        return Err(DbError::config(trs!(
            COMMANDS_TARGET_SCHEMA_SNAPSHOT_SQL_FILE
        )));
    }
    // One reading: what has to be confirmed, the backup and the statements all go by it.
    let saved = c.then.target(state).await?;
    let cfg = &saved.0;
    if cfg.environment == Environment::Prod
        && request.confirm.as_deref().map(str::trim) != Some(confirm_name(&c.target).as_str())
    {
        return Err(DbError::config(trs!(
            COMMANDS_TARGET_PRODUCTION_CONNECTION_NAME_TYPED
        )));
    }
    let script = script_in(state, &c, &request.selection).await?;
    if !script.errors.is_empty() {
        return Err(DbError::config(script.errors.join("\n"))
            .with_hint(trs!(COMMANDS_FIX_THESE_PROBLEMS_UNCHECK_OBJECTS)));
    }
    let plan = script
        .plan
        .clone()
        .ok_or_else(|| DbError::internal(trs!(COMMANDS_NO_SCRIPT)))?;
    let kind = cfg.kind;
    // The backup before the change (1.12.0): the tables the script touches; with their data
    // when it loses some.
    if !plan.statements.is_empty() {
        let sqls: Vec<String> = plan.statements.iter().map(|s| s.sql.clone()).collect();
        let targets = super::backup::targets_of(kind, &sqls, c.target.schema.as_deref());
        if !targets.is_empty() {
            super::backup::before_tables(
                state,
                By::Saved(&saved),
                Some(c.target.database.as_str()).filter(|d| !d.is_empty()),
                crate::backup::model::Op::SchemaSync,
                targets,
                backup,
            )
            .await?;
        }
    }
    let (snapshot, snapshot_error) = if plan.statements.is_empty() {
        (None, None)
    } else {
        auto_before(state, cfg, &c.target, trs!(COMMANDS_BEFORE_SCHEMA_SYNC).into()).await
    };
    state.forget_table_metas(&c.target.conn_id);
    let conn = state.open_saved(&saved, Some(&c.target.database)).await?;
    let rel = conn.relational()?.clone();
    let database = Some(c.target.database.clone()).filter(|d| !d.is_empty());
    let record = |sql: &str, ms: f64, err: Option<&DbError>| {
        state.history.record(NewEntry {
            conn_id: c.target.conn_id.clone(),
            conn_name: cfg.name.clone(),
            kind,
            database: database.clone(),
            statement: sql.to_owned(),
            executed_at: now_ms(),
            elapsed_ms: ms,
            rows: None,
            has_more: false,
            affected: None,
            error: err.map(|e| e.message.clone()),
        });
    };
    limit_lock_wait(rel.as_ref(), kind).await;
    crate::plain_strings::mysql(rel.as_ref(), kind).await?;
    let table = TableRef {
        database: c.target.database.clone(),
        schema: c.target.schema.clone(),
        name: String::new(),
    };
    let mut outcome = apply::apply(rel.as_ref(), kind, &table, "", &plan, &record).await;
    outcome.error = outcome.error.map(apply_hint);
    let _ = conn.base().close().await;
    state.forget_table_metas(&c.target.conn_id);
    // Compare again.
    let keep = (!c.source.is_live()).then(|| c.src.clone());
    let (after, after_error) = match compare_with(
        state,
        diffs,
        c.source.clone(),
        c.target.clone(),
        c.options.clone(),
        Vec::new(),
        keep,
        &Job::quiet(),
    )
    .await
    {
        // The connection was pointed elsewhere meanwhile: not what the script left behind.
        Ok(r) if !diffs.get(&r.id).is_ok_and(|n| n.then.same(&c.then)) => {
            (None, c.then.check(state).await.err().map(|e| e.message))
        }
        Ok(r) => (Some(r), None),
        Err(e) => (None, Some(e.message)),
    };
    Ok(SyncOutcome {
        script,
        outcome,
        snapshot,
        snapshot_error,
        after,
        after_error,
    })
}

#[tauri::command]
pub async fn schema_diff_prefs_get(
    prefs: State<'_, DiffPrefs>,
    key: Option<String>,
) -> DbResult<Option<serde_json::Value>> {
    Ok(prefs.get(key.as_deref()))
}

#[tauri::command]
pub async fn schema_diff_prefs_save(
    prefs: State<'_, DiffPrefs>,
    key: String,
    value: serde_json::Value,
) -> DbResult<()> {
    prefs.save(&key, value, now_ms())
}
