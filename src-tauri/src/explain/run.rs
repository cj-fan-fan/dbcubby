//! Getting a plan on a tab's own connection, so its settings (`search_path`, `USE`, `SET`)
//! apply and "stop" works as for any statement.
//!
//! ANALYZE runs the statement. It always runs inside a transaction that is rolled back, even
//! for a SELECT (functions can write):
//! - no transaction open in the tab: `BEGIN` … `ROLLBACK`;
//! - the user's transaction is open: `SAVEPOINT` … `ROLLBACK TO SAVEPOINT` / `RELEASE`, so the
//!   user's transaction and what it already changed stay as they were (and the plan sees those
//!   uncommitted changes). MySQL keeps the row locks the statement took until the user's
//!   transaction ends;
//! - a PostgreSQL transaction that already failed is refused: nothing runs in it but ROLLBACK.
//!
//! MySQL writes to tables whose engine has no transactions (MyISAM, MEMORY…) could not be
//! undone: refused, with the tables named. Sequences / AUTO_INCREMENT counters move on
//! anyway (noted).
//!
//! A time limit cancels the statement on the server (`timed`), then waits for it to end.

use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::{
    issues, mongo, mysql, pg, predicate, sqlite, statement, Executed, ExplainMode, NodeKind, Plan,
    PlanFormat,
};
use crate::design::read::{load, Loaded};
use crate::drivers::{DbKind, DocumentConnection, RelationalConnection, TableRef, TxStatus};
use crate::error::{DbError, DbResult, ErrorKind};
use crate::transaction::begin_sql;
use crate::transfer::sqlgen::string_literal;
use crate::value::{Cell, QueryResult};

const SAVEPOINT: &str = "dbclient_explain";
/// Rows kept of a statement run to measure it (SQLite, MySQL single-table writes).
const MEASURE_ROWS: usize = 50_000;
/// Metadata lookups after the plan (table sizes, indexes) give up after this long.
const LOOKUP_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Debug, Clone, Default)]
pub struct Options {
    pub mode: ExplainMode,
    pub timeout: Option<Duration>,
    /// Set when the time limit stopped the statement.
    pub timed_out: Arc<AtomicBool>,
}

fn text(c: &Cell) -> Option<String> {
    match c {
        Cell::Text(s) => Some(s.clone()),
        _ => None,
    }
}

async fn exec(rel: &Arc<dyn RelationalConnection>, sql: &str) -> DbResult<Vec<QueryResult>> {
    rel.execute(sql, 10_000).await
}

/// Runs text that holds the statement being explained as one prepared statement (PostgreSQL's
/// extended protocol, MySQL's COM_STMT_PREPARE, SQLite's prepare): the server itself refuses a
/// second statement, whatever the session's quoting rules (MySQL `NO_BACKSLASH_ESCAPES`,
/// `ANSI_QUOTES`) make of the text. `statement::check` counts statements first; this is the
/// layer that cannot be talked around.
async fn one(
    rel: &Arc<dyn RelationalConnection>,
    sql: &str,
    max_rows: usize,
) -> DbResult<Vec<QueryResult>> {
    rel.execute_params(sql, Vec::new(), max_rows).await
}

/// First cell of the first result set.
fn first_text(results: &[QueryResult]) -> DbResult<String> {
    results
        .iter()
        .find(|r| r.is_query)
        .and_then(|r| r.rows.first())
        .and_then(|row| row.first())
        .and_then(text)
        .ok_or_else(|| DbError::internal(trs!(EXPLAIN_DATABASE_RETURNED_NO_PLAN)))
}

/// The first result set as columns and text rows.
fn table(results: Vec<QueryResult>) -> (Vec<String>, Vec<Vec<Option<String>>>) {
    let Some(r) = results.into_iter().find(|r| r.is_query) else {
        return (Vec::new(), Vec::new());
    };
    let columns = r.columns.iter().map(|c| c.name.clone()).collect();
    let rows = r
        .rows
        .iter()
        .map(|row| row.iter().map(text).collect())
        .collect();
    (columns, rows)
}

fn timeout_error(limit: Duration) -> DbError {
    DbError::query(tr!(EXPLAIN_OVER_TIME_LIMIT_S_STOPPED, limit = limit.as_secs_f64()))
        .with_code("EXPLAIN_TIMEOUT")
        .with_hint(trs!(EXPLAIN_STATEMENT_WAS_CANCELED_DATABASE_CHANGES))
}

