//! The agents' own connections, separate from the tabs and the sidebar's: one per connection,
//! database and mode (reading / approved writes), opened on first use and kept until the
//! connection changes, the owner pauses agents or the service stops.
//!
//! Reading connections are read-only at the database: PostgreSQL sessions default to
//! `READ ONLY` transactions and every query runs in `BEGIN READ ONLY … ROLLBACK`; MySQL
//! sessions are `TRANSACTION READ ONLY` and every query runs in `START TRANSACTION READ ONLY …
//! ROLLBACK`; SQLite files are opened read-only with an authorizer. They log in with the
//! agent's own account when the connection has one. Approved writes use the connection's own
//! account on a separate connection.

use std::collections::HashMap;
use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{watch, Mutex};

use super::access::{account_slot, ConnAccess};
use super::flavor::Flavor;
use crate::connect;
use crate::drivers::sqlite::{AgentGuard, SqliteConnection};
use crate::drivers::{AnyConnection, DbKind};
use crate::error::{DbError, DbResult, ErrorKind};
use crate::state::AppState;
use crate::store::config::ConnectionConfig;

/// One agent connection; calls on it take `gate` so statements never interleave.
pub struct Slot {
    pub conn: AnyConnection,
    /// The saved settings it was opened with. What a call may do was judged from the settings it
    /// read, so it only uses a connection opened with the same ones (say the old settings were
    /// production and needed an approval).
    cfg: ConnectionConfig,
    pub kind: DbKind,
    pub gate: Arc<Mutex<()>>,
    busy: AtomicBool,
    /// Taken out of use ([`Slot::stopped`]).
    stop: watch::Sender<bool>,
    write: bool,
    /// PostgreSQL: run after every statement's ROLLBACK to undo what a transaction does not
    /// (session advisory locks taken by a function, settings), then set the session up again.
    /// Never set behind a transaction pool.
    pub reset: Option<String>,
    /// PostgreSQL behind a pooler in transaction mode: no session state.
    pub pooled: bool,
    /// The server is MariaDB (by its handshake; a reading slot's server said so itself too, see
    /// [`finish`]): its time limit, checks and plans differ from MySQL's.
    pub mariadb: bool,
    /// Logged in as the agent's account: the marks (as JSON) it was last checked against
    /// ([`super::account::check_session`]) and when; checked again when they change, and
    /// after [`CHECK_AGAIN`] (grants changed on the server meanwhile).
    checked: std::sync::Mutex<Option<(String, std::time::Instant)>>,
}

/// How long a reading slot of the agent's account goes before what the server gives the
/// account is checked again (see [`Conns::check`]).
const CHECK_AGAIN: Duration = Duration::from_secs(600);

fn pooled(conn: &AnyConnection) -> bool {
    conn.relational().is_ok_and(|r| r.transaction_pooled())
}

/// What every PostgreSQL read sets right after `BEGIN READ ONLY`, for that transaction only:
/// the same limits the session setup gives a direct connection, safe behind a pool too.
pub fn pg_read_locals(timeout: Duration) -> [String; 3] {
    [
        format!("SET LOCAL statement_timeout = {}", timeout.as_millis()),
        "SET LOCAL lock_timeout = 5000".to_owned(),
        "SET LOCAL idle_in_transaction_session_timeout = 60000".to_owned(),
    ]
}

impl Slot {
    /// Marks the slot busy while a statement runs (so pausing knows what to cancel).
    pub fn running(&self) -> Busy<'_> {
        self.busy.store(true, Ordering::SeqCst);
        Busy(&self.busy)
    }

    /// Taken out of use: agents paused, the master switch off, the level lowered, the connection
    /// changed or lost. Nothing more starts on it.
    pub fn stopped(&self) -> bool {
        *self.stop.borrow()
    }

    fn stop(&self) {
        // First, so that a driver still on its way to the statement (is the server there? once
        // more without a comment?) finds it.
        self.conn.base().halt();
        self.stop.send_replace(true);
    }

    /// Does `work` (one statement on this slot), unless the slot is stopped. Stopped meanwhile:
    /// cancelled, again and again until it ends, because a driver may have nothing to cancel yet
    /// in the moment a statement starts. Less and less often: what is cancelled may take long to
    /// undo, and on MySQL every cancel is a new connection. `None`: stopped before it began,
    /// nothing was sent.
    ///
    /// Looking at the flag and starting are one step, so there is no moment in between at which
    /// a stop would be missed (1.18.0).
    pub async fn stoppable<T>(&self, work: impl Future<Output = T>) -> Option<T> {
        let mut stop = self.stop.subscribe();
        if *stop.borrow_and_update() {
            return None;
        }
        tokio::pin!(work);
        tokio::select! {
            biased;
            r = &mut work => return Some(r),
            _ = stop.wait_for(|s| *s) => {}
        }
        Some(self.cancelling(work).await)
    }

    /// `work` to its end, cancelled again and again meanwhile.
    async fn cancelling<T>(&self, work: impl Future<Output = T>) -> T {
        let mut again = Duration::from_millis(50);
        tokio::pin!(work);
        loop {
            let cancel = async {
                let _ = self.conn.cancel().await;
                tokio::time::sleep(again).await;
            };
            tokio::select! {
                biased;
                r = &mut work => return r,
                _ = cancel => again = (again * 2).min(Duration::from_secs(1)),
            }
        }
    }
}

