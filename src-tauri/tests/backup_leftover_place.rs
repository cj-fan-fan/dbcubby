//! A MySQL restore the app stopped in the middle of, and the connection then changed to another
//! server: nothing is done there and the record stays, until it is changed back.
#![allow(clippy::disallowed_methods)]

mod backup_common;
use backup_common::*;
#[path = "common/fake.rs"]
mod fake;
use fake::FakeSsh;

use std::path::PathBuf;

use db_client_lib::backup::before::Choice;
use db_client_lib::backup::restore::{clean_leftovers, repaired, retry_leftovers, set_swap_hook};
use db_client_lib::commands::backup::{backup_policy_get_in, backup_restore_in};
use db_client_lib::commands::connections::{save_in, SecretInput};
use db_client_lib::store::config::ConnectionConfig;
use mysql_async::prelude::Queryable;
use serde_json::{json, Value};

/// The swap hook is one for the whole program.
static ONE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

struct Stopped {
    env: Env,
    id: String,
    /// As it was when the restore ran.
    cfg: ConnectionConfig,
    pw: Option<String>,
    db: String,
    /// Past the app, so that what a connection leads to doesn't matter.
    server: mysql_async::Pool,
}

/// A database of its own, with a restore stopped right after its RENAME; `ssh`: through it. The
/// tables it has: the one swapped in (`p`), the old one with the trigger and the foreign key of
/// `c`, and an intermediate one with a record but nothing to put back.
async fn stopped(ssh: Option<&FakeSsh>) -> Option<Stopped> {
    let (mut cfg, _) = mysql_from_env()?;
    let root = std::env::var("TEST_MYSQL_ROOT_URL").ok().filter(|u| !u.is_empty())?;
    let opts = mysql_async::Opts::from_url(root.split('?').next().unwrap()).unwrap();
    let pw = opts.pass().map(str::to_owned);
    let db = format!("win_left_{}", short());
    let server = mysql_async::Pool::new(opts.clone());
    server.get_conn().await.unwrap().query_drop(format!("CREATE DATABASE {db}")).await.unwrap();
    cfg.name = "shop".into();
    cfg.host = Some("localhost".into());
    cfg.user = opts.user().map(str::to_owned);
    cfg.database = Some(db.clone());
    let env = Env::new();
    if let Some(s) = ssh {
        through(&env, &mut cfg, s);
    }
    let typed = SecretInput { ssh: ssh.map(|_| "any".into()), ..Default::default() };
    let cfg = save_in(&env.state, cfg, pw.clone(), typed).await.unwrap();
    let id = cfg.id.clone();
    let tab = env.tab(&id).await;
    for s in [
        "CREATE TABLE p (id int PRIMARY KEY, v varchar(10), updated_at datetime(6))",
        "INSERT INTO p VALUES (1, 'a', '2020-01-01'), (2, 'b', '2020-01-01')",
        "CREATE TABLE c (id int PRIMARY KEY, pid int, CONSTRAINT c_fk FOREIGN KEY (pid) REFERENCES p (id) ON DELETE CASCADE)",
        "INSERT INTO c VALUES (1, 1), (2, 2)",
        "CREATE TRIGGER p_upd BEFORE UPDATE ON p FOR EACH ROW SET NEW.updated_at = NOW(6)",
    ] {
        tab.ok(s).await;
    }
    tab.run_backup("UPDATE p SET v = 'x'", Choice::Auto).await.unwrap();
    let e = env.last(&id);
    // The structure changes since, so the restore swaps the table.
    tab.ok("ALTER TABLE p ADD COLUMN extra int").await;
    drop(tab);
    set_swap_hook(Some(std::sync::Arc::new(|at: &str| assert_ne!(at, "renamed", "stopped here by the test"))));
    // Its directory stays when it is stopped.
    let restoring = std::mem::ManuallyDrop::new(Env::at(env.dir.clone()));
    if let Some(p) = &pw {
        restoring.state.remember_password(&id, p.clone()).await;
    }
    let req = restoring.request(&id, &e);
    let gone = tokio::spawn(async move { backup_restore_in(&restoring.state, &req).await.map(|_| ()) }).await;
    set_swap_hook(None);
    assert!(gone.is_err_and(|e| e.is_panic()), "the restore was stopped at its swap");
    let s = Stopped { env, id, cfg, pw, db, server };
    // The intermediate table was just renamed into place: one under its name again.
    let v = s.record();
    assert_eq!(v.as_array().unwrap().len(), 2, "{v}");
    let made = v[0]["table"].as_str().unwrap();
    assert!(made.starts_with("__dbc_restore_") && v[0].get("repair").is_none(), "{v}");
    let mut c = s.server.get_conn().await.unwrap();
    c.query_drop(format!("CREATE TABLE `{}`.`{made}` (id int PRIMARY KEY)", s.db)).await.unwrap();
    drop(c);
    Some(s)
}

