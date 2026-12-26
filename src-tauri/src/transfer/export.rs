//! Exports of relational data: a query's whole result, a table (whole or as the tab filters
//! and sorts it) or several tables, to CSV / TSV / Excel / JSON / JSON Lines / SQL INSERT.
//!
//! Rows stream from the driver ([`RelationalConnection::stream_rows`]) through a bounded
//! channel to a writer on a blocking thread: the database is read only as fast as the file
//! is written, so memory stays flat for any number of rows. A cancelled or failed export
//! deletes what it had written.

use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;

use super::csv::{CsvOptions, CsvWriter};
use super::job::{self, Job, Summary};
use super::json::{JsonOptions, JsonStyle, JsonWriter};
use super::sqlgen::{self, InsertWriter, SqlOptions};
use super::value::{from_raw, XColumn, XValue};
use super::xlsx::XlsxWriter;
use crate::drivers::{
    leading_keyword, where_clause, DbKind, RelationalConnection, SortSpec, TableRef,
};
use crate::error::{DbError, DbResult};
use crate::platform::names::Distinct;
use crate::value::RowBatch;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Format {
    Csv,
    Tsv,
    Xlsx,
    Json,
    Jsonl,
    Sql,
}

impl Format {
    pub fn extension(self) -> &'static str {
        match self {
            Format::Csv => "csv",
            Format::Tsv => "tsv",
            Format::Xlsx => "xlsx",
            Format::Json => "json",
            Format::Jsonl => "jsonl",
            Format::Sql => "sql",
        }
    }
}

/// What to export from a relational connection.
#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum Source {
    /// A query tab's result, all of it: the statement is run again on a connection of its own.
    Query { sql: String },
    /// A table, whole or with the tab's filter and sort.
    #[serde(rename_all = "camelCase")]
    Table {
        table: TableRef,
        #[serde(default)]
        filter: Option<String>,
        #[serde(default)]
        sort: Option<SortSpec>,
    },
    /// Several tables (sidebar): one file each in a folder, one sheet each (Excel) or one SQL
    /// file.
    Tables { tables: Vec<TableRef> },
}

/// Export settings shared with the Mongo exports.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Output {
    pub format: Format,
    /// The file; for several tables in CSV / TSV / JSON a folder.
    pub path: String,
    #[serde(default)]
    pub csv: Option<CsvOptions>,
    #[serde(default)]
    pub json: Option<JsonOptions>,
    #[serde(default)]
    pub sql: Option<SqlOptions>,
}

/// A query that may be run again for an export: one statement that only reads.
pub fn check_rerunnable(dialect: DbKind, sql: &str) -> DbResult<()> {
    let statements = super::splitter::split(sql, dialect.into());
    if statements.len() != 1 {
        return Err(DbError::query(trs!(TRANSFER_EXPORT_CAN_RERUN_ONLY_ONE))
            .with_hint(trs!(TRANSFER_SELECT_ONLY_SELECT_EXPORT_THEN)));
    }
    let kw = leading_keyword(&statements[0]);
    let reads = matches!(
        kw.as_str(),
        "SELECT"
            | "WITH"
            | "VALUES"
            | "TABLE"
            | "SHOW"
            | "EXPLAIN"
            | "DESCRIBE"
            | "DESC"
            | "PRAGMA"
    );
    let text = statements[0].to_ascii_uppercase();
    let writes = kw == "WITH"
        && ["INSERT ", "UPDATE ", "DELETE ", "MERGE "]
            .iter()
            .any(|w| text.contains(w));
    let pragma_set = kw == "PRAGMA" && text.contains('=');
    if !reads || writes || pragma_set || text.contains(" INTO ") && kw == "SELECT" {
        return Err(
            DbError::query(trs!(TRANSFER_STATEMENT_CHANGES_DATA_SO_EXPORT))
                .with_hint(trs!(TRANSFER_ONLY_READ_ONLY_QUERIES_SELECT)),
        );
    }
    Ok(())
}

