//! How 1.15.0 asked the catalog: one query at a time, each straight to the server. Kept word
//! for word as the standard answer for the queries sent ahead (`drivers::ahead`, 1.15.1):
//! which tables and rows are backed up, what is refused and what is asked must not differ in
//! anything. Only in debug builds, and only run with
//! [`COMPARE`] set or from `tests/backup_lookups.rs`.
//!
//! Not changed along with the code it checks: a new rule goes into the real one only when the
//! comparison is meant to end.
#![allow(dead_code, unused_imports)]

use std::collections::VecDeque;
use std::sync::atomic::AtomicBool;

use super::before::*;
use super::capture::{self, Tbl};
use super::follow::{self, Act, Budget, Edge, Found, Graph, Hit, Job, Member, Node, Seed, *};
use super::format::{Attach, ColDef, InboundFk, Named, TableRec, Trigger};
use super::model::Op;
use super::scope::{self, Effect, RowSel, Scope, Unknown};
use super::size;
use crate::design::model::*;
use crate::design::read::*;
use crate::drivers::{DbKind, RelationalConnection, TableRef};
use crate::error::{DbError, DbResult};
use crate::transfer::dump::*;
use crate::transfer::sqlgen::{self, quote, string_literal, table_name};
use crate::value::Cell;

/// Set (to anything): every plan and every table's record read for a backup is read again the
/// old way, and a difference panics. Makes any test a comparison.
pub const COMPARE: &str = "DBC_COMPARE_LOOKUPS";

type Row = Vec<Option<String>>;

pub fn comparing() -> bool {
    std::env::var_os(COMPARE).is_some()
}

/// How often something was compared: a comparison that never ran proves nothing.
pub static COMPARED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Table sizes and row estimates move on their own (autovacuum, other tests): a difference that
/// is real stays.
const TRIES: u32 = 4;

async fn again(what: &str, n: u32, new: &str, old: &str) {
    if n + 1 == TRIES {
        panic!("OLD LOOKUP DIFFERS ({what})\n  now: {new}\n  old: {old}");
    }
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
}

/// A statement failed inside the caller's transaction (PostgreSQL): nothing can be read any more.
fn ended(conn: &dyn RelationalConnection) -> bool {
    conn.tx_status() == crate::drivers::TxStatus::Failed
}

/// A plan to compare, without what 1.15.1 added to the tables' records: the old lookups don't
/// have it.
pub fn text_of(plan: &DbResult<Plan>) -> String {
    let Ok(plan) = plan else { return format!("{plan:?}") };
    let mut plan = plan.clone();
    // (2.0.0 names a foreign partition as one, and MariaDB's system-versioned tables and
    // sequences as such; the old lookups called them views. They didn't see what a dropped
    // database loses either.)
    match &plan.why {
        Some(Why::ForeignPartition { table }) => {
            let name = table.rsplit_once('.').map_or(table.as_str(), |(_, n)| n).to_owned();
            plan.why = Some(Why::View { name });
        }
        Some(Why::Versioned { table: name } | Why::Sequence { name }) => plan.why = Some(Why::View { name: name.clone() }),
        _ => {}
    }
    plan.not_backed_up.clear();
    if let Some(j) = plan.job.as_mut() {
        j.recs.iter_mut().for_each(|(_, r)| (r.relation, r.defaults_as_values) = (None, false));
    }
    format!("{plan:?}")
}

pub async fn scope_both_ways(
    kind: DbKind,
    conn: &dyn RelationalConnection,
    database: Option<&str>,
    s: Scope,
    bound: bool,
    limit_bytes: u64,
    counted: bool,
) -> DbResult<Plan> {
    let mut n = 0;
    loop {
        let new = Box::pin(plan_scope_now(kind, conn, database, s.clone(), bound, limit_bytes, counted)).await;
        // (2.0.0 asks before another PostgreSQL database is dropped; the old lookups took its
        // name for a schema of this one.)
        if ended(conn) || !s.dropped_databases.is_empty() {
            return new;
        }
        let old = Box::pin(plan_scope(kind, conn, database, s.clone(), bound, limit_bytes, counted)).await;
        let (a, b) = (text_of(&new), text_of(&old));
        if a == b {
            COMPARED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            return new;
        }
        again("plan", n, &a, &b).await;
        n += 1;
    }
}

pub async fn grid_both_ways(kind: DbKind, conn: &dyn RelationalConnection, g: &GridRows, limit_bytes: u64, counted: bool) -> DbResult<Plan> {
    let mut n = 0;
    loop {
        let new = Box::pin(plan_grid_now(kind, conn, g, limit_bytes, counted)).await;
        if ended(conn) {
            return new;
        }
        let old = Box::pin(plan_grid(kind, conn, g, limit_bytes, counted)).await;
        let (a, b) = (text_of(&new), text_of(&old));
        if a == b {
            COMPARED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            return new;
        }
        again("grid", n, &a, &b).await;
        n += 1;
    }
}

/// `rec` as just read for a backup, against the old way.
pub async fn check_rec(conn: &dyn RelationalConnection, kind: DbKind, t: &Tbl, rec: &TableRec) {
    if comparing() {
        check_rec_always(conn, kind, t, rec).await;
    }
}

pub async fn check_rec_always(conn: &dyn RelationalConnection, kind: DbKind, t: &Tbl, rec: &TableRec) {
    // (What 1.15.1 added isn't in the old lookups.)
    let text = |r: &TableRec| format!("{:?}", TableRec { relation: None, standard_strings: false, defaults_as_values: false, ..r.clone() });
    let mut a = text(rec);
    for n in 0.. {
        let Ok(back) = crate::plain_strings::read(conn, kind).await else { return };
        let old = table_rec(conn, kind, t).await;
        back.end(conn).await;
        if ended(conn) {
            return;
        }
        let b = old.as_ref().map(|r| format!("{r:?}")).unwrap_or_else(|e| format!("{e:?}"));
        if a == b {
            COMPARED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            return;
        }
        again("record", n, &a, &b).await;
        a = capture::table_rec(conn, kind, t).await.map(|r| text(&r)).unwrap_or_else(|e| format!("{e:?}"));
    }
}

// ---- backup/before.rs

