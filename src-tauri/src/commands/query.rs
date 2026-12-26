//! Per-tab sessions: SQL execution (with manual-commit transactions and the query history),
//! "load more", table pages.

use std::sync::Arc;
use std::time::Instant;

use serde::{Deserialize, Serialize};
use tauri::State;

use crate::drivers::{
    AnyConnection, PageRequest, RelationalConnection, TableRef, TxStatus, DEFAULT_MAX_ROWS,
};
use crate::edit::Param;
use crate::error::{DbError, DbResult, ErrorKind};
use crate::state::{AppState, SessionInfo, TxInfo};
use crate::store::history::{now_ms, NewEntry};
use crate::transaction;
use crate::value::QueryResult;

/// Hard upper bound for one request, whatever the UI asks for.
const MAX_ROWS_LIMIT: usize = 50_000;

fn clamp(max_rows: Option<usize>) -> usize {
    max_rows
        .unwrap_or(DEFAULT_MAX_ROWS)
        .clamp(1, MAX_ROWS_LIMIT)
}

#[tauri::command]
pub async fn open_session(
    state: State<'_, AppState>,
    id: String,
    database: Option<String>,
    edit: Option<bool>,
    from: Option<crate::place::Seen>,
) -> DbResult<String> {
    state
        .open_session_at(&id, database.as_deref(), edit.unwrap_or(false), from.as_ref())
        .await
}

/// The page's first call ([`AppState::page_started`]).
#[tauri::command]
pub async fn page_started(state: State<'_, AppState>) -> DbResult<usize> {
    Ok(state.page_started().await)
}

#[tauri::command]
pub async fn close_session(state: State<'_, AppState>, session_id: String) -> DbResult<()> {
    state.close_session(&session_id).await
}

/// Runs `f` on the session's connection. A connection-level failure (server gone,
/// connection killed) closes the session, so the tab's next request opens a fresh one
/// instead of failing forever.
pub(crate) async fn with_session<T>(
    state: &AppState,
    session_id: &str,
    f: impl AsyncFnOnce(AnyConnection) -> DbResult<T>,
) -> DbResult<T> {
    let conn = state.session(session_id).await?;
    let result = f(conn).await;
    if let Err(e) = &result {
        if e.kind == ErrorKind::Connection {
            let _ = state.close_session(session_id).await;
        }
    }
    result
}

/// [`with_session`] for a read on a tab's session. On a relational database it first waits for
/// the session's turn and holds it while it reads ([`SessionInfo::wait_turn`]), so it never runs
/// inside the transaction of a save, a statement or a designer's change still going on there. A
/// "Stop" pressed while it reads cancels whatever it sends next too, as for a statement (some
/// reads send several queries, and a lock held elsewhere holds up each of them). MongoDB and
/// Redis as before.
pub(crate) async fn read_session<T>(
    state: &AppState,
    session_id: &str,
    f: impl AsyncFnOnce(AnyConnection) -> DbResult<T>,
) -> DbResult<T> {
    let (conn, info) = state.session_entry(session_id).await?;
    let result = match conn.relational() {
        Ok(rel) => {
            let rel = rel.clone();
            let _turn = info.wait_turn().await;
            crate::commands::backup::until_stopped(&info, &rel, f(conn)).await
        }
        Err(_) => f(conn).await,
    };
    if let Err(e) = &result {
        if e.kind == ErrorKind::Connection {
            let _ = state.close_session(session_id).await;
        }
    }
    result
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExecuteOutcome {
    pub results: Vec<QueryResult>,
    /// Transaction state after the statement, as the server reports it.
    pub tx: TxInfo,
    /// Where it ran (only for the interface).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub place: Option<crate::place::Place>,
}

/// Puts the transaction state on an error (`data.tx`), so the UI follows it after a failed
/// statement too (PostgreSQL: the block is now aborted; a lost connection: it is gone).
pub(crate) fn with_tx(mut e: DbError, tx: TxInfo) -> DbError {
    match e.data.as_deref_mut() {
        None => e.data = Some(Box::new(serde_json::json!({ "tx": tx }))),
        // Other details already there (table editing: the failed change): add it.
        Some(serde_json::Value::Object(map)) if !map.contains_key("tx") => {
            map.insert("tx".into(), serde_json::json!(tx));
        }
        Some(_) => {}
    }
    e
}

/// The request's turn on the session ([`SessionInfo::take_turn`]), or "stopped" with the
/// transaction as it is when "Stop" was pressed while it waited.
pub(crate) async fn turn<'a>(info: &'a SessionInfo, rel: &Arc<dyn RelationalConnection>) -> DbResult<tokio::sync::MutexGuard<'a, ()>> {
    info.take_turn().await.ok_or_else(|| with_tx(crate::commands::backup::stopped(), info.info(rel.tx_status())))
}

