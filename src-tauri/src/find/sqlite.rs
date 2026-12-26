//! SQLite: one read-only handle of the file (`SQLITE_OPEN_READ_ONLY`, `query_only`), on a
//! blocking thread. The per-table limit and Stop interrupt the statement through the progress
//! handler.

#![deny(clippy::indexing_slicing, clippy::string_slice, clippy::unwrap_used, clippy::expect_used)]

use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Instant;

use rusqlite::{Connection, OpenFlags};

use super::relational::{plan, CatalogColumn};
use super::sql::{count_statements, qualified, sqlite_col, Lit};
use super::{stopped, unsearched, Emit, Event, Hit, HitKind, Request, LOCK_TIMEOUT, TABLE_TIMEOUT};
use crate::drivers::DbKind;
use crate::error::{DbError, DbResult};
use crate::store::config::ConnectionConfig;

fn err(e: rusqlite::Error) -> DbError {
    let interrupted = matches!(&e, rusqlite::Error::SqliteFailure(f, _) if f.code == rusqlite::ErrorCode::OperationInterrupted);
    let busy = matches!(&e, rusqlite::Error::SqliteFailure(f, _) if matches!(f.code, rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked));
    let code = match &e {
        rusqlite::Error::SqliteFailure(f, _) => Some(f.extended_code.to_string()),
        _ => None,
    };
    let mut d = DbError::query(e.to_string());
    d.code = if interrupted {
        Some("timeout".to_owned())
    } else if busy {
        Some("55P03".to_owned())
    } else {
        code
    };
    d
}

struct Handle {
    conn: Connection,
    /// Start of the running statement (ms since `epoch`), 0 = none.
    started: Arc<AtomicU64>,
    epoch: Instant,
    stop: Arc<AtomicBool>,
}

impl Handle {
    fn open(path: &str, stop: Arc<AtomicBool>) -> DbResult<Self> {
        if !Path::new(path).is_file() {
            return Err(DbError::connection(tr!(DRIVERS_DATABASE_FILE_NOT_FOUND_PATH, path)));
        }
        let mut conn = crate::drivers::sqlite::open_connection(Path::new(path), OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX)
            .map_err(|e| DbError::connection(tr!(DRIVERS_CANT_OPEN_DATABASE_FILE_PATH, path)).with_detail(e.to_string()))?;
        conn.execute_batch("PRAGMA query_only = ON").map_err(err)?;
        conn.busy_timeout(LOCK_TIMEOUT).map_err(err)?;
        let started = Arc::new(AtomicU64::new(0));
        let epoch = Instant::now();
        let (w, c) = (started.clone(), stop.clone());
        let limit = TABLE_TIMEOUT.as_millis() as u64;
        conn.progress_handler(
            1000,
            Some(move || {
                let s = w.load(Ordering::SeqCst);
                c.load(Ordering::Relaxed) || (s != 0 && (epoch.elapsed().as_millis() as u64).saturating_sub(s) > limit)
            }),
        )
        .map_err(err)?;
        Ok(Handle { conn, started, epoch, stop })
    }

    /// The rows of one statement as text (`None`: NULL or a blob).
    fn rows(&self, sql: &str, params: Vec<rusqlite::types::Value>) -> DbResult<Vec<Vec<Option<String>>>> {
        if self.stop.load(Ordering::Relaxed) {
            return Err(DbError::query("stopped").with_code("timeout"));
        }
        self.started.store((self.epoch.elapsed().as_millis() as u64).max(1), Ordering::SeqCst);
        let r = (|| {
            let mut st = self.conn.prepare(sql)?;
            let n = st.column_count();
            let mut q = st.query(rusqlite::params_from_iter(params))?;
            let mut out = Vec::new();
            while let Some(row) = q.next()? {
                let mut v = Vec::with_capacity(n);
                for i in 0..n {
                    let x: rusqlite::types::Value = row.get(i)?;
                    v.push(match x {
                        rusqlite::types::Value::Integer(i) => Some(i.to_string()),
                        rusqlite::types::Value::Real(f) => Some(f.to_string()),
                        rusqlite::types::Value::Text(t) => Some(t),
                        _ => None,
                    });
                }
                out.push(v);
            }
            Ok::<_, rusqlite::Error>(out)
        })();
        self.started.store(0, Ordering::SeqCst);
        r.map_err(err)
    }
}

