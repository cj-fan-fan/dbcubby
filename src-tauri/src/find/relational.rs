//! PostgreSQL and MySQL: up to [`WORKERS`] connections of the search's own, each reading one
//! table at a time in a read-only transaction (PostgreSQL `SET LOCAL` only, so transaction
//! poolers are fine), every column counted in one pass.

#![deny(clippy::indexing_slicing, clippy::string_slice, clippy::unwrap_used, clippy::expect_used)]

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use super::sql::{count_statements, mysql_col, pg_col, qualified, Searched, Spec};
use super::{
    stopped, table_wanted, timed_out, unsearched, Emit, Event, Hit, HitKind, Request, Shape, SkippedColumn, LOCK_TIMEOUT,
    MARK, MAX_LISTED_COLUMNS, TABLE_TIMEOUT, WORKERS,
};
use crate::drivers::{AnyConnection, DbKind, RelationalConnection};
use crate::error::{DbError, DbResult, ErrorKind};
use crate::state::AppState;
use crate::transfer::sqlgen::quote;
use crate::value::Cell;

/// A table to search.
#[derive(Debug, Clone)]
pub struct Table {
    pub schema: Option<String>,
    pub name: String,
    pub cols: Vec<Searched>,
}

/// What the catalog says about one column.
pub struct CatalogColumn {
    pub schema: Option<String>,
    pub table: String,
    pub column: String,
    pub col: super::sql::Col,
    pub type_name: String,
}

/// The plan: tables with columns to search, and what was left out.
pub struct Plan {
    pub tables: Vec<Table>,
    pub without_columns: usize,
    pub skipped: Vec<SkippedColumn>,
    pub skipped_more: usize,
}

/// Groups catalog rows (in table order) into tables to search.
pub fn plan(dialect: DbKind, req: &Request, rows: Vec<CatalogColumn>) -> Plan {
    let shape = Shape::of(&req.value);
    let spec = Spec { dialect, mode: req.mode, case_sensitive: req.case_sensitive, value: &req.value, shape: &shape, kinds: &req.kinds };
    let only = super::patterns(&req.only);
    let skip = super::patterns(&req.skip);
    let mut out = Plan { tables: Vec::new(), without_columns: 0, skipped: Vec::new(), skipped_more: 0 };
    let mut cur: Option<Table> = None;
    let flush = |t: Option<Table>, out: &mut Plan| {
        if let Some(t) = t {
            if t.cols.is_empty() {
                out.without_columns += 1;
            } else {
                out.tables.push(t);
            }
        }
    };
    for r in rows {
        if !table_wanted(&only, &skip, r.schema.as_deref(), &r.table) {
            continue;
        }
        let same = cur.as_ref().is_some_and(|t| t.schema == r.schema && t.name == r.table);
        if !same {
            flush(cur.take(), &mut out);
            cur = Some(Table { schema: r.schema.clone(), name: r.table.clone(), cols: Vec::new() });
        }
        if r.col.kind().is_none() {
            if out.skipped.len() < MAX_LISTED_COLUMNS {
                out.skipped.push(SkippedColumn { schema: r.schema.clone(), table: r.table.clone(), column: r.column.clone(), type_name: r.type_name.clone() });
            } else {
                out.skipped_more += 1;
            }
            continue;
        }
        if let (Some(t), Some(cond)) = (cur.as_mut(), spec.cond(r.col, &quote(dialect, &r.column))) {
            t.cols.push(Searched { name: r.column, cond });
        }
    }
    flush(cur.take(), &mut out);
    out
}

fn text(row: &[Cell], i: usize) -> String {
    match row.get(i) {
        Some(Cell::Text(s)) => s.clone(),
        _ => String::new(),
    }
}

