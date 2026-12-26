//! How values are shown (1.15.0): per table, which column names the rows foreign keys point
//! at, and per column a display rule (money stored in cents, Unix timestamps). Kept with the
//! notes but in a file of its own, `notes/<connection id>.display.json`, because 1.14.0
//! rewrites `notes/<id>.json` with its own structure when a note is edited and would drop new
//! fields there; it never touches this file.
//!
//! Display only: nothing here changes a stored value, what an editor starts with, what is
//! copied or exported, a filter, or anything sent to AI or agents. Value meanings
//! (`1 = 已付款`) stay where 1.8.0 keeps them, in the notes.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

use crate::error::{DbError, DbResult};

pub const FILE_VERSION: u32 = 1;
const MAX_FILE_BYTES: u64 = 4 * 1024 * 1024;
const MAX_TABLES_PER_DB: usize = 5000;
const MAX_RULES_PER_TABLE: usize = 500;
const MAX_NAME_CHARS: usize = 256;
const MAX_SYMBOL_CHARS: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum EpochUnit {
    S,
    Ms,
    Us,
}

/// A column's display rule.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum Rule {
    /// An amount stored as an integer of the smallest unit: shown divided by `divisor`, in
    /// `currency` (an ISO 4217 code such as `CNY` or `USD`, formatted for the interface
    /// language when shown). `symbol` is how the first 1.15.0 builds stored it — the interface
    /// language's sign, so a rule set in English said `$` for yuan; still read and shown as it
    /// was, never written by this version.
    #[serde(rename_all = "camelCase")]
    Money {
        divisor: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        currency: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        symbol: Option<String>,
    },
    /// Seconds / milliseconds / microseconds since 1970, shown in the Mac's time zone.
    Epoch { unit: EpochUnit },
    /// A later version's rule: kept in the file, not shown.
    #[serde(other)]
    Unknown,
}