pub struct Busy<'a>(&'a AtomicBool);

impl Drop for Busy<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct Key {
    conn_id: String,
    database: String,
    write: bool,
    /// SQLite: the sensitive columns and blocked tables the connection was opened with (its
    /// authorizer hides them), so a change opens a new one.
    hidden: AgentGuard,
}

#[derive(Default)]
pub struct Conns {
    map: Mutex<HashMap<Key, Arc<Slot>>>,
}

/// `cfg` logging in as `user` (the agent's account): the user field, and for MongoDB a user
/// in the connection string.
pub fn with_user(cfg: &ConnectionConfig, user: &str) -> ConnectionConfig {
    let mut c = cfg.clone();
    c.user = Some(user.to_owned());
    if let Some(uri) = &cfg.uri {
        if let Some(rest) = uri
            .strip_prefix("mongodb://")
            .map(|r| ("mongodb://", r))
            .or_else(|| {
                uri.strip_prefix("mongodb+srv://")
                    .map(|r| ("mongodb+srv://", r))
            })
        {
            let (scheme, rest) = rest;
            let host_part = match rest.find('@') {
                Some(at) if rest[..at].find('/').is_none() => &rest[at + 1..],
                _ => rest,
            };
            let enc: String = user
                .bytes()
                .map(|b| {
                    if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
                        (b as char).to_string()
                    } else {
                        format!("%{b:02X}")
                    }
                })
                .collect();
            c.uri = Some(format!("{scheme}{enc}@{host_part}"));
        }
    }
    c
}

impl Conns {
    /// The connection for `conn_id` / `database` (`write`: for approved writes). `cfg`: the
    /// saved settings this call was judged by; when the connection was changed since, an error
    /// (`CONNECTION_CHANGED`), and trying again judges anew.
    pub async fn get(
        &self,
        state: &AppState,
        cfg: &ConnectionConfig,
        access: &ConnAccess,
        database: Option<&str>,
        write: bool,
        timeout: Duration,
    ) -> DbResult<Arc<Slot>> {
        let key = Key {
            conn_id: cfg.id.clone(),
            database: if matches!(cfg.kind, DbKind::Postgres | DbKind::Mysql) {
                database.unwrap_or_default().to_owned()
            } else {
                String::new()
            },
            write,
            hidden: if cfg.kind == DbKind::Sqlite && !write {
                sqlite_guard(access)
            } else {
                AgentGuard::default()
            },
        };
        // One opened with other settings stays until the new one is open: the settings that are
        // out of date may be this call's, and then `open` refuses.
        let found = self.map.lock().await.get(&key).filter(|s| s.cfg == *cfg && !s.stopped()).cloned();
        if let Some(s) = found {
            self.check(&key, &s, cfg, access, database).await?;
            return Ok(s);
        }
        let opened = open(state, cfg, access, database, write, timeout).await;
        if state.outdated(cfg).await {
            // Judged and connected before a save, through only now (see `AppState::open_current`).
            state.close_late(cfg, opened.ok()).await;
            return Err(just_changed());
        }
        let conn = opened?;
        // Behind a transaction pool nothing session-level is sent: no SET, RESET or advisory
        // unlock outside a transaction — each lands on whichever backend is free and stays
        // there for other clients. Reads get their settings with SET LOCAL
        // after BEGIN READ ONLY instead (sqltools::read_statement).
        let pooled = pooled(&conn);
        let reset = (cfg.kind == DbKind::Postgres && !pooled).then(|| {
            let mut v = vec![
                "SELECT pg_advisory_unlock_all()".to_owned(),
                "RESET ALL".to_owned(),
            ];
            if !write {
                v.extend(setup(cfg.kind, timeout));
            }
            v.join("; ")
        });
        let mariadb = cfg.kind == DbKind::Mysql && mariadb(&conn).await;
        let slot = Arc::new(Slot {
            conn,
            cfg: cfg.clone(),
            kind: cfg.kind,
            gate: Arc::default(),
            busy: AtomicBool::new(false),
            stop: watch::Sender::new(false),
            write,
            reset,
            pooled,
            mariadb,
            checked: std::sync::Mutex::new(None),
        });
        let mut map = self.map.lock().await;
        if let Some(existing) = map.get(&key).filter(|s| s.cfg == *cfg && !s.stopped()).cloned() {
            drop(map);
            let _ = slot.conn.base().close().await;
            self.check(&key, &existing, cfg, access, database).await?;
            return Ok(existing);
        }
        let other = map.insert(key.clone(), slot.clone());
        drop(map);
        drop_slots(other);
        self.check(&key, &slot, cfg, access, database).await?;
        Ok(slot)
    }

