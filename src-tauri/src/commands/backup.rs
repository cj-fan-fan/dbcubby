//! Safety net (1.12.0) commands: plans for the confirmations, backups before changes run by
//! other commands, the backups list, restore, settings, export.

use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use tauri::State;

use crate::backup::before::{self, Choice, Mode, Plan};
use crate::backup::capture::Tbl;
use crate::backup::check::{self, Expect};
use crate::backup::model::{ChangeOutcome, Entry, Op, Source};
use crate::drivers::{DbKind, RelationalConnection, TxStatus};
use crate::error::DbResult;
use crate::state::{AppState, By, SavedPair, SessionInfo};

/// After a statement that was backed up: ends the transaction the backup opened (unless it
/// is the user's, in manual-commit mode), and on PostgreSQL checks that every table the
/// statement changed is in the backup.
pub struct Guard {
    /// The backup opened the transaction (rows mode on an idle session).
    pub own_tx: bool,
    /// That transaction is the user's (manual-commit mode): left open for them to commit or
    /// roll back.
    keep_open: bool,
    pub entry: Option<Entry>,
    kind: DbKind,
    conn_id: String,
    net: Net,
    /// Counts of rows updated / deleted per table in the transaction before the statement.
    base: Vec<(String, String, i64)>,
    /// Keep the backup when the statement fails in a transaction opened for it: a MySQL
    /// script with statements that commit on their own may have changed things before the
    /// failure.
    keep_on_error: bool,
    /// Tables backed up earlier (a SQL file run's backup) or left out on purpose: the check
    /// after the statement counts them as covered. `(schema, name)`.
    cover: Vec<(Option<String>, String)>,
    /// Rows mode: what the backup has, and the plan to ask with when the change turns out
    /// to be more.
    expect: Option<(Expect, Box<Plan>)>,
    /// SQLite: `total_changes()` before the statement.
    changes_before: Option<u64>,
    /// [`PLAN_SAVEPOINT`] is open: gone back to when the statement doesn't run, released when it
    /// has.
    outer: bool,
    /// MariaDB `CREATE OR REPLACE TABLE`: the old tables, in a backup kept when the statement
    /// fails (the old table may be gone by then), which the error then says.
    replaced: Vec<String>,
}

/// How the statement is wrapped for the check after it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Net {
    Off,
    /// We opened a transaction around the statement (autocommit session).
    Begun,
    /// The backup's own transaction (rows mode, autocommit session).
    InGuard,
    /// Inside the user's transaction: a savepoint, so only this statement goes back.
    Savepoint,
}

const NET_SAVEPOINT: &str = "dbc_backup_check";

/// Rows updated or deleted in the current transaction, per table (PostgreSQL). Counts are
/// kept per backend and visible to the transaction at once.
async fn xact_counts(rel: &Arc<dyn RelationalConnection>) -> DbResult<Vec<(String, String, i64)>> {
    let rows = crate::transfer::dump::query(
        &**rel,
        "SELECT schemaname, relname, n_tup_upd + n_tup_del FROM pg_stat_xact_user_tables \
         WHERE n_tup_upd + n_tup_del > 0 AND schemaname NOT LIKE 'pg\\_temp%'",
    )
    .await?;
    use crate::transfer::dump::get;
    Ok(rows.iter().map(|r| (get(r, 0), get(r, 1), get(r, 2).parse().unwrap_or(0))).collect())
}

/// Statements the check can wrap in a transaction: by statement kind, see
/// [`crate::transaction::wraps_in_transaction`].
fn net_allowed(kind: DbKind, sql: &str) -> bool {
    crate::transaction::wraps_in_transaction(kind, sql)
}

impl Guard {
    fn new(own_tx: bool, keep_open: bool, entry: Option<Entry>, kind: DbKind, conn_id: String) -> Self {
        Guard { own_tx, keep_open, entry, kind, conn_id, net: Net::Off, keep_on_error: false, base: Vec::new(), cover: Vec::new(), expect: None, changes_before: None, outer: false, replaced: Vec::new() }
    }

    /// No backup of its own: only the check after the statement, against tables covered
    /// elsewhere.
    fn covering(kind: DbKind, conn_id: String, cover: Vec<(Option<String>, String)>) -> Self {
        Guard { cover, ..Guard::new(false, false, None, kind, conn_id) }
    }

    /// The transaction the statement runs in was opened for it here (a script that is one
    /// transaction): committed after the check, rolled back on failure.
    pub fn adopt_tx(&mut self, commits_midway: bool) {
        self.own_tx = true;
        self.keep_open = false;
        self.keep_on_error = commits_midway;
    }

    /// The backup's id, if one was made.
    pub fn entry_id(&self) -> Option<String> {
        self.entry.as_ref().map(|e| e.id.clone())
    }

    /// Right before the statement runs: wraps it so the change can be undone when the check
    /// after it finds more changed than the backup has. PostgreSQL: the tables it really
    /// changes; every rows backup: the number of rows. An error: the statement must not run
    /// ([`Guard::abandon`]).
    pub async fn arm(&mut self, rel: &Arc<dyn RelationalConnection>, sql: &str) -> DbResult<()> {
        let pg = self.kind == DbKind::Postgres;
        let has_data = self.entry.as_ref().is_some_and(|e| e.tables.iter().any(|t| !t.structure_only)) || !self.cover.is_empty();
        if self.expect.is_none() && (!has_data || !net_allowed(self.kind, sql)) {
            return Ok(());
        }
        let net = match rel.tx_status() {
            TxStatus::Idle => Net::Begun,
            TxStatus::Active if self.own_tx && !self.keep_open => Net::InGuard,
            TxStatus::Active => Net::Savepoint,
            TxStatus::Failed => return Ok(()),
        };
        let opened = match net {
            Net::Begun => rel.execute("BEGIN", 0).await.map(|_| ()),
            Net::Savepoint => rel.execute(&format!("SAVEPOINT {NET_SAVEPOINT}"), 0).await.map(|_| ()),
            _ => Ok(()),
        };
        if let Err(e) = opened {
            // Without it a rows backup can't be checked; whole tables go on as before.
            return if self.expect.is_some() || check::was_stopped(&e) { Err(stop_or(e)) } else { Ok(()) };
        }
        self.net = net;
        let counts = if pg { xact_counts(rel).await } else { Ok(Vec::new()) };
        match counts {
            Ok(base) => self.base = base,
            Err(e) if self.expect.is_some() || check::was_stopped(&e) => return Err(stop_or(e)),
            Err(_) => {
                // Can't read the counts: no check, and back to how it was.
                match net {
                    Net::Begun => {
                        let _ = rel.execute("ROLLBACK", 0).await;
                    }
                    Net::Savepoint => back_to_savepoint(rel).await,
                    _ => {}
                }
                self.net = Net::Off;
            }
        }
        if self.expect.is_some() {
            self.changes_before = check::total_changes(&**rel, self.kind).await.map_err(stop_or)?;
        }
        Ok(())
    }

    /// The statement doesn't run after all: back to how it was before the backup.
    pub async fn abandon(mut self, state: &AppState, rel: &Arc<dyn RelationalConnection>) {
        self.undo(rel).await;
        self.forget(state);
        // Opened for the statement, which never went out: nothing of the user's is in it, also
        // in manual-commit mode (a transaction they had open before isn't ours).
        if self.own_tx && rel.tx_status() != TxStatus::Idle {
            let _ = rel.execute("ROLLBACK", 0).await;
        } else if self.outer {
            back_to(rel, PLAN_SAVEPOINT).await;
        }
        self.net = Net::Off;
    }

    /// Undoes what ran since [`Guard::arm`].
    async fn undo(&self, rel: &Arc<dyn RelationalConnection>) {
        match self.net {
            Net::Savepoint => back_to_savepoint(rel).await,
            Net::Begun | Net::InGuard => {
                let _ = rel.execute("ROLLBACK", 0).await;
            }
            Net::Off => {}
        }
    }

    /// Tables the statement changed rows of that the backup doesn't have.
    async fn uncovered(&self, rel: &Arc<dyn RelationalConnection>) -> DbResult<Vec<String>> {
        if self.kind != DbKind::Postgres {
            return Ok(Vec::new());
        }
        let now = xact_counts(rel).await?;
        let in_entry = |sc: &str, name: &str| {
            self.entry.as_ref().is_some_and(|e| e.tables.iter().any(|t| !t.structure_only && t.name == name && t.schema.as_deref().is_none_or(|s| s == sc)))
        };
        let in_cover = |sc: &str, name: &str| self.cover.iter().any(|(s, n)| n == name && s.as_deref().is_none_or(|s| s == sc));
        Ok(now
            .into_iter()
            .filter(|(sc, name, n)| {
                let before = self.base.iter().find(|(s2, n2, _)| s2 == sc && n2 == name).map(|x| x.2).unwrap_or(0);
                *n > before && !in_entry(sc, name) && !in_cover(sc, name)
            })
            .map(|(sc, name, _)| format!("{sc}.{name}"))
            .collect())
    }

    /// What the statement changed is in the backup; else the error to return, after undoing
    /// it. Not being able to tell counts as "not in it" (the transaction may have failed:
    /// a COMMIT then says yes and changes nothing).
    async fn check(&self, rel: &Arc<dyn RelationalConnection>, affected: Option<u64>) -> DbResult<()> {
        let missing = self.uncovered(rel).await.map_err(stop_or)?;
        if !missing.is_empty() {
            return Err(not_covered(&missing));
        }
        if let Some((expect, plan)) = &self.expect {
            let tables: Vec<String> = plan.resolved.iter().map(|(t, _)| t.name.clone()).collect();
            let more = check::unexpected(&**rel, self.kind, *expect, affected, self.changes_before, &tables).await.map_err(stop_or)?;
            if let Some(n) = more {
                return Err(before::more_rows(plan, expect.named, n));
            }
        }
        Ok(())
    }

    pub async fn finish(
        mut self,
        state: &AppState,
        rel: &Arc<dyn RelationalConnection>,
        result: DbResult<Vec<crate::value::QueryResult>>,
    ) -> DbResult<Vec<crate::value::QueryResult>> {
        let outer = self.outer;
        let replaced = std::mem::take(&mut self.replaced);
        let r = self.finish_inner(state, rel, result).await;
        // (Fails when the statement failed: the transaction is the user's to roll back.)
        if outer && rel.tx_status() == TxStatus::Active {
            let _ = rel.execute(&format!("RELEASE SAVEPOINT {PLAN_SAVEPOINT}"), 0).await;
        }
        r.map_err(|e| replaced_failed(e, &replaced))
    }

    async fn finish_inner(
        self,
        state: &AppState,
        rel: &Arc<dyn RelationalConnection>,
        result: DbResult<Vec<crate::value::QueryResult>>,
    ) -> DbResult<Vec<crate::value::QueryResult>> {
        if let (true, Ok(results)) = (self.net != Net::Off, &result) {
            let affected = results.iter().filter_map(|r| r.rows_affected).reduce(|a, b| a + b);
            if let Err(e) = self.check(rel, affected).await {
                self.undo(rel).await;
                self.undone(state);
                return Err(e);
            }
        }
        match self.net {
            Net::Savepoint if result.is_ok() => {
                let _ = rel.execute(&format!("RELEASE SAVEPOINT {NET_SAVEPOINT}"), 0).await;
            }
            Net::Begun => return self.end(state, rel, result).await,
            _ => {}
        }
        if !self.own_tx || self.keep_open {
            // The user's transaction (or none): theirs to end. A statement that failed
            // changed nothing, its backup goes.
            if result.is_err() && self.own_tx {
                self.undone(state);
            }
            return result;
        }
        self.end(state, rel, result).await
    }

    /// Commits (the statement worked) or rolls back the transaction opened for it.
    async fn end(
        self,
        state: &AppState,
        rel: &Arc<dyn RelationalConnection>,
        result: DbResult<Vec<crate::value::QueryResult>>,
    ) -> DbResult<Vec<crate::value::QueryResult>> {
        // A MySQL script with DDL in the middle: what ran before the failure is in. Said after
        // the server's message.
        let midway = self.keep_on_error;
        let note = move |e: crate::error::DbError| if midway { e.with_hint(trs!(BACKUP_MYSQL_DDL_COMMITTED)) } else { e };
        match result {
            // The statement said it worked, but the server says the transaction has failed
            // (PostgreSQL: something else on the session failed inside it). A COMMIT would only
            // roll it back: undone and reported, never "ran".
            Ok(_) if rel.tx_status() == TxStatus::Failed => {
                let _ = rel.execute("ROLLBACK", 0).await;
                if !self.keep_on_error {
                    self.undone(state);
                }
                Err(note(crate::error::DbError::query(trs!(COMMANDS_TRANSACTION_FAILED_BEFORE_COMMIT))))
            }
            Ok(r) => match rel.execute("COMMIT", 0).await.map_err(note) {
                Ok(_) => Ok(r),
                Err(e) => {
                    let _ = rel.execute("ROLLBACK", 0).await;
                    // The server may have committed before the connection broke: the backup
                    // may be the only copy, so it stays, marked "not sure it ran".
                    if let Some(entry) = &self.entry {
                        let _ = state.backups.store.set_outcome(&self.conn_id, std::slice::from_ref(&entry.id), Some(ChangeOutcome::Uncertain));
                    }
                    Err(e)
                }
            },
            Err(e) => {
                let _ = rel.execute("ROLLBACK", 0).await;
                // Nothing changed: the backup of rows that stayed as they were goes.
                if !self.keep_on_error {
                    self.undone(state);
                }
                Err(note(e))
            }
        }
    }

    /// The statement ran and was undone (as far as its tables can be).
    fn undone(&self, state: &AppState) {
        if let Some(e) = &self.entry {
            let _ = state.backups.store.rolled_back(&self.conn_id, std::slice::from_ref(&e.id), false);
        }
    }

    /// It didn't run.
    fn forget(&self, state: &AppState) {
        if let Some(e) = &self.entry {
            state.backups.store.drop_unused(&self.conn_id, std::slice::from_ref(&e.id));
        }
    }
}

/// MariaDB `CREATE OR REPLACE TABLE` failed: it drops the old table before making the new one,
/// so the old one may be gone (a duplicate column, a duplicate key or a subquery of several
/// rows in its `AS SELECT` fail after that). Said with the error, the backup made before kept.
/// A syntax error (1064) ran nothing.
fn replaced_failed(e: crate::error::DbError, replaced: &[String]) -> crate::error::DbError {
    if replaced.is_empty() || e.hint.is_some() || crate::drivers::mysql::error_number(&e) == Some(1064) {
        return e;
    }
    let table = replaced.join(trs!(BACKUP_CLAUSE_SEP));
    e.with_hint(tr!(BACKUP_REPLACED_FAILED, table = table.as_str()))
}

async fn back_to_savepoint(rel: &Arc<dyn RelationalConnection>) {
    back_to(rel, NET_SAVEPOINT).await;
}

async fn back_to(rel: &Arc<dyn RelationalConnection>, name: &str) {
    let _ = rel.execute(&format!("ROLLBACK TO SAVEPOINT {name}"), 0).await;
    let _ = rel.execute(&format!("RELEASE SAVEPOINT {name}"), 0).await;
}

/// PostgreSQL, inside the user's transaction: around the planning, the backup and the check's
/// set-up, so that a "Stop" cancelling one of their queries doesn't end the transaction.
const PLAN_SAVEPOINT: &str = "dbc_backup_plan";

/// "Stop" said plainly; any other error as it is.
fn stop_or(e: crate::error::DbError) -> crate::error::DbError {
    if check::was_stopped(&e) { stopped() } else { e }
}

/// A change undone because it touched tables the backup doesn't have: the user can back them
/// up too and run it again.
pub fn not_covered(tables: &[String]) -> crate::error::DbError {
    let sep = trs!(BACKUP_CLAUSE_SEP);
    let mut e = crate::error::DbError::query(tr!(BACKUP_NOT_COVERED, tables = tables.join(sep))).with_code("BACKUP_NOT_COVERED");
    e.data = Some(Box::new(serde_json::json!({ "tables": tables })));
    e
}

/// Marks the backups made inside a transaction that just ended: rolled back, or (committed)
/// no longer pending. Also when the tab is closed or the connection is dropped with the
/// transaction open (the server rolls it back).
pub fn tx_ended(state: &AppState, info: &SessionInfo, rolled_back: bool) {
    let ids = info.take_backups();
    if ids.is_empty() {
        return;
    }
    let _ = match rolled_back {
        true => state.backups.store.rolled_back(&info.conn_id, &ids, true),
        false => state.backups.store.set_outcome(&info.conn_id, &ids, None),
    };
}

/// The connection broke while `sql` ran in the user's transaction: what may be in all the same
/// isn't said to be rolled back. `own`: the backup made for it. (The user's own COMMIT: as any
/// other end of the transaction.)
pub fn tx_broke(state: &AppState, info: &SessionInfo, sql: &str, own: Option<String>) {
    use crate::transaction as tx;
    let ids = info.take_backups();
    let all = tx::commits_midway(info.kind, sql) && !tx::is_transaction_control(info.kind, sql);
    let (unsure, rest): (Vec<_>, Vec<_>) = ids.into_iter().partition(|id| all || (own.as_ref() == Some(id) && !tx::changes_rows_only(info.kind, sql)));
    let _ = state.backups.store.set_outcome(&info.conn_id, &unsure, Some(ChangeOutcome::Uncertain));
    rest.into_iter().for_each(|id| info.add_backup(id));
}

/// A backup made before a change inside a transaction that stays open (manual commit).
pub fn tx_backup(state: &AppState, info: &SessionInfo, id: String) {
    let _ = state.backups.store.set_outcome(&info.conn_id, std::slice::from_ref(&id), Some(ChangeOutcome::Pending));
    info.add_backup(id);
}

/// What a failed snapshot leaves in `policy.json`: the error's code (or its kind), never the
/// message (table names, server text).
pub fn error_code(e: &crate::error::DbError) -> String {
    e.code.clone().unwrap_or_else(|| format!("{:?}", e.kind).to_ascii_uppercase())
}

pub fn begin_sql(kind: DbKind) -> &'static str {
    match kind {
        DbKind::Mysql => "START TRANSACTION",
        DbKind::Sqlite => "BEGIN IMMEDIATE",
        _ => "BEGIN",
    }
}

fn limit_bytes(state: &AppState) -> u64 {
    state.settings.get().backup.max_before_mb as u64 * 1024 * 1024
}

pub fn shorten(kind: DbKind, sql: &str) -> String {
    // Read before the lines are joined (a `--` comment ends at its line): a statement that may
    // hold a password isn't kept at all (1.17.0).
    let kept = crate::store::secret::kept(kind, sql);
    let flat: String = kept.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() > 300 {
        format!("{}…", flat.chars().take(300).collect::<String>())
    } else {
        flat
    }
}

/// A script of the query editor that is one transaction (`BEGIN; …; COMMIT;`): the
/// statements between, which the editor runs in a transaction of its own after the
/// backup, checks, then commits. Only on a session with no transaction open: inside the
/// user's transaction (manual commit) the script's `BEGIN` / `COMMIT` would end theirs, so it
/// stays "can't tell" and is asked about.
pub fn one_transaction(kind: DbKind, rel: &Arc<dyn RelationalConnection>, sql: &str) -> Option<String> {
    if rel.tx_status() != TxStatus::Idle {
        return None;
    }
    crate::transaction::single_transaction_body(kind, sql)
}

