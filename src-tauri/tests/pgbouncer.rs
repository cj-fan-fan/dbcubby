//! PostgreSQL behind PgBouncer in transaction mode with no prepared statements kept
//! (`docker compose up -d pgbouncer`, port 6432): like Supabase's shared pooler on 6543 and
//! Neon's `-pooler` hosts (1.11.0). Every request may run on another server connection, so
//! named prepared statements made outside a transaction vanish or collide.
//!
//! Runs with `TEST_PGBOUNCER_URL` (see docs/development.md), e.g.
//! `postgres://dbclient:dbclient@localhost:6432/dbclient?sslmode=disable`.
//! Works in its own tables `n111_pool_*`, dropped at the end.
#![allow(clippy::disallowed_methods)]

mod common;

use common::ExecOne;
use db_client_lib::drivers::{driver_for, AnyConnection, ConnectParams, DbKind, PageRequest, TableRef};
use db_client_lib::edit::Param;
use db_client_lib::store::config::{ConnectionConfig, Environment, SslMode};
use db_client_lib::value::Cell;
use tokio_postgres::config::Host;

fn config_from_env() -> Option<(ConnectionConfig, Option<String>)> {
    config_from("TEST_PGBOUNCER_URL", true)
}

/// A connection from a URL in `var`; `pooled` marks it as behind a transaction pool.
fn config_from(var: &str, pooled: bool) -> Option<(ConnectionConfig, Option<String>)> {
    let url = std::env::var(var).ok().filter(|u| !u.is_empty())?;
    let parsed: tokio_postgres::Config = url.parse().expect("not a PostgreSQL URL");
    let host = match parsed.get_hosts().first() {
        Some(Host::Tcp(h)) => h.clone(),
        _ => "localhost".into(),
    };
    let cfg = ConnectionConfig {
        id: String::new(),
        name: "pgbouncer test".into(),
        kind: DbKind::Postgres,
        color: None,
        environment: Environment::Test,
        host: Some(host),
        port: parsed.get_ports().first().copied(),
        user: parsed.get_user().map(str::to_owned),
        database: parsed.get_dbname().map(str::to_owned),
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
        transaction_pool: Some(pooled),
        redis: None,
    };
    let password = parsed.get_password().map(|p| String::from_utf8_lossy(p).into_owned());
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
        .expect("connect through PgBouncer")
}

fn text(c: &Cell) -> String {
    match c {
        Cell::Text(s) => s.clone(),
        other => format!("{other:?}"),
    }
}

