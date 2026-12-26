//! Execution plans of a query tab's statement, on the tab's own session (see
//! [`crate::explain::run`]). Recorded in the query history, marked EXPLAIN or ANALYZE.
//! "Stop" is the tab's usual `cancel` / `mongo` cancel.

use std::time::{Duration, Instant};

use serde::Serialize;
use tauri::State;

use super::query::{lost, with_session, with_tx};
use crate::error::{DbError, DbResult, ErrorKind};
use crate::explain::{run, statement, ExplainMode, Plan};
use crate::state::{AppState, TxInfo};
use crate::store::config::Environment;
use crate::store::history::{now_ms, NewEntry};

/// Longest time limit the UI can ask for.
const MAX_TIMEOUT: Duration = Duration::from_secs(3600);

fn limit(timeout_ms: Option<u64>) -> Option<Duration> {
    timeout_ms
        .filter(|ms| *ms > 0)
        .map(|ms| Duration::from_millis(ms).min(MAX_TIMEOUT))
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExplainOutcome {
    pub plan: Plan,
    /// The tab's transaction after the plan (unchanged by it: ANALYZE rolls its work back).
    pub tx: TxInfo,
}

/// Marks a plan that came back although "stop" or the time limit ended the statement.
fn stopped(mut plan: Plan, opts: &run::Options, stop_pressed: bool) -> Plan {
    let timed_out = opts.timed_out.load(std::sync::atomic::Ordering::SeqCst);
    if plan.mode == ExplainMode::Analyze && (stop_pressed || timed_out) {
        plan.stopped = true;
        let why = if timed_out {
            trs!(COMMANDS_WENT_OVER_TIME_LIMIT)
        } else {
            trs!(COMMANDS_RUN_WAS_STOPPED_HAND)
        };
        plan.notes
            .insert(0, tr!(COMMANDS_WHY_ACTUAL_NUMBERS_BELOW_COUNT, why));
    }
    plan
}

fn entry(
    info: &crate::state::SessionInfo,
    database: Option<String>,
    statement: &str,
    at: i64,
    started: Instant,
    result: &DbResult<Plan>,
) -> NewEntry {
    let plan = result.as_ref().ok();
    NewEntry {
        conn_id: info.conn_id.clone(),
        conn_name: info.conn_name.clone(),
        kind: info.kind,
        database,
        statement: statement.to_owned(),
        executed_at: at,
        elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
        rows: plan
            .and_then(|p| p.summary.rows_out)
            .filter(|_| {
                plan.and_then(|p| p.executed.as_ref())
                    .is_none_or(|e| !e.writes)
            })
            .map(|r| r.round() as u64),
        has_more: false,
        affected: plan
            .and_then(|p| p.executed.as_ref())
            .and_then(|e| e.affected),
        error: result.as_ref().err().map(|e| e.message.clone()),
    }
}

/// Plan of one SQL statement. `allow_prod_write`: the user confirmed running a write on a
/// production connection (asked twice by the UI); without it such an ANALYZE is refused.
#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub async fn explain(
    state: State<'_, AppState>,
    session_id: String,
    sql: String,
    mode: ExplainMode,
    timeout_ms: Option<u64>,
    allow_prod_write: Option<bool>,
    database: Option<String>,
    from: crate::place::Seen,
) -> DbResult<ExplainOutcome> {
    // An estimate too: the planner may already call the functions in it.
    crate::place::statement(&state, &session_id, &from, None).await?;
    explain_in(
        &state,
        &session_id,
        sql,
        mode,
        timeout_ms,
        allow_prod_write.unwrap_or(false),
        database,
    )
    .await
}