/// The backup before a statement of the query editor (and of the agent, after approval).
/// `Ok(None)`: nothing to back up, or the user chose to go on without one.
///
/// "Stop" pressed meanwhile just stops: the statement doesn't run and nothing is asked
/// (1.15.0). A PostgreSQL transaction that failed on the way says so (`data.txAborted`): it has
/// to be rolled back first, running again can't work.
#[allow(clippy::too_many_arguments)]
pub async fn before_statement(
    state: &AppState,
    info: &SessionInfo,
    rel: &Arc<dyn RelationalConnection>,
    database: Option<&str>,
    sql: &str,
    bound: bool,
    choice: Choice,
    keep_open: bool,
    cover: &[String],
) -> DbResult<Option<Guard>> {
    // A "Stop" pressed too late for the last request: its cancel must not reach this one.
    info.stop_landed().await;
    info.take_stop();
    let was = rel.tx_status();
    // Whether there is anything to plan (on PostgreSQL from the statement's text alone): a SELECT
    // or a COMMIT costs no round trip more than it did.
    let scope = until_stopped(info, rel, to_plan(info.kind, rel, sql)).await;
    // Nor one that won't be backed up (skipped, or backups off: third Windows recheck), unless
    // its functions are looked up in the catalog first.
    let backed_up = choice != Choice::Skip && state.backups.policy.get(&info.conn_id).before_change;
    let outer = matches!(&scope, Ok(Some(s)) if backed_up || !s.calls.is_empty())
        && info.kind == DbKind::Postgres
        && was == TxStatus::Active
        && rel.execute(&format!("SAVEPOINT {PLAN_SAVEPOINT}"), 0).await.is_ok();
    let r = match scope {
        Ok(Some(scope)) => until_stopped(info, rel, before_statement_inner(state, info, rel, database, sql, scope, bound, choice, keep_open, cover)).await,
        Ok(None) => Ok(None),
        Err(e) => Err(e),
    };
    let (stop, gone) = (info.take_stop(), rel.gone());
    if stop || gone.is_some() {
        let _hold = info.hold_stop().await;
        if let Ok(Some(guard)) = r {
            guard.abandon(state, rel).await;
        }
        if outer && gone.is_none() {
            back_to(rel, PLAN_SAVEPOINT).await;
        }
        // No transaction before and the statement didn't run: one still open is DBCubby's own (a
        // count's or a backup's), whose ROLLBACK the cancel ended too. Nothing cancels it now.
        if was == TxStatus::Idle && gone.is_none() && rel.tx_status() != TxStatus::Idle {
            let _ = rel.execute("ROLLBACK", 0).await;
        }
        return Err(gone.unwrap_or_else(stopped));
    }
    let r = match r {
        Ok(Some(mut g)) if outer => {
            g.outer = true;
            Ok(Some(g))
        }
        r => {
            // Nothing to back up: as it was. Failed: the transaction too, as before (it says so).
            if outer && rel.tx_status() == TxStatus::Active {
                let _hold = info.hold_stop().await;
                let _ = rel.execute(&format!("RELEASE SAVEPOINT {PLAN_SAVEPOINT}"), 0).await;
            }
            r
        }
    };
    r.map_err(|e| if was == TxStatus::Active && rel.tx_status() == TxStatus::Failed { tx_aborted(e) } else { e })
}

/// Runs the planning and the backup. They go on past a query that failed (a size it can't have,
/// a key it can't read), so one cancelled query isn't enough: after "Stop" whatever runs next
/// is cancelled too, until they give up.
pub async fn until_stopped<T>(info: &SessionInfo, rel: &Arc<dyn RelationalConnection>, work: impl std::future::Future<Output = T>) -> T {
    let mut work = Box::pin(work);
    loop {
        tokio::select! {
            r = &mut work => return r,
            _ = tokio::time::sleep(std::time::Duration::from_millis(150)) => {
                if info.stop_noted() {
                    let _ = rel.cancel().await;
                }
            }
        }
    }
}

/// The user pressed "Stop" before the statement ran.
pub fn stopped() -> crate::error::DbError {
    crate::error::DbError::query(trs!(BACKUP_STOPPED)).with_code("CANCELLED")
}

/// Marks a backup question whose transaction failed on the way: only a rollback helps.
fn tx_aborted(mut e: crate::error::DbError) -> crate::error::DbError {
    if matches!(e.code.as_deref(), Some("BACKUP_DECISION" | "BACKUP_FAILED")) {
        if let Some(serde_json::Value::Object(m)) = e.data.as_deref_mut() {
            m.insert("txAborted".into(), true.into());
        }
    }
    e
}

/// What the statement may change, when there may be something to back up; `None`: nothing.
async fn to_plan(kind: DbKind, rel: &Arc<dyn RelationalConnection>, sql: &str) -> DbResult<Option<crate::backup::scope::Scope>> {
    if !matches!(kind, DbKind::Postgres | DbKind::Mysql | DbKind::Sqlite) {
        return Ok(None);
    }
    let scope = before::scope_of(kind, &**rel, sql).await?;
    Ok((!scope.harmless() || !scope.calls.is_empty()).then_some(scope))
}

#[allow(clippy::too_many_arguments)]
async fn before_statement_inner(
    state: &AppState,
    info: &SessionInfo,
    rel: &Arc<dyn RelationalConnection>,
    database: Option<&str>,
    sql: &str,
    scope: crate::backup::scope::Scope,
    bound: bool,
    choice: Choice,
    keep_open: bool,
    cover: &[String],
) -> DbResult<Option<Guard>> {
    if !own_statement(state, &info.conn_id, info.kind, &**rel, database, &scope).await {
        return Ok(None);
    }
    if choice == Choice::Skip {
        return Ok(None);
    }
    // A failed PostgreSQL transaction runs nothing: the statement fails on its own.
    if rel.tx_status() == TxStatus::Failed {
        return Ok(None);
    }
    let cfg = state.still(&info.cfg).await?;
    let b = state.backups.clone();
    let plan = before::plan_scoped(&b, &cfg, &**rel, database, scope.clone(), bound, limit_bytes(state), false).await?;
    let plan = before::with_extra(plan, database, cover);
    Box::pin(run_plan(state, By::Open(&cfg), rel, database, plan, choice, Source::BeforeChange {
        op: scope.op.unwrap_or(Op::Query),
        targets: scope.targets.iter().map(|t| t.name.clone()).collect(),
        statement: Some(shorten(info.kind, sql)),
        client: None,
        task: None,
    }, keep_open))
    .await
}

/// "Run SQL File" and scheduled SQL scripts: the backup before changes, once per table per
/// run. The first statement that changes a table backs the whole table up
/// first (within the size limit), into the run's one backup ("Before running x.sql", the
/// tables listed); later statements on it need nothing more. A table over the limit is asked
/// about once: its statements then back up the rows they change, or it isn't backed up, or
/// the run stops. Statements whose tables can't be told are handled one by one as before.
/// On PostgreSQL every statement is still checked against what is covered.
pub struct FileHook<'s> {
    pub state: &'s AppState,
    /// What `rel` was opened with; the backups' connections are too.
    pub pair: SavedPair,
    pub rel: Arc<dyn RelationalConnection>,
    pub database: Option<String>,
    pub choice: Choice,
    /// The file's name (the backup's label).
    pub file: String,
    /// Where to ask about a table over the limit and to show "backing up …". `ask` false
    /// (scheduled runs): nobody to ask; `require` decides.
    pub job: Option<Arc<crate::transfer::job::Job>>,
    pub ask: bool,
    /// Without anyone to ask: a statement that can't be backed up doesn't run (else it runs
    /// and the summary says it wasn't backed up).
    pub require: bool,
    /// The scheduled task running the script (its backups are kept by count).
    pub task: Option<String>,
    run: std::sync::Mutex<FileRun>,
    /// The next statement runs without a backup: the user said so when asked.
    bypass: std::sync::atomic::AtomicBool,
    /// The open question is about objects a backup can't hold, lost with a dropped database
    /// (MariaDB's system-versioned tables and sequences).
    lost_asked: std::sync::atomic::AtomicBool,
    /// Asked so, the user chose to run it: the rest is backed up as usual.
    lost_ok: std::sync::atomic::AtomicBool,
    /// MariaDB: asked once per run whether the session really reads what it prepares.
    control: before::Control,
}

#[derive(Default)]
struct FileRun {
    /// The run's backup so far.
    entry: Option<Entry>,
    /// Tables in it.
    covered: Vec<Tbl>,
    /// Over the limit, user chose: rows of each statement.
    rows: Vec<Tbl>,
    /// Over the limit, user chose (or the task allows): no backup.
    unbacked: Vec<Tbl>,
    /// The backup of these failed and the run went on (a scheduled run that allows it): each
    /// with its reason for the record.
    failed: Vec<(Tbl, String)>,
    /// The answer for tables over the limit, once given.
    big: Option<crate::transfer::job::Decision>,
    /// Backups of single statements' rows kept as entries of their own (couldn't be merged).
    row_backups: u32,
    /// Rows backups of single statements waiting for their statement to end, then merged into
    /// the run's backup.
    row_parts: Vec<String>,
    /// Tables with rows merged into the run's backup.
    row_tables: Vec<Tbl>,
    /// Statements run without a backup: (statement number, reason).
    skipped: Vec<(u64, String)>,
    /// Statements not run because they couldn't be backed up (task setting): (number, reason).
    refused: Vec<(u64, String)>,
    /// Statements that dropped what a backup can't hold, run with the rest backed up:
    /// (number, what).
    lost: Vec<(u64, String)>,
    /// The tables a statement of this shape (operation, tables named) came to, planned once:
    /// later statements of the same shape on tables already covered skip the catalog
    /// queries. Cleared by any statement that may change structure.
    plans: std::collections::HashMap<String, Vec<(Tbl, bool)>>,
}

/// 「系统版本表 a、序列 s」: what a dropped database loses that no backup holds.
fn lost_text(list: &[crate::backup::format::NotBackedUp]) -> String {
    let of = |what: &str| list.iter().filter(|n| n.what == what).flat_map(|n| n.names.iter().cloned()).collect::<Vec<_>>();
    let names = |v: Vec<String>| v.join(trs!(BACKUP_EXPORT_LIST_SEP));
    let (versioned, sequences) = (of("systemVersioned"), of("sequence"));
    let mut parts = Vec::new();
    if !versioned.is_empty() {
        parts.push(tr!(BACKUP_LOST_VERSIONED, names = names(versioned)));
    }
    if !sequences.is_empty() {
        parts.push(tr!(BACKUP_LOST_SEQUENCES, names = names(sequences)));
    }
    parts.join(trs!(BACKUP_LOST_SEP))
}

/// The question when a dropped database holds what no backup can hold: the plan (which names
/// them) for the confirmation, and the reason in words where nobody sees the plan (the AI tools'
/// activity log).
fn lost_not_chosen(plan: &Plan) -> crate::error::DbError {
    let mut e = before::decision_needed(plan);
    if let Some(serde_json::Value::Object(m)) = e.data.as_deref_mut() {
        m.insert("cause".into(), tr!(BACKUP_LOST_NOT_CHOSEN, what = lost_text(&plan.not_backed_up)).into());
    }
    e
}

/// Why a statement whose tables can't all be backed up wasn't backed up, for a scheduled run's
/// record: what it is when that is known, "can't tell" otherwise.
fn unknown_why(why: Option<&before::Why>) -> String {
    match why {
        Some(before::Why::DropDatabase { name }) => tr!(BACKUP_FILE_WHY_DROP_DATABASE, name = name.as_str()),
        Some(before::Why::Versioned { table }) => tr!(BACKUP_FILE_WHY_VERSIONED, table = table.as_str()),
        Some(before::Why::Sequence { name }) => tr!(BACKUP_FILE_WHY_SEQUENCE, name = name.as_str()),
        Some(before::Why::History { table }) => tr!(BACKUP_FILE_WHY_HISTORY, table = table.as_str()),
        _ => trs!(BACKUP_FILE_WHY_UNKNOWN).into(),
    }
}

/// A statement's shape for [`FileRun::plans`]; `None` when it isn't plain enough to reuse.
fn shape_key(s: &crate::backup::scope::Scope) -> Option<String> {
    let plain = s.unknown.is_none() && s.calls.is_empty() && s.dropped_indexes.is_empty() && s.dropped_schemas.is_empty() && s.dropped_databases.is_empty() && s.dropped_objects.is_empty() && s.created.is_empty();
    // The columns an UPDATE sets decide which foreign keys act, and so which tables change.
    let sets: Option<Vec<&str>> = s.sets.as_ref().map(|v| v.iter().map(|c| c.col.as_str()).collect());
    plain.then(|| format!("{:?}|{:?}|{}|{}|{}|{sets:?}", s.op, s.targets, s.cascade, s.replaces, s.if_exists))
}

impl<'s> FileHook<'s> {
    #[allow(clippy::too_many_arguments)] // where it runs, the run's choices
    pub fn new(
        state: &'s AppState,
        pair: SavedPair,
        rel: Arc<dyn RelationalConnection>,
        database: Option<String>,
        choice: Choice,
        file: String,
        job: Option<Arc<crate::transfer::job::Job>>,
        ask: bool,
        require: bool,
    ) -> Self {
        FileHook {
            state,
            pair,
            rel,
            database,
            choice,
            file,
            job,
            ask,
            require,
            task: None,
            run: Default::default(),
            bypass: Default::default(),
            lost_asked: Default::default(),
            lost_ok: Default::default(),
            control: Default::default(),
        }
    }

    /// A scheduled task's run: its backups are marked with the task.
    pub fn for_task(mut self, id: &str) -> Self {
        self.task = Some(id.to_owned());
        self
    }

    fn cfg(&self) -> &crate::store::config::ConnectionConfig {
        &self.pair.0
    }

    fn run(&self) -> std::sync::MutexGuard<'_, FileRun> {
        self.run.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The run's backups so far (tests).
    pub fn entry_id(&self) -> Option<String> {
        self.run().entry.as_ref().map(|e| e.id.clone())
    }

    /// What the run covers so far: backed up, or left out on purpose.
    fn cover(&self) -> Vec<(Option<String>, String)> {
        let r = self.run();
        r.covered.iter().chain(r.unbacked.iter()).chain(r.failed.iter().map(|(t, _)| t)).map(|t| (t.schema.clone(), t.name.clone())).collect()
    }

    /// A guard with no backup of its own: the check after the statement only.
    fn cover_guard(&self) -> Option<Guard> {
        let cover = self.cover();
        (!cover.is_empty()).then(|| Guard::covering(self.cfg().kind, self.cfg().id.clone(), cover))
    }

    fn source(&self, targets: Vec<String>) -> Source {
        Source::BeforeChange { op: Op::SqlFile, targets, statement: Some(self.file.clone()), client: None, task: self.task.clone() }
    }

    /// No backup for this statement: refused when a backup is required (scheduled task
    /// setting), else noted for the summary.
    fn without_backup(&self, n: u64, why: String) -> DbResult<Option<Guard>> {
        if !self.ask && self.require {
            return Err(self.refuse(n, why, "BACKUP_REQUIRED"));
        }
        self.run().skipped.push((n, why));
        Ok(None)
    }

    /// A statement the task doesn't run without a backup: the error, and a line for the record
    /// (also when the run goes on after errors).
    fn refuse(&self, n: u64, why: String, code: &str) -> crate::error::DbError {
        let e = crate::error::DbError::query(tr!(BACKUP_FILE_REQUIRED, why = why.as_str())).with_code(code);
        self.run().refused.push((n, why));
        e
    }

    /// The backup itself failed (key lost, disk full, folder not writable). With someone to
    /// ask: the statement doesn't run, as before. A scheduled run: the task's setting decides,
    /// as for any other reason a statement can't be backed up.
    fn backup_failed(&self, plan: &Plan, n: u64, cause: &crate::error::DbError) -> DbResult<()> {
        if self.ask || before::is_changed(cause) {
            return Err(before::failed(plan, cause));
        }
        let why = tr!(BACKUP_FILE_WHY_FAILED, message = cause.message.as_str());
        if self.require {
            return Err(self.refuse(n, why, "BACKUP_FAILED"));
        }
        self.run().skipped.push((n, why));
        Ok(())
    }

    /// A statement backed up by its rows has ended: its backup goes into the run's one.
    /// Left as an entry of its own when the statement's outcome isn't
    /// settled (rolled back: the backup is already gone; uncertain or in a transaction still
    /// open), or when it can't be merged.
    async fn merge_part(&self, id: &str) {
        self.run().row_parts.retain(|x| x != id);
        let store = &self.state.backups.store;
        let Ok(part) = store.find(&self.cfg().id, id) else { return };
        let settled = part.outcome.is_none() && self.rel.tx_status() == TxStatus::Idle;
        let prev = self.run().entry.clone();
        let merged = if settled {
            let mut targets: Vec<String> = self.run().covered.iter().map(|t| t.display()).collect();
            let rows: Vec<Tbl> = self.run().rows.clone();
            for t in &rows {
                let d = t.display();
                if !targets.contains(&d) {
                    targets.push(d);
                }
            }
            let ctx = before::Ctx { cfg: self.cfg(), database: self.database.as_deref(), source: self.source(targets) };
            before::merge_rows_onto(&self.state.backups, &ctx, prev.as_ref(), &part, &AtomicBool::new(false)).await.ok().flatten()
        } else {
            None
        };
        let Some(entry) = merged else {
            self.run().row_backups += 1;
            return;
        };
        let mut gone = vec![part.id.clone()];
        if let Some(p) = &prev {
            gone.push(p.id.clone());
        }
        // (Both are in the merged one; if a file stays, what it says is still true.)
        let _ = store.delete(&self.cfg().id, &gone);
        let mut r = self.run();
        for t in &part.tables {
            let tbl = r.rows.iter().find(|x| x.name == t.name && x.schema == t.schema).cloned();
            if let Some(tbl) = tbl {
                if !r.row_tables.contains(&tbl) {
                    r.row_tables.push(tbl);
                }
            }
        }
        r.entry = Some(entry);
    }

