//! Editing table rows in a table tab (MySQL, PostgreSQL, SQLite): metadata, SQL preview,
//! saving a batch of changes, and the hex of binary cells. SQL is built in [`crate::edit`].
//!
//! A save runs in the tab's own session, in one transaction: `BEGIN` when none is open,
//! else a savepoint inside the open one (manual commit after an earlier save). Every UPDATE
//! and DELETE must affect exactly one row; anything else, or any error, undoes the whole
//! batch (rollback / rollback to the savepoint) and names the change that failed. With
//! auto-commit the batch is then committed; with manual commit it waits in the transaction
//! like statements of a query tab. Saved rows are read back by key so defaults, triggers
//! and generated ids show what the database stored.

use std::sync::Arc;
use std::time::Instant;

use serde::{Deserialize, Serialize};
use tauri::State;

use super::query::{lost, read_session, with_tx};
use crate::drivers::{DbKind, RelationalConnection, TableRef, TxStatus};
use crate::edit::{self, CellValue, Change, EditValue, EditorKind, KeyKind, Op, Stmt, TableMeta};
use crate::error::{DbError, DbResult, ErrorKind};
use crate::state::{AppState, SessionInfo, TxInfo};
use crate::store::history::{now_ms, NewEntry};
use crate::transaction;
use crate::value::Cell;

/// Saved rows read back at most (a bigger batch keeps the values as typed).
const REREAD_MAX: usize = 500;
/// Bytes of a binary cell shown in the hex viewer.
const HEX_MAX: usize = 64 * 1024;
const SAVEPOINT: &str = "dbclient_edit";
const READ_SAVEPOINT: &str = "dbclient_read";

/// A change's index and the key of the row it made or changed.
type RowKeyOf = (usize, Vec<(String, Cell)>);

#[tauri::command]
pub async fn table_meta(
    state: State<'_, AppState>,
    session_id: String,
    table: TableRef,
) -> DbResult<TableMeta> {
    table_meta_in(&state, &session_id, &table).await
}

/// [`table_meta`] without Tauri (integration tests).
pub async fn table_meta_in(state: &AppState, session_id: &str, table: &TableRef) -> DbResult<TableMeta> {
    read_session(state, session_id, async |conn| conn.relational()?.table_meta(table).await).await
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PreviewStatement {
    /// The statement with its values written out.
    pub sql: String,
    pub op: Op,
    /// Index of the change it comes from.
    pub change: usize,
    /// Index of the table's group (query results save several tables at once).
    pub group: usize,
}

/// The changes to one table. Table tabs save one group, query results one per table.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SaveGroup {
    pub table: TableRef,
    /// Query results: the key columns the changes find rows by. The save stops when the
    /// table's key is no longer this (its structure changed since the query).
    #[serde(default)]
    pub key: Option<Vec<String>>,
    pub changes: Vec<Change>,
}

/// The statements a save would run, in order, with the values written out.
#[tauri::command]
pub async fn table_preview(
    state: State<'_, AppState>,
    session_id: String,
    table: TableRef,
    changes: Vec<Change>,
) -> DbResult<Vec<PreviewStatement>> {
    preview_in(&state, &session_id, &table, &changes).await
}

/// [`table_preview`] without Tauri (integration tests).
pub async fn preview_in(
    state: &AppState,
    session_id: &str,
    table: &TableRef,
    changes: &[Change],
) -> DbResult<Vec<PreviewStatement>> {
    let kind = kind_of(state, session_id).await?;
    let plan = read_session(state, session_id, async |conn| {
        let meta = conn.relational()?.table_meta(table).await?;
        edit::plan(kind, table, &meta, changes)
    })
    .await?;
    Ok(plan
        .statements
        .into_iter()
        .map(|s| PreviewStatement {
            sql: s.readable,
            op: s.op,
            change: s.change,
            group: 0,
        })
        .collect())
}

