//! The database health check (1.13.0) against real servers, through `commands::health::run_in`
//! (what the 体检 button runs):
//! - a local PostgreSQL made to look like a Supabase project (docker-compose `supabase-pg`,
//!   `TEST_SUPA_PG_URL`): every RLS case, bypassing views and SECURITY DEFINER functions,
//!   structure, plaintext passwords and personal data next to look-alikes that must not be
//!   reported, a project folder with a service_role key in front- and backend code, a low
//!   privilege account ("没查成", never "正常"), a saved default password, and the data and
//!   write statistics compared before and after the run (nothing written, analysed or vacuumed);
//! - PgBouncer in transaction mode (`TEST_PGBOUNCER_URL`), timing on the sample database and on
//!   1200 tables (`TEST_PG_URL`);
//! - MySQL (`TEST_MYSQL_URL`, `TEST_MYSQL_ROOT_URL`) with its write counters before and after;
//! - MongoDB (`TEST_MONGO_URL`) and Redis (`TEST_REDIS_URL`, `TEST_REDIS_ACLFILE_URL`), write
//!   commands refused by the whitelist, write counters unchanged;
//! - SQLite on a copy of `examples/sample.sqlite` (checked unchanged) and on a project database
//!   in a public folder.
//!
//! Test objects are named `n113_*` and dropped at the end, also when an assertion fails. Without
//! a variable the test prints `SKIPPED <test>: <variable> not set`.
#![allow(clippy::disallowed_methods)]

use std::collections::BTreeMap;
use std::io::Write as _;
use std::panic::AssertUnwindSafe;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures_util::FutureExt;

#[path = "common/fake_mysql.rs"]
mod fake_mysql;

use db_client_lib::commands::health::run_in;
use db_client_lib::drivers::DbKind;
use db_client_lib::health::fix::{self, Effect};
use db_client_lib::health::model::{CheckResult, Finding, Level, Reason, Run, Status};
use db_client_lib::health::{guard, ProjectCtx};
use db_client_lib::ssh::known_hosts::KnownHosts;
use db_client_lib::ssh::SshEnv;
use db_client_lib::state::AppState;
use db_client_lib::store::config::{ConfigStore, ConnectionConfig, Environment, SslMode};
use db_client_lib::store::favorites::Favorites;
use db_client_lib::store::history::History;
use db_client_lib::store::secrets::Secrets;
use db_client_lib::store::settings::Settings;

// ---- helpers ------------------------------------------------------------------------------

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

/// A scratch folder removed when dropped, also when the test fails (folders were once left behind).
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

async fn pg_rows(c: &tokio_postgres::Client, sql: &str) -> Vec<Vec<String>> {
    let msgs = c.simple_query(sql).await.unwrap_or_else(|e| panic!("{sql}: {e}"));
    msgs.into_iter()
        .filter_map(|m| match m {
            tokio_postgres::SimpleQueryMessage::Row(r) => Some((0..r.len()).map(|i| r.get(i).unwrap_or("∅").to_owned()).collect()),
            _ => None,
        })
        .collect()
}

const BCRYPT: &str = "$2b$12$R9h/cIPz0gi.URNNX3kh2OPST9/PgBkqquzi.Ss7KIUgO2t0jWMUW";
const PLAIN: [&str; 3] = ["n113-hunter2", "n113-letmein", "n113-qwerty1"];
const PHONES: [&str; 6] = ["13800138000", "13912345678", "15012345678", "18600001111", "17722223333", "13300004444"];

/// The Supabase-like schema: one table per case.
const SUPA_SETUP: &str = r#"
CREATE TABLE public.n113_profiles (id uuid PRIMARY KEY, user_id uuid, email text, phone text, password text) WITH (autovacuum_enabled = false);
CREATE TABLE public.n113_nopol (id int PRIMARY KEY) WITH (autovacuum_enabled = false);
ALTER TABLE public.n113_nopol ENABLE ROW LEVEL SECURITY;
CREATE TABLE public.n113_good (id int PRIMARY KEY, user_id uuid, body text) WITH (autovacuum_enabled = false);
ALTER TABLE public.n113_good ENABLE ROW LEVEL SECURITY;
CREATE POLICY own_rows ON public.n113_good FOR SELECT TO authenticated USING (auth.uid() = user_id);
CREATE TABLE public.n113_wtrue (id int PRIMARY KEY, body text) WITH (autovacuum_enabled = false);
ALTER TABLE public.n113_wtrue ENABLE ROW LEVEL SECURITY;
CREATE POLICY anyone_inserts ON public.n113_wtrue FOR INSERT TO anon WITH CHECK (true);
CREATE TABLE public.n113_wsigned (id int PRIMARY KEY, body text) WITH (autovacuum_enabled = false);
ALTER TABLE public.n113_wsigned ENABLE ROW LEVEL SECURITY;
CREATE POLICY signed_in_updates ON public.n113_wsigned FOR UPDATE TO authenticated USING (auth.uid() IS NOT NULL);
CREATE TABLE public.n113_pubread (id int PRIMARY KEY, contact_email text) WITH (autovacuum_enabled = false);
ALTER TABLE public.n113_pubread ENABLE ROW LEVEL SECURITY;
CREATE POLICY everyone_reads ON public.n113_pubread FOR SELECT USING (true);
CREATE TABLE public.n113_restrictive (id int PRIMARY KEY) WITH (autovacuum_enabled = false);
ALTER TABLE public.n113_restrictive ENABLE ROW LEVEL SECURITY;
CREATE POLICY only_check ON public.n113_restrictive AS RESTRICTIVE FOR INSERT WITH CHECK (true);
CREATE TABLE public.n113_private (id int PRIMARY KEY, secret text) WITH (autovacuum_enabled = false);
REVOKE ALL ON public.n113_private FROM anon, authenticated;
CREATE VIEW public.n113_v_bypass AS SELECT id, body FROM public.n113_good;
CREATE VIEW public.n113_v_invoker WITH (security_invoker = true) AS SELECT id, body FROM public.n113_good;
CREATE VIEW public.n113_v_plain AS SELECT id FROM public.n113_private;
GRANT SELECT ON public.n113_v_plain TO anon;
CREATE FUNCTION public.n113_def() RETURNS int LANGUAGE sql SECURITY DEFINER AS 'SELECT 1';
CREATE FUNCTION public.n113_def_auth() RETURNS int LANGUAGE sql SECURITY DEFINER SET search_path = '' AS 'SELECT 2';
REVOKE EXECUTE ON FUNCTION public.n113_def_auth() FROM PUBLIC, anon;
GRANT EXECUTE ON FUNCTION public.n113_def_auth() TO authenticated;
CREATE FUNCTION public.n113_def_safe() RETURNS int LANGUAGE sql SECURITY DEFINER SET search_path = '' AS 'SELECT 3';
REVOKE EXECUTE ON FUNCTION public.n113_def_safe() FROM PUBLIC, anon, authenticated;
CREATE FUNCTION public.n113_invoker() RETURNS int LANGUAGE sql AS 'SELECT 4';
CREATE SCHEMA n113_hidden;
CREATE TABLE n113_hidden.n113_secret (id int PRIMARY KEY, v text);
GRANT USAGE ON SCHEMA n113_hidden TO anon;
GRANT SELECT ON n113_hidden.n113_secret TO anon;
CREATE TABLE api.n113_api_open (id int PRIMARY KEY, v text) WITH (autovacuum_enabled = false);
GRANT SELECT ON api.n113_api_open TO anon;
CREATE TABLE public.n113_accounts (id int PRIMARY KEY, password_hash text, phone text) WITH (autovacuum_enabled = false);
REVOKE ALL ON public.n113_accounts FROM anon, authenticated;
CREATE TABLE public.n113_products (id int PRIMARY KEY, phone text, sku text) WITH (autovacuum_enabled = false);
REVOKE ALL ON public.n113_products FROM anon, authenticated;
CREATE TABLE public.n113_nopk (a int, b text) WITH (autovacuum_enabled = false);
CREATE TABLE public.n113_uniq (code text NOT NULL UNIQUE, v text) WITH (autovacuum_enabled = false);
CREATE TABLE public.n113_uniqnull (code text UNIQUE, v text) WITH (autovacuum_enabled = false);
CREATE TABLE public.n113_parent (id int PRIMARY KEY) WITH (autovacuum_enabled = false);
CREATE TABLE public.n113_child (id int PRIMARY KEY, parent_id int REFERENCES public.n113_parent(id)) WITH (autovacuum_enabled = false);
CREATE TABLE public.n113_child_ix (id int PRIMARY KEY, parent_id int REFERENCES public.n113_parent(id)) WITH (autovacuum_enabled = false);
CREATE INDEX n113_child_ix_parent ON public.n113_child_ix (parent_id);
CREATE TABLE public.n113_child_small (id int PRIMARY KEY, parent_id int REFERENCES public.n113_parent(id)) WITH (autovacuum_enabled = false);
REVOKE ALL ON public.n113_nopk, public.n113_uniq, public.n113_uniqnull, public.n113_parent, public.n113_child, public.n113_child_ix, public.n113_child_small FROM anon, authenticated;
INSERT INTO public.n113_parent SELECT g FROM generate_series(1, 10) g;
INSERT INTO public.n113_child SELECT g, 1 + g % 10 FROM generate_series(1, 2000) g;
INSERT INTO public.n113_child_ix SELECT g, 1 + g % 10 FROM generate_series(1, 2000) g;
INSERT INTO public.n113_child_small SELECT g, 1 FROM generate_series(1, 10) g;
INSERT INTO public.n113_nopk VALUES (1, 'a'), (2, 'b');
"#;

