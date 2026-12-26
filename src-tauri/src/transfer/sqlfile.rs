//! Running a `.sql` file against a connection, statement by statement, straight from disk
//! (never through the editor): the streamed splitter knows quotes, comments, dollar quotes,
//! trigger bodies and MySQL `DELIMITER` lines, so a dump made by this app, `mysqldump` or
//! `sqlite3 .dump` runs as the database's own client would run it.
//!
//! Statements run in autocommit, like `mysql < file` or `psql -f`. When one fails the job
//! asks: skip it, skip every failure, or stop.

use std::fs::File;
use std::io::BufReader;
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use serde::Deserialize;

use super::encoding::{self, Counting, DecodeReader, Pick};
use super::job::{self, Decision, Job, Question, Summary};
use super::splitter::{Dialect, StatementReader};
use crate::drivers::{DbKind, RelationalConnection};
use crate::error::{DbError, DbResult, ErrorKind};

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SqlFileRequest {
    pub path: String,
    /// Encoding label, chosen by the user; the whole file decides when left out.
    #[serde(default)]
    pub encoding: Option<String>,
    /// Skip failing statements without asking.
    #[serde(default)]
    pub skip_errors: bool,
    /// Somebody is there to look at the text of a file whose encoding isn't sure (set by the
    /// command of the app's window, never sent).
    #[serde(skip)]
    pub ask_encoding: bool,
}

/// What runs around each statement of the file (1.12.0: the backup before changes).
pub trait Hook: Send + Sync {
    /// Before a statement (`n`th, at `line`); an error means it doesn't run (it counts as
    /// failed).
    fn before<'a>(&'a self, sql: &'a str, n: u64, line: u64) -> futures_util::future::BoxFuture<'a, DbResult<Option<crate::commands::backup::Guard>>>;
    /// Lines for the summary once the file is done (what was backed up, what wasn't).
    fn notes(&self) -> Vec<String> {
        Vec::new()
    }
    /// After it ran (commits / rolls back what `before` opened).
    fn after<'a>(
        &'a self,
        guard: crate::commands::backup::Guard,
        result: DbResult<Vec<crate::value::QueryResult>>,
    ) -> futures_util::future::BoxFuture<'a, DbResult<Vec<crate::value::QueryResult>>>;
    /// Backs these tables (`schema.name`) up too, into the run's backup, before the failed
    /// statement runs again.
    fn also_back_up<'a>(&'a self, tables: &'a [String]) -> futures_util::future::BoxFuture<'a, DbResult<()>> {
        let _ = tables;
        Box::pin(async { Err(DbError::unsupported(String::new())) })
    }
    /// The statement that waited for a decision about its backup runs again, without one
    /// (S6). `false`: can't.
    fn without_backup_once(&self) -> bool {
        false
    }
}

/// PostgreSQL tables the file tried to create, found already there as a foreign table or with
/// foreign partitions (at any depth): their rows are on another server. When such a CREATE TABLE
/// fails and the file goes on, its writes to that table would go to the other server, so they
/// don't run. A table that can't be checked then (the CREATE TABLE failed a transaction, say)
/// counts as one of them.
///
/// Which table a name stands for depends on the session (its search_path, changed by `SET`, by
/// `SET LOCAL` until the transaction ends, by `set_config(…)`), so once there is one of them,
/// every later write to a table of the same name (the last part: `m`, `public.m`, `bb.m`) is
/// checked for the table it names where it runs. One found already is known by its oid too.
#[derive(Default)]
struct RemoteTables {
    tables: Vec<RemoteTable>,
    /// What each name written in the file stood for when checked, kept only while the
    /// statements are writes one after another: any other statement may change the session.
    checked: std::collections::HashMap<String, (Option<String>, bool)>,
    skipped: u64,
}

struct RemoteTable {
    /// As written in the file.
    shown: String,
    /// The last part of its name, as the server reads it.
    last: String,
    /// Found with its rows on another server; `None`: couldn't be checked.
    oid: Option<String>,
    skipped: u64,
}

