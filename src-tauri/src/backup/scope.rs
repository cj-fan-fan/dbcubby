//! Which tables a statement can change, read from its tokens (the agent's lexer, so strings,
//! comments, quoted names and `$$` bodies are handled). The catalog part (cascading foreign
//! keys, triggers, user functions, views) is in `before.rs`.
//!
//! Anything this can't read is `Unknown`: the caller says so in the confirmation and makes no
//! automatic backup, it never treats it as harmless.

use serde::{Deserialize, Serialize};

use super::model::Op;
use crate::agent::guard::sql::{self, Backslash, Dialect, Tok, Token};
use crate::drivers::DbKind;

/// Statements longer than this are not read (Unknown).
const MAX_LEN: usize = 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Effect {
    /// Rows or the table can be lost: back up structure and data.
    Data,
    /// Only the structure changes, nothing is lost (ADD COLUMN, CREATE INDEX).
    Structure,
}

/// A table a statement changes, as written (schema optional).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Target {
    pub schema: Option<String>,
    pub name: String,
    pub effect: Effect,
    /// Named by `INSERT … ON CONFLICT DO UPDATE` only. False when not sure.
    #[serde(skip)]
    pub inserted: bool,
}

/// The rows a single-table UPDATE / DELETE is about: its WHERE (and MySQL ORDER BY / LIMIT),
/// as written, to read the same rows first.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RowSel {
    /// The table's alias in the statement (`UPDATE orders o …`), used the same way.
    pub alias: Option<String>,
    pub where_sql: String,
    /// MySQL `ORDER BY … LIMIT …` (SQLite with the option compiled in too), as written.
    pub tail: Option<String>,
}

/// A column an UPDATE sets.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SetCol {
    pub col: String,
    /// The new value as written, when it reads the same a second time: no function, subquery,
    /// parameter or variable, and (MySQL, which uses new values from left to right) no column
    /// set before it.
    pub expr: Option<String>,
}

/// Why the tables can't be told from the text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "why", rename_all = "camelCase", rename_all_fields = "camelCase")]
pub enum Unknown {
    /// `DO`, `CALL`, `EXECUTE`, `PREPARE`, stored programs.
    Program { keyword: String },
    /// Couldn't read the statement (lexer refused, too long, unexpected shape).
    Unreadable,
    /// A statement this doesn't know.
    Unfamiliar { keyword: String },
    /// Several statements with transaction control among them (`COMMIT; DELETE …`): the
    /// script commits on its own, so it can't be wrapped in one transaction and checked.
    Transaction { keyword: String },
    /// `SET search_path` / `USE db` that changes which tables later names mean, in a way that
    /// can't be followed (several schemas, `RESET`, a string literal…).
    NameContext { keyword: String },
    /// MariaDB `DELETE HISTORY FROM t`: the history of a system-versioned table, which no
    /// backup holds. The table as written.
    History { table: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct Scope {
    pub op: Option<Op>,
    pub targets: Vec<Target>,
    /// Single target UPDATE / DELETE with a WHERE that can be reused.
    pub rows: Option<RowSel>,
    /// Single target UPDATE: the columns it sets. `None`: can't tell (any column).
    pub sets: Option<Vec<SetCol>>,
    /// `TRUNCATE … CASCADE` / `DROP … CASCADE`: tables referencing these go too.
    pub cascade: bool,
    /// Index names dropped (`DROP INDEX`): the table is looked up; structure only.
    pub dropped_indexes: Vec<(Option<String>, String)>,
    /// `DROP SCHEMA` / `DROP DATABASE`: every table in it.
    pub dropped_schemas: Vec<String>,
    /// PostgreSQL `DROP SCHEMA … CASCADE`: what other schemas' tables use from these schemas
    /// (a type as a column type, a function a generated column computes with, partitions…)
    /// goes too; those tables are looked up in the catalog.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub schemas_cascade: bool,
    /// PostgreSQL `DROP DATABASE`: another database (the open one can't be dropped), whose
    /// tables a backup made on this connection can't reach.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dropped_databases: Vec<String>,
    /// Functions called (lower case): user functions make the scope unknown.
    pub calls: Vec<String>,
    pub unknown: Option<Unknown>,
    /// REPLACE / `INSERT OR REPLACE` / `UPDATE OR REPLACE`: conflicting rows are deleted, so
    /// ON DELETE rules apply (not ON UPDATE).
    pub replaces: bool,
    /// `DROP TYPE / DOMAIN / FUNCTION / EXTENSION / ACCESS METHOD / TABLE … CASCADE`, `DROP
    /// EXTENSION` (PostgreSQL): the tables that depend on them, or are part of the extension,
    /// are looked up in the catalog.
    pub dropped_objects: Vec<Dropped>,
    /// `DROP … IF EXISTS`: a missing table is fine (nothing to back up).
    pub if_exists: bool,
    /// Tables the same script creates (a target not there yet is not "not found").
    pub created: Vec<String>,
    /// MariaDB `CREATE OR REPLACE TABLE t`: t, dropped before the new one is made. When making
    /// it fails, the old table may be gone already.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub replaced: Vec<String>,
    /// SQLite: tables a plain INSERT adds rows to (schema, name). Nothing is lost there unless
    /// the table was declared `ON CONFLICT REPLACE` (see `before::scope_of`).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub inserts: Vec<(Option<String>, String)>,
}

/// Something dropped with CASCADE whose dependent columns go too, or an extension dropped
/// without CASCADE (its own tables go with it).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Dropped {
    /// `TYPE`, `DOMAIN`, `FUNCTION`, `PROCEDURE`, `ROUTINE`, `AGGREGATE`, `EXTENSION`,
    /// `COLLATION`, `ACCESS` (METHOD), `TABLE`, `OPERATOR`, `CAST`, `TEXT SEARCH …`: the keyword
    /// after DROP.
    pub what: String,
    pub schema: Option<String>,
    pub name: String,
    /// A function's argument list as written (`(int, text)`), to pick one overload.
    pub args: Option<String>,
    /// `DROP EXTENSION` without CASCADE: only the extension's members go (the server refuses
    /// when anything else depends on it).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub members_only: bool,
}

impl Scope {
    /// Nothing is lost and nothing is unknown: no backup, no question.
    pub fn harmless(&self) -> bool {
        self.targets.is_empty()
            && self.unknown.is_none()
            && self.dropped_schemas.is_empty()
            && self.dropped_databases.is_empty()
            && self.dropped_indexes.is_empty()
            && self.dropped_objects.is_empty()
    }
}

fn dialect(kind: DbKind) -> Option<Dialect> {
    Dialect::of(kind)
}

pub(crate) fn tokens(kind: DbKind, src: &str) -> Option<Vec<Token>> {
    let d = dialect(kind)?;
    let bs = if d == Dialect::Mysql {
        Backslash::Escapes
    } else {
        Backslash::Literal
    };
    // MySQL `/*!40101 SET … */` (mysqldump, our own exports): the server runs what is inside,
    // so it is read and backed up like any other statement.
    let lenient = sql::Leniency { versioned: d == Dialect::Mysql, ..Default::default() };
    sql::lex_with(src, d, bs, lenient).ok()
}

/// Functions that give a different value each time: a WHERE using them can't be read again.
const VOLATILE: &[&str] = &[
    "now", "random", "rand", "uuid", "uuid_short", "gen_random_uuid", "nextval", "setval",
    "currval", "lastval", "clock_timestamp", "statement_timestamp", "timeofday", "sysdate",
    "current_timestamp", "current_time", "current_date", "localtime", "localtimestamp",
    "unix_timestamp", "utc_timestamp", "curdate", "curtime", "randomblob", "changes",
    "last_insert_rowid", "last_insert_id", "found_rows", "row_count", "sleep", "pg_sleep",
    "txid_current", "uuid_generate_v4",
];

/// How the statements of a text are read ([`Text::scope`]).
#[derive(Clone, Copy)]
struct How {
    /// MySQL-family: MariaDB's own forms count (`SET STATEMENT … FOR`, `CREATE OR REPLACE
    /// TABLE / DATABASE`, `ALTER ONLINE / IGNORE TABLE`, `DELETE HISTORY`, blocks run outside
    /// a program), unless the server is known to be MySQL, which refuses them as syntax errors.
    maria: bool,
    /// A `BEGIN` or `DECLARE` that starts a block ([`mysql_block`]) runs a program. Not inside
    /// a text of nothing but definitions read as 1.18.0 read them: cut at each `;`, the blocks
    /// nested in their bodies start statements of their own there.
    blocks: bool,
    /// How many statements this one is inside (`WITH a AS (WITH b AS (…`, `COPY (…)`,
    /// `CREATE TABLE a AS …`), up to [`MAX_NESTING`].
    nest: u8,
    /// `ALTER IGNORE TABLE` deletes the rows a new unique key refuses: MariaDB's (and a server
    /// not known), and MySQL before 5.7, which dropped it.
    alter_ignore: bool,
}

/// Statements nested deeper than this, or more prefixes before one (`EXPLAIN ANALYZE`,
/// `ANALYZE`; a run of `SET STATEMENT … FOR` counts as one), are unreadable (asked about): no
/// one writes them, and reading on would run out of stack or take long.
const MAX_NESTING: u8 = 32;

/// MariaDB `SET STATEMENT var = value, … FOR stmt`: the statement it runs, after the first
/// `FOR` outside parentheses, past any number of them (`SET STATEMENT … FOR SET STATEMENT …
/// FOR …`). Empty when there is no FOR. `None`: not such a statement.
pub(crate) fn set_statement_body(st: &[Token]) -> Option<&[Token]> {
    // Each body starts right after a FOR outside parentheses, so the depths counted over the
    // whole text are its own too: counted once, however many there are.
    let depth = depth_at(st);
    let mut at = 0;
    let mut found = false;
    loop {
        let rest = st.get(at..).unwrap_or_default();
        let lead = rest.iter().position(|t| !t.is_punct("(")).unwrap_or(0);
        if !(rest.get(lead).is_some_and(|t| t.is_word("SET")) && rest.get(lead + 1).is_some_and(|t| t.is_word("STATEMENT"))) {
            return found.then_some(rest);
        }
        found = true;
        match find_top(rest, depth.get(at..).unwrap_or_default(), lead + 2, &["FOR"]) {
            Some(f) => at += f + 1,
            None => return Some(&[]),
        }
    }
}

/// MySQL / MariaDB, a statement starting with `BEGIN` or `DECLARE`: when it starts a block of
/// statements rather than a transaction, the words to say it by. Only `BEGIN`, `BEGIN WORK`
/// and `BEGIN TRANSACTION` with nothing after them start a transaction; any other `BEGIN`
/// (MariaDB's `BEGIN NOT ATOMIC …`, sql_mode=ORACLE's `BEGIN DELETE …`) and a `DECLARE` right
/// before one (sql_mode=ORACLE's `DECLARE BEGIN …`) run what is in the block.
pub(crate) fn mysql_block(st: &[Token]) -> Option<&'static str> {
    let lead = st.iter().position(|t| !t.is_punct("(")).unwrap_or(0);
    let rest = st.get(lead + 1..).unwrap_or_default();
    match st.get(lead).and_then(Token::keyword).as_deref() {
        Some("BEGIN") => match rest {
            [] => None,
            [w] if w.is_word("WORK") || w.is_word("TRANSACTION") => None,
            [n, a, ..] if n.is_word("NOT") && a.is_word("ATOMIC") => Some("begin not atomic"),
            _ => Some("begin … end"),
        },
        Some("DECLARE") if rest.first().is_some_and(|t| t.is_word("BEGIN")) => Some("declare … begin"),
        _ => None,
    }
}

/// Reads every statement of `src` (normally one) from the text alone: [`read`] with no server
/// to ask and its version not known.
pub fn analyze(kind: DbKind, src: &str) -> Scope {
    read(kind, src).scope(None, false)
}

/// A text tokenized once, and the definitions it consists of when it is nothing but
/// definitions ([`definitions`]). [`Text::to_confirm`] and [`Text::scope`] both read it from
/// here: a statement of a megabyte is tokenized once.
pub struct Text<'a> {
    kind: DbKind,
    src: &'a str,
    /// `None`: too long, or not read.
    toks: Option<Vec<Token>>,
    defs: Option<Vec<Def>>,
}

/// Tokenizes `src` and finds its definitions.
pub fn read(kind: DbKind, src: &str) -> Text<'_> {
    let toks = if src.len() > MAX_LEN { None } else { tokens(kind, src) };
    let defs = toks.as_deref().and_then(|t| definitions(kind, t));
    Text { kind, src, toks, defs }
}

/// How a text is read ([`Text::reading`]).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Reading {
    /// As the definitions it consists of: nothing in their bodies runs.
    Definitions,
    /// As 1.18.0 read it, split at each `;`, bodies too. `asks`: unknown (asked about) when,
    /// read so, it looks like nothing to back up but holds a backslash or an executable
    /// comment.
    AsBefore { asks: bool },
}

impl<'a> Text<'a> {
    /// MySQL / MariaDB: the text to ask the server about, all of it as it runs, when it is one
    /// definition with a `BEGIN … END` body whose head a server of `version` reads as written
    /// ([`alike`]). `None`: nothing to ask, the text is read without the server.
    ///
    /// The server prepares only one statement and refuses with a syntax error when another
    /// follows, so a text it accepts is one definition that ends where the text ends; one that
    /// ended inside a quote or comment the server sees there isn't accepted either (an open
    /// comment is a syntax error too). Only a whole text is asked about: cut at a `;` between
    /// two definitions, a part may end, for the server, inside a line comment (`#`, `-- `)
    /// that, run with the rest, goes on past the cut and hides the head of the next one.
    pub fn to_confirm(&self, version: Option<&str>) -> Option<&'a str> {
        alike(self.single_head()?, version).then_some(self.src)
    }

    /// What the text changes, on a server of `version` as the driver gives it (`MySQL 8.4.3`,
    /// `MariaDB 10.11.6`; `None`: not known). `confirmed`: the server said the text
    /// [`Text::to_confirm`] gave is one statement.
    pub fn scope(&self, version: Option<&str>, confirmed: bool) -> Scope {
        let mut out = Scope::default();
        let Some(toks) = self.toks.as_deref() else {
            out.unknown = Some(Unknown::Unreadable);
            return out;
        };
        let (kind, src) = (self.kind, self.src);
        let reading = self.reading(version, confirmed);
        let maria = kind == DbKind::Mysql && !version.is_some_and(|v| v.starts_with("MySQL "));
        let alter_ignore = maria || kind == DbKind::Mysql && version.and_then(version_id).is_some_and(|v| v < 50700);
        let how = How { maria, blocks: maria && self.defs.is_none(), nest: 0, alter_ignore };
        let stmts: Vec<(&[Token], bool)> = match (reading, &self.defs) {
            (Reading::Definitions, Some(defs)) => defs.iter().filter_map(|d| toks.get(d.from..d.to)).map(|st| (st, true)).collect(),
            _ => sql::statements(toks).into_iter().map(|st| (st, false)).collect(),
        };
        let several = stmts.len() > 1;
        // Every statement counts, not only the first. `SET search_path = x` /
        // `USE x` qualify the unqualified names of the statements after it; transaction control
        // among several statements makes the whole run unknown.
        let mut context: Option<String> = None;
        let mut tx_control: Option<String> = None;
        let mut name_context: Option<String> = None;
        for (st, definition) in stmts {
            if several {
                match name_switch(kind, st) {
                    Switch::None => {}
                    Switch::To(schema) => context = Some(schema),
                    Switch::Unknown(kw) => {
                        name_context.get_or_insert(kw);
                    }
                }
                if let Some(k) = tx_keyword(st) {
                    tx_control.get_or_insert(k);
                }
            }
            // Creating a view, trigger, function or procedure runs nothing in its body.
            let mut s = if definition { Scope::default() } else { statement(kind, src, st, how) };
            if let Some(sc) = &context {
                for t in s.targets.iter_mut().filter(|t| t.schema.is_none()) {
                    t.schema = Some(sc.clone());
                }
                for d in s.dropped_indexes.iter_mut().filter(|d| d.0.is_none()) {
                    d.0 = Some(sc.clone());
                }
            }
            merge(&mut out, s);
        }
        if several {
            out.rows = None;
            out.sets = None;
            if out.unknown.is_none() && !out.harmless() {
                if let Some(keyword) = tx_control {
                    out.unknown = Some(Unknown::Transaction { keyword });
                } else if let Some(keyword) = name_context {
                    out.unknown = Some(Unknown::NameContext { keyword });
                }
            }
        }
        // Definitions with `BEGIN … END` bodies not taken for such, read as 1.18.0 read them,
        // may still look like nothing to back up only because that reading takes a backslash
        // for an escape (the session may not) or reads every executable comment (the server
        // may skip some), and so misses where the statements after a body start: asked about
        // instead.
        if reading == (Reading::AsBefore { asks: true }) && out.harmless() && (src.contains('\\') || src.contains("/*!") || src.contains("/*M!")) {
            out.unknown = Some(Unknown::Unreadable);
        }
        out
    }

    /// Whether the text is read as the definitions it consists of. PostgreSQL / SQLite: when
    /// it is nothing but definitions (their bodies hold no blocks; the first `; END` either
    /// ends them or doesn't pair up).
    ///
    /// MySQL / MariaDB: only when the server certainly reads the same definitions, so that it
    /// runs nothing but them:
    /// - one definition with a `BEGIN … END` body: the server said the whole text is one
    ///   statement (`confirmed`), and reads its head as written;
    /// - views and bodies of one statement, one or several, which end at their `;`: the
    ///   server reads the whole text as written ([`alike`]). It isn't asked.
    ///
    /// So whenever the text is read as definitions, the server reads the same definitions.
    /// Otherwise it is read as 1.18.0 read it. Several definitions with a `BEGIN … END` body
    /// among them (never asked about, [`Text::to_confirm`]) and one not confirmed then ask
    /// when the text looks like nothing to back up but holds a backslash or an executable
    /// comment. Views and bodies of one statement are read exactly as 1.18.0 read them: one
    /// with a backslash in a string doesn't ask; one calling a function the user made, from an
    /// executable comment the server may skip, does.
    fn reading(&self, version: Option<&str>, confirmed: bool) -> Reading {
        let Some(defs) = &self.defs else {
            return Reading::AsBefore { asks: false };
        };
        if self.kind != DbKind::Mysql {
            return Reading::Definitions;
        }
        if !defs.iter().any(|d| d.begin.is_some()) {
            return if alike(self.src, version) { Reading::Definitions } else { Reading::AsBefore { asks: false } };
        }
        match self.single_head() {
            Some(head) if confirmed && alike(head, version) => Reading::Definitions,
            _ => Reading::AsBefore { asks: true },
        }
    }

    /// MySQL: when the text is one definition with a `BEGIN … END` body, its head: from the
    /// text's first character (comments before it included) to the body's BEGIN.
    fn single_head(&self) -> Option<&'a str> {
        if self.kind != DbKind::Mysql {
            return None;
        }
        let [d] = self.defs.as_deref()? else {
            return None;
        };
        let begin = self.toks.as_deref()?.get(d.begin?)?;
        self.src.get(..begin.start)
    }
}

