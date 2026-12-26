//! Edge cases of the database health check (1.13.0), against the same servers as
//! `tests/health.rs`, each a case that once gave a wrong result or none:
//! - Supabase-like PostgreSQL (`TEST_SUPA_PG_URL`): views that hand over tables anon can't read
//!   (other schema, no privilege, RLS skipped; nested; materialized), privileges given by column,
//!   through PUBLIC and through a role, tables owned by anon, restrictive policies, "signed in
//!   reads everything" in its real spellings, foreign tables, LDAP / Spring hashes, column names,
//!   BYPASSRLS / CREATEROLE accounts, the read-only transaction (a write is refused), statistics
//!   unchanged, a locked table (unseen, never "fixed"), the 5000-table limit said, `pgrst`
//!   settings of another database ignored;
//! - TLS seen from the client (`TEST_TLS`, `TEST_PGBOUNCER_URL`);
//! - MySQL (`TEST_MYSQL_ROOT_URL`): the read-only transaction refuses writes, admin rights without
//!   ALL / SUPER, a locked table;
//! - MongoDB (`TEST_MONGO_URL`): a user that can list but not read collections;
//! - Redis (`TEST_REDIS_URL`): another ACL user while `default` has no password, "almost all"
//!   commands, NOPERM on ACL WHOAMI;
//! - SQLite with 3100 tables, a project folder (deep folders, a key in next.config.js, a JWT
//!   followed by a period, `.env` lines that aren't read).
//!
//! Test objects are named `n113r_*` (inside the stage's `n113_` prefix rule: `n113` first) and
//! dropped at the end, also when an assertion fails. Each Supabase-like test runs in a database
//! of its own (`own_db`): the tests run in parallel and a health check looks at the
//! whole database, so a shared one let one test's tables change another test's results. Without a variable the test prints
//! `SKIPPED <test>: <variable> not set`.
#![allow(clippy::disallowed_methods)]

#[path = "common/access.rs"]
mod access;

use std::collections::BTreeMap;
use std::io::Write as _;
use std::panic::AssertUnwindSafe;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures_util::FutureExt;

use db_client_lib::commands::health::run_in;
use db_client_lib::drivers::DbKind;
use db_client_lib::health::fix;
use db_client_lib::health::model::{CheckResult, Finding, Level, Reason, Run, Status};
use db_client_lib::health::ProjectCtx;
use db_client_lib::ssh::known_hosts::KnownHosts;
use db_client_lib::ssh::SshEnv;
use db_client_lib::state::AppState;
use db_client_lib::store::config::{ConfigStore, ConnectionConfig, Environment, SslMode};
use db_client_lib::store::favorites::Favorites;
use db_client_lib::store::history::History;
use db_client_lib::store::secrets::Secrets;
use db_client_lib::store::settings::Settings;

// ---- helpers (as in tests/health.rs) ------------------------------------------------------

struct Env {
    state: AppState,
    dir: PathBuf,
}

impl Drop for Env {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn scratch_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("n113-health-{tag}-{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// A scratch folder removed when dropped, also when the test fails (otherwise folders are left behind).
struct Scratch(PathBuf);

impl std::ops::Deref for Scratch {
    type Target = PathBuf;
    fn deref(&self) -> &PathBuf {
        &self.0
    }
}

impl AsRef<Path> for Scratch {
    fn as_ref(&self) -> &Path {
        &self.0
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn scratch(tag: &str) -> Scratch {
    Scratch(scratch_dir(tag))
}

fn env() -> Env {
    let dir = scratch_dir("data");
    let store = ConfigStore::load(&dir).unwrap();
    let secrets = Secrets::dev_file(dir.join("passwords.json"));
    let ssh = Arc::new(SshEnv::new(KnownHosts { read_only: vec![], app_file: dir.join("known_hosts") }));
    let settings = Settings::load(&dir);
    let history = History::open(&dir, settings.clone()).unwrap();
    let favorites = Favorites::load(&dir);
    Env { state: AppState::new(store, secrets, ssh, history, favorites, settings), dir }
}

fn config(kind: DbKind) -> ConnectionConfig {
    ConnectionConfig {
        id: String::new(),
        name: format!("{kind:?} health test"),
        kind,
        color: None,
        environment: Environment::Dev,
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

fn skipped(test: &str, why: &str) {
    let _ = writeln!(std::io::stderr(), "SKIPPED {test}: {why}");
}

fn var(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

async fn add(env: &Env, cfg: ConnectionConfig, pw: Option<String>) -> String {
    let id = env.state.store.upsert(cfg).await.unwrap().id;
    if let Some(pw) = pw {
        env.state.remember_password(&id, pw).await;
    }
    id
}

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

async fn check(env: &Env, id: &str, project: Option<ProjectCtx>) -> Run {
    let started = Instant::now();
    let run = run_in(&env.state, project, id, None, &AtomicBool::new(false), &|_| {}).await.unwrap();
    assert!(started.elapsed() < Duration::from_secs(65), "the whole run has a 60 s limit");
    run
}

fn result<'a>(run: &'a Run, check: &str) -> &'a CheckResult {
    run.checks.iter().find(|c| c.check == check).unwrap_or_else(|| panic!("{check} missing from {:?}", run.checks.iter().map(|c| &c.check).collect::<Vec<_>>()))
}

fn findings<'a>(run: &'a Run, check: &str) -> Vec<&'a Finding> {
    run.findings.iter().filter(|f| f.check == check).collect()
}

/// The finding of `check` on table (or object) `name`.
fn on<'a>(run: &'a Run, check: &str, name: &str) -> Option<&'a Finding> {
    run.findings.iter().find(|f| {
        f.check == check
            && (f.target.table.as_deref() == Some(name)
                || f.target.object.as_deref().is_some_and(|o| o == name || o.starts_with(&format!("{name}(")))
                || f.target.column.as_deref() == Some(name)
                || f.target.setting.as_deref() == Some(name))
    })
}

fn col<'a>(run: &'a Run, check: &str, table: &str, column: &str) -> Option<&'a Finding> {
    run.findings.iter().find(|f| f.check == check && f.target.table.as_deref() == Some(table) && f.target.column.as_deref() == Some(column))
}

fn fact<'a>(f: &'a Finding, key: &str) -> Option<&'a serde_json::Value> {
    f.facts.get(key)
}

/// Every check ran or says why it didn't; none failed with an unexplained error.
fn no_errors(run: &Run) {
    for c in &run.checks {
        assert!(
            !(c.status == Status::NotChecked && c.reason == Some(Reason::Error)),
            "{} failed: {:?}",
            c.check,
            c.detail
        );
    }
}

fn summary(run: &Run) -> String {
    let mut by: BTreeMap<&str, usize> = BTreeMap::new();
    for f in &run.findings {
        *by.entry(f.check.as_str()).or_default() += 1;
    }
    let nc: Vec<String> = run.checks.iter().filter(|c| c.status == Status::NotChecked).map(|c| format!("{}:{:?}", c.check, c.reason)).collect();
    format!("{} ms, findings {by:?}, not checked {nc:?}", run.duration_ms)
}

// ---- PostgreSQL helpers -------------------------------------------------------------------

fn pg_cfg(url: &str) -> (ConnectionConfig, Option<String>) {
    let parsed: tokio_postgres::Config = url.parse().expect("PostgreSQL URL");
    let mut cfg = config(DbKind::Postgres);
    cfg.host = Some(match parsed.get_hosts().first() {
        Some(tokio_postgres::config::Host::Tcp(h)) => h.clone(),
        _ => "localhost".into(),
    });
    cfg.port = parsed.get_ports().first().copied();
    cfg.user = parsed.get_user().map(str::to_owned);
    cfg.database = parsed.get_dbname().map(str::to_owned);
    cfg.ssl_mode = Some(SslMode::Disable);
    let pw = parsed.get_password().map(|p| String::from_utf8_lossy(p).into_owned());
    (cfg, pw)
}

async fn pg_admin(url: &str) -> tokio_postgres::Client {
    let (client, conn) = tokio_postgres::connect(url, tokio_postgres::NoTls).await.unwrap();
    tokio::spawn(conn);
    client
}

/// A database of its own on the Supabase-like server, set up as docker/supabase-pg/init.sql sets
/// up `dbclient` (default grants, `api`, `auth` with auth.uid() and auth.role(); the roles and
/// their settings are the server's, made once by init.sql). The tests run in
/// parallel, and the health check looks at every schema of the database it's connected to, so
/// a test sharing `dbclient` saw the other tests' tables come, go and get locked (and pushed past
/// the sampling and listing limits). Returns the URL of the new database; `drop_db` removes it.
async fn own_db(server_url: &str, name: &str) -> String {
    let server = pg_admin(server_url).await;
    server.batch_execute(&format!("DROP DATABASE IF EXISTS {name} WITH (FORCE)")).await.unwrap();
    server.batch_execute(&format!("CREATE DATABASE {name}")).await.unwrap();
    let (base, query) = server_url.split_once('?').unwrap_or((server_url, ""));
    let root = base.rsplit_once('/').map_or(base, |(r, _)| r);
    let url = if query.is_empty() { format!("{root}/{name}") } else { format!("{root}/{name}?{query}") };
    let init: String = include_str!("../../docker/supabase-pg/init.sql")
        .lines()
        .filter(|l| !(l.starts_with("CREATE ROLE") || l.starts_with("ALTER ROLE") || l.starts_with("GRANT anon, authenticated, service_role TO")))
        .collect::<Vec<_>>()
        .join("\n");
    pg_admin(&url).await.batch_execute(&init).await.unwrap();
    url
}

async fn drop_db(server_url: &str, name: &str) {
    let _ = pg_admin(server_url).await.batch_execute(&format!("DROP DATABASE IF EXISTS {name} WITH (FORCE)")).await;
}

async fn pg_rows(c: &tokio_postgres::Client, sql: &str) -> Vec<Vec<String>> {
    let msgs = c.simple_query(sql).await.unwrap_or_else(|e| panic!("{sql}: {e}"));
    msgs.into_iter()
        .filter_map(|m| match m {
            tokio_postgres::SimpleQueryMessage::Row(r) => Some((0..r.len()).map(|i| r.get(i).unwrap_or("∅").to_owned()).collect()),
            _ => None,
        })
        .collect()
}

fn mysql_from(name: &str) -> Option<(ConnectionConfig, Option<String>, String)> {
    let url = var(name)?;
    let (base, _) = url.split_once('?').unwrap_or((&url, ""));
    let opts = mysql_async::Opts::from_url(base).expect(name);
    let mut cfg = config(DbKind::Mysql);
    cfg.host = Some(opts.ip_or_hostname().to_owned());
    cfg.port = Some(opts.tcp_port());
    cfg.user = opts.user().map(str::to_owned);
    cfg.database = Some(opts.db_name().unwrap_or("dbclient").to_owned());
    Some((cfg, opts.pass().map(str::to_owned), base.to_owned()))
}

fn redis_cfg(url: &str) -> (ConnectionConfig, Option<String>) {
    use redis::IntoConnectionInfo;
    let info = url.into_connection_info().unwrap();
    let mut cfg = config(DbKind::Redis);
    let redis::ConnectionAddr::Tcp(host, port) = info.addr().clone() else { panic!("plain TCP expected") };
    cfg.host = Some(host);
    cfg.port = Some(port);
    (cfg, info.redis_settings().password().map(str::to_owned))
}

fn strs(v: Option<&serde_json::Value>) -> Vec<String> {
    v.and_then(|v| v.as_array()).map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_owned)).collect()).unwrap_or_default()
}

// ==== PostgreSQL (Supabase-like) ================================================================

