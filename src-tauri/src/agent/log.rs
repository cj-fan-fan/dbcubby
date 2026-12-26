//! The agent activity log: one entry per tool call (`agent/activity.sqlite` in the data
//! directory). Statements are stored with passwords masked (`store::redact`). Kept for 30 days
//! or 10,000 entries, whichever is reached first.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

use crate::drivers::DbKind;
use crate::error::{DbError, DbResult};
use crate::store::history::now_ms;
use crate::store::secret;
use crate::store::uservar;

pub const KEEP_DAYS: i64 = 30;
pub const KEEP_ENTRIES: i64 = 10_000;
const PRUNE_EVERY: u32 = 100;

/// How a call ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Outcome {
    Ok,
    /// Refused: level, read-only rule, pause, the owner said no.
    Denied,
    Error,
    Timeout,
}

impl Outcome {
    fn key(self) -> &'static str {
        match self {
            Outcome::Ok => "ok",
            Outcome::Denied => "denied",
            Outcome::Error => "error",
            Outcome::Timeout => "timeout",
        }
    }

    fn from_key(s: &str) -> Self {
        match s {
            "ok" => Outcome::Ok,
            "denied" => Outcome::Denied,
            "timeout" => Outcome::Timeout,
            _ => Outcome::Error,
        }
    }
}

/// What the owner did in the approval window.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Decision {
    Approved,
    /// Approved after editing the statement.
    Edited,
    Rejected,
    /// Nobody answered within 2 minutes.
    Expired,
    /// Paused / app closing while waiting.
    Cancelled,
}

impl Decision {
    pub fn key(self) -> &'static str {
        match self {
            Decision::Approved => "approved",
            Decision::Edited => "edited",
            Decision::Rejected => "rejected",
            Decision::Expired => "expired",
            Decision::Cancelled => "cancelled",
        }
    }

    fn from_key(s: &str) -> Option<Self> {
        Some(match s {
            "approved" => Decision::Approved,
            "edited" => Decision::Edited,
            "rejected" => Decision::Rejected,
            "expired" => Decision::Expired,
            "cancelled" => Decision::Cancelled,
            _ => return None,
        })
    }
}

