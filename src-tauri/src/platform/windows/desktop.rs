//! The desktop: Explorer, links, languages, the window's system messages, the icon in the
//! notification area, a second start.

use std::io;
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use tauri::{AppHandle, Emitter, Manager};
use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, HWND, LPARAM, LRESULT, WAIT_OBJECT_0, WPARAM};
use windows_sys::Win32::Globalization::{GetUserPreferredUILanguages, MUI_LANGUAGE_NAME};
use windows_sys::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED};
use windows_sys::Win32::System::Power::RegisterSuspendResumeNotification;
use windows_sys::Win32::System::Shutdown::{ShutdownBlockReasonCreate, ShutdownBlockReasonDestroy};
use windows_sys::Win32::System::Threading::{
    CreateEventW, OpenEventW, SetEvent, SetProcessShutdownParameters, WaitForSingleObject, EVENT_MODIFY_STATE, INFINITE, SYNCHRONIZATION_SYNCHRONIZE,
};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_KEYUP, VK_CONTROL,
};
use windows_sys::Win32::UI::Shell::{
    DefSubclassProc, ILCreateFromPathW, ILFree, SHOpenFolderAndSelectItems, SetWindowSubclass, ShellExecuteW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AllowSetForegroundWindow, CreateWindowExW, DestroyWindow, MessageBoxW, SetForegroundWindow, ShowWindow, ASFW_ANY, SW_SHOW, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP, DEVICE_NOTIFY_WINDOW_HANDLE, IDOK, IDRETRY, IDYES, MB_DEFBUTTON2, MB_ICONERROR, MB_ICONWARNING, MB_OK, MB_OKCANCEL, MB_RETRYCANCEL, MB_YESNO,
    MB_SETFOREGROUND, MB_TOPMOST, PBT_APMRESUMEAUTOMATIC, SW_SHOWNORMAL, WM_ENDSESSION, WM_POWERBROADCAST, WM_QUERYENDSESSION,
    WM_SETTINGCHANGE, WM_SHOWWINDOW, WM_TIMECHANGE,
};

use super::{check, wide};

// ---- Explorer and links -----------------------------------------------------------------------

/// The shell's calls want COM on their thread.
struct Com(bool);

impl Com {
    fn start() -> Self {
        // SAFETY: paired with CoUninitialize below, on the same thread (`Com` isn't kept).
        Self(unsafe { CoInitializeEx(null(), COINIT_APARTMENTTHREADED as u32) } >= 0)
    }
}

impl Drop for Com {
    fn drop(&mut self) {
        if self.0 {
            // SAFETY: as above.
            unsafe { CoUninitialize() };
        }
    }
}

pub fn reveal(path: &Path) -> io::Result<()> {
    let _com = Com::start();
    let full = std::path::absolute(path)?;
    // SAFETY: the list is freed once the call is done with it.
    unsafe {
        let item = ILCreateFromPathW(wide(&full).as_ptr());
        if item.is_null() {
            return Err(io::ErrorKind::NotFound.into());
        }
        let r = SHOpenFolderAndSelectItems(item, 0, null(), 0);
        ILFree(item);
        if r < 0 {
            return Err(io::Error::from_raw_os_error(r));
        }
    }
    Ok(())
}

fn shell_open(what: &str) -> io::Result<()> {
    let _com = Com::start();
    // SAFETY: NUL-terminated strings that live through the call.
    let r = unsafe { ShellExecuteW(null_mut(), wide("open").as_ptr(), wide(what).as_ptr(), null(), null(), SW_SHOWNORMAL) };
    // "A value greater than 32" is success.
    if r as usize > 32 {
        Ok(())
    } else {
        Err(io::Error::from_raw_os_error(r as usize as i32))
    }
}

pub fn open_folder(path: &Path) -> io::Result<()> {
    if !path.is_dir() {
        return Err(io::ErrorKind::NotADirectory.into());
    }
    // With the separator at the end it can only be the folder: `C:\x` alone would also start a
    // `C:\x.exe` next to it.
    let mut text = std::path::absolute(path)?.to_string_lossy().into_owned();
    if !text.ends_with('\\') {
        text.push('\\');
    }
    shell_open(&text)
}

