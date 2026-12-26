//! Query history: every statement run in a query tab, Redis console or Mongo query tab.
//!
//! An SQLite file in the app's data directory (`history.sqlite`; release and development
//! builds have separate directories, see `lib.rs`). Passwords are hidden before a statement is
//! stored ([`super::redact`]). Old entries are dropped by count and age (settings), checked
//! at start-up and every few hundred inserts.
//!
//! Recording never slows down or fails a statement: inserts run on the blocking pool and
//! errors are only logged.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

use super::redact;
use super::secret;
use super::settings::Settings;
use super::uservar;
use crate::drivers::DbKind;
use crate::error::{DbError, DbResult};

/// Inserts between two retention passes.
const PRUNE_EVERY: u32 = 200;

/// What to record about one statement.
#[derive(Debug, Clone)]
pub struct NewEntry {
    pub conn_id: String,
    pub conn_name: String,
    pub kind: DbKind,
    pub database: Option<String>,
    pub statement: String,
    /// Unix time in milliseconds.
    pub executed_at: i64,
    pub elapsed_ms: f64,
    /// Rows returned (first page) for queries.
    pub rows: Option<u64>,
    pub has_more: bool,
    /// Rows changed for writes.
    pub affected: Option<u64>,
    /// `None` = success.
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HistoryEntry {
    pub id: i64,
    pub conn_id: String,
    pub conn_name: String,
    pub kind: DbKind,
    pub database: Option<String>,
    pub statement: String,
    pub executed_at: i64,
    pub elapsed_ms: f64,
    pub rows: Option<u64>,
    pub has_more: bool,
    pub affected: Option<u64>,
    pub ok: bool,
    pub error: Option<String>,
    /// An execution plan was taken instead of running the statement: `EXPLAIN` (estimate) or
    /// `ANALYZE` (run and measured).
    pub plan: Option<String>,
    /// Values of the statement's placeholders (`[{name, type, value}]`), stored apart from the
    /// statement, which is kept as written.
    pub params: Option<serde_json::Value>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HistoryQuery {
    /// Substring of the statement (case-insensitive for ASCII).
    #[serde(default)]
    pub search: Option<String>,
    #[serde(default)]
    pub conn_id: Option<String>,
    /// Entries older than this id (paging, newest first).
    #[serde(default)]
    pub before_id: Option<i64>,
    #[serde(default)]
    pub limit: Option<u32>,
}

#[derive(Clone)]
pub struct History {
    conn: Arc<Mutex<Connection>>,
    path: PathBuf,
    inserts: Arc<AtomicU32>,
    settings: Settings,
    /// User variables used where a password goes, per connection, this run ([`uservar`]).
    used: Arc<uservar::Used>,
}

impl History {
    pub fn open(dir: &Path, settings: Settings) -> DbResult<Self> {
        std::fs::create_dir_all(dir)?;
        let path = dir.join("history.sqlite");
        let conn = match open_db(&path) {
            Ok(c) => c,
            Err(_) => {
                // A damaged file must not stop the app: keep it aside and start over.
                let _ = crate::platform::replace_file(&path, path.with_extension("sqlite.bak"));
                open_db(&path)?
            }
        };
        let h = Self {
            conn: Arc::new(Mutex::new(conn)),
            path,
            inserts: Arc::new(AtomicU32::new(0)),
            settings,
            used: Arc::default(),
        };
        h.prune()?;
        Ok(h)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Connection> {
        self.conn.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Records in the background; never fails the caller.
    pub fn record(&self, entry: NewEntry) {
        let h = self.clone();
        crate::i18n::spawn_blocking(move || {
            if let Err(e) = h.insert(entry) {
                eprintln!("db-client: query history not recorded: {e}");
            }
        });
    }

    /// Records an execution plan of `entry.statement` (`plan`: `EXPLAIN` / `ANALYZE`).
    pub fn record_plan(&self, entry: NewEntry, plan: &'static str) {
        let h = self.clone();
        crate::i18n::spawn_blocking(move || {
            if let Err(e) = h.insert_with(entry, Some(plan)) {
                eprintln!("db-client: query history not recorded: {e}");
            }
        });
    }

    /// Records a statement run with placeholder values (`params`: a JSON array).
    pub fn record_with_params(&self, entry: NewEntry, params: Option<serde_json::Value>) {
        let h = self.clone();
        crate::i18n::spawn_blocking(move || {
            if let Err(e) = h.insert_full(entry, None, params) {
                eprintln!("db-client: query history not recorded: {e}");
            }
        });
    }

    /// Records now (tests and callers already on a blocking thread).
    pub fn insert(&self, entry: NewEntry) -> DbResult<i64> {
        self.insert_with(entry, None)
    }

    pub fn insert_with(&self, entry: NewEntry, plan: Option<&str>) -> DbResult<i64> {
        self.insert_full(entry, plan, None)
    }

    /// A statement that may hold a password ([`secret::has_secret`]) is recorded as
    /// [`secret::NOT_KEPT`], with its error (the server may quote it) and placeholder values;
    /// others as they are, the error without what the server repeats ([`secret::server_error`]).
    /// One using a user variable where a password goes (`IDENTIFIED BY @p`) takes with it the
    /// entries of its connection that set that variable (`SET @p = '…'`, run before it in the
    /// same text or on its own); one setting a variable used so this run is taken too
    /// ([`uservar`]).
    pub fn insert_full(
        &self,
        entry: NewEntry,
        plan: Option<&str>,
        params: Option<serde_json::Value>,
    ) -> DbResult<i64> {
        let uses = if entry.statement == secret::NOT_KEPT { Vec::new() } else { uservar::password_vars(&entry.statement) };
        let taken = entry.statement == secret::NOT_KEPT || secret::has_secret(entry.kind, &entry.statement);
        let kept = (!taken).then(|| (entry.statement.clone(), entry.error.clone().map(|e| secret::server_error(&e)), params.map(|p| hide_params(&entry.statement, p))));
        let id = {
            let db = self.lock();
            // Under the lock: entries are recorded on blocking threads, a `SET @p` and the
            // statement using `@p` can be recorded at the same time; one of them sees the other.
            let sets_used = self.used.note(&entry.conn_id, &uses, &entry.statement);
            let (statement, error, params) = match kept.filter(|_| !sets_used) {
                Some(k) => k,
                None => (secret::NOT_KEPT.to_owned(), entry.error.as_ref().map(|_| secret::NOT_KEPT.to_owned()), None),
            };
            db.execute(
                "INSERT INTO history (executed_at, conn_id, conn_name, kind, database, statement, \
                 elapsed_ms, rows, has_more, affected, ok, error, plan, params) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
                params![
                    entry.executed_at,
                    entry.conn_id,
                    entry.conn_name,
                    kind_name(entry.kind),
                    entry.database,
                    statement,
                    entry.elapsed_ms,
                    entry.rows.map(|n| n as i64),
                    entry.has_more,
                    entry.affected.map(|n| n as i64),
                    error.is_none(),
                    error,
                    plan,
                    params.map(|p| p.to_string()),
                ],
            )
            .map_err(err)?;
            let id = db.last_insert_rowid();
            if !uses.is_empty() {
                let vars = uses.iter().cloned().collect();
                let gone = setting(&db, &entry.conn_id, &vars)?;
                forget(&db, &gone)?;
            }
            id
        };
        if self.inserts.fetch_add(1, Ordering::Relaxed) % PRUNE_EVERY == PRUNE_EVERY - 1 {
            self.prune()?;
        }
        Ok(id)
    }

    /// Newest first.
    pub fn list(&self, q: &HistoryQuery) -> DbResult<Vec<HistoryEntry>> {
        let limit = q.limit.unwrap_or(200).clamp(1, 1000);
        let search = q
            .search
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| {
                format!(
                    "%{}%",
                    s.replace('\\', "\\\\")
                        .replace('%', "\\%")
                        .replace('_', "\\_")
                )
            });
        let db = self.lock();
        let mut stmt = db
            .prepare_cached(
                "SELECT id, conn_id, conn_name, kind, database, statement, executed_at, elapsed_ms, \
                 rows, has_more, affected, ok, error, plan, params FROM history \
                 WHERE (?1 IS NULL OR statement LIKE ?1 ESCAPE '\\') \
                   AND (?2 IS NULL OR conn_id = ?2) \
                   AND (?3 IS NULL OR id < ?3) \
                 ORDER BY id DESC LIMIT ?4",
            )
            .map_err(err)?;
        let rows = stmt
            .query_map(params![search, q.conn_id, q.before_id, limit], |r| {
                Ok(HistoryEntry {
                    id: r.get(0)?,
                    conn_id: r.get(1)?,
                    conn_name: r.get(2)?,
                    kind: kind_from(&r.get::<_, String>(3)?),
                    database: r.get(4)?,
                    statement: r.get(5)?,
                    executed_at: r.get(6)?,
                    elapsed_ms: r.get(7)?,
                    rows: r.get::<_, Option<i64>>(8)?.map(|n| n.max(0) as u64),
                    has_more: r.get(9)?,
                    affected: r.get::<_, Option<i64>>(10)?.map(|n| n.max(0) as u64),
                    ok: r.get(11)?,
                    error: r.get(12)?,
                    plan: r.get(13)?,
                    params: r
                        .get::<_, Option<String>>(14)?
                        .and_then(|p| serde_json::from_str(&p).ok()),
                })
            })
            .map_err(err)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(err)
    }

    pub fn count(&self) -> DbResult<u64> {
        let n: i64 = self
            .lock()
            .query_row("SELECT count(*) FROM history", [], |r| r.get(0))
            .map_err(err)?;
        Ok(n.max(0) as u64)
    }

    pub fn delete(&self, id: i64) -> DbResult<()> {
        self.lock()
            .execute("DELETE FROM history WHERE id = ?1", [id])
            .map_err(err)?;
        Ok(())
    }

    pub fn clear(&self) -> DbResult<()> {
        let db = self.lock();
        db.execute("DELETE FROM history", []).map_err(err)?;
        // Give the space back: the statements are gone from the file too.
        db.execute_batch("VACUUM").map_err(err)?;
        Ok(())
    }

    /// Entries written before 1.17.0 (or by an older version since) read again: a statement
    /// that may hold a password by today's rules, or that an earlier version hid something in
    /// (`***` by a password word, [`secret::old_has_secret`]), becomes [`secret::NOT_KEPT`] with
    /// its error and placeholder values; other errors lose what the server repeats of the input
    /// (or are [`secret::NOT_KEPT`] when an earlier version hid something in them). Only rows after
    /// the last pass are read (`marker` next to the file says up to which; read again in full when
    /// that row isn't the same, or the rules changed). What was replaced is gone from the file's
    /// bytes too (`secure_delete`, `VACUUM`). Returns how many entries changed.
    pub fn scrub_old(&self) -> DbResult<usize> {
        self.scrub(true)
    }

    /// How many entries [`Self::scrub_old`] would change now; nothing written.
    pub fn count_old(&self) -> DbResult<usize> {
        self.scrub(false)
    }

    /// The user variables noted this run as used where a password goes on `conn_id`.
    pub fn used_vars(&self, conn_id: &str) -> std::collections::HashSet<String> {
        self.used.known(conn_id)
    }

    /// What notes them, for [`uservar::Linked`] (the reopened tabs, the AI, the report).
    pub fn used(&self) -> &Arc<uservar::Used> {
        &self.used
    }

    /// Per connection, the user variables the entries kept as they are use where a password goes,
    /// [`uservar::HIDDEN`] for one 1.16.0 hid ([`uservar`]; for the backup records read again at
    /// start).
    pub fn password_uses(&self) -> DbResult<std::collections::HashMap<String, std::collections::HashSet<String>>> {
        let db = self.lock();
        let mut st = db.prepare("SELECT conn_id, statement FROM history WHERE instr(statement, '@') > 0 OR instr(statement, '***') > 0").map_err(err)?;
        let rows: Vec<(String, String)> = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?))).map_err(err)?.collect::<Result<_, _>>().map_err(err)?;
        Ok(uservar::uses_by_conn(rows.iter().map(|(c, s)| (c.as_str(), s.as_str()))))
    }