pub async fn plan_scope(
    kind: DbKind,
    conn: &dyn RelationalConnection,
    database: Option<&str>,
    mut s: Scope,
    bound: bool,
    limit_bytes: u64,
    counted: bool,
) -> DbResult<Plan> {
    let mut plan = Plan { enabled: true, op: s.op, limit_bytes, ..Default::default() };
    if s.harmless() && s.calls.is_empty() {
        return Ok(plan);
    }
    let mut db = default_db(kind, database);
    // MySQL: unqualified names mean the session's current database, which a `USE` run
    // earlier (a statement of the same file, an earlier run in the tab) may have changed.
    if kind == DbKind::Mysql {
        if let Some(cur) = query(conn, "SELECT DATABASE()").await?.first().map(|x| get(x, 0)).filter(|d| !d.is_empty()) {
            db = cur;
        }
    }
    if let Some(u) = &s.unknown {
        plan.mode = Mode::Unknown;
        plan.needs_decision = true;
        plan.why = Some(match u {
            Unknown::Program { keyword } => Why::Program { keyword: keyword.clone() },
            Unknown::Unreadable => Why::Unreadable,
            Unknown::Unfamiliar { keyword } => Why::Unfamiliar { keyword: keyword.clone() },
            Unknown::Transaction { keyword } => Why::Transaction { keyword: keyword.clone() },
            Unknown::NameContext { keyword } => Why::NameContext { keyword: keyword.clone() },
            // (2.0.0 reads MariaDB's DELETE HISTORY; 1.18.0 took HISTORY for a table.)
            Unknown::History { table } => Why::History { table: table.clone() },
        });
        return Ok(plan);
    }
    if let Some(f) = user_function(kind, conn, &db, &s.calls).await {
        plan.mode = Mode::Unknown;
        plan.needs_decision = true;
        plan.why = Some(Why::Function { name: f });
        return Ok(plan);
    }
    if s.harmless() {
        return Ok(plan);
    }
    let unknown = |mut plan: Plan, why: Why| {
        plan.mode = Mode::Unknown;
        plan.needs_decision = true;
        plan.why = Some(why);
        Ok(plan)
    };
    // Resolve the names against the catalog.
    let mut resolved: Vec<(Tbl, bool)> = Vec::new(); // (table, structure only)
    let mut temp: Option<String> = None;
    let mut named: Vec<(Tbl, bool)> = Vec::new(); // (table, only inserted into)
    for t in &s.targets {
        match resolve(kind, conn, &db, t.schema.as_deref(), &t.name).await? {
            Resolved::Table(tbl) => {
                named.push((tbl.clone(), t.inserted));
                push_target(&mut resolved, tbl, t.effect == Effect::Structure);
            }
            // `temp.t`: asked about like a table of any other attached file.
            Resolved::Temp(name) if kind == DbKind::Sqlite && t.schema.is_some() => {
                temp = temp.or(Some(name));
            }
            Resolved::Temp(name) => {
                let n = Note::Temporary { table: name };
                if !plan.notes.contains(&n) {
                    plan.notes.push(n);
                }
            }
            Resolved::View(name) => return unknown(plan, Why::View { name }),
            Resolved::Ambiguous => return unknown(plan, Why::Ambiguous { name: t.name.clone() }),
            Resolved::Missing => {
                // Not there: the statement fails on its own, unless it says IF EXISTS or the
                // script creates it first. Otherwise the name may be read differently than
                // here (case, search path): don't guess a table.
                let created = s.created.iter().any(|c| c.eq_ignore_ascii_case(&t.name));
                if t.effect == Effect::Data && !s.if_exists && !created {
                    return unknown(plan, Why::NotFound { name: t.name.clone() });
                }
            }
        }
    }
    if let Some(table) = temp {
        plan.databases = databases_of(kind, conn, &db, &resolved, true).await?;
        return unknown(plan, Why::OtherDatabase { table, database: "temp".into(), linked: false });
    }
    for sc in &s.dropped_schemas {
        for t in capture::list_tables(conn, kind, if kind == DbKind::Postgres { &db } else { sc }, (kind == DbKind::Postgres).then_some(sc.as_str())).await? {
            push_target(&mut resolved, t, false);
        }
    }
    if kind == DbKind::Postgres {
        for (sc, idx) in &s.dropped_indexes {
            let reg = match sc {
                Some(sc) => table_name(kind, Some(sc), idx),
                None => quote(kind, idx),
            };
            let r = query(
                conn,
                &format!(
                    "SELECT n.nspname, c.relname FROM pg_index i JOIN pg_class c ON c.oid = i.indrelid \
                     JOIN pg_namespace n ON n.oid = c.relnamespace WHERE i.indexrelid = to_regclass({})",
                    lit(kind, &reg)
                ),
            )
            .await?;
            if let Some(row) = r.first() {
                push_target(&mut resolved, Tbl { database: db.clone(), schema: Some(get(row, 0)), name: get(row, 1) }, true);
            }
        }
        // (2.0.0 reads every schema of `DROP SCHEMA a, b`, adds their partitions and, with
        // CASCADE, what other schemas lose; 1.18.0 looked at the first schema's own tables. The
        // same lookups here, one at a time, to compare the rest.)
        if let Some(why) = super::before::dropped_elsewhere(conn, &db, &s, &mut resolved).await? {
            return unknown(plan, why);
        }
    }
    if resolved.is_empty() {
        return Ok(plan);
    }
    // The tables the statement names, before adding children / cascades.
    let named_data = resolved.iter().filter(|(_, so)| !so).count();
    // PostgreSQL inheritance children and partitions: each backed up on its own (ONLY);
    // a partitioned table holds no rows itself (structure only).
    let mut partitioned = false;
    // UPDATE, DELETE or MERGE on a table this account may not see every row of. Without a
    // condition on its columns they also reach rows the SELECT policies hide. (Where an upsert
    // meets such a row, the server refuses.)
    let mut unseen: Option<String> = None;
    if kind == DbKind::Postgres {
        let data: Vec<Tbl> = resolved.iter().filter(|(_, so)| !so).map(|(t, _)| t.clone()).collect();
        // These reach the rows the account is shown; TRUNCATE, DROP and ALTER (and a mix, or
        // what isn't known) every row.
        let shown_only = matches!(s.op, Some(Op::Update | Op::Delete));
        for t in data {
            for m in pg_family(conn, &db, &t).await? {
                let (member, seen) = (m.t.clone(), !m.rls || m.t == t && shown_only);
                let upsert = named.iter().any(|(x, _)| x == &t) && named.iter().all(|(x, inserted)| x != &t || *inserted);
                if m.rls && m.t == t && !upsert {
                    unseen.get_or_insert(member.display());
                }
                match m.relkind.as_str() {
                    // Read on its own (ONLY): row level security of its own hides rows there
                    // that the statement changes through the parent.
                    _ if !seen && m.t == t => return unknown(plan, Why::RowsHidden { table: member.display() }),
                    _ if !seen => return unknown(plan, Why::CascadeHidden { table: member.display() }),
                    "p" => {
                        partitioned = true;
                        match resolved.iter_mut().find(|(x, _)| x == &member) {
                            Some(e) => e.1 = true,
                            None => resolved.push((member.clone(), true)),
                        }
                    }
                    "r" => push_target(&mut resolved, member.clone(), false),
                    // A foreign table as a partition: its rows are elsewhere.
                    _ => return unknown(plan, Why::View { name: member.name.clone() }),
                }
            }
        }
    }
    // Foreign keys that act on other tables when rows of these go.
    let data_targets: Vec<Tbl> = resolved.iter().filter(|(_, so)| !so).map(|(t, _)| t.clone()).collect();
    if let (Some(sets), Some(t)) = (s.sets.as_mut(), data_targets.first()) {
        rowid_names(kind, conn, t, sets.iter_mut().map(|c| &mut c.col)).await?;
    }
    let replacing = if data_targets.is_empty() { Vec::new() } else { follow::sqlite_replacing(conn, kind, "main").await? };
    let hit = match s.op {
        Some(Op::Delete) => Some(Hit::delete()),
        // REPLACE deletes the conflicting rows first (UPDATE OR REPLACE also updates).
        Some(Op::Update) if s.replaces => Some(Hit::delete_and_update()),
        // Moving a row to another partition can count as deleting it.
        Some(Op::Update) if partitioned => Some(Hit::delete_and_update()),
        Some(Op::Update) => Some(Hit::update(s.sets.as_ref().map(|v| v.iter().map(|c| c.col.clone()).collect()))),
        // Imports that empty the table or overwrite rows; a data sync deletes and updates.
        Some(Op::Import | Op::DataSync) => Some(Hit::delete_and_update()),
        // TRUNCATE … CASCADE empties every table referencing these, whatever ON DELETE says.
        Some(Op::Truncate) | Some(Op::DropTable) if s.cascade => Some(Hit::all()),
        // SQLite DROP TABLE deletes the rows first, and emptying a table is a DELETE: ON DELETE
        // actions run.
        Some(Op::DropTable | Op::Truncate | Op::SchemaSync) if kind == DbKind::Sqlite => Some(Hit::delete()),
        _ => None,
    };
    let graph = match &hit {
        Some(h) if !data_targets.is_empty() => {
            let starts: Vec<(Tbl, Hit)> = data_targets.iter().map(|t| (t.clone(), h.clone())).collect();
            match build(conn, kind, &starts, &replacing).await {
                Ok(g) => g,
                // Too many tables to follow: the user decides.
                Err(e) if e.code.as_deref() == Some(follow::TOO_MANY) => return unknown(plan, Why::Unreadable),
                Err(e) => return Err(e),
            }
        }
        _ => None,
    };
    // Rows this account can't see would be missing from the backup without a word.
    if let Some(n) = graph.iter().flat_map(|g| &g.nodes).find(|n| n.hidden) {
        return unknown(plan, Why::CascadeHidden { table: n.t.display() });
    }
    let cascaded: Vec<Tbl> = graph.as_ref().map(|g| g.reached(&data_targets)).unwrap_or_default();
    for n in graph.iter().flat_map(|g| &g.nodes).filter(|n| cascaded.contains(&n.t)) {
        push_target(&mut resolved, n.t.clone(), n.partitioned);
    }
    if let Some(why) = other_database(kind, &db, &resolved, &cascaded) {
        plan.databases = databases_of(kind, conn, &db, &resolved, false).await?;
        return unknown(plan, why);
    }
    // SQLite `ON CONFLICT REPLACE`: rows the change collides with go too, whatever the WHERE
    // says. Whole tables then, the linked ones as well.
    let collides = hit.as_ref().is_some_and(|h| h.update.is_some()) && data_targets.iter().any(|t| follow::named(&replacing, &t.name))
        || graph.as_ref().is_some_and(|g| g.replaces(&replacing));
    // Triggers and rules that may write elsewhere.
    for t in resolved.iter().filter(|(_, so)| !so).map(|(t, _)| t) {
        let (trig, rule) = writes_elsewhere(kind, conn, t).await;
        if trig {
            plan.notes.push(Note::Trigger { table: t.display() });
        }
        if rule {
            plan.notes.push(Note::Rule { table: t.display() });
        }
    }
    // Rows mode: one table named, a reusable WHERE, a key on it (and on its children), and a
    // key on every table foreign keys reach.
    let mut rows_ok = !bound && s.rows.is_some() && !s.replaces && !collides && named_data == 1 && !(partitioned && graph.is_some());
    let mut job = Job { graph, ..Default::default() };
    // Why a table couldn't be read (a lock, a timeout): the size query after it may only say
    // "the transaction is aborted".
    let mut unread: Option<crate::error::DbError> = None;
    if rows_ok {
        if let (Some(sel), Some(hit)) = (&s.rows, &hit) {
            job.seeds = data_targets.iter().map(|t| follow::Seed { t: t.clone(), hit: hit.clone(), sel: sel.clone(), new_key: None }).collect();
            // SQLite, a key that isn't the rowid: which row had which key is noted also where no
            // foreign key follows it, so that the restore gives the row its old key back.
            if let ([t], None, Some(sets), DbKind::Sqlite) = (data_targets.as_slice(), &job.graph, &s.sets, kind) {
                // (What can't be read here is said where the backup is made.)
                if let Ok(rec) = table_rec(conn, kind, t).await {
                    if super::rowids::beside_key(kind, &rec) && sets.iter().any(|c| follow::named(&rec.key, &c.col)) {
                        job.graph = Some(follow::Graph::alone(t, hit));
                        job.recs.push((t.clone(), rec));
                    }
                }
            }
        }
        if job.graph.is_some() {
            rows_ok = !job.seeds.is_empty();
            if rows_ok {
                unread = load_recs(&mut job, conn, kind).await.err();
                rows_ok = unread.is_none() && job.keyed();
            }
            if rows_ok {
                new_keys(kind, &mut job, s.sets.as_deref());
            }
        } else {
            for t in &data_targets {
                match has_key(kind, conn, t).await {
                    Ok(true) => {}
                    r => {
                        rows_ok = false;
                        unread = r.err();
                        break;
                    }
                }
            }
        }
    }
    // Whole tables: nothing counts the rows afterwards, as rows mode does.
    if let (false, Some(table)) = (rows_ok, &unseen) {
        return unknown(plan, Why::RowsHidden { table: table.clone() });
    }
    // How many rows foreign keys delete / change, for the confirmation.
    let counts = if rows_ok && counted && job.graph.is_some() { Box::pin(count_reached(kind, conn, &job)).await } else { None };
    let reached_of = |t: &Tbl| -> Option<Reached> {
        let h = job.graph.as_ref()?.nodes.iter().find(|n| &n.t == t)?.through.clone()?;
        let mut r = Reached { deletes: h.delete || h.all, updates: h.update.is_some(), ..Default::default() };
        if let Some(c) = &counts {
            let (d, u) = c.iter().find(|(x, _)| x == t).map(|(_, n)| *n).unwrap_or_default();
            (r.deleted, r.updated) = (Some(d), Some(u));
        }
        Some(r)
    };
    let (ests, size_cause) = size::tables_why(conn, kind, &resolved.iter().map(|(t, _)| t.clone()).collect::<Vec<_>>()).await;
    let mut total: u64 = 0;
    let mut unknown_size = false;
    let mut reached_bytes = 0u64;
    for (t, so) in &resolved {
        let e = ests.get(t).copied().unwrap_or_default();
        let reached = reached_of(t);
        let whole = rows_ok && job.whole.contains(t);
        if whole {
            reached_bytes = reached_bytes.saturating_add(e.bytes.unwrap_or(0));
        } else if let (Some(r), Some(b), Some(n)) = (&reached, e.bytes, e.rows) {
            reached_bytes = reached_bytes.saturating_add((r.deleted.unwrap_or(0) + r.updated.unwrap_or(0)).saturating_mul(b / n.max(1)));
        }
        if !so {
            match e.bytes {
                Some(b) => total += b,
                None => unknown_size = true,
            }
        }
        let cascade = cascaded.contains(t);
        // Counted and none: the confirmation doesn't name it.
        if cascade && reached.is_some_and(|r| r.deleted == Some(0) && r.updated == Some(0)) {
            continue;
        }
        plan.tables.push(PlanTable {
            schema: t.schema.clone(),
            name: t.name.clone(),
            bytes: e.bytes,
            rows: e.rows,
            structure_only: *so,
            cascade,
            whole,
            reached,
        });
    }
    plan.resolved = resolved;
    plan.rows_available = rows_ok;
    if rows_ok {
        plan.mode = Mode::Rows;
        // Kept even though the size isn't needed here: when the query failed inside a
        // transaction, it is why the backup after it fails.
        plan.size_cause = size_cause;
        // The rows' size: the estimated number of rows times the table's average row.
        if let (Some(sel), Some(first)) = (&s.rows, data_targets.first()) {
            let e = ests.get(first).copied().unwrap_or_default();
            let avg = match (e.bytes, e.rows) {
                (Some(b), Some(r)) if r > 0 => Some(b / r.max(1)),
                _ => None,
            };
            let n = estimate_rows(kind, conn, first, sel, avg, limit_bytes).await;
            if let (Some(n), Some(avg)) = (n, avg) {
                let mut bytes = n.saturating_mul(avg.max(1));
                // Statistics can be stale (analyzed when the table was small): before asking,
                // count once, within a time limit, and size from the real numbers.
                if bytes > limit_bytes {
                    if let Some(checked) = recount(kind, conn, first, sel, e.bytes.unwrap_or(0), limit_bytes).await {
                        bytes = checked;
                    }
                }
                let bytes = bytes.saturating_add(reached_bytes);
                plan.total_bytes = Some(bytes);
                plan.too_big = bytes > limit_bytes;
                plan.needs_decision = plan.too_big;
            }
        }
        plan.rows = s.rows;
        plan.unseen = unseen;
        plan.job = Some(Box::new(job));
        return Ok(plan);
    }
    plan.mode = Mode::Tables;
    plan.total_bytes = (!unknown_size).then_some(total);
    plan.size_unknown = unknown_size && !data_targets.is_empty() || unknown_size && !cascaded.is_empty();
    if plan.size_unknown {
        plan.size_cause = unread.and_then(|e| e.code).or(size_cause);
    }
    plan.too_big = !unknown_size && total > limit_bytes;
    plan.needs_decision = plan.too_big || plan.size_unknown;
    Ok(plan)
}

/// Counts the rows foreign keys delete / change, without locking any, within `size::TIMEOUT`.
/// `None`: took too long, too many, or couldn't be read (the backup itself reads them again
/// and stops if it can't). PostgreSQL: in a transaction or savepoint of its own with a
/// statement timeout, so neither a timeout nor an error ends the user's transaction.
pub(super) async fn count_reached(kind: DbKind, conn: &dyn RelationalConnection, job: &Job) -> Option<Vec<(Tbl, (u64, u64))>> {
    use crate::drivers::TxStatus;
    const SP: &str = "dbc_backup_count";
    let cancel = AtomicBool::new(false);
    let ms = size::TIMEOUT.as_millis();
    let b = follow::Budget { bytes: None, rows: Some(200_000), deadline: Some(std::time::Instant::now() + size::TIMEOUT), cancel: &cancel };
    let idle = conn.tx_status() == TxStatus::Idle;
    if kind == DbKind::Postgres {
        let open = if idle { "BEGIN READ ONLY".to_owned() } else { format!("SAVEPOINT {SP}") };
        conn.execute(&open, 0).await.ok()?;
        let _ = conn.execute(&format!("SET LOCAL statement_timeout = {ms}"), 0).await;
        let r = Box::pin(follow::collect(conn, kind, job, false, &b)).await;
        if idle {
            let _ = conn.execute("ROLLBACK", 0).await;
        } else {
            let _ = conn.execute(&format!("ROLLBACK TO SAVEPOINT {SP}"), 0).await;
            let _ = conn.execute(&format!("RELEASE SAVEPOINT {SP}"), 0).await;
        }
        return Some(r.ok()?.iter().map(|f| (f.t.clone(), f.cascaded())).collect());
    }
    match tokio::time::timeout(size::TIMEOUT, follow::collect(conn, kind, job, false, &b)).await {
        Ok(r) => Some(r.ok()?.iter().map(|f| (f.t.clone(), f.cascaded())).collect()),
        Err(_) => {
            let _ = conn.cancel().await;
            None
        }
    }
}

