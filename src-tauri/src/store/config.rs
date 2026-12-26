//! Saved connection profiles: `<app config dir>/connections.json`.
//!
//! The file never contains passwords, SSH passwords or key passphrases — those live in the
//! macOS keychain (see [`super::secrets`]). Certificate and key files are stored as paths only.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use tokio::sync::{Mutex, MutexGuard, RwLock, RwLockReadGuard, RwLockWriteGuard};

use crate::drivers::DbKind;
use crate::error::{DbError, DbResult};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Environment {
    #[default]
    Dev,
    Test,
    Prod,
}

/// TLS level, named like libpq's `sslmode`. MySQL shows the same levels as DISABLED /
/// PREFERRED / REQUIRED / VERIFY_CA / VERIFY_IDENTITY. MongoDB and Redis use `disable`
/// (off), `verify-full` (on) and `require` (on, "allow invalid certificates").
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SslMode {
    /// No TLS.
    Disable,
    /// TLS when the server offers it, certificate not verified (PostgreSQL / MySQL).
    #[default]
    Prefer,
    /// TLS, certificate not verified.
    Require,
    /// TLS, certificate chain verified against the CA, host name not checked.
    VerifyCa,
    /// TLS, chain and host name verified.
    VerifyFull,
}

impl SslMode {
    /// Whether the server certificate's chain is verified.
    pub fn verifies_chain(self) -> bool {
        matches!(self, SslMode::VerifyCa | SslMode::VerifyFull)
    }
}

/// How one SSH hop authenticates.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SshAuth {
    #[default]
    Password,
    /// Private key file (OpenSSH or PEM), optionally with a passphrase.
    Key,
    /// Keys held by ssh-agent (`SSH_AUTH_SOCK`, or `IdentityAgent` in `~/.ssh/config`).
    Agent,
}

/// How a Redis profile reaches its data: one server (no [`RedisTopology`]), a cluster or a
/// sentinel-managed master.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RedisMode {
    #[default]
    Cluster,
    Sentinel,
}

/// Redis Cluster / Sentinel settings. Host and port of the profile are not used then.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RedisTopology {
    pub mode: RedisMode,
    /// Cluster: seed nodes; sentinel: the sentinels. `host:port` (`[v6]:port`), port optional.
    #[serde(default)]
    pub nodes: Vec<String>,
    /// Sentinel: the monitored master's name (`sentinel monitor <name> …`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub master_name: Option<String>,
}

impl RedisTopology {
    /// Default port of the addresses in [`nodes`](Self::nodes).
    pub fn default_port(&self) -> u16 {
        match self.mode {
            RedisMode::Cluster => 6379,
            RedisMode::Sentinel => 26379,
        }
    }

    /// The node list parsed; empty entries skipped.
    pub fn addresses(&self) -> Result<Vec<(String, u16)>, String> {
        let out: Vec<(String, u16)> = self
            .nodes
            .iter()
            .flat_map(|n| n.split([',', '\n', ' ']))
            .map(str::trim)
            .filter(|n| !n.is_empty())
            .map(|n| parse_host_port(n, self.default_port()))
            .collect::<Result<_, _>>()?;
        if out.is_empty() {
            return Err(match self.mode {
                RedisMode::Cluster => trs!(STORE_FILL_LEAST_ONE_CLUSTER_NODE).into(),
                RedisMode::Sentinel => trs!(STORE_FILL_LEAST_ONE_SENTINEL_ADDRESS).into(),
            });
        }
        Ok(out)
    }
}

/// `host:port`, `host` (default port), `[::1]:port`.
pub fn parse_host_port(s: &str, default_port: u16) -> Result<(String, u16), String> {
    let s = s.trim();
    let bad = || tr!(STORE_INVALID_ADDRESS_S_SHOULD_HOST, s);
    if let Some(rest) = s.strip_prefix('[') {
        let (host, after) = rest.split_once(']').ok_or_else(bad)?;
        let port = match after.strip_prefix(':') {
            Some(p) => p.parse().map_err(|_| bad())?,
            None if after.is_empty() => default_port,
            None => return Err(bad()),
        };
        return Ok((host.to_owned(), port));
    }
    match s.rsplit_once(':') {
        // Bare IPv6 without brackets: no port.
        Some((h, _)) if h.contains(':') => Ok((s.to_owned(), default_port)),
        Some((h, p)) if !h.is_empty() => Ok((h.to_owned(), p.parse().map_err(|_| bad())?)),
        Some(_) => Err(bad()),
        None => Ok((s.to_owned(), default_port)),
    }
}