    fn scrub(&self, write: bool) -> DbResult<usize> {
        let marker = self.path.with_extension("sqlite.checked");
        let mark: Option<(i64, i64)> = std::fs::read_to_string(&marker).ok().and_then(|t| {
            let v: serde_json::Value = serde_json::from_str(&t).ok()?;
            (v.get("rules")?.as_i64()? == SCRUB_RULES).then_some(())?;
            Some((v.get("upTo")?.as_i64()?, v.get("at")?.as_i64()?))
        });
        let mut changed = 0;
        let last = {
            let db = self.lock();
            let from = match mark {
                Some((id, at)) => {
                    let same: Option<i64> = db
                        .query_row("SELECT executed_at FROM history WHERE id = ?1", [id], |r| r.get(0))
                        .optional()
                        .map_err(err)?;
                    if same == Some(at) { id } else { 0 }
                }
                None => 0,
            };
            /// `id`, `kind`, `statement`, `error`, `params`, `conn_id`.
            type Row = (i64, String, String, Option<String>, Option<String>, String);
            let rows: Vec<Row> = {
                let mut st = db
                    .prepare("SELECT id, kind, statement, error, params, conn_id FROM history WHERE id > ?1 ORDER BY id")
                    .map_err(err)?;
                let it = st
                    .query_map([from], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)))
                    .map_err(err)?;
                it.collect::<Result<_, _>>().map_err(err)?
            };
            // User variables these entries use where a password goes: the entries of the same
            // connection setting them (any of them, read before or not) go too ([`uservar`]).
            let uses = uservar::uses_by_conn(rows.iter().map(|r| (r.5.as_str(), r.2.as_str())));
            let mut linked: Vec<(i64, Option<String>)> = Vec::new();
            for (conn, vars) in &uses {
                linked.extend(setting(&db, conn, vars)?);
            }
            let mut new = Vec::new();
            for (id, kind, statement, error, params, _) in rows {
                if linked.iter().any(|(l, _)| *l == id) {
                    continue;
                }
                let kind = kind_from(&kind);
                // Kept by an earlier version with something hidden in it: not trusted either.
                let (s2, e2, p2) = if secret::old_has_secret(Some(kind), &statement) {
                    (secret::NOT_KEPT.to_owned(), error.as_ref().map(|_| secret::NOT_KEPT.to_owned()), None)
                } else {
                    let e2 = error.as_deref().map(|e| if secret::old_masked(e) { secret::NOT_KEPT.to_owned() } else { secret::server_error(e) });
                    let p2 = params.as_deref().map(|p| match serde_json::from_str::<serde_json::Value>(p) {
                        Ok(v) => hide_params(&statement, v).to_string(),
                        // Not ours to read: dropped rather than kept as it is.
                        Err(_) => "[]".to_owned(),
                    });
                    (statement.clone(), e2, p2)
                };
                if s2 != statement || e2 != error || p2 != params {
                    new.push((id, s2, e2, p2));
                }
            }
            for (id, error) in linked {
                new.push((id, secret::NOT_KEPT.to_owned(), error.map(|_| secret::NOT_KEPT.to_owned()), None));
            }
            if !write {
                return Ok(new.len());
            }
            if !new.is_empty() {
                // Overwritten, not only unlinked from the file.
                db.execute_batch("PRAGMA secure_delete = ON").map_err(err)?;
                let tx = db.unchecked_transaction().map_err(err)?;
                for (id, text, e, p) in &new {
                    tx.execute("UPDATE history SET statement = ?2, error = ?3, params = ?4 WHERE id = ?1", params![id, text, e, p])
                        .map_err(err)?;
                }
                tx.commit().map_err(err)?;
                // A page rebuilt while rows move may keep old bytes in its gaps: the file is
                // written anew (one transaction: a kill leaves the old or the new one).
                db.execute_batch("VACUUM").map_err(err)?;
                let _ = db.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)");
                changed = new.len();
            }
            db.query_row("SELECT id, executed_at FROM history ORDER BY id DESC LIMIT 1", [], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)))
                .optional()
                .map_err(err)?
        };
        let text = match last {
            Some((id, at)) => serde_json::json!({ "rules": SCRUB_RULES, "upTo": id, "at": at }),
            None => serde_json::json!({ "rules": SCRUB_RULES, "upTo": 0, "at": 0 }),
        };
        let _ = crate::notes::store::write_atomic(&marker, text.to_string().as_bytes());
        Ok(changed)
    }

    /// Drops entries beyond the configured count and age.
    pub fn prune(&self) -> DbResult<()> {
        let s = self.settings.get();
        let db = self.lock();
        if s.history_max_days > 0 {
            let cutoff = now_ms() - i64::from(s.history_max_days) * 86_400_000;
            db.execute("DELETE FROM history WHERE executed_at < ?1", [cutoff])
                .map_err(err)?;
        }
        if s.history_max_entries > 0 {
            let keep_from: Option<i64> = db
                .query_row(
                    "SELECT id FROM history ORDER BY id DESC LIMIT 1 OFFSET ?1",
                    [i64::from(s.history_max_entries) - 1],
                    |r| r.get(0),
                )
                .optional()
                .map_err(err)?;
            if let Some(id) = keep_from {
                db.execute("DELETE FROM history WHERE id < ?1", [id])
                    .map_err(err)?;
            }
        }
        Ok(())
    }
}

