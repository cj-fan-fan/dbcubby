//! Editing query results, through the code the UI calls (`commands::result_edit::*_in`):
//! which columns can be edited (single table, aliases, expressions, aggregates, views,
//! missing keys, JOINs, self-joins, UNION, SQLite rowid), saving inserts / updates /
//! deletes of one table and updates of both tables of a JOIN in one transaction, a row
//! changed by another session meanwhile (the whole batch rolls back), manual commit
//! (commit and rollback), BIGINT max, high-precision DECIMAL, Chinese and emoji.
//!
//! SQLite always runs, on a copy of `examples/sample.sqlite`. PostgreSQL runs with
//! `TEST_PG_URL`, MySQL with `TEST_MYSQL_URL` (see docs/development.md). Tables are named
//! `result_test_<random>_…` and dropped at the end, also when an assertion fails.

use std::panic::AssertUnwindSafe;
use std::path::PathBuf;
use std::sync::Arc;

use futures_util::FutureExt;

use db_client_lib::commands::edit::{GroupsOutcome, SaveGroup};
use db_client_lib::commands::query::{execute_in, tx_end_in};
use db_client_lib::commands::result_edit::{
    edit_info_in, result_preview_in, result_save_in, ResultColumnIn,
};
use db_client_lib::drivers::{DbKind, TableRef, TxStatus};
use db_client_lib::edit::{CellValue, Change, EditValue, SetValue};
use db_client_lib::error::DbError;
use db_client_lib::result_edit::ResultEditInfo;
use db_client_lib::ssh::known_hosts::KnownHosts;
use db_client_lib::ssh::SshEnv;
use db_client_lib::state::AppState;
use db_client_lib::store::config::{ConfigStore, ConnectionConfig, Environment, SslMode};
use db_client_lib::store::favorites::Favorites;
use db_client_lib::store::history::History;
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
    let dir = std::env::temp_dir().join(format!("dbclient-result-edit-{}", uuid::Uuid::new_v4()));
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
        name: format!("{kind:?} result edit test"),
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
// Helpers
// ---------------------------------------------------------------------------------------

const BIG_MAX: &str = "9223372036854775807";
const AMOUNT: &str = "12345678901234567890.0123456789";
const WORDS: &str = "中文 😀 emoji";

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

fn data(e: &DbError, field: &str) -> serde_json::Value {
    e.data
        .as_ref()
        .map(|d| d[field].clone())
        .unwrap_or_default()
}

/// The tables of one database: `p` (parent, key `id`), `c` (child, key `id`, `p_id`),
/// `nk` (no key), view `v` over `p`.
struct Names {
    p: TableRef,
    c: TableRef,
    nk: TableRef,
    v: TableRef,
}

/// A query tab (`sid`) and another tab (`other`) on one connection.
struct Lab<'a> {
    env: &'a Env,
    kind: DbKind,
    sid: String,
    other: String,
    n: Names,
}

impl Lab<'_> {
    /// `{p}` `{c}` `{nk}` `{v}` in `sql` become the quoted table names.
    fn sql(&self, sql: &str) -> String {
        let q = |t: &TableRef| db_client_lib::edit::qualified(self.kind, t);
        sql.replace("{p}", &q(&self.n.p))
            .replace("{c}", &q(&self.n.c))
            .replace("{nk}", &q(&self.n.nk))
            .replace("{v}", &q(&self.n.v))
    }

    /// Runs a query in the query tab, then asks what of its result can be edited.
    async fn query(&self, sql: &str) -> (QueryResult, ResultEditInfo) {
        let sql = self.sql(sql);
        let mut out = execute_in(&self.env.state, &self.sid, sql.clone(), None, false, None)
            .await
            .unwrap_or_else(|e| panic!("{sql}: {e}"));
        let result = out.results.remove(0);
        let columns = result
            .columns
            .iter()
            .map(|c| ResultColumnIn {
                name: c.name.clone(),
                origin: c.origin.clone(),
            })
            .collect();
        let info = edit_info_in(&self.env.state, &self.sid, Some(&sql), columns)
            .await
            .unwrap_or_else(|e| panic!("edit info {sql}: {e}"));
        (result, info)
    }

    async fn other(&self, sql: &str) -> QueryResult {
        let sql = self.sql(sql);
        let mut out = execute_in(&self.env.state, &self.other, sql.clone(), None, false, None)
            .await
            .unwrap_or_else(|e| panic!("{sql}: {e}"));
        out.results.remove(0)
    }

    /// One value as the other tab sees it.
    async fn value(&self, sql: &str) -> Cell {
        self.other(sql)
            .await
            .rows
            .first()
            .map(|r| r[0].clone())
            .unwrap_or(Cell::Null)
    }

    async fn save(&self, groups: Vec<SaveGroup>, manual: bool) -> Result<GroupsOutcome, DbError> {
        result_save_in(&self.env.state, &self.sid, &groups, manual, None).await
    }

    async fn saved(&self, groups: Vec<SaveGroup>, manual: bool) -> GroupsOutcome {
        self.save(groups, manual)
            .await
            .unwrap_or_else(|e| panic!("save: {e} {:?} {:?}", e.hint, e.data))
    }
}

