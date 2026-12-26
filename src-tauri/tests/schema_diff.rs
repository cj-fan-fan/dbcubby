//! Structure comparison and sync against real databases, through the functions the commands
//! run (`commands::schema_diff::{compare_in, script_by_id, apply_in}`):
//!
//! - a database compared with itself, and with the same DDL built a second time: no
//!   differences;
//! - a database dumped with the app's own 导出 SQL and loaded into an empty one: no
//!   differences (SQLite: a copy of `examples/sample.sqlite`, which is checked unchanged);
//! - a target with many kinds of differences synchronized from the source: compared again,
//!   no differences, and the rows of the changed tables are still there;
//! - PostgreSQL: a script failing in the middle rolls back as a whole;
//! - MySQL: a script failing in the middle reports what ran, what failed, what did not run;
//! - structure snapshots: saved and compared at once with the live database, with another
//!   snapshot, exported and imported, the fixed sample of format version 1
//!   (`tests/fixtures/schema_snapshot_v1.json`), restored onto a changed database, saved
//!   automatically before a sync (and not when the setting is off);
//! - `.sql` files: the app's own 导出 SQL of a database compared with that database (no
//!   differences), PostgreSQL also through a temporary schema, a pg_dump / mysqldump style
//!   file; the temporary database / schema is gone after success, an error and a cancel;
//!   a production connection cannot run a file.
//!
//! SQLite always runs. PostgreSQL runs with `TEST_PG_URL` (schemas `sd_test_<random>_…`, a
//! database for the dump), MySQL with `TEST_MYSQL_ROOT_URL` (databases `sd_test_<random>_…`).
//! Everything is dropped at the end, also when an assertion fails.
//!
//! `perf_*` (ignored) compare two copies of 500 tables and print the time:
//! `cargo test --release --test schema_diff perf -- --ignored --nocapture`.
// Tests start their own tasks and threads, outside any agent call (no language scope to keep).
#![allow(clippy::disallowed_methods)]

use std::panic::AssertUnwindSafe;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use futures_util::FutureExt;

use db_client_lib::commands::schema_diff::{
    apply_in, compare_in, script_by_id, ApplyRequest, SchemaDiffs,
};
use db_client_lib::commands::schema_snapshot::{save_live, sql_snapshot, SqlLoad};
use db_client_lib::design::apply::StepStatus;
use db_client_lib::drivers::{AnyConnection, DbKind, RelationalConnection};
use db_client_lib::schema_diff::compare as schema_diff_compare;
use db_client_lib::schema_diff::model::*;
use db_client_lib::schema_diff::sqlfile::temp_name;
use db_client_lib::ssh::known_hosts::KnownHosts;
use db_client_lib::ssh::SshEnv;
use db_client_lib::state::AppState;
use db_client_lib::store::config::{ConfigStore, ConnectionConfig, Environment, SslMode};
use db_client_lib::store::favorites::Favorites;
use db_client_lib::store::history::History;
use db_client_lib::store::schema_snapshots::{self, SnapshotMeta, SnapshotStore};
use db_client_lib::store::secrets::Secrets;
use db_client_lib::store::settings::AppSettings;
use db_client_lib::store::settings::Settings;
use db_client_lib::transfer::dump::{self, Content, DumpRequest};
use db_client_lib::transfer::job::Job;
use db_client_lib::transfer::sqlfile::{self, SqlFileRequest};
use db_client_lib::value::Cell;

struct Env {
    state: AppState,
    diffs: SchemaDiffs,
    dir: PathBuf,
}

impl Drop for Env {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn env() -> Env {
    let dir = std::env::temp_dir().join(format!("dbclient-sd-{}", uuid::Uuid::new_v4()));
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
        diffs: SchemaDiffs::default(),
        dir,
    }
}

