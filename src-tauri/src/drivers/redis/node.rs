//! Opening one Redis connection to a given node: TCP (or a channel through the profile's SSH
//! tunnel), TLS, login. Used by the standalone driver, by the cluster for every node it
//! reports, and by the sentinel client for the sentinels and the master they name.

use std::sync::Arc;
use std::time::Duration;

use redis::aio::MultiplexedConnection;
use redis::{AsyncConnectionConfig, RedisConnectionInfo};

use super::{map_err, redis_tls_err};
use crate::drivers::ConnectParams;
use crate::error::{DbError, DbResult, ErrorKind};
use crate::ssh::tunnel::{Stream, Tunnel};
use crate::store::config::{SslMode, TlsFiles};
use crate::tls;

/// The connection's background I/O task (`MultiplexedConnection`), spawned after connecting.
type IoTask = std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>;

/// TLS settings owned, so nodes discovered later can be opened the same way.
struct TlsCtx {
    config: Arc<rustls::ClientConfig>,
    mode: SslMode,
    files: TlsFiles,
}

/// Everything needed to open a connection to any node of a profile, owned (no borrows of
/// the profile), so the cluster and the sentinel client can open connections later.
pub(crate) struct Connector {
    /// Saved connection id (failover notices name it); empty for "test connection".
    pub conn_id: String,
    tunnel: Option<Arc<Tunnel>>,
    tls: Option<TlsCtx>,
    /// Data nodes: user and password.
    pub data_login: RedisConnectionInfo,
    pub timeout: Duration,
}

impl Connector {
    pub fn new(params: &ConnectParams<'_>) -> DbResult<Self> {
        let cfg = params.config;
        let use_tls = matches!(
            cfg.ssl_mode,
            Some(SslMode::Require | SslMode::VerifyCa | SslMode::VerifyFull)
        );
        let tls = if use_tls {
            let settings = params.tls();
            Some(TlsCtx {
                config: tls::client_config(settings)?,
                mode: settings.mode,
                files: settings.files.clone(),
            })
        } else {
            None
        };
        let mut login = RedisConnectionInfo::default().set_skip_set_lib_name();
        if let Some(user) = cfg.user.as_deref().filter(|u| !u.trim().is_empty()) {
            login = login.set_username(user);
        }
        if let Some(pw) = params.password.filter(|p| !p.is_empty()) {
            login = login.set_password(pw);
        }
        Ok(Self {
            conn_id: cfg.id.clone(),
            tunnel: params.endpoint.as_ref().and_then(|e| e.tunnel.clone()),
            tls,
            data_login: login,
            timeout: cfg.connect_timeout(),
        })
    }

    pub fn via_ssh(&self) -> bool {
        self.tunnel.is_some()
    }

    /// "host:port", with the tunnel mentioned, for messages.
    pub fn describe(&self, host: &str, port: u16) -> String {
        if self.via_ssh() {
            tr!(DRIVERS_PORT_VIA_SSH_TUNNEL, port = join_addr(host, port))
        } else {
            join_addr(host, port)
        }
    }

    /// Opens `host:port` (through the SSH server when the profile has a tunnel), with TLS
    /// verified against `host`, logged in with `login`, on database `db`.
    pub async fn open(
        &self,
        host: &str,
        port: u16,
        login: &RedisConnectionInfo,
        db: i64,
    ) -> DbResult<MultiplexedConnection> {
        let target = self.describe(host, port);
        let stream: Box<dyn Stream> = match &self.tunnel {
            Some(t) => t.open_to(host, port).await?,
            None => {
                let tcp = tokio::time::timeout(
                    self.timeout,
                    crate::net::connect(host, port),
                )
                .await
                .map_err(|_| self.timeout_error(&target))?
                .map_err(|e| {
                    DbError::connection(tr!(DRIVERS_CANT_CONNECT_REDIS_TARGET, target))
                        .with_detail(e.to_string())
                })?;
                let _ = tcp.set_nodelay(true);
                Box::new(tcp)
            }
        };
        self.handshake(stream, host, &target, login, db).await
    }