/// [`explain`] without Tauri (integration tests).
pub async fn explain_in(
    state: &AppState,
    session_id: &str,
    sql: String,
    mode: ExplainMode,
    timeout_ms: Option<u64>,
    allow_prod_write: bool,
    database: Option<String>,
) -> DbResult<ExplainOutcome> {
    let (conn, info) = state.session_entry(session_id).await?;
    let rel = conn.relational()?.clone();
    // Refuse what cannot be explained (also more than one statement) before anything else.
    statement::check(info.kind, &sql)?;
    if mode == ExplainMode::Analyze && !allow_prod_write && statement::is_write(&sql) {
        let prod = state
            .store
            .get(&info.conn_id)
            .await
            .is_ok_and(|c| c.environment == Environment::Prod);
        if prod {
            return Err(DbError::query(trs!(
                COMMANDS_PRODUCTION_CONNECTION_ACTUALLY_RUNNING_WRITE
            ))
            .with_code("EXPLAIN_PROD_WRITE")
            .with_hint(trs!(COMMANDS_STATEMENT_REALLY_RUNS_ONCE_TRANSACTION)));
        }
    }
    let database = database
        .filter(|d| !d.is_empty())
        .or_else(|| info.database.clone());
    // Its savepoint (or BEGIN … ROLLBACK) never takes in a statement or a save started beside it
    // on the tab: one request with transaction control at a time on the session.
    let _turn = super::query::turn(&info, &rel).await?;
    let before = rel.tx_status();
    let at = now_ms();
    let started = Instant::now();
    let opts = run::Options {
        mode,
        timeout: limit(timeout_ms),
        ..Default::default()
    };
    // A "Stop" pressed too late for the last request lands first, on nothing: not on the
    // savepoint (or BEGIN) the plan opens.
    info.stop_landed().await;
    info.take_stop();
    let result = run::relational(&rel, info.kind, database.as_deref(), &sql, &opts)
        .await
        .map(|p| stopped(p, &opts, info.take_stop()));
    state.history.record_plan(
        entry(&info, database, &sql, at, started, &result),
        mode.tag(),
    );
    match result {
        Ok(plan) => Ok(ExplainOutcome {
            plan,
            tx: info.info(rel.tx_status()),
        }),
        Err(e) => {
            let tx = if e.kind == ErrorKind::Connection {
                lost(state, session_id, &info, rel.tx_status().max_with(before)).await
            } else {
                info.info(rel.tx_status())
            };
            Err(with_tx(e, tx))
        }
    }
}

/// Plan of a MongoDB `find` / `findOne` / `aggregate` statement of a query tab.
#[tauri::command]
pub async fn mongo_explain(
    state: State<'_, AppState>,
    session_id: String,
    database: String,
    statement: String,
    mode: ExplainMode,
    timeout_ms: Option<u64>,
    from: crate::place::Seen,
) -> DbResult<Plan> {
    crate::place::statement(&state, &session_id, &from, None).await?;
    mongo_explain_in(&state, &session_id, database, statement, mode, timeout_ms).await
}

/// [`mongo_explain`] without Tauri (integration tests).
pub async fn mongo_explain_in(
    state: &AppState,
    session_id: &str,
    database: String,
    statement: String,
    mode: ExplainMode,
    timeout_ms: Option<u64>,
) -> DbResult<Plan> {
    let info = state.session_entry(session_id).await?.1;
    let at = now_ms();
    let started = Instant::now();
    let opts = run::Options {
        mode,
        timeout: limit(timeout_ms),
        ..Default::default()
    };
    info.take_stop();
    let result = with_session(state, session_id, async |c| {
        let doc = c.document()?.clone();
        run::document(&doc, &database, &statement, &opts).await
    })
    .await
    .map(|p| stopped(p, &opts, info.take_stop()));
    let used = crate::drivers::mongodb::shell::statement_database(&statement, &database);
    state.history.record_plan(
        entry(&info, used, &statement, at, started, &result),
        mode.tag(),
    );
    result
}

/// Writes a plan's raw text (or a comparison) to the file the user picked.
#[tauri::command]
pub fn explain_save(path: String, text: String) -> DbResult<()> {
    std::fs::write(&path, text)
        .map_err(|e| DbError::internal(tr!(COMMANDS_COULDNT_WRITE_PATH_E, path, e)))
}
