//! MySQL integration test.
//!
//! Runs only when `TEST_MYSQL_URL` is set, e.g.
//!
//! ```sh
//! docker compose up -d mysql
//! TEST_MYSQL_URL=mysql://dbclient:dbclient@localhost:3306/dbclient cargo test --test mysql
//! ```
//!
//! Works in the URL's database with throw-away tables that are dropped at the end.
//! Add `?ssl=require` to the URL to run everything over TLS.
// Tests start their own tasks and threads, outside any agent call (no language scope to keep).
#![allow(clippy::disallowed_methods)]

mod common;

use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::time::{Duration, Instant};

use common::ExecOne;
use db_client_lib::drivers::{
    driver_for, AnyConnection, ConnectParams, DbKind, PageRequest, RelationalConnection, SortSpec,
    TableKind, TableRef,
};
use db_client_lib::error::ErrorKind;
use db_client_lib::store::config::{ConnectionConfig, Environment, SslMode};
use db_client_lib::value::{Cell, ValueKind};
use futures_util::FutureExt;

fn base_config() -> ConnectionConfig {
    ConnectionConfig {
        id: String::new(),
        name: "mysql test".into(),
        kind: DbKind::Mysql,
        color: None,
        environment: Environment::Test,
        host: None,
        port: None,
        user: None,
        database: None,
        ssl_mode: Some(SslMode::Disable),
        save_password: false,
        show_system_databases: false,
        file_path: None,
        uri: None,
        auth_source: None,
        key_separator: None,
        ssh: None,
        tls: None,
        connect_timeout_secs: None,
        manual_commit: None,
        transaction_pool: None,
        redis: None,
    }
}

/// Builds a profile from `TEST_MYSQL_URL`; `None` skips the test.
fn config_from_env() -> Option<(ConnectionConfig, Option<String>)> {
    let url = std::env::var("TEST_MYSQL_URL")
        .ok()
        .filter(|u| !u.is_empty())?;
    let (base, query) = url.split_once('?').unwrap_or((&url, ""));
    let opts = mysql_async::Opts::from_url(base).expect("TEST_MYSQL_URL is not a MySQL URL");
    let mut cfg = base_config();
    cfg.host = Some(opts.ip_or_hostname().to_owned());
    cfg.port = Some(opts.tcp_port());
    cfg.user = opts.user().map(str::to_owned);
    cfg.database = Some(opts.db_name().unwrap_or("dbclient").to_owned());
    if query.contains("ssl=require") {
        cfg.ssl_mode = Some(SslMode::Require);
    }
    Some((cfg, opts.pass().map(str::to_owned)))
}

async fn connect(cfg: &ConnectionConfig, password: Option<&str>) -> AnyConnection {
    driver_for(DbKind::Mysql)
        .connect(ConnectParams {
            config: cfg,
            password,
            database: None,
            endpoint: None,
            tls_passphrase: None,
            found_rows: false,
            sentinel_password: None,
        })
        .await
        .expect("connect")
}

#[tokio::test]
async fn unreachable_server_gives_readable_connection_error() {
    let mut cfg = base_config();
    cfg.host = Some("127.0.0.1".into());
    cfg.port = Some(1);
    let err = driver_for(DbKind::Mysql)
        .test_connection(ConnectParams {
            config: &cfg,
            password: None,
            database: None,
            endpoint: None,
            tls_passphrase: None,
            found_rows: false,
            sentinel_password: None,
        })
        .await
        .expect_err("port 1 should refuse");
    assert_eq!(err.kind, ErrorKind::Connection);
    assert!(err.message.contains("127.0.0.1:1"), "{}", err.message);
    assert!(err.detail.is_some());
}

