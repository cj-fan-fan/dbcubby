//! Saving a connection writes two files, the connection list and the passwords. These tests make
//! one of them fail, or connect while they are being written, and look at what two fake servers
//! really receive: a server never gets the other one's password, and a save that failed can be
//! tried again without a second connection appearing.
//!
//! Nothing outside a temporary folder and 127.0.0.1 is touched.
#![allow(clippy::disallowed_methods)]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use db_client_lib::commands::connfile::{import_apply_in, import_open_in, PendingImports};
use db_client_lib::commands::connections::{save_all, save_in, SecretInput, ToSave};
use db_client_lib::commands::project::{create_from_scan, scan_in, update_from_scan, CreateItem, ProjectScans};
use db_client_lib::drivers::DbKind;
use db_client_lib::error::DbError;
use db_client_lib::notes::Notes;
use db_client_lib::ssh::known_hosts::KnownHosts;
use db_client_lib::ssh::SshEnv;
use db_client_lib::state::AppState;
use db_client_lib::store::config::{ConfigStore, ConnectionConfig, Environment, SslMode};
use db_client_lib::store::connfile::{self, ImportReport, KdfParams, Payload};
use db_client_lib::store::favorites::Favorites;
use db_client_lib::store::history::History;
use db_client_lib::store::projects::Projects;
use db_client_lib::store::secrets::Secrets;
use db_client_lib::store::settings::Settings;
use db_client_lib::store::virtual_relations::VirtualRelations;

#[path = "common/fake.rs"]
mod fake;
#[path = "common/hold.rs"]
mod hold;
use fake::{Fake, FakeSsh};

struct Env {
    state: Arc<AppState>,
    dir: PathBuf,
}

