//! SSH sessions with russh, through zero or more jump hosts.
//!
//! Each hop is a full SSH session: the first over TCP, the next over a `direct-tcpip`
//! channel of the previous one (like `ssh -J`). Every hop's host key is checked against
//! `known_hosts` ([`super::known_hosts`]); every hop authenticates with a password
//! (keyboard-interactive as a fallback), a private key or ssh-agent.

use std::borrow::Cow;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use russh::client::{self, AuthResult, Handle, KeyboardInteractiveAuthResponse, Msg};
use russh::keys::agent::client::AgentClient;
use russh::keys::agent::AgentIdentity;
use russh::keys::ssh_key::{Algorithm, HashAlg, PublicKey};
use russh::keys::{PrivateKey, PrivateKeyWithHashAlg, PublicKeyOrCertificate};
use russh::{ChannelOpenFailure, ChannelStream, MethodKind};
use serde_json::json;
use tokio::sync::watch;

use super::known_hosts::{fingerprint, key_type, HostKeyStatus};
use super::{code, SshEnv};
use crate::connect::{Stage, StageKey};
use crate::error::{DbError, DbResult, ErrorKind};

/// How one hop authenticates, with its secret already looked up.
#[derive(Clone)]
pub enum HopAuth {
    Password(Option<String>),
    Key {
        path: String,
        passphrase: Option<String>,
    },
    /// `socket`: `IdentityAgent` from `~/.ssh/config`; `None` = `SSH_AUTH_SOCK`.
    Agent {
        socket: Option<PathBuf>,
    },
}

#[derive(Clone)]
pub struct HopSpec {
    pub host: String,
    pub port: u16,
    pub user: String,
    pub auth: HopAuth,
}

impl HopSpec {
    pub fn label(&self) -> String {
        let host = if self.host.contains(':') {
            format!("[{}]", self.host)
        } else {
            self.host.clone()
        };
        if self.port == 22 {
            format!("{}@{host}", self.user)
        } else {
            format!("{}@{host}:{}", self.user, self.port)
        }
    }
}

#[derive(Clone)]
pub struct ChainSpec {
    /// Jump hosts first, the tunnel's server last.
    pub hops: Vec<HopSpec>,
    pub connect_timeout: Duration,
    pub keepalive: Duration,
}

impl ChainSpec {
    /// `me@bastion → me@db-gw` for display.
    pub fn describe(&self) -> String {
        self.hops
            .iter()
            .map(HopSpec::label)
            .collect::<Vec<_>>()
            .join(" → ")
    }
}

/// A connected chain. Dropping it does not close it; call [`Session::close`].
pub struct Session {
    hops: Vec<Handle<Client>>,
    closed: watch::Receiver<bool>,
}

impl Session {
    pub fn is_closed(&self) -> bool {
        *self.closed.borrow() || self.hops.iter().any(|h| h.is_closed())
    }

    /// Resolves when any hop's session ends.
    pub async fn wait_closed(&self) {
        let mut rx = self.closed.clone();
        while !*rx.borrow_and_update() {
            if rx.changed().await.is_err() {
                return;
            }
        }
    }

    /// Opens a `direct-tcpip` channel from the last hop to `host:port`.
    pub async fn open_direct(&self, host: &str, port: u16) -> DbResult<ChannelStream<Msg>> {
        let last = self
            .hops
            .last()
            .ok_or_else(|| DbError::internal(trs!(SSH_SSH_SESSION_EMPTY)))?;
        let channel = last
            .channel_open_direct_tcpip(host, port.into(), "127.0.0.1", 0)
            .await
            .map_err(|e| channel_error(e, host, port))?;
        Ok(channel.into_stream())
    }

    /// Round trip to the last hop (keepalive with reply). `false` when it did not answer.
    pub async fn ping(&self, wait: Duration) -> bool {
        let Some(last) = self.hops.last() else {
            return false;
        };
        matches!(
            tokio::time::timeout(wait, last.send_ping()).await,
            Ok(Ok(()))
        ) && !self.is_closed()
    }