/// One SSH server: the tunnel's server, or a jump host in front of it.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SshHop {
    #[serde(default)]
    pub host: String,
    /// `None` = 22.
    #[serde(default)]
    pub port: Option<u16>,
    #[serde(default)]
    pub user: String,
    #[serde(default)]
    pub auth: SshAuth,
    /// Private key path (auth = key). Only the path is stored; the passphrase is a secret.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_file: Option<String>,
}

/// SSH tunnel: one session per saved connection, a local port forward on 127.0.0.1.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SshConfig {
    #[serde(default)]
    pub enabled: bool,
    /// The SSH server that opens the connection to the database.
    #[serde(flatten)]
    pub server: SshHop,
    /// Jump hosts (ProxyJump), first = the one this machine connects to.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub jumps: Vec<SshHop>,
    /// `Host` alias of `~/.ssh/config` the fields were filled from (shown in the UI only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alias: Option<String>,
    /// `ServerAliveInterval`-like keepalive in seconds; `None` = 15.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keepalive_secs: Option<u32>,
}

impl SshConfig {
    /// Hops in connection order: jump hosts, then the server.
    pub fn hops(&self) -> impl Iterator<Item = &SshHop> {
        self.jumps.iter().chain(std::iter::once(&self.server))
    }
}

/// Certificate files for TLS. Paths only; the files are read when connecting.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TlsFiles {
    /// CA certificate(s), PEM. `None` = the built-in Mozilla roots.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ca_file: Option<String>,
    /// Client certificate (PEM). MongoDB: certificate and key in one PEM file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cert_file: Option<String>,
    /// Client private key (PEM; PKCS#1, PKCS#8, SEC1, or encrypted PKCS#8 with a passphrase).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_file: Option<String>,
}