/// The table `shown` stands for where it runs now (the session's search_path): its oid (`None`:
/// none) and whether it is a foreign table or has foreign partitions at any depth.
async fn remote_check(conn: &dyn RelationalConnection, shown: &str) -> DbResult<(Option<String>, bool)> {
    let lit = super::sqlgen::string_literal(DbKind::Postgres, shown);
    let check = format!(
        "SELECT to_regclass({lit})::oid::text, EXISTS (WITH RECURSIVE t(rel, kind) AS ( \
         SELECT c.oid, c.relkind FROM pg_catalog.pg_class c WHERE c.oid = to_regclass({lit}) \
         UNION ALL SELECT c.oid, c.relkind FROM t JOIN pg_catalog.pg_inherits i ON i.inhparent = t.rel \
         JOIN pg_catalog.pg_class c ON c.oid = i.inhrelid WHERE t.kind = 'p') \
         SELECT 1 FROM t WHERE t.kind = 'f')::text"
    );
    let rows = super::dump::query(conn, &check).await?;
    let r = rows.first().cloned().unwrap_or_default();
    let oid = super::dump::get(&r, 0);
    Ok(((!oid.is_empty()).then_some(oid), super::dump::get(&r, 1) == "true"))
}

/// A table name in a statement.
#[derive(Debug, Clone, PartialEq)]
struct PgName {
    /// As written.
    shown: String,
    /// Its parts as the server reads them: unquoted ones lower-cased (ASCII letters only, as
    /// PostgreSQL does), quoted ones as they are.
    parts: Vec<String>,
}

impl PgName {
    fn last(&self) -> &str {
        self.parts.last().map_or("", String::as_str)
    }
}

/// A name in `tokens` from `i` (`a`, `"A"`, `s.a`), and where it ends.
fn pg_name_at(src: &str, tokens: &[crate::agent::guard::sql::Token], mut i: usize) -> Option<(PgName, usize)> {
    use crate::agent::guard::sql::Tok;
    let start = tokens.get(i)?.start;
    let mut parts = Vec::new();
    loop {
        match &tokens.get(i)?.tok {
            Tok::Word(w) => parts.push(w.to_ascii_lowercase()),
            Tok::Quoted(q) => parts.push(q.clone()),
            _ => return None,
        }
        if !tokens.get(i + 1).is_some_and(|t| t.is_punct(".")) {
            break;
        }
        i += 2;
    }
    Some((PgName { shown: src[start..tokens[i].end].to_owned(), parts }, i + 1))
}

fn pg_tokens(sql: &str) -> Option<Vec<crate::agent::guard::sql::Token>> {
    use crate::agent::guard::sql::{lex, Backslash, Dialect};
    lex(sql, Dialect::Postgres, Backslash::Literal).ok()
}

/// The table a `CREATE TABLE` makes (not a temporary one).
fn created_table(sql: &str) -> Option<PgName> {
    let t = pg_tokens(sql)?;
    let mut i = 1;
    if !t.first()?.is_word("CREATE") {
        return None;
    }
    if t.get(i)?.is_word("UNLOGGED") {
        i += 1;
    }
    if !t.get(i)?.is_word("TABLE") {
        return None;
    }
    pg_name_at(sql, &t, i + 1).map(|(n, _)| n)
}

/// The tables a statement writes rows to: `INSERT INTO`, `UPDATE`, `DELETE FROM`, `MERGE INTO`
/// (after a `WITH` too) and `TRUNCATE`. `None`: the statement can't be read.
#[cfg(test)]
fn written_tables(sql: &str) -> Option<Vec<PgName>> {
    pg_tokens(sql).map(|t| written_in(sql, &t))
}

