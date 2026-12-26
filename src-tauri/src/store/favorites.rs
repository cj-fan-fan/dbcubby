//! Saved statements ("favorites"): `favorites.json` in the app's data directory (release and
//! development builds keep separate files). Exported and imported as JSON.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

use crate::drivers::DbKind;
use crate::error::{DbError, DbResult};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Favorite {
    #[serde(default)]
    pub id: String,
    pub name: String,
    /// Folder name; `None` / empty = top level.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder: Option<String>,
    /// The connection it belongs to; `None` = available everywhere.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conn_id: Option<String>,
    /// Name of that connection when saved (shown when the connection is gone; matched on
    /// import into another machine, where connection ids differ).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conn_name: Option<String>,
    /// Language of the statement: the database type it was written for.
    pub kind: DbKind,
    pub statement: String,
    /// Table / chart view of its result and the chart settings (1.3.0). Kept as the
    /// front end wrote it; older versions ignore it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chart: Option<serde_json::Value>,
    #[serde(default)]
    pub created_at: i64,
    #[serde(default)]
    pub updated_at: i64,
}

/// Export file.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportFile {
    #[serde(default)]
    pub app: String,
    #[serde(default)]
    pub version: u32,
    #[serde(default)]
    pub exported_at: i64,
    pub favorites: Vec<Favorite>,
}

pub struct Favorites {
    path: PathBuf,
    list: Mutex<Vec<Favorite>>,
}