impl TlsFiles {
    pub fn is_empty(&self) -> bool {
        self.ca_file.is_none() && self.cert_file.is_none() && self.key_file.is_none()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ConnectionConfig {
    /// Empty when the UI sends a profile that has not been saved yet.
    #[serde(default)]
    pub id: String,
    pub name: String,
    pub kind: DbKind,
    /// Color label key (e.g. "red", "blue"); `None` = no label.
    #[serde(default)]
    pub color: Option<String>,
    #[serde(default)]
    pub environment: Environment,

    // Network databases.
    #[serde(default)]
    pub host: Option<String>,
    #[serde(default)]
    pub port: Option<u16>,
    #[serde(default)]
    pub user: Option<String>,
    #[serde(default)]
    pub database: Option<String>,
    #[serde(default)]
    pub ssl_mode: Option<SslMode>,
    /// Whether the password is stored in the keychain.
    #[serde(default)]
    pub save_password: bool,
    /// Show system databases (MySQL: information_schema, mysql, …; MongoDB: admin, config,
    /// local) in the tree.
    #[serde(default)]
    pub show_system_databases: bool,

    // SQLite.
    #[serde(default)]
    pub file_path: Option<String>,

    // MongoDB.
    /// Connection string (`mongodb://` / `mongodb+srv://`). When set it replaces host, port,
    /// user and authSource. Never contains the password: it is split out on save.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uri: Option<String>,
    /// Authentication database (`authSource`); empty = `admin`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth_source: Option<String>,

    // Redis.
    /// Separator that groups keys into folders in the tree; `None` = `:`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_separator: Option<String>,
    /// Cluster / sentinel; `None` = one server at host:port.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub redis: Option<RedisTopology>,

    // Network databases: SSH tunnel, TLS files, advanced.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ssh: Option<SshConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tls: Option<TlsFiles>,
    /// Seconds to wait for the TCP / SSH / database connection; `None` = 10.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connect_timeout_secs: Option<u32>,
    /// SQL query tabs start in manual-commit mode. `None` = only on production connections.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manual_commit: Option<bool>,
    /// PostgreSQL behind a pooler in transaction mode (PgBouncer, Supavisor, Neon `-pooler`):
    /// no named prepared statements or session state between transactions. `None` = decided
    /// from the address (see `project::providers::transaction_pooled`). Added in 1.11.0;
    /// 1.10.0 ignores it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transaction_pool: Option<bool>,
}

/// Default for [`ConnectionConfig::connect_timeout_secs`].
pub const DEFAULT_CONNECT_TIMEOUT_SECS: u32 = 10;

impl ConnectionConfig {
    /// The SSH tunnel settings when the tunnel is switched on.
    pub fn ssh_tunnel(&self) -> Option<&SshConfig> {
        self.ssh
            .as_ref()
            .filter(|s| s.enabled && self.kind != DbKind::Sqlite)
    }

    /// Cluster / sentinel settings of a Redis profile.
    pub fn redis_topology(&self) -> Option<&RedisTopology> {
        self.redis.as_ref().filter(|_| self.kind == DbKind::Redis)
    }

    pub fn tls_files(&self) -> TlsFiles {
        self.tls.clone().unwrap_or_default()
    }

    pub fn connect_timeout(&self) -> std::time::Duration {
        let secs = self
            .connect_timeout_secs
            .filter(|s| *s > 0)
            .unwrap_or_else(|| {
                // Neon computes wake up on the first connection (1.11.0).
                if crate::project::providers::wakes_on_connect(self.kind, self.host.as_deref()) {
                    crate::project::providers::WAKE_TIMEOUT_SECS
                } else {
                    DEFAULT_CONNECT_TIMEOUT_SECS
                }
            });
        std::time::Duration::from_secs(secs.min(300).into())
    }

    /// True when `other` connects the same way (only name, color, environment or tree
    /// options such as the Redis key separator differ), so open connections can stay open.
    pub fn same_connection(&self, other: &ConnectionConfig) -> bool {
        self.kind == other.kind
            && self.host == other.host
            && self.port == other.port
            && self.user == other.user
            && self.database == other.database
            && self.ssl_mode == other.ssl_mode
            && self.save_password == other.save_password
            && same_file(&self.file_path, &other.file_path)
            && self.uri == other.uri
            && self.auth_source == other.auth_source
            && self.redis_topology() == other.redis_topology()
            && self.ssh_tunnel() == other.ssh_tunnel()
            && self.tls == other.tls
            && self.connect_timeout_secs == other.connect_timeout_secs
            && self.transaction_pool == other.transaction_pool
    }

    /// The same for settings that are [`Self::same_connection`] (no password is in it). For the
    /// interface, which has only to tell one from another.
    pub fn connection_key(&self) -> String {
        use sha2::{Digest, Sha256};
        let c = Self {
            name: String::new(),
            color: None,
            environment: Environment::default(),
            show_system_databases: false,
            key_separator: None,
            manual_commit: None,
            ssh: self.ssh_tunnel().cloned(),
            redis: self.redis_topology().cloned(),
            ..self.clone()
        };
        let json = serde_json::to_vec(&c).unwrap_or_default();
        data_encoding::HEXLOWER.encode(&Sha256::digest(json))
    }
}

impl ConnectionConfig {
    /// Whether a password typed for `other` is for these settings too: the same account, on the
    /// same server, reached the same way.
    pub fn same_login(&self, other: &ConnectionConfig) -> bool {
        self.kind == other.kind
            && self.host == other.host
            && self.port == other.port
            && self.user == other.user
            && self.uri == other.uri
            && self.redis_topology() == other.redis_topology()
            && crate::connect::ssh_way(self) == crate::connect::ssh_way(other)
    }
}

/// Two spellings of one file are one on Windows ([`crate::platform::paths::same_file`]).
fn same_file(a: &Option<String>, b: &Option<String>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => crate::platform::paths::same_file(a, b),
        _ => a == b,
    }
}

#[derive(Debug, Serialize, Deserialize, Default)]
struct ConfigFile {
    version: u32,
    connections: Vec<ConnectionConfig>,
}

const FILE_VERSION: u32 = 1;

/// Refuses to go on when the list isn't `expected` any more.
pub fn unchanged(s: &Saving<'_>, expected: &[ConnectionConfig]) -> DbResult<()> {
    if s.before() == expected {
        return Ok(());
    }
    Err(DbError::config(trs!(STORE_CONNECTION_LIST_WAS_JUST_CHANGED)))
}

pub struct ConfigStore {
    path: PathBuf,
    connections: Mutex<Vec<ConnectionConfig>>,
    hooks: std::sync::Mutex<Vec<ChangeHook>>,
    /// Held from a write until its hooks are told, so hooks hear writes in the order they
    /// were made. Reads don't take it; hooks must not write the store.
    order: Mutex<()>,
    /// Settings and passwords are one pair, kept in two files. A save holds this from its first
    /// write to its last (undoing included); whoever needs both reads them under it, so they are
    /// both old or both new. Never held while closing connections or telling the hooks.
    pair: RwLock<()>,
}

/// A save in progress: the connection list and what belongs with it are written while this is
/// held. [`Saving::finish`] lets go first and then tells the hooks.
pub struct Saving<'a> {
    store: &'a ConfigStore,
    before: Vec<ConnectionConfig>,
    pair: RwLockWriteGuard<'a, ()>,
    _order: MutexGuard<'a, ()>,
}