fn config(kind: DbKind) -> ConnectionConfig {
    ConnectionConfig {
        id: String::new(),
        name: format!("{kind:?} schema diff test"),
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
    Some((
        cfg,
        parsed
            .get_password()
            .map(|p| String::from_utf8_lossy(p).into_owned()),
    ))
}

fn mysql_from(var: &str) -> Option<(ConnectionConfig, Option<String>)> {
    let url = std::env::var(var).ok().filter(|u| !u.is_empty())?;
    let (base, _) = url.split_once('?').unwrap_or((&url, ""));
    let opts = mysql_async::Opts::from_url(base).expect(var);
    let mut cfg = config(DbKind::Mysql);
    cfg.host = Some(opts.ip_or_hostname().to_owned());
    cfg.port = Some(opts.tcp_port());
    cfg.user = opts.user().map(str::to_owned);
    cfg.database = Some(opts.db_name().unwrap_or("dbclient").to_owned());
    Some((cfg, opts.pass().map(str::to_owned)))
}

async fn add(env: &Env, cfg: ConnectionConfig, pw: Option<String>) -> String {
    let id = env.state.store.upsert(cfg).await.unwrap().id;
    if let Some(pw) = pw {
        env.state.remember_password(&id, pw).await;
    }
    id
}

fn suffix() -> String {
    uuid::Uuid::new_v4().simple().to_string()[..8].to_owned()
}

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

async fn exec_all(c: &Conn, stmts: &[String]) {
    for s in stmts {
        exec(c, s).await;
    }
}

async fn rows(c: &Conn, sql: &str) -> Vec<Vec<Cell>> {
    match c.execute(sql, 1_000_000).await {
        Ok(mut r) => r.pop().map(|r| r.rows).unwrap_or_default(),
        Err(e) => panic!("{sql}\n→ {e:?}"),
    }
}

fn side(conn: &str, db: &str, schema: Option<&str>) -> Side {
    Side::live(conn, db, schema)
}

fn differences(r: &DiffResult) -> Vec<String> {
    r.objects
        .iter()
        .filter(|o| o.status != Status::Same)
        .map(|o| {
            format!(
                "{} {:?}: {}",
                o.key,
                o.status,
                o.changes
                    .iter()
                    .map(|c| c.text.as_str())
                    .collect::<Vec<_>>()
                    .join("; ")
            )
        })
        .collect()
}

async fn compare(env: &Env, s: Side, t: Side) -> DiffResult {
    compare_in(
        &env.state,
        &env.diffs,
        s,
        t,
        DiffOptions::default(),
        Vec::new(),
    )
    .await
    .expect("compare")
}

async fn assert_same(env: &Env, s: Side, t: Side, what: &str) -> DiffResult {
    let r = compare(env, s, t).await;
    let d = differences(&r);
    assert!(
        d.is_empty(),
        "{what}: expected no differences, got\n{}",
        d.join("\n")
    );
    assert!(!r.objects.is_empty(), "{what}: nothing compared");
    r
}

/// Every syncable object that differs.
fn all_differences(r: &DiffResult) -> Selection {
    Selection {
        objects: r
            .objects
            .iter()
            .filter(|o| o.status != Status::Same && o.syncable)
            .map(|o| o.key.clone())
            .collect(),
        ..Default::default()
    }
}

/// Syncs everything (the rename marked), checks the script and that nothing is left.
async fn sync_to_zero(env: &Env, s: Side, t: Side, renames: Vec<ColumnRename>) {
    let r = compare_in(
        &env.state,
        &env.diffs,
        s.clone(),
        t.clone(),
        DiffOptions::default(),
        renames.clone(),
    )
    .await
    .unwrap();
    let d = differences(&r);
    assert!(d.len() >= 4, "the fixture differs in many ways: {d:#?}");
    let mut sel = all_differences(&r);
    sel.renames = renames;
    let script = script_by_id(&env.state, &env.diffs, &r.id, &sel)
        .await
        .unwrap();
    assert!(script.errors.is_empty(), "{:?}", script.errors);
    assert!(script.dangerous, "dropping a table must be marked");
    assert!(
        script.lines.iter().any(|l| l.sql.contains("RENAME COLUMN")),
        "{}",
        script.text
    );
    eprintln!("{} differences → {} statements", d.len(), script.statements);
    if std::env::var("SD_SHOW").is_ok() {
        eprintln!("{}\n{}", d.join("\n"), script.text);
    }
    let out = apply_in(
        &env.state,
        &env.diffs,
        ApplyRequest {
            id: r.id.clone(),
            selection: sel,
            confirm: None,
        },
    )
    .await
    .unwrap();
    assert!(out.outcome.ok, "{:?}\n{}", out.outcome.error, script.text);
    // A snapshot of the target was saved first (the setting is on by default).
    let snap = out
        .snapshot
        .as_ref()
        .unwrap_or_else(|| panic!("no automatic snapshot: {:?}", out.snapshot_error));
    assert!(
        snap.auto && snap.reason.as_deref() == Some("结构同步前"),
        "{snap:?}"
    );
    let before = compare_in(
        &env.state,
        &env.diffs,
        Side {
            snapshot: Some(snap.id.clone()),
            ..t.clone()
        },
        t.clone(),
        DiffOptions::default(),
        Vec::new(),
    )
    .await
    .unwrap();
    assert!(
        !differences(&before).is_empty(),
        "the snapshot is the target before the sync"
    );
    let after = out.after.expect("compared again");
    let left = differences(&after);
    assert!(
        left.is_empty(),
        "after the sync:\n{}\nscript:\n{}",
        left.join("\n"),
        script.text
    );
    // The statements are in the query history (written in the background).
    let mut n = 0;
    for _ in 0..50 {
        n = env.state.history.count().unwrap();
        if n > 0 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert!(
        n as usize >= script.statements,
        "history has {n} entries for {} statements",
        script.statements
    );
}

fn data_rows(r: Vec<Vec<Cell>>) -> Vec<Vec<String>> {
    r.into_iter()
        .map(|row| {
            row.into_iter()
                .map(|c| match c {
                    Cell::Text(s) => s,
                    Cell::Null => "NULL".into(),
                    other => format!("{other:?}"),
                })
                .collect()
        })
        .collect()
}

// ---------------------------------------------------------------------------------------
// Fixtures: the same structure, or (`alt`) one that differs in many ways
// ---------------------------------------------------------------------------------------

fn pg_fixture(alt: bool) -> Vec<String> {
    let mut v: Vec<String> = vec![
        if alt { "CREATE TYPE mood AS ENUM ('sad', 'ok')" } else { "CREATE TYPE mood AS ENUM ('sad', 'ok', 'happy')" }.into(),
        format!("CREATE SEQUENCE ticket_seq START 100 INCREMENT {}", if alt { 5 } else { 10 }),
        format!(
            "CREATE TABLE authors (id serial PRIMARY KEY, name varchar({}) NOT NULL, mood mood DEFAULT 'ok', {} text UNIQUE, \
             score numeric(10,2) DEFAULT {} CONSTRAINT authors_score_check CHECK ({}), created_at timestamptz DEFAULT now(), \
             ticket int DEFAULT nextval('ticket_seq'), \"Mixed Case\" int)",
            if alt { 80 } else { 40 },
            if alt { "mail" } else { "email" },
            if alt { "1" } else { "0" },
            if alt { "score > -1" } else { "score >= 0" }
        ),
        "COMMENT ON COLUMN authors.name IS '名字'".into(),
        format!(
            "CREATE TABLE books (id bigint GENERATED BY DEFAULT AS IDENTITY PRIMARY KEY, author_id int NOT NULL REFERENCES authors(id) ON DELETE {}, \
             title text NOT NULL, price numeric({}) DEFAULT 0.00, tags text[] DEFAULT '{{}}', note varchar(20) DEFAULT 'n/a'::character varying{})",
            if alt { "NO ACTION" } else { "CASCADE" },
            if alt { "6,2" } else { "8,2" },
            if alt { ", legacy int" } else { "" }
        ),
        "CREATE INDEX books_author_price_idx ON books (author_id, price DESC) WHERE price > 0".into(),
        if alt { "CREATE INDEX books_note_idx ON books (note)" } else { "CREATE INDEX books_title_idx ON books (lower(title))" }.into(),
        if alt { "CREATE TABLE only_target (id int)" } else { "CREATE TABLE extra (id int PRIMARY KEY, a int, b text)" }.into(),
        "CREATE VIEW book_count AS SELECT count(*) AS n FROM books".into(),
        if alt { "CREATE VIEW author_books AS SELECT a.name FROM authors a" } else { "CREATE VIEW author_books AS SELECT a.name, b.title FROM authors a JOIN books b ON b.author_id = a.id" }.into(),
        "CREATE FUNCTION touch() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN NEW.note := coalesce(NEW.note, 'x'); RETURN NEW; END $$".into(),
        "CREATE TRIGGER books_touch BEFORE INSERT ON books FOR EACH ROW EXECUTE FUNCTION touch()".into(),
        format!("INSERT INTO authors (name, {}) VALUES ('a', 'a@x'), ('b', 'b@x')", if alt { "mail" } else { "email" }),
        "INSERT INTO books (author_id, title, price) VALUES (1, 't1', 5), (2, 't2', 0)".into(),
    ];
    if !alt {
        v.insert(4, "COMMENT ON TABLE authors IS '作者'".into());
        v.push("CREATE VIEW cheap AS SELECT * FROM author_books WHERE title <> ''".into());
    }
    v
}

fn mysql_fixture(alt: bool) -> Vec<String> {
    let mut v: Vec<String> = vec![
        format!(
            "CREATE TABLE authors (id int(11) NOT NULL AUTO_INCREMENT PRIMARY KEY, name varchar({}) {}NOT NULL COMMENT '名字', {} varchar(100) UNIQUE, \
             score decimal(10,2) DEFAULT '{}', CONSTRAINT authors_score_check CHECK ({}), created_at timestamp NULL DEFAULT CURRENT_TIMESTAMP ON UPDATE CURRENT_TIMESTAMP, \
             bio text DEFAULT ('none'), flags set('a','b') DEFAULT 'a') ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_ai_ci{}",
            if alt { 80 } else { 40 },
            if alt { "COLLATE utf8mb4_bin " } else { "" },
            if alt { "mail" } else { "email" },
            if alt { "1.00" } else { "0.00" },
            if alt { "score > -1" } else { "score >= 0" },
            if alt { "" } else { " COMMENT='作者'" }
        ),
        format!(
            "CREATE TABLE books (id bigint unsigned NOT NULL AUTO_INCREMENT PRIMARY KEY, author_id int NOT NULL, title varchar(200) NOT NULL, \
             price decimal({}) DEFAULT '0.00', note varchar(20) DEFAULT 'n/a', state enum('new','old') NOT NULL DEFAULT 'new'{}, \
             KEY books_author_price_idx (author_id, price DESC), {}, \
             CONSTRAINT books_author_fk FOREIGN KEY (author_id) REFERENCES authors (id) ON DELETE {}) ENGINE=InnoDB",
            if alt { "6,2" } else { "8,2" },
            if alt { ", legacy int" } else { "" },
            if alt { "KEY books_note_idx (note)" } else { "KEY books_title_idx ((lower(title)))" },
            if alt { "RESTRICT" } else { "CASCADE" }
        ),
        if alt { "CREATE TABLE only_target (id int)" } else { "CREATE TABLE extra (id int PRIMARY KEY, a int, b text) ENGINE=InnoDB" }.into(),
        "CREATE VIEW book_count AS SELECT count(*) AS n FROM books".into(),
        if alt { "CREATE VIEW author_books AS SELECT a.name FROM authors a" } else { "CREATE VIEW author_books AS SELECT a.name, b.title FROM authors a JOIN books b ON b.author_id = a.id" }.into(),
        "CREATE TRIGGER books_bi BEFORE INSERT ON books FOR EACH ROW SET NEW.note = coalesce(NEW.note, 'x')".into(),
        format!("INSERT INTO authors (name, {}) VALUES ('a', 'a@x'), ('b', 'b@x')", if alt { "mail" } else { "email" }),
        "INSERT INTO books (author_id, title, price) VALUES (1, 't1', 5), (2, 't2', 0)".into(),
    ];
    if !alt {
        v.push("CREATE VIEW cheap AS SELECT * FROM author_books WHERE title <> ''".into());
    }
    v
}

fn sqlite_fixture(alt: bool) -> Vec<String> {
    let mut v: Vec<String> = vec![
        format!(
            "CREATE TABLE authors (id INTEGER PRIMARY KEY AUTOINCREMENT, name VARCHAR(40) NOT NULL, {} TEXT UNIQUE, score NUMERIC DEFAULT {} CHECK ({}), created_at TEXT DEFAULT CURRENT_TIMESTAMP)",
            if alt { "mail" } else { "email" },
            if alt { "1" } else { "0" },
            if alt { "score > -1" } else { "score >= 0" }
        ),
        format!(
            "CREATE TABLE books (id INTEGER PRIMARY KEY, author_id INTEGER NOT NULL REFERENCES authors(id) ON DELETE {}, title TEXT NOT NULL, price {} DEFAULT 0{})",
            if alt { "NO ACTION" } else { "CASCADE" },
            if alt { "TEXT" } else { "REAL" },
            if alt { ", legacy INT" } else { "" }
        ),
        "CREATE INDEX books_price_idx ON books (price DESC) WHERE price > 0".into(),
        if alt { "CREATE INDEX books_note_idx ON books (title COLLATE NOCASE)" } else { "CREATE INDEX books_title_idx ON books (lower(title))" }.into(),
        if alt { "CREATE TABLE only_target (id INT)" } else { "CREATE TABLE extra (id INTEGER PRIMARY KEY, a INT, b TEXT)" }.into(),
        "CREATE VIEW book_count AS SELECT count(*) AS n FROM books".into(),
        if alt { "CREATE VIEW author_books AS SELECT a.name FROM authors a" } else { "CREATE VIEW author_books AS SELECT a.name, b.title FROM authors a JOIN books b ON b.author_id = a.id" }.into(),
        "CREATE TRIGGER books_ai AFTER INSERT ON books BEGIN UPDATE books SET title = trim(title) WHERE id = NEW.id; END".into(),
        format!("INSERT INTO authors (name, {}) VALUES ('a', 'a@x'), ('b', 'b@x')", if alt { "mail" } else { "email" }),
        "INSERT INTO books (author_id, title, price) VALUES (1, 't1', 5), (2, 't2', 0)".into(),
    ];
    if !alt {
        v.push("CREATE VIEW cheap AS SELECT * FROM author_books WHERE title <> ''".into());
    }
    v
}

fn rename() -> Vec<ColumnRename> {
    vec![ColumnRename {
        table: "authors".into(),
        from: "mail".into(),
        to: "email".into(),
    }]
}

// ---------------------------------------------------------------------------------------
// SQLite
// ---------------------------------------------------------------------------------------

async fn sqlite_file(env: &Env, path: &Path) -> (String, Conn) {
    if !path.exists() {
        rusqlite::Connection::open(path).unwrap();
    }
    let mut cfg = config(DbKind::Sqlite);
    cfg.name = path.file_name().unwrap().to_string_lossy().into_owned();
    cfg.file_path = Some(path.display().to_string());
    let id = add(env, cfg, None).await;
    let c = open(env, &id, None).await;
    (id, c)
}

#[tokio::test]
async fn sqlite_schema_diff() {
    let env = env();
    let (a, ca) = sqlite_file(&env, &env.dir.join("a.sqlite")).await;
    let (b, cb) = sqlite_file(&env, &env.dir.join("b.sqlite")).await;
    exec_all(&ca, &sqlite_fixture(false)).await;
    exec_all(&cb, &sqlite_fixture(false)).await;
    let sa = side(&a, "main", None);
    let sb = side(&b, "main", None);
    assert_same(&env, sa.clone(), sa.clone(), "SQLite self").await;
    assert_same(&env, sa.clone(), sb.clone(), "SQLite built twice").await;

    // The sample database, dumped by the app and loaded into an empty file.
    let sample = Path::new(env!("CARGO_MANIFEST_DIR")).join("../examples/sample.sqlite");
    let before = std::fs::read(&sample).unwrap();
    let copy = env.dir.join("sample-copy.sqlite");
    std::fs::copy(&sample, &copy).unwrap();
    let (cp, ccp) = sqlite_file(&env, &copy).await;
    let dump_path = env.dir.join("sample.sql");
    let req = DumpRequest {
        database: "main".into(),
        schema: None,
        tables: None,
        content: Content::Both,
        path: dump_path.display().to_string(),
        drop_existing: false,
        rows_per_insert: 100,
    };
    dump::run(ccp.clone(), DbKind::Sqlite, &req, &Job::quiet())
        .await
        .unwrap();
    let (re, cre) = sqlite_file(&env, &env.dir.join("restored.sqlite")).await;
    sqlfile::run(
        cre.clone(),
        DbKind::Sqlite,
        &SqlFileRequest {
            path: dump_path.display().to_string(),
            encoding: None,
            skip_errors: false,
            ask_encoding: false,
        },
        &Job::quiet(),
    )
    .await
    .unwrap();
    let r = assert_same(
        &env,
        side(&cp, "main", None),
        side(&re, "main", None),
        "SQLite sample dump → empty file",
    )
    .await;
    eprintln!(
        "sample.sqlite: {} objects compared in {} ms",
        r.objects.len(),
        r.elapsed_ms
    );
    assert_eq!(
        std::fs::read(&sample).unwrap(),
        before,
        "examples/sample.sqlite must not change"
    );

    // Sync to zero.
    let (c_id, cc) = sqlite_file(&env, &env.dir.join("c.sqlite")).await;
    exec_all(&cc, &sqlite_fixture(true)).await;
    let sc = side(&c_id, "main", None);
    sync_to_zero(&env, sa.clone(), sc.clone(), rename()).await;
    assert_eq!(
        data_rows(rows(&cc, "SELECT id, name, email FROM authors ORDER BY id").await),
        [["1", "a", "a@x"], ["2", "b", "b@x"]]
    );
    assert_eq!(
        data_rows(rows(&cc, "SELECT id, title, price FROM books ORDER BY id").await),
        [["1", "t1", "5.0"], ["2", "t2", "0.0"]]
    );
    // The trigger survived the rebuild.
    assert_eq!(
        data_rows(
            rows(
                &cc,
                "SELECT count(*) FROM sqlite_master WHERE type = 'trigger'"
            )
            .await
        ),
        [["1"]]
    );
    for c in [ca, cb, ccp, cre, cc] {
        let _ = c.close().await;
    }
}

// ---------------------------------------------------------------------------------------
// PostgreSQL
// ---------------------------------------------------------------------------------------

#[tokio::test]
async fn postgres_schema_diff() {
    let Some((cfg, pw)) = pg_from_env() else {
        eprintln!("TEST_PG_URL not set; skipping");
        return;
    };
    let database = cfg.database.clone().unwrap_or_else(|| "postgres".into());
    let env = env();
    let id = add(&env, cfg, pw).await;
    let c = open(&env, &id, Some(&database)).await;
    let p = format!("sd_test_{}", suffix());
    let (a, b, t, x, y) = (
        format!("{p}_a"),
        format!("{p}_b"),
        format!("{p}_t"),
        format!("{p}_x"),
        format!("{p}_y"),
    );
    let new_db = p.clone();
    let in_schema = |s: &str, stmts: Vec<String>| {
        let mut v = vec![
            format!("CREATE SCHEMA \"{s}\""),
            format!("SET search_path TO \"{s}\""),
        ];
        v.extend(stmts);
        v.push("SET search_path TO DEFAULT".into());
        v
    };
    guarded(
        async {
            exec_all(&c, &in_schema(&a, pg_fixture(false))).await;
            exec_all(&c, &in_schema(&b, pg_fixture(false))).await;
            let sa = side(&id, &database, Some(&a));
            assert_same(&env, sa.clone(), sa.clone(), "PostgreSQL self").await;
            assert_same(
                &env,
                sa.clone(),
                side(&id, &database, Some(&b)),
                "PostgreSQL built twice (another schema)",
            )
            .await;

            // Dumped and loaded into a new database.
            let dump_path = env.dir.join("pg.sql");
            let req = DumpRequest {
                database: database.clone(),
                schema: Some(a.clone()),
                tables: None,
                content: Content::Both,
                path: dump_path.display().to_string(),
                drop_existing: false,
                rows_per_insert: 100,
            };
            dump::run(c.clone(), DbKind::Postgres, &req, &Job::quiet())
                .await
                .unwrap();
            exec(&c, &format!("CREATE DATABASE \"{new_db}\"")).await;
            let c2 = open(&env, &id, Some(&new_db)).await;
            sqlfile::run(
                c2.clone(),
                DbKind::Postgres,
                &SqlFileRequest {
                    path: dump_path.display().to_string(),
                    encoding: None,
                    skip_errors: false,
                    ask_encoding: false,
                },
                &Job::quiet(),
            )
            .await
            .unwrap();
            let _ = c2.close().await;
            assert_same(
                &env,
                sa.clone(),
                side(&id, &new_db, Some(&a)),
                "PostgreSQL dump → new database",
            )
            .await;

            // Sync to zero.
            exec_all(&c, &in_schema(&t, pg_fixture(true))).await;
            let st = side(&id, &database, Some(&t));
            sync_to_zero(&env, sa.clone(), st.clone(), rename()).await;
            assert_eq!(
                data_rows(
                    rows(
                        &c,
                        &format!("SELECT id, name, email FROM \"{t}\".authors ORDER BY id")
                    )
                    .await
                ),
                [["1", "a", "a@x"], ["2", "b", "b@x"]]
            );
            assert_eq!(
                data_rows(
                    rows(
                        &c,
                        &format!("SELECT id, title, price FROM \"{t}\".books ORDER BY id")
                    )
                    .await
                ),
                [["1", "t1", "5.00"], ["2", "t2", "0.00"]]
            );

            // A failure in the middle rolls everything back.
            exec_all(
                &c,
                &in_schema(
                    &x,
                    vec![
                        "CREATE TABLE t0 (id int)".into(),
                        "CREATE TABLE t1 (id int PRIMARY KEY, a int UNIQUE, c int)".into(),
                    ],
                ),
            )
            .await;
            exec_all(
                &c,
                &in_schema(
                    &y,
                    vec![
                        "CREATE TABLE t1 (id int PRIMARY KEY, a int)".into(),
                        "INSERT INTO t1 VALUES (1, 7), (2, 7)".into(),
                    ],
                ),
            )
            .await;
            let (sx, sy) = (
                side(&id, &database, Some(&x)),
                side(&id, &database, Some(&y)),
            );
            let r = compare(&env, sx.clone(), sy.clone()).await;
            let out = apply_in(
                &env.state,
                &env.diffs,
                ApplyRequest {
                    id: r.id.clone(),
                    selection: all_differences(&r),
                    confirm: None,
                },
            )
            .await
            .unwrap();
            assert!(
                !out.outcome.ok && out.outcome.rolled_back,
                "{:?}",
                out.outcome
            );
            let steps = &out.outcome.steps;
            let failed: Vec<_> = steps
                .iter()
                .filter(|s| s.status == StepStatus::Failed)
                .collect();
            assert_eq!(failed.len(), 1, "{steps:#?}");
            assert!(failed[0].sql.contains("UNIQUE"), "{steps:#?}");
            assert!(
                steps.iter().any(
                    |s| s.sql.starts_with("CREATE TABLE") && s.status == StepStatus::RolledBack
                ),
                "{steps:#?}"
            );
            assert!(
                steps
                    .iter()
                    .any(|s| s.sql.contains("ADD COLUMN") && s.status == StepStatus::RolledBack),
                "{steps:#?}"
            );
            let again = differences(out.after.as_ref().unwrap());
            assert_eq!(again, differences(&r), "nothing changed");
        },
        async {
            for s in [&a, &b, &t, &x, &y] {
                let _ = c
                    .execute(&format!("DROP SCHEMA IF EXISTS \"{s}\" CASCADE"), 0)
                    .await;
            }
            let _ = c
                .execute(
                    &format!("DROP DATABASE IF EXISTS \"{new_db}\" WITH (FORCE)"),
                    0,
                )
                .await;
        },
    )
    .await;
    let _ = c.close().await;
}

// ---------------------------------------------------------------------------------------
// MySQL
// ---------------------------------------------------------------------------------------

#[tokio::test]
async fn mysql_schema_diff() {
    let Some((cfg, pw)) = mysql_from("TEST_MYSQL_ROOT_URL") else {
        eprintln!("TEST_MYSQL_ROOT_URL not set; skipping (creating databases needs root)");
        return;
    };
    let env = env();
    let id = add(&env, cfg, pw).await;
    let c = open(&env, &id, None).await;
    let p = format!("sd_test_{}", suffix());
    let dbs: Vec<String> = ["a", "b", "c", "t", "x", "y"]
        .iter()
        .map(|s| format!("{p}_{s}"))
        .collect();
    let (a, b, cdb, t, x, y) = (&dbs[0], &dbs[1], &dbs[2], &dbs[3], &dbs[4], &dbs[5]);
    guarded(
        async {
            for d in &dbs {
                exec(
                    &c,
                    &format!("CREATE DATABASE `{d}` DEFAULT CHARSET utf8mb4"),
                )
                .await;
            }
            let ca = open(&env, &id, Some(a)).await;
            exec_all(&ca, &mysql_fixture(false)).await;
            let cb = open(&env, &id, Some(b)).await;
            exec_all(&cb, &mysql_fixture(false)).await;
            let sa = side(&id, a, None);
            assert_same(&env, sa.clone(), sa.clone(), "MySQL self").await;
            assert_same(&env, sa.clone(), side(&id, b, None), "MySQL built twice").await;

            let dump_path = env.dir.join("my.sql");
            let req = DumpRequest {
                database: a.clone(),
                schema: None,
                tables: None,
                content: Content::Both,
                path: dump_path.display().to_string(),
                drop_existing: false,
                rows_per_insert: 100,
            };
            dump::run(ca.clone(), DbKind::Mysql, &req, &Job::quiet())
                .await
                .unwrap();
            let cc = open(&env, &id, Some(cdb)).await;
            sqlfile::run(
                cc.clone(),
                DbKind::Mysql,
                &SqlFileRequest {
                    path: dump_path.display().to_string(),
                    encoding: None,
                    skip_errors: false,
                    ask_encoding: false,
                },
                &Job::quiet(),
            )
            .await
            .unwrap();
            assert_same(
                &env,
                sa.clone(),
                side(&id, cdb, None),
                "MySQL dump → new database",
            )
            .await;

            let ct = open(&env, &id, Some(t)).await;
            exec_all(&ct, &mysql_fixture(true)).await;
            sync_to_zero(&env, sa.clone(), side(&id, t, None), rename()).await;
            assert_eq!(
                data_rows(rows(&ct, "SELECT id, name, email FROM authors ORDER BY id").await),
                [["1", "a", "a@x"], ["2", "b", "b@x"]]
            );
            assert_eq!(
                data_rows(rows(&ct, "SELECT id, title, price FROM books ORDER BY id").await),
                [["1", "t1", "5.00"], ["2", "t2", "0.00"]]
            );

            // Failing in the middle: what ran, what failed, what did not run.
            let cx = open(&env, &id, Some(x)).await;
            exec_all(
                &cx,
                &[
                    "CREATE TABLE t0 (id int)".into(),
                    "CREATE TABLE t1 (id int PRIMARY KEY, a int, c int, UNIQUE KEY t1_a (a))"
                        .into(),
                    "CREATE VIEW v AS SELECT id FROM t1".into(),
                ],
            )
            .await;
            let cy = open(&env, &id, Some(y)).await;
            exec_all(
                &cy,
                &[
                    "CREATE TABLE t1 (id int PRIMARY KEY, a int)".into(),
                    "INSERT INTO t1 VALUES (1, 7), (2, 7)".into(),
                ],
            )
            .await;
            let r = compare(&env, side(&id, x, None), side(&id, y, None)).await;
            let out = apply_in(
                &env.state,
                &env.diffs,
                ApplyRequest {
                    id: r.id.clone(),
                    selection: all_differences(&r),
                    confirm: None,
                },
            )
            .await
            .unwrap();
            let steps = &out.outcome.steps;
            assert!(
                !out.outcome.ok && !out.outcome.rolled_back,
                "{:?}",
                out.outcome
            );
            let status = |needle: &str| {
                steps
                    .iter()
                    .find(|s| s.sql.contains(needle))
                    .map(|s| s.status)
                    .unwrap_or_else(|| panic!("{needle} in {steps:#?}"))
            };
            assert_eq!(status("CREATE TABLE"), StepStatus::Done);
            assert_eq!(status("ADD COLUMN"), StepStatus::Done);
            assert_eq!(status("UNIQUE"), StepStatus::Failed);
            assert_eq!(status("CREATE VIEW"), StepStatus::NotRun);
            let after = out.after.unwrap();
            let left = differences(&after);
            assert!(
                left.iter().any(|d| d.starts_with("table:t1 Different")),
                "{left:#?}"
            );
            assert!(
                left.iter().any(|d| d.starts_with("view:v OnlySource")),
                "{left:#?}"
            );
            assert!(!left.iter().any(|d| d.starts_with("table:t0")), "{left:#?}");
            for conn in [ca, cb, cc, ct, cx, cy] {
                let _ = conn.close().await;
            }
        },
        async {
            for d in &dbs {
                let _ = c
                    .execute(&format!("DROP DATABASE IF EXISTS `{d}`"), 0)
                    .await;
            }
        },
    )
    .await;
    let _ = c.close().await;
}

// ---------------------------------------------------------------------------------------
// 500 tables
// ---------------------------------------------------------------------------------------

fn many_tables(d: DbKind, n: usize) -> Vec<String> {
    let mut v = Vec::new();
    for i in 0..n {
        let fk = if i > 0 {
            format!(
                ", CONSTRAINT t{i}_fk FOREIGN KEY (parent_id) REFERENCES t{} (id)",
                i - 1
            )
        } else {
            String::new()
        };
        let id = match d {
            DbKind::Postgres => "id bigserial PRIMARY KEY",
            DbKind::Mysql => "id bigint AUTO_INCREMENT PRIMARY KEY",
            _ => "id INTEGER PRIMARY KEY",
        };
        v.push(format!(
            "CREATE TABLE t{i} ({id}, parent_id bigint, name varchar(100) NOT NULL DEFAULT '', amount decimal(12,2) DEFAULT 0, \
             created_at timestamp DEFAULT CURRENT_TIMESTAMP, note text, flag int{}{fk})",
            if d == DbKind::Postgres { " CHECK (flag >= 0)" } else { "" }
        ));
        v.push(format!("CREATE INDEX t{i}_name ON t{i} (name)"));
        v.push(format!(
            "CREATE UNIQUE INDEX t{i}_pn ON t{i} (parent_id, name)"
        ));
    }
    v
}

#[tokio::test]
#[ignore]
async fn perf_postgres_500_tables() {
    let Some((cfg, pw)) = pg_from_env() else {
        return;
    };
    let database = cfg.database.clone().unwrap();
    let env = env();
    let id = add(&env, cfg, pw).await;
    let c = open(&env, &id, Some(&database)).await;
    let p = format!("sd_perf_{}", suffix());
    let (a, b) = (format!("{p}_a"), format!("{p}_b"));
    guarded(
        async {
            for s in [&a, &b] {
                let mut v = vec![format!("CREATE SCHEMA \"{s}\""), format!("SET search_path TO \"{s}\"")];
                v.extend(many_tables(DbKind::Postgres, 500));
                v.push("SET search_path TO DEFAULT".into());
                exec(&c, &v.join(";\n")).await;
            }
            for round in 0..3 {
                let t0 = Instant::now();
                let r = assert_same(&env, side(&id, &database, Some(&a)), side(&id, &database, Some(&b)), "500 tables").await;
                eprintln!("PostgreSQL 500 tables, round {round}: {} ms total (source read {} ms, target read {} ms, compare {} ms), wall {} ms", r.elapsed_ms, r.source.read_ms, r.target.read_ms, r.compare_ms, t0.elapsed().as_millis());
            }
        },
        async {
            for s in [&a, &b] {
                let _ = c.execute(&format!("DROP SCHEMA IF EXISTS \"{s}\" CASCADE"), 0).await;
            }
        },
    )
    .await;
}

#[tokio::test]
#[ignore]
async fn perf_mysql_500_tables() {
    let Some((cfg, pw)) = mysql_from("TEST_MYSQL_ROOT_URL") else {
        return;
    };
    let env = env();
    let id = add(&env, cfg, pw).await;
    let c = open(&env, &id, None).await;
    let p = format!("sd_perf_{}", suffix());
    let (a, b) = (format!("{p}_a"), format!("{p}_b"));
    guarded(
        async {
            for s in [&a, &b] {
                exec(&c, &format!("CREATE DATABASE `{s}`")).await;
                let cs = open(&env, &id, Some(s)).await;
                exec_all(&cs, &many_tables(DbKind::Mysql, 500)).await;
                let _ = cs.close().await;
            }
            for round in 0..3 {
                let r = assert_same(&env, side(&id, &a, None), side(&id, &b, None), "500 tables").await;
                eprintln!("MySQL 500 tables, round {round}: {} ms total (source read {} ms, target read {} ms, compare {} ms)", r.elapsed_ms, r.source.read_ms, r.target.read_ms, r.compare_ms);
            }
        },
        async {
            for s in [&a, &b] {
                let _ = c.execute(&format!("DROP DATABASE IF EXISTS `{s}`"), 0).await;
            }
        },
    )
    .await;
}

#[tokio::test]
#[ignore]
async fn perf_sqlite_500_tables() {
    let env = env();
    let (a, ca) = sqlite_file(&env, &env.dir.join("pa.sqlite")).await;
    let (b, cb) = sqlite_file(&env, &env.dir.join("pb.sqlite")).await;
    for c in [&ca, &cb] {
        exec(c, "BEGIN").await;
        exec_all(c, &many_tables(DbKind::Sqlite, 500)).await;
        exec(c, "COMMIT").await;
    }
    for round in 0..3 {
        let r = assert_same(
            &env,
            side(&a, "main", None),
            side(&b, "main", None),
            "500 tables",
        )
        .await;
        eprintln!(
            "SQLite 500 tables, round {round}: {} ms total (reads {} / {} ms, compare {} ms)",
            r.elapsed_ms, r.source.read_ms, r.target.read_ms, r.compare_ms
        );
    }
}

// ---------------------------------------------------------------------------------------
// Structure snapshots and .sql files
// ---------------------------------------------------------------------------------------

fn snap_side(id: &str) -> Side {
    Side {
        conn_id: String::new(),
        database: String::new(),
        schema: None,
        snapshot: Some(id.into()),
        sql_file: None,
    }
}

fn file_side(path: &Path, runner: Option<&str>) -> Side {
    Side {
        conn_id: String::new(),
        database: path.file_name().unwrap().to_string_lossy().into_owned(),
        schema: None,
        snapshot: None,
        sql_file: Some(SqlFileSide {
            path: path.display().to_string(),
            runner: runner.map(str::to_owned),
        }),
    }
}

/// The app's own 导出 SQL (structure and data) of a database / schema.
async fn dump_to(
    env: &Env,
    c: &Conn,
    kind: DbKind,
    database: &str,
    schema: Option<&str>,
    name: &str,
) -> PathBuf {
    let path = env.dir.join(name);
    let req = DumpRequest {
        database: database.into(),
        schema: schema.map(str::to_owned),
        tables: None,
        content: Content::Both,
        path: path.display().to_string(),
        drop_existing: false,
        rows_per_insert: 100,
    };
    dump::run(c.clone(), kind, &req, &Job::quiet())
        .await
        .unwrap();
    path
}

/// Saved and compared at once with the live side (no differences), saved again and
/// compared snapshot with snapshot, exported and imported elsewhere unchanged.
async fn snapshot_roundtrip(env: &Env, live: &Side) -> SnapshotMeta {
    let t0 = Instant::now();
    let m = save_live(&env.state, live, "手动保存", false, None)
        .await
        .unwrap();
    eprintln!(
        "snapshot of {:?}: {} objects, {} bytes, {} ms",
        live.database,
        m.objects,
        m.size,
        t0.elapsed().as_millis()
    );
    assert!(!m.auto && m.objects > 0 && m.name == "手动保存");
    assert_same(env, snap_side(&m.id), live.clone(), "snapshot → live").await;
    assert_same(env, live.clone(), snap_side(&m.id), "live → snapshot").await;
    let m2 = save_live(&env.state, live, "", false, None).await.unwrap();
    assert_same(
        env,
        snap_side(&m.id),
        snap_side(&m2.id),
        "snapshot → snapshot",
    )
    .await;
    let listed = env.state.snapshots.list();
    assert!(listed.iter().any(|x| x.id == m.id) && listed.iter().any(|x| x.id == m2.id));
    // Exported and imported on "another Mac": the same document.
    let file = env.dir.join(format!("{}.json", m.id));
    env.state.snapshots.export(&m.id, &file).unwrap();
    let other = SnapshotStore::new(env.dir.join(format!("other-{}", suffix())));
    let imported = other.import(&file).unwrap();
    assert_eq!(
        other.load(&imported.id).unwrap(),
        env.state.snapshots.load(&m.id).unwrap()
    );
    env.state
        .snapshots
        .delete(std::slice::from_ref(&m2.id))
        .unwrap();
    m
}

/// Restoring: the snapshot as the source, the changed live database as the target.
async fn restore(env: &Env, snap: &SnapshotMeta, live: &Side) {
    let r = compare(env, snap_side(&snap.id), live.clone()).await;
    assert!(
        !differences(&r).is_empty(),
        "the database was changed after the snapshot"
    );
    let out = apply_in(
        &env.state,
        &env.diffs,
        ApplyRequest {
            id: r.id.clone(),
            selection: all_differences(&r),
            confirm: None,
        },
    )
    .await
    .unwrap();
    assert!(out.outcome.ok, "{:?}", out.outcome.error);
    let left = differences(out.after.as_ref().unwrap());
    assert!(left.is_empty(), "after restoring: {left:#?}");
    assert!(out.snapshot.is_some(), "a snapshot before restoring too");
    // A snapshot as the target: script for reading only, never run.
    let r = compare(env, live.clone(), snap_side(&snap.id)).await;
    let script = script_by_id(&env.state, &env.diffs, &r.id, &all_differences(&r))
        .await
        .unwrap();
    assert!(
        script.notes[0].contains("只能查看和导出"),
        "{:?}",
        script.notes
    );
    let e = apply_in(
        &env.state,
        &env.diffs,
        ApplyRequest {
            id: r.id.clone(),
            selection: all_differences(&r),
            confirm: None,
        },
    )
    .await
    .unwrap_err();
    assert!(e.message.contains("不能执行"), "{}", e.message);
}

fn write(env: &Env, name: &str, text: &str) -> PathBuf {
    let p = env.dir.join(name);
    std::fs::write(&p, text).unwrap();
    p
}

fn load(path: &Path, runner: &str, temp: &str) -> SqlLoad {
    SqlLoad {
        path: path.display().to_string(),
        runner: Some(runner.into()),
        temp: temp.into(),
        ..Default::default()
    }
}

/// Cancels `job` after a moment; the load must stop soon after.
async fn cancelled_load(env: &Env, l: &SqlLoad) {
    let job = Job::quiet();
    let j = job.clone();
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
        j.cancel();
    });
    let t0 = Instant::now();
    let e = sql_snapshot(&env.state, l, &job).await.unwrap_err();
    assert!(db_client_lib::transfer::job::is_cancel(&e), "{e:?}");
    assert!(
        t0.elapsed().as_secs() < 10,
        "cancel took {:?}",
        t0.elapsed()
    );
}