/// `SELECT * FROM t [WHERE …] [ORDER BY …]`.
pub fn table_query(
    dialect: DbKind,
    table: &TableRef,
    filter: Option<&str>,
    sort: Option<&SortSpec>,
) -> DbResult<String> {
    let mut sql = format!(
        "SELECT * FROM {}{}",
        sqlgen::table_ref(dialect, table),
        where_clause(filter)?
    );
    if let Some(s) = sort {
        let dir = match (dialect, s.descending) {
            (DbKind::Postgres, true) => "DESC NULLS LAST",
            (DbKind::Postgres, false) => "ASC NULLS FIRST",
            (_, true) => "DESC",
            (_, false) => "ASC",
        };
        sql.push_str(&format!(
            " ORDER BY {} {dir}",
            sqlgen::quote(dialect, &s.column)
        ));
    }
    Ok(sql)
}

// ---------------------------------------------------------------------------------------
// Writers
// ---------------------------------------------------------------------------------------

/// Writes the rows of one or more results to a file.
pub trait TableWriter: Send {
    /// A result starts (`name`: table name, sheet name, INSERT target).
    fn begin(&mut self, name: &str, columns: &[XColumn]) -> DbResult<()>;
    fn row(&mut self, row: &[XValue]) -> DbResult<()>;
    fn end(&mut self) -> DbResult<()>;
    /// Closes the file. Returns notes for the summary.
    fn finish(self: Box<Self>) -> DbResult<Vec<String>>;
    /// Text between results (dumps: DDL). Ignored by the other formats.
    fn raw(&mut self, _text: &str) -> DbResult<()> {
        Ok(())
    }
    /// Dumps: the quoted INSERT target of the next result, and whether it needs
    /// `OVERRIDING SYSTEM VALUE`. Ignored by the other formats.
    fn set_target(&mut self, _target: &str, _overriding: bool) {}
}

fn io_err(path: &Path) -> impl Fn(std::io::Error) -> DbError + '_ {
    move |e| DbError::query(tr!(TRANSFER_COULDNT_WRITE_PATH_E, path = path.display(), e))
}

fn create(path: &Path) -> DbResult<BufWriter<File>> {
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        if !dir.is_dir() {
            return Err(DbError::query(tr!(
                TRANSFER_FOLDER_DOESNT_EXIST_DIR,
                dir = dir.display()
            )));
        }
    }
    let f = File::create(path)
        .map_err(|e| DbError::query(tr!(TRANSFER_CANT_CREATE_PATH_E, path = path.display(), e)))?;
    Ok(BufWriter::with_capacity(256 * 1024, f))
}

struct CsvOut {
    path: PathBuf,
    w: Option<CsvWriter<BufWriter<File>>>,
    opts: CsvOptions,
}

impl TableWriter for CsvOut {
    fn begin(&mut self, _: &str, columns: &[XColumn]) -> DbResult<()> {
        let mut w =
            CsvWriter::new(create(&self.path)?, self.opts.clone()).map_err(io_err(&self.path))?;
        if self.opts.header {
            w.write_header(columns).map_err(io_err(&self.path))?;
        }
        self.w = Some(w);
        Ok(())
    }
    fn row(&mut self, row: &[XValue]) -> DbResult<()> {
        let path = &self.path;
        self.w
            .as_mut()
            .map_or(Ok(()), |w| w.write_row(row).map_err(io_err(path)))
    }
    fn end(&mut self) -> DbResult<()> {
        if let Some(w) = self.w.take() {
            w.into_inner().flush().map_err(io_err(&self.path))?;
        }
        Ok(())
    }
    fn finish(mut self: Box<Self>) -> DbResult<Vec<String>> {
        self.end()?;
        Ok(Vec::new())
    }
}

struct JsonOut {
    path: PathBuf,
    w: Option<JsonWriter<BufWriter<File>>>,
    opts: JsonOptions,
}