const R_SETUP: &str = r#"
-- anon is NOINHERIT (as on Supabase): only WITH INHERIT TRUE passes a role's privileges on.
CREATE ROLE n113r_reader NOLOGIN;
GRANT n113r_reader TO anon WITH INHERIT TRUE;
CREATE ROLE n113r_reader_no NOLOGIN;
GRANT n113r_reader_no TO anon;
CREATE ROLE n113r_grp NOLOGIN;
GRANT n113r_grp TO anon WITH INHERIT TRUE;
CREATE ROLE n113r_grp_no NOLOGIN;
GRANT n113r_grp_no TO anon;
-- Privileges by column, through PUBLIC, through a role; write-only by column
CREATE TABLE public.n113r_colgrant (id int PRIMARY KEY, email text, secret text);
REVOKE ALL ON public.n113r_colgrant FROM anon, authenticated;
GRANT SELECT (id, email) ON public.n113r_colgrant TO anon;
CREATE TABLE public.n113r_colnoemail (id int PRIMARY KEY, email text);
REVOKE ALL ON public.n113r_colnoemail FROM anon, authenticated;
GRANT SELECT (id) ON public.n113r_colnoemail TO anon;
CREATE TABLE public.n113r_viapublic (id int PRIMARY KEY, v text);
REVOKE ALL ON public.n113r_viapublic FROM anon, authenticated;
GRANT SELECT ON public.n113r_viapublic TO PUBLIC;
CREATE TABLE public.n113r_inherit (id int PRIMARY KEY, v text);
REVOKE ALL ON public.n113r_inherit FROM anon, authenticated;
GRANT SELECT ON public.n113r_inherit TO n113r_reader;
CREATE TABLE public.n113r_inherit_no (id int PRIMARY KEY, v text);
REVOKE ALL ON public.n113r_inherit_no FROM anon, authenticated;
GRANT SELECT ON public.n113r_inherit_no TO n113r_reader_no;
CREATE TABLE public.n113r_colwrite (id int PRIMARY KEY, v text);
REVOKE ALL ON public.n113r_colwrite FROM anon, authenticated;
GRANT UPDATE (v) ON public.n113r_colwrite TO anon;
CREATE TABLE public.n113r_closed (id int PRIMARY KEY, v text);
REVOKE ALL ON public.n113r_closed FROM anon, authenticated;
-- Owned by anon (the owner skips RLS); FORCE makes it apply
CREATE TABLE public.n113r_ownedanon (id int PRIMARY KEY, v text);
ALTER TABLE public.n113r_ownedanon ENABLE ROW LEVEL SECURITY;
CREATE POLICY nobody ON public.n113r_ownedanon FOR SELECT TO anon USING (false);
ALTER TABLE public.n113r_ownedanon OWNER TO anon;
CREATE TABLE public.n113r_ownedforced (id int PRIMARY KEY, v text);
ALTER TABLE public.n113r_ownedforced ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.n113r_ownedforced FORCE ROW LEVEL SECURITY;
CREATE POLICY nobody ON public.n113r_ownedforced FOR SELECT TO anon USING (false);
ALTER TABLE public.n113r_ownedforced OWNER TO anon;
-- Permissive true + restrictive false: closed; + restrictive true: open
CREATE TABLE public.n113r_mixed (id int PRIMARY KEY, v text);
ALTER TABLE public.n113r_mixed ENABLE ROW LEVEL SECURITY;
CREATE POLICY open_all ON public.n113r_mixed FOR ALL TO anon USING (true) WITH CHECK (true);
CREATE POLICY but_no ON public.n113r_mixed AS RESTRICTIVE FOR ALL TO anon USING (false) WITH CHECK (false);
CREATE TABLE public.n113r_mixed_open (id int PRIMARY KEY, v text);
ALTER TABLE public.n113r_mixed_open ENABLE ROW LEVEL SECURITY;
CREATE POLICY open_all ON public.n113r_mixed_open FOR INSERT TO anon WITH CHECK (true);
CREATE POLICY also_yes ON public.n113r_mixed_open AS RESTRICTIVE FOR INSERT TO anon WITH CHECK (1 = 1);
-- policy TO public / TO a role anon belongs to
CREATE TABLE public.n113r_pubins (id int PRIMARY KEY, v text);
ALTER TABLE public.n113r_pubins ENABLE ROW LEVEL SECURITY;
CREATE POLICY ins_all ON public.n113r_pubins FOR INSERT TO public WITH CHECK (true);
CREATE TABLE public.n113r_grpins (id int PRIMARY KEY, v text);
ALTER TABLE public.n113r_grpins ENABLE ROW LEVEL SECURITY;
CREATE POLICY ins_grp ON public.n113r_grpins FOR INSERT TO n113r_grp WITH CHECK (true);
CREATE TABLE public.n113r_grpins_no (id int PRIMARY KEY, v text);
ALTER TABLE public.n113r_grpins_no ENABLE ROW LEVEL SECURITY;
CREATE POLICY ins_grp ON public.n113r_grpins_no FOR INSERT TO n113r_grp_no WITH CHECK (true);
-- Restrictive only
CREATE TABLE public.n113r_restonly (id int PRIMARY KEY);
ALTER TABLE public.n113r_restonly ENABLE ROW LEVEL SECURITY;
CREATE POLICY r ON public.n113r_restonly AS RESTRICTIVE FOR SELECT USING (true);
-- Signed-in reads everything, in its real spellings; own-rows forms not reported
CREATE TABLE public.n113r_sr1 (id int PRIMARY KEY, user_id uuid, email text);
ALTER TABLE public.n113r_sr1 ENABLE ROW LEVEL SECURITY;
CREATE POLICY p ON public.n113r_sr1 FOR SELECT TO authenticated USING (auth.uid() IS NOT NULL);
CREATE TABLE public.n113r_sr2 (id int PRIMARY KEY, user_id uuid);
ALTER TABLE public.n113r_sr2 ENABLE ROW LEVEL SECURITY;
CREATE POLICY p ON public.n113r_sr2 FOR SELECT TO authenticated USING ((select auth.uid()) is not null);
CREATE TABLE public.n113r_sr3 (id int PRIMARY KEY, user_id uuid);
ALTER TABLE public.n113r_sr3 ENABLE ROW LEVEL SECURITY;
CREATE POLICY p ON public.n113r_sr3 FOR SELECT TO authenticated USING (auth.role() = 'authenticated');
CREATE TABLE public.n113r_sr4 (id int PRIMARY KEY, user_id uuid);
ALTER TABLE public.n113r_sr4 ENABLE ROW LEVEL SECURITY;
CREATE POLICY p ON public.n113r_sr4 FOR SELECT TO authenticated USING (current_setting('request.jwt.claim.role', true) = 'authenticated');
CREATE TABLE public.n113r_sr5 (id int PRIMARY KEY, user_id uuid);
ALTER TABLE public.n113r_sr5 ENABLE ROW LEVEL SECURITY;
CREATE POLICY p ON public.n113r_sr5 FOR SELECT TO authenticated USING (true);
CREATE TABLE public.n113r_sr6 (id int PRIMARY KEY, user_id uuid);
ALTER TABLE public.n113r_sr6 ENABLE ROW LEVEL SECURITY;
CREATE POLICY p ON public.n113r_sr6 FOR SELECT TO authenticated USING ((select auth.uid())::text IS NOT NULL);
CREATE TABLE public.n113r_own1 (id int PRIMARY KEY, user_id uuid, body text);
ALTER TABLE public.n113r_own1 ENABLE ROW LEVEL SECURITY;
CREATE POLICY mine ON public.n113r_own1 FOR ALL TO authenticated USING ((select auth.uid()) = user_id) WITH CHECK ((select auth.uid()) = user_id);
CREATE TABLE public.n113r_own2 (id int PRIMARY KEY, user_id text);
ALTER TABLE public.n113r_own2 ENABLE ROW LEVEL SECURITY;
CREATE POLICY mine ON public.n113r_own2 FOR SELECT TO authenticated USING (auth.uid()::text = user_id);
CREATE TABLE public.n113r_wsel (id int PRIMARY KEY, body text);
ALTER TABLE public.n113r_wsel ENABLE ROW LEVEL SECURITY;
CREATE POLICY upd ON public.n113r_wsel FOR UPDATE TO authenticated USING ((select auth.uid()) is not null);
-- Views (other schema, no privilege, RLS, nested, invoker, materialized, authenticated only)
CREATE SCHEMA n113r_priv;
CREATE TABLE n113r_priv.n113r_secret (id int PRIMARY KEY, email text, password text);
CREATE VIEW public.n113r_v_hidden AS SELECT id, email, password FROM n113r_priv.n113r_secret;
GRANT SELECT ON public.n113r_v_hidden TO anon;
CREATE VIEW public.n113r_v_inner AS SELECT id, email FROM n113r_priv.n113r_secret;
REVOKE ALL ON public.n113r_v_inner FROM anon, authenticated;
CREATE VIEW public.n113r_v_outer AS SELECT id FROM public.n113r_v_inner;
GRANT SELECT ON public.n113r_v_outer TO anon;
CREATE VIEW public.n113r_v_barrier WITH (security_barrier) AS SELECT id, body FROM public.n113r_own1;
GRANT SELECT ON public.n113r_v_barrier TO anon;
CREATE VIEW public.n113r_v_inv WITH (security_invoker = true) AS SELECT id, email FROM n113r_priv.n113r_secret;
GRANT SELECT ON public.n113r_v_inv TO anon;
CREATE TABLE public.n113r_open (id int PRIMARY KEY, v text);
GRANT SELECT ON public.n113r_open TO anon;
CREATE VIEW public.n113r_v_open AS SELECT id, v FROM public.n113r_open;
GRANT SELECT ON public.n113r_v_open TO anon;
CREATE VIEW public.n113r_v_auth AS SELECT id FROM public.n113r_closed;
REVOKE ALL ON public.n113r_v_auth FROM anon;
GRANT SELECT ON public.n113r_v_auth TO authenticated;
CREATE TABLE public.n113r_mvbase (id int PRIMARY KEY, email text);
REVOKE ALL ON public.n113r_mvbase FROM anon, authenticated;
CREATE MATERIALIZED VIEW public.n113r_mv AS SELECT id, email FROM public.n113r_mvbase;
GRANT SELECT ON public.n113r_mv TO anon;
-- Hashes, look-alike column names, values starting with ! or *
CREATE TABLE public.n113r_pw (id int PRIMARY KEY, pass_ssha text, pass_spring text, password_token text, password_expired text,
  password_change_token text, pw text, user_pw text, pw_bang text, mobile_order_no text, cell_tower_id bigint) WITH (autovacuum_enabled = false);
REVOKE ALL ON public.n113r_pw FROM anon, authenticated;
-- Supabase's postgres-like account; CREATEROLE only; an ordinary one
CREATE ROLE n113r_pgish LOGIN NOSUPERUSER BYPASSRLS PASSWORD 'n113r-pgish-pw';
CREATE ROLE n113r_creator LOGIN NOSUPERUSER CREATEROLE PASSWORD 'n113r-creator-pw';
CREATE ROLE n113r_plain LOGIN NOSUPERUSER PASSWORD 'n113r-plain-pw';
"#;

const R_CLEANUP: &str = r#"
DROP MATERIALIZED VIEW IF EXISTS public.n113r_mv;
DROP VIEW IF EXISTS public.n113r_v_hidden, public.n113r_v_outer, public.n113r_v_inner, public.n113r_v_barrier, public.n113r_v_inv,
  public.n113r_v_open, public.n113r_v_auth;
DROP TABLE IF EXISTS public.n113r_colgrant, public.n113r_colnoemail, public.n113r_viapublic, public.n113r_inherit, public.n113r_inherit_no, public.n113r_colwrite,
  public.n113r_closed, public.n113r_ownedanon, public.n113r_ownedforced, public.n113r_mixed, public.n113r_mixed_open, public.n113r_pubins,
  public.n113r_grpins, public.n113r_grpins_no, public.n113r_restonly, public.n113r_sr1, public.n113r_sr2, public.n113r_sr3, public.n113r_sr4, public.n113r_sr5,
  public.n113r_sr6, public.n113r_own1, public.n113r_own2, public.n113r_wsel, public.n113r_open, public.n113r_mvbase, public.n113r_pw CASCADE;
DROP SCHEMA IF EXISTS n113r_priv CASCADE;
DO $$ DECLARE r text; BEGIN
  FOREACH r IN ARRAY ARRAY['n113r_pgish', 'n113r_creator', 'n113r_plain', 'n113r_reader', 'n113r_reader_no', 'n113r_grp', 'n113r_grp_no'] LOOP
    IF EXISTS (SELECT 1 FROM pg_roles WHERE rolname = r) THEN EXECUTE format('DROP OWNED BY %I', r); EXECUTE format('DROP ROLE %I', r); END IF;
  END LOOP;
