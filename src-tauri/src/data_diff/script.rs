//! The statements that make the target's rows match the source's: INSERT for rows only in
//! the source, UPDATE (changed columns only) for rows that differ, DELETE for rows only in
//! the target (unpicked by default).
//!
//! Order: inserts parents first, then updates, then deletes children first, by the target's
//! foreign keys between the compared tables. Foreign keys that form a cycle (including a
//! table referencing itself) cannot be ordered:
//!
//! - SQLite: `PRAGMA defer_foreign_keys = ON` inside the transaction, checked at COMMIT.
//! - MySQL: `SET FOREIGN_KEY_CHECKS = 0` for the session while syncing (InnoDB checks every
//!   row at once, even inside one INSERT).
//! - PostgreSQL: nullable foreign key columns of the cycle are inserted as NULL and set to
//!   their values once every row is in; rows to delete get them set to NULL first.
//!   Deferrable constraints are deferred (`SET CONSTRAINTS ALL DEFERRED`).
//!
//! Rows are read from the store page by page, so the script never sits in memory whole.

use std::io::Write;

use serde::Serialize;

use super::plan::{qualified, Role, TablePlan};
use super::store::{Store, StoredRow, DIFFERENT, ONLY_SOURCE, ONLY_TARGET};
use super::value::{decode_row, display, literal};
use crate::sql_comment::{block, inline};
use crate::drivers::DbKind;
use crate::error::DbResult;
use crate::schema_diff::model::Snapshot;
use crate::schema_diff::normalize::name_key;
use crate::transfer::sqlgen::quote;
use crate::value::RawValue;

/// Rows per INSERT / UPDATE group and keys per DELETE.
const INSERT_ROWS: usize = 200;
const UPDATE_ROWS: usize = 200;
const DELETE_ROWS: usize = 500;
/// A statement stops taking rows past this size.
const MAX_STATEMENT_BYTES: usize = 1 << 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Op {
    Insert,
    /// PostgreSQL cycles: foreign key columns inserted as NULL get their values.
    Relink,
    /// PostgreSQL: sequences past the largest value.
    Sequence,
    Update,
    /// PostgreSQL cycles: foreign key columns of rows to delete set to NULL first.
    Nullify,
    Delete,
}

/// A row of a unit.
#[derive(Debug, Clone)]
pub struct Item {
    pub src: Option<Vec<RawValue>>,
    pub tgt: Option<Vec<RawValue>>,
    pub cols: Vec<u16>,
}

/// A group of rows of one table handled by one statement (UPDATE: one statement per row).
#[derive(Debug, Clone)]
pub struct Unit {
    pub table: usize,
    pub op: Op,
    pub items: Vec<Item>,
    /// Sequence: the column.
    pub column: Option<usize>,
}

/// How a sync is ordered, decided before the first statement.
#[derive(Debug, Clone, Default)]
pub struct Strategy {
    /// Plan indexes, referenced tables first.
    pub order: Vec<usize>,
    /// Per plan: column indexes inserted as NULL and relinked afterwards (PostgreSQL).
    pub deferred: Vec<Vec<usize>>,
    /// MySQL: foreign key checks off during the sync.
    pub fk_checks_off: bool,
    /// The tables of each cycle (names), for the notes.
    pub cycles: Vec<Vec<String>>,
    pub notes: Vec<String>,
}

pub fn strategy(kind: DbKind, plans: &[TablePlan]) -> Strategy {
    let n = plans.len();
    let idx = |name: &str| {
        plans
            .iter()
            .position(|p| name_key(kind, &p.tgt_name) == name_key(kind, name))
    };
    let edges: Vec<Vec<usize>> = plans
        .iter()
        .map(|p| p.fks.iter().filter_map(|f| idx(&f.ref_table)).collect())
        .collect();
    let sccs = tarjan(&edges);
    let mut s = Strategy {
        deferred: vec![Vec::new(); n],
        ..Default::default()
    };
    let mut comp = vec![0usize; n];
    for (ci, c) in sccs.iter().enumerate() {
        for &v in c {
            comp[v] = ci;
        }
    }
    for c in &sccs {
        let mut members = c.clone();
        members.sort_by(|a, b| plans[*a].name.cmp(&plans[*b].name));
        // Inside a cycle, foreign keys that cannot be NULL still decide the order.
        let hard = |v: usize| -> Vec<usize> {
            let mut r: Vec<usize> = plans[v]
                .fks
                .iter()
                .filter(|f| !f.nullable)
                .filter_map(|f| idx(&f.ref_table))
                .filter(|&r| r != v && c.contains(&r))
                .collect();
            r.dedup();
            r
        };
        let (ordered, stuck) = topo(&members, hard);
        s.order.extend(&ordered);
        let cyclic = c.len() > 1 || edges[c[0]].contains(&c[0]);
        if !cyclic {
            continue;
        }
        s.cycles
            .push(members.iter().map(|&i| plans[i].name.clone()).collect());
        if kind != DbKind::Postgres {
            continue;
        }
        for &v in c {
            let p = &plans[v];
            for f in &p.fks {
                if idx(&f.ref_table).map(|r| comp[r]) != Some(comp[v]) {
                    continue;
                }
                let cols: Option<Vec<usize>> = f
                    .columns
                    .iter()
                    .map(|c| {
                        p.cols.iter().position(|x| {
                            name_key(kind, &x.tgt) == name_key(kind, c) && x.role != Role::Key
                        })
                    })
                    .collect();
                let solved = !f.nullable && !stuck.contains(&v);
                match cols {
                    _ if solved => {}
                    // Whole-row tables have no key to write the values back by.
                    _ if p.key_n == 0 => s.notes.push(tr!(
                        DATA_DIFF_TABLE_NAME_HAS_NO_KEY,
                        name = p.name,
                        columns = f.columns.join(", ")
                    )),
                    Some(cols) if f.nullable => {
                        for c in cols {
                            if !s.deferred[v].contains(&c) {
                                s.deferred[v].push(c);
                            }
                        }
                    }
                    _ => s.notes.push(tr!(
                        DATA_DIFF_TABLE_NAME_S_FOREIGN_KEY,
                        name = p.name,
                        columns = f.columns.join(", ")
                    )),
                }
            }
        }
    }
    for c in &s.cycles {
        let names = if c.len() == 1 {
            tr!(DATA_DIFF_TABLE_REFERENCES_ITSELF, table = c[0])
        } else {
            c.join(" ↔ ")
        };
        s.notes.push(match kind {
            DbKind::Sqlite => tr!(DATA_DIFF_FOREIGN_KEYS_FORM_CYCLE_NAMES_FOREIGN, names),
            DbKind::Mysql => tr!(DATA_DIFF_FOREIGN_KEYS_FORM_CYCLE_NAMES_SESSIONS, names),
            _ => tr!(DATA_DIFF_FOREIGN_KEYS_FORM_CYCLE_NAMES, names),
        });
    }
    s.fk_checks_off = kind == DbKind::Mysql && !s.cycles.is_empty();
    s
}

