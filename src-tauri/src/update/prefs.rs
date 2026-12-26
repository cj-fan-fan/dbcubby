//! `updates.json` in the data folder (1.18.0): whether to look for updates by itself, when it
//! last did, the version to skip, and the installation under way.
//!
//! A file of its own: 1.17.0 writes `app_prefs.json` as a whole and would drop what it doesn't
//! know. It doesn't look at this one, so going back to it and forward again changes nothing.
//! What a later version adds here is kept (`more`).

use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::error::DbResult;

pub const FILE: &str = "updates.json";

const DAY: i64 = 24 * 3600 * 1000;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Prefs {
    pub auto: bool,
    /// When GitHub last answered a check (Unix, milliseconds).
    pub last_checked: Option<i64>,
    /// 跳过这个版本.
    pub skipped: Option<String>,
    pub installing: Option<Installing>,
    #[serde(flatten)]
    pub more: Map<String, Value>,
}

/// An installation this app started; read by the version that starts next.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Installing {
    pub from: String,
    pub to: String,
    pub at: i64,
    /// `to` has started since: it was put in place, whatever is installed by hand afterwards.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub done: bool,
    #[serde(flatten)]
    pub more: Map<String, Value>,
}

impl Default for Prefs {
    fn default() -> Self {
        Self { auto: true, last_checked: None, skipped: None, installing: None, more: Map::new() }
    }
}

/// Whether a day has passed since `last`. A time in the future (the clock was set back since)
/// counts as never.
pub fn due(last: Option<i64>, now: i64) -> bool {
    last.is_none_or(|l| l > now || now.saturating_sub(l) >= DAY)
}

pub struct Store {
    path: PathBuf,
    prefs: Mutex<Prefs>,
}

impl Store {
    pub fn load(dir: &Path) -> Self {
        let path = dir.join(FILE);
        Self { prefs: Mutex::new(read(&path)), path }
    }

    fn lock(&self) -> MutexGuard<'_, Prefs> {
        self.prefs.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn get(&self) -> Prefs {
        self.lock().clone()
    }

    /// GitHub answered at `now`. Counts for as long as the app runs, also when it can't be
    /// written: a data folder that can't be written to is no reason to look every quarter of an hour.
    pub fn checked(&self, now: i64) {
        if self.change(|p| p.last_checked = Some(now)).is_err() {
            self.lock().last_checked = Some(now);
        }
    }

    /// Kept once written: a failed save changes nothing.
    pub fn change(&self, f: impl FnOnce(&mut Prefs)) -> DbResult<()> {
        let mut kept = self.lock();
        let mut p = kept.clone();
        f(&mut p);
        if p != *kept {
            // Never through a link that took the file's place.
            if self.path.symlink_metadata().is_ok_and(|m| m.file_type().is_symlink()) {
                return Err(crate::error::DbError::internal(format!("{FILE} is a link")));
            }
            crate::store::open_tabs::write_private_atomic(&self.path, &serde_json::to_vec(&p)?)?;
            *kept = p;
        }
        Ok(())
    }
}

