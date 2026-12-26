//! Running a comparison and a sync on live connections (no Tauri, so the integration tests
//! drive the same code).
//!
//! Comparing: each side on a connection of its own (never a query tab's session), with the
//! session set so values print the same way on both (PostgreSQL in UTC, ISO dates, shortest
//! exact floats, hex bytea; MySQL in UTC). Both tables stream through bounded channels into
//! the merge; only differing rows are kept, in the store.
//!
//! Tables without a key ([`MatchBy::Row`]) are compared by whole rows in two passes: the
//! first reads both sides and keeps a 128-bit hash of each row's normal form (16 bytes a row;
//! databases cannot sort every type the way the comparison needs, e.g. PostgreSQL `json`),
//! sorts the hashes and counts each one on both sides; the second reads again only the side
//! that has rows the other lacks and stores those rows, as many times as they are missing.
//!
//! Syncing: one transaction on all three databases. Groups of rows run as one statement; when
//! one fails, its rows run one by one to find the row that broke (PostgreSQL: after rolling
//! back, the statements before it run again and the group's rows go one by one under a
//! savepoint), then everything is rolled back. Stopping rolls back too.

use std::pin::pin;
use std::sync::Arc;
use std::time::Instant;

use serde::Serialize;
use tokio::sync::mpsc;

use super::merge::{merge, Counts, Found, Layout, Row, Rows, Sink};
use super::plan::{MatchBy, NotCompared, Role, TablePlan};
use super::script::{epilogue, prologue, Op, Render, Strategy, Unit, Units};
use super::store::{NewRow, Store, DIFFERENT, ONLY_SOURCE, ONLY_TARGET};
use super::value::{canon, encode_row, Cat, CompareOpts};
use crate::drivers::{DbKind, RelationalConnection, TxStatus};
use crate::error::{DbError, DbResult};
use crate::transfer::job::{cancelled, is_cancel, Job, Phase};
use crate::value::{RawValue, RowBatch};

/// Session settings so both sides print values alike.
pub async fn prepare_read(kind: DbKind, conn: &dyn RelationalConnection) -> DbResult<()> {
    match kind {
        DbKind::Postgres => {
            // The settings would not last, and could reach other clients of the pooler.
            if conn.transaction_pooled() {
                return Err(DbError::unsupported(trs!(DATA_DIFF_TRANSACTION_POOL)));
            }
            conn.execute(
                "SET TimeZone = 'UTC'; SET DateStyle = 'ISO, YMD'; SET IntervalStyle = 'postgres'; SET extra_float_digits = 3; SET bytea_output = 'hex'",
                1,
            )
            .await?;
        }
        DbKind::Mysql => {
            conn.execute("SET time_zone = '+00:00'", 1).await?;
            crate::plain_strings::mysql(conn, kind).await?;
        }
        _ => {}
    }
    Ok(())
}

/// Rows arriving from `stream_rows`.
struct ChanRows {
    rx: mpsc::Receiver<RowBatch>,
    batch: std::vec::IntoIter<Row>,
}

impl Rows for ChanRows {
    async fn next_row(&mut self) -> DbResult<Option<Row>> {
        loop {
            if let Some(r) = self.batch.next() {
                return Ok(Some(r));
            }
            match self.rx.recv().await {
                Some(RowBatch::Rows(rows)) => self.batch = rows.into_iter(),
                Some(RowBatch::Columns(_)) => {}
                None => return Ok(None),
            }
        }
    }
}

/// Collects differing rows and writes them to the store in batches.
struct StoreSink<'a> {
    store: Arc<Store>,
    t: u32,
    seq: i64,
    buf: Vec<NewRow>,
    enc: Vec<u8>,
    job: &'a Job,
    label: &'a str,
    est: u64,
    table_no: u32,
}

const FLUSH_ROWS: usize = 2000;