const SUPA_CLEANUP: &str = r#"
DROP VIEW IF EXISTS public.n113_v_bypass, public.n113_v_invoker, public.n113_v_plain;
DROP TABLE IF EXISTS public.n113_profiles, public.n113_nopol, public.n113_good, public.n113_wtrue, public.n113_wsigned,
  public.n113_pubread, public.n113_restrictive, public.n113_private, public.n113_accounts, public.n113_products,
  public.n113_nopk, public.n113_uniq, public.n113_uniqnull, public.n113_child, public.n113_child_ix,
  public.n113_child_small, public.n113_parent, api.n113_api_open CASCADE;
DROP FUNCTION IF EXISTS public.n113_def(), public.n113_def_auth(), public.n113_def_safe(), public.n113_invoker();
DROP SCHEMA IF EXISTS n113_hidden CASCADE;
DO $$ BEGIN IF EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'n113_low') THEN EXECUTE 'DROP OWNED BY n113_low'; END IF; END $$;
DROP ROLE IF EXISTS n113_low;
DROP ROLE IF EXISTS n113_weak;
"#;

/// Data of every n113 table, and the write side of their statistics.
async fn pg_fingerprint(c: &tokio_postgres::Client) -> (Vec<Vec<String>>, Vec<Vec<String>>) {
    // Statistics reach the shared view up to a second after the transaction.
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let _ = c.simple_query("SELECT pg_stat_clear_snapshot()").await;
    let stats = pg_rows(
        c,
        "SELECT schemaname, relname, n_tup_ins, n_tup_upd, n_tup_del, n_tup_hot_upd, n_mod_since_analyze, n_ins_since_vacuum,
                coalesce(last_analyze::text, ''), coalesce(last_autoanalyze::text, ''), coalesce(last_vacuum::text, ''),
                coalesce(last_autovacuum::text, ''), analyze_count, autoanalyze_count, vacuum_count, autovacuum_count
         FROM pg_stat_user_tables WHERE relname LIKE 'n113\\_%' ORDER BY 1, 2",
    )
    .await;
    let tables = pg_rows(c, "SELECT n.nspname, c.relname FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace WHERE c.relkind = 'r' AND c.relname LIKE 'n113\\_%' ORDER BY 1, 2").await;
    let mut data = Vec::new();
    for t in tables {
        let (s, n) = (&t[0], &t[1]);
        let h = pg_rows(c, &format!("SELECT '{s}.{n}', count(*), md5(coalesce(string_agg(x::text, '|' ORDER BY x::text), '')) FROM \"{s}\".\"{n}\" x")).await;
        data.extend(h);
    }
    (data, stats)
}

