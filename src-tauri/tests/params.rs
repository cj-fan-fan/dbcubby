//! Placeholder values (参数占位符) through the code the UI calls (`execute_bound`): values go
//! to the server as bound parameters — never into the SQL — for each type the panel offers,
//! "load more" of a bound statement, and the history entry (source statement + values kept
//! apart). Also the row estimates of the dangerous-statement confirmation.
//!
//! SQLite always runs (a temporary file). PostgreSQL runs with `TEST_PG_URL`, MySQL with
//! `TEST_MYSQL_URL` (see docs/development.md). Each run works in its own table, dropped at the end.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use db_client_lib::commands::metadata::table_row_estimates_in;
use db_client_lib::commands::query::{
    execute_bound, execute_in, Bound, ExecuteOutcome, QueryParam,
};
use db_client_lib::drivers::{DbKind, TableRef};
use db_client_lib::ssh::known_hosts::KnownHosts;
use db_client_lib::ssh::SshEnv;
use db_client_lib::state::AppState;
use db_client_lib::store::config::{ConfigStore, ConnectionConfig, Environment, SslMode};
use db_client_lib::store::favorites::Favorites;
use db_client_lib::store::history::{History, HistoryQuery};
use db_client_lib::store::secrets::Secrets;
use db_client_lib::store::settings::Settings;
use db_client_lib::value::Cell;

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
    let dir = std::env::temp_dir().join(format!("dbclient-params-{}", uuid::Uuid::new_v4()));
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
        name: format!("{kind:?} params test"),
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
    let (base, _) = url.split_once('?').unwrap_or((&url, ""));
    let opts = mysql_async::Opts::from_url(base).expect("TEST_MYSQL_URL");
    let mut cfg = config(DbKind::Mysql);
    cfg.host = Some(opts.ip_or_hostname().to_owned());
    cfg.port = Some(opts.tcp_port());
    cfg.user = opts.user().map(str::to_owned);
    cfg.database = Some(opts.db_name().unwrap_or("dbclient").to_owned());
    Some((cfg, opts.pass().map(str::to_owned)))
}

fn p(name: &str, ty: &str, value: &str) -> QueryParam {
    QueryParam {
        name: name.into(),
        ty: ty.into(),
        value: value.into(),
    }
}

struct Tab<'a> {
    env: &'a Env,
    sid: String,
    kind: DbKind,
}

impl Tab<'_> {
    async fn plain(&self, sql: &str) -> ExecuteOutcome {
        execute_in(
            &self.env.state,
            &self.sid,
            sql.to_owned(),
            None,
            false,
            None,
        )
        .await
        .unwrap_or_else(|e| panic!("{sql}: {e}"))
    }

    /// `sql` written with `:name` placeholders; sent as the driver's `$n` / `?` like the UI's
    /// `bindStatement` does (one parameter per `$n`, one per `?`).
    async fn bound(
        &self,
        source: &str,
        params: Vec<QueryParam>,
        max_rows: Option<usize>,
    ) -> ExecuteOutcome {
        let mut sql = source.to_owned();
        for (i, q) in params.iter().enumerate() {
            let mark = if self.kind == DbKind::Postgres {
                format!("${}", i + 1)
            } else {
                "?".into()
            };
            sql = sql.replacen(&format!(":{}", q.name), &mark, 1);
        }
        let bound = Bound {
            params,
            source: source.to_owned(),
        };
        execute_bound(
            &self.env.state,
            &self.sid,
            sql.clone(),
            Some(bound),
            max_rows,
            false,
            None,
        )
        .await
        .unwrap_or_else(|e| panic!("{sql}: {e}"))
    }
}

fn texts(out: &ExecuteOutcome) -> Vec<Vec<Option<String>>> {
    out.results[0]
        .rows
        .iter()
        .map(|r| {
            r.iter()
                .map(|c| match c {
                    Cell::Null => None,
                    Cell::Text(t) => Some(t.clone()),
                    other => Some(format!("{other:?}")),
                })
                .collect()
        })
        .collect()
}

fn s(v: &str) -> Option<String> {
    Some(v.to_owned())
}

