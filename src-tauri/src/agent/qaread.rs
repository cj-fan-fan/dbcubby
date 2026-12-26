//! 问答 (1.14.0): running the statement the AI wrote — read-only, bounded, and working out
//! which result columns may go back to the AI.
//!
//! Everything here reuses the agent's read path (1.7.0): [`check_read`] on the text, then the
//! database's own read-only mechanism (PostgreSQL / MySQL `READ ONLY` transactions that are
//! always rolled back, SQLite opened read-only with the agent authorizer, MongoDB read API
//! calls only). On top of it:
//!
//! - the plan is looked at first and a statement that looks too big is not run
//!   ([`QA_SLOW`], unless the owner says run anyway);
//! - built-in PostgreSQL functions marked VOLATILE are refused unless on a short list;
//! - each result column gets a flag: may its values go to the AI (「让 AI 看结果」)? A column
//!   traced to a real, non-sensitive table column may; a computed one only when the whole
//!   statement read no sensitive column, which the database tells (PostgreSQL's
//!   `EXPLAIN VERBOSE` output lists, MySQL's `used_columns`, SQLite's authorizer). Anything
//!   unclear counts as sensitive.
//!
//! The owner sees every value: the flags only decide what is sent.

#![deny(clippy::indexing_slicing, clippy::unwrap_used, clippy::expect_used)]

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures_util::TryStreamExt;
use mongodb::bson::{doc, Bson, Document};
use serde::Serialize;
use serde_json::{json, Value as Json};

use super::access::{suggests_sensitive, ConnAccess};
use super::conns::Conns;
use super::guard::mongo::{check_statement, check_value, ReadOp};
use super::mongoexpr::{converts_to_text, hide_objects_as_text, made_name, objects_become_text, server_major, unknown_operator, Part};
use super::mongoviews::{Catalog, Rules};
use super::guard::sql::{called_functions, check_read, lex, mysql_readings, refused_function, Backslash, Dialect, Token, PG_SECRET_RELATIONS};
use super::sensitive::{hidden_columns, shown, SensitiveSet, Source, HIDDEN};
use super::sqltools::{
    advisory_locks, column_sources, dialect, explain_target, is_timeout, meta, mysql_first_routine, mysql_routines,
    pg_calls, pg_plan, release_new_advisory_locks, rules_seen, text, READ_SAVEPOINT,
};
use super::{denied, deny, DENIED};
use crate::drivers::{AnyConnection, DbKind, RelationalConnection};
use crate::edit::Param;
use crate::error::{DbError, DbResult};
use crate::state::AppState;
use crate::store::config::ConnectionConfig;
use crate::value::{Cell, ColumnMeta, QueryResult, ValueKind};

/// The plan said the statement may be slow: not run.
pub const QA_SLOW: &str = "QA_SLOW";
/// Ran past the time limit and was stopped on the server.
pub const QA_TIMEOUT: &str = "QA_TIMEOUT";
/// Not run on its own: it waits for the owner's 「运行」 (the message says why — a function
/// defined in the database, production, auto-run off).
pub const QA_CONFIRM: &str = "QA_CONFIRM";
/// Not a statement 问答 runs (writes, or anything the read check refuses): `AGENT_DENIED`.
pub const QA_REFUSED: &str = DENIED;

/// Built-in PostgreSQL VOLATILE functions a question may use: they only read the clock or
/// make random numbers / ids. Every other built-in VOLATILE function is refused (they lock,
/// signal, write files or logs, change settings, advance sequences…).
const PG_VOLATILE_OK: &[&str] = &[
    "random",
    "random_normal",
    "clock_timestamp",
    "timeofday",
    "gen_random_uuid",
    "uuidv4",
    "uuidv7",
    "uuid_generate_v4",
    "uuid_generate_v1",
    "statement_timestamp",
    "transaction_timestamp",
    "now",
];

/// Limits of one run.
#[derive(Debug, Clone, Copy)]
pub struct QaLimits {
    pub timeout: Duration,
    pub max_rows: usize,
    /// PostgreSQL total cost / MySQL `query_cost` above which the statement isn't run.
    pub max_cost: f64,
    /// Estimated rows read above which the statement isn't run.
    pub max_est_rows: f64,
}

impl Default for QaLimits {
    fn default() -> Self {
        Self { timeout: Duration::from_secs(10), max_rows: 1000, max_cost: 1_000_000.0, max_est_rows: 10_000_000.0 }
    }
}

/// What the plan said, for 「这个查询可能很慢」.
#[derive(Debug, Clone, Default, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Estimate {
    pub cost: Option<f64>,
    pub rows: Option<f64>,
    /// Two big inputs joined without a condition.
    pub cartesian: bool,
    /// MongoDB: a whole-collection scan.
    pub full_scan: bool,
    /// Why it counts as slow: `cost`, `rows`, `cartesian`, `fullScan`; empty: not slow.
    pub reason: String,
}

impl Estimate {
    fn judge(mut self, l: &QaLimits) -> Self {
        self.reason = if self.cartesian {
            "cartesian".into()
        } else if self.cost.is_some_and(|c| c > l.max_cost) {
            "cost".into()
        } else if self.rows.is_some_and(|r| r > l.max_est_rows) {
            "rows".into()
        } else if self.full_scan {
            "fullScan".into()
        } else {
            String::new()
        };
        self
    }

    pub fn slow(&self) -> bool {
        !self.reason.is_empty()
    }

    fn error(&self) -> DbError {
        let mut e = DbError::query(trs!(QA_MAY_BE_SLOW)).with_code(QA_SLOW);
        e.data = Some(Box::new(json!(self)));
        e
    }
}

/// Why none of a result goes to the AI, said to the owner under it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum AllHidden {
    /// The query makes a field, an object key or a variable of a sensitive name, or keys
    /// worked out at run time ([`made_name`], the same rule as the AI tools').
    MadeName,
}

/// One run's result.
#[derive(Debug, Clone)]
pub struct QaOut {
    pub result: QueryResult,
    /// Per column: its values never go to the AI.
    pub ai_hidden: Vec<bool>,
    /// Why columns are hidden beyond their marks (a check that couldn't be done, a view whose
    /// definition can't be seen), for the owner.
    pub ai_hidden_why: Vec<String>,
    /// Why every column is hidden from the AI, when the owner is told.
    pub all_hidden: Option<AllHidden>,
    /// Per column (MongoDB 8, with anything marked): text made of whole objects, shown as
    /// `[已隐藏]` ([`hide_objects_as_text`]); never goes to the AI either. Empty: none.
    pub objects_as_text: Vec<bool>,
    /// More rows than shown.
    pub truncated: bool,
    pub elapsed_ms: f64,
    pub estimate: Option<Estimate>,
    /// What the byte limits did.
    pub cut: Cut,
}

/// What a run needs.
pub struct QaRun<'a> {
    pub state: &'a AppState,
    pub conns: &'a Conns,
    pub cfg: &'a ConnectionConfig,
    /// PostgreSQL / MySQL / MongoDB database; ignored for SQLite.
    pub database: Option<&'a str>,
    pub limits: QaLimits,
    /// Columns / fields whose values never go to the AI.
    pub ai_sens: &'a SensitiveSet,
    /// Look at the plan first and don't run what looks too big.
    pub check_plan: bool,
    /// The owner clicked 运行 (or 仍然运行): a statement that calls a function defined in
    /// the database may run. Without it such a statement is not run ([`QA_CONFIRM`]).
    pub confirmed: bool,
    /// Set while the statement runs, so 停止 can cancel it on the server.
    pub running: &'a std::sync::Mutex<Option<AnyConnection>>,
}

/// Tests only: session settings run on 问答's MySQL connections of one connection id right
/// after they are taken (the review's `sql_mode` with `NO_BACKSLASH_ESCAPES` / `ANSI_QUOTES`,
/// without changing the shared server's global setting). Empty in the app.
static TEST_SESSION_SQL: std::sync::Mutex<Vec<(String, String)>> = std::sync::Mutex::new(Vec::new());

#[doc(hidden)]
pub fn set_test_session_sql(conn_id: &str, sql: &str) {
    let mut v = TEST_SESSION_SQL.lock().unwrap_or_else(|e| e.into_inner());
    v.retain(|(id, _)| id != conn_id);
    v.push((conn_id.to_owned(), sql.to_owned()));
}

async fn test_session_setup(rel: &dyn RelationalConnection, conn_id: &str) -> DbResult<()> {
    let sql = TEST_SESSION_SQL.lock().unwrap_or_else(|e| e.into_inner()).iter().find(|(id, _)| id == conn_id).map(|(_, s)| s.clone());
    if let Some(sql) = sql {
        rel.execute(&sql, 0).await?;
    }
    Ok(())
}

/// One statement however the server reads quotes (MySQL `NO_BACKSLASH_ESCAPES` /
/// `ANSI_QUOTES`, PostgreSQL `standard_conforming_strings = off`): what the AI wrote goes to
/// the database only when every reading sees a single statement.
fn one_statement(kind: DbKind, src: &str) -> DbResult<()> {
    match crate::explain::statement::count_every_reading(kind, src) {
        Ok(n) if n <= 1 => Ok(()),
        _ => Err(denied(super::guard::sql::Rejection::new(tras!(AGENT_MCP_ONLY_ONE_STATEMENT_CAN_RUN)))),
    }
}

/// Only plain queries: no EXPLAIN / SHOW / PRAGMA / DESCRIBE in 问答.
fn qa_first_ok(first: &str) -> bool {
    matches!(first, "SELECT" | "WITH" | "VALUES" | "TABLE")
}

/// Checks the text alone (no database): what the AI wrote is one read-only statement 问答
/// may run. MongoDB statements are mongo shell (`db.c.find(…)` / `aggregate([…])`).
pub fn check_text(kind: DbKind, src: &str) -> DbResult<()> {
    match kind {
        DbKind::Mongodb => check_mongo(src).map(|_| ()),
        DbKind::Redis => Err(DbError::unsupported(trs!(QA_REDIS_NOT_SUPPORTED)).with_code("QA_REDIS")),
        _ => {
            let c = check_read(dialect(kind), src).map_err(denied)?;
            if !qa_first_ok(&c.first) {
                return Err(denied(super::guard::sql::Rejection::new(trs!(QA_ONLY_PLAIN_QUERIES))));
            }
            one_statement(kind, src)
        }
    }
}

/// Stages a question's pipeline may use. Admin stages (`$currentOp`, `$listSessions`,
/// `$collStats`, `$indexStats`, `$planCacheStats`…) and writing ones are not on the list.
const MONGO_STAGES: &[&str] = &[
    "$match", "$project", "$group", "$sort", "$limit", "$skip", "$unwind", "$lookup", "$addFields",
    "$set", "$unset", "$count", "$facet", "$bucket", "$bucketAuto", "$sortByCount", "$replaceRoot",
    "$replaceWith", "$sample", "$graphLookup", "$unionWith", "$densify", "$fill", "$setWindowFields",
];

fn check_mongo(src: &str) -> DbResult<ReadOp> {
    let op = check_statement(src).map_err(denied)?;
    let refuse = |m: String| deny(m, tras!(AGENT_MCP_PICK_ANOTHER_FIELD));
    match &op {
        ReadOp::Find { filter, projection, sort, .. } => {
            check_value(filter).map_err(denied)?;
            if let Some(p) = projection {
                check_value(p).map_err(denied)?;
            }
            if let Some(s) = sort {
                check_value(s).map_err(denied)?;
            }
        }
        ReadOp::Aggregate { pipeline, .. } => {
            check_value(&Json::Array(pipeline.clone())).map_err(denied)?;
            for st in pipeline {
                let name = st.as_object().and_then(|o| o.keys().next()).cloned().unwrap_or_default();
                if !MONGO_STAGES.contains(&name.as_str()) || st.as_object().is_none_or(|o| o.len() != 1) {
                    return Err(refuse(tra!(AGENT_MCP_READ_ONLY_QUERIES_CANT_USE, k = name)));
                }
                // Stages nested in $facet / $lookup / $unionWith pipelines too.
                nested_stages_ok(st).map_err(refuse)?;
            }
            // Collections read in by $lookup / $graphLookup / $unionWith (nested ones too):
            // the same system-collection rule as the collection queried.
            let mut colls = Vec::new();
            mongo_joined(&Json::Array(pipeline.clone()), &mut colls, 0).map_err(|stage| {
                DbError::query(tr!(QA_MONGO_OTHER_DB_STAGE, stage)).with_code(QA_REFUSED)
            })?;
            if let Some(c) = colls.iter().find(|c| mongo_system(c)) {
                return Err(DbError::query(tr!(QA_MONGO_SYSTEM_COLL, collection = c)).with_code(QA_REFUSED));
            }
        }
        ReadOp::Count { filter, .. } | ReadOp::Distinct { filter, .. } => check_value(filter).map_err(denied)?,
        _ => return Err(denied(super::guard::sql::Rejection::new(trs!(QA_ONLY_PLAIN_QUERIES)))),
    }
    Ok(op)
}

/// A system collection (`system.users`, `system.js`, …): never read.
fn mongo_system(c: &str) -> bool {
    c.trim().to_ascii_lowercase().starts_with("system.")
}

/// The collections `$lookup` / `$graphLookup` (`from`) and `$unionWith` (a name or `coll`)
/// read in, at any depth (`$facet`, nested `pipeline`s). `Err(stage)`: one names another
/// database (`from: {db, coll}`) or isn't a plain name.
fn mongo_joined(v: &Json, out: &mut Vec<String>, depth: usize) -> Result<(), String> {
    if depth > 64 {
        return Err("$lookup".into());
    }
    match v {
        Json::Object(m) => {
            for (k, x) in m {
                let named = match k.as_str() {
                    "$lookup" | "$graphLookup" => x.get("from"),
                    "$unionWith" => match x {
                        Json::String(_) => Some(x),
                        _ => x.get("coll"),
                    },
                    _ => None,
                };
                match (k.as_str(), named) {
                    ("$lookup" | "$graphLookup" | "$unionWith", Some(Json::String(c))) => out.push(c.clone()),
                    // `$lookup` without `from` (a pipeline over $documents) reads nothing else.
                    ("$lookup", None) => {}
                    ("$lookup" | "$graphLookup" | "$unionWith", _) => return Err(k.clone()),
                    _ => {}
                }
                mongo_joined(x, out, depth + 1)?;
            }
            Ok(())
        }
        Json::Array(a) => a.iter().try_for_each(|x| mongo_joined(x, out, depth + 1)),
        _ => Ok(()),
    }
}

fn nested_stages_ok(v: &Json) -> Result<(), String> {
    match v {
        Json::Object(m) => {
            for (k, x) in m {
                if k == "pipeline" {
                    if let Json::Array(stages) = x {
                        for st in stages {
                            let name = st.as_object().and_then(|o| o.keys().next()).cloned().unwrap_or_default();
                            if !MONGO_STAGES.contains(&name.as_str()) {
                                return Err(tra!(AGENT_MCP_READ_ONLY_QUERIES_CANT_USE, k = name));
                            }
                        }
                    }
                }
                if k.starts_with('$') && k != "$facet" && k != "$lookup" && k != "$unionWith" && k.len() > 1 && MONGO_ADMIN.contains(&k.as_str()) {
                    return Err(tra!(AGENT_MCP_READ_ONLY_QUERIES_CANT_USE, k));
                }
                nested_stages_ok(x)?;
            }
            Ok(())
        }
        Json::Array(a) => a.iter().try_for_each(nested_stages_ok),
        _ => Ok(()),
    }
}

const MONGO_ADMIN: &[&str] = &[
    "$currentOp", "$listSessions", "$listLocalSessions", "$collStats", "$indexStats", "$planCacheStats",
    "$listSearchIndexes", "$documents", "$changeStream", "$listCatalog", "$shardedDataDistribution",
];

/// Runs `src` the 问答 way. Errors: [`QA_REFUSED`] (with the agent's reason), [`QA_SLOW`]
/// (`data` = the [`Estimate`]), [`QA_TIMEOUT`], or the database's own error.
pub async fn run(r: &QaRun<'_>, src: &str) -> DbResult<QaOut> {
    match r.cfg.kind {
        DbKind::Postgres | DbKind::Mysql => run_server(r, src).await,
        DbKind::Sqlite => run_sqlite(r, src).await,
        DbKind::Mongodb => run_mongo(r, src).await,
        DbKind::Redis => Err(DbError::unsupported(trs!(QA_REDIS_NOT_SUPPORTED)).with_code("QA_REDIS")),
    }
}

fn timeout_error(l: &QaLimits) -> DbError {
    DbError::query(tr!(QA_QUERY_RAN_OVER_SECONDS, seconds = l.timeout.as_secs())).with_code(QA_TIMEOUT)
}

/// A value longer than this is cut (and marked) before it is kept.
pub const CELL_MAX_BYTES: usize = 64 * 1024;
/// Reading stops once the rows read add up to this much (values counted whole, as read).
pub const RESULT_MAX_BYTES: usize = 16 * 1024 * 1024;

/// What the byte limits did to a result.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Cut {
    /// Reading stopped at [`RESULT_MAX_BYTES`]: only the rows before are shown.
    pub bytes_capped: bool,
    /// Values cut to [`CELL_MAX_BYTES`].
    pub cells_cut: usize,
}

fn cell_bytes(c: &Cell) -> usize {
    match c {
        Cell::Null => 1,
        Cell::Text(t) => t.len() + 1,
        Cell::Blob { blob } => blob.len + 1,
    }
}

/// Cuts a value over [`CELL_MAX_BYTES`] and says so at its end.
fn cut_cell(c: &mut Cell) -> bool {
    let Cell::Text(t) = c else { return false };
    if t.len() <= CELL_MAX_BYTES {
        return false;
    }
    let total = t.len();
    let mut end = CELL_MAX_BYTES;
    while end > 0 && !t.is_char_boundary(end) {
        end -= 1;
    }
    t.truncate(end);
    t.push_str(&tr!(QA_CELL_CUT, kb = total / 1024));
    true
}

/// Counts the bytes of `rows` as they come in, cutting long values; stops taking rows once
/// the total reaches [`RESULT_MAX_BYTES`]. Returns false when it stopped.
fn take_rows(into: &mut Vec<Vec<Cell>>, rows: Vec<Vec<Cell>>, bytes: &mut usize, cut: &mut Cut) -> bool {
    for mut row in rows {
        *bytes += row.iter().map(cell_bytes).sum::<usize>();
        cut.cells_cut += row.iter_mut().map(cut_cell).filter(|c| *c).count();
        into.push(row);
        if *bytes >= RESULT_MAX_BYTES {
            cut.bytes_capped = true;
            return false;
        }
    }
    true
}

/// Reads at most `max_rows + 1` rows in batches sized from what has been read so far (the
/// first row alone), so a result of big values stops near [`RESULT_MAX_BYTES`] instead of
/// being loaded whole. What is left unread is dropped with the connection's next statement
/// (PostgreSQL cancels a large leftover on the server).
async fn read_rows(rel: &Arc<dyn RelationalConnection>, kind: DbKind, sql: &str, max_rows: usize) -> DbResult<(QueryResult, Cut)> {
    let want = max_rows + 1;
    let first = match kind {
        DbKind::Sqlite => rel.execute(sql, 1).await,
        DbKind::Mysql => match rel.execute_params(sql, vec![], 1).await {
            Err(e) if crate::drivers::mysql::error_number(&e) == Some(1295) => rel.execute(sql, 1).await,
            r => r,
        },
        _ => rel.execute_params(sql, vec![], 1).await,
    }?;
    let mut res = first.into_iter().last().unwrap_or_default();
    let mut cut = Cut::default();
    let mut bytes = 0usize;
    let rows = std::mem::take(&mut res.rows);
    let mut going = take_rows(&mut res.rows, rows, &mut bytes, &mut cut);
    while going && res.has_more && res.rows.len() < want {
        let avg = (bytes / res.rows.len().max(1)).max(1);
        let batch = ((RESULT_MAX_BYTES - bytes.min(RESULT_MAX_BYTES)) / avg).clamp(1, 500).min(want - res.rows.len());
        let more = rel.fetch_more(batch).await?;
        res.has_more = more.has_more;
        going = take_rows(&mut res.rows, more.rows, &mut bytes, &mut cut);
    }
    if cut.bytes_capped {
        res.has_more = true;
    }
    Ok((res, cut))
}