impl Drop for Env {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn env() -> Env {
    let dir = std::env::temp_dir().join(format!("win_save_{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(&dir).unwrap();
    let store = ConfigStore::load(&dir).unwrap();
    let secrets = Secrets::dev_file(dir.join("passwords.json"));
    let ssh = Arc::new(SshEnv::new(KnownHosts { read_only: vec![], app_file: dir.join("known_hosts") }));
    let settings = Settings::load(&dir);
    let history = History::open(&dir, settings.clone()).unwrap();
    let state = Arc::new(AppState::new(store, secrets, ssh, history, Favorites::load(&dir), settings));
    Env { state, dir }
}

fn redis(name: &str, port: u16) -> ConnectionConfig {
    ConnectionConfig {
        id: String::new(),
        name: name.into(),
        kind: DbKind::Redis,
        color: None,
        environment: Environment::Dev,
        host: Some("127.0.0.1".into()),
        port: Some(port),
        user: None,
        database: None,
        ssl_mode: Some(SslMode::Disable),
        save_password: true,
        show_system_databases: false,
        file_path: None,
        uri: None,
        auth_source: None,
        key_separator: None,
        ssh: None,
        tls: None,
        connect_timeout_secs: Some(5),
        manual_commit: None,
        transaction_pool: None,
        redis: None,
    }
}

/// The file can't be read or replaced until `free` (another program holds it, the disk is full).
struct Stuck(PathBuf);

impl Stuck {
    fn new(path: PathBuf) -> Self {
        std::fs::rename(&path, path.with_extension("aside")).unwrap();
        std::fs::create_dir_all(path.join("x")).unwrap();
        Self(path)
    }
    fn passwords(e: &Env) -> Self {
        Self::new(e.dir.join("passwords.json"))
    }
    fn list(e: &Env) -> Self {
        Self::new(e.dir.join("connections.json"))
    }
    fn free(self) {
        std::fs::remove_dir_all(&self.0).unwrap();
        std::fs::rename(self.0.with_extension("aside"), &self.0).unwrap();
    }
}

async fn save(e: &Env, c: &ConnectionConfig, pw: Option<&str>) -> Result<ConnectionConfig, String> {
    save_in(&e.state, c.clone(), pw.map(str::to_owned), SecretInput::default()).await.map_err(|e| e.message)
}

async fn names(e: &Env) -> Vec<String> {
    e.state.store.list().await.into_iter().map(|c| c.name).collect()
}

fn stored(e: &Env) -> String {
    std::fs::read_to_string(e.dir.join("passwords.json")).unwrap_or_default()
}

#[tokio::test]
async fn trying_again_makes_no_second_connection() {
    let e = env();
    save(&e, &redis("other", 1), Some("other-pw")).await.unwrap();
    let stuck = Stuck::passwords(&e);
    for _ in 0..2 {
        assert!(save(&e, &redis("new", 1), Some("new-pw")).await.is_err());
    }
    assert_eq!(names(&e).await, ["other"], "not saved, and nothing in the list");
    stuck.free();
    let c = save(&e, &redis("new", 1), Some("new-pw")).await.unwrap();
    assert_eq!(names(&e).await, ["other", "new"]);
    assert_eq!(e.state.secrets.get_password(&c.id).unwrap().as_deref(), Some("new-pw"));
}

#[tokio::test]
async fn a_new_host_never_gets_the_old_password() {
    let (e, old, new) = (env(), Fake::start(), Fake::start());
    let c = save(&e, &redis("c", old.port), Some("old-pw")).await.unwrap();
    let moved = ConnectionConfig { port: Some(new.port), ..c.clone() };
    let stuck = Stuck::passwords(&e);
    assert!(save(&e, &moved, Some("new-pw")).await.is_err());
    stuck.free();
    e.state.meta(&c.id, None).await.unwrap();
    assert_eq!((old.passwords(), new.passwords()), (vec!["old-pw".to_owned()], vec![]), "still the old pair");
    e.state.disconnect(&c.id).await;
    // Trying again moves both.
    save(&e, &moved, Some("new-pw")).await.unwrap();
    e.state.meta(&c.id, None).await.unwrap();
    assert_eq!((old.passwords(), new.passwords()), (vec!["old-pw".to_owned()], vec!["new-pw".to_owned()]));
}

/// Reconnecting all the time (a tab, an agent, a scheduled task) while the host and the password
/// change: whatever is read is one pair. With a pause between two connections: each one uses up
/// a local port for half a minute, and without it a few runs in a row used up all the Mac has.
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn connecting_during_a_save_reads_one_pair() {
    let (e, a, b) = (env(), Fake::start(), Fake::start());
    let c = save(&e, &redis("c", a.port), Some("pw-of-a")).await.unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let tasks: Vec<_> = (0..4)
        .map(|i| {
            let (s, id, stop) = (e.state.clone(), c.id.clone(), stop.clone());
            tokio::spawn(async move {
                while !stop.load(Ordering::SeqCst) {
                    tokio::time::sleep(Duration::from_millis(3)).await;
                    let conn = match i % 2 {
                        0 => s.open_dedicated(&id, None).await,
                        _ => match s.open_session(&id, None).await {
                            Ok(sid) => {
                                let _ = s.close_session(&sid).await;
                                continue;
                            }
                            Err(_) => continue,
                        },
                    };
                    if let Ok(conn) = conn {
                        let _ = conn.base().close().await;
                    }
                }
            })
        })
        .collect();
    for i in 0..200 {
        let (port, pw) = if i % 2 == 0 { (b.port, "pw-of-b") } else { (a.port, "pw-of-a") };
        save(&e, &ConnectionConfig { port: Some(port), ..c.clone() }, Some(pw)).await.unwrap();
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    stop.store(true, Ordering::SeqCst);
    for t in tasks {
        t.await.unwrap();
    }
    assert_eq!(a.passwords(), ["pw-of-a"]);
    assert_eq!(b.passwords(), ["pw-of-b"]);
}

fn project(e: &Env, port: u16, pw: &str) -> PathBuf {
    let dir = e.dir.join("project");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("package.json"), "{\"name\":\"win-save\"}\n").unwrap();
    std::fs::write(dir.join(".env"), format!("REDIS_URL=redis://:{pw}@127.0.0.1:{port}/0\n")).unwrap();
    std::fs::write(dir.join(".env.local"), format!("REDIS_URL=redis://second:{pw}@127.0.0.1:{port}/0\n")).unwrap();
    dir
}

async fn scan(e: &Env, s: &ProjectScans, p: &Projects, dir: &Path) -> Vec<(String, String)> {
    let v = scan_in(&e.state, s, p, "s".into(), dir.display().to_string()).await.unwrap();
    v.found.iter().map(|f| (f.id.clone(), f.source_key.clone())).collect()
}

#[tokio::test]
async fn connections_from_a_project_come_whole_or_not_at_all() {
    let (e, old, new) = (env(), Fake::start(), Fake::start());
    save(&e, &redis("other", 1), Some("other-pw")).await.unwrap();
    let (scans, projects) = (ProjectScans::default(), Projects::load(&e.dir));
    let dir = project(&e, old.port, "old-pw");
    let found = scan(&e, &scans, &projects, &dir).await;
    assert_eq!(found.len(), 2, "{found:?}");
    let items: Vec<CreateItem> = found.iter().map(|(id, k)| CreateItem { id: id.clone(), name: k.clone(), environment: Environment::Dev }).collect();

    let stuck = Stuck::passwords(&e);
    for _ in 0..2 {
        assert!(create_from_scan(&e.state, &scans, &projects, "s", &items).await.is_err());
    }
    assert_eq!(names(&e).await, ["other"]);
    stuck.free();
    let made = create_from_scan(&e.state, &scans, &projects, "s", &items).await.unwrap();
    assert_eq!(names(&e).await.len(), 3);

    // The project moved to another server, with another password.
    project(&e, new.port, "new-pw");
    let found = scan(&e, &scans, &projects, &dir).await;
    let ids: Vec<String> = found.iter().map(|f| f.0.clone()).collect();
    let conns: Vec<String> = made.iter().map(|c| c.id.clone()).collect();
    let stuck = Stuck::passwords(&e);
    assert!(update_from_scan(&e.state, &scans, &projects, "s", &ids, &conns, &[]).await.is_err());
    stuck.free();
    for id in &conns {
        e.state.meta(id, None).await.unwrap();
    }
    assert_eq!((old.passwords(), new.passwords()), (vec!["old-pw".to_owned()], vec![]));
    update_from_scan(&e.state, &scans, &projects, "s", &ids, &conns, &[]).await.unwrap();
    for id in &conns {
        e.state.meta(id, None).await.unwrap();
    }
    assert_eq!((old.passwords(), new.passwords()), (vec!["old-pw".to_owned()], vec!["new-pw".to_owned()]));
}

/// The other half fails: the passwords are written, the list can't be.
#[tokio::test]
async fn when_the_list_cant_be_written_the_passwords_go_back() {
    let (e, old, new) = (env(), Fake::start(), Fake::start());
    let c = save(&e, &redis("c", old.port), Some("old-pw")).await.unwrap();
    let before = stored(&e);
    let stuck = Stuck::list(&e);
    let moved = ConnectionConfig { port: Some(new.port), ..c.clone() };
    assert!(save(&e, &moved, Some("new-pw")).await.is_err());
    assert!(save(&e, &redis("new", new.port), Some("new-pw")).await.is_err());
    // Not saved, typed this time only: what was typed is forgotten too.
    assert!(save(&e, &ConnectionConfig { save_password: false, ..moved.clone() }, Some("new-pw")).await.is_err());
    assert_eq!(stored(&e), before, "the old password is back, nothing of the new connection stays");
    stuck.free();
    e.state.meta(&c.id, None).await.unwrap();
    assert_eq!((old.passwords(), new.passwords()), (vec!["old-pw".to_owned()], vec![]));
    save(&e, &moved, Some("new-pw")).await.unwrap();
    assert_eq!(names(&e).await, ["c"]);
}

/// A name or a color has nothing to do with the passwords: they are not even read (on macOS
/// that could ask for permission).
#[tokio::test]
async fn a_new_name_leaves_the_passwords_alone() {
    let e = env();
    let c = save(&e, &redis("c", 1), Some("pw")).await.unwrap();
    let mut tunneled = redis("ssh", 1);
    tunneled.ssh = serde_json::from_value(serde_json::json!({"enabled": true, "host": "h", "port": 22, "user": "u", "auth": "password"})).unwrap();
    let t = save(&e, &tunneled, Some("pw2")).await.unwrap();
    // A new start of the app: nothing read yet, and the file can't be read.
    let again = Secrets::dev_file(e.dir.join("passwords.json"));
    let state = AppState::new(
        ConfigStore::load(&e.dir).unwrap(),
        again,
        Arc::new(SshEnv::new(KnownHosts { read_only: vec![], app_file: e.dir.join("known_hosts") })),
        History::open(&e.dir, Settings::load(&e.dir)).unwrap(),
        Favorites::load(&e.dir),
        Settings::load(&e.dir),
    );
    let stuck = Stuck::passwords(&e);
    for c in [c, t] {
        let next = ConnectionConfig { name: format!("{} renamed", c.name), color: Some("red".into()), ..c };
        save_in(&state, next, None, SecretInput::default()).await.unwrap();
    }
    stuck.free();
    assert_eq!(state.store.list().await.len(), 2);
}

fn through(c: &ConnectionConfig, ssh: &FakeSsh) -> ConnectionConfig {
    let hop = serde_json::json!({"enabled": true, "host": "127.0.0.1", "port": ssh.port, "user": "u", "auth": "password"});
    ConnectionConfig { ssh: Some(serde_json::from_value(hop).unwrap()), ..c.clone() }
}

/// Between a save and the moment the old connections are closed, the old SSH tunnel is still
/// there: it leads to the old server, so nothing meant for the new one may use it (and the other
/// way round, for somebody who started with the old settings).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_tunnel_is_only_used_for_the_server_it_leads_to() {
    let (e, old, new) = (env(), Fake::start(), Fake::start());
    let (ssh, other) = (FakeSsh::start().await, FakeSsh::start().await);
    let keys = [&ssh, &other].map(|s| ("127.0.0.1".to_owned(), s.port, s.key.clone()));
    e.state.tunnels.env.known_hosts.add_all(&keys).unwrap();
    let typed = SecretInput { ssh: Some("ssh-pw".into()), ..Default::default() };
    let c = save_in(&e.state, through(&redis("c", old.port), &ssh), Some("old-pw".into()), typed).await.unwrap();
    e.state.meta(&c.id, None).await.unwrap();
    let before = e.state.saved(&c.id).await.unwrap();
    assert_eq!(old.passwords(), ["old-pw"]);

    // Saved, the old connections not closed yet: another database behind the same SSH server.
    let moved = ConnectionConfig { port: Some(new.port), ..c.clone() };
    let item = ToSave { config: moved.clone(), password: Some("new-pw".into()), secrets: SecretInput::default() };
    save_all(&e.state, vec![item]).await.unwrap();
    e.state.open_dedicated(&c.id, None).await.unwrap();
    assert_eq!((old.passwords(), new.passwords()), (vec!["old-pw".to_owned()], vec!["new-pw".to_owned()]));
    // Somebody still has the old pair.
    e.state.open_pair(&before, None).await.unwrap();
    assert_eq!((old.passwords(), new.passwords()), (vec!["old-pw".to_owned()], vec!["new-pw".to_owned()]));
    // Neither closed the other's, and another SSH server is another way too.
    assert_eq!(e.state.tunnels.events().await.len(), 2);
    let item = ToSave { config: through(&moved, &other), password: None, secrets: SecretInput::default() };
    save_all(&e.state, vec![item]).await.unwrap();
    e.state.open_dedicated(&c.id, None).await.unwrap();
    let ports: Vec<u16> = e.state.tunnels.events().await.iter().map(|t| t.local_port).collect();
    assert_eq!(ports.len(), 3);

    // Disconnecting closes every one of them.
    e.state.disconnect(&c.id).await;
    assert!(e.state.tunnels.events().await.is_empty());
    for p in ports {
        assert!(std::net::TcpStream::connect(("127.0.0.1", p)).is_err(), "port {p} is closed");
    }
}

/// Another database, or the agents' own account, is still the same way: one tunnel.
#[test]
fn the_same_server_is_the_same_tunnel() {
    let hop = serde_json::json!({"enabled": true, "host": "h", "user": "u", "auth": "password"});
    let c = ConnectionConfig {
        kind: DbKind::Mongodb,
        uri: Some("mongodb://me@db:27017/a".into()),
        ssh: Some(serde_json::from_value(hop).unwrap()),
        ..redis("c", 1)
    };
    let route = |c: &ConnectionConfig| db_client_lib::connect::route(c).unwrap();
    let agent = db_client_lib::agent::conns::with_user(&c, "reader");
    assert_ne!(agent.uri, c.uri);
    assert_eq!(route(&agent), route(&c));
    assert_eq!(route(&ConnectionConfig { database: Some("b".into()), name: "n".into(), ..c.clone() }), route(&c));
    assert_ne!(route(&ConnectionConfig { uri: Some("mongodb://me@db2:27017/a".into()), ..c.clone() }), route(&c));
    assert_ne!(route(&ConnectionConfig { ssl_mode: Some(SslMode::Require), ..c.clone() }), route(&c), "how it checks the certificate");
}

/// What agents, Ask and the foreign-key names may do is judged from settings read a moment
/// before. The connection they then use is one made with exactly those settings.
#[tokio::test]
async fn a_pool_connects_only_with_the_settings_that_were_judged() {
    use db_client_lib::agent::access::ConnAccess;
    use db_client_lib::agent::conns::Conns;
    let (e, prod, dev) = (env(), Fake::start(), Fake::start());
    let was = ConnectionConfig { environment: Environment::Prod, ..redis("c", prod.port) };
    let was = save(&e, &was, Some("prod-pw")).await.unwrap();
    let pool = Conns::default();
    let get = |cfg: ConnectionConfig| {
        let (e, pool) = (&e, &pool);
        async move { pool.get(&e.state, &cfg, &ConnAccess::default(), None, true, Duration::from_secs(5)).await }
    };
    let first = get(was.clone()).await.unwrap();
    assert!(Arc::ptr_eq(&first, &get(was.clone()).await.unwrap()), "kept and used again");

    // It is a development connection now, on another server. The pool hasn't been told yet.
    let now = ConnectionConfig { environment: Environment::Dev, port: Some(dev.port), ..was.clone() };
    let item = ToSave { config: now.clone(), password: Some("dev-pw".into()), secrets: SecretInput::default() };
    save_all(&e.state, vec![item]).await.unwrap();
    // Judged as development (no approval needed): never the production connection of before.
    let second = get(now.clone()).await.unwrap();
    assert!(!Arc::ptr_eq(&first, &second), "the write would have gone to production");
    second.conn.key_value().unwrap().databases().await.ok();
    assert_eq!(dev.passwords(), ["dev-pw"]);
    // Judged before the change: refused, and nobody gets anything.
    let Err(err) = get(was).await else { panic!("judged with other settings") };
    assert_eq!(err.code.as_deref(), Some("CONNECTION_CHANGED"));
    assert_eq!((prod.passwords(), dev.passwords()), (vec!["prod-pw".to_owned()], vec!["dev-pw".to_owned()]));
    assert!(Arc::ptr_eq(&second, &get(now).await.unwrap()), "and the right one is still there");
}

/// A snapshot taken while its connection was pointed at another database is not kept: it would
/// pass for that one's. The next round takes a right one.
#[tokio::test]
async fn a_snapshot_of_the_server_of_before_is_dropped() {
    use db_client_lib::backup::policy::ConnPolicy;
    let e = env();
    let make = |name: &str, rows: u32| {
        let p = e.dir.join(name);
        let db = rusqlite::Connection::open(&p).unwrap();
        db.execute_batch(&format!(
            "create table t(id integer primary key, v text); with recursive n(i) as (select 1 union all select i+1 from n where i<{rows}) insert into t select i, hex(zeroblob(400)) from n;"
        ))
        .unwrap();
        p.display().to_string()
    };
    let (a, b) = (make("a.sqlite", 40_000), make("b.sqlite", 10));
    let cfg = ConnectionConfig { kind: DbKind::Sqlite, file_path: Some(a), host: None, port: None, save_password: false, ..redis("c", 1) };
    let c = save(&e, &cfg, None).await.unwrap();
    e.state.backups.policy.set(&c.id, ConnPolicy { snapshot: true, ..ConnPolicy::default() }).unwrap();

    let tmp = e.state.backups.store.tmp_dir();
    let moved = async {
        // The copy has begun.
        while std::fs::read_dir(&tmp).map(|d| d.count()).unwrap_or(0) == 0 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        save(&e, &ConnectionConfig { file_path: Some(b.clone()), ..c.clone() }, None).await.unwrap();
    };
    let (n, ()) = tokio::join!(db_client_lib::backup::snapshot::run_due(&e.state), moved);
    assert_eq!(n, 1);
    assert!(e.state.backups.store.list(&c.id).unwrap().is_empty(), "the other file's rows, under this connection");
    // Due again at once, and now it is b.
    assert_eq!(db_client_lib::backup::snapshot::run_due(&e.state).await, 1);
    let list = e.state.backups.store.list(&c.id).unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(db_client_lib::backup::snapshot::run_due(&e.state).await, 0, "not again");
    // A new name meanwhile is no other database.
    let one = e.state.backups.store.list(&c.id).unwrap().len();
    let named = async {
        tokio::time::sleep(Duration::from_millis(2)).await;
        let now = e.state.store.get(&c.id).await.unwrap();
        save(&e, &ConnectionConfig { name: "renamed".into(), ..now }, None).await.unwrap();
    };
    let (r, ()) = tokio::join!(db_client_lib::commands::backup::backup_snapshot_now_in(&e.state, &c.id), named);
    r.unwrap();
    assert_eq!(e.state.backups.store.list(&c.id).unwrap().len(), one + 1);
}

async fn until(what: &str, f: impl Fn() -> bool) {
    for _ in 0..2500 {
        if f() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    panic!("{what}: not in 5 s");
}

/// A connection begun with the old settings that only gets through after the save has closed the
/// old ones: what is done on it must not reach the old server.
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn a_late_connection_is_made_again_with_the_new_settings() {
    for ssh in [false, true] {
        let (e, old, new) = (env(), Fake::start(), Fake::start());
        let server = FakeSsh::start().await;
        e.state.tunnels.env.known_hosts.add_all(&[("127.0.0.1".to_owned(), server.port, server.key.clone())]).unwrap();
        let cfg = redis("c", old.port);
        let cfg = if ssh { through(&cfg, &server) } else { cfg };
        let typed = SecretInput { ssh: ssh.then(|| "ssh-pw".into()), ..Default::default() };
        let c = save_in(&e.state, cfg, Some("old-pw".into()), typed).await.unwrap();

        old.hold(true);
        let open = |how: u8| {
            let (s, id) = (e.state.clone(), c.id.clone());
            tokio::spawn(async move {
                match how {
                    0 => s.meta(&id, None).await,
                    1 => s.session(&s.open_session(&id, None).await?).await,
                    _ => s.open_dedicated(&id, None).await,
                }
            })
        };
        let late: Vec<_> = (0..3).map(open).collect();
        until("three logins on the old server", || old.got.lock().unwrap().iter().filter(|c| c[0] == "AUTH").count() == 3).await;
        let moved = ConnectionConfig { port: Some(new.port), ..c.clone() };
        // The save closes what is open, which waits for nobody.
        let saving = { let (s, m) = (e.state.clone(), moved.clone()); tokio::spawn(async move { save_in(&s, m, Some("new-pw".into()), SecretInput::default()).await }) };
        tokio::time::timeout(Duration::from_secs(5), saving).await.expect("the save waits").unwrap().unwrap();
        old.hold(false);
        let mut conns = Vec::new();
        for l in late {
            conns.push(l.await.unwrap().unwrap());
        }
        old.work();
        new.work();
        for c in &conns {
            let _ = c.key_value().unwrap().databases().await;
        }
        assert_eq!(old.work(), 0, "ssh {ssh}: the old server still gets what is meant for the new one");
        assert!(new.work() >= 3, "ssh {ssh}");
        assert_eq!((old.passwords(), new.passwords()), (vec!["old-pw".to_owned()], vec!["new-pw".to_owned()]));
        assert_eq!(e.state.tunnels.events().await.len(), usize::from(ssh), "the late one's tunnel is closed too");
    }
}

/// Changed again while it connects again: it says so and gives up.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_late_connection_is_made_again_only_once() {
    let (e, a, b, last) = (env(), Fake::start(), Fake::start(), Fake::start());
    let c = save(&e, &redis("c", a.port), Some("a")).await.unwrap();
    a.hold(true);
    b.hold(true);
    let (s, id) = (e.state.clone(), c.id.clone());
    let late = tokio::spawn(async move { s.meta(&id, None).await.map(|_| ()) });
    until("a", || !a.passwords().is_empty()).await;
    save(&e, &ConnectionConfig { port: Some(b.port), ..c.clone() }, Some("b")).await.unwrap();
    a.hold(false);
    until("b", || !b.passwords().is_empty()).await;
    save(&e, &ConnectionConfig { port: Some(last.port), ..c.clone() }, Some("last")).await.unwrap();
    b.hold(false);
    assert_eq!(late.await.unwrap().unwrap_err().code.as_deref(), Some("CONNECTION_CHANGED"));
    assert!(last.passwords().is_empty());
    e.state.meta(&c.id, None).await.unwrap();
    assert_eq!((a.passwords(), b.passwords(), last.passwords()), (vec!["a".to_owned()], vec!["b".to_owned()], vec!["last".to_owned()]));
}

/// The same when its file can't be deleted: still "the connection was changed", and the one left
/// in the list says where it is from, so restoring it into the new database asks for the name.
#[tokio::test]
async fn a_snapshot_left_from_before_asks_for_the_name() {
    use db_client_lib::commands::backup::{backup_preview_in, backup_restore_in};
    let e = env();
    let make = |name: &str, rows: u32| {
        let p = e.dir.join(name);
        rusqlite::Connection::open(&p)
            .unwrap()
            .execute_batch(&format!(
                "create table t(id integer primary key, v text); with recursive n(i) as (select 1 union all select i+1 from n where i<{rows}) insert into t select i, hex(zeroblob(400)) from n;"
            ))
            .unwrap();
        p.display().to_string()
    };
    let (a, b) = (make("a.sqlite", 40_000), make("b.sqlite", 10));
    let cfg = ConnectionConfig { kind: DbKind::Sqlite, file_path: Some(a.clone()), host: None, port: None, save_password: false, ..redis("c", 1) };
    let c = save(&e, &cfg, None).await.unwrap();
    let data = e.dir.join("backups").join("data").join(&c.id);
    // Opened by another program the moment it appears.
    let grab = std::thread::spawn(move || loop {
        let file = std::fs::read_dir(&data).ok().and_then(|d| d.flatten().map(|f| f.path()).find(|p| p.extension().is_some_and(|x| x == "dbcbak")));
        if let Some(f) = file {
            return hold::hold(&f);
        }
        std::thread::yield_now();
    });
    let tmp = e.state.backups.store.tmp_dir();
    let moved = async {
        while std::fs::read_dir(&tmp).map(|d| d.count()).unwrap_or(0) == 0 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        save(&e, &ConnectionConfig { file_path: Some(b.clone()), ..c.clone() }, None).await.unwrap();
    };
    let cancel = AtomicBool::new(false);
    let (r, ()) = tokio::join!(db_client_lib::backup::snapshot::take(&e.state, &c.id, true, &cancel), moved);
    let err = r.unwrap_err();
    assert_eq!(err.code.as_deref(), Some(db_client_lib::backup::snapshot::CHANGED), "{err}");
    let held = grab.join().unwrap();
    let list = e.state.backups.store.list(&c.id).unwrap();
    assert_eq!(list.len(), 1, "its file is in use");
    assert_eq!(list[0].origin.file.as_deref(), Some(a.as_str()));
    let req = serde_json::from_value(serde_json::json!({ "entryId": list[0].id, "backupConnId": c.id, "connId": c.id })).unwrap();
    let p = backup_preview_in(&e.state, &req).await.unwrap();
    assert!(p.other_place.is_some() && p.confirm_name.is_some());
    let err = backup_restore_in(&e.state, &req).await.unwrap_err();
    assert!(err.code.as_deref().is_some_and(|c| c.contains("CONFIRM")), "{err} {:?}", err.code);
    let n: i64 = rusqlite::Connection::open(&b).unwrap().query_row("select count(*) from t", [], |r| r.get(0)).unwrap();
    assert_eq!(n, 10, "untouched");
    drop(held);
}

/// Imports a `.dbconn` file with these settings and password over the connection with the same id;
/// `more`: the entry's notes and virtual relations, and `hosts`, the trusted SSH servers.
async fn import(e: &Env, pending: &PendingImports, cfg: &ConnectionConfig, pw: &str, mut more: serde_json::Value, vrels: Option<&VirtualRelations>, notes: Option<&Notes>) -> Result<ImportReport, DbError> {
    let mut entry = serde_json::json!({ "config": cfg, "secrets": { "password": pw, "ssh": "ssh-pw" } });
    let known_hosts = serde_json::from_value(more["hosts"].take()).unwrap_or_default();
    entry.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
    let p = Payload { connections: vec![serde_json::from_value(entry).unwrap()], known_hosts, ..Default::default() };
    let path = e.dir.join("x.dbconn");
    std::fs::write(&path, connfile::encode(&p, Some("passphrase-1"), KdfParams { memory_kib: 8 * 1024, iterations: 1, parallelism: 1 }).unwrap()).unwrap();
    let open = import_open_in(&e.state, pending, path.display().to_string(), Some("passphrase-1".into())).await.unwrap();
    let choice = serde_json::from_value(serde_json::json!([{ "index": 0, "choice": "overwrite" }])).unwrap();
    import_apply_in(&e.state, pending, &open.token, choice, vrels, notes).await
}

/// A file imported over a connection whose password was only typed: who connects the moment the
/// new settings can be read, also while the notes are still being written, has the file's password.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_import_forgets_the_password_typed_for_the_old_host() {
    let (e, old, new) = (env(), Fake::start(), Fake::start());
    let typed = ConnectionConfig { save_password: false, ..redis("c", old.port) };
    let c = save(&e, &typed, Some("typed-for-old")).await.unwrap();
    e.state.meta(&c.id, None).await.unwrap();
    let notes = Notes::new(&e.dir);
    // Agents and Ask are told like this, as soon as the save is over.
    let state = Arc::downgrade(&e.state);
    let dir = e.dir.join("notes");
    let seen = Arc::new(AtomicBool::new(false));
    let told = seen.clone();
    e.state.store.on_change(Arc::new(move |c| {
        let (state, dir, told) = (state.clone(), dir.clone(), told.clone());
        Box::pin(async move {
            assert!(!dir.join(format!("{}.json", c.id)).exists(), "the notes come after");
            let Some(s) = state.upgrade() else { return };
            s.open_dedicated(&c.id, None).await.unwrap().base().close().await.unwrap();
            told.store(true, Ordering::SeqCst);
        })
    }));
    let moved = ConnectionConfig { port: Some(new.port), save_password: true, ..c.clone() };
    let more = serde_json::json!({ "notes": { "0": { "tables": [{ "name": "t", "text": "what it is for" }] } } });
    let r = import(&e, &PendingImports::default(), &moved, "pw-of-new", more, None, Some(&notes)).await.unwrap();
    assert!(r.notes == 1 && seen.load(Ordering::SeqCst), "{r:?}");
    // (The old connection was closed: a new one is opened.)
    e.state.meta(&c.id, None).await.unwrap();
    assert_eq!((old.passwords(), new.passwords()), (vec!["typed-for-old".to_owned()], vec!["pw-of-new".to_owned()]));
}

/// The file's settings are in the list, the next part of the import fails, and the list can't go
/// back: then the passwords stay the file's too, and the import says what is missing.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_import_that_cant_be_undone_keeps_settings_and_passwords_together() {
    let key = |n: String| serde_json::json!({ "name": n });
    // Enough to write that the list can be held meanwhile.
    let relations: Vec<_> = (0..2_000)
        .map(|i| serde_json::json!({ "id": format!("v:{i}"), "from": key(format!("a{i}")), "fromColumns": ["b"], "to": key(format!("c{i}")), "toColumns": ["id"] }))
        .collect();
    let more = |ssh: &FakeSsh| {
        let host = serde_json::json!({ "host": "127.0.0.1", "port": ssh.port, "key": ssh.key.to_openssh().unwrap() });
        serde_json::json!({ "virtualRelations": { "0": { "relations": relations } }, "hosts": [host] })
    };
    let ssh = FakeSsh::start().await;
    // What can't be written: the relations, or the trusted SSH servers after them.
    let mut left = vec!["virtual_relations.json", "known_hosts"];
    for _ in 0..40 {
        let Some(stuck) = left.last() else { return };
        let (e, old, new) = (env(), Fake::start(), Fake::start());
        let vrels = VirtualRelations::load(&e.dir);
        let typed = SecretInput { ssh: Some("ssh-pw".into()), ..Default::default() };
        let c = save_in(&e.state, through(&redis("c", old.port), &ssh), Some("pw-of-old".into()), typed).await.unwrap();
        std::fs::create_dir_all(e.dir.join(stuck).join("x")).unwrap();
        let (list, mark) = (e.dir.join("connections.json"), format!(": {},", new.port));
        let over = Arc::new(AtomicBool::new(false));
        let stop = over.clone();
        let holding = std::thread::spawn(move || {
            while !stop.load(Ordering::SeqCst) {
                if std::fs::read_to_string(&list).is_ok_and(|t| t.contains(&mark)) {
                    return Some(hold::hold(&list));
                }
            }
            None
        });
        let pending = PendingImports::default();
        let moved = ConnectionConfig { port: Some(new.port), ..c.clone() };
        let r = import(&e, &pending, &moved, "pw-of-new", more(&ssh), Some(&vrels), None).await;
        over.store(true, Ordering::SeqCst);
        let held = holding.join().unwrap();
        let now = e.state.store.get(&c.id).await.unwrap();
        if *stuck == "known_hosts" {
            std::fs::remove_dir_all(e.dir.join(stuck)).unwrap();
            e.state.tunnels.env.known_hosts.add_all(&[("127.0.0.1".into(), ssh.port, ssh.key.clone())]).unwrap();
        }
        e.state.open_dedicated(&c.id, None).await.unwrap();
        drop(held);
        if now.port == Some(old.port) {
            assert!(r.is_err(), "held too late: all of it went back");
            assert_eq!((old.passwords(), new.passwords()), (vec!["pw-of-old".to_owned()], vec![]));
            continue;
        }
        assert_eq!((old.passwords(), new.passwords()), (vec![], vec!["pw-of-new".to_owned()]), "{r:?}");
        let r = r.unwrap();
        assert!(r.overwritten == ["c"] && r.incomplete.len() == 1, "{r:?}");
        assert_eq!((r.virtual_relations, r.host_keys_added), if *stuck == "known_hosts" { (2_000, 0) } else { (0, 1) });
        left.pop();
    }
    panic!("the list was never held in time");
}

