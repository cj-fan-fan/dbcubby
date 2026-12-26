//! Database dumps to a `.sql` file: structure, data or both, of chosen tables or of a whole
//! database / schema. The file runs back with "执行 SQL 文件" (or the database's own client).
//!
//! - MySQL: `SHOW CREATE TABLE / VIEW / PROCEDURE / FUNCTION / TRIGGER` (definers left out),
//!   data with `FOREIGN_KEY_CHECKS = 0`, timestamps in UTC.
//! - SQLite: the statements stored in `sqlite_master`, in one transaction.
//! - PostgreSQL: generated here from the catalogs — enums, sequences, tables (types,
//!   defaults, identity, generated columns, primary / unique / check constraints), data,
//!   sequence values, indexes (`pg_get_indexdef`), foreign keys (after the data, so the
//!   load order does not matter), views (`pg_get_viewdef`), functions and procedures
//!   (`pg_get_functiondef`), triggers (after the data, so they do not fire while loading)
//!   and comments.
//!
//! What is not covered is listed in the file's header. A dump is not a replacement for
//! `pg_dump` / `mysqldump`.

use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use serde::{Deserialize, Serialize};

use super::splitter::Dialect;
use super::export::{dialect_name, now_text, stream_into, TableWriter};
use super::job::{Job, Summary};
use super::sqlgen::{self, quote, string_literal, InsertWriter};
use super::value::{XColumn, XValue};
use crate::plain_strings;
use crate::sql_comment::{block, definition, inline, routine};
use crate::drivers::{DbKind, RelationalConnection, TableRef};
use crate::error::{DbError, DbResult};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Content {
    Structure,
    Data,
    #[default]
    Both,
}

impl Content {
    fn structure(self) -> bool {
        self != Content::Data
    }
    fn data(self) -> bool {
        self != Content::Structure
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DumpRequest {
    pub database: String,
    /// PostgreSQL schema (default `public`).
    #[serde(default)]
    pub schema: Option<String>,
    /// Only these tables; `None` = the whole database / schema (views, routines too).
    #[serde(default)]
    pub tables: Option<Vec<String>>,
    #[serde(default)]
    pub content: Content,
    pub path: String,
    /// `DROP TABLE IF EXISTS` before each `CREATE TABLE`.
    #[serde(default)]
    pub drop_existing: bool,
    #[serde(default = "default_rows")]
    pub rows_per_insert: usize,
}

fn default_rows() -> usize {
    100
}

/// The dump file: DDL written directly, data through [`InsertWriter`].
struct DumpWriter {
    path: PathBuf,
    dialect: DbKind,
    per: usize,
    file: Option<BufWriter<File>>,
    insert: Option<InsertWriter<BufWriter<File>>>,
    /// Next table's INSERT target (quoted) and whether it needs OVERRIDING SYSTEM VALUE.
    target: String,
    overriding: bool,
}

impl DumpWriter {
    fn io(&self, e: std::io::Error) -> DbError {
        DbError::query(tr!(
            TRANSFER_COULDNT_WRITE_PATH_E,
            path = self.path.display(),
            e
        ))
    }
}

impl TableWriter for DumpWriter {
    fn begin(&mut self, _: &str, columns: &[XColumn]) -> DbResult<()> {
        let file = self
            .file
            .take()
            .ok_or_else(|| DbError::internal(trs!(TRANSFER_DUMP_FILE_CLOSED)))?;
        let mut w = InsertWriter::new(file, self.dialect, &self.target, columns, self.per);
        if self.overriding {
            w = w.overriding_system_value();
        }
        self.insert = Some(w);
        Ok(())
    }
    fn row(&mut self, row: &[XValue]) -> DbResult<()> {
        match self.insert.as_mut() {
            Some(w) => w
                .write_row(row)
                .map_err(|e| DbError::query(tr!(TRANSFER_COULDNT_WRITE_DUMP_FILE_E, e))),
            None => Ok(()),
        }
    }
    fn end(&mut self) -> DbResult<()> {
        if let Some(w) = self.insert.take() {
            let f = w.finish().map_err(|e| self.io(e))?;
            self.file = Some(f);
        }
        Ok(())
    }
    fn finish(mut self: Box<Self>) -> DbResult<Vec<String>> {
        self.end()?;
        if let Some(mut f) = self.file.take() {
            f.flush().map_err(|e| self.io(e))?;
        }
        Ok(Vec::new())
    }
    fn set_target(&mut self, target: &str, overriding: bool) {
        self.target = target.to_owned();
        self.overriding = overriding;
    }
    fn raw(&mut self, text: &str) -> DbResult<()> {
        self.end()?;
        let r = match self.file.as_mut() {
            Some(f) => f.write_all(text.as_bytes()),
            None => return Err(DbError::internal(trs!(TRANSFER_DUMP_FILE_CLOSED))),
        };
        r.map_err(|e| self.io(e))
    }
}

/// Rows of a catalog query as text (`None` = NULL).
pub(crate) async fn query(
    conn: &dyn RelationalConnection,
    sql: &str,
) -> DbResult<Vec<Vec<Option<String>>>> {
    conn.text_rows(sql).await
}

pub(crate) fn get(row: &[Option<String>], i: usize) -> String {
    row.get(i).cloned().flatten().unwrap_or_default()
}

/// One table to dump.
struct Table {
    name: String,
    /// Columns that take values (generated ones left out), quoted for the SELECT.
    insert_columns: Vec<String>,
    overriding: bool,
}

/// Runs a dump on a connection of its own. Refused when a selected table wouldn't be in it.
pub async fn run(
    conn: Arc<dyn RelationalConnection>,
    dialect: DbKind,
    req: &DumpRequest,
    job: &Arc<Job>,
) -> DbResult<Summary> {
    run_with(conn, dialect, req, job, None).await
}

/// [`run`] for a scheduled export: goes on without selected tables that are gone, as it always
/// did, and its notes say which.
pub async fn run_scheduled(
    conn: Arc<dyn RelationalConnection>,
    dialect: DbKind,
    req: &DumpRequest,
    job: &Arc<Job>,
) -> DbResult<Summary> {
    let mut gone = Vec::new();
    let mut s = run_with(conn, dialect, req, job, Some(&mut gone)).await?;
    if !gone.is_empty() {
        s.notes.push(tr!(
            TRANSFER_SELECTED_TABLES_LEFT_OUT,
            tables = gone.join(trs!(TRANSFER_LIST_SEP))
        ));
    }
    Ok(s)
}

async fn run_with(
    conn: Arc<dyn RelationalConnection>,
    dialect: DbKind,
    req: &DumpRequest,
    job: &Arc<Job>,
    gone: Option<&mut Vec<String>>,
) -> DbResult<Summary> {
    let started = Instant::now();
    let path = PathBuf::from(&req.path);
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        if !dir.is_dir() {
            return Err(DbError::query(tr!(
                TRANSFER_FOLDER_DOESNT_EXIST_DIR,
                dir = dir.display()
            )));
        }
    }
    let file = File::create(&path)
        .map_err(|e| DbError::query(tr!(TRANSFER_CANT_CREATE_PATH_E, path = path.display(), e)))?;
    let w = DumpWriter {
        path: path.clone(),
        dialect,
        per: req.rows_per_insert.clamp(1, 10_000),
        file: Some(BufWriter::with_capacity(256 * 1024, file)),
        insert: None,
        target: String::new(),
        overriding: false,
    };
    job.update(true, |p| p.stage = trs!(TRANSFER_READING_STRUCTURE).into());
    let r = match dialect {
        DbKind::Mysql => mysql(conn, req, job, w, gone).await,
        DbKind::Postgres => {
            // Behind a transaction pool: all of it in one read-only transaction, so the
            // search_path set below reaches every query and no other client.
            let pooled = conn.transaction_pooled();
            if pooled {
                conn.execute("BEGIN READ ONLY", 0).await?;
            }
            let r = async {
                let back = plain_strings::read(&*conn, dialect).await?;
                let r = postgres(conn.clone(), req, job, w, gone).await;
                back.end(&*conn).await;
                r
            }
            .await;
            if pooled {
                let _ = conn.execute("ROLLBACK", 0).await;
            }
            r
        }
        DbKind::Sqlite => sqlite(conn, req, job, w, gone).await,
        _ => Err(DbError::unsupported(trs!(
            TRANSFER_KIND_DATABASE_CANT_DUMPED
        ))),
    };
    match r {
        Ok(mut s) => {
            s.elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
            s.files = vec![path.display().to_string()];
            Ok(s)
        }
        Err(e) => {
            let _ = std::fs::remove_file(&path);
            Err(e)
        }
    }
}

fn header(
    dialect: DbKind,
    version: &str,
    what: &str,
    req: &DumpRequest,
    tables: usize,
    missing: &[String],
    notes: &[String],
) -> String {
    let content = match req.content {
        Content::Structure => trs!(TRANSFER_STRUCTURE_ONLY),
        Content::Data => trs!(TRANSFER_DATA_ONLY),
        Content::Both => trs!(TRANSFER_STRUCTURE_DATA),
    };
    let tool = match dialect {
        DbKind::Postgres => "pg_dump",
        DbKind::Mysql => "mysqldump",
        _ => "sqlite3 .dump",
    };
    let mut h = tr!(
        TRANSFER_DB_CLIENT_DATABASE_DUMP_SOURCE,
        dialect = dialect_name(dialect),
        version = inline(version),
        what = inline(what),
        time = now_text(),
        content,
        tables,
        tool
    );
    if !missing.is_empty() {
        h.push_str(trs!(TRANSFER_THESE_OBJECTS_WERENT_EXPORTED));
        for m in missing {
            h.push_str(&block(&format!("  - {}", inline(m))));
            h.push('\n');
        }
    }
    for n in notes {
        h.push_str(n);
    }
    h.push('\n');
    h
}

/// `CREATE TABLE` as the database gave it; an error when it isn't that statement alone.
fn table_definition(d: DbKind, name: &str, sql: &str) -> DbResult<String> {
    match definition(sql, Dialect::from(d)) {
        Some(create) => Ok(format!("{create}\n\n")),
        None => Err(DbError::query(tr!(TRANSFER_TABLE_DEFINITION_UNSAFE, name = inline(name)))),
    }
}

/// An object whose definition isn't one statement where the file is loaded: in a comment, and in
/// `left` for the note.
fn left_out(left: &mut Vec<String>, kind: &str, name: &str, sql: &str) -> String {
    left.push(inline(name));
    tr!(TRANSFER_DEFINITION_LEFT_OUT, kind, name = inline(name), definition = block(sql))
}

fn left_out_note(left: &[String]) -> Option<String> {
    (!left.is_empty()).then(|| tr!(TRANSFER_DEFINITIONS_LEFT_OUT_NOTE, names = left.join(trs!(TRANSFER_LIST_SEP))))
}

/// Streams a table's rows into the dump.
async fn dump_data(
    conn: &Arc<dyn RelationalConnection>,
    dialect: DbKind,
    select: String,
    table: &Table,
    mut w: Box<dyn TableWriter>,
    job: &Arc<Job>,
    total: &mut u64,
) -> DbResult<Box<dyn TableWriter>> {
    if table.insert_columns.is_empty() {
        return Ok(w);
    }
    w.raw(&tr!(TRANSFER_DATA_NAME, name = inline(&table.name)))?;
    let (w, n) = stream_into(conn.clone(), dialect, &select, &table.name, w, job, *total).await;
    *total += n?;
    let mut w = w.ok_or_else(|| DbError::internal(trs!(TRANSFER_FILE_WRITING_THREAD_FAILED)))?;
    w.raw("\n")?;
    Ok(w)
}

/// Orders tables so that referenced ones come first (data-only dumps load in that order).
/// Cycles keep their original order.
fn fk_order(names: &[String], edges: &[(String, String)]) -> Vec<String> {
    // Catalogs list foreign keys in no particular order; sorted, the dump is the same each time.
    let mut sorted = edges.to_vec();
    sorted.sort();
    let edges = &sorted[..];
    let mut out: Vec<String> = Vec::new();
    let mut visiting = std::collections::HashSet::new();
    fn visit(
        n: &str,
        names: &[String],
        edges: &[(String, String)],
        out: &mut Vec<String>,
        visiting: &mut std::collections::HashSet<String>,
    ) {
        if out.iter().any(|o| o == n) || !visiting.insert(n.to_owned()) {
            return;
        }
        for (from, to) in edges {
            if from == n && to != n && names.contains(to) {
                visit(to, names, edges, out, visiting);
            }
        }
        if !out.iter().any(|o| o == n) {
            out.push(n.to_owned());
        }
    }
    for n in names {
        visit(n, names, edges, &mut out, &mut visiting);
    }
    out
}

/// The tables to export of `all` there are. A selected one that isn't among them: an error, or
/// listed in `gone` when there is one.
fn selected(
    req: &DumpRequest,
    all: Vec<String>,
    gone: Option<&mut Vec<String>>,
) -> DbResult<Vec<String>> {
    let Some(only) = &req.tables else {
        return Ok(all);
    };
    let missing: Vec<String> = only.iter().filter(|t| !all.contains(t)).cloned().collect();
    if !missing.is_empty() {
        match gone {
            Some(gone) => gone.extend(missing),
            None => {
                return Err(DbError::query(tr!(
                    TRANSFER_SELECTED_TABLES_NOT_FOUND,
                    tables = missing.join(trs!(TRANSFER_LIST_SEP))
                )))
            }
        }
    }
    Ok(all.into_iter().filter(|t| only.contains(t)).collect())
}

/// Takes the partitions out of the selected tables (`all`: those to export, without partitions):
/// their rows are exported with the table at the top of their family, so that one has to be
/// selected too.
async fn pg_without_partitions(
    conn: &dyn RelationalConnection,
    req: &DumpRequest,
    s: &str,
    schema: &str,
    all: &[String],
) -> DbResult<DumpRequest> {
    let mut req = req.clone();
    let Some(only) = &mut req.tables else {
        return Ok(req);
    };
    if only.iter().all(|t| all.contains(t)) {
        return Ok(req);
    }
    let tops = query(
        conn,
        &format!(
            "WITH RECURSIVE up (part, above) AS (\
               SELECT c.relname, i.inhparent FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
                 JOIN pg_inherits i ON i.inhrelid = c.oid WHERE n.nspname = {s} AND c.relispartition \
               UNION \
               SELECT up.part, i.inhparent FROM up JOIN pg_class c ON c.oid = up.above AND c.relispartition \
                 JOIN pg_inherits i ON i.inhrelid = c.oid) \
             SELECT up.part, n.nspname, c.relname FROM up JOIN pg_class c ON c.oid = up.above AND NOT c.relispartition \
               JOIN pg_namespace n ON n.oid = c.relnamespace"
        ),
    )
    .await?;
    let (mut alone, mut parents) = (Vec::new(), Vec::new());
    for r in tops.iter().filter(|r| only.contains(&get(r, 0))) {
        let here = get(r, 1) == schema;
        if here && only.contains(&get(r, 2)) {
            continue;
        }
        alone.push(get(r, 0));
        let top = if here {
            get(r, 2)
        } else {
            format!("{}.{}", get(r, 1), get(r, 2))
        };
        if !parents.contains(&top) {
            parents.push(top);
        }
    }
    if !alone.is_empty() {
        alone.sort();
        parents.sort();
        let sep = trs!(TRANSFER_LIST_SEP);
        return Err(DbError::query(tr!(
            TRANSFER_SELECTED_PARTITIONS,
            tables = alone.join(sep),
            parents = parents.join(sep)
        )));
    }
    only.retain(|t| all.contains(t) || !tops.iter().any(|r| &get(r, 0) == t));
    Ok(req)
}

