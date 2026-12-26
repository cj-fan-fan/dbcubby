//! What differs between macOS and Windows, in one place. The rest of the code calls the
//! functions here and has no `cfg` of its own; a feature that one system doesn't have is
//! answered here too, so it can't silently do nothing somewhere in the middle of other code.
//!
//! - `unix.rs` and `macos.rs`: what the app did before there was a Windows version, unchanged.
//! - `windows/`: files and their access lists, the named pipe of the agent service, the
//!   credential manager, session end / wake / clock messages, notifications, Explorer.
//! - `names.rs`, `paths.rs`: rules for file names and paths that depend on the system but are
//!   plain string work: they take the system as an argument and are tested on both.

pub mod names;
pub mod paths;

#[cfg(target_os = "macos")]
mod macos;
#[cfg(unix)]
mod unix;
#[cfg(unix)]
use unix as sys;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
use windows as sys;
/// The master key of the password file (`store/vault.rs`); what the uninstaller needs.
#[cfg(windows)]
pub use windows::{notice, roaming_app_support, CredentialKey};

use std::io;
use std::path::{Path, PathBuf};

/// For the few texts and rules that differ. Code that can't compile on the other system goes in
/// the modules above instead.
pub const WINDOWS: bool = cfg!(windows);

// ---- Files ----------------------------------------------------------------------------------

/// The user's home folder.
pub fn home() -> PathBuf {
    sys::home()
}

/// The folder apps keep their data in: `~/Library/Application Support`, `%LOCALAPPDATA%` (not
/// the roaming one: it may be copied to a server, and the passwords' key stays on this PC).
pub fn app_support() -> PathBuf {
    sys::app_support()
}

/// The system-wide ssh folder: `/etc/ssh`, `%ProgramData%\ssh`.
pub fn system_ssh() -> PathBuf {
    sys::system_ssh()
}

/// The system and its version, for 报告问题: "macOS 27.2", "Windows 11 24H2 (build 26100.2605)".
pub fn os_version() -> String {
    sys::os_version()
}

/// The system's version as numbers, for "needs at least": "27.2.1", "10.0.26100".
pub fn system_version() -> String {
    sys::system_version()
}

/// The proxy set in the system (1.18.0, `update/proxy.rs`), as it is now.
pub fn proxy_settings() -> crate::update::proxy::Settings {
    sys::proxy_settings()
}

/// The app's architecture, and the machine's when the system emulates it: "arm64", "x64",
/// "x64 on ARM64 (emulated)".
pub fn arch() -> String {
    sys::arch()
}

/// The architecture this app was built for, by the names the systems use.
pub fn arch_name() -> &'static str {
    match std::env::consts::ARCH {
        "aarch64" => "arm64",
        "x86_64" => "x64",
        other => other,
    }
}

/// The name the user is signed in with.
pub fn user_name() -> Option<String> {
    std::env::var(if WINDOWS { "USERNAME" } else { "USER" }).ok()
}

/// Puts the finished file `tmp` in the place of `dst` (same folder or volume) in one step: the
/// way every data file is written. After an error `dst` is as it was.
///
/// Windows refuses while somebody has `dst` open (a virus scanner, a backup program): tried
/// again for a moment first. It also writes `tmp` through to the disk before: NTFS can
/// otherwise come back from a power cut with the new name and empty contents.
pub fn replace_file(tmp: impl AsRef<Path>, dst: impl AsRef<Path>) -> io::Result<()> {
    sys::replace_file(tmp.as_ref(), dst.as_ref())
}

/// Reads one of the app's own data files. On Windows a file somebody has open for a moment is
/// tried again, and one that still can't be read is remembered: [`replace_file`] then refuses
/// to write over it. (Several stores start empty when their file can't be read and later write
/// all of what they have.)
pub fn read_file(path: impl AsRef<Path>) -> io::Result<Vec<u8>> {
    sys::read_file(path.as_ref())
}

/// Deletes a temporary file with data in it. Windows: tried again for a moment while a virus
/// scanner has it open.
pub fn remove_file(path: impl AsRef<Path>) -> io::Result<()> {
    sys::remove_file(path.as_ref())
}

/// Creates a file that only the user can read; fails when it exists. Anywhere, not only in the
/// data directory: exports go where the user says.
pub fn create_private(path: &Path) -> io::Result<std::fs::File> {
    sys::create_private(path)
}

/// Opens (creating or emptying) a file of the data directory, readable by the user only.
pub fn rewrite_private(path: &Path) -> io::Result<std::fs::File> {
    sys::rewrite_private(path)
}

/// Makes an existing file of the data directory readable by the user only.
pub fn keep_private(path: &Path) {
    sys::keep_private(path)
}

