//! Data comparison and sync against real databases, through the functions the commands run
//! (`commands::data_diff::{tables_in, compare_in, rows_in, pick_in, script_in, apply_in}`):
//!
//! - a database compared with itself: no differences;
//! - the same rows written differently (decimals with other scales, floats as `1e-1`, `-0`,
//!   JSON with other key order and spacing, timestamps with time zone written in another
//!   zone, upper-case UUIDs and hex, padded `char`…): no differences; a few real changes
//!   (`NULL` → `''`, a trailing space, a row more, a row less) found exactly;
//! - ignored columns, `WHERE` filters and “ignore trailing spaces” change what is found;
//! - a database dumped with the app's own 导出 SQL and loaded into an empty one: no
//!   differences (SQLite: also a copy of `examples/sample.sqlite`, which is checked unchanged);
//! - a target with inserts, updates and deletes to make (foreign keys, a self reference, a
//!   cycle between two tables, identity / auto-increment, generated columns, binary data)
//!   synchronized: compared again, no differences; new rows get ids above the synced ones;
//!   one summary line in the query history;
//! - stopping a sync in the middle, and a sync failing in the middle (a unique key of the
//!   target): everything rolled back, the failing row's key reported;
//! - a production target needs its database name typed.
//!
//! SQLite always runs. PostgreSQL runs with `TEST_PG_URL` (schemas `dd_test_<random>_…`, a
//! database for the dump), MySQL with `TEST_MYSQL_ROOT_URL` (databases `dd_test_<random>_…`).
//! Everything is dropped at the end, also when an assertion fails.
//!
//! `perf_*` (ignored) compare two copies of a 1,000,000-row table with a few hundred
//! differences and print the time and the peak memory:
//! `cargo test --release --test data_diff perf -- --ignored --nocapture`.
// Tests start their own tasks and threads, outside any agent call (no language scope to keep).
#![allow(clippy::disallowed_methods)]

use std::panic::AssertUnwindSafe;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures_util::FutureExt;
use tokio::sync::oneshot;

use db_client_lib::commands::data_diff::{
    apply_in, compare_in, pick_in, rows_in, script_in, tables_in, DataDiffResult, DataDiffs, PickOp,
};
use db_client_lib::data_diff::plan::{ColumnPair, DataOptions, MatchBy, TableOptions};
use db_client_lib::data_diff::run::TableStatus;
use db_client_lib::data_diff::store::{DIFFERENT, ONLY_SOURCE, ONLY_TARGET};
use db_client_lib::drivers::{AnyConnection, DbKind, RelationalConnection};
use db_client_lib::schema_diff::model::Side;
use db_client_lib::ssh::known_hosts::KnownHosts;
use db_client_lib::ssh::SshEnv;
use db_client_lib::state::AppState;
use db_client_lib::store::config::{ConfigStore, ConnectionConfig, Environment, SslMode};
use db_client_lib::store::favorites::Favorites;
use db_client_lib::store::history::{History, HistoryQuery};
use db_client_lib::store::secrets::Secrets;
use db_client_lib::store::settings::Settings;
use db_client_lib::transfer::dump::{self, Content, DumpRequest};
use db_client_lib::transfer::job::{Decision, Job, Progress, Question, Sink};
use db_client_lib::transfer::sqlfile::{self, SqlFileRequest};
use db_client_lib::value::Cell;

struct Env {
    state: AppState,
    diffs: DataDiffs,
    dir: PathBuf,
}

