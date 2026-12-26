//! A `.sql` file as one side of a structure comparison: the file runs in a throwaway
//! database, and the structure is read back from there with the same reader as a live
//! database ([`super::read`]). Letting the server itself interpret the DDL is what keeps
//! "same structure, no differences" true: a parser of our own would have to know every
//! default, alias and implicit index the server adds.
//!
//! - SQLite: a private in-memory database.
//! - PostgreSQL: a temporary database (`CREATE DATABASE dbclient_tmp_… TEMPLATE template0`)
//!   on a server the user picks; the file runs unchanged inside it, so schema names written
//!   in the file stay inside the throwaway database. Without the right to create databases,
//!   a temporary schema in the connection's database instead, with the file's own schema
//!   name rewritten to it ([`Mode::PgSchema`]).
//! - MySQL: a temporary database; the file's own database name (`CREATE DATABASE`, `USE`,
//!   `` `shop`.`t` ``) is rewritten to it.
//!
//! [`Rewriter`] decides statement by statement: data (INSERT, COPY…) is skipped — only the
//! structure matters and it is much faster; accounts, privileges, owners and server settings
//! are skipped (they are not compared and could reach outside the temporary database);
//! `CREATE DATABASE` / `USE` / `\connect` of the file's database are taken care of; a
//! statement that names another database or schema existing on that server is refused,
//! so nothing outside the temporary one is ever touched. The caller drops the temporary
//! database whatever happens (success, error, cancel).

use std::collections::HashSet;
use std::fs::File;
use std::io::{self, BufRead, BufReader, Read};
use std::path::Path;
use std::sync::{Arc, Mutex};

use super::normalize::{tokens, Tok, TokKind};
use crate::drivers::{quote_ident, DbKind, RelationalConnection};
use crate::error::{DbError, DbResult};
use crate::transfer::encoding::{self, DecodeReader};
use crate::transfer::job::{self, Job};
use crate::transfer::splitter::{Dialect, StatementReader};

/// Prefix of every temporary database / schema.
pub const TEMP_PREFIX: &str = "dbclient_tmp_";

/// A fresh name: `dbclient_tmp_<unix seconds>_<8 hex>`.
pub fn temp_name() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let r = uuid::Uuid::new_v4().simple().to_string();
    format!("{TEMP_PREFIX}{secs}_{}", &r[..8])
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Mode {
    /// In-memory database: nothing to rewrite.
    Sqlite,
    /// A temporary PostgreSQL database: the file runs as is.
    PgDatabase,
    /// A temporary schema: the file's schema is rewritten to `temp`.
    PgSchema { temp: String },
    /// A temporary MySQL database: the file's database is rewritten to `temp`.
    Mysql { temp: String },
}

impl Mode {
    fn kind(&self) -> DbKind {
        match self {
            Mode::Sqlite => DbKind::Sqlite,
            Mode::PgDatabase | Mode::PgSchema { .. } => DbKind::Postgres,
            Mode::Mysql { .. } => DbKind::Mysql,
        }
    }

    fn temp(&self) -> Option<&str> {
        match self {
            Mode::PgSchema { temp } | Mode::Mysql { temp } => Some(temp),
            _ => None,
        }
    }

    /// `库` (MySQL) or `schema`.
    fn word(&self) -> &'static str {
        if matches!(self, Mode::Mysql { .. }) {
            trs!(SCHEMA_DIFF_DATABASE)
        } else {
            "schema"
        }
    }
}

/// What happened to the statements of the file.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Counts {
    pub run: u64,
    /// INSERT / COPY / UPDATE… (only the structure matters).
    pub data: u64,
    /// Accounts, privileges, owners, server settings.
    pub admin: u64,
    /// `CREATE DATABASE`, `USE`, `\connect` of the file's own database.
    pub database: u64,
    /// Maintenance and server commands with no part in the structure, several of which
    /// can't run inside a transaction (VACUUM, ALTER SYSTEM, CHECKPOINT…).
    pub maintenance: u64,
    /// `SET TRANSACTION …`, `SET SESSION CHARACTERISTICS …` when the file runs inside one
    /// transaction: too late there, and nothing of the structure.
    pub transaction_settings: u64,
}

/// The savepoint that stands for the file's own transaction when the file runs inside one
/// before its random suffix: a file's own savepoint of the same
/// name would otherwise take the file's ROLLBACK.
const FILE_TX: &str = "dbclient_file_tx";

/// Decides what to do with each statement of the file.
pub struct Rewriter {
    mode: Mode,
    /// The file's own database (MySQL) / schema (PostgreSQL schema mode), lowercase; taken
    /// from `CREATE DATABASE` / `USE` / `CREATE SCHEMA` / `SET search_path`, else `hint`.
    home: Option<String>,
    hint: Option<String>,
    /// Databases / schemas that exist on the server (lowercase), other than system ones and
    /// the temporary one: naming one of them is refused.
    foreign: HashSet<String>,
    /// PostgreSQL `CREATE DATABASE x` seen in the file (for `\connect x`).
    pg_databases: Vec<String>,
    pub counts: Counts,
    /// The file runs inside one transaction the caller rolls back (PostgreSQL). The file's
    /// own transaction statements still take effect as written: a top-level BEGIN / START
    /// TRANSACTION becomes a savepoint, COMMIT / END
    /// releases it, ROLLBACK / ABORT rolls back to it; the file's SAVEPOINT, ROLLBACK TO and
    /// RELEASE run as they are. CONCURRENTLY is dropped (same structure).
    pub in_transaction: bool,
    /// Inside the file's own BEGIN … COMMIT (the [`FILE_TX`] savepoint is open).
    file_tx: bool,
    /// [`FILE_TX`] with a random suffix.
    file_tx_name: String,
}

const SYSTEM_NAMES: &[&str] = &[
    "information_schema",
    "pg_catalog",
    "pg_toast",
    "mysql",
    "sys",
    "performance_schema",
];