    /// "Back these up too and run it again": the tables the check after a
    /// statement found changed (a trigger writes them), whole, into the run's backup, within
    /// the size limit. The statement then runs again and the check counts them as covered.
    async fn back_up_also(&self, tables: &[String]) -> DbResult<()> {
        let kind = self.cfg().kind;
        let db = self.database.as_deref();
        let mut want: Vec<(Tbl, bool)> = Vec::new();
        for name in tables {
            let (schema, table) = match name.split_once('.') {
                Some((s, t)) => (Some(s.to_owned()), t.to_owned()),
                None => (None, name.clone()),
            };
            let t = Tbl { database: db.unwrap_or_default().to_owned(), schema, name: table };
            let known = {
                let r = self.run();
                r.covered.contains(&t)
            };
            if !known && !want.iter().any(|(x, _)| x == &t) {
                want.push((t, false));
            }
        }
        if want.is_empty() {
            return Ok(());
        }
        let limit = limit_bytes(self.state);
        let list: Vec<Tbl> = want.iter().map(|(t, _)| t.clone()).collect();
        let sizes = crate::backup::size::tables(&*self.rel, kind, &list).await;
        let bytes: u64 = list.iter().map(|t| sizes.get(t).and_then(|s| s.bytes).unwrap_or(0)).sum();
        if bytes > limit {
            // The record says what happened, not the question.
            let names: Vec<String> = list.iter().map(|t| t.display()).collect();
            return Err(crate::error::DbError::query(tr!(
                BACKUP_ALSO_TOO_BIG,
                tables = names.join(trs!(BACKUP_CLAUSE_SEP)),
                limit = crate::server_status::human_bytes(limit as f64)
            ))
            .with_code("BACKUP_TOO_BIG"));
        }
        let prev = self.run().entry.clone();
        let mut targets: Vec<String> = self.run().covered.iter().map(|t| t.display()).collect();
        targets.extend(list.iter().map(|t| t.display()));
        let cancel = AtomicBool::new(false);
        let conn = By::Saved(&self.pair).open(self.state, db).await?;
        let made = async {
            let rel = conn.relational()?.clone();
            let ctx = before::Ctx { cfg: self.cfg(), database: db, source: self.source(targets) };
            before::capture_tables_onto(&self.state.backups, &ctx, &*rel, prev.as_ref(), &want, &cancel).await
        }
        .await;
        let _ = conn.base().close().await;
        let entry = made?;
        if let Some(p) = &prev {
            let _ = self.state.backups.store.delete(&self.cfg().id, std::slice::from_ref(&p.id));
        }
        {
            let mut r = self.run();
            r.entry = Some(entry);
            r.covered.extend(list);
            r.plans.clear();
        }
        after_backup(self.state);
        Ok(())
    }

    async fn before_one(&self, sql: &str, n: u64, line: u64) -> DbResult<Option<Guard>> {
        let kind = self.cfg().kind;
        if !matches!(kind, DbKind::Postgres | DbKind::Mysql | DbKind::Sqlite) {
            return Ok(None);
        }
        // A question still marked as about lost objects was answered otherwise; one answered
        // "run it" holds for this statement only.
        self.lost_asked.store(false, std::sync::atomic::Ordering::SeqCst);
        let lost_ok = self.lost_ok.swap(false, std::sync::atomic::Ordering::SeqCst);
        // Asked about its backup, the user chose to run it without one; the summary says so.
        if self.bypass.swap(false, std::sync::atomic::Ordering::SeqCst) {
            self.run().skipped.push((n, trs!(BACKUP_FILE_WHY_CHOSEN).into()));
            return Ok(None);
        }
        let scope = before::scope_checked(kind, &*self.rel, sql, &self.control).await?;
        if scope.harmless() && scope.calls.is_empty() {
            return Ok(None);
        }
        let db = self.database.as_deref();
        if !own_statement(self.state, &self.cfg().id, kind, &*self.rel, db, &scope).await || self.choice == Choice::Skip {
            return Ok(None);
        }
        // The connection was pointed elsewhere while the file runs: the next change doesn't
        // run, whether its tables are in the backup already or not.
        if self.state.backups.policy.get(&self.cfg().id).before_change {
            self.state.still(self.cfg()).await?;
        }
        if self.rel.tx_status() == TxStatus::Failed {
            return Ok(None);
        }
        if crate::commands::query::changes_structure(sql) {
            self.run().plans.clear();
        }
        let shape = shape_key(&scope);
        if let Some(key) = &shape {
            let hit = {
                let r = self.run();
                r.plans.get(key).is_some_and(|res| res.iter().all(|(t, _)| r.covered.contains(t) || r.unbacked.contains(t) || r.failed.iter().any(|(f, _)| f == t)))
            };
            if hit {
                let mut g = self.cover_guard();
                return self.armed(g.take(), sql).await;
            }
        }
        let limit = limit_bytes(self.state);
        let mut plan = before::plan_scoped(&self.state.backups, self.cfg(), &*self.rel, db, scope.clone(), false, limit, false).await?;
        if !plan.enabled {
            return Ok(None);
        }
        if let Some(key) = shape {
            self.run().plans.insert(key, plan.resolved.clone());
        }
        // A dropped database holds what no backup can hold yet: asked first (the rest is backed
        // up as usual), a scheduled run decides by its setting.
        if !plan.not_backed_up.is_empty() {
            let what = lost_text(&plan.not_backed_up);
            if lost_ok {
                self.run().lost.push((n, what));
            } else if self.ask {
                self.lost_asked.store(true, std::sync::atomic::Ordering::SeqCst);
                return Err(before::decision_needed(&plan));
            } else if self.require {
                return Err(self.refuse(n, tr!(BACKUP_FILE_WHY_LOST, what = what.as_str()), "BACKUP_REQUIRED"));
            } else {
                self.run().lost.push((n, what));
            }
            // Decided here: the backup of the rest doesn't ask again.
            plan.not_backed_up.clear();
        }
        // The table isn't there: the statement can only fail; say that rather than ask about
        // its backup first. It doesn't run.
        if let (Mode::Unknown, Some(before::Why::NotFound { name })) = (plan.mode, plan.why.as_ref()) {
            return Err(crate::error::DbError::query(tr!(BACKUP_FILE_TABLE_NOT_FOUND, table = name.as_str())).with_code("BACKUP_TABLE_NOT_FOUND"));
        }
        match plan.mode {
            Mode::None => return Ok(None),
            Mode::Unknown if self.ask => {
                // One by one, as before: the user decides at the statement.
                let source = Source::BeforeChange {
                    op: scope.op.unwrap_or(Op::Query),
                    targets: scope.targets.iter().map(|t| t.name.clone()).collect(),
                    statement: Some(shorten(kind, sql)),
                    client: None,
                    task: None,
                };
                let g = Box::pin(run_plan(self.state, By::Saved(&self.pair), &self.rel, db, plan, self.choice, source, false)).await?;
                return self.armed(g, sql).await;
            }
            Mode::Unknown => return self.without_backup(n, unknown_why(plan.why.as_ref())),
            _ => {}
        }
        let size_of = |t: &Tbl| plan.tables.iter().find(|p| p.name == t.name && p.schema == t.schema).and_then(|p| p.bytes);
        let (fresh, in_rows): (Vec<(Tbl, bool)>, bool) = {
            let r = self.run();
            let known = |t: &Tbl| r.covered.contains(t) || r.rows.contains(t) || r.unbacked.contains(t) || r.failed.iter().any(|(f, _)| f == t);
            (
                plan.resolved.iter().filter(|(t, _)| !known(t)).cloned().collect(),
                plan.resolved.iter().any(|(t, so)| !so && r.rows.contains(t)),
            )
        };
        let fresh_data: Vec<&Tbl> = fresh.iter().filter(|(_, so)| !so).map(|(t, _)| t).collect();
        let fresh_bytes: Option<u64> = fresh_data.iter().map(|t| size_of(t)).sum();
        let big = !fresh_data.is_empty() && fresh_bytes.is_none_or(|b| b > limit) && (plan.too_big || plan.size_unknown || fresh_bytes.is_some_and(|b| b > limit));
        let mut whole: Vec<(Tbl, bool)> = fresh.clone();
        let mut rows_now = in_rows;
        if big {
            use crate::transfer::job::Decision;
            let names: Vec<String> = fresh_data.iter().map(|t| t.display()).collect();
            let asked = self.run().big;
            let decision = match asked {
                Some(d) => d,
                None if self.ask => {
                    let Some(job) = &self.job else { return Err(before::decision_needed(&plan)) };
                    let d = job
                        .ask(crate::transfer::job::Question {
                            job_id: String::new(),
                            statement: n,
                            line,
                            sql: crate::transfer::job::excerpt(sql, 300),
                            error: crate::error::DbError::query(tr!(
                                BACKUP_FILE_TOO_BIG,
                                tables = names.join(trs!(BACKUP_CLAUSE_SEP)),
                                limit = crate::server_status::human_bytes(limit as f64)
                            )),
                            backup: Some(crate::transfer::job::BackupAsk {
                                table: names.join(trs!(BACKUP_CLAUSE_SEP)),
                                bytes: fresh_bytes,
                                limit_bytes: limit,
                                rows_ok: plan.rows_available,
                            }),
                            also_back_up: None,
                            without_backup: false,
                        })
                        .await;
                    self.run().big = Some(d);
                    d
                }
                None => Decision::NoBackup,
            };
            match decision {
                Decision::RowsOnly => {
                    self.run().rows.extend(fresh_data.iter().map(|t| (*t).clone()));
                    rows_now = true;
                }
                Decision::NoBackup | Decision::Skip | Decision::SkipAll => {
                    if !self.ask && self.require {
                        return Err(self.refuse(n, tr!(BACKUP_FILE_WHY_TOO_BIG, tables = names.join(trs!(BACKUP_CLAUSE_SEP))), "BACKUP_REQUIRED"));
                    }
                    self.run().unbacked.extend(fresh_data.iter().map(|t| (*t).clone()));
                }
                // (Not offered for this question.)
                Decision::Abort | Decision::BackUpAlso => {
                    if let Some(job) = &self.job {
                        job.cancel();
                    }
                    return Err(crate::transfer::job::cancelled());
                }
            }
            // The big tables aren't backed up whole; their structure-only companions are.
            whole.retain(|(t, so)| *so || !fresh_data.contains(&t));
        }
        // New tables into the run's backup.
        if !whole.is_empty() {
            if let Some(job) = &self.job {
                let count = self.run().covered.len() + 1;
                let first = whole.iter().find(|(_, so)| !so).or(whole.first()).map(|(t, _)| t.display()).unwrap_or_default();
                job.update(true, |p| p.stage = tr!(BACKUP_FILE_BACKING_UP, table = first.as_str(), n = count));
            }
            // A backup holds one database's tables (MySQL: `UPDATE other.t`): the next
            // database's get one of their own.
            let one = whole.first().map(|(t, _)| t.database.clone()).unwrap_or_default();
            let prev = self.run().entry.clone().filter(|p| kind != DbKind::Mysql || p.database.as_deref().unwrap_or_default() == one);
            let mut targets: Vec<String> = self.run().covered.iter().map(|t| t.display()).collect();
            targets.extend(whole.iter().map(|(t, _)| t.display()));
            let cancel = AtomicBool::new(false);
            let made = async {
                let conn = By::Saved(&self.pair).open(self.state, db).await?;
                let rel = conn.relational()?.clone();
                let ctx = before::Ctx { cfg: self.cfg(), database: db, source: self.source(targets) };
                let r = before::capture_tables_onto(&self.state.backups, &ctx, &*rel, prev.as_ref(), &whole, &cancel).await;
                let _ = conn.base().close().await;
                r
            }
            .await;
            if let Some(job) = &self.job {
                job.update(true, |p| p.stage = trs!(TRANSFER_RUNNING).into());
            }
            match made {
                Ok(entry) => {
                    if let Some(p) = &prev {
                        let _ = self.state.backups.store.delete(&self.cfg().id, std::slice::from_ref(&p.id));
                    }
                    {
                        let mut r = self.run();
                        r.entry = Some(entry);
                        r.covered.extend(whole.iter().map(|(t, _)| t.clone()));
                    }
                    after_backup(self.state);
                }
                Err(e) => {
                    self.backup_failed(&plan, n, &e)?;
                    // Run without a backup of these tables; the record says why, the real
                    // reason (not "over the limit").
                    // The details are on the statement's line.
                    let why: String = trs!(BACKUP_FILE_WHY_FAILED_SHORT).into();
                    self.run().failed.extend(whole.iter().filter(|(_, so)| !so).map(|(t, _)| (t.clone(), why.clone())));
                }
            }
        }
        // Tables over the limit, rows chosen: this statement's rows, a backup of its own.
        let mut g = if rows_now {
            let source = Source::BeforeChange {
                op: scope.op.unwrap_or(Op::Query),
                targets: scope.targets.iter().map(|t| t.name.clone()).collect(),
                statement: Some(shorten(kind, sql)),
                client: None,
                task: None,
            };
            match Box::pin(run_plan(self.state, By::Saved(&self.pair), &self.rel, db, plan.clone(), Choice::RowsOnly, source, false)).await {
                Ok(g) => {
                    if let Some(e) = g.as_ref().and_then(|g| g.entry.as_ref()) {
                        self.run().row_parts.push(e.id.clone());
                    }
                    g
                }
                // This statement can't be backed up by rows (no reusable WHERE / key).
                Err(e) if e.code.as_deref() == Some("BACKUP_DECISION") && !self.ask => return self.without_backup(n, trs!(BACKUP_FILE_WHY_NO_ROWS).into()),
                Err(e) if e.code.as_deref() == Some("BACKUP_FAILED") && !self.ask => {
                    let cause = crate::error::DbError::query(e.data.as_ref().and_then(|d| d["cause"].as_str()).unwrap_or(&e.message).to_owned());
                    self.backup_failed(&plan, n, &cause)?;
                    None
                }
                Err(e) => return Err(e),
            }
        } else {
            None
        };
        // The check after the statement (PostgreSQL) counts what this run covers.
        g = match g.take() {
            Some(mut g) => {
                g.cover = self.cover();
                Some(g)
            }
            None => self.cover_guard(),
        };
        // MariaDB `CREATE OR REPLACE TABLE` of a table in the run's backup: when it fails, the
        // error says the old table may be gone and the backup is kept.
        let held = |t: &Tbl| scope.replaced.iter().any(|r| r.eq_ignore_ascii_case(&t.name));
        if self.run().covered.iter().any(held) {
            let mut guard = g.unwrap_or_else(|| Guard::new(false, false, None, kind, self.cfg().id.clone()));
            guard.replaced = scope.replaced.clone();
            g = Some(guard);
        }
        self.armed(g, sql).await
    }

    /// [`Guard::arm`], and once more: not when the run was stopped meanwhile.
    async fn armed(&self, g: Option<Guard>, sql: &str) -> DbResult<Option<Guard>> {
        let Some(mut g) = g else { return Ok(None) };
        let r = match g.arm(&self.rel, sql).await {
            Ok(()) if self.job.as_ref().is_some_and(|j| j.is_cancelled()) => Err(crate::transfer::job::cancelled()),
            r => r,
        };
        if let Err(e) = r {
            if let Some(entry) = &g.entry {
                self.run().row_parts.retain(|id| id != &entry.id);
            }
            g.abandon(self.state, &self.rel).await;
            return Err(e);
        }
        Ok(Some(g))
    }
}

impl crate::transfer::sqlfile::Hook for FileHook<'_> {
    fn before<'a>(&'a self, sql: &'a str, n: u64, line: u64) -> futures_util::future::BoxFuture<'a, DbResult<Option<Guard>>> {
        Box::pin(self.before_one(sql, n, line))
    }
    fn after<'a>(
        &'a self,
        guard: Guard,
        result: DbResult<Vec<crate::value::QueryResult>>,
    ) -> futures_util::future::BoxFuture<'a, DbResult<Vec<crate::value::QueryResult>>> {
        Box::pin(async move {
            let made = guard.entry.is_some();
            let part = guard.entry.as_ref().map(|e| e.id.clone()).filter(|id| self.run().row_parts.contains(id));
            let r = guard.finish(self.state, &self.rel, result).await;
            if let Some(id) = part {
                self.merge_part(&id).await;
            }
            if made {
                after_backup(self.state);
            }
            r
        })
    }
    fn also_back_up<'a>(&'a self, tables: &'a [String]) -> futures_util::future::BoxFuture<'a, DbResult<()>> {
        Box::pin(self.back_up_also(tables))
    }
    fn without_backup_once(&self) -> bool {
        // Only with someone who chose it: a scheduled run decides by its setting. Asked about
        // objects no backup holds, it runs with the rest backed up as usual.
        self.ask && {
            let flag = if self.lost_asked.swap(false, std::sync::atomic::Ordering::SeqCst) { &self.lost_ok } else { &self.bypass };
            flag.store(true, std::sync::atomic::Ordering::SeqCst);
            true
        }
    }
    fn notes(&self) -> Vec<String> {
        let r = self.run();
        let sep = trs!(BACKUP_CLAUSE_SEP);
        let mut out = Vec::new();
        if !r.covered.is_empty() || !r.row_tables.is_empty() {
            let mut names: Vec<String> = r.covered.iter().map(|t| t.display()).collect();
            names.extend(r.row_tables.iter().map(|t| tr!(BACKUP_FILE_ROWS_OF, table = t.display())));
            out.push(tr!(BACKUP_FILE_NOTE_BACKED_UP, file = self.file.as_str(), tables = names.join(sep)));
        }
        if r.row_backups > 0 {
            out.push(tr!(BACKUP_FILE_NOTE_ROWS, count = r.row_backups));
        }
        if !r.unbacked.is_empty() {
            let names: Vec<String> = r.unbacked.iter().map(|t| t.display()).collect();
            out.push(tr!(BACKUP_FILE_NOTE_UNBACKED, tables = names.join(sep)));
        }
        // Each reason once, with its tables.
        let mut reasons: Vec<(&str, Vec<String>)> = Vec::new();
        for (t, why) in &r.failed {
            match reasons.iter_mut().find(|(w, _)| *w == why.as_str()) {
                Some((_, names)) => names.push(t.display()),
                None => reasons.push((why.as_str(), vec![t.display()])),
            }
        }
        for (why, names) in reasons {
            out.push(tr!(BACKUP_FILE_NOTE_UNBACKED_WHY, tables = names.join(sep), why));
        }
        for (n, why) in r.refused.iter().take(20) {
            out.push(tr!(BACKUP_FILE_NOTE_REFUSED, n = *n, why = why.as_str()));
        }
        if r.refused.len() > 20 {
            out.push(tr!(BACKUP_FILE_NOTE_REFUSED_MORE, count = r.refused.len() - 20));
        }
        for (n, what) in &r.lost {
            out.push(tr!(BACKUP_FILE_NOTE_LOST, n = *n, what = what.as_str()));
        }
        for (n, why) in r.skipped.iter().take(20) {
            out.push(tr!(BACKUP_FILE_NOTE_SKIPPED, n = *n, why = why.as_str()));
        }
        if r.skipped.len() > 20 {
            out.push(tr!(BACKUP_FILE_NOTE_SKIPPED_MORE, count = r.skipped.len() - 20));
        }
        out
    }
}

/// Notes a statement in the journal of own changes: the tables it changes, or "can't tell"
/// (which doesn't hide outside changes). `false`: it only reads (built-in functions only),
/// nothing noted.
async fn own_statement(
    state: &AppState,
    conn_id: &str,
    kind: DbKind,
    conn: &dyn RelationalConnection,
    database: Option<&str>,
    scope: &crate::backup::scope::Scope,
) -> bool {
    let user_fn = if scope.unknown.is_none() && !scope.calls.is_empty() {
        let db = before::default_db(kind, database);
        before::user_function(kind, conn, &db, &scope.calls).await.is_some()
    } else {
        false
    };
    if scope.harmless() && !user_fn {
        return false;
    }
    if scope.unknown.is_some() || user_fn || scope.targets.is_empty() {
        crate::backup::drift::note_unknown_bg(&state.backups, conn_id, database);
    } else {
        own(state, conn_id, database, Some(scope.targets.iter().map(|t| t.name.clone()).collect()));
    }
    true
}