END $$;
"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pg_rls_views_privileges() {
    let Some(server_url) = var("TEST_SUPA_PG_URL") else {
        return skipped("pg_rls_views_privileges", "TEST_SUPA_PG_URL not set");
    };
    let url = own_db(&server_url, "n113r_rvdb").await;
    let admin = pg_admin(&url).await;
    let _ = admin.batch_execute(R_CLEANUP).await;
    let env = env();
    with_cleanup(
        async {
            admin.batch_execute(R_SETUP).await.unwrap();
            let mut ins = String::new();
            for i in 0..20 {
                ins.push_str(&format!(
                    "INSERT INTO public.n113r_pw VALUES ({i}, '{{SSHA}}W6ph5Mm5Pz8GgiULbPgzG37mj9g=', '{{bcrypt}}$2a$10$N9qo8uLOickgx2ZMRZoMyeIjZAgcfl7p92ldGxad68LJZdL17lhWy',
                      'n113r-tok{i}abcdefghijkl', 'N', 'n113r-chg{i}abcdefgh', 'n113r-pw{i}', 'n113r-upw{i}', '!n113r-Bang{i}', '2026121400{:04}', {});\n",
                    i,
                    4_600_000_000i64 + i64::from(i)
                ));
            }
            admin.batch_execute(&ins).await.unwrap();
            admin.batch_execute("INSERT INTO n113r_priv.n113r_secret VALUES (1, 'a@b.c', 'n113r-plain-secret'); REFRESH MATERIALIZED VIEW public.n113r_mv;").await.unwrap();
            let (cfg, pw) = pg_cfg(&url);
            let id = add(&env, cfg, pw).await;
            let run = check(&env, &id, None).await;
            no_errors(&run);
            eprintln!("{}", summary(&run));

            // Column grants, PUBLIC, role membership; the columns in the evidence.
            let f = on(&run, "rls_disabled", "n113r_colgrant").expect("SELECT (id, email) to anon");
            assert_eq!(f.level, Level::Danger);
            assert!(strs(fact(f, "anon")).contains(&"SELECT".to_owned()));
            assert_eq!(strs(fact(f, "anonColumns")), ["id", "email"]);
            assert_eq!(strs(fact(f, "emailColumns")), ["email"]);
            let f = on(&run, "rls_disabled", "n113r_colnoemail").expect("SELECT (id) to anon");
            assert!(fact(f, "emailColumns").is_none(), "email isn't readable by anon: {:?}", f.facts);
            let f = on(&run, "rls_disabled", "n113r_viapublic").expect("SELECT to PUBLIC");
            assert_eq!(strs(fact(f, "anon")), ["SELECT"]);
            assert!(fact(f, "anonColumns").is_none(), "the whole table is granted");
            assert!(on(&run, "rls_disabled", "n113r_inherit").is_some(), "SELECT through a role anon inherits");
            assert!(on(&run, "rls_disabled", "n113r_inherit_no").is_none(), "a role anon is a member of without INHERIT gives it nothing");
            let f = on(&run, "rls_disabled", "n113r_colwrite").expect("UPDATE (v) to anon");
            assert_eq!(strs(fact(f, "anon")), ["UPDATE"]);
            assert_eq!(strs(fact(f, "anonWriteColumns")), ["v"]);
            assert!(on(&run, "rls_disabled", "n113r_closed").is_none());

            // Owned by anon.
            let f = on(&run, "rls_disabled", "n113r_ownedanon").expect("the owner anon skips RLS");
            assert_eq!(fact(f, "ownerRole"), Some(&serde_json::json!("anon")));
            let plan = fix::plan(DbKind::Postgres, f, run.version_num.unwrap_or(0), false).expect("a fix");
            assert!(plan.statements.iter().any(|s| s.contains("FORCE ROW LEVEL SECURITY")), "{:?}", plan.statements);
            assert!(on(&run, "rls_disabled", "n113r_ownedforced").is_none(), "FORCE: RLS applies to the owner");

            // A restrictive policy that isn't always true closes it.
            assert!(on(&run, "rls_policy_always_true", "n113r_mixed").is_none(), "restrictive USING (false)");
            assert!(on(&run, "rls_policy_always_true", "n113r_mixed_open").is_some(), "restrictive (1 = 1) closes nothing");
            let f = on(&run, "rls_policy_always_true", "n113r_pubins").expect("TO public WITH CHECK (true)");
            assert_eq!(f.level, Level::Danger);
            assert!(on(&run, "rls_policy_always_true", "n113r_grpins").is_some(), "TO a role anon inherits");
            assert!(on(&run, "rls_policy_always_true", "n113r_grpins_no").is_none(), "TO a role anon doesn't inherit: the policy doesn't apply to anon");

            // Restrictive policies only.
            let f = on(&run, "rls_no_policy", "n113r_restonly").expect("restrictive only lets nothing through");
            assert_eq!(fact(f, "restrictiveOnly"), Some(&serde_json::json!(true)));

            // "signed in reads everything", every spelling; own-row forms aren't reported.
            for t in ["n113r_sr1", "n113r_sr2", "n113r_sr3", "n113r_sr4", "n113r_sr5", "n113r_sr6"] {
                let f = on(&run, "rls_policy_public_read", t).unwrap_or_else(|| panic!("{t} signed-in read of everything"));
                assert_eq!(f.level, Level::Warn, "{t}");
                assert_eq!(fact(f, "signedIn"), Some(&serde_json::json!(true)), "{t}");
                assert_eq!(fact(f, "role"), Some(&serde_json::json!("authenticated")), "{t}");
            }
            assert_eq!(strs(fact(on(&run, "rls_policy_public_read", "n113r_sr1").unwrap(), "emailColumns")), ["email"]);
            for t in ["n113r_own1", "n113r_own2"] {
                assert!(on(&run, "rls_policy_public_read", t).is_none(), "{t}: own rows");
                assert!(on(&run, "rls_policy_always_true", t).is_none(), "{t}: own rows");
            }
            let f = on(&run, "rls_policy_always_true", "n113r_wsel").expect("(select auth.uid()) is not null on UPDATE");
            assert_eq!(fact(f, "signedIn"), Some(&serde_json::json!(true)));

            // Views.
            let f = on(&run, "rls_bypass_view", "n113r_v_hidden").expect("view over a table in a schema the API doesn't expose");
            assert_eq!(f.level, Level::Danger);
            assert_eq!(strs(fact(f, "hiddenTables")), ["n113r_priv.n113r_secret"]);
            assert_eq!(strs(fact(f, "columns")), ["id", "email", "password"]);
            assert_eq!(strs(fact(f, "emailColumns")), ["email"]);
            assert_eq!(strs(fact(f, "roles")), ["anon", "authenticated"]);
            let f = on(&run, "rls_bypass_view", "n113r_v_outer").expect("a view on a view, down to the hidden table");
            assert_eq!(strs(fact(f, "hiddenTables")), ["n113r_priv.n113r_secret"]);
            let f = on(&run, "rls_bypass_view", "n113r_v_barrier").expect("security_barrier is not security_invoker");
            assert_eq!(strs(fact(f, "rlsTables")), ["public.n113r_own1"]);
            assert!(on(&run, "rls_bypass_view", "n113r_v_inv").is_none(), "security_invoker");
            assert!(on(&run, "rls_bypass_view", "n113r_v_open").is_none(), "anon reads the table in full anyway");
            let f = on(&run, "rls_bypass_view", "n113r_v_auth").expect("readable by signed-in users only");
            assert_eq!(strs(fact(f, "roles")), ["authenticated"]);
            assert_eq!(strs(fact(f, "noAccessTables")), ["public.n113r_closed"]);
            let f = on(&run, "rls_bypass_view", "n113r_mv").expect("materialized view over a table anon can't read");
            assert_eq!(f.level, Level::Danger);
            assert_eq!(fact(f, "materialized"), Some(&serde_json::json!(true)));

            // Hashes, names, ! values.
            for c in ["pass_ssha", "pass_spring", "password_token", "password_expired", "password_change_token"] {
                assert!(col(&run, "plaintext_password", "n113r_pw", c).is_none(), "{c} isn't a plaintext password column");
            }
            for c in ["pw", "user_pw", "pw_bang"] {
                assert!(col(&run, "plaintext_password", "n113r_pw", c).is_some(), "{c}: plaintext");
            }
            for c in ["mobile_order_no", "cell_tower_id"] {
                assert!(col(&run, "personal_data", "n113r_pw", c).is_none(), "{c} isn't a phone column");
            }
            // Each sample check counts its own columns; nothing was cut.
            for c in ["plaintext_password", "personal_data"] {
                let r = result(&run, c);
                assert!(!r.notes.contains(&"capped".to_owned()), "{c}: {r:?}");
                // A database of its own: no other test's table is locked or dropped
                // under it, so every column was looked at.
                assert!(r.unseen.is_empty() && !r.notes.contains(&"partial".to_owned()), "{c}: {r:?}");
                assert_eq!(r.checked.unwrap_or(0) + r.unseen.len() as u64, r.total.unwrap_or(0), "{c}: {r:?}");
            }
            let text = serde_json::to_string(&run).unwrap();
            assert!(!text.contains("n113r-plain-secret") && !text.contains("n113r-pw1") && !text.contains("n113r-Bang"), "no sampled value in the run");

            // Accounts.
            for (user, pw, expect) in [("n113r_pgish", "n113r-pgish-pw", Some("bypassrls")), ("n113r_creator", "n113r-creator-pw", Some("createrole")), ("n113r_plain", "n113r-plain-pw", None)] {
                let (mut c, _) = pg_cfg(&url);
                c.user = Some(user.into());
                c.name = format!("n113r {user}");
                let id = add(&env, c, Some(pw.into())).await;
                let run = check(&env, &id, None).await;
                let f = findings(&run, "superuser_account");
                match expect {
                    Some(k) => {
                        assert_eq!(f.len(), 1, "{user}: {}", summary(&run));
                        assert_eq!(fact(f[0], k), Some(&serde_json::json!(true)), "{user}");
                        assert_eq!(fact(f[0], "superuser"), Some(&serde_json::json!(false)), "{user}");
                        assert_eq!(fact(f[0], "supabase"), Some(&serde_json::json!(true)), "{user}");
                    }
                    None => assert_eq!(result(&run, "superuser_account").status, Status::Ok, "{user}"),
                }
            }
        },
        async {
            let _ = admin.batch_execute(R_CLEANUP).await;
            drop_db(&server_url, "n113r_rvdb").await;
        },
    )
    .await;
}

/// A foreign table is like a table without RLS (RLS doesn't apply to it).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pg_foreign_table() {
    let Some(server_url) = var("TEST_SUPA_PG_URL") else {
        return skipped("pg_foreign_table", "TEST_SUPA_PG_URL not set");
    };
    let url = own_db(&server_url, "n113r_ftdb").await;
    let admin = pg_admin(&url).await;
    let had = pg_rows(&admin, "SELECT count(*) FROM pg_extension WHERE extname = 'postgres_fdw'").await[0][0] == "1";
    let cleanup = if had {
        "DROP SERVER IF EXISTS n113r_srv CASCADE;"
    } else {
        "DROP SERVER IF EXISTS n113r_srv CASCADE; DROP EXTENSION IF EXISTS postgres_fdw;"
    };
    let _ = admin.batch_execute("DROP SERVER IF EXISTS n113r_srv CASCADE;").await;
    let env = env();
    with_cleanup(
        async {
            admin
                .batch_execute(
                    "CREATE EXTENSION IF NOT EXISTS postgres_fdw;
                     CREATE SERVER n113r_srv FOREIGN DATA WRAPPER postgres_fdw OPTIONS (host 'localhost', dbname 'dbclient');
                     CREATE FOREIGN TABLE public.n113r_ft (id int, v text) SERVER n113r_srv OPTIONS (table_name 'n113r_nowhere');
                     GRANT SELECT ON public.n113r_ft TO anon;",
                )
                .await
                .unwrap();
            let (cfg, pw) = pg_cfg(&url);
            let id = add(&env, cfg, pw).await;
            let run = check(&env, &id, None).await;
            let f = on(&run, "rls_disabled", "n113r_ft").expect("foreign table anon can read");
            assert_eq!(f.level, Level::Danger);
            assert_eq!(fact(f, "foreign"), Some(&serde_json::json!(true)));
            assert!(fix::plan(DbKind::Postgres, f, run.version_num.unwrap_or(0), false).is_none(), "ENABLE RLS doesn't work on a foreign table");
        },
        async {
            let _ = admin.batch_execute(cleanup).await;
            drop_db(&server_url, "n113r_ftdb").await;
        },
    )
    .await;
}

/// `pgrst.db_schemas` set for another database isn't this database's setting.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pg_pgrst_other_database() {
    let Some(server_url) = var("TEST_SUPA_PG_URL") else {
        return skipped("pg_pgrst_other_database", "TEST_SUPA_PG_URL not set");
    };
    let url = own_db(&server_url, "n113r_pgdb").await;
    let admin = pg_admin(&url).await;
    let cleanup = "DROP DATABASE IF EXISTS n113r_other";
    let _ = admin.batch_execute(cleanup).await;
    let env = env();
    with_cleanup(
        async {
            // A database of its own: the setting applies only there and goes with it.
            admin.batch_execute("CREATE DATABASE n113r_other").await.unwrap();
            admin.batch_execute("ALTER ROLE authenticator IN DATABASE n113r_other SET pgrst.db_schemas = 'n113r_elsewhere'").await.unwrap();
            admin.batch_execute("CREATE TABLE public.n113r_pgrst (id int PRIMARY KEY); GRANT SELECT ON public.n113r_pgrst TO anon;").await.unwrap();
            let (cfg, pw) = pg_cfg(&url);
            let id = add(&env, cfg, pw).await;
            let run = check(&env, &id, None).await;
            // Read as this database's: public is still exposed, so the table is reported.
            assert!(on(&run, "rls_disabled", "n113r_pgrst").is_some(), "{}", summary(&run));
        },
        async {
            let _ = admin.batch_execute("DROP TABLE IF EXISTS public.n113r_pgrst").await;
            let _ = admin.batch_execute(cleanup).await;
            drop_db(&server_url, "n113r_pgdb").await;
        },
    )
    .await;
}