/// A definition in a text: its tokens `from..to` (`to` at the `;` after it, or the end), and
/// the BEGIN of its body when that is a block.
struct Def {
    from: usize,
    to: usize,
    begin: Option<usize>,
}

/// The definitions `toks` consist of (a body of several statements, MySQL `BEGIN … END`,
/// PostgreSQL `BEGIN ATOMIC … END`, SQLite triggers, staying in its definition); `None` when
/// anything else is among them or a body doesn't pair up. Stops at the first such: each part
/// of the text is read at most twice.
fn definitions(kind: DbKind, toks: &[Token]) -> Option<Vec<Def>> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < toks.len() {
        let end = (i..toks.len()).find(|&j| toks.get(j).is_some_and(|t| t.tok == Tok::Semi)).unwrap_or(toks.len());
        let piece = toks.get(i..end).unwrap_or_default();
        if piece.is_empty() {
            i = end + 1;
            continue;
        }
        let (to, begin) = match definition(kind, piece)? {
            Body::Piece => (end, None),
            Body::Block(b) => (block_end(kind, toks, i + b)?, Some(i + b)),
        };
        out.push(Def { from: i, to, begin });
        i = to + 1;
    }
    Some(out)
}

/// Whether a server of `version` (as the driver gives it: `MySQL 8.4.3`, `MariaDB 10.11.6`;
/// `None`: not known) certainly reads `s` as the reading here does. What it says about a
/// definition is about that definition only then: an executable comment it skips can hide
/// the CREATE PROCEDURE, leaving the body's DELETE (or a statement that can't be prepared
/// either, such as `CREATE EVENT … DO DELETE …`) to be the statement it answers about. Not
/// when `s` has
/// - an executable comment some servers skip: `/*M!…`, or `/*!` with a version other than
///   five digits below 50700 (MariaDB skips those from 50700 to 99999) that this server has
///   reached (a server not known has reached none). `/*!` without a version and mysqldump's
///   `/*!50003 CREATE*/ /*!50017 DEFINER=…*/` are read everywhere;
/// - a backslash: with `NO_BACKSLASH_ESCAPES` or `ANSI_QUOTES` a quote may end elsewhere.
fn alike(s: &str, version: Option<&str>) -> bool {
    if s.contains('\\') {
        return false;
    }
    let server = version.and_then(version_id);
    let b = s.as_bytes();
    let mut i = 0;
    while let Some(k) = s.get(i..).and_then(|h| h.find("/*")) {
        let at = i + k + 2;
        match b.get(at) {
            Some(b'M') if b.get(at + 1) == Some(&b'!') => return false,
            Some(b'!') => {
                let digits = b.iter().skip(at + 1).take_while(|c| c.is_ascii_digit()).count();
                let read = digits == 0
                    || (digits == 5 && s.get(at + 1..at + 6).and_then(|v| v.parse::<u32>().ok()).is_some_and(|v| v < 50700 && server.is_some_and(|s| v <= s)));
                if !read {
                    return false;
                }
            }
            _ => {}
        }
        i = at;
    }
    true
}

/// `MySQL 8.4.3` → 80403, `MariaDB 10.11.6` → 101106: as executable comments write versions.
fn version_id(version: &str) -> Option<u32> {
    let v = version.strip_prefix("MySQL ").or_else(|| version.strip_prefix("MariaDB "))?;
    let mut n = v.split(|c: char| !c.is_ascii_digit());
    let mut part = || n.next()?.parse::<u32>().ok();
    let (a, b, c) = (part()?, part()?, part()?);
    Some(a * 10000 + b * 100 + c)
}

/// Where a definition's body ends.
enum Body {
    /// With the statement (`;`): a view, a PostgreSQL trigger, a body in a string, a body of
    /// one statement.
    Piece,
    /// At the END that pairs with the BEGIN at this index (of the statement).
    Block(usize),
}

/// `CREATE [OR REPLACE] VIEW / TRIGGER / FUNCTION / PROCEDURE …` as each server writes them,
/// read up to where the body starts. Only these: a materialized view, `CREATE TABLE … AS`, an
/// event, an index and anything else not read to the end here are `None`, and read as
/// statements that may run what they name.
fn definition(kind: DbKind, st: &[Token]) -> Option<Body> {
    let w = |i: usize, s: &str| st.get(i).is_some_and(|t| t.is_word(s));
    let p = |i: usize, s: &str| st.get(i).is_some_and(|t| t.is_punct(s));
    if !w(0, "CREATE") {
        return None;
    }
    let mut i = 1;
    if w(i, "OR") && w(i + 1, "REPLACE") {
        i += 2;
    }
    loop {
        match kind {
            DbKind::Mysql if w(i, "ALGORITHM") && p(i + 1, "=") && st.get(i + 2).and_then(Token::keyword).is_some() => i += 3,
            DbKind::Mysql if w(i, "DEFINER") && p(i + 1, "=") => i = definer_end(st, i + 2)?,
            DbKind::Mysql if w(i, "SQL") && w(i + 1, "SECURITY") && (w(i + 2, "DEFINER") || w(i + 2, "INVOKER")) => i += 3,
            DbKind::Mysql if w(i, "AGGREGATE") => i += 1,
            DbKind::Postgres if w(i, "TEMP") || w(i, "TEMPORARY") || w(i, "RECURSIVE") || w(i, "CONSTRAINT") => i += 1,
            DbKind::Sqlite if w(i, "TEMP") || w(i, "TEMPORARY") => i += 1,
            _ => break,
        }
    }
    let what = st.get(i)?.keyword()?;
    i += 1;
    if !matches!(what.as_str(), "VIEW" | "TRIGGER" | "FUNCTION" | "PROCEDURE") || (kind == DbKind::Sqlite && !matches!(what.as_str(), "VIEW" | "TRIGGER")) {
        return None;
    }
    if w(i, "IF") && w(i + 1, "NOT") && w(i + 2, "EXISTS") {
        i += 3;
    }
    let (_, _, mut i) = qname(kind, st, i)?;
    if what == "VIEW" {
        return Some(Body::Piece);
    }
    let depth = depth_at(st);
    let top = |j: usize| depth.get(j) == Some(&0);
    match (kind, what.as_str()) {
        // `… EXECUTE FUNCTION f(args)`: the arguments are constants.
        (DbKind::Postgres, "TRIGGER") => Some(Body::Piece),
        // A body in a string, `RETURN expr`, or `BEGIN ATOMIC … END`.
        (DbKind::Postgres, _) => Some(match (i..st.len()).find(|&j| top(j) && w(j, "BEGIN") && w(j + 1, "ATOMIC")) {
            Some(b) => Body::Block(b),
            None => Body::Piece,
        }),
        // [BEFORE | AFTER | INSTEAD OF] event ON table … BEGIN … END
        (DbKind::Sqlite, _) => {
            let on = (i..st.len()).find(|&j| top(j) && w(j, "ON"))?;
            (on..st.len()).find(|&j| top(j) && w(j, "BEGIN")).map(Body::Block)
        }
        (DbKind::Mysql, "TRIGGER") => {
            if !(w(i, "BEFORE") || w(i, "AFTER")) || !(w(i + 1, "INSERT") || w(i + 1, "UPDATE") || w(i + 1, "DELETE")) || !w(i + 2, "ON") {
                return None;
            }
            let (_, _, next) = qname(kind, st, i + 3)?;
            i = next;
            if !(w(i, "FOR") && w(i + 1, "EACH") && w(i + 2, "ROW")) {
                return None;
            }
            i += 3;
            if w(i, "FOLLOWS") || w(i, "PRECEDES") {
                i = qname(kind, st, i + 1)?.2;
            }
            mysql_body(st, i, false)
        }
        (DbKind::Mysql, _) => {
            // (parameters)
            if !p(i, "(") {
                return None;
            }
            i = (i..st.len()).find(|&j| depth.get(j) == Some(&1) && p(j, ")"))? + 1;
            if what == "FUNCTION" {
                // RETURNS type and characteristics, up to the body: `BEGIN`, a label or `RETURN`.
                if !w(i, "RETURNS") {
                    return None;
                }
                i += 1;
                let starts = |j: usize| w(j, "BEGIN") || w(j, "RETURN") || (st.get(j).and_then(Token::keyword).is_some() && p(j + 1, ":"));
                i = (i..st.len()).find(|&j| top(j) && starts(j))?;
                return mysql_body(st, i, true);
            }
            loop {
                match () {
                    _ if w(i, "COMMENT") && st.get(i + 1).is_some_and(|t| t.tok == Tok::Str) => i += 2,
                    _ if w(i, "LANGUAGE") && w(i + 1, "SQL") => i += 2,
                    _ if w(i, "NOT") && w(i + 1, "DETERMINISTIC") => i += 2,
                    _ if w(i, "DETERMINISTIC") => i += 1,
                    _ if (w(i, "CONTAINS") || w(i, "NO")) && w(i + 1, "SQL") => i += 2,
                    _ if (w(i, "READS") || w(i, "MODIFIES")) && w(i + 1, "SQL") && w(i + 2, "DATA") => i += 3,
                    _ if w(i, "SQL") && w(i + 1, "SECURITY") && (w(i + 2, "DEFINER") || w(i + 2, "INVOKER")) => i += 3,
                    _ => break,
                }
            }
            mysql_body(st, i, false)
        }
        _ => None,
    }
}

/// MySQL `DEFINER = …` from `i`: `user@host` (each part a name or a string), `CURRENT_USER`,
/// `CURRENT_USER()`. The index after it.
fn definer_end(st: &[Token], i: usize) -> Option<usize> {
    let part = |j: usize| st.get(j).is_some_and(|t| matches!(t.tok, Tok::Word(_) | Tok::Quoted(_) | Tok::Str));
    if st.get(i).is_some_and(|t| t.is_word("CURRENT_USER")) {
        let call = st.get(i + 1).is_some_and(|t| t.is_punct("(")) && st.get(i + 2).is_some_and(|t| t.is_punct(")"));
        return Some(if call { i + 3 } else { i + 1 });
    }
    if !part(i) {
        return None;
    }
    // The lexer reads `@host` as one word, `@` alone before a quoted host.
    match st.get(i + 1).map(|t| &t.tok) {
        Some(Tok::Word(at)) if at == "@" => part(i + 2).then_some(i + 3),
        Some(Tok::Word(at)) if at.starts_with('@') => Some(i + 2),
        _ => Some(i + 1),
    }
}

/// A MySQL routine or trigger body starting at `i`: a block (`[label:] BEGIN`), else one
/// statement, which ends at the `;`. `function`: it must be a block or `RETURN`.
fn mysql_body(st: &[Token], i: usize, function: bool) -> Option<Body> {
    let label = st.get(i).and_then(Token::keyword).is_some() && st.get(i + 1).is_some_and(|t| t.is_punct(":"));
    let b = if label { i + 2 } else { i };
    if st.get(b).is_some_and(|t| t.is_word("BEGIN")) {
        return Some(Body::Block(b));
    }
    match st.get(i) {
        None => None,
        _ if label => None,
        Some(t) if function && !t.is_word("RETURN") => None,
        Some(_) => Some(Body::Piece),
    }
}

/// The end (exclusive: at the `;` after it, or the end) of the block that opens with the
/// BEGIN at `b`: its END, with a label after it, must end the statement. A bare END closes a
/// block after a `;` (statements in a block end with one) and a CASE expression otherwise.
/// MySQL: another BEGIN opens a block only where a statement starts or after a handler's
/// conditions ([`mysql_block_starts`]); `t.begin` is a name. This is a first filter only: the
/// server may pair them otherwise (a BEGIN in an executable comment it skips, `begin` as a
/// name in places not thought of), and says in the end where the body ends ([`Text::to_confirm`]).
/// PostgreSQL's `BEGIN ATOMIC` and SQLite's trigger bodies hold no blocks: a `begin` in them
/// is a name. `None` when they don't pair up so, or a `begin` may be either.
fn block_end(kind: DbKind, toks: &[Token], b: usize) -> Option<usize> {
    // true: BEGIN, false: CASE
    let mut open: Vec<bool> = Vec::new();
    let mut i = b;
    while let Some(t) = toks.get(i) {
        let prev = i.checked_sub(1).and_then(|j| toks.get(j));
        let next = toks.get(i + 1);
        if t.is_word("BEGIN") {
            if i == b {
                open.push(true);
            } else if kind == DbKind::Mysql && !prev.is_some_and(|p| p.is_punct(".")) {
                // A block needs a statement in it or its END: `begin;`, `begin,` are names.
                if !mysql_block_starts(toks, i) || next.is_none_or(|n| matches!(&n.tok, Tok::Punct(_) | Tok::Semi)) {
                    return None;
                }
                open.push(true);
            }
        } else if t.is_word("CASE") {
            open.push(false);
        } else if t.is_word("END") {
            if next.is_some_and(|n| ["IF", "LOOP", "WHILE", "REPEAT", "FOR"].iter().any(|w| n.is_word(w))) {
                i += 2;
                continue;
            }
            let case = next.is_some_and(|n| n.is_word("CASE"));
            let block = !case && prev.is_some_and(|p| p.tok == Tok::Semi || p.is_word("BEGIN") || p.is_word("ATOMIC"));
            match open.pop() {
                Some(true) if block => {}
                Some(false) if !block => {}
                _ => return None,
            }
            if case {
                i += 1;
            }
            if open.is_empty() {
                let mut end = i + 1;
                if toks.get(end).is_some_and(|t| matches!(t.tok, Tok::Word(_) | Tok::Quoted(_))) {
                    end += 1;
                }
                return match toks.get(end) {
                    None => Some(end),
                    Some(t) if t.tok == Tok::Semi => Some(end),
                    Some(_) => None,
                };
            }
        }
        i += 1;
    }
    None
}

/// MySQL: whether the BEGIN at `i` (inside a body) may be where a block starts (a first
/// filter, see [`block_end`]: the server decides): where a statement starts (after `;`,
/// BEGIN, THEN, ELSE, LOOP, REPEAT, a label's `:`, or the DO of a loop: `WHILE … DO`,
/// MariaDB's `FOR … DO`), or right after a handler's conditions, the statement from the last
/// `;` or BEGIN being exactly
/// `DECLARE CONTINUE | EXIT | UNDO HANDLER FOR condition [, condition]…`: a number,
/// `SQLSTATE [VALUE] '…'`, SQLWARNING, NOT FOUND, SQLEXCEPTION or a condition's name.
fn mysql_block_starts(toks: &[Token], i: usize) -> bool {
    let w = |j: usize, s: &str| toks.get(j).is_some_and(|t| t.is_word(s));
    let starts = |t: &Token| t.tok == Tok::Semi || t.is_punct(":") || ["BEGIN", "THEN", "ELSE", "DO", "LOOP", "REPEAT"].iter().any(|k| t.is_word(k));
    let Some(prev) = i.checked_sub(1).and_then(|j| toks.get(j)) else { return false };
    if prev.is_word("DO") {
        // A DO statement (`DO begin OR 1`, a handler's `… FOR 1062 DO begin OR 1`) is followed
        // by an expression, where `begin` may be a name: only a loop's DO starts a block.
        let head = (0..i - 1).rev().find(|&j| toks.get(j).is_some_and(starts));
        return head.is_some_and(|h| w(h + 1, "WHILE") || w(h + 1, "FOR"));
    }
    if starts(prev) {
        return true;
    }
    let Some(from) = (0..i).rev().find(|&j| toks.get(j).is_some_and(|t| t.tok == Tok::Semi || t.is_word("BEGIN"))) else { return false };
    let mut j = from + 1;
    if !(w(j, "DECLARE") && (w(j + 1, "CONTINUE") || w(j + 1, "EXIT") || w(j + 1, "UNDO")) && w(j + 2, "HANDLER") && w(j + 3, "FOR")) {
        return false;
    }
    j += 4;
    loop {
        j = match toks.get(j) {
            Some(t) if t.tok == Tok::Number => j + 1,
            Some(t) if t.is_word("SQLSTATE") => {
                let v = if w(j + 1, "VALUE") { j + 2 } else { j + 1 };
                if !toks.get(v).is_some_and(|t| t.tok == Tok::Str) {
                    return false;
                }
                v + 1
            }
            Some(t) if t.is_word("NOT") => {
                if !w(j + 1, "FOUND") {
                    return false;
                }
                j + 2
            }
            Some(t) if matches!(t.tok, Tok::Word(_) | Tok::Quoted(_)) && !t.is_word("BEGIN") => j + 1,
            _ => return false,
        };
        match toks.get(j) {
            Some(t) if t.is_punct(",") => j += 1,
            _ => return j == i,
        }
    }
}

/// Transaction control among several statements (lower case keyword).
fn tx_keyword(st: &[Token]) -> Option<String> {
    let first = sql::first_keyword(st)?;
    let second = st.iter().filter(|t| !t.is_punct("(")).nth(1).and_then(Token::keyword);
    match first.as_str() {
        "BEGIN" | "COMMIT" | "ROLLBACK" | "END" | "ABORT" | "SAVEPOINT" | "RELEASE" => Some(first.to_ascii_lowercase()),
        "START" if second.as_deref() == Some("TRANSACTION") => Some("start transaction".into()),
        "PREPARE" if second.as_deref() == Some("TRANSACTION") => Some("prepare transaction".into()),
        _ => None,
    }
}

enum Switch {
    None,
    /// Unqualified names now mean tables in this schema (PostgreSQL) / database (MySQL).
    To(String),
    Unknown(String),
}

