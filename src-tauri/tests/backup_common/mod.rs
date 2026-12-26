//! Helpers shared by the backup tests: a temporary app state, connections from the test
//! environment variables, and a tab that runs statements the way the query editor does.
#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::sync::Arc;

use db_client_lib::backup::before::{Choice, Plan};
use db_client_lib::backup::format::Rec;
use db_client_lib::backup::model::Entry;
use db_client_lib::commands::backup::backup_plan_in;
use db_client_lib::commands::query::{execute_with, ExecuteOutcome};
use db_client_lib::drivers::DbKind;
use db_client_lib::error::DbError;
use db_client_lib::ssh::known_hosts::KnownHosts;
use db_client_lib::ssh::SshEnv;
use db_client_lib::state::AppState;
use db_client_lib::store::config::{ConfigStore, ConnectionConfig, Environment, SslMode};
use db_client_lib::store::favorites::Favorites;
use db_client_lib::store::history::History;
use db_client_lib::store::secrets::Secrets;
use db_client_lib::store::settings::Settings;
use db_client_lib::value::Cell;

pub struct Env {
    pub state: AppState,
    pub dir: PathBuf,
}

impl Drop for Env {
    fn drop(&mut self) {
        let _ = set_mode(&self.dir.join("backups"), 0o700);
        let _ = std::fs::remove_dir_all(&self.dir);
        // Own-change marks are written off-thread (`note_own_bg`) and can land just after
        // the test ends, making `backups/state` again: wait for them, then remove again.
        std::thread::sleep(std::time::Duration::from_millis(200));
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

#[path = "../common/access.rs"]
mod access;
use access::set_mode;

/// Ends this process at once, as a crash or a forced quit would: no destructors, no flushing
/// (SIGKILL on Unix, TerminateProcess on Windows; the `kill` command doesn't exist there).
#[allow(dead_code)]
pub fn kill_now() -> ! {
    #[cfg(unix)]
    // SAFETY: sends SIGKILL to this process; nothing is borrowed.
    unsafe {
        libc::kill(libc::getpid(), libc::SIGKILL);
    }
    #[cfg(windows)]
    // SAFETY: the pseudo handle of this process, which needs no closing.
    unsafe {
        windows_sys::Win32::System::Threading::TerminateProcess(windows_sys::Win32::System::Threading::GetCurrentProcess(), 137);
    }
    loop {
        std::thread::sleep(std::time::Duration::from_secs(1));
    }
}

pub fn short() -> String {
    uuid::Uuid::new_v4().simple().to_string()[..8].to_owned()
}

impl Env {
    pub fn new() -> Env {
        Env::at(std::env::temp_dir().join(format!("n112_env_{}", uuid::Uuid::new_v4().simple())))
    }

    /// An app state over `dir` (made if missing; removed when the `Env` is dropped).
    pub fn at(dir: PathBuf) -> Env {
        std::fs::create_dir_all(&dir).unwrap();
        let store = ConfigStore::load(&dir).unwrap();
        let secrets = Secrets::dev_file(dir.join("passwords.json"));
        let ssh = Arc::new(SshEnv::new(KnownHosts { read_only: vec![], app_file: dir.join("known_hosts") }));
        let settings = Settings::load(&dir);
        let history = History::open(&dir, settings.clone()).unwrap();
        let favorites = Favorites::load(&dir);
        Env { state: AppState::new(store, secrets, ssh, history, favorites, settings), dir }
    }

    pub async fn add(&self, cfg: ConnectionConfig, pw: Option<String>) -> String {
        let id = self.state.store.upsert(cfg).await.unwrap().id;
        if let Some(pw) = pw {
            self.state.remember_password(&id, pw).await;
        }
        id
    }

    /// A fresh SQLite file in the temporary directory.
    pub async fn sqlite_conn(&self) -> String {
        let mut cfg = config(DbKind::Sqlite);
        let file = self.dir.join(format!("n112_{}.sqlite", short()));
        rusqlite::Connection::open(&file).unwrap().execute_batch("PRAGMA user_version = 0").unwrap();
        cfg.file_path = Some(file.to_string_lossy().into_owned());
        self.add(cfg, None).await
    }

    pub async fn tab(&self, conn_id: &str) -> Tab<'_> {
        let sid = self.state.open_session(conn_id, None).await.expect("open session");
        Tab { env: self, sid }
    }

    pub async fn plan(&self, tab: &Tab<'_>, statements: &[String]) -> Vec<Plan> {
        backup_plan_in(&self.state, &tab.sid, None, statements, false).await.expect("plan")
    }

    pub fn list(&self, conn_id: &str) -> Vec<Entry> {
        let mut l = self.state.backups.store.list(conn_id).unwrap();
        l.sort_by_key(|e| e.created_ms);
        l
    }

    pub fn read_all(&self, e: &Entry) -> Vec<Rec> {
        let mut r = self.state.backups.store.open(e).unwrap();
        let mut out = Vec::new();
        while let Some(rec) = r.next().unwrap() {
            out.push(rec);
        }
        out
    }

    pub fn set_limit_before(&self, mb: u32) {
        let mut s = self.state.settings.get();
        s.backup.max_before_mb = mb;
        self.state.settings.set(s).unwrap();
    }

    pub fn set_before_change(&self, conn_id: &str, on: bool) {
        let mut p = self.state.backups.policy.get(conn_id);
        p.before_change = on;
        self.state.backups.policy.set(conn_id, p).unwrap();
    }

    /// Makes the backups directory unwritable (or writable again).
    pub fn break_backups(&self, broken: bool) {
        let root = self.dir.join("backups");
        std::fs::create_dir_all(&root).unwrap();
        for sub in ["", "data", ".tmp", "catalog"] {
            let p = root.join(sub);
            if p.exists() {
                set_mode(&p, if broken { 0o500 } else { 0o700 }).unwrap();
            }
        }
    }

    /// No file under the backups directory contains `needle` in clear.
    pub fn assert_no_plaintext(&self, needle: &[u8]) {
        fn walk(p: &Path, needle: &[u8]) {
            for e in std::fs::read_dir(p).unwrap().flatten() {
                let path = e.path();
                if path.is_dir() {
                    walk(&path, needle);
                } else {
                    let b = std::fs::read(&path).unwrap();
                    assert!(!b.windows(needle.len()).any(|w| w == needle), "plaintext in {}", path.display());
                }
            }
        }
        let root = self.dir.join("backups");
        if root.exists() {
            walk(&root, needle);
        }
    }
}

pub struct Tab<'a> {
    pub env: &'a Env,
    pub sid: String,
}