async fn kind_of(state: &AppState, session_id: &str) -> DbResult<DbKind> {
    Ok(state.session_entry(session_id).await?.1.kind)
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SavedRow {
    /// Index of the change (an update or an insert).
    pub change: usize,
    /// The row as stored now, in the order of the table's columns.
    pub row: Vec<Cell>,
    /// SQLite tables edited by rowid.
    pub row_id: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SaveOutcome {
    pub tx: TxInfo,
    /// Committed (auto-commit); otherwise the changes wait in the open transaction.
    pub committed: bool,
    /// Statements run (UPDATE / INSERT / DELETE).
    pub statements: usize,
    pub rows: Vec<SavedRow>,
    pub elapsed_ms: f64,
}

/// Saves `changes` to `table`. `manual_commit`: leave the transaction open instead of
/// committing. Errors carry `data: { tx, change, statement, conflict }`.
#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub async fn table_save(
    state: State<'_, AppState>,
    session_id: String,
    table: TableRef,
    changes: Vec<Change>,
    manual_commit: Option<bool>,
    database: Option<String>,
    backup: Option<crate::backup::before::Choice>,
    from: crate::place::Seen,
) -> DbResult<SaveOutcome> {
    state.session_at(&session_id, &from).await?;
    save_with(
        &state,
        &session_id,
        &table,
        &changes,
        manual_commit.unwrap_or(false),
        database,
        backup.unwrap_or_default(),
    )
    .await
}

/// One save, with what it needs to report and record.
struct Saver<'a> {
    state: &'a AppState,
    session_id: &'a str,
    info: Arc<SessionInfo>,
    rel: Arc<dyn RelationalConnection>,
    database: Option<String>,
    started_at: i64,
}

impl Saver<'_> {
    fn record(
        &self,
        statement: &str,
        elapsed_ms: f64,
        affected: Option<u64>,
        error: Option<String>,
    ) {
        self.state.history.record(NewEntry {
            conn_id: self.info.conn_id.clone(),
            conn_name: self.info.conn_name.clone(),
            kind: self.info.kind,
            database: self.database.clone(),
            statement: statement.to_owned(),
            executed_at: now_ms(),
            elapsed_ms,
            rows: None,
            has_more: false,
            affected,
            error,
        });
    }

    /// Runs transaction control; `record`: also into the history.
    async fn control(&self, sql: &str, record: bool) -> DbResult<()> {
        let t = Instant::now();
        let r = self.rel.execute(sql, 1).await.map(|_| ());
        if record {
            self.record(
                sql,
                ms(t),
                None,
                r.as_ref().err().map(|e| e.message.clone()),
            );
        }
        r
    }

    /// Opens the save's transaction or savepoint while "Stop" waits. "Stop" pressed already:
    /// nothing is opened, the save stops.
    async fn open(&self, sql: &str) -> DbResult<()> {
        let _hold = self.info.hold_stop().await;
        if self.info.stop_noted() {
            return Err(super::backup::stopped());
        }
        self.control(sql, false).await
    }

    /// Undoes the save: back to its savepoint and released (`nested`), or its transaction
    /// rolled back. The caller holds off "Stop" meanwhile. `record`: into the history too. Errs
    /// when the connection broke.
    async fn undo(&self, nested: bool, record: bool) -> DbResult<()> {
        let undo = if nested {
            vec![
                format!("ROLLBACK TO SAVEPOINT {SAVEPOINT}"),
                format!("RELEASE SAVEPOINT {SAVEPOINT}"),
            ]
        } else {
            vec!["ROLLBACK".to_owned()]
        };
        for sql in &undo {
            if let Err(u) = self.control(sql, record).await {
                if u.kind == ErrorKind::Connection {
                    return Err(u);
                }
            }
        }
        Ok(())
    }

    /// The error to return after a failure: the session is closed when the connection
    /// broke, the transaction state goes along.
    async fn fail(&self, e: DbError, was: TxStatus) -> DbError {
        let e = self.rel.gone().unwrap_or(e);
        let tx = if e.kind == ErrorKind::Connection {
            lost(self.state, self.session_id, &self.info, was).await
        } else {
            self.info
                .track_many(self.rel.tx_status(), self.started_at, 0)
        };
        with_tx(e, tx)
    }
}

fn ms(t: Instant) -> f64 {
    t.elapsed().as_secs_f64() * 1000.0
}