/// Carries out a plan: refuses when it needs a decision the user didn't make, backs up whole
/// tables on a connection of its own or the rows in `rel`'s transaction.
#[allow(clippy::too_many_arguments)] // the statement's place, plan, choice and transaction mode
pub async fn run_plan(
    state: &AppState,
    by: By<'_>,
    rel: &Arc<dyn RelationalConnection>,
    database: Option<&str>,
    plan: Plan,
    choice: Choice,
    source: Source,
    keep_open: bool,
) -> DbResult<Option<Guard>> {
    if choice == Choice::Skip || !plan.enabled {
        return Ok(None);
    }
    let mut plan = plan;
    // A dropped database holds what no backup can hold yet (MariaDB's system-versioned tables
    // and sequences): it runs only when the user said to go on without them. Then a question
    // still to come (too big, size unknown) is about that alone.
    if !plan.not_backed_up.is_empty() {
        match choice {
            Choice::Auto => return Err(lost_not_chosen(&plan)),
            Choice::AcceptLost => plan.not_backed_up.clear(),
            Choice::RowsOnly | Choice::Skip => {}
        }
    }
    let choice = choice.beyond_lost();
    let cfg = by.cfg();
    let rows_mode = plan.mode == Mode::Rows || (choice == Choice::RowsOnly && plan.rows_available);
    match plan.mode {
        Mode::None => return Ok(None),
        Mode::Unknown => return Err(before::decision_needed(&plan)),
        Mode::Tables if plan.needs_decision && !rows_mode => return Err(before::decision_needed(&plan)),
        _ => {}
    }
    let b = state.backups.clone();
    let cancel = AtomicBool::new(false);
    let ctx = before::Ctx { cfg, database, source };
    if rows_mode {
        let Some(job) = plan.job.clone().filter(|j| !j.seeds.is_empty()) else {
            return Err(before::decision_needed(&plan));
        };
        // Rows mode estimated past the limit: the user decides first.
        if plan.mode == Mode::Rows && plan.needs_decision && choice == Choice::Auto {
            return Err(before::decision_needed(&plan));
        }
        // "Only the rows" chosen on purpose: no cap. Otherwise the estimate may be wrong, the
        // capture stops at the limit.
        let cap = if choice == Choice::RowsOnly { None } else { Some(plan.limit_bytes) };
        let own_tx = rel.tx_status() == TxStatus::Idle;
        if own_tx {
            rel.execute(begin_sql(cfg.kind), 0).await.map_err(|e| before::failed(&plan, &e))?;
        }
        match Box::pin(before::capture_rows(&b, &ctx, &**rel, &job, cap, &cancel)).await {
            Ok(c) => {
                let mut g = Guard::new(own_tx, own_tx && keep_open, Some(c.entry), cfg.kind, cfg.id.clone());
                g.replaced = plan.replaced.clone();
                g.expect = Some((c.expect, Box::new(plan)));
                Ok(Some(g))
            }
            Err(e) => {
                if own_tx {
                    let _ = rel.execute("ROLLBACK", 0).await;
                }
                if e.code.as_deref() == Some("BACKUP_TOO_BIG") {
                    return Err(before::over_limit(&plan));
                }
                Err(before::failed(&plan, &e))
            }
        }
    } else {
        let entry = capture_tables_dedicated(state, by, database, &plan.resolved, ctx.source.clone(), &cancel)
            .await
            .map_err(|e| before::failed(&plan, &e))?;
        Ok(Some(Guard { replaced: plan.replaced.clone(), ..Guard::new(false, false, Some(entry), cfg.kind, cfg.id.clone()) }))
    }
}

/// Backs up whole tables on a connection of its own (opened and closed here).
pub async fn capture_tables_dedicated(
    state: &AppState,
    by: By<'_>,
    database: Option<&str>,
    tables: &[(Tbl, bool)],
    source: Source,
    cancel: &AtomicBool,
) -> DbResult<Entry> {
    let conn = by.open(state, database).await?;
    let rel = conn.relational()?.clone();
    let ctx = before::Ctx { cfg: by.cfg(), database, source };
    let r = before::capture_tables(&state.backups, &ctx, &*rel, tables, cancel).await;
    let _ = conn.base().close().await;
    let entry = r?;
    after_backup(state);
    Ok(entry)
}

/// Notes that DBCubby is about to change these tables (`None`: can't tell which), so the
/// next outside-changes check shows them as made here, not outside.
pub fn own(state: &AppState, conn_id: &str, database: Option<&str>, tables: Option<Vec<String>>) {
    crate::backup::drift::note_own_bg(&state.backups, conn_id, database, tables);
}

/// Clean-up after a new backup, in the background.
pub fn after_backup(state: &AppState) {
    let b = state.backups.clone();
    let s = state.settings.get().backup;
    crate::i18n::spawn_blocking(move || {
        let limit = s.max_total_mb as u64 * 1024 * 1024;
        let policies = b.policy.all();
        let keep = move |c: &str| policies.get(c).map(|p| p.keep as usize);
        let _ = b.store.prune(&keep, limit, crate::store::history::now_ms());
    });
}

/// Plans for the statements about to run in a query tab (shown in the confirmation).
#[tauri::command]
pub async fn backup_plan(
    state: State<'_, AppState>,
    session_id: String,
    database: Option<String>,
    statements: Vec<String>,
    bound: Option<bool>,
) -> DbResult<Vec<Plan>> {
    backup_plan_in(&state, &session_id, database.as_deref(), &statements, bound.unwrap_or(false)).await
}

pub async fn backup_plan_in(
    state: &AppState,
    session_id: &str,
    database: Option<&str>,
    statements: &[String],
    bound: bool,
) -> DbResult<Vec<Plan>> {
    let (conn, info) = state.session_entry(session_id).await?;
    let rel = conn.relational()?.clone();
    // Counting what foreign keys reach opens a savepoint (or a read-only transaction) of its
    // own: the statement the user confirms meanwhile waits for it, see `SessionInfo::take_turn`.
    let _turn = super::query::turn(&info, &rel).await?;
    let r = stoppable_plan(&info, &rel, plan_in(state, &info, &rel, database, statements, bound)).await;
    match rel.gone() {
        Some(e) => Err(super::query::with_tx_or_lost(state, session_id, &info, &rel, e).await),
        None => r,
    }
}

/// A plan for a confirmation (a statement's, a grid save's preview), run holding the session's
/// turn. "Stop" ends it the way it ends the planning before a statement: the query it waits on
/// (a lock another session holds, say) is cancelled, and so is each one after, until it gives
/// up; it answers "stopped", with a transaction open before as it was (on PostgreSQL the
/// planning runs behind a savepoint for that). A request queued behind it is refused by the
/// same "Stop" (`SessionInfo::take_turn`), so neither waits for the lock.
async fn stoppable_plan<T>(info: &SessionInfo, rel: &Arc<dyn RelationalConnection>, work: impl std::future::Future<Output = DbResult<T>>) -> DbResult<T> {
    // A "Stop" pressed too late for the last request: its cancel must not reach this plan.
    info.stop_landed().await;
    info.take_stop();
    let was = rel.tx_status();
    let outer = info.kind == DbKind::Postgres
        && was == TxStatus::Active
        && rel.execute(&format!("SAVEPOINT {PLAN_SAVEPOINT}"), 0).await.is_ok();
    let r = until_stopped(info, rel, work).await;
    if rel.gone().is_some() {
        return r;
    }
    // What is sent now a cancel must not end: "Stop" waits until it is sent.
    let _hold = info.hold_stop().await;
    if info.take_stop() {
        if outer {
            back_to(rel, PLAN_SAVEPOINT).await;
        }
        // No transaction before: one still open is a count's own, whose ROLLBACK the cancel
        // ended too.
        if was == TxStatus::Idle && rel.tx_status() != TxStatus::Idle {
            let _ = rel.execute("ROLLBACK", 0).await;
        }
        return Err(super::query::with_tx(stopped(), info.info(rel.tx_status())));
    }
    if outer {
        // A query of the planning that failed failed only what came after the savepoint.
        if rel.tx_status() == TxStatus::Failed {
            back_to(rel, PLAN_SAVEPOINT).await;
        } else {
            let _ = rel.execute(&format!("RELEASE SAVEPOINT {PLAN_SAVEPOINT}"), 0).await;
        }
    }
    r
}

async fn plan_in(state: &AppState, info: &SessionInfo, rel: &Arc<dyn RelationalConnection>, database: Option<&str>, statements: &[String], bound: bool) -> DbResult<Vec<Plan>> {
    let cfg = state.store.get(&info.conn_id).await?;
    let db = database.map(str::to_owned).or_else(|| info.database.clone());
    let mut out = Vec::new();
    let control = before::Control::default();
    for s in statements {
        // "Stop": the next statement isn't planned.
        if info.stop_noted() {
            return Err(stopped());
        }
        let body = if bound { None } else { one_transaction(info.kind, rel, s) };
        let s = body.as_ref().unwrap_or(s);
        let scope = before::scope_checked(info.kind, &**rel, s, &control).await?;
        if scope.harmless() && scope.calls.is_empty() {
            out.push(Plan { enabled: state.backups.policy.get(&cfg.id).before_change, ..Default::default() });
            continue;
        }
        out.push(before::plan_scoped(&state.backups, &cfg, &**rel, db.as_deref(), scope, bound, limit_bytes(state), true).await?);
    }
    Ok(out)
}

/// Plans a backup of known tables for another command's confirmation (designer, sidebar,
/// import, data sync, test data). Reads the catalog on the connection's metadata connection.
#[tauri::command]
pub async fn backup_plan_tables(
    state: State<'_, AppState>,
    conn_id: String,
    database: Option<String>,
    op: Op,
    targets: Vec<crate::backup::scope::Target>,
) -> DbResult<Plan> {
    backup_plan_tables_in(&state, &conn_id, database.as_deref(), op, targets).await
}

pub async fn backup_plan_tables_in(
    state: &AppState,
    conn_id: &str,
    database: Option<&str>,
    op: Op,
    targets: Vec<crate::backup::scope::Target>,
) -> DbResult<Plan> {
    let cfg = state.store.get(conn_id).await?;
    plan_tables(state, &cfg, database, op, targets).await
}

async fn plan_tables(
    state: &AppState,
    cfg: &crate::store::config::ConnectionConfig,
    database: Option<&str>,
    op: Op,
    targets: Vec<crate::backup::scope::Target>,
) -> DbResult<Plan> {
    let conn = state.meta(&cfg.id, database).await?;
    let rel = conn.relational()?.clone();
    before::plan_targets(&state.backups, cfg, &*rel, database, op, targets, limit_bytes(state)).await
}

/// Backs up known tables before another command changes them. `Ok(None)`: skipped (by
/// choice or settings) or nothing to back up. `by`: what the change itself goes by.
pub async fn before_tables(
    state: &AppState,
    by: By<'_>,
    database: Option<&str>,
    op: Op,
    targets: Vec<crate::backup::scope::Target>,
    choice: Choice,
) -> DbResult<Option<Entry>> {
    let choice = choice.beyond_lost();
    let cfg = by.cfg();
    own(state, &cfg.id, database, Some(targets.iter().map(|t| t.name.clone()).collect()));
    if choice == Choice::Skip {
        return Ok(None);
    }
    if !matches!(cfg.kind, DbKind::Postgres | DbKind::Mysql | DbKind::Sqlite) {
        return Ok(None);
    }
    let names: Vec<String> = targets.iter().map(|t| t.name.clone()).collect();
    let plan = plan_tables(state, cfg, database, op, targets).await?;
    if !plan.enabled || plan.nothing() {
        return Ok(None);
    }
    if plan.needs_decision && choice == Choice::Auto {
        return Err(before::decision_needed(&plan));
    }
    let cancel = AtomicBool::new(false);
    let source = Source::BeforeChange { op, targets: names, statement: None, client: None, task: None };
    capture_tables_dedicated(state, by, database, &plan.resolved, source, &cancel)
        .await
        .map(Some)
        .map_err(|e| before::failed(&plan, &e))
}

// ---------------------------------------------------------------------------------------
// Backups list, restore, undo
// ---------------------------------------------------------------------------------------

use crate::backup::nosql::Ends;
use crate::backup::restore::{self, Outcome, Preview, Request, Unmade};

/// Backups of a connection (or of every connection, deleted ones included, with `None`),
/// newest first.
#[tauri::command]
pub async fn backup_list(state: State<'_, AppState>, conn_id: Option<String>) -> DbResult<Vec<Entry>> {
    backup_list_in(&state, conn_id.as_deref()).await
}

pub async fn backup_list_in(state: &AppState, conn_id: Option<&str>) -> DbResult<Vec<Entry>> {
    let b = state.backups.clone();
    let id = conn_id.map(str::to_owned);
    let mut list = crate::i18n::spawn_blocking(move || match id {
        // Another key in the keychain: say that (with its way out), not "another Mac".
        _ if b.store.key_changed() => Err(crate::backup::crypto::key_changed()),
        Some(id) => b.store.list(&id),
        None => b.store.list_all(),
    })
    .await
    .map_err(|e| crate::error::DbError::internal(e.to_string()))??;
    list.sort_by_key(|e| std::cmp::Reverse(e.created_ms));
    Ok(list)
}

#[tauri::command]
pub async fn backup_delete(state: State<'_, AppState>, conn_id: String, ids: Vec<String>) -> DbResult<()> {
    let b = state.backups.clone();
    crate::i18n::spawn_blocking(move || b.store.delete(&conn_id, &ids))
        .await
        .map_err(|e| crate::error::DbError::internal(e.to_string()))?
}

fn mongo_client(conn: &crate::drivers::AnyConnection) -> DbResult<mongodb::Client> {
    conn.document()?
        .mongo_client()
        .ok_or_else(|| crate::error::DbError::unsupported(tr!(BACKUP_UNSUPPORTED, kind = "MongoDB")))
}

/// The database to restore into: the request's, else the connection's, else the backup's.
fn target_db(kind: DbKind, req: &Request, cfg: &crate::store::config::ConnectionConfig, entry: &Entry) -> String {
    if kind == DbKind::Sqlite {
        return "main".into();
    }
    if crate::backup::nosql::is_nosql(kind) {
        return String::new();
    }
    req.database
        .clone()
        .filter(|d| !d.is_empty())
        .or_else(|| entry.database.clone().filter(|d| !d.is_empty()))
        .or_else(|| cfg.database.clone().filter(|d| !d.is_empty()))
        .unwrap_or_default()
}

/// The database to open `db` with (SQLite, MongoDB and Redis open none).
fn in_db(kind: DbKind, db: &str) -> Option<&str> {
    Some(db).filter(|d| kind != DbKind::Sqlite && !d.is_empty())
}

#[tauri::command]
pub async fn backup_preview(state: State<'_, AppState>, request: Request) -> DbResult<Preview> {
    backup_preview_in(&state, &request).await
}

pub async fn backup_preview_in(state: &AppState, req: &Request) -> DbResult<Preview> {
    let entry = state.backups.store.find(&req.backup_conn_id, &req.entry_id)?;
    preview_with(state, &state.saved(&req.conn_id).await?, &entry, req, restore::Then::TryAgain).await
}

/// `saved`: one reading of the connection's settings, for everything the operation does.
/// `then`: what an error about something missing ([`restore::missing_first`]) says to do next.
async fn preview_with(state: &AppState, saved: &SavedPair, entry: &Entry, req: &Request, then: restore::Then) -> DbResult<Preview> {
    let cfg = &saved.0;
    let db = target_db(cfg.kind, req, cfg, entry);
    let missing = |opening| move |e| restore::missing_first(cfg.kind, e, opening, then, || restore::views_made_again(&state.backups, entry));
    let conn = state.open_saved(saved, in_db(cfg.kind, &db)).await.map_err(missing(true))?;
    let r = async {
        let target = restore::Target { cfg, database: &db };
        match cfg.kind {
            DbKind::Mongodb => {
                let client = mongo_client(&conn)?;
                crate::backup::nosql::mongo_preview(&state.backups, &client, cfg, entry, req).await
            }
            DbKind::Redis => {
                let kv = conn.key_value()?.clone();
                crate::backup::nosql::redis_preview(&state.backups, &*kv, cfg, entry, req).await
            }
            _ => {
                let rel = conn.relational()?.clone();
                Box::pin(restore::preview(&state.backups, &*rel, &target, entry, req)).await
            }
        }
    }
    .await
    .map_err(restore::lock_wait)
    .map_err(missing(false));
    let _ = conn.base().close().await;
    r
}

#[tauri::command]
pub async fn backup_restore(state: State<'_, AppState>, request: Request) -> DbResult<Outcome> {
    backup_restore_in(&state, &request).await
}

pub async fn backup_restore_in(state: &AppState, req: &Request) -> DbResult<Outcome> {
    let entry = state.backups.store.find(&req.backup_conn_id, &req.entry_id)?;
    // One reading of the settings: they decide what has to be confirmed, open the connection, and
    // are what the record of an unfinished MySQL swap says.
    let saved = state.saved(&req.conn_id).await?;
    let running = state.backups.begin_run(&saved.0.id)?;
    let r = restore_with(state, &saved, &entry, req, &running).await;
    state.backups.end_run(&saved.0.id);
    r
}

/// Stopped by the user: says what that means here instead of "backup cancelled". `some`: what
/// was restored until then may be there.
fn say_stopped(e: crate::error::DbError, some: bool) -> crate::error::DbError {
    if e.code.as_deref() != Some("BACKUP_CANCELLED") || e.message != trs!(BACKUP_CANCELLED) {
        return e;
    }
    crate::error::DbError::query(if some { trs!(BACKUP_RESTORE_STOPPED_SOME) } else { trs!(BACKUP_RESTORE_STOPPED) }).with_code("BACKUP_CANCELLED")
}

async fn restore_with(state: &AppState, saved: &SavedPair, entry: &Entry, req: &Request, running: &AtomicBool) -> DbResult<Outcome> {
    let cfg = &saved.0;
    crate::backup::nosql::cancelled(running).map_err(|e| say_stopped(e, false))?;
    let db = target_db(cfg.kind, req, cfg, entry);
    own(state, &cfg.id, Some(&db).filter(|d| !d.is_empty()).map(|d| d.as_str()), Some(entry.tables.iter().map(|t| t.name.clone()).collect()));
    let missing = |opening| move |e| restore::missing_first(cfg.kind, e, opening, restore::Then::Restore, || restore::views_made_again(&state.backups, entry));
    let conn = state.open_saved(saved, in_db(cfg.kind, &db)).await.map_err(missing(true))?;
    let r = async {
        let target = restore::Target { cfg, database: &db };
        // A fresh preview: what the user saw may be out of date; its checks run again.
        match cfg.kind {
            DbKind::Mongodb => {
                let client = mongo_client(&conn)?;
                let preview = crate::backup::nosql::mongo_preview(&state.backups, &client, cfg, entry, req).await?;
                restore::check_rows_confirmed(req, &preview)?;
                crate::backup::nosql::mongo_restore(&state.backups, &client, &target, entry, req, &preview, running).await
            }
            DbKind::Redis => {
                let kv = conn.key_value()?.clone();
                let preview = crate::backup::nosql::redis_preview(&state.backups, &*kv, cfg, entry, req).await?;
                restore::check_rows_confirmed(req, &preview)?;
                crate::backup::nosql::redis_restore(&state.backups, kv, &target, entry, req, &preview, running).await
            }
            _ => {
                let rel = conn.relational()?.clone();
                let preview = Box::pin(restore::preview(&state.backups, &*rel, &target, entry, req)).await?;
                restore::check_rows_confirmed(req, &preview)?;
                Box::pin(restore::restore(&state.backups, &*rel, &target, entry, req, &preview, running)).await
            }
        }
    }
    .await
    .map_err(restore::lock_wait)
    .map_err(missing(false))
    .map_err(|e| say_stopped(e, crate::backup::nosql::is_nosql(cfg.kind)));
    let _ = conn.base().close().await;
    if let Ok(out) = &r {
        let made: Vec<String> = out.tables.iter().filter_map(|t| t.new_name.clone()).collect();
        if !made.is_empty() {
            own(state, &cfg.id, Some(&db).filter(|d| !d.is_empty()).map(|d| d.as_str()), Some(made));
        }
        after_backup(state);
    }
    r
}

