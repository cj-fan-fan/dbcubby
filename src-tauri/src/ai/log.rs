//! 「AI 请求记录」(1.9.0): one row per request in `ai/requests.sqlite` — time, source, model,
//! connection, tokens, time to the first piece of the answer and in all, how it ended. What
//! was sent (and what came back) is kept on this computer for 7 days, then deleted; the rows
//! themselves stay for 90 days (at most 5000). API keys never get here: they are only ever an
//! HTTP header, and every stored text goes through [`scrub`] first anyway.

use std::collections::HashSet;
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock};

use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

use crate::error::{DbError, DbResult};
use crate::store::history::now_ms;
use crate::store::uservar::{sets_any_within, Linked};

/// How long the content sent to the AI (and its answer) stays on disk.
pub const KEEP_CONTENT_DAYS: i64 = 7;
pub const KEEP_DAYS: i64 = 90;
pub const KEEP_ENTRIES: i64 = 5000;
const DAY_MS: i64 = 86_400_000;

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct Entry {
    pub id: i64,
    pub at: i64,
    /// generate / fix / explain / slow / notes / test
    pub task: String,
    pub source: String,
    pub model: String,
    pub conn_id: String,
    pub conn_name: String,
    pub database: String,
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub cache_read_tokens: Option<u64>,
    pub cache_write_tokens: Option<u64>,
    /// From pressing to the first piece of the answer.
    pub first_ms: Option<u64>,
    pub total_ms: u64,
    /// ok / error / cancelled / refused
    pub status: String,
    pub error: Option<String>,
    /// Whether the content is still kept (list rows leave it out).
    pub has_content: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Content {
    pub sent: Option<String>,
    pub answer: Option<String>,
}

pub struct Log {
    conn: Mutex<Connection>,
    /// This run's user variables used where a password goes (1.18.0, [`Log::link`]).
    linked: OnceLock<Arc<Linked>>,
}

/// Removes every secret from a text before it is stored or shown.
pub fn scrub(text: &str, secrets: &[String]) -> String {
    let mut out = text.to_owned();
    for s in secrets {
        if s.len() >= 8 {
            out = out.replace(s.as_str(), "***");
        }
    }
    out
}

impl Log {
    pub fn open(dir: &Path) -> DbResult<Self> {
        crate::agent::paths::ensure_dir(dir)?;
        let conn = crate::store::open_own_db(&dir.join("requests.sqlite"))
            .map_err(|e| DbError::internal(tr!(AI_CANT_OPEN_AI_REQUEST_LOG, e)))?;
        conn.execute_batch(
            // secure_delete: content that is removed is overwritten in the file, not left in
            // free pages.
            "PRAGMA secure_delete = ON;
             PRAGMA journal_mode = WAL;
             CREATE TABLE IF NOT EXISTS requests (
               id INTEGER PRIMARY KEY,
               at INTEGER NOT NULL,
               task TEXT NOT NULL,
               source TEXT NOT NULL,
               model TEXT NOT NULL,
               conn_id TEXT NOT NULL,
               conn_name TEXT NOT NULL,
               database TEXT NOT NULL,
               input_tokens INTEGER,
               output_tokens INTEGER,
               cache_read INTEGER,
               cache_write INTEGER,
               first_ms INTEGER,
               total_ms INTEGER NOT NULL,
               status TEXT NOT NULL,
               error TEXT,
               sent TEXT,
               answer TEXT
             );
             CREATE INDEX IF NOT EXISTS requests_at ON requests(at);",
        )
        .map_err(sql)?;
        let log = Self {
            conn: Mutex::new(conn),
            linked: OnceLock::new(),
        };
        log.prune(now_ms())?;
        Ok(log)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Connection> {
        self.conn.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Takes this run's variables used where a password goes: a request recorded from now on that
    /// sets one keeps nothing of what was sent and answered. The caller has [`Log::forget_linked`]
    /// run when one is new.
    pub fn link(&self, linked: Arc<Linked>) {
        let _ = self.linked.set(linked);
    }

    /// Reads the requests kept again (1.18.0): one whose text sets a user variable used where a
    /// password goes ([`crate::store::uservar`]) has [`crate::store::secret::NOT_KEPT`] in place
    /// of what was sent, answered and said to be wrong. Returns how many requests changed.
    pub fn forget_linked(&self) -> DbResult<usize> {
        let Some(vars) = self.linked.get().map(|l| l.vars()).filter(|v| !v.is_empty()) else {
            return Ok(0);
        };
        let c = self.lock();
        let rows: Vec<(i64, Texts)> = {
            let mut st = c
                .prepare("SELECT id, sent, answer, error FROM requests WHERE instr(coalesce(sent, '') || coalesce(answer, '') || coalesce(error, ''), '@') > 0")
                .map_err(sql)?;
            let it = st.query_map([], |r| Ok((r.get(0)?, [r.get(1)?, r.get(2)?, r.get(3)?]))).map_err(sql)?;
            it.collect::<Result<_, _>>().map_err(sql)?
        };
        let mut n = 0;
        for (id, texts) in rows {
            if !sets_one(&texts, &vars) {
                continue;
            }
            let [s, a, e] = not_kept(&texts);
            if [&s, &a, &e] == [&texts[0], &texts[1], &texts[2]] {
                continue;
            }
            c.execute("UPDATE requests SET sent = ?2, answer = ?3, error = ?4 WHERE id = ?1", params![id, s, a, e]).map_err(sql)?;
            n += 1;
        }
        if n > 0 {
            // As in `scrub`: nothing of it left in a rebuilt page or the WAL.
            c.execute_batch("VACUUM").map_err(sql)?;
            wipe_wal(&c);
        }
        Ok(n)
    }

    /// Adds a finished request. `secrets` are replaced in every text first.
    pub fn add(&self, e: &Entry, content: &Content, secrets: &[String]) -> DbResult<i64> {
        let c = self.lock();
        let mut texts: Texts = [&content.sent, &content.answer, &e.error].map(|t| t.as_deref().map(|t| scrub(t, secrets)));
        // The variables are read with the log locked: one noted after this has the log read
        // again (`forget_linked`), this request too.
        if self.linked.get().is_some_and(|l| sets_one(&texts, &l.vars())) {
            texts = not_kept(&texts);
        }
        let [sent, answer, error] = texts;
        c.execute(
            "INSERT INTO requests (at, task, source, model, conn_id, conn_name, database, input_tokens, output_tokens,
               cache_read, cache_write, first_ms, total_ms, status, error, sent, answer)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17)",
            params![
                e.at,
                e.task,
                e.source,
                e.model,
                e.conn_id,
                e.conn_name,
                e.database,
                e.input_tokens.map(|n| n as i64),
                e.output_tokens.map(|n| n as i64),
                e.cache_read_tokens.map(|n| n as i64),
                e.cache_write_tokens.map(|n| n as i64),
                e.first_ms.map(|n| n as i64),
                e.total_ms as i64,
                e.status,
                error,
                sent,
                answer,
            ],
        )
        .map_err(sql)?;
        let id = c.last_insert_rowid();
        drop(c);
        self.prune(now_ms())?;
        Ok(id)
    }

    /// Deletes content older than 7 days and rows past the limits. Runs when the app starts,
    /// once a day while it runs, and after each new entry.
    pub fn prune(&self, now: i64) -> DbResult<()> {
        let c = self.lock();
        let mut n = c
            .execute(
                "UPDATE requests SET sent = NULL, answer = NULL WHERE at < ?1 AND (sent IS NOT NULL OR answer IS NOT NULL)",
                params![now - KEEP_CONTENT_DAYS * DAY_MS],
            )
            .map_err(sql)?;
        n += c
            .execute(
                "DELETE FROM requests WHERE at < ?1",
                params![now - KEEP_DAYS * DAY_MS],
            )
            .map_err(sql)?;
        n += c
            .execute(
                "DELETE FROM requests WHERE id NOT IN (SELECT id FROM requests ORDER BY at DESC, id DESC LIMIT ?1)",
                params![KEEP_ENTRIES],
            )
            .map_err(sql)?;
        if n > 0 {
            wipe_wal(&c);
        }
        Ok(())
    }

    pub fn list(&self, limit: u32) -> DbResult<Vec<Entry>> {
        let c = self.lock();
        let mut st = c
            .prepare(
                "SELECT id, at, task, source, model, conn_id, conn_name, database, input_tokens, output_tokens,
                   cache_read, cache_write, first_ms, total_ms, status, error, (sent IS NOT NULL OR answer IS NOT NULL)
                 FROM requests ORDER BY at DESC, id DESC LIMIT ?1",
            )
            .map_err(sql)?;
        let rows = st
            .query_map(params![limit], |r| {
                let u = |i: usize| r.get::<_, Option<i64>>(i).map(|v| v.map(|n| n as u64));
                Ok(Entry {
                    id: r.get(0)?,
                    at: r.get(1)?,
                    task: r.get(2)?,
                    source: r.get(3)?,
                    model: r.get(4)?,
                    conn_id: r.get(5)?,
                    conn_name: r.get(6)?,
                    database: r.get(7)?,
                    input_tokens: u(8)?,
                    output_tokens: u(9)?,
                    cache_read_tokens: u(10)?,
                    cache_write_tokens: u(11)?,
                    first_ms: u(12)?,
                    total_ms: r.get::<_, i64>(13)? as u64,
                    status: r.get(14)?,
                    error: r.get(15)?,
                    has_content: r.get(16)?,
                })
            })
            .map_err(sql)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(sql)
    }

    pub fn content(&self, id: i64) -> DbResult<Content> {
        let c = self.lock();
        Ok(c.query_row(
            "SELECT sent, answer FROM requests WHERE id = ?1",
            params![id],
            |r| {
                Ok(Content {
                    sent: r.get(0)?,
                    answer: r.get(1)?,
                })
            },
        )
        .optional()
        .map_err(sql)?
        .unwrap_or_default())
    }

    /// What was sent and answered before 1.17.0 (kept 7 days) read again: a text that may hold a
    /// password ([`crate::store::secret::old_has_secret`]: by today's rules, or `***` by a
    /// password word), [`crate::store::secret::NOT_KEPT`] in its place; an error only for `***`
    /// by a password word (the rules don't read a server's words). Returns how many requests
    /// changed.
    pub fn scrub_old(&self) -> DbResult<usize> {
        self.scrub(true)
    }

    /// How many requests [`Self::scrub_old`] would change now; nothing written.
    pub fn count_old(&self) -> DbResult<usize> {
        self.scrub(false)
    }

    fn scrub(&self, write: bool) -> DbResult<usize> {
        use crate::store::secret;
        let hide = |t: Option<String>| t.map(|t| if secret::old_has_secret(None, &t) { secret::NOT_KEPT.to_owned() } else { t });
        let hide_error = |t: Option<String>| t.map(|t| if secret::old_masked(&t) { secret::NOT_KEPT.to_owned() } else { t });
        /// `id`, `sent`, `answer`, `error`.
        type Row = (i64, Option<String>, Option<String>, Option<String>);
        let c = self.lock();
        let rows: Vec<Row> = {
            let mut st = c.prepare("SELECT id, sent, answer, error FROM requests").map_err(sql)?;
            let it = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))).map_err(sql)?;
            it.collect::<Result<_, _>>().map_err(sql)?
        };
        let mut n = 0;
        for (id, sent, answer, error) in rows {
            let (s2, a2, e2) = (hide(sent.clone()), hide(answer.clone()), hide_error(error.clone()));
            if s2 != sent || a2 != answer || e2 != error {
                if !write {
                    n += 1;
                    continue;
                }
                c.execute("UPDATE requests SET sent = ?2, answer = ?3, error = ?4 WHERE id = ?1", params![id, s2, a2, e2]).map_err(sql)?;
                n += 1;
            }
        }
        if n > 0 && write {
            // secure_delete is on for this file; a page rebuilt may still keep old bytes.
            c.execute_batch("VACUUM").map_err(sql)?;
            wipe_wal(&c);
        }
        Ok(n)
    }

    pub fn clear(&self) -> DbResult<()> {
        let c = self.lock();
        c.execute("DELETE FROM requests", []).map_err(sql)?;
        wipe_wal(&c);
        Ok(())
    }

    /// Everything stored, as text (tests look for keys in it).
    #[cfg(test)]
    pub fn dump(&self) -> String {
        let c = self.lock();
        let mut st = c.prepare("SELECT * FROM requests").unwrap();
        let n = st.column_count();
        let mut out = String::new();
        let mut rows = st.query([]).unwrap();
        while let Some(r) = rows.next().unwrap() {
            for i in 0..n {
                let v: rusqlite::types::Value = r.get(i).unwrap();
                out.push_str(&format!("{v:?}|"));
            }
            out.push('\n');
        }
        out
    }
}