    /// A reading slot logged in as the agent's account: what the server gives the account
    /// beyond its own grants (PUBLIC, roles…) is checked against the marks of this call, on
    /// its first use and whenever they have changed since. Refused, the slot is dropped: the
    /// next call logs in anew (roles and grants changed on the server count from a new session).
    async fn check(
        &self,
        key: &Key,
        slot: &Arc<Slot>,
        cfg: &ConnectionConfig,
        access: &ConnAccess,
        database: Option<&str>,
    ) -> DbResult<()> {
        let Some(user) = access.account.as_deref().filter(|_| !slot.write) else {
            return Ok(());
        };
        if !matches!(cfg.kind, DbKind::Postgres | DbKind::Mysql) {
            return Ok(());
        }
        let print = serde_json::to_string(&access.sensitive).unwrap_or_default();
        let done = |slot: &Slot| {
            slot.checked
                .lock()
                .map(|c| {
                    c.as_ref()
                        .is_some_and(|(p, at)| *p == print && at.elapsed() < CHECK_AGAIN)
                })
                .unwrap_or(false)
        };
        if done(slot) {
            return Ok(());
        }
        let _turn = slot.gate.lock().await;
        if done(slot) {
            return Ok(());
        }
        let db = database
            .filter(|d| !d.is_empty())
            .or(cfg.database.as_deref())
            .filter(|d| !d.is_empty());
        let checked = match slot.conn.relational() {
            Ok(rel) => {
                super::account::check_session(rel.as_ref(), cfg.kind, db, user, &access.sensitive)
                    .await
            }
            Err(_) => Ok(()),
        };
        match checked {
            Ok(()) => {
                if let Ok(mut c) = slot.checked.lock() {
                    *c = Some((print, std::time::Instant::now()));
                }
                Ok(())
            }
            Err(e) => {
                let mut map = self.map.lock().await;
                let gone = match map.get(key) {
                    Some(s) if Arc::ptr_eq(s, slot) => map.remove(key),
                    _ => None,
                };
                drop(map);
                drop_slots(gone);
                Err(e)
            }
        }
    }

    /// Drops the slots of a connection (changed, deleted, level lowered) or of every one.
    pub async fn forget(&self, conn_id: Option<&str>) {
        let dropped: Vec<Arc<Slot>> = {
            let mut map = self.map.lock().await;
            let keys: Vec<Key> = map
                .keys()
                .filter(|k| conn_id.is_none_or(|id| k.conn_id == id))
                .cloned()
                .collect();
            keys.into_iter().filter_map(|k| map.remove(&k)).collect()
        };
        drop_slots(dropped);
    }

    /// A connection-level failure: the slot is dropped so the next call reconnects.
    pub async fn note_error(&self, conn_id: &str, e: &DbError) {
        if e.kind == ErrorKind::Connection {
            self.forget(Some(conn_id)).await;
        }
    }

    /// Stops whatever is running (pause).
    pub async fn cancel_running(&self) {
        let slots: Vec<Arc<Slot>> = self.map.lock().await.values().cloned().collect();
        for s in slots {
            s.stop();
            crate::i18n::spawn(async move {
                let _ = s.conn.cancel().await;
            });
        }
    }

    pub async fn open_count(&self) -> usize {
        self.map.lock().await.len()
    }
}

pub(super) fn just_changed() -> DbError {
    DbError::config(tras!(AGENT_MCP_CONNECTION_JUST_CHANGED)).with_code("CONNECTION_CHANGED")
}

/// Takes a slot out of use at once whose transaction nobody ended: the call that began it was given
/// up in the middle. Used again, its next BEGIN would commit that transaction on MySQL, or go on in
/// it on PostgreSQL (1.18.0).
pub(super) fn abandon(slot: Arc<Slot>) {
    /// How long to wait for the rollback before closing anyway (which has it done by the server).
    const UNDONE: Duration = Duration::from_secs(30);
    slot.stop();
    if tokio::runtime::Handle::try_current().is_err() {
        // The app is ending, and its connections with it.
        return;
    }
    crate::i18n::spawn(async move {
        if let Ok(rel) = slot.conn.relational() {
            // Its turn comes after the statement that may still be running. That one is cancelled:
            // a server waiting for a lock doesn't notice that nobody is there any more.
            let _ = tokio::time::timeout(UNDONE, slot.cancelling(rel.execute("ROLLBACK", 0))).await;
        }
        let _ = slot.conn.base().close().await;
    });
}

fn drop_slots(slots: impl IntoIterator<Item = Arc<Slot>>) {
    /// How long closing waits for an approved write to roll back (or to finish its COMMIT).
    const ENDING: Duration = Duration::from_secs(5);
    for s in slots {
        s.stop();
        // Whether or not a call still holds it: a statement whose call was dropped (a
        // timeout, a client gone) may still be running on the server or a worker thread.
        // In the background: nobody waits for a slow server (the slot is already gone).
        crate::i18n::spawn(async move {
            let _ = s.conn.cancel().await;
            // A write is not cut off in the middle of its COMMIT or ROLLBACK: then nobody could
            // say whether it was done.
            let _ended = match s.write {
                true => tokio::time::timeout(ENDING, s.gate.lock()).await.ok(),
                false => None,
            };
            let _ = s.conn.base().close().await;
        });
    }
}

/// SQLite: what the agent connection's authorizer hides — the sensitive columns as
/// `(table, column)` (for a call: marked and derived), and the blocked tables.
pub fn sqlite_guard(access: &ConnAccess) -> AgentGuard {
    let mut hidden: Vec<(String, String)> = access
        .sensitive
        .iter()
        .filter(|s| !s.table.is_empty())
        .map(|s| (s.table.to_lowercase(), s.name.to_lowercase()))
        .collect();
    hidden.sort();
    hidden.dedup();
    let mut blocked: Vec<String> = access.blocked.iter().map(|t| t.to_lowercase()).collect();
    blocked.sort();
    blocked.dedup();
    AgentGuard { hidden, blocked }
}

