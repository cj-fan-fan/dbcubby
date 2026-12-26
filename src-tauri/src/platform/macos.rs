//! macOS: asking before the app is terminated from outside the app.
//!
//! ⌘Q, the app menu's Quit and closing the window go through `library::request_quit`. The
//! Dock's Quit, logging out, restarting and shutting down instead send the app
//! `terminate:`, which only asks the application delegate's `applicationShouldTerminate:`.
//! tao's delegate does not implement it, so the method is added to its class at startup:
//! with an open transaction or unsaved table edits it cancels the termination and asks the
//! UI (`quit-requested`); the UI then commits / rolls back / saves and quits by itself. A
//! logout or shutdown that was cancelled this way has to be started again (macOS says which
//! app stopped it).

use std::ffi::c_char;
use std::sync::OnceLock;

use objc2::runtime::{AnyClass, AnyObject, Imp, Sel};
use objc2::{msg_send, sel};
use tauri::{AppHandle, Emitter};

use super::NotifyStatus;

static APP: OnceLock<AppHandle> = OnceLock::new();

/// `NSApplicationTerminateReply`.
const TERMINATE_CANCEL: usize = 0;
const TERMINATE_NOW: usize = 1;

unsafe extern "C-unwind" fn should_terminate(
    _this: *mut AnyObject,
    _cmd: Sel,
    _sender: *mut AnyObject,
) -> usize {
    match APP.get() {
        Some(app) if crate::commands::library::must_confirm_quit(app) => {
            let _ = app.emit("quit-requested", ());
            TERMINATE_CANCEL
        }
        _ => TERMINATE_NOW,
    }
}

/// Adds `applicationShouldTerminate:` to the app delegate. Call on the main thread once the
/// event loop exists (Tauri's `setup`).
pub fn install_terminate_hook(app: &AppHandle) {
    if APP.set(app.clone()).is_err() {
        return;
    }
    unsafe {
        let Some(ns_app_class) = AnyClass::get(c"NSApplication") else {
            return;
        };
        let ns_app: *mut AnyObject = msg_send![ns_app_class, sharedApplication];
        if ns_app.is_null() {
            return;
        }
        let delegate: *mut AnyObject = msg_send![ns_app, delegate];
        if delegate.is_null() {
            eprintln!(
                "db-client: no application delegate; quitting from the Dock will not ask first"
            );
            return;
        }
        let class = objc2::ffi::object_getClass(delegate) as *mut AnyClass;
        let imp: Imp = std::mem::transmute::<
            unsafe extern "C-unwind" fn(*mut AnyObject, Sel, *mut AnyObject) -> usize,
            Imp,
        >(should_terminate);
        // NSApplicationTerminateReply (NSUInteger) applicationShouldTerminate:(NSApplication *)
        let types = c"Q@:@".as_ptr() as *const c_char;
        let selector = sel!(applicationShouldTerminate:);
        if !objc2::ffi::class_addMethod(class, selector, imp, types).as_bool() {
            objc2::ffi::class_replaceMethod(class, selector, imp, types);
        }
        // AppKit may look the delegate's methods up when it is set: set it again.
        let _: () = msg_send![ns_app, setDelegate: delegate];
    }
}

// ---- Scheduled tasks (1.6.0): waking up and notifications ------------------------------

use block2::RcBlock;
use objc2::runtime::Bool;

#[link(name = "UserNotifications", kind = "framework")]
extern "C" {}

fn ns_string(s: &str) -> *mut AnyObject {
    let c = std::ffi::CString::new(s.replace('\0', " ")).unwrap_or_default();
    unsafe {
        let Some(cls) = AnyClass::get(c"NSString") else {
            return std::ptr::null_mut();
        };
        msg_send![cls, stringWithUTF8String: c.as_ptr()]
    }
}

/// Calls `f` when the Mac wakes from sleep, the clock is set or the time zone changes: the
/// scheduler's timer (monotonic, stopped while asleep) is then re-planned at once.
pub fn on_wake_or_clock_change(f: impl Fn() + Send + Sync + 'static) {
    observe(
        &[
            (Center::Workspace, "NSWorkspaceDidWakeNotification"),
            (Center::Default, "NSSystemClockDidChangeNotification"),
            (Center::Default, "NSSystemTimeZoneDidChangeNotification"),
        ],
        f,
    );
}

