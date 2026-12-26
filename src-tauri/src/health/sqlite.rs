//! SQLite checks, on a read-only handle of the file of its own (`SQLITE_OPEN_READ_ONLY`,
//! `PRAGMA query_only`), each statement stopped by a progress handler after the statement
//! limit.

#![deny(clippy::indexing_slicing, clippy::string_slice, clippy::unwrap_used, clippy::expect_used)]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use rusqlite::{Connection, OpenFlags};
use zeroize::Zeroizing;

use super::model::{Finding, Level, Target};
use super::sample::{self, Column};
use super::{Out, Session, STATEMENT_TIMEOUT};
use crate::drivers::quote_ident;
use crate::error::{DbError, DbResult};

/// `PRAGMA foreign_key_check` only on files up to this size.
const FK_CHECK_MAX_BYTES: u64 = 200 * 1024 * 1024;
/// Folders a website serves as they are.
const PUBLIC_DIRS: &[&str] = &["public", "static", "www", "wwwroot", "public_html", "dist", "build", "out", "htdocs"];

struct Handle {
    conn: Connection,
    /// Start of the running statement (ms since `epoch`), 0 = none.
    started: Arc<AtomicU64>,
    epoch: Instant,
    cancel: Arc<AtomicBool>,
}

impl Handle {
    fn open(path: &str, cancel: Arc<AtomicBool>) -> DbResult<Self> {
        if !Path::new(path).is_file() {
            return Err(DbError::connection(tr!(DRIVERS_DATABASE_FILE_NOT_FOUND_PATH, path)));
        }
        let mut conn = crate::drivers::sqlite::open_connection(Path::new(path), OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX)
            .map_err(|e| DbError::connection(tr!(DRIVERS_CANT_OPEN_DATABASE_FILE_PATH, path)).with_detail(e.to_string()))?;
        conn.execute_batch("PRAGMA query_only = ON").map_err(err)?;
        conn.busy_timeout(Duration::from_secs(1)).map_err(err)?;
        let started = Arc::new(AtomicU64::new(0));
        let epoch = Instant::now();
        let (w, c) = (started.clone(), cancel.clone());
        let limit = STATEMENT_TIMEOUT.as_millis() as u64;
        conn.progress_handler(
            1000,
            Some(move || {
                let s = w.load(Ordering::SeqCst);
                c.load(Ordering::Relaxed) || (s != 0 && (epoch.elapsed().as_millis() as u64).saturating_sub(s) > limit)
            }),
        )
        .map_err(err)?;
        Ok(Handle { conn, started, epoch, cancel })
    }

    /// Rows of text of one statement, under the statement limit.
    fn rows(&self, sql: &str, params: &[&str], max: usize) -> DbResult<Vec<Vec<Option<String>>>> {
        if self.cancel.load(Ordering::Relaxed) {
            return Err(DbError::query("stopped").with_code("timeout"));
        }
        self.started.store((self.epoch.elapsed().as_millis() as u64).max(1), Ordering::SeqCst);
        let r = (|| {
            let mut st = self.conn.prepare(sql)?;
            let n = st.column_count();
            let mut q = st.query(rusqlite::params_from_iter(params.iter()))?;
            let mut out = Vec::new();
            while let Some(row) = q.next()? {
                let mut v = Vec::with_capacity(n);
                for i in 0..n {
                    let x: rusqlite::types::Value = row.get(i)?;
                    v.push(match x {
                        rusqlite::types::Value::Null => None,
                        rusqlite::types::Value::Integer(i) => Some(i.to_string()),
                        rusqlite::types::Value::Real(f) => Some(f.to_string()),
                        rusqlite::types::Value::Text(t) => Some(t),
                        rusqlite::types::Value::Blob(_) => None,
                    });
                }
                out.push(v);
                if out.len() >= max {
                    break;
                }
            }
            Ok::<_, rusqlite::Error>(out)
        })();
        self.started.store(0, Ordering::SeqCst);
        r.map_err(err)
    }
}

fn err(e: rusqlite::Error) -> DbError {
    let interrupted = matches!(&e, rusqlite::Error::SqliteFailure(f, _) if f.code == rusqlite::ErrorCode::OperationInterrupted);
    let mut d = DbError::query(e.to_string());
    if interrupted {
        d = d.with_code("timeout");
    }
    d
}

