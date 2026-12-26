//! Import, export, dumps and SQL files, through the same functions the commands run
//! (`transfer::{export, import, dump, sqlfile, mongo}`).
//!
//! - every export format read back by the import (CSV with BOM and CRLF, TSV, Excel, JSON,
//!   JSON Lines, SQL INSERT through the SQL-file runner) gives the same rows: Chinese, emoji,
//!   quotes / line breaks / tabs, the text `NULL`, NULL, BIGINT limits, 30-digit DECIMAL,
//!   JSON, microsecond timestamps, booleans;
//! - a dump loaded into a new database (or schema) gives the same data, and dumping that
//!   again gives the same file;
//! - upsert, truncate, skip (with the error file), roll back everything, cancel (table
//!   unchanged, partial export file deleted), a new table from the inferred types, a GBK CSV;
//! - SQL files: skip / abort on an error, DELIMITER;
//! - MongoDB: relaxed / canonical Extended JSON, JSON Lines and CSV round trips, upsert,
//!   skip, roll back, `$out` refused.
//!
//! SQLite always runs, on copies in a temporary directory. The others run with
//! `TEST_PG_URL`, `TEST_MYSQL_URL` (`TEST_MYSQL_ROOT_URL` adds a whole-database dump into a
//! new database) and `TEST_MONGO_URL` (see docs/development.md). Everything is named `xfer_test_<random>`
//! and dropped at the end, also when an assertion fails.
//!
//! The `perf_*` tests are ignored by default:
//! `cargo test --release --test transfer perf -- --ignored --nocapture`.
// Tests start their own tasks and threads, outside any agent call (no language scope to keep).
#![allow(clippy::disallowed_methods)]

use std::panic::AssertUnwindSafe;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures_util::FutureExt;
use mongodb::bson::{doc, Bson, Document};

use db_client_lib::drivers::mongodb::split_uri_password;
use db_client_lib::drivers::{AnyConnection, DbKind, RelationalConnection, SortSpec, TableRef};
use db_client_lib::error::DbResult;
use db_client_lib::ssh::known_hosts::KnownHosts;
use db_client_lib::ssh::SshEnv;
use db_client_lib::state::AppState;
use db_client_lib::store::config::{ConfigStore, ConnectionConfig, Environment, SslMode};
use db_client_lib::store::favorites::Favorites;
use db_client_lib::store::history::History;
use db_client_lib::store::secrets::Secrets;
use db_client_lib::store::settings::Settings;
use db_client_lib::transfer::csv::CsvOptions;
use db_client_lib::transfer::dump::{self, Content, DumpRequest};
use db_client_lib::transfer::export::{self, Format, Output, Source};
use db_client_lib::transfer::import::{
    self, ImportRequest, Mapping, Mode, NewColumn, NewTable, OnError,
};
use db_client_lib::transfer::infer::{self, DateFormat};
use db_client_lib::transfer::job::{is_cancel, Decision, Job, Quiet, Summary};
use db_client_lib::transfer::mongo::{
    self, Ejson, FieldKind, FieldMapping, MongoExport, MongoImport, MongoSource,
};
use db_client_lib::transfer::source::{self, FileFormat, FileSpec, Preview};
use db_client_lib::transfer::sqlfile::{self, SqlFileRequest};
use db_client_lib::transfer::sqlgen::SqlOptions;
use db_client_lib::value::Cell;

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
    let dir = std::env::temp_dir().join(format!("dbclient-xfer-{}", uuid::Uuid::new_v4()));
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
        name: format!("{kind:?} transfer test"),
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

