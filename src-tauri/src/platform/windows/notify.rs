//! Notifications: toasts of the app the installer registered (the start menu's shortcut has
//! the identifier Windows knows it by). A copy that wasn't installed has none, like the
//! development build on macOS.

use std::sync::{Mutex, OnceLock};

use tauri::AppHandle;
use windows::core::{Interface, HSTRING};
use windows::Data::Xml::Dom::XmlDocument;
use windows::Foundation::TypedEventHandler;
use windows::UI::Notifications::{NotificationSetting, ToastNotification, ToastNotificationManager};

use super::super::NotifyStatus;

static APP: OnceLock<AppHandle> = OnceLock::new();
/// The last ones: a click on one is answered only while its object lives.
static SENT: Mutex<Vec<ToastNotification>> = Mutex::new(Vec::new());
const KEEP: usize = 20;

pub(super) fn remember(app: &AppHandle) {
    let _ = APP.set(app.clone());
}

fn app_id() -> Option<String> {
    let exe = std::env::current_exe().ok()?;
    super::installed_at(&exe, std::path::Path::new("")).then(crate::agent::paths::identifier)
}

pub fn notify_status() -> NotifyStatus {
    let id = app_id();
    let mut st = NotifyStatus { state: "unbundled".into(), alerts: false, style: "none".into(), center: false, bundle_id: id.clone() };
    let Some(id) = id else { return st };
    let setting = ToastNotificationManager::CreateToastNotifierWithId(&HSTRING::from(id)).and_then(|n| n.Setting());
    let on = match setting {
        Ok(NotificationSetting::Enabled) => true,
        Ok(_) => false,
        Err(_) => {
            st.state = "unknown".into();
            return st;
        }
    };
    st.state = if on { "authorized" } else { "denied" }.into();
    st.style = if on { "banner" } else { "none" }.into();
    st.alerts = on;
    st.center = on;
    st
}

/// Windows doesn't ask: apps may, until the user turns them off in Settings.
pub fn request_notify_permission(_: u64) -> Result<bool, String> {
    match notify_status().state.as_str() {
        "unbundled" => Err(trs!(MACOS_DEV_BUILD_ISNT_PACKAGED_APP).into()),
        "denied" => Ok(false),
        _ => Ok(true),
    }
}

fn escaped(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            // Not allowed in XML at all.
            c if c.is_control() && !matches!(c, '\n' | '\t') => out.push(' '),
            '\u{fffe}' | '\u{ffff}' => out.push(' '),
            c => out.push(c),
        }
    }
    out
}

pub fn send_notification(title: &str, body: &str) -> Result<String, String> {
    let Some(app) = app_id() else {
        return Err(trs!(MACOS_DEV_BUILD_ISNT_PACKAGED_APP).into());
    };
    let id = uuid::Uuid::new_v4().simple().to_string();
    let send = || -> windows::core::Result<()> {
        let xml = XmlDocument::new()?;
        xml.LoadXml(&HSTRING::from(format!(
            "<toast><visual><binding template=\"ToastGeneric\"><text>{}</text><text>{}</text></binding></visual></toast>",
            escaped(title),
            escaped(body)
        )))?;
        let toast = ToastNotification::CreateToastNotification(&xml)?;
        // At most 16 characters on the oldest Windows 10 versions.
        toast.SetTag(&HSTRING::from(&id[..16]))?;
        toast.Activated(&TypedEventHandler::new(|_, _| {
            if let Some(app) = APP.get() {
                let a = app.clone();
                let _ = app.run_on_main_thread(move || super::show_window(&a));
            }
            Ok(())
        }))?;
        ToastNotificationManager::CreateToastNotifierWithId(&HSTRING::from(&app))?.Show(&toast)?;
        if let Ok(mut sent) = SENT.lock() {
            if sent.len() >= KEEP {
                sent.remove(0);
            }
            sent.push(toast);
        }
        Ok(())
    };
    send().map(|()| id[..16].to_owned()).map_err(|e| e.message())
}

/// Windows puts it in the list a moment after `Show` returned.
pub fn notification_delivered(id: &str) -> Option<bool> {
    let app = app_id()?;
    let in_list = || -> windows::core::Result<bool> {
        let all = ToastNotificationManager::History()?.GetHistoryWithId(&HSTRING::from(&app))?;
        for t in &all {
            if t.cast::<ToastNotification>()?.Tag()? == id {
                return Ok(true);
            }
        }
        Ok(false)
    };
    for _ in 0..10 {
        if in_list().ok()? {
            return Some(true);
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    Some(false)
}

pub fn notify(title: &str, body: &str) -> bool {
    if app_id().is_none() {
        return false;
    }
    let (title, body) = (title.to_owned(), body.to_owned());
    // The title and body are already worded.
    #[allow(clippy::disallowed_methods)]
    std::thread::spawn(move || {
        if notify_status().state != "denied" {
            if let Err(e) = send_notification(&title, &body) {
                eprintln!("db-client: notification not sent: {e}");
            }
        }
    });
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn texts_are_xml() {
        assert_eq!(escaped("<a> & \"b\" 'c'\u{1}\n"), "&lt;a&gt; &amp; &quot;b&quot; &apos;c&apos; \n");
        let d = XmlDocument::new().unwrap();
        d.LoadXml(&HSTRING::from(format!("<t>{}</t>", escaped("备份 <失败> & \u{0}")))).unwrap();
    }
}
