//! Finding ssh-agent.
//!
//! Apps started from Finder / the Dock get their environment from launchd, not from a shell
//! profile. macOS's own agent is announced there (`SSH_AUTH_SOCK=/private/tmp/com.apple.launchd.…`),
//! but an agent started in `~/.zshrc` (or 1Password's, configured only in `~/.ssh/config`) is
//! not. Order: `IdentityAgent` of the host in `~/.ssh/config` (handled by the caller), the
//! process's `SSH_AUTH_SOCK`, then `launchctl getenv SSH_AUTH_SOCK`.

//!
//! On Windows every agent (Windows' own service, 1Password…) is a named pipe, and
//! `\\.\pipe\openssh-ssh-agent` is the one `ssh` uses when nothing else is said.

use std::path::PathBuf;
use std::sync::OnceLock;

use serde::Serialize;

pub fn missing_hint() -> &'static str {
    trs!(SSH_APPS_STARTED_FINDER_CANT_SEE)
}

/// Where the socket came from (shown in the UI).
#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    Env,
    Launchctl,
    SshConfig,
    /// The name Windows' `ssh` looks at by default.
    WindowsPipe,
}

const WINDOWS_PIPE: &str = r"\\.\pipe\openssh-ssh-agent";

fn launchctl() -> Option<PathBuf> {
    static CACHE: OnceLock<Option<PathBuf>> = OnceLock::new();
    CACHE
        .get_or_init(|| {
            let out = std::process::Command::new("/bin/launchctl")
                .args(["getenv", "SSH_AUTH_SOCK"])
                .output()
                .ok()?;
            let s = String::from_utf8(out.stdout).ok()?;
            let s = s.trim();
            (!s.is_empty()).then(|| PathBuf::from(s))
        })
        .clone()
}

/// The agent socket from the environment (not `~/.ssh/config`).
pub fn socket() -> Option<(PathBuf, Source)> {
    let named = std::env::var_os("SSH_AUTH_SOCK").filter(|p| !p.is_empty());
    if crate::platform::WINDOWS {
        // Git Bash and WSL set it to sockets of their own, which Windows programs can't open.
        return Some(match named.filter(|p| p.to_string_lossy().to_lowercase().starts_with(r"\\.\pipe\")) {
            Some(p) => (PathBuf::from(p), Source::Env),
            None => (PathBuf::from(WINDOWS_PIPE), Source::WindowsPipe),
        });
    }
    if let Some(p) = named {
        return Some((PathBuf::from(p), Source::Env));
    }
    launchctl().map(|p| (p, Source::Launchctl))
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentStatus {
    pub available: bool,
    pub socket: Option<String>,
    pub source: Option<Source>,
    /// Keys in the agent; `None` when it could not be asked.
    pub keys: Option<usize>,
    pub message: String,
    pub hint: Option<String>,
}

/// Checks the agent `host` would use (its `IdentityAgent`, else the environment's).
pub async fn status(identity_agent: Option<String>) -> AgentStatus {
    let found = match identity_agent {
        Some(p) => Some((PathBuf::from(p), Source::SshConfig)),
        None => socket(),
    };
    let Some((path, source)) = found else {
        return AgentStatus {
            available: false,
            socket: None,
            source: None,
            keys: None,
            message: trs!(SSH_SSH_AGENT_NOT_FOUND_NO_SSH).into(),
            hint: Some(missing_hint().into()),
        };
    };
    let shown = path.display().to_string();
    // Looking for a pipe would already take one of its connections: asked below instead.
    if !crate::platform::WINDOWS && !path.exists() {
        return AgentStatus {
            available: false,
            socket: Some(shown.clone()),
            source: Some(source),
            keys: None,
            message: tr!(SSH_SSH_AGENT_SOCKET_DOESNT_EXIST, shown),
            hint: Some(missing_hint().into()),
        };
    }
    let asked = tokio::time::timeout(std::time::Duration::from_secs(3), async {
        let stream = crate::platform::ipc::connect_ssh_agent(&path).await.ok()?;
        let mut agent = russh::keys::agent::client::AgentClient::connect(stream);
        agent.request_identities().await.ok().map(|ids| ids.len())
    })
    .await
    .ok()
    .flatten();
    match asked {
        Some(0) => AgentStatus {
            available: true,
            socket: Some(shown),
            source: Some(source),
            keys: Some(0),
            message: trs!(SSH_SSH_AGENT_AVAILABLE_BUT_HAS).into(),
            hint: Some(trs!(SSH_ADD_PRIVATE_KEY_SSH_ADD_TERMINAL).into()),
        },
        Some(n) => AgentStatus {
            available: true,
            socket: Some(shown),
            source: Some(source),
            keys: Some(n),
            message: tr!(SSH_SSH_AGENT_AVAILABLE_N_KEYS, n),
            hint: None,
        },
        None => AgentStatus {
            available: false,
            socket: Some(shown.clone()),
            source: Some(source),
            keys: None,
            message: tr!(SSH_CANT_CONNECT_SSH_AGENT_SHOWN, shown),
            hint: Some(missing_hint().into()),
        },
    }
}
