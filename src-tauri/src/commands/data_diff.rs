//! Data comparison commands. Structures are read on the metadata connections (the same
//! fixed number of catalog queries as the structure comparison); rows are read on two
//! connections of their own and the differing ones kept in a temporary file (see
//! `data_diff::store`) under the result's id, so paging, picking rows and writing the
//! script never read the databases again. Syncing uses a dedicated connection to the target,
//! records one summary line in the query history, then compares the synced tables again.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter, State};
use tokio::sync::oneshot;

use super::compared::Compared;
use super::meta_read;
use crate::data_diff::plan::{self, DataOptions, TableInfo, TableOptions, TablePlan};
use crate::data_diff::run::{self, compare_table, ApplyOutcome, Sync, TableResult, TableStatus};
use crate::data_diff::script::{self, Render, Strategy, Units};
use crate::data_diff::store::{Picked, Store, DIFFERENT, ONLY_SOURCE, ONLY_TARGET};
use crate::data_diff::value::{cell, decode_row, CompareOpts};
use crate::drivers::{AnyConnection, DbKind};
use crate::error::{DbError, DbResult};
use crate::schema_diff::model::{Side, Snapshot};
use crate::state::{AppState, By};
use crate::store::config::{ConnectionConfig, Environment};
use crate::store::diff_prefs::DiffPrefs;
use crate::store::history::{now_ms, NewEntry};
use crate::transfer::job::{Decision, Job, Phase, Progress, Question, Sink};
use crate::value::Cell;

/// The data comparison's remembered pairs (`data_diff.json`).
pub struct DataDiffPrefs(pub DiffPrefs);

struct Entry {
    source: Side,
    target: Side,
    /// The settings of both connections when they were compared.
    then: Compared,
    kind: DbKind,
    tgt: Snapshot,
    options: DataOptions,
    plans: Vec<TablePlan>,
    tids: Vec<u32>,
    store: Arc<Store>,
    result: Mutex<DataDiffResult>,
    /// The script last written for this result.
    script: Mutex<Option<PathBuf>>,
}

impl Drop for Entry {
    fn drop(&mut self) {
        if let Some(p) = self.script.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = std::fs::remove_file(p);
        }
    }
}

/// Latest comparisons by id, and the runs that can be stopped.
pub struct DataDiffs {
    entries: Mutex<Vec<(String, Arc<Entry>)>>,
    runs: Mutex<Vec<(String, Arc<Job>)>>,
    dir: PathBuf,
}

impl Default for DataDiffs {
    fn default() -> Self {
        Self::new(std::env::temp_dir().join("db-client-datadiff"))
    }
}

impl DataDiffs {
    /// `dir` holds the temporary files; leftovers of an earlier run are removed.
    pub fn new(dir: PathBuf) -> Self {
        Store::sweep(&dir);
        Self {
            entries: Mutex::new(Vec::new()),
            runs: Mutex::new(Vec::new()),
            dir,
        }
    }

    fn put(&self, id: &str, e: Entry) {
        let mut v = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        v.retain(|(k, _)| k != id);
        v.push((id.to_owned(), Arc::new(e)));
        let n = v.len();
        if n > 3 {
            v.drain(..n - 3);
        }
    }

    fn get(&self, id: &str) -> DbResult<Arc<Entry>> {
        self.entries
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

    fn forget(&self, id: &str) {
        self.entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|(k, _)| k != id);
    }

    /// Registers a stoppable run (removed by the guard).
    pub fn start_run(&self, run_id: &str, job: Arc<Job>) -> RunGuard<'_> {
        self.runs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((run_id.to_owned(), job));
        RunGuard(self, run_id.to_owned())
    }

    pub fn cancel(&self, run_id: &str) -> bool {
        let runs = self.runs.lock().unwrap_or_else(|e| e.into_inner());
        match runs.iter().find(|(k, _)| k == run_id) {
            Some((_, j)) => {
                j.cancel();
                true
            }
            None => false,
        }
    }
}

pub struct RunGuard<'a>(&'a DataDiffs, String);

impl Drop for RunGuard<'_> {
    fn drop(&mut self) {
        self.0
            .runs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|(k, _)| k != &self.1);
    }
}

struct EventSink(AppHandle);