/// A connection of the agent's account `user` (its stored password), for the owner's page: not
/// a slot, nothing set up on it. The caller closes it.
pub async fn open_as_account(
    state: &AppState,
    cfg: &ConnectionConfig,
    user: &str,
    database: Option<&str>,
) -> DbResult<AnyConnection> {
    let (_, mut creds) = state.saved(&cfg.id).await?;
    let secrets = state.secrets.clone();
    let slot = account_slot(&cfg.id);
    creds.password = crate::i18n::spawn_blocking(move || secrets.get_password(&slot)).await??;
    if creds.password.is_none() {
        return Err(DbError::config(trs!(AGENT_MCP_PASSWORD_AGENT_ACCOUNT_GONE)));
    }
    let db = database.filter(|d| !d.is_empty());
    connect::open_with(&with_user(cfg, user), db, &creds, &state.tunnels, false)
        .await
        .map_err(|e| account_login_said(cfg.kind, e, trs!(AGENT_ACCOUNT_LOGIN_REFUSED_HINT)))
}

/// The server refused the agent account's login (wrong password, the account renamed or
/// gone): PostgreSQL 28P01, MySQL 1045, MongoDB's and Redis's authentication failures. Its
/// password is the one set on the connection's AI Agent page, not the connection's own, so the
/// usual hint ("check the user name and password under General") points at the wrong place:
/// `hint` says where to look instead, for who reads it. The server's words stay as they were;
/// other errors (can't reach the server, a timeout) are as they were.
pub(crate) fn account_login_said(kind: DbKind, e: DbError, hint: &str) -> DbError {
    if account_login_refused(kind, &e) {
        e.with_hint(hint)
    } else {
        e
    }
}

pub(crate) fn account_login_refused(kind: DbKind, e: &DbError) -> bool {
    let code = e.code.as_deref().unwrap_or_default();
    match kind {
        DbKind::Postgres => code == "28P01",
        DbKind::Mysql => code.split(' ').next() == Some("1045"),
        DbKind::Mongodb => code == crate::drivers::mongodb::AUTH_FAILED_CODE,
        DbKind::Redis => code == "WRONGPASS",
        DbKind::Sqlite => false,
    }
}

async fn open(
    state: &AppState,
    cfg: &ConnectionConfig,
    access: &ConnAccess,
    database: Option<&str>,
    write: bool,
    timeout: Duration,
) -> DbResult<AnyConnection> {
    let (now, mut creds) = state.saved(&cfg.id).await?;
    if now != *cfg {
        return Err(just_changed());
    }
    if cfg.kind == DbKind::Sqlite {
        let path = cfg
            .file_path
            .clone()
            .filter(|p| !p.trim().is_empty())
            .ok_or_else(|| DbError::config(tras!(AGENT_MCP_SQLITE_CONNECTION_HAS_NO_DATABASE)))?;
        return if write {
            Ok(AnyConnection::Relational(Arc::new(
                SqliteConnection::open(path).await?,
            )))
        } else {
            Ok(AnyConnection::Relational(Arc::new(
                SqliteConnection::open_agent(path, timeout, sqlite_guard(access)).await?,
            )))
        };
    }
    let db = database.filter(|d| !d.is_empty());
    let conn = match access.account.as_deref().filter(|_| !write) {
        Some(user) => {
            let secrets = state.secrets.clone();
            let slot = account_slot(&cfg.id);
            let pw = crate::i18n::spawn_blocking(move || secrets.get_password(&slot)).await??;
            if pw.is_none() {
                return Err(
                    DbError::config(tras!(AGENT_MCP_PASSWORD_AGENT_ACCOUNT_GONE))
                        .with_hint(tras!(AGENT_MCP_ASK_OWNER_SET_UP_AGENT)),
                );
            }
            creds.password = pw;
            let c = with_user(cfg, user);
            connect::open_with(&c, db, &creds, &state.tunnels, false)
                .await
                .map_err(|e| account_login_said(cfg.kind, e, tras!(AGENT_MCP_ASK_OWNER_SET_UP_AGENT)))?
        }
        None => {
            if creds.password.is_none()
                && !matches!(cfg.kind, DbKind::Redis | DbKind::Mongodb)
                && cfg.user.is_some()
            {
                // Without a saved (or typed) password the server will refuse; say why.
                let r = connect::open_with(cfg, db, &creds, &state.tunnels, false).await;
                return match r {
                    Ok(c) => finish(c, cfg.kind, write, timeout).await,
                    Err(e) => Err(e.with_hint(tras!(AGENT_MCP_CONNECTION_HAS_NO_SAVED_PASSWORD))),
                };
            }
            connect::open_with(cfg, db, &creds, &state.tunnels, false).await?
        }
    };
    finish(conn, cfg.kind, write, timeout).await
}

