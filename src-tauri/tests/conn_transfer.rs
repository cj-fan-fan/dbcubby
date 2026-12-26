//! Exporting connections from one "machine" and importing them on another, then connecting
//! with the imported profiles to real databases.
//!
//! ```sh
//! TEST_PG_URL=postgres://dbclient:dbclient@localhost:5432/dbclient \
//! TEST_MYSQL_URL=mysql://dbclient:dbclient@localhost:3306/dbclient \
//! TEST_REDIS_URL=redis://localhost:6379/15 \
//! TEST_MONGO_URL='mongodb://dbclient:dbclient@localhost:27017/?authSource=admin' \
//! TEST_SSH=localhost:2223 TEST_SSH_JUMP=localhost:2222 \
//!   cargo test --test conn_transfer -- --nocapture
//! ```
//!
//! SQLite (a copy of examples/sample.sqlite) always runs; each server only when its variable
//! is set. Every profile carries passwords: PostgreSQL, MySQL and MongoDB their own; Redis a
//! throw-away ACL user `dbclient_xfer_<random>` (removed at the end); the SSH profiles a
//! tunnel password, a key passphrase and a jump host password. The two machines are two
//! temporary directories (connections.json, the development-build password file, the app's
//! known_hosts); nothing of the user's is read or written, and the temporary files go away.

use std::collections::HashSet;
use std::panic::AssertUnwindSafe;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use db_client_lib::commands::connfile::{
    export_in, import_apply_in, import_open_in, ExportRequest, PendingImports,
};
use db_client_lib::drivers::{AnyConnection, DbKind};
use db_client_lib::er::model::TableKey;
use db_client_lib::ssh::known_hosts::KnownHosts;
use db_client_lib::ssh::SshEnv;
use db_client_lib::state::AppState;
use db_client_lib::store::config::{
    ConfigStore, ConnectionConfig, Environment, SshAuth, SshConfig, SshHop, SslMode,
};
use db_client_lib::store::connfile::{self, code, KdfParams};
use db_client_lib::store::favorites::Favorites;
use db_client_lib::store::history::History;
use db_client_lib::store::secrets::Secrets;
use db_client_lib::store::settings::Settings;
use db_client_lib::agent::access::Sensitive;
use db_client_lib::notes::{ColumnNote, Notes, TargetKind, ValueNote};
use db_client_lib::store::virtual_relations::{VirtualRelation, VirtualRelations};
use futures_util::FutureExt;

const PASSPHRASE: &str = "导出口令 export-2026";

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.trim().is_empty())
}

/// `scheme://user:password@host:port/db?…` → parts (enough for the test URLs).
fn url_parts(url: &str) -> (String, String, String, u16, String) {
    let rest = url.split_once("://").expect("scheme").1;
    let (auth, rest) = rest.rsplit_once('@').expect("user:password@");
    let (user, password) = auth.split_once(':').unwrap_or((auth, ""));
    let (hostport, db) = rest.split_once('/').unwrap_or((rest, ""));
    let (host, port) = hostport.rsplit_once(':').expect("host:port");
    let db = db.split('?').next().unwrap_or("");
    (
        user.into(),
        password.into(),
        host.into(),
        port.parse().expect("port"),
        db.into(),
    )
}

fn host_port(var: &str) -> Option<(String, u16)> {
    let v = env(var)?;
    let (h, p) = v.trim().rsplit_once(':').unwrap_or((v.trim(), "22"));
    Some((h.to_owned(), p.parse().expect("port")))
}

fn secrets_dir() -> PathBuf {
    std::env::var_os("TEST_SECRETS_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../docker/secrets"))
}

fn profile(id: &str, name: &str, kind: DbKind) -> ConnectionConfig {
    ConnectionConfig {
        id: id.into(),
        name: name.into(),
        kind,
        color: Some("green".into()),
        environment: Environment::Test,
        host: None,
        port: None,
        user: None,
        database: None,
        ssl_mode: Some(SslMode::Disable),
        save_password: kind != DbKind::Sqlite,
        show_system_databases: false,
        file_path: None,
        uri: None,
        auth_source: None,
        key_separator: None,
        ssh: None,
        tls: None,
        connect_timeout_secs: Some(10),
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
        key_file: key.map(|k| secrets_dir().join(k).display().to_string()),
    }
}

