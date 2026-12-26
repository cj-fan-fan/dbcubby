//! Charts (1.3.0) read query results in the browser: times, numbers and categories are parsed
//! from the text the drivers send. This runs real queries on each database and checks that
//! every date / time / timestamp-with-zone and every number comes in a form the chart parser
//! accepts (`src/lib/chart/format.ts`: `parseTime`, `parseNumber`), with the column kinds the
//! chart picks its axes by. The results are also written to `target/chart-fixtures/`, where
//! `src/lib/chart/realResults.test.ts` (vitest) draws them: column roles, the automatic chart,
//! aggregation and time buckets on real driver output.
//!
//! SQLite always runs (a new file in a temporary directory). PostgreSQL runs with
//! `TEST_PG_URL`, MySQL with `TEST_MYSQL_URL`, MongoDB with `TEST_MONGO_URL` (see docs/development.md).
//! Tables are named `chart_test_<random>`, the MongoDB database `dbclient_chart_<random>`;
//! all are dropped at the end, also when an assertion fails.

use std::panic::AssertUnwindSafe;
use std::path::PathBuf;
use std::sync::Arc;

use futures_util::FutureExt;

use db_client_lib::commands::query::execute_in;

use db_client_lib::drivers::{driver_for, AnyConnection, ConnectParams, DbKind, DocumentConnection};
use db_client_lib::drivers::mongodb::split_uri_password;
use db_client_lib::ssh::known_hosts::KnownHosts;
use db_client_lib::ssh::SshEnv;
use db_client_lib::state::AppState;
use db_client_lib::store::config::{ConfigStore, ConnectionConfig, Environment, SslMode};
use db_client_lib::store::favorites::Favorites;
use db_client_lib::store::history::History;
use db_client_lib::store::secrets::Secrets;
use db_client_lib::store::settings::Settings;
use db_client_lib::value::{Cell, QueryResult, ValueKind};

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
    let dir = std::env::temp_dir().join(format!("dbclient-chart-{}", uuid::Uuid::new_v4()));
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
        name: format!("{kind:?} chart test"),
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
    let url = std::env::var("TEST_PG_URL").ok().filter(|u| !u.is_empty())?;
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
    let pw = parsed.get_password().map(|p| String::from_utf8_lossy(p).into_owned());
    Some((cfg, pw))
}

fn mysql_from_env() -> Option<(ConnectionConfig, Option<String>)> {
    let url = std::env::var("TEST_MYSQL_URL").ok().filter(|u| !u.is_empty())?;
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

// ---- What the chart parser accepts (mirrors src/lib/chart/format.ts) ----------------------------

fn digits(s: &str, min: usize, max: usize) -> bool {
    (min..=max).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_digit())
}

/// `parseTime`: `YYYY-MM-DD[( |T)HH:MM[:SS[.fff]]][Z|±HH[[:]MM]]`.
fn chart_time(s: &str) -> bool {
    let s = s.trim_end();
    let (body, zone_ok) = match s.rfind(['+', 'Z', 'z']).or_else(|| {
        // A minus sign after the time part is a zone, not a date separator.
        s.rfind('-').filter(|&i| s[..i].contains(':'))
    }) {
        Some(i) if i >= 10 => {
            let z = &s[i..];
            let ok = z.eq_ignore_ascii_case("z") || {
                let d = z[1..].replace(':', "");
                matches!(d.len(), 2 | 4) && d.bytes().all(|b| b.is_ascii_digit())
            };
            (s[..i].trim_end(), ok)
        }
        _ => (s, true),
    };
    if !zone_ok {
        return false;
    }
    let (date, time) = match body.find([' ', 'T']) {
        Some(i) => (&body[..i], Some(&body[i + 1..])),
        None => (body, None),
    };
    let p: Vec<&str> = date.split('-').collect();
    if p.len() != 3 || !digits(p[0], 4, 6) || !digits(p[1], 1, 2) || !digits(p[2], 1, 2) {
        return false;
    }
    let Some(time) = time else { return true };
    let (hms, frac) = match time.split_once(['.', ',']) {
        Some((a, f)) => (a, Some(f)),
        None => (time, None),
    };
    let t: Vec<&str> = hms.split(':').collect();
    let ok = matches!(t.len(), 2 | 3) && digits(t[0], 1, 2) && t[1..].iter().all(|x| digits(x, 2, 2));
    ok && frac.is_none_or(|f| digits(f, 1, 9))
}

/// `parseNumber`: what JavaScript's `Number()` reads, no hex, no blanks.
fn chart_number(s: &str) -> bool {
    !s.is_empty() && !s.contains(['x', 'X', ' ', ',']) && s.parse::<f64>().is_ok()
}

fn texts(r: &QueryResult, col: usize) -> Vec<String> {
    r.rows
        .iter()
        .filter_map(|row| match &row[col] {
            Cell::Text(t) => Some(t.clone()),
            _ => None,
        })
        .collect()
}