/// One client's round of everything the app does: browse, count, edit with parameters,
/// a transaction of its own, result editing's plan lookup, bulk insert.
async fn round(conn: &AnyConnection, db: &str, table: &str, n: i64) {
    let rel = conn.relational().unwrap();
    let base = conn.base();
    assert!(base.server_version().await.unwrap().starts_with("PostgreSQL"));
    assert!(base.list_databases().await.unwrap().iter().any(|d| d == db));
    assert!(rel.list_schemas(db).await.unwrap().iter().any(|s| s == "public"));
    assert!(rel.list_tables(db, Some("public")).await.unwrap().iter().any(|t| t.name == table));
    let tref = TableRef { database: db.into(), schema: Some("public".into()), name: table.into() };
    assert_eq!(rel.list_columns(&tref).await.unwrap().len(), 3);
    let meta = rel.table_meta(&tref).await.unwrap();
    assert_eq!(meta.columns.len(), 3);
    // Parameters: an unnamed statement each time.
    let r = rel
        .execute_params(
            &format!("INSERT INTO {table} (id, name, note) VALUES ($1, $2, $3) RETURNING id"),
            vec![Param::Int(n), Param::Text(format!("n111_{n}")), Param::Null],
            100,
        )
        .await
        .unwrap();
    assert_eq!(text(&r[0].rows[0][0]), n.to_string());
    // `$1 IS NULL`: the server can't tell the type; the retry with typed values works too.
    let r = rel
        .execute_params(&format!("SELECT count(*) FROM {table} WHERE id = $1 AND ($2 IS NULL OR true)"), vec![Param::Int(n), Param::Null], 100)
        .await
        .unwrap();
    assert_eq!(text(&r[0].rows[0][0]), "1");
    let p = rel.exec_params(&format!("UPDATE {table} SET note = $1 WHERE id = $2"), vec![Param::Text("edited".into()), Param::Int(n)]).await.unwrap();
    assert_eq!(p.affected, 1);
    assert!(rel.count_rows(&tref, Some(&format!("id = {n}"))).await.unwrap() == 1);
    let page = rel
        .fetch_page(&PageRequest { table: tref.clone(), sort: None, offset: 0, limit: 50, filter: Some(format!("id = {n}")), rowid: None, key: vec!["id".into()] })
        .await
        .unwrap();
    assert_eq!(page.rows.len(), 1);
    // Result editing finds the table through EXPLAIN.
    let shape = rel.query_shape(&format!("SELECT id, name FROM {table} WHERE id = {n}")).await.unwrap();
    assert!(format!("{shape:?}").contains(table), "{shape:?}");
    // The user's own transaction keeps one server connection until COMMIT / ROLLBACK.
    rel.exec_one("BEGIN", 10).await.unwrap();
    rel.execute_params(&format!("UPDATE {table} SET name = $1 WHERE id = $2"), vec![Param::Text("in tx".into()), Param::Int(n)], 10).await.unwrap();
    let r = rel.exec_one(&format!("SELECT name FROM {table} WHERE id = {n}"), 10).await.unwrap();
    assert_eq!(text(&r.rows[0][0]), "in tx");
    rel.exec_one("ROLLBACK", 10).await.unwrap();
    let r = rel.exec_one(&format!("SELECT name FROM {table} WHERE id = {n}"), 10).await.unwrap();
    assert_eq!(text(&r.rows[0][0]), format!("n111_{n}"));
    // Bulk insert (COPY) for the test data generator.
    let rows = (0..20).map(|i| vec![Param::Int(n * 1000 + 100 + i), Param::Text("bulk".into()), Param::Null]).collect();
    let inserted = rel.bulk_insert(table, &["id".into(), "name".into(), "note".into()], rows).await.unwrap();
    assert_eq!(inserted, 20);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn everything_works_in_transaction_mode() {
    let Some((cfg, password)) = config_from_env() else {
        eprintln!("TEST_PGBOUNCER_URL not set; skipped");
        return;
    };
    let db = cfg.database.clone().unwrap_or_else(|| "postgres".into());
    let table = format!("n111_pool_{}", std::process::id());
    let setup = connect(&cfg, password.as_deref()).await;
    let rel = setup.relational().unwrap();
    rel.exec_one(&format!("DROP TABLE IF EXISTS {table}"), 10).await.unwrap();
    rel.exec_one(&format!("CREATE TABLE {table} (id bigint PRIMARY KEY, name text NOT NULL, note text)"), 10).await.unwrap();

    // Six clients over a pool of four server connections, several rounds each: requests land
    // on server connections other clients used just before.
    let mut tasks = Vec::new();
    for c in 0..6i64 {
        let (cfg, password, db, table) = (cfg.clone(), password.clone(), db.clone(), table.clone());
        tasks.push(tokio::spawn(async move {
            let conn = connect(&cfg, password.as_deref()).await;
            for r in 0..4i64 {
                round(&conn, &db, &table, c * 10 + r + 1).await;
            }
        }));
    }
    let mut failed = None;
    for t in tasks {
        if let Err(e) = t.await {
            failed = Some(e);
        }
    }
    let total = rel.exec_one(&format!("SELECT count(*) FROM {table}"), 10).await.unwrap();
    rel.exec_one(&format!("DROP TABLE {table}"), 10).await.unwrap();
    if let Some(e) = failed {
        std::panic::resume_unwind(e.into_panic());
    }
    assert_eq!(text(&total.rows[0][0]), (24 * 21).to_string());
}

/// Without the mode the same work breaks behind this pooler: proof the test above tests it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn named_statements_break_without_the_mode() {
    let Some((mut cfg, password)) = config_from_env() else {
        return;
    };
    cfg.transaction_pool = Some(false);
    // Another database = another PgBouncer pool: the statements this leaves on its server
    // connections can't get in the way of the test above (which runs at the same time).
    cfg.database = Some("postgres".into());
    let db = "postgres".to_string();
    let mut errors = 0;
    let conns: Vec<AnyConnection> = futures_util::future::join_all((0..6).map(|_| connect(&cfg, password.as_deref()))).await;
    for _ in 0..10 {
        for conn in &conns {
            let base = conn.base();
            if base.list_databases().await.is_err() || conn.relational().unwrap().list_schemas(&db).await.is_err() {
                errors += 1;
            }
        }
    }
    assert!(errors > 0, "expected prepared-statement errors behind a transaction pooler");
}


