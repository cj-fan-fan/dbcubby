//! macOS (and, for tests, any Unix): what the app always did.

use std::fs::File;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};

use super::DirAccess;
#[cfg(target_os = "macos")]
use super::macos;

pub const DISK_FULL_CODES: &[i32] = &[libc::ENOSPC];
/// An open file can be deleted here.
pub const IN_USE_CODES: &[i32] = &[libc::EBUSY];
pub const CHILD_ENV: &[&str] = &[];

pub fn home() -> PathBuf {
    if let Some(h) = std::env::var_os("HOME").filter(|h| !h.is_empty()) {
        return PathBuf::from(h);
    }
    // SAFETY: getpwuid returns a pointer into static storage or null.
    unsafe {
        let pw = libc::getpwuid(libc::geteuid());
        if !pw.is_null() && !(*pw).pw_dir.is_null() {
            let dir = std::ffi::CStr::from_ptr((*pw).pw_dir);
            return PathBuf::from(dir.to_string_lossy().into_owned());
        }
    }
    PathBuf::from("/")
}

pub fn app_support() -> PathBuf {
    home().join("Library/Application Support")
}

pub fn system_ssh() -> PathBuf {
    PathBuf::from("/etc/ssh")
}

pub fn replace_file(tmp: &Path, dst: &Path) -> io::Result<()> {
    std::fs::rename(tmp, dst)
}

pub fn remove_file(path: &Path) -> io::Result<()> {
    std::fs::remove_file(path)
}

pub fn read_file(path: &Path) -> io::Result<Vec<u8>> {
    std::fs::read(path)
}

pub fn create_private(path: &Path) -> io::Result<File> {
    std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(path)
}

pub fn rewrite_private(path: &Path) -> io::Result<File> {
    std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(path)
}

pub fn keep_private(path: &Path) {
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
}

pub fn create_private_dir(dir: &Path) -> io::Result<()> {
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)
}

pub fn dir_access(dir: &Path) -> io::Result<DirAccess> {
    let m = std::fs::symlink_metadata(dir)?;
    // SAFETY: geteuid has no preconditions.
    let me = unsafe { libc::geteuid() };
    Ok(DirAccess { mine: m.uid() == me, private: m.mode() & 0o077 == 0 })
}

pub fn make_dir_private(dir: &Path) -> io::Result<()> {
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
}

pub fn close_to_others(path: &Path, folder: bool) -> io::Result<()> {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(if folder { 0o700 } else { 0o600 }))
}

pub fn is_remote(_: &Path) -> bool {
    false
}

pub fn warn_yes_no(_: &str, _: &str) -> bool {
    false
}

pub fn sync_dir(dir: &Path) {
    if let Ok(f) = File::open(dir) {
        let _ = f.sync_all();
    }
}

pub fn file_id(path: &Path) -> io::Result<(u64, u64)> {
    std::fs::metadata(path).map(|m| (m.dev(), m.ino()))
}

pub fn free_space(dir: &Path) -> Option<u64> {
    let c = std::ffi::CString::new(dir.as_os_str().as_bytes()).ok()?;
    // SAFETY: statvfs writes into `st` only.
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(c.as_ptr(), &mut st) } != 0 {
        return None;
    }
    Some(st.f_bavail as u64 * st.f_frsize as u64)
}

pub fn canonicalize(path: &Path) -> io::Result<PathBuf> {
    std::fs::canonicalize(path)
}

pub fn sqlite_long_path(_: &Path) -> Option<(PathBuf, &'static str)> {
    None
}

pub fn is_executable(p: &Path) -> bool {
    std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

pub fn folder_writable(path: &Path) -> bool {
    let folder = path.canonicalize().ok().and_then(|p| std::ffi::CString::new(p.parent()?.as_os_str().as_bytes()).ok());
    // SAFETY: a plain libc call with a NUL-terminated path.
    folder.is_some_and(|f| unsafe { libc::access(f.as_ptr(), libc::W_OK) } == 0)
}

pub fn refresh_time_zone() {
    extern "C" {
        fn tzset();
    }
    // SAFETY: tzset only re-reads the zone setting.
    unsafe { tzset() };
}

pub fn utc_offset(utc: i64) -> i64 {
    let t: libc::time_t = utc as libc::time_t;
    // SAFETY: localtime_r writes only into `tm`.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    let r = unsafe { libc::localtime_r(&t, &mut tm) };
    if r.is_null() {
        0
    } else {
        tm.tm_gmtoff as i64
    }
}

pub fn try_lock(f: &File) -> bool {
    // SAFETY: flock on an open descriptor.
    unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) == 0 }
}

