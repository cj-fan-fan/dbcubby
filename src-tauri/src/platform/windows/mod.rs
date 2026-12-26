//! Windows. Only the files here call the Windows API.
//!
//! - `acl.rs`: who may open a folder, a file, a pipe
//! - `files.rs`: replacing and reading files other programs may have open, private files
//! - `ipc.rs`: the agent service's named pipe
//! - `cred.rs`: the credential manager (the key of the password file, `store/vault.rs`)
//! - `process.rs`: locks, `--mcp`'s stdin / stdout, starting the app in the background
//! - `desktop.rs`: Explorer, links, languages, the window's system messages, the tray icon
//! - `notify.rs`: notifications

mod acl;
mod cred;
mod desktop;
mod files;
pub mod ipc;
mod notify;
mod process;

pub use cred::CredentialKey;
pub use desktop::*;
pub use files::*;
pub use notify::*;
pub use process::*;

use std::io;

/// NUL-terminated UTF-16.
fn wide(s: impl AsRef<std::ffi::OsStr>) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    s.as_ref().encode_wide().chain([0]).collect()
}

/// A path for the API: absolute, with `\\?\` when it is longer than the old limit.
fn wide_path(p: &std::path::Path) -> Vec<u16> {
    let full = std::path::absolute(p).unwrap_or_else(|_| p.to_owned());
    let text = full.as_os_str();
    if text.len() < 240 {
        return wide(text);
    }
    wide(super::paths::add_verbatim(&full.to_string_lossy()))
}

/// `Err` with the last error when a call returned 0.
fn check(ok: i32) -> io::Result<()> {
    if ok == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

/// The same for the calls that return the error itself.
fn check_code(code: u32) -> io::Result<()> {
    if code == 0 {
        Ok(())
    } else {
        Err(io::Error::from_raw_os_error(code as i32))
    }
}