/// Runs `stmts` in one read-only transaction; each statement's rows. `cancel` (Stop): looked at
/// before each statement, so that none is sent once it is set; the transaction is
/// then rolled back and the error is [`stopped_error`].
pub async fn read_only(dialect: DbKind, rel: &dyn RelationalConnection, stmts: &[(String, Vec<crate::edit::Param>)], cancel: Option<&AtomicBool>) -> DbResult<Vec<Vec<Vec<Cell>>>> {
    let stop = || cancel.is_some_and(|c| c.load(Ordering::Relaxed));
    if stop() {
        return Err(stopped_error());
    }
    let begin = if dialect == DbKind::Postgres {
        format!(
            "BEGIN READ ONLY;\nSET LOCAL statement_timeout = {};\nSET LOCAL lock_timeout = {};\nSET LOCAL idle_in_transaction_session_timeout = 60000;\nSELECT current_setting('transaction_read_only')",
            TABLE_TIMEOUT.as_millis(),
            LOCK_TIMEOUT.as_millis()
        )
    } else {
        "START TRANSACTION READ ONLY".to_owned()
    };
    match rel.execute(&begin, 10).await {
        Ok(sets) if dialect == DbKind::Postgres => {
            // The transaction says itself that it is read-only before anything is read.
            let mode = sets.iter().rev().find(|s| s.is_query).and_then(|s| s.rows.first()).map(|r| text(r, 0));
            if mode.as_deref() != Some("on") {
                let _ = rel.execute("ROLLBACK", 0).await;
                return Err(DbError::internal("the search's transaction is not read-only"));
            }
        }
        Ok(_) => {}
        Err(e) => {
            let _ = rel.execute("ROLLBACK", 0).await;
            return Err(e);
        }
    }
    let mut out = Vec::with_capacity(stmts.len());
    for (sql, params) in stmts {
        if stop() {
            let _ = rel.execute("ROLLBACK", 0).await;
            return Err(stopped_error());
        }
        match rel.execute_params(sql, params.clone(), 1_000_000).await {
            Ok(mut sets) => out.push(if sets.is_empty() { Vec::new() } else { sets.swap_remove(0).rows }),
            Err(e) => {
                let _ = rel.execute("ROLLBACK", 0).await;
                return Err(e);
            }
        }
    }
    let _ = rel.execute("ROLLBACK", 0).await;
    Ok(out)
}

/// What [`read_only`] returns when Stop was pressed before a statement (never shown: the search
/// ends as stopped).
fn stopped_error() -> DbError {
    DbError::query("stopped".to_owned()).with_code("CANCELLED")
}

/// Session limits for MySQL (MariaDB has its own name for the statement limit).
async fn mysql_session(rel: &dyn RelationalConnection) -> DbResult<()> {
    let v = rel.text_rows("SELECT VERSION()").await?;
    let version = v.first().and_then(|r| r.first().cloned().flatten()).unwrap_or_default();
    let limit = if version.to_ascii_lowercase().contains("mariadb") {
        format!("SET SESSION max_statement_time = {}", TABLE_TIMEOUT.as_secs())
    } else {
        format!("SET SESSION max_execution_time = {}", TABLE_TIMEOUT.as_millis())
    };
    // Old servers without the setting: the client's own limit still applies.
    let _ = rel.execute(&limit, 0).await;
    let _ = rel.execute(&format!("SET SESSION lock_wait_timeout = {}", LOCK_TIMEOUT.as_secs()), 0).await;
    Ok(())
}

async fn open(state: &AppState, dialect: DbKind, conn_id: &str, database: &str) -> DbResult<AnyConnection> {
    let c = state.open_dedicated(conn_id, Some(database)).await?;
    if dialect == DbKind::Mysql {
        if let Err(e) = mysql_session(c.relational()?.as_ref()).await {
            close(&c).await;
            return Err(e);
        }
    }
    Ok(c)
}

async fn close(c: &AnyConnection) {
    let _ = tokio::time::timeout(Duration::from_secs(2), c.base().close()).await;
}

/// The catalog: every column of every table to search, in table order.
async fn catalog(dialect: DbKind, rel: &dyn RelationalConnection, database: &str, schema: Option<&str>) -> DbResult<Vec<CatalogColumn>> {
    let (sql, params) = if dialect == DbKind::Postgres {
        let mut sql = format!(
            "{MARK} SELECT n.nspname, c.relname, a.attname, COALESCE(bt.typname, t.typname), COALESCE(bt.typtype, t.typtype)::text, format_type(a.atttypid, a.atttypmod) \
             FROM pg_catalog.pg_class c \
             JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
             JOIN pg_catalog.pg_attribute a ON a.attrelid = c.oid AND a.attnum > 0 AND NOT a.attisdropped \
             JOIN pg_catalog.pg_type t ON t.oid = a.atttypid \
             LEFT JOIN pg_catalog.pg_type bt ON t.typtype = 'd' AND bt.oid = t.typbasetype \
             WHERE c.relkind IN ('r', 'p') \
             AND NOT EXISTS (SELECT 1 FROM pg_catalog.pg_inherits i WHERE i.inhrelid = c.oid) \
             AND n.nspname NOT IN ('pg_catalog', 'information_schema') AND n.nspname !~ '^pg_(toast|temp_)'"
        );
        let mut params = Vec::new();
        if let Some(s) = schema {
            sql.push_str(" AND n.nspname = $1::text");
            params.push(crate::edit::Param::Text(s.to_owned()));
        }
        sql.push_str(" ORDER BY 1, 2, a.attnum");
        (sql, params)
    } else {
        (
            format!(
                "{MARK} SELECT c.TABLE_NAME, c.COLUMN_NAME, c.DATA_TYPE, c.COLUMN_TYPE FROM information_schema.COLUMNS c \
                 JOIN information_schema.TABLES t ON t.TABLE_SCHEMA = c.TABLE_SCHEMA AND t.TABLE_NAME = c.TABLE_NAME \
                 WHERE c.TABLE_SCHEMA = ? AND t.TABLE_TYPE IN ('BASE TABLE', 'SYSTEM VERSIONED') \
                 ORDER BY c.TABLE_NAME, c.ORDINAL_POSITION"
            ),
            vec![crate::edit::Param::Text(database.to_owned())],
        )
    };
    let rows = read_only(dialect, rel, &[(sql, params)], None).await?.into_iter().next().unwrap_or_default();
    Ok(rows
        .iter()
        .map(|r| {
            if dialect == DbKind::Postgres {
                CatalogColumn { schema: Some(text(r, 0)), table: text(r, 1), column: text(r, 2), col: pg_col(&text(r, 3), &text(r, 4)), type_name: text(r, 5) }
            } else {
                CatalogColumn { schema: None, table: text(r, 0), column: text(r, 1), col: mysql_col(&text(r, 2)), type_name: text(r, 3) }
            }
        })
        .collect())
}

