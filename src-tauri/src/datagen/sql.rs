//! Generating rows into MySQL, PostgreSQL and SQLite tables.
//!
//! Tables go parents first (by their foreign keys). For each table the rows are made on a
//! blocking thread and handed over in batches through a small channel, so making and
//! inserting overlap and memory stays flat; each batch is one `bulk_insert` (PostgreSQL
//! `COPY`, MySQL multi-row INSERT, SQLite one prepared statement) under a savepoint. A batch
//! the database rejects is retried row by row to find the rows at fault: "stop" reports the
//! first one (and rolls back), "skip" leaves them out and reports why.
//!
//! Transactions: everything in one (default; failing or stopping rolls everything back), or
//! one per batch (what was committed stays).

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Instant;

use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;

use super::gen::{convert_text, Gen, Locale};
use super::plan::{describe, ColumnPlan, Described};
use super::rows::{ColumnSpec, RowMaker};
use crate::drivers::{DbKind, RelationalConnection, TableRef};
use crate::edit::Param;
use crate::error::{DbError, DbResult, ErrorKind};
use crate::transfer::job::{self, Job, Summary};
use crate::transfer::sqlgen;
use crate::value::Cell;

/// Most rows per table.
pub const MAX_ROWS: u64 = 10_000_000;
/// Referenced keys and existing unique values read at most.
const MAX_KEYS: usize = 1_000_000;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TableRequest {
    pub table: TableRef,
    pub rows: u64,
    #[serde(default)]
    pub columns: Vec<ColumnSpec>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Commit {
    /// One transaction for everything: a failure or a stop rolls it all back.
    #[default]
    All,
    /// Commit after every batch.
    Batch,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum OnError {
    #[default]
    Stop,
    Skip,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SqlRequest {
    pub tables: Vec<TableRequest>,
    #[serde(default)]
    pub locale: Locale,
    #[serde(default)]
    pub seed: Option<u64>,
    #[serde(default)]
    pub commit: Commit,
    #[serde(default)]
    pub on_error: OnError,
    #[serde(default)]
    pub batch_size: Option<u32>,
}

/// A table for the dialog.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TablePlan {
    pub table: TableRef,
    pub columns: Vec<ColumnPlan>,
    /// Rows now (estimate for PostgreSQL / MySQL).
    pub rows: Option<u64>,
    /// Tables it references.
    pub references: Vec<String>,
}

/// Preview of one table.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PreviewTable {
    pub table: TableRef,
    pub columns: Vec<String>,
    /// Text of each value; `None` is NULL.
    pub rows: Vec<Vec<Option<String>>>,
    pub notes: Vec<String>,
    pub error: Option<DbError>,
}

pub async fn plans(
    conn: &dyn RelationalConnection,
    dialect: DbKind,
    tables: &[TableRef],
    locale: Locale,
) -> DbResult<Vec<TablePlan>> {
    let mut out = Vec::new();
    for t in tables {
        let d = describe(conn, dialect, t, locale).await?;
        let mut refs: Vec<String> = d.fks.iter().map(|f| f.table.name.clone()).collect();
        refs.dedup();
        out.push(TablePlan {
            table: d.table.clone(),
            columns: d.columns.clone(),
            rows: d.rows,
            references: refs,
        });
    }
    Ok(out)
}

fn same_table(a: &TableRef, b: &TableRef) -> bool {
    a.name == b.name
        && a.database == b.database
        && a.schema.as_deref().unwrap_or("") == b.schema.as_deref().unwrap_or("")
}

/// Parents first. Cycles keep the given order for the tables in them.
pub fn order(tables: &[(TableRequest, Described)]) -> Vec<usize> {
    let n = tables.len();
    let deps: Vec<Vec<usize>> = tables
        .iter()
        .enumerate()
        .map(|(i, (_, d))| {
            (0..n)
                .filter(|&j| {
                    j != i
                        && d.fks
                            .iter()
                            .any(|f| same_table(&f.table, &tables[j].1.table))
                })
                .collect()
        })
        .collect();
    let mut done = vec![false; n];
    let mut out = Vec::with_capacity(n);
    while out.len() < n {
        let ready = (0..n).find(|&i| !done[i] && deps[i].iter().all(|&j| done[j]));
        // A cycle: take the first left.
        let i = ready.unwrap_or_else(|| (0..n).find(|&i| !done[i]).unwrap_or(0));
        done[i] = true;
        out.push(i);
    }
    out
}

/// Whether foreign key `fi` is filled from its table (some column set to 外键).
fn fk_used(d: &Described, specs: &[ColumnSpec], fi: usize) -> bool {
    d.fks[fi].columns.iter().any(|&c| {
        let col = &d.columns[c];
        let gen = specs
            .iter()
            .find(|s| s.name == col.name)
            .map_or(&col.suggested, |s| &s.gen);
        matches!(gen, Gen::Foreign)
    })
}

fn cell_text(c: &Cell) -> Option<String> {
    match c {
        Cell::Null => None,
        Cell::Text(s) => Some(s.clone()),
        other => serde_json::to_value(other).ok().map(|v| v.to_string()),
    }
}

/// Distinct values of `columns` of `table` (not all NULL), at most `limit` rows.
async fn distinct_rows(
    conn: &dyn RelationalConnection,
    dialect: DbKind,
    table: &TableRef,
    columns: &[String],
    limit: usize,
) -> DbResult<Vec<Vec<Option<String>>>> {
    let cols: Vec<String> = columns.iter().map(|c| sqlgen::quote(dialect, c)).collect();
    let not_null: Vec<String> = cols.iter().map(|c| format!("{c} IS NOT NULL")).collect();
    let sql = format!(
        "SELECT DISTINCT {} FROM {} WHERE {} LIMIT {}",
        cols.join(", "),
        sqlgen::table_ref(dialect, table),
        not_null.join(" AND "),
        limit
    );
    let mut sets = conn.execute(&sql, limit).await?;
    let r = sets.pop().unwrap_or_default();
    Ok(r.rows
        .iter()
        .map(|row| row.iter().map(cell_text).collect())
        .collect())
}

/// Everything a table needs read before its rows are made.
#[allow(clippy::too_many_arguments)]
async fn prepare(
    conn: &dyn RelationalConnection,
    dialect: DbKind,
    d: &Described,
    req: &TableRequest,
    locale: Locale,
    seed: u64,
    rows: u64,
    in_run: &[TableRef],
    preview: bool,
) -> DbResult<RowMaker> {
    let mut parents = HashMap::new();
    let mut placeholders = HashMap::new();
    for (fi, fk) in d.fks.iter().enumerate() {
        if !fk_used(d, &req.columns, fi) {
            continue;
        }
        let limit = if preview { 10_000 } else { MAX_KEYS };
        let found = distinct_rows(conn, dialect, &fk.table, &fk.ref_columns, limit).await?;
        let keys: Vec<Vec<Param>> = found
            .into_iter()
            .map(|row| {
                row.iter()
                    .zip(&fk.columns)
                    .map(|(v, &c)| {
                        v.as_deref()
                            .map_or(Param::Null, |s| convert_text(&d.columns[c].target, s))
                    })
                    .collect()
            })
            .collect();
        if keys.is_empty() && preview && in_run.iter().any(|t| same_table(t, &fk.table)) {
            placeholders.insert(fi, tr!(DATAGEN_NEW_VALUE_NAME, name = fk.table.name));
        }
        parents.insert(fi, Arc::new(keys));
    }
    let mut maker = RowMaker::new(d, &req.columns, locale, seed, rows, &parents, &placeholders)?;
    for cols in maker.existing_wanted() {
        let names: Vec<String> = cols.iter().map(|&c| d.columns[c].name.clone()).collect();
        let found = distinct_rows(conn, dialect, &d.table, &names, MAX_KEYS + 1).await?;
        if found.len() > MAX_KEYS {
            maker.notes.push(tr!(
                DATAGEN_NAME_ALREADY_HAS_OVER_1_MILLION,
                name = d.table.name,
                names = names.join(", ")
            ));
            continue;
        }
        let set: HashSet<String> = found
            .into_iter()
            .map(|row| {
                row.iter()
                    .map(|v| v.clone().unwrap_or_else(|| "\u{0}".into()))
                    .collect::<Vec<_>>()
                    .join("\u{1f}")
            })
            .collect();
        maker.set_existing(&cols, set);
    }
    for c in maker.sequences_wanted() {
        let col = sqlgen::quote(dialect, &d.columns[c].name);
        let sql = format!(
            "SELECT MAX({col}) FROM {}",
            sqlgen::table_ref(dialect, &d.table)
        );
        let mut sets = conn.execute(&sql, 1).await?;
        let max = sets
            .pop()
            .and_then(|r| r.rows.into_iter().next())
            .and_then(|row| row.first().and_then(cell_text))
            .and_then(|s| {
                s.trim()
                    .split('.')
                    .next()
                    .and_then(|x| x.parse::<i64>().ok())
            });
        maker.set_sequence_start(c, max.map_or(1, |m| m.saturating_add(1)));
    }
    Ok(maker)
}

fn check_request(req: &SqlRequest) -> DbResult<()> {
    if req.tables.is_empty() {
        return Err(DbError::query(trs!(DATAGEN_NO_TABLES_CHOSEN)));
    }
    for t in &req.tables {
        if t.rows > MAX_ROWS {
            return Err(DbError::query(tr!(
                DATAGEN_NAME_ASKS_ROWS_LIMIT_10,
                name = t.table.name,
                rows = job::count(t.rows)
            )));
        }
    }
    Ok(())
}

async fn describe_all(
    conn: &dyn RelationalConnection,
    dialect: DbKind,
    req: &SqlRequest,
) -> DbResult<Vec<(TableRequest, Described)>> {
    let mut out = Vec::new();
    for t in &req.tables {
        out.push((
            t.clone(),
            describe(conn, dialect, &t.table, req.locale).await?,
        ));
    }
    Ok(out)
}

pub fn random_seed() -> u64 {
    let t = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(1);
    // Short enough to type back in.
    super::rng::mix(t) % 1_000_000_000
}

/// The first `n` rows of each table, as the run would make them (same seed).
pub async fn preview(
    conn: &dyn RelationalConnection,
    dialect: DbKind,
    req: &SqlRequest,
    n: usize,
) -> DbResult<Vec<PreviewTable>> {
    check_request(req)?;
    let seed = req.seed.unwrap_or_else(random_seed);
    let tables = describe_all(conn, dialect, req).await?;
    let in_run: Vec<TableRef> = tables.iter().map(|(_, d)| d.table.clone()).collect();
    let mut out = Vec::new();
    for i in order(&tables) {
        let (t, d) = &tables[i];
        let rows = t.rows.max(1);
        let made = async {
            let mut maker =
                prepare(conn, dialect, d, t, req.locale, seed, rows, &in_run, true).await?;
            let mut data = Vec::new();
            for _ in 0..(n as u64).min(rows) {
                let row = maker.next_row()?;
                data.push(row.iter().map(preview_text).collect());
            }
            DbResult::Ok((maker.columns.clone(), data, maker.notes.clone()))
        }
        .await;
        out.push(match made {
            Ok((columns, rows, notes)) => PreviewTable {
                table: d.table.clone(),
                columns,
                rows,
                notes,
                error: None,
            },
            Err(e) => PreviewTable {
                table: d.table.clone(),
                columns: Vec::new(),
                rows: Vec::new(),
                notes: Vec::new(),
                error: Some(e),
            },
        });
    }
    Ok(out)
}

fn preview_text(p: &Param) -> Option<String> {
    match p {
        Param::Null => None,
        Param::Bytes(b) => Some(format!(
            "0x{}",
            crate::value::hex_prefix(b, b.len().min(32))
        )),
        p => p.as_text(),
    }
}

async fn exec(conn: &dyn RelationalConnection, sql: &str) -> DbResult<()> {
    conn.execute(sql, 1).await.map(|_| ())
}

fn begin_sql(dialect: DbKind) -> &'static str {
    if dialect == DbKind::Mysql {
        "START TRANSACTION"
    } else {
        "BEGIN"
    }
}