impl Sink for EventSink {
    fn progress(&self, p: &Progress) {
        let _ = self.0.emit("data-diff://progress", p);
    }
    fn ask(&self, _: Question, answer: oneshot::Sender<Decision>) {
        let _ = answer.send(Decision::Abort);
    }
}

fn job_for(app: &AppHandle, run_id: &str) -> Arc<Job> {
    Job::new(run_id.to_owned(), Arc::new(EventSink(app.clone())))
}

// ---- Reading the structures ---------------------------------------------------------------------

async fn read_side(state: &AppState, side: &Side) -> DbResult<(DbKind, Snapshot)> {
    if !side.is_live() {
        return Err(DbError::unsupported(trs!(
            COMMANDS_DATA_DIFF_ONLY_COMPARES_LIVE
        )));
    }
    let cfg = state.store.get(&side.conn_id).await?;
    let kind = cfg.kind;
    if !matches!(kind, DbKind::Mysql | DbKind::Postgres | DbKind::Sqlite) {
        return Err(DbError::unsupported(trs!(
            COMMANDS_ONLY_MYSQL_POSTGRESQL_SQLITE_DATA
        )));
    }
    let db = Some(side.database.as_str()).filter(|d| !d.is_empty());
    let schema = side.schema.clone();
    let database = side.database.clone();
    let snap = meta_read!(state, side.conn_id, db, |conn| async {
        let rel = conn.relational()?;
        let mut s =
            crate::schema_diff::read::snapshot(rel.as_ref(), kind, &database, schema.as_deref())
                .await?;
        if s.server_version.is_empty() {
            s.server_version = rel.server_version().await.unwrap_or_default();
        }
        Ok::<_, DbError>(s)
    })?;
    Ok((kind, snap))
}