/// Only "somebody has it" counts: a disk without flock must not keep the app from opening.
pub fn is_locked(path: &Path) -> bool {
    let Ok(f) = std::fs::OpenOptions::new().read(true).open(path) else {
        return false;
    };
    // SAFETY: as above.
    let r = unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_SH | libc::LOCK_NB) };
    let locked = r != 0 && io::Error::last_os_error().kind() == io::ErrorKind::WouldBlock;
    unlock(&f);
    locked
}

/// By name, not only by closing the file: a program that is being started at this very moment has
/// a copy of the open file until it runs, and the lock would last as long.
pub fn unlock(f: &File) {
    // SAFETY: as above.
    unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_UN) };
}

pub fn process_started(_: u32) -> Option<u64> {
    None
}

pub fn start_in_background(exe: &Path, flag: &str) -> bool {
    let Some(app) = super::paths::bundle_of(exe) else { return false };
    // -g: do not bring it forward; -j: launch hidden.
    std::process::Command::new("/usr/bin/open")
        .arg("-g")
        .arg("-j")
        .arg("-a")
        .arg(&app)
        .arg("--args")
        .arg(flag)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

pub fn installed_at(exe: &Path, home: &Path) -> bool {
    match super::paths::bundle_of(exe) {
        Some(app) => {
            let parent = app.parent().map(Path::to_path_buf).unwrap_or_default();
            parent == Path::new("/Applications") || parent == home.join("Applications")
        }
        None => false,
    }
}

pub fn no_window(cmd: &mut std::process::Command) -> &mut std::process::Command {
    cmd
}

fn open(args: &[&std::ffi::OsStr]) -> io::Result<()> {
    std::process::Command::new("open").args(args).spawn().map(|_| ())
}

pub fn reveal(path: &Path) -> io::Result<()> {
    open(&["-R".as_ref(), path.as_os_str()])
}

pub fn open_folder(path: &Path) -> io::Result<()> {
    open(&[path.as_os_str()])
}

pub fn open_url(url: &str) -> io::Result<()> {
    open(&[url.as_ref()])
}

/// Local connections: a Unix socket in the agent directory (0700), itself 0600.
pub mod ipc {
    use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
    use std::path::{Path, PathBuf};

    use crate::error::{DbError, DbResult};

    pub type Stream = tokio::net::UnixStream;

    /// Longest socket path macOS accepts (`sun_path` is 104 bytes with the terminating NUL).
    const MAX_SOCKET_PATH: usize = 103;

    /// What is shown as the service's place.
    pub fn endpoint(agent_dir: &Path) -> PathBuf {
        agent_dir.join("mcp.sock")
    }

    pub struct Listener(tokio::net::UnixListener);

    /// Starts listening. The directory was checked by `ensure_private_dir`.
    pub fn listen(agent_dir: &Path) -> DbResult<Listener> {
        let path = endpoint(agent_dir);
        if path.as_os_str().len() > MAX_SOCKET_PATH {
            return Err(DbError::config(trs!(AGENT_DATA_FOLDER_PATH_TOO_LONG)));
        }
        if let Ok(m) = std::fs::symlink_metadata(&path) {
            if !m.file_type().is_socket() {
                return Err(DbError::config(tr!(
                    AGENT_PATH_EXISTS_ISNT_SOCKET,
                    path = path.display()
                )));
            }
            // A socket nobody answers on is left over from a crash.
            if std::os::unix::net::UnixStream::connect(&path).is_ok() {
                return Err(DbError::config(trs!(
                    AGENT_ANOTHER_DB_CLIENT_ALREADY_SERVING
                )));
            }
            remove(agent_dir);
        }
        let listener = tokio::net::UnixListener::bind(&path).map_err(|e| {
            DbError::internal(tr!(AGENT_CANT_LISTEN_PATH_E, path = path.display(), e))
        })?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
            .map_err(|e| DbError::internal(e.to_string()))?;
        Ok(Listener(listener))
    }

    impl Listener {
        /// The next connection; `None` for one that failed or isn't this user's.
        pub async fn accept(&mut self) -> Option<Stream> {
            let (stream, _) = self.0.accept().await.ok()?;
            // SAFETY: geteuid has no preconditions.
            let own = unsafe { libc::geteuid() };
            let uid = stream.peer_cred().map(|c| c.uid()).ok();
            uid.is_some_and(|u| crate::agent::paths::peer_allowed(u, own)).then_some(stream)
        }
    }

    /// Removes what [`listen`] left in the directory.
    pub fn remove(agent_dir: &Path) {
        let path = endpoint(agent_dir);
        if let Ok(m) = std::fs::symlink_metadata(&path) {
            // SAFETY: as above.
            if m.file_type().is_socket() && m.uid() == unsafe { libc::geteuid() } {
                let _ = std::fs::remove_file(path);
            }
        }
    }

    /// An ssh-agent's socket.
    pub async fn connect_ssh_agent(path: &Path) -> std::io::Result<Stream> {
        Stream::connect(path).await
    }

    /// A database server's socket on this computer (PostgreSQL).
    pub async fn connect_unix(path: &Path) -> std::io::Result<Stream> {
        Stream::connect(path).await
    }

    /// Connects to the app; only to a socket of our own user, in a directory only we can enter.
    pub async fn connect(agent_dir: &Path) -> Option<Stream> {
        // SAFETY: plain libc call.
        let me = unsafe { libc::geteuid() };
        let dir = std::fs::symlink_metadata(agent_dir).ok()?;
        if !dir.is_dir() || dir.uid() != me || dir.mode() & 0o077 != 0 {
            return None;
        }
        let sock = endpoint(agent_dir);
        let m = std::fs::symlink_metadata(&sock).ok()?;
        if m.uid() != me {
            return None;
        }
        Stream::connect(sock).await.ok()
    }
}

pub fn show_window(app: &tauri::AppHandle) {
    use tauri::Manager;
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.show();
        let _ = w.set_focus();
    }
}