/// Calls `f` (on the main thread) when any app was opened or quit.
pub fn on_apps_change(f: impl Fn() + Send + Sync + 'static) {
    observe(
        &[
            (Center::Workspace, "NSWorkspaceDidLaunchApplicationNotification"),
            (Center::Workspace, "NSWorkspaceDidTerminateApplicationNotification"),
        ],
        f,
    );
}

#[derive(Clone, Copy)]
enum Center {
    Workspace,
    Default,
}

fn observe(names: &[(Center, &str)], f: impl Fn() + Send + Sync + 'static) {
    let f = std::sync::Arc::new(f);
    unsafe {
        let (Some(workspace), Some(center_class)) = (
            AnyClass::get(c"NSWorkspace"),
            AnyClass::get(c"NSNotificationCenter"),
        ) else {
            return;
        };
        let ws: *mut AnyObject = msg_send![workspace, sharedWorkspace];
        let ws_center: *mut AnyObject = msg_send![ws, notificationCenter];
        let default_center: *mut AnyObject = msg_send![center_class, defaultCenter];
        for (center, name) in names {
            let center = match center {
                Center::Workspace => ws_center,
                Center::Default => default_center,
            };
            if center.is_null() {
                continue;
            }
            let f = f.clone();
            let block = RcBlock::new(move |_note: *mut AnyObject| f());
            let nil: *mut AnyObject = std::ptr::null_mut();
            // The observer token is kept by the center for the life of the app.
            let _token: *mut AnyObject = msg_send![
                center,
                addObserverForName: ns_string(name),
                object: nil,
                queue: nil,
                usingBlock: &*block
            ];
        }
    }
}

/// Whether the app runs from a bundle (`.app`): notifications need one. `tauri dev` runs the
/// bare binary.
fn bundled() -> bool {
    unsafe {
        let Some(cls) = AnyClass::get(c"NSBundle") else {
            return false;
        };
        let main: *mut AnyObject = msg_send![cls, mainBundle];
        if main.is_null() {
            return false;
        }
        let ident: *mut AnyObject = msg_send![main, bundleIdentifier];
        let path: *mut AnyObject = msg_send![main, bundlePath];
        if ident.is_null() || path.is_null() {
            return false;
        }
        let utf8: *const c_char = msg_send![path, UTF8String];
        !utf8.is_null()
            && std::ffi::CStr::from_ptr(utf8)
                .to_string_lossy()
                .ends_with(".app")
    }
}

// ---- Notifications ---------------------------------------------------------------------------
//
// UNUserNotificationCenter answers through completion handlers on a queue of its own; the
// functions below wait for them (blocking: call them off the main thread and off the async
// runtime, e.g. `spawn_blocking`). A notification is only sent once macOS says the app may
// (asking first when it has not been asked), and the result is checked: nothing is reported
// as sent that the system refused.

/// `UNAuthorizationStatus`.
const AUTH_NOT_DETERMINED: isize = 0;
const AUTH_DENIED: isize = 1;
/// `UNNotificationSetting`: enabled.
const SETTING_ENABLED: isize = 2;
/// `UNAlertStyle`.
const STYLE_NONE: isize = 0;
const STYLE_BANNER: isize = 1;

fn ns_text(s: *mut AnyObject) -> Option<String> {
    if s.is_null() {
        return None;
    }
    unsafe {
        let utf8: *const c_char = msg_send![s, UTF8String];
        (!utf8.is_null()).then(|| {
            std::ffi::CStr::from_ptr(utf8)
                .to_string_lossy()
                .into_owned()
        })
    }
}

/// `NSError` as `description (domain code)`.
fn error_text(err: *mut AnyObject) -> Option<String> {
    if err.is_null() {
        return None;
    }
    unsafe {
        let desc: *mut AnyObject = msg_send![err, localizedDescription];
        let domain: *mut AnyObject = msg_send![err, domain];
        let code: isize = msg_send![err, code];
        Some(tr!(
            MACOS_DESC_DOMAIN_CODE,
            desc = ns_text(desc).unwrap_or_default(),
            domain = ns_text(domain).unwrap_or_default(),
            code
        ))
    }
}