/// Runs the statement with a backstop: past the timeout (plus a margin — the database should
/// stop it first) it is cancelled on the server while its future is still alive.
async fn bounded(rel: &Arc<dyn RelationalConnection>, kind: DbKind, sql: &str, max_rows: usize, l: &QaLimits) -> DbResult<(QueryResult, Cut)> {
    let backstop = l.timeout + Duration::from_secs(if kind == DbKind::Sqlite { 1 } else { 5 });
    let run = read_rows(rel, kind, sql, max_rows);
    tokio::pin!(run);
    tokio::select! {
        r = &mut run => r.map_err(|e| if is_timeout(&e) { timeout_error(l) } else { e }),
        _ = tokio::time::sleep(backstop) => {
            let _ = rel.cancel().await;
            let _ = tokio::time::timeout(Duration::from_secs(3), &mut run).await;
            Err(timeout_error(l))
        }
    }
}

fn truncate(mut res: QueryResult, max: usize) -> (QueryResult, bool) {
    let more = res.has_more || res.rows.len() > max;
    res.rows.truncate(max);
    res.has_more = more;
    (res, more)
}

// ---------------------------------------------------------------------------------------
// PostgreSQL / MySQL
// ---------------------------------------------------------------------------------------

async fn run_server(r: &QaRun<'_>, src: &str) -> DbResult<QaOut> {
    let kind = r.cfg.kind;
    let checked = check_read(dialect(kind), src).map_err(denied)?;
    if !qa_first_ok(&checked.first) {
        return Err(denied(super::guard::sql::Rejection::new(trs!(QA_ONLY_PLAIN_QUERIES))));
    }
    one_statement(kind, src)?;
    run_server_checked(r, Checked { sql: checked.sql, tokens: checked.tokens }).await
}

/// A statement past the text check.
struct Checked {
    sql: String,
    tokens: Vec<Token>,
}

/// Tests only: runs `sql` on PostgreSQL / MySQL the 问答 way — the same
/// connection, read-only transaction, plan step and limits — but without the text check, so a
/// test can show that a write the text check would have caught is stopped by the database
/// itself. No command or other code calls it.
#[doc(hidden)]
pub async fn run_unchecked_for_tests(r: &QaRun<'_>, sql: &str) -> DbResult<QaOut> {
    let d = dialect(r.cfg.kind);
    let bs = if r.cfg.kind == DbKind::Mysql { Backslash::Escapes } else { Backslash::Literal };
    let tokens = lex(sql, d, bs).map_err(|_| DbError::query("lex"))?;
    run_server_checked(r, Checked { sql: sql.to_owned(), tokens }).await
}

/// The reading connection of a 问答 run or write estimate. Not on MariaDB, where AI tools read
/// but 问答 doesn't yet: its plans, which decide what runs by itself, read differently there.
async fn qa_slot(r: &QaRun<'_>) -> DbResult<std::sync::Arc<super::conns::Slot>> {
    let slot = r.conns.get(r.state, r.cfg, &ConnAccess::default(), r.database, false, r.limits.timeout).await?;
    if slot.mariadb {
        return Err(DbError::unsupported(tras!(AGENT_MCP_QA_NOT_ON_MARIADB)).with_code(super::conns::MARIADB_NOT_READ));
    }
    Ok(slot)
}

async fn run_server_checked(r: &QaRun<'_>, checked: Checked) -> DbResult<QaOut> {
    let kind = r.cfg.kind;
    system_database(kind, r.database)?;
    let slot = qa_slot(r).await?;
    let rel = match &slot.conn {
        AnyConnection::Relational(x) => x.clone(),
        _ => return Err(DbError::internal("not relational")),
    };
    let _g = slot.gate.lock().await;
    let _busy = slot.running();
    *r.running.lock().unwrap_or_else(|e| e.into_inner()) = Some(slot.conn.clone());
    test_session_setup(rel.as_ref(), &r.cfg.id).await?;
    let ms = r.limits.timeout.as_millis();
    let savepoint = format!("{READ_SAVEPOINT}_{}", uuid::Uuid::new_v4().simple());
    let mut locks_before: Option<Vec<String>> = None;
    if kind == DbKind::Postgres {
        rel.execute("BEGIN READ ONLY", 0).await?;
        let locals = [
            format!("SET LOCAL statement_timeout = {ms}"),
            "SET LOCAL lock_timeout = 2000".to_owned(),
            "SET LOCAL idle_in_transaction_session_timeout = 60000".to_owned(),
        ];
        for s in locals {
            if let Err(e) = rel.execute(&s, 0).await {
                let _ = rel.execute("ROLLBACK", 0).await;
                return Err(e);
            }
        }
        if slot.pooled {
            let before = async {
                let held = advisory_locks(rel.as_ref()).await?;
                rel.execute(&format!("SAVEPOINT {savepoint}"), 0).await?;
                Ok::<_, DbError>(held)
            }
            .await;
            match before {
                Ok(h) => locks_before = Some(h),
                Err(e) => {
                    let _ = rel.execute("ROLLBACK", 0).await;
                    return Err(e);
                }
            }
        }
    } else {
        rel.execute(&format!("SET SESSION max_execution_time = {ms}"), 0).await?;
        rel.execute("SET SESSION lock_wait_timeout = 5", 0).await?;
        rel.execute("START TRANSACTION READ ONLY", 0).await?;
    }
    let work = async {
        // MySQL / MariaDB: the marks of every database the statement reads, not only of the one
        // 问答 is on (a connection reads every database the account may).
        // What can't be checked to the end (views too deep, too much to look up) still runs for
        // the owner; none of its result goes to the AI.
        let (sens, names, view_calls, unchecked) = match kind {
            DbKind::Postgres => (r.ai_sens.clone(), r.ai_sens.names(r.database), None, None),
            _ => match super::sqltools::mysql_read_sens(r.ai_sens, rel.as_ref(), r.database, &checked.tokens).await {
                Ok((sens, names, calls)) => (sens, names, calls, None),
                Err(e) if e.code.as_deref() == Some(super::DENIED) => (r.ai_sens.clone(), r.ai_sens.names_in(None), None, Some(e.message)),
                Err(e) => return Err(e),
            },
        };
        let (estimate, uses_sensitive, session_sql) = match kind {
            DbKind::Postgres => pg_before(r, rel.as_ref(), &checked.sql, &checked.tokens).await?,
            _ => mysql_before(r, rel.as_ref(), &checked.sql, &checked.tokens, &names).await?,
        };
        if r.check_plan && estimate.slow() {
            return Err(estimate.error());
        }
        let started = Instant::now();
        let (res, cut) = bounded(&rel, kind, &checked.sql, r.limits.max_rows, &r.limits).await?;
        let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
        // A view over a function of the database, with sensitive columns: the function may read
        // one inside.
        let all = |why: String| (vec![true; res.columns.len()], vec![why]);
        let (ai_hidden, ai_hidden_why) = if let Some(reason) = unchecked {
            all(tra!(QA_AI_HIDDEN_UNCHECKED, reason))
        } else if let Err(why) = session_sql {
            all(why)
        } else if let Some((view, name)) = view_calls {
            all(tra!(QA_AI_HIDDEN_VIEW_CALLS, view, name))
        } else if json_key_sensitive(&checked.sql, &checked.tokens, &names) {
            all(tras!(QA_AI_HIDDEN_JSON_KEY).to_owned())
        } else {
            ai_hidden_sql(r, &sens, rel.as_ref(), &res, &checked.tokens, uses_sensitive).await
        };
        let (res, truncated) = truncate(res, r.limits.max_rows);
        Ok::<_, DbError>(QaOut { result: res, ai_hidden, ai_hidden_why, all_hidden: None, objects_as_text: Vec::new(), truncated, elapsed_ms, estimate: Some(estimate), cut })
    };
    let out = work.await;
    let mut failed = None;
    if let Some(before) = &locks_before {
        failed = async {
            if out.is_err() {
                rel.execute(&format!("ROLLBACK TO SAVEPOINT {savepoint}"), 0).await?;
            }
            release_new_advisory_locks(rel.as_ref(), before).await
        }
        .await
        .err();
    }
    let rolled = rel.execute("ROLLBACK", 0).await.err();
    // 问答's own connection (not behind a pooler, never shared with a query tab): whatever
    // session-level advisory lock the statement took — a function marked STABLE / IMMUTABLE
    // can take one, also while EXPLAIN folds its constant arguments — goes now. Behind a
    // pooler the new ones were released inside the transaction above.
    if kind == DbKind::Postgres && !slot.pooled && rolled.is_none() {
        failed = failed.or(rel.execute("SELECT pg_catalog.pg_advisory_unlock_all()", 0).await.err());
    }
    *r.running.lock().unwrap_or_else(|e| e.into_inner()) = None;
    if rolled.is_some() || failed.is_some() {
        // Not sure what state the session is in: start over next time.
        r.conns.forget(Some(&r.cfg.id)).await;
    }
    out
}

// ---------------------------------------------------------------------------------------
// Statements that change data: how many rows (never run)
// ---------------------------------------------------------------------------------------

/// About how many rows a statement that changes data would touch, from the database's plan,
/// without running it: PostgreSQL `EXPLAIN` (no ANALYZE) inside a read-only transaction with
/// the time limit, after making sure it calls no function defined in the database (EXPLAIN
/// runs IMMUTABLE ones), advisory locks released afterwards; MySQL `EXPLAIN` (it refuses
/// EXPLAIN of a write inside a read-only transaction, error 1792) with a lock wait limit and
/// no stored functions; MongoDB `countDocuments` with `maxTimeMS`. `Ok(None)`: can't tell
/// (SQLite, several statements, DDL, anything unclear) — never 0 for "don't know".
pub async fn write_estimate(r: &QaRun<'_>, src: &str) -> DbResult<Option<WriteRows>> {
    let exact = |n: Option<f64>| n.map(|rows| WriteRows { rows, upper: false });
    match r.cfg.kind {
        DbKind::Postgres => sql_write_estimate(r, src).await.map(exact),
        DbKind::Mysql => mysql_write_estimate(r, src).await,
        DbKind::Mongodb => mongo_write_estimate(r, src).await.map(exact),
        _ => Ok(None),
    }
}

/// About how many rows a write touches. `upper`: only the rows the plan reads, the most it can
/// change (MySQL when the share its condition keeps couldn't be worked out: 「最多大约」).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WriteRows {
    pub rows: f64,
    pub upper: bool,
}

/// A side-effect function (locks, sleeps, files…, MariaDB's sequence functions) or sequence
/// syntax (`NEXT VALUE FOR`) under any of the readings.
fn mysql_refused_in(readings: &[Vec<Token>]) -> bool {
    readings.iter().any(|t| {
        called_functions(t).iter().any(|n| refused_function(Dialect::Mysql, n).is_some())
            || super::guard::sql::mysql_sequence_syntax(t).is_some()
    })
}

/// A function or procedure defined in the database, named under any of the readings.
async fn mysql_routines_in(rel: &dyn RelationalConnection, readings: &[Vec<Token>]) -> DbResult<bool> {
    for t in readings {
        if !mysql_routines(rel, t).await?.is_empty() {
            return Ok(true);
        }
    }
    Ok(false)
}

/// MySQL: the statement's plan on a connection of its own (MySQL refuses EXPLAIN of a write in
/// a read-only transaction, error 1792), then the filter probe for a single-table DELETE /
/// UPDATE. When the probe doesn't run, the rows read are the most it can change.
async fn mysql_write_estimate(r: &QaRun<'_>, src: &str) -> DbResult<Option<WriteRows>> {
    // One statement under every quote reading, then sent as one prepared statement, which the
    // server itself refuses to make two of.
    if one_statement(DbKind::Mysql, src).is_err() {
        return Ok(None);
    }
    let Ok(tokens) = lex(src, Dialect::Mysql, Backslash::Escapes) else { return Ok(None) };
    let stmts = super::guard::sql::statements(&tokens);
    let [stmt] = stmts.as_slice() else { return Ok(None) };
    let Some(first) = super::guard::sql::first_keyword(stmt) else { return Ok(None) };
    if !estimable(&first) {
        return Ok(None);
    }
    let (Some(a), Some(b)) = (stmt.first(), stmt.last()) else { return Ok(None) };
    let Some(sql) = src.get(a.start..b.end) else { return Ok(None) };
    // Side-effect functions (locks, sleeps, files) and stored functions: MySQL may work out
    // constant parts while planning. Under every reading: `'x\' OR f() -- '` hides f in a
    // string only while backslashes escape. Can't tell.
    let Some(readings) = mysql_readings(sql) else { return Ok(None) };
    if mysql_refused_in(&readings) {
        return Ok(None);
    }
    let conn = r.state.open_dedicated(&r.cfg.id, r.database).await?;
    let rel = conn.relational()?;
    let out = async {
        // MariaDB: no estimate. Its plans read differently, and its optimizer works out
        // subqueries while planning, outside any transaction here (a sequence behind a view
        // would move).
        if conn.base().server_version().await.is_ok_and(|v| v.starts_with("MariaDB")) {
            return Ok(None);
        }
        // Nor on a server not recognised as MySQL (EXPLAIN may run parts of it).
        if super::flavor::identify(rel.as_ref()).await != super::flavor::Flavor::Mysql {
            return Ok(None);
        }
        test_session_setup(rel.as_ref(), &r.cfg.id).await?;
        if mysql_routines_in(rel.as_ref(), &readings).await? {
            return Ok(None);
        }
        rel.execute("SET SESSION lock_wait_timeout = 5", 0).await?;
        // A prepared statement (COM_STMT_PREPARE): never a second statement, whatever the
        // quotes. Where the server can't prepare it (error 1295): no estimate, never the text
        // protocol.
        let plan = tokio::time::timeout(r.limits.timeout, rel.execute_params(&format!("EXPLAIN FORMAT=JSON {sql}"), Vec::new(), 10)).await;
        let Ok(Ok(sets)) = plan else { return Ok(None) };
        let Some(p) = json_plan(sets) else { return Ok(None) };
        let Some(read) = mysql_write_rows(&p) else { return Ok(None) };
        // A single-table DELETE / UPDATE: MySQL reports `filtered` 100. The same condition as a
        // SELECT has the share; until it says so, the rows read are an upper bound.
        let Some(probe) = r.database.or(r.cfg.database.as_deref()).and_then(|d| mysql_filter_probe(&p, d)) else {
            return Ok(Some(WriteRows { rows: read, upper: false }));
        };
        Ok::<_, DbError>(Some(match mysql_probe_rows(r, rel.as_ref(), &probe).await {
            Some(rows) => WriteRows { rows, upper: false },
            None => WriteRows { rows: read, upper: true },
        }))
    }
    .await;
    let _ = conn.base().close().await;
    Ok(out.ok().flatten())
}

fn json_plan(sets: Vec<crate::value::QueryResult>) -> Option<Json> {
    let q = sets.into_iter().last()?;
    let t = q.rows.first().and_then(|row| row.first()).and_then(text)?;
    serde_json::from_str::<Json>(&t).ok()
}

/// The filter probe: the server's own text of the condition, read again.
/// MySQL prints string literals with backslash escapes whatever the sql_mode, so the text can
/// read differently from the statement that was checked. Three guards, each enough alone for
/// such a statement: the session reads quotes the way the text was printed (no
/// `NO_BACKSLASH_ESCAPES` / `ANSI_QUOTES`); the text itself passes the statement's checks
/// under every reading; it runs in a read-only transaction, rolled back. `None`: not run or no
/// answer — the caller keeps the rows read as an upper bound.
async fn mysql_probe_rows(r: &QaRun<'_>, rel: &dyn RelationalConnection, probe: &str) -> Option<f64> {
    // 1. Another reading of quotes: not run.
    let mode = rel.execute("SELECT @@SESSION.sql_mode", 1).await.ok()?;
    let mode = mode.into_iter().next()?.rows.first().and_then(|row| row.first()).and_then(text)?.to_ascii_uppercase();
    if mode.contains("NO_BACKSLASH_ESCAPES") || mode.contains("ANSI_QUOTES") {
        return None;
    }
    // 2. The text: one statement, no side-effect or stored function, under every reading.
    if one_statement(DbKind::Mysql, probe).is_err() {
        return None;
    }
    let readings = mysql_readings(probe)?;
    if mysql_refused_in(&readings) || mysql_routines_in(rel, &readings).await.unwrap_or(true) {
        return None;
    }
    // 3. The database: a read-only transaction (EXPLAIN of a SELECT is allowed there), rolled
    // back. No read-only transaction, no probe.
    rel.execute("START TRANSACTION READ ONLY", 0).await.ok()?;
    let res = tokio::time::timeout(r.limits.timeout, rel.execute_params(probe, Vec::new(), 10)).await;
    rel.execute("ROLLBACK", 0).await.ok()?;
    let Ok(Ok(sets)) = res else { return None };
    json_plan(sets).as_ref().and_then(mysql_write_rows)
}

/// Statements whose rows the plan can tell.
fn estimable(first: &str) -> bool {
    matches!(first, "UPDATE" | "DELETE" | "INSERT" | "REPLACE" | "MERGE" | "WITH")
}

async fn sql_write_estimate(r: &QaRun<'_>, src: &str) -> DbResult<Option<f64>> {
    let kind = r.cfg.kind;
    // One statement under every quote reading (the database's sql_mode /
    // standard_conforming_strings aren't known here), and then sent as one prepared
    // statement, which the server itself refuses to make two of.
    if one_statement(kind, src).is_err() {
        return Ok(None);
    }
    let d = dialect(kind);
    let bs = if kind == DbKind::Mysql { Backslash::Escapes } else { Backslash::Literal };
    let Ok(tokens) = lex(src, d, bs) else { return Ok(None) };
    let stmts = super::guard::sql::statements(&tokens);
    let [stmt] = stmts.as_slice() else { return Ok(None) };
    let Some(first) = super::guard::sql::first_keyword(stmt) else { return Ok(None) };
    if !estimable(&first) {
        return Ok(None);
    }
    let (Some(a), Some(b)) = (stmt.first(), stmt.last()) else { return Ok(None) };
    let Some(sql) = src.get(a.start..b.end) else { return Ok(None) };
    let slot = qa_slot(r).await?;
    let rel = match &slot.conn {
        AnyConnection::Relational(x) => x.clone(),
        _ => return Err(DbError::internal("not relational")),
    };
    let _g = slot.gate.lock().await;
    let _busy = slot.running();
    let ms = r.limits.timeout.as_millis();
    let mut locks_before: Option<Vec<String>> = None;
    rel.execute("BEGIN READ ONLY", 0).await?;
    let out = async {
        for s in [format!("SET LOCAL statement_timeout = {ms}"), "SET LOCAL lock_timeout = 2000".to_owned()] {
            rel.execute(&s, 0).await?;
        }
        if slot.pooled {
            locks_before = Some(advisory_locks(rel.as_ref()).await?);
        }
        if !pg_own_functions(rel.as_ref(), sql, stmt).await?.is_empty() {
            return Ok(None);
        }
        let f = pg_plan(rel.as_ref(), sql).await?;
        if f.functions.iter().any(|n| refused_function(Dialect::Postgres, n).is_some()) {
            return Ok(None);
        }
        Ok::<_, DbError>(f.rows)
    }
    .await;
    let mut failed = None;
    if let Some(before) = &locks_before {
        failed = release_new_advisory_locks(rel.as_ref(), before).await.err();
    }
    let rolled = rel.execute("ROLLBACK", 0).await.err();
    if !slot.pooled && rolled.is_none() {
        failed = failed.or(rel.execute("SELECT pg_catalog.pg_advisory_unlock_all()", 0).await.err());
    }
    if rolled.is_some() || failed.is_some() {
        r.conns.forget(Some(&r.cfg.id)).await;
    }
    // A statement the planner refuses (a typo, a missing table): can't tell.
    Ok(out.ok().flatten())
}