fn mysql_from(var: &str) -> Option<(ConnectionConfig, Option<String>)> {
    let url = std::env::var(var).ok().filter(|u| !u.is_empty())?;
    let (base, query) = url.split_once('?').unwrap_or((&url, ""));
    let opts = mysql_async::Opts::from_url(base).expect(var);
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

fn mongo_from_env() -> Option<(ConnectionConfig, Option<String>)> {
    let url = std::env::var("TEST_MONGO_URL")
        .ok()
        .filter(|u| !u.is_empty())?;
    let (uri, password) = split_uri_password(&url);
    let mut cfg = config(DbKind::Mongodb);
    cfg.uri = Some(uri);
    Some((cfg, password))
}

async fn add_connection(env: &Env, cfg: ConnectionConfig, pw: Option<String>) -> String {
    let id = env.state.store.upsert(cfg).await.unwrap().id;
    if let Some(pw) = pw {
        env.state.remember_password(&id, pw).await;
    }
    id
}

fn suffix() -> String {
    uuid::Uuid::new_v4().simple().to_string()[..8].to_owned()
}

/// Runs `body`, then `cleanup` (also after a failed assertion), then re-raises the failure.
async fn guarded<F, C>(body: F, cleanup: C)
where
    F: std::future::Future<Output = ()>,
    C: std::future::Future<Output = ()>,
{
    let r = AssertUnwindSafe(body).catch_unwind().await;
    cleanup.await;
    if let Err(p) = r {
        std::panic::resume_unwind(p);
    }
}

// ---------------------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------------------

type Conn = Arc<dyn RelationalConnection>;

async fn open(env: &Env, id: &str, db: Option<&str>) -> Conn {
    match env.state.open_dedicated(id, db).await.expect("connect") {
        AnyConnection::Relational(c) => c,
        _ => panic!("not relational"),
    }
}

async fn exec(c: &Conn, sql: &str) {
    if let Err(e) = c.execute(sql, 1000).await {
        panic!("{sql}\n→ {e:?}");
    }
}

async fn try_exec(c: &Conn, sql: &str) {
    let _ = c.execute(sql, 1000).await;
}

async fn rows(c: &Conn, sql: &str) -> Vec<Vec<Cell>> {
    match c.execute(sql, 1_000_000).await {
        Ok(mut r) => r.pop().map(|r| r.rows).unwrap_or_default(),
        Err(e) => panic!("{sql}\n→ {e:?}"),
    }
}

async fn scalar(c: &Conn, sql: &str) -> String {
    match rows(c, sql).await.first().and_then(|r| r.first()) {
        Some(Cell::Text(s)) => s.clone(),
        other => panic!("{sql}: {other:?}"),
    }
}

fn q(k: DbKind, name: &str) -> String {
    match k {
        DbKind::Mysql => format!("`{}`", name.replace('`', "``")),
        _ => format!("\"{}\"", name.replace('"', "\"\"")),
    }
}

fn text(s: &str) -> Cell {
    Cell::Text(s.into())
}

fn quiet() -> Arc<Job> {
    Job::quiet()
}

fn answering(d: Decision) -> Arc<Job> {
    Job::new("test", Arc::new(Quiet(d)))
}

fn path_str(p: &Path) -> String {
    p.display().to_string()
}

/// Cancels `job` once it has reported `rows` rows (or after 20 s).
fn cancel_after(job: &Arc<Job>, rows: u64) -> tokio::task::JoinHandle<()> {
    let job = job.clone();
    tokio::spawn(async move {
        let start = Instant::now();
        while job.snapshot().rows < rows && start.elapsed() < Duration::from_secs(20) {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        job.cancel();
    })
}

fn file_spec(path: &Path) -> FileSpec {
    FileSpec {
        path: path_str(path),
        format: FileFormat::from_path(path).expect("format"),
        encoding: None,
        encoding_auto: false,
        encoding_seen: false,
        delimiter: None,
        quote: None,
        header: true,
        sheet: None,
    }
}

fn preview_of(path: &Path) -> Preview {
    source::preview(file_spec(path), DateFormat::Auto, true)
        .unwrap_or_else(|e| panic!("preview {}: {e:?}", path.display()))
}

/// An import of every column of the file into columns of the same names.
fn import_request(path: &Path, target: &TableRef, mode: Mode, on_error: OnError) -> ImportRequest {
    let p = preview_of(path);
    let names: Vec<String> = p.columns.iter().map(|c| c.name.clone()).collect();
    ImportRequest {
        file: p.spec,
        mapping: names
            .iter()
            .enumerate()
            .map(|(i, n)| Mapping {
                source: i,
                target: n.clone(),
            })
            .collect(),
        source_columns: names,
        target: target.clone(),
        create: None,
        null_text: None,
        date_format: DateFormat::Auto,
        mode,
        on_error,
        error_file: None,
    }
}

async fn import_file(
    c: &Conn,
    k: DbKind,
    path: &Path,
    target: &TableRef,
    mode: Mode,
    on_error: OnError,
) -> DbResult<Summary> {
    import::run(
        c.clone(),
        k,
        &import_request(path, target, mode, on_error),
        &quiet(),
    )
    .await
}

/// The sample data of `examples/`, as the servers of docker-compose.yml are filled. The MySQL
/// file names its databases (`USE dbclient`): only the part for that one, without the names.
async fn load_sample(c: &Conn, k: DbKind, dir: &Path) {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../examples");
    let mut file = root.join("postgres/01-sample.sql");
    if k == DbKind::Mysql {
        let all = std::fs::read_to_string(root.join("mysql/01-sample.sql")).unwrap();
        let (head, part) = all.split_once("\nCREATE DATABASE IF NOT EXISTS dbclient ").unwrap();
        let (_, part) = part.split_once("\nUSE dbclient;\n").unwrap();
        let (part, _) = part.split_once("\nCREATE DATABASE ").unwrap();
        let part = format!("{head}\n{part}");
        assert!(!part.contains("\nUSE ") && !part.contains("dbclient."), "would write to the shared database");
        file = dir.join("sample.sql");
        std::fs::write(&file, part).unwrap();
    }
    run_sql_file(c, k, &file, &quiet()).await.unwrap_or_else(|e| panic!("{}: {e:?}", file.display()));
}

async fn run_sql_file(c: &Conn, k: DbKind, path: &Path, job: &Arc<Job>) -> DbResult<Summary> {
    sqlfile::run(
        c.clone(),
        k,
        &SqlFileRequest {
            path: path_str(path),
            encoding: None,
            skip_errors: false,
            ask_encoding: false,
        },
        job,
    )
    .await
}

fn output(format: Format, path: &Path) -> Output {
    Output {
        format,
        path: path_str(path),
        csv: None,
        json: None,
        sql: None,
    }
}

/// The dump without its comment lines (source name, time). Rows come in the order the
/// table is stored in (no ORDER BY, as pg_dump): the INSERT lines (one row each, see
/// `rows_per_insert`) are sorted.
fn dump_body(path: &Path) -> String {
    let text = std::fs::read_to_string(path).unwrap();
    let mut out: Vec<&str> = Vec::new();
    let mut inserts: Vec<&str> = Vec::new();
    for l in text.lines().filter(|l| !l.starts_with("--")) {
        if l.starts_with("INSERT INTO ") {
            inserts.push(l);
        } else {
            inserts.sort_unstable();
            out.append(&mut inserts);
            out.push(l);
        }
    }
    inserts.sort_unstable();
    out.append(&mut inserts);
    out.join("\n")
}

fn assert_same_text(a: &str, b: &str, what: &str) {
    if a != b {
        let (la, lb): (Vec<_>, Vec<_>) = (a.lines().collect(), b.lines().collect());
        for i in 0..la.len().max(lb.len()) {
            if la.get(i) != lb.get(i) {
                panic!(
                    "{what}: first difference at line {}:\n  {:?}\n  {:?}",
                    i + 1,
                    la.get(i),
                    lb.get(i)
                );
            }
        }
    }
}

// ---------------------------------------------------------------------------------------
// The shared table
// ---------------------------------------------------------------------------------------

const COLUMNS: &str = "id, name, big, amount, doc, ts, flag";

fn fixture_ddl(k: DbKind, table: &str) -> String {
    let t = q(k, table);
    match k {
        DbKind::Postgres => format!(
            "CREATE TABLE {t} (id integer PRIMARY KEY, name text, big bigint, amount numeric(38,10), doc jsonb, ts timestamp(6), flag boolean)"
        ),
        DbKind::Mysql => format!(
            "CREATE TABLE {t} (id INT PRIMARY KEY, name VARCHAR(200), big BIGINT, amount DECIMAL(38,10), doc JSON, ts DATETIME(6), flag BOOLEAN) DEFAULT CHARSET=utf8mb4"
        ),
        _ => format!("CREATE TABLE {t} (id INTEGER PRIMARY KEY, name TEXT, big INTEGER, amount TEXT, doc TEXT, ts TEXT, flag BOOLEAN)"),
    }
}

fn fixture_rows(k: DbKind, table: &str) -> String {
    format!(
        "INSERT INTO {} ({COLUMNS}) VALUES \
         (1, '中文名字 😀', 9223372036854775807, '12345678901234567890.1234567890', '{{\"a\": [1, 2], \"b\": \"中\", \"e\": \"😀\"}}', '2024-02-29 13:45:30.123456', TRUE), \
         (2, '', -9223372036854775808, '-0.0000000001', '[]', '1999-12-31 23:59:59', FALSE), \
         (3, NULL, NULL, NULL, NULL, NULL, NULL), \
         (4, 'comma, \"quote\" it''s\nsecond line\ttab', 0, '0.5000000000', '{{\"k\": \"v, x\", \"n\": 1.5}}', '2000-01-01 00:00:00', TRUE), \
         (5, 'NULL', 42, '1.0000000000', '123', '2038-01-19 03:14:08', FALSE), \
         (6, ' 007 ', -1, '99999999999999999999999999.9999999999', '{{}}', '1970-01-01 00:00:00', NULL)",
        q(k, table)
    )
}

fn select_all(k: DbKind, table: &str) -> String {
    format!("SELECT {COLUMNS} FROM {} ORDER BY id", q(k, table))
}

fn table_ref(k: DbKind, database: &str, name: &str) -> TableRef {
    TableRef {
        database: database.into(),
        schema: (k == DbKind::Postgres).then(|| "public".into()),
        name: name.into(),
    }
}

/// Every export format, read back into an empty copy of the table.
async fn round_trips(c: &Conn, k: DbKind, src: &TableRef, dst: &TableRef, dir: &Path) {
    let want = rows(c, &select_all(k, &src.name)).await;
    assert_eq!(want.len(), 6);
    let source = Source::Table {
        table: src.clone(),
        filter: None,
        sort: Some(SortSpec {
            column: "id".into(),
            descending: false,
        }),
    };
    for format in [
        Format::Csv,
        Format::Tsv,
        Format::Xlsx,
        Format::Json,
        Format::Jsonl,
        Format::Sql,
    ] {
        let path = dir.join(format!("round-trip.{}", format.extension()));
        let mut out = output(format, &path);
        if format == Format::Csv {
            // "For Excel": BOM and CRLF.
            out.csv = Some(CsvOptions {
                bom: true,
                line_ending: "\r\n".into(),
                ..Default::default()
            });
        }
        if format == Format::Sql {
            out.sql = Some(SqlOptions {
                dialect: k,
                table: dst.name.clone(),
                rows_per_insert: 4,
                create_table: false,
            });
        }
        let s = export::run(c.clone(), k, &source, &out, &quiet())
            .await
            .unwrap_or_else(|e| panic!("{format:?} export: {e:?}"));
        assert_eq!(s.rows, 6, "{format:?}");
        assert_eq!(s.files, vec![path_str(&path)]);
        exec(c, &format!("DELETE FROM {}", q(k, &dst.name))).await;
        let r = if format == Format::Sql {
            run_sql_file(c, k, &path, &quiet()).await
        } else {
            import_file(c, k, &path, dst, Mode::Append, OnError::Rollback).await
        };
        let s = r.unwrap_or_else(|e| panic!("{format:?} import: {e:?}"));
        if format != Format::Sql {
            assert_eq!((s.rows, s.skipped), (6, 0), "{format:?}");
        }
        let mut want = want.clone();
        if format == Format::Xlsx {
            // Excel has no empty strings: '' comes back as an empty cell (NULL).
            for r in &mut want {
                for v in r.iter_mut() {
                    if *v == text("") {
                        *v = Cell::Null;
                    }
                }
            }
        }
        let got = rows(c, &select_all(k, &dst.name)).await;
        for (i, (g, w)) in got.iter().zip(&want).enumerate() {
            assert_eq!(g, w, "{format:?}, row {}", i + 1);
        }
        assert_eq!(got.len(), want.len(), "{format:?}");
    }

    // A query's full result (run again on its own), CSV with every field quoted.
    let path = dir.join("query.csv");
    let mut out = output(Format::Csv, &path);
    out.csv = Some(CsvOptions {
        quote_mode: db_client_lib::transfer::csv::QuoteMode::All,
        null_text: "\\N".into(),
        ..Default::default()
    });
    let sql = format!(
        "SELECT id, name FROM {} WHERE id > 1 ORDER BY id",
        q(k, &src.name)
    );
    let s = export::run(c.clone(), k, &Source::Query { sql }, &out, &quiet())
        .await
        .unwrap();
    assert_eq!(s.rows, 5);
    let csv = std::fs::read_to_string(&path).unwrap();
    assert!(
        csv.starts_with("\"id\",\"name\"\n\"2\",\"\"\n\"3\",\\N\n"),
        "{csv}"
    );
    // A statement that writes is not run again.
    let err = export::run(
        c.clone(),
        k,
        &Source::Query {
            sql: format!("DELETE FROM {}", q(k, &src.name)),
        },
        &out,
        &quiet(),
    )
    .await
    .unwrap_err();
    assert!(err.message.contains("修改数据"), "{err:?}");
    assert_eq!(rows(c, &select_all(k, &src.name)).await.len(), 6);
}

/// Upsert, truncate, skip, roll back, a new table, cancelling.
#[allow(clippy::too_many_arguments)]
async fn import_modes(
    env: &Env,
    id: &str,
    db: Option<&str>,
    c: &Conn,
    k: DbKind,
    src: &TableRef,
    dst: &TableRef,
    prefix: &str,
    dir: &Path,
) {
    let want = rows(c, &select_all(k, &src.name)).await;
    let csv = dir.join("modes.csv");
    export::run(
        c.clone(),
        k,
        &Source::Table {
            table: src.clone(),
            filter: None,
            sort: None,
        },
        &output(Format::Csv, &csv),
        &quiet(),
    )
    .await
    .unwrap();
    let qdst = q(k, &dst.name);

    // ---- Upsert: changed rows are replaced, missing ones inserted, others kept.
    exec(c, &format!("DELETE FROM {qdst}")).await;
    exec(c, &format!("INSERT INTO {qdst} (id, name, big) VALUES (1, 'old', 1), (2, 'old', 2), (99, 'keep', 99)")).await;
    let s = import_file(c, k, &csv, dst, Mode::Upsert, OnError::Rollback)
        .await
        .unwrap();
    assert_eq!(s.rows, 6);
    let got = rows(c, &select_all(k, &dst.name)).await;
    assert_eq!(&got[..6], &want[..]);
    assert_eq!(got[6][1], text("keep"));

    // ---- Truncate: only the file's rows remain.
    let s = import_file(c, k, &csv, dst, Mode::Truncate, OnError::Rollback)
        .await
        .unwrap();
    assert_eq!(s.rows, 6);
    assert_eq!(rows(c, &select_all(k, &dst.name)).await, want);

    // ---- A file with bad rows: a duplicate key (and, outside SQLite, a non-number).
    let bad = dir.join("bad.csv");
    let mut lines = String::from("id,name,big\n10,a,1\n11,b,2\n11,dup,3\n12,c,4\n");
    if k != DbKind::Sqlite {
        lines.push_str("13,d,not a number\n");
    }
    lines.push_str("14,e,5\n");
    std::fs::write(&bad, &lines).unwrap();
    exec(c, &format!("DELETE FROM {qdst}")).await;
    exec(
        c,
        &format!("INSERT INTO {qdst} (id, name) VALUES (1, 'before')"),
    )
    .await;

    // Roll back everything: the table is unchanged, the error names the line.
    let err = import_file(c, k, &bad, dst, Mode::Append, OnError::Rollback)
        .await
        .unwrap_err();
    assert!(err.message.contains("第 4 行"), "{err:?}");
    assert_eq!(
        rows(c, &format!("SELECT id, name FROM {qdst} ORDER BY id")).await,
        vec![vec![text("1"), text("before")]]
    );
    // Truncate + error: the old rows come back too.
    let err = import_file(c, k, &bad, dst, Mode::Truncate, OnError::Rollback)
        .await
        .unwrap_err();
    assert!(err.message.contains("第 4 行"), "{err:?}");
    assert_eq!(
        scalar(c, &format!("SELECT count(*) FROM {qdst}")).await,
        "1"
    );

    // Skip: good rows in, bad rows (with the reason) in the error file.
    let s = import_file(c, k, &bad, dst, Mode::Append, OnError::Skip)
        .await
        .unwrap();
    let total = lines.lines().count() as u64 - 1;
    let bad_rows = if k == DbKind::Sqlite { 1 } else { 2 };
    assert_eq!((s.rows, s.skipped), (total - bad_rows, bad_rows));
    let ids = rows(c, &format!("SELECT id FROM {qdst} ORDER BY id")).await;
    assert_eq!(ids.len() as u64, 1 + s.rows);
    assert_eq!(s.files.len(), 1, "{s:?}");
    let errors = std::fs::read_to_string(&s.files[0]).unwrap();
    assert!(
        errors.starts_with('\u{feff}'),
        "error file has a BOM for Excel"
    );
    assert!(
        errors.contains("行号") && errors.contains("错误原因"),
        "{errors}"
    );
    assert!(errors.contains("11,dup,3,4,"), "{errors}");
    if k != DbKind::Sqlite {
        assert!(errors.contains("13,d,not a number,6,"), "{errors}");
    }
    std::fs::remove_file(&s.files[0]).unwrap();

    // ---- A new table, with the types the preview inferred.
    let p = preview_of(&csv);
    let new_name = format!("{prefix}_new");
    let create = NewTable {
        columns: p
            .columns
            .iter()
            .map(|col| NewColumn {
                name: col.name.clone(),
                type_name: infer::type_name_for(k, col.inferred, p.sampled_all),
            })
            .collect(),
        primary_key: vec!["id".into()],
    };
    let mut req = import_request(
        &csv,
        &table_ref(k, &src.database, &new_name),
        Mode::Append,
        OnError::Rollback,
    );
    req.create = Some(create.clone());
    let s = import::run(c.clone(), k, &req, &quiet()).await.unwrap();
    assert_eq!(s.rows, 6);
    let cols = "id, name, big, amount, ts";
    assert_eq!(
        rows(
            c,
            &format!("SELECT {cols} FROM {} ORDER BY id", q(k, &new_name))
        )
        .await,
        rows(
            c,
            &format!("SELECT {cols} FROM {} ORDER BY id", q(k, &src.name))
        )
        .await,
        "types {:?}",
        create.columns
    );
    exec(c, &format!("DROP TABLE {}", q(k, &new_name))).await;
    // A failed import leaves no new table behind.
    let mut req = import_request(
        &bad,
        &table_ref(k, &src.database, &new_name),
        Mode::Append,
        OnError::Rollback,
    );
    req.create = Some(NewTable {
        columns: ["id", "name", "big"]
            .iter()
            .map(|n| NewColumn {
                name: (*n).into(),
                type_name: infer::type_name(k, infer::Inferred::BigInt),
            })
            .collect(),
        primary_key: vec!["id".into()],
    });
    req.create.as_mut().unwrap().columns[1].type_name =
        infer::type_name(k, infer::Inferred::Text { max_len: 10 });
    import::run(c.clone(), k, &req, &quiet()).await.unwrap_err();
    let exists = c
        .execute(&format!("SELECT count(*) FROM {}", q(k, &new_name)), 10)
        .await;
    assert!(exists.is_err(), "the new table was dropped");

    // ---- Cancelling an import: nothing is written.
    let big = dir.join("big.csv");
    {
        use std::io::Write;
        let mut f = std::io::BufWriter::new(std::fs::File::create(&big).unwrap());
        writeln!(f, "id,name").unwrap();
        for i in 0..200_000 {
            writeln!(f, "{i},名字 {i}").unwrap();
        }
    }
    exec(c, &format!("DELETE FROM {qdst}")).await;
    let job = quiet();
    let canceller = cancel_after(&job, 1);
    let r = import::run(
        c.clone(),
        k,
        &import_request(&big, dst, Mode::Append, OnError::Rollback),
        &job,
    )
    .await;
    canceller.await.unwrap();
    let err = r.unwrap_err();
    assert!(is_cancel(&err), "{err:?}");
    assert_eq!(
        scalar(c, &format!("SELECT count(*) FROM {qdst}")).await,
        "0"
    );

    // ---- Cancelling an export: the partial file is deleted (a connection of its own).
    let gen = "WITH t(d) AS (SELECT 0 UNION ALL SELECT 1 UNION ALL SELECT 2 UNION ALL SELECT 3 UNION ALL SELECT 4 \
               UNION ALL SELECT 5 UNION ALL SELECT 6 UNION ALL SELECT 7 UNION ALL SELECT 8 UNION ALL SELECT 9) \
               SELECT a.d + 10 * b.d + 100 * c.d + 1000 * d.d + 10000 * e.d + 100000 * f.d + 1000000 * g.d AS n, 'some text' AS s \
               FROM t a, t b, t c, t d, t e, t f, t g";
    let other = open(env, id, db).await;
    for format in [Format::Csv, Format::Xlsx] {
        let path = dir.join(format!("cancelled.{}", format.extension()));
        let job = quiet();
        let canceller = cancel_after(&job, 1000);
        let r = export::run(
            other.clone(),
            k,
            &Source::Query { sql: gen.into() },
            &output(format, &path),
            &job,
        )
        .await;
        canceller.await.unwrap();
        let err = r.unwrap_err();
        assert!(is_cancel(&err), "{format:?}: {err:?}");
        assert!(!path.exists(), "{format:?}: partial file left");
    }
    // The connection still works after the cancel.
    assert_eq!(scalar(&other, "SELECT 1").await, "1");
    let _ = other.close().await;
}

/// SQL files: a failing statement skipped or aborting; autocommit per statement.
async fn sql_file_errors(c: &Conn, k: DbKind, prefix: &str, dir: &Path) {
    let t = q(k, &format!("{prefix}_sf"));
    let path = dir.join("errors.sql");
    std::fs::write(
        &path,
        format!(
            "-- comment; not a statement\nCREATE TABLE {t} (id int);\nINSERT INTO {t} VALUES (1);\nINSERT INTO xfer_no_such_table VALUES (2);\n\nINSERT INTO {t} VALUES (3);\n"
        ),
    )
    .unwrap();
    let s = run_sql_file(c, k, &path, &answering(Decision::Skip))
        .await
        .unwrap();
    assert_eq!((s.rows, s.skipped), (3, 1));
    assert_eq!(scalar(c, &format!("SELECT count(*) FROM {t}")).await, "2");
    exec(c, &format!("DROP TABLE {t}")).await;

    let err = run_sql_file(c, k, &path, &answering(Decision::Abort))
        .await
        .unwrap_err();
    assert!(err.message.contains("第 3 条语句（第 4 行）"), "{err:?}");
    assert_eq!(err.hint.as_deref(), Some("已停止。之前的 2 条语句已经执行，不会撤销。"), "{err:?}");
    // Statements before the error stay (autocommit).
    assert_eq!(scalar(c, &format!("SELECT count(*) FROM {t}")).await, "1");
    exec(c, &format!("DROP TABLE {t}")).await;

    // Stopped at the first statement: nothing had run before it, said so (up to 2.0.0: "the 0
    // statements before it already ran").
    std::fs::write(&path, "INSERT INTO xfer_no_such_table VALUES (2);
SELECT 1;
").unwrap();
    let err = run_sql_file(c, k, &path, &answering(Decision::Abort)).await.unwrap_err();
    assert!(err.message.contains("第 1 条语句（第 1 行）"), "{err:?}");
    assert_eq!(err.hint.as_deref(), Some("已停止，前面没有执行过别的语句。"), "{err:?}");

    // "Skip all" also skips later errors without asking again.
    std::fs::write(
        &path,
        "SELECT 1;\nSELECT * FROM xfer_no_such_1;\nSELECT * FROM xfer_no_such_2;\nSELECT 2;\n",
    )
    .unwrap();
    let s = run_sql_file(c, k, &path, &answering(Decision::SkipAll))
        .await
        .unwrap();
    assert_eq!((s.rows, s.skipped), (2, 2));
}

// ---------------------------------------------------------------------------------------
// SQLite
// ---------------------------------------------------------------------------------------

/// Two tables whose names become one file name each get a file, with their own rows.
#[tokio::test]
async fn tables_whose_names_make_one_file_name_get_a_file_each() {
    let env = env();
    let db = env.dir.join("names.sqlite");
    rusqlite::Connection::open(&db)
        .unwrap()
        .execute_batch(
            "CREATE TABLE \"a/b\" (n INTEGER); INSERT INTO \"a/b\" VALUES (1);
             CREATE TABLE \"A:B\" (n INTEGER); INSERT INTO \"A:B\" VALUES (2);
             CREATE TABLE a_b (n INTEGER); INSERT INTO a_b VALUES (3);",
        )
        .unwrap();
    let k = DbKind::Sqlite;
    let mut cfg = config(k);
    cfg.file_path = Some(path_str(&db));
    let id = add_connection(&env, cfg, None).await;
    let c = open(&env, &id, None).await;
    let dir = env.dir.join("out");
    std::fs::create_dir_all(&dir).unwrap();
    let source = Source::Tables {
        tables: ["a/b", "A:B", "a_b"].map(|t| table_ref(k, "main", t)).into(),
    };
    let out = Output {
        path: path_str(&dir),
        format: Format::Csv,
        csv: None,
        json: None,
        sql: None,
    };
    export::run(c, k, &source, &out, &quiet()).await.unwrap();
    for (file, n) in [("a_b.csv", "1"), ("A_B (2).csv", "2"), ("a_b (3).csv", "3")] {
        let text = std::fs::read_to_string(dir.join(file)).unwrap();
        assert!(text.trim_end().ends_with(n), "{file}: {text}");
    }
    assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 3);
}

#[tokio::test]
async fn sqlite_transfer() {
    let env = env();
    let sample = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../examples/sample.sqlite");
    let original = std::fs::read(&sample).unwrap();
    let db = env.dir.join("sample.sqlite");
    std::fs::copy(&sample, &db).unwrap();
    let mut cfg = config(DbKind::Sqlite);
    cfg.file_path = Some(path_str(&db));
    let id = add_connection(&env, cfg, None).await;
    let k = DbKind::Sqlite;
    let c = open(&env, &id, None).await;
    let prefix = format!("xfer_test_{}", suffix());
    let (src, dst) = (
        table_ref(k, "main", &format!("{prefix}_src")),
        table_ref(k, "main", &format!("{prefix}_dst")),
    );
    let dir = env.dir.join("files");
    std::fs::create_dir_all(&dir).unwrap();

    // ---- Dump the sample (before the test's tables exist), load it into an empty file.
    let dump1 = dir.join("dump1.sql");
    let req = DumpRequest {
        database: "main".into(),
        schema: None,
        tables: None,
        content: Content::Both,
        path: path_str(&dump1),
        drop_existing: false,
        rows_per_insert: 1,
    };
    let s = dump::run(c.clone(), k, &req, &quiet()).await.unwrap();
    assert!(s.rows > 0);
    let copy = env.dir.join("restored.sqlite");
    rusqlite::Connection::open(&copy).unwrap();
    let mut cfg2 = config(DbKind::Sqlite);
    cfg2.file_path = Some(path_str(&copy));
    let id2 = add_connection(&env, cfg2, None).await;
    let c2 = open(&env, &id2, None).await;
    run_sql_file(&c2, k, &dump1, &quiet()).await.unwrap();
    let dump2 = dir.join("dump2.sql");
    dump::run(
        c2.clone(),
        k,
        &DumpRequest {
            path: path_str(&dump2),
            ..req.clone()
        },
        &quiet(),
    )
    .await
    .unwrap();
    assert_same_text(
        &dump_body(&dump1),
        &dump_body(&dump2),
        "SQLite dump of the restored copy",
    );
    for t in dump::list_tables(&*c, "main", None).await.unwrap() {
        let sql = format!("SELECT * FROM {} ORDER BY 1", q(k, &t));
        assert_eq!(rows(&c, &sql).await, rows(&c2, &sql).await, "table {t}");
    }
    let master = "SELECT type, name, tbl_name, sql FROM sqlite_master ORDER BY type, name";
    assert_eq!(rows(&c, master).await, rows(&c2, master).await);
    let _ = c2.close().await;

    guarded(
        async {
            exec(&c, &fixture_ddl(k, &src.name)).await;
            exec(&c, &fixture_rows(k, &src.name)).await;
            exec(&c, &fixture_ddl(k, &dst.name)).await;
            round_trips(&c, k, &src, &dst, &dir).await;
            import_modes(&env, &id, None, &c, k, &src, &dst, &prefix, &dir).await;
            sql_file_errors(&c, k, &prefix, &dir).await;

            // ---- A GBK CSV (as Excel saves it on Chinese Windows).
            let gbk = dir.join("gbk.csv");
            let (bytes, _, _) =
                encoding_rs::GBK.encode("编号,姓名,城市\n1,张三,北京\n2,李四,上海\n3,王五,\n");
            std::fs::write(&gbk, &bytes).unwrap();
            let p = preview_of(&gbk);
            assert_eq!(p.detected_encoding.as_deref(), Some("gb18030"), "{p:?}");
            assert_eq!(
                p.columns
                    .iter()
                    .map(|c| c.name.as_str())
                    .collect::<Vec<_>>(),
                ["编号", "姓名", "城市"]
            );
            let t = format!("{prefix}_gbk");
            exec(
                &c,
                &format!(
                    "CREATE TABLE {} (\"编号\" INTEGER, \"姓名\" TEXT, \"城市\" TEXT)",
                    q(k, &t)
                ),
            )
            .await;
            import_file(
                &c,
                k,
                &gbk,
                &table_ref(k, "main", &t),
                Mode::Append,
                OnError::Rollback,
            )
            .await
            .unwrap();
            assert_eq!(
                rows(&c, &format!("SELECT * FROM {} ORDER BY 1", q(k, &t))).await,
                vec![
                    vec![text("1"), text("张三"), text("北京")],
                    vec![text("2"), text("李四"), text("上海")],
                    vec![text("3"), text("王五"), Cell::Null],
                ]
            );
        },
        async {
            for t in ["src", "dst", "new", "gbk", "sf"] {
                try_exec(
                    &c,
                    &format!("DROP TABLE IF EXISTS {}", q(k, &format!("{prefix}_{t}"))),
                )
                .await;
            }
        },
    )
    .await;
    let _ = c.close().await;
    assert_eq!(
        std::fs::read(&sample).unwrap(),
        original,
        "examples/sample.sqlite is never written"
    );
}

// ---------------------------------------------------------------------------------------
// PostgreSQL
// ---------------------------------------------------------------------------------------

/// A schema with the objects the dump covers.
fn pg_schema_fixture(s: &str) -> Vec<String> {
    let s = q(DbKind::Postgres, s);
    vec![
        format!("CREATE SCHEMA {s}"),
        format!("CREATE TYPE {s}.mood AS ENUM ('sad', 'ok', 'happy')"),
        format!("CREATE SEQUENCE {s}.counter START 100 INCREMENT 5"),
        format!(
            "CREATE TABLE {s}.authors (id integer GENERATED ALWAYS AS IDENTITY PRIMARY KEY, name text NOT NULL UNIQUE, \
             mood {s}.mood DEFAULT 'ok', born date CHECK (born > '1800-01-01'), score numeric(38,10), tags text[], meta jsonb, \
             ticket bigint DEFAULT nextval('{s}.counter'), name_len integer GENERATED ALWAYS AS (length(name)) STORED)"
        ),
        format!(
            "CREATE TABLE {s}.books (id bigserial PRIMARY KEY, author_id integer NOT NULL REFERENCES {s}.authors(id) ON DELETE CASCADE, \
             title text NOT NULL, price numeric(10,2) DEFAULT 0, published timestamptz, cover bytea, UNIQUE (author_id, title))"
        ),
        format!("CREATE TABLE {s}.\"Mixed Case\" (\"Key\" text PRIMARY KEY, parent text REFERENCES {s}.\"Mixed Case\"(\"Key\"))"),
        format!("CREATE INDEX books_title_idx ON {s}.books (lower(title))"),
        format!("CREATE VIEW {s}.book_list AS SELECT b.title, a.name FROM {s}.books b JOIN {s}.authors a ON a.id = b.author_id"),
        format!("CREATE VIEW {s}.book_count AS SELECT count(*) AS n FROM {s}.book_list"),
        format!("COMMENT ON TABLE {s}.authors IS '作者'"),
        format!("COMMENT ON COLUMN {s}.books.title IS '书名'"),
        format!(
            "CREATE FUNCTION {s}.touch() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN NEW.price := coalesce(NEW.price, 0); RETURN NEW; END $$"
        ),
        format!("CREATE TRIGGER books_touch BEFORE INSERT ON {s}.books FOR EACH ROW EXECUTE FUNCTION {s}.touch()"),
        format!(
            "INSERT INTO {s}.authors (name, mood, born, score, tags, meta) VALUES \
             ('鲁迅', 'happy', '1881-09-25', 12345678901234567890.1234567890, ARRAY['a', 'b,c'], '{{\"k\": \"😀\"}}'), \
             ('O''Brien', NULL, NULL, NULL, NULL, NULL)"
        ),
        format!(
            "INSERT INTO {s}.books (author_id, title, price, published, cover) VALUES \
             (1, '呐喊', 9.5, '1923-08-01 00:00:00+08', '\\x00ff'), (2, 'Book', NULL, NULL, NULL)"
        ),
        format!("INSERT INTO {s}.\"Mixed Case\" VALUES ('a', NULL), ('b', 'a')"),
    ]
}

#[tokio::test]
async fn postgres_transfer() {
    let Some((cfg, pw)) = pg_from_env() else {
        eprintln!("TEST_PG_URL not set; skipping");
        return;
    };
    let k = DbKind::Postgres;
    let env = env();
    let sfx = suffix();
    let prefix = format!("xfer_test_{sfx}");
    // It dumps the whole of `public`: the sample in a database of this test's own, so what other
    // tests (or people) have in the shared one doesn't matter.
    let database = format!("{prefix}_from");
    let admin_id = add_connection(&env, cfg.clone(), pw.clone()).await;
    let admin = open(&env, &admin_id, cfg.database.as_deref()).await;
    exec(&admin, &format!("CREATE DATABASE {}", q(k, &database))).await;
    let id = add_connection(&env, ConnectionConfig { id: String::new(), database: Some(database.clone()), ..cfg }, pw).await;
    let c = open(&env, &id, Some(&database)).await;
    let new_db = prefix.clone();
    let schema = format!("{prefix}_schema");
    let (src, dst) = (
        table_ref(k, &database, &format!("{prefix}_src")),
        table_ref(k, &database, &format!("{prefix}_dst")),
    );
    let dir = env.dir.join("files");
    std::fs::create_dir_all(&dir).unwrap();

    let left = std::sync::Mutex::new(None);
    guarded(
        async {
            // ---- Dumps: `public` (the sample) and a schema with every covered object, both
            // loaded into a new database, dumped again: same files, same rows.
            load_sample(&c, k, &dir).await;
            for stmt in pg_schema_fixture(&schema) {
                exec(&c, &stmt).await;
            }
            exec(&c, &format!("CREATE DATABASE {}", q(k, &new_db))).await;
            let c2 = open(&env, &id, Some(&new_db)).await;
            for (i, sch) in ["public", schema.as_str()].iter().enumerate() {
                let req = |path: &Path, db: &str| DumpRequest {
                    database: db.into(),
                    schema: Some((*sch).into()),
                    tables: None,
                    content: Content::Both,
                    path: path_str(path),
                    drop_existing: false,
                    rows_per_insert: 1,
                };
                let d1 = dir.join(format!("pg{i}-1.sql"));
                let d2 = dir.join(format!("pg{i}-2.sql"));
                dump::run(c.clone(), k, &req(&d1, &database), &quiet()).await.unwrap();
                let header = std::fs::read_to_string(&d1).unwrap();
                assert!(header.contains("这不是 pg_dump 的替代品"), "{}", &header[..400.min(header.len())]);
                run_sql_file(&c2, k, &d1, &quiet()).await.unwrap_or_else(|e| panic!("load {sch}: {e:?}"));
                dump::run(c2.clone(), k, &req(&d2, &new_db), &quiet()).await.unwrap();
                assert_same_text(&dump_body(&d1), &dump_body(&d2), &format!("PostgreSQL dump of {sch}"));
                for t in dump::list_tables(&*c, &database, Some(sch)).await.unwrap() {
                    let sql = format!("SELECT * FROM {}.{} ORDER BY 1", q(k, sch), q(k, &t));
                    assert_eq!(rows(&c, &sql).await, rows(&c2, &sql).await, "{sch}.{t}");
                }
            }
            // Sequences, identity, defaults and triggers work in the copy.
            let s = q(k, &schema);
            for conn in [&c, &c2] {
                assert_eq!(
                    rows(conn, &format!("INSERT INTO {s}.authors (name) VALUES ('new') RETURNING id, mood, ticket, name_len")).await,
                    vec![vec![text("3"), text("ok"), text("110"), text("3")]]
                );
                assert_eq!(
                    rows(conn, &format!("INSERT INTO {s}.books (author_id, title, price) VALUES (3, 'x', NULL) RETURNING id, price")).await,
                    vec![vec![text("3"), text("0.00")]]
                );
                assert_eq!(scalar(conn, &format!("SELECT n FROM {s}.book_count")).await, "3");
                assert_eq!(scalar(conn, &format!("SELECT obj_description('{s}.authors'::regclass)")).await, "作者");
            }
            let _ = c2.close().await;

            // ---- A data-only dump of selected tables loads in FK order.
            let d = dir.join("pg-data.sql");
            let req = DumpRequest {
                database: database.clone(),
                schema: Some(schema.clone()),
                tables: Some(vec!["books".into(), "authors".into()]),
                content: Content::Data,
                path: path_str(&d),
                drop_existing: false,
                rows_per_insert: 1,
            };
            dump::run(c.clone(), k, &req, &quiet()).await.unwrap();
            let text_ = std::fs::read_to_string(&d).unwrap();
            let (a, b) = (text_.find("-- 数据：authors").unwrap(), text_.find("-- 数据：books").unwrap());
            assert!(a < b, "authors before books");
            assert!(!text_.contains("CREATE TABLE"));
            // A dump sets search_path on its connection (in the app one of its own).
            exec(&c, "RESET search_path").await;

            // ---- Formats, modes, SQL files.
            exec(&c, &fixture_ddl(k, &src.name)).await;
            exec(&c, &fixture_rows(k, &src.name)).await;
            exec(&c, &fixture_ddl(k, &dst.name)).await;
            round_trips(&c, k, &src, &dst, &dir).await;
            import_modes(&env, &id, Some(&database), &c, k, &src, &dst, &prefix, &dir).await;
            sql_file_errors(&c, k, &prefix, &dir).await;
        },
        async {
            try_exec(&c, &format!("DROP DATABASE IF EXISTS {} WITH (FORCE)", q(k, &new_db))).await;
            try_exec(&c, &format!("DROP SCHEMA IF EXISTS {} CASCADE", q(k, &schema))).await;
            for t in ["src", "dst", "new", "sf"] {
                try_exec(&c, &format!("DROP TABLE IF EXISTS {}", q(k, &format!("{prefix}_{t}")))).await;
            }
            *left.lock().unwrap() = Some(scalar(
                &c,
                &format!(
                    "SELECT (SELECT count(*) FROM pg_class WHERE relname LIKE 'xfer\\_test\\_{sfx}%') + \
                     (SELECT count(*) FROM pg_namespace WHERE nspname LIKE 'xfer\\_test\\_{sfx}%') + \
                     (SELECT count(*) FROM pg_database WHERE datname LIKE 'xfer\\_test\\_{sfx}%' AND datname <> current_database())"
                ),
            )
            .await);
            try_exec(&admin, &format!("DROP DATABASE IF EXISTS {} WITH (FORCE)", q(k, &database))).await;
        },
    )
    .await;
    assert_eq!(left.lock().unwrap().as_deref(), Some("0"), "temporary objects left behind");
    let _ = c.close().await;
    let _ = admin.close().await;
}

// ---------------------------------------------------------------------------------------
// MySQL
// ---------------------------------------------------------------------------------------

#[tokio::test]
async fn mysql_transfer() {
    let Some((cfg, pw)) = mysql_from("TEST_MYSQL_URL") else {
        eprintln!("TEST_MYSQL_URL not set; skipping");
        return;
    };
    let k = DbKind::Mysql;
    let database = cfg.database.clone().unwrap_or_else(|| "dbclient".into());
    let env = env();
    let id = add_connection(&env, cfg, pw).await;
    let c = open(&env, &id, Some(&database)).await;
    let sfx = suffix();
    let prefix = format!("xfer_test_{sfx}");
    let (src, dst) = (
        table_ref(k, &database, &format!("{prefix}_src")),
        table_ref(k, &database, &format!("{prefix}_dst")),
    );
    let dir = env.dir.join("files");
    std::fs::create_dir_all(&dir).unwrap();
    // Root (optional): a whole-database dump loaded into a new database.
    let root = match mysql_from("TEST_MYSQL_ROOT_URL") {
        Some((cfg, pw)) => Some(add_connection(&env, cfg, pw).await),
        None => {
            eprintln!(
                "TEST_MYSQL_ROOT_URL not set; the whole-database dump is checked by table only"
            );
            None
        }
    };
    let new_db = prefix.clone();
    // Where a dump of some tables is loaded without root: another database of the test user.
    let other_db = std::env::var("TEST_MYSQL_OTHER_DB").unwrap_or_else(|_| "inventory".into());
    let (parent, child) = (format!("{prefix}_parent"), format!("{prefix}_child"));

    guarded(
        async {
            // ---- The whole database (before the test's own tables exist).
            if let Some(root) = &root {
                // The sample in a database of this test's own, like PostgreSQL's above.
                let from = format!("{prefix}_from");
                let rc = open(&env, root, Some(&database)).await;
                for db in [&from, &new_db] {
                    exec(&rc, &format!("CREATE DATABASE {} DEFAULT CHARSET utf8mb4", q(k, db))).await;
                }
                let _ = rc.close().await;
                let rc = open(&env, root, Some(&from)).await;
                load_sample(&rc, k, &dir).await;
                let d1 = dir.join("my-1.sql");
                let d2 = dir.join("my-2.sql");
                let req = |path: &Path, db: &str| DumpRequest {
                    database: db.into(),
                    schema: None,
                    tables: None,
                    content: Content::Both,
                    path: path_str(path),
                    drop_existing: true,
                    rows_per_insert: 1,
                };
                // As root: SHOW CREATE PROCEDURE needs the definer or SHOW_ROUTINE.
                dump::run(rc.clone(), k, &req(&d1, &from), &quiet()).await.unwrap();
                assert!(std::fs::read_to_string(&d1).unwrap().contains("CREATE PROCEDURE"));
                let rc2 = open(&env, root, Some(&new_db)).await;
                run_sql_file(&rc2, k, &d1, &quiet()).await.unwrap_or_else(|e| panic!("load: {e:?}"));
                dump::run(rc2.clone(), k, &req(&d2, &new_db), &quiet()).await.unwrap();
                assert_same_text(&dump_body(&d1), &dump_body(&d2), "MySQL dump of the restored database");
                for t in dump::list_tables(&*rc, &from, None).await.unwrap() {
                    let sql = |db: &str| format!("SELECT * FROM {}.{} ORDER BY 1", q(k, db), q(k, &t));
                    assert_eq!(rows(&rc, &sql(&from)).await, rows(&rc2, &sql(&new_db)).await, "{t}");
                }
                // Views and routines were loaded too.
                assert_eq!(
                    scalar(&rc2, &format!("SELECT count(*) FROM information_schema.VIEWS WHERE TABLE_SCHEMA = '{new_db}'")).await,
                    scalar(&rc, &format!("SELECT count(*) FROM information_schema.VIEWS WHERE TABLE_SCHEMA = '{from}'")).await
                );
                assert_eq!(
                    scalar(&rc2, &format!("SELECT count(*) FROM information_schema.ROUTINES WHERE ROUTINE_SCHEMA = '{new_db}'")).await,
                    scalar(&rc, &format!("SELECT count(*) FROM information_schema.ROUTINES WHERE ROUTINE_SCHEMA = '{from}'")).await
                );
                let _ = rc2.close().await;
                for db in [&from, &new_db] {
                    exec(&rc, &format!("DROP DATABASE {}", q(k, db))).await;
                }
                let _ = rc.close().await;
            }

            // ---- Some tables (FK, trigger, generated column) into another database.
            for stmt in [
                format!("CREATE TABLE {} (id INT AUTO_INCREMENT PRIMARY KEY, name VARCHAR(50) NOT NULL UNIQUE, note TEXT, len INT AS (CHAR_LENGTH(name)) STORED) DEFAULT CHARSET=utf8mb4", q(k, &parent)),
                format!("CREATE TABLE {} (id INT AUTO_INCREMENT PRIMARY KEY, parent_id INT NOT NULL, amount DECIMAL(38,10), at DATETIME(6), bits BIT(10), raw VARBINARY(8), FOREIGN KEY (parent_id) REFERENCES {}(id), INDEX (at)) DEFAULT CHARSET=utf8mb4", q(k, &child), q(k, &parent)),
                format!("INSERT INTO {} (name, note) VALUES ('中文 😀', 'it''s \\\\ back\\nslash'), ('b', NULL)", q(k, &parent)),
                format!("INSERT INTO {} (parent_id, amount, at, bits, raw) VALUES (1, 12345678901234567890.1234567890, '2024-02-29 13:45:30.123456', b'1010000001', 0x00FF10), (2, NULL, NULL, NULL, NULL)", q(k, &child)),
            ] {
                exec(&c, &stmt).await;
            }
            // Triggers need SUPER while binary logging is on (or log_bin_trust_function_creators).
            let trigger = format!(
                "CREATE TRIGGER {} BEFORE INSERT ON {} FOR EACH ROW BEGIN IF NEW.amount IS NULL THEN SET NEW.amount = 0; END IF; END",
                q(k, &format!("{prefix}_trg")),
                q(k, &child)
            );
            if let Some(root) = &root {
                let rc = open(&env, root, Some(&database)).await;
                exec(&rc, &trigger).await;
                let _ = rc.close().await;
            }
            let d1 = dir.join("my-tables-1.sql");
            let d2 = dir.join("my-tables-2.sql");
            let req = |path: &Path, db: &str| DumpRequest {
                database: db.into(),
                schema: None,
                tables: Some(vec![child.clone(), parent.clone()]),
                content: Content::Both,
                path: path_str(path),
                drop_existing: false,
                rows_per_insert: 1,
            };
            dump::run(c.clone(), k, &req(&d1, &database), &quiet()).await.unwrap();
            let body = std::fs::read_to_string(&d1).unwrap();
            assert!(body.find(&format!("-- 表：{parent}")).unwrap() < body.find(&format!("-- 表：{child}")).unwrap());
            assert!(!body.contains("DEFINER="), "definers are stripped");
            let oc = open(&env, root.as_ref().unwrap_or(&id), Some(&other_db)).await;
            run_sql_file(&oc, k, &d1, &quiet()).await.unwrap_or_else(|e| panic!("load: {e:?}"));
            dump::run(oc.clone(), k, &req(&d2, &other_db), &quiet()).await.unwrap();
            assert_same_text(&dump_body(&d1), &dump_body(&d2), "MySQL dump of the loaded tables");
            for t in [&parent, &child] {
                let sql = |db: &str| format!("SELECT * FROM {}.{} ORDER BY 1", q(k, db), q(k, t));
                assert_eq!(rows(&c, &sql(&database)).await, rows(&oc, &sql(&other_db)).await, "{t}");
            }
            if root.is_some() {
                // The trigger came along.
                exec(&oc, &format!("INSERT INTO {} (parent_id) VALUES (1)", q(k, &child))).await;
                assert_eq!(scalar(&oc, &format!("SELECT amount FROM {} WHERE id = 3", q(k, &child))).await, "0.0000000000");
            }
            for t in [&child, &parent] {
                exec(&oc, &format!("DROP TABLE {}", q(k, t))).await;
            }
            let _ = oc.close().await;

            // ---- DELIMITER in a SQL file.
            let proc_ = format!("{prefix}_proc");
            let f = dir.join("delimiter.sql");
            std::fs::write(
                &f,
                format!("DELIMITER ;;\nCREATE PROCEDURE {} () BEGIN SELECT 1; SELECT 2; END;;\nDELIMITER ;\nCALL {}();\n", q(k, &proc_), q(k, &proc_)),
            )
            .unwrap();
            let s = run_sql_file(&c, k, &f, &quiet()).await.unwrap();
            assert_eq!(s.rows, 2);
            exec(&c, &format!("DROP PROCEDURE {}", q(k, &proc_))).await;

            // ---- Formats, modes, SQL files.
            exec(&c, &fixture_ddl(k, &src.name)).await;
            exec(&c, &fixture_rows(k, &src.name)).await;
            exec(&c, &fixture_ddl(k, &dst.name)).await;
            round_trips(&c, k, &src, &dst, &dir).await;
            import_modes(&env, &id, Some(&database), &c, k, &src, &dst, &prefix, &dir).await;
            sql_file_errors(&c, k, &prefix, &dir).await;
        },
        async {
            if let Some(root) = &root {
                if let Ok(AnyConnection::Relational(rc)) = env.state.open_dedicated(root, Some(&database)).await {
                    for db in [&new_db, &format!("{prefix}_from")] {
                        try_exec(&rc, &format!("DROP DATABASE IF EXISTS {}", q(k, db))).await;
                    }
                    let _ = rc.close().await;
                }
            }
            try_exec(&c, &format!("DROP PROCEDURE IF EXISTS {}", q(k, &format!("{prefix}_proc")))).await;
            for db in [database.as_str(), other_db.as_str()] {
                for t in ["child", "parent", "src", "dst", "new", "sf"] {
                    try_exec(&c, &format!("DROP TABLE IF EXISTS {}.{}", q(k, db), q(k, &format!("{prefix}_{t}")))).await;
                }
            }
        },
    )
    .await;
    let left = scalar(
        &c,
        &format!(
            "SELECT (SELECT count(*) FROM information_schema.TABLES WHERE TABLE_NAME LIKE 'xfer\\_test\\_{sfx}%') + \
             (SELECT count(*) FROM information_schema.SCHEMATA WHERE SCHEMA_NAME LIKE 'xfer\\_test\\_{sfx}%') + \
             (SELECT count(*) FROM information_schema.ROUTINES WHERE ROUTINE_NAME LIKE 'xfer\\_test\\_{sfx}%')"
        ),
    )
    .await;
    assert_eq!(left, "0", "temporary objects left behind");
    let _ = c.close().await;
}

// ---------------------------------------------------------------------------------------
// MongoDB
// ---------------------------------------------------------------------------------------

fn mongo_docs() -> Vec<Document> {
    let ejson = serde_json::json!([
        {
            "_id": 1, "name": "中文 😀", "big": {"$numberLong": "9223372036854775807"},
            "dec": {"$numberDecimal": "12345678901234567890.1234567890"},
            "nested": {"a": [1, 2, {"b": "x, \"y\"\nz"}]}, "at": {"$date": {"$numberLong": "1709214330123"}},
            "nothing": null, "flag": true, "oid": {"$oid": "65e0a1b2c3d4e5f600112233"}
        },
        {"_id": 2, "name": "", "big": {"$numberLong": "-9223372036854775808"}, "small": {"$numberLong": "5"}, "f": 1.5},
        {"_id": 3, "name": "NULL", "only_here": [], "bin": {"$binary": {"base64": "AP8Q", "subType": "00"}}}
    ]);
    ejson
        .as_array()
        .unwrap()
        .iter()
        .map(|v| match Bson::try_from(v.clone()).unwrap() {
            Bson::Document(d) => d,
            _ => unreachable!(),
        })
        .collect()
}

async fn all_docs(client: &mongodb::Client, db: &str, coll: &str) -> Vec<Document> {
    use futures_util::TryStreamExt;
    client
        .database(db)
        .collection::<Document>(coll)
        .find(doc! {})
        .sort(doc! {"_id": 1})
        .await
        .unwrap()
        .try_collect()
        .await
        .unwrap()
}

fn relaxed(docs: &[Document]) -> Vec<serde_json::Value> {
    docs.iter()
        .map(|d| Bson::Document(d.clone()).into_relaxed_extjson())
        .collect()
}

fn mongo_import(path: &Path, db: &str, coll: &str, mode: Mode, on_error: OnError) -> MongoImport {
    let p = preview_of(path);
    let names: Vec<String> = p.columns.iter().map(|c| c.name.clone()).collect();
    MongoImport {
        file: p.spec,
        mapping: names
            .iter()
            .enumerate()
            .map(|(i, n)| FieldMapping {
                source: i,
                target: n.clone(),
                kind: FieldKind::Auto,
            })
            .collect(),
        source_columns: names,
        database: db.into(),
        collection: coll.into(),
        null_text: None,
        date_format: DateFormat::Auto,
        mode,
        on_error,
        error_file: None,
    }
}

#[tokio::test]
async fn mongo_transfer() {
    let Some((cfg, pw)) = mongo_from_env() else {
        eprintln!("TEST_MONGO_URL not set; skipping");
        return;
    };
    let env = env();
    let id = add_connection(&env, cfg, pw).await;
    let conn = match env.state.open_dedicated(&id, None).await.expect("connect") {
        AnyConnection::Document(c) => c,
        _ => panic!("not a document connection"),
    };
    let client = conn.mongo_client().expect("client");
    let db = format!("xfer_test_{}", suffix());
    let dir = env.dir.join("files");
    std::fs::create_dir_all(&dir).unwrap();

    guarded(
        async {
            let docs = mongo_docs();
            client
                .database(&db)
                .collection::<Document>("src")
                .insert_many(docs.clone())
                .await
                .unwrap();
            let src = MongoSource::Collection {
                database: db.clone(),
                collection: "src".into(),
                filter: None,
                sort: None,
                projection: None,
            };
            let export_to = |format: Format, ejson: Ejson, path: &Path| MongoExport {
                source: src.clone(),
                format,
                path: path_str(path),
                ejson,
                csv: None,
            };

            // ---- Canonical Extended JSON: every type comes back exactly.
            for (format, ejson, coll) in [
                (Format::Json, Ejson::Canonical, "json_can"),
                (Format::Jsonl, Ejson::Canonical, "jsonl_can"),
            ] {
                let path = dir.join(format!("{coll}.{}", format.extension()));
                let s = mongo::export(client.clone(), &export_to(format, ejson, &path), &quiet())
                    .await
                    .unwrap();
                assert_eq!(s.rows, 3);
                let s = mongo::import(
                    client.clone(),
                    &mongo_import(&path, &db, coll, Mode::Append, OnError::Rollback),
                    &quiet(),
                )
                .await
                .unwrap();
                assert_eq!(s.rows, 3);
                assert_eq!(all_docs(&client, &db, coll).await, docs, "{coll}");
            }
            // ---- Relaxed: the same values as relaxed JSON (small Int64 may come back Int32).
            for (format, coll) in [(Format::Json, "json_rel"), (Format::Jsonl, "jsonl_rel")] {
                let path = dir.join(format!("{coll}.{}", format.extension()));
                mongo::export(
                    client.clone(),
                    &export_to(format, Ejson::Relaxed, &path),
                    &quiet(),
                )
                .await
                .unwrap();
                mongo::import(
                    client.clone(),
                    &mongo_import(&path, &db, coll, Mode::Append, OnError::Rollback),
                    &quiet(),
                )
                .await
                .unwrap();
                assert_eq!(
                    relaxed(&all_docs(&client, &db, coll).await),
                    relaxed(&docs),
                    "{coll}"
                );
            }
            // ---- CSV: top-level fields as columns, nested values as JSON text.
            let csv = dir.join("docs.csv");
            mongo::export(
                client.clone(),
                &export_to(Format::Csv, Ejson::Relaxed, &csv),
                &quiet(),
            )
            .await
            .unwrap();
            let text_ = std::fs::read_to_string(&csv).unwrap();
            let header = text_.lines().next().unwrap();
            for f in [
                "_id",
                "name",
                "big",
                "dec",
                "nested",
                "at",
                "nothing",
                "flag",
                "oid",
                "small",
                "f",
                "only_here",
                "bin",
            ] {
                assert!(header.split(',').any(|h| h == f), "{f} in {header}");
            }
            mongo::import(
                client.clone(),
                &mongo_import(&csv, &db, "csv", Mode::Append, OnError::Rollback),
                &quiet(),
            )
            .await
            .unwrap();
            let back = all_docs(&client, &db, "csv").await;
            assert_eq!(back.len(), 3);
            assert_eq!(back[0].get("name"), docs[0].get("name"));
            assert_eq!(back[0].get_i64("big").unwrap(), i64::MAX);
            assert_eq!(back[1].get_i64("big").unwrap(), i64::MIN);
            assert_eq!(
                back[0].get_document("nested").unwrap(),
                docs[0].get_document("nested").unwrap()
            );
            assert_eq!(back[1].get_str("name").unwrap(), "");
            assert_eq!(back[2].get_str("name").unwrap(), "NULL");
            assert!(back[0].get_bool("flag").unwrap());
            assert!(
                back[0].get_datetime("at").is_ok(),
                "{:?}",
                back[0].get("at")
            );

            // ---- A query tab's statement.
            let path = dir.join("query.jsonl");
            let req = MongoExport {
                source: MongoSource::Query {
                    database: db.clone(),
                    statement: "db.src.find({_id: {$gte: 2}}).sort({_id: -1})".into(),
                },
                format: Format::Jsonl,
                path: path_str(&path),
                ejson: Ejson::Relaxed,
                csv: None,
            };
            let s = mongo::export(client.clone(), &req, &quiet()).await.unwrap();
            assert_eq!(s.rows, 2);
            assert!(std::fs::read_to_string(&path)
                .unwrap()
                .starts_with("{\"_id\":3"));
            let refused = dir.join("refused.jsonl");
            let req = MongoExport {
                source: MongoSource::Query {
                    database: db.clone(),
                    statement: "db.src.aggregate([{$out: 'elsewhere'}])".into(),
                },
                path: path_str(&refused),
                ..req
            };
            mongo::export(client.clone(), &req, &quiet())
                .await
                .unwrap_err();
            assert!(!refused.exists(), "the failed export removed its file");

            // ---- Modes: upsert, skip, roll back (by _id).
            let jsonl = dir.join("jsonl_can.jsonl");
            let coll = client.database(&db).collection::<Document>("jsonl_can");
            coll.update_one(doc! {"_id": 1}, doc! {"$set": {"name": "changed"}})
                .await
                .unwrap();
            coll.delete_one(doc! {"_id": 2}).await.unwrap();
            let s = mongo::import(
                client.clone(),
                &mongo_import(&jsonl, &db, "jsonl_can", Mode::Upsert, OnError::Rollback),
                &quiet(),
            )
            .await
            .unwrap();
            assert_eq!(s.rows, 3);
            assert_eq!(all_docs(&client, &db, "jsonl_can").await, docs);

            coll.delete_one(doc! {"_id": 1}).await.unwrap();
            let err = mongo::import(
                client.clone(),
                &mongo_import(&jsonl, &db, "jsonl_can", Mode::Append, OnError::Rollback),
                &quiet(),
            )
            .await
            .unwrap_err();
            assert!(err.message.contains("第 2 条"), "{err:?}");
            assert_eq!(
                coll.count_documents(doc! {}).await.unwrap(),
                2,
                "the inserted document was removed again"
            );

            let s = mongo::import(
                client.clone(),
                &mongo_import(&jsonl, &db, "jsonl_can", Mode::Append, OnError::Skip),
                &quiet(),
            )
            .await
            .unwrap();
            assert_eq!((s.rows, s.skipped), (1, 2));
            assert_eq!(all_docs(&client, &db, "jsonl_can").await, docs);
            let errors = std::fs::read_to_string(&s.files[0]).unwrap();
            assert!(
                errors.contains("E11000") || errors.contains("duplicate"),
                "{errors}"
            );

            let s = mongo::import(
                client.clone(),
                &mongo_import(&jsonl, &db, "jsonl_can", Mode::Truncate, OnError::Rollback),
                &quiet(),
            )
            .await
            .unwrap();
            assert_eq!(s.rows, 3);
            assert_eq!(all_docs(&client, &db, "jsonl_can").await, docs);
        },
        async {
            let _ = client.database(&db).drop().await;
        },
    )
    .await;
    let names = client.list_database_names().await.unwrap();
    assert!(!names.contains(&db), "test database left behind");
    let _ = conn.close().await;
}

// ---------------------------------------------------------------------------------------
// Performance (ignored by default)
// ---------------------------------------------------------------------------------------

/// Peak resident memory of this process while `f` runs, sampled with `ps`.
async fn measure<T, F: std::future::Future<Output = T>>(what: &str, f: F) -> T {
    let stop = Arc::new(AtomicBool::new(false));
    let peak = Arc::new(AtomicU64::new(0));
    let sampler = {
        let (stop, peak) = (stop.clone(), peak.clone());
        std::thread::spawn(move || {
            let pid = std::process::id().to_string();
            while !stop.load(Ordering::Relaxed) {
                if let Ok(o) = std::process::Command::new("ps")
                    .args(["-o", "rss=", "-p", &pid])
                    .output()
                {
                    if let Ok(kb) = String::from_utf8_lossy(&o.stdout).trim().parse::<u64>() {
                        peak.fetch_max(kb, Ordering::Relaxed);
                    }
                }
                std::thread::sleep(Duration::from_millis(25));
            }
        })
    };
    let start = Instant::now();
    let r = f.await;
    let elapsed = start.elapsed();
    stop.store(true, Ordering::Relaxed);
    sampler.join().unwrap();
    eprintln!(
        "PERF {what}: {:.2} s, peak RSS {:.1} MiB",
        elapsed.as_secs_f64(),
        peak.load(Ordering::Relaxed) as f64 / 1024.0
    );
    r
}

async fn perf_on(env: &Env, c: &Conn, k: DbKind, database: &str, label: &str) {
    let dir = env.dir.join(format!("perf-{label}"));
    std::fs::create_dir_all(&dir).unwrap();
    let digits = "WITH t(d) AS (SELECT 0 UNION ALL SELECT 1 UNION ALL SELECT 2 UNION ALL SELECT 3 UNION ALL SELECT 4 \
                  UNION ALL SELECT 5 UNION ALL SELECT 6 UNION ALL SELECT 7 UNION ALL SELECT 8 UNION ALL SELECT 9)";
    let gen = |joins: usize| {
        let names = ["a", "b", "c", "d", "e", "f", "g"];
        let num = (0..joins)
            .map(|i| format!("{} * {}.d", 10u64.pow(i as u32), names[i]))
            .collect::<Vec<_>>()
            .join(" + ");
        let from = names[..joins]
            .iter()
            .map(|x| format!("t {x}"))
            .collect::<Vec<_>>()
            .join(", ");
        format!("{digits} SELECT {num} AS id, 'name' AS name, ({num}) * 1.25 AS amount, 'some longer text 中文 😀' AS note FROM {from}")
    };
    for (rows_, joins) in [(100_000u64, 5usize), (1_000_000, 6)] {
        let sql = gen(joins);
        for format in [Format::Csv, Format::Xlsx] {
            let path = dir.join(format!("perf-{rows_}.{}", format.extension()));
            let s = measure(
                &format!("{label} export {rows_} rows → {}", format.extension()),
                async {
                    export::run(
                        c.clone(),
                        k,
                        &Source::Query { sql: sql.clone() },
                        &output(format, &path),
                        &quiet(),
                    )
                    .await
                },
            )
            .await
            .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
            assert_eq!(s.rows, rows_);
            eprintln!(
                "      file {:.1} MiB",
                std::fs::metadata(&path).unwrap().len() as f64 / 1048576.0
            );
            if !(rows_ == 100_000 && format == Format::Csv) {
                std::fs::remove_file(&path).unwrap();
            }
        }
    }
    // 100k-row CSV import into a new table.
    let csv = dir.join("perf-100000.csv");
    let t = format!("xfer_test_{}_perf", suffix());
    let p = preview_of(&csv);
    let mut req = import_request(
        &csv,
        &table_ref(k, database, &t),
        Mode::Append,
        OnError::Rollback,
    );
    req.create = Some(NewTable {
        columns: p
            .columns
            .iter()
            .map(|col| NewColumn {
                name: col.name.clone(),
                type_name: infer::type_name_for(k, col.inferred, p.sampled_all),
            })
            .collect(),
        primary_key: vec!["id".into()],
    });
    let r = measure(
        &format!("{label} import 100000 CSV rows"),
        import::run(c.clone(), k, &req, &quiet()),
    )
    .await;
    let _ = c
        .execute(&format!("DROP TABLE IF EXISTS {}", q(k, &t)), 10)
        .await;
    assert_eq!(r.unwrap().rows, 100_000);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn perf_transfer() {
    let env = env();
    let db = env.dir.join("perf.sqlite");
    rusqlite::Connection::open(&db).unwrap();
    let mut cfg = config(DbKind::Sqlite);
    cfg.file_path = Some(path_str(&db));
    let id = add_connection(&env, cfg, None).await;
    let c = open(&env, &id, None).await;
    perf_on(&env, &c, DbKind::Sqlite, "main", "SQLite").await;
    let _ = c.close().await;
    if let Some((cfg, pw)) = pg_from_env() {
        let database = cfg.database.clone().unwrap_or_default();
        let id = add_connection(&env, cfg, pw).await;
        let c = open(&env, &id, Some(&database)).await;
        perf_on(&env, &c, DbKind::Postgres, &database, "PostgreSQL").await;
        let _ = c.close().await;
    }
    if let Some((cfg, pw)) = mysql_from("TEST_MYSQL_URL") {
        let database = cfg.database.clone().unwrap_or_default();
        let id = add_connection(&env, cfg, pw).await;
        let c = open(&env, &id, Some(&database)).await;
        perf_on(&env, &c, DbKind::Mysql, &database, "MySQL").await;
        let _ = c.close().await;
    }
}

// ---------------------------------------------------------------------------------------
// Encodings: the whole file decides, before anything is written
// ---------------------------------------------------------------------------------------

/// What a file must do: be read with these names in the last rows, or be refused.
#[derive(Clone, Copy)]
enum Want {
    /// The last names, and what the summary says about the encoding (none for UTF-8).
    Reads(&'static [&'static str], Option<&'static str>),
    /// Too few characters to be sure: the user looks at these words first. Then the last names.
    Asks(&'static [&'static str], &'static [&'static str]),
    /// Part of the message, and of the hint.
    Refused(&'static str, &'static str),
}

const GBK: &str = "GBK / GB18030";

/// The files as names and what they must do. Each is `pad` rows of English, then `names`.
fn encoded_files() -> Vec<(&'static str, Vec<Vec<u8>>, Want)> {
    use encoding_rs::{BIG5, EUC_KR, GBK as G, UTF_8 as U};
    let e = |enc: &'static encoding_rs::Encoding, names: &[&str]| -> Vec<Vec<u8>> {
        names.iter().map(|n| enc.encode(n).0.into_owned()).collect()
    };
    const ZH: &[&str] = &["张三，订单已经发货", "李四，住在上海浦东新区", "王小明，请重新填写收货地址和电话", "女"];
    const PT: &[&str] = &["Informações"];
    const SEX: &[&str] = &["男", "女", "女", "女", "女", "男"];
    const CITY: &[&str] = &["北京", "北京"];
    const TW: &[&str] = &["資料庫的連線設定已經變更", "請重新整理後再試一次", "客戶編號與訂單金額"];
    const KO: &[&str] = &["데이터베이스 연결 설정이 변경되었습니다", "고객 번호와 주문 금액은 그대로 유지됩니다"];
    let mut mixed = e(U, ZH);
    mixed.push(vec![0x00, 0x9F, 0xE4, 0x12, 0xC3, 0xFF, 0x41, 0x80, 0xB1, 0x99]);
    let mut mixed_gbk = e(G, ZH);
    mixed_gbk.push(vec![0x9F, 0xFF, 0x41, 0x80, 0xFF, 0x99]);
    vec![
        ("gbk", e(G, ZH), Want::Reads(ZH, Some(GBK))),
        ("gbk_sex", e(G, SEX), Want::Asks(SEX, &["男", "女"])),
        ("gbk_city", e(G, CITY), Want::Asks(CITY, &["北京"])),
        ("portuguese", e(encoding_rs::WINDOWS_1252, PT), Want::Asks(&["Informa珲es"], &["Informa珲es"])),
        ("utf8", e(U, ZH), Want::Reads(ZH, None)),
        ("english", e(U, &["Ann", "Bob"]), Want::Reads(&["Ann", "Bob"], None)),
        ("big5", e(BIG5, TW), Want::Refused("认不出文件的编码", "请选好文件的编码")),
        ("euckr", e(EUC_KR, KO), Want::Refused("认不出文件的编码", "请选好文件的编码")),
        ("mixed", mixed, Want::Refused("文件是 UTF-8，但第", "重新导出")),
        ("mixed_gbk", mixed_gbk, Want::Refused("认不出文件的编码", "请选好文件的编码")),
    ]
}