/// Session settings of a reading connection.
fn setup(kind: DbKind, timeout: Duration) -> Vec<String> {
    let ms = timeout.as_millis();
    match kind {
        DbKind::Postgres => vec![
            "SET SESSION CHARACTERISTICS AS TRANSACTION READ ONLY".to_owned(),
            format!("SET statement_timeout = {ms}"),
            "SET lock_timeout = 5000".to_owned(),
            "SET idle_in_transaction_session_timeout = 60000".to_owned(),
        ],
        DbKind::Mysql => vec![
            "SET SESSION TRANSACTION READ ONLY".to_owned(),
            format!("SET SESSION max_execution_time = {ms}"),
        ],
        _ => Vec::new(),
    }
}

/// The code of the refusal of a reading connection to MariaDB: a version AI tools don't read
/// ([`mariadb_gate`]), and 问答 on any MariaDB (its plans read differently; a later version).
/// The write slot (a write the owner approved) still opens.
pub const MARIADB_NOT_READ: &str = "MARIADB_NOT_READ";

/// The code of the refusal of a reading connection to a server that speaks MySQL's protocol
/// but isn't recognised as MySQL ([`super::flavor`]): another product (TiDB, Vitess…), one
/// without InnoDB, or one where a read-only session didn't refuse a write. `detail`: the
/// product's name or the server's version. The write slot (a write the owner approved) still
/// opens, without a dry run.
pub const SERVER_NOT_READ: &str = "SERVER_NOT_READ";

/// The server is MariaDB, by the version its handshake gave (no statement is sent).
pub async fn mariadb(conn: &AnyConnection) -> bool {
    conn.base().server_version().await.is_ok_and(|v| v.starts_with("MariaDB"))
}

/// The oldest MariaDB AI tools read. 10.6 and before are out of maintenance, and on 10.6
/// column privileges don't hold for every way of reading a table.
pub const MARIADB_OLDEST: (u32, u32) = (10, 11);

/// The newest major version of MariaDB AI tools were tried on. A newer minor version of a major
/// up to this one is read; a newer major is refused until it has been tried.
pub const MARIADB_NEWEST_MAJOR: u32 = 13;

/// Major and minor version of a MariaDB, from the version the driver gives
/// (`MariaDB 10.11.6`).
pub fn mariadb_version(version: &str) -> Option<(u32, u32)> {
    let v = version.strip_prefix("MariaDB ")?;
    let mut n = v.split('.');
    let major = n.next()?.parse().ok()?;
    let minor = n.next()?.chars().take_while(char::is_ascii_digit).collect::<String>().parse().ok()?;
    Some((major, minor))
}

/// Whether AI tools read this MariaDB, by its version: 10.11 on, up to the newest major tried.
pub fn mariadb_gate(version: &str) -> Option<DbError> {
    match mariadb_version(version) {
        Some(v) if v < MARIADB_OLDEST => Some(
            DbError::unsupported(tra!(AGENT_MCP_MARIADB_TOO_OLD, version))
                .with_code(MARIADB_NOT_READ)
                .with_hint(tras!(AGENT_MCP_MARIADB_TOO_OLD_HINT)),
        ),
        Some((major, _)) if major > MARIADB_NEWEST_MAJOR => Some(
            DbError::unsupported(tra!(AGENT_MCP_MARIADB_NOT_TRIED, version))
                .with_code(MARIADB_NOT_READ)
                .with_hint(tras!(AGENT_MCP_MARIADB_NOT_TRIED_HINT)),
        ),
        Some(_) => None,
        None => Some(not_read(tra!(AGENT_MCP_SERVER_UNRECOGNISED, version), version.to_owned())),
    }
}

/// The `sql_mode` of a MariaDB reading connection, whatever the server's default: MariaDB's
/// own default. Without `ORACLE` (`s.nextval` moves a sequence, packages), `ANSI_QUOTES` and
/// `NO_BACKSLASH_ESCAPES`, the server reads quotes the way the checks do.
pub const MARIADB_SQL_MODE: &str = "STRICT_TRANS_TABLES,ERROR_FOR_DIVISION_BY_ZERO,NO_AUTO_CREATE_USER,NO_ENGINE_SUBSTITUTION";

/// Session settings of a reading connection to MariaDB: read-only, MariaDB's own time limit (in
/// seconds; `max_execution_time` is MySQL's), [`MARIADB_SQL_MODE`].
pub fn mariadb_setup(timeout: Duration) -> Vec<String> {
    vec![
        "SET SESSION TRANSACTION READ ONLY".to_owned(),
        crate::health::mysql_statement_limit(true, timeout),
        format!("SET SESSION sql_mode = '{MARIADB_SQL_MODE}'"),
    ]
}

/// Read back after [`mariadb_setup`]: every setting must have taken.
const MARIADB_SETUP_CHECK: &str = "SELECT CAST(@@session.tx_read_only AS CHAR), CAST(@@session.max_statement_time AS CHAR), @@session.sql_mode";

/// Whether [`MARIADB_SETUP_CHECK`]'s row says what [`mariadb_setup`] set.
pub fn mariadb_setup_held(row: &[Option<String>], timeout: Duration) -> bool {
    let get = |i: usize| row.get(i).cloned().flatten().unwrap_or_default();
    let secs = get(1).trim().parse::<f64>().ok();
    matches!(get(0).trim().to_ascii_uppercase().as_str(), "1" | "ON")
        && secs.is_some_and(|s| s > 0.0 && (s - timeout.as_secs_f64()).abs() < 0.001)
        && get(2).eq_ignore_ascii_case(MARIADB_SQL_MODE)
}

