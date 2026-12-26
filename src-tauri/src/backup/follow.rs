//! The rows a change reaches through foreign keys (since 1.15.0): starting
//! from the rows about to be updated or deleted, every row an `ON DELETE` / `ON UPDATE`
//! action (CASCADE, SET NULL, SET DEFAULT) deletes or changes with them, table after table and
//! in the same table, until nothing new is found. The backup keeps all of them; otherwise a
//! restore says it worked and the child rows are gone.
//!
//! Two steps: [`build`] reads the keys between the tables (which tables *can* be reached, no
//! row read), [`collect`] reads the rows' keys, level by level, locking them like the rows the
//! statement names. Nothing here is a best effort: what can't be followed is an error or a
//! `hidden` table, and the caller asks the user.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use super::capture::{self, Tbl, SQLITE_ROWID};
use super::format::{ColDef, KeyVal, Moved, TableRec, Writer};
use super::restore::{hash_values, typed_hash, value_sql};
use super::scope::RowSel;
use crate::drivers::{DbKind, RelationalConnection};
use crate::error::{DbError, DbResult};
use crate::transfer::dump::{get, query};
use crate::transfer::sqlgen::{quote, string_literal, table_name};
use crate::value::{RawValue, RowBatch};

/// Tables followed before giving up (the caller then asks).
const MAX_TABLES: usize = 1000;
/// Rows matched by key in one statement (SQLite refuses expressions deeper than 1000).
pub const CHUNK: usize = 300;

/// What a foreign key does to the referencing rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Act {
    /// RESTRICT / NO ACTION: the change fails, no other row changes.
    Nothing,
    Cascade,
    /// SET NULL / SET DEFAULT.
    Set,
}

impl Act {
    pub(super) fn of(rule: &str) -> Act {
        match rule {
            "c" | "CASCADE" => Act::Cascade,
            "n" | "d" | "SET NULL" | "SET DEFAULT" => Act::Set,
            _ => Act::Nothing,
        }
    }
}

/// A foreign key pointing at a table.
#[derive(Debug, Clone, PartialEq)]
pub struct Edge {
    pub child: Tbl,
    pub cols: Vec<String>,
    pub parent_cols: Vec<String>,
    pub on_delete: Act,
    pub on_update: Act,
    /// MySQL: the constraint's name and its rules as written back.
    pub name: String,
    pub rules: String,
    /// PostgreSQL: a partitioned table (its partitions are edges of their own).
    pub partitioned: bool,
    /// The child's rows can't all be seen by this account (row level security), or they are
    /// somewhere else (a foreign table as a partition).
    pub hidden: bool,
    /// A referenced column is generated: an update of any column may change it.
    pub generated: bool,
}

/// What happens to rows of a table.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Hit {
    pub delete: bool,
    /// Columns an update sets; `Some(None)`: can't tell, any of them.
    pub update: Option<Option<Vec<String>>>,
    /// TRUNCATE … CASCADE: every referencing table, whatever its rules.
    pub all: bool,
}

impl Hit {
    pub fn delete() -> Self {
        Hit { delete: true, ..Default::default() }
    }
    pub fn update(cols: Option<Vec<String>>) -> Self {
        Hit { update: Some(cols), ..Default::default() }
    }
    pub fn delete_and_update() -> Self {
        Hit { delete: true, update: Some(None), all: false }
    }
    pub fn all() -> Self {
        Hit { all: true, ..Default::default() }
    }

    /// Takes in what `o` says too; `true` when that was news.
    pub fn add(&mut self, o: &Hit) -> bool {
        let before = self.clone();
        self.delete |= o.delete;
        self.all |= o.all;
        match (&mut self.update, &o.update) {
            (_, None) => {}
            (u @ None, Some(n)) => *u = Some(n.clone()),
            (Some(None), _) => {}
            (u, Some(None)) => *u = Some(None),
            (Some(Some(a)), Some(Some(n))) => {
                for c in n {
                    if !a.iter().any(|x| x.eq_ignore_ascii_case(c)) {
                        a.push(c.clone());
                    }
                }
            }
        }
        *self != before
    }

    fn touches(&self, cols: &[String]) -> bool {
        match &self.update {
            None => false,
            Some(None) => true,
            Some(Some(set)) => set.iter().any(|c| cols.iter().any(|x| x.eq_ignore_ascii_case(c))),
        }
    }

    /// What this does to the rows referencing through `e`; `None`: nothing.
    pub fn through(&self, e: &Edge) -> Option<Hit> {
        if self.all {
            return Some(Hit::all());
        }
        let mut h = Hit::default();
        if self.delete {
            match e.on_delete {
                Act::Cascade => h.delete = true,
                Act::Set => h.update = Some(Some(e.cols.clone())),
                Act::Nothing => {}
            }
        }
        if (self.touches(&e.parent_cols) || e.generated && self.update.is_some()) && e.on_update != Act::Nothing {
            h.add(&Hit::update(Some(e.cols.clone())));
        }
        (h != Hit::default()).then_some(h)
    }
}