impl Favorites {
    pub fn load(dir: &Path) -> Self {
        let path = dir.join("favorites.json");
        let list = match crate::platform::read_file(&path) {
            Ok(bytes) => match serde_json::from_slice::<ExportFile>(&bytes) {
                Ok(f) => f.favorites,
                Err(_) => {
                    let _ = crate::platform::replace_file(&path, path.with_extension("json.bak"));
                    Vec::new()
                }
            },
            Err(_) => Vec::new(),
        };
        Self {
            path,
            list: Mutex::new(list),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Vec<Favorite>> {
        self.list.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn list(&self) -> Vec<Favorite> {
        self.lock().clone()
    }

    // Every change is made on a copy and kept once written: when the file can't be written,
    // the list stays what the file has.

    /// Inserts or replaces by id (a new id when empty).
    pub fn save(&self, mut fav: Favorite) -> DbResult<Favorite> {
        if fav.name.trim().is_empty() {
            return Err(DbError::config(trs!(STORE_FAVORITES_NAME_CANT_EMPTY)));
        }
        if fav.statement.trim().is_empty() {
            return Err(DbError::config(trs!(STORE_NO_STATEMENT_SAVE_FAVORITE)));
        }
        fav.name = fav.name.trim().to_owned();
        fav.folder = fav
            .folder
            .map(|f| f.trim().to_owned())
            .filter(|f| !f.is_empty());
        let now = super::history::now_ms();
        let mut kept = self.lock();
        let mut list = kept.clone();
        if fav.id.is_empty() {
            fav.id = uuid::Uuid::new_v4().to_string();
            fav.created_at = now;
        } else if let Some(old) = list.iter().find(|f| f.id == fav.id) {
            fav.created_at = old.created_at;
        }
        fav.updated_at = now;
        match list.iter_mut().find(|f| f.id == fav.id) {
            Some(slot) => *slot = fav.clone(),
            None => list.push(fav.clone()),
        }
        self.persist(&list)?;
        *kept = list;
        Ok(fav)
    }

    pub fn delete(&self, id: &str) -> DbResult<()> {
        let mut kept = self.lock();
        let mut list = kept.clone();
        list.retain(|f| f.id != id);
        self.persist(&list)?;
        *kept = list;
        Ok(())
    }

    pub fn export(&self, path: &Path, app: &str) -> DbResult<usize> {
        let list = self.list();
        let file = ExportFile {
            app: app.to_owned(),
            version: 1,
            exported_at: super::history::now_ms(),
            favorites: list,
        };
        std::fs::write(path, serde_json::to_vec_pretty(&file)?).map_err(|e| {
            DbError::internal(tr!(STORE_CANT_WRITE_PATH_E, path = path.display(), e))
        })?;
        Ok(file.favorites.len())
    }

    /// Adds the favorites of an export file (or a bare array). `resolve` maps a saved
    /// connection to one on this machine: same id, else same name, else global.
    /// Entries already present unchanged are skipped. Returns (added, skipped).
    pub fn import(
        &self,
        path: &Path,
        resolve: impl Fn(Option<&str>, Option<&str>) -> Option<String>,
    ) -> DbResult<(usize, usize)> {
        let bytes = crate::platform::read_file(path)
            .map_err(|e| DbError::config(tr!(STORE_CANT_READ_PATH_E, path = path.display(), e)))?;
        let incoming: Vec<Favorite> = match serde_json::from_slice::<ExportFile>(&bytes) {
            Ok(f) => f.favorites,
            Err(_) => serde_json::from_slice::<Vec<Favorite>>(&bytes).map_err(|e| {
                DbError::config(trs!(STORE_FILE_ISNT_FAVORITES_EXPORT_FILE))
                    .with_detail(e.to_string())
            })?,
        };
        let now = super::history::now_ms();
        let mut kept = self.lock();
        let mut list = kept.clone();
        let (mut added, mut skipped) = (0, 0);
        for mut f in incoming {
            if f.name.trim().is_empty() || f.statement.trim().is_empty() {
                skipped += 1;
                continue;
            }
            let same = |o: &Favorite| {
                o.name == f.name
                    && o.statement == f.statement
                    && o.folder == f.folder
                    && o.kind == f.kind
            };
            if list.iter().any(same) {
                skipped += 1;
                continue;
            }
            if f.id.is_empty() || list.iter().any(|o| o.id == f.id) {
                f.id = uuid::Uuid::new_v4().to_string();
            }
            f.conn_id = resolve(f.conn_id.as_deref(), f.conn_name.as_deref());
            if f.created_at == 0 {
                f.created_at = now;
            }
            f.updated_at = now;
            list.push(f);
            added += 1;
        }
        self.persist(&list)?;
        *kept = list;
        Ok((added, skipped))
    }

    fn persist(&self, list: &[Favorite]) -> DbResult<()> {
        if let Some(dir) = self.path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let file = ExportFile {
            app: String::new(),
            version: 1,
            exported_at: 0,
            favorites: list.to_vec(),
        };
        let tmp = self.path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(&file)?)?;
        crate::platform::keep_private(&tmp);
        crate::platform::replace_file(&tmp, &self.path)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fav(name: &str, conn: Option<&str>) -> Favorite {
        Favorite {
            id: String::new(),
            name: name.into(),
            folder: Some(" 报表 ".into()),
            conn_id: conn.map(str::to_owned),
            conn_name: conn.map(|c| format!("name-{c}")),
            kind: DbKind::Postgres,
            statement: "SELECT 1".into(),
            chart: None,
            created_at: 0,
            updated_at: 0,
        }
    }

    #[test]
    fn save_export_import_roundtrip() {
        let dir = std::env::temp_dir().join(format!("dbclient-fav-{}", uuid::Uuid::new_v4()));
        let a = Favorites::load(&dir);
        let saved = a.save(fav("日报", Some("c1"))).unwrap();
        assert_eq!(saved.folder.as_deref(), Some("报表"));
        let mut renamed = saved.clone();
        renamed.name = "日报（新）".into();
        a.save(renamed).unwrap();
        a.save(fav("全局", None)).unwrap();
        assert_eq!(Favorites::load(&dir).list().len(), 2);

        let export = dir.join("export.json");
        assert_eq!(a.export(&export, "DBCubby").unwrap(), 2);

        // Another machine: connection c1 does not exist, but one with the same name does.
        let dir2 = std::env::temp_dir().join(format!("dbclient-fav-{}", uuid::Uuid::new_v4()));
        let b = Favorites::load(&dir2);
        let (added, skipped) = b
            .import(&export, |id, name| match (id, name) {
                (_, Some("name-c1")) => Some("local-9".into()),
                _ => None,
            })
            .unwrap();
        assert_eq!((added, skipped), (2, 0));
        let list = b.list();
        assert_eq!(
            list.iter()
                .find(|f| f.name == "日报（新）")
                .unwrap()
                .conn_id
                .as_deref(),
            Some("local-9")
        );
        // Importing again adds nothing.
        assert_eq!(b.import(&export, |_, _| None).unwrap(), (0, 2));
        // A file exported under the app's old name (up to 1.15.0): `app` is only for people.
        let text = std::fs::read_to_string(&export).unwrap();
        assert!(text.contains(r#""app": "DBCubby""#));
        std::fs::write(&export, text.replace("DBCubby", "DB Client")).unwrap();
        assert_eq!(b.import(&export, |_, _| None).unwrap(), (0, 2));
        assert!(b.import(&dir2.join("missing.json"), |_, _| None).is_err());
        std::fs::remove_dir_all(dir).unwrap();
        std::fs::remove_dir_all(dir2).unwrap();
    }

    #[test]
    fn chart_settings_survive_save_reload_and_export() {
        let dir = std::env::temp_dir().join(format!("dbclient-fav-{}", uuid::Uuid::new_v4()));
        let a = Favorites::load(&dir);
        let chart = serde_json::json!({
            "show": true,
            "spec": { "type": "line", "x": "day", "y": ["amount"], "group": null, "agg": "sum", "bucket": "week" }
        });
        let mut f = fav("每周金额", None);
        f.chart = Some(chart.clone());
        let saved = a.save(f).unwrap();
        // Reloaded from disk.
        let back = Favorites::load(&dir).list();
        assert_eq!(back[0].chart.as_ref(), Some(&chart));
        // Without a chart the field is left out of the file (older versions read it as before).
        let mut plain = saved.clone();
        plain.chart = None;
        a.save(plain).unwrap();
        let text = std::fs::read_to_string(dir.join("favorites.json")).unwrap();
        assert!(!text.contains("\"chart\""));
        // Export / import keep it; a 1.2.0 file without the field still reads.
        let mut with = Favorites::load(&dir).list()[0].clone();
        with.chart = Some(chart.clone());
        a.save(with).unwrap();
        let export = dir.join("export.json");
        a.export(&export, "DBCubby").unwrap();
        let dir2 = std::env::temp_dir().join(format!("dbclient-fav-{}", uuid::Uuid::new_v4()));
        let b = Favorites::load(&dir2);
        b.import(&export, |_, _| None).unwrap();
        assert_eq!(b.list()[0].chart.as_ref(), Some(&chart));
        let old = dir2.join("old.json");
        std::fs::write(
            &old,
            r#"{"favorites":[{"name":"旧","kind":"sqlite","statement":"SELECT 2"}]}"#,
        )
        .unwrap();
        assert_eq!(b.import(&old, |_, _| None).unwrap(), (1, 0));
        std::fs::remove_dir_all(dir).unwrap();
        std::fs::remove_dir_all(dir2).unwrap();
    }

    /// A save that fails leaves memory as the file is; trying again works.
    #[test]
    fn a_failed_write_changes_nothing() {
        let dir = std::env::temp_dir().join(format!("dbclient-stuck-{}", uuid::Uuid::new_v4()));
        let s = Favorites::load(&dir);
        let a = s.save(fav("a", None)).unwrap();
        let other = dir.join("in.json");
        std::fs::write(&other, serde_json::to_vec(&[fav("from a file", None)]).unwrap()).unwrap();
        let names = |s: &Favorites| s.list().into_iter().map(|f| f.name).collect::<Vec<_>>();
        let stuck = crate::store::Stuck::new(&s.path);
        assert!(s.save(fav("b", None)).is_err());
        assert!(s.save(Favorite { name: "renamed".into(), ..a.clone() }).is_err());
        assert!(s.import(&other, |_, _| None).is_err());
        assert!(s.delete(&a.id).is_err());
        assert_eq!(names(&s), ["a"]);
        stuck.free();
        assert_eq!(names(&Favorites::load(&dir)), ["a"]);
        s.save(fav("b", None)).unwrap();
        s.save(Favorite { name: "renamed".into(), ..a.clone() }).unwrap();
        s.import(&other, |_, _| None).unwrap();
        assert_eq!(names(&s), ["renamed", "b", "from a file"]);
        s.delete(&a.id).unwrap();
        assert_eq!(names(&s), ["b", "from a file"]);
        assert_eq!(names(&Favorites::load(&dir)), names(&s));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