fn written_in(sql: &str, t: &[crate::agent::guard::sql::Token]) -> Vec<PgName> {
    let mut i = 0;
    if t.first().is_some_and(|x| x.is_word("WITH")) {
        // The first word at the top level after the `WITH` clause's parentheses.
        let mut depth = 0i32;
        i = 1;
        while let Some(x) = t.get(i) {
            if x.is_punct("(") {
                depth += 1;
            } else if x.is_punct(")") {
                depth -= 1;
            } else if depth == 0 && ["INSERT", "UPDATE", "DELETE", "MERGE", "SELECT", "VALUES", "TABLE"].iter().any(|k| x.is_word(k)) {
                break;
            }
            i += 1;
        }
    }
    let Some(head) = t.get(i) else { return Vec::new() };
    let at = |j: usize, k: &str| t.get(j).is_some_and(|x| x.is_word(k));
    let one = |mut j: usize| {
        if at(j, "ONLY") {
            j += 1;
        }
        pg_name_at(sql, t, j).map(|(n, _)| n).into_iter().collect()
    };
    if head.is_word("INSERT") && at(i + 1, "INTO") || head.is_word("DELETE") && at(i + 1, "FROM") || head.is_word("MERGE") && at(i + 1, "INTO") {
        return one(i + 2);
    }
    if head.is_word("UPDATE") {
        return one(i + 1);
    }
    if head.is_word("TRUNCATE") {
        let mut j = i + 1;
        if at(j, "TABLE") {
            j += 1;
        }
        let mut out = Vec::new();
        loop {
            if at(j, "ONLY") {
                j += 1;
            }
            let Some((name, next)) = pg_name_at(sql, t, j) else { break };
            out.push(name);
            j = next;
            if t.get(j).is_some_and(|x| x.is_punct("*")) {
                j += 1;
            }
            if !t.get(j).is_some_and(|x| x.is_punct(",")) {
                break;
            }
            j += 1;
        }
        return out;
    }
    Vec::new()
}

impl RemoteTables {
    /// After a `CREATE TABLE` failed because the table is there, and the file goes on: whether
    /// the table that is there keeps rows on another server, found as the server finds it
    /// (its search_path at the time).
    async fn create_failed(&mut self, conn: &dyn RelationalConnection, sql: &str) {
        let Some(name) = created_table(sql) else { return };
        let last = name.last().to_owned();
        match remote_check(conn, &name.shown).await {
            // A plain table: the file's rows go into it, as in 1.18.0.
            Ok((Some(_), false)) => {}
            Ok((Some(oid), true)) => {
                if !self.tables.iter().any(|t| t.oid.as_deref() == Some(oid.as_str())) {
                    self.tables.push(RemoteTable { shown: name.shown, last, oid: Some(oid), skipped: 0 });
                }
            }
            // Can't be told (in a failed transaction, say).
            _ => {
                if !self.tables.iter().any(|t| t.oid.is_none() && t.last == last) {
                    self.tables.push(RemoteTable { shown: name.shown, last, oid: None, skipped: 0 });
                }
            }
        }
    }

    /// Counts a statement not run for table `i`.
    fn skip(&mut self, i: usize) -> bool {
        self.tables[i].skipped += 1;
        self.skipped += 1;
        true
    }

    /// Whether `sql` writes to one of those tables (it then doesn't run). A statement that
    /// can't be read counts as one that does.
    async fn writes_to_one(&mut self, conn: &dyn RelationalConnection, sql: &str) -> bool {
        if self.tables.is_empty() {
            return false;
        }
        let Some(tokens) = pg_tokens(sql) else { return self.skip(0) };
        let names = written_in(sql, &tokens);
        // `set_config(…)` in a write changes the session once the statement's tables are found.
        let sets = tokens.iter().any(|t| t.is_word("set_config"));
        if names.is_empty() || sets {
            self.checked.clear();
        }
        for name in names {
            let same = self.tables.iter().position(|t| t.last == name.last());
            if same.is_none() && !self.tables.iter().any(|t| t.oid.is_some()) {
                continue;
            }
            let found = match self.checked.get(&name.shown) {
                Some(f) => Ok(f.clone()),
                None => {
                    let f = remote_check(conn, &name.shown).await;
                    if let (Ok(f), false) = (&f, sets) {
                        self.checked.insert(name.shown.clone(), f.clone());
                    }
                    f
                }
            };
            match found {
                Ok((Some(oid), true)) => {
                    if let Some(i) = self.tables.iter().position(|t| t.oid.as_deref() == Some(oid.as_str())) {
                        return self.skip(i);
                    }
                    if same.is_some() {
                        let last = name.last().to_owned();
                        self.tables.push(RemoteTable { shown: name.shown, last, oid: Some(oid), skipped: 0 });
                        return self.skip(self.tables.len() - 1);
                    }
                }
                // A plain table runs, as in 1.18.0; so does a name that stands for no table, and
                // a statement in a failed transaction (25P02): they fail as they always did and
                // write nothing.
                Ok(_) => {}
                Err(e) if e.code.as_deref() == Some("25P02") => {}
                // Can't be told: as if it were one of them.
                Err(_) => return self.skip(same.unwrap_or(0)),
            }
        }
        false
    }