fn cell(r: &[Option<String>], i: usize) -> String {
    r.get(i).cloned().flatten().unwrap_or_default()
}

struct TableInfo {
    name: String,
    /// Columns in key order of the primary key (empty: none).
    pk: Vec<String>,
    not_null: Vec<String>,
    columns: Vec<(String, String)>,
    /// Unique, non-partial indexes: their columns in order.
    unique: Vec<Vec<String>>,
    /// All non-partial indexes: their columns in order.
    indexes: Vec<Vec<String>>,
    fks: Vec<(String, Vec<String>, String)>,
    without_rowid: bool,
}

/// The tables (the first [`super::MAX_TABLES`]) and how many there are in all.
fn tables(h: &Handle) -> DbResult<(Vec<TableInfo>, u64)> {
    let all = h
        .rows("SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite\\_%' ESCAPE '\\' AND upper(coalesce(sql, '')) NOT LIKE 'CREATE VIRTUAL%'", &[], 1)?
        .first()
        .map(|r| cell(r, 0).parse::<u64>().unwrap_or(0))
        .unwrap_or(0);
    let rows = h.rows(
        "SELECT name, coalesce(sql, '') FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite\\_%' ESCAPE '\\' ORDER BY name",
        &[],
        super::MAX_TABLES,
    )?;
    let mut out = Vec::new();
    for r in rows {
        let (name, sql) = (cell(&r, 0), cell(&r, 1));
        let upper = sql.to_ascii_uppercase();
        if upper.starts_with("CREATE VIRTUAL") {
            continue;
        }
        let cols = h.rows("SELECT name, type, \"notnull\", pk FROM pragma_table_info(?1) ORDER BY cid", &[&name], 10_000)?;
        let mut pk: Vec<(i64, String)> = Vec::new();
        let mut not_null = Vec::new();
        let mut columns = Vec::new();
        for c in &cols {
            let cname = cell(c, 0);
            if cell(c, 2) == "1" {
                not_null.push(cname.clone());
            }
            let k: i64 = cell(c, 3).parse().unwrap_or(0);
            if k > 0 {
                pk.push((k, cname.clone()));
            }
            columns.push((cname, cell(c, 1)));
        }
        pk.sort();
        let mut unique = Vec::new();
        let mut indexes = Vec::new();
        for ix in h.rows("SELECT name, \"unique\", partial FROM pragma_index_list(?1)", &[&name], 10_000)? {
            if cell(&ix, 2) == "1" {
                continue;
            }
            let icols: Vec<String> = h
                .rows("SELECT coalesce(name, '') FROM pragma_index_info(?1) ORDER BY seqno", &[&cell(&ix, 0)], 1000)?
                .iter()
                .map(|x| cell(x, 0))
                .collect();
            if icols.iter().any(String::is_empty) {
                continue; // an expression
            }
            if cell(&ix, 1) == "1" {
                unique.push(icols.clone());
            }
            indexes.push(icols);
        }
        let mut fks: Vec<(String, Vec<String>, String)> = Vec::new();
        for f in h.rows("SELECT id, \"from\", \"table\" FROM pragma_foreign_key_list(?1) ORDER BY id, seq", &[&name], 10_000)? {
            let id = cell(&f, 0);
            match fks.iter_mut().find(|x| x.0 == id) {
                Some(x) => x.1.push(cell(&f, 1)),
                None => fks.push((id, vec![cell(&f, 1)], cell(&f, 2))),
            }
        }
        out.push(TableInfo {
            name,
            pk: pk.into_iter().map(|(_, c)| c).collect(),
            not_null,
            columns,
            unique,
            indexes,
            fks,
            without_rowid: upper.contains("WITHOUT ROWID"),
        });
    }
    let n = out.len() as u64;
    Ok((out, all.max(n)))
}

fn covered(fk: &[String], index: &[String]) -> bool {
    index.len() >= fk.len() && index.iter().take(fk.len()).all(|c| fk.contains(c))
}