// ---- Supabase-like PostgreSQL --------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn supabase_like_postgres() {
    let Some(url) = var("TEST_SUPA_PG_URL") else {
        return skipped("supabase_like_postgres", "TEST_SUPA_PG_URL not set");
    };
    let admin = pg_admin(&url).await;
    let _ = admin.batch_execute(SUPA_CLEANUP).await;
    let env = env();
    let project = scratch("supa-project");
    let low_pw = format!("n113-{}", uuid::Uuid::new_v4().simple());

    with_cleanup(
        async {
            admin.batch_execute(SUPA_SETUP).await.unwrap();
            for (i, pw) in PLAIN.iter().enumerate() {
                admin
                    .execute(
                        "INSERT INTO public.n113_profiles VALUES (gen_random_uuid(), gen_random_uuid(), $1, $2, $3)",
                        &[&format!("user{i}@example.com"), &PHONES[i], pw],
                    )
                    .await
                    .unwrap();
            }
            for (i, p) in PHONES.iter().enumerate().skip(PLAIN.len()) {
                admin
                    .execute("INSERT INTO public.n113_profiles VALUES (gen_random_uuid(), gen_random_uuid(), $1, $2, NULL)", &[&format!("user{i}@example.com"), p])
                    .await
                    .unwrap();
            }
            for (i, p) in PHONES.iter().enumerate() {
                admin.execute("INSERT INTO public.n113_accounts VALUES ($1, $2, $3)", &[&(i as i32), &BCRYPT, p]).await.unwrap();
            }
            for (i, code) in ["X200-PRO", "P-10023", "SKU8812", "A1-BX", "M-77-1", "Z9"].iter().enumerate() {
                admin.execute("INSERT INTO public.n113_products VALUES ($1, $2, $3)", &[&(i as i32), code, code]).await.unwrap();
            }
            // Planner statistics in place, so the run has nothing to make the server analyse.
            for t in ["n113_parent", "n113_child", "n113_child_ix", "n113_child_small", "n113_profiles", "n113_accounts", "n113_products", "n113_nopk"] {
                admin.batch_execute(&format!("VACUUM ANALYZE public.{t}")).await.unwrap();
            }

            // A project folder: the key in a frontend file and in an Edge Function.
            let jwt = fake_jwt("service_role");
            std::fs::create_dir_all(project.join("src/lib")).unwrap();
            std::fs::create_dir_all(project.join("supabase/functions/admin")).unwrap();
            std::fs::write(project.join("vite.config.ts"), "export default {}\n").unwrap();
            std::fs::write(project.join("src/lib/supabase.ts"), format!("import {{ createClient }} from '@supabase/supabase-js'\n\nconst key = '{jwt}'\nexport const sb = createClient(url, key)\n")).unwrap();
            std::fs::write(project.join("supabase/functions/admin/index.ts"), format!("const key = '{jwt}'\n")).unwrap();
            std::fs::write(project.join(".env.local"), format!("VITE_SUPABASE_SERVICE_ROLE_KEY={jwt}\nSUPABASE_SERVICE_ROLE_KEY={jwt}\n")).unwrap();

            let (cfg, pw) = pg_cfg(&url);
            let id = add(&env, cfg.clone(), pw.clone()).await;
            let before = pg_fingerprint(&admin).await;
            let ctx = ProjectCtx { root: project.clone(), source: ".env.local:DATABASE_URL".into(), production: false, migrations: vec!["supabase".into()] };
            let run = check(&env, &id, Some(ctx)).await;
            let after = pg_fingerprint(&admin).await;
            eprintln!("supabase-like run: {}", summary(&run));
            assert_eq!(before.0, after.0, "table data changed");
            assert_eq!(before.1, after.1, "write statistics changed (rows written, analysed or vacuumed)");
            assert!(run.complete);
            no_errors(&run);

            // RLS off with the API roles' privileges.
            let f = on(&run, "rls_disabled", "n113_profiles").expect("profiles without RLS");
            assert_eq!(f.level, Level::Danger);
            assert_eq!(fact(f, "emailColumns"), Some(&serde_json::json!(["email"])));
            assert_eq!(fact(f, "ownerColumn"), Some(&serde_json::json!("user_id")));
            assert_eq!(fact(f, "authUid"), Some(&serde_json::json!(true)));
            assert!(on(&run, "rls_disabled", "n113_api_open").is_some(), "the api schema is exposed through pgrst.db_schemas");
            assert!(on(&run, "rls_disabled", "n113_secret").is_none(), "n113_hidden isn't exposed");
            assert!(on(&run, "rls_disabled", "n113_private").is_none(), "no API role may touch it");
            assert!(on(&run, "rls_disabled", "n113_good").is_none());
            // RLS on, no policy.
            let f = on(&run, "rls_no_policy", "n113_nopol").expect("RLS without policies");
            assert_eq!(f.level, Level::Warn);
            // Restrictive policies alone let nothing through.
            let f = on(&run, "rls_no_policy", "n113_restrictive").expect("restrictive policies only");
            assert_eq!(fact(f, "restrictiveOnly"), Some(&serde_json::json!(true)));
            // Policies.
            let f = on(&run, "rls_policy_always_true", "n113_wtrue").expect("WITH CHECK (true) for anon");
            assert_eq!(f.level, Level::Danger);
            assert_eq!(fact(f, "role"), Some(&serde_json::json!("anon")));
            let f = on(&run, "rls_policy_always_true", "n113_wsigned").expect("any signed-in user updates");
            assert_eq!(f.level, Level::Warn);
            assert!(on(&run, "rls_policy_always_true", "n113_good").is_none());
            assert!(on(&run, "rls_policy_always_true", "n113_restrictive").is_none());
            let f = on(&run, "rls_policy_public_read", "n113_pubread").expect("USING (true) read");
            assert_eq!(fact(f, "emailColumns"), Some(&serde_json::json!(["contact_email"])));
            assert!(on(&run, "rls_policy_public_read", "n113_good").is_none());
            // Views and functions.
            let f = on(&run, "rls_bypass_view", "n113_v_bypass").expect("a view over an RLS table");
            assert_eq!(f.level, Level::Danger);
            assert!(on(&run, "rls_bypass_view", "n113_v_invoker").is_none(), "security_invoker");
            // Anon can't read n113_private itself; the view (owner's rights) hands it over.
            let f = on(&run, "rls_bypass_view", "n113_v_plain").expect("a view over a table anon has no privilege on");
            assert_eq!(f.level, Level::Danger);
            assert_eq!(fact(f, "noAccessTables"), Some(&serde_json::json!(["public.n113_private"])));
            assert_eq!(fact(f, "columns"), Some(&serde_json::json!(["id"])));
            let f = on(&run, "rls_bypass_function", "n113_def").expect("SECURITY DEFINER callable by anon");
            assert_eq!(f.level, Level::Danger);
            assert_eq!(fact(f, "noSearchPath"), Some(&serde_json::json!(true)));
            let f = on(&run, "rls_bypass_function", "n113_def_auth").expect("SECURITY DEFINER for signed-in users");
            assert_eq!(f.level, Level::Warn);
            assert!(fact(f, "noSearchPath").is_none());
            assert!(on(&run, "rls_bypass_function", "n113_def_safe").is_none());
            assert!(on(&run, "rls_bypass_function", "n113_invoker").is_none());

            // Sensitive data: plaintext next to bcrypt, phones next to product codes.
            let f = col(&run, "plaintext_password", "n113_profiles", "password").expect("plaintext passwords");
            assert_eq!(f.level, Level::Danger);
            assert_eq!(fact(f, "plain"), Some(&serde_json::json!(3)));
            assert!(col(&run, "plaintext_password", "n113_accounts", "password_hash").is_none(), "bcrypt");
            let f = col(&run, "personal_data", "n113_profiles", "phone").expect("phone numbers");
            assert_eq!(f.level, Level::Danger, "anon can read the table");
            assert_eq!((fact(f, "kind"), fact(f, "matched")), (Some(&serde_json::json!("phone")), Some(&serde_json::json!(6))));
            let f = col(&run, "personal_data", "n113_accounts", "phone").expect("phone numbers, not public");
            assert_eq!(f.level, Level::Warn);
            assert!(col(&run, "personal_data", "n113_products", "phone").is_none(), "product codes");
            assert!(col(&run, "personal_data", "n113_profiles", "email").is_none(), "e-mail isn't reported alone");

            // Structure.
            assert!(on(&run, "no_primary_key", "n113_nopk").is_some());
            assert!(on(&run, "no_primary_key", "n113_uniq").is_none(), "a unique key over NOT NULL columns");
            let f = on(&run, "no_primary_key", "n113_uniqnull").expect("a unique key with a nullable column");
            assert!(fact(f, "nullableUnique").is_some());
            let f = on(&run, "fk_without_index", "n113_child").expect("2000 rows, no index on parent_id");
            assert_eq!(fact(f, "columns"), Some(&serde_json::json!(["parent_id"])));
            assert!(on(&run, "fk_without_index", "n113_child_ix").is_none());
            assert!(on(&run, "fk_without_index", "n113_child_small").is_none());
            assert!(result(&run, "fk_without_index").facts.contains_key("smallSkipped"));

            // Account, access, backup.
            let f = findings(&run, "superuser_account");
            assert_eq!(f.len(), 1);
            assert_eq!(fact(f[0], "projectSource"), Some(&serde_json::json!(".env.local:DATABASE_URL")));
            assert_eq!(result(&run, "trust_auth").status, Status::Ok, "the image trusts loopback and the socket only");
            assert!(findings(&run, "public_exposed").is_empty() && findings(&run, "no_tls").is_empty(), "localhost");
            assert_eq!(findings(&run, "default_password").len(), 1, "the test password is the user name");
            let snap = result(&run, "no_local_snapshot");
            assert_eq!(snap.status, Status::Ok, "a local development database counts as normal");
            assert!(snap.notes.iter().any(|n| n == "local_dev"), "and says why: {snap:?}");

            // The project's keys: only the frontend ones, by file and line; the value nowhere.
            let keys = findings(&run, "service_role_in_frontend");
            let files: Vec<(String, Option<u32>, Level)> = keys.iter().map(|f| (f.target.file.clone().unwrap_or_default(), f.target.line, f.level)).collect();
            eprintln!("keys found: {files:?}");
            assert!(files.contains(&("src/lib/supabase.ts".into(), Some(3), Level::Danger)), "{files:?}");
            assert!(files.iter().any(|f| f.0 == ".env.local" && f.1 == Some(1)), "{files:?}");
            assert!(!files.iter().any(|f| f.0.starts_with("supabase/functions")), "Edge Functions run on the server: {files:?}");
            assert!(!files.iter().any(|f| f.0 == ".env.local" && f.1 == Some(2)), "a server-side variable: {files:?}");

            // Nothing sampled, no key, no password leaves the run.
            let text = serde_json::to_string(&run).unwrap();
            for secret in PLAIN.iter().chain(PHONES.iter()).chain([jwt.as_str(), "user0@example.com", "dbclient@"].iter()) {
                assert!(!text.contains(secret), "{secret} leaked into the result");
            }

            // The fixes: statements only, not run.
            let plan = fix::plan(DbKind::Postgres, on(&run, "rls_disabled", "n113_profiles").unwrap(), run.version_num.unwrap_or(0), false).unwrap();
            assert_eq!(plan.effect, Effect::RlsEnable);
            assert!(plan.statements[0].contains("ENABLE ROW LEVEL SECURITY"));
            assert!(plan.optional.iter().any(|s| s.contains("auth.uid()") && s.contains("\"user_id\"")), "{:?}", plan.optional);
            let plan = fix::plan(DbKind::Postgres, on(&run, "rls_bypass_function", "n113_def").unwrap(), run.version_num.unwrap_or(0), false).unwrap();
            assert_eq!(plan.effect, Effect::Revoke);
            assert!(plan.optional.iter().any(|s| s.starts_with("GRANT EXECUTE")));
            let plan = fix::plan(DbKind::Postgres, on(&run, "fk_without_index", "n113_child").unwrap(), run.version_num.unwrap_or(0), false).unwrap();
            assert!(plan.statements[0].contains("CONCURRENTLY"));
            let rls = pg_rows(&admin, "SELECT relrowsecurity::text FROM pg_class WHERE oid = 'public.n113_profiles'::regclass").await;
            assert_eq!(rls[0][0], "false", "a fix is only a preview");

            // Marked production: no snapshot is a finding even on this computer.
            let mut prod = cfg.clone();
            prod.environment = Environment::Prod;
            prod.name = "n113 prod".into();
            let prod_id = add(&env, prod, pw.clone()).await;
            let run = check(&env, &prod_id, None).await;
            let f = findings(&run, "no_local_snapshot");
            assert_eq!((f.len(), f.first().map(|f| f.level)), (1, Some(Level::Warn)));
            assert_eq!(fact(f[0], "production"), Some(&serde_json::json!(true)));

            // A low-privilege account: what it can't read is "not checked", never "OK".
            admin.batch_execute(&format!("CREATE ROLE n113_low LOGIN PASSWORD '{low_pw}'")).await.unwrap();
            let mut low = cfg.clone();
            low.user = Some("n113_low".into());
            low.name = "n113 low".into();
            let low_id = add(&env, low, Some(low_pw.clone())).await;
            let run = check(&env, &low_id, None).await;
            eprintln!("low-privilege run: {}", summary(&run));
            assert!(run.complete);
            assert_eq!(result(&run, "superuser_account").status, Status::Ok);
            let t = result(&run, "trust_auth");
            assert_eq!((t.status, t.reason), (Status::NotChecked, Some(Reason::NoPermission)));
            let p = result(&run, "plaintext_password");
            assert_ne!(p.status, Status::Ok, "the sampled tables can't be read: {p:?}");
            assert!(col(&run, "plaintext_password", "n113_profiles", "password").is_none() || p.status != Status::Ok);
            assert!(on(&run, "rls_disabled", "n113_profiles").is_some(), "privileges are readable by anyone");

            // A saved default password is reported (compared locally, no login tried).
            admin.batch_execute("CREATE ROLE n113_weak LOGIN PASSWORD 'password'").await.unwrap();
            let mut weak = cfg.clone();
            weak.user = Some("n113_weak".into());
            weak.name = "n113 weak".into();
            let weak_id = add(&env, weak, Some("password".into())).await;
            let run = check(&env, &weak_id, None).await;
            assert_eq!(findings(&run, "default_password").len(), 1);
            assert!(!serde_json::to_string(&run).unwrap().contains("\"password\":\"password\""));
        },
        async {
            admin.batch_execute(SUPA_CLEANUP).await.unwrap();
            let left = pg_rows(&admin, "SELECT count(*) FROM pg_class WHERE relname LIKE 'n113\\_%'").await;
            assert_eq!(left[0][0], "0", "n113 objects left behind");
            let _ = std::fs::remove_dir_all(&project);
        },
    )
    .await;
}

