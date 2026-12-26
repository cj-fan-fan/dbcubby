//! Backups before a change made in DBCubby: what to back up (the plan shown in the
//! confirmation) and writing it.
//!
//! - Rows: a single-table UPDATE / DELETE whose WHERE can be read again, on a table with a
//!   key: only the rows it is about, read with `FOR UPDATE` in the statement's own
//!   transaction, whatever the table's size (owner's answer 1).
//! - Tables: otherwise the affected tables' structure and data (structure only for changes
//!   that lose nothing), read in one consistent transaction on a connection of its own. Over
//!   the size limit, or size unknown, the user chooses.
//! - Unknown: the tables can't be told; no automatic backup, the user decides.

use std::sync::atomic::AtomicBool;

use serde::{Deserialize, Serialize};

use super::check::Expect;
use super::capture::{self, Tbl};
use super::follow::{self, pg_family, Hit, Job};
use super::format::{Head, Rec};
use super::model::{Content, Entry, Op, Origin, Source};
use super::scope::{self, Effect, RowSel, Scope, Unknown};
use super::size;
use super::Backups;
use crate::drivers::ahead::Ahead;
use crate::drivers::{DbKind, RelationalConnection, TxStatus};
use crate::error::{DbError, DbResult};
use crate::store::config::ConnectionConfig;
use crate::transfer::dump::{get, query};
use crate::transfer::sqlgen::{quote, string_literal, table_name};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub enum Mode {
    /// Nothing to back up (nothing is lost) or backups are off.
    #[default]
    None,
    Rows,
    Tables,
    /// The tables can't be told.
    Unknown,
}

/// The user's choice in the confirmation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub enum Choice {
    /// What the plan says; refused when it needs a decision.
    #[default]
    Auto,
    /// Only the rows about to change (offered when possible).
    RowsOnly,
    /// No backup, go on.
    Skip,
    /// Go on although what the plan's `not_backed_up` names (dropped with a database) can't be
    /// backed up; the rest as planned, asked about again if that needs a decision of its own.
    AcceptLost,
}

