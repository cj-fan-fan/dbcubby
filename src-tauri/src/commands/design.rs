//! Table designer commands (MySQL, PostgreSQL, SQLite). The designer tab has its own
//! session; reading, planning, prechecks and saving all go through it. Whole-table
//! operations from the sidebar use a dedicated connection. Every DDL statement that reaches
//! the server is written to the query history.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;

use serde::Serialize;
use tauri::State;

use super::query::read_session;
use crate::design::apply::{self, ApplyOutcome};
use crate::design::check::{self, CheckResult};
use crate::design::ddl::{self, DesignPlan, PlanContext};
use crate::design::model::{Catalog, TableDesign};
use crate::design::ops::{self, OpPlan, TableOp};
use crate::design::read::{self, Loaded};
use crate::design::types;
use crate::drivers::{DbKind, RelationalConnection, TableRef};
use crate::error::{DbError, DbResult};
use crate::state::{AppState, By};
use crate::store::history::{now_ms, NewEntry};
use crate::transfer::dump::{get, query};
use crate::transfer::sqlgen::string_literal;

/// DDL waits for locks other sessions hold (an uncommitted transaction in a data tab): give
/// up after a while instead of hanging. SQLite already has a busy timeout.
///
/// Behind a transaction pool a session SET would land on whichever backend is free and stay
/// there for other clients: nothing is sent here, and
/// [`local_lock_wait`] sets it inside each transaction instead.
pub(crate) async fn limit_lock_wait(conn: &dyn RelationalConnection, kind: DbKind) {
    if conn.transaction_pooled() {
        return;
    }
    let sql = match kind {
        DbKind::Postgres => "SET lock_timeout = '10s'",
        DbKind::Mysql => "SET SESSION lock_wait_timeout = 10",
        _ => return,
    };
    let _ = conn.execute(sql, 0).await;
}

/// [`limit_lock_wait`] behind a transaction pool: right after `BEGIN`, for that transaction.
pub(crate) async fn local_lock_wait(conn: &dyn RelationalConnection, kind: DbKind) {
    if kind == DbKind::Postgres && conn.transaction_pooled() {
        let _ = conn.execute("SET LOCAL lock_timeout = '10s'", 0).await;
    }
}

/// What to do about a failed DDL statement: locks and missing privileges.
pub(crate) fn apply_hint(e: DbError) -> DbError {
    let m = e.message.to_lowercase();
    if m.contains("lock timeout")
        || m.contains("lock wait timeout")
        || m.contains("database is locked")
    {
        e.with_hint(trs!(COMMANDS_TABLE_LOCKED_ANOTHER_SESSION_E))
    } else if m.contains("system_user") {
        e.with_hint(trs!(COMMANDS_OBJECTS_DEFINER_ACCOUNT_SYSTEM_USER))
    } else if m.contains("must be owner of") {
        e.with_hint(trs!(COMMANDS_ONLY_OBJECTS_OWNER_SUPERUSER_CAN))
    } else if m.contains("access denied")
        || m.contains("permission denied")
        || m.contains("command denied")
    {
        e.with_hint(trs!(COMMANDS_CURRENT_ACCOUNT_LACKS_PRIVILEGE_OPERATION))
    } else {
        e
    }
}

fn designable(kind: DbKind) -> DbResult<()> {
    match kind {
        DbKind::Mysql | DbKind::Postgres | DbKind::Sqlite => Ok(()),
        _ => Err(DbError::unsupported(trs!(
            COMMANDS_ONLY_MYSQL_POSTGRESQL_SQLITE_TABLES
        ))),
    }
}