    pub async fn close(&self) {
        for h in self.hops.iter().rev() {
            let _ = h
                .disconnect(russh::Disconnect::ByApplication, "", "en")
                .await;
        }
    }
}

/// russh callbacks: host key check and "the session ended".
pub struct Client {
    env: Arc<SshEnv>,
    host: String,
    port: u16,
    verdict: Arc<Mutex<Option<(PublicKey, HostKeyStatus)>>>,
    closed: Arc<watch::Sender<bool>>,
}

impl client::Handler for Client {
    type Error = russh::Error;

    async fn check_server_key(
        &mut self,
        key: &PublicKeyOrCertificate,
    ) -> Result<bool, Self::Error> {
        let key = match key {
            PublicKeyOrCertificate::PublicKey { key, .. } => key.clone(),
            // Host certificates are not requested; judge the key inside like OpenSSH does
            // without a @cert-authority line.
            PublicKeyOrCertificate::Certificate(cert) => PublicKey::from(cert.public_key().clone()),
        };
        let status = self.env.known_hosts.check(&self.host, self.port, &key);
        let ok = matches!(status, HostKeyStatus::Known(_));
        *self.verdict.lock().unwrap_or_else(|e| e.into_inner()) = Some((key, status));
        Ok(ok)
    }

    async fn disconnected(
        &mut self,
        reason: client::DisconnectReason<Self::Error>,
    ) -> Result<(), Self::Error> {
        let _ = self.closed.send(true);
        match reason {
            client::DisconnectReason::ReceivedDisconnect(_) => Ok(()),
            client::DisconnectReason::Error(e) => Err(e),
        }
    }
}

/// russh's algorithm name → the key type known_hosts uses (all RSA signatures are `ssh-rsa`).
fn alg_key_type(a: &Algorithm) -> &str {
    match a {
        Algorithm::Rsa { .. } => "ssh-rsa",
        other => other.as_str(),
    }
}

fn russh_config(spec: &ChainSpec, known_types: &[String]) -> client::Config {
    let mut preferred = russh::Preferred::default();
    if !known_types.is_empty() {
        // Ask for a host key type we already know first (like OpenSSH), so a host recorded
        // with its RSA key is not reported as unknown because it also has an Ed25519 key.
        let mut keys = preferred.key.to_vec();
        keys.sort_by_key(|a| {
            known_types
                .iter()
                .position(|t| t == alg_key_type(a))
                .unwrap_or(usize::MAX)
        });
        preferred.key = Cow::Owned(keys);
    }
    client::Config {
        keepalive_interval: Some(spec.keepalive),
        keepalive_max: 3,
        inactivity_timeout: None,
        nodelay: true,
        preferred,
        ..Default::default()
    }
}

fn elapsed_ms(t: Instant) -> f64 {
    t.elapsed().as_secs_f64() * 1000.0
}