/// Runs `fut` (a statement on `rel`) within `limit`: past it, cancels the statement on the
/// server and waits for it to stop, so the connection is free again.
async fn timed<T, C, CF>(
    cancel: C,
    opts: &Options,
    fut: impl Future<Output = DbResult<T>>,
) -> DbResult<T>
where
    C: FnOnce() -> CF,
    CF: Future,
{
    let Some(limit) = opts.timeout else {
        return fut.await;
    };
    let mut fut = std::pin::pin!(fut);
    tokio::select! {
        r = &mut fut => r,
        _ = tokio::time::sleep(limit) => {
            opts.timed_out.store(true, Ordering::SeqCst);
            cancel().await;
            match tokio::time::timeout(Duration::from_secs(15), &mut fut).await {
                // Finished as it was cancelled (MySQL EXPLAIN ANALYZE answers with what ran).
                Ok(Ok(v)) => Ok(v),
                Ok(Err(e)) if e.kind == ErrorKind::Connection => Err(e),
                _ => Err(timeout_error(limit)),
            }
        }
    }
}

async fn rel_timed<T>(
    rel: &Arc<dyn RelationalConnection>,
    opts: &Options,
    fut: impl Future<Output = DbResult<T>>,
) -> DbResult<T> {
    timed(|| rel.cancel(), opts, fut).await
}

/// How the work of an ANALYZE is undone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Guard {
    /// No transaction was open: ours, rolled back.
    Own,
    /// Inside the user's transaction: a savepoint, rolled back to.
    Savepoint,
}

fn failed_tx() -> DbError {
    DbError::query(trs!(EXPLAIN_TABS_TRANSACTION_HAS_FAILED_DATABASE))
        .with_code("TX_FAILED")
        .with_hint(trs!(EXPLAIN_ROLL_BACK_ROLLBACK_TRANSACTION_FIRST))
}

async fn open_guard(rel: &Arc<dyn RelationalConnection>, kind: DbKind) -> DbResult<Guard> {
    match rel.tx_status() {
        TxStatus::Failed => Err(failed_tx()),
        TxStatus::Active => {
            exec(rel, &format!("SAVEPOINT {SAVEPOINT}")).await?;
            Ok(Guard::Savepoint)
        }
        TxStatus::Idle => {
            exec(rel, begin_sql(kind)).await?;
            Ok(Guard::Own)
        }
    }
}

async fn close_guard(rel: &Arc<dyn RelationalConnection>, g: Guard) -> DbResult<()> {
    match g {
        Guard::Own => exec(rel, "ROLLBACK").await.map(|_| ()),
        Guard::Savepoint => {
            exec(rel, &format!("ROLLBACK TO SAVEPOINT {SAVEPOINT}")).await?;
            exec(rel, &format!("RELEASE SAVEPOINT {SAVEPOINT}"))
                .await
                .map(|_| ())
        }
    }
}

/// Runs `work` (a future: nothing happens before it is awaited) between [`open_guard`] and
/// [`close_guard`]; the rollback happens whatever `work` returned. A failed rollback wins
/// over the result: the caller must not report the data as unchanged.
async fn guarded<T>(
    rel: &Arc<dyn RelationalConnection>,
    kind: DbKind,
    work: impl Future<Output = DbResult<T>>,
) -> DbResult<(T, Guard)> {
    let g = open_guard(rel, kind).await?;
    let r = work.await;
    let closed = close_guard(rel, g).await;
    if let Err(e) = closed {
        let mut err = DbError::new(
            e.kind,
            tr!(EXPLAIN_ROLLBACK_FAILED_MESSAGE, message = e.message),
        );
        err.code = Some("ROLLBACK_FAILED".into());
        return Err(err.with_hint(trs!(EXPLAIN_CHECK_TRANSACTION_STATE_IF_CONNECTION)));
    }
    r.map(|v| (v, g))
}

fn executed(writes: bool, g: Guard, affected: Option<u64>) -> Executed {
    Executed {
        writes,
        rolled_back: true,
        in_user_tx: g == Guard::Savepoint,
        affected,
    }
}

