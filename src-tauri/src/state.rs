//! Live connections.
//!
//! - **Metadata connections**: one per saved connection (per database for PostgreSQL),
//!   used only by the sidebar tree, autocompletion and the command palette.
//! - **Sessions**: one per editor/data tab, each with its own physical connection, so a
//!   slow query, an open result or a transaction in one tab never affects another.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;

use serde::Serialize;
use tokio::sync::Mutex;

use crate::connect::{self, slot, Credentials};
use crate::drivers::{AnyConnection, DbKind, TxStatus};
use crate::error::{DbError, DbResult, ErrorKind};
use crate::ssh::tunnel::TunnelManager;
use crate::ssh::SshEnv;
use crate::store::config::{ConfigStore, ConnectionConfig};
use crate::store::favorites::Favorites;
use crate::store::history::History;
use crate::store::secrets::Secrets;
use crate::store::settings::Settings;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct MetaKey {
    conn_id: String,
    /// Empty for engines where one connection reaches every database.
    database: String,
}

struct Session {
    /// Which load of the page opened it.
    page: u64,
    conn_id: String,
    conn: AnyConnection,
    info: Arc<SessionInfo>,
}

/// The saved settings of a connection and the passwords that belong to them, as
/// [`AppState::saved`] reads them.
pub type SavedPair = (ConnectionConfig, Credentials);

/// Which settings one write goes by. It reads them once, at its start: whether the place is
/// production, what has to be confirmed, the backup before and the write itself all come from
/// the same ones. Every further connection is opened with them too, and refused
/// (`CONNECTION_CHANGED`) when the saved connection leads elsewhere by then.
#[derive(Clone, Copy)]
pub enum By<'a> {
    /// Read for this write.
    Saved(&'a SavedPair),
    /// What an open connection (a tab's session, an agent's) was opened with; passwords are
    /// read when one more connection is needed.
    Open(&'a ConnectionConfig),
}

impl<'a> By<'a> {
    pub fn cfg(&self) -> &'a ConnectionConfig {
        match self {
            By::Saved(p) => &p.0,
            By::Open(c) => c,
        }
    }

    pub async fn open(&self, state: &AppState, database: Option<&str>) -> DbResult<AnyConnection> {
        match self {
            By::Saved(p) => state.open_saved(p, database).await,
            By::Open(c) => state.open_saved(&state.saved_like(c).await?, database).await,
        }
    }
}

/// What a session is (for the query history) and the transaction it has open.
pub struct SessionInfo {
    /// The settings it was opened with.
    pub cfg: ConnectionConfig,
    pub conn_id: String,
    pub conn_name: String,
    pub kind: DbKind,
    /// The database the session was opened on.
    pub database: Option<String>,
    tx: std::sync::Mutex<TxTrack>,
    /// "Stop" was pressed since the last [`take_stop`](Self::take_stop): some statements
    /// (MySQL `EXPLAIN ANALYZE`) end normally with partial results instead of failing.
    stop: std::sync::atomic::AtomicBool,
    /// Held while a "Stop" sends its cancel: what runs next on the session waits for it, so a
    /// cancel still on its way doesn't stop the next statement instead.
    stopping: tokio::sync::Mutex<()>,
    /// Held for the whole of a request that sends transaction control on the session: see
    /// [`take_turn`](Self::take_turn).
    turn: tokio::sync::Mutex<()>,
    /// "Stop" presses so far (unlike `stop`, never taken back): one while a request waits for its
    /// turn means it must not run.
    stops: std::sync::atomic::AtomicU64,
}

#[derive(Default, Clone)]
struct TxTrack {
    /// Unix ms when the transaction was first seen open.
    started_at: Option<i64>,
    /// Statements that succeeded inside it (transaction control not counted).
    statements: u32,
    /// Backups made before changes inside it (marked "rolled back" if it is).
    backups: Vec<String>,
}

/// Transaction state of a tab's session, for the UI.
#[derive(Debug, Clone, Copy, Default, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct TxInfo {
    pub status: TxStatus,
    pub statements: u32,
    /// Unix ms; `None` when idle.
    pub started_at: Option<i64>,
    /// The connection broke while a transaction was open: it is gone (the server rolls it
    /// back), the session is closed.
    pub lost: bool,
}

impl SessionInfo {
    pub fn note_stop(&self) {
        self.stops.fetch_add(1, Ordering::SeqCst);
        self.stop.store(true, Ordering::SeqCst);
    }