/// Connects every hop of `spec`, recording a "connect" and an "authenticate" stage per hop.
pub async fn connect(
    spec: &ChainSpec,
    env: &Arc<SshEnv>,
    stages: &mut Vec<Stage>,
) -> DbResult<Session> {
    if spec.hops.is_empty() {
        return Err(DbError::config(trs!(SSH_NO_SSH_SERVER_FILLED)));
    }
    let (closed_tx, closed_rx) = watch::channel(false);
    let closed_tx = Arc::new(closed_tx);
    let mut hops: Vec<Handle<Client>> = Vec::new();
    let many = spec.hops.len() > 1;
    for (i, hop) in spec.hops.iter().enumerate() {
        let label = hop.label();
        let role = if !many {
            String::new()
        } else if i + 1 == spec.hops.len() {
            trs!(SSH_TARGET).to_owned()
        } else {
            tr!(SSH_JUMP_HOST_NUMBER, number = i + 1)
        };

        // Connect + host key.
        let started = Instant::now();
        let verdict = Arc::new(Mutex::new(None));
        let handler = Client {
            env: env.clone(),
            host: hop.host.clone(),
            port: hop.port,
            verdict: verdict.clone(),
            closed: closed_tx.clone(),
        };
        let config = Arc::new(russh_config(
            spec,
            &env.known_hosts.known_types(&hop.host, hop.port),
        ));
        let connected = tokio::time::timeout(spec.connect_timeout, async {
            match hops.last() {
                None => {
                    let tcp = crate::net::connect(&hop.host, hop.port)
                        .await
                        .map_err(|e| tcp_error(e, hop))?;
                    let _ = tcp.set_nodelay(true);
                    client::connect_stream(config, tcp, handler)
                        .await
                        .map_err(|e| handshake_error(e, hop))
                }
                Some(prev) => {
                    let ch = prev
                        .channel_open_direct_tcpip(
                            hop.host.as_str(),
                            hop.port.into(),
                            "127.0.0.1",
                            0,
                        )
                        .await
                        .map_err(|e| {
                            let mut err = channel_error(e, &hop.host, hop.port);
                            err.message = tr!(SSH_JUMP_HOST_MESSAGE, message = err.message);
                            err
                        })?;
                    client::connect_stream(config, ch.into_stream(), handler)
                        .await
                        .map_err(|e| handshake_error(e, hop))
                }
            }
        })
        .await
        .unwrap_or_else(|_| {
            Err(DbError::connection(tr!(
                SSH_CONNECTING_SSH_SERVER_HOP_TIMED,
                hop = hop.label(),
                connect_timeout = spec.connect_timeout.as_secs()
            ))
            .with_code(code::CONNECT))
        });
        // A host key problem shows up as a failed handshake; say what it really was.
        let host_key = verdict.lock().unwrap_or_else(|e| e.into_inner()).take();
        let connected = match (connected, host_key) {
            (Err(_), Some((key, status))) if !matches!(status, HostKeyStatus::Known(_)) => {
                Err(host_key_error(env, hop, &key, status))
            }
            (other, _) => other,
        };
        let mut handle = match connected {
            Ok(h) => {
                stages.push(Stage::ok(
                    StageKey::SshConnect,
                    tr!(SSH_SSH_CONNECTION_LABEL_ROLE, label, role),
                    elapsed_ms(started),
                ));
                h
            }
            Err(e) => {
                stages.push(Stage::failed(
                    StageKey::SshConnect,
                    tr!(SSH_SSH_CONNECTION_LABEL_ROLE, label, role),
                    elapsed_ms(started),
                    &e,
                ));
                close_all(&hops).await;
                return Err(e);
            }
        };

        // Authenticate.
        let started = Instant::now();
        let auth = tokio::time::timeout(
            spec.connect_timeout + Duration::from_secs(20),
            authenticate(&mut handle, hop),
        )
        .await
        .unwrap_or_else(|_| {
            Err(
                DbError::connection(tr!(SSH_SSH_AUTHENTICATION_TIMED_OUT_HOP, hop = hop.label()))
                    .with_code(code::AUTH),
            )
        });
        match auth {
            Ok(()) => {
                stages.push(Stage::ok(
                    StageKey::SshAuth,
                    tr!(SSH_SSH_AUTHENTICATION_LABEL_ROLE, label, role),
                    elapsed_ms(started),
                ));
                hops.push(handle);
            }
            Err(e) => {
                stages.push(Stage::failed(
                    StageKey::SshAuth,
                    tr!(SSH_SSH_AUTHENTICATION_LABEL_ROLE, label, role),
                    elapsed_ms(started),
                    &e,
                ));
                let _ = handle
                    .disconnect(russh::Disconnect::ByApplication, "", "en")
                    .await;
                close_all(&hops).await;
                return Err(e);
            }
        }
    }
    Ok(Session {
        hops,
        closed: closed_rx,
    })
}

async fn close_all(hops: &[Handle<Client>]) {
    for h in hops.iter().rev() {
        let _ = h
            .disconnect(russh::Disconnect::ByApplication, "", "en")
            .await;
    }
}