/// The whole file decides its encoding: Chinese after the first 64 KB in GBK reads, binary data
/// in UTF-8 text is refused instead of compared wrongly.
#[tokio::test]
async fn sql_files_in_other_encodings() {
    let env = env();
    let pad = "-- plain English comment\n".repeat(4000);
    let path = env.dir.join("enc.sql");
    let l = || SqlLoad { path: path.display().to_string(), temp: "unused".into(), ..Default::default() };
    std::fs::write(&path, [pad.as_bytes(), &encoding_rs::GBK.encode("CREATE TABLE 客户 (编号 int, 姓名 text);\n").0].concat()).unwrap();
    let s = sql_snapshot(&env.state, &l(), &Job::quiet()).await.unwrap();
    assert_eq!(s.tables[0].name, "客户");
    std::fs::write(&path, [pad.as_bytes(), "CREATE TABLE 客户 (编号 int);\n-- ".as_bytes(), &[0xFF, 0x80], b"\n"].concat()).unwrap();
    let e = sql_snapshot(&env.state, &l(), &Job::quiet()).await.unwrap_err();
    assert!(e.message.contains("文件是 UTF-8，但第 4002 行"), "{e:?}");
}

#[tokio::test]
async fn sqlite_snapshots_and_sql_files() {
    let env = env();
    let (a, ca) = sqlite_file(&env, &env.dir.join("a.sqlite")).await;
    exec_all(&ca, &sqlite_fixture(false)).await;
    let sa = side(&a, "main", None);
    let snap = snapshot_roundtrip(&env, &sa).await;

    // The sample of format version 1, written by hand once: still reads, compares equal.
    let fixture =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/schema_snapshot_v1.json");
    let parsed = schema_snapshots::parse(&std::fs::read(&fixture).unwrap()).unwrap();
    assert_eq!(parsed.meta.name, "版本 1 的样例");
    assert_eq!(parsed.snapshot.tables.len(), 3);
    let v1 = env.state.snapshots.import(&fixture).unwrap();
    assert_same(
        &env,
        snap_side(&v1.id),
        sa.clone(),
        "format v1 sample → live",
    )
    .await;

    // .sql files: the app's dump of the fixture and of the sample database.
    let dump_a = dump_to(&env, &ca, DbKind::Sqlite, "main", None, "a.sql").await;
    let r = assert_same(
        &env,
        file_side(&dump_a, None),
        sa.clone(),
        "SQLite dump file → live",
    )
    .await;
    assert!(r.source.notes[0].contains("内存"), "{:?}", r.source.notes);
    let sample = Path::new(env!("CARGO_MANIFEST_DIR")).join("../examples/sample.sqlite");
    let before = std::fs::read(&sample).unwrap();
    let copy = env.dir.join("sample-copy.sqlite");
    std::fs::copy(&sample, &copy).unwrap();
    let (cp, ccp) = sqlite_file(&env, &copy).await;
    let dump_s = dump_to(&env, &ccp, DbKind::Sqlite, "main", None, "sample.sql").await;
    let r = assert_same(
        &env,
        file_side(&dump_s, None),
        side(&cp, "main", None),
        "SQLite sample dump file → live",
    )
    .await;
    eprintln!(
        "sample.sqlite as a .sql file: {} objects, file read in {} ms",
        r.objects.len(),
        r.source.read_ms
    );
    assert_eq!(
        std::fs::read(&sample).unwrap(),
        before,
        "examples/sample.sqlite must not change"
    );

    // A file that fails: where, and what.
    let bad = write(
        &env,
        "bad.sql",
        "CREATE TABLE ok (id INT);\n\nCREATE TABLE bad (id INT REFERENCES);\n",
    );
    let e = compare_in(
        &env.state,
        &env.diffs,
        file_side(&bad, None),
        sa.clone(),
        DiffOptions::default(),
        Vec::new(),
    )
    .await
    .unwrap_err();
    assert!(e.message.contains("bad.sql 第 3 行"), "{}", e.message);
    let attach = write(
        &env,
        "attach.sql",
        "ATTACH DATABASE '/tmp/x.sqlite' AS x;\n",
    );
    let e = compare_in(
        &env.state,
        &env.diffs,
        file_side(&attach, None),
        sa.clone(),
        DiffOptions::default(),
        Vec::new(),
    )
    .await
    .unwrap_err();
    assert!(e.message.contains("ATTACH"), "{}", e.message);

    // Restoring onto a changed database.
    exec_all(
        &ca,
        &[
            "ALTER TABLE books ADD COLUMN extra_col INT".into(),
            "DROP VIEW cheap".into(),
            "CREATE INDEX authors_name_idx ON authors (name)".into(),
        ],
    )
    .await;
    restore(&env, &snap, &sa).await;
    assert_eq!(
        data_rows(rows(&ca, "SELECT id, title FROM books ORDER BY id").await),
        [["1", "t1"], ["2", "t2"]]
    );

    // The setting off: no automatic snapshot.
    let s = env.state.settings.get();
    env.state
        .settings
        .set(AppSettings {
            auto_snapshot: false,
            ..s
        })
        .unwrap();
    exec(&ca, "CREATE INDEX authors_name_idx ON authors (name)").await;
    let r = compare(&env, snap_side(&snap.id), sa.clone()).await;
    let out = apply_in(
        &env.state,
        &env.diffs,
        ApplyRequest {
            id: r.id.clone(),
            selection: all_differences(&r),
            confirm: None,
        },
    )
    .await
    .unwrap();
    assert!(out.outcome.ok && out.snapshot.is_none() && out.snapshot_error.is_none());
    env.state.settings.set(s).unwrap();
    for c in [ca, ccp] {
        let _ = c.close().await;
    }
}