/// Undoes a restore: restores its "before restore" backup over the same tables. With
/// `delete_new_rows` what wasn't there before the restore goes: rows it added, and the tables,
/// collections and keys it made, whole, backed up before anything changes. Without, all of that
/// stays.
#[tauri::command]
pub async fn backup_undo(
    state: State<'_, AppState>,
    conn_id: String,
    before_id: String,
    delete_new_rows: Option<bool>,
    confirm: Option<String>,
    confirm_rows: Option<u64>,
    confirm_uncounted: Option<bool>,
) -> DbResult<Outcome> {
    backup_undo_in(&state, &conn_id, &before_id, delete_new_rows.unwrap_or(true), confirm, confirm_rows, confirm_uncounted.unwrap_or(false)).await
}

/// What undoing a restore will do (shown before it runs, like a restore): by default the
/// tables go back to what they were, so rows added since go too, the restore's and others'
/// (how many is shown and confirmed); without `delete_new_rows` they stay.
#[tauri::command]
pub async fn backup_undo_preview(state: State<'_, AppState>, conn_id: String, before_id: String, delete_new_rows: Option<bool>) -> DbResult<Preview> {
    backup_undo_preview_in(&state, &conn_id, &before_id, delete_new_rows.unwrap_or(true)).await
}

pub async fn backup_undo_preview_in(state: &AppState, conn_id: &str, before_id: &str, delete_new_rows: bool) -> DbResult<Preview> {
    let entry = state.backups.store.find(conn_id, before_id)?;
    let req = undo_request(&entry, conn_id, delete_new_rows, None)?;
    let saved = state.saved(conn_id).await?;
    let mut p = preview_with(state, &saved, &entry, &req, restore::Then::Restore).await?;
    let (made, cant) = made_preview(state, &saved, &entry, &req).await?;
    p.tables.extend(made);
    p.refused = p.refused.or(cant);
    Ok(p)
}

/// The tables, collections or keys (`db:key`) the restore made.
fn made(entry: &Entry) -> &[String] {
    match &entry.source {
        Source::BeforeRestore { created, .. } => created,
        _ => &[],
    }
}

/// What the undo does to them, and why they can't be deleted as asked.
async fn made_preview(state: &AppState, saved: &SavedPair, entry: &Entry, req: &Request) -> DbResult<(Vec<restore::TablePreview>, Option<String>)> {
    let (cfg, created) = (&saved.0, made(entry));
    if created.is_empty() {
        return Ok((Vec::new(), None));
    }
    let db = target_db(cfg.kind, req, cfg, entry);
    let conn = state.open_saved(saved, in_db(cfg.kind, &db)).await?;
    let r = async {
        match cfg.kind {
            DbKind::Mongodb => Ok((crate::backup::nosql::mongo_made_preview(&mongo_client(&conn)?, created, req.delete_new_rows).await?, None)),
            DbKind::Redis => Ok((crate::backup::nosql::redis_made_preview(&**conn.key_value()?, created, req.delete_new_rows).await?, None)),
            kind => {
                let rel = conn.relational()?.clone();
                let (tables, cant) = restore::made_preview(&*rel, kind, &db, created, req.delete_new_rows).await?;
                Ok((tables, cant.map(|why| tr!(BACKUP_UNDO_REFUSED, why = why))))
            }
        }
    }
    .await
    .map_err(restore::lock_wait);
    let _ = conn.base().close().await;
    r
}

/// Before anything is backed up or changed: whether they can be deleted safely in the end.
async fn can_drop_made(state: &AppState, saved: &SavedPair, entry: &Entry, req: &Request) -> DbResult<()> {
    let cfg = &saved.0;
    if cfg.kind != DbKind::Mysql {
        return Ok(());
    }
    let db = target_db(cfg.kind, req, cfg, entry);
    let conn = state.open_saved(saved, in_db(cfg.kind, &db)).await?;
    let r = async {
        let rel = conn.relational()?.clone();
        restore::cant_drop_made(&*rel, cfg.kind, &cfg.id, &db, made(entry)).await
    }
    .await
    .map_err(restore::lock_wait);
    let _ = conn.base().close().await;
    match r? {
        Some(why) => Err(crate::error::DbError::query(tr!(BACKUP_UNDO_REFUSED, why = why)).with_code(CANT_DROP_MADE)),
        None => Ok(()),
    }
}

/// The code of an undo refused because what the restore made can't be deleted.
const CANT_DROP_MADE: &str = "BACKUP_UNDO_REFUSED";

/// Backs all of them up before the undo changes anything. Not bound by "back up before changes"
/// or its size limit: without this backup the undo doesn't run.
async fn save_made(state: &AppState, saved: &SavedPair, entry: &Entry, req: &Request, running: &AtomicBool) -> DbResult<Option<(Entry, Ends)>> {
    let (cfg, created) = (&saved.0, made(entry));
    let db = target_db(cfg.kind, req, cfg, entry);
    let names = created.iter().take(20).map(|c| c.rsplit(['.', ':']).next().unwrap_or(c).to_owned()).collect();
    let op = match cfg.kind {
        DbKind::Mongodb => Op::DropCollection,
        DbKind::Redis => Op::RedisWrite,
        _ => Op::DropTable,
    };
    let source = Source::BeforeChange { op, targets: names, statement: None, client: None, task: None };
    let ctx = before::Ctx { cfg, database: Some(db.as_str()).filter(|d| !d.is_empty()), source };
    let r = async {
        let conn = state.open_saved(saved, in_db(cfg.kind, &db)).await?;
        let r = async {
            let entry = match cfg.kind {
                DbKind::Mongodb => crate::backup::nosql::mongo_save_made(&state.backups, &ctx, &mongo_client(&conn)?, created, running).await,
                DbKind::Redis => return crate::backup::nosql::redis_save_made(&state.backups, &ctx, &**conn.key_value()?, created, running).await,
                _ => {
                    let rel = conn.relational()?.clone();
                    restore::save_made(&state.backups, &ctx, &*rel, &db, created, running).await
                }
            };
            Ok(entry?.map(|e| (e, Ends::new())))
        }
        .await;
        let _ = conn.base().close().await;
        r
    }
    .await;
    r.map_err(|e| say_stopped(e, false)).map_err(|e| if before::is_changed(&e) || e.code.as_deref() == Some("BACKUP_CANCELLED") { e } else { crate::error::DbError::query(tr!(BACKUP_UNDO_NOT_SAVED, error = e.message)).with_code("BACKUP_FAILED") })
}

/// Deletes them; `dropped`: their backup.
async fn drop_made(state: &AppState, saved: &SavedPair, entry: &Entry, req: &Request, (dropped, ends): &(Entry, Ends), running: &AtomicBool) -> Unmade {
    let (cfg, created) = (&saved.0, made(entry));
    let db = target_db(cfg.kind, req, cfg, entry);
    own(state, &cfg.id, None, Some(created.iter().map(|c| c.rsplit(['.', ':']).next().unwrap_or(c).to_owned()).collect()));
    let conn = match state.open_saved(saved, in_db(cfg.kind, &db)).await {
        Ok(c) => c,
        Err(e) => return Unmade::stopped(e),
    };
    let r = async {
        Ok::<_, crate::error::DbError>(match cfg.kind {
            DbKind::Mongodb => crate::backup::nosql::mongo_drop_made(&state.backups, &mongo_client(&conn)?, created, dropped, running).await,
            DbKind::Redis => crate::backup::nosql::redis_drop_made(&state.backups, &**conn.key_value()?, dropped, ends, running).await,
            kind => {
                let rel = conn.relational()?.clone();
                restore::drop_made(&state.backups, &*rel, kind, &db, created, dropped, running).await
            }
        })
    }
    .await
    .unwrap_or_else(Unmade::stopped);
    let _ = conn.base().close().await;
    state.forget_table_metas(&cfg.id);
    r
}

/// What a test runs between the backup of what an undo deletes and the deleting.
#[doc(hidden)]
pub type UndoHook = Arc<dyn Fn() -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> + Send + Sync>;

static BEFORE_UNDO_DROP: std::sync::Mutex<Vec<(String, UndoHook)>> = std::sync::Mutex::new(Vec::new());

/// Test hook, per connection. Nothing is set outside tests.
#[doc(hidden)]
pub fn set_before_undo_drop(conn_id: &str, hook: Option<UndoHook>) {
    let mut g = BEFORE_UNDO_DROP.lock().unwrap_or_else(|e| e.into_inner());
    g.retain(|(id, _)| id != conn_id);
    g.extend(hook.map(|h| (conn_id.to_owned(), h)));
}

async fn before_undo_drop(conn_id: &str) {
    let hook = BEFORE_UNDO_DROP.lock().unwrap_or_else(|e| e.into_inner()).iter().find(|(id, _)| id == conn_id).map(|(_, h)| h.clone());
    if let Some(h) = hook {
        h().await;
    }
}

/// The restore of a "before restore" backup.
fn undo_request(entry: &Entry, conn_id: &str, delete_new_rows: bool, confirm: Option<String>) -> DbResult<Request> {
    if !matches!(entry.source, Source::BeforeRestore { .. }) {
        return Err(crate::error::DbError::query(trs!(BACKUP_NOT_FOUND)));
    }
    Ok(Request {
        entry_id: entry.id.clone(),
        backup_conn_id: conn_id.to_owned(),
        conn_id: conn_id.to_owned(),
        database: entry.database.clone(),
        tables: entry.tables.iter().map(|t| match &t.schema {
            Some(s) => format!("{s}.{}", t.name),
            None => t.name.clone(),
        }).collect(),
        as_new: false,
        delete_new_rows,
        confirm,
        include_expired: true,
        confirm_rows: None,
        confirm_uncounted: false,
    })
}

/// `confirm_rows`: with `delete_new_rows`, the number of new rows the undo preview said would
/// go (what the user confirmed). Required, and checked against a fresh preview: a different
/// number (rows added or removed since) and nothing is changed.
pub async fn backup_undo_in(
    state: &AppState,
    conn_id: &str,
    before_id: &str,
    delete_new_rows: bool,
    confirm: Option<String>,
    confirm_rows: Option<u64>,
    confirm_uncounted: bool,
) -> DbResult<Outcome> {
    let entry = state.backups.store.find(conn_id, before_id)?;
    let mut req = undo_request(&entry, conn_id, delete_new_rows, confirm)?;
    (req.confirm_rows, req.confirm_uncounted) = (confirm_rows, confirm_uncounted);
    if delete_new_rows {
        req.confirm_rows = Some(confirm_rows.ok_or_else(|| {
            crate::error::DbError::query(trs!(BACKUP_CONFIRM_ROWS_MISSING)).with_code("BACKUP_CONFIRM_ROWS")
        })?);
    }
    // One reading of the settings for all of it: what has to be confirmed, the backups, what is
    // put back and what is deleted.
    let saved = state.saved(conn_id).await?;
    let running = state.backups.begin_run(conn_id)?;
    let r = undo_with(state, &saved, &entry, req, &running).await;
    state.backups.end_run(conn_id);
    r
}

async fn undo_with(state: &AppState, saved: &SavedPair, entry: &Entry, mut req: Request, running: &AtomicBool) -> DbResult<Outcome> {
    let mut preview = preview_with(state, saved, entry, &req, restore::Then::Restore).await?;
    let back = preview.tables.iter().any(|t| t.selected);
    let back_rows = restore::rows_to_delete(&preview);
    let (made, cant) = made_preview(state, saved, entry, &req).await?;
    preview.tables.extend(made.iter().cloned());
    restore::check_name(&req, &preview)?;
    if let Some(why) = &preview.refused {
        return Err(crate::error::DbError::query(why.clone()).with_code(restore::LINKED_NOT_SAVED));
    }
    if let Some(why) = cant {
        return Err(crate::error::DbError::query(why).with_code(CANT_DROP_MADE));
    }
    restore::check_rows_confirmed(&req, &preview)?;
    // Everything that goes whole is backed up before anything changes, what the restore below
    // puts back included.
    let dropped = if req.delete_new_rows && !made.is_empty() {
        can_drop_made(state, saved, entry, &req).await?;
        save_made(state, saved, entry, &req, running).await?
    } else {
        None
    };
    // (Looked at again by the restore: its part of the number confirmed.)
    req.confirm_rows = req.confirm_rows.map(|_| back_rows);
    let mut out = if back { restore_with(state, saved, entry, &req, running).await? } else { Outcome::default() };
    // (That went on to its end; what follows can be stopped.)
    state.backups.allow_stops(&saved.0.id);
    let Some(dropped) = dropped else {
        out.tables.extend(made.into_iter().filter(|t| t.method == restore::Method::Leave).map(|t| restore::TableDone { id: t.id, method: t.method, ..Default::default() }));
        return Ok(out);
    };
    after_backup(state);
    before_undo_drop(&saved.0.id).await;
    let Unmade { gone, kept, refused, error, unsure } = drop_made(state, saved, entry, &req, &dropped, running).await;
    let list = |ids: Vec<&str>| ids.join(trs!(BACKUP_CLAUSE_SEP));
    let left = || list(made.iter().map(|t| t.id.as_str()).filter(|id| !gone.iter().any(|(g, _)| g == id)).collect());
    let went = || list(gone.iter().map(|(id, _)| id.as_str()).collect());
    let (back_done, not_back) = back_said(back, &out);
    if let Some(mut e) = error {
        if e.code.as_deref() == Some("BACKUP_CANCELLED") {
            e.message = trs!(BACKUP_UNDO_YOU_STOPPED).to_owned();
        }
        let mut done: Vec<String> = back_done.into_iter().collect();
        if !gone.is_empty() {
            done.push(tr!(BACKUP_UNDO_DONE_DROPPED, tables = went()));
        }
        // Last: the interface goes on with where their values are (`data.notBack`).
        done.extend(not_back.clone());
        if done.is_empty() && !unsure {
            done.push(trs!(BACKUP_UNDO_DONE_NOTHING).to_owned());
        }
        let (e, done) = (super::design::apply_hint(e), done.join(" "));
        let mut x = crate::error::DbError::query(if unsure { tr!(BACKUP_UNDO_UNSURE, left = left(), error = e.message, done = done) } else { tr!(BACKUP_UNDO_STOPPED, left = left(), error = e.message, done = done) });
        (x.code, x.hint) = (e.code, e.hint);
        if not_back.is_some() {
            x = x.add_data(serde_json::json!({ "notBack": { "from": crate::backup::model::BackupName::from(entry) } }));
        }
        return Err(x);
    }
    if let Some(why) = refused {
        out.made_kept = Some(kept_said(&why, (!gone.is_empty()).then(went).as_deref(), &left(), back_done.or(not_back).as_deref()));
        out.tables.extend(made.iter().filter(|t| !gone.iter().any(|(g, _)| *g == t.id)).map(|t| restore::TableDone { id: t.id.clone(), method: restore::Method::Leave, ..Default::default() }));
    }
    out.dropped_id = Some(dropped.0.id);
    out.tables.extend(gone.into_iter().map(|(id, deleted)| restore::TableDone { id, method: restore::Method::Drop, deleted, ..Default::default() }));
    out.tables.extend(kept.into_iter().map(|(id, why)| restore::TableDone { id, method: restore::Method::Leave, why: Some(why), ..Default::default() }));
    Ok(out)
}

/// Keys named when an undo's writing back left some not written ([`not_written_back`]), as many
/// as a batch cut short names of those before it.
const NOT_BACK_NAMED: usize = 5;

/// What an undo that wrote back (`back`) says of it: back as it was before the restore, or (the
/// second) keys not written back ([`not_written_back`]).
fn back_said(back: bool, out: &Outcome) -> (Option<String>, Option<String>) {
    match back.then(|| not_written_back(out)) {
        Some(Some(said)) => (None, Some(said)),
        Some(None) => (Some(trs!(BACKUP_UNDO_DONE_BACK).to_owned()), None),
        None => (None, None),
    }
}

/// What an undo says when the writing back left keys not written, gone or maybe written in part
/// (a Redis server out of memory, an account that may not write some): how many, the first few
/// (those gone first), the server's answer for the first. Then what the restore changed is not
/// all back as it was, whichever database did it: `None` only when everything was written back.
fn not_written_back(out: &Outcome) -> Option<String> {
    let count: u64 = out.tables.iter().map(|t| t.lost_key_count).sum();
    if count == 0 {
        return None;
    }
    let mut listed: Vec<&restore::LostKey> = out.tables.iter().flat_map(|t| &t.lost_keys).collect();
    listed.sort_by_key(|k| std::cmp::Reverse((k.gone, k.partly)));
    let named: Vec<&str> = listed.iter().take(NOT_BACK_NAMED).map(|k| k.name.as_str()).collect();
    let more = count.saturating_sub(named.len() as u64);
    let keys = named.join(trs!(BACKUP_KEYS_SEP));
    let keys = if more > 0 { tr!(BACKUP_UNDO_BACK_LOST_MORE, keys = keys, count = more) } else { keys };
    let said = tr!(BACKUP_UNDO_BACK_LOST, count = count, keys = keys);
    Some(match listed.first() {
        Some(k) if !k.reason.is_empty() => crate::i18n::join_sentences(&said, &crate::i18n::as_sentence(tr!(BACKUP_UNDO_BACK_LOST_WHY, key = k.name, reason = k.reason), trs!(BACKUP_SENTENCE_END))),
        _ => said,
    })
}

/// What an undo whose deleting was refused as a whole says (`gone`: what went all the same):
/// why, what stays, then `back`, what became of what it wrote back.
fn kept_said(why: &str, gone: Option<&str>, left: &str, back: Option<&str>) -> String {
    match gone {
        None => tr!(BACKUP_UNDO_ALL_KEPT, why = why, tables = left, done = back.unwrap_or(trs!(BACKUP_UNDO_DONE_NOTHING))),
        Some(gone) => tr!(BACKUP_UNDO_PARTLY, why = why, gone = gone, left = left, done = back.unwrap_or("")),
    }
}

// ---------------------------------------------------------------------------------------
// The backup key
// ---------------------------------------------------------------------------------------

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct KeyState {
    /// The key is missing while old backups are there (they can't be opened, no new backup),
    /// or (`changed`) the keychain has another key than the one they were made with.
    pub lost: bool,
    /// The key in the keychain isn't the one the backups were made with.
    pub changed: bool,
    pub set_aside: Vec<crate::backup::store::SetAside>,
}

#[tauri::command]
pub async fn backup_key_state(state: State<'_, AppState>) -> DbResult<KeyState> {
    backup_key_state_in(&state).await
}

