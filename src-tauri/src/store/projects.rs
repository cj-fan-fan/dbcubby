//! Project folders the owner opened (1.11.0): `projects.json` in the app's data directory.
//!
//! Only the folder path, its name and which connections were created from which place in
//! it. Never a password, an address or anything read from `.env` and config files: opening
//! the folder again scans it again. Versions before 1.11.0 don't know the file.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

use crate::error::DbResult;

/// At most this many folders are remembered (most recent first).
const MAX_PROJECTS: usize = 30;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectLink {
    pub conn_id: String,
    /// Where in the folder the database was found (`.env.production:DATABASE_URL`,
    /// `config/database.yml:development`): matched on the next scan.
    pub source_key: String,
    /// The environment the scan judged when the link was made or last updated; a later
    /// scan that judges stricter asks to upgrade. Missing in older files.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub judged: Option<crate::store::config::Environment>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectRecord {
    pub path: String,
    pub name: String,
    #[serde(default)]
    pub links: Vec<ProjectLink>,
    /// Last opened, ms since the epoch.
    #[serde(default)]
    pub opened_at: i64,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct ProjectsFile {
    #[serde(default)]
    version: u32,
    #[serde(default)]
    projects: Vec<ProjectRecord>,
}

const FILE_VERSION: u32 = 1;

pub struct Projects {
    path: PathBuf,
    list: Mutex<Vec<ProjectRecord>>,
}

impl Projects {
    pub fn load(dir: &Path) -> Self {
        let path = dir.join("projects.json");
        let list = match crate::platform::read_file(&path) {
            Ok(bytes) => match serde_json::from_slice::<ProjectsFile>(&bytes) {
                Ok(f) => f.projects,
                Err(_) => {
                    let _ = crate::platform::replace_file(&path, path.with_extension("json.bak"));
                    Vec::new()
                }
            },
            Err(_) => Vec::new(),
        };
        Self { path, list: Mutex::new(list) }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Vec<ProjectRecord>> {
        self.list.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn list(&self) -> Vec<ProjectRecord> {
        self.lock().clone()
    }

    pub fn get(&self, path: &str) -> Option<ProjectRecord> {
        self.lock().iter().find(|p| p.path == path).cloned()
    }

    // Every change is made on a copy and kept once written: when the file can't be written,
    // the list stays what the file has.

    /// Records an opened folder (moved to the top), keeping its links.
    pub fn opened(&self, path: &str, name: &str, now: i64) -> DbResult<()> {
        let mut kept = self.lock();
        let mut list = kept.clone();
        let mut rec = match list.iter().position(|p| p.path == path) {
            Some(i) => list.remove(i),
            None => ProjectRecord { path: path.to_owned(), name: name.to_owned(), links: Vec::new(), opened_at: now },
        };
        rec.name = name.to_owned();
        rec.opened_at = now;
        list.insert(0, rec);
        list.truncate(MAX_PROJECTS);
        self.persist(&list)?;
        *kept = list;
        Ok(())
    }

    /// Adds (or replaces, by source) links from the folder at `path` to connections.
    pub fn link(&self, path: &str, links: Vec<ProjectLink>) -> DbResult<()> {
        let mut kept = self.lock();
        let mut list = kept.clone();
        let Some(rec) = list.iter_mut().find(|p| p.path == path) else {
            return Ok(());
        };
        for l in links {
            rec.links.retain(|x| x.source_key != l.source_key && x.conn_id != l.conn_id);
            rec.links.push(l);
        }
        self.persist(&list)?;
        *kept = list;
        Ok(())
    }

    /// Drops links to connections that no longer exist.
    pub fn prune(&self, existing: &[String]) -> DbResult<()> {
        let mut kept = self.lock();
        let mut list = kept.clone();
        let before: usize = list.iter().map(|p| p.links.len()).sum();
        for p in list.iter_mut() {
            p.links.retain(|l| existing.contains(&l.conn_id));
        }
        if list.iter().map(|p| p.links.len()).sum::<usize>() != before {
            self.persist(&list)?;
            *kept = list;
        }
        Ok(())
    }

    pub fn remove(&self, path: &str) -> DbResult<()> {
        let mut kept = self.lock();
        let mut list = kept.clone();
        list.retain(|p| p.path != path);
        self.persist(&list)?;
        *kept = list;
        Ok(())
    }

    fn persist(&self, list: &[ProjectRecord]) -> DbResult<()> {
        let file = ProjectsFile { version: FILE_VERSION, projects: list.to_vec() };
        let json = serde_json::to_vec_pretty(&file)?;
        if let Some(dir) = self.path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let tmp = self.path.with_extension("json.tmp");
        std::fs::write(&tmp, json)?;
        if let Err(e) = crate::platform::replace_file(&tmp, &self.path) {
            let _ = std::fs::remove_file(&tmp);
            return Err(e.into());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remembers_only_paths_names_and_links() {
        let dir = std::env::temp_dir().join(format!("dbclient-projects-{}", uuid::Uuid::new_v4()));
        let p = Projects::load(&dir);
        p.opened("/w/my-app", "my-app", 1).unwrap();
        p.link("/w/my-app", vec![ProjectLink { conn_id: "c1".into(), source_key: ".env:DATABASE_URL".into(), judged: None }]).unwrap();
        p.opened("/w/other", "other", 2).unwrap();
        p.opened("/w/my-app", "my-app", 3).unwrap();
        let back = Projects::load(&dir);
        let list = back.list();
        assert_eq!(list[0].path, "/w/my-app");
        assert_eq!(list[0].links.len(), 1);
        assert_eq!(list[1].path, "/w/other");
        // Replacing by source.
        back.link("/w/my-app", vec![ProjectLink { conn_id: "c2".into(), source_key: ".env:DATABASE_URL".into(), judged: None }]).unwrap();
        assert_eq!(back.get("/w/my-app").unwrap().links, vec![ProjectLink { conn_id: "c2".into(), source_key: ".env:DATABASE_URL".into(), judged: None }]);
        back.prune(&[]).unwrap();
        assert!(back.get("/w/my-app").unwrap().links.is_empty());
        let text = std::fs::read_to_string(dir.join("projects.json")).unwrap();
        let v: serde_json::Value = serde_json::from_str(&text).unwrap();
        let mut keys: Vec<&str> = v["projects"][0].as_object().unwrap().keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(keys, vec!["links", "name", "openedAt", "path"]);
        back.remove("/w/my-app").unwrap();
        assert_eq!(back.list().len(), 1);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A save that fails leaves memory as the file is; trying again works.
    #[test]
    fn a_failed_write_changes_nothing() {
        let dir = std::env::temp_dir().join(format!("dbclient-stuck-{}", uuid::Uuid::new_v4()));
        let s = Projects::load(&dir);
        let link = |c: &str| ProjectLink { conn_id: c.into(), source_key: format!("k-{c}"), judged: None };
        s.opened("/p/a", "a", 1).unwrap();
        s.link("/p/a", vec![link("c1")]).unwrap();
        let before = s.list();
        let stuck = crate::store::Stuck::new(&s.path);
        assert!(s.opened("/p/b", "b", 2).is_err());
        assert!(s.link("/p/a", vec![link("c2")]).is_err());
        assert!(s.prune(&[]).is_err());
        assert!(s.remove("/p/a").is_err());
        assert_eq!(s.list(), before);
        stuck.free();
        assert_eq!(Projects::load(&dir).list(), before);
        s.opened("/p/b", "b", 2).unwrap();
        s.link("/p/a", vec![link("c2")]).unwrap();
        s.prune(&["c2".into()]).unwrap();
        assert_eq!(s.get("/p/a").unwrap().links.len(), 1);
        assert_eq!(Projects::load(&dir).list(), s.list());
        s.remove("/p/a").unwrap();
        assert_eq!(Projects::load(&dir).list().len(), 1);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