async fn pg_exists(c: &Conn, temp: &str) -> bool {
    let r = data_rows(rows(c, &format!("SELECT (SELECT count(*) FROM pg_database WHERE datname = '{temp}') + (SELECT count(*) FROM pg_namespace WHERE nspname = '{temp}')")).await);
    r[0][0] != "0"
}

#[tokio::test]
async fn postgres_snapshots_and_sql_files() {
    let Some((cfg, pw)) = pg_from_env() else {
        eprintln!("TEST_PG_URL not set; skipping");
        return;
    };
    let database = cfg.database.clone().unwrap_or_else(|| "postgres".into());
    let env = env();
    let mut prod = cfg.clone();
    prod.environment = Environment::Prod;
    prod.name = "prod copy".into();
    let id = add(&env, cfg, pw.clone()).await;
    let prod_id = add(&env, prod, pw).await;
    let c = open(&env, &id, Some(&database)).await;
    let p = format!("ss_test_{}", suffix());
    let (a, app) = (format!("{p}_a"), format!("{p}_app"));
    let temps: Vec<String> = (0..6).map(|_| temp_name()).collect();
    guarded(
        async {
            exec_all(&c, &[format!("CREATE SCHEMA \"{a}\""), format!("SET search_path TO \"{a}\"")]).await;
            exec_all(&c, &pg_fixture(false)).await;
            exec(&c, "SET search_path TO DEFAULT").await;
            let sa = side(&id, &database, Some(&a));
            let snap = snapshot_roundtrip(&env, &sa).await;

            // The app's dump of the schema, run in a temporary database.
            let dump_a = dump_to(&env, &c, DbKind::Postgres, &database, Some(&a), "pg-a.sql").await;
            let r = assert_same(&env, file_side(&dump_a, Some(&id)), sa.clone(), "PostgreSQL dump file → live").await;
            assert!(r.source.notes[0].contains("临时库 dbclient_tmp_") && r.source.notes[0].contains("已删除"), "{:?}", r.source.notes);
            eprintln!("PostgreSQL dump as a .sql file: {} objects, file run and read in {} ms", r.objects.len(), r.source.read_ms);
            // … and in a temporary schema (an account that cannot create databases).
            let live = env.state.snapshots.load(&snap.id).unwrap().snapshot;
            let mut l = load(&dump_a, &id, &temps[0]);
            l.force_schema = true;
            l.schema_hint = Some(a.clone());
            let from_file = sql_snapshot(&env.state, &l, &Job::quiet()).await.unwrap();
            let left: Vec<_> = schema_diff_compare::compare(&from_file, &live, &DiffOptions::default(), &[]).into_iter().filter(|o| o.status != Status::Same).map(|o| format!("{} {:?}", o.key, o.changes)).collect();
            assert!(left.is_empty(), "temporary schema: {left:#?}");
            assert!(!pg_exists(&c, &temps[0]).await, "temporary schema dropped");

            // A pg_dump style file: \restrict, COPY data, owners, grants, schema-qualified names.
            let pgdump = write(&env, "pg_dump.sql", PG_DUMP_STYLE);
            exec_all(&c, &[format!("CREATE SCHEMA \"{app}\""), format!("SET search_path TO \"{app}\""), "CREATE TABLE items (id serial PRIMARY KEY, name text NOT NULL)".into(), "CREATE INDEX items_name_idx ON items (name)".into(), "SET search_path TO DEFAULT".into()]).await;
            let sapp = side(&id, &database, Some(&app));
            let r = assert_same(&env, file_side(&pgdump, Some(&id)), sapp.clone(), "pg_dump style file → live").await;
            assert!(r.source.notes.iter().any(|n| n.contains("schema app")), "{:?}", r.source.notes);
            let mut l = load(&pgdump, &id, &temps[1]);
            l.force_schema = true;
            l.schema_hint = Some(app.clone());
            let from_file = sql_snapshot(&env.state, &l, &Job::quiet()).await.unwrap();
            let live_app = save_live(&env.state, &sapp, "", false, None).await.unwrap();
            let live_app = env.state.snapshots.load(&live_app.id).unwrap().snapshot;
            let left: Vec<_> = schema_diff_compare::compare(&from_file, &live_app, &DiffOptions::default(), &[]).into_iter().filter(|o| o.status != Status::Same).map(|o| format!("{} {:?}", o.key, o.changes)).collect();
            assert!(left.is_empty(), "pg_dump style, temporary schema: {left:#?}");

            // Errors and cancels: the temporary database / schema is gone either way.
            let bad = write(&env, "pg-bad.sql", "CREATE TABLE ok (id int);\nCREATE TABLE bad (id nosuchtype);\n");
            for (i, force) in [(2, false), (3, true)] {
                let mut l = load(&bad, &id, &temps[i]);
                l.force_schema = force;
                let e = sql_snapshot(&env.state, &l, &Job::quiet()).await.unwrap_err();
                assert!(e.message.contains("pg-bad.sql 第 2 行") && e.message.contains("nosuchtype"), "{}", e.message);
                assert!(!pg_exists(&c, &temps[i]).await, "dropped after an error");
            }
            let slow = write(&env, "pg-slow.sql", "CREATE TABLE ok (id int);\nDO $$ BEGIN PERFORM pg_sleep(30); END $$;\n");
            for (i, force) in [(4, false), (5, true)] {
                let mut l = load(&slow, &id, &temps[i]);
                l.force_schema = force;
                cancelled_load(&env, &l).await;
                assert!(!pg_exists(&c, &temps[i]).await, "dropped after cancelling");
            }
            // Another schema of the server named in the file (temporary-schema mode): refused.
            let foreign = write(&env, "pg-foreign.sql", &format!("CREATE TABLE \"{a}\".sneaky (id int);\n"));
            let mut l = load(&foreign, &id, &temp_name());
            l.force_schema = true;
            l.schema_hint = Some(app.clone());
            let e = sql_snapshot(&env.state, &l, &Job::quiet()).await.unwrap_err();
            assert!(e.message.contains("写死了schema名"), "{}", e.message);
            assert_eq!(data_rows(rows(&c, &format!("SELECT count(*) FROM pg_tables WHERE schemaname = '{a}' AND tablename = 'sneaky'")).await), [["0"]]);
            // A production connection never runs a file.
            let e = compare_in(&env.state, &env.diffs, file_side(&dump_a, Some(&prod_id)), sa.clone(), DiffOptions::default(), Vec::new()).await.unwrap_err();
            assert!(e.message.contains("生产"), "{}", e.message);

            // Restoring onto a changed schema.
            exec_all(&c, &[format!("ALTER TABLE \"{a}\".books ADD COLUMN extra_col int"), format!("DROP VIEW \"{a}\".cheap"), format!("ALTER TABLE \"{a}\".books ALTER COLUMN note TYPE varchar(40)")]).await;
            restore(&env, &snap, &sa).await;
            assert_eq!(data_rows(rows(&c, &format!("SELECT id, title FROM \"{a}\".books ORDER BY id")).await), [["1", "t1"], ["2", "t2"]]);
        },
        async {
            for s in [&a, &app] {
                let _ = c.execute(&format!("DROP SCHEMA IF EXISTS \"{s}\" CASCADE"), 0).await;
            }
            for t in &temps {
                let _ = c.execute(&format!("DROP DATABASE IF EXISTS \"{t}\" WITH (FORCE)"), 0).await;
                let _ = c.execute(&format!("DROP SCHEMA IF EXISTS \"{t}\" CASCADE"), 0).await;
            }
        },
    )
    .await;
    let _ = c.close().await;
}