#[tokio::test]
async fn wrong_password_is_a_connection_error() {
    let Some((cfg, _)) = config_from_env() else {
        return;
    };
    let err = driver_for(DbKind::Mysql)
        .test_connection(ConnectParams {
            config: &cfg,
            password: Some("definitely wrong"),
            database: None,
            endpoint: None,
            tls_passphrase: None,
            found_rows: false,
            sentinel_password: None,
        })
        .await
        .expect_err("bad password");
    assert_eq!(err.kind, ErrorKind::Connection);
    assert_eq!(err.code.as_deref(), Some("1045 (28000)"), "{err:?}");
}

#[tokio::test]
async fn tls_required() {
    let Some((mut cfg, password)) = config_from_env() else {
        return;
    };
    cfg.ssl_mode = Some(SslMode::Require);
    let conn = connect(&cfg, password.as_deref()).await;
    let db = conn.relational().unwrap().clone();
    let r = db
        .exec_one("SHOW SESSION STATUS LIKE 'Ssl_cipher'", 10)
        .await
        .unwrap();
    match &r.rows[0][1] {
        Cell::Text(cipher) => assert!(!cipher.is_empty(), "connection is not encrypted"),
        other => panic!("unexpected {other:?}"),
    }
    db.close().await.unwrap();
}

#[tokio::test]
async fn mysql_end_to_end() {
    let Some((cfg, password)) = config_from_env() else {
        eprintln!("TEST_MYSQL_URL not set — skipping MySQL integration test");
        return;
    };
    let pw = password.as_deref();
    let database = cfg.database.clone().unwrap();

    let version = driver_for(DbKind::Mysql)
        .test_connection(ConnectParams {
            config: &cfg,
            password: pw,
            database: None,
            endpoint: None,
            tls_passphrase: None,
            found_rows: false,
            sentinel_password: None,
        })
        .await
        .expect("test_connection");
    assert!(
        version.starts_with("MySQL ") || version.starts_with("MariaDB "),
        "{version}"
    );

    // Metadata connection and a "tab" session, like the app.
    let meta_conn = connect(&cfg, pw).await;
    let meta = meta_conn.relational().unwrap().clone();
    let conn = connect(&cfg, pw).await;
    let db = conn.relational().unwrap().clone();

    let dbs = meta.list_databases().await.unwrap();
    assert!(dbs.contains(&database), "{dbs:?}");
    assert!(dbs.contains(&"information_schema".to_owned()));
    assert!(DbKind::Mysql
        .system_databases()
        .contains(&"information_schema"));
    assert!(meta.list_schemas(&database).await.unwrap().is_empty());

    let t = format!("dbclient_test_{}", uuid::Uuid::new_v4().simple());
    let setup = [
        format!(
            "CREATE TABLE {t} (
               id          BIGINT PRIMARY KEY,
               big         BIGINT,
               ubig        BIGINT UNSIGNED,
               amount      DECIMAL(30, 6),
               label       VARCHAR(100),
               note        TEXT,
               payload     BLOB,
               bin4        BINARY(4),
               doc         JSON,
               flags       BIT(8),
               yr          YEAR,
               size        ENUM('small', 'medium', 'large'),
               perms       SET('read', 'write', 'admin'),
               created_at  DATETIME(6),
               seen_at     TIMESTAMP(3) NULL,
               updated_at  DATETIME DEFAULT CURRENT_TIMESTAMP
             )"
        ),
        format!(
            "INSERT INTO {t} (id, big, ubig, amount, label, note, payload, bin4, doc, flags, yr,
               size, perms, created_at, seen_at) VALUES
             (1, 9007199254740993, 18446744073709551615, 123456789012345678901234.123456,
              '中文 emoji 😀👍🏽', NULL, x'DEADBEEF', x'00FF10AB', '{{\"name\": \"李雷\", \"n\": [1, 2]}}',
              b'00000101', 2024, 'medium', 'read,write', '2024-02-29 13:45:30.123456',
              '2024-02-29 13:45:30.500'),
             (2, -1, 0, 0.1, '', 'x', NULL, NULL, NULL, NULL, NULL, NULL, '', NULL, NULL)"
        ),
        "SET SESSION cte_max_recursion_depth = 1000000".to_owned(),
        format!(
            "INSERT INTO {t} (id, big, label)
             WITH RECURSIVE seq(i) AS (SELECT 3 UNION ALL SELECT i + 1 FROM seq WHERE i < 2500)
             SELECT i, i * 1000, CONCAT('row ', i) FROM seq"
        ),
        format!("CREATE VIEW {t}_v AS SELECT id, label FROM {t}"),
        format!(
            "CREATE PROCEDURE {t}_p() BEGIN \
               SELECT id, label FROM {t} WHERE id <= 2 ORDER BY id; \
               SELECT COUNT(*) AS n FROM {t}; \
             END"
        ),
    ];
    for sql in &setup {
        db.execute(sql, 10).await.expect(sql);
    }

    // Clean up even when a check fails, then report the failure.
    let outcome = AssertUnwindSafe(checks(&database, &t, &db, &meta, &cfg, pw))
        .catch_unwind()
        .await;

    for sql in [
        format!("DROP PROCEDURE IF EXISTS {t}_p"),
        format!("DROP VIEW IF EXISTS {t}_v"),
        format!("DROP TABLE IF EXISTS {t}"),
    ] {
        db.execute(&sql, 10).await.expect("cleanup");
    }
    db.close().await.unwrap();
    meta.close().await.unwrap();
    if let Err(panic) = outcome {
        std::panic::resume_unwind(panic);
    }
}

