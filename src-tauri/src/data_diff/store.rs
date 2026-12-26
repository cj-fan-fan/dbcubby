//! Where the rows that differ go: a temporary SQLite file per comparison (only differing
//! rows, never the equal ones), so a table with a million differences pages from disk
//! instead of filling memory, and the sync script streams from it.
//!
//! What the user picks lives here too: per table and kind a default (insert and update on,
//! delete off), per row an override.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use rusqlite::{params, Connection, OptionalExtension};
use serde::Serialize;

use crate::error::{DbError, DbResult};

/// The kind of a differing row.
pub const ONLY_SOURCE: u8 = 0;
pub const ONLY_TARGET: u8 = 1;
pub const DIFFERENT: u8 = 2;

pub struct Store {
    conn: Mutex<Connection>,
    /// After `conn`: fields are dropped in this order, and Windows deletes no file SQLite has
    /// open.
    file: TempFile,
}

/// Deletes the file when dropped.
struct TempFile(PathBuf);

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = crate::platform::remove_file(&self.0);
    }
}

/// One stored row.
#[derive(Debug, Clone)]
pub struct StoredRow {
    pub seq: i64,
    pub kind: u8,
    pub src: Option<Vec<u8>>,
    pub tgt: Option<Vec<u8>>,
    pub cols: Vec<u16>,
    pub picked: bool,
}

/// A row to store.
pub struct NewRow {
    pub kind: u8,
    pub src: Option<Vec<u8>>,
    pub tgt: Option<Vec<u8>>,
    pub cols: Vec<u16>,
}

/// Picked rows per kind of one table.
#[derive(Debug, Clone, Copy, Default, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Picked {
    pub insert: u64,
    pub update: u64,
    pub delete: u64,
}

impl Picked {
    pub fn total(&self) -> u64 {
        self.insert + self.update + self.delete
    }
}

fn db_err(e: rusqlite::Error) -> DbError {
    DbError::internal(tr!(DATA_DIFF_ERROR_COMPARISONS_TEMPORARY_FILE_E, e))
}

/// Prefix of the files, so leftovers of a crashed run can be found.
const PREFIX: &str = "dbclient-datadiff-";

/// A comparison's file with SQLite's beside it, or the script of one (`data-sync-<id>.sql`).
fn own_name(name: &str) -> bool {
    let id = |s: &str| uuid::Uuid::parse_str(s).is_ok();
    let parts = |prefix: &str| name.strip_prefix(prefix)?.split_once('.');
    parts(PREFIX).is_some_and(|(i, ext)| id(i) && matches!(ext, "sqlite" | "sqlite-journal" | "sqlite-wal" | "sqlite-shm")) || parts("data-sync-").is_some_and(|(i, ext)| id(i) && ext == "sql")
}

impl Store {
    pub fn create(dir: &Path) -> DbResult<Self> {
        std::fs::create_dir_all(dir)?;
        let path = dir.join(format!("{PREFIX}{}.sqlite", uuid::Uuid::new_v4()));
        let file = TempFile(path.clone());
        let conn = Connection::open(&path).map_err(db_err)?;
        conn.execute_batch(
            "PRAGMA journal_mode = OFF;
             PRAGMA synchronous = OFF;
             PRAGMA temp_store = MEMORY;
             CREATE TABLE rows (t INTEGER NOT NULL, seq INTEGER NOT NULL, kind INTEGER NOT NULL, src BLOB, tgt BLOB, cols TEXT NOT NULL, pick INTEGER,
                                PRIMARY KEY (t, seq)) WITHOUT ROWID;
             CREATE INDEX rows_kind ON rows (t, kind, seq);
             CREATE TABLE defaults (t INTEGER NOT NULL, kind INTEGER NOT NULL, pick INTEGER NOT NULL, PRIMARY KEY (t, kind)) WITHOUT ROWID;
             CREATE TABLE tables (t INTEGER PRIMARY KEY, pick INTEGER NOT NULL);",
        )
        .map_err(db_err)?;
        Ok(Self {
            conn: Mutex::new(conn),
            file,
        })
    }

    /// Deletes files left by earlier runs (crash, kill) in `dir`.
    pub fn sweep(dir: &Path) {
        if let Ok(rd) = std::fs::read_dir(dir) {
            for e in rd.flatten() {
                let name = e.file_name().to_string_lossy().into_owned();
                if own_name(&name) {
                    let _ = std::fs::remove_file(e.path());
                }
            }
        }
    }