const PG_DUMP_STYLE: &str = r#"--
-- PostgreSQL database dump
--

\restrict Xyz123abc

SET statement_timeout = 0;
SET client_encoding = 'UTF8';
SET standard_conforming_strings = on;
SELECT pg_catalog.set_config('search_path', '', false);
SET check_function_bodies = false;

CREATE SCHEMA app;
ALTER SCHEMA app OWNER TO nobody_here;

SET default_table_access_method = heap;

CREATE TABLE app.items (
    id integer NOT NULL,
    name text NOT NULL
);
ALTER TABLE app.items OWNER TO nobody_here;

CREATE SEQUENCE app.items_id_seq
    AS integer
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1;
ALTER SEQUENCE app.items_id_seq OWNER TO nobody_here;
ALTER SEQUENCE app.items_id_seq OWNED BY app.items.id;
ALTER TABLE ONLY app.items ALTER COLUMN id SET DEFAULT nextval('app.items_id_seq'::regclass);

COPY app.items (id, name) FROM stdin;
1	a;b
2	it's
\.

SELECT pg_catalog.setval('app.items_id_seq', 2, true);

ALTER TABLE ONLY app.items
    ADD CONSTRAINT items_pkey PRIMARY KEY (id);

CREATE INDEX items_name_idx ON app.items USING btree (name);

