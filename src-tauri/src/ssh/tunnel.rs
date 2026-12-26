//! A local port forward over an SSH session: 127.0.0.1:<random> → SSH server → database.
//!
//! One [`Tunnel`] per saved connection; the metadata connection and every tab's session of
//! that connection go through the same local port and SSH session (one `direct-tcpip`
//! channel each).
//!
//! Keeping it alive:
//! - russh sends keepalives; a session that stops answering is closed.
//! - A monitor notices a closed session and reconnects with backoff, telling the UI
//!   (`TunnelEvent`). It also notices the Mac waking from sleep (wall clock jumped ahead of
//!   the monotonic clock) and pings right away instead of waiting for keepalives to time out.
//! - New connections through the tunnel reconnect it on demand; if that fails the database
//!   driver gets a clear "SSH 隧道断开，重连失败：…" instead of a bare EOF.
//!
//! MongoDB with TLS through a tunnel: the driver cannot verify a certificate against a name
//! other than the address it connects to, so the tunnel does the TLS handshake itself (with
//! the database host name) and the driver talks plain text to 127.0.0.1.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant, SystemTime};

use serde::Serialize;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;

use super::client::{self, ChainSpec, Session};
use super::{code, SshEnv};
use crate::connect::{Stage, StageKey};
use crate::drivers::DbKind;
use crate::error::{DbError, DbResult};
use crate::store::config::{SslMode, TlsFiles};
use crate::tls;

/// TLS done by the tunnel (MongoDB): config and the name to verify.
#[derive(Clone)]
pub struct TlsWrap {
    pub config: Arc<rustls::ClientConfig>,
    pub server_name: String,
    pub mode: SslMode,
    pub files: TlsFiles,
}

#[derive(Clone)]
pub struct TunnelTarget {
    /// The database as the SSH server sees it.
    pub host: String,
    pub port: u16,
    pub tls: Option<TlsWrap>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum TunnelState {
    Up,
    Reconnecting,
    Down,
    Closed,
}

/// Sent to the UI whenever a tunnel changes state.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TunnelEvent {
    pub conn_id: String,
    pub state: TunnelState,
    pub message: Option<String>,
    /// `127.0.0.1:52344 → me@bastion → me@db-gw → db:5432`
    pub chain: String,
    pub local_port: u16,
}

pub type Notifier = Arc<dyn Fn(TunnelEvent) + Send + Sync>;

pub trait Stream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Stream for T {}

/// How long a forwarding error is attached to the next driver error.
const RECENT: Duration = Duration::from_secs(15);
/// Reconnect delays after a dropped session; the last repeats.
const BACKOFF: [u64; 6] = [1, 2, 5, 10, 30, 60];

pub struct Tunnel {
    pub conn_id: String,
    spec: ChainSpec,
    target: TunnelTarget,
    env: Arc<SshEnv>,
    local_port: u16,
    session: tokio::sync::Mutex<Option<Arc<Session>>>,
    state: std::sync::Mutex<(TunnelState, Option<String>)>,
    recent_error: std::sync::Mutex<Option<(Instant, DbError)>>,
    notifier: Option<Notifier>,
    tasks: std::sync::Mutex<Vec<JoinHandle<()>>>,
    closed: AtomicBool,
}