// ---- Nothing session-level through the pool -------------------------------------------------

fn app_state(dir: &std::path::Path) -> db_client_lib::state::AppState {
    use db_client_lib::ssh::known_hosts::KnownHosts;
    use db_client_lib::ssh::SshEnv;
    use db_client_lib::store::config::ConfigStore;
    use db_client_lib::store::favorites::Favorites;
    use db_client_lib::store::history::History;
    use db_client_lib::store::secrets::Secrets;
    use db_client_lib::store::settings::Settings;
    let store = ConfigStore::load(dir).unwrap();
    let secrets = Secrets::dev_file(dir.join("passwords.json"));
    let ssh = std::sync::Arc::new(SshEnv::new(KnownHosts { read_only: vec![], app_file: dir.join("known_hosts") }));
    let settings = Settings::load(dir);
    let history = History::open(dir, settings.clone()).unwrap();
    let favorites = Favorites::load(dir);
    db_client_lib::state::AppState::new(store, secrets, ssh, history, favorites, settings)
}

/// Tables named `{prefix}%` in any schema of the database.
async fn tables_like(rel: &std::sync::Arc<dyn db_client_lib::drivers::RelationalConnection>, prefix: &str) -> i64 {
    let r = rel.exec_one(&format!("SELECT count(*) FROM pg_class WHERE relname LIKE '{prefix}%' AND relkind = 'r'"), 10).await.unwrap();
    text(&r.rows[0][0]).parse().unwrap()
}