/// A connection just opened, made ready. A reading one to a server that speaks MySQL's protocol
/// must be MySQL, or MariaDB of a version AI tools read ([`mariadb_gate`]), by its handshake and
/// by its own variables alike ([`super::flavor`]); else it is refused. It then gets the session
/// settings of [`setup`] (MariaDB: [`mariadb_setup`], read back), and a read-only session must
/// really refuse a write.
async fn finish(
    conn: AnyConnection,
    kind: DbKind,
    write: bool,
    timeout: Duration,
) -> DbResult<AnyConnection> {
    if write || pooled(&conn) {
        return Ok(conn);
    }
    let refuse = |conn: AnyConnection, e: DbError| async move {
        let _ = conn.base().close().await;
        Err(e)
    };
    let version = conn.base().server_version().await.unwrap_or_default();
    let mut on_mariadb = false;
    if kind == DbKind::Mysql {
        let said = mariadb(&conn).await;
        let flavor = super::flavor::identify(conn.relational()?.as_ref()).await;
        let refusal = match (flavor, said) {
            (Flavor::Mysql, false) => None,
            (Flavor::Mariadb, true) => {
                on_mariadb = true;
                mariadb_gate(&version)
            }
            // The handshake says one server and the server another: something in between
            // (a proxy) gave its own version.
            (Flavor::Mysql | Flavor::Mariadb, _) => {
                Some(not_read(tra!(AGENT_MCP_SERVER_SAYS_OTHERWISE, version), version.clone()))
            }
            (Flavor::Other(what), _) => Some(not_read(tra!(AGENT_MCP_SERVER_NOT_MYSQL, what), what)),
            (Flavor::Unknown, _) => Some(not_read(tra!(AGENT_MCP_SERVER_UNRECOGNISED, version), version.clone())),
        };
        if let Some(e) = refusal {
            return refuse(conn, e).await;
        }
    }
    let setup = if on_mariadb { mariadb_setup(timeout) } else { setup(kind, timeout) };
    if !setup.is_empty() {
        let rel = conn.relational()?;
        for s in &setup {
            if let Err(e) = rel.execute(s, 0).await {
                return refuse(conn, e).await;
            }
        }
    }
    if on_mariadb {
        let rel = conn.relational()?;
        let row: Vec<Option<String>> = match rel.execute(MARIADB_SETUP_CHECK, 1).await {
            Ok(sets) => sets
                .last()
                .and_then(|r| r.rows.first())
                .map(|row| row.iter().map(super::sqltools::text).collect())
                .unwrap_or_default(),
            Err(e) => return refuse(conn, e).await,
        };
        if !mariadb_setup_held(&row, timeout) {
            return refuse(conn, not_read(tra!(AGENT_MCP_MARIADB_SETUP_DIDNT_HOLD, version), version.clone())).await;
        }
    }
    if kind == DbKind::Mysql && !super::flavor::read_only_holds(conn.relational()?.as_ref()).await {
        return refuse(conn, not_read(tra!(AGENT_MCP_SERVER_READ_ONLY_UNPROVEN, version), version.clone())).await;
    }
    Ok(conn)
}