#[derive(Debug, Clone)]
pub struct NewActivity {
    pub client: String,
    pub conn_id: Option<String>,
    pub conn_name: Option<String>,
    pub kind: Option<DbKind>,
    pub database: Option<String>,
    pub tool: String,
    /// The statement / command / arguments as sent (masked before storing).
    pub statement: Option<String>,
    pub outcome: Outcome,
    pub rows: Option<u64>,
    pub elapsed_ms: f64,
    pub decision: Option<Decision>,
    /// The statement the owner approved instead (edited).
    pub final_statement: Option<String>,
    /// Error text or the reason given (already free of secrets and hidden values).
    pub message: Option<String>,
    /// The entries `message` was made from (1.10.0), so the panel can show it in the UI
    /// language; the agent got `message` itself, in Chinese.
    pub made: Vec<crate::i18n::Made>,
    /// The backup taken before an approved write (1.12.0).
    pub backup_id: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Activity {
    pub id: i64,
    pub at: i64,
    pub client: String,
    pub conn_id: Option<String>,
    pub conn_name: Option<String>,
    pub kind: Option<DbKind>,
    pub database: Option<String>,
    pub tool: String,
    pub statement: Option<String>,
    pub outcome: Outcome,
    pub rows: Option<u64>,
    pub elapsed_ms: f64,
    pub decision: Option<Decision>,
    pub final_statement: Option<String>,
    /// What the agent was sent (Chinese, as in 1.9.0).
    pub message: Option<String>,
    /// `message` in the UI language, when it differs (entries recorded since 1.10.0).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shown: Option<String>,
    /// The backup taken before this write (1.12.0).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backup_id: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ActivityQuery {
    #[serde(default)]
    pub conn_id: Option<String>,
    #[serde(default)]
    pub client: Option<String>,
    #[serde(default)]
    pub outcome: Option<Outcome>,
    #[serde(default)]
    pub before_id: Option<i64>,
    #[serde(default)]
    pub limit: Option<u32>,
}

/// Longest statement or message kept in the log (bytes); longer ones are cut, marked.
pub const MAX_LOGGED: usize = 16 * 1024;

fn cut_logged(mut t: String) -> String {
    if t.len() > MAX_LOGGED {
        let total = t.len();
        let mut end = MAX_LOGGED;
        while !t.is_char_boundary(end) {
            end -= 1;
        }
        t.truncate(end);
        t.push_str(&tr!(AGENT_TOTAL_BYTES_TOTAL_ONLY_FIRST, total, end));
    }
    t
}

/// The message in the UI language, from the entries it was made from; `None` for entries
/// from before 1.10.0 (shown as they are) and when it is the same.
fn shown(message: Option<&str>, made: Option<&str>) -> Option<String> {
    let (message, made) = (message?, made?);
    let made: Vec<crate::i18n::Made> = serde_json::from_str(made).ok()?;
    let out = crate::i18n::shown(message, &made, crate::i18n::ui());
    (out != message).then_some(out)
}

#[derive(Clone)]
pub struct ActivityLog {
    conn: Arc<Mutex<Connection>>,
    path: PathBuf,
    inserts: Arc<AtomicU32>,
    /// User variables used where a password goes, per connection, this run ([`uservar`]).
    used: Arc<uservar::Used>,
}

fn err(e: rusqlite::Error) -> DbError {
    DbError::query(tr!(AGENT_AGENT_ACTIVITY_LOG_ERROR_E, e))
}

fn open_db(path: &Path) -> DbResult<Connection> {
    tables(crate::store::open_own_db(path).map_err(err)?)
}

fn tables(db: Connection) -> DbResult<Connection> {
    db.execute_batch(
        "PRAGMA journal_mode = WAL;
         CREATE TABLE IF NOT EXISTS activity (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            at INTEGER NOT NULL,
            client TEXT NOT NULL,
            conn_id TEXT,
            conn_name TEXT,
            kind TEXT,
            database TEXT,
            tool TEXT NOT NULL,
            statement TEXT,
            outcome TEXT NOT NULL,
            rows INTEGER,
            elapsed_ms REAL NOT NULL,
            decision TEXT,
            final_statement TEXT,
            message TEXT
         );
         CREATE INDEX IF NOT EXISTS activity_at ON activity (at);",
    )
    .map_err(err)?;
    // 1.10.0: the entries the message was made from (JSON), to show it in the UI language.
    let has_made = db
        .prepare("SELECT 1 FROM pragma_table_info('activity') WHERE name = 'made'")
        .and_then(|mut s| s.exists([]))
        .map_err(err)?;
    if !has_made {
        db.execute_batch("ALTER TABLE activity ADD COLUMN made TEXT")
            .map_err(err)?;
    }
    // 1.12.0: the backup taken before an approved write (1.11.0 ignores the column).
    let has_backup = db
        .prepare("SELECT 1 FROM pragma_table_info('activity') WHERE name = 'backup_id'")
        .and_then(|mut s| s.exists([]))
        .map_err(err)?;
    if !has_backup {
        db.execute_batch("ALTER TABLE activity ADD COLUMN backup_id TEXT")
            .map_err(err)?;
    }
    Ok(db)
}

/// A statement as it is, or [`secret::NOT_KEPT`] when it may hold a password (by every kind's
/// rules, the kind known or not).
fn hide(kind: Option<DbKind>, t: &str) -> String {
    secret::kept_of(kind, t)
}

fn holds(kind: Option<DbKind>, t: &str) -> bool {
    match kind {
        Some(k) => secret::has_secret(k, t),
        None => secret::has_secret_any(t),
    }
}

/// The message about statements: none of it when one of them may hold a password (the server
/// may quote it); else as the server wrote it, without what it repeats of the input
/// ([`secret::server_error`]). The password rules don't read it.
fn scrub_message(kind: Option<DbKind>, m: String, statements: [&Option<String>; 2]) -> String {
    if statements.into_iter().flatten().any(|s| holds(kind, s)) {
        return secret::NOT_KEPT.to_owned();
    }
    secret::server_error(&m)
}

/// An entry setting a user variable used where a password goes: `id`, `statement`,
/// `final_statement`, `message`.
type Linked = (i64, Option<String>, Option<String>, Option<String>);

/// The entries of `conn_id` whose statement (or final statement) sets one of `vars`, not
/// already replaced.
fn setting(db: &Connection, conn_id: &str, vars: &std::collections::HashSet<String>) -> DbResult<Vec<Linked>> {
    let mut st = db
        .prepare("SELECT id, statement, final_statement, message FROM activity WHERE conn_id = ?1 AND (instr(statement, '@') > 0 OR instr(final_statement, '@') > 0)")
        .map_err(err)?;
    let rows = st.query_map([conn_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))).map_err(err)?;
    let mut out = Vec::new();
    for r in rows {
        let l: Linked = r.map_err(err)?;
        if [&l.1, &l.2].into_iter().flatten().any(|s| uservar::sets_any(s, vars)) {
            out.push(l);
        }
    }
    Ok(out)
}