/// A schema snapshot of a .sql file in a
/// temporary schema runs in one transaction through the pool, reads every table, and leaves
/// nothing in the database; a statement that can't run in a transaction is said so, and
/// leaves nothing either.
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn snapshot_through_the_pool_leaves_nothing() {
    use db_client_lib::commands::schema_snapshot::{sql_snapshot, SqlLoad};
    use db_client_lib::schema_diff::sqlfile;
    use db_client_lib::transfer::job::Job;
    let Some((cfg, password)) = config_from_env() else {
        eprintln!("TEST_PGBOUNCER_URL not set; skipped");
        return;
    };
    let dir = std::env::temp_dir().join(format!("n111_snap_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let state = app_state(&dir);
    let mut c = cfg.clone();
    c.save_password = password.is_some();
    let saved = state.store.upsert(c).await.unwrap();
    if let Some(pw) = &password {
        state.secrets.set_password(&saved.id, pw).unwrap();
    }
    let check = connect(&cfg, password.as_deref()).await;
    let rel = check.relational().unwrap();
    let prefix = format!("n111_snap{}_", std::process::id());
    // Other clients keep the pool's server connections busy meanwhile.
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mut others = Vec::new();
    for _ in 0..3 {
        let (cfg, password, stop) = (cfg.clone(), password.clone(), stop.clone());
        others.push(tokio::spawn(async move {
            let conn = connect(&cfg, password.as_deref()).await;
            while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                let _ = conn.relational().unwrap().exec_one("SELECT pg_sleep(0.004)", 1).await;
            }
        }));
    }
    let sql: String = (0..30).map(|i| format!("SET search_path = public;\nCREATE TABLE {prefix}{i} (id int primary key, v text);\nCREATE INDEX ON {prefix}{i} (v);\n")).collect();
    let file = dir.join("n111.sql");
    std::fs::write(&file, sql).unwrap();
    let load = SqlLoad { path: file.display().to_string(), runner: Some(saved.id.clone()), temp: sqlfile::temp_name(), force_schema: true, ..Default::default() };
    let snap = sql_snapshot(&state, &load, &Job::quiet()).await;
    let conc = dir.join("n111_conc.sql");
    std::fs::write(&conc, format!("CREATE TABLE {prefix}x (id int, v text);\nCREATE INDEX CONCURRENTLY ON {prefix}x (v);\n")).unwrap();
    let load_conc = SqlLoad { path: conc.display().to_string(), runner: Some(saved.id.clone()), temp: sqlfile::temp_name(), force_schema: true, ..Default::default() };
    let conc_snap = sql_snapshot(&state, &load_conc, &Job::quiet()).await;
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    for o in others {
        let _ = o.await;
    }
    let left = tables_like(rel, &prefix).await;
    let temp_left = rel
        .exec_one(&format!("SELECT count(*) FROM pg_namespace WHERE nspname IN ('{}', '{}')", load.temp, load_conc.temp), 10)
        .await
        .unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    let snap = snap.unwrap_or_else(|e| panic!("{}", e.message));
    assert_eq!(snap.tables.len(), 30, "every table is read in the temporary schema");
    assert!(snap.tables.iter().all(|t| t.indexes.len() == 1 || !t.indexes.is_empty()));
    // CONCURRENTLY is dropped: the same structure, inside the transaction.
    let conc_snap = conc_snap.unwrap_or_else(|e| panic!("{}", e.message));
    assert_eq!(conc_snap.tables.len(), 1);
    assert_eq!(conc_snap.tables[0].indexes.len(), 1);
    assert_eq!(left, 0, "tables of the file stayed in the database");
    assert_eq!(text(&temp_left.rows[0][0]), "0");
}

/// The query editor and "Run SQL File" refuse statements that keep session state on a pooled
/// connection, with the reason; SET LOCAL inside a transaction still works.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn session_statements_are_refused_through_the_pool() {
    use db_client_lib::commands::query::execute_in;
    let Some((cfg, password)) = config_from_env() else {
        eprintln!("TEST_PGBOUNCER_URL not set; skipped");
        return;
    };
    let dir = std::env::temp_dir().join(format!("n111_sess_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let state = app_state(&dir);
    let mut c = cfg.clone();
    c.save_password = password.is_some();
    let saved = state.store.upsert(c).await.unwrap();
    if let Some(pw) = &password {
        state.secrets.set_password(&saved.id, pw).unwrap();
    }
    let sid = state.open_session(&saved.id, None).await.unwrap();
    for st in ["SET search_path = public", "RESET ALL", "LISTEN n111", "PREPARE n111 AS SELECT 1", "CREATE TEMP TABLE n111_t (x int)", "SELECT pg_advisory_lock(111)"] {
        let e = execute_in(&state, &sid, st.into(), None, false, None).await.expect_err(st);
        assert!(e.hint.is_some(), "{st}: {e:?}");
    }
    execute_in(&state, &sid, "BEGIN".into(), None, false, None).await.unwrap();
    execute_in(&state, &sid, "SET LOCAL lock_timeout = '1s'".into(), None, false, None).await.unwrap();
    let r = execute_in(&state, &sid, "SHOW lock_timeout".into(), None, false, None).await.unwrap();
    execute_in(&state, &sid, "COMMIT".into(), None, false, None).await.unwrap();
    assert!(serde_json::to_string(&r).unwrap().contains("1s"));
    let _ = std::fs::remove_dir_all(&dir);
}

/// Snapshots of .sql files with their own transaction statements, once on a direct connection
/// (`TEST_PG_URL`, temporary schema in one transaction) and once through the pool
/// (`TEST_PGBOUNCER_URL`): the file's own transaction statements take effect as written,
/// CONCURRENTLY is dropped, maintenance commands are skipped and said so, and nothing stays
/// in the database whatever happens.
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn snapshot_files_direct_and_through_the_pool() {
    use db_client_lib::commands::schema_snapshot::{sql_snapshot, SqlLoad};
    use db_client_lib::schema_diff::sqlfile;
    use db_client_lib::transfer::job::Job;
    let targets: Vec<(&str, (ConnectionConfig, Option<String>))> = [("direct", "TEST_PG_URL", false), ("pooled", "TEST_PGBOUNCER_URL", true)]
        .into_iter()
        .filter_map(|(label, var, pooled)| config_from(var, pooled).map(|c| (label, c)))
        .collect();
    if targets.is_empty() {
        eprintln!("TEST_PG_URL / TEST_PGBOUNCER_URL not set; skipped");
        return;
    }
    let dir = std::env::temp_dir().join(format!("n111_n2_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let state = app_state(&dir);
    let p = "n111_n2_";
    let big_n = 3000;
    let big: String = (0..big_n).map(|i| format!("CREATE TABLE {p}big_{i} (id serial primary key, v text unique);\n")).collect();
    let files: Vec<(&str, String)> = vec![
        ("dollar_bodies", format!("CREATE TABLE {p}a (id int);\n\
CREATE FUNCTION {p}f() RETURNS void LANGUAGE plpgsql AS $$\nBEGIN\n  INSERT INTO {p}a VALUES (1);\n  COMMIT;\nEND;\n$$;\n\
CREATE FUNCTION {p}g() RETURNS int LANGUAGE plpgsql AS $body$\nBEGIN\n  RETURN 1;\nEND\n$body$;\n\
DO $$ BEGIN PERFORM 1; END $$;\n\
CREATE TABLE {p}b (id int);\n")),
        ("begin_atomic", format!("CREATE TABLE {p}c (id int);\n\
CREATE FUNCTION {p}h() RETURNS int LANGUAGE sql\nBEGIN ATOMIC\n  SELECT 1;\nEND;\n\
CREATE TABLE {p}d (id int);\n")),
        ("tx_words", format!("BEGIN;\nCREATE TABLE {p}e (id int);\nSAVEPOINT s1;\nCREATE TABLE {p}f2 (id int);\nROLLBACK TO SAVEPOINT s1;\nRELEASE s1;\nCOMMIT;\nSTART TRANSACTION;\nCREATE TABLE {p}g2 (id int);\nROLLBACK;\nCREATE TABLE {p}h2 (id int);\n")),
        ("concurrently", format!("CREATE TABLE {p}i (id int, v text);\nCREATE INDEX CONCURRENTLY {p}i_v ON {p}i (v);\nBEGIN;\nDROP INDEX CONCURRENTLY {p}i_v;\nCREATE UNIQUE INDEX CONCURRENTLY {p}i_v2 ON {p}i (v);\nCOMMIT;\nREINDEX TABLE CONCURRENTLY {p}i;\nCREATE MATERIALIZED VIEW {p}mv AS SELECT id FROM {p}i;\nCREATE UNIQUE INDEX ON {p}mv (id);\nREFRESH MATERIALIZED VIEW CONCURRENTLY {p}mv;\n")),
        ("enum_add_value", format!("CREATE TYPE {p}mood AS ENUM ('sad');\nALTER TYPE {p}mood ADD VALUE 'happy';\nCREATE TABLE {p}j (m {p}mood DEFAULT 'happy');\n")),
        ("error_line3", format!("CREATE TABLE {p}k (id int);\nCREATE TABLE {p}l (id int);\nCREATE TABLE {p}k (id int);\nCREATE TABLE {p}m (id int);\n")),
        ("set_and_search_path", format!("SET statement_timeout = 0;\nSET search_path = public;\nSELECT pg_catalog.set_config('search_path', '', false);\nCREATE TABLE public.{p}n (id int);\nCREATE TABLE {p}o (id int);\n")),
        ("maintenance", format!("CREATE DATABASE {p}x;\nCREATE TABLE {p}q (id int);\nVACUUM ANALYZE {p}q;\nALTER SYSTEM SET work_mem = '64MB';\nCHECKPOINT;\nREINDEX DATABASE {p}x;\n")),
        // The file's own savepoint with the internal name doesn't take its
        // ROLLBACK; SET TRANSACTION after BEGIN is skipped rather than failing.
        ("savepoint_clash", format!("BEGIN;\nCREATE TABLE {p}sa (id int);\nSAVEPOINT dbclient_file_tx;\nCREATE TABLE {p}sb (id int);\nROLLBACK;\nCREATE TABLE {p}sc (id int);\n")),
        ("set_transaction", format!("BEGIN;\nSET TRANSACTION ISOLATION LEVEL SERIALIZABLE;\nCREATE TABLE {p}ta (id int);\nCOMMIT;\nSET SESSION CHARACTERISTICS AS TRANSACTION READ WRITE;\nCREATE TABLE {p}tb (id int);\n")),
        ("big", big),
    ];
    for (label, (cfg, password)) in &targets {
        let mut c = cfg.clone();
        c.save_password = password.is_some();
        let saved = state.store.upsert(c).await.unwrap();
        if let Some(pw) = password {
            state.secrets.set_password(&saved.id, pw).unwrap();
        }
        let check = connect(cfg, password.as_deref()).await;
        let rel = check.relational().unwrap();
        for (name, body) in &files {
            if *name == "big" && *label == "pooled" {
                continue;
            }
            let f = dir.join(format!("{name}.sql"));
            std::fs::write(&f, body).unwrap();
            let load = SqlLoad { path: f.display().to_string(), runner: Some(saved.id.clone()), temp: sqlfile::temp_name(), force_schema: true, ..Default::default() };
            let r = sql_snapshot(&state, &load, &Job::quiet()).await;
            let at = format!("{name} / {label}");
            let tables = |r: &Result<db_client_lib::schema_diff::model::Snapshot, db_client_lib::error::DbError>| -> Vec<String> {
                let mut v: Vec<String> = r.as_ref().unwrap_or_else(|e| panic!("{at}: {} {:?}", e.message, e.hint)).tables.iter().map(|t| t.name.clone()).collect();
                v.sort();
                v
            };
            let notes = r.as_ref().map(|s| s.notes.join(" | ")).unwrap_or_default();
            eprintln!("[{at}] {}", match &r { Ok(s) => format!("{} tables; {notes}", s.tables.len()), Err(e) => format!("{} / {:?}", e.message, e.hint) });
            match *name {
                "dollar_bodies" => assert_eq!(tables(&r), [format!("{p}a"), format!("{p}b")], "{at}"),
                "begin_atomic" => assert_eq!(tables(&r), [format!("{p}c"), format!("{p}d")], "{at}"),
                "tx_words" => {
                    // As in 1.11.0: the file's rollbacks are honoured.
                    assert_eq!(tables(&r), [format!("{p}e"), format!("{p}h2")], "{at}");
                    assert!(!notes.contains("账号") && !notes.contains("account"), "{at}: {notes}");
                }
                "concurrently" => {
                    assert_eq!(tables(&r), [format!("{p}i")], "{at}");
                    let s = r.as_ref().unwrap();
                    let idx: Vec<&str> = s.tables[0].indexes.iter().map(|i| i.name.as_str()).collect();
                    assert_eq!(idx, [format!("{p}i_v2")], "{at}");
                }
                "enum_add_value" => assert_eq!(tables(&r), [format!("{p}j")], "{at}"),
                "error_line3" => {
                    let e = r.as_ref().expect_err(&at);
                    assert!(e.message.contains('3'), "{at}: {}", e.message);
                }
                "set_and_search_path" => assert_eq!(tables(&r), [format!("{p}n"), format!("{p}o")], "{at}"),
                "savepoint_clash" => assert_eq!(tables(&r), [format!("{p}sc")], "{at}"),
                "set_transaction" => {
                    assert_eq!(tables(&r), [format!("{p}ta"), format!("{p}tb")], "{at}");
                    assert!(notes.contains("SET TRANSACTION"), "{at}: {notes}");
                }
                "maintenance" => {
                    assert_eq!(tables(&r), [format!("{p}q")], "{at}");
                    assert!(notes.contains("VACUUM"), "{at}: {notes}");
                }
                "big" => match &r {
                    Ok(s) => assert_eq!(s.tables.len(), big_n, "{at}"),
                    Err(e) => {
                        let h = e.hint.as_deref().unwrap_or_default();
                        assert!(h.contains("max_locks_per_transaction"), "{at}: {} {h}", e.message);
                        assert!(!h.contains("从头") && !h.contains("from scratch"), "{at}: {h}");
                    }
                },
                _ => unreachable!(),
            }
            // Nothing of the file stays, whatever happened.
            assert_eq!(tables_like(rel, p).await, 0, "{at}: tables left");
            let tmp = rel.exec_one(&format!("SELECT count(*) FROM pg_namespace WHERE nspname = '{}'", load.temp), 10).await.unwrap();
            assert_eq!(text(&tmp.rows[0][0]), "0", "{at}: temporary schema left");
            let db = rel.exec_one(&format!("SELECT count(*) FROM pg_database WHERE datname LIKE '{p}%'"), 10).await.unwrap();
            assert_eq!(text(&db.rows[0][0]), "0", "{at}: database created");
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
}