/// `bulk_insert`, stopped when the job is.
async fn insert(
    conn: &dyn RelationalConnection,
    job: &Job,
    table: &str,
    columns: &[String],
    rows: Vec<Vec<Param>>,
) -> DbResult<u64> {
    let run = conn.bulk_insert(table, columns, rows);
    tokio::pin!(run);
    tokio::select! {
        r = &mut run => r,
        _ = job.cancelled() => {
            let _ = conn.cancel().await;
            let _ = (&mut run).await;
            Err(job::cancelled())
        }
    }
}

fn fatal(e: &DbError, job: &Job) -> bool {
    e.kind == ErrorKind::Connection || job::is_cancel(e) || job.is_cancelled()
}

/// Text of a failing row for the message: `col = value, …`, shortened.
fn row_text(columns: &[String], row: &[Param]) -> String {
    let parts: Vec<String> = columns
        .iter()
        .zip(row)
        .map(|(c, v)| {
            let t = preview_text(v).unwrap_or_else(|| "NULL".into());
            format!("{c} = {}", job::excerpt(&t, 40))
        })
        .collect();
    job::excerpt(&parts.join(trs!(DATAGEN_LIST_SEP)), 400)
}

struct Failure {
    row: u64,
    message: String,
}

struct Totals {
    rows: u64,
    skipped: u64,
    failures: Vec<Failure>,
    /// Rows committed (one transaction per batch), for messages after a failure.
    committed: u64,
}