pub async fn backup_key_state_in(state: &AppState) -> DbResult<KeyState> {
    let b = state.backups.clone();
    crate::i18n::spawn_blocking(move || Ok(key_state(&b.store)))
        .await
        .map_err(|e| crate::error::DbError::internal(e.to_string()))?
}

fn key_state(s: &crate::backup::store::Store) -> KeyState {
    let changed = s.key_changed();
    KeyState { lost: changed || s.key_lost(), changed, set_aside: s.set_aside() }
}

/// "Open backups set aside with the current key": what opens goes back, the rest stays.
#[tauri::command]
pub async fn backup_recover_set_aside(state: State<'_, AppState>) -> DbResult<crate::backup::store::Recovered> {
    backup_recover_set_aside_in(&state).await
}

pub async fn backup_recover_set_aside_in(state: &AppState) -> DbResult<crate::backup::store::Recovered> {
    let b = state.backups.clone();
    crate::i18n::spawn_blocking(move || b.store.recover_set_aside())
        .await
        .map_err(|e| crate::error::DbError::internal(e.to_string()))?
}

/// "Set the old backups aside and start over" (only while the key is lost).
#[tauri::command]
pub async fn backup_start_over(state: State<'_, AppState>) -> DbResult<KeyState> {
    backup_start_over_in(&state).await
}

pub async fn backup_start_over_in(state: &AppState) -> DbResult<KeyState> {
    let b = state.backups.clone();
    crate::i18n::spawn_blocking(move || {
        if b.store.key_lost() {
            b.store.start_over(crate::store::history::now_ms())?;
        }
        Ok(key_state(&b.store))
    })
    .await
    .map_err(|e| crate::error::DbError::internal(e.to_string()))?
}

#[tauri::command]
pub async fn backup_set_aside_delete(state: State<'_, AppState>, name: String) -> DbResult<KeyState> {
    backup_set_aside_delete_in(&state, name).await
}

pub async fn backup_set_aside_delete_in(state: &AppState, name: String) -> DbResult<KeyState> {
    let b = state.backups.clone();
    crate::i18n::spawn_blocking(move || {
        b.store.delete_set_aside(&name)?;
        Ok(key_state(&b.store))
    })
    .await
    .map_err(|e| crate::error::DbError::internal(e.to_string()))?
}

// ---------------------------------------------------------------------------------------
// Snapshots, per-connection settings, usage
// ---------------------------------------------------------------------------------------

use crate::backup::policy::ConnPolicy;

/// "Take a snapshot now" (and the tests): runs in the caller's task; one per connection.
#[tauri::command]
pub async fn backup_snapshot_now(state: State<'_, AppState>, conn_id: String) -> DbResult<Entry> {
    backup_snapshot_now_in(&state, &conn_id).await
}

pub async fn backup_snapshot_now_in(state: &AppState, conn_id: &str) -> DbResult<Entry> {
    let cancel = state.backups.begin_run(conn_id)?;
    let r = crate::backup::snapshot::take(state, conn_id, true, &cancel).await;
    state.backups.end_run(conn_id);
    let at = crate::store::history::now_ms();
    match &r {
        Ok(_) => state.backups.policy.note_run(conn_id, at, true, None),
        Err(e) if !matches!(e.code.as_deref(), Some("BACKUP_CANCELLED" | crate::backup::snapshot::CHANGED)) => {
            state.backups.policy.note_run(conn_id, at, false, Some(error_code(e)))
        }
        Err(_) => {}
    }
    if r.is_ok() {
        after_backup(state);
    }
    r
}

/// Stops the snapshot / restore / undo running on a connection. `false`: it is at a step that
/// goes on to its end.
#[tauri::command]
pub fn backup_cancel(state: State<'_, AppState>, conn_id: String) -> bool {
    state.backups.cancel_run(&conn_id)
}

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PolicyView {
    pub policy: ConnPolicy,
    /// Made before 1.12.0 and never set: snapshots off, the one-time suggestion applies.
    pub legacy: bool,
    pub running: bool,
    /// The hosting provider recognised by host name (its built-in backups are described).
    pub provider: Option<crate::project::providers::Provider>,
    /// MySQL swaps the app stopped in the middle of and couldn't finish at start: which
    /// table, what is missing.
    pub unfinished: Vec<crate::backup::restore::Unfinished>,
    /// Swaps the clean-up at start finished, until their notice is closed.
    pub repaired: Vec<crate::backup::restore::Repaired>,
}

#[tauri::command]
pub async fn backup_policy_get(state: State<'_, AppState>, conn_id: String) -> DbResult<PolicyView> {
    Ok(backup_policy_get_in(&state, &conn_id).await)
}

pub async fn backup_policy_get_in(state: &AppState, conn_id: &str) -> PolicyView {
    let conn_id = conn_id.to_owned();
    let cfg = state.store.get(&conn_id).await.ok();
    let provider = cfg.as_ref().and_then(|c| {
        let host = c.host.as_deref().or(c.uri.as_deref().and_then(uri_host))?;
        crate::project::providers::detect(c.kind, host, c.port).map(|i| i.provider)
    });
    PolicyView {
        policy: state.backups.policy.get(&conn_id),
        legacy: state.backups.policy.is_legacy(&conn_id),
        running: state.backups.is_running(&conn_id),
        provider,
        unfinished: restore::unfinished(state, &conn_id).await,
        repaired: restore::repaired(&state.backups, &conn_id),
    }
}

/// The notice "finished at start" was closed: not shown again.
#[tauri::command]
pub async fn backup_dismiss_repaired(state: State<'_, AppState>, conn_id: String) -> DbResult<()> {
    restore::dismiss_repaired(&state.backups, &conn_id)
}

/// "Check again" for swaps the clean-up at start couldn't finish.
#[tauri::command]
pub async fn backup_retry_leftovers(state: State<'_, AppState>, conn_id: String) -> DbResult<Vec<restore::Unfinished>> {
    restore::retry_leftovers(&state, &conn_id).await
}

/// The host of a `mongodb://` / `mongodb+srv://` URI (first host of a list), for recognising
/// the provider; no parsing of anything else.
fn uri_host(uri: &str) -> Option<&str> {
    let rest = uri.split_once("://")?.1;
    let rest = rest.rsplit_once('@').map_or(rest, |(_, r)| r);
    let end = rest.find(['/', '?', ',', ':']).unwrap_or(rest.len());
    rest.get(..end).filter(|h| !h.is_empty())
}

#[tauri::command]
pub fn backup_policy_set(state: State<'_, AppState>, conn_id: String, policy: ConnPolicy) -> DbResult<()> {
    // The run record stays the app's.
    let old = state.backups.policy.get(&conn_id);
    let p = ConnPolicy { last_run_ms: old.last_run_ms, last_ok: old.last_ok, last_error: old.last_error, ..policy };
    state.backups.policy.set(&conn_id, p)
}

/// Space used, per connection (deleted connections included, by their last name).
#[tauri::command]
pub async fn backup_usage(state: State<'_, AppState>) -> DbResult<crate::backup::store::Usage> {
    backup_usage_in(&state).await
}

pub async fn backup_usage_in(state: &AppState) -> DbResult<crate::backup::store::Usage> {
    let names: std::collections::BTreeMap<String, String> =
        state.store.list().await.into_iter().map(|c| (c.id, c.name)).collect();
    let b = state.backups.clone();
    let limit = state.settings.get().backup.max_total_mb as u64 * 1024 * 1024;
    crate::i18n::spawn_blocking(move || {
        let policies = b.policy.all();
        let keep = move |c: &str| policies.get(c).map(|p| p.keep as usize);
        b.store.usage(&names, &keep, limit, crate::store::history::now_ms())
    })
        .await
        .map_err(|e| crate::error::DbError::internal(e.to_string()))?
}

/// The tables a script changes (structure sync), merged: data effect wins.
pub fn targets_of(kind: DbKind, statements: &[String], default_schema: Option<&str>) -> Vec<crate::backup::scope::Target> {
    let mut out: Vec<crate::backup::scope::Target> = Vec::new();
    for s in statements {
        let sc = crate::backup::scope::analyze(kind, s);
        for mut t in sc.targets {
            if kind == DbKind::Postgres && t.schema.is_none() {
                t.schema = Some(default_schema.unwrap_or("public").to_owned());
            }
            match out.iter_mut().find(|x| x.name == t.name && x.schema == t.schema) {
                Some(x) => {
                    if t.effect == crate::backup::scope::Effect::Data {
                        x.effect = t.effect;
                    }
                }
                None => out.push(t),
            }
        }
    }
    out
}

/// What the updates and deletes of one save group do to which rows.
fn grid_rows(kind: DbKind, database: Option<&str>, group: &super::edit::SaveGroup, meta: &crate::edit::TableMeta) -> before::GridRows {
    let key = group.key.clone().or_else(|| meta.key.as_ref().map(|k| k.columns.clone())).unwrap_or_default();
    use crate::backup::follow::Hit;
    use crate::edit::{Change, EditValue};
    use crate::transfer::value::XValue;
    use crate::value::Cell;
    let table = &group.table;
    let mut rows = Vec::new();
    let mut wanted = 0;
    for c in &group.changes {
        let (k, hit, set) = match c {
            Change::Update { key, set, .. } => (key, Hit::update(Some(set.iter().map(|s| s.column.clone()).collect())), set.as_slice()),
            Change::Delete { key } => (key, Hit::delete(), &[][..]),
            Change::Insert { .. } => continue,
        };
        // A binary key shown only as a preview can't be matched: the edit refuses it too.
        if matches!(c, Change::Update { set, .. } if set.is_empty()) {
            continue;
        }
        wanted += 1;
        let values: Option<Vec<XValue>> = key
            .iter()
            .map(|col| match k.iter().find(|v| &v.column == col).map(|v| &v.value)? {
                Cell::Null => Some(XValue::Null),
                Cell::Text(s) => Some(XValue::Text(s.clone())),
                Cell::Blob { blob } if blob.hex.len() == blob.len * 2 => crate::edit::decode_hex(&blob.hex).map(XValue::Bytes),
                Cell::Blob { .. } => None,
            })
            .collect();
        let Some(values) = values else { continue };
        let new_of = |col: &String| set.iter().find(|s| &s.column == col);
        let new_key = key
            .iter()
            .any(|k| new_of(k).is_some())
            .then(|| {
                key.iter()
                    .zip(&values)
                    .map(|(col, old)| match new_of(col).map(|s| &s.value) {
                        None => Some(old.clone()),
                        Some(EditValue::Text(t)) => Some(XValue::Text(t.clone())),
                        Some(_) => None,
                    })
                    .collect::<Option<Vec<_>>>()
            })
            .flatten();
        rows.push(before::GridRow { key: values, hit, new_key });
    }
    before::GridRows {
        t: Tbl {
            // The table the save writes to: on MySQL a query result can be another database's.
            database: match kind {
                DbKind::Mysql | DbKind::Sqlite if !table.database.is_empty() => table.database.clone(),
                _ => database.map(str::to_owned).unwrap_or_else(|| table.database.clone()),
            },
            schema: if kind == DbKind::Postgres { table.schema.clone().or_else(|| Some("public".into())) } else { None },
            name: table.name.clone(),
        },
        zoned: kind == DbKind::Mysql
            && meta.columns.iter().any(|c| key.contains(&c.name) && c.type_name.trim_start().to_ascii_lowercase().starts_with("timestamp")),
        inserts: group.changes.iter().any(|c| matches!(c, Change::Insert { .. })),
        key,
        rows,
        wanted,
    }
}

/// The backups of a grid save, and what the save is checked against before it is committed.
#[derive(Default)]
pub struct GridBackup {
    pub entries: Vec<Entry>,
    /// Backups replaced by another one whose files couldn't be deleted: still in the list.
    spare: Vec<String>,
    /// A group's backup has fewer rows than the save changes there.
    short: bool,
    /// SQLite: `total_changes()` after the backup; `None`: nothing to compare with (no rows
    /// backup, or whole tables too).
    base: Option<u64>,
    expect: Expect,
    /// The tables changed.
    tables: Vec<String>,
    plan: Plan,
}

impl GridBackup {
    fn ids(&self) -> Vec<String> {
        self.entries.iter().map(|e| e.id.clone()).chain(self.spare.iter().cloned()).collect()
    }

    /// The save doesn't happen: its backups are of no use.
    pub fn forget(&self, state: &AppState, conn_id: &str) {
        if !self.ids().is_empty() {
            state.backups.store.drop_unused(conn_id, &self.ids());
        }
    }

    /// It began and was undone (as far as its tables can be).
    pub fn undone(&self, state: &AppState, conn_id: &str) {
        let _ = state.backups.store.rolled_back(conn_id, &self.ids(), false);
    }

    /// After the save's statements (each changed exactly one row), before they are committed:
    /// every row they changed is in the backup. An error: roll back. `added`: rows inserted.
    pub async fn check(&self, rel: &Arc<dyn RelationalConnection>, kind: DbKind, added: u64) -> DbResult<()> {
        if self.short {
            return Err(before::failed(&self.plan, &crate::error::DbError::query(trs!(BACKUP_FEWER_ROWS)).with_code("BACKUP_FEWER_ROWS")));
        }
        let Some(base) = self.base else { return Ok(()) };
        let e = Expect { changes: self.expect.changes + added, ..self.expect };
        match check::unexpected(&**rel, kind, e, None, Some(base), &self.tables).await.map_err(stop_or)? {
            Some(n) => Err(before::more_rows(&self.plan, e.changes, n)),
            None => Ok(()),
        }
    }
}

/// Grid edits (table and query-result saves): backs up the rows about to be updated or
/// deleted, by their keys, and every row foreign keys delete or change with them (1.15.0),
/// inside the save's own transaction on `rel` (read FOR UPDATE). `groups`: each with its
/// table's metadata.
pub async fn before_rows(
    state: &AppState,
    info: &SessionInfo,
    rel: &Arc<dyn RelationalConnection>,
    database: Option<&str>,
    groups: &[(&super::edit::SaveGroup, &crate::edit::TableMeta)],
    choice: Choice,
) -> DbResult<GridBackup> {
    own(state, &info.conn_id, database, Some(groups.iter().map(|g| g.0.table.name.clone()).collect()));
    let cfg = state.still(&info.cfg).await?;
    if !state.backups.policy.get(&cfg.id).before_change {
        return Ok(GridBackup::default());
    }
    let mut out = GridBackup::default();
    let r = until_stopped(info, rel, before_rows_in(state, rel, &cfg, database, groups, choice, &mut out)).await;
    if info.stop_noted() || r.is_err() {
        out.forget(state, &cfg.id);
        return Err(if info.stop_noted() { stopped() } else { r.err().unwrap_or_else(stopped) });
    }
    Ok(out)
}

async fn before_rows_in(
    state: &AppState,
    rel: &Arc<dyn RelationalConnection>,
    cfg: &crate::store::config::ConnectionConfig,
    database: Option<&str>,
    groups: &[(&super::edit::SaveGroup, &crate::edit::TableMeta)],
    choice: Choice,
    out: &mut GridBackup,
) -> DbResult<()> {
    let choice = choice.beyond_lost();
    let cancel = AtomicBool::new(false);
    let limit = limit_bytes(state);
    let b = &state.backups;
    let mut whole = false;
    for (group, meta) in groups {
        let g = grid_rows(cfg.kind, database, group, meta);
        out.tables.push(g.t.name.clone());
        if g.wanted == 0 && !(g.inserts && cfg.kind == DbKind::Sqlite) {
            continue;
        }
        let failed = |e: crate::error::DbError| before::failed(&Plan { enabled: true, mode: Mode::Rows, ..Default::default() }, &e);
        let plan = Box::pin(before::plan_grid(cfg.kind, &**rel, &g, limit, false)).await.map_err(failed)?;
        let source = Source::BeforeChange {
            op: plan.op.unwrap_or(Op::GridEdit),
            targets: vec![group.table.name.clone()],
            statement: None,
            client: None,
            task: None,
        };
        let ctx = before::Ctx { cfg, database, source };
        out.tables.extend(plan.resolved.iter().map(|(t, _)| t.name.clone()));
        if plan.mode != Mode::None || g.wanted > 0 {
            out.plan = plan.clone();
        }
        match plan.mode {
            Mode::None => out.short |= g.wanted > 0,
            Mode::Unknown => return Err(before::decision_needed(&plan)),
            Mode::Tables if plan.needs_decision => return Err(before::decision_needed(&plan)),
            Mode::Tables => {
                whole = true;
                out.entries.push(before::capture_tables_in_tx(b, &ctx, &**rel, &plan.resolved, &cancel).await.map_err(|e| before::failed(&plan, &e))?);
            }
            Mode::Rows => {
                let Some(job) = &plan.job else {
                    out.short = true;
                    continue;
                };
                // Only the rows edited: as many as the grid holds, no limit. With the ones
                // foreign keys take along: the limit, unless "only these rows" was chosen.
                let cap = (job.graph.is_some() && choice == Choice::Auto).then_some(limit);
                let mut made = match Box::pin(before::capture_rows(b, &ctx, &**rel, job, cap, &cancel)).await {
                    Ok(c) => Some(c),
                    Err(e) if e.code.as_deref() == Some("BACKUP_TOO_BIG") => return Err(before::over_limit(&plan)),
                    Err(e) => return Err(before::failed(&plan, &e)),
                };
                if cfg.kind == DbKind::Postgres {
                    if let Some(c) = made.take_if(|c| c.expect.named < g.wanted as u64) {
                        // Rows of a partitioned table (or one others inherit from) are in
                        // those tables.
                        if b.store.delete(&cfg.id, std::slice::from_ref(&c.entry.id)).is_err() {
                            out.spare.push(c.entry.id);
                        }
                        made = partition_rows(state, &ctx, rel, job, &g.t, &cancel)
                            .await
                            .map_err(|e| if e.code.as_deref() == Some("BACKUP_DECISION") { e } else { before::failed(&plan, &e) })?;
                    }
                }
                let expect = made.as_ref().map(|c| c.expect).unwrap_or_default();
                out.entries.extend(made.map(|c| c.entry));
                // A row that isn't there any more fails the save on its own, with its own
                // message; if the save finds them all, the backup is what's wrong.
                out.short |= expect.named != g.wanted as u64;
                out.expect.named += expect.named;
                out.expect.changes += expect.changes;
            }
        }
    }
    if !whole && !out.entries.is_empty() {
        out.base = check::total_changes(&**rel, cfg.kind).await.map_err(|e| before::failed(&out.plan, &e))?;
    }
    Ok(())
}