/// Every step runs in a read-only transaction — a write through the same path is refused.
/// The run leaves the write and ANALYZE statistics as they were, and no step runs ANALYZE.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pg_read_only_and_statistics() {
    let Some(server_url) = var("TEST_SUPA_PG_URL") else {
        return skipped("pg_read_only_and_statistics", "TEST_SUPA_PG_URL not set");
    };
    let url = own_db(&server_url, "n113r_rodb").await;
    let admin = pg_admin(&url).await;
    let cleanup = "DROP FUNCTION IF EXISTS public.n113r_writer(); DROP TABLE IF EXISTS public.n113r_ro, public.n113r_stats; DROP SEQUENCE IF EXISTS public.n113r_seq;";
    let _ = admin.batch_execute(cleanup).await;
    let env = env();
    with_cleanup(
        async {
            admin
                .batch_execute(
                    "CREATE SEQUENCE public.n113r_seq;
                     CREATE FUNCTION public.n113r_writer() RETURNS int LANGUAGE plpgsql AS $f$ BEGIN CREATE TABLE public.n113r_ro (id int); RETURN 1; END $f$;
                     CREATE TABLE public.n113r_stats (id int PRIMARY KEY, user_id uuid, phone text, password text) WITH (autovacuum_enabled = false);
                     REVOKE ALL ON public.n113r_stats FROM anon, authenticated;
                     INSERT INTO public.n113r_stats SELECT g, NULL, '1380013' || lpad(g::text, 4, '0'), 'n113r-plain' || g FROM generate_series(1, 300) g;",
                )
                .await
                .unwrap();
            let (cfg, pw) = pg_cfg(&url);
            let id = add(&env, cfg, pw).await;
            // The read-only transaction refuses writes: a table, a row, a sequence step.
            let rows = db_client_lib::health::probe_read_only(&env.state, &id, "SELECT 1").await.expect("a read works");
            assert_eq!(rows.len(), 1);
            for w in ["CREATE TABLE public.n113r_ro (id int)", "INSERT INTO public.n113r_stats VALUES (9999, NULL, NULL, NULL)", "SELECT nextval('public.n113r_seq')", "SELECT public.n113r_writer()"] {
                let e = db_client_lib::health::probe_read_only(&env.state, &id, w).await.expect_err(w);
                assert!(e.message.contains("read-only"), "{w}: {}", e.message);
            }
            assert!(pg_rows(&admin, "SELECT to_regclass('public.n113r_ro') IS NULL").await[0][0] == "t");

            let stats = "SELECT n_tup_ins, n_tup_upd, n_tup_del, analyze_count, autoanalyze_count, coalesce(last_analyze::text, ''), coalesce(last_autoanalyze::text, ''), vacuum_count FROM pg_stat_user_tables WHERE relname = 'n113r_stats'";
            tokio::time::sleep(Duration::from_millis(1200)).await;
            let _ = admin.simple_query("SELECT pg_stat_clear_snapshot()").await;
            let before = pg_rows(&admin, stats).await;
            // The sampling step says which table it is on.
            let parts = std::sync::Mutex::new(Vec::<(String, [usize; 2])>::new());
            let run = run_in(&env.state, None, &id, None, &AtomicBool::new(false), &|p| {
                if let Some(x) = p.part {
                    parts.lock().unwrap().push((format!("{:?}", p.step), x));
                }
            })
            .await
            .unwrap();
            let parts = parts.into_inner().unwrap();
            assert!(!parts.is_empty() && parts.iter().all(|(step, [done, of])| step == "Sample" && *done >= 1 && done <= of), "{parts:?}");
            assert!(parts.windows(2).all(|w| w[0].1[0] < w[1].1[0]), "counts up: {parts:?}");
            assert!(col(&run, "plaintext_password", "n113r_stats", "password").is_some(), "the table was sampled: {}", summary(&run));
            tokio::time::sleep(Duration::from_millis(1200)).await;
            let _ = admin.simple_query("SELECT pg_stat_clear_snapshot()").await;
            let after = pg_rows(&admin, stats).await;
            assert_eq!(before, after, "writes, ANALYZE and VACUUM counters unchanged");
        },
        async {
            let _ = admin.batch_execute(cleanup).await;
            drop_db(&server_url, "n113r_rodb").await;
        },
    )
    .await;
}

/// No statement of the health check runs ANALYZE (comments may name it).
#[test]
fn no_analyze_in_the_health_check() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files: Vec<PathBuf> = std::fs::read_dir(root.join("health")).unwrap().filter_map(|e| e.ok()).map(|e| e.path()).collect();
    files.push(root.join("commands/health.rs"));
    for p in files {
        let text = std::fs::read_to_string(&p).unwrap();
        for (i, line) in text.lines().enumerate() {
            let code = line.split("//").next().unwrap_or("");
            assert!(!code.to_ascii_uppercase().contains("ANALYZE"), "{}:{}: {line}", p.display(), i + 1);
        }
    }
}

/// A table locked during the run is listed as unseen, so its finding can't count as fixed;
/// the other table is still looked at.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pg_locked_table_is_unseen() {
    let Some(server_url) = var("TEST_SUPA_PG_URL") else {
        return skipped("pg_locked_table_is_unseen", "TEST_SUPA_PG_URL not set");
    };
    let url = own_db(&server_url, "n113r_lkdb").await;
    let admin = pg_admin(&url).await;
    let cleanup = "DROP TABLE IF EXISTS public.n113r_lk, public.n113r_lk2 CASCADE;";
    let _ = admin.batch_execute(cleanup).await;
    let env = env();
    with_cleanup(
        async {
            admin
                .batch_execute(
                    "CREATE TABLE public.n113r_lk (id int PRIMARY KEY, password text);
                     CREATE TABLE public.n113r_lk2 (id int PRIMARY KEY, password text);
                     REVOKE ALL ON public.n113r_lk, public.n113r_lk2 FROM anon, authenticated;
                     INSERT INTO public.n113r_lk VALUES (1, 'n113r-plain1');
                     INSERT INTO public.n113r_lk2 VALUES (1, 'n113r-plain2');",
                )
                .await
                .unwrap();
            let (cfg, pw) = pg_cfg(&url);
            let id = add(&env, cfg, pw).await;
            let run1 = check(&env, &id, None).await;
            assert!(col(&run1, "plaintext_password", "n113r_lk", "password").is_some());
            // Its own connection inside the body: if anything fails, dropping it ends the lock.
            let locker = pg_admin(&url).await;
            locker.batch_execute("BEGIN; LOCK TABLE public.n113r_lk IN ACCESS EXCLUSIVE MODE;").await.unwrap();
            let run2 = check(&env, &id, None).await;
            locker.batch_execute("ROLLBACK").await.unwrap();
            let r = result(&run2, "plaintext_password");
            assert!(col(&run2, "plaintext_password", "n113r_lk2", "password").is_some(), "the other table was looked at: {r:?}");
            assert!(col(&run2, "plaintext_password", "n113r_lk", "password").is_none());
            assert!(r.notes.contains(&"partial".to_owned()), "{r:?}");
            assert!(
                r.unseen.iter().any(|t| t.table.as_deref() == Some("n113r_lk") && t.column.as_deref().is_none_or(|c| c == "password")),
                "the locked table is listed as unseen: {:?}",
                r.unseen
            );
            // Stored and read back: the list survives in the file (what the page compares with).
            let store = db_client_lib::health::model::HealthStore::new(&env.dir);
            store.update(&id, |f| f.record(run1.clone())).unwrap();
            store.update(&id, |f| f.record(run2.clone())).unwrap();
            let file = std::fs::read_to_string(env.dir.join(format!("health/{id}.json"))).unwrap();
            assert!(file.contains("\"unseen\""), "unseen saved");
        },
        async {
            let _ = admin.batch_execute(cleanup).await;
            drop_db(&server_url, "n113r_lkdb").await;
        },
    )
    .await;
}

/// More tables than the 5000 the RLS step reads: the real total is said, and "capped".
/// In a database of its own: its 5100 tables sort before the other tests' tables
/// and pushed them past the 200 findings listed when the tests ran at the same time.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pg_limit_is_said() {
    let Some(url) = var("TEST_SUPA_PG_URL") else {
        return skipped("pg_limit_is_said", "TEST_SUPA_PG_URL not set");
    };
    let admin = pg_admin(&url).await;
    let cleanup = "DROP DATABASE IF EXISTS n113r_limitdb WITH (FORCE)";
    let _ = admin.batch_execute(cleanup).await;
    let env = env();
    with_cleanup(
        async {
            admin.batch_execute("CREATE DATABASE n113r_limitdb").await.unwrap();
            let mut other: tokio_postgres::Config = url.parse().unwrap();
            other.dbname("n113r_limitdb");
            let (db, conn) = other.connect(tokio_postgres::NoTls).await.unwrap();
            let conn = tokio::spawn(conn);
            db.batch_execute("DO $$ DECLARE j int; BEGIN FOR j IN 0..5099 LOOP EXECUTE format('CREATE TABLE public.n113r_many_%s (id int PRIMARY KEY)', lpad(j::text, 5, '0')); IF j % 500 = 499 THEN COMMIT; END IF; END LOOP; END $$")
                .await
                .unwrap();
            drop(db);
            let _ = conn.await;
            let (mut cfg, pw) = pg_cfg(&url);
            cfg.database = Some("n113r_limitdb".into());
            let id = add(&env, cfg, pw).await;
            let run = check(&env, &id, None).await;
            for c in ["rls_disabled", "rls_no_policy"] {
                let r = result(&run, c);
                assert_eq!(r.checked, Some(5000), "{c}: {r:?}");
                assert!(r.total.unwrap_or(0) >= 5100, "{c}: the real total: {r:?}");
                assert!(r.notes.contains(&"capped".to_owned()), "{c}: {r:?}");
            }
        },
        async {
            let _ = admin.batch_execute(cleanup).await;
        },
    )
    .await;
}

/// Whether the connection is encrypted is what our own handshake did, not the pooler's leg.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn tls_seen_from_the_client() {
    use db_client_lib::connect::{self, Credentials};
    use db_client_lib::ssh::tunnel::TunnelManager;
    let creds = |pw: Option<String>| Credentials { password: pw, ..Default::default() };
    let tunnels = TunnelManager::new(Arc::new(SshEnv::new(KnownHosts { read_only: vec![], app_file: std::env::temp_dir().join("n113r-unused-known-hosts") })));
    let negotiated = |c: &db_client_lib::drivers::AnyConnection| c.relational().unwrap().tls_negotiated();
    let mut ran = false;
    if let Some(url) = var("TEST_PGBOUNCER_URL") {
        ran = true;
        let (mut cfg, pw) = pg_cfg(&url);
        cfg.transaction_pool = Some(true);
        let conn = connect::open(&cfg, None, &creds(pw), &tunnels).await.unwrap();
        assert_eq!(negotiated(&conn), Some(false), "plain connection to PgBouncer");
        let _ = conn.base().close().await;
    }
    if var("TEST_TLS").is_some_and(|v| v != "0") {
        if let Some(url) = var("TEST_PG_URL") {
            ran = true;
            let (mut cfg, pw) = pg_cfg(&url);
            cfg.ssl_mode = Some(SslMode::Require);
            let conn = connect::open(&cfg, None, &creds(pw.clone()), &tunnels).await.unwrap();
            assert_eq!(negotiated(&conn), Some(true), "sslmode=require");
            let _ = conn.base().close().await;
            cfg.ssl_mode = Some(SslMode::Disable);
            let conn = connect::open(&cfg, None, &creds(pw), &tunnels).await.unwrap();
            assert_eq!(negotiated(&conn), Some(false), "sslmode=disable");
            let _ = conn.base().close().await;
        }
    }
    if !ran {
        skipped("tls_seen_from_the_client", "TEST_PGBOUNCER_URL / TEST_TLS with TEST_PG_URL not set");
    }
}

// ==== MySQL =====================================================================================