fn through(env: &Env, cfg: &mut ConnectionConfig, ssh: &FakeSsh) {
    env.state.tunnels.env.known_hosts.add_all(&[("127.0.0.1".to_owned(), ssh.port, ssh.key.clone())]).unwrap();
    cfg.ssh = Some(serde_json::from_value(json!({"enabled": true, "host": "127.0.0.1", "port": ssh.port, "user": "u", "auth": "password"})).unwrap());
}

impl Stopped {
    fn file(&self) -> PathBuf {
        self.env.dir.join(format!("backups/own/{}.leftovers.json", self.id))
    }

    fn record(&self) -> Value {
        serde_json::from_slice(&std::fs::read(self.file()).unwrap()).unwrap()
    }

    fn write_record(&self, v: &Value) {
        std::fs::write(self.file(), serde_json::to_vec(v).unwrap()).unwrap();
    }

    /// Saves the connection with other settings.
    async fn change(&self, f: impl FnOnce(&mut ConnectionConfig)) {
        let mut cfg = self.cfg.clone();
        f(&mut cfg);
        let typed = SecretInput { ssh: cfg.ssh.is_some().then(|| "any".into()), ..Default::default() };
        save_in(&self.env.state, cfg, self.pw.clone(), typed).await.unwrap();
    }

    /// Everything in the database: tables with their definitions and rows, triggers.
    async fn server(&self) -> Vec<String> {
        let mut c = self.server.get_conn().await.unwrap();
        let mut out: Vec<String> = c
            .query(format!("SELECT CONCAT(TRIGGER_NAME, ' ON ', EVENT_OBJECT_TABLE) FROM information_schema.TRIGGERS WHERE TRIGGER_SCHEMA = '{}'", self.db))
            .await
            .unwrap();
        for t in self.tables().await {
            let made: Option<(String, String)> = c.query_first(format!("SHOW CREATE TABLE `{}`.`{t}`", self.db)).await.unwrap();
            let rows: Vec<mysql_async::Row> = c.query(format!("SELECT * FROM `{}`.`{t}` ORDER BY id", self.db)).await.unwrap();
            out.push(format!("{}\n{rows:?}", made.unwrap().1));
        }
        out
    }

    async fn tables(&self) -> Vec<String> {
        let mut c = self.server.get_conn().await.unwrap();
        c.query(format!("SELECT TABLE_NAME FROM information_schema.TABLES WHERE TABLE_SCHEMA = '{}' ORDER BY TABLE_NAME", self.db)).await.unwrap()
    }

    /// What the backups page shows.
    async fn shown(&self) -> Value {
        serde_json::to_value(backup_policy_get_in(&self.env.state, &self.id).await.unfinished).unwrap()
    }

    /// The clean-up at start and "check again" both leave the server and the record alone.
    async fn left_alone(&self, from: &str, to: &str) {
        let (server, record) = (self.server().await, std::fs::read(self.file()).unwrap());
        assert_eq!(self.tables().await.len(), 4, "{server:?}");
        let check = async |when: &str, shown: Value| {
            assert!(self.server().await == server, "{when}: the server was changed: {:#?}", self.server().await);
            assert!(std::fs::read(self.file()).unwrap() == record, "{when}: the record was changed: {}", self.record());
            let list = shown.as_array().unwrap();
            assert_eq!(list.len(), 2, "{when}: {shown}");
            for u in list {
                assert_eq!(u["elsewhere"], json!({ "from": from, "to": to }), "{when}: {shown}");
                assert_eq!(u["problems"], json!([]), "{when}");
            }
        };
        clean_leftovers(&self.env.state).await;
        check("at start", self.shown().await).await;
        let again = retry_leftovers(&self.env.state, &self.id).await.unwrap();
        check("check again", serde_json::to_value(again).unwrap()).await;
    }