pub fn open_url(url: &str) -> io::Result<()> {
    if !url.starts_with("https://") {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    shell_open(url)
}

pub fn open_notification_settings() -> io::Result<()> {
    shell_open("ms-settings:notifications")
}

// ---- Languages ----------------------------------------------------------------------------------

pub fn system_languages() -> Vec<String> {
    let (mut count, mut len) = (0u32, 0u32);
    // SAFETY: the first call asks for the length, the second fills a buffer of it.
    unsafe {
        if GetUserPreferredUILanguages(MUI_LANGUAGE_NAME, &mut count, null_mut(), &mut len) == 0 || len == 0 {
            return Vec::new();
        }
        let mut buf = vec![0u16; len as usize];
        if GetUserPreferredUILanguages(MUI_LANGUAGE_NAME, &mut count, buf.as_mut_ptr(), &mut len) == 0 {
            return Vec::new();
        }
        buf.split(|c| *c == 0).filter(|s| !s.is_empty()).map(String::from_utf16_lossy).collect()
    }
}

/// Windows has no such setting per app: its own dialogs are in Windows' language.
pub fn set_panel_language(_: Option<&str>) {}

// ---- Before the window exists ---------------------------------------------------------------------

/// "Retry" and "Cancel", in Windows' language: a message box can't name its buttons itself, so
/// the texts given here say those words.
pub fn alert(title: &str, body: &str, _yes: &str, _no: &str) -> Option<bool> {
    let r = message(title, body, MB_RETRYCANCEL | MB_ICONWARNING);
    (r != 0).then_some(r == IDRETRY)
}

/// Something to read, with one button.
pub fn notice(title: &str, body: &str) {
    message(title, body, MB_OK | MB_ICONWARNING);
}

pub fn warn_yes_no(title: &str, body: &str) -> bool {
    message(title, body, MB_YESNO | MB_DEFBUTTON2 | MB_ICONWARNING) == IDYES
}

/// Microsoft's page with the WebView2 runtime for everyone (not the one for developers).
const WEBVIEW_PAGE: &str = "https://developer.microsoft.com/microsoft-edge/webview2/";

static STARTED: AtomicBool = AtomicBool::new(false);

pub fn started() {
    STARTED.store(true, Ordering::Relaxed);
}

pub fn can_start(name: &str) -> bool {
    use webview2_com::Microsoft::Web::WebView2::Win32::GetAvailableCoreWebView2BrowserVersionString;
    let app = name.to_owned();
    let before = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |p| {
        if !STARTED.load(Ordering::Relaxed) {
            message(&app, &tr!(PLATFORM_START_FAILED, name = app, e = p), MB_OK | MB_ICONERROR);
        }
        before(p);
    }));
    let mut version = windows::core::PWSTR::null();
    // SAFETY: fills in a string that `take_pwstr` frees.
    let found = unsafe { GetAvailableCoreWebView2BrowserVersionString(windows::core::PCWSTR::null(), &mut version) };
    let version = webview2_com::take_pwstr(version);
    if found.is_ok() && !version.is_empty() {
        return true;
    }
    if message(name, &tr!(PLATFORM_NO_WEBVIEW, name, url = WEBVIEW_PAGE), MB_OKCANCEL | MB_ICONWARNING) == IDOK {
        let _ = open_url(WEBVIEW_PAGE);
    }
    false
}

/// A message box; the button that was chosen. Above all others: the app it is about may be stuck
/// with its window in front. Its owner is a window of ours that takes the foreground first: a
/// message box without one opened behind the other window (1.16.0 Windows walk).
fn message(title: &str, body: &str, style: u32) -> i32 {
    let owner = ForegroundOwner::new();
    // SAFETY: NUL-terminated strings; the owner is ours or null.
    unsafe { MessageBoxW(owner.0, wide(body).as_ptr(), wide(title).as_ptr(), style | MB_SETFOREGROUND | MB_TOPMOST) }
}

/// An invisible top-most window that asks for the foreground, to own a message box shown before
/// the app has a window (or instead of it).
struct ForegroundOwner(HWND);

