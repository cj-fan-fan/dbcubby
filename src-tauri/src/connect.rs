//! Opening a connection with its SSH tunnel and TLS settings, and the staged
//! "test connection": SSH connect → SSH auth (per hop) → tunnel → database connect →
//! database login, each timed, failures pinned to the step that failed.

use std::sync::Arc;
use std::time::Instant;

use serde::{Deserialize, Serialize};

use crate::drivers::{driver_for, mongodb, AnyConnection, ConnectParams, DbKind, Endpoint};
use crate::error::{DbError, DbResult, ErrorKind};
use crate::ssh::client::{ChainSpec, HopAuth, HopSpec};
use crate::ssh::config::{default_path, expand_tilde, SshConfigFile};
use crate::ssh::tunnel::{Route, TlsWrap, Tunnel, TunnelManager, TunnelTarget};
use crate::ssh::SshEnv;
use crate::store::config::{ConnectionConfig, SshAuth, SshHop, SslMode};
use crate::tls;

// ---------------------------------------------------------------------------------------
// Stages
// ---------------------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StageKey {
    SshConnect,
    SshAuth,
    Tunnel,
    DbConnect,
    DbAuth,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StageStatus {
    Ok,
    Failed,
    /// Not reached because an earlier step failed.
    Skipped,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Stage {
    pub key: StageKey,
    pub label: String,
    pub status: StageStatus,
    pub elapsed_ms: Option<f64>,
    /// Failure reason (or a note).
    pub detail: Option<String>,
}

impl Stage {
    pub fn ok(key: StageKey, label: String, elapsed_ms: f64) -> Self {
        Self {
            key,
            label,
            status: StageStatus::Ok,
            elapsed_ms: Some(elapsed_ms),
            detail: None,
        }
    }

    pub fn failed(key: StageKey, label: String, elapsed_ms: f64, err: &DbError) -> Self {
        Self {
            key,
            label,
            status: StageStatus::Failed,
            elapsed_ms: Some(elapsed_ms),
            detail: Some(err.message.clone()),
        }
    }

    fn skipped(key: StageKey, label: String) -> Self {
        Self {
            key,
            label,
            status: StageStatus::Skipped,
            elapsed_ms: None,
            detail: None,
        }
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TestReport {
    pub ok: bool,
    pub stages: Vec<Stage>,
    pub server_version: Option<String>,
    pub elapsed_ms: f64,
    pub error: Option<DbError>,
}

// ---------------------------------------------------------------------------------------
// Secrets
// ---------------------------------------------------------------------------------------

/// Every secret of one connection. In the secret store they live next to the database
/// password under `<id>#ssh`, `<id>#jump<N>` and `<id>#tls` (see [`slot`]).
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Credentials {
    #[serde(default)]
    pub password: Option<String>,
    /// SSH server: password or key passphrase.
    #[serde(default)]
    pub ssh: Option<String>,
    /// Jump hosts, by index.
    #[serde(default)]
    pub jumps: Vec<Option<String>>,
    /// TLS client key passphrase.
    #[serde(default)]
    pub tls_passphrase: Option<String>,
    /// Redis Sentinel: the sentinels' own password (`requirepass` of the sentinels).
    #[serde(default)]
    pub sentinel_password: Option<String>,
}

/// Secret store keys.
pub mod slot {
    pub fn ssh(id: &str) -> String {
        format!("{id}#ssh")
    }
    pub fn jump(id: &str, i: usize) -> String {
        format!("{id}#jump{i}")
    }
    pub fn tls(id: &str) -> String {
        format!("{id}#tls")
    }
    pub fn sentinel(id: &str) -> String {
        format!("{id}#sentinel")
    }

    /// Store keys a profile can use: the database password when it is saved, the SSH server's
    /// and each jump host's password / key passphrase unless it uses ssh-agent, and the TLS
    /// client key passphrase when a client certificate or key is set. Same rules as saving
    /// in the connection dialog (`commands::connections::secret_changes`).
    pub fn wanted(cfg: &crate::store::config::ConnectionConfig) -> Vec<String> {
        use crate::drivers::DbKind;
        use crate::store::config::SshAuth;
        let id = &cfg.id;
        let mut out = Vec::new();
        if cfg.kind == DbKind::Sqlite {
            return out;
        }
        if cfg.save_password {
            out.push(id.clone());
        }
        if let Some(ssh) = &cfg.ssh {
            if ssh.server.auth != SshAuth::Agent {
                out.push(self::ssh(id));
            }
            for (i, hop) in ssh.jumps.iter().enumerate() {
                if hop.auth != SshAuth::Agent {
                    out.push(jump(id, i));
                }
            }
        }
        if cfg
            .tls
            .as_ref()
            .is_some_and(|t| t.cert_file.is_some() || t.key_file.is_some())
        {
            out.push(tls(id));
        }
        if uses_sentinel(cfg) {
            out.push(sentinel(id));
        }
        out
    }

    /// A Redis Sentinel profile (it may have a sentinel password).
    pub fn uses_sentinel(cfg: &crate::store::config::ConnectionConfig) -> bool {
        cfg.redis_topology()
            .is_some_and(|t| t.mode == crate::store::config::RedisMode::Sentinel)
    }
}

// ---------------------------------------------------------------------------------------
// SSH chain and tunnel target
// ---------------------------------------------------------------------------------------

fn local_user() -> String {
    crate::platform::user_name().unwrap_or_else(|| "root".into())
}

fn hop_spec(
    hop: &SshHop,
    secret: Option<&str>,
    what: &str,
    ssh_config: &SshConfigFile,
) -> DbResult<HopSpec> {
    let host = hop.host.trim();
    if host.is_empty() {
        return Err(DbError::config(tr!(CONNECT_ENTER_HOST_WHAT, what)));
    }
    let secret = secret.filter(|s| !s.is_empty()).map(str::to_owned);
    let auth = match hop.auth {
        SshAuth::Password => HopAuth::Password(secret),
        SshAuth::Key => {
            let path = hop
                .key_file
                .as_deref()
                .map(str::trim)
                .filter(|p| !p.is_empty())
                .ok_or_else(|| DbError::config(tr!(CONNECT_CHOOSE_PRIVATE_KEY_FILE_WHAT, what)))?;
            HopAuth::Key {
                path: expand_tilde(path),
                passphrase: secret,
            }
        }
        SshAuth::Agent => HopAuth::Agent {
            socket: ssh_config.identity_agent_for(host).map(Into::into),
        },
    };
    Ok(HopSpec {
        host: host.to_owned(),
        port: hop.port.filter(|p| *p > 0).unwrap_or(22),
        user: Some(hop.user.trim())
            .filter(|u| !u.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(local_user),
        auth,
    })
}

/// The SSH hops of `cfg` with their secrets.
pub fn ssh_chain(cfg: &ConnectionConfig, creds: &Credentials) -> DbResult<ChainSpec> {
    let ssh = cfg
        .ssh_tunnel()
        .ok_or_else(|| DbError::config(trs!(CONNECT_CONNECTION_DOESNT_USE_SSH_TUNNEL)))?;
    let ssh_config = SshConfigFile::load(&default_path());
    let mut hops = Vec::new();
    for (i, jump) in ssh.jumps.iter().enumerate() {
        let secret = creds.jumps.get(i).and_then(|s| s.as_deref());
        hops.push(hop_spec(
            jump,
            secret,
            &tr!(CONNECT_JUMP_HOST_NUMBER, number = i + 1),
            &ssh_config,
        )?);
    }
    hops.push(hop_spec(
        &ssh.server,
        creds.ssh.as_deref(),
        trs!(CONNECT_SSH_SERVER),
        &ssh_config,
    )?);
    Ok(ChainSpec {
        hops,
        connect_timeout: cfg.connect_timeout(),
        keepalive: std::time::Duration::from_secs(
            ssh.keepalive_secs.filter(|s| *s > 0).unwrap_or(15).into(),
        ),
    })
}

/// Default port of each network database.
pub fn default_port(kind: DbKind) -> u16 {
    match kind {
        DbKind::Postgres => crate::drivers::postgres::DEFAULT_PORT,
        DbKind::Mysql => crate::drivers::mysql::DEFAULT_PORT,
        DbKind::Mongodb => crate::drivers::mongodb::DEFAULT_PORT,
        DbKind::Redis => crate::drivers::redis::DEFAULT_PORT,
        DbKind::Sqlite => 0,
    }
}

/// Whether MongoDB / Redis use TLS (`disable` / `prefer` = no).
pub fn direct_tls_on(cfg: &ConnectionConfig) -> bool {
    matches!(
        cfg.ssl_mode,
        Some(SslMode::Require | SslMode::VerifyCa | SslMode::VerifyFull)
    )
}

/// The SSH servers on the way to the database, in order: `user@host:port`.
pub fn ssh_way(cfg: &ConnectionConfig) -> Vec<String> {
    cfg.ssh_tunnel()
        .into_iter()
        .flat_map(|s| s.hops())
        .map(|h| {
            let user = Some(h.user.trim()).filter(|u| !u.is_empty()).map(str::to_owned).unwrap_or_else(local_user);
            format!("{user}@{}:{}", h.host.trim(), h.port.filter(|p| *p > 0).unwrap_or(22))
        })
        .collect()
}

/// The way a profile's tunnel goes ([`Route`]). How the tunnel does TLS for MongoDB is part of it:
/// one that doesn't check the certificate is not one that does.
pub fn route(cfg: &ConnectionConfig) -> DbResult<Route> {
    let mut way = ssh_way(cfg);
    let (host, port, uri_tls) = target_address(cfg)?;
    way.push(format!("{host}:{port}"));
    if cfg.kind == DbKind::Mongodb {
        way.push(format!("{uri_tls} {:?} {:?}", cfg.ssl_mode, cfg.tls));
    }
    Ok(Route(way))
}

/// The database's host and port as the SSH server sees them, and whether a MongoDB connection
/// string asks for TLS.
fn target_address(cfg: &ConnectionConfig) -> DbResult<(String, u16, bool)> {
    Ok(match (
        cfg.kind,
        cfg.uri.as_deref().filter(|u| !u.trim().is_empty()),
    ) {
        (DbKind::Mongodb, Some(uri)) => mongodb::tunnel_host(uri)?,
        // Cluster / sentinel: the tunnel's local port leads to the first node; the driver opens
        // a channel of its own to every other node (`Endpoint::tunnel`).
        (DbKind::Redis, _) if cfg.redis_topology().is_some() => {
            let (h, p) = first_redis_node(cfg)?;
            (h, p, false)
        }
        _ => {
            let host = cfg
                .host
                .as_deref()
                .map(str::trim)
                .filter(|h| !h.is_empty())
                .unwrap_or("localhost")
                .to_owned();
            (host, cfg.port.unwrap_or(default_port(cfg.kind)), false)
        }
    })
}

/// The database as the SSH server sees it. MongoDB with TLS gets its TLS done here.
pub fn tunnel_target(cfg: &ConnectionConfig, creds: &Credentials) -> DbResult<TunnelTarget> {
    let (host, port, uri_tls) = target_address(cfg)?;
    let tls = if cfg.kind == DbKind::Mongodb && (direct_tls_on(cfg) || uri_tls) {
        let files = cfg.tls_files();
        let mode = match cfg.ssl_mode {
            Some(SslMode::Require) => SslMode::Require,
            Some(SslMode::VerifyCa) => SslMode::VerifyCa,
            _ => SslMode::VerifyFull,
        };
        let settings = tls::TlsSettings {
            kind: DbKind::Mongodb,
            mode,
            files: &files,
            key_passphrase: creds.tls_passphrase.as_deref(),
        };
        Some(TlsWrap {
            config: tls::client_config(settings)?,
            server_name: host.clone(),
            mode,
            files: files.clone(),
        })
    } else {
        None
    };
    Ok(TunnelTarget { host, port, tls })
}

/// The first cluster seed / sentinel of a Redis profile.
fn first_redis_node(cfg: &ConnectionConfig) -> DbResult<(String, u16)> {
    let topo = cfg
        .redis_topology()
        .ok_or_else(|| DbError::internal(trs!(CONNECT_NOT_REDIS_CLUSTER_SENTINEL_CONNECTION)))?;
    let nodes = topo.addresses().map_err(DbError::config)?;
    Ok(nodes[0].clone())
}

fn endpoint(t: &Arc<Tunnel>, cfg: &ConnectionConfig) -> Endpoint {
    Endpoint {
        host: "127.0.0.1".into(),
        port: t.local_port(),
        tls_in_tunnel: cfg.kind == DbKind::Mongodb && t.wraps_tls(),
        tunnel: Some(t.clone()),
    }
}

/// Opens a driver connection of a saved profile, through its SSH tunnel when it has one.
pub async fn open(
    cfg: &ConnectionConfig,
    database: Option<&str>,
    creds: &Credentials,
    tunnels: &TunnelManager,
) -> DbResult<AnyConnection> {
    open_with(cfg, database, creds, tunnels, false).await
}

/// [`open`] for a table tab that edits rows: `found_rows` see [`ConnectParams::found_rows`].
pub async fn open_with(
    cfg: &ConnectionConfig,
    database: Option<&str>,
    creds: &Credentials,
    tunnels: &TunnelManager,
    found_rows: bool,
) -> DbResult<AnyConnection> {
    let tunnel = match cfg.ssh_tunnel() {
        Some(_) => Some(
            tunnels
                .ensure(&cfg.id, route(cfg)?, || {
                    Ok((ssh_chain(cfg, creds)?, tunnel_target(cfg, creds)?))
                })
                .await?,
        ),
        None => None,
    };
    let params = ConnectParams {
        config: cfg,
        password: creds.password.as_deref(),
        database,
        endpoint: tunnel.as_ref().map(|t| endpoint(t, cfg)),
        tls_passphrase: creds.tls_passphrase.as_deref(),
        found_rows,
        sentinel_password: creds.sentinel_password.as_deref(),
    };
    match driver_for(cfg.kind).connect(params).await {
        Ok(c) => Ok(c),
        Err(e) => {
            let e = tunnel
                .as_deref()
                .and_then(Tunnel::take_recent_error)
                .unwrap_or(e);
            Err(friendly(cfg, e))
        }
    }
}

// ---------------------------------------------------------------------------------------
// Test
// ---------------------------------------------------------------------------------------

fn ms(t: Instant) -> f64 {
    t.elapsed().as_secs_f64() * 1000.0
}

/// Runs every step and reports each one. Never fails as a whole: problems are in the report.
pub async fn test(cfg: &ConnectionConfig, creds: &Credentials, env: &Arc<SshEnv>) -> TestReport {
    let started = Instant::now();
    let mut stages = Vec::new();
    let result = test_steps(cfg, creds, env, &mut stages).await;
    if result.is_err() {
        add_skipped(cfg, &mut stages);
    }
    let elapsed_ms = ms(started);
    match result {
        Ok(version) => TestReport {
            ok: true,
            stages,
            server_version: Some(version),
            elapsed_ms,
            error: None,
        },
        Err(e) => TestReport {
            ok: false,
            stages,
            server_version: None,
            elapsed_ms,
            error: Some(e),
        },
    }
}

/// After a failure: the steps that were never reached, so the UI always shows the whole path.
fn add_skipped(cfg: &ConnectionConfig, stages: &mut Vec<Stage>) {
    if cfg.kind == DbKind::Sqlite {
        return;
    }
    let mut keys = Vec::new();
    if cfg.ssh_tunnel().is_some() {
        keys.extend([
            (
                StageKey::SshConnect,
                trs!(CONNECT_SSH_CONNECTION).to_owned(),
            ),
            (
                StageKey::SshAuth,
                trs!(CONNECT_SSH_AUTHENTICATION).to_owned(),
            ),
            (StageKey::Tunnel, trs!(CONNECT_TUNNEL).to_owned()),
        ]);
    }
    let target = match tcp_probe_target(cfg) {
        // Cluster / sentinel: says what the address is ("集群节点 …", "哨兵 …").
        Some(_) if cfg.redis_topology().is_some() => {
            let mut label = ConnectParams::new(cfg, None, None).target(0);
            if cfg.ssh_tunnel().is_some() {
                label.push_str(trs!(CONNECT_VIA_SSH_TUNNEL));
            }
            label
        }
        Some((h, p)) if cfg.ssh_tunnel().is_some() => tr!(CONNECT_H_P_VIA_SSH_TUNNEL, h, p),
        Some((h, p)) => format!("{h}:{p}"),
        None => String::new(),
    };
    keys.push((
        StageKey::DbConnect,
        tr!(CONNECT_DATABASE_CONNECTION_TARGET, target)
            .trim_end()
            .to_owned(),
    ));
    keys.push((
        StageKey::DbAuth,
        trs!(CONNECT_DATABASE_AUTHENTICATION).to_owned(),
    ));
    for (key, label) in keys {
        if !stages.iter().any(|s| s.key == key) {
            stages.push(Stage::skipped(key, label));
        }
    }
}

async fn test_steps(
    cfg: &ConnectionConfig,
    creds: &Credentials,
    env: &Arc<SshEnv>,
    stages: &mut Vec<Stage>,
) -> DbResult<String> {
    let tunnel = match cfg.ssh_tunnel() {
        Some(_) => {
            let spec = ssh_chain(cfg, creds)?;
            let target = tunnel_target(cfg, creds)?;
            Some(Tunnel::start("test", spec, target, env.clone(), None, stages).await?)
        }
        None => None,
    };
    let result = test_database(cfg, creds, tunnel.as_ref(), stages).await;
    if let Some(t) = tunnel {
        t.shutdown().await;
    }
    result
}

async fn test_database(
    cfg: &ConnectionConfig,
    creds: &Credentials,
    tunnel: Option<&Arc<Tunnel>>,
    stages: &mut Vec<Stage>,
) -> DbResult<String> {
    let params = ConnectParams {
        config: cfg,
        password: creds.password.as_deref(),
        database: None,
        endpoint: tunnel.map(|t| endpoint(t, cfg)),
        tls_passphrase: creds.tls_passphrase.as_deref(),
        found_rows: false,
        sentinel_password: creds.sentinel_password.as_deref(),
    };
    let driver = driver_for(cfg.kind);
    if cfg.kind == DbKind::Sqlite {
        let t = Instant::now();
        return match driver.test_connection(params).await {
            Ok(v) => {
                stages.push(Stage::ok(
                    StageKey::DbConnect,
                    trs!(CONNECT_OPEN_DATABASE_FILE).into(),
                    ms(t),
                ));
                Ok(v)
            }
            Err(e) => {
                stages.push(Stage::failed(
                    StageKey::DbConnect,
                    trs!(CONNECT_OPEN_DATABASE_FILE).into(),
                    ms(t),
                    &e,
                ));
                Err(e)
            }
        };
    }

    let port = default_port(cfg.kind);
    let connect_label = tr!(CONNECT_DATABASE_CONNECTION_PARAMS, params = params.target(port));
    let auth_label = trs!(CONNECT_DATABASE_AUTHENTICATION).to_owned();
    // TCP (direct) or a channel through the SSH server (tunnel) to the database.
    let t0 = Instant::now();
    let reach = match tunnel {
        Some(t) => t.probe().await,
        None => match tcp_probe_target(cfg) {
            Some((host, p)) => tcp_probe(&host, p, cfg).await,
            None => Ok(()), // mongodb+srv / several hosts: the driver resolves them
        },
    };
    let connect_ms = ms(t0);
    if let Err(e) = reach {
        stages.push(Stage::failed(
            StageKey::DbConnect,
            connect_label,
            connect_ms,
            &e,
        ));
        stages.push(Stage::skipped(StageKey::DbAuth, auth_label));
        return Err(e);
    }

    // TLS + login + server version.
    let t1 = Instant::now();
    match driver.test_connection(params).await {
        Ok(version) => {
            stages.push(Stage::ok(StageKey::DbConnect, connect_label, connect_ms));
            let mut auth = Stage::ok(StageKey::DbAuth, auth_label, ms(t1));
            if tls_in_use(cfg) {
                auth.detail = Some(trs!(CONNECT_INCLUDING_TLS_HANDSHAKE).into());
            }
            stages.push(auth);
            Ok(version)
        }
        Err(e) => {
            let e = tunnel.and_then(|t| t.take_recent_error()).unwrap_or(e);
            let e = friendly(cfg, e);
            if server_answered(&e) {
                stages.push(Stage::ok(StageKey::DbConnect, connect_label, connect_ms));
                stages.push(Stage::failed(StageKey::DbAuth, auth_label, ms(t1), &e));
            } else {
                stages.push(Stage::failed(
                    StageKey::DbConnect,
                    connect_label,
                    connect_ms + ms(t1),
                    &e,
                ));
                stages.push(Stage::skipped(StageKey::DbAuth, auth_label));
            }
            Err(e)
        }
    }
}

pub fn tls_in_use(cfg: &ConnectionConfig) -> bool {
    match cfg.kind {
        DbKind::Mongodb | DbKind::Redis => direct_tls_on(cfg),
        DbKind::Postgres | DbKind::Mysql => !matches!(cfg.ssl_mode, Some(SslMode::Disable)),
        DbKind::Sqlite => false,
    }
}

fn tcp_probe_target(cfg: &ConnectionConfig) -> Option<(String, u16)> {
    if cfg.redis_topology().is_some() {
        return first_redis_node(cfg).ok();
    }
    if cfg.kind == DbKind::Mongodb {
        if let Some(uri) = cfg.uri.as_deref().filter(|u| !u.trim().is_empty()) {
            return mongodb::tunnel_host(uri).ok().map(|(h, p, _)| (h, p));
        }
    }
    let host = cfg
        .host
        .as_deref()
        .map(str::trim)
        .filter(|h| !h.is_empty())
        .unwrap_or("localhost")
        .to_owned();
    Some((host, cfg.port.unwrap_or(default_port(cfg.kind))))
}

async fn tcp_probe(host: &str, port: u16, cfg: &ConnectionConfig) -> DbResult<()> {
    let timeout = cfg.connect_timeout();
    match tokio::time::timeout(timeout, crate::net::connect(host, port)).await {
        Ok(Ok(_)) => Ok(()),
        Ok(Err(e)) => {
            use std::io::ErrorKind as K;
            let what = match e.kind() {
                K::ConnectionRefused => {
                    trs!(CONNECT_CONNECTION_REFUSED_WRONG_PORT_DATABASE).to_owned()
                }
                _ if e.to_string().contains("lookup") || e.to_string().contains("nodename") => {
                    trs!(CONNECT_HOST_NAME_NOT_FOUND_DNS).to_owned()
                }
                _ => e.to_string(),
            };
            Err(
                DbError::connection(tr!(CONNECT_CANT_REACH_HOST_PORT_WHAT, host, port, what))
                    .with_detail(e.to_string()),
            )
        }
        Err(_) => Err(DbError::connection(tr!(
            CONNECT_CONNECTING_HOST_PORT_TIMED_OUT,
            host,
            port,
            timeout = timeout.as_secs()
        ))),
    }
}

/// The server answered (wrong password, unknown database…), so the network part worked.
fn server_answered(e: &DbError) -> bool {
    let Some(code) = e.code.as_deref() else {
        return false;
    };
    !tls::is_tls_code(Some(code))
        && !crate::ssh::is_ssh_code(Some(code))
        && code != "NO_SSL"
        && code != crate::error::CONNECTION_LOST
        && e.kind != ErrorKind::Config
}

/// Says the common login failures in words; keeps the server's own text as detail.
pub fn friendly(cfg: &ConnectionConfig, mut e: DbError) -> DbError {
    let code = e.code.clone().unwrap_or_default();
    let original = e.message.clone();
    let has_client_cert = cfg.tls.as_ref().is_some_and(|t| t.cert_file.is_some());
    let replace = |e: &mut DbError, msg: &str, hint: Option<&str>| {
        if e.detail.is_none() {
            e.detail = Some(original.clone());
        }
        e.message = msg.to_owned();
        if let Some(h) = hint {
            e.hint = Some(h.to_owned());
        }
    };
    match cfg.kind {
        DbKind::Postgres => match code.as_str() {
            "28P01" => replace(
                &mut e,
                trs!(CONNECT_WRONG_DATABASE_PASSWORD),
                Some(trs!(CONNECT_CHECK_USER_NAME_PASSWORD_UNDER_GENERAL)),
            ),
            "28000" if original.contains("certificate") => replace(
                &mut e,
                trs!(CONNECT_SERVER_REQUIRES_CLIENT_CERTIFICATE_USER),
                Some(if has_client_cert {
                    trs!(CONNECT_SERVER_DOESNT_ACCEPT_CERTIFICATE_CN)
                } else {
                    trs!(CONNECT_CHOOSE_CLIENT_CERTIFICATE_PRIVATE_KEY)
                }),
            ),
            "28000" if original.contains("pg_hba.conf") => replace(
                &mut e,
                trs!(CONNECT_SERVER_DOESNT_ALLOW_USER_CONNECT),
                Some(trs!(CONNECT_ASK_ADMINISTRATOR_ALLOW_PG_HBA)),
            ),
            "3D000" => replace(&mut e, trs!(CONNECT_DATABASE_DOESNT_EXIST), None),
            _ => {}
        },
        DbKind::Mysql => match code.split(' ').next().unwrap_or("") {
            "1045" => replace(
                &mut e,
                trs!(CONNECT_WRONG_DATABASE_USER_NAME_PASSWORD),
                Some(if has_client_cert {
                    trs!(CONNECT_CHECK_USER_NAME_PASSWORD_UNDER_GENERAL)
                } else {
                    trs!(CONNECT_CHECK_USER_NAME_PASSWORD_UNDER)
                }),
            ),
            "1049" => replace(&mut e, trs!(CONNECT_DATABASE_DOESNT_EXIST), None),
            "3159" => replace(
                &mut e,
                trs!(CONNECT_SERVER_REQUIRES_ENCRYPTED_CONNECTION),
                Some(trs!(CONNECT_SET_MODE_REQUIRED_HIGHER_SSL)),
            ),
            _ => {}
        },
        DbKind::Mongodb if code == mongodb::AUTH_FAILED_CODE => replace(
            &mut e,
            trs!(CONNECT_DATABASE_AUTHENTICATION_FAILED_WRONG_USER),
            Some(trs!(CONNECT_CHECK_USER_NAME_PASSWORD_AUTH)),
        ),
        DbKind::Redis => match code.as_str() {
            "WRONGPASS" => replace(
                &mut e,
                trs!(CONNECT_WRONG_DATABASE_PASSWORD_WRONG_ACL),
                None,
            ),
            "NOAUTH" => replace(
                &mut e,
                trs!(CONNECT_SERVER_REQUIRES_PASSWORD),
                Some(trs!(CONNECT_ENTER_PASSWORD_UNDER_GENERAL)),
            ),
            _ => {}
        },
        _ => {}
    }
    e
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::config::{Environment, SshConfig};

    fn cfg(kind: DbKind) -> ConnectionConfig {
        ConnectionConfig {
            id: "id".into(),
            name: "n".into(),
            kind,
            color: None,
            environment: Environment::Dev,
            host: Some("db.internal".into()),
            port: None,
            user: None,
            database: None,
            ssl_mode: None,
            save_password: true,
            show_system_databases: false,
            file_path: None,
            uri: None,
            auth_source: None,
            key_separator: None,
            ssh: Some(SshConfig {
                enabled: true,
                server: SshHop {
                    host: "gw".into(),
                    port: None,
                    user: "me".into(),
                    auth: SshAuth::Password,
                    key_file: None,
                },
                jumps: vec![SshHop {
                    host: "bastion".into(),
                    port: Some(2222),
                    user: "".into(),
                    auth: SshAuth::Key,
                    key_file: Some("~/k".into()),
                }],
                alias: None,
                keepalive_secs: None,
            }),
            tls: None,
            connect_timeout_secs: Some(3),
            manual_commit: None,
            transaction_pool: None,
            redis: None,
        }
    }

    #[test]
    fn chain_from_config() {
        let creds = Credentials {
            ssh: Some("pw".into()),
            jumps: vec![Some("phrase".into())],
            ..Default::default()
        };
        let chain = ssh_chain(&cfg(DbKind::Postgres), &creds).unwrap();
        assert_eq!(chain.hops.len(), 2);
        assert_eq!(chain.hops[0].host, "bastion");
        assert_eq!(chain.hops[0].port, 2222);
        assert_eq!(chain.hops[0].user, local_user());
        assert!(
            matches!(&chain.hops[0].auth, HopAuth::Key { path, passphrase }
            if !path.starts_with('~') && passphrase.as_deref() == Some("phrase"))
        );
        assert!(matches!(&chain.hops[1].auth, HopAuth::Password(Some(p)) if p == "pw"));
        assert_eq!(chain.hops[1].port, 22);
        assert_eq!(chain.connect_timeout.as_secs(), 3);

        let target = tunnel_target(&cfg(DbKind::Postgres), &creds).unwrap();
        assert_eq!((target.host.as_str(), target.port), ("db.internal", 5432));
        assert!(target.tls.is_none());

        let mut no_key = cfg(DbKind::Mysql);
        no_key.ssh.as_mut().unwrap().jumps[0].key_file = None;
        // (ChainSpec has no Debug on purpose: it holds secrets.)
        let err = ssh_chain(&no_key, &creds)
            .err()
            .expect("no key file is an error");
        assert!(err.message.contains("跳板机 1"));
    }

    #[test]
    fn auth_failures_in_words() {
        let mut e = DbError::connection("password authentication failed for user \"x\"");
        e.code = Some("28P01".into());
        let f = friendly(&cfg(DbKind::Postgres), e);
        assert_eq!(f.message, "数据库密码错误");
        assert!(f
            .detail
            .as_deref()
            .unwrap()
            .contains("password authentication failed"));
        assert!(server_answered(&f));

        let tls = DbError::connection("x").with_code(tls::code::UNKNOWN_CA);
        assert!(!server_answered(&tls));
        let ssh = DbError::connection("x").with_code(crate::ssh::code::AUTH);
        assert!(!server_answered(&ssh));
    }
}