/// [`table_save`] without Tauri (integration tests).
pub async fn save_in(
    state: &AppState,
    session_id: &str,
    table: &TableRef,
    changes: &[Change],
    manual_commit: bool,
    database: Option<String>,
) -> DbResult<SaveOutcome> {
    save_with(state, session_id, table, changes, manual_commit, database, crate::backup::before::Choice::Skip).await
}

/// [`save_in`] with the backup of the changed rows first (1.12.0).
pub async fn save_with(
    state: &AppState,
    session_id: &str,
    table: &TableRef,
    changes: &[Change],
    manual_commit: bool,
    database: Option<String>,
    backup: crate::backup::before::Choice,
) -> DbResult<SaveOutcome> {
    let group = SaveGroup {
        table: table.clone(),
        key: None,
        changes: changes.to_vec(),
    };
    let out = save_groups_with(
        state,
        session_id,
        std::slice::from_ref(&group),
        manual_commit,
        database,
        backup,
    )
    .await?;
    Ok(SaveOutcome {
        tx: out.tx,
        committed: out.committed,
        statements: out.statements,
        rows: out.rows.into_iter().next().unwrap_or_default(),
        elapsed_ms: out.elapsed_ms,
    })
}

/// What a save of several tables did.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GroupsOutcome {
    pub tx: TxInfo,
    pub committed: bool,
    pub statements: usize,
    /// Rows read back, per group.
    pub rows: Vec<Vec<SavedRow>>,
    pub elapsed_ms: f64,
}

/// The structure of each group's table, read in the session (it sees the open transaction).
/// A query result's key must still be the one its changes use.
async fn group_metas(
    rel: &dyn RelationalConnection,
    groups: &[SaveGroup],
) -> DbResult<Vec<TableMeta>> {
    let mut out = Vec::with_capacity(groups.len());
    for g in groups {
        let meta = rel.table_meta(&g.table).await?;
        if let Some(expected) = &g.key {
            let now = meta.key.as_ref().map(|k| &k.columns);
            if now != Some(expected) || meta.read_only.is_some() {
                return Err(DbError::query(tr!(
                    COMMANDS_TABLE_NAME_S_STRUCTURE_CHANGED,
                    name = g.table.name
                ))
                .with_hint(trs!(COMMANDS_RUN_QUERY_AGAIN_THEN_EDIT)));
            }
        }
        out.push(meta);
    }
    Ok(out)
}

/// Saves several tables' changes in one transaction (query results edit more than one
/// table). Everything is undone when any statement fails or does not affect exactly one
/// row; errors carry `data: { tx, group, change, statement, conflict }`.
pub async fn save_groups_in(
    state: &AppState,
    session_id: &str,
    groups: &[SaveGroup],
    manual_commit: bool,
    database: Option<String>,
) -> DbResult<GroupsOutcome> {
    save_groups_with(state, session_id, groups, manual_commit, database, crate::backup::before::Choice::Skip).await
}