pub async fn run(
    conn: Arc<dyn RelationalConnection>,
    dialect: DbKind,
    req: &SqlRequest,
    job: &Arc<Job>,
) -> DbResult<Summary> {
    let started = Instant::now();
    check_request(req)?;
    let seed = req.seed.unwrap_or_else(random_seed);
    let tables = describe_all(&*conn, dialect, req).await?;
    let in_run: Vec<TableRef> = tables.iter().map(|(_, d)| d.table.clone()).collect();
    let ordering = order(&tables);
    let total: u64 = tables.iter().map(|(t, _)| t.rows).sum();
    job.update(true, |p| {
        p.stage = trs!(DATAGEN_PREPARING).into();
        p.total_rows = Some(total);
        p.items_total = tables.len() as u32;
    });
    let mut totals = Totals {
        rows: 0,
        skipped: 0,
        failures: Vec::new(),
        committed: 0,
    };
    let mut notes = Vec::new();
    let all = req.commit == Commit::All;
    if all {
        exec(&*conn, begin_sql(dialect)).await?;
    }
    let result: DbResult<()> = async {
        for (done, &i) in ordering.iter().enumerate() {
            let (t, d) = &tables[i];
            job.update(true, |p| {
                p.stage = tr!(DATAGEN_GENERATING_NAME, name = d.table.name);
                p.items_done = done as u32;
            });
            if t.rows == 0 {
                continue;
            }
            let before = totals.rows;
            let mut maker = prepare(
                &*conn, dialect, d, t, req.locale, seed, t.rows, &in_run, false,
            )
            .await?;
            notes.append(&mut maker.notes);
            fill(&conn, dialect, req, d, t.rows, maker, job, &mut totals).await?;
            notes.push(tr!(
                DATAGEN_NAME_ROWS,
                name = d.table.name,
                rows = job::count(totals.rows - before)
            ));
        }
        Ok(())
    }
    .await;
    match result {
        Ok(()) => {
            if all {
                exec(&*conn, "COMMIT").await?;
            }
        }
        Err(e) => {
            let _ = exec(&*conn, "ROLLBACK").await;
            if !all && totals.committed > 0 && !job::is_cancel(&e) {
                let hint = tr!(
                    DATAGEN_EACH_BATCH_COMMITS_COMMITTED_BEFORE,
                    committed = job::count(totals.committed)
                );
                return Err(e.with_hint(hint));
            }
            if job::is_cancel(&e) && !all {
                let mut c = job::cancelled();
                c.message = tr!(
                    DATAGEN_STOPPED_COMMITTED_ROWS_STAY_TABLE,
                    committed = job::count(totals.committed)
                );
                return Err(c);
            }
            return Err(e);
        }
    }
    let mut summary = Summary {
        affected: None,
        before: None,
        rows: totals.rows,
        skipped: totals.skipped,
        partly: 0,
        failed: 0,
        lost: 0,
        elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
        files: Vec::new(),
        notes,
    };
    if totals.skipped > 0 {
        summary.notes.push(tr!(
            DATAGEN_SKIPPED_FAILED_INSERT_WERE_SKIPPED,
            skipped = job::count(totals.skipped)
        ));
        for f in totals.failures.iter().take(10) {
            summary.notes.push(tr!(
                DATAGEN_ROW_ROW_MESSAGE,
                row = f.row,
                message = f.message
            ));
        }
    }
    summary
        .notes
        .push(tr!(DATAGEN_SEED_SEED_SAME_SEED_SETTINGS, seed));
    job.update(true, |p| {
        p.rows = totals.rows;
        p.errors = totals.skipped;
        p.items_done = tables.len() as u32;
    });
    Ok(summary)
}