/// `SET [SESSION|LOCAL] search_path = one_schema` / `TO one_schema` (PostgreSQL), `USE db`
/// (MySQL). Anything else touching the search path can't be followed.
fn name_switch(kind: DbKind, st: &[Token]) -> Switch {
    let words: Vec<&Token> = st.iter().collect();
    let first = sql::first_keyword(st).unwrap_or_default();
    let name = |t: &Token| match &t.tok {
        Tok::Word(w) if kind == DbKind::Postgres => Some(w.to_lowercase()),
        Tok::Word(w) | Tok::Quoted(w) => Some(w.clone()),
        _ => None,
    };
    match (kind, first.as_str()) {
        (DbKind::Mysql, "USE") => match words.as_slice() {
            [_, db] => name(db).map_or(Switch::Unknown("use".into()), Switch::To),
            _ => Switch::Unknown("use".into()),
        },
        (DbKind::Postgres, "SET" | "RESET") => {
            let i = if words.get(1).is_some_and(|t| t.is_word("SESSION") || t.is_word("LOCAL")) { 2 } else { 1 };
            if !words.get(i).is_some_and(|t| t.is_word("search_path")) {
                return Switch::None;
            }
            let kw = format!("{} search_path", first.to_ascii_lowercase());
            if first == "RESET" {
                return Switch::Unknown(kw);
            }
            let to = words.get(i + 1).is_some_and(|t| t.is_punct("=") || t.is_word("TO"));
            match (to, words.get(i + 2..)) {
                (true, Some([schema])) => name(schema).filter(|n| n != "default").map_or(Switch::Unknown(kw), Switch::To),
                _ => Switch::Unknown(kw),
            }
        }
        _ => Switch::None,
    }
}

fn merge(into: &mut Scope, s: Scope) {
    if into.op.is_none() {
        into.op = s.op;
    } else if s.op.is_some() && s.op != into.op {
        into.op = Some(Op::Query);
    }
    for t in s.targets {
        // Exact names: PostgreSQL names were folded already; "T" and t can be two tables.
        if let Some(e) = into
            .targets
            .iter_mut()
            .find(|x| x.name == t.name && x.schema == t.schema)
        {
            if t.effect == Effect::Data {
                e.effect = Effect::Data;
            }
            e.inserted &= t.inserted;
        } else {
            into.targets.push(t);
        }
    }
    if into.rows.is_none() {
        into.rows = s.rows;
        into.sets = s.sets;
    }
    into.cascade |= s.cascade;
    into.replaces |= s.replaces;
    into.if_exists |= s.if_exists;
    into.dropped_objects.extend(s.dropped_objects);
    into.created.extend(s.created);
    into.replaced.extend(s.replaced);
    into.inserts.extend(s.inserts);
    into.dropped_indexes.extend(s.dropped_indexes);
    into.dropped_schemas.extend(s.dropped_schemas);
    into.schemas_cascade |= s.schemas_cascade;
    into.dropped_databases.extend(s.dropped_databases);
    into.calls.extend(s.calls);
    into.calls.sort();
    into.calls.dedup();
    if into.unknown.is_none() {
        into.unknown = s.unknown;
    }
}

fn text(src: &str, from: &Token, to: &Token) -> String {
    src.get(from.start..to.end).unwrap_or_default().trim().to_owned()
}

/// A possibly qualified name starting at `i`: (schema, name, next index).
pub(super) fn qname(kind: DbKind, st: &[Token], i: usize) -> Option<(Option<String>, String, usize)> {
    // PostgreSQL folds unquoted names to lower case; quoted ones are kept as written. MySQL
    // and SQLite compare as the server is set up (see `before::resolve`).
    let raw = |t: &Token| match &t.tok {
        Tok::Word(w) if kind == DbKind::Postgres => Some(w.to_lowercase()),
        Tok::Word(w) | Tok::Quoted(w) => Some(w.clone()),
        _ => None,
    };
    let a = raw(st.get(i)?)?;
    if st.get(i + 1).is_some_and(|t| t.is_punct(".")) {
        let b = raw(st.get(i + 2)?)?;
        // db.schema.table (three parts): keep the last two.
        if st.get(i + 3).is_some_and(|t| t.is_punct(".")) {
            let c = raw(st.get(i + 4)?)?;
            return Some((Some(b), c, i + 5));
        }
        return Some((Some(a), b, i + 3));
    }
    Some((None, a, i + 1))
}

fn depth_at(st: &[Token]) -> Vec<i32> {
    let mut d = 0;
    st.iter()
        .map(|t| {
            if t.is_punct("(") {
                d += 1;
                d
            } else if t.is_punct(")") {
                d -= 1;
                d + 1
            } else {
                d
            }
        })
        .collect()
}

/// Index of the first top-level keyword among `words` at or after `from`.
fn find_top(st: &[Token], depth: &[i32], from: usize, words: &[&str]) -> Option<usize> {
    (from..st.len()).find(|&i| {
        depth.get(i) == Some(&0)
            && st
                .get(i)
                .is_some_and(|t| words.iter().any(|w| t.is_word(w)))
    })
}

fn skip_words(st: &[Token], mut i: usize, words: &[&str]) -> usize {
    while st.get(i).is_some_and(|t| words.iter().any(|w| t.is_word(w))) {
        i += 1;
    }
    i
}

fn target(schema: Option<String>, name: String, effect: Effect) -> Target {
    Target { schema, name, effect, inserted: false }
}

/// What follows the EXPLAIN at the start of `st` with its options, and whether it runs
/// (ANALYZE).
fn explained(st: &[Token]) -> (bool, &[Token]) {
    let mut i = st.iter().position(|t| !t.is_punct("(")).unwrap_or(0) + 1;
    let mut analyze = false;
    if st.get(i).is_some_and(|t| t.is_punct("(")) {
        while i < st.len() && !st.get(i).is_some_and(|t| t.is_punct(")")) {
            // (`("analyze")`: a name in quotes is an option, too.)
            let named = |t: &Token| matches!(&t.tok, Tok::Quoted(w) if w.eq_ignore_ascii_case("analyze") || w.eq_ignore_ascii_case("analyse"));
            if st.get(i).is_some_and(|t| t.is_word("ANALYZE") || t.is_word("ANALYSE") || named(t)) {
                analyze = true;
            }
            i += 1;
        }
        i += 1;
    }
    while st.get(i).is_some_and(|t| {
        ["ANALYZE", "ANALYSE", "VERBOSE", "QUERY", "PLAN", "FORMAT"]
            .iter()
            .any(|w| t.is_word(w))
            || t.is_punct("=")
    }) {
        if st.get(i).is_some_and(|t| t.is_word("ANALYZE") || t.is_word("ANALYSE")) {
            analyze = true;
        }
        i += 1;
        // FORMAT=JSON / FORMAT JSON
        if st.get(i.saturating_sub(1)).is_some_and(|t| t.is_word("FORMAT")) {
            if st.get(i).is_some_and(|t| t.is_punct("=")) {
                i += 1;
            }
            i += 1;
        }
    }
    (analyze, st.get(i..).unwrap_or_default())
}

fn statement(kind: DbKind, src: &str, st: &[Token], how: How) -> Scope {
    let how = How { nest: how.nest.saturating_add(1), ..how };
    if how.nest > MAX_NESTING {
        return Scope { unknown: Some(Unknown::Unreadable), ..Default::default() };
    }
    let mut s = Scope {
        calls: sql::called_functions(st),
        ..Default::default()
    };
    // EXPLAIN in front: only EXPLAIN ANALYZE runs the statement, then what comes after the prefix
    // counts; so does MariaDB's ANALYZE before a statement (ANALYZE TABLE only reads), and the
    // statement after its `SET STATEMENT … FOR`. No server takes a second EXPLAIN; a loop, as a
    // statement may have thousands of them. The whole statement in parentheses
    // (`(WITH d AS (DELETE …) SELECT …)`) is read as without them.
    let mut st = unwrapped(st);
    let mut runs = false;
    let mut prefixed = false;
    let mut prefixes = 0;
    loop {
        prefixes += 1;
        if prefixes > MAX_NESTING {
            s.unknown = Some(Unknown::Unreadable);
            return s;
        }
        match sql::first_keyword(st).as_deref() {
            Some("SET") if how.maria => match set_statement_body(st) {
                Some(body) => {
                    prefixed = true;
                    st = unwrapped(body);
                }
                None => break,
            },
            Some("EXPLAIN") => {
                let (analyze, after) = explained(st);
                runs |= analyze;
                if !runs {
                    return s;
                }
                st = after;
            }
            Some("ANALYZE" | "ANALYSE") => {
                let (_, after) = explained(st);
                if !matches!(sql::first_keyword(after).as_deref(), Some("DELETE" | "UPDATE" | "INSERT" | "REPLACE" | "SELECT" | "WITH" | "VALUES")) {
                    break;
                }
                runs = true;
                st = after;
            }
            _ => break,
        }
    }
    let depth = depth_at(st);
    let Some(first) = sql::first_keyword(st) else {
        if runs || prefixed {
            s.unknown = Some(Unknown::Unreadable);
        }
        return s;
    };
    let lead = st.iter().position(|t| !t.is_punct("(")).unwrap_or(0);
    match first.as_str() {
        "WITH" => {
            // Data-modifying CTEs, then the main statement after the CTE list.
            cte_writes(kind, src, st, &depth, how, &mut s);
            let main = (lead + 1..st.len()).find(|&i| {
                depth.get(i) == Some(&0)
                    && st.get(i).is_some_and(|t| {
                        ["SELECT", "UPDATE", "DELETE", "INSERT", "MERGE", "REPLACE"]
                            .iter()
                            .any(|w| t.is_word(w))
                    })
                    && st.get(i.saturating_sub(1)).is_some_and(|p| p.is_punct(")"))
            });
            if let Some(m) = main {
                let inner = statement(kind, src, st.get(m..).unwrap_or_default(), how);
                let rows_ok = false;
                merge(&mut s, inner);
                if !rows_ok {
                    s.rows = None;
                    s.sets = None;
                }
            }
        }
        "UPDATE" => update(kind, src, st, &depth, lead, &mut s),
        "DELETE" => delete(kind, src, st, &depth, lead, how, &mut s),
        "TRUNCATE" => {
            s.op = Some(Op::Truncate);
            let mut i = skip_words(st, lead + 1, &["TABLE", "ONLY"]);
            while let Some((sc, n, next)) = qname(kind, st, i) {
                s.targets.push(target(sc, n, Effect::Data));
                i = next;
                if st.get(i).is_some_and(|t| t.is_punct("*")) {
                    i += 1;
                }
                if st.get(i).is_some_and(|t| t.is_punct(",")) {
                    i = skip_words(st, i + 1, &["ONLY"]);
                    continue;
                }
                break;
            }
            s.cascade = st.iter().any(|t| t.is_word("CASCADE"));
            if s.targets.is_empty() {
                s.unknown = Some(Unknown::Unreadable);
            }
        }
        "DROP" => drop_stmt(kind, st, lead, &mut s),
        "ALTER" => alter(kind, src, st, &depth, lead, how, &mut s),
        "CREATE" => {
            if let Some(done) = create_replacing(kind, src, st, &depth, lead, how) {
                return done;
            }
            // CREATE [TEMP] TABLE [IF NOT EXISTS] name: remembered (later statements may use it).
            if let Some(ti) = st.iter().position(|t| t.is_word("TABLE")) {
                if !st.iter().take(ti).any(|t| t.is_word("INDEX")) {
                    let i = skip_words(st, ti + 1, &["IF", "NOT", "EXISTS"]);
                    if let Some((_, n, _)) = qname(kind, st, i) {
                        s.created.push(n);
                    }
                }
            }
            // CREATE [UNIQUE] INDEX … ON table: structure only. Everything else creates.
            if let Some(on) = st.iter().position(|t| t.is_word("INDEX")) {
                if let Some(o) = (on..st.len()).find(|&i| st.get(i).is_some_and(|t| t.is_word("ON"))) {
                    let i = skip_words(st, o + 1, &["ONLY"]);
                    if let Some((sc, n, _)) = qname(kind, st, i) {
                        s.op = Some(Op::AlterTable);
                        s.targets.push(target(sc, n, Effect::Structure));
                    }
                }
            }
        }
        "INSERT" | "REPLACE" | "UPSERT" => insert(kind, st, &depth, lead, first.as_str(), &mut s),
        "MERGE" => {
            s.op = Some(Op::Update);
            let i = skip_words(st, lead + 1, &["INTO", "ONLY"]);
            match qname(kind, st, i) {
                Some((sc, n, _)) => s.targets.push(target(sc, n, Effect::Data)),
                None => s.unknown = Some(Unknown::Unreadable),
            }
            // WHEN MATCHED THEN DELETE: ON DELETE rules too.
            s.replaces = st.iter().any(|t| t.is_word("DELETE"));
        }
        "RENAME" => {
            // MySQL RENAME TABLE a TO b: nothing lost.
        }
        "LOAD" => {
            // MySQL LOAD DATA … REPLACE INTO TABLE t overwrites rows.
            if st.iter().any(|t| t.is_word("REPLACE")) {
                if let Some(ti) = st.iter().position(|t| t.is_word("TABLE")) {
                    if let Some((sc, n, _)) = qname(kind, st, ti + 1) {
                        s.op = Some(Op::Import);
                        s.replaces = true;
                        s.targets.push(target(sc, n, Effect::Data));
                    }
                }
            }
        }
        "DO" | "CALL" | "EXECUTE" | "EXEC" | "PREPARE" | "HANDLER" => {
            s.unknown = Some(Unknown::Program { keyword: first.to_ascii_lowercase() });
        }
        // A block of statements run outside a program (MariaDB).
        "BEGIN" | "DECLARE" if how.blocks && mysql_block(st).is_some() => {
            s.unknown = Some(Unknown::Program { keyword: mysql_block(st).unwrap_or_default().to_owned() });
        }
        // PostgreSQL `COPY (query) TO …` runs the query, which may change rows
        // (`COPY (DELETE … RETURNING *) TO …`).
        "COPY" if kind == DbKind::Postgres && st.get(lead + 1).is_some_and(|t| t.is_punct("(")) => {
            let close = (lead + 2..st.len()).find(|&i| st.get(i).is_some_and(|t| t.is_punct(")")) && depth.get(i) == Some(&1)).unwrap_or(st.len());
            let mut inner = statement(kind, src, st.get(lead + 2..close).unwrap_or_default(), how);
            inner.rows = None;
            inner.sets = None;
            merge(&mut s, inner);
        }
        // Reads, session and transaction control, creating things, permissions, maintenance.
        "SELECT" | "VALUES" | "TABLE" | "SHOW" | "DESCRIBE" | "DESC" | "SET" | "RESET"
        | "BEGIN" | "START" | "COMMIT" | "END" | "ROLLBACK" | "SAVEPOINT" | "RELEASE" | "USE"
        | "GRANT" | "REVOKE" | "COMMENT" | "ANALYZE" | "ANALYSE" | "VACUUM" | "REINDEX"
        | "CLUSTER" | "CHECKPOINT" | "LOCK" | "UNLOCK" | "PRAGMA" | "ATTACH" | "DETACH"
        | "LISTEN" | "NOTIFY" | "UNLISTEN" | "DISCARD" | "DEALLOCATE" | "FETCH" | "CLOSE"
        | "DECLARE" | "MOVE" | "COPY" | "REFRESH" | "SECURITY" | "FLUSH" | "OPTIMIZE"
        | "CHECK" | "CHECKSUM" | "REPAIR" | "KILL" | "XA" | "ABORT" => {
            if first == "SELECT" {
                // SELECT … INTO creates a table; nothing lost.
            }
        }
        other => {
            s.unknown = Some(Unknown::Unfamiliar { keyword: other.to_ascii_lowercase() });
        }
    }
    s
}

/// The statement without parentheses around all of it, however many: each opening
/// parenthesis closes at the end, not before (`(SELECT 1) UNION (SELECT 2)` keeps them). Where
/// each closes is found once.
fn unwrapped(st: &[Token]) -> &[Token] {
    let n = st.len();
    if !(st.first().is_some_and(|t| t.is_punct("(")) && st.last().is_some_and(|t| t.is_punct(")"))) {
        return st;
    }
    let mut close = vec![usize::MAX; n];
    let mut open: Vec<usize> = Vec::new();
    for (i, t) in st.iter().enumerate() {
        if t.is_punct("(") {
            open.push(i);
        } else if t.is_punct(")") {
            if let Some(c) = open.pop().and_then(|o| close.get_mut(o)) {
                *c = i;
            }
        }
    }
    let mut w = 0;
    while 2 * w + 2 <= n && st.get(w).is_some_and(|t| t.is_punct("(")) && close.get(w) == Some(&(n - 1 - w)) {
        w += 1;
    }
    st.get(w..n - w).unwrap_or_default()
}

/// `CREATE …` that changes more than it creates; `None`: it only creates (read as before).
/// - MariaDB `CREATE OR REPLACE TABLE t` drops t first, as `DROP TABLE IF EXISTS t` would (t
///   not there: nothing to back up); `CREATE OR REPLACE DATABASE / SCHEMA d` drops d. Not a
///   TEMPORARY table, a view, a routine or anything else.
/// - PostgreSQL `CREATE [TEMP | UNLOGGED] TABLE t AS query` runs the query, which may change
///   rows in its CTEs (`AS WITH d AS (DELETE … RETURNING *) SELECT …`); `AS EXECUTE p` runs a
///   prepared statement, which can't be told.
fn create_replacing(kind: DbKind, src: &str, st: &[Token], depth: &[i32], lead: usize, how: How) -> Option<Scope> {
    let mut s = Scope { calls: sql::called_functions(st), ..Default::default() };
    if how.maria && st.get(lead + 1).is_some_and(|t| t.is_word("OR")) && st.get(lead + 2).is_some_and(|t| t.is_word("REPLACE")) {
        let what = st.get(lead + 3).and_then(Token::keyword)?;
        let i = skip_words(st, lead + 4, &["IF", "NOT", "EXISTS"]);
        s.op = Some(Op::DropTable);
        match (what.as_str(), qname(kind, st, i)) {
            ("TABLE", Some((sc, n, _))) => {
                s.targets.push(target(sc, n.clone(), Effect::Data));
                s.replaced.push(n.clone());
                s.created.push(n);
            }
            ("DATABASE" | "SCHEMA", Some((_, n, _))) => s.dropped_schemas.push(n),
            ("TABLE" | "DATABASE" | "SCHEMA", None) => s.unknown = Some(Unknown::Unreadable),
            _ => return None,
        }
        return Some(s);
    }
    if kind != DbKind::Postgres {
        return None;
    }
    let ti = skip_words(st, lead + 1, &["GLOBAL", "LOCAL", "TEMP", "TEMPORARY", "UNLOGGED"]);
    if !st.get(ti).is_some_and(|t| t.is_word("TABLE")) {
        return None;
    }
    let at = find_top(st, depth, ti + 1, &["AS"])?;
    let query = st.get(at + 1..).unwrap_or_default();
    if sql::first_keyword(query).as_deref() == Some("EXECUTE") {
        s.unknown = Some(Unknown::Program { keyword: "execute".into() });
    } else {
        let mut inner = statement(kind, src, query, how);
        inner.rows = None;
        inner.sets = None;
        merge(&mut s, inner);
    }
    // Remembered, as any table made (later statements may use it).
    if let Some((_, n, _)) = qname(kind, st, skip_words(st, ti + 1, &["IF", "NOT", "EXISTS"])) {
        s.created.push(n);
    }
    Some(s)
}

