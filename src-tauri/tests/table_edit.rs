//! Editing table data, through the same code the UI calls (`commands::edit::*_in`): inserts
//! with defaults, updates (NULL vs empty string, DEFAULT, changed keys), deletes, composite
//! and unique keys, read-only tables, rows changed or deleted by another session meanwhile
//! (the whole batch rolls back), database errors, BIGINT / DECIMAL / JSON / Chinese and emoji
//! values, manual commit (commit, rollback, a failed second save), the history.
//!
//! SQLite always runs, on a copy of `examples/sample.sqlite` in a temporary directory.
//! PostgreSQL runs with `TEST_PG_URL`, MySQL with `TEST_MYSQL_URL` (see docs/development.md):
//!
//! ```sh
//! TEST_PG_URL=postgres://dbclient:dbclient@localhost:5432/dbclient \
//! TEST_MYSQL_URL=mysql://dbclient:dbclient@localhost:3306/dbclient cargo test --test table_edit
//! ```
//!
//! Tables and views are named `edit_test_<random>…` and dropped at the end, also when an
//! assertion fails.

use std::panic::AssertUnwindSafe;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use futures_util::FutureExt;

use db_client_lib::commands::edit::{cell_hex_in, preview_in, save_in, SaveOutcome};
use db_client_lib::commands::query::{execute_in, tx_end_in};
use db_client_lib::drivers::{DbKind, PageRequest, SortSpec, TableRef, TxStatus};
use db_client_lib::edit::{CellValue, Change, EditValue, EditorKind, KeyKind, SetValue, TableMeta};
use db_client_lib::error::DbError;
use db_client_lib::ssh::known_hosts::KnownHosts;
use db_client_lib::ssh::SshEnv;
use db_client_lib::state::AppState;
use db_client_lib::store::config::{ConfigStore, ConnectionConfig, Environment, SslMode};
use db_client_lib::store::favorites::Favorites;
use db_client_lib::store::history::{History, HistoryQuery};
use db_client_lib::store::secrets::Secrets;
use db_client_lib::store::settings::Settings;
use db_client_lib::value::{Cell, QueryResult};

// ---------------------------------------------------------------------------------------
// Setup
// ---------------------------------------------------------------------------------------

struct Env {
    state: AppState,
    dir: PathBuf,
}