// ---------------------------------------------------------------------------------------
// MySQL
// ---------------------------------------------------------------------------------------

/// `CREATE DEFINER=`root`@`%` PROCEDURE` → `CREATE PROCEDURE`: the definer may not exist
/// where the dump is loaded.
pub fn strip_definer(sql: &str) -> String {
    let Some(i) = sql.find("DEFINER=") else {
        return sql.to_owned();
    };
    let rest = &sql[i + "DEFINER=".len()..];
    let mut j = 0;
    let b = rest.as_bytes();
    // user@host, each part `quoted`, 'quoted' or bare.
    for part in 0..2 {
        if j < b.len() && (b[j] == b'`' || b[j] == b'\'') {
            let q = b[j];
            j += 1;
            while j < b.len() && b[j] != q {
                j += 1;
            }
            j += 1;
        } else {
            while j < b.len() && !matches!(b[j], b'@' | b' ') {
                j += 1;
            }
        }
        if part == 0 && j < b.len() && b[j] == b'@' {
            j += 1;
        } else {
            break;
        }
    }
    while j < b.len() && b[j] == b' ' {
        j += 1;
    }
    format!("{}{}", &sql[..i], &rest[j.min(rest.len())..])
}

async fn mysql(
    conn: Arc<dyn RelationalConnection>,
    req: &DumpRequest,
    job: &Arc<Job>,
    w: DumpWriter,
    gone: Option<&mut Vec<String>>,
) -> DbResult<Summary> {
    let d = DbKind::Mysql;
    let db = &req.database;
    let lit = |s: &str| string_literal(d, s);
    // Timestamps as UTC both ways, like mysqldump.
    query(&*conn, "SET time_zone = '+00:00'").await?;
    // SHOW CREATE VIEW leaves names of the default database unqualified, so the dump loads
    // into a database of another name.
    query(&*conn, &format!("USE {}", quote(d, db))).await?;
    let version = query(&*conn, "SELECT VERSION()")
        .await?
        .first()
        .map(|r| get(r, 0))
        .unwrap_or_default();
    let objects = query(
        &*conn,
        &format!("SELECT TABLE_NAME, TABLE_TYPE FROM information_schema.TABLES WHERE TABLE_SCHEMA = {} ORDER BY TABLE_NAME", lit(db)),
    )
    .await?;
    let o = my_objects(&objects);
    let views = o.views.clone();
    // A selected sequence, or object of a type not known here: refused with its own reason (a
    // scheduled export goes on without it, and says why).
    let (mut picked_sequences, mut picked_unknown) = (Vec::new(), Vec::new());
    let only: Option<Vec<String>> = req.tables.as_ref().map(|only| {
        only.iter()
            .filter(|t| {
                if o.sequences.contains(t) {
                    picked_sequences.push((*t).clone());
                } else if let Some((name, ty)) = o.unknown.iter().find(|(n, _)| n == *t) {
                    picked_unknown.push(tr!(TRANSFER_NAME_WITH_TYPE, name, ty));
                } else {
                    return true;
                }
                false
            })
            .cloned()
            .collect()
    });
    let scheduled = gone.is_some();
    if !scheduled && !picked_sequences.is_empty() {
        return Err(DbError::query(tr!(TRANSFER_SELECTED_SEQUENCES, names = picked_sequences.join(trs!(TRANSFER_LIST_SEP)))));
    }
    if !scheduled && !picked_unknown.is_empty() {
        return Err(DbError::query(tr!(TRANSFER_SELECTED_UNKNOWN_TYPES, names = picked_unknown.join(trs!(TRANSFER_LIST_SEP)))));
    }
    let names = selected(&DumpRequest { tables: only, ..req.clone() }, o.tables.clone(), gone)?;
    let whole = req.tables.is_none();
    let fks = query(
        &*conn,
        &format!(
            "SELECT DISTINCT TABLE_NAME, REFERENCED_TABLE_NAME FROM information_schema.KEY_COLUMN_USAGE \
             WHERE TABLE_SCHEMA = {0} AND REFERENCED_TABLE_SCHEMA = {0} AND REFERENCED_TABLE_NAME IS NOT NULL",
            lit(db)
        ),
    )
    .await?;
    let edges: Vec<(String, String)> = fks.iter().map(|r| (get(r, 0), get(r, 1))).collect();
    let names = fk_order(&names, &edges);
    let cols = query(
        &*conn,
        &format!(
            "SELECT TABLE_NAME, COLUMN_NAME, EXTRA FROM information_schema.COLUMNS WHERE TABLE_SCHEMA = {} ORDER BY TABLE_NAME, ORDINAL_POSITION",
            lit(db)
        ),
    )
    .await?;
    let tables: Vec<Table> = names
        .iter()
        .map(|t| Table {
            name: t.clone(),
            insert_columns: cols
                .iter()
                .filter(|r| &get(r, 0) == t)
                .filter(|r| {
                    let extra = get(r, 2).to_ascii_uppercase();
                    !(extra.contains("VIRTUAL GENERATED")
                        || extra.contains("STORED GENERATED")
                        || extra.contains("PERSISTENT GENERATED"))
                })
                .map(|r| quote(d, &get(r, 1)))
                .collect(),
            overriding: false,
        })
        .collect();
    let routines = if whole && req.content.structure() {
        query(&*conn, &format!("SELECT ROUTINE_NAME, ROUTINE_TYPE FROM information_schema.ROUTINES WHERE ROUTINE_SCHEMA = {} ORDER BY ROUTINE_NAME", lit(db))).await?
    } else {
        Vec::new()
    };
    let triggers = if req.content.structure() {
        query(&*conn, &format!("SELECT TRIGGER_NAME, EVENT_OBJECT_TABLE FROM information_schema.TRIGGERS WHERE TRIGGER_SCHEMA = {} ORDER BY TRIGGER_NAME", lit(db))).await?
    } else {
        Vec::new()
    };
    let events = query(
        &*conn,
        &format!(
            "SELECT count(*) FROM information_schema.EVENTS WHERE EVENT_SCHEMA = {}",
            lit(db)
        ),
    )
    .await
    .ok()
    .and_then(|r| r.first().map(|r| get(r, 0)))
    .unwrap_or_default();
    let mut missing = Vec::new();
    if whole && events != "0" && !events.is_empty() {
        missing.push(tr!(TRANSFER_EVENTS_EVENTS_EVENT, events));
    }
    // MariaDB: what isn't in the file, each for the header's list and for the notes.
    let left_alone = mariadb_left_out(&*conn, req, db, &o, &names, &picked_sequences, &picked_unknown).await;
    missing.extend(left_alone.iter().map(|(h, _)| h.clone()));
    missing.push(trs!(TRANSFER_USERS_PRIVILEGES_GRANT_DEFINERS_DEFINER).into());
    if !whole && !views.is_empty() {
        missing.push(trs!(TRANSFER_VIEWS_PROCEDURES_FUNCTIONS_ONLY_SOME).into());
    }
    // A system-versioned table's rows as a query without FOR SYSTEM_TIME reads them: the current
    // ones.
    let versioned: Vec<String> = if req.content.data() { o.versioned.iter().filter(|t| names.contains(t)).cloned().collect() } else { Vec::new() };
    let versioned = (!versioned.is_empty()).then(|| {
        let (n, tables) = (versioned.len().to_string(), first_names(&versioned, true));
        (
            tr!(TRANSFER_VERSIONED_CURRENT_ROWS_HEADER, n = inline(&n), tables = inline(&tables)),
            tr!(TRANSFER_VERSIONED_CURRENT_ROWS, n, tables),
        )
    });

    let mut w: Box<dyn TableWriter> = Box::new(w);
    w.raw(&header(
        d,
        &version,
        &tr!(TRANSFER_DATABASE_DB, db),
        req,
        tables.len(),
        &missing,
        &versioned.iter().map(|(h, _)| h.clone()).collect::<Vec<_>>(),
    ))?;
    w.raw("/*!40101 SET NAMES utf8mb4 */;\nSET time_zone = '+00:00';\nSET FOREIGN_KEY_CHECKS = 0;\nSET UNIQUE_CHECKS = 0;\nSET SQL_MODE = 'NO_AUTO_VALUE_ON_ZERO';\n\n")?;
    job.update(true, |p| p.items_total = tables.len() as u32);
    let mut total = 0u64;
    for (i, t) in tables.iter().enumerate() {
        job.check()?;
        job.update(true, |p| {
            p.stage = tr!(TRANSFER_DUMPING_NAME, name = t.name);
            p.items_done = i as u32;
        });
        let qname = quote(d, &t.name);
        if req.content.structure() {
            let rows = query(
                &*conn,
                &format!("SHOW CREATE TABLE {}.{qname}", quote(d, db)),
            )
            .await?;
            let ddl = rows.first().map(|r| get(r, 1)).unwrap_or_default();
            let mut text = tr!(TRANSFER_TABLE_NAME, name = inline(&t.name));
            if req.drop_existing {
                text.push_str(&format!("DROP TABLE IF EXISTS {qname};\n"));
            }
            text.push_str(&table_definition(d, &t.name, &ddl)?);
            w.raw(&text)?;
        }
        if req.content.data() {
            let select = format!(
                "SELECT {} FROM {}.{qname}",
                t.insert_columns.join(", "),
                quote(d, db)
            );
            w.set_target(&qname, false);
            w = dump_data(&conn, d, select, t, w, job, &mut total).await?;
        }
    }
    let mut left = Vec::new();
    if whole && req.content.structure() {
        // Functions and procedures before the views, as in mysqldump's files: a view that calls
        // a function can't be created before it, and a function's body isn't checked when it's
        // created.
        for r in &routines {
            let (name, kind) = (get(r, 0), get(r, 1));
            let rows = query(
                &*conn,
                &format!("SHOW CREATE {kind} {}.{}", quote(d, db), quote(d, &name)),
            )
            .await?;
            let Some(body) = rows.first().and_then(|r| r.get(2).cloned().flatten()) else {
                w.raw(&tr!(
                    TRANSFER_NO_PERMISSION_READ_DEFINITION_KIND,
                    kind = if kind == "PROCEDURE" {
                        trs!(TRANSFER_PROCEDURE_WORD)
                    } else {
                        trs!(TRANSFER_FUNCTION_WORD)
                    },
                    name = inline(&name)
                ))?;
                continue;
            };
            let word = if kind == "PROCEDURE" {
                trs!(TRANSFER_PROCEDURE)
            } else {
                trs!(TRANSFER_FUNCTION)
            };
            let mode = rows.first().map(|r| get(r, 1)).unwrap_or_default();
            let body = strip_definer(&body);
            let Some(create) = routine(&body, &mode) else {
                w.raw(&left_out(&mut left, word, &name, &body))?;
                continue;
            };
            let mut text = tr!(TRANSFER_KIND_NAME, kind = word, name = inline(&name));
            if req.drop_existing {
                text.push_str(&format!("DROP {kind} IF EXISTS {};\n", quote(d, &name)));
            }
            text.push_str(&format!("{create}\n\n"));
            w.raw(&text)?;
        }
        for v in order_views(&views, &conn, d, db).await? {
            let sql = strip_definer(&v.1);
            let Some(create) = definition(&sql, Dialect::Mysql) else {
                w.raw(&left_out(&mut left, trs!(TRANSFER_VIEW), &v.0, &sql))?;
                continue;
            };
            let mut text = tr!(TRANSFER_VIEW_COMMENT_LINE, view = inline(&v.0));
            if req.drop_existing {
                text.push_str(&format!("DROP VIEW IF EXISTS {};\n", quote(d, &v.0)));
            }
            text.push_str(&format!("{create}\n\n"));
            w.raw(&text)?;
        }
    }
    for r in &triggers {
        let (name, table) = (get(r, 0), get(r, 1));
        if !names.contains(&table) {
            continue;
        }
        let rows = query(
            &*conn,
            &format!("SHOW CREATE TRIGGER {}.{}", quote(d, db), quote(d, &name)),
        )
        .await?;
        let first = rows.first().map_or(&[][..], |r| r.as_slice());
        let body = strip_definer(&get(first, 2));
        let text = match routine(&body, &get(first, 1)) {
            Some(create) => tr!(TRANSFER_TRIGGER_NAME_DEFINITION, name = inline(&name), create),
            None => left_out(&mut left, trs!(TRANSFER_TRIGGER), &name, &body),
        };
        w.raw(&text)?;
    }
    w.raw("SET FOREIGN_KEY_CHECKS = 1;\nSET UNIQUE_CHECKS = 1;\n")?;
    let mut notes = w.finish()?;
    notes.extend(left_out_note(&left));
    notes.extend(versioned.map(|(_, n)| n));
    notes.extend(left_alone.into_iter().map(|(_, n)| n));
    job.update(true, |p| p.items_done = tables.len() as u32);
    Ok(Summary {
        rows: total,
        notes,
        ..Default::default()
    })
}