/// `members` (already in tie-break order) with every table after the ones `deps` returns;
/// the tables left on a cycle of `deps` come last, in their order, and are also returned.
fn topo(members: &[usize], deps: impl Fn(usize) -> Vec<usize>) -> (Vec<usize>, Vec<usize>) {
    let mut out = Vec::with_capacity(members.len());
    let mut left: Vec<usize> = members.to_vec();
    loop {
        let ready = left
            .iter()
            .position(|&v| deps(v).iter().all(|d| out.contains(d) || !left.contains(d)));
        match ready {
            Some(i) => out.push(left.remove(i)),
            None => break,
        }
    }
    out.extend(&left);
    (out, left)
}

/// Strongly connected components; each comes after every component it has edges to
/// (referenced tables first).
fn tarjan(edges: &[Vec<usize>]) -> Vec<Vec<usize>> {
    struct St<'a> {
        edges: &'a [Vec<usize>],
        index: Vec<Option<usize>>,
        low: Vec<usize>,
        on: Vec<bool>,
        stack: Vec<usize>,
        next: usize,
        out: Vec<Vec<usize>>,
    }
    fn visit(s: &mut St<'_>, v: usize) {
        s.index[v] = Some(s.next);
        s.low[v] = s.next;
        s.next += 1;
        s.stack.push(v);
        s.on[v] = true;
        for &w in &s.edges[v] {
            match s.index[w] {
                None => {
                    visit(s, w);
                    s.low[v] = s.low[v].min(s.low[w]);
                }
                Some(iw) if s.on[w] => s.low[v] = s.low[v].min(iw),
                _ => {}
            }
        }
        if Some(s.low[v]) == s.index[v] {
            let mut c = Vec::new();
            while let Some(w) = s.stack.pop() {
                s.on[w] = false;
                c.push(w);
                if w == v {
                    break;
                }
            }
            s.out.push(c);
        }
    }
    let n = edges.len();
    let mut s = St {
        edges,
        index: vec![None; n],
        low: vec![0; n],
        on: vec![false; n],
        stack: Vec::new(),
        next: 0,
        out: Vec::new(),
    };
    for v in 0..n {
        if s.index[v].is_none() {
            visit(&mut s, v);
        }
    }
    s.out
}

/// Statements before and after the rows (session settings, transaction).
pub fn prologue(kind: DbKind, st: &Strategy) -> Vec<String> {
    let mut v = Vec::new();
    match kind {
        DbKind::Mysql => {
            // Values were read with the session in UTC; TIMESTAMP literals mean UTC too.
            v.push("SET time_zone = '+00:00'".into());
            // Backslashes in literals are escapes; an explicit 0 in an AUTO_INCREMENT column stays 0.
            v.push("SET SESSION sql_mode = TRIM(BOTH ',' FROM REPLACE(CONCAT(REPLACE(@@SESSION.sql_mode, 'NO_BACKSLASH_ESCAPES', ''), ',NO_AUTO_VALUE_ON_ZERO'), ',,', ','))".into());
            if st.fk_checks_off {
                v.push("SET FOREIGN_KEY_CHECKS = 0".into());
            }
            v.push("START TRANSACTION".into());
        }
        DbKind::Postgres => {
            v.push("BEGIN".into());
            v.push(crate::plain_strings::PG_LOCAL.into());
            if !st.cycles.is_empty() {
                v.push("SET CONSTRAINTS ALL DEFERRED".into());
            }
        }
        _ => {
            v.push("BEGIN".into());
            v.push("PRAGMA defer_foreign_keys = ON".into());
        }
    }
    v
}

pub fn epilogue(kind: DbKind, st: &Strategy) -> Vec<String> {
    let mut v = vec!["COMMIT".to_owned()];
    if kind == DbKind::Mysql && st.fk_checks_off {
        v.push("SET FOREIGN_KEY_CHECKS = 1".into());
    }
    v
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Insert,
    Relink,
    Sequence,
    Update,
    /// Cycle columns of the rows to delete set to NULL, for every table before any delete.
    Nullify,
    Delete,
}

/// Produces the units of a sync in order, reading the store page by page.
pub struct Units<'a> {
    /// Store table index of each plan.
    tids: &'a [u32],
    store: &'a Store,
    st: &'a Strategy,
    /// Phase, plan, sequence column.
    steps: Vec<(Phase, usize, Option<usize>)>,
    step: usize,
    after: i64,
    buffer: Vec<StoredRow>,
    picked_tables: Vec<bool>,
}