    async fn finished(&self) {
        assert_eq!(self.tables().await, ["c", "p"]);
        let s = self.server().await;
        assert_eq!(s[0], "p_upd ON p");
        assert!(s[1].contains("CONSTRAINT `c_fk` FOREIGN KEY (`pid`) REFERENCES `p` (`id`) ON DELETE CASCADE"), "{}", s[1]);
        assert_eq!((self.record(), self.shown().await), (json!([]), json!([])));
    }

    async fn drop_database(self) {
        self.server.get_conn().await.unwrap().query_drop(format!("DROP DATABASE {}", self.db)).await.unwrap();
        self.server.disconnect().await.unwrap();
    }
}

const NEEDS: &str = "needs TEST_MYSQL_URL and TEST_MYSQL_ROOT_URL (creating triggers needs root)";

/// Another address of the same server: for DBCubby another one, so what is done there by mistake
/// is seen here.
#[tokio::test]
async fn on_another_server_nothing_is_done_until_it_is_changed_back() {
    let _one = ONE.lock().await;
    let Some(s) = stopped(None).await else { return skipped("backup_leftover_place", NEEDS) };
    let port = s.cfg.port.unwrap();
    s.change(|c| c.host = Some("127.0.0.1".into())).await;
    s.left_alone(&format!("shop · localhost:{port}"), &format!("shop · 127.0.0.1:{port}")).await;
    // Back, also under another name.
    s.change(|c| c.name = "shop 2".into()).await;
    assert_eq!(s.shown().await, json!([]), "not known to be unfinished before it is tried");
    clean_leftovers(&s.env.state).await;
    s.finished().await;
    assert_eq!(repaired(&s.env.state.backups, &s.id).len(), 1);
    s.drop_database().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn another_ssh_server_is_another_server() {
    let _one = ONE.lock().await;
    let (a, b) = (FakeSsh::start().await, FakeSsh::start().await);
    let Some(s) = stopped(Some(&a)).await else { return skipped("backup_leftover_place ssh", NEEDS) };
    s.change(|c| through(&s.env, c, &b)).await;
    let shown = s.shown().await;
    let (from, to) = (shown[0]["elsewhere"]["from"].as_str().unwrap_or_default(), shown[0]["elsewhere"]["to"].as_str().unwrap_or_default());
    s.left_alone(from, to).await;
    assert!(from.contains(&format!("u@127.0.0.1:{}", a.port)) && to.contains(&format!("u@127.0.0.1:{}", b.port)), "{shown}");
    s.change(|_| {}).await;
    assert_eq!(retry_leftovers(&s.env.state, &s.id).await.unwrap().len(), 0);
    s.finished().await;
    s.drop_database().await;
}

/// A record of 1.15.1 and before doesn't say where: handled as it was.
#[tokio::test]
async fn a_record_without_a_place_is_handled_as_before() {
    let _one = ONE.lock().await;
    let Some(s) = stopped(None).await else { return skipped("backup_leftover_place old record", NEEDS) };
    let mut v = s.record();
    for l in v.as_array_mut().unwrap() {
        l.as_object_mut().unwrap().remove("origin");
    }
    s.write_record(&v);
    s.change(|c| c.host = Some("127.0.0.1".into())).await;
    clean_leftovers(&s.env.state).await;
    s.finished().await;
    s.drop_database().await;
}

/// The settings a restore was confirmed for are the ones that open its connection.
#[tokio::test]
async fn settings_changed_after_they_were_read_dont_open_a_connection() {
    let env = Env::new();
    let id = env.sqlite_conn().await;
    let read = env.state.saved(&id).await.unwrap();
    env.state.open_saved(&read, None).await.unwrap().base().close().await.unwrap();
    let other = env.dir.join("other.sqlite");
    rusqlite::Connection::open(&other).unwrap().execute_batch("PRAGMA user_version = 0").unwrap();
    env.state.store.upsert(ConnectionConfig { file_path: Some(other.to_string_lossy().into_owned()), ..read.0.clone() }).await.unwrap();
    let e = env.state.open_saved(&read, None).await.err().unwrap();
    assert_eq!(e.code.as_deref(), Some("CONNECTION_CHANGED"));
}