impl Tunnel {
    /// Connects the SSH chain, opens the local port and checks that the SSH server reaches
    /// the database (one test channel). Records the stages for "test connection".
    pub async fn start(
        conn_id: &str,
        spec: ChainSpec,
        target: TunnelTarget,
        env: Arc<SshEnv>,
        notifier: Option<Notifier>,
        stages: &mut Vec<Stage>,
    ) -> DbResult<Arc<Tunnel>> {
        let session = client::connect(&spec, &env, stages).await?;
        let started = Instant::now();
        let listener = match TcpListener::bind(("127.0.0.1", 0)).await {
            Ok(l) => l,
            Err(e) => {
                session.close().await;
                let err = DbError::internal(tr!(SSH_CANT_OPEN_LOCAL_PORT_127_0, e));
                stages.push(Stage::failed(
                    StageKey::Tunnel,
                    trs!(SSH_TUNNEL).into(),
                    ms(started),
                    &err,
                ));
                return Err(err);
            }
        };
        let local_port = listener.local_addr().map(|a| a.port()).unwrap_or_default();
        let tunnel = Arc::new(Tunnel {
            conn_id: conn_id.to_owned(),
            spec,
            target,
            env,
            local_port,
            session: tokio::sync::Mutex::new(Some(Arc::new(session))),
            state: std::sync::Mutex::new((TunnelState::Up, None)),
            recent_error: std::sync::Mutex::new(None),
            notifier,
            tasks: std::sync::Mutex::new(Vec::new()),
            closed: AtomicBool::new(false),
        });
        let label = tr!(
            SSH_TUNNEL_127_0_1_LOCAL,
            local_port,
            host = tunnel.target.host,
            port = tunnel.target.port
        );
        if let Err(e) = tunnel.probe().await {
            stages.push(Stage::failed(StageKey::Tunnel, label, ms(started), &e));
            tunnel.shutdown().await;
            return Err(e);
        }
        stages.push(Stage::ok(StageKey::Tunnel, label, ms(started)));

        let weak = Arc::downgrade(&tunnel);
        let accept = crate::i18n::spawn(accept_loop(weak.clone(), listener));
        let monitor = crate::i18n::spawn(monitor(weak));
        tunnel
            .tasks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .extend([accept, monitor]);
        tunnel.set_state(TunnelState::Up, None);
        Ok(tunnel)
    }

    /// Where the driver connects: `127.0.0.1:<local port>`.
    pub fn local_port(&self) -> u16 {
        self.local_port
    }

    /// The tunnel does the TLS handshake (MongoDB); the driver must talk plain text.
    pub fn wraps_tls(&self) -> bool {
        self.target.tls.is_some()
    }

    pub fn chain(&self) -> String {
        format!(
            "127.0.0.1:{} → {} → {}:{}",
            self.local_port,
            self.spec.describe(),
            self.target.host,
            self.target.port
        )
    }