    /// TLS (verified against `tls_name`) and login on an already open stream.
    pub async fn handshake<S>(
        &self,
        stream: S,
        tls_name: &str,
        target: &str,
        login: &RedisConnectionInfo,
        db: i64,
    ) -> DbResult<MultiplexedConnection>
    where
        S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
    {
        let login = login.clone().set_db(db);
        let config = AsyncConnectionConfig::new().set_response_timeout(None);
        let connect_err = |e: redis::RedisError| {
            let err = map_err(e);
            if err.kind == ErrorKind::Connection && err.code.is_none() {
                DbError::connection(tr!(DRIVERS_CANT_CONNECT_REDIS_TARGET, target))
                    .with_detail(err.message)
            } else {
                // NOAUTH / WRONGPASS / unknown database: the server answered.
                DbError {
                    kind: ErrorKind::Connection,
                    ..err
                }
            }
        };
        let opened = tokio::time::timeout(self.timeout, async {
            match &self.tls {
                Some(ctx) => {
                    let settings = tls::TlsSettings {
                        kind: crate::drivers::DbKind::Redis,
                        mode: ctx.mode,
                        files: &ctx.files,
                        key_passphrase: None,
                    };
                    // A plain-text port never answers a TLS hello (Redis waits for a line), so
                    // the handshake gets a shorter limit and a message saying what is wrong.
                    let handshake = self.timeout.min(Duration::from_secs(5));
                    let stream = tokio::time::timeout(
                        handshake,
                        tls::connect(stream, tls_name, ctx.config.clone(), settings),
                    )
                    .await
                    .map_err(|_| {
                        DbError::connection(tr!(DRIVERS_NO_RESPONSE_TLS_HANDSHAKE_TARGET, target))
                            .with_hint(trs!(DRIVERS_REDIS_TLS_USUALLY_SEPARATE_PORT))
                            .with_code(tls::code::NOT_TLS)
                    })??;
                    MultiplexedConnection::new_with_config(&login, stream, config)
                        .await
                        .map(|(c, driver)| (c, Box::pin(driver) as IoTask))
                        .map_err(|e| {
                            redis_tls_err(e, tls_name, settings).unwrap_or_else(&connect_err)
                        })
                }
                None => MultiplexedConnection::new_with_config(&login, stream, config)
                    .await
                    .map(|(c, driver)| (c, Box::pin(driver) as IoTask))
                    .map_err(&connect_err),
            }
        })
        .await
        .map_err(|_| self.timeout_error(target))?;
        let (conn, driver) = opened?;
        crate::i18n::spawn(driver);
        Ok(conn)
    }

    fn timeout_error(&self, target: &str) -> DbError {
        DbError::connection(tr!(
            DRIVERS_CONNECTING_REDIS_TARGET_TIMED_OUT,
            target,
            timeout = self.timeout.as_secs()
        ))
    }
}

/// "host:port", brackets around IPv6.
pub fn join_addr(host: &str, port: u16) -> String {
    if host.contains(':') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

/// "host:port" / "[v6]:port" → parts.
pub fn split_addr(addr: &str) -> Option<(String, u16)> {
    let (h, p) = addr.rsplit_once(':')?;
    let h = h.trim_start_matches('[').trim_end_matches(']');
    Some((h.to_owned(), p.parse().ok()?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses() {
        assert_eq!(join_addr("10.0.0.1", 7001), "10.0.0.1:7001");
        assert_eq!(join_addr("::1", 7001), "[::1]:7001");
        assert_eq!(split_addr("[::1]:7001"), Some(("::1".into(), 7001)));
        assert_eq!(split_addr("redis-a:6379"), Some(("redis-a".into(), 6379)));
        assert_eq!(split_addr("nope"), None);
    }
}