/// Every value of the time / number columns parses; kinds are as the chart expects.
fn check(label: &str, r: &QueryResult, expect: &[(&str, ValueKind)]) {
    for (name, kind) in expect {
        let i = r
            .columns
            .iter()
            .position(|c| &c.name == name)
            .unwrap_or_else(|| panic!("{label}: no column {name}"));
        let c = &r.columns[i];
        assert_eq!(&c.kind, kind, "{label}: kind of {name} ({})", c.type_name);
        let vals = texts(r, i);
        assert!(!vals.is_empty(), "{label}: {name} has no values");
        for v in &vals {
            match kind {
                ValueKind::Temporal => assert!(chart_time(v), "{label}: {name} = {v:?} is not a time the chart reads"),
                ValueKind::Number => assert!(chart_number(v), "{label}: {name} = {v:?} is not a number the chart reads"),
                _ => {}
            }
        }
    }
}

fn fixture_dir() -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target/chart-fixtures");
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn write_fixture(name: &str, value: serde_json::Value) {
    std::fs::write(fixture_dir().join(format!("{name}.json")), serde_json::to_vec_pretty(&value).unwrap()).unwrap();
}

#[test]
fn parser_mirror_agrees_with_the_front_end() {
    for ok in [
        "2024-01-05",
        "2024-01-05 10:30:00",
        "2024-01-05T10:30:00.123456",
        "2024-01-05 10:30:00+08",
        "2024-01-05 10:30:00-05:30",
        "2024-01-05T10:30:00Z",
        "2024-1-5 9:05",
    ] {
        assert!(chart_time(ok), "{ok}");
    }
    for bad in ["10:30:00", "2024/01/05", "2024-01-05 10", "hello", "2024-01-05 10:30:00 +08 x"] {
        assert!(!chart_time(bad), "{bad}");
    }
    assert!(chart_number("-12.50") && chart_number("1e5") && !chart_number("0x10") && !chart_number("1,000"));
}

// ---- Relational ----------------------------------------------------------------------------------

const CITIES: [&str; 4] = ["北京", "上海", "广州", "深圳"];

/// 60 rows: a day, a time, a time with zone (where the type exists), money, a count, a ratio, a city.
fn inserts(kind: DbKind, table: &str) -> Vec<String> {
    let mut vals = Vec::new();
    for i in 1..=60 {
        let day = format!("2024-01-{:02}", 1 + i % 15);
        let at = format!("2024-01-{:02} {:02}:{:02}:00", 1 + i % 15, i % 24, (i * 7) % 60);
        let tz = format!("{at}+08:00");
        let amount = format!("{}.{:02}", i * 3, (i * 17) % 100);
        let city = CITIES[i % 4];
        let paid = if i % 3 == 0 { "TRUE" } else { "FALSE" };
        let row = match kind {
            DbKind::Postgres => format!("('{day}', '{at}', '{tz}', {amount}, {i}, {i}.0 / 7, '{city}', {paid})"),
            DbKind::Mysql => format!("('{day}', '{at}', '{at}', {amount}, {i}, {i} / 7, '{city}', {paid})"),
            _ => format!("('{day}', '{at}', '{at}', {amount}, {i}, {i} / 7.0, '{city}', {})", i % 3 == 0),
        };
        vals.push(row);
    }
    vec![format!(
        "INSERT INTO {table} (day, at, at_tz, amount, qty, ratio, city, paid) VALUES {}",
        vals.join(", ")
    )]
}

fn create(kind: DbKind, table: &str) -> String {
    match kind {
        DbKind::Postgres => format!(
            "CREATE TABLE {table} (id serial PRIMARY KEY, day date, at timestamp, at_tz timestamptz, amount numeric(12,2), qty integer, ratio double precision, city text, paid boolean)"
        ),
        DbKind::Mysql => format!(
            "CREATE TABLE {table} (id int AUTO_INCREMENT PRIMARY KEY, day date, at datetime(3), at_tz timestamp NULL, amount decimal(12,2), qty int, ratio double, city varchar(20), paid boolean)"
        ),
        _ => format!(
            "CREATE TABLE {table} (id INTEGER PRIMARY KEY, day DATE, at DATETIME, at_tz TIMESTAMP, amount NUMERIC(12,2), qty INTEGER, ratio REAL, city TEXT, paid BOOLEAN)"
        ),
    }
}