impl Rewriter {
    /// `hint`: the file's database (MySQL) or schema (PostgreSQL) when the file does not say:
    /// the other side's. `existing`: databases (MySQL) / schemas (PostgreSQL schema mode) on
    /// the server.
    pub fn new(mode: Mode, hint: Option<&str>, existing: &[String]) -> Self {
        let temp = mode.temp().map(str::to_lowercase);
        let in_transaction = matches!(mode, Mode::PgSchema { .. });
        let foreign = existing
            .iter()
            .map(|s| s.to_lowercase())
            .filter(|s| {
                !SYSTEM_NAMES.contains(&s.as_str())
                    && Some(s) != temp.as_ref()
                    && !s.starts_with("pg_temp")
                    && !s.starts_with("pg_toast_temp")
            })
            .collect();
        Self {
            mode,
            home: None,
            hint: hint.filter(|h| !h.is_empty()).map(str::to_lowercase),
            foreign,
            pg_databases: Vec::new(),
            counts: Counts::default(),
            in_transaction,
            file_tx: false,
            file_tx_name: format!("{FILE_TX}_{}", uuid::Uuid::new_v4().simple()),
        }
    }

    /// The file's own database / schema, fixed once used.
    fn home(&mut self) -> Option<String> {
        if self.home.is_none() {
            self.home = self.hint.clone();
        }
        self.home.clone()
    }

    /// Sets the file's own database / schema from what it says; a second, different one is
    /// an error (one database is compared at a time).
    fn claim(&mut self, name: &str, line: u64) -> DbResult<()> {
        let n = name.to_lowercase();
        match &self.home {
            Some(h) if *h != n => Err(DbError::query(tr!(
                SCHEMA_DIFF_LINE_LINE_FILE_USES_MORE,
                line,
                mode = self.mode.word(),
                h,
                name,
                mode_again = self.mode.word()
            ))),
            _ => {
                self.home = Some(n);
                Ok(())
            }
        }
    }

    /// The statement to run, `None` to skip it.
    pub fn prepare(&mut self, text: &str, line: u64) -> DbResult<Option<String>> {
        let kind = self.mode.kind();
        let owned;
        let text = if kind == DbKind::Mysql {
            owned = crate::transfer::dump::strip_definer(&unwrap_versioned(text));
            owned.as_str()
        } else {
            text
        };
        let toks = tokens(text);
        if toks.is_empty() {
            return Ok(None);
        }
        let words: Vec<String> = toks
            .iter()
            .take(6)
            .take_while(|t| t.kind == TokKind::Word)
            .map(|t| t.text.to_ascii_uppercase())
            .collect();
        let w = |i: usize| words.get(i).map(String::as_str).unwrap_or("");
        let upper = text.to_ascii_uppercase();

        // Data: only the structure is compared.
        if matches!(
            w(0),
            "INSERT"
                | "REPLACE"
                | "UPDATE"
                | "DELETE"
                | "COPY"
                | "LOCK"
                | "UNLOCK"
                | "LOAD"
                | "TRUNCATE"
                | "HANDLER"
        ) || (w(0) == "SELECT" && (upper.contains("SETVAL(") || upper.contains("SETVAL (")))
        {
            self.counts.data += 1;
            return Ok(None);
        }
        // Maintenance and server commands: nothing of the structure, and PostgreSQL won't
        // run several of them inside a transaction.
        let pg = matches!(kind, DbKind::Postgres);
        let maintenance = matches!(w(0), "VACUUM" | "CHECKPOINT" | "CLUSTER" | "ANALYZE" | "ANALYSE")
            && kind != DbKind::Mysql
            || (w(0) == "ALTER" && w(1) == "SYSTEM")
            || (w(0) == "REINDEX" && matches!(w(1), "SYSTEM" | "DATABASE" | "SCHEMA"))
            || (pg && w(0) == "PREPARE" && w(1) == "TRANSACTION")
            || (pg && matches!(w(0), "COMMIT" | "ROLLBACK") && w(1) == "PREPARED");
        if maintenance {
            self.counts.maintenance += 1;
            return Ok(None);
        }
        // Accounts, privileges, owners, server-wide settings: not compared, and they reach
        // outside the temporary database.
        let owner_to = toks.windows(2).any(|p| {
            p[0].word
                && p[0].text.eq_ignore_ascii_case("OWNER")
                && p[1].word
                && p[1].text.eq_ignore_ascii_case("TO")
        });
        let admin = matches!(
            w(0),
            "GRANT"
                | "REVOKE"
                | "FLUSH"
                | "RESET"
                | "PURGE"
                | "CHANGE"
                | "INSTALL"
                | "UNINSTALL"
                | "SHUTDOWN"
                | "KILL"
                | "REASSIGN"
                | "SECURITY"
                | "ATTACH"
                | "DETACH"
        ) || (matches!(w(0), "CREATE" | "ALTER" | "DROP" | "RENAME")
            && matches!(
                w(1),
                "USER"
                    | "ROLE"
                    | "GROUP"
                    | "TABLESPACE"
                    | "PUBLICATION"
                    | "SUBSCRIPTION"
                    | "RESOURCE"
            ))
            || (w(0) == "ALTER" && w(1) == "DEFAULT" && w(2) == "PRIVILEGES")
            || (matches!(w(0), "START" | "STOP")
                && matches!(w(1), "SLAVE" | "REPLICA" | "GROUP_REPLICATION"))
            || (w(0) == "SET"
                && (matches!(
                    w(1),
                    "ROLE" | "PASSWORD" | "GLOBAL" | "PERSIST" | "PERSIST_ONLY"
                ) || (w(1) == "SESSION" && w(2) == "AUTHORIZATION")))
            || (w(0) == "SET"
                && (upper.contains("@@GLOBAL")
                    || upper.contains("SQL_LOG_BIN")
                    || upper.contains("GTID_PURGED")))
            || (w(0) == "ALTER" && owner_to);
        if admin {
            if matches!(w(0), "ATTACH" | "DETACH") {
                return Err(DbError::query(tr!(
                    SCHEMA_DIFF_LINE_FILE_HAS_STATEMENT_WHICH,
                    line,
                    statement = w(0)
                )));
            }
            self.counts.admin += 1;
            return Ok(None);
        }

        let mut without = None;
        if self.in_transaction {
            if let Some(r) = self.transaction_statement(&words, text) {
                return Ok(r);
            }
            without = without_concurrently(&toks, &words, text);
        }
        let (text, toks) = match &without {
            Some(t) => (t.as_str(), tokens(t)),
            None => (text, toks),
        };
        match &self.mode {
            Mode::Sqlite => Ok(Some(text.to_owned())),
            Mode::PgDatabase => self.pg_database(&toks, &words, text, line),
            Mode::PgSchema { .. } => self.pg_schema(&toks, &words, text, line),
            Mode::Mysql { .. } => self.mysql(&toks, &words, text, line),
        }
    }