/// [`before_rows`] when the table named holds fewer rows than edited: the same keys in every
/// table that is a partition of it or inherits from it.
async fn partition_rows(
    state: &AppState,
    ctx: &before::Ctx<'_>,
    rel: &Arc<dyn RelationalConnection>,
    job: &crate::backup::follow::Job,
    t: &Tbl,
    cancel: &AtomicBool,
) -> DbResult<Option<before::Captured>> {
    let members = crate::backup::follow::pg_family(&**rel, &t.database, t).await?;
    // Read one by one, so each partition's own row level security counts.
    if let Some(m) = members.iter().find(|m| m.t != *t && m.hidden()) {
        let why = Some(before::Why::CascadeHidden { table: m.t.display() });
        return Err(before::decision_needed(&Plan { enabled: true, mode: Mode::Unknown, why, needs_decision: true, ..Default::default() }));
    }
    let members: Vec<Tbl> = members.into_iter().filter(|m| m.relkind == "r").map(|m| m.t).collect();
    let mut job = job.clone();
    let seeds = std::mem::take(&mut job.seeds);
    let moved = std::mem::take(&mut job.moved);
    for m in &members {
        job.seeds.extend(seeds.iter().map(|s| crate::backup::follow::Seed { t: m.clone(), ..s.clone() }));
        // Where the row goes isn't known once its key changes (another partition): only a
        // plain table keeps it.
        if members.len() == 1 {
            job.moved.extend(moved.iter().map(|(_, x)| (m.clone(), x.clone())));
        }
    }
    if job.seeds.is_empty() {
        return Ok(None);
    }
    Box::pin(before::capture_rows(&state.backups, ctx, &**rel, &job, None, cancel)).await.map(Some)
}

/// What a grid save takes along through foreign keys, for its preview: one plan per group,
/// rows counted (within a time limit). Nothing is locked or changed.
#[tauri::command]
pub async fn backup_plan_rows(state: State<'_, AppState>, session_id: String, database: Option<String>, groups: Vec<super::edit::SaveGroup>) -> DbResult<Vec<Plan>> {
    backup_plan_rows_in(&state, &session_id, database.as_deref(), &groups).await
}

pub async fn backup_plan_rows_in(state: &AppState, session_id: &str, database: Option<&str>, groups: &[super::edit::SaveGroup]) -> DbResult<Vec<Plan>> {
    let (conn, info) = state.session_entry(session_id).await?;
    let rel = conn.relational()?.clone();
    // As in `backup_plan_in`: the save's preview counts in a savepoint of its own.
    let _turn = super::query::turn(&info, &rel).await?;
    let r = stoppable_plan(&info, &rel, plan_rows_in(state, &info, &rel, database, groups)).await;
    match rel.gone() {
        Some(e) => Err(super::query::with_tx_or_lost(state, session_id, &info, &rel, e).await),
        None => r,
    }
}

async fn plan_rows_in(state: &AppState, info: &SessionInfo, rel: &Arc<dyn RelationalConnection>, database: Option<&str>, groups: &[super::edit::SaveGroup]) -> DbResult<Vec<Plan>> {
    let cfg = state.store.get(&info.conn_id).await?;
    if !state.backups.policy.get(&cfg.id).before_change || rel.tx_status() == TxStatus::Failed {
        return Ok(groups.iter().map(|_| Plan::off()).collect());
    }
    let db = database.map(str::to_owned).filter(|d| !d.is_empty()).or_else(|| info.database.clone());
    let mut out = Vec::new();
    for g in groups {
        // "Stop": the next table isn't planned.
        if info.stop_noted() {
            return Err(stopped());
        }
        let rows = grid_rows(cfg.kind, db.as_deref(), g, &rel.table_meta(&g.table).await?);
        out.push(Box::pin(before::plan_grid(cfg.kind, &**rel, &rows, limit_bytes(state), true)).await?);
    }
    Ok(out)
}

// ---------------------------------------------------------------------------------------
// MongoDB and Redis writes
// ---------------------------------------------------------------------------------------

const MONGO_WRITES: &[&str] = &[
    "deleteOne", "deleteMany", "remove", "updateOne", "updateMany", "update", "replaceOne",
    "findOneAndDelete", "findOneAndUpdate", "findOneAndReplace", "findAndModify", "bulkWrite",
    "drop", "renameCollection",
];

fn mongo_plan(colls: &[(String, String, Option<u64>)], op: Op, limit: u64) -> Plan {
    let total: u64 = colls.iter().filter_map(|(_, _, b)| *b).sum();
    let unknown = colls.iter().any(|(_, _, b)| b.is_none());
    Plan {
        enabled: true,
        mode: Mode::Tables,
        op: Some(op),
        tables: colls
            .iter()
            .map(|(db, c, b)| crate::backup::before::PlanTable { schema: Some(db.clone()), name: c.clone(), bytes: *b, ..Default::default() })
            .collect(),
        total_bytes: Some(total),
        limit_bytes: limit,
        too_big: total > limit,
        size_unknown: unknown,
        needs_decision: total > limit || unknown,
        ..Default::default()
    }
}

/// The backup before a MongoDB query-tab statement that deletes, updates or drops: the
/// whole collection(s), on a connection of its own. `Ok(None)`: not a write we back up, or
/// skipped.
pub async fn before_mongo(
    state: &AppState,
    by: By<'_>,
    database: &str,
    statement: &str,
    choice: Choice,
) -> DbResult<Option<Entry>> {
    use crate::drivers::mongodb::shell::{parse_statement, Statement};
    let Ok(st) = parse_statement(statement) else { return Ok(None) };
    let (db, colls, op): (String, Option<Vec<String>>, Op) = match &st {
        Statement::Collection { db, collection, call, .. } if MONGO_WRITES.contains(&call.name.as_str()) => (
            db.clone().unwrap_or_else(|| database.to_owned()),
            Some(vec![collection.clone()]),
            if call.name == "drop" { Op::DropCollection } else { Op::MongoWrite },
        ),
        Statement::Database { db, call } if call.name == "dropDatabase" => {
            (db.clone().unwrap_or_else(|| database.to_owned()), None, Op::DropCollection)
        }
        _ => return Ok(None),
    };
    backup_colls(state, by, &db, colls, op, Some(statement.to_owned()), choice).await
}

/// The backup of whole collections (`None`: every collection of `db`) before they change:
/// a console write, an import that empties or updates them.
pub async fn backup_colls(
    state: &AppState,
    by: By<'_>,
    db: &str,
    colls: Option<Vec<String>>,
    op: Op,
    statement: Option<String>,
    choice: Choice,
) -> DbResult<Option<Entry>> {
    let choice = choice.beyond_lost();
    let db = db.to_owned();
    let cfg = by.cfg();
    own(state, &cfg.id, Some(&db), colls.clone());
    if choice == Choice::Skip || !state.backups.policy.get(&cfg.id).before_change {
        return Ok(None);
    }
    let conn = by.open(state, None).await?;
    let r = async {
        let client = mongo_client(&conn)?;
        let names = match colls {
            Some(c) => c,
            None => crate::backup::nosql::list_colls(&client, &db).await?,
        };
        // Not being able to tell isn't "nothing there": the write doesn't run without a word.
        let existing = crate::backup::nosql::list_colls(&client, &db)
            .await
            .map_err(|e| before::failed(&Plan { enabled: true, mode: Mode::Tables, op: Some(op), ..Default::default() }, &e))?;
        let names: Vec<String> = names.into_iter().filter(|n| existing.contains(n)).collect();
        if names.is_empty() {
            return Ok(None);
        }
        let mut sized = Vec::new();
        for n in &names {
            let s = client
                .database(&db)
                .run_command(mongodb::bson::doc! { "collStats": n })
                .await
                .ok()
                .and_then(|d| d.get("size").and_then(|v| v.as_i64().or_else(|| v.as_i32().map(i64::from)).or_else(|| v.as_f64().map(|f| f as i64))))
                .map(|b| b.max(0) as u64);
            sized.push((db.clone(), n.clone(), s));
        }
        let plan = mongo_plan(&sized, op, limit_bytes(state));
        if plan.needs_decision && choice == Choice::Auto {
            return Err(before::decision_needed(&plan));
        }
        let source = Source::BeforeChange { op, targets: names.clone(), statement: statement.as_deref().map(|s| shorten(cfg.kind, s)), client: None, task: None };
        let ctx = before::Ctx { cfg, database: Some(&db), source };
        let list: Vec<(String, bool)> = names.into_iter().map(|n| (n, false)).collect();
        let cancel = AtomicBool::new(false);
        crate::backup::nosql::capture_colls(&state.backups, &ctx, &client, &db, &list, &cancel)
            .await
            .map(Some)
            .map_err(|e| before::failed(&plan, &e))
    }
    .await;
    let _ = conn.base().close().await;
    if matches!(r, Ok(Some(_))) {
        after_backup(state);
    }
    r
}

/// The `_id`s of the documents a save changes or deletes, and what it does to them.
fn changed_ids(cmds: &[crate::drivers::mongodb::edit::DocCommand]) -> (Vec<mongodb::bson::Bson>, Op) {
    use crate::drivers::mongodb::edit::Command;
    let mut op = Op::GridDelete;
    let ids = cmds
        .iter()
        .filter_map(|c| match &c.command {
            Command::Update { id, .. } => {
                op = Op::GridEdit;
                Some(id.clone())
            }
            Command::Delete { id, .. } => Some(id.clone()),
            Command::Insert { .. } => None,
        })
        .collect();
    (ids, op)
}

/// The plan of a document save. `op` is [`Op::MongoWrite`]: with rows mode it means documents.
fn docs_plan(db: &str, collection: &str, rows: Option<u64>, bytes: Option<u64>, limit: u64) -> Plan {
    let too_big = bytes.is_some_and(|b| b > limit);
    Plan {
        enabled: true,
        mode: Mode::Rows,
        op: Some(Op::MongoWrite),
        tables: vec![before::PlanTable { schema: Some(db.to_owned()), name: collection.to_owned(), bytes, rows, ..Default::default() }],
        total_bytes: bytes,
        limit_bytes: limit,
        too_big,
        rows_available: too_big,
        needs_decision: too_big,
        ..Default::default()
    }
}

/// Document edits (collection pages and query results, 1.15.0): backs up the documents about
/// to be changed or deleted, read from the server again by `_id`. `Ok(None)`: nothing to back
/// up (only new documents, or the documents are gone), turned off, or skipped.
pub async fn before_docs(
    state: &AppState,
    info: &SessionInfo,
    client: &mongodb::Client,
    database: &str,
    collection: &str,
    cmds: &[crate::drivers::mongodb::edit::DocCommand],
    choice: Choice,
) -> DbResult<Option<Entry>> {
    let choice = choice.beyond_lost();
    use crate::backup::docs::{self, Captured, CollKind};
    own(state, &info.conn_id, Some(database), Some(vec![collection.to_owned()]));
    let (ids, op) = changed_ids(cmds);
    if ids.is_empty() || choice == Choice::Skip || !state.backups.policy.get(&info.conn_id).before_change {
        return Ok(None);
    }
    let limit = limit_bytes(state);
    let failed = |e: crate::error::DbError| before::failed(&docs_plan(database, collection, Some(ids.len() as u64), None, limit), &e);
    let cancel = AtomicBool::new(false);
    let mut work = Box::pin(async {
        // A view can't be written to: the server refuses the save, nothing changes.
        if docs::coll_kind(client, database, collection).await.is_ok_and(|k| k == CollKind::View) {
            return Ok(None);
        }
        let cfg = state.still(&info.cfg).await?;
        let source = Source::BeforeChange { op, targets: vec![collection.to_owned()], statement: None, client: None, task: None };
        let ctx = before::Ctx { cfg: &cfg, database: Some(database), source };
        let cap = (choice == Choice::Auto).then_some(limit);
        match docs::capture_docs(&state.backups, &ctx, client, database, collection, &ids, cap, &cancel).await.map_err(failed)? {
            Captured::Nothing => Ok(None),
            Captured::Saved(e) => Ok(Some(*e)),
            Captured::TooBig => {
                let size = docs::size_of(client, database, collection, &ids).await;
                let mut plan = docs_plan(database, collection, size.map(|s| s.0), size.map(|s| s.1), limit);
                (plan.too_big, plan.rows_available, plan.needs_decision) = (true, true, true);
                Err(before::decision_needed(&plan))
            }
        }
    });
    loop {
        tokio::select! {
            r = &mut work => {
                if matches!(r, Ok(Some(_))) {
                    after_backup(state);
                }
                return r;
            }
            // "Stop": the backup is given up (its file goes with it), the save doesn't run.
            _ = tokio::time::sleep(std::time::Duration::from_millis(150)) => {
                if info.stop_noted() {
                    return Err(stopped());
                }
            }
        }
    }
}

/// What a document save backs up first, for its preview: how many documents, and whether it
/// will ask (over the limit). Nothing is changed.
#[tauri::command]
pub async fn backup_plan_docs(
    state: State<'_, AppState>,
    session_id: String,
    database: String,
    collection: String,
    changes: Vec<crate::drivers::mongodb::edit::DocChange>,
) -> DbResult<Plan> {
    backup_plan_docs_in(&state, &session_id, &database, &collection, &changes).await
}

pub async fn backup_plan_docs_in(
    state: &AppState,
    session_id: &str,
    database: &str,
    collection: &str,
    changes: &[crate::drivers::mongodb::edit::DocChange],
) -> DbResult<Plan> {
    use crate::backup::docs::{self, CollKind};
    let (ids, _) = changed_ids(&crate::drivers::mongodb::edit::plan(collection, changes)?);
    let (conn, info) = state.session_entry(session_id).await?;
    if !state.backups.policy.get(&info.conn_id).before_change {
        return Ok(Plan::off());
    }
    let nothing = || Plan { enabled: true, limit_bytes: limit_bytes(state), ..Default::default() };
    if ids.is_empty() {
        return Ok(nothing());
    }
    let client = mongo_client(&conn)?;
    if docs::coll_kind(&client, database, collection).await.is_ok_and(|k| k == CollKind::View) {
        return Ok(nothing());
    }
    let size = docs::size_of(&client, database, collection, &ids).await;
    // Not counted: as many as the save names.
    Ok(docs_plan(database, collection, Some(size.map_or(ids.len() as u64, |s| s.0)), size.map(|s| s.1), limit_bytes(state)))
}

/// Keys a Redis console line writes: `None` = the whole database (FLUSHDB), `Some(empty)` =
/// nothing to back up.
fn redis_targets(args: &[Vec<u8>]) -> Option<Vec<Vec<u8>>> {
    let Some((cmd, rest)) = args.split_first() else { return Some(Vec::new()) };
    let name = String::from_utf8_lossy(cmd).to_ascii_uppercase();
    match name.as_str() {
        "FLUSHDB" | "FLUSHALL" => None,
        "DEL" | "UNLINK" => Some(rest.to_vec()),
        "MSET" | "MSETNX" => Some(rest.iter().step_by(2).cloned().collect()),
        "RENAME" | "RENAMENX" | "COPY" | "SMOVE" | "LMOVE" | "RPOPLPUSH" => Some(rest.iter().take(2).cloned().collect()),
        _ => Some(rest.first().cloned().into_iter().collect()),
    }
}

/// The backup before a Redis write (console line or key editor): the keys it touches, or
/// the whole database for FLUSHDB (every database for FLUSHALL).
#[allow(clippy::too_many_arguments)] // the key editor's and the console's calls differ
pub async fn before_redis(
    state: &AppState,
    cfg: &crate::store::config::ConnectionConfig,
    kv: &Arc<dyn crate::drivers::KeyValueConnection>,
    db: u32,
    keys: Option<Vec<Vec<u8>>>,
    all_dbs: bool,
    op: Op,
    statement: Option<String>,
    choice: Choice,
) -> DbResult<Option<Entry>> {
    let choice = choice.beyond_lost();
    own(state, &cfg.id, None, (!all_dbs).then(|| vec![format!("db{db}")]));
    if choice == Choice::Skip || !state.backups.policy.get(&cfg.id).before_change {
        return Ok(None);
    }
    let cancel = AtomicBool::new(false);
    let dbs: Vec<u32> = if all_dbs {
        kv.databases().await?.into_iter().filter(|d| d.keys > 0).map(|d| d.index).collect()
    } else {
        vec![db]
    };
    if let Some(k) = &keys {
        if k.is_empty() {
            return Ok(None);
        }
    }
    let plan = Plan { enabled: true, mode: if keys.is_some() { Mode::Rows } else { Mode::Tables }, op: Some(op), ..Default::default() };
    if keys.is_none() {
        let total: u64 = kv.databases().await?.iter().filter(|d| dbs.contains(&d.index)).map(|d| d.keys).sum();
        if total > 1_000_000 && choice == Choice::Auto {
            return Err(before::decision_needed(&Plan { too_big: true, needs_decision: true, ..plan }));
        }
    }
    let targets = keys.as_ref().map(|k| k.iter().take(20).map(|x| String::from_utf8_lossy(x).into_owned()).collect()).unwrap_or_default();
    let source = Source::BeforeChange { op, targets, statement, client: None, task: None };
    let ctx = before::Ctx { cfg, database: None, source };
    let r = crate::backup::nosql::capture_keys(&state.backups, &ctx, &**kv, &dbs, keys.as_deref(), &cancel)
        .await
        .map(Some)
        .map_err(|e| before::failed(&plan, &e));
    if r.is_ok() {
        after_backup(state);
    }
    r
}

/// [`before_redis`] for a console line.
pub async fn before_redis_line(
    state: &AppState,
    cfg: &crate::store::config::ConnectionConfig,
    kv: &Arc<dyn crate::drivers::KeyValueConnection>,
    db: u32,
    line: &str,
    choice: Choice,
) -> DbResult<Option<Entry>> {
    let check = kv.check_command(line).await?;
    if !check.write {
        return Ok(None);
    }
    let Ok(args) = crate::drivers::redis::split_args(line) else { return Ok(None) };
    let all = check.name == "FLUSHALL";
    let keys = redis_targets(&args);
    let op = if keys.is_none() { Op::FlushDb } else { Op::RedisWrite };
    before_redis(state, cfg, kv, db, keys, all, op, Some(shorten(DbKind::Redis, line)), choice).await
}

/// [`before_redis`] for a key editor write: the key(s) it names.
pub fn redis_op_keys(op: &crate::drivers::keyvalue::WriteOp) -> Vec<Vec<u8>> {
    let v = serde_json::to_value(op).unwrap_or_default();
    let mut out = Vec::new();
    let mut take = |x: &serde_json::Value| {
        if let Ok(k) = serde_json::from_value::<crate::drivers::keyvalue::KvBytes>(x.clone()) {
            if let Ok(b) = k.to_vec() {
                out.push(b);
            }
        }
    };
    if let Some(obj) = v.as_object() {
        for f in ["key", "newKey", "new_key"] {
            if let Some(x) = obj.get(f) {
                take(x);
            }
        }
        if let Some(arr) = obj.get("keys").and_then(|x| x.as_array()) {
            for x in arr {
                take(x);
            }
        }
    }
    out
}

// ---------------------------------------------------------------------------------------
// Agent writes (after the owner approved)
// ---------------------------------------------------------------------------------------

/// The plan shown in the approval window (SQL databases; MongoDB / Redis get the operation
/// only). Best effort: `None` when it can't be worked out.
pub async fn agent_plan(state: &AppState, cfg: &crate::store::config::ConnectionConfig, db: Option<&str>, statement: &str) -> Option<Plan> {
    if !state.backups.policy.get(&cfg.id).before_change {
        return Some(Plan { enabled: false, ..Default::default() });
    }
    match cfg.kind {
        DbKind::Postgres | DbKind::Mysql | DbKind::Sqlite => {
            let conn = By::Open(cfg).open(state, db).await.ok()?;
            let r = async {
                let rel = conn.relational().ok()?.clone();
                // Not the connection that runs the statement: nothing is asked of the server.
                let scope = before::scope_apart(cfg.kind, &*rel, statement).await.ok()?;
                before::plan_scoped(&state.backups, cfg, &*rel, db, scope, false, limit_bytes(state), true).await.ok()
            }
            .await;
            let _ = conn.base().close().await;
            r
        }
        _ => None,
    }
}