async fn scenario(env: &Env, conn_id: &str, kind: DbKind, table: &str, database: &str) {
    let sid = env
        .state
        .open_session(conn_id, None)
        .await
        .expect("open session");
    let t = Tab { env, sid, kind };
    let (ts, flag) = match kind {
        DbKind::Postgres => ("TIMESTAMP", "BOOLEAN"),
        DbKind::Mysql => ("DATETIME", "TINYINT(1)"),
        _ => ("TEXT", "INTEGER"),
    };
    t.plain(&format!(
        "CREATE TABLE {table} (id INT PRIMARY KEY, name VARCHAR(40), price DECIMAL(10,2), at {ts}, flag {flag})"
    ))
    .await;
    let (yes, no) = if kind == DbKind::Postgres {
        ("true", "false")
    } else {
        ("1", "0")
    };
    t.plain(&format!(
        "INSERT INTO {table} VALUES (1, 'apple', 1.50, '2026-01-02 03:04:05', {yes}), (2, 'pear', 2.00, '2026-02-01 00:00:00', {no}), \
         (3, 'plum', 12.25, '2026-03-01 12:00:00', {yes}), (4, 'kiwi', NULL, NULL, NULL), (5, 'fig', 7.00, '2026-05-05 05:05:05', {no})"
    ))
    .await;

    // Text: a value that would break out of a spliced string finds nothing.
    let out = t
        .bound(
            &format!("SELECT id FROM {table} WHERE name = :name"),
            vec![p("name", "text", "x' OR '1'='1")],
            None,
        )
        .await;
    assert!(
        out.results[0].rows.is_empty(),
        "{kind:?}: text was not bound"
    );
    let out = t
        .bound(
            &format!("SELECT id FROM {table} WHERE name = :name"),
            vec![p("name", "text", "pear")],
            None,
        )
        .await;
    assert_eq!(texts(&out), vec![vec![s("2")]]);

    // Numbers: integers and decimals keep their value (`2` = `2.00`).
    let out = t
        .bound(
            &format!("SELECT id FROM {table} WHERE id > :min AND price >= :price ORDER BY id"),
            vec![p("min", "number", "1"), p("price", "number", "2.0")],
            None,
        )
        .await;
    assert_eq!(
        texts(&out),
        vec![vec![s("2")], vec![s("3")], vec![s("5")]],
        "{kind:?}: numbers"
    );
    let out = t
        .bound(
            &format!("SELECT id FROM {table} WHERE price = :p"),
            vec![p("p", "number", "12.25")],
            None,
        )
        .await;
    assert_eq!(texts(&out), vec![vec![s("3")]], "{kind:?}: decimal");

    // Booleans, dates and times, NULL.
    let out = t
        .bound(
            &format!("SELECT id FROM {table} WHERE flag = :f ORDER BY id"),
            vec![p("f", "bool", "true")],
            None,
        )
        .await;
    assert_eq!(
        texts(&out),
        vec![vec![s("1")], vec![s("3")]],
        "{kind:?}: bool"
    );
    let out = t
        .bound(
            &format!("SELECT id FROM {table} WHERE at >= :from ORDER BY id"),
            vec![p("from", "datetime", "2026-03-01T12:00:00")],
            None,
        )
        .await;
    assert_eq!(
        texts(&out),
        vec![vec![s("3")], vec![s("5")]],
        "{kind:?}: datetime"
    );
    let null_check = if kind == DbKind::Postgres {
        format!("SELECT count(*) FROM {table} WHERE price IS NOT DISTINCT FROM :v::numeric")
    } else if kind == DbKind::Mysql {
        format!("SELECT count(*) FROM {table} WHERE price <=> :v")
    } else {
        format!("SELECT count(*) FROM {table} WHERE price IS :v")
    };
    let out = t.bound(&null_check, vec![p("v", "null", "")], None).await;
    assert_eq!(texts(&out), vec![vec![s("1")]], "{kind:?}: NULL");

    // Writes: rows affected.
    let out = t
        .bound(
            &format!("UPDATE {table} SET name = :name WHERE id = :id"),
            vec![p("name", "text", "Pear 🍐"), p("id", "number", "2")],
            None,
        )
        .await;
    assert_eq!(out.results[0].rows_affected, Some(1));
    let out = t
        .plain(&format!("SELECT name FROM {table} WHERE id = 2"))
        .await;
    assert_eq!(texts(&out), vec![vec![s("Pear 🍐")]]);

    // Load more: a bound statement keeps its cursor (and its values) for the next page.
    let out = t
        .bound(
            &format!("SELECT id, name FROM {table} WHERE id >= :min ORDER BY id"),
            vec![p("min", "number", "1")],
            Some(2),
        )
        .await;
    assert_eq!(out.results[0].rows.len(), 2);
    assert!(out.results[0].has_more, "{kind:?}: has_more");
    let (conn, _) = env.state.session_entry(&t.sid).await.unwrap();
    let more = conn.relational().unwrap().fetch_more(10).await.unwrap();
    let ids: Vec<_> = more.rows.iter().map(|r| r[0].clone()).collect();
    assert_eq!(
        ids,
        vec![
            Cell::Text("3".into()),
            Cell::Text("4".into()),
            Cell::Text("5".into())
        ],
        "{kind:?}: more"
    );
    assert!(!more.has_more);

    // Row estimates for the dangerous-statement confirmation (statistics, not COUNT(*)).
    let analyze = match kind {
        DbKind::Postgres => format!("ANALYZE {table}"),
        DbKind::Mysql => format!("ANALYZE TABLE {table}"),
        _ => "ANALYZE".into(),
    };
    t.plain(&analyze).await;
    let refs = vec![
        TableRef {
            database: database.into(),
            schema: (kind == DbKind::Postgres).then(|| "public".into()),
            name: table.into(),
        },
        TableRef {
            database: database.into(),
            schema: None,
            name: format!("{table}_missing"),
        },
    ];
    let est = table_row_estimates_in(&env.state, conn_id.into(), database.into(), refs)
        .await
        .unwrap();
    assert_eq!(est.len(), 2);
    assert!(
        matches!(est[0], Some(n) if (1..=50).contains(&n)),
        "{kind:?}: estimate {:?}",
        est[0]
    );
    assert_eq!(est[1], None);

    // History: the statement as written (with :name) and the values next to it.
    tokio::time::sleep(Duration::from_millis(300)).await;
    let entries = env
        .state
        .history
        .list(&HistoryQuery {
            limit: Some(100),
            ..Default::default()
        })
        .unwrap();
    let e = entries
        .iter()
        .find(|e| e.statement.contains("SET name = :name WHERE id = :id"))
        .expect("history entry of the bound UPDATE");
    let params = e.params.as_ref().expect("params kept");
    assert_eq!(params[0]["name"], "name");
    assert_eq!(params[0]["value"], "Pear 🍐");
    assert_eq!(params[1]["type"], "number");
    assert!(!e.statement.contains('?') && !e.statement.contains('$'));
    assert!(entries
        .iter()
        .filter(|e| e.statement.starts_with("CREATE TABLE"))
        .all(|e| e.params.is_none()));

    t.plain(&format!("DROP TABLE {table}")).await;
    env.state.close_session(&t.sid).await.unwrap();
}

