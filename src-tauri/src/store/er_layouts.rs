//! Where the user dragged the tables of an ER diagram, and the diagram's display options:
//! `er_layouts.json` in the app's data directory (release and development builds keep
//! separate files). Keyed by connection, database and schema (and the table a centred view
//! is built around); the most recently used 300 diagrams are kept.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::DbResult;

const MAX_LAYOUTS: usize = 300;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ErLayout {
    /// Table id (`schema.table` / `table`) → top-left corner.
    #[serde(default)]
    pub positions: BTreeMap<String, [f64; 2]>,
    /// The diagram's display options as the frontend keeps them.
    #[serde(default)]
    pub options: Value,
    #[serde(default)]
    pub updated_at: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct File {
    #[serde(default)]
    version: u32,
    #[serde(default)]
    layouts: BTreeMap<String, ErLayout>,
}

pub struct ErLayouts {
    path: PathBuf,
    file: Mutex<File>,
}

impl ErLayouts {
    pub fn load(dir: &Path) -> Self {
        let path = dir.join("er_layouts.json");
        let file = match crate::platform::read_file(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_else(|_| {
                let _ = crate::platform::replace_file(&path, path.with_extension("json.bak"));
                File::default()
            }),
            Err(_) => File::default(),
        };
        Self {
            path,
            file: Mutex::new(file),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, File> {
        self.file.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn get(&self, key: &str) -> Option<ErLayout> {
        self.lock().layouts.get(key).cloned()
    }

    // Every change is made on a copy and kept once written: when the file can't be written,
    // the settings stay what the file has.

    pub fn save(&self, key: &str, mut layout: ErLayout, now: i64) -> DbResult<()> {
        let mut kept = self.lock();
        let mut f = kept.clone();
        layout.updated_at = now;
        f.layouts.insert(key.to_owned(), layout);
        if f.layouts.len() > MAX_LAYOUTS {
            let mut by_age: Vec<(i64, String)> = f
                .layouts
                .iter()
                .map(|(k, l)| (l.updated_at, k.clone()))
                .collect();
            by_age.sort();
            for (_, k) in by_age.into_iter().take(f.layouts.len() - MAX_LAYOUTS) {
                f.layouts.remove(&k);
            }
        }
        self.write(&f)?;
        *kept = f;
        Ok(())
    }

    /// Forgets the dragged positions of `key` (重置布局); the options stay.
    pub fn reset(&self, key: &str) -> DbResult<()> {
        let mut kept = self.lock();
        let mut f = kept.clone();
        if let Some(l) = f.layouts.get_mut(key) {
            l.positions.clear();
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
        let file = File {
            version: 1,
            layouts: f.layouts.clone(),
        };
        std::fs::write(&tmp, serde_json::to_vec(&file)?)?;
        crate::platform::replace_file(&tmp, &self.path)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn save_reload_reset_and_trim() {
        let dir =
            std::env::temp_dir().join(format!("dbclient-er-layouts-{}", uuid::Uuid::new_v4()));
        let store = ErLayouts::load(&dir);
        let mut l = ErLayout::default();
        l.positions.insert("public.orders".into(), [10.0, 20.5]);
        l.options = serde_json::json!({ "mode": "keys" });
        store.save("c1|db|public", l.clone(), 5).unwrap();

        let again = ErLayouts::load(&dir);
        let got = again.get("c1|db|public").unwrap();
        assert_eq!(got.positions["public.orders"], [10.0, 20.5]);
        assert_eq!(got.options["mode"], "keys");
        assert_eq!(got.updated_at, 5);

        again.reset("c1|db|public").unwrap();
        let got = ErLayouts::load(&dir).get("c1|db|public").unwrap();
        assert!(got.positions.is_empty());
        assert_eq!(got.options["mode"], "keys", "options survive a reset");

        for i in 0..(MAX_LAYOUTS + 5) {
            again
                .save(&format!("k{i}"), ErLayout::default(), 100 + i as i64)
                .unwrap();
        }
        let f = ErLayouts::load(&dir);
        assert_eq!(f.lock().layouts.len(), MAX_LAYOUTS);
        assert!(f.get("c1|db|public").is_none(), "the oldest went first");
        assert!(f.get(&format!("k{}", MAX_LAYOUTS + 4)).is_some());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn damaged_file_is_set_aside() {
        let dir =
            std::env::temp_dir().join(format!("dbclient-er-layouts-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("er_layouts.json"), b"{not json").unwrap();
        let store = ErLayouts::load(&dir);
        assert!(store.get("x").is_none());
        assert!(dir.join("er_layouts.json.bak").exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A save that fails leaves memory as the file is; trying again works.
    #[test]
    fn a_failed_write_changes_nothing() {
        let dir = std::env::temp_dir().join(format!("dbclient-stuck-{}", uuid::Uuid::new_v4()));
        let s = ErLayouts::load(&dir);
        let at = |x: f64| ErLayout { positions: [("t".to_owned(), (x, 0.0).into())].into(), ..Default::default() };
        s.save("k", at(1.0), 1).unwrap();
        let before = s.get("k");
        let stuck = crate::store::Stuck::new(&s.path);
        assert!(s.save("k", at(2.0), 2).is_err());
        assert!(s.save("new", at(2.0), 2).is_err());
        assert!(s.reset("k").is_err());
        assert_eq!((s.get("k"), s.get("new")), (before.clone(), None));
        stuck.free();
        assert_eq!(ErLayouts::load(&dir).get("k"), before);
        s.reset("k").unwrap();
        assert!(s.get("k").unwrap().positions.is_empty());
        assert_eq!(ErLayouts::load(&dir).get("k"), s.get("k"));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