impl TableWriter for JsonOut {
    fn begin(&mut self, _: &str, columns: &[XColumn]) -> DbResult<()> {
        let mut w = JsonWriter::new(create(&self.path)?, self.opts.clone(), columns);
        w.begin().map_err(io_err(&self.path))?;
        self.w = Some(w);
        Ok(())
    }
    fn row(&mut self, row: &[XValue]) -> DbResult<()> {
        let path = &self.path;
        self.w
            .as_mut()
            .map_or(Ok(()), |w| w.write_row(row).map_err(io_err(path)))
    }
    fn end(&mut self) -> DbResult<()> {
        if let Some(w) = self.w.take() {
            w.finish()
                .map_err(io_err(&self.path))?
                .flush()
                .map_err(io_err(&self.path))?;
        }
        Ok(())
    }
    fn finish(mut self: Box<Self>) -> DbResult<Vec<String>> {
        self.end()?;
        Ok(Vec::new())
    }
}

/// SQL INSERT statements (optionally after CREATE TABLE), all results in one file.
struct SqlOut {
    path: PathBuf,
    source: DbKind,
    opts: SqlOptions,
    /// The file between results.
    file: Option<BufWriter<File>>,
    insert: Option<InsertWriter<BufWriter<File>>>,
    /// Several tables: each keeps its own name.
    multi: bool,
}

impl SqlOut {
    fn new(
        path: &Path,
        source: DbKind,
        opts: SqlOptions,
        multi: bool,
        what: &str,
    ) -> DbResult<Self> {
        let mut file = create(path)?;
        writeln!(
            file,
            "{}",
            tr!(
                TRANSFER_WHAT_EXPORTED_DB_CLIENT_TIME,
                what = crate::sql_comment::inline(what),
                time = now_text(),
                dialect = dialect_name(opts.dialect)
            )
        )
        .map_err(io_err(path))?;
        if let Some(sql) = crate::plain_strings::head(opts.dialect) {
            writeln!(file, "{sql};").map_err(io_err(path))?;
        }
        Ok(Self {
            path: path.to_owned(),
            source,
            opts,
            file: Some(file),
            insert: None,
            multi,
        })
    }
}

impl TableWriter for SqlOut {
    fn begin(&mut self, name: &str, columns: &[XColumn]) -> DbResult<()> {
        let mut file = self
            .file
            .take()
            .ok_or_else(|| DbError::internal(trs!(TRANSFER_SQL_FILE_CLOSED)))?;
        let target = if !self.multi && !self.opts.table.trim().is_empty() {
            self.opts.table.trim()
        } else {
            name
        };
        let table = sqlgen::quote(self.opts.dialect, target);
        if self.opts.create_table {
            let ddl = sqlgen::create_table(self.opts.dialect, self.source, &table, columns);
            writeln!(file, "{ddl}").map_err(io_err(&self.path))?;
        }
        self.insert = Some(InsertWriter::new(
            file,
            self.opts.dialect,
            &table,
            columns,
            self.opts.rows_per_insert,
        ));
        Ok(())
    }
    fn row(&mut self, row: &[XValue]) -> DbResult<()> {
        let path = &self.path;
        self.insert
            .as_mut()
            .map_or(Ok(()), |w| w.write_row(row).map_err(io_err(path)))
    }
    fn end(&mut self) -> DbResult<()> {
        if let Some(w) = self.insert.take() {
            let mut file = w.finish().map_err(io_err(&self.path))?;
            writeln!(file).map_err(io_err(&self.path))?;
            self.file = Some(file);
        }
        Ok(())
    }
    fn finish(mut self: Box<Self>) -> DbResult<Vec<String>> {
        self.end()?;
        if let Some(mut f) = self.file.take() {
            f.flush().map_err(io_err(&self.path))?;
        }
        Ok(Vec::new())
    }
}

