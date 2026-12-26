//! The test data generator's settings, remembered per connection and table / collection /
//! Redis database (`datagen.json` in the app's data directory): generators per column, row
//! count, locale, commit mode… The UI stores what it shows; the most recently used 500 entries
//! are kept. Deleting a connection drops its entries.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::DbResult;

const MAX_ENTRIES: usize = 500;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct File {
    #[serde(default)]
    entries: BTreeMap<String, (i64, Value)>,
}

pub struct DatagenPrefs {
    path: PathBuf,
    file: Mutex<File>,
}

/// `<connection id>\u{1f}<place>`: entries of a connection share the prefix.
pub fn key(conn_id: &str, place: &str) -> String {
    format!("{conn_id}\u{1f}{place}")
}

impl DatagenPrefs {
    pub fn load(dir: &Path) -> Self {
        let path = dir.join("datagen.json");
        let file = crate::platform::read_file(&path)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        Self {
            path,
            file: Mutex::new(file),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, File> {
        self.file.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn get(&self, conn_id: &str, place: &str) -> Option<Value> {
        self.lock()
            .entries
            .get(&key(conn_id, place))
            .map(|(_, v)| v.clone())
    }

    // Every change is made on a copy and kept once written: when the file can't be written,
    // the settings stay what the file has.

    pub fn save(&self, conn_id: &str, place: &str, value: Value, now: i64) -> DbResult<()> {
        let mut kept = self.lock();
        let mut f = kept.clone();
        f.entries.insert(key(conn_id, place), (now, value));
        if f.entries.len() > MAX_ENTRIES {
            let mut by_age: Vec<(i64, String)> = f
                .entries
                .iter()
                .map(|(k, (t, _))| (*t, k.clone()))
                .collect();
            by_age.sort();
            let extra = f.entries.len() - MAX_ENTRIES;
            for (_, k) in by_age.into_iter().take(extra) {
                f.entries.remove(&k);
            }
        }
        self.write(&f)?;
        *kept = f;
        Ok(())
    }

    pub fn remove_connection(&self, conn_id: &str) -> DbResult<()> {
        let mut kept = self.lock();
        let mut f = kept.clone();
        let prefix = key(conn_id, "");
        let before = f.entries.len();
        f.entries.retain(|k, _| !k.starts_with(&prefix));
        if f.entries.len() == before {
            return Ok(());
        }
        self.write(&f)?;
        *kept = f;
        Ok(())
    }

    fn write(&self, f: &File) -> DbResult<()> {
        if let Some(dir) = self.path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let tmp = self.path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_vec(f)?)?;
        crate::platform::replace_file(&tmp, &self.path)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remembers_per_connection_and_place() {
        let dir =
            std::env::temp_dir().join(format!("dbclient-datagen-prefs-{}", uuid::Uuid::new_v4()));
        let p = DatagenPrefs::load(&dir);
        assert!(p.get("a", "t").is_none());
        p.save(
            "a",
            "db\u{1f}public\u{1f}users",
            serde_json::json!({"rows": 5}),
            1,
        )
        .unwrap();
        p.save("b", "x", serde_json::json!({"rows": 7}), 2).unwrap();
        let again = DatagenPrefs::load(&dir);
        assert_eq!(
            again.get("a", "db\u{1f}public\u{1f}users").unwrap()["rows"],
            5
        );
        again.remove_connection("a").unwrap();
        let again = DatagenPrefs::load(&dir);
        assert!(again.get("a", "db\u{1f}public\u{1f}users").is_none());
        assert_eq!(again.get("b", "x").unwrap()["rows"], 7);
        for i in 0..(MAX_ENTRIES + 2) {
            again
                .save("c", &format!("k{i}"), Value::Null, 10 + i as i64)
                .unwrap();
        }
        assert!(DatagenPrefs::load(&dir).get("b", "x").is_none());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A save that fails leaves memory as the file is; trying again works.
    #[test]
    fn a_failed_write_changes_nothing() {
        let dir = std::env::temp_dir().join(format!("dbclient-stuck-{}", uuid::Uuid::new_v4()));
        let s = DatagenPrefs::load(&dir);
        s.save("c", "t", Value::from(1), 1).unwrap();
        let stuck = crate::store::Stuck::new(&s.path);
        assert!(s.save("c", "t", Value::from(2), 2).is_err());
        assert!(s.remove_connection("c").is_err());
        assert_eq!(s.get("c", "t"), Some(Value::from(1)));
        stuck.free();
        assert_eq!(DatagenPrefs::load(&dir).get("c", "t"), Some(Value::from(1)));
        s.save("c", "t", Value::from(2), 2).unwrap();
        assert_eq!(DatagenPrefs::load(&dir).get("c", "t"), Some(Value::from(2)));
        s.remove_connection("c").unwrap();
        assert_eq!((s.get("c", "t"), DatagenPrefs::load(&dir).get("c", "t")), (None, None));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