    fn notes(&self) -> Vec<String> {
        self.tables
            .iter()
            .filter(|t| t.skipped > 0)
            .map(|t| {
                let (table, n) = (t.shown.clone(), job::count(t.skipped));
                if t.oid.is_some() {
                    tr!(TRANSFER_REMOTE_TABLE_WRITES_SKIPPED, table, n)
                } else {
                    tr!(TRANSFER_UNSURE_TABLE_WRITES_SKIPPED, table, n)
                }
            })
            .collect()
    }
}

pub async fn run(conn: Arc<dyn RelationalConnection>, dialect: DbKind, req: &SqlFileRequest, job: &Arc<Job>) -> DbResult<Summary> {
    run_hooked(conn, dialect, req, job, None).await
}

/// Stopped before statement `n` because the connection changed: what has run and where.
fn elsewhere(n: u64, line: u64, ran: u64) -> DbError {
    let e = DbError::query(tr!(TRANSFER_STOPPED_CONNECTION_CHANGED, n, line)).with_code("CONNECTION_CHANGED");
    e.with_hint(match ran {
        0 => trs!(TRANSFER_STOPPED_CONNECTION_CHANGED_NONE).to_owned(),
        _ => tr!(TRANSFER_STOPPED_CONNECTION_CHANGED_RAN, before = n - 1, ran),
    })
}

/// A statement its backup held back: it needs a decision (`BACKUP_DECISION`), the backup failed
/// (`BACKUP_FAILED`), or a scheduled run doesn't run what can't be backed up (`BACKUP_REQUIRED`).
/// It didn't run, and nothing in it failed. (A statement that ran and was rolled back, such as
/// `BACKUP_NOT_COVERED`, isn't one.)
fn held_back(e: &DbError) -> bool {
    matches!(e.code.as_deref(), Some("BACKUP_DECISION" | "BACKUP_FAILED" | "BACKUP_REQUIRED"))
}

/// Stopped at a failure, after `ran` statements had run (those stay) and `skipped` were skipped.
/// With none run, it says so (up to 2.0.0: "the 0 statements before it already ran"); with some
/// skipped, only that none succeeded: one that failed may still have done something (a CREATE
/// OR REPLACE TABLE that dropped the old table).
fn stopped_after(ran: u64, skipped: u64) -> String {
    match (ran, skipped) {
        (0, 0) => trs!(TRANSFER_STOPPED_NONE_BEFORE).to_owned(),
        (0, n) => tr!(TRANSFER_STOPPED_NONE_SUCCEEDED_SKIPPED, n = n),
        _ => tr!(TRANSFER_STOPPED_ROWS_STATEMENTS_BEFORE_ALREADY, rows = ran),
    }
}

/// Stopped: what the statement's failure said (`hint`), and what the backups before changes did
/// by then (`data.notes`, as a summary has them).
fn stopped(hint: Option<String>, hook: Option<&dyn Hook>) -> DbError {
    let mut e = job::cancelled();
    e.hint = hint;
    let notes = hook.map(|h| h.notes()).unwrap_or_default();
    if !notes.is_empty() {
        e.data = Some(Box::new(serde_json::json!({ "notes": notes })));
    }
    e
}