/// `pad` English rows (id from 1), then one per name, in the file format of `ext`.
fn encoded_file(ext: &str, table: &str, pad: usize, names: &[Vec<u8>]) -> Vec<u8> {
    let mut out = Vec::new();
    if ext == "csv" {
        out.extend_from_slice(b"id,name\r\n");
    }
    let filler = (0..pad).map(|_| b"plain English text".to_vec());
    for (i, n) in filler.chain(names.iter().cloned()).enumerate() {
        let id = i + 1;
        let (a, z) = match ext {
            "csv" => (format!("{id},\""), "\"\r\n".to_owned()),
            "jsonl" => (format!("{{\"id\": {id}, \"name\": \""), "\"}\n".to_owned()),
            _ => (format!("INSERT INTO {table} VALUES ({id}, '"), "');\n".to_owned()),
        };
        out.extend_from_slice(a.as_bytes());
        out.extend_from_slice(&n);
        out.extend_from_slice(z.as_bytes());
    }
    out
}

/// Runs or imports `path` into `t`, which holds one row; `encoding`: chosen by the user.
async fn take_file(c: &Conn, k: DbKind, t: &TableRef, path: &Path, encoding: Option<&str>, mode: Mode) -> DbResult<Summary> {
    if path.extension().is_some_and(|e| e == "sql") {
        let req = SqlFileRequest { path: path_str(path), encoding: encoding.map(Into::into), skip_errors: true, ask_encoding: true };
        return sqlfile::run(c.clone(), k, &req, &quiet()).await;
    }
    let mut spec = file_spec(path);
    spec.encoding = encoding.map(Into::into);
    let p = source::preview(spec, DateFormat::Auto, true).unwrap();
    let names: Vec<String> = p.columns.iter().map(|c| c.name.clone()).collect();
    let mut req = import_request(path, t, mode, OnError::Skip);
    (req.file, req.source_columns) = (p.spec, names);
    import::run(c.clone(), k, &req, &quiet()).await
}