async fn session_rel(
    state: &AppState,
    session_id: &str,
) -> DbResult<(
    Arc<dyn RelationalConnection>,
    DbKind,
    Arc<crate::state::SessionInfo>,
)> {
    let (conn, info) = state.session_entry(session_id).await?;
    designable(info.kind)?;
    Ok((conn.relational()?.clone(), info.kind, info))
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DesignLoad {
    #[serde(flatten)]
    pub loaded: Loaded,
    pub server_version: String,
}

/// The table's structure and size.
#[tauri::command]
pub async fn design_load(
    state: State<'_, AppState>,
    session_id: String,
    table: TableRef,
) -> DbResult<DesignLoad> {
    load_in(&state, &session_id, &table).await
}

pub async fn load_in(state: &AppState, session_id: &str, table: &TableRef) -> DbResult<DesignLoad> {
    let (_, kind, _) = session_rel(state, session_id).await?;
    read_session(state, session_id, async |conn| {
        let rel = conn.relational()?;
        let loaded = read::load(rel.as_ref(), kind, table).await?;
        let server_version = rel.server_version().await.unwrap_or_default();
        Ok(DesignLoad {
            loaded,
            server_version,
        })
    })
    .await
}

/// What the dropdowns offer: types (PostgreSQL enums included), engines, character sets,
/// collations, the tables a foreign key can reference.
#[tauri::command]
pub async fn design_catalog(
    state: State<'_, AppState>,
    session_id: String,
    database: String,
) -> DbResult<Catalog> {
    let (_, kind, _) = session_rel(&state, &session_id).await?;
    read_session(&state, &session_id, async |conn| {
        read::catalog(conn.relational()?.as_ref(), kind, &database).await
    })
    .await
}

/// Columns of a table a foreign key may reference, in order.
#[tauri::command]
pub async fn design_ref_columns(
    state: State<'_, AppState>,
    session_id: String,
    table: TableRef,
) -> DbResult<Vec<String>> {
    read_session(&state, &session_id, async |conn| {
        Ok(conn
            .relational()?
            .list_columns(&table)
            .await?
            .into_iter()
            .map(|c| c.name)
            .collect())
    })
    .await
}

#[derive(Debug, Clone, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlanRequest {
    /// Database / schema; `name` is the table's current name (empty for a new table).
    pub table: TableRef,
    pub original: Option<TableDesign>,
    pub edited: TableDesign,
    #[serde(default)]
    pub using: HashMap<String, String>,
    #[serde(default)]
    pub rows: Option<u64>,
}

/// PostgreSQL: ids of the columns whose type change has no automatic (assignment) cast.
pub(crate) async fn pg_needs_using(
    conn: &dyn RelationalConnection,
    original: &TableDesign,
    edited: &TableDesign,
) -> Vec<String> {
    let d = DbKind::Postgres;
    let mut out = Vec::new();
    for o in &original.columns {
        let Some(n) = edited.column(&o.id) else {
            continue;
        };
        let (from, to) = (types::render(d, o), types::render(d, n));
        if from == to {
            continue;
        }
        // Same base type with another length / precision: always coerced.
        if types::canonical(d, &o.data_type) == types::canonical(d, &n.data_type)
            && o.array == n.array
        {
            continue;
        }
        let sql = format!(
            "WITH s AS (SELECT t.oid, t.typelem, t.typcategory FROM pg_type t WHERE t.oid = {}::regtype), \
                  d AS (SELECT t.oid, t.typelem, t.typcategory FROM pg_type t WHERE t.oid = {}::regtype) \
             SELECT CASE \
               WHEN d.typcategory = 'S' THEN true \
               WHEN s.oid = d.oid THEN true \
               WHEN s.typcategory = 'A' AND d.typcategory = 'A' THEN s.typelem = d.typelem OR EXISTS (SELECT 1 FROM pg_cast c \
                    WHERE c.castsource = s.typelem AND c.casttarget = d.typelem AND c.castcontext IN ('a', 'i')) \
               ELSE EXISTS (SELECT 1 FROM pg_cast c WHERE c.castsource = s.oid AND c.casttarget = d.oid AND c.castcontext IN ('a', 'i')) \
             END FROM s, d",
            string_literal(d, &from),
            string_literal(d, &to)
        );
        match query(conn, &sql).await {
            Ok(rows)
                if rows
                    .first()
                    .map(|r| get(r, 0))
                    .is_some_and(|v| v == "f" || v == "false") =>
            {
                out.push(n.id.clone())
            }
            _ => {}
        }
    }
    out
}

async fn context(conn: &dyn RelationalConnection, kind: DbKind, req: &PlanRequest) -> PlanContext {
    let mut ctx = PlanContext {
        table: req.table.clone(),
        server_version: conn.server_version().await.unwrap_or_default(),
        rows: req.rows,
        using: req.using.clone(),
        ..Default::default()
    };
    if let Some(orig) = &req.original {
        match kind {
            DbKind::Postgres => ctx.needs_using = pg_needs_using(conn, orig, &req.edited).await,
            DbKind::Sqlite => {
                ctx.sqlite_fk_enforced = read::sqlite_fk_enforced(conn).await;
                ctx.sqlite_triggers = read::sqlite_triggers(conn, &req.table)
                    .await
                    .unwrap_or_default();
            }
            _ => {}
        }
    }
    ctx
}

/// The statements a save would run, with what changes, notes, dangers and blocking errors.
#[tauri::command]
pub async fn design_plan(
    state: State<'_, AppState>,
    session_id: String,
    request: PlanRequest,
) -> DbResult<DesignPlan> {
    plan_in(&state, &session_id, &request).await
}

