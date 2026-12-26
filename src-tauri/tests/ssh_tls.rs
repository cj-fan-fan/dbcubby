//! SSH tunnel and TLS integration tests, against docker-compose.ssh-tls.yml.
//!
//! ```sh
//! scripts/gen-test-secrets.sh
//! docker compose -f docker-compose.yml -f docker-compose.ssh-tls.yml up -d --build
//! TEST_SSH=localhost:2223 TEST_SSH_JUMP=localhost:2222 TEST_TLS=1 \
//!   cargo test --manifest-path src-tauri/Cargo.toml --test ssh_tls
//! ```
//!
//! - `TEST_SSH`: the SSH server in front of the databases (`ssh-internal`). Through it the
//!   databases are reached by compose service name, and they see the client address
//!   10.213.77.10 — which the tests check, so a test cannot pass without the tunnel.
//! - `TEST_SSH_JUMP`: the jump host (`ssh-bastion`), which reaches `ssh-internal` only.
//! - `TEST_TLS`: TLS / mTLS checks against the published ports.
//! - `TEST_SECRETS_DIR`: where the generated keys are (default `docker/secrets`).
//!
//! Each test skips when its variables are not set. Only the generated test keys are used,
//! never anything from `~/.ssh`; host keys are checked against the generated known_hosts.
//! Temporary files, tunnels, the test ssh-agent and test data are removed at the end.

use std::path::PathBuf;
use std::process::{Child, Command};
use std::sync::{Arc, OnceLock};

use db_client_lib::connect::{self, Credentials, StageKey, StageStatus, TestReport};
use db_client_lib::drivers::keyvalue::{KvBytes, Resp, ScanRequest, WriteOp};
use db_client_lib::drivers::redis::cluster::key_slot;
use db_client_lib::drivers::{
    driver_for, AnyConnection, ConnectParams, DbKind, KeyValueConnection,
};
use db_client_lib::error::DbError;
use db_client_lib::ssh::known_hosts::KnownHosts;
use db_client_lib::ssh::tunnel::TunnelManager;
use db_client_lib::ssh::{code as ssh_code, SshEnv};
use db_client_lib::store::config::{
    ConnectionConfig, Environment, RedisMode, RedisTopology, SshAuth, SshConfig, SshHop, SslMode,
    TlsFiles,
};
use db_client_lib::tls::code as tls_code;

/// ssh-internal's address on the database network (docker-compose.ssh-tls.yml).
const TUNNEL_CLIENT_IP: &str = "10.213.77.10";

// ---------------------------------------------------------------------------------------
// Environment
// ---------------------------------------------------------------------------------------

fn host_port(var: &str) -> Option<(String, u16)> {
    let v = std::env::var(var).ok().filter(|v| !v.trim().is_empty())?;
    let (h, p) = v.trim().rsplit_once(':').unwrap_or((v.trim(), "22"));
    Some((h.to_owned(), p.parse().expect("port")))
}

fn ssh_server() -> Option<(String, u16)> {
    host_port("TEST_SSH")
}

fn jump_server() -> Option<(String, u16)> {
    host_port("TEST_SSH_JUMP")
}

fn tls_enabled() -> bool {
    std::env::var("TEST_TLS").is_ok_and(|v| !v.is_empty() && v != "0")
}

fn secrets() -> PathBuf {
    std::env::var_os("TEST_SECRETS_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../docker/secrets"))
}

fn secret(rel: &str) -> String {
    let p = secrets().join(rel);
    assert!(
        p.exists(),
        "{} missing: run scripts/gen-test-secrets.sh",
        p.display()
    );
    p.to_string_lossy().into_owned()
}