impl StoreSink<'_> {
    async fn flush(&mut self) -> DbResult<()> {
        if self.buf.is_empty() {
            return Ok(());
        }
        let rows = std::mem::take(&mut self.buf);
        let first = self.seq - rows.len() as i64;
        let store = self.store.clone();
        let t = self.t;
        crate::i18n::spawn_blocking(move || store.insert(t, first, &rows))
            .await
            .map_err(|e| DbError::internal(e.to_string()))?
    }

    fn encode(&mut self, r: &[RawValue]) -> Vec<u8> {
        encode_row(r, &mut self.enc);
        self.enc.clone()
    }
}

impl Sink for StoreSink<'_> {
    async fn found(&mut self, f: Found) -> DbResult<()> {
        let row = match f {
            Found::OnlySource(r) => NewRow {
                kind: ONLY_SOURCE,
                src: Some(self.encode(&r)),
                tgt: None,
                cols: Vec::new(),
            },
            Found::OnlyTarget(r) => NewRow {
                kind: ONLY_TARGET,
                src: None,
                tgt: Some(self.encode(&r)),
                cols: Vec::new(),
            },
            Found::Different { src, tgt, cols } => NewRow {
                kind: DIFFERENT,
                src: Some(self.encode(&src)),
                tgt: Some(self.encode(&tgt)),
                cols,
            },
        };
        self.buf.push(row);
        self.seq += 1;
        if self.buf.len() >= FLUSH_ROWS {
            self.flush().await?;
        }
        Ok(())
    }

    async fn tick(&mut self, c: &Counts) -> DbResult<()> {
        let (label, est, no) = (self.label, self.est, self.table_no);
        self.job.update(false, |p| {
            p.stage = if p.phase == Phase::CompareAgain {
                tr!(DATA_DIFF_COMPARING_AGAIN_LABEL, label)
            } else {
                tr!(DATA_DIFF_COMPARING_LABEL, label)
            };
            p.rows = c.source_rows.max(c.target_rows);
            p.total_rows = (est > 0).then_some(est);
            p.errors = c.diffs();
            p.items_done = no;
        });
        self.job.check()
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ColumnInfo {
    pub name: String,
    pub kind: &'static str,
    pub role: Role,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum TableStatus {
    Done,
    Error,
    Cancelled,
    /// Not reached (an earlier table was cancelled).
    Pending,
}

/// One table's result.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TableResult {
    pub name: String,
    pub status: TableStatus,
    pub counts: Counts,
    pub error: Option<DbError>,
    pub elapsed_ms: u64,
    pub columns: Vec<ColumnInfo>,
    pub key_n: usize,
    /// The target table when it has another name (paired by hand).
    pub target: Option<String>,
    pub match_by: MatchBy,
    pub match_text: String,
    pub not_compared: Vec<NotCompared>,
    pub notes: Vec<String>,
    pub filter: Option<String>,
}

impl TableResult {
    pub fn new(p: &TablePlan) -> Self {
        Self {
            name: p.name.clone(),
            status: TableStatus::Pending,
            counts: Counts::default(),
            error: None,
            elapsed_ms: 0,
            columns: p
                .cols
                .iter()
                .map(|c| ColumnInfo {
                    name: c.src.clone(),
                    kind: c.cat.label(),
                    role: c.role,
                })
                .collect(),
            key_n: p.key_n,
            target: (p.tgt_name != p.name).then(|| p.tgt_name.clone()),
            match_by: p.match_by,
            match_text: p.match_text.clone(),
            not_compared: p.not_compared.clone(),
            notes: p.notes.clone(),
            filter: p.filter.clone(),
        }
    }
}

/// Compares one table; differing rows go to the store under `t` (cleared first).
#[allow(clippy::too_many_arguments)]
pub async fn compare_table(
    kind: DbKind,
    src: &dyn RelationalConnection,
    tgt: &dyn RelationalConnection,
    plan: &TablePlan,
    t: u32,
    store: &Arc<Store>,
    opts: CompareOpts,
    job: &Job,
    table_no: u32,
) -> TableResult {
    let started = Instant::now();
    let mut res = TableResult::new(plan);
    let outcome = async {
        {
            let s = store.clone();
            crate::i18n::spawn_blocking(move || {
                s.clear_table(t)?;
                s.add_table(t)
            })
            .await
            .map_err(|e| DbError::internal(e.to_string()))??;
        }
        let cats: Vec<_> = plan.cols.iter().map(|c| c.cat.clone()).collect();
        let compared: Vec<usize> = plan.compared().collect();
        if plan.match_by == MatchBy::Row {
            let mut sink = StoreSink {
                store: store.clone(),
                t,
                seq: 0,
                buf: Vec::new(),
                enc: Vec::new(),
                job,
                label: &plan.name,
                est: plan.est_rows,
                table_no,
            };
            let rows = RowHasher {
                kind,
                cats: &cats,
                compared: &compared,
                opts,
            };
            let pr = RowProgress {
                job,
                label: &plan.name,
                est: plan.est_rows,
                table_no,
                seen: Default::default(),
            };
            let c = compare_rows(&rows, src, tgt, plan, &pr, &mut sink).await?;
            sink.flush().await?;
            return Ok(c);
        }
        let layout = Layout {
            kind,
            cats: &cats,
            modes: &plan.modes,
            key_n: plan.key_n,
            compared: &compared,
            opts,
        };
        let (txa, rxa) = mpsc::channel(4);
        let (txb, rxb) = mpsc::channel(4);
        let mut sink = StoreSink {
            store: store.clone(),
            t,
            seq: 0,
            buf: Vec::new(),
            enc: Vec::new(),
            job,
            label: &plan.name,
            est: plan.est_rows,
            table_no,
        };
        let merged = async {
            let c = merge(
                &layout,
                ChanRows {
                    rx: rxa,
                    batch: Vec::new().into_iter(),
                },
                ChanRows {
                    rx: rxb,
                    batch: Vec::new().into_iter(),
                },
                &mut sink,
            )
            .await?;
            sink.flush().await?;
            Ok::<_, DbError>(c)
        };
        let (ra, rb, rm) = tokio::join!(
            src.stream_rows(&plan.src_sql, txa),
            tgt.stream_rows(&plan.tgt_sql, txb),
            merged
        );
        // A side that failed ends its stream early: its error, not the merge's “missing” rows.
        ra.map_err(|e| e.with_hint(trs!(DATA_DIFF_COULDNT_READ_SOURCE_DATA)))?;
        rb.map_err(|e| e.with_hint(trs!(DATA_DIFF_COULDNT_READ_TARGET_DATA)))?;
        rm
    }
    .await;
    res.elapsed_ms = started.elapsed().as_millis() as u64;
    match outcome {
        Ok(c) => {
            res.counts = c;
            res.status = TableStatus::Done;
        }
        Err(e) => {
            let s = store.clone();
            let _ = crate::i18n::spawn_blocking(move || s.clear_table(t)).await;
            res.status = if is_cancel(&e) {
                TableStatus::Cancelled
            } else {
                TableStatus::Error
            };
            if res.status == TableStatus::Error {
                res.error = Some(e);
            }
        }
    }
    res
}

// ---- Whole rows ------------------------------------------------------------------------------

/// The identity of a whole row: a 128-bit hash of the normal forms of its compared columns
/// (two SipHash runs with different prefixes; fixed keys, so the same everywhere).
struct RowHasher<'a> {
    kind: DbKind,
    cats: &'a [Cat],
    compared: &'a [usize],
    opts: CompareOpts,
}