/// `header.payload.signature` with the given role; made-up values only.
fn fake_jwt(role: &str) -> String {
    use data_encoding::BASE64URL_NOPAD as B;
    let h = B.encode(br#"{"alg":"HS256","typ":"JWT"}"#);
    let p = B.encode(format!(r#"{{"iss":"supabase","ref":"n113fakeprojectref","role":"{role}","iat":1700000000,"exp":2000000000}}"#).as_bytes());
    format!("{h}.{p}.n113FakeSignatureNotARealKeyAtAll0123456789ab")
}

// ---- project folder limits ----------------------------------------------------------------

#[test]
fn project_scan_limits() {
    use db_client_lib::health::project::{scan, Limits};
    let root = scratch("limits");
    let jwt = fake_jwt("service_role");
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::write(root.join("src/app.js"), format!("const k = '{jwt}'\n")).unwrap();
    // Skipped: node_modules, a huge file, a symlink loop.
    std::fs::create_dir_all(root.join("node_modules/pkg")).unwrap();
    std::fs::write(root.join("node_modules/pkg/index.js"), format!("const k = '{jwt}'\n")).unwrap();
    let mut big = vec![b'x'; 3 * 1024 * 1024];
    big.extend_from_slice(format!("\nconst k = '{jwt}'\n").as_bytes());
    std::fs::write(root.join("src/bundle.js"), big).unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(&root, root.join("src/loop")).unwrap();
    // Many files.
    std::fs::create_dir_all(root.join("src/gen")).unwrap();
    for i in 0..6000 {
        std::fs::write(root.join(format!("src/gen/f{i}.js")), "export const a = 1\n").unwrap();
    }
    let started = Instant::now();
    let (hits, stats) = scan(&root, None, &AtomicBool::new(false), &Limits::default());
    let took = started.elapsed();
    eprintln!("project scan of 6000+ files: {took:?}, {stats:?}");
    assert!(took < Duration::from_secs(6), "the 5 s limit");
    assert!(stats.capped, "more files than the limit: say it was partial");
    assert!(stats.too_big >= 1);
    assert!(hits.iter().all(|h| !h.file.starts_with("node_modules") && !h.file.contains("loop") && h.file != "src/bundle.js"), "{hits:?}");
    let text = format!("{hits:?}");
    assert!(!text.contains(&jwt));
    // Stopping.
    let (_, stats) = scan(&root, None, &AtomicBool::new(true), &Limits::default());
    assert!(stats.cancelled);
    let _ = std::fs::remove_dir_all(&root);
}

// ---- PgBouncer and timing -----------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pgbouncer_and_timing() {
    if let Some(url) = var("TEST_PGBOUNCER_URL") {
        let env = env();
        let (mut cfg, pw) = pg_cfg(&url);
        cfg.transaction_pool = Some(true);
        let id = add(&env, cfg, pw).await;
        let run = check(&env, &id, None).await;
        eprintln!("PgBouncer (transaction pool) run: {}", summary(&run));
        assert!(run.complete);
        no_errors(&run);
        assert!(run.server_version.is_some());
    } else {
        skipped("pgbouncer_and_timing (PgBouncer part)", "TEST_PGBOUNCER_URL not set");
    }
    let Some(url) = var("TEST_PG_URL") else {
        return skipped("pgbouncer_and_timing", "TEST_PG_URL not set");
    };
    let env = env();
    let (cfg, pw) = pg_cfg(&url);
    let id = add(&env, cfg, pw).await;
    let run = check(&env, &id, None).await;
    eprintln!("sample database: {}", summary(&run));
    assert!(run.duration_ms < 10_000, "the sample database within seconds");
    no_errors(&run);

    let admin = pg_admin(&url).await;
    let _ = admin.batch_execute("DROP SCHEMA IF EXISTS n113_many CASCADE").await;
    with_cleanup(
        async {
            admin
                .batch_execute(
                    "CREATE SCHEMA n113_many;
                     DO $$ BEGIN FOR i IN 1..1200 LOOP
                       IF i % 10 = 0 THEN EXECUTE format('CREATE TABLE n113_many.t%s (a int, password text)', i);
                       ELSE EXECUTE format('CREATE TABLE n113_many.t%s (id int PRIMARY KEY, phone text)', i); END IF;
                     END LOOP; END $$;",
                )
                .await
                .unwrap();
            let run = check(&env, &id, None).await;
            eprintln!("1200 tables: {}", summary(&run));
            assert!(run.complete, "within the time limit");
            assert!(run.duration_ms < 30_000);
            no_errors(&run);
            let nopk = findings(&run, "no_primary_key").iter().filter(|f| f.target.schema.as_deref() == Some("n113_many")).count();
            assert!(nopk >= 100 || result(&run, "no_primary_key").more > 0, "120 tables without a primary key ({nopk})");
            let s = result(&run, "plaintext_password");
            assert!(s.total.unwrap_or(0) > s.checked.unwrap_or(0), "only some columns sampled, and it says so: {s:?}");
        },
        async {
            admin.batch_execute("DROP SCHEMA IF EXISTS n113_many CASCADE").await.unwrap();
        },
    )
    .await;
}

// ---- MySQL --------------------------------------------------------------------------------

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

const MYSQL_WRITES: &[&str] = &[
    "Com_insert", "Com_update", "Com_delete", "Com_replace", "Com_insert_select", "Com_create_table", "Com_alter_table",
    "Com_drop_table", "Com_create_index", "Com_truncate", "Com_analyze", "Com_optimize", "Com_create_user", "Com_grant",
    "Com_set_password", "Innodb_rows_inserted", "Innodb_rows_updated", "Innodb_rows_deleted",
];

async fn mysql_counters(c: &mut mysql_async::Conn) -> BTreeMap<String, String> {
    use mysql_async::prelude::Queryable;
    let list = MYSQL_WRITES.iter().map(|s| format!("'{s}'")).collect::<Vec<_>>().join(",");
    let rows: Vec<(String, String)> = c.query(format!("SHOW GLOBAL STATUS WHERE Variable_name IN ({list})")).await.unwrap();
    rows.into_iter().collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mysql_checks() {
    use mysql_async::prelude::Queryable;
    let Some((root_cfg, root_pw, root_url)) = mysql_from("TEST_MYSQL_ROOT_URL") else {
        return skipped("mysql_checks", "TEST_MYSQL_ROOT_URL not set");
    };
    let Some((user_cfg, user_pw, _)) = mysql_from("TEST_MYSQL_URL") else {
        return skipped("mysql_checks", "TEST_MYSQL_URL not set");
    };
    let mut admin = mysql_async::Conn::from_url(root_url.as_str()).await.unwrap();
    let cleanup = "DROP TABLE IF EXISTS dbclient.n113_users, dbclient.n113_hashed, dbclient.n113_nopk, dbclient.n113_uniq; DROP USER IF EXISTS 'n113_nopw'@'%'";
    let _ = admin.query_drop(cleanup).await;
    let env = env();
    let mut admin2 = mysql_async::Conn::from_url(root_url.as_str()).await.unwrap();
    with_cleanup(
        async {
            admin
                .query_drop(format!(
                    "CREATE TABLE dbclient.n113_users (id INT PRIMARY KEY, email VARCHAR(100), passwd VARCHAR(100));
                     INSERT INTO dbclient.n113_users VALUES (1, 'a@example.com', '{}'), (2, 'b@example.com', '{}');
                     CREATE TABLE dbclient.n113_hashed (id INT PRIMARY KEY, password VARCHAR(100));
                     INSERT INTO dbclient.n113_hashed VALUES (1, '{BCRYPT}'), (2, '{BCRYPT}');
                     CREATE TABLE dbclient.n113_nopk (a INT, b TEXT);
                     CREATE TABLE dbclient.n113_uniq (code VARCHAR(20) NOT NULL UNIQUE);
                     CREATE USER 'n113_nopw'@'%';",
                    PLAIN[0], PLAIN[1]
                ))
                .await
                .unwrap();
            let root_id = add(&env, root_cfg.clone(), root_pw.clone()).await;
            let before = mysql_counters(&mut admin2).await;
            let run = check(&env, &root_id, None).await;
            let after = mysql_counters(&mut admin2).await;
            eprintln!("MySQL (root) run: {}", summary(&run));
            assert_eq!(before, after, "write counters moved");
            assert!(run.complete);
            no_errors(&run);
            assert_eq!(findings(&run, "superuser_account").len(), 1);
            let e: Vec<String> = findings(&run, "empty_password_account").iter().filter_map(|f| f.target.setting.clone()).collect();
            assert!(e.contains(&"'n113_nopw'@'%'".to_owned()), "{e:?}");
            assert!(!e.iter().any(|a| a.contains("certuser")), "an X509 account signs in with its certificate: {e:?}");
            assert!(on(&run, "no_primary_key", "n113_nopk").is_some());
            assert!(on(&run, "no_primary_key", "n113_uniq").is_none());
            assert!(col(&run, "plaintext_password", "n113_users", "passwd").is_some());
            assert!(col(&run, "plaintext_password", "n113_hashed", "password").is_none());
            let text = serde_json::to_string(&run).unwrap();
            assert!(!text.contains(PLAIN[0]) && !text.contains("a@example.com"));

            // The unprivileged user: account list unreadable → not checked.
            let user_id = add(&env, user_cfg.clone(), user_pw.clone()).await;
            let run = check(&env, &user_id, None).await;
            eprintln!("MySQL (unprivileged) run: {}", summary(&run));
            assert_eq!(result(&run, "superuser_account").status, Status::Ok);
            let e = result(&run, "empty_password_account");
            assert_eq!((e.status, e.reason), (Status::NotChecked, Some(Reason::NoPermission)));
        },
        async {
            let mut c = mysql_async::Conn::from_url(root_url.as_str()).await.unwrap();
            c.query_drop(cleanup).await.unwrap();
        },
    )
    .await;
}

/// MariaDB keeps accounts in `mysql.global_priv`; `mysql.user` there is a view without the
/// account lock and lists roles. Only accounts anyone can sign in to without a password count.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mariadb_accounts_without_password() {
    use mysql_async::prelude::Queryable;
    let Some((root_cfg, root_pw, root_url)) = mysql_from("TEST_MARIADB_URL") else {
        return skipped("mariadb_accounts_without_password", "TEST_MARIADB_URL not set");
    };
    let mut admin = mysql_async::Conn::from_url(root_url.as_str()).await.unwrap();
    let cleanup = "DROP USER IF EXISTS 'epw_nopw'@'%', 'epw_locked'@'%', 'epw_either'@'%', 'epw_cert'@'%', 'epw_pw'@'%', 'epw_local'@'localhost';
                   DROP ROLE IF EXISTS epw_role";
    let _ = admin.query_drop(cleanup).await;
    let env = env();
    with_cleanup(
        async {
            let pw: String = ["not", "-a-", "real", "-pass"].concat();
            admin
                .query_drop(format!(
                    "CREATE USER 'epw_nopw'@'%';
                     CREATE USER 'epw_local'@'localhost';
                     CREATE ROLE epw_role;
                     CREATE USER 'epw_cert'@'%' REQUIRE X509;
                     CREATE USER 'epw_pw'@'%' IDENTIFIED BY '{pw}';"
                ))
                .await
                .unwrap();
            // Account locks and a choice of sign-in ways came in 10.4, with mysql.global_priv.
            let version: String = admin.query_first("SELECT VERSION()").await.unwrap().unwrap();
            let (major, minor) = version.split_once('.').map(|(a, b)| (a.parse::<u32>().unwrap(), b.split('.').next().unwrap().parse::<u32>().unwrap())).unwrap();
            let global_priv = (major, minor) >= (10, 4);
            if global_priv {
                admin
                    .query_drop(
                        "CREATE USER 'epw_locked'@'%' ACCOUNT LOCK;
                         CREATE USER 'epw_either'@'%' IDENTIFIED VIA unix_socket OR mysql_native_password USING '';",
                    )
                    .await
                    .unwrap();
            }
            let id = add(&env, root_cfg.clone(), root_pw.clone()).await;
            let run = check(&env, &id, None).await;
            eprintln!("MariaDB run: {}", summary(&run));
            assert_eq!(result(&run, "empty_password_account").status, Status::Findings, "{:?}", result(&run, "empty_password_account"));
            let e: Vec<(String, String)> = findings(&run, "empty_password_account")
                .iter()
                .filter_map(|f| Some((f.target.setting.clone()?, format!("{:?}", f.level))))
                .filter(|(a, _)| a.starts_with("'epw_"))
                .collect::<std::collections::BTreeSet<_>>()
                .into_iter()
                .collect();
            let mut want = vec![("'epw_local'@'localhost'".to_owned(), "Warn".to_owned()), ("'epw_nopw'@'%'".to_owned(), "Danger".to_owned())];
            if global_priv {
                want.insert(0, ("'epw_either'@'%'".to_owned(), "Danger".to_owned()));
            }
            assert_eq!(e, want, "locked accounts, roles, certificate and password accounts are not reported ({version})");
            assert!(!findings(&run, "empty_password_account").iter().any(|f| f.target.setting.as_deref() == Some("'mariadb.sys'@'localhost'")));
        },
        async {
            let mut c = mysql_async::Conn::from_url(root_url.as_str()).await.unwrap();
            c.query_drop(cleanup).await.unwrap();
        },
    )
    .await;
}

/// Each statement of a run has the server's time limit: `max_execution_time` on MySQL,
/// `max_statement_time` on MariaDB (which refuses the other, and says 1969 when the limit
/// stops a statement: a timeout, not an error). A server that takes neither: nothing is
/// checked, each check says why, and nothing is read on that connection without a limit.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn statement_time_limit_on_each_server() {
    let env = env();
    for name in ["TEST_MYSQL_ROOT_URL", "TEST_MYSQL57_URL", "TEST_MARIADB_URL"] {
        let Some((cfg, pw, _)) = mysql_from(name) else {
            skipped("statement_time_limit_on_each_server", &format!("{name} not set"));
            continue;
        };
        let id = add(&env, cfg, pw).await;
        let version = db_client_lib::health::probe_read_only(&env.state, &id, "SELECT VERSION()").await.unwrap();
        let version = format!("{:?}", version[0][0]);
        let mariadb = version.to_ascii_lowercase().contains("mariadb");
        let (var, want) = if mariadb { ("max_statement_time", 3.0) } else { ("max_execution_time", 3000.0) };
        let rows = db_client_lib::health::probe_read_only(&env.state, &id, &format!("SELECT CAST(@@SESSION.{var} AS CHAR)")).await.unwrap();
        let got: f64 = match &rows[0][0] {
            db_client_lib::value::Cell::Text(t) => t.parse().unwrap_or(-1.0),
            other => format!("{other:?}").parse().unwrap_or(-1.0),
        };
        assert_eq!(got, want, "{version}: {var} = {:?}", rows[0][0]);
        if mariadb {
            let started = Instant::now();
            let e = db_client_lib::health::probe_read_only(&env.state, &id, "SELECT SLEEP(10)").await.expect_err("stopped by the limit");
            assert!(started.elapsed() < Duration::from_secs(6), "{:?}", started.elapsed());
            assert_eq!(db_client_lib::health::reason_of(&e).0, Reason::Timeout, "{e:?}");
        }
    }

    // A server that refuses the limit (as MariaDB would MySQL's, behind something that hides
    // its version).
    let fake = fake_mysql::FakeMysql::start("10.11.9-MariaDB", |q| {
        let q = q.trim_start().to_ascii_lowercase();
        if q.starts_with("select version()") {
            Some(fake_mysql::Reply::rows(&["v", "u", "d"], &[&["10.11.9-MariaDB", "x@%", "shop"]]))
        } else if q.starts_with("set session max_statement_time") {
            Some(fake_mysql::Reply::Err(1193, "HY000", "Unknown system variable 'max_statement_time'".into()))
        } else {
            None
        }
    });
    let mut cfg = config(DbKind::Mysql);
    cfg.host = Some("127.0.0.1".into());
    cfg.port = Some(fake.port);
    cfg.user = Some("x".into());
    cfg.database = Some("shop".into());
    let id = add(&env, cfg, Some(["fake", "-pw"].concat())).await;
    let run = check(&env, &id, None).await;
    let db_checks: Vec<&CheckResult> = run.checks.iter().filter(|c| matches!(c.check.as_str(), "superuser_account" | "empty_password_account" | "no_primary_key" | "plaintext_password")).collect();
    assert!(!db_checks.is_empty(), "{:?}", run.checks);
    for c in db_checks {
        assert_eq!(c.status, Status::NotChecked, "{c:?}");
        let detail = c.detail.as_deref().unwrap_or_default();
        assert!(detail.contains("时间上限") || detail.contains("time limit"), "{c:?}");
    }
    let got = fake.got();
    let at = got.iter().position(|q| q.to_ascii_lowercase().contains("max_statement_time")).expect("the limit was asked for");
    assert!(
        got[at + 1..].iter().all(|q| !q.to_ascii_lowercase().contains("information_schema") && !q.to_ascii_lowercase().contains("mysql.")),
        "read after the limit was refused: {:?}",
        &got[at + 1..]
    );
}

// ---- MongoDB ------------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mongo_checks() {
    use mongodb::bson::{doc, Document};
    let Some(url) = var("TEST_MONGO_URL") else {
        return skipped("mongo_checks", "TEST_MONGO_URL not set");
    };
    let (uri, password) = db_client_lib::drivers::mongodb::split_uri_password(&url);
    let mut cfg = config(DbKind::Mongodb);
    cfg.uri = Some(uri);
    cfg.database = Some("n113_health".into());
    let env = env();
    let id = add(&env, cfg, password).await;
    let client = mongodb::Client::with_uri_str(&url).await.unwrap();
    let db = client.database("n113_health");
    with_cleanup(
        async {
            let users = db.collection::<Document>("users");
            let docs: Vec<Document> = PLAIN.iter().enumerate().map(|(i, p)| doc! { "i": i as i32, "password": *p, "phone": PHONES[i] }).collect();
            users.insert_many(docs).await.unwrap();
            db.collection::<Document>("hashed").insert_many((0..3).map(|i| doc! { "i": i, "password": BCRYPT })).await.unwrap();

            // The whitelist refuses writes before they reach the server.
            for cmd in [doc! { "insert": "users", "documents": [ { "x": 1 } ] }, doc! { "drop": "users" }, doc! { "aggregate": "users", "pipeline": [ { "$out": "copy" } ], "cursor": {}, "maxTimeMS": 1000 }] {
                let e = guard::mongo_run(&client, "n113_health", cmd.clone()).await.unwrap_err();
                assert!(e.code.as_deref() == Some("not_allowed") || e.message.contains("insert") || e.message.contains("drop") || e.message.contains("aggregate"), "{cmd}: {e:?}");
            }
            let counters = |s: Document| {
                let o = s.get_document("opcounters").unwrap().clone();
                ["insert", "update", "delete"].map(|k| o.get(k).map(|v| v.to_string()).unwrap_or_default())
            };
            let before = counters(client.database("admin").run_command(doc! { "serverStatus": 1 }).await.unwrap());
            let count_before = users.count_documents(doc! {}).await.unwrap();
            let run = check(&env, &id, None).await;
            let after = counters(client.database("admin").run_command(doc! { "serverStatus": 1 }).await.unwrap());
            eprintln!("MongoDB run: {}", summary(&run));
            assert_eq!(before, after, "insert/update/delete counters moved");
            assert_eq!(users.count_documents(doc! {}).await.unwrap(), count_before);
            assert!(run.complete);
            no_errors(&run);
            assert_eq!(findings(&run, "superuser_account").len(), 1, "the test user is root");
            assert!(findings(&run, "no_password").is_empty(), "authentication is on");
            assert!(col(&run, "plaintext_password", "users", "password").is_some());
            assert!(col(&run, "plaintext_password", "hashed", "password").is_none());
            let text = serde_json::to_string(&run).unwrap();
            assert!(!text.contains(PLAIN[0]) && !text.contains(PHONES[0]));
        },
        async {
            db.drop().await.unwrap();
        },
    )
    .await;
}