fn editable(info: &ResultEditInfo) -> Vec<bool> {
    info.columns.iter().map(|c| c.read_only.is_none()).collect()
}

fn reasons(info: &ResultEditInfo) -> String {
    info.read_only.clone().unwrap_or_default()
}

/// A group of changes to one source of a result, keyed as the analysis says.
fn group(info: &ResultEditInfo, source: usize, changes: Vec<Change>) -> SaveGroup {
    let s = &info.sources[source];
    SaveGroup {
        table: s.table.clone(),
        key: Some(
            s.meta
                .as_ref()
                .unwrap()
                .key
                .as_ref()
                .unwrap()
                .columns
                .clone(),
        ),
        changes,
    }
}

/// The source columns (table column name, result index) of `source`.
fn source_columns(info: &ResultEditInfo, source: usize) -> Vec<(String, usize)> {
    info.columns
        .iter()
        .enumerate()
        .filter(|(_, c)| c.source == Some(source))
        .filter_map(|(i, c)| Some((c.column.clone()?, i)))
        .collect()
}

/// An update of one result row as the UI builds it: key from the row, `old` = every
/// loaded column of that table.
fn update(info: &ResultEditInfo, source: usize, row: &[Cell], set: Vec<SetValue>) -> Change {
    let s = &info.sources[source];
    let key_names = &s.meta.as_ref().unwrap().key.as_ref().unwrap().columns;
    let key = key_names
        .iter()
        .zip(&s.key)
        .map(|(n, &i)| cv(n, row[i].clone()))
        .collect();
    let old = source_columns(info, source)
        .into_iter()
        .filter(|(n, _)| !key_names.contains(n))
        .map(|(n, i)| cv(&n, row[i].clone()))
        .collect();
    Change::Update { key, old, set }
}

fn delete(info: &ResultEditInfo, source: usize, row: &[Cell]) -> Change {
    let s = &info.sources[source];
    let key_names = &s.meta.as_ref().unwrap().key.as_ref().unwrap().columns;
    Change::Delete {
        key: key_names
            .iter()
            .zip(&s.key)
            .map(|(n, &i)| cv(n, row[i].clone()))
            .collect(),
    }
}

fn row_by(result: &QueryResult, col: usize, value: &str) -> Vec<Cell> {
    result
        .rows
        .iter()
        .find(|r| r[col] == text(value))
        .unwrap_or_else(|| panic!("no row with {value}"))
        .clone()
}

// ---------------------------------------------------------------------------------------
// The scenario every database runs
// ---------------------------------------------------------------------------------------