/// One that can't be read is taken as none; the first change writes it anew.
fn read(path: &Path) -> Prefs {
    let Ok(meta) = path.symlink_metadata() else { return Prefs::default() };
    if !meta.is_file() || meta.len() > 64 * 1024 {
        return Prefs::default();
    }
    let Some(Value::Object(all)) = crate::platform::read_file(path).ok().and_then(|b| serde_json::from_slice(&b).ok()) else {
        return Prefs::default();
    };
    // Each by itself: one of a kind this version doesn't know doesn't take the others along.
    let mut p = Prefs::default();
    for (k, v) in all {
        match (k.as_str(), &v) {
            ("auto", Value::Bool(b)) => p.auto = *b,
            ("lastChecked", _) if v.is_i64() => p.last_checked = v.as_i64(),
            ("skipped", Value::String(s)) => p.skipped = Some(s.clone()),
            ("installing", Value::Object(_)) => p.installing = serde_json::from_value(v).ok(),
            ("auto" | "lastChecked" | "skipped" | "installing", _) => {}
            _ => {
                p.more.insert(k, v);
            }
        }
    }
    p
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use serde_json::json;

    fn dir() -> PathBuf {
        let d = std::env::temp_dir().join(format!("v118_updates_{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// 补 10: by the clock on the wall, asleep or not; a time to come is no time.
    #[test]
    fn once_a_day() {
        let now = 1_800_000_000_000;
        for (last, want) in [(None, true), (Some(now), false), (Some(now - DAY + 1), false), (Some(now - DAY), true), (Some(now - 9 * DAY), true), (Some(now + 1), true), (Some(i64::MAX), true), (Some(i64::MIN), true), (Some(0), true)] {
            assert_eq!(due(last, now), want, "{last:?}");
        }
    }

    #[test]
    fn what_is_not_known_is_kept() {
        let d = dir();
        let s = Store::load(&d);
        assert_eq!(s.get(), Prefs::default());
        // Nothing is written before something changes.
        s.change(|_| {}).unwrap();
        assert!(!d.join(FILE).exists());

        std::fs::write(d.join(FILE), json!({ "auto": false, "lastChecked": 5, "skipped": 7, "channel": "beta", "installing": { "from": "1.18.0", "to": "1.19.0", "at": 1, "how": "x" } }).to_string()).unwrap();
        let s = Store::load(&d);
        let p = s.get();
        assert_eq!((p.auto, p.last_checked, p.skipped.as_deref()), (false, Some(5), None));
        s.change(|p| p.last_checked = Some(6)).unwrap();
        let v: Value = serde_json::from_slice(&std::fs::read(d.join(FILE)).unwrap()).unwrap();
        assert_eq!((&v["channel"], &v["installing"]["how"], &v["lastChecked"]), (&json!("beta"), &json!("x"), &json!(6)));
        assert!(crate::platform::is_private_file(&d.join(FILE)));
        std::fs::remove_dir_all(&d).unwrap();
    }

    /// A check whose time can't be saved (the data folder can't be written to) still counts for
    /// this run, so the app doesn't check again at once; a setting the user changes has to be saved,
    /// or the change fails.
    #[test]
    fn a_look_counts_even_if_it_cannot_be_written() {
        let d = dir();
        let s = Store::load(&d);
        s.change(|p| p.auto = true).unwrap();
        // The folder is gone, as good as one that can't be written to.
        std::fs::remove_dir_all(&d).unwrap();
        std::fs::write(&d, b"").unwrap();
        s.checked(1_800_000_000_000);
        assert_eq!(s.get().last_checked, Some(1_800_000_000_000));
        // What the user sets is another matter: that has to be there next time.
        assert!(s.change(|p| p.auto = false).is_err() && s.get().auto);
        std::fs::remove_file(&d).unwrap();
    }

    #[test]
    fn a_broken_file_is_none_and_a_link_is_not_followed() {
        let d = dir();
        std::fs::write(d.join(FILE), b"{\"auto\":fal").unwrap();
        let s = Store::load(&d);
        assert_eq!(s.get(), Prefs::default());
        s.change(|p| p.auto = false).unwrap();
        assert!(!Store::load(&d).get().auto);
        #[cfg(unix)]
        {
            let other = d.join("other.json");
            std::fs::write(&other, b"{\"auto\":false}").unwrap();
            std::fs::remove_file(d.join(FILE)).unwrap();
            std::os::unix::fs::symlink(&other, d.join(FILE)).unwrap();
            let s = Store::load(&d);
            assert!(s.get().auto);
            assert!(s.change(|p| p.auto = false).is_err());
            assert!(s.get().auto, "a failed save changes nothing");
            assert_eq!(std::fs::read(&other).unwrap(), b"{\"auto\":false}");
        }
        std::fs::remove_dir_all(&d).unwrap();
    }
}