// ---- Redis --------------------------------------------------------------------------------

fn redis_cfg(url: &str) -> (ConnectionConfig, Option<String>) {
    use redis::IntoConnectionInfo;
    let info = url.into_connection_info().unwrap();
    let mut cfg = config(DbKind::Redis);
    let redis::ConnectionAddr::Tcp(host, port) = info.addr().clone() else { panic!("plain TCP expected") };
    cfg.host = Some(host);
    cfg.port = Some(port);
    (cfg, info.redis_settings().password().map(str::to_owned))
}

async fn commandstats(c: &mut redis::aio::MultiplexedConnection) -> Vec<String> {
    let info: String = redis::cmd("INFO").arg("commandstats").query_async(c).await.unwrap();
    // Only write commands: reads (and INFO itself) are expected to move.
    let mut v: Vec<String> = info
        .lines()
        .filter(|l| {
            ["cmdstat_set:", "cmdstat_del:", "cmdstat_config|set:", "cmdstat_flushdb:", "cmdstat_flushall:", "cmdstat_save:", "cmdstat_bgsave:", "cmdstat_acl|setuser:", "cmdstat_config|rewrite:", "cmdstat_hset:", "cmdstat_expire:"]
                .iter()
                .any(|p| l.starts_with(p))
        })
        .map(|l| l.split(",usec=").next().unwrap_or_default().to_owned())
        .collect();
    v.sort();
    v
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn redis_checks() {
    let Some(url) = var("TEST_REDIS_URL") else {
        return skipped("redis_checks", "TEST_REDIS_URL not set");
    };
    let env = env();
    let (cfg, pw) = redis_cfg(&url);
    let id = add(&env, cfg, pw).await;
    let client = redis::Client::open(url.as_str()).unwrap();
    let mut admin = client.get_multiplexed_async_connection().await.unwrap();
    for argv in [vec!["SET", "n113_k", "v"], vec!["CONFIG", "SET", "save", ""], vec!["FLUSHDB"], vec!["ACL", "SETUSER", "n113"], vec!["CONFIG", "GET", "requirepass"], vec!["ACL", "GETUSER", "someone"], vec!["KEYS", "*"]] {
        assert!(guard::redis_run(&mut admin, &argv, "default").await.is_err(), "{argv:?} must be refused");
    }
    let before = commandstats(&mut admin).await;
    let run = check(&env, &id, None).await;
    let after = commandstats(&mut admin).await;
    eprintln!("Redis run: {}", summary(&run));
    assert_eq!(before, after, "write commands ran");
    assert!(run.complete);
    no_errors(&run);
    assert_eq!(findings(&run, "no_password").len(), 1, "the test Redis has no password");
    assert!(findings(&run, "public_exposed").is_empty(), "localhost");
    assert_eq!(findings(&run, "superuser_account").len(), 1, "the default user may do everything");
    assert_eq!(result(&run, "redis_no_persistence").status, Status::Ok, "the image saves RDB snapshots");

    if let Some(url) = var("TEST_REDIS_ACLFILE_URL") {
        let (cfg, pw) = redis_cfg(&url);
        let id = add(&env, cfg, pw).await;
        let run = check(&env, &id, None).await;
        eprintln!("Redis (password, no save) run: {}", summary(&run));
        assert!(findings(&run, "no_password").is_empty());
        let f = findings(&run, "redis_no_persistence");
        assert_eq!(f.len(), 1, "--save \"\" and no AOF");
        assert_eq!(f[0].level, Level::Danger);
        assert!(!serde_json::to_string(&run).unwrap().contains("dbclient"), "the password");
    } else {
        skipped("redis_checks (password part)", "TEST_REDIS_ACLFILE_URL not set");
    }
}

// ---- SQLite -------------------------------------------------------------------------------

fn sample_sqlite() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../examples/sample.sqlite")
}

