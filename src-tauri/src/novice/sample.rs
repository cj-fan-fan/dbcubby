//! 「用示例库试一试」(1.15.0): builds the app's own copy of the sample database from
//! examples/make-sample.sql (compiled in, 7 KB, instead of shipping the 1.2 MB file) plus a
//! payments table, in `<data dir>/samples/`. The repository's examples/sample.sqlite is never
//! touched. Built in a temporary file and renamed when complete, so a failure leaves no half
//! file and can simply be tried again.

use std::path::{Path, PathBuf};

use crate::error::{DbError, DbResult};
use crate::notes::{ColumnNote, DbNotes, TableNote, ValueNote};

use super::display::{EpochUnit, Rule, TableDisplay};

const MAKE_SAMPLE: &str = include_str!("../../../examples/make-sample.sql");
const EXTRA: &str = include_str!("sample_extra.sql");

/// The SQLite database name notes use.
pub const DB: &str = "main";

/// Builds a new sample database in `dir` and returns its path (`sample-<n>.sqlite`).
pub fn build(dir: &Path) -> DbResult<PathBuf> {
    build_avoiding(dir, None)
}

/// [`build`], never at `avoid` (a deleted sample's path: an open session may still have that
/// file open, so the new copy must be a different file).
pub fn build_avoiding(dir: &Path, avoid: Option<&Path>) -> DbResult<PathBuf> {
    std::fs::create_dir_all(dir)?;
    let tmp = dir.join(format!(".sample-{}.tmp", uuid::Uuid::new_v4().simple()));
    let cleanup = |p: &Path| {
        for suffix in ["", "-wal", "-shm", "-journal"] {
            let mut s = p.as_os_str().to_owned();
            s.push(suffix);
            let _ = std::fs::remove_file(PathBuf::from(s));
        }
    };
    let made = (|| -> DbResult<()> {
        let conn = rusqlite::Connection::open(&tmp).map_err(|e| DbError::internal(e.to_string()))?;
        conn.execute_batch(MAKE_SAMPLE).map_err(|e| DbError::internal(e.to_string()))?;
        conn.execute_batch(EXTRA).map_err(|e| DbError::internal(e.to_string()))?;
        conn.execute_batch("PRAGMA journal_mode = DELETE;").map_err(|e| DbError::internal(e.to_string()))?;
        conn.close().map_err(|(_, e)| DbError::internal(e.to_string()))?;
        Ok(())
    })();
    if let Err(e) = made {
        cleanup(&tmp);
        return Err(DbError::internal(trs!(NOVICE_SAMPLE_FAILED)).with_detail(e.message));
    }
    let mut n = 1u32;
    let path = loop {
        let p = dir.join(format!("sample-{n}.sqlite"));
        if !p.exists() && avoid != Some(p.as_path()) {
            break p;
        }
        n += 1;
        if n > 10_000 {
            cleanup(&tmp);
            return Err(DbError::internal(trs!(NOVICE_SAMPLE_FAILED)));
        }
    };
    if let Err(e) = crate::platform::replace_file(&tmp, &path) {
        cleanup(&tmp);
        return Err(e.into());
    }
    Ok(path)
}

fn col(name: &str, meaning: &str, unit: &str, values: &[(&str, &str)]) -> ColumnNote {
    ColumnNote {
        name: name.to_owned(),
        meaning: meaning.to_owned(),
        unit: unit.to_owned(),
        values: values.iter().map(|(v, l)| ValueNote { value: (*v).to_owned(), label: (*l).to_owned() }).collect(),
        ..Default::default()
    }
}