/// The rules [`History::scrub_old`] read by; a later version with better ones raises it and
/// reads everything again. 2: all or nothing (an earlier pass hid passwords inside entries).
/// Once 1.17.0 is released, any change to the rules (`store::loose`, `store::redact`,
/// `store::secret`) raises this and `agent::log`'s by 1, or what 1.17.0 kept as typed isn't read
/// again. (Not before its release: an install coming from 1.16.0 has no marker yet.)
const SCRUB_RULES: i64 = 2;

/// The entries of `conn_id` that set one of `vars` (`id`, `error`), not already replaced.
fn setting(db: &Connection, conn_id: &str, vars: &std::collections::HashSet<String>) -> DbResult<Vec<(i64, Option<String>)>> {
    let mut st = db
        .prepare("SELECT id, statement, error FROM history WHERE conn_id = ?1 AND statement <> ?2 AND instr(statement, '@') > 0")
        .map_err(err)?;
    let rows = st
        .query_map(params![conn_id, secret::NOT_KEPT], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, Option<String>>(2)?)))
        .map_err(err)?;
    let mut out = Vec::new();
    for r in rows {
        let (id, statement, error) = r.map_err(err)?;
        if uservar::sets_any(&statement, vars) {
            out.push((id, error));
        }
    }
    Ok(out)
}