impl Saving<'_> {
    /// The list before this save.
    pub fn before(&self) -> &[ConnectionConfig] {
        &self.before
    }

    /// Writes the whole list; when that fails nothing has changed, on disk or in memory.
    pub async fn write(&self, next: Vec<ConnectionConfig>) -> DbResult<()> {
        let mut list = self.store.connections.lock().await;
        self.store.persist(&next)?;
        *list = next;
        Ok(())
    }

    /// Always called at the end, also when something failed after a write.
    pub async fn finish(self) {
        let now = self.store.list().await;
        drop(self.pair);
        self.store.tell(ConfigStore::diff(&self.before, &now)).await;
    }
}

/// `list` with `config` added, or in place of the one with its id.
pub fn with(list: &[ConnectionConfig], config: &ConnectionConfig) -> Vec<ConnectionConfig> {
    let mut next = list.to_vec();
    match next.iter_mut().find(|c| c.id == config.id) {
        Some(existing) => *existing = config.clone(),
        None => next.push(config.clone()),
    }
    next
}

/// What every saved connection needs: a name, and an id (a new one when it has none).
pub fn ready(mut config: ConnectionConfig) -> DbResult<ConnectionConfig> {
    if config.name.trim().is_empty() {
        return Err(DbError::config(trs!(STORE_CONNECTION_NAME_CANT_EMPTY)));
    }
    if config.id.is_empty() {
        config.id = uuid::Uuid::new_v4().to_string();
    }
    Ok(config)
}

/// One saved connection that was added, changed or deleted by a write to the store.
#[derive(Debug, Clone)]
pub struct StoreChange {
    pub id: String,
    pub before: Option<ConnectionConfig>,
    /// The connection as stored when the hooks are told (`None`: deleted by then).
    pub after: Option<ConnectionConfig>,
}

/// Told about every change after it is on disk, whichever path wrote it (the connection
/// dialog, a `.dbconn` import, a project folder, …), so a new path can't forget to tell
/// agents or Ask (1.14.0). Awaited before the write returns.
pub type ChangeHook = std::sync::Arc<
    dyn Fn(StoreChange) -> futures_util::future::BoxFuture<'static, ()> + Send + Sync,
>;