pub async fn save_groups_with(
    state: &AppState,
    session_id: &str,
    groups: &[SaveGroup],
    manual_commit: bool,
    database: Option<String>,
    backup: crate::backup::before::Choice,
) -> DbResult<GroupsOutcome> {
    let (conn, info) = state.session_entry(session_id).await?;
    let rel: Arc<dyn RelationalConnection> = conn.relational()?.clone();
    let kind = info.kind;
    // One request with transaction control at a time on the session (a plan or an estimate may
    // have been started beside the save): held to the end, the state read once it is held.
    let session = info.clone();
    let _turn = super::query::turn(&session, &rel).await?;
    // A "Stop" pressed too late for the last request: its cancel must not reach this one.
    info.stop_landed().await;
    info.take_stop();
    let started = Instant::now();
    let saver = Saver {
        state,
        session_id,
        database: database
            .filter(|d| !d.is_empty())
            .or_else(|| info.database.clone()),
        info,
        rel: rel.clone(),
        started_at: now_ms(),
    };
    let before = rel.tx_status();
    if before == TxStatus::Failed {
        return Err(with_tx(
            DbError::query(trs!(COMMANDS_STATEMENT_TRANSACTION_FAILED_SERVER_WONT))
                .with_hint(trs!(COMMANDS_ROLL_BACK_TRANSACTION_FIRST_THEN)),
            saver.info.info(before),
        ));
    }
    // Inside an open transaction (manual commit, saved before): a savepoint, so a failure
    // undoes this batch only. It comes first there: reading the tables' structure can fail or be
    // stopped too, and on PostgreSQL any error fails the whole transaction.
    let nested = before != TxStatus::Idle;
    if nested {
        if let Err(e) = saver.open(&format!("SAVEPOINT {SAVEPOINT}")).await {
            return Err(saver.fail(e, before).await);
        }
    }
    let metas = match group_metas(rel.as_ref(), groups).await {
        Ok(m) => m,
        Err(e) => {
            if nested {
                let _hold = saver.info.hold_stop().await;
                let _ = saver.undo(nested, false).await;
            }
            return Err(saver.fail(e, before).await);
        }
    };
    // Every group's statements, in order; a failure names the group and the change.
    let mut statements: Vec<(usize, Stmt)> = Vec::new();
    for (g, (group, meta)) in groups.iter().zip(&metas).enumerate() {
        let plan = match edit::plan(kind, &group.table, meta, &group.changes) {
            Ok(p) => p,
            Err(e) => {
                if nested {
                    let _hold = saver.info.hold_stop().await;
                    let _ = saver.undo(nested, false).await;
                }
                return Err(in_group(e, g));
            }
        };
        statements.extend(plan.statements.into_iter().map(|s| (g, s)));
    }
    if statements.is_empty() {
        if nested {
            let _hold = saver.info.hold_stop().await;
            if let Err(e) = saver.control(&format!("RELEASE SAVEPOINT {SAVEPOINT}"), false).await {
                return Err(saver.fail(e, TxStatus::Active).await);
            }
        }
        return Ok(GroupsOutcome {
            tx: saver.info.info(before),
            committed: false,
            statements: 0,
            rows: groups.iter().map(|_| Vec::new()).collect(),
            elapsed_ms: ms(started),
        });
    }
    if !nested {
        if let Err(e) = saver.open(transaction::begin_sql(kind)).await {
            return Err(saver.fail(e, before).await);
        }
    }
    // Noted for the outside-changes check, backed up or not.
    super::backup::own(state, &saver.info.conn_id, saver.database.as_deref(), Some(groups.iter().map(|g| g.table.name.clone()).collect()));
    // The rows about to be updated or deleted, backed up in this transaction (1.12.0).
    let mut made = super::backup::GridBackup::default();
    if backup != crate::backup::before::Choice::Skip {
        let wanted: Vec<_> = groups.iter().zip(&metas).collect();
        match Box::pin(super::backup::before_rows(state, &saver.info, &rel, saver.database.as_deref(), &wanted, backup)).await {
            Ok(b) => made = b,
            Err(e) => {
                let _hold = saver.info.hold_stop().await;
                let _ = saver.undo(nested, false).await;
                return Err(saver.fail(e, before).await);
            }
        }
    }

    let mut inserted: Vec<Vec<RowKeyOf>> = groups.iter().map(|_| Vec::new()).collect();
    let mut failure = None;
    for (g, stmt) in &statements {
        // "Stop" between two statements: the next one doesn't start.
        if saver.info.stop_noted() {
            failure = Some(super::backup::stopped());
            break;
        }
        let t = Instant::now();
        match rel.exec_params(&stmt.sql, stmt.params.clone()).await {
            Ok(res) => {
                let wrong = matches!(stmt.op, Op::Update | Op::Delete) && res.affected != 1;
                let conflict = wrong.then(|| in_group(conflict_error(stmt, res.affected), *g));
                saver.record(
                    &stmt.readable,
                    ms(t),
                    Some(res.affected),
                    conflict.as_ref().map(|e| e.message.clone()),
                );
                if let Some(e) = conflict {
                    failure = Some(e);
                    break;
                }
                if stmt.op == Op::Insert {
                    if let Some(key) =
                        inserted_key(kind, &metas[*g], &groups[*g].changes[stmt.change], &res)
                    {
                        inserted[*g].push((stmt.change, key));
                    }
                }
            }
            Err(e) => {
                saver.record(&stmt.readable, ms(t), None, Some(e.message.clone()));
                failure = Some(in_group(about_change(e, stmt, false), *g));
                break;
            }
        }
    }

    if failure.is_none() {
        let added = statements.iter().filter(|(_, s)| s.op == Op::Insert).count() as u64;
        failure = made.check(&rel, kind, added).await.err();
    }
    // The statements and the check are over. What DBCubby sends now (the rollback, or the
    // RELEASE, the COMMIT and the savepoint the rows are read back behind) a cancel must not
    // end: "Stop" waits until it is sent, and one on its way lands first. One pressed by now
    // counts: the save is undone.
    let hold = saver.info.hold_stop().await;
    if failure.is_none() && saver.info.stop_noted() {
        failure = Some(super::backup::stopped());
    }
    // Every statement said it worked, but the server says the transaction has failed
    // (PostgreSQL: something else ran on the session inside it and failed). A COMMIT now would
    // be turned into a rollback by the server, and a RELEASE would fail: the save is undone and
    // reported, never "saved".
    if failure.is_none() && rel.tx_status() == TxStatus::Failed {
        failure = Some(DbError::query(trs!(COMMANDS_TRANSACTION_FAILED_BEFORE_COMMIT)));
    }
    if let Some(e) = failure {
        if rel.gone().is_some() {
            // Never committed.
            made.undone(state, &saver.info.conn_id);
            return Err(saver.fail(e, TxStatus::Active).await);
        }
        if e.kind == ErrorKind::Connection {
            return Err(saver.fail(e, TxStatus::Active).await);
        }
        if saver.undo(nested, true).await.is_err() {
            return Err(saver.fail(e, TxStatus::Active).await);
        }
        made.undone(state, &saver.info.conn_id);
        return Err(saver.fail(e, before).await);
    }

    if nested {
        if let Err(e) = saver
            .control(&format!("RELEASE SAVEPOINT {SAVEPOINT}"), false)
            .await
        {
            return Err(saver.fail(e, TxStatus::Active).await);
        }
    }
    let commit = !manual_commit && !nested;
    if commit {
        if let Err(e) = saver.control("COMMIT", true).await {
            return Err(saver.fail(e, TxStatus::Active).await);
        }
    }

    // Read the rows back: after the commit, or inside the transaction (PostgreSQL: behind a
    // savepoint, so a failed read cannot abort the user's transaction). The reads themselves
    // can be stopped: fewer rows come back.
    let guard = kind == DbKind::Postgres && rel.tx_status() != TxStatus::Idle;
    let read = !(guard
        && saver
            .control(&format!("SAVEPOINT {READ_SAVEPOINT}"), false)
            .await
            .is_err());
    drop(hold);
    let mut rows: Vec<Vec<SavedRow>> = groups.iter().map(|_| Vec::new()).collect();
    if read {
        let mut ok = true;
        let mut budget = REREAD_MAX;
        for (g, (group, inserted)) in groups.iter().zip(inserted).enumerate() {
            if !ok || budget == 0 {
                break;
            }
            let targets = reread_targets(&metas[g], &group.changes, inserted);
            let (read, fine) =
                reread(rel.as_ref(), kind, &group.table, &metas[g], targets, budget).await;
            budget = budget.saturating_sub(read.len());
            rows[g] = read;
            ok = fine;
        }
        if guard {
            let end = if ok {
                "RELEASE SAVEPOINT"
            } else {
                "ROLLBACK TO SAVEPOINT"
            };
            let _hold = saver.info.hold_stop().await;
            let _ = saver
                .control(&format!("{end} {READ_SAVEPOINT}"), false)
                .await;
        }
    }

    let counted = if commit { 0 } else { statements.len() as u32 };
    let tx = saver
        .info
        .track_many(rel.tx_status(), saver.started_at, counted);
    Ok(GroupsOutcome {
        tx,
        committed: commit,
        statements: statements.len(),
        rows,
        elapsed_ms: ms(started),
    })
}