/// Replaces these entries by [`secret::NOT_KEPT`] (their error too, their placeholder values
/// dropped), gone from the file's bytes as [`History::scrub_old`] does.
fn forget(db: &Connection, gone: &[(i64, Option<String>)]) -> DbResult<()> {
    if gone.is_empty() {
        return Ok(());
    }
    db.execute_batch("PRAGMA secure_delete = ON").map_err(err)?;
    let tx = db.unchecked_transaction().map_err(err)?;
    for (id, error) in gone {
        tx.execute(
            "UPDATE history SET statement = ?2, error = ?3, params = NULL WHERE id = ?1",
            params![id, secret::NOT_KEPT, error.as_ref().map(|_| secret::NOT_KEPT)],
        )
        .map_err(err)?;
    }
    tx.commit().map_err(err)?;
    db.execute_batch("VACUUM").map_err(err)?;
    let _ = db.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)");
    Ok(())
}

/// Placeholder values that may be passwords shown as `***` (the entry keeps its shape): named
/// like one (`:password`, `:api_token`), holding one (`postgres://u:pw@h`), or every value when
/// the statement takes one where a password goes (`IDENTIFIED BY ?`, `password = :p`).
pub fn hide_params(statement: &str, params: serde_json::Value) -> serde_json::Value {
    let all = crate::store::loose::placeholder_takes_secret(statement);
    let serde_json::Value::Array(list) = params else {
        return serde_json::Value::Array(Vec::new());
    };
    serde_json::Value::Array(
        list.into_iter()
            .map(|mut p| {
                let name = p.get("name").and_then(|n| n.as_str()).unwrap_or("").to_owned();
                let secret = all
                    || crate::store::loose::secret_name(&name)
                    || p.get("value").and_then(|v| v.as_str()).is_some_and(|v| {
                        crate::store::loose::looks_like_secret(v) || crate::commands::library::has_secret(DbKind::Postgres, &format!("SELECT '{}'", v.replace('\'', "''")))
                    });
                if secret {
                    if let Some(v) = p.get_mut("value").filter(|v| v.is_string()) {
                        *v = serde_json::Value::String(redact::MASK.into());
                    }
                }
                p
            })
            .collect(),
    )
}