pub async fn run_hooked(
    conn: Arc<dyn RelationalConnection>,
    dialect: DbKind,
    req: &SqlFileRequest,
    job: &Arc<Job>,
    hook: Option<&dyn Hook>,
) -> DbResult<Summary> {
    let started = Instant::now();
    let path = Path::new(&req.path);
    let size = std::fs::metadata(path)
        .map_err(|e| DbError::query(tr!(TRANSFER_CANT_OPEN_PATH_E, path = path.display(), e)))?
        .len();
    // The whole file is read once before the first statement runs: a file that can't be read to
    // its end changes nothing, whatever "skip errors" says.
    let enc = encoding::settle(path, Pick::of(req.encoding.as_deref(), false), true, req.ask_encoding, job).await?;
    let file = File::open(path)
        .map_err(|e| DbError::query(tr!(TRANSFER_CANT_OPEN_PATH_E, path = path.display(), e)))?;
    let counting = Counting::new(file);
    let read = counting.read.clone();
    let reader = BufReader::with_capacity(256 * 1024, DecodeReader::new(counting, enc));
    let mut statements = StatementReader::new(reader, Dialect::from(dialect));

    job.update(true, |p| {
        p.stage = trs!(TRANSFER_RUNNING).into();
        p.total_bytes = Some(size);
    });
    let mut summary = Summary::default();
    summary.notes.extend(encoding::note(enc));
    let mut skip_all = req.skip_errors;
    // Statements skipped that their backup held back ([`held_back`]): they didn't run and
    // nothing in them failed, so they are told apart from the ones that failed.
    let mut held: u64 = 0;
    let mut remote = RemoteTables::default();
    let mut n = 0u64;
    loop {
        job.check()?;
        // Blocking, but small: a statement at a time from a buffered local file.
        let next = statements.next_statement();
        let Some(st) = next.map_err(|e| DbError::query(tr!(TRANSFER_COULDNT_READ_FILE_E, e)))?
        else {
            break;
        };
        n += 1;
        // Behind a transaction pool a session SET (pg_dump starts with several) wouldn't
        // reach the next statement and would stay for other clients.
        if conn.transaction_pooled() {
            if let Some(what) = crate::transaction::keeps_session_state(dialect, &st.text) {
                if what == crate::agent::guard::sql::DYNAMIC_SQL {
                    return Err(DbError::unsupported(tr!(
                        TRANSFER_SQL_FILE_TRANSACTION_POOL_DYNAMIC_SQL,
                        line = st.line,
                        rows = summary.rows
                    )));
                }
                return Err(DbError::unsupported(tr!(
                    TRANSFER_SQL_FILE_TRANSACTION_POOL,
                    line = st.line,
                    what,
                    rows = summary.rows
                ))
                .with_hint(trs!(COMMANDS_TRANSACTION_POOL_SESSION_STATEMENT_HINT)));
            }
        }
        // A write to a table whose CREATE TABLE failed, there with rows on another server:
        // not run (counted as skipped).
        if dialect == DbKind::Postgres && remote.writes_to_one(&*conn, &st.text).await {
            summary.skipped += 1;
            let (rows, skipped) = (summary.rows, summary.skipped);
            job.update(false, |p| {
                p.rows = rows;
                p.errors = skipped;
            });
            continue;
        }
        // Once more after "back up these tables too" (G6).
        'statement: loop {
            let guard = match hook {
                Some(h) => h.before(&st.text, n, st.line).await,
                None => Ok(None),
            };
            // Refused before it ran (by its backup).
            let before_run = guard.is_err();
            let r = match guard {
                Err(e) => Err(e),
                Ok(guard) => {
                    let run = conn.execute(&st.text, 1);
                    tokio::pin!(run);
                    let r = tokio::select! {
                        r = &mut run => r,
                        _ = job.cancelled() => {
                            let _ = conn.cancel().await;
                            let r = (&mut run).await;
                            let mut hint = None;
                            if let (Some(h), Some(g)) = (hook, guard) {
                                let half_way = r.is_err();
                                // What the backup says of a statement stopped half way stays
                                // with the stop (a CREATE OR REPLACE TABLE: the old table may be
                                // gone, its backup is kept); of one that had finished, nothing.
                                if let (Err(e), true) = (h.after(g, r.and(Err(job::cancelled()))).await, half_way) {
                                    hint = e.hint;
                                }
                            }
                            return Err(stopped(hint, hook));
                        }
                    };
                    match (hook, guard) {
                        (Some(h), Some(g)) => h.after(g, r).await,
                        _ => r,
                    }
                }
            };
            match r {
                Ok(results) => {
                    summary.rows += 1;
                    let n: u64 = results.iter().filter_map(|r| r.rows_affected).sum();
                    summary.affected = Some(summary.affected.unwrap_or(0) + n);
                }
                // The connection was pointed elsewhere meanwhile: nobody is asked and nothing is
                // skipped, the rest of the file doesn't run.
                Err(e) if crate::backup::before::is_changed(&e) => return Err(elsewhere(n, st.line, summary.rows)),
                // Stopped (also while a backup question was open): nothing more is asked.
                Err(e) if job::is_cancel(&e) || job.is_cancelled() => return Err(stopped(e.hint, hook)),
                Err(e) if e.kind == ErrorKind::Connection => {
                    return Err(e.with_hint(tr!(
                        TRANSFER_RAN_ROWS_STATEMENTS_CONNECTION_DROPPED,
                        rows = summary.rows,
                        n,
                        line = st.line
                    )));
                }
                Err(e) => {
                    // Tables the check after the statement found changed but not backed up
                    // (a trigger writes them): "back them up too and run it again" (third
                    // review G6), offered when the run has a backup hook.
                    let also: Option<Vec<String>> = hook
                        .filter(|_| e.code.as_deref() == Some("BACKUP_NOT_COVERED"))
                        .and(e.data.as_ref())
                        .and_then(|d| serde_json::from_value::<Vec<String>>(d["tables"].clone()).ok())
                        .filter(|t| !t.is_empty());
                    // Its backup needs a decision: "run it without one" (S6).
                    let without_backup = hook.is_some() && e.code.as_deref() == Some("BACKUP_DECISION");
                    let not_run = before_run && held_back(&e);
                    // The table is there already (and the file goes on, below).
                    let there = dialect == DbKind::Postgres && e.code.as_deref() == Some("42P07");
                    let decision = if skip_all {
                        Decision::Skip
                    } else {
                        // The panel shows where it stopped while the question is open.
                        let (rows, skipped) = (summary.rows, summary.skipped);
                        let bytes = read.load(std::sync::atomic::Ordering::Relaxed);
                        job.update(true, |p| {
                            p.rows = rows;
                            p.errors = skipped;
                            p.bytes = bytes;
                        });
                        job.ask(Question {
                            job_id: String::new(),
                            statement: n,
                            line: st.line,
                            sql: job::excerpt(&st.text, 300),
                            error: e.clone(),
                            backup: None,
                            also_back_up: also.clone(),
                            without_backup,
                        })
                        .await
                    };
                    match decision {
                        Decision::BackUpAlso if also.is_some() => {
                            if let (Some(h), Some(tables)) = (hook, also.as_ref()) {
                                match h.also_back_up(tables).await {
                                    Ok(()) => continue 'statement,
                                    Err(err) if crate::backup::before::is_changed(&err) => {
                                        return Err(elsewhere(n, st.line, summary.rows))
                                    }
                                    // Couldn't back them up: the statement stays not run, the
                                    // reason goes in the summary.
                                    Err(err) if err.code.as_deref() == Some("BACKUP_TOO_BIG") => {
                                        summary.notes.push(tr!(TRANSFER_STATEMENT_N_NOTE, n, message = err.message));
                                        summary.skipped += 1;
                                    }
                                    Err(err) => {
                                        summary.notes.push(tr!(TRANSFER_ALSO_BACKUP_FAILED, n, message = err.message));
                                        summary.skipped += 1;
                                    }
                                }
                            }
                        }
                        Decision::NoBackup if without_backup && hook.is_some_and(|h| h.without_backup_once()) => continue 'statement,
                        // (Answers to a backup question; a failure asks Skip / SkipAll / Abort.)
                        Decision::Skip | Decision::RowsOnly | Decision::NoBackup | Decision::BackUpAlso => {
                            summary.skipped += 1;
                            held += u64::from(not_run);
                        }
                        Decision::SkipAll => {
                            skip_all = true;
                            summary.skipped += 1;
                            held += u64::from(not_run);
                        }
                        Decision::Abort => {
                            // Stop pressed while the failure was asked about.
                            if job.is_cancelled() {
                                return Err(stopped(e.hint.clone(), hook));
                            }
                            // Held back by its backup: it didn't run, its own words say so.
                            let mut err = DbError::query(match not_run {
                                true => tr!(TRANSFER_STATEMENT_N_LINE_NOT_RUN, n, line = st.line, message = e.message),
                                false => tr!(TRANSFER_STATEMENT_N_LINE_LINE_FAILED, n, line = st.line, message = e.message),
                            });
                            err.code = e.code.clone();
                            err.detail = e.detail.clone();
                            // What the failure said comes first (a CREATE OR REPLACE TABLE that
                            // failed: the old table may be gone, its backup is kept).
                            let stopped = stopped_after(summary.rows, summary.skipped);
                            let hint = match &e.hint {
                                Some(h) => crate::i18n::join_sentences(h, &stopped),
                                None => stopped,
                            };
                            return Err(err.with_hint(hint));
                        }
                    }
                    if there {
                        remote.create_failed(&*conn, &st.text).await;
                    }
                }
            }
            break;
        }
        let bytes = read.load(std::sync::atomic::Ordering::Relaxed);
        let (rows, skipped) = (summary.rows, summary.skipped);
        job.update(false, |p| {
            p.rows = rows;
            p.errors = skipped;
            p.bytes = bytes;
        });
    }
    job.update(true, |p| {
        p.rows = summary.rows;
        p.errors = summary.skipped;
        p.bytes = size;
    });
    if let Some(h) = hook {
        summary.notes.extend(h.notes());
    }
    summary.notes.extend(remote.notes());
    let failed = summary.skipped - remote.skipped - held;
    if failed > 0 {
        summary.notes.push(tr!(
            TRANSFER_SKIPPED_ERRORS,
            skipped = job::count(failed)
        ));
    }
    if held > 0 {
        summary.notes.push(tr!(TRANSFER_SKIPPED_NOT_BACKED_UP, skipped = job::count(held)));
    }
    summary.elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
    Ok(summary)
}

