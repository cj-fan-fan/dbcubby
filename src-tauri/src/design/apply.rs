//! Runs a [`DesignPlan`]:
//!
//! - PostgreSQL / SQLite: `BEGIN` … `COMMIT`; the first error rolls everything back.
//!   PostgreSQL's `CREATE INDEX CONCURRENTLY` runs after the commit, on its own.
//! - MySQL: statement after statement (each commits implicitly); the first error stops, and
//!   the result says what ran and what did not. A refused `ALGORITHM=…` is retried without.
//! - SQLite rebuild: the 12 steps, with the triggers and the AUTOINCREMENT counter saved
//!   before the old table goes and put back after, views and foreign keys checked before
//!   the commit.

use std::time::Instant;

use serde::Serialize;

use super::ddl::{DdlStatement, DesignPlan, Role};
use crate::drivers::{quote_ident, DbKind, RelationalConnection, TableRef, TxStatus};
use crate::error::{DbError, DbResult};
use crate::transfer::dump::{get, query};
use crate::transfer::sqlgen::string_literal;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum StepStatus {
    Done,
    /// Ran, then undone by the rollback.
    RolledBack,
    Failed,
    NotRun,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Step {
    /// What ran (the fallback when the first form was refused).
    pub sql: String,
    pub status: StepStatus,
    pub note: Option<String>,
    pub elapsed_ms: f64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ApplyOutcome {
    pub ok: bool,
    pub steps: Vec<Step>,
    pub error: Option<DbError>,
    /// The failure undid everything (PostgreSQL, SQLite).
    pub rolled_back: bool,
    pub elapsed_ms: f64,
}

/// Called for every statement that reached the server: (sql, ms, error).
pub type Recorder<'a> = &'a (dyn Fn(&str, f64, Option<&DbError>) + Send + Sync);

/// MySQL errors meaning "not with this ALGORITHM": retry without the clause.
pub(crate) fn algorithm_refused(e: &DbError) -> bool {
    let code = e.code.as_deref().unwrap_or("");
    ["1845", "1846", "4092", "1847"]
        .iter()
        .any(|c| code.starts_with(c))
        || e.message.contains("ALGORITHM=")
}

struct Runner<'a> {
    conn: &'a dyn RelationalConnection,
    record: Recorder<'a>,
    steps: Vec<Step>,
}

impl Runner<'_> {
    async fn run(&mut self, sql: &str, note: Option<String>) -> DbResult<()> {
        let t = Instant::now();
        let r = self.conn.execute(sql, 0).await.map(|_| ());
        let ms = t.elapsed().as_secs_f64() * 1000.0;
        (self.record)(sql, ms, r.as_ref().err());
        self.steps.push(Step {
            sql: sql.to_owned(),
            status: if r.is_ok() {
                StepStatus::Done
            } else {
                StepStatus::Failed
            },
            note,
            elapsed_ms: ms,
        });
        r
    }

    /// Statement with a fallback (MySQL ALGORITHM).
    async fn run_ddl(&mut self, s: &DdlStatement) -> DbResult<()> {
        match self.run(&s.sql, s.note.clone()).await {
            Err(e) if s.fallback.is_some() && algorithm_refused(&e) => {
                // The refused attempt changed nothing: show only the retry.
                self.steps.pop();
                let fb = s.fallback.clone().unwrap_or_default();
                self.run(
                    &fb,
                    Some(tr!(
                        DESIGN_NOTE_ISNT_AVAILABLE_USING_DEFAULT,
                        note = s.note.as_deref().unwrap_or("ALGORITHM")
                    )),
                )
                .await
            }
            r => r,
        }
    }

    fn not_run(&mut self, rest: &[DdlStatement]) {
        for s in rest {
            if matches!(s.role, Role::Ddl | Role::AfterCommit | Role::RebuildRename) {
                self.steps.push(Step {
                    sql: s.sql.clone(),
                    status: StepStatus::NotRun,
                    note: s.note.clone(),
                    elapsed_ms: 0.0,
                });
            }
        }
    }

    fn roll_back_steps(&mut self, from: usize) {
        for s in &mut self.steps[from..] {
            if s.status == StepStatus::Done {
                s.status = StepStatus::RolledBack;
            }
        }
    }
}

/// SQLite state kept across a rebuild, per table (a structure sync rebuilds several in one
/// transaction).
#[derive(Default)]
struct Saved {
    triggers: std::collections::HashMap<String, Vec<String>>,
    sequence: std::collections::HashMap<String, String>,
    /// Foreign key violations before the first rebuild.
    fk_violations: Option<usize>,
}

