//! Writing queries with AI, and helping to check them (1.9.0).
//!
//! - `prefs`: which source, which model, what each connection may send.
//! - `context`: the tables that matter for a question, picked locally, rendered with notes.
//! - `prompt`, `answer`: what each helper asks and how the answer is read.
//! - `providers`: 本机 Claude Code / Claude API / OpenAI-compatible, each prepared (the
//!   preview shows exactly that) and then sent; `http` is the small client under them.
//! - `log`: 「AI 请求记录」.
//!
//! Nothing the AI writes is run here: the answer goes back to the editor as a suggestion, and
//! running it goes through the query tab's usual checks.

pub mod answer;
pub mod context;
pub mod http;
pub mod log;
pub mod mask;
pub mod prefs;
pub mod prompt;
pub mod providers;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::error::DbResult;

/// How long a database's structure read for the context is reused.
pub const SCHEMA_TTL: Duration = Duration::from_secs(60);

/// Read time and schema, per (connection, database).
type CachedSchema = (Instant, Arc<context::DbSchema>);

pub struct Ai {
    pub prefs: prefs::PrefsStore,
    pub log: log::Log,
    /// Requests in flight, by the id the window gave them (for 取消).
    running: Mutex<HashMap<String, tokio::task::AbortHandle>>,
    /// Ids cancelled before they were tracked (取消 can arrive before the request registers).
    cancelled: Mutex<Vec<String>>,
    /// Structure read for contexts, per (connection, database).
    schemas: Mutex<HashMap<(String, String), CachedSchema>>,
    /// `claude` found on this computer (looked up once; a path set in the settings wins).
    claude: Mutex<Option<Option<PathBuf>>>,
}

impl Ai {
    pub fn open(data_dir: &Path) -> DbResult<Self> {
        let dir = data_dir.join("ai");
        Ok(Self {
            prefs: prefs::PrefsStore::load(&dir),
            log: log::Log::open(&dir)?,
            running: Mutex::new(HashMap::new()),
            cancelled: Mutex::new(Vec::new()),
            schemas: Mutex::new(HashMap::new()),
            claude: Mutex::new(None),
        })
    }

    /// 1.18.0: the request log keeps no request setting a user variable used where a password
    /// goes: read again when a variable is newly used there.
    pub fn link(self: &Arc<Self>, linked: Arc<crate::store::uservar::Linked>) {
        self.log.link(linked.clone());
        let me = Arc::downgrade(self);
        linked.listen_all(Arc::new(move || {
            if let Some(me) = me.upgrade() {
                let _ = me.log.forget_linked();
            }
        }));
    }

    pub fn track(&self, id: &str, h: tokio::task::AbortHandle) {
        let mut running = self.running.lock().unwrap_or_else(|e| e.into_inner());
        let mut cancelled = self.cancelled.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(i) = cancelled.iter().position(|c| c == id) {
            cancelled.remove(i);
            h.abort();
            return;
        }
        running.insert(id.to_owned(), h);
    }

    pub fn untrack(&self, id: &str) {
        self.running.lock().unwrap_or_else(|e| e.into_inner()).remove(id);
    }

    /// Stops a request; `false` when it is not running (finished already).
    pub fn cancel(&self, id: &str) -> bool {
        let mut running = self.running.lock().unwrap_or_else(|e| e.into_inner());
        match running.remove(id) {
            Some(h) => {
                h.abort();
                true
            }
            None => {
                // Not registered yet (or finished): remembered, so a late `track` stops it.
                let mut cancelled = self.cancelled.lock().unwrap_or_else(|e| e.into_inner());
                cancelled.push(id.to_owned());
                let n = cancelled.len();
                if n > 64 {
                    cancelled.drain(..n - 64);
                }
                false
            }
        }
    }

    pub fn cached_schema(&self, conn_id: &str, database: &str) -> Option<Arc<context::DbSchema>> {
        self.schemas
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&(conn_id.to_owned(), database.to_owned()))
            .filter(|(at, _)| at.elapsed() < SCHEMA_TTL)
            .map(|(_, s)| s.clone())
    }

    pub fn cache_schema(&self, conn_id: &str, database: &str, s: Arc<context::DbSchema>) {
        let mut m = self.schemas.lock().unwrap_or_else(|e| e.into_inner());
        m.retain(|_, (at, _)| at.elapsed() < SCHEMA_TTL);
        m.insert((conn_id.to_owned(), database.to_owned()), (Instant::now(), s));
    }

    pub fn forget_schemas(&self, conn_id: &str) {
        self.schemas.lock().unwrap_or_else(|e| e.into_inner()).retain(|(c, _), _| c != conn_id);
    }

    /// The `claude` to run: the one set in the settings, else the one found.
    pub fn claude(&self) -> Option<PathBuf> {
        let set = self.prefs.get().claude_path;
        if !set.trim().is_empty() {
            let p = PathBuf::from(set.trim());
            return p.is_file().then_some(p);
        }
        let mut c = self.claude.lock().unwrap_or_else(|e| e.into_inner());
        if c.is_none() {
            *c = Some(crate::agent::clients::find_claude(&crate::agent::paths::home()));
        }
        c.clone().flatten()
    }

    /// Looks for `claude` again (the settings page's 重新检测).
    pub fn redetect_claude(&self) -> Option<PathBuf> {
        *self.claude.lock().unwrap_or_else(|e| e.into_inner()) = None;
        self.claude()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn cancel_before_track_still_stops_it() {
        let dir = std::env::temp_dir().join(format!("dbclient-ai-test-{}", uuid::Uuid::new_v4()));
        let ai = Ai::open(&dir).unwrap();
        assert!(!ai.cancel("r1"));
        let t = crate::i18n::spawn(async { tokio::time::sleep(std::time::Duration::from_secs(30)).await });
        ai.track("r1", t.abort_handle());
        assert!(t.await.unwrap_err().is_cancelled());
        // Tracked first, cancelled after: as before.
        let t = crate::i18n::spawn(async { tokio::time::sleep(std::time::Duration::from_secs(30)).await });
        ai.track("r2", t.abort_handle());
        assert!(ai.cancel("r2"));
        assert!(t.await.unwrap_err().is_cancelled());
        drop(ai);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