/// MySQL doesn't show `START TRANSACTION READ ONLY` in `@@transaction_read_only` (it stays
/// 0), so the guard is checked the other way: a write through the health check's path is refused.
/// Admin rights without ALL / SUPER. On MySQL too, a locked table is unseen.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mysql_read_only_admin_rights_and_locks() {
    use mysql_async::prelude::Queryable;
    let Some((root_cfg, _root_pw, root_url)) = mysql_from("TEST_MYSQL_ROOT_URL") else {
        return skipped("mysql_read_only_admin_rights_and_locks", "TEST_MYSQL_ROOT_URL not set");
    };
    let mut admin = mysql_async::Conn::from_url(root_url.as_str()).await.unwrap();
    let cleanup = "DROP FUNCTION IF EXISTS dbclient.n113r_writer; DROP TABLE IF EXISTS dbclient.n113r_lockpw, dbclient.n113r_lockpw2, dbclient.n113r_ro, dbclient.n113r_ms; DROP USER IF EXISTS 'n113r_nosuper'@'%', 'n113r_app'@'%'";
    let _ = admin.query_drop(cleanup).await;
    let env = env();
    with_cleanup(
        async {
            admin
                .query_drop(
                    "CREATE TABLE dbclient.n113r_lockpw (id INT PRIMARY KEY, password VARCHAR(80));
                     INSERT INTO dbclient.n113r_lockpw VALUES (1, 'n113r-plain');
                     CREATE TABLE dbclient.n113r_lockpw2 (id INT PRIMARY KEY, password VARCHAR(80));
                     INSERT INTO dbclient.n113r_lockpw2 VALUES (1, 'n113r-plain2');
                     CREATE USER 'n113r_nosuper'@'%' IDENTIFIED BY 'n113r-ns-pw';
                     GRANT SELECT, INSERT, UPDATE, DELETE, CREATE, DROP, ALTER, CREATE USER, RELOAD, PROCESS ON *.* TO 'n113r_nosuper'@'%' WITH GRANT OPTION;
                     CREATE USER 'n113r_app'@'%' IDENTIFIED BY 'n113r-app-pw';
                     GRANT SELECT, INSERT, UPDATE, DELETE ON dbclient.* TO 'n113r_app'@'%';",
                )
                .await
                .unwrap();
            let root_id = add(&env, root_cfg.clone(), _root_pw.clone()).await;
            let rows = db_client_lib::health::probe_read_only(&env.state, &root_id, "SELECT 1").await.expect("a read works");
            assert_eq!(rows.len(), 1);
            for w in ["CREATE TABLE dbclient.n113r_ro (id INT)", "INSERT INTO dbclient.n113r_lockpw VALUES (2, 'x')", "UPDATE dbclient.n113r_lockpw SET password = 'y'"] {
                let e = db_client_lib::health::probe_read_only(&env.state, &root_id, w).await.expect_err(w);
                assert!(e.message.to_ascii_lowercase().contains("read only") || e.message.to_ascii_lowercase().contains("read-only"), "{w}: {}", e.message);
            }
            // A write hidden in a SELECT (a function that inserts): only the READ ONLY transaction stops it.
            admin
                .query_drop("CREATE FUNCTION dbclient.n113r_writer() RETURNS INT MODIFIES SQL DATA DETERMINISTIC BEGIN INSERT INTO dbclient.n113r_lockpw VALUES (99, 'w'); RETURN 1; END")
                .await
                .unwrap();
            let e = db_client_lib::health::probe_read_only(&env.state, &root_id, "SELECT dbclient.n113r_writer()").await.expect_err("a write inside a function");
            assert!(e.message.to_ascii_uppercase().contains("READ ONLY"), "{}", e.message);
            let n: Vec<i32> = admin.query("SELECT count(*) FROM dbclient.n113r_lockpw").await.unwrap();
            assert_eq!(n, [1]);
            // A second statement after the read is refused, in its common spellings.
            for w in [
                "SELECT 1; CREATE TABLE dbclient.n113r_ms (id INT)",
                "SELECT 1;CREATE TABLE dbclient.n113r_ms (id INT)",
                "select 1 ;\n create table dbclient.n113r_ms (id int)",
                "SELECT 1 -- note\n; CREATE TABLE dbclient.n113r_ms (id INT)",
                "SHOW TABLES; DROP TABLE dbclient.n113r_lockpw2",
                "WITH x AS (SELECT 1) SELECT * FROM x; DROP TABLE dbclient.n113r_lockpw2",
            ] {
                let e = db_client_lib::health::probe_read_only(&env.state, &root_id, w).await.expect_err(w);
                assert!(e.message.contains("one statement"), "{w}: {}", e.message);
            }
            let made: Vec<String> = admin.query("SHOW TABLES FROM dbclient LIKE 'n113r_ms'").await.unwrap();
            assert!(made.is_empty(), "no table made");
            let kept: Vec<String> = admin.query("SHOW TABLES FROM dbclient LIKE 'n113r_lockpw2'").await.unwrap();
            assert_eq!(kept.len(), 1, "nothing dropped");
            // One statement, with a `;` inside a string or at the end, is fine.
            for ok in ["SELECT ';' AS x", "SELECT 1;", "SELECT 'a; DROP TABLE t' AS x"] {
                db_client_lib::health::probe_read_only(&env.state, &root_id, ok).await.unwrap_or_else(|e| panic!("{ok}: {e}"));
            }

            for (user, pw, admin_like) in [("n113r_nosuper", "n113r-ns-pw", true), ("n113r_app", "n113r-app-pw", false)] {
                let mut c = root_cfg.clone();
                c.user = Some(user.into());
                c.name = format!("n113r {user}");
                let id = add(&env, c, Some(pw.into())).await;
                let run = check(&env, &id, None).await;
                let f = findings(&run, "superuser_account");
                if admin_like {
                    assert_eq!(f.len(), 1, "{user} can create users and grant: {}", summary(&run));
                    let p = strs(fact(f[0], "privileges"));
                    assert!(p.iter().any(|x| x.contains("CREATE USER")) && p.iter().any(|x| x.contains("GRANT OPTION")), "{p:?}");
                } else {
                    assert!(f.is_empty(), "{user}: {}", summary(&run));
                }
            }

            // A table locked during the run.
            let mut c = root_cfg.clone();
            c.user = Some("n113r_app".into());
            c.name = "n113r app 2".into();
            let id = add(&env, c, Some("n113r-app-pw".into())).await;
            // Its own connection inside the body: if an assertion fails, dropping it ends the lock.
            let mut locker = mysql_async::Conn::from_url(root_url.as_str()).await.unwrap();
            locker.query_drop("LOCK TABLES dbclient.n113r_lockpw WRITE").await.unwrap();
            let run = check(&env, &id, None).await;
            locker.query_drop("UNLOCK TABLES").await.unwrap();
            let r = result(&run, "plaintext_password");
            assert!(col(&run, "plaintext_password", "n113r_lockpw2", "password").is_some(), "{r:?}");
            assert!(r.unseen.iter().any(|t| t.table.as_deref() == Some("n113r_lockpw")), "locked table unseen: {r:?}");
        },
        async {
            let mut a2 = mysql_async::Conn::from_url(root_url.as_str()).await.unwrap();
            let _ = a2.query_drop(cleanup).await;
        },
    )
    .await;
}

// ==== MongoDB ===================================================================================

/// A user that can list collections but read none: the samples are "not checked", not OK.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mongo_list_only() {
    use mongodb::bson::{doc, Document};
    let Some(url) = var("TEST_MONGO_URL") else {
        return skipped("mongo_list_only", "TEST_MONGO_URL not set");
    };
    let client = mongodb::Client::with_uri_str(&url).await.unwrap();
    let db = client.database("n113r_health");
    let admin = client.database("admin");
    let _ = admin.run_command(doc! {"dropUser": "n113r_lc"}).await;
    let _ = admin.run_command(doc! {"dropRole": "n113r_listonly"}).await;
    let env = env();
    with_cleanup(
        async {
            db.collection::<Document>("users").insert_many((0..5).map(|i| doc! {"i": i, "password": format!("n113r-plain-{i}"), "phone": "13800138000"})).await.unwrap();
            admin
                .run_command(doc! {"createRole": "n113r_listonly", "privileges": [{"resource": {"db": "n113r_health", "collection": ""}, "actions": ["listCollections"]}], "roles": []})
                .await
                .unwrap();
            admin.run_command(doc! {"createUser": "n113r_lc", "pwd": "n113r-lc-pw", "roles": [{"role": "n113r_listonly", "db": "admin"}]}).await.unwrap();
            let host = url.split('@').nth(1).unwrap().split('/').next().unwrap();
            let mut cfg = config(DbKind::Mongodb);
            cfg.uri = Some(format!("mongodb://n113r_lc@{host}/?authSource=admin"));
            cfg.database = Some("n113r_health".into());
            let id = add(&env, cfg, Some("n113r-lc-pw".into())).await;
            let run = check(&env, &id, None).await;
            for c in ["plaintext_password", "personal_data"] {
                let r = result(&run, c);
                assert_eq!(r.status, Status::NotChecked, "{c}: {r:?}");
                assert_eq!(r.reason, Some(Reason::NoPermission), "{c}: {r:?}");
            }
        },
        async {
            let _ = admin.run_command(doc! {"dropUser": "n113r_lc"}).await;
            let _ = admin.run_command(doc! {"dropRole": "n113r_listonly"}).await;
            let _ = db.drop().await;
        },
    )
    .await;
}

// ==== Redis =====================================================================================

/// Signed in as another ACL user while `default` has no password: reported. NOPERM
/// on ACL WHOAMI isn't "Redis without ACL"; "+@all -flushall" is everything but one command.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn redis_acl_users() {
    let Some(url) = var("TEST_REDIS_URL") else {
        return skipped("redis_acl_users", "TEST_REDIS_URL not set");
    };
    let env = env();
    let client = redis::Client::open(url.as_str()).unwrap();
    let mut admin = client.get_multiplexed_async_connection().await.unwrap();
    let default_nopass: String = {
        let v: Vec<redis::Value> = redis::cmd("ACL").arg("GETUSER").arg("default").query_async(&mut admin).await.unwrap();
        format!("{v:?}")
    };
    if !default_nopass.contains("nopass") {
        return skipped("redis_acl_users", "the default user of TEST_REDIS_URL has a password");
    }
    let _: redis::Value = redis::cmd("ACL").arg("DELUSER").arg("n113r_app").arg("n113r_ro").query_async(&mut admin).await.unwrap();
    with_cleanup(
        async {
            let _: () = redis::cmd("ACL").arg("SETUSER").arg("n113r_app").arg("on").arg(">n113r-app-pw").arg("~*").arg("+@all").arg("-flushall").query_async(&mut admin).await.unwrap();
            let _: () = redis::cmd("ACL").arg("SETUSER").arg("n113r_ro").arg("on").arg(">n113r-ro-pw").arg("~n113r:*").arg("+get").arg("+info").arg("+ping").query_async(&mut admin).await.unwrap();
            for (user, pw) in [("n113r_app", "n113r-app-pw"), ("n113r_ro", "n113r-ro-pw")] {
                let (mut cfg, _) = redis_cfg(&url);
                cfg.user = Some(user.into());
                cfg.name = format!("n113r {user}");
                let id = add(&env, cfg, Some(pw.into())).await;
                let run = check(&env, &id, None).await;
                let su = findings(&run, "superuser_account");
                assert!(su.iter().all(|f| fact(f, "noAcl").is_none()), "{user}: never 'no ACL' on Redis 6+: {}", summary(&run));
                if user == "n113r_app" {
                    let f = on(&run, "no_password", "requirepass").or_else(|| findings(&run, "no_password").into_iter().next()).expect("default has no password");
                    assert_eq!(fact(f, "user"), Some(&serde_json::json!("default")));
                    assert_eq!(su.len(), 1, "+@all -flushall can do almost everything: {}", summary(&run));
                } else {
                    // Can't read ACL at all: "not checked", never OK and never "no ACL".
                    assert!(su.is_empty(), "{}", summary(&run));
                    assert_ne!(result(&run, "superuser_account").status, Status::Ok);
                }
            }
        },
        async {
            let mut a2 = client.get_multiplexed_async_connection().await.unwrap();
            let _: Result<redis::Value, _> = redis::cmd("ACL").arg("DELUSER").arg("n113r_app").arg("n113r_ro").query_async(&mut a2).await;
        },
    )
    .await;
}

// ==== SQLite and project folder =================================================================

/// More tables than the 3000 read: the total is said and the result is "capped".
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sqlite_many_tables() {
    let env = env();
    let dir = scratch("review-sqlite");
    let path = dir.join("many.sqlite");
    {
        let c = rusqlite::Connection::open(&path).unwrap();
        let mut sql = String::from("BEGIN;");
        for i in 0..3100 {
            sql.push_str(&format!("CREATE TABLE t{i:05} (a int);"));
        }
        sql.push_str("COMMIT;");
        c.execute_batch(&sql).unwrap();
    }
    let mut cfg = config(DbKind::Sqlite);
    cfg.file_path = Some(path.to_string_lossy().into_owned());
    let id = add(&env, cfg, None).await;
    let run = check(&env, &id, None).await;
    let r = result(&run, "no_primary_key");
    assert_eq!(r.total, Some(3100), "{r:?}");
    assert!(r.checked.unwrap_or(0) < 3100 && r.notes.contains(&"capped".to_owned()), "{r:?}");
}