fn cte_writes(kind: DbKind, src: &str, st: &[Token], depth: &[i32], how: How, s: &mut Scope) {
    // Each `( UPDATE|DELETE|INSERT|MERGE …)` at depth 1 is a data-modifying CTE, and so may be
    // one whose body has CTEs of its own (`a AS (WITH b AS (…) DELETE …)`).
    let mut i = 0;
    while i < st.len() {
        if st.get(i).is_some_and(|t| t.is_punct("(")) && depth.get(i) == Some(&1) {
            if let Some(next) = st.get(i + 1) {
                if ["UPDATE", "DELETE", "INSERT", "MERGE", "WITH"].iter().any(|w| next.is_word(w)) {
                    // Find the matching close paren.
                    let mut j = i + 1;
                    while j < st.len() && !(st.get(j).is_some_and(|t| t.is_punct(")")) && depth.get(j) == Some(&1)) {
                        j += 1;
                    }
                    let body = st.get(i + 1..j).unwrap_or_default();
                    let mut inner = statement(kind, src, body, how);
                    inner.rows = None;
                    inner.sets = None;
                    merge(s, inner);
                    i = j;
                }
            }
        }
        i += 1;
    }
}

fn where_sel(
    kind: DbKind,
    src: &str,
    st: &[Token],
    depth: &[i32],
    from: usize,
) -> Option<RowSel> {
    let w = find_top(st, depth, from, &["WHERE"])?;
    let stop_words: &[&str] = &["ORDER", "LIMIT", "RETURNING", "OFFSET"];
    let end = find_top(st, depth, w + 1, stop_words).unwrap_or(st.len());
    let cond = st.get(w + 1..end)?;
    let (first, last) = (cond.first()?, cond.last()?);
    // Subqueries, parameters, volatile functions or CURRENT OF: not reusable.
    if cond.iter().any(|t| t.is_word("SELECT") || t.is_word("CURRENT") || t.tok == Tok::Param) {
        return None;
    }
    let calls = sql::called_functions(cond);
    if calls.iter().any(|c| VOLATILE.contains(&c.as_str()))
        || cond.iter().any(|t| {
            t.keyword().is_some_and(|k| {
                matches!(k.as_str(), "CURRENT_TIMESTAMP" | "CURRENT_DATE" | "CURRENT_TIME" | "LOCALTIME" | "LOCALTIMESTAMP" | "SYSDATE")
            })
        })
    {
        return None;
    }
    let tail = if end < st.len() && kind != DbKind::Postgres {
        // ORDER BY / LIMIT up to RETURNING.
        let stop = find_top(st, depth, end, &["RETURNING"]).unwrap_or(st.len());
        let t = st.get(end..stop)?;
        if t.is_empty() {
            None
        } else if t.iter().any(|x| x.tok == Tok::Param || x.is_word("SELECT")) {
            return None;
        } else if t.iter().any(|x| x.is_word("LIMIT")) && !t.first().is_some_and(|x| x.is_word("ORDER")) {
            // LIMIT without ORDER BY: which rows is up to the server, maybe not the same twice.
            return None;
        } else {
            Some(text(src, t.first()?, t.last()?))
        }
    } else {
        None
    };
    Some(RowSel {
        alias: None,
        where_sql: text(src, first, last),
        tail,
    })
}

fn update(kind: DbKind, src: &str, st: &[Token], depth: &[i32], lead: usize, s: &mut Scope) {
    s.op = Some(Op::Update);
    let mut i = skip_words(st, lead + 1, &["LOW_PRIORITY", "IGNORE", "ONLY"]);
    if kind == DbKind::Sqlite && st.get(i).is_some_and(|t| t.is_word("OR")) {
        s.replaces = st.get(i + 1).is_some_and(|t| t.is_word("REPLACE"));
        i += 2;
    }
    let set = find_top(st, depth, i, &["SET"]);
    let Some(set) = set else {
        s.unknown = Some(Unknown::Unreadable);
        return;
    };
    let refs = st.get(i..set).unwrap_or_default();
    let names = table_refs(kind, refs);
    if names.is_empty() {
        s.unknown = Some(Unknown::Unreadable);
        return;
    }
    let multi = names.len() > 1;
    for (sc, n) in names {
        s.targets.push(target(sc, n, Effect::Data));
    }
    let has_from = find_top(st, depth, set, &["FROM"]).is_some();
    if !multi {
        s.sets = set_cols(kind, src, st, depth, set);
    }
    if !multi && !has_from {
        s.rows = where_sel(kind, src, st, depth, set).map(|mut r| {
            r.alias = alias_of(kind, refs);
            r
        });
    }
}

/// The assignments after SET. `None`: one that can't be read.
fn set_cols(kind: DbKind, src: &str, st: &[Token], depth: &[i32], set: usize) -> Option<Vec<SetCol>> {
    let end = find_top(st, depth, set + 1, &["WHERE", "FROM", "ORDER", "LIMIT", "RETURNING"]).unwrap_or(st.len());
    let mut out: Vec<SetCol> = Vec::new();
    let mut start = set + 1;
    for i in set + 1..=end {
        if i < end && !(depth.get(i) == Some(&0) && st.get(i).is_some_and(|t| t.is_punct(","))) {
            continue;
        }
        let part = st.get(start..i)?;
        let from = start;
        start = i + 1;
        let name = |t: &Token| match &t.tok {
            Tok::Word(w) if kind == DbKind::Postgres => Some(w.to_lowercase()),
            Tok::Word(w) | Tok::Quoted(w) => Some(w.clone()),
            _ => None,
        };
        if part.first()?.is_punct("(") {
            // `(a, b) = (…)`: the columns; what they become isn't taken apart.
            let close = part.iter().position(|t| t.is_punct(")"))?;
            for t in part.get(1..close)?.iter().filter(|t| !t.is_punct(",")) {
                out.push(SetCol { col: name(t)?, expr: None });
            }
            continue;
        }
        let eq = part.iter().enumerate().position(|(j, t)| depth.get(from + j) == Some(&0) && (t.is_punct("=") || t.is_punct(":=")))?;
        let lhs = part.get(..eq)?;
        // PostgreSQL `col.field` / `col[1]`: the column comes first; MySQL `table.col`: last.
        let t = if kind == DbKind::Postgres { lhs.first()? } else { lhs.last()? };
        let col = name(t)?;
        let rhs = part.get(eq + 1..)?;
        let set_before = |t: &Token| kind == DbKind::Mysql && name(t).is_some_and(|n| out.iter().any(|s| s.col.eq_ignore_ascii_case(&n)));
        let plain = !rhs.is_empty()
            && (lhs.len() == 1 || kind != DbKind::Postgres)
            && sql::called_functions(rhs).is_empty()
            && !rhs.iter().any(|t| {
                t.tok == Tok::Param
                    || t.is_punct("@")
                    || t.is_punct(":=")
                    || set_before(t)
                    || ["SELECT", "DEFAULT", "CURRENT_TIMESTAMP", "CURRENT_DATE", "CURRENT_TIME", "LOCALTIME", "LOCALTIMESTAMP", "SYSDATE"].iter().any(|w| t.is_word(w))
                    || name(t).is_some_and(|n| n.starts_with('@'))
            });
        let expr = if plain { Some(text(src, rhs.first()?, rhs.last()?)) } else { None };
        out.push(SetCol { col, expr });
    }
    Some(out)
}

fn delete(kind: DbKind, src: &str, st: &[Token], depth: &[i32], lead: usize, how: How, s: &mut Scope) {
    s.op = Some(Op::Delete);
    // MariaDB `DELETE HISTORY FROM t [BEFORE SYSTEM_TIME …]`: rows of t's history, which no
    // backup holds.
    if how.maria && st.get(lead + 1).is_some_and(|t| t.is_word("HISTORY")) && st.get(lead + 2).is_some_and(|t| t.is_word("FROM")) {
        match qname(kind, st, lead + 3) {
            Some((sc, n, _)) => {
                let table = sc.as_ref().map_or_else(|| n.clone(), |sc| format!("{sc}.{n}"));
                s.targets.push(target(sc, n, Effect::Data));
                s.unknown = Some(Unknown::History { table });
            }
            None => s.unknown = Some(Unknown::Unreadable),
        }
        return;
    }
    let i = skip_words(st, lead + 1, &["LOW_PRIORITY", "QUICK", "IGNORE"]);
    let from = find_top(st, depth, i, &["FROM"]);
    let Some(from) = from else {
        s.unknown = Some(Unknown::Unreadable);
        return;
    };
    // MySQL `DELETE t1, t2 FROM …`: the targets are before FROM.
    let before = st.get(i..from).unwrap_or_default();
    let using = find_top(st, depth, from, &["USING"]);
    let wh = find_top(st, depth, from, &["WHERE", "ORDER", "LIMIT", "RETURNING"]);
    let multi;
    let mut alias = None;
    if !before.is_empty() {
        for (sc, n) in table_refs(kind, before) {
            s.targets.push(target(sc, n, Effect::Data));
        }
        multi = true;
    } else {
        let end = using.or(wh).unwrap_or(st.len());
        let refs = st.get(skip_words(st, from + 1, &["ONLY"])..end).unwrap_or_default();
        alias = alias_of(kind, refs);
        let names = table_refs(kind, refs);
        multi = names.len() > 1 || refs.iter().any(|t| t.is_word("JOIN"));
        // MySQL `DELETE FROM t1, t2 USING …`: all listed are targets; PostgreSQL USING: only
        // the first is.
        for (sc, n) in names {
            s.targets.push(target(sc, n, Effect::Data));
        }
    }
    if s.targets.is_empty() {
        s.unknown = Some(Unknown::Unreadable);
        return;
    }
    if !multi && using.is_none() {
        s.rows = where_sel(kind, src, st, depth, from).map(|mut r| {
            r.alias = alias;
            r
        });
    }
}

/// The alias after a single table reference (`t AS x`, `t x`).
fn alias_of(kind: DbKind, refs: &[Token]) -> Option<String> {
    let (_, _, next) = qname(kind, refs, skip_words(refs, 0, &["ONLY"]))?;
    let mut i = next;
    if refs.get(i).is_some_and(|t| t.is_punct("*")) {
        i += 1;
    }
    if refs.get(i).is_some_and(|t| t.is_word("AS")) {
        i += 1;
    }
    match &refs.get(i)?.tok {
        Tok::Word(w) | Tok::Quoted(w) => Some(w.clone()),
        _ => None,
    }
}

/// Table names in a FROM-like list: `a`, `a AS x`, `a x`, `a JOIN b ON …`, `a, b`.
fn table_refs(kind: DbKind, refs: &[Token]) -> Vec<(Option<String>, String)> {
    let depth = depth_at(refs);
    let mut out = Vec::new();
    let mut i = 0;
    let mut expect = true;
    while i < refs.len() {
        let t = match refs.get(i) {
            Some(t) => t,
            None => break,
        };
        if depth.get(i) != Some(&0) {
            i += 1;
            continue;
        }
        if t.is_punct(",") || t.is_word("JOIN") {
            expect = true;
            i += 1;
            continue;
        }
        if t.is_word("ON") || t.is_word("USING") {
            expect = false;
            i += 1;
            continue;
        }
        if expect {
            if t.is_word("ONLY") || t.is_word("LATERAL") {
                i += 1;
                continue;
            }
            if t.is_punct("(") {
                // A derived table: not a target.
                expect = false;
                i += 1;
                continue;
            }
            if let Some((sc, n, next)) = qname(kind, refs, i) {
                out.push((sc, n));
                i = next;
                expect = false;
                continue;
            }
        }
        i += 1;
    }
    out
}

fn drop_stmt(kind: DbKind, st: &[Token], lead: usize, s: &mut Scope) {
    let what = st.get(lead + 1).and_then(Token::keyword).unwrap_or_default();
    match what.as_str() {
        "TABLE" | "TABLES" => {
            s.op = Some(Op::DropTable);
            s.if_exists = st.get(lead + 2).is_some_and(|t| t.is_word("IF"));
            let mut i = skip_words(st, lead + 2, &["IF", "EXISTS"]);
            while let Some((sc, n, next)) = qname(kind, st, i) {
                s.targets.push(target(sc, n, Effect::Data));
                i = next;
                if st.get(i).is_some_and(|t| t.is_punct(",")) {
                    i += 1;
                    continue;
                }
                break;
            }
            s.cascade = st.iter().any(|t| t.is_word("CASCADE"));
            if s.targets.is_empty() {
                s.unknown = Some(Unknown::Unreadable);
            }
            // PostgreSQL: a column elsewhere of the table's row type (or of a view on it) goes
            // with CASCADE too; looked up in the catalog from the table.
            if kind == DbKind::Postgres && s.cascade {
                let dropped: Vec<Dropped> = s
                    .targets
                    .iter()
                    .map(|t| Dropped { what: "TABLE".into(), schema: t.schema.clone(), name: t.name.clone(), args: None, members_only: false })
                    .collect();
                s.dropped_objects.extend(dropped);
            }
        }
        "TEMPORARY" => {}
        "INDEX" => {
            let mut i = skip_words(st, lead + 2, &["CONCURRENTLY", "IF", "EXISTS"]);
            while let Some((sc, n, next)) = qname(kind, st, i) {
                s.dropped_indexes.push((sc, n));
                i = next;
                if st.get(i).is_some_and(|t| t.is_punct(",")) {
                    i += 1;
                    continue;
                }
                break;
            }
            // MySQL DROP INDEX i ON t.
            if let Some(on) = st.iter().position(|t| t.is_word("ON")) {
                if let Some((sc, n, _)) = qname(kind, st, on + 1) {
                    s.dropped_indexes.clear();
                    s.op = Some(Op::AlterTable);
                    s.targets.push(target(sc, n, Effect::Structure));
                }
            }
        }
        "SCHEMA" | "DATABASE" => {
            s.op = Some(Op::DropTable);
            let mut i = skip_words(st, lead + 2, &["IF", "EXISTS"]);
            // PostgreSQL `DROP SCHEMA` may name several (`DROP SCHEMA a, "B c" CASCADE`);
            // `DROP DATABASE` and MySQL's `DROP DATABASE / SCHEMA` name one.
            let several = what == "SCHEMA" && kind == DbKind::Postgres;
            loop {
                // PostgreSQL: a database is not a schema of the open one (one of the same name
                // may be there too); MySQL's databases are its schemas.
                match qname(kind, st, i) {
                    Some((_, n, next)) => {
                        if what == "DATABASE" && kind == DbKind::Postgres {
                            s.dropped_databases.push(n);
                        } else {
                            s.dropped_schemas.push(n);
                        }
                        i = next;
                    }
                    None => {
                        s.unknown = Some(Unknown::Unreadable);
                        break;
                    }
                }
                if several && st.get(i).is_some_and(|t| t.is_punct(",")) {
                    i += 1;
                    continue;
                }
                break;
            }
            s.schemas_cascade = several && st.iter().any(|t| t.is_word("CASCADE"));
        }
        // DROP OWNED BY role: whatever the role owns, tables included.
        "OWNED" => {
            s.op = Some(Op::DropTable);
            s.unknown = Some(Unknown::Unfamiliar { keyword: "drop owned".into() });
        }
        // Columns of these types (or using these functions / collations, tables using this
        // access method) go with CASCADE; an extension's own tables (pg_cron's cron.job) go
        // without it too.
        "TYPE" | "DOMAIN" | "FUNCTION" | "PROCEDURE" | "ROUTINE" | "AGGREGATE" | "EXTENSION"
        | "COLLATION" | "ACCESS" | "OPERATOR" | "CAST" | "TEXT" | "CONVERSION" | "LANGUAGE"
            if kind == DbKind::Postgres && (what == "EXTENSION" || st.iter().any(|t| t.is_word("CASCADE"))) =>
        {
            let members_only = !st.iter().any(|t| t.is_word("CASCADE"));
            s.op = Some(Op::DropTable);
            let mut i = lead + 2;
            if what == "TEXT" {
                // TEXT SEARCH CONFIGURATION / DICTIONARY / PARSER / TEMPLATE
                i += 2;
            }
            if what == "ACCESS" {
                if !st.get(i).is_some_and(|t| t.is_word("METHOD")) {
                    s.unknown = Some(Unknown::Unreadable);
                    return;
                }
                i += 1;
            }
            if what == "OPERATOR" || what == "CAST" || what == "LANGUAGE" || what == "TEXT" {
                // Hard to name exactly: whatever depends on it can't be told by name here.
                s.unknown = Some(Unknown::Unfamiliar { keyword: format!("drop {} cascade", what.to_ascii_lowercase()) });
                return;
            }
            i = skip_words(st, i, &["IF", "EXISTS"]);
            while let Some((sc, n, next)) = qname(kind, st, i) {
                i = next;
                let mut args = None;
                if st.get(i).is_some_and(|t| t.is_punct("(")) {
                    let start = i;
                    let mut d = 0;
                    while let Some(t) = st.get(i) {
                        if t.is_punct("(") {
                            d += 1;
                        } else if t.is_punct(")") {
                            d -= 1;
                            if d == 0 {
                                break;
                            }
                        }
                        i += 1;
                    }
                    args = st.get(start..=i).map(|a| a.iter().map(|t| t.name().unwrap_or_else(|| match &t.tok {
                        Tok::Punct(p) => p.clone(),
                        _ => String::new(),
                    })).collect::<Vec<_>>().join(" "));
                    i += 1;
                }
                s.dropped_objects.push(Dropped { what: what.clone(), schema: sc, name: n, args, members_only });
                if st.get(i).is_some_and(|t| t.is_punct(",")) {
                    i += 1;
                    continue;
                }
                break;
            }
            if s.dropped_objects.is_empty() {
                s.unknown = Some(Unknown::Unreadable);
            }
        }
        // Views, functions, sequences, types, roles… without CASCADE: no table data.
        _ => {}
    }
}