pub async fn plan_in(
    state: &AppState,
    session_id: &str,
    req: &PlanRequest,
) -> DbResult<DesignPlan> {
    let (rel, kind, info) = session_rel(state, session_id).await?;
    // A read: never inside the transaction of a request still running there.
    let _turn = info.wait_turn().await;
    let ctx = crate::commands::backup::until_stopped(&info, &rel, context(rel.as_ref(), kind, req)).await;
    Ok(ddl::plan(kind, &ctx, req.original.as_ref(), &req.edited))
}

/// Looks at the rows the change would reject or damage.
#[tauri::command]
pub async fn design_precheck(
    state: State<'_, AppState>,
    session_id: String,
    request: PlanRequest,
) -> DbResult<Vec<CheckResult>> {
    precheck_in(&state, &session_id, &request).await
}

pub async fn precheck_in(
    state: &AppState,
    session_id: &str,
    req: &PlanRequest,
) -> DbResult<Vec<CheckResult>> {
    let (rel, kind, info) = session_rel(state, session_id).await?;
    let Some(orig) = &req.original else {
        return Ok(Vec::new());
    };
    // A read: never inside the transaction of a request still running there.
    let _turn = info.wait_turn().await;
    crate::commands::backup::until_stopped(&info, &rel, check::precheck(rel.as_ref(), kind, &req.table, orig, &req.edited)).await
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DesignSaved {
    pub plan: DesignPlan,
    pub outcome: ApplyOutcome,
    /// The structure snapshot saved automatically before the change (setting on).
    pub snapshot: Option<crate::store::schema_snapshots::SnapshotMeta>,
    pub snapshot_error: Option<String>,
    /// The backup taken before the change (1.12.0).
    pub backup_id: Option<String>,
}

/// Plans again and runs the statements. Blocking errors of the plan refuse the save.
#[tauri::command]
pub async fn design_apply(
    state: State<'_, AppState>,
    session_id: String,
    request: PlanRequest,
    backup: Option<crate::backup::before::Choice>,
    from: crate::place::Seen,
) -> DbResult<DesignSaved> {
    state.session_at(&session_id, &from).await?;
    apply_with(&state, &session_id, &request, backup.unwrap_or_default()).await
}

/// Without the backup before the change (other features' tests; the UI goes through
/// [`apply_with`]).
pub async fn apply_in(
    state: &AppState,
    session_id: &str,
    req: &PlanRequest,
) -> DbResult<DesignSaved> {
    apply_with(state, session_id, req, crate::backup::before::Choice::Skip).await
}

pub async fn apply_with(
    state: &AppState,
    session_id: &str,
    req: &PlanRequest,
    backup: crate::backup::before::Choice,
) -> DbResult<DesignSaved> {
    let (rel, kind, info) = session_rel(state, session_id).await?;
    // Its BEGIN / COMMIT on the designer's session: one request with transaction control at a
    // time there.
    let _turn = super::query::turn(&info, &rel).await?;
    let cfg = state.still(&info.cfg).await?;
    state.forget_table_metas(&info.conn_id);
    let ctx = context(rel.as_ref(), kind, req).await;
    let plan = ddl::plan(kind, &ctx, req.original.as_ref(), &req.edited);
    if !plan.errors.is_empty() {
        return Err(DbError::config(plan.errors.join("\n")).with_hint(trs!(COMMANDS_FIX_THEN_SAVE)));
    }
    let database = Some(req.table.database.clone())
        .filter(|d| !d.is_empty())
        .or_else(|| info.database.clone());
    let record = |sql: &str, ms: f64, err: Option<&DbError>| {
        state.history.record(NewEntry {
            conn_id: info.conn_id.clone(),
            conn_name: info.conn_name.clone(),
            kind,
            database: database.clone(),
            statement: sql.to_owned(),
            executed_at: now_ms(),
            elapsed_ms: ms,
            rows: None,
            has_more: false,
            affected: None,
            error: err.map(|e| e.message.clone()),
        });
    };
    // A snapshot of the database before the change (on its metadata connection).
    let (snapshot, snapshot_error) = if plan.statements.is_empty() {
        (None, None)
    } else {
        let db = database.clone().unwrap_or_else(|| {
            if kind == DbKind::Sqlite {
                "main".into()
            } else {
                String::new()
            }
        });
        let schema = (kind == DbKind::Postgres)
            .then(|| req.table.schema.clone().unwrap_or_else(|| "public".into()));
        let side = crate::schema_diff::model::Side::live(&info.conn_id, &db, schema.as_deref());
        let name = req
            .original
            .as_ref()
            .map(|o| o.name.clone())
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| req.edited.name.clone());
        let reason = if req.original.is_some() {
            tr!(COMMANDS_BEFORE_SAVING_TABLE_NAME, name)
        } else {
            tr!(COMMANDS_BEFORE_CREATING_TABLE_NAME, name)
        };
        super::schema_snapshot::auto_before(state, &cfg, &side, reason).await
    };
    // The backup before the change (1.12.0): structure only, or with the data when the change
    // loses some (dropped columns, lossy type changes). Fails → nothing runs.
    let mut backup_id = None;
    if !plan.statements.is_empty() {
        // Noted for the outside-changes check (a new or renamed table included).
        let mut names = vec![req.edited.name.clone()];
        names.extend(req.original.as_ref().map(|o| o.name.clone()));
        super::backup::own(state, &info.conn_id, database.as_deref(), Some(names));
    }
    if let (Some(orig), false) = (&req.original, plan.statements.is_empty()) {
        let effect = if plan.dangerous {
            crate::backup::scope::Effect::Data
        } else {
            crate::backup::scope::Effect::Structure
        };
        let target = crate::backup::scope::Target {
            schema: (kind == DbKind::Postgres).then(|| req.table.schema.clone().unwrap_or_else(|| "public".into())),
            name: orig.name.clone(),
            inserted: false,
            effect,
        };
        backup_id = super::backup::before_tables(
            state,
            By::Open(&cfg),
            database.as_deref(),
            crate::backup::model::Op::Design,
            vec![target],
            backup,
        )
        .await?
        .map(|e| e.id);
    }
    limit_lock_wait(rel.as_ref(), kind).await;
    let back = crate::plain_strings::mysql_for(rel.as_ref(), kind).await?;
    let mut outcome = apply::apply(
        rel.as_ref(),
        kind,
        &req.table,
        &req.edited.name,
        &plan,
        &record,
    )
    .await;
    back.end(rel.as_ref()).await;
    outcome.error = outcome.error.map(apply_hint);
    if let Some(e) = &outcome.error {
        if e.kind == crate::error::ErrorKind::Connection {
            let _ = state.close_session(session_id).await;
        }
    }
    Ok(DesignSaved {
        plan,
        outcome,
        snapshot,
        snapshot_error,
        backup_id,
    })
}