    /// The session to itself for a request that sends BEGIN, SAVEPOINT, ROLLBACK, COMMIT or
    /// SET LOCAL (a statement, a table save, a plan, the backup's planning, Commit / Rollback, a
    /// designer's change): such requests run one after the other on a session, never in between
    /// each other's statements. The interface can start one while another runs (an estimate
    /// after an AI suggestion, the backup still counting rows behind its confirmation): it
    /// waits. Held for the whole request, and the transaction state is read only once it is
    /// held.
    ///
    /// Reads on the session wait for the same turn ([`wait_turn`](Self::wait_turn)).
    ///
    /// Taken before [`hold_stop`](Self::hold_stop), never while holding it, and never twice: a
    /// request that has it (or a read's) doesn't call another request or read that takes it;
    /// they call the driver directly. Not taken by what must get through while a request runs
    /// ("Stop", closing the session, the transaction state, a page reload).
    ///
    /// `None`: "Stop" was pressed while it waited (with nothing of its own running, the press
    /// was for it too): the request must not run.
    pub async fn take_turn(&self) -> Option<tokio::sync::MutexGuard<'_, ()>> {
        // Counted from here: a "Stop" pressed from now on, even one waiting to send its cancel
        // while the request before holds `hold_stop`, is for this one too.
        let seen = self.stops.load(Ordering::SeqCst);
        // A cancel still on its way was for what ran before.
        self.stop_landed().await;
        let turn = self.turn.lock().await;
        if self.stops.load(Ordering::SeqCst) != seen {
            // Used up here: what ran before is over. (A "Stop" still waiting to send its cancel
            // notes it again; the next request lets that cancel land and drops it first.)
            self.take_stop();
            return None;
        }
        Some(turn)
    }

    /// The turn for a read on the session (a page of rows, fetching more, counting, the table's
    /// structure, a preview, the designer's lookups): it waits until the request before it is
    /// over, so it never runs inside that request's transaction. On PostgreSQL a read that fails
    /// there (a mistyped filter, a division by zero, a time limit) fails the whole transaction,
    /// and the COMMIT after it rolls back. It only waits: "Stop" stops what runs, and a read
    /// waiting behind it still reads.
    pub async fn wait_turn(&self) -> tokio::sync::MutexGuard<'_, ()> {
        // A cancel still on its way was for what ran before.
        self.stop_landed().await;
        let turn = self.turn.lock().await;
        // A "Stop" pressed before its turn was for what ran before, too.
        self.take_stop();
        turn
    }

    /// Notes "Stop" and sends the cancel; [`stop_landed`](Self::stop_landed) waits for it.
    pub async fn stop_with<T>(&self, cancel: impl std::future::Future<Output = T>) -> T {
        // Counted at once, before waiting for `hold_stop`: a request waiting for its turn sees
        // the press even when the one before it holds `hold_stop` and ends meanwhile.
        self.stops.fetch_add(1, Ordering::SeqCst);
        let _held = self.stopping.lock().await;
        self.stop.store(true, Ordering::SeqCst);
        cancel.await
    }

    /// While held, a "Stop" waits: for what DBCubby runs itself once the statement is over or
    /// didn't start (its check, savepoints, commit, rollback), which a cancel must not end.
    /// Also waits for a cancel on its way.
    pub async fn hold_stop(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.stopping.lock().await
    }

    /// Returns once no "Stop" is still sending its cancel (one that reached the server while
    /// nothing ran there is dropped by it).
    pub async fn stop_landed(&self) {
        drop(self.stopping.lock().await);
    }

    /// Whether "stop" was pressed since the last call.
    pub fn take_stop(&self) -> bool {
        self.stop.swap(false, Ordering::SeqCst)
    }

    /// Whether "stop" was pressed (kept for [`take_stop`](Self::take_stop)).
    pub fn stop_noted(&self) -> bool {
        self.stop.load(Ordering::SeqCst)
    }

    /// Current bookkeeping for `status` (what the server reports now).
    pub fn info(&self, status: TxStatus) -> TxInfo {
        let t = self.tx.lock().unwrap_or_else(|e| e.into_inner()).clone();
        TxInfo {
            status,
            statements: if status == TxStatus::Idle {
                0
            } else {
                t.statements
            },
            started_at: if status == TxStatus::Idle {
                None
            } else {
                t.started_at
            },
            lost: false,
        }
    }

    /// Follows the server's status after a request that started at `started_at`; `counted`
    /// = a statement that ran inside the transaction succeeded.
    pub fn track(&self, status: TxStatus, started_at: i64, counted: bool) -> TxInfo {
        self.track_many(status, started_at, u32::from(counted))
    }

    /// [`track`](Self::track) for a request that ran `statements` statements.
    pub fn track_many(&self, status: TxStatus, started_at: i64, statements: u32) -> TxInfo {
        {
            let mut t = self.tx.lock().unwrap_or_else(|e| e.into_inner());
            if status == TxStatus::Idle {
                *t = TxTrack::default();
            } else {
                t.started_at.get_or_insert(started_at);
                t.statements += statements;
            }
        }
        self.info(status)
    }

    /// A backup made before a change inside the open transaction.
    pub fn add_backup(&self, id: String) {
        self.tx.lock().unwrap_or_else(|e| e.into_inner()).backups.push(id);
    }

    /// The backups made inside the transaction, which is ending now.
    pub fn take_backups(&self) -> Vec<String> {
        std::mem::take(&mut self.tx.lock().unwrap_or_else(|e| e.into_inner()).backups)
    }

    /// The connection is gone: reports what was lost and resets.
    pub fn lose(&self, was: TxStatus) -> TxInfo {
        let mut t = self.tx.lock().unwrap_or_else(|e| e.into_inner());
        let out = TxInfo {
            status: TxStatus::Idle,
            statements: t.statements,
            started_at: t.started_at,
            lost: was != TxStatus::Idle,
        };
        *t = TxTrack::default();
        out
    }
}