/// What `information_schema.TABLES` lists in a MySQL / MariaDB database, by `TABLE_TYPE`.
#[derive(Debug, Default, PartialEq)]
struct MyObjects {
    /// To export: `BASE TABLE`, and MariaDB's `SYSTEM VERSIONED`.
    tables: Vec<String>,
    /// MariaDB's system-versioned tables (in `tables` too): a plain SELECT reads their current
    /// rows, not the history.
    versioned: Vec<String>,
    views: Vec<String>,
    /// MariaDB's sequences: not exported (a table's default names one with its database).
    sequences: Vec<String>,
    /// Of a type not known here, with the type: not exported, and said.
    unknown: Vec<(String, String)>,
}

fn my_objects(rows: &[Vec<Option<String>>]) -> MyObjects {
    let mut o = MyObjects::default();
    for r in rows {
        let (name, ty) = (get(r, 0), get(r, 1));
        match ty.as_str() {
            "BASE TABLE" => o.tables.push(name),
            "SYSTEM VERSIONED" => {
                o.versioned.push(name.clone());
                o.tables.push(name);
            }
            "VIEW" => o.views.push(name),
            "SEQUENCE" => o.sequences.push(name),
            // information_schema's own: never exported, as before.
            "SYSTEM VIEW" => {}
            _ => o.unknown.push((name, ty)),
        }
    }
    o
}

/// The most names a line of the header or a note lists.
const NAMES_LISTED: usize = 5;

/// The first [`NAMES_LISTED`] of `names`, then how many more (`tables`: counted as tables).
fn first_names(names: &[String], tables: bool) -> String {
    let mut listed = names.iter().take(NAMES_LISTED).cloned().collect::<Vec<_>>().join(trs!(TRANSFER_LIST_SEP));
    if names.len() > NAMES_LISTED {
        let more = (names.len() - NAMES_LISTED).to_string();
        listed = if tables { tr!(TRANSFER_NAMES_AND_MORE, names = listed, more) } else { tr!(TRANSFER_NAMES_AND_MORE_ITEMS, names = listed, more) };
    }
    listed
}

/// MariaDB objects the file doesn't have, each as the header's line of what wasn't exported and
/// as the export's note: the sequences (a whole database's; else those the defaults of the tables
/// exported use, and which tables need them to load), objects of a type not known here, and
/// what a scheduled export's selection had of these. Nothing on a database without them.
async fn mariadb_left_out(
    conn: &dyn RelationalConnection,
    req: &DumpRequest,
    db: &str,
    o: &MyObjects,
    names: &[String],
    picked_sequences: &[String],
    picked_unknown: &[String],
) -> Vec<(String, String)> {
    let whole = req.tables.is_none();
    let both = |t: String| (t.clone(), t);
    let mut out: Vec<(String, String)> = unknown_said(o).into_iter().filter(|_| whole).collect();
    if !o.sequences.is_empty() && (whole || !names.is_empty()) {
        // Which tables need them is only asked when it matters; not knowing it fails nothing.
        let users = if whole && !req.content.structure() { Some(Vec::new()) } else { sequence_users(conn, db, &o.sequences).await };
        let users = users.map(|u| u.into_iter().filter(|(t, _)| names.contains(t)).collect::<Vec<_>>());
        if whole || users.is_none() {
            let (n, listed) = (o.sequences.len().to_string(), first_names(&o.sequences, false));
            out.push((tr!(TRANSFER_SEQUENCES_NOT_EXPORTED, n, names = &listed), tr!(TRANSFER_SEQUENCES_NOT_EXPORTED_NOTE, names = listed)));
        }
        match users {
            None if req.content.structure() => out.push(both(tr!(TRANSFER_TABLES_MAY_NEED_SEQUENCES, db))),
            Some(users) if !users.is_empty() => {
                let tables: Vec<String> = users.iter().map(|(t, _)| t.clone()).collect();
                let mut used: Vec<String> = Vec::new();
                for s in users.iter().flat_map(|(_, s)| s) {
                    if !used.contains(s) {
                        used.push(s.clone());
                    }
                }
                let (n, tables, sequences) = (used.len().to_string(), first_names(&tables, true), first_names(&used, false));
                out.push(both(if req.content.structure() {
                    tr!(TRANSFER_TABLES_NEED_SEQUENCES, tables, n, sequences, db)
                } else {
                    tr!(TRANSFER_TABLES_USE_SEQUENCES, tables, n, sequences)
                }));
            }
            _ => {}
        }
    }
    if !picked_sequences.is_empty() {
        out.push(both(tr!(TRANSFER_SELECTED_SEQUENCES_LEFT_OUT, names = picked_sequences.join(trs!(TRANSFER_LIST_SEP)))));
    }
    if !picked_unknown.is_empty() {
        out.push(both(tr!(TRANSFER_SELECTED_UNKNOWN_TYPES_LEFT_OUT, names = picked_unknown.join(trs!(TRANSFER_LIST_SEP)))));
    }
    out
}

/// The objects of a type not known here, as the header's line and the note; `None`: there are
/// none.
fn unknown_said(o: &MyObjects) -> Option<(String, String)> {
    if o.unknown.is_empty() {
        return None;
    }
    let all: Vec<String> = o.unknown.iter().map(|(name, ty)| tr!(TRANSFER_NAME_WITH_TYPE, name, ty)).collect();
    let (n, names) = (all.len().to_string(), first_names(&all, false));
    Some((tr!(TRANSFER_UNKNOWN_TYPES_NOT_EXPORTED, n, names = &names), tr!(TRANSFER_UNKNOWN_TYPES_NOT_EXPORTED_NOTE, names)))
}

/// MariaDB: the tables of `db` whose column defaults take values of one of its `sequences`
/// (`nextval`, `lastval`, `setval`: the server writes the sequence's name with its database), each
/// with those it uses as `db.sequence`; `None` when the catalog couldn't be read.
async fn sequence_users(conn: &dyn RelationalConnection, db: &str, sequences: &[String]) -> Option<Vec<(String, Vec<String>)>> {
    let d = DbKind::Mysql;
    let rows = query(
        conn,
        &format!(
            "SELECT TABLE_NAME, COLUMN_DEFAULT FROM information_schema.COLUMNS WHERE TABLE_SCHEMA = {} AND COLUMN_DEFAULT LIKE '%val(%' ORDER BY TABLE_NAME, ORDINAL_POSITION",
            string_literal(d, db)
        ),
    )
    .await
    .ok()?;
    // (Written with double quotes when the server's sql_mode has ANSI_QUOTES.)
    let ansi = |s: &str| format!("\"{}\"", s.replace('"', "\"\""));
    let mut out: Vec<(String, Vec<String>)> = Vec::new();
    for r in &rows {
        let (table, default) = (get(r, 0), get(r, 1));
        for s in sequences {
            let named = [format!("{}.{}", quote(d, db), quote(d, s)), format!("{}.{}", ansi(db), ansi(s))];
            if !named.iter().any(|n| default.contains(n.as_str())) {
                continue;
            }
            let s = format!("{db}.{s}");
            match out.last_mut() {
                Some((t, used)) if *t == table => {
                    if !used.contains(&s) {
                        used.push(s);
                    }
                }
                _ => out.push((table.clone(), vec![s])),
            }
        }
    }
    Some(out)
}

/// Views with their `CREATE VIEW` text, those used by others first.
async fn order_views(
    views: &[String],
    conn: &Arc<dyn RelationalConnection>,
    d: DbKind,
    db: &str,
) -> DbResult<Vec<(String, String)>> {
    let mut defs = Vec::new();
    for v in views {
        let rows = query(
            &**conn,
            &format!("SHOW CREATE VIEW {}.{}", quote(d, db), quote(d, v)),
        )
        .await?;
        defs.push((
            v.clone(),
            rows.first().map(|r| get(r, 1)).unwrap_or_default(),
        ));
    }
    let edges: Vec<(String, String)> = defs
        .iter()
        .flat_map(|(v, def)| {
            views
                .iter()
                .filter(|o| *o != v && def.contains(&quote(d, o)))
                .map(|o| (v.clone(), o.clone()))
                .collect::<Vec<_>>()
        })
        .collect();
    let order = fk_order(views, &edges);
    Ok(order
        .into_iter()
        .filter_map(|v| defs.iter().find(|(n, _)| *n == v).cloned())
        .collect())
}

// ---------------------------------------------------------------------------------------
// SQLite
// ---------------------------------------------------------------------------------------