/// One "machine": its own config directory (connections.json, known_hosts) and data
/// directory (password file, history…), like the app's development build.
fn machine(root: &Path) -> AppState {
    let config_dir = root.join("config");
    let data_dir = root.join("data");
    let store = ConfigStore::load(&config_dir).unwrap();
    let secrets = Secrets::dev_file(data_dir.join("passwords.json"));
    // Only the app's own known_hosts: never `~/.ssh/known_hosts`.
    let ssh = Arc::new(SshEnv::new(KnownHosts {
        read_only: vec![],
        app_file: config_dir.join("known_hosts"),
    }));
    let settings = Settings::load(&data_dir);
    let history = History::open(&data_dir, settings.clone()).unwrap();
    AppState::new(
        store,
        secrets,
        ssh,
        history,
        Favorites::load(&data_dir),
        settings,
    )
}

struct Profile {
    cfg: ConnectionConfig,
    secrets: Vec<(String, String)>,
    /// Only reachable through the tunnel (a docker service name), so connecting proves it.
    via_tunnel: bool,
}

/// Every profile the environment allows, with its secrets.
fn profiles(sqlite_copy: &Path, redis_user: &str, redis_password: &str) -> Vec<Profile> {
    let mut out = Vec::new();
    let mut lite = profile("conn-xfer-sqlite", "SQLite 示例副本", DbKind::Sqlite);
    lite.file_path = Some(sqlite_copy.display().to_string());
    out.push(Profile {
        cfg: lite,
        secrets: vec![],
        via_tunnel: false,
    });
    if let Some(url) = env("TEST_PG_URL") {
        let (user, password, host, port, db) = url_parts(&url);
        let mut c = profile("conn-xfer-pg", "PG 测试", DbKind::Postgres);
        (c.host, c.port, c.user, c.database) = (Some(host), Some(port), Some(user), Some(db));
        c.environment = Environment::Prod;
        out.push(Profile {
            secrets: vec![(c.id.clone(), password)],
            cfg: c,
            via_tunnel: false,
        });
    }
    if let Some(url) = env("TEST_MYSQL_URL") {
        let (user, password, host, port, db) = url_parts(&url);
        let mut c = profile("conn-xfer-mysql", "MySQL 测试", DbKind::Mysql);
        (c.host, c.port, c.user, c.database) = (Some(host), Some(port), Some(user), Some(db));
        out.push(Profile {
            secrets: vec![(c.id.clone(), password)],
            cfg: c,
            via_tunnel: false,
        });
    }
    if let Some(url) = env("TEST_MONGO_URL") {
        let (uri, password) = db_client_lib::drivers::mongodb::split_uri_password(&url);
        let mut c = profile("conn-xfer-mongo", "Mongo 测试", DbKind::Mongodb);
        c.uri = Some(uri);
        out.push(Profile {
            secrets: vec![(
                c.id.clone(),
                password.expect("TEST_MONGO_URL has a password"),
            )],
            cfg: c,
            via_tunnel: false,
        });
    }
    if let Some(url) = env("TEST_REDIS_URL") {
        let rest = url.split_once("://").unwrap().1;
        let (hostport, db) = rest.split_once('/').unwrap_or((rest, "0"));
        let hostport = hostport.rsplit('@').next().unwrap();
        let (host, port) = hostport.rsplit_once(':').unwrap_or((hostport, "6379"));
        let mut c = profile("conn-xfer-redis", "Redis 测试", DbKind::Redis);
        (c.host, c.port, c.user, c.database) = (
            Some(host.into()),
            Some(port.parse().unwrap()),
            Some(redis_user.into()),
            Some(db.into()),
        );
        out.push(Profile {
            secrets: vec![(c.id.clone(), redis_password.into())],
            cfg: c,
            via_tunnel: false,
        });
    }
    if let (Some((h, p)), Some(url)) = (host_port("TEST_SSH"), env("TEST_PG_URL")) {
        // PostgreSQL by service name through ssh-internal, SSH password.
        let (user, password, _, _, db) = url_parts(&url);
        let mut c = profile("conn-xfer-pg-ssh", "PG 经 SSH（密码）", DbKind::Postgres);
        (c.host, c.port, c.user, c.database) =
            (Some("postgres".into()), Some(5432), Some(user), Some(db));
        c.ssh = Some(SshConfig {
            enabled: true,
            server: hop(&h, p, SshAuth::Password, None),
            jumps: vec![],
            alias: None,
            keepalive_secs: Some(5),
        });
        out.push(Profile {
            secrets: vec![
                (c.id.clone(), password),
                (format!("{}#ssh", c.id), "tunnelpw".into()),
            ],
            cfg: c,
            via_tunnel: true,
        });
    }
    if let (Some((jh, jp)), Some(url)) = (host_port("TEST_SSH_JUMP"), env("TEST_MYSQL_URL")) {
        // MySQL by service name: bastion (password) → ssh-internal (key with a passphrase).
        let (user, password, _, _, db) = url_parts(&url);
        let mut c = profile(
            "conn-xfer-mysql-ssh",
            "MySQL 经跳板机（私钥）",
            DbKind::Mysql,
        );
        (c.host, c.port, c.user, c.database) =
            (Some("mysql".into()), Some(3306), Some(user), Some(db));
        c.ssh = Some(SshConfig {
            enabled: true,
            server: hop(
                "ssh-internal",
                22,
                SshAuth::Key,
                Some("ssh/client_ed25519_pass"),
            ),
            jumps: vec![hop(&jh, jp, SshAuth::Password, None)],
            alias: None,
            keepalive_secs: Some(5),
        });
        out.push(Profile {
            secrets: vec![
                (c.id.clone(), password),
                (format!("{}#ssh", c.id), "sshpass".into()),
                (format!("{}#jump0", c.id), "tunnelpw".into()),
            ],
            cfg: c,
            via_tunnel: true,
        });
    }
    out
}