pub struct AppState {
    pub store: ConfigStore,
    pub secrets: Secrets,
    pub history: History,
    /// User variables used where a password goes this run, on any connection and in the open
    /// tabs (1.17.0, [`crate::store::uservar::Linked`]): the query history's here, the agent
    /// log's and Q&A's added at start.
    pub linked: Arc<crate::store::uservar::Linked>,
    pub favorites: Favorites,
    pub settings: Settings,
    /// Saved structure snapshots (`schema_snapshots/` next to the settings).
    pub snapshots: crate::store::schema_snapshots::SnapshotStore,
    /// Safety net (1.12.0): backups before changes, snapshots, restore (`backups/` next to the
    /// settings).
    pub backups: Arc<crate::backup::Backups>,
    /// Windows: whether the app may reach databases by itself (the data folder was open to other
    /// accounts).
    pub folder: Arc<crate::folder_guard::FolderGuard>,
    /// Passwords typed for profiles that do not save them. Memory only, never on disk.
    typed_passwords: std::sync::Mutex<HashMap<String, String>>,
    meta: Mutex<HashMap<MetaKey, AnyConnection>>,
    sessions: Mutex<HashMap<String, Session>>,
    /// Counts the page's loads: sessions belong to the one that opened them.
    page: AtomicU64,
    /// One SSH tunnel per connection, shared by its metadata connection and tabs.
    pub tunnels: TunnelManager,
    /// Table edits not saved yet, over all tabs (reported by the UI): quitting asks first.
    unsaved_edits: AtomicU32,
    /// Table structures read for query-result editing, per connection, with when they were read.
    table_metas: std::sync::Mutex<
        HashMap<(String, crate::drivers::TableRef), (std::time::Instant, crate::edit::TableMeta)>,
    >,
}

/// How long a cached table structure is trusted (saving always reads it again).
const TABLE_META_TTL: std::time::Duration = std::time::Duration::from_secs(300);