/// The session's connection broke: close it (the tab reopens one) and report what was lost.
pub(crate) async fn lost(
    state: &AppState,
    session_id: &str,
    info: &SessionInfo,
    was: TxStatus,
) -> TxInfo {
    let _ = state.close_session(session_id).await;
    // The open transaction went with the connection: the server rolled it back.
    crate::commands::backup::tx_ended(state, info, true);
    info.lose(was)
}

/// `e`, or the loss of the connection when the driver gave it up meanwhile (planning and backing
/// up go on past a failed query and report something else).
pub(crate) async fn with_tx_or_lost(state: &AppState, session_id: &str, info: &SessionInfo, rel: &Arc<dyn RelationalConnection>, e: DbError) -> DbError {
    match rel.gone() {
        Some(gone) => with_tx(gone, lost(state, session_id, info, rel.tx_status()).await),
        None => with_tx(e, info.info(rel.tx_status())),
    }
}

/// A transaction open before a request and closed after it: marks the backups made inside it
/// when it was rolled back (and forgets them either way).
fn settle(state: &AppState, info: &SessionInfo, was: TxStatus, now: TxStatus, rolled_back: bool) {
    if was != TxStatus::Idle && now == TxStatus::Idle {
        crate::commands::backup::tx_ended(state, info, rolled_back || was == TxStatus::Failed);
    }
}

/// `ROLLBACK` / `ABORT` (not `ROLLBACK TO SAVEPOINT`, which leaves the transaction open).
fn is_rollback(sql: &str) -> bool {
    let first = sql
        .split(|c: char| c.is_whitespace() || c == ';')
        .find(|w| !w.is_empty())
        .unwrap_or("")
        .to_ascii_uppercase();
    matches!(first.as_str(), "ROLLBACK" | "ABORT")
}

fn summary(results: &[QueryResult]) -> (Option<u64>, bool, Option<u64>) {
    let rows = results
        .iter()
        .filter(|r| r.is_query)
        .map(|r| r.rows.len() as u64)
        .reduce(|a, b| a + b);
    let has_more = results.iter().any(|r| r.has_more);
    let affected = results
        .iter()
        .filter_map(|r| r.rows_affected)
        .reduce(|a, b| a + b);
    (rows, has_more, affected)
}

/// A placeholder value from the query tab's panel. `type`: text, number, bool, datetime, null.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct QueryParam {
    pub name: String,
    #[serde(rename = "type")]
    pub ty: String,
    pub value: String,
}

/// Placeholder values → driver parameters. Numbers that fit an integer are sent as one
/// (MySQL `LIMIT ?` needs it); other numbers as a double for MySQL / SQLite and as text for
/// PostgreSQL (the server parses them into the column's type without losing digits). Booleans
/// are 1 / 0 except in PostgreSQL; dates and times are text the server converts.
pub fn query_params(kind: crate::drivers::DbKind, params: &[QueryParam]) -> DbResult<Vec<Param>> {
    use crate::drivers::DbKind;
    params
        .iter()
        .map(|p| {
            let v = p.value.trim();
            Ok(match p.ty.as_str() {
                "null" => Param::Null,
                "number" => {
                    if let Ok(i) = v.parse::<i64>() {
                        Param::Int(i)
                    } else if kind == DbKind::Postgres {
                        if v.parse::<f64>().is_err() {
                            return Err(DbError::query(tr!(
                                COMMANDS_PARAMETER_NAME_ISNT_NUMBER_V,
                                name = p.name,
                                v
                            )));
                        }
                        Param::Text(v.to_owned())
                    } else {
                        Param::Double(v.parse::<f64>().map_err(|_| {
                            DbError::query(tr!(
                                COMMANDS_PARAMETER_NAME_ISNT_NUMBER_V,
                                name = p.name,
                                v
                            ))
                        })?)
                    }
                }
                "bool" => {
                    let b = match v.to_ascii_lowercase().as_str() {
                        "true" | "t" | "1" => true,
                        "false" | "f" | "0" => false,
                        _ => {
                            return Err(DbError::query(tr!(
                                COMMANDS_PARAMETER_NAME_CAN_ONLY_TRUE,
                                name = p.name
                            )))
                        }
                    };
                    if kind == DbKind::Postgres {
                        Param::Text(b.to_string())
                    } else {
                        Param::Int(i64::from(b))
                    }
                }
                "datetime" => Param::Text(v.replacen('T', " ", 1)),
                _ => Param::Text(p.value.clone()),
            })
        })
        .collect()
}

