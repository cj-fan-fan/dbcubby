//! 1.15.0: a SQLite file another program holds with `BEGIN EXCLUSIVE` is reported
//! as locked — when opening and when querying — never as a connection failure (which would get
//! network / TLS advice). The window explains `sqliteExtended` 5 / 6 as 「另一个程序正在用这个文件」.
#![allow(clippy::disallowed_methods)]

use db_client_lib::drivers::{driver_for, AnyConnection, ConnectParams, DbKind};
use db_client_lib::error::{DbError, ErrorKind};
use db_client_lib::store::config::ConnectionConfig;
use serde_json::json;

fn config(path: &std::path::Path) -> ConnectionConfig {
    serde_json::from_value(json!({"name": "n115 busy", "kind": DbKind::Sqlite, "filePath": path.to_string_lossy()})).unwrap()
}

async fn open(cfg: &ConnectionConfig) -> Result<AnyConnection, DbError> {
    driver_for(cfg.kind)
        .connect(ConnectParams { config: cfg, password: None, database: None, endpoint: None, tls_passphrase: None, found_rows: false, sentinel_password: None })
        .await
}

fn assert_locked(e: &DbError, what: &str) {
    assert_ne!(e.kind, ErrorKind::Connection, "{what}: not a connection failure: {e:?}");
    assert_eq!(e.code.as_deref(), Some("SQLITE_BUSY"), "{what}: {e:?}");
    let ext = e.data.as_ref().and_then(|d| d.get("sqliteExtended")).and_then(serde_json::Value::as_i64);
    assert_eq!(ext.map(|x| x & 0xff), Some(5), "{what}: {e:?}");
}

#[tokio::test]
async fn a_file_held_by_another_program_is_locked_not_unreachable() {
    let dir = std::env::temp_dir().join(format!("n115_busy_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("n115_busy.sqlite");
    let setup = rusqlite::Connection::open(&path).unwrap();
    setup.execute_batch("CREATE TABLE n115_t (id INTEGER PRIMARY KEY); INSERT INTO n115_t VALUES (1);").unwrap();
    let cfg = config(&path);

    // Opened before the lock: the query reports the lock.
    let early = open(&cfg).await.expect("opens while free");
    let AnyConnection::Relational(rel) = &early else { panic!("relational") };

    setup.execute_batch("BEGIN EXCLUSIVE; UPDATE n115_t SET id = id;").unwrap();
    let err = match open(&cfg).await {
        Ok(_) => panic!("opening a file held exclusively must fail"),
        Err(e) => e,
    };
    assert_locked(&err, "open");
    assert!(err.message.contains("n115_busy.sqlite"), "{err:?}");
    assert!(err.detail.as_deref().is_some_and(|d| d.contains("locked")), "the original words are kept: {err:?}");

    let err = rel.execute("SELECT count(*) FROM n115_t", 10).await.expect_err("the query waits, then fails");
    assert_locked(&err, "query");

    // Released: both work again.
    setup.execute_batch("ROLLBACK").unwrap();
    assert!(open(&cfg).await.is_ok());
    assert!(rel.execute("SELECT count(*) FROM n115_t", 10).await.is_ok());
    drop(early);
    drop(setup); // Windows deletes no file that is open.
    std::fs::remove_dir_all(dir).unwrap();
}