fn ddl(kind: DbKind, n: &Names, q: &dyn Fn(&TableRef) -> String) -> Vec<String> {
    let (big, dec, txt) = match kind {
        DbKind::Postgres => ("bigint", "numeric(40,10)", "text"),
        DbKind::Mysql => ("BIGINT", "DECIMAL(40,10)", "VARCHAR(200)"),
        _ => ("INTEGER", "TEXT", "TEXT"),
    };
    let charset = if kind == DbKind::Mysql {
        " CHARACTER SET utf8mb4"
    } else {
        ""
    };
    let id = if kind == DbKind::Sqlite {
        "INTEGER PRIMARY KEY"
    } else {
        "int PRIMARY KEY"
    };
    vec![
        format!("CREATE TABLE {} (id {id}, name {txt}, big {big}, amt {dec}, note {txt}){charset}", q(&n.p)),
        format!("CREATE TABLE {} (id {id}, p_id int, label {txt}){charset}", q(&n.c)),
        format!("CREATE TABLE {} (a int, b {txt}){charset}", q(&n.nk)),
        format!("CREATE VIEW {} AS SELECT id, name FROM {}", q(&n.v), q(&n.p)),
        format!("INSERT INTO {} (id, name, big, amt, note) VALUES (1, 'one', 1, 1.5, NULL), (2, 'two', 2, 2.5, 'n2'), (3, 'three', 3, 3.5, 'n3')", q(&n.p)),
        format!("INSERT INTO {} (id, p_id, label) VALUES (10, 1, 'c10'), (11, 1, 'c11'), (20, 2, 'c20')", q(&n.c)),
        format!("INSERT INTO {} (a, b) VALUES (1, 'x'), (2, 'y')", q(&n.nk)),
    ]
}

async fn editability(l: &Lab<'_>) {
    let kind = l.kind;

    // ---- One table, an alias, an expression.
    let (_, info) = l
        .query("SELECT id, name AS n, UPPER(name) AS e, big FROM {p} ORDER BY id")
        .await;
    assert_eq!(editable(&info), vec![true, true, false, true], "{info:?}");
    assert!(info.rows && info.read_only.is_none());
    assert_eq!(info.columns[1].column.as_deref(), Some("name"));
    assert!(info.columns[2]
        .read_only
        .as_deref()
        .unwrap()
        .contains("表达式"));

    // ---- A statement run with parameters is planned without their values.
    if kind == DbKind::Postgres {
        let (result, _) = l.query("SELECT id, name FROM {p} WHERE id > 0").await;
        let columns = result
            .columns
            .iter()
            .map(|c| ResultColumnIn {
                name: c.name.clone(),
                origin: c.origin.clone(),
            })
            .collect();
        let sql = l.sql("SELECT id, name FROM {p} WHERE id > $1");
        let info = edit_info_in(&l.env.state, &l.sid, Some(&sql), columns)
            .await
            .unwrap();
        assert_eq!(editable(&info), vec![true, true], "{info:?}");
    }

    // ---- Aggregate.
    let (_, info) = l.query("SELECT count(*) FROM {p}").await;
    assert!(reasons(&info).contains("聚合"), "{info:?}");
    assert!(!info.rows);

    // ---- Key missing: the hint names it.
    let (_, info) = l.query("SELECT name, note FROM {p}").await;
    assert_eq!(editable(&info), vec![false, false]);
    assert!(reasons(&info).contains("缺少主键 id"), "{info:?}");
    assert!(info.sources[0]
        .read_only
        .as_ref()
        .unwrap()
        .hint
        .as_deref()
        .unwrap()
        .contains("id"));

    // ---- A view.
    let (_, info) = l.query("SELECT id, name FROM {v}").await;
    assert_eq!(editable(&info), vec![false, false], "{info:?}");
    assert!(reasons(&info).contains("视图"), "{info:?}");

    // ---- JOIN, both keys: both tables editable, no rows added or deleted.
    let (_, info) = l
        .query("SELECT p.id, p.name, c.id AS cid, c.label FROM {p} p JOIN {c} c ON c.p_id = p.id")
        .await;
    assert_eq!(editable(&info), vec![true; 4], "{info:?}");
    assert_eq!(info.sources.len(), 2);
    assert!(!info.rows);

    // ---- JOIN, one key: the other table is read-only and says why.
    let (_, info) = l
        .query("SELECT p.id, p.name, c.label FROM {p} p JOIN {c} c ON c.p_id = p.id")
        .await;
    assert_eq!(editable(&info), vec![true, true, false], "{info:?}");
    let child = info.columns[2].source.unwrap();
    assert!(info.sources[child]
        .read_only
        .as_ref()
        .unwrap()
        .short
        .contains("id"));

    // ---- Self-join: PostgreSQL and SQLite cannot tell the uses apart, so neither is
    // editable; MySQL tells them apart by alias, each with its own key.
    let (_, info) = l.query("SELECT a.id, a.name, b.id AS bid, b.name AS bname FROM {p} a JOIN {p} b ON b.id = a.id").await;
    if kind == DbKind::Mysql {
        assert_eq!(info.sources.len(), 2, "{info:?}");
        assert_ne!(info.columns[1].source, info.columns[3].source);
    } else {
        assert_eq!(editable(&info), vec![false; 4], "{info:?}");
    }

    // ---- UNION.
    let (_, info) = l
        .query("SELECT id, name FROM {p} WHERE id = 1 UNION SELECT id, name FROM {p} WHERE id = 2")
        .await;
    assert_eq!(editable(&info), vec![false, false], "{info:?}");

    // ---- No key at all.
    let (_, info) = l.query("SELECT a, b FROM {nk}").await;
    assert_eq!(editable(&info), vec![false, false], "{info:?}");
    if kind == DbKind::Sqlite {
        assert!(reasons(&info).contains("rowid"), "{info:?}");
        // Selected rowid counts.
        let (_, info) = l.query("SELECT rowid, a, b FROM {nk}").await;
        assert_eq!(editable(&info), vec![false, true, true], "{info:?}");
        assert!(info.rows);
    } else {
        assert!(reasons(&info).contains("没有主键"), "{info:?}");
    }
}