impl Drop for Env {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn env() -> Env {
    let dir = std::env::temp_dir().join(format!("dbclient-edit-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let store = ConfigStore::load(&dir).unwrap();
    let secrets = Secrets::dev_file(dir.join("passwords.json"));
    let ssh = Arc::new(SshEnv::new(KnownHosts {
        read_only: vec![],
        app_file: dir.join("known_hosts"),
    }));
    let settings = Settings::load(&dir);
    let history = History::open(&dir, settings.clone()).unwrap();
    let favorites = Favorites::load(&dir);
    Env {
        state: AppState::new(store, secrets, ssh, history, favorites, settings),
        dir,
    }
}

fn config(kind: DbKind) -> ConnectionConfig {
    ConnectionConfig {
        id: String::new(),
        name: format!("{kind:?} edit test"),
        kind,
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

fn pg_from_env() -> Option<(ConnectionConfig, Option<String>)> {
    let url = std::env::var("TEST_PG_URL")
        .ok()
        .filter(|u| !u.is_empty())?;
    let parsed: tokio_postgres::Config = url.parse().expect("TEST_PG_URL");
    let mut cfg = config(DbKind::Postgres);
    cfg.host = Some(match parsed.get_hosts().first() {
        Some(tokio_postgres::config::Host::Tcp(h)) => h.clone(),
        _ => "localhost".into(),
    });
    cfg.port = parsed.get_ports().first().copied();
    cfg.user = parsed.get_user().map(str::to_owned);
    cfg.database = parsed.get_dbname().map(str::to_owned);
    cfg.ssl_mode = Some(SslMode::Prefer);
    let pw = parsed
        .get_password()
        .map(|p| String::from_utf8_lossy(p).into_owned());
    Some((cfg, pw))
}

fn mysql_from_env() -> Option<(ConnectionConfig, Option<String>)> {
    let url = std::env::var("TEST_MYSQL_URL")
        .ok()
        .filter(|u| !u.is_empty())?;
    let (base, query) = url.split_once('?').unwrap_or((&url, ""));
    let opts = mysql_async::Opts::from_url(base).expect("TEST_MYSQL_URL");
    let mut cfg = config(DbKind::Mysql);
    cfg.host = Some(opts.ip_or_hostname().to_owned());
    cfg.port = Some(opts.tcp_port());
    cfg.user = opts.user().map(str::to_owned);
    cfg.database = Some(opts.db_name().unwrap_or("dbclient").to_owned());
    if query.contains("ssl=require") {
        cfg.ssl_mode = Some(SslMode::Require);
    }
    Some((cfg, opts.pass().map(str::to_owned)))
}

fn suffix() -> String {
    uuid::Uuid::new_v4().simple().to_string()[..8].to_owned()
}

// ---------------------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------------------

fn text(s: &str) -> Cell {
    Cell::Text(s.into())
}

fn cv(column: &str, value: Cell) -> CellValue {
    CellValue {
        column: column.into(),
        value,
    }
}

fn set(column: &str, value: &str) -> SetValue {
    SetValue {
        column: column.into(),
        value: EditValue::Text(value.into()),
    }
}

fn set_null(column: &str) -> SetValue {
    SetValue {
        column: column.into(),
        value: EditValue::Null,
    }
}

fn set_default(column: &str) -> SetValue {
    SetValue {
        column: column.into(),
        value: EditValue::Default,
    }
}

/// `data.<field>` of an error.
fn data(e: &DbError, field: &str) -> serde_json::Value {
    e.data
        .as_ref()
        .map(|d| d[field].clone())
        .unwrap_or_default()
}

fn tx_status(e: &DbError) -> TxStatus {
    serde_json::from_value(data(e, "tx")["status"].clone()).expect("error without data.tx")
}

/// A table tab (edit session) and another tab on the same connection.
struct Ctx<'a> {
    env: &'a Env,
    kind: DbKind,
    table: TableRef,
    /// The table tab's session.
    sid: String,
    /// Another tab ("someone else").
    other: String,
}

impl<'a> Ctx<'a> {
    async fn new(env: &'a Env, conn_id: &str, kind: DbKind, table: TableRef) -> Ctx<'a> {
        let state = &env.state;
        let sid = state
            .open_session_with(conn_id, None, true)
            .await
            .expect("edit session");
        let other = state
            .open_session(conn_id, None)
            .await
            .expect("second session");
        Ctx {
            env,
            kind,
            table,
            sid,
            other,
        }
    }

    fn q(&self, ident: &str) -> String {
        let quote = if self.kind == DbKind::Mysql { '`' } else { '"' };
        db_client_lib::drivers::quote_ident(ident, quote)
    }

    /// The table, quoted, for SQL of the other tab.
    fn t(&self) -> String {
        db_client_lib::edit::qualified(self.kind, &self.table)
    }

    async fn meta(&self) -> TableMeta {
        let conn = self.env.state.session(&self.sid).await.unwrap();
        conn.relational()
            .unwrap()
            .table_meta(&self.table)
            .await
            .unwrap()
    }

    async fn save(&self, changes: Vec<Change>, manual: bool) -> Result<SaveOutcome, DbError> {
        save_in(
            &self.env.state,
            &self.sid,
            &self.table,
            &changes,
            manual,
            None,
        )
        .await
    }

    async fn saved(&self, changes: Vec<Change>) -> SaveOutcome {
        self.save(changes, false)
            .await
            .unwrap_or_else(|e| panic!("save: {e} {:?} {:?}", e.hint, e.data))
    }

    /// A page of the table tab, filtered, sorted by `sort`.
    async fn page(&self, filter: &str, sort: &str, rowid: Option<&str>) -> QueryResult {
        let conn = self.env.state.session(&self.sid).await.unwrap();
        conn.relational()
            .unwrap()
            .fetch_page(&PageRequest {
                table: self.table.clone(),
                sort: Some(SortSpec {
                    column: sort.into(),
                    descending: false,
                }),
                offset: 0,
                limit: 100,
                filter: (!filter.is_empty()).then(|| filter.to_owned()),
                rowid: rowid.map(str::to_owned),
                key: Vec::new(),
            })
            .await
            .unwrap_or_else(|e| panic!("page {filter}: {e}"))
    }

    async fn other_sql(&self, sql: &str) -> QueryResult {
        let mut out = execute_in(
            &self.env.state,
            &self.other,
            sql.to_owned(),
            None,
            false,
            None,
        )
        .await
        .unwrap_or_else(|e| panic!("{sql}: {e}"));
        out.results.remove(0)
    }

    /// Single value seen by the other tab.
    async fn other_value(&self, sql: &str) -> Cell {
        self.other_sql(sql)
            .await
            .rows
            .first()
            .map(|r| r[0].clone())
            .unwrap_or(Cell::Null)
    }

    async fn close(&self) {
        let _ = self.env.state.close_session(&self.sid).await;
        let _ = self.env.state.close_session(&self.other).await;
    }
}

fn col(r: &QueryResult, name: &str) -> usize {
    r.columns
        .iter()
        .position(|c| c.name == name)
        .unwrap_or_else(|| panic!("no column {name}"))
}

fn idx(meta: &TableMeta, name: &str) -> usize {
    meta.columns
        .iter()
        .position(|c| c.name == name)
        .unwrap_or_else(|| panic!("no column {name}"))
}

fn cell_text(c: &Cell) -> String {
    match c {
        Cell::Text(t) => t.clone(),
        other => panic!("not text: {other:?}"),
    }
}

async fn history(env: &Env) -> Vec<String> {
    tokio::time::sleep(Duration::from_millis(300)).await;
    env.state
        .history
        .list(&HistoryQuery {
            limit: Some(1000),
            ..Default::default()
        })
        .unwrap()
        .into_iter()
        .map(|e| e.statement)
        .collect()
}

/// Runs `body`, then `cleanup` even when `body` panicked.
async fn with_cleanup<F, C>(body: F, cleanup: C)
where
    F: std::future::Future<Output = ()>,
    C: std::future::Future<Output = ()>,
{
    let result = AssertUnwindSafe(body).catch_unwind().await;
    cleanup.await;
    if let Err(p) = result {
        std::panic::resume_unwind(p);
    }
}

// ---------------------------------------------------------------------------------------
// The scenario every database must pass
// ---------------------------------------------------------------------------------------

const BIG_MAX: &str = "9223372036854775807";
const AMOUNT: &str = "12345678901234567890.0123456789";
const DOC: &str = r#"{"a": [1, 2], "s": "é"}"#;

/// `CREATE TABLE` of the main test table: reserved word, space and capitals in names, an
/// auto key, a default, a generated column, JSON, BIGINT, high-precision decimals, binary.
fn main_ddl(kind: DbKind, t: &str) -> String {
    match kind {
        DbKind::Postgres => format!(
            r#"CREATE TABLE {t} (
                "Id" bigint GENERATED BY DEFAULT AS IDENTITY PRIMARY KEY,
                "select" text NOT NULL,
                "Note Text" text,
                amount numeric(40,10),
                big bigint,
                doc jsonb,
                flag boolean,
                d integer NOT NULL DEFAULT 7,
                total numeric GENERATED ALWAYS AS (amount * 2) STORED,
                bin bytea,
                at timestamptz DEFAULT now())"#
        ),
        DbKind::Mysql => format!(
            "CREATE TABLE {t} (
                `Id` BIGINT AUTO_INCREMENT PRIMARY KEY,
                `select` VARCHAR(100) NOT NULL,
                `Note Text` TEXT,
                amount DECIMAL(40,10),
                big BIGINT,
                doc JSON,
                flag BOOLEAN,
                d INT NOT NULL DEFAULT 7,
                total DECIMAL(42,10) GENERATED ALWAYS AS (amount * 2) STORED,
                bin VARBINARY(64),
                at DATETIME(6) DEFAULT CURRENT_TIMESTAMP(6)
             ) CHARACTER SET utf8mb4"
        ),
        // SQLite's DECIMAL is NUMERIC affinity (a REAL past 15 digits), so the exact
        // decimal lives in TEXT.
        _ => format!(
            r#"CREATE TABLE {t} (
                "Id" INTEGER PRIMARY KEY,
                "select" TEXT NOT NULL,
                "Note Text" TEXT,
                amount TEXT,
                big INTEGER,
                doc JSON,
                flag BOOLEAN,
                d INTEGER NOT NULL DEFAULT 7,
                total REAL GENERATED ALWAYS AS (amount * 2) STORED,
                bin BLOB,
                at TEXT DEFAULT CURRENT_TIMESTAMP)"#
        ),
    }
}

async fn main_scenario(c: &Ctx<'_>) {
    let kind = c.kind;
    let state = &c.env.state;
    let meta = c.meta().await;
    assert!(meta.read_only.is_none(), "{:?}", meta.read_only);
    let key = meta.key.as_ref().unwrap();
    assert_eq!(
        (key.kind, key.columns.clone()),
        (KeyKind::Primary, vec!["Id".to_string()])
    );
    let column = |n: &str| &meta.columns[idx(&meta, n)];
    assert!(column("Id").auto && column("Id").key);
    assert!(column("total")
        .read_only
        .as_deref()
        .unwrap()
        .contains("生成列"));
    assert!(column("bin").read_only.is_some());
    assert_eq!(column("bin").editor, EditorKind::Binary);
    assert_eq!(column("doc").editor, EditorKind::Json);
    assert_eq!(column("flag").editor, EditorKind::Bool);
    assert_eq!(
        column("d")
            .default
            .as_deref()
            .map(|d| d.trim_matches(['(', ')', '\''])),
        Some("7")
    );
    let truth = if kind == DbKind::Postgres { "t" } else { "1" };
    let i = |n: &str| idx(&meta, n);

    // ---- Insert: defaults and the auto key are filled in by the database and read back.
    let out = c
        .saved(vec![
            Change::Insert {
                set: vec![
                    set("select", "中文 😀"),
                    set("amount", AMOUNT),
                    set("big", BIG_MAX),
                    set("doc", DOC),
                    set("flag", truth),
                    set_null("Note Text"),
                    set_default("d"),
                ],
            },
            Change::Insert {
                set: vec![set("select", "second"), set("Note Text", "")],
            },
        ])
        .await;
    assert!(out.committed);
    assert_eq!((out.statements, out.tx.status), (2, TxStatus::Idle));
    assert_eq!(out.rows.len(), 2, "both new rows read back");
    let r1 = out.rows[0].row.clone();
    let id1 = cell_text(&r1[i("Id")]);
    let id2 = cell_text(&out.rows[1].row[i("Id")]);
    assert_ne!(id1, id2);
    assert_eq!(r1[i("select")], text("中文 😀"));
    assert_eq!(r1[i("amount")], text(AMOUNT), "DECIMAL keeps every digit");
    assert_eq!(r1[i("big")], text(BIG_MAX));
    assert_eq!(r1[i("doc")], text(DOC));
    assert_eq!(r1[i("flag")], text(truth));
    assert_eq!(r1[i("d")], text("7"), "default filled in");
    assert_eq!(r1[i("Note Text")], Cell::Null);
    assert_eq!(
        out.rows[1].row[i("Note Text")],
        text(""),
        "empty string is not NULL"
    );
    assert_ne!(r1[i("at")], Cell::Null, "default timestamp filled in");
    if kind != DbKind::Sqlite {
        assert_eq!(
            r1[i("total")],
            text("24691357802469135780.0246913578"),
            "generated column computed"
        );
    }
    // What was read back is exactly what a page shows.
    let page = c.page(&format!("{} = {id1}", c.q("Id")), "Id", None).await;
    assert_eq!(page.rows, vec![r1.clone()]);

    // ---- Update: empty string, DEFAULT, tiny decimal, JSON, the key itself.
    let new_id1 = (id1.parse::<i64>().unwrap() + 1000).to_string();
    let out = c
        .saved(vec![Change::Update {
            key: vec![cv("Id", text(&id1))],
            old: vec![
                cv("Note Text", Cell::Null),
                cv("amount", text(AMOUNT)),
                cv("doc", text(DOC)),
                cv("d", text("7")),
                cv("Id", text(&id1)),
            ],
            set: vec![
                set("Note Text", ""),
                set("amount", "-0.0000000001"),
                set("doc", r#"{"b": null}"#),
                set_default("d"),
                set("Id", &new_id1),
            ],
        }])
        .await;
    assert_eq!(out.rows.len(), 1, "read back by its new key");
    let r1 = out.rows[0].row.clone();
    assert_eq!(r1[i("Id")], text(&new_id1));
    assert_eq!(r1[i("Note Text")], text(""));
    assert_eq!(r1[i("amount")], text("-0.0000000001"));
    assert_eq!(r1[i("doc")], text(r#"{"b": null}"#));
    assert_eq!(r1[i("d")], text("7"));
    let id1 = new_id1;

    // Setting a value it already has still finds the row (MySQL: CLIENT_FOUND_ROWS).
    c.saved(vec![Change::Update {
        key: vec![cv("Id", text(&id1))],
        old: vec![cv("select", text("中文 😀"))],
        set: vec![set("select", "中文 😀")],
    }])
    .await;

    // ---- Preview: the statements with readable values, in execution order.
    let preview = preview_in(
        state,
        &c.sid,
        &c.table,
        &[
            Change::Insert {
                set: vec![set("select", "it's")],
            },
            Change::Delete {
                key: vec![cv("Id", text(&id2))],
            },
        ],
    )
    .await
    .unwrap();
    assert_eq!(preview.len(), 2);
    assert!(
        preview[0].sql.starts_with("DELETE FROM"),
        "{}",
        preview[0].sql
    );
    assert!(
        preview[0].sql.ends_with(&format!("{} = {id2}", c.q("Id"))),
        "{}",
        preview[0].sql
    );
    assert!(preview[1].sql.contains("'it''s'"), "{}", preview[1].sql);
    assert_eq!(preview[1].change, 0);

    // ---- Another tab changes row 2: a batch that also edits it fails as a whole.
    let other_update = format!(
        "UPDATE {} SET {} = 'changed by B' WHERE {} = {id2}",
        c.t(),
        c.q("select"),
        c.q("Id")
    );
    c.other_sql(&other_update).await;
    let e = c
        .save(
            vec![
                Change::Insert {
                    set: vec![set("select", "z-not-saved")],
                },
                Change::Update {
                    key: vec![cv("Id", text(&id1))],
                    old: vec![cv("select", text("中文 😀"))],
                    set: vec![set("select", "x-not-saved")],
                },
                Change::Update {
                    key: vec![cv("Id", text(&id2))],
                    old: vec![cv("select", text("second"))],
                    set: vec![set("select", "y-not-saved")],
                },
            ],
            false,
        )
        .await
        .unwrap_err();
    assert_eq!(e.code.as_deref(), Some("EDIT_CONFLICT"), "{e}");
    assert_eq!(data(&e, "change"), 2, "names the row that changed");
    assert_eq!(data(&e, "conflict"), true);
    assert_eq!(tx_status(&e), TxStatus::Idle, "rolled back");
    let names = c.page("", "Id", None).await;
    let selects: Vec<Cell> = names
        .rows
        .iter()
        .map(|r| r[col(&names, "select")].clone())
        .collect();
    assert_eq!(
        selects,
        vec![text("changed by B"), text("中文 😀")],
        "nothing of the batch was kept"
    );

    // ---- Another tab deletes it: deleting it again is a conflict too.
    c.other_sql(&format!(
        "DELETE FROM {} WHERE {} = {id2}",
        c.t(),
        c.q("Id")
    ))
    .await;
    let e = c
        .save(
            vec![Change::Delete {
                key: vec![cv("Id", text(&id2))],
            }],
            false,
        )
        .await
        .unwrap_err();
    assert_eq!(
        (e.code.as_deref(), data(&e, "change")),
        (Some("EDIT_CONFLICT"), serde_json::json!(0))
    );
    assert!(e.message.contains("不存在"), "{}", e.message);

    // ---- A database error (duplicate key) rolls back the statements before it.
    let e = c
        .save(
            vec![
                Change::Update {
                    key: vec![cv("Id", text(&id1))],
                    old: vec![cv("Note Text", text(""))],
                    set: vec![set("Note Text", "before the error")],
                },
                Change::Insert {
                    set: vec![set("Id", &id1), set("select", "dup")],
                },
            ],
            false,
        )
        .await
        .unwrap_err();
    assert_eq!(
        (data(&e, "change"), data(&e, "conflict")),
        (serde_json::json!(1), serde_json::json!(false)),
        "{e}"
    );
    assert!(data(&e, "statement")
        .as_str()
        .unwrap()
        .starts_with("INSERT INTO"));
    let note = format!(
        "SELECT {} FROM {} WHERE {} = {id1}",
        c.q("Note Text"),
        c.t(),
        c.q("Id")
    );
    assert_eq!(c.other_value(&note).await, text(""));

    // ---- Binary cells: full length and hex on demand.
    let blob = match kind {
        DbKind::Postgres => "'\\x00ff10'::bytea",
        _ => "X'00ff10'",
    };
    c.other_sql(&format!(
        "UPDATE {} SET bin = {blob} WHERE {} = {id1}",
        c.t(),
        c.q("Id")
    ))
    .await;
    let hex = cell_hex_in(state, &c.sid, &c.table, vec![cv("Id", text(&id1))], "bin")
        .await
        .unwrap();
    assert_eq!((hex.null, hex.len, hex.hex.as_str()), (false, 3, "00ff10"));

    // ---- Manual commit: saved changes wait in the transaction.
    let select_of = format!(
        "SELECT {} FROM {} WHERE {} = {id1}",
        c.q("select"),
        c.t(),
        c.q("Id")
    );
    let edit_select = |from: &str, to: &str| Change::Update {
        key: vec![cv("Id", text(&id1))],
        old: vec![cv("select", text(from))],
        set: vec![set("select", to)],
    };
    let out = c
        .save(vec![edit_select("中文 😀", "manual 1")], true)
        .await
        .unwrap();
    assert!(!out.committed);
    assert_eq!((out.tx.status, out.tx.statements), (TxStatus::Active, 1));
    assert_eq!(
        c.other_value(&select_of).await,
        text("中文 😀"),
        "not visible before commit"
    );
    // A second save in the same transaction; then one that fails undoes only itself.
    let out = c
        .save(vec![edit_select("manual 1", "manual 2")], true)
        .await
        .unwrap();
    assert_eq!((out.tx.status, out.tx.statements), (TxStatus::Active, 2));
    let e = c
        .save(
            vec![Change::Update {
                key: vec![cv("Id", text("987654321"))],
                old: vec![],
                set: vec![set("select", "nobody")],
            }],
            true,
        )
        .await
        .unwrap_err();
    assert_eq!(e.code.as_deref(), Some("EDIT_CONFLICT"));
    assert_eq!(
        tx_status(&e),
        TxStatus::Active,
        "the transaction stays open"
    );
    let page = c.page(&format!("{} = {id1}", c.q("Id")), "Id", None).await;
    assert_eq!(
        page.rows[0][col(&page, "select")],
        text("manual 2"),
        "earlier saves kept"
    );
    // Roll back: everything since the first save is gone.
    let end = tx_end_in(state, &c.sid, false, None).await.unwrap();
    assert_eq!(end.tx.status, TxStatus::Idle);
    let page = c.page(&format!("{} = {id1}", c.q("Id")), "Id", None).await;
    assert_eq!(page.rows[0][col(&page, "select")], text("中文 😀"));
    // Commit: visible to the other tab.
    c.save(vec![edit_select("中文 😀", "committed")], true)
        .await
        .unwrap();
    tx_end_in(state, &c.sid, true, None).await.unwrap();
    assert_eq!(c.other_value(&select_of).await, text("committed"));

    // ---- Delete.
    c.saved(vec![Change::Delete {
        key: vec![cv("Id", text(&id1))],
    }])
    .await;
    assert!(c.page("", "Id", None).await.rows.is_empty());

    // ---- The history has the statements with their values.
    let h = history(c.env).await;
    assert!(
        h.iter().any(|s| s.starts_with("INSERT INTO")
            && s.contains("'中文 😀'")
            && s.contains(BIG_MAX)),
        "{h:#?}"
    );
    assert!(h
        .iter()
        .any(|s| s.starts_with("UPDATE") && s.contains("'y-not-saved'")));
    assert!(h.iter().any(|s| s == "ROLLBACK"));
    assert!(h.iter().any(|s| s == "COMMIT"));
}

/// Composite primary key: update a value and a key column, delete.
async fn composite_scenario(c: &Ctx<'_>) {
    let meta = c.meta().await;
    let key = meta.key.as_ref().unwrap();
    assert_eq!(
        key.columns,
        vec!["order_id".to_string(), "product_id".to_string()]
    );
    let i = |n: &str| idx(&meta, n);
    let out = c
        .saved(vec![
            Change::Insert {
                set: vec![
                    set("order_id", "1"),
                    set("product_id", "1"),
                    set("qty", "3"),
                ],
            },
            Change::Insert {
                set: vec![
                    set("order_id", "1"),
                    set("product_id", "2"),
                    set("qty", "4"),
                ],
            },
        ])
        .await;
    assert_eq!(out.rows.len(), 2);
    let k = |o: &str, p: &str| vec![cv("order_id", text(o)), cv("product_id", text(p))];
    let out = c
        .saved(vec![
            Change::Update {
                key: k("1", "1"),
                old: vec![cv("qty", text("3"))],
                set: vec![set("qty", "30")],
            },
            Change::Update {
                key: k("1", "2"),
                old: vec![cv("product_id", text("2"))],
                set: vec![set("product_id", "5")],
            },
        ])
        .await;
    assert_eq!(out.rows[0].row[i("qty")], text("30"));
    assert_eq!(out.rows[1].row[i("product_id")], text("5"));
    c.saved(vec![Change::Delete { key: k("1", "5") }]).await;
    let page = c.page("", "product_id", None).await;
    assert_eq!(page.rows.len(), 1);
    assert_eq!(page.rows[0][col(&page, "qty")], text("30"));
}

// ---------------------------------------------------------------------------------------
// SQLite
// ---------------------------------------------------------------------------------------

#[tokio::test]
async fn sqlite_table_editing() {
    let env = env();
    // A copy: the repository's sample is never written.
    let db = env.dir.join("sample.sqlite");
    let sample = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../examples/sample.sqlite");
    let original = std::fs::read(&sample).unwrap();
    std::fs::copy(&sample, &db).unwrap();
    let mut cfg = config(DbKind::Sqlite);
    cfg.file_path = Some(db.display().to_string());
    let id = env.state.store.upsert(cfg).await.unwrap().id;
    let table = |name: &str| TableRef {
        database: "main".into(),
        schema: None,
        name: name.into(),
    };
    let setup = rusqlite::Connection::open(&db).unwrap();
    setup
        .execute_batch(&format!(
            "{}; CREATE TABLE items (order_id INTEGER, product_id INTEGER, qty INTEGER, PRIMARY KEY (order_id, product_id));
             CREATE TABLE log (msg TEXT, n);
             CREATE TABLE shadow (rowid TEXT, v TEXT);
             INSERT INTO log VALUES ('a', 5), ('b', 2.5), ('c', 'x');
             INSERT INTO shadow VALUES ('r', 'v');",
            main_ddl(DbKind::Sqlite, "\"Edit Test\"")
        ))
        .unwrap();
    drop(setup);

    let c = Ctx::new(&env, &id, DbKind::Sqlite, table("Edit Test")).await;
    main_scenario(&c).await;
    c.close().await;
    let c = Ctx::new(&env, &id, DbKind::Sqlite, table("items")).await;
    composite_scenario(&c).await;
    c.close().await;

    // ---- No key: rowid tables are edited by rowid; values without a type compare exactly.
    let c = Ctx::new(&env, &id, DbKind::Sqlite, table("log")).await;
    let meta = c.meta().await;
    let key = meta.key.as_ref().unwrap();
    assert_eq!(
        (key.kind, key.columns.clone()),
        (KeyKind::Rowid, vec!["rowid".to_string()])
    );
    let page = c.page("", "msg", Some("rowid")).await;
    let ids = page.row_ids.clone().expect("row ids");
    assert_eq!(page.columns.len(), 2, "rowid is not a column");
    let out = c
        .saved(vec![
            Change::Update {
                key: vec![cv("rowid", text(&ids[0]))],
                old: vec![cv("n", text("5"))],
                set: vec![set("n", "6")],
            },
            Change::Update {
                key: vec![cv("rowid", text(&ids[1]))],
                old: vec![cv("n", text("2.5"))],
                set: vec![set("n", "7")],
            },
            Change::Update {
                key: vec![cv("rowid", text(&ids[2]))],
                old: vec![cv("n", text("x"))],
                set: vec![set("n", "y")],
            },
            Change::Insert {
                set: vec![set("msg", "d"), set("n", "1")],
            },
        ])
        .await;
    assert_eq!(out.rows.len(), 4);
    assert!(out.rows[3].row_id.is_some(), "new row's rowid");
    assert_eq!(out.rows[3].row, vec![text("d"), text("1")]);
    let page = c.page("", "msg", Some("rowid")).await;
    let n: Vec<Cell> = page.rows.iter().map(|r| r[1].clone()).collect();
    assert_eq!(n, vec![text("6"), text("7"), text("y"), text("1")]);
    c.close().await;
    // A column named rowid: another name selects the rowid.
    let c = Ctx::new(&env, &id, DbKind::Sqlite, table("shadow")).await;
    assert_eq!(
        c.meta().await.key.unwrap().columns,
        vec!["_rowid_".to_string()]
    );
    c.close().await;

    // ---- The sample's own tables (on the copy): composite key, TEXT key, decimals; views.
    let c = Ctx::new(&env, &id, DbKind::Sqlite, table("order_items")).await;
    let page = c.page("", "order_id", None).await;
    let (o, p, q) = (
        page.rows[0][col(&page, "order_id")].clone(),
        page.rows[0][col(&page, "product_id")].clone(),
        page.rows[0][col(&page, "quantity")].clone(),
    );
    let qty = (cell_text(&q).parse::<i64>().unwrap() + 1).to_string();
    let out = c
        .saved(vec![Change::Update {
            key: vec![cv("order_id", o), cv("product_id", p)],
            old: vec![cv("quantity", q)],
            set: vec![set("quantity", &qty)],
        }])
        .await;
    assert_eq!(out.rows[0].row[col(&page, "quantity")], text(&qty));
    c.close().await;
    let c = Ctx::new(&env, &id, DbKind::Sqlite, table("customers")).await;
    let page = c.page("", "id", None).await;
    let (cid, balance) = (
        page.rows[0][col(&page, "id")].clone(),
        page.rows[0][col(&page, "balance")].clone(),
    );
    let out = c
        .saved(vec![Change::Update {
            key: vec![cv("id", cid)],
            old: vec![
                cv("balance", balance),
                cv("note", page.rows[0][col(&page, "note")].clone()),
            ],
            set: vec![set("balance", "1234.5"), set("note", "备注 ✓")],
        }])
        .await;
    assert_eq!(out.rows[0].row[col(&page, "balance")], text("1234.5"));
    assert_eq!(out.rows[0].row[col(&page, "note")], text("备注 ✓"));
    c.close().await;
    let c = Ctx::new(&env, &id, DbKind::Sqlite, table("app_settings")).await;
    assert_eq!(c.meta().await.key.unwrap().columns, vec!["key".to_string()]);
    c.close().await;
    let c = Ctx::new(&env, &id, DbKind::Sqlite, table("v_order_summary")).await;
    let ro = c.meta().await.read_only.expect("views are read only");
    assert_eq!(ro.code, "view");
    assert!(c
        .save(vec![Change::Delete { key: vec![] }], false)
        .await
        .is_err());
    c.close().await;

    // The repository's file is untouched.
    assert!(
        std::fs::read(&sample).unwrap() == original,
        "examples/sample.sqlite was changed"
    );
}

/// A save that breaks a rule of the table on SQLite: the error keeps SQLite's extended code
/// next to the failed change. The interface reads it to say which rule (unique, foreign key,
/// NOT NULL, CHECK); without it every one read as a CHECK.
#[tokio::test]
async fn sqlite_save_errors_keep_the_drivers_code() {
    let env = env();
    let db = env.dir.join("codes.sqlite");
    let mut cfg = config(DbKind::Sqlite);
    cfg.file_path = Some(db.display().to_string());
    let id = env.state.store.upsert(cfg).await.unwrap().id;
    let setup = rusqlite::Connection::open(&db).unwrap();
    setup
        .execute_batch(
            "CREATE TABLE parent (id INTEGER PRIMARY KEY);
             CREATE TABLE t (id INTEGER PRIMARY KEY, u TEXT UNIQUE, n TEXT NOT NULL, c INTEGER CHECK (c > 0), p INTEGER REFERENCES parent (id));
             INSERT INTO parent VALUES (1);
             INSERT INTO t VALUES (1, 'a', 'x', 1, 1);",
        )
        .unwrap();
    drop(setup);
    let sid = env.state.open_session_with(&id, None, true).await.expect("edit session");
    let table = TableRef { database: "main".into(), schema: None, name: "t".into() };
    let cases = [
        ("unique", vec![set("id", "2"), set("u", "a"), set("n", "y")], 2067),
        ("primary key", vec![set("id", "1"), set("n", "y")], 1555),
        ("foreign key", vec![set("id", "3"), set("n", "y"), set("p", "9")], 787),
        ("not null", vec![set("id", "4"), set_null("n")], 1299),
        ("check", vec![set("id", "5"), set("n", "y"), set("c", "0")], 275),
    ];
    for (what, set, code) in cases {
        let e = save_in(&env.state, &sid, &table, &[Change::Insert { set }], false, None).await.expect_err(what);
        let data = e.data.as_deref().unwrap_or_else(|| panic!("{what}: no data: {e:?}"));
        assert_eq!(data.get("sqliteExtended").and_then(|c| c.as_i64()), Some(code), "{what}: {e:?}");
        assert!(data.get("change").is_some() && data.get("statement").is_some(), "{what}: the failed change is still named: {e:?}");
    }
    env.state.close_session(&sid).await.unwrap();
}

// ---------------------------------------------------------------------------------------
// PostgreSQL
// ---------------------------------------------------------------------------------------

#[tokio::test]
async fn postgres_table_editing() {
    let Some((cfg, pw)) = pg_from_env() else {
        eprintln!("TEST_PG_URL not set; skipping");
        return;
    };
    let database = cfg.database.clone().unwrap_or_default();
    let env = env();
    let id = env.state.store.upsert(cfg).await.unwrap().id;
    if let Some(pw) = pw {
        env.state.remember_password(&id, pw).await;
    }
    let s = suffix();
    let main = format!("edit_test_{s} Main");
    let names = [
        main.clone(),
        format!("edit_test_{s}_items"),
        format!("edit_test_{s}_nokey"),
        format!("edit_test_{s}_uq"),
    ];
    let view = format!("edit_test_{s}_v");
    let enum_type = format!("edit_test_{s}_mood");
    let table = |name: &str| TableRef {
        database: database.clone(),
        schema: Some("public".into()),
        name: name.into(),
    };
    let admin = env.state.open_session(&id, None).await.unwrap();
    let run = |sql: String| {
        let state = &env.state;
        let admin = admin.clone();
        async move {
            execute_in(state, &admin, sql.clone(), None, false, None)
                .await
                .unwrap_or_else(|e| panic!("{sql}: {e}"));
        }
    };

    let body = async {
        let q = |n: &str| format!("\"{n}\"");
        run(main_ddl(DbKind::Postgres, &format!("public.{}", q(&main)))).await;
        run(format!("CREATE TABLE {} (order_id int, product_id int, qty int, PRIMARY KEY (order_id, product_id))", q(&names[1]))).await;
        run(format!("CREATE TABLE {} (a int, b text)", q(&names[2]))).await;
        run(format!(
            "CREATE TYPE {} AS ENUM ('sad', 'ok', 'happy')",
            q(&enum_type)
        ))
        .await;
        run(format!(
            "CREATE TABLE {} (code text NOT NULL UNIQUE, maybe text UNIQUE, mood {}, at timestamptz, tags text[])",
            q(&names[3]),
            q(&enum_type)
        ))
        .await;
        run(format!("CREATE VIEW {} AS SELECT 1 AS one", q(&view))).await;

        let c = Ctx::new(&env, &id, DbKind::Postgres, table(&main)).await;
        main_scenario(&c).await;
        c.close().await;
        let c = Ctx::new(&env, &id, DbKind::Postgres, table(&names[1])).await;
        composite_scenario(&c).await;
        c.close().await;

        // No primary key, no usable unique index: read only, with the way out.
        let c = Ctx::new(&env, &id, DbKind::Postgres, table(&names[2])).await;
        let meta = c.meta().await;
        let ro = meta.read_only.expect("read only");
        assert_eq!(ro.code, "no_key");
        assert!(ro.hint.unwrap().contains("ADD PRIMARY KEY"));
        let e = c
            .save(
                vec![Change::Insert {
                    set: vec![set("a", "1")],
                }],
                false,
            )
            .await
            .unwrap_err();
        assert!(e.message.contains("主键"), "{}", e.message);
        c.close().await;

        // A unique NOT NULL column identifies rows; enum, timestamptz, arrays.
        let c = Ctx::new(&env, &id, DbKind::Postgres, table(&names[3])).await;
        let meta = c.meta().await;
        let key = meta.key.clone().unwrap();
        assert_eq!(
            (key.kind, key.columns),
            (KeyKind::Unique, vec!["code".to_string()])
        );
        let mood = &meta.columns[idx(&meta, "mood")];
        assert_eq!(mood.editor, EditorKind::Enum);
        assert_eq!(mood.values.as_deref().unwrap(), ["sad", "ok", "happy"]);
        assert_eq!(
            meta.columns[idx(&meta, "at")].editor,
            EditorKind::DateTimeTz
        );
        let out = c
            .saved(vec![Change::Insert {
                set: vec![
                    set("code", "A-1"),
                    set("mood", "ok"),
                    set("at", "2024-05-06 07:08:09.123456+00"),
                    set("tags", "{a,\"b c\"}"),
                ],
            }])
            .await;
        let row = &out.rows[0].row;
        assert_eq!(row[idx(&meta, "mood")], text("ok"));
        assert_eq!(row[idx(&meta, "tags")], text("{a,\"b c\"}"));
        let at = cell_text(&row[idx(&meta, "at")]);
        assert!(at.starts_with("2024-05-06"), "{at}");
        c.saved(vec![Change::Update {
            key: vec![cv("code", text("A-1"))],
            old: vec![
                cv("mood", text("ok")),
                cv("at", text(&at)),
                cv("tags", text("{a,\"b c\"}")),
            ],
            set: vec![set("mood", "happy"), set("tags", "{}")],
        }])
        .await;
        let e = c
            .save(
                vec![Change::Update {
                    key: vec![cv("code", text("A-1"))],
                    old: vec![],
                    set: vec![set("mood", "furious")],
                }],
                false,
            )
            .await
            .unwrap_err();
        assert_eq!(e.code.as_deref(), Some("22P02"), "{e}");
        assert_eq!(data(&e, "change"), 0);
        c.close().await;

        let c = Ctx::new(&env, &id, DbKind::Postgres, table(&view)).await;
        assert_eq!(c.meta().await.read_only.unwrap().code, "view");
        c.close().await;
    };
    let cleanup = async {
        let _ = execute_in(&env.state, &admin, "ROLLBACK".into(), None, false, None).await;
        let _ = execute_in(
            &env.state,
            &admin,
            format!("DROP VIEW IF EXISTS \"{view}\""),
            None,
            false,
            None,
        )
        .await;
        for n in &names {
            let _ = execute_in(
                &env.state,
                &admin,
                format!("DROP TABLE IF EXISTS \"{n}\""),
                None,
                false,
                None,
            )
            .await;
        }
        let _ = execute_in(
            &env.state,
            &admin,
            format!("DROP TYPE IF EXISTS \"{enum_type}\""),
            None,
            false,
            None,
        )
        .await;
        let left = execute_in(
            &env.state,
            &admin,
            format!("SELECT count(*) FROM pg_class WHERE relname LIKE 'edit_test_{s}%'"),
            None,
            false,
            None,
        )
        .await
        .unwrap();
        assert_eq!(
            left.results[0].rows[0][0],
            text("0"),
            "test tables left behind"
        );
    };
    with_cleanup(body, cleanup).await;
}

// ---------------------------------------------------------------------------------------
// MySQL
// ---------------------------------------------------------------------------------------

#[tokio::test]
async fn mysql_table_editing() {
    let Some((cfg, pw)) = mysql_from_env() else {
        eprintln!("TEST_MYSQL_URL not set; skipping");
        return;
    };
    let database = cfg.database.clone().unwrap_or_default();
    let env = env();
    let id = env.state.store.upsert(cfg).await.unwrap().id;
    if let Some(pw) = pw {
        env.state.remember_password(&id, pw).await;
    }
    let s = suffix();
    let main = format!("edit_test_{s} Main");
    let names = [
        main.clone(),
        format!("edit_test_{s}_items"),
        format!("edit_test_{s}_nokey"),
        format!("edit_test_{s}_types"),
    ];
    let view = format!("edit_test_{s}_v");
    let table = |name: &str| TableRef {
        database: database.clone(),
        schema: None,
        name: name.into(),
    };
    let admin = env.state.open_session(&id, None).await.unwrap();
    let run = |sql: String| {
        let state = &env.state;
        let admin = admin.clone();
        async move {
            execute_in(state, &admin, sql.clone(), None, false, None)
                .await
                .unwrap_or_else(|e| panic!("{sql}: {e}"));
        }
    };

    let body = async {
        let q = |n: &str| format!("`{n}`");
        run(main_ddl(DbKind::Mysql, &q(&main))).await;
        run(format!("CREATE TABLE {} (order_id INT, product_id INT, qty INT, PRIMARY KEY (order_id, product_id))", q(&names[1]))).await;
        run(format!(
            "CREATE TABLE {} (a INT, b TEXT, UNIQUE KEY u_a (a))",
            q(&names[2])
        ))
        .await;
        run(format!(
            "CREATE TABLE {} (code VARCHAR(20) NOT NULL, size ENUM('small','it''s big'), perms SET('read','write','admin'), \
             flags BIT(8), u BIGINT UNSIGNED, f FLOAT, dt DATETIME(3), tm TIME(2), yr YEAR, z INT(5) ZEROFILL, \
             UNIQUE KEY u_code (code))",
            q(&names[3])
        ))
        .await;
        run(format!("CREATE VIEW {} AS SELECT 1 AS one", q(&view))).await;

        let c = Ctx::new(&env, &id, DbKind::Mysql, table(&main)).await;
        main_scenario(&c).await;
        c.close().await;
        let c = Ctx::new(&env, &id, DbKind::Mysql, table(&names[1])).await;
        composite_scenario(&c).await;
        c.close().await;

        // A unique index on a nullable column does not identify rows.
        let c = Ctx::new(&env, &id, DbKind::Mysql, table(&names[2])).await;
        let ro = c.meta().await.read_only.expect("read only");
        assert_eq!(ro.code, "no_key");
        assert!(ro.hint.unwrap().contains("ADD PRIMARY KEY"));
        c.close().await;

        // ENUM / SET / BIT / unsigned / FLOAT / fractional seconds / YEAR / ZEROFILL.
        let c = Ctx::new(&env, &id, DbKind::Mysql, table(&names[3])).await;
        let meta = c.meta().await;
        assert_eq!(meta.key.clone().unwrap().kind, KeyKind::Unique);
        let e = |n: &str| meta.columns[idx(&meta, n)].clone();
        assert_eq!(e("size").editor, EditorKind::Enum);
        assert_eq!(e("size").values.unwrap(), ["small", "it's big"]);
        assert_eq!(e("perms").editor, EditorKind::Set);
        assert_eq!(e("flags").editor, EditorKind::Bit);
        let out = c
            .saved(vec![Change::Insert {
                set: vec![
                    set("code", "K1"),
                    set("size", "it's big"),
                    set("perms", "read,admin"),
                    set("flags", "00000101"),
                    set("u", "18446744073709551615"),
                    set("f", "3.14"),
                    set("dt", "2024-05-06 07:08:09.123"),
                    set("tm", "-838:59:59.00"),
                    set("yr", "2024"),
                    set("z", "42"),
                ],
            }])
            .await;
        let row = out.rows[0].row.clone();
        let page = c.page("", "code", None).await;
        assert_eq!(page.rows[0], row, "read back like a page");
        let v = |n: &str| row[idx(&meta, n)].clone();
        assert_eq!(v("size"), text("it's big"));
        assert_eq!(v("perms"), text("read,admin"));
        assert_eq!(v("flags"), text("00000101"));
        assert_eq!(v("u"), text("18446744073709551615"));
        assert_eq!(v("f"), text("3.14"));
        assert_eq!(v("dt"), text("2024-05-06 07:08:09.123"));
        assert_eq!(v("tm"), text("-838:59:59.00"));
        assert_eq!(v("z"), text("00042"));
        // Every column compared as the user saw it: the update finds the row.
        let old: Vec<CellValue> = meta
            .columns
            .iter()
            .zip(&row)
            .map(|(c, v)| cv(&c.name, v.clone()))
            .collect();
        let out = c
            .saved(vec![Change::Update {
                key: vec![cv("code", text("K1"))],
                old,
                set: vec![
                    set("size", "small"),
                    set("perms", ""),
                    set("flags", "11111111"),
                    set("u", "0"),
                    set("f", "2.5"),
                    set("dt", "2024-05-06 07:08:09.124"),
                    set("tm", "01:02:03.45"),
                    set("yr", "1999"),
                    set("z", "7"),
                ],
            }])
            .await;
        let row = &out.rows[0].row;
        assert_eq!(row[idx(&meta, "flags")], text("11111111"));
        assert_eq!(row[idx(&meta, "perms")], text(""));
        assert_eq!(row[idx(&meta, "z")], text("00007"));
        let e = c
            .save(
                vec![Change::Update {
                    key: vec![cv("code", text("K1"))],
                    old: vec![],
                    set: vec![set("size", "huge")],
                }],
                false,
            )
            .await
            .unwrap_err();
        assert_eq!(data(&e, "change"), 0, "{e}");
        c.close().await;

        let c = Ctx::new(&env, &id, DbKind::Mysql, table(&view)).await;
        assert_eq!(c.meta().await.read_only.unwrap().code, "view");
        c.close().await;
    };
    let cleanup = async {
        let _ = execute_in(
            &env.state,
            &admin,
            format!("DROP VIEW IF EXISTS `{view}`"),
            None,
            false,
            None,
        )
        .await;
        for n in &names {
            let _ = execute_in(
                &env.state,
                &admin,
                format!("DROP TABLE IF EXISTS `{n}`"),
                None,
                false,
                None,
            )
            .await;
        }
        let left = execute_in(
            &env.state,
            &admin,
            format!(
                "SELECT COUNT(*) FROM information_schema.TABLES WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME LIKE 'edit\\_test\\_{s}%'"
            ),
            None,
            false,
            None,
        )
        .await
        .unwrap();
        assert_eq!(
            left.results[0].rows[0][0],
            text("0"),
            "test tables left behind"
        );
    };
    with_cleanup(body, cleanup).await;
}