impl<'a> Units<'a> {
    pub fn new(
        _kind: DbKind,
        plans: &'a [TablePlan],
        tids: &'a [u32],
        store: &'a Store,
        st: &'a Strategy,
    ) -> DbResult<Self> {
        let mut steps = Vec::new();
        let picked_tables = tids
            .iter()
            .map(|&t| store.table_picked(t))
            .collect::<DbResult<Vec<_>>>()?;
        for &i in &st.order {
            steps.push((Phase::Insert, i, None));
        }
        for &i in &st.order {
            if !st.deferred[i].is_empty() {
                steps.push((Phase::Relink, i, None));
            }
        }
        for &i in &st.order {
            for (c, col) in plans[i].cols.iter().enumerate() {
                if col.sequence {
                    steps.push((Phase::Sequence, i, Some(c)));
                }
            }
        }
        for &i in &st.order {
            steps.push((Phase::Update, i, None));
        }
        for &i in st.order.iter().rev() {
            if !st.deferred[i].is_empty() {
                steps.push((Phase::Nullify, i, None));
            }
        }
        for &i in st.order.iter().rev() {
            steps.push((Phase::Delete, i, None));
        }
        Ok(Self {
            tids,
            store,
            st,
            steps,
            step: 0,
            after: -1,
            buffer: Vec::new(),
            picked_tables,
        })
    }

    fn fill(&mut self, kind: u8, t: u32) -> DbResult<()> {
        if self.buffer.is_empty() {
            self.buffer = self.store.picked_after(t, kind, self.after, 500)?;
            self.buffer.reverse();
        }
        Ok(())
    }

    fn take(&mut self, kind: u8, t: u32) -> DbResult<Option<StoredRow>> {
        self.fill(kind, t)?;
        let r = self.buffer.pop();
        if let Some(r) = &r {
            self.after = r.seq;
        }
        Ok(r)
    }

    fn next_step(&mut self) {
        self.step += 1;
        self.after = -1;
        self.buffer.clear();
    }

    pub fn next_unit(&mut self) -> DbResult<Option<Unit>> {
        while let Some(&(phase, i, column)) = self.steps.get(self.step) {
            let t = self.tids[i];
            if !self.picked_tables[i] {
                self.next_step();
                continue;
            }
            if phase == Phase::Sequence {
                self.next_step();
                let p = self.store.picked(t)?;
                if p.insert + p.update == 0 {
                    continue;
                }
                return Ok(Some(Unit {
                    table: i,
                    op: Op::Sequence,
                    items: Vec::new(),
                    column,
                }));
            }
            let (kind, op, limit) = match phase {
                Phase::Insert => (ONLY_SOURCE, Op::Insert, INSERT_ROWS),
                Phase::Relink => (ONLY_SOURCE, Op::Relink, UPDATE_ROWS),
                Phase::Update => (DIFFERENT, Op::Update, UPDATE_ROWS),
                Phase::Nullify => (ONLY_TARGET, Op::Nullify, DELETE_ROWS),
                Phase::Delete => (ONLY_TARGET, Op::Delete, DELETE_ROWS),
                Phase::Sequence => unreachable!(),
            };
            let mut items = Vec::new();
            let mut bytes = 0usize;
            while items.len() < limit && bytes < MAX_STATEMENT_BYTES {
                let Some(r) = self.take(kind, t)? else { break };
                let src = r.src.as_deref().map(decode_row);
                let tgt = r.tgt.as_deref().map(decode_row);
                if op == Op::Relink {
                    let deferred = &self.st.deferred[i];
                    let src_row = src.as_ref().expect("inserted row");
                    if deferred
                        .iter()
                        .all(|&c| matches!(src_row[c], RawValue::Null))
                    {
                        continue;
                    }
                }
                bytes += r.src.as_ref().map_or(0, Vec::len) * 2
                    + r.tgt.as_ref().map_or(0, |b| {
                        if matches!(op, Op::Delete | Op::Nullify) {
                            b.len() / 4
                        } else {
                            0
                        }
                    });
                items.push(Item {
                    src,
                    tgt,
                    cols: r.cols,
                });
            }
            if items.is_empty() {
                self.next_step();
                continue;
            }
            return Ok(Some(Unit {
                table: i,
                op,
                items,
                column: None,
            }));
        }
        Ok(None)
    }
}

/// Renders units as SQL for one target.
pub struct Render<'a> {
    pub kind: DbKind,
    pub target: &'a Snapshot,
    pub plans: &'a [TablePlan],
    pub st: &'a Strategy,
}