pub fn bundle_id() -> Option<String> {
    unsafe {
        let cls = AnyClass::get(c"NSBundle")?;
        let main: *mut AnyObject = msg_send![cls, mainBundle];
        if main.is_null() {
            return None;
        }
        ns_text(msg_send![main, bundleIdentifier])
    }
}

fn center() -> Option<*mut AnyObject> {
    if !bundled() {
        return None;
    }
    unsafe {
        let cls = AnyClass::get(c"UNUserNotificationCenter")?;
        let c: *mut AnyObject = msg_send![cls, currentNotificationCenter];
        (!c.is_null()).then_some(c)
    }
}

/// `userNotificationCenter:willPresentNotification:withCompletionHandler:` — without it macOS
/// drops the banner while the app is the frontmost one (the test button is pressed in it).
unsafe extern "C-unwind" fn will_present(
    _this: *mut AnyObject,
    _cmd: Sel,
    _center: *mut AnyObject,
    _note: *mut AnyObject,
    handler: *mut block2::Block<dyn Fn(usize)>,
) {
    // UNNotificationPresentationOptionBanner | List | Sound.
    if let Some(h) = handler.as_ref() {
        h.call(((1 << 4) | (1 << 3) | (1 << 1),));
    }
}

/// Sets a delegate that shows banners while the app is in front. Main thread, at startup.
pub fn install_notification_delegate() {
    let Some(center) = center() else { return };
    unsafe {
        let Some(nsobject) = AnyClass::get(c"NSObject") else {
            return;
        };
        let name = c"DBClientNotificationDelegate";
        let class = match AnyClass::get(name) {
            Some(c) => c as *const AnyClass as *mut AnyClass,
            None => {
                let c = objc2::ffi::objc_allocateClassPair(nsobject, name.as_ptr(), 0);
                if c.is_null() {
                    return;
                }
                let imp: Imp = std::mem::transmute::<
                    unsafe extern "C-unwind" fn(
                        *mut AnyObject,
                        Sel,
                        *mut AnyObject,
                        *mut AnyObject,
                        *mut block2::Block<dyn Fn(usize)>,
                    ),
                    Imp,
                >(will_present);
                objc2::ffi::class_addMethod(
                    c,
                    sel!(userNotificationCenter:willPresentNotification:withCompletionHandler:),
                    imp,
                    c"v@:@@@?".as_ptr() as *const c_char,
                );
                objc2::ffi::objc_registerClassPair(c);
                c
            }
        };
        let delegate: *mut AnyObject = msg_send![&*class, new];
        // The center holds its delegate weakly: this one is never released.
        let _: () = msg_send![center, setDelegate: delegate];
    }
}

fn wait<T>(rx: std::sync::mpsc::Receiver<T>, secs: u64) -> Option<T> {
    rx.recv_timeout(std::time::Duration::from_secs(secs)).ok()
}

/// The app's notification settings, as System Settings has them.
pub fn notify_status() -> NotifyStatus {
    let mut st = NotifyStatus {
        state: "unbundled".into(),
        alerts: false,
        style: "none".into(),
        center: false,
        bundle_id: bundle_id(),
    };
    let Some(center) = center() else { return st };
    let (tx, rx) = std::sync::mpsc::channel::<(isize, isize, isize, isize)>();
    let done = RcBlock::new(move |s: *mut AnyObject| {
        if s.is_null() {
            return;
        }
        unsafe {
            let auth: isize = msg_send![s, authorizationStatus];
            let alert: isize = msg_send![s, alertSetting];
            let style: isize = msg_send![s, alertStyle];
            let list: isize = msg_send![s, notificationCenterSetting];
            let _ = tx.send((auth, alert, style, list));
        }
    });
    unsafe {
        let _: () = msg_send![center, getNotificationSettingsWithCompletionHandler: &*done];
    }
    let Some((auth, alert, style, list)) = wait(rx, 5) else {
        st.state = "unknown".into();
        return st;
    };
    st.state = match auth {
        AUTH_NOT_DETERMINED => "notDetermined",
        AUTH_DENIED => "denied",
        2 => "authorized",
        3 => "provisional",
        4 => "ephemeral",
        _ => "unknown",
    }
    .into();
    st.alerts = alert == SETTING_ENABLED;
    st.center = list == SETTING_ENABLED;
    st.style = match style {
        STYLE_NONE => "none",
        STYLE_BANNER => "banner",
        _ => "alert",
    }
    .into();
    st
}

