//! Users and privileges (1.5.0) against real servers, through the functions the commands call
//! (`commands::users::*_in`). For each database: create a user (and a role), grant, change the
//! password, revoke, drop, and in between really log in as the new user to see that the
//! privileges work (and the old password does not). Also: what the page shows when the
//! current account may not see or change users, and that passwords never reach the plan
//! text, the history or error messages.
//!
//! - PostgreSQL: `TEST_PG_URL` (a superuser). Creates roles `ut_<random>_…`, a schema and a
//!   database `ut_<random>_db` (grants in another database).
//! - MySQL: `TEST_MYSQL_ROOT_URL` for the full run (database `ut_<random>`, accounts
//!   `ut_<random>_…`); `TEST_MYSQL_URL` (the unprivileged user) for the notices.
//! - MongoDB: `TEST_MONGO_URL` (root). Database `dbclient_users_<random>` with its users / roles.
//! - Redis: `TEST_REDIS_URL` (single server), `TEST_REDIS_CLUSTER` (every node gets the user),
//!   `TEST_REDIS_SENTINEL` (the master and its replica, 1.6.1: ACLs are not replicated; a paused
//!   replica is reported as failed), `TEST_REDIS_ACLFILE_URL` (a server with an ACL
//!   file: the apply result says so and `ACL SAVE` writes the user there). ACL users `ut_<random>`.
//!
//! Everything created is dropped at the end, also when an assertion fails.
//!
//! Performance (ignored by default, release): `USERS_PERF=1 cargo test --release --test users
//! -- --ignored --nocapture perf` creates 500 roles and 5000 tables (PostgreSQL, MySQL with the
//! root URL) and prints how long the user list and the matrix take.

use std::panic::AssertUnwindSafe;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use futures_util::FutureExt;

use db_client_lib::commands::users::{
    acl_save_in, apply_in, catalog_in, close_in, columns_in, drop_check_in, dry_run_in, effective_in, list_in,
    open_in, plan_in, UserPages,
};
use db_client_lib::drivers::{AnyConnection, DbKind};
use db_client_lib::error::DbResult;
use db_client_lib::ssh::known_hosts::KnownHosts;
use db_client_lib::ssh::SshEnv;
use db_client_lib::state::AppState;
use db_client_lib::store::config::{
    ConfigStore, ConnectionConfig, Environment, RedisMode, RedisTopology, SslMode,
};
use db_client_lib::store::favorites::Favorites;
use db_client_lib::store::history::{History, HistoryQuery};
use db_client_lib::store::secrets::Secrets;
use db_client_lib::store::settings::Settings;
use db_client_lib::users::{
    Attrs, Change, MongoPrivilege, ObjKind, ObjectRef, PrincipalKey, PrincipalKind, StepStatus,
    ViaKind,
};

struct Env {
    state: AppState,
    pages: UserPages,
    dir: PathBuf,
}

impl Drop for Env {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn env() -> Env {
    let dir = std::env::temp_dir().join(format!("dbclient-users-{}", uuid::Uuid::new_v4()));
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
        pages: UserPages::default(),
        dir,
    }
}