    fn pg_database(
        &mut self,
        toks: &[Tok],
        words: &[String],
        text: &str,
        _line: u64,
    ) -> DbResult<Option<String>> {
        let w = |i: usize| words.get(i).map(String::as_str).unwrap_or("");
        if w(1) == "DATABASE" && matches!(w(0), "CREATE" | "ALTER" | "DROP" | "COMMENT")
            || (w(0) == "COMMENT" && w(2) == "DATABASE")
        {
            if w(0) == "CREATE" {
                if let Some(n) = name_after(toks, 2) {
                    self.pg_databases.push(n);
                }
            }
            self.counts.database += 1;
            return Ok(None);
        }
        Ok(Some(text.to_owned()))
    }

    fn pg_schema(
        &mut self,
        toks: &[Tok],
        words: &[String],
        text: &str,
        line: u64,
    ) -> DbResult<Option<String>> {
        let w = |i: usize| words.get(i).map(String::as_str).unwrap_or("");
        let temp = self.mode.temp().unwrap_or_default().to_owned();
        if w(1) == "DATABASE" && matches!(w(0), "CREATE" | "ALTER" | "DROP")
            || (w(0) == "COMMENT" && w(2) == "DATABASE")
        {
            self.counts.database += 1;
            return Ok(None);
        }
        if matches!(w(0), "CREATE" | "DROP" | "ALTER") && w(1) == "SCHEMA" {
            let name = name_after(toks, 2).filter(|n| !n.eq_ignore_ascii_case("AUTHORIZATION"));
            match (w(0), name) {
                ("CREATE", Some(n)) => {
                    self.claim(&n, line)?;
                    self.counts.database += 1;
                    return Ok(None);
                }
                (_, Some(n)) if Some(n.to_lowercase()) == self.home() => {
                    self.counts.database += 1;
                    return Ok(None);
                }
                (_, Some(n)) => {
                    return Err(DbError::query(tr!(
                        SCHEMA_DIFF_LINE_FILE_CHANGES_ANOTHER_SCHEMA,
                        line,
                        n
                    )));
                }
                _ => {
                    self.counts.database += 1;
                    return Ok(None);
                }
            }
        }
        // search_path: always the temporary schema; the first schema named is the file's.
        let set_path = w(0) == "SET"
            && (w(1) == "SEARCH_PATH"
                || (matches!(w(1), "LOCAL" | "SESSION") && w(2) == "SEARCH_PATH"));
        if set_path {
            let named = toks
                .iter()
                .skip_while(|t| !t.text.eq_ignore_ascii_case("search_path"))
                .skip(1)
                .find(|t| {
                    matches!(t.kind, TokKind::Word | TokKind::Quoted | TokKind::Str)
                        && !t.text.eq_ignore_ascii_case("TO")
                });
            if let Some(n) = named.map(|t| t.text.clone()).filter(|n| {
                !n.is_empty()
                    && !n.eq_ignore_ascii_case("pg_catalog")
                    && !n.eq_ignore_ascii_case("DEFAULT")
            }) {
                let n = n.trim_matches('"').to_owned();
                if self.home.is_none() {
                    self.home = Some(n.to_lowercase());
                }
            }
            // Local to the transaction the file runs in.
            return Ok(Some(format!(
                "SET LOCAL search_path TO {}",
                quote_ident(&temp, '"')
            )));
        }
        if w(0) == "SELECT"
            && text.to_ascii_lowercase().contains("set_config")
            && text.to_ascii_lowercase().contains("search_path")
        {
            return Ok(Some(format!(
                "SELECT pg_catalog.set_config('search_path', {}, true)",
                crate::transfer::sqlgen::string_literal(DbKind::Postgres, &quote_ident(&temp, '"'))
            )));
        }
        if w(0) == "SELECT" {
            // Nothing a structure needs; a SELECT could call functions with effects elsewhere.
            self.counts.data += 1;
            return Ok(None);
        }
        self.rewrite(toks, text, line, true)
    }

    fn mysql(
        &mut self,
        toks: &[Tok],
        words: &[String],
        text: &str,
        line: u64,
    ) -> DbResult<Option<String>> {
        let w = |i: usize| words.get(i).map(String::as_str).unwrap_or("");
        if w(0) == "USE" {
            let n = name_after(toks, 1).unwrap_or_default();
            self.claim(&n, line)?;
            self.counts.database += 1;
            return Ok(None);
        }
        if matches!(w(1), "DATABASE" | "SCHEMA") && matches!(w(0), "CREATE" | "DROP" | "ALTER") {
            let name = name_after(toks, 2);
            match (w(0), name) {
                ("CREATE", Some(n)) => self.claim(&n, line)?,
                (_, Some(n)) if Some(n.to_lowercase()) != self.home() => {
                    return Err(DbError::query(tr!(
                        SCHEMA_DIFF_LINE_LINE_FILE_CHANGES_ANOTHER,
                        line,
                        n
                    )));
                }
                _ => {}
            }
            self.counts.database += 1;
            return Ok(None);
        }
        if w(0) == "SELECT" {
            self.counts.data += 1;
            return Ok(None);
        }
        self.rewrite(toks, text, line, false)
    }