/// Creates a folder (and the ones above it) only the user can enter.
pub fn create_private_dir(dir: &Path) -> io::Result<()> {
    sys::create_private_dir(dir)
}

/// Whether the folder (not what a link points to) is this user's, and whether others can enter it.
pub fn dir_access(dir: &Path) -> io::Result<DirAccess> {
    sys::dir_access(dir)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DirAccess {
    pub mine: bool,
    pub private: bool,
}

/// Whether only the user can read the file (tests of what is written).
pub fn is_private_file(path: &Path) -> bool {
    path.is_file() && sys::dir_access(path).is_ok_and(|a| a.mine && a.private)
}

/// Takes everybody else's access to the folder away.
pub fn make_dir_private(dir: &Path) -> io::Result<()> {
    sys::make_dir_private(dir)
}

/// Gives a file or folder the app's own access list and owner; what is inside a folder isn't
/// changed. A link itself, not what it leads to. (`folder_guard.rs`)
pub fn close_to_others(path: &Path, folder: bool) -> io::Result<()> {
    sys::close_to_others(path, folder)
}

/// Windows: on a network drive or share.
pub fn is_remote(path: &Path) -> bool {
    sys::is_remote(path)
}

/// Writes a folder's entries to the disk, where that exists.
pub fn sync_dir(dir: &Path) {
    sys::sync_dir(dir)
}

/// Which file a path leads to, whatever the path is written like: two spellings of one name
/// (`Foo` and `foo`, the two ways to write `é`), a link and what it points to have the same.
/// Every "write the new one, then delete the old one" compares these, not the paths.
/// An error means it isn't known (no access, a network drive that gives no numbers): nothing
/// may be deleted on the strength of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FileId {
    volume: u64,
    file: u64,
}

pub fn file_id(path: impl AsRef<Path>) -> io::Result<FileId> {
    let (volume, file) = sys::file_id(path.as_ref())?;
    // What some file systems answer for every file.
    if file == 0 || file == u64::MAX {
        return Err(io::Error::from(io::ErrorKind::Unsupported));
    }
    Ok(FileId { volume, file })
}

/// Free bytes on the volume of `dir`.
pub fn free_space(dir: &Path) -> Option<u64> {
    sys::free_space(dir)
}

/// Another program has the file open. (Not "access denied": that may be a missing permission.)
pub fn is_in_use(e: &io::Error) -> bool {
    e.raw_os_error().is_some_and(|c| sys::IN_USE_CODES.contains(&c))
}

pub fn is_disk_full(e: &io::Error) -> bool {
    e.raw_os_error().is_some_and(|c| sys::DISK_FULL_CODES.contains(&c))
}

/// The same for an error that is only text by now.
pub fn says_disk_full(text: &str) -> bool {
    text.contains("No space left") || sys::DISK_FULL_CODES.iter().any(|c| text.contains(&format!("os error {c})")) || text.ends_with(&format!("os error {c}")))
}

/// [`std::fs::canonicalize`], without the `\\?\` Windows puts in front (SQLite, other programs
/// and people don't know what to do with it).
pub fn canonicalize(path: &Path) -> io::Result<PathBuf> {
    sys::canonicalize(path)
}

/// How SQLite must be told about a database file whose path is too long for its usual way: the
/// path to give and the name of its VFS. `None`: the usual way is fine.
pub fn sqlite_long_path(path: &Path) -> Option<(PathBuf, &'static str)> {
    sys::sqlite_long_path(path)
}

/// A program file that can be started.
pub fn is_executable(path: &Path) -> bool {
    sys::is_executable(path)
}

/// Whether new files can be made in the folder of `path`.
pub fn folder_writable(path: &Path) -> bool {
    sys::folder_writable(path)
}

/// Windows: the OneDrive folder of this user.
pub fn one_drive() -> Option<PathBuf> {
    if !WINDOWS {
        return None;
    }
    std::env::var_os("OneDrive").map(PathBuf::from).and_then(|d| canonicalize(&d).ok())
}

/// Windows: a drive or share itself, Windows' and the programs' own folders, the folders of
/// temporary files and application data (never a project). `p` is canonical.
pub fn is_system_folder(p: &Path) -> bool {
    let dirs: Vec<String> =
        ["SystemRoot", "ProgramFiles", "ProgramFiles(x86)", "ProgramW6432", "ProgramData", "PUBLIC", "APPDATA", "LOCALAPPDATA", "TEMP", "TMP"]
            .iter()
            .filter_map(std::env::var_os)
            .map(|d| canonicalize(Path::new(&d)).unwrap_or_else(|_| d.into()).to_string_lossy().into_owned())
            .collect();
    paths::is_windows_system_folder(&p.to_string_lossy(), &dirs)
}