async fn sqlite(
    conn: Arc<dyn RelationalConnection>,
    req: &DumpRequest,
    job: &Arc<Job>,
    w: DumpWriter,
    gone: Option<&mut Vec<String>>,
) -> DbResult<Summary> {
    let d = DbKind::Sqlite;
    let db = if req.database.is_empty() {
        "main".to_owned()
    } else {
        req.database.clone()
    };
    let qdb = quote(d, &db);
    let version = query(&*conn, "SELECT sqlite_version()")
        .await?
        .first()
        .map(|r| get(r, 0))
        .unwrap_or_default();
    let objects = query(&*conn, &format!("SELECT type, name, tbl_name, sql FROM {qdb}.sqlite_master WHERE sql IS NOT NULL ORDER BY rowid")).await?;
    let virtuals: Vec<String> = objects
        .iter()
        .filter(|r| {
            get(r, 0) == "table"
                && get(r, 3)
                    .trim_start()
                    .to_ascii_uppercase()
                    .starts_with("CREATE VIRTUAL TABLE")
        })
        .map(|r| get(r, 1))
        .collect();
    let is_shadow = |n: &str| virtuals.iter().any(|v| n.starts_with(&format!("{v}_")));
    let all: Vec<String> = objects
        .iter()
        .filter(|r| get(r, 0) == "table")
        .map(|r| get(r, 1))
        .filter(|n| !n.starts_with("sqlite_") && !virtuals.contains(n) && !is_shadow(n))
        .collect();
    let names = selected(req, all, gone)?;
    let whole = req.tables.is_none();
    let mut tables = Vec::new();
    for n in &names {
        let cols = query(
            &*conn,
            &format!(
                "SELECT name, hidden FROM pragma_table_xinfo({}, {})",
                string_literal(d, n),
                string_literal(d, &db)
            ),
        )
        .await?;
        tables.push(Table {
            name: n.clone(),
            insert_columns: cols
                .iter()
                .filter(|r| matches!(get(r, 1).as_str(), "0" | "1"))
                .map(|r| quote(d, &get(r, 0)))
                .collect(),
            overriding: false,
        });
    }
    let mut missing = Vec::new();
    if !virtuals.is_empty() {
        missing.push(tr!(
            TRANSFER_VIRTUALS_COUNT_VIRTUAL_TABLES_FTS,
            virtuals_count = virtuals.len(),
            virtuals = virtuals.join(trs!(TRANSFER_LIST_SEP))
        ));
    }

    let mut w: Box<dyn TableWriter> = Box::new(w);
    w.raw(&header(
        d,
        &version,
        &tr!(TRANSFER_DATABASE_DB, db),
        req,
        tables.len(),
        &missing,
        &[],
    ))?;
    w.raw("PRAGMA foreign_keys = OFF;\nBEGIN TRANSACTION;\n\n")?;
    job.update(true, |p| p.items_total = tables.len() as u32);
    let mut total = 0u64;
    let sql_of = |kind: &str, name: &str| {
        objects
            .iter()
            .find(|r| get(r, 0) == kind && get(r, 1) == name)
            .map(|r| get(r, 3))
            .unwrap_or_default()
    };
    for (i, t) in tables.iter().enumerate() {
        job.check()?;
        job.update(true, |p| {
            p.stage = tr!(TRANSFER_DUMPING_NAME, name = t.name);
            p.items_done = i as u32;
        });
        let qname = quote(d, &t.name);
        if req.content.structure() {
            let mut text = tr!(TRANSFER_TABLE_NAME, name = inline(&t.name));
            if req.drop_existing {
                text.push_str(&format!("DROP TABLE IF EXISTS {qname};\n"));
            }
            text.push_str(&table_definition(d, &t.name, &sql_of("table", &t.name))?);
            w.raw(&text)?;
        }
        if req.content.data() {
            let select = format!("SELECT {} FROM {qdb}.{qname}", t.insert_columns.join(", "));
            w.set_target(&qname, false);
            w = dump_data(&conn, d, select, t, w, job, &mut total).await?;
        }
    }
    if req.content.data() {
        let has_seq = objects.iter().any(|r| get(r, 1) == "sqlite_sequence");
        if has_seq {
            let seq = query(
                &*conn,
                &format!("SELECT name, seq FROM {qdb}.sqlite_sequence"),
            )
            .await?;
            let rows: Vec<String> = seq
                .iter()
                .filter(|r| names.contains(&get(r, 0)))
                .map(|r| {
                    format!(
                        "INSERT INTO sqlite_sequence (name, seq) VALUES ({}, {});\n",
                        string_literal(d, &get(r, 0)),
                        // An ordinary table: anybody can write text into it.
                        get(r, 1).parse::<i64>().unwrap_or(0)
                    )
                })
                .collect();
            if !rows.is_empty() {
                let list: Vec<String> = seq
                    .iter()
                    .filter(|r| names.contains(&get(r, 0)))
                    .map(|r| string_literal(d, &get(r, 0)))
                    .collect();
                w.raw(&format!(
                    "DELETE FROM sqlite_sequence WHERE name IN ({});\n{}\n",
                    list.join(", "),
                    rows.concat()
                ))?;
            }
        }
    }
    let mut left = Vec::new();
    if req.content.structure() {
        for r in &objects {
            let (kind, name, table, sql) = (get(r, 0), get(r, 1), get(r, 2), get(r, 3));
            let wanted = match kind.as_str() {
                "index" | "trigger" => names.contains(&table),
                "view" => whole,
                _ => false,
            };
            if wanted {
                let label = match kind.as_str() {
                    "index" => trs!(TRANSFER_INDEX),
                    "trigger" => trs!(TRANSFER_TRIGGER),
                    _ => trs!(TRANSFER_VIEW),
                };
                let text = match definition(&sql, Dialect::Sqlite) {
                    Some(create) => tr!(TRANSFER_LABEL_NAME_SQL, label, name = inline(&name), create),
                    None => left_out(&mut left, label, &name, &sql),
                };
                w.raw(&text)?;
            }
        }
    }
    w.raw("COMMIT;\nPRAGMA foreign_keys = ON;\n")?;
    let mut notes = w.finish()?;
    notes.extend(left_out_note(&left));
    job.update(true, |p| p.items_done = tables.len() as u32);
    Ok(Summary {
        rows: total,
        notes,
        ..Default::default()
    })
}

// ---------------------------------------------------------------------------------------
// PostgreSQL
// ---------------------------------------------------------------------------------------