pub fn refresh_texts(_: &tauri::AppHandle) {}

pub fn press_ctrl(_: char) {}

pub fn can_start(_: &str) -> bool {
    true
}

pub fn started() {}

pub fn copy_secret(text: String) -> Result<(), arboard::Error> {
    arboard::Clipboard::new()?.set_text(text)
}

pub fn show_running_copy(_: &Path, _: &str) -> bool {
    false
}

pub fn running_copy_found(_: &Path) -> bool {
    false
}

// ---- The desktop: macOS, and nothing on other Unix systems (CI) -------------------------------

#[cfg(target_os = "macos")]
mod desktop {
    use super::*;

    pub use macos::{
        alert, bundle_id_at, delivered as notification_delivered, global_languages as system_languages, notify, notify_status,
        on_apps_change, other_instances, proxy_settings, request_permission as request_notify_permission, send_notification,
        set_app_languages as set_panel_language,
    };

    pub fn open_notification_settings() -> io::Result<()> {
        let url = match macos::bundle_id() {
            Some(id) => format!("x-apple.systempreferences:com.apple.Notifications-Settings.extension?id={id}"),
            None => "x-apple.systempreferences:com.apple.Notifications-Settings.extension".into(),
        };
        open(&[url.as_ref()])
    }

    pub fn set_up(app: &tauri::AppHandle, _: &Path, on_clock: impl Fn() + Send + Sync + 'static) {
        macos::on_wake_or_clock_change(on_clock);
        // The Dock's Quit, logout and shutdown ask first too.
        macos::install_terminate_hook(app);
        // Banners also while the app is in front (the test notification is sent from it).
        macos::install_notification_delegate();
    }

    /// The Dock icon was clicked while the window was hidden (scheduled tasks keep the app
    /// running after the window is closed).
    pub fn on_run_event(app: &tauri::AppHandle, event: &tauri::RunEvent) {
        if let tauri::RunEvent::Reopen { has_visible_windows: false, .. } = event {
            show_window(app);
        }
    }