impl RowHasher<'_> {
    fn hash(&self, row: &Row) -> u128 {
        use std::hash::{Hash, Hasher};
        #[allow(deprecated)] // SipHasher: fixed keys on purpose (stable across runs)
        let (mut a, mut b) = (
            std::hash::SipHasher::new_with_keys(0x6462_636c_6965_6e74, 0x726f_7768_6173_6831),
            std::hash::SipHasher::new_with_keys(0x7768_6f6c_6520_726f, 0x7773_2068_6173_6832),
        );
        for &i in self.compared {
            let c = canon(self.kind, &self.cats[i], &row[i], self.opts);
            c.hash(&mut a);
            c.hash(&mut b);
        }
        ((a.finish() as u128) << 64) | b.finish() as u128
    }
}

/// Reads one side whole: `f` gets every row; `tick` every 4096 rows (progress, stopping).
async fn each_row(
    conn: &dyn RelationalConnection,
    sql: &str,
    mut f: impl FnMut(Row),
    tick: impl Fn(u64) -> DbResult<()>,
) -> DbResult<u64> {
    let (tx, rx) = mpsc::channel(4);
    let mut rows = ChanRows {
        rx,
        batch: Vec::new().into_iter(),
    };
    let read = async {
        let mut n = 0u64;
        while let Some(r) = rows.next_row().await? {
            f(r);
            n += 1;
            if n.is_multiple_of(4096) {
                tick(n)?;
            }
        }
        Ok::<_, DbError>(n)
    };
    let (rs, rn) = tokio::join!(conn.stream_rows(sql, tx), read);
    // A failed read ends the stream early: its error first. Stopping drops the receiver,
    // which ends the producer too.
    match (rs, rn) {
        (_, Err(e)) if is_cancel(&e) => Err(e),
        (Err(e), _) => Err(e),
        (_, r) => r,
    }
}