    /// The file's own database / schema → the temporary one; another existing one → refused.
    fn rewrite(
        &mut self,
        toks: &[Tok],
        text: &str,
        line: u64,
        strings: bool,
    ) -> DbResult<Option<String>> {
        let temp = self.mode.temp().unwrap_or_default().to_owned();
        let q = if matches!(self.mode, Mode::Mysql { .. }) {
            '`'
        } else {
            '"'
        };
        let mut edits: Vec<(usize, usize, String)> = Vec::new();
        for i in 0..toks.len() {
            let t = &toks[i];
            let is_name = |x: &Tok| matches!(x.kind, TokKind::Word | TokKind::Quoted);
            if strings && t.kind == TokKind::Str {
                // `nextval('app.seq'::regclass)`: the file's schema inside a name literal.
                let home = self.home.clone().or_else(|| self.hint.clone());
                if let Some(h) = home {
                    let raw = &text[t.start..t.end];
                    if let Some((_, rest)) = split_schema(&t.text)
                        .filter(|(schema, _)| schema.to_lowercase() == h && !raw.contains('\\'))
                    {
                        let v = format!("{}.{rest}", quote_ident(&temp, '"'));
                        edits.push((
                            t.start,
                            t.end,
                            crate::transfer::sqlgen::string_literal(DbKind::Postgres, &v),
                        ));
                        self.home();
                    }
                }
                continue;
            }
            if !is_name(t)
                || !toks
                    .get(i + 1)
                    .is_some_and(|d| d.text == "." && d.kind == TokKind::Punct && !d.spaced)
                || !toks.get(i + 2).is_some_and(|x| is_name(x) || x.text == "*")
            {
                continue;
            }
            if i > 0 && toks[i - 1].text == "." && toks[i - 1].kind == TokKind::Punct {
                continue;
            }
            let n = t.text.to_lowercase();
            if self.home().as_deref() == Some(n.as_str()) {
                edits.push((t.start, t.end, quote_ident(&temp, q)));
            } else if self.foreign.contains(&n) {
                return Err(DbError::query(tr!(
                    SCHEMA_DIFF_LINE_LINE_FILE_HARD_CODES,
                    line,
                    mode = self.mode.word(),
                    text = t.text,
                    mode_again = self.mode.word(),
                    mode_third = self.mode.word()
                ))
                .with_hint(trs!(SCHEMA_DIFF_SCHEMA_DIFF_COMPARES_ONE_DATABASE)));
            }
        }
        if edits.is_empty() {
            return Ok(Some(text.to_owned()));
        }
        let mut out = String::with_capacity(text.len() + 32);
        let mut at = 0;
        for (a, b, s) in edits {
            out.push_str(&text[at..a]);
            out.push_str(&s);
            at = b;
        }
        out.push_str(&text[at..]);
        Ok(Some(out))
    }

    /// The file's own transaction statements, when the file runs inside one transaction:
    /// `Some(statement to run or None)`, `None` when this isn't one.
    fn transaction_statement(&mut self, words: &[String], text: &str) -> Option<Option<String>> {
        let w = |i: usize| words.get(i).map(String::as_str).unwrap_or("");
        let chain = words.iter().any(|x| x == "CHAIN") && !words.iter().any(|x| x == "NO");
        let sp = &self.file_tx_name;
        match w(0) {
            "BEGIN" | "START" if w(0) == "BEGIN" || w(1) == "TRANSACTION" => {
                if self.file_tx {
                    // PostgreSQL only warns: a transaction is already open.
                    return Some(None);
                }
                self.file_tx = true;
                Some(Some(format!("SAVEPOINT {sp}")))
            }
            "COMMIT" | "END" => {
                if !self.file_tx {
                    return Some(None);
                }
                if chain {
                    return Some(Some(format!("RELEASE SAVEPOINT {sp}; SAVEPOINT {sp}")));
                }
                self.file_tx = false;
                Some(Some(format!("RELEASE SAVEPOINT {sp}")))
            }
            "ROLLBACK" if words.iter().skip(1).take(2).any(|x| x == "TO") => {
                Some(Some(text.to_owned()))
            }
            "ROLLBACK" | "ABORT" => {
                if !self.file_tx {
                    return Some(None);
                }
                if chain {
                    return Some(Some(format!(
                        "ROLLBACK TO SAVEPOINT {sp}; RELEASE SAVEPOINT {sp}; SAVEPOINT {sp}"
                    )));
                }
                self.file_tx = false;
                Some(Some(format!(
                    "ROLLBACK TO SAVEPOINT {sp}; RELEASE SAVEPOINT {sp}"
                )))
            }
            "SAVEPOINT" | "RELEASE" => Some(Some(text.to_owned())),
            // The snapshot's transaction has already run statements, so these would fail;
            // they change nothing in the structure.
            "SET" if w(1) == "TRANSACTION" || (w(1) == "SESSION" && w(2) == "CHARACTERISTICS") => {
                self.counts.transaction_settings += 1;
                Some(None)
            }
            _ => None,
        }
    }

    /// After the file: `\connect` lines must all go to the file's one database.
    pub fn check_connects(&mut self, connects: &[(u64, String)]) -> DbResult<()> {
        let mut seen: Vec<String> = Vec::new();
        for (line, db) in connects {
            if !seen.iter().any(|s| s == db) {
                seen.push(db.clone());
            }
            if seen.len() > 1 {
                return Err(DbError::query(tr!(
                    SCHEMA_DIFF_LINE_LINE_FILE_USES_CONNECT,
                    line,
                    seen = seen.join(trs!(SCHEMA_DIFF_LIST_SEP))
                )));
            }
        }
        self.counts.database += connects.len() as u64;
        let _ = &self.pg_databases;
        Ok(())
    }

    pub fn home_name(&self) -> Option<&str> {
        self.home.as_deref()
    }
}

/// `CREATE INDEX CONCURRENTLY`, `DROP INDEX CONCURRENTLY`, `REINDEX … CONCURRENTLY`,
/// `REFRESH MATERIALIZED VIEW CONCURRENTLY`, `ALTER TABLE … DETACH PARTITION … CONCURRENTLY`
/// without the word: the same structure, and it runs inside a transaction. `None` when there
/// is nothing to drop.
fn without_concurrently(toks: &[Tok], words: &[String], text: &str) -> Option<String> {
    let w = |i: usize| words.get(i).map(String::as_str).unwrap_or("");
    let applies = matches!(w(0), "CREATE" | "DROP") && (w(1) == "INDEX" || w(2) == "INDEX")
        || w(0) == "REINDEX"
        || (w(0) == "REFRESH" && w(1) == "MATERIALIZED")
        || (w(0) == "ALTER" && w(1) == "TABLE");
    if !applies {
        return None;
    }
    let word = |t: &Tok, s: &str| t.kind == TokKind::Word && t.text.eq_ignore_ascii_case(s);
    let at = toks.iter().position(|t| word(t, "CONCURRENTLY"))?;
    if w(0) == "ALTER" && !toks[..at].iter().any(|t| word(t, "DETACH")) {
        return None;
    }
    let t = &toks[at];
    Some(format!("{}{}", &text[..t.start], text[t.end..].trim_start()))
}

/// The name after `skip` words: `CREATE DATABASE IF NOT EXISTS x` → `x`.
fn name_after(toks: &[Tok], skip: usize) -> Option<String> {
    let mut i = skip;
    while toks.get(i).is_some_and(|t| {
        t.word
            && matches!(
                t.text.to_ascii_uppercase().as_str(),
                "IF" | "NOT" | "EXISTS"
            )
    }) {
        i += 1;
    }
    toks.get(i)
        .filter(|t| matches!(t.kind, TokKind::Word | TokKind::Quoted))
        .map(|t| t.text.clone())
}