/// The values as kept in the history: each name once, in first-seen order.
fn history_params(params: &[QueryParam]) -> serde_json::Value {
    let mut seen = std::collections::HashSet::new();
    serde_json::Value::Array(
        params
            .iter()
            .filter(|p| seen.insert(p.name.clone()))
            .map(|p| serde_json::json!({ "name": p.name, "type": p.ty, "value": p.value }))
            .collect(),
    )
}

/// Runs one statement. Returns one result per result set; `elapsed_ms` of each is the time
/// of the whole statement.
///
/// `manual_commit`: when no transaction is open and the statement works on data, a
/// transaction is started first (`transaction::opens_transaction`). `database` names the
/// tab's current database for the history (MySQL `USE` changes it). `params`: placeholder
/// values bound in order (`sql` has the driver's `$n` / `?`); `source` is the statement as
/// written, for the history.
// A command's arguments are its JS parameters.
#[allow(clippy::too_many_arguments)]
#[tauri::command]
pub async fn execute(
    state: State<'_, AppState>,
    session_id: String,
    sql: String,
    max_rows: Option<usize>,
    manual_commit: Option<bool>,
    database: Option<String>,
    params: Option<Vec<QueryParam>>,
    source: Option<String>,
    backup: Option<crate::backup::before::Choice>,
    cover: Option<Vec<String>>,
    from: crate::place::Seen,
    run: Option<crate::place::Seen>,
) -> DbResult<ExecuteOutcome> {
    // Before anything is backed up, or a transaction begins.
    let place = crate::place::statement(&state, &session_id, &from, run.as_ref()).await?;
    let bound = params.map(|p| Bound {
        params: p,
        source: source.unwrap_or_else(|| sql.clone()),
    });
    execute_inner(
        &state,
        &session_id,
        sql,
        bound,
        max_rows,
        manual_commit.unwrap_or(false),
        database,
        backup.unwrap_or_default(),
        &cover.unwrap_or_default(),
    )
    .await
    .map(|o| ExecuteOutcome { place: Some(place), ..o })
}

/// Runs a statement again after the check found it changes tables the backup didn't have:
/// `extra` (`schema.table`) are backed up too (integration tests; the app passes `cover` to
/// [`execute`]).
pub async fn execute_cover(state: &AppState, session_id: &str, sql: String, extra: Vec<String>) -> DbResult<ExecuteOutcome> {
    execute_inner(state, session_id, sql, None, None, false, None, crate::backup::before::Choice::Auto, &extra).await
}

/// A user variable used where a password goes (or set, after a statement of this connection
/// used it so this run: `known`): the backup records of this connection whose statement set it
/// don't keep it (the history and the agent activity log do the same with their entries).
pub fn backups_forget_setting(state: &AppState, conn_id: &str, statements: &[&str], known: std::collections::HashSet<String>) {
    let vars = crate::store::uservar::to_forget(statements, &known);
    if !vars.is_empty() {
        let (backups, conn) = (state.backups.clone(), conn_id.to_owned());
        crate::i18n::spawn_blocking(move || backups.store.forget_setting(&conn, &vars));
    }
}

/// A statement with placeholder values: `params` in bind order, `source` the statement as
/// written (kept in the history; the SQL sent has the driver's `$n` / `?`).
pub struct Bound {
    pub params: Vec<QueryParam>,
    pub source: String,
}

/// [`execute`] without Tauri (integration tests), without the backup before changes (the
/// tests of other features run statements the backup would ask about; the backup tests use
/// [`execute_with`] with a choice).
pub async fn execute_in(
    state: &AppState,
    session_id: &str,
    sql: String,
    max_rows: Option<usize>,
    manual_commit: bool,
    database: Option<String>,
) -> DbResult<ExecuteOutcome> {
    execute_bound(state, session_id, sql, None, max_rows, manual_commit, database).await
}