async fn saving(l: &Lab<'_>) {
    let state = &l.env.state;

    // ---- Insert, update through an alias, delete, in one save.
    let (r, info) = l
        .query("SELECT id, name AS n, big, amt, note FROM {p} ORDER BY id")
        .await;
    let one = row_by(&r, 0, "1");
    let three = row_by(&r, 0, "3");
    let changes = vec![
        update(&info, 0, &one, vec![set("name", "uno")]),
        Change::Insert {
            set: vec![
                set("id", "4"),
                set("name", WORDS),
                set("big", BIG_MAX),
                set("amt", AMOUNT),
            ],
        },
        delete(&info, 0, &three),
    ];
    let preview = result_preview_in(state, &l.sid, &[group(&info, 0, changes.clone())])
        .await
        .unwrap();
    assert_eq!(preview.len(), 3);
    assert!(
        preview
            .iter()
            .any(|p| p.sql.starts_with("UPDATE") && p.sql.contains("'uno'")),
        "{preview:?}"
    );
    let out = l.saved(vec![group(&info, 0, changes)], false).await;
    assert!(out.committed && out.statements == 3, "{out:?}");
    assert_eq!(out.rows[0].len(), 2, "update and insert read back");
    assert_eq!(
        l.value("SELECT name FROM {p} WHERE id = 1").await,
        text("uno")
    );
    assert_eq!(
        l.value("SELECT count(*) FROM {p} WHERE id = 3").await,
        text("0")
    );
    // Round trips.
    let back = l.other("SELECT name, big, amt FROM {p} WHERE id = 4").await;
    assert_eq!(back.rows[0], vec![text(WORDS), text(BIG_MAX), text(AMOUNT)]);

    // ---- Both tables of a JOIN in one save.
    let (r, info) = l.query("SELECT p.id, p.name, c.id AS cid, c.label FROM {p} p JOIN {c} c ON c.p_id = p.id ORDER BY c.id").await;
    let row = row_by(&r, 2, "20");
    let (ps, cs) = (
        info.columns[1].source.unwrap(),
        info.columns[3].source.unwrap(),
    );
    let out = l
        .saved(
            vec![
                group(
                    &info,
                    ps,
                    vec![update(&info, ps, &row, vec![set("name", "dos")])],
                ),
                group(
                    &info,
                    cs,
                    vec![update(&info, cs, &row, vec![set("label", "标签 ✓")])],
                ),
            ],
            false,
        )
        .await;
    assert_eq!(out.statements, 2);
    assert_eq!((out.rows[0].len(), out.rows[1].len()), (1, 1));
    assert_eq!(
        l.value("SELECT name FROM {p} WHERE id = 2").await,
        text("dos")
    );
    assert_eq!(
        l.value("SELECT label FROM {c} WHERE id = 20").await,
        text("标签 ✓")
    );

    // ---- Another tab changed a row first: the whole batch rolls back, the error names it.
    let (r, info) = l.query("SELECT id, name, note FROM {p} ORDER BY id").await;
    let (one, two) = (row_by(&r, 0, "1"), row_by(&r, 0, "2"));
    l.other("UPDATE {p} SET note = 'changed' WHERE id = 2")
        .await;
    let err = l
        .save(
            vec![group(
                &info,
                0,
                vec![
                    update(&info, 0, &one, vec![set("name", "first")]),
                    update(&info, 0, &two, vec![set("name", "second")]),
                ],
            )],
            false,
        )
        .await
        .expect_err("stale row");
    assert_eq!(data(&err, "change"), serde_json::json!(1), "{err:?}");
    assert_eq!(data(&err, "group"), serde_json::json!(0));
    assert_eq!(err.code.as_deref(), Some("EDIT_CONFLICT"));
    assert_eq!(
        l.value("SELECT name FROM {p} WHERE id = 1").await,
        text("uno"),
        "first update rolled back"
    );

    // ---- Manual commit: save then commit.
    let (r, info) = l.query("SELECT id, name, note FROM {p} ORDER BY id").await;
    let one = row_by(&r, 0, "1");
    let out = l
        .saved(
            vec![group(
                &info,
                0,
                vec![update(&info, 0, &one, vec![set("note", "kept")])],
            )],
            true,
        )
        .await;
    assert!(!out.committed);
    assert_eq!(out.tx.status, TxStatus::Active, "事务中");
    assert_eq!(
        l.value("SELECT note FROM {p} WHERE id = 1").await,
        Cell::Null,
        "not visible before commit"
    );
    tx_end_in(state, &l.sid, true, None).await.unwrap();
    assert_eq!(
        l.value("SELECT note FROM {p} WHERE id = 1").await,
        text("kept")
    );

    // ---- Manual commit: save then roll back.
    let (r, info) = l.query("SELECT id, name, note FROM {p} ORDER BY id").await;
    let one = row_by(&r, 0, "1");
    let out = l
        .saved(
            vec![group(
                &info,
                0,
                vec![update(&info, 0, &one, vec![set("note", "gone")])],
            )],
            true,
        )
        .await;
    assert_eq!(out.tx.status, TxStatus::Active);
    tx_end_in(state, &l.sid, false, None).await.unwrap();
    assert_eq!(
        l.value("SELECT note FROM {p} WHERE id = 1").await,
        text("kept")
    );

    // ---- The key a result was analysed with must still be the table's key.
    let mut g = group(
        &info,
        0,
        vec![update(&info, 0, &one, vec![set("note", "x")])],
    );
    g.key = Some(vec!["name".into()]);
    let err = l.save(vec![g], false).await.expect_err("key changed");
    assert!(err.message.contains("结构"), "{err}");
}