#[allow(clippy::too_many_arguments)]
async fn fill(
    conn: &Arc<dyn RelationalConnection>,
    dialect: DbKind,
    req: &SqlRequest,
    d: &Described,
    rows: u64,
    maker: RowMaker,
    job: &Arc<Job>,
    totals: &mut Totals,
) -> DbResult<()> {
    let batch = req.batch_size.unwrap_or(5_000).clamp(1, 100_000) as u64;
    let table = sqlgen::table_ref(dialect, &d.table);
    let columns: Vec<String> = maker
        .columns
        .iter()
        .map(|c| sqlgen::quote(dialect, c))
        .collect();
    let names = maker.columns.clone();
    let (tx, mut rx) = mpsc::channel::<DbResult<Vec<Vec<Param>>>>(2);
    let gen_job = job.clone();
    let maker_thread = crate::i18n::spawn_blocking(move || {
        let mut maker = maker;
        let mut left = rows;
        while left > 0 {
            if gen_job.is_cancelled() {
                return;
            }
            let n = left.min(batch);
            let mut out = Vec::with_capacity(n as usize);
            for _ in 0..n {
                match maker.next_row() {
                    Ok(r) => out.push(r),
                    Err(e) => {
                        let _ = tx.blocking_send(Err(e));
                        return;
                    }
                }
            }
            left -= n;
            if tx.blocking_send(Ok(out)).is_err() {
                return;
            }
        }
    });
    let per_batch = req.commit == Commit::Batch;
    let mut first_row = 1u64;
    let outcome: DbResult<()> = async {
        while let Some(b) = rx.recv().await {
            let b = b?;
            job.check()?;
            let n = b.len() as u64;
            if per_batch {
                exec(&**conn, begin_sql(dialect)).await?;
            }
            let inserted = insert_batch(
                &**conn,
                job,
                req.on_error,
                &table,
                &columns,
                &names,
                b,
                first_row,
                totals,
            )
            .await?;
            if per_batch {
                exec(&**conn, "COMMIT").await?;
                totals.committed += inserted;
            }
            totals.rows += inserted;
            first_row += n;
            let (r, s) = (totals.rows, totals.skipped);
            job.update(false, |p| {
                p.rows = r;
                p.errors = s;
            });
        }
        Ok(())
    }
    .await;
    drop(rx);
    let _ = maker_thread.await;
    outcome?;
    job.check()
}