    pub fn path(&self) -> &Path {
        &self.file.0
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Connection> {
        self.conn.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Table `t`: picks start as insert ✓, update ✓, delete ✗; the table itself ✓.
    pub fn add_table(&self, t: u32) -> DbResult<()> {
        let c = self.lock();
        for (kind, pick) in [(ONLY_SOURCE, 1), (ONLY_TARGET, 0), (DIFFERENT, 1)] {
            c.execute(
                "INSERT OR REPLACE INTO defaults VALUES (?1, ?2, ?3)",
                params![t, kind, pick],
            )
            .map_err(db_err)?;
        }
        c.execute("INSERT OR REPLACE INTO tables VALUES (?1, 1)", params![t])
            .map_err(db_err)?;
        Ok(())
    }

    /// Drops what was stored for `t` (comparing that table again).
    pub fn clear_table(&self, t: u32) -> DbResult<()> {
        self.lock()
            .execute("DELETE FROM rows WHERE t = ?1", params![t])
            .map_err(db_err)?;
        Ok(())
    }

    pub fn insert(&self, t: u32, first_seq: i64, rows: &[NewRow]) -> DbResult<()> {
        let mut c = self.lock();
        let tx = c.transaction().map_err(db_err)?;
        {
            let mut st = tx.prepare_cached("INSERT INTO rows (t, seq, kind, src, tgt, cols) VALUES (?1, ?2, ?3, ?4, ?5, ?6)").map_err(db_err)?;
            for (i, r) in rows.iter().enumerate() {
                let cols = r
                    .cols
                    .iter()
                    .map(|c| c.to_string())
                    .collect::<Vec<_>>()
                    .join(",");
                st.execute(params![t, first_seq + i as i64, r.kind, r.src, r.tgt, cols])
                    .map_err(db_err)?;
            }
        }
        tx.commit().map_err(db_err)
    }

    const PICKED: &'static str =
        "COALESCE(r.pick, (SELECT d.pick FROM defaults d WHERE d.t = r.t AND d.kind = r.kind))";

    /// A page of table `t`'s rows of the given kinds, in key order.
    pub fn page(
        &self,
        t: u32,
        kinds: &[u8],
        offset: u64,
        limit: u32,
    ) -> DbResult<(Vec<StoredRow>, u64)> {
        let c = self.lock();
        let kinds_sql = kinds
            .iter()
            .map(|k| k.to_string())
            .collect::<Vec<_>>()
            .join(",");
        let total: u64 = c
            .query_row(
                &format!("SELECT count(*) FROM rows WHERE t = ?1 AND kind IN ({kinds_sql})"),
                params![t],
                |r| r.get::<_, i64>(0),
            )
            .map_err(db_err)? as u64;
        let sql = format!(
            "SELECT r.seq, r.kind, r.src, r.tgt, r.cols, {} FROM rows r WHERE r.t = ?1 AND r.kind IN ({kinds_sql}) ORDER BY r.seq LIMIT ?2 OFFSET ?3",
            Self::PICKED
        );
        let mut st = c.prepare(&sql).map_err(db_err)?;
        let rows = st
            .query_map(params![t, limit, offset as i64], row_of)
            .map_err(db_err)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(db_err)?;
        Ok((rows, total))
    }

    /// Picked rows of `t` and `kind` after `after_seq`, in key order (the sync script).
    pub fn picked_after(
        &self,
        t: u32,
        kind: u8,
        after_seq: i64,
        limit: u32,
    ) -> DbResult<Vec<StoredRow>> {
        let c = self.lock();
        let sql = format!(
            "SELECT r.seq, r.kind, r.src, r.tgt, r.cols, {p} FROM rows r WHERE r.t = ?1 AND r.kind = ?2 AND r.seq > ?3 AND {p} = 1 ORDER BY r.seq LIMIT ?4",
            p = Self::PICKED
        );
        let mut st = c.prepare_cached(&sql).map_err(db_err)?;
        let rows = st
            .query_map(params![t, kind, after_seq, limit], row_of)
            .map_err(db_err)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(db_err)?;
        Ok(rows)
    }

    /// Picked rows per kind of `t` (0 when the table is unpicked).
    pub fn picked(&self, t: u32) -> DbResult<Picked> {
        let c = self.lock();
        let on: i64 = c
            .query_row("SELECT pick FROM tables WHERE t = ?1", params![t], |r| {
                r.get(0)
            })
            .optional()
            .map_err(db_err)?
            .unwrap_or(0);
        let mut p = Picked::default();
        if on == 0 {
            return Ok(p);
        }
        let sql = format!(
            "SELECT r.kind, count(*) FROM rows r WHERE r.t = ?1 AND {} = 1 GROUP BY r.kind",
            Self::PICKED
        );
        let mut st = c.prepare(&sql).map_err(db_err)?;
        let mut q = st.query(params![t]).map_err(db_err)?;
        while let Some(r) = q.next().map_err(db_err)? {
            let (k, n): (u8, i64) = (r.get(0).map_err(db_err)?, r.get(1).map_err(db_err)?);
            match k {
                ONLY_SOURCE => p.insert = n as u64,
                ONLY_TARGET => p.delete = n as u64,
                _ => p.update = n as u64,
            }
        }
        Ok(p)
    }

    pub fn table_picked(&self, t: u32) -> DbResult<bool> {
        let c = self.lock();
        let on: i64 = c
            .query_row("SELECT pick FROM tables WHERE t = ?1", params![t], |r| {
                r.get(0)
            })
            .optional()
            .map_err(db_err)?
            .unwrap_or(0);
        Ok(on != 0)
    }

    /// The default pick of a kind in `t` (all rows of that kind follow it again).
    pub fn kind_default(&self, t: u32, kind: u8) -> DbResult<bool> {
        let c = self.lock();
        let on: i64 = c
            .query_row(
                "SELECT pick FROM defaults WHERE t = ?1 AND kind = ?2",
                params![t, kind],
                |r| r.get(0),
            )
            .optional()
            .map_err(db_err)?
            .unwrap_or(0);
        Ok(on != 0)
    }

    pub fn set_table(&self, t: u32, on: bool) -> DbResult<()> {
        self.lock()
            .execute(
                "INSERT OR REPLACE INTO tables VALUES (?1, ?2)",
                params![t, on as i64],
            )
            .map_err(db_err)?;
        Ok(())
    }

    /// Every row of `kind` in `t` picked or not.
    pub fn set_kind(&self, t: u32, kind: u8, on: bool) -> DbResult<()> {
        let mut c = self.lock();
        let tx = c.transaction().map_err(db_err)?;
        tx.execute(
            "INSERT OR REPLACE INTO defaults VALUES (?1, ?2, ?3)",
            params![t, kind, on as i64],
        )
        .map_err(db_err)?;
        tx.execute(
            "UPDATE rows SET pick = NULL WHERE t = ?1 AND kind = ?2 AND pick IS NOT NULL",
            params![t, kind],
        )
        .map_err(db_err)?;
        tx.commit().map_err(db_err)
    }

    /// Single rows picked or not.
    pub fn set_rows(&self, t: u32, seqs: &[i64], on: bool) -> DbResult<()> {
        let mut c = self.lock();
        let tx = c.transaction().map_err(db_err)?;
        {
            let mut st = tx
                .prepare_cached("UPDATE rows SET pick = ?3 WHERE t = ?1 AND seq = ?2")
                .map_err(db_err)?;
            for s in seqs {
                st.execute(params![t, s, on as i64]).map_err(db_err)?;
            }
        }
        tx.commit().map_err(db_err)
    }
}

fn row_of(r: &rusqlite::Row<'_>) -> rusqlite::Result<StoredRow> {
    let cols: String = r.get(4)?;
    let picked: Option<i64> = r.get(5)?;
    Ok(StoredRow {
        seq: r.get(0)?,
        kind: r.get(1)?,
        src: r.get(2)?,
        tgt: r.get(3)?,
        cols: cols.split(',').filter_map(|c| c.parse().ok()).collect(),
        picked: picked.unwrap_or(0) != 0,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_its_own_leftovers_are_swept() {
        let dir = std::env::temp_dir().join(format!("win_sweep_{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let id = uuid::Uuid::new_v4();
        let own = [format!("{PREFIX}{id}.sqlite"), format!("{PREFIX}{id}.sqlite-journal"), format!("data-sync-{id}.sql")];
        let others = ["data-sync-prod.sql".to_owned(), format!("{PREFIX}notes.txt"), format!("data-sync-{id}.sql.bak"), "a".to_owned()];
        own.iter().chain(&others).for_each(|f| std::fs::write(dir.join(f), "x").unwrap());
        Store::sweep(&dir);
        assert!(own.iter().all(|f| !dir.join(f).exists()));
        assert!(others.iter().all(|f| dir.join(f).exists()));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn picks_and_pages() {
        let dir =
            std::env::temp_dir().join(format!("dbclient-store-test-{}", uuid::Uuid::new_v4()));
        let s = Store::create(&dir).unwrap();
        s.add_table(0).unwrap();
        let rows: Vec<NewRow> = (0..10)
            .map(|i| NewRow {
                kind: (i % 3) as u8,
                src: Some(vec![i as u8]),
                tgt: None,
                cols: if i % 3 == 2 { vec![1, 3] } else { vec![] },
            })
            .collect();
        s.insert(0, 0, &rows).unwrap();
        // 0,3,6,9 insert; 1,4,7 delete; 2,5,8 update.
        assert_eq!(
            s.picked(0).unwrap(),
            Picked {
                insert: 4,
                update: 3,
                delete: 0
            }
        );
        s.set_kind(0, ONLY_TARGET, true).unwrap();
        assert_eq!(s.picked(0).unwrap().delete, 3);
        s.set_rows(0, &[4], false).unwrap();
        assert_eq!(s.picked(0).unwrap().delete, 2);
        let after = s.picked_after(0, ONLY_TARGET, 0, 100).unwrap();
        assert_eq!(after.iter().map(|r| r.seq).collect::<Vec<_>>(), vec![1, 7]);
        // Setting the kind again clears the row overrides.
        s.set_kind(0, ONLY_TARGET, false).unwrap();
        s.set_rows(0, &[7], true).unwrap();
        assert_eq!(s.picked(0).unwrap().delete, 1);
        let (page, total) = s.page(0, &[DIFFERENT], 1, 5).unwrap();
        assert_eq!(total, 3);
        assert_eq!(page.iter().map(|r| r.seq).collect::<Vec<_>>(), vec![5, 8]);
        assert_eq!(page[0].cols, vec![1, 3]);
        s.set_table(0, false).unwrap();
        assert_eq!(s.picked(0).unwrap().total(), 0);
        let path = s.path().to_owned();
        drop(s);
        assert!(!path.exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