async fn encodings(c: &Conn, k: DbKind, database: &str, name: &str, dir: &Path) {
    let t = table_ref(k, database, name);
    let full = match &t.schema {
        Some(s) if k != DbKind::Sqlite => format!("{}.{}", q(k, s), q(k, name)),
        _ => q(k, name),
    };
    exec(c, &format!("CREATE TABLE {full} (id int PRIMARY KEY, name varchar(200))")).await;
    let reset = || async { exec(c, &format!("DELETE FROM {full}")).await; exec(c, &format!("INSERT INTO {full} VALUES (-1, 'kept')")).await; };
    let table = |c: Conn| { let sql = format!("SELECT name FROM {full} ORDER BY id"); async move { rows(&c, &sql).await } };

    // English for 80 KB and more, so the start of the file says nothing; and from the first row.
    // Between: within the first 64 KB, but below the rows the preview shows.
    for pad in [3000usize, 200, 0] {
        for (what, names, want) in encoded_files() {
            for ext in ["sql", "csv", "jsonl"] {
                if what.starts_with("mixed") && ext == "jsonl" {
                    continue; // (control characters, no JSON)
                }
                if pad == 0 && ext != "sql" && matches!(want, Want::Refused(..)) {
                    continue; // (the preview showed it: below)
                }
                let at = format!("{what}.{ext} after {pad}");
                let path = dir.join(format!("{what}-{pad}.{ext}"));
                std::fs::write(&path, encoded_file(ext, &full, pad, &names)).unwrap();
                reset().await;
                let r = take_file(c, k, &t, &path, None, if ext == "sql" { Mode::Append } else { Mode::Truncate }).await;
                let now = table(c.clone()).await;
                let want = match want {
                    Want::Asks(names, _) if pad == 0 && ext != "sql" => Want::Reads(names, Some(GBK)), // (seen in the preview)
                    w => w,
                };
                match want {
                    Want::Asks(names, words) => {
                        let e = r.expect_err(&at);
                        assert_eq!(e.code.as_deref(), Some("FILE_ENCODING_CONFIRM"), "{at}: {e:?}");
                        assert_eq!(e.data.as_deref(), Some(&serde_json::json!({ "samples": words, "utf8": null })), "{at}");
                        assert_eq!(now, [[text("kept")]], "{at}");
                        // The user said the words are right.
                        let s = take_file(c, k, &t, &path, Some("gb18030"), Mode::Append).await.unwrap();
                        assert_eq!((s.rows, s.skipped), ((pad + names.len()) as u64, 0), "{at}");
                        let now = table(c.clone()).await;
                        let last: Vec<Vec<Cell>> = names.iter().map(|n| vec![text(n)]).collect();
                        assert_eq!(&now[now.len() - names.len()..], last, "{at}");
                        if ext == "sql" {
                            // Nobody to ask (a scheduled task): read the same way, and it says so.
                            reset().await;
                            let req = SqlFileRequest { path: path_str(&path), encoding: None, skip_errors: false, ask_encoding: false };
                            let s = sqlfile::run(c.clone(), k, &req, &quiet()).await.unwrap();
                            assert!(s.notes.iter().any(|n| n.contains(GBK)), "{at}: {:?}", s.notes);
                            assert_eq!(&table(c.clone()).await[1 + pad..], last, "{at}");
                        }
                    }
                    Want::Reads(names, read_as) => {
                        let s = r.unwrap_or_else(|e| panic!("{at}: {e:?}"));
                        assert_eq!((s.rows, s.skipped), ((pad + names.len()) as u64, 0), "{at}");
                        let last: Vec<Vec<Cell>> = names.iter().map(|n| vec![text(n)]).collect();
                        assert_eq!(&now[now.len() - names.len()..], last, "{at}");
                        let said = s.notes.iter().any(|n| n.contains("读取"));
                        assert_eq!(said, read_as.is_some(), "{at}: {:?}", s.notes);
                        assert!(read_as.is_none_or(|e| s.notes.iter().any(|n| n.contains(e))), "{at}: {:?}", s.notes);
                    }
                    Want::Refused(message, hint) => {
                        let e = r.expect_err(&at);
                        assert_eq!(e.code.as_deref(), Some("FILE_ENCODING"), "{at}: {e:?}");
                        let line = pad + 1 + usize::from(ext == "csv") + if what == "mixed" { 4 } else { 0 };
                        assert!(e.message.contains(message) && e.message.contains(&format!("第 {line} 行")) && e.message.contains("什么都没有写入"), "{at}: {e:?}");
                        let h = e.hint.unwrap_or_default();
                        assert!(h.contains(hint) && h.contains("--hex-blob") == (ext == "sql"), "{at}: {h}");
                        // Not one row more, and the one that was there (import: "empty first").
                        assert_eq!(now, [[text("kept")]], "{at}");
                    }
                }
            }
        }
    }

    // A UTF-8 character right across the 64 KB mark (each of its places), and one cut off at the
    // end of the file.
    let zh = "数据".as_bytes().to_vec();
    for ext in ["sql", "csv", "jsonl"] {
        for shift in 0..4usize {
            // (Too long for the column in a comment and in a key that isn't imported.)
            let body = match ext {
                "sql" => [&b"-- "[..], &vec![b'x'; 65_536 - 3 - shift], &zh, b"\n", &encoded_file(ext, &full, 0, std::slice::from_ref(&zh))].concat(),
                "csv" => {
                    let mut b = encoded_file(ext, &full, 1600, &[]);
                    let fill = (65_536 - shift).checked_sub(b.len() + 8).unwrap();
                    b.extend_from_slice(b"900000,\"");
                    b.extend(std::iter::repeat_n(b'x', fill % 100));
                    // Rows of a fixed length up to the mark.
                    let mut id = 900_001;
                    while b.len() < 65_536 - shift {
                        let left = 65_536 - shift - b.len();
                        let n = left.min(109).saturating_sub(10);
                        if left < 20 { b.extend(std::iter::repeat_n(b'y', left)); break; }
                        b.extend_from_slice(format!("\"\n{id},\"").as_bytes());
                        b.extend(std::iter::repeat_n(b'z', n.min(left - 10)));
                        id += 1;
                    }
                    [&b[..], &zh, b"\"\n"].concat()
                }
                _ => [&b"{\"id\": 1, \"other\": \""[..], &vec![b'x'; 65_536 - 20 - shift], &zh, "\", \"name\": \"数据\"}\n".as_bytes()].concat(),
            };
            assert_eq!(&body[65_536 - shift..][..3], &zh[..3], "{ext} {shift}");
            let path = dir.join(format!("edge-{shift}.{ext}"));
            std::fs::write(&path, body).unwrap();
            reset().await;
            let r = if ext == "jsonl" {
                let mut req = import_request(&path, &t, Mode::Append, OnError::Skip);
                req.mapping.retain(|m| m.target != "other");
                import::run(c.clone(), k, &req, &quiet()).await
            } else {
                take_file(c, k, &t, &path, None, Mode::Append).await
            };
            let s = r.unwrap_or_else(|e| panic!("{ext} {shift}: {e:?}"));
            assert_eq!(s.skipped, 0, "{ext} {shift}: {s:?}");
            let now = table(c.clone()).await;
            assert!(matches!(&now.last().unwrap()[0], Cell::Text(s) if s.ends_with("数据")), "{ext} {shift}");
        }
    }
    for (enc, label) in [(encoding_rs::UTF_8, "UTF-8"), (encoding_rs::GBK, GBK)] {
        for ext in ["sql", "csv", "jsonl"] {
            let names: Vec<Vec<u8>> = ["张三", "李四", "王五住在上海"].iter().map(|n| enc.encode(n).0.into_owned()).collect();
            let mut body = encoded_file(ext, &full, 3000, &names);
            let tail = enc.encode("海").0;
            let at = body.windows(tail.len()).rposition(|w| w == &tail[..]).unwrap();
            body.truncate(at + tail.len() - 1);
            let path = dir.join(format!("cut.{ext}"));
            std::fs::write(&path, body).unwrap();
            reset().await;
            let e = take_file(c, k, &t, &path, None, Mode::Append).await.unwrap_err();
            assert!(e.message.contains("断开") && e.message.contains(label), "{ext} {label}: {e:?}");
            assert_eq!(table(c.clone()).await, [[text("kept")]], "{ext} {label}");
        }
    }

    // The user's choice counts, and a file that isn't in it is refused as well.
    let big5: Vec<Vec<u8>> = vec![encoding_rs::BIG5.encode("資料庫").0.into_owned()];
    for ext in ["sql", "csv", "jsonl"] {
        let path = dir.join(format!("chosen.{ext}"));
        std::fs::write(&path, encoded_file(ext, &full, 3000, &big5)).unwrap();
        for wrong in ["utf-8", "shift_jis"] {
            reset().await;
            let e = take_file(c, k, &t, &path, Some(wrong), Mode::Append).await;
            // (Any pair of bytes may be something in Shift_JIS: then it is what the user asked for.)
            if wrong == "utf-8" {
                let e = e.unwrap_err();
                assert!(e.message.contains("按 UTF-8 读不出"), "{e:?}");
                assert_eq!(table(c.clone()).await, [[text("kept")]], "{ext}");
            }
        }
        reset().await;
        let s = take_file(c, k, &t, &path, Some("big5"), Mode::Append).await.unwrap();
        assert!(s.notes.iter().any(|n| n.contains("Big5")), "{:?}", s.notes);
        assert_eq!(table(c.clone()).await.last().unwrap()[0], text("資料庫"), "{ext}");
    }
    exec(c, &format!("DROP TABLE {full}")).await;
}