    pub fn state(&self) -> (TunnelState, Option<String>) {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// The current state as the UI sees it.
    pub fn event(&self) -> TunnelEvent {
        let (state, message) = self.state();
        TunnelEvent {
            conn_id: self.conn_id.clone(),
            state,
            message,
            chain: self.chain(),
            local_port: self.local_port,
        }
    }

    fn set_state(&self, state: TunnelState, message: Option<String>) {
        *self.state.lock().unwrap_or_else(|e| e.into_inner()) = (state, message.clone());
        if let Some(n) = &self.notifier {
            n(TunnelEvent {
                conn_id: self.conn_id.clone(),
                state,
                message,
                chain: self.chain(),
                local_port: self.local_port,
            });
        }
    }

    /// The live session, reconnecting when it dropped.
    pub async fn session(&self) -> DbResult<Arc<Session>> {
        let mut slot = self.session.lock().await;
        if let Some(s) = slot.as_ref() {
            if !s.is_closed() {
                return Ok(s.clone());
            }
        }
        if self.closed.load(Ordering::SeqCst) {
            return Err(
                DbError::connection(trs!(SSH_SSH_TUNNEL_CLOSED)).with_code(code::DISCONNECTED)
            );
        }
        let had_session = slot.take().is_some();
        if had_session {
            self.set_state(
                TunnelState::Reconnecting,
                Some(trs!(SSH_SSH_CONNECTION_DROPPED_RECONNECTING).into()),
            );
        }
        let mut stages = Vec::new();
        match client::connect(&self.spec, &self.env, &mut stages).await {
            Ok(s) => {
                let s = Arc::new(s);
                *slot = Some(s.clone());
                self.set_state(TunnelState::Up, None);
                Ok(s)
            }
            Err(e) => {
                let mut err = e;
                if had_session {
                    err.message = tr!(
                        SSH_SSH_TUNNEL_DROPPED_RECONNECTING_FAILED,
                        message = err.message
                    );
                }
                self.set_state(TunnelState::Down, Some(err.message.clone()));
                Err(err)
            }
        }
    }

    /// Opens a connection to the database through the SSH server (and TLS for MongoDB).
    async fn open_target(&self) -> DbResult<Box<dyn Stream>> {
        let session = self.session().await?;
        let channel = session
            .open_direct(&self.target.host, self.target.port)
            .await?;
        match &self.target.tls {
            None => Ok(Box::new(channel)),
            Some(w) => {
                let settings = tls::TlsSettings {
                    kind: DbKind::Mongodb, // only MongoDB has the tunnel do TLS
                    mode: w.mode,
                    files: &w.files,
                    key_passphrase: None,
                };
                let s = tls::connect(channel, &w.server_name, w.config.clone(), settings).await?;
                Ok(Box::new(s))
            }
        }
    }

    /// A channel from the SSH server to any `host:port` (Redis Cluster nodes and the
    /// master a sentinel names, which report addresses only the SSH server can reach).
    pub async fn open_to(&self, host: &str, port: u16) -> DbResult<Box<dyn Stream>> {
        let session = self.session().await?;
        let channel =
            tokio::time::timeout(self.spec.connect_timeout, session.open_direct(host, port))
                .await
                .map_err(|_| {
                    DbError::connection(tr!(SSH_SSH_SERVER_TIMED_OUT_CONNECTING, host, port))
                        .with_code(code::TUNNEL)
                })??;
        Ok(Box::new(channel))
    }

    /// One test channel to the database (and TLS handshake when the tunnel does TLS).
    pub async fn probe(&self) -> DbResult<()> {
        let stream = tokio::time::timeout(self.spec.connect_timeout, self.open_target())
            .await
            .map_err(|_| {
                DbError::connection(tr!(
                    SSH_SSH_SERVER_TIMED_OUT_CONNECTING,
                    host = self.target.host,
                    port = self.target.port
                ))
                .with_code(code::TUNNEL)
            })??;
        drop(stream);
        Ok(())
    }

    async fn forward(self: Arc<Self>, mut local: TcpStream) {
        let _ = local.set_nodelay(true);
        match self.open_target().await {
            Ok(mut remote) => {
                let _ = tokio::io::copy_bidirectional(&mut local, &mut remote).await;
            }
            Err(e) => {
                *self.recent_error.lock().unwrap_or_else(|e| e.into_inner()) =
                    Some((Instant::now(), e));
                // Dropping `local` closes it; the driver sees the connection end.
            }
        }
    }

    /// The forwarding error of the last few seconds, if any: the real reason behind a
    /// driver's "connection closed".
    pub fn take_recent_error(&self) -> Option<DbError> {
        let mut slot = self.recent_error.lock().unwrap_or_else(|e| e.into_inner());
        match slot.take() {
            Some((at, e)) if at.elapsed() < RECENT => Some(e),
            _ => None,
        }
    }

    pub async fn shutdown(&self) {
        if self.closed.swap(true, Ordering::SeqCst) {
            return;
        }
        let tasks: Vec<_> = self
            .tasks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain(..)
            .collect();
        for t in &tasks {
            t.abort();
        }
        // Wait until they are gone, so the local port is closed when this returns.
        // (Never called from these tasks themselves.)
        for t in tasks {
            let _ = t.await;
        }
        if let Some(s) = self.session.lock().await.take() {
            s.close().await;
        }
        self.set_state(TunnelState::Closed, None);
    }
}

fn ms(t: Instant) -> f64 {
    t.elapsed().as_secs_f64() * 1000.0
}

async fn accept_loop(tunnel: Weak<Tunnel>, listener: TcpListener) {
    loop {
        let Ok((sock, _)) = listener.accept().await else {
            tokio::time::sleep(Duration::from_millis(100)).await;
            continue;
        };
        let Some(t) = tunnel.upgrade() else {
            return;
        };
        crate::i18n::spawn(t.forward(sock));
    }
}

/// Watches the session: reconnects after it drops and checks it right after the Mac wakes.
async fn monitor(tunnel: Weak<Tunnel>) {
    let mut failures = 0usize;
    let mut wall = SystemTime::now();
    let mut mono = Instant::now();
    loop {
        let Some(t) = tunnel.upgrade() else {
            return;
        };
        if t.closed.load(Ordering::SeqCst) {
            return;
        }
        let current = t.session.lock().await.clone();
        match current {
            Some(s) if !s.is_closed() => {
                failures = 0;
                drop(t);
                tokio::select! {
                    _ = s.wait_closed() => {}
                    _ = tokio::time::sleep(Duration::from_secs(5)) => {}
                }
                // Asleep: the wall clock moved on, the monotonic clock (mach time) did not.
                let wall_step = SystemTime::now().duration_since(wall).unwrap_or_default();
                let mono_step = mono.elapsed();
                wall = SystemTime::now();
                mono = Instant::now();
                if wall_step > mono_step + Duration::from_secs(10)
                    && !s.is_closed()
                    && !s.ping(Duration::from_secs(5)).await
                {
                    s.close().await;
                }
            }
            _ => {
                // Dropped (or a previous reconnect failed): try again with backoff.
                let result = t.session().await;
                drop(t);
                match result {
                    Ok(_) => failures = 0,
                    Err(_) => {
                        let delay = BACKOFF[failures.min(BACKOFF.len() - 1)];
                        failures += 1;
                        tokio::time::sleep(Duration::from_secs(delay)).await;
                    }
                }
                wall = SystemTime::now();
                mono = Instant::now();
            }
        }
    }
}

/// A connection's tunnel; locked while it is being started so two tabs do not start two.
type Slot = Arc<tokio::sync::Mutex<Option<Arc<Tunnel>>>>;

/// Where a tunnel leads: every SSH host on the way, and the database behind them
/// (`connect::route`). Settings that lead elsewhere get a tunnel of their own, so what is meant
/// for one server never goes through a tunnel to another.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Route(pub Vec<String>);

/// Tunnels of saved connections: usually one each; more only while the settings change.
pub struct TunnelManager {
    pub env: Arc<SshEnv>,
    slots: tokio::sync::Mutex<HashMap<String, HashMap<Route, Slot>>>,
    notifier: std::sync::RwLock<Option<Notifier>>,
}

impl TunnelManager {
    pub fn new(env: Arc<SshEnv>) -> Self {
        Self {
            env,
            slots: tokio::sync::Mutex::new(HashMap::new()),
            notifier: std::sync::RwLock::new(None),
        }
    }