impl Render<'_> {
    fn table(&self, p: &TablePlan) -> String {
        qualified(self.kind, self.target, &p.tgt_name)
    }

    fn lit(&self, p: &TablePlan, c: usize, v: &RawValue) -> String {
        literal(self.kind, &p.cols[c].cat, v)
    }

    fn where_key(&self, p: &TablePlan, row: &[RawValue]) -> String {
        (0..p.key_n)
            .map(|i| {
                let q = quote(self.kind, &p.cols[i].tgt);
                match &row[i] {
                    RawValue::Null => format!("{q} IS NULL"),
                    v => format!("{q} = {}", self.lit(p, i, v)),
                }
            })
            .collect::<Vec<_>>()
            .join(" AND ")
    }

    /// Whole rows (no key): the condition that a row equals `row` in every compared column,
    /// so that only such rows can be hit. NULL with `IS NULL`; values that `=` would compare
    /// loosely are compared exactly: PostgreSQL `json` / other types by their text, floats
    /// cast to the column's type; MySQL text by its UTF-8 bytes (no collation, no padding),
    /// floats and JSON by their text.
    fn row_match(&self, p: &TablePlan, row: &[RawValue]) -> String {
        use super::value::Cat;
        let mut conds = Vec::new();
        for (i, c) in p.cols.iter().enumerate() {
            if c.role != Role::Compared {
                continue;
            }
            let q = quote(self.kind, &c.tgt);
            let v = &row[i];
            if matches!(v, RawValue::Null) {
                conds.push(format!("{q} IS NULL"));
                continue;
            }
            let lit = self.lit(p, i, v);
            let text_lit = || match v {
                RawValue::Text(t) => crate::transfer::sqlgen::string_literal(self.kind, t),
                _ => lit.clone(),
            };
            conds.push(match (self.kind, &c.cat) {
                (DbKind::Postgres, Cat::Json | Cat::Other) => format!("{q}::text = {}", text_lit()),
                (DbKind::Postgres, Cat::Float) if !c.tgt_type.is_empty() => {
                    format!("{q} = CAST({} AS {})", text_lit(), c.tgt_type)
                }
                (DbKind::Mysql, Cat::Text | Cat::Char | Cat::Uuid | Cat::Json | Cat::Other) => {
                    format!(
                        "CAST(CONVERT({q} USING utf8mb4) AS BINARY) = CAST({} AS BINARY)",
                        text_lit()
                    )
                }
                (DbKind::Mysql, Cat::Float) => format!("CAST({q} AS CHAR) = {}", text_lit()),
                _ => format!("{q} = {lit}"),
            });
        }
        conds.join(" AND ")
    }

    /// Deletes exactly one row equal to `row` (whole-row tables): MySQL `LIMIT 1`,
    /// PostgreSQL the first matching `ctid`, SQLite the first matching `rowid`.
    fn delete_one(&self, p: &TablePlan, row: &[RawValue]) -> String {
        let t = self.table(p);
        let cond = self.row_match(p, row);
        match self.kind {
            DbKind::Mysql => format!("DELETE FROM {t} WHERE {cond} LIMIT 1"),
            DbKind::Postgres => {
                format!("DELETE FROM {t} WHERE ctid = (SELECT ctid FROM {t} WHERE {cond} LIMIT 1)")
            }
            _ => format!(
                "DELETE FROM {t} WHERE rowid = (SELECT rowid FROM {t} WHERE {cond} LIMIT 1)"
            ),
        }
    }

    fn key_in(&self, p: &TablePlan, rows: &[&Vec<RawValue>]) -> String {
        if rows.len() == 1 {
            return self.where_key(p, rows[0]);
        }
        if rows
            .iter()
            .any(|r| r[..p.key_n].iter().any(|v| matches!(v, RawValue::Null)))
        {
            return rows
                .iter()
                .map(|r| format!("({})", self.where_key(p, r)))
                .collect::<Vec<_>>()
                .join(" OR ");
        }
        let tuple = |r: &Vec<RawValue>| {
            let vals: Vec<String> = (0..p.key_n).map(|i| self.lit(p, i, &r[i])).collect();
            if p.key_n == 1 {
                vals[0].clone()
            } else {
                format!("({})", vals.join(", "))
            }
        };
        let cols: Vec<String> = (0..p.key_n)
            .map(|i| quote(self.kind, &p.cols[i].tgt))
            .collect();
        let lhs = if p.key_n == 1 {
            cols[0].clone()
        } else {
            format!("({})", cols.join(", "))
        };
        format!(
            "{lhs} IN ({})",
            rows.iter().map(|r| tuple(r)).collect::<Vec<_>>().join(", ")
        )
    }

    /// `id = 5` / `(a, b) = (1, x)` for messages (whole rows: the first compared columns).
    pub fn key_label(&self, p: &TablePlan, row: &[RawValue]) -> String {
        if p.key_n == 0 {
            let shown: Vec<usize> = p.compared().take(4).collect();
            let names: Vec<&str> = shown.iter().map(|&i| p.cols[i].src.as_str()).collect();
            let vals: Vec<String> = shown.iter().map(|&i| display(&row[i])).collect();
            let more = if p.compared().count() > shown.len() {
                ", …"
            } else {
                ""
            };
            return format!("({}{more}) = ({}{more})", names.join(", "), vals.join(", "));
        }
        if p.key_n == 1 {
            format!("{} = {}", p.cols[0].src, display(&row[0]))
        } else {
            let names: Vec<&str> = p.cols[..p.key_n].iter().map(|c| c.src.as_str()).collect();
            let vals: Vec<String> = row[..p.key_n].iter().map(display).collect();
            format!("({}) = ({})", names.join(", "), vals.join(", "))
        }
    }

    fn insert(&self, u: &Unit, items: &[Item]) -> String {
        let p = &self.plans[u.table];
        let deferred = &self.st.deferred[u.table];
        let cols: Vec<String> = p.cols.iter().map(|c| quote(self.kind, &c.tgt)).collect();
        let overriding = if p.cols.iter().any(|c| c.identity_always) {
            " OVERRIDING SYSTEM VALUE"
        } else {
            ""
        };
        let mut sql = format!(
            "INSERT INTO {} ({}){overriding} VALUES ",
            self.table(p),
            cols.join(", ")
        );
        for (n, it) in items.iter().enumerate() {
            let row = it.src.as_ref().expect("source row");
            if n > 0 {
                sql.push_str(", ");
            }
            sql.push('(');
            for (c, v) in row.iter().enumerate().take(p.cols.len()) {
                if c > 0 {
                    sql.push_str(", ");
                }
                if deferred.contains(&c) {
                    sql.push_str("NULL");
                } else {
                    sql.push_str(&self.lit(p, c, v));
                }
            }
            sql.push(')');
        }
        sql
    }

    fn update(&self, u: &Unit, it: &Item) -> Option<String> {
        let p = &self.plans[u.table];
        let src = it.src.as_ref()?;
        let tgt = it.tgt.as_ref()?;
        let mut sets: Vec<String> = it
            .cols
            .iter()
            .map(|&c| {
                format!(
                    "{} = {}",
                    quote(self.kind, &p.cols[c as usize].tgt),
                    self.lit(p, c as usize, &src[c as usize])
                )
            })
            .collect();
        if sets.is_empty() {
            return None;
        }
        // MySQL ON UPDATE CURRENT_TIMESTAMP: an explicit value keeps the server from changing it.
        for (c, col) in p.cols.iter().enumerate() {
            if col.on_update && col.role == Role::Compared && !it.cols.contains(&(c as u16)) {
                sets.push(format!(
                    "{} = {}",
                    quote(self.kind, &col.tgt),
                    self.lit(p, c, &src[c])
                ));
            }
        }
        Some(format!(
            "UPDATE {} SET {} WHERE {}",
            self.table(p),
            sets.join(", "),
            self.where_key(p, tgt)
        ))
    }

    fn relink(&self, u: &Unit, it: &Item) -> Option<String> {
        let p = &self.plans[u.table];
        let src = it.src.as_ref()?;
        let sets: Vec<String> = self.st.deferred[u.table]
            .iter()
            .filter(|&&c| !matches!(src[c], RawValue::Null))
            .map(|&c| {
                format!(
                    "{} = {}",
                    quote(self.kind, &p.cols[c].tgt),
                    self.lit(p, c, &src[c])
                )
            })
            .collect();
        (!sets.is_empty()).then(|| {
            format!(
                "UPDATE {} SET {} WHERE {}",
                self.table(p),
                sets.join(", "),
                self.where_key(p, src)
            )
        })
    }

    fn delete(&self, u: &Unit, items: &[Item]) -> String {
        let p = &self.plans[u.table];
        let rows: Vec<&Vec<RawValue>> = items.iter().filter_map(|i| i.tgt.as_ref()).collect();
        format!(
            "DELETE FROM {} WHERE {}",
            self.table(p),
            self.key_in(p, &rows)
        )
    }

    fn nullify(&self, u: &Unit, items: &[Item]) -> String {
        let p = &self.plans[u.table];
        let rows: Vec<&Vec<RawValue>> = items.iter().filter_map(|i| i.tgt.as_ref()).collect();
        let sets: Vec<String> = self.st.deferred[u.table]
            .iter()
            .map(|&c| format!("{} = NULL", quote(self.kind, &p.cols[c].tgt)))
            .collect();
        format!(
            "UPDATE {} SET {} WHERE {}",
            self.table(p),
            sets.join(", "),
            self.key_in(p, &rows)
        )
    }

    fn sequence(&self, u: &Unit) -> String {
        let p = &self.plans[u.table];
        let c = &p.cols[u.column.unwrap_or(0)];
        let t = self.table(p);
        let reg = crate::transfer::sqlgen::string_literal(DbKind::Postgres, &t);
        let col = crate::transfer::sqlgen::string_literal(DbKind::Postgres, &c.tgt);
        format!(
            "SELECT setval(s::regclass, m) FROM (SELECT pg_get_serial_sequence({reg}, {col}) AS s, (SELECT max({}) FROM {t}) AS m) x \
             WHERE s IS NOT NULL AND m IS NOT NULL AND m >= COALESCE(pg_sequence_last_value(s::regclass), 0)",
            quote(self.kind, &c.tgt)
        )
    }

    /// The unit's statements (UPDATE and Relink: one per row; whole-row deletes too).
    pub fn statements(&self, u: &Unit) -> Vec<String> {
        let p = &self.plans[u.table];
        if p.key_n == 0 && u.op == Op::Delete {
            return u
                .items
                .iter()
                .filter_map(|it| it.tgt.as_ref())
                .map(|r| self.delete_one(p, r))
                .collect();
        }
        match u.op {
            Op::Insert => vec![self.insert(u, &u.items)],
            Op::Update => u.items.iter().filter_map(|it| self.update(u, it)).collect(),
            Op::Relink => u.items.iter().filter_map(|it| self.relink(u, it)).collect(),
            Op::Delete => vec![self.delete(u, &u.items)],
            Op::Nullify => vec![self.nullify(u, &u.items)],
            Op::Sequence => vec![self.sequence(u)],
        }
    }

    /// One statement per row, with the row's key (finding the row a failed group broke on).
    pub fn singles(&self, u: &Unit) -> Vec<(String, String)> {
        let p = &self.plans[u.table];
        let mut out = Vec::new();
        for it in &u.items {
            let one = std::slice::from_ref(it);
            let row = it.tgt.as_ref().or(it.src.as_ref());
            let label = row.map(|r| self.key_label(p, r)).unwrap_or_default();
            let sql = match u.op {
                Op::Insert => Some(self.insert(u, one)),
                Op::Update => self.update(u, it),
                Op::Relink => self.relink(u, it),
                Op::Delete if p.key_n == 0 => it.tgt.as_ref().map(|r| self.delete_one(p, r)),
                Op::Delete => Some(self.delete(u, one)),
                Op::Nullify => Some(self.nullify(u, one)),
                Op::Sequence => None,
            };
            if let Some(sql) = sql {
                out.push((sql, label));
            }
        }
        out
    }

    /// Rows the unit changes (progress).
    pub fn rows(&self, u: &Unit) -> u64 {
        match u.op {
            Op::Insert | Op::Update | Op::Delete => u.items.len() as u64,
            _ => 0,
        }
    }
}

