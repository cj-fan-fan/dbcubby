//! Where the agent service lives, computed the same way by the app and by `db-client --mcp`
//! (which starts before Tauri and must not depend on it).
//!
//! ```text
//! ~/Library/Application Support/<identifier>[.dev]/   the app's data directory
//!   settings.json                                     the master switch is read from here
//!   agent/            0700
//!     mcp.sock        0600  the local service (Unix domain socket only)
//!                           (Windows: mcp.pipe, the name of its named pipe)
//!     app.lock              held (flock) while the app runs (and `<data>/app.lock`, `lock_paths`)
//!     paused                there while the owner has every agent paused (1.18.0)
//!     access.json           per-connection levels, sensitive columns
//!     activity.sqlite       the activity log
//! ```
//!
//! Release and development builds use different data directories, so their sockets never
//! meet. `DB_CLIENT_DATA_DIR` replaces the data directory (tests).

use std::path::{Path, PathBuf};

use crate::error::{DbError, DbResult};

/// The bundle identifier, from tauri.conf.json (the only place it is written).
pub fn identifier() -> String {
    const CONF: &str = include_str!("../../tauri.conf.json");
    serde_json::from_str::<serde_json::Value>(CONF)
        .ok()
        .and_then(|v| {
            v.get("identifier")
                .and_then(|i| i.as_str())
                .map(str::to_owned)
        })
        .unwrap_or_else(|| "dev.dbclient.desktop".into())
}

/// The product name, from tauri.conf.json.
pub fn product_name() -> String {
    const CONF: &str = include_str!("../../tauri.conf.json");
    serde_json::from_str::<serde_json::Value>(CONF)
        .ok()
        .and_then(|v| {
            v.get("productName")
                .and_then(|i| i.as_str())
                .map(str::to_owned)
        })
        .unwrap_or_else(|| "DBCubby".into())
}

pub use crate::platform::home;

/// The data directory of this build (the same one `lib.rs` picks).
pub fn data_dir() -> PathBuf {
    if let Some(d) = std::env::var_os("DB_CLIENT_DATA_DIR").filter(|d| !d.is_empty()) {
        return PathBuf::from(d);
    }
    let base = crate::platform::app_support();
    let id = identifier();
    if cfg!(debug_assertions) {
        base.join(format!("{id}.dev"))
    } else {
        base.join(id)
    }
}

pub fn agent_dir(data_dir: &Path) -> PathBuf {
    data_dir.join("agent")
}

pub fn socket_path(agent_dir: &Path) -> PathBuf {
    crate::platform::ipc::endpoint(agent_dir)
}

/// The app's locks: always `app.lock` in the data folder itself, so it doesn't matter what
/// `agent` is now or was when the open copy started (second Windows recheck, later 1); and when
/// `agent` is an ordinary folder, also `agent/app.lock`, the one copies 1.7.0–1.15.2 (and their
/// `--mcp`) look at. Never through a link.
pub fn lock_paths(agent_dir: &Path) -> Vec<PathBuf> {
    let mut at: Vec<PathBuf> = agent_dir.parent().map(|data| data.join("app.lock")).into_iter().collect();
    if !crate::uninstall::is_link(agent_dir) {
        at.push(agent_dir.join("app.lock"));
    }
    at
}

/// Creates `dir` (and parents) and makes it private: a real directory (not a link), owned by
/// this user, mode 0700. Refuses a directory someone else owns.
pub fn ensure_private_dir(dir: &Path) -> DbResult<()> {
    if crate::platform::WINDOWS {
        crate::platform::create_private_dir(dir)?;
    } else {
        std::fs::create_dir_all(dir)?;
    }
    let meta = std::fs::symlink_metadata(dir)?;
    if !meta.file_type().is_dir() {
        return Err(DbError::config(tr!(
            AGENT_DIR_ISNT_FOLDER,
            dir = dir.display()
        )));
    }
    let access = crate::platform::dir_access(dir)?;
    if !access.mine {
        return Err(DbError::config(tr!(
            AGENT_DIR_BELONGS_ANOTHER_USER_SO,
            dir = dir.display()
        )));
    }
    if !access.private {
        crate::platform::make_dir_private(dir)?;
    }
    Ok(())
}

/// The folder for the stores that open with the app. Windows: `folder_guard.rs` has looked at it
/// already, and the owner may have opened the app although others can get in; the service itself
/// still needs [`ensure_private_dir`].
pub fn ensure_dir(dir: &Path) -> DbResult<()> {
    if crate::platform::WINDOWS {
        // (A directory junction counts: nothing of the agent goes through one.)
        if crate::uninstall::is_link(dir) {
            return Err(DbError::config(tr!(AGENT_DIR_ISNT_FOLDER, dir = dir.display())));
        }
        return Ok(crate::platform::create_private_dir(dir)?);
    }
    ensure_private_dir(dir)
}

/// Whether a process of user `peer` may use the service of user `own`.
pub fn peer_allowed(peer: u32, own: u32) -> bool {
    peer == own
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    #[test]
    fn identifier_comes_from_the_config() {
        assert!(!identifier().is_empty());
        assert!(!product_name().is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn private_dir_is_0700() {
        let dir = std::env::temp_dir().join(format!("dbc-agentdir-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o777)).unwrap();
        ensure_private_dir(&dir).unwrap();
        assert_eq!(std::fs::metadata(&dir).unwrap().mode() & 0o777, 0o700);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn only_the_same_user() {
        assert!(peer_allowed(501, 501));
        assert!(!peer_allowed(502, 501));
        assert!(!peer_allowed(0, 501));
    }
}