#[cfg(test)]
mod tests {
    use super::{created_table, held_back, stopped_after, written_tables, RemoteTable, RemoteTables};
    use crate::error::DbError;

    /// Held back by its backup (it didn't run): a decision needed, a backup that failed, a
    /// scheduled run that doesn't run what can't be backed up. Not a statement that ran and was
    /// rolled back, a stop, a table that isn't there, or the statement's own error.
    #[test]
    fn held_back_by_its_backup() {
        for code in ["BACKUP_DECISION", "BACKUP_FAILED", "BACKUP_REQUIRED"] {
            assert!(held_back(&DbError::query("x").with_code(code)), "{code}");
        }
        for code in ["BACKUP_NOT_COVERED", "BACKUP_CANCELLED", "CANCELLED", "BACKUP_TABLE_NOT_FOUND", "BACKUP_TOO_BIG", "42P01", "1146 (42S02)"] {
            assert!(!held_back(&DbError::query("x").with_code(code)), "{code}");
        }
        assert!(!held_back(&DbError::query("x")));
    }

    /// Stopped at a failure: how many statements had run before it, and with none, that none had
    /// (not "the 0 statements before it"), or that none had succeeded when some were skipped (one
    /// that failed may still have done something: a CREATE OR REPLACE TABLE that dropped the old
    /// table).
    #[test]
    fn stopped_says_what_had_run_before() {
        use crate::i18n::{with_lang, Lang};
        with_lang(Lang::Zh, || {
            assert_eq!(stopped_after(0, 0), "已停止，前面没有执行过别的语句。");
            assert_eq!(stopped_after(0, 2), "已停止。前面没有执行成功的语句，跳过了 2 条。");
            assert_eq!(stopped_after(2, 0), "已停止。之前的 2 条语句已经执行，不会撤销。");
            assert_eq!(stopped_after(2, 1), "已停止。之前的 2 条语句已经执行，不会撤销。");
        });
        with_lang(Lang::En, || {
            assert_eq!(stopped_after(0, 0), "Stopped. No statement had run before it.");
            assert_eq!(stopped_after(0, 1), "Stopped. No statement before it succeeded; 1 was skipped.");
            assert_eq!(stopped_after(0, 3), "Stopped. No statement before it succeeded; 3 were skipped.");
            assert_eq!(stopped_after(1, 0), "Stopped. The statement before it already ran and won’t be undone.");
            assert_eq!(stopped_after(3, 2), "Stopped. The 3 statements before it already ran and won’t be undone.");
        });
    }