/// Names the group a failure belongs to (`data.group`).
fn in_group(mut e: DbError, group: usize) -> DbError {
    match e.data.as_deref_mut() {
        Some(serde_json::Value::Object(map)) => {
            map.insert("group".into(), serde_json::json!(group));
        }
        _ => e.data = Some(Box::new(serde_json::json!({ "group": group }))),
    }
    e
}

/// An UPDATE / DELETE that did not affect exactly one row.
fn conflict_error(stmt: &Stmt, affected: u64) -> DbError {
    let (message, hint) = match (stmt.op, affected) {
        (Op::Delete, 0) => (
            trs!(COMMANDS_ROW_DELETE_NO_LONGER_EXISTS).to_owned(),
            trs!(COMMANDS_RIGHT_CLICK_ROW_CHOOSE_REVERT_CHANGES),
        ),
        (_, 0) => (
            trs!(COMMANDS_ROW_WAS_CHANGED_DELETED_AFTER).to_owned(),
            trs!(COMMANDS_RIGHT_CLICK_ROW_CHOOSE_REVERT),
        ),
        (_, n) => (
            tr!(COMMANDS_STATEMENT_AFFECTED_N_ROWS_INSTEAD, n),
            trs!(COMMANDS_KEY_USED_LOCATE_ROWS_ISNT),
        ),
    };
    let e = DbError::query(message)
        .with_hint(hint)
        .with_code("EDIT_CONFLICT");
    about_change(e, stmt, true)
}