fn open_db(path: &Path) -> DbResult<Connection> {
    let db = super::open_own_db(path).map_err(err)?;
    db.execute_batch(
        "PRAGMA journal_mode = WAL;
         PRAGMA synchronous = NORMAL;
         CREATE TABLE IF NOT EXISTS history (
             id INTEGER PRIMARY KEY,
             executed_at INTEGER NOT NULL,
             conn_id TEXT NOT NULL,
             conn_name TEXT NOT NULL,
             kind TEXT NOT NULL,
             database TEXT,
             statement TEXT NOT NULL,
             elapsed_ms REAL NOT NULL DEFAULT 0,
             rows INTEGER,
             has_more INTEGER NOT NULL DEFAULT 0,
             affected INTEGER,
             ok INTEGER NOT NULL,
             error TEXT
         );
         CREATE INDEX IF NOT EXISTS history_conn ON history (conn_id, id);
         CREATE INDEX IF NOT EXISTS history_time ON history (executed_at);",
    )
    .map_err(err)?;
    // Added with execution plans: files from before get the column.
    let has_plan: bool = db
        .query_row(
            "SELECT count(*) FROM pragma_table_info('history') WHERE name = 'plan'",
            [],
            |r| r.get::<_, i64>(0),
        )
        .map_err(err)?
        > 0;
    if !has_plan {
        db.execute_batch("ALTER TABLE history ADD COLUMN plan TEXT")
            .map_err(err)?;
    }
    // Added with placeholders (1.1.0).
    let has_params: bool = db
        .query_row(
            "SELECT count(*) FROM pragma_table_info('history') WHERE name = 'params'",
            [],
            |r| r.get::<_, i64>(0),
        )
        .map_err(err)?
        > 0;
    if !has_params {
        db.execute_batch("ALTER TABLE history ADD COLUMN params TEXT")
            .map_err(err)?;
    }
    // Statements can hold data; keep the file private like the other app files.
    crate::platform::keep_private(path);
    Ok(db)
}