impl ForegroundOwner {
    fn new() -> Self {
        // A system class: nothing to register. Zero size, no taskbar button.
        // SAFETY: plain calls; a null result is handled.
        unsafe {
            let h = CreateWindowExW(WS_EX_TOOLWINDOW | WS_EX_TOPMOST, wide("STATIC").as_ptr(), null(), WS_POPUP, 0, 0, 0, 0, null_mut(), null_mut(), null_mut(), null());
            if !h.is_null() {
                ShowWindow(h, SW_SHOW);
                SetForegroundWindow(h);
            }
            Self(h)
        }
    }
}

impl Drop for ForegroundOwner {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: our own window, on this thread.
            unsafe { DestroyWindow(self.0) };
        }
    }
}

struct Event(HANDLE);

// SAFETY: an event handle may be used from any thread.
unsafe impl Send for Event {}

impl Event {
    /// `Local\`: of this sign-in session. The default access list lets this user in.
    fn name(dir: &Path, what: &str) -> Vec<u16> {
        wide(format!(r"Local\dbcubby-{what}-{}", Self::id(dir)))
    }

    /// The data folder (`dir` is its `agent`), as the path itself, the lock's identity: no link
    /// is followed. 1.16.0 resolved links, so with `agent` a junction removed while the app ran,
    /// a second start named other events, didn't find the running copy and said it hung.
    fn id(dir: &Path) -> String {
        use sha2::Digest;
        let folder = dir.parent().unwrap_or(dir);
        let d = sha2::Sha256::digest(folder.to_string_lossy().to_lowercase().as_bytes());
        d.iter().take(8).map(|b| format!("{b:02x}")).collect()
    }

    fn create(dir: &Path, what: &str) -> Option<Self> {
        // SAFETY: a plain call; resets itself after one wait.
        let h = unsafe { CreateEventW(null(), 0, 0, Self::name(dir, what).as_ptr()) };
        (!h.is_null()).then_some(Self(h))
    }

    fn open(dir: &Path, what: &str) -> Option<Self> {
        // SAFETY: a plain call.
        let h = unsafe { OpenEventW(EVENT_MODIFY_STATE | SYNCHRONIZATION_SYNCHRONIZE, 0, Self::name(dir, what).as_ptr()) };
        (!h.is_null()).then_some(Self(h))
    }

    fn set(&self) {
        // SAFETY: an open event.
        unsafe { SetEvent(self.0) };
    }

    fn wait(&self, ms: u32) -> bool {
        // SAFETY: an open event.
        unsafe { WaitForSingleObject(self.0, ms) == WAIT_OBJECT_0 }
    }
}

impl Drop for Event {
    fn drop(&mut self) {
        // SAFETY: our own handle.
        unsafe { CloseHandle(self.0) };
    }
}