impl Rule {
    fn check(&self) -> DbResult<()> {
        match self {
            Rule::Money { divisor, currency, symbol } => {
                if ![1, 10, 100, 1000, 10000].contains(divisor) {
                    return Err(DbError::config(trs!(NOVICE_RULE_BAD_DIVISOR)));
                }
                if currency.as_ref().is_some_and(|c| c.len() != 3 || !c.bytes().all(|b| b.is_ascii_uppercase())) {
                    return Err(DbError::config(trs!(NOVICE_RULE_BAD_CURRENCY)));
                }
                if symbol.as_ref().is_some_and(|s| s.chars().count() > MAX_SYMBOL_CHARS || s.chars().any(char::is_control)) {
                    return Err(DbError::config(trs!(NOVICE_RULE_BAD_SYMBOL)));
                }
                Ok(())
            }
            Rule::Epoch { .. } => Ok(()),
            Rule::Unknown => Err(DbError::config(trs!(NOVICE_RULE_UNKNOWN))),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct TableDisplay {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub schema: Option<String>,
    pub table: String,
    /// The column shown as the name of a row when another table's foreign key points at it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label_column: Option<String>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub columns: BTreeMap<String, Rule>,
}

impl TableDisplay {
    pub fn is_empty(&self) -> bool {
        self.label_column.is_none() && self.columns.is_empty()
    }

    fn same_table(&self, other: &TableDisplay) -> bool {
        self.schema == other.schema && self.table == other.table
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct DisplayFile {
    version: u32,
    databases: BTreeMap<String, Vec<TableDisplay>>,
}

pub struct Displays {
    dir: PathBuf,
    lock: Mutex<()>,
}

fn too_long(s: &str) -> bool {
    s.is_empty() || s.chars().count() > MAX_NAME_CHARS
}

impl Displays {
    /// `data_dir`: the app's data directory (files go in its `notes` folder).
    pub fn new(data_dir: &Path) -> Self {
        Self { dir: data_dir.join("notes"), lock: Mutex::new(()) }
    }

    fn path(&self, conn_id: &str) -> DbResult<PathBuf> {
        Ok(self.dir.join(format!("{}.display.json", crate::notes::store::safe_id(conn_id)?)))
    }

    /// Missing = empty; too big or not readable as this version's file = an error (and the
    /// file is never written over).
    fn read(&self, conn_id: &str) -> DbResult<DisplayFile> {
        let path = self.path(conn_id)?;
        match std::fs::metadata(&path) {
            Ok(m) if m.len() > MAX_FILE_BYTES => return Err(DbError::config(trs!(NOVICE_DISPLAY_FILE_UNREADABLE))),
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(DisplayFile::default()),
            Err(e) => return Err(e.into()),
        }
        let bytes = crate::platform::read_file(&path)?;
        let file: DisplayFile =
            serde_json::from_slice(&bytes).map_err(|_| DbError::config(trs!(NOVICE_DISPLAY_FILE_UNREADABLE)))?;
        if file.version > FILE_VERSION {
            return Err(DbError::config(trs!(NOVICE_DISPLAY_FILE_UNREADABLE)));
        }
        Ok(file)
    }

    /// The rules of one database (empty when the file can't be read: display only).
    pub fn get(&self, conn_id: &str, database: &str) -> Vec<TableDisplay> {
        let _g = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        self.read(conn_id).ok().and_then(|f| f.databases.get(database).cloned()).unwrap_or_default()
    }

    /// The table's entry as a whole (an empty one removes it).
    pub fn set_table(&self, conn_id: &str, database: &str, entry: TableDisplay) -> DbResult<Vec<TableDisplay>> {
        if too_long(&entry.table)
            || entry.schema.as_deref().is_some_and(too_long)
            || entry.label_column.as_deref().is_some_and(too_long)
            || entry.columns.keys().any(|k| too_long(k))
            || entry.columns.len() > MAX_RULES_PER_TABLE
            || database.chars().count() > MAX_NAME_CHARS
        {
            return Err(DbError::config(trs!(NOVICE_DISPLAY_TOO_LONG)));
        }
        for r in entry.columns.values() {
            r.check()?;
        }
        let _g = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let mut file = self.read(conn_id)?;
        // A later version's rule would be written back as something else: leave the file.
        if file.databases.values().flatten().any(|t| t.columns.values().any(|r| *r == Rule::Unknown)) {
            return Err(DbError::config(trs!(NOVICE_DISPLAY_FILE_UNREADABLE)));
        }
        let list = file.databases.entry(database.to_owned()).or_default();
        list.retain(|t| !t.same_table(&entry));
        if !entry.is_empty() {
            if list.len() >= MAX_TABLES_PER_DB {
                return Err(DbError::config(trs!(NOVICE_DISPLAY_TOO_LONG)));
            }
            list.push(entry);
            list.sort_by(|a, b| (&a.schema, &a.table).cmp(&(&b.schema, &b.table)));
        }
        let out = list.clone();
        file.databases.retain(|_, v| !v.is_empty());
        file.version = FILE_VERSION;
        let path = self.path(conn_id)?;
        if file.databases.is_empty() {
            match std::fs::remove_file(&path) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
        } else {
            crate::notes::store::write_atomic(&path, &serde_json::to_vec_pretty(&file)?)?;
            crate::platform::keep_private(&path);
        }
        Ok(out)
    }

    /// A deleted connection's file goes with its notes.
    pub fn remove_connection(&self, conn_id: &str) -> DbResult<()> {
        let _g = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        match std::fs::remove_file(self.path(conn_id)?) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e.into()),
        }
    }

    /// The whole file's databases, for a `.dbconn` export with notes.
    pub fn of_connection(&self, conn_id: &str) -> BTreeMap<String, Vec<TableDisplay>> {
        let _g = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        self.read(conn_id).map(|f| f.databases).unwrap_or_default()
    }

    /// Writes the databases of an imported connection (a `.dbconn` with notes).
    pub fn put_connection(&self, conn_id: &str, databases: BTreeMap<String, Vec<TableDisplay>>) -> DbResult<()> {
        for (db, list) in &databases {
            for t in list {
                self.set_table(conn_id, db, t.clone())?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]
    use super::*;

    fn tmp() -> PathBuf {
        let d = std::env::temp_dir().join(format!("n115_display_{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn money() -> Rule {
        Rule::Money { divisor: 100, currency: Some("CNY".into()), symbol: None }
    }

    #[test]
    fn set_get_remove() {
        let root = tmp();
        let d = Displays::new(&root);
        let mut t = TableDisplay { table: "orders".into(), ..Default::default() };
        t.columns.insert("amount_cents".into(), money());
        t.columns.insert("paid_at".into(), Rule::Epoch { unit: EpochUnit::S });
        d.set_table("c1", "main", t.clone()).unwrap();
        d.set_table("c1", "main", TableDisplay { table: "customers".into(), label_column: Some("name".into()), ..Default::default() })
            .unwrap();
        let got = d.get("c1", "main");
        assert_eq!(got.len(), 2);
        assert_eq!(got.iter().find(|x| x.table == "orders").unwrap(), &t);
        let text = std::fs::read_to_string(root.join("notes/c1.display.json")).unwrap();
        assert!(text.contains("\"kind\": \"money\"") && text.contains("\"labelColumn\": \"name\""), "{text}");
        // A currency code, never a translated sign.
        assert!(text.contains("\"currency\": \"CNY\"") && !text.contains("symbol") && !text.contains('¥'), "{text}");
        // An empty entry removes the table; the last one removes the file.
        d.set_table("c1", "main", TableDisplay { table: "orders".into(), ..Default::default() }).unwrap();
        d.set_table("c1", "main", TableDisplay { table: "customers".into(), ..Default::default() }).unwrap();
        assert!(!root.join("notes/c1.display.json").exists());
        d.set_table("c1", "main", t).unwrap();
        d.remove_connection("c1").unwrap();
        assert!(d.get("c1", "main").is_empty());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn bad_rules_refused() {
        let root = tmp();
        let d = Displays::new(&root);
        for r in [
            Rule::Money { divisor: 7, currency: None, symbol: None },
            Rule::Money { divisor: 100, currency: None, symbol: Some("123456789".into()) },
            Rule::Money { divisor: 100, currency: None, symbol: Some("\u{1b}[".into()) },
            Rule::Money { divisor: 100, currency: Some("¥".into()), symbol: None },
            Rule::Money { divisor: 100, currency: Some("usd".into()), symbol: None },
            Rule::Money { divisor: 100, currency: Some("DOLLAR".into()), symbol: None },
            Rule::Unknown,
        ] {
            let mut t = TableDisplay { table: "t".into(), ..Default::default() };
            t.columns.insert("c".into(), r);
            assert!(d.set_table("c1", "main", t).is_err());
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn later_version_file_is_left_alone() {
        let root = tmp();
        std::fs::create_dir_all(root.join("notes")).unwrap();
        let p = root.join("notes/c1.display.json");
        std::fs::write(&p, br#"{"version":9,"databases":{}}"#).unwrap();
        let d = Displays::new(&root);
        assert!(d.set_table("c1", "main", TableDisplay { table: "t".into(), label_column: Some("n".into()), ..Default::default() }).is_err());
        assert_eq!(std::fs::read(&p).unwrap(), br#"{"version":9,"databases":{}}"#);
        // A later version's rule kind inside a version-1 file: read, kept as unknown.
        std::fs::write(&p, br#"{"version":1,"databases":{"main":[{"table":"t","columns":{"c":{"kind":"percent"}}}]}}"#).unwrap();
        assert_eq!(d.get("c1", "main")[0].columns["c"], Rule::Unknown);
        std::fs::remove_dir_all(root).unwrap();
    }

    /// A rule the first builds wrote with the sign (`symbol`) is still
    /// read, and saved back as it was when another column of the table changes.
    #[test]
    fn earlier_symbol_rules_still_read() {
        let root = tmp();
        std::fs::create_dir_all(root.join("notes")).unwrap();
        let p = root.join("notes/c1.display.json");
        std::fs::write(&p, r#"{"version":1,"databases":{"main":[{"table":"t","columns":{"a":{"kind":"money","divisor":100,"symbol":"¥"}}}]}}"#).unwrap();
        let d = Displays::new(&root);
        let mut t = d.get("c1", "main").remove(0);
        assert_eq!(t.columns["a"], Rule::Money { divisor: 100, currency: None, symbol: Some("¥".into()) });
        t.columns.insert("b".into(), money());
        d.set_table("c1", "main", t).unwrap();
        let got = d.get("c1", "main");
        assert_eq!(got[0].columns["a"], Rule::Money { divisor: 100, currency: None, symbol: Some("¥".into()) });
        assert_eq!(got[0].columns["b"], money());
        std::fs::remove_dir_all(root).unwrap();
    }
}