async fn redis_acl(url: &str, args: &[&str]) {
    let client = redis::Client::open(url).unwrap();
    let mut conn = client.get_multiplexed_async_connection().await.unwrap();
    let mut cmd = redis::cmd("ACL");
    for a in args {
        cmd.arg(*a);
    }
    let _: redis::Value = cmd.query_async(&mut conn).await.unwrap();
}

/// A query that only succeeds when logged in; for tunnelled ones also the client address.
async fn check_connection(state: &AppState, id: &str, kind: DbKind) -> String {
    let conn = state
        .meta(id, None)
        .await
        .unwrap_or_else(|e| panic!("{id}: {e:#?}"));
    let version = conn.base().server_version().await.unwrap();
    let dbs = conn.base().list_databases().await.unwrap();
    assert!(!dbs.is_empty(), "{id}: no databases");
    match (&conn, kind) {
        (AnyConnection::Relational(c), DbKind::Postgres) => {
            let mut sets = c
                .execute("SELECT current_user, host(inet_client_addr())", 10)
                .await
                .unwrap();
            format!("{version} {:?}", sets.pop().unwrap().rows)
        }
        (AnyConnection::Relational(c), DbKind::Mysql) => {
            let mut sets = c
                .execute("SELECT CURRENT_USER(), host FROM information_schema.processlist WHERE id = CONNECTION_ID()", 10)
                .await
                .unwrap();
            format!("{version} {:?}", sets.pop().unwrap().rows)
        }
        (AnyConnection::Relational(c), DbKind::Sqlite) => {
            let mut sets = c
                .execute("SELECT count(*) FROM customers", 10)
                .await
                .unwrap();
            format!("{version} {:?}", sets.pop().unwrap().rows)
        }
        (AnyConnection::Document(c), _) => {
            let r = c
                .execute("admin", "db.runCommand({connectionStatus: 1})", 10)
                .await
                .unwrap();
            format!("{version} {}", r.docs.join(" "))
        }
        (AnyConnection::KeyValue(c), _) => {
            let r = c.command(0, "ACL WHOAMI").await.unwrap();
            format!("{version} {}", serde_json::to_string(&r.reply).unwrap())
        }
        _ => panic!("{id}: unexpected connection type"),
    }
}