    pub fn set_notifier(&self, n: Notifier) {
        *self.notifier.write().unwrap_or_else(|e| e.into_inner()) = Some(n);
    }

    fn notifier(&self) -> Option<Notifier> {
        self.notifier
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// The connection's tunnel for this route, started (or reconnected) when needed. `make`
    /// builds the SSH chain and target the first time.
    pub async fn ensure(
        &self,
        conn_id: &str,
        route: Route,
        make: impl FnOnce() -> DbResult<(ChainSpec, TunnelTarget)>,
    ) -> DbResult<Arc<Tunnel>> {
        let slot = self
            .slots
            .lock()
            .await
            .entry(conn_id.to_owned())
            .or_default()
            .entry(route)
            .or_default()
            .clone();
        let mut guard = slot.lock().await;
        if let Some(t) = guard.as_ref() {
            t.session().await?;
            return Ok(t.clone());
        }
        let (spec, target) = make()?;
        let t = Tunnel::start(
            conn_id,
            spec,
            target,
            self.env.clone(),
            self.notifier(),
            &mut Vec::new(),
        )
        .await?;
        *guard = Some(t.clone());
        Ok(t)
    }

    pub async fn get(&self, conn_id: &str) -> Option<Arc<Tunnel>> {
        let slots: Vec<_> = self.slots.lock().await.get(conn_id)?.values().cloned().collect();
        for slot in slots {
            if let Some(t) = slot.lock().await.as_ref() {
                return Some(t.clone());
            }
        }
        None
    }

    /// States of all tunnels, for a UI that starts after they did.
    pub async fn events(&self) -> Vec<TunnelEvent> {
        let slots: Vec<_> = self.slots.lock().await.values().flat_map(|m| m.values()).cloned().collect();
        let mut out = Vec::new();
        for slot in slots {
            if let Some(t) = slot.lock().await.as_ref() {
                out.push(t.event());
            }
        }
        out
    }

    /// Closes the connection's tunnel for one route.
    pub async fn stop_route(&self, conn_id: &str, route: &Route) {
        let slot = self.slots.lock().await.get_mut(conn_id).and_then(|m| m.remove(route));
        if let Some(slot) = slot {
            let t = slot.lock().await.take();
            if let Some(t) = t {
                t.shutdown().await;
            }
        }
    }

    /// Closes every tunnel of the connection.
    pub async fn stop(&self, conn_id: &str) {
        let slots = self.slots.lock().await.remove(conn_id).unwrap_or_default();
        for slot in slots.into_values() {
            let t = slot.lock().await.take();
            if let Some(t) = t {
                t.shutdown().await;
            }
        }
    }
}