fn jwt(role: &str) -> String {
    use data_encoding::BASE64URL_NOPAD as B;
    let h = B.encode(br#"{"alg":"HS256","typ":"JWT"}"#);
    let p = B.encode(format!(r#"{{"iss":"supabase","ref":"n113rref","role":"{role}","iat":1700000000,"exp":2000000000}}"#).as_bytes());
    format!("{h}.{p}.n113rfakesignatureAAAAAAAAAAAAAAAAAAAAAAAAAAAAA")
}

/// Keys that end up in the browser (`.env` lines a bundler hands over, next.config `env`, vite
/// `define`), a JWT followed by a period, deep folders: through the scanner as the run uses it.
#[test]
fn project_scan_as_the_run_uses_it() {
    use db_client_lib::health::classify::Side;
    use db_client_lib::health::project::{scan, Limits};
    let root = scratch("review-proj");
    let key = jwt("service_role");
    let w = |rel: &str, body: &str| {
        let p = root.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, body).unwrap();
    };
    w("package.json", "{}");
    w("next.config.js", &format!("module.exports = {{\n  env: {{\n    SUPABASE_KEY: '{key}',\n  }},\n}}\n"));
    w("vite.config.ts", &format!("export default {{\n  define: {{\n    __KEY__: JSON.stringify('{key}'),\n  }},\n}}\n"));
    w("app/page.tsx", &format!("'use client'\n// key: {key}.\nexport default function P() {{ return null }}\n"));
    w("src/a/b/c/d/e/f/g/h/i/deep.tsx", &format!("'use client'\nconst k = '{key}'\n"));
    w("src/a/b/c/d/e/f/g/h/i/j/k/l/m/n/too_deep.tsx", &format!("'use client'\nconst k = '{key}'\n"));
    let stripe = ["sk", "live", "n113rstripesecret"].join("_");
    w(".env.local", &format!("STRIPE_SECRET_KEY={stripe}\nOPENAI_API_KEY=sk-n113ropenai\nSUPABASE_SERVICE_ROLE_KEY={key}\nNEXT_PUBLIC_SUPABASE_SERVICE_KEY={key}\n"));
    let (hits, stats) = scan(&root, Some("n113rref"), &AtomicBool::new(false), &Limits::default());
    let side = |file: &str| hits.iter().find(|h| h.file == file).map(|h| h.side);
    assert_eq!(side("next.config.js"), Some(Side::Frontend), "env in next.config.js goes into the bundle: {hits:?}");
    assert_eq!(side("vite.config.ts"), Some(Side::Frontend), "define in vite.config: {hits:?}");
    assert!(hits.iter().any(|h| h.file == "app/page.tsx" && h.line == 2), "JWT followed by a period");
    assert!(hits.iter().any(|h| h.file.ends_with("deep.tsx") && !h.file.ends_with("too_deep.tsx")), "10 levels down is read");
    assert!(stats.too_deep > 0 && stats.capped, "deeper than the limit is said: {stats:?}");
    // Only the public-prefixed .env line is a finding; other lines are never kept.
    let env_hits: Vec<_> = hits.iter().filter(|h| h.file == ".env.local").collect();
    assert_eq!(env_hits.len(), 1, "{env_hits:?}");
    assert_eq!(env_hits[0].line, 4);
    let dbg = format!("{hits:?} {stats:?}");
    assert!(!dbg.contains("n113rfakesignature") && !dbg.contains("n113rstripesecret") && !dbg.contains("n113ropenai"), "no value kept");
}

// ==== Fixes =====================================================================================

/// A fix on a production connection runs the way the fix tab runs it — auto-commit, with the
/// 1.12.0 backup before it — and leaves no transaction and no lock behind. (The same statements
/// in manual-commit mode would keep an ACCESS EXCLUSIVE lock until someone commits.)
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn fix_leaves_no_lock() {
    use db_client_lib::backup::before::Choice;
    use db_client_lib::commands::query::execute_with;
    use db_client_lib::drivers::TxStatus;
    let Some(server_url) = var("TEST_SUPA_PG_URL") else {
        return skipped("fix_leaves_no_lock", "TEST_SUPA_PG_URL not set");
    };
    let url = own_db(&server_url, "n113r_fxdb").await;
    let admin = pg_admin(&url).await;
    let cleanup = "DROP TABLE IF EXISTS public.n113r_fix, public.n113r_fixpk";
    let _ = admin.batch_execute(cleanup).await;
    let env = env();
    with_cleanup(
        async {
            admin
                .batch_execute(
                    "CREATE TABLE public.n113r_fix (id int, user_id uuid, v text);
                     INSERT INTO public.n113r_fix SELECT g, NULL, 'x' FROM generate_series(1, 50) g;
                     CREATE TABLE public.n113r_fixpk (id int, v text);
                     REVOKE ALL ON public.n113r_fixpk FROM anon, authenticated;
                     INSERT INTO public.n113r_fixpk SELECT g, 'x' FROM generate_series(1, 50) g;",
                )
                .await
                .unwrap();
            let (mut cfg, pw) = pg_cfg(&url);
            cfg.environment = Environment::Prod;
            let id = add(&env, cfg, pw).await;
            let run = check(&env, &id, None).await;
            let locks = |table: &'static str| {
                let admin = &admin;
                async move {
                    pg_rows(admin, &format!("SELECT count(*) FROM pg_locks l JOIN pg_class c ON c.oid = l.relation WHERE c.relname = '{table}' AND l.pid <> pg_backend_pid()")).await[0][0].clone()
                }
            };
            for (check_name, table) in [("rls_disabled", "n113r_fix"), ("no_primary_key", "n113r_fixpk")] {
                let f = on(&run, check_name, table).unwrap_or_else(|| panic!("{check_name} on {table}: {}", summary(&run)));
                let plan = fix::plan(DbKind::Postgres, f, run.version_num.unwrap_or(0), false).expect("a fix");
                let sid = env.state.open_session(&id, None).await.unwrap();
                for st in &plan.statements {
                    // manual_commit = false: what the fix tab uses; Choice::Auto: the backup is taken.
                    let out = execute_with(&env.state, &sid, st.clone(), None, None, false, None, Choice::Auto).await.unwrap_or_else(|e| panic!("{st}: {e}"));
                    assert_eq!(out.tx.status, TxStatus::Idle, "{st}: no transaction left open");
                }
                assert_eq!(locks(table).await, "0", "{table}: no lock left behind");
            }
            assert!(pg_rows(&admin, "SELECT relrowsecurity FROM pg_class WHERE relname = 'n113r_fix'").await[0][0] == "t");
            // The backups before the changes were taken (and committed with them).
            assert!(env.state.backups.store.list(&id).map(|l| l.len()).unwrap_or(0) >= 2, "a backup per fix");
        },
        async {
            let _ = admin.batch_execute(cleanup).await;
            drop_db(&server_url, "n113r_fxdb").await;
        },
    )
    .await;
}

// ==== Owners, views, policies, fix scripts, limits, TLS =========================================
// Objects here are `n113r2_*`.

const R2_SETUP: &str = r#"
-- Owned by anon (or a role anon uses), RLS off / on.
CREATE TABLE public.n113r2_ownoff (id int primary key, v text);
ALTER TABLE public.n113r2_ownoff OWNER TO anon;
CREATE TABLE public.n113r2_ownon (id int primary key, v text);
ALTER TABLE public.n113r2_ownon ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.n113r2_ownon OWNER TO anon;
CREATE ROLE n113r2_owner NOLOGIN;
GRANT n113r2_owner TO anon WITH INHERIT TRUE;
CREATE TABLE public.n113r2_owngrp (id int primary key, v text);
ALTER TABLE public.n113r2_owngrp OWNER TO n113r2_owner;
-- A view hands over columns anon may not read on the table.
CREATE TABLE public.n113r2_partcol (id int primary key, secret text, note text);
REVOKE ALL ON public.n113r2_partcol FROM anon, authenticated;
GRANT SELECT (id, note) ON public.n113r2_partcol TO anon, authenticated;
CREATE VIEW public.n113r2_vpart AS SELECT id, secret FROM public.n113r2_partcol;
CREATE VIEW public.n113r2_vexpr AS SELECT id, upper(secret) AS s FROM public.n113r2_partcol;
CREATE VIEW public.n113r2_vinner AS SELECT id, secret FROM public.n113r2_partcol;
REVOKE ALL ON public.n113r2_vinner FROM anon, authenticated;
CREATE VIEW public.n113r2_vouter AS SELECT id, secret FROM public.n113r2_vinner;
CREATE VIEW public.n113r2_vok AS SELECT id, note FROM public.n113r2_partcol;
CREATE VIEW public.n113r2_vauth AS SELECT id, secret FROM public.n113r2_partcol;
REVOKE ALL ON public.n113r2_vauth FROM anon, authenticated;
GRANT SELECT ON public.n113r2_vpart, public.n113r2_vexpr, public.n113r2_vouter, public.n113r2_vok TO anon, authenticated;
GRANT SELECT ON public.n113r2_vauth TO authenticated;
-- Permissive policies only for other roles; restrictive only.
CREATE TABLE public.n113r2_svc (id int primary key);
ALTER TABLE public.n113r2_svc ENABLE ROW LEVEL SECURITY;
CREATE POLICY s ON public.n113r2_svc FOR ALL TO service_role USING (true);
CREATE TABLE public.n113r2_restr (id int primary key);
ALTER TABLE public.n113r2_restr ENABLE ROW LEVEL SECURITY;
CREATE POLICY r ON public.n113r2_restr AS RESTRICTIVE FOR SELECT TO anon USING (false);
GRANT SELECT ON public.n113r2_svc, public.n113r2_restr TO anon, authenticated;
-- The view reads tables whose own policy lets the role read every row.
CREATE TABLE public.n113r2_pub1 (id int primary key, title text);
ALTER TABLE public.n113r2_pub1 ENABLE ROW LEVEL SECURITY;
CREATE POLICY r ON public.n113r2_pub1 FOR SELECT TO anon, authenticated USING (true);
CREATE TABLE public.n113r2_pub2 (id int primary key, title text);
ALTER TABLE public.n113r2_pub2 ENABLE ROW LEVEL SECURITY;
CREATE POLICY r ON public.n113r2_pub2 USING ((1 = 1));
CREATE TABLE public.n113r2_pubrestr (id int primary key, title text);
ALTER TABLE public.n113r2_pubrestr ENABLE ROW LEVEL SECURITY;
CREATE POLICY r ON public.n113r2_pubrestr FOR SELECT TO anon, authenticated USING (true);
CREATE POLICY lim ON public.n113r2_pubrestr AS RESTRICTIVE FOR SELECT TO anon, authenticated USING (id > 10);
CREATE TABLE public.n113r2_own (id int primary key, user_id uuid);
ALTER TABLE public.n113r2_own ENABLE ROW LEVEL SECURITY;
CREATE POLICY r ON public.n113r2_own FOR SELECT TO anon, authenticated USING (user_id = auth.uid());
CREATE VIEW public.n113r2_vpub1 AS SELECT id, title FROM public.n113r2_pub1;
CREATE VIEW public.n113r2_vpub2 AS SELECT id, title FROM public.n113r2_pub2;
CREATE VIEW public.n113r2_vpubrestr AS SELECT id, title FROM public.n113r2_pubrestr;
CREATE VIEW public.n113r2_vown AS SELECT id FROM public.n113r2_own;
REVOKE ALL ON public.n113r2_pub1, public.n113r2_pub2, public.n113r2_pubrestr, public.n113r2_own FROM anon, authenticated;
GRANT SELECT ON public.n113r2_pub1, public.n113r2_pub2, public.n113r2_pubrestr, public.n113r2_own TO anon, authenticated;
GRANT SELECT ON public.n113r2_vpub1, public.n113r2_vpub2, public.n113r2_vpubrestr, public.n113r2_vown TO anon, authenticated;
-- Phone numbers written as plain digits (US, UK, Australia).
-- (own schema, sorted first: other tests' tables don't push it past the sampling limit)
CREATE SCHEMA n113r2_aph;
CREATE TABLE n113r2_aph.n113r2_phones (id int primary key, phone text, mobile_no text);
INSERT INTO n113r2_aph.n113r2_phones VALUES
  (1, '4155552671', '07911123456'), (2, '2125550199', '07700900123'), (3, '6505550100', '0412345678'),
  (4, '3125550147', '0298765432'), (5, '7185550123', '61412345678'), (6, '2065550188', '07400123456');
"#;

const R2_CLEANUP: &str = r#"
DROP VIEW IF EXISTS public.n113r2_vpart, public.n113r2_vexpr, public.n113r2_vouter, public.n113r2_vinner, public.n113r2_vok, public.n113r2_vauth,
  public.n113r2_vpub1, public.n113r2_vpub2, public.n113r2_vpubrestr, public.n113r2_vown;
DROP TABLE IF EXISTS public.n113r2_ownoff, public.n113r2_ownon, public.n113r2_owngrp, public.n113r2_partcol, public.n113r2_svc, public.n113r2_restr,
  public.n113r2_pub1, public.n113r2_pub2, public.n113r2_pubrestr, public.n113r2_own CASCADE;
DROP SCHEMA IF EXISTS n113r2_aph CASCADE;
DROP ROLE IF EXISTS n113r2_owner;
"#;

/// Tables owned by anon with RLS off (said as it is, one fix turns RLS on and forces it, the next
/// run doesn't report them), column-level bypass through views (direct, expression, nested,
/// signed-in only; only granted columns isn't one), policies for other roles only, plain-digit
/// phone numbers, tables a policy opens to anon anyway.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pg_owner_views_policies() {
    use db_client_lib::backup::before::Choice;
    use db_client_lib::commands::query::execute_with;
    let Some(server_url) = var("TEST_SUPA_PG_URL") else {
        return skipped("pg_owner_views_policies", "TEST_SUPA_PG_URL not set");
    };
    let url = own_db(&server_url, "n113r2_owdb").await;
    let admin = pg_admin(&url).await;
    let _ = admin.batch_execute(R2_CLEANUP).await;
    let env = env();
    with_cleanup(
        async {
            admin.batch_execute(R2_SETUP).await.unwrap();
            let (cfg, pw) = pg_cfg(&url);
            let id = add(&env, cfg, pw).await;
            let run = check(&env, &id, None).await;
            no_errors(&run);
            // Every item is checked and all failures are reported together (each item says
            // whether it holds, also when an earlier one doesn't).
            let mut errs: Vec<String> = Vec::new();
            macro_rules! want {
                ($cond:expr, $($msg:tt)*) => {
                    if !$cond {
                        errs.push(format!($($msg)*));
                    }
                };
            }
            let j = |v: &str| serde_json::json!(v);

            // The facts say whether RLS is on.
            let owned: Vec<Option<&Finding>> = ["n113r2_ownoff", "n113r2_owngrp", "n113r2_ownon"].iter().map(|t| on(&run, "rls_disabled", t)).collect();
            for (t, f, rls_on) in [("n113r2_ownoff", owned[0], false), ("n113r2_owngrp", owned[1], false), ("n113r2_ownon", owned[2], true)] {
                match f {
                    None => errs.push(format!("{t}: not reported")),
                    Some(f) => {
                        want!(fact(f, "ownerRole").is_some(), "{t}: no ownerRole");
                        want!(fact(f, "rlsOn") == Some(&serde_json::json!(rls_on)), "{t}: rlsOn {:?}, want {rls_on}", fact(f, "rlsOn"));
                    }
                }
            }

            // The columns a view hands over that anon can't read on the table.
            for v in ["n113r2_vpart", "n113r2_vexpr", "n113r2_vouter", "n113r2_vauth"] {
                match on(&run, "rls_bypass_view", v) {
                    None => errs.push(format!("{v}: not reported")),
                    Some(f) => {
                        want!(f.level == Level::Danger, "{v}: level {:?}", f.level);
                        want!(strs(fact(f, "noAccessColumns")) == ["public.n113r2_partcol.secret"], "{v}: noAccessColumns {:?}", fact(f, "noAccessColumns"));
                        want!(fact(f, "noAccessTables").is_none(), "{v}: anon reads some columns of the table");
                    }
                }
            }
            if let Some(f) = on(&run, "rls_bypass_view", "n113r2_vauth") {
                want!(strs(fact(f, "roles")) == ["authenticated"], "vauth: roles {:?}", fact(f, "roles"));
            }
            want!(on(&run, "rls_bypass_view", "n113r2_vok").is_none(), "vok reads only columns anon may read anyway");

            // Policies for other roles only.
            match on(&run, "rls_no_policy", "n113r2_svc") {
                None => errs.push("svc: not reported".into()),
                Some(f) => {
                    want!(fact(f, "restrictiveOnly").is_none(), "svc: says restrictive only");
                    want!(fact(f, "otherRolesOnly") == Some(&serde_json::json!(true)), "svc: no otherRolesOnly");
                }
            }
            match on(&run, "rls_no_policy", "n113r2_restr") {
                None => errs.push("restr: not reported".into()),
                Some(f) => {
                    want!(fact(f, "restrictiveOnly") == Some(&serde_json::json!(true)), "restr: no restrictiveOnly");
                    want!(fact(f, "otherRolesOnly").is_none(), "restr: otherRolesOnly");
                }
            }

            // A table its policy opens to anon anyway — a suggestion, no "bypass".
            for (v, table) in [("n113r2_vpub1", "public.n113r2_pub1"), ("n113r2_vpub2", "public.n113r2_pub2")] {
                match on(&run, "rls_bypass_view", v) {
                    None => errs.push(format!("{v}: not reported")),
                    Some(f) => {
                        want!(f.level == Level::Warn, "{v}: level {:?}", f.level);
                        want!(strs(fact(f, "openRlsTables")) == [table], "{v}: openRlsTables {:?}", fact(f, "openRlsTables"));
                        want!(fact(f, "rlsTables").is_none(), "{v}: rlsTables {:?}", fact(f, "rlsTables"));
                    }
                }
            }
            for (v, table) in [("n113r2_vpubrestr", "public.n113r2_pubrestr"), ("n113r2_vown", "public.n113r2_own")] {
                match on(&run, "rls_bypass_view", v) {
                    None => errs.push(format!("{v}: not reported")),
                    Some(f) => {
                        want!(f.level == Level::Danger, "{v}: a restrictive policy, or rows per user — the view does bypass");
                        want!(strs(fact(f, "rlsTables")) == [table], "{v}: rlsTables {:?}", fact(f, "rlsTables"));
                    }
                }
            }

            // Plain digits in phone columns.
            for c in ["phone", "mobile_no"] {
                match col(&run, "personal_data", "n113r2_phones", c) {
                    None => errs.push(format!("{c}: not reported")),
                    Some(f) => want!(fact(f, "kind") == Some(&j("phone")), "{c}: kind {:?}", fact(f, "kind")),
                }
            }

            // One fix turns RLS on and forces it; the next run doesn't report those tables.
            let sid = env.state.open_session(&id, None).await.unwrap();
            for f in owned.into_iter().flatten() {
                let plan = fix::plan(DbKind::Postgres, f, run.version_num.unwrap_or(0), false).expect("a fix");
                for st in &plan.statements {
                    if let Err(e) = execute_with(&env.state, &sid, st.clone(), None, None, false, None, Choice::Auto).await {
                        errs.push(format!("fix {st}: {e}"));
                    }
                }
            }
            let flags = pg_rows(&admin, "SELECT relname, relrowsecurity::text, relforcerowsecurity::text FROM pg_class WHERE relname IN ('n113r2_ownoff', 'n113r2_owngrp', 'n113r2_ownon') ORDER BY 1").await;
            want!(
                flags == vec![vec!["n113r2_owngrp", "true", "true"], vec!["n113r2_ownoff", "true", "true"], vec!["n113r2_ownon", "true", "true"]],
                "after one fix RLS isn't on and forced: {flags:?}"
            );
            let run2 = check(&env, &id, None).await;
            for t in ["n113r2_ownoff", "n113r2_owngrp", "n113r2_ownon"] {
                want!(on(&run2, "rls_disabled", t).is_none(), "{t}: still reported after the fix");
            }
            assert!(errs.is_empty(), "{} failed:\n{}\n{}", errs.len(), errs.join("\n"), summary(&run));
        },
        async {
            let _ = admin.batch_execute(R2_CLEANUP).await;
            drop_db(&server_url, "n113r2_owdb").await;
        },
    )
    .await;
}