/// The file is under a folder a website serves (inside the project folder, or anywhere when
/// there is no project).
pub fn public_dir(file: &Path, project: Option<&Path>) -> Option<String> {
    let rel: PathBuf = match project {
        Some(root) => file.strip_prefix(root).ok()?.to_path_buf(),
        None => file.to_path_buf(),
    };
    let parts: Vec<String> = rel.components().map(|c| c.as_os_str().to_string_lossy().to_ascii_lowercase()).collect();
    let dirs = parts.get(..parts.len().saturating_sub(1)).unwrap_or_default();
    let list: &[&str] = if project.is_some() { PUBLIC_DIRS } else { &["public", "public_html", "www", "wwwroot", "htdocs"] };
    dirs.iter().find(|d| list.contains(&d.as_str())).cloned()
}

pub async fn structure(s: &mut Session<'_>) -> DbResult<Out> {
    let path = s.ctx.cfg.file_path.clone().unwrap_or_default();
    let project = s.ctx.project.as_ref().map(|p| p.root.clone());
    let cancel = Arc::new(AtomicBool::new(false));
    let _stop = StopOnDrop(cancel.clone());
    let c2 = cancel.clone();
    let p2 = path.clone();
    let task = crate::i18n::spawn_blocking(move || -> DbResult<Out> {
        let h = Handle::open(&p2, c2)?;
        let (list, all) = tables(&h)?;
        let mut out = Out::default();
        let mut nopk = Vec::new();
        let mut nofk = Vec::new();
        let mut fk_count = 0usize;
        for t in &list {
            let target = Target { table: Some(t.name.clone()), ..Default::default() };
            let unique_ok = t.unique.iter().any(|u| u.iter().all(|c| t.not_null.contains(c)));
            if t.pk.is_empty() && !unique_ok {
                let mut f = Finding::new("no_primary_key", Level::Warn, target.clone()).fact("rowid", !t.without_rowid);
                if t.columns.iter().any(|(c, _)| c == "id") {
                    f = f.fact("idColumn", "id");
                }
                nopk.push(f);
            }
            fk_count += t.fks.len();
            let mut idx = t.indexes.clone();
            if !t.pk.is_empty() {
                idx.push(t.pk.clone());
            }
            let missing: Vec<&(String, Vec<String>, String)> = t.fks.iter().filter(|(_, cols, _)| !idx.iter().any(|i| covered(cols, i))).collect();
            if missing.is_empty() {
                continue;
            }
            // Only tables with 1000 rows or more (counted up to that, cheaply).
            let rows = h
                .rows(&format!("SELECT count(*) FROM (SELECT 1 FROM {} LIMIT 1000)", quote_ident(&t.name, '"')), &[], 1)
                .ok()
                .and_then(|r| r.first().map(|x| cell(x, 0).parse::<i64>().unwrap_or(0)))
                .unwrap_or(0);
            if rows < 1000 {
                continue;
            }
            for (_, cols, refd) in missing {
                nofk.push(Finding::new("fk_without_index", Level::Warn, target.clone()).fact("columns", cols.clone()).fact("references", refd.clone()).fact("rows", rows));
            }
        }
        let n = list.len() as u64;
        for (check, found) in [("no_primary_key", nopk), ("fk_without_index", nofk)] {
            let r = out.found(check, found, Some(n), Some(all));
            if all > n {
                r.notes.push("capped".to_owned());
            }
        }
        if fk_count > 0 {
            let mut f = Finding::new("sqlite_foreign_keys_off", Level::Warn, Target { setting: Some("foreign_keys".into()), ..Default::default() }).fact("foreignKeys", fk_count);
            let size = std::fs::metadata(&p2).map(|m| m.len()).unwrap_or(u64::MAX);
            if size <= FK_CHECK_MAX_BYTES {
                match h.rows("PRAGMA foreign_key_check", &[], 1000) {
                    Ok(r) => {
                        f = f.fact("orphans", r.len()).fact("orphansCapped", r.len() >= 1000);
                    }
                    Err(_) => {
                        f = f.fact("orphansUnknown", true);
                    }
                }
            } else {
                f = f.fact("orphansUnknown", true);
            }
            out.found("sqlite_foreign_keys_off", vec![f], None, None);
        } else {
            out.found("sqlite_foreign_keys_off", Vec::new(), None, None);
        }
        let file = PathBuf::from(&p2);
        match public_dir(&file, project.as_deref()) {
            Some(d) => {
                let rel = project.as_deref().and_then(|r| file.strip_prefix(r).ok()).map(|p| p.to_string_lossy().into_owned());
                let f = Finding::new("sqlite_public_dir", Level::Danger, Target { file: rel, ..Default::default() }).fact("folder", d);
                out.found("sqlite_public_dir", vec![f], None, None);
            }
            None => {
                out.found("sqlite_public_dir", Vec::new(), None, None);
            }
        }
        Ok(out)
    });
    watch(s, task, &cancel).await
}