fn host_key_error(env: &SshEnv, hop: &HopSpec, key: &PublicKey, status: HostKeyStatus) -> DbError {
    let fp = fingerprint(key);
    let kt = key_type(key);
    match status {
        HostKeyStatus::Unknown { other_types } => {
            let token = env.remember_pending(&hop.host, hop.port, key.clone());
            let mut e =
                DbError::connection(tr!(SSH_FIRST_CONNECTION_SSH_SERVER_HOP, hop = hop.label()))
                    .with_detail(format!("{kt} {fp}"))
                    .with_code(code::HOST_KEY_UNKNOWN);
            e.data = Some(Box::new(json!({
                "host": hop.host,
                "port": hop.port,
                "keyType": kt,
                "fingerprint": fp,
                "token": token,
                "otherKnownTypes": other_types,
                "appKnownHosts": env.known_hosts.app_file.display().to_string(),
            })));
            e
        }
        HostKeyStatus::Changed {
            recorded,
            recorded_fingerprint,
        } => {
            let mut e = DbError::connection(tr!(SSH_HOST_KEY_SSH_SERVER_HOP_DOESNT, hop = hop.label()))
                .with_detail(tr!(
                    SSH_SERVER_PRESENTED_KT_FP_BUT,
                    kt,
                    fp,
                    file = recorded.file.display(),
                    line = recorded.line,
                    recorded_fingerprint
                ))
                .with_hint(trs!(SSH_SOMEONE_MAY_INTERCEPTING_CONNECTION_MAN))
                .with_code(code::HOST_KEY_CHANGED);
            e.data = Some(Box::new(json!({
                "host": hop.host,
                "port": hop.port,
                "keyType": kt,
                "fingerprint": fp,
                "recordedFingerprint": recorded_fingerprint,
                "file": recorded.file.display().to_string(),
                "line": recorded.line,
                // Only the app's own file can be edited from the app (settings).
                "appFile": recorded.file == env.known_hosts.app_file,
            })));
            e
        }
        HostKeyStatus::Revoked(loc) => {
            let mut e = DbError::connection(tr!(SSH_HOST_KEY_SSH_SERVER_HOP, hop = hop.label()))
                .with_detail(tr!(
                    SSH_KT_FP_FILE_LINE,
                    kt,
                    fp,
                    file = loc.file.display(),
                    line = loc.line
                ))
                .with_code(code::HOST_KEY_CHANGED);
            e.data = Some(Box::new(json!({
                "host": hop.host,
                "port": hop.port,
                "keyType": kt,
                "fingerprint": fp,
                "revoked": true,
                "file": loc.file.display().to_string(),
                "line": loc.line,
                "appFile": loc.file == env.known_hosts.app_file,
            })));
            e
        }
        HostKeyStatus::Known(_) => {
            DbError::connection(trs!(SSH_SSH_HANDSHAKE_FAILED)).with_code(code::CONNECT)
        }
    }
}

fn tcp_error(e: std::io::Error, hop: &HopSpec) -> DbError {
    use std::io::ErrorKind as K;
    let what = match e.kind() {
        K::ConnectionRefused => trs!(SSH_CONNECTION_REFUSED_WRONG_PORT_SSHD).to_owned(),
        K::TimedOut => trs!(SSH_CONNECTION_TIMED_OUT).to_owned(),
        _ if e.to_string().contains("failed to lookup address")
            || e.to_string().contains("nodename nor servname") =>
        {
            trs!(SSH_HOST_NAME_NOT_FOUND_DNS).to_owned()
        }
        _ => e.to_string(),
    };
    DbError::connection(tr!(
        SSH_CANT_REACH_SSH_SERVER_HOST,
        host = hop.host,
        port = hop.port,
        what
    ))
    .with_detail(e.to_string())
    .with_code(code::CONNECT)
}

fn handshake_error(e: russh::Error, hop: &HopSpec) -> DbError {
    use russh::Error as E;
    let what = match &e {
        E::Version => trs!(SSH_OTHER_SIDE_ISNT_SSH_SERVER).to_owned(),
        E::NoCommonAlgo { .. } => trs!(SSH_NO_ENCRYPTION_ALGORITHM_SUPPORTED_BOTH).to_owned(),
        E::HUP | E::Disconnect | E::IO(_) => {
            trs!(SSH_SERVER_DISCONNECTED_DURING_HANDSHAKE).to_owned()
        }
        E::WrongServerSig => trs!(SSH_SERVER_SIGNATURE_VERIFICATION_FAILED).to_owned(),
        _ => e.to_string(),
    };
    DbError::connection(tr!(
        SSH_SSH_HANDSHAKE_FAILED_HOP_WHAT,
        hop = hop.label(),
        what
    ))
    .with_detail(e.to_string())
    .with_code(code::CONNECT)
}