/// Where whole-row progress goes.
struct RowProgress<'a> {
    job: &'a Job,
    label: &'a str,
    est: u64,
    table_no: u32,
    seen: std::sync::Mutex<(u64, u64)>,
}

impl RowProgress<'_> {
    fn tick(&self, side: usize, n: u64, pass: &str) -> DbResult<()> {
        let rows = {
            let mut s = self.seen.lock().unwrap_or_else(|e| e.into_inner());
            if side == 0 {
                s.0 = n;
            } else {
                s.1 = n;
            }
            s.0.max(s.1)
        };
        let (label, est, no) = (self.label, self.est, self.table_no);
        self.job.update(false, |p| {
            p.stage = if p.phase == Phase::CompareAgain {
                tr!(DATA_DIFF_COMPARING_AGAIN_LABEL_WHOLE_ROW_PASS, label, pass)
            } else {
                tr!(DATA_DIFF_COMPARING_LABEL_WHOLE_ROW_PASS, label, pass)
            };
            p.rows = rows;
            p.total_rows = (est > 0).then_some(est);
            p.items_done = no;
        });
        self.job.check()
    }
}

/// Compares two tables row by row as wholes (no key). See the module comment.
async fn compare_rows<S: Sink>(
    h: &RowHasher<'_>,
    src: &dyn RelationalConnection,
    tgt: &dyn RelationalConnection,
    plan: &TablePlan,
    pr: &RowProgress<'_>,
    sink: &mut S,
) -> DbResult<Counts> {
    // Pass 1: hashes of both sides, read at the same time.
    let cap = plan.est_rows.min(4_000_000) as usize;
    let (mut a, mut b): (Vec<u128>, Vec<u128>) = (Vec::with_capacity(cap), Vec::with_capacity(cap));
    let (ra, rb) = tokio::join!(
        each_row(
            src,
            &plan.src_sql,
            |r| a.push(h.hash(&r)),
            |n| pr.tick(0, n, trs!(DATA_DIFF_FIRST_PASS))
        ),
        each_row(
            tgt,
            &plan.tgt_sql,
            |r| b.push(h.hash(&r)),
            |n| pr.tick(1, n, trs!(DATA_DIFF_FIRST_PASS))
        ),
    );
    ra.map_err(|e| e.with_hint(trs!(DATA_DIFF_COULDNT_READ_SOURCE_DATA)))?;
    rb.map_err(|e| e.with_hint(trs!(DATA_DIFF_COULDNT_READ_TARGET_DATA)))?;
    a.sort_unstable();
    b.sort_unstable();

    // Count each hash on both sides; keep the ones whose counts differ (source − target).
    let mut c = Counts {
        source_rows: a.len() as u64,
        target_rows: b.len() as u64,
        ..Default::default()
    };
    let mut net: std::collections::HashMap<u128, i64> = std::collections::HashMap::new();
    let run_len = |v: &[u128], k: usize| v[k..].iter().take_while(|x| **x == v[k]).count();
    let (mut i, mut j) = (0usize, 0usize);
    while i < a.len() || j < b.len() {
        let order = match (a.get(i), b.get(j)) {
            (Some(x), Some(y)) => x.cmp(y),
            (Some(_), None) => std::cmp::Ordering::Less,
            _ => std::cmp::Ordering::Greater,
        };
        match order {
            std::cmp::Ordering::Less => {
                let n = run_len(&a, i);
                net.insert(a[i], n as i64);
                i += n;
            }
            std::cmp::Ordering::Greater => {
                let n = run_len(&b, j);
                net.insert(b[j], -(n as i64));
                j += n;
            }
            std::cmp::Ordering::Equal => {
                let (n, m) = (run_len(&a, i), run_len(&b, j));
                c.same += n.min(m) as u64;
                if n != m {
                    net.insert(a[i], n as i64 - m as i64);
                }
                i += n;
                j += m;
            }
        }
    }
    drop((a, b));
    sink.tick(&c).await?;

    // Pass 2: the rows themselves, from the side that has them, as many as are missing,
    // straight into the store.
    for side in [0usize, 1] {
        let wanted: u64 = net
            .values()
            .filter(|v| if side == 0 { **v > 0 } else { **v < 0 })
            .map(|v| v.unsigned_abs())
            .sum();
        if wanted == 0 {
            continue;
        }
        let (conn, sql) = if side == 0 {
            (src, &plan.src_sql)
        } else {
            (tgt, &plan.tgt_sql)
        };
        let (tx, rx) = mpsc::channel(4);
        let mut rows = ChanRows {
            rx,
            batch: Vec::new().into_iter(),
        };
        let mut found = 0u64;
        let read = async {
            let mut n = 0u64;
            while let Some(r) = rows.next_row().await? {
                n += 1;
                if n.is_multiple_of(4096) {
                    pr.tick(side, n, trs!(DATA_DIFF_SECOND_PASS))?;
                }
                if found == wanted {
                    continue;
                }
                let Some(v) = net.get_mut(&h.hash(&r)) else {
                    continue;
                };
                if (side == 0 && *v > 0) || (side == 1 && *v < 0) {
                    *v += if side == 0 { -1 } else { 1 };
                    found += 1;
                    sink.found(if side == 0 {
                        Found::OnlySource(r)
                    } else {
                        Found::OnlyTarget(r)
                    })
                    .await?;
                }
            }
            Ok::<_, DbError>(())
        };
        let (rs, rn) = tokio::join!(conn.stream_rows(sql, tx), read);
        rn?;
        rs.map_err(|e| {
            e.with_hint(if side == 0 {
                trs!(DATA_DIFF_COULDNT_READ_SOURCE_DATA)
            } else {
                trs!(DATA_DIFF_COULDNT_READ_TARGET_DATA)
            })
        })?;
        // Rows that changed between the two reads are not reported.
        if side == 0 {
            c.only_source = found;
        } else {
            c.only_target = found;
        }
    }
    sink.tick(&c).await?;
    Ok(c)
}