async fn mongo_write_estimate(r: &QaRun<'_>, src: &str) -> DbResult<Option<f64>> {
    use crate::drivers::mongodb::shell::{parse_statement, Statement};
    let Ok(Statement::Collection { db, collection, call, .. }) = parse_statement(src) else { return Ok(None) };
    let selected = r.database.or(r.cfg.database.as_deref()).map(str::trim).filter(|d| !d.is_empty());
    let Some(dbn) = selected else { return Ok(None) };
    if db.as_deref().is_some_and(|x| x != dbn) || MONGO_SYSTEM_DBS.contains(&dbn.to_ascii_lowercase().as_str()) || mongo_system(&collection) {
        return Ok(None);
    }
    let filter = match call.name.as_str() {
        "deleteMany" | "deleteOne" | "updateMany" | "updateOne" | "replaceOne" | "findOneAndUpdate" | "findOneAndDelete" | "findOneAndReplace" | "remove" | "update" => {
            call.args.first().cloned().unwrap_or_else(|| json!({}))
        }
        "insertOne" => return Ok(Some(1.0)),
        "insertMany" => return Ok(call.args.first().and_then(Json::as_array).map(|a| a.len() as f64)),
        "drop" | "deleteAll" => json!({}),
        _ => return Ok(None),
    };
    if check_value(&filter).is_err() {
        return Ok(None);
    }
    let one = matches!(call.name.as_str(), "deleteOne" | "updateOne" | "replaceOne" | "findOneAndUpdate" | "findOneAndDelete" | "findOneAndReplace");
    let slot = r.conns.get(r.state, r.cfg, &ConnAccess::default(), None, false, r.limits.timeout).await?;
    let Some(client) = slot.conn.document()?.mongo_client() else { return Ok(None) };
    // A view can't be written to: nothing to count (counting would read what is under it).
    if Catalog::look_up(&client, &[(dbn.to_owned(), collection.clone())], r.limits.timeout).await.is_view(dbn, &collection) {
        return Ok(None);
    }
    let coll = client.database(dbn).collection::<Document>(&collection);
    let Ok(f) = to_doc(&filter) else { return Ok(None) };
    let n = match coll.count_documents(f).max_time(r.limits.timeout).await {
        Ok(n) => n as f64,
        Err(_) => return Ok(None),
    };
    Ok(Some(if one { n.min(1.0) } else { n }))
}

/// PostgreSQL, inside the read-only transaction: refuses what 1.7.0 refuses (side-effect
/// functions — also inside views —, password catalogs, user-defined VOLATILE functions) and
/// built-in VOLATILE functions off [`PG_VOLATILE_OK`]; reads the plan's cost and size; tells
/// whether any sensitive column is read.
async fn pg_before(r: &QaRun<'_>, rel: &dyn RelationalConnection, stmt: &str, tokens: &[Token]) -> DbResult<(Estimate, bool, Result<(), String>)> {
    let target = explain_target(stmt, &lex(stmt, Dialect::Postgres, Backslash::Literal).unwrap_or_default()).unwrap_or(stmt);
    // Functions defined in the database, before EXPLAIN (which already runs an IMMUTABLE one
    // with constant arguments): the app can't see what they do, so only on 「运行」.
    let own = pg_own_functions(rel, target, tokens).await?;
    // VOLATILE ones are refused even after 「运行」 (also a SQL function the planner inlines,
    // which the plan then no longer names).
    if let Some((name, _)) = own.iter().find(|(_, v)| *v) {
        return Err(deny(tra!(AGENT_MCP_NAME_ISNT_ALLOWED_WHY_CHECKED, name, why = tras!(AGENT_MCP_HAS_SIDE_EFFECTS_READS_FILES_SERVER)), tras!(AGENT_MCP_IF_REALLY_ONLY_READS_ASK)));
    }
    if !r.confirmed {
        if let Some((name, _)) = own.first() {
            return Err(DbError::query(tr!(QA_USES_OWN_FUNCTION, name)).with_code(QA_CONFIRM));
        }
    }
    let f = pg_plan(rel, target).await?;
    // Other sessions' statement text (also as extensions keep it), and settings that may hold a
    // password: shown here, never sent.
    let session_sql = f.functions.iter().chain(called_functions(tokens).iter()).any(|n| PG_SESSION_SQL.contains(&n.as_str()))
        || f.relations.iter().any(|(_, rn)| PG_SESSION_SQL.contains(&rn.as_str()))
        || tokens.iter().filter_map(Token::name).any(|n| PG_SESSION_SQL.contains(&n.as_str()))
        || tokens.iter().filter_map(Token::name).chain(f.functions.iter().cloned()).chain(f.relations.iter().map(|(_, r)| r.clone())).any(|n| super::guard::sql::pg_statement_extension(&n))
        || pg_secret_settings(rel, stmt, &f.functions, &f.exprs, tokens).await;
    for name in &f.functions {
        if let Some(why) = refused_function(Dialect::Postgres, name) {
            return Err(deny(tra!(AGENT_MCP_NAME_ISNT_ALLOWED_WHY_CHECKED, name, why), tras!(AGENT_MCP_REMOVE_FUNCTION_USE_VIEW_DOESNT)));
        }
    }
    for (_, rn) in &f.relations {
        if PG_SECRET_RELATIONS.contains(&rn.as_str()) {
            return Err(deny(tra!(AGENT_MCP_R_CANT_READ_HOLDS_ACCOUNT, r = rn), tras!(AGENT_MCP_SYSTEM_TABLES_ABOUT_ACCOUNTS_PASSWORDS)));
        }
    }
    let calls = pg_calls(rel, &f.functions, &f.exprs, &f.types, &f.relations, false).await?;
    if let Some(c) = calls.iter().find(|c| c.volatile) {
        return Err(deny(tra!(AGENT_MCP_NAME_ISNT_ALLOWED_WHY_CHECKED, name = c.function, why = tras!(AGENT_MCP_HAS_SIDE_EFFECTS_READS_FILES_SERVER)), tras!(AGENT_MCP_IF_REALLY_ONLY_READS_ASK)));
    }
    // What the plan shows once views and SQL functions are expanded (a policy, a cast).
    if !r.confirmed {
        if let Some(c) = calls.iter().find(|c| !c.extension) {
            return Err(DbError::query(tr!(QA_USES_OWN_FUNCTION, name = c.function)).with_code(QA_CONFIRM));
        }
    }
    // Built-in VOLATILE functions: only the clock and random ones.
    let names: Vec<&String> = f.functions.iter().filter(|n| !PG_VOLATILE_OK.contains(&n.as_str())).collect();
    if !names.is_empty() {
        let res = meta(
            rel,
            "SELECT DISTINCT lower(p.proname) FROM pg_catalog.pg_proc p JOIN pg_catalog.pg_namespace n ON n.oid = p.pronamespace \
             WHERE n.nspname = 'pg_catalog' AND p.provolatile = 'v' AND lower(p.proname) IN (SELECT value FROM json_array_elements_text($1::json))",
            vec![Param::Text(serde_json::to_string(&names).unwrap_or_else(|_| "[]".into()))],
            1000,
        )
        .await?;
        if let Some(name) = res.rows.first().and_then(|row| row.first()).and_then(text) {
            return Err(deny(
                tra!(AGENT_MCP_NAME_ISNT_ALLOWED_WHY_CHECKED, name, why = tras!(AGENT_MCP_HAS_SIDE_EFFECTS_READS_FILES_SERVER)),
                tras!(AGENT_MCP_REMOVE_FUNCTION_USE_VIEW_DOESNT),
            ));
        }
    }
    let mut est = Estimate::default();
    let top = f.plan.get(0).and_then(|p| p.get("Plan"));
    est.cost = top.and_then(|p| p.get("Total Cost")).and_then(Json::as_f64);
    let mut max_rows = 0f64;
    pg_walk_plan(top.unwrap_or(&Json::Null), &mut |node| {
        if let Some(n) = node.get("Plan Rows").and_then(Json::as_f64) {
            max_rows = max_rows.max(n);
        }
        if pg_cartesian(node) {
            est.cartesian = true;
        }
    });
    est.rows = top.map(|_| max_rows);
    let est = est.judge(&r.limits);
    // Read a sensitive column? Any user-defined function might, inside.
    let uses = if r.ai_sens.is_empty() {
        false
    } else if calls.iter().any(|c| c.how == 'f') {
        true
    } else {
        pg_plan_reads_sensitive(top.unwrap_or(&Json::Null), r.ai_sens, r.database)
    };
    let session_sql = if session_sql { Err(tras!(QA_AI_HIDDEN_PG_SESSION_SQL).to_owned()) } else { Ok(()) };
    Ok((est, uses, session_sql))
}

/// PostgreSQL: whether the statement reads a setting that may hold a password (the AI tools'
/// rule, [`super::sqltools::pg_settings_check`]) by name in its text or anywhere in its plan,
/// `pg_file_settings`, `pg_settings` while this account sees such a value there, or the
/// definition of a function with such a setting in its SET clause. Can't tell: yes.
async fn pg_secret_settings(rel: &dyn RelationalConnection, stmt: &str, functions: &[String], exprs: &[String], tokens: &[Token]) -> bool {
    let mut names = Vec::new();
    for src in std::iter::once(stmt).chain(exprs.iter().map(String::as_str)) {
        // Text that doesn't read: which settings it names can't be told.
        let Ok(toks) = lex(src, Dialect::Postgres, Backslash::Literal) else { return true };
        match super::guard::sql::pg_settings_read(src, &toks) {
            Ok(n) => names.extend(n),
            Err(_) => return true,
        }
    }
    if super::sqltools::pg_settings_check(rel, &names).await.is_err() {
        return true;
    }
    // A function's definition with its SET clauses.
    if functions.iter().any(|n| n == "pg_get_functiondef") && super::sqltools::pg_functiondef_check(rel, exprs).await.is_err() {
        return true;
    }
    let called = called_functions(tokens);
    let uses = |f: &str| functions.iter().chain(called.iter()).any(|n| n == f);
    let named = |r: &str| tokens.iter().filter_map(Token::name).any(|n| n == r);
    if uses("pg_show_all_file_settings") || named("pg_file_settings") {
        return true;
    }
    (uses("pg_show_all_settings") || named("pg_settings")) && super::sqltools::pg_settings_risky(rel).await.unwrap_or(true)
}

/// PostgreSQL functions and views over what other sessions are running (their SQL text,
/// often with values in it): a result that uses them is shown, never sent to the AI.
const PG_SESSION_SQL: &[&str] = &[
    "pg_stat_activity", "pg_stat_get_activity", "pg_stat_get_backend_activity", "pg_stat_statements", "pg_stat_statements_info",
];

/// Functions defined in the database (outside `pg_catalog` / `information_schema`, not part
/// of an extension) that `stmt` may call, read from its text and the catalog without
/// running or planning it: called by name, behind a view it names (views inside views too),
/// behind an operator, a cast or a domain it names.
async fn pg_own_functions(rel: &dyn RelationalConnection, stmt: &str, tokens: &[Token]) -> DbResult<Vec<(String, bool)>> {
    let names = called_functions(tokens);
    // Every name (a JSON array: no placeholder limit).
    let words: Vec<String> = tokens.iter().filter_map(Token::name).collect();
    let mut types: Vec<String> = Vec::new();
    for (k, t) in tokens.iter().enumerate() {
        if t.is_punct("::") || t.is_word("AS") {
            let mut j = k + 1;
            while let Some(n) = tokens.get(j).and_then(Token::name) {
                types.push(n);
                if tokens.get(j + 1).is_some_and(|d| d.is_punct(".")) {
                    j += 2;
                } else {
                    break;
                }
            }
        }
    }
    let sql = "WITH RECURSIVE \
         words(w) AS (SELECT value FROM json_array_elements_text($1::json)), \
         fnames(n) AS (SELECT value FROM json_array_elements_text($2::json)), \
         own AS (SELECT p.oid, lower(p.proname) AS name, p.provolatile = 'v' AS vol FROM pg_catalog.pg_proc p \
           JOIN pg_catalog.pg_namespace n ON n.oid = p.pronamespace \
           WHERE n.nspname NOT IN ('pg_catalog', 'information_schema') AND NOT EXISTS ( \
             SELECT 1 FROM pg_catalog.pg_depend d WHERE d.classid = 'pg_catalog.pg_proc'::regclass \
             AND d.objid = p.oid AND d.deptype = 'e')), \
         views(oid) AS ( \
           SELECT c.oid FROM pg_catalog.pg_class c WHERE c.relkind = 'v' AND lower(c.relname) IN (SELECT w FROM words) \
           UNION \
           SELECT d.refobjid FROM views v JOIN pg_catalog.pg_rewrite rw ON rw.ev_class = v.oid \
             JOIN pg_catalog.pg_depend d ON d.classid = 'pg_catalog.pg_rewrite'::regclass AND d.objid = rw.oid \
               AND d.refclassid = 'pg_catalog.pg_class'::regclass AND d.refobjid <> v.oid \
             JOIN pg_catalog.pg_class c2 ON c2.oid = d.refobjid AND c2.relkind = 'v'), \
         deps AS (SELECT d.refclassid, d.refobjid FROM views v JOIN pg_catalog.pg_rewrite rw ON rw.ev_class = v.oid \
             JOIN pg_catalog.pg_depend d ON d.classid = 'pg_catalog.pg_rewrite'::regclass AND d.objid = rw.oid), \
         used(oid) AS ( \
           SELECT refobjid FROM deps WHERE refclassid = 'pg_catalog.pg_proc'::regclass \
           UNION SELECT o.oprcode FROM deps JOIN pg_catalog.pg_operator o ON o.oid = deps.refobjid \
             WHERE deps.refclassid = 'pg_catalog.pg_operator'::regclass) \
         SELECT name, bool_or(vol) FROM own WHERE name IN (SELECT n FROM fnames) OR oid IN (SELECT oid FROM used) \
         GROUP BY name ORDER BY bool_or(vol) DESC, name LIMIT 50";
    let res = meta(
        rel,
        sql,
        vec![
            Param::Text(serde_json::to_string(&words).unwrap_or_else(|_| "[]".into())),
            Param::Text(serde_json::to_string(&names).unwrap_or_else(|_| "[]".into())),
        ],
        50,
    )
    .await?;
    let mut out: Vec<(String, bool)> = res
        .rows
        .iter()
        .filter_map(|row| Some((row.first().and_then(text)?, row.get(1).and_then(text).is_some_and(|v| v == "t" || v == "true"))))
        .collect();
    // Operators, casts and domains the text names (not the ones only a view uses: above).
    let calls = pg_calls(rel, &[], &[stmt.to_owned()], &types, &[], false).await?;
    out.extend(calls.into_iter().filter(|c| !c.extension && c.how != 'f').map(|c| (c.function, c.volatile)));
    out.sort();
    out.dedup();
    Ok(out)
}

/// Calls `f` on every plan node (`Plans` children, InitPlan / SubPlan included).
fn pg_walk_plan(node: &Json, f: &mut dyn FnMut(&Json)) {
    if !node.is_object() {
        return;
    }
    f(node);
    if let Some(Json::Array(children)) = node.get("Plans") {
        for c in children {
            pg_walk_plan(c, f);
        }
    }
}

/// A Nested Loop with no join condition between two inputs of more than 10,000 rows each.
fn pg_cartesian(node: &Json) -> bool {
    if node.get("Node Type").and_then(Json::as_str) != Some("Nested Loop") || node.get("Join Filter").is_some() {
        return false;
    }
    let Some(Json::Array(kids)) = node.get("Plans") else { return false };
    let rows = |k: &Json| k.get("Plan Rows").and_then(Json::as_f64).unwrap_or(0.0);
    let conditioned = |k: &Json| ["Index Cond", "Recheck Cond", "Filter", "Hash Cond", "Merge Cond", "Join Filter"].iter().any(|c| k.get(*c).is_some());
    kids.len() == 2 && kids.iter().all(|k| rows(k) > 10_000.0) && !kids.iter().skip(1).any(conditioned)
}

/// Keys of a scan node that hold expressions over the node's own relation.
const PG_EXPR_KEYS: &[&str] = &["Output", "Filter", "Index Cond", "Recheck Cond", "TID Cond", "Order By", "Sort Key"];
/// Keys of the other nodes that hold expressions (over the relations scanned below them).
const PG_UPPER_KEYS: &[&str] = &[
    "Output", "Filter", "Join Filter", "Hash Cond", "Merge Cond", "Sort Key", "Presorted Key", "Group Key", "Index Cond",
    "Recheck Cond", "One-Time Filter", "Cache Key", "Run Condition",
];