/// [`execute_in`] with placeholder values.
pub async fn execute_bound(
    state: &AppState,
    session_id: &str,
    sql: String,
    bound: Option<Bound>,
    max_rows: Option<usize>,
    manual_commit: bool,
    database: Option<String>,
) -> DbResult<ExecuteOutcome> {
    execute_with(
        state,
        session_id,
        sql,
        bound,
        max_rows,
        manual_commit,
        database,
        crate::backup::before::Choice::Skip,
    )
    .await
}

/// [`execute_bound`] with the backup before changes (1.12.0): what the query editor runs.
#[allow(clippy::too_many_arguments)]
pub async fn execute_with(
    state: &AppState,
    session_id: &str,
    sql: String,
    bound: Option<Bound>,
    max_rows: Option<usize>,
    manual_commit: bool,
    database: Option<String>,
    backup: crate::backup::before::Choice,
) -> DbResult<ExecuteOutcome> {
    execute_inner(state, session_id, sql, bound, max_rows, manual_commit, database, backup, &[]).await
}

#[allow(clippy::too_many_arguments)]
async fn execute_inner(
    state: &AppState,
    session_id: &str,
    sql: String,
    bound: Option<Bound>,
    max_rows: Option<usize>,
    manual_commit: bool,
    database: Option<String>,
    backup: crate::backup::before::Choice,
    cover: &[String],
) -> DbResult<ExecuteOutcome> {
    let session_id = session_id.to_owned();
    state.backups.touch();
    let (conn, info) = state.session_entry(&session_id).await?;
    let rel: Arc<dyn RelationalConnection> = conn.relational()?.clone();
    // One request with transaction control at a time on the session: the state is read once it
    // is this one's turn, and the time counts from there.
    let _turn = turn(&info, &rel).await?;
    let at = now_ms();
    let started = Instant::now();
    let before = rel.tx_status();

    if rel.transaction_pooled() {
        if let Some(what) = transaction::keeps_session_state(info.kind, &sql) {
            let e = if what == crate::agent::guard::sql::DYNAMIC_SQL {
                DbError::unsupported(trs!(COMMANDS_TRANSACTION_POOL_DYNAMIC_SQL))
            } else {
                DbError::unsupported(tr!(COMMANDS_TRANSACTION_POOL_SESSION_STATEMENT, what))
                    .with_hint(trs!(COMMANDS_TRANSACTION_POOL_SESSION_STATEMENT_HINT))
            };
            return Err(with_tx(e, info.info(before)));
        }
    }

    // Safety net (1.12.0): back up what the statement can lose before it runs.
    let tab_db = database
        .clone()
        .filter(|d| !d.is_empty())
        .or_else(|| info.database.clone());
    // `BEGIN; …; COMMIT;`: the statements between are backed up as usual
    // and run in a transaction opened here, checked, then committed.
    let body = if bound.is_none() { crate::commands::backup::one_transaction(info.kind, &rel, &sql) } else { None };
    let guard = match crate::commands::backup::before_statement(
        state,
        &info,
        &rel,
        tab_db.as_deref(),
        body.as_deref().unwrap_or(&sql),
        bound.is_some(),
        backup,
        // Manual commit: the transaction the backup opens is the user's, left open.
        manual_commit && before == TxStatus::Idle && transaction::opens_transaction(info.kind, &sql),
        cover,
    )
    .await
    {
        Ok(g) => g,
        Err(e) => return Err(with_tx_or_lost(state, &session_id, &info, &rel, e).await),
    };
    let mut guard = guard;
    let own_tx = guard.as_ref().is_some_and(|g| g.own_tx);

    let begun = !own_tx && manual_commit && before == TxStatus::Idle && transaction::opens_transaction(info.kind, &sql);
    if begun {
        if let Err(e) = rel.execute(transaction::begin_sql(info.kind), 1).await {
            let tx = if e.kind == ErrorKind::Connection {
                lost(state, &session_id, &info, before).await
            } else {
                info.info(rel.tx_status())
            };
            return Err(with_tx(e, tx));
        }
    }

    // A backed-up script that is one transaction: its body runs in a transaction of ours.
    let run_sql = match (&body, guard.as_mut()) {
        (Some(b), Some(g)) => {
            if rel.tx_status() == TxStatus::Idle {
                if let Err(e) = rel.execute(crate::commands::backup::begin_sql(info.kind), 1).await {
                    let tx = if e.kind == ErrorKind::Connection {
                        lost(state, &session_id, &info, before).await
                    } else {
                        info.info(rel.tx_status())
                    };
                    return Err(with_tx(e, tx));
                }
            }
            g.adopt_tx(transaction::commits_midway(info.kind, b));
            b.as_str()
        }
        _ => sql.as_str(),
    };
    let mut ready = match guard.as_mut() {
        Some(g) => g.arm(&rel, run_sql).await,
        None => Ok(()),
    };
    // "Stop" pressed since the backup: the statement doesn't start.
    if ready.is_ok() && info.take_stop() {
        ready = Err(crate::commands::backup::stopped());
    }
    if let Err(e) = ready {
        let _hold = info.hold_stop().await;
        if let Some(g) = guard {
            g.abandon(state, &rel).await;
        }
        // No transaction before and the statement never went out: what is open was opened here or
        // by the backup, and a cancel may have ended the backup's own ROLLBACK.
        if before == TxStatus::Idle && rel.tx_status() != TxStatus::Idle {
            let _ = rel.execute("ROLLBACK", 0).await;
        }
        return Err(with_tx_or_lost(state, &session_id, &info, &rel, e).await);
    }
    // It commits the open transaction by itself: closing the tab meanwhile doesn't roll back
    // what came before it, so these backups aren't the session's to mark until it has ended.
    let held = match transaction::commits_midway(info.kind, run_sql) && !transaction::is_transaction_control(info.kind, run_sql) {
        true => info.take_backups(),
        false => Vec::new(),
    };
    let result = match &bound {
        None => rel.execute(run_sql, clamp(max_rows)).await,
        Some(b) => match query_params(info.kind, &b.params) {
            Ok(p) => rel.execute_params(&sql, p, clamp(max_rows)).await,
            Err(e) => Err(e),
        },
    };
    held.into_iter().for_each(|id| info.add_backup(id));
    // What came before an error is shown next to it.
    let before_error = if result.is_err() { rel.before_error() } else { Vec::new() };
    let made = guard.as_ref().and_then(|g| g.entry_id());
    let result = match guard {
        Some(g) => {
            // The statement is over: "Stop" no longer reaches what follows.
            let _hold = info.hold_stop().await;
            g.finish(state, &rel, result).await.map_err(|e| rel.gone().unwrap_or(e))
        }
        None => result,
    };
    let after = rel.tx_status();
    settle(state, &info, before, after, is_rollback(&sql));
    if let (Some(id), true) = (made.clone(), after != TxStatus::Idle) {
        // Also after an error: what ran before it in the same text is in the transaction. (The
        // backup of a statement that was undone is gone already, or it is known what to say.)
        let kept = || state.backups.store.list(&info.conn_id).is_ok_and(|l| l.iter().any(|e| e.id == id && e.outcome.is_none()));
        if result.is_ok() || kept() {
            crate::commands::backup::tx_backup(state, &info, id);
        }
    }
    // The tab was closed meanwhile: nobody is left to say what becomes of these.
    let broke = matches!(&result, Err(e) if e.kind == ErrorKind::Connection);
    if after != TxStatus::Idle && !broke && state.session_entry(&session_id).await.is_err() {
        let _ = state.backups.store.set_outcome(&info.conn_id, &info.take_backups(), Some(crate::backup::model::ChangeOutcome::Uncertain));
    }
    let elapsed = started.elapsed().as_secs_f64() * 1000.0;
    if changes_structure(&sql) {
        state.forget_table_metas(&info.conn_id);
    }
    let mut entry = NewEntry {
        conn_id: info.conn_id.clone(),
        conn_name: info.conn_name.clone(),
        kind: info.kind,
        database: database
            .filter(|d| !d.is_empty())
            .or_else(|| info.database.clone()),
        statement: bound
            .as_ref()
            .map(|b| b.source.clone())
            .unwrap_or_else(|| sql.clone()),
        executed_at: at,
        elapsed_ms: elapsed,
        rows: None,
        has_more: false,
        affected: None,
        error: None,
    };
    let recorded = bound.as_ref().map(|b| history_params(&b.params));
    backups_forget_setting(state, &info.conn_id, &[&entry.statement], state.history.used_vars(&info.conn_id));
    match result {
        Ok(mut results) => {
            for r in &mut results {
                r.elapsed_ms = elapsed;
            }
            (entry.rows, entry.has_more, entry.affected) = summary(&results);
            state.history.record_with_params(entry, recorded);
            let counted = !transaction::is_transaction_control(info.kind, &sql);
            let tx = info.track(rel.tx_status(), at, counted);
            Ok(ExecuteOutcome { results, tx, place: None })
        }
        Err(e) => {
            entry.error = Some(e.message.clone());
            state.history.record_with_params(entry, recorded);
            let tx = if e.kind == ErrorKind::Connection {
                crate::commands::backup::tx_broke(state, &info, run_sql, made);
                // `before` may be idle while the app's BEGIN just opened one.
                lost(state, &session_id, &info, rel.tx_status().max_with(before)).await
            } else {
                info.track(rel.tx_status(), at, false)
            };
            let mut e = with_tx(e, tx);
            if let (false, Some(serde_json::Value::Object(map))) = (before_error.is_empty(), e.data.as_deref_mut()) {
                let sets: Vec<_> = before_error.into_iter().map(|r| QueryResult { elapsed_ms: elapsed, ..r }).collect();
                map.insert("results".into(), serde_json::json!(sets));
            }
            Err(e)
        }
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TxEndOutcome {
    pub tx: TxInfo,
    /// COMMIT was asked for but the transaction had failed (PostgreSQL): the server rolled
    /// it back instead.
    pub rolled_back: bool,
    pub elapsed_ms: f64,
}

/// Commits (`commit`) or rolls back the session's transaction.
#[tauri::command]
pub async fn tx_end(
    state: State<'_, AppState>,
    session_id: String,
    commit: bool,
    database: Option<String>,
) -> DbResult<TxEndOutcome> {
    tx_end_in(&state, &session_id, commit, database).await
}

/// [`tx_end`] without Tauri (integration tests).
pub async fn tx_end_in(
    state: &AppState,
    session_id: &str,
    commit: bool,
    database: Option<String>,
) -> DbResult<TxEndOutcome> {
    let (conn, info) = state.session_entry(session_id).await?;
    let rel = conn.relational()?.clone();
    let _turn = turn(&info, &rel).await?;
    // A "Stop" pressed too late for the last request lands first, on nothing: it doesn't end
    // this COMMIT. Not held while it runs: a COMMIT that hangs can still be stopped.
    info.stop_landed().await;
    let before = rel.tx_status();
    let sql = if commit { "COMMIT" } else { "ROLLBACK" };
    let at = now_ms();
    let started = Instant::now();
    let result = rel.execute(sql, 1).await;
    let elapsed = started.elapsed().as_secs_f64() * 1000.0;
    state.history.record(NewEntry {
        conn_id: info.conn_id.clone(),
        conn_name: info.conn_name.clone(),
        kind: info.kind,
        database: database
            .filter(|d| !d.is_empty())
            .or_else(|| info.database.clone()),
        statement: sql.into(),
        executed_at: at,
        elapsed_ms: elapsed,
        rows: None,
        has_more: false,
        affected: None,
        error: result.as_ref().err().map(|e| e.message.clone()),
    });
    if result.is_ok() {
        settle(state, &info, before, rel.tx_status(), !commit);
    }
    match result {
        Ok(_) => Ok(TxEndOutcome {
            tx: info.track(rel.tx_status(), at, false),
            rolled_back: commit && before == TxStatus::Failed,
            elapsed_ms: elapsed,
        }),
        Err(e) => {
            let tx = if e.kind == ErrorKind::Connection {
                lost(state, session_id, &info, before).await
            } else {
                info.track(rel.tx_status(), at, false)
            };
            Err(with_tx(e, tx))
        }
    }
}

/// Transaction state of a session. With `probe`, also checks that the connection still
/// works (cheaply, see `RelationalConnection::alive`); a dead one is closed and the error
/// says whether a transaction was lost with it.
#[tauri::command]
pub async fn tx_status(
    state: State<'_, AppState>,
    session_id: String,
    probe: Option<bool>,
) -> DbResult<TxInfo> {
    tx_status_in(&state, &session_id, probe.unwrap_or(false)).await
}

/// [`tx_status`] without Tauri (integration tests).
pub async fn tx_status_in(state: &AppState, session_id: &str, probe: bool) -> DbResult<TxInfo> {
    let (conn, info) = state.session_entry(session_id).await?;
    let rel = conn.relational()?.clone();
    let status = rel.tx_status();
    if probe && !rel.alive().await {
        let tx = lost(state, session_id, &info, status).await;
        return Err(with_tx(
            DbError::connection(trs!(COMMANDS_CONNECTION_SERVER_WAS_LOST))
                .with_hint(trs!(COMMANDS_RUN_AGAIN_TAB_RECONNECTS_AUTOMATICALLY))
                .with_code(crate::error::CONNECTION_LOST),
            tx,
        ));
    }
    Ok(info.info(status))
}

#[tauri::command]
pub async fn fetch_more(
    state: State<'_, AppState>,
    session_id: String,
    max_rows: Option<usize>,
) -> DbResult<QueryResult> {
    read_session(&state, &session_id, async |conn| {
        let started = Instant::now();
        let mut result = conn.relational()?.fetch_more(clamp(max_rows)).await?;
        result.elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
        Ok(result)
    })
    .await
}

/// Stops the statement running in a session. `false` = nothing was running.
#[tauri::command]
pub async fn cancel(state: State<'_, AppState>, session_id: String) -> DbResult<bool> {
    cancel_in(&state, &session_id).await
}

/// [`cancel`] without Tauri (integration tests).
pub async fn cancel_in(state: &AppState, session_id: &str) -> DbResult<bool> {
    let (conn, info) = state.session_entry(session_id).await?;
    // Noted even when nothing was running just now: between two steps of one request (the
    // backup before a statement) the next step must not start. The next request on the
    // session waits until the cancel has arrived.
    let stopped = info.stop_with(conn.cancel()).await?;
    if stopped && matches!(conn, AnyConnection::KeyValue(_)) {
        // The reply of a stopped Redis command may still arrive on that socket; the tab
        // gets a fresh connection with its next request.
        let _ = state.close_session(session_id).await;
    }
    Ok(stopped)
}

#[tauri::command]
pub async fn fetch_page(
    state: State<'_, AppState>,
    session_id: String,
    request: PageRequest,
) -> DbResult<QueryResult> {
    fetch_page_in(&state, &session_id, request).await
}

/// [`fetch_page`] without Tauri (integration tests).
pub async fn fetch_page_in(state: &AppState, session_id: &str, request: PageRequest) -> DbResult<QueryResult> {
    let mut request = request;
    request.limit = request.limit.clamp(1, MAX_ROWS_LIMIT as u32);
    read_session(state, session_id, async |conn| {
        let started = Instant::now();
        let mut result = conn.relational()?.fetch_page(&request).await?;
        result.elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
        Ok(result)
    })
    .await
}

#[tauri::command]
pub async fn count_rows(
    state: State<'_, AppState>,
    session_id: String,
    table: TableRef,
    filter: Option<String>,
) -> DbResult<u64> {
    count_rows_in(&state, &session_id, &table, filter.as_deref()).await
}

/// [`count_rows`] without Tauri (integration tests).
pub async fn count_rows_in(state: &AppState, session_id: &str, table: &TableRef, filter: Option<&str>) -> DbResult<u64> {
    read_session(state, session_id, async |conn| conn.relational()?.count_rows(table, filter).await).await
}

/// The statements may change a table's structure (cached table structures are dropped).
/// Errs on the side of dropping: any such keyword anywhere counts.
pub(crate) fn changes_structure(sql: &str) -> bool {
    sql.split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .any(|w| {
            ["CREATE", "ALTER", "DROP", "RENAME", "TRUNCATE"]
                .iter()
                .any(|k| w.eq_ignore_ascii_case(k))
        })
}

#[cfg(test)]
mod tests {
    use super::changes_structure;

    #[test]
    fn structure_changes_behind_a_prefix_drop_the_cache() {
        // MariaDB runs the statement after SET STATEMENT ... FOR; the word
        // check sees ALTER anywhere, so the cached structure is dropped too.
        assert!(changes_structure(
            "SET STATEMENT max_statement_time=60 FOR ALTER TABLE t ADD c INT"
        ));
        assert!(changes_structure("CREATE OR REPLACE TABLE t (a INT)"));
        assert!(!changes_structure(
            "SET STATEMENT max_statement_time=60 FOR SELECT * FROM t"
        ));
    }
}