fn value(l: &Lit) -> rusqlite::types::Value {
    match l {
        Lit::Int(i) => rusqlite::types::Value::Integer(*i),
        Lit::Text(t) | Lit::Decimal(t) | Lit::Date(t) | Lit::DateTime(t) | Lit::Uuid(t) => rusqlite::types::Value::Text(t.clone()),
    }
}

fn cell(r: &[Option<String>], i: usize) -> String {
    r.get(i).cloned().flatten().unwrap_or_default()
}

/// The whole search on a blocking thread; events go to `out`.
fn search(path: &str, req: &Request, stop: Arc<AtomicBool>, out: &dyn Fn(Event)) -> DbResult<()> {
    let h = Handle::open(path, stop.clone())?;
    let tables = h.rows("SELECT name FROM main.sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite\\_%' ESCAPE '\\' ORDER BY name", Vec::new())?;
    let mut rows = Vec::new();
    for t in tables {
        let name = cell(&t, 0);
        let cols = match h.rows("SELECT name, type FROM pragma_table_info(?1, 'main')", vec![rusqlite::types::Value::Text(name.clone())]) {
            Ok(c) => c,
            // A virtual table of a module this build doesn't have: no columns to search.
            Err(_) => continue,
        };
        for c in cols {
            let decl = cell(&c, 1);
            rows.push(CatalogColumn { schema: None, table: name.clone(), column: cell(&c, 0), col: sqlite_col(&decl), type_name: decl });
        }
    }
    let p = plan(DbKind::Sqlite, req, rows);
    out(Event::Plan { total: p.tables.len(), without_columns: p.without_columns, skipped_columns: p.skipped, skipped_more: p.skipped_more });
    for t in p.tables {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        out(Event::Checking { schema: None, table: t.name.clone() });
        let table = qualified(DbKind::Sqlite, Some("main"), &t.name);
        let mut counts = Vec::with_capacity(t.cols.len());
        let mut failed = None;
        for (sql, b) in count_statements(DbKind::Sqlite, &table, &t.cols) {
            match h.rows(&sql, b.values.iter().map(value).collect()) {
                Ok(r) => counts.extend(r.first().map(|row| row.iter().map(|c| c.as_deref().and_then(|s| s.parse::<u64>().ok()).unwrap_or(0)).collect::<Vec<_>>()).unwrap_or_default()),
                Err(e) => {
                    failed = Some(e);
                    break;
                }
            }
        }
        if stop.load(Ordering::Relaxed) {
            // Interrupted by Stop: not searched, and not a failure of the table.
            break;
        }
        match failed {
            Some(e) => out(Event::Done { schema: None, table: t.name.clone(), hits: Vec::new(), unsearched: Some(unsearched(None, &t.name, &e)) }),
            None => {
                let hits = t
                    .cols
                    .iter()
                    .zip(counts)
                    .filter(|(_, n)| *n > 0)
                    .map(|(c, n)| Hit { kind: HitKind::Column, schema: None, table: t.name.clone(), column: c.name.clone(), count: n, filter: c.cond.literal(DbKind::Sqlite), key: None })
                    .collect();
                out(Event::Done { schema: None, table: t.name.clone(), hits, unsearched: None });
            }
        }
    }
    Ok(())
}

pub async fn run(cfg: &ConnectionConfig, req: &Request, cancel: &AtomicBool, emit: Emit<'_>) -> DbResult<()> {
    let path = cfg.file_path.clone().unwrap_or_default();
    let stop = Arc::new(AtomicBool::new(false));
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Event>();
    let (req2, stop2) = (req.clone(), stop.clone());
    let job = crate::i18n::spawn_blocking(move || {
        let send = move |e: Event| {
            let _ = tx.send(e);
        };
        search(&path, &req2, stop2, &send)
    });
    tokio::pin!(job);
    let mut watching = true;
    loop {
        tokio::select! {
            Some(e) = rx.recv() => emit(e),
            r = &mut job => {
                while let Ok(e) = rx.try_recv() {
                    emit(e);
                }
                return r.map_err(|e| DbError::internal(e.to_string()))?;
            }
            _ = stopped(cancel), if watching => {
                stop.store(true, Ordering::Relaxed);
                watching = false;
            }
        }
    }
}