/// Runs `plan` against `table` (its database / schema; name as before the change).
pub async fn apply(
    conn: &dyn RelationalConnection,
    d: DbKind,
    table: &TableRef,
    final_name: &str,
    plan: &DesignPlan,
    record: Recorder<'_>,
) -> ApplyOutcome {
    let started = Instant::now();
    let mut r = Runner {
        conn,
        record,
        steps: Vec::new(),
    };
    let mut in_tx: Option<usize> = None;
    let mut fk_off = false;
    let mut saved = Saved::default();
    let mut error: Option<DbError> = None;
    let mut rolled_back = false;
    let schema = if table.database.is_empty() {
        "main".to_owned()
    } else {
        table.database.clone()
    };
    let qs = quote_ident(&schema, '"');
    let lit = |s: &str| string_literal(DbKind::Sqlite, s);

    let mut i = 0;
    let stmts = &plan.statements;
    while i < stmts.len() {
        let s = &stmts[i];
        let result: DbResult<()> = match s.role {
            Role::Ddl => r.run_ddl(s).await,
            Role::RebuildRename => {
                let _ = conn.execute("PRAGMA legacy_alter_table = ON", 0).await;
                let res = r.run(&s.sql, s.note.clone()).await;
                let _ = conn.execute("PRAGMA legacy_alter_table = OFF", 0).await;
                res
            }
            Role::Begin => {
                let res = r.run("BEGIN", None).await;
                r.steps.pop();
                if res.is_ok() {
                    in_tx = Some(r.steps.len());
                    crate::commands::design::local_lock_wait(conn, d).await;
                }
                res
            }
            // The server says the transaction has failed (PostgreSQL: something else on the
            // session failed inside it): a COMMIT would be turned into a rollback and look like
            // it worked. Undone and reported instead.
            Role::Commit if conn.tx_status() == TxStatus::Failed => {
                Err(DbError::query(trs!(COMMANDS_TRANSACTION_FAILED_BEFORE_COMMIT)))
            }
            Role::Commit => {
                let res = r.run("COMMIT", None).await;
                r.steps.pop();
                if res.is_ok() {
                    in_tx = None;
                }
                res
            }
            Role::FkOff => {
                let res = r.run("PRAGMA foreign_keys = OFF", None).await;
                r.steps.pop();
                fk_off = res.is_ok();
                res
            }
            Role::FkOn => {
                let res = r.run("PRAGMA foreign_keys = ON", None).await;
                r.steps.pop();
                fk_off = false;
                res
            }
            Role::SaveState => async {
                if saved.fk_violations.is_none() {
                    saved.fk_violations = Some(query(conn, &format!("PRAGMA {qs}.foreign_key_check")).await?.len());
                }
                let name = s.table.clone().unwrap_or_else(|| final_name.to_owned());
                if name.is_empty() {
                    return Ok(());
                }
                let t = lit(&name);
                let triggers = query(conn, &format!("SELECT sql FROM {qs}.sqlite_master WHERE type = 'trigger' AND tbl_name = {t} AND sql IS NOT NULL ORDER BY name"))
                    .await?
                    .iter()
                    .map(|row| get(row, 0))
                    .collect();
                saved.triggers.insert(name.clone(), triggers);
                let has_seq = !query(conn, &format!("SELECT 1 FROM {qs}.sqlite_master WHERE name = 'sqlite_sequence'")).await?.is_empty();
                if has_seq {
                    if let Some(seq) = query(conn, &format!("SELECT seq FROM {qs}.sqlite_sequence WHERE name = {t}")).await?.first().map(|row| get(row, 0)) {
                        saved.sequence.insert(name, seq);
                    }
                }
                Ok(())
            }
            .await,
            Role::RestoreState => async {
                let name = s.table.clone().unwrap_or_else(|| final_name.to_owned());
                for trig in saved.triggers.remove(&name).unwrap_or_default() {
                    r.run(&trig, Some(trs!(DESIGN_REBUILD_TRIGGERS).into())).await?;
                }
                if let Some(seq) = saved.sequence.remove(&name) {
                    let t = lit(&name);
                    let has_seq = !query(conn, &format!("SELECT 1 FROM {qs}.sqlite_master WHERE name = 'sqlite_sequence'")).await?.is_empty();
                    if has_seq {
                        r.run(&format!("UPDATE {qs}.sqlite_sequence SET seq = max(seq, {seq}) WHERE name = {t}"), Some(trs!(DESIGN_RESTORE_AUTOINCREMENT_COUNTER).into())).await?;
                        r.run(
                            &format!("INSERT INTO {qs}.sqlite_sequence (name, seq) SELECT {t}, {seq} WHERE NOT EXISTS (SELECT 1 FROM {qs}.sqlite_sequence WHERE name = {t})"),
                            None,
                        )
                        .await?;
                        r.steps.pop();
                    }
                }
                Ok(())
            }
            .await,
            Role::CheckViews => async {
                let views = query(conn, &format!("SELECT name FROM {qs}.sqlite_master WHERE type = 'view' ORDER BY name")).await?;
                for v in views {
                    let name = get(&v, 0);
                    if let Err(e) = conn.execute(&format!("SELECT * FROM {qs}.{} LIMIT 0", quote_ident(&name, '"')), 0).await {
                        return Err(DbError::query(tr!(DESIGN_VIEW_NAME_NO_LONGER_WORKS, name, message = e.message))
                            .with_hint(trs!(DESIGN_VIEW_REFERENCES_DROPPED_RENAMED_COLUMN)));
                    }
                }
                Ok(())
            }
            .await,
            Role::FkCheck => async {
                let now = query(conn, &format!("PRAGMA {qs}.foreign_key_check")).await?;
                if now.len() > saved.fk_violations.unwrap_or(0) && plan.statements.iter().any(|x| x.role == Role::FkOff) {
                    let sample: Vec<String> = now.iter().take(3).map(|row| tr!(DESIGN_TABLE_ROW_ROWID_PARENT, table = get(row, 0), rowid = get(row, 1), parent = get(row, 2))).collect();
                    return Err(DbError::query(tr!(DESIGN_NOW_COUNT_FOREIGN_KEY_MISMATCHES, now_count = now.len(), fk_violations = saved.fk_violations.unwrap_or(0)))
                        .with_detail(sample.join("\n"))
                        .with_hint(trs!(DESIGN_FIX_THESE_ROWS_FIRST_REMOVE)));
                }
                Ok(())
            }
            .await,
            Role::AfterCommit => {
                let res = r.run_ddl(s).await;
                if let Err(e) = &res {
                    // A failed CONCURRENTLY build leaves an invalid index behind.
                    if let Some(name) = concurrent_index_name(&s.sql) {
                        let qualified = match &table.schema {
                            Some(sc) => format!("{}.{}", quote_ident(sc, '"'), name),
                            None => name,
                        };
                        let _ = conn.execute(&format!("DROP INDEX IF EXISTS {qualified}"), 0).await;
                    }
                    error = Some(e.clone());
                    r.not_run(&stmts[i + 1..]);
                    break;
                }
                res
            }
        };
        if let Err(e) = result {
            if let Some(from) = in_tx {
                let _ = conn.execute("ROLLBACK", 0).await;
                (r.record)("ROLLBACK", 0.0, None);
                r.roll_back_steps(from);
                rolled_back = true;
            }
            if fk_off {
                let _ = conn.execute("PRAGMA foreign_keys = ON", 0).await;
            }
            // Mark the failing bookkeeping step, if it was not a statement.
            if !matches!(r.steps.last().map(|x| x.status), Some(StepStatus::Failed)) {
                r.steps.push(Step {
                    sql: s.sql.clone(),
                    status: StepStatus::Failed,
                    note: s.note.clone(),
                    elapsed_ms: 0.0,
                });
            }
            r.not_run(&stmts[i + 1..]);
            error = Some(e);
            break;
        }
        i += 1;
    }
    let _ = d;
    ApplyOutcome {
        ok: error.is_none(),
        steps: r.steps,
        error,
        rolled_back,
        elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
    }
}

/// `CREATE [UNIQUE] INDEX CONCURRENTLY "name" ON …` → `"name"`.
fn concurrent_index_name(sql: &str) -> Option<String> {
    let rest = sql.split_once("CONCURRENTLY ")?.1;
    let end = if rest.starts_with('"') {
        let mut i = 1;
        let b = rest.as_bytes();
        while i < b.len() {
            if b[i] == b'"' {
                if b.get(i + 1) == Some(&b'"') {
                    i += 2;
                    continue;
                }
                break;
            }
            i += 1;
        }
        i + 1
    } else {
        rest.find(' ').unwrap_or(rest.len())
    };
    Some(rest[..end.min(rest.len())].to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn index_name_of_concurrent_build() {
        assert_eq!(
            concurrent_index_name("CREATE INDEX CONCURRENTLY \"a \"\"b\" ON t (x)").as_deref(),
            Some("\"a \"\"b\"")
        );
        assert_eq!(
            concurrent_index_name("CREATE UNIQUE INDEX CONCURRENTLY ix ON t (x)").as_deref(),
            Some("ix")
        );
    }
}