async fn watch<T, E>(s: &Session<'_>, task: impl std::future::Future<Output = Result<DbResult<T>, E>>, cancel: &AtomicBool) -> DbResult<T>
where
    DbError: From<E>,
{
    tokio::pin!(task);
    loop {
        tokio::select! {
            r = &mut task => return r.map_err(DbError::from)?,
            _ = tokio::time::sleep(Duration::from_millis(100)) => {
                if s.cancel.load(Ordering::Relaxed) {
                    cancel.store(true, Ordering::Relaxed);
                }
            }
        }
    }
}

/// Dropping the step's future (step time limit) also stops the handle.
struct StopOnDrop(Arc<AtomicBool>);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

pub async fn sample(s: &mut Session<'_>) -> DbResult<Out> {
    let path = s.ctx.cfg.file_path.clone().unwrap_or_default();
    let cancel = Arc::new(AtomicBool::new(false));
    let _stop = StopOnDrop(cancel.clone());
    let c2 = cancel.clone();
    let task = crate::i18n::spawn_blocking(move || -> DbResult<Out> {
        let h = Handle::open(&path, c2)?;
        let (list, all) = tables(&h)?;
        let cols: Vec<Column> = list
            .iter()
            .flat_map(|t| {
                t.columns.iter().filter_map(|(c, ty)| {
                    sample::candidate(c, ty).map(|cand| Column { schema: None, table: t.name.clone(), column: c.clone(), cand, rows: 0 })
                })
            })
            .collect();
        let (cols, totals) = sample::cap(cols);
        let mut findings = Vec::new();
        let mut done = Vec::new();
        let mut missed = sample::Missed { capped: all > list.len() as u64, ..Default::default() };
        for c in cols {
            let sql = sample::sample_sql(crate::drivers::DbKind::Sqlite, "", &c.table, &c.column, 0);
            match h.rows(&sql, &[], super::SAMPLE_VALUES) {
                Ok(rows) => {
                    let values: Vec<Zeroizing<String>> = rows.into_iter().filter_map(|r| r.into_iter().next().flatten()).map(Zeroizing::new).collect();
                    let cut = values.len() >= super::SAMPLE_VALUES;
                    if let Some(f) = sample::judge(&c, &values, false, cut) {
                        findings.push(f);
                    }
                    done.push(c);
                }
                Err(e) => missed.columns.push((c, e)),
            }
        }
        let mut out = Out::default();
        sample::report(&mut out, findings, &done, totals, &missed);
        Ok(out)
    });
    watch(s, task, &cancel).await
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn public_dirs() {
        let root = Path::new("/p");
        assert_eq!(public_dir(Path::new("/p/public/app.db"), Some(root)).as_deref(), Some("public"));
        assert_eq!(public_dir(Path::new("/p/data/app.db"), Some(root)), None);
        assert_eq!(public_dir(Path::new("/p/dist/x/app.sqlite"), Some(root)).as_deref(), Some("dist"));
        assert_eq!(public_dir(Path::new("/srv/www/site/db.sqlite"), None).as_deref(), Some("www"));
        assert_eq!(public_dir(Path::new("/Users/me/dist/db.sqlite"), None), None);
    }

    #[test]
    fn fk_cover() {
        let s = |v: &[&str]| v.iter().map(|x| (*x).to_owned()).collect::<Vec<_>>();
        assert!(covered(&s(&["a"]), &s(&["a", "b"])));
        assert!(covered(&s(&["a", "b"]), &s(&["b", "a"])));
        assert!(!covered(&s(&["b"]), &s(&["a", "b"])));
    }
}