// ---- Sync -------------------------------------------------------------------------------------

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Failure {
    pub table: String,
    /// The statement that failed (one row when it could be found), shortened.
    pub statement: String,
    /// The row's key (`id = 5`); empty when the group as a whole failed.
    pub key: String,
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ApplyOutcome {
    pub ok: bool,
    pub cancelled: bool,
    pub rolled_back: bool,
    pub inserted: u64,
    pub updated: u64,
    pub deleted: u64,
    pub statements: u64,
    pub elapsed_ms: u64,
    pub error: Option<DbError>,
    pub failure: Option<Failure>,
}

/// Can several statements go in one request (fewer round trips for UPDATE groups)?
fn joins_statements(kind: DbKind) -> bool {
    matches!(kind, DbKind::Postgres | DbKind::Mysql)
}

async fn exec(conn: &dyn RelationalConnection, sql: &str) -> DbResult<()> {
    conn.execute(sql, 1).await.map(|_| ())
}

/// Runs `sql`; stopping the job cancels it on the server.
async fn exec_cancellable(conn: &dyn RelationalConnection, sql: &str, job: &Job) -> DbResult<()> {
    let mut run = pin!(exec(conn, sql));
    tokio::select! {
        r = &mut run => r,
        _ = job.cancelled() => {
            let _ = conn.cancel().await;
            let _ = run.await;
            Err(cancelled())
        }
    }
}

fn shorten(sql: &str) -> String {
    const MAX: usize = 4000;
    if sql.len() <= MAX {
        sql.to_owned()
    } else {
        let mut end = MAX;
        while !sql.is_char_boundary(end) {
            end -= 1;
        }
        tr!(
            DATA_DIFF_HEAD_SQL_COUNT_BYTES_TOTAL,
            head = &sql[..end],
            sql_count = sql.len()
        )
    }
}

pub struct Sync<'a> {
    pub kind: DbKind,
    pub conn: &'a dyn RelationalConnection,
    pub render: Render<'a>,
    pub plans: &'a [TablePlan],
    pub tids: &'a [u32],
    pub store: &'a Store,
    pub st: &'a Strategy,
    pub job: &'a Job,
    /// Rows to change, for progress.
    pub total: u64,
}