impl Tab<'_> {
    pub async fn run_backup(&self, sql: &str, choice: Choice) -> Result<ExecuteOutcome, DbError> {
        execute_with(&self.env.state, &self.sid, sql.to_owned(), None, None, false, None, choice).await
    }

    pub async fn ok(&self, sql: &str) {
        if let Err(e) = self.run_backup(sql, Choice::Skip).await {
            panic!("{sql}: {e} {:?} {:?}", e.code, e.data);
        }
    }

    pub async fn rows(&self, sql: &str) -> Vec<Vec<String>> {
        let out = self.run_backup(sql, Choice::Skip).await.unwrap_or_else(|e| panic!("{sql}: {e} {:?} {:?}", e.code, e.data));
        out.results[0]
            .rows
            .iter()
            .map(|r| {
                r.iter()
                    .map(|c| match c {
                        Cell::Null => "∅".to_owned(),
                        Cell::Text(t) => t.clone(),
                        other => format!("{other:?}"),
                    })
                    .collect()
            })
            .collect()
    }
}

pub fn config(kind: DbKind) -> ConnectionConfig {
    ConnectionConfig {
        id: String::new(),
        name: format!("n112 {kind:?} backup test"),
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

pub fn pg_from_env() -> Option<(ConnectionConfig, Option<String>)> {
    pg_from(&std::env::var("TEST_PG_URL").ok().filter(|u| !u.is_empty())?)
}

pub fn pg_from(url: &str) -> Option<(ConnectionConfig, Option<String>)> {
    let parsed: tokio_postgres::Config = url.parse().expect("postgres url");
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

pub fn mysql_from_env() -> Option<(ConnectionConfig, Option<String>)> {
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

use db_client_lib::backup::restore::{Outcome, Preview, Request};
use db_client_lib::commands::backup::{backup_preview_in, backup_restore_in, backup_undo_in};

impl Env {
    pub fn request(&self, conn_id: &str, e: &Entry) -> Request {
        Request {
            entry_id: e.id.clone(),
            backup_conn_id: e.conn_id.clone(),
            conn_id: conn_id.to_owned(),
            ..Default::default()
        }
    }

    pub async fn preview(&self, req: &Request) -> Preview {
        backup_preview_in(&self.state, req).await.unwrap_or_else(|e| panic!("preview: {e} {:?}", e.code))
    }

    /// Restores like the interface does: with the number of rows the preview says go.
    pub async fn restore(&self, req: &Request) -> Outcome {
        let mut req = req.clone();
        if req.delete_new_rows && req.confirm_rows.is_none() {
            req.confirm_rows = Some(db_client_lib::backup::restore::rows_to_delete(&self.preview(&req).await));
        }
        backup_restore_in(&self.state, &req).await.unwrap_or_else(|e| panic!("restore: {e} {:?}", e.code))
    }

    pub async fn undo(&self, conn_id: &str, before: &str) -> Outcome {
        let p = db_client_lib::commands::backup::backup_undo_preview_in(&self.state, conn_id, before, true).await.unwrap_or_else(|e| panic!("undo preview: {e}"));
        let n = db_client_lib::backup::restore::rows_to_delete(&p);
        backup_undo_in(&self.state, conn_id, before, true, None, Some(n), false).await.unwrap_or_else(|e| panic!("undo: {e} {:?}", e.code))
    }

    pub fn last(&self, conn_id: &str) -> Entry {
        self.list(conn_id).last().cloned().expect("a backup")
    }
}

pub fn mongo_from_env() -> Option<(ConnectionConfig, Option<String>, String)> {
    let url = std::env::var("TEST_MONGO_URL").ok().filter(|u| !u.is_empty())?;
    let (uri, password) = db_client_lib::drivers::mongodb::split_uri_password(&url);
    let mut cfg = config(DbKind::Mongodb);
    cfg.uri = Some(uri);
    Some((cfg, password, url))
}

/// Redis from `TEST_REDIS_URL`, on database 13 (the backup tests' own).
pub fn redis_from_env() -> Option<(ConnectionConfig, Option<String>, String)> {
    use redis::IntoConnectionInfo;
    let url = std::env::var("TEST_REDIS_URL").ok().filter(|u| !u.is_empty())?;
    let info = url.as_str().into_connection_info().ok()?;
    let mut cfg = config(DbKind::Redis);
    if let redis::ConnectionAddr::Tcp(host, port) = info.addr() {
        cfg.host = Some(host.clone());
        cfg.port = Some(*port);
    }
    let settings = info.redis_settings();
    cfg.user = settings.username().map(str::to_owned);
    cfg.database = Some("13".into());
    Some((cfg, settings.password().map(str::to_owned), url))
}

/// A test that can't run here says so on the terminal (not captured like `println!`), so a
/// default run doesn't look like it passed.
pub fn skipped(test: &str, why: &str) {
    use std::io::Write;
    let _ = writeln!(std::io::stderr(), "SKIPPED {test}: {why}");
}

/// Databases of this test's own, dropped when it is over, also when it fails: `body` gets a
/// connection to the first. MySQL has a second one, `<name>_2`.
pub async fn own_db(kind: DbKind, name: &str, body: impl std::ops::AsyncFnOnce(&Env, &str, &str)) {
    use futures_util::FutureExt;
    let env = Env::new();
    let db = format!("n115_own_{}", short());
    let (id, admin) = match kind {
        DbKind::Postgres => {
            let Some((cfg, pw)) = pg_from_env() else { return skipped(name, "TEST_PG_URL not set") };
            let admin = env.add(cfg.clone(), pw.clone()).await;
            (env.add(ConnectionConfig { id: String::new(), database: Some(db.clone()), ..cfg }, pw).await, admin)
        }
        DbKind::Mysql => {
            let Some((mut cfg, _)) = mysql_from_env() else { return skipped(name, "TEST_MYSQL_URL not set") };
            let Ok(root) = std::env::var("TEST_MYSQL_ROOT_URL") else { return skipped(name, "TEST_MYSQL_ROOT_URL not set") };
            let o = mysql_async::Opts::from_url(&root).unwrap();
            cfg.user = o.user().map(str::to_owned);
            let pw = o.pass().map(str::to_owned);
            let admin = env.add(cfg.clone(), pw.clone()).await;
            (env.add(ConnectionConfig { id: String::new(), database: Some(db.clone()), ..cfg }, pw).await, admin)
        }
        _ => (env.sqlite_conn().await, String::new()),
    };
    let names = match kind {
        DbKind::Mysql => vec![db.clone(), format!("{db}_2")],
        DbKind::Postgres => vec![db.clone()],
        _ => vec![],
    };
    if !names.is_empty() {
        let t = env.tab(&admin).await;
        for n in &names {
            t.ok(&format!("CREATE DATABASE {n}")).await;
        }
    }
    let r = std::panic::AssertUnwindSafe(body(&env, &id, &db)).catch_unwind().await;
    if !names.is_empty() {
        let t = env.tab(&admin).await;
        if kind == DbKind::Mysql {
            // A test that failed inside a transaction still holds its tables: dropping would wait.
            for r in t.rows(&format!("SELECT ID FROM information_schema.PROCESSLIST WHERE DB LIKE '{db}%' AND ID <> CONNECTION_ID()")).await {
                let _ = t.run_backup(&format!("KILL {}", r[0]), Choice::Skip).await;
            }
        }
        // The second one first: its foreign keys may point at the first.
        for n in names.iter().rev() {
            t.ok(&format!("DROP DATABASE {n}{}", if kind == DbKind::Postgres { " WITH (FORCE)" } else { "" })).await;
        }
        if kind == DbKind::Postgres {
            // The role a test may have made, also when it failed half way.
            t.ok(&format!("DROP ROLE IF EXISTS {db}_app")).await;
        }
    }
    if let Err(p) = r {
        std::panic::resume_unwind(p);
    }
}

/// A MySQL-family server of its own (`TEST_MARIADB_URL`, `TEST_MYSQL57_URL`, as root): a
/// database `v117_<name>_<random>` for `body`, dropped when it is over, also when it fails.
/// `None`: the variable isn't set (said with SKIPPED).
pub async fn own_db_on(var: &str, name: &str, body: impl std::ops::AsyncFnOnce(&Env, &str, &str)) -> Option<()> {
    use futures_util::FutureExt;
    let Some(url) = std::env::var(var).ok().filter(|u| !u.is_empty()) else {
        skipped(name, &format!("{var} not set"));
        return None;
    };
    let o = mysql_async::Opts::from_url(&url).expect(var);
    let env = Env::new();
    let db = format!("v118_{name}_{}", short());
    let mut cfg = config(DbKind::Mysql);
    cfg.host = Some(o.ip_or_hostname().to_owned());
    cfg.port = Some(o.tcp_port());
    cfg.user = o.user().map(str::to_owned);
    cfg.database = Some("mysql".into());
    let pw = o.pass().map(str::to_owned);
    let admin = env.add(cfg.clone(), pw.clone()).await;
    env.tab(&admin).await.ok(&format!("CREATE DATABASE `{db}` DEFAULT CHARSET utf8mb4")).await;
    let id = env.add(ConnectionConfig { id: String::new(), database: Some(db.clone()), ..cfg }, pw).await;
    let r = std::panic::AssertUnwindSafe(body(&env, &id, &db)).catch_unwind().await;
    let t = env.tab(&admin).await;
    for r in t.rows(&format!("SELECT ID FROM information_schema.PROCESSLIST WHERE DB = '{db}' AND ID <> CONNECTION_ID()")).await {
        let _ = t.run_backup(&format!("KILL {}", r[0]), Choice::Skip).await;
    }
    t.ok(&format!("DROP DATABASE `{db}`")).await;
    if let Err(p) = r {
        std::panic::resume_unwind(p);
    }
    Some(())
}