struct XlsxOut(XlsxWriter);

impl TableWriter for XlsxOut {
    fn begin(&mut self, name: &str, columns: &[XColumn]) -> DbResult<()> {
        self.0.start_table(name, columns)
    }
    fn row(&mut self, row: &[XValue]) -> DbResult<()> {
        self.0.write_row(row)
    }
    fn end(&mut self) -> DbResult<()> {
        Ok(())
    }
    fn finish(self: Box<Self>) -> DbResult<Vec<String>> {
        let truncated = self.0.truncated_cells;
        let big = self.0.big_numbers_as_text;
        let sheets = self.0.finish()?;
        let mut notes = Vec::new();
        if big > 0 {
            notes.push(tr!(TRANSFER_BIG_EXCEL_WOULD_LOSE_PRECISION, big = job::count(big)));
        }
        if truncated > 0 {
            notes.push(tr!(
                TRANSFER_TRUNCATED,
                truncated = job::count(truncated)
            ));
        }
        if sheets.len() > 1 {
            notes.push(tr!(
                TRANSFER_SHEETS_COUNT_SHEETS,
                sheets_count = sheets.len(),
                sheets = sheets.join(trs!(TRANSFER_LIST_SEP))
            ));
        }
        Ok(notes)
    }
}

/// A writer for one file of `format`.
pub fn writer_for(
    out: &Output,
    path: &Path,
    source: DbKind,
    multi: bool,
    what: &str,
) -> DbResult<Box<dyn TableWriter>> {
    Ok(match out.format {
        Format::Csv => Box::new(CsvOut {
            path: path.to_owned(),
            w: None,
            opts: out.csv.clone().unwrap_or_default(),
        }),
        Format::Tsv => {
            let mut opts = out.csv.clone().unwrap_or_else(CsvOptions::tsv);
            opts.delimiter = '\t';
            Box::new(CsvOut {
                path: path.to_owned(),
                w: None,
                opts,
            })
        }
        Format::Json | Format::Jsonl => {
            let mut opts = out.json.clone().unwrap_or_default();
            opts.style = if out.format == Format::Jsonl {
                JsonStyle::Lines
            } else {
                JsonStyle::Array
            };
            Box::new(JsonOut {
                path: path.to_owned(),
                w: None,
                opts,
            })
        }
        Format::Sql => {
            let mut opts = out.sql.clone().unwrap_or_default();
            if !matches!(
                opts.dialect,
                DbKind::Postgres | DbKind::Mysql | DbKind::Sqlite
            ) {
                opts.dialect = source;
            }
            Box::new(SqlOut::new(path, source, opts, multi, what)?)
        }
        Format::Xlsx => Box::new(XlsxOut(XlsxWriter::new(path)?)),
    })
}

pub fn dialect_name(k: DbKind) -> &'static str {
    match k {
        DbKind::Postgres => "PostgreSQL",
        DbKind::Mysql => "MySQL",
        DbKind::Sqlite => "SQLite",
        DbKind::Mongodb => "MongoDB",
        DbKind::Redis => "Redis",
    }
}

/// Now, for file headers (UTC, RFC 3339).
pub fn now_text() -> String {
    mongodb::bson::DateTime::now()
        .try_to_rfc3339_string()
        .unwrap_or_default()
}

// ---------------------------------------------------------------------------------------
// Running an export
// ---------------------------------------------------------------------------------------