fn pg_exprs(node: &Json, keys: &[&str]) -> Vec<String> {
    let mut out = Vec::new();
    for k in keys {
        match node.get(*k) {
            Some(Json::String(s)) => out.push(s.clone()),
            Some(Json::Array(a)) => {
                for v in a {
                    match v {
                        Json::String(s) => out.push(s.clone()),
                        // Group Key of grouping sets: arrays of arrays.
                        Json::Array(inner) => out.extend(inner.iter().filter_map(Json::as_str).map(str::to_owned)),
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
    out
}

/// A relation scanned somewhere in the plan.
struct PgScan {
    alias: String,
    schema: Option<String>,
    rel: String,
}

/// Whether the statement reads a sensitive column anywhere, judged from the plan:
///
/// - a scan's own conditions, and its `Output` where that is what the scan hands on as the
///   result of its level (the plan's root, or the top of a subquery, CTE, UNION member, SubPlan);
/// - under a join, aggregate, sort and the like PostgreSQL may list every column of the table
///   in the scan's `Output` (it's cheaper than projecting), so there the nodes above are read
///   instead: each column they name, matched to the scans by alias (unqualified: any scan);
/// - `*` or a bare alias (a whole row) of a table with sensitive columns counts as reading them.
fn pg_plan_reads_sensitive(top: &Json, sens: &SensitiveSet, db: Option<&str>) -> bool {
    let mut scans = Vec::new();
    pg_walk_plan(top, &mut |n| {
        if let Some(rel) = n.get("Relation Name").and_then(Json::as_str) {
            scans.push(PgScan {
                alias: n.get("Alias").and_then(Json::as_str).unwrap_or(rel).to_lowercase(),
                schema: n.get("Schema").and_then(Json::as_str).map(str::to_owned),
                rel: rel.to_owned(),
            });
        }
    });
    let sensitive_tables = sens.tables(db);
    let has_sensitive = |s: &PgScan| sensitive_tables.contains(&s.rel.to_lowercase());
    if !scans.iter().any(has_sensitive) {
        return false;
    }
    let mut uses = false;
    pg_walk_levels(top, true, &mut |node, projected| {
        if uses {
            return;
        }
        if node.get("Relation Name").is_some() {
            let keys: Vec<&str> = PG_EXPR_KEYS.iter().copied().filter(|k| projected || *k != "Output").collect();
            if pg_node_reads_sensitive(node, &keys, sens, db) {
                uses = true;
            }
            return;
        }
        for e in pg_exprs(node, PG_UPPER_KEYS) {
            if pg_upper_reads_sensitive(&e, &scans, sens, db) {
                uses = true;
                return;
            }
        }
    });
    uses
}

/// Walks the plan telling whether each node's `Output` is its level's result (see
/// [`pg_plan_reads_sensitive`]).
fn pg_walk_levels(node: &Json, projected: bool, f: &mut dyn FnMut(&Json, bool)) {
    if !node.is_object() {
        return;
    }
    f(node, projected);
    if let Some(Json::Array(children)) = node.get("Plans") {
        for c in children {
            let rel = c.get("Parent Relationship").and_then(Json::as_str).unwrap_or("");
            pg_walk_levels(c, !matches!(rel, "Outer" | "Inner"), f);
        }
    }
}

/// One expression of a node above the scans.
fn pg_upper_reads_sensitive(e: &str, scans: &[PgScan], sens: &SensitiveSet, db: Option<&str>) -> bool {
    let Ok(toks) = lex(e, Dialect::Postgres, Backslash::Literal) else { return true };
    let sensitive_tables = sens.tables(db);
    let any_sensitive = scans.iter().any(|s| sensitive_tables.contains(&s.rel.to_lowercase()));
    for (i, t) in toks.iter().enumerate() {
        // `alias.*` is a whole row (a bare `*` is count(*) or a product).
        if t.is_punct("*") && i > 0 && toks.get(i - 1).is_some_and(|d| d.is_punct(".")) {
            let q = if i >= 2 { toks.get(i - 2).and_then(|q| q.name()).map(|q| q.to_lowercase()) } else { None };
            let matched: Vec<&PgScan> = scans.iter().filter(|s| Some(&s.alias) == q.as_ref()).collect();
            let hit = if matched.is_empty() { any_sensitive } else { matched.iter().any(|s| sensitive_tables.contains(&s.rel.to_lowercase())) };
            if hit {
                return true;
            }
            continue;
        }
        let Some(n) = t.name() else { continue };
        let dotted = toks.get(i + 1).is_some_and(|d| d.is_punct("."));
        let qualifier = if i >= 2 && toks.get(i - 1).is_some_and(|d| d.is_punct(".")) { toks.get(i - 2).and_then(|q| q.name()) } else { None };
        match qualifier {
            Some(q) => {
                let q = q.to_lowercase();
                let matched: Vec<&PgScan> = scans.iter().filter(|s| s.alias == q).collect();
                // An alias of a subquery or CTE: its columns' names are all there is to go on.
                if matched.is_empty() {
                    if scans.iter().any(|s| sens.column(db, s.schema.as_deref(), &s.rel, &n)) {
                        return true;
                    }
                } else if matched.iter().any(|s| sens.column(db, s.schema.as_deref(), &s.rel, &n)) {
                    return true;
                }
            }
            None if !dotted => {
                if scans.iter().any(|s| sens.column(db, s.schema.as_deref(), &s.rel, &n)) {
                    return true;
                }
                // The bare alias of a table with sensitive columns is its whole row.
                if scans.iter().any(|s| s.alias == n.to_lowercase() && sensitive_tables.contains(&s.rel.to_lowercase())) {
                    return true;
                }
            }
            None => {}
        }
    }
    false
}

/// Whether a scan node reads a sensitive column of its relation in `keys`: a sensitive
/// column's name, or a whole-row reference (`alias.*`, the bare alias).
fn pg_node_reads_sensitive(node: &Json, keys: &[&str], sens: &SensitiveSet, db: Option<&str>) -> bool {
    let Some(rel) = node.get("Relation Name").and_then(Json::as_str) else { return false };
    let schema = node.get("Schema").and_then(Json::as_str);
    let alias = node.get("Alias").and_then(Json::as_str).unwrap_or(rel).to_lowercase();
    if !sens.tables(db).contains(&rel.to_lowercase()) {
        return false;
    }
    for e in pg_exprs(node, keys) {
        let Ok(toks) = lex(&e, Dialect::Postgres, Backslash::Literal) else { return true };
        for (i, t) in toks.iter().enumerate() {
            // `alias.*`: the whole row.
            if t.is_punct("*") && i > 0 && toks.get(i - 1).is_some_and(|d| d.is_punct(".")) {
                return true;
            }
            if let Some(n) = t.name() {
                if sens.column(db, schema, rel, &n) {
                    return true;
                }
                // The bare alias (not `alias.col`) is the whole row.
                let dotted = toks.get(i + 1).is_some_and(|d| d.is_punct("."));
                let after_dot = i > 0 && toks.get(i - 1).is_some_and(|d| d.is_punct("."));
                if n == alias && !dotted && !after_dot {
                    return true;
                }
            }
        }
    }
    false
}

/// MySQL, inside the read-only transaction: no stored functions (also through views), the
/// plan's cost and rows, and whether a sensitive column is read (`used_columns`, any table:
/// MySQL names tables by their alias here).
async fn mysql_before(r: &QaRun<'_>, rel: &dyn RelationalConnection, stmt: &str, tokens: &[Token], names: &HashSet<String>) -> DbResult<(Estimate, bool, Result<(), String>)> {
    if let Some(name) = mysql_first_routine(rel, stmt).await? {
        return Err(deny(tra!(AGENT_MCP_OWN_FUNCTION_NAME_CANT_CALLED, name), tras!(AGENT_MCP_WRITE_QUERY_DIRECTLY_WITHOUT_OWN)));
    }
    let session_sql = mysql_session_sql(r, rel, tokens).await;
    // Prepared, like the query itself: one statement whatever the quotes.
    let res = rel.execute_params(&format!("EXPLAIN FORMAT=JSON {stmt}"), Vec::new(), 10).await.map(|v| v.into_iter().next().unwrap_or_default());
    let plan: Option<Json> = res
        .ok()
        .and_then(|q| q.rows.first().and_then(|row| row.first()).and_then(text))
        .and_then(|t| serde_json::from_str(&t).ok());
    let mut est = Estimate::default();
    let mut uses = false;
    match &plan {
        Some(p) => {
            est.cost = p
                .get("query_block")
                .and_then(|b| b.get("cost_info"))
                .and_then(|c| c.get("query_cost"))
                .and_then(|v| v.as_str().and_then(|s| s.parse().ok()).or_else(|| v.as_f64()));
            // Index-only reads list no used_columns: the index's columns (and the primary key's,
            // which every InnoDB index holds) are what can be read.
            let mut index_only: Vec<(String, String)> = Vec::new();
            mysql_walk(p, &mut |t| {
                // A join without a condition shows as "Using join buffer" with no key.
                if t.get("using_join_buffer").is_some() && t.get("key").is_none() && t.get("rows_examined_per_scan").and_then(Json::as_f64).unwrap_or(0.0) > 10_000.0 && t.get("attached_condition").is_none() {
                    est.cartesian = true;
                }
                if !names.is_empty() {
                    match t.get("used_columns") {
                        Some(Json::Array(cols)) => {
                            if cols.iter().filter_map(Json::as_str).any(|c| names.contains(&c.to_lowercase())) {
                                uses = true;
                            }
                        }
                        _ => match (t.get("using_index").and_then(Json::as_bool), t.get("table_name").and_then(Json::as_str), t.get("key").and_then(Json::as_str)) {
                            (Some(true), Some(table), Some(key)) => index_only.push((table.to_owned(), key.to_owned())),
                            // Nothing listed: can't tell.
                            _ => uses = true,
                        },
                    }
                }
            });
            // More index-only reads than are looked up: can't tell.
            if index_only.len() > 20 {
                uses = true;
            }
            if !uses {
                for (table, key) in &index_only {
                    let cols = meta(
                        rel,
                        "SELECT DISTINCT lower(column_name) FROM information_schema.statistics WHERE table_schema = DATABASE() AND table_name = ? AND index_name IN (?, 'PRIMARY')",
                        vec![Param::Text(table.clone()), Param::Text(key.clone())],
                        1000,
                    )
                    .await;
                    match cols {
                        // Not found (an alias, another database): can't tell.
                        Ok(q) if !q.rows.is_empty() => {
                            if q.rows.iter().filter_map(|row| row.first().and_then(text)).any(|c| names.contains(&c)) {
                                uses = true;
                            }
                        }
                        _ => uses = true,
                    }
                    if uses {
                        break;
                    }
                }
            }
            est.rows = Some(mysql_rows(p));
        }
        // No plan (some statements): unknown size, and unknown columns.
        None => uses = !r.ai_sens.is_empty(),
    }
    Ok((est.judge(&r.limits), uses, session_sql))
}

/// MySQL schemas whose tables hold statement text of every session (`SQL_TEXT`,
/// `QUERY_SAMPLE_TEXT`, `PROCESSLIST_INFO`, `current_statement`…), and the
/// information_schema table with what other sessions' transactions are running
/// (`INNODB_TRX.trx_query`). `PROCESSLIST.INFO` keeps its own handling;
/// `OPTIMIZER_TRACE` is the session's own; `TRIGGERS` / `VIEWS` / `ROUTINES` hold definitions.
const MYSQL_SESSION_SQL: &[&str] = &["performance_schema", "sys", "innodb_trx"];

/// Whether the statement reads `performance_schema` / `sys` / `INNODB_TRX`: named in the text, the
/// database in use, or behind a view it names (views inside views too): `Err` with why for
/// the owner. Can't tell: `Err` too. A view whose definition this login doesn't see is judged
/// by its columns instead ([`super::sqltools::rules_seen`]). Plain `IN` lists (not
/// `JSON_TABLE`, which MySQL 5.7 doesn't have).
async fn mysql_session_sql(r: &QaRun<'_>, rel: &dyn RelationalConnection, tokens: &[Token]) -> Result<(), String> {
    let reads = || Err(tras!(QA_AI_HIDDEN_SESSION_SQL).to_owned());
    if r.database.is_some_and(|d| MYSQL_SESSION_SQL.contains(&d.to_ascii_lowercase().as_str())) {
        return reads();
    }
    let unknown = |why: String| Err(tra!(QA_AI_HIDDEN_SESSION_SQL_UNKNOWN, reason = why));
    let mut words: Vec<String> = tokens.iter().filter_map(Token::name).collect();
    let mut seen: HashSet<String> = HashSet::new();
    // As deep as the AI tools' checks follow views; deeper: can't tell.
    for _ in 0..=super::sqltools::VIEW_DEPTH {
        if words.iter().any(|w| MYSQL_SESSION_SQL.contains(&w.as_str())) {
            return reads();
        }
        let mut fresh: Vec<String> = words.iter().filter(|w| seen.insert((*w).clone())).cloned().collect();
        fresh.sort();
        fresh.dedup();
        if fresh.is_empty() {
            return Ok(());
        }
        words = Vec::new();
        for chunk in fresh.chunks(super::sqltools::LOOKUP_CHUNK) {
            let list = vec!["?"; chunk.len()].join(", ");
            let res = super::sqltools::meta_all(
                rel,
                &format!("SELECT VIEW_DEFINITION, TABLE_NAME FROM information_schema.VIEWS WHERE lower(TABLE_NAME) IN ({list})"),
                chunk.iter().map(|w| Param::Text(w.clone())).collect(),
                100_000,
            )
            .await;
            let q = match res {
                Ok(q) => q,
                Err(e) => return unknown(e.message),
            };
            for row in &q.rows {
                let Some(def) = row.first().and_then(text).filter(|d| !d.trim().is_empty()) else { continue };
                match super::sqltools::mysql_definition_readings(&def) {
                    Some(all) => words.extend(all.iter().flatten().filter_map(Token::name)),
                    None => {
                        let view = row.get(1).and_then(text).unwrap_or_default();
                        return unknown(tra!(AGENT_MCP_VIEW_DEFINITION_UNREADABLE, view));
                    }
                }
            }
        }
    }
    unknown(tra!(AGENT_MCP_VIEWS_TOO_DEEP, depth = super::sqltools::VIEW_DEPTH))
}

/// Calls `f` on every `table` object of a MySQL JSON plan.
/// Rows a MySQL plan reads: the tables of one query block multiply (a join reads each
/// table once per row of the ones before it); a derived table materialized once
/// (`materialized_from_subquery`, not `dependent`) adds its own block's rows instead of
/// multiplying them with the outer block's (`SELECT n, COUNT(*) FROM (SELECT
/// customer_id, COUNT(*) …) t GROUP BY n` is 5 080 + 5 080, not 5 080²). A dependent
/// (LATERAL) one runs per outer row and keeps multiplying.
///
/// About how many rows a MySQL write changes: the first table the plan reads (the one
/// changed), the rows it reads × the share its condition keeps (`filtered`, a percentage; MySQL
/// writes it as a string). Not the rows read: 500 of 5 000 is about 500, not 4 933.
pub fn mysql_write_rows(plan: &Json) -> Option<f64> {
    let mut first = None;
    mysql_walk(plan, &mut |t| {
        if first.is_none() {
            first = Some(t.clone());
        }
    });
    let t = first?;
    let read = t.get("rows_examined_per_scan").and_then(Json::as_f64)?;
    let pct = |v: &Json| v.as_f64().or_else(|| v.as_str().and_then(|x| x.trim().parse::<f64>().ok()));
    let kept = t.get("filtered").and_then(pct).filter(|f| f.is_finite() && *f >= 0.0).unwrap_or(100.0).min(100.0);
    // Rounded as the card shows it (3 rows × 33.33 % is 1, not 0.9999).
    Some((read * kept / 100.0).round())
}

/// A single-table DELETE / UPDATE whose plan says `filtered` 100 (MySQL doesn't work it out for
/// these) but has a condition: `EXPLAIN` of `SELECT 1 FROM db.table WHERE <condition>`, with the
/// condition as the server printed it. `None` when there's nothing to learn.
pub fn mysql_filter_probe(plan: &Json, database: &str) -> Option<String> {
    let t = plan.get("query_block")?.get("table")?;
    let write = t.get("delete").and_then(Json::as_bool) == Some(true) || t.get("update").and_then(Json::as_bool) == Some(true);
    let filtered = t.get("filtered").and_then(|v| v.as_f64().or_else(|| v.as_str().and_then(|x| x.trim().parse::<f64>().ok())))?;
    let cond = t.get("attached_condition").and_then(Json::as_str)?;
    let table = t.get("table_name").and_then(Json::as_str)?;
    if !write || filtered < 100.0 || cond.trim().is_empty() || database.is_empty() {
        return None;
    }
    let q = |n: &str| format!("`{}`", n.replace('`', "``"));
    Some(format!("EXPLAIN FORMAT=JSON SELECT 1 FROM {}.{} WHERE {cond}", q(database), q(table)))
}

/// In the outer block, a derived table not joined to the other tables multiplies by its upper
/// bound, the rows its own block reads before filtering, not by MySQL's guess of what comes
/// out: a `WHERE x > 0` that removes nothing, a `DISTINCT` or a `LIMIT` makes that guess
/// small, and the cross join of two such derived tables is still a cross join.
/// `LIMIT` isn't in the JSON plan, so the bound isn't capped by it (stricter).
///
/// Joined means only an index lookup (`ref` / `eq_ref` to or from it) or a top-level `AND`
/// term `(<a>.x = <b>.y)` with a bare column of it on one side and a bare column of another
/// table of the block on the other: `<>`, `<`, expressions, terms under
/// `OR` all count as not joined. A `UNION` derived table's bound is the sum of its parts
/// (`INTERSECT` / `EXCEPT`: the first part); a derived table whose bound can't be worked out
/// makes the estimate infinite (slow), never MySQL's own guess.
fn mysql_rows(plan: &Json) -> f64 {
    let mut bounds: HashMap<i64, Option<f64>> = HashMap::new();
    mysql_bounds(plan, &mut bounds);
    mysql_block_rows(plan, &bounds)
}

/// The upper bound of every materialized block, by `select_id` (`None`: can't tell).
fn mysql_bounds(v: &Json, bounds: &mut HashMap<i64, Option<f64>>) {
    match v {
        Json::Object(m) => {
            for (k, x) in m {
                if k == "materialized_from_subquery" {
                    if let Some(qb) = x.get("query_block") {
                        mysql_bounds(qb, bounds);
                        if let Some((id, ub)) = mysql_set_bound(qb, bounds) {
                            bounds.insert(id, ub);
                        } else if let Some(id) = qb.get("select_id").and_then(Json::as_i64) {
                            let ub = mysql_upper(qb, bounds);
                            bounds.insert(id, ub);
                        }
                        continue;
                    }
                }
                mysql_bounds(x, bounds);
            }
        }
        Json::Array(a) => a.iter().for_each(|x| mysql_bounds(x, bounds)),
        _ => {}
    }
}

/// A `UNION` / `UNION ALL` block (`union_result`): the sum of its parts' bounds;
/// `INTERSECT` / `EXCEPT` (`intersect_result` / `except_result`): the first part's. Keyed by
/// the result's `select_id` (the block itself has none). Any part unbounded: `None`.
fn mysql_set_bound(qb: &Json, bounds: &HashMap<i64, Option<f64>>) -> Option<(i64, Option<f64>)> {
    let (res, sum) = match qb.get("union_result") {
        Some(r) => (r, true),
        None => (qb.get("intersect_result").or_else(|| qb.get("except_result"))?, false),
    };
    let id = res.get("select_id").and_then(Json::as_i64)?;
    let parts: Vec<Option<f64>> = res
        .get("query_specifications")
        .and_then(Json::as_array)
        .map(|a| a.iter().map(|q| q.get("query_block").and_then(|b| mysql_upper(b, bounds))).collect())
        .unwrap_or_default();
    let ub = if parts.is_empty() {
        None
    } else if sum {
        parts.iter().try_fold(0f64, |acc, p| p.map(|n| acc + n))
    } else {
        parts.first().copied().flatten()
    };
    Some((id, ub))
}

/// Rows a block reads before any filtering: every table in it multiplies (a single-row
/// `system` / `const` table counts once), a derived table by its own bound. `None`: a table
/// whose rows can't be told.
fn mysql_upper(v: &Json, bounds: &HashMap<i64, Option<f64>>) -> Option<f64> {
    if let Some((_, ub)) = mysql_set_bound(v, bounds) {
        return ub;
    }
    let mut out = 1f64;
    let mut stack = vec![v];
    while let Some(v) = stack.pop() {
        match v {
            Json::Object(m) => {
                if let Some(t @ Json::Object(_)) = m.get("table") {
                    match mysql_derived_bound(t, bounds) {
                        Some(b) => out *= b?.max(1.0),
                        None => {
                            out *= t.get("rows_examined_per_scan").and_then(Json::as_f64)?.max(1.0);
                            // A dependent subquery's tables multiply too.
                            if let Some(mat) = t.get("materialized_from_subquery") {
                                stack.push(mat);
                            }
                        }
                    }
                }
                for (k, x) in m {
                    if k != "table" {
                        stack.push(x);
                    }
                }
            }
            Json::Array(a) => stack.extend(a.iter()),
            _ => {}
        }
    }
    Some(out)
}

/// A derived table materialized once: `Some(bound of its block)`, `Some(None)` when that bound
/// can't be told. `None`: not one, or dependent.
fn mysql_derived_bound(t: &Json, bounds: &HashMap<i64, Option<f64>>) -> Option<Option<f64>> {
    if matches!(t.get("access_type").and_then(Json::as_str), Some("system" | "const")) {
        return Some(Some(1.0));
    }
    let mat = t.get("materialized_from_subquery")?;
    let id = match (mat.get("query_block"), mat.get("sharing_temporary_table_with")) {
        (Some(qb), _) if mat.get("dependent").and_then(Json::as_bool) == Some(false) => {
            match qb.get("select_id").and_then(Json::as_i64).or_else(|| mysql_set_bound(qb, bounds).map(|(id, _)| id)) {
                Some(id) => id,
                None => return Some(None),
            }
        }
        (None, Some(shared)) => match shared.get("select_id").and_then(Json::as_i64) {
            Some(id) => id,
            None => return Some(None),
        },
        _ => return None,
    };
    Some(bounds.get(&id).copied().flatten())
}

/// The table a bare column reference of a MySQL plan's condition belongs to:
/// `` `t`.`x` `` or `` `db`.`t`.`x` `` gives `t`. Anything else (an expression, a literal,
/// `<cache>(…)`): `None`.
fn mysql_column_table(s: &str) -> Option<String> {
    let s = s.trim();
    let b = s.as_bytes();
    let mut parts: Vec<String> = Vec::new();
    let mut i = 0;
    loop {
        let mut part = String::new();
        if b.get(i) == Some(&b'`') {
            i += 1;
            loop {
                match b.get(i) {
                    None => return None,
                    Some(b'`') if b.get(i + 1) == Some(&b'`') => {
                        part.push('`');
                        i += 2;
                    }
                    Some(b'`') => {
                        i += 1;
                        break;
                    }
                    Some(_) => {
                        let ch = s.get(i..)?.chars().next()?;
                        part.push(ch);
                        i += ch.len_utf8();
                    }
                }
            }
        } else {
            while let Some(&c) = b.get(i) {
                if c.is_ascii_alphanumeric() || c == b'_' || c == b'$' {
                    part.push(c as char);
                    i += 1;
                } else {
                    break;
                }
            }
            if part.is_empty() || part.bytes().all(|c| c.is_ascii_digit()) {
                return None;
            }
        }
        parts.push(part);
        match b.get(i) {
            None => break,
            Some(b'.') => i += 1,
            Some(_) => return None,
        }
    }
    if !(2..=3).contains(&parts.len()) {
        return None;
    }
    parts.len().checked_sub(2).and_then(|n| parts.get(n)).cloned()
}

/// `s` without parentheses around the whole of it.
fn mysql_unwrap(mut s: &str) -> &str {
    loop {
        s = s.trim();
        let Some(inner) = s.strip_prefix('(').and_then(|x| x.strip_suffix(')')) else { return s };
        // The first `(` must close at the very end: `(a) or (b)` stays.
        if mysql_balanced(inner) {
            s = inner;
        } else {
            return s;
        }
    }
}

/// Whether parentheses balance in `s` without ever going below zero (outside quotes).
fn mysql_balanced(s: &str) -> bool {
    let mut depth = 0i64;
    let mut quote: Option<u8> = None;
    let b = s.as_bytes();
    let mut i = 0;
    while let Some(&c) = b.get(i) {
        match quote {
            Some(q) => {
                if c == b'\\' && q != b'`' {
                    i += 1;
                } else if c == q {
                    quote = None;
                }
            }
            None => match c {
                b'\'' | b'"' | b'`' => quote = Some(c),
                b'(' => depth += 1,
                b')' => {
                    depth -= 1;
                    if depth < 0 {
                        return false;
                    }
                }
                _ => {}
            },
        }
        i += 1;
    }
    depth == 0 && quote.is_none()
}

/// `s` split at `sep` where it isn't inside parentheses or quotes; `None` when unbalanced.
fn mysql_split<'a>(s: &'a str, sep: &str) -> Option<Vec<&'a str>> {
    let mut out = Vec::new();
    let (mut depth, mut start, mut i) = (0i64, 0usize, 0usize);
    let mut quote: Option<u8> = None;
    let b = s.as_bytes();
    while let Some(&c) = b.get(i) {
        match quote {
            Some(q) => {
                if c == b'\\' && q != b'`' {
                    i += 1;
                } else if c == q {
                    quote = None;
                }
            }
            None => match c {
                b'\'' | b'"' | b'`' => quote = Some(c),
                b'(' => depth += 1,
                b')' => depth -= 1,
                _ if depth == 0 && s.get(i..).is_some_and(|r| r.starts_with(sep)) => {
                    out.push(s.get(start..i)?);
                    i += sep.len();
                    start = i;
                    continue;
                }
                _ => {}
            },
        }
        if depth < 0 {
            return None;
        }
        i += 1;
    }
    if depth != 0 || quote.is_some() {
        return None;
    }
    out.push(s.get(start..)?);
    Some(out)
}

/// The top-level `AND` terms of a plan condition (nested `AND`s flattened).
fn mysql_and_terms(s: &str) -> Vec<&str> {
    let s = mysql_unwrap(s);
    match mysql_split(s, " and ") {
        Some(parts) if parts.len() > 1 => parts.into_iter().flat_map(mysql_and_terms).collect(),
        _ => vec![s],
    }
}

/// The two tables of a term `(<a>.x = <b>.y)` with a bare column on each side.
fn mysql_equi_term(term: &str) -> Option<(String, String)> {
    let parts = mysql_split(mysql_unwrap(term), " = ")?;
    let [l, r] = parts.as_slice() else { return None };
    Some((mysql_column_table(l)?, mysql_column_table(r)?))
}

/// One block's rows: its tables multiply; a non-dependent materialized block is added once.
fn mysql_block_rows(plan: &Json, bounds: &HashMap<i64, Option<f64>>) -> f64 {
    // The tables of this block (not inside a block materialized once).
    fn tables<'a>(v: &'a Json, out: &mut Vec<&'a Json>, inner: &mut Vec<&'a Json>) {
        match v {
            Json::Object(m) => {
                if let Some(t @ Json::Object(_)) = m.get("table") {
                    out.push(t);
                }
                for (k, x) in m {
                    if k == "materialized_from_subquery" {
                        if x.get("dependent").and_then(Json::as_bool) == Some(false) && x.get("query_block").is_some() {
                            inner.push(x);
                            continue;
                        }
                        if x.get("query_block").is_none() {
                            // Shares another reference's table: counted there.
                            continue;
                        }
                    }
                    tables(x, out, inner);
                }
            }
            Json::Array(a) => a.iter().for_each(|x| tables(x, out, inner)),
            _ => {}
        }
    }
    let (mut list, mut inner) = (Vec::new(), Vec::new());
    tables(plan, &mut list, &mut inner);
    let name = |t: &Json| t.get("table_name").and_then(Json::as_str).unwrap_or_default().to_owned();
    let names: Vec<String> = list.iter().map(|t| name(t)).collect();
    let mentions = |text: &str, n: &str| !n.is_empty() && (text.contains(&format!("`{n}`.")) || text.contains(&format!("{n}.")));
    // Equality terms between bare columns of two tables of this block.
    let equi: Vec<(String, String)> = list
        .iter()
        .filter_map(|t| t.get("attached_condition").and_then(Json::as_str))
        .flat_map(mysql_and_terms)
        .filter_map(mysql_equi_term)
        .filter(|(a, b)| a != b && names.contains(a) && names.contains(b))
        .collect();
    // Joined to another table of this block by an index lookup or a column equality.
    let joined = |t: &Json, own: &str| -> bool {
        let refs = |x: &Json| -> Vec<String> {
            x.get("ref").and_then(Json::as_array).map(|a| a.iter().filter_map(Json::as_str).map(str::to_owned).collect()).unwrap_or_default()
        };
        if refs(t).iter().any(|r| r != "const") {
            return true;
        }
        list.iter().any(|o| name(o) != own && refs(o).iter().any(|r| mentions(r, own))) || equi.iter().any(|(a, b)| a == own || b == own)
    };
    let mut product = 1f64;
    for t in &list {
        let mut n = t.get("rows_examined_per_scan").and_then(Json::as_f64).unwrap_or(1.0).max(1.0);
        if list.len() > 1 && t.get("materialized_from_subquery").is_some() {
            let own = name(t);
            if let Some(b) = mysql_derived_bound(t, bounds) {
                if !joined(t, &own) {
                    n = n.max(b.unwrap_or(f64::INFINITY));
                }
            }
        }
        product *= n;
    }
    let separate: f64 = inner.iter().map(|m| mysql_block_rows(m, bounds)).sum();
    product + separate
}

fn mysql_walk(v: &Json, f: &mut dyn FnMut(&Json)) {
    match v {
        Json::Object(m) => {
            if let Some(t @ Json::Object(_)) = m.get("table") {
                f(t);
            }
            for x in m.values() {
                mysql_walk(x, f);
            }
        }
        Json::Array(a) => a.iter().for_each(|x| mysql_walk(x, f)),
        _ => {}
    }
}

/// Functions that read a JSON value by key (PostgreSQL, MySQL, SQLite).
const JSON_GETTERS: &[&str] = &[
    "json_extract", "json_value", "json_query", "json_extract_path", "json_extract_path_text", "jsonb_extract_path",
    "jsonb_extract_path_text", "jsonb_path_query", "jsonb_path_query_first", "json_unquote",
];

/// Whether the statement reads a JSON key named like sensitive data (`profile->>'phone'`,
/// `data #> '{a,mima}'`, `JSON_EXTRACT(p, '$.phone')`, `p->>'$.phone'`): the keys in the
/// string after `->`, `->>`, `#>`, `#>>` or inside a JSON getter's arguments. `sql` starts at
/// `tokens[0]`.
fn json_key_sensitive(sql: &str, tokens: &[Token], names: &HashSet<String>) -> bool {
    let base = tokens.first().map(|t| t.start).unwrap_or(0);
    let literal = |t: &Token| -> String {
        let raw = sql.get(t.start.saturating_sub(base)..t.end.saturating_sub(base)).unwrap_or_default();
        match (raw.find('\''), raw.rfind('\'')) {
            (Some(a), Some(b)) if b > a => raw.get(a + 1..b).unwrap_or_default().replace("''", "'"),
            _ => raw.to_owned(),
        }
    };
    let sensitive_key = |lit: &str| {
        lit.split(|c: char| !(c.is_alphanumeric() || c == '_'))
            .filter(|k| !k.is_empty())
            .any(|k| names.contains(&k.to_lowercase()) || suggests_sensitive(k))
    };
    let mut depth_in_getter: Vec<usize> = Vec::new();
    let mut depth = 0usize;
    for (i, t) in tokens.iter().enumerate() {
        if t.is_punct("(") {
            depth += 1;
            let callee = i.checked_sub(1).and_then(|j| tokens.get(j)).and_then(Token::name);
            if callee.is_some_and(|c| JSON_GETTERS.contains(&c.as_str())) {
                depth_in_getter.push(depth);
            }
            continue;
        }
        if t.is_punct(")") {
            if depth_in_getter.last() == Some(&depth) {
                depth_in_getter.pop();
            }
            depth = depth.saturating_sub(1);
            continue;
        }
        if t.tok != super::guard::sql::Tok::Str {
            continue;
        }
        // The operator right before the string: `->`, `->>`, `#>`, `#>>` (lexed in pieces).
        let mut op = String::new();
        let mut j = i;
        while j > 0 {
            j -= 1;
            match tokens.get(j).map(|x| &x.tok) {
                Some(super::guard::sql::Tok::Punct(p)) if p.chars().all(|c| matches!(c, '-' | '>' | '#')) && op.len() < 4 => op.insert_str(0, p),
                _ => break,
            }
        }
        let by_op = matches!(op.as_str(), "->" | "->>" | "#>" | "#>>");
        if (by_op || !depth_in_getter.is_empty()) && sensitive_key(&literal(t)) {
            return true;
        }
    }
    false
}

/// Per result column: may not go to the AI. Traced to a non-sensitive column → may; traced
/// to a sensitive one → not; not traced (computed) → only when the statement read nothing
/// sensitive (`uses_sensitive` from the database) and its text doesn't name a sensitive
/// column. Any failure: nothing goes.
/// Also says why for the owner, when more than marked columns are hidden.
async fn ai_hidden_sql(r: &QaRun<'_>, sens: &SensitiveSet, rel: &dyn RelationalConnection, res: &QueryResult, tokens: &[Token], uses_sensitive: bool) -> (Vec<bool>, Vec<String>) {
    let all = |e: DbError| (vec![true; res.columns.len()], vec![tra!(QA_AI_HIDDEN_CHECK_FAILED, error = e.message)]);
    if sens.is_empty() && sens.display_only().is_empty() {
        return (vec![false; res.columns.len()], Vec::new());
    }
    let kind = r.cfg.kind;
    // View definitions written with a marked column and a value (as the AI tools are refused).
    let mut why = Vec::new();
    let with_column;
    let looked = if kind == DbKind::Mysql { super::sqltools::withheld_definitions_qa(rel, r.database, tokens, sens).await } else { Ok(None) };
    let sens = match looked {
        Err(e) => return all(e),
        Ok(Some(super::sqltools::Withheld::Show(view, column))) => {
            let w = match column {
                Some(column) => tra!(QA_AI_HIDDEN_VIEW_DEFINITION, view, column),
                None => tra!(QA_AI_HIDDEN_VIEW_DEFINITION_UNREADABLE, view),
            };
            return (vec![true; res.columns.len()], vec![w]);
        }
        Ok(Some(super::sqltools::Withheld::ViewsColumn(views))) => {
            why.push(if views.is_empty() {
                tra!(QA_AI_HIDDEN_VIEW_DEFINITIONS_TOO_MANY, max = super::sqltools::VIEWS_LOOKED_AT)
            } else {
                let views = crate::i18n::for_owner(|| super::sqltools::withheld_views_list(&views));
                tra!(QA_AI_HIDDEN_VIEW_DEFINITIONS, views)
            });
            with_column = sens.clone().with_display_only(super::sqltools::view_definition_column());
            &with_column
        }
        Ok(None) => sens,
    };
    let (rules, unseen) = match rules_seen(kind, sens, rel, r.database, tokens).await {
        Ok(x) => x,
        Err(e) => return all(e),
    };
    match unseen_reasons(rel, &unseen).await {
        Ok(w) => why.extend(w),
        Err(e) => return all(e),
    };
    let text_rules = rules.0.clone();
    let sources = match column_sources(kind, sens, rel, r.database, res, tokens, rules).await {
        Ok(s) => s,
        Err(e) => return all(e),
    };
    let by_text = hidden_columns(&sources, tokens, &text_rules);
    let hidden = sources
        .iter()
        .zip(by_text)
        .map(|(s, t)| t || matches!(s, Source::Column { hidden: true }) || (*s == Source::Unknown && uses_sensitive))
        .collect();
    (hidden, why)
}

/// What the owner is told of the views whose definition the connection's account doesn't see
/// ([`super::sqltools::rules_seen`]), with the grant that lets DBCubby read the definition.
async fn unseen_reasons(rel: &dyn RelationalConnection, found: &[super::sqltools::Unseen]) -> DbResult<Vec<String>> {
    use super::sqltools::UnseenWhy;
    let grants = super::sqltools::show_view_grants(rel, found).await?;
    // Shown to the owner in the UI language, names and all.
    let sep = crate::i18n::for_owner(|| crate::i18n::text(&crate::i18n::msg::AGENT_MCP_LIST_SEP));
    Ok(found
        .iter()
        .zip(grants)
        .map(|(u, grant)| {
            let view = &u.view;
            match &u.why {
                UnseenWhy::Marked => tra!(QA_AI_HIDDEN_VIEW_UNSEEN_MARKED, view, grant),
                UnseenWhy::Typed => tra!(QA_AI_HIDDEN_VIEW_UNSEEN, view, columns = u.hidden.join(sep), grant),
                UnseenWhy::Failed(error) => tra!(QA_AI_HIDDEN_VIEW_UNSEEN_FAILED, view, error, grant),
            }
        })
        .collect())
}

// ---------------------------------------------------------------------------------------
// SQLite
// ---------------------------------------------------------------------------------------

async fn run_sqlite(r: &QaRun<'_>, src: &str) -> DbResult<QaOut> {
    let checked = check_read(Dialect::Sqlite, src).map_err(denied)?;
    if !qa_first_ok(&checked.first) {
        return Err(denied(super::guard::sql::Rejection::new(trs!(QA_ONLY_PLAIN_QUERIES))));
    }
    one_statement(DbKind::Sqlite, src)?;
    let path = r
        .cfg
        .file_path
        .clone()
        .filter(|p| !p.trim().is_empty())
        .ok_or_else(|| DbError::config(tras!(AGENT_MCP_SQLITE_CONNECTION_HAS_NO_DATABASE)))?;
    let guard = crate::drivers::sqlite::AgentGuard::default();
    let conn = Arc::new(crate::drivers::sqlite::SqliteConnection::open_agent(path, r.limits.timeout, guard.clone()).await?);
    let rel: Arc<dyn RelationalConnection> = conn.clone();
    *r.running.lock().unwrap_or_else(|e| e.into_inner()) = Some(AnyConnection::Relational(rel.clone()));
    let out = async {
        let est = sqlite_estimate(rel.as_ref(), &checked.sql).await.judge(&r.limits);
        if r.check_plan && est.slow() {
            return Err(est.error());
        }
        let uses = if r.ai_sens.is_empty() {
            false
        } else {
            match conn.agent_reads(&checked.sql, guard.clone()).await {
                Ok(reads) => reads.iter().any(|(t, c)| r.ai_sens.column(None, None, t, c) || r.ai_sens.table_blocked(t)),
                Err(_) => true,
            }
        };
        let started = Instant::now();
        let (res, cut) = bounded(&rel, DbKind::Sqlite, &checked.sql, r.limits.max_rows, &r.limits).await?;
        let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
        let (ai_hidden, ai_hidden_why) = if json_key_sensitive(&checked.sql, &checked.tokens, &r.ai_sens.names(None)) {
            (vec![true; res.columns.len()], vec![tras!(QA_AI_HIDDEN_JSON_KEY).to_owned()])
        } else {
            ai_hidden_sql(r, r.ai_sens, rel.as_ref(), &res, &checked.tokens, uses).await
        };
        let (res, truncated) = truncate(res, r.limits.max_rows);
        Ok(QaOut { result: res, ai_hidden, ai_hidden_why, all_hidden: None, objects_as_text: Vec::new(), truncated, elapsed_ms, estimate: Some(est), cut })
    }
    .await;
    *r.running.lock().unwrap_or_else(|e| e.into_inner()) = None;
    let _ = rel.close().await;
    out
}

/// SQLite has no costs: the product of the row counts (`max(rowid)`) of the tables the plan
/// scans whole (`SCAN t` without an index) stands for the rows read.
/// Identifier-ish words of `sql`, lower-cased, quotes taken off (for finding aliases).
fn sql_words(sql: &str) -> Vec<String> {
    sql.split(|c: char| !(c.is_alphanumeric() || c == '_' || c == '$'))
        .filter(|w| !w.is_empty())
        .map(str::to_lowercase)
        .collect()
}

/// The table `name` (as EXPLAIN QUERY PLAN prints it: a table or an alias) stands for.
fn sqlite_table_of(name: &str, tables: &[String], words: &[String]) -> Option<String> {
    let n = name.to_lowercase();
    if let Some(t) = tables.iter().find(|t| t.to_lowercase() == n) {
        return Some(t.clone());
    }
    for (i, w) in words.iter().enumerate() {
        let alias_at = match words.get(i + 1).map(String::as_str) {
            Some("as") => i + 2,
            _ => i + 1,
        };
        if words.get(alias_at).is_some_and(|a| *a == n) {
            if let Some(t) = tables.iter().find(|t| t.to_lowercase() == *w) {
                return Some(t.clone());
            }
        }
    }
    None
}

async fn sqlite_rows(rel: &dyn RelationalConnection, table: &str) -> f64 {
    let quoted = format!("\"{}\"", table.replace('"', "\"\""));
    rel.execute(&format!("SELECT max(rowid) FROM {quoted}"), 1)
        .await
        .ok()
        .and_then(|v| v.into_iter().last())
        .and_then(|q| q.rows.first().and_then(|row| row.first()).cloned())
        .and_then(|c| match c {
            Cell::Text(t) => t.parse::<f64>().ok(),
            _ => None,
        })
        .unwrap_or(1.0_f64)
}

/// Rows the plan reads: the product of the tables scanned without an index. A scan of
/// something that isn't a table found in the query (a view, a subquery, an alias that can't be
/// matched) counts as the largest table the query names — rather too slow than too fast.
async fn sqlite_estimate(rel: &dyn RelationalConnection, sql: &str) -> Estimate {
    let mut est = Estimate::default();
    let Ok(plan) = rel.execute(&format!("EXPLAIN QUERY PLAN {sql}"), 1000).await else { return est };
    let Some(q) = plan.into_iter().last() else { return est };
    let tables: Vec<String> = rel
        .execute("SELECT name FROM sqlite_master WHERE type = 'table' LIMIT 10000", 10_000)
        .await
        .ok()
        .and_then(|v| v.into_iter().last())
        .map(|q| q.rows.iter().filter_map(|r| r.first().and_then(text)).collect())
        .unwrap_or_default();
    let words = sql_words(sql);
    let mut largest: Option<f64> = None;
    let detail_col = q.columns.iter().position(|c| c.name.eq_ignore_ascii_case("detail")).unwrap_or(3);
    let mut product = 1f64;
    let mut scans = 0usize;
    for row in &q.rows {
        let Some(d) = row.get(detail_col).and_then(text) else { continue };
        let Some(rest) = d.strip_prefix("SCAN ") else { continue };
        if d.contains("USING INDEX") || d.contains("USING COVERING INDEX") || d.contains("USING INTEGER PRIMARY KEY") {
            continue;
        }
        // Older SQLite: "SCAN TABLE t AS a"; newer: "SCAN a".
        let rest = rest.strip_prefix("TABLE ").unwrap_or(rest);
        let name = rest.split_whitespace().next().unwrap_or_default().trim_matches('"');
        if name.is_empty() || name.contains('(') || name.eq_ignore_ascii_case("CONSTANT") {
            continue;
        }
        let n = match sqlite_table_of(name, &tables, &words) {
            Some(t) => sqlite_rows(rel, &t).await,
            None => {
                if largest.is_none() {
                    let mut m = 1.0_f64;
                    for t in tables.iter().filter(|t| words.contains(&t.to_lowercase())).take(50) {
                        m = m.max(sqlite_rows(rel, t).await);
                    }
                    largest = Some(m);
                }
                largest.unwrap_or(1.0)
            }
        };
        product *= n.max(1.0);
        scans += 1;
        if scans >= 2 && n > 10_000.0 {
            est.cartesian = est.cartesian || product > 100_000_000.0;
        }
    }
    est.rows = Some(product);
    est
}

// ---------------------------------------------------------------------------------------
// MongoDB
// ---------------------------------------------------------------------------------------

async fn run_mongo(r: &QaRun<'_>, src: &str) -> DbResult<QaOut> {
    let op = check_mongo(src)?;
    let db = mongo_database(&op, r.database.or(r.cfg.database.as_deref()))?;
    let collection = op.collection().unwrap_or_default().to_owned();
    if mongo_system(&collection) {
        return Err(deny(tra!(AGENT_MCP_SYSTEM_COLLECTION_COLLECTION_CANT_READ, collection), tras!(AGENT_MCP_SYSTEM_COLLECTIONS_ACCOUNTS_ROLES_PASSWORD)));
    }
    let slot = r.conns.get(r.state, r.cfg, &ConnAccess::default(), None, false, r.limits.timeout).await?;
    let client = slot
        .conn
        .document()?
        .mongo_client()
        .ok_or_else(|| DbError::internal(tras!(AGENT_MCP_NO_MONGODB_CLIENT)))?;
    let _busy = slot.running();
    *r.running.lock().unwrap_or_else(|e| e.into_inner()) = Some(slot.conn.clone());
    let d = client.database(&db);
    let max = r.limits.max_rows;
    let tl = r.limits.timeout;
    let map = |e: mongodb::error::Error| {
        let s = e.to_string();
        if s.contains("MaxTimeMSExpired") || s.contains("exceeded time limit") {
            timeout_error(&r.limits)
        } else {
            crate::drivers::mongodb::map_err(e)
        }
    };
    let out = async {
        // What the views among the names read, before anything is run on them.
        let mut views = mongo_views(&client, &db, &collection, &op, r.ai_sens, tl).await?;
        let marked = !r.ai_sens.is_empty();
        let mut rewrite = Rewrite::default();
        let coll = d.collection::<Document>(&collection);
        // The plan first (find and aggregate).
        let mut est = Estimate::default();
        let explain_cmd = match &op {
            ReadOp::Find { filter, limit, .. } => Some((doc! {"find": &collection, "filter": to_doc(filter)?}, limit.is_some_and(|l| l > 0))),
            ReadOp::Aggregate { pipeline, .. } => {
                let stages: Vec<Bson> = pipeline.iter().map(|s| to_doc(s).map(Bson::Document)).collect::<DbResult<_>>()?;
                let limited = mongo_limited(pipeline);
                Some((doc! {"aggregate": &collection, "pipeline": stages, "cursor": {}}, limited))
            }
            _ => None,
        };
        if let Some((cmd, limited)) = explain_cmd {
            let ex = d
                .run_command(doc! {"explain": cmd, "verbosity": "queryPlanner"})
                .await
                .ok()
                .map(|x| crate::drivers::mongodb::to_json(&Bson::Document(x)));
            let collscan = ex.as_ref().is_some_and(|x| x.to_string().contains("\"COLLSCAN\""));
            if collscan && !limited {
                let n = coll.estimated_document_count().await.unwrap_or(0) as f64;
                est.rows = Some(n);
                est.full_scan = n > r.limits.max_est_rows / 10.0;
            }
        }
        let est = est.judge(&r.limits);
        if r.check_plan && est.slow() {
            return Err(est.error());
        }
        let started = Instant::now();
        let mut bytes = 0usize;
        let mut capped = false;
        let (docs, more): (Vec<Document>, bool) = match &op {
            ReadOp::Find { filter, projection, sort, skip, limit, .. } => {
                // The query's own `.limit(n)` (n within ours) is all it asks for: reading n is
                // the whole answer, not a cut one. Otherwise one more than
                // shown tells whether there are more.
                let own = limit.filter(|l| *l > 0).map(|l| l as usize).filter(|l| *l <= max);
                let want = own.unwrap_or(max);
                let fetch = if own.is_some() { want } else { want + 1 };
                let mut f = to_doc(filter)?;
                let mut p = projection.as_ref().map(to_doc).transpose()?;
                {
                    let mut docs: Vec<&mut Document> = vec![&mut f];
                    if let Some(p) = p.as_mut() {
                        docs.push(p);
                    }
                    rewrite.add(hide_text(&client, tl, marked, &mut docs).await);
                }
                let mut a = coll.find(f).limit(fetch as i64).max_time(tl);
                if let Some(p) = p {
                    a = a.projection(p);
                }
                if let Some(s) = sort {
                    a = a.sort(to_doc(s)?);
                }
                if let Some(s) = skip {
                    a = a.skip(*s);
                }
                let mut cursor = a.await.map_err(map)?;
                let mut docs: Vec<Document> = Vec::new();
                while docs.len() < fetch && !capped {
                    let Some(d) = cursor.try_next().await.map_err(map)? else { break };
                    bytes += doc_bytes(&d);
                    capped = bytes >= RESULT_MAX_BYTES;
                    docs.push(d);
                }
                let more = docs.len() > want || (capped && docs.len() < fetch);
                docs.truncate(want);
                (docs, more)
            }
            ReadOp::Aggregate { pipeline, .. } => {
                let mut stages: Vec<Document> = pipeline.iter().map(to_doc).collect::<DbResult<_>>()?;
                {
                    let mut docs: Vec<&mut Document> = stages.iter_mut().collect();
                    rewrite.add(hide_text(&client, tl, marked, &mut docs).await);
                }
                stages.push(doc! {"$limit": (max + 1) as i64});
                let mut cursor = coll.aggregate(stages).max_time(tl).await.map_err(map)?;
                let mut docs: Vec<Document> = Vec::new();
                while docs.len() <= max && !capped {
                    let Some(d) = cursor.try_next().await.map_err(map)? else { break };
                    bytes += doc_bytes(&d);
                    capped = bytes >= RESULT_MAX_BYTES;
                    docs.push(d);
                }
                let more = docs.len() > max || capped;
                docs.truncate(max);
                (docs, more)
            }
            ReadOp::Count { filter, .. } => {
                let mut f = to_doc(filter)?;
                rewrite.add(hide_text(&client, tl, marked, &mut [&mut f]).await);
                let n = coll.count_documents(f).max_time(tl).await.map_err(map)?;
                (vec![doc! {"count": n as i64}], false)
            }
            ReadOp::Distinct { field, filter, .. } => {
                let mut f = to_doc(filter)?;
                rewrite.add(hide_text(&client, tl, marked, &mut [&mut f]).await);
                let vals = coll.distinct(field, f).max_time(tl).await.map_err(map)?;
                let more = vals.len() > max;
                (vals.into_iter().take(max).map(|v| doc! {field.as_str(): v}).collect(), more)
            }
            _ => return Err(denied(super::guard::sql::Rejection::new(trs!(QA_ONLY_PLAIN_QUERIES)))),
        };
        let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
        let mut result = docs_result(&docs, more);
        views.hide_all |= rewrite.unclear;
        let (mut ai_hidden, all_hidden) = mongo_ai_hidden(&op, &db, &collection, r.ai_sens, &docs, &result, &views);
        let objects_as_text = if rewrite.done { objects_as_text(&docs, &result) } else { Vec::new() };
        for (h, t) in ai_hidden.iter_mut().zip(&objects_as_text) {
            *h |= *t;
        }
        let mut cut = Cut { bytes_capped: capped, cells_cut: 0 };
        for row in &mut result.rows {
            cut.cells_cut += row.iter_mut().map(cut_cell).filter(|c| *c).count();
        }
        Ok(QaOut { truncated: more, result, ai_hidden, ai_hidden_why: Vec::new(), all_hidden, objects_as_text, elapsed_ms, estimate: Some(est), cut })
    }
    .await;
    *r.running.lock().unwrap_or_else(|e| e.into_inner()) = None;
    out
}

/// MongoDB's own databases: accounts, the replication log, cluster settings.
const MONGO_SYSTEM_DBS: &[&str] = &["admin", "local", "config"];

/// The databases Ask never reads (MySQL `mysql`; MongoDB `admin` / `local` / `config`), refused
/// the same way when running and before anything about them is sent to the AI.
/// PostgreSQL has none here: its catalogs are schemas inside every database, read the usual
/// way, and `template0` takes no connections.
pub fn system_database(kind: DbKind, database: Option<&str>) -> DbResult<()> {
    let Some(db) = database.map(str::trim).filter(|d| !d.is_empty()) else { return Ok(()) };
    match kind {
        DbKind::Mysql if db.eq_ignore_ascii_case("mysql") => {
            Err(deny(tras!(AGENT_MCP_QUERIES_MYSQL_SYSTEM_DATABASE_ARENT), tras!(AGENT_MCP_USE_ANOTHER_DATABASE)))
        }
        DbKind::Mongodb if MONGO_SYSTEM_DBS.contains(&db.to_ascii_lowercase().as_str()) => {
            Err(DbError::query(tr!(QA_MONGO_SYSTEM_DB, db)).with_code(QA_REFUSED))
        }
        _ => Ok(()),
    }
}

/// The database a statement reads: only the one selected for the connection (or the tab);
/// `getSiblingDB` naming another one is refused, and so are MongoDB's own databases.
pub fn mongo_database(op: &ReadOp, selected: Option<&str>) -> DbResult<String> {
    let selected = selected.map(str::trim).filter(|d| !d.is_empty());
    let db = match (op.db().map(str::trim), selected) {
        (Some(other), Some(sel)) if other != sel => {
            return Err(DbError::query(tr!(QA_MONGO_OTHER_DB, db = sel, other)).with_code(QA_REFUSED));
        }
        (_, Some(sel)) => sel.to_owned(),
        (Some(other), None) => {
            return Err(DbError::query(tr!(QA_MONGO_OTHER_DB, db = "-", other)).with_code(QA_REFUSED));
        }
        (None, None) => return Err(DbError::config(tras!(AGENT_MCP_CONNECTION_HAS_NO_DEFAULT_DATABASE))),
    };
    system_database(DbKind::Mongodb, Some(&db))?;
    Ok(db)
}

/// A document's size as stored (BSON), for the byte limit.
fn doc_bytes(d: &Document) -> usize {
    mongodb::bson::to_vec(d).map(|v| v.len()).unwrap_or(RESULT_MAX_BYTES)
}

/// What [`hide_text`] did.
#[derive(Debug, Default, Clone, Copy)]
struct Rewrite {
    /// Something was rewritten.
    done: bool,
    /// Something couldn't be (what it converts to is worked out at run time).
    unclear: bool,
}

impl Rewrite {
    fn add(&mut self, other: Rewrite) {
        self.done |= other.done;
        self.unclear |= other.unclear;
    }
}

/// With anything marked, on MongoDB 8 and later: `$toString` and `$convert` to text rewritten in
/// `docs` before they run, as for the AI tools (an object or array gives `[已隐藏]`,
/// [`hide_objects_as_text`]); the owner sees the same, with a note ([`objects_as_text`]). When
/// one can't be rewritten nothing of the result goes to the AI.
async fn hide_text(client: &mongodb::Client, timeout: Duration, marked: bool, docs: &mut [&mut Document]) -> Rewrite {
    if !marked || !docs.iter().any(|d| converts_to_text(&Bson::Document((**d).clone()))) {
        return Rewrite::default();
    }
    if !objects_become_text(server_major(client, timeout).await) {
        return Rewrite::default();
    }
    let mut out = Rewrite { done: true, unclear: false };
    for d in docs.iter_mut() {
        let mut b = Bson::Document(std::mem::take(&mut **d));
        out.unclear |= hide_objects_as_text(&mut b).is_err();
        if let Bson::Document(x) = b {
            **d = x;
        }
    }
    out
}

/// After a rewrite ([`hide_text`]): the columns where some value shows `[已隐藏]` for text made
/// of an object. The owner is told why, and they don't go to the AI.
fn objects_as_text(docs: &[Document], res: &QueryResult) -> Vec<bool> {
    fn holds(v: &Bson, depth: usize) -> bool {
        match v {
            _ if depth > 64 => true,
            Bson::String(s) => s.contains(HIDDEN),
            Bson::Document(d) => d.values().any(|x| holds(x, depth + 1)),
            Bson::Array(a) => a.iter().any(|x| holds(x, depth + 1)),
            _ => false,
        }
    }
    res.columns.iter().map(|c| docs.iter().any(|d| d.get(&c.name).is_some_and(|v| holds(v, 0)))).collect()
}

fn to_doc(v: &Json) -> DbResult<Document> {
    match crate::drivers::mongodb::shell::to_bson(v.clone()).map_err(|e| DbError::query(e.to_string()))? {
        Bson::Document(d) => Ok(d),
        _ => Err(DbError::query(tra!(AGENT_MCP_WHAT_SHOULD_DOCUMENT, what = "filter"))),
    }
}

/// Documents as a table: the top-level fields in the order first seen (at most 100), nested
/// values as JSON text.
pub fn docs_result(docs: &[Document], more: bool) -> QueryResult {
    let mut names: Vec<String> = Vec::new();
    for d in docs {
        for k in d.keys() {
            if names.len() < 100 && !names.iter().any(|n| n == k) {
                names.push(k.clone());
            }
        }
    }
    let rows = docs
        .iter()
        .map(|d| {
            names
                .iter()
                .map(|n| match d.get(n) {
                    None | Some(Bson::Null) => Cell::Null,
                    Some(Bson::Int32(i)) => Cell::text(i.to_string()),
                    Some(Bson::Int64(i)) => Cell::text(i.to_string()),
                    Some(Bson::Double(f)) => Cell::text(f.to_string()),
                    Some(Bson::Boolean(b)) => Cell::text(b.to_string()),
                    Some(Bson::String(s)) => Cell::text(s.clone()),
                    Some(Bson::ObjectId(o)) => Cell::text(o.to_hex()),
                    Some(Bson::DateTime(t)) => Cell::text(t.try_to_rfc3339_string().unwrap_or_else(|_| t.to_string())),
                    Some(Bson::Decimal128(x)) => Cell::text(x.to_string()),
                    Some(other) => Cell::text(crate::drivers::mongodb::to_json(other).to_string()),
                })
                .collect()
        })
        .collect();
    QueryResult {
        columns: names
            .into_iter()
            .map(|n| {
                let numeric = docs.iter().all(|d| matches!(d.get(&n), None | Some(Bson::Null | Bson::Int32(_) | Bson::Int64(_) | Bson::Double(_) | Bson::Decimal128(_))))
                    && docs.iter().any(|d| d.get(&n).is_some_and(|v| !matches!(v, Bson::Null)));
                let dates = docs.iter().any(|d| matches!(d.get(&n), Some(Bson::DateTime(_))));
                let kind = if numeric { ValueKind::Number } else if dates { ValueKind::Temporal } else { ValueKind::Text };
                ColumnMeta { name: n, type_name: String::new(), kind, origin: None }
            })
            .collect(),
        rows,
        is_query: true,
        has_more: more,
        ..Default::default()
    }
}

/// An aggregate is bounded only by a `$limit` that comes before every stage that has to see
/// all its input (`$group`, `$sort`, `$count`, `$bucket`…): a `$group` over a collection
/// scan still reads the whole collection.
fn mongo_limited(pipeline: &[Json]) -> bool {
    const WHOLE: &[&str] = &["$group", "$sort", "$count", "$bucket", "$bucketAuto", "$sortByCount", "$setWindowFields", "$facet", "$densify", "$fill"];
    for st in pipeline {
        if st.get("$limit").is_some() {
            return true;
        }
        if WHOLE.iter().any(|w| st.get(*w).is_some()) {
            return false;
        }
    }
    false
}

/// What 问答 may send of a read that goes through views ([`super::mongoviews`]).
#[derive(Debug, Default)]
struct QaViews {
    /// Sensitive field paths of what the views give (and of what they join in).
    paths: Vec<String>,
    /// A view moves a sensitive value, can't be followed or can't be looked up: nothing goes.
    hide_all: bool,
}

/// Looks up the collection and what the pipeline joins in, and follows the views among them.
/// A view that reads what 问答 never reads (system collections…) is refused like the collection
/// itself; one whose sensitive values can't be placed hides the whole result from the AI (the
/// owner still sees it). Field names that look sensitive in a view's pipeline count as marked on
/// every collection under it, so that a view renaming `password` hides it too.
async fn mongo_views(client: &mongodb::Client, db: &str, collection: &str, op: &ReadOp, sens: &SensitiveSet, timeout: Duration) -> DbResult<QaViews> {
    let mut joined = Vec::new();
    if let ReadOp::Aggregate { pipeline, .. } = op {
        // Checked already by check_mongo: same database, no system collections.
        let _ = mongo_joined(&Json::Array(pipeline.clone()), &mut joined, 0);
    }
    let mut names = vec![(db.to_owned(), collection.to_owned())];
    names.extend(joined.into_iter().map(|c| (db.to_owned(), c)));
    let cat = Catalog::look_up(client, &names, timeout).await;
    let marked: HashSet<String> = sens.names(Some(db));
    let sensitive_name = |k: &str| {
        let l = k.trim_start_matches('$').to_lowercase();
        marked.contains(&l) || suggests_sensitive(&l)
    };
    let mut words = Vec::new();
    let mut out = QaViews::default();
    for p in cat.pipelines() {
        json_words(&p, &mut words);
        out.hide_all |= mongo_unclear_in(&p, &sensitive_name, VIEW_UNCLEAR);
    }
    words.retain(|w| w.split('.').any(&sensitive_name));
    let marks = |d: &str, c: &str| {
        let mut v = sens.fields(Some(d), c);
        v.extend(words.iter().cloned());
        v
    };
    let rules = Rules::new(&cat, &marks, !sens.is_empty(), timeout);
    for (d, n) in &names {
        match rules.read(d, n) {
            Ok(p) => out.paths.extend(p.all()),
            Err(why) if why.hides_only() => out.hide_all = true,
            Err(why) => return Err(why.error()),
        }
    }
    Ok(out)
}

/// MongoDB gives no column origins: when the query names any sensitive field (marked, or
/// named like one), reads other collections in (`$lookup`, `$graphLookup`, `$unionWith`,
/// `$facet`) or uses whole documents / computed paths (`$$ROOT`, `$objectToArray`) while
/// anything is marked, nothing goes; otherwise a column goes unless a sensitive name is its
/// key or a key anywhere inside its values.
fn mongo_ai_hidden(op: &ReadOp, db: &str, coll: &str, sens: &SensitiveSet, docs: &[Document], res: &QueryResult, views: &QaViews) -> (Vec<bool>, Option<AllHidden>) {
    let n = res.columns.len();
    if views.hide_all {
        return (vec![true; n], None);
    }
    let marked: HashSet<String> = sens
        .fields(Some(db), coll)
        .iter()
        .chain(sens.names(Some(db)).iter())
        .chain(views.paths.iter())
        .flat_map(|p| shown(p).split('.').map(str::to_lowercase).collect::<Vec<_>>())
        .collect();
    // A field whose name has dots in it (`"dot.ted"`) by each of its parts.
    let sensitive_name = |k: &str| {
        let l = k.trim_start_matches('$').to_lowercase();
        marked.contains(&l) || suggests_sensitive(&l) || (l.contains('.') && l.split('.').any(|p| marked.contains(p)))
    };
    let (query, parts) = match op {
        ReadOp::Find { filter, projection, sort, .. } => {
            let mut parts = vec![(filter.clone(), Part::Filter)];
            parts.extend(projection.iter().map(|p| (p.clone(), Part::Projection)));
            (json!([filter, projection, sort]), parts)
        }
        ReadOp::Aggregate { pipeline, .. } => (Json::Array(pipeline.clone()), vec![(Json::Array(pipeline.clone()), Part::Pipeline)]),
        ReadOp::Count { filter, .. } => (filter.clone(), vec![(filter.clone(), Part::Filter)]),
        ReadOp::Distinct { field, filter, .. } => (json!([field, filter]), vec![(filter.clone(), Part::Filter)]),
        _ => return (vec![true; n], None),
    };
    // A field, object key or variable of a sensitive name made by the query (the AI tools'
    // rule): compared with a field hidden by name, it gives the value away.
    let made = |(v, part): &(Json, Part)| {
        crate::drivers::mongodb::shell::to_bson(v.clone()).map_or(true, |b| made_name(&b, *part, &sensitive_name).is_some())
    };
    if parts.iter().any(made) {
        return (vec![true; n], Some(AllHidden::MadeName));
    }
    let mut words = Vec::new();
    json_words(&query, &mut words);
    // Field paths that can't be read from the text: whole documents, documents turned into
    // key / value pairs, names worked out at run time, other collections read in. Whatever
    // is marked (or nothing), nothing of such a result goes.
    if words.iter().any(|w| w.split('.').any(&sensitive_name)) || mongo_unclear(&query, &sensitive_name) {
        return (vec![true; n], None);
    }
    // With anything marked, an operator not known here ([`super::mongoexpr`]).
    if !sens.is_empty() && crate::drivers::mongodb::shell::to_bson(query.clone()).map_or(true, |b| unknown_operator(&b).is_some()) {
        return (vec![true; n], None);
    }
    let hidden = res
        .columns
        .iter()
        .map(|c| {
            sensitive_name(&c.name)
                || docs.iter().any(|d| d.get(&c.name).is_some_and(|v| bson_has_key(v, &sensitive_name, 0)))
        })
        .collect();
    (hidden, None)
}

/// Operators whose field paths can't be read from the text.
const MONGO_UNCLEAR: &[&str] = &[
    "$lookup", "$graphLookup", "$unionWith", "$facet", "$objectToArray", "$getField", "$setField", "$unsetField",
    "$function", "$accumulator",
];

/// The same in a view's pipeline, but for what joins in other collections: where their fields
/// go is followed ([`super::mongoviews`]).
const VIEW_UNCLEAR: &[&str] = &["$objectToArray", "$getField", "$setField", "$unsetField", "$function", "$accumulator"];

/// Whether `query` uses a field path that can't be read from its text: the operators above,
/// whole-document variables (`$$ROOT`, `$$CURRENT`), or a name pieced together with
/// `$concat` (its literal parts, joined, name a sensitive field: `['pass', 'word']`).
fn mongo_unclear(query: &Json, sensitive: &dyn Fn(&str) -> bool) -> bool {
    mongo_unclear_in(query, sensitive, MONGO_UNCLEAR)
}

fn mongo_unclear_in(query: &Json, sensitive: &dyn Fn(&str) -> bool, unclear: &[&str]) -> bool {
    fn walk(v: &Json, sensitive: &dyn Fn(&str) -> bool, unclear: &[&str], depth: usize) -> bool {
        if depth > 64 {
            return true;
        }
        match v {
            Json::Object(m) => m.iter().any(|(k, x)| {
                if unclear.contains(&k.as_str()) {
                    return true;
                }
                if k == "$concat" {
                    if let Json::Array(parts) = x {
                        let joined: String = parts.iter().filter_map(Json::as_str).filter(|p| !p.starts_with('$')).collect();
                        if joined.split('.').any(sensitive) {
                            return true;
                        }
                    }
                }
                walk(x, sensitive, unclear, depth + 1)
            }),
            Json::Array(a) => a.iter().any(|x| walk(x, sensitive, unclear, depth + 1)),
            Json::String(s) => {
                let u = s.to_ascii_uppercase();
                u.starts_with("$$ROOT") || u.starts_with("$$CURRENT")
            }
            _ => false,
        }
    }
    walk(query, sensitive, unclear, 0)
}

/// Keys and string values of a JSON value (field paths are both).
fn json_words(v: &Json, out: &mut Vec<String>) {
    match v {
        Json::Object(m) => {
            for (k, x) in m {
                out.push(k.clone());
                json_words(x, out);
            }
        }
        Json::Array(a) => a.iter().for_each(|x| json_words(x, out)),
        Json::String(s) => out.push(s.trim_start_matches('$').to_owned()),
        _ => {}
    }
}

fn bson_has_key(v: &Bson, sensitive: &dyn Fn(&str) -> bool, depth: usize) -> bool {
    if depth > 64 {
        return true;
    }
    match v {
        Bson::Document(d) => d.iter().any(|(k, x)| sensitive(k) || bson_has_key(x, sensitive, depth + 1)),
        Bson::Array(a) => a.iter().any(|x| bson_has_key(x, sensitive, depth + 1)),
        _ => false,
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;
    use crate::agent::access::Sensitive;

    #[test]
    fn mongo_nested_too_deep_is_an_error() {
        for s in crate::agent::guard::mongo::tests::nested() {
            assert!(check_mongo(&s).is_err(), "{}", &s[..60]);
        }
    }

    fn sens(table: &str, col: &str) -> SensitiveSet {
        SensitiveSet::new(&[Sensitive { database: None, schema: None, table: table.into(), name: col.into() }])
    }

    #[test]
    fn text_check() {
        assert!(check_text(DbKind::Postgres, "select count(*) from users").is_ok());
        for bad in [
            "delete from users",
            "with d as (delete from users returning *) select * from d",
            "select 1; drop table users",
            "select * from users for update",
            "select * from users for share",
            "select * into t2 from users",
            "select set_config('a','b',false)",
            "select nextval('s')",
            "select pg_sleep(100)",
            "select query_to_xml('delete from users', true, true, '')",
            "select query_to_xmlschema('select 1', true, true, '')",
            "select query_to_xml_and_xmlschema('select 1', true, true, '')",
            "select cursor_to_xml('c', 1, true, true, '')",
            "select table_to_xml('users', true, true, '')",
            "select schema_to_xml('public', true, true, '')",
            "select database_to_xml(true, true, '')",
            "select dblink('host=x', 'select 1')",
            "select dblink_exec('host=x', 'drop table t')",
            "select pg_read_file('/etc/passwd')",
            "select pg_read_binary_file('/etc/passwd')",
            "select pg_ls_dir('.')",
            "select pg_stat_file('postgresql.conf')",
            "select lo_import('/etc/passwd')",
            "select lo_export(1, '/tmp/x')",
            "select lo_unlink(1)",
            "select pg_terminate_backend(1)",
            "select pg_cancel_backend(1)",
            "select pg_reload_conf()",
            "select pg_rotate_logfile()",
            "select pg_switch_wal()",
            "select pg_create_restore_point('x')",
            "select pg_notify('c', 'x')",
            "select pg_logical_emit_message(true, 'p', 'x')",
            "select pg_advisory_lock(1)",
            "select pg_try_advisory_lock(1)",
            "select pg_advisory_xact_lock(1)",
            "explain select 1",
            "show all",
            "/* x */ delete from users",
            "select 1 -- \n; delete from users",
        ] {
            assert!(check_text(DbKind::Postgres, bad).is_err(), "{bad}");
        }
        for bad in [
            "select get_lock('a', 1)",
            "select release_lock('a')",
            "select release_all_locks()",
            "select load_file('/etc/passwd')",
            "select source_pos_wait('f', 1)",
            "select master_pos_wait('f', 1)",
            "select wait_for_executed_gtid_set('x')",
            "select * from t for share",
            "select * from t lock in share mode",
            "select a into @x from t",
            "select * from t into outfile '/tmp/x'",
            "select sleep(10)",
            "/*! delete from t */ select 1",
            "update t set a = 1",
        ] {
            assert!(check_text(DbKind::Mysql, bad).is_err(), "{bad}");
        }
        for bad in ["attach database 'x' as y", "pragma writable_schema = on", "insert into t values (1)", "select load_extension('x')", "select readfile('/etc/passwd')"] {
            assert!(check_text(DbKind::Sqlite, bad).is_err(), "{bad}");
        }
        assert!(check_text(DbKind::Mongodb, "db.users.find({age: {$gt: 3}})").is_ok());
        assert!(check_text(DbKind::Mongodb, "db.orders.aggregate([{$group: {_id: '$city', n: {$sum: 1}}}])").is_ok());
        for bad in [
            "db.users.aggregate([{$out: 'x'}])",
            "db.users.aggregate([{$merge: {into: 'x'}}])",
            "db.users.find({$where: 'sleep(1000)'})",
            "db.users.aggregate([{$currentOp: {}}])",
            "db.users.aggregate([{$listSessions: {}}])",
            "db.users.aggregate([{$collStats: {}}])",
            "db.users.aggregate([{$lookup: {from: 'x', pipeline: [{$out: 'y'}], as: 'z'}}])",
            "db.users.aggregate([{$group: {_id: 1, x: {$accumulator: {}}}}])",
            "db.users.deleteMany({})",
            "db.users.insertOne({a: 1})",
            "db.users.drop()",
        ] {
            assert!(check_text(DbKind::Mongodb, bad).is_err(), "{bad}");
        }
        assert!(check_text(DbKind::Redis, "GET x").is_err());
    }

    #[test]
    fn estimates() {
        let l = QaLimits::default();
        assert!(!Estimate { cost: Some(10.0), rows: Some(10.0), ..Default::default() }.judge(&l).slow());
        assert_eq!(Estimate { cost: Some(2e6), ..Default::default() }.judge(&l).reason, "cost");
        assert_eq!(Estimate { rows: Some(2e7), ..Default::default() }.judge(&l).reason, "rows");
        assert_eq!(Estimate { cartesian: true, ..Default::default() }.judge(&l).reason, "cartesian");
        let nl = json!({"Node Type": "Nested Loop", "Plans": [{"Node Type": "Seq Scan", "Plan Rows": 50000.0}, {"Node Type": "Seq Scan", "Plan Rows": 40000.0}]});
        assert!(pg_cartesian(&nl));
        let joined = json!({"Node Type": "Nested Loop", "Plans": [{"Node Type": "Seq Scan", "Plan Rows": 50000.0}, {"Node Type": "Index Scan", "Plan Rows": 40000.0, "Index Cond": "(b.id = a.b_id)"}]});
        assert!(!pg_cartesian(&joined));
    }

    fn pg_node_reads_sensitive_all(node: &Json, s: &SensitiveSet, db: Option<&str>) -> bool {
        pg_node_reads_sensitive(node, PG_EXPR_KEYS, s, db)
    }

    #[test]
    fn pg_plans() {
        let s = sens("users", "password");
        let scan = |out: &[&str], rel: &str| json!({"Node Type": "Seq Scan", "Parent Relationship": "Outer", "Relation Name": rel, "Schema": "public", "Alias": rel, "Output": out});
        let all = ["id", "name", "password"];
        // count(*) over a scan listing every column (physical tlist): nothing sensitive read.
        let agg = |out: &[&str]| json!({"Node Type": "Aggregate", "Output": out, "Plans": [scan(&all, "users")]});
        assert!(!pg_plan_reads_sensitive(&agg(&["count(*)"]), &s, None));
        assert!(!pg_plan_reads_sensitive(&agg(&["count(*)", "max(name)"]), &s, None));
        assert!(pg_plan_reads_sensitive(&agg(&["max(password)"]), &s, None));
        assert!(pg_plan_reads_sensitive(&agg(&["count(users.*)"]), &s, None));
        assert!(pg_plan_reads_sensitive(&agg(&["jsonb_agg(users)"]), &s, None));
        // A filter on the scan.
        let filtered = json!({"Node Type": "Aggregate", "Output": ["count(*)"], "Plans": [{"Node Type": "Seq Scan", "Parent Relationship": "Outer", "Relation Name": "users", "Alias": "users", "Output": all, "Filter": "(password ~~ 'a%'::text)"}]});
        assert!(pg_plan_reads_sensitive(&filtered, &s, None));
        // The root scan's Output is the result.
        let root = json!({"Node Type": "Seq Scan", "Relation Name": "users", "Alias": "users", "Output": ["upper(password)"]});
        assert!(pg_plan_reads_sensitive(&root, &s, None));
        // A CTE's scan hands on its Output.
        let cte = json!({"Node Type": "Aggregate", "Output": ["count(t.m)"], "Plans": [
            {"Node Type": "Seq Scan", "Parent Relationship": "InitPlan", "Subplan Name": "CTE t", "Relation Name": "users", "Alias": "users", "Output": ["users.password"]},
            {"Node Type": "CTE Scan", "Parent Relationship": "Outer", "CTE Name": "t", "Alias": "t", "Output": ["t.m"]}]});
        assert!(pg_plan_reads_sensitive(&cte, &s, None));
        // A join: columns above, by alias.
        let join = json!({"Node Type": "Hash Join", "Output": ["o.amount"], "Hash Cond": "(o.user_id = u.id)", "Plans": [
            {"Node Type": "Seq Scan", "Parent Relationship": "Outer", "Relation Name": "orders", "Alias": "o", "Output": ["o.id", "o.user_id", "o.amount", "o.password"]},
            {"Node Type": "Hash", "Parent Relationship": "Inner", "Output": ["u.id"], "Plans": [scan(&["u.id", "u.name", "u.password"], "users")]}]});
        assert!(!pg_plan_reads_sensitive(&join, &s, None), "orders.password isn't sensitive, users.password isn't used");
        let join2 = json!({"Node Type": "Hash Join", "Output": ["o.amount", "length(u.password)"], "Hash Cond": "(o.user_id = u.id)", "Plans": [
            {"Node Type": "Seq Scan", "Parent Relationship": "Outer", "Relation Name": "orders", "Alias": "o", "Output": ["o.id"]},
            {"Node Type": "Hash", "Parent Relationship": "Inner", "Output": ["u.id", "u.password"], "Plans": [{"Node Type": "Seq Scan", "Parent Relationship": "Outer", "Relation Name": "users", "Alias": "u", "Output": ["u.id", "u.password"]}]}]});
        assert!(pg_plan_reads_sensitive(&join2, &s, None));
    }

    #[test]
    fn pg_scan_nodes() {
        let s = sens("users", "password");
        let node = |out: &[&str]| json!({"Node Type": "Seq Scan", "Relation Name": "users", "Schema": "public", "Alias": "u", "Output": out});
        assert!(!pg_node_reads_sensitive_all(&node(&["u.id", "u.name"]), &s, None));
        assert!(pg_node_reads_sensitive_all(&node(&["u.id", "u.password"]), &s, None));
        assert!(pg_node_reads_sensitive_all(&node(&["(u.password || ''::text)"]), &s, None));
        assert!(pg_node_reads_sensitive_all(&node(&["u.*"]), &s, None));
        assert!(pg_node_reads_sensitive_all(&node(&["to_jsonb(u.*)"]), &s, None));
        assert!(pg_node_reads_sensitive_all(&node(&["row_to_json(u)"]), &s, None));
        let filt = json!({"Node Type": "Seq Scan", "Relation Name": "users", "Alias": "users", "Output": ["users.id"], "Filter": "(users.password ~~ 'a%'::text)"});
        assert!(pg_node_reads_sensitive_all(&filt, &s, None));
        let other = json!({"Node Type": "Seq Scan", "Relation Name": "orders", "Alias": "o", "Output": ["o.password"]});
        assert!(!pg_node_reads_sensitive_all(&other, &s, None));
    }

    #[test]
    fn mongo_hiding() {
        let s = sens("users", "password");
        let docs = vec![doc! {"name": "a", "password": "x", "profile": {"phone": "1"}}];
        let res = docs_result(&docs, false);
        let find = check_mongo("db.users.find({}, {name: 1, password: 1, profile: 1})").unwrap();
        assert_eq!(mongo_ai_hidden(&find, "d", "users", &s, &docs, &res, &QaViews::default()).0, vec![true, true, true]);
        let plain = check_mongo("db.users.find({})").unwrap();
        assert_eq!(mongo_ai_hidden(&plain, "d", "users", &s, &docs, &res, &QaViews::default()).0, vec![false, true, true]);
        let renamed = check_mongo("db.users.aggregate([{$project: {note: '$password'}}])").unwrap();
        let rdocs = vec![doc! {"note": "x"}];
        let rres = docs_result(&rdocs, false);
        assert_eq!(mongo_ai_hidden(&renamed, "d", "users", &s, &rdocs, &rres, &QaViews::default()).0, vec![true]);
        let lookup = check_mongo("db.orders.aggregate([{$lookup: {from: 'users', localField: 'u', foreignField: '_id', as: 'u'}}])").unwrap();
        assert_eq!(mongo_ai_hidden(&lookup, "d", "orders", &s, &rdocs, &rres, &QaViews::default()).0, vec![true]);
    }

    /// The AI tools' rule ([`made_name`]): a query that makes a field, key or variable of a
    /// sensitive name, or keys worked out at run time, sends nothing of its result to the AI,
    /// and the owner is told why. Written out, worked out from pieces, or as `$$ROOT`.
    #[test]
    fn mongo_hiding_follows_made_names() {
        let s = sens("users", "email");
        let bools = vec![doc! {"x": true}];
        let res = docs_result(&bools, false);
        let a2o = |key: &str| format!("{{$arrayToObject: [[[{key}, 'am']]]}}");
        let hidden = |q: &str| {
            let op = check_mongo(q).unwrap();
            mongo_ai_hidden(&op, "d", "users", &s, &bools, &res, &QaViews::default())
        };
        let made = Some(AllHidden::MadeName);
        for q in [
            format!("db.users.aggregate([{{$project: {{x: {{$gt: ['$alt', {}]}}}}}}])", a2o("{$substrCP: ['xemail', 1, 5]}")),
            format!("db.users.aggregate([{{$project: {{x: {{$gt: ['$alt', {}]}}}}}}])", a2o("{$concat: ['em', 'ail']}")),
            format!("db.users.aggregate([{{$project: {{x: {{$gt: ['$alt', {}]}}}}}}])", a2o("'$name'")),
            format!("db.users.aggregate([{{$project: {{x: {{$gt: ['$alt', {}]}}}}}}])", a2o("{$toLower: 'EMAIL'}")),
            "db.users.aggregate([{$project: {x: {$gt: ['$alt', {$literal: {email: 'am'}}]}}}])".to_owned(),
            "db.users.aggregate([{$addFields: {p: {email: 'am'}}}, {$project: {x: {$gt: ['$alt', '$p']}}}])".to_owned(),
            "db.users.aggregate([{$project: {x: {$let: {vars: {email: 'am'}, in: {$eq: ['$$email', 1]}}}}}])".to_owned(),
            "db.users.aggregate([{$group: {_id: null, email: {$max: '$name'}}}, {$project: {x: {$gt: ['$alt', '$$ROOT']}}}])".to_owned(),
            format!("db.users.find({{$expr: {{$gt: ['$alt', {}]}}}}, {{name: 1}})", a2o("{$substrCP: ['xemail', 1, 5]}")),
            "db.users.find({alt: {$gt: {email: 'am'}}}, {name: 1})".to_owned(),
            format!("db.users.countDocuments({{$expr: {{$gt: ['$alt', {}]}}}})", a2o("{$substrCP: ['xemail', 1, 5]}")),
            format!("db.users.distinct('name', {{$expr: {{$gt: ['$alt', {}]}}}})", a2o("{$substrCP: ['xemail', 1, 5]}")),
            "db.users.aggregate([{$project: {x: {$slice: [[{email: 'am'}], 1]}}}])".to_owned(),
            "db.users.find({}, {x: {$slice: [[{email: 'am'}], 1]}})".to_owned(),
            "db.users.aggregate([{$project: {p: {email: {$meta: 'geoNearDistance'}}}}])".to_owned(),
        ] {
            assert_eq!(hidden(&q), (vec![true], made), "{q}");
        }
        // Whole documents and names looked up at run time: nothing goes, as before.
        for q in [
            "db.users.aggregate([{$project: {x: {$eq: ['$$ROOT', '$$ROOT']}}}])",
            "db.users.aggregate([{$project: {x: {$gt: [{$getField: {field: {$concat: ['em', 'ail']}, input: '$alt'}}, 'am']}}}])",
            "db.users.aggregate([{$project: {x: {$gt: ['$alt.email', 'am']}}}])",
            "db.users.aggregate([{$project: {x: {$let: {vars: {o: '$alt'}, in: {$gt: ['$$o.email', 'am']}}}}}])",
            "db.users.aggregate([{$project: {x: {$size: {$objectToArray: '$alt'}}}}])",
        ] {
            assert_eq!(hidden(q), (vec![true], None), "{q}");
        }
        // The object above a field hidden by name, compared with or sorted on as a whole: goes
        // (same or not, which first; not the value). Marking the object above stops it.
        let parent = "db.users.aggregate([{$project: {x: {$gt: ['$alt', '$alt2']}}}])";
        assert_eq!(hidden(parent), (vec![false], None));
        let s2 = sens("users", "alt");
        let op = check_mongo(parent).unwrap();
        assert_eq!(mongo_ai_hidden(&op, "d", "users", &s2, &bools, &res, &QaViews::default()).0, vec![true]);
        // Everyday queries: as before.
        for q in [
            "db.users.aggregate([{$group: {_id: '$city', n: {$sum: 1}}}])",
            "db.users.aggregate([{$project: {x: {$dateToString: {format: '%Y', date: '$at'}}}}])",
            "db.users.aggregate([{$project: {x: {$arrayToObject: [[['a', 1], ['b', '$n']]]}}}])",
            "db.users.find({city: 'Oslo'}, {name: 1, at: 1})",
            "db.users.countDocuments({n: {$gt: 2}})",
            "db.users.find({}, {tags: {$slice: 2}})",
            "db.users.find({}, {tags: {$slice: [1, 2]}})",
            "db.users.aggregate([{$project: {first: {$slice: ['$tags', 2]}}}])",
        ] {
            assert_eq!(hidden(q), (vec![false], None), "{q}");
        }
        // A name given by an operator itself.
        let year = sens("users", "year");
        let op = check_mongo("db.users.aggregate([{$project: {x: {$gt: ['$alt', {$dateToParts: {date: '$at'}}]}}}])").unwrap();
        assert_eq!(mongo_ai_hidden(&op, "d", "users", &year, &bools, &res, &QaViews::default()), (vec![true], made));
    }

    /// Columns with text made of whole objects (MongoDB 8, rewritten): marked for the owner,
    /// never sent.
    #[test]
    fn mongo_objects_as_text_columns() {
        let docs = vec![doc! {"a": "[已隐藏]", "b": "1", "c": {"t": "x: [已隐藏]"}}, doc! {"a": "2", "b": "3", "c": {"t": "y"}}];
        let res = docs_result(&docs, false);
        assert_eq!(objects_as_text(&docs, &res), vec![true, false, true]);
    }

    /// A derived table materialized once adds its rows; a join multiplies.
    #[test]
    fn n114_mysql_rows_by_block() {
        let tbl = |name: &str, n: f64, inner: Option<Json>, dependent: bool| {
            let mut t = json!({"table_name": name, "rows_examined_per_scan": n});
            if let (Some(i), Some(m)) = (inner, t.as_object_mut()) {
                m.insert("materialized_from_subquery".into(), json!({"dependent": dependent, "query_block": i}));
            }
            json!({ "table": t })
        };
        let orders = json!({"select_id": 2, "grouping_operation": tbl("orders", 5080.0, None, false)});
        // my08: 5 080 + 5 080.
        let my08 = json!({"query_block": {"select_id": 1, "grouping_operation": tbl("t", 5080.0, Some(orders.clone()), false)}});
        assert_eq!(mysql_rows(&my08), 10_160.0);
        // LATERAL (dependent): runs per outer row.
        let lateral = json!({"query_block": {"nested_loop": [tbl("c", 1000.0, None, false), tbl("l", 5080.0, Some(orders.clone()), true)]}});
        assert_eq!(mysql_rows(&lateral), 1000.0 * 5080.0 * 5080.0);
        // Two derived tables joined: the join multiplies; each block adds once.
        let joined = json!({"query_block": {"nested_loop": [tbl("a", 8000.0, Some(orders.clone()), false), tbl("b", 8000.0, Some(orders), false)]}});
        assert_eq!(mysql_rows(&joined), 64_000_000.0 + 2.0 * 5080.0);
        // A plain cross join.
        let cross = json!({"query_block": {"nested_loop": [tbl("a", 8000.0, None, false), tbl("b", 8000.0, None, false)]}});
        assert_eq!(mysql_rows(&cross), 64_000_000.0);
        // MySQL guesses 98 rows out of each 8 000-row block (WHERE x > 0,
        // DISTINCT, LIMIT); not joined, they multiply by what they read: 8 000².
        let small = |name: &str, id: i64| json!({"table": {"table_name": name, "rows_examined_per_scan": 98.0,
            "materialized_from_subquery": {"dependent": false, "query_block": {"select_id": id, "table": {"table_name": "t", "rows_examined_per_scan": 8000.0}}}}});
        let unjoined = json!({"query_block": {"select_id": 1, "nested_loop": [small("d1", 2), small("d2", 3)]}});
        assert_eq!(mysql_rows(&unjoined), 64_000_000.0 + 16_000.0);
        // Joined by a condition naming both: MySQL's guess stands.
        let mut on = unjoined.clone();
        on["query_block"]["nested_loop"][1]["table"]["attached_condition"] = json!("(`d2`.`x` = `d1`.`x`)");
        assert_eq!(mysql_rows(&on), 98.0 * 98.0 + 16_000.0);
        // Joined by an index lookup into it.
        let mut by_ref = unjoined.clone();
        by_ref["query_block"]["nested_loop"][1]["table"]["ref"] = json!(["d1.x"]);
        assert_eq!(mysql_rows(&by_ref), 98.0 * 98.0 + 16_000.0);
        // A condition only on itself doesn't join it.
        let mut own = unjoined.clone();
        own["query_block"]["nested_loop"][0]["table"]["attached_condition"] = json!("(`d1`.`x` is not null)");
        assert_eq!(mysql_rows(&own), 64_000_000.0 + 16_000.0);
        // WITH: the second reference shares the first one's table and bound.
        let cte = json!({"query_block": {"select_id": 1, "nested_loop": [small("d1", 2),
            {"table": {"table_name": "d2", "rows_examined_per_scan": 98.0, "materialized_from_subquery": {"sharing_temporary_table_with": {"select_id": 2}}}}]}});
        assert_eq!(mysql_rows(&cte), 64_000_000.0 + 8_000.0);
        // A one-row aggregate (`system`) next to a table: one row.
        let one = json!({"query_block": {"select_id": 1, "nested_loop": [
            {"table": {"table_name": "s", "access_type": "system", "rows_examined_per_scan": 1.0, "materialized_from_subquery": {"dependent": false, "query_block": {"select_id": 2, "table": {"rows_examined_per_scan": 8000.0}}}}},
            {"table": {"table_name": "o", "rows_examined_per_scan": 8000.0}}]}});
        assert_eq!(mysql_rows(&one), 8000.0 + 8000.0);
        // Nested: the inner derived table's bound counts in the outer one's.
        let nested = |name: &str, id: i64, inner: i64| json!({"table": {"table_name": name, "rows_examined_per_scan": 3.0,
            "materialized_from_subquery": {"dependent": false, "query_block": {"select_id": id, "table": {"table_name": "i", "rows_examined_per_scan": 3.0,
                "materialized_from_subquery": {"dependent": false, "query_block": {"select_id": inner, "table": {"table_name": "t", "rows_examined_per_scan": 8000.0}}}}}}}});
        let deep = json!({"query_block": {"select_id": 1, "nested_loop": [nested("o1", 2, 3), nested("o2", 4, 5)]}});
        assert!(mysql_rows(&deep) >= 64_000_000.0);
        // `dependent` missing: can't tell, multiplies.
        let unknown = json!({"query_block": {"table": {"table_name": "t", "rows_examined_per_scan": 100.0, "materialized_from_subquery": {"query_block": {"table": {"rows_examined_per_scan": 100.0}}}}}});
        assert_eq!(mysql_rows(&unknown), 10_000.0);
    }

    /// A `UNION` derived table's bound (its `select_id` is inside
    /// `union_result`), and only column equalities / index lookups join.
    #[test]
    fn n114_mysql_write_rows_use_filtered() {
        // The case that was wrong: 4 933 rows read, 10 % kept → about 493, not 4 933.
        let third = json!({"query_block": {"table": {"table_name": "t", "rows_examined_per_scan": 3, "filtered": "33.33"}}});
        assert_eq!(mysql_write_rows(&third), Some(1.0));
        let plan = json!({"query_block": {"select_id": 1, "table": {"delete": true, "table_name": "orders", "access_type": "ALL", "rows_examined_per_scan": 4933, "filtered": "10.00", "attached_condition": "(`d`.`orders`.`status` = 'cancelled')"}}});
        assert_eq!(mysql_write_rows(&plan), Some(493.0));
        // A number works too; no `filtered` keeps everything read; over 100 is 100.
        let num = json!({"query_block": {"table": {"table_name": "t", "rows_examined_per_scan": 200, "filtered": 50.0}}});
        assert_eq!(mysql_write_rows(&num), Some(100.0));
        let none = json!({"query_block": {"table": {"table_name": "t", "rows_examined_per_scan": 200}}});
        assert_eq!(mysql_write_rows(&none), Some(200.0));
        let odd = json!({"query_block": {"table": {"table_name": "t", "rows_examined_per_scan": 200, "filtered": "250"}}});
        assert_eq!(mysql_write_rows(&odd), Some(200.0));
        // No rows read in the plan: can't estimate.
        assert_eq!(mysql_write_rows(&json!({"query_block": {"message": "No tables used"}})), None);
        // MySQL 8.4 says 100 for a single-table DELETE: the condition is EXPLAINed as a SELECT.
        let del = json!({"query_block": {"select_id": 1, "table": {"delete": true, "table_name": "o`x", "access_type": "ALL", "rows_examined_per_scan": 5000, "filtered": "100.00", "attached_condition": "(`d`.`o``x`.`status` = 'cancelled')"}}});
        assert_eq!(mysql_filter_probe(&del, "d").as_deref(), Some("EXPLAIN FORMAT=JSON SELECT 1 FROM `d`.`o``x` WHERE (`d`.`o``x`.`status` = 'cancelled')"));
        // Already a share, no condition, or not a write: nothing to ask.
        assert_eq!(mysql_filter_probe(&plan, "d"), None);
        let mut whole = del.clone();
        whole["query_block"]["table"]["attached_condition"] = Json::Null;
        assert_eq!(mysql_filter_probe(&whole, "d"), None);
        let mut read = del.clone();
        read["query_block"]["table"]["delete"] = Json::Null;
        assert_eq!(mysql_filter_probe(&read, "d"), None);
    }

    #[test]
    fn n114_mysql_union_bound_and_equi_join() {
        let part = |id: i64, n: Option<f64>| match n {
            Some(n) => json!({"dependent": false, "query_block": {"select_id": id, "table": {"table_name": "a", "rows_examined_per_scan": n}}}),
            None => json!({"dependent": false, "query_block": {"select_id": id, "message": "No tables used"}}),
        };
        let set = |name: &str, kind: &str, id: i64, parts: Vec<Json>| json!({"table": {"table_name": name, "rows_examined_per_scan": 99.0,
            "materialized_from_subquery": {"dependent": false, "query_block": {kind: {"select_id": id, "query_specifications": parts}}}}});
        let small = |name: &str, id: i64| json!({"table": {"table_name": name, "rows_examined_per_scan": 99.0,
            "materialized_from_subquery": {"dependent": false, "query_block": {"select_id": id, "table": {"table_name": "t", "rows_examined_per_scan": 8000.0}}}}});
        let block = |tables: Vec<Json>| json!({"query_block": {"select_id": 1, "nested_loop": tables}});
        // UNION / UNION ALL: the sum of the parts (8 000 + 1 each side).
        let u = block(vec![set("u1", "union_result", 4, vec![part(2, Some(8000.0)), part(3, None)]), set("u2", "union_result", 7, vec![part(5, Some(8000.0)), part(6, None)])]);
        assert!(mysql_rows(&u) >= 8001.0 * 8001.0);
        // A UNION next to a filtered real table.
        let ut = block(vec![set("u1", "union_result", 4, vec![part(2, Some(8000.0)), part(3, None)]), json!({"table": {"table_name": "t", "rows_examined_per_scan": 8000.0, "attached_condition": "((`db`.`t`.`x` > 0))"}})]);
        assert!(mysql_rows(&ut) >= 8001.0 * 8000.0);
        // INTERSECT / EXCEPT: the first part.
        let ie = block(vec![set("u1", "intersect_result", 4, vec![part(2, Some(8000.0)), part(3, Some(5.0))]), set("u2", "except_result", 7, vec![part(5, Some(8000.0)), part(6, None)])]);
        assert!(mysql_rows(&ie) >= 64_000_000.0);
        // A part that can't be bounded: infinite, never MySQL's guess.
        let odd = json!({"dependent": false, "query_block": {"select_id": 3, "table": {"table_name": "z"}}});
        let unbounded = block(vec![set("u1", "union_result", 4, vec![part(2, Some(10.0)), odd]), small("d2", 8)]);
        assert!(mysql_rows(&unbounded).is_infinite());
        // A two-row constant UNION times a 100-row table: 300ish, fine.
        let g = json!({"table": {"table_name": "g", "rows_examined_per_scan": 100.0,
            "materialized_from_subquery": {"dependent": false, "query_block": {"select_id": 2, "table": {"table_name": "t", "rows_examined_per_scan": 100.0}}}}});
        let labels = block(vec![g, set("labels", "union_result", 5, vec![part(3, None), part(4, None)])]);
        assert!(mysql_rows(&labels) < 100_000.0);
        // Conditions that name both tables but don't join them.
        let cond = |c: &str| {
            let mut b = block(vec![small("d1", 2), small("d2", 3)]);
            b["query_block"]["nested_loop"][1]["table"]["attached_condition"] = json!(c);
            mysql_rows(&b)
        };
        for c in [
            "((`d1`.`x` + `d2`.`x`) > 0)",
            "(`d1`.`x` <> `d2`.`x`)",
            "(`d1`.`x` < (`d2`.`x` + 100000))",
            "((`d1`.`x` is not null) or (`d2`.`x` is not null))",
            "(`d1`.`x` = ((`d2`.`x` * 0) + `d1`.`x`))",
            "((`d1`.`x` = `d2`.`x`) or true)",
            "(`d1`.`x` = `d1`.`x`)",
            "((`d1`.`x` >= 0) and (`d2`.`x` >= 0))",
            "(`d1`.`x` = 5)",
            "(`d1`.`x` = '`d2`.`x`')",
        ] {
            assert!(cond(c) >= 64_000_000.0, "{c}");
        }
        // Real equalities, alone or as a top-level AND term, schema-qualified too.
        for c in [
            "(`d2`.`x` = `d1`.`x`)",
            "((`d1`.`x` > 0) and (`d2`.`x` = `d1`.`x`))",
            "(((`d1`.`k` = `d2`.`k`) and (`d1`.`x` > 0)) and (`d2`.`y` > ''))",
            "(d1.x = d2.x)",
        ] {
            assert!(cond(c) < 100_000.0, "{c}");
        }
        let mut real = block(vec![small("d1", 2), json!({"table": {"table_name": "t", "rows_examined_per_scan": 8000.0, "attached_condition": "(`db`.`t`.`x` = `d1`.`x`)"}})]);
        assert!(mysql_rows(&real) < 1_000_000.0);
        real["query_block"]["nested_loop"][1]["table"]["attached_condition"] = json!("(`db`.`t`.`x` > `d1`.`x`)");
        assert!(mysql_rows(&real) >= 64_000_000.0);
        // Parsing helpers.
        assert_eq!(mysql_column_table("`db`.`t`.`x`").as_deref(), Some("t"));
        assert_eq!(mysql_column_table("`d1`.`x`").as_deref(), Some("d1"));
        assert_eq!(mysql_column_table("`a``b`.`x`").as_deref(), Some("a`b"));
        assert_eq!(mysql_column_table("<cache>(`d1`.`x`)"), None);
        assert_eq!(mysql_column_table("`x`"), None);
        assert_eq!(mysql_column_table("1.5"), None);
        assert_eq!(mysql_and_terms("((a) or (b))"), vec!["(a) or (b)"]);
        assert_eq!(mysql_and_terms("((a = b) and ((c) and (d)))"), vec!["a = b", "c", "d"]);
    }
}