/// The list can't be written and the old passwords can't go back either (the disk is full, a
/// program holds both files): the connection of before would get the new host's password. Nothing
/// is sent until a password is typed again and saved, or the file is imported again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn passwords_that_may_be_anothers_are_not_sent() {
    let mut ways = vec!["import", "save"];
    for _ in 0..40 {
        let Some(way) = ways.last() else { return };
        let (e, old, new) = (env(), Fake::start(), Fake::start());
        let c = save(&e, &redis("c", old.port), Some("pw-of-old")).await.unwrap();
        // Enough others that the passwords can be held while the list is tried.
        let many = (0..3_000).map(|i| ToSave { config: redis(&format!("n{i}"), 1), password: None, secrets: SecretInput::default() }).collect();
        save_all(&e.state, many).await.unwrap();
        let moved = ConnectionConfig { port: Some(new.port), ..c.clone() };
        let list = hold::hold(&e.dir.join("connections.json"));
        let file = e.dir.join("passwords.json");
        let over = Arc::new(AtomicBool::new(false));
        let stop = over.clone();
        let holding = std::thread::spawn(move || {
            while !stop.load(Ordering::SeqCst) {
                if std::fs::read_to_string(&file).is_ok_and(|t| t.contains("pw-of-new")) {
                    return Some(hold::hold(&file));
                }
            }
            None
        });
        let pending = PendingImports::default();
        let err = match *way {
            "save" => save_in(&e.state, moved.clone(), Some("pw-of-new".into()), SecretInput::default()).await.unwrap_err(),
            _ => import(&e, &pending, &moved, "pw-of-new", serde_json::json!({}), None, None).await.unwrap_err(),
        };
        over.store(true, Ordering::SeqCst);
        drop((holding.join().unwrap(), list));
        assert_eq!(e.state.store.get(&c.id).await.unwrap().port, Some(old.port));
        if err.code.as_deref() != Some("PASSWORDS_MAY_DIFFER") {
            continue; // held too late: they went back
        }
        assert!(stored(&e).contains("pw-of-new"), "{way}");
        let refused = async || match e.state.open_dedicated(&c.id, None).await {
            Ok(_) => "connected".to_owned(),
            Err(e) => e.code.unwrap_or_default(),
        };
        assert_eq!(refused().await, "PASSWORD_UNSURE", "{way}: {:?}", old.passwords());
        assert!(e.state.meta(&c.id, None).await.is_err() && old.passwords().is_empty());
        // For this run only typed: the saved one still isn't known.
        e.state.remember_password(&c.id, "typed".into()).await;
        assert_eq!(refused().await, "PASSWORD_UNSURE");
        e.state.forget_password(&c.id);
        // Another name is no answer.
        save(&e, &ConnectionConfig { name: "c2".into(), ..c.clone() }, None).await.unwrap();
        assert_eq!(refused().await, "PASSWORD_UNSURE");
        match *way {
            "save" => {
                // The dialog's test connects with what was just typed.
                assert!(e.state.credentials(&moved, &[]).await.is_err());
                assert_eq!(e.state.credentials(&moved, std::slice::from_ref(&c.id)).await.unwrap().password, None);
                save(&e, &moved, Some("pw-of-new")).await.unwrap();
            }
            _ => {
                import(&e, &pending, &moved, "pw-of-new", serde_json::json!({}), None, None).await.unwrap();
            }
        }
        assert_eq!(refused().await, "connected", "{way}");
        assert_eq!((old.passwords(), new.passwords()), (vec![], vec!["pw-of-new".to_owned()]), "{way}");
        ways.pop();
    }
    panic!("the passwords were never held in time");
}

