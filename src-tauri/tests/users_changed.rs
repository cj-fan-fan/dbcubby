//! The users page and the account for AI agents, while their connection is pointed at another
//! server: the page is of one server, and nothing made for it ever runs on the other one.
//!
//! Two PostgreSQL servers, `TEST_PG_URL` and `TEST_SUPA_PG_URL` (superusers); skipped without
//! them. Roles and databases `win_<random>…` on both, dropped at the end.
#![allow(clippy::disallowed_methods)]

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use db_client_lib::agent::{account, Agent};
use db_client_lib::commands::connections::{save_in, SecretInput};
use db_client_lib::commands::users::{apply_in, catalog_in, close_in, columns_in, moved_in, open_in, plan_in, UserPages};
use db_client_lib::error::DbError;
use db_client_lib::ssh::known_hosts::KnownHosts;
use db_client_lib::ssh::SshEnv;
use db_client_lib::state::AppState;
use db_client_lib::store::config::{ConfigStore, ConnectionConfig};
use db_client_lib::store::favorites::Favorites;
use db_client_lib::store::history::History;
use db_client_lib::store::secrets::Secrets;
use db_client_lib::store::settings::Settings;
use db_client_lib::users::{Change, StepStatus};
use futures_util::FutureExt;
use serde_json::json;
use tokio_postgres::Client;

/// Connects to a database of the server `url`.
async fn connect(url: &str, db: &str) -> Client {
    let mut c: tokio_postgres::Config = url.parse().unwrap();
    c.dbname(db);
    let (client, conn) = c.connect(tokio_postgres::NoTls).await.unwrap();
    tokio::spawn(conn);
    client
}

/// The two servers, each with the role `role` owning a table `owned` in the databases `one` and
/// `two`, and a connection to the first one's `one`.
struct Two {
    state: Arc<AppState>,
    dir: PathBuf,
    urls: [String; 2],
    one: String,
    two: String,
    role: String,
    conn: ConnectionConfig,
}

impl Two {
    async fn with(f: impl AsyncFnOnce(&Two)) {
        let urls = ["TEST_PG_URL", "TEST_SUPA_PG_URL"].map(|v| std::env::var(v).unwrap_or_default());
        if urls.iter().any(String::is_empty) {
            eprintln!("TEST_PG_URL or TEST_SUPA_PG_URL not set; skipping");
            return;
        }
        let n = uuid::Uuid::new_v4().simple().to_string()[..8].to_owned();
        let dir = std::env::temp_dir().join(format!("dbcubby-users-changed-{n}"));
        std::fs::create_dir_all(&dir).unwrap();
        let store = ConfigStore::load(&dir).unwrap();
        let ssh = Arc::new(SshEnv::new(KnownHosts { read_only: vec![], app_file: dir.join("known_hosts") }));
        let settings = Settings::load(&dir);
        let history = History::open(&dir, settings.clone()).unwrap();
        let secrets = Secrets::dev_file(dir.join("passwords.json"));
        let state = Arc::new(AppState::new(store, secrets, ssh, history, Favorites::load(&dir), settings));
        let mut t = Two { state, dir, urls, one: format!("win_{n}_1"), two: format!("win_{n}_2"), role: format!("win_{n}_r"), conn: config("") };
        let r = std::panic::AssertUnwindSafe(async {
            for u in &t.urls {
                let a = connect(u, "postgres").await;
                a.batch_execute(&format!("create role {0}; grant {0} to current_user", t.role)).await.unwrap();
                for db in [&t.one, &t.two] {
                    a.batch_execute(&format!("create database {db}")).await.unwrap();
                    connect(u, db).await.batch_execute(&format!("create table owned (x int); insert into owned values (1); alter table owned owner to {}", t.role)).await.unwrap();
                }
            }
            t.conn = t.save(0, "").await;
            f(&t).await;
        })
        .catch_unwind()
        .await;
        for u in &t.urls {
            let a = connect(u, "postgres").await;
            for db in [&t.one, &t.two] {
                a.batch_execute(&format!("drop database if exists {db} with (force)")).await.unwrap();
            }
            for role in [t.role.clone(), t.agent(), format!("{}_new", t.role)] {
                a.batch_execute(&format!("drop role if exists {role}")).await.unwrap();
            }
        }
        let _ = std::fs::remove_dir_all(&t.dir);
        if let Err(e) = r {
            std::panic::resume_unwind(e);
        }
    }

