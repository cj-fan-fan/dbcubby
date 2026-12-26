//! Project folders and pasted connection strings against real databases (1.11.0).
//!
//! ```sh
//! TEST_PG_URL=postgres://dbclient:dbclient@localhost:5432/dbclient \
//! TEST_MYSQL_URL=mysql://dbclient:dbclient@localhost:3306/dbclient \
//! TEST_REDIS_URL=redis://localhost:6379/15 \
//! TEST_MONGO_URL='mongodb://dbclient:dbclient@localhost:27017/?authSource=admin' \
//!   cargo test --test project_connect
//! # verify-full with the test CA (docker-compose.ssh-tls.yml, scripts/gen-test-secrets.sh):
//! TEST_TLS=1 TEST_SECRETS_DIR=docker/secrets TEST_PG_URL=… cargo test --test project_connect
//! ```
//!
//! - A project whose `.env.local` has the database URL with `sslmode=require`: scan → create →
//!   the app's own session runs over TLS, with the password from the password store.
//! - Pasted strings of every type: the draft the dialog gets connects ("Test Connection") with
//!   the password that came out of the string; MySQL with `ssl-mode=REQUIRED` really is TLS.
//! - `TEST_TLS`: `sslmode=verify-full&sslrootcert=<CA>` connects; the wrong CA is refused.
//!
//! Each part skips when its variable is not set. Nothing is created on the servers.
#![allow(clippy::disallowed_methods)]

use std::path::PathBuf;
use std::sync::Arc;

use db_client_lib::commands::project::{create_from_scan, parse_connection_string, scan_in, CreateItem, ProjectScans};
use db_client_lib::commands::query::execute_in;
use db_client_lib::connect::{self, Credentials};
use db_client_lib::ssh::known_hosts::KnownHosts;
use db_client_lib::ssh::SshEnv;
use db_client_lib::state::AppState;
use db_client_lib::store::config::{ConfigStore, ConnectionConfig, Environment, SslMode};
use db_client_lib::store::favorites::Favorites;
use db_client_lib::store::history::History;
use db_client_lib::store::projects::Projects;
use db_client_lib::store::secrets::Secrets;
use db_client_lib::store::settings::Settings;

fn var(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.trim().is_empty())
}

struct Scratch(PathBuf);