/// A password typed for this run only belongs to the server and the account it was typed for.
#[tokio::test]
async fn a_typed_password_is_forgotten_with_the_address_it_was_typed_for() {
    let (e, old, new) = (env(), Fake::start(), Fake::start());
    let c = save(&e, &ConnectionConfig { save_password: false, ..redis("c", old.port) }, Some("typed-for-old")).await.unwrap();
    e.state.open_dedicated(&c.id, None).await.unwrap();
    save(&e, &ConnectionConfig { port: Some(new.port), ..c.clone() }, None).await.unwrap();
    let _ = e.state.open_dedicated(&c.id, None).await;
    assert_eq!((old.passwords(), new.passwords()), (vec!["typed-for-old".to_owned()], vec![]));

    let hop = |host: &str| serde_json::from_value(serde_json::json!({"enabled": true, "host": host, "user": "u", "auth": "password"})).unwrap();
    let topology = |node: &str| serde_json::from_value(serde_json::json!({"mode": "sentinel", "nodes": [node], "masterName": "m"})).unwrap();
    let c = ConnectionConfig { host: Some("a".into()), ssh: Some(hop("edge")), redis: Some(topology("n1")), user: Some("u".into()), ..c };
    let mongo = ConnectionConfig { kind: DbKind::Mongodb, uri: Some("mongodb://u@a/db".into()), ..redis("m", 1) };
    let mongo = ConnectionConfig { save_password: false, ..mongo };
    // Saves `then` with a password, `now` without: whether it is still remembered.
    let kept = async |then: &ConnectionConfig, now: &dyn Fn(&mut ConnectionConfig)| {
        let saved = save(&e, &ConnectionConfig { id: String::new(), ..then.clone() }, Some("typed")).await.unwrap();
        let mut next = saved.clone();
        now(&mut next);
        save(&e, &next, None).await.unwrap();
        e.state.password_for(&next).await.unwrap().is_some()
    };
    assert!(!kept(&c, &|c| c.kind = DbKind::Postgres).await);
    assert!(!kept(&c, &|c| c.host = Some("b".into())).await);
    assert!(!kept(&c, &|c| c.port = Some(2)).await);
    assert!(!kept(&c, &|c| c.user = Some("v".into())).await);
    assert!(!kept(&c, &|c| c.redis = Some(topology("n2"))).await);
    assert!(!kept(&c, &|c| c.ssh = Some(hop("edge2"))).await);
    assert!(!kept(&c, &|c| c.ssh.as_mut().unwrap().enabled = false).await);
    assert!(!kept(&mongo, &|c| c.uri = Some("mongodb://u@b/db".into())).await);
    // How it looks, how long it waits, what it opens: still that server and account.
    assert!(kept(&c, &|c| c.name = "x".into()).await);
    assert!(kept(&c, &|c| c.color = Some("red".into())).await);
    assert!(kept(&c, &|c| c.environment = Environment::Prod).await);
    assert!(kept(&c, &|c| c.connect_timeout_secs = Some(9)).await);
    assert!(kept(&c, &|c| c.database = Some("2".into())).await);
    assert!(kept(&c, &|c| c.ssh.as_mut().unwrap().keepalive_secs = Some(9)).await);
    // Typed again with the new address: that one counts.
    let c = save(&e, &ConnectionConfig { id: String::new(), ..c }, Some("one")).await.unwrap();
    let c = save(&e, &ConnectionConfig { host: Some("b".into()), ..c }, Some("two")).await.unwrap();
    assert_eq!(e.state.password_for(&c).await.unwrap().as_deref(), Some("two"));
    assert!(e.state.typed_for().contains(&c.id));
}