/// The sample's notes, in the language of the window when it is made (they are the user's
/// notes from then on, like anything they write).
pub fn notes() -> Vec<TableNote> {
    let table = |name: &str, text: &str, columns: Vec<ColumnNote>| TableNote {
        name: name.to_owned(),
        text: text.to_owned(),
        columns,
        ..Default::default()
    };
    vec![
        table("customers", trs!(NOVICE_SAMPLE_CUSTOMERS), vec![col("name", trs!(NOVICE_SAMPLE_CUSTOMER_NAME), "", &[])]),
        table(
            "orders",
            trs!(NOVICE_SAMPLE_ORDERS),
            vec![
                col("customer_id", trs!(NOVICE_SAMPLE_ORDER_CUSTOMER), "", &[]),
                col(
                    "status",
                    trs!(NOVICE_SAMPLE_ORDER_STATUS),
                    "",
                    &[
                        ("pending", trs!(NOVICE_SAMPLE_PENDING)),
                        ("paid", trs!(NOVICE_SAMPLE_PAID)),
                        ("shipped", trs!(NOVICE_SAMPLE_SHIPPED)),
                        ("cancelled", trs!(NOVICE_SAMPLE_CANCELLED)),
                    ],
                ),
                col("total", trs!(NOVICE_SAMPLE_ORDER_TOTAL), trs!(NOVICE_SAMPLE_YUAN), &[]),
            ],
        ),
        table(
            "payments",
            trs!(NOVICE_SAMPLE_PAYMENTS),
            vec![
                col(
                    "status",
                    trs!(NOVICE_SAMPLE_PAYMENT_STATUS),
                    "",
                    &[
                        ("0", trs!(NOVICE_SAMPLE_PAY_PENDING)),
                        ("1", trs!(NOVICE_SAMPLE_PAID)),
                        ("2", trs!(NOVICE_SAMPLE_REFUNDED)),
                        ("3", trs!(NOVICE_SAMPLE_FAILED_PAY)),
                    ],
                ),
                col("amount_cents", trs!(NOVICE_SAMPLE_AMOUNT), trs!(NOVICE_SAMPLE_CENTS), &[]),
                col("paid_at", trs!(NOVICE_SAMPLE_PAID_AT), trs!(NOVICE_SAMPLE_UNIX_SECONDS), &[]),
            ],
        ),
    ]
}

/// The currency of the sample's amounts, matching the unit its notes are written with.
fn sample_currency() -> &'static str {
    match crate::i18n::current() {
        crate::i18n::Lang::Zh => "CNY",
        crate::i18n::Lang::En => "USD",
    }
}

/// The sample's display rules: customers named by `name`, amounts in cents, Unix times.
pub fn displays() -> Vec<TableDisplay> {
    let mut payments = TableDisplay { table: "payments".into(), ..Default::default() };
    payments.columns.insert(
        "amount_cents".into(),
        // A made-up shop: priced in the currency its notes name (元 in Chinese, dollars in
        // English), stored as a code and formatted when shown.
        Rule::Money { divisor: 100, currency: Some(sample_currency().to_owned()), symbol: None },
    );
    payments.columns.insert("paid_at".into(), Rule::Epoch { unit: EpochUnit::S });
    vec![
        TableDisplay { table: "customers".into(), label_column: Some("name".into()), ..Default::default() },
        payments,
    ]
}

/// Puts the sample's notes into `db` (only tables without a note of their own).
pub fn fill_notes(db: &mut DbNotes, now: i64) {
    for mut t in notes() {
        if db.tables.iter().any(|x| x.schema.is_none() && x.name == t.name) {
            continue;
        }
        t.updated_at = now;
        for c in &mut t.columns {
            c.updated_at = now;
        }
        db.tables.push(t);
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]
    use super::*;

    #[test]
    fn builds_a_complete_database_and_retries_cleanly() {
        let dir = std::env::temp_dir().join(format!("n115_sample_{}", uuid::Uuid::new_v4().simple()));
        let a = build(&dir).unwrap();
        let b = build(&dir).unwrap();
        assert_ne!(a, b);
        let c = rusqlite::Connection::open(&a).unwrap();
        let n: i64 = c.query_row("SELECT count(*) FROM payments", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 5000);
        let fk: i64 = c.query_row("SELECT count(*) FROM pragma_foreign_key_list('orders')", [], |r| r.get(0)).unwrap();
        assert_eq!(fk, 1);
        let statuses: i64 = c.query_row("SELECT count(DISTINCT status) FROM payments", [], |r| r.get(0)).unwrap();
        assert_eq!(statuses, 4);
        // Cents match the order totals.
        let bad: i64 = c
            .query_row("SELECT count(*) FROM payments p JOIN orders o ON o.id = p.order_id WHERE p.amount_cents <> CAST(round(o.total * 100) AS INTEGER)", [], |r| r.get(0))
            .unwrap();
        assert_eq!(bad, 0);
        drop(c);
        // Only the finished files: no temporary or journal left.
        let mut names: Vec<String> = std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        names.sort();
        assert_eq!(names, vec!["sample-1.sqlite", "sample-2.sqlite"]);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_failed_build_leaves_nothing() {
        // A folder where the database can't be created: a file in the way.
        let base = std::env::temp_dir().join(format!("n115_sample_bad_{}", uuid::Uuid::new_v4().simple()));
        std::fs::write(&base, b"not a folder").unwrap();
        assert!(build(&base).is_err());
        std::fs::remove_file(&base).unwrap();
    }

    #[test]
    fn repository_file_untouched() {
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../examples/sample.sqlite");
        let before = std::fs::read(&repo).unwrap();
        let dir = std::env::temp_dir().join(format!("n115_sample_repo_{}", uuid::Uuid::new_v4().simple()));
        build(&dir).unwrap();
        assert_eq!(std::fs::read(&repo).unwrap(), before);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