    fn skipped_writes(n: u64) -> RemoteTables {
        let table = |shown: &str, oid: Option<&str>| RemoteTable { shown: shown.into(), last: shown.into(), oid: oid.map(str::to_owned), skipped: n };
        RemoteTables { tables: vec![table("metrics", Some("16384")), table("unsure", None)], ..Default::default() }
    }

    /// Loading the file back into the same database with DROP … IF EXISTS would make a
    /// partitioned table with foreign partitions a plain local one: only an empty database is
    /// suggested.
    #[test]
    fn skipped_writes_counted_in_english() {
        use crate::i18n::{with_lang, Lang};
        let one = with_lang(Lang::En, || skipped_writes(1).notes());
        let two = with_lang(Lang::En, || skipped_writes(2).notes());
        for n in &one {
            assert!(n.contains("the file’s 1 statement writing to it wasn’t run,"), "{n}");
        }
        for n in &two {
            assert!(n.contains("the file’s 2 statements writing to it weren’t run,"), "{n}");
        }
    }

    #[test]
    fn skipped_writes_suggest_an_empty_database() {
        use crate::i18n::{with_lang, Lang};
        for n in [1, 2] {
            for (lang, empty) in [(Lang::Zh, "请把文件载入到一个空库"), (Lang::En, "load the file into an empty database")] {
                let notes = with_lang(lang, || skipped_writes(n).notes());
                assert_eq!(notes.len(), 2);
                for note in &notes {
                    assert!(note.ends_with(empty) && !note.contains("DROP"), "{note}");
                }
            }
        }
    }