async fn read_both(
    state: &AppState,
    source: &Side,
    target: &Side,
) -> DbResult<(DbKind, Snapshot, Snapshot)> {
    let (a, b) = tokio::join!(read_side(state, source), read_side(state, target));
    let ((ks, s), (kt, t)) = (
        a.map_err(|e| e.with_hint(trs!(COMMANDS_COULDNT_READ_SOURCE_SCHEMA)))?,
        b.map_err(|e| e.with_hint(trs!(COMMANDS_COULDNT_READ_TARGET_SCHEMA)))?,
    );
    if ks != kt {
        return Err(DbError::unsupported(tr!(
            COMMANDS_SOURCE_KS_TARGET_KT_ONLY_SAME,
            ks = ks.display_name(),
            kt = kt.display_name()
        )));
    }
    Ok((ks, s, t))
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TablesOut {
    pub kind: DbKind,
    pub tables: Vec<TableInfo>,
}

/// The tables both sides have, which can be compared and why the others cannot. `tables`:
/// the settings that change the list (tables and columns paired by hand, key columns picked
/// by hand).
#[tauri::command]
pub async fn data_diff_tables(
    state: State<'_, AppState>,
    source: Side,
    target: Side,
    tables: Option<Vec<TableOptions>>,
) -> DbResult<TablesOut> {
    tables_in(&state, source, target, &tables.unwrap_or_default()).await
}

pub async fn tables_in(
    state: &AppState,
    source: Side,
    target: Side,
    tables: &[TableOptions],
) -> DbResult<TablesOut> {
    let (kind, s, t) = read_both(state, &source, &target).await?;
    Ok(TablesOut {
        kind,
        tables: plan::list(kind, &s, &t, tables),
    })
}

// ---- Comparing ------------------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Skipped {
    pub name: String,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DataDiffResult {
    pub id: String,
    pub kind: DbKind,
    pub tables: Vec<TableResult>,
    pub skipped: Vec<Skipped>,
    pub elapsed_ms: u64,
    pub cancelled: bool,
}

async fn open(state: &AppState, then: Option<&ConnectionConfig>, side: &Side, kind: DbKind) -> DbResult<AnyConnection> {
    let then = then.ok_or_else(|| DbError::internal("no connection"))?;
    let conn = By::Open(then).open(state, Some(&side.database)).await?;
    run::prepare_read(kind, conn.relational()?.as_ref()).await?;
    Ok(conn)
}

async fn close(conn: AnyConnection) {
    let _ = conn.base().close().await;
}

/// Compares `plans` (all, or the indexes in `only`) into the store.
async fn compare_plans(
    state: &AppState,
    e: &Entry,
    only: Option<&[usize]>,
    job: &Job,
) -> DbResult<(Vec<(usize, TableResult)>, bool)> {
    let (src, tgt) = tokio::join!(
        open(state, e.then.source.as_ref(), &e.source, e.kind),
        open(state, e.then.target.as_ref(), &e.target, e.kind)
    );
    let (src, tgt) = match (src, tgt) {
        (Ok(a), Ok(b)) => (a, b),
        (a, b) => {
            for c in [a.as_ref().ok(), b.as_ref().ok()].into_iter().flatten() {
                let _ = c.base().close().await;
            }
            return Err(match (a, b) {
                (Err(x), _) => x.with_hint(trs!(COMMANDS_COULDNT_CONNECT_SOURCE)),
                (_, Err(y)) => y.with_hint(trs!(COMMANDS_COULDNT_CONNECT_TARGET)),
                _ => unreachable!(),
            });
        }
    };
    let (rs, rt) = (src.relational()?.clone(), tgt.relational()?.clone());
    let picked: Vec<usize> = match only {
        Some(o) => o.to_vec(),
        None => (0..e.plans.len()).collect(),
    };
    let opts = CompareOpts {
        trim_trailing: e.options.trim_trailing,
    };
    let mut out = Vec::new();
    let mut cancelled = false;
    job.update(true, |p| {
        p.items_total = picked.len() as u32;
        p.items_done = 0;
    });
    for (n, &i) in picked.iter().enumerate() {
        let p = &e.plans[i];
        if cancelled || job.is_cancelled() {
            cancelled = true;
            let mut r = TableResult::new(p);
            r.status = TableStatus::Pending;
            out.push((i, r));
            continue;
        }
        job.update(true, |pr| {
            pr.stage = if pr.phase == Phase::CompareAgain {
                tr!(COMMANDS_COMPARING_AGAIN_NAME, name = p.name)
            } else {
                tr!(COMMANDS_COMPARING_NAME, name = p.name)
            };
            pr.rows = 0;
            pr.errors = 0;
            pr.total_rows = (p.est_rows > 0).then_some(p.est_rows);
            pr.items_done = n as u32;
        });
        let r = compare_table(
            e.kind,
            rs.as_ref(),
            rt.as_ref(),
            p,
            e.tids[i],
            &e.store,
            opts,
            job,
            n as u32,
        )
        .await;
        if r.status == TableStatus::Cancelled {
            cancelled = true;
        }
        // A broken connection: open new ones for the next table.
        out.push((i, r));
    }
    close(src).await;
    close(tgt).await;
    Ok((out, cancelled))
}

#[tauri::command]
pub async fn data_diff_compare(
    app: AppHandle,
    state: State<'_, AppState>,
    diffs: State<'_, DataDiffs>,
    source: Side,
    target: Side,
    options: DataOptions,
    run_id: String,
) -> DbResult<DataDiffResult> {
    let job = job_for(&app, &run_id);
    let _guard = diffs.start_run(&run_id, job.clone());
    compare_in(&state, &diffs, source, target, options, &job).await
}

pub async fn compare_in(
    state: &AppState,
    diffs: &DataDiffs,
    source: Side,
    target: Side,
    options: DataOptions,
    job: &Job,
) -> DbResult<DataDiffResult> {
    let started = Instant::now();
    plan::check_filters(&options)?;
    if options.tables.is_empty() {
        return Err(DbError::config(trs!(COMMANDS_NO_TABLES_CHOSEN_COMPARE)));
    }
    job.update(true, |p| {
        p.stage = trs!(COMMANDS_READING_BOTH_SCHEMAS).into()
    });
    let then = Compared::read(state, &source, &target).await?;
    let (kind, src, tgt) = read_both(state, &source, &target).await?;
    let (plans, skipped) = plan::plan(kind, &src, &tgt, &options);
    let store = {
        let dir = diffs.dir.clone();
        Arc::new(
            crate::i18n::spawn_blocking(move || Store::create(&dir))
                .await
                .map_err(|e| DbError::internal(e.to_string()))??,
        )
    };
    let id = uuid::Uuid::new_v4().to_string();
    let tids: Vec<u32> = (0..plans.len() as u32).collect();
    let entry = Entry {
        source,
        target,
        then,
        kind,
        tgt,
        options,
        tids,
        store,
        result: Mutex::new(DataDiffResult {
            id: id.clone(),
            kind,
            tables: Vec::new(),
            skipped: Vec::new(),
            elapsed_ms: 0,
            cancelled: false,
        }),
        script: Mutex::new(None),
        plans,
    };
    let (tables, cancelled) = compare_plans(state, &entry, None, job).await?;
    let result = DataDiffResult {
        id: id.clone(),
        kind,
        tables: tables.into_iter().map(|(_, r)| r).collect(),
        skipped: skipped
            .into_iter()
            .map(|(name, reason)| Skipped { name, reason })
            .collect(),
        elapsed_ms: started.elapsed().as_millis() as u64,
        cancelled,
    };
    *entry.result.lock().unwrap_or_else(|e| e.into_inner()) = result.clone();
    diffs.put(&id, entry);
    Ok(result)
}

#[tauri::command]
pub fn data_diff_cancel(diffs: State<'_, DataDiffs>, run_id: String) -> bool {
    diffs.cancel(&run_id)
}

#[tauri::command]
pub fn data_diff_close(diffs: State<'_, DataDiffs>, id: String) {
    diffs.forget(&id);
}

// ---- Rows and picks -------------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RowOut {
    pub seq: i64,
    pub kind: u8,
    pub picked: bool,
    pub src: Option<Vec<Cell>>,
    pub tgt: Option<Vec<Cell>>,
    /// Differing columns (indexes into the table's columns).
    pub cols: Vec<u16>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RowsPage {
    pub total: u64,
    pub offset: u64,
    pub rows: Vec<RowOut>,
}

fn table_index(e: &Entry, table: &str) -> DbResult<usize> {
    e.plans
        .iter()
        .position(|p| p.name == table)
        .ok_or_else(|| DbError::config(tr!(COMMANDS_COMPARISON_HAS_NO_TABLE_TABLE, table)))
}

#[tauri::command]
pub async fn data_diff_rows(
    diffs: State<'_, DataDiffs>,
    id: String,
    table: String,
    kinds: Vec<u8>,
    offset: u64,
    limit: u32,
) -> DbResult<RowsPage> {
    rows_in(&diffs, &id, &table, kinds, offset, limit).await
}

pub async fn rows_in(
    diffs: &DataDiffs,
    id: &str,
    table: &str,
    kinds: Vec<u8>,
    offset: u64,
    limit: u32,
) -> DbResult<RowsPage> {
    let e = diffs.get(id)?;
    let t = e.tids[table_index(&e, table)?];
    let kinds: Vec<u8> = kinds
        .into_iter()
        .filter(|k| [ONLY_SOURCE, ONLY_TARGET, DIFFERENT].contains(k))
        .collect();
    let limit = limit.clamp(1, 2000);
    let store = e.store.clone();
    let (rows, total) = crate::i18n::spawn_blocking(move || store.page(t, &kinds, offset, limit))
        .await
        .map_err(|e| DbError::internal(e.to_string()))??;
    let cells = |b: &Option<Vec<u8>>| {
        b.as_deref()
            .map(|b| decode_row(b).iter().map(cell).collect())
    };
    Ok(RowsPage {
        total,
        offset,
        rows: rows
            .iter()
            .map(|r| RowOut {
                seq: r.seq,
                kind: r.kind,
                picked: r.picked,
                src: cells(&r.src),
                tgt: cells(&r.tgt),
                cols: r.cols.clone(),
            })
            .collect(),
    })
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", tag = "op")]
pub enum PickOp {
    /// The whole table in or out of the sync.
    Table {
        on: bool,
    },
    /// Every row of a kind.
    Kind {
        kind: u8,
        on: bool,
    },
    Rows {
        seqs: Vec<i64>,
        on: bool,
    },
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TablePicks {
    pub name: String,
    pub on: bool,
    /// Default pick per kind (insert, delete, update).
    pub kinds: [bool; 3],
    pub picked: Picked,
}

fn picks_of(e: &Entry) -> DbResult<Vec<TablePicks>> {
    let r = e.result.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let mut out = Vec::new();
    for (i, p) in e.plans.iter().enumerate() {
        if !r
            .tables
            .iter()
            .any(|t| t.name == p.name && t.status == TableStatus::Done)
        {
            continue;
        }
        let t = e.tids[i];
        out.push(TablePicks {
            name: p.name.clone(),
            on: e.store.table_picked(t)?,
            kinds: [
                e.store.kind_default(t, ONLY_SOURCE)?,
                e.store.kind_default(t, ONLY_TARGET)?,
                e.store.kind_default(t, DIFFERENT)?,
            ],
            picked: e.store.picked(t)?,
        });
    }
    Ok(out)
}

/// Changes what is picked; returns the picks of every table.
#[tauri::command]
pub async fn data_diff_pick(
    diffs: State<'_, DataDiffs>,
    id: String,
    table: Option<String>,
    op: Option<PickOp>,
) -> DbResult<Vec<TablePicks>> {
    pick_in(&diffs, &id, table.as_deref(), op).await
}

pub async fn pick_in(
    diffs: &DataDiffs,
    id: &str,
    table: Option<&str>,
    op: Option<PickOp>,
) -> DbResult<Vec<TablePicks>> {
    let e = diffs.get(id)?;
    let t = match table {
        Some(name) => Some(e.tids[table_index(&e, name)?]),
        None => None,
    };
    let e2 = e.clone();
    crate::i18n::spawn_blocking(move || {
        if let (Some(t), Some(op)) = (t, op) {
            match op {
                PickOp::Table { on } => e2.store.set_table(t, on)?,
                PickOp::Kind { kind, on } => e2.store.set_kind(t, kind, on)?,
                PickOp::Rows { seqs, on } => e2.store.set_rows(t, &seqs, on)?,
            }
        }
        picks_of(&e2)
    })
    .await
    .map_err(|e| DbError::internal(e.to_string()))?
}

// ---- The script ---------------------------------------------------------------------------------------

/// Preview of the script: its beginning; the whole of it is in `path`.
const PREVIEW_BYTES: usize = 256 * 1024;
/// Largest script that can be copied or opened in a query tab.
pub const TEXT_LIMIT: u64 = 4 * 1024 * 1024;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ScriptInfo {
    pub preview: String,
    pub truncated: bool,
    pub bytes: u64,
    pub statements: u64,
    pub path: String,
    pub picked: Picked,
    pub tables: Vec<(String, Picked)>,
    /// Ordering (foreign key cycles) and what was compared.
    pub notes: Vec<String>,
    /// Things that make the sync fail or not roll back.
    pub warnings: Vec<String>,
    /// MySQL tables that cannot roll back.
    pub non_transactional: Vec<String>,
}

async fn conn_name(state: &AppState, id: &str) -> String {
    state
        .store
        .get(id)
        .await
        .map(|c| c.name)
        .unwrap_or_default()
}

fn side_label(name: &str, s: &Side) -> String {
    format!(
        "{name} · {}{}",
        s.database,
        s.schema
            .as_deref()
            .map(|x| format!(".{x}"))
            .unwrap_or_default()
    )
}

#[tauri::command]
pub async fn data_diff_script(
    state: State<'_, AppState>,
    diffs: State<'_, DataDiffs>,
    id: String,
) -> DbResult<ScriptInfo> {
    script_in(&state, &diffs, &id).await
}

pub async fn script_in(state: &AppState, diffs: &DataDiffs, id: &str) -> DbResult<ScriptInfo> {
    let e = diffs.get(id)?;
    let source = side_label(&conn_name(state, &e.source.conn_id).await, &e.source);
    let target = side_label(&conn_name(state, &e.target.conn_id).await, &e.target);
    let header = vec![
        tr!(COMMANDS_DATA_SYNC_SOURCE_TARGET, source, target),
        trs!(COMMANDS_GENERATED_DB_CLIENTS_DATA_DIFF).to_owned(),
    ];
    let path = diffs.dir.join(format!("data-sync-{id}.sql"));
    let e2 = e.clone();
    let path2 = path.clone();
    crate::i18n::spawn_blocking(move || build_script(&e2, &header, &path2))
        .await
        .map_err(|e| DbError::internal(e.to_string()))?
}

fn build_script(e: &Entry, header: &[String], path: &std::path::Path) -> DbResult<ScriptInfo> {
    let st = script::strategy(e.kind, &e.plans);
    let mut picked = Picked::default();
    let mut tables = Vec::new();
    let mut warnings = Vec::new();
    let mut non_transactional = Vec::new();
    let mut notes = st.notes.clone();
    for (i, p) in e.plans.iter().enumerate() {
        let pk = e.store.picked(e.tids[i])?;
        if pk.total() == 0 {
            continue;
        }
        picked.insert += pk.insert;
        picked.update += pk.update;
        picked.delete += pk.delete;
        tables.push((p.name.clone(), pk));
        if pk.insert > 0 && !p.required_missing.is_empty() {
            warnings.push(tr!(
                COMMANDS_COLUMNS_REQUIRED_MISSING_TARGET_TABLE,
                name = p.name,
                required_missing = p.required_missing.join(", ")
            ));
        }
        if let Some(engine) = &p.non_transactional {
            non_transactional.push(tr!(COMMANDS_NAME_ENGINE, name = p.name, engine));
        }
        if let Some(f) = &p.filter {
            notes.push(tr!(
                COMMANDS_TABLE_NAME_COMPARED_ONLY_ROWS,
                name = p.name,
                f
            ));
        }
    }
    // A delete can fail when a target-only row of a referencing table stays
    // (its delete not picked) and still points at the deleted row.
    for (name, pk) in &tables {
        if pk.delete == 0 {
            continue;
        }
        for (i, r) in e.plans.iter().enumerate() {
            if !r.fks.iter().any(|f| &f.ref_table == name) {
                continue;
            }
            let (_, only) = e.store.page(e.tids[i], &[ONLY_TARGET], 0, 0)?;
            let kept = only.saturating_sub(e.store.picked(e.tids[i])?.delete);
            if kept > 0 {
                warnings.push(tr!(
                    COMMANDS_TABLE_NAME_HAS_KEPT_ROWS,
                    name = r.name,
                    kept,
                    referenced = name
                ));
            }
        }
    }
    let mut header = header.to_vec();
    header.push(tr!(
        COMMANDS_INSERT_INSERT_ROWS_UPDATE_UPDATE,
        insert = picked.insert,
        update = picked.update,
        delete = picked.delete
    ));
    for n in &notes {
        header.push(n.clone());
    }
    let file = std::fs::File::create(path)?;
    let mut w = std::io::BufWriter::new(file);
    let r = Render {
        kind: e.kind,
        target: &e.tgt,
        plans: &e.plans,
        st: &st,
    };
    let mut units = Units::new(e.kind, &e.plans, &e.tids, &e.store, &st)?;
    let statements = script::write_script(&mut w, &header, &r, &mut units)?;
    use std::io::Write;
    w.flush()?;
    drop(w);
    let bytes = std::fs::metadata(path)?.len();
    let mut preview = String::new();
    {
        use std::io::Read;
        let mut f = std::fs::File::open(path)?;
        let mut buf = vec![0u8; PREVIEW_BYTES.min(bytes as usize)];
        f.read_exact(&mut buf)?;
        let mut s = String::from_utf8_lossy(&buf).into_owned();
        if (bytes as usize) > PREVIEW_BYTES {
            // Cut at the last full line.
            if let Some(nl) = s.rfind('\n') {
                s.truncate(nl + 1);
            }
        }
        preview.push_str(&s);
    }
    *e.script.lock().unwrap_or_else(|e| e.into_inner()) = Some(path.to_owned());
    Ok(ScriptInfo {
        preview,
        truncated: bytes as usize > PREVIEW_BYTES,
        bytes,
        statements,
        path: path.display().to_string(),
        picked,
        tables,
        notes,
        warnings,
        non_transactional,
    })
}

/// Copies the last script to `path` (保存为 .sql).
#[tauri::command]
pub async fn data_diff_script_save(
    diffs: State<'_, DataDiffs>,
    id: String,
    path: String,
) -> DbResult<()> {
    let e = diffs.get(&id)?;
    let from = e
        .script
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
        .ok_or_else(|| DbError::config(trs!(COMMANDS_GENERATE_SYNC_SCRIPT_FIRST)))?;
    crate::i18n::spawn_blocking(move || std::fs::copy(from, path).map(|_| ()))
        .await
        .map_err(|e| DbError::internal(e.to_string()))??;
    Ok(())
}

/// The whole last script (copy, open in a query tab), when it is not too large.
#[tauri::command]
pub async fn data_diff_script_text(diffs: State<'_, DataDiffs>, id: String) -> DbResult<String> {
    let e = diffs.get(&id)?;
    let from = e
        .script
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
        .ok_or_else(|| DbError::config(trs!(COMMANDS_GENERATE_SYNC_SCRIPT_FIRST)))?;
    let len = std::fs::metadata(&from)?.len();
    if len > TEXT_LIMIT {
        return Err(DbError::config(tr!(
            COMMANDS_SCRIPT_MIB_TOO_LARGE,
            mib = format!("{:.1}", len as f64 / 1048576.0)
        ))
        .with_hint(trs!(COMMANDS_SAVE_SQL_FILE_RUN_RUN)));
    }
    Ok(
        crate::i18n::spawn_blocking(move || std::fs::read_to_string(from))
            .await
            .map_err(|e| DbError::internal(e.to_string()))??,
    )
}

// ---- Running it ----------------------------------------------------------------------------------------

#[tauri::command]
pub async fn data_diff_confirm_name(
    state: State<'_, AppState>,
    target: Side,
) -> DbResult<Option<String>> {
    let cfg = state.store.get(&target.conn_id).await?;
    Ok((cfg.environment == Environment::Prod).then(|| target.database.clone()))
}

/// Whether either connection was pointed elsewhere since the comparison (the page says so and
/// offers no sync; [`apply_with`] refuses whatever the page does).
#[tauri::command]
pub async fn data_diff_moved(state: State<'_, AppState>, diffs: State<'_, DataDiffs>, id: String) -> DbResult<bool> {
    moved_in(&state, &diffs, &id).await
}

pub async fn moved_in(state: &AppState, diffs: &DataDiffs, id: &str) -> DbResult<bool> {
    Ok(diffs.get(id)?.then.check(state).await.is_err())
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncOutcome {
    pub outcome: ApplyOutcome,
    /// The comparison after syncing (normally: no differences in the synced tables).
    pub after: Option<DataDiffResult>,
    pub after_error: Option<String>,
}

#[tauri::command]
pub async fn data_diff_apply(
    app: AppHandle,
    state: State<'_, AppState>,
    diffs: State<'_, DataDiffs>,
    id: String,
    confirm: Option<String>,
    run_id: String,
    backup: Option<crate::backup::before::Choice>,
) -> DbResult<SyncOutcome> {
    let job = job_for(&app, &run_id);
    let _guard = diffs.start_run(&run_id, job.clone());
    apply_with(&state, &diffs, &id, confirm, &job, backup.unwrap_or_default()).await
}

/// Without the backup before the change (other features' tests).
pub async fn apply_in(
    state: &AppState,
    diffs: &DataDiffs,
    id: &str,
    confirm: Option<String>,
    job: &Job,
) -> DbResult<SyncOutcome> {
    apply_with(state, diffs, id, confirm, job, crate::backup::before::Choice::Skip).await
}

pub async fn apply_with(
    state: &AppState,
    diffs: &DataDiffs,
    id: &str,
    confirm: Option<String>,
    job: &Job,
    backup: crate::backup::before::Choice,
) -> DbResult<SyncOutcome> {
    let e = diffs.get(id)?;
    // One reading: what has to be confirmed, the backup and the writing all go by it.
    let saved = e.then.target(state).await?;
    let cfg = &saved.0;
    if cfg.environment == Environment::Prod
        && confirm.as_deref().map(str::trim) != Some(e.target.database.as_str())
    {
        return Err(DbError::config(trs!(
            COMMANDS_TARGET_PRODUCTION_CONNECTION_NAME_TYPED
        )));
    }
    // The backup before the change (1.12.0): the target tables, with their data.
    {
        let targets: Vec<crate::backup::scope::Target> = e
            .plans
            .iter()
            .map(|p| crate::backup::scope::Target {
                schema: (cfg.kind == crate::drivers::DbKind::Postgres).then(|| e.target.schema.clone().unwrap_or_else(|| "public".into())),
                name: p.tgt_name.clone(),
                effect: crate::backup::scope::Effect::Data,
                inserted: false,
            })
            .collect();
        if !targets.is_empty() {
            super::backup::before_tables(
                state,
                By::Saved(&saved),
                Some(e.target.database.as_str()).filter(|d| !d.is_empty()),
                crate::backup::model::Op::DataSync,
                targets,
                backup,
            )
            .await?;
        }
    }
    let st: Strategy = script::strategy(e.kind, &e.plans);
    let mut total = Picked::default();
    let mut synced = Vec::new();
    for (i, _) in e.plans.iter().enumerate() {
        let p = e.store.picked(e.tids[i])?;
        if p.total() > 0 {
            synced.push(i);
        }
        total.insert += p.insert;
        total.update += p.update;
        total.delete += p.delete;
    }
    if total.total() == 0 {
        return Err(DbError::config(trs!(COMMANDS_NO_ROWS_CHECKED_SYNC)));
    }
    state.forget_table_metas(&e.target.conn_id);
    let conn = state.open_saved(&saved, Some(&e.target.database)).await?;
    let rel = conn.relational()?.clone();
    let started = Instant::now();
    job.update(true, |p| {
        p.stage = trs!(COMMANDS_STARTING_SYNC).into();
        p.phase = Phase::Sync;
        p.rows = 0;
        p.total_rows = Some(total.total());
    });
    let outcome = Sync {
        kind: e.kind,
        conn: rel.as_ref(),
        render: Render {
            kind: e.kind,
            target: &e.tgt,
            plans: &e.plans,
            st: &st,
        },
        plans: &e.plans,
        tids: &e.tids,
        store: &e.store,
        st: &st,
        job,
        total: total.total(),
    }
    .run()
    .await;
    close(conn).await;
    // One line in the history, not every statement.
    let summary = if outcome.ok {
        tr!(
            COMMANDS_DATA_SYNC_INSERTED_INSERTED_UPDATED,
            inserted = outcome.inserted,
            updated = outcome.updated,
            deleted = outcome.deleted,
            synced_count = synced.len()
        )
    } else {
        tr!(
            COMMANDS_DATA_SYNC_ROLLED_BACK_PLANNED,
            insert = total.insert,
            update = total.update,
            delete = total.delete,
            synced_count = synced.len()
        )
    };
    state.history.record(NewEntry {
        conn_id: e.target.conn_id.clone(),
        conn_name: cfg.name.clone(),
        kind: e.kind,
        database: Some(e.target.database.clone()).filter(|d| !d.is_empty()),
        statement: summary,
        executed_at: now_ms(),
        elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
        rows: None,
        has_more: false,
        affected: outcome
            .ok
            .then_some(outcome.inserted + outcome.updated + outcome.deleted),
        error: if outcome.cancelled {
            Some(trs!(COMMANDS_CANCELED_ROLLED_BACK).into())
        } else {
            outcome.error.as_ref().map(|e| e.message.clone())
        },
    });
    state.forget_table_metas(&e.target.conn_id);
    if !outcome.ok {
        return Ok(SyncOutcome {
            outcome,
            after: None,
            after_error: None,
        });
    }
    // Compare the synced tables again.
    // The same job shows its progress; stopping it now only stops the re-compare
    // (the sync is committed).
    job.update(true, |p| {
        p.stage = trs!(COMMANDS_COMPARING_AGAIN).into();
        p.phase = Phase::CompareAgain;
    });
    let (after, after_error) = match compare_plans(state, &e, Some(&synced), job).await {
        Ok((_, true)) => (
            None,
            Some(trs!(COMMANDS_STOPPED_SYNC_ALREADY_COMMITTED).to_owned()),
        ),
        Ok((tables, false)) => {
            let mut r = e.result.lock().unwrap_or_else(|e| e.into_inner());
            for (i, t) in tables {
                if let Some(slot) = r.tables.iter_mut().find(|x| x.name == e.plans[i].name) {
                    *slot = t;
                }
            }
            (Some(r.clone()), None)
        }
        Err(err) => (None, Some(err.message)),
    };
    Ok(SyncOutcome {
        outcome,
        after,
        after_error,
    })
}

#[tauri::command]
pub async fn data_diff_prefs_get(
    prefs: State<'_, DataDiffPrefs>,
    key: Option<String>,
) -> DbResult<Option<serde_json::Value>> {
    Ok(prefs.0.get(key.as_deref()))
}

#[tauri::command]
pub async fn data_diff_prefs_save(
    prefs: State<'_, DataDiffPrefs>,
    key: String,
    value: serde_json::Value,
) -> DbResult<()> {
    prefs.0.save(&key, value, now_ms())
}