fn alter(kind: DbKind, src: &str, st: &[Token], depth: &[i32], lead: usize, how: How, s: &mut Scope) {
    // MariaDB `ALTER [ONLINE] [IGNORE] TABLE`, MySQL 5.6 `ALTER [IGNORE] TABLE`; IGNORE deletes
    // the rows a new unique key or a conversion would refuse.
    let words = if how.maria {
        skip_words(st, lead + 1, &["ONLINE", "IGNORE"])
    } else if how.alter_ignore {
        skip_words(st, lead + 1, &["IGNORE"])
    } else {
        lead + 1
    };
    let ignore = st.get(lead + 1..words).unwrap_or_default().iter().any(|t| t.is_word("IGNORE"));
    if kind == DbKind::Postgres && st.get(lead + 1).is_some_and(|t| t.is_word("TYPE")) {
        return alter_type(kind, st, depth, lead, s);
    }
    if !st.get(words).is_some_and(|t| t.is_word("TABLE")) {
        return;
    }
    s.op = Some(Op::AlterTable);
    let i = skip_words(st, words + 1, &["IF", "EXISTS", "ONLY"]);
    let Some((sc, n, next)) = qname(kind, st, i) else {
        s.unknown = Some(Unknown::Unreadable);
        return;
    };
    // Actions split at top-level commas.
    let mut effect = Effect::Structure;
    let mut start = next;
    let mut j = next;
    let mut actions: Vec<&[Token]> = Vec::new();
    while j <= st.len() {
        let at_end = j == st.len();
        if at_end || (st.get(j).is_some_and(|t| t.is_punct(",")) && depth.get(j) == Some(&0)) {
            if let Some(a) = st.get(start..j) {
                if !a.is_empty() {
                    actions.push(a);
                }
            }
            start = j + 1;
        }
        j += 1;
    }
    for a in &actions {
        let w0 = a.first().and_then(Token::keyword).unwrap_or_default();
        let w1 = a.get(1).and_then(Token::keyword).unwrap_or_default();
        let lossy = match w0.as_str() {
            "ADD" | "RENAME" | "OWNER" | "ENABLE" | "DISABLE" | "FORCE" | "NO" | "SET"
            | "RESET" | "CLUSTER" | "INHERIT" | "VALIDATE" | "REPLICA" | "OF" | "NOT"
            | "ATTACH" | "COMMENT" | "AUTO_INCREMENT" | "ENGINE" | "ROW_FORMAT" | "KEY_BLOCK_SIZE"
            | "ALGORITHM" | "LOCK" | "ORDER" | "ALTER" => {
                // ALTER COLUMN … TYPE / SET DATA TYPE rewrites values.
                w0 == "ALTER"
                    && a.iter().any(|t| t.is_word("TYPE"))
                    || (w0 == "SET" && w1 == "DATA")
            }
            "DROP" => {
                // DROP CONSTRAINT / INDEX / KEY / PRIMARY / FOREIGN / CHECK / DEFAULT: no data
                // lost; DROP [COLUMN] x: lost.
                !matches!(
                    w1.as_str(),
                    "CONSTRAINT" | "INDEX" | "KEY" | "PRIMARY" | "FOREIGN" | "CHECK" | "DEFAULT"
                        | "NOT" | "IDENTITY" | "EXPRESSION"
                )
            }
            "MODIFY" | "CHANGE" | "CONVERT" | "DETACH" | "TRUNCATE" | "DISCARD" | "IMPORT"
            | "EXCHANGE" | "REORGANIZE" | "COALESCE" | "REMOVE" | "PARTITION" => true,
            _ => true,
        };
        if lossy || (kind == DbKind::Mysql && engine_loses_rows(src, a)) {
            effect = Effect::Data;
        }
    }
    if ignore {
        effect = Effect::Data;
    }
    s.targets.push(target(sc, n, effect));
}

/// MySQL / MariaDB: an action of `ALTER TABLE` that moves the table to an engine which may not
/// keep its rows (BLACKHOLE keeps none, MEMORY loses them on restart, CSV, FEDERATED, MERGE… and
/// any engine not known here). Only the engines that keep the rows as they are don't count.
/// Table options follow one another without commas, `=` optional (`ROW_FORMAT=DYNAMIC
/// ENGINE=BLACKHOLE`, `COMMENT 'c' ENGINE BLACKHOLE`), so the whole action is read: `ENGINE`
/// outside parentheses in an action of table options (`ENGINE x`, `ENGINE = x`, `ENGINE 'x'`),
/// or followed by `=` in any other (a column named `engine` is not an option).
fn engine_loses_rows(src: &str, a: &[Token]) -> bool {
    const KEEP: [&str; 7] = ["INNODB", "MYISAM", "ARIA", "ROCKSDB", "ARCHIVE", "NDB", "NDBCLUSTER"];
    const OPTIONS: [&str; 34] = [
        "ENGINE", "COMMENT", "ROW_FORMAT", "AUTO_INCREMENT", "KEY_BLOCK_SIZE", "CHARACTER", "CHARSET", "DEFAULT", "COLLATE",
        "AVG_ROW_LENGTH", "CHECKSUM", "TABLE_CHECKSUM", "COMPRESSION", "CONNECTION", "DATA", "INDEX", "DELAY_KEY_WRITE",
        "ENCRYPTION", "INSERT_METHOD", "MAX_ROWS", "MIN_ROWS", "PACK_KEYS", "PASSWORD", "STATS_AUTO_RECALC",
        "STATS_PERSISTENT", "STATS_SAMPLE_PAGES", "TABLESPACE", "UNION", "PAGE_CHECKSUM", "PAGE_COMPRESSED",
        "PAGE_COMPRESSION_LEVEL", "TRANSACTIONAL", "AUTOEXTEND_SIZE", "ENGINE_ATTRIBUTE",
    ];
    let options = a.first().and_then(Token::keyword).is_some_and(|w| OPTIONS.contains(&w.as_str()));
    let mut depth = 0i32;
    for (k, t) in a.iter().enumerate() {
        if t.is_punct("(") {
            depth += 1;
        } else if t.is_punct(")") {
            depth -= 1;
        }
        let eq = a.get(k + 1).is_some_and(|n| n.is_punct("="));
        if depth != 0 || !t.is_word("ENGINE") || !(options || eq) {
            continue;
        }
        let name = match a.get(if eq { k + 2 } else { k + 1 }).map(|n| &n.tok) {
            Some(Tok::Word(w) | Tok::Quoted(w)) => w.clone(),
            Some(Tok::Str) => {
                let v = a.get(if eq { k + 2 } else { k + 1 }).and_then(|n| src.get(n.start..n.end)).unwrap_or_default();
                v.trim_matches(|c| c == '\'' || c == '"').to_owned()
            }
            _ => String::new(),
        };
        if !KEEP.iter().any(|e| name.eq_ignore_ascii_case(e)) {
            return true;
        }
    }
    false
}

/// The actions of an ALTER at `from`, split at the commas outside parentheses.
fn actions<'t>(st: &'t [Token], depth: &[i32], from: usize) -> Vec<&'t [Token]> {
    let mut out = Vec::new();
    let mut start = from;
    for j in from..=st.len() {
        if j == st.len() || (st.get(j).is_some_and(|t| t.is_punct(",")) && depth.get(j) == Some(&0)) {
            if let Some(a) = st.get(start..j).filter(|a| !a.is_empty()) {
                out.push(a);
            }
            start = j + 1;
        }
    }
    out
}

/// PostgreSQL `ALTER TYPE x DROP ATTRIBUTE b` / `ALTER ATTRIBUTE b [SET DATA] TYPE …`: the values
/// of that field go, or are converted, in every column of type x (also arrays of it, and x inside
/// another composite type) and in tables made `OF x` (with CASCADE). Their tables are looked up
/// in the catalog, as for `DROP TYPE x CASCADE`. Adding an attribute, renaming, enum values: no
/// value changes.
fn alter_type(kind: DbKind, st: &[Token], depth: &[i32], lead: usize, s: &mut Scope) {
    let Some((sc, n, next)) = qname(kind, st, lead + 2) else {
        return;
    };
    let changes = actions(st, depth, next).iter().any(|a| {
        let w = |i: usize| a.get(i).and_then(Token::keyword).unwrap_or_default();
        (w(0) == "DROP" && w(1) == "ATTRIBUTE") || (w(0) == "ALTER" && w(1) == "ATTRIBUTE" && a.iter().any(|t| t.is_word("TYPE")))
    });
    if changes {
        s.op = Some(Op::AlterTable);
        s.dropped_objects.push(Dropped { what: "TYPE".into(), schema: sc, name: n, args: None, members_only: false });
    }
}