impl AppState {
    pub fn new(
        store: ConfigStore,
        secrets: Secrets,
        ssh: Arc<SshEnv>,
        history: History,
        favorites: Favorites,
        settings: Settings,
    ) -> Self {
        let backups = Arc::new(crate::backup::Backups::new(&settings.dir(), secrets.clone()));
        // The backup limits: settings.json lost them (1.11.0 saved it) → the copy in
        // policy.json; otherwise the copy follows settings.json.
        let mut s = settings.get();
        match backups.policy.limits() {
            Some(l) if s.backup == crate::store::settings::BackupSettings::default() && l != s.backup => {
                s.backup = l;
                if let Err(e) = settings.set(s) {
                    eprintln!("db-client: backup limits: {e}");
                }
            }
            l if l != Some(s.backup) => {
                let _ = backups.policy.set_limits(s.backup);
            }
            _ => {}
        }
        if backups.policy.first_run() {
            // First run of 1.12.0: the connections already there keep snapshots off.
            if let Err(e) = backups.policy.adopt(store.ids_now()) {
                eprintln!("db-client: backup settings: {}", e.message);
            }
        }
        let linked = Arc::new(crate::store::uservar::Linked::default());
        linked.add(history.used());
        Self {
            store,
            secrets,
            history,
            linked,
            favorites,
            snapshots: crate::store::schema_snapshots::SnapshotStore::new(
                settings.dir().join("schema_snapshots"),
            ),
            backups,
            folder: Arc::default(),
            settings,
            tunnels: TunnelManager::new(ssh),
            typed_passwords: std::sync::Mutex::new(HashMap::new()),
            meta: Mutex::new(HashMap::new()),
            sessions: Mutex::new(HashMap::new()),
            page: AtomicU64::new(0),
            unsaved_edits: AtomicU32::new(0),
            table_metas: std::sync::Mutex::new(HashMap::new()),
        }
    }

    pub fn cached_table_meta(
        &self,
        conn_id: &str,
        table: &crate::drivers::TableRef,
    ) -> Option<crate::edit::TableMeta> {
        let map = self.table_metas.lock().unwrap_or_else(|e| e.into_inner());
        map.get(&(conn_id.to_string(), table.clone()))
            .filter(|(at, _)| at.elapsed() < TABLE_META_TTL)
            .map(|(_, m)| m.clone())
    }

    pub fn cache_table_meta(
        &self,
        conn_id: &str,
        table: crate::drivers::TableRef,
        meta: crate::edit::TableMeta,
    ) {
        let mut map = self.table_metas.lock().unwrap_or_else(|e| e.into_inner());
        map.insert(
            (conn_id.to_string(), table),
            (std::time::Instant::now(), meta),
        );
    }

    /// Drops `conn_id`'s cached table structures (structure changed, refresh, disconnect).
    pub fn forget_table_metas(&self, conn_id: &str) {
        let mut map = self.table_metas.lock().unwrap_or_else(|e| e.into_inner());
        map.retain(|(c, _), _| c != conn_id);
    }

    pub fn set_unsaved_edits(&self, count: u32) {
        self.unsaved_edits.store(count, Ordering::SeqCst);
    }

    pub fn unsaved_edits(&self) -> u32 {
        self.unsaved_edits.load(Ordering::SeqCst)
    }

    fn typed(&self) -> std::sync::MutexGuard<'_, HashMap<String, String>> {
        self.typed_passwords.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub async fn remember_password(&self, conn_id: &str, password: String) {
        self.typed().insert(conn_id.to_owned(), password);
    }

    /// The connections whose password was typed in this run and is still remembered.
    pub fn typed_for(&self) -> Vec<String> {
        self.typed().keys().cloned().collect()
    }

    pub fn forget_password(&self, conn_id: &str) {
        self.typed().remove(conn_id);
    }

    /// The saved settings of a connection and the passwords that belong to them, read together
    /// ([`ConfigStore::reading`]): whatever connects to a saved connection starts here, so a
    /// password never goes to the host it was not saved for.
    pub async fn saved(&self, conn_id: &str) -> DbResult<SavedPair> {
        self.saved_with(conn_id, true).await
    }

    /// [`Self::saved`]; `typed`: see [`Self::password_with`].
    pub async fn saved_with(&self, conn_id: &str, typed: bool) -> DbResult<SavedPair> {
        let _pair = self.store.reading().await;
        let cfg = self.store.get(conn_id).await?;
        // A save that failed halfway: also when a password was typed for this run.
        self.secrets.check_sure(&slot::wanted(&cfg))?;
        let creds = self.credentials_with(&cfg, typed, &[]).await?;
        Ok((cfg, creds))
    }

    /// Password for a saved profile: typed this session > keychain > none.
    pub async fn password_for(&self, cfg: &ConnectionConfig) -> DbResult<Option<String>> {
        self.password_with(cfg, true).await
    }

    /// `typed`: a password typed in this run of the app counts too (scheduled tasks use only
    /// the saved one).
    async fn password_with(&self, cfg: &ConnectionConfig, typed: bool) -> DbResult<Option<String>> {
        if cfg.kind == DbKind::Sqlite {
            return Ok(None);
        }
        if typed {
            if let Some(p) = self.typed().get(&cfg.id) {
                return Ok(Some(p.clone()));
            }
        }
        if cfg.save_password {
            let secrets = self.secrets.clone();
            let id = cfg.id.clone();
            return crate::i18n::spawn_blocking(move || secrets.get_password(&id)).await?;
        }
        Ok(None)
    }