pub fn show_running_copy(dir: &Path, background_flag: &str) -> bool {
    // `--mcp` wanted the app and it's there: nothing to show.
    if std::env::args().skip(1).any(|a| a == background_flag) {
        return true;
    }
    let until = Instant::now() + Duration::from_secs(5);
    // It may have started only a moment ago.
    let (show, shown) = loop {
        if let (Some(a), Some(b)) = (Event::open(dir, "show"), Event::open(dir, "shown")) {
            break (a, b);
        }
        if Instant::now() > until {
            return false;
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    // This process was just started by the user and may hand the foreground on.
    // SAFETY: a plain call.
    unsafe { AllowSetForegroundWindow(ASFW_ANY) };
    show.set();
    shown.wait(until.saturating_duration_since(Instant::now()).as_millis().max(1000) as u32)
}

pub fn running_copy_found(dir: &Path) -> bool {
    Event::open(dir, "show").is_some()
}

/// Answers [`show_running_copy`] of a second start for as long as the app runs.
fn answer_second_starts(app: &AppHandle, dir: &Path) {
    let (Some(show), Some(shown)) = (Event::create(dir, "show"), Event::create(dir, "shown")) else {
        return;
    };
    let app = app.clone();
    // No texts are made on this thread.
    #[allow(clippy::disallowed_methods)]
    std::thread::spawn(move || {
        let shown = std::sync::Arc::new(std::sync::Mutex::new(shown));
        while show.wait(INFINITE) {
            let (a, shown) = (app.clone(), shown.clone());
            // Said only by the main thread: a window that hangs doesn't answer.
            let _ = app.run_on_main_thread(move || {
                show_window(&a);
                if let Ok(s) = shown.lock() {
                    s.set();
                }
            });
        }
    });
}

pub fn other_instances(_: &str) -> Vec<Option<PathBuf>> {
    Vec::new()
}

pub fn bundle_id_at(_: &Path) -> Option<String> {
    None
}

pub fn on_apps_change(_: impl Fn() + Send + Sync + 'static) {}

// ---- The window ---------------------------------------------------------------------------------

pub fn show_window(app: &AppHandle) {
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.show();
        let _ = w.unminimize();
        let _ = w.set_focus();
    }
}

struct Messages {
    app: AppHandle,
    on_clock: Box<dyn Fn() + Send + Sync>,
}

static MESSAGES: OnceLock<Messages> = OnceLock::new();

const TRAY: &str = "main";
/// `ENDSESSION_CRITICAL`: Windows doesn't wait for anybody.
const ENDSESSION_CRITICAL: isize = 0x4000_0000;
/// The first an application can be asked. Everybody starts with 0x280, WebView2 too.
const ASKED_FIRST: u32 = 0x3FF;

/// Signing out, restarting and shutting down ask every window first. With a transaction open or
/// edits not saved the answer is no, with the reason Windows shows on its "apps are preventing
/// shutdown" screen; the page then asks (`quit-requested`), as with ⌘Q on macOS.
fn query_end_session(hwnd: HWND, m: &Messages, lparam: LPARAM) -> Option<LRESULT> {
    if lparam & ENDSESSION_CRITICAL != 0 || !crate::commands::library::must_confirm_quit(&m.app) {
        return None;
    }
    // SAFETY: this thread's window.
    unsafe { ShutdownBlockReasonCreate(hwnd, wide(trs!(PLATFORM_SHUTDOWN_BLOCKED)).as_ptr()) };
    show_window(&m.app);
    let _ = m.app.emit("quit-requested", ());
    Some(0)
}

unsafe extern "system" fn window_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM, _: usize, _: usize) -> LRESULT {
    if let Some(m) = MESSAGES.get() {
        match msg {
            WM_QUERYENDSESSION => {
                if let Some(r) = query_end_session(hwnd, m, lparam) {
                    return r;
                }
            }
            // Cancelled by somebody (perhaps us): the reason no longer stands.
            WM_ENDSESSION if wparam == 0 => {
                ShutdownBlockReasonDestroy(hwnd);
            }
            WM_POWERBROADCAST if wparam as u32 == PBT_APMRESUMEAUTOMATIC => (m.on_clock)(),
            WM_TIMECHANGE => (m.on_clock)(),
            // The time zone was changed ("intl").
            WM_SETTINGCHANGE if wparam == 0 && lparam != 0 => {
                let p = lparam as *const u16;
                if "intl".encode_utf16().chain([0]).enumerate().all(|(i, c)| *p.add(i) == c) {
                    (m.on_clock)();
                }
            }
            // The window is hidden, not closed, while scheduled tasks are on: the icon next to
            // the clock is then the way back to it.
            WM_SHOWWINDOW => {
                if let Some(t) = m.app.tray_by_id(TRAY) {
                    let _ = t.set_visible(wparam == 0);
                }
            }
            _ => {}
        }
    }
    DefSubclassProc(hwnd, msg, wparam, lparam)
}

fn tray_menu(app: &AppHandle) -> tauri::Result<tauri::menu::Menu<tauri::Wry>> {
    use tauri::menu::{Menu, MenuItem};
    let name = &app.package_info().name;
    // Handled by `menu::handle` like the menu's own items.
    Menu::with_items(
        app,
        &[
            &MenuItem::with_id(app, "show_window", tr!(PLATFORM_TRAY_OPEN, name), true, None::<&str>)?,
            &MenuItem::with_id(app, "quit", tr!(MENU_QUIT, name), true, None::<&str>)?,
        ],
    )
}

/// The texts of the icon's menu, after the language was changed.
pub fn refresh_texts(app: &AppHandle) {
    if let (Some(t), Ok(m)) = (app.tray_by_id(TRAY), tray_menu(app)) {
        let _ = t.set_menu(Some(m));
    }
}

fn tray(app: &AppHandle, visible: bool) -> tauri::Result<()> {
    use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
    let mut b = TrayIconBuilder::with_id(TRAY)
        .tooltip(&app.package_info().name)
        .menu(&tray_menu(app)?)
        .show_menu_on_left_click(false)
        .on_tray_icon_event(|t, e| {
            if let TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. } = e {
                show_window(t.app_handle());
            }
        });
    if let Some(i) = app.default_window_icon() {
        b = b.icon(i.clone());
    }
    b.build(app)?.set_visible(visible)
}

