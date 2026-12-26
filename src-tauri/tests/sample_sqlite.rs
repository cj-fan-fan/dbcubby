//! End-to-end checks against `examples/sample.sqlite` through the public driver API
//! (the same calls the Tauri commands make). Works on a temporary copy of the file.

mod common;

use std::path::PathBuf;

use common::ExecOne;
use db_client_lib::drivers::{
    driver_for, ConnectParams, DbKind, PageRequest, SortSpec, TableKind, TableRef,
};
use db_client_lib::store::config::{ConnectionConfig, Environment};
use db_client_lib::value::{Cell, ValueKind};

fn sample_copy() -> PathBuf {
    let src = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../examples/sample.sqlite");
    let dst = std::env::temp_dir().join(format!("dbclient-sample-{}.sqlite", uuid::Uuid::new_v4()));
    std::fs::copy(&src, &dst)
        .expect("examples/sample.sqlite exists (see examples/make-sample.sql)");
    dst
}

fn config(path: &std::path::Path) -> ConnectionConfig {
    ConnectionConfig {
        id: "sample".into(),
        name: "sample".into(),
        kind: DbKind::Sqlite,
        color: Some("blue".into()),
        environment: Environment::Dev,
        host: None,
        port: None,
        user: None,
        database: None,
        ssl_mode: None,
        save_password: false,
        show_system_databases: false,
        file_path: Some(path.to_string_lossy().into_owned()),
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

#[tokio::test]
async fn sample_database_end_to_end() {
    let path = sample_copy();
    let cfg = config(&path);
    let params = || ConnectParams {
        config: &cfg,
        password: None,
        database: None,
        endpoint: None,
        tls_passphrase: None,
        found_rows: false,
        sentinel_password: None,
    };

    let version = driver_for(DbKind::Sqlite)
        .test_connection(params())
        .await
        .unwrap();
    assert!(version.starts_with("SQLite 3."), "{version}");

    // Metadata connection and a separate "tab" session, like the app.
    let meta = driver_for(DbKind::Sqlite).connect(params()).await.unwrap();
    let session = driver_for(DbKind::Sqlite).connect(params()).await.unwrap();
    let meta = meta.relational().unwrap();
    let db = session.relational().unwrap();

    assert_eq!(meta.list_databases().await.unwrap(), vec!["main"]);
    assert!(meta.list_schemas("main").await.unwrap().is_empty());
    let tables = meta.list_tables("main", None).await.unwrap();
    let names: Vec<_> = tables.iter().map(|t| t.name.as_str()).collect();
    for expected in [
        "app_settings",
        "customers",
        "order_items",
        "orders",
        "products",
    ] {
        assert!(names.contains(&expected), "{names:?}");
    }
    assert!(tables
        .iter()
        .any(|t| t.name == "v_order_summary" && t.kind == TableKind::View));

    // Big integers survive as strings; NULL and '' stay distinct; BLOBs become previews.
    let r = db
        .exec_one("SELECT id, tracking_no, total FROM orders WHERE id = 4", 10)
        .await
        .unwrap();
    assert_eq!(r.rows[0][1], Cell::text("9007199258741005"));
    assert_eq!(r.columns[1].kind, ValueKind::Number);
    let r = db
        .exec_one(
            "SELECT key, value FROM app_settings WHERE key IN ('empty_string', 'null_value') ORDER BY key",
            10,
        )
        .await
        .unwrap();
    assert_eq!(r.rows[0][1], Cell::text(""));
    assert_eq!(r.rows[1][1], Cell::Null);
    let r = db
        .exec_one("SELECT thumbnail FROM products WHERE id = 1", 10)
        .await
        .unwrap();
    match &r.rows[0][0] {
        Cell::Blob { blob } => {
            assert_eq!(blob.len, 112);
            assert_eq!(blob.hex.len(), 64);
        }
        other => panic!("expected blob, got {other:?}"),
    }

    // Default cap + load more over 12,500 rows.
    let first = db
        .exec_one("SELECT * FROM order_items", 1000)
        .await
        .unwrap();
    assert_eq!(first.rows.len(), 1000);
    assert!(first.has_more);
    let mut total = first.rows.len();
    loop {
        let more = db.fetch_more(1000).await.unwrap();
        total += more.rows.len();
        if !more.has_more {
            break;
        }
    }
    assert_eq!(total, 12_500);

    // Writes from the session are visible to the metadata connection.
    let ins = db
        .exec_one(
            "INSERT INTO customers (name, email, created_at) VALUES ('测试 用户', NULL, date('now'))",
            10,
        )
        .await
        .unwrap();
    assert_eq!(ins.rows_affected, Some(1));
    let upd = db
        .exec_one(
            "UPDATE products SET stock = stock + 1 WHERE category = 'Books'",
            10,
        )
        .await
        .unwrap();
    assert_eq!(upd.rows_affected, Some(50));
    let table = TableRef {
        database: "main".into(),
        schema: None,
        name: "customers".into(),
    };
    assert_eq!(meta.count_rows(&table, None).await.unwrap(), 2001);

    // Table tab: sorted page.
    let page = db
        .fetch_page(&PageRequest {
            table: table.clone(),
            sort: Some(SortSpec {
                column: "balance".into(),
                descending: true,
            }),
            offset: 0,
            limit: 500,
            filter: None,
            rowid: None,
            key: Vec::new(),
        })
        .await
        .unwrap();
    assert_eq!(page.rows.len(), 500);
    assert!(page.has_more);
    assert_eq!(page.columns[5].name, "balance");

    let completion = meta.completion_schema("main").await.unwrap();
    let orders = completion.iter().find(|t| t.name == "orders").unwrap();
    assert!(orders.columns.contains(&"tracking_no".to_string()));

    meta.close().await.unwrap();
    db.close().await.unwrap();
    std::fs::remove_file(path).ok();
}