fn file_hash(p: &Path) -> Vec<u8> {
    std::fs::read(p).unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sqlite_checks() {
    let env = env();
    let dir = scratch("sqlite");
    // The sample database, copied (never the original).
    let copy = dir.join("sample.sqlite");
    std::fs::copy(sample_sqlite(), &copy).unwrap();
    let before = file_hash(&copy);
    let mut cfg = config(DbKind::Sqlite);
    cfg.file_path = Some(copy.to_string_lossy().into_owned());
    let id = add(&env, cfg, None).await;
    let run = check(&env, &id, None).await;
    eprintln!("sample.sqlite run: {}", summary(&run));
    assert!(run.complete);
    no_errors(&run);
    assert!(run.duration_ms < 5_000);
    assert_eq!(file_hash(&copy), before, "the file changed");
    assert!(!dir.join("sample.sqlite-wal").exists() || std::fs::metadata(dir.join("sample.sqlite-wal")).unwrap().len() == 0);

    // A project database in a public folder, with the cases.
    let project = dir.join("site");
    std::fs::create_dir_all(project.join("public")).unwrap();
    let db = project.join("public/app.db");
    {
        let c = rusqlite::Connection::open(&db).unwrap();
        c.execute_batch(&format!(
            "CREATE TABLE n113_parent (id INTEGER PRIMARY KEY);
             CREATE TABLE n113_child (id INTEGER PRIMARY KEY, parent_id INTEGER REFERENCES n113_parent(id));
             CREATE TABLE n113_nopk (a, b);
             CREATE TABLE n113_users (id INTEGER PRIMARY KEY, password TEXT, phone TEXT);
             CREATE TABLE n113_hashed (id INTEGER PRIMARY KEY, password TEXT);
             INSERT INTO n113_parent VALUES (1);
             WITH RECURSIVE g(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM g WHERE i < 1500) INSERT INTO n113_child SELECT i, 1 FROM g;
             INSERT INTO n113_users VALUES (1, '{}', '{}'), (2, '{}', '{}');
             INSERT INTO n113_hashed VALUES (1, '{BCRYPT}');",
            PLAIN[0], PHONES[0], PLAIN[1], PHONES[1]
        ))
        .unwrap();
    }
    let before = file_hash(&db);
    let mut cfg = config(DbKind::Sqlite);
    cfg.file_path = Some(db.to_string_lossy().into_owned());
    let id = add(&env, cfg, None).await;
    let ctx = ProjectCtx { root: project.clone(), source: ".env:DATABASE_URL".into(), production: false, migrations: vec![] };
    let run = check(&env, &id, Some(ctx)).await;
    eprintln!("project SQLite run: {}", summary(&run));
    assert_eq!(file_hash(&db), before);
    no_errors(&run);
    assert!(on(&run, "no_primary_key", "n113_nopk").is_some());
    assert!(on(&run, "fk_without_index", "n113_child").is_some());
    assert_eq!(findings(&run, "sqlite_foreign_keys_off").len(), 1);
    assert_eq!(findings(&run, "sqlite_public_dir").len(), 1);
    assert!(col(&run, "plaintext_password", "n113_users", "password").is_some());
    assert!(col(&run, "plaintext_password", "n113_hashed", "password").is_none());
    assert!(!serde_json::to_string(&run).unwrap().contains(PLAIN[0]));
    let _ = std::fs::remove_dir_all(&dir);
}

// ---- stopping -----------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stopping_marks_the_rest_not_checked() {
    let env = env();
    let dir = scratch("stop");
    let copy = dir.join("sample.sqlite");
    std::fs::copy(sample_sqlite(), &copy).unwrap();
    let mut cfg = config(DbKind::Sqlite);
    cfg.file_path = Some(copy.to_string_lossy().into_owned());
    let id = add(&env, cfg, None).await;
    let run = run_in(&env.state, None, &id, None, &AtomicBool::new(true), &|_| {}).await.unwrap();
    assert!(!run.complete);
    assert!(run.checks.iter().all(|c| c.status != Status::Ok), "nothing counts as OK after 停止");
    assert!(run.checks.iter().any(|c| c.reason == Some(Reason::Stopped)));
    let _ = std::fs::remove_dir_all(&dir);
}
