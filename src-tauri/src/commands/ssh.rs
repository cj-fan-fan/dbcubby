//! SSH helpers for the connection dialog: `~/.ssh/config` aliases, ssh-agent status, host key
//! confirmation, tunnel states.

use serde::Serialize;
use tauri::State;

use crate::error::DbResult;
use crate::ssh::agent::{self, AgentStatus};
use crate::ssh::config::{default_path, HostEntry, SshConfigFile};
use crate::ssh::tunnel::TunnelEvent;
use crate::state::AppState;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SshConfigHosts {
    /// The file that was read (`~/.ssh/config`, or `DB_CLIENT_SSH_CONFIG`).
    pub path: String,
    pub exists: bool,
    pub hosts: Vec<HostEntry>,
}

/// `Host` aliases of `~/.ssh/config` with their settings resolved. The file is only read.
#[tauri::command]
pub async fn ssh_config_hosts() -> DbResult<SshConfigHosts> {
    crate::i18n::spawn_blocking(|| {
        let path = default_path();
        let file = SshConfigFile::load(&path);
        let hosts = file.aliases().iter().map(|a| file.resolve(a)).collect();
        Ok(SshConfigHosts {
            exists: path.exists(),
            path: path.display().to_string(),
            hosts,
        })
    })
    .await?
}

/// Whether ssh-agent can be reached (also when the app was started from Finder), for `host`
/// (an alias or host name whose `IdentityAgent` may point elsewhere).
#[tauri::command]
pub async fn ssh_agent_status(host: Option<String>) -> DbResult<AgentStatus> {
    let identity_agent = match host.filter(|h| !h.trim().is_empty()) {
        Some(h) => {
            crate::i18n::spawn_blocking(move || {
                SshConfigFile::load(&default_path()).identity_agent_for(h.trim())
            })
            .await?
        }
        None => None,
    };
    Ok(agent::status(identity_agent).await)
}

/// The user confirmed an unknown host key (token from the `SSH_HOST_KEY_UNKNOWN` error):
/// it is added to the app's own known_hosts, never to `~/.ssh/known_hosts`.
#[tauri::command]
pub async fn trust_host_key(state: State<'_, AppState>, token: String) -> DbResult<()> {
    let env = state.tunnels.env.clone();
    crate::i18n::spawn_blocking(move || env.trust(&token)).await?
}

/// Current state of every SSH tunnel (later changes arrive as `tunnel` events).
#[tauri::command]
pub async fn tunnel_states(state: State<'_, AppState>) -> DbResult<Vec<TunnelEvent>> {
    Ok(state.tunnels.events().await)
}