    pub fn keep_painting(window: &tauri::WebviewWindow) {
        #[cfg(debug_assertions)]
        let _ = window.with_webview(|wv| macos::keep_painting_when_covered(wv.inner()));
        #[cfg(not(debug_assertions))]
        let _ = window;
    }

    pub fn clear_web_storage(window: &tauri::WebviewWindow, done: tokio::sync::oneshot::Sender<bool>) {
        let _ = window.with_webview(|wv| macos::clear_web_storage(wv.inner(), done));
    }

    /// "27.2" (`kern.osproductversion`, the version the system itself shows).
    pub fn system_version() -> String {
        let name = c"kern.osproductversion";
        let mut buf = [0u8; 64];
        let mut len = buf.len();
        // SAFETY: a NUL-terminated name; the buffer and its length are ours.
        let r = unsafe { libc::sysctlbyname(name.as_ptr(), buf.as_mut_ptr().cast(), &mut len, std::ptr::null_mut(), 0) };
        if r == 0 { std::ffi::CStr::from_bytes_until_nul(&buf).ok().and_then(|c| c.to_str().ok()).unwrap_or("").to_owned() } else { String::new() }
    }

    /// "macOS 27.2".
    pub fn os_version() -> String {
        let v = system_version();
        if v.is_empty() {
            "macOS".to_owned()
        } else {
            format!("macOS {v}")
        }
    }

    /// The app's architecture; Rosetta named when it translates it.
    pub fn arch() -> String {
        let mut translated: libc::c_int = 0;
        let mut len = std::mem::size_of::<libc::c_int>();
        // SAFETY: as above; the name is missing on Intel Macs, which leaves 0.
        let r = unsafe { libc::sysctlbyname(c"sysctl.proc_translated".as_ptr(), (&mut translated as *mut libc::c_int).cast(), &mut len, std::ptr::null_mut(), 0) };
        let arch = super::super::arch_name();
        if r == 0 && translated == 1 {
            format!("{arch} on Apple silicon (Rosetta)")
        } else {
            arch.to_owned()
        }
    }
}

#[cfg(not(target_os = "macos"))]
mod desktop {
    use super::super::NotifyStatus;
    use super::*;

    pub fn alert(_: &str, _: &str, _: &str, _: &str) -> Option<bool> {
        None
    }
    pub fn bundle_id_at(_: &Path) -> Option<String> {
        None
    }
    pub fn other_instances(_: &str) -> Vec<Option<PathBuf>> {
        Vec::new()
    }
    pub fn on_apps_change(_: impl Fn() + Send + Sync + 'static) {}
    pub fn system_languages() -> Vec<String> {
        std::env::var("LANG").map(|l| vec![l]).unwrap_or_default()
    }
    pub fn set_panel_language(_: Option<&str>) {}
    pub fn open_notification_settings() -> io::Result<()> {
        Err(io::ErrorKind::Unsupported.into())
    }
    pub fn set_up(_: &tauri::AppHandle, _: &Path, _: impl Fn() + Send + Sync + 'static) {}
    pub fn on_run_event(_: &tauri::AppHandle, _: &tauri::RunEvent) {}
    pub fn keep_painting(_: &tauri::WebviewWindow) {}
    pub fn clear_web_storage(_: &tauri::WebviewWindow, _: tokio::sync::oneshot::Sender<bool>) {}
    pub fn os_version() -> String {
        std::env::consts::OS.to_owned()
    }
    pub fn system_version() -> String {
        String::new()
    }
    pub fn proxy_settings() -> crate::update::proxy::Settings {
        Default::default()
    }
    pub fn arch() -> String {
        super::super::arch_name().to_owned()
    }
    pub fn notify(_: &str, _: &str) -> bool {
        false
    }
    pub fn notify_status() -> NotifyStatus {
        NotifyStatus { state: "unbundled".into(), alerts: false, style: "none".into(), center: false, bundle_id: None }
    }
    pub fn request_notify_permission(_: u64) -> Result<bool, String> {
        Ok(false)
    }
    pub fn send_notification(_: &str, _: &str) -> Result<String, String> {
        Err(io::Error::from(io::ErrorKind::Unsupported).to_string())
    }
    pub fn notification_delivered(_: &str) -> Option<bool> {
        None
    }
}

pub use desktop::*;