async fn postgres(
    conn: Arc<dyn RelationalConnection>,
    req: &DumpRequest,
    job: &Arc<Job>,
    w: DumpWriter,
    gone: Option<&mut Vec<String>>,
) -> DbResult<Summary> {
    let d = DbKind::Postgres;
    let schema = req
        .schema
        .clone()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "public".into());
    let s = string_literal(d, &schema);
    // Names in the schema print unqualified from here on (defaults, view and index text).
    query(
        &*conn,
        &format!(
            "SELECT set_config('search_path', quote_ident({s}), {})",
            // Local to the transaction behind a pool (see `dump`).
            conn.transaction_pooled()
        ),
    )
    .await?;
    let version = query(&*conn, "SHOW server_version")
        .await?
        .first()
        .map(|r| get(r, 0))
        .unwrap_or_default();
    let whole = req.tables.is_none();

    let table_rows = query(
        &*conn,
        &format!(
            "SELECT c.oid, c.relname, c.relkind, obj_description(c.oid, 'pg_class') \
             FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
             WHERE n.nspname = {s} AND c.relkind IN ('r', 'p') AND NOT c.relispartition ORDER BY c.relname"
        ),
    )
    .await?;
    let all: Vec<String> = table_rows.iter().map(|r| get(r, 1)).collect();
    let req = &pg_without_partitions(&*conn, req, &s, &schema, &all).await?;
    let names = selected(req, all, gone)?;
    let fk_rows = query(
        &*conn,
        &format!(
            "SELECT c.relname, r.relname FROM pg_constraint k JOIN pg_class c ON c.oid = k.conrelid \
             JOIN pg_class r ON r.oid = k.confrelid JOIN pg_namespace n ON n.oid = c.relnamespace \
             WHERE k.contype = 'f' AND n.nspname = {s}"
        ),
    )
    .await?;
    let edges: Vec<(String, String)> = fk_rows.iter().map(|r| (get(r, 0), get(r, 1))).collect();
    let names = fk_order(&names, &edges);
    let oid_of = |n: &str| {
        table_rows
            .iter()
            .find(|r| get(r, 1) == n)
            .map(|r| get(r, 0))
            .unwrap_or_default()
    };
    let partitioned: Vec<String> = table_rows
        .iter()
        .filter(|r| get(r, 2) == "p" && names.contains(&get(r, 1)))
        .map(|r| get(r, 1))
        .collect();
    // Partitioned tables with foreign tables among their partitions, at any depth: the rows of
    // those live on another server. Exported with the structure they come along as plain rows
    // (the file makes `m` a plain table); a data-only file leaves them out, since loading it
    // back would write them to the other server once more, and a database without those
    // partitions stops at them.
    let mut remote_parts: Vec<(String, Vec<String>)> = Vec::new();
    if !partitioned.is_empty() && req.content.data() {
        let rows = query(
            &*conn,
            &format!(
                "WITH RECURSIVE tree(root, rel) AS ( \
                 SELECT c.oid, c.oid FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
                 WHERE n.nspname = {s} AND c.relkind = 'p' AND NOT c.relispartition \
                 UNION ALL SELECT t.root, i.inhrelid FROM tree t JOIN pg_inherits i ON i.inhparent = t.rel) \
                 SELECT r.relname, ln.nspname, l.relname FROM tree t JOIN pg_class r ON r.oid = t.root \
                 JOIN pg_class l ON l.oid = t.rel JOIN pg_namespace ln ON ln.oid = l.relnamespace \
                 WHERE l.relkind = 'f' ORDER BY 1, 2, 3"
            ),
        )
        .await?;
        for r in rows.iter().filter(|r| partitioned.contains(&get(r, 0))) {
            let part = if get(r, 1) == schema { get(r, 2) } else { format!("{}.{}", get(r, 1), get(r, 2)) };
            match remote_parts.last_mut() {
                Some((t, parts)) if *t == get(r, 0) => parts.push(part),
                _ => remote_parts.push((get(r, 0), vec![part])),
            }
        }
    }
    let data_only = req.content.data() && !req.content.structure();
    // Plain inheritance (INHERITS; partitions aren't): the file makes each table on its own, so
    // a query of a parent no longer sees its children's rows. Said for the tables exported that
    // inherit. A data-only file goes into tables that are there already, inheritance and all.
    let mut inherits: Vec<(String, Vec<String>)> = Vec::new();
    if req.content.structure() {
        let rows = query(
            &*conn,
            &format!(
                "SELECT c.relname, pn.nspname, p.relname FROM pg_inherits i \
                 JOIN pg_class c ON c.oid = i.inhrelid JOIN pg_namespace n ON n.oid = c.relnamespace \
                 JOIN pg_class p ON p.oid = i.inhparent JOIN pg_namespace pn ON pn.oid = p.relnamespace \
                 WHERE n.nspname = {s} AND NOT c.relispartition ORDER BY c.relname, i.inhseqno"
            ),
        )
        .await?;
        for r in rows.iter().filter(|r| names.contains(&get(r, 0))) {
            let parent = if get(r, 1) == schema { get(r, 2) } else { format!("{}.{}", get(r, 1), get(r, 2)) };
            match inherits.last_mut() {
                Some((t, parents)) if *t == get(r, 0) => parents.push(parent),
                _ => inherits.push((get(r, 0), vec![parent])),
            }
        }
    }
    let inherits = inheritance_said(&inherits);
    let (below, children_notes) = if req.content.data() { pg_below(&*conn, &s, &schema, &table_rows, &names).await? } else { Default::default() };
    let remote_notes: Vec<(String, String)> = remote_parts
        .iter()
        .map(|(table, parts)| {
            let (n, parts) = (parts.len().to_string(), parts.join(trs!(TRANSFER_LIST_SEP)));
            if data_only {
                let note = tr!(TRANSFER_FOREIGN_PARTITIONS_LEFT_OUT, table = inline(table), n = inline(&n), parts = inline(&parts));
                (note.clone(), note)
            } else {
                (
                    tr!(TRANSFER_FOREIGN_PARTITIONS_EXPORTED_HEADER, table = inline(table), n = inline(&n), parts = inline(&parts)),
                    tr!(TRANSFER_FOREIGN_PARTITIONS_EXPORTED, table = inline(table), n = inline(&n), parts = inline(&parts)),
                )
            }
        })
        .collect();

    // Uncovered objects, for the header.
    let counts = query(
        &*conn,
        &format!(
            "SELECT \
             (SELECT count(*) FROM pg_extension e JOIN pg_namespace n ON n.oid = e.extnamespace WHERE n.nspname = {s}), \
             (SELECT count(*) FROM pg_type t JOIN pg_namespace n ON n.oid = t.typnamespace WHERE n.nspname = {s} AND t.typtype = 'd'), \
             (SELECT count(*) FROM pg_type t JOIN pg_namespace n ON n.oid = t.typnamespace JOIN pg_class c ON c.oid = t.typrelid WHERE n.nspname = {s} AND t.typtype = 'c' AND c.relkind = 'c'), \
             (SELECT count(*) FROM pg_policy p JOIN pg_class c ON c.oid = p.polrelid JOIN pg_namespace n ON n.oid = c.relnamespace WHERE n.nspname = {s}), \
             (SELECT count(*) FROM pg_rewrite r JOIN pg_class c ON c.oid = r.ev_class JOIN pg_namespace n ON n.oid = c.relnamespace WHERE n.nspname = {s} AND r.rulename <> '_RETURN'), \
             (SELECT count(*) FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace WHERE n.nspname = {s} AND c.relkind = 'f'), \
             (SELECT count(*) FROM pg_proc p JOIN pg_namespace n ON n.oid = p.pronamespace WHERE n.nspname = {s} AND to_jsonb(p) ->> 'prokind' = 'a')"
        ),
    )
    .await?;
    let c = counts.first().cloned().unwrap_or_default();
    let mut missing = Vec::new();
    for (i, label) in [
        trs!(TRANSFER_EXTENSIONS_CREATE_EXTENSION),
        trs!(TRANSFER_DOMAINS_DOMAIN),
        trs!(TRANSFER_COMPOSITE_TYPES),
        trs!(TRANSFER_ROW_LEVEL_SECURITY_POLICIES),
        trs!(TRANSFER_RULES_RULE),
        trs!(TRANSFER_FOREIGN_TABLES),
        trs!(TRANSFER_AGGREGATE_FUNCTIONS),
    ]
    .iter()
    .enumerate()
    {
        let n = get(&c, i);
        if !n.is_empty() && n != "0" {
            missing.push(tr!(TRANSFER_N_LABEL, label, n));
        }
    }
    // A data-only file's partitioned tables with foreign partitions don't have the data of all
    // their partitions: those say so on their own line.
    let whole_tables: Vec<String> = partitioned
        .iter()
        .filter(|p| !data_only || !remote_parts.iter().any(|(t, _)| t == *p))
        .cloned()
        .collect();
    if !whole_tables.is_empty() {
        missing.push(partitioned_said(&whole_tables));
    }
    if data_only {
        missing.extend(remote_notes.iter().map(|(h, _)| h.clone()));
    }
    missing.extend(inherits.iter().map(|(h, _)| h.clone()));
    missing.push(trs!(TRANSFER_PRIVILEGES_GRANT_OWNERS_TABLESPACES_STORAGE).into());
    // Only some tables: views, routines and enum types are a whole schema's, and sequences
    // only the chosen tables' own (below).
    if !whole {
        missing.push(trs!(TRANSFER_LEFT_OUT_WITH_SOME_TABLES).into());
    }

    // Tables whose rows this account reads through row-level security policies: not all of
    // them, perhaps. (A table's owner isn't held to them unless they are forced, nor is a
    // superuser or an account with BYPASSRLS.)
    let limited: Vec<String> = if req.content.data() {
        query(
            &*conn,
            &format!(
                "SELECT c.relname FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
                 WHERE n.nspname = {s} AND c.relkind IN ('r', 'p') AND NOT c.relispartition AND row_security_active(c.oid) ORDER BY c.relname"
            ),
        )
        .await?
        .iter()
        .map(|r| get(r, 0))
        .filter(|n| names.contains(n))
        .map(|n| inline(&n))
        .collect()
    } else {
        Vec::new()
    };
    let limited = (!limited.is_empty()).then(|| limited.join(trs!(TRANSFER_LIST_SEP)));

    let mut w: Box<dyn TableWriter> = Box::new(w);
    w.raw(&header(
        d,
        &version,
        &tr!(
            TRANSFER_DATABASE_DATABASE_SCHEMA_SCHEMA,
            database = req.database,
            schema
        ),
        req,
        names.len(),
        &missing,
        &limited
            .iter()
            .map(|tables| tr!(TRANSFER_RLS_ROWS_MAY_BE_MISSING_HEADER, tables = inline(tables)))
            .chain(remote_notes.iter().filter(|_| !data_only).map(|(h, _)| h.clone()))
            .chain(children_notes.iter().map(|(h, _)| h.clone()))
            .collect::<Vec<_>>(),
    ))?;
    let mut prelude = format!("SET client_encoding = 'UTF8';\n{};\nSET check_function_bodies = false;\n", plain_strings::PG);
    if schema != "public" && req.content.structure() {
        prelude.push_str(&format!(
            "CREATE SCHEMA IF NOT EXISTS {};\n",
            quote(d, &schema)
        ));
    }
    prelude.push_str(&format!(
        "SET search_path = {}, public;\n\n",
        quote(d, &schema)
    ));
    w.raw(&prelude)?;

    // Columns of every table.
    let col_rows = query(&*conn, &pg_columns_sql(&s, "")).await?;
    let tables: Vec<Table> = names
        .iter()
        .map(|t| {
            let cols: Vec<&Vec<Option<String>>> =
                col_rows.iter().filter(|r| &get(r, 0) == t).collect();
            Table {
                name: t.clone(),
                insert_columns: cols
                    .iter()
                    .filter(|r| get(r, 6).is_empty())
                    .map(|r| quote(d, &get(r, 1)))
                    .collect(),
                overriding: cols.iter().any(|r| get(r, 5) == "a"),
            }
        })
        .collect();

    // Sequences that are not identity columns' own.
    let seq_rows = query(
        &*conn,
        &format!(
            "SELECT c.relname, format_type(q.seqtypid, NULL), q.seqstart, q.seqincrement, q.seqmin, q.seqmax, q.seqcache, q.seqcycle, \
             (SELECT t.relname || '\u{1}' || a.attname FROM pg_depend dp JOIN pg_class t ON t.oid = dp.refobjid \
              JOIN pg_attribute a ON a.attrelid = dp.refobjid AND a.attnum = dp.refobjsubid \
              WHERE dp.objid = c.oid AND dp.classid = 'pg_class'::regclass AND dp.deptype = 'a' LIMIT 1) \
             FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace JOIN pg_sequence q ON q.seqrelid = c.oid \
             WHERE n.nspname = {s} AND c.relkind = 'S' AND NOT EXISTS (SELECT 1 FROM pg_depend dp \
               WHERE dp.objid = c.oid AND dp.classid = 'pg_class'::regclass AND dp.deptype = 'i') \
             ORDER BY c.relname"
        ),
    )
    .await?;
    // Owned sequences of tables not dumped are left out.
    let seqs: Vec<&Vec<Option<String>>> = seq_rows
        .iter()
        .filter(|r| match r.get(8).cloned().flatten() {
            Some(owner) => names.contains(&owner.split('\u{1}').next().unwrap_or("").to_owned()),
            None => whole,
        })
        .collect();

    if req.content.structure() {
        if whole {
            let enums = query(
                &*conn,
                &format!(
                    "SELECT t.typname, string_agg(quote_literal(e.enumlabel), ', ' ORDER BY e.enumsortorder) \
                     FROM pg_type t JOIN pg_namespace n ON n.oid = t.typnamespace JOIN pg_enum e ON e.enumtypid = t.oid \
                     WHERE n.nspname = {s} GROUP BY t.typname ORDER BY t.typname"
                ),
            )
            .await?;
            for e in &enums {
                let mut text = String::new();
                if req.drop_existing {
                    text.push_str(&format!(
                        "DROP TYPE IF EXISTS {} CASCADE;\n",
                        quote(d, &get(e, 0))
                    ));
                }
                text.push_str(&format!(
                    "CREATE TYPE {} AS ENUM ({});\n",
                    quote(d, &get(e, 0)),
                    get(e, 1)
                ));
                w.raw(&text)?;
            }
            if !enums.is_empty() {
                w.raw("\n")?;
            }
            // Functions before tables: defaults and checks may call them.
            let funcs = query(
                &*conn,
                &format!(
                    "SELECT p.proname, pg_get_functiondef(p.oid) FROM pg_proc p JOIN pg_namespace n ON n.oid = p.pronamespace \
                     WHERE n.nspname = {s} AND coalesce(to_jsonb(p) ->> 'prokind', 'f') IN ('f', 'p') \
                     AND NOT EXISTS (SELECT 1 FROM pg_depend dp WHERE dp.objid = p.oid AND dp.deptype = 'e') ORDER BY p.oid"
                ),
            )
            .await?;
            for f in &funcs {
                w.raw(&tr!(
                    TRANSFER_FUNCTION_DEFINITION,
                    function = inline(&get(f, 0)),
                    definition = get(f, 1).trim_end()
                ))?;
            }
        }
        for q in &seqs {
            let name = quote(d, &get(q, 0));
            let mut text = String::new();
            if req.drop_existing {
                text.push_str(&format!("DROP SEQUENCE IF EXISTS {name} CASCADE;\n"));
            }
            text.push_str(&format!(
                "CREATE SEQUENCE {name} AS {} START WITH {} INCREMENT BY {} MINVALUE {} MAXVALUE {} CACHE {}{};\n",
                get(q, 1),
                get(q, 2),
                get(q, 3),
                get(q, 4),
                get(q, 5),
                get(q, 6),
                if get(q, 7) == "t" { " CYCLE" } else { "" }
            ));
            w.raw(&text)?;
        }
        if !seqs.is_empty() {
            w.raw("\n")?;
        }
    }

    // Without those PostgreSQL makes itself for a foreign key to a partitioned table, one for each
    // partition: the partitions aren't exported. (PostgreSQL 10 has no `conparentid`.)
    let own = " AND coalesce(to_jsonb(k) ->> 'conparentid', '0') = '0'";
    let cons_rows = query(&*conn, &pg_constraints_sql(&s, own)).await?;

    job.update(true, |p| p.items_total = tables.len() as u32);
    let mut total = 0u64;
    let mut comments = String::new();
    for (i, t) in tables.iter().enumerate() {
        job.check()?;
        job.update(true, |p| {
            p.stage = tr!(TRANSFER_DUMPING_NAME, name = t.name);
            p.items_done = i as u32;
        });
        let qname = quote(d, &t.name);
        if req.content.structure() {
            let cols: Vec<&Row> = col_rows.iter().filter(|r| get(r, 0) == t.name).collect();
            let cons: Vec<&Row> = cons_rows.iter().filter(|k| get(k, 0) == t.name).collect();
            let create = pg_create_table(&qname, &cols, &cons, &mut comments);
            let mut text = tr!(TRANSFER_TABLE_NAME, name = inline(&t.name));
            if req.drop_existing {
                text.push_str(&format!("DROP TABLE IF EXISTS {qname} CASCADE;\n"));
            }
            text.push_str(&create);
            for q in seqs.iter().filter(|q| {
                q.get(8)
                    .cloned()
                    .flatten()
                    .is_some_and(|o| o.split('\u{1}').next() == Some(t.name.as_str()))
            }) {
                let owner = get(q, 8);
                let col = owner.split('\u{1}').nth(1).unwrap_or("");
                text.push_str(&format!(
                    "ALTER SEQUENCE {} OWNED BY {qname}.{};\n",
                    quote(d, &get(q, 0)),
                    quote(d, col)
                ));
            }
            text.push('\n');
            w.raw(&text)?;
            if let Some(cm) = table_rows
                .iter()
                .find(|r| get(r, 1) == t.name)
                .and_then(|r| r.get(3).cloned().flatten())
            {
                comments.push_str(&format!(
                    "COMMENT ON TABLE {qname} IS {};\n",
                    string_literal(d, &cm)
                ));
            }
        }
        if req.content.data() {
            // A table others inherit from: its rows and those of its children not exported (see
            // `pg_below`), each row once. A partitioned table has none of its own: all of them.
            // A data-only file leaves out the rows of foreign partitions (above): the partitions
            // are listed in the same statement that reads the rows, so one taken away or added
            // while the export runs can't slip in between.
            let (only, of) = match below.iter().find(|(n, _)| *n == t.name).map(|(_, b)| b) {
                Some(Below::Own) => ("ONLY ", String::new()),
                Some(Below::Except(oids)) => ("", format!(" WHERE tableoid <> ALL('{{{}}}'::pg_catalog.oid[])", oids.join(","))),
                Some(Below::All) | None => ("", String::new()),
            };
            let local = data_only && remote_parts.iter().any(|(p, _)| *p == t.name);
            let select = format!(
                "SELECT {} FROM {only}{}{of}{}",
                t.insert_columns.join(", "),
                sqlgen::table_name(d, Some(&schema), &t.name),
                if local { " WHERE tableoid NOT IN (SELECT oid FROM pg_catalog.pg_class WHERE relkind = 'f')" } else { "" }
            );
            w.set_target(&qname, t.overriding);
            w = dump_data(&conn, d, select, t, w, job, &mut total).await?;
        }
    }

    if req.content.data() {
        // Sequence positions, after the rows that used them.
        let mut text = String::new();
        for q in &seqs {
            let name = sqlgen::table_name(d, Some(&schema), &get(q, 0));
            if let Some(r) = query(&*conn, &format!("SELECT last_value, is_called FROM {name}"))
                .await?
                .first()
            {
                text.push_str(&format!(
                    "SELECT setval({}, {}, {});\n",
                    string_literal(d, &quote(d, &get(q, 0))),
                    get(r, 0),
                    if get(r, 1) == "t" { "true" } else { "false" }
                ));
            }
        }
        for t in &tables {
            for r in col_rows
                .iter()
                .filter(|r| get(r, 0) == t.name && !get(r, 5).is_empty())
            {
                let col = get(r, 1);
                let seq = query(
                    &*conn,
                    &format!(
                        "SELECT pg_get_serial_sequence({}, {})",
                        string_literal(d, &sqlgen::table_name(d, Some(&schema), &t.name)),
                        string_literal(d, &col)
                    ),
                )
                .await?;
                let Some(seq) = seq.first().and_then(|r| r.first().cloned().flatten()) else {
                    continue;
                };
                if let Some(v) = query(&*conn, &format!("SELECT last_value, is_called FROM {seq}"))
                    .await?
                    .first()
                {
                    text.push_str(&format!(
                        "SELECT setval(pg_get_serial_sequence({}, {}), {}, {});\n",
                        string_literal(d, &quote(d, &t.name)),
                        string_literal(d, &col),
                        get(v, 0),
                        if get(v, 1) == "t" { "true" } else { "false" }
                    ));
                }
            }
        }
        if !text.is_empty() {
            w.raw(&tr!(TRANSFER_SEQUENCE_VALUES_SECTION, text))?;
        }
    }

    if req.content.structure() {
        let oids: Vec<String> = tables
            .iter()
            .map(|t| oid_of(&t.name))
            .filter(|o| !o.is_empty())
            .collect();
        if !oids.is_empty() {
            let idx = query(
                &*conn,
                &format!(
                    "SELECT pg_get_indexdef(i.indexrelid) FROM pg_index i JOIN pg_class ic ON ic.oid = i.indexrelid \
                     WHERE i.indrelid IN ({}) AND NOT EXISTS (SELECT 1 FROM pg_constraint k WHERE k.conindid = i.indexrelid \
                     AND k.contype IN ('p', 'u', 'x')) ORDER BY ic.relname",
                    oids.join(", ")
                ),
            )
            .await?;
            if !idx.is_empty() {
                let text: String = idx.iter().map(|r| format!("{};\n", get(r, 0))).collect();
                w.raw(&tr!(TRANSFER_INDEXES_SECTION, text))?;
            }
        }
        let fks: String = cons_rows
            .iter()
            .filter(|k| get(k, 2) == "f" && names.contains(&get(k, 0)))
            .map(|k| {
                format!(
                    "ALTER TABLE ONLY {} ADD CONSTRAINT {} {};\n",
                    quote(d, &get(k, 0)),
                    quote(d, &get(k, 1)),
                    get(k, 3)
                )
            })
            .collect();
        if !fks.is_empty() {
            w.raw(&tr!(TRANSFER_FOREIGN_KEYS_ADDED_AFTER_DATA, fks))?;
        }
        if whole {
            let views = query(
                &*conn,
                &format!(
                    "SELECT c.relname, c.relkind, pg_get_viewdef(c.oid, true), obj_description(c.oid, 'pg_class') \
                     FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
                     WHERE n.nspname = {s} AND c.relkind IN ('v', 'm') ORDER BY c.oid"
                ),
            )
            .await?;
            for v in &views {
                let name = quote(d, &get(v, 0));
                let body = get(v, 2);
                let body = body.trim_end().trim_end_matches(';');
                let text = if get(v, 1) == "m" {
                    tr!(
                        TRANSFER_MATERIALIZED_VIEW_CREATE_MATERIALIZED_VIEW,
                        view = inline(&get(v, 0)),
                        name,
                        body
                    )
                } else {
                    tr!(
                        TRANSFER_VIEW_CREATE_REPLACE_VIEW_NAME,
                        view = inline(&get(v, 0)),
                        name,
                        body
                    )
                };
                w.raw(&text)?;
                if let Some(cm) = v.get(3).cloned().flatten() {
                    let kind = if get(v, 1) == "m" {
                        "MATERIALIZED VIEW"
                    } else {
                        "VIEW"
                    };
                    comments.push_str(&format!(
                        "COMMENT ON {kind} {name} IS {};\n",
                        string_literal(d, &cm)
                    ));
                }
            }
        }
        let triggers = query(
            &*conn,
            &format!(
                "SELECT c.relname, t.tgname, pg_get_triggerdef(t.oid, true) FROM pg_trigger t JOIN pg_class c ON c.oid = t.tgrelid \
                 JOIN pg_namespace n ON n.oid = c.relnamespace WHERE n.nspname = {s} AND NOT t.tgisinternal ORDER BY c.relname, t.tgname"
            ),
        )
        .await?;
        let trig: String = triggers
            .iter()
            .filter(|r| names.contains(&get(r, 0)))
            .map(|r| format!("{};\n", get(r, 2)))
            .collect();
        if !trig.is_empty() {
            w.raw(&tr!(TRANSFER_TRIGGERS_CREATED_AFTER_DATA_SO, trig))?;
        }
        if !comments.is_empty() {
            w.raw(&tr!(TRANSFER_COMMENTS_COMMENTS, comments))?;
        }
    }
    let mut notes = w.finish()?;
    notes.extend(limited.map(|tables| tr!(TRANSFER_RLS_ROWS_MAY_BE_MISSING, tables)));
    notes.extend(remote_notes.into_iter().map(|(_, n)| n));
    notes.extend(inherits.map(|(_, n)| n));
    notes.extend(children_notes.into_iter().map(|(_, n)| n));
    job.update(true, |p| p.items_done = tables.len() as u32);
    Ok(Summary {
        rows: total,
        notes,
        ..Default::default()
    })
}