/// Error of a failed `direct-tcpip` channel: the SSH server could not reach `host:port`.
pub fn channel_error(e: russh::Error, host: &str, port: u16) -> DbError {
    match e {
        russh::Error::ChannelOpenFailure(f) => {
            let (what, hint) = match &f {
                ChannelOpenFailure::ConnectFailed => (
                    tr!(SSH_SSH_SERVER_CANT_REACH_HOST, host, port),
                    trs!(SSH_SEEN_SSH_SERVER_ADDRESS_REFUSES),
                ),
                ChannelOpenFailure::AdministrativelyProhibited => (
                    tr!(SSH_SSH_SERVER_DOESNT_ALLOW_FORWARDING, host, port),
                    trs!(SSH_SERVER_HAS_PORT_FORWARDING_OFF),
                ),
                _ => (tr!(SSH_SSH_SERVER_CANT_OPEN_CHANNEL, host, port), ""),
            };
            let mut err = DbError::connection(what)
                .with_detail(format!("{f:?}"))
                .with_code(code::TUNNEL);
            if !hint.is_empty() {
                err.hint = Some(hint.into());
            }
            err
        }
        other => DbError::connection(tr!(SSH_SSH_TUNNEL_DISCONNECTED_OTHER, other))
            .with_code(code::DISCONNECTED),
    }
}

fn auth_failed(message: impl Into<String>, hint: &str) -> DbError {
    DbError::new(ErrorKind::Connection, message)
        .with_hint(hint)
        .with_code(code::AUTH)
}

fn ssh_error(e: russh::Error) -> DbError {
    DbError::connection(tr!(SSH_CONNECTION_DROPPED_DURING_SSH_AUTHENTICATION, e))
        .with_code(code::DISCONNECTED)
}