    fn names(sql: &str) -> Vec<String> {
        written_tables(sql).unwrap().into_iter().map(|n| n.parts.join(".")).collect()
    }

    fn created(sql: &str) -> Option<(String, String)> {
        created_table(sql).map(|n| (n.shown, n.parts.join(".")))
    }

    #[test]
    fn the_table_a_create_makes() {
        assert_eq!(created("CREATE TABLE \"m\" (id int)"), Some(("\"m\"".into(), "m".into())));
        assert_eq!(created("create unlogged table Public.\"M\" (id int)"), Some(("Public.\"M\"".into(), "public.M".into())));
        assert_eq!(created_table("CREATE TABLE \"a.b\".\"c.d\" (id int)").map(|n| n.last().to_owned()), Some("c.d".into()));
        for sql in ["CREATE TEMP TABLE m (id int)", "CREATE INDEX m ON t (id)", "CREATE VIEW m AS SELECT 1", "INSERT INTO m VALUES (1)"] {
            assert_eq!(created(sql), None, "{sql}");
        }
    }

    #[test]
    fn the_tables_a_statement_writes() {
        assert_eq!(names("INSERT INTO \"m\" (\"id\") VALUES (1), (2)"), ["m"]);
        assert_eq!(names("insert into public.M values (1)"), ["public.m"]);
        // Unquoted, only ASCII letters are lower-cased (as PostgreSQL reads a name in UTF-8).
        assert_eq!(names("INSERT INTO MÉTRICS VALUES (1)"), ["mÉtrics"]);
        assert_eq!(names("WITH s AS (SELECT 1 AS x) INSERT INTO m SELECT x FROM s"), ["m"]);
        assert_eq!(names("WITH s AS (SELECT 1) SELECT * FROM s"), Vec::<String>::new());
        assert_eq!(names("UPDATE ONLY m SET v = 1"), ["m"]);
        assert_eq!(names("DELETE FROM s.\"M\" WHERE id = 1"), ["s.M"]);
        assert_eq!(names("MERGE INTO m USING t ON t.id = m.id WHEN MATCHED THEN DELETE"), ["m"]);
        assert_eq!(names("TRUNCATE TABLE ONLY a, s.b *, c RESTART IDENTITY CASCADE"), ["a", "s.b", "c"]);
        assert_eq!(names("TRUNCATE m"), ["m"]);
        assert_eq!(names("SELECT setval('m_id_seq', 3, true)"), Vec::<String>::new());
        assert_eq!(names("ALTER TABLE ONLY m ADD CONSTRAINT m_pkey PRIMARY KEY (id)"), Vec::<String>::new());
    }
}
