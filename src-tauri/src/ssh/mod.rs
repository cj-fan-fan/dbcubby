//! SSH tunnels.
//!
//! - [`client`]: SSH sessions (russh) through jump hosts, with host key checks and
//!   password / key / agent authentication.
//! - [`tunnel`]: one session per saved connection with a local port forward on
//!   127.0.0.1:<random>; tabs of the connection share it; keepalive, reconnect after sleep or
//!   network loss.
//! - [`known_hosts`]: `~/.ssh/known_hosts` (read only) plus the app's own file.
//! - [`config`]: `~/.ssh/config` aliases (read only).
//! - [`agent`]: finding ssh-agent, also when the app was started from Finder.

pub mod agent;
pub mod client;
pub mod config;
pub mod known_hosts;
pub mod tunnel;

use std::collections::HashMap;
use std::sync::Mutex;

use russh::keys::ssh_key::PublicKey;

use crate::error::{DbError, DbResult};
use known_hosts::KnownHosts;

/// `DbError::code` values of SSH failures.
pub mod code {
    /// TCP / handshake to an SSH server failed.
    pub const CONNECT: &str = "SSH_CONNECT";
    /// First connection: the UI asks the user to confirm the fingerprint (`data` has it).
    pub const HOST_KEY_UNKNOWN: &str = "SSH_HOST_KEY_UNKNOWN";
    /// The key differs from the recorded one (or is revoked): refused, no override.
    pub const HOST_KEY_CHANGED: &str = "SSH_HOST_KEY_CHANGED";
    pub const AUTH: &str = "SSH_AUTH";
    pub const KEY_FILE: &str = "SSH_KEY_FILE";
    pub const KEY_PASSPHRASE: &str = "SSH_KEY_PASSPHRASE";
    pub const AGENT: &str = "SSH_AGENT";
    /// The SSH server could not open the forwarded connection.
    pub const TUNNEL: &str = "SSH_TUNNEL";
    /// The session dropped and could not be re-established.
    pub const DISCONNECTED: &str = "SSH_DISCONNECTED";
}

pub fn is_ssh_code(code: Option<&str>) -> bool {
    code.is_some_and(|c| c.starts_with("SSH_"))
}

/// A host key waiting for the user's confirmation.
struct PendingKey {
    host: String,
    port: u16,
    key: PublicKey,
}

/// Host key files and keys waiting for confirmation; shared by every tunnel.
pub struct SshEnv {
    pub known_hosts: KnownHosts,
    pending: Mutex<HashMap<String, PendingKey>>,
}

impl SshEnv {
    pub fn new(known_hosts: KnownHosts) -> Self {
        Self {
            known_hosts,
            pending: Mutex::new(HashMap::new()),
        }
    }

    /// Keeps an unknown key until the user confirms it; returns the token the UI sends back.
    /// The UI never sends the key itself, so it cannot record a key that was not presented.
    pub(crate) fn remember_pending(&self, host: &str, port: u16, key: PublicKey) -> String {
        let token = uuid::Uuid::new_v4().to_string();
        let mut map = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        if map.len() > 64 {
            map.clear();
        }
        map.insert(
            token.clone(),
            PendingKey {
                host: host.to_owned(),
                port,
                key,
            },
        );
        token
    }

    /// The user confirmed the fingerprint: append the key to the app's known_hosts.
    pub fn trust(&self, token: &str) -> DbResult<()> {
        let pending = self
            .pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(token)
            .ok_or_else(|| DbError::config(trs!(SSH_CONFIRMATION_EXPIRED_TEST_CONNECT_AGAIN)))?;
        self.known_hosts
            .add(&pending.host, pending.port, &pending.key)
            .map_err(|e| {
                DbError::internal(tr!(
                    SSH_COULDNT_WRITE_APP_FILE_E,
                    app_file = self.known_hosts.app_file.display(),
                    e
                ))
            })
    }
}
