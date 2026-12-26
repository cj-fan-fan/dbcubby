//! Where notes live: `notes/<connection id>.json` in the data directory (release and
//! development builds keep separate ones), one file per connection with its databases;
//! collected facts in `notes/<connection id>.facts/<database>.json`, one file per database (a
//! cache, never exported); the agents' proposals in `notes/proposals.json`.
//!
//! - Every write goes to a temporary file first and is renamed over the old one, so a crash
//!   never leaves half a file.
//! - Each connection has one write lock: reading the current notes, changing them,
//!   normalizing, writing the file and replacing the cached copy all happen under it, so
//!   the window and agents writing at the same time never lose each other's changes.
//! - A file that cannot be read (permissions, disk errors) is an error, never "empty": the
//!   next save would overwrite it. A damaged file is set aside as `….bak-<time>` and the
//!   window is told once.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use serde::{de::DeserializeOwned, Deserialize, Serialize};

use super::facts::{DbFacts, TableFacts};
use super::model::DbNotes;
use super::proposals::Proposal;
use crate::error::{DbError, DbResult};

pub const FORMAT: u32 = 1;

/// database → notes.
pub type ConnectionNotes = BTreeMap<String, DbNotes>;

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct NotesFile {
    #[serde(default)]
    version: u32,
    #[serde(default)]
    databases: ConnectionNotes,
}

/// The facts file of the first 1.8.0 builds (all databases in one file), read once and split.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct OldFactsFile {
    #[serde(default)]
    databases: BTreeMap<String, DbFacts>,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct FactsFile {
    #[serde(default)]
    version: u32,
    #[serde(default)]
    database: String,
    #[serde(default)]
    facts: DbFacts,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ProposalsFile {
    #[serde(default)]
    version: u32,
    #[serde(default)]
    proposals: Vec<Proposal>,
}

/// Most proposals waiting at once, in all; new ones are refused beyond (old ones are never
/// dropped to make room).
pub const MAX_PROPOSALS: usize = 2000;
/// Most proposals waiting for one database of one connection.
pub const MAX_PROPOSALS_PER_DB: usize = 300;
/// Most proposals waiting for one connection, whatever their database or client (a client
/// can come back under another name).
pub const MAX_PROPOSALS_PER_CONNECTION: usize = 500;
/// Most proposals waiting from one MCP client.
pub const MAX_PROPOSALS_PER_CLIENT: usize = 500;
/// Most characters of all waiting proposals together.
pub const MAX_PROPOSAL_CHARS: usize = 2_000_000;

pub struct Notes {
    dir: PathBuf,
    notes: Mutex<HashMap<String, Arc<ConnectionNotes>>>,
    facts: Mutex<HashMap<(String, String), Arc<DbFacts>>>,
    /// One write lock per connection (notes and facts).
    writers: Mutex<HashMap<String, Arc<Mutex<()>>>>,
    proposals: Mutex<Option<Vec<Proposal>>>,
    /// Damaged files set aside since the window last asked.
    damaged: Mutex<Vec<String>>,
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// File names come from connection ids (uuids) and database names; other names are hashed,
/// so no name can point outside the folder.
pub(crate) fn safe_id(id: &str) -> DbResult<String> {
    if id.is_empty() {
        return Err(DbError::config(trs!(NOTES_CONNECTION_ID_EMPTY)));
    }
    Ok(safe_name(id))
}

fn safe_name(id: &str) -> String {
    if !id.is_empty()
        && id.len() <= 64
        && !id.starts_with("h-")
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return id.to_owned();
    }
    use sha2::Digest;
    let h = sha2::Sha256::digest(id.as_bytes());
    format!(
        "h-{}",
        h.iter()
            .take(16)
            .map(|b| format!("{b:02x}"))
            .collect::<String>()
    )
}

/// A database's facts file name. Names that differ only in case (`Shop` and `shop`, both
/// possible in PostgreSQL) would be one file on a case-insensitive disk, so a name with
/// capitals gets a hash of the exact name after it.
fn facts_file_name(database: &str) -> String {
    if database.is_empty() {
        return "_".to_owned();
    }
    let name = safe_name(database);
    if name.starts_with("h-") || !database.chars().any(|c| c.is_ascii_uppercase()) {
        return name;
    }
    use sha2::Digest;
    let h = sha2::Sha256::digest(database.as_bytes());
    format!(
        "{name}-{}",
        h.iter()
            .take(4)
            .map(|b| format!("{b:02x}"))
            .collect::<String>()
    )
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Reads a JSON file: missing = empty; damaged = set aside (`.bak-<time>`) and empty, with a
/// note for the window; unreadable = an error.
fn read_json<T: DeserializeOwned + Default>(
    path: &Path,
    damaged: &Mutex<Vec<String>>,
) -> DbResult<T> {
    let bytes = match crate::platform::read_file(path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(T::default()),
        Err(e) => {
            return Err(
                DbError::config(tr!(NOTES_CANT_READ_PATH_E, path = path.display(), e))
                    .with_hint(trs!(NOTES_CHECK_FILES_PERMISSIONS_UNTIL_FIXED)),
            )
        }
    };
    match serde_json::from_slice(&bytes) {
        Ok(v) => Ok(v),
        Err(_) => {
            let name = path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            let aside = path.with_file_name(format!("{name}.bak-{}", now_ms()));
            crate::platform::replace_file(path, &aside).map_err(|e| {
                DbError::config(tr!(
                    NOTES_PATH_DAMAGED_COULDNT_RENAMED_ASIDE,
                    path = path.display(),
                    e
                ))
            })?;
            lock(damaged).push(tr!(
                NOTES_PATH_WAS_DAMAGED_RENAMED_ASIDE,
                path = path.display(),
                aside = aside.display()
            ));
            Ok(T::default())
        }
    }
}

pub fn write_atomic(path: &Path, bytes: &[u8]) -> DbResult<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension(format!(
        "tmp-{}",
        &uuid::Uuid::new_v4().simple().to_string()[..8]
    ));
    std::fs::write(&tmp, bytes)?;
    if let Err(e) = crate::platform::replace_file(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e.into());
    }
    Ok(())
}