fn insert(kind: DbKind, st: &[Token], depth: &[i32], lead: usize, first: &str, s: &mut Scope) {
    // Plain INSERT adds rows; overwriting forms back up the table.
    let overwrites = first == "REPLACE"
        || first == "UPSERT"
        || st.get(lead + 1).is_some_and(|t| t.is_word("OR"))
            && st.get(lead + 2).is_some_and(|t| t.is_word("REPLACE"))
        || find_top(st, depth, lead, &["DUPLICATE"]).is_some()
        || (0..st.len()).any(|i| {
            depth.get(i) == Some(&0)
                && st.get(i).is_some_and(|t| t.is_word("DO"))
                && st.get(i + 1).is_some_and(|t| t.is_word("UPDATE"))
        });
    if !overwrites {
        if kind == DbKind::Sqlite {
            let into = st.iter().position(|t| t.is_word("INTO"));
            s.inserts.extend(into.and_then(|p| qname(kind, st, p + 1)).map(|(sc, n, _)| (sc, n)));
        }
        return;
    }
    s.replaces = first == "REPLACE"
        || st.get(lead + 1).is_some_and(|t| t.is_word("OR"))
            && st.get(lead + 2).is_some_and(|t| t.is_word("REPLACE"));
    let _ = kind;
    s.op = Some(Op::Update);
    let into = st.iter().position(|t| t.is_word("INTO"));
    let i = match into {
        Some(p) => p + 1,
        None => skip_words(st, lead + 1, &["OR", "REPLACE", "LOW_PRIORITY", "DELAYED"]),
    };
    match qname(kind, st, i) {
        Some((sc, n, _)) => {
            let inserted = first == "INSERT" && !st.iter().any(|t| t.is_word("DELETE") || t.is_word("MERGE") || t.is_word("WITH"));
            s.targets.push(Target { inserted, ..target(sc, n, Effect::Data) });
        }
        None => s.unknown = Some(Unknown::Unreadable),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    /// MySQL runs what is inside `/*!…*/`, so it is read like the rest.
    /// mysqldump's `SET`s change nothing; a change inside one is a change; one that can't be
    /// read for sure (a comment inside, left open) is unknown.
    #[test]
    fn versioned_comments_are_read() {
        let names = |sql: &str| analyze(DbKind::Mysql, sql).targets.iter().map(|t| t.name.clone()).collect::<Vec<_>>();
        for sql in ["/*!40101 SET NAMES utf8mb4 */", "/*!40014 SET @OLD_FOREIGN_KEY_CHECKS=@@FOREIGN_KEY_CHECKS, FOREIGN_KEY_CHECKS=0 */", "/*!50503 SET character_set_client = utf8mb4 */"] {
            assert!(analyze(DbKind::Mysql, sql).harmless(), "{sql}");
        }
        assert_eq!(names("/*!50000 DELETE FROM t */"), ["t"]);
        assert_eq!(names("/*M!100100 UPDATE t SET a = 1 */"), ["t"]);
        assert_eq!(names("SELECT 1 /*!; DELETE FROM t */"), ["t"]);
        assert_eq!(names("DELETE FROM t /*!50000 WHERE id = 1 */"), ["t"]);
        // A string with the markers in it is a string.
        assert!(analyze(DbKind::Mysql, "SELECT '/*!50000 DELETE FROM t */'").harmless());
        for sql in ["/*!50000 DELETE FROM t", "/*!50000 DELETE /* x */ FROM t */", "/*!50000 /*!50000 DELETE FROM t */ */"] {
            assert_eq!(analyze(DbKind::Mysql, sql).unknown, Some(Unknown::Unreadable), "{sql}");
        }
        // Only MySQL: elsewhere it is a comment as before.
        assert!(analyze(DbKind::Postgres, "/*!50000 DELETE FROM t */ SELECT 1").harmless());
    }

    /// 1.15.0: the columns an UPDATE sets, and what they become when that can be
    /// worked out again from the row as it was.
    #[test]
    fn set_columns() {
        use DbKind::{Mysql, Postgres, Sqlite};
        let sets = |kind, sql: &str| -> Option<Vec<(String, Option<String>)>> { analyze(kind, sql).sets.map(|v| v.into_iter().map(|c| (c.col, c.expr)).collect()) };
        let c = |n: &str, e: Option<&str>| (n.to_owned(), e.map(str::to_owned));
        assert_eq!(sets(Postgres, "UPDATE t SET ID = id + 100, \"Na,me\" = 'a, b' WHERE id = 1"), Some(vec![c("id", Some("id + 100")), c("Na,me", Some("'a, b'"))]));
        assert_eq!(sets(Sqlite, "UPDATE t SET id = 5"), Some(vec![c("id", Some("5"))]));
        // Can't be worked out again: the column is still named.
        for e in ["nextval('s')", "(SELECT max(id) FROM t)", "DEFAULT", "$1", "CURRENT_TIMESTAMP"] {
            assert_eq!(sets(Postgres, &format!("UPDATE t SET id = {e} WHERE id = 1")), Some(vec![c("id", None)]), "{e}");
        }
        assert_eq!(sets(Postgres, "UPDATE t SET (a, b) = (1, 2) WHERE id = 1"), Some(vec![c("a", None), c("b", None)]));
        // MySQL: assignments run left to right, a column set before has its new value.
        assert_eq!(sets(Mysql, "UPDATE t SET a = 2, id = a + 1 WHERE id = 1"), Some(vec![c("a", Some("2")), c("id", None)]));
        assert_eq!(sets(Mysql, "UPDATE t SET t.id = @x := 3 WHERE id = 1").map(|v| v[0].clone()), Some(c("id", None)));
        // Not an UPDATE: no columns.
        assert_eq!(sets(Postgres, "DELETE FROM t WHERE id = 1"), None);
    }

    /// Transaction control among several statements, and search path /
    /// current database switches.
    #[test]
    fn several_statements() {
        use DbKind::{Mysql, Postgres};
        let s = analyze(Postgres, "COMMIT; DELETE FROM t WHERE id = 1");
        assert_eq!(s.unknown, Some(Unknown::Transaction { keyword: "commit".into() }));
        let s = analyze(Postgres, "DELETE FROM t; BEGIN; UPDATE u SET x = 1; COMMIT");
        assert!(matches!(s.unknown, Some(Unknown::Transaction { .. })), "{s:?}");
        // Reads with transaction control: nothing to back up, nothing unknown.
        assert!(analyze(Postgres, "BEGIN; SELECT 1; COMMIT").harmless());
        // One statement alone is as before.
        assert_eq!(analyze(Postgres, "COMMIT").unknown, None);
        let s = analyze(Postgres, "SET search_path = public; DELETE FROM t WHERE id = 1");
        assert_eq!(s.unknown, None);
        assert_eq!(names(&s), ["public.t:Data"]);
        let s = analyze(Postgres, "SET search_path TO \"Other\"; DELETE FROM t; DELETE FROM keep.u");
        assert_eq!(names(&s), ["Other.t:Data", "keep.u:Data"]);
        let s = analyze(Postgres, "DELETE FROM a; SET SESSION search_path = s2; DELETE FROM b");
        assert_eq!(names(&s), ["a:Data", "s2.b:Data"], "only the statements after it");
        for sql in ["SET search_path = s1, public; DELETE FROM t", "RESET search_path; DELETE FROM t", "SET search_path = 's1'; DELETE FROM t", "SET search_path TO DEFAULT; DELETE FROM t"] {
            assert!(matches!(analyze(Postgres, sql).unknown, Some(Unknown::NameContext { .. })), "{sql}");
        }
        let s = analyze(Mysql, "USE other; DELETE FROM t WHERE id = 1");
        assert_eq!(s.unknown, None);
        assert_eq!(names(&s), ["other.t:Data"]);
    }

    fn names(s: &Scope) -> Vec<String> {
        s.targets
            .iter()
            .map(|t| match &t.schema {
                Some(sc) => format!("{sc}.{}:{:?}", t.name, t.effect),
                None => format!("{}:{:?}", t.name, t.effect),
            })
            .collect()
    }

    #[test]
    fn updates_and_deletes() {
        let s = analyze(DbKind::Postgres, "UPDATE public.orders SET x = 1 WHERE id = 5 RETURNING *");
        assert_eq!(names(&s), ["public.orders:Data"]);
        assert_eq!(s.rows.as_ref().unwrap().where_sql, "id = 5");
        let s = analyze(DbKind::Postgres, "update orders set x = 1");
        assert!(s.rows.is_none() && s.targets.len() == 1);
        let s = analyze(DbKind::Postgres, "UPDATE orders AS o SET x = 1 WHERE o.id = 2");
        assert_eq!(s.rows.unwrap().alias.as_deref(), Some("o"));
        let s = analyze(DbKind::Postgres, "DELETE FROM orders o WHERE o.id = 2");
        assert_eq!(s.rows.unwrap().alias.as_deref(), Some("o"));
        let s = analyze(DbKind::Postgres, "UPDATE orders o SET x = 1 FROM users u WHERE u.id = o.uid");
        assert_eq!(names(&s), ["orders:Data"]);
        assert!(s.rows.is_none());
        let s = analyze(DbKind::Mysql, "UPDATE a JOIN b ON a.id = b.id SET a.x = b.y WHERE b.z = 1");
        assert_eq!(names(&s), ["a:Data", "b:Data"]);
        assert!(s.rows.is_none());
        let s = analyze(DbKind::Mysql, "UPDATE `t` SET v = 2 WHERE k > 3 ORDER BY k DESC LIMIT 10");
        let r = s.rows.unwrap();
        assert_eq!(r.where_sql, "k > 3");
        assert_eq!(r.tail.as_deref(), Some("ORDER BY k DESC LIMIT 10"));
        let s = analyze(DbKind::Postgres, "DELETE FROM t WHERE created < now()");
        assert!(s.rows.is_none(), "volatile function");
        let s = analyze(DbKind::Postgres, "DELETE FROM t WHERE id IN (SELECT id FROM t2)");
        assert!(s.rows.is_none(), "subquery");
        let s = analyze(DbKind::Postgres, "DELETE FROM t WHERE id = $1");
        assert!(s.rows.is_none(), "parameter");
        let s = analyze(DbKind::Mysql, "DELETE t1, t2 FROM t1 JOIN t2 ON t1.id = t2.id WHERE t1.x = 1");
        assert_eq!(names(&s), ["t1:Data", "t2:Data"]);
        let s = analyze(DbKind::Postgres, "DELETE FROM t USING u WHERE t.id = u.id");
        assert_eq!(names(&s), ["t:Data"]);
        assert!(s.rows.is_none());
        let s = analyze(DbKind::Sqlite, "UPDATE OR REPLACE \"My Table\" SET a = 1 WHERE b = 'x;y'");
        assert_eq!(names(&s), ["My Table:Data"]);
        assert_eq!(s.rows.unwrap().where_sql, "b = 'x;y'");
    }

    #[test]
    fn ddl_and_truncate() {
        assert_eq!(names(&analyze(DbKind::Postgres, "TRUNCATE TABLE a, ONLY b CASCADE")), ["a:Data", "b:Data"]);
        assert!(analyze(DbKind::Postgres, "TRUNCATE a CASCADE").cascade);
        assert_eq!(names(&analyze(DbKind::Mysql, "DROP TABLE IF EXISTS x, y")), ["x:Data", "y:Data"]);
        assert!(analyze(DbKind::Postgres, "DROP VIEW v").harmless());
        assert_eq!(names(&analyze(DbKind::Postgres, "ALTER TABLE t ADD COLUMN c int")), ["t:Structure"]);
        assert_eq!(names(&analyze(DbKind::Postgres, "ALTER TABLE t DROP COLUMN c")), ["t:Data"]);
        assert_eq!(names(&analyze(DbKind::Postgres, "ALTER TABLE t DROP CONSTRAINT k")), ["t:Structure"]);
        assert_eq!(names(&analyze(DbKind::Postgres, "ALTER TABLE t ALTER COLUMN c TYPE text")), ["t:Data"]);
        assert_eq!(names(&analyze(DbKind::Mysql, "ALTER TABLE t MODIFY c varchar(3)")), ["t:Data"]);
        assert_eq!(names(&analyze(DbKind::Postgres, "CREATE INDEX i ON s.t (c)")), ["s.t:Structure"]);
        assert!(analyze(DbKind::Postgres, "CREATE TABLE z (a int)").harmless());
        assert_eq!(analyze(DbKind::Postgres, "DROP SCHEMA app CASCADE").dropped_schemas, ["app"]);
    }

    /// PostgreSQL `DROP SCHEMA` names any number of schemas, each dropped; CASCADE is noted for
    /// what other schemas use from them. `DROP DATABASE` (and MySQL's `DROP SCHEMA`) name one.
    #[test]
    fn every_schema_dropped_is_read() {
        let s = analyze(DbKind::Postgres, "DROP SCHEMA IF EXISTS a, \"B c\", d CASCADE");
        assert_eq!((s.dropped_schemas.as_slice(), s.schemas_cascade), (["a".to_owned(), "B c".to_owned(), "d".to_owned()].as_slice(), true));
        let s = analyze(DbKind::Postgres, "drop schema a, b restrict");
        assert_eq!((s.dropped_schemas.as_slice(), s.schemas_cascade), (["a".to_owned(), "b".to_owned()].as_slice(), false));
        assert_eq!(analyze(DbKind::Postgres, "DROP SCHEMA a, ").unknown, Some(Unknown::Unreadable));
        let s = analyze(DbKind::Mysql, "DROP DATABASE shop");
        assert_eq!((s.dropped_schemas.as_slice(), s.schemas_cascade), (["shop".to_owned()].as_slice(), false));
        // Several statements read as one keep it.
        let s = analyze(DbKind::Postgres, "DROP SCHEMA a; DROP SCHEMA b CASCADE");
        assert_eq!((s.dropped_schemas.as_slice(), s.schemas_cascade), (["a".to_owned(), "b".to_owned()].as_slice(), true));
    }

    /// PostgreSQL `DROP EXTENSION` takes the extension's own tables with or without CASCADE;
    /// `DROP ACCESS METHOD … CASCADE` the tables using it. Without CASCADE an access method
    /// in use can't be dropped: nothing.
    #[test]
    fn extensions_and_access_methods_dropped() {
        let objs = |sql: &str| analyze(DbKind::Postgres, sql).dropped_objects.iter().map(|d| (d.what.clone(), d.name.clone(), d.members_only)).collect::<Vec<_>>();
        let ext = |n: &str, members_only: bool| ("EXTENSION".to_owned(), n.to_owned(), members_only);
        assert_eq!(objs("DROP EXTENSION pg_cron"), [ext("pg_cron", true)]);
        assert_eq!(objs("drop extension if exists hstore, \"Odd\" restrict"), [ext("hstore", true), ext("Odd", true)]);
        assert_eq!(objs("DROP EXTENSION IF EXISTS hstore CASCADE"), [ext("hstore", false)]);
        assert_eq!(objs("DROP ACCESS METHOD heap2 CASCADE"), [("ACCESS".to_owned(), "heap2".to_owned(), false)]);
        assert_eq!(objs("DROP ACCESS METHOD IF EXISTS heap2, h3 CASCADE").len(), 2);
        assert!(objs("DROP ACCESS METHOD heap2").is_empty());
        assert!(analyze(DbKind::Postgres, "DROP ACCESS METHOD heap2").harmless());
        assert_eq!(analyze(DbKind::Postgres, "DROP ACCESS heap2 CASCADE").unknown, Some(Unknown::Unreadable));
        // MySQL has no extensions.
        assert!(analyze(DbKind::Mysql, "DROP EXTENSION x").dropped_objects.is_empty());
        // DROP TABLE … CASCADE: each table, for what uses its row type.
        let s = analyze(DbKind::Postgres, "DROP TABLE IF EXISTS a, s.b CASCADE");
        assert_eq!(names(&s), ["a:Data", "s.b:Data"]);
        assert_eq!(
            s.dropped_objects.iter().map(|d| (d.what.as_str(), d.schema.as_deref(), d.name.as_str())).collect::<Vec<_>>(),
            [("TABLE", None, "a"), ("TABLE", Some("s"), "b")]
        );
        assert!(analyze(DbKind::Postgres, "DROP TABLE a").dropped_objects.is_empty());
        assert!(analyze(DbKind::Mysql, "DROP TABLE a CASCADE").dropped_objects.is_empty());
    }

    /// MySQL / MariaDB `ALTER TABLE … ENGINE=`: to an engine that keeps the rows as they are
    /// (InnoDB, MyISAM, Aria, RocksDB, ARCHIVE, NDB), the structure only, as before; to any
    /// other (BLACKHOLE keeps none) or one not known here, the whole table. The option is found
    /// anywhere in the action, written any way; a column named `engine` is not it.
    #[test]
    fn mysql_engines_that_may_not_keep_rows() {
        for sql in [
            "ALTER TABLE t ENGINE=InnoDB",
            "ALTER TABLE t ENGINE = innodb",
            "ALTER TABLE t ENGINE MyISAM",
            "ALTER TABLE t ENGINE='Aria'",
            "ALTER TABLE t ENGINE=RocksDB, ALGORITHM=COPY",
            "ALTER TABLE t ENGINE=ARCHIVE",
            "ALTER TABLE t ENGINE=NDBCLUSTER",
            "ALTER TABLE t ROW_FORMAT=DYNAMIC ENGINE=InnoDB",
            "ALTER TABLE t ADD COLUMN engine VARCHAR(10)",
            "ALTER TABLE t ADD COLUMN engine VARCHAR(10) DEFAULT 'x', ADD CHECK (engine = 'BLACKHOLE')",
            "ALTER TABLE t RENAME COLUMN engine TO kind",
            "ALTER TABLE t ADD COLUMN x INT AFTER engine",
            "ALTER TABLE t ADD INDEX engine (v)",
            "ALTER TABLE t ORDER BY engine",
            "ALTER TABLE t COMMENT 'engine' ENGINE=InnoDB",
        ] {
            assert_eq!(names(&analyze(DbKind::Mysql, sql)), ["t:Structure"], "{sql}");
        }
        for sql in [
            "ALTER TABLE t ENGINE=BLACKHOLE",
            "ALTER TABLE t ENGINE = blackhole",
            "ALTER TABLE t ENGINE BLACKHOLE",
            "ALTER TABLE t ENGINE='BLACKHOLE'",
            "ALTER TABLE t ENGINE=\"BLACKHOLE\"",
            "ALTER TABLE t ENGINE=MEMORY",
            "ALTER TABLE t ENGINE=CSV",
            "ALTER TABLE t ENGINE=FEDERATED",
            "ALTER TABLE t ENGINE=MRG_MyISAM",
            "ALTER TABLE t ENGINE=SomethingNew",
            "ALTER TABLE t ROW_FORMAT=DYNAMIC ENGINE=BLACKHOLE",
            "ALTER TABLE t COMMENT 'c' ENGINE BLACKHOLE",
            "ALTER TABLE t DEFAULT CHARSET=utf8mb4 ENGINE MEMORY",
            "ALTER TABLE t ADD COLUMN engine INT, ENGINE=BLACKHOLE",
        ] {
            assert_eq!(names(&analyze(DbKind::Mysql, sql)), ["t:Data"], "{sql}");
        }
        // Not a MySQL option elsewhere: as before.
        assert_eq!(names(&analyze(DbKind::Postgres, "ALTER TABLE t ADD COLUMN engine text")), ["t:Structure"]);
    }

    /// PostgreSQL `DROP DATABASE` names another database, not a schema of the open one (whose
    /// tables were looked for, found none, and nothing was asked); MySQL's databases are schemas.
    #[test]
    fn a_postgres_database_is_not_a_schema() {
        for (sql, name) in [
            ("DROP DATABASE b", "b"),
            ("DROP DATABASE IF EXISTS b WITH (FORCE)", "b"),
            ("drop database \"Shop\"", "Shop"),
            ("DROP DATABASE IF EXISTS Shop", "shop"),
        ] {
            let s = analyze(DbKind::Postgres, sql);
            assert_eq!((s.dropped_databases.as_slice(), s.dropped_schemas.len()), ([name.to_owned()].as_slice(), 0), "{sql}");
            assert!(!s.harmless(), "{sql}");
        }
        assert_eq!(analyze(DbKind::Postgres, "DROP SCHEMA b").dropped_databases.len(), 0);
        let s = analyze(DbKind::Mysql, "DROP DATABASE b");
        assert_eq!((s.dropped_schemas.as_slice(), s.dropped_databases.len()), (["b".to_owned()].as_slice(), 0));
    }

    #[test]
    fn inserts_ctes_explain_and_unknowns() {
        assert!(analyze(DbKind::Postgres, "INSERT INTO t VALUES (1)").harmless());
        assert_eq!(names(&analyze(DbKind::Postgres, "INSERT INTO t VALUES (1) ON CONFLICT (id) DO UPDATE SET v = 2")), ["t:Data"]);
        assert_eq!(names(&analyze(DbKind::Mysql, "INSERT INTO t VALUES (1) ON DUPLICATE KEY UPDATE v = 2")), ["t:Data"]);
        assert_eq!(names(&analyze(DbKind::Mysql, "REPLACE INTO t VALUES (1)")), ["t:Data"]);
        assert_eq!(names(&analyze(DbKind::Sqlite, "INSERT OR REPLACE INTO t VALUES (1)")), ["t:Data"]);
        let s = analyze(DbKind::Postgres, "WITH d AS (DELETE FROM a WHERE x = 1 RETURNING *) SELECT * FROM d");
        assert_eq!(names(&s), ["a:Data"]);
        assert!(s.rows.is_none());
        assert!(analyze(DbKind::Postgres, "EXPLAIN SELECT 1").harmless());
        assert!(analyze(DbKind::Postgres, "EXPLAIN DELETE FROM t").harmless());
        assert_eq!(names(&analyze(DbKind::Postgres, "EXPLAIN ANALYZE DELETE FROM t")), ["t:Data"]);
        assert_eq!(names(&analyze(DbKind::Postgres, "EXPLAIN (ANALYZE, FORMAT JSON) DELETE FROM t")), ["t:Data"]);
        // 1.15.2: the option in quotes; MariaDB's ANALYZE before a statement runs it.
        assert_eq!(names(&analyze(DbKind::Postgres, "EXPLAIN (\"analyze\") DELETE FROM t")), ["t:Data"]);
        assert_eq!(names(&analyze(DbKind::Postgres, "EXPLAIN (\"ANALYZE\", format json) UPDATE t SET a = 1")), ["t:Data"]);
        for sql in ["DELETE FROM t", "UPDATE t SET a = 1", "INSERT INTO t SELECT * FROM t ON DUPLICATE KEY UPDATE a = 1", "REPLACE INTO t VALUES (1)", "INSERT INTO t VALUES (1)"] {
            let plain = analyze(DbKind::Mysql, sql);
            for prefix in ["ANALYZE ", "analyze format=json ", "ANALYZE ANALYZE "] {
                let s = analyze(DbKind::Mysql, &format!("{prefix}{sql}"));
                assert_eq!((names(&s), s.harmless()), (names(&plain), plain.harmless()), "{prefix}{sql}");
            }
            assert!(sql.starts_with("INSERT INTO t VALUES") || !plain.harmless(), "{sql}");
        }
        assert!(analyze(DbKind::Mysql, "ANALYZE SELECT * FROM t").harmless());
        for sql in ["ANALYZE TABLE t", "ANALYZE NO_WRITE_TO_BINLOG TABLE t", "ANALYZE LOCAL TABLE t PERSISTENT FOR ALL"] {
            assert!(analyze(DbKind::Mysql, sql).harmless(), "{sql}");
        }
        for sql in ["ANALYZE t", "ANALYZE VERBOSE t", "ANALYZE (VERBOSE) t", "ANALYZE"] {
            assert!(analyze(DbKind::Postgres, sql).harmless(), "{sql}");
        }
        // The prefix again and again (once a stack overflow): what it ends in still counts, up
        // to 31 prefixes; more are asked about (2.0.0; 1.18.0 read on through any number).
        for prefix in ["EXPLAIN ANALYZE ", "EXPLAIN (ANALYZE, FORMAT JSON) ", "explain (analyze) explain verbose ", "EXPLAIN ANALYZE FORMAT=JSON "] {
            for kind in [DbKind::Postgres, DbKind::Mysql] {
                for n in [2, 15] {
                    let sql = format!("{}DELETE FROM t", prefix.repeat(n));
                    assert_eq!(names(&analyze(kind, &sql)), ["t:Data"], "{prefix} × {n}");
                }
                assert!(analyze(kind, &format!("{}SELECT 1", prefix.repeat(15))).harmless());
                for sql in [format!("{}DELETE FROM t", prefix.repeat(2000)), format!("{}SELECT 1", prefix.repeat(2000))] {
                    assert_eq!(analyze(kind, &sql).unknown, Some(Unknown::Unreadable), "{prefix} × 2000");
                }
                assert!(!analyze(kind, &prefix.repeat(2000)).harmless(), "{prefix}");
                // (Too long to read at all.)
                assert!(!analyze(kind, &format!("{}SELECT 1", prefix.repeat(100_000))).harmless());
            }
        }
        assert!(matches!(analyze(DbKind::Postgres, "DO $$ BEGIN DELETE FROM t; END $$").unknown, Some(Unknown::Program { .. })));
        assert!(matches!(analyze(DbKind::Mysql, "CALL cleanup()").unknown, Some(Unknown::Program { .. })));
        assert!(matches!(analyze(DbKind::Postgres, "FROBNICATE t").unknown, Some(Unknown::Unfamiliar { .. })));
        assert!(matches!(analyze(DbKind::Postgres, "SELECT 'unterminated").unknown, Some(Unknown::Unreadable)));
        assert!(analyze(DbKind::Postgres, "SELECT my_cleanup()").calls.contains(&"my_cleanup".to_string()));
        assert!(analyze(DbKind::Postgres, "-- DELETE FROM t\nSELECT 1").harmless());
    }

    /// Read as once the server said where each definition ends (MySQL `BEGIN … END`): what
    /// the reading here lets through to be asked about. Without that, such a text is read as
    /// before ([`mysql_block_bodies_wait_for_the_server`]).
    fn confirmed(kind: DbKind, sql: &str) -> Scope {
        read(kind, sql).scope(Some(SERVER), true)
    }

    /// A server, as the driver gives its version (which executable comments it reads).
    const SERVER: &str = "MySQL 8.4.3";

    /// What [`Text::to_confirm`] asks a server of [`SERVER`] about.
    fn to_confirm(kind: DbKind, sql: &str) -> Option<&str> {
        read(kind, sql).to_confirm(Some(SERVER))
    }

    /// Nothing is lost and no function runs, as `plan_scope_now` reads a scope (once the server
    /// confirmed the definitions in it).
    fn quiet(kind: DbKind, sql: &str) -> bool {
        let s = confirmed(kind, sql);
        s.harmless() && s.calls.is_empty()
    }

    /// Creating a view, trigger, function or procedure stores its body; nothing in it runs
    /// then, so the functions it names aren't called by the statement (a dump that has views
    /// calling functions loads without a question). Bodies of several statements (MySQL
    /// `BEGIN … END`, PostgreSQL `BEGIN ATOMIC … END`, SQLite triggers) are part of it.
    #[test]
    fn definitions_dont_call_the_functions_in_their_bodies() {
        use DbKind::{Mysql, Postgres, Sqlite};
        let my = [
            "CREATE VIEW v AS SELECT id, f_tax(amount) AS t FROM ord",
            "CREATE OR REPLACE ALGORITHM=UNDEFINED DEFINER=`root`@`%` SQL SECURITY DEFINER VIEW `v` AS SELECT f_tax(1)",
            "/*!50001 CREATE ALGORITHM=UNDEFINED */ /*!50013 DEFINER=`root`@`localhost` SQL SECURITY DEFINER */ /*!50001 VIEW `v` AS select f_tax(`ord`.`amount`) AS `t` from `ord` */",
            "CREATE DEFINER='root'@'%' VIEW v AS SELECT f_tax(1) WITH CHECK OPTION",
            "CREATE DEFINER=root@localhost VIEW v AS SELECT f_tax(1)",
            "CREATE DEFINER=CURRENT_USER() VIEW v AS SELECT f_tax(1)",
            "CREATE TRIGGER tr BEFORE UPDATE ON ord FOR EACH ROW SET NEW.amount = f_tax(NEW.amount)",
            "CREATE DEFINER=CURRENT_USER TRIGGER IF NOT EXISTS s.tr AFTER INSERT ON s.ord FOR EACH ROW FOLLOWS tr0 \
             BEGIN INSERT INTO log VALUES (f_tax(NEW.id)); UPDATE stats SET n = n + 1; DELETE FROM queue WHERE id = NEW.id; END",
            "/*!50003 CREATE*/ /*!50017 DEFINER=`root`@`localhost`*/ /*!50003 TRIGGER `a_ins` AFTER INSERT ON `a` FOR EACH ROW INSERT INTO log(what) VALUES (f_tax(NEW.id)) */",
            "CREATE FUNCTION f_total(x int) RETURNS int DETERMINISTIC RETURN f_tax(x) + 1",
            "CREATE DEFINER=`root`@`localhost` FUNCTION `f_total`(x int) RETURNS decimal(10,2) unsigned CHARSET utf8mb4 \
             READS SQL DATA COMMENT 'a; b' BEGIN DECLARE t int; SET t = f_tax(x); \
             RETURN CASE WHEN t > 0 THEN t ELSE 0 END; END",
            "CREATE FUNCTION IF NOT EXISTS f() RETURNS int lbl: BEGIN DELETE FROM t; RETURN f_tax(1); END lbl",
            "CREATE PROCEDURE p_count() SELECT f_tax(count(*)) FROM ord",
            "CREATE OR REPLACE DEFINER=`root`@`%` PROCEDURE p_log(IN n int) MODIFIES SQL DATA SQL SECURITY INVOKER BEGIN \
               DECLARE i int DEFAULT 0; \
               DECLARE EXIT HANDLER FOR SQLEXCEPTION BEGIN ROLLBACK; RESIGNAL; END; \
               DECLARE CONTINUE HANDLER FOR 1062 BEGIN END; \
               WHILE i < n DO INSERT INTO logt VALUES (f_tax(i)); SET i = i + 1; END WHILE; \
               IF n > 5 THEN BEGIN DELETE FROM ord; END; ELSEIF n > 3 THEN UPDATE ord SET a = 1; ELSE SELECT 1; END IF; \
               lbl: LOOP LEAVE lbl; END LOOP lbl; \
               CASE n WHEN 1 THEN SELECT CASE WHEN n THEN 1 END; ELSE BEGIN END; END CASE; \
               REPEAT SET i = i - 1; UNTIL i < 0 END REPEAT; \
             END",
        ];
        for sql in my {
            assert!(quiet(Mysql, sql), "{sql}: {:?}", confirmed(Mysql, sql));
        }
        let pg = [
            "CREATE VIEW v AS SELECT id, f_tax(amount) FROM ord",
            "CREATE OR REPLACE TEMP VIEW v AS SELECT f_tax(1)",
            "CREATE RECURSIVE VIEW nums (n) AS SELECT 1 UNION ALL SELECT f_next(n) FROM nums WHERE n < 5",
            "CREATE VIEW s.\"V\" WITH (security_barrier) AS SELECT f_tax(1) WITH LOCAL CHECK OPTION",
            "CREATE TRIGGER tr BEFORE INSERT ON ord FOR EACH ROW EXECUTE FUNCTION trg_fn()",
            "CREATE CONSTRAINT TRIGGER tr AFTER INSERT ON ord DEFERRABLE FOR EACH ROW WHEN (f_tax(NEW.a) > 0) EXECUTE PROCEDURE trg_fn('x')",
            "CREATE FUNCTION f_total(x int) RETURNS int LANGUAGE sql AS $$ SELECT f_tax(x) $$",
            "CREATE OR REPLACE FUNCTION public.f_total(x int DEFAULT f_tax(1)) RETURNS TABLE (n int) LANGUAGE plpgsql \
             SET search_path = public AS $f$ BEGIN UPDATE t SET a = f_tax(a); RETURN QUERY SELECT 1; END $f$",
            "CREATE FUNCTION f_total(x int) RETURNS int LANGUAGE sql RETURN f_tax(x) + 1",
            "CREATE FUNCTION f_total(x int) RETURNS int LANGUAGE sql BEGIN ATOMIC \
               UPDATE t SET a = f_tax(a); SELECT CASE WHEN x > 0 THEN f_tax(x) ELSE 0 END; END",
            "CREATE PROCEDURE p() LANGUAGE sql AS $$ UPDATE t SET a = f_tax(a) $$",
            "CREATE OR REPLACE PROCEDURE p() LANGUAGE sql BEGIN ATOMIC UPDATE t SET a = f_tax(a); DELETE FROM u; END",
        ];
        for sql in pg {
            assert!(quiet(Postgres, sql), "{sql}: {:?}", analyze(Postgres, sql));
        }
        let lite = [
            "CREATE VIEW IF NOT EXISTS v AS SELECT f_tax(a) FROM t",
            "CREATE TEMP TRIGGER IF NOT EXISTS tr AFTER UPDATE OF a ON t FOR EACH ROW WHEN new.a > 0 \
             BEGIN UPDATE b SET x = CASE WHEN new.y THEN 1 ELSE 2 END; DELETE FROM c WHERE id = old.id; END",
        ];
        for sql in lite {
            assert!(quiet(Sqlite, sql), "{sql}: {:?}", analyze(Sqlite, sql));
        }
    }

    /// Statements that do run what they name: the function still counts, or the statement is
    /// read as before.
    #[test]
    fn statements_that_run_a_function_still_count_it() {
        use DbKind::{Mysql, Postgres};
        let calls = |kind: DbKind, sql: &str| analyze(kind, sql).calls.contains(&"f_tax".to_owned());
        for sql in [
            "CREATE TABLE t2 AS SELECT f_tax(a) FROM t",
            "CREATE TABLE t2 SELECT f_tax(a) AS x FROM t",
            "CREATE EVENT e ON SCHEDULE EVERY 1 DAY DO UPDATE t SET a = f_tax(a)",
            "CREATE DEFINER=`root`@`%` EVENT e ON SCHEDULE AT CURRENT_TIMESTAMP DO DELETE FROM t WHERE a = f_tax(1)",
            "CREATE INDEX i ON t ((f_tax(a)))",
            "ALTER TABLE t ADD COLUMN c int DEFAULT (f_tax(1))",
            "SELECT f_tax(1)",
            "SELECT f_tax(a) INTO @x FROM t",
            "CREATE VIEW v AS SELECT 1; SELECT f_tax(1)",
            "CREATE PROCEDURE p() BEGIN SELECT 1; END; SELECT f_tax(1)",
            "CREATE TRIGGER tr BEFORE INSERT ON t FOR EACH ROW SET NEW.a = 1; SELECT f_tax(1)",
        ] {
            assert!(calls(Mysql, sql), "{sql}: {:?}", analyze(Mysql, sql));
        }
        for sql in [
            "CREATE MATERIALIZED VIEW mv AS SELECT f_tax(a) FROM t",
            "CREATE OR REPLACE MATERIALIZED VIEW mv AS SELECT f_tax(a) FROM t",
            "CREATE TABLE t2 AS SELECT f_tax(a) FROM t",
            "CREATE UNLOGGED TABLE t2 AS SELECT f_tax(a) FROM t",
            "SELECT f_tax(a) INTO t2 FROM t",
            "CREATE INDEX i ON t ((f_tax(a)))",
            "CREATE INDEX i ON t (a) WHERE f_tax(a) > 0",
            "ALTER TABLE t ADD COLUMN c int DEFAULT f_tax(1)",
            "SELECT f_tax(1)",
            "CREATE VIEW v AS SELECT 1; SELECT f_tax(1)",
            "CREATE FUNCTION g() RETURNS int LANGUAGE sql AS 'SELECT 1'; SELECT f_tax(1)",
            "CREATE SCHEMA s CREATE VIEW v AS SELECT f_tax(1)",
            "CREATE RULE r AS ON INSERT TO t DO ALSO SELECT f_tax(1)",
        ] {
            assert!(calls(Postgres, sql), "{sql}: {:?}", analyze(Postgres, sql));
        }
        // What follows a definition is read as before: its tables are backed up.
        let s = analyze(Mysql, "CREATE PROCEDURE p() BEGIN SELECT 1; END; DELETE FROM t");
        assert_eq!(names(&s), ["t:Data"]);
        let s = analyze(Postgres, "CREATE VIEW v AS SELECT 1; DELETE FROM t");
        assert_eq!(names(&s), ["t:Data"]);
        // MySQL: a procedure whose body is one statement ends at its `;`.
        let s = analyze(Mysql, "CREATE PROCEDURE p() SELECT 1; BEGIN; DELETE FROM t; COMMIT");
        assert_eq!(names(&s), ["t:Data"]);
    }

    /// Only a text of nothing but definitions runs nothing: with any other statement in it
    /// (a function made and called in one go, say), every statement of it is read as before,
    /// split at each `;`, bodies too.
    #[test]
    fn definitions_with_other_statements_are_read_as_before() {
        use DbKind::{Mysql, Postgres, Sqlite};
        let calls = |kind: DbKind, sql: &str, f: &str| confirmed(kind, sql).calls.contains(&f.to_owned());
        let my = [
            ("CREATE FUNCTION fz14() RETURNS int DETERMINISTIC BEGIN DELETE FROM victim; RETURN 1; END; SELECT fz14()", "fz14"),
            ("CREATE FUNCTION fn272() RETURNS int DETERMINISTIC lb: BEGIN DECLARE n int; DELETE FROM victim; RETURN 1; END lb; SELECT fn272()", "fn272"),
            ("CREATE VIEW v AS SELECT 1; CREATE FUNCTION fz() RETURNS int DETERMINISTIC BEGIN DELETE FROM victim; RETURN 1; END; DO fz()", "fz"),
        ];
        // (Read so, a body's statements are often unfamiliar ones, `RETURN 1`: the whole text
        // asks.)
        for (sql, f) in my {
            let s = confirmed(Mysql, sql);
            assert!(calls(Mysql, sql, f) && !s.harmless(), "{sql}: {s:?}");
        }
        // The functions a body calls count again.
        for sql in [
            "CREATE FUNCTION g() RETURNS int LANGUAGE sql BEGIN ATOMIC UPDATE t SET a = f_tax(a); SELECT 1; END; SELECT 1",
            "CREATE VIEW v AS SELECT 1; SELECT 2; CREATE FUNCTION g() RETURNS int LANGUAGE sql BEGIN ATOMIC SELECT f_tax(1); END",
        ] {
            assert!(calls(Postgres, sql, "f_tax"), "{sql}: {:?}", analyze(Postgres, sql));
        }
        let sql = "CREATE TRIGGER tr AFTER INSERT ON t BEGIN UPDATE c SET a = f_tax(1); END; INSERT INTO t VALUES (1)";
        assert!(calls(Sqlite, sql, "f_tax"), "{sql}: {:?}", analyze(Sqlite, sql));
        // Nothing but definitions (an empty statement between them doesn't count): nothing runs.
        // MySQL: views and bodies of one statement only; several with a `BEGIN … END` body
        // among them are read as before ([`mysql_block_bodies_wait_for_the_server`]).
        for sql in [
            "CREATE FUNCTION a() RETURNS int DETERMINISTIC RETURN f_tax(1); CREATE VIEW v AS SELECT f_tax(1);; CREATE PROCEDURE p() DELETE FROM t;",
            "CREATE TRIGGER tr BEFORE INSERT ON t FOR EACH ROW SET NEW.a = f_tax(1); CREATE PROCEDURE p() SELECT f_tax(1)",
        ] {
            assert!(quiet(Mysql, sql), "{sql}: {:?}", confirmed(Mysql, sql));
        }
        assert!(quiet(Postgres, "CREATE VIEW v AS SELECT f_tax(1); CREATE FUNCTION g() RETURNS int LANGUAGE sql BEGIN ATOMIC SELECT f_tax(1); END;"));
    }

    /// A body that never pairs up, again and again in one statement: read once, not once per
    /// BEGIN (which took minutes for a megabyte).
    #[test]
    fn unpaired_bodies_again_and_again_read_in_time() {
        let unit = "CREATE PROCEDURE p() l: BEGIN SELECT 1;";
        let sql = unit.repeat((MAX_LEN - 1) / unit.len());
        let started = std::time::Instant::now();
        let s = analyze(DbKind::Mysql, &sql);
        assert!(started.elapsed() < std::time::Duration::from_secs(2), "{:?}", started.elapsed());
        assert!(s.unknown.is_none(), "{:?}", s.unknown);
    }

    /// `begin` as a name (MySQL doesn't reserve it): a BEGIN opens a block only where a
    /// statement starts (after `;`, BEGIN, THEN, ELSE, DO, LOOP, REPEAT or a label) or ends a
    /// handler's `DECLARE … HANDLER FOR conditions`; `t.begin` is a name; anywhere else the
    /// body isn't read as a definition. In PostgreSQL's `BEGIN ATOMIC` and SQLite's trigger
    /// bodies, which hold no blocks, it is always a name.
    #[test]
    fn begin_as_a_name_opens_no_block() {
        use DbKind::{Mysql, Postgres, Sqlite};
        let backs_up = |kind: DbKind, sql: &str, t: &str| names(&confirmed(kind, sql)).contains(&format!("{t}:Data"));
        for sql in [
            "CREATE PROCEDURE pz1() BEGIN SELECT 'x' begin; END; DELETE FROM victim; END",
            "CREATE PROCEDURE pz2() BEGIN DO begin; END; DELETE FROM victim; END",
            "CREATE PROCEDURE pz3() BEGIN SELECT 1 begin FROM dual; END; UPDATE victim SET a = 1; END",
            "CREATE PROCEDURE pz4() BEGIN DECLARE CONTINUE HANDLER FOR 1062 SELECT 'x' begin; END; DELETE FROM victim; END",
            "CREATE PROCEDURE pz5() BEGIN DECLARE CONTINUE HANDLER FOR NOT FOUND SET @a = 1 begin END; DELETE FROM victim; END",
            "CREATE PROCEDURE pz6() BEGIN SELECT begin FROM t; END; DELETE FROM victim",
            "CREATE PROCEDURE pz7() BEGIN SELECT x FROM t WHERE begin = 1; END; DELETE FROM victim; END",
            // A DO statement's expression naming a parameter `begin`.
            "CREATE PROCEDURE pz8(begin INT) BEGIN DO begin OR 1; END; DELETE FROM victim; END",
            "CREATE PROCEDURE pz9(begin INT) BEGIN DECLARE CONTINUE HANDLER FOR 1062 DO begin OR 1; SELECT 1; END; DELETE FROM victim; END",
            "CREATE PROCEDURE pz10(begin INT) BEGIN WHILE x DO DO begin OR 1; END WHILE; END; DELETE FROM victim; END",
            // CASE expressions: the END that closes the CASE doesn't pair with a block.
            "CREATE PROCEDURE pz11(begin INT) BEGIN SELECT CASE WHEN 1 THEN begin ELSE 0 END; END; DELETE FROM victim; END",
            "CREATE PROCEDURE pz12(begin INT) BEGIN SELECT CASE WHEN 1 THEN 0 ELSE begin END; END; DELETE FROM victim; END",
        ] {
            assert!(backs_up(Mysql, sql, "victim"), "{sql}: {:?}", confirmed(Mysql, sql));
        }
        assert!(backs_up(Postgres, "CREATE FUNCTION fz1() RETURNS text LANGUAGE sql BEGIN ATOMIC SELECT 'x' begin; END; DELETE FROM victim; END", "victim"));
        assert!(backs_up(Sqlite, "CREATE TRIGGER tr AFTER INSERT ON t BEGIN SELECT 1 begin; END; DELETE FROM victim; END", "victim"));
        // Handlers of each kind of condition, names after a dot, and `begin` as a name in
        // bodies without blocks: still definitions.
        for sql in [
            "CREATE PROCEDURE p() BEGIN DECLARE c CONDITION FOR 1062; DECLARE CONTINUE HANDLER FOR c BEGIN SELECT f_tax(1); END; INSERT INTO t VALUES (f_tax(1)); END",
            "CREATE PROCEDURE p() BEGIN DECLARE EXIT HANDLER FOR SQLSTATE VALUE '23000', 1062, NOT FOUND, SQLWARNING, `c` BEGIN END; DECLARE UNDO HANDLER FOR SQLSTATE '42S02' BEGIN END; DELETE FROM t; END",
            "CREATE PROCEDURE p() BEGIN SELECT t.begin, t.`begin` FROM t; UPDATE t SET a = f_tax(1); END",
            // A loop's DO starts a block.
            "CREATE PROCEDURE p() BEGIN WHILE x DO BEGIN SELECT f_tax(1); END; END WHILE; END",
            "CREATE PROCEDURE p() BEGIN l: WHILE x > 0 DO BEGIN SELECT f_tax(1); END; END WHILE l; END",
            "CREATE PROCEDURE p() BEGIN FOR i IN 1..3 DO BEGIN SELECT f_tax(1); END; END FOR; END",
            "CREATE PROCEDURE p() BEGIN l: FOR r IN (SELECT a FROM t) DO BEGIN SELECT f_tax(r.a); END; END FOR l; END",
            "CREATE PROCEDURE p() BEGIN IF x THEN WHILE y DO BEGIN UPDATE t SET a = f_tax(1); END; END WHILE; END IF; END",
        ] {
            assert!(quiet(Mysql, sql), "{sql}: {:?}", confirmed(Mysql, sql));
        }
        assert!(quiet(Postgres, "CREATE FUNCTION f() RETURNS int LANGUAGE sql BEGIN ATOMIC SELECT max(s.begin), begin FROM shifts s; SELECT f_tax(1); END"));
        assert!(quiet(Sqlite, "CREATE TRIGGER tr AFTER INSERT ON t BEGIN UPDATE c SET begin = 1 WHERE begin > f_tax(1); END"));
    }

    /// A body whose BEGIN / CASE / END don't pair up as a server would read them, or that
    /// doesn't end the statement, isn't taken for a definition: read as before (and the server
    /// isn't asked).
    #[test]
    fn bodies_that_dont_pair_up_are_read_as_before() {
        use DbKind::{Mysql, Postgres};
        let calls = |kind: DbKind, sql: &str| confirmed(kind, sql).calls.contains(&"f_tax".to_owned());
        for sql in [
            // `end` as a name (MySQL doesn't reserve it) closes the block too early.
            "CREATE PROCEDURE p() BEGIN SELECT end FROM t; SELECT f_tax(1); END",
            // `begin` as a name opens nothing.
            "CREATE PROCEDURE p() BEGIN SELECT begin FROM t; END; DELETE FROM x; SELECT f_tax(1) AS end",
            "CREATE PROCEDURE p() BEGIN SELECT 1; END x y; SELECT f_tax(1)",
            "CREATE PROCEDURE p() BEGIN SELECT f_tax(1);",
            "CREATE FUNCTION f() RETURNS int SELECT f_tax(1)",
            "CREATE TRIGGER tr ON t FOR EACH ROW SET NEW.a = f_tax(1)",
        ] {
            assert!(calls(Mysql, sql), "{sql}: {:?}", confirmed(Mysql, sql));
            assert_eq!(to_confirm(Mysql, sql), None, "{sql}");
        }
        assert!(calls(Postgres, "CREATE FUNCTION f() RETURNS int LANGUAGE sql BEGIN ATOMIC SELECT f_tax(1);"));
        // A file's splitter may join what follows a body using a `begin` column to it: what is
        // joined is read as before.
        let s = analyze(Postgres, "CREATE FUNCTION f() RETURNS int LANGUAGE sql BEGIN ATOMIC SELECT max(shifts.begin) FROM shifts; END; DELETE FROM t");
        assert_eq!(names(&s), ["t:Data"]);
        assert!(calls(Postgres, "CREATE FUNCTION f() RETURNS int LANGUAGE sql BEGIN ATOMIC SELECT CASE WHEN true THEN f_tax(1) END END;"));
    }

    /// MySQL / MariaDB definitions with `BEGIN … END` bodies: the reading here is a first
    /// filter. Until the server says where the body ends, the text is read as 1.18.0 read it,
    /// split at each `;` (a DELETE after the first `;` of a body backed up, its END asking);
    /// and it says so only for a text of one definition. Views and bodies of one statement,
    /// which end at their `;`, and PostgreSQL / SQLite bodies need no server.
    #[test]
    fn mysql_block_bodies_wait_for_the_server() {
        use DbKind::{Mysql, Postgres, Sqlite};
        for sql in [
            "CREATE PROCEDURE p() BEGIN SELECT 1; DELETE FROM t; END",
            "CREATE FUNCTION f() RETURNS int DETERMINISTIC BEGIN SET @a = 1; DELETE FROM t; RETURN 1; END",
            "CREATE TRIGGER tr AFTER INSERT ON o FOR EACH ROW BEGIN SET @a = 1; DELETE FROM t; END",
            "-- made by hand\nCREATE PROCEDURE p() BEGIN SELECT 1; DELETE FROM t; END; -- done\n",
        ] {
            let before = analyze(Mysql, sql);
            assert!(names(&before).contains(&"t:Data".to_owned()) && !before.harmless(), "{sql}: {before:?}");
            assert!(quiet(Mysql, sql), "{sql}");
            assert!(to_confirm(Mysql, sql).is_some(), "{sql}");
        }
        // Several definitions with a `BEGIN … END` body among them: not asked about, read as
        // before whatever the server would say.
        for sql in [
            "CREATE VIEW v AS SELECT 1; CREATE PROCEDURE p() BEGIN SELECT 1; DELETE FROM t; END",
            "CREATE PROCEDURE a() BEGIN SELECT 1; END; CREATE PROCEDURE p() BEGIN SELECT 1; DELETE FROM t; END",
            "CREATE PROCEDURE p() BEGIN SELECT 1; DELETE FROM t; END; CREATE FUNCTION f() RETURNS int DETERMINISTIC RETURN 1",
        ] {
            assert_eq!(to_confirm(Mysql, sql), None, "{sql}");
            assert_eq!(confirmed(Mysql, sql), analyze(Mysql, sql), "{sql}");
            assert!(names(&confirmed(Mysql, sql)).contains(&"t:Data".to_owned()), "{sql}");
        }
        for sql in [
            "CREATE VIEW v AS SELECT f_tax(1)",
            "CREATE TRIGGER tr BEFORE INSERT ON t FOR EACH ROW SET NEW.a = f_tax(1)",
            "CREATE FUNCTION f() RETURNS int DETERMINISTIC RETURN f_tax(1); CREATE PROCEDURE p() DELETE FROM t",
        ] {
            let s = analyze(Mysql, sql);
            assert!(s.harmless() && s.calls.is_empty(), "{sql}: {s:?}");
            assert_eq!(to_confirm(Mysql, sql), None, "{sql}");
        }
        // Read so, nothing to back up: asked about when a backslash or an executable comment
        // may have hidden where the statements after it start; a plain syntax error goes to
        // the server, which says so.
        for sql in [
            "CREATE PROCEDURE p() BEGIN SELECT 'a\\\\b'; END",
            "/*!50003 CREATE*/ /*!50017 DEFINER=`root`@`%`*/ /*!50003 TRIGGER tr AFTER INSERT ON o FOR EACH ROW BEGIN SET @a = 1; END */",
            "CREATE PROCEDURE p() BEGIN /*M!100000 SELECT 1; */ END",
        ] {
            assert_eq!(analyze(Mysql, sql).unknown, Some(Unknown::Unreadable), "{sql}");
            assert!(quiet(Mysql, sql), "{sql}");
        }
        let s = analyze(Mysql, "CREATE PROCEDURE p() BEGIN SELEC 1; END");
        assert!(s.unknown.is_none() && s.targets.is_empty(), "{s:?}");
        let pg = "CREATE FUNCTION f() RETURNS int LANGUAGE sql BEGIN ATOMIC DELETE FROM t; SELECT 1; END";
        assert!(analyze(Postgres, pg).harmless() && to_confirm(Postgres, pg).is_none());
        let lite = "CREATE TRIGGER tr AFTER INSERT ON o BEGIN DELETE FROM t; END";
        assert!(analyze(Sqlite, lite).harmless() && to_confirm(Sqlite, lite).is_none());
    }

    /// What the server is sent: the text as it runs, whole, comments and the `;` after it
    /// included; only when it is one definition with a `BEGIN … END` body.
    #[test]
    fn the_whole_text_for_the_server() {
        for sql in [
            "-- made by hand\nCREATE PROCEDURE p() BEGIN SELECT 1; END; -- done\n",
            "/*!50003 CREATE*/ /*!50017 DEFINER=`root`@`localhost`*/ /*!50003 TRIGGER `t_ai` AFTER INSERT ON `t` FOR EACH ROW BEGIN DELETE FROM u; END */",
            "CREATE PROCEDURE p() BEGIN SELECT 1; END;;",
        ] {
            assert_eq!(to_confirm(DbKind::Mysql, sql), Some(sql), "{sql}");
        }
        for sql in [
            "CREATE PROCEDURE p() BEGIN SELECT 1; END; DELETE FROM t",
            "DELETE FROM t",
            "CREATE VIEW v AS SELECT 1",
            "-- a\nCREATE PROCEDURE a() BEGIN SELECT 1; END; CREATE VIEW v AS SELECT 1;; /* b */ CREATE FUNCTION b() RETURNS int DETERMINISTIC BEGIN RETURN 2; END;",
        ] {
            assert_eq!(to_confirm(DbKind::Mysql, sql), None, "{sql}");
        }
    }

    /// The server's answer counts only when it certainly reads the definition's head (from
    /// the part's first character to its body's BEGIN) as written: else it may be about the
    /// statement an executable comment it skips leaves, or a quote that ends elsewhere with the
    /// session's sql_mode. What the body holds is the server's to read.
    #[test]
    fn heads_the_server_reads_as_written() {
        let alike = |sql: &str, version: Option<&str>| {
            let text = read(DbKind::Mysql, sql);
            assert!(text.single_head().is_some(), "{sql}");
            text.to_confirm(version).is_some()
        };
        let servers = [Some("MySQL 5.7.44-log"), Some("MySQL 8.4.3"), Some("MySQL 9.7.0"), Some("MariaDB 10.11.6"), Some("MariaDB 11.8.2")];
        for sql in [
            "CREATE PROCEDURE p() BEGIN SELECT 1; END",
            "/*!50003 CREATE*/ /*!50017 DEFINER=`root`@`localhost`*/ /*!50003 TRIGGER `t_ai` AFTER INSERT ON `t` FOR EACH ROW BEGIN DELETE FROM u; END */",
            "/*! CREATE */ PROCEDURE p() BEGIN SELECT 1; END",
            "CREATE PROCEDURE p() BEGIN SELECT 'a\\b' /*!99999 , 2 */; /*M!100000 SELECT 3; */ END",
            "CREATE DEFINER='root'@'%' PROCEDURE p() COMMENT 'it''s' BEGIN SELECT 1; END",
        ] {
            for v in servers {
                assert!(alike(sql, v), "{sql} on {v:?}");
            }
        }
        for sql in [
            "/*!99999 CREATE PROCEDURE p() BEGIN */ DELETE FROM t /*!99999 ; END */",
            "/*!50700 CREATE PROCEDURE p() BEGIN */ DELETE FROM t /*!50700 ; END */",
            "/*!120000 CREATE PROCEDURE p() BEGIN */ DELETE FROM t /*!120000 ; END */",
            "/*M!100000 CREATE PROCEDURE p() BEGIN */ DELETE FROM t /*M!100000 ; END */",
            "/*!5000 CREATE PROCEDURE p() BEGIN */ DELETE FROM t /*!5000 ; END */",
            "/*!99999 */ CREATE PROCEDURE p() BEGIN DELETE FROM t; END",
            "CREATE PROCEDURE p() COMMENT 'a\\\\b' BEGIN DELETE FROM t; END",
            "-- a \\ b\nCREATE PROCEDURE p() BEGIN DELETE FROM t; END",
        ] {
            for v in servers {
                assert!(!alike(sql, v), "{sql} on {v:?}");
            }
        }
        // A version the server hasn't reached, or one not known.
        let sql = "/*!50003 CREATE*/ PROCEDURE p() BEGIN SELECT 1; END";
        assert!(alike(sql, Some("MySQL 5.0.3")) && !alike(sql, Some("MySQL 5.0.2")) && !alike(sql, None) && !alike(sql, Some("SQLite 3.45.0")));
        assert!(alike("CREATE PROCEDURE p() BEGIN SELECT 1; END", None));
        assert_eq!(version_id("MySQL 8.0.36-0ubuntu0.22.04.1"), Some(80036));
        assert_eq!(version_id("MariaDB 10.11.6"), Some(101106));
        assert_eq!(version_id("MySQL 8"), None);
    }

    /// MySQL / MariaDB views and bodies of one statement end at their `;` only as the server
    /// reads them: an executable comment it skips or a backslash (with the session's
    /// `NO_BACKSLASH_ESCAPES`) can move where they end, and run a statement hidden there. They
    /// are taken for definitions only when the server reads the whole of them as written;
    /// otherwise the whole text is read as 1.18.0 read it, whatever the server says about a
    /// procedure among them.
    #[test]
    fn views_and_one_statement_bodies_read_alike() {
        use DbKind::Mysql;
        let servers = [Some("MySQL 5.7.44-log"), Some("MySQL 8.4.3"), Some("MariaDB 10.11.6"), Some("MariaDB 11.8.2"), None];
        // Read so, the UPDATE in the procedure's body is seen, or the function the view calls.
        for sql in [
            "/*!99999 CREATE VIEW vz34 AS SELECT 1 */ DELETE FROM victim; CREATE VIEW vz34b AS SELECT f_del()",
            "/*!99999 CREATE VIEW vz34 AS SELECT 1 */ DELETE FROM victim; CREATE PROCEDURE pz34() BEGIN SELECT 1; UPDATE ord SET amount = amount; END",
            "CREATE VIEW vz35 AS SELECT 'a\\' AS x; DELETE FROM victim; # ';\nCREATE PROCEDURE pz35() BEGIN SELECT 1; UPDATE ord SET amount = amount; END",
            "/*!99999 CREATE VIEW vz36 AS SELECT f_del() */ DELETE FROM victim",
            "/*M!100000 CREATE VIEW vz37 AS SELECT f_del() */ DELETE FROM victim",
            "/*!50700 CREATE PROCEDURE pz38() SELECT f_del() */ DELETE FROM victim",
        ] {
            let text = read(Mysql, sql);
            assert!(text.defs.is_some(), "{sql}");
            for v in servers {
                assert_eq!(text.to_confirm(v), None, "{sql} on {v:?}");
                let s = text.scope(v, true);
                assert!(!s.harmless() || !s.calls.is_empty(), "{sql} on {v:?}: {s:?}");
            }
        }
        // Read as written by every server: definitions, nothing in them runs.
        for sql in [
            "/*!50001 CREATE ALGORITHM=UNDEFINED */ /*!50013 DEFINER=`root`@`localhost` SQL SECURITY DEFINER */ /*!50001 VIEW `v` AS select f_tax(`ord`.`amount`) AS `t` from `ord` */",
            "CREATE VIEW v AS SELECT f_tax(1); CREATE PROCEDURE p() DELETE FROM t; CREATE TRIGGER tr BEFORE INSERT ON t FOR EACH ROW SET NEW.a = f_tax(1)",
            "/*! CREATE VIEW v AS SELECT f_tax(1) */",
        ] {
            for v in servers.iter().flatten() {
                let s = read(Mysql, sql).scope(Some(v), true);
                assert!(s.harmless() && s.calls.is_empty(), "{sql} on {v}: {s:?}");
            }
        }
        // mysqldump's view where the server's version isn't known (the text alone): as 1.18.0
        // read it, the function counts.
        let dump = "/*!50001 CREATE ALGORITHM=UNDEFINED */ /*!50013 DEFINER=`root`@`localhost` SQL SECURITY DEFINER */ /*!50001 VIEW `v` AS select f_tax(`ord`.`amount`) AS `t` from `ord` */";
        assert_eq!(analyze(Mysql, dump).calls, ["f_tax"]);
        // A view with a backslash in a string: read as 1.18.0 read it, which doesn't ask (REPLACE
        // is the server's own); with a `BEGIN … END` body among them, asked about.
        let view = "CREATE VIEW v AS SELECT REPLACE(p, '\\\\', '/') AS p FROM t";
        for v in servers {
            let s = read(Mysql, view).scope(v, false);
            assert!(s.harmless() && s.calls == ["replace"], "on {v:?}: {s:?}");
        }
        let both = format!("{view}; CREATE PROCEDURE p() BEGIN SELECT 1; END");
        assert_eq!(read(Mysql, &both).to_confirm(Some(SERVER)), None);
        assert_eq!(read(Mysql, &both).scope(Some(SERVER), false).unknown, Some(Unknown::Unreadable));
    }

    /// Statements nested inside one another (`WITH a AS (WITH b AS (…`, `COPY (…)`, `CREATE
    /// TABLE a AS …`) or with prefixes (`EXPLAIN ANALYZE`, `SET STATEMENT … FOR`) are read as
    /// before up to 32 levels; deeper ones are unreadable (asked about) instead of running out of
    /// stack, and the whole statement in parentheses, however many, is read quickly.
    #[test]
    fn deep_nesting_is_unreadable_not_a_crash() {
        use DbKind::{Mysql, Postgres};
        let names = |kind, sql: &str| analyze(kind, sql).targets.iter().map(|t| t.name.clone()).collect::<Vec<_>>();
        let with = |n: usize| format!("{}SELECT 1{}", "WITH a AS (".repeat(n), ") SELECT 1".repeat(n));
        let writing = |n: usize| format!("{}WITH d AS (DELETE FROM t RETURNING *) SELECT 1{}", "WITH a AS (".repeat(n), ") SELECT 1".repeat(n));
        // Ordinary nesting reads as before.
        assert!(analyze(Postgres, &with(3)).harmless());
        assert_eq!(names(Postgres, &writing(3)), ["t"]);
        assert_eq!(names(Postgres, &writing(30)), ["t"]);
        assert_eq!(names(Postgres, "COPY (WITH d AS (DELETE FROM t RETURNING *) SELECT * FROM d) TO STDOUT"), ["t"]);
        assert_eq!(names(Postgres, "CREATE TABLE a AS WITH d AS (DELETE FROM t RETURNING *) SELECT * FROM d"), ["t"]);
        assert_eq!(names(Postgres, "EXPLAIN ANALYZE EXPLAIN ANALYZE DELETE FROM t"), ["t"]);
        assert_eq!(names(Mysql, "SET STATEMENT a=1 FOR SET STATEMENT b=2 FOR DELETE FROM t"), ["t"]);
        assert_eq!(names(Postgres, "(((WITH d AS (DELETE FROM t RETURNING *) SELECT * FROM d)))"), ["t"]);
        assert!(analyze(Postgres, "(SELECT 1) UNION (SELECT 2)").harmless());
        assert!(analyze(Postgres, "((SELECT 1) UNION (SELECT 2))").harmless());
        // Deeper than that: asked about, whether or not anything inside writes.
        for sql in [
            with(40),
            writing(40),
            with(20_000),
            format!("{}DELETE FROM t", "EXPLAIN ANALYZE ".repeat(40)),
            format!("{}SELECT 1{}", "COPY (".repeat(40), ") TO STDOUT".repeat(40)),
            format!("{}SELECT 1", "CREATE TABLE a AS ".repeat(40)),
        ] {
            assert_eq!(analyze(Postgres, &sql).unknown, Some(Unknown::Unreadable), "{}", &sql[..40]);
        }
        // A run of MariaDB's `SET STATEMENT … FOR` is read in one pass, however long; between
        // other prefixes each run counts as one.
        let t0 = std::time::Instant::now();
        assert_eq!(names(Mysql, &format!("{}DELETE FROM t", "SET STATEMENT a=1 FOR ".repeat(20_000))), ["t"]);
        assert!(t0.elapsed() < std::time::Duration::from_secs(10), "{:?}", t0.elapsed());
        assert_eq!(names(Mysql, &format!("{}DELETE FROM t", "SET STATEMENT a=1 FOR EXPLAIN ANALYZE ".repeat(10))), ["t"]);
        assert_eq!(analyze(Mysql, &format!("{}DELETE FROM t", "SET STATEMENT a=1 FOR EXPLAIN ANALYZE ".repeat(20_000))).unknown, Some(Unknown::Unreadable));
        // A whole statement in a great many parentheses is unwrapped in one pass.
        let t0 = std::time::Instant::now();
        let n = 200_000;
        assert_eq!(names(Postgres, &format!("{}DELETE FROM t{}", "(".repeat(n), ")".repeat(n))), ["t"]);
        assert!(t0.elapsed() < std::time::Duration::from_secs(10), "{:?}", t0.elapsed());
    }
}
