//! Persistent state: connection profiles (JSON), passwords (keychain), query history
//! (SQLite), favorites, settings and ER diagram layouts (JSON); connection export files;
//! saved structure snapshots.

pub mod config;
pub mod connfile;
pub mod datagen_prefs;
pub mod diff_prefs;
pub mod er_layouts;
pub mod favorites;
pub mod history;
pub mod open_tabs;
pub mod projects;
pub mod recent_errors;
pub mod loose;
pub mod redact;
pub mod schema_snapshots;
pub mod secret;
pub mod secrets;
pub mod settings;
pub mod uservar;
#[cfg(any(windows, test))]
pub(crate) mod vault;
pub mod virtual_relations;

/// Opens one of the app's own databases; nobody else uses them. Windows: with the data folder on
/// a network drive the memory SQLite shares between processes ends the app, so it is told to
/// keep the file to itself.
pub(crate) fn open_own_db(path: &std::path::Path) -> rusqlite::Result<rusqlite::Connection> {
    let db = rusqlite::Connection::open(path)?;
    let dir = path.parent().and_then(|d| crate::platform::canonicalize(d).ok());
    if dir.is_some_and(|d| crate::platform::is_remote(&d)) {
        db.execute_batch("PRAGMA locking_mode = EXCLUSIVE;")?;
    }
    Ok(db)
}

/// A file nothing can replace until `.free()`: what a full disk or (on Windows) another program
/// holding the file does to a save.
#[cfg(test)]
pub(crate) struct Stuck(std::path::PathBuf);

#[cfg(test)]
#[allow(clippy::unwrap_used)]
impl Stuck {
    pub fn new(path: &std::path::Path) -> Self {
        let aside = path.with_extension("aside");
        std::fs::rename(path, &aside).unwrap();
        // A folder with something in it can't be replaced by a file.
        std::fs::create_dir_all(path.join("x")).unwrap();
        Self(path.to_owned())
    }

    pub fn free(self) {
        std::fs::remove_dir_all(&self.0).unwrap();
        std::fs::rename(self.0.with_extension("aside"), &self.0).unwrap();
    }
}