impl Notes {
    /// `data_dir`: the app's data directory (notes go in its `notes` folder).
    pub fn new(data_dir: &Path) -> Self {
        Self {
            dir: data_dir.join("notes"),
            notes: Mutex::new(HashMap::new()),
            facts: Mutex::new(HashMap::new()),
            writers: Mutex::new(HashMap::new()),
            proposals: Mutex::new(None),
            damaged: Mutex::new(Vec::new()),
        }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Damaged files set aside since the last call (shown once in the window).
    pub fn take_damaged(&self) -> Vec<String> {
        std::mem::take(&mut *lock(&self.damaged))
    }

    fn notes_path(&self, conn_id: &str) -> DbResult<PathBuf> {
        Ok(self.dir.join(format!("{}.json", safe_id(conn_id)?)))
    }

    fn old_facts_path(&self, conn_id: &str) -> DbResult<PathBuf> {
        Ok(self.dir.join(format!("{}.facts.json", safe_id(conn_id)?)))
    }

    fn facts_dir(&self, conn_id: &str) -> DbResult<PathBuf> {
        Ok(self.dir.join(format!("{}.facts", safe_id(conn_id)?)))
    }

    fn facts_path(&self, conn_id: &str, database: &str) -> DbResult<PathBuf> {
        Ok(self
            .facts_dir(conn_id)?
            .join(format!("{}.json", facts_file_name(database))))
    }

    /// Reads one database's facts file; a file that belongs to another database (an older
    /// name, a copied file) counts as none.
    fn read_facts_file(&self, conn_id: &str, database: &str) -> DbResult<DbFacts> {
        let file: FactsFile = read_json(&self.facts_path(conn_id, database)?, &self.damaged)?;
        Ok(if file.database == database {
            file.facts
        } else {
            DbFacts::default()
        })
    }

    /// The write lock of a connection.
    fn writer(&self, conn_id: &str) -> Arc<Mutex<()>> {
        lock(&self.writers)
            .entry(conn_id.to_owned())
            .or_default()
            .clone()
    }

    fn cached(&self, conn_id: &str) -> Option<Arc<ConnectionNotes>> {
        lock(&self.notes).get(conn_id).cloned()
    }

    /// All the notes of a connection, read from disk once, then kept. A file that cannot be
    /// read is an error.
    pub fn try_connection(&self, conn_id: &str) -> DbResult<Arc<ConnectionNotes>> {
        if let Some(n) = self.cached(conn_id) {
            return Ok(n);
        }
        let loaded =
            Arc::new(read_json::<NotesFile>(&self.notes_path(conn_id)?, &self.damaged)?.databases);
        Ok(lock(&self.notes)
            .entry(conn_id.to_owned())
            .or_insert(loaded)
            .clone())
    }

    /// All the notes of a connection; empty when they cannot be read (for showing only —
    /// writes go through [`Self::update`], which refuses then).
    pub fn connection(&self, conn_id: &str) -> Arc<ConnectionNotes> {
        self.try_connection(conn_id).unwrap_or_default()
    }

    pub fn get(&self, conn_id: &str, database: &str) -> DbNotes {
        self.connection(conn_id)
            .get(database)
            .cloned()
            .unwrap_or_default()
    }

    /// Changes one database's notes: `f` edits a copy, which is normalized and written;
    /// nothing changes when `f` or the write fails. Runs under the connection's write lock.
    pub fn update<R>(
        &self,
        conn_id: &str,
        database: &str,
        f: impl FnOnce(&mut DbNotes, i64) -> DbResult<R>,
    ) -> DbResult<(R, DbNotes)> {
        let w = self.writer(conn_id);
        let _g = lock(&w);
        let current = self.try_connection(conn_id)?;
        let mut all = (*current).clone();
        let mut db = all.get(database).cloned().unwrap_or_default();
        let r = f(&mut db, now_ms())?;
        db.normalize()?;
        if db.is_empty() {
            all.remove(database);
        } else {
            all.insert(database.to_owned(), db.clone());
        }
        self.write_connection(conn_id, all)?;
        Ok((r, db))
    }

    /// Writes and caches a connection's notes (the caller holds its write lock).
    fn write_connection(&self, conn_id: &str, all: ConnectionNotes) -> DbResult<()> {
        let path = self.notes_path(conn_id)?;
        if all.is_empty() {
            match std::fs::remove_file(&path) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
        } else {
            let file = NotesFile {
                version: FORMAT,
                databases: all,
            };
            write_atomic(&path, &serde_json::to_vec(&file)?)?;
            lock(&self.notes).insert(conn_id.to_owned(), Arc::new(file.databases));
            return Ok(());
        }
        lock(&self.notes).insert(conn_id.to_owned(), Arc::new(all));
        Ok(())
    }

    /// The notes of a connection to put in a `.dbconn` export.
    pub fn of_connection(&self, conn_id: &str) -> ConnectionNotes {
        (*self.connection(conn_id)).clone()
    }

    /// Imported notes (connection import): what the file says wins, item by item; what only
    /// this machine has stays. Returns the previous notes (to undo) and the number of tables
    /// and terms brought in.
    pub fn import(
        &self,
        sets: &[(String, ConnectionNotes)],
    ) -> DbResult<(Vec<(String, ConnectionNotes)>, usize)> {
        let mut undo = Vec::new();
        let mut count = 0;
        for (conn_id, dbs) in sets {
            let w = self.writer(conn_id);
            let g = lock(&w);
            let before = match self.try_connection(conn_id) {
                Ok(b) => (*b).clone(),
                Err(e) => {
                    drop(g);
                    let _ = self.restore(&undo);
                    return Err(e);
                }
            };
            let mut all = before.clone();
            for (db, theirs) in dbs {
                let mut theirs = theirs.clone();
                if theirs.normalize().is_err() {
                    continue;
                }
                count += theirs.tables.len() + theirs.terms.len() + theirs.examples.len();
                let mine = all.entry(db.clone()).or_default();
                super::merge::take_all(mine, &theirs);
                let _ = mine.normalize();
            }
            all.retain(|_, d| !d.is_empty());
            let r = self.write_connection(conn_id, all);
            drop(g);
            if let Err(e) = r {
                let _ = self.restore(&undo);
                return Err(e);
            }
            undo.push((conn_id.clone(), before));
        }
        Ok((undo, count))
    }

    /// Puts back what [`Self::import`] returned.
    pub fn restore(&self, undo: &[(String, ConnectionNotes)]) -> DbResult<()> {
        for (conn_id, before) in undo {
            let w = self.writer(conn_id);
            let _g = lock(&w);
            self.write_connection(conn_id, before.clone())?;
        }
        Ok(())
    }

    /// Forgets a connection's notes and facts (deleted, and the owner chose to delete its
    /// notes too).
    pub fn remove_connection(&self, conn_id: &str) -> DbResult<()> {
        {
            let w = self.writer(conn_id);
            let _g = lock(&w);
            self.write_connection(conn_id, ConnectionNotes::new())?;
            if let Ok(p) = self.old_facts_path(conn_id) {
                let _ = std::fs::remove_file(p);
            }
            if let Ok(d) = self.facts_dir(conn_id) {
                match std::fs::remove_dir_all(&d) {
                    Ok(()) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => return Err(e.into()),
                }
            }
            lock(&self.facts).retain(|(c, _), _| c != conn_id);
        }
        self.remove_proposals_of(conn_id)
    }

    /// Drops the waiting proposals of a connection (deleted: whether its notes stay or not).
    pub fn remove_proposals_of(&self, conn_id: &str) -> DbResult<()> {
        let mut p = self.proposals_lock();
        let list = self.proposals_loaded(&mut p)?;
        let before = list.len();
        let rest: Vec<Proposal> = list
            .iter()
            .filter(|x| x.conn_id != conn_id)
            .cloned()
            .collect();
        if rest.len() != before {
            self.write_proposals(&rest)?;
            *list = rest;
        }
        Ok(())
    }

    /// Whether a connection has notes (asked before deleting it).
    pub fn has_notes(&self, conn_id: &str) -> bool {
        !self.connection(conn_id).is_empty()
    }

    // ---- Facts ---------------------------------------------------------------------------

    /// Splits a facts file of the earlier layout into one file per database (once).
    fn migrate_facts(&self, conn_id: &str) -> DbResult<()> {
        let old = self.old_facts_path(conn_id)?;
        if !old.exists() {
            return Ok(());
        }
        let file: OldFactsFile = read_json(&old, &self.damaged)?;
        for (db, facts) in file.databases {
            self.write_facts(conn_id, &db, facts)?;
        }
        let _ = std::fs::remove_file(&old);
        Ok(())
    }

    fn write_facts(&self, conn_id: &str, database: &str, facts: DbFacts) -> DbResult<()> {
        let path = self.facts_path(conn_id, database)?;
        let file = FactsFile {
            version: FORMAT,
            database: database.to_owned(),
            facts,
        };
        write_atomic(&path, &serde_json::to_vec(&file)?)?;
        lock(&self.facts).insert(
            (conn_id.to_owned(), database.to_owned()),
            Arc::new(file.facts),
        );
        Ok(())
    }

    fn try_facts(&self, conn_id: &str, database: &str) -> DbResult<Arc<DbFacts>> {
        let key = (conn_id.to_owned(), database.to_owned());
        if let Some(f) = lock(&self.facts).get(&key) {
            return Ok(f.clone());
        }
        {
            let w = self.writer(conn_id);
            let _g = lock(&w);
            self.migrate_facts(conn_id)?;
        }
        if let Some(f) = lock(&self.facts).get(&key) {
            return Ok(f.clone());
        }
        let facts = self.read_facts_file(conn_id, database)?;
        Ok(lock(&self.facts)
            .entry(key)
            .or_insert(Arc::new(facts))
            .clone())
    }

    pub fn facts(&self, conn_id: &str, database: &str) -> DbFacts {
        self.try_facts(conn_id, database)
            .map(|f| (*f).clone())
            .unwrap_or_default()
    }

    /// The databases of a connection that have facts.
    fn facts_databases(&self, conn_id: &str) -> DbResult<Vec<String>> {
        self.migrate_facts(conn_id)?;
        let dir = self.facts_dir(conn_id)?;
        let mut out = Vec::new();
        let entries = match std::fs::read_dir(&dir) {
            Ok(e) => e,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(out),
            Err(e) => return Err(e.into()),
        };
        for e in entries.flatten() {
            let p = e.path();
            if p.extension().and_then(|x| x.to_str()) != Some("json") {
                continue;
            }
            let file: FactsFile = read_json(&p, &self.damaged)?;
            out.push(file.database);
        }
        Ok(out)
    }

    /// Stores collected facts: tables collected now replace their earlier facts; the others
    /// stay (a collection of a few tables keeps the rest). `scrub` runs over every table of
    /// the database before it is written (values of columns sensitive by now are dropped).
    /// Only this database's file is written.
    pub fn put_facts(
        &self,
        conn_id: &str,
        database: &str,
        new: DbFacts,
        replace_all: bool,
        scrub: &dyn Fn(&mut TableFacts),
    ) -> DbResult<()> {
        let w = self.writer(conn_id);
        let _g = lock(&w);
        let mut entry = (*self.try_facts_locked(conn_id, database)?).clone();
        if replace_all {
            entry = new;
        } else {
            for t in new.tables {
                entry
                    .tables
                    .retain(|x| !(x.schema == t.schema && x.name == t.name));
                entry.tables.push(t);
            }
            entry.collected_at = new.collected_at.max(entry.collected_at);
        }
        entry
            .tables
            .sort_by(|a, b| (&a.schema, &a.name).cmp(&(&b.schema, &b.name)));
        for t in &mut entry.tables {
            scrub(t);
        }
        self.write_facts(conn_id, database, entry)
    }

    /// [`Self::try_facts`] for a caller that holds the write lock already.
    fn try_facts_locked(&self, conn_id: &str, database: &str) -> DbResult<Arc<DbFacts>> {
        let key = (conn_id.to_owned(), database.to_owned());
        if let Some(f) = lock(&self.facts).get(&key) {
            return Ok(f.clone());
        }
        self.migrate_facts(conn_id)?;
        if let Some(f) = lock(&self.facts).get(&key) {
            return Ok(f.clone());
        }
        let facts = self.read_facts_file(conn_id, database)?;
        Ok(lock(&self.facts)
            .entry(key)
            .or_insert(Arc::new(facts))
            .clone())
    }

    /// Runs `scrub` over the facts of every table of a connection (or of one database), and
    /// writes the databases where it changed something. Used when sensitive marks change.
    pub fn scrub_facts(
        &self,
        conn_id: &str,
        database: Option<&str>,
        scrub: &dyn Fn(&str, &mut TableFacts) -> bool,
    ) -> DbResult<()> {
        let w = self.writer(conn_id);
        let _g = lock(&w);
        let dbs = match database {
            Some(d) => vec![d.to_owned()],
            None => self.facts_databases(conn_id)?,
        };
        for db in dbs {
            let mut f = (*self.try_facts_locked(conn_id, &db)?).clone();
            let mut changed = false;
            for t in &mut f.tables {
                changed |= scrub(&db, t);
            }
            if changed {
                self.write_facts(conn_id, &db, f)?;
            }
        }
        Ok(())
    }

    /// Drops the collected values of a column that was just marked sensitive.
    pub fn forget_values(
        &self,
        conn_id: &str,
        database: Option<&str>,
        schema: Option<&str>,
        table: &str,
        column: &str,
    ) -> DbResult<()> {
        self.scrub_facts(conn_id, database, &|_, t| {
            if t.name != table || (schema.is_some() && t.schema.as_deref() != schema) {
                return false;
            }
            let mut changed = false;
            for c in &mut t.columns {
                if c.name == column || c.name.starts_with(&format!("{column}.")) {
                    changed |= c.forget_values();
                }
            }
            changed
        })
    }

    // ---- Proposals -----------------------------------------------------------------------

    fn proposals_lock(&self) -> MutexGuard<'_, Option<Vec<Proposal>>> {
        lock(&self.proposals)
    }