GRANT ALL ON TABLE app.items TO PUBLIC;

\unrestrict Xyz123abc
"#;

async fn my_exists(c: &Conn, temp: &str) -> bool {
    !rows(c, &format!("SHOW DATABASES LIKE '{temp}'"))
        .await
        .is_empty()
}

#[tokio::test]
async fn mysql_snapshots_and_sql_files() {
    let Some((cfg, pw)) = mysql_from("TEST_MYSQL_ROOT_URL") else {
        eprintln!("TEST_MYSQL_ROOT_URL not set; skipping (creating databases needs root)");
        return;
    };
    let env = env();
    let id = add(&env, cfg, pw).await;
    let c = open(&env, &id, None).await;
    let p = format!("ss_test_{}", suffix());
    let (a, shop) = (format!("{p}_a"), format!("{p}_shop"));
    let temps: Vec<String> = (0..3).map(|_| temp_name()).collect();
    guarded(
        async {
            for d in [&a, &shop] {
                exec(&c, &format!("CREATE DATABASE `{d}` DEFAULT CHARSET utf8mb4")).await;
            }
            let ca = open(&env, &id, Some(&a)).await;
            exec_all(&ca, &mysql_fixture(false)).await;
            let sa = side(&id, &a, None);
            let snap = snapshot_roundtrip(&env, &sa).await;

            let dump_a = dump_to(&env, &ca, DbKind::Mysql, &a, None, "my-a.sql").await;
            let r = assert_same(&env, file_side(&dump_a, Some(&id)), sa.clone(), "MySQL dump file → live").await;
            assert!(r.source.notes[0].contains("临时库 dbclient_tmp_"), "{:?}", r.source.notes);
            eprintln!("MySQL dump as a .sql file: {} objects, file run and read in {} ms", r.objects.len(), r.source.read_ms);

            // A mysqldump style file: CREATE DATABASE / USE, qualified names, versioned comments, DEFINER.
            let cs = open(&env, &id, Some(&shop)).await;
            exec_all(
                &cs,
                &[
                    "CREATE TABLE items (id int NOT NULL AUTO_INCREMENT PRIMARY KEY, name varchar(50) NOT NULL, KEY items_name (name)) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_ai_ci".into(),
                    "CREATE TABLE tags (id int NOT NULL PRIMARY KEY) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_ai_ci".into(),
                    "CREATE VIEW v_items AS SELECT id FROM items".into(),
                ],
            )
            .await;
            let mysqldump = write(&env, "mysqldump.sql", MYSQLDUMP_STYLE);
            assert_same(&env, file_side(&mysqldump, Some(&id)), side(&id, &shop, None), "mysqldump style file → live").await;

            // Another database of the server named in the file: refused, nothing created there.
            let foreign = write(&env, "my-foreign.sql", &format!("USE `{shop}`;\nCREATE TABLE `{a}`.sneaky (id int);\n"));
            let e = compare_in(&env.state, &env.diffs, file_side(&foreign, Some(&id)), side(&id, &shop, None), DiffOptions::default(), Vec::new()).await.unwrap_err();
            assert!(e.message.contains("写死了库名") && e.message.contains(&a), "{}", e.message);
            assert!(rows(&c, &format!("SELECT 1 FROM information_schema.TABLES WHERE TABLE_SCHEMA = '{a}' AND TABLE_NAME = 'sneaky'")).await.is_empty());

            // Errors and cancels: the temporary database is gone either way.
            let ok = write(&env, "my-ok.sql", "CREATE TABLE t (id int);\n");
            let l = SqlLoad { database_hint: Some(a.clone()), ..load(&ok, &id, &temps[0]) };
            sql_snapshot(&env.state, &l, &Job::quiet()).await.unwrap();
            assert!(!my_exists(&c, &temps[0]).await, "dropped after success");
            let bad = write(&env, "my-bad.sql", "CREATE TABLE ok (id int);\nCREATE TABLE bad (id nosuchtype);\n");
            let e = sql_snapshot(&env.state, &load(&bad, &id, &temps[1]), &Job::quiet()).await.unwrap_err();
            assert!(e.message.contains("my-bad.sql 第 2 行"), "{}", e.message);
            assert!(!my_exists(&c, &temps[1]).await, "dropped after an error");
            let slow = write(&env, "my-slow.sql", "CREATE TABLE ok (id int);\nDO SLEEP(30);\n");
            cancelled_load(&env, &load(&slow, &id, &temps[2])).await;
            assert!(!my_exists(&c, &temps[2]).await, "dropped after cancelling");

            // An account that cannot create databases: a clear error.
            if let Some((ucfg, upw)) = mysql_from("TEST_MYSQL_URL") {
                let uid = add(&env, ucfg, upw).await;
                let e = compare_in(&env.state, &env.diffs, file_side(&ok, Some(&uid)), sa.clone(), DiffOptions::default(), Vec::new()).await.unwrap_err();
                assert!(e.message.contains("无法建临时库"), "{}", e.message);
            }

            // Restoring onto a changed database.
            exec_all(&ca, &["ALTER TABLE books ADD COLUMN extra_col int".into(), "DROP VIEW cheap".into(), "ALTER TABLE authors MODIFY name varchar(80) NOT NULL COMMENT '名字'".into()]).await;
            restore(&env, &snap, &sa).await;
            assert_eq!(data_rows(rows(&ca, "SELECT id, title FROM books ORDER BY id").await), [["1", "t1"], ["2", "t2"]]);
            for conn in [ca, cs] {
                let _ = conn.close().await;
            }
        },
        async {
            for d in [&a, &shop] {
                let _ = c.execute(&format!("DROP DATABASE IF EXISTS `{d}`"), 0).await;
            }
            for t in &temps {
                let _ = c.execute(&format!("DROP DATABASE IF EXISTS `{t}`"), 0).await;
            }
        },
    )
    .await;
    let _ = c.close().await;
}