async fn relational(kind: DbKind, cfg: ConnectionConfig, pw: Option<String>) {
    let env = env();
    let id = env.state.store.upsert(cfg).await.unwrap().id;
    if let Some(pw) = pw {
        env.state.remember_password(&id, pw).await;
    }
    let table = format!("chart_test_{}", suffix());
    let sid = env.state.open_session(&id, None).await.unwrap();
    let run = |sql: String| {
        let state = &env.state;
        let sid = sid.clone();
        async move {
            let mut out = execute_in(state, &sid, sql.clone(), Some(10_000), false, None)
                .await
                .unwrap_or_else(|e| panic!("{sql}: {e}"));
            out.results.remove(0)
        }
    };
    run(create(kind, &table)).await;
    let body = AssertUnwindSafe(async {
        for sql in inserts(kind, &table) {
            run(sql).await;
        }
        let label = format!("{kind:?}");
        let raw = run(format!("SELECT day, at, at_tz, amount, qty, ratio, city, paid FROM {table} ORDER BY id")).await;
        assert_eq!(raw.rows.len(), 60);
        // SQLite has no date types, but declared DATE / DATETIME columns are reported as times.
        check(
            &label,
            &raw,
            &[
                ("day", ValueKind::Temporal),
                ("at", ValueKind::Temporal),
                ("at_tz", ValueKind::Temporal),
                ("amount", ValueKind::Number),
                ("qty", ValueKind::Number),
                ("ratio", ValueKind::Number),
            ],
        );
        let by_day = run(format!("SELECT day, SUM(amount) AS total, COUNT(*) AS n FROM {table} GROUP BY day ORDER BY day")).await;
        let by_city = run(format!("SELECT city, SUM(amount) AS total FROM {table} GROUP BY city ORDER BY city")).await;
        for (name, r) in [("by_day", &by_day), ("by_city", &by_city)] {
            for (i, c) in r.columns.iter().enumerate() {
                if c.name == "total" || c.name == "n" {
                    for v in texts(r, i) {
                        assert!(chart_number(&v), "{label} {name}.{}: {v:?}", c.name);
                    }
                }
            }
        }
        let name = format!("{kind:?}").to_lowercase();
        write_fixture(
            &name,
            serde_json::json!({ "raw": raw, "byDay": by_day, "byCity": by_city }),
        );
    })
    .catch_unwind()
    .await;
    run(format!("DROP TABLE {table}")).await;
    if let Err(p) = body {
        std::panic::resume_unwind(p);
    }
}

#[tokio::test]
async fn sqlite_values_chart() {
    let env = env();
    let mut cfg = config(DbKind::Sqlite);
    let file = env.dir.join("chart.sqlite");
    drop(rusqlite::Connection::open(&file).unwrap());
    cfg.file_path = Some(file.display().to_string());
    relational(DbKind::Sqlite, cfg, None).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn postgres_values_chart() {
    let Some((cfg, pw)) = pg_from_env() else { return };
    relational(DbKind::Postgres, cfg, pw).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn mysql_values_chart() {
    let Some((cfg, pw)) = mysql_from_env() else { return };
    relational(DbKind::Mysql, cfg, pw).await;
}

// ---- MongoDB ------------------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn mongodb_values_chart() {
    let Some(url) = std::env::var("TEST_MONGO_URL").ok().filter(|u| !u.is_empty()) else { return };
    let (uri, password) = split_uri_password(&url);
    let mut cfg = config(DbKind::Mongodb);
    cfg.uri = Some(uri);
    let conn = driver_for(DbKind::Mongodb)
        .connect(ConnectParams {
            config: &cfg,
            password: password.as_deref(),
            database: None,
            endpoint: None,
            tls_passphrase: None,
            found_rows: false,
            sentinel_password: None,
        })
        .await
        .unwrap_or_else(|e| panic!("connect: {e}"));
    let AnyConnection::Document(conn) = conn else { panic!("not a document connection") };
    let conn: Arc<dyn DocumentConnection> = conn;
    let db = format!("dbclient_chart_{}", suffix());
    let body = AssertUnwindSafe(async {
        let docs: Vec<String> = (1..=60)
            .map(|i| {
                format!(
                    r#"{{at: ISODate("2024-01-{:02}T{:02}:00:00Z"), amount: NumberDecimal("{}.{:02}"), qty: {i}, big: NumberLong("{}"), ratio: {i}.5, city: "{}"}}"#,
                    1 + i % 15,
                    i % 24,
                    i * 3,
                    (i * 17) % 100,
                    i * 1000,
                    CITIES[i % 4]
                )
            })
            .collect();
        conn.execute(&db, &format!("db.sales.insertMany([{}])", docs.join(", ")), 10)
            .await
            .unwrap_or_else(|e| panic!("insert: {e}"));
        let find = conn.execute(&db, "db.sales.find({}, {_id: 0}).sort({qty: 1})", 1000).await.unwrap();
        assert_eq!(find.docs.len(), 60);
        let group = conn
            .execute(
                &db,
                r#"db.sales.aggregate([{$group: {_id: "$city", total: {$sum: "$amount"}, n: {$sum: 1}}}, {$sort: {_id: 1}}])"#,
                1000,
            )
            .await
            .unwrap();
        assert_eq!(group.docs.len(), 4);
        // Dates come as {"$date": "…Z"}, decimals as {"$numberDecimal": "…"}: the grid makes them
        // ISO text and numbers (src/lib/ejson.ts), which the chart parses.
        assert!(find.docs[0].contains("\"$date\""), "{}", find.docs[0]);
        assert!(find.docs[0].contains("\"$numberDecimal\""), "{}", find.docs[0]);
        write_fixture("mongodb", serde_json::json!({ "find": find.docs, "group": group.docs }));
    })
    .catch_unwind()
    .await;
    conn.execute(&db, "db.dropDatabase()", 10).await.expect("drop test database");
    assert!(!conn.list_databases().await.unwrap().contains(&db), "test database left behind");
    conn.close().await.unwrap();
    if let Err(p) = body {
        std::panic::resume_unwind(p);
    }
}