type Row = Vec<Option<String>>;

/// The header's line for partitioned tables exported as plain ones (one or more).
fn partitioned_said(tables: &[String]) -> String {
    let partitioned = tables.join(trs!(TRANSFER_LIST_SEP));
    if tables.len() == 1 {
        tr!(TRANSFER_PARTITION_DEFINITIONS_PARTITIONED_TABLE, partitioned)
    } else {
        tr!(TRANSFER_PARTITION_DEFINITIONS_PARTITIONED_TABLES_PARTITIONE, partitioned)
    }
}

/// The tables that inherit (each with its parents, in order) as the header's line of what wasn't
/// exported and as the export's note; `None` when there are none.
fn inheritance_said(inherits: &[(String, Vec<String>)]) -> Option<(String, String)> {
    if inherits.is_empty() {
        return None;
    }
    let mut pairs = inherits
        .iter()
        .take(PAIRS_LISTED)
        .map(|(child, parents)| {
            let parents = parents.iter().map(|p| inline(p)).collect::<Vec<_>>().join(trs!(TRANSFER_LIST_SEP));
            tr!(TRANSFER_INHERITS_PAIR, child = inline(child), parents)
        })
        .collect::<Vec<_>>()
        .join(trs!(TRANSFER_INHERITS_PAIR_SEP));
    if inherits.len() > PAIRS_LISTED {
        pairs = tr!(TRANSFER_INHERITS_PAIRS_MORE, pairs, more = (inherits.len() - PAIRS_LISTED).to_string());
    }
    Some((tr!(TRANSFER_INHERITANCE_LEFT_OUT, pairs), tr!(TRANSFER_INHERITANCE_LEFT_OUT_NOTE, pairs)))
}

/// The most tables that inherit the header and the note list by name.
const PAIRS_LISTED: usize = 20;
/// The most children a note on rows written in their parent lists by name.
const CHILDREN_LISTED: usize = 5;

/// The rows a table others inherit from (plain inheritance) is read with.
#[derive(Debug, PartialEq)]
enum Below {
    /// Its own and all those below it: each of the tables below it is written in it (or it has
    /// none).
    All,
    /// Its own only: each of the tables below it is exported, or written in another one.
    Own,
    /// All but those of the tables (`oid`s) listed: the tables below it that are exported or
    /// written in another one. A table below it that wasn't there when they were looked up is
    /// read with it: written once more rather than left out.
    Except(Vec<String>),
}

/// For each plain table exported that others inherit from, the rows it's read with, and the
/// notes (header line, note) on the tables not exported whose rows are written in it.
///
/// From each table, in the order of the export, it walks down the tables that inherit, at any
/// depth, and stops at one this export has: that one's rows are written with it. Each table it
/// reaches that isn't exported (foreign tables, which never are, too) is written in the first
/// table that reaches it, and in no other, so every row is in the file once and none is left
/// out: a table that inherits from two (from one exported and from one that isn't, below the
/// same table) is reached twice, and written once. That is how TimescaleDB hypertables come out:
/// all their rows are in their chunks, children in another schema.
async fn pg_below(
    conn: &dyn RelationalConnection,
    s: &str,
    schema: &str,
    table_rows: &[Row],
    names: &[String],
) -> DbResult<(Vec<(String, Below)>, Vec<(String, String)>)> {
    let oid_of = |n: &str| table_rows.iter().find(|r| get(r, 1) == n).map(|r| get(r, 0)).filter(|o| !o.is_empty() && o.bytes().all(|b| b.is_ascii_digit()));
    let exported: Vec<String> = names.iter().filter_map(|n| oid_of(n)).collect();
    let roots: Vec<(&String, String)> = names
        .iter()
        .filter(|n| table_rows.iter().any(|r| get(r, 1) == **n && get(r, 2) == "r"))
        .filter_map(|n| oid_of(n).map(|o| (n, o)))
        .collect();
    if roots.is_empty() {
        return Ok(Default::default());
    }
    let list = |oids: &[String]| format!("'{{{}}}'::pg_catalog.oid[]", oids.join(","));
    let roots_list = list(&roots.iter().map(|(_, o)| o.clone()).collect::<Vec<_>>());
    let exported_list = list(&exported);
    // UNION, not UNION ALL: a table reached two ways from the same one, once.
    let rows = query(
        conn,
        &format!(
            "WITH RECURSIVE tree(root, rel) AS ( \
             SELECT c.oid, c.oid FROM pg_catalog.pg_class c WHERE c.oid = ANY({roots_list}) \
             UNION SELECT t.root, i.inhrelid FROM tree t JOIN pg_catalog.pg_inherits i ON i.inhparent = t.rel \
             WHERE t.rel = t.root OR NOT t.rel = ANY({exported_list})) \
             SELECT t.root::text, t.rel::text, n.nspname, c.relname, \
             EXISTS (SELECT 1 FROM pg_catalog.pg_attribute a WHERE a.attrelid = t.rel AND a.attnum > 0 AND NOT a.attisdropped \
               AND NOT EXISTS (SELECT 1 FROM pg_catalog.pg_attribute b WHERE b.attrelid = t.root AND b.attname = a.attname AND b.attnum > 0 AND NOT b.attisdropped)) \
             FROM tree t JOIN pg_catalog.pg_class c ON c.oid = t.rel JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
             WHERE t.rel <> t.root ORDER BY n.nspname <> {s}, n.nspname, c.relname"
        ),
    )
    .await?;
    let numeric = |o: &String| o.bytes().all(|b| b.is_ascii_digit());
    let reached = |root: &str| -> Vec<&Row> { rows.iter().filter(|r| get(r, 0) == root && numeric(&get(r, 1))).collect() };
    // Which table each one not exported is written in: the first to reach it.
    let mut owner: Vec<(String, String)> = Vec::new();
    for (_, oid) in &roots {
        for r in reached(oid) {
            let rel = get(r, 1);
            if !exported.contains(&rel) && !owner.iter().any(|(o, _)| *o == rel) {
                owner.push((rel, oid.clone()));
            }
        }
    }
    // Every table below `root`: those it reaches, and those below each exported one of them.
    fn all_below(root: &str, reached: &dyn Fn(&str) -> Vec<String>, exported: &[String], out: &mut Vec<String>) {
        for rel in reached(root) {
            if !out.contains(&rel) {
                out.push(rel.clone());
                if exported.contains(&rel) {
                    all_below(&rel, reached, exported, out);
                }
            }
        }
    }
    let reached_oids = |root: &str| reached(root).into_iter().map(|r| get(r, 1)).collect::<Vec<_>>();
    let mut below = Vec::new();
    let mut notes = Vec::new();
    for (name, oid) in &roots {
        let here = reached(oid);
        if here.is_empty() {
            continue;
        }
        let mine: Vec<&Row> = here.iter().copied().filter(|r| owner.iter().any(|(o, w)| *o == get(r, 1) && w == oid)).collect();
        let b = if mine.len() == here.len() {
            Below::All
        } else if mine.is_empty() {
            Below::Own
        } else {
            let mut all = Vec::new();
            all_below(oid, &reached_oids, &exported, &mut all);
            Below::Except(all.into_iter().filter(|o| !mine.iter().any(|r| get(r, 1) == *o)).collect())
        };
        if !mine.is_empty() {
            let children: Vec<String> = mine.iter().map(|r| if get(r, 2) == schema { get(r, 3) } else { format!("{}.{}", get(r, 2), get(r, 3)) }).collect();
            // Columns of theirs the table hasn't: their values aren't in the file.
            let beyond = mine.iter().any(|r| matches!(get(r, 4).as_str(), "t" | "true"));
            notes.push(children_said(name, &children, beyond));
        }
        below.push(((*name).clone(), b));
    }
    Ok((below, notes))
}