    /// Database password plus the stored SSH and TLS secrets of a saved profile. The SSH and
    /// TLS ones are read only when the profile uses them. For settings that are not the saved
    /// ones on purpose (testing unsaved changes); to connect to a saved connection use
    /// [`Self::saved`]. `given`: entries the caller has itself (just typed), not read.
    pub async fn credentials(&self, cfg: &ConnectionConfig, given: &[String]) -> DbResult<Credentials> {
        self.credentials_with(cfg, true, given).await
    }

    async fn credentials_with(&self, cfg: &ConnectionConfig, typed: bool, given: &[String]) -> DbResult<Credentials> {
        let mut creds = Credentials {
            password: if given.contains(&cfg.id) { None } else { self.password_with(cfg, typed).await? },
            ..Default::default()
        };
        let jumps = cfg.ssh_tunnel().map(|s| s.jumps.len());
        let tls_key = cfg
            .tls
            .as_ref()
            .is_some_and(|t| t.cert_file.is_some() || t.key_file.is_some());
        let sentinel = slot::uses_sentinel(cfg);
        if jumps.is_none() && !tls_key && !sentinel {
            return Ok(creds);
        }
        let secrets = self.secrets.clone();
        let id = cfg.id.clone();
        let given = given.to_vec();
        let (ssh, jump_secrets, tls, sentinel) =
            crate::i18n::spawn_blocking(move || -> DbResult<_> {
                let read = |slot: String| if given.contains(&slot) { Ok(None) } else { secrets.get_password(&slot) };
                let mut ssh = None;
                let mut list = Vec::new();
                if let Some(n) = jumps {
                    ssh = read(slot::ssh(&id))?;
                    for i in 0..n {
                        list.push(read(slot::jump(&id, i))?);
                    }
                }
                let tls = if tls_key {
                    read(slot::tls(&id))?
                } else {
                    None
                };
                let sentinel = if sentinel {
                    read(slot::sentinel(&id))?
                } else {
                    None
                };
                Ok((ssh, list, tls, sentinel))
            })
            .await??;
        creds.ssh = ssh;
        creds.jumps = jump_secrets;
        creds.tls_passphrase = tls;
        creds.sentinel_password = sentinel;
        Ok(creds)
    }

    async fn open(
        &self,
        (cfg, creds): &SavedPair,
        database: Option<&str>,
        found_rows: bool,
    ) -> DbResult<AnyConnection> {
        connect::open_with(cfg, database, creds, &self.tunnels, found_rows).await
    }

    /// Opens a connection with the pair just read; `None`: it was changed meanwhile and this one
    /// is closed again.
    ///
    /// A slow server may answer only after a save has closed the old connections: what is then
    /// done on the late one would reach the server of before. So whoever opens one asks
    /// [`Self::outdated`] before using it (under the lock [`Self::disconnect`] takes, when it is
    /// kept for later: then it is either closed there or not kept), and tries once more.
    async fn open_current(
        &self,
        saved: &SavedPair,
        database: Option<&str>,
        found_rows: bool,
    ) -> DbResult<Option<AnyConnection>> {
        let opened = self.open(saved, database, found_rows).await;
        if self.outdated(&saved.0).await {
            self.close_late(&saved.0, opened.ok()).await;
            return Ok(None);
        }
        opened.map(Some)
    }

    fn just_changed() -> DbError {
        DbError::config(trs!(STATE_CONNECTION_JUST_CHANGED)).with_code("CONNECTION_CHANGED")
    }

    /// Whether the saved connection leads elsewhere than `cfg`, read before, or is gone.
    pub async fn outdated(&self, cfg: &ConnectionConfig) -> bool {
        !self.store.get(&cfg.id).await.is_ok_and(|now| now.same_connection(cfg))
    }

    /// The saved settings as they are now, if they still lead where `then` did; else
    /// `CONNECTION_CHANGED`. For what is done in two steps (a comparison or a preview, then the
    /// write): the first step keeps the settings it read, the second starts here, and judges
    /// name and environment from what it gets back.
    pub async fn still(&self, then: &ConnectionConfig) -> DbResult<ConnectionConfig> {
        self.store.get(&then.id).await.ok().filter(|now| now.same_connection(then)).ok_or_else(Self::just_changed)
    }