/// Plan of a SQL statement on a session. `database`: the tab's current database (for
/// metadata lookups).
pub async fn relational(
    rel: &Arc<dyn RelationalConnection>,
    kind: DbKind,
    database: Option<&str>,
    sql: &str,
    opts: &Options,
) -> DbResult<Plan> {
    statement::check(kind, sql)?;
    relational_unchecked(rel, kind, database, sql, opts).await
}

/// [`relational`] without [`statement::check`]: only for tests that show the server itself
/// refuses a second statement (every EXPLAIN goes out as one prepared statement).
#[doc(hidden)]
pub async fn relational_unchecked(
    rel: &Arc<dyn RelationalConnection>,
    kind: DbKind,
    database: Option<&str>,
    sql: &str,
    opts: &Options,
) -> DbResult<Plan> {
    let started = Instant::now();
    let mut plan = match kind {
        DbKind::Postgres => postgres(rel, sql, opts).await?,
        DbKind::Mysql => mysql_plan(rel, sql, opts).await?,
        DbKind::Sqlite => sqlite_plan(rel, sql, opts).await?,
        _ => {
            return Err(DbError::unsupported(trs!(
                EXPLAIN_KIND_DATABASE_HAS_NO_EXECUTION
            )))
        }
    };
    plan.elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
    plan.statement = sql.to_owned();
    if plan.server_version.is_empty() {
        plan.server_version = rel.server_version().await.unwrap_or_default();
    }
    let mut tables = Tables::default();
    table_sizes(rel, kind, database, &mut plan, &mut tables).await;
    issues::detect(&mut plan, Some(sql));
    check_indexes(rel, kind, database, &mut plan, &mut tables).await;
    Ok(plan)
}

// ---------------------------------------------------------------------------------------
// PostgreSQL
// ---------------------------------------------------------------------------------------

async fn postgres(
    rel: &Arc<dyn RelationalConnection>,
    sql: &str,
    opts: &Options,
) -> DbResult<Plan> {
    if rel.tx_status() == TxStatus::Failed {
        return Err(failed_tx());
    }
    let version = rel.server_version().await.unwrap_or_default();
    let num: u32 = first_text(&exec(rel, "SHOW server_version_num").await?)?
        .trim()
        .parse()
        .unwrap_or(0);
    let explain = statement::pg(sql, opts.mode, num);
    let writes = statement::is_write(sql);
    let (prefix, lead) = statement::pg_offsets(sql, &explain);
    let run = || async {
        rel_timed(rel, opts, one(rel, &explain, 10_000))
            .await
            .map_err(|e| statement::shift_position(e, prefix, lead))
    };
    let (results, guard) =
        if opts.mode == ExplainMode::Analyze || rel.tx_status() == TxStatus::Active {
            // Even an estimate goes behind a savepoint in the user's transaction: an error in it
            // (a typo) would otherwise abort the whole transaction.
            let (r, g) = guarded(rel, DbKind::Postgres, run()).await?;
            (r, Some(g))
        } else {
            (run().await?, None)
        };
    let mut plan = pg::parse(&first_text(&results)?, opts.mode)?;
    plan.explain_sql = explain;
    plan.server_version = version;
    if opts.mode == ExplainMode::Analyze {
        let g = guard.unwrap_or(Guard::Own);
        // ModifyTable returns no rows itself; its input is what it changed.
        let affected = plan
            .nodes
            .iter()
            .find(|n| n.kind == NodeKind::Modify)
            .and_then(|m| m.children.first())
            .and_then(|&c| plan.nodes[c].total_act_rows())
            .map(|r| r.round() as u64);
        plan.executed = Some(executed(writes, g, if writes { affected } else { None }));
        if writes && statement::words_contain(sql, "INSERT") {
            plan.notes
                .push(trs!(EXPLAIN_SEQUENCE_VALUES_SERIAL_IDENTITY_ARENT).into());
        }
    }
    Ok(plan)
}

// ---------------------------------------------------------------------------------------
// MySQL
// ---------------------------------------------------------------------------------------