/// Streams `sql` into `writer` as a result named `name`. Returns the writer (to finish or
/// to go on with the next table) and the rows written. `job`'s `rows` counts up from
/// `base_rows`.
pub async fn stream_into(
    conn: Arc<dyn RelationalConnection>,
    dialect: DbKind,
    sql: &str,
    name: &str,
    writer: Box<dyn TableWriter>,
    job: &Arc<Job>,
    base_rows: u64,
) -> (Option<Box<dyn TableWriter>>, DbResult<u64>) {
    let (tx, mut rx) = mpsc::channel::<RowBatch>(4);
    let name = name.to_owned();
    let j = job.clone();
    let writing = crate::i18n::spawn_blocking(move || {
        let mut writer = writer;
        let mut write = || -> DbResult<u64> {
            let mut columns: Vec<XColumn> = Vec::new();
            let mut n = 0u64;
            let mut row: Vec<XValue> = Vec::new();
            let mut began = false;
            while let Some(batch) = rx.blocking_recv() {
                j.check()?;
                match batch {
                    RowBatch::Columns(metas) => {
                        columns = metas
                            .iter()
                            .map(|m| XColumn::new(dialect, m.name.clone(), m.type_name.clone()))
                            .collect();
                        writer.begin(&name, &columns)?;
                        began = true;
                    }
                    RowBatch::Rows(rows) => {
                        for raw in rows {
                            row.clear();
                            row.extend(
                                raw.into_iter()
                                    .zip(&columns)
                                    .map(|(v, c)| from_raw(c.xtype, v)),
                            );
                            writer.row(&row)?;
                            n += 1;
                        }
                        j.update(false, |p| p.rows = base_rows + n);
                    }
                }
            }
            if began {
                writer.end()?;
            }
            Ok(n)
        };
        let r = write();
        (writer, r)
    });
    let produce = conn.stream_rows(sql, tx);
    tokio::pin!(produce);
    let produced = tokio::select! {
        r = &mut produce => r,
        _ = job.cancelled() => {
            let _ = conn.cancel().await;
            (&mut produce).await
        }
    };
    let (writer, written) = match writing.await {
        Ok((w, r)) => (Some(w), r),
        Err(e) => (
            None,
            Err(DbError::internal(tr!(
                TRANSFER_FILE_WRITING_THREAD_FAILED_E,
                e
            ))),
        ),
    };
    if job.is_cancelled() {
        return (writer, Err(job::cancelled()));
    }
    let result = match (produced, written) {
        (Err(e), _) | (Ok(_), Err(e)) => Err(e),
        (Ok(_), Ok(n)) => Ok(n),
    };
    (writer, result)
}

/// Exports `source` of a relational connection (a connection of the export's own).
pub async fn run(
    conn: Arc<dyn RelationalConnection>,
    dialect: DbKind,
    source: &Source,
    out: &Output,
    job: &Arc<Job>,
) -> DbResult<Summary> {
    let started = Instant::now();
    let path = PathBuf::from(&out.path);
    let mut created: Vec<PathBuf> = Vec::new();
    let r = run_inner(conn, dialect, source, out, job, &path, &mut created).await;
    match r {
        Ok(mut summary) => {
            summary.elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
            summary.files = created.iter().map(|p| p.display().to_string()).collect();
            Ok(summary)
        }
        Err(e) => {
            // Never leave half a file behind.
            for p in &created {
                let _ = std::fs::remove_file(p);
            }
            Err(e)
        }
    }
}