/// Replaces these entries' statements and message by [`secret::NOT_KEPT`], gone from the
/// file's bytes as [`ActivityLog::scrub_old`] does.
fn forget(db: &Connection, gone: Vec<Linked>) -> DbResult<()> {
    if gone.is_empty() {
        return Ok(());
    }
    let not = |t: &Option<String>| t.as_ref().map(|_| secret::NOT_KEPT);
    db.execute_batch("PRAGMA secure_delete = ON").map_err(err)?;
    let tx = db.unchecked_transaction().map_err(err)?;
    for (id, s, f, m) in &gone {
        tx.execute("UPDATE activity SET statement = ?2, final_statement = ?3, message = ?4, made = NULL WHERE id = ?1", params![id, not(s), not(f), not(m)])
            .map_err(err)?;
    }
    tx.commit().map_err(err)?;
    db.execute_batch("VACUUM").map_err(err)?;
    let _ = db.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)");
    Ok(())
}

/// The rules [`ActivityLog::scrub_old`] read by (see `store::history`). 2: all or nothing.
/// Raised with `store::history`'s whenever the rules change after 1.17.0 is released.
const SCRUB_RULES: i64 = 2;

fn kind_name(k: DbKind) -> &'static str {
    match k {
        DbKind::Sqlite => "sqlite",
        DbKind::Postgres => "postgres",
        DbKind::Mysql => "mysql",
        DbKind::Mongodb => "mongodb",
        DbKind::Redis => "redis",
    }
}

fn kind_from(s: &str) -> Option<DbKind> {
    Some(match s {
        "sqlite" => DbKind::Sqlite,
        "postgres" => DbKind::Postgres,
        "mysql" => DbKind::Mysql,
        "mongodb" => DbKind::Mongodb,
        "redis" => DbKind::Redis,
        _ => return None,
    })
}