/// `EXPLAIN FORMAT=JSON` (version 1, or 2 when the session defaults to it), with table names
/// from the note; servers without JSON fall back to the tabular EXPLAIN.
async fn mysql_estimate(
    rel: &Arc<dyn RelationalConnection>,
    sql: &str,
    opts: &Options,
) -> DbResult<Plan> {
    let s = statement::trim(sql);
    let explain = format!("EXPLAIN FORMAT=JSON {s}");
    match rel_timed(rel, opts, one(rel, &explain, 10_000)).await {
        Ok(results) => {
            let json = first_text(&results)?;
            let aliases = mysql_note(rel).await;
            let mut plan = if json.contains("\"query_block\"") {
                mysql::parse_v1(&json, &aliases)?
            } else {
                mysql::parse_v2(&json, ExplainMode::Estimate)?
            };
            plan.explain_sql = explain;
            Ok(plan)
        }
        // 1064: syntax (no FORMAT=JSON before 5.6.5); 1235: not supported for this statement.
        Err(e)
            if e.code
                .as_deref()
                .is_some_and(|c| c.starts_with("1064") || c.starts_with("1235")) =>
        {
            let tabular = format!("EXPLAIN {s}");
            let results = rel_timed(rel, opts, one(rel, &tabular, 10_000))
                .await
                .map_err(|_| e)?;
            let (columns, rows) = table(results);
            let aliases = mysql_note(rel).await;
            let mut plan = mysql::parse_table(columns, rows, &aliases);
            plan.explain_sql = tabular;
            plan.notes
                .push(trs!(EXPLAIN_MYSQL_VERSION_ONLY_GIVES_EXPLAIN).into());
            Ok(plan)
        }
        Err(e) => Err(e),
    }
}

/// Aliases from the note MySQL leaves after an EXPLAIN (code 1003).
async fn mysql_note(rel: &Arc<dyn RelationalConnection>) -> mysql::Aliases {
    let Ok(results) = exec(rel, "SHOW WARNINGS").await else {
        return Vec::new();
    };
    let (_, rows) = table(results);
    rows.iter()
        .filter(|r| r.get(1).cloned().flatten().as_deref() == Some("1003"))
        .filter_map(|r| r.get(2).cloned().flatten())
        .map(|note| mysql::aliases_from_note(&note))
        .next()
        .unwrap_or_default()
}