async fn checks(
    database: &str,
    t: &str,
    db: &Arc<dyn RelationalConnection>,
    meta: &Arc<dyn RelationalConnection>,
    cfg: &ConnectionConfig,
    pw: Option<&str>,
) {
    // Values: precision, NULL vs empty string, binary, JSON, utf8mb4, BIT/YEAR/ENUM/SET,
    // date-times exactly as stored.
    let r = db
        .exec_one(
            &format!(
                "SELECT id, big, ubig, amount, label, note, payload, bin4, doc, flags, yr, size,
                   perms, created_at, seen_at FROM {t} WHERE id <= 2 ORDER BY id"
            ),
            1000,
        )
        .await
        .unwrap();
    let types: Vec<&str> = r.columns.iter().map(|c| c.type_name.as_str()).collect();
    assert_eq!(
        types,
        [
            "BIGINT",
            "BIGINT",
            "BIGINT UNSIGNED",
            "DECIMAL",
            "VARCHAR",
            "TEXT",
            "BLOB",
            "BINARY",
            "JSON",
            "BIT",
            "YEAR",
            "ENUM",
            "SET",
            "DATETIME",
            "TIMESTAMP"
        ]
    );
    assert_eq!(r.columns[1].kind, ValueKind::Number);
    assert_eq!(r.columns[3].kind, ValueKind::Number);
    assert_eq!(r.columns[6].kind, ValueKind::Binary);
    assert_eq!(r.columns[8].kind, ValueKind::Json);
    assert_eq!(r.columns[13].kind, ValueKind::Temporal);
    let row = &r.rows[0];
    assert_eq!(row[1], Cell::text("9007199254740993"));
    assert_eq!(row[2], Cell::text("18446744073709551615"));
    assert_eq!(row[3], Cell::text("123456789012345678901234.123456"));
    assert_eq!(row[4], Cell::text("中文 emoji 😀👍🏽"));
    assert_eq!(row[5], Cell::Null);
    assert_eq!(row[6], Cell::blob(&[0xde, 0xad, 0xbe, 0xef]));
    assert_eq!(row[7], Cell::blob(&[0x00, 0xff, 0x10, 0xab]));
    assert_eq!(row[8], Cell::text(r#"{"n": [1, 2], "name": "李雷"}"#));
    assert_eq!(row[9], Cell::text("00000101"));
    assert_eq!(row[10], Cell::text("2024"));
    assert_eq!(row[11], Cell::text("medium"));
    assert_eq!(row[12], Cell::text("read,write"));
    assert_eq!(row[13], Cell::text("2024-02-29 13:45:30.123456"));
    assert_eq!(row[14], Cell::text("2024-02-29 13:45:30.500"));
    let row = &r.rows[1];
    assert_eq!(row[4], Cell::text(""));
    assert_eq!(row[6], Cell::Null);
    assert_eq!(row[12], Cell::text(""));

    // 1000-row cap and "load more".
    let first = db
        .exec_one(&format!("SELECT id FROM {t} ORDER BY id"), 1000)
        .await
        .unwrap();
    assert_eq!(first.rows.len(), 1000);
    assert!(first.has_more);
    let second = db.fetch_more(1000).await.unwrap();
    assert_eq!(second.rows[0][0], Cell::text("1001"));
    assert!(second.has_more);
    let third = db.fetch_more(1000).await.unwrap();
    assert_eq!(third.rows.len(), 500);
    assert!(!third.has_more);
    assert!(db.fetch_more(1000).await.is_err());

    // An abandoned large result must not hold up the next statement (KILL QUERY path).
    let big = db
        .exec_one(
            &format!("SELECT a.id, b.id FROM {t} a CROSS JOIN {t} b CROSS JOIN {t} c"),
            10,
        )
        .await
        .unwrap();
    assert!(big.has_more);
    let started = Instant::now();
    let after = db.exec_one("SELECT 42 AS answer", 10).await.unwrap();
    assert_eq!(after.rows[0][0], Cell::text("42"));
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "took {:?}",
        started.elapsed()
    );

    // DML.
    let upd = db
        .exec_one(&format!("UPDATE {t} SET note = 'n' WHERE id > 2400"), 10)
        .await
        .unwrap();
    assert_eq!(upd.rows_affected, Some(100));
    assert!(!upd.is_query);
    let ins = db
        .exec_one(
            &format!("INSERT INTO {t} (id, label) VALUES (9999, 'new'), (10000, 'new')"),
            10,
        )
        .await
        .unwrap();
    assert_eq!(ins.rows_affected, Some(2));
    let del = db
        .exec_one(&format!("DELETE FROM {t} WHERE id >= 9999"), 10)
        .await
        .unwrap();
    assert_eq!(del.rows_affected, Some(2));
    let ddl = db
        .exec_one(&format!("CREATE INDEX {t}_label ON {t} (label)"), 10)
        .await
        .unwrap();
    assert_eq!(ddl.rows_affected, None);
    assert_eq!(ddl.message.as_deref(), Some("CREATE"));

    // Several result sets: a procedure, and several statements in one string.
    let sets = db.execute(&format!("CALL {t}_p()"), 1000).await.unwrap();
    assert_eq!(sets.len(), 2, "{sets:?}");
    assert_eq!(sets[0].rows.len(), 2);
    assert_eq!(sets[1].rows[0][0], Cell::text("2500"));
    let sets = db
        .execute("SELECT 1 AS a; SELECT 2 AS b, 3 AS c", 10)
        .await
        .unwrap();
    assert_eq!(sets.len(), 2);
    assert_eq!(sets[1].columns[1].name, "c");
    // Big sets inside a procedure are capped, later sets still arrive.
    let sets = db.execute(&format!("CALL {t}_p()"), 1).await.unwrap();
    assert_eq!(sets.len(), 2);
    assert!(!sets[0].has_more);
    assert!(sets[0].message.is_some());

    // Metadata (on the separate metadata connection).
    let tables = meta.list_tables(database, None).await.unwrap();
    assert!(tables
        .iter()
        .any(|x| x.name == t && x.kind == TableKind::Table));
    assert!(tables
        .iter()
        .any(|x| x.name == format!("{t}_v") && x.kind == TableKind::View));
    let table = TableRef {
        database: database.to_owned(),
        schema: None,
        name: t.to_owned(),
    };
    let cols = meta.list_columns(&table).await.unwrap();
    assert_eq!(cols.len(), 16);
    assert!(cols[0].primary_key && !cols[0].nullable);
    assert_eq!(cols[2].type_name, "bigint unsigned");
    assert!(cols[15].default_value.is_some());
    let completion = meta.completion_schema(database).await.unwrap();
    let entry = completion.iter().find(|x| x.name == t).expect("table");
    assert_eq!(entry.columns[0], "id");
    assert!(entry.schema.is_none());

    // Table pages.
    assert_eq!(meta.count_rows(&table, None).await.unwrap(), 2500);
    let page = db
        .fetch_page(&PageRequest {
            table: table.clone(),
            sort: Some(SortSpec {
                column: "id".into(),
                descending: true,
            }),
            offset: 100,
            limit: 50,
            filter: None,
            rowid: None,
            key: Vec::new(),
        })
        .await
        .unwrap();
    assert_eq!(page.rows.len(), 50);
    assert!(page.has_more);
    assert_eq!(page.rows[0][0], Cell::text("2400"));
    let last = db
        .fetch_page(&PageRequest {
            table: table.clone(),
            sort: None,
            offset: 2450,
            limit: 100,
            filter: None,
            rowid: None,
            key: Vec::new(),
        })
        .await
        .unwrap();
    assert_eq!(last.rows.len(), 50);
    assert!(!last.has_more);

    // A session opened for another database resolves unqualified names there.
    let other = driver_for(DbKind::Mysql)
        .connect(ConnectParams {
            config: cfg,
            password: pw,
            database: Some(database),
            endpoint: None,
            tls_passphrase: None,
            found_rows: false,
            sentinel_password: None,
        })
        .await
        .unwrap();
    let other = other.relational().unwrap().clone();
    let r = other.exec_one("SELECT DATABASE()", 10).await.unwrap();
    assert_eq!(r.rows[0][0], Cell::text(database));
    other.close().await.unwrap();

    // Errors: vendor code + SQLSTATE, and the position of syntax errors.
    let err = db
        .exec_one(&format!("SELECT nope FROM {t}"), 10)
        .await
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::Query);
    assert_eq!(err.code.as_deref(), Some("1054 (42S22)"));
    let err = db
        .exec_one("SELECT id,\n  label FROM FROM x", 10)
        .await
        .unwrap_err();
    assert_eq!(err.code.as_deref(), Some("1064 (42000)"));
    assert_eq!(err.position, Some(25), "{err:?}");
    let err = db
        .exec_one("SELECT * FROM missing_table_xyz", 10)
        .await
        .unwrap_err();
    assert_eq!(err.code.as_deref(), Some("1146 (42S02)"));

    // Cancel: KILL QUERY from another connection while the statement runs.
    assert!(!db.cancel().await.unwrap(), "nothing running");
    let runner = {
        let db = db.clone();
        let t = t.to_owned();
        tokio::spawn(async move {
            db.execute(
                &format!(
                    "SELECT COUNT(*) FROM {t} a CROSS JOIN {t} b CROSS JOIN {t} c \
                     WHERE a.id + b.id + c.id > -1"
                ),
                10,
            )
            .await
        })
    };
    tokio::time::sleep(Duration::from_millis(300)).await;
    let started = Instant::now();
    assert!(db.cancel().await.unwrap());
    let err = runner.await.unwrap().unwrap_err();
    assert_eq!(err.code.as_deref(), Some("1317 (70100)"), "{err:?}");
    assert!(started.elapsed() < Duration::from_secs(5));
    // The connection is still usable.
    let r = db.exec_one("SELECT 1", 10).await.unwrap();
    assert_eq!(r.rows[0][0], Cell::text("1"));
}
