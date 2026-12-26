//! PostgreSQL integration test.
//!
//! Runs only when `TEST_PG_URL` is set, e.g.
//!
//! ```sh
//! docker compose up -d postgres
//! TEST_PG_URL=postgres://dbclient:dbclient@localhost:5432/dbclient cargo test --test postgres
//! ```
//!
//! Everything happens inside a throw-away schema that is dropped at the end.
// Tests start their own tasks and threads, outside any agent call (no language scope to keep).
#![allow(clippy::disallowed_methods)]

mod common;

use std::panic::AssertUnwindSafe;

use common::ExecOne;
use db_client_lib::drivers::{
    driver_for, AnyConnection, ConnectParams, DbKind, PageRequest, SortSpec, TableKind, TableRef,
};
use db_client_lib::error::ErrorKind;
use db_client_lib::store::config::{ConnectionConfig, Environment, SslMode};
use db_client_lib::value::{Cell, ValueKind};
use futures_util::FutureExt;
use tokio_postgres::config::Host;

fn base_config() -> ConnectionConfig {
    ConnectionConfig {
        id: String::new(),
        name: "pg test".into(),
        kind: DbKind::Postgres,
        color: None,
        environment: Environment::Test,
        host: None,
        port: None,
        user: None,
        database: None,
        ssl_mode: Some(SslMode::Prefer),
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

/// Builds a profile from `TEST_PG_URL`; `None` skips the test.
fn config_from_env() -> Option<(ConnectionConfig, Option<String>)> {
    let url = std::env::var("TEST_PG_URL")
        .ok()
        .filter(|u| !u.is_empty())?;
    let parsed: tokio_postgres::Config = url.parse().expect("TEST_PG_URL is not a PostgreSQL URL");
    let host = match parsed.get_hosts().first() {
        Some(Host::Tcp(h)) => h.clone(),
        _ => "localhost".into(),
    };
    let mut cfg = base_config();
    cfg.host = Some(host);
    cfg.port = parsed.get_ports().first().copied();
    cfg.user = parsed.get_user().map(str::to_owned);
    cfg.database = parsed.get_dbname().map(str::to_owned);
    if url.contains("sslmode=disable") {
        cfg.ssl_mode = Some(SslMode::Disable);
    }
    let password = parsed
        .get_password()
        .map(|p| String::from_utf8_lossy(p).into_owned());
    Some((cfg, password))
}

async fn connect(cfg: &ConnectionConfig, password: Option<&str>) -> AnyConnection {
    driver_for(DbKind::Postgres)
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
    let err = driver_for(DbKind::Postgres)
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
async fn postgres_end_to_end() {
    let Some((cfg, password)) = config_from_env() else {
        eprintln!("TEST_PG_URL not set — skipping PostgreSQL integration test");
        return;
    };
    let pw = password.as_deref();

    let version = driver_for(DbKind::Postgres)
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
    assert!(version.starts_with("PostgreSQL "), "{version}");

    let conn = connect(&cfg, pw).await;
    let db = conn.relational().unwrap().clone();
    let database = cfg.database.clone().unwrap_or_else(|| "postgres".into());
    assert!(db.list_databases().await.unwrap().contains(&database));

    let schema = format!("dbclient_test_{}", uuid::Uuid::new_v4().simple());
    let setup = format!(
        "CREATE SCHEMA {schema};
         CREATE TABLE {schema}.items (
           id bigint PRIMARY KEY,
           big bigint,
           amount numeric(30, 6),
           label text,
           note text,
           payload bytea,
           created_at timestamptz DEFAULT now()
         );
         INSERT INTO {schema}.items (id, big, amount, label, note, payload) VALUES
           (1, 9007199254740993, 12345678901234567890.123456, 'first', NULL, '\\xdeadbeef'),
           (2, -1, 0.1, '', 'x', NULL);
         INSERT INTO {schema}.items (id, big, label)
           SELECT g, g * 1000, 'row ' || g FROM generate_series(3, 2500) AS g;
         CREATE VIEW {schema}.v_items AS SELECT id, label FROM {schema}.items;"
    );
    db.execute(&setup, 10).await.expect("setup");

    // Clean up even when a check fails, then report the failure.
    let outcome = AssertUnwindSafe(async {
        // Values: precision, NULL vs empty string, bytea as blob.
        let r = db
            .exec_one(
                &format!("SELECT id, big, amount, label, note, payload FROM {schema}.items WHERE id <= 2 ORDER BY id"),
                1000,
            )
            .await
            .unwrap();
        assert_eq!(r.columns[1].type_name, "int8");
        assert_eq!(r.columns[1].kind, ValueKind::Number);
        assert_eq!(r.rows[0][1], Cell::text("9007199254740993"));
        assert_eq!(r.rows[0][2], Cell::text("12345678901234567890.123456"));
        assert_eq!(r.rows[0][4], Cell::Null);
        assert_eq!(r.rows[1][3], Cell::text(""));
        assert_eq!(r.rows[0][5], Cell::blob(&[0xde, 0xad, 0xbe, 0xef]));

        // 1000-row cap and "load more".
        let first = db
            .exec_one(&format!("SELECT id FROM {schema}.items ORDER BY id"), 1000)
            .await
            .unwrap();
        assert_eq!(first.rows.len(), 1000);
        assert!(first.has_more);
        let second = db.fetch_more(1000).await.unwrap();
        assert_eq!(second.rows[0][0], Cell::text("1001"));
        let third = db.fetch_more(1000).await.unwrap();
        assert_eq!(third.rows.len(), 500);
        assert!(!third.has_more);

        // An abandoned cursor must not block the next statement.
        let big = db
            .exec_one("SELECT g FROM generate_series(1, 5000000) AS g", 10)
            .await
            .unwrap();
        assert!(big.has_more);
        let after = db.exec_one("SELECT 42 AS answer", 10).await.unwrap();
        assert_eq!(after.rows[0][0], Cell::text("42"));

        // DML.
        let upd = db
            .exec_one(&format!("UPDATE {schema}.items SET note = 'n' WHERE id > 2400"), 10)
            .await
            .unwrap();
        assert_eq!(upd.rows_affected, Some(100));
        assert!(!upd.is_query);

        // Metadata.
        assert!(db.list_schemas(&database).await.unwrap().contains(&schema));
        let tables = db.list_tables(&database, Some(&schema)).await.unwrap();
        assert_eq!(tables.len(), 2);
        assert!(tables.iter().any(|t| t.name == "v_items" && t.kind == TableKind::View));
        let table = TableRef {
            database: database.clone(),
            schema: Some(schema.clone()),
            name: "items".into(),
        };
        let cols = db.list_columns(&table).await.unwrap();
        assert_eq!(cols.len(), 7);
        assert!(cols[0].primary_key);
        assert!(cols[6].default_value.is_some());
        let completion = db.completion_schema(&database).await.unwrap();
        assert!(completion
            .iter()
            .any(|t| t.schema.as_deref() == Some(schema.as_str()) && t.name == "items"));

        // Table pages.
        assert_eq!(db.count_rows(&table, None).await.unwrap(), 2500);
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

        // Several statements in one string: one result each.
        let sets = db
            .execute(
                &format!(
                    "SELECT 1 AS a; UPDATE {schema}.items SET note = note WHERE id = 1; \
                     SELECT 2 AS b, 3 AS c"
                ),
                10,
            )
            .await
            .unwrap();
        assert_eq!(sets.len(), 3);
        assert_eq!(sets[0].rows[0][0], Cell::text("1"));
        assert!(!sets[1].is_query);
        assert_eq!(sets[2].columns.len(), 2);

        // Cancel a running statement from another task.
        assert!(!db.cancel().await.unwrap(), "nothing running");
        let runner = {
            let db = db.clone();
            tokio::spawn(async move { db.execute("SELECT pg_sleep(30)", 10).await })
        };
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert!(db.cancel().await.unwrap());
        let err = runner.await.unwrap().unwrap_err();
        assert_eq!(err.code.as_deref(), Some("57014"), "{err:?}");
        let r = db.exec_one("SELECT 1", 10).await.unwrap();
        assert_eq!(r.rows[0][0], Cell::text("1"));

        // Errors carry SQLSTATE and position.
        let err = db
            .exec_one(&format!("SELECT nope FROM {schema}.items"), 10)
            .await
            .unwrap_err();
        assert_eq!(err.kind, ErrorKind::Query);
        assert_eq!(err.code.as_deref(), Some("42703"));
        assert_eq!(err.position, Some(8));
    })
    .catch_unwind()
    .await;

    db.execute(&format!("DROP SCHEMA {schema} CASCADE"), 10)
        .await
        .expect("cleanup");
    db.close().await.unwrap();
    if let Err(panic) = outcome {
        std::panic::resume_unwind(panic);
    }
}