async fn mysql_plan(
    rel: &Arc<dyn RelationalConnection>,
    sql: &str,
    opts: &Options,
) -> DbResult<Plan> {
    let version = rel.server_version().await.unwrap_or_default();
    if opts.mode == ExplainMode::Estimate {
        let mut plan = mysql_estimate(rel, sql, opts).await?;
        plan.server_version = version;
        return Ok(plan);
    }
    let (v, maria) = statement::mysql_version(&version);
    let how = statement::mysql_analyze(v, maria);
    if how == statement::MysqlAnalyze::No {
        let what = if maria {
            "MariaDB"
        } else {
            trs!(EXPLAIN_MYSQL_VERSION)
        };
        return Err(DbError::unsupported(tr!(
            EXPLAIN_WHAT_VERSION_DOESNT_SUPPORT_PLANS,
            what,
            version
        ))
        .with_hint(trs!(EXPLAIN_EXPLAIN_ANALYZE_AVAILABLE_MYSQL_8_0)));
    }
    let writes = statement::is_write(sql);
    let s = statement::trim(sql).to_owned();
    // The estimate first: it names the tables (engine check) and is the plan when MySQL
    // cannot measure the statement node by node.
    let estimate = if writes {
        Some(mysql_estimate(rel, sql, opts).await?)
    } else {
        None
    };
    if let Some(e) = &estimate {
        check_engines(rel, sql, e).await?;
    }
    let explain = match how {
        statement::MysqlAnalyze::Json2 => format!("EXPLAIN ANALYZE FORMAT=JSON {s}"),
        _ => format!("EXPLAIN ANALYZE {s}"),
    };
    enum Out {
        Plan(String),
        /// MySQL cannot measure it node by node: the statement itself, run and measured.
        Measured {
            ms: f64,
            affected: Option<u64>,
            rows: Option<u64>,
        },
    }
    let work = async {
        let r = match how {
            statement::MysqlAnalyze::Json2 => {
                let prev = exec(rel, "SELECT @@session.explain_json_format_version")
                    .await
                    .ok()
                    .and_then(|r| first_text(&r).ok());
                exec(rel, "SET SESSION explain_json_format_version = 2").await?;
                let r = rel_timed(rel, opts, one(rel, &explain, 10_000)).await;
                if let Some(p) =
                    prev.filter(|p| p.chars().all(|c| c.is_ascii_digit()) && !p.is_empty())
                {
                    let _ = exec(
                        rel,
                        &format!("SET SESSION explain_json_format_version = {p}"),
                    )
                    .await;
                }
                r
            }
            _ => rel_timed(rel, opts, one(rel, &explain, 10_000)).await,
        };
        let unsupported = |e: &DbError| e.code.as_deref().is_some_and(|c| c.starts_with("1235"));
        match r {
            Ok(results) => {
                let text = first_text(&results)?;
                if !text.contains("<not executable by iterator executor>") {
                    return Ok(Out::Plan(text));
                }
            }
            Err(e) if writes && unsupported(&e) => {}
            Err(e) => return Err(e),
        }
        let t0 = Instant::now();
        let results = rel_timed(rel, opts, one(rel, &s, MEASURE_ROWS)).await?;
        let ms = t0.elapsed().as_secs_f64() * 1000.0;
        let affected = results
            .iter()
            .filter_map(|r| r.rows_affected)
            .reduce(|a, b| a + b);
        let rows = results
            .iter()
            .find(|r| r.is_query)
            .map(|r| r.rows.len() as u64);
        Ok::<_, DbError>(Out::Measured { ms, affected, rows })
    };
    let (out, guard) = guarded(rel, DbKind::Mysql, work).await?;
    let mut plan = match out {
        Out::Plan(text) => {
            let mut p = match how {
                statement::MysqlAnalyze::Json2 => mysql::parse_v2(&text, ExplainMode::Analyze)?,
                _ => {
                    let mut p = mysql::parse_tree(&text, ExplainMode::Analyze)?;
                    name_aliases(&mut p, sql);
                    p
                }
            };
            p.explain_sql = explain;
            p.executed = Some(executed(writes, guard, None));
            p
        }
        Out::Measured { ms, affected, rows } => {
            let mut p = match estimate {
                Some(e) => e,
                None => mysql_estimate(rel, sql, opts).await?,
            };
            p.mode = ExplainMode::Analyze;
            p.summary.total_ms = Some(ms);
            p.summary.rows_out = affected.or(rows).map(|n| n as f64);
            p.notes.push(tr!(
                EXPLAIN_MYSQL_CANT_MEASURE_KIND_STATEMENT,
                ms = format!("{:.1}", ms),
                affected_note = affected
                    .map(|a| tr!(EXPLAIN_AFFECTING_ROWS, a))
                    .unwrap_or_default()
            ));
            p.executed = Some(executed(writes, guard, affected));
            p
        }
    };
    if writes
        && (statement::words_contain(sql, "INSERT") || statement::words_contain(sql, "REPLACE"))
    {
        plan.notes
            .push(trs!(EXPLAIN_AUTO_INCREMENT_COUNTERS_ARENT_RETURNED).into());
    }
    if guard == Guard::Savepoint && writes {
        plan.notes
            .push(trs!(EXPLAIN_STATEMENT_RAN_OPEN_TRANSACTION_AFTER).into());
    }
    plan.server_version = version;
    Ok(plan)
}

/// MySQL TREE text names tables by alias: put the real names in.
fn name_aliases(plan: &mut Plan, sql: &str) {
    let aliases = predicate::aliases(sql, false);
    for n in &mut plan.nodes {
        let Some(r) = n.relation.clone() else {
            continue;
        };
        if let Some((t, a)) = aliases.iter().find(|(_, a)| *a == r) {
            if t != a {
                n.relation = Some(t.clone());
                n.alias = Some(a.clone());
            }
        }
    }
    plan.summarize_nodes();
}