    /// [`Self::still`], with the passwords: the one reading the second step goes by.
    pub async fn saved_like(&self, then: &ConnectionConfig) -> DbResult<SavedPair> {
        self.still(then).await?;
        let pair = self.saved(&then.id).await?;
        if pair.0.same_connection(then) { Ok(pair) } else { Err(Self::just_changed()) }
    }

    /// Closes a connection made with settings of before, and the tunnel it came through unless
    /// the new settings go the same way.
    pub async fn close_late(&self, cfg: &ConnectionConfig, conn: Option<AnyConnection>) {
        if let Some(c) = conn {
            let _ = c.base().close().await;
        }
        if cfg.ssh_tunnel().is_none() {
            return;
        }
        let way = |c: &ConnectionConfig| c.ssh_tunnel().and_then(|_| connect::route(c).ok());
        let now = self.store.get(&cfg.id).await.ok();
        if let Some(old) = way(cfg).filter(|old| now.as_ref().and_then(way).as_ref() != Some(old)) {
            self.tunnels.stop_route(&cfg.id, &old).await;
        }
    }

    fn meta_key(cfg: &ConnectionConfig, conn_id: &str, database: Option<&str>) -> MetaKey {
        let database = if cfg.kind.connection_per_database() {
            database
                .filter(|d| !d.is_empty())
                .map(str::to_owned)
                .or_else(|| cfg.database.clone().filter(|d| !d.is_empty()))
                .unwrap_or_default()
        } else {
            String::new()
        };
        MetaKey {
            conn_id: conn_id.to_owned(),
            database,
        }
    }

    /// Whether a metadata connection for this connection/database is already open.
    pub async fn has_meta(&self, conn_id: &str, database: Option<&str>) -> bool {
        let Ok(cfg) = self.store.get(conn_id).await else {
            return false;
        };
        let key = Self::meta_key(&cfg, conn_id, database);
        self.meta.lock().await.contains_key(&key)
    }

    /// Metadata connection for `conn_id` (and `database` where that matters), opened lazily.
    pub async fn meta(&self, conn_id: &str, database: Option<&str>) -> DbResult<AnyConnection> {
        let cfg = self.store.get(conn_id).await?;
        let key = Self::meta_key(&cfg, conn_id, database);
        if let Some(c) = self.meta.lock().await.get(&key) {
            return Ok(c.clone());
        }
        for _ in 0..2 {
            let saved = self.saved(conn_id).await?;
            let key = Self::meta_key(&saved.0, conn_id, database);
            let db = (!key.database.is_empty()).then_some(key.database.as_str());
            let Some(conn) = self.open_current(&saved, db, false).await? else { continue };
            let mut map = self.meta.lock().await;
            if self.outdated(&saved.0).await {
                drop(map);
                self.close_late(&saved.0, Some(conn)).await;
                continue;
            }
            // Lost a race with a concurrent request: keep the first, close ours.
            if let Some(existing) = map.get(&key).cloned() {
                drop(map);
                let _ = conn.base().close().await;
                return Ok(existing);
            }
            map.insert(key, conn.clone());
            return Ok(conn);
        }
        Err(Self::just_changed())
    }

    /// Drops metadata connections after a connection-level failure so the next call
    /// reconnects instead of failing forever.
    pub async fn note_error(&self, conn_id: &str, err: &DbError) {
        if err.kind == ErrorKind::Connection {
            let dropped: Vec<AnyConnection> = {
                let mut map = self.meta.lock().await;
                let keys: Vec<MetaKey> = map
                    .keys()
                    .filter(|k| k.conn_id == conn_id)
                    .cloned()
                    .collect();
                keys.into_iter().filter_map(|k| map.remove(&k)).collect()
            };
            for c in dropped {
                let _ = c.base().close().await;
            }
        }
    }

    /// Opens a connection for a background job (export, import, dump, SQL file): not a
    /// session, closed by the job.
    pub async fn open_dedicated(
        &self,
        conn_id: &str,
        database: Option<&str>,
    ) -> DbResult<AnyConnection> {
        for _ in 0..2 {
            let saved = self.saved(conn_id).await?;
            if let Some(conn) = self.open_current(&saved, database.filter(|d| !d.is_empty()), false).await? {
                return Ok(conn);
            }
        }
        Err(Self::just_changed())
    }