/// Puts the failing change on an error (`data.change`, `data.statement`).
fn about_change(e: DbError, stmt: &Stmt, conflict: bool) -> DbError {
    e.add_data(serde_json::json!({
        "change": stmt.change,
        "statement": stmt.readable,
        "conflict": conflict,
    }))
}

/// The key of a row just inserted: returned by the INSERT (PostgreSQL, SQLite), the values
/// given, or MySQL's LAST_INSERT_ID for an AUTO_INCREMENT key.
fn inserted_key(
    kind: DbKind,
    meta: &TableMeta,
    change: &Change,
    res: &crate::drivers::ParamResult,
) -> Option<Vec<(String, Cell)>> {
    let key = meta.key.as_ref()?;
    if kind != DbKind::Mysql {
        let row = res.rows.first()?;
        return Some(
            key.columns
                .iter()
                .cloned()
                .zip(row.iter().cloned())
                .collect(),
        );
    }
    let Change::Insert { set } = change else {
        return None;
    };
    key.columns
        .iter()
        .map(|name| {
            let given = set
                .iter()
                .find(|s| &s.column == name)
                .and_then(|s| match &s.value {
                    EditValue::Text(t) => Some(Cell::Text(t.clone())),
                    _ => None,
                });
            let auto = || {
                let col = meta.columns.iter().find(|c| &c.name == name)?;
                (col.auto && key.columns.len() == 1)
                    .then_some(res.last_insert_id)
                    .flatten()
                    .map(|id| Cell::Text(id.to_string()))
            };
            Some((name.clone(), given.or_else(auto)?))
        })
        .collect()
}

/// Rows to read back: updated rows by their (possibly edited) key, inserted rows by the key
/// they got.
fn reread_targets(
    meta: &TableMeta,
    changes: &[Change],
    inserted: Vec<(usize, Vec<(String, Cell)>)>,
) -> Vec<(usize, Vec<(String, Cell)>)> {
    let Some(key) = &meta.key else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for (i, c) in changes.iter().enumerate() {
        let Change::Update {
            key: cells, set, ..
        } = c
        else {
            continue;
        };
        let mut now: Vec<(String, Cell)> = cells
            .iter()
            .map(|CellValue { column, value }| (column.clone(), value.clone()))
            .collect();
        let mut known = true;
        if key.kind != KeyKind::Rowid {
            for s in set.iter().filter(|s| key.columns.contains(&s.column)) {
                match &s.value {
                    EditValue::Text(t) => {
                        if let Some(slot) = now.iter_mut().find(|(n, _)| n == &s.column) {
                            slot.1 = Cell::Text(t.clone());
                        }
                    }
                    _ => known = false,
                }
            }
        }
        if known {
            out.push((i, now));
        }
    }
    out.extend(inserted);
    out.sort_by_key(|(i, _)| *i);
    out
}