/// A per-process scratch directory, removed by [`Scratch::drop`] in each test that made one.
struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("db-client-ssh-tls-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn path(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// The app reads `~/.ssh/config` for `IdentityAgent`; tests point it at a file that does not
/// exist (= empty config), so the user's file plays no part.
fn isolate_ssh_config() {
    static DONE: OnceLock<()> = OnceLock::new();
    DONE.get_or_init(|| {
        std::env::set_var(
            "DB_CLIENT_SSH_CONFIG",
            "/nonexistent/db-client-test-ssh-config",
        );
    });
}

/// Host keys checked against the generated known_hosts only; confirmed keys go to `app_file`.
fn ssh_env(known_hosts: Vec<PathBuf>, app_file: PathBuf) -> Arc<SshEnv> {
    isolate_ssh_config();
    Arc::new(SshEnv::new(KnownHosts {
        read_only: known_hosts,
        app_file,
    }))
}

fn standard_env(scratch: &Scratch) -> Arc<SshEnv> {
    ssh_env(
        vec![secret("ssh/known_hosts").into()],
        scratch.path("known_hosts"),
    )
}

// ---------------------------------------------------------------------------------------
// Profiles
// ---------------------------------------------------------------------------------------

fn profile(kind: DbKind, host: &str, port: u16) -> ConnectionConfig {
    let (user, database) = match kind {
        DbKind::Postgres => (Some("dbclient"), Some("dbclient")),
        DbKind::Mysql => (Some("dbclient"), Some("dbclient")),
        DbKind::Mongodb => (Some("dbclient"), None),
        _ => (None, None),
    };
    ConnectionConfig {
        id: uuid::Uuid::new_v4().to_string(),
        name: format!("{kind:?} test"),
        kind,
        color: None,
        environment: Environment::Test,
        host: Some(host.into()),
        port: Some(port),
        user: user.map(Into::into),
        database: database.map(Into::into),
        ssl_mode: Some(SslMode::Disable),
        save_password: false,
        show_system_databases: false,
        file_path: None,
        uri: None,
        auth_source: (kind == DbKind::Mongodb).then(|| "admin".into()),
        key_separator: None,
        ssh: None,
        tls: None,
        connect_timeout_secs: Some(8),
        manual_commit: None,
        transaction_pool: None,
        redis: None,
    }
}

fn hop(host: &str, port: u16, auth: SshAuth, key: Option<&str>) -> SshHop {
    SshHop {
        host: host.into(),
        port: Some(port),
        user: "tunnel".into(),
        auth,
        key_file: key.map(secret),
    }
}

fn with_ssh(mut cfg: ConnectionConfig, server: SshHop, jumps: Vec<SshHop>) -> ConnectionConfig {
    cfg.ssh = Some(SshConfig {
        enabled: true,
        server,
        jumps,
        alias: None,
        keepalive_secs: Some(5),
    });
    cfg
}

fn with_tls(
    mut cfg: ConnectionConfig,
    mode: SslMode,
    ca: Option<&str>,
    cert: Option<&str>,
    key: Option<&str>,
) -> ConnectionConfig {
    cfg.ssl_mode = Some(mode);
    cfg.tls = Some(TlsFiles {
        ca_file: ca.map(secret),
        cert_file: cert.map(secret),
        key_file: key.map(secret),
    });
    cfg
}

fn db_password() -> Credentials {
    Credentials {
        password: Some("dbclient".into()),
        ..Default::default()
    }
}

// ---------------------------------------------------------------------------------------
// Checks
// ---------------------------------------------------------------------------------------

fn stage_status(report: &TestReport, key: StageKey) -> Vec<StageStatus> {
    report
        .stages
        .iter()
        .filter(|s| s.key == key)
        .map(|s| s.status)
        .collect()
}

fn assert_all_ok(report: &TestReport) {
    assert!(report.ok, "test failed: {:#?}", report.error);
    for key in [
        StageKey::SshConnect,
        StageKey::SshAuth,
        StageKey::Tunnel,
        StageKey::DbConnect,
        StageKey::DbAuth,
    ] {
        let st = stage_status(report, key);
        assert!(
            !st.is_empty() && st.iter().all(|s| *s == StageStatus::Ok),
            "{key:?}: {:#?}",
            report.stages
        );
    }
    assert!(report.stages.iter().all(|s| s.elapsed_ms.is_some()));
}

fn expect_err<T>(r: Result<T, DbError>, what: &str) -> DbError {
    match r {
        Ok(_) => panic!("{what}: expected an error"),
        Err(e) => e,
    }
}

fn assert_code(e: &DbError, code: &str) {
    assert_eq!(e.code.as_deref(), Some(code), "{e:#?}");
}

/// The address the database sees for this connection.
async fn client_address(conn: &AnyConnection) -> String {
    match conn {
        AnyConnection::Relational(c) => {
            let sql = if c.server_version().await.unwrap().starts_with("PostgreSQL") {
                "SELECT host(inet_client_addr())"
            } else {
                "SELECT host FROM information_schema.processlist WHERE id = CONNECTION_ID()"
            };
            let mut sets = c.execute(sql, 10).await.unwrap();
            format!("{:?}", sets.pop().unwrap().rows)
        }
        AnyConnection::Document(c) => {
            let r = c
                .execute("admin", "db.runCommand({whatsmyuri: 1})", 10)
                .await
                .unwrap();
            r.docs.join(" ")
        }
        AnyConnection::KeyValue(c) => {
            let r = c.command(0, "CLIENT INFO").await.unwrap();
            serde_json::to_string(&r.reply).unwrap()
        }
    }
}

async fn scalar(conn: &AnyConnection, sql: &str) -> String {
    let AnyConnection::Relational(c) = conn else {
        panic!("not SQL")
    };
    let mut sets = c.execute(sql, 10).await.unwrap();
    format!("{:?}", sets.pop().unwrap().rows)
}

/// Opens through the tunnel manager (like the app), checks the client address, closes.
async fn open_via_tunnel(cfg: &ConnectionConfig, creds: &Credentials, env: Arc<SshEnv>) -> String {
    let tunnels = TunnelManager::new(env);
    let conn = connect::open(cfg, None, creds, &tunnels)
        .await
        .unwrap_or_else(|e| panic!("{e:#?}"));
    // A second connection of the same profile shares the tunnel.
    let second = connect::open(cfg, None, creds, &tunnels).await.unwrap();
    let addr = client_address(&conn).await;
    assert!(
        addr.contains(TUNNEL_CLIENT_IP),
        "not through the tunnel: {addr}"
    );
    let _ = second.base().close().await;
    let _ = conn.base().close().await;
    let port = tunnels.get(&cfg.id).await.expect("tunnel").local_port();
    tunnels.stop(&cfg.id).await;
    // The local port is gone with the tunnel.
    assert!(tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .is_err());
    addr
}

// ---------------------------------------------------------------------------------------
// SSH tunnel: each database
// ---------------------------------------------------------------------------------------

#[tokio::test]
async fn postgres_through_tunnel_with_ed25519_key() {
    let Some((h, p)) = ssh_server() else { return };
    let scratch = Scratch::new();
    let cfg = with_ssh(
        profile(DbKind::Postgres, "postgres", 5432),
        hop(&h, p, SshAuth::Key, Some("ssh/client_ed25519")),
        vec![],
    );
    let report = connect::test(&cfg, &db_password(), &standard_env(&scratch)).await;
    assert_all_ok(&report);
    assert!(report
        .server_version
        .as_deref()
        .unwrap()
        .starts_with("PostgreSQL"));
    open_via_tunnel(&cfg, &db_password(), standard_env(&scratch)).await;
}

#[tokio::test]
async fn mysql_through_tunnel_with_password() {
    let Some((h, p)) = ssh_server() else { return };
    let scratch = Scratch::new();
    let cfg = with_ssh(
        profile(DbKind::Mysql, "mysql", 3306),
        hop(&h, p, SshAuth::Password, None),
        vec![],
    );
    let creds = Credentials {
        ssh: Some("tunnelpw".into()),
        ..db_password()
    };
    assert_all_ok(&connect::test(&cfg, &creds, &standard_env(&scratch)).await);
    open_via_tunnel(&cfg, &creds, standard_env(&scratch)).await;
}

#[tokio::test]
async fn mongodb_through_tunnel_with_rsa_pem_key() {
    let Some((h, p)) = ssh_server() else { return };
    let scratch = Scratch::new();
    let server = hop(&h, p, SshAuth::Key, Some("ssh/client_rsa.pem"));
    let cfg = with_ssh(
        profile(DbKind::Mongodb, "mongodb", 27017),
        server.clone(),
        vec![],
    );
    assert_all_ok(&connect::test(&cfg, &db_password(), &standard_env(&scratch)).await);
    open_via_tunnel(&cfg, &db_password(), standard_env(&scratch)).await;

    // Connection string form: the one host is reached with directConnection.
    let mut uri = with_ssh(profile(DbKind::Mongodb, "", 0), server.clone(), vec![]);
    uri.host = None;
    uri.port = None;
    uri.uri = Some("mongodb://dbclient@mongodb:27017/?authSource=admin".into());
    open_via_tunnel(&uri, &db_password(), standard_env(&scratch)).await;

    // mongodb+srv:// cannot work through a tunnel, and says so.
    uri.uri = Some("mongodb+srv://dbclient@cluster0.example.net/".into());
    let report = connect::test(&uri, &db_password(), &standard_env(&scratch)).await;
    assert!(!report.ok);
    assert!(report.error.unwrap().message.contains("mongodb+srv"));
}

#[tokio::test]
async fn redis_through_tunnel_with_ecdsa_key() {
    let Some((h, p)) = ssh_server() else { return };
    let scratch = Scratch::new();
    for key in ["ssh/client_ecdsa", "ssh/client_ecdsa.pem"] {
        let cfg = with_ssh(
            profile(DbKind::Redis, "redis", 6379),
            hop(&h, p, SshAuth::Key, Some(key)),
            vec![],
        );
        assert_all_ok(&connect::test(&cfg, &Credentials::default(), &standard_env(&scratch)).await);
        open_via_tunnel(&cfg, &Credentials::default(), standard_env(&scratch)).await;
    }
}

// ---------------------------------------------------------------------------------------
// SSH: jump host, keys, host keys, failures by step
// ---------------------------------------------------------------------------------------

#[tokio::test]
async fn one_jump_host_hop() {
    let (Some((jh, jp)), Some(_)) = (jump_server(), ssh_server()) else {
        return;
    };
    let scratch = Scratch::new();
    // bastion (password) → ssh-internal (key with passphrase, reachable from the bastion only).
    let cfg = with_ssh(
        profile(DbKind::Postgres, "postgres", 5432),
        hop(
            "ssh-internal",
            22,
            SshAuth::Key,
            Some("ssh/client_ed25519_pass"),
        ),
        vec![hop(&jh, jp, SshAuth::Password, None)],
    );
    let creds = Credentials {
        ssh: Some("sshpass".into()),
        jumps: vec![Some("tunnelpw".into())],
        ..db_password()
    };
    let report = connect::test(&cfg, &creds, &standard_env(&scratch)).await;
    assert_all_ok(&report);
    // Connect + auth for each hop.
    assert_eq!(
        stage_status(&report, StageKey::SshConnect).len(),
        2,
        "{:#?}",
        report.stages
    );
    assert_eq!(stage_status(&report, StageKey::SshAuth).len(), 2);
    assert!(report.stages.iter().any(|s| s.label.contains("跳板机")));
    open_via_tunnel(&cfg, &creds, standard_env(&scratch)).await;
}

#[tokio::test]
async fn keys_with_passphrase() {
    let Some((h, p)) = ssh_server() else { return };
    let scratch = Scratch::new();
    let env = standard_env(&scratch);
    for key in ["ssh/client_ed25519_pass", "ssh/client_rsa_pass.pem"] {
        let cfg = with_ssh(
            profile(DbKind::Redis, "redis", 6379),
            hop(&h, p, SshAuth::Key, Some(key)),
            vec![],
        );
        let with = |pass: Option<&str>| Credentials {
            ssh: pass.map(Into::into),
            ..Default::default()
        };
        assert_all_ok(&connect::test(&cfg, &with(Some("sshpass")), &env).await);

        for pass in [None, Some("wrong")] {
            let report = connect::test(&cfg, &with(pass), &env).await;
            assert!(!report.ok);
            assert_eq!(
                stage_status(&report, StageKey::SshAuth),
                [StageStatus::Failed]
            );
            assert_eq!(
                stage_status(&report, StageKey::DbAuth),
                [StageStatus::Skipped]
            );
            let e = report.error.unwrap();
            assert_code(&e, ssh_code::KEY_PASSPHRASE);
            assert!(e.message.contains("口令"), "{}", e.message);
        }
    }
}

#[tokio::test]
async fn agent_authentication() {
    let Some((h, p)) = ssh_server() else { return };
    let scratch = Scratch::new();
    // Our own agent holding only a generated test key (never the user's agent or keys).
    // (Unix socket paths are short; the macOS temp dir is too long.)
    let sock = PathBuf::from(format!(
        "/tmp/dbc-agent-{}.sock",
        &uuid::Uuid::new_v4().to_string()[..8]
    ));
    let Some(mut agent) = start_agent(&sock) else {
        eprintln!("ssh-agent not available, skipping");
        return;
    };
    let added = Command::new("ssh-add")
        .arg(secret("ssh/client_ed25519"))
        .env("SSH_AUTH_SOCK", &sock)
        .output()
        .unwrap();
    assert!(added.status.success(), "{added:?}");

    // `IdentityAgent` from the ssh config points the hop at the test agent.
    let config = scratch.path("ssh_config");
    std::fs::write(
        &config,
        format!("Host {h}\n    IdentityAgent {}\n", sock.display()),
    )
    .unwrap();
    let cfg = with_ssh(
        profile(DbKind::Redis, "redis", 6379),
        hop(&h, p, SshAuth::Agent, None),
        vec![],
    );
    let env = standard_env(&scratch);
    let creds = Credentials::default();
    let report = with_ssh_config(&config, || connect::test(&cfg, &creds, &env)).await;
    let _ = agent.kill();
    let _ = agent.wait();
    let _ = std::fs::remove_file(&sock);
    assert_all_ok(&report);
}

fn start_agent(sock: &std::path::Path) -> Option<Child> {
    let child = Command::new("ssh-agent")
        .arg("-D")
        .arg("-a")
        .arg(sock)
        .stdout(std::process::Stdio::null())
        .spawn()
        .ok()?;
    for _ in 0..50 {
        if sock.exists() {
            return Some(child);
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    None
}

/// Runs `f` with `DB_CLIENT_SSH_CONFIG` pointing at `path`. Other tests only use hops whose
/// auth does not look at the config, so the brief switch does not affect them.
async fn with_ssh_config<F, Fut, T>(path: &std::path::Path, f: F) -> T
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = T>,
{
    isolate_ssh_config();
    let before = std::env::var_os("DB_CLIENT_SSH_CONFIG");
    std::env::set_var("DB_CLIENT_SSH_CONFIG", path);
    let out = f().await;
    if let Some(b) = before {
        std::env::set_var("DB_CLIENT_SSH_CONFIG", b);
    }
    out
}

#[tokio::test]
async fn changed_host_key_is_refused() {
    let Some((h, p)) = ssh_server() else { return };
    let scratch = Scratch::new();
    // known_hosts says the server has another key.
    let impostor = std::fs::read_to_string(secret("ssh/impostor_host_ed25519_key.pub")).unwrap();
    let recorded = scratch.path("recorded_known_hosts");
    let name = if p == 22 {
        h.clone()
    } else {
        format!("[{h}]:{p}")
    };
    let line = impostor
        .split_whitespace()
        .take(2)
        .collect::<Vec<_>>()
        .join(" ");
    std::fs::write(&recorded, format!("{name} {line}\n")).unwrap();
    let app_file = scratch.path("app_known_hosts");
    let env = ssh_env(vec![recorded.clone()], app_file.clone());

    let cfg = with_ssh(
        profile(DbKind::Redis, "redis", 6379),
        hop(&h, p, SshAuth::Password, None),
        vec![],
    );
    let creds = Credentials {
        ssh: Some("tunnelpw".into()),
        ..Default::default()
    };
    let report = connect::test(&cfg, &creds, &env).await;
    assert!(!report.ok);
    assert_eq!(
        stage_status(&report, StageKey::SshConnect),
        [StageStatus::Failed]
    );
    let e = report.error.unwrap();
    assert_code(&e, ssh_code::HOST_KEY_CHANGED);
    assert!(
        e.message.contains("不一致") && e.message.contains("拒绝"),
        "{}",
        e.message
    );
    // No token to accept it: this error cannot be "trusted" away.
    assert!(e.data.as_ref().is_some_and(|d| d.get("token").is_none()));

    let tunnels = TunnelManager::new(env);
    let e = expect_err(connect::open(&cfg, None, &creds, &tunnels).await, "open");
    assert_code(&e, ssh_code::HOST_KEY_CHANGED);
    // Nothing was written anywhere.
    assert!(!app_file.exists());
    assert_eq!(
        std::fs::read_to_string(&recorded).unwrap(),
        format!("{name} {line}\n")
    );
}

#[tokio::test]
async fn unknown_host_key_is_confirmed_then_remembered() {
    let Some((h, p)) = ssh_server() else { return };
    let scratch = Scratch::new();
    let app_file = scratch.path("app_known_hosts");
    let env = ssh_env(vec![], app_file.clone());
    let cfg = with_ssh(
        profile(DbKind::Redis, "redis", 6379),
        hop(&h, p, SshAuth::Key, Some("ssh/client_ed25519")),
        vec![],
    );

    let report = connect::test(&cfg, &Credentials::default(), &env).await;
    assert!(!report.ok);
    let e = report.error.unwrap();
    assert_code(&e, ssh_code::HOST_KEY_UNKNOWN);
    let data = e.data.unwrap();
    let fingerprint = data["fingerprint"].as_str().unwrap().to_owned();
    assert!(fingerprint.starts_with("SHA256:"), "{fingerprint}");
    let token = data["token"].as_str().unwrap().to_owned();
    assert!(
        !app_file.exists(),
        "nothing is recorded before the user confirms"
    );

    env.trust(&token).unwrap();
    let written = std::fs::read_to_string(&app_file).unwrap();
    assert!(
        written.contains(&format!("[{h}]:{p} ")) || written.contains(&format!("{h} ")),
        "{written}"
    );
    // A token works once.
    assert!(env.trust(&token).is_err());
    assert_all_ok(&connect::test(&cfg, &Credentials::default(), &env).await);
}

#[tokio::test]
async fn failures_name_the_step() {
    let Some((h, p)) = ssh_server() else { return };
    let scratch = Scratch::new();
    let env = standard_env(&scratch);
    let pg = profile(DbKind::Postgres, "postgres", 5432);

    // Wrong SSH password: the SSH login step fails, the database is never tried.
    let cfg = with_ssh(pg.clone(), hop(&h, p, SshAuth::Password, None), vec![]);
    let creds = Credentials {
        ssh: Some("nope".into()),
        ..db_password()
    };
    let report = connect::test(&cfg, &creds, &env).await;
    assert_eq!(
        stage_status(&report, StageKey::SshConnect),
        [StageStatus::Ok]
    );
    assert_eq!(
        stage_status(&report, StageKey::SshAuth),
        [StageStatus::Failed]
    );
    assert_eq!(
        stage_status(&report, StageKey::DbAuth),
        [StageStatus::Skipped]
    );
    let e = report.error.unwrap();
    assert_code(&e, ssh_code::AUTH);
    assert!(e.message.starts_with("SSH 认证失败"), "{}", e.message);

    // A key the server does not accept.
    let other = scratch.path("unlisted_key");
    let gen = Command::new("ssh-keygen")
        .args(["-q", "-t", "ed25519", "-N", "", "-f"])
        .arg(&other)
        .output()
        .unwrap();
    assert!(gen.status.success());
    let mut cfg_key = with_ssh(pg.clone(), hop(&h, p, SshAuth::Key, None), vec![]);
    cfg_key.ssh.as_mut().unwrap().server.key_file = Some(other.to_string_lossy().into_owned());
    let report = connect::test(&cfg_key, &db_password(), &env).await;
    let e = report.error.unwrap();
    assert_code(&e, ssh_code::AUTH);
    assert!(e.message.contains("服务器不接受这个私钥"), "{}", e.message);

    // SSH fine, database password wrong: only the database login fails.
    let cfg = with_ssh(
        pg.clone(),
        hop(&h, p, SshAuth::Key, Some("ssh/client_ed25519")),
        vec![],
    );
    let creds = Credentials {
        password: Some("wrong".into()),
        ..Default::default()
    };
    let report = connect::test(&cfg, &creds, &env).await;
    for key in [
        StageKey::SshConnect,
        StageKey::SshAuth,
        StageKey::Tunnel,
        StageKey::DbConnect,
    ] {
        assert_eq!(stage_status(&report, key), [StageStatus::Ok], "{key:?}");
    }
    assert_eq!(
        stage_status(&report, StageKey::DbAuth),
        [StageStatus::Failed]
    );
    assert_eq!(report.error.unwrap().message, "数据库密码错误");

    // SSH fine, but the SSH server cannot reach the database.
    let cfg = with_ssh(
        profile(DbKind::Postgres, "no-such-db", 5432),
        hop(&h, p, SshAuth::Key, Some("ssh/client_ed25519")),
        vec![],
    );
    let report = connect::test(&cfg, &db_password(), &env).await;
    assert_eq!(stage_status(&report, StageKey::SshAuth), [StageStatus::Ok]);
    assert_eq!(
        stage_status(&report, StageKey::Tunnel),
        [StageStatus::Failed],
        "{:#?}",
        report.stages
    );
    assert_code(&report.error.unwrap(), ssh_code::TUNNEL);
}

/// The SSH session dies (server restart, network loss): the tunnel reports it, reconnects on
/// its own and new connections work again. Kills every session of user `tunnel` on
/// ssh-internal, so it is ignored by default; run it alone:
/// `cargo test --test ssh_tls -- --ignored`.
#[tokio::test]
#[ignore = "kills SSH sessions on ssh-internal; run alone with --ignored"]
async fn tunnel_reconnects_after_the_session_drops() {
    use db_client_lib::ssh::tunnel::TunnelState;
    let Some((h, p)) = ssh_server() else { return };
    let scratch = Scratch::new();
    let cfg = with_ssh(
        profile(DbKind::Redis, "redis", 6379),
        hop(&h, p, SshAuth::Key, Some("ssh/client_ed25519")),
        vec![],
    );
    let tunnels = TunnelManager::new(standard_env(&scratch));
    let states = Arc::new(std::sync::Mutex::new(Vec::new()));
    let sink = states.clone();
    tunnels.set_notifier(Arc::new(move |e| sink.lock().unwrap().push(e.state)));
    let creds = Credentials::default();
    let conn = connect::open(&cfg, None, &creds, &tunnels).await.unwrap();
    let port = tunnels.get(&cfg.id).await.unwrap().local_port();

    let killed = Command::new("docker")
        .args([
            "exec",
            "db-client-test-ssh-internal-1",
            "pkill",
            "-f",
            "sshd.*tunnel",
        ])
        .output()
        .expect("docker");
    assert!(killed.status.success(), "{killed:?}");

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    loop {
        let seen = states.lock().unwrap().clone();
        let lost = seen
            .iter()
            .position(|s| matches!(s, TunnelState::Reconnecting | TunnelState::Down));
        if let Some(i) = lost {
            if seen[i..].contains(&TunnelState::Up) {
                break;
            }
        }
        assert!(
            std::time::Instant::now() < deadline,
            "no reconnect: {seen:?}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }
    // Same local port, new session.
    let again = connect::open(&cfg, None, &creds, &tunnels).await.unwrap();
    assert_eq!(tunnels.get(&cfg.id).await.unwrap().local_port(), port);
    assert!(client_address(&again).await.contains(TUNNEL_CLIENT_IP));
    let _ = again.base().close().await;
    let _ = conn.base().close().await;
    tunnels.stop(&cfg.id).await;
}

// ---------------------------------------------------------------------------------------
// TLS
// ---------------------------------------------------------------------------------------

const CA: Option<&str> = Some("ca/ca.crt");
const OTHER_CA: Option<&str> = Some("ca/other-ca.crt");

async fn open_direct(
    cfg: &ConnectionConfig,
    creds: &Credentials,
) -> Result<AnyConnection, DbError> {
    let tunnels = TunnelManager::new(ssh_env(
        vec![],
        std::env::temp_dir().join("db-client-unused-known-hosts"),
    ));
    connect::open(cfg, None, creds, &tunnels).await
}

/// Runs the TLS checks shared by every database: verify-full with the right name, the wrong
/// name (127.0.0.1 is not in the certificates), the wrong CA, and no verification.
async fn tls_matrix(kind: DbKind, port: u16, full: SslMode, creds: &Credentials) {
    let ok = with_tls(profile(kind, "localhost", port), full, CA, None, None);
    let conn = open_direct(&ok, creds)
        .await
        .unwrap_or_else(|e| panic!("{kind:?} verify-full: {e:#?}"));
    let _ = conn.base().close().await;

    let by_ip = with_tls(profile(kind, "127.0.0.1", port), full, CA, None, None);
    let e = expect_err(open_direct(&by_ip, creds).await, "hostname mismatch");
    assert_code(&e, tls_code::HOSTNAME);
    assert!(
        e.message.contains("主机名不匹配") && e.message.contains("localhost"),
        "{}",
        e.message
    );

    let wrong_ca = with_tls(profile(kind, "localhost", port), full, OTHER_CA, None, None);
    let e = expect_err(open_direct(&wrong_ca, creds).await, "wrong CA");
    assert_code(&e, tls_code::UNKNOWN_CA);

    let report = connect::test(
        &wrong_ca,
        creds,
        &ssh_env(vec![], std::env::temp_dir().join("unused")),
    )
    .await;
    assert!(!report.ok);
    // TLS is part of reaching the database, before any login.
    assert_eq!(
        stage_status(&report, StageKey::DbConnect),
        [StageStatus::Failed]
    );
    assert_eq!(
        stage_status(&report, StageKey::DbAuth),
        [StageStatus::Skipped]
    );

    // Encrypted without verification: works with any name.
    let insecure = with_tls(
        profile(kind, "127.0.0.1", port),
        SslMode::Require,
        None,
        None,
        None,
    );
    let conn = open_direct(&insecure, creds)
        .await
        .unwrap_or_else(|e| panic!("{kind:?} require: {e:#?}"));
    let _ = conn.base().close().await;
}

/// `certuser` (client certificate only) exists; created by the superuser if missing.
async fn ensure_cert_users() {
    static DONE: tokio::sync::OnceCell<()> = tokio::sync::OnceCell::const_new();
    DONE.get_or_init(|| async {
        let mut pg = profile(DbKind::Postgres, "localhost", 5432);
        pg.ssl_mode = Some(SslMode::Prefer);
        let conn = open_direct(&pg, &db_password()).await.unwrap();
        let AnyConnection::Relational(c) = &conn else { unreachable!() };
        c.execute(
            "DO $$ BEGIN IF NOT EXISTS (SELECT FROM pg_roles WHERE rolname = 'certuser') THEN CREATE ROLE certuser LOGIN; END IF; END $$",
            10,
        )
        .await
        .unwrap();
        let _ = conn.base().close().await;

        let mut my = profile(DbKind::Mysql, "localhost", 3306);
        my.user = Some("root".into());
        let conn = open_direct(&my, &db_password()).await.unwrap();
        let AnyConnection::Relational(c) = &conn else { unreachable!() };
        c.execute("CREATE USER IF NOT EXISTS 'certuser'@'%' REQUIRE X509", 10).await.unwrap();
        c.execute("GRANT SELECT ON dbclient.* TO 'certuser'@'%'", 10).await.unwrap();
        let _ = conn.base().close().await;
    })
    .await;
}

#[tokio::test]
async fn postgres_tls() {
    if !tls_enabled() {
        return;
    }
    tls_matrix(DbKind::Postgres, 5432, SslMode::VerifyFull, &db_password()).await;

    // verify-ca checks the chain but not the name.
    let ca_only = with_tls(
        profile(DbKind::Postgres, "127.0.0.1", 5432),
        SslMode::VerifyCa,
        CA,
        None,
        None,
    );
    let conn = open_direct(&ca_only, &db_password()).await.unwrap();
    assert!(scalar(&conn, "SELECT CASE WHEN ssl THEN 'tls-yes' ELSE 'tls-no' END FROM pg_stat_ssl WHERE pid = pg_backend_pid()").await.contains("tls-yes"));
    let _ = conn.base().close().await;
}

#[tokio::test]
async fn postgres_mtls() {
    if !tls_enabled() {
        return;
    }
    ensure_cert_users().await;
    let mut cfg = with_tls(
        profile(DbKind::Postgres, "localhost", 5432),
        SslMode::VerifyFull,
        CA,
        Some("client/certuser.crt"),
        Some("client/certuser-enc.key"),
    );
    cfg.user = Some("certuser".into());
    let creds = Credentials {
        tls_passphrase: Some("keypass".into()),
        ..Default::default()
    };
    let conn = open_direct(&cfg, &creds)
        .await
        .unwrap_or_else(|e| panic!("{e:#?}"));
    assert!(scalar(&conn, "SELECT current_user")
        .await
        .contains("certuser"));
    let _ = conn.base().close().await;

    // Wrong passphrase of the client key.
    let e = expect_err(
        open_direct(
            &cfg,
            &Credentials {
                tls_passphrase: Some("nope".into()),
                ..Default::default()
            },
        )
        .await,
        "wrong key passphrase",
    );
    assert_code(&e, tls_code::KEY_PASSPHRASE);

    // Without a certificate the server refuses certuser.
    let mut no_cert = with_tls(
        profile(DbKind::Postgres, "localhost", 5432),
        SslMode::VerifyFull,
        CA,
        None,
        None,
    );
    no_cert.user = Some("certuser".into());
    let e = expect_err(
        open_direct(&no_cert, &Credentials::default()).await,
        "no client cert",
    );
    assert!(
        e.message.contains("证书") || e.message.contains("pg_hba"),
        "{e:#?}"
    );
}

#[tokio::test]
async fn mysql_tls() {
    if !tls_enabled() {
        return;
    }
    tls_matrix(DbKind::Mysql, 3306, SslMode::VerifyFull, &db_password()).await;
    // VERIFY_CA: right CA, any name.
    let ca_only = with_tls(
        profile(DbKind::Mysql, "127.0.0.1", 3306),
        SslMode::VerifyCa,
        CA,
        None,
        None,
    );
    let conn = open_direct(&ca_only, &db_password())
        .await
        .unwrap_or_else(|e| panic!("{e:#?}"));
    assert!(scalar(&conn, "SHOW SESSION STATUS LIKE 'Ssl_version'")
        .await
        .contains("TLS"));
    let _ = conn.base().close().await;
    let wrong = with_tls(
        profile(DbKind::Mysql, "127.0.0.1", 3306),
        SslMode::VerifyCa,
        OTHER_CA,
        None,
        None,
    );
    assert_code(
        &expect_err(
            open_direct(&wrong, &db_password()).await,
            "verify-ca wrong CA",
        ),
        tls_code::UNKNOWN_CA,
    );
}

#[tokio::test]
async fn mysql_mtls() {
    if !tls_enabled() {
        return;
    }
    ensure_cert_users().await;
    let mut cfg = with_tls(
        profile(DbKind::Mysql, "localhost", 3306),
        SslMode::VerifyFull,
        CA,
        Some("client/certuser.crt"),
        Some("client/certuser.key"),
    );
    cfg.user = Some("certuser".into());
    let conn = open_direct(&cfg, &Credentials::default())
        .await
        .unwrap_or_else(|e| panic!("{e:#?}"));
    assert!(scalar(&conn, "SELECT CURRENT_USER()")
        .await
        .contains("certuser"));
    let _ = conn.base().close().await;

    // Encrypted key + passphrase.
    cfg.tls.as_mut().unwrap().key_file = Some(secret("client/certuser-enc.key"));
    let creds = Credentials {
        tls_passphrase: Some("keypass".into()),
        ..Default::default()
    };
    let conn = open_direct(&cfg, &creds)
        .await
        .unwrap_or_else(|e| panic!("{e:#?}"));
    let _ = conn.base().close().await;

    // REQUIRE X509 without a certificate: refused by the server.
    let mut no_cert = with_tls(
        profile(DbKind::Mysql, "localhost", 3306),
        SslMode::VerifyFull,
        CA,
        None,
        None,
    );
    no_cert.user = Some("certuser".into());
    let e = expect_err(
        open_direct(&no_cert, &Credentials::default()).await,
        "no client cert",
    );
    assert!(
        e.code.as_deref().unwrap_or("").starts_with("1045"),
        "{e:#?}"
    );
}

#[tokio::test]
async fn mongodb_tls() {
    if !tls_enabled() {
        return;
    }
    tls_matrix(DbKind::Mongodb, 27017, SslMode::VerifyFull, &db_password()).await;
    // Client certificate (certificate + encrypted key in one PEM) is accepted.
    let cfg = with_tls(
        profile(DbKind::Mongodb, "localhost", 27017),
        SslMode::VerifyFull,
        CA,
        Some("client/certuser-enc.pem"),
        None,
    );
    let creds = Credentials {
        tls_passphrase: Some("keypass".into()),
        ..db_password()
    };
    let conn = open_direct(&cfg, &creds)
        .await
        .unwrap_or_else(|e| panic!("{e:#?}"));
    let _ = conn.base().close().await;
}

#[tokio::test]
async fn redis_tls() {
    if !tls_enabled() {
        return;
    }
    tls_matrix(
        DbKind::Redis,
        6380,
        SslMode::VerifyFull,
        &Credentials::default(),
    )
    .await;
    let cfg = with_tls(
        profile(DbKind::Redis, "localhost", 6380),
        SslMode::VerifyFull,
        CA,
        Some("client/certuser.crt"),
        Some("client/certuser-enc.key"),
    );
    let creds = Credentials {
        tls_passphrase: Some("keypass".into()),
        ..Default::default()
    };
    let conn = open_direct(&cfg, &creds)
        .await
        .unwrap_or_else(|e| panic!("{e:#?}"));
    let _ = conn.base().close().await;
    // TLS against the plain port: a clear message, not a hang.
    let plain = with_tls(
        profile(DbKind::Redis, "localhost", 6379),
        SslMode::VerifyFull,
        CA,
        None,
        None,
    );
    let e = expect_err(
        open_direct(&plain, &Credentials::default()).await,
        "TLS to plain port",
    );
    assert!(
        e.code.as_deref().is_some_and(|c| c.starts_with("TLS_")),
        "{e:#?}"
    );
}

// ---------------------------------------------------------------------------------------
// Tunnel + TLS: the certificate is checked against the database host name, not 127.0.0.1
// ---------------------------------------------------------------------------------------

#[tokio::test]
async fn tunnel_and_tls_together() {
    let (Some((h, p)), true) = (ssh_server(), tls_enabled()) else {
        return;
    };
    let scratch = Scratch::new();
    let server = hop(&h, p, SshAuth::Key, Some("ssh/client_ed25519"));
    let cases = [
        (DbKind::Postgres, "postgres", 5432, SslMode::VerifyFull),
        (DbKind::Mysql, "mysql", 3306, SslMode::VerifyFull),
        (DbKind::Mongodb, "mongodb", 27017, SslMode::VerifyFull),
        (DbKind::Redis, "redis", 6380, SslMode::VerifyFull),
    ];
    for (kind, host, port, mode) in cases {
        let creds = if kind == DbKind::Redis {
            Credentials::default()
        } else {
            db_password()
        };
        let cfg = with_ssh(
            with_tls(profile(kind, host, port), mode, CA, None, None),
            server.clone(),
            vec![],
        );
        let report = connect::test(&cfg, &creds, &standard_env(&scratch)).await;
        assert_all_ok(&report);
        open_via_tunnel(&cfg, &creds, standard_env(&scratch)).await;

        // The wrong CA is still caught through the tunnel.
        let bad = with_ssh(
            with_tls(profile(kind, host, port), mode, OTHER_CA, None, None),
            server.clone(),
            vec![],
        );
        let report = connect::test(&bad, &creds, &standard_env(&scratch)).await;
        assert!(!report.ok, "{kind:?}");
        assert_code(&report.error.unwrap(), tls_code::UNKNOWN_CA);
    }

    // PostgreSQL: the connection really is TLS, with the certificate of "postgres".
    let cfg = with_ssh(
        with_tls(
            profile(DbKind::Postgres, "postgres", 5432),
            SslMode::VerifyFull,
            CA,
            None,
            None,
        ),
        server,
        vec![],
    );
    let tunnels = TunnelManager::new(standard_env(&scratch));
    let conn = connect::open(&cfg, None, &db_password(), &tunnels)
        .await
        .unwrap();
    let ssl = scalar(&conn, "SELECT CASE WHEN ssl THEN 'tls-yes' ELSE 'tls-no' END FROM pg_stat_ssl WHERE pid = pg_backend_pid()").await;
    assert!(ssl.contains("tls-yes"), "{ssl}");
    let _ = conn.base().close().await;
    tunnels.stop(&cfg.id).await;
}

/// Plain driver connection without the connect module (sanity check of the test setup).
#[tokio::test]
async fn direct_ports_still_work_without_tls() {
    if !tls_enabled() {
        return;
    }
    let cfg = profile(DbKind::Redis, "localhost", 6379);
    let conn = driver_for(DbKind::Redis)
        .connect(ConnectParams::new(&cfg, None, None))
        .await
        .unwrap();
    let _ = conn.base().close().await;
}

// ---------------------------------------------------------------------------------------
// Redis Cluster and Sentinel through the tunnel
// ---------------------------------------------------------------------------------------
//
// `redis-cluster-ssh` / `redis-sentinel-ssh` (docker-compose.ssh-tls.yml) sit on `dbnet` only
// and announce their `dbnet` addresses, so every node address the cluster / the sentinels
// report is reachable from ssh-internal and not from the Mac: each node and the master need a
// channel of their own through the tunnel.

/// `redis-cluster-ssh` and `redis-sentinel-ssh` on `dbnet`.
const SSH_CLUSTER_IP: &str = "10.213.77.21";
const SSH_SENTINEL_IP: &str = "10.213.77.22";

fn redis_topology_profile(
    mode: RedisMode,
    nodes: Vec<String>,
    master: Option<&str>,
) -> ConnectionConfig {
    let mut cfg = profile(DbKind::Redis, "", 0);
    cfg.host = None;
    cfg.port = None;
    cfg.redis = Some(RedisTopology {
        mode,
        nodes,
        master_name: master.map(Into::into),
    });
    cfg
}

fn kv(conn: &AnyConnection) -> &Arc<dyn KeyValueConnection> {
    match conn {
        AnyConnection::KeyValue(c) => c,
        _ => panic!("not Redis"),
    }
}

async fn cmd(conn: &AnyConnection, line: &str) -> Resp {
    kv(conn)
        .command(0, line)
        .await
        .unwrap_or_else(|e| panic!("{line}: {e:#?}"))
        .reply
}

fn text(r: &Resp) -> String {
    match r {
        Resp::Str {
            v: KvBytes::Text(s),
        } => s.clone(),
        Resp::Status { v } | Resp::Int { v } => v.clone(),
        other => panic!("{other:?}"),
    }
}

/// Deletes the test keys (also after a failed assertion) and closes the tunnel.
async fn redis_cleanup(conn: &AnyConnection, pattern: &str, tunnels: &TunnelManager, id: &str) {
    let mut cursor = None;
    let mut keys = Vec::new();
    loop {
        let page = kv(conn)
            .scan(&ScanRequest {
                db: 0,
                pattern: Some(pattern.into()),
                cursor: cursor.clone(),
                count: 500,
            })
            .await
            .unwrap();
        keys.extend(page.keys.into_iter().map(|k| k.key));
        if page.cursor == "0" {
            break;
        }
        cursor = Some(page.cursor);
    }
    for chunk in keys.chunks(200) {
        kv(conn)
            .write(
                0,
                &WriteOp::Delete {
                    keys: chunk.to_vec(),
                },
            )
            .await
            .unwrap();
    }
    let _ = conn.base().close().await;
    tunnels.stop(id).await;
}

/// Starts moving `slot` from `from` to `to` (or finishes the move with `finish`): the same
/// steps as `redis-cli --cluster reshard`, sent to single nodes with the console's `@node`.
async fn move_slot_via(
    conn: &AnyConnection,
    slot: u16,
    from: &str,
    to: &str,
    finish: bool,
    masters: &[String],
) {
    let from_id = text(&cmd(conn, &format!("@{from} CLUSTER MYID")).await);
    let to_id = text(&cmd(conn, &format!("@{to} CLUSTER MYID")).await);
    cmd(
        conn,
        &format!("@{to} CLUSTER SETSLOT {slot} IMPORTING {from_id}"),
    )
    .await;
    cmd(
        conn,
        &format!("@{from} CLUSTER SETSLOT {slot} MIGRATING {to_id}"),
    )
    .await;
    let (host, port) = to.rsplit_once(':').unwrap();
    loop {
        let Resp::Array { items, .. } =
            cmd(conn, &format!("@{from} CLUSTER GETKEYSINSLOT {slot} 100")).await
        else {
            panic!()
        };
        if items.is_empty() {
            break;
        }
        let keys: Vec<String> = items.iter().map(|k| format!("\"{}\"", text(k))).collect();
        let r = cmd(
            conn,
            &format!(
                "@{from} MIGRATE {host} {port} \"\" 0 5000 AUTH dbclient KEYS {}",
                keys.join(" ")
            ),
        )
        .await;
        assert!(matches!(r, Resp::Status { .. }), "{r:?}");
    }
    if finish {
        for m in masters {
            cmd(conn, &format!("@{m} CLUSTER SETSLOT {slot} NODE {to_id}")).await;
        }
    }
}

#[tokio::test]
async fn redis_cluster_through_tunnel() {
    let Some((h, p)) = ssh_server() else { return };
    let scratch = Scratch::new();
    let mut cfg = with_ssh(
        redis_topology_profile(
            RedisMode::Cluster,
            vec![format!("{SSH_CLUSTER_IP}:7001")],
            None,
        ),
        hop(&h, p, SshAuth::Key, Some("ssh/client_ed25519")),
        vec![],
    );
    cfg.user = None;
    // The test connection checks every stage through the tunnel.
    assert_all_ok(&connect::test(&cfg, &db_password(), &standard_env(&scratch)).await);

    let tunnels = TunnelManager::new(standard_env(&scratch));
    let conn = connect::open(&cfg, None, &db_password(), &tunnels)
        .await
        .unwrap_or_else(|e| panic!("{e:#?}"));
    let prefix = format!("dbclient-ssh:{}:", uuid::Uuid::new_v4().simple());
    let body = async {
        let c = kv(&conn);
        // Six nodes, all at their dbnet addresses.
        let nodes = c.nodes().await.expect("nodes");
        assert_eq!(nodes.len(), 6, "{nodes:#?}");
        assert!(
            nodes.iter().all(|n| n.address.starts_with(SSH_CLUSTER_IP)),
            "{nodes:#?}"
        );
        let mut masters: Vec<String> = nodes
            .iter()
            .filter(|n| n.role == "master")
            .map(|n| n.address.clone())
            .collect();
        masters.sort();
        assert_eq!(masters.len(), 3);

        // Keys on every master: one channel per node, each seen by the node as coming from
        // the SSH server.
        for i in 0..200 {
            cmd(&conn, &format!("SET {prefix}k{i} v{i}")).await;
        }
        let mut seen = std::collections::HashSet::new();
        let mut count = 0;
        let mut cursor = None;
        loop {
            let page = c
                .scan(&ScanRequest {
                    db: 0,
                    pattern: Some(format!("{prefix}*")),
                    cursor: cursor.clone(),
                    count: 500,
                })
                .await
                .unwrap();
            count += page.keys.len();
            seen.extend(page.keys.iter().filter_map(|k| k.node.clone()));
            if page.cursor == "0" {
                break;
            }
            cursor = Some(page.cursor);
        }
        assert_eq!(count, 200);
        assert_eq!(seen.len(), 3, "{seen:?}");
        for m in &masters {
            let info =
                serde_json::to_string(&cmd(&conn, &format!("@{m} CLIENT INFO")).await).unwrap();
            assert!(info.contains(TUNNEL_CLIENT_IP), "{m}: {info}");
        }
        // An address that isn't one of the cluster's nodes: no channel is opened to it.
        let e = c.command(0, "@10.213.77.99:7001 PING").await.unwrap_err();
        assert!(e.message.contains("不是这个集群的节点") && e.was_not_done(), "{e:?}");

        // ASK while a slot is migrating, then MOVED once it has moved: both followed through
        // the tunnel to the other node.
        let key = format!("{prefix}k7");
        let slot = key_slot(key.as_bytes());
        let owner = c
            .redis()
            .unwrap()
            .cluster()
            .unwrap()
            .owner_addr(slot)
            .expect("owner");
        let other = masters.iter().find(|m| **m != owner).unwrap().clone();
        let r = async {
            move_slot_via(&conn, slot, &owner, &other, false, &masters).await;
            assert_eq!(
                text(&cmd(&conn, &format!("GET {key}")).await),
                "v7",
                "ASK followed"
            );
            cmd(&conn, &format!("SET {key} asked")).await;
            move_slot_via(&conn, slot, &owner, &other, true, &masters).await;
            let reply = c.command(0, &format!("GET {key}")).await.unwrap();
            assert_eq!(text(&reply.reply), "asked", "MOVED followed");
            assert_eq!(reply.node.as_deref(), Some(other.as_str()));
        };
        let moved = futures_util::FutureExt::catch_unwind(std::panic::AssertUnwindSafe(r)).await;
        // Give the slot back to its owner, whatever state the move is in.
        move_slot_via(&conn, slot, &other, &owner, true, &masters).await;
        if let Err(e) = moved {
            std::panic::resume_unwind(e);
        }
        assert_eq!(text(&cmd(&conn, &format!("GET {key}")).await), "asked");
    };
    let r = futures_util::FutureExt::catch_unwind(std::panic::AssertUnwindSafe(body)).await;
    redis_cleanup(&conn, &format!("{prefix}*"), &tunnels, &cfg.id).await;
    if let Err(e) = r {
        std::panic::resume_unwind(e);
    }
}

/// Sends one command to `host:port` over a channel of the tunnel (AUTH first), returns the
/// first reply line. For the sentinels, which the app only asks for the master.
async fn raw_through(
    tunnels: &TunnelManager,
    id: &str,
    host: &str,
    port: u16,
    password: &str,
    args: &[&str],
) -> String {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let t = tunnels.get(id).await.expect("tunnel");
    let mut s = BufReader::new(t.open_to(host, port).await.unwrap());
    let resp = |args: &[&str]| {
        let mut out = format!("*{}\r\n", args.len());
        for a in args {
            out.push_str(&format!("${}\r\n{a}\r\n", a.len()));
        }
        out
    };
    s.get_mut()
        .write_all(resp(&["AUTH", password]).as_bytes())
        .await
        .unwrap();
    s.get_mut().write_all(resp(args).as_bytes()).await.unwrap();
    let mut line = String::new();
    s.read_line(&mut line).await.unwrap();
    assert!(line.starts_with("+OK"), "AUTH: {line}");
    line.clear();
    s.read_line(&mut line).await.unwrap();
    line.trim_end().to_owned()
}

#[tokio::test]
async fn redis_sentinel_through_tunnel() {
    let Some((h, p)) = ssh_server() else { return };
    let scratch = Scratch::new();
    let cfg = with_ssh(
        redis_topology_profile(
            RedisMode::Sentinel,
            [26379, 26380, 26381]
                .iter()
                .map(|p| format!("{SSH_SENTINEL_IP}:{p}"))
                .collect(),
            Some("dbclient-master"),
        ),
        hop(&h, p, SshAuth::Password, None),
        vec![],
    );
    let creds = Credentials {
        password: Some("dbclient".into()),
        ssh: Some("tunnelpw".into()),
        sentinel_password: Some("sentinelpw".into()),
        ..Default::default()
    };
    assert_all_ok(&connect::test(&cfg, &creds, &standard_env(&scratch)).await);

    let tunnels = TunnelManager::new(standard_env(&scratch));
    let conn = connect::open(&cfg, None, &creds, &tunnels)
        .await
        .unwrap_or_else(|e| panic!("{e:#?}"));
    let prefix = format!("dbclient-ssh:{}:", uuid::Uuid::new_v4().simple());
    let body = async {
        let rc = kv(&conn).redis().unwrap();
        let before = rc.server_address().await.expect("master");
        assert!(before.starts_with(SSH_SENTINEL_IP), "{before}");
        cmd(&conn, &format!("SET {prefix}kept yes")).await;
        let info = serde_json::to_string(&cmd(&conn, "CLIENT INFO").await).unwrap();
        assert!(info.contains(TUNNEL_CLIENT_IP), "{info}");
        let nodes = kv(&conn).nodes().await.unwrap();
        assert_eq!(
            nodes.iter().filter(|n| n.role == "sentinel").count(),
            3,
            "{nodes:#?}"
        );
        assert!(nodes
            .iter()
            .any(|n| n.role == "master" && n.address == before && n.current));

        // Fail over (asked of a sentinel through the tunnel): the connection finds the new
        // master through the tunnel too.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        loop {
            let r = raw_through(
                &tunnels,
                &cfg.id,
                SSH_SENTINEL_IP,
                26379,
                "sentinelpw",
                &["SENTINEL", "FAILOVER", "dbclient-master"],
            )
            .await;
            if r.starts_with("+OK") {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "SENTINEL FAILOVER refused: {r}"
            );
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        }
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        let mut i = 0;
        loop {
            i += 1;
            let r = kv(&conn)
                .write(
                    0,
                    &WriteOp::SetString {
                        key: KvBytes::text(format!("{prefix}w")),
                        value: KvBytes::text(i.to_string()),
                        keep_ttl: false,
                    },
                )
                .await;
            let now = rc.server_address().await.unwrap();
            if r.is_ok() && now != before {
                assert!(now.starts_with(SSH_SENTINEL_IP), "{now}");
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "still on {now} after the failover ({r:?})"
            );
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        }
        assert_eq!(text(&cmd(&conn, &format!("GET {prefix}kept")).await), "yes");
        let info = serde_json::to_string(&cmd(&conn, "CLIENT INFO").await).unwrap();
        assert!(info.contains(TUNNEL_CLIENT_IP), "{info}");
    };
    let r = futures_util::FutureExt::catch_unwind(std::panic::AssertUnwindSafe(body)).await;
    redis_cleanup(&conn, &format!("{prefix}*"), &tunnels, &cfg.id).await;
    if let Err(e) = r {
        std::panic::resume_unwind(e);
    }
}