async fn authenticate(h: &mut Handle<Client>, hop: &HopSpec) -> DbResult<()> {
    let user = hop.user.as_str();
    match &hop.auth {
        HopAuth::Password(None) => Err(auth_failed(
            tr!(SSH_SSH_AUTHENTICATION_FAILED_NO_PASSWORD, hop = hop.label()),
            trs!(SSH_FILL_PASSWORD_SSH_TAB),
        )),
        HopAuth::Password(Some(pw)) => {
            let r = h.authenticate_password(user, pw).await.map_err(ssh_error)?;
            let remaining = match r {
                AuthResult::Success => return Ok(()),
                AuthResult::Failure {
                    remaining_methods, ..
                } => remaining_methods,
            };
            if remaining.contains(&MethodKind::KeyboardInteractive)
                && keyboard_interactive(h, user, pw).await?
            {
                return Ok(());
            }
            if !remaining.contains(&MethodKind::Password)
                && !remaining.contains(&MethodKind::KeyboardInteractive)
            {
                return Err(auth_failed(
                    tr!(
                        SSH_SSH_AUTHENTICATION_FAILED_SERVER_DOESNT_ALLOW,
                        hop = hop.label()
                    ),
                    trs!(SSH_USE_PRIVATE_KEY_SSH_AGENT),
                ));
            }
            Err(auth_failed(
                tr!(SSH_SSH_AUTHENTICATION_FAILED_WRONG_USER, hop = hop.label()),
                trs!(SSH_CHECK_USER_NAME_PASSWORD_SSH),
            ))
        }
        HopAuth::Key { path, passphrase } => {
            let key = load_private_key(path, passphrase.as_deref())?;
            let hash = rsa_hash(h, &key).await?;
            let r = h
                .authenticate_publickey(user, PrivateKeyWithHashAlg::new(Arc::new(key), hash))
                .await
                .map_err(ssh_error)?;
            match r {
                AuthResult::Success => Ok(()),
                AuthResult::Failure { .. } => Err(auth_failed(
                    tr!(
                        SSH_SSH_AUTHENTICATION_FAILED_SERVER_DOESNT,
                        hop = hop.label()
                    ),
                    trs!(SSH_MAKE_SURE_MATCHING_PUBLIC_KEY_PUB),
                )),
            }
        }
        HopAuth::Agent { socket } => {
            let path = match socket.clone() {
                Some(p) => p,
                None => super::agent::socket().map(|(p, _)| p).ok_or_else(|| {
                    DbError::connection(trs!(SSH_SSH_AGENT_NOT_FOUND_NO))
                        .with_hint(super::agent::missing_hint())
                        .with_code(code::AGENT)
                })?,
            };
            let stream = crate::platform::ipc::connect_ssh_agent(&path).await.map_err(|e| {
                DbError::connection(tr!(SSH_CANT_CONNECT_SSH_AGENT_PATH, path = path.display()))
                    .with_detail(e.to_string())
                    .with_hint(super::agent::missing_hint())
                    .with_code(code::AGENT)
            })?;
            let mut agent = AgentClient::connect(stream);
            let ids = agent.request_identities().await.map_err(|e| {
                DbError::connection(trs!(SSH_SSH_AGENT_ISNT_RESPONDING))
                    .with_detail(e.to_string())
                    .with_code(code::AGENT)
            })?;
            let keys: Vec<PublicKey> = ids
                .into_iter()
                .filter_map(|id| match id {
                    AgentIdentity::PublicKey { key, .. } => Some(key),
                    _ => None,
                })
                .collect();
            if keys.is_empty() {
                return Err(DbError::connection(trs!(SSH_SSH_AGENT_HAS_NO_KEYS))
                    .with_hint(trs!(SSH_ADD_PRIVATE_KEY_SSH_ADD))
                    .with_code(code::AGENT));
            }
            // Servers allow about six attempts (MaxAuthTries).
            let tried = keys.len().min(5);
            for key in keys.into_iter().take(tried) {
                let hash = if key.algorithm().is_rsa() {
                    best_rsa_hash(h).await?
                } else {
                    None
                };
                match h
                    .authenticate_publickey_with(user, key, hash, &mut agent)
                    .await
                {
                    Ok(AuthResult::Success) => return Ok(()),
                    Ok(AuthResult::Failure { .. }) => continue,
                    Err(e) => {
                        return Err(DbError::connection(trs!(SSH_SSH_AGENT_SIGNING_FAILED))
                            .with_detail(format!("{e:?}"))
                            .with_code(code::AGENT))
                    }
                }
            }
            Err(auth_failed(
                tr!(
                    SSH_SSH_AUTHENTICATION_FAILED_SERVER_ACCEPTS,
                    tried,
                    hop = hop.label()
                ),
                trs!(SSH_MAKE_SURE_MATCHING_PUBLIC_KEY),
            ))
        }
    }
}

/// Answers keyboard-interactive prompts with the password (PAM-style servers).
async fn keyboard_interactive(
    h: &mut Handle<Client>,
    user: &str,
    password: &str,
) -> DbResult<bool> {
    let mut reply = h
        .authenticate_keyboard_interactive_start(user, None::<String>)
        .await
        .map_err(ssh_error)?;
    for _ in 0..5 {
        match reply {
            KeyboardInteractiveAuthResponse::Success => return Ok(true),
            KeyboardInteractiveAuthResponse::Failure { .. } => return Ok(false),
            KeyboardInteractiveAuthResponse::InfoRequest { prompts, .. } => {
                let answers = prompts
                    .iter()
                    .map(|p| {
                        if p.echo {
                            String::new()
                        } else {
                            password.to_owned()
                        }
                    })
                    .collect();
                reply = h
                    .authenticate_keyboard_interactive_respond(answers)
                    .await
                    .map_err(ssh_error)?;
            }
        }
    }
    Ok(false)
}

async fn best_rsa_hash(h: &Handle<Client>) -> DbResult<Option<HashAlg>> {
    // No server-sig-algs: try rsa-sha2-256 (every OpenSSH since 7.2 takes it).
    Ok(h.best_supported_rsa_hash()
        .await
        .map_err(ssh_error)?
        .unwrap_or(Some(HashAlg::Sha256)))
}