pub fn set_up(app: &AppHandle, agent_dir: &Path, on_clock: impl Fn() + Send + Sync + 'static) {
    let _ = MESSAGES.set(Messages { app: app.clone(), on_clock: Box::new(on_clock) });
    super::notify::remember(app);
    answer_second_starts(app, agent_dir);
    let background = std::env::args().any(|a| a == crate::agent::shim::BACKGROUND_FLAG);
    if let Err(e) = tray(app, background) {
        eprintln!("db-client: no icon in the notification area: {e}");
    }
    let Some(window) = app.get_webview_window("main") else { return };
    if let Ok(h) = window.hwnd() {
        // SAFETY: `setup` runs on the window's thread; the procedure is never removed.
        unsafe {
            SetWindowSubclass(h.0 as HWND, Some(window_proc), 1, 0);
            // PCs with modern standby only tell windows that asked.
            RegisterSuspendResumeNotification(h.0 as HANDLE, DEVICE_NOTIFY_WINDOW_HANDLE);
            // Windows goes on to the next program only when one has agreed. Asked after WebView2's
            // processes, we could still say no, but the page was gone: a black window, with the
            // transaction open behind it.
            SetProcessShutdownParameters(ASKED_FIRST, 0);
        }
    }
    let _ = window.with_webview(|wv| {
        use webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2Settings4;
        use windows::core::Interface;
        // WebView2 must not offer to keep what is typed into password fields: it would be a
        // second store of passwords next to ours. Tauri has a setting for the other form data.
        let off = || -> windows::core::Result<()> {
            // SAFETY: on the web view's thread, which `with_webview` runs this on.
            unsafe {
                let s: ICoreWebView2Settings4 = wv.controller().CoreWebView2()?.Settings()?.cast()?;
                s.SetIsPasswordAutosaveEnabled(false)
            }
        };
        if let Err(e) = off() {
            eprintln!("db-client: WebView2's password saving could not be turned off: {e}");
        }
    });
}

/// WebView2 draws covered windows as far as walkthroughs need it.
pub fn keep_painting(_: &tauri::WebviewWindow) {}

/// `ClearBrowsingData` for the local storage alone. (Runtimes before 107 don't have it.)
pub fn clear_web_storage(window: &tauri::WebviewWindow, done: tokio::sync::oneshot::Sender<bool>) {
    let _ = window.with_webview(|wv| {
        use webview2_com::ClearBrowsingDataCompletedHandler;
        use webview2_com::Microsoft::Web::WebView2::Win32::{ICoreWebView2Profile2, ICoreWebView2_13, COREWEBVIEW2_BROWSING_DATA_KINDS_LOCAL_STORAGE};
        use windows::core::Interface;
        let clear = || -> windows::core::Result<()> {
            let finished = ClearBrowsingDataCompletedHandler::create(Box::new(move |r| {
                let _ = done.send(r.is_ok());
                Ok(())
            }));
            // SAFETY: on the web view's thread, which `with_webview` runs this on; it keeps the
            // handler until it has run.
            unsafe {
                let profile: ICoreWebView2Profile2 = wv.controller().CoreWebView2()?.cast::<ICoreWebView2_13>()?.Profile()?.cast()?;
                profile.ClearBrowsingData(COREWEBVIEW2_BROWSING_DATA_KINDS_LOCAL_STORAGE, &finished)
            }
        };
        if let Err(e) = clear() {
            eprintln!("db-client: the web view's storage could not be written anew: {e}");
        }
    });
}

pub fn on_run_event(_: &AppHandle, _: &tauri::RunEvent) {}

/// The one format that covers the history, the cloud clipboard and clipboard managers.
pub fn copy_secret(text: String) -> Result<(), arboard::Error> {
    use arboard::SetExtWindows;
    arboard::Clipboard::new()?.set().exclude_from_monitoring().text(text)
}