impl ConfigStore {
    /// Loads `connections.json` from `dir`. A missing file is an empty list; a corrupt file is
    /// moved aside (`connections.json.bak`) instead of failing app start-up.
    pub fn load(dir: &Path) -> DbResult<Self> {
        std::fs::create_dir_all(dir)?;
        let path = dir.join("connections.json");
        let connections = match crate::platform::read_file(&path) {
            Ok(bytes) => match serde_json::from_slice::<ConfigFile>(&bytes) {
                Ok(file) => file.connections,
                Err(_) => {
                    let _ = crate::platform::replace_file(&path, path.with_extension("json.bak"));
                    Vec::new()
                }
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(e.into()),
        };
        Ok(Self {
            path,
            connections: Mutex::new(connections),
            hooks: std::sync::Mutex::new(Vec::new()),
            order: Mutex::new(()),
            pair: RwLock::new(()),
        })
    }

    /// Adds a hook told about every later change (see [`ChangeHook`]).
    pub fn on_change(&self, hook: ChangeHook) {
        if let Ok(mut h) = self.hooks.lock() {
            h.push(hook);
        }
    }

    /// Tells the hooks, in the order they were added, one change after another.
    async fn tell(&self, changes: Vec<StoreChange>) {
        if changes.is_empty() {
            return;
        }
        let hooks: Vec<ChangeHook> = match self.hooks.lock() {
            Ok(h) => h.clone(),
            Err(_) => return,
        };
        for mut change in changes {
            // The connection as stored now, not as this write left it: two saves of the same
            // connection at once may tell in either order, and the last one told must carry
            // the final value.
            change.after = self.connections.lock().await.iter().find(|c| c.id == change.id).cloned();
            for hook in &hooks {
                hook(change.clone()).await;
            }
        }
    }

    /// What differs between two lists, by id.
    fn diff(before: &[ConnectionConfig], after: &[ConnectionConfig]) -> Vec<StoreChange> {
        let mut out = Vec::new();
        for b in before {
            let a = after.iter().find(|a| a.id == b.id);
            if a != Some(b) {
                out.push(StoreChange { id: b.id.clone(), before: Some(b.clone()), after: a.cloned() });
            }
        }
        for a in after {
            if !before.iter().any(|b| b.id == a.id) {
                out.push(StoreChange { id: a.id.clone(), before: None, after: Some(a.clone()) });
            }
        }
        out
    }

    /// The ids, right after `load` (nothing else holds the lock yet); empty if it is held.
    pub fn ids_now(&self) -> Vec<String> {
        match self.connections.try_lock() {
            Ok(c) => c.iter().map(|c| c.id.clone()).collect(),
            Err(_) => Vec::new(),
        }
    }

    pub async fn list(&self) -> Vec<ConnectionConfig> {
        self.connections.lock().await.clone()
    }

    pub async fn get(&self, id: &str) -> DbResult<ConnectionConfig> {
        self.connections
            .lock()
            .await
            .iter()
            .find(|c| c.id == id)
            .cloned()
            .ok_or_else(|| DbError::config(tr!(STORE_CONNECTION_SETTINGS_NOT_FOUND_ID, id)))
    }

    /// Starts a save (see [`Saving`]); one at a time.
    pub async fn saving(&self) -> Saving<'_> {
        let order = self.order.lock().await;
        let pair = self.pair.write().await;
        Saving { store: self, before: self.list().await, pair, _order: order }
    }