#[allow(clippy::too_many_arguments)]
async fn insert_batch(
    conn: &dyn RelationalConnection,
    job: &Job,
    on_error: OnError,
    table: &str,
    columns: &[String],
    names: &[String],
    rows: Vec<Vec<Param>>,
    first_row: u64,
    totals: &mut Totals,
) -> DbResult<u64> {
    exec(conn, "SAVEPOINT dbclient_gen").await?;
    let n = rows.len() as u64;
    // Kept for the row-by-row retry; generated values are small next to a round trip.
    let copy = rows.clone();
    match insert(conn, job, table, columns, rows).await {
        Ok(_) => {
            exec(conn, "RELEASE SAVEPOINT dbclient_gen").await?;
            Ok(n)
        }
        Err(e) if fatal(&e, job) => Err(if job.is_cancelled() {
            job::cancelled()
        } else {
            e
        }),
        Err(_) => {
            exec(conn, "ROLLBACK TO SAVEPOINT dbclient_gen").await?;
            let mut ok = 0;
            for (i, row) in copy.into_iter().enumerate() {
                job.check()?;
                let shown = row.clone();
                match insert(conn, job, table, columns, vec![row]).await {
                    Ok(_) => {
                        exec(conn, "RELEASE SAVEPOINT dbclient_gen").await?;
                        exec(conn, "SAVEPOINT dbclient_gen").await?;
                        ok += 1;
                    }
                    Err(e) if fatal(&e, job) => {
                        return Err(if job.is_cancelled() {
                            job::cancelled()
                        } else {
                            e
                        });
                    }
                    Err(e) => {
                        exec(conn, "ROLLBACK TO SAVEPOINT dbclient_gen").await?;
                        let at = first_row + i as u64;
                        let reason = match &e.detail {
                            Some(d) if !d.is_empty() => {
                                tr!(DATAGEN_MESSAGE_D, message = e.message, d)
                            }
                            _ => e.message.clone(),
                        };
                        if on_error == OnError::Stop {
                            return Err(DbError::query(tr!(
                                DATAGEN_ROW_FAILED_INSERT_REASON,
                                at,
                                reason
                            ))
                            .with_detail(row_text(names, &shown))
                            .with_hint(trs!(DATAGEN_ROLLED_BACK_CHANGE_COLUMNS_GENERATOR)));
                        }
                        totals.skipped += 1;
                        if totals.failures.len() < 10 {
                            totals.failures.push(Failure {
                                row: at,
                                message: tr!(
                                    DATAGEN_REASON_SHOWN,
                                    reason,
                                    shown = row_text(names, &shown)
                                ),
                            });
                        }
                    }
                }
            }
            exec(conn, "RELEASE SAVEPOINT dbclient_gen").await?;
            Ok(ok)
        }
    }
}