fn lit(kind: DbKind, s: &str) -> String {
    string_literal(kind, s)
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

/// SQLite tables of `db` declared `ON CONFLICT REPLACE`: an INSERT or UPDATE there deletes
/// the rows it collides with, so which rows change can't be told from the statement.
pub async fn sqlite_replacing(conn: &dyn RelationalConnection, kind: DbKind, db: &str) -> DbResult<Vec<String>> {
    if kind != DbKind::Sqlite {
        return Ok(Vec::new());
    }
    let rows = query(conn, &format!("SELECT name, sql FROM {}.sqlite_master WHERE type = 'table' AND sql LIKE '%conflict%'", quote(kind, db))).await?;
    Ok(rows.iter().filter(|r| crate::novice::sqlite_count::declares_replace(&get(r, 1))).map(|r| get(r, 0)).collect())
}

pub fn named(list: &[String], name: &str) -> bool {
    list.iter().any(|x| x.eq_ignore_ascii_case(name))
}

/// The query of [`edges`] (SQLite reads all foreign keys at once).
pub fn edges_sql(kind: DbKind, t: &Tbl) -> Option<String> {
    Some(match kind {
        DbKind::Postgres => {
            let cols = |key: &str, rel: &str| {
                format!(
                    "array_to_string(ARRAY(SELECT a.attname FROM unnest(k.{key}) WITH ORDINALITY u(n, o) \
                     JOIN pg_attribute a ON a.attrelid = k.{rel} AND a.attnum = u.n ORDER BY u.o), E'\\x01')"
                )
            };
            format!(
                "SELECT n.nspname, c.relname, {}, {}, k.confdeltype, k.confupdtype, c.relkind, row_security_active(c.oid), \
                 EXISTS (SELECT 1 FROM pg_attribute a WHERE a.attrelid = k.confrelid AND a.attnum = ANY (k.confkey) \
                 AND coalesce(to_jsonb(a) ->> 'attgenerated', '') <> '') \
                 FROM pg_constraint k JOIN pg_class c ON c.oid = k.conrelid JOIN pg_namespace n ON n.oid = c.relnamespace \
                 WHERE k.contype = 'f' AND k.confrelid = {}::regclass ORDER BY k.oid",
                cols("conkey", "conrelid"),
                cols("confkey", "confrelid"),
                lit(kind, &t.qualified(kind))
            )
        }
        DbKind::Mysql => format!(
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
            ),
        _ => return None,
    })
}

/// The foreign keys pointing at `t`, its own ones included.
pub async fn edges(conn: &dyn RelationalConnection, kind: DbKind, t: &Tbl) -> DbResult<Vec<Edge>> {
    let split = |s: String| -> Vec<String> { s.split('\u{1}').map(str::to_owned).collect() };
    let mut out: Vec<Edge> = Vec::new();
    let sql = edges_sql(kind, t).unwrap_or_default();
    match kind {
        DbKind::Postgres => {
            let rows = query(conn, &sql).await?;
            let child = |r: &[Option<String>]| Tbl { database: t.database.clone(), schema: Some(get(r, 0)), name: get(r, 1) };
            conn.ahead(rows.iter().filter(|r| get(r, 6) == "p").map(|r| family_sql(&child(r))).collect()).await;
            for r in rows {
                let e = Edge {
                    child: child(&r),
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

/// A table's own foreign key.
#[derive(Debug, Clone, PartialEq)]
pub struct OutFk {
    pub cols: Vec<String>,
    pub parent: Tbl,
    pub parent_cols: Vec<String>,
    /// PostgreSQL: the parent's partitions (its rows are there).
    pub parts: Vec<Tbl>,
    /// Every column can be NULL.
    pub nullable: bool,
}

/// The foreign keys `t` has (what its rows point at).
pub async fn outbound(conn: &dyn RelationalConnection, kind: DbKind, t: &Tbl) -> DbResult<Vec<OutFk>> {
    // One row per column: constraint, parent schema, parent, column, parent column, nullable.
    let sql = match kind {
        DbKind::Postgres => format!(
            "SELECT k.oid, n.nspname, c.relname, a.attname, pa.attname, NOT a.attnotnull FROM pg_constraint k \
             JOIN pg_class c ON c.oid = k.confrelid JOIN pg_namespace n ON n.oid = c.relnamespace \
             CROSS JOIN LATERAL unnest(k.conkey, k.confkey) WITH ORDINALITY u(x, y, o) \
             JOIN pg_attribute a ON a.attrelid = k.conrelid AND a.attnum = u.x \
             JOIN pg_attribute pa ON pa.attrelid = k.confrelid AND pa.attnum = u.y \
             WHERE k.contype = 'f' AND k.conrelid = {}::regclass ORDER BY k.oid, u.o",
            lit(kind, &t.qualified(kind))
        ),
        DbKind::Mysql => format!(
            "SELECT k.CONSTRAINT_NAME, k.REFERENCED_TABLE_SCHEMA, k.REFERENCED_TABLE_NAME, k.COLUMN_NAME, k.REFERENCED_COLUMN_NAME, c.IS_NULLABLE = 'YES' \
             FROM information_schema.KEY_COLUMN_USAGE k JOIN information_schema.COLUMNS c \
             ON c.TABLE_SCHEMA = k.TABLE_SCHEMA AND c.TABLE_NAME = k.TABLE_NAME AND c.COLUMN_NAME = k.COLUMN_NAME \
             WHERE k.TABLE_SCHEMA = {} AND k.TABLE_NAME = {} AND k.REFERENCED_TABLE_NAME IS NOT NULL ORDER BY k.CONSTRAINT_NAME, k.ORDINAL_POSITION",
            lit(kind, &t.database),
            lit(kind, &t.name)
        ),
        DbKind::Sqlite => format!(
            "SELECT f.id, NULL, f.\"table\", f.\"from\", f.\"to\", c.\"notnull\" = 0 FROM pragma_foreign_key_list({0}, {1}) AS f \
             JOIN pragma_table_info({0}, {1}) AS c ON c.name = f.\"from\" COLLATE NOCASE ORDER BY f.id, f.seq",
            lit(kind, &t.name),
            lit(kind, &sqlite_db(t))
        ),
        _ => return Ok(Vec::new()),
    };
    let mut out: Vec<OutFk> = Vec::new();
    let mut last = None;
    for r in query(conn, &sql).await? {
        let id = get(&r, 0);
        if last.as_ref() != Some(&id) {
            let parent = match kind {
                DbKind::Postgres => Tbl { database: t.database.clone(), schema: Some(get(&r, 1)), name: get(&r, 2) },
                DbKind::Mysql => Tbl { database: get(&r, 1), schema: None, name: get(&r, 2) },
                _ => Tbl { database: t.database.clone(), schema: None, name: get(&r, 2) },
            };
            out.push(OutFk { cols: Vec::new(), parent, parent_cols: Vec::new(), parts: Vec::new(), nullable: true });
            last = Some(id);
        }
        if let Some(f) = out.last_mut() {
            f.cols.push(get(&r, 3));
            f.parent_cols.push(get(&r, 4));
            f.nullable &= matches!(get(&r, 5).as_str(), "t" | "1");
        }
    }
    if kind == DbKind::Postgres {
        let mut known: Vec<(Tbl, Vec<Tbl>)> = Vec::new();
        for f in &mut out {
            if !known.iter().any(|(t, _)| t == &f.parent) {
                let parts = pg_family(conn, &f.parent.database, &f.parent).await?.into_iter().map(|m| m.t).filter(|t| t != &f.parent).collect();
                known.push((f.parent.clone(), parts));
            }
            if let Some((_, parts)) = known.iter().find(|(t, _)| t == &f.parent) {
                f.parts = parts.clone();
            }
        }
    }
    Ok(out)
}

/// A table of a [`pg_family`].
#[derive(Debug, Clone, PartialEq)]
pub struct Member {
    pub t: Tbl,
    /// `r` table, `p` partitioned, `f` foreign.
    pub relkind: String,
    /// Row level security applies to this account here.
    pub rls: bool,
}

impl Member {
    /// Its rows can't all be read (row level security), or they are somewhere else.
    pub fn hidden(&self) -> bool {
        self.rls || !matches!(self.relkind.as_str(), "r" | "p")
    }
}

/// The query of [`pg_family`].
pub fn family_sql(t: &Tbl) -> String {
    let kind = DbKind::Postgres;
    let reg = table_name(kind, Some(t.schema.as_deref().unwrap_or("public")), &t.name);
    format!(
            "WITH RECURSIVE f(oid, depth) AS (SELECT {}::regclass::oid, 0 UNION ALL \
             SELECT i.inhrelid, f.depth + 1 FROM pg_inherits i JOIN f ON i.inhparent = f.oid WHERE f.depth < 32) \
             SELECT DISTINCT n.nspname, c.relname, c.relkind::text, row_security_active(c.oid) FROM f JOIN pg_class c ON c.oid = f.oid \
             JOIN pg_namespace n ON n.oid = c.relnamespace",
            lit(kind, &reg)
        )
}

/// A PostgreSQL table and every table that inherits from it / is a partition of it.
pub async fn pg_family(conn: &dyn RelationalConnection, db: &str, t: &Tbl) -> DbResult<Vec<Member>> {
    let rows = query(conn, &family_sql(t)).await?;
    Ok(rows
        .iter()
        .map(|r| Member {
            t: Tbl { database: db.to_owned(), schema: Some(get(r, 0)), name: get(r, 1) },
            relkind: get(r, 2),
            rls: get(r, 3) != "f",
        })
        .collect())
}

/// The tables a change reaches through foreign keys.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Graph {
    /// Every table the change touches (the changed ones first), with what can happen to its
    /// rows through foreign keys.
    pub nodes: Vec<Node>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Node {
    pub t: Tbl,
    /// What the change itself or a foreign key can do here.
    pub(super) hit: Hit,
    /// What foreign keys do here (`None`: only the change itself).
    pub through: Option<Hit>,
    pub edges: Vec<Edge>,
    pub partitioned: bool,
    pub hidden: bool,
}

impl Graph {
    /// One changed table that no foreign key leads on from.
    pub fn alone(t: &Tbl, hit: &Hit) -> Self {
        Graph { nodes: vec![Node { t: t.clone(), hit: hit.clone(), through: None, edges: Vec::new(), partitioned: false, hidden: false }] }
    }
    pub(super) fn at(&self, t: &Tbl) -> Option<usize> {
        self.nodes.iter().position(|n| &n.t == t)
    }
    /// The foreign keys pointing at `t`.
    pub fn edges_of(&self, t: &Tbl) -> &[Edge] {
        self.at(t).and_then(|i| self.nodes.get(i)).map(|n| n.edges.as_slice()).unwrap_or_default()
    }
    /// The tables that what happens to rows of `t` can reach from there (partitioned tables
    /// hold no rows: left out).
    pub fn beyond(&self, t: &Tbl) -> Vec<Tbl> {
        let mut seen: Vec<usize> = Vec::new();
        let mut todo: Vec<usize> = self.at(t).into_iter().collect();
        while let Some(n) = todo.pop().and_then(|i| self.nodes.get(i)) {
            for j in n.edges.iter().filter(|e| n.hit.through(e).is_some()).filter_map(|e| self.at(&e.child)) {
                if !seen.contains(&j) {
                    seen.push(j);
                    todo.push(j);
                }
            }
        }
        seen.iter().filter_map(|i| self.nodes.get(*i)).filter(|n| !n.partitioned).map(|n| n.t.clone()).collect()
    }
    /// Values put back (not only rows deleted) reach another table.
    pub fn by_update(&self, starts: &[(Tbl, Hit)]) -> bool {
        starts.iter().any(|(t, h)| !h.delete && self.edges_of(t).iter().any(|e| h.through(e).is_some()))
    }
    /// A row changed here may make SQLite delete others (`ON CONFLICT REPLACE`).
    pub fn replaces(&self, replacing: &[String]) -> bool {
        self.nodes.iter().any(|n| n.hit.update.is_some() && named(replacing, &n.t.name))
    }
    /// Tables reached only through foreign keys.
    pub fn reached(&self, starts: &[Tbl]) -> Vec<Tbl> {
        self.nodes.iter().filter(|n| !starts.contains(&n.t)).map(|n| n.t.clone()).collect()
    }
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
    while !todo.is_empty() {
        // Every table waiting is asked about: all of them in one round trip.
        conn.ahead(todo.iter().filter(|i| !read.contains(i)).filter_map(|i| g.nodes.get(*i)).filter_map(|n| edges_sql(kind, &n.t)).collect()).await;
        let Some(i) = todo.pop_front() else { break };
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

pub const TOO_MANY: &str = "BACKUP_FOLLOW_TABLES";
fn too_many() -> DbError {
    DbError::query(trs!(BACKUP_DECISION_NEEDED)).with_code(TOO_MANY)
}

/// The rows of one table a change names, and what it does to them.
#[derive(Debug, Clone, PartialEq)]
pub struct Seed {
    pub t: Tbl,
    pub hit: Hit,
    pub sel: RowSel,
    /// An UPDATE that sets key columns: each key column's new value as SQL over the row
    /// (in key order), so a restore can give the row its old key back.
    pub new_key: Option<Vec<String>>,
}

/// What to back up row by row: the rows the change names and, with `graph`, the ones foreign
/// keys change with them.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Job {
    pub seeds: Vec<Seed>,
    pub graph: Option<Graph>,
    /// The tables' records, read while planning (only with `graph`).
    pub recs: Vec<(Tbl, TableRec)>,
    /// Keys the change replaces, known without asking the server (grid edits).
    pub moved: Vec<(Tbl, Moved)>,
    /// The key columns `moved` is about, in order.
    pub moved_key: Vec<String>,
    /// The seeds match rows by their key's values (no session time zone in them, unless a key
    /// column is a TIMESTAMP).
    pub by_key: bool,
    /// Tables without a key, reached through foreign keys, whose rows lead nowhere further:
    /// backed up whole next to the others' rows.
    pub whole: Vec<Tbl>,
    /// MySQL, a session that isn't in UTC: [`collect`] finds the rows the change names as the
    /// session reads them, their keys in UTC, and leaves the session in UTC for the rest.
    pub to_utc: bool,
}

impl Job {
    /// The changed tables, each once.
    pub fn tables(&self) -> Vec<Tbl> {
        let mut out: Vec<Tbl> = Vec::new();
        for s in &self.seeds {
            if !out.contains(&s.t) {
                out.push(s.t.clone());
            }
        }
        out
    }
    pub async fn load_recs(&mut self, conn: &dyn RelationalConnection, kind: DbKind) -> DbResult<()> {
        let mut want = self.tables();
        if let Some(g) = &self.graph {
            for n in g.nodes.iter().filter(|n| !n.partitioned) {
                if !want.contains(&n.t) {
                    want.push(n.t.clone());
                }
            }
        }
        want.retain(|t| !self.recs.iter().any(|(x, _)| x == t));
        capture::ahead(conn, kind, &want).await;
        for t in want {
            let rec = capture::table_rec(conn, kind, &t).await?;
            self.recs.push((t, rec));
        }
        #[cfg(debug_assertions)]
        for (t, rec) in &self.recs {
            super::old_lookups::check_rec(conn, kind, t, rec).await;
        }
        Ok(())
    }
    /// Every table's rows can be found again: by a key, or (a table foreign keys reach, and
    /// nothing further from it) by taking the table whole. Sets [`Job::whole`].
    pub fn keyed(&mut self) -> bool {
        let named = self.tables();
        self.whole = self.recs.iter().filter(|(_, r)| r.key.is_empty()).map(|(t, _)| t.clone()).collect();
        let leads_on = |t: &Tbl| self.graph.iter().flat_map(|g| &g.nodes).any(|n| &n.t == t && n.edges.iter().any(|e| n.hit.through(e).is_some()));
        !self.recs.is_empty() && !self.whole.iter().any(|t| named.contains(t) || leads_on(t))
    }
}

/// Rows found in one table.
pub struct Found {
    pub t: Tbl,
    rec: TableRec,
    /// The columns read: the key, then what other tables reference.
    probe: Vec<ColDef>,
    n_key: usize,
    rows: Vec<Vec<RawValue>>,
    at: HashMap<u128, usize>,
    hits: Vec<Hit>,
    /// How many times each is updated (by the change itself, and once per foreign key).
    updates: Vec<u32>,
    direct: Vec<bool>,
    /// Taken whole: rows deleted / updated here, counted only.
    whole: Option<(u64, u64)>,
    /// How the rows were found (the backup's list shows it).
    via: Vec<String>,
    /// With the row (its place in `rows`).
    moved: Vec<(Moved, usize)>,
    /// A table the change itself names: in the backup even when no row matched.
    named: bool,
}

impl Found {
    fn key(&self, i: usize) -> &[RawValue] {
        self.rows.get(i).and_then(|r| r.get(..self.n_key)).unwrap_or_default()
    }
    /// Rows deleted / changed only because a foreign key says so.
    pub fn cascaded(&self) -> (u64, u64) {
        let mut n = self.whole.unwrap_or_default();
        for (h, direct) in self.hits.iter().zip(&self.direct) {
            match (direct, h.delete) {
                (true, _) => {}
                (false, true) => n.0 += 1,
                (false, false) => n.1 += 1,
            }
        }
        n
    }
    pub fn is_empty(&self) -> bool {
        self.rows.is_empty() && self.whole.unwrap_or_default() == (0, 0)
    }
    pub fn is_whole(&self) -> bool {
        self.whole.is_some()
    }
    /// Hashes of the rows' keys.
    pub fn keys(&self) -> impl Iterator<Item = u128> + '_ {
        (0..self.rows.len()).map(|i| typed_hash(self.key(i).iter()))
    }
    /// Rows the change itself names.
    pub fn named_rows(&self) -> u64 {
        self.direct.iter().filter(|d| **d).count() as u64
    }
    /// Row changes to expect here: a row updated through two foreign keys counts twice, and
    /// once more when it is deleted (as SQLite counts them).
    pub fn changes(&self) -> u64 {
        let (d, u) = self.whole.unwrap_or_default();
        d + u + self.updates.iter().map(|n| u64::from(*n)).sum::<u64>() + self.hits.iter().filter(|h| h.delete).count() as u64
    }
}

/// How far [`collect`] may go.
pub struct Budget<'a> {
    /// Bytes of keys held, then [`capture::over_cap`].
    pub bytes: Option<u64>,
    /// Rows, then the same (plans, which only count).
    pub rows: Option<u64>,
    pub deadline: Option<Instant>,
    pub cancel: &'a AtomicBool,
}

fn col(kind: DbKind, alias: Option<&str>, c: &str) -> String {
    let name = if kind == DbKind::Sqlite && c == SQLITE_ROWID { "rowid".to_owned() } else { quote(kind, c) };
    match alias {
        Some(a) => format!("{a}.{name}"),
        None => name,
    }
}

/// MySQL TIMESTAMP columns read in UTC, whatever the session's time zone, also in the hour that
/// comes twice when summer time ends.
pub fn is_timestamp(kind: DbKind, c: &ColDef) -> bool {
    kind == DbKind::Mysql && c.type_name.trim_start().to_ascii_lowercase().starts_with("timestamp")
}

/// A column as [`capture::select_sql`] reads it.
fn probe(kind: DbKind, alias: Option<&str>, c: &ColDef, to_utc: bool) -> String {
    let name = col(kind, alias, &c.name);
    if to_utc && is_timestamp(kind, c) {
        format!("TIMESTAMP'1970-01-01 00:00:00' + INTERVAL UNIX_TIMESTAMP({name}) SECOND")
    } else if c.exact {
        format!("({name} + 0e0)")
    } else {
        name
    }
}

/// `key = …` for each of `rows` (their first values are the key's).
pub fn key_in<'r>(kind: DbKind, alias: Option<&str>, key: &[ColDef], rows: impl Iterator<Item = &'r [RawValue]>) -> String {
    let one = |c: &ColDef, v: &RawValue| match v {
        RawValue::Text(s) if s.contains('\\') || s.contains(char::is_control) => crate::plain_strings::lookup(kind, s),
        v => value_sql(kind, Some(c), v.clone()),
    };
    if let [c] = key {
        let mut null = false;
        let vals: Vec<String> = rows
            .filter_map(|r| match r.first() {
                None | Some(RawValue::Null) => {
                    null = true;
                    None
                }
                Some(v) => Some(one(c, v)),
            })
            .collect();
        let name = col(kind, alias, &c.name);
        let mut out = if vals.is_empty() { "1 = 0".to_owned() } else { format!("{name} IN ({})", vals.join(", ")) };
        if null {
            out.push_str(&format!(" OR {name} IS NULL"));
        }
        return out;
    }
    let ors: Vec<String> = rows
        .map(|r| {
            let ands: Vec<String> = key
                .iter()
                .zip(r.iter())
                .map(|(c, v)| match v {
                    RawValue::Null => format!("{} IS NULL", col(kind, alias, &c.name)),
                    v => format!("{} = {}", col(kind, alias, &c.name), one(c, v)),
                })
                .collect();
            format!("({})", ands.join(" AND "))
        })
        .collect();
    if ors.is_empty() { "1 = 0".into() } else { ors.join(" OR ") }
}

fn only(kind: DbKind) -> &'static str {
    if kind == DbKind::Postgres { "ONLY " } else { "" }
}

/// Runs a SELECT and hands over its rows; stops with an error at the budget.
async fn read(conn: &dyn RelationalConnection, sql: &str, b: &Budget<'_>, used: &mut (u64, u64), mut f: impl FnMut(Vec<RawValue>)) -> DbResult<()> {
    if b.cancel.load(Ordering::Relaxed) {
        return Err(DbError::query(trs!(BACKUP_CANCELLED)).with_code("BACKUP_CANCELLED"));
    }
    if b.deadline.is_some_and(|d| Instant::now() > d) {
        return Err(capture::over_cap());
    }
    let (tx, mut rx) = tokio::sync::mpsc::channel::<RowBatch>(4);
    let produce = conn.stream_rows(sql, tx);
    let consume = async {
        let mut over = false;
        while let Some(batch) = rx.recv().await {
            if over {
                continue;
            }
            if let RowBatch::Rows(rows) = batch {
                used.0 += rows.len() as u64;
                used.1 += rows.iter().map(|r| capture::row_bytes(r)).sum::<u64>();
                if b.rows.is_some_and(|m| used.0 > m) || b.bytes.is_some_and(|m| used.1 > m) {
                    over = true;
                    rx.close();
                    continue;
                }
                rows.into_iter().for_each(&mut f);
            }
        }
        over
    };
    let (p, over) = tokio::join!(produce, consume);
    if over {
        return Err(capture::over_cap());
    }
    p?;
    Ok(())
}

/// Finds the rows: the ones the change names, then level by level what foreign keys change
/// with them. `lock`: FOR UPDATE, like the rows of the backup itself, so nobody changes or
/// adds any before the statement runs. Parents come before their children.
pub async fn collect(conn: &dyn RelationalConnection, kind: DbKind, job: &Job, lock: bool, b: &Budget<'_>) -> DbResult<Vec<Found>> {
    let mut found: Vec<Found> = Vec::new();
    let mut used = (0u64, 0u64);
    let node = |t: &Tbl| job.graph.as_ref().and_then(|g| g.nodes.iter().find(|n| &n.t == t));
    let open = |t: &Tbl| -> DbResult<Found> {
        let rec = job.recs.iter().find(|(x, _)| x == t).map(|(_, r)| r.clone()).ok_or_else(|| DbError::internal(format!("no record of {}", t.display())))?;
        let def = |c: &String| rec.columns.iter().find(|d| d.name.eq_ignore_ascii_case(c)).cloned().unwrap_or(ColDef { name: c.clone(), ..Default::default() });
        let whole = job.whole.contains(t);
        let mut probe: Vec<ColDef> = rec.key.iter().map(def).collect();
        let n_key = probe.len();
        if n_key == 0 && !whole {
            return Err(not_found_again(t));
        }
        for e in node(t).map(|n| n.edges.as_slice()).unwrap_or_default() {
            for c in &e.parent_cols {
                if !probe.iter().any(|p| p.name.eq_ignore_ascii_case(c)) {
                    probe.push(def(c));
                }
            }
        }
        Ok(Found { t: t.clone(), rec, probe, n_key, rows: Vec::new(), at: HashMap::new(), hits: Vec::new(), updates: Vec::new(), direct: Vec::new(), whole: whole.then_some((0, 0)), via: Vec::new(), moved: Vec::new(), named: false })
    };
    // (table, what happens, rows)
    let mut todo: VecDeque<(usize, Hit, Vec<usize>)> = VecDeque::new();
    let suffix = |of: &str| match kind {
        _ if !lock => String::new(),
        DbKind::Postgres if !of.is_empty() => format!(" FOR UPDATE OF {of}"),
        DbKind::Postgres | DbKind::Mysql => " FOR UPDATE".to_owned(),
        _ => String::new(),
    };
    for s in &job.seeds {
        let at = match found.iter().position(|f| f.t == s.t) {
            Some(i) => i,
            None => {
                found.push(open(&s.t)?);
                found.len() - 1
            }
        };
        let Some(f) = found.get_mut(at) else { continue };
        f.named = true;
        let mut cols: Vec<String> = f.probe.iter().map(|c| probe(kind, None, c, job.to_utc)).collect();
        let n_probe = cols.len();
        for (c, x) in f.probe.iter().take(f.n_key).zip(s.new_key.iter().flatten()) {
            cols.push(match kind {
                DbKind::Postgres if !c.type_name.is_empty() => format!("CAST(({x}) AS {})", c.type_name),
                _ => format!("({x})"),
            });
        }
        let alias = s.sel.alias.as_ref().map(|a| format!(" AS {}", quote(kind, a))).unwrap_or_default();
        let tail = s.sel.tail.as_ref().map(|t| format!("\n{t}")).unwrap_or_default();
        let sql = format!(
            "SELECT {} FROM {}{}{alias} WHERE (\n{}\n){tail}{}",
            cols.join(", "),
            only(kind),
            s.t.qualified(kind),
            s.sel.where_sql,
            suffix("")
        );
        f.via.push(match &s.sel.tail {
            Some(t) => format!("{} {t}", s.sel.where_sql),
            None => s.sel.where_sql.clone(),
        });
        // A new key worked out in the session's time zone isn't the one stored.
        let follow_key = s.new_key.is_some() && !(job.to_utc && f.probe.iter().take(f.n_key).any(|c| is_timestamp(kind, c)));
        let mut ids = Vec::new();
        // Every row the change names is a row of its own: two that look the same here would be
        // one row too few in the backup.
        let mut seen: HashSet<u128> = HashSet::new();
        let mut same = false;
        read(conn, &sql, b, &mut used, |mut row| {
            let new = row.split_off(n_probe.min(row.len()));
            let key = row.get(..f.n_key).unwrap_or_default();
            let moved = if follow_key && hash_values(key.iter()) != hash_values(new.iter()) { KeyVal::of(key).zip(KeyVal::of(&new)) } else { None };
            let h = typed_hash(key.iter());
            same |= !seen.insert(h);
            let i = *f.at.entry(h).or_insert_with(|| {
                f.rows.push(row);
                f.hits.push(Hit::default());
                f.updates.push(0);
                f.direct.push(true);
                f.rows.len() - 1
            });
            if let Some((from, to)) = moved {
                f.moved.push((Moved { from, to, set: None }, i));
            }
            if s.hit.update.is_some() {
                if let Some(n) = f.updates.get_mut(i) {
                    *n += 1;
                }
            }
            if f.hits.get_mut(i).is_some_and(|x| x.add(&s.hit)) {
                ids.push(i);
            }
        })
        .await?;
        if same {
            return Err(not_found_again(&s.t));
        }
        todo.push_back((at, s.hit.clone(), ids));
    }
    if job.to_utc {
        conn.execute("SET time_zone = '+00:00'", 0).await?;
    }
    for f in &mut found {
        let mut from: Vec<&Moved> = job.moved.iter().filter(|(t, _)| t == &f.t && f.rec.key == job.moved_key).map(|(_, m)| m).collect();
        if from.is_empty() || job.to_utc && f.probe.iter().take(f.n_key).any(|c| is_timestamp(kind, c)) {
            continue;
        }
        // The grid has its keys as text.
        let rows: HashMap<u128, usize> = (0..f.rows.len()).map(|i| (hash_values(f.key(i).iter()), i)).collect();
        for m in from.drain(..) {
            if let Some(i) = rows.get(&hash_values(KeyVal::raw(&m.from).iter())) {
                f.moved.push((m.clone(), *i));
            }
        }
    }
    while let Some((at, hit, ids)) = todo.pop_front() {
        let Some(parent) = found.get(at).map(|f| f.t.clone()) else { continue };
        for e in node(&parent).map(|n| n.edges.as_slice()).unwrap_or_default() {
            let Some(h) = hit.through(e) else { continue };
            if e.partitioned {
                continue;
            }
            let child = match found.iter().position(|f| f.t == e.child) {
                Some(i) => i,
                None => {
                    found.push(open(&e.child)?);
                    found.len() - 1
                }
            };
            let mut fresh: Vec<usize> = Vec::new();
            for chunk in ids.chunks(CHUNK) {
                let Some(p) = found.get(at) else { break };
                let Some(c) = found.get(child) else { break };
                let mut cols: Vec<String> = c.probe.iter().map(|x| probe(kind, Some("dbc_c"), x, false)).collect();
                if c.whole.is_some() {
                    cols = vec!["1".to_owned()];
                }
                // The database's own comparison (types, collations), as the key's check does.
                let on: Vec<String> = e
                    .parent_cols
                    .iter()
                    .zip(&e.cols)
                    .map(|(pc, cc)| format!("{} = {}", col(kind, Some("dbc_p"), pc), col(kind, Some("dbc_c"), cc)))
                    .collect();
                let sql = format!(
                    "SELECT {} FROM {o}{} AS dbc_p JOIN {o}{} AS dbc_c ON {} WHERE {}{}",
                    cols.join(", "),
                    parent.qualified(kind),
                    e.child.qualified(kind),
                    on.join(" AND "),
                    key_in(kind, Some("dbc_p"), p.probe.get(..p.n_key).unwrap_or_default(), chunk.iter().map(|i| p.key(*i))),
                    suffix("dbc_c"),
                    o = only(kind),
                );
                let Some(c) = found.get_mut(child) else { break };
                read(conn, &sql, b, &mut used, |row| {
                    if let Some((d, u)) = c.whole.as_mut() {
                        *(if h.delete { d } else { u }) += 1;
                        return;
                    }
                    let k = typed_hash(row.get(..c.n_key).unwrap_or_default().iter());
                    let i = *c.at.entry(k).or_insert_with(|| {
                        c.rows.push(row);
                        c.hits.push(Hit::default());
                        c.updates.push(0);
                        c.direct.push(false);
                        c.rows.len() - 1
                    });
                    if h.update.is_some() {
                        if let Some(n) = c.updates.get_mut(i) {
                            *n += 1;
                        }
                    }
                    if c.hits.get_mut(i).is_some_and(|x| x.add(&h)) {
                        fresh.push(i);
                    }
                })
                .await?;
            }
            if !fresh.is_empty() {
                if let Some(c) = found.get_mut(child) {
                    let via = format!("{} → {} ({})", e.cols.join(", "), parent.display(), e.parent_cols.join(", "));
                    if !c.via.contains(&via) {
                        c.via.push(via);
                    }
                }
                todo.push_back((child, h, fresh));
            }
        }
    }
    Ok(found)
}

fn not_found_again(t: &Tbl) -> DbError {
    DbError::query(tr!(BACKUP_FOLLOW_CHANGED, table = t.display())).with_code("BACKUP_FOLLOW")
}

/// Columns MySQL fills on its own when a row changes (`ON UPDATE CURRENT_TIMESTAMP`).
fn filled_on_update(rec: &TableRec) -> impl Iterator<Item = String> + '_ {
    rec.columns.iter().filter(|c| {
        let head = format!("{} ", quote(DbKind::Mysql, &c.name));
        rec.ddl.lines().map(str::trim_start).any(|l| l.starts_with(&head) && l.contains("ON UPDATE CURRENT_TIMESTAMP"))
    }).map(|c| c.name.clone())
}

/// Every column that changes in a row besides the key: the ones `hit` sets and the ones MySQL
/// fills on its own. `None`: not known.
pub fn set_columns(kind: DbKind, rec: &TableRec, hit: &Hit) -> Option<Vec<String>> {
    let Some(cols) = &hit.update else { return Some(Vec::new()) };
    let mut v = cols.clone()?;
    if kind == DbKind::Mysql {
        v.extend(filled_on_update(rec));
    }
    v.retain(|c| !named(&rec.key, c));
    v.sort();
    v.dedup();
    Some(v)
}

/// Writes the rows found, whole, into the backup: changed tables first, then the ones reached
/// through foreign keys, parents before children. Every row found must be read again
/// (they are locked): one that isn't is an error, never a shorter backup.
pub async fn write(conn: &dyn RelationalConnection, kind: DbKind, found: &[Found], w: &mut Writer, cancel: &AtomicBool, cap: Option<u64>) -> DbResult<()> {
    let mut used = 0u64;
    for f in found {
        if f.is_empty() && !f.named {
            continue;
        }
        let mut rec = f.rec.clone();
        if f.whole.is_some() {
            if kind == DbKind::Postgres {
                // Nobody adds rows to it between this read and the change.
                conn.execute(&format!("LOCK TABLE {} IN SHARE ROW EXCLUSIVE MODE", f.t.qualified(kind)), 0).await?;
            }
            rec.partial = None;
            w.table(&rec, &f.t.database)?;
            let sql = capture::select_sql(kind, &f.t, &rec, None, true);
            used = capture::write_rows_capped(conn, &sql, w, cancel, Some((cap.unwrap_or(u64::MAX), used))).await?.1;
            continue;
        }
        rec.partial = Some(f.via.join("; "));
        rec.moved = f.moved.iter().map(|(m, i)| Moved { set: f.hits.get(*i).and_then(|h| set_columns(kind, &rec, h)), ..m.clone() }).collect();
        let mut all = Hit::default();
        f.hits.iter().for_each(|h| {
            all.add(h);
        });
        rec.sets = set_columns(kind, &rec, &all);
        w.table(&rec, &f.t.database)?;
        let key = f.probe.get(..f.n_key).unwrap_or_default();
        let pos: Vec<usize> = rec.key.iter().filter_map(|k| rec.columns.iter().position(|c| &c.name == k)).collect();
        let all: Vec<usize> = (0..f.rows.len()).collect();
        for chunk in all.chunks(CHUNK) {
            let sel = RowSel { alias: None, where_sql: key_in(kind, None, key, chunk.iter().map(|i| f.key(*i))), tail: None };
            let sql = capture::select_sql(kind, &f.t, &rec, Some(&sel), true);
            let mut rows: Vec<(usize, Vec<RawValue>)> = Vec::new();
            let b = Budget { bytes: cap, rows: None, deadline: None, cancel };
            let mut u = (0, used);
            read(conn, &sql, &b, &mut u, |row| {
                if let Some(i) = f.at.get(&typed_hash(pos.iter().filter_map(|i| row.get(*i)))) {
                    rows.push((*i, row));
                }
            })
            .await?;
            used = u.1;
            rows.sort_by_key(|(i, _)| *i);
            // Each exactly once: none missing, and no key that fits two rows.
            if rows.iter().map(|(i, _)| i).ne(chunk.iter()) {
                return Err(not_found_again(&f.t));
            }
            w.rows(&rows.into_iter().map(|(_, r)| r).collect::<Vec<_>>())?;
        }
    }
    Ok(())
}