    /// The name of the account for agents.
    fn agent(&self) -> String {
        format!("{}_ai", self.role)
    }

    /// Saves the connection, leading to server `n` (like the connection dialog).
    async fn save(&self, n: usize, name: &str) -> ConnectionConfig {
        let c: tokio_postgres::Config = self.urls[n].parse().unwrap();
        // (On Windows there is only one kind of host.)
        let host = match &c.get_hosts()[0] {
            tokio_postgres::config::Host::Tcp(h) => h.clone(),
            #[cfg(unix)]
            other => panic!("{other:?}"),
        };
        let cfg = ConnectionConfig {
            id: self.conn.id.clone(),
            name: format!("test{name}"),
            host: Some(host),
            port: c.get_ports().first().copied(),
            user: c.get_user().map(str::to_owned),
            database: Some(self.one.clone()),
            ..config("")
        };
        let pw = c.get_password().map(|p| String::from_utf8_lossy(p).into_owned());
        save_in(&self.state, cfg, pw, SecretInput::default()).await.unwrap()
    }

    /// Per server: the tables `owned` there are, and whether the role, the new one and the
    /// agents' account exist.
    async fn there(&self) -> [(usize, [bool; 3]); 2] {
        let mut out = [(0, [false; 3]); 2];
        for (u, o) in self.urls.iter().zip(&mut out) {
            for db in [&self.one, &self.two] {
                let there: bool = connect(u, db).await.query_one("select to_regclass('owned') is not null", &[]).await.unwrap().get(0);
                o.0 += usize::from(there);
            }
            let a = connect(u, "postgres").await;
            for (i, r) in [self.role.clone(), format!("{}_new", self.role), self.agent()].iter().enumerate() {
                o.1[i] = a.query_one("select exists (select from pg_roles where rolname = $1)", &[r]).await.unwrap().get(0);
            }
        }
        out
    }