/// Undo and redo in the focused field, from the menu: the key itself, as muda does for copy and
/// paste.
pub fn press_ctrl(key: char) {
    let input = |vk: u16, up: bool| INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT { wVk: vk, wScan: 0, dwFlags: if up { KEYEVENTF_KEYUP } else { 0 }, time: 0, dwExtraInfo: 0 },
        },
    };
    let k = key.to_ascii_uppercase() as u16;
    let keys = [input(VK_CONTROL, false), input(k, false), input(k, true), input(VK_CONTROL, true)];
    // SAFETY: four initialized events.
    let sent = unsafe { SendInput(keys.len() as u32, keys.as_ptr(), size_of::<INPUT>() as i32) };
    let _ = check((sent == keys.len() as u32) as i32);
}

// ---- The system, for 报告问题 ------------------------------------------------------------------

fn version_value(name: &str, dword: bool) -> Option<String> {
    use windows_sys::Win32::System::Registry::{RegGetValueW, HKEY_LOCAL_MACHINE, RRF_RT_REG_DWORD, RRF_RT_REG_SZ};
    let key = super::wide(r"SOFTWARE\Microsoft\Windows NT\CurrentVersion");
    let value = super::wide(name);
    if dword {
        let mut v: u32 = 0;
        let mut len = std::mem::size_of::<u32>() as u32;
        // SAFETY: NUL-terminated names; a DWORD and its size.
        let r = unsafe { RegGetValueW(HKEY_LOCAL_MACHINE, key.as_ptr(), value.as_ptr(), RRF_RT_REG_DWORD, null_mut(), (&mut v as *mut u32).cast(), &mut len) };
        return (r == 0).then(|| v.to_string());
    }
    let mut buf = [0u16; 128];
    let mut len = std::mem::size_of_val(&buf) as u32;
    // SAFETY: as above; the string comes back NUL-terminated within the buffer.
    let r = unsafe { RegGetValueW(HKEY_LOCAL_MACHINE, key.as_ptr(), value.as_ptr(), RRF_RT_REG_SZ, null_mut(), buf.as_mut_ptr().cast(), &mut len) };
    if r != 0 {
        return None;
    }
    let s = String::from_utf16_lossy(buf.split(|c| *c == 0).next().unwrap_or_default());
    (!s.is_empty()).then_some(s)
}

/// "Windows 11 24H2 (build 26100.2605)". The registry's product name says "Windows 10" on 11
/// too: the build number tells them apart.
pub fn os_version() -> String {
    let build = version_value("CurrentBuildNumber", false).unwrap_or_default();
    let major = if build.parse::<u32>().is_ok_and(|b| b >= 22000) { "Windows 11" } else { "Windows 10" };
    let mut out = major.to_owned();
    if let Some(d) = version_value("DisplayVersion", false) {
        out.push(' ');
        out.push_str(&d);
    }
    if !build.is_empty() {
        out.push_str(&format!(" (build {build}"));
        if let Some(ubr) = version_value("UBR", true) {
            out.push('.');
            out.push_str(&ubr);
        }
        out.push(')');
    }
    out
}

/// "10.0.26100.2605".
pub fn system_version() -> String {
    let build = version_value("CurrentBuildNumber", false).unwrap_or_default();
    match version_value("UBR", true) {
        Some(ubr) if !build.is_empty() => format!("10.0.{build}.{ubr}"),
        _ if !build.is_empty() => format!("10.0.{build}"),
        _ => String::new(),
    }
}

// ---- The system's proxy (1.18.0) ----------------------------------------------------------------