/// Backs up before an approved agent write. `Ok(Some(id))`: the backup; `Ok(None)`: nothing
/// to back up (or switched off / skipped by the owner). An error means: don't run it.
pub async fn before_agent(
    state: &AppState,
    cfg: &crate::store::config::ConnectionConfig,
    db: Option<&str>,
    statement: &str,
    client: &str,
    choice: Choice,
) -> DbResult<Option<AgentBackup>> {
    // Off or skipped: Mongo / Redis still go through their hooks, which note the change.
    let skip = choice == Choice::Skip || !state.backups.policy.get(&cfg.id).before_change;
    let choice = if skip { Choice::Skip } else { choice };
    let mut sel = None;
    let mut job = None;
    let entry = match cfg.kind {
        DbKind::Postgres | DbKind::Mysql | DbKind::Sqlite => {
            let scope = crate::backup::scope::analyze(cfg.kind, statement);
            if scope.harmless() && scope.calls.is_empty() && (skip || scope.inserts.is_empty()) {
                return Ok(None);
            }
            if skip {
                // No connection to look the functions up: a call counts as "can't tell".
                if scope.unknown.is_some() || !scope.calls.is_empty() || scope.targets.is_empty() {
                    crate::backup::drift::note_unknown_bg(&state.backups, &cfg.id, db);
                } else {
                    own(state, &cfg.id, db, Some(scope.targets.iter().map(|t| t.name.clone()).collect()));
                }
                return Ok(None);
            }
            let conn = By::Open(cfg).open(state, db).await?;
            let r = async {
                let rel = conn.relational()?.clone();
                // Not the connection that runs the statement: nothing is asked of the server.
                let scope = before::scope_apart(cfg.kind, &*rel, statement).await?;
                if !own_statement(state, &cfg.id, cfg.kind, &*rel, db, &scope).await {
                    return Ok(None);
                }
                let plan = before::plan_scoped(&state.backups, cfg, &*rel, db, scope.clone(), false, limit_bytes(state), false).await?;
                sel = plan.rows.clone();
                job = plan.job.clone();
                let source = Source::BeforeChange {
                    op: Op::Agent,
                    targets: scope.targets.iter().map(|t| t.name.clone()).collect(),
                    statement: Some(shorten(cfg.kind, statement)),
                    client: Some(client.to_owned()),
                    task: None,
                };
                let g = Box::pin(run_plan(state, By::Open(cfg), &rel, db, plan, choice, source, false)).await?;
                if let Some(g) = &g {
                    if g.own_tx {
                        // The rows are in the backup; the write itself runs in its own transaction.
                        let _ = rel.execute("ROLLBACK", 0).await;
                    }
                }
                Ok::<Option<Entry>, crate::error::DbError>(g.and_then(|g| g.entry))
            }
            .await;
            let _ = conn.base().close().await;
            r?
        }
        DbKind::Mongodb => before_mongo(state, By::Open(cfg), db.unwrap_or("test"), statement, choice).await?,
        DbKind::Redis if skip => {
            // No connection needed just to note it: every key of the database could change.
            own(state, &cfg.id, None, db.and_then(|d| d.parse::<u32>().ok()).map(|d| vec![format!("db{d}")]));
            None
        }
        DbKind::Redis => {
            let conn = By::Open(cfg).open(state, None).await?;
            let r = async {
                let kv = conn.key_value()?.clone();
                before_redis_line(state, cfg, &kv, db.and_then(|d| d.parse().ok()).unwrap_or(0), statement, choice).await
            }
            .await;
            let _ = conn.base().close().await;
            r?
        }
    };
    if entry.is_some() {
        after_backup(state);
    }
    Ok(entry.map(|entry| AgentBackup { entry, sel, job }))
}

/// The backup before an approved agent write, and what the agent's transaction checks
/// against it.
pub struct AgentBackup {
    pub entry: Entry,
    /// The statement's WHERE (tables backed up in rows mode).
    pub sel: Option<crate::backup::scope::RowSel>,
    /// What rows mode backed up, foreign keys followed (1.15.0).
    pub job: Option<Box<crate::backup::follow::Job>>,
}

/// Agent writes: in the agent's transaction, right before its statement. Locks the rows it
/// will change and checks each is in the backup (made just before on the owner's own
/// connection). `false`: rows the backup doesn't have (the caller rolls back, backs up again
/// and tries once more).
pub async fn agent_covered(state: &AppState, rel: &dyn RelationalConnection, kind: DbKind, b: &AgentBackup) -> DbResult<bool> {
    Ok(agent_expects(state, rel, kind, b).await?.is_some())
}

/// [`agent_covered`], with what the statement is checked against after it ran
/// ([`agent_changed_more`]). `None`: not covered.
pub async fn agent_expects(state: &AppState, rel: &dyn RelationalConnection, kind: DbKind, b: &AgentBackup) -> DbResult<Option<AgentExpect>> {
    if !matches!(kind, DbKind::Postgres | DbKind::Mysql | DbKind::Sqlite) || b.entry.tables.iter().all(|t| t.structure_only) {
        return Ok(Some(AgentExpect::default()));
    }
    let recs = crate::backup::restore::read_tables(&state.backups, &b.entry)?;
    // Keys with a time in them were backed up in UTC.
    let timed = recs.iter().any(|r| r.columns.iter().any(|c| (r.key.is_empty() || r.key.contains(&c.name)) && crate::backup::follow::is_timestamp(kind, c)));
    let zone = if timed { before::mysql_zone(rel).await? } else { None };
    let r = Box::pin(agent_expects_in(state, rel, kind, b, recs, zone.is_some())).await;
    before::mysql_zone_back(kind, rel, zone).await;
    r
}

async fn agent_expects_in(
    state: &AppState,
    rel: &dyn RelationalConnection,
    kind: DbKind,
    b: &AgentBackup,
    recs: Vec<crate::backup::format::TableRec>,
    zoned: bool,
) -> DbResult<Option<AgentExpect>> {
    // Rows: the same rows found again (and locked), foreign keys followed, each in the backup.
    let Some(job) = &b.job else {
        if zoned {
            rel.execute("SET time_zone = '+00:00'", 0).await?;
        }
        let missing = crate::backup::restore::uncovered_rows(&state.backups, rel, kind, &b.entry, b.sel.as_ref()).await?;
        return Ok(missing.is_empty().then(AgentExpect::default));
    };
    let mut job = job.clone();
    job.to_utc = zoned;
    for t in job.tables() {
        if !job.recs.iter().any(|(x, _)| x == &t) {
            if let Some(r) = recs.iter().find(|r| r.name == t.name && r.schema == t.schema) {
                job.recs.push((t, r.clone()));
            }
        }
    }
    let cancel = AtomicBool::new(false);
    let budget = crate::backup::follow::Budget { bytes: None, rows: None, deadline: None, cancel: &cancel };
    let found = Box::pin(crate::backup::follow::collect(rel, kind, &job, true, &budget)).await?;
    if !crate::backup::restore::covers(&state.backups, rel, kind, &b.entry, &found).await? {
        return Ok(None);
    }
    Ok(Some(AgentExpect {
        rows: Some(Expect { named: found.iter().map(|f| f.named_rows()).sum(), changes: found.iter().map(|f| f.changes()).sum() }),
        base: check::total_changes(rel, kind).await?,
        tables: found.iter().map(|f| f.t.name.clone()).collect(),
    }))
}

/// What an agent's statement may change, read in its transaction right before it.
#[derive(Debug, Default)]
pub struct AgentExpect {
    /// `None`: whole tables are backed up, nothing to compare.
    rows: Option<Expect>,
    base: Option<u64>,
    tables: Vec<String>,
}

/// After the agent's statement, before its COMMIT: it changed more rows than the backup has
/// (the caller rolls back).
pub async fn agent_changed_more(rel: &dyn RelationalConnection, kind: DbKind, e: &AgentExpect, affected: Option<u64>) -> DbResult<bool> {
    match e.rows {
        Some(x) => Ok(check::unexpected(rel, kind, x, affected, e.base, &e.tables).await?.is_some()),
        None => Ok(false),
    }
}

// ---------------------------------------------------------------------------------------
// Outside changes
// ---------------------------------------------------------------------------------------

use crate::backup::drift::{self, Baseline, Report};

/// Compares the database with what was recorded last time (on connect, in the background).
/// `None`: first time, nothing changed, or it took too long (tried again next time).
#[tauri::command]
pub async fn backup_drift_check(state: State<'_, AppState>, conn_id: String, database: Option<String>) -> DbResult<Option<Report>> {
    backup_drift_check_in(&state, &conn_id, database.as_deref()).await
}

pub async fn backup_drift_check_in(state: &AppState, conn_id: &str, database: Option<&str>) -> DbResult<Option<Report>> {
    let cfg = state.store.get(conn_id).await?;
    let db = database.filter(|d| !d.is_empty()).map(str::to_owned).or_else(|| cfg.database.clone().filter(|d| !d.is_empty()));
    if cfg.kind == DbKind::Mysql && db.is_none() {
        return Ok(None);
    }
    let stop = state.backups.drift_running.start(conn_id, db.as_deref().unwrap_or_default());
    let read = drift_read(state, conn_id, cfg.kind, db.as_deref(), &stop).await;
    state.backups.drift_running.end(conn_id, &stop);
    let Some((name, tables)) = read? else { return Ok(None) };
    let now = Baseline { format: 1, at_ms: crate::store::history::now_ms(), database: name, tables };
    let b = state.backups.clone();
    let id = conn_id.to_owned();
    crate::i18n::spawn_blocking(move || drift::check(&b, &id, now))
        .await
        .map_err(|e| crate::error::DbError::internal(e.to_string()))?
}

/// What is there now, read on a connection of its own. `None`: past the time limit, or stopped
/// (disconnected, a newer check). The statement still running is then cancelled on the server:
/// until 1.18.0 the app only stopped waiting for it, and a count of a locked table stayed there
/// waiting for the lock.
async fn drift_read(state: &AppState, conn_id: &str, kind: DbKind, db: Option<&str>, stop: &AtomicBool) -> DbResult<Option<(String, Vec<drift::TableState>)>> {
    const CLOSING: std::time::Duration = std::time::Duration::from_secs(2);
    let over = async {
        tokio::select! {
            _ = tokio::time::sleep(drift::TIME_LIMIT) => {}
            _ = crate::find::stopped(stop) => {}
        }
    };
    tokio::pin!(over);
    let one_database = matches!(kind, DbKind::Postgres | DbKind::Mysql | DbKind::Sqlite);
    let conn = tokio::select! {
        c = state.open_dedicated(conn_id, db.filter(|_| one_database)) => c?,
        _ = &mut over => return Ok(None),
    };
    let read = tokio::select! {
        r = drift_tables(&conn, kind, db) => Some(r),
        _ = &mut over => None,
    };
    if read.is_none() {
        if let Ok(rel) = conn.relational() {
            let _ = tokio::time::timeout(CLOSING, rel.cancel()).await;
        }
    }
    let _ = tokio::time::timeout(CLOSING, conn.base().close()).await;
    read.transpose()
}

async fn drift_tables(conn: &crate::drivers::AnyConnection, kind: DbKind, db: Option<&str>) -> DbResult<(String, Vec<drift::TableState>)> {
    match kind {
        DbKind::Postgres | DbKind::Mysql | DbKind::Sqlite => {
            let name = match kind {
                DbKind::Sqlite => "main",
                DbKind::Postgres => db.unwrap_or("postgres"),
                _ => db.unwrap_or_default(),
            };
            Ok((name.to_owned(), drift::read_sql(&**conn.relational()?, kind, name).await?))
        }
        DbKind::Mongodb => {
            let client = mongo_client(conn)?;
            let dbs: Vec<String> = match db {
                Some(d) => vec![d.to_owned()],
                None => client
                    .list_database_names()
                    .await
                    .map_err(crate::drivers::mongodb::map_err)?
                    .into_iter()
                    .filter(|d| !matches!(d.as_str(), "admin" | "local" | "config"))
                    .take(50)
                    .collect(),
            };
            let mut all = Vec::new();
            for d in &dbs {
                all.extend(drift::read_mongo(&client, d).await?);
            }
            Ok((String::new(), all))
        }
        DbKind::Redis => Ok((String::new(), drift::redis_tables(&conn.key_value()?.databases().await?))),
    }
}

/// Outside changes found before, newest first ("Backup & Restore" page).
#[tauri::command]
pub async fn backup_drift_log(state: State<'_, AppState>, conn_id: String) -> DbResult<Vec<Report>> {
    let b = state.backups.clone();
    crate::i18n::spawn_blocking(move || drift::log(&b, &conn_id))
        .await
        .map_err(|e| crate::error::DbError::internal(e.to_string()))
}

/// One backup out as plain, unencrypted files (the dialog warns first).
#[tauri::command]
pub async fn backup_export(state: State<'_, AppState>, conn_id: String, id: String, path: String) -> DbResult<crate::backup::export::Exported> {
    backup_export_in(&state, &conn_id, &id, &path).await
}

pub async fn backup_export_in(state: &AppState, conn_id: &str, id: &str, path: &str) -> DbResult<crate::backup::export::Exported> {
    let entry = state.backups.store.find(conn_id, id)?;
    let b = state.backups.clone();
    let path = std::path::PathBuf::from(path);
    crate::i18n::spawn_blocking(move || {
        let cancel = AtomicBool::new(false);
        crate::backup::export::export(&b, &entry, &path, &cancel)
    })
    .await
    .map_err(|e| crate::error::DbError::internal(e.to_string()))?
}

#[cfg(test)]
mod shorten_tests {
    use super::*;

    /// The statement a backup is listed with: a password commented out is hidden, and the
    /// statement after a `--` comment isn't taken into it (1.15.2).
    #[test]
    fn a_commented_password_is_hidden() {
        // 1.17.0: none of a statement that may hold a password is kept.
        assert_eq!(shorten(DbKind::Mysql, "-- CREATE USER a IDENTIFIED BY\n--   'hunter-b1'\nDELETE FROM t WHERE note = 'x'"), crate::store::secret::NOT_KEPT);
        assert_eq!(shorten(DbKind::Postgres, "-- note\nALTER USER bob PASSWORD 'hunter-b2'"), crate::store::secret::NOT_KEPT);
        assert_eq!(shorten(DbKind::Mysql, "-- pwd=Hq7z,Xv91\nDELETE FROM t"), crate::store::secret::NOT_KEPT);
        assert_eq!(shorten(DbKind::Mysql, "-- note\nDELETE FROM t\nWHERE id = 1"), "-- note DELETE FROM t WHERE id = 1");
    }
}

#[cfg(test)]
mod replaced_failed_tests {
    use super::*;
    use crate::i18n::{with_lang, Lang};

    /// A MariaDB `CREATE OR REPLACE TABLE` that failed after dropping the old table says the old
    /// one may be gone and where its backup is. A "Stop" may land after the drop too (in a long
    /// `AS SELECT`), so a stopped one says it as well, whichever way the driver writes the code.
    /// A syntax error ran nothing and says nothing of it, nor does a statement that replaced no
    /// table.
    #[test]
    fn a_stopped_replace_says_the_old_table_may_be_gone() {
        let err = |code: &str| crate::error::DbError::query("x").with_code(code);
        let t = ["shop.victim".to_owned()];
        with_lang(Lang::Zh, || {
            for code in ["1317 (70100)", "1317", "1242 (21000)", "1062 (23000)"] {
                let e = replaced_failed(err(code), &t);
                assert!(e.hint.as_deref().is_some_and(|h| h.contains("原来的表可能已经没了") && h.contains("shop.victim")), "{code}: {e:?}");
            }
            assert!(replaced_failed(err("1064 (42000)"), &t).hint.is_none());
            assert!(replaced_failed(err("1317 (70100)"), &[]).hint.is_none());
        });
    }
}

#[cfg(test)]
mod undo_said_tests {
    use super::*;
    use crate::backup::restore::{KeyLoss, TableDone};
    use crate::i18n::{with_lang, Lang};

    const OOM: &str = "OOM command not allowed when used memory > 'maxmemory'.";

    /// What a writing back of database 12 did: `lost` not written back, the rest written.
    fn written_back(lost: &[(String, KeyLoss)]) -> Outcome {
        let mut d = TableDone { id: "db12".into(), updated: 2, ..Default::default() };
        for (k, loss) in lost {
            d.lose_key(k.as_bytes(), *loss, OOM.into());
        }
        Outcome { tables: vec![d], ..Default::default() }
    }

    fn keys(names: &[&str], loss: KeyLoss) -> Vec<(String, KeyLoss)> {
        names.iter().map(|n| ((*n).to_owned(), loss)).collect()
    }

    /// An undo whose deleting of what the restore made was refused as a whole (tables go all or
    /// none), after its writing back left keys not written: it doesn't say all is back as it was
    /// before the restore (up to 2.0.0 it did), it says how many weren't written back and names
    /// them, those gone first, five at most, with the server's answer for the first. Everything
    /// written back: word for word as before.
    #[test]
    fn an_undo_refused_after_keys_not_written_back_names_them() {
        let refused = |out: &Outcome| {
            let (back, not_back) = back_said(true, out);
            kept_said("why", None, "db12:new", back.or(not_back).as_deref())
        };
        let three = [keys(&["s1"], KeyLoss::NotWritten), keys(&["p1"], KeyLoss::Partly), keys(&["g1"], KeyLoss::Gone)].concat();
        let eight = keys(&["g0", "g1", "g2", "g3", "g4", "g5", "g6", "g7"], KeyLoss::Gone);
        with_lang(Lang::Zh, || {
            let t = refused(&written_back(&three));
            assert_eq!(t, format!("why。所以恢复时建的表都留着，没有删（db12:new）。恢复改过的那些里，有 3 个 key 没有写回去：g1、p1、s1。g1 的原因：{OOM}"));
            let t = refused(&written_back(&eight));
            assert!(t.contains("有 8 个 key 没有写回去：g0、g1、g2、g3、g4，还有 3 个没有列出来。g0 的原因："), "{t}");
            assert_eq!(refused(&written_back(&[])), "why。所以恢复时建的表都留着，没有删（db12:new）。恢复改过的那些已经回到恢复之前的样子。");
            // Nothing written back: nothing said of it.
            assert_eq!(kept_said("why", Some("db12:a"), "db12:b", back_said(false, &written_back(&[])).0.as_deref()), "why。这个服务器一次删几张表时，可能只删掉一部分：db12:a 已经删掉，删的时候和备份一样；db12:b 没有删。");
        });
        with_lang(Lang::En, || {
            let t = refused(&written_back(&keys(&["g1"], KeyLoss::Gone)));
            assert!(t.ends_with(&format!("Of what the restore had changed, 1 key wasn’t written back: g1. The server’s answer for g1: {OOM}")), "{t}");
            let t = refused(&written_back(&eight));
            assert!(t.contains("8 keys weren’t written back: g0, g1, g2, g3, g4 and 3 more not listed. The server’s answer for g0: "), "{t}");
            assert!(refused(&written_back(&[])).ends_with("What the restore had changed is back as it was before."));
        });
    }
}