/// A fix of more than one statement runs as `BEGIN; …; COMMIT;` (what the fix tab sends):
/// one failing undoes the others, and the backup before the change is still taken.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn fix_script_is_one_transaction() {
    use db_client_lib::backup::before::Choice;
    use db_client_lib::commands::query::execute_with;
    use db_client_lib::drivers::TxStatus;
    let Some(server_url) = var("TEST_SUPA_PG_URL") else {
        return skipped("fix_script_is_one_transaction", "TEST_SUPA_PG_URL not set");
    };
    let url = own_db(&server_url, "n113r2_txdb").await;
    let admin = pg_admin(&url).await;
    let cleanup = "DROP TABLE IF EXISTS public.n113r2_multi, public.n113r2_multifn_t; DROP FUNCTION IF EXISTS public.n113r2_multifn();";
    let _ = admin.batch_execute(cleanup).await;
    let env = env();
    with_cleanup(
        async {
            admin
                .batch_execute(
                    "CREATE TABLE public.n113r2_multi (id int primary key, user_id uuid, v text);
                     INSERT INTO public.n113r2_multi SELECT g, NULL, 'x' FROM generate_series(1, 20) g;
                     GRANT SELECT ON public.n113r2_multi TO anon, authenticated;",
                )
                .await
                .unwrap();
            let (cfg, pw) = pg_cfg(&url);
            let id = add(&env, cfg, pw).await;
            let run = check(&env, &id, None).await;
            let f = on(&run, "rls_disabled", "n113r2_multi").unwrap_or_else(|| panic!("{}", summary(&run)));
            let plan = fix::plan(DbKind::Postgres, f, run.version_num.unwrap_or(0), false).expect("a fix");
            let policy = plan.optional.clone().filter(|_| !plan.optional_is_template).expect("a policy that runs (user_id, auth.uid)");
            // What the fix tab sends for "enable RLS + the policy": one script, one transaction.
            let script = format!("BEGIN;\n{};\n{};\nCOMMIT;\n", plan.statements.join(";\n"), policy.trim_end().trim_end_matches(';'));
            // Someone adds a policy of that name between the check and the fix (a name already
            // there at check time is avoided, see policy_name_taken), so
            // the policy statement fails in the middle of the script.
            assert!(policy.starts_with("CREATE POLICY \"own rows\" "), "{policy}");
            admin.batch_execute("CREATE POLICY \"own rows\" ON public.n113r2_multi FOR SELECT TO authenticated USING (false)").await.unwrap();
            let count = || env.state.backups.store.list(&id).map(|l| l.len()).unwrap_or(0);
            let state_sql = "SELECT relrowsecurity::text, (SELECT count(*) FROM pg_policy WHERE polrelid = 'public.n113r2_multi'::regclass)::text FROM pg_class WHERE oid = 'public.n113r2_multi'::regclass";
            let sid = env.state.open_session(&id, None).await.unwrap();
            // The backup comes first: with the backups folder not writable, nothing runs.
            let root = env.state.backups.store.root().to_path_buf();
            std::fs::create_dir_all(&root).unwrap();
            let modes = |m: u32| {
                for sub in ["", "data", ".tmp", "catalog"] {
                    let p = root.join(sub);
                    if p.exists() {
                        access::set_mode(&p, m).unwrap();
                    }
                }
            };
            modes(0o500);
            let err = execute_with(&env.state, &sid, script.clone(), None, None, false, None, Choice::Auto).await;
            modes(0o700);
            let err = err.expect_err("no backup, no change");
            assert_eq!(err.code.as_deref(), Some("BACKUP_FAILED"), "{err}");
            assert_eq!(pg_rows(&admin, state_sql).await, vec![vec!["false", "1"]], "not run without the backup");
            // A statement failing in the middle: the whole script is undone (and, nothing having
            // changed, 1.12.0 drops the backup it made for it, as for any rolled-back change).
            let before = count();
            let err = execute_with(&env.state, &sid, script.clone(), None, None, false, None, Choice::Auto).await.expect_err("the policy already exists");
            assert!(err.message.contains("already exists"), "{}", err.message);
            assert_eq!(pg_rows(&admin, state_sql).await, vec![vec!["false", "1"]], "ENABLE RLS rolled back with the failing policy");
            assert_eq!(count(), before, "no backup left for a change that didn't happen");
            // The session is usable and no transaction is left open.
            let out = execute_with(&env.state, &sid, "SELECT 1".into(), None, None, false, None, Choice::Auto).await.unwrap();
            assert_eq!(out.tx.status, TxStatus::Idle);
            // Without the clash, both commit together.
            admin.batch_execute("DROP POLICY \"own rows\" ON public.n113r2_multi").await.unwrap();
            let out = execute_with(&env.state, &sid, script, None, None, false, None, Choice::Auto).await.unwrap();
            assert_eq!(out.tx.status, TxStatus::Idle);
            assert_eq!(pg_rows(&admin, state_sql).await, vec![vec!["true", "1"]]);
            assert!(count() > before, "the backup before the change is kept with it");
        },
        async {
            let _ = admin.batch_execute(cleanup).await;
            drop_db(&server_url, "n113r2_txdb").await;
        },
    )
    .await;
}

/// More candidate tables than the sampling limit: the ones left out are listed as unseen
/// (so each other table can show as fixed); a table really fixed and sampled again is not unseen.
/// In a database of its own: its 71 tables would push the other tests' tables past the limit.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sample_cap_lists_unseen() {
    let Some(url) = var("TEST_SUPA_PG_URL") else {
        return skipped("sample_cap_lists_unseen", "TEST_SUPA_PG_URL not set");
    };
    let admin = pg_admin(&url).await;
    let cleanup = "DROP DATABASE IF EXISTS n113r2_capdb WITH (FORCE)";
    let _ = admin.batch_execute(cleanup).await;
    let env = env();
    let bcrypt = "$2b$12$R9h/cIPz0gi.URNNX3kh2OPST9/PgBkqquzi.Ss7KIUgO2t0jWMUW";
    with_cleanup(
        async {
            admin.batch_execute("CREATE DATABASE n113r2_capdb").await.unwrap();
            let mut other: tokio_postgres::Config = url.parse().unwrap();
            other.dbname("n113r2_capdb");
            let (db, conn) = other.connect(tokio_postgres::NoTls).await.unwrap();
            let conn = tokio::spawn(conn);
            let mut ddl = String::from("CREATE SCHEMA n113r2_cap;\n");
            for i in 0..71 {
                ddl.push_str(&format!("CREATE TABLE n113r2_cap.t{i:02} (id int primary key, password text); INSERT INTO n113r2_cap.t{i:02} SELECT g, '{bcrypt}' FROM generate_series(1, 5) g;\n"));
            }
            ddl.push_str("UPDATE n113r2_cap.t00 SET password = 'hunter' || id;");
            db.batch_execute(&ddl).await.unwrap();
            let (mut cfg, pw) = pg_cfg(&url);
            cfg.database = Some("n113r2_capdb".into());
            let id = add(&env, cfg, pw).await;
            let run = check(&env, &id, None).await;
            assert!(col(&run, "plaintext_password", "t00", "password").is_some(), "{}", summary(&run));
            let r = result(&run, "plaintext_password");
            assert!(r.notes.contains(&"capped".to_owned()) && r.notes.contains(&"unseenListed".to_owned()), "{r:?}");
            assert!(!r.notes.contains(&"unseenMore".to_owned()), "{r:?}");
            assert_eq!(r.checked.unwrap_or(0) + r.unseen.len() as u64, r.total.unwrap_or(0), "every column not sampled is listed: {r:?}");
            let left_out: Vec<&str> = r.unseen.iter().filter(|t| t.schema.as_deref() == Some("n113r2_cap")).filter_map(|t| t.table.as_deref()).collect();
            assert!(!left_out.is_empty(), "71 tables > 60: some left out: {r:?}");
            assert!(r.unseen.iter().all(|t| t.column.is_some()), "each listed by column");
            assert!(!left_out.contains(&"t00"), "the first table is sampled");
            // Fixed: hashed now; sampled again, not unseen — the frontend can call it fixed.
            db.batch_execute(&format!("UPDATE n113r2_cap.t00 SET password = '{bcrypt}'")).await.unwrap();
            let run2 = check(&env, &id, None).await;
            assert!(col(&run2, "plaintext_password", "t00", "password").is_none());
            let r2 = result(&run2, "plaintext_password");
            assert!(r2.notes.contains(&"unseenListed".to_owned()), "{r2:?}");
            assert!(!r2.unseen.iter().any(|t| t.schema.as_deref() == Some("n113r2_cap") && t.table.as_deref() == Some("t00")), "t00 was looked at again");
            drop(db);
            let _ = conn.await;
        },
        async {
            let _ = admin.batch_execute(cleanup).await;
        },
    )
    .await;
}

/// The run's TLS is the connection's own handshake (not assumed): a server without TLS is
/// "not encrypted" when reached over the internet; with TLS it isn't reported.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn access_uses_the_connections_tls() {
    use db_client_lib::health::classify::Reach;
    use db_client_lib::health::probe_access;
    let Some(supa) = var("TEST_SUPA_PG_URL") else {
        return skipped("access_uses_the_connections_tls", "TEST_SUPA_PG_URL not set");
    };
    let env = env();
    // The Supabase-like server has no TLS: prefer ends up plain.
    let (mut cfg, pw) = pg_cfg(&supa);
    cfg.ssl_mode = Some(SslMode::Prefer);
    let id = add(&env, cfg, pw).await;
    let out = probe_access(&env.state, &id, Reach::Public).await.unwrap();
    let f = out.findings.iter().find(|f| f.check == "no_tls").expect("no TLS on a public address");
    assert_eq!(f.level, Level::Danger);
    assert!(out.findings.iter().any(|f| f.check == "public_exposed" && f.facts.get("why") == Some(&serde_json::json!("no_tls"))));
    let out = probe_access(&env.state, &id, Reach::Private).await.unwrap();
    assert!(out.findings.iter().any(|f| f.check == "no_tls" && f.level == Level::Warn), "private address: a suggestion");
    if var("TEST_TLS").is_some_and(|v| v != "0") {
        let url = var("TEST_PG_URL").expect("TEST_TLS needs TEST_PG_URL");
        let (mut cfg, pw) = pg_cfg(&url);
        cfg.ssl_mode = Some(SslMode::Require);
        cfg.name = "n113r2 tls".into();
        let id = add(&env, cfg, pw).await;
        let out = probe_access(&env.state, &id, Reach::Public).await.unwrap();
        assert!(!out.findings.iter().any(|f| f.check == "no_tls" || f.check == "public_exposed"), "{:?}", out.findings);
        let ok = out.checks.iter().find(|c| c.check == "no_tls").expect("no_tls checked");
        assert_eq!(ok.status, Status::Ok);
    } else {
        skipped("access_uses_the_connections_tls (TLS part)", "TEST_TLS not set");
    }
}