    /// [`Self::open_dedicated`] with a pair read before ([`Self::saved`]), from which the caller
    /// also decides what it may do there: an error (`CONNECTION_CHANGED`) when the saved
    /// connection leads elsewhere by now.
    pub async fn open_saved(&self, pair: &SavedPair, database: Option<&str>) -> DbResult<AnyConnection> {
        self.open_current(pair, database.filter(|d| !d.is_empty()), false).await?.ok_or_else(Self::just_changed)
    }

    /// Opens a connection with a pair read before ([`Self::saved_with`]): a scheduled task or a
    /// snapshot, whose other decisions were made from the same settings. Also returns the
    /// secrets, so error messages can be scrubbed of them.
    pub async fn open_pair(
        &self,
        pair: &SavedPair,
        database: Option<&str>,
    ) -> DbResult<(AnyConnection, Vec<String>)> {
        let creds = &pair.1;
        let secrets: Vec<String> = [
            &creds.password,
            &creds.ssh,
            &creds.tls_passphrase,
            &creds.sentinel_password,
        ]
        .into_iter()
        .flatten()
        .chain(creds.jumps.iter().flatten())
        .filter(|s| !s.is_empty())
        .cloned()
        .collect();
        let conn = self.open(pair, database.filter(|d| !d.is_empty()), false).await?;
        Ok((conn, secrets))
    }

    /// Opens a tab's own connection. `database`: PostgreSQL connects to it, MySQL uses it
    /// as the default database (unqualified names in the tab's SQL); SQLite ignores it.
    pub async fn open_session(&self, conn_id: &str, database: Option<&str>) -> DbResult<String> {
        self.open_session_with(conn_id, database, false).await
    }

    /// [`open_session`](Self::open_session); `edit`: the session of a table tab that edits
    /// rows (MySQL then reports matched rows, see `ConnectParams::found_rows`).
    pub async fn open_session_with(
        &self,
        conn_id: &str,
        database: Option<&str>,
        edit: bool,
    ) -> DbResult<String> {
        self.open_session_at(conn_id, database, edit, None).await
    }

    /// [`open_session_with`](Self::open_session_with) for a tab whose content was read at `from`:
    /// no session elsewhere.
    pub async fn open_session_at(
        &self,
        conn_id: &str,
        database: Option<&str>,
        edit: bool,
        from: Option<&crate::place::Seen>,
    ) -> DbResult<String> {
        let db = database.filter(|d| !d.is_empty());
        let page = self.page.load(Ordering::SeqCst);
        for _ in 0..2 {
            let saved = self.saved_at(conn_id, from).await?;
            let Some(conn) = self.open_current(&saved, db, edit).await? else { continue };
            let cfg = &saved.0;
            let id = uuid::Uuid::new_v4().to_string();
            let info = Arc::new(SessionInfo {
                cfg: cfg.clone(),
                conn_id: conn_id.to_owned(),
                conn_name: cfg.name.clone(),
                kind: cfg.kind,
                database: db
                    .map(str::to_owned)
                    .or_else(|| cfg.database.clone().filter(|d| !d.is_empty())),
                tx: Default::default(),
                stop: Default::default(),
                stopping: Default::default(),
                turn: Default::default(),
                stops: Default::default(),
            });
            let mut sessions = self.sessions.lock().await;
            if self.outdated(cfg).await {
                drop(sessions);
                self.close_late(cfg, Some(conn)).await;
                continue;
            }
            if self.page.load(Ordering::SeqCst) != page {
                // The page that asked is gone.
                drop(sessions);
                self.close_late(cfg, Some(conn)).await;
                return Err(DbError::config(trs!(STATE_SESSION_CLOSED)));
            }
            sessions.insert(id.clone(), Session { page, conn_id: conn_id.to_owned(), conn, info });
            return Ok(id);
        }
        Err(Self::just_changed())
    }

    pub async fn session(&self, session_id: &str) -> DbResult<AnyConnection> {
        Ok(self.session_entry(session_id).await?.0)
    }

    /// The session's connection and what it is.
    pub async fn session_entry(
        &self,
        session_id: &str,
    ) -> DbResult<(AnyConnection, Arc<SessionInfo>)> {
        self.sessions
            .lock()
            .await
            .get(session_id)
            .map(|s| (s.conn.clone(), s.info.clone()))
            .ok_or_else(|| {
                let mut e = DbError::config(trs!(STATE_SESSION_CLOSED));
                e.code = Some("SESSION_NOT_FOUND".into());
                e
            })
    }