/// The rows' size from real counts, when the estimate says too big: the rows in the table and
/// the rows the WHERE selects (stopped once surely over the limit), each within
/// `size::TIMEOUT` (cancelled after). `None`: in a transaction, took too long, failed or
/// reached the cap; the estimate stands.
async fn recount(kind: DbKind, conn: &dyn RelationalConnection, t: &Tbl, sel: &RowSel, table_bytes: u64, limit: u64) -> Option<u64> {
    // Cancelling a statement inside an open transaction would end it (PostgreSQL): not then.
    if !matches!(kind, DbKind::Postgres | DbKind::Mysql | DbKind::Sqlite) || conn.tx_status() != crate::drivers::TxStatus::Idle {
        return None;
    }
    let table = timed_count(conn, &format!("SELECT count(*) FROM {}", t.qualified(kind))).await?;
    let avg = (table_bytes / table.max(1)).max(1);
    let stop = (limit / avg).saturating_add(1);
    let alias = sel.alias.as_ref().map(|a| format!(" AS {}", quote(kind, a))).unwrap_or_default();
    let selected = timed_count(
        conn,
        &format!("SELECT count(*) FROM (SELECT 1 FROM {}{alias} WHERE ({}) LIMIT {stop}) AS dbc_n", t.qualified(kind), sel.where_sql),
    )
    .await?;
    // Stopped at the cap: surely over the limit, and the count says no more than that.
    if selected >= stop {
        return None;
    }
    Some(selected.saturating_mul(avg))
}

async fn timed_count(conn: &dyn RelationalConnection, sql: &str) -> Option<u64> {
    match tokio::time::timeout(size::TIMEOUT, query(conn, sql)).await {
        Ok(Ok(r)) => r.first().map(|x| get(x, 0)).and_then(|s| s.parse().ok()),
        Ok(Err(_)) => None,
        Err(_) => {
            let _ = conn.cancel().await;
            None
        }
    }
}

/// How many rows a WHERE selects: the planner's estimate (PostgreSQL, MySQL) or a count that
/// stops after what the limit allows and after 1.5 s (SQLite). `None`: can't tell.
async fn estimate_rows(kind: DbKind, conn: &dyn RelationalConnection, t: &Tbl, sel: &RowSel, avg: Option<u64>, limit: u64) -> Option<u64> {
    let alias = sel.alias.as_ref().map(|a| format!(" AS {}", quote(kind, a))).unwrap_or_default();
    let from = format!("{}{alias} WHERE ({})", t.qualified(kind), sel.where_sql);
    match kind {
        DbKind::Postgres => {
            let r = query(conn, &format!("EXPLAIN (FORMAT JSON) SELECT 1 FROM {from}")).await.ok()?;
            let text = r.first().map(|x| get(x, 0))?;
            let v: serde_json::Value = serde_json::from_str(&text).ok()?;
            v.get(0)?.get("Plan")?.get("Plan Rows")?.as_f64().map(|f| f.max(0.0) as u64)
        }
        DbKind::Mysql => {
            let r = query(conn, &format!("EXPLAIN SELECT 1 FROM {from}")).await.ok()?;
            let row = r.first()?;
            // id, select_type, table, partitions, type, possible_keys, key, key_len, ref, rows, filtered, Extra
            let rows: f64 = get(row, 9).parse().ok()?;
            let filtered: f64 = get(row, 10).parse().unwrap_or(100.0);
            Some((rows * filtered / 100.0).max(0.0) as u64)
        }
        DbKind::Sqlite => {
            let stop = limit / avg.unwrap_or(1).max(1) + 1;
            let sql = format!("SELECT count(*) FROM (SELECT 1 FROM {from} LIMIT {stop})");
            match tokio::time::timeout(size::TIMEOUT, query(conn, &sql)).await {
                Ok(Ok(r)) => r.first().map(|x| get(x, 0)).and_then(|s| s.parse().ok()),
                Ok(Err(_)) => None,
                Err(_) => {
                    let _ = conn.cancel().await;
                    None
                }
            }
        }
        _ => None,
    }
}

enum Resolved {
    Table(Tbl),
    /// A temporary table of this session.
    Temp(String),
    View(String),
    Missing,
    /// More than one table matches (names that differ only in case).
    Ambiguous,
}

/// Finds the table a name means, as the server reads it. PostgreSQL names come folded from
/// `scope` (unquoted → lower case), so they are matched exactly. MySQL follows
/// `lower_case_table_names` (0: exact; else case-insensitive). SQLite names never differ only
/// in case.
async fn resolve(kind: DbKind, conn: &dyn RelationalConnection, db: &str, schema: Option<&str>, name: &str) -> DbResult<Resolved> {
    match kind {
        DbKind::Postgres => {
            let reg = match schema {
                Some(sc) => table_name(kind, Some(sc), name),
                None => quote(kind, name),
            };
            let r = query(
                conn,
                &format!(
                    "SELECT n.nspname, c.relname, c.relkind, c.relpersistence FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
                     WHERE c.oid = to_regclass({})",
                    lit(kind, &reg)
                ),
            )
            .await?;
            Ok(match r.first() {
                Some(row) if get(row, 3) == "t" => Resolved::Temp(get(row, 1)),
                Some(row) => match get(row, 2).as_str() {
                    "r" | "p" => Resolved::Table(Tbl { database: db.to_owned(), schema: Some(get(row, 0)), name: get(row, 1) }),
                    "v" | "m" | "f" => Resolved::View(get(row, 1)),
                    _ => Resolved::Missing,
                },
                None => Resolved::Missing,
            })
        }
        DbKind::Mysql => {
            let d = schema.unwrap_or(db);
            let lctn = query(conn, "SELECT @@lower_case_table_names").await.ok().and_then(|r| r.first().map(|x| get(x, 0)));
            let sensitive = lctn.as_deref() == Some("0");
            let r = query(
                conn,
                &format!(
                    "SELECT TABLE_SCHEMA, TABLE_NAME, TABLE_TYPE FROM information_schema.TABLES WHERE LOWER(TABLE_SCHEMA) = LOWER({}) AND LOWER(TABLE_NAME) = LOWER({})",
                    lit(kind, d),
                    lit(kind, name)
                ),
            )
            .await?;
            let hits: Vec<_> = r
                .iter()
                .filter(|row| !sensitive || (get(row, 1) == name && get(row, 0) == d))
                .collect();
            Ok(match hits.as_slice() {
                // Not in the catalog but readable in this session: a temporary table.
                [] => match conn.execute(&format!("SELECT 1 FROM {} LIMIT 0", table_name(kind, Some(d), name)), 0).await {
                    Ok(_) => Resolved::Temp(name.to_owned()),
                    Err(e) if matches!(e.code.as_deref().and_then(|c| c.split(' ').next()), Some("1146" | "1049")) => Resolved::Missing,
                    Err(e) => return Err(e),
                },
                [row] if get(row, 2) == "BASE TABLE" => Resolved::Table(Tbl { database: get(row, 0), schema: None, name: get(row, 1) }),
                [row] => Resolved::View(get(row, 1)),
                _ => Resolved::Ambiguous,
            })
        }
        DbKind::Sqlite => {
            // A temporary table comes first when the name has no schema (as SQLite reads it).
            if schema.is_none() || schema.is_some_and(|s| s.eq_ignore_ascii_case("temp")) {
                let t = query(conn, &format!("SELECT name FROM temp.sqlite_master WHERE type = 'table' AND name = {} COLLATE NOCASE", lit(kind, name))).await?;
                if let Some(row) = t.first() {
                    return Ok(Resolved::Temp(get(row, 0)));
                }
            }
            let d = schema.unwrap_or(db);
            let r = match query(
                conn,
                &format!(
                    "SELECT type, name FROM {}.sqlite_master WHERE type IN ('table', 'view') AND name = {} COLLATE NOCASE",
                    quote(kind, d),
                    lit(kind, name)
                ),
            )
            .await
            {
                Ok(r) => r,
                Err(e) => return if attached(conn, d).await == Some(false) { Ok(Resolved::Missing) } else { Err(e) },
            };
            Ok(match r.as_slice() {
                [] => Resolved::Missing,
                [row] if get(row, 0) == "table" => Resolved::Table(Tbl { database: d.to_owned(), schema: None, name: get(row, 1) }),
                [row] => Resolved::View(get(row, 1)),
                _ => Resolved::Ambiguous,
            })
        }
        _ => Ok(Resolved::Missing),
    }
}

/// A called function that the user wrote (and that can change data): the tables it touches
/// can't be told.
pub async fn user_function(kind: DbKind, conn: &dyn RelationalConnection, db: &str, calls: &[String]) -> Option<String> {
    if calls.is_empty() {
        return None;
    }
    let list: Vec<String> = calls.iter().map(|c| lit(kind, c)).collect();
    let sql = match kind {
        DbKind::Postgres => format!(
            "SELECT p.proname FROM pg_proc p JOIN pg_namespace n ON n.oid = p.pronamespace \
             WHERE lower(p.proname) IN ({}) AND n.nspname NOT IN ('pg_catalog', 'information_schema') \
             AND p.provolatile = 'v' LIMIT 1",
            list.join(", ")
        ),
        DbKind::Mysql => format!(
            "SELECT ROUTINE_NAME FROM information_schema.ROUTINES WHERE ROUTINE_SCHEMA = {} AND LOWER(ROUTINE_NAME) IN ({}) LIMIT 1",
            lit(kind, db),
            list.join(", ")
        ),
        _ => return None,
    };
    match query(conn, &sql).await {
        Ok(r) => r.first().map(|row| get(row, 0)),
        // Can't check: treat as unknown (the safe side).
        Err(_) => calls.first().cloned(),
    }
}

/// (triggers, rules) on a table, which may write other tables. Can't check: say so (the
/// safe side).
async fn writes_elsewhere(kind: DbKind, conn: &dyn RelationalConnection, t: &Tbl) -> (bool, bool) {
    let sql = match kind {
        DbKind::Postgres => {
            let reg = lit(kind, &table_name(kind, Some(t.schema.as_deref().unwrap_or("public")), &t.name));
            format!(
                "SELECT EXISTS (SELECT 1 FROM pg_trigger WHERE tgrelid = {reg}::regclass AND NOT tgisinternal), \
                 EXISTS (SELECT 1 FROM pg_rewrite WHERE ev_class = {reg}::regclass AND rulename <> '_RETURN')"
            )
        }
        DbKind::Mysql => format!(
            "SELECT EXISTS (SELECT 1 FROM information_schema.TRIGGERS WHERE EVENT_OBJECT_SCHEMA = {} AND EVENT_OBJECT_TABLE = {}), 0",
            lit(kind, &t.database),
            lit(kind, &t.name)
        ),
        DbKind::Sqlite => format!(
            "SELECT EXISTS (SELECT 1 FROM {}.sqlite_master WHERE type = 'trigger' AND tbl_name = {}), 0",
            quote(kind, &t.database),
            lit(kind, &t.name)
        ),
        _ => return (false, false),
    };
    let yes = |v: String| matches!(v.as_str(), "t" | "true" | "1");
    match query(conn, &sql).await {
        Ok(r) => match r.first() {
            Some(row) => (yes(get(row, 0)), yes(get(row, 1))),
            None => (false, false),
        },
        Err(_) => (true, false),
    }
}

/// `Err`: the table couldn't be read (a lock…), kept for the question that follows.
async fn has_key(kind: DbKind, conn: &dyn RelationalConnection, t: &Tbl) -> DbResult<bool> {
    Ok(!table_rec(conn, kind, t).await?.key.is_empty())
}