/// What was sent, the answer, the error.
type Texts = [Option<String>; 3];

/// Whether one of a request's texts sets one of `vars`.
fn sets_one(texts: &Texts, vars: &HashSet<String>) -> bool {
    !vars.is_empty() && texts.iter().flatten().any(|t| sets_any_within(t, vars))
}

/// [`crate::store::secret::NOT_KEPT`] in place of each text there is.
fn not_kept(texts: &Texts) -> Texts {
    texts.each_ref().map(|t| t.as_ref().map(|_| crate::store::secret::NOT_KEPT.to_owned()))
}

/// The old page versions in the WAL still hold removed content: copy back and empty it.
fn wipe_wal(c: &Connection) {
    let _ = c.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()));
}

fn sql(e: rusqlite::Error) -> DbError {
    DbError::internal(tr!(AI_AI_REQUEST_LOG_ERROR_E, e))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 1.17.0: what an older version sent and kept is read again by the loose rules: hidden, or
    /// the fixed text in its place, and gone from the file's bytes; read again, it stays.
    #[test]
    fn old_content_is_read_again() {
        let dir = std::env::temp_dir().join(format!("v117-ai-log-{}", uuid::Uuid::new_v4()));
        let log = Log::open(&dir).unwrap();
        let e = Entry { at: now_ms(), task: "fix".into(), source: "anthropic".into(), status: "ok".into(), ..Default::default() };
        let add = |sent: &str| log.add(&e, &Content { sent: Some(sent.into()), answer: Some("SELECT 1".into()) }, &[]).unwrap();
        let a = add("-- token: hunter2\nSELECT 1");
        let b = add("SET @p = 'hunter2'; CREATE USER x IDENTIFIED BY @p");
        let c = add("SELECT 2");
        // Hidden at the wrong place by an earlier 1.17.0 build: not trusted.
        let d = add("{\"smtp.password\"***\"hunter2\"}");
        assert_eq!((log.count_old().unwrap(), log.count_old().unwrap()), (3, 3));
        assert_eq!(log.scrub_old().unwrap(), 3);
        assert_eq!(log.content(a).unwrap().sent.as_deref(), Some(crate::store::secret::NOT_KEPT));
        assert_eq!(log.content(b).unwrap().sent.as_deref(), Some(crate::store::secret::NOT_KEPT));
        assert_eq!(log.content(c).unwrap().sent.as_deref(), Some("SELECT 2"));
        assert_eq!(log.content(d).unwrap().sent.as_deref(), Some(crate::store::secret::NOT_KEPT));
        for f in ["requests.sqlite", "requests.sqlite-wal"] {
            let bytes = std::fs::read(dir.join(f)).unwrap_or_default();
            assert!(!bytes.windows(7).any(|w| w == b"hunter2"), "{f}");
        }
        assert_eq!(log.scrub_old().unwrap(), 0);
        drop(log);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 1.18.0: `SET @p = '…'` sent to an AI, `@p` used where a password goes only later, somewhere
    /// else (a statement run, or an open tab's text): the request's record keeps nothing of it,
    /// nor does one that ends after that.
    #[test]
    fn a_variable_used_as_a_password_later() {
        use crate::store::secret::NOT_KEPT;
        use crate::store::uservar::Used;
        let dir = std::env::temp_dir().join(format!("v118-ai-log-{}", uuid::Uuid::new_v4()));
        let ai = Arc::new(crate::ai::Ai::open(&dir).unwrap());
        let (linked, used) = (Arc::new(Linked::default()), Arc::new(Used::default()));
        linked.add(&used);
        ai.link(linked.clone());
        let e = Entry { at: now_ms(), task: "fix".into(), source: "anthropic".into(), status: "ok".into(), ..Default::default() };
        let add = |sent: &str, answer: &str, error: Option<&str>| {
            let e = Entry { error: error.map(str::to_owned), ..e.clone() };
            ai.log.add(&e, &Content { sent: Some(sent.into()), answer: Some(answer.into()) }, &[]).unwrap()
        };
        let texts = |id: i64| {
            let (c, e) = (ai.log.content(id).unwrap(), ai.log.list(100).unwrap().into_iter().find(|e| e.id == id).unwrap().error);
            [c.sent, c.answer, e].map(Option::unwrap_or_default)
        };
        // A quote in the words before it, as every request's instructions have.
        let a = add("=== system ===\nExplain the user's statement.\n\n=== user ===\nSET @p = 'hunter2';", "It keeps hunter2 in @p.", Some("no"));
        // Only the answer sets it, in JSON.
        let b = add("How do I set one?", "{\"sql\":\"SET\\n  @p := 'hunter2'\",\"explanation\":\"the user's\"}", None);
        let c = add("SET @q = 'other'", "{\"sql\":\"SELECT @p\"}", None);
        let d = add("the user's text: SET @late = 'hunter3'", "ok", None);
        assert_eq!(ai.log.forget_linked().unwrap(), 0);
        assert!(texts(a)[0].contains("hunter2"));
        // Run on some connection, from the query history.
        used.note("c1", &crate::store::uservar::password_vars("CREATE USER x IDENTIFIED BY @p"), "CREATE USER x IDENTIFIED BY @p");
        assert_eq!(texts(a), [NOT_KEPT, NOT_KEPT, NOT_KEPT]);
        assert_eq!(texts(b), [NOT_KEPT, NOT_KEPT, ""]);
        assert_eq!(texts(c), ["SET @q = 'other'", "{\"sql\":\"SELECT @p\"}", ""]);
        // One that ends later.
        let f = add("again: the user's SET @P='hunter2'", "ok", None);
        assert_eq!(texts(f), [NOT_KEPT, NOT_KEPT, ""]);
        // An open tab's text, not run: on a thread of its own.
        linked.set_open(HashSet::from(["late".to_owned()]));
        let t = std::time::Instant::now();
        while texts(d)[0] != NOT_KEPT && t.elapsed().as_secs() < 10 {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(texts(d), [NOT_KEPT, NOT_KEPT, ""]);
        assert_eq!(ai.log.forget_linked().unwrap(), 0, "nothing left to change");
        for f in ["requests.sqlite", "requests.sqlite-wal"] {
            let bytes = std::fs::read(dir.join("ai").join(f)).unwrap_or_default();
            assert!(!bytes.windows(6).any(|w| w == b"hunter"), "{f}");
        }
        drop(ai);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn content_expires_and_keys_are_scrubbed() {
        let dir = std::env::temp_dir().join(format!("dbc-ai-log-{}", uuid::Uuid::new_v4()));
        // Removed even when an assertion fails.
        struct Cleanup(std::path::PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(dir.clone());
        let log = Log::open(&dir).unwrap();
        let key = "sk-ant-api03-SECRETSECRET".to_string();
        let now = now_ms();
        let old = Entry {
            at: now - 8 * DAY_MS,
            task: "generate".into(),
            source: "anthropic".into(),
            model: "claude-opus-5-5".into(),
            status: "ok".into(),
            total_ms: 1200,
            ..Default::default()
        };
        log.add(
            &old,
            &Content {
                sent: Some("old prompt".into()),
                answer: Some("x".into()),
            },
            &[],
        )
        .unwrap();
        let fresh = Entry {
            at: now,
            error: Some(format!("401 invalid key {key}")),
            ..old.clone()
        };
        let id = log
            .add(
                &fresh,
                &Content {
                    sent: Some(format!("{{\"k\":\"{key}\"}}")),
                    answer: None,
                },
                std::slice::from_ref(&key),
            )
            .unwrap();
        let list = log.list(10).unwrap();
        assert_eq!(list.len(), 2);
        assert!(list[0].has_content);
        assert!(!list[1].has_content, "content older than 7 days is gone");
        assert_eq!(list[1].total_ms, 1200, "the row itself stays");
        // Not left in free pages or in the WAL either.
        for f in ["requests.sqlite", "requests.sqlite-wal"] {
            let bytes = std::fs::read(dir.join(f)).unwrap_or_default();
            assert!(
                !bytes.windows(10).any(|w| w == b"old prompt"),
                "{f} still has removed content"
            );
        }
        assert!(log.content(id).unwrap().sent.unwrap().contains("***"));
        assert!(!log.dump().contains("SECRETSECRET"));
        // Rows older than 90 days go.
        log.prune(now + 91 * DAY_MS).unwrap();
        assert!(log.list(10).unwrap().is_empty());
        log.clear().unwrap();
    }
}