/// MySQL `/*!40101 SET … */` and `/*! … */`: the server runs what is inside, so the checks
/// look at it too.
pub fn unwrap_versioned(text: &str) -> String {
    if !text.contains("/*!") {
        return text.to_owned();
    }
    let mut out = String::with_capacity(text.len());
    let b = text.as_bytes();
    let mut i = 0;
    let mut open = 0usize;
    let mut quote: Option<u8> = None;
    while i < b.len() {
        let c = b[i];
        if let Some(q) = quote {
            if c == b'\\' && q != b'`' && i + 1 < b.len() && b[i + 1].is_ascii() {
                out.push_str(&text[i..i + 2]);
                i += 2;
                continue;
            }
            if c == q {
                quote = None;
            }
            let ch = text[i..].chars().next().unwrap_or(' ');
            out.push(ch);
            i += ch.len_utf8();
            continue;
        }
        if c == b'\'' || c == b'"' || c == b'`' {
            quote = Some(c);
            out.push(c as char);
            i += 1;
            continue;
        }
        if text[i..].starts_with("/*!") {
            i += 3;
            while i < b.len() && b[i].is_ascii_digit() {
                i += 1;
            }
            out.push(' ');
            open += 1;
            continue;
        }
        if open > 0 && text[i..].starts_with("*/") {
            open -= 1;
            out.push(' ');
            i += 2;
            continue;
        }
        // Multi-byte characters: copy the whole character.
        let ch = text[i..].chars().next().unwrap_or(' ');
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

// ---------------------------------------------------------------------------------------
// Lines the server never sees: psql meta-commands, COPY data, sqlite3 dot-commands
// ---------------------------------------------------------------------------------------

/// Takes out, line by line, what is not SQL: PostgreSQL `COPY … FROM stdin;` with its data
/// up to `\.`, psql meta-commands (`\connect`, `\restrict`, `\set`…), sqlite3 dot-commands.
/// pg_dump writes each of these on lines of their own.
pub struct LineFilter<R> {
    inner: R,
    kind: DbKind,
    line: Vec<u8>,
    pos: usize,
    in_copy: bool,
    n: u64,
    pub seen: Arc<Mutex<Seen>>,
}

#[derive(Debug, Default)]
pub struct Seen {
    /// `\connect` targets with their line.
    pub connects: Vec<(u64, String)>,
    pub copy_blocks: u64,
    pub meta: u64,
    /// Meta-commands that would read other files or run programs.
    pub refused: Option<(u64, String)>,
}

impl<R: BufRead> LineFilter<R> {
    pub fn new(inner: R, kind: DbKind) -> Self {
        Self {
            inner,
            kind,
            line: Vec::new(),
            pos: 0,
            in_copy: false,
            n: 0,
            seen: Arc::new(Mutex::new(Seen::default())),
        }
    }

    /// The next line to pass on (`false` at the end).
    fn next_line(&mut self) -> io::Result<bool> {
        {
            self.line.clear();
            self.pos = 0;
            if self.inner.read_until(b'\n', &mut self.line)? == 0 {
                return Ok(false);
            }
            self.n += 1;
            let text = String::from_utf8_lossy(&self.line);
            let t = text.trim();
            let mut seen = self.seen.lock().unwrap_or_else(|e| e.into_inner());
            // Lines taken out become empty lines, so line numbers in messages stay right.
            if self.in_copy {
                if t == "\\." {
                    self.in_copy = false;
                }
                self.line.clear();
                self.line.push(b'\n');
                return Ok(true);
            }
            match self.kind {
                DbKind::Postgres => {
                    let up = t.to_ascii_uppercase();
                    if up.starts_with("COPY ") && up.ends_with("FROM STDIN;") {
                        self.in_copy = true;
                        seen.copy_blocks += 1;
                        self.line.clear();
                        self.line.push(b'\n');
                        return Ok(true);
                    }
                    if let Some(cmd) = t.strip_prefix('\\') {
                        let mut parts = cmd.split_whitespace();
                        let name = parts.next().unwrap_or("");
                        match name {
                            "connect" | "c" => {
                                let db = parts
                                    .next()
                                    .unwrap_or("")
                                    .trim_matches('"')
                                    .trim_matches('\'')
                                    .to_owned();
                                seen.connects.push((self.n, db));
                            }
                            "i" | "ir" | "include" | "include_relative" | "copy" | "!" | "o"
                            | "out" | "g" | "gx" | "gexec" | "w" | "write" => {
                                if seen.refused.is_none() {
                                    seen.refused = Some((self.n, format!("\\{name}")));
                                }
                            }
                            _ => seen.meta += 1,
                        }
                        // The rest of a `\connect` line is not SQL either.
                        self.line.clear();
                        self.line.push(b'\n');
                        return Ok(true);
                    }
                }
                DbKind::Sqlite => {
                    let b = t.as_bytes();
                    if b.first() == Some(&b'.') && b.get(1).is_some_and(|c| c.is_ascii_alphabetic())
                    {
                        seen.meta += 1;
                        self.line.clear();
                        self.line.push(b'\n');
                        return Ok(true);
                    }
                }
                _ => {}
            }
            Ok(true)
        }
    }
}

impl<R: BufRead> Read for LineFilter<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.pos >= self.line.len() && !self.next_line()? {
            return Ok(0);
        }
        let n = (self.line.len() - self.pos).min(buf.len());
        buf[..n].copy_from_slice(&self.line[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

// ---------------------------------------------------------------------------------------
// Running the file
// ---------------------------------------------------------------------------------------

/// Runs the file's statements on `conn` (already in the temporary database / schema).
/// Stops at the first error and when the job is cancelled.
pub async fn run(
    conn: &dyn RelationalConnection,
    path: &Path,
    rw: &mut Rewriter,
    job: &Arc<Job>,
) -> DbResult<Counts> {
    let kind = rw.mode.kind();
    let file_name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let open = || {
        File::open(path).map_err(|e| {
            DbError::config(tr!(SCHEMA_DIFF_CANT_OPEN_PATH_E, path = path.display(), e))
        })
    };
    let enc = encoding::settle(path, encoding::Pick::Auto, true, false, job).await?;
    let decoded = BufReader::with_capacity(256 * 1024, DecodeReader::new(open()?, enc));
    let filter = LineFilter::new(decoded, kind);
    let seen = filter.seen.clone();
    let mut statements = StatementReader::new(filter, Dialect::from(kind));
    loop {
        job.check()?;
        let Some(st) = statements
            .next_statement()
            .map_err(|e| DbError::query(tr!(SCHEMA_DIFF_COULDNT_READ_FILE_E, e)))?
        else {
            break;
        };
        if let Some((line, cmd)) = seen
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .refused
            .clone()
        {
            return Err(DbError::query(tr!(
                SCHEMA_DIFF_LINE_LINE_FILE_HAS_PSQL,
                line,
                cmd
            )));
        }
        let Some(sql) = rw.prepare(&st.text, st.line)? else {
            continue;
        };
        let exec = conn.execute(&sql, 0);
        tokio::pin!(exec);
        let r = tokio::select! {
            r = &mut exec => r,
            _ = job.cancelled() => {
                let _ = conn.cancel().await;
                let _ = (&mut exec).await;
                return Err(job::cancelled());
            }
        };
        if let Err(e) = r {
            let mut err = DbError::query(tr!(
                SCHEMA_DIFF_STATEMENT_LINE_LINE_FILE_NAME,
                file_name,
                line = st.line,
                message = e.message
            ));
            err.code = e.code.clone();
            err.detail = Some(job::excerpt(&sql, 400));
            return Err(err.with_hint(trs!(SCHEMA_DIFF_FILE_MUST_RUN_SUCCESSFULLY_SCRATCH)));
        }
        rw.counts.run += 1;
    }
    let seen = std::mem::take(&mut *seen.lock().unwrap_or_else(|e| e.into_inner()));
    if let Some((line, cmd)) = seen.refused {
        return Err(DbError::query(tr!(
            SCHEMA_DIFF_LINE_LINE_FILE_HAS_PSQL,
            line,
            cmd
        )));
    }
    rw.check_connects(&seen.connects)?;
    rw.counts.data += seen.copy_blocks;
    rw.counts.admin += seen.meta;
    Ok(rw.counts.clone())
}

/// One line for the notes: what ran, what was skipped.
pub fn describe(c: &Counts) -> String {
    let mut s = tr!(SCHEMA_DIFF_RAN_RUN, run = job::count(c.run));
    let mut skipped = Vec::new();
    if c.data > 0 {
        skipped.push(tr!(SCHEMA_DIFF_DATA_STATEMENTS, data = job::count(c.data)));
    }
    if c.admin > 0 {
        skipped.push(tr!(
            SCHEMA_DIFF_ADMIN_ACCOUNT_PRIVILEGE_OWNER_CLIENT,
            admin = job::count(c.admin)
        ));
    }
    if c.database > 0 {
        skipped.push(tr!(
            SCHEMA_DIFF_DATABASE_CREATE_SWITCH_DATABASE_STATEMENTS,
            database = job::count(c.database)
        ));
    }
    if c.maintenance > 0 {
        skipped.push(tr!(
            SCHEMA_DIFF_MAINTENANCE_COMMANDS,
            maintenance = job::count(c.maintenance)
        ));
    }
    if c.transaction_settings > 0 {
        skipped.push(tr!(
            SCHEMA_DIFF_TRANSACTION_SETTINGS,
            settings = job::count(c.transaction_settings)
        ));
    }
    if !skipped.is_empty() {
        s.push_str(trs!(SCHEMA_DIFF_SKIPPED));
        s.push_str(&skipped.join(trs!(SCHEMA_DIFF_LIST_SEP)));
    }
    s
}

/// `app.seq` / `"app".seq` → the schema and the rest, both cut from the text itself: in
/// lower case it can be of another length (`İ`).
fn split_schema(name: &str) -> Option<(&str, &str)> {
    match name.strip_prefix('"') {
        Some(quoted) => quoted.split_once("\"."),
        None => name.split_once('.'),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn my(existing: &[&str]) -> Rewriter {
        Rewriter::new(
            Mode::Mysql {
                temp: "dbclient_tmp_1".into(),
            },
            Some("shop"),
            &existing.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
        )
    }

    /// `İ` is longer in lower case, `K` (the Kelvin sign) shorter: the sequence's name was cut
    /// in the wrong place, or the app ended.
    #[test]
    fn a_schema_that_changes_its_length_in_lower_case() {
        for schema in ["İ", "İstanbul", "KK", "客户"] {
            for (typed, seq) in [(format!("\"{schema}\""), "数_id_seq"), (schema.to_owned(), "é_seq"), (format!("\"{schema}\""), "s")] {
                let mut r = Rewriter::new(Mode::PgSchema { temp: "tmp_2".into() }, Some(schema), &[]);
                let got = r
                    .prepare(&format!("CREATE TABLE \"{schema}\".t (id int DEFAULT nextval('{typed}.{seq}'::regclass))"), 1)
                    .unwrap()
                    .unwrap();
                assert_eq!(got, format!("CREATE TABLE \"tmp_2\".t (id int DEFAULT nextval('\"tmp_2\".{seq}'::regclass))"));
            }
        }
        assert_eq!(split_schema("\"a.b\".c"), Some(("a.b", "c")));
        assert_eq!(split_schema("seq"), None);
    }

    #[test]
    fn mysql_database_of_the_file_goes_to_the_temporary_one() {
        let mut r = my(&["shop", "crm", "mysql"]);
        assert_eq!(r.prepare("CREATE DATABASE /*!32312 IF NOT EXISTS*/ `shop` /*!40100 DEFAULT CHARACTER SET utf8mb4 */", 1).unwrap(), None);
        assert_eq!(r.prepare("USE `shop`", 2).unwrap(), None);
        assert_eq!(
            r.prepare(
                "CREATE TABLE `shop`.`t` (id int, note varchar(9) DEFAULT 'shop.x')",
                3
            )
            .unwrap()
            .unwrap(),
            "CREATE TABLE `dbclient_tmp_1`.`t` (id int, note varchar(9) DEFAULT 'shop.x')"
        );
        // Table.column is left alone; information_schema is fine.
        assert_eq!(
            r.prepare("CREATE VIEW v AS SELECT t.id FROM t", 4)
                .unwrap()
                .unwrap(),
            "CREATE VIEW v AS SELECT t.id FROM t"
        );
        assert!(r
            .prepare(
                "CREATE VIEW w AS SELECT 1 FROM information_schema.tables",
                5
            )
            .unwrap()
            .is_some());
        // Another database on the server: refused.
        let e = r
            .prepare("DROP TABLE IF EXISTS crm.customers", 6)
            .unwrap_err();
        assert!(
            e.message.contains("第 6 行") && e.message.contains("crm"),
            "{}",
            e.message
        );
        // A second database in the file.
        assert!(r
            .prepare("USE crm", 7)
            .unwrap_err()
            .message
            .contains("不止一个"));
        assert_eq!(r.counts.database, 2);
    }

    #[test]
    fn mysql_dump_specials() {
        let mut r = my(&[]);
        assert_eq!(r.prepare("INSERT INTO t VALUES (1)", 1).unwrap(), None);
        assert_eq!(r.prepare("LOCK TABLES `t` WRITE", 1).unwrap(), None);
        assert_eq!(
            r.prepare("/*!40000 ALTER TABLE `t` DISABLE KEYS */", 1)
                .unwrap()
                .unwrap()
                .trim(),
            "ALTER TABLE `t` DISABLE KEYS"
        );
        assert_eq!(r.prepare("SET @@SESSION.SQL_LOG_BIN= 0", 1).unwrap(), None);
        assert_eq!(
            r.prepare("SET @@GLOBAL.GTID_PURGED=/*!80000 '+'*/ ''", 1)
                .unwrap(),
            None
        );
        assert_eq!(
            r.prepare("GRANT SELECT ON shop.* TO 'x'@'%'", 1).unwrap(),
            None
        );
        assert_eq!(
            r.prepare("CREATE USER 'x'@'%' IDENTIFIED BY 'pw'", 1)
                .unwrap(),
            None
        );
        let trig = r.prepare("/*!50003 CREATE*/ /*!50017 DEFINER=`root`@`%`*/ /*!50003 TRIGGER trg BEFORE INSERT ON `t` FOR EACH ROW SET NEW.a = 1 */", 1).unwrap().unwrap();
        assert!(
            !trig.contains("DEFINER") && trig.contains("TRIGGER trg"),
            "{trig}"
        );
        assert_eq!(r.counts.data, 2);
        assert_eq!(r.counts.admin, 4);
        assert!(r.prepare("-- only a comment", 1).unwrap().is_none());
    }

    #[test]
    fn postgres_database_mode_runs_the_file_as_is() {
        let mut r = Rewriter::new(Mode::PgDatabase, Some("public"), &[]);
        assert_eq!(
            r.prepare("CREATE DATABASE shop WITH TEMPLATE = template0", 1)
                .unwrap(),
            None
        );
        assert_eq!(
            r.prepare("ALTER DATABASE shop OWNER TO alice", 2).unwrap(),
            None
        );
        assert_eq!(
            r.prepare("ALTER TABLE public.t OWNER TO alice", 3).unwrap(),
            None
        );
        assert_eq!(
            r.prepare("SELECT pg_catalog.setval('public.t_id_seq', 5, true)", 4)
                .unwrap(),
            None
        );
        let s = "SELECT pg_catalog.set_config('search_path', '', false)";
        assert_eq!(r.prepare(s, 5).unwrap().unwrap(), s);
        let s = "CREATE TABLE app.t (id int)";
        assert_eq!(r.prepare(s, 6).unwrap().unwrap(), s);
        assert_eq!(
            r.counts,
            Counts {
                run: 0,
                data: 1,
                admin: 2,
                database: 1,
                maintenance: 0,
                transaction_settings: 0
            }
        );
    }

    #[test]
    fn file_transactions_take_effect_inside_the_snapshot_transaction() {
        let mut r = Rewriter::new(Mode::PgSchema { temp: "dbclient_tmp_9".into() }, Some("public"), &[]);
        // The savepoint name has a random suffix; written as `SP` here.
        let sp = r.file_tx_name.clone();
        assert!(sp.starts_with("dbclient_file_tx_") && sp.len() > "dbclient_file_tx_".len() + 16, "{sp}");
        assert_ne!(sp, Rewriter::new(Mode::PgSchema { temp: "x".into() }, None, &[]).file_tx_name);
        let p = |r: &mut Rewriter, s: &str| r.prepare(s, 1).unwrap().map(|x| x.replace(&sp, "SP"));
        // Outside the file's own transaction, COMMIT / ROLLBACK do nothing (as PostgreSQL).
        assert_eq!(p(&mut r, "COMMIT"), None);
        assert_eq!(p(&mut r, "ROLLBACK"), None);
        assert_eq!(p(&mut r, "BEGIN").as_deref(), Some("SAVEPOINT SP"));
        assert_eq!(p(&mut r, "BEGIN"), None);
        assert_eq!(p(&mut r, "SAVEPOINT s1").as_deref(), Some("SAVEPOINT s1"));
        assert_eq!(p(&mut r, "ROLLBACK TO SAVEPOINT s1").as_deref(), Some("ROLLBACK TO SAVEPOINT s1"));
        assert_eq!(p(&mut r, "rollback work to s1").as_deref(), Some("rollback work to s1"));
        assert_eq!(p(&mut r, "RELEASE s1").as_deref(), Some("RELEASE s1"));
        assert_eq!(p(&mut r, "COMMIT").as_deref(), Some("RELEASE SAVEPOINT SP"));
        assert_eq!(p(&mut r, "START TRANSACTION ISOLATION LEVEL SERIALIZABLE").as_deref(), Some("SAVEPOINT SP"));
        assert_eq!(
            p(&mut r, "ROLLBACK").as_deref(),
            Some("ROLLBACK TO SAVEPOINT SP; RELEASE SAVEPOINT SP")
        );
        assert_eq!(p(&mut r, "begin work").as_deref(), Some("SAVEPOINT SP"));
        assert_eq!(p(&mut r, "END").as_deref(), Some("RELEASE SAVEPOINT SP"));
        assert_eq!(p(&mut r, "BEGIN"), Some("SAVEPOINT SP".into()));
        assert_eq!(p(&mut r, "ABORT").as_deref(), Some("ROLLBACK TO SAVEPOINT SP; RELEASE SAVEPOINT SP"));
        // CONCURRENTLY dropped.
        assert_eq!(
            p(&mut r, "CREATE UNIQUE INDEX CONCURRENTLY IF NOT EXISTS i ON public.t (v)").as_deref(),
            Some("CREATE UNIQUE INDEX IF NOT EXISTS i ON \"dbclient_tmp_9\".t (v)")
        );
        assert_eq!(p(&mut r, "DROP INDEX CONCURRENTLY i").as_deref(), Some("DROP INDEX i"));
        assert_eq!(p(&mut r, "REINDEX TABLE CONCURRENTLY t").as_deref(), Some("REINDEX TABLE t"));
        assert_eq!(
            p(&mut r, "REFRESH MATERIALIZED VIEW CONCURRENTLY mv").as_deref(),
            Some("REFRESH MATERIALIZED VIEW mv")
        );
        assert_eq!(
            p(&mut r, "ALTER TABLE p DETACH PARTITION p1 CONCURRENTLY").as_deref(),
            Some("ALTER TABLE p DETACH PARTITION p1 ")
        );
        // A column named concurrently stays.
        assert_eq!(p(&mut r, "CREATE INDEX i2 ON t (\"concurrently\")").as_deref(), Some("CREATE INDEX i2 ON t (\"concurrently\")"));
        assert_eq!(p(&mut r, "ALTER TABLE t ADD COLUMN concurrently int").as_deref(), Some("ALTER TABLE t ADD COLUMN concurrently int"));
        // Maintenance: skipped and counted on their own, not as accounts / privileges.
        for s in ["VACUUM ANALYZE t", "VACUUM", "ALTER SYSTEM SET work_mem = '1GB'", "CHECKPOINT", "CLUSTER", "REINDEX DATABASE x", "ANALYZE t"] {
            assert_eq!(p(&mut r, s), None, "{s}");
        }
        assert_eq!(r.counts.maintenance, 7);
        // Transaction settings: too late inside the snapshot's transaction, skipped.
        for s in ["SET TRANSACTION ISOLATION LEVEL SERIALIZABLE", "set session characteristics as transaction read write"] {
            assert_eq!(p(&mut r, s), None, "{s}");
        }
        assert_eq!(r.counts.transaction_settings, 2);
        assert_eq!(p(&mut r, "SET LOCAL statement_timeout = 0").as_deref(), Some("SET LOCAL statement_timeout = 0"));
        assert_eq!(r.counts.admin, 0);
        assert!(describe(&r.counts).contains("VACUUM"));
        // Not in a transaction (PostgreSQL database mode, direct): nothing changes.
        let mut d = Rewriter::new(Mode::PgDatabase, Some("public"), &[]);
        assert_eq!(p(&mut d, "BEGIN").as_deref(), Some("BEGIN"));
        assert_eq!(p(&mut d, "CREATE INDEX CONCURRENTLY i ON t (v)").as_deref(), Some("CREATE INDEX CONCURRENTLY i ON t (v)"));
    }

    #[test]
    fn postgres_schema_mode_rewrites_the_file_schema() {
        let mut r = Rewriter::new(
            Mode::PgSchema {
                temp: "dbclient_tmp_2".into(),
            },
            Some("public"),
            &[
                "public".into(),
                "app".into(),
                "crm".into(),
                "pg_catalog".into(),
            ],
        );
        assert_eq!(
            r.prepare("CREATE SCHEMA IF NOT EXISTS app", 1).unwrap(),
            None
        );
        assert_eq!(
            r.prepare("SET search_path = app, public", 2)
                .unwrap()
                .unwrap(),
            "SET LOCAL search_path TO \"dbclient_tmp_2\""
        );
        assert_eq!(
            r.prepare("CREATE TABLE app.t (id int DEFAULT nextval('app.t_id_seq'::regclass), b int REFERENCES app.u)", 3).unwrap().unwrap(),
            "CREATE TABLE \"dbclient_tmp_2\".t (id int DEFAULT nextval('\"dbclient_tmp_2\".t_id_seq'::regclass), b int REFERENCES \"dbclient_tmp_2\".u)"
        );
        assert!(r
            .prepare("SELECT pg_catalog.set_config('search_path', '', false)", 4)
            .unwrap()
            .unwrap()
            .contains("dbclient_tmp_2"));
        assert!(r
            .prepare("CREATE TABLE crm.x (id int)", 5)
            .unwrap_err()
            .message
            .contains("crm"));
        assert!(r
            .prepare("CREATE SCHEMA other", 6)
            .unwrap_err()
            .message
            .contains("不止一个"));
        assert!(r
            .prepare("CREATE VIEW v AS SELECT pg_catalog.now()", 7)
            .unwrap()
            .is_some());
    }

    #[test]
    fn versioned_comments_are_opened() {
        assert_eq!(
            unwrap_versioned("/*!40101 SET NAMES utf8 */"),
            "  SET NAMES utf8  "
        );
        assert_eq!(unwrap_versioned("SELECT '/*!x*/'"), "SELECT '/*!x*/'");
        assert_eq!(
            unwrap_versioned("SELECT '中文\\'' /*!50001 , 1 */"),
            "SELECT '中文\\''   , 1  "
        );
    }

    #[test]
    fn line_filter_drops_copy_data_and_meta_commands() {
        let src = "\\restrict abc\nSET x = 1;\nCOPY public.t (a, b) FROM stdin;\n1\t'x;\n2\tfoo\n\\.\n\n\\connect shop\nCREATE TABLE t (a int);\n";
        let mut f = LineFilter::new(BufReader::new(src.as_bytes()), DbKind::Postgres);
        let mut out = String::new();
        f.read_to_string(&mut out).unwrap();
        assert_eq!(out, "\nSET x = 1;\n\n\n\n\n\n\nCREATE TABLE t (a int);\n");
        let seen = f.seen.lock().unwrap();
        assert_eq!(seen.copy_blocks, 1);
        assert_eq!(seen.meta, 1);
        assert_eq!(seen.connects, vec![(8, "shop".to_owned())]);
    }

    #[test]
    fn several_connect_targets_are_refused() {
        let mut r = Rewriter::new(Mode::PgDatabase, None, &[]);
        assert!(r
            .check_connects(&[(1, "a".into()), (9, "a".into())])
            .is_ok());
        assert!(r
            .check_connects(&[(1, "a".into()), (9, "b".into())])
            .unwrap_err()
            .message
            .contains("第 9 行"));
    }
}