/// Plans the backup of a grid save: the rows themselves, and through foreign keys whatever
/// goes or changes with them. Without a foreign key that acts: only the rows, no row read. When
/// they can't be followed row by row (a table without a key), the tables whole, within the
/// limit, or the user decides.
pub async fn plan_grid(kind: DbKind, conn: &dyn RelationalConnection, g: &GridRows, limit_bytes: u64, counted: bool) -> DbResult<Plan> {
    use super::format::{KeyVal, Moved};
    use crate::transfer::value::XValue;
    let deletes = g.rows.iter().any(|r| r.hit.delete);
    let mut plan = Plan { enabled: true, mode: Mode::Rows, op: Some(if deletes { Op::GridDelete } else { Op::GridEdit }), limit_bytes, ..Default::default() };
    let mut job = Job { by_key: !g.zoned, moved_key: g.key.clone(), ..Default::default() };
    // Rows with the same change together, a few hundred per statement.
    let mut kinds: Vec<(Hit, Vec<Vec<XValue>>)> = Vec::new();
    for r in &g.rows {
        match kinds.iter_mut().find(|(h, _)| h == &r.hit) {
            Some((_, v)) => v.push(r.key.clone()),
            None => kinds.push((r.hit.clone(), vec![r.key.clone()])),
        }
        if let Some(new) = &r.new_key {
            let val = |v: &[XValue]| -> Option<Vec<KeyVal>> {
                v.iter().map(|x| if let XValue::Text(s) = x { Some(KeyVal::Text(s.clone())) } else { None }).collect()
            };
            if let (Some(from), Some(to)) = (val(&r.key), val(new)) {
                if from != to {
                    let set = r.hit.update.clone().flatten();
                    job.moved.push((g.t.clone(), Moved { from, to, set }));
                }
            }
        }
    }
    for (h, _) in &mut kinds {
        if let Some(Some(cols)) = &mut h.update {
            rowid_names(kind, conn, &g.t, cols.iter_mut()).await?;
        }
    }
    let replacing = follow::sqlite_replacing(conn, kind, "main").await?;
    let mut all = Hit::default();
    for (h, keys) in &kinds {
        all.add(h);
        for chunk in keys.chunks(follow::CHUNK) {
            let Some(sel) = key_where(kind, &g.key, chunk) else { continue };
            job.seeds.push(follow::Seed { t: g.t.clone(), hit: h.clone(), sel, new_key: None });
        }
    }
    // Rows the save adds or changes may make SQLite delete others (`ON CONFLICT REPLACE`).
    let collides = follow::named(&replacing, &g.t.name) && (g.inserts || all.update.is_some());
    if collides {
        all.add(&Hit::delete_and_update());
    }
    if job.seeds.is_empty() && !collides {
        plan.mode = Mode::None;
        return Ok(plan);
    }
    let start = [(g.t.clone(), all)];
    let own = |plan: &mut Plan, reached: Option<Reached>| {
        plan.tables.insert(0, PlanTable { schema: g.t.schema.clone(), name: g.t.name.clone(), bytes: None, rows: None, structure_only: false, cascade: false, whole: false, reached });
    };
    plan.rows_available = true;
    plan.resolved = vec![(g.t.clone(), false)];
    let decide = |mut plan: Plan, why: Why| {
        plan.mode = Mode::Unknown;
        plan.needs_decision = true;
        plan.rows_available = false;
        plan.why = Some(why);
        plan
    };
    if let Some(why) = other_database(kind, &g.t.database, &[(g.t.clone(), false)], &[]) {
        plan.databases = databases_of(kind, conn, &g.t.database, &[(g.t.clone(), false)], false).await?;
        return Ok(decide(plan, why));
    }
    job.graph = match build(conn, kind, &start, &replacing).await {
        Ok(None) if !collides => {
            own(&mut plan, None);
            plan.job = Some(Box::new(job));
            return Ok(plan);
        }
        Ok(g) => g,
        Err(e) if e.code.as_deref() == Some(follow::TOO_MANY) => return Ok(decide(plan, Why::Unreadable)),
        Err(e) => return Err(e),
    };
    let nodes = job.graph.as_ref().map(|g| g.nodes.clone()).unwrap_or_default();
    if let Some(n) = nodes.iter().find(|n| n.hidden) {
        return Ok(decide(plan, Why::CascadeHidden { table: n.t.display() }));
    }
    let all_tables: Vec<(Tbl, bool)> = std::iter::once(&g.t).chain(nodes.iter().map(|n| &n.t)).map(|t| (t.clone(), false)).collect();
    let linked: Vec<Tbl> = nodes.iter().filter(|n| n.t != g.t).map(|n| n.t.clone()).collect();
    if let Some(why) = other_database(kind, &g.t.database, &all_tables, &linked) {
        plan.databases = databases_of(kind, conn, &g.t.database, &all_tables, false).await?;
        return Ok(decide(plan, why));
    }
    let collides = collides || job.graph.as_ref().is_some_and(|x| x.replaces(&replacing));
    let mut family: Vec<Tbl> = vec![g.t.clone()];
    let mut split = false;
    if kind == DbKind::Postgres {
        // Rows of a partitioned table are in its partitions: those tables whole (below).
        let members = pg_family(conn, &g.t.database, &g.t).await?;
        if let Some(m) = members.iter().find(|m| m.t != g.t && m.hidden()) {
            return Ok(decide(plan, Why::CascadeHidden { table: m.t.display() }));
        }
        split = members.iter().any(|m| m.relkind == "p") || members.len() > 1;
        family = members.into_iter().filter(|m| m.relkind != "p").map(|m| m.t).collect();
    }
    let rows_ok = !split && !collides && load_recs(&mut job, conn, kind).await.is_ok() && job.keyed();
    let counts = if rows_ok && counted { Box::pin(count_reached(kind, conn, &job)).await } else { None };
    let reached_of = |n: &follow::Node| {
        n.through.as_ref().map(|h| {
            let c = counts.as_ref().map(|c| c.iter().find(|(t, _)| t == &n.t).map(|(_, n)| *n).unwrap_or_default());
            Reached { deletes: h.delete, updates: h.update.is_some(), deleted: c.map(|c| c.0), updated: c.map(|c| c.1) }
        })
    };
    if !nodes.iter().any(|n| n.t == g.t) {
        own(&mut plan, None);
    }
    for n in &nodes {
        let reached = reached_of(n);
        if n.t == g.t {
            own(&mut plan, reached);
            continue;
        }
        plan.resolved.push((n.t.clone(), n.partitioned));
        if reached.is_some_and(|r| r.deleted == Some(0) && r.updated == Some(0)) {
            continue;
        }
        plan.tables.push(PlanTable { schema: n.t.schema.clone(), name: n.t.name.clone(), bytes: None, rows: None, structure_only: n.partitioned, cascade: true, whole: rows_ok && job.whole.contains(&n.t), reached });
    }
    if rows_ok {
        plan.job = Some(Box::new(job));
        return Ok(plan);
    }
    // Whole tables.
    plan.mode = Mode::Tables;
    plan.rows_available = false;
    if split {
        let rest: Vec<(Tbl, bool)> = std::mem::take(&mut plan.resolved).into_iter().filter(|(t, _)| t != &g.t).collect();
        for (t, so) in family.into_iter().map(|t| (t, false)).chain(rest) {
            push_target(&mut plan.resolved, t, so);
        }
    }
    let data: Vec<Tbl> = plan.resolved.iter().filter(|(_, so)| !so).map(|(t, _)| t.clone()).collect();
    let (ests, cause) = size::tables_why(conn, kind, &data).await;
    let mut total = Some(0u64);
    for t in &data {
        let e = ests.get(t).copied().unwrap_or_default();
        total = total.zip(e.bytes).map(|(a, b)| a.saturating_add(b));
        if let Some(p) = plan.tables.iter_mut().find(|p| p.name == t.name && p.schema == t.schema) {
            (p.bytes, p.rows) = (e.bytes, e.rows);
        }
    }
    plan.total_bytes = total;
    plan.size_unknown = total.is_none();
    plan.size_cause = if plan.size_unknown { cause } else { None };
    plan.too_big = total.is_some_and(|t| t > limit_bytes);
    plan.needs_decision = plan.too_big || plan.size_unknown;
    Ok(plan)
}

/// SQLite: `rowid`, `_rowid_` and `oid` are other names of the INTEGER PRIMARY KEY column (or
/// of the rowid itself), unless the table really has a column called that.
async fn rowid_names<'c>(kind: DbKind, conn: &dyn RelationalConnection, t: &Tbl, cols: impl Iterator<Item = &'c mut String>) -> DbResult<()> {
    let mut cols: Vec<&mut String> = cols.filter(|c| ["rowid", "_rowid_", "oid"].iter().any(|a| c.eq_ignore_ascii_case(a))).collect();
    if kind != DbKind::Sqlite || cols.is_empty() {
        return Ok(());
    }
    let sql = format!("SELECT name, type, pk FROM pragma_table_xinfo({}, {})", lit(kind, &t.name), lit(kind, if t.database.is_empty() { "main" } else { &t.database }));
    let rows = query(conn, &sql).await?;
    let pk: Vec<_> = rows.iter().filter(|r| get(r, 2) != "0").collect();
    let alias = match pk.as_slice() {
        [r] if get(r, 1).eq_ignore_ascii_case("INTEGER") => get(r, 0),
        _ => capture::SQLITE_ROWID.to_owned(),
    };
    for c in cols.iter_mut().filter(|c| !rows.iter().any(|r| get(r, 0).eq_ignore_ascii_case(c))) {
        **c = alias.clone();
    }
    Ok(())
}

/// The databases of the tables a change touches, the tab's (`current`) first. `temp`: it
/// changes a temporary table too (SQLite).
async fn databases_of(kind: DbKind, conn: &dyn RelationalConnection, current: &str, tables: &[(Tbl, bool)], temp: bool) -> DbResult<Vec<PlanDatabase>> {
    let sqlite = kind == DbKind::Sqlite;
    let mut out: Vec<PlanDatabase> = Vec::new();
    for name in tables.iter().map(|(t, _)| t.database.as_str()).chain(temp.then_some("temp")) {
        let name = if sqlite && name.is_empty() { "main" } else { name };
        if !out.iter().any(|d| if sqlite { d.name.eq_ignore_ascii_case(name) } else { d.name == name }) {
            let here = if sqlite { name.eq_ignore_ascii_case("main") } else { name == current };
            out.push(PlanDatabase { name: name.to_owned(), current: here, file: None });
        }
    }
    if sqlite {
        // seq, name, file
        let files = query(conn, "PRAGMA database_list").await?;
        for d in &mut out {
            d.file = files.iter().find(|r| get(r, 1).eq_ignore_ascii_case(&d.name)).map(|r| get(r, 2)).or(Some(String::new()));
        }
    }
    out.sort_by_key(|d| !d.current);
    Ok(out)
}

fn push_target(v: &mut Vec<(Tbl, bool)>, t: Tbl, structure_only: bool) {
    if let Some(e) = v.iter_mut().find(|(x, _)| x == &t) {
        e.1 = e.1 && structure_only;
    } else {
        v.push((t, structure_only));
    }
}

/// The first table that isn't in the database the change is about: one backup can't hold both
/// (and 1.14.0 would restore it into a table of the same name here). `reached`: the tables
/// only foreign keys change.
fn other_database(kind: DbKind, current: &str, tables: &[(Tbl, bool)], reached: &[Tbl]) -> Option<Why> {
    let home = match kind {
        DbKind::Sqlite => "main",
        // `other.t` alone: the backup belongs to that database.
        DbKind::Mysql => &tables.first()?.0.database,
        _ => return None,
    };
    let here = |t: &Tbl| if kind == DbKind::Sqlite { t.database.is_empty() || t.database.eq_ignore_ascii_case(home) } else { t.database == home };
    let off = || tables.iter().map(|(t, _)| t).filter(|t| !here(t));
    // The table the statement names before one that only goes along.
    let t = off().find(|t| !reached.contains(t)).or_else(|| off().next())?;
    let linked = reached.contains(t);
    // Two databases in one statement: name the one that isn't the tab's.
    let t = if linked || t.database != current { t } else { &tables.first()?.0 };
    Some(Why::OtherDatabase { table: t.display(), database: t.database.clone(), linked })
}

/// An UPDATE that sets key columns to values that can be worked out from the row: each key
/// column's new value as SQL, so a restore gives the rows their old keys back.
fn new_keys(kind: DbKind, job: &mut Job, sets: Option<&[scope::SetCol]>) {
    let Some(sets) = sets else { return };
    for s in &mut job.seeds {
        let Some((_, rec)) = job.recs.iter().find(|(t, _)| t == &s.t) else { continue };
        let set = |k: &str| sets.iter().rev().find(|c| c.col.eq_ignore_ascii_case(k));
        if !rec.key.iter().any(|k| set(k).is_some()) {
            continue;
        }
        s.new_key = rec
            .key
            .iter()
            .map(|k| match set(k) {
                Some(c) => c.expr.clone(),
                None if kind == DbKind::Sqlite && k == capture::SQLITE_ROWID => Some("rowid".to_owned()),
                None => Some(quote(kind, k)),
            })
            .collect();
    }
}

fn lit(kind: DbKind, s: &str) -> String {
    string_literal(kind, s)
}

// ---- backup/follow.rs