/// The database to search: the one asked for, the connection's, PostgreSQL's `postgres`.
pub fn database_of(dialect: DbKind, req: &Request, saved: Option<&str>) -> DbResult<String> {
    let db = req.database.clone().filter(|d| !d.is_empty()).or_else(|| saved.filter(|d| !d.is_empty()).map(str::to_owned));
    match (dialect, db) {
        (_, Some(d)) => Ok(d),
        (DbKind::Postgres, None) => Ok("postgres".to_owned()),
        _ => Err(DbError::config(trs!(FIND_NO_DATABASE))),
    }
}

pub async fn run(state: &AppState, dialect: DbKind, req: &Request, cancel: &AtomicBool, emit: Emit<'_>) -> DbResult<()> {
    let cfg = state.store.get(&req.conn_id).await?;
    let database = database_of(dialect, req, cfg.database.as_deref())?;
    let first = open(state, dialect, &req.conn_id, &database).await?;
    let rows = {
        let rel = first.relational()?.clone();
        match catalog(dialect, rel.as_ref(), &database, req.schema.as_deref().filter(|s| !s.is_empty())).await {
            Ok(r) => r,
            Err(e) => {
                close(&first).await;
                return Err(e);
            }
        }
    };
    let p = plan(dialect, req, rows);
    emit(Event::Plan { total: p.tables.len(), without_columns: p.without_columns, skipped_columns: p.skipped, skipped_more: p.skipped_more });
    let n = WORKERS.min(p.tables.len()).max(1);
    let queue = Arc::new(Mutex::new(p.tables.into_iter().collect::<VecDeque<_>>()));
    let mut first = Some(first);
    let workers = (0..n).map(|_| worker(state, dialect, &req.conn_id, &database, queue.clone(), first.take(), cancel, emit));
    futures_util::future::join_all(workers).await;
    Ok(())
}

enum Outcome {
    Counts(Vec<u64>),
    /// The table couldn't be read; `keep`: the connection is still fine.
    Failed(DbError, bool),
    Stopped,
}

#[allow(clippy::too_many_arguments)]
async fn worker(
    state: &AppState,
    dialect: DbKind,
    conn_id: &str,
    database: &str,
    queue: Arc<Mutex<VecDeque<Table>>>,
    mut conn: Option<AnyConnection>,
    cancel: &AtomicBool,
    emit: Emit<'_>,
) {
    loop {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        let Some(t) = queue.lock().unwrap_or_else(|e| e.into_inner()).pop_front() else {
            break;
        };
        emit(Event::Checking { schema: t.schema.clone(), table: t.name.clone() });
        if conn.is_none() {
            match open(state, dialect, conn_id, database).await {
                Ok(c) => conn = Some(c),
                Err(e) => {
                    emit(Event::Done { schema: t.schema.clone(), table: t.name.clone(), hits: Vec::new(), unsearched: Some(unsearched(t.schema.as_deref(), &t.name, &e)) });
                    continue;
                }
            }
            // Stop pressed while connecting: nothing is sent.
            if cancel.load(Ordering::Relaxed) {
                break;
            }
        }
        let Some(rel) = conn.as_ref().and_then(|c| c.relational().ok().cloned()) else {
            break;
        };
        match table(dialect, rel.as_ref(), &t, cancel).await {
            Outcome::Counts(counts) => {
                let hits = t
                    .cols
                    .iter()
                    .zip(counts)
                    .filter(|(_, n)| *n > 0)
                    .map(|(c, n)| Hit {
                        kind: HitKind::Column,
                        schema: t.schema.clone(),
                        table: t.name.clone(),
                        column: c.name.clone(),
                        count: n,
                        filter: c.cond.literal(dialect),
                        key: None,
                    })
                    .collect();
                emit(Event::Done { schema: t.schema.clone(), table: t.name.clone(), hits, unsearched: None });
            }
            Outcome::Failed(e, keep) => {
                emit(Event::Done { schema: t.schema.clone(), table: t.name.clone(), hits: Vec::new(), unsearched: Some(unsearched(t.schema.as_deref(), &t.name, &e)) });
                if !keep {
                    if let Some(c) = conn.take() {
                        close(&c).await;
                    }
                }
            }
            Outcome::Stopped => break,
        }
    }
    if let Some(c) = conn.take() {
        close(&c).await;
    }
}