fn config(kind: DbKind) -> ConnectionConfig {
    ConnectionConfig {
        id: String::new(),
        name: format!("{kind:?} users test"),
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

fn suffix() -> String {
    uuid::Uuid::new_v4().simple().to_string()[..8].to_owned()
}

/// Passwords with characters that need quoting.
fn password() -> String {
    format!("Pw'{}\"x", uuid::Uuid::new_v4().simple())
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

async fn add(env: &Env, cfg: ConnectionConfig, pw: Option<String>) -> String {
    let id = env.state.store.upsert(cfg).await.unwrap().id;
    if let Some(pw) = pw {
        env.state.remember_password(&id, pw).await;
    }
    id
}

/// Logs in with a profile of its own (nothing cached from earlier attempts).
async fn login(env: &Env, mut cfg: ConnectionConfig, pw: &str, database: Option<&str>) -> DbResult<AnyConnection> {
    cfg.name = format!("login {}", suffix());
    let id = add(env, cfg, Some(pw.to_owned())).await;
    env.state.open_dedicated(&id, database).await
}

async fn sql(conn: &AnyConnection, s: &str) -> DbResult<()> {
    conn.relational().unwrap().execute(s, 10).await.map(|_| ())
}

fn ok_steps(o: &db_client_lib::users::ApplyOutcome) {
    assert!(
        o.ok && o.steps.iter().all(|s| s.status == StepStatus::Done),
        "{:#?}",
        o.steps
    );
}

/// No history entry contains any of `secrets`.
fn history_clean(env: &Env, secrets: &[&str]) -> usize {
    let entries = env
        .state
        .history
        .list(&HistoryQuery {
            limit: Some(500),
            ..Default::default()
        })
        .unwrap();
    for e in &entries {
        for s in secrets {
            assert!(!e.statement.contains(s), "password in history: {}", e.statement);
            assert!(!e.error.as_deref().unwrap_or("").contains(s), "password in history error");
        }
    }
    entries.len()
}

async fn settle() {
    // History writes happen on a blocking thread.
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
}

// ---- PostgreSQL ---------------------------------------------------------------------------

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

fn pkey(n: &str) -> PrincipalKey {
    PrincipalKey::named(n)
}

fn obj(kind: ObjKind, db: &str, schema: Option<&str>, name: &str) -> ObjectRef {
    ObjectRef {
        kind: Some(kind),
        database: Some(db.into()),
        schema: schema.map(str::to_owned),
        name: Some(name.into()),
        detail: None,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn postgres_users_grants_and_login() {
    let Some((cfg, admin_pw)) = pg_from_env() else {
        eprintln!("TEST_PG_URL not set; skipping");
        return;
    };
    let env = env();
    let id = add(&env, cfg.clone(), admin_pw.clone()).await;
    let s = suffix();
    let (app, reader, low) = (format!("ut_{s}_app"), format!("ut_{s}_reader"), format!("ut_{s}_low"));
    let schema = format!("ut_{s}");
    let other_db = format!("ut_{s}_db");
    let main_db = cfg.database.clone().unwrap();
    let admin_user = cfg.user.clone().unwrap();
    let admin = env.state.open_dedicated(&id, None).await.unwrap();
    let (pw1, pw2, low_pw) = (password(), password(), password());

    with_cleanup(
        async {
            sql(&admin, &format!("CREATE SCHEMA {schema}")).await.unwrap();
            sql(&admin, &format!("CREATE TABLE {schema}.items (id int PRIMARY KEY, name text, secret text)")).await.unwrap();
            sql(&admin, &format!("INSERT INTO {schema}.items VALUES (1, 'a', 's')")).await.unwrap();
            sql(&admin, &format!("CREATE FUNCTION {schema}.twice(x integer) RETURNS integer LANGUAGE sql AS 'SELECT x * 2'")).await.unwrap();
            sql(&admin, &format!("REVOKE EXECUTE ON FUNCTION {schema}.twice(integer) FROM PUBLIC")).await.unwrap();
            sql(&admin, &format!("CREATE DATABASE {other_db}")).await.unwrap();
            let other = env.state.open_dedicated(&id, Some(&other_db)).await.unwrap();
            sql(&other, "CREATE TABLE remote_t (n int)").await.unwrap();
            sql(&other, "INSERT INTO remote_t VALUES (42)").await.unwrap();
            let _ = other.base().close().await;

            let page = open_in(&env.state, &env.pages, &id).await.unwrap().id;
            let list = list_in(&env.state, &env.pages, &page).await.unwrap();
            assert!(list.caps.can_manage && list.caps.roles);
            assert!(list.principals.iter().any(|p| p.id == admin_user && p.attrs.superuser == Some(true)));
            assert!(list.principals.iter().any(|p| p.id == "pg_read_all_data" && p.system));

            // Create, grant (role membership, schema, table, column, function, another
            // database, default privileges).
            let changes = vec![
                Change::Create { key: pkey(&reader), role: true, attrs: Attrs::default(), password: None, roles: vec![], privileges: vec![] },
                Change::Create {
                    key: pkey(&app),
                    role: false,
                    attrs: Attrs { conn_limit: Some(5), valid_until: Some("2099-01-01".into()), ..Default::default() },
                    password: Some(pw1.clone()),
                    roles: vec![],
                    privileges: vec![],
                },
                Change::GrantRole { key: pkey(&app), role: pkey(&reader), admin: false, to_role: false },
                Change::Grant { key: pkey(&reader), object: obj(ObjKind::Schema, &main_db, Some(&schema), &schema), privileges: vec!["USAGE".into()], columns: vec![], grant_option: false },
                Change::Grant { key: pkey(&reader), object: obj(ObjKind::Table, &main_db, Some(&schema), "items"), privileges: vec!["SELECT".into()], columns: vec![], grant_option: true },
                Change::Grant { key: pkey(&app), object: obj(ObjKind::Column, &main_db, Some(&schema), "items"), privileges: vec!["UPDATE".into()], columns: vec!["name".into()], grant_option: false },
                Change::Grant { key: pkey(&app), object: ObjectRef { detail: Some("x integer".into()), ..obj(ObjKind::Function, &main_db, Some(&schema), "twice") }, privileges: vec!["EXECUTE".into()], columns: vec![], grant_option: false },
                Change::Grant { key: pkey(&app), object: obj(ObjKind::Table, &other_db, Some("public"), "remote_t"), privileges: vec!["SELECT".into()], columns: vec![], grant_option: false },
                Change::DefaultPrivileges { key: pkey(&reader), grant: true, database: Some(main_db.clone()), creator: admin_user.clone(), schema: Some(schema.clone()), object_type: "TABLES".into(), privileges: vec!["SELECT".into()], grant_option: false },
            ];
            let plan = plan_in(&env.pages, &page, &changes).await.unwrap();
            assert!(plan.errors.is_empty(), "{:?}", plan.errors);
            let shown: String = plan.statements.iter().map(|s| s.text.clone()).collect::<Vec<_>>().join("\n");
            assert!(shown.contains("PASSWORD '***'") && !shown.contains(&pw1), "{shown}");
            assert!(plan.statements.iter().any(|s| s.database.as_deref() == Some(other_db.as_str())));
            let started = Instant::now();
            let out = apply_in(&env.state, &env.pages, &page, &changes).await.unwrap();
            ok_steps(&out);
            eprintln!("PostgreSQL: {} statements in {:?}", out.steps.len(), started.elapsed());

            let list = list_in(&env.state, &env.pages, &page).await.unwrap();
            let p = list.principals.iter().find(|p| p.id == app).unwrap();
            assert_eq!(p.kind, PrincipalKind::User);
            assert_eq!(p.attrs.conn_limit, Some(5));
            assert!(list.principals.iter().any(|p| p.id == reader && p.kind == PrincipalKind::Role));
            assert!(list.memberships.iter().any(|m| m.member == app && m.role == reader));
            let cat = catalog_in(&env.state, &env.pages, &page, Some(&main_db)).await.unwrap();
            let items = cat.objects.iter().find(|o| o.obj.schema.as_deref() == Some(schema.as_str()) && o.obj.name.as_deref() == Some("items")).unwrap();
            let r = items.acl.iter().find(|a| a.grantee == reader).unwrap();
            assert_eq!((r.privs.clone(), r.grantable.clone()), (vec!["SELECT".to_owned()], vec!["SELECT".to_owned()]));
            assert!(items.columns.iter().any(|c| c.name == "name" && c.acl.iter().any(|a| a.grantee == app)));
            assert!(cat.default_acls.iter().any(|d| d.creator == admin_user && d.acl.iter().any(|a| a.grantee == reader)));
            let cols = columns_in(&env.state, &env.pages, &page, &main_db, Some(&schema), "items").await.unwrap();
            assert_eq!(cols, vec!["id", "name", "secret"]);
            let other_cat = catalog_in(&env.state, &env.pages, &page, Some(&other_db)).await.unwrap();
            assert!(other_cat.objects.iter().any(|o| o.obj.name.as_deref() == Some("remote_t") && o.acl.iter().any(|a| a.grantee == app)));

            // Effective: SELECT through the role, the column UPDATE directly.
            let eff = effective_in(&env.state, &env.pages, &page, &app, Some(&main_db)).await.unwrap();
            let sel = eff.rows.iter().find(|r| r.object.name.as_deref() == Some("items") && r.object.kind() == ObjKind::Table && r.privilege == "SELECT").expect("SELECT on items");
            assert_eq!(sel.via[0].kind, ViaKind::Role);
            assert_eq!(sel.via[0].role.as_deref(), Some(reader.as_str()));
            assert!(eff.rows.iter().any(|r| r.object.kind() == ObjKind::Column && r.object.detail.as_deref() == Some("name") && r.privilege == "UPDATE" && r.via[0].kind == ViaKind::Direct));
            // The server agrees.
            let check = env.state.open_dedicated(&id, None).await.unwrap();
            let rows = check.relational().unwrap().execute(&format!("SELECT has_table_privilege('{app}', '{schema}.items', 'SELECT')::text, has_table_privilege('{app}', '{schema}.items', 'INSERT')::text"), 1).await.unwrap();
            assert_eq!(format!("{:?}", rows[0].rows[0]), format!("{:?}", vec![db_client_lib::value::Cell::text("true"), db_client_lib::value::Cell::text("false")]));
            let _ = check.base().close().await;

            // Log in as the new user.
            let mut as_app = cfg.clone();
            as_app.user = Some(app.clone());
            let c = login(&env, as_app.clone(), &pw1, None).await.expect("login with the new password");
            sql(&c, &format!("SELECT * FROM {schema}.items")).await.expect("SELECT through the role");
            sql(&c, &format!("UPDATE {schema}.items SET name = 'b'")).await.expect("column UPDATE");
            let e = sql(&c, &format!("UPDATE {schema}.items SET secret = 'x'")).await.unwrap_err();
            assert!(e.message.contains("permission denied"), "{e:?}");
            assert!(sql(&c, &format!("INSERT INTO {schema}.items VALUES (2, 'x', 'y')")).await.is_err());
            sql(&c, &format!("SELECT {schema}.twice(2)")).await.expect("EXECUTE");
            // Default privileges: a table made later is readable through the role.
            sql(&admin, &format!("CREATE TABLE {schema}.later (n int)")).await.unwrap();
            sql(&c, &format!("SELECT * FROM {schema}.later")).await.expect("default privileges");
            let _ = c.base().close().await;
            let c = login(&env, as_app.clone(), &pw1, Some(&other_db)).await.expect("CONNECT to the other database");
            sql(&c, "SELECT * FROM remote_t").await.expect("grant in the other database");
            let _ = c.base().close().await;

            // New password: the old one stops working.
            let out = apply_in(&env.state, &env.pages, &page, &[Change::Password { key: pkey(&app), password: Some(pw2.clone()) }]).await.unwrap();
            ok_steps(&out);
            assert!(out.steps[0].text.contains("'***'"));
            assert!(login(&env, as_app.clone(), &pw1, None).await.is_err(), "old password still works");
            let c = login(&env, as_app.clone(), &pw2, None).await.expect("new password");

            // Revoke: the role loses SELECT, so does the user.
            let out = apply_in(&env.state, &env.pages, &page, &[Change::Revoke { key: pkey(&reader), object: obj(ObjKind::Table, &main_db, Some(&schema), "items"), privileges: vec!["SELECT".into()], columns: vec![], grant_option_only: false }]).await.unwrap();
            ok_steps(&out);
            let e = sql(&c, &format!("SELECT * FROM {schema}.items")).await.unwrap_err();
            assert!(e.message.contains("permission denied"), "{e:?}");
            let _ = c.base().close().await;

            // A failing statement in a transaction: everything of that run rolled back.
            let out = apply_in(&env.state, &env.pages, &page, &[
                Change::Alter { key: pkey(&app), attrs: Attrs { conn_limit: Some(7), ..Default::default() } },
                Change::GrantRole { key: pkey(&app), role: pkey(&format!("ut_{s}_missing")), admin: false, to_role: false },
            ]).await.unwrap();
            assert!(!out.ok);
            assert_eq!(out.steps[0].status, StepStatus::RolledBack);
            assert_eq!(out.steps[1].status, StepStatus::Failed);
            let list = list_in(&env.state, &env.pages, &page).await.unwrap();
            assert_eq!(list.principals.iter().find(|p| p.id == app).unwrap().attrs.conn_limit, Some(5));

            // Dropping: what it would do, then reassign / drop owned in each database.
            sql(&admin, &format!("ALTER TABLE {schema}.later OWNER TO {reader}")).await.unwrap();
            let check = drop_check_in(&env.pages, &page, &pkey(&reader), true).await.unwrap();
            assert!(check.owns_objects, "{check:?}");
            assert!(check.facts.iter().any(|f| f.contains("拥有")), "{:?}", check.facts);
            // Without moving anything first, DROP ROLE fails with a hint.
            let out = apply_in(&env.state, &env.pages, &page, &[Change::Drop { key: pkey(&reader), role: true, reassign_to: None, drop_owned: false }]).await.unwrap();
            assert!(!out.ok);
            let err = out.steps.iter().find_map(|s| s.error.clone()).unwrap();
            assert!(err.hint.as_deref().unwrap_or("").contains("转给"), "{err:?}");
            let out = apply_in(&env.state, &env.pages, &page, &[
                Change::Drop { key: pkey(&reader), role: true, reassign_to: Some(admin_user.clone()), drop_owned: true },
                Change::Drop { key: pkey(&app), role: false, reassign_to: Some(admin_user.clone()), drop_owned: true },
            ]).await.unwrap();
            ok_steps(&out);
            assert!(out.steps.iter().any(|s| s.database.as_deref() == Some(other_db.as_str())), "DROP OWNED in the other database too: {:#?}", out.steps);
            let list = list_in(&env.state, &env.pages, &page).await.unwrap();
            assert!(!list.principals.iter().any(|p| p.id == app || p.id == reader));
            assert!(login(&env, as_app.clone(), &pw2, None).await.is_err());

            // An account that may not manage roles: notices, not errors.
            sql(&admin, &format!("CREATE ROLE {low} LOGIN PASSWORD '{}'", low_pw.replace('\'', "''"))).await.unwrap();
            let mut as_low = cfg.clone();
            as_low.user = Some(low.clone());
            as_low.name = "low".into();
            let low_id = add(&env, as_low, Some(low_pw.clone())).await;
            let lpage = open_in(&env.state, &env.pages, &low_id).await.unwrap().id;
            let l = list_in(&env.state, &env.pages, &lpage).await.unwrap();
            assert!(!l.caps.can_manage);
            assert!(l.notices.iter().any(|n| n.hint.as_deref().unwrap_or("").contains("CREATEROLE")), "{:?}", l.notices);
            let pw_low_try = password();
            let out = apply_in(&env.state, &env.pages, &lpage, &[Change::Create { key: pkey(&format!("ut_{s}_nope")), role: false, attrs: Attrs::default(), password: Some(pw_low_try.clone()), roles: vec![], privileges: vec![] }]).await.unwrap();
            assert!(!out.ok);
            let err = out.steps[0].error.clone().unwrap();
            assert!(err.message.contains("permission denied") && err.hint.is_some(), "{err:?}");
            assert!(!format!("{err:?}").contains(&pw_low_try));
            close_in(&env.pages, &lpage).await;
            env.state.disconnect(&low_id).await;

            settle().await;
            let n = history_clean(&env, &[&pw1, &pw2, &pw_low_try]);
            assert!(n >= 10, "statements recorded: {n}");
            close_in(&env.pages, &page).await;
        },
        async {
            let c = env.state.open_dedicated(&id, None).await.unwrap();
            for r in [&app, &reader, &low] {
                let _ = sql(&c, &format!("SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE usename = '{r}'")).await;
            }
            let _ = sql(&c, &format!("SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE datname = '{other_db}'")).await;
            let _ = sql(&c, &format!("DROP DATABASE IF EXISTS {other_db}")).await;
            let _ = sql(&c, &format!("DROP SCHEMA IF EXISTS {schema} CASCADE")).await;
            for r in [&app, &reader, &low] {
                let _ = sql(&c, &format!("DROP OWNED BY {r}")).await;
                let _ = sql(&c, &format!("DROP ROLE IF EXISTS {r}")).await;
            }
            let _ = c.base().close().await;
            let _ = admin.base().close().await;
            env.state.disconnect(&id).await;
        },
    )
    .await;
}

// ---- MySQL --------------------------------------------------------------------------------

/// 1.6.1: renaming a role (it keeps its privileges and its SCRAM password; an MD5 password is
/// flagged before it is lost; the logged-in role is refused), and a schema's functions /
/// procedures granted in one statement that reaches exactly the matrix's rows.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn postgres_rename_and_bulk_routines() {
    let Some((cfg, admin_pw)) = pg_from_env() else {
        eprintln!("TEST_PG_URL not set; skipping");
        return;
    };
    let env = env();
    let id = add(&env, cfg.clone(), admin_pw.clone()).await;
    let s = suffix();
    let (app, renamed, md5) = (format!("ut_{s}_a"), format!("ut_{s}_b"), format!("ut_{s}_m"));
    let schema = format!("ut_{s}");
    let main_db = cfg.database.clone().unwrap();
    let admin_user = cfg.user.clone().unwrap();
    let admin = env.state.open_dedicated(&id, None).await.unwrap();
    let pw = password();

    with_cleanup(
        async {
            sql(&admin, &format!("CREATE SCHEMA {schema}")).await.unwrap();
            sql(&admin, &format!("CREATE TABLE {schema}.items (id int PRIMARY KEY)")).await.unwrap();
            sql(&admin, &format!("INSERT INTO {schema}.items VALUES (7)")).await.unwrap();
            for f in [
                format!("CREATE FUNCTION {schema}.f(x integer) RETURNS integer LANGUAGE sql AS 'SELECT x'"),
                format!("CREATE FUNCTION {schema}.f(x text) RETURNS text LANGUAGE sql AS 'SELECT x'"),
                format!("CREATE PROCEDURE {schema}.p() LANGUAGE sql AS 'SELECT 1'"),
            ] {
                sql(&admin, &f).await.unwrap();
            }
            sql(&admin, &format!("REVOKE EXECUTE ON ALL FUNCTIONS IN SCHEMA {schema} FROM PUBLIC")).await.unwrap();
            sql(&admin, &format!("REVOKE EXECUTE ON ALL PROCEDURES IN SCHEMA {schema} FROM PUBLIC")).await.unwrap();
            let page = open_in(&env.state, &env.pages, &id).await.unwrap().id;
            ok_steps(&apply_in(&env.state, &env.pages, &page, &[
                Change::Create { key: pkey(&app), role: false, attrs: Attrs::default(), password: Some(pw.clone()), roles: vec![], privileges: vec![] },
                Change::Grant { key: pkey(&app), object: obj(ObjKind::Schema, &main_db, Some(&schema), &schema), privileges: vec!["USAGE".into()], columns: vec![], grant_option: false },
                Change::Grant { key: pkey(&app), object: obj(ObjKind::Table, &main_db, Some(&schema), "items"), privileges: vec!["SELECT".into()], columns: vec![], grant_option: false },
            ]).await.unwrap());

            // ALL FUNCTIONS: both overloads of f, not the procedure.
            let bulk = |kind: ObjKind| ObjectRef { kind: Some(kind), database: Some(main_db.clone()), schema: Some(schema.clone()), name: None, detail: None };
            let grant_fns = vec![Change::Grant { key: pkey(&app), object: bulk(ObjKind::AllFunctions), privileges: vec!["EXECUTE".into()], columns: vec![], grant_option: false }];
            let plan = plan_in(&env.pages, &page, &grant_fns).await.unwrap();
            assert_eq!(plan.statements[0].text, format!(r#"GRANT EXECUTE ON ALL FUNCTIONS IN SCHEMA "{schema}" TO "{app}""#));
            ok_steps(&apply_in(&env.state, &env.pages, &page, &grant_fns).await.unwrap());
            let has = |cat: &db_client_lib::users::ObjectCatalog, kind: ObjKind| -> Vec<bool> {
                cat.objects
                    .iter()
                    .filter(|o| o.obj.kind() == kind && o.obj.schema.as_deref() == Some(schema.as_str()))
                    .map(|o| o.acl.iter().any(|a| a.grantee == app && a.privs.contains(&"EXECUTE".to_owned())))
                    .collect()
            };
            let cat = catalog_in(&env.state, &env.pages, &page, Some(&main_db)).await.unwrap();
            assert_eq!(has(&cat, ObjKind::Function), vec![true, true]);
            assert_eq!(has(&cat, ObjKind::Procedure), vec![false]);
            assert!(!cat.unlisted_routines.iter().any(|u| u.schema == schema));
            // ALL PROCEDURES on its own; then revoke ALL FUNCTIONS leaves the procedure.
            ok_steps(&apply_in(&env.state, &env.pages, &page, &[
                Change::Grant { key: pkey(&app), object: bulk(ObjKind::AllProcedures), privileges: vec!["EXECUTE".into()], columns: vec![], grant_option: false },
                Change::Revoke { key: pkey(&app), object: bulk(ObjKind::AllFunctions), privileges: vec!["EXECUTE".into()], columns: vec![], grant_option_only: false },
            ]).await.unwrap());
            let cat = catalog_in(&env.state, &env.pages, &page, Some(&main_db)).await.unwrap();
            assert_eq!(has(&cat, ObjKind::Function), vec![false, false]);
            assert_eq!(has(&cat, ObjKind::Procedure), vec![true]);
            // An extension's functions are not listed: the catalog says so, so the page does not merge.
            if sql(&admin, &format!("CREATE EXTENSION IF NOT EXISTS citext SCHEMA {schema}")).await.is_ok() {
                let cat = catalog_in(&env.state, &env.pages, &page, Some(&main_db)).await.unwrap();
                let u = cat.unlisted_routines.iter().find(|u| u.schema == schema).expect("citext functions");
                assert!(u.functions > 0 && u.procedures == 0, "{u:?}");
                assert_eq!(has(&cat, ObjKind::Function).len(), 2);
                sql(&admin, "DROP EXTENSION citext").await.unwrap();
            }

            // Rename: SCRAM password and privileges stay; the new name logs in, the old does not.
            let rename = vec![Change::Rename { key: pkey(&app), to: pkey(&renamed) }];
            let plan = plan_in(&env.pages, &page, &rename).await.unwrap();
            assert!(plan.errors.is_empty(), "{:?}", plan.errors);
            assert_eq!(plan.statements[0].text, format!(r#"ALTER ROLE "{app}" RENAME TO "{renamed}""#));
            assert!(plan.statements[0].danger.is_none(), "SCRAM: nothing lost");
            ok_steps(&apply_in(&env.state, &env.pages, &page, &rename).await.unwrap());
            let mut as_new = cfg.clone();
            as_new.user = Some(renamed.clone());
            let c = login(&env, as_new, &pw, None).await.expect("login with the new name");
            let r = c.relational().unwrap().execute(&format!("SELECT id FROM {schema}.items"), 10).await.expect("SELECT still granted");
            assert_eq!(r[0].rows.len(), 1);
            c.relational().unwrap().execute(&format!("CALL {schema}.p()"), 10).await.expect("EXECUTE on the procedure still granted");
            let _ = c.base().close().await;
            let mut as_old = cfg.clone();
            as_old.user = Some(app.clone());
            assert!(login(&env, as_old, &pw, None).await.is_err(), "the old name is gone");

            // MD5: flagged as dangerous in the preview, and really cleared.
            sql(&admin, "SET password_encryption = 'md5'").await.unwrap();
            sql(&admin, &format!("CREATE ROLE {md5} LOGIN PASSWORD 'md5-pw-123'")).await.unwrap();
            sql(&admin, "RESET password_encryption").await.unwrap();
            let rename_md5 = vec![Change::Rename { key: pkey(&md5), to: pkey(&format!("{md5}2")) }];
            let plan = plan_in(&env.pages, &page, &rename_md5).await.unwrap();
            assert!(plan.statements[0].danger.as_deref().unwrap_or("").contains("MD5"), "{plan:?}");
            assert!(plan.notes.iter().any(|n| n.contains("清掉这个密码")));
            ok_steps(&apply_in(&env.state, &env.pages, &page, &rename_md5).await.unwrap());
            let r = admin.relational().unwrap().execute(&format!("SELECT coalesce(rolpassword, 'cleared') FROM pg_authid WHERE rolname = '{md5}2'"), 10).await.unwrap();
            assert!(format!("{:?}", r[0].rows[0][0]).contains("cleared"), "{:?}", r[0].rows);

            // The logged-in role cannot be renamed.
            let plan = plan_in(&env.pages, &page, &[Change::Rename { key: pkey(&admin_user), to: pkey(&format!("{s}_x")) }]).await.unwrap();
            assert_eq!(plan.errors.len(), 1, "{plan:?}");
            settle().await;
            history_clean(&env, &[&pw]);
            close_in(&env.pages, &page).await;
        },
        async {
            let _ = sql(&admin, &format!("DROP SCHEMA IF EXISTS {schema} CASCADE")).await;
            for r in [app.clone(), renamed.clone(), md5.clone(), format!("{md5}2")] {
                let _ = sql(&admin, &format!("DROP ROLE IF EXISTS {r}")).await;
            }
            let _ = admin.base().close().await;
            env.state.disconnect(&id).await;
        },
    )
    .await;
}

/// 1.6.1: RENAME USER with a new name and host keeps the privileges and the password.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mysql_rename_keeps_privileges() {
    let Some((cfg, root_pw)) = mysql_from("TEST_MYSQL_ROOT_URL") else {
        eprintln!("TEST_MYSQL_ROOT_URL not set; skipping");
        return;
    };
    let env = env();
    let id = add(&env, cfg.clone(), root_pw).await;
    let s = suffix();
    let db = format!("ut_{s}");
    let (app, renamed) = (format!("ut_{s}_a"), format!("ut_{s}_b"));
    let admin = env.state.open_dedicated(&id, None).await.unwrap();
    let pw = password();
    with_cleanup(
        async {
            sql(&admin, &format!("CREATE DATABASE {db}")).await.unwrap();
            sql(&admin, &format!("CREATE TABLE {db}.items (id int PRIMARY KEY)")).await.unwrap();
            sql(&admin, &format!("INSERT INTO {db}.items VALUES (7)")).await.unwrap();
            let page = open_in(&env.state, &env.pages, &id).await.unwrap().id;
            let old = PrincipalKey::at_host(&app, "localhost");
            ok_steps(&apply_in(&env.state, &env.pages, &page, &[
                Change::Create { key: old.clone(), role: false, attrs: Attrs::default(), password: Some(pw.clone()), roles: vec![], privileges: vec![] },
                Change::Grant { key: old.clone(), object: obj(ObjKind::Table, &db, None, "items"), privileges: vec!["SELECT".into()], columns: vec![], grant_option: false },
            ]).await.unwrap());
            // Name and host change; the Mac reaches the container from a bridge address, so '%'.
            let to = PrincipalKey::at_host(&renamed, "%");
            let rename = vec![Change::Rename { key: old.clone(), to: to.clone() }];
            let plan = plan_in(&env.pages, &page, &rename).await.unwrap();
            assert!(plan.errors.is_empty(), "{:?}", plan.errors);
            assert_eq!(plan.statements[0].text, format!("RENAME USER '{app}'@'localhost' TO '{renamed}'@'%'"));
            assert!(plan.statements[0].danger.is_none(), "not the logged-in account");
            ok_steps(&apply_in(&env.state, &env.pages, &page, &rename).await.unwrap());
            let list = list_in(&env.state, &env.pages, &page).await.unwrap();
            assert!(list.principals.iter().any(|p| p.id == to.id()));
            assert!(!list.principals.iter().any(|p| p.id == old.id()));
            let mut as_new = cfg.clone();
            as_new.user = Some(renamed.clone());
            let c = login(&env, as_new, &pw, Some(&db)).await.expect("login with the new name");
            let r = c.relational().unwrap().execute("SELECT id FROM items", 10).await.expect("SELECT still granted");
            assert_eq!(r[0].rows.len(), 1);
            let _ = c.base().close().await;
            // The logged-in account: flagged, with what breaks.
            let me = list.caps.current_user.clone().unwrap();
            let (n, h) = me.split_once('@').unwrap();
            let plan = plan_in(&env.pages, &page, &[Change::Rename { key: PrincipalKey::at_host(n, h), to: PrincipalKey::at_host(format!("{n}_x"), h) }]).await.unwrap();
            assert!(plan.statements[0].danger.is_some(), "{plan:?}");
            assert!(plan.notes.iter().any(|x| x.contains("登不上")));
            settle().await;
            history_clean(&env, &[&pw]);
            close_in(&env.pages, &page).await;
        },
        async {
            let _ = sql(&admin, &format!("DROP USER IF EXISTS '{app}'@'localhost'")).await;
            let _ = sql(&admin, &format!("DROP USER IF EXISTS '{renamed}'@'%'")).await;
            let _ = sql(&admin, &format!("DROP DATABASE IF EXISTS {db}")).await;
            let _ = admin.base().close().await;
            env.state.disconnect(&id).await;
        },
    )
    .await;
}

fn mysql_from(var: &str) -> Option<(ConnectionConfig, Option<String>)> {
    let url = std::env::var(var).ok().filter(|u| !u.is_empty())?;
    let (base, _) = url.split_once('?').unwrap_or((&url, ""));
    let opts = mysql_async::Opts::from_url(base).expect(var);
    let mut cfg = config(DbKind::Mysql);
    cfg.host = Some(opts.ip_or_hostname().to_owned());
    cfg.port = Some(opts.tcp_port());
    cfg.user = opts.user().map(str::to_owned);
    cfg.database = opts.db_name().map(str::to_owned);
    Some((cfg, opts.pass().map(str::to_owned)))
}

fn mkey(n: &str) -> PrincipalKey {
    PrincipalKey::at_host(n, "%")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mysql_accounts_roles_and_login() {
    // The unprivileged user: notices instead of errors.
    if let Some((cfg, pw)) = mysql_from("TEST_MYSQL_URL") {
        let env = env();
        let id = add(&env, cfg, pw).await;
        let page = open_in(&env.state, &env.pages, &id).await.unwrap().id;
        let l = list_in(&env.state, &env.pages, &page).await.unwrap();
        assert!(!l.caps.can_manage && !l.caps.can_view_all);
        assert_eq!(l.principals.len(), 1);
        assert!(l.notices.iter().any(|n| n.hint.as_deref().unwrap_or("").contains("mysql 系统库")), "{:?}", l.notices);
        let eff = effective_in(&env.state, &env.pages, &page, &l.principals[0].id, None).await.unwrap();
        assert!(eff.raw.as_deref().unwrap_or("").contains("GRANT"), "{eff:?}");
        let cat = catalog_in(&env.state, &env.pages, &page, Some("dbclient")).await.unwrap();
        assert!(cat.notices.iter().any(|n| n.scope == "acl"));
        close_in(&env.pages, &page).await;
        env.state.disconnect(&id).await;
    } else {
        eprintln!("TEST_MYSQL_URL not set; skipping the unprivileged part");
    }
    let Some((cfg, root_pw)) = mysql_from("TEST_MYSQL_ROOT_URL") else {
        eprintln!("TEST_MYSQL_ROOT_URL not set; skipping");
        return;
    };
    let env = env();
    let id = add(&env, cfg.clone(), root_pw).await;
    let s = suffix();
    let db = format!("ut_{s}");
    let (app, role) = (format!("ut_{s}_app"), format!("ut_{s}_r"));
    let admin = env.state.open_dedicated(&id, None).await.unwrap();
    let (pw1, pw2) = (password(), password());

    with_cleanup(
        async {
            sql(&admin, &format!("CREATE DATABASE {db}")).await.unwrap();
            sql(&admin, &format!("CREATE TABLE {db}.items (id int PRIMARY KEY, name varchar(20), secret varchar(20))")).await.unwrap();
            sql(&admin, &format!("INSERT INTO {db}.items VALUES (1, 'a', 's')")).await.unwrap();
            sql(&admin, &format!("CREATE PROCEDURE {db}.ping_me() SELECT 1")).await.unwrap();

            let page = open_in(&env.state, &env.pages, &id).await.unwrap().id;
            let list = list_in(&env.state, &env.pages, &page).await.unwrap();
            assert!(list.caps.can_manage && list.caps.can_view_all && list.caps.roles);

            let changes = vec![
                Change::Create { key: mkey(&role), role: true, attrs: Attrs::default(), password: None, roles: vec![], privileges: vec![] },
                Change::Create {
                    key: mkey(&app),
                    role: false,
                    attrs: Attrs { max_user_connections: Some(3), password_lifetime: Some(0), ..Default::default() },
                    password: Some(pw1.clone()),
                    roles: vec![],
                    privileges: vec![],
                },
                Change::GrantRole { key: mkey(&app), role: mkey(&role), admin: false, to_role: false },
                Change::DefaultRoles { key: mkey(&app), roles: vec![mkey(&role)] },
                Change::Grant { key: mkey(&role), object: obj(ObjKind::Database, &db, None, &db), privileges: vec!["SELECT".into()], columns: vec![], grant_option: false },
                Change::Grant { key: mkey(&app), object: obj(ObjKind::Table, &db, None, "items"), privileges: vec!["UPDATE".into()], columns: vec!["name".into()], grant_option: false },
                Change::Grant { key: mkey(&app), object: obj(ObjKind::Procedure, &db, None, "ping_me"), privileges: vec!["EXECUTE".into(), "GRANT OPTION".into()], columns: vec![], grant_option: false },
            ];
            let plan = plan_in(&env.pages, &page, &changes).await.unwrap();
            assert!(plan.errors.is_empty(), "{:?}", plan.errors);
            assert!(plan.statements[1].text.contains("IDENTIFIED BY '***'"), "{:?}", plan.statements[1]);
            let out = apply_in(&env.state, &env.pages, &page, &changes).await.unwrap();
            ok_steps(&out);

            let list = list_in(&env.state, &env.pages, &page).await.unwrap();
            let aid = format!("{app}@%");
            let rid = format!("{role}@%");
            assert_eq!(list.principals.iter().find(|p| p.id == rid).unwrap().kind, PrincipalKind::Role);
            let p = list.principals.iter().find(|p| p.id == aid).unwrap();
            assert_eq!(p.attrs.max_user_connections, Some(3));
            assert_eq!(p.attrs.password_lifetime, Some(0));
            assert!(list.memberships.iter().any(|m| m.member == aid && m.role == rid && m.default_role == Some(true)));
            let cat = catalog_in(&env.state, &env.pages, &page, Some(&db)).await.unwrap();
            assert!(cat.objects.iter().any(|o| o.obj.kind() == ObjKind::Database && o.obj.name.as_deref() == Some(db.as_str()) && o.acl.iter().any(|a| a.grantee == rid)));
            let items = cat.objects.iter().find(|o| o.obj.name.as_deref() == Some("items")).unwrap();
            assert!(items.columns.iter().any(|c| c.name == "name"));
            let proc_ = cat.objects.iter().find(|o| o.obj.kind() == ObjKind::Procedure).unwrap();
            assert!(proc_.acl.iter().any(|a| a.grantee == aid && a.privs.contains(&"GRANT OPTION".to_owned())));
            assert!(cat.columns.iter().any(|k| k.kind == ObjKind::Global && k.privileges.len() > 20));
            let eff = effective_in(&env.state, &env.pages, &page, &aid, None).await.unwrap();
            let sel = eff.rows.iter().find(|r| r.object.kind() == ObjKind::Database && r.privilege == "SELECT").expect("SELECT through the role");
            assert_eq!(sel.via[0].role.as_deref(), Some(rid.as_str()));
            assert!(sel.via[0].active, "a default role");
            assert!(eff.raw.as_deref().unwrap().contains("USING"), "{:?}", eff.raw);

            let mut as_app = cfg.clone();
            as_app.user = Some(app.clone());
            as_app.database = Some(db.clone());
            let c = login(&env, as_app.clone(), &pw1, None).await.expect("login");
            sql(&c, "SELECT * FROM items").await.expect("SELECT through the default role");
            sql(&c, "UPDATE items SET name = 'b' WHERE id = 1").await.expect("column UPDATE");
            assert!(sql(&c, "UPDATE items SET secret = 'x' WHERE id = 1").await.is_err());
            assert!(sql(&c, "DELETE FROM items").await.is_err());
            sql(&c, "CALL ping_me()").await.expect("EXECUTE");
            let _ = c.base().close().await;

            // Password, lock.
            ok_steps(&apply_in(&env.state, &env.pages, &page, &[Change::Password { key: mkey(&app), password: Some(pw2.clone()) }]).await.unwrap());
            assert!(login(&env, as_app.clone(), &pw1, None).await.is_err(), "old password still works");
            login(&env, as_app.clone(), &pw2, None).await.expect("new password").base().close().await.ok();
            ok_steps(&apply_in(&env.state, &env.pages, &page, &[Change::Alter { key: mkey(&app), attrs: Attrs { locked: Some(true), ..Default::default() } }]).await.unwrap());
            let e = login(&env, as_app.clone(), &pw2, None).await.err().expect("locked");
            assert!(format!("{e:?}").to_lowercase().contains("lock"), "{e:?}");
            ok_steps(&apply_in(&env.state, &env.pages, &page, &[Change::Alter { key: mkey(&app), attrs: Attrs { locked: Some(false), ..Default::default() } }]).await.unwrap());

            // Revoke from the role.
            ok_steps(&apply_in(&env.state, &env.pages, &page, &[Change::Revoke { key: mkey(&role), object: obj(ObjKind::Database, &db, None, &db), privileges: vec!["SELECT".into()], columns: vec![], grant_option_only: false }]).await.unwrap());
            let c = login(&env, as_app.clone(), &pw2, None).await.expect("login");
            assert!(sql(&c, "SELECT secret FROM items").await.is_err());
            let _ = c.base().close().await;

            // Drop.
            let check = drop_check_in(&env.pages, &page, &mkey(&role), true).await.unwrap();
            assert!(check.facts.iter().any(|f| f.contains(&app)), "{:?}", check.facts);
            ok_steps(&apply_in(&env.state, &env.pages, &page, &[
                Change::Drop { key: mkey(&app), role: false, reassign_to: None, drop_owned: false },
                Change::Drop { key: mkey(&role), role: true, reassign_to: None, drop_owned: false },
            ]).await.unwrap());
            let list = list_in(&env.state, &env.pages, &page).await.unwrap();
            assert!(!list.principals.iter().any(|p| p.id == aid || p.id == rid));
            settle().await;
            history_clean(&env, &[&pw1, &pw2]);
            close_in(&env.pages, &page).await;
        },
        async {
            let _ = sql(&admin, &format!("DROP USER IF EXISTS '{app}'@'%'")).await;
            let _ = sql(&admin, &format!("DROP ROLE IF EXISTS '{role}'@'%'")).await;
            let _ = sql(&admin, &format!("DROP DATABASE IF EXISTS {db}")).await;
            let _ = admin.base().close().await;
            env.state.disconnect(&id).await;
        },
    )
    .await;
}

// ---- MongoDB ------------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mongo_users_roles_and_login() {
    use mongodb::bson::doc;
    let Some(url) = std::env::var("TEST_MONGO_URL").ok().filter(|u| !u.is_empty()) else {
        eprintln!("TEST_MONGO_URL not set; skipping");
        return;
    };
    let (uri, root_pw) = db_client_lib::drivers::mongodb::split_uri_password(&url);
    let mut cfg = config(DbKind::Mongodb);
    cfg.uri = Some(uri);
    let env = env();
    let id = add(&env, cfg, root_pw).await;
    let s = suffix();
    let db = format!("dbclient_users_{s}");
    let (app, role) = (format!("ut_{s}_app"), format!("ut_{s}_r"));
    let admin = mongodb::Client::with_uri_str(&url).await.unwrap();
    let (pw1, pw2) = (password(), password());
    let host = url.split('@').nth(1).and_then(|r| r.split(['/', '?']).next()).unwrap_or("127.0.0.1:27017").to_owned();
    let user_cfg = |user: &str| {
        let mut c = config(DbKind::Mongodb);
        c.uri = Some(format!("mongodb://{user}@{host}/{db}?authSource={db}"));
        c
    };
    let key = |n: &str| PrincipalKey::in_db(n, &db);

    with_cleanup(
        async {
            admin.database(&db).collection::<mongodb::bson::Document>("items").insert_one(doc! { "n": 1 }).await.unwrap();
            let page = open_in(&env.state, &env.pages, &id).await.unwrap().id;
            let l = list_in(&env.state, &env.pages, &page).await.unwrap();
            assert!(l.caps.can_manage && l.caps.can_view_all, "{:?}", l.caps);

            let changes = vec![
                Change::Create {
                    key: key(&role),
                    role: true,
                    attrs: Attrs::default(),
                    password: None,
                    roles: vec![],
                    privileges: vec![MongoPrivilege { db: Some(db.clone()), collection: Some("items".into()), actions: vec!["find".into()], ..Default::default() }],
                },
                Change::Create { key: key(&app), role: false, attrs: Attrs::default(), password: Some(pw1.clone()), roles: vec![], privileges: vec![] },
                Change::GrantRole { key: key(&app), role: key(&role), admin: false, to_role: false },
            ];
            let plan = plan_in(&env.pages, &page, &changes).await.unwrap();
            assert!(plan.statements[1].text.contains("\"pwd\":\"***\""), "{:?}", plan.statements[1]);
            ok_steps(&apply_in(&env.state, &env.pages, &page, &changes).await.unwrap());

            let l = list_in(&env.state, &env.pages, &page).await.unwrap();
            let aid = key(&app).id();
            let rid = key(&role).id();
            assert!(l.principals.iter().any(|p| p.id == rid && p.kind == PrincipalKind::Role && p.privileges[0].actions == vec!["find".to_owned()]));
            assert!(l.memberships.iter().any(|m| m.member == aid && m.role == rid));
            let cat = catalog_in(&env.state, &env.pages, &page, None).await.unwrap();
            let row = cat.objects.iter().find(|o| o.obj.kind() == ObjKind::Database && o.obj.name.as_deref() == Some(db.as_str())).unwrap();
            assert!(row.acl.iter().any(|a| a.grantee == aid && a.privs.contains(&role)));
            let eff = effective_in(&env.state, &env.pages, &page, &aid, None).await.unwrap();
            let find = eff.rows.iter().find(|r| r.privilege == "find").expect("find through the role");
            assert_eq!(find.object.name.as_deref(), Some("items"));
            assert_eq!(find.via[0].role.as_deref(), Some(rid.as_str()));
            assert!(eff.raw.as_deref().unwrap_or("").contains(&app));
            assert!(!eff.raw.as_deref().unwrap_or("").contains("credentials"));

            // Log in as the new user: find works, insert does not.
            let c = login(&env, user_cfg(&app), &pw1, None).await.expect("login");
            let d = c.document().unwrap();
            d.execute(&db, "db.items.find({})", 10).await.expect("find");
            let e = d.execute(&db, "db.items.insertOne({n: 2})", 10).await.unwrap_err();
            assert!(e.message.contains("not authorized"), "{e:?}");
            let _ = c.base().close().await;

            ok_steps(&apply_in(&env.state, &env.pages, &page, &[Change::Password { key: key(&app), password: Some(pw2.clone()) }]).await.unwrap());
            assert!(login(&env, user_cfg(&app), &pw1, None).await.is_err(), "old password");
            // Privileges of the role: add insert.
            ok_steps(&apply_in(&env.state, &env.pages, &page, &[Change::RolePrivileges { key: key(&role), grant: true, privileges: vec![MongoPrivilege { db: Some(db.clone()), collection: Some("items".into()), actions: vec!["insert".into()], ..Default::default() }] }]).await.unwrap());
            let c = login(&env, user_cfg(&app), &pw2, None).await.expect("new password");
            c.document().unwrap().execute(&db, "db.items.insertOne({n: 3})", 10).await.expect("insert after grantPrivilegesToRole");
            let _ = c.base().close().await;
            // Revoke the role.
            ok_steps(&apply_in(&env.state, &env.pages, &page, &[Change::RevokeRole { key: key(&app), role: key(&role), to_role: false }]).await.unwrap());
            let c = login(&env, user_cfg(&app), &pw2, None).await.expect("login");
            assert!(c.document().unwrap().execute(&db, "db.items.find({})", 10).await.is_err());
            let _ = c.base().close().await;

            let check = drop_check_in(&env.pages, &page, &key(&role), true).await.unwrap();
            assert!(!check.facts.is_empty());
            ok_steps(&apply_in(&env.state, &env.pages, &page, &[
                Change::Drop { key: key(&app), role: false, reassign_to: None, drop_owned: false },
                Change::Drop { key: key(&role), role: true, reassign_to: None, drop_owned: false },
            ]).await.unwrap());
            let l = list_in(&env.state, &env.pages, &page).await.unwrap();
            assert!(!l.principals.iter().any(|p| p.id == aid || p.id == rid));
            assert!(login(&env, user_cfg(&app), &pw2, None).await.is_err());

            // A user without userAdmin: notices.
            let low = format!("ut_{s}_low");
            let low_pw = password();
            admin.database(&db).run_command(doc! { "createUser": &low, "pwd": &low_pw, "roles": [{ "role": "read", "db": &db }] }).await.unwrap();
            let low_id = add(&env, user_cfg(&low), Some(low_pw.clone())).await;
            let lpage = open_in(&env.state, &env.pages, &low_id).await.unwrap().id;
            let l = list_in(&env.state, &env.pages, &lpage).await.unwrap();
            assert!(!l.caps.can_manage);
            assert!(l.notices.iter().any(|n| n.hint.as_deref().unwrap_or("").contains("userAdmin")), "{:?}", l.notices);
            close_in(&env.pages, &lpage).await;
            env.state.disconnect(&low_id).await;

            settle().await;
            history_clean(&env, &[&pw1, &pw2]);
            close_in(&env.pages, &page).await;
        },
        async {
            let d = admin.database(&db);
            let _ = d.run_command(doc! { "dropAllUsersFromDatabase": 1 }).await;
            let _ = d.run_command(doc! { "dropAllRolesFromDatabase": 1 }).await;
            let _ = d.drop().await;
            env.state.disconnect(&id).await;
        },
    )
    .await;
}

// ---- Redis --------------------------------------------------------------------------------

fn redis_single() -> Option<(ConnectionConfig, Option<String>, String)> {
    use redis::IntoConnectionInfo;
    let url = std::env::var("TEST_REDIS_URL").ok().filter(|u| !u.is_empty())?;
    let info = url.as_str().into_connection_info().unwrap();
    let redis::ConnectionAddr::Tcp(host, port) = info.addr().clone() else {
        panic!("plain TCP expected");
    };
    let mut cfg = config(DbKind::Redis);
    cfg.host = Some(host);
    cfg.port = Some(port);
    Some((cfg, info.redis_settings().password().map(str::to_owned), url))
}

/// Rules a user needs to connect with the app (INFO, CONFIG GET databases, CLIENT ID).
fn login_rules() -> Vec<String> {
    ["+@read", "+@connection", "+info", "+config|get", "+client|id", "+select"].iter().map(|s| (*s).to_owned()).collect()
}

async fn redis_round(env: &Env, cfg: ConnectionConfig, id: &str, expect_nodes: usize) {
    let s = suffix();
    let user = format!("ut_{s}");
    let (pw1, pw2) = (password(), password());
    let page = open_in(&env.state, &env.pages, id).await.unwrap().id;
    with_cleanup(
        async {
            let l = list_in(&env.state, &env.pages, &page).await.unwrap();
            assert!(l.caps.can_manage, "{:?}", l.notices);
            assert!(l.principals.iter().any(|p| p.id == "default"));
            let target = l.redis.clone().unwrap();
            assert_eq!(target.nodes.len(), expect_nodes, "{target:?}");
            let changes = vec![Change::Create {
                key: pkey(&user),
                role: false,
                attrs: Attrs { commands: Some(login_rules()), keys: Some(vec![format!("~ut:{s}:*")]), ..Default::default() },
                password: Some(pw1.clone()),
                roles: vec![],
                privileges: vec![],
            }];
            let plan = plan_in(&env.pages, &page, &changes).await.unwrap();
            assert!(plan.statements[0].text.contains("#***") && !plan.statements[0].text.contains(&pw1), "{:?}", plan.statements);
            let out = apply_in(&env.state, &env.pages, &page, &changes).await.unwrap();
            ok_steps(&out);
            assert_eq!(out.steps.len(), expect_nodes, "one result per node");
            let l = list_in(&env.state, &env.pages, &page).await.unwrap();
            let p = l.principals.iter().find(|p| p.id == user).unwrap();
            assert_eq!(p.attrs.enabled, Some(true));
            assert_eq!(p.attrs.passwords, Some(1));
            assert_eq!(p.attrs.keys.as_deref().unwrap(), [format!("~ut:{s}:*")]);
            assert!(!l.notices.iter().any(|n| n.scope == "nodes"), "nodes agree: {:?}", l.notices);
            let eff = effective_in(&env.state, &env.pages, &page, &user, None).await.unwrap();
            assert!(eff.rows.iter().any(|r| r.privilege == "get"));
            assert!(!eff.rows.iter().any(|r| r.privilege == "set"));
            assert!(eff.raw.as_deref().unwrap().contains("flags"));
            let dry = dry_run_in(&env.pages, &page, &user, "SET x 1").await;
            assert!(dry.map(|t| t != "OK").unwrap_or(true), "SET is not allowed");

            let mut as_user = cfg.clone();
            as_user.user = Some(user.clone());
            let c = login(env, as_user.clone(), &pw1, None).await.expect("login as the ACL user");
            let kv = c.key_value().unwrap();
            let db = 0;
            kv.command(db, &format!("GET ut:{s}:a")).await.expect("GET in its keys");
            let e = kv.command(db, &format!("SET ut:{s}:a 1")).await;
            assert!(e.is_err() || format!("{:?}", e).contains("NOPERM"), "SET refused: {e:?}");
            let e = kv.command(db, "GET other").await;
            assert!(e.is_err() || format!("{:?}", e).contains("NOPERM"), "key outside the pattern refused: {e:?}");
            let _ = c.base().close().await;

            // New password and +set.
            ok_steps(&apply_in(&env.state, &env.pages, &page, &[
                Change::Password { key: pkey(&user), password: Some(pw2.clone()) },
                Change::Alter { key: pkey(&user), attrs: Attrs { commands: Some([login_rules(), vec!["+set".into(), "+del".into()]].concat()), ..Default::default() } },
            ]).await.unwrap());
            assert!(login(env, as_user.clone(), &pw1, None).await.is_err(), "old password");
            let c = login(env, as_user.clone(), &pw2, None).await.expect("new password");
            let r = c.key_value().unwrap().command(0, &format!("SET ut:{s}:a 1")).await;
            assert!(r.is_ok() && !format!("{r:?}").contains("NOPERM"), "{r:?}");
            let _ = c.key_value().unwrap().command(0, &format!("DEL ut:{s}:a")).await;
            let _ = c.base().close().await;

            // Revoke (turn off) and drop.
            ok_steps(&apply_in(&env.state, &env.pages, &page, &[Change::Alter { key: pkey(&user), attrs: Attrs { enabled: Some(false), ..Default::default() } }]).await.unwrap());
            assert!(login(env, as_user.clone(), &pw2, None).await.is_err(), "off");
            let check = drop_check_in(&env.pages, &page, &pkey(&user), false).await.unwrap();
            assert!(!check.facts.is_empty());
            ok_steps(&apply_in(&env.state, &env.pages, &page, &[Change::Drop { key: pkey(&user), role: false, reassign_to: None, drop_owned: false }]).await.unwrap());
            let l = list_in(&env.state, &env.pages, &page).await.unwrap();
            assert!(!l.principals.iter().any(|p| p.id == user));
            settle().await;
            history_clean(env, &[&pw1, &pw2]);
        },
        async {
            let _ = apply_in(&env.state, &env.pages, &page, &[Change::Drop { key: pkey(&user), role: false, reassign_to: None, drop_owned: false }]).await;
            close_in(&env.pages, &page).await;
        },
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn redis_acl_users_and_login() {
    let Some((cfg, pw, url)) = redis_single() else {
        eprintln!("TEST_REDIS_URL not set; skipping");
        return;
    };
    let env = env();
    let id = add(&env, cfg.clone(), pw).await;
    redis_round(&env, cfg.clone(), &id, 1).await;

    // A user without ACL permissions: a notice, its own name only.
    let s = suffix();
    let low = format!("ut_{s}_low");
    let low_pw = password();
    let client = redis::Client::open(url.as_str()).unwrap();
    let mut admin = client.get_multiplexed_async_connection().await.unwrap();
    let _: () = redis::cmd("ACL").arg("SETUSER").arg(&low).arg("on").arg(format!(">{low_pw}")).arg("+@read").arg("+@connection").arg("+info").arg("+config|get").arg("+client|id").arg("+select").query_async(&mut admin).await.unwrap();
    with_cleanup(
        async {
            let mut c = cfg.clone();
            c.user = Some(low.clone());
            c.name = "low".into();
            let lid = add(&env, c, Some(low_pw.clone())).await;
            let page = open_in(&env.state, &env.pages, &lid).await.unwrap().id;
            let l = list_in(&env.state, &env.pages, &page).await.unwrap();
            assert!(!l.caps.can_manage);
            assert_eq!(l.principals.len(), 1);
            assert!(l.notices.iter().any(|n| n.hint.as_deref().unwrap_or("").contains("+acl")), "{:?}", l.notices);
            close_in(&env.pages, &page).await;
            env.state.disconnect(&lid).await;
        },
        async {
            let _: Result<(), _> = redis::cmd("ACL").arg("DELUSER").arg(&low).query_async(&mut admin).await;
        },
    )
    .await;
    env.state.disconnect(&id).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn redis_acl_save_with_an_acl_file() {
    use redis::IntoConnectionInfo;
    let Some(url) = std::env::var("TEST_REDIS_ACLFILE_URL").ok().filter(|u| !u.is_empty()) else {
        eprintln!("TEST_REDIS_ACLFILE_URL not set; skipping");
        return;
    };
    let info = url.as_str().into_connection_info().unwrap();
    let redis::ConnectionAddr::Tcp(host, port) = info.addr().clone() else {
        panic!("plain TCP expected");
    };
    let mut cfg = config(DbKind::Redis);
    cfg.host = Some(host);
    cfg.port = Some(port);
    let env = env();
    let id = add(&env, cfg, info.redis_settings().password().map(str::to_owned)).await;
    let page = open_in(&env.state, &env.pages, &id).await.unwrap().id;
    let user = format!("ut_{}", suffix());
    let pw = password();
    let mut admin = redis::Client::open(url.as_str()).unwrap().get_multiplexed_async_connection().await.unwrap();
    let mut admin2 = admin.clone();
    with_cleanup(
        async {
            let out = apply_in(&env.state, &env.pages, &page, &[Change::Create {
                key: pkey(&user),
                role: false,
                attrs: Attrs { commands: Some(login_rules()), keys: Some(vec!["~ut:*".into()]), ..Default::default() },
                password: Some(pw.clone()),
                roles: vec![],
                privileges: vec![],
            }])
            .await
            .unwrap();
            ok_steps(&out);
            assert_eq!(out.acl_file, Some(true), "the page offers ACL SAVE");

            let saved = acl_save_in(&env.state, &env.pages, &page).await.unwrap();
            assert_eq!(saved.len(), 1);
            assert!(saved.iter().all(|s| s.error.is_none()), "{saved:?}");
            // Saved for real: drop it from memory only, ACL LOAD brings it back from the file.
            let _: i64 = redis::cmd("ACL").arg("DELUSER").arg(&user).query_async(&mut admin).await.unwrap();
            let _: () = redis::cmd("ACL").arg("LOAD").query_async(&mut admin).await.unwrap();
            let list: Vec<String> = redis::cmd("ACL").arg("LIST").query_async(&mut admin).await.unwrap();
            let line = list.iter().find(|l| l.starts_with(&format!("user {user} "))).expect("user back after ACL LOAD");
            assert!(line.contains('#') && !line.contains(&pw), "only the hash is stored: {line}");
            settle().await;
            history_clean(&env, &[&pw]);
        },
        async {
            let _: Result<i64, _> = redis::cmd("ACL").arg("DELUSER").arg(&user).query_async(&mut admin2).await;
            let _: Result<(), _> = redis::cmd("ACL").arg("SAVE").query_async(&mut admin2).await;
            close_in(&env.pages, &page).await;
        },
    )
    .await;
    env.state.disconnect(&id).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn redis_cluster_acl_on_every_node() {
    use redis::IntoConnectionInfo;
    let Some(url) = std::env::var("TEST_REDIS_CLUSTER").ok().filter(|u| !u.is_empty()) else {
        eprintln!("TEST_REDIS_CLUSTER not set; skipping");
        return;
    };
    let info = url.as_str().into_connection_info().unwrap();
    let redis::ConnectionAddr::Tcp(host, port) = info.addr().clone() else {
        panic!()
    };
    let mut cfg = config(DbKind::Redis);
    cfg.redis = Some(RedisTopology { mode: RedisMode::Cluster, nodes: vec![format!("{host}:{port}")], master_name: None });
    let env = env();
    let id = add(&env, cfg.clone(), info.redis_settings().password().map(str::to_owned)).await;
    // Cluster logins also need CLUSTER SLOTS / NODES.
    redis_round_cluster(&env, cfg, &id).await;
    env.state.disconnect(&id).await;
}

async fn redis_round_cluster(env: &Env, cfg: ConnectionConfig, id: &str) {
    let s = suffix();
    let user = format!("ut_{s}");
    let pw = password();
    let page = open_in(&env.state, &env.pages, id).await.unwrap().id;
    with_cleanup(
        async {
            let l = list_in(&env.state, &env.pages, &page).await.unwrap();
            let target = l.redis.clone().unwrap();
            assert_eq!(target.mode, "cluster");
            assert_eq!(target.nodes.len(), 6, "{target:?}");
            let mut rules = login_rules();
            rules.extend(["+cluster|slots", "+cluster|nodes", "+cluster|shards", "+readonly"].iter().map(|s| (*s).to_owned()));
            let out = apply_in(&env.state, &env.pages, &page, &[Change::Create {
                key: pkey(&user),
                role: false,
                attrs: Attrs { commands: Some(rules), keys: Some(vec!["~*".into()]), ..Default::default() },
                password: Some(pw.clone()),
                roles: vec![],
                privileges: vec![],
            }]).await.unwrap();
            ok_steps(&out);
            let nodes: std::collections::HashSet<_> = out.steps.iter().filter_map(|s| s.node.clone()).collect();
            assert_eq!(nodes.len(), 6, "every node reported: {:#?}", out.steps);
            // Every node really has it.
            for n in &target.nodes {
                let client = redis::Client::open(format!("redis://:dbclient@{n}")).unwrap();
                let mut c = client.get_multiplexed_async_connection().await.unwrap();
                let v: redis::Value = redis::cmd("ACL").arg("GETUSER").arg(&user).query_async(&mut c).await.unwrap();
                assert!(!matches!(v, redis::Value::Nil), "{n} has no {user}");
            }
            let mut as_user = cfg.clone();
            as_user.user = Some(user.clone());
            let c = login(env, as_user.clone(), &pw, None).await.expect("login to the cluster as the ACL user");
            c.key_value().unwrap().command(0, &format!("GET ut:{s}:x")).await.expect("GET");
            let _ = c.base().close().await;
            let out = apply_in(&env.state, &env.pages, &page, &[Change::Drop { key: pkey(&user), role: false, reassign_to: None, drop_owned: false }]).await.unwrap();
            ok_steps(&out);
            assert_eq!(out.steps.len(), 6);
            settle().await;
            history_clean(env, &[&pw]);
        },
        async {
            let _ = apply_in(&env.state, &env.pages, &page, &[Change::Drop { key: pkey(&user), role: false, reassign_to: None, drop_owned: false }]).await;
            close_in(&env.pages, &page).await;
        },
    )
    .await;
}

/// One data node of the sentinel setup, straight (not through the app): `ACL GETUSER` etc.
async fn raw_node(addr: &str, password: Option<&str>) -> redis::aio::MultiplexedConnection {
    let url = match password {
        Some(p) => format!("redis://:{p}@{addr}"),
        None => format!("redis://{addr}"),
    };
    redis::Client::open(url).unwrap().get_multiplexed_async_connection().await.unwrap()
}

async fn has_user(addr: &str, password: Option<&str>, user: &str) -> bool {
    let mut c = raw_node(addr, password).await;
    let v: redis::Value = redis::cmd("ACL").arg("GETUSER").arg(user).query_async(&mut c).await.unwrap();
    v != redis::Value::Nil
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn redis_sentinel_changes_every_node() {
    let Some(url) = std::env::var("TEST_REDIS_SENTINEL").ok().filter(|u| !u.is_empty()) else {
        eprintln!("TEST_REDIS_SENTINEL not set; skipping");
        return;
    };
    let rest = url.strip_prefix("redis-sentinel://").expect("redis-sentinel://");
    let (rest, query) = rest.split_once('?').unwrap_or((rest, ""));
    let (auth, rest) = match rest.rsplit_once('@') {
        Some((a, r)) => (Some(a), r),
        None => (None, rest),
    };
    let (hosts, master) = rest.split_once('/').expect("/master-name");
    let mut cfg = config(DbKind::Redis);
    let password = query.split('&').find_map(|p| p.strip_prefix("password=")).map(str::to_owned);
    cfg.redis = Some(RedisTopology { mode: RedisMode::Sentinel, nodes: hosts.split(',').map(str::to_owned).collect(), master_name: Some(master.to_owned()) });
    let env = env();
    let id = add(&env, cfg.clone(), password.clone()).await;
    if let Some(sp) = auth.map(|a| a.trim_start_matches(':')).filter(|p| !p.is_empty()) {
        env.state.secrets.set_password(&db_client_lib::connect::slot::sentinel(&id), sp).unwrap();
    }
    let page = open_in(&env.state, &env.pages, &id).await.unwrap().id;
    let s = suffix();
    let user = format!("ut_{s}");
    let pw = self::password();
    let data_pw = password.clone();
    let nodes = std::sync::Mutex::new(Vec::<String>::new());
    // The connection that set `maxclients 1` on the replica, to set it back whatever happens.
    let held = tokio::sync::Mutex::new(None::<redis::aio::MultiplexedConnection>);
    with_cleanup(
        async {
            let l = list_in(&env.state, &env.pages, &page).await.unwrap();
            let target = l.redis.clone().unwrap();
            assert_eq!(target.mode, "sentinel");
            // The master and its replica (docker compose: one replica).
            assert!(target.nodes.len() >= 2, "{target:?}");
            assert!(target.unreachable.is_empty(), "{target:?}");
            assert!(target.note.as_deref().unwrap().contains("副本"));
            *nodes.lock().unwrap() = target.nodes.clone();
            let changes = vec![Change::Create { key: pkey(&user), role: false, attrs: Attrs { commands: Some(login_rules()), keys: Some(vec!["~*".into()]), ..Default::default() }, password: Some(pw.clone()), roles: vec![], privileges: vec![] }];
            let plan = plan_in(&env.pages, &page, &changes).await.unwrap();
            // The preview names every node.
            assert!(plan.warnings.iter().any(|n| target.nodes.iter().all(|a| n.contains(a.as_str()))), "{:?}", plan.warnings);
            let out = apply_in(&env.state, &env.pages, &page, &changes).await.unwrap();
            ok_steps(&out);
            // One result per node.
            let mut by_node: Vec<String> = out.steps.iter().filter_map(|x| x.node.clone()).collect();
            by_node.sort();
            let mut want = target.nodes.clone();
            want.sort();
            assert_eq!(by_node, want);
            // Really on every node, the replica included.
            for a in &target.nodes {
                assert!(has_user(a, data_pw.as_deref(), &user).await, "{user} missing on {a}");
            }
            // And the user can log in through the sentinels.
            let mut as_user = cfg.clone();
            as_user.user = Some(user.clone());
            as_user.name = format!("login {}", suffix());
            let uid = add(&env, as_user, Some(pw.clone())).await;
            if let Some(sp) = auth.map(|a| a.trim_start_matches(':')).filter(|p| !p.is_empty()) {
                env.state.secrets.set_password(&db_client_lib::connect::slot::sentinel(&uid), sp).unwrap();
            }
            let c = env.state.open_dedicated(&uid, None).await.expect("login as the ACL user");
            c.key_value().unwrap().command(0, &format!("GET ut:{s}:x")).await.expect("GET");
            let _ = c.base().close().await;
            env.state.disconnect(&uid).await;
            // No aclfile in this setup: ACL SAVE is not sent, and each node says why.
            assert_eq!(out.acl_file, Some(false));
            let saved = acl_save_in(&env.state, &env.pages, &page).await.unwrap();
            assert_eq!(saved.len(), target.nodes.len());
            assert!(saved.iter().all(|x| x.status == StepStatus::Failed && x.error.as_ref().unwrap().code.as_deref() == Some("NO_ACLFILE")), "{saved:#?}");

            // A replica that does not answer: reported, never counted as done.
            let replica = target.nodes[1].clone();
            let mut rc = raw_node(&replica, data_pw.as_deref()).await;
            *held.lock().await = Some(rc.clone());
            // New connections refused (the replication link and this one stay).
            let _: () = redis::cmd("CONFIG").arg("SET").arg("maxclients").arg("1").query_async(&mut rc).await.unwrap();
            let off = vec![Change::Alter { key: pkey(&user), attrs: Attrs { enabled: Some(false), ..Default::default() } }];
            let plan = plan_in(&env.pages, &page, &off).await.unwrap();
            assert!(plan.warnings.iter().any(|n| n.starts_with(&format!("{replica} 现在连不上"))), "{:?}", plan.warnings);
            let out = apply_in(&env.state, &env.pages, &page, &off).await.unwrap();
            assert!(!out.ok);
            let failed: Vec<_> = out.steps.iter().filter(|x| x.status == StepStatus::Failed).collect();
            assert_eq!(failed.len(), 1, "{:#?}", out.steps);
            assert_eq!(failed[0].node.as_deref(), Some(replica.as_str()));
            assert!(out.steps.iter().any(|x| x.status == StepStatus::Done && x.node.as_deref() == Some(target.nodes[0].as_str())));
            let _: () = redis::cmd("CONFIG").arg("SET").arg("maxclients").arg("10000").query_async(&mut rc).await.unwrap();
            // The replica missed the change; the page says the nodes differ.
            let l = list_in(&env.state, &env.pages, &page).await.unwrap();
            assert!(l.notices.iter().any(|n| n.message.contains("不一致")), "{:?}", l.notices);

            let out = apply_in(&env.state, &env.pages, &page, &[Change::Drop { key: pkey(&user), role: false, reassign_to: None, drop_owned: false }]).await.unwrap();
            ok_steps(&out);
            for a in &target.nodes {
                assert!(!has_user(a, data_pw.as_deref(), &user).await, "{user} still on {a}");
            }
            settle().await;
            history_clean(&env, &[&pw]);
        },
        async {
            if let Some(mut rc) = held.lock().await.take() {
                let _: redis::RedisResult<()> = redis::cmd("CONFIG").arg("SET").arg("maxclients").arg("10000").query_async(&mut rc).await;
            }
            let _ = apply_in(&env.state, &env.pages, &page, &[Change::Drop { key: pkey(&user), role: false, reassign_to: None, drop_owned: false }]).await;
            // Straight on every node too, in case the page could not reach one.
            let all = nodes.lock().unwrap().clone();
            for a in all {
                if let Ok(Ok(mut c)) = tokio::time::timeout(std::time::Duration::from_secs(10), async {
                    let url = match &data_pw { Some(p) => format!("redis://:{p}@{a}"), None => format!("redis://{a}") };
                    redis::Client::open(url).unwrap().get_multiplexed_async_connection().await
                })
                .await
                {
                    let _: redis::RedisResult<redis::Value> = redis::cmd("ACL").arg("DELUSER").arg(&user).query_async(&mut c).await;
                }
            }
            close_in(&env.pages, &page).await;
            env.state.disconnect(&id).await;
        },
    )
    .await;
}

// ---- Performance ---------------------------------------------------------------------------

/// 500 roles and 5000 tables: how long the list and the matrix take.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore]
async fn perf_users_and_matrix() {
    if let Some((cfg, pw)) = pg_from_env() {
        let env = env();
        let id = add(&env, cfg.clone(), pw).await;
        let s = suffix();
        let schema = format!("ut_perf_{s}");
        let admin = env.state.open_dedicated(&id, None).await.unwrap();
        with_cleanup(
            async {
                sql(&admin, &format!("CREATE SCHEMA {schema}")).await.unwrap();
                sql(&admin, &format!("DO $$ BEGIN FOR i IN 1..500 LOOP EXECUTE format('CREATE ROLE ut_perf_{s}_%s', i); END LOOP; END $$")).await.unwrap();
                // In batches: one transaction would run out of lock slots.
                for b in 0..20 {
                    let (from, to) = (b * 250 + 1, b * 250 + 250);
                    sql(&admin, &format!(
                        "DO $$ BEGIN FOR i IN {from}..{to} LOOP \
                           EXECUTE format('CREATE TABLE {schema}.t%s (id int, v text)', i); \
                           EXECUTE format('GRANT SELECT ON {schema}.t%s TO ut_perf_{s}_%s', i, 1 + i % 500); \
                         END LOOP; END $$"
                    )).await.unwrap();
                }
                let page = open_in(&env.state, &env.pages, &id).await.unwrap().id;
                for round in 0..3 {
                    let t = Instant::now();
                    let l = list_in(&env.state, &env.pages, &page).await.unwrap();
                    let list_ms = t.elapsed().as_secs_f64() * 1000.0;
                    let t = Instant::now();
                    let cat = catalog_in(&env.state, &env.pages, &page, cfg.database.as_deref()).await.unwrap();
                    let cat_ms = t.elapsed().as_secs_f64() * 1000.0;
                    let json = serde_json::to_string(&cat).unwrap().len();
                    let t = Instant::now();
                    let eff = effective_in(&env.state, &env.pages, &page, &format!("ut_perf_{s}_7"), cfg.database.as_deref()).await.unwrap();
                    let eff_ms = t.elapsed().as_secs_f64() * 1000.0;
                    eprintln!(
                        "PG perf round {round}: list {} principals {list_ms:.1} ms; matrix {} objects {cat_ms:.1} ms ({} kB JSON); effective {} rows {eff_ms:.1} ms",
                        l.principals.len(), cat.objects.len(), json / 1024, eff.rows.len()
                    );
                }
                close_in(&env.pages, &page).await;
            },
            async {
                for b in 0..20 {
                    let (from, to) = (b * 250 + 1, b * 250 + 250);
                    let _ = sql(&admin, &format!("DO $$ BEGIN FOR i IN {from}..{to} LOOP EXECUTE format('DROP TABLE IF EXISTS {schema}.t%s', i); END LOOP; END $$")).await;
                }
                let _ = sql(&admin, &format!("DROP SCHEMA IF EXISTS {schema} CASCADE")).await;
                let _ = sql(&admin, &format!("DO $$ BEGIN FOR i IN 1..500 LOOP EXECUTE format('DROP ROLE IF EXISTS ut_perf_{s}_%s', i); END LOOP; END $$")).await;
                let _ = admin.base().close().await;
            },
        )
        .await;
    }
    if let Some((cfg, pw)) = mysql_from("TEST_MYSQL_ROOT_URL") {
        let env = env();
        let id = add(&env, cfg.clone(), pw).await;
        let s = suffix();
        let db = format!("ut_perf_{s}");
        let admin = env.state.open_dedicated(&id, None).await.unwrap();
        with_cleanup(
            async {
                sql(&admin, &format!("CREATE DATABASE {db}")).await.unwrap();
                for i in 1..=500 {
                    sql(&admin, &format!("CREATE USER 'ut_perf_{s}_{i}'@'%'")).await.unwrap();
                }
                for i in 1..=5000 {
                    sql(&admin, &format!("CREATE TABLE {db}.t{i} (id int, v text)")).await.unwrap();
                    if i % 5 == 0 {
                        sql(&admin, &format!("GRANT SELECT ON {db}.t{i} TO 'ut_perf_{s}_{}'@'%'", 1 + i % 500)).await.unwrap();
                    }
                }
                let page = open_in(&env.state, &env.pages, &id).await.unwrap().id;
                for round in 0..3 {
                    let t = Instant::now();
                    let l = list_in(&env.state, &env.pages, &page).await.unwrap();
                    let list_ms = t.elapsed().as_secs_f64() * 1000.0;
                    let t = Instant::now();
                    let cat = catalog_in(&env.state, &env.pages, &page, Some(&db)).await.unwrap();
                    let cat_ms = t.elapsed().as_secs_f64() * 1000.0;
                    eprintln!(
                        "MySQL perf round {round}: list {} principals {list_ms:.1} ms; matrix {} objects {cat_ms:.1} ms",
                        l.principals.len(),
                        cat.objects.len()
                    );
                }
                close_in(&env.pages, &page).await;
            },
            async {
                for i in 1..=500 {
                    let _ = sql(&admin, &format!("DROP USER IF EXISTS 'ut_perf_{s}_{i}'@'%'")).await;
                }
                let _ = sql(&admin, &format!("DROP DATABASE IF EXISTS {db}")).await;
                let _ = admin.base().close().await;
            },
        )
        .await;
    }
}