/// The foreign keys pointing at `t`, its own ones included.
pub async fn edges(conn: &dyn RelationalConnection, kind: DbKind, t: &Tbl) -> DbResult<Vec<Edge>> {
    let split = |s: String| -> Vec<String> { s.split('\u{1}').map(str::to_owned).collect() };
    let mut out: Vec<Edge> = Vec::new();
    match kind {
        DbKind::Postgres => {
            let cols = |key: &str, rel: &str| {
                format!(
                    "array_to_string(ARRAY(SELECT a.attname FROM unnest(k.{key}) WITH ORDINALITY u(n, o) \
                     JOIN pg_attribute a ON a.attrelid = k.{rel} AND a.attnum = u.n ORDER BY u.o), E'\\x01')"
                )
            };
            let sql = format!(
                "SELECT n.nspname, c.relname, {}, {}, k.confdeltype, k.confupdtype, c.relkind, row_security_active(c.oid), \
                 EXISTS (SELECT 1 FROM pg_attribute a WHERE a.attrelid = k.confrelid AND a.attnum = ANY (k.confkey) \
                 AND coalesce(to_jsonb(a) ->> 'attgenerated', '') <> '') \
                 FROM pg_constraint k JOIN pg_class c ON c.oid = k.conrelid JOIN pg_namespace n ON n.oid = c.relnamespace \
                 WHERE k.contype = 'f' AND k.confrelid = {}::regclass ORDER BY k.oid",
                cols("conkey", "conrelid"),
                cols("confkey", "confrelid"),
                lit(kind, &t.qualified(kind))
            );
            for r in query(conn, &sql).await? {
                let e = Edge {
                    child: Tbl { database: t.database.clone(), schema: Some(get(&r, 0)), name: get(&r, 1) },
                    cols: split(get(&r, 2)),
                    parent_cols: split(get(&r, 3)),
                    on_delete: Act::of(&get(&r, 4)),
                    on_update: Act::of(&get(&r, 5)),
                    name: String::new(),
                    rules: String::new(),
                    partitioned: get(&r, 6) == "p",
                    hidden: get(&r, 7) == "t",
                    generated: get(&r, 8) == "t",
                };
                // A partitioned child holds no rows itself: its partitions do.
                if e.partitioned {
                    for m in pg_family(conn, &t.database, &e.child).await? {
                        if m.t == e.child {
                            continue;
                        }
                        // Each partition is read on its own (ONLY), so its own row level
                        // security counts, not just its parent's.
                        out.push(Edge { child: m.t.clone(), partitioned: m.relkind == "p", hidden: e.hidden || m.hidden(), ..e.clone() });
                    }
                }
                out.push(e);
            }
            let mut seen: Vec<(Tbl, Vec<String>, Vec<String>)> = Vec::new();
            out.retain(|e| {
                let id = (e.child.clone(), e.cols.clone(), e.parent_cols.clone());
                let new = !seen.contains(&id);
                if new {
                    seen.push(id);
                }
                new
            });
        }
        DbKind::Mysql => {
            let sql = format!(
                "SELECT k.TABLE_SCHEMA, k.TABLE_NAME, k.CONSTRAINT_NAME, k.COLUMN_NAME, k.REFERENCED_COLUMN_NAME, r.DELETE_RULE, r.UPDATE_RULE, \
                 k.TABLE_SCHEMA = k.REFERENCED_TABLE_SCHEMA, EXISTS (SELECT 1 FROM information_schema.COLUMNS c \
                 WHERE c.TABLE_SCHEMA = k.REFERENCED_TABLE_SCHEMA AND c.TABLE_NAME = k.REFERENCED_TABLE_NAME \
                 AND c.COLUMN_NAME = k.REFERENCED_COLUMN_NAME AND c.GENERATION_EXPRESSION <> '') \
                 FROM information_schema.KEY_COLUMN_USAGE k JOIN information_schema.REFERENTIAL_CONSTRAINTS r \
                 ON r.CONSTRAINT_SCHEMA = k.CONSTRAINT_SCHEMA AND r.CONSTRAINT_NAME = k.CONSTRAINT_NAME AND r.TABLE_NAME = k.TABLE_NAME \
                 WHERE k.REFERENCED_TABLE_SCHEMA = {} AND k.REFERENCED_TABLE_NAME = {} \
                 ORDER BY k.TABLE_SCHEMA, k.TABLE_NAME, k.CONSTRAINT_NAME, k.ORDINAL_POSITION",
                lit(kind, &t.database),
                lit(kind, &t.name)
            );
            // Rules come from a fixed list; anything else is left at the default.
            let rule = |v: String| match v.as_str() {
                "CASCADE" | "SET NULL" | "SET DEFAULT" | "RESTRICT" | "NO ACTION" => v,
                _ => "NO ACTION".to_owned(),
            };
            for r in query(conn, &sql).await? {
                // The same database keeps one spelling (servers that fold names).
                let database = if get(&r, 7) == "1" { t.database.clone() } else { get(&r, 0) };
                let child = Tbl { database, schema: None, name: get(&r, 1) };
                let name = get(&r, 2);
                if !out.last().is_some_and(|e| e.child == child && e.name == name) {
                    out.push(Edge {
                        child,
                        cols: Vec::new(),
                        parent_cols: Vec::new(),
                        on_delete: Act::of(&get(&r, 5)),
                        on_update: Act::of(&get(&r, 6)),
                        name,
                        rules: format!(" ON DELETE {} ON UPDATE {}", rule(get(&r, 5)), rule(get(&r, 6))),
                        partitioned: false,
                        hidden: false,
                        generated: false,
                    });
                }
                if let Some(e) = out.last_mut() {
                    e.cols.push(get(&r, 3));
                    e.parent_cols.push(get(&r, 4));
                    e.generated |= get(&r, 8) == "1";
                }
            }
        }
        DbKind::Sqlite => {
            let db = sqlite_db(t);
            let mut last: Option<(String, String)> = None;
            for r in sqlite_fks(conn, &db).await? {
                if !get(&r, 2).eq_ignore_ascii_case(&t.name) {
                    continue;
                }
                let id = (get(&r, 0), get(&r, 1));
                if last.as_ref() != Some(&id) {
                    out.push(Edge {
                        child: Tbl { database: t.database.clone(), schema: None, name: id.0.clone() },
                        cols: Vec::new(),
                        parent_cols: Vec::new(),
                        on_update: Act::of(&get(&r, 5)),
                        on_delete: Act::of(&get(&r, 6)),
                        name: String::new(),
                        rules: String::new(),
                        partitioned: false,
                        hidden: false,
                        generated: false,
                    });
                    last = Some(id);
                }
                if let Some(e) = out.last_mut() {
                    e.cols.push(get(&r, 3));
                    if let Some(to) = r.get(4).cloned().flatten() {
                        e.parent_cols.push(to);
                    }
                }
            }
            if !out.is_empty() {
                let (pk, generated) = sqlite_cols(conn, t).await?;
                // `REFERENCES t` without columns: its primary key.
                for e in out.iter_mut().filter(|e| e.parent_cols.len() != e.cols.len()) {
                    e.parent_cols = pk.clone();
                }
                // A key that doesn't fit (SQLite would refuse the change itself).
                out.retain(|e| e.parent_cols.len() == e.cols.len());
                for e in &mut out {
                    e.generated = e.parent_cols.iter().any(|c| named(&generated, c));
                }
            }
        }
        _ => {}
    }
    Ok(out)
}

/// A PostgreSQL table and every table that inherits from it / is a partition of it.
pub async fn pg_family(conn: &dyn RelationalConnection, db: &str, t: &Tbl) -> DbResult<Vec<Member>> {
    let kind = DbKind::Postgres;
    let reg = table_name(kind, Some(t.schema.as_deref().unwrap_or("public")), &t.name);
    let rows = query(
        conn,
        &format!(
            "WITH RECURSIVE f(oid, depth) AS (SELECT {}::regclass::oid, 0 UNION ALL \
             SELECT i.inhrelid, f.depth + 1 FROM pg_inherits i JOIN f ON i.inhparent = f.oid WHERE f.depth < 32) \
             SELECT DISTINCT n.nspname, c.relname, c.relkind::text, row_security_active(c.oid) FROM f JOIN pg_class c ON c.oid = f.oid \
             JOIN pg_namespace n ON n.oid = c.relnamespace",
            lit(kind, &reg)
        ),
    )
    .await?;
    Ok(rows
        .iter()
        .map(|r| Member {
            t: Tbl { database: db.to_owned(), schema: Some(get(r, 0)), name: get(r, 1) },
            relkind: get(r, 2),
            rls: get(r, 3) != "f",
        })
        .collect())
}

/// Reads which tables a change on `starts` can reach. `Ok(None)`: no foreign key acts, nothing
/// else changes. `replacing`: [`sqlite_replacing`]; an update there may delete rows too.
pub async fn build(conn: &dyn RelationalConnection, kind: DbKind, starts: &[(Tbl, Hit)], replacing: &[String]) -> DbResult<Option<Graph>> {
    let with_replaced = |t: &Tbl, h: &Hit| Hit { delete: h.delete || h.update.is_some() && named(replacing, &t.name), ..h.clone() };
    let mut g = Graph::default();
    let mut todo: VecDeque<usize> = VecDeque::new();
    for (t, h) in starts {
        let h = with_replaced(t, h);
        match g.at(t) {
            Some(i) => {
                if let Some(n) = g.nodes.get_mut(i) {
                    n.hit.add(&h);
                }
            }
            None => {
                todo.push_back(g.nodes.len());
                g.nodes.push(Node { t: t.clone(), hit: h, through: None, edges: Vec::new(), partitioned: false, hidden: false });
            }
        }
    }
    let mut read: Vec<usize> = Vec::new();
    let mut enforced: Option<bool> = None;
    while let Some(i) = todo.pop_front() {
        let Some(node) = g.nodes.get(i).cloned() else { continue };
        let list = if read.contains(&i) {
            node.edges.clone()
        } else {
            let mut list = edges(conn, kind, &node.t).await?;
            // SQLite: foreign keys act only when the session has them on.
            if kind == DbKind::Sqlite && !list.is_empty() {
                let on = match enforced {
                    Some(on) => on,
                    None => query(conn, "PRAGMA foreign_keys").await?.first().map(|r| get(r, 0)).as_deref() == Some("1"),
                };
                enforced = Some(on);
                if !on {
                    list.clear();
                }
            }
            read.push(i);
            if let Some(n) = g.nodes.get_mut(i) {
                n.edges = list.clone();
            }
            list
        };
        for e in &list {
            let Some(h) = node.hit.through(e).map(|h| with_replaced(&e.child, &h)) else { continue };
            match g.at(&e.child) {
                Some(j) => {
                    if let Some(n) = g.nodes.get_mut(j) {
                        n.through.get_or_insert_with(Hit::default).add(&h);
                        n.hidden |= e.hidden;
                        if n.hit.add(&h) && !todo.contains(&j) {
                            todo.push_back(j);
                        }
                    }
                }
                None => {
                    if g.nodes.len() >= MAX_TABLES {
                        return Err(too_many());
                    }
                    todo.push_back(g.nodes.len());
                    g.nodes.push(Node {
                        t: e.child.clone(),
                        hit: h.clone(),
                        through: Some(h),
                        edges: Vec::new(),
                        partitioned: e.partitioned,
                        hidden: e.hidden,
                    });
                }
            }
        }
    }
    Ok(g.nodes.iter().any(|n| n.through.is_some()).then_some(g))
}

pub async fn load_recs(job: &mut Job, conn: &dyn RelationalConnection, kind: DbKind) -> DbResult<()> {
    let mut want = job.tables();
    if let Some(g) = &job.graph {
        for n in g.nodes.iter().filter(|n| !n.partitioned) {
            if !want.contains(&n.t) {
                want.push(n.t.clone());
            }
        }
    }
    for t in want {
        if !job.recs.iter().any(|(x, _)| x == &t) {
            let rec = table_rec(conn, kind, &t).await?;
            job.recs.push((t, rec));
        }
    }
    Ok(())
}

/// Every foreign key of a SQLite database: (child, id, parent, from, to, on update, on
/// delete), read in one statement.
async fn sqlite_fks(conn: &dyn RelationalConnection, db: &str) -> DbResult<Vec<Vec<Option<String>>>> {
    let d = DbKind::Sqlite;
    query(
        conn,
        &format!(
            "SELECT m.name, f.id, f.\"table\", f.\"from\", f.\"to\", f.on_update, f.on_delete \
             FROM {0}.sqlite_master AS m JOIN pragma_foreign_key_list(m.name, {1}) AS f \
             WHERE m.type = 'table' ORDER BY m.name, f.id, f.seq",
            quote(d, db),
            lit(d, db)
        ),
    )
    .await
}

fn sqlite_db(t: &Tbl) -> String {
    if t.database.is_empty() { "main".to_owned() } else { t.database.clone() }
}