/// Reads up to `max` rows back by key. `false` when a read failed (the rest are skipped).
async fn reread(
    rel: &dyn RelationalConnection,
    kind: DbKind,
    table: &TableRef,
    meta: &TableMeta,
    targets: Vec<(usize, Vec<(String, Cell)>)>,
    max: usize,
) -> (Vec<SavedRow>, bool) {
    let rowid = meta.key.as_ref().is_some_and(|k| k.kind == KeyKind::Rowid);
    let mut out = Vec::new();
    for (change, cells) in targets.into_iter().take(max) {
        let Some(key) = edit::key_params(kind, meta, &cells) else {
            continue;
        };
        let (sql, params) = edit::select_row(kind, table, meta, &key);
        let res = match rel.exec_params(&sql, params).await {
            Ok(r) => r,
            Err(_) => return (out, false),
        };
        let Some(mut row) = res.rows.into_iter().next() else {
            continue;
        };
        let row_id = rowid.then(|| match row.remove(0) {
            Cell::Text(t) => t,
            _ => String::new(),
        });
        if kind == DbKind::Postgres {
            // bytea arrives as `\x…` text.
            for (cell, col) in row.iter_mut().zip(&meta.columns) {
                if let (Cell::Text(t), EditorKind::Binary) = (&*cell, col.editor) {
                    *cell = Cell::blob_from_hex(t);
                }
            }
        }
        out.push(SavedRow {
            change,
            row,
            row_id,
        });
    }
    (out, true)
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CellHex {
    /// NULL cell.
    pub null: bool,
    /// Length in bytes.
    pub len: u64,
    /// Lower-case hex of the first bytes (at most 64 KiB).
    pub hex: String,
}

/// Length and hex of one binary cell (the grid only has the first 32 bytes).
#[tauri::command]
pub async fn table_cell_hex(
    state: State<'_, AppState>,
    session_id: String,
    table: TableRef,
    key: Vec<CellValue>,
    column: String,
) -> DbResult<CellHex> {
    cell_hex_in(&state, &session_id, &table, key, &column).await
}

/// [`table_cell_hex`] without Tauri (integration tests).
pub async fn cell_hex_in(
    state: &AppState,
    session_id: &str,
    table: &TableRef,
    key: Vec<CellValue>,
    column: &str,
) -> DbResult<CellHex> {
    let kind = kind_of(state, session_id).await?;
    read_session(state, session_id, async |conn| {
        let rel = conn.relational()?;
        let meta = rel.table_meta(table).await?;
        hex_of(rel.as_ref(), kind, table, &meta, key, column).await
    })
    .await
}

/// The hex of one binary cell, found by key.
pub(crate) async fn hex_of(
    rel: &dyn RelationalConnection,
    kind: DbKind,
    table: &TableRef,
    meta: &TableMeta,
    key: Vec<CellValue>,
    column: &str,
) -> DbResult<CellHex> {
    {
        let cells: Vec<(String, Cell)> = key.into_iter().map(|c| (c.column, c.value)).collect();
        let key = edit::key_params(kind, meta, &cells)
            .ok_or_else(|| DbError::config(trs!(COMMANDS_CANT_LOCATE_ROW)))?;
        let (sql, params) = edit::select_hex(kind, table, meta, column, &key, HEX_MAX);
        let res = rel.exec_params(&sql, params).await?;
        let row = res.rows.into_iter().next().ok_or_else(|| {
            DbError::query(trs!(COMMANDS_ROW_NO_LONGER_EXISTS)).with_hint(trs!(COMMANDS_REFRESH))
        })?;
        let text = |i: usize| match row.get(i) {
            Some(Cell::Text(t)) => Some(t.clone()),
            _ => None,
        };
        Ok(match (text(0), text(1)) {
            (Some(len), hex) => CellHex {
                null: false,
                len: len.trim().parse().unwrap_or(0),
                hex: hex.unwrap_or_default().to_ascii_lowercase(),
            },
            _ => CellHex {
                null: true,
                len: 0,
                hex: String::new(),
            },
        })
    }
}