/// Asks macOS for permission (it shows its dialog the first time only) and waits for the
/// answer, up to `secs`. `Ok(granted)`; `Err` with the system's error.
pub fn request_permission(secs: u64) -> Result<bool, String> {
    let Some(center) = center() else {
        return Err(trs!(MACOS_DEV_BUILD_ISNT_PACKAGED_APP).into());
    };
    let (tx, rx) = std::sync::mpsc::channel::<Result<bool, String>>();
    let done = RcBlock::new(move |granted: Bool, err: *mut AnyObject| {
        let _ = tx.send(match error_text(err) {
            Some(e) => Err(e),
            None => Ok(granted.as_bool()),
        });
    });
    unsafe {
        // UNAuthorizationOptionSound | UNAuthorizationOptionAlert.
        let options: usize = 2 | 4;
        let _: () = msg_send![
            center,
            requestAuthorizationWithOptions: options,
            completionHandler: &*done
        ];
    }
    wait(rx, secs).unwrap_or_else(|| Err(trs!(MACOS_NO_ANSWER_CAME_SYSTEMS_ALLOW).into()))
}

/// Hands a notification to Notification Center; `Ok(identifier)` once the system accepted it.
pub fn send_notification(title: &str, body: &str) -> Result<String, String> {
    let Some(center) = center() else {
        return Err(trs!(MACOS_DEV_BUILD_ISNT_PACKAGED_APP).into());
    };
    let id = uuid::Uuid::new_v4().to_string();
    let (tx, rx) = std::sync::mpsc::channel::<Option<String>>();
    unsafe {
        let (Some(content_class), Some(request_class)) = (
            AnyClass::get(c"UNMutableNotificationContent"),
            AnyClass::get(c"UNNotificationRequest"),
        ) else {
            return Err(trs!(MACOS_USERNOTIFICATIONS_ISNT_AVAILABLE_SYSTEM).into());
        };
        let content: *mut AnyObject = msg_send![content_class, new];
        let _: () = msg_send![content, setTitle: ns_string(title)];
        let _: () = msg_send![content, setBody: ns_string(body)];
        let nil: *mut AnyObject = std::ptr::null_mut();
        let request: *mut AnyObject = msg_send![
            request_class,
            requestWithIdentifier: ns_string(&id),
            content: content,
            trigger: nil
        ];
        let added = RcBlock::new(move |err: *mut AnyObject| {
            let _ = tx.send(error_text(err));
        });
        let _: () =
            msg_send![center, addNotificationRequest: request, withCompletionHandler: &*added];
        let _: () = msg_send![content, release];
    }
    match wait(rx, 10) {
        Some(None) => Ok(id),
        Some(Some(e)) => Err(e),
        None => Err(trs!(MACOS_SYSTEM_DIDNT_RESPOND_WITHIN_10_SECONDS).into()),
    }
}

/// Whether the notification `id` is in Notification Center now (delivered, not yet removed).
pub fn delivered(id: &str) -> Option<bool> {
    let center = center()?;
    let want = id.to_owned();
    let (tx, rx) = std::sync::mpsc::channel::<bool>();
    let done = RcBlock::new(move |list: *mut AnyObject| {
        let mut found = false;
        unsafe {
            if !list.is_null() {
                let n: usize = msg_send![list, count];
                for i in 0..n {
                    let note: *mut AnyObject = msg_send![list, objectAtIndex: i];
                    let req: *mut AnyObject = msg_send![note, request];
                    let ident: *mut AnyObject = msg_send![req, identifier];
                    if ns_text(ident).as_deref() == Some(want.as_str()) {
                        found = true;
                    }
                }
            }
        }
        let _ = tx.send(found);
    });
    unsafe {
        let _: () = msg_send![center, getDeliveredNotificationsWithCompletionHandler: &*done];
    }
    wait(rx, 5)
}

/// A task failed: notifies when macOS allows it, asking first if it never has. Returns at
/// once; the waiting happens on a thread of its own. `false`: no bundle (dev build).
pub fn notify(title: &str, body: &str) -> bool {
    if !bundled() {
        return false;
    }
    let (title, body) = (title.to_owned(), body.to_owned());
    // The title and body are already worded; the thread only waits on macOS.
    #[allow(clippy::disallowed_methods)]
    std::thread::spawn(move || {
        let st = notify_status();
        let allowed = match st.state.as_str() {
            "notDetermined" => request_permission(600).unwrap_or(false),
            "denied" => false,
            _ => true,
        };
        if allowed {
            if let Err(e) = send_notification(&title, &body) {
                eprintln!("db-client: notification not sent: {e}");
            }
        }
    });
    true
}

