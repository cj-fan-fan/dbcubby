//! What the structure and data comparisons remember per source → target pair (objects,
//! options, filters): `schema_diff.json` / `data_diff.json` in the app's data directory. The most recently used 100
//! pairs are kept; `last` is the pair used most recently, to fill in a new comparison.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::DbResult;

const MAX_PAIRS: usize = 100;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct File {
    #[serde(default)]
    pairs: BTreeMap<String, (i64, Value)>,
    #[serde(default)]
    last: Option<String>,
}

pub struct DiffPrefs {
    path: PathBuf,
    file: Mutex<File>,
}

impl DiffPrefs {
    pub fn load(dir: &Path) -> Self {
        Self::load_named(dir, "schema_diff.json")
    }

    pub fn load_named(dir: &Path, file: &str) -> Self {
        let path = dir.join(file);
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

    /// The pair's settings; no key: those of the pair used last.
    pub fn get(&self, key: Option<&str>) -> Option<Value> {
        let f = self.lock();
        let key = key.map(str::to_owned).or_else(|| f.last.clone())?;
        f.pairs.get(&key).map(|(_, v)| v.clone())
    }

    pub fn save(&self, key: &str, value: Value, now: i64) -> DbResult<()> {
        let mut kept = self.lock();
        let mut f = kept.clone();
        f.pairs.insert(key.to_owned(), (now, value));
        f.last = Some(key.to_owned());
        if f.pairs.len() > MAX_PAIRS {
            let mut by_age: Vec<(i64, String)> =
                f.pairs.iter().map(|(k, (t, _))| (*t, k.clone())).collect();
            by_age.sort();
            for (_, k) in by_age.into_iter().take(f.pairs.len() - MAX_PAIRS) {
                f.pairs.remove(&k);
            }
        }
        if let Some(dir) = self.path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let tmp = self.path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_vec(&f)?)?;
        crate::platform::replace_file(&tmp, &self.path)?;
        // Kept once written: a failed save changes nothing.
        *kept = f;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remembers_pairs_and_the_last_one() {
        let dir =
            std::env::temp_dir().join(format!("dbclient-diff-prefs-{}", uuid::Uuid::new_v4()));
        let p = DiffPrefs::load(&dir);
        assert!(p.get(None).is_none());
        p.save("a→b", serde_json::json!({"x": 1}), 1).unwrap();
        p.save("c→d", serde_json::json!({"x": 2}), 2).unwrap();
        let again = DiffPrefs::load(&dir);
        assert_eq!(again.get(Some("a→b")).unwrap()["x"], 1);
        assert_eq!(again.get(None).unwrap()["x"], 2);
        for i in 0..(MAX_PAIRS + 3) {
            again
                .save(&format!("k{i}"), Value::Null, 10 + i as i64)
                .unwrap();
        }
        assert!(DiffPrefs::load(&dir).get(Some("a→b")).is_none());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A save that fails leaves memory as the file is; trying again works.
    #[test]
    fn a_failed_write_changes_nothing() {
        let dir = std::env::temp_dir().join(format!("dbclient-stuck-{}", uuid::Uuid::new_v4()));
        let s = DiffPrefs::load(&dir);
        s.save("a", Value::from(1), 1).unwrap();
        let stuck = crate::store::Stuck::new(&s.path);
        assert!(s.save("a", Value::from(2), 2).is_err());
        assert!(s.save("b", Value::from(3), 3).is_err());
        assert_eq!((s.get(None), s.get(Some("b"))), (Some(Value::from(1)), None));
        stuck.free();
        assert_eq!(DiffPrefs::load(&dir).get(None), Some(Value::from(1)));
        s.save("b", Value::from(3), 3).unwrap();
        assert_eq!(s.get(None), Some(Value::from(3)));
        assert_eq!(DiffPrefs::load(&dir).get(None), Some(Value::from(3)));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