#[tokio::test]
async fn sqlite_file_encodings() {
    let env = env();
    let mut cfg = config(DbKind::Sqlite);
    let file = env.dir.join("enc.sqlite");
    std::fs::write(&file, b"").unwrap();
    cfg.file_path = Some(path_str(&file));
    let id = add_connection(&env, cfg, None).await;
    let c = open(&env, &id, None).await;
    encodings(&c, DbKind::Sqlite, "main", "enc", &env.dir).await;

    // What the preview showed counts when all of the file can be read that way: Windows-1252, and
    // Traditional Chinese in GBK (no file decides on that alone).
    let t = table_ref(DbKind::Sqlite, "main", "seen");
    exec(&c, "CREATE TABLE seen (id int PRIMARY KEY, name text)").await;
    for (enc, name, note) in [
        (encoding_rs::WINDOWS_1252, "déjà vu, señor Muñoz", "Windows-1252"),
        (encoding_rs::GBK, "資料庫的連線設定已經變更，請重新整理後再試一次", GBK),
    ] {
        let path = env.dir.join("seen.csv");
        std::fs::write(&path, encoded_file("csv", "", 3, &[enc.encode(name).0.into_owned()])).unwrap();
        let s = take_file(&c, DbKind::Sqlite, &t, &path, None, Mode::Truncate).await.unwrap();
        assert!(s.notes.iter().any(|n| n.contains(note)), "{:?}", s.notes);
        assert_eq!(rows(&c, "SELECT name FROM seen ORDER BY id DESC LIMIT 1").await, [[text(name)]]);
    }
    // Binary data at the start, UTF-8 text further down: refused, never read as Windows-1252.
    let mut names: Vec<Vec<u8>> = vec![vec![0x9F, 0xFF, 0x41, 0x80]];
    names.extend((0..2000).map(|_| "张三".as_bytes().to_vec()));
    let path = env.dir.join("late.csv");
    let mut all = encoded_file("csv", "", 0, &names[..1]);
    all.extend(encoded_file("csv", "", 3000, &names[1..]).split_off(9));
    std::fs::write(&path, all).unwrap();
    exec(&c, "DELETE FROM seen").await;
    assert_eq!(preview_of(&path).spec.encoding.as_deref(), Some("windows-1252"));
    let e = take_file(&c, DbKind::Sqlite, &t, &path, None, Mode::Append).await.unwrap_err();
    assert!(e.message.contains("文件是 UTF-8，但第 2 行"), "{e:?}");
    assert_eq!(scalar(&c, "SELECT count(*) FROM seen").await, "0");

    // Names of columns read in the wrong encoding: not imported under them, nothing is created.
    let path = env.dir.join("names.csv");
    let mut all = encoding_rs::GBK.encode("id,女\r\n").0.into_owned();
    all.extend(encoded_file("csv", "", 3000, &[encoding_rs::GBK.encode("男").0.into_owned()]).split_off(9));
    std::fs::write(&path, all).unwrap();
    let mut req = import_request(&path, &table_ref(DbKind::Sqlite, "main", "made"), Mode::Append, OnError::Skip);
    assert_eq!(req.source_columns[1], "Ů");
    req.create = Some(NewTable {
        columns: req.source_columns.iter().map(|n| NewColumn { name: n.clone(), type_name: "TEXT".into() }).collect(),
        primary_key: vec![],
    });
    let e = import::run(c.clone(), DbKind::Sqlite, &req, &quiet()).await.unwrap_err();
    assert!(e.message.contains("预览是按 UTF-8 读的") && e.message.contains(GBK), "{e:?}");
    assert_eq!(scalar(&c, "SELECT count(*) FROM sqlite_master WHERE name = 'made'").await, "0");
    let _ = c.close().await;
}

