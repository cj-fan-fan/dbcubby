//! Importing a file into a table of PostgreSQL, MySQL or SQLite.
//!
//! The file is read on a blocking thread and handed over in batches; each batch becomes one
//! multi-row INSERT with bound parameters (never values pasted into SQL). Everything runs in
//! one transaction:
//! - "roll back everything" (default): the first failing row stops the import and nothing
//!   stays (MySQL: a table the import created is dropped again, its DDL cannot be rolled back);
//! - "skip failing rows": each batch runs under a savepoint; a failing batch is retried row
//!   by row and the rows that fail go to an error file (CSV) with the reason.
//!
//! Cancelling rolls back. "Truncate first" deletes inside the same transaction (`DELETE`, not
//! `TRUNCATE`, so it rolls back too); "upsert" uses the table's primary key.

use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Instant;

use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;

use super::csv::{CsvOptions, CsvWriter};
use super::infer::{parse_bool, parse_datetime, parse_time, DateFormat, Parsed};
use super::job::{self, Job, Summary};
use super::source::{self, FileFormat, FileSpec, SourceRow};
use super::sqlgen;
use super::value::{XColumn, XValue};
use crate::drivers::{DbKind, RelationalConnection, TableRef};
use crate::edit::{self, EditColumn, EditorKind, KeyKind, Param};
use crate::error::{DbError, DbResult, ErrorKind};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Mode {
    #[default]
    Append,
    /// Delete every row first (same transaction).
    Truncate,
    /// Insert, or update the row with the same primary key.
    Upsert,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum OnError {
    #[default]
    Rollback,
    Skip,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Mapping {
    /// Column of the file (index in the preview's columns).
    pub source: usize,
    /// Column of the table.
    pub target: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NewColumn {
    pub name: String,
    /// Type in the target's dialect (`bigint`, `VARCHAR(255)`…), from the inference.
    pub type_name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NewTable {
    pub columns: Vec<NewColumn>,
    #[serde(default)]
    pub primary_key: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportRequest {
    pub file: FileSpec,
    /// The file's columns as the preview showed them (JSON keys are matched by name).
    pub source_columns: Vec<String>,
    pub target: TableRef,
    /// Create the table first.
    #[serde(default)]
    pub create: Option<NewTable>,
    pub mapping: Vec<Mapping>,
    /// Text that also means NULL (an empty unquoted field always does), e.g. `NULL`, `\N`.
    #[serde(default)]
    pub null_text: Option<String>,
    #[serde(default)]
    pub date_format: DateFormat,
    #[serde(default)]
    pub mode: Mode,
    #[serde(default)]
    pub on_error: OnError,
    /// "Skip" mode: where failing rows go; default `<file>.errors.csv` next to the file.
    #[serde(default)]
    pub error_file: Option<String>,
}

/// One target column of the import.
struct Target {
    source: usize,
    col: EditColumn,
    /// PostgreSQL `GENERATED ALWAYS AS IDENTITY`: needs `OVERRIDING SYSTEM VALUE`.
    identity_always: bool,
}

const MAX_PARAMS: usize = 30_000;
const MAX_BATCH: usize = 1_000;

/// Runs an import on a connection of its own. The table may be created first.
pub async fn run(
    conn: Arc<dyn RelationalConnection>,
    dialect: DbKind,
    req: &ImportRequest,
    job: &Arc<Job>,
) -> DbResult<Summary> {
    let started = Instant::now();
    if req.mapping.is_empty() {
        return Err(DbError::query(trs!(TRANSFER_NO_COLUMNS_IMPORT))
            .with_hint(trs!(TRANSFER_PICK_LEAST_ONE_COLUMN_COLUMN)));
    }
    // Before the table is created, emptied or written to.
    let mut file = req.file.clone();
    let read_as = file.settle_encoding(&req.source_columns, job).await?;
    let path = PathBuf::from(&req.file.path);
    let file_size = std::fs::metadata(&path).map(|m| m.len()).ok();
    let table = sqlgen::table_ref(dialect, &req.target);
    job.update(true, |p| {
        p.stage = tr!(TRANSFER_IMPORTING_NAME, name = req.target.name);
        p.total_bytes = if req.file.format == FileFormat::Xlsx {
            None
        } else {
            file_size
        };
    });

    let mut created = false;
    if let Some(new) = &req.create {
        if dialect == DbKind::Mysql {
            // DDL commits on its own in MySQL: create before the transaction, drop on failure.
            exec(&*conn, &create_sql(dialect, &table, new)?).await?;
            created = true;
        }
    }
    exec(&*conn, begin_sql(dialect)).await?;
    let result = async {
        if let Some(new) = &req.create {
            if dialect != DbKind::Mysql {
                exec(&*conn, &create_sql(dialect, &table, new)?).await?;
            }
        }
        import_rows(conn.clone(), dialect, req, &file, &table, job).await
    }
    .await;
    match result {
        Ok(mut summary) => {
            if let Err(e) = exec(&*conn, "COMMIT").await {
                let _ = exec(&*conn, "ROLLBACK").await;
                if created {
                    let _ = exec(&*conn, &format!("DROP TABLE {table}")).await;
                }
                return Err(e);
            }
            summary.notes.extend(read_as);
            summary.elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
            job.update(true, |p| {
                p.rows = summary.rows;
                p.errors = summary.skipped;
            });
            Ok(summary)
        }
        Err(e) => {
            // A cancelled statement may still be finishing: the rollback waits for it.
            let _ = exec(&*conn, "ROLLBACK").await;
            if created {
                let _ = exec(&*conn, &format!("DROP TABLE {table}")).await;
            }
            Err(e)
        }
    }
}

fn begin_sql(dialect: DbKind) -> &'static str {
    match dialect {
        DbKind::Mysql => "START TRANSACTION",
        _ => "BEGIN",
    }
}

async fn exec(conn: &dyn RelationalConnection, sql: &str) -> DbResult<()> {
    conn.execute(sql, 1).await.map(|_| ())
}

/// `CREATE TABLE` of a new table (names quoted, types as the user left them).
pub fn create_sql(dialect: DbKind, table: &str, new: &NewTable) -> DbResult<String> {
    if new.columns.is_empty() {
        return Err(DbError::query(trs!(TRANSFER_NEW_TABLE_NEEDS_LEAST_ONE)));
    }
    let mut defs: Vec<String> = Vec::new();
    for c in &new.columns {
        let name = c.name.trim();
        let ty = c.type_name.trim();
        if name.is_empty() {
            return Err(DbError::query(trs!(TRANSFER_COLUMN_NAMES_CANT_EMPTY)));
        }
        if ty.is_empty() || ty.contains(';') {
            return Err(DbError::query(tr!(
                TRANSFER_INVALID_TYPE_COLUMN_NAME_TY,
                name,
                ty
            )));
        }
        defs.push(format!("  {} {ty}", sqlgen::quote(dialect, name)));
    }
    if !new.primary_key.is_empty() {
        let cols: Vec<String> = new
            .primary_key
            .iter()
            .map(|c| sqlgen::quote(dialect, c))
            .collect();
        defs.push(format!("  PRIMARY KEY ({})", cols.join(", ")));
    }
    Ok(format!("CREATE TABLE {table} (\n{}\n)", defs.join(",\n")))
}

/// A batch of rows from the reading thread.
type Batch = Vec<SourceRow>;

async fn import_rows(
    conn: Arc<dyn RelationalConnection>,
    dialect: DbKind,
    req: &ImportRequest,
    file: &FileSpec,
    table: &str,
    job: &Arc<Job>,
) -> DbResult<Summary> {
    let meta = conn.table_meta(&req.target).await?;
    let mut targets: Vec<Target> = Vec::new();
    for m in &req.mapping {
        let col = meta
            .columns
            .iter()
            .find(|c| c.name == m.target)
            .ok_or_else(|| {
                DbError::query(tr!(
                    TRANSFER_TABLE_NAME_HAS_NO_COLUMN,
                    name = req.target.name,
                    target = m.target
                ))
            })?;
        let identity_always = col.identity_always;
        if col.generated {
            return Err(DbError::query(tr!(
                TRANSFER_COLUMN_NAME_GENERATED_COLUMN_COMPUTED,
                name = col.name
            ))
            .with_hint(trs!(TRANSFER_SKIP_COLUMN_COLUMN_MAPPING)));
        }
        if m.source >= req.source_columns.len() {
            return Err(DbError::query(tr!(
                TRANSFER_FILE_HAS_NO_COLUMN_NUMBER,
                number = m.source + 1
            )));
        }
        targets.push(Target {
            source: m.source,
            col: col.clone(),
            identity_always,
        });
    }
    let key: Vec<String> = if req.mode == Mode::Upsert {
        let key = meta
            .key
            .as_ref()
            .filter(|k| matches!(k.kind, KeyKind::Primary | KeyKind::Unique))
            .ok_or_else(|| {
                DbError::query(tr!(
                    TRANSFER_TABLE_NAME_HAS_NO_PRIMARY,
                    name = req.target.name
                ))
            })?;
        for k in &key.columns {
            if !targets.iter().any(|t| &t.col.name == k) {
                return Err(
                    DbError::query(tr!(TRANSFER_UPDATING_PRIMARY_KEY_NEEDS_PRIMARY, k))
                        .with_hint(trs!(TRANSFER_PICK_FILE_COLUMN_PRIMARY_KEY)),
                );
            }
        }
        key.columns.clone()
    } else {
        Vec::new()
    };

    if req.mode == Mode::Truncate {
        job.update(true, |p| {
            p.stage = tr!(TRANSFER_EMPTYING_NAME, name = req.target.name)
        });
        exec(&*conn, &format!("DELETE FROM {table}")).await?;
        job.update(true, |p| {
            p.stage = tr!(TRANSFER_IMPORTING_NAME, name = req.target.name)
        });
    }

    let per_batch = (MAX_PARAMS / targets.len().max(1)).clamp(1, MAX_BATCH);
    let builder = InsertSql::new(dialect, table, &targets, &key);
    let null_text = req.null_text.clone().filter(|t| !t.is_empty());

    // Reading thread.
    let (tx, mut rx) = mpsc::channel::<DbResult<Batch>>(2);
    let counter = Arc::new(AtomicU64::new(0));
    let spec = file.clone();
    let names = req.source_columns.clone();
    let read_counter = counter.clone();
    let reader_job = job.clone();
    let reader = crate::i18n::spawn_blocking(move || {
        let path = PathBuf::from(&spec.path);
        let mut batch: Batch = Vec::with_capacity(per_batch);
        let mut json_names = names.clone();
        let mut send_err = false;
        let r = source::read_rows(
            &spec,
            &path,
            Some(read_counter),
            &mut |file_names, mut row| {
                if reader_job.is_cancelled() {
                    return Ok(false);
                }
                // JSON: keys may come in another order than in the preview.
                if matches!(spec.format, FileFormat::Json | FileFormat::Jsonl)
                    && file_names != names.as_slice()
                {
                    let mut values = vec![None; names.len()];
                    for (i, n) in file_names.iter().enumerate() {
                        if let Some(j) = names.iter().position(|x| x == n) {
                            values[j] = row.values.get(i).cloned().flatten();
                        }
                    }
                    row.values = values;
                }
                batch.push(row);
                if batch.len() >= per_batch {
                    let full = std::mem::replace(&mut batch, Vec::with_capacity(per_batch));
                    if tx.blocking_send(Ok(full)).is_err() {
                        send_err = true;
                        return Ok(false);
                    }
                }
                Ok(true)
            },
            &mut json_names,
        );
        match r {
            Ok(()) if !batch.is_empty() && !send_err => {
                let _ = tx.blocking_send(Ok(batch));
            }
            Ok(()) => {}
            Err(e) => {
                let _ = tx.blocking_send(Err(e));
            }
        }
    });

    let mut summary = Summary::default();
    let mut errors: Option<ErrorFile> = None;
    let error_path = req
        .error_file
        .clone()
        .map(PathBuf::from)
        .unwrap_or_else(|| default_error_path(Path::new(&req.file.path)));
    let outcome: DbResult<()> = async {
        while let Some(batch) = rx.recv().await {
            let batch = batch?;
            job.check()?;
            let rows: Vec<(u64, Vec<Param>, &SourceRow)> = batch
                .iter()
                .map(|r| {
                    (
                        r.line,
                        params_of(dialect, &targets, r, null_text.as_deref(), req.date_format),
                        r,
                    )
                })
                .collect();
            let broken: Vec<(usize, String)> = rows
                .iter()
                .enumerate()
                .filter(|(_, (_, _, r))| r.extra > 0)
                .map(|(i, (_, _, r))| (i, tr!(TRANSFER_ROW_HAS_EXTRA_MORE_FIELDS, extra = r.extra)))
                .collect();
            let good: Vec<&(u64, Vec<Param>, &SourceRow)> = rows
                .iter()
                .enumerate()
                .filter(|(i, _)| !broken.iter().any(|(b, _)| b == i))
                .map(|(_, r)| r)
                .collect();
            if let Some((i, msg)) = broken.first() {
                if req.on_error == OnError::Rollback {
                    return Err(row_error(rows[*i].0, msg));
                }
            }
            // The batch in one statement, under a savepoint.
            let mut failed: Vec<(u64, &SourceRow, String)> = broken
                .iter()
                .map(|(i, m)| (rows[*i].0, rows[*i].2, m.clone()))
                .collect();
            if !good.is_empty() {
                let (sql, params) = builder.statement(good.iter().map(|r| &r.1));
                exec(&*conn, "SAVEPOINT dbclient_import").await?;
                match run_insert(&*conn, job, &sql, params).await {
                    Ok(()) => {
                        exec(&*conn, "RELEASE SAVEPOINT dbclient_import").await?;
                        summary.rows += good.len() as u64;
                    }
                    Err(e)
                        if e.kind == ErrorKind::Connection
                            || job::is_cancel(&e)
                            || job.is_cancelled() =>
                    {
                        return Err(if job.is_cancelled() {
                            job::cancelled()
                        } else {
                            e
                        });
                    }
                    Err(_) => {
                        exec(&*conn, "ROLLBACK TO SAVEPOINT dbclient_import").await?;
                        // Row by row, to find the rows at fault.
                        for r in &good {
                            job.check()?;
                            let (sql, params) = builder.statement(std::iter::once(&r.1));
                            match run_insert(&*conn, job, &sql, params).await {
                                Ok(()) => {
                                    exec(&*conn, "RELEASE SAVEPOINT dbclient_import").await?;
                                    exec(&*conn, "SAVEPOINT dbclient_import").await?;
                                    summary.rows += 1;
                                }
                                Err(e) if e.kind == ErrorKind::Connection || job.is_cancelled() => {
                                    return Err(if job.is_cancelled() {
                                        job::cancelled()
                                    } else {
                                        e
                                    });
                                }
                                Err(e) => {
                                    exec(&*conn, "ROLLBACK TO SAVEPOINT dbclient_import").await?;
                                    if req.on_error == OnError::Rollback {
                                        return Err(row_error(r.0, &e.message)
                                            .with_detail(e.detail.clone().unwrap_or_default()));
                                    }
                                    failed.push((r.0, r.2, e.message.clone()));
                                }
                            }
                        }
                        exec(&*conn, "RELEASE SAVEPOINT dbclient_import").await?;
                    }
                }
            }
            if !failed.is_empty() {
                failed.sort_by_key(|f| f.0);
                let w = match errors.as_mut() {
                    Some(w) => w,
                    None => errors.insert(ErrorFile::create(&error_path, &req.source_columns)?),
                };
                for (line, row, msg) in &failed {
                    w.write(*line, row, msg)?;
                }
                summary.skipped += failed.len() as u64;
            }
            let bytes = counter.load(Ordering::Relaxed);
            let (rows, skipped) = (summary.rows, summary.skipped);
            job.update(false, |p| {
                p.rows = rows;
                p.errors = skipped;
                p.bytes = bytes;
            });
        }
        Ok(())
    }
    .await;
    drop(rx);
    let _ = reader.await;
    if let Some(w) = errors.take() {
        w.finish()?;
        summary.files.push(error_path.display().to_string());
        summary.notes.push(tr!(
            TRANSFER_SKIPPED_FAILED_IMPORT_WERE_SKIPPED_REASONS,
            skipped = job::count(summary.skipped),
            error_path = error_path.display()
        ));
    }
    match outcome {
        Ok(()) => {
            job.check()?;
            Ok(summary)
        }
        Err(e) => {
            if summary.skipped > 0 {
                let _ = std::fs::remove_file(&error_path);
            }
            Err(e)
        }
    }
}

fn row_error(line: u64, msg: &str) -> DbError {
    DbError::query(tr!(TRANSFER_ROW_LINE_FAILED_IMPORT_MSG, line, msg))
        .with_hint(trs!(TRANSFER_EVERYTHING_WAS_ROLLED_BACK_TABLE))
}

/// Runs one INSERT; cancelling the job stops it on the server.
async fn run_insert(
    conn: &dyn RelationalConnection,
    job: &Job,
    sql: &str,
    params: Vec<Param>,
) -> DbResult<()> {
    let run = conn.exec_params(sql, params);
    tokio::pin!(run);
    tokio::select! {
        r = &mut run => r.map(|_| ()),
        _ = job.cancelled() => {
            let _ = conn.cancel().await;
            let _ = (&mut run).await;
            Err(job::cancelled())
        }
    }
}

pub fn default_error_path(file: &Path) -> PathBuf {
    let stem = file
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("import");
    file.with_file_name(format!("{stem}.errors.csv"))
}

/// INSERT text of a batch for a dialect, with the upsert clause.
struct InsertSql {
    dialect: DbKind,
    head: String,
    tail: String,
    width: usize,
}

impl InsertSql {
    fn new(dialect: DbKind, table: &str, targets: &[Target], key: &[String]) -> Self {
        let cols: Vec<String> = targets
            .iter()
            .map(|t| sqlgen::quote(dialect, &t.col.name))
            .collect();
        let overriding = if dialect == DbKind::Postgres && targets.iter().any(|t| t.identity_always)
        {
            " OVERRIDING SYSTEM VALUE"
        } else {
            ""
        };
        let head = format!(
            "INSERT INTO {table} ({}){overriding} VALUES ",
            cols.join(", ")
        );
        let mut tail = String::new();
        if !key.is_empty() {
            let rest: Vec<&Target> = targets
                .iter()
                .filter(|t| !key.contains(&t.col.name))
                .collect();
            let keys: Vec<String> = key.iter().map(|k| sqlgen::quote(dialect, k)).collect();
            match dialect {
                DbKind::Mysql => {
                    let sets: Vec<String> = if rest.is_empty() {
                        vec![format!("{0} = {0}", keys[0])]
                    } else {
                        rest.iter()
                            .map(|t| {
                                let c = sqlgen::quote(dialect, &t.col.name);
                                format!("{c} = VALUES({c})")
                            })
                            .collect()
                    };
                    tail = format!(" ON DUPLICATE KEY UPDATE {}", sets.join(", "));
                }
                _ => {
                    let excluded = if dialect == DbKind::Postgres {
                        "EXCLUDED"
                    } else {
                        "excluded"
                    };
                    if rest.is_empty() {
                        tail = format!(" ON CONFLICT ({}) DO NOTHING", keys.join(", "));
                    } else {
                        let sets: Vec<String> = rest
                            .iter()
                            .map(|t| {
                                let c = sqlgen::quote(dialect, &t.col.name);
                                format!("{c} = {excluded}.{c}")
                            })
                            .collect();
                        tail = format!(
                            " ON CONFLICT ({}) DO UPDATE SET {}",
                            keys.join(", "),
                            sets.join(", ")
                        );
                    }
                }
            }
        }
        Self {
            dialect,
            head,
            tail,
            width: targets.len(),
        }
    }

    fn statement<'a>(&self, rows: impl Iterator<Item = &'a Vec<Param>>) -> (String, Vec<Param>) {
        let mut sql = self.head.clone();
        let mut params = Vec::new();
        let mut n = 0usize;
        for (i, row) in rows.enumerate() {
            if i > 0 {
                sql.push_str(", ");
            }
            sql.push('(');
            for j in 0..self.width {
                if j > 0 {
                    sql.push_str(", ");
                }
                n += 1;
                if self.dialect == DbKind::Postgres {
                    sql.push('$');
                    sql.push_str(&n.to_string());
                } else {
                    sql.push('?');
                }
            }
            sql.push(')');
            params.extend(row.iter().cloned());
        }
        sql.push_str(&self.tail);
        (sql, params)
    }
}

/// Parameters of one row for the target columns.
fn params_of(
    dialect: DbKind,
    targets: &[Target],
    row: &SourceRow,
    null_text: Option<&str>,
    dates: DateFormat,
) -> Vec<Param> {
    targets
        .iter()
        .map(|t| {
            let v = row.values.get(t.source).cloned().flatten();
            match v {
                None => Param::Null,
                Some(s) if null_text == Some(s.as_str()) => Param::Null,
                Some(s) => param_for(dialect, &t.col, s, dates),
            }
        })
        .collect()
}

/// The text of a field as a parameter for `col`: booleans and dates in a form the database
/// takes, binary from `0x…` hex, the rest as the table editor binds it.
pub fn param_for(dialect: DbKind, col: &EditColumn, s: String, dates: DateFormat) -> Param {
    match col.editor {
        EditorKind::Bool => match parse_bool(s.trim()) {
            Some(b) => match dialect {
                DbKind::Postgres => Param::Text(if b { "true" } else { "false" }.into()),
                _ => Param::Int(b as i64),
            },
            None => edit::assign_param(dialect, col, &s).0,
        },
        EditorKind::Date | EditorKind::DateTime | EditorKind::DateTimeTz => {
            match parse_datetime(s.trim(), dates) {
                Some(Parsed::Date(d)) => Param::Text(d),
                Some(Parsed::DateTime(d)) => {
                    if col.editor == EditorKind::Date {
                        // A date column given "2024-01-02 00:00:00" (Excel): keep the date.
                        Param::Text(d.split(' ').next().unwrap_or(&d).to_owned())
                    } else {
                        Param::Text(d)
                    }
                }
                None => Param::Text(s),
            }
        }
        EditorKind::Time => Param::Text(parse_time(s.trim()).unwrap_or(s)),
        EditorKind::Binary => {
            let t = s.trim();
            let hex = t
                .strip_prefix("0x")
                .or_else(|| t.strip_prefix("\\x"))
                .or_else(|| t.strip_prefix("0X"));
            match hex.and_then(edit::decode_hex) {
                Some(b) => Param::Bytes(b),
                None => Param::Bytes(s.into_bytes()),
            }
        }
        EditorKind::Bit if dialect == DbKind::Mysql => {
            let t = s.trim();
            let binary = t
                .strip_prefix("b'")
                .and_then(|r| r.strip_suffix('\''))
                .or_else(|| {
                    (t.len() > 1 && t.starts_with('0') && t.bytes().all(|b| b == b'0' || b == b'1'))
                        .then_some(t)
                });
            let v = match binary {
                Some(bits) => u64::from_str_radix(bits, 2).ok(),
                None => t.parse::<u64>().ok(),
            };
            v.map(Param::UInt).unwrap_or(Param::Text(s))
        }
        _ => edit::assign_param(dialect, col, &s).0,
    }
}

/// Rows that failed, with the reason: a CSV file (UTF-8 with BOM, so Excel shows Chinese).
struct ErrorFile {
    w: CsvWriter<BufWriter<File>>,
    path: PathBuf,
    width: usize,
}

impl ErrorFile {
    fn create(path: &Path, names: &[String]) -> DbResult<Self> {
        let f = File::create(path).map_err(|e| {
            DbError::query(tr!(
                TRANSFER_CANT_CREATE_ERROR_FILE_PATH,
                path = path.display(),
                e
            ))
        })?;
        let opts = CsvOptions {
            bom: true,
            ..CsvOptions::default()
        };
        let mut w =
            CsvWriter::new(BufWriter::new(f), opts).map_err(|e| DbError::query(e.to_string()))?;
        let mut cols: Vec<XColumn> = names
            .iter()
            .map(|n| XColumn::new(DbKind::Sqlite, n.clone(), "TEXT"))
            .collect();
        cols.push(XColumn::new(DbKind::Sqlite, trs!(TRANSFER_LINE), "INTEGER"));
        cols.push(XColumn::new(DbKind::Sqlite, trs!(TRANSFER_ERROR), "TEXT"));
        w.write_header(&cols)
            .map_err(|e| DbError::query(e.to_string()))?;
        Ok(Self {
            w,
            path: path.to_owned(),
            width: names.len(),
        })
    }

    fn write(&mut self, line: u64, row: &SourceRow, msg: &str) -> DbResult<()> {
        let mut values: Vec<XValue> = (0..self.width)
            .map(|i| match row.values.get(i).cloned().flatten() {
                Some(s) => XValue::Text(s),
                None => XValue::Null,
            })
            .collect();
        values.push(XValue::Int(line as i64));
        values.push(XValue::Text(msg.to_owned()));
        self.w.write_row(&values).map_err(|e| {
            DbError::query(tr!(
                TRANSFER_COULDNT_WRITE_ERROR_FILE_PATH,
                path = self.path.display(),
                e
            ))
        })
    }

    fn finish(self) -> DbResult<()> {
        let path = self.path.clone();
        self.w.into_inner().flush().map_err(|e| {
            DbError::query(tr!(
                TRANSFER_COULDNT_WRITE_ERROR_FILE_PATH,
                path = path.display(),
                e
            ))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target(name: &str, editor: EditorKind) -> Target {
        Target {
            source: 0,
            col: EditColumn {
                name: name.into(),
                type_name: String::new(),
                editor,
                nullable: true,
                default: None,
                auto: false,
                key: false,
                read_only: None,
                values: None,
                bind: Default::default(),
                generated: false,
                identity_always: false,
            },
            identity_always: false,
        }
    }

    #[test]
    fn insert_and_upsert_sql() {
        let t = vec![
            target("id", EditorKind::Integer),
            target("name", EditorKind::Text),
        ];
        let rows = [
            vec![Param::Int(1), Param::Null],
            vec![Param::Int(2), Param::Text("x".into())],
        ];
        let pg = InsertSql::new(DbKind::Postgres, "\"t\"", &t, &["id".into()]);
        let (sql, params) = pg.statement(rows.iter());
        assert_eq!(
            sql,
            "INSERT INTO \"t\" (\"id\", \"name\") VALUES ($1, $2), ($3, $4) ON CONFLICT (\"id\") DO UPDATE SET \"name\" = EXCLUDED.\"name\""
        );
        assert_eq!(params.len(), 4);
        let my = InsertSql::new(DbKind::Mysql, "`t`", &t, &["id".into()]);
        assert_eq!(
            my.statement(rows.iter().take(1)).0,
            "INSERT INTO `t` (`id`, `name`) VALUES (?, ?) ON DUPLICATE KEY UPDATE `name` = VALUES(`name`)"
        );
        let lite = InsertSql::new(DbKind::Sqlite, "\"t\"", &t[..1], &["id".into()]);
        assert_eq!(
            lite.statement(rows.iter().take(1)).0,
            "INSERT INTO \"t\" (\"id\") VALUES (?) ON CONFLICT (\"id\") DO NOTHING"
        );
        let plain = InsertSql::new(DbKind::Sqlite, "\"t\"", &t, &[]);
        assert_eq!(
            plain.statement(rows.iter().take(1)).0,
            "INSERT INTO \"t\" (\"id\", \"name\") VALUES (?, ?)"
        );
    }

    #[test]
    fn field_conversion() {
        let b = target("b", EditorKind::Bool).col;
        assert_eq!(
            param_for(DbKind::Postgres, &b, "是".into(), DateFormat::Auto),
            Param::Text("true".into())
        );
        assert_eq!(
            param_for(DbKind::Mysql, &b, "FALSE".into(), DateFormat::Auto),
            Param::Int(0)
        );
        let d = target("d", EditorKind::Date).col;
        assert_eq!(
            param_for(DbKind::Mysql, &d, "2024/1/2".into(), DateFormat::Auto),
            Param::Text("2024-01-02".into())
        );
        assert_eq!(
            param_for(DbKind::Mysql, &d, "02/01/2024".into(), DateFormat::Dmy),
            Param::Text("2024-01-02".into())
        );
        let bin = target("x", EditorKind::Binary).col;
        assert_eq!(
            param_for(DbKind::Sqlite, &bin, "0x00ff".into(), DateFormat::Auto),
            Param::Bytes(vec![0, 255])
        );
        let mut bit = target("x", EditorKind::Bit).col;
        bit.bind = edit::Bind::Bit;
        assert_eq!(
            param_for(DbKind::Mysql, &bit, "10".into(), DateFormat::Auto),
            Param::UInt(10)
        );
        assert_eq!(
            param_for(DbKind::Mysql, &bit, "0101".into(), DateFormat::Auto),
            Param::UInt(5)
        );
    }

    #[test]
    fn create_table_sql() {
        let t = NewTable {
            columns: vec![
                NewColumn {
                    name: "id".into(),
                    type_name: "bigint".into(),
                },
                NewColumn {
                    name: "名字".into(),
                    type_name: "text".into(),
                },
            ],
            primary_key: vec!["id".into()],
        };
        assert_eq!(
            create_sql(DbKind::Postgres, "\"public\".\"t\"", &t).unwrap(),
            "CREATE TABLE \"public\".\"t\" (\n  \"id\" bigint,\n  \"名字\" text,\n  PRIMARY KEY (\"id\")\n)"
        );
        let bad = NewTable {
            columns: vec![NewColumn {
                name: "a".into(),
                type_name: "int; DROP TABLE x".into(),
            }],
            primary_key: vec![],
        };
        assert!(create_sql(DbKind::Postgres, "t", &bad).is_err());
    }
}