const MYSQLDUMP_STYLE: &str = r#"-- MySQL dump 10.13  Distrib 8.4.3, for Linux (aarch64)
--
-- Host: localhost    Database: shopx
-- ------------------------------------------------------
/*!40101 SET @OLD_CHARACTER_SET_CLIENT=@@CHARACTER_SET_CLIENT */;
/*!40101 SET NAMES utf8mb4 */;
/*!40014 SET @OLD_FOREIGN_KEY_CHECKS=@@FOREIGN_KEY_CHECKS, FOREIGN_KEY_CHECKS=0 */;
SET @@SESSION.SQL_LOG_BIN= 0;

CREATE DATABASE /*!32312 IF NOT EXISTS*/ `shopx` /*!40100 DEFAULT CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_ai_ci */;

USE `shopx`;

DROP TABLE IF EXISTS `items`;
/*!40101 SET @saved_cs_client     = @@character_set_client */;
/*!50503 SET character_set_client = utf8mb4 */;
CREATE TABLE `items` (
  `id` int NOT NULL AUTO_INCREMENT,
  `name` varchar(50) NOT NULL,
  PRIMARY KEY (`id`),
  KEY `items_name` (`name`)
) ENGINE=InnoDB AUTO_INCREMENT=3 DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_ai_ci;
/*!40101 SET character_set_client = @saved_cs_client */;