/// Refuses a write that touches tables without transactions: its changes could not be
/// rolled back.
async fn check_engines(
    rel: &Arc<dyn RelationalConnection>,
    sql: &str,
    estimate: &Plan,
) -> DbResult<()> {
    let mut tables: Vec<(Option<String>, String)> = predicate::aliases(sql, false)
        .into_iter()
        .map(|(t, _)| (None, t))
        .collect();
    for n in &estimate.nodes {
        if let Some(r) = &n.relation {
            if !r.starts_with('<') && !tables.iter().any(|(s, t)| t == r && *s == n.schema) {
                tables.push((n.schema.clone(), r.clone()));
            }
        }
    }
    if tables.is_empty() {
        return Ok(());
    }
    let lit = |s: &str| string_literal(DbKind::Mysql, s);
    let cond = tables
        .iter()
        .map(|(s, t)| {
            let schema = s.as_deref().map(lit).unwrap_or_else(|| "DATABASE()".into());
            format!("(t.TABLE_SCHEMA = {schema} AND t.TABLE_NAME = {})", lit(t))
        })
        .collect::<Vec<_>>()
        .join(" OR ");
    let q = format!(
        "SELECT t.TABLE_SCHEMA, t.TABLE_NAME, t.ENGINE FROM information_schema.TABLES t \
         JOIN information_schema.ENGINES e ON e.ENGINE = t.ENGINE \
         WHERE e.TRANSACTIONS <> 'YES' AND ({cond})"
    );
    let (_, rows) = table(one(rel, &q, 10_000).await?);
    if rows.is_empty() {
        return Ok(());
    }
    let list = rows
        .iter()
        .map(|r| {
            tr!(
                EXPLAIN_FIRST_SECOND,
                first = r.get(1).cloned().flatten().unwrap_or_default(),
                second = r.get(2).cloned().flatten().unwrap_or_default()
            )
        })
        .collect::<Vec<_>>()
        .join(trs!(EXPLAIN_LIST_SEP));
    Err(
        DbError::query(tr!(EXPLAIN_LIST_DONT_SUPPORT_TRANSACTIONS_SO, list))
            .with_code("EXPLAIN_NON_TRANSACTIONAL")
            .with_hint(trs!(EXPLAIN_ACTUAL_RUN_RELIES_ROLLING_BACK)),
    )
}

// ---------------------------------------------------------------------------------------
// SQLite
// ---------------------------------------------------------------------------------------

async fn sqlite_plan(
    rel: &Arc<dyn RelationalConnection>,
    sql: &str,
    opts: &Options,
) -> DbResult<Plan> {
    let s = statement::trim(sql).to_owned();
    let eqp = format!("EXPLAIN QUERY PLAN {s}");
    let (_, rows) = table(rel_timed(rel, opts, one(rel, &eqp, 10_000)).await?);
    let rows: Vec<sqlite::EqpRow> = rows
        .into_iter()
        .map(|r| {
            let n = |i: usize| {
                r.get(i)
                    .cloned()
                    .flatten()
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(0)
            };
            sqlite::EqpRow {
                id: n(0),
                parent: n(1),
                detail: r.get(3).cloned().flatten().unwrap_or_default(),
            }
        })
        .collect();
    let mut plan = sqlite::parse(&rows, &predicate::aliases(&s, false));
    plan.explain_sql = eqp;
    if let Ok(results) = one(rel, &format!("EXPLAIN {s}"), 5000).await {
        let (columns, rows) = table(results);
        plan.bytecode = Some(sqlite::bytecode(columns, rows));
    }
    if opts.mode == ExplainMode::Analyze {
        let writes = statement::is_write(sql);
        let work = async {
            let t0 = Instant::now();
            let r = rel_timed(rel, opts, one(rel, &s, MEASURE_ROWS)).await?;
            Ok::<_, DbError>((t0.elapsed().as_secs_f64() * 1000.0, r))
        };
        let ((ms, results), g) = guarded(rel, DbKind::Sqlite, work).await?;
        let affected = results
            .iter()
            .filter_map(|r| r.rows_affected)
            .reduce(|a, b| a + b);
        let query = results.iter().find(|r| r.is_query);
        plan.mode = ExplainMode::Analyze;
        plan.summary.total_ms = Some(ms);
        plan.summary.rows_out = affected
            .map(|a| a as f64)
            .or(query.map(|q| q.rows.len() as f64));
        let more = query.is_some_and(|q| q.has_more);
        plan.notes.push(tr!(
            EXPLAIN_SQLITE_HAS_NO_PER_NODE,
            ms = format!("{:.1}", ms),
            first_rows_note = if more {
                tr!(EXPLAIN_READING_ONLY_FIRST_MEASURE_ROWS, MEASURE_ROWS)
            } else {
                String::new()
            }
        ));
        plan.executed = Some(executed(writes, g, if writes { affected } else { None }));
    }
    Ok(plan)
}

// ---------------------------------------------------------------------------------------
// MongoDB
// ---------------------------------------------------------------------------------------