    fn proposals_loaded<'a>(
        &self,
        guard: &'a mut Option<Vec<Proposal>>,
    ) -> DbResult<&'a mut Vec<Proposal>> {
        if guard.is_none() {
            *guard = Some(
                read_json::<ProposalsFile>(&self.dir.join("proposals.json"), &self.damaged)?
                    .proposals,
            );
        }
        Ok(guard.as_mut().expect("loaded"))
    }

    fn write_proposals(&self, list: &[Proposal]) -> DbResult<()> {
        #[derive(Serialize)]
        struct Out<'a> {
            version: u32,
            proposals: &'a [Proposal],
        }
        write_atomic(
            &self.dir.join("proposals.json"),
            &serde_json::to_vec(&Out {
                version: FORMAT,
                proposals: list,
            })?,
        )
    }

    pub fn proposals(&self) -> Vec<Proposal> {
        let mut g = self.proposals_lock();
        self.proposals_loaded(&mut g)
            .map(|l| l.clone())
            .unwrap_or_default()
    }

    /// Adds proposals waiting for the owner. Refused (none added) when the waiting list of
    /// their database, of their client or in all would go over its limit.
    pub fn add_proposals(&self, new: Vec<Proposal>) -> DbResult<()> {
        let mut g = self.proposals_lock();
        let list = self.proposals_loaded(&mut g)?;
        let full = |what: String, max: usize| {
            DbError::config(tra!(AGENT_MCP_WHAT_ALREADY_HAS_TOO_MANY, what, max))
                .with_hint(tras!(AGENT_MCP_WAIT_UNTIL_OWNER_HAS_HANDLED_EXISTING))
        };
        for p in &new {
            let same_db = list
                .iter()
                .filter(|x| x.conn_id == p.conn_id && x.database == p.database)
                .count()
                + new
                    .iter()
                    .filter(|x| x.conn_id == p.conn_id && x.database == p.database)
                    .count();
            if same_db > MAX_PROPOSALS_PER_DB {
                return Err(full(
                    tra!(AGENT_MCP_DATABASE_DATABASE, database = p.database),
                    MAX_PROPOSALS_PER_DB,
                ));
            }
            let same_conn = list.iter().filter(|x| x.conn_id == p.conn_id).count()
                + new.iter().filter(|x| x.conn_id == p.conn_id).count();
            if same_conn > MAX_PROPOSALS_PER_CONNECTION {
                return Err(full(
                    tra!(AGENT_MCP_CONNECTION_CONN_NAME, conn_name = p.conn_name),
                    MAX_PROPOSALS_PER_CONNECTION,
                ));
            }
            let same_client = list.iter().filter(|x| x.client == p.client).count()
                + new.iter().filter(|x| x.client == p.client).count();
            if same_client > MAX_PROPOSALS_PER_CLIENT {
                return Err(full(
                    tra!(AGENT_MCP_CLIENT_CLIENT, client = p.client),
                    MAX_PROPOSALS_PER_CLIENT,
                ));
            }
        }
        if list.len() + new.len() > MAX_PROPOSALS {
            return Err(full(String::new(), MAX_PROPOSALS));
        }
        let chars: usize = list.iter().chain(&new).map(Proposal::size).sum();
        if chars > MAX_PROPOSAL_CHARS {
            return Err(DbError::config(tra!(
                AGENT_MCP_SUGGESTIONS_WAITING_CONFIRMATION_TOO_LONG,
                MAX_PROPOSAL_CHARS
            ))
            .with_hint(tras!(AGENT_MCP_WAIT_UNTIL_OWNER_HAS_HANDLED)));
        }
        let mut next = list.clone();
        next.extend(new);
        self.write_proposals(&next)?;
        *list = next;
        Ok(())
    }

    /// Takes proposals out of the waiting list (accepted or rejected).
    pub fn take_proposals(&self, ids: &[String]) -> DbResult<Vec<Proposal>> {
        let mut g = self.proposals_lock();
        let list = self.proposals_loaded(&mut g)?;
        let (taken, rest): (Vec<Proposal>, Vec<Proposal>) =
            list.iter().cloned().partition(|p| ids.contains(&p.id));
        if !taken.is_empty() {
            self.write_proposals(&rest)?;
            *list = rest;
        }
        Ok(taken)
    }

    /// Puts proposals back (applying them failed).
    pub fn put_back(&self, mut back: Vec<Proposal>) -> DbResult<()> {
        let mut g = self.proposals_lock();
        let list = self.proposals_loaded(&mut g)?;
        back.extend(list.iter().cloned());
        back.sort_by_key(|p| p.created_at);
        self.write_proposals(&back)?;
        *list = back;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::super::model::{ColumnNote, TableNote, TargetKind, Term};
    use super::*;

    fn tmp() -> PathBuf {
        let d = std::env::temp_dir().join(format!("dbc-notes-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn write_read_and_remove() {
        let dir = tmp();
        let s = Notes::new(&dir);
        assert!(s.get("c1", "shop").is_empty());
        s.update("c1", "shop", |n, now| {
            let t = n.table_mut(Some("public"), "orders", TargetKind::Table);
            t.text = "订单".into();
            t.updated_at = now;
            t.columns.push(ColumnNote {
                name: "status".into(),
                meaning: "状态".into(),
                ..Default::default()
            });
            n.terms.push(Term {
                name: "活跃用户".into(),
                definition: "30 天内有订单的用户".into(),
                ..Default::default()
            });
            Ok(())
        })
        .unwrap();
        // A fresh store reads the same from disk.
        let again = Notes::new(&dir);
        let n = again.get("c1", "shop");
        assert_eq!(n.table(Some("public"), "orders").unwrap().text, "订单");
        assert_eq!(n.terms[0].name, "活跃用户");
        assert!(n.terms[0].id.starts_with("t:"));
        assert!(again.has_notes("c1"));
        // No temporary files left behind.
        let names: Vec<String> = std::fs::read_dir(dir.join("notes"))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, ["c1.json"]);
        // A failed change changes nothing.
        let r = again.update("c1", "shop", |n, _| {
            n.tables.clear();
            Err::<(), _>(DbError::config("no"))
        });
        assert!(r.is_err());
        assert!(!again.get("c1", "shop").tables.is_empty());
        again.remove_connection("c1").unwrap();
        assert!(!again.has_notes("c1"));
        assert!(!dir.join("notes/c1.json").exists());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn damaged_file_is_kept_aside() {
        let dir = tmp();
        std::fs::create_dir_all(dir.join("notes")).unwrap();
        std::fs::write(dir.join("notes/c1.json"), b"{not json").unwrap();
        let s = Notes::new(&dir);
        assert!(s.get("c1", "x").is_empty());
        let names: Vec<String> = std::fs::read_dir(dir.join("notes"))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert!(
            names.iter().any(|n| n.starts_with("c1.json.bak-")),
            "{names:?}"
        );
        assert_eq!(s.take_damaged().len(), 1);
        assert!(s.take_damaged().is_empty(), "told once");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn proposals_are_refused_when_full_and_old_ones_stay() {
        use super::super::proposals::{Fields, Target};
        let dir = tmp();
        let s = Notes::new(&dir);
        let p = |i: usize, conn: &str, client: &str| Proposal {
            id: format!("p{i}"),
            conn_id: conn.into(),
            database: "db".into(),
            client: client.into(),
            target: Target {
                table: format!("t{i}"),
                ..Default::default()
            },
            fields: Fields {
                text: Some("x".into()),
                ..Default::default()
            },
            ..Default::default()
        };
        // One client over many connections: its own limit.
        let mut n = 0;
        let mut refused = None;
        for c in 0..10 {
            let batch: Vec<Proposal> = (0..100).map(|i| p(n + i, &format!("c{c}"), "a")).collect();
            match s.add_proposals(batch) {
                Ok(()) => n += 100,
                Err(e) => {
                    refused = Some(e.message);
                    break;
                }
            }
        }
        assert_eq!(n, MAX_PROPOSALS_PER_CLIENT);
        assert!(refused.unwrap().contains("客户端 a"));
        // Another client still gets in; nothing was dropped.
        s.add_proposals(vec![p(9999, "c0", "b")]).unwrap();
        assert_eq!(s.proposals().len(), MAX_PROPOSALS_PER_CLIENT + 1);
        assert!(s.proposals().iter().any(|x| x.id == "p0"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn databases_differing_in_case_keep_their_own_facts() {
        // `Shop` and `shop` must not be one file on a case-insensitive disk.
        let dir = tmp();
        let s = Notes::new(&dir);
        let facts = |name: &str| DbFacts {
            collected_at: 1,
            tables: vec![TableFacts {
                name: name.into(),
                ..Default::default()
            }],
        };
        s.put_facts("c", "Shop", facts("from_Shop"), true, &|_| {})
            .unwrap();
        s.put_facts("c", "shop", facts("from_shop"), true, &|_| {})
            .unwrap();
        s.put_facts("c", "SHOP", facts("from_SHOP"), true, &|_| {})
            .unwrap();
        let again = Notes::new(&dir);
        assert_eq!(again.facts("c", "Shop").tables[0].name, "from_Shop");
        assert_eq!(again.facts("c", "shop").tables[0].name, "from_shop");
        assert_eq!(again.facts("c", "SHOP").tables[0].name, "from_SHOP");
        // A file that says it belongs to another database is not read as this one's.
        let shop = dir.join("notes/c.facts/shop.json");
        std::fs::copy(&shop, dir.join("notes/c.facts/other.json")).unwrap();
        assert!(Notes::new(&dir).facts("c", "other").tables.is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn one_connection_has_its_own_limit_whatever_the_client_or_database() {
        // An agent coming back under new client names and made-up databases.
        use super::super::proposals::{Fields, Target};
        let dir = tmp();
        let s = Notes::new(&dir);
        let mut n = 0;
        let mut refused = None;
        for k in 0..10 {
            let batch: Vec<Proposal> = (0..100)
                .map(|i| Proposal {
                    id: format!("p{}", n + i),
                    conn_id: "c".into(),
                    conn_name: "测试连接".into(),
                    database: format!("db{k}"),
                    client: format!("agent-{k}"),
                    target: Target {
                        table: format!("t{i}"),
                        ..Default::default()
                    },
                    fields: Fields {
                        text: Some("x".into()),
                        ..Default::default()
                    },
                    ..Default::default()
                })
                .collect();
            match s.add_proposals(batch) {
                Ok(()) => n += 100,
                Err(e) => {
                    refused = Some(e.message);
                    break;
                }
            }
        }
        assert_eq!(n, MAX_PROPOSALS_PER_CONNECTION);
        assert!(refused.unwrap().contains("连接 测试连接"));
        assert_eq!(s.proposals().len(), MAX_PROPOSALS_PER_CONNECTION);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn odd_ids_stay_in_the_folder() {
        let dir = tmp();
        let s = Notes::new(&dir);
        s.update("../x", "d", |n, _| {
            n.table_mut(None, "t", TargetKind::Table).text = "x".into();
            Ok(())
        })
        .unwrap();
        assert!(!dir.join("x.json").exists());
        assert_eq!(std::fs::read_dir(dir.join("notes")).unwrap().count(), 1);
        assert_eq!(Notes::new(&dir).get("../x", "d").tables.len(), 1);
        assert!(s.update("", "d", |_, _| Ok(())).is_err());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn import_takes_the_files_items_and_can_be_undone() {
        let dir = tmp();
        let s = Notes::new(&dir);
        s.update("c", "db", |n, _| {
            n.table_mut(None, "a", TargetKind::Table).text = "mine".into();
            n.table_mut(None, "b", TargetKind::Table).text = "only here".into();
            Ok(())
        })
        .unwrap();
        let mut theirs = DbNotes::default();
        theirs.tables.push(TableNote {
            name: "a".into(),
            text: "theirs".into(),
            ..Default::default()
        });
        theirs.tables.push(TableNote {
            name: "c".into(),
            text: "new".into(),
            ..Default::default()
        });
        let mut map = ConnectionNotes::new();
        map.insert("db".into(), theirs);
        let (undo, n) = s.import(&[("c".into(), map)]).unwrap();
        assert_eq!(n, 2);
        let got = s.get("c", "db");
        assert_eq!(got.table(None, "a").unwrap().text, "theirs");
        assert_eq!(got.table(None, "b").unwrap().text, "only here");
        assert_eq!(got.table(None, "c").unwrap().text, "new");
        s.restore(&undo).unwrap();
        assert_eq!(
            Notes::new(&dir)
                .get("c", "db")
                .table(None, "a")
                .unwrap()
                .text,
            "mine"
        );
        let _ = std::fs::remove_dir_all(dir);
    }
}