/// One table under the time limit; Stop and the limit cancel the statement on the server
/// (PostgreSQL cancel request, MySQL `KILL QUERY`) while it is still running.
async fn table(dialect: DbKind, rel: &dyn RelationalConnection, t: &Table, cancel: &AtomicBool) -> Outcome {
    // Stop pressed before (while the worker connected or reconnected): nothing is
    // sent. Pressed later, the work sends nothing more (`read_only` looks before each statement)
    // and the one running is cancelled on the server.
    if cancel.load(Ordering::Relaxed) {
        return Outcome::Stopped;
    }
    let table = qualified(dialect, t.schema.as_deref(), &t.name);
    let stmts: Vec<(String, Vec<crate::edit::Param>)> = count_statements(dialect, &table, &t.cols).into_iter().map(|(sql, b)| (sql, b.params())).collect();
    let work = read_only(dialect, rel, &stmts, Some(cancel));
    tokio::pin!(work);
    // The server's own limit ends the statement at TABLE_TIMEOUT; this one is for a server
    // that doesn't (old MySQL) or doesn't answer.
    let limit = TABLE_TIMEOUT + Duration::from_secs(3);
    tokio::select! {
        r = &mut work => ended(r, cancel.load(Ordering::Relaxed), rel.gone().is_none()),
        _ = tokio::time::sleep(limit) => {
            let _ = tokio::time::timeout(Duration::from_secs(2), rel.cancel()).await;
            let _ = tokio::time::timeout(Duration::from_secs(2), &mut work).await;
            Outcome::Failed(timed_out(), false)
        }
        _ = stopped(cancel) => {
            // The statement running cancelled on the server; again while the work hasn't ended
            // (one sent at the very moment of the cancel may have missed it). The work itself
            // sends nothing more.
            let until = std::time::Instant::now() + Duration::from_secs(2);
            loop {
                let _ = tokio::time::timeout(Duration::from_secs(2), rel.cancel()).await;
                if tokio::time::timeout(Duration::from_millis(250), &mut work).await.is_ok() || std::time::Instant::now() >= until {
                    break;
                }
            }
            Outcome::Stopped
        }
    }
}

/// How a table's work ended. Stop pressed while it ran (`stopped`): not searched, and not a
/// failure of the table. The work sees the flag itself; when it did so before the `select!` above
/// noticed Stop, the table was listed as one that couldn't be searched (until 1.18.0).
fn ended(r: DbResult<Vec<Vec<Vec<Cell>>>>, stopped: bool, alive: bool) -> Outcome {
    match r {
        Ok(sets) => Outcome::Counts(sets.iter().flat_map(|rows| rows.first().map(|r| r.iter().map(count).collect::<Vec<_>>()).unwrap_or_default()).collect()),
        Err(_) if stopped => Outcome::Stopped,
        Err(e) => {
            let keep = e.kind != ErrorKind::Connection && alive;
            Outcome::Failed(e, keep)
        }
    }
}

fn count(c: &Cell) -> u64 {
    match c {
        Cell::Text(s) => s.trim().parse::<u64>().unwrap_or(0),
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 1.17.0's Windows walk (list 12): after Stop the panel said "4 of 13 searched" and
    /// "2 searched, 11 not": tables stopped half-way were listed as failed.
    #[test]
    fn a_table_stopped_half_way_did_not_fail() {
        assert!(matches!(ended(Err(stopped_error()), true, true), Outcome::Stopped));
        assert!(matches!(ended(Err(DbError::query("canceled by the server")), true, true), Outcome::Stopped));
        // Read to its end just before Stop: its counts are kept.
        assert!(matches!(ended(Ok(vec![vec![vec![Cell::Text("3".into())]]]), true, true), Outcome::Counts(n) if n == [3]));
        // Without Stop, an error is the table's.
        assert!(matches!(ended(Err(DbError::query("denied")), false, true), Outcome::Failed(_, true)));
        assert!(matches!(ended(Err(DbError::query("denied")), false, false), Outcome::Failed(_, false)));
    }
}