fn err(e: rusqlite::Error) -> DbError {
    DbError::internal(tr!(STORE_QUERY_HISTORY_READ_WRITE_FAILED, e))
}

fn kind_name(k: DbKind) -> &'static str {
    match k {
        DbKind::Sqlite => "sqlite",
        DbKind::Postgres => "postgres",
        DbKind::Mysql => "mysql",
        DbKind::Mongodb => "mongodb",
        DbKind::Redis => "redis",
    }
}

fn kind_from(s: &str) -> DbKind {
    match s {
        "postgres" => DbKind::Postgres,
        "mysql" => DbKind::Mysql,
        "mongodb" => DbKind::Mongodb,
        "redis" => DbKind::Redis,
        _ => DbKind::Sqlite,
    }
}

pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::settings::AppSettings;

    fn temp_dir(name: &str) -> PathBuf {
        let d =
            std::env::temp_dir().join(format!("dbclient-history-{name}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn entry(stmt: &str, at: i64) -> NewEntry {
        NewEntry {
            conn_id: "c1".into(),
            conn_name: "本地 MySQL".into(),
            kind: DbKind::Mysql,
            database: Some("app".into()),
            statement: stmt.into(),
            executed_at: at,
            elapsed_ms: 1.5,
            rows: Some(3),
            has_more: false,
            affected: None,
            error: None,
        }
    }

    #[test]
    fn keeps_placeholder_values_apart() {
        let dir = temp_dir("params");
        let h = History::open(&dir, Settings::load(&dir)).unwrap();
        let params = serde_json::json!([{ "name": ":id", "type": "number", "value": "7" }]);
        h.insert_full(
            entry("SELECT * FROM t WHERE id = :id", now_ms()),
            None,
            Some(params.clone()),
        )
        .unwrap();
        h.insert(entry("SELECT 1", now_ms())).unwrap();
        let all = h.list(&HistoryQuery::default()).unwrap();
        assert_eq!(all[1].statement, "SELECT * FROM t WHERE id = :id");
        assert_eq!(all[1].params, Some(params));
        assert_eq!(all[0].params, None);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn records_redacted_and_searches() {
        let dir = temp_dir("search");
        let settings = Settings::load(&dir);
        let h = History::open(&dir, settings).unwrap();
        let now = now_ms();
        h.insert(entry("SELECT * FROM orders", now)).unwrap();
        let mut failed = entry("CREATE USER u IDENTIFIED BY 'hunter22'", now);
        failed.error = Some("syntax error near 'hunter22'".into());
        h.insert(failed).unwrap();
        let mut other = entry("select 100% done_flag from t", now);
        other.conn_id = "c2".into();
        h.insert(other).unwrap();

        // Commented out (1.15.2), over two lines.
        let mut commented = entry("-- CREATE USER u IDENTIFIED BY\n-- 'hunter-c1'\nSELEC 1", now);
        commented.error = Some("syntax error near 'hunter-c1'".into());
        let at = h.insert(commented).unwrap();
        let got = h.list(&HistoryQuery::default()).unwrap().into_iter().find(|e| e.id == at).unwrap();
        // 1.17.0: none of it is kept, nor the server's message about it.
        assert_eq!(got.statement, secret::NOT_KEPT);
        assert_eq!(got.error.as_deref(), Some(secret::NOT_KEPT));
        h.delete(at).unwrap();

        let all = h.list(&HistoryQuery::default()).unwrap();
        assert_eq!(all.len(), 3);
        assert_eq!(all[0].statement, "select 100% done_flag from t");
        assert_eq!(all[1].statement, secret::NOT_KEPT);
        assert_eq!(all[1].error.as_deref(), Some(secret::NOT_KEPT));
        assert!(!all[1].ok);

        let q = |search: &str, conn: Option<&str>| {
            h.list(&HistoryQuery {
                search: Some(search.into()),
                conn_id: conn.map(str::to_owned),
                ..Default::default()
            })
            .unwrap()
            .len()
        };
        assert_eq!(q("orders", None), 1);
        assert_eq!(q("ORDERS", None), 1);
        assert_eq!(q("100%", None), 1);
        assert_eq!(q("_flag", None), 1);
        assert_eq!(q("hunter22", None), 0);
        assert_eq!(q("select", Some("c1")), 1);

        let page = h
            .list(&HistoryQuery {
                before_id: Some(all[0].id),
                limit: Some(1),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(page.len(), 1);
        assert_eq!(page[0].id, all[1].id);

        h.clear().unwrap();
        assert_eq!(h.count().unwrap(), 0);
        drop(h); // Windows deletes no file that is open.
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn retention_by_count_and_age() {
        let dir = temp_dir("prune");
        let settings = Settings::load(&dir);
        settings
            .set(AppSettings {
                history_max_entries: 5,
                history_max_days: 30,
                preview_before_save: false,
                ..Default::default()
            })
            .unwrap();
        let h = History::open(&dir, settings).unwrap();
        let now = now_ms();
        h.insert(entry("old", now - 31 * 86_400_000)).unwrap();
        for i in 0..8 {
            h.insert(entry(&format!("q{i}"), now)).unwrap();
        }
        h.prune().unwrap();
        let left: Vec<String> = h
            .list(&HistoryQuery::default())
            .unwrap()
            .into_iter()
            .map(|e| e.statement)
            .collect();
        assert_eq!(left, vec!["q7", "q6", "q5", "q4", "q3"]);
        drop(h); // Windows deletes no file that is open.
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn plans_are_tagged_and_old_files_get_the_column() {
        let dir = temp_dir("plan");
        // A history file from before execution plans.
        {
            let db = Connection::open(dir.join("history.sqlite")).unwrap();
            db.execute_batch(
                "CREATE TABLE history (id INTEGER PRIMARY KEY, executed_at INTEGER NOT NULL, conn_id TEXT NOT NULL, \
                 conn_name TEXT NOT NULL, kind TEXT NOT NULL, database TEXT, statement TEXT NOT NULL, \
                 elapsed_ms REAL NOT NULL DEFAULT 0, rows INTEGER, has_more INTEGER NOT NULL DEFAULT 0, \
                 affected INTEGER, ok INTEGER NOT NULL, error TEXT);
                 INSERT INTO history (executed_at, conn_id, conn_name, kind, statement, ok) VALUES (CAST(strftime('%s', 'now') AS INTEGER) * 1000 - 1000, 'c1', 'x', 'mysql', 'select 0', 1);",
            )
            .unwrap();
        }
        let h = History::open(&dir, Settings::load(&dir)).unwrap();
        let now = now_ms();
        h.insert(entry("select 1", now)).unwrap();
        h.insert_with(entry("select 2", now), Some("ANALYZE"))
            .unwrap();
        let got: Vec<(String, Option<String>)> = h
            .list(&HistoryQuery::default())
            .unwrap()
            .into_iter()
            .map(|e| (e.statement, e.plan))
            .collect();
        assert_eq!(
            got,
            vec![
                ("select 2".into(), Some("ANALYZE".into())),
                ("select 1".into(), None),
                ("select 0".into(), None)
            ]
        );
        drop(h);
        // Opening again does not add it twice.
        History::open(&dir, Settings::load(&dir)).unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// The statements of connection `conn`, oldest first.
    fn texts(h: &History, conn: &str) -> Vec<String> {
        let mut v: Vec<String> = h.list(&HistoryQuery { conn_id: Some(conn.into()), ..Default::default() }).unwrap().into_iter().map(|e| e.statement).collect();
        v.reverse();
        v
    }

    fn on(conn: &str, stmt: &str) -> NewEntry {
        NewEntry { conn_id: conn.into(), ..entry(stmt, now_ms()) }
    }

    fn bytes_hold(dir: &Path, word: &str) -> bool {
        ["history.sqlite", "history.sqlite-wal"].iter().any(|f| std::fs::read(dir.join(f)).unwrap_or_default().windows(word.len()).any(|w| w == word.as_bytes()))
    }

    /// 1.17.0: run together (the editor records one entry per statement)
    /// or one at a time, `SET @p = '…'` was kept as typed beside `CREATE USER … IDENTIFIED BY @p`.
    #[test]
    fn a_variable_set_then_used_for_a_password() {
        let dir = temp_dir("uservar");
        let h = History::open(&dir, Settings::load(&dir)).unwrap();
        let pw = ["Hq7", "zXv"].concat();
        let nk = secret::NOT_KEPT;
        // Together: the two statements of one text, recorded one after the other.
        h.insert(on("c1", &format!("SET @p = '{pw}'"))).unwrap();
        h.insert(on("c1", "CREATE USER x IDENTIFIED BY @p")).unwrap();
        assert_eq!(texts(&h, "c1"), [nk, nk]);
        // One at a time, something else between them; `:=`; the name in another case; the same
        // variable on another connection is another variable.
        h.insert(on("c2", &format!("SET @Q := '{pw}'"))).unwrap();
        let other = ["Wm4", "pRt"].concat();
        h.insert(on("c3", &format!("SET @q = '{other}'"))).unwrap();
        h.insert(on("c2", "SELECT 1")).unwrap();
        h.insert(on("c2", "ALTER USER x IDENTIFIED BY @q")).unwrap();
        assert_eq!(texts(&h, "c2"), [nk, "SELECT 1", nk]);
        assert_eq!(texts(&h, "c3"), [format!("SET @q = '{other}'")]);
        // Two variables in one batch, only one used for a password; `@uid` stays.
        for s in ["SET @uid = 5", &format!("SET @p2 = '{pw}'"), "SELECT * FROM t WHERE id = @uid", "SET PASSWORD FOR u = @p2"] {
            h.insert(on("c4", s)).unwrap();
        }
        assert_eq!(texts(&h, "c4"), ["SET @uid = 5", nk, "SELECT * FROM t WHERE id = @uid", nk]);
        // Set after it was used (recorded out of order, or set again): taken too.
        h.insert(on("c5", "CREATE USER y IDENTIFIED BY @w")).unwrap();
        h.insert(on("c5", &format!("SELECT '{pw}' INTO @w"))).unwrap();
        assert_eq!(texts(&h, "c5"), [nk, nk]);
        // Gone from the file's bytes; c3's (another connection's variable) kept.
        assert!(!bytes_hold(&dir, &pw));
        assert!(bytes_hold(&dir, &other));
        drop(h); // Windows doesn't delete a file somebody has open.
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Entries 1.16.0 kept (it kept both as typed: no string after `IDENTIFIED BY`), read again.
    #[test]
    fn a_variable_set_then_used_kept_by_1_16() {
        let dir = temp_dir("uservar-old");
        let h = History::open(&dir, Settings::load(&dir)).unwrap();
        let pw = ["Hq7", "zXv"].concat();
        {
            let db = h.lock();
            for (conn, s) in [
                // As 1.16.0 kept them: the variable's name hidden with what follows it.
                ("c1", format!("SET @p = '{pw}'")),
                ("c1", "SET @uid = 5".to_owned()),
                ("c1", "SELECT * FROM t WHERE id = @uid".to_owned()),
                ("c1", "CREATE USER x IDENTIFIED BY ***".to_owned()),
                ("c1", "SET @who = 'someone'".to_owned()),
                ("c2", format!("SET @p = '{pw}'")),
                // A statement put together: 1.16.0 kept this one as typed.
                ("c3", format!("SET @q = '{pw}'")),
                ("c3", "SET @s = CONCAT('SET PASSWORD FOR x = ''', @q, '''')".to_owned()),
                ("c3", "SET @r = 'other'".to_owned()),
                // A statement put together that 1.16.0 hid from the quote on.
                ("c4", format!("SELECT '{pw}' INTO @k")),
                ("c4", "SET @s = CONCAT('CREATE USER x IDENTIFIED BY '***".to_owned()),
                ("c4", "SET @n = 7".to_owned()),
            ] {
                db.execute(
                    "INSERT INTO history (executed_at, conn_id, conn_name, kind, database, statement, elapsed_ms, ok) VALUES (?1, ?2, 'm', 'mysql', NULL, ?3, 1, 1)",
                    params![now_ms(), conn, s],
                )
                .unwrap();
            }
        }
        // c1: the hidden entry, the password set aside and `@who` (a string too: decision A);
        // c3: `@q` replaced by its name, the statement put together left (it holds the name,
        // not the password); c4: the hidden entry and `@k`.
        assert_eq!(h.count_old().unwrap(), 6, "counted before anything is written");
        assert_eq!(h.scrub_old().unwrap(), 6);
        let nk = secret::NOT_KEPT;
        assert_eq!(texts(&h, "c1"), [nk, "SET @uid = 5", "SELECT * FROM t WHERE id = @uid", nk, nk]);
        assert_eq!(texts(&h, "c2"), [format!("SET @p = '{pw}'")], "another connection");
        assert_eq!(texts(&h, "c3"), [nk, "SET @s = CONCAT('SET PASSWORD FOR x = ''', @q, '''')", "SET @r = 'other'"]);
        assert_eq!(texts(&h, "c4"), [nk, nk, "SET @n = 7"]);
        assert_eq!(h.scrub_old().unwrap(), 0, "read once");
        drop(h); // Windows doesn't delete a file somebody has open.
        std::fs::remove_dir_all(dir).unwrap();
    }
}