/// Writes the whole script to `w`; returns the number of statements.
pub fn write_script(
    w: &mut impl Write,
    header: &[String],
    r: &Render<'_>,
    units: &mut Units<'_>,
) -> DbResult<u64> {
    for h in header {
        writeln!(w, "{}", block(h))?;
    }
    writeln!(w)?;
    let mut n = 0u64;
    for s in prologue(r.kind, r.st) {
        writeln!(w, "{s};")?;
    }
    let mut last: Option<(usize, Op)> = None;
    while let Some(u) = units.next_unit()? {
        if last != Some((u.table, u.op)) {
            let p = &r.plans[u.table];
            let what = match u.op {
                Op::Insert => trs!(DATA_DIFF_INSERT),
                Op::Relink => trs!(DATA_DIFF_WRITE_BACK_FOREIGN_KEY_COLUMNS),
                Op::Sequence => trs!(DATA_DIFF_SEQUENCES),
                Op::Update => trs!(DATA_DIFF_UPDATE),
                Op::Nullify => trs!(DATA_DIFF_NULL_FOREIGN_KEY_COLUMNS_BEFORE),
                Op::Delete => trs!(DATA_DIFF_DELETE),
            };
            writeln!(w, "\n{}", block(&format!("{} · {what}", inline(&p.name))))?;
            last = Some((u.table, u.op));
        }
        for s in r.statements(&u) {
            writeln!(w, "{s};")?;
            n += 1;
        }
    }
    writeln!(w)?;
    for s in epilogue(r.kind, r.st) {
        writeln!(w, "{s};")?;
    }
    Ok(n)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::data_diff::plan::{ColPlan, FkEdge};
    use crate::data_diff::store::NewRow;
    use crate::data_diff::value::{encode_row, Cat, KeyMode};

    fn col(name: &str, cat: Cat, role: Role) -> ColPlan {
        ColPlan {
            src: name.into(),
            tgt: name.into(),
            cat,
            role,
            tgt_type: String::new(),
            identity_always: false,
            sequence: false,
            on_update: false,
            nullable: true,
        }
    }

    fn plan(name: &str, cols: Vec<ColPlan>, fks: Vec<(&str, &str, bool)>) -> TablePlan {
        TablePlan {
            name: name.into(),
            tgt_name: name.into(),
            key_n: cols.iter().filter(|c| c.role == Role::Key).count(),
            modes: vec![KeyMode::Num],
            match_by: crate::data_diff::plan::MatchBy::Key,
            match_text: String::new(),
            primary_key: true,
            cols,
            not_compared: Vec::new(),
            notes: Vec::new(),
            src_sql: String::new(),
            tgt_sql: String::new(),
            filter: None,
            fks: fks
                .into_iter()
                .map(|(c, t, nullable)| FkEdge {
                    columns: vec![c.into()],
                    ref_table: t.into(),
                    nullable,
                })
                .collect(),
            required_missing: Vec::new(),
            non_transactional: None,
            est_rows: 0,
        }
    }

    fn snap() -> Snapshot {
        Snapshot {
            kind: Some(DbKind::Postgres),
            database: "db".into(),
            schema: Some("s".into()),
            ..Default::default()
        }
    }

    #[test]
    fn foreign_key_order() {
        // items → orders → customers; tags alone.
        let plans = vec![
            plan(
                "items",
                vec![
                    col("id", Cat::Int, Role::Key),
                    col("order_id", Cat::Int, Role::Compared),
                ],
                vec![("order_id", "orders", false)],
            ),
            plan("customers", vec![col("id", Cat::Int, Role::Key)], vec![]),
            plan(
                "orders",
                vec![
                    col("id", Cat::Int, Role::Key),
                    col("customer_id", Cat::Int, Role::Compared),
                ],
                vec![("customer_id", "customers", false)],
            ),
            plan("tags", vec![col("id", Cat::Int, Role::Key)], vec![]),
        ];
        let st = strategy(DbKind::Postgres, &plans);
        let names: Vec<&str> = st.order.iter().map(|&i| plans[i].name.as_str()).collect();
        let pos = |n: &str| names.iter().position(|x| *x == n).unwrap();
        assert!(pos("customers") < pos("orders") && pos("orders") < pos("items"));
        assert!(st.cycles.is_empty() && !st.fk_checks_off);
    }

    #[test]
    fn cycles_per_dialect() {
        let plans = vec![
            plan(
                "emp",
                vec![
                    col("id", Cat::Int, Role::Key),
                    col("boss", Cat::Int, Role::Compared),
                ],
                vec![("boss", "emp", true)],
            ),
            plan(
                "a",
                vec![
                    col("id", Cat::Int, Role::Key),
                    col("b_id", Cat::Int, Role::Compared),
                ],
                vec![("b_id", "b", false)],
            ),
            plan(
                "b",
                vec![
                    col("id", Cat::Int, Role::Key),
                    col("a_id", Cat::Int, Role::Compared),
                ],
                vec![("a_id", "a", true)],
            ),
        ];
        let pg = strategy(DbKind::Postgres, &plans);
        assert_eq!(pg.cycles.len(), 2);
        assert_eq!(pg.deferred[0], vec![1]); // emp.boss
        assert_eq!(pg.deferred[2], vec![1]); // b.a_id (nullable)
        assert!(pg.deferred[1].is_empty()); // a.b_id is NOT NULL: b goes first
        let pos = |n: &str| pg.order.iter().position(|&i| plans[i].name == n).unwrap();
        assert!(pos("b") < pos("a"), "{:?}", pg.order);
        assert!(
            !pg.notes.iter().any(|n| n.contains("不能为空")),
            "{:?}",
            pg.notes
        );
        // Both NOT NULL: no order works unless the constraints are deferrable.
        let hard = vec![
            plan(
                "x",
                vec![
                    col("id", Cat::Int, Role::Key),
                    col("y_id", Cat::Int, Role::Compared),
                ],
                vec![("y_id", "y", false)],
            ),
            plan(
                "y",
                vec![
                    col("id", Cat::Int, Role::Key),
                    col("x_id", Cat::Int, Role::Compared),
                ],
                vec![("x_id", "x", false)],
            ),
        ];
        let st = strategy(DbKind::Postgres, &hard);
        assert_eq!(
            st.notes.iter().filter(|n| n.contains("不能为空")).count(),
            2,
            "{:?}",
            st.notes
        );
        assert!(
            prologue(DbKind::Postgres, &pg).contains(&"SET CONSTRAINTS ALL DEFERRED".to_owned())
        );
        let my = strategy(DbKind::Mysql, &plans);
        assert!(my.fk_checks_off);
        assert!(prologue(DbKind::Mysql, &my).contains(&"SET FOREIGN_KEY_CHECKS = 0".to_owned()));
        assert_eq!(
            epilogue(DbKind::Mysql, &my).last().unwrap(),
            "SET FOREIGN_KEY_CHECKS = 1"
        );
        let lite = strategy(DbKind::Sqlite, &plans);
        assert!(
            prologue(DbKind::Sqlite, &lite).contains(&"PRAGMA defer_foreign_keys = ON".to_owned())
        );
    }

    fn t(s: &str) -> RawValue {
        RawValue::Text(s.into())
    }
    fn enc(r: Vec<RawValue>) -> Vec<u8> {
        let mut b = Vec::new();
        encode_row(&r, &mut b);
        b
    }

    #[test]
    fn statements_identity_and_generated() {
        let dir =
            std::env::temp_dir().join(format!("dbclient-script-test-{}", uuid::Uuid::new_v4()));
        let store = Store::create(&dir).unwrap();
        let mut id = col("id", Cat::Int, Role::Key);
        id.identity_always = true;
        id.sequence = true;
        let mut p = plan(
            "t",
            vec![
                id,
                col("name", Cat::Text, Role::Compared),
                col("parent", Cat::Int, Role::Compared),
                col("note", Cat::Text, Role::Extra),
            ],
            vec![("parent", "t", true)],
        );
        p.not_compared.push(crate::data_diff::plan::NotCompared {
            column: "g".into(),
            reason: "生成列".into(),
        });
        let plans = vec![p];
        store.add_table(0).unwrap();
        store
            .insert(
                0,
                0,
                &[
                    NewRow {
                        kind: ONLY_SOURCE,
                        src: Some(enc(vec![t("2"), t("it's"), t("1"), RawValue::Null])),
                        tgt: None,
                        cols: vec![],
                    },
                    NewRow {
                        kind: DIFFERENT,
                        src: Some(enc(vec![t("3"), t("new"), t("2"), t("x")])),
                        tgt: Some(enc(vec![t("3"), t("old"), t("2"), t("y")])),
                        cols: vec![1],
                    },
                    NewRow {
                        kind: ONLY_TARGET,
                        src: None,
                        tgt: Some(enc(vec![t("9"), t("gone"), RawValue::Null, RawValue::Null])),
                        cols: vec![],
                    },
                ],
            )
            .unwrap();
        store.set_kind(0, ONLY_TARGET, true).unwrap();
        let st = strategy(DbKind::Postgres, &plans);
        let target = snap();
        let r = Render {
            kind: DbKind::Postgres,
            target: &target,
            plans: &plans,
            st: &st,
        };
        let tids = [0u32];
        let mut units = Units::new(DbKind::Postgres, &plans, &tids, &store, &st).unwrap();
        let mut out = Vec::new();
        while let Some(u) = units.next_unit().unwrap() {
            out.extend(r.statements(&u));
        }
        assert_eq!(
            out,
            vec![
                // Self reference: inserted with NULL, linked afterwards.
                r#"INSERT INTO "s"."t" ("id", "name", "parent", "note") OVERRIDING SYSTEM VALUE VALUES (2, 'it''s', NULL, NULL)"#.to_owned(),
                r#"UPDATE "s"."t" SET "parent" = 1 WHERE "id" = 2"#.to_owned(),
                r#"SELECT setval(s::regclass, m) FROM (SELECT pg_get_serial_sequence('"s"."t"', 'id') AS s, (SELECT max("id") FROM "s"."t") AS m) x WHERE s IS NOT NULL AND m IS NOT NULL AND m >= COALESCE(pg_sequence_last_value(s::regclass), 0)"#.to_owned(),
                // Only the changed column; the ignored one stays.
                r#"UPDATE "s"."t" SET "name" = 'new' WHERE "id" = 3"#.to_owned(),
                r#"UPDATE "s"."t" SET "parent" = NULL WHERE "id" = 9"#.to_owned(),
                r#"DELETE FROM "s"."t" WHERE "id" = 9"#.to_owned(),
            ]
        );
        drop(store);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn mysql_on_update_and_composite_delete() {
        let dir =
            std::env::temp_dir().join(format!("dbclient-script-test-{}", uuid::Uuid::new_v4()));
        let store = Store::create(&dir).unwrap();
        let mut upd = col("updated_at", Cat::DateTime, Role::Compared);
        upd.on_update = true;
        let plans = vec![plan(
            "t",
            vec![
                col("a", Cat::Int, Role::Key),
                col("b", Cat::Text, Role::Key),
                col("v", Cat::Decimal, Role::Compared),
                upd,
            ],
            vec![],
        )];
        store.add_table(0).unwrap();
        let rows: Vec<NewRow> = vec![
            NewRow {
                kind: DIFFERENT,
                src: Some(enc(vec![
                    t("1"),
                    t("x"),
                    t("2.50"),
                    t("2024-01-01 00:00:00"),
                ])),
                tgt: Some(enc(vec![
                    t("1"),
                    t("x"),
                    t("2.4"),
                    t("2024-01-01 00:00:00"),
                ])),
                cols: vec![2],
            },
            NewRow {
                kind: ONLY_TARGET,
                src: None,
                tgt: Some(enc(vec![t("2"), t("y"), t("1"), RawValue::Null])),
                cols: vec![],
            },
            NewRow {
                kind: ONLY_TARGET,
                src: None,
                tgt: Some(enc(vec![t("3"), t("z\\"), t("1"), RawValue::Null])),
                cols: vec![],
            },
        ];
        store.insert(0, 0, &rows).unwrap();
        store.set_kind(0, ONLY_TARGET, true).unwrap();
        let st = strategy(DbKind::Mysql, &plans);
        let target = Snapshot {
            kind: Some(DbKind::Mysql),
            database: "db".into(),
            ..Default::default()
        };
        let r = Render {
            kind: DbKind::Mysql,
            target: &target,
            plans: &plans,
            st: &st,
        };
        let tids = [0u32];
        let mut units = Units::new(DbKind::Mysql, &plans, &tids, &store, &st).unwrap();
        let mut out = Vec::new();
        let mut singles = Vec::new();
        while let Some(u) = units.next_unit().unwrap() {
            out.extend(r.statements(&u));
            singles.extend(r.singles(&u));
        }
        assert_eq!(out[0], "UPDATE `db`.`t` SET `v` = 2.50, `updated_at` = '2024-01-01 00:00:00' WHERE `a` = 1 AND `b` = 'x'");
        assert_eq!(
            out[1],
            "DELETE FROM `db`.`t` WHERE (`a`, `b`) IN ((2, 'y'), (3, 'z\\\\'))"
        );
        assert_eq!(singles[2].1, "(a, b) = (3, z\\)");
        drop(store);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn whole_row_deletes_take_one_row_each() {
        let dir =
            std::env::temp_dir().join(format!("dbclient-script-test-{}", uuid::Uuid::new_v4()));
        let store = Store::create(&dir).unwrap();
        let mut f = col("f", Cat::Float, Role::Compared);
        f.tgt_type = "real".into();
        let mut p = plan(
            "t",
            vec![
                col("a", Cat::Int, Role::Compared),
                col("s", Cat::Text, Role::Compared),
                f,
                col("j", Cat::Json, Role::Compared),
                col("note", Cat::Text, Role::Extra),
            ],
            vec![],
        );
        p.key_n = 0;
        p.modes.clear();
        p.match_by = crate::data_diff::plan::MatchBy::Row;
        let plans = vec![p];
        store.add_table(0).unwrap();
        let row = |a: &str| vec![t(a), t("x'y"), t("0.1"), t(r#"{"k": 1}"#), t("n")];
        let mut null_row = row("2");
        null_row[1] = RawValue::Null;
        let rows = vec![
            NewRow {
                kind: ONLY_SOURCE,
                src: Some(enc(row("5"))),
                tgt: None,
                cols: vec![],
            },
            // The same row twice in the target only: two deletes of one row each.
            NewRow {
                kind: ONLY_TARGET,
                src: None,
                tgt: Some(enc(row("1"))),
                cols: vec![],
            },
            NewRow {
                kind: ONLY_TARGET,
                src: None,
                tgt: Some(enc(row("1"))),
                cols: vec![],
            },
            NewRow {
                kind: ONLY_TARGET,
                src: None,
                tgt: Some(enc(null_row)),
                cols: vec![],
            },
        ];
        store.insert(0, 0, &rows).unwrap();
        store.set_kind(0, ONLY_TARGET, true).unwrap();
        let all = |kind: DbKind, target: &Snapshot| {
            let st = strategy(kind, &plans);
            let r = Render {
                kind,
                target,
                plans: &plans,
                st: &st,
            };
            let tids = [0u32];
            let mut units = Units::new(kind, &plans, &tids, &store, &st).unwrap();
            let (mut out, mut singles) = (Vec::new(), Vec::new());
            while let Some(u) = units.next_unit().unwrap() {
                out.extend(r.statements(&u));
                singles.extend(r.singles(&u));
            }
            (out, singles)
        };
        let (pg, singles) = all(DbKind::Postgres, &snap());
        assert_eq!(pg.len(), 4, "{pg:#?}");
        assert!(
            pg[0].starts_with(r#"INSERT INTO "s"."t" ("a", "s", "f", "j", "note") VALUES (5, "#),
            "{}",
            pg[0]
        );
        let cond =
            r#""a" = 1 AND "s" = 'x''y' AND "f" = CAST('0.1' AS real) AND "j"::text = '{"k": 1}'"#;
        assert_eq!(
            pg[1],
            format!(
                r#"DELETE FROM "s"."t" WHERE ctid = (SELECT ctid FROM "s"."t" WHERE {cond} LIMIT 1)"#
            )
        );
        assert_eq!(pg[1], pg[2]);
        assert!(pg[3].contains(r#""s" IS NULL"#), "{}", pg[3]);
        // The ignored column is not part of the row's identity.
        assert!(!pg[1].contains("note"));
        assert_eq!(singles[1].1, "(a, s, f, j) = (1, x'y, 0.1, {\"k\": 1})");

        let my_target = Snapshot {
            kind: Some(DbKind::Mysql),
            database: "db".into(),
            ..Default::default()
        };
        let (my, _) = all(DbKind::Mysql, &my_target);
        assert_eq!(
            my[1],
            "DELETE FROM `db`.`t` WHERE `a` = 1 AND CAST(CONVERT(`s` USING utf8mb4) AS BINARY) = CAST('x''y' AS BINARY) AND CAST(`f` AS CHAR) = '0.1' AND CAST(CONVERT(`j` USING utf8mb4) AS BINARY) = CAST('{\"k\": 1}' AS BINARY) LIMIT 1"
        );
        let lite_target = Snapshot {
            kind: Some(DbKind::Sqlite),
            database: "main".into(),
            ..Default::default()
        };
        let (lite, _) = all(DbKind::Sqlite, &lite_target);
        assert!(lite[1].starts_with(r#"DELETE FROM "main"."t" WHERE rowid = (SELECT rowid FROM "main"."t" WHERE "a" = '1' AND "s" = 'x''y'"#), "{}", lite[1]);
        assert!(lite[1].ends_with("LIMIT 1)"));
        drop(store);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