/// The primary key's columns and the generated ones.
async fn sqlite_cols(conn: &dyn RelationalConnection, t: &Tbl) -> DbResult<(Vec<String>, Vec<String>)> {
    let d = DbKind::Sqlite;
    let sql = format!("SELECT name, pk, hidden FROM pragma_table_xinfo({}, {}) WHERE pk > 0 OR hidden IN (2, 3) ORDER BY pk", lit(d, &t.name), lit(d, &sqlite_db(t)));
    let rows = query(conn, &sql).await?;
    let pk = rows.iter().filter(|r| get(r, 1) != "0").map(|r| get(r, 0)).collect();
    let generated = rows.iter().filter(|r| matches!(get(r, 2).as_str(), "2" | "3")).map(|r| get(r, 0)).collect();
    Ok((pk, generated))
}

const MAX_TABLES: usize = 1000;

fn too_many() -> DbError {
    DbError::query(trs!(BACKUP_DECISION_NEEDED)).with_code(TOO_MANY)
}

// ---- backup/capture.rs

/// Reads everything about a table except its rows.
pub async fn table_rec(conn: &dyn RelationalConnection, kind: DbKind, t: &Tbl) -> DbResult<TableRec> {
    let mut rec = match kind {
        DbKind::Postgres => pg_rec(conn, t).await?,
        DbKind::Mysql => mysql_rec(conn, t).await?,
        DbKind::Sqlite => return capture::table_rec(conn, kind, t).await,
        _ => return Err(DbError::unsupported(tr!(BACKUP_UNSUPPORTED, kind = kind.display_name()))),
    };
    // The designer's model, for structure differences on restore. Best effort: a table the
    // designer can't read still backs up.
    if let Ok(l) = load(conn, kind, &t.table_ref()).await {
        rec.design = serde_json::to_value(&l.design).ok();
    }
    Ok(rec)
}

async fn pg_rec(conn: &dyn RelationalConnection, t: &Tbl) -> DbResult<TableRec> {
    let d = DbKind::Postgres;
    let schema = t.schema.clone().unwrap_or_else(|| "public".into());
    let qn = table_name(d, Some(&schema), &t.name);
    let rel = format!("{}::regclass", lit(d, &qn));
    let cols = query(
        conn,
        &format!(
            "SELECT a.attname, format_type(a.atttypid, a.atttypmod), coalesce(to_jsonb(a) ->> 'attgenerated', ''), \
             coalesce(to_jsonb(a) ->> 'attidentity', '') FROM pg_attribute a WHERE a.attrelid = {rel} \
             AND a.attnum > 0 AND NOT a.attisdropped ORDER BY a.attnum"
        ),
    )
    .await?;
    if cols.is_empty() {
        return Err(DbError::query(tr!(TRANSFER_TABLE_TABLE_NOT_FOUND, table = t.name)));
    }
    let columns: Vec<ColDef> = cols
        .iter()
        .filter(|r| get(r, 2).is_empty())
        .map(|r| ColDef {
            name: get(r, 0),
            type_name: get(r, 1),
            generated: false,
            identity_always: get(r, 3) == "a",
            exact: false,
        })
        .collect();
    let keys = query(
        conn,
        &format!(
            "SELECT array_to_string(ARRAY(SELECT a.attname FROM unnest(i.indkey) WITH ORDINALITY k(n, o) \
             JOIN pg_attribute a ON a.attrelid = i.indrelid AND a.attnum = k.n ORDER BY k.o), E'\\x01'), \
             i.indisprimary, (SELECT bool_and(a.attnotnull) FROM pg_attribute a WHERE a.attrelid = i.indrelid AND a.attnum = ANY(i.indkey)) \
             FROM pg_index i WHERE i.indrelid = {rel} AND i.indisunique AND i.indisvalid AND i.indpred IS NULL AND i.indexprs IS NULL \
             AND 0 <> ALL(i.indkey) ORDER BY i.indisprimary DESC, i.indexrelid"
        ),
    )
    .await?;
    let key = keys
        .iter()
        .filter(|r| get(r, 1) == "t" || get(r, 2) == "t")
        .map(|r| get(r, 0).split('\u{1}').map(str::to_owned).collect::<Vec<String>>())
        // A generated column isn't in the rows: such a key can't match them.
        .find(|k| k.iter().all(|c| columns.iter().any(|d| &d.name == c)))
        .unwrap_or_default();
    let ddl = postgres_table_ddl(conn, &schema, &t.name).await?;
    let mut a = Attach::default();
    // Privileges (table and columns).
    for r in query(
        conn,
        &format!(
            "SELECT CASE WHEN x.grantee = 0 THEN 'PUBLIC' ELSE quote_ident(pg_get_userbyid(x.grantee)) END, \
             x.privilege_type, x.is_grantable FROM pg_class c, aclexplode(c.relacl) x WHERE c.oid = {rel} \
             AND x.grantee <> c.relowner ORDER BY 1, 2"
        ),
    )
    .await?
    {
        a.grants.push(format!(
            "GRANT {} ON TABLE {qn} TO {}{}",
            get(&r, 1),
            get(&r, 0),
            if get(&r, 2) == "t" { " WITH GRANT OPTION" } else { "" }
        ));
    }
    for r in query(
        conn,
        &format!(
            "SELECT a.attname, CASE WHEN x.grantee = 0 THEN 'PUBLIC' ELSE quote_ident(pg_get_userbyid(x.grantee)) END, \
             x.privilege_type, x.is_grantable FROM pg_attribute a, aclexplode(a.attacl) x WHERE a.attrelid = {rel} \
             AND a.attnum > 0 AND NOT a.attisdropped ORDER BY 1, 2, 3"
        ),
    )
    .await?
    {
        a.grants.push(format!(
            "GRANT {} ({}) ON TABLE {qn} TO {}{}",
            get(&r, 2),
            quote(d, &get(&r, 0)),
            get(&r, 1),
            if get(&r, 3) == "t" { " WITH GRANT OPTION" } else { "" }
        ));
    }
    let flags = query(
        conn,
        &format!("SELECT relrowsecurity, relforcerowsecurity, obj_description(oid, 'pg_class') FROM pg_class WHERE oid = {rel}"),
    )
    .await?;
    if let Some(f) = flags.first() {
        a.rls = get(f, 0) == "t";
        a.rls_forced = get(f, 1) == "t";
        a.comment = f.get(2).cloned().flatten();
    }
    for r in query(
        conn,
        &format!(
            "SELECT p.policyname, p.permissive, (SELECT string_agg(CASE WHEN x = 'public' THEN 'PUBLIC' ELSE quote_ident(x) END, ', ') \
             FROM unnest(p.roles) x), p.cmd, p.qual, p.with_check FROM pg_policies p WHERE p.schemaname = {} AND p.tablename = {} \
             ORDER BY p.policyname",
            lit(d, &schema),
            lit(d, &t.name)
        ),
    )
    .await?
    {
        let mut sql = format!(
            "CREATE POLICY {} ON {qn} AS {} FOR {} TO {}",
            quote(d, &get(&r, 0)),
            get(&r, 1),
            get(&r, 3),
            if get(&r, 2).is_empty() { "PUBLIC".to_owned() } else { get(&r, 2) }
        );
        if let Some(q) = r.get(4).cloned().flatten() {
            sql.push_str(&format!(" USING ({q})"));
        }
        if let Some(c) = r.get(5).cloned().flatten() {
            sql.push_str(&format!(" WITH CHECK ({c})"));
        }
        a.policies.push(Named { name: get(&r, 0), sql, extra: Vec::new() });
    }
    for r in query(
        conn,
        &format!(
            "SELECT t.tgname, pg_get_triggerdef(t.oid), t.tgenabled <> 'D' FROM pg_trigger t \
             WHERE t.tgrelid = {rel} AND NOT t.tgisinternal ORDER BY t.tgname"
        ),
    )
    .await?
    {
        a.triggers.push(Trigger { name: get(&r, 0), sql: get(&r, 1), enabled: get(&r, 2) == "t" });
    }
    for r in query(
        conn,
        &format!(
            "SELECT n.nspname, c.relname, k.conname, pg_get_constraintdef(k.oid) FROM pg_constraint k \
             JOIN pg_class c ON c.oid = k.conrelid JOIN pg_namespace n ON n.oid = c.relnamespace \
             WHERE k.contype = 'f' AND k.confrelid = {rel} AND k.conrelid <> {rel} ORDER BY 1, 2, 3"
        ),
    )
    .await?
    {
        let child = table_name(d, Some(&get(&r, 0)), &get(&r, 1));
        a.inbound_fks.push(InboundFk {
            schema: Some(get(&r, 0)),
            table: get(&r, 1),
            name: get(&r, 2),
            sql: format!("ALTER TABLE {child} ADD CONSTRAINT {} {}", quote(d, &get(&r, 2)), get(&r, 3)),
        });
    }
    for r in query(
        conn,
        &format!(
            "WITH RECURSIVE v(oid, lvl) AS ( \
               SELECT DISTINCT r.ev_class, 1 FROM pg_depend dp JOIN pg_rewrite r ON r.oid = dp.objid \
               WHERE dp.refobjid = {rel} AND dp.classid = 'pg_rewrite'::regclass AND r.ev_class <> {rel} \
               UNION SELECT DISTINCT r.ev_class, v.lvl + 1 FROM v JOIN pg_depend dp ON dp.refobjid = v.oid \
               JOIN pg_rewrite r ON r.oid = dp.objid WHERE dp.classid = 'pg_rewrite'::regclass AND r.ev_class <> v.oid AND v.lvl < 20) \
             SELECT n.nspname, c.relname, c.relkind, pg_get_viewdef(c.oid), max(v.lvl), coalesce(array_to_string(c.reloptions, ', '), ''), c.oid \
             FROM v JOIN pg_class c ON c.oid = v.oid JOIN pg_namespace n ON n.oid = c.relnamespace \
             GROUP BY n.nspname, c.relname, c.relkind, c.oid, c.reloptions ORDER BY max(v.lvl), 1, 2"
        ),
    )
    .await?
    {
        let vq = table_name(d, Some(&get(&r, 0)), &get(&r, 1));
        let opts = get(&r, 5);
        let with = if opts.is_empty() { String::new() } else { format!(" WITH ({opts})") };
        let def = get(&r, 3);
        let def = def.trim().trim_end_matches(';');
        let sql = if get(&r, 2) == "m" {
            format!("CREATE MATERIALIZED VIEW {vq}{with} AS {def}")
        } else {
            format!("CREATE VIEW {vq}{with} AS {def}")
        };
        let mut extra = Vec::new();
        for g in query(
            conn,
            &format!(
                "SELECT CASE WHEN x.grantee = 0 THEN 'PUBLIC' ELSE quote_ident(pg_get_userbyid(x.grantee)) END, x.privilege_type \
                 FROM pg_class c, aclexplode(c.relacl) x WHERE c.oid = {} AND x.grantee <> c.relowner",
                get(&r, 6)
            ),
        )
        .await?
        {
            extra.push(format!("GRANT {} ON TABLE {vq} TO {}", get(&g, 1), get(&g, 0)));
        }
        a.views.push(Named { name: format!("{}.{}", get(&r, 0), get(&r, 1)), sql, extra });
    }
    for r in query(
        conn,
        &format!(
            "SELECT a.attname, pg_get_serial_sequence({}, a.attname) FROM pg_attribute a WHERE a.attrelid = {rel} \
             AND a.attnum > 0 AND NOT a.attisdropped AND pg_get_serial_sequence({}, a.attname) IS NOT NULL",
            lit(d, &qn),
            lit(d, &qn)
        ),
    )
    .await?
    {
        let seq = get(&r, 1);
        let v = query(conn, &format!("SELECT last_value, is_called FROM {seq}")).await?;
        if let Some(row) = v.first() {
            let mut n: i64 = get(row, 0).parse().unwrap_or(0);
            if get(row, 1) != "t" {
                n -= 1;
            }
            a.sequences.push((seq, n));
        }
    }
    for r in query(
        conn,
        &format!(
            "SELECT pubname FROM pg_publication_tables WHERE schemaname = {} AND tablename = {} ORDER BY 1",
            lit(d, &schema),
            lit(d, &t.name)
        ),
    )
    .await
    .unwrap_or_default()
    {
        a.publications.push(get(&r, 0));
    }
    Ok(TableRec {
        standard_strings: false,
        defaults_as_values: false,
        relation: None,
        schema: Some(schema),
        name: t.name.clone(),
        columns,
        key,
        ddl,
        design: None,
        attach: a,
        partial: None,
        structure_only: false,
        bytes: 0,
        moved: Vec::new(),
        sets: None,
    })
}