/// What Settings › Network & internet › Proxy says for this user (or a policy for the PC).
/// "Automatically detect settings" is on in every Windows and says nothing.
pub fn proxy_settings() -> crate::update::proxy::Settings {
    use windows_sys::Win32::Foundation::GlobalFree;
    use windows_sys::Win32::Networking::WinHttp::{WinHttpGetIEProxyConfigForCurrentUser, WINHTTP_CURRENT_USER_IE_PROXY_CONFIG};
    let mut c = WINHTTP_CURRENT_USER_IE_PROXY_CONFIG { fAutoDetect: 0, lpszAutoConfigUrl: null_mut(), lpszProxy: null_mut(), lpszProxyBypass: null_mut() };
    // SAFETY: the structure is ours to fill in; its strings are NUL-terminated and ours to free.
    unsafe {
        if WinHttpGetIEProxyConfigForCurrentUser(&mut c) == 0 {
            return Default::default();
        }
        let take = |p: *mut u16| {
            if p.is_null() {
                return zeroize::Zeroizing::new(String::new());
            }
            let len = (0..).take_while(|i| *p.add(*i) != 0).count();
            let units = std::slice::from_raw_parts_mut(p, len);
            let s = zeroize::Zeroizing::new(String::from_utf16_lossy(units));
            // It can hold a password.
            zeroize::Zeroize::zeroize(units);
            GlobalFree(p.cast());
            s
        };
        let (script, server, bypass) = (take(c.lpszAutoConfigUrl), take(c.lpszProxy), take(c.lpszProxyBypass));
        let (https, socks) = crate::update::proxy::windows_server(&server);
        let other = https.is_none() && (socks || !script.is_empty());
        let bypass = bypass.split([';', ' ']).map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned).collect();
        crate::update::proxy::Settings { https, bypass, other }
    }
}

/// "x64", or "x64 on ARM64 (emulated)" on an ARM64 PC.
pub fn arch() -> String {
    use windows_sys::Win32::System::SystemInformation::{IMAGE_FILE_MACHINE, IMAGE_FILE_MACHINE_ARM64};
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, IsWow64Process2};
    let arch = super::super::arch_name();
    let (mut process, mut native): (IMAGE_FILE_MACHINE, IMAGE_FILE_MACHINE) = (0, 0);
    // SAFETY: the current process's pseudo handle; two numbers to fill in.
    let ok = unsafe { IsWow64Process2(GetCurrentProcess(), &mut process, &mut native) } != 0;
    if ok && native == IMAGE_FILE_MACHINE_ARM64 && arch != "arm64" {
        format!("{arch} on ARM64 (emulated)")
    } else {
        arch.to_owned()
    }
}


#[cfg(test)]
mod tests {
    use super::*;

    /// 1.17.0: the second start names the running copy's events by the data folder's path as
    /// it is, whatever `agent` is (a junction, removed, a folder) and however the path is cased.
    #[test]
    fn events_are_named_by_the_data_folder() {
        let d = std::env::temp_dir().join(format!("n117_events_{}", uuid::Uuid::new_v4().simple()));
        let (agent, target) = (d.join("agent"), d.join("elsewhere"));
        std::fs::create_dir_all(&target).unwrap();
        let before = Event::id(&agent);
        // A junction to elsewhere, as in the 1.16.0 walk; then removed while "running".
        let made = std::process::Command::new("cmd").args(["/C", "mklink", "/J"]).arg(&agent).arg(&target).output().unwrap();
        assert!(made.status.success(), "{made:?}");
        assert_eq!(Event::id(&agent), before);
        std::fs::remove_dir(&agent).unwrap();
        assert_eq!(Event::id(&agent), before);
        std::fs::create_dir(&agent).unwrap();
        assert_eq!(Event::id(&agent), before);
        assert_eq!(Event::id(Path::new(&agent.to_string_lossy().to_uppercase())), before);
        // Another data folder is another app.
        assert_ne!(Event::id(&target.join("agent")), before);
        // Names of this sign-in session.
        assert!(String::from_utf16_lossy(&Event::name(&agent, "show")).starts_with(r"Local\dbcubby-show-"));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn languages_are_names() {
        for l in system_languages() {
            assert!(l.len() >= 2 && l.is_ascii(), "{l}");
        }
    }

    #[test]
    fn nobody_answers_for_an_app_that_is_not_there() {
        let d = std::env::temp_dir().join(format!("win_show_{}", uuid::Uuid::new_v4().simple()));
        assert!(Event::open(&d, "show").is_none());
        let a = Event::create(&d, "show").unwrap();
        let b = Event::open(&d, "show").unwrap();
        b.set();
        assert!(a.wait(1000));
        assert!(!a.wait(10), "one wait takes it");
    }

    #[test]
    fn only_folders_and_https() {
        assert!(open_folder(Path::new(r"C:\Windows\notepad.exe")).is_err());
        assert!(open_url("file:///C:/Windows/notepad.exe").is_err());
        assert!(reveal(Path::new(r"C:\win_no_such_file")).is_err());
    }
}