// ---------------------------------------------------------------------------------------
// SQLite
// ---------------------------------------------------------------------------------------

#[tokio::test]
async fn sqlite_result_editing() {
    let env = env();
    let db = env.dir.join("sample.sqlite");
    let sample = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../examples/sample.sqlite");
    let original = std::fs::read(&sample).unwrap();
    std::fs::copy(&sample, &db).unwrap();
    let mut cfg = config(DbKind::Sqlite);
    cfg.file_path = Some(db.display().to_string());
    let id = env.state.store.upsert(cfg).await.unwrap().id;
    let t = |name: &str| TableRef {
        database: "main".into(),
        schema: None,
        name: name.into(),
    };
    let n = Names {
        p: t("re_p"),
        c: t("re_c"),
        nk: t("re_nk"),
        v: t("re_v"),
    };
    let setup = rusqlite::Connection::open(&db).unwrap();
    for sql in ddl(DbKind::Sqlite, &n, &|t| {
        db_client_lib::edit::qualified(DbKind::Sqlite, t)
    }) {
        setup.execute_batch(&sql).unwrap();
    }
    drop(setup);

    let sid = env.state.open_session(&id, None).await.unwrap();
    let other = env.state.open_session(&id, None).await.unwrap();
    let l = Lab {
        env: &env,
        kind: DbKind::Sqlite,
        sid,
        other,
        n,
    };
    editability(&l).await;
    saving(&l).await;

    // rowid: editable only when selected, and the key of the save.
    let (r, info) = l.query("SELECT rowid, a, b FROM {nk} ORDER BY a").await;
    let first = r.rows[0].clone();
    let out = l
        .saved(
            vec![group(
                &info,
                0,
                vec![update(&info, 0, &first, vec![set("b", "改")])],
            )],
            false,
        )
        .await;
    assert_eq!(out.statements, 1);
    assert_eq!(l.value("SELECT b FROM {nk} WHERE a = 1").await, text("改"));

    assert!(
        std::fs::read(&sample).unwrap() == original,
        "examples/sample.sqlite was changed"
    );
}