async fn mysql_rec(conn: &dyn RelationalConnection, t: &Tbl) -> DbResult<TableRec> {
    let d = DbKind::Mysql;
    let db = &t.database;
    let qn = t.qualified(d);
    let cols = query(
        conn,
        &format!(
            "SELECT COLUMN_NAME, COLUMN_TYPE, EXTRA FROM information_schema.COLUMNS WHERE TABLE_SCHEMA = {} AND TABLE_NAME = {} ORDER BY ORDINAL_POSITION",
            lit(d, db),
            lit(d, &t.name)
        ),
    )
    .await?;
    if cols.is_empty() {
        return Err(DbError::query(tr!(TRANSFER_TABLE_TABLE_NOT_FOUND, table = t.name)));
    }
    let columns: Vec<ColDef> = cols
        .iter()
        // Generated columns ("VIRTUAL GENERATED", "STORED GENERATED") are computed; a column
        // with an expression default ("DEFAULT_GENERATED", e.g. CURRENT_TIMESTAMP) holds data.
        .filter(|r| {
            let x = get(r, 2).to_ascii_uppercase();
            !(x.contains("VIRTUAL GENERATED") || x.contains("STORED GENERATED"))
        })
        .map(|r| ColDef {
            name: get(r, 0),
            type_name: get(r, 1),
            exact: get(r, 1).trim_start().to_ascii_lowercase().starts_with("float"),
            ..Default::default()
        })
        .collect();
    let stats = query(
        conn,
        &format!(
            "SELECT s.INDEX_NAME, s.COLUMN_NAME, s.SUB_PART IS NULL AND s.COLUMN_NAME IS NOT NULL AND c.IS_NULLABLE = 'NO' \
             FROM information_schema.STATISTICS s LEFT JOIN information_schema.COLUMNS c \
             ON c.TABLE_SCHEMA = s.TABLE_SCHEMA AND c.TABLE_NAME = s.TABLE_NAME AND c.COLUMN_NAME = s.COLUMN_NAME \
             WHERE s.TABLE_SCHEMA = {} AND s.TABLE_NAME = {} AND s.NON_UNIQUE = 0 \
             ORDER BY s.INDEX_NAME = 'PRIMARY' DESC, s.INDEX_NAME, s.SEQ_IN_INDEX",
            lit(d, db),
            lit(d, &t.name)
        ),
    )
    .await?;
    let mut key: Vec<String> = Vec::new();
    let mut idx_names: Vec<String> = stats.iter().map(|r| get(r, 0)).collect();
    idx_names.dedup();
    for name in idx_names {
        let parts: Vec<&Row> = stats.iter().filter(|r| get(r, 0) == name).collect();
        // A part that is a prefix or an expression, or can be NULL: the other parts alone
        // don't tell rows apart.
        if parts.iter().all(|r| get(r, 2) == "1" && columns.iter().any(|c| c.name == get(r, 1))) {
            key = parts.iter().map(|r| get(r, 1)).collect();
            break;
        }
    }
    let create = query(conn, &format!("SHOW CREATE TABLE {qn}")).await?;
    let ddl = create.first().map(|r| get(r, 1)).unwrap_or_default();
    let mut a = Attach::default();
    let info = query(
        conn,
        &format!(
            "SELECT ENGINE, AUTO_INCREMENT, TABLE_COMMENT FROM information_schema.TABLES WHERE TABLE_SCHEMA = {} AND TABLE_NAME = {}",
            lit(d, db),
            lit(d, &t.name)
        ),
    )
    .await?;
    if let Some(r) = info.first() {
        a.engine = r.first().cloned().flatten();
        if let Ok(n) = get(r, 1).parse::<i64>() {
            a.sequences.push((String::new(), n - 1));
        }
        a.comment = r.get(2).cloned().flatten().filter(|c| !c.is_empty());
    }
    for r in query(
        conn,
        &format!(
            "SELECT TRIGGER_NAME FROM information_schema.TRIGGERS WHERE EVENT_OBJECT_SCHEMA = {} AND EVENT_OBJECT_TABLE = {} ORDER BY ACTION_ORDER",
            lit(d, db),
            lit(d, &t.name)
        ),
    )
    .await?
    {
        let name = get(&r, 0);
        let sc = query(conn, &format!("SHOW CREATE TRIGGER {}.{}", quote(d, db), quote(d, &name))).await?;
        if let Some(s) = sc.first() {
            a.triggers.push(Trigger { name, sql: strip_definer(&get(s, 2)), enabled: true });
        }
    }
    for r in query(
        conn,
        &format!(
            "SELECT TABLE_NAME, CONSTRAINT_NAME FROM information_schema.REFERENTIAL_CONSTRAINTS WHERE CONSTRAINT_SCHEMA = {} \
             AND REFERENCED_TABLE_NAME = {} AND TABLE_NAME <> {} ORDER BY 1, 2",
            lit(d, db),
            lit(d, &t.name),
            lit(d, &t.name)
        ),
    )
    .await?
    {
        let child = Tbl { database: db.clone(), schema: None, name: get(&r, 0) };
        let cname = get(&r, 1);
        let sc = query(conn, &format!("SHOW CREATE TABLE {}", child.qualified(d))).await?;
        let text = sc.first().map(|x| get(x, 1)).unwrap_or_default();
        let needle = format!("CONSTRAINT {} FOREIGN KEY", quote(d, &cname));
        if let Some(line) = text.lines().find(|l| l.contains(&needle)) {
            a.inbound_fks.push(InboundFk {
                schema: None,
                table: child.name.clone(),
                name: cname,
                sql: format!("ALTER TABLE {} ADD {}", child.qualified(d), line.trim().trim_end_matches(',')),
            });
        }
    }
    if let Ok(views) = query(
        conn,
        &format!(
            "SELECT VIEW_NAME FROM information_schema.VIEW_TABLE_USAGE WHERE TABLE_SCHEMA = {} AND TABLE_NAME = {} AND VIEW_SCHEMA = {} ORDER BY 1",
            lit(d, db),
            lit(d, &t.name),
            lit(d, db)
        ),
    )
    .await
    {
        for r in views {
            let v = get(&r, 0);
            if let Ok(sc) = query(conn, &format!("SHOW CREATE VIEW {}.{}", quote(d, db), quote(d, &v))).await {
                if let Some(s) = sc.first() {
                    a.views.push(Named { name: v, sql: strip_definer(&get(s, 1)), extra: Vec::new() });
                }
            }
        }
    }
    let gq = |what: &str| {
        format!(
            "SELECT GRANTEE, PRIVILEGE_TYPE, IS_GRANTABLE{} FROM information_schema.{what} WHERE TABLE_SCHEMA = {} AND TABLE_NAME = {}",
            if what == "COLUMN_PRIVILEGES" { ", COLUMN_NAME" } else { "" },
            lit(d, db),
            lit(d, &t.name)
        )
    };
    for r in query(conn, &gq("TABLE_PRIVILEGES")).await.unwrap_or_default() {
        a.grants.push(format!(
            "GRANT {} ON {qn} TO {}{}",
            get(&r, 1),
            get(&r, 0),
            if get(&r, 2) == "YES" { " WITH GRANT OPTION" } else { "" }
        ));
    }
    for r in query(conn, &gq("COLUMN_PRIVILEGES")).await.unwrap_or_default() {
        a.grants.push(format!("GRANT {} ({}) ON {qn} TO {}", get(&r, 1), quote(d, &get(&r, 3)), get(&r, 0)));
    }
    Ok(TableRec {
        standard_strings: false,
        defaults_as_values: false,
        relation: None,
        schema: None,
        name: t.name.clone(),
        columns,
        key,
        ddl,
        design: None,
        attach: a,
        partial: None,
        structure_only: false,
        bytes: 0,
        moved: Vec::new(),
        sets: None,
    })
}

fn one(rows: &[Row]) -> Option<String> {
    rows.first().and_then(|r| r.first().cloned().flatten())
}

// ---- transfer/dump.rs

/// The DDL of one PostgreSQL table, written the way a dump writes it: owned sequences,
/// CREATE TABLE, indexes, foreign keys, triggers and comments.
pub async fn postgres_table_ddl(
    conn: &dyn RelationalConnection,
    schema: &str,
    table: &str,
) -> DbResult<String> {
    let d = DbKind::Postgres;
    let s = string_literal(d, schema);
    let filter = format!(" AND c.relname = {}", string_literal(d, table));
    let qname = sqlgen::table_name(d, Some(schema), table);
    let cols = query(conn, &pg_columns_sql(&s, &filter)).await?;
    if cols.is_empty() {
        return Err(DbError::query(tr!(TRANSFER_TABLE_TABLE_NOT_FOUND, table)));
    }
    let cons = query(conn, &pg_constraints_sql(&s, &filter)).await?;
    let mut comments = String::new();
    let col_refs: Vec<&Row> = cols.iter().collect();
    let con_refs: Vec<&Row> = cons.iter().collect();
    let create = pg_create_table(&qname, &col_refs, &con_refs, &mut comments);
    let rel = string_literal(d, &qname);
    let owned = query(
        conn,
        &format!(
            "SELECT a.attname, pg_get_serial_sequence({rel}, a.attname) FROM pg_attribute a \
             WHERE a.attrelid = {rel}::regclass AND a.attnum > 0 AND NOT a.attisdropped \
             AND pg_get_serial_sequence({rel}, a.attname) IS NOT NULL AND coalesce(to_jsonb(a) ->> 'attidentity', '') = ''"
        ),
    )
    .await?;
    let mut out = String::new();
    for r in &owned {
        out.push_str(&format!("CREATE SEQUENCE {};\n", get(r, 1)));
    }
    out.push_str(&create);
    for r in &owned {
        out.push_str(&format!(
            "ALTER SEQUENCE {} OWNED BY {qname}.{};\n",
            get(r, 1),
            quote(d, &get(r, 0))
        ));
    }
    let idx = query(
        conn,
        &format!(
            "SELECT pg_get_indexdef(i.indexrelid) FROM pg_index i JOIN pg_class ic ON ic.oid = i.indexrelid \
             WHERE i.indrelid = {rel}::regclass AND NOT EXISTS (SELECT 1 FROM pg_constraint k WHERE k.conindid = i.indexrelid \
             AND k.contype IN ('p', 'u', 'x')) ORDER BY ic.relname"
        ),
    )
    .await?;
    for r in &idx {
        out.push_str(&format!("{};\n", get(r, 0)));
    }
    for k in cons.iter().filter(|k| get(k, 2) == "f") {
        out.push_str(&format!(
            "ALTER TABLE {qname} ADD CONSTRAINT {} {};\n",
            quote(d, &get(k, 1)),
            get(k, 3)
        ));
    }
    let triggers = query(
        conn,
        &format!("SELECT pg_get_triggerdef(t.oid, true) FROM pg_trigger t WHERE t.tgrelid = {rel}::regclass AND NOT t.tgisinternal ORDER BY t.tgname"),
    )
    .await?;
    for r in &triggers {
        out.push_str(&format!("{};\n", get(r, 0)));
    }
    let table_comment = query(
        conn,
        &format!("SELECT obj_description({rel}::regclass, 'pg_class')"),
    )
    .await?;
    if let Some(cm) = table_comment
        .first()
        .and_then(|r| r.first().cloned().flatten())
    {
        out.push_str(&format!(
            "COMMENT ON TABLE {qname} IS {};\n",
            string_literal(d, &cm)
        ));
    }
    out.push_str(&comments);
    Ok(out)
}

/// Rows of a catalog query as text (`None` = NULL).
pub(crate) async fn query(
    conn: &dyn RelationalConnection,
    sql: &str,
) -> DbResult<Vec<Vec<Option<String>>>> {
    let mut sets = conn.execute(sql, 1_000_000).await?;
    let r = sets.pop().unwrap_or_default();
    Ok(r.rows
        .into_iter()
        .map(|row| {
            row.into_iter()
                .map(|c| match c {
                    Cell::Text(s) => Some(s),
                    _ => None,
                })
                .collect()
        })
        .collect())
}

/// Columns of the tables of schema `s` (a string literal), `filter` added to the WHERE:
/// table, column, type, NOT NULL, default, identity, generated, collation, comment.
fn pg_columns_sql(s: &str, filter: &str) -> String {
    format!(
        "SELECT c.relname, a.attname, format_type(a.atttypid, a.atttypmod), a.attnotnull, \
         pg_get_expr(ad.adbin, ad.adrelid), coalesce(to_jsonb(a) ->> 'attidentity', ''), \
         coalesce(to_jsonb(a) ->> 'attgenerated', ''), \
         CASE WHEN a.attcollation <> t.typcollation AND a.attcollation <> 0 THEN \
           (SELECT quote_ident(cn.nspname) || '.' || quote_ident(co.collname) FROM pg_collation co \
            JOIN pg_namespace cn ON cn.oid = co.collnamespace WHERE co.oid = a.attcollation) END, \
         col_description(a.attrelid, a.attnum) \
         FROM pg_attribute a JOIN pg_class c ON c.oid = a.attrelid JOIN pg_namespace n ON n.oid = c.relnamespace \
         JOIN pg_type t ON t.oid = a.atttypid LEFT JOIN pg_attrdef ad ON ad.adrelid = a.attrelid AND ad.adnum = a.attnum \
         WHERE n.nspname = {s} AND c.relkind IN ('r', 'p') AND a.attnum > 0 AND NOT a.attisdropped{filter} \
         ORDER BY c.relname, a.attnum"
    )
}