impl Choice {
    /// What is left of the choice once "run anyway" has answered the question about what a
    /// dropped database loses: for anything else it chose nothing (`Auto`).
    pub fn beyond_lost(self) -> Choice {
        if self == Choice::AcceptLost { Choice::Auto } else { self }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(rename_all = "camelCase")]
pub struct PlanTable {
    pub schema: Option<String>,
    pub name: String,
    pub bytes: Option<u64>,
    pub rows: Option<u64>,
    /// Structure only (the change loses nothing).
    pub structure_only: bool,
    /// Added because a foreign key cascades to it.
    pub cascade: bool,
    /// Rows mode: this table has no key, so it is taken whole next to the others' rows.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub whole: bool,
    /// Rows foreign keys delete or change here besides the ones the change names (in the
    /// changed table itself too).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reached: Option<Reached>,
}

/// Rows a change deletes / changes through foreign keys.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Default)]
#[serde(rename_all = "camelCase")]
pub struct Reached {
    pub deletes: bool,
    pub updates: bool,
    /// How many, when counted (within a time limit).
    pub deleted: Option<u64>,
    pub updated: Option<u64>,
}

/// Something the confirmation says next to the backup line.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "camelCase", rename_all_fields = "camelCase")]
pub enum Note {
    /// A trigger on this table may change other tables, or other rows of the same table, which
    /// are not backed up.
    Trigger { table: String },
    /// A rule (PostgreSQL `CREATE RULE`) on this table may change other tables.
    Rule { table: String },
    /// A temporary table: not backed up (it goes with the session anyway, and another
    /// connection can't read it).
    Temporary { table: String },
}

/// Why no automatic backup.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "why", rename_all = "camelCase", rename_all_fields = "camelCase")]
pub enum Why {
    Program { keyword: String },
    Unreadable,
    Unfamiliar { keyword: String },
    /// Transaction control among several statements.
    Transaction { keyword: String },
    /// `SET search_path` / `USE` that can't be followed.
    NameContext { keyword: String },
    Function { name: String },
    View { name: String },
    /// A foreign table among the partitions: its rows are on another server, a backup can't
    /// have them.
    ForeignPartition { table: String },
    /// The statement names a table that isn't there (as the server would read the name).
    NotFound { name: String },
    /// The name matches more than one table (names that differ only in case).
    Ambiguous { name: String },
    /// `DROP … CASCADE` of something whose dependent tables can't be looked up (or `DROP
    /// EXTENSION` whose own tables can't).
    Dependents { what: String },
    /// A foreign key changes rows of this table too, and this account can't see all of them
    /// (row level security, a foreign table).
    CascadeHidden { table: String },
    /// The statement changes every row of this table, and this account can't see all of them
    /// (row level security).
    RowsHidden { table: String },
    /// A table of another database (MySQL) / of an attached file or `temp` (SQLite) changes:
    /// a backup holds one database's tables. `linked`: through a foreign key; else the
    /// statement names it (next to a table of the first database, or SQLite: at all).
    OtherDatabase { table: String, database: String, linked: bool },
    /// The statement ran and changed more rows than the backup has, so it was undone.
    MoreRows { backed: u64, changed: u64 },
    /// MariaDB: a system-versioned table, which a backup can't hold yet.
    Versioned { table: String },
    /// MariaDB: a sequence, which a backup can't hold yet.
    Sequence { name: String },
    /// PostgreSQL `DROP DATABASE` of a database that is there: another one than the
    /// connection's, so nothing of it can be backed up from here.
    DropDatabase { name: String },
    /// MariaDB `DELETE HISTORY`: the history of a system-versioned table, which no backup holds.
    History { table: String },
}

/// One of the databases a change touches when they are more than a backup can hold
/// ([`Why::OtherDatabase`]): what to take snapshots of first.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(rename_all = "camelCase")]
pub struct PlanDatabase {
    /// SQLite: the name it is attached under (`main`, `temp`).
    pub name: String,
    /// The one the tab is in (SQLite: the connection's own file).
    pub current: bool,
    /// SQLite only: its file; empty when there is none (`temp`, in memory), so no snapshot either.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(rename_all = "camelCase")]
pub struct Plan {
    /// "Back up before changes" is on for the connection.
    pub enabled: bool,
    pub mode: Mode,
    pub op: Option<Op>,
    pub tables: Vec<PlanTable>,
    pub notes: Vec<Note>,
    pub why: Option<Why>,
    /// With [`Why::OtherDatabase`]: every database the change touches, the tab's first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub databases: Vec<PlanDatabase>,
    /// Data to back up (tables mode; rows mode: the estimate for the rows).
    pub total_bytes: Option<u64>,
    pub limit_bytes: u64,
    pub too_big: bool,
    pub size_unknown: bool,
    /// Why the size is unknown when the statistics couldn't be read: the error code, or
    /// `"TIMEOUT"` (1.15.0: a lock or a timeout is explained as "the table is busy").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size_cause: Option<String>,
    /// The rows turned out to be over the limit while they were read (the estimate was lower).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub over_while_reading: bool,
    /// "Only the rows about to change" can be offered.
    pub rows_available: bool,
    /// The confirmation must ask (unknown, too big, size unknown).
    pub needs_decision: bool,
    /// The WHERE read again in rows mode (not sent to the UI).
    #[serde(skip)]
    pub rows: Option<RowSel>,
    /// What rows mode backs up (not sent to the UI).
    #[serde(skip)]
    pub job: Option<Box<Job>>,
    #[serde(skip)]
    pub resolved: Vec<(Tbl, bool)>,
    /// Rows mode: the table, when this account may not see all its rows (not sent to the UI).
    #[serde(skip)]
    pub unseen: Option<String>,
    /// MySQL / MariaDB `DROP DATABASE`: its objects a backup can't hold yet (MariaDB's
    /// system-versioned tables and sequences), lost with it. The rest is backed up as
    /// planned; every confirmation names these, and a SQL file asks.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub not_backed_up: Vec<super::format::NotBackedUp>,
    /// MariaDB `CREATE OR REPLACE TABLE`: the tables it drops before making the new one (not
    /// sent to the UI): a failure says the old one may be gone and the backup is kept.
    #[serde(skip)]
    pub replaced: Vec<String>,
}

impl Plan {
    pub fn off() -> Self {
        Plan { enabled: false, ..Default::default() }
    }
    pub fn nothing(&self) -> bool {
        self.mode == Mode::None
    }
}

fn lit(kind: DbKind, s: &str) -> String {
    string_literal(kind, s)
}

/// The default database name a target belongs to.
pub fn default_db(kind: DbKind, database: Option<&str>) -> String {
    match kind {
        DbKind::Sqlite => database.filter(|d| !d.is_empty()).unwrap_or("main").to_owned(),
        _ => database.unwrap_or_default().to_owned(),
    }
}

/// What a statement changes. `conn` must be the session that runs `sql`: a MySQL / MariaDB
/// definition with a `BEGIN … END` body is taken for one only once its server says where it
/// ends ([`confirmed_by`]), and how it reads the text depends on the session's
/// sql_mode ([`scope::Text::scope`]). SQLite: a plain INSERT into a table declared
/// `ON CONFLICT REPLACE` deletes the rows it collides with, so it counts as overwriting the
/// table.
pub async fn scope_of(kind: DbKind, conn: &dyn RelationalConnection, sql: &str) -> DbResult<Scope> {
    scope_checked(kind, conn, sql, &Control::default()).await
}

/// [`scope_of`] for one statement after another on the same session (a SQL file): MariaDB's
/// `control` is asked once.
pub async fn scope_checked(kind: DbKind, conn: &dyn RelationalConnection, sql: &str, control: &Control) -> DbResult<Scope> {
    let text = scope::read(kind, sql);
    let version = version_of(kind, conn).await;
    let confirmed = match text.to_confirm(version.as_deref()) {
        Some(whole) => confirmed_by(conn, whole, version.as_deref().is_some_and(|v| v.starts_with("MariaDB ")), control).await,
        None => false,
    };
    inserts_replacing(kind, conn, text.scope(version.as_deref(), confirmed)).await
}

/// MySQL / MariaDB: the server's version as the driver gives it (`MySQL 8.4.3`,
/// `MariaDB 10.11.6`), which says which executable comments it reads. Read when connecting:
/// nothing is asked.
async fn version_of(kind: DbKind, conn: &dyn RelationalConnection) -> Option<String> {
    if kind != DbKind::Mysql {
        return None;
    }
    conn.server_version().await.ok()
}

/// Whether MariaDB, on this session, refuses `SELECT 1; SELECT 1` as one statement: then its
/// preparing a text means the text is one. Asked the first time it is needed.
#[derive(Default)]
pub struct Control(tokio::sync::Mutex<Option<bool>>);

/// [`scope_of`] on a connection other than the session that runs `sql` (AI tools plan on one
/// of their own, whose sql_mode may differ from their write connection's): nothing is asked,
/// MySQL definitions with `BEGIN … END` bodies are read as 1.18.0 read them. The server is the
/// same one, so is its version (which executable comments it reads).
pub async fn scope_apart(kind: DbKind, conn: &dyn RelationalConnection, sql: &str) -> DbResult<Scope> {
    let version = version_of(kind, conn).await;
    inserts_replacing(kind, conn, scope::read(kind, sql).scope(version.as_deref(), false)).await
}

/// Whether the server says `sql` is one statement and nothing after it. It is prepared
/// (never run, nothing is made, an open transaction stays as it was), and the server prepares
/// only one statement: another after it is a syntax error (1064). MySQL can't prepare
/// CREATE PROCEDURE / FUNCTION / TRIGGER and says so (1295), which is the only answer that
/// counts there (one that prepares is another statement). MariaDB prepares them; it counts
/// when the same session refuses `SELECT 1; SELECT 1` (a proxy in between may not read the
/// text at all). Any other answer, a lost connection, a driver that can't prepare: not
/// confirmed. `sql` is a whole text whose head the server reads as written
/// ([`scope::Text::to_confirm`]). `maria`: the server is MariaDB.
async fn confirmed_by(conn: &dyn RelationalConnection, sql: &str, maria: bool, control: &Control) -> bool {
    let code = |r: &DbResult<Vec<crate::drivers::PreparedColumn>>| r.as_ref().err().and_then(|e| e.code.as_deref()).and_then(|c| c.split(' ').next()).map(str::to_owned);
    let r = conn.prepared_columns(sql).await;
    match (&r, code(&r).as_deref()) {
        (Err(_), Some("1295")) => true,
        (Ok(_), _) if maria => {
            let mut c = control.0.lock().await;
            if c.is_none() {
                let r = conn.prepared_columns("SELECT 1; SELECT 1").await;
                *c = Some(code(&r).as_deref() == Some("1064"));
            }
            *c == Some(true)
        }
        _ => false,
    }
}

/// SQLite: a plain INSERT into a table declared `ON CONFLICT REPLACE` overwrites it.
async fn inserts_replacing(kind: DbKind, conn: &dyn RelationalConnection, mut s: Scope) -> DbResult<Scope> {
    for (schema, name) in std::mem::take(&mut s.inserts) {
        let replacing = follow::sqlite_replacing(conn, kind, schema.as_deref().unwrap_or("main")).await?;
        if follow::named(&replacing, &name) {
            s.op = match s.op {
                None | Some(Op::Update) => Some(Op::Update),
                _ => Some(Op::Query),
            };
            s.targets.push(scope::Target { schema, name, effect: Effect::Data, inserted: false });
            s.replaces = true;
            s.rows = None;
            s.sets = None;
        }
    }
    Ok(s)
}

/// [`plan_statement`] (`counted`: [`plan_statement_counted`]) for a statement whose scope was
/// read already: the server isn't asked again.
#[allow(clippy::too_many_arguments)]
pub async fn plan_scoped(
    b: &Backups,
    cfg: &ConnectionConfig,
    conn: &dyn RelationalConnection,
    database: Option<&str>,
    s: Scope,
    bound: bool,
    limit_bytes: u64,
    counted: bool,
) -> DbResult<Plan> {
    if !b.policy.get(&cfg.id).before_change {
        return Ok(Plan::off());
    }
    Box::pin(plan_scope(cfg.kind, conn, database, s, bound, limit_bytes, counted)).await
}

/// Plans the backup for one SQL statement. `conn` reads the catalog (any connection to the
/// database). `bound`: the statement has placeholder values (rows mode can't reuse its WHERE).
pub async fn plan_statement(
    b: &Backups,
    cfg: &ConnectionConfig,
    conn: &dyn RelationalConnection,
    database: Option<&str>,
    sql: &str,
    bound: bool,
    limit_bytes: u64,
) -> DbResult<Plan> {
    if !b.policy.get(&cfg.id).before_change {
        return Ok(Plan::off());
    }
    let s = scope_of(cfg.kind, conn, sql).await?;
    Box::pin(plan_scope(cfg.kind, conn, database, s, bound, limit_bytes, false)).await
}

/// [`plan_statement`] for a confirmation: also counts the rows foreign keys delete or change
/// with the statement's own (within a time limit).
pub async fn plan_statement_counted(
    b: &Backups,
    cfg: &ConnectionConfig,
    conn: &dyn RelationalConnection,
    database: Option<&str>,
    sql: &str,
    bound: bool,
    limit_bytes: u64,
) -> DbResult<Plan> {
    if !b.policy.get(&cfg.id).before_change {
        return Ok(Plan::off());
    }
    let s = scope_of(cfg.kind, conn, sql).await?;
    Box::pin(plan_scope(cfg.kind, conn, database, s, bound, limit_bytes, true)).await
}

/// Plans the backup for known targets (designer, sidebar, imports, sync…).
pub async fn plan_targets(
    b: &Backups,
    cfg: &ConnectionConfig,
    conn: &dyn RelationalConnection,
    database: Option<&str>,
    op: Op,
    targets: Vec<scope::Target>,
    limit_bytes: u64,
) -> DbResult<Plan> {
    if !b.policy.get(&cfg.id).before_change {
        return Ok(Plan::off());
    }
    let s = Scope { op: Some(op), targets, ..Default::default() };
    Box::pin(plan_scope(cfg.kind, conn, database, s, true, limit_bytes, false)).await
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

pub async fn plan_scope(
    kind: DbKind,
    conn: &dyn RelationalConnection,
    database: Option<&str>,
    s: Scope,
    bound: bool,
    limit_bytes: u64,
    counted: bool,
) -> DbResult<Plan> {
    #[cfg(debug_assertions)]
    if super::old_lookups::comparing() {
        return Box::pin(super::old_lookups::scope_both_ways(kind, conn, database, s, bound, limit_bytes, counted)).await;
    }
    plan_scope_now(kind, conn, database, s, bound, limit_bytes, counted).await
}

pub(super) async fn plan_scope_now(
    kind: DbKind,
    conn: &dyn RelationalConnection,
    database: Option<&str>,
    mut s: Scope,
    bound: bool,
    limit_bytes: u64,
    counted: bool,
) -> DbResult<Plan> {
    let mut plan = Plan { enabled: true, op: s.op, limit_bytes, replaced: s.replaced.clone(), ..Default::default() };
    if s.harmless() && s.calls.is_empty() {
        return Ok(plan);
    }
    // Every catalog query of this plan goes through here: the ones known beforehand are sent
    // together (1.15.1). What they decide is the same as when they are asked one by one.
    let conn = &Ahead::new(conn);
    let mut db = default_db(kind, database);
    // MySQL: unqualified names mean the session's current database, which a `USE` run
    // earlier (a statement of the same file, an earlier run in the tab) may have changed. NULL
    // (none chosen): the connection's. Can't be read: the plan fails (the names would be looked
    // for in the wrong database, and a table not found there is taken for none).
    if kind == DbKind::Mysql {
        conn.ahead(vec![CURRENT_DB.to_owned(), NAME_CASE.to_owned()]).await;
        if let Some(cur) = query(conn, CURRENT_DB).await?.first().map(|x| get(x, 0)).filter(|d| !d.is_empty()) {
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
    // PostgreSQL `DROP DATABASE`: another database than this one, which a backup made here
    // can't reach. There (or when that can't be told): asked, saying so. Not there: nothing is
    // lost (a `pg_dump -C -c` file starts with `DROP DATABASE IF EXISTS`).
    for d in &s.dropped_databases {
        let there = query(conn, &format!("SELECT 1 FROM pg_database WHERE datname = {}", lit(kind, d))).await.map_or(true, |rows| !rows.is_empty());
        if there {
            return unknown(plan, Why::DropDatabase { name: d.clone() });
        }
    }
    // Resolve the names against the catalog.
    let mut resolved: Vec<(Tbl, bool)> = Vec::new(); // (table, structure only)
    let mut temp: Option<String> = None;
    let mut named: Vec<(Tbl, bool)> = Vec::new(); // (table, only inserted into)
    conn.ahead(s.targets.iter().filter_map(|t| resolve_sql(kind, &db, t.schema.as_deref(), &t.name)).collect()).await;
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
            Resolved::Versioned(table) => return unknown(plan, Why::Versioned { table }),
            Resolved::Sequence(name) => return unknown(plan, Why::Sequence { name }),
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
        // MariaDB: what the database holds besides its tables that no backup can hold yet. Can't
        // be read: the plan fails, as when its tables can't be listed.
        for mut n in capture::not_backed_up(conn, kind, sc).await? {
            if !sc.eq_ignore_ascii_case(&db) {
                n.names = n.names.iter().map(|name| format!("{sc}.{name}")).collect();
            }
            match plan.not_backed_up.iter_mut().find(|m| m.what == n.what) {
                Some(m) => m.names.extend(n.names),
                None => plan.not_backed_up.push(n),
            }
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
        if let Some(why) = dropped_elsewhere(conn, &db, &s, &mut resolved).await? {
            return unknown(plan, why);
        }
    }
    if resolved.is_empty() {
        return Ok(plan);
    }
    // The tables the statement names, before adding children / cascades.
    let named_data = resolved.iter().filter(|(_, so)| !so).count();
    ahead_of_tables(conn, kind, &resolved, !bound && !s.replaces && named_data == 1, s.rows.as_ref()).await;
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
                    _ => return unknown(plan, Why::ForeignPartition { table: member.display() }),
                }
            }
        }
    }
    // Foreign keys that act on other tables when rows of these go.
    let data_targets: Vec<Tbl> = resolved.iter().filter(|(_, so)| !so).map(|(t, _)| t.clone()).collect();
    if data_targets.len() > 1 {
        conn.ahead(data_targets.iter().filter_map(|t| writes_sql(kind, t)).collect()).await;
    }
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
            match follow::build(conn, kind, &starts, &replacing).await {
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
    conn.ahead(resolved.iter().filter(|(_, so)| !so).filter_map(|(t, _)| writes_sql(kind, t)).collect()).await;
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
                if let Ok(rec) = capture::table_rec(conn, kind, t).await {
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
                unread = job.load_recs(conn, kind).await.err();
                rows_ok = unread.is_none() && job.keyed();
            }
            if rows_ok {
                new_keys(kind, &mut job, s.sets.as_deref());
            }
        } else {
            capture::ahead(conn, kind, &data_targets).await;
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

/// MySQL: the session's database, and whether names differ by case.
const CURRENT_DB: &str = "SELECT DATABASE()";
const NAME_CASE: &str = "SELECT @@lower_case_table_names";

/// What [`plan_scope`] asks about the tables a statement names whatever comes out, in one round
/// trip. `rows_likely`: and with `sel`, what backing up only the rows needs. That part is left
/// for later inside the user's own transaction: should one of those queries fail there, it must
/// be one the plan needs (PostgreSQL: the failure ends the transaction).
async fn ahead_of_tables(conn: &Ahead<'_>, kind: DbKind, resolved: &[(Tbl, bool)], rows_likely: bool, sel: Option<&RowSel>) {
    if !conn.one_trip() {
        return;
    }
    let data: Vec<&Tbl> = resolved.iter().filter(|(_, so)| !so).map(|(t, _)| t).collect();
    let mut sqls = Vec::new();
    for t in &data {
        if kind == DbKind::Postgres {
            sqls.push(follow::family_sql(t));
        }
        sqls.extend(follow::edges_sql(kind, t));
        sqls.extend(writes_sql(kind, t));
    }
    if let ([t], true, Some(sel), TxStatus::Idle) = (data.as_slice(), rows_likely, sel, conn.tx_status()) {
        sqls.extend(capture::own_sql(kind, t));
        // Last: it has text of the user's in it.
        sqls.extend(explain_sql(kind, t, sel));
    }
    conn.ahead(sqls).await;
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

/// Counts the rows foreign keys delete / change, without locking any, within `size::TIMEOUT`.
/// `None`: took too long, too many, or couldn't be read (the backup itself reads them again
/// and stops if it can't). PostgreSQL: in a transaction or savepoint of its own with a
/// statement timeout, so neither a timeout nor an error ends the user's transaction.
pub(super) async fn count_reached(kind: DbKind, conn: &dyn RelationalConnection, job: &Job) -> Option<Vec<(Tbl, (u64, u64))>> {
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
    if !matches!(kind, DbKind::Postgres | DbKind::Mysql | DbKind::Sqlite) || conn.tx_status() != TxStatus::Idle {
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

fn rows_from(kind: DbKind, t: &Tbl, sel: &RowSel) -> String {
    let alias = sel.alias.as_ref().map(|a| format!(" AS {}", quote(kind, a))).unwrap_or_default();
    format!("{}{alias} WHERE ({})", t.qualified(kind), sel.where_sql)
}

fn explain_sql(kind: DbKind, t: &Tbl, sel: &RowSel) -> Option<String> {
    let from = rows_from(kind, t, sel);
    match kind {
        DbKind::Postgres => Some(format!("EXPLAIN (FORMAT JSON) SELECT 1 FROM {from}")),
        DbKind::Mysql => Some(format!("EXPLAIN SELECT 1 FROM {from}")),
        _ => None,
    }
}

/// How many rows a WHERE selects: the planner's estimate (PostgreSQL, MySQL) or a count that
/// stops after what the limit allows and after 1.5 s (SQLite). `None`: can't tell.
async fn estimate_rows(kind: DbKind, conn: &dyn RelationalConnection, t: &Tbl, sel: &RowSel, avg: Option<u64>, limit: u64) -> Option<u64> {
    let from = rows_from(kind, t, sel);
    match kind {
        DbKind::Postgres => {
            let r = query(conn, &explain_sql(kind, t, sel)?).await.ok()?;
            let text = r.first().map(|x| get(x, 0))?;
            let v: serde_json::Value = serde_json::from_str(&text).ok()?;
            v.get(0)?.get("Plan")?.get("Plan Rows")?.as_f64().map(|f| f.max(0.0) as u64)
        }
        DbKind::Mysql => {
            let r = query(conn, &explain_sql(kind, t, sel)?).await.ok()?;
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

/// PostgreSQL: the tables a statement drops, or takes columns, defaults, constraints or
/// indexes from, without naming them: the partitions held by the schemas dropped (rows and
/// all, like `DROP TABLE` of each), and with CASCADE whatever depends on what goes (see
/// [`walk`]). Added to `resolved`; `Some`: what goes can't be told, asked.
pub(super) async fn dropped_elsewhere(conn: &dyn RelationalConnection, db: &str, s: &Scope, resolved: &mut Vec<(Tbl, bool)>) -> DbResult<Option<Why>> {
    let kind = DbKind::Postgres;
    let tbl = |r: &[Option<String>]| Tbl { database: db.to_owned(), schema: Some(get(r, 0)), name: get(r, 1) };
    if !s.dropped_schemas.is_empty() {
        let names = s.dropped_schemas.iter().map(|n| lit(kind, n)).collect::<Vec<_>>().join(", ");
        // A partition of a table elsewhere (the tables listed above leave partitions out: a
        // parent here brings its own).
        let parts = format!(
            "SELECT n.nspname, c.relname FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
             WHERE n.nspname IN ({names}) AND c.relispartition AND c.relkind IN ('r', 'p') ORDER BY 1, 2"
        );
        for r in query(conn, &parts).await? {
            push_target(resolved, tbl(&r), false);
        }
        if s.schemas_cascade {
            // The schemas' own tables are listed already: only what other schemas lose counts.
            let start = format!("SELECT 'pg_namespace'::regclass::oid, oid FROM pg_namespace WHERE nspname IN ({names})");
            match walk(conn, db, &[start], &s.dropped_schemas).await {
                Some(list) => {
                    for (t, rows_lost) in list {
                        push_target(resolved, t, !rows_lost);
                    }
                }
                None => return Ok(Some(Why::Dependents { what: "schema".into() })),
            }
        }
    }
    if !s.dropped_objects.is_empty() {
        match dependents(conn, db, &s.dropped_objects).await {
            // Backed up with their rows whatever they lose, as before.
            Some(list) => {
                for (t, _) in list {
                    push_target(resolved, t, false);
                }
            }
            None => {
                let what = match s.dropped_objects.first().map(|d| d.what.as_str()) {
                    Some("ACCESS") => "access method".to_owned(),
                    w => w.unwrap_or_default().to_ascii_lowercase(),
                };
                return Ok(Some(Why::Dependents { what }));
            }
        }
    }
    Ok(None)
}

/// The tables depending on objects dropped with CASCADE (see [`walk`]), and the tables of
/// extensions dropped without it. `None`: an object couldn't be looked up, or too much to
/// follow. An extension or access method that isn't there drops nothing (their names aren't
/// read through the search path: not found is not there).
async fn dependents(conn: &dyn RelationalConnection, db: &str, objs: &[scope::Dropped]) -> Option<Vec<(Tbl, bool)>> {
    let kind = DbKind::Postgres;
    let mut out: Vec<(Tbl, bool)> = Vec::new();
    // Without CASCADE the server refuses while anything else depends on the extension: only
    // its members go.
    let members: Vec<String> = objs.iter().filter(|o| o.members_only).map(|o| lit(kind, &o.name)).collect();
    if !members.is_empty() {
        let sql = format!(
            "SELECT n.nspname, c.relname FROM pg_extension x \
             JOIN pg_depend d ON d.refclassid = 'pg_extension'::regclass AND d.refobjid = x.oid AND d.deptype = 'e' AND d.classid = 'pg_class'::regclass \
             JOIN pg_class c ON c.oid = d.objid JOIN pg_namespace n ON n.oid = c.relnamespace \
             WHERE x.extname IN ({}) AND c.relkind IN ('r', 'p') ORDER BY 1, 2",
            members.join(", ")
        );
        let rows = tokio::time::timeout(size::TIMEOUT, query(conn, &sql)).await.ok()?.ok()?;
        out.extend(rows.iter().map(|r| (Tbl { database: db.to_owned(), schema: Some(get(r, 0)), name: get(r, 1) }, true)));
    }
    let mut starts: Vec<String> = Vec::new();
    let mut must_find = Vec::new();
    for o in objs.iter().filter(|o| !o.members_only) {
        let qual = match &o.schema {
            Some(sc) => format!("{}.{}", quote(kind, sc), quote(kind, &o.name)),
            None => quote(kind, &o.name),
        };
        let start = match o.what.as_str() {
            "TYPE" | "DOMAIN" => format!("SELECT 'pg_type'::regclass::oid, to_regtype({})::oid", lit(kind, &qual)),
            "COLLATION" => format!(
                "SELECT 'pg_collation'::regclass::oid, c.oid FROM pg_collation c JOIN pg_namespace n ON n.oid = c.collnamespace \
                 WHERE c.collname = {}{}",
                lit(kind, &o.name),
                o.schema.as_ref().map(|sc| format!(" AND n.nspname = {}", lit(kind, sc))).unwrap_or_default()
            ),
            "EXTENSION" => format!("SELECT 'pg_extension'::regclass::oid, oid FROM pg_extension WHERE extname = {}", lit(kind, &o.name)),
            "ACCESS" => format!("SELECT 'pg_am'::regclass::oid, oid FROM pg_am WHERE amname = {}", lit(kind, &o.name)),
            // A table missing was told before (not found, or IF EXISTS).
            "TABLE" => format!("SELECT 'pg_class'::regclass::oid, to_regclass({})::oid", lit(kind, &qual)),
            "FUNCTION" | "PROCEDURE" | "ROUTINE" | "AGGREGATE" => match &o.args {
                Some(args) => format!("SELECT 'pg_proc'::regclass::oid, to_regprocedure({})::oid", lit(kind, &format!("{qual}{args}"))),
                None => format!(
                    "SELECT 'pg_proc'::regclass::oid, p.oid FROM pg_proc p JOIN pg_namespace n ON n.oid = p.pronamespace \
                     WHERE p.proname = {}{}",
                    lit(kind, &o.name),
                    o.schema.as_ref().map(|sc| format!(" AND n.nspname = {}", lit(kind, sc))).unwrap_or_default()
                ),
            },
            _ => return None,
        };
        if !matches!(o.what.as_str(), "EXTENSION" | "ACCESS" | "TABLE") {
            must_find.push(start.clone());
        }
        starts.push(start);
    }
    // An object not found as we read the name (search path, overloads): can't tell what the
    // server would drop.
    if !must_find.is_empty() {
        let found = format!(
            "SELECT count(*) FROM ({}) x",
            must_find.iter().enumerate().map(|(i, st)| format!("SELECT DISTINCT {i} FROM ({st}) s(c, o) WHERE o IS NOT NULL")).collect::<Vec<_>>().join(" UNION ALL ")
        );
        let n = query(conn, &found).await.ok()?.first().map(|r| get(r, 0)).and_then(|v| v.parse::<usize>().ok())?;
        if n < must_find.len() {
            return None;
        }
    }
    if !starts.is_empty() {
        out.extend(walk(conn, db, &starts, &[]).await?);
    }
    Some(out)
}

/// Walks the dependency graph from `starts` (queries giving `(classid, objid)`): whatever
/// depends on what goes, goes too (CASCADE). The tables of other schemas than `skip` that
/// lose something, with whether rows go (`true`: the table, or one of its columns, goes) or
/// only a default, constraint, index, trigger, policy or rule (`false`). `None`: more than
/// 1,000 such tables, the walk took too long, or failed.
///
/// From everything but tables, views and other relations the walk goes on to what depends on
/// it (types, functions, extensions, access methods, operators, languages, text search
/// configurations…). From a relation dropped whole it goes on to its row type and to what
/// isn't a relation (defaults, constraints, triggers, rules); from a column dropped, to what
/// isn't a relation and depends on that column, and to the relation's row type, which then
/// only loses a field (`changed`): from a type changed so, the walk goes on to the columns of
/// that type (they lose the field's values: rows go) and to the types built on it (arrays,
/// domains), and from such a column to its relation's row type again, however deep the
/// composite types nest; nothing else that uses a changed type goes. Relations under a
/// relation (partitions, inheritance children) are found with the tables backed up. An object
/// that is part of another (a view's rule, a generated column's expression, a member of an
/// extension, say one of its types moved to another schema) takes the other with it: the whole
/// extension then. A composite type's class depends on its type in the catalog, and a table's type
/// on the table, so the row type is added as an edge of its own. A trigger the server made
/// itself (the checks of a foreign key, on the table it points at) isn't counted: the table
/// holding the foreign key loses the constraint and is found by it. No depth limit: `UNION`
/// drops what was reached already, so a cycle ends too.
pub(super) async fn walk(conn: &dyn RelationalConnection, db: &str, starts: &[String], skip: &[String]) -> Option<Vec<(Tbl, bool)>> {
    let sql = walk_sql(starts, skip);
    let rows = tokio::time::timeout(size::TIMEOUT * 2, query(conn, &sql)).await.ok()?.ok()?;
    if rows.len() > 1000 {
        return None;
    }
    Some(rows.iter().map(|r| (Tbl { database: db.to_owned(), schema: Some(get(r, 0)), name: get(r, 1) }, get(r, 2) == "t")).collect())
}

/// The query [`walk`] sends. Each step looks up only the edges of the objects reached in the
/// step before, through the indexes of `pg_depend` (by the object depended on, and by the
/// dependent object) and the key of `pg_class`, so a long chain costs little however big the
/// catalog is: the same edges joined with the whole of `pg_depend` at every step took seconds
/// on a database of a few thousand tables nested a few hundred deep. Public for the test that
/// compares it with that first form (`backup::old_walk`, debug builds only).
pub fn walk_sql(starts: &[String], skip: &[String]) -> String {
    let kind = DbKind::Postgres;
    let skip = if skip.is_empty() { String::new() } else { format!(" AND n.nspname NOT IN ({})", skip.iter().map(|n| lit(kind, n)).collect::<Vec<_>>().join(", ")) };
    format!(
        "WITH RECURSIVE s(classid, objid) AS ({}), \
         d(classid, objid, subid, changed) AS (SELECT classid, objid, 0, false FROM s WHERE objid IS NOT NULL UNION \
           SELECT e.classid, e.objid, e.subid, \
             d.changed OR d.classid = 'pg_class'::regclass AND d.subid <> 0 AND e.classid = 'pg_type'::regclass \
           FROM d CROSS JOIN LATERAL ( \
             SELECT p.refobjsubid AS refsubid, p.classid, p.objid, p.objsubid AS subid FROM pg_depend p \
               WHERE p.refclassid = d.classid AND p.refobjid = d.objid AND p.deptype IN ('n', 'a', 'e', 'i', 'x') \
             UNION ALL SELECT p.objsubid, p.refclassid, p.refobjid, p.refobjsubid FROM pg_depend p \
               WHERE p.classid = d.classid AND p.objid = d.objid \
                 AND (p.deptype = 'e' OR p.deptype = 'i' AND NOT (p.classid = 'pg_type'::regclass AND p.refclassid = 'pg_class'::regclass)) \
             UNION ALL SELECT 0, 'pg_type'::regclass, c.reltype, 0 FROM pg_class c \
               WHERE d.classid = 'pg_class'::regclass AND c.oid = d.objid AND c.reltype <> 0) e \
           WHERE NOT d.changed AND (d.classid <> 'pg_class'::regclass \
               OR e.classid <> 'pg_class'::regclass AND (d.subid = 0 OR e.refsubid = d.subid \
                 OR e.classid = 'pg_type'::regclass AND e.refsubid = 0)) \
             OR d.changed AND (d.classid = 'pg_type'::regclass \
                 AND (e.classid = 'pg_type'::regclass OR e.classid = 'pg_class'::regclass AND e.subid <> 0) \
               OR d.classid = 'pg_class'::regclass AND e.classid = 'pg_type'::regclass AND e.refsubid = 0)), \
         r(rel, rows_lost) AS ( \
           SELECT objid, true FROM d WHERE classid = 'pg_class'::regclass \
           UNION SELECT a.adrelid, false FROM d JOIN pg_attrdef a ON d.classid = 'pg_attrdef'::regclass AND a.oid = d.objid \
           UNION SELECT k.conrelid, false FROM d JOIN pg_constraint k ON d.classid = 'pg_constraint'::regclass AND k.oid = d.objid \
           UNION SELECT i.indrelid, false FROM d JOIN pg_index i ON d.classid = 'pg_class'::regclass AND i.indexrelid = d.objid \
           UNION SELECT t.tgrelid, false FROM d JOIN pg_trigger t ON d.classid = 'pg_trigger'::regclass AND t.oid = d.objid AND NOT t.tgisinternal \
           UNION SELECT p.polrelid, false FROM d JOIN pg_policy p ON d.classid = 'pg_policy'::regclass AND p.oid = d.objid \
           UNION SELECT w.ev_class, false FROM d JOIN pg_rewrite w ON d.classid = 'pg_rewrite'::regclass AND w.oid = d.objid) \
         SELECT n.nspname, c.relname, bool_or(r.rows_lost) FROM r JOIN pg_class c ON c.oid = r.rel \
         JOIN pg_namespace n ON n.oid = c.relnamespace WHERE c.relkind IN ('r', 'p') \
         AND n.nspname NOT IN ('pg_catalog', 'information_schema'){skip} GROUP BY 1, 2 ORDER BY 1, 2 LIMIT 1001",
        starts.join(" UNION ALL ")
    )
}

fn push_target(v: &mut Vec<(Tbl, bool)>, t: Tbl, structure_only: bool) {
    if let Some(e) = v.iter_mut().find(|(x, _)| x == &t) {
        e.1 = e.1 && structure_only;
    } else {
        v.push((t, structure_only));
    }
}

enum Resolved {
    Table(Tbl),
    /// A temporary table of this session.
    Temp(String),
    View(String),
    /// MariaDB: a system-versioned table (`TABLE_TYPE` `SYSTEM VERSIONED`).
    Versioned(String),
    /// MariaDB: a sequence (`TABLE_TYPE` `SEQUENCE`).
    Sequence(String),
    Missing,
    /// More than one table matches (names that differ only in case).
    Ambiguous,
}

/// The catalog query of [`resolve`] (SQLite has two, local ones).
fn resolve_sql(kind: DbKind, db: &str, schema: Option<&str>, name: &str) -> Option<String> {
    Some(match kind {
        DbKind::Postgres => {
            let reg = match schema {
                Some(sc) => table_name(kind, Some(sc), name),
                None => quote(kind, name),
            };
            format!(
                    "SELECT n.nspname, c.relname, c.relkind, c.relpersistence FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
                     WHERE c.oid = to_regclass({})",
                    lit(kind, &reg)
                )
        }
        DbKind::Mysql => {
            let d = schema.unwrap_or(db);
            format!(
                    "SELECT TABLE_SCHEMA, TABLE_NAME, TABLE_TYPE FROM information_schema.TABLES WHERE LOWER(TABLE_SCHEMA) = LOWER({}) AND LOWER(TABLE_NAME) = LOWER({})",
                    lit(kind, d),
                    lit(kind, name)
                )
        }
        _ => return None,
    })
}

/// Finds the table a name means, as the server reads it. PostgreSQL names come folded from
/// `scope` (unquoted → lower case), so they are matched exactly. MySQL follows
/// `lower_case_table_names` (0: exact; else case-insensitive). SQLite names never differ only
/// in case.
async fn resolve(kind: DbKind, conn: &dyn RelationalConnection, db: &str, schema: Option<&str>, name: &str) -> DbResult<Resolved> {
    let sql = resolve_sql(kind, db, schema, name).unwrap_or_default();
    match kind {
        DbKind::Postgres => {
            let r = query(conn, &sql).await?;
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
            let lctn = query(conn, NAME_CASE).await.ok().and_then(|r| r.first().map(|x| get(x, 0)));
            let sensitive = lctn.as_deref() == Some("0");
            let r = query(conn, &sql).await?;
            let hits: Vec<_> = r
                .iter()
                .filter(|row| !sensitive || (get(row, 1) == name && get(row, 0) == d))
                .collect();
            Ok(match hits.as_slice() {
                // Not in the catalog but readable in this session: a temporary table. Not there
                // (no such table, no such database): missing; any other error is said.
                [] => match conn.execute(&format!("SELECT 1 FROM {} LIMIT 0", table_name(kind, Some(d), name)), 0).await {
                    Ok(_) => Resolved::Temp(name.to_owned()),
                    Err(e) if matches!(e.code.as_deref().and_then(|c| c.split(' ').next()), Some("1146" | "1049")) => Resolved::Missing,
                    Err(e) => return Err(e),
                },
                [row] if get(row, 2) == "BASE TABLE" => Resolved::Table(Tbl { database: get(row, 0), schema: None, name: get(row, 1) }),
                [row] if get(row, 2) == "SYSTEM VERSIONED" => Resolved::Versioned(get(row, 1)),
                [row] if get(row, 2) == "SEQUENCE" => Resolved::Sequence(get(row, 1)),
                [row] => Resolved::View(get(row, 1)),
                _ => Resolved::Ambiguous,
            })
        }
        DbKind::Sqlite => {
            // An error is said (another program holding the file longer than the driver waits:
            // taken for no such table, `DROP TABLE IF EXISTS` went without a backup once the
            // file was free). A temporary table comes first when the name has no schema (as
            // SQLite reads it).
            if schema.is_none() || schema.is_some_and(|s| s.eq_ignore_ascii_case("temp")) {
                let t = query(conn, &format!("SELECT name FROM temp.sqlite_master WHERE type = 'table' AND name = {} COLLATE NOCASE", lit(kind, name))).await?;
                if let Some(row) = t.first() {
                    return Ok(Resolved::Temp(get(row, 0)));
                }
            }
            let d = schema.unwrap_or(db);
            let sql = format!("SELECT type, name FROM {}.sqlite_master WHERE type IN ('table', 'view') AND name = {} COLLATE NOCASE", quote(kind, d), lit(kind, name));
            let r = match query(conn, &sql).await {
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

/// SQLite: whether a database of that name is attached to the connection (`None`: can't tell).
/// A table of one that isn't is missing: the statement says so itself.
pub async fn attached(conn: &dyn RelationalConnection, name: &str) -> Option<bool> {
    // seq, name, file
    let list = query(conn, "PRAGMA database_list").await.ok()?;
    Some(list.iter().any(|r| get(r, 1).eq_ignore_ascii_case(name)))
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

/// The query of [`writes_elsewhere`].
fn writes_sql(kind: DbKind, t: &Tbl) -> Option<String> {
    Some(match kind {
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
        _ => return None,
    })
}

/// (triggers, rules) on a table, which may write other tables. Can't check: say so (the
/// safe side).
async fn writes_elsewhere(kind: DbKind, conn: &dyn RelationalConnection, t: &Tbl) -> (bool, bool) {
    let Some(sql) = writes_sql(kind, t) else { return (false, false) };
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
    Ok(!capture::table_rec(conn, kind, t).await?.key.is_empty())
}

/// What a backup was for (the list's wording), and where.
pub struct Ctx<'a> {
    pub cfg: &'a ConnectionConfig,
    pub database: Option<&'a str>,
    pub source: Source,
}

pub fn head(ctx: &Ctx<'_>, content: Content) -> Head {
    Head {
        format: super::format::FORMAT,
        kind: ctx.cfg.kind,
        origin: Origin::of(ctx.cfg, ctx.database),
        conn_id: ctx.cfg.id.clone(),
        conn_name: ctx.cfg.name.clone(),
        database: ctx.database.map(str::to_owned),
        schema: None,
        created_ms: crate::store::history::now_ms(),
        source: ctx.source.clone(),
        content,
        not_backed_up: Vec::new(),
    }
}

/// [`head`] for tables of a MySQL database other than the tab's (`USE other` earlier, or
/// `other.t`): the backup belongs to that database, so a restore goes back there.
/// Tables in several databases keep the tab's.
fn head_for<'t>(ctx: &Ctx<'_>, content: Content, dbs: impl IntoIterator<Item = &'t str>) -> Head {
    let mut h = head(ctx, content);
    if ctx.cfg.kind == DbKind::Mysql {
        let mut it = dbs.into_iter().filter(|d| !d.is_empty());
        if let Some(first) = it.next() {
            if it.all(|d| d == first) && ctx.database != Some(first) {
                h.database = Some(first.to_owned());
                h.origin = Origin::of(ctx.cfg, Some(first));
            }
        }
    }
    h
}

/// Backs up whole tables (structure only where marked) in one consistent read on `conn`, a
/// connection of its own. Returns the catalog entry once the file is verified.
pub async fn capture_tables(
    b: &Backups,
    ctx: &Ctx<'_>,
    conn: &dyn RelationalConnection,
    tables: &[(Tbl, bool)],
    cancel: &AtomicBool,
) -> DbResult<Entry> {
    capture_listed(b, ctx, conn, tables, &Listed::default(), cancel).await
}

/// What a PostgreSQL snapshot found out about its tables besides the list.
#[derive(Debug, Default)]
pub struct Listed {
    /// Partitioned: structure only, their rows are in the partitions.
    pub partitioned: Vec<Tbl>,
    /// Row level security hides rows of these from the account: structure only.
    pub hidden: Vec<Tbl>,
    /// Some partition or child table is a foreign table, whose rows aren't saved.
    pub foreign: bool,
    /// MariaDB: the database's system-versioned tables and sequences, which aren't backed up
    /// yet: the backup's head says so.
    pub not_backed_up: Vec<super::format::NotBackedUp>,
}

/// [`capture_tables`] with what is known about them.
pub async fn capture_listed(
    b: &Backups,
    ctx: &Ctx<'_>,
    conn: &dyn RelationalConnection,
    tables: &[(Tbl, bool)],
    known: &Listed,
    cancel: &AtomicBool,
) -> DbResult<Entry> {
    let kind = ctx.cfg.kind;
    let content = if tables.iter().all(|(_, so)| *so) {
        Content::Structure
    } else if known.foreign || tables.iter().any(|(t, so)| *so && !known.partitioned.contains(t)) {
        Content::Mixed
    } else {
        Content::Full
    };
    let mut h = head_for(ctx, content, tables.iter().map(|(t, _)| t.database.as_str()));
    h.not_backed_up = known.not_backed_up.clone();
    let mut p = b.store.begin(&ctx.cfg.id)?;
    p.w()?.head(&h)?;
    begin_read(kind, conn).await?;
    let r = async {
        for (t, so) in tables {
            let mut rec = capture::table_rec(conn, kind, t).await?;
            #[cfg(debug_assertions)]
            super::old_lookups::check_rec(conn, kind, t, &rec).await;
            rec.structure_only = *so;
            if known.hidden.contains(t) {
                let left = super::format::LeftOut { why: "rowSecurity".into(), tables: vec![t.display()] };
                rec.relation.get_or_insert_default().left_out.push(left);
            }
            p.w()?.table(&rec, &t.database)?;
            if !so {
                let sql = capture::select_sql(kind, t, &rec, None, false);
                capture::write_rows(conn, &sql, p.w()?, cancel).await?;
            }
        }
        Ok::<(), DbError>(())
    }
    .await;
    if r.is_err() {
        p.discard();
    }
    end_read(kind, conn).await;
    r?;
    b.store.commit(p, &h, &ctx.cfg.name)
}

/// [`capture_tables`] inside the caller's open transaction on `conn` (a grid save whose rows
/// can't be followed one by one): what the change itself will see, uncommitted changes of the
/// same transaction included.
pub async fn capture_tables_in_tx(b: &Backups, ctx: &Ctx<'_>, conn: &dyn RelationalConnection, tables: &[(Tbl, bool)], cancel: &AtomicBool) -> DbResult<Entry> {
    let kind = ctx.cfg.kind;
    let h = head_for(ctx, Content::Full, tables.iter().map(|(t, _)| t.database.as_str()));
    let mut p = b.store.begin(&ctx.cfg.id)?;
    p.w()?.head(&h)?;
    let tz = match mysql_utc(kind, conn).await {
        Ok(tz) => tz,
        Err(e) => {
            p.discard();
            return Err(e);
        }
    };
    let r = async {
        if kind == DbKind::Postgres {
            // Nobody changes them between this read and the save.
            let names: Vec<String> = tables.iter().map(|(t, _)| t.qualified(kind)).collect();
            conn.execute(&format!("LOCK TABLE {} IN SHARE ROW EXCLUSIVE MODE", names.join(", ")), 0).await?;
        }
        for (t, so) in tables {
            let mut rec = capture::table_rec(conn, kind, t).await?;
            #[cfg(debug_assertions)]
            super::old_lookups::check_rec(conn, kind, t, &rec).await;
            rec.structure_only = *so;
            p.w()?.table(&rec, &t.database)?;
            if !so {
                let sql = capture::select_sql(kind, t, &rec, None, kind == DbKind::Mysql);
                capture::write_rows(conn, &sql, p.w()?, cancel).await?;
            }
        }
        Ok::<(), DbError>(())
    }
    .await;
    if r.is_err() {
        p.discard();
    }
    mysql_zone_back(kind, conn, tz).await;
    r?;
    b.store.commit(p, &h, &ctx.cfg.name)
}

/// A grid save: rows picked by their key values in one table, and what the save does to them.
#[derive(Debug, Clone)]
pub struct GridRows {
    pub t: Tbl,
    pub key: Vec<String>,
    pub rows: Vec<GridRow>,
    /// How many rows the save changes or deletes (`rows` leaves out the ones whose key can't be
    /// read back).
    pub wanted: usize,
    /// The save also adds rows.
    pub inserts: bool,
    /// MySQL: a key column is a TIMESTAMP (its values mean the session's time zone).
    pub zoned: bool,
}

#[derive(Debug, Clone)]
pub struct GridRow {
    pub key: Vec<crate::transfer::value::XValue>,
    pub hit: Hit,
    /// The key after the save, when it changes (an update of a key column).
    pub new_key: Option<Vec<crate::transfer::value::XValue>>,
}

/// Plans the backup of a grid save: the rows themselves, and through foreign keys whatever
/// goes or changes with them. Without a foreign key that acts: only the rows, no row read. When
/// they can't be followed row by row (a table without a key), the tables whole, within the
/// limit, or the user decides.
pub async fn plan_grid(kind: DbKind, conn: &dyn RelationalConnection, g: &GridRows, limit_bytes: u64, counted: bool) -> DbResult<Plan> {
    #[cfg(debug_assertions)]
    if super::old_lookups::comparing() {
        return Box::pin(super::old_lookups::grid_both_ways(kind, conn, g, limit_bytes, counted)).await;
    }
    plan_grid_now(kind, conn, g, limit_bytes, counted).await
}

pub(super) async fn plan_grid_now(kind: DbKind, conn: &dyn RelationalConnection, g: &GridRows, limit_bytes: u64, counted: bool) -> DbResult<Plan> {
    use super::format::{KeyVal, Moved};
    use crate::transfer::value::XValue;
    let conn = &Ahead::new(conn);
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
    job.graph = match follow::build(conn, kind, &start, &replacing).await {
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
    let rows_ok = !split && !collides && job.load_recs(conn, kind).await.is_ok() && job.keyed();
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

/// [`capture_tables`] onto an earlier backup of the same run: a new file with `prev`'s tables
/// (copied as they were) and then `tables`, read now. Used by "Run SQL File", so one run makes
/// one backup. The caller deletes `prev` once this one is there.
pub async fn capture_tables_onto(
    b: &Backups,
    ctx: &Ctx<'_>,
    conn: &dyn RelationalConnection,
    prev: Option<&Entry>,
    tables: &[(Tbl, bool)],
    cancel: &AtomicBool,
) -> DbResult<Entry> {
    let kind = ctx.cfg.kind;
    let mut structure: Vec<bool> = tables.iter().map(|(_, so)| *so).collect();
    if let Some(p) = prev {
        structure.extend(p.tables.iter().map(|t| t.structure_only));
    }
    let content = if structure.iter().all(|so| *so) {
        Content::Structure
    } else if structure.iter().any(|so| *so) {
        Content::Mixed
    } else {
        Content::Full
    };
    let prev_db = prev.map(|p| p.database.clone().unwrap_or_default());
    let mut h = head_for(ctx, content, tables.iter().map(|(t, _)| t.database.as_str()).chain(prev_db.as_deref()));
    if let Some(p) = prev {
        // The run's first backup time: when the file started changing things.
        h.created_ms = p.created_ms;
    }
    let mut p = b.store.begin(&ctx.cfg.id)?;
    p.w()?.head(&h)?;
    let copied = async {
        let Some(prev) = prev else { return Ok(()) };
        let mut r = b.store.open(prev)?;
        while let Some(rec) = r.next()? {
            if cancel.load(std::sync::atomic::Ordering::Relaxed) {
                return Err(DbError::query(trs!(BACKUP_CANCELLED)).with_code("BACKUP_CANCELLED"));
            }
            match rec {
                Rec::Table(t) => p.w()?.table(&t, prev.database.as_deref().unwrap_or_default())?,
                Rec::Rows(rows) => p.w()?.rows(&rows)?,
                _ => {}
            }
        }
        Ok::<(), DbError>(())
    }
    .await;
    if let Err(e) = copied {
        p.discard();
        return Err(e);
    }
    begin_read(kind, conn).await?;
    let r = async {
        for (t, so) in tables {
            let mut rec = capture::table_rec(conn, kind, t).await?;
            #[cfg(debug_assertions)]
            super::old_lookups::check_rec(conn, kind, t, &rec).await;
            rec.structure_only = *so;
            p.w()?.table(&rec, &t.database)?;
            if !so {
                let sql = capture::select_sql(kind, t, &rec, None, false);
                capture::write_rows(conn, &sql, p.w()?, cancel).await?;
            }
        }
        Ok::<(), DbError>(())
    }
    .await;
    if r.is_err() {
        p.discard();
    }
    end_read(kind, conn).await;
    r?;
    b.store.commit(p, &h, &ctx.cfg.name)
}

/// "Run SQL File", rows chosen for tables over the limit: one statement's
/// rows backup (`part`) merged into the run's backup (`prev`), so the run stays one entry and
/// restoring it gives each table as it was before the file. Per table the earliest copy of a
/// row wins: a row already in `prev` (or a table `prev` has whole) keeps that copy, rows not
/// seen before are added. That is restoring every part newest to oldest, in one go.
///
/// `Ok(None)`: not mergeable (a table's columns changed between the parts, no key to tell
/// rows apart, another database); the caller keeps the part as an entry of its own.
pub async fn merge_rows_onto(b: &Backups, ctx: &Ctx<'_>, prev: Option<&Entry>, part: &Entry, cancel: &AtomicBool) -> DbResult<Option<Entry>> {
    use std::collections::{HashMap, HashSet};
    let same_db = |e: &Entry| e.database.clone().unwrap_or_default() == part.database.clone().unwrap_or_default();
    if prev.is_some_and(|p| !same_db(p)) {
        return Ok(None);
    }
    let both = |a: Option<Vec<String>>, b: &Option<Vec<String>>| {
        a.zip(b.as_ref()).map(|(mut a, b)| {
            a.extend(b.iter().filter(|c| !follow::named(&a, c)).cloned().collect::<Vec<_>>());
            a
        })
    };
    // The part's tables (structure only; its rows are read again while merging).
    let mut part_recs: Vec<super::format::TableRec> = Vec::new();
    let mut part_keys: Vec<HashSet<u128>> = Vec::new();
    {
        let mut r = b.store.open(part)?;
        let mut at: Vec<usize> = Vec::new();
        while let Some(rec) = r.next()? {
            match rec {
                Rec::Table(t) => {
                    at = t.key.iter().filter_map(|k| t.columns.iter().position(|c| &c.name == k)).collect();
                    part_recs.push(*t);
                    part_keys.push(HashSet::new());
                }
                Rec::Rows(rows) => {
                    if let Some(keys) = part_keys.last_mut() {
                        keys.extend(rows.iter().map(|row| super::restore::hash_values(at.iter().filter_map(|i| row.get(*i)))));
                    }
                }
                _ => {}
            }
        }
    }
    let ident = |t: &super::format::TableRec| (t.schema.clone(), t.name.clone());
    // Check first, so nothing is written for a part that can't be merged.
    let mut prev_recs: Vec<super::format::TableRec> = Vec::new();
    if let Some(p) = prev {
        let mut r = b.store.open(p)?;
        while let Some(rec) = r.next()? {
            if let Rec::Table(t) = rec {
                prev_recs.push(*t);
            }
        }
    }
    let names = |t: &super::format::TableRec| t.columns.iter().map(|c| c.name.clone()).collect::<Vec<_>>();
    for t in &part_recs {
        if t.key.is_empty() {
            return Ok(None);
        }
        if let Some(old) = prev_recs.iter().find(|o| ident(o) == ident(t)) {
            if old.partial.is_some() && (names(old) != names(t) || old.key != t.key) {
                return Ok(None);
            }
        }
    }
    let all_partial = prev_recs.iter().all(|t| t.partial.is_some()) && part_recs.iter().all(|t| t.partial.is_some());
    let content = match prev {
        _ if all_partial => Content::Rows,
        Some(p) => p.content,
        None => Content::Rows,
    };
    let mut h = head_for(ctx, content, std::iter::once(part.database.as_deref().unwrap_or_default()));
    h.created_ms = prev.map_or(part.created_ms, |p| p.created_ms.min(part.created_ms));
    let mut out = b.store.begin(&ctx.cfg.id)?;
    let r = async {
        out.w()?.head(&h)?;
        let cancelled = || cancel.load(std::sync::atomic::Ordering::Relaxed);
        // The part's rows of one table, those whose key isn't in `seen`.
        let add_part_rows = |out: &mut super::store::Pending, t: &super::format::TableRec, seen: &HashSet<u128>| -> DbResult<()> {
            let key_idx: Vec<usize> = t.key.iter().filter_map(|k| t.columns.iter().position(|c| &c.name == k)).collect();
            let mut r = b.store.open(part)?;
            let mut inside = false;
            while let Some(rec) = r.next()? {
                match rec {
                    Rec::Table(x) => inside = ident(&x) == ident(t),
                    Rec::Rows(rows) if inside => {
                        let fresh: Vec<Vec<crate::value::RawValue>> =
                            rows.into_iter().filter(|row| !seen.contains(&super::restore::hash_values(key_idx.iter().filter_map(|i| row.get(*i))))).collect();
                        if !fresh.is_empty() {
                            out.w()?.rows(&fresh)?;
                        }
                    }
                    _ => {}
                }
            }
            Ok(())
        };
        if let Some(p) = prev {
            let mut r = b.store.open(p)?;
            // The table being copied, and the keys of its rows when the part adds to it.
            let mut cur: Option<(super::format::TableRec, Vec<usize>, HashSet<u128>)> = None;
            let finish = |out: &mut super::store::Pending, cur: Option<(super::format::TableRec, Vec<usize>, HashSet<u128>)>| -> DbResult<()> {
                if let Some((t, _, seen)) = cur {
                    if let Some(pt) = part_recs.iter().find(|x| ident(x) == ident(&t)) {
                        add_part_rows(out, pt, &seen)?;
                    }
                }
                Ok(())
            };
            while let Some(rec) = r.next()? {
                if cancelled() {
                    return Err(DbError::query(trs!(BACKUP_CANCELLED)).with_code("BACKUP_CANCELLED"));
                }
                match rec {
                    Rec::Table(t) => {
                        finish(&mut out, cur.take())?;
                        let mut t = *t;
                        let adds = t.partial.is_some() && part_recs.iter().any(|x| ident(x) == ident(&t));
                        let mut seen: HashSet<u128> = HashSet::new();
                        if adds {
                            if let Some((pt, keys)) = part_recs.iter().zip(&part_keys).find(|(x, _)| ident(x) == ident(&t)) {
                                t.partial = Some(format!("({}) OR ({})", t.partial.clone().unwrap_or_default(), pt.partial.clone().unwrap_or_default()));
                                // A row whose key the file changed already (1 → 2) is here under its
                                // first key: the part's copy of it under 2 isn't from before.
                                // What this statement set in it is no sign of another row.
                                for m in &mut t.moved {
                                    let k = super::restore::hash_values(super::format::KeyVal::raw(&m.to).iter());
                                    seen.insert(k);
                                    if keys.contains(&k) {
                                        m.set = both(m.set.take(), &pt.sets);
                                    }
                                }
                                t.sets = both(t.sets.take(), &pt.sets);
                                // Changed again (2 → 3): one row, 1 → 3.
                                let old: HashMap<String, usize> = t.moved.iter().enumerate().map(|(i, m)| (format!("{:?}", m.to), i)).collect();
                                for m in &pt.moved {
                                    match old.get(&format!("{:?}", m.from)).and_then(|i| t.moved.get_mut(*i)) {
                                        Some(old) => old.to = m.to.clone(),
                                        None => t.moved.push(m.clone()),
                                    }
                                }
                                t.moved.retain(|m| m.from != m.to);
                            }
                        }
                        out.w()?.table(&t, p.database.as_deref().unwrap_or_default())?;
                        if adds {
                            let key_idx: Vec<usize> = t.key.iter().filter_map(|k| t.columns.iter().position(|c| &c.name == k)).collect();
                            cur = Some((t, key_idx, seen));
                        }
                    }
                    Rec::Rows(rows) => {
                        if let Some((_, key_idx, seen)) = cur.as_mut() {
                            for row in &rows {
                                seen.insert(super::restore::hash_values(key_idx.iter().filter_map(|i| row.get(*i))));
                            }
                        }
                        out.w()?.rows(&rows)?;
                    }
                    _ => {}
                }
            }
            finish(&mut out, cur.take())?;
        }
        // Tables the run's backup didn't have yet.
        for t in part_recs.iter().filter(|t| !prev_recs.iter().any(|o| ident(o) == ident(t))) {
            out.w()?.table(t, part.database.as_deref().unwrap_or_default())?;
            add_part_rows(&mut out, t, &HashSet::new())?;
        }
        Ok::<(), DbError>(())
    }
    .await;
    if let Err(e) = r {
        out.discard();
        return Err(e);
    }
    b.store.commit(out, &h, &ctx.cfg.name).map(Some)
}

/// Starts the consistent read of a backup / snapshot on a connection of its own.
pub async fn begin_read(kind: DbKind, conn: &dyn RelationalConnection) -> DbResult<()> {
    match kind {
        DbKind::Postgres => {
            conn.execute("BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY", 0).await?;
            // Never queue behind someone's exclusive lock (and so block everyone after us);
            // all of it local to this transaction (transaction pools).
            let local = [
                "SET LOCAL lock_timeout = '2s'",
                "SET LOCAL statement_timeout = 0",
                "SET LOCAL idle_in_transaction_session_timeout = '10min'",
            ];
            let _ = conn.text_rows_many(&local.map(str::to_owned)).await;
        }
        DbKind::Mysql => {
            conn.execute("SET time_zone = '+00:00'", 0).await?;
            let _ = conn.execute("SET SESSION lock_wait_timeout = 2", 0).await;
            conn.execute("SET SESSION TRANSACTION ISOLATION LEVEL REPEATABLE READ", 0).await?;
            conn.execute("START TRANSACTION WITH CONSISTENT SNAPSHOT, READ ONLY", 0).await?;
        }
        DbKind::Sqlite => {
            conn.execute("BEGIN", 0).await?;
        }
        _ => {}
    }
    Ok(())
}

pub async fn end_read(kind: DbKind, conn: &dyn RelationalConnection) {
    let sql = match kind {
        DbKind::Sqlite => "COMMIT",
        _ => "ROLLBACK",
    };
    let _ = conn.execute(sql, 0).await;
}

/// MySQL: the session's time zone set to UTC for a read (timestamps are stored that way in a
/// backup); returns the one to put back.
async fn mysql_utc(kind: DbKind, conn: &dyn RelationalConnection) -> DbResult<Option<String>> {
    if kind != DbKind::Mysql {
        return Ok(None);
    }
    let Some(old) = mysql_zone(conn).await? else { return Ok(None) };
    conn.execute("SET time_zone = '+00:00'", 0).await?;
    Ok(Some(old))
}

pub async fn mysql_zone_back(kind: DbKind, conn: &dyn RelationalConnection, old: Option<String>) {
    if let Some(old) = old {
        let _ = conn.execute(&format!("SET time_zone = {}", lit(kind, &old)), 0).await;
    }
}

/// A rows backup and what it expects of the change, checked after it ran.
pub struct Captured {
    pub entry: Entry,
    pub expect: Expect,
}

/// Backs up the rows `job` is about, in the caller's transaction on `conn` (the statement's
/// own session), locking them: the rows the change names and every row foreign keys delete or
/// change with them (1.15.0). MySQL's session time zone is set to UTC for the read and put
/// back.
pub async fn capture_rows(
    b: &Backups,
    ctx: &Ctx<'_>,
    conn: &dyn RelationalConnection,
    job: &Job,
    cap: Option<u64>,
    cancel: &AtomicBool,
) -> DbResult<Captured> {
    let kind = ctx.cfg.kind;
    // Read here, in the change's own transaction, whatever the plan read before it.
    let conn = &Ahead::new(conn);
    let mut first: Vec<String> = Vec::new();
    if kind == DbKind::Mysql {
        first.push(ZONE.to_owned());
    }
    if job.graph.is_none() {
        // Of the table read first; each next one is asked about right before its rows.
        first.extend(job.tables().iter().take(1).filter(|t| !job.recs.iter().any(|(x, _)| x == *t)).flat_map(|t| capture::own_sql(kind, t)));
    }
    conn.ahead(first).await;
    let zone = if kind == DbKind::Mysql { mysql_zone(conn).await? } else { None };
    let r = Box::pin(capture_rows_in(b, ctx, conn, job, cap, cancel, zone.is_some())).await;
    mysql_zone_back(kind, conn, zone).await;
    r
}

/// [`capture_rows`]; `zoned`: the session isn't in UTC (it is when this returns, or not: the
/// caller puts its zone back).
async fn capture_rows_in(
    b: &Backups,
    ctx: &Ctx<'_>,
    conn: &dyn RelationalConnection,
    job: &Job,
    cap: Option<u64>,
    cancel: &AtomicBool,
    zoned: bool,
) -> DbResult<Captured> {
    const UTC: &str = "SET time_zone = '+00:00'";
    let kind = ctx.cfg.kind;
    // The rows by their keys first: to follow foreign keys, and on MySQL when the session
    // isn't in UTC (a WHERE on a TIMESTAMP column means the session's time zone).
    let found = if job.graph.is_some() || zoned && !job.by_key {
        let mut job = job.clone();
        job.load_recs(conn, kind).await?;
        job.to_utc = zoned;
        Some(Box::pin(follow::collect(conn, kind, &job, true, &follow::Budget { bytes: cap, rows: None, deadline: None, cancel })).await?)
    } else {
        if zoned {
            conn.execute(UTC, 0).await?;
        }
        None
    };
    let tables = match &found {
        Some(f) => f.iter().filter(|f| !f.is_empty()).map(|f| f.t.clone()).collect(),
        None => job.tables(),
    };
    // Tables without a key are in it whole; the list says so from the tables (`Mixed` would
    // mean that some have their structure only).
    let h = head_for(ctx, Content::Rows, tables.iter().map(|t| t.database.as_str()));
    let mut p = b.store.begin(&ctx.cfg.id)?;
    p.w()?.head(&h)?;
    let r = async {
        if let Some(found) = &found {
            follow::write(conn, kind, found, p.w()?, cancel, cap).await?;
            return Ok((found.iter().map(|f| f.named_rows()).sum(), found.iter().map(|f| f.changes()).sum()));
        }
        // Each table on its own (PostgreSQL: `ONLY`, a child's own columns kept), one cap
        // for all.
        let (mut rows, mut used) = (0u64, 0u64);
        for t in &tables {
            let mut rec = match job.recs.iter().find(|(x, _)| x == t) {
                Some((_, rec)) => rec.clone(),
                None => capture::table_rec(conn, kind, t).await?,
            };
            #[cfg(debug_assertions)]
            super::old_lookups::check_rec(conn, kind, t, &rec).await;
            let seeds: Vec<&follow::Seed> = job.seeds.iter().filter(|s| &s.t == t).collect();
            rec.partial = Some(
                seeds
                    .iter()
                    .map(|s| match &s.sel.tail {
                        Some(tail) => format!("{} {tail}", s.sel.where_sql),
                        None => s.sel.where_sql.clone(),
                    })
                    .collect::<Vec<_>>()
                    .join(" OR "),
            );
            rec.moved = job
                .moved
                .iter()
                .filter(|(x, _)| x == t && rec.key == job.moved_key)
                .map(|(_, m)| super::format::Moved { set: follow::set_columns(kind, &rec, &Hit::update(m.set.clone())), ..m.clone() })
                .collect();
            let mut all = Hit::default();
            seeds.iter().for_each(|s| {
                all.add(&s.hit);
            });
            rec.sets = follow::set_columns(kind, &rec, &all);
            p.w()?.table(&rec, &t.database)?;
            for s in seeds {
                let sql = capture::select_sql(kind, t, &rec, Some(&s.sel), true);
                let (n, u) = capture::write_rows_capped(conn, &sql, p.w()?, cancel, Some((cap.unwrap_or(u64::MAX), used))).await?;
                rows += n;
                used = u;
            }
        }
        Ok::<(u64, u64), DbError>((rows, rows))
    }
    .await;
    if r.is_err() {
        p.discard();
    }
    let (named, changes) = r?;
    Ok(Captured { entry: b.store.commit(p, &h, &ctx.cfg.name)?, expect: Expect { named, changes } })
}

const ZONE: &str = "SELECT @@session.time_zone, @@global.system_time_zone";

/// The session's time zone, when it doesn't read and write TIMESTAMP columns in UTC.
pub async fn mysql_zone(conn: &dyn RelationalConnection) -> DbResult<Option<String>> {
    let r = query(conn, ZONE).await?;
    let Some(row) = r.first() else { return Err(DbError::internal("no time zone")) };
    let zone = if get(row, 0) == "SYSTEM" { get(row, 1) } else { get(row, 0) };
    Ok((!matches!(zone.as_str(), "+00:00" | "UTC" | "Etc/UTC")).then(|| get(row, 0)))
}

/// The rows of a table with these key values (grid edits and deletes): a WHERE built from
/// literals.
pub fn key_where(kind: DbKind, key: &[String], values: &[Vec<crate::transfer::value::XValue>]) -> Option<RowSel> {
    if key.is_empty() || values.is_empty() {
        return None;
    }
    let mut ors = Vec::new();
    for v in values {
        if v.len() != key.len() {
            return None;
        }
        let ands: Vec<String> = key
            .iter()
            .zip(v.iter())
            .map(|(k, x)| {
                let col = if kind == DbKind::Sqlite && k == capture::SQLITE_ROWID { "rowid".to_owned() } else { quote(kind, k) };
                match x {
                    crate::transfer::value::XValue::Null => format!("{col} IS NULL"),
                    crate::transfer::value::XValue::Text(s) => format!("{col} = {}", crate::plain_strings::lookup(kind, s)),
                    _ => format!("{col} = {}", crate::transfer::sqlgen::literal(kind, x)),
                }
            })
            .collect();
        ors.push(format!("({})", ands.join(" AND ")));
    }
    Some(RowSel { alias: None, where_sql: ors.join(" OR "), tail: None })
}

/// The error a change returns when the confirmation has to ask first.
pub fn decision_needed(plan: &Plan) -> DbError {
    let mut e = DbError::query(trs!(BACKUP_DECISION_NEEDED)).with_code("BACKUP_DECISION");
    e.data = Some(Box::new(serde_json::json!({ "backupPlan": plan })));
    e
}

/// The rows passed the limit while they were read: the user decides. Not shown: the estimate
/// made before, which was under it.
pub fn over_limit(plan: &Plan) -> DbError {
    decision_needed(&Plan { too_big: true, needs_decision: true, over_while_reading: true, total_bytes: None, ..plan.clone() })
}

/// The change was undone: it changed more rows than the backup has. The user is asked.
pub fn more_rows(plan: &Plan, backed: u64, changed: u64) -> DbError {
    let why = Some(Why::MoreRows { backed, changed });
    decision_needed(&Plan { mode: Mode::Unknown, why, needs_decision: true, rows_available: false, ..plan.clone() })
}

/// The user asked to back up these tables too (`schema.name`, after the check found the
/// statement changes them): whole tables, added to the plan.
pub fn with_extra(mut plan: Plan, database: Option<&str>, extra: &[String]) -> Plan {
    if extra.is_empty() || !plan.enabled {
        return plan;
    }
    let db = plan
        .resolved
        .first()
        .map(|(t, _)| t.database.clone())
        .or_else(|| database.map(str::to_owned))
        .unwrap_or_default();
    // Whole tables for all: the rows the statement picks say nothing about the other tables.
    if plan.mode == Mode::Rows || plan.mode == Mode::None {
        plan.mode = Mode::Tables;
    }
    plan.rows = None;
    plan.job = None;
    // No longer counted afterwards: asked about, as where the plan was whole tables to begin with.
    if let Some(table) = plan.unseen.take() {
        return Plan { mode: Mode::Unknown, why: Some(Why::RowsHidden { table }), needs_decision: true, rows_available: false, ..plan };
    }
    for x in extra {
        let (schema, name) = match x.split_once('.') {
            Some((s, n)) => (Some(s.to_owned()), n.to_owned()),
            None => (None, x.clone()),
        };
        if plan.resolved.iter().any(|(t, _)| t.name == name && t.schema == schema) {
            continue;
        }
        plan.tables.push(PlanTable { schema: schema.clone(), name: name.clone(), bytes: None, rows: None, structure_only: false, cascade: false, whole: false, reached: None });
        plan.resolved.push((Tbl { database: db.clone(), schema, name }, false));
    }
    plan
}

/// The connection was pointed elsewhere since the write began ([`crate::state::By`]).
pub fn is_changed(e: &DbError) -> bool {
    e.code.as_deref() == Some("CONNECTION_CHANGED")
}

/// A failed backup: the change did not run.
pub fn failed(plan: &Plan, cause: &DbError) -> DbError {
    // Not a backup that failed, and going on without one wouldn't help.
    if is_changed(cause) {
        return cause.clone();
    }
    let mut e = DbError::query(tr!(BACKUP_FAILED_NOT_RUN, message = cause.message)).with_code("BACKUP_FAILED");
    e.data = Some(Box::new(serde_json::json!({ "backupPlan": plan, "cause": cause.message, "causeCode": cause.code })));
    e
}