// ---------------------------------------------------------------------------------------
// PostgreSQL and MySQL
// ---------------------------------------------------------------------------------------

async fn server_scenario(kind: DbKind, cfg: ConnectionConfig, pw: Option<String>) {
    let database = cfg.database.clone().unwrap_or_default();
    let env = env();
    let id = env.state.store.upsert(cfg).await.unwrap().id;
    if let Some(pw) = pw {
        env.state.remember_password(&id, pw).await;
    }
    let s = suffix();
    let schema = (kind == DbKind::Postgres).then(|| "public".to_string());
    let t = |name: &str| TableRef {
        database: database.clone(),
        schema: schema.clone(),
        name: format!("result_test_{s}_{name}"),
    };
    let n = Names {
        p: t("p"),
        c: t("c"),
        nk: t("nk"),
        v: t("v"),
    };
    let q = |t: &TableRef| db_client_lib::edit::qualified(kind, t);
    let drops = vec![
        format!("DROP VIEW IF EXISTS {}", q(&n.v)),
        format!("DROP TABLE IF EXISTS {}", q(&n.c)),
        format!("DROP TABLE IF EXISTS {}", q(&n.p)),
        format!("DROP TABLE IF EXISTS {}", q(&n.nk)),
    ];
    let admin = env.state.open_session(&id, None).await.unwrap();
    for sql in ddl(kind, &n, &q) {
        execute_in(&env.state, &admin, sql.clone(), None, false, None)
            .await
            .unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
    let sid = env.state.open_session(&id, None).await.unwrap();
    let other = env.state.open_session(&id, None).await.unwrap();
    let l = Lab {
        env: &env,
        kind,
        sid,
        other,
        n,
    };
    with_cleanup(
        async {
            editability(&l).await;
            saving(&l).await;
        },
        async {
            // A failed manual-commit test may leave the tab's transaction open.
            let _ = tx_end_in(&env.state, &l.sid, false, None).await;
            for sql in &drops {
                let _ = execute_in(&env.state, &admin, sql.clone(), None, false, None).await;
            }
            let left = execute_in(
                &env.state,
                &admin,
                format!("SELECT count(*) FROM information_schema.tables WHERE table_name LIKE 'result_test_{s}%'"),
                None,
                false,
                None,
            )
            .await
            .unwrap();
            assert_eq!(left.results[0].rows[0][0], text("0"), "test tables left behind");
        },
    )
    .await;
}

#[tokio::test]
async fn postgres_result_editing() {
    let Some((cfg, pw)) = pg_from_env() else {
        eprintln!("TEST_PG_URL not set; skipping");
        return;
    };
    server_scenario(DbKind::Postgres, cfg, pw).await;
}

#[tokio::test]
async fn mysql_result_editing() {
    let Some((cfg, pw)) = mysql_from_env() else {
        eprintln!("TEST_MYSQL_URL not set; skipping");
        return;
    };
    server_scenario(DbKind::Mysql, cfg, pw).await;
}