impl Sync<'_> {
    fn units(&self) -> DbResult<Units<'_>> {
        Units::new(self.kind, self.plans, self.tids, self.store, self.st)
    }

    async fn run_unit(&self, u: &Unit) -> DbResult<u64> {
        let stmts = self.render.statements(u);
        if stmts.is_empty() {
            return Ok(0);
        }
        if stmts.len() > 1 && joins_statements(self.kind) {
            // Groups of ~1 MiB at most.
            let mut group = String::new();
            for s in &stmts {
                if !group.is_empty() && group.len() + s.len() > 1 << 20 {
                    exec_cancellable(self.conn, &group, self.job).await?;
                    group.clear();
                }
                if !group.is_empty() {
                    group.push_str(";\n");
                }
                group.push_str(s);
            }
            exec_cancellable(self.conn, &group, self.job).await?;
        } else {
            for s in &stmts {
                exec_cancellable(self.conn, s, self.job).await?;
            }
        }
        Ok(stmts.len() as u64)
    }

    /// Runs the whole sync in one transaction.
    pub async fn run(&self) -> ApplyOutcome {
        let started = Instant::now();
        let mut out = ApplyOutcome::default();
        let res = self.run_inner(&mut out).await;
        out.elapsed_ms = started.elapsed().as_millis() as u64;
        match res {
            Ok(()) => out.ok = true,
            Err((e, failure)) => {
                let _ = exec(self.conn, "ROLLBACK").await;
                if self.kind == DbKind::Mysql && self.st.fk_checks_off {
                    let _ = exec(self.conn, "SET FOREIGN_KEY_CHECKS = 1").await;
                }
                out.rolled_back = true;
                out.cancelled = is_cancel(&e);
                if !out.cancelled {
                    out.error = Some(e);
                    out.failure = failure;
                }
                out.inserted = 0;
                out.updated = 0;
                out.deleted = 0;
            }
        }
        out
    }

    #[allow(clippy::result_large_err)] // once per sync
    async fn run_inner(&self, out: &mut ApplyOutcome) -> Result<(), (DbError, Option<Failure>)> {
        let plain = |e: DbError| (e, None);
        for s in prologue(self.kind, self.st) {
            exec(self.conn, &s).await.map_err(plain)?;
        }
        let mut units = self.units().map_err(plain)?;
        let mut index = 0usize;
        let mut done = 0u64;
        let mut last_table = None;
        while let Some(u) = units.next_unit().map_err(plain)? {
            self.job.check().map_err(plain)?;
            match self.run_unit(&u).await {
                Ok(n) => {
                    out.statements += n;
                    let rows = self.render.rows(&u);
                    match u.op {
                        Op::Insert => out.inserted += rows,
                        Op::Update => out.updated += rows,
                        Op::Delete => out.deleted += rows,
                        _ => {}
                    }
                    done += rows;
                    let (name, total) = (&self.plans[u.table].name, self.total);
                    // Always shown when moving on to another table.
                    let moved = last_table.replace(u.table) != Some(u.table);
                    self.job.update(moved, |p| {
                        p.stage = tr!(DATA_DIFF_SYNCING_NAME, name);
                        p.rows = done;
                        p.total_rows = Some(total);
                    });
                }
                Err(e) if is_cancel(&e) => return Err((e, None)),
                Err(e) => {
                    let failure = self.locate(&u, index, &e).await;
                    let e = failure.as_ref().and_then(|(_, fe)| fe.clone()).unwrap_or(e);
                    let mut f = failure.map(|(f, _)| f).unwrap_or_else(|| Failure {
                        table: self.plans[u.table].name.clone(),
                        statement: shorten(&self.render.statements(&u).join(";\n")),
                        key: String::new(),
                    });
                    f.statement = shorten(&f.statement);
                    return Err((e, Some(f)));
                }
            }
            index += 1;
        }
        for s in epilogue(self.kind, self.st) {
            if let Err(e) = exec(self.conn, &s).await {
                let hint = if s == "COMMIT" {
                    trs!(DATA_DIFF_FOREIGN_KEY_CHECK_COMMIT_FAILED)
                } else {
                    ""
                };
                let e = if hint.is_empty() {
                    e
                } else {
                    e.with_hint(hint)
                };
                return Err((
                    e,
                    Some(Failure {
                        table: String::new(),
                        statement: s,
                        key: String::new(),
                    }),
                ));
            }
        }
        Ok(())
    }

    /// Finds the row of unit `u` (the `index`-th) that fails: its statement, key and error.
    async fn locate(
        &self,
        u: &Unit,
        index: usize,
        first: &DbError,
    ) -> Option<(Failure, Option<DbError>)> {
        let singles = self.render.singles(u);
        if singles.len() <= 1 && u.op != Op::Update {
            let (sql, key) = singles.into_iter().next()?;
            return Some((
                Failure {
                    table: self.plans[u.table].name.clone(),
                    statement: sql,
                    key,
                },
                None,
            ));
        }
        let table = self.plans[u.table].name.clone();
        match self.kind {
            DbKind::Postgres => {
                // The transaction is aborted: roll back, run everything before this group again,
                // then its rows one by one under a savepoint.
                let _ = exec(self.conn, "ROLLBACK").await;
                for s in prologue(self.kind, self.st) {
                    exec(self.conn, &s).await.ok()?;
                }
                let mut units = self.units().ok()?;
                for _ in 0..index {
                    let prev = units.next_unit().ok()??;
                    self.job.check().ok()?;
                    self.run_unit(&prev).await.ok()?;
                }
                for (sql, key) in singles {
                    exec(self.conn, "SAVEPOINT dbclient_sync").await.ok()?;
                    if let Err(e) = exec(self.conn, &sql).await {
                        return Some((
                            Failure {
                                table,
                                statement: sql,
                                key,
                            },
                            Some(e),
                        ));
                    }
                    exec(self.conn, "RELEASE SAVEPOINT dbclient_sync")
                        .await
                        .ok()?;
                }
                let _ = first;
                None
            }
            _ => {
                // MySQL / SQLite: a failed statement leaves the transaction open (unless the
                // server rolled it back, e.g. a deadlock: then nothing more runs).
                if self.conn.tx_status() != TxStatus::Active {
                    return None;
                }
                for (sql, key) in singles {
                    if let Err(e) = exec(self.conn, &sql).await {
                        return Some((
                            Failure {
                                table,
                                statement: sql,
                                key,
                            },
                            Some(e),
                        ));
                    }
                    if self.conn.tx_status() != TxStatus::Active {
                        return None;
                    }
                }
                None
            }
        }
    }
}