impl Drop for Env {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn env() -> Env {
    let dir = std::env::temp_dir().join(format!("dbclient-dd-{}", uuid::Uuid::new_v4()));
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
    let diffs = DataDiffs::new(dir.join("work"));
    Env {
        state: AppState::new(store, secrets, ssh, history, favorites, settings),
        diffs,
        dir,
    }
}

fn config(kind: DbKind) -> ConnectionConfig {
    ConnectionConfig {
        id: String::new(),
        name: format!("{kind:?} data diff test"),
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

async fn rows(c: &Conn, sql: &str) -> Vec<Vec<String>> {
    match c.execute(sql, 1_000_000).await {
        Ok(mut r) => r
            .pop()
            .map(|r| r.rows)
            .unwrap_or_default()
            .into_iter()
            .map(|row| {
                row.into_iter()
                    .map(|c| match c {
                        Cell::Text(s) => s,
                        Cell::Null => "NULL".into(),
                        other => format!("{other:?}"),
                    })
                    .collect()
            })
            .collect(),
        Err(e) => panic!("{sql}\n→ {e:?}"),
    }
}

async fn one(c: &Conn, sql: &str) -> String {
    rows(c, sql).await.remove(0).remove(0)
}

fn side(conn: &str, db: &str, schema: Option<&str>) -> Side {
    Side::live(conn, db, schema)
}

/// One place to compare: a connection set to it, and its side.
struct Place {
    side: Side,
    conn: Conn,
}

// ---------------------------------------------------------------------------------------
// Comparing
// ---------------------------------------------------------------------------------------

fn options(names: &[String]) -> DataOptions {
    DataOptions {
        tables: names
            .iter()
            .map(|n| TableOptions {
                name: n.clone(),
                ..Default::default()
            })
            .collect(),
        trim_trailing: false,
    }
}

/// Every table both sides have that can be compared.
async fn comparable(env: &Env, s: &Side, t: &Side) -> Vec<String> {
    let list = tables_in(&env.state, s.clone(), t.clone(), &[])
        .await
        .expect("tables");
    list.tables
        .iter()
        .filter(|t| t.reason.is_none() && t.only_in.is_none())
        .map(|t| t.name.clone())
        .collect()
}

async fn compare(env: &Env, s: &Side, t: &Side, opts: DataOptions) -> DataDiffResult {
    let r = compare_in(
        &env.state,
        &env.diffs,
        s.clone(),
        t.clone(),
        opts,
        &Job::quiet(),
    )
    .await
    .expect("compare");
    for t in &r.tables {
        assert_eq!(t.status, TableStatus::Done, "{}: {:?}", t.name, t.error);
    }
    r
}

fn counts(r: &DataDiffResult, table: &str) -> [u64; 3] {
    let t = r
        .tables
        .iter()
        .find(|t| t.name == table)
        .unwrap_or_else(|| {
            panic!(
                "{table} not compared: {:?}",
                r.tables.iter().map(|t| &t.name).collect::<Vec<_>>()
            )
        });
    [
        t.counts.only_source,
        t.counts.only_target,
        t.counts.different,
    ]
}

/// `table: [only source, only target, different]` of every table with differences.
fn differences(r: &DataDiffResult) -> Vec<String> {
    r.tables
        .iter()
        .filter(|t| t.counts.diffs() > 0)
        .map(|t| {
            format!(
                "{}: {:?}",
                t.name,
                [
                    t.counts.only_source,
                    t.counts.only_target,
                    t.counts.different
                ]
            )
        })
        .collect()
}

/// What differs in `table`, readable: `+key` only source, `-key` only target, `~key [cols]`.
async fn described(env: &Env, r: &DataDiffResult, table: &str) -> Vec<String> {
    let t = r.tables.iter().find(|t| t.name == table).unwrap();
    let page = rows_in(
        &env.diffs,
        &r.id,
        table,
        vec![ONLY_SOURCE, ONLY_TARGET, DIFFERENT],
        0,
        2000,
    )
    .await
    .unwrap();
    let key = |cells: &Option<Vec<Cell>>| match cells.as_ref().map(|c| &c[0]) {
        Some(Cell::Text(s)) => s.clone(),
        other => format!("{other:?}"),
    };
    page.rows
        .iter()
        .map(|row| match row.kind {
            ONLY_SOURCE => format!("+{}", key(&row.src)),
            ONLY_TARGET => format!("-{}", key(&row.tgt)),
            _ => {
                let cols: Vec<&str> = row
                    .cols
                    .iter()
                    .map(|&c| t.columns[c as usize].name.as_str())
                    .collect();
                let show = |cells: &Option<Vec<Cell>>| {
                    row.cols
                        .iter()
                        .map(|&c| format!("{:?}", cells.as_ref().unwrap()[c as usize]))
                        .collect::<Vec<_>>()
                        .join(", ")
                };
                format!(
                    "~{} {cols:?} ({} → {})",
                    key(&row.src),
                    show(&row.src),
                    show(&row.tgt)
                )
            }
        })
        .collect()
}

async fn assert_no_differences(env: &Env, s: &Side, t: &Side, what: &str) -> DataDiffResult {
    let names = comparable(env, s, t).await;
    assert!(!names.is_empty(), "{what}: no tables to compare");
    let r = compare(env, s, t, options(&names)).await;
    let mut d = Vec::new();
    for t in r.tables.iter().filter(|t| t.counts.diffs() > 0) {
        d.push(format!(
            "{}: {:?}",
            t.name,
            described(env, &r, &t.name).await
        ));
    }
    assert!(
        d.is_empty(),
        "{what}: expected no differences, got\n{}",
        d.join("\n")
    );
    let rows: u64 = r.tables.iter().map(|t| t.counts.source_rows).sum();
    assert!(rows > 0, "{what}: no rows compared");
    eprintln!(
        "{what}: {} tables, {rows} rows, {} ms",
        r.tables.len(),
        r.elapsed_ms
    );
    r
}

// ---------------------------------------------------------------------------------------
// Fixtures
// ---------------------------------------------------------------------------------------

fn types_ddl(k: DbKind) -> Vec<String> {
    match k {
        DbKind::Postgres => vec![
            "CREATE TYPE mood AS ENUM ('sad', 'ok', 'happy')".into(),
            "CREATE TABLE types (id int PRIMARY KEY, i2 smallint, i8 bigint, num numeric(20,6), numf numeric, f4 real, f8 double precision, \
             bo boolean, t text, vc varchar(20), ch char(5), u uuid, j json, jb jsonb, d date, ts timestamp(6), tz timestamptz, tm time, \
             ttz timetz, iv interval, by bytea, ia int[], ta text[], m mood, ip inet)"
                .into(),
        ],
        DbKind::Mysql => vec![
            "CREATE TABLE types (id int PRIMARY KEY, i2 smallint, i8 bigint, ub bigint unsigned, num decimal(20,6), f4 float, f8 double, \
             bo boolean, t text, vc varchar(20), ch char(5), u char(36), j json, d date, dt datetime(6), ts timestamp(6) NULL, tm time(3), \
             yr year, bl blob, vb varbinary(16), e enum('sad','ok','happy'), st set('x','y','z'), bt bit(8)) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4"
                .into(),
        ],
        _ => vec![
            "CREATE TABLE types (id INTEGER PRIMARY KEY, i2 INTEGER, i8 INTEGER, r REAL, n NUMERIC, t TEXT, vc VARCHAR(20), b BLOB, \
             d DATE, ts DATETIME, j JSON, bo BOOLEAN, anyc)"
                .into(),
        ],
    }
}

/// The rows of `types`. `alt`: the same values written differently, plus real changes:
/// row 2 `t` NULL → '', row 4 `vc` 'x' → 'x  ', row 7 missing, row 1000 more.
fn types_rows(k: DbKind, alt: bool) -> Vec<String> {
    let mut v = Vec::new();
    let pick = |a: &'static str, b: &'static str| if alt { b } else { a };
    match k {
        DbKind::Postgres => {
            v.push(format!(
                "INSERT INTO types VALUES (1, 1, 9007199254740993, {}, {}, {}, {}, {}, 'hello', 'abc', {}, {}, {}, {}, '2024-02-29', \
                 '2024-01-01 12:00:00.123456', {}, {}, '12:00:00+05:30', '1 day 02:03:04', {}, {}, {}, 'happy', {})",
                pick("123.456", "123.4560"),
                pick("1.10", "1.1"),
                pick("0.1", "1e-1"),
                pick("0.1", "'1e-1'"),
                pick("true", "'t'"),
                pick("'ab'", "'ab   '"),
                pick("'A0EEBC99-9C0B-4EF8-BB6D-6BB9BD380A11'", "'a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11'"),
                pick(r#"'{"b": 1, "a": [1, 2.50]}'"#, r#"'{"a":[1,2.5],"b":1}'"#),
                pick(r#"'{"a": 1, "b": [true, null]}'"#, r#"'{"b":[true,null],"a":1}'"#),
                pick("'2024-01-01 12:00:00+08'", "'2024-01-01 04:00:00Z'"),
                pick("'23:59:59.5'", "'23:59:59.500'"),
                pick(r"'\xdeadbeef'", r"'\xDEADBEEF'"),
                pick("'{1,2,NULL}'", "ARRAY[1, 2, NULL]"),
                pick(r#"'{"a b","c,d",""}'"#, "ARRAY['a b', 'c,d', '']"),
                pick("'10.0.0.1'", "'10.0.0.1/32'"),
            ));
            v.push(format!(
                "INSERT INTO types (id, t, vc) VALUES (2, {}, '')",
                pick("NULL", "''")
            ));
            v.push(format!(
                "INSERT INTO types VALUES (3, -32768, -9223372036854775808, -0.000001, {}, {}, 'NaN', false, E'multi\\nline ''q'' \\\\ 中文 😀', ' lead', 'x', \
                 NULL, '\"str\"', 'null', '0001-01-01', '1900-01-01 00:00:00', {}, '00:00', '00:00:00-08', '-1 mons +3 days', '\\x', '{{}}', '{{}}', 'sad', '::1')",
                pick("1e20", "100000000000000000000"),
                pick("'-0'", "0"),
                pick("'1969-12-31 23:59:59.999999+00'", "'1970-01-01 07:59:59.999999+08'"),
            ));
            v.push(format!("INSERT INTO types (id, i2, i8, num, numf, f4, f8, t, vc) VALUES (4, 0, 0, 0, 0, 'Infinity', '-Infinity', '', {})", pick("'x'", "'x  '")));
        }
        DbKind::Mysql => {
            v.push("SET time_zone = '+00:00'".into());
            if alt {
                // The same instant, written in another zone.
                v.push("SET time_zone = '+08:00'".into());
            }
            v.push(format!(
                "INSERT INTO types VALUES (1, 1, 9007199254740993, 18446744073709551615, {}, {}, {}, {}, 'hello', 'abc', {}, 'A0EEBC99-9C0B-4EF8-BB6D-6BB9BD380A11', \
                 {}, '2024-02-29', '2024-01-01 12:00:00.123456', {}, '23:59:59.5', 2024, {}, X'00', {}, {}, b'10101010')",
                pick("123.456", "'123.4560'"),
                pick("0.1", "1e-1"),
                pick("0.1", "1e-1"),
                pick("true", "1"),
                pick("'ab'", "'ab  '"),
                pick(r#"'{"b": 1, "a": [1, 2.50]}'"#, r#"'{"a":[1,2.5],"b":1}'"#),
                pick("'2024-01-01 12:00:00.5'", "'2024-01-01 20:00:00.5'"),
                pick("X'DEADBEEF'", "X'deadbeef'"),
                pick("'happy'", "3"),
                pick("'x,z'", "'z,x'"),
            ));
            v.push("SET time_zone = '+00:00'".into());
            v.push(format!(
                "INSERT INTO types (id, t, vc) VALUES (2, {}, '')",
                pick("NULL", "''")
            ));
            v.push(format!(
                "INSERT INTO types VALUES (3, -32768, -9223372036854775808, 0, -0.000001, {}, 1.7976931348623157e308, false, 'multi\\nline ''q'' \\\\ 中文 😀', ' lead', 'x', \
                 NULL, '\"str\"', '1000-01-01', '1000-01-01 00:00:00', '1970-01-01 00:00:01', '-838:59:59', 1901, X'', X'', 'sad', '', b'0')",
                pick("-0.0", "0")
            ));
            v.push(format!("INSERT INTO types (id, i2, i8, num, f4, f8, t, vc, j) VALUES (4, 0, 0, 0, 0, 0, '', {}, 'null')", pick("'x'", "'x  '")));
        }
        _ => {
            v.push(format!(
                "INSERT INTO types VALUES (1, 1, 9007199254740993, {}, {}, 'hello', 'abc', {}, '2024-02-29', '2024-01-01 12:00:00', '{{\"b\": 1, \"a\": [1, 2.50]}}', 1, {})",
                pick("0.1", "1e-1"),
                pick("123.456", "'123.4560'"),
                pick("X'DEADBEEF'", "X'deadbeef'"),
                pick("1", "1.0"),
            ));
            v.push(format!(
                "INSERT INTO types (id, t, vc) VALUES (2, {}, '')",
                pick("NULL", "''")
            ));
            v.push(format!(
                "INSERT INTO types VALUES (3, -32768, -9223372036854775808, {}, 1e20, 'multi\nline ''q'' \\ 中文 😀', ' lead', X'', '0001-01-01', NULL, 'null', 0, 'text')",
                pick("-0.0", "0.0")
            ));
            v.push(format!("INSERT INTO types (id, i2, i8, r, n, t, vc, anyc) VALUES (4, 0, 0, 0, 0, '', {}, X'01')", pick("'x'", "'x  '")));
        }
    }
    let filler: Vec<String> = (5..=200)
        .filter(|&i| !(alt && i == 7))
        .map(|i| format!("({i}, {}, 'row {i}', 'v{i}')", i * 1000))
        .collect();
    v.push(format!(
        "INSERT INTO types (id, i8, t, vc) VALUES {}",
        filler.join(", ")
    ));
    if alt {
        v.push("INSERT INTO types (id, t) VALUES (1000, 'only in the target')".into());
    }
    v
}

fn sync_ddl(k: DbKind) -> Vec<String> {
    match k {
        DbKind::Postgres => vec![
            "CREATE TABLE authors (id serial PRIMARY KEY, name text NOT NULL, born date, rating numeric(4,2))".into(),
            "CREATE TABLE books (id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY, author_id int NOT NULL REFERENCES authors(id), title text NOT NULL, \
             price numeric(10,2), doubled numeric GENERATED ALWAYS AS (price * 2) STORED, cover bytea, tags text[])"
                .into(),
            "CREATE TABLE nodes (id int PRIMARY KEY, parent int REFERENCES nodes(id), label text)".into(),
            "CREATE TABLE teams (id int PRIMARY KEY, captain int)".into(),
            "CREATE TABLE players (id int PRIMARY KEY, team_id int NOT NULL REFERENCES teams(id), name text)".into(),
            "ALTER TABLE teams ADD CONSTRAINT teams_captain_fk FOREIGN KEY (captain) REFERENCES players(id)".into(),
            "CREATE TABLE big (id int PRIMARY KEY, v text)".into(),
        ],
        DbKind::Mysql => vec![
            "CREATE TABLE authors (id int AUTO_INCREMENT PRIMARY KEY, name varchar(50) NOT NULL, born date, rating decimal(4,2)) ENGINE=InnoDB".into(),
            "CREATE TABLE books (id bigint AUTO_INCREMENT PRIMARY KEY, author_id int NOT NULL, title varchar(100) NOT NULL, price decimal(10,2), \
             doubled decimal(12,2) AS (price * 2) STORED, cover blob, tags json, CONSTRAINT books_author_fk FOREIGN KEY (author_id) REFERENCES authors(id)) ENGINE=InnoDB"
                .into(),
            "CREATE TABLE nodes (id int PRIMARY KEY, parent int, label varchar(20), CONSTRAINT nodes_parent_fk FOREIGN KEY (parent) REFERENCES nodes(id)) ENGINE=InnoDB".into(),
            "CREATE TABLE teams (id int PRIMARY KEY, captain int) ENGINE=InnoDB".into(),
            "CREATE TABLE players (id int PRIMARY KEY, team_id int NOT NULL, name varchar(20), CONSTRAINT players_team_fk FOREIGN KEY (team_id) REFERENCES teams(id)) ENGINE=InnoDB".into(),
            "ALTER TABLE teams ADD CONSTRAINT teams_captain_fk FOREIGN KEY (captain) REFERENCES players(id)".into(),
            "CREATE TABLE big (id int PRIMARY KEY, v varchar(40)) ENGINE=InnoDB".into(),
        ],
        _ => vec![
            "CREATE TABLE authors (id INTEGER PRIMARY KEY AUTOINCREMENT, name TEXT NOT NULL, born DATE, rating NUMERIC)".into(),
            "CREATE TABLE books (id INTEGER PRIMARY KEY, author_id INTEGER NOT NULL REFERENCES authors(id), title TEXT NOT NULL, price NUMERIC, \
             doubled NUMERIC GENERATED ALWAYS AS (price * 2) STORED, cover BLOB, tags TEXT)"
                .into(),
            "CREATE TABLE nodes (id INTEGER PRIMARY KEY, parent INTEGER REFERENCES nodes(id), label TEXT)".into(),
            "CREATE TABLE teams (id INTEGER PRIMARY KEY, captain INTEGER REFERENCES players(id))".into(),
            "CREATE TABLE players (id INTEGER PRIMARY KEY, team_id INTEGER NOT NULL REFERENCES teams(id), name TEXT)".into(),
            "CREATE TABLE big (id INTEGER PRIMARY KEY, v TEXT)".into(),
        ],
    }
}

const BIG: usize = 30_000;

/// Rows of the sync tables: the source's (`target` false) or the target's.
fn sync_rows(k: DbKind, target: bool) -> Vec<String> {
    let bytes = |hex: &str| {
        if k == DbKind::Postgres {
            format!("'\\x{hex}'")
        } else {
            format!("X'{hex}'")
        }
    };
    let tags = |t: &[&str]| match k {
        DbKind::Postgres => format!("'{{{}}}'", t.join(",")),
        _ => format!(
            "'[{}]'",
            t.iter()
                .map(|x| format!("\"{x}\""))
                .collect::<Vec<_>>()
                .join(",")
        ),
    };
    let books = if k == DbKind::Postgres {
        "INSERT INTO books (id, author_id, title, price, cover, tags) OVERRIDING SYSTEM VALUE VALUES"
    } else {
        "INSERT INTO books (id, author_id, title, price, cover, tags) VALUES"
    };
    let mut v = Vec::new();
    if !target {
        v.push("INSERT INTO authors VALUES (1, 'Ann', '1970-01-02', 4.5), (2, 'Bob', NULL, 3), (3, 'Cy', '1980-05-06', NULL)".into());
        v.push(format!(
            "{books} (1, 1, 'A1', 10.5, {}, {}), (2, 1, 'A2', NULL, NULL, {}), (3, 3, 'C1', 7, {}, NULL), (50, 3, 'C2', 1.25, NULL, NULL)",
            bytes("0001ff"),
            tags(&["x", "y"]),
            tags(&[]),
            bytes("")
        ));
        v.push(
            "INSERT INTO nodes VALUES (1, NULL, 'root'), (2, 1, 'a'), (3, 2, 'b'), (4, 1, 'c')"
                .into(),
        );
        v.push("INSERT INTO teams VALUES (1, NULL), (2, NULL)".into());
        v.push("INSERT INTO players VALUES (10, 1, 'p10'), (11, 2, 'p11'), (12, 1, 'p12')".into());
        v.push("UPDATE teams SET captain = 10 WHERE id = 1".into());
        v.push("UPDATE teams SET captain = 11 WHERE id = 2".into());
        for chunk in (1..=BIG).collect::<Vec<_>>().chunks(1000) {
            v.push(format!(
                "INSERT INTO big VALUES {}",
                chunk
                    .iter()
                    .map(|i| format!("({i}, 'big {i}')"))
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
    } else {
        v.push("INSERT INTO authors VALUES (1, 'Ann', '1970-01-02', 4.50), (2, 'Bobby', NULL, 3), (4, 'Del', NULL, 1)".into());
        v.push(format!("{books} (1, 1, 'A1', 10.50, {}, {}), (2, 1, 'A2', 9, NULL, {}), (5, 4, 'D1', 1, NULL, NULL)", bytes("0001FF"), tags(&["x", "y"]), tags(&[])));
        v.push("INSERT INTO nodes VALUES (1, NULL, 'root'), (2, 1, 'a'), (5, 2, 'gone'), (6, 5, 'gone2')".into());
        v.push("INSERT INTO teams VALUES (1, NULL), (3, NULL)".into());
        v.push("INSERT INTO players VALUES (10, 1, 'p10'), (13, 3, 'p13')".into());
        v.push("UPDATE teams SET captain = 13 WHERE id = 3".into());
        // 300 rows to update in one table (statements sent in groups).
        v.push(format!(
            "INSERT INTO big VALUES {}",
            (1..=300)
                .map(|i| format!("({i}, 'old {i}')"))
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    v
}

/// A source with rows a unique key of the target rejects.
fn failing(k: DbKind, target: bool) -> Vec<String> {
    let text = if k == DbKind::Mysql {
        "varchar(20)"
    } else {
        "text"
    };
    let mut v = vec![
        format!("CREATE TABLE p (id int PRIMARY KEY, v {text})"),
        format!(
            "CREATE TABLE u (id int PRIMARY KEY, code {text}{})",
            if target { " UNIQUE" } else { "" }
        ),
    ];
    if target {
        v.push(format!(
            "INSERT INTO p VALUES {}",
            (1..=10)
                .map(|i| format!("({i}, 'p{i}{}')", if i == 1 { " changed" } else { "" }))
                .collect::<Vec<_>>()
                .join(", ")
        ));
    } else {
        v.push(format!(
            "INSERT INTO p VALUES {}",
            (1..=50)
                .map(|i| format!("({i}, 'p{i}')"))
                .collect::<Vec<_>>()
                .join(", ")
        ));
        v.push(format!(
            "INSERT INTO u VALUES {}",
            (1..=20)
                .map(|i| format!(
                    "({i}, '{}')",
                    if i == 13 {
                        "c3".to_owned()
                    } else {
                        format!("c{i}")
                    }
                ))
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    v
}

// ---------------------------------------------------------------------------------------
// The checks every database goes through
// ---------------------------------------------------------------------------------------

/// Cancels the job once the sync has changed some rows.
struct CancelSoon(Mutex<Option<Arc<Job>>>);

impl Sink for CancelSoon {
    fn progress(&self, p: &Progress) {
        if p.stage.starts_with("同步") && p.rows > 0 {
            if let Some(j) = self.0.lock().unwrap().as_ref() {
                j.cancel();
            }
        }
    }
    fn ask(&self, _: Question, answer: oneshot::Sender<Decision>) {
        let _ = answer.send(Decision::Abort);
    }
}

fn names(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| s.to_string()).collect()
}

/// a = source fixture, b = the same written differently with a few real changes.
async fn check_values(env: &Env, k: DbKind, a: &Place, b: &Place) {
    assert_no_differences(env, &a.side, &a.side, &format!("{k:?} self")).await;
    let r = compare(env, &a.side, &b.side, options(&names(&["types"]))).await;
    let mut d = described(env, &r, "types").await;
    d.sort();
    assert_eq!(
        d,
        [
            "+7",
            "-1000",
            "~2 [\"t\"] (Null → Text(\"\"))",
            "~4 [\"vc\"] (Text(\"x\") → Text(\"x  \"))"
        ],
        "{k:?}: written differently but the same"
    );
    assert_eq!(counts(&r, "types"), [1, 1, 2]);
    let t = &r.tables[0];
    assert_eq!((t.counts.source_rows, t.counts.target_rows), (200, 200));

    // Trailing spaces ignored.
    let mut o = options(&names(&["types"]));
    o.trim_trailing = true;
    assert_eq!(
        counts(&compare(env, &a.side, &b.side, o).await, "types"),
        [1, 1, 1]
    );
    // A column ignored, a filter.
    let o = DataOptions {
        tables: vec![TableOptions {
            name: "types".into(),
            ignore: vec!["t".into()],
            filter: Some("id <> 7 AND id < 1000".into()),
            ..Default::default()
        }],
        trim_trailing: false,
    };
    let r = compare(env, &a.side, &b.side, o).await;
    assert_eq!(counts(&r, "types"), [0, 0, 1]);
    assert!(r.tables[0]
        .columns
        .iter()
        .all(|c| c.name != "t" || c.role != db_client_lib::data_diff::plan::Role::Compared));
    // A bad filter is an error of that table, not a crash.
    let o = DataOptions {
        tables: vec![TableOptions {
            name: "types".into(),
            ignore: vec![],
            filter: Some("no_such_column = 1".into()),
            ..Default::default()
        }],
        trim_trailing: false,
    };
    let r = compare_in(
        &env.state,
        &env.diffs,
        a.side.clone(),
        b.side.clone(),
        o,
        &Job::quiet(),
    )
    .await;
    match r {
        Ok(r) => assert_eq!(r.tables[0].status, TableStatus::Error, "{:?}", r.tables[0]),
        Err(e) => eprintln!("bad filter: {}", e.message),
    }
}

async fn wait_history(env: &Env, conn_id: &str) -> Vec<String> {
    for _ in 0..100 {
        let v = env
            .state
            .history
            .list(&HistoryQuery {
                search: Some("数据同步".into()),
                conn_id: Some(conn_id.into()),
                ..Default::default()
            })
            .unwrap();
        if !v.is_empty() {
            return v.into_iter().map(|e| e.statement).collect();
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    Vec::new()
}

/// Sync a → t (the sync fixture): stopped once, then all of it.
async fn check_sync(env: &Env, k: DbKind, a: &Place, t: &Place, confirm: Option<String>) {
    let tables = names(&[
        "authors", "books", "big", "nodes", "players", "teams", "types",
    ]);
    let r = compare(env, &a.side, &t.side, options(&tables)).await;
    assert_eq!(counts(&r, "authors"), [1, 1, 1]);
    assert_eq!(counts(&r, "books"), [2, 1, 1]);
    assert_eq!(counts(&r, "nodes"), [2, 2, 0]);
    assert_eq!(counts(&r, "teams"), [1, 1, 1]);
    assert_eq!(counts(&r, "players"), [2, 1, 0]);
    assert_eq!(counts(&r, "big"), [BIG as u64 - 300, 0, 300]);
    assert_eq!(counts(&r, "types"), [0, 0, 0]);
    let books = described(env, &r, "books").await;
    assert!(
        books.contains(&"~2 [\"price\"] (Null → Text(\"9.00\"))".to_owned())
            || books.iter().any(|b| b.starts_with("~2 [\"price\"]")),
        "{books:?}"
    );
    // The generated column is not compared.
    assert!(
        r.tables
            .iter()
            .find(|t| t.name == "books")
            .unwrap()
            .not_compared
            .iter()
            .any(|n| n.column == "doubled"),
        "{:?}",
        r.tables
            .iter()
            .find(|t| t.name == "books")
            .unwrap()
            .not_compared
    );

    // Deletes are not picked by default.
    let picks = pick_in(&env.diffs, &r.id, None, None).await.unwrap();
    let total: u64 = picks.iter().map(|p| p.picked.delete).sum();
    assert_eq!(total, 0, "deletes picked by default");
    // Deleting parents while child rows that may reference them stay is flagged.
    pick_in(
        &env.diffs,
        &r.id,
        Some("authors"),
        Some(PickOp::Kind {
            kind: ONLY_TARGET,
            on: true,
        }),
    )
    .await
    .unwrap();
    let partial = script_in(&env.state, &env.diffs, &r.id).await.unwrap();
    assert!(
        partial.warnings.iter().any(|w| w.starts_with("表 books ")),
        "{:?}",
        partial.warnings
    );
    for name in ["authors", "books", "nodes", "teams", "players"] {
        pick_in(
            &env.diffs,
            &r.id,
            Some(name),
            Some(PickOp::Kind {
                kind: ONLY_TARGET,
                on: true,
            }),
        )
        .await
        .unwrap();
    }
    let script = script_in(&env.state, &env.diffs, &r.id).await.unwrap();
    assert_eq!(
        (
            script.picked.insert,
            script.picked.update,
            script.picked.delete
        ),
        (BIG as u64 - 292, 303, 6),
        "{:?}",
        script.tables
    );
    assert!(script.warnings.is_empty(), "{:?}", script.warnings);
    assert!(script.truncated, "a 30,000-row script is previewed in part");
    let text = std::fs::read_to_string(&script.path).unwrap();
    if std::env::var("DD_SHOW").is_ok() {
        eprintln!(
            "{}",
            text.lines()
                .filter(|l| !l.contains("'big "))
                .collect::<Vec<_>>()
                .join("\n")
        );
    }
    assert!(!text.contains("doubled"), "generated column written");
    let pos = |needle: &str| {
        text.find(needle)
            .unwrap_or_else(|| panic!("{needle} not in the script"))
    };
    // Parents first when inserting, children first when deleting.
    assert!(pos("-- authors · 插入") < pos("-- books · 插入"));
    assert!(pos("-- books · 删除") < pos("-- authors · 删除"));
    assert!(pos("-- players · 插入") < pos("-- authors · 更新"));
    if k == DbKind::Postgres {
        assert!(text.contains("OVERRIDING SYSTEM VALUE"), "identity column");
        assert!(text.contains("setval"), "sequences moved");
    }
    assert!(!script.notes.is_empty(), "the cycles are explained");
    eprintln!(
        "{k:?}: script {} statements, {} bytes; notes {:?}",
        script.statements, script.bytes, script.notes
    );

    // Stopped in the middle: nothing changed.
    let sink = Arc::new(CancelSoon(Mutex::new(None)));
    let job = Job::new("cancel", sink.clone());
    *sink.0.lock().unwrap() = Some(job.clone());
    let out = apply_in(&env.state, &env.diffs, &r.id, confirm.clone(), &job)
        .await
        .unwrap();
    assert!(
        out.outcome.cancelled && out.outcome.rolled_back && !out.outcome.ok,
        "{:?}",
        out.outcome
    );
    assert_eq!(one(&t.conn, "SELECT count(*) FROM big").await, "300");
    assert_eq!(
        one(&t.conn, "SELECT v FROM big WHERE id = 299").await,
        "old 299"
    );
    assert_eq!(
        one(&t.conn, "SELECT name FROM authors WHERE id = 2").await,
        "Bobby"
    );
    assert_eq!(one(&t.conn, "SELECT count(*) FROM nodes").await, "4");

    // The production check.
    if confirm.is_some() {
        let e = apply_in(
            &env.state,
            &env.diffs,
            &r.id,
            Some("wrong".into()),
            &Job::quiet(),
        )
        .await
        .unwrap_err();
        assert!(e.message.contains("生产"), "{}", e.message);
    }

    // All of it.
    let out = apply_in(&env.state, &env.diffs, &r.id, confirm, &Job::quiet())
        .await
        .unwrap();
    assert!(out.outcome.ok, "{:?}", out.outcome);
    assert_eq!(
        (
            out.outcome.inserted,
            out.outcome.updated,
            out.outcome.deleted
        ),
        (BIG as u64 - 292, 303, 6)
    );
    let after = out.after.expect("compared again");
    assert!(
        differences(&after).is_empty(),
        "after the sync: {:?}",
        differences(&after)
    );
    assert_eq!(after.tables.iter().filter(|t| t.name != "types").count(), 6);
    assert_no_differences(env, &a.side, &t.side, &format!("{k:?} after the sync")).await;
    eprintln!(
        "{k:?}: synced in {} ms ({} statements)",
        out.outcome.elapsed_ms, out.outcome.statements
    );

    // Generated columns computed by the target; new rows get ids above the synced ones.
    assert_eq!(
        one(&t.conn, "SELECT doubled FROM books WHERE id = 50")
            .await
            .trim_end_matches('0')
            .trim_end_matches('.'),
        "2.5"
    );
    let id_of = |table: &str| format!("SELECT max(id) FROM {table}");
    exec(
        &t.conn,
        "INSERT INTO books (author_id, title) VALUES (1, 'new')",
    )
    .await;
    exec(&t.conn, "INSERT INTO authors (name) VALUES ('new')").await;
    let books_id: i64 = one(&t.conn, &id_of("books")).await.parse().unwrap();
    let authors_id: i64 = one(&t.conn, &id_of("authors")).await.parse().unwrap();
    assert!(
        books_id > 50 && authors_id > 3,
        "new ids {books_id}, {authors_id}"
    );
    exec(&t.conn, "DELETE FROM books WHERE title = 'new'").await;
    exec(&t.conn, "DELETE FROM authors WHERE name = 'new'").await;

    // One summary line in the history (and the cancelled run's).
    let h = wait_history(env, &t.side.conn_id).await;
    assert!(
        h.iter().any(|s| s
            == &format!(
                "-- 数据同步：插入 {}、更新 303、删除 6（6 张表）",
                BIG - 292
            )),
        "{h:?}"
    );
    assert!(h.len() <= 2, "{h:?}");
}

/// x → y fails on the target's unique key: rolled back, the row reported.
async fn check_failure(env: &Env, k: DbKind, x: &Place, y: &Place) {
    let r = compare(env, &x.side, &y.side, options(&names(&["p", "u"]))).await;
    assert_eq!(counts(&r, "p"), [40, 0, 1]);
    assert_eq!(counts(&r, "u"), [20, 0, 0]);
    let out = apply_in(&env.state, &env.diffs, &r.id, None, &Job::quiet())
        .await
        .unwrap();
    let o = &out.outcome;
    assert!(!o.ok && o.rolled_back && !o.cancelled, "{o:?}");
    let f = o.failure.as_ref().expect("the failing statement");
    assert_eq!(f.table, "u", "{f:?}");
    assert!(f.key.contains("13"), "{f:?}");
    eprintln!(
        "{k:?} failure: {} / {} / {:?}",
        f.key,
        f.statement,
        o.error.as_ref().map(|e| &e.message)
    );
    assert_eq!(one(&y.conn, "SELECT count(*) FROM p").await, "10");
    assert_eq!(
        one(&y.conn, "SELECT v FROM p WHERE id = 1").await,
        "p1 changed"
    );
    assert_eq!(one(&y.conn, "SELECT count(*) FROM u").await, "0");
    assert!(out.after.is_none());
}

// ---------------------------------------------------------------------------------------
// SQLite
// ---------------------------------------------------------------------------------------

async fn sqlite_place(env: &Env, path: &Path, environment: Environment) -> Place {
    if !path.exists() {
        rusqlite::Connection::open(path).unwrap();
    }
    let mut cfg = config(DbKind::Sqlite);
    cfg.name = path.file_name().unwrap().to_string_lossy().into_owned();
    cfg.file_path = Some(path.display().to_string());
    cfg.environment = environment;
    let id = add(env, cfg, None).await;
    let conn = open(env, &id, None).await;
    Place {
        side: side(&id, "main", None),
        conn,
    }
}

#[tokio::test]
async fn sqlite_data_diff() {
    let env = env();
    let k = DbKind::Sqlite;
    let place = |n: &str| env.dir.join(format!("{n}.sqlite"));
    let a = sqlite_place(&env, &place("a"), Environment::Test).await;
    let b = sqlite_place(&env, &place("b"), Environment::Test).await;
    let t = sqlite_place(&env, &place("t"), Environment::Prod).await;
    for (p, alt, target) in [(&a, false, false), (&b, true, false), (&t, false, true)] {
        exec_all(&p.conn, &types_ddl(k)).await;
        exec_all(&p.conn, &types_rows(k, alt)).await;
        exec_all(&p.conn, &sync_ddl(k)).await;
        exec_all(&p.conn, &sync_rows(k, target)).await;
    }
    check_values(&env, k, &a, &b).await;

    // Dumped and loaded.
    let dump_path = env.dir.join("a.sql");
    let req = DumpRequest {
        database: "main".into(),
        schema: None,
        tables: None,
        content: Content::Both,
        path: dump_path.display().to_string(),
        drop_existing: false,
        rows_per_insert: 100,
    };
    dump::run(a.conn.clone(), k, &req, &Job::quiet())
        .await
        .unwrap();
    let d = sqlite_place(&env, &place("d"), Environment::Test).await;
    sqlfile::run(
        d.conn.clone(),
        k,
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
    assert_no_differences(&env, &a.side, &d.side, "SQLite dump → empty file").await;

    // The sample database, dumped and loaded.
    let sample = Path::new(env!("CARGO_MANIFEST_DIR")).join("../examples/sample.sqlite");
    let before = std::fs::read(&sample).unwrap();
    std::fs::copy(&sample, place("sample")).unwrap();
    let s = sqlite_place(&env, &place("sample"), Environment::Test).await;
    let dump_path = env.dir.join("sample.sql");
    let req = DumpRequest {
        path: dump_path.display().to_string(),
        ..req
    };
    dump::run(s.conn.clone(), k, &req, &Job::quiet())
        .await
        .unwrap();
    let s2 = sqlite_place(&env, &place("sample2"), Environment::Test).await;
    sqlfile::run(
        s2.conn.clone(),
        k,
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
    assert_no_differences(&env, &s.side, &s2.side, "sample.sqlite dump → empty file").await;
    assert_eq!(
        std::fs::read(&sample).unwrap(),
        before,
        "examples/sample.sqlite must not change"
    );

    // The target is a production connection: its name must be typed.
    check_sync(&env, k, &a, &t, Some("main".into())).await;

    let x = sqlite_place(&env, &place("x"), Environment::Test).await;
    let y = sqlite_place(&env, &place("y"), Environment::Test).await;
    exec_all(&x.conn, &failing(k, false)).await;
    exec_all(&y.conn, &failing(k, true)).await;
    check_failure(&env, k, &x, &y).await;
    let x2 = sqlite_place(&env, &place("x2"), Environment::Test).await;
    let y2 = sqlite_place(&env, &place("y2"), Environment::Test).await;
    check_keyless(&env, k, &x2, &y2).await;
    for p in [a, b, t, d, s, s2, x, y, x2, y2] {
        let _ = p.conn.close().await;
    }
}

// ---------------------------------------------------------------------------------------
// PostgreSQL
// ---------------------------------------------------------------------------------------

#[tokio::test]
async fn postgres_data_diff() {
    let Some((cfg, pw)) = pg_from_env() else {
        eprintln!("TEST_PG_URL not set; skipping");
        return;
    };
    let database = cfg.database.clone().unwrap_or_else(|| "postgres".into());
    let env = env();
    let k = DbKind::Postgres;
    let id = add(&env, cfg, pw).await;
    let c = open(&env, &id, Some(&database)).await;
    let p = format!("dd_test_{}", suffix());
    let schemas: Vec<String> = ["a", "b", "t", "x", "y", "kx", "ky"]
        .iter()
        .map(|s| format!("{p}_{s}"))
        .collect();
    let new_db = p.clone();
    guarded(
        async {
            let mut places = Vec::new();
            for s in &schemas {
                exec(&c, &format!("CREATE SCHEMA \"{s}\"")).await;
                let conn = open(&env, &id, Some(&database)).await;
                exec(&conn, &format!("SET search_path TO \"{s}\"")).await;
                places.push(Place {
                    side: side(&id, &database, Some(s)),
                    conn,
                });
            }
            let (a, b, t, x, y) = (&places[0], &places[1], &places[2], &places[3], &places[4]);
            for (pl, alt, target) in [(a, false, false), (b, true, false), (t, false, true)] {
                exec_all(&pl.conn, &types_ddl(k)).await;
                exec_all(&pl.conn, &types_rows(k, alt)).await;
                exec_all(&pl.conn, &sync_ddl(k)).await;
                exec_all(&pl.conn, &sync_rows(k, target)).await;
            }
            check_values(&env, k, a, b).await;

            // Dumped and loaded into a new database.
            let dump_path = env.dir.join("pg.sql");
            let req = DumpRequest {
                database: database.clone(),
                schema: Some(schemas[0].clone()),
                tables: None,
                content: Content::Both,
                path: dump_path.display().to_string(),
                drop_existing: false,
                rows_per_insert: 100,
            };
            dump::run(c.clone(), k, &req, &Job::quiet()).await.unwrap();
            exec(&c, &format!("CREATE DATABASE \"{new_db}\"")).await;
            let c2 = open(&env, &id, Some(&new_db)).await;
            sqlfile::run(
                c2.clone(),
                k,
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
            assert_no_differences(
                &env,
                &a.side,
                &side(&id, &new_db, Some(&schemas[0])),
                "PostgreSQL dump → new database",
            )
            .await;

            check_sync(&env, k, a, t, None).await;
            exec_all(&x.conn, &failing(k, false)).await;
            exec_all(&y.conn, &failing(k, true)).await;
            check_failure(&env, k, x, y).await;
            check_keyless(&env, k, &places[5], &places[6]).await;
            for pl in places {
                let _ = pl.conn.close().await;
            }
        },
        async {
            for s in &schemas {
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
async fn mysql_data_diff() {
    let Some((cfg, pw)) = mysql_from("TEST_MYSQL_ROOT_URL") else {
        eprintln!("TEST_MYSQL_ROOT_URL not set; skipping (creating databases needs root)");
        return;
    };
    let env = env();
    let k = DbKind::Mysql;
    let id = add(&env, cfg, pw).await;
    let c = open(&env, &id, None).await;
    let p = format!("dd_test_{}", suffix());
    let dbs: Vec<String> = ["a", "b", "t", "x", "y", "d", "kx", "ky"]
        .iter()
        .map(|s| format!("{p}_{s}"))
        .collect();
    guarded(
        async {
            let mut places = Vec::new();
            for d in &dbs {
                exec(
                    &c,
                    &format!("CREATE DATABASE `{d}` DEFAULT CHARSET utf8mb4"),
                )
                .await;
                places.push(Place {
                    side: side(&id, d, None),
                    conn: open(&env, &id, Some(d)).await,
                });
            }
            let (a, b, t, x, y, d) = (
                &places[0], &places[1], &places[2], &places[3], &places[4], &places[5],
            );
            for (pl, alt, target) in [(a, false, false), (b, true, false), (t, false, true)] {
                exec_all(&pl.conn, &types_ddl(k)).await;
                exec_all(&pl.conn, &types_rows(k, alt)).await;
                exec_all(&pl.conn, &sync_ddl(k)).await;
                exec_all(&pl.conn, &sync_rows(k, target)).await;
            }
            check_values(&env, k, a, b).await;

            let dump_path = env.dir.join("my.sql");
            let req = DumpRequest {
                database: dbs[0].clone(),
                schema: None,
                tables: None,
                content: Content::Both,
                path: dump_path.display().to_string(),
                drop_existing: false,
                rows_per_insert: 100,
            };
            dump::run(a.conn.clone(), k, &req, &Job::quiet())
                .await
                .unwrap();
            sqlfile::run(
                d.conn.clone(),
                k,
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
            assert_no_differences(&env, &a.side, &d.side, "MySQL dump → new database").await;

            check_sync(&env, k, a, t, None).await;
            exec_all(&x.conn, &failing(k, false)).await;
            exec_all(&y.conn, &failing(k, true)).await;
            check_failure(&env, k, x, y).await;
            check_keyless(&env, k, &places[6], &places[7]).await;
            for pl in places {
                let _ = pl.conn.close().await;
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
// Tables without a key, key columns picked by hand, tables and columns paired by hand (1.2.0)
// ---------------------------------------------------------------------------------------

fn keyless_ddl(k: DbKind) -> Vec<String> {
    let (real, json, text) = match k {
        DbKind::Postgres => ("real", "json", "varchar(20)"),
        DbKind::Mysql => ("FLOAT", "JSON", "varchar(20)"),
        _ => ("REAL", "TEXT", "TEXT"),
    };
    vec![
        format!("CREATE TABLE kl_rows (a int, s {text}, f {real}, j {json}, n int)"),
        format!("CREATE TABLE kl_manual (code {text}, v int)"),
        format!("CREATE TABLE people (id int PRIMARY KEY, name {text}, mail {text})"),
        format!("CREATE TABLE persons (pid int PRIMARY KEY, name {text}, email {text})"),
    ]
}

fn keyless_rows(k: DbKind, target: bool) -> Vec<String> {
    // SQLite has no JSON type: the column is text, compared as text.
    let spaced = if k == DbKind::Sqlite {
        "{\"k\":1}"
    } else {
        "{\"k\": 1}"
    };
    let rows: &[&str] = if target {
        &[
            // One of the two equal rows; 'B' and 'b' (a case-insensitive collation would
            // call them equal); three of the NULL row, one of which the source has; a row
            // the source lacks. The JSON is written differently (same value).
            "INSERT INTO kl_rows VALUES (1, 'a', 0.1, '<spaced>', NULL)",
            "INSERT INTO kl_rows VALUES (2, 'b', 1.5, '[1, 2]', 7)",
            "INSERT INTO kl_rows VALUES (2, 'B', 1.5, '[1,2]', 7)",
            "INSERT INTO kl_rows VALUES (3, 'c', NULL, NULL, NULL)",
            "INSERT INTO kl_rows VALUES (3, 'c', NULL, NULL, NULL)",
            "INSERT INTO kl_rows VALUES (3, 'c', NULL, NULL, NULL)",
            "INSERT INTO kl_rows VALUES (9, 'z', 2.25, '{}', 1)",
            "INSERT INTO kl_manual VALUES ('x', 5)",
            "INSERT INTO kl_manual VALUES ('z', 3)",
            "INSERT INTO persons VALUES (1, 'A', 'old')",
            "INSERT INTO persons VALUES (3, 'C', 'c@x')",
        ]
    } else {
        &[
            "INSERT INTO kl_rows VALUES (1, 'a', 0.1, '{\"k\":1}', NULL)",
            "INSERT INTO kl_rows VALUES (1, 'a', 0.1, '{\"k\":1}', NULL)",
            "INSERT INTO kl_rows VALUES (2, 'B', 1.5, '[1,2]', 7)",
            "INSERT INTO kl_rows VALUES (3, 'c', NULL, NULL, NULL)",
            "INSERT INTO kl_manual VALUES ('x', 1)",
            "INSERT INTO kl_manual VALUES ('y', 2)",
            "INSERT INTO people VALUES (1, 'A', 'a@x')",
            "INSERT INTO people VALUES (2, 'B', 'b@x')",
        ]
    };
    rows.iter().map(|s| s.replace("<spaced>", spaced)).collect()
}

fn keyless_options() -> DataOptions {
    DataOptions {
        tables: vec![
            TableOptions {
                name: "kl_rows".into(),
                ..Default::default()
            },
            TableOptions {
                name: "kl_manual".into(),
                key: vec!["code".into()],
                ..Default::default()
            },
            TableOptions {
                name: "people".into(),
                target: Some("persons".into()),
                columns: vec![
                    ColumnPair {
                        source: "id".into(),
                        target: "pid".into(),
                    },
                    ColumnPair {
                        source: "mail".into(),
                        target: "email".into(),
                    },
                ],
                ..Default::default()
            },
        ],
        trim_trailing: false,
    }
}

async fn check_keyless(env: &Env, k: DbKind, x: &Place, y: &Place) {
    exec_all(&x.conn, &keyless_ddl(k)).await;
    exec_all(&x.conn, &keyless_rows(k, false)).await;
    exec_all(&y.conn, &keyless_ddl(k)).await;
    exec_all(&y.conn, &keyless_rows(k, true)).await;
    // The source side has `persons` too (empty) and the target `people` (empty): paired by
    // hand, people goes to persons and the two empty ones are left alone.
    let plain = tables_in(&env.state, x.side.clone(), y.side.clone(), &[])
        .await
        .unwrap();
    let info = |l: &db_client_lib::commands::data_diff::TablesOut, n: &str| {
        l.tables.iter().find(|t| t.name == n).cloned().unwrap()
    };
    assert_eq!(info(&plain, "kl_rows").match_by, Some(MatchBy::Row));
    assert_eq!(info(&plain, "kl_manual").match_by, Some(MatchBy::Row));
    assert_eq!(info(&plain, "people").match_by, Some(MatchBy::Key));
    let paired = tables_in(
        &env.state,
        x.side.clone(),
        y.side.clone(),
        &keyless_options().tables,
    )
    .await
    .unwrap();
    let people = info(&paired, "people");
    assert_eq!(people.target.as_deref(), Some("persons"));
    assert_eq!(people.match_text, "主键 (id)");
    assert_eq!(info(&paired, "kl_manual").match_by, Some(MatchBy::Manual));
    assert_eq!(info(&paired, "kl_manual").key_choices, ["code", "v"]);
    assert!(
        info(&paired, "persons").only_in.is_some() || info(&paired, "persons").target.is_none()
    );

    let r = compare(env, &x.side, &y.side, keyless_options()).await;
    let t = |n: &str| r.tables.iter().find(|t| t.name == n).unwrap();
    assert_eq!(t("kl_rows").match_by, MatchBy::Row);
    assert_eq!(t("kl_rows").key_n, 0);
    // Source: a ×2, B, c. Target: a, b, B, c ×3, z.
    assert_eq!(
        counts(&r, "kl_rows"),
        [1, 4, 0],
        "{:?}",
        described(env, &r, "kl_rows").await
    );
    assert_eq!(t("kl_rows").counts.same, 3);
    assert_eq!(counts(&r, "kl_manual"), [1, 1, 1]);
    assert_eq!(t("kl_manual").match_text, "手动选的键 (code)");
    assert_eq!(counts(&r, "people"), [1, 1, 1]);
    assert_eq!(t("people").target.as_deref(), Some("persons"));
    let changed = described(env, &r, "people").await;
    assert!(
        changed.iter().any(|d| d.starts_with("~1 [\"mail\"]")),
        "{changed:?}"
    );

    for name in ["kl_rows", "kl_manual", "people"] {
        pick_in(
            &env.diffs,
            &r.id,
            Some(name),
            Some(PickOp::Kind {
                kind: ONLY_TARGET,
                on: true,
            }),
        )
        .await
        .unwrap();
    }
    let script = script_in(&env.state, &env.diffs, &r.id).await.unwrap();
    let text = std::fs::read_to_string(&script.path).unwrap();
    if std::env::var("DD_SHOW").is_ok() {
        eprintln!("{text}");
    }
    // Whole rows: each DELETE takes one row.
    let one_row = match k {
        DbKind::Mysql => "LIMIT 1;",
        DbKind::Postgres => "WHERE ctid = (SELECT ctid FROM",
        _ => "WHERE rowid = (SELECT rowid FROM",
    };
    let deletes: Vec<&str> = text
        .lines()
        .filter(|l| l.starts_with("DELETE") && l.contains("kl_rows"))
        .collect();
    assert_eq!(deletes.len(), 4, "{text}");
    assert!(deletes.iter().all(|d| d.contains(one_row)), "{deletes:?}");
    assert!(deletes.iter().any(|d| d.contains("IS NULL")), "{deletes:?}");
    assert!(text.contains("persons") && text.contains("email"), "{text}");

    let out = apply_in(&env.state, &env.diffs, &r.id, None, &Job::quiet())
        .await
        .unwrap();
    assert!(out.outcome.ok, "{:?}", out.outcome);
    assert_eq!(
        (
            out.outcome.inserted,
            out.outcome.updated,
            out.outcome.deleted
        ),
        (3, 2, 6)
    );
    let after = out.after.expect("compared again");
    assert!(differences(&after).is_empty(), "{:?}", differences(&after));
    // The target holds exactly the source's rows, repeats included.
    assert_eq!(one(&y.conn, "SELECT count(*) FROM kl_rows").await, "4");
    assert_eq!(
        one(&y.conn, "SELECT count(*) FROM kl_rows WHERE a = 1").await,
        "2"
    );
    assert_eq!(
        one(&y.conn, "SELECT count(*) FROM kl_rows WHERE a = 3").await,
        "1"
    );
    let b = if k == DbKind::Mysql {
        "SELECT count(*) FROM kl_rows WHERE BINARY s = 'B'"
    } else {
        "SELECT count(*) FROM kl_rows WHERE s = 'B'"
    };
    assert_eq!(
        one(&y.conn, b).await,
        "1",
        "the 'B' row stays, the 'b' one goes"
    );
    assert_eq!(one(&y.conn, "SELECT count(*) FROM persons").await, "2");
    assert_eq!(
        one(&y.conn, "SELECT email FROM persons WHERE pid = 1").await,
        "a@x"
    );
    assert_eq!(
        one(&y.conn, "SELECT v FROM kl_manual WHERE code = 'x'").await,
        "1"
    );
    let again = compare(env, &x.side, &y.side, keyless_options()).await;
    assert!(differences(&again).is_empty(), "{:?}", differences(&again));
}

// ---------------------------------------------------------------------------------------
// 1,000,000 rows (ignored by default)
// ---------------------------------------------------------------------------------------

/// Runs `f`, printing the time and this process's peak resident memory (sampled with `ps`).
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

const PERF_ROWS: u64 = 1_000_000;

/// Fills `big (id, a, b, c, d)` with PERF_ROWS rows; `alt`: 300 rows differ, 100 missing, 100 more.
fn perf_fill(k: DbKind, alt: bool) -> Vec<String> {
    let n = PERF_ROWS;
    let series = match k {
        DbKind::Postgres => format!("SELECT g AS i FROM generate_series(1, {n}) g"),
        _ => {
            "WITH RECURSIVE d(x) AS (SELECT 0 UNION ALL SELECT x + 1 FROM d WHERE x < 9), \
             s(i) AS (SELECT a.x + 10*b.x + 100*c.x + 1000*e.x + 10000*f.x + 100000*g.x + 1 FROM d a, d b, d c, d e, d f, d g) SELECT i FROM s"
                .to_owned()
        }
    };
    let (text, dec, ts) = match k {
        DbKind::Postgres => ("text", "numeric(12,2)", "timestamptz"),
        DbKind::Mysql => ("varchar(60)", "decimal(12,2)", "datetime(6)"),
        _ => ("TEXT", "NUMERIC", "TEXT"),
    };
    let concat = |a: &str, b: &str| match k {
        DbKind::Mysql => format!("concat({a}, {b})"),
        _ => format!("{a} || {b}"),
    };
    let ts_expr = match k {
        DbKind::Postgres => {
            "timestamptz '2024-01-01 00:00:00+00' + i * interval '1 second'".to_owned()
        }
        DbKind::Mysql => "timestamp '2024-01-01 00:00:00' + interval i second".to_owned(),
        _ => "datetime('2024-01-01', '+' || i || ' seconds')".to_owned(),
    };
    let mut v = vec![format!(
        "CREATE TABLE big (id bigint PRIMARY KEY, a {text}, b {dec}, c {ts}, d int)"
    )];
    let changed = if alt {
        "CASE WHEN i % 3331 = 0 THEN 'changed' ELSE "
    } else {
        ""
    };
    let a_expr = format!(
        "{changed}{}{}",
        concat(
            "'value '",
            &format!("i{}", if k == DbKind::Postgres { "::text" } else { "" })
        ),
        if alt { " END" } else { "" }
    );
    let filter = if alt { " WHERE i % 9973 <> 0" } else { "" };
    v.push(format!("INSERT INTO big (id, a, b, c, d) SELECT i, {a_expr}, i / 100.0, {ts_expr}, i % 1000 FROM ({series}) s{filter}"));
    if alt {
        v.push(format!("INSERT INTO big (id, a, b, c, d) SELECT i + {n}, 'extra', 0, NULL, 0 FROM ({series}) s WHERE i <= 100"));
    }
    // The same rows without a key (1.2.0: compared as whole rows).
    v.push("CREATE TABLE big_nokey AS SELECT * FROM big".into());
    v
}

async fn perf_check(env: &Env, k: DbKind, a: &Side, b: &Side) {
    let r = measure(
        &format!("{k:?} compare {PERF_ROWS} rows"),
        compare(env, a, b, options(&names(&["big"]))),
    )
    .await;
    let [os, ot, df] = counts(&r, "big");
    let t = &r.tables[0];
    eprintln!(
        "PERF {k:?}: rows read {} + {}; only source {os}, only target {ot}, different {df}; {} ms",
        t.counts.source_rows, t.counts.target_rows, r.elapsed_ms
    );
    assert_eq!(
        (t.counts.source_rows, t.counts.same),
        (PERF_ROWS, PERF_ROWS - 400)
    );
    assert_eq!([os, ot, df], [100, 100, 300]);

    let r = measure(
        &format!("{k:?} compare {PERF_ROWS} rows without a key (whole rows)"),
        compare(env, a, b, options(&names(&["big_nokey"]))),
    )
    .await;
    let t = &r.tables[0];
    eprintln!(
        "PERF {k:?} whole rows: rows read {} + {}; only source {}, only target {}; {} ms",
        t.counts.source_rows,
        t.counts.target_rows,
        t.counts.only_source,
        t.counts.only_target,
        r.elapsed_ms
    );
    assert_eq!(t.match_by, MatchBy::Row);
    // A changed row is one row only in each side.
    assert_eq!(counts(&r, "big_nokey"), [400, 400, 0]);
    assert_eq!(t.counts.same, PERF_ROWS - 400);
}

#[tokio::test]
#[ignore]
async fn perf_postgres_1m_rows() {
    let Some((cfg, pw)) = pg_from_env() else {
        return;
    };
    let database = cfg.database.clone().unwrap_or_else(|| "postgres".into());
    let env = env();
    let id = add(&env, cfg, pw).await;
    let c = open(&env, &id, Some(&database)).await;
    let p = format!("dd_perf_{}", suffix());
    let (a, b) = (format!("{p}_a"), format!("{p}_b"));
    guarded(
        async {
            for (s, alt) in [(&a, false), (&b, true)] {
                exec(&c, &format!("CREATE SCHEMA \"{s}\"")).await;
                exec(&c, &format!("SET search_path TO \"{s}\"")).await;
                exec_all(&c, &perf_fill(DbKind::Postgres, alt)).await;
                exec(&c, "ANALYZE big").await;
            }
            exec(&c, "SET search_path TO DEFAULT").await;
            perf_check(
                &env,
                DbKind::Postgres,
                &side(&id, &database, Some(&a)),
                &side(&id, &database, Some(&b)),
            )
            .await;
        },
        async {
            for s in [&a, &b] {
                let _ = c
                    .execute(&format!("DROP SCHEMA IF EXISTS \"{s}\" CASCADE"), 0)
                    .await;
            }
        },
    )
    .await;
    let _ = c.close().await;
}

#[tokio::test]
#[ignore]
async fn perf_mysql_1m_rows() {
    let Some((cfg, pw)) = mysql_from("TEST_MYSQL_ROOT_URL") else {
        return;
    };
    let env = env();
    let id = add(&env, cfg, pw).await;
    let c = open(&env, &id, None).await;
    let p = format!("dd_perf_{}", suffix());
    let (a, b) = (format!("{p}_a"), format!("{p}_b"));
    guarded(
        async {
            for (d, alt) in [(&a, false), (&b, true)] {
                exec(&c, &format!("CREATE DATABASE `{d}`")).await;
                let cd = open(&env, &id, Some(d)).await;
                exec(&cd, "SET SESSION cte_max_recursion_depth = 10000").await;
                exec_all(&cd, &perf_fill(DbKind::Mysql, alt)).await;
                let _ = cd.close().await;
            }
            perf_check(
                &env,
                DbKind::Mysql,
                &side(&id, &a, None),
                &side(&id, &b, None),
            )
            .await;
        },
        async {
            for d in [&a, &b] {
                let _ = c
                    .execute(&format!("DROP DATABASE IF EXISTS `{d}`"), 0)
                    .await;
            }
        },
    )
    .await;
    let _ = c.close().await;
}

#[tokio::test]
#[ignore]
async fn perf_sqlite_1m_rows() {
    let env = env();
    let a = sqlite_place(&env, &env.dir.join("pa.sqlite"), Environment::Test).await;
    let b = sqlite_place(&env, &env.dir.join("pb.sqlite"), Environment::Test).await;
    exec_all(&a.conn, &perf_fill(DbKind::Sqlite, false)).await;
    exec_all(&b.conn, &perf_fill(DbKind::Sqlite, true)).await;
    perf_check(&env, DbKind::Sqlite, &a.side, &b.side).await;
    let _ = a.conn.close().await;
    let _ = b.conn.close().await;
}