/// Table `table`'s children not exported, whose rows are written in it, as the header's line and
/// the export's note: the first few by name, then how many more; `beyond`: some have columns
/// `table` hasn't, whose values aren't in the file.
fn children_said(table: &str, children: &[String], beyond: bool) -> (String, String) {
    let n = children.len().to_string();
    let mut listed = children.iter().take(CHILDREN_LISTED).map(|c| inline(c)).collect::<Vec<_>>().join(trs!(TRANSFER_LIST_SEP));
    if children.len() > CHILDREN_LISTED {
        listed = tr!(TRANSFER_NAMES_AND_MORE, names = listed, more = (children.len() - CHILDREN_LISTED).to_string());
    }
    if beyond {
        return (
            tr!(TRANSFER_CHILDREN_ROWS_IN_PARENT_BEYOND_HEADER, table = inline(table), n = inline(&n), children = inline(&listed)),
            tr!(TRANSFER_CHILDREN_ROWS_IN_PARENT_BEYOND, table = inline(table), n, children = listed),
        );
    }
    (
        tr!(TRANSFER_CHILDREN_ROWS_IN_PARENT_HEADER, table = inline(table), n = inline(&n), children = inline(&listed)),
        tr!(TRANSFER_CHILDREN_ROWS_IN_PARENT, table = inline(table), n, children = listed),
    )
}

/// Columns of the tables of schema `s` (a string literal), `filter` added to the WHERE:
/// table, column, type, NOT NULL, default, identity, generated, collation, comment.
fn pg_columns_sql(s: &str, filter: &str) -> String {
    format!(
        "SELECT c.relname, a.attname, format_type(a.atttypid, a.atttypmod), a.attnotnull, \
         pg_get_expr(ad.adbin, ad.adrelid), coalesce(to_jsonb(a) ->> 'attidentity', ''), \
         coalesce(to_jsonb(a) ->> 'attgenerated', ''), \
         CASE WHEN a.attcollation <> t.typcollation AND a.attcollation <> 0 THEN \
           (SELECT quote_ident(cn.nspname) || '.' || quote_ident(co.collname) FROM pg_collation co \
            JOIN pg_namespace cn ON cn.oid = co.collnamespace WHERE co.oid = a.attcollation) END, \
         col_description(a.attrelid, a.attnum) \
         FROM pg_attribute a JOIN pg_class c ON c.oid = a.attrelid JOIN pg_namespace n ON n.oid = c.relnamespace \
         JOIN pg_type t ON t.oid = a.atttypid LEFT JOIN pg_attrdef ad ON ad.adrelid = a.attrelid AND ad.adnum = a.attnum \
         WHERE n.nspname = {s} AND c.relkind IN ('r', 'p') AND a.attnum > 0 AND NOT a.attisdropped{filter} \
         ORDER BY c.relname, a.attnum"
    )
}

/// Constraints of the tables of schema `s`: table, name, type, definition.
fn pg_constraints_sql(s: &str, filter: &str) -> String {
    format!(
        "SELECT c.relname, k.conname, k.contype, pg_get_constraintdef(k.oid, true) FROM pg_constraint k \
         JOIN pg_class c ON c.oid = k.conrelid JOIN pg_namespace n ON n.oid = c.relnamespace \
         WHERE n.nspname = {s} AND k.contype IN ('p', 'u', 'c', 'x', 'f'){filter} ORDER BY c.relname, k.contype, k.conname"
    )
}

/// `CREATE TABLE` of one PostgreSQL table from its rows of [`pg_columns_sql`] and
/// [`pg_constraints_sql`] (foreign keys left out: they come after the data). Column comments
/// are added to `comments`.
fn pg_create_table(qname: &str, cols: &[&Row], cons: &[&Row], comments: &mut String) -> String {
    let d = DbKind::Postgres;
    let mut defs: Vec<String> = Vec::new();
    for r in cols {
        let mut def = format!("    {} {}", quote(d, &get(r, 1)), get(r, 2));
        if let Some(coll) = r.get(7).cloned().flatten() {
            def.push_str(&format!(" COLLATE {coll}"));
        }
        let default = r.get(4).cloned().flatten();
        match (get(r, 6).as_str(), get(r, 5).as_str()) {
            ("s", _) => def.push_str(&format!(
                " GENERATED ALWAYS AS ({}) STORED",
                default.unwrap_or_default()
            )),
            ("v", _) => def.push_str(&format!(
                " GENERATED ALWAYS AS ({}) VIRTUAL",
                default.unwrap_or_default()
            )),
            (_, "a") => def.push_str(" GENERATED ALWAYS AS IDENTITY"),
            (_, "d") => def.push_str(" GENERATED BY DEFAULT AS IDENTITY"),
            _ => {
                if let Some(dft) = default {
                    def.push_str(&format!(" DEFAULT {dft}"));
                }
            }
        }
        if get(r, 3) == "t" {
            def.push_str(" NOT NULL");
        }
        defs.push(def);
        if let Some(cm) = r.get(8).cloned().flatten() {
            comments.push_str(&format!(
                "COMMENT ON COLUMN {qname}.{} IS {};\n",
                quote(d, &get(r, 1)),
                string_literal(d, &cm)
            ));
        }
    }
    for k in cons.iter().filter(|k| get(k, 2) != "f") {
        defs.push(format!(
            "    CONSTRAINT {} {}",
            quote(d, &get(k, 1)),
            get(k, 3)
        ));
    }
    format!("CREATE TABLE {qname} (\n{}\n);\n", defs.join(",\n"))
}

/// The queries of [`postgres_table_ddl`], in its order.
pub(crate) fn postgres_table_ddl_sql(schema: &str, table: &str) -> [String; 6] {
    let d = DbKind::Postgres;
    let s = string_literal(d, schema);
    let filter = format!(" AND c.relname = {}", string_literal(d, table));
    let rel = string_literal(d, &sqlgen::table_name(d, Some(schema), table));
    [
        pg_columns_sql(&s, &filter),
        pg_constraints_sql(&s, &filter),
        format!(
            "SELECT a.attname, pg_get_serial_sequence({rel}, a.attname) FROM pg_attribute a \
             WHERE a.attrelid = {rel}::regclass AND a.attnum > 0 AND NOT a.attisdropped \
             AND pg_get_serial_sequence({rel}, a.attname) IS NOT NULL AND coalesce(to_jsonb(a) ->> 'attidentity', '') = ''"
        ),
        format!(
            "SELECT pg_get_indexdef(i.indexrelid) FROM pg_index i JOIN pg_class ic ON ic.oid = i.indexrelid \
             WHERE i.indrelid = {rel}::regclass AND NOT EXISTS (SELECT 1 FROM pg_constraint k WHERE k.conindid = i.indexrelid \
             AND k.contype IN ('p', 'u', 'x')) ORDER BY ic.relname"
        ),
        format!("SELECT pg_get_triggerdef(t.oid, true) FROM pg_trigger t WHERE t.tgrelid = {rel}::regclass AND NOT t.tgisinternal ORDER BY t.tgname"),
        format!("SELECT obj_description({rel}::regclass, 'pg_class')"),
    ]
}

/// The DDL of one PostgreSQL table, written the way a dump writes it: owned sequences,
/// CREATE TABLE, indexes, foreign keys, triggers and comments.
pub async fn postgres_table_ddl(
    conn: &dyn RelationalConnection,
    schema: &str,
    table: &str,
) -> DbResult<String> {
    let d = DbKind::Postgres;
    let qname = sqlgen::table_name(d, Some(schema), table);
    let [cols_sql, cons_sql, owned_sql, idx_sql, triggers_sql, comment_sql] = postgres_table_ddl_sql(schema, table);
    let cols = query(conn, &cols_sql).await?;
    if cols.is_empty() {
        return Err(DbError::query(tr!(TRANSFER_TABLE_TABLE_NOT_FOUND, table)));
    }
    let cons = query(conn, &cons_sql).await?;
    let mut comments = String::new();
    let col_refs: Vec<&Row> = cols.iter().collect();
    let con_refs: Vec<&Row> = cons.iter().collect();
    let create = pg_create_table(&qname, &col_refs, &con_refs, &mut comments);
    let owned = query(conn, &owned_sql).await?;
    let mut out = String::new();
    for r in &owned {
        out.push_str(&format!("CREATE SEQUENCE {};\n", get(r, 1)));
    }
    out.push_str(&create);
    for r in &owned {
        out.push_str(&format!(
            "ALTER SEQUENCE {} OWNED BY {qname}.{};\n",
            get(r, 1),
            quote(d, &get(r, 0))
        ));
    }
    let idx = query(conn, &idx_sql).await?;
    for r in &idx {
        out.push_str(&format!("{};\n", get(r, 0)));
    }
    for k in cons.iter().filter(|k| get(k, 2) == "f") {
        out.push_str(&format!(
            "ALTER TABLE {qname} ADD CONSTRAINT {} {};\n",
            quote(d, &get(k, 1)),
            get(k, 3)
        ));
    }
    let triggers = query(conn, &triggers_sql).await?;
    for r in &triggers {
        out.push_str(&format!("{};\n", get(r, 0)));
    }
    let table_comment = query(conn, &comment_sql).await?;
    if let Some(cm) = table_comment
        .first()
        .and_then(|r| r.first().cloned().flatten())
    {
        out.push_str(&format!(
            "COMMENT ON TABLE {qname} IS {};\n",
            string_literal(d, &cm)
        ));
    }
    out.push_str(&comments);
    Ok(out)
}

/// What a dump would contain, for the dialog: the tables of a database / schema.
pub async fn list_tables(
    conn: &dyn RelationalConnection,
    database: &str,
    schema: Option<&str>,
) -> DbResult<Vec<String>> {
    let tables = conn.list_tables(database, schema).await?;
    Ok(tables
        .into_iter()
        .filter(|t| t.kind == crate::drivers::TableKind::Table)
        .map(|t| t.name)
        .collect())
}