/// The table's DDL as the database prints it.
#[tauri::command]
pub async fn design_ddl(
    state: State<'_, AppState>,
    session_id: String,
    table: TableRef,
) -> DbResult<String> {
    let (_, kind, _) = session_rel(&state, &session_id).await?;
    read_session(&state, &session_id, async |conn| {
        ops::table_ddl(conn.relational()?.as_ref(), kind, &table).await
    })
    .await
}

// ---------------------------------------------------------------------------------------
// Sidebar operations
// ---------------------------------------------------------------------------------------

async fn op_plan(
    conn: &dyn RelationalConnection,
    kind: DbKind,
    table: &TableRef,
    op: &TableOp,
) -> DbResult<OpPlan> {
    let design = match op {
        TableOp::Copy { .. } | TableOp::Truncate
            if kind != DbKind::Mysql || matches!(op, TableOp::Copy { .. }) =>
        {
            Some(read::load(conn, kind, table).await?.design)
        }
        _ => None,
    };
    ops::plan(kind, table, op, design.as_ref())
}

/// The statements of a rename / copy / empty / drop, for the confirmation.
#[tauri::command]
pub async fn table_op_preview(
    state: State<'_, AppState>,
    conn_id: String,
    table: TableRef,
    op: TableOp,
) -> DbResult<OpPlan> {
    let cfg = state.store.get(&conn_id).await?;
    designable(cfg.kind)?;
    let conn = state
        .open_dedicated(&conn_id, Some(&table.database))
        .await?;
    let rel = conn.relational()?.clone();
    let r = op_plan(rel.as_ref(), cfg.kind, &table, &op).await;
    let _ = conn.base().close().await;
    r
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OpOutcome {
    pub statements: Vec<String>,
    pub elapsed_ms: f64,
}

/// Runs a rename / copy / empty / drop on a connection of its own.
#[tauri::command]
pub async fn table_op_run(
    state: State<'_, AppState>,
    conn_id: String,
    table: TableRef,
    op: TableOp,
    backup: Option<crate::backup::before::Choice>,
    from: crate::place::Seen,
) -> DbResult<OpOutcome> {
    op_run_at(&state, &conn_id, &table, &op, backup.unwrap_or_default(), Some(&from)).await
}

pub async fn op_run_in(
    state: &AppState,
    conn_id: &str,
    table: &TableRef,
    op: &TableOp,
) -> DbResult<OpOutcome> {
    op_run_with(state, conn_id, table, op, crate::backup::before::Choice::Skip).await
}

pub async fn op_run_with(
    state: &AppState,
    conn_id: &str,
    table: &TableRef,
    op: &TableOp,
    backup: crate::backup::before::Choice,
) -> DbResult<OpOutcome> {
    op_run_at(state, conn_id, table, op, backup, None).await
}

/// [`op_run_with`] for a table listed at `from`.
pub async fn op_run_at(
    state: &AppState,
    conn_id: &str,
    table: &TableRef,
    op: &TableOp,
    backup: crate::backup::before::Choice,
    from: Option<&crate::place::Seen>,
) -> DbResult<OpOutcome> {
    let saved = state.saved_at(conn_id, from).await?;
    let cfg = &saved.0;
    designable(cfg.kind)?;
    // Emptying or dropping a table: its structure and data are backed up first (1.12.0).
    {
        let mut names = vec![table.name.clone()];
        match op {
            TableOp::Rename { new_name } | TableOp::Copy { new_name, .. } => names.push(new_name.clone()),
            _ => {}
        }
        super::backup::own(state, conn_id, Some(table.database.as_str()).filter(|d| !d.is_empty()), Some(names));
    }
    let backup_op = match op {
        TableOp::Truncate => Some(crate::backup::model::Op::Truncate),
        TableOp::Drop => Some(crate::backup::model::Op::DropTable),
        _ => None,
    };
    if let Some(bop) = backup_op {
        let target = crate::backup::scope::Target {
            schema: (cfg.kind == DbKind::Postgres).then(|| table.schema.clone().unwrap_or_else(|| "public".into())),
            name: table.name.clone(),
            effect: crate::backup::scope::Effect::Data,
            inserted: false,
        };
        let db = Some(table.database.as_str()).filter(|d| !d.is_empty());
        super::backup::before_tables(state, By::Saved(&saved), db, bop, vec![target], backup).await?;
    }
    let kind = cfg.kind;
    state.forget_table_metas(conn_id);
    let conn = state.open_saved(&saved, Some(&table.database)).await?;
    let rel = conn.relational()?.clone();
    let started = Instant::now();
    limit_lock_wait(rel.as_ref(), kind).await;
    crate::plain_strings::mysql(rel.as_ref(), kind).await?;
    let result = async {
        let plan = op_plan(rel.as_ref(), kind, table, op).await?;
        let record = |sql: &str, ms: f64, err: Option<&DbError>| {
            state.history.record(NewEntry {
                conn_id: conn_id.to_owned(),
                conn_name: cfg.name.clone(),
                kind,
                database: Some(table.database.clone()).filter(|d| !d.is_empty()),
                statement: sql.to_owned(),
                executed_at: now_ms(),
                elapsed_ms: ms,
                rows: None,
                has_more: false,
                affected: None,
                error: err.map(|e| e.message.clone()),
            });
        };
        let run = async |sql: &str| -> DbResult<()> {
            let t = Instant::now();
            let r = rel.execute(sql, 0).await.map(|_| ());
            record(sql, t.elapsed().as_secs_f64() * 1000.0, r.as_ref().err());
            r
        };
        if plan.transaction {
            run("BEGIN").await?;
        }
        for s in &plan.statements {
            if let Err(e) = run(s).await {
                if plan.transaction {
                    let _ = run("ROLLBACK").await;
                }
                return Err(e);
            }
        }
        if plan.transaction {
            run("COMMIT").await?;
        }
        Ok(OpOutcome {
            statements: plan.statements,
            elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
        })
    }
    .await;
    let _ = conn.base().close().await;
    result.map_err(apply_hint)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_ddl_gets_a_hint() {
        let hint = |m: &str| apply_hint(DbError::config(m)).hint;
        assert!(
            hint("Lock wait timeout exceeded; try restarting transaction")
                .unwrap()
                .contains("锁住")
        );
        assert!(hint("Access denied; you need (at least one of) the SYSTEM_USER privilege(s) for this operation").unwrap().contains("SYSTEM_USER"));
        assert!(hint("must be owner of table t").unwrap().contains("所有者"));
        assert!(hint("permission denied for schema s")
            .unwrap()
            .contains("权限"));
        assert_eq!(hint("syntax error at or near \"x\""), None);
    }
}