/// Dev builds only: tells the WKWebView not to stop drawing when its window is covered
/// (`_setWindowOcclusionDetectionEnabled:`, WebKit SPI; skipped when it is not there).
#[cfg(debug_assertions)]
pub fn keep_painting_when_covered(webview: *mut std::ffi::c_void) {
    let sel = sel!(_setWindowOcclusionDetectionEnabled:);
    let wk = webview as *mut AnyObject;
    if wk.is_null() {
        return;
    }
    unsafe {
        let responds: bool = msg_send![&*wk, respondsToSelector: sel];
        if responds {
            let _: () = msg_send![&*wk, _setWindowOcclusionDetectionEnabled: false];
        }
    }
}

/// `removeDataOfTypes:modifiedSince:completionHandler:` for the local storage of `webview`
/// (a WKWebView, on the main thread).
pub fn clear_web_storage(webview: *mut std::ffi::c_void, done: tokio::sync::oneshot::Sender<bool>) {
    #[link(name = "WebKit", kind = "framework")]
    extern "C" {
        static WKWebsiteDataTypeLocalStorage: *mut AnyObject;
    }
    let wk = webview as *mut AnyObject;
    let (Some(set), Some(date), false) = (AnyClass::get(c"NSSet"), AnyClass::get(c"NSDate"), wk.is_null()) else { return };
    let done = std::cell::Cell::new(Some(done));
    let finished = RcBlock::new(move || {
        if let Some(d) = done.take() {
            let _ = d.send(true);
        }
    });
    // SAFETY: documented selectors of objects that live through the calls; the store keeps the
    // block until it has run.
    unsafe {
        let config: *mut AnyObject = msg_send![wk, configuration];
        let store: *mut AnyObject = msg_send![config, websiteDataStore];
        let types: *mut AnyObject = msg_send![set, setWithObject: WKWebsiteDataTypeLocalStorage];
        let since: *mut AnyObject = msg_send![date, dateWithTimeIntervalSince1970: 0f64];
        if !store.is_null() {
            let _: () = msg_send![store, removeDataOfTypes: types, modifiedSince: since, completionHandler: &*finished];
        }
    }
}

// ---- UI language (1.10.0) -------------------------------------------------------------

fn ns_array_strings(arr: *mut AnyObject) -> Vec<String> {
    if arr.is_null() {
        return Vec::new();
    }
    unsafe {
        let count: usize = msg_send![arr, count];
        (0..count)
            .filter_map(|i| {
                let s: *mut AnyObject = msg_send![arr, objectAtIndex: i];
                ns_text(s)
            })
            .collect()
    }
}

fn user_defaults() -> Option<*mut AnyObject> {
    unsafe {
        let cls = AnyClass::get(c"NSUserDefaults")?;
        let d: *mut AnyObject = msg_send![cls, standardUserDefaults];
        (!d.is_null()).then_some(d)
    }
}

/// The user's preferred languages from the global domain (not the app's own override).
pub fn global_languages() -> Vec<String> {
    unsafe {
        if let Some(d) = user_defaults() {
            let domain: *mut AnyObject =
                msg_send![d, persistentDomainForName: ns_string("NSGlobalDomain")];
            if !domain.is_null() {
                let arr: *mut AnyObject =
                    msg_send![domain, objectForKey: ns_string("AppleLanguages")];
                let langs = ns_array_strings(arr);
                if !langs.is_empty() {
                    return langs;
                }
            }
        }
        let Some(cls) = AnyClass::get(c"NSLocale") else {
            return Vec::new();
        };
        ns_array_strings(msg_send![cls, preferredLanguages])
    }
}