// ---- Time -----------------------------------------------------------------------------------

/// Re-reads the system's time zone (the C library keeps the one it read first).
pub fn refresh_time_zone() {
    sys::refresh_time_zone()
}

/// Seconds east of UTC at `utc` (Unix seconds) in the system's time zone.
pub fn utc_offset(utc: i64) -> i64 {
    sys::utc_offset(utc)
}

// ---- The agent service -----------------------------------------------------------------------

/// The local connection between `db-client --mcp` and the app: a Unix socket or a named pipe,
/// in both cases for this user's programs only.
pub mod ipc {
    pub use super::sys::ipc::*;
}

/// Takes the lock on an open file without waiting; held until [`unlock`] or the process's end.
/// It also fails while somebody only looks ([`is_locked`]).
pub fn try_lock(file: &std::fs::File) -> bool {
    sys::try_lock(file)
}

/// Lets go of the lock now; closing the file alone may take a moment longer.
pub fn unlock(file: &std::fs::File) {
    sys::unlock(file)
}

/// Whether another process holds the lock ([`try_lock`]) on the file.
pub fn is_locked(path: &Path) -> bool {
    sys::is_locked(path)
}

/// When the process `pid` started, in the system's own units; `None` when it doesn't run. Only
/// Windows needs it (`update/pending.rs`).
pub fn process_started(pid: u32) -> Option<u64> {
    sys::process_started(pid)
}

/// Whether [`start_in_background`] can start this program: on macOS it has to be in an app.
pub fn can_start_in_background(exe: &Path) -> bool {
    WINDOWS || paths::bundle_of(exe).is_some()
}

/// Starts the app without showing it (`exe`: this program).
pub fn start_in_background(exe: &Path, flag: &str) -> bool {
    sys::start_in_background(exe, flag)
}

/// Where DBCubby's installer last put `product`, by its entry in Installed apps.
#[cfg(windows)]
pub fn installed_folder(product: &str) -> Option<PathBuf> {
    sys::installed_folder(product)
}

/// A text of a program's version information: `ProductVersion`, `ProductName`.
#[cfg(windows)]
pub fn version_text(program: &Path, key: &str) -> Option<String> {
    sys::version_text(program, key)
}

/// Where the app is installed, when it is somewhere the AI tools can rely on.
pub fn installed_at(exe: &Path, home: &Path) -> bool {
    sys::installed_at(exe, home)
}

/// Environment variables a child process needs on this system besides the app's own list.
pub const CHILD_ENV: &[&str] = sys::CHILD_ENV;

/// Keeps a console window from flashing up when a command-line program is started.
pub fn no_window(cmd: &mut std::process::Command) -> &mut std::process::Command {
    sys::no_window(cmd)
}

// ---- The desktop ----------------------------------------------------------------------------

/// Selects the file in Finder / Explorer.
pub fn reveal(path: &Path) -> io::Result<()> {
    sys::reveal(path)
}

/// Opens a folder in Finder / Explorer.
pub fn open_folder(path: &Path) -> io::Result<()> {
    sys::open_folder(path)
}

/// Opens an `https:` page in the browser. Callers check the address against a fixed list.
pub fn open_url(url: &str) -> io::Result<()> {
    sys::open_url(url)
}

pub fn open_notification_settings() -> io::Result<()> {
    sys::open_notification_settings()
}

/// The user's preferred languages, best first.
pub fn system_languages() -> Vec<String> {
    sys::system_languages()
}

/// The language of the system's own panels in this app (`None`: follow the system). Windows
/// has no such setting per app.
pub fn set_panel_language(lang: Option<&str>) {
    sys::set_panel_language(lang)
}

/// A question before the app exists. `Some(true)`: the first button; `None`: it couldn't be
/// shown.
pub fn alert(title: &str, body: &str, yes: &str, no: &str) -> Option<bool> {
    sys::alert(title, body, yes, no)
}

/// Windows: a warning before the app exists, with "Yes" and "No"; "No" is what Enter and Esc
/// choose, and the answer when it can't be shown.
pub fn warn_yes_no(title: &str, body: &str) -> bool {
    sys::warn_yes_no(title, body)
}

/// Windows: another copy is running (its lock `dir` shows): brings its window to the front.
/// True when that worked, and this copy should quit. macOS does this by itself.
pub fn show_running_copy(dir: &Path, flag: &str) -> bool {
    sys::show_running_copy(dir, flag)
}