async fn rsa_hash(h: &Handle<Client>, key: &PrivateKey) -> DbResult<Option<HashAlg>> {
    if key.algorithm().is_rsa() {
        best_rsa_hash(h).await
    } else {
        Ok(None)
    }
}

/// Reads a private key: OpenSSH format or PEM (PKCS#1 RSA, PKCS#8, SEC1 EC), optionally
/// encrypted. Ed25519, ECDSA (P-256/384/521) and RSA.
pub fn load_private_key(path: &str, passphrase: Option<&str>) -> DbResult<PrivateKey> {
    let expanded = super::config::expand_tilde(path);
    let text = std::fs::read_to_string(&expanded).map_err(|e| {
        let msg = if e.kind() == std::io::ErrorKind::NotFound {
            tr!(SSH_PRIVATE_KEY_FILE_NOT_FOUND, path)
        } else {
            tr!(SSH_CANT_READ_PRIVATE_KEY_FILE, path, e)
        };
        DbError::config(msg).with_code(code::KEY_FILE)
    })?;
    let trimmed = text.trim_start();
    if trimmed.starts_with("ssh-")
        || trimmed.starts_with("ecdsa-")
        || trimmed.contains("PUBLIC KEY-----")
    {
        return Err(
            DbError::config(trs!(SSH_THATS_PUBLIC_KEY_FILE_CHOOSE)).with_code(code::KEY_FILE)
        );
    }
    let passphrase = passphrase.filter(|p| !p.is_empty());
    match russh::keys::decode_secret_key(&text, passphrase) {
        Ok(k) => Ok(k),
        Err(russh::keys::Error::KeyIsEncrypted) => {
            Err(DbError::config(trs!(SSH_PRIVATE_KEY_HAS_PASSPHRASE_FILL))
                .with_code(code::KEY_PASSPHRASE))
        }
        Err(e) if is_encrypted(&text) => {
            let msg = if passphrase.is_some() {
                trs!(SSH_WRONG_PRIVATE_KEY_PASSPHRASE)
            } else {
                trs!(SSH_PRIVATE_KEY_HAS_PASSPHRASE_FILL)
            };
            Err(DbError::config(msg)
                .with_detail(e.to_string())
                .with_code(code::KEY_PASSPHRASE))
        }
        Err(e) => Err(DbError::config(tr!(SSH_CANT_READ_PRIVATE_KEY_PATH, path))
            .with_detail(e.to_string())
            .with_hint(trs!(SSH_SUPPORTS_OPENSSH_FORMAT_PEM_RSA))
            .with_code(code::KEY_FILE)),
    }
}

/// Whether the key file is encrypted (OpenSSH `aes256-ctr` / `bcrypt`, PKCS#8, legacy PEM).
fn is_encrypted(text: &str) -> bool {
    if text.contains("ENCRYPTED") {
        return true;
    }
    // OpenSSH format: the cipher name is right after the magic in the base64 body.
    let body: String = text
        .lines()
        .filter(|l| !l.starts_with("-----"))
        .collect::<Vec<_>>()
        .join("");
    data_encoding::BASE64
        .decode(body.as_bytes())
        .ok()
        .is_some_and(|b| {
            b.starts_with(b"openssh-key-v1\0") && !b[15..].starts_with(b"\0\0\0\x04none")
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels() {
        let hop = HopSpec {
            host: "db.example.com".into(),
            port: 2222,
            user: "me".into(),
            auth: HopAuth::Password(None),
        };
        assert_eq!(hop.label(), "me@db.example.com:2222");
        let v6 = HopSpec {
            host: "::1".into(),
            port: 22,
            ..hop.clone()
        };
        assert_eq!(v6.label(), "me@[::1]");
    }

    #[test]
    fn rsa_algorithms_map_to_ssh_rsa() {
        assert_eq!(
            alg_key_type(&Algorithm::Rsa {
                hash: Some(HashAlg::Sha512)
            }),
            "ssh-rsa"
        );
        assert_eq!(alg_key_type(&Algorithm::Ed25519), "ssh-ed25519");
    }
}