/// The app's `AppleLanguages` default: `Some(lang)` makes AppKit's panels use it from the next
/// launch (this one, when called before the app is set up); `None` follows macOS.
pub fn set_app_languages(lang: Option<&str>) {
    let Some(d) = user_defaults() else { return };
    let key = ns_string("AppleLanguages");
    unsafe {
        let current: *mut AnyObject = msg_send![d, persistentDomainForName: bundle_domain()];
        let have = if current.is_null() {
            Vec::new()
        } else {
            ns_array_strings(msg_send![current, objectForKey: key])
        };
        match lang {
            Some(l) if have.first().map(String::as_str) != Some(l) || have.len() != 1 => {
                let Some(arr_cls) = AnyClass::get(c"NSArray") else {
                    return;
                };
                let arr: *mut AnyObject = msg_send![arr_cls, arrayWithObject: ns_string(l)];
                let _: () = msg_send![d, setObject: arr, forKey: key];
            }
            None if !have.is_empty() => {
                let _: () = msg_send![d, removeObjectForKey: key];
            }
            _ => {}
        }
    }
}

/// The domain `standardUserDefaults` writes the app's own defaults to: the bundle identifier,
/// or the process name when there is no bundle (the dev build, `db-client`). Reads must use
/// the same one, or a dev build never sees what it wrote.
fn app_domain() -> String {
    if let Some(id) = bundle_id() {
        return id;
    }
    unsafe {
        AnyClass::get(c"NSProcessInfo")
            .and_then(|cls| {
                let info: *mut AnyObject = msg_send![cls, processInfo];
                if info.is_null() {
                    None
                } else {
                    ns_text(msg_send![info, processName])
                }
            })
            .unwrap_or_else(|| "db-client".into())
    }
}

fn bundle_domain() -> *mut AnyObject {
    ns_string(&app_domain())
}

// ---- The app under its old name (1.15.1, `renamed.rs`) --------------------------------------

/// The identifier in a bundle's Info.plist.
pub fn bundle_id_at(path: &std::path::Path) -> Option<String> {
    unsafe {
        let cls = AnyClass::get(c"NSBundle")?;
        let b: *mut AnyObject = msg_send![cls, bundleWithPath: ns_string(path.to_str()?)];
        if b.is_null() {
            return None;
        }
        ns_text(msg_send![b, bundleIdentifier])
    }
}

/// The bundles of the other running apps with this identifier. `db-client --mcp` isn't one: it
/// never connects to the window server. Works before the event loop exists.
pub fn other_instances(identifier: &str) -> Vec<Option<std::path::PathBuf>> {
    unsafe {
        let Some(cls) = AnyClass::get(c"NSRunningApplication") else {
            return Vec::new();
        };
        let list: *mut AnyObject =
            msg_send![cls, runningApplicationsWithBundleIdentifier: ns_string(identifier)];
        if list.is_null() {
            return Vec::new();
        }
        let n: usize = msg_send![list, count];
        (0..n)
            .filter_map(|i| {
                let app: *mut AnyObject = msg_send![list, objectAtIndex: i];
                let pid: i32 = msg_send![app, processIdentifier];
                // The list may lag behind an app that just quit: ask the kernel.
                // SAFETY: signal 0 only checks that the process exists.
                if pid <= 0 || pid as u32 == std::process::id() || libc::kill(pid, 0) != 0 {
                    return None;
                }
                let url: *mut AnyObject = msg_send![app, bundleURL];
                let path = (!url.is_null())
                    .then(|| ns_text(msg_send![url, path]))
                    .flatten();
                Some(path.map(Into::into))
            })
            .collect()
    }
}

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    fn CFUserNotificationDisplayAlert(
        timeout: f64,
        flags: usize,
        icon_url: *const AnyObject,
        sound_url: *const AnyObject,
        localization_url: *const AnyObject,
        header: *const AnyObject,
        message: *const AnyObject,
        default_button: *const AnyObject,
        alternate_button: *const AnyObject,
        other_button: *const AnyObject,
        response: *mut usize,
    ) -> i32;
}