/// A structure-only snapshot (the database was over the snapshot limit) isn't a backup of
/// the data: the run says "only the structure is backed up".
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn structure_only_snapshot() {
    let Some(url) = var("TEST_PG_URL") else {
        return skipped("structure_only_snapshot", "TEST_PG_URL not set");
    };
    let env = env();
    // A snapshot limit of 0 MB: every snapshot stores the structure only.
    let mut s = env.state.settings.get();
    s.backup.max_snapshot_mb = 0;
    env.state.settings.set(s).unwrap();
    let (mut cfg, pw) = pg_cfg(&url);
    cfg.environment = Environment::Prod;
    let id = add(&env, cfg, pw).await;
    let snap = db_client_lib::commands::backup::backup_snapshot_now_in(&env.state, &id).await.unwrap();
    assert_eq!(snap.content, db_client_lib::backup::model::Content::Structure, "over the limit: structure only");
    let run = check(&env, &id, None).await;
    let f = findings(&run, "no_local_snapshot");
    assert_eq!(f.len(), 1, "a structure-only snapshot is no data backup: {}", summary(&run));
    assert_eq!(fact(f[0], "structureOnly"), Some(&serde_json::json!(true)));
    assert!(fact(f[0], "lastSnapshotMs").is_none(), "no full snapshot");
}

// ==== Whole-row views, time stamps in phone columns =============================================
// Objects here are `n113r3_*`.

const R3_SETUP: &str = r#"
-- Anon may read only `id`; views hand over the whole row.
CREATE TABLE public.n113r3_t (id int primary key, secret text, flag bool, note text);
REVOKE ALL ON public.n113r3_t FROM anon, authenticated;
GRANT SELECT (id) ON public.n113r3_t TO anon, authenticated;
CREATE FUNCTION public.n113r3_row_text(r public.n113r3_t) RETURNS text LANGUAGE sql STABLE AS 'SELECT r.id::text';
CREATE VIEW public.n113r3_vjsonb AS SELECT t.id, to_jsonb(t) AS j FROM public.n113r3_t t;
CREATE VIEW public.n113r3_vrowjson AS SELECT row_to_json(t) AS j FROM public.n113r3_t t;
CREATE VIEW public.n113r3_vfnarg AS SELECT t.id, public.n113r3_row_text(t) AS s FROM public.n113r3_t t;
CREATE VIEW public.n113r3_vstrip AS SELECT jsonb_strip_nulls(to_jsonb(t)) AS j FROM public.n113r3_t AS t WHERE t.id > 0;
CREATE VIEW public.n113r3_vcast AS SELECT t::text AS s FROM public.n113r3_t t;
CREATE VIEW public.n113r3_vinner AS SELECT to_jsonb(t) AS j FROM public.n113r3_t t;
REVOKE ALL ON public.n113r3_vinner FROM anon, authenticated;
CREATE VIEW public.n113r3_vouter AS SELECT j FROM public.n113r3_vinner;
-- No whole-row reference: not reported for it.
CREATE VIEW public.n113r3_vid AS SELECT t.id, to_jsonb(t.id) AS j, row_to_json(row(t.id)) AS r FROM public.n113r3_t t;
CREATE VIEW public.n113r3_vcount AS SELECT count(*) AS n FROM public.n113r3_t t;
-- A whole row of a table anon may read in full: nothing hidden.
CREATE TABLE public.n113r3_open (id int primary key, title text);
REVOKE ALL ON public.n113r3_open FROM anon, authenticated;
GRANT SELECT ON public.n113r3_open TO anon, authenticated;
CREATE VIEW public.n113r3_vopen AS SELECT to_jsonb(o) AS j FROM public.n113r3_open o;
GRANT SELECT ON public.n113r3_vjsonb, public.n113r3_vrowjson, public.n113r3_vfnarg, public.n113r3_vstrip, public.n113r3_vcast,
  public.n113r3_vouter, public.n113r3_vid, public.n113r3_vcount, public.n113r3_vopen TO anon, authenticated;
-- Time stamps and device numbers in phone-named columns; real numbers next to them.
CREATE SCHEMA n113r3_aph;
CREATE TABLE n113r3_aph.n113r3_times (id int primary key, phone_ts bigint, phone_created text, phone_ext text, tel_seq text,
  mobile_build text, mobile_device text, cellphone_imei text, phone text, mobile text, tel text, contact_phone text);
INSERT INTO n113r3_aph.n113r3_times
SELECT g, 1734567890 + g, (1700000000 + g * 86400)::text, (100 + g)::text, (100000000 + g)::text, '20261214' || lpad(g::text, 6, '0'),
  (356938035643800 + g)::text, (490154203237510 + g)::text,
  (1734567890 + g * 3600)::text, (1700000000000 + g * 1000)::text, (2125550000 + g)::text,
  (ARRAY['2125550199', '4155552671', '6505550100', '3125550147', '7185550123', '2065550188', '3105550111', '8005550100'])[g]
FROM generate_series(1, 8) g;
"#;

const R3_CLEANUP: &str = r#"
DROP VIEW IF EXISTS public.n113r3_vjsonb, public.n113r3_vrowjson, public.n113r3_vfnarg, public.n113r3_vstrip, public.n113r3_vcast,
  public.n113r3_vouter, public.n113r3_vinner, public.n113r3_vid, public.n113r3_vcount, public.n113r3_vopen;
DROP FUNCTION IF EXISTS public.n113r3_row_text(public.n113r3_t);
DROP TABLE IF EXISTS public.n113r3_t, public.n113r3_open CASCADE;
DROP SCHEMA IF EXISTS n113r3_aph CASCADE;
"#;

/// A view handing over the whole row (`to_jsonb(t)`, `row_to_json(t)`, `t` as a function
/// argument, `t::text`, nested — of a table anon may read only some columns of: danger, every
/// hidden column, "whole row"; views without a whole-row reference aren't reported for it), and
/// time stamps and device numbers in phone-named columns, which aren't phone numbers (US numbers
/// next to them still are).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn whole_row_views_and_phone_times() {
    let Some(server_url) = var("TEST_SUPA_PG_URL") else {
        return skipped("whole_row_views_and_phone_times", "TEST_SUPA_PG_URL not set");
    };
    let url = own_db(&server_url, "n113r3_db").await;
    let admin = pg_admin(&url).await;
    let _ = admin.batch_execute(R3_CLEANUP).await;
    let env = env();
    with_cleanup(
        async {
            admin.batch_execute(R3_SETUP).await.unwrap();
            let (cfg, pw) = pg_cfg(&url);
            let id = add(&env, cfg, pw).await;
            let run = check(&env, &id, None).await;
            no_errors(&run);
            let mut errs: Vec<String> = Vec::new();
            macro_rules! want {
                ($cond:expr, $($msg:tt)*) => {
                    if !$cond {
                        errs.push(format!($($msg)*));
                    }
                };
            }
            let hidden = ["public.n113r3_t.flag", "public.n113r3_t.note", "public.n113r3_t.secret"];
            for v in ["n113r3_vjsonb", "n113r3_vrowjson", "n113r3_vfnarg", "n113r3_vstrip", "n113r3_vcast", "n113r3_vouter"] {
                match on(&run, "rls_bypass_view", v) {
                    None => errs.push(format!("{v}: not reported")),
                    Some(f) => {
                        want!(f.level == Level::Danger, "{v}: level {:?}", f.level);
                        want!(strs(fact(f, "wholeRowTables")) == ["public.n113r3_t"], "{v}: wholeRowTables {:?}", fact(f, "wholeRowTables"));
                        want!(strs(fact(f, "noAccessColumns")) == hidden, "{v}: noAccessColumns {:?}", fact(f, "noAccessColumns"));
                        want!(fact(f, "noAccessTables").is_none(), "{v}: anon reads id on the table");
                    }
                }
            }
            for v in ["n113r3_vid", "n113r3_vcount", "n113r3_vopen"] {
                want!(on(&run, "rls_bypass_view", v).is_none(), "{v}: no whole-row reference of a hidden column, but reported: {:?}", on(&run, "rls_bypass_view", v).map(|f| &f.facts));
            }
            for f in findings(&run, "rls_bypass_view") {
                if !f.target.object.as_deref().unwrap_or_default().starts_with("n113r3_") {
                    continue;
                }
                let whole = fact(f, "wholeRowTables").is_some();
                let should = ["n113r3_vjsonb", "n113r3_vrowjson", "n113r3_vfnarg", "n113r3_vstrip", "n113r3_vcast", "n113r3_vouter"].contains(&f.target.object.as_deref().unwrap_or_default());
                want!(whole == should, "{:?}: wholeRowTables {whole}", f.target.object);
            }

            // Time stamps and device numbers in phone-named columns.
            for c in ["phone_ts", "phone_created", "phone_ext", "tel_seq", "mobile_build", "mobile_device", "cellphone_imei", "phone", "mobile", "tel"] {
                want!(col(&run, "personal_data", "n113r3_times", c).is_none(), "{c}: reported as personal data");
            }
            match col(&run, "personal_data", "n113r3_times", "contact_phone") {
                None => errs.push("contact_phone: US numbers not reported".into()),
                Some(f) => want!(fact(f, "kind") == Some(&serde_json::json!("phone")), "contact_phone: kind {:?}", fact(f, "kind")),
            }
            assert!(errs.is_empty(), "{} failed:\n{}\n{}", errs.len(), errs.join("\n"), summary(&run));
        },
        async {
            let _ = admin.batch_execute(R3_CLEANUP).await;
            drop_db(&server_url, "n113r3_db").await;
        },
    )
    .await;
}

/// A policy named "own rows" already on a table with RLS
/// off. The card says the table has a policy; the suggested policy gets a free name, and the
/// fix script (RLS on + the policy, one transaction) runs.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn policy_name_taken() {
    use db_client_lib::backup::before::Choice;
    use db_client_lib::commands::query::execute_with;
    let Some(server_url) = var("TEST_SUPA_PG_URL") else {
        return skipped("policy_name_taken", "TEST_SUPA_PG_URL not set");
    };
    let url = own_db(&server_url, "n113r4_db").await;
    let admin = pg_admin(&url).await;
    let cleanup = "DROP TABLE IF EXISTS public.n113r4_pol, public.n113r4_nopol;";
    let _ = admin.batch_execute(cleanup).await;
    let env = env();
    with_cleanup(
        async {
            admin
                .batch_execute(
                    "CREATE TABLE public.n113r4_pol (id int primary key, user_id uuid, v text);
                     CREATE POLICY \"own rows\" ON public.n113r4_pol FOR SELECT TO authenticated USING (user_id = auth.uid());
                     GRANT SELECT, INSERT ON public.n113r4_pol TO anon, authenticated;
                     CREATE TABLE public.n113r4_nopol (id int primary key, user_id uuid);
                     GRANT SELECT ON public.n113r4_nopol TO anon, authenticated;",
                )
                .await
                .unwrap();
            let (cfg, pw) = pg_cfg(&url);
            let id = add(&env, cfg, pw).await;
            let run = check(&env, &id, None).await;
            let f = on(&run, "rls_disabled", "n113r4_pol").unwrap_or_else(|| panic!("{}", summary(&run)));
            assert_eq!(fact(f, "policies"), Some(&serde_json::json!(1)), "{:?}", f.facts);
            assert_eq!(strs(fact(f, "policyNames")), ["own rows"]);
            let plain = on(&run, "rls_disabled", "n113r4_nopol").unwrap_or_else(|| panic!("{}", summary(&run)));
            assert!(fact(plain, "policies").is_none() && fact(plain, "policyNames").is_none(), "{:?}", plain.facts);
            let plan = fix::plan(DbKind::Postgres, f, run.version_num.unwrap_or(0), false).expect("a fix");
            let policy = plan.optional.clone().filter(|_| !plan.optional_is_template).expect("a policy that runs");
            assert!(policy.starts_with("CREATE POLICY \"own rows 2\" ON \"public\".\"n113r4_pol\""), "{policy}");
            let script = format!("BEGIN;\n{};\n{};\nCOMMIT;\n", plan.statements.join(";\n"), policy.trim_end().trim_end_matches(';'));
            let sid = env.state.open_session(&id, None).await.unwrap();
            execute_with(&env.state, &sid, script, None, None, false, None, Choice::Auto).await.expect("the fix runs");
            let state_sql = "SELECT relrowsecurity::text, (SELECT string_agg(polname, ',' ORDER BY polname) FROM pg_policy WHERE polrelid = 'public.n113r4_pol'::regclass) FROM pg_class WHERE oid = 'public.n113r4_pol'::regclass";
            assert_eq!(pg_rows(&admin, state_sql).await, vec![vec!["true", "own rows,own rows 2"]]);
        },
        async {
            let _ = admin.batch_execute(cleanup).await;
            drop_db(&server_url, "n113r4_db").await;
        },
    )
    .await;
}