async fn run_inner(
    conn: Arc<dyn RelationalConnection>,
    dialect: DbKind,
    source: &Source,
    out: &Output,
    job: &Arc<Job>,
    path: &Path,
    created: &mut Vec<PathBuf>,
) -> DbResult<Summary> {
    let mut summary = Summary::default();
    match source {
        Source::Query { sql } => {
            check_rerunnable(dialect, sql)?;
            job.update(true, |p| {
                p.stage = trs!(TRANSFER_RUNNING_QUERY).into();
                p.items_total = 1;
            });
            created.push(path.to_owned());
            let w = writer_for(
                out,
                path,
                dialect,
                false,
                &tr!(TRANSFER_QUERY_SQL, sql = job::excerpt(sql, 200)),
            )?;
            let name = if out.sql.as_ref().is_some_and(|o| !o.table.trim().is_empty()) {
                out.sql
                    .as_ref()
                    .map(|o| o.table.trim().to_owned())
                    .unwrap_or_default()
            } else {
                "exported".to_owned()
            };
            let (w, n) = stream_into(conn, dialect, sql, &name, w, job, 0).await;
            summary.rows = n?;
            summary.notes = w.map(|w| w.finish()).transpose()?.unwrap_or_default();
        }
        Source::Table {
            table,
            filter,
            sort,
        } => {
            let sql = table_query(dialect, table, filter.as_deref(), sort.as_ref())?;
            let total = conn.count_rows(table, filter.as_deref()).await.ok();
            job.update(true, |p| {
                p.stage = tr!(TRANSFER_EXPORTING_NAME, name = table.name);
                p.total_rows = total;
                p.items_total = 1;
            });
            created.push(path.to_owned());
            let w = writer_for(
                out,
                path,
                dialect,
                false,
                &tr!(TRANSFER_TABLE_LABEL, name = table.name),
            )?;
            let (w, n) = stream_into(conn, dialect, &sql, &table.name, w, job, 0).await;
            summary.rows = n?;
            summary.notes = w.map(|w| w.finish()).transpose()?.unwrap_or_default();
        }
        Source::Tables { tables } => {
            let one_file = matches!(out.format, Format::Xlsx | Format::Sql);
            if !one_file && !path.is_dir() {
                return Err(DbError::query(tr!(
                    TRANSFER_FOLDER_DOESNT_EXIST_PATH,
                    path = path.display()
                )));
            }
            job.update(true, |p| p.items_total = tables.len() as u32);
            let mut shared: Option<Box<dyn TableWriter>> = None;
            if one_file {
                created.push(path.to_owned());
                shared = Some(writer_for(
                    out,
                    path,
                    dialect,
                    true,
                    &tr!(TRANSFER_TABLES_COUNT_TABLES, tables_count = tables.len()),
                )?);
            }
            let mut total = 0u64;
            // `Foo` and `foo`, `a/b` and `a:b` are one file name: the second gets ` (2)`.
            let mut names = Distinct::default();
            for (i, table) in tables.iter().enumerate() {
                job.check()?;
                job.update(true, |p| {
                    p.stage = tr!(TRANSFER_EXPORTING_NAME, name = table.name);
                    p.items_done = i as u32;
                });
                let sql = table_query(dialect, table, None, None)?;
                let w = match shared.take() {
                    Some(w) => w,
                    None => {
                        let ext = format!(".{}", out.format.extension());
                        let file = path.join(names.name(&safe_file_name(&table.name), &ext));
                        created.push(file.clone());
                        writer_for(
                            out,
                            &file,
                            dialect,
                            false,
                            &tr!(TRANSFER_TABLE_LABEL, name = table.name),
                        )?
                    }
                };
                let (w, n) =
                    stream_into(conn.clone(), dialect, &sql, &table.name, w, job, total).await;
                total += n?;
                let w =
                    w.ok_or_else(|| DbError::internal(trs!(TRANSFER_FILE_WRITING_THREAD_FAILED)))?;
                if one_file {
                    shared = Some(w);
                } else {
                    summary.notes.extend(w.finish()?);
                }
            }
            if let Some(w) = shared {
                summary.notes.extend(w.finish()?);
            }
            summary.rows = total;
            job.update(true, |p| p.items_done = tables.len() as u32);
        }
    }
    job.update(true, |p| p.rows = summary.rows);
    Ok(summary)
}

/// A table name as a file name (no path separators or characters Finder dislikes).
pub fn safe_file_name(name: &str) -> String {
    let s: String = name
        .chars()
        .map(|c| {
            if matches!(c, '/' | '\\' | ':' | '\0') || c.is_control() {
                '_'
            } else {
                c
            }
        })
        .collect();
    let s = s.trim_start_matches('.').to_owned();
    if s.is_empty() {
        "table".into()
    } else {
        crate::platform::names::for_system(s)
    }
}