/// A question before the app exists (`NSAlert` would create the wrong kind of `NSApplication`,
/// tao makes its own). `Some(true)`: the first button; `None`: it couldn't be shown.
pub fn alert(title: &str, body: &str, yes: &str, no: &str) -> Option<bool> {
    let null: *const AnyObject = std::ptr::null();
    let mut response = 0usize;
    unsafe {
        // The app's icon instead of a generic one.
        let icon: *const AnyObject = std::env::current_exe()
            .ok()
            .and_then(|e| super::paths::bundle_of(&e))
            .map(|b| b.join("Contents/Resources/icon.icns"))
            .filter(|p| p.is_file())
            .and_then(|p| {
                let cls = AnyClass::get(c"NSURL")?;
                let u: *mut AnyObject = msg_send![cls, fileURLWithPath: ns_string(p.to_str()?)];
                Some(u.cast_const())
            })
            .unwrap_or(null);
        // kCFUserNotificationCautionAlertLevel = 2. NSString and NSURL are toll-free bridged.
        let r = CFUserNotificationDisplayAlert(
            0.0,
            2,
            icon,
            null,
            null,
            ns_string(title),
            ns_string(body),
            ns_string(yes),
            ns_string(no),
            null,
            &mut response,
        );
        // kCFUserNotificationDefaultResponse = 0, Alternate = 1, Cancel = 3.
        (r == 0).then_some(response & 3 == 0)
    }
}

// ---- The system's proxy (1.18.0) -------------------------------------------------------------

#[link(name = "SystemConfiguration", kind = "framework")]
extern "C" {
    /// The settings of 系统设置 › 网络 › 代理, as they apply now. Retained; may be null.
    fn SCDynamicStoreCopyProxies(store: *const std::ffi::c_void) -> *mut AnyObject;
}

/// What 系统设置 says about proxies. (Toll-free: a CFDictionary is an NSDictionary.) A password
/// for the proxy is in the keychain and isn't read.
pub fn proxy_settings() -> crate::update::proxy::Settings {
    objc2::rc::autoreleasepool(|_| {
        // SAFETY: null: the current settings. The dictionary is released below, after the last use.
        let all = unsafe { SCDynamicStoreCopyProxies(std::ptr::null()) };
        if all.is_null() {
            return Default::default();
        }
        let get = |key: &str| -> *mut AnyObject { unsafe { msg_send![all, objectForKey: ns_string(key)] } };
        let number = |key: &str| -> i64 {
            let n = get(key);
            let Some(class) = AnyClass::get(c"NSNumber") else { return 0 };
            // SAFETY: asked for its class first.
            unsafe {
                let is: bool = !n.is_null() && msg_send![n, isKindOfClass: class];
                if is { msg_send![n, longLongValue] } else { 0 }
            }
        };
        let text = |key: &str| -> Option<String> {
            let s = get(key);
            let class = AnyClass::get(c"NSString")?;
            // SAFETY: as above.
            let is: bool = !s.is_null() && unsafe { msg_send![s, isKindOfClass: class] };
            is.then(|| ns_text(s)).flatten().filter(|s| !s.is_empty())
        };
        let on = |key: &str| number(key) != 0;
        let https = on("HTTPSEnable").then(|| text("HTTPSProxy")).flatten().map(|host| {
            let host = if host.contains(':') && !host.starts_with('[') { format!("[{host}]") } else { host };
            zeroize::Zeroizing::new(match number("HTTPSPort") {
                p @ 1..=65535 => format!("{host}:{p}"),
                _ => host,
            })
        });
        let list = get("ExceptionsList");
        let is_list: bool = !list.is_null() && AnyClass::get(c"NSArray").is_some_and(|c| unsafe { msg_send![list, isKindOfClass: c] });
        let bypass = if is_list { ns_array_strings(list) } else { Vec::new() };
        let other = https.is_none() && (on("ProxyAutoConfigEnable") || on("SOCKSEnable"));
        // SAFETY: "Copy": ours to release.
        unsafe {
            let _: () = msg_send![all, release];
        }
        crate::update::proxy::Settings { https, bypass, other }
    })
}

/// A text of a bundle's Info.plist, read from the file (NSBundle remembers what it once read).
pub fn bundle_text_at(app: &std::path::Path, key: &str) -> Option<String> {
    objc2::rc::autoreleasepool(|_| unsafe {
        let cls = AnyClass::get(c"NSDictionary")?;
        let plist = app.join("Contents").join("Info.plist");
        let d: *mut AnyObject = msg_send![cls, dictionaryWithContentsOfFile: ns_string(plist.to_str()?)];
        if d.is_null() {
            return None;
        }
        let v: *mut AnyObject = msg_send![d, objectForKey: ns_string(key)];
        let is: bool = !v.is_null() && msg_send![v, isKindOfClass: AnyClass::get(c"NSString")?];
        is.then(|| ns_text(v)).flatten()
    })
}