/// [`SERVER_NOT_READ`] with the reason, and `what` (a product or a version) for 问答 to say.
fn not_read(why: String, what: String) -> DbError {
    let mut e = DbError::unsupported(why).with_code(SERVER_NOT_READ).with_hint(tras!(AGENT_MCP_SERVER_NOT_READ_HINT));
    e.detail = Some(what);
    e
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The agent account's login refused, on each kind: where to set it up again, for the owner
    /// and for the AI tools, instead of the General page; the message and the server's words as
    /// they were. Other errors, and these codes from other kinds, keep their hint.
    #[test]
    fn a_refused_agent_login_says_where_to_set_it_up() {
        use crate::i18n::{with_lang, Lang};
        let general = "检查「常规」里的用户名和密码。";
        let refused = [(DbKind::Postgres, "28P01"), (DbKind::Mysql, "1045 (28000)"), (DbKind::Mongodb, "AUTH_FAILED"), (DbKind::Redis, "WRONGPASS")];
        let e = |code: &str| DbError::query("数据库密码错误").with_code(code).with_detail("server words").with_hint(general);
        with_lang(Lang::Zh, || {
            for (kind, code) in refused {
                let said = account_login_said(kind, e(code), trs!(AGENT_ACCOUNT_LOGIN_REFUSED_HINT));
                assert_eq!(said.hint.as_deref(), Some("这是 agent 专用账号的登录，不是连接自己的账号。在这个连接的「AI agent」页里重新设置专用账号。"), "{kind:?}");
                assert_eq!((said.message.as_str(), said.detail.as_deref()), ("数据库密码错误", Some("server words")));
                let said = account_login_said(kind, e(code), tras!(AGENT_MCP_ASK_OWNER_SET_UP_AGENT));
                assert_eq!(said.hint.as_deref(), Some("请主人在连接的「AI agent」页里重新设置专用账号。"), "{kind:?}");
            }
        });
        with_lang(Lang::En, || {
            let said = account_login_said(DbKind::Postgres, e("28P01"), trs!(AGENT_ACCOUNT_LOGIN_REFUSED_HINT));
            assert_eq!(said.hint.as_deref(), Some("This is the agent account’s login, not the connection’s own. Set up the agent account again on this connection’s AI Agent page."));
        });
        for (kind, code) in [(DbKind::Postgres, "08001"), (DbKind::Postgres, "3D000"), (DbKind::Mysql, "2003"), (DbKind::Postgres, "1045"), (DbKind::Mysql, "28P01"), (DbKind::Redis, "NOAUTH"), (DbKind::Sqlite, "28P01")] {
            assert_eq!(account_login_said(kind, e(code), "x").hint.as_deref(), Some(general), "{kind:?} {code}");
        }
        assert_eq!(account_login_said(DbKind::Postgres, DbError::query("timeout"), "x").hint, None);
    }

    /// MariaDB from 10.11 to the newest major tried; a newer minor of a major tried too.
    #[test]
    fn mariadb_versions_read() {
        assert_eq!(mariadb_version("MariaDB 10.11.6"), Some((10, 11)));
        assert_eq!(mariadb_version("MariaDB 11.8.10"), Some((11, 8)));
        assert_eq!(mariadb_version("MariaDB 12.3.4-ubu2404"), Some((12, 3)));
        assert_eq!(mariadb_version("MySQL 8.4.3"), None);
        assert_eq!(mariadb_version("MariaDB x"), None);
        for v in ["MariaDB 10.11.0", "MariaDB 10.11.20", "MariaDB 11.0.6", "MariaDB 11.4.14", "MariaDB 12.0.1", "MariaDB 13.1.2", "MariaDB 13.9.0"] {
            assert!(mariadb_gate(v).is_none(), "{v}");
        }
        for (v, said) in [
            ("MariaDB 10.6.20", "10.11"),
            ("MariaDB 10.5.27", "10.11"),
            ("MariaDB 10.10.7", "10.11"),
            ("MariaDB 5.5.68", "10.11"),
            ("MariaDB 14.0.1", "还没在这个大版本上试过"),
            ("MariaDB 20.1.0", "还没在这个大版本上试过"),
            ("MariaDB ?", "认不出"),
        ] {
            let e = mariadb_gate(v).expect(v);
            assert!(e.message.contains(said), "{v}: {e:?}");
            assert!(e.message.contains(v.trim_start_matches("MariaDB ")), "{v}: {e:?}");
        }
        let t = Duration::from_secs(30);
        let row = |a: &str, b: &str, c: &str| vec![Some(a.to_owned()), Some(b.to_owned()), Some(c.to_owned())];
        assert!(mariadb_setup_held(&row("1", "30.000000", MARIADB_SQL_MODE), t));
        assert!(mariadb_setup_held(&row("1", "30", MARIADB_SQL_MODE), t));
        assert!(mariadb_setup_held(&row("ON", "30.000000", MARIADB_SQL_MODE), t));
        for bad in [
            row("0", "30", MARIADB_SQL_MODE),
            row("OFF", "30", MARIADB_SQL_MODE),
            row("1", "0", MARIADB_SQL_MODE),
            row("1", "29", MARIADB_SQL_MODE),
            row("1", "30", "ORACLE,STRICT_TRANS_TABLES"),
            row("1", "30", "STRICT_TRANS_TABLES,ERROR_FOR_DIVISION_BY_ZERO,NO_AUTO_CREATE_USER,NO_ENGINE_SUBSTITUTION,ANSI_QUOTES"),
            vec![],
        ] {
            assert!(!mariadb_setup_held(&bad, t), "{bad:?}");
        }
        assert!(mariadb_setup(t).iter().any(|s| s == "SET SESSION max_statement_time = 30"), "{:?}", mariadb_setup(t));
    }

    #[test]
    fn mongo_uri_user_is_replaced() {
        let cfg: ConnectionConfig = serde_json::from_str(
            r#"{"name":"m","kind":"mongodb","uri":"mongodb://admin@h1:27017,h2/?authSource=admin","user":"admin"}"#,
        )
        .unwrap();
        let c = with_user(&cfg, "agent ro");
        assert_eq!(c.user.as_deref(), Some("agent ro"));
        assert_eq!(
            c.uri.as_deref(),
            Some("mongodb://agent%20ro@h1:27017,h2/?authSource=admin")
        );
        let cfg: ConnectionConfig = serde_json::from_str(
            r#"{"name":"m","kind":"mongodb","uri":"mongodb+srv://c.example.net/x"}"#,
        )
        .unwrap();
        assert_eq!(
            with_user(&cfg, "a").uri.as_deref(),
            Some("mongodb+srv://a@c.example.net/x")
        );
    }

    fn slot_on(conn: AnyConnection, kind: DbKind) -> Slot {
        Slot {
            conn,
            cfg: serde_json::from_value(serde_json::json!({"name": "s", "kind": kind})).unwrap(),
            kind,
            gate: Arc::default(),
            busy: AtomicBool::new(false),
            stop: watch::Sender::new(false),
            write: true,
            reset: None,
            pooled: false,
            mariadb: false,
            checked: std::sync::Mutex::new(None),
        }
    }

    /// Stopped in the moment between "may it run" and the driver having something to cancel:
    /// a single cancel then hits nothing, so it is sent again until the statement ends.
    #[tokio::test]
    async fn a_statement_that_starts_after_the_stop_is_cancelled() {
        const ENDLESS: &str = "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n) SELECT count(*) FROM n";
        let dir = std::env::temp_dir().join(format!("v118-stop-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("a.sqlite");
        std::fs::write(&file, b"").unwrap();
        let conn = AnyConnection::Relational(Arc::new(SqliteConnection::open(file.display().to_string()).await.unwrap()));
        let slot = slot_on(conn, DbKind::Sqlite);
        let rel = slot.conn.relational().unwrap();
        let late = async {
            slot.stop();
            tokio::time::sleep(Duration::from_millis(120)).await;
            rel.execute(ENDLESS, 1).await
        };
        let r = tokio::time::timeout(Duration::from_secs(10), slot.stoppable(late)).await;
        if r.is_err() {
            // Everything after it waits for this statement, the end of the test as well.
            slot.conn.cancel().await.unwrap();
        }
        // Stopped before it starts: it never starts.
        let none = slot.stoppable(rel.execute("CREATE TABLE never (id INTEGER)", 0)).await;
        let there = rel.execute("SELECT count(*) FROM sqlite_master", 1).await.unwrap();
        slot.conn.cancel().await.unwrap();
        slot.conn.base().close().await.unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(r.expect("still running").expect("it began").is_err());
        assert!(none.is_none());
        assert!(format!("{:?}", there[0].rows).contains('0'), "{:?}", there[0].rows);
    }

    /// Counts the cancels and knows of the halt; the rest is never asked.
    #[derive(Default)]
    struct Counting(std::sync::atomic::AtomicUsize, AtomicBool);

    #[async_trait::async_trait]
    impl crate::drivers::DatabaseConnection for Counting {
        async fn server_version(&self) -> DbResult<String> {
            unreachable!()
        }
        async fn ping(&self) -> DbResult<()> {
            unreachable!()
        }
        async fn list_databases(&self) -> DbResult<Vec<String>> {
            unreachable!()
        }
        async fn close(&self) -> DbResult<()> {
            unreachable!()
        }
        fn halt(&self) {
            self.1.store(true, Ordering::SeqCst);
        }
    }

    #[async_trait::async_trait]
    impl crate::drivers::DocumentConnection for Counting {
        async fn list_collections(&self, _: &str, _: bool) -> DbResult<Vec<crate::drivers::document::CollectionInfo>> {
            unreachable!()
        }
        async fn find(&self, _: &crate::drivers::document::FindRequest) -> DbResult<crate::drivers::document::DocPage> {
            unreachable!()
        }
        async fn count(&self, _: &str, _: &str, _: Option<&str>) -> DbResult<u64> {
            unreachable!()
        }
        async fn insert(&self, _: &str, _: &str, _: &str) -> DbResult<String> {
            unreachable!()
        }
        async fn replace(&self, _: &str, _: &str, _: &str, _: &str) -> DbResult<u64> {
            unreachable!()
        }
        async fn delete(&self, _: &str, _: &str, _: &str) -> DbResult<u64> {
            unreachable!()
        }
        async fn execute(&self, _: &str, _: &str, _: usize) -> DbResult<crate::drivers::document::DocResult> {
            unreachable!()
        }
        async fn fetch_more(&self, _: usize) -> DbResult<crate::drivers::document::DocResult> {
            unreachable!()
        }
        async fn cancel(&self) -> DbResult<bool> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(true)
        }
    }

    /// The server's answer to "are you there?" and the owner's stop come at the same time: the
    /// driver goes on first, before anybody cancels, and has to find the stop there.
    #[tokio::test]
    async fn a_driver_on_its_way_to_the_statement_finds_the_stop() {
        let conn = Arc::new(Counting::default());
        let slot = slot_on(AnyConnection::Document(conn.clone()), DbKind::Mongodb);
        let answered = tokio::sync::Notify::new();
        let work = async {
            answered.notified().await;
            (conn.1.load(Ordering::SeqCst), conn.0.load(Ordering::SeqCst))
        };
        let owner = async {
            tokio::task::yield_now().await;
            slot.stop();
            answered.notify_one();
        };
        let (seen, ()) = tokio::join!(slot.stoppable(work), owner);
        assert_eq!(seen, Some((true, 0)), "(halted, cancelled so far)");
    }

    /// A statement that takes long to undo is cancelled less and less often, once a second in the
    /// end: every time is a new connection to a MySQL server. (Every 50 ms it was 80 times here.)
    #[tokio::test]
    async fn a_statement_slow_to_stop_is_not_cancelled_all_the_time() {
        let conn = Arc::new(Counting::default());
        let slot = slot_on(AnyConnection::Document(conn.clone()), DbKind::Mongodb);
        let work = async {
            slot.stop();
            tokio::time::sleep(Duration::from_secs(4)).await;
            conn.0.load(Ordering::SeqCst)
        };
        let times = slot.stoppable(work).await.expect("it began");
        assert!((4..=9).contains(&times), "cancelled {times} times in 4 seconds");
    }
}