    /// Held while settings and passwords are read together.
    pub async fn reading(&self) -> RwLockReadGuard<'_, ()> {
        self.pair.read().await
    }

    /// Inserts or replaces by id. Assigns a new id when `config.id` is empty. For changes that
    /// have nothing to do with passwords; the others go through
    /// `commands::connections::save_all`.
    pub async fn upsert(&self, config: ConnectionConfig) -> DbResult<ConnectionConfig> {
        let config = ready(config)?;
        let s = self.saving().await;
        let r = s.write(with(s.before(), &config)).await;
        s.finish().await;
        r.map(|()| config)
    }

    /// Replaces the whole list in one write, provided it is still `expected` (nothing was
    /// saved or deleted meanwhile). On failure the list on disk and in memory is unchanged.
    pub async fn replace_all(
        &self,
        expected: &[ConnectionConfig],
        next: Vec<ConnectionConfig>,
    ) -> DbResult<()> {
        let s = self.saving().await;
        let r = match unchanged(&s, expected) {
            Ok(()) => s.write(next).await,
            Err(e) => Err(e),
        };
        s.finish().await;
        r
    }

    pub async fn remove(&self, id: &str) -> DbResult<()> {
        let s = self.saving().await;
        let next = s.before().iter().filter(|c| c.id != id).cloned().collect();
        let r = s.write(next).await;
        s.finish().await;
        r
    }

    fn persist(&self, list: &[ConnectionConfig]) -> DbResult<()> {
        let file = ConfigFile {
            version: FILE_VERSION,
            connections: list.to_vec(),
        };
        let json = serde_json::to_vec_pretty(&file)?;
        // Write to a temp file and rename so a crash never leaves a half-written file.
        let tmp = self.path.with_extension("json.tmp");
        std::fs::write(&tmp, json)?;
        if let Err(e) = crate::platform::replace_file(&tmp, &self.path) {
            let _ = std::fs::remove_file(&tmp);
            return Err(e.into());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(name: &str) -> ConnectionConfig {
        ConnectionConfig {
            id: String::new(),
            name: name.into(),
            kind: DbKind::Postgres,
            color: Some("blue".into()),
            environment: Environment::Prod,
            host: Some("localhost".into()),
            port: Some(5432),
            user: Some("postgres".into()),
            database: Some("postgres".into()),
            ssl_mode: Some(SslMode::Prefer),
            save_password: true,
            show_system_databases: false,
            file_path: None,
            uri: None,
            auth_source: None,
            key_separator: None,
            ssh: None,
            tls: None,
            connect_timeout_secs: None,
            manual_commit: None,
            transaction_pool: None,
            redis: None,
        }
    }

    #[tokio::test]
    async fn roundtrip_and_no_password_on_disk() {
        let dir = std::env::temp_dir().join(format!("dbclient-test-{}", uuid::Uuid::new_v4()));
        let store = ConfigStore::load(&dir).unwrap();
        let saved = store.upsert(sample("prod db")).await.unwrap();
        assert!(!saved.id.is_empty());

        let text = std::fs::read_to_string(dir.join("connections.json")).unwrap();
        let json: serde_json::Value = serde_json::from_str(&text).unwrap();
        let entry = json["connections"][0].as_object().unwrap();
        assert!(
            entry.keys().all(|k| k != "password"),
            "no password field: {text}"
        );
        assert_eq!(entry["environment"], "prod");

        let reloaded = ConfigStore::load(&dir).unwrap();
        assert_eq!(reloaded.get(&saved.id).await.unwrap(), saved);

        reloaded.remove(&saved.id).await.unwrap();
        assert!(reloaded.list().await.is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn older_files_and_new_fields() {
        // A profile written before SSH / TLS existed still loads.
        let old = r#"{"id":"a","name":"n","kind":"mysql","environment":"dev","host":"h",
            "sslMode":"require","savePassword":true}"#;
        let cfg: ConnectionConfig = serde_json::from_str(old).unwrap();
        assert_eq!(cfg.ssl_mode, Some(SslMode::Require));
        assert!(cfg.ssh_tunnel().is_none());
        assert_eq!(cfg.connect_timeout().as_secs(), 10);

        let mut cfg = sample("p");
        cfg.ssl_mode = Some(SslMode::VerifyFull);
        cfg.ssh = Some(SshConfig {
            enabled: true,
            server: SshHop {
                host: "bastion".into(),
                port: Some(2222),
                user: "me".into(),
                auth: SshAuth::Key,
                key_file: Some("/k".into()),
            },
            jumps: vec![SshHop {
                host: "jump".into(),
                auth: SshAuth::Agent,
                ..Default::default()
            }],
            alias: None,
            keepalive_secs: None,
        });
        let json = serde_json::to_value(&cfg).unwrap();
        assert_eq!(json["sslMode"], "verify-full");
        // The tunnel server's fields sit directly in `ssh`.
        assert_eq!(json["ssh"]["host"], "bastion");
        assert_eq!(json["ssh"]["auth"], "key");
        assert_eq!(json["ssh"]["jumps"][0]["auth"], "agent");
        let back: ConnectionConfig = serde_json::from_value(json).unwrap();
        assert_eq!(back, cfg);
        let hops: Vec<&str> = back
            .ssh_tunnel()
            .unwrap()
            .hops()
            .map(|h| h.host.as_str())
            .collect();
        assert_eq!(hops, ["jump", "bastion"]);

        // Switching the tunnel off is a different connection; a disabled tunnel's fields are not.
        let mut off = cfg.clone();
        off.ssh.as_mut().unwrap().enabled = false;
        assert!(!off.same_connection(&cfg));
        let mut off2 = off.clone();
        off2.ssh.as_mut().unwrap().server.host = "other".into();
        assert!(off.same_connection(&off2));
        assert_eq!(off.connection_key(), off2.connection_key());
        assert_ne!(off.connection_key(), cfg.connection_key());
        let renamed = ConnectionConfig { name: "other".into(), color: None, environment: Environment::Dev, ..cfg.clone() };
        assert_eq!(renamed.connection_key(), cfg.connection_key());
        assert_ne!(ConnectionConfig { host: Some("elsewhere".into()), ..cfg.clone() }.connection_key(), cfg.connection_key());
    }

    /// A list that can't be written stays what the file has, in memory too; trying again works.
    #[tokio::test]
    async fn a_failed_write_changes_nothing() {
        let dir = std::env::temp_dir().join(format!("dbclient-test-{}", uuid::Uuid::new_v4()));
        let store = ConfigStore::load(&dir).unwrap();
        let a = store.upsert(sample("a")).await.unwrap();
        let renamed = ConnectionConfig { name: "b".into(), ..a.clone() };
        let stuck = crate::store::Stuck::new(&dir.join("connections.json"));
        assert!(store.upsert(renamed.clone()).await.is_err());
        assert!(store.upsert(sample("c")).await.is_err());
        assert!(store.remove(&a.id).await.is_err());
        assert_eq!(store.list().await, vec![a.clone()]);
        stuck.free();
        assert_eq!(ConfigStore::load(&dir).unwrap().list().await, vec![a.clone()]);
        store.upsert(renamed.clone()).await.unwrap();
        assert_eq!(store.list().await, vec![renamed.clone()]);
        assert_eq!(ConfigStore::load(&dir).unwrap().list().await, vec![renamed]);
        store.remove(&a.id).await.unwrap();
        assert!(ConfigStore::load(&dir).unwrap().list().await.is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Hooks are told after the pair is let go: they may read it, and closing connections never
    /// waits for whoever does.
    #[tokio::test]
    async fn hooks_are_told_when_the_save_is_over() {
        let dir = std::env::temp_dir().join(format!("dbclient-test-{}", uuid::Uuid::new_v4()));
        let store = std::sync::Arc::new(ConfigStore::load(&dir).unwrap());
        let told = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (s, n) = (store.clone(), told.clone());
        store.on_change(std::sync::Arc::new(move |c| {
            let (s, n) = (s.clone(), n.clone());
            Box::pin(async move {
                let _pair = s.reading().await;
                assert_eq!(s.get(&c.id).await.ok(), c.after);
                n.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            })
        }));
        let all = async {
            let a = store.upsert(sample("a")).await.unwrap();
            store.upsert(a.clone()).await.unwrap(); // the same again: nobody is told
            store.replace_all(std::slice::from_ref(&a), vec![sample("b")]).await.unwrap();
            store.remove("").await.unwrap();
        };
        tokio::time::timeout(std::time::Duration::from_secs(20), all).await.expect("no deadlock");
        assert_eq!(told.load(std::sync::atomic::Ordering::SeqCst), 4);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn corrupt_file_is_moved_aside() {
        let dir = std::env::temp_dir().join(format!("dbclient-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("connections.json"), "{not json").unwrap();
        let store = ConfigStore::load(&dir).unwrap();
        assert!(store.list().await.is_empty());
        assert!(dir.join("connections.json.bak").exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// `ConnectionConfig` exactly as 1.10.0 defines it (copied from 1.10.0): the release
    /// the owner still runs reads the same `connections.json`.
    #[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
    #[serde(rename_all = "camelCase")]
    pub struct ConnectionConfigV110 {
        /// Empty when the UI sends a profile that has not been saved yet.
        #[serde(default)]
        pub id: String,
        pub name: String,
        pub kind: DbKind,
        /// Color label key (e.g. "red", "blue"); `None` = no label.
        #[serde(default)]
        pub color: Option<String>,
        #[serde(default)]
        pub environment: Environment,

        // Network databases.
        #[serde(default)]
        pub host: Option<String>,
        #[serde(default)]
        pub port: Option<u16>,
        #[serde(default)]
        pub user: Option<String>,
        #[serde(default)]
        pub database: Option<String>,
        #[serde(default)]
        pub ssl_mode: Option<SslMode>,
        /// Whether the password is stored in the keychain.
        #[serde(default)]
        pub save_password: bool,
        /// Show system databases (MySQL: information_schema, mysql, …; MongoDB: admin, config,
        /// local) in the tree.
        #[serde(default)]
        pub show_system_databases: bool,

        // SQLite.
        #[serde(default)]
        pub file_path: Option<String>,

        // MongoDB.
        /// Connection string (`mongodb://` / `mongodb+srv://`). When set it replaces host, port,
        /// user and authSource. Never contains the password: it is split out on save.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub uri: Option<String>,
        /// Authentication database (`authSource`); empty = `admin`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub auth_source: Option<String>,

        // Redis.
        /// Separator that groups keys into folders in the tree; `None` = `:`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub key_separator: Option<String>,
        /// Cluster / sentinel; `None` = one server at host:port.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub redis: Option<RedisTopology>,

        // Network databases: SSH tunnel, TLS files, advanced.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub ssh: Option<SshConfig>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub tls: Option<TlsFiles>,
        /// Seconds to wait for the TCP / SSH / database connection; `None` = 10.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub connect_timeout_secs: Option<u32>,
        /// SQL query tabs start in manual-commit mode. `None` = only on production connections.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub manual_commit: Option<bool>,
    }

    #[derive(Debug, Deserialize)]
    struct ConfigFileV110 {
        #[allow(dead_code)]
        version: u32,
        connections: Vec<ConnectionConfigV110>,
    }

    #[test]
    fn version_1_10_0_reads_1_11_0_profiles() {
        let mut cfg = sample("my-app · Production · PostgreSQL");
        cfg.id = "n111-a".into();
        cfg.host = Some("aws-0-eu-central-1.pooler.supabase.com".into());
        cfg.port = Some(6543);
        cfg.ssl_mode = Some(SslMode::Require);
        cfg.transaction_pool = Some(true);
        let file = ConfigFile { version: FILE_VERSION, connections: vec![cfg.clone(), sample("plain")] };
        let json = serde_json::to_string(&file).unwrap();
        assert!(json.contains("\"transactionPool\":true"), "{json}");
        let old: ConfigFileV110 = serde_json::from_str(&json).unwrap();
        assert_eq!(old.connections.len(), 2);
        let o = &old.connections[0];
        assert_eq!((o.id.as_str(), o.name.as_str(), o.kind, o.environment), ("n111-a", cfg.name.as_str(), cfg.kind, cfg.environment));
        assert_eq!((o.host.as_deref(), o.port, o.ssl_mode, o.save_password), (cfg.host.as_deref(), cfg.port, cfg.ssl_mode, cfg.save_password));
        // What 1.10.0 writes back loads here, without the new field (= decided by address).
        let back: ConnectionConfig = serde_json::from_value(serde_json::to_value(o).unwrap()).unwrap();
        assert_eq!(back, ConnectionConfig { transaction_pool: None, ..cfg });
    }
}