fn table_name() -> String {
    format!(
        "params_test_{}",
        &uuid::Uuid::new_v4().simple().to_string()[..8]
    )
}

#[tokio::test]
async fn sqlite_params() {
    let env = env();
    let db = env.dir.join("params.sqlite");
    rusqlite::Connection::open(&db)
        .unwrap()
        .execute_batch("CREATE TABLE seed (x)")
        .unwrap();
    let mut cfg = config(DbKind::Sqlite);
    cfg.file_path = Some(db.display().to_string());
    let id = env.state.store.upsert(cfg).await.unwrap().id;
    scenario(&env, &id, DbKind::Sqlite, &table_name(), "main").await;
}

#[tokio::test]
async fn postgres_params() {
    let Some((cfg, pw)) = pg_from_env() else {
        eprintln!("TEST_PG_URL not set: skipped");
        return;
    };
    let env = env();
    let database = cfg.database.clone().unwrap_or_else(|| "postgres".into());
    let id = env.state.store.upsert(cfg).await.unwrap().id;
    if let Some(pw) = pw {
        env.state.remember_password(&id, pw).await;
    }
    scenario(&env, &id, DbKind::Postgres, &table_name(), &database).await;
}

#[tokio::test]
async fn mysql_params() {
    let Some((cfg, pw)) = mysql_from_env() else {
        eprintln!("TEST_MYSQL_URL not set: skipped");
        return;
    };
    let env = env();
    let database = cfg.database.clone().unwrap();
    let id = env.state.store.upsert(cfg).await.unwrap().id;
    if let Some(pw) = pw {
        env.state.remember_password(&id, pw).await;
    }
    scenario(&env, &id, DbKind::Mysql, &table_name(), &database).await;
}