LOCK TABLES `items` WRITE;
/*!40000 ALTER TABLE `items` DISABLE KEYS */;
INSERT INTO `items` VALUES (1,'a;b'),(2,'it''s');
/*!40000 ALTER TABLE `items` ENABLE KEYS */;
UNLOCK TABLES;

CREATE TABLE `shopx`.`tags` (
  `id` int NOT NULL,
  PRIMARY KEY (`id`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_ai_ci;

/*!50001 DROP VIEW IF EXISTS `v_items`*/;
/*!50001 SET @saved_cs_client          = @@character_set_client */;
/*!50001 CREATE ALGORITHM=UNDEFINED */
/*!50013 DEFINER=`someone`@`%` SQL SECURITY DEFINER */
/*!50001 VIEW `v_items` AS select `items`.`id` AS `id` from `items` */;
/*!50001 SET character_set_client      = @saved_cs_client */;

/*!40014 SET FOREIGN_KEY_CHECKS=@OLD_FOREIGN_KEY_CHECKS */;
/*!40101 SET CHARACTER_SET_CLIENT=@OLD_CHARACTER_SET_CLIENT */;
-- Dump completed
"#;

/// How long a snapshot and a `.sql` file of 500 tables take (`--ignored`, release).
#[tokio::test]
#[ignore]
async fn perf_snapshot_and_sql_file() {
    let env = env();
    // SQLite always.
    let (a, ca) = sqlite_file(&env, &env.dir.join("perf.sqlite")).await;
    exec(&ca, "BEGIN").await;
    exec_all(&ca, &many_tables(DbKind::Sqlite, 500)).await;
    exec(&ca, "COMMIT").await;
    perf_report(
        &env,
        "SQLite",
        &ca,
        DbKind::Sqlite,
        side(&a, "main", None),
        None,
    )
    .await;
    if let Some((cfg, pw)) = pg_from_env() {
        let database = cfg.database.clone().unwrap();
        let id = add(&env, cfg, pw).await;
        let c = open(&env, &id, Some(&database)).await;
        let s = format!("ss_perf_{}", suffix());
        guarded(
            async {
                let mut v = vec![
                    format!("CREATE SCHEMA \"{s}\""),
                    format!("SET search_path TO \"{s}\""),
                ];
                v.extend(many_tables(DbKind::Postgres, 500));
                v.push("SET search_path TO DEFAULT".into());
                exec(&c, &v.join(";\n")).await;
                perf_report(
                    &env,
                    "PostgreSQL",
                    &c,
                    DbKind::Postgres,
                    side(&id, &database, Some(&s)),
                    Some(&id),
                )
                .await;
            },
            async {
                let _ = c
                    .execute(&format!("DROP SCHEMA IF EXISTS \"{s}\" CASCADE"), 0)
                    .await;
            },
        )
        .await;
    }
    if let Some((cfg, pw)) = mysql_from("TEST_MYSQL_ROOT_URL") {
        let id = add(&env, cfg, pw).await;
        let c = open(&env, &id, None).await;
        let d = format!("ss_perf_{}", suffix());
        guarded(
            async {
                exec(&c, &format!("CREATE DATABASE `{d}`")).await;
                let cd = open(&env, &id, Some(&d)).await;
                exec_all(&cd, &many_tables(DbKind::Mysql, 500)).await;
                perf_report(
                    &env,
                    "MySQL",
                    &cd,
                    DbKind::Mysql,
                    side(&id, &d, None),
                    Some(&id),
                )
                .await;
                let _ = cd.close().await;
            },
            async {
                let _ = c
                    .execute(&format!("DROP DATABASE IF EXISTS `{d}`"), 0)
                    .await;
            },
        )
        .await;
    }
}

async fn perf_report(
    env: &Env,
    label: &str,
    c: &Conn,
    kind: DbKind,
    live: Side,
    runner: Option<&str>,
) {
    let t0 = Instant::now();
    let m = save_live(&env.state, &live, "", false, None).await.unwrap();
    let save_ms = t0.elapsed().as_millis();
    let t1 = Instant::now();
    let r = assert_same(env, snap_side(&m.id), live.clone(), "500 tables snapshot").await;
    let cmp_ms = t1.elapsed().as_millis();
    let dump = dump_to(
        env,
        c,
        kind,
        &live.database,
        live.schema.as_deref(),
        &format!("perf-{label}.sql"),
    )
    .await;
    let t2 = Instant::now();
    let f = assert_same(
        env,
        file_side(&dump, runner),
        live.clone(),
        "500 tables .sql",
    )
    .await;
    eprintln!(
        "{label} 500 tables: snapshot saved in {save_ms} ms ({} KiB), snapshot ↔ live compared in {cmp_ms} ms ({} objects); .sql file ({} KiB) ↔ live in {} ms (file side {} ms)",
        m.size / 1024,
        r.objects.len(),
        std::fs::metadata(&dump).unwrap().len() / 1024,
        t2.elapsed().as_millis(),
        f.source.read_ms
    );
}