pub async fn document(
    doc: &Arc<dyn DocumentConnection>,
    database: &str,
    statement: &str,
    opts: &Options,
) -> DbResult<Plan> {
    let started = Instant::now();
    let analyze = opts.mode == ExplainMode::Analyze;
    let ms = opts.timeout.map(|t| t.as_millis() as u64);
    let text = timed(
        || doc.cancel(),
        opts,
        doc.explain(database, statement, analyze, ms),
    )
    .await?;
    let mut plan = mongo::parse(&text, opts.mode)?;
    plan.elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
    plan.statement = statement.to_owned();
    plan.explain_sql = tr!(
        EXPLAIN_EXPLAIN_VERBOSITY,
        verbosity = if analyze {
            "executionStats"
        } else {
            "queryPlanner"
        }
    );
    if analyze {
        // find / aggregate only, and pipelines that write are refused: nothing changed.
        plan.executed = Some(Executed {
            writes: false,
            rolled_back: false,
            in_user_tx: false,
            affected: None,
        });
    }
    // Collection sizes for full scans the plan did not count.
    for i in 0..plan.nodes.len() {
        let n = &plan.nodes[i];
        if n.kind != NodeKind::FullScan || n.docs_examined.is_some() {
            continue;
        }
        let (Some(coll), db) = (
            n.relation.clone(),
            n.schema.clone().unwrap_or_else(|| database.to_owned()),
        ) else {
            continue;
        };
        if let Ok(Ok(c)) = tokio::time::timeout(LOOKUP_TIMEOUT, doc.count(&db, &coll, None)).await {
            plan.nodes[i].table_rows = Some(c as f64);
        }
    }
    issues::detect(&mut plan, None);
    Ok(plan)
}

// ---------------------------------------------------------------------------------------
// After the plan: table sizes and existing indexes
// ---------------------------------------------------------------------------------------

/// (schema, table).
type TableKey = (Option<String>, String);

/// Designs read for this plan; `None` = could not be read.
#[derive(Default)]
struct Tables(Vec<(TableKey, Option<Loaded>)>);

impl Tables {
    async fn get(
        &mut self,
        rel: &Arc<dyn RelationalConnection>,
        kind: DbKind,
        database: Option<&str>,
        schema: Option<&str>,
        table: &str,
    ) -> Option<&Loaded> {
        let key = (schema.map(str::to_owned), table.to_owned());
        if let Some(i) = self.0.iter().position(|(k, _)| *k == key) {
            return self.0[i].1.as_ref();
        }
        let t = match kind {
            DbKind::Postgres => TableRef {
                database: database.unwrap_or_default().to_owned(),
                schema: Some(schema.unwrap_or("public").to_owned()),
                name: table.to_owned(),
            },
            DbKind::Mysql => TableRef {
                database: schema.or(database).unwrap_or_default().to_owned(),
                schema: None,
                name: table.to_owned(),
            },
            _ => TableRef {
                database: "main".into(),
                schema: None,
                name: table.to_owned(),
            },
        };
        let loaded = match tokio::time::timeout(LOOKUP_TIMEOUT, load(rel.as_ref(), kind, &t)).await
        {
            Ok(Ok(l)) => Some(l),
            _ => None,
        };
        self.0.push((key, loaded));
        self.0.last().and_then(|(_, l)| l.as_ref())
    }
}

/// Sizes of fully scanned tables when the plan has no count of its own (PostgreSQL
/// estimates count the rows after the filter; SQLite has no numbers): a bounded count for
/// SQLite, the catalog's estimate for PostgreSQL.
async fn table_sizes(
    rel: &Arc<dyn RelationalConnection>,
    kind: DbKind,
    database: Option<&str>,
    plan: &mut Plan,
    tables: &mut Tables,
) {
    if rel.tx_status() == TxStatus::Failed {
        return;
    }
    for i in 0..plan.nodes.len() {
        let n = &plan.nodes[i];
        if n.kind != NodeKind::FullScan
            || n.table_rows.is_some()
            || (plan.has_actuals() && n.act_rows.is_some())
        {
            continue;
        }
        let Some(rel_name) = n.relation.clone() else {
            continue;
        };
        let schema = n.schema.clone();
        let rows = match kind {
            DbKind::Sqlite => {
                let q = format!(
                    "SELECT count(*) FROM (SELECT 1 FROM {} LIMIT 100001)",
                    crate::transfer::sqlgen::quote(DbKind::Sqlite, &rel_name)
                );
                match tokio::time::timeout(LOOKUP_TIMEOUT, exec(rel, &q)).await {
                    Ok(Ok(r)) => first_text(&r).ok().and_then(|v| v.parse::<f64>().ok()),
                    _ => None,
                }
            }
            DbKind::Postgres => tables
                .get(rel, kind, database, schema.as_deref(), &rel_name)
                .await
                .and_then(|l| l.stats.rows)
                .map(|r| r as f64),
            _ => None,
        };
        plan.nodes[i].table_rows = rows;
    }
    if kind == DbKind::Sqlite && plan.format == PlanFormat::SqliteQueryPlan {
        plan.summary.rows_read = None;
        plan.summarize_nodes();
    }
}