    /// Sessions with an open transaction (as the servers last reported). Never waits: when
    /// the session table is busy it answers "unknown" (`None`).
    pub fn open_transactions(&self) -> Option<usize> {
        let sessions = self.sessions.try_lock().ok()?;
        Some(
            sessions
                .values()
                .filter(|s| {
                    s.conn
                        .relational()
                        .is_ok_and(|c| c.tx_status() != TxStatus::Idle)
                })
                .count(),
        )
    }

    pub async fn close_session(&self, session_id: &str) -> DbResult<()> {
        let session = self.sessions.lock().await.remove(session_id);
        if let Some(s) = session {
            // An open transaction goes with the connection (the server rolls it back).
            crate::commands::backup::tx_ended(self, &s.info, true);
            s.conn.base().close().await?;
        }
        Ok(())
    }

    /// The page was loaded (again: it crashed, or was reloaded). Nobody knows the sessions of the
    /// one before any more: what runs in them is stopped, then they are closed and the server
    /// rolls back. Returns how many had uncommitted changes. Jobs of their own (exports, backups,
    /// scheduled tasks) use no sessions and go on.
    pub async fn page_started(&self) -> usize {
        const LONGEST: std::time::Duration = std::time::Duration::from_secs(5);
        let page = self.page.fetch_add(1, Ordering::SeqCst) + 1;
        self.set_unsaved_edits(0);
        let old: Vec<Session> = {
            let mut map = self.sessions.lock().await;
            let ids: Vec<String> = map.iter().filter(|(_, s)| s.page != page).map(|(id, _)| id.clone()).collect();
            ids.into_iter().filter_map(|id| map.remove(&id)).collect()
        };
        let each = old.into_iter().map(|s| async move {
            let in_tx = || s.conn.relational().is_ok_and(|c| c.tx_status() != TxStatus::Idle);
            let before = in_tx();
            s.info.note_stop();
            let _ = tokio::time::timeout(LONGEST, s.conn.cancel()).await;
            let open = before || in_tx();
            crate::commands::backup::tx_ended(self, &s.info, true);
            let _ = tokio::time::timeout(LONGEST, s.conn.base().close()).await;
            open
        });
        futures_util::future::join_all(each).await.into_iter().filter(|open| *open).count()
    }

    /// The app's own connections to `conn_id`'s server, by their server id (metadata
    /// connections and tab sessions), for the server status page.
    pub async fn own_connections(&self, conn_id: &str) -> Vec<(u64, crate::server_status::Own)> {
        use crate::server_status::{Own, OwnRole};
        let mut out = Vec::new();
        for (k, c) in self.meta.lock().await.iter() {
            if k.conn_id == conn_id {
                if let Some(id) = c.base().server_id() {
                    out.push((
                        id,
                        Own {
                            role: OwnRole::Meta,
                            session_id: None,
                        },
                    ));
                }
            }
        }
        for (sid, s) in self.sessions.lock().await.iter() {
            if s.conn_id == conn_id {
                if let Some(id) = s.conn.base().server_id() {
                    out.push((
                        id,
                        Own {
                            role: OwnRole::Session,
                            session_id: Some(sid.clone()),
                        },
                    ));
                }
            }
        }
        out
    }

    /// Closes every metadata connection and session of `conn_id`.
    pub async fn disconnect(&self, conn_id: &str) {
        self.backups.drift_running.stop(conn_id);
        self.forget_table_metas(conn_id);
        let metas: Vec<AnyConnection> = {
            let mut map = self.meta.lock().await;
            let keys: Vec<MetaKey> = map
                .keys()
                .filter(|k| k.conn_id == conn_id)
                .cloned()
                .collect();
            keys.into_iter().filter_map(|k| map.remove(&k)).collect()
        };
        let sessions: Vec<AnyConnection> = {
            let mut map = self.sessions.lock().await;
            let ids: Vec<String> = map
                .iter()
                .filter(|(_, s)| s.conn_id == conn_id)
                .map(|(id, _)| id.clone())
                .collect();
            ids.into_iter()
                .filter_map(|id| map.remove(&id))
                .map(|s| {
                    crate::commands::backup::tx_ended(self, &s.info, true);
                    s.conn
                })
                .collect()
        };
        for c in metas.into_iter().chain(sessions) {
            let _ = c.base().close().await;
        }
        self.tunnels.stop(conn_id).await;
    }
}