#[tokio::test]
async fn export_wipe_import_and_connect() {
    // Never read the user's ~/.ssh/config.
    std::env::set_var(
        "DB_CLIENT_SSH_CONFIG",
        "/nonexistent/db-client-test-ssh-config",
    );
    let root = std::env::temp_dir().join(format!("db-client-conn-xfer-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&root).unwrap();
    let suffix = uuid::Uuid::new_v4().simple().to_string()[..10].to_owned();
    let redis_user = format!("dbclient_xfer_{suffix}");
    let redis_password = format!("pw-{suffix}-密码");
    let redis_url = env("TEST_REDIS_URL");
    if let Some(url) = &redis_url {
        let pass = format!(">{redis_password}");
        redis_acl(
            url,
            &["SETUSER", &redis_user, "on", &pass, "~*", "&*", "+@all"],
        )
        .await;
    }

    let result = AssertUnwindSafe(run(&root, &redis_user, &redis_password))
        .catch_unwind()
        .await;

    if let Some(url) = &redis_url {
        redis_acl(url, &["DELUSER", &redis_user]).await;
    }
    let _ = std::fs::remove_dir_all(&root);
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}

async fn run(root: &Path, redis_user: &str, redis_password: &str) {
    let sample = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../examples/sample.sqlite");
    let original = std::fs::read(&sample).unwrap();
    let lite_copy = root.join("files/sample-copy.sqlite");
    std::fs::create_dir_all(lite_copy.parent().unwrap()).unwrap();
    std::fs::copy(&sample, &lite_copy).unwrap();

    // ---- The old machine: profiles, passwords, trusted SSH hosts.
    let old = machine(&root.join("old"));
    let all = profiles(&lite_copy, redis_user, redis_password);
    for p in &all {
        old.store.upsert(p.cfg.clone()).await.unwrap();
        let changes: Vec<_> = p
            .secrets
            .iter()
            .map(|(k, v)| (k.clone(), Some(v.clone())))
            .collect();
        if !changes.is_empty() {
            old.secrets.update(&changes).unwrap();
        }
    }
    let tunnelled = all.iter().any(|p| p.via_tunnel);
    if tunnelled {
        // The SSH servers were confirmed on the old machine (the generated host keys).
        let known = std::fs::read_to_string(secrets_dir().join("ssh/known_hosts")).unwrap();
        std::fs::write(root.join("old/config/known_hosts"), known).unwrap();
    }
    // A virtual relation (ER diagram) on the SQLite connection.
    let old_vrels = Arc::new(VirtualRelations::load(&root.join("old/data")));
    old_vrels
        .upsert(
            "conn-xfer-sqlite",
            "main",
            VirtualRelation {
                from: TableKey::new(None, "app_settings"),
                from_columns: vec!["key".into()],
                to: TableKey::new(None, "customers"),
                to_columns: vec!["email".into()],
                note: "迁移时手工加的".into(),
                ..Default::default()
            },
            1,
        )
        .unwrap();
    // Notes (1.8.0) on the SQLite connection.
    let old_notes = Arc::new(Notes::new(&root.join("old/data")));
    old_notes
        .update("conn-xfer-sqlite", "main", |n, _| {
            let t = n.table_mut(None, "customers", TargetKind::Table);
            t.text = "客户，迁移时写的说明".into();
            // A sensitive column's value meanings stay home; another column's go along.
            let vals = |v: &str| vec![ValueNote { value: v.into(), label: "测试".into() }];
            t.columns.push(ColumnNote { name: "email".into(), meaning: "邮箱".into(), values: vals("a@example.com"), ..Default::default() });
            t.columns.push(ColumnNote { name: "tier".into(), meaning: "等级".into(), values: vals("1"), ..Default::default() });
            Ok(())
        })
        .unwrap();
    // A password typed for this run only (not saved) is not exported.
    old.remember_password("conn-xfer-sqlite", "typed only".into())
        .await;

    let file = root.join("files/连接.dbconn");
    let ids: Vec<String> = all.iter().map(|p| p.cfg.id.clone()).collect();
    let started = std::time::Instant::now();
    let summary = export_in(
        &old,
        ExportRequest {
            ids: ids.clone(),
            passphrase: Some(PASSPHRASE.into()),
            path: file.display().to_string(),
            virtual_relations: true,
            notes: true,
        },
        "DBCubby test",
        KdfParams::DEFAULT,
        Some(old_vrels.clone()),
        Some(old_notes.clone()),
        &|id| {
            if id == "conn-xfer-sqlite" {
                vec![Sensitive { table: "customers".into(), name: "email".into(), ..Default::default() }]
            } else {
                vec![]
            }
        },
    )
    .await
    .unwrap();
    let export_time = started.elapsed();
    let secret_count: usize = all.iter().map(|p| p.secrets.len()).sum();
    assert_eq!(summary.connections, all.len());
    assert_eq!(summary.secrets, secret_count);
    assert_eq!(summary.virtual_relations, 1);
    assert_eq!(summary.notes, 1);
    let bytes = std::fs::read(&file).unwrap();
    let text = String::from_utf8_lossy(&bytes);
    for p in &all {
        for (_, v) in &p.secrets {
            assert!(
                !text.contains(v.as_str()),
                "a password is readable in the file"
            );
        }
        assert!(
            !text.contains(&p.cfg.name),
            "connection name readable in the file"
        );
        if let Some(h) = &p.cfg.host {
            assert!(
                !text.contains(&format!("\"{h}\"")),
                "host {h} readable in the file"
            );
        }
    }
    assert!(!text.contains("typed only"));
    println!(
        "exported {} connections, {} secrets, {} host keys → {} bytes in {:?} (Argon2id {:?})",
        summary.connections,
        summary.secrets,
        summary.host_keys,
        bytes.len(),
        export_time,
        KdfParams::DEFAULT
    );
    drop(old);

    // ---- A new machine: nothing saved, nothing trusted.
    let new = machine(&root.join("new"));
    assert!(new.store.list().await.is_empty());
    let pending = PendingImports::default();
    let path = file.display().to_string();
    let e = import_open_in(&new, &pending, path.clone(), None)
        .await
        .unwrap_err();
    assert_eq!(e.code.as_deref(), Some(code::NEED_PASSPHRASE));
    let e = import_open_in(
        &new,
        &pending,
        path.clone(),
        Some("wrong passphrase".into()),
    )
    .await
    .unwrap_err();
    assert_eq!(e.code.as_deref(), Some(code::BAD_PASSPHRASE));
    let preview = import_open_in(&new, &pending, path.clone(), Some(PASSPHRASE.into()))
        .await
        .unwrap();
    assert!(preview.encrypted);
    assert_eq!(preview.items.len(), all.len());
    for item in &preview.items {
        assert!(
            item.conflict.is_none() && item.missing.is_empty(),
            "{item:?}"
        );
    }
    // Nothing is written before the import is confirmed.
    assert!(new.store.list().await.is_empty());
    assert!(!root.join("new/data/passwords.json").exists());

    assert_eq!(
        preview
            .items
            .iter()
            .map(|i| i.virtual_relations)
            .sum::<usize>(),
        1
    );
    let new_vrels = VirtualRelations::load(&root.join("new/data"));
    assert_eq!(preview.items.iter().map(|i| i.notes).sum::<usize>(), 1);
    let new_notes = Notes::new(&root.join("new/data"));
    let report = import_apply_in(&new, &pending, &preview.token, vec![], Some(&new_vrels), Some(&new_notes))
        .await
        .unwrap();
    assert_eq!(report.virtual_relations, 1);
    assert_eq!(report.notes, 1);
    assert!(report.notes_error.is_none());
    let imported = Notes::new(&root.join("new/data")).get("conn-xfer-sqlite", "main");
    let customers = imported.table(None, "customers").unwrap();
    assert_eq!(customers.text, "客户，迁移时写的说明");
    assert_eq!(customers.column("email").unwrap().meaning, "邮箱");
    assert!(customers.column("email").unwrap().values.is_empty(), "sensitive value meanings are not exported");
    assert_eq!(customers.column("tier").unwrap().values.len(), 1);
    // Still in the old data dir: only the export leaves them out.
    assert_eq!(old_notes.get("conn-xfer-sqlite", "main").table(None, "customers").unwrap().column("email").unwrap().values.len(), 1);
    let got = VirtualRelations::load(&root.join("new/data")).get("conn-xfer-sqlite", "main");
    assert_eq!(got.relations.len(), 1);
    assert_eq!(got.relations[0].note, "迁移时手工加的");
    assert_eq!(report.added.len(), all.len());
    assert_eq!(report.secrets, secret_count);
    assert!(report.host_keys_conflicting.is_empty());
    if tunnelled {
        assert!(report.host_keys_added >= 1, "{report:?}");
    }
    let imported = new.store.list().await;
    assert_eq!(
        imported.iter().map(|c| c.id.clone()).collect::<Vec<_>>(),
        ids,
        "ids kept, same order"
    );
    for (a, b) in imported.iter().zip(&all) {
        assert_eq!(a, &b.cfg);
    }
    // On disk: no password in connections.json, the password file private.
    // (The test databases' passwords equal their user names; check only the others.)
    let json = std::fs::read_to_string(root.join("new/config/connections.json")).unwrap();
    for p in &all {
        let profile_text = serde_json::to_string(&p.cfg).unwrap();
        for (_, v) in p
            .secrets
            .iter()
            .filter(|(_, v)| !profile_text.contains(v.as_str()))
        {
            assert!(
                !json.contains(v.as_str()),
                "a password is in connections.json"
            );
        }
    }
    if secret_count > 0 {
        assert!(db_client_lib::platform::is_private_file(&root.join("new/data/passwords.json")));
    }
    // The same file again: everything conflicts by id; skipping changes nothing.
    let again = import_open_in(&new, &pending, path, Some(PASSPHRASE.into()))
        .await
        .unwrap();
    assert!(again.items.iter().all(|i| i
        .conflict
        .as_ref()
        .is_some_and(|c| c.same_id && c.identical)));
    let skipped = import_apply_in(&new, &pending, &again.token, vec![], Some(&new_vrels), None)
        .await
        .unwrap();
    assert_eq!(skipped.skipped.len(), all.len());
    assert_eq!(new.store.list().await, imported);

    // ---- Connect with every imported profile.
    let mut tunnels_seen = HashSet::new();
    for p in &all {
        let out = check_connection(&new, &p.cfg.id, p.cfg.kind).await;
        println!("{:<28} {out}", p.cfg.name);
        if p.via_tunnel {
            // The databases see ssh-internal's address on their network.
            if p.cfg.kind != DbKind::Mongodb {
                assert!(
                    out.contains("10.213.77.10"),
                    "{}: not through the tunnel: {out}",
                    p.cfg.name
                );
            }
            tunnels_seen.insert(p.cfg.id.clone());
        }
        if p.cfg.kind == DbKind::Redis {
            assert!(out.contains(redis_user), "{out}");
        }
        new.disconnect(&p.cfg.id).await;
    }
    assert_eq!(
        tunnels_seen.len(),
        all.iter().filter(|p| p.via_tunnel).count()
    );
    // The SQLite copy was only read.
    assert_eq!(std::fs::read(&sample).unwrap(), original);
    // Unused import token is gone after use.
    assert!(
        import_apply_in(&new, &pending, &again.token, vec![], Some(&new_vrels), None)
            .await
            .is_err()
    );
    let _ = connfile::EXTENSION;
}