    /// Waits until a statement waits for a lock on the first server.
    async fn blocked(&self, what: &str) {
        let a = connect(&self.urls[0], "postgres").await;
        for _ in 0..200 {
            let n: i64 = a.query_one("select count(*) from pg_stat_activity where wait_event_type = 'Lock' and query ilike $1", &[&format!("%{what}%")]).await.unwrap().get(0);
            if n > 0 {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("nothing waits for {what}");
    }
}

fn config(id: &str) -> ConnectionConfig {
    serde_json::from_value(json!({"id": id, "name": "test", "kind": "postgres", "environment": "dev", "sslMode": "disable", "savePassword": true})).unwrap()
}

/// Drops the role and what it owns, in every database.
fn drop_role(role: &str) -> Vec<Change> {
    serde_json::from_value(json!([{"type": "drop", "kind": "drop", "op": "drop", "key": {"name": role}, "role": true, "dropOwned": true}])).unwrap()
}

fn assert_changed(e: &DbError) {
    assert_eq!(e.code.as_deref(), Some("CONNECTION_CHANGED"), "{e}");
}

const BOTH: [(usize, [bool; 3]); 2] = [(2, [true, false, false]); 2];

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_page_is_of_the_server_before() {
    Two::with(async |t| {
        let pages = UserPages::default();
        let page = open_in(&t.state, &pages, &t.conn.id).await.unwrap();
        // Another name: the same server, so the page goes on.
        t.save(0, " renamed").await;
        assert!(!moved_in(&t.state, &pages, &page.id).await);
        assert!(catalog_in(&t.state, &pages, &page.id, Some(&t.two)).await.is_ok());

        t.save(1, "").await;
        assert!(moved_in(&t.state, &pages, &page.id).await);
        let ch = drop_role(&t.role);
        plan_in(&pages, &page.id, &ch).await.unwrap();
        let e = apply_in(&t.state, &pages, &page.id, &ch).await.unwrap_err();
        assert_changed(&e);
        assert!(e.message.contains("刷新"), "{e}");
        assert_eq!(t.there().await, BOTH);
        // Nor does it read another database from the new server.
        assert_changed(&catalog_in(&t.state, &pages, &page.id, Some(&t.two)).await.unwrap_err());
        assert_changed(&columns_in(&t.state, &pages, &page.id, &t.two, Some("public"), "owned").await.unwrap_err());
        // Opened again, the page is of the new server, and says it is another one.
        let again = open_in(&t.state, &pages, &t.conn.id).await.unwrap();
        assert_ne!(again.connection, page.connection);
        let out = apply_in(&t.state, &pages, &again.id, &ch).await.unwrap();
        assert!(out.ok, "{out:?}");
        assert_eq!(t.there().await, [BOTH[0], (0, [false; 3])]);
        for p in [page, again] {
            close_in(&pages, &p.id).await;
        }
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn changed_while_the_statements_run() {
    Two::with(async |t| {
        let pages = Arc::new(UserPages::default());
        let page = open_in(&t.state, &pages, &t.conn.id).await.unwrap().id;
        // The statements of the first database wait; those of the second open after the change.
        let hold = connect(&t.urls[0], &t.one).await;
        hold.batch_execute("begin; lock table owned in access share mode").await.unwrap();
        let hold2 = connect(&t.urls[0], &t.two).await;
        hold2.batch_execute("begin; lock table owned in access share mode").await.unwrap();
        let run = tokio::spawn({
            let (state, pages, page, ch) = (t.state.clone(), pages.clone(), page.clone(), drop_role(&t.role));
            async move { apply_in(&state, &pages, &page, &ch).await }
        });
        t.blocked("drop owned").await;
        t.save(1, "").await;
        hold.batch_execute("rollback").await.unwrap();
        hold2.batch_execute("rollback").await.unwrap();
        let out = run.await.unwrap().unwrap();
        assert!(out.ok && out.steps.iter().all(|s| s.status == StepStatus::Done), "{out:?}");
        assert_eq!(t.there().await, [(0, [false; 3]), BOTH[1]], "all of it on the server of the page");
        close_in(&pages, &page).await;
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_account_for_agents() {
    Two::with(async |t| {
        let (pages, drafts) = (Arc::new(UserPages::default()), Arc::new(account::Drafts::default()));
        let agent = Arc::new(Agent::open(&t.dir.join("agent")).unwrap());
        let id = &t.conn.id;
        let recorded = || (agent.access.get(id).account, t.state.secrets.get_password(&format!("{id}#agent")).unwrap());

        // Changed between the preview and the confirmation: nothing runs.
        let plan = account::plan(&t.state, &pages, &drafts, id, &t.agent(), &[]).await.unwrap();
        t.save(1, "").await;
        assert_changed(&account::apply(&t.state, &pages, &drafts, &agent, &plan.token, &[]).await.unwrap_err());
        assert_eq!((t.there().await, recorded()), (BOTH, (None, None)));

        // Changed while the account is made: it is on the first server, the connection doesn't
        // use it, and the message says where it is.
        t.save(0, "").await;
        let plan = account::plan(&t.state, &pages, &drafts, id, &t.agent(), &[]).await.unwrap();
        let hold = connect(&t.urls[0], "postgres").await;
        hold.batch_execute(&format!("begin; create role {}", t.agent())).await.unwrap();
        let run = tokio::spawn({
            let (state, pages, drafts, agent) = (t.state.clone(), pages.clone(), drafts.clone(), agent.clone());
            async move { account::apply(&state, &pages, &drafts, &agent, &plan.token, &[]).await }
        });
        t.blocked("create role").await;
        let first = t.state.store.get(id).await.unwrap();
        t.save(1, "").await;
        hold.batch_execute("rollback").await.unwrap();
        let e = run.await.unwrap().unwrap_err();
        assert_changed(&e);
        let at = format!("{}:{}", first.host.unwrap(), first.port.unwrap());
        assert!(e.message.contains(&t.agent()) && e.message.contains(&at), "{e}");
        assert_eq!(recorded(), (None, None));
        assert_eq!(t.there().await, [(2, [true, false, true]), BOTH[1]]);
        // (Its rights are in the database, so it goes before the role does.)
    })
    .await;
}