/// A large GBK file in which a name happens to look like UTF-8, and one with a line of real UTF-8
/// in it: the user looks at just those places, then it is imported. Nobody to ask: GBK.
#[tokio::test]
async fn sqlite_large_gbk_file_with_doubtful_places() {
    let env = env();
    let mut cfg = config(DbKind::Sqlite);
    let file = env.dir.join("large.sqlite");
    std::fs::write(&file, b"").unwrap();
    cfg.file_path = Some(path_str(&file));
    let id = add_connection(&env, cfg, None).await;
    let c = open(&env, &id, None).await;
    let t = table_ref(DbKind::Sqlite, "main", "large");
    exec(&c, "CREATE TABLE large (id int PRIMARY KEY, name text)").await;
    const ROWS: usize = 200_000;
    let gbk = |s: &str| encoding_rs::GBK.encode(s).0.into_owned();
    // Every row another one: characters of GB2312 from its number.
    let word = |i: usize| [0xB0 + (i % 39) as u8, 0xA1 + (i / 39 % 94) as u8, 0xB0 + (i / 3666 % 39) as u8, 0xA1 + (i % 94) as u8];
    let body = |ext: &str, utf8: bool| {
        let mut b = if ext == "csv" { b"id,name\n".to_vec() } else { Vec::new() };
        let mut row = |i: usize, name: &[u8]| {
            let (a, z) = match ext {
                "csv" => (format!("{i},"), "\n"),
                _ if i % 500 == 1 => (format!("INSERT INTO large VALUES ({i}, '"), if i == ROWS + 1 { "');\n" } else { "'),\n" }),
                _ => (format!("({i}, '"), if i.is_multiple_of(500) || i == ROWS + 2 { "');\n" } else { "'),\n" }),
            };
            b.extend_from_slice(a.as_bytes());
            b.extend_from_slice(name);
            b.extend_from_slice(z.as_bytes());
        };
        for i in 1..=ROWS {
            row(i, &word(i));
        }
        row(ROWS + 1, &if utf8 { "名称".as_bytes().to_vec() } else { gbk("陳禕") });
        b
    };
    for ext in ["sql", "csv"] {
        for (utf8, shown) in [(false, "陳禕"), (true, "鍚嶇О")] {
            let path = env.dir.join(format!("large.{ext}"));
            std::fs::write(&path, body(ext, utf8)).unwrap();
            exec(&c, "DELETE FROM large").await;
            let e = take_file(&c, DbKind::Sqlite, &t, &path, None, Mode::Append).await.unwrap_err();
            assert_eq!(e.code.as_deref(), Some("FILE_ENCODING_CONFIRM"), "{ext}: {e:?}");
            assert_eq!(e.data.as_deref(), Some(&serde_json::json!({ "samples": [shown], "nearly": true, "times": 1 })), "{ext}");
            assert_eq!(scalar(&c, "SELECT count(*) FROM large").await, "0");
            let last = || scalar(&c, "SELECT count(*) || ' ' || (SELECT name FROM large ORDER BY id DESC LIMIT 1) FROM large");
            let all = format!("{} {shown}", ROWS + 1);
            take_file(&c, DbKind::Sqlite, &t, &path, Some("gb18030"), Mode::Append).await.unwrap();
            assert_eq!(last().await, all, "{ext}");
            if ext == "sql" {
                exec(&c, "DELETE FROM large").await;
                let req = SqlFileRequest { path: path_str(&path), encoding: None, skip_errors: false, ask_encoding: false };
                let s = sqlfile::run(c.clone(), DbKind::Sqlite, &req, &quiet()).await.unwrap();
                assert!(s.notes.iter().any(|n| n.contains(GBK)), "{:?}", s.notes);
                assert_eq!(last().await, all);
            }
        }
    }
    // The line of UTF-8 a hundred times: the user is told so; nobody to ask: refused.
    let path = env.dir.join("repeated.sql");
    let mut file = body("sql", false);
    file.extend("INSERT INTO large VALUES (-1, '名称');\n".repeat(100).bytes());
    std::fs::write(&path, file).unwrap();
    exec(&c, "DELETE FROM large").await;
    let e = take_file(&c, DbKind::Sqlite, &t, &path, None, Mode::Append).await.unwrap_err();
    assert_eq!(e.data.as_deref(), Some(&serde_json::json!({ "samples": ["陳禕", "鍚嶇О"], "nearly": true, "times": 101 })));
    let req = SqlFileRequest { path: path_str(&path), encoding: None, skip_errors: false, ask_encoding: false };
    let e = sqlfile::run(c.clone(), DbKind::Sqlite, &req, &quiet()).await.unwrap_err();
    assert!(e.message.contains("文件是 UTF-8，但第 1 行"), "{e:?}");
    assert_eq!(scalar(&c, "SELECT count(*) FROM large").await, "0");
    let _ = c.close().await;
}