/// Windows: the running copy can be reached (it answers second starts). After
/// [`show_running_copy`] failed: true when it was asked and didn't answer in time (it hangs),
/// false when it couldn't be asked at all (1.17.0: then it isn't said to hang).
pub fn running_copy_found(dir: &Path) -> bool {
    sys::running_copy_found(dir)
}

/// The other running apps with this bundle identifier, and where they are (macOS).
pub fn other_instances(identifier: &str) -> Vec<Option<PathBuf>> {
    sys::other_instances(identifier)
}

/// The identifier in a bundle's Info.plist (macOS).
pub fn bundle_id_at(path: &Path) -> Option<String> {
    sys::bundle_id_at(path)
}

/// A text in a bundle's Info.plist, read from the disk (macOS).
#[cfg(target_os = "macos")]
pub fn bundle_text_at(app: &Path, key: &str) -> Option<String> {
    macos::bundle_text_at(app, key)
}

/// Calls `f` when any app was opened or quit (macOS).
pub fn on_apps_change(f: impl Fn() + Send + Sync + 'static) {
    sys::on_apps_change(f)
}

/// What has to be set up once the main window exists: asking before the system ends the app,
/// noticing wake-ups and clock changes (`on_clock`), notifications, the way back to a hidden
/// window.
pub fn set_up(app: &tauri::AppHandle, agent_dir: &Path, on_clock: impl Fn() + Send + Sync + 'static) {
    sys::set_up(app, agent_dir, on_clock)
}

/// Development builds: keeps the page drawing while other windows cover it.
pub fn keep_painting(window: &tauri::WebviewWindow) {
    sys::keep_painting(window)
}

/// The web view removes everything in its local storage, by its own means: it writes its files
/// anew then, without what was deleted earlier (1.18.0, `src/lib/webStorage.ts`). `done` hears
/// whether it did, or is dropped.
pub fn clear_web_storage(window: &tauri::WebviewWindow, done: tokio::sync::oneshot::Sender<bool>) {
    sys::clear_web_storage(window, done)
}

/// What the event loop tells besides the window's own events: the Dock icon was clicked while
/// the window was hidden.
pub fn on_run_event(app: &tauri::AppHandle, event: &tauri::RunEvent) {
    sys::on_run_event(app, event)
}

/// Brings the window back from hidden or minimized.
pub fn show_window(app: &tauri::AppHandle) {
    sys::show_window(app)
}

/// Windows: whether the window can be shown at all (WebView2 is there); says what is missing and
/// where to get it. From here until [`started`], a failure is shown: the app has no console and
/// would otherwise just be gone.
pub fn can_start(name: &str) -> bool {
    sys::can_start(name)
}

/// The app runs.
pub fn started() {
    sys::started()
}

/// The language was changed: the texts of the icon in the notification area (Windows).
pub fn refresh_texts(app: &tauri::AppHandle) {
    sys::refresh_texts(app)
}

/// Windows: Ctrl and a letter, for the focused field (the menu's undo and redo).
pub fn press_ctrl(key: char) {
    sys::press_ctrl(key)
}

/// Puts a password on the clipboard. Windows: kept out of the clipboard history and not
/// synchronized to other devices. macOS: like any other text.
pub fn copy_secret(text: String) -> Result<(), arboard::Error> {
    sys::copy_secret(text)
}

// ---- Notifications --------------------------------------------------------------------------

/// What the system lets this app do with notifications.
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NotifyStatus {
    /// `unbundled` (dev build), `notDetermined`, `denied`, `authorized`, `provisional`,
    /// `ephemeral`, `unknown` (no answer).
    pub state: String,
    /// Alerts (banners / alerts) are on in the system's settings.
    pub alerts: bool,
    /// `none`, `banner`, `alert`.
    pub style: String,
    /// Shown in Notification Center (the list).
    pub center: bool,
    pub bundle_id: Option<String>,
}

pub fn notify_status() -> NotifyStatus {
    sys::notify_status()
}

/// Asks for permission and waits for the answer, up to `secs`. Windows doesn't ask.
pub fn request_notify_permission(secs: u64) -> Result<bool, String> {
    sys::request_notify_permission(secs)
}

/// `Ok(identifier)` once the system accepted it.
pub fn send_notification(title: &str, body: &str) -> Result<String, String> {
    sys::send_notification(title, body)
}

/// Whether the notification is in the system's list now; `None`: can't tell.
pub fn notification_delivered(id: &str) -> Option<bool> {
    sys::notification_delivered(id)
}

/// Notifies when the system allows it; doesn't wait. `false`: not possible in this build.
pub fn notify(title: &str, body: &str) -> bool {
    sys::notify(title, body)
}