impl ActivityLog {
    pub fn open(agent_dir: &Path) -> DbResult<Self> {
        let path = agent_dir.join("activity.sqlite");
        // The folder (or the file) is a link: it may lead where others read and write. Kept in
        // memory for this run, like a log that couldn't be opened.
        if crate::uninstall::is_link(agent_dir) || crate::uninstall::is_link(&path) {
            let conn = tables(Connection::open_in_memory().map_err(err)?)?;
            return Ok(Self { conn: Arc::new(Mutex::new(conn)), path, inserts: Arc::new(AtomicU32::new(0)), used: Arc::default() });
        }
        super::paths::ensure_dir(agent_dir)?;
        let conn = match open_db(&path) {
            Ok(c) => c,
            Err(_) => {
                let _ = crate::platform::replace_file(&path, path.with_extension("sqlite.bak"));
                open_db(&path)?
            }
        };
        let log = Self {
            conn: Arc::new(Mutex::new(conn)),
            path,
            inserts: Arc::new(AtomicU32::new(0)),
            used: Arc::default(),
        };
        log.prune()?;
        Ok(log)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Entries written before 1.17.0 (or by an older version since) read again by today's
    /// rules: a statement that may hold a password, or that an earlier version hid something in
    /// (`***` by a password word), and its message, [`secret::NOT_KEPT`] in their place. Rows
    /// after the last pass only (`activity.sqlite.checked`); gone from the file's bytes too
    /// (`secure_delete`, `VACUUM`). Returns how many entries changed.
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
        let mut st = db
            .prepare(
                "SELECT conn_id, statement, final_statement FROM activity WHERE conn_id IS NOT NULL AND (instr(statement, '@') > 0 \
                 OR instr(final_statement, '@') > 0 OR instr(statement, '***') > 0 OR instr(final_statement, '***') > 0)",
            )
            .map_err(err)?;
        let rows: Vec<(String, Option<String>, Option<String>)> =
            st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).map_err(err)?.collect::<Result<_, _>>().map_err(err)?;
        Ok(uservar::uses_by_conn(rows.iter().flat_map(|(c, s, f)| [s.as_deref(), f.as_deref()].into_iter().flatten().map(move |t| (c.as_str(), t)))))
    }

    fn scrub(&self, write: bool) -> DbResult<usize> {
        // Kept in memory (a link, see `open`): nothing on disk to read again, nor to write to.
        if self.path.parent().is_some_and(crate::uninstall::is_link) || crate::uninstall::is_link(&self.path) {
            return Ok(0);
        }
        let marker = self.path.with_extension("sqlite.checked");
        let mark: Option<(i64, i64)> = std::fs::read_to_string(&marker).ok().and_then(|t| {
            let v: serde_json::Value = serde_json::from_str(&t).ok()?;
            (v.get("rules")?.as_i64()? == SCRUB_RULES).then_some(())?;
            Some((v.get("upTo")?.as_i64()?, v.get("at")?.as_i64()?))
        });
        type Row = (i64, Option<String>, Option<String>, Option<String>, Option<String>, Option<String>);
        let db = self.lock();
        let from = match mark {
            Some((id, at)) => {
                let same: Option<i64> = db.query_row("SELECT at FROM activity WHERE id = ?1", [id], |r| r.get(0)).optional().map_err(err)?;
                if same == Some(at) { id } else { 0 }
            }
            None => 0,
        };
        let rows: Vec<Row> = {
            let mut st = db.prepare("SELECT id, kind, statement, final_statement, message, conn_id FROM activity WHERE id > ?1 ORDER BY id").map_err(err)?;
            let it = st.query_map([from], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?))).map_err(err)?;
            it.collect::<Result<_, _>>().map_err(err)?
        };
        // User variables these entries use where a password goes: the entries of the same
        // connection setting them (any of them) go too ([`uservar`]).
        let uses = uservar::uses_by_conn(rows.iter().filter_map(|r| r.5.as_deref().map(|c| (c, r)))
            .flat_map(|(c, r)| [r.2.as_deref(), r.3.as_deref()].into_iter().flatten().map(move |s| (c, s))));
        let mut linked: Vec<Linked> = Vec::new();
        for (conn, vars) in &uses {
            linked.extend(setting(&db, conn, vars)?);
        }
        let mut new = Vec::new();
        for (id, kind, statement, final_statement, message, _) in rows {
            if linked.iter().any(|l| l.0 == id) {
                continue;
            }
            let kind = kind.as_deref().and_then(kind_from);
            // Kept by an earlier version with something hidden in it: not trusted. (Already cut
            // to MAX_LOGGED when stored: not cut again, which would lose the total it gives.)
            let old = |t: &str| if secret::old_has_secret(kind, t) { secret::NOT_KEPT.to_owned() } else { t.to_owned() };
            let s2 = statement.as_deref().map(old);
            let f2 = final_statement.as_deref().map(old);
            let gone = s2.as_deref() != statement.as_deref() || f2.as_deref() != final_statement.as_deref();
            let m2 = message.clone().map(|m| {
                if gone || secret::old_masked(&m) {
                    secret::NOT_KEPT.to_owned()
                } else {
                    scrub_message(kind, m, [&statement, &final_statement])
                }
            });
            if s2 != statement || f2 != final_statement || m2 != message {
                // The message's entries no longer make the same text: shown as stored.
                new.push((id, s2, f2, m2.clone(), m2 != message));
            }
        }
        for (id, s, f, m) in linked {
            let not = |t: Option<String>| t.map(|_| secret::NOT_KEPT.to_owned());
            new.push((id, not(s), not(f), not(m), true));
        }
        if !write {
            return Ok(new.len());
        }
        if !new.is_empty() {
            db.execute_batch("PRAGMA secure_delete = ON").map_err(err)?;
            let tx = db.unchecked_transaction().map_err(err)?;
            for (id, s, f, m, drop_made) in &new {
                if *drop_made {
                    tx.execute("UPDATE activity SET statement = ?2, final_statement = ?3, message = ?4, made = NULL WHERE id = ?1", rusqlite::params![id, s, f, m]).map_err(err)?;
                } else {
                    tx.execute("UPDATE activity SET statement = ?2, final_statement = ?3 WHERE id = ?1", rusqlite::params![id, s, f]).map_err(err)?;
                }
            }
            tx.commit().map_err(err)?;
            db.execute_batch("VACUUM").map_err(err)?;
            let _ = db.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)");
        }
        let last: Option<(i64, i64)> = db
            .query_row("SELECT id, at FROM activity ORDER BY id DESC LIMIT 1", [], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()
            .map_err(err)?;
        drop(db);
        let (id, at) = last.unwrap_or((0, 0));
        let _ = crate::notes::store::write_atomic(&marker, serde_json::json!({ "rules": SCRUB_RULES, "upTo": id, "at": at }).to_string().as_bytes());
        Ok(new.len())
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Connection> {
        self.conn.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// A statement as it is, or [`secret::NOT_KEPT`] when it may hold a password (by every kind's
    /// rules, whatever `kind` is: [`secret::has_secret_any`]). Kept to [`MAX_LOGGED`] bytes.
    fn mask(kind: Option<DbKind>, text: Option<String>) -> Option<String> {
        text.map(|t| cut_logged(hide(kind, &t)))
    }

    pub fn insert(&self, a: NewActivity) -> DbResult<i64> {
        // Only the entries the message shows (their arguments are parts of it, nothing more).
        let made = match &a.message {
            Some(m) => crate::i18n::used_in(m, a.made),
            None => Vec::new(),
        };
        let made = (!made.is_empty())
            .then(|| serde_json::to_string(&made).ok())
            .flatten();
        // The server's message may quote the password of the statement.
        let message = a.message.clone().map(|m| scrub_message(a.kind, m, [&a.statement, &a.final_statement]));
        // The entries carry the same text: the message is then shown as it was written.
        let made = if message == a.message { made } else { None };
        let mut a = NewActivity {
            message: message.map(cut_logged),
            made: Vec::new(),
            ..a
        };
        // A user variable used where a password goes takes the entries setting it; one setting
        // a variable used so this run is taken too ([`uservar`]).
        let uses: Vec<String> = [&a.statement, &a.final_statement].into_iter().flatten().flat_map(|s| uservar::password_vars(s)).collect();
        let raw = [a.statement.clone(), a.final_statement.clone()];
        let (st, fin) = (a.statement.take(), a.final_statement.take());
        let not = |t: &Option<String>| t.as_ref().map(|_| secret::NOT_KEPT.to_owned());
        let (none_st, none_fin, none_msg) = (not(&st), not(&fin), not(&a.message));
        let (masked_st, masked_fin) = (Self::mask(a.kind, st), Self::mask(a.kind, fin));
        let id = {
            let db = self.lock();
            // Under the lock, as in the query history: two entries recorded at the same time
            // see each other.
            // Every text noted (no stopping at the first that sets one).
            let mut sets_used = false;
            if let Some(c) = a.conn_id.as_deref() {
                for s in raw.iter().flatten() {
                    sets_used |= self.used.note(c, &uses, s);
                }
            }
            let (statement, final_statement) = if sets_used { (none_st, none_fin) } else { (masked_st, masked_fin) };
            if sets_used {
                a.message = none_msg;
            }
            let made = if sets_used { None } else { made };
            db.execute(
                "INSERT INTO activity (at, client, conn_id, conn_name, kind, database, tool, statement, \
                 outcome, rows, elapsed_ms, decision, final_statement, message, made, backup_id) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)",
                params![
                    now_ms(),
                    a.client,
                    a.conn_id,
                    a.conn_name,
                    a.kind.map(kind_name),
                    a.database,
                    a.tool,
                    statement,
                    a.outcome.key(),
                    a.rows.map(|n| n as i64),
                    a.elapsed_ms,
                    a.decision.map(Decision::key),
                    final_statement,
                    a.message,
                    made,
                    a.backup_id,
                ],
            )
            .map_err(err)?;
            let id = db.last_insert_rowid();
            if let (false, Some(conn)) = (uses.is_empty(), a.conn_id.as_deref()) {
                forget(&db, setting(&db, conn, &uses.iter().cloned().collect())?)?;
            }
            id
        };
        if self.inserts.fetch_add(1, Ordering::Relaxed) % PRUNE_EVERY == PRUNE_EVERY - 1 {
            self.prune()?;
        }
        Ok(id)
    }

    /// Newest first.
    pub fn list(&self, q: &ActivityQuery) -> DbResult<Vec<Activity>> {
        let limit = q.limit.unwrap_or(200).clamp(1, 2000);
        let db = self.lock();
        let mut stmt = db
            .prepare_cached(
                "SELECT id, at, client, conn_id, conn_name, kind, database, tool, statement, outcome, \
                 rows, elapsed_ms, decision, final_statement, message, made, backup_id FROM activity \
                 WHERE (?1 IS NULL OR conn_id = ?1) AND (?2 IS NULL OR client = ?2) \
                   AND (?3 IS NULL OR outcome = ?3) AND (?4 IS NULL OR id < ?4) \
                 ORDER BY id DESC LIMIT ?5",
            )
            .map_err(err)?;
        let rows = stmt
            .query_map(
                params![
                    q.conn_id,
                    q.client,
                    q.outcome.map(Outcome::key),
                    q.before_id,
                    limit
                ],
                |r| {
                    Ok(Activity {
                        id: r.get(0)?,
                        at: r.get(1)?,
                        client: r.get(2)?,
                        conn_id: r.get(3)?,
                        conn_name: r.get(4)?,
                        kind: r
                            .get::<_, Option<String>>(5)?
                            .as_deref()
                            .and_then(kind_from),
                        database: r.get(6)?,
                        tool: r.get(7)?,
                        statement: r.get(8)?,
                        outcome: Outcome::from_key(&r.get::<_, String>(9)?),
                        rows: r.get::<_, Option<i64>>(10)?.map(|n| n.max(0) as u64),
                        elapsed_ms: r.get(11)?,
                        decision: r
                            .get::<_, Option<String>>(12)?
                            .as_deref()
                            .and_then(Decision::from_key),
                        final_statement: r.get(13)?,
                        shown: shown(
                            r.get::<_, Option<String>>(14)?.as_deref(),
                            r.get::<_, Option<String>>(15)?.as_deref(),
                        ),
                        message: r.get(14)?,
                        backup_id: r.get(16)?,
                    })
                },
            )
            .map_err(err)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(err)
    }

    /// Client names seen (for the filter).
    pub fn clients(&self) -> DbResult<Vec<String>> {
        let db = self.lock();
        let mut stmt = db
            .prepare_cached("SELECT DISTINCT client FROM activity ORDER BY client")
            .map_err(err)?;
        let rows = stmt.query_map([], |r| r.get(0)).map_err(err)?;
        rows.collect::<Result<Vec<String>, _>>().map_err(err)
    }

    pub fn count(&self) -> DbResult<u64> {
        let n: i64 = self
            .lock()
            .query_row("SELECT count(*) FROM activity", [], |r| r.get(0))
            .map_err(err)?;
        Ok(n.max(0) as u64)
    }

    pub fn clear(&self) -> DbResult<()> {
        let db = self.lock();
        db.execute("DELETE FROM activity", []).map_err(err)?;
        db.execute_batch("VACUUM").map_err(err)?;
        Ok(())
    }

    /// Drops entries older than 30 days and beyond the newest 10,000.
    pub fn prune(&self) -> DbResult<()> {
        let db = self.lock();
        let cutoff = now_ms() - KEEP_DAYS * 86_400_000;
        db.execute("DELETE FROM activity WHERE at < ?1", [cutoff])
            .map_err(err)?;
        let keep_from: Option<i64> = db
            .query_row(
                "SELECT id FROM activity ORDER BY id DESC LIMIT 1 OFFSET ?1",
                [KEEP_ENTRIES - 1],
                |r| r.get(0),
            )
            .optional()
            .map_err(err)?;
        if let Some(id) = keep_from {
            db.execute("DELETE FROM activity WHERE id < ?1", [id])
                .map_err(err)?;
        }
        Ok(())
    }

    /// Test hook: sets an entry's time.
    #[doc(hidden)]
    pub fn backdate(&self, id: i64, at: i64) -> DbResult<()> {
        self.lock()
            .execute("UPDATE activity SET at = ?2 WHERE id = ?1", params![id, at])
            .map_err(err)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(statement: &str) -> NewActivity {
        NewActivity {
            client: "claude-code".into(),
            conn_id: Some("c1".into()),
            conn_name: Some("本地".into()),
            kind: Some(DbKind::Mysql),
            database: None,
            tool: "run_query".into(),
            statement: Some(statement.into()),
            outcome: Outcome::Ok,
            rows: Some(3),
            elapsed_ms: 1.5,
            decision: None,
            final_statement: None,
            message: None,
            made: Vec::new(),
            backup_id: None,
        }
    }

    /// A user variable used where a password goes takes the entries of its connection that set
    /// it: when the using one is logged (also when the setting one comes after it), and when
    /// entries 1.16.0 kept are read again. Not `@uid`, not another connection's.
    #[test]
    fn a_variable_set_then_used_for_a_password() {
        let dir = std::env::temp_dir().join(format!("v117-agentvar-{}", uuid::Uuid::new_v4()));
        let log = ActivityLog::open(&dir).unwrap();
        let pw = ["Hq7", "zXv"].concat();
        let on = |c: &str, s: &str| NewActivity { conn_id: Some(c.into()), message: Some("x".into()), ..entry(s) };
        let set = format!("SET @p = '{pw}'");
        log.insert(on("c1", &set)).unwrap();
        log.insert(on("c1", "SET @uid = 5")).unwrap();
        log.insert(on("c2", &set)).unwrap();
        log.insert(on("c1", "CREATE USER x IDENTIFIED BY @P")).unwrap();
        log.insert(on("c1", &format!("SELECT @p := '{pw}'"))).unwrap();
        let rows = |c: &str| {
            let mut v: Vec<(Option<String>, Option<String>)> =
                log.list(&ActivityQuery::default()).unwrap().into_iter().filter(|a| a.conn_id.as_deref() == Some(c)).map(|a| (a.statement, a.message)).collect();
            v.reverse();
            v
        };
        let nk = || Some(secret::NOT_KEPT.to_owned());
        assert_eq!(rows("c1"), [(nk(), nk()), (Some("SET @uid = 5".into()), Some("x".into())), (nk(), nk()), (nk(), nk())]);
        assert_eq!(rows("c2"), [(Some(set.clone()), Some("x".into()))]);
        // As 1.16.0 kept them (the variable's name hidden with what follows it), read again.
        {
            let db = log.lock();
            for (c, s) in [("c3", set.as_str()), ("c3", "SET PASSWORD = ***"), ("c3", "SET @uid = 5")] {
                db.execute("INSERT INTO activity (at, client, conn_id, kind, tool, statement, outcome, elapsed_ms) VALUES (1, 'a', ?1, 'mysql', 'run_query', ?2, 'ok', 1)", params![c, s]).unwrap();
            }
        }
        assert_eq!(log.count_old().unwrap(), 2, "counted first: c3's two");
        assert_eq!(log.scrub_old().unwrap(), 2);
        assert_eq!(rows("c3").into_iter().map(|r| r.0).collect::<Vec<_>>(), [nk(), nk(), Some("SET @uid = 5".into())]);
        assert_eq!(rows("c2"), [(Some(set.clone()), Some("x".into()))], "another connection's variable");
        drop(log);
        for f in ["activity.sqlite", "activity.sqlite-wal"] {
            let b = std::fs::read(dir.join(f)).unwrap_or_default();
            let n = b.windows(pw.len()).filter(|w| *w == pw.as_bytes()).count();
            assert!(n <= 1, "{f}: only c2's entry keeps it ({n})");
        }
        std::fs::remove_dir_all(dir).ok();
    }

    /// 1.17.0: all or nothing. A statement that may hold a password isn't kept, nor the server's
    /// message about it; other messages as the server wrote them, without what they repeat of
    /// the input (a mistyped keyword hides the password from the rules, not from the echo).
    #[test]
    fn a_message_quoting_the_password_is_masked() {
        let dir = std::env::temp_dir().join(format!("win-agentlog-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let log = ActivityLog::open(&dir).unwrap();
        for kind in [Some(DbKind::Postgres), None] {
            log.insert(NewActivity {
                kind,
                message: Some("syntax error at or near \"hunter77\"".into()),
                ..entry("ALTER USER a PASSWORD hunter77")
            })
            .unwrap();
        }
        let all: Vec<(String, String)> = log
            .lock()
            .prepare("SELECT statement, message FROM activity")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        assert_eq!(all.len(), 2);
        for a in all {
            assert_eq!(a, (secret::NOT_KEPT.into(), secret::NOT_KEPT.into()));
        }
        log.insert(NewActivity {
            message: Some("You have an error in your SQL syntax; check the manual near 'IDNETIFEID BY 'hunter77'' at line 1".into()),
            ..entry("ALTER USER a IDNETIFEID BY 'hunter77'")
        })
        .unwrap();
        log.insert(NewActivity { message: Some("password authentication failed for user \"app\"".into()), ..entry("SELECT 1") }).unwrap();
        let got: Vec<String> = log.lock().prepare("SELECT message FROM activity WHERE id > 2 ORDER BY id").unwrap().query_map([], |r| r.get(0)).unwrap().map(|r| r.unwrap()).collect();
        // (Mistyped by two letters, the statement itself is kept: its password isn't seen. A
        // known limit; one letter off, `IDENTIFED`, it is.)
        assert_eq!(got, ["You have an error in your SQL syntax; check the manual near '\u{2026}' at line 1", "password authentication failed for user \"app\""]);
        drop(log);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 1.17.0: entries an older version wrote are read again by the new rules once: the fixed
    /// text in place of one that may hold a password or that it hid something in (`***` by a
    /// password word), gone from the file's bytes; the next pass reads only what came after.
    #[test]
    fn old_entries_are_read_again() {
        let dir = std::env::temp_dir().join(format!("v117-agentlog-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let log = ActivityLog::open(&dir).unwrap();
        let ids: Vec<i64> = (0..5).map(|_| log.insert(entry("SELECT 1")).unwrap()).collect();
        // As 1.16.0 kept them (its rules found none of these), and as an earlier 1.17.0 build
        // hid one at the wrong place.
        for (id, st, msg) in [
            (ids[0], "SELECT 1 -- token: hunter2", None),
            (ids[1], "SET @p = 'hunter2'; CREATE USER x IDENTIFIED BY @p", Some("near 'hunter2' at line 1")),
            (ids[2], "SELECT 2", None),
            (ids[3], "db.u.updateOne({}, {$set: {\"smtp.password\"***\"hunter2\"}})", None),
            (ids[4], "SELECT 3", Some("near 'IDENTIFED BY 'hunter2'' at line 1")),
        ] {
            log.lock().execute("UPDATE activity SET statement = ?2, message = ?3 WHERE id = ?1", rusqlite::params![id, st, msg]).unwrap();
        }
        assert_eq!((log.count_old().unwrap(), log.count_old().unwrap()), (4, 4));
        assert_eq!(log.scrub_old().unwrap(), 4);
        let rows: Vec<(String, Option<String>)> = log
            .lock()
            .prepare("SELECT statement, message FROM activity ORDER BY id")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        assert_eq!(rows[0].0, secret::NOT_KEPT);
        assert_eq!(rows[1], (secret::NOT_KEPT.to_owned(), Some(secret::NOT_KEPT.to_owned())));
        assert_eq!(rows[2].0, "SELECT 2");
        assert_eq!(rows[3].0, secret::NOT_KEPT);
        assert_eq!(rows[4], ("SELECT 3".to_owned(), Some("near '\u{2026}' at line 1".to_owned())));
        for f in ["activity.sqlite", "activity.sqlite-wal"] {
            let bytes = std::fs::read(dir.join(f)).unwrap_or_default();
            assert!(!bytes.windows(7).any(|w| w == b"hunter2"), "{f}");
        }
        assert!(dir.join("activity.sqlite.checked").exists());
        // Read once: an entry stored as it was by an older version since the pass, after it, is read next time.
        assert_eq!(log.scrub_old().unwrap(), 0);
        let id = log.insert(entry("SELECT 3")).unwrap();
        log.lock().execute("UPDATE activity SET statement = 'SELECT 3 -- token: hunter2' WHERE id = ?1", [id]).unwrap();
        assert_eq!(log.scrub_old().unwrap(), 1);
        drop(log);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A statement cut when it was stored (16 KiB and the note of its total)
    /// isn't cut again when read again: the note keeps the total it gave, in its language.
    #[test]
    fn a_cut_statement_is_not_cut_again() {
        let dir = std::env::temp_dir().join(format!("v117-agentcut-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let log = ActivityLog::open(&dir).unwrap();
        let long = format!("SELECT '{}'", "x".repeat(MAX_LOGGED + 4000));
        let message = format!("near '{}' at line 1", "y".repeat(MAX_LOGGED + 10));
        let id = log.insert(NewActivity { message: Some(message), ..entry(&long) }).unwrap();
        let read = |log: &ActivityLog| -> (String, String) {
            log.lock().query_row("SELECT statement, message FROM activity WHERE id = ?1", [id], |r| Ok((r.get(0)?, r.get(1)?))).unwrap()
        };
        let (st, msg) = read(&log);
        assert!(st.len() > MAX_LOGGED && st.contains(&(MAX_LOGGED + 4000 + 9).to_string()), "cut once, its total noted");
        // As stored by an earlier build (rules 1): read again in full.
        let _ = std::fs::remove_file(dir.join("activity.sqlite.checked"));
        assert_eq!(log.scrub_old().unwrap(), 0);
        assert_eq!(read(&log), (st, msg));
        drop(log);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unknown_kind_masks_every_dialect_and_long_text_is_cut() {
        for s in ["CREATE USER 'a'@'%' IDENTIFIED BY 'hunter22'", "ALTER ROLE a PASSWORD 'hunter33'", "AUTH hunter44"] {
            assert_eq!(ActivityLog::mask(None, Some(s.into())).unwrap(), secret::NOT_KEPT, "{s}");
        }
        assert_eq!(ActivityLog::mask(None, Some("SELECT password FROM users".into())).unwrap(), "SELECT password FROM users");
        // Commented out (1.15.2): SQL, MySQL's conditional comment, the MongoDB shell.
        for (kind, s) in [
            (Some(DbKind::Postgres), "SELECT 1; -- ALTER USER bob PASSWORD 'hunter55'"),
            (Some(DbKind::Mysql), "/*!50706 CREATE USER a IDENTIFIED BY 'hunter55' */"),
            (Some(DbKind::Mongodb), "// db.createUser({user: 'a', pwd: 'hunter55', roles: []})"),
            (None, "/* CREATE USER a IDENTIFIED BY 'hunter55' */ SELECT 1"),
        ] {
            let got = ActivityLog::mask(kind, Some(s.into())).unwrap();
            assert_eq!(got, secret::NOT_KEPT, "{s}");
        }
        let long = format!("SELECT 1 {}", " ".repeat(5_000_000));
        assert!(
            ActivityLog::mask(Some(DbKind::Postgres), Some(long))
                .unwrap()
                .len()
                <= MAX_LOGGED + 64
        );
    }

    #[test]
    fn passwords_are_masked_and_old_entries_pruned() {
        let dir = std::env::temp_dir().join(format!("dbc-activity-{}", uuid::Uuid::new_v4()));
        let log = ActivityLog::open(&dir).unwrap();
        log.insert(entry("CREATE USER 'a'@'%' IDENTIFIED BY 'hunter22'"))
            .unwrap();
        let got = log.list(&ActivityQuery::default()).unwrap();
        assert_eq!(got.len(), 1);
        assert!(!got[0].statement.as_deref().unwrap().contains("hunter22"));
        let old = log.insert(entry("SELECT 1")).unwrap();
        log.backdate(old, now_ms() - (KEEP_DAYS + 1) * 86_400_000)
            .unwrap();
        log.prune().unwrap();
        assert_eq!(log.count().unwrap(), 1);
        let filtered = log
            .list(&ActivityQuery {
                outcome: Some(Outcome::Denied),
                ..Default::default()
            })
            .unwrap();
        assert!(filtered.is_empty());
        assert_eq!(log.clients().unwrap(), vec!["claude-code".to_string()]);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