/// A table of a dump as the driver names it (exports of the same tables).
pub fn table_ref(database: &str, schema: Option<&str>, name: &str) -> TableRef {
    TableRef {
        database: database.to_owned(),
        schema: schema.map(str::to_owned),
        name: name.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn definers_are_removed() {
        assert_eq!(
            strip_definer("CREATE DEFINER=`root`@`%` PROCEDURE `p`() BEGIN END"),
            "CREATE PROCEDURE `p`() BEGIN END"
        );
        assert_eq!(
            strip_definer("CREATE ALGORITHM=UNDEFINED DEFINER=`a b`@`localhost` SQL SECURITY DEFINER VIEW `v` AS select 1"),
            "CREATE ALGORITHM=UNDEFINED SQL SECURITY DEFINER VIEW `v` AS select 1"
        );
        assert_eq!(
            strip_definer("CREATE TABLE t (a int)"),
            "CREATE TABLE t (a int)"
        );
    }

    #[test]
    fn inheritance_is_said_in_both_languages() {
        use crate::i18n::{with_lang, Lang};
        assert_eq!(inheritance_said(&[]), None);
        let one = [("capital".to_owned(), vec!["city".to_owned()])];
        let two = [
            ("capital".to_owned(), vec!["city".to_owned()]),
            ("town".to_owned(), vec!["city".to_owned(), "other.tagged".to_owned()]),
        ];
        assert_eq!(
            with_lang(Lang::Zh, || inheritance_said(&one)),
            Some((
                "表继承（INHERITS）：capital 继承 city；导出后成了各自独立的表，查父表时不再带上子表的行".to_owned(),
                "没有导出表继承（INHERITS）：capital 继承 city。导出后成了各自独立的表，查父表时不再带上子表的行".to_owned(),
            ))
        );
        assert_eq!(
            with_lang(Lang::En, || inheritance_said(&two)),
            Some((
                "Table inheritance (INHERITS): capital inherits from city; town inherits from city, other.tagged. Exported as separate tables: a query of a parent no longer includes its children’s rows".to_owned(),
                "Table inheritance (INHERITS) wasn’t exported: capital inherits from city; town inherits from city, other.tagged. They’re separate tables in the file: a query of a parent no longer includes its children’s rows".to_owned(),
            ))
        );
        assert_eq!(
            with_lang(Lang::En, || inheritance_said(&one)).map(|(h, _)| h),
            Some("Table inheritance (INHERITS): capital inherits from city. Exported as separate tables: a query of a parent no longer includes its children’s rows".to_owned())
        );
        // A name can't end the comment line it is in.
        let odd = [("a\nDROP TABLE x;".to_owned(), vec!["city".to_owned()])];
        let (h, _) = inheritance_said(&odd).unwrap();
        assert!(!h.contains('\n'), "{h}");
    }

    /// Twenty tables that inherit by name at most, then how many more.
    #[test]
    fn many_tables_that_inherit_are_counted() {
        use crate::i18n::{with_lang, Lang};
        let some = |n: usize| (1..=n).map(|i| (format!("t{i}"), vec!["p".to_owned()])).collect::<Vec<_>>();
        let (h, n) = with_lang(Lang::Zh, || inheritance_said(&some(20))).unwrap();
        assert!(h.contains("t20 继承 p；导出后") && n.contains("t20 继承 p。导出后") && !h.contains("另外"), "{h}");
        let (h, n) = with_lang(Lang::Zh, || inheritance_said(&some(23))).unwrap();
        assert!(h.contains("t20 继承 p，另外还有 3 张表继承别的表；导出后") && !h.contains("t21"), "{h}");
        assert!(n.contains("t20 继承 p，另外还有 3 张表继承别的表。导出后") && !n.contains("t21"), "{n}");
        let (h, _) = with_lang(Lang::En, || inheritance_said(&some(21))).unwrap();
        assert!(h.contains("t20 inherits from p; 1 more table inherits from others. Exported") && !h.contains("t21"), "{h}");
        let (h, _) = with_lang(Lang::En, || inheritance_said(&some(22))).unwrap();
        assert!(h.contains("t20 inherits from p; 2 more tables inherit from others. Exported"), "{h}");
    }

    /// MySQL / MariaDB objects by TABLE_TYPE; those of a type not known here are said.
    #[test]
    fn mysql_objects_by_type() {
        let row = |n: &str, t: &str| vec![Some(n.to_owned()), Some(t.to_owned())];
        let rows = [row("a", "BASE TABLE"), row("h", "SYSTEM VERSIONED"), row("s", "SEQUENCE"), row("v", "VIEW"), row("x", "SYSTEM VIEW"), row("t", "TEMPORARY")];
        let o = my_objects(&rows);
        let names = |l: &[&str]| l.iter().map(|n| (*n).to_owned()).collect::<Vec<_>>();
        assert_eq!(
            o,
            MyObjects { tables: names(&["a", "h"]), versioned: names(&["h"]), views: names(&["v"]), sequences: names(&["s"]), unknown: vec![("t".into(), "TEMPORARY".into())] }
        );
        // Of a type not known here: listed by name and type, the first five, then how many more.
        let (header, note) = crate::i18n::with_lang(crate::i18n::Lang::Zh, || unknown_said(&o)).unwrap();
        assert_eq!((header.as_str(), note.as_str()), ("类型 DBCubby 不认识的对象 1 个：t（TEMPORARY）", "这些对象的类型 DBCubby 不认识，没有导出：t（TEMPORARY）"));
        let many: Vec<_> = (1..=7).map(|i| row(&format!("o{i}"), "FUTURE")).collect();
        let (header, _) = crate::i18n::with_lang(crate::i18n::Lang::En, || unknown_said(&my_objects(&many))).unwrap();
        assert_eq!(header, "7 objects of a type DBCubby doesn’t know: o1 (FUTURE), o2 (FUTURE), o3 (FUTURE), o4 (FUTURE), o5 (FUTURE) and 2 more");
        let (header, _) = crate::i18n::with_lang(crate::i18n::Lang::En, || unknown_said(&o)).unwrap();
        assert_eq!(header, "1 object of a type DBCubby doesn’t know: t (TEMPORARY)");
        assert_eq!(unknown_said(&my_objects(&rows[..5])), None);
        // A table name with a line break stays on its comment line.
        let o = my_objects(&[row("a\nDROP TABLE x;", "FUTURE")]);
        let (header, _) = unknown_said(&o).unwrap();
        let file = super::header(DbKind::Mysql, "8.4", "db", &DumpRequest { database: "db".into(), schema: None, tables: None, content: Content::Both, path: String::new(), drop_existing: false, rows_per_insert: 1 }, 0, &[header], &[]);
        assert!(file.lines().all(|l| l.is_empty() || l.starts_with("--")), "{file}");
    }

    /// Rows of children not exported written in their parent: five by name at most, then how
    /// many more, in both languages, English counts right with one.
    #[test]
    fn children_written_in_their_parent_are_said() {
        use crate::i18n::{with_lang, Lang};
        let some = |n: usize| (1..=n).map(|i| format!("c{i}")).collect::<Vec<_>>();
        assert_eq!(
            with_lang(Lang::Zh, || children_said("p", &some(2), false)),
            ("-- 注意：表 p 有 2 张子表没有一起导出（c1、c2），行写在 p 里。\n".to_owned(), "表 p 有 2 张子表没有一起导出（c1、c2），行写在 p 里".to_owned())
        );
        assert_eq!(
            with_lang(Lang::En, || children_said("p", &["other.c1".to_owned()], false)),
            (
                "-- Note: table p has a child table not exported with it (other.c1): its rows are written in p.\n".to_owned(),
                "Table p has a child table not exported with it (other.c1): its rows are written in p".to_owned()
            )
        );
        assert_eq!(
            with_lang(Lang::En, || children_said("p", &some(5), false)).1,
            "Table p has child tables not exported with it (c1, c2, c3, c4, c5): their rows are written in p"
        );
        assert_eq!(with_lang(Lang::Zh, || children_said("p", &some(7), false)).1, "表 p 有 7 张子表没有一起导出（c1、c2、c3、c4、c5，还有 2 张），行写在 p 里");
        assert_eq!(
            with_lang(Lang::En, || children_said("p", &some(6), false)).0,
            "-- Note: table p has child tables not exported with it (c1, c2, c3, c4, c5 and 1 more): their rows are written in p.\n"
        );
        // A name can't end the comment line it is in.
        let (h, _) = children_said("p", &["a\nDROP TABLE x;".to_owned()], true);
        assert_eq!(h.matches('\n').count(), 1, "{h}");
        // Columns the children have beyond the parent's: their values aren't in the file.
        assert_eq!(
            with_lang(Lang::Zh, || children_said("p", &some(1), true)),
            ("-- 注意：表 p 有 1 张子表没有一起导出（c1），行写在 p 里；子表多出来的列没有导出。\n".to_owned(), "表 p 有 1 张子表没有一起导出（c1），行写在 p 里；子表多出来的列没有导出".to_owned())
        );
        assert_eq!(
            with_lang(Lang::En, || children_said("p", &some(1), true)).1,
            "Table p has a child table not exported with it (c1): its rows are written in p, without the columns it has beyond those of p"
        );
        assert_eq!(
            with_lang(Lang::En, || children_said("p", &some(2), true)).0,
            "-- Note: table p has child tables not exported with it (c1, c2): their rows are written in p, without the columns they have beyond those of p.\n"
        );
    }

    /// English counts read right with 1 and with 2.
    #[test]
    fn counts_in_english() {
        use crate::i18n::{with_lang, Lang};
        let en = |f: &dyn Fn() -> String| with_lang(Lang::En, f);
        for (n, parts, one) in [("1", "m_remote", true), ("2", "m_r1, m_r2", false)] {
            let left = en(&|| tr!(TRANSFER_FOREIGN_PARTITIONS_LEFT_OUT, table = inline("m"), n = inline(n), parts = inline(parts)));
            let exported = en(&|| tr!(TRANSFER_FOREIGN_PARTITIONS_EXPORTED, table = inline("m"), n = inline(n), parts = inline(parts)));
            let header = en(&|| tr!(TRANSFER_FOREIGN_PARTITIONS_EXPORTED_HEADER, table = inline("m"), n = inline(n), parts = inline(parts)));
            if one {
                assert_eq!(left, "Partitioned table m: 1 of its partitions (m_remote) is a foreign table whose data is on another server; a data-only export leaves its rows out");
                assert_eq!(exported, "Partitioned table m: 1 of its partitions (m_remote) is a foreign table whose data is on another server; its rows were exported with the rest, as plain data");
                assert_eq!(header, "-- Note: partitioned table m: 1 of its partitions (m_remote) is a foreign table whose data is on another server; its rows were exported with the rest, as plain data.\n");
            } else {
                assert_eq!(left, "Partitioned table m: 2 of its partitions (m_r1, m_r2) are foreign tables whose data is on another server; a data-only export leaves their rows out");
                assert_eq!(exported, "Partitioned table m: 2 of its partitions (m_r1, m_r2) are foreign tables whose data is on another server; their rows were exported with the rest, as plain data");
                assert_eq!(header, "-- Note: partitioned table m: 2 of its partitions (m_r1, m_r2) are foreign tables whose data is on another server; their rows were exported with the rest, as plain data.\n");
            }
        }
        let label = "Extensions (CREATE EXTENSION)";
        assert_eq!(en(&|| tr!(TRANSFER_N_LABEL, label, n = "1")), "Extensions (CREATE EXTENSION): 1");
        assert_eq!(en(&|| tr!(TRANSFER_N_LABEL, label, n = "2")), "Extensions (CREATE EXTENSION): 2");
        assert_eq!(
            en(&|| partitioned_said(&["measurements".to_owned()])),
            "Partition definitions: partitioned table measurements exported as a plain table (with the data of all its partitions)"
        );
        assert_eq!(
            en(&|| partitioned_said(&["m".to_owned(), "n".to_owned()])),
            "Partition definitions: partitioned tables m, n exported as plain tables (with the data of all partitions)"
        );
        // Chinese as 1.18.0 wrote it.
        assert_eq!(with_lang(Lang::Zh, || partitioned_said(&["m".to_owned()])), "分区定义：分区表 m 按普通表导出（含全部分区的数据）");
        assert_eq!(with_lang(Lang::Zh, || tr!(TRANSFER_N_LABEL, label = "扩展（CREATE EXTENSION）", n = "1")), "扩展（CREATE EXTENSION） 1 个");
    }

    #[test]
    fn referenced_tables_first() {
        let names: Vec<String> = ["orders", "items", "users"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let edges = vec![
            ("orders".to_string(), "users".to_string()),
            ("items".to_string(), "orders".to_string()),
        ];
        assert_eq!(fk_order(&names, &edges), ["users", "orders", "items"]);
        // A cycle keeps going.
        let cyc = vec![
            ("a".to_string(), "b".to_string()),
            ("b".to_string(), "a".to_string()),
        ];
        let ab: Vec<String> = vec!["a".into(), "b".into()];
        assert_eq!(fk_order(&ab, &cyc).len(), 2);
    }
}