#[tokio::test]
async fn server_file_encodings() {
    for (k, cfg) in [(DbKind::Postgres, pg_from_env()), (DbKind::Mysql, mysql_from("TEST_MYSQL_URL"))] {
        let Some((cfg, pw)) = cfg else {
            eprintln!("{k:?}: no test server; skipping");
            continue;
        };
        let env = env();
        let database = cfg.database.clone().unwrap_or_default();
        let id = add_connection(&env, cfg, pw).await;
        let c = open(&env, &id, None).await;
        let name = format!("win_enc_{}", suffix());
        let drop = format!("DROP TABLE IF EXISTS {}", q(k, &name));
        let _ = try_exec(&c, "SET search_path = public").await;
        guarded(encodings(&c, k, &database, &name, &env.dir), async { try_exec(&c, &drop).await }).await;
        let _ = c.close().await;
    }
}

#[tokio::test]
async fn mongo_file_encodings() {
    let Some((cfg, pw)) = mongo_from_env() else {
        eprintln!("TEST_MONGO_URL not set; skipping");
        return;
    };
    let env = env();
    let id = add_connection(&env, cfg, pw).await;
    let AnyConnection::Document(conn) = env.state.open_dedicated(&id, None).await.expect("connect") else {
        panic!("not a document connection")
    };
    let client = conn.mongo_client().expect("client");
    let db = format!("win_enc_{}", suffix());
    guarded(
        async {
            for (what, names, want) in encoded_files() {
                for ext in ["jsonl", "json", "csv"] {
                    if what.starts_with("mixed") && ext != "csv" {
                        continue;
                    }
                    let path = env.dir.join(format!("{what}.{ext}"));
                    let body = match ext {
                        "json" => {
                            let lines = encoded_file("jsonl", "", 3000, &names);
                            let mut b = vec![b'['];
                            for (i, l) in lines.split(|b| *b == b'\n').filter(|l| !l.is_empty()).enumerate() {
                                if i > 0 {
                                    b.extend_from_slice(b",\n");
                                }
                                b.extend_from_slice(l);
                            }
                            b.push(b']');
                            b
                        }
                        _ => encoded_file(ext, "", 3000, &names),
                    };
                    std::fs::write(&path, body).unwrap();
                    let coll = client.database(&db).collection::<Document>("c");
                    coll.delete_many(doc! {}).await.unwrap();
                    coll.insert_one(doc! {"_id": 1, "name": "kept"}).await.unwrap();
                    let r = mongo::import(client.clone(), &mongo_import(&path, &db, "c", Mode::Truncate, OnError::Skip), &quiet()).await;
                    let now = all_docs(&client, &db, "c").await;
                    let at = format!("{what}.{ext}");
                    match want {
                        Want::Reads(names, read_as) => {
                            let s = r.unwrap_or_else(|e| panic!("{at}: {e:?}"));
                            assert_eq!(now.len(), 3000 + names.len(), "{at}");
                            for n in names {
                                assert!(now.iter().any(|d| d.get_str("name") == Ok(n)), "{at}: {n}");
                            }
                            assert!(now.iter().all(|d| !d.get_str("name").unwrap().contains('\u{FFFD}')), "{at}");
                            assert_eq!(s.notes.iter().any(|n| n.contains(GBK)), read_as.is_some(), "{at}: {:?}", s.notes);
                        }
                        Want::Asks(_, words) => {
                            let e = r.expect_err(&at);
                            assert_eq!(e.code.as_deref(), Some("FILE_ENCODING_CONFIRM"), "{at}: {e:?}");
                            assert_eq!(e.data.unwrap()["samples"], serde_json::json!(words), "{at}");
                            assert_eq!(now, [doc! {"_id": 1, "name": "kept"}], "{at}");
                        }
                        Want::Refused(message, _) => {
                            let e = r.expect_err(&at);
                            assert!(e.message.contains(message), "{at}: {e:?}");
                            assert_eq!(now, [doc! {"_id": 1, "name": "kept"}], "{at}");
                        }
                    }
                }
            }
        },
        async {
            let _ = client.database(&db).drop().await;
        },
    )
    .await;
}