/// Index hints checked against the table: unknown columns dropped, and a hint the table
/// already has an index for turned into a remark (the database chose not to use it).
async fn check_indexes(
    rel: &Arc<dyn RelationalConnection>,
    kind: DbKind,
    database: Option<&str>,
    plan: &mut Plan,
    tables: &mut Tables,
) {
    if rel.tx_status() == TxStatus::Failed {
        return;
    }
    for i in 0..plan.issues.len() {
        let Some(ix) = plan.issues[i].index.clone() else {
            continue;
        };
        let Some(loaded) = tables
            .get(rel, kind, database, ix.schema.as_deref(), &ix.table)
            .await
        else {
            // Not a table we can read (a CTE, a temporary result): no button.
            plan.issues[i].index = None;
            continue;
        };
        let d = &loaded.design;
        let name_of = |id: &str| {
            d.columns
                .iter()
                .find(|c| c.id == id)
                .map(|c| c.name.clone())
        };
        let columns: Vec<String> = ix
            .columns
            .iter()
            .filter_map(|c| {
                d.columns
                    .iter()
                    .find(|x| x.name.eq_ignore_ascii_case(c))
                    .map(|x| x.name.clone())
            })
            .collect();
        if columns.is_empty() {
            plan.issues[i].index = None;
            continue;
        }
        // Existing indexes (and keys) as column-name lists.
        let mut existing: Vec<(String, Vec<String>)> = d
            .indexes
            .iter()
            .map(|x| {
                (
                    x.name.clone(),
                    x.parts
                        .iter()
                        .map(|p| p.column.as_deref().and_then(name_of).unwrap_or_default())
                        .collect(),
                )
            })
            .collect();
        if let Some(pk) = &d.primary_key {
            existing.push((
                pk.name
                    .clone()
                    .unwrap_or_else(|| trs!(EXPLAIN_PRIMARY_KEY).into()),
                pk.columns.iter().filter_map(|c| name_of(c)).collect(),
            ));
        }
        existing.extend(d.uniques.iter().map(|u| {
            (
                u.name.clone(),
                u.columns.iter().filter_map(|c| name_of(c)).collect(),
            )
        }));
        let covers = existing.iter().find(|(_, cols)| {
            cols.len() >= columns.len()
                && cols
                    .iter()
                    .zip(&columns)
                    .all(|(a, b)| a.eq_ignore_ascii_case(b))
        });
        let issue = &mut plan.issues[i];
        if let Some((name, cols)) = covers {
            issue.index = None;
            issue.advice_has_index = false;
            issue.advice = Some(tr!(
                EXPLAIN_TABLE_ALREADY_HAS_INDEX_NAME,
                table = ix.table,
                name,
                cols = cols.join(", ")
            ));
            continue;
        }
        let mut ix = ix;
        ix.columns = columns;
        if let Some((name, _)) = existing.iter().find(|(_, cols)| {
            cols.first()
                .is_some_and(|c| c.eq_ignore_ascii_case(&ix.columns[0]))
        }) {
            let more = tr!(
                EXPLAIN_EXISTING_INDEX_NAME_STARTS_FIRST,
                name,
                first_column = ix.columns[0]
            );
            issue.advice = Some(issue.advice.take().unwrap_or_default() + &more);
        }
        issue.advice = Some(match &issue.advice {
            Some(a) if issue.advice_has_index => a.clone(),
            Some(a) => tr!(
                EXPLAIN_INDEX_MAY_HELP_WITH_ADVICE,
                table = ix.table,
                columns = ix.columns.join(", "),
                a
            ),
            None => tr!(
                EXPLAIN_INDEX_TABLE_COLUMNS_MAY_HELP,
                table = ix.table,
                columns = ix.columns.join(", ")
            ),
        });
        issue.advice_has_index = true;
        issue.index = Some(ix);
    }
}