impl Scratch {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("n111-{tag}-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn ssh_env(dir: &std::path::Path) -> Arc<SshEnv> {
    Arc::new(SshEnv::new(KnownHosts { read_only: vec![], app_file: dir.join("known_hosts") }))
}

fn app_state(dir: &std::path::Path) -> AppState {
    let store = ConfigStore::load(dir).unwrap();
    let secrets = Secrets::dev_file(dir.join("passwords.json"));
    let settings = Settings::load(dir);
    let history = History::open(dir, settings.clone()).unwrap();
    let favorites = Favorites::load(dir);
    AppState::new(store, secrets, ssh_env(dir), history, favorites, settings)
}

/// Runs `sql` in a fresh session of `conn_id` and returns the output as JSON text.
async fn run(state: &AppState, conn_id: &str, sql: &str) -> String {
    let sid = state.open_session(conn_id, None).await.unwrap_or_else(|e| panic!("{e:#?}"));
    let out = execute_in(state, &sid, sql.into(), None, false, None).await.unwrap_or_else(|e| panic!("{sql}: {e:#?}"));
    state.close_session(&sid).await.unwrap();
    serde_json::to_string(&out).unwrap()
}

fn with_query(url: &str, q: &str) -> String {
    format!("{url}{}{q}", if url.contains('?') { '&' } else { '?' })
}

/// The pasted draft, saved the way the connection dialog saves it (password to the store).
async fn save_pasted(state: &AppState, url: &str) -> ConnectionConfig {
    let pasted = parse_connection_string(url.to_owned());
    assert!(pasted.failure.is_none(), "{url}: {:?}", pasted.failure);
    let mut cfg = pasted.config.unwrap();
    cfg.name = format!("n111 pasted {:?}", cfg.kind);
    let saved = state.store.upsert(cfg).await.unwrap();
    if let Some(pw) = pasted.password {
        state.secrets.set_password(&saved.id, &pw).unwrap();
    }
    saved
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn project_env_connects_over_tls() {
    let Some(url) = var("TEST_PG_URL") else { return };
    let data = Scratch::new("data");
    let project = Scratch::new("proj");
    std::fs::write(project.0.join("package.json"), "{\"name\":\"n111-tls-app\"}\n").unwrap();
    std::fs::write(
        project.0.join(".env.local"),
        format!("DATABASE_URL={}\nSTRIPE_SECRET_KEY=n111_canary_stripe\n", with_query(&url, "sslmode=require")),
    )
    .unwrap();
    let state = app_state(&data.0);
    let scans = ProjectScans::default();
    let projects = Projects::load(&data.0);
    let view = scan_in(&state, &scans, &projects, "n111-tls".into(), project.0.display().to_string()).await.unwrap();
    let f = view.found.iter().find(|f| f.source_key == ".env.local:DATABASE_URL").expect("found");
    assert_eq!(f.environment, Environment::Dev, "localhost in .env.local is development");
    let made = create_from_scan(
        &state,
        &scans,
        &projects,
        "n111-tls",
        &[CreateItem { id: f.id.clone(), name: "n111-tls-app · Development · PostgreSQL".into(), environment: f.environment }],
    )
    .await
    .unwrap();
    scans.forget("n111-tls");
    let cfg = &made[0];
    assert_eq!(cfg.ssl_mode, Some(SslMode::Require));
    let out = run(&state, &cfg.id, "SELECT CASE WHEN ssl THEN 'n111-tls-yes' ELSE 'n111-tls-no' END FROM pg_stat_ssl WHERE pid = pg_backend_pid()").await;
    assert!(out.contains("n111-tls-yes"), "{out}");
    // Remembered: the project and its connection, nothing else.
    let root = view.root.clone();
    let rec = projects.list().into_iter().find(|p| p.path == root).expect("remembered");
    assert_eq!(rec.links.len(), 1);
    let file = std::fs::read_to_string(data.0.join("projects.json")).unwrap();
    assert!(!file.contains("dbclient:") && !file.contains("n111_canary"), "{file}");
    state.disconnect(&cfg.id).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pasted_strings_connect() {
    let data = Scratch::new("paste");
    let state = app_state(&data.0);
    let env = ssh_env(&data.0);

    if let Some(url) = var("TEST_PG_URL") {
        let cfg = save_pasted(&state, &url).await;
        assert!(cfg.uri.is_none() && cfg.host.is_some());
        assert!(run(&state, &cfg.id, "SELECT 'n111-pg-ok'").await.contains("n111-pg-ok"));
        // The key=value form of the same server.
        let u = db_client_lib::project::connstr::parse(&url).unwrap();
        let (host, port, db, user) = (u.host.clone().unwrap(), u.port.unwrap(), u.database.clone().unwrap(), u.user.clone().unwrap());
        let pw = u.password.as_ref().map(|p| p.to_string()).unwrap_or_default();
        let kv = format!("host={host} port={port} dbname={db} user={user} password={pw}");
        let cfg = save_pasted(&state, &kv).await;
        assert!(run(&state, &cfg.id, "SELECT 'n111-kv-ok'").await.contains("n111-kv-ok"));
        // JDBC with the credentials in the query.
        let jdbc = format!("jdbc:postgresql://{host}:{port}/{db}?user={user}&password={pw}");
        let cfg = save_pasted(&state, &jdbc).await;
        assert!(run(&state, &cfg.id, "SELECT 'n111-jdbc-ok'").await.contains("n111-jdbc-ok"));
    }

    if let Some(url) = var("TEST_MYSQL_URL") {
        let plain = url.split('?').next().unwrap();
        let cfg = save_pasted(&state, &with_query(plain, "ssl-mode=REQUIRED")).await;
        assert_eq!(cfg.ssl_mode, Some(SslMode::Require));
        let out = run(&state, &cfg.id, "SHOW SESSION STATUS LIKE 'Ssl_cipher'").await;
        assert!(out.contains("Ssl_cipher") && !out.contains("\"\""), "MySQL over TLS: {out}");
        // SQLAlchemy driver suffix.
        let cfg = save_pasted(&state, &plain.replacen("mysql://", "mysql+pymysql://", 1)).await;
        assert!(run(&state, &cfg.id, "SELECT 'n111-my-ok'").await.contains("n111-my-ok"));
    }

    // Redis and MongoDB: the "Test Connection" path with the draft and the pasted password.
    for name in ["TEST_REDIS_URL", "TEST_MONGO_URL"] {
        let Some(url) = var(name) else { continue };
        let pasted = parse_connection_string(url.clone());
        let mut cfg = pasted.config.unwrap_or_else(|| panic!("{url}"));
        cfg.id = uuid::Uuid::new_v4().to_string();
        if let Some(uri) = &cfg.uri {
            assert!(!uri.contains(":dbclient@"), "the password is not in the saved URI: {uri}");
        }
        let creds = Credentials { password: pasted.password, ..Default::default() };
        let report = connect::test(&cfg, &creds, &env).await;
        assert!(report.ok, "{name}: {:#?}", report.error);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pasted_verify_full_with_ca() {
    let (Some(url), true) = (var("TEST_PG_URL"), var("TEST_TLS").is_some_and(|v| v != "0")) else { return };
    let secrets = var("TEST_SECRETS_DIR").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../docker/secrets"));
    let ca = secrets.join("ca/ca.crt");
    let other = secrets.join("ca/other-ca.crt");
    assert!(ca.exists(), "{} missing: run scripts/gen-test-secrets.sh", ca.display());
    let data = Scratch::new("vf");
    let state = app_state(&data.0);
    let env = ssh_env(&data.0);

    let cfg = save_pasted(&state, &with_query(&url, &format!("sslmode=verify-full&sslrootcert={}", ca.display()))).await;
    assert_eq!(cfg.ssl_mode, Some(SslMode::VerifyFull));
    assert_eq!(cfg.tls.as_ref().and_then(|t| t.ca_file.as_deref()), Some(ca.to_str().unwrap()));
    let out = run(&state, &cfg.id, "SELECT CASE WHEN ssl THEN 'n111-tls-yes' ELSE 'n111-tls-no' END FROM pg_stat_ssl WHERE pid = pg_backend_pid()").await;
    assert!(out.contains("n111-tls-yes"), "{out}");

    let pasted = parse_connection_string(with_query(&url, &format!("sslmode=verify-full&sslrootcert={}", other.display())));
    let mut bad = pasted.config.unwrap();
    bad.id = uuid::Uuid::new_v4().to_string();
    let creds = Credentials { password: pasted.password, ..Default::default() };
    let report = connect::test(&bad, &creds, &env).await;
    assert!(!report.ok, "the wrong CA must be refused");
}