/// The time the check takes on a large SQL file:
/// `DBC_BIG_SQL_MB=1024 cargo test --release --test transfer perf_encoding -- --ignored --nocapture`.
#[tokio::test]
#[ignore]
async fn perf_encoding_check() {
    use db_client_lib::transfer::encoding::{settle, Pick};
    let mb: usize = std::env::var("DBC_BIG_SQL_MB").ok().and_then(|v| v.parse().ok()).unwrap_or(1024);
    let env = env();
    for (what, enc) in [("English", None), ("Chinese UTF-8", Some(encoding_rs::UTF_8)), ("Chinese GBK", Some(encoding_rs::GBK))] {
        let name = enc.map_or(b"plain English text, nothing else".to_vec(), |e| e.encode("李四，住在上海市浦东新区世纪大道").0.into_owned());
        let part = encoded_file("sql", "customers", 100, &vec![name; 900]);
        let path = env.dir.join("big.sql");
        {
            use std::io::Write;
            let mut f = std::io::BufWriter::new(std::fs::File::create(&path).unwrap());
            for _ in 0..(mb * 1024 * 1024).div_ceil(part.len()) {
                f.write_all(&part).unwrap();
            }
        }
        let size = std::fs::metadata(&path).unwrap().len();
        for round in 1..=3 {
            let t = Instant::now();
            let e = settle(&path, Pick::Auto, true, false, &quiet()).await.unwrap();
            eprintln!("{what}: {:.2} GB as {} in {:.0} ms (round {round})", size as f64 / 1e9, e.name(), t.elapsed().as_secs_f64() * 1000.0);
        }
    }
}