/// Constraints of the tables of schema `s`: table, name, type, definition.
fn pg_constraints_sql(s: &str, filter: &str) -> String {
    format!(
        "SELECT c.relname, k.conname, k.contype, pg_get_constraintdef(k.oid, true) FROM pg_constraint k \
         JOIN pg_class c ON c.oid = k.conrelid JOIN pg_namespace n ON n.oid = c.relnamespace \
         WHERE n.nspname = {s} AND k.contype IN ('p', 'u', 'c', 'x', 'f'){filter} ORDER BY c.relname, k.contype, k.conname"
    )
}

/// `CREATE TABLE` of one PostgreSQL table from its rows of [`pg_columns_sql`] and
/// [`pg_constraints_sql`] (foreign keys left out: they come after the data). Column comments
/// are added to `comments`.
fn pg_create_table(qname: &str, cols: &[&Row], cons: &[&Row], comments: &mut String) -> String {
    let d = DbKind::Postgres;
    let mut defs: Vec<String> = Vec::new();
    for r in cols {
        let mut def = format!("    {} {}", quote(d, &get(r, 1)), get(r, 2));
        if let Some(coll) = r.get(7).cloned().flatten() {
            def.push_str(&format!(" COLLATE {coll}"));
        }
        let default = r.get(4).cloned().flatten();
        match (get(r, 6).as_str(), get(r, 5).as_str()) {
            ("s", _) => def.push_str(&format!(
                " GENERATED ALWAYS AS ({}) STORED",
                default.unwrap_or_default()
            )),
            ("v", _) => def.push_str(&format!(
                " GENERATED ALWAYS AS ({}) VIRTUAL",
                default.unwrap_or_default()
            )),
            (_, "a") => def.push_str(" GENERATED ALWAYS AS IDENTITY"),
            (_, "d") => def.push_str(" GENERATED BY DEFAULT AS IDENTITY"),
            _ => {
                if let Some(dft) = default {
                    def.push_str(&format!(" DEFAULT {dft}"));
                }
            }
        }
        if get(r, 3) == "t" {
            def.push_str(" NOT NULL");
        }
        defs.push(def);
        if let Some(cm) = r.get(8).cloned().flatten() {
            comments.push_str(&format!(
                "COMMENT ON COLUMN {qname}.{} IS {};\n",
                quote(d, &get(r, 1)),
                string_literal(d, &cm)
            ));
        }
    }
    for k in cons.iter().filter(|k| get(k, 2) != "f") {
        defs.push(format!(
            "    CONSTRAINT {} {}",
            quote(d, &get(k, 1)),
            get(k, 3)
        ));
    }
    format!("CREATE TABLE {qname} (\n{}\n);\n", defs.join(",\n"))
}

// ---- design/read.rs

pub async fn load(
    conn: &dyn RelationalConnection,
    dialect: DbKind,
    t: &TableRef,
) -> DbResult<Loaded> {
    match dialect {
        DbKind::Postgres => postgres(conn, t).await,
        DbKind::Mysql => mysql(conn, t).await,
        DbKind::Sqlite => crate::design::read::load(conn, DbKind::Sqlite, t).await,
        _ => Err(DbError::unsupported(trs!(
            DESIGN_KIND_DATABASE_HAS_NO_TABLE
        ))),
    }
}

fn not_found(t: &TableRef) -> DbError {
    DbError::query(tr!(DESIGN_TABLE_NAME_NOT_FOUND, name = t.name))
        .with_hint(trs!(DESIGN_TABLE_MAY_HAVE_BEEN_DROPPED))
}

/// Rows grouped by their first column (the table), in order; the key column is dropped.
fn group_by_first(rows: Vec<Row>) -> std::collections::HashMap<String, Vec<Row>> {
    let mut out: std::collections::HashMap<String, Vec<Row>> = std::collections::HashMap::new();
    for mut r in rows {
        if r.is_empty() {
            continue;
        }
        let key = r.remove(0).unwrap_or_default();
        out.entry(key).or_default().push(r);
    }
    out
}

async fn postgres(conn: &dyn RelationalConnection, t: &TableRef) -> DbResult<Loaded> {
    let d = DbKind::Postgres;
    let schema = t.schema.clone().unwrap_or_else(|| "public".into());
    let (s, n) = (string_literal(d, &schema), string_literal(d, &t.name));
    let filter = format!("n.nspname = {s} AND c.relname = {n}");
    let [q0, q1, q2, q3] = pg_queries(&filter, true);
    let head = query(conn, &q0).await?;
    if head.is_empty() {
        return Err(not_found(t));
    }
    let sets = [
        head,
        query(conn, &q1).await?,
        query(conn, &q2).await?,
        query(conn, &q3).await?,
    ];
    pg_build(&schema, sets)
        .into_iter()
        .next()
        .ok_or_else(|| not_found(t))
}

async fn mysql(conn: &dyn RelationalConnection, t: &TableRef) -> DbResult<Loaded> {
    // Fresh statistics instead of MySQL 8's 24-hour cache.
    let _ = conn
        .execute("SET SESSION information_schema_stats_expiry = 0", 0)
        .await;
    let mut all = mysql_tables(conn, &t.database, crate::design::read::Scope::Table(&t.name)).await?;
    match all.pop() {
        Some(Err(view)) => Err(DbError::unsupported(tr!(
            DESIGN_VIEW_VIEW_CANT_DESIGNED,
            view
        ))),
        Some(Ok(mut l)) => {
            mysql_extra_attributes(conn, t, &mut l.design).await;
            Ok(l)
        }
        None => Err(not_found(t)),
    }
}

/// SRID, COLUMN_FORMAT and STORAGE are only in `SHOW CREATE TABLE`: read them from there,
/// so a MODIFY COLUMN keeps them.
async fn mysql_extra_attributes(
    conn: &dyn RelationalConnection,
    t: &TableRef,
    design: &mut TableDesign,
) {
    let sql = format!(
        "SHOW CREATE TABLE {}.{}",
        crate::drivers::quote_ident(&t.database, '`'),
        crate::drivers::quote_ident(&t.name, '`')
    );
    let Ok(rows) = query(conn, &sql).await else {
        return;
    };
    let Some(text) = rows.first().and_then(|r| r.get(1).cloned().flatten()) else {
        return;
    };
    let Ok(cols) = crate::design::mysql_create::columns(&text) else {
        return;
    };
    for ct in cols {
        let Some(c) = design
            .columns
            .iter_mut()
            .find(|c| c.name.eq_ignore_ascii_case(&ct.name))
        else {
            continue;
        };
        let a = crate::design::mysql_create::attributes(&ct.def);
        c.srid = a.srid;
        c.column_format = a.column_format;
        c.storage = a.storage;
        c.invisible |= a.invisible;
        c.zerofill |= a.zerofill;
    }
}

/// Every table of a MySQL database (or one), in a fixed number of `information_schema`
/// queries. A view asked for by name comes back as `Err(name)`.
pub async fn mysql_tables(
    conn: &dyn RelationalConnection,
    database: &str,
    scope: crate::design::read::Scope<'_>,
) -> DbResult<Vec<Result<Loaded, String>>> {
    let d = DbKind::Mysql;
    let db = string_literal(d, database);
    let only = match scope {
        crate::design::read::Scope::Table(name) => format!(" AND TABLE_NAME = {}", string_literal(d, name)),
        crate::design::read::Scope::All => String::new(),
    };
    let k_only = only.replace("TABLE_NAME", "k.TABLE_NAME");
    let t_only = only.replace("TABLE_NAME", "t.TABLE_NAME");
    let heads = query(
        conn,
        &format!(
            "SELECT t.TABLE_NAME, t.ENGINE, t.TABLE_COLLATION, t.AUTO_INCREMENT, t.TABLE_COMMENT, t.TABLE_ROWS, \
             t.DATA_LENGTH + t.INDEX_LENGTH, c.CHARACTER_SET_NAME, t.TABLE_TYPE \
             FROM information_schema.TABLES t LEFT JOIN information_schema.COLLATION_CHARACTER_SET_APPLICABILITY c \
             ON c.COLLATION_NAME = t.TABLE_COLLATION \
             WHERE t.TABLE_SCHEMA = {db}{t_only} ORDER BY t.TABLE_NAME"
        ),
    )
    .await?;
    if heads.is_empty() {
        return Ok(Vec::new());
    }
    let mut cols = query(
        conn,
        &format!(
            "SELECT TABLE_NAME, COLUMN_NAME, ORDINAL_POSITION, COLUMN_DEFAULT, IS_NULLABLE, DATA_TYPE, COLUMN_TYPE, \
             CHARACTER_SET_NAME, COLLATION_NAME, EXTRA, COLUMN_COMMENT, GENERATION_EXPRESSION \
             FROM information_schema.COLUMNS WHERE TABLE_SCHEMA = {db}{only} ORDER BY TABLE_NAME, ORDINAL_POSITION"
        ),
    )
    .await?;
    // (Read the same way as the real one, 1.15.2: not a rule of what is backed up.)
    let version = conn.server_version().await.unwrap_or_default();
    crate::drivers::mysql::same_defaults(&version, &mut cols, 3, Some(9));
    // MySQL 5.7 has no STATISTICS.EXPRESSION.
    let stat_sql = |expression: &str| {
        format!(
            "SELECT TABLE_NAME, INDEX_NAME, NON_UNIQUE, SEQ_IN_INDEX, COLUMN_NAME, SUB_PART, COLLATION, INDEX_TYPE, INDEX_COMMENT, {expression} \
             FROM information_schema.STATISTICS WHERE TABLE_SCHEMA = {db}{only} \
             ORDER BY TABLE_NAME, INDEX_NAME = 'PRIMARY' DESC, INDEX_NAME, SEQ_IN_INDEX"
        )
    };
    let stat = match query(conn, &stat_sql("EXPRESSION")).await {
        Ok(rows) => rows,
        Err(_) => query(conn, &stat_sql("NULL")).await?,
    };
    let fks = query(
        conn,
        &format!(
            "SELECT k.TABLE_NAME, k.CONSTRAINT_NAME, k.COLUMN_NAME, k.REFERENCED_TABLE_SCHEMA, k.REFERENCED_TABLE_NAME, k.REFERENCED_COLUMN_NAME, \
             r.UPDATE_RULE, r.DELETE_RULE FROM information_schema.KEY_COLUMN_USAGE k \
             JOIN information_schema.REFERENTIAL_CONSTRAINTS r ON r.CONSTRAINT_SCHEMA = k.CONSTRAINT_SCHEMA AND r.CONSTRAINT_NAME = k.CONSTRAINT_NAME \
             AND r.TABLE_NAME = k.TABLE_NAME \
             WHERE k.TABLE_SCHEMA = {db}{k_only} AND k.REFERENCED_TABLE_NAME IS NOT NULL \
             ORDER BY k.TABLE_NAME, k.CONSTRAINT_NAME, k.ORDINAL_POSITION"
        ),
    )
    .await?;
    // CHECK constraints (MySQL 8.0.16+). NATURAL JOIN as in `design::read` (1.17.0: on MariaDB,
    // joined on the name alone, tables got each other's column checks); a wrong catalog answer
    // is no standard to compare with.
    let checks = query(
        conn,
        &format!(
            "SELECT t.TABLE_NAME, c.CONSTRAINT_NAME, c.CHECK_CLAUSE FROM information_schema.TABLE_CONSTRAINTS t \
             NATURAL JOIN information_schema.CHECK_CONSTRAINTS c \
             WHERE t.TABLE_SCHEMA = {db}{t_only} AND t.CONSTRAINT_TYPE = 'CHECK' ORDER BY t.TABLE_NAME, c.CONSTRAINT_NAME"
        ),
    )
    .await
    .unwrap_or_default();
    let mut cols = group_by_first(cols);
    let mut stat = group_by_first(stat);
    let mut fks = group_by_first(fks);
    let mut checks = group_by_first(checks);
    Ok(heads
        .into_iter()
        .map(|mut head| {
            let name = head.remove(0).unwrap_or_default();
            if get(&head, 7) != "BASE TABLE" {
                return Err(name);
            }
            Ok(mysql_table(
                database,
                name.clone(),
                &head,
                &cols.remove(&name).unwrap_or_default(),
                &stat.remove(&name).unwrap_or_default(),
                &fks.remove(&name).unwrap_or_default(),
                &checks.remove(&name).unwrap_or_default(),
            ))
        })
        .collect())
}
