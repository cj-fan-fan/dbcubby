//! Connection profiles: list / save / delete / test, connect / disconnect.

use serde::{Deserialize, Serialize};
use tauri::{Emitter, Manager, State};

use crate::connect::{self, slot, TestReport};
use crate::drivers::{mongodb, DbKind};
use crate::error::{DbError, DbResult};
use crate::state::AppState;
use crate::store::config::{ConnectionConfig, SshAuth};
use crate::store::connfile::SecretChanges;

/// SSH / TLS secrets typed in the connection dialog. For each: `None` = keep what is stored,
/// `Some("")` = remove it, `Some(value)` = new value.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SecretInput {
    #[serde(default)]
    pub ssh: Option<String>,
    #[serde(default)]
    pub jumps: Vec<Option<String>>,
    #[serde(default)]
    pub tls_passphrase: Option<String>,
    /// Redis Sentinel: the sentinels' password.
    #[serde(default)]
    pub sentinel: Option<String>,
}

impl SecretInput {
    fn is_empty(&self) -> bool {
        self.ssh.is_none()
            && self.jumps.iter().all(Option::is_none)
            && self.tls_passphrase.is_none()
            && self.sentinel.is_none()
    }
}

/// Whether a profile may have SSH / TLS / sentinel secrets in the store.
fn uses_extra_secrets(c: &ConnectionConfig) -> bool {
    c.ssh.is_some()
        || c.tls
            .as_ref()
            .is_some_and(|t| t.cert_file.is_some() || t.key_file.is_some())
        || slot::uses_sentinel(c)
}

/// Store changes for the SSH / TLS slots of `saved`: typed values, plus removal of slots the
/// profile no longer uses (fewer jump hosts, agent instead of password, no client key).
fn secret_changes(
    saved: &ConnectionConfig,
    input: &SecretInput,
    stored: &[String],
) -> Vec<(String, Option<String>)> {
    let id = &saved.id;
    let value = |v: &Option<String>| {
        v.as_ref()
            .map(|s| Some(s.clone()).filter(|s| !s.is_empty()))
    };
    let mut changes: Vec<(String, Option<String>)> = Vec::new();
    let mut wanted = Vec::new();
    if let Some(ssh) = saved.ssh.as_ref().filter(|_| saved.kind != DbKind::Sqlite) {
        if ssh.server.auth != SshAuth::Agent {
            wanted.push(slot::ssh(id));
            if let Some(v) = value(&input.ssh) {
                changes.push((slot::ssh(id), v));
            }
        }
        for (i, hop) in ssh.jumps.iter().enumerate() {
            if hop.auth != SshAuth::Agent {
                wanted.push(slot::jump(id, i));
                if let Some(v) = input.jumps.get(i).and_then(value) {
                    changes.push((slot::jump(id, i), v));
                }
            }
        }
    }
    if saved
        .tls
        .as_ref()
        .is_some_and(|t| t.cert_file.is_some() || t.key_file.is_some())
    {
        wanted.push(slot::tls(id));
        if let Some(v) = value(&input.tls_passphrase) {
            changes.push((slot::tls(id), v));
        }
    }
    if slot::uses_sentinel(saved) {
        wanted.push(slot::sentinel(id));
        if let Some(v) = value(&input.sentinel) {
            changes.push((slot::sentinel(id), v));
        }
    }
    for key in stored {
        // `<id>#agent`: the AI agent's own account (1.7.0), managed in its settings.
        if key != id
            && !key.ends_with("#agent")
            && !wanted.contains(key)
            && !changes.iter().any(|(k, _)| k == key)
        {
            changes.push((key.clone(), None));
        }
    }
    changes
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ConnectInfo {
    pub server_version: String,
    pub databases: Vec<String>,
}

#[tauri::command]
pub async fn list_connections(state: State<'_, AppState>) -> DbResult<Vec<ConnectionConfig>> {
    Ok(state.store.list().await)
}

/// The connections that connect with a password typed in this run (ids only).
#[tauri::command]
pub fn typed_passwords(state: State<'_, AppState>) -> Vec<String> {
    state.typed_for()
}

/// Saves a profile. `password`: `Some` = new value, `None` = keep what is stored.
/// `secrets`: SSH / TLS secrets (see [`SecretInput`]); they are always stored, like a saved
/// password, never in the profile.
#[tauri::command]
pub async fn save_connection(
    state: State<'_, AppState>,
    config: ConnectionConfig,
    password: Option<String>,
    secrets: Option<SecretInput>,
) -> DbResult<ConnectionConfig> {
    save_in(&state, config, password, secrets.unwrap_or_default()).await
}

/// [`save_connection`] without Tauri (tests).
pub async fn save_in(
    state: &AppState,
    config: ConnectionConfig,
    password: Option<String>,
    input: SecretInput,
) -> DbResult<ConnectionConfig> {
    let (config, password) = normalize(config, password);
    validate(&config)?;
    let new_password = password.is_some() || !input.is_empty();
    let Saved { before, config } = save_all(state, vec![ToSave { config, password, secrets: input }]).await?.remove(0);
    // Connection settings changed: drop open connections so they reconnect with them.
    // Cosmetic changes (name, color, environment, tree options) keep them.
    if new_password || !before.is_some_and(|b| b.same_connection(&config)) {
        state.disconnect(&config.id).await;
    }
    // Agents and Ask reconnect with the new settings: the store told them (`watch_store`).
    Ok(config)
}

/// A connection to save, with what was typed for it.
pub struct ToSave {
    pub config: ConnectionConfig,
    /// `Some`: the new password, kept only in memory when the connection doesn't save it.
    pub password: Option<String>,
    pub secrets: SecretInput,
}

pub struct Saved {
    /// As it was (`None`: new).
    pub before: Option<ConnectionConfig>,
    pub config: ConnectionConfig,
}

/// Saves connections together with their passwords: all of it, or nothing. Every way to save a
/// connection whose passwords may change goes through here (a `.dbconn` import does the same in
/// `store::connfile::apply`).
///
/// The passwords are written first, in one write, then the list; when the list can't be written
/// the passwords go back. Meanwhile nobody reads either ([`crate::state::AppState::saved`]), so a
/// password is never sent to a host it was not saved for. Open connections are the caller's.
pub async fn save_all(state: &AppState, items: Vec<ToSave>) -> DbResult<Vec<Saved>> {
    let mut items = items;
    for i in &mut items {
        // The id first: it names the passwords.
        i.config = crate::store::config::ready(i.config.clone())?;
    }
    let save = state.store.saving().await;
    let old: Vec<Option<ConnectionConfig>> =
        items.iter().map(|i| save.before().iter().find(|c| c.id == i.config.id).cloned()).collect();
    let r = async {
        let mut changes = SecretChanges::default();
        for (i, before) in items.iter().zip(&old) {
            changes.0.append(&mut changes_of(state, i, before.as_ref()).await?.0);
        }
        let keys = changes.keys();
        let undo = state.secrets.change(changes).await?;
        let next = items.iter().fold(save.before().to_vec(), |list, i| crate::store::config::with(&list, &i.config));
        match save.write(next).await {
            Ok(()) => {
                state.secrets.settle(&keys);
                Ok(())
            }
            Err(e) => Err(state.secrets.undo(undo, e).await),
        }
    }
    .await;
    if r.is_ok() {
        // Passwords typed for this run only belong to the pair too.
        for (i, before) in items.iter_mut().zip(&old) {
            // Typed for another server or account: asked for again.
            if before.as_ref().is_some_and(|b| !b.same_login(&i.config)) {
                state.forget_password(&i.config.id);
            }
            if let Some(pw) = i.password.take() {
                if saves_password(&i.config) {
                    state.forget_password(&i.config.id);
                } else if i.config.kind != DbKind::Sqlite {
                    state.remember_password(&i.config.id, pw).await;
                }
            }
        }
    }
    save.finish().await;
    r?;
    for (i, before) in items.iter().zip(&old) {
        if before.as_ref().is_some_and(saves_password) && !saves_password(&i.config) {
            // Gone from the shared item already; this is for the item of older versions, which
            // the connection doesn't use any more either way.
            let (secrets, id) = (state.secrets.clone(), i.config.id.clone());
            if let Err(e) = crate::i18n::spawn_blocking(move || secrets.delete_password(&id)).await? {
                eprintln!("db-client: could not delete the old keychain item: {}", e.message);
            }
        }
    }
    Ok(items.into_iter().zip(old).map(|(i, before)| Saved { before, config: i.config }).collect())
}

/// What a save changes in the password store. Nothing typed and no password less to keep (a new
/// name or color): the store isn't even read, which on macOS may ask the owner.
async fn changes_of(state: &AppState, i: &ToSave, before: Option<&ConnectionConfig>) -> DbResult<SecretChanges> {
    let cfg = &i.config;
    let wanted = slot::wanted(cfg);
    let less = before.is_some_and(|b| slot::wanted(b).iter().any(|s| !wanted.contains(s)));
    let mut out = SecretChanges::default();
    if saves_password(cfg) {
        if let Some(pw) = &i.password {
            out.0.push((cfg.id.clone(), Some(pw.clone())));
        }
    } else if before.is_some_and(saves_password) {
        out.0.push((cfg.id.clone(), None));
    }
    if less || !i.secrets.is_empty() {
        let stored = if before.is_some_and(uses_extra_secrets) {
            let (secrets, id) = (state.secrets.clone(), cfg.id.clone());
            crate::i18n::spawn_blocking(move || secrets.keys_of(&id)).await??
        } else {
            Vec::new()
        };
        out.0.append(&mut secret_changes(cfg, &i.secrets, &stored));
    }
    Ok(out)
}

#[tauri::command]
#[allow(clippy::too_many_arguments)] // Tauri states and the dialog's two choices
pub async fn delete_connection(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
    vrels: State<'_, std::sync::Arc<crate::store::virtual_relations::VirtualRelations>>,
    datagen: State<'_, crate::store::datagen_prefs::DatagenPrefs>,
    notes: State<'_, std::sync::Arc<crate::notes::Notes>>,
    id: String,
    keep_notes: Option<bool>,
    delete_backups: Option<bool>,
) -> DbResult<Option<String>> {
    state.disconnect(&id).await;
    state.forget_password(&id);
    let before = state.store.get(&id).await.ok();
    let had_saved_password = before.as_ref().is_some_and(saves_password);
    let had_extra = before.as_ref().is_some_and(uses_extra_secrets);
    state.store.remove(&id).await?;
    let unsure = state.secrets.settle_deleted(&id);
    // The connection's virtual relations (ER diagram) go with it; failing to drop them is harmless.
    let _ = vrels.remove_connection(&id);
    // So do the test data generator's remembered settings.
    let _ = datagen.remove_connection(&id);
    // Its notes too, unless the owner chose to keep them (an import of the same connection
    // from a `.dbconn` file then finds them again).
    // Its waiting proposals always go (accepting one would write notes of a connection that
    // no longer exists).
    if !keep_notes.unwrap_or(false) {
        let _ = notes.remove_connection(&id);
        // Its display rules are part of its notes (1.15.0).
        if let Some(d) = app.try_state::<std::sync::Arc<crate::novice::display::Displays>>() {
            let _ = d.remove_connection(&id);
        }
    } else {
        let _ = notes.remove_proposals_of(&id);
    }
    let _ = app.emit(
        crate::commands::notes::EVENT_PROPOSALS,
        serde_json::json!({}),
    );
    // Its switch for the names foreign keys point at, always (1.15.0).
    if let Some(n) = app.try_state::<crate::novice::Novice>() {
        n.remove_connection(&id);
    }
    // Its health check results (1.13.0).
    if let Some(h) = app.try_state::<std::sync::Arc<crate::health::model::HealthStore>>() {
        h.remove(&id);
    }
    // Its questions and Ask settings (1.14.0); the database overview stays with the notes.
    // (Its own connection was dropped when the store removed it.)
    if let Some(qa) = app.try_state::<std::sync::Arc<crate::commands::qa::Qa>>() {
        qa.store.remove_connection(&id, keep_notes.unwrap_or(false));
    }
    // Its backup settings and baselines go; its backups stay unless asked (1.12.0: they are
    // listed under "deleted connections" in Settings › Backups).
    let _ = state.backups.policy.remove(&id);
    let left;
    {
        let b = state.backups.clone();
        let id = id.clone();
        let all = delete_backups.unwrap_or(false);
        left = crate::i18n::spawn_blocking(move || {
            b.store.delete_state(&id);
            all.then(|| b.store.delete_conn(&id).err()).flatten().map(|e| backups_left(&e))
        })
        .await
        .ok()
        .flatten();
    }
    // Its scheduled tasks are switched off (they would only fail); the list says why.
    if let Some(s) = app.try_state::<std::sync::Arc<crate::schedule::engine::Scheduler>>() {
        s.connection_deleted(&id, crate::schedule::engine::now_ms() / 1000);
    }
    // What it may send to AI (1.9.0).
    if let Some(ai) = app.try_state::<std::sync::Arc<crate::ai::Ai>>() {
        let _ = ai.prefs.remove_conn(&id);
        ai.forget_schemas(&id);
    }
    // What agents were allowed on it, and their own account's password.
    let mut agent_account = false;
    if let Some(agent) = app.try_state::<std::sync::Arc<crate::agent::Agent>>() {
        agent_account = agent.access.get(&id).account.is_some();
        let _ = agent.access.remove(&id);
        agent.connection_changed(&state, &id).await;
    }
    if !had_saved_password && !had_extra && !agent_account && !unsure {
        return Ok(left);
    }
    let secrets = state.secrets.clone();
    crate::i18n::spawn_blocking(move || secrets.delete_connection(&id)).await??;
    Ok(left)
}

/// The connection is gone, its backups (or some) are not.
fn backups_left(e: &DbError) -> String {
    match e.data.as_ref().and_then(|d| d.get("left")) {
        Some(count) => tr!(BACKUP_CONN_DELETED_LEFT, count),
        None => tr!(BACKUP_CONN_DELETED_KEPT, why = e.message),
    }
}

/// Whether the profile keeps its password in the keychain.
fn saves_password(config: &ConnectionConfig) -> bool {
    config.kind != DbKind::Sqlite && config.save_password
}

/// Tests an unsaved (or edited) profile step by step (SSH, tunnel, database). Secrets not
/// typed in the dialog come from the store. Failures are in the report, not an `Err`.
#[tauri::command]
pub async fn test_connection(
    state: State<'_, AppState>,
    config: ConnectionConfig,
    password: Option<String>,
    secrets: Option<SecretInput>,
) -> DbResult<TestReport> {
    let (config, password) = normalize(config, password);
    validate(&config)?;
    let input = secrets.unwrap_or_default();
    let mut creds = if config.id.is_empty() {
        connect::Credentials::default()
    } else {
        // What was typed here isn't read: it may be the cure for what can't be used.
        let mut given = Vec::new();
        given.extend(password.as_ref().map(|_| config.id.clone()));
        given.extend(input.ssh.as_ref().map(|_| slot::ssh(&config.id)));
        given.extend(input.jumps.iter().enumerate().filter(|(_, v)| v.is_some()).map(|(i, _)| slot::jump(&config.id, i)));
        given.extend(input.tls_passphrase.as_ref().map(|_| slot::tls(&config.id)));
        given.extend(input.sentinel.as_ref().map(|_| slot::sentinel(&config.id)));
        state.credentials(&config, &given).await?
    };
    let typed = |v: Option<String>| v.filter(|s| !s.is_empty());
    if password.is_some() {
        creds.password = typed(password);
    }
    if input.ssh.is_some() {
        creds.ssh = typed(input.ssh);
    }
    for (i, v) in input.jumps.into_iter().enumerate() {
        if v.is_some() {
            if creds.jumps.len() <= i {
                creds.jumps.resize(i + 1, None);
            }
            creds.jumps[i] = typed(v);
        }
    }
    if input.sentinel.is_some() {
        creds.sentinel_password = typed(input.sentinel.clone());
    }
    if input.tls_passphrase.is_some() {
        creds.tls_passphrase = typed(input.tls_passphrase);
    }
    Ok(connect::test(&config, &creds, &state.tunnels.env).await)
}

/// Opens the metadata connection and lists databases.
/// `password` is for profiles that do not save one; it is kept in memory only.
#[tauri::command]
pub async fn connect(
    state: State<'_, AppState>,
    id: String,
    password: Option<String>,
) -> DbResult<ConnectInfo> {
    if let Some(pw) = password {
        state.remember_password(&id, pw).await;
    }
    let result = async {
        let conn = state.meta(&id, None).await?;
        let base = conn.base();
        Ok::<_, DbError>(ConnectInfo {
            server_version: base.server_version().await?,
            databases: base.list_databases().await?,
        })
    }
    .await;
    if let Err(e) = &result {
        state.note_error(&id, e).await;
    }
    result
}

#[tauri::command]
pub async fn disconnect(state: State<'_, AppState>, id: String) -> DbResult<()> {
    state.disconnect(&id).await;
    Ok(())
}

/// Tidies a profile before it is tested or saved. A MongoDB connection string may carry a
/// password: it is taken out and handled like a typed password (keychain, or memory only),
/// so `connections.json` never contains it.
fn normalize(
    mut config: ConnectionConfig,
    password: Option<String>,
) -> (ConnectionConfig, Option<String>) {
    let blank = |v: Option<String>| v.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty());
    config.uri = blank(config.uri.take());
    config.auth_source = blank(config.auth_source.take());
    // The separator is not trimmed: " " or " | " are valid separators.
    config.key_separator = config
        .key_separator
        .take()
        .filter(|s| !s.is_empty() && s != ":");
    if config.kind != DbKind::Mongodb {
        config.uri = None;
        config.auth_source = None;
    }
    if config.kind != DbKind::Redis {
        config.key_separator = None;
        config.redis = None;
    }
    if let Some(topo) = config.redis.as_mut() {
        topo.nodes = topo
            .nodes
            .iter()
            .map(|n| n.trim().to_owned())
            .filter(|n| !n.is_empty())
            .collect();
        topo.master_name = blank(topo.master_name.take());
        if topo.mode == crate::store::config::RedisMode::Cluster {
            topo.master_name = None;
        }
    }
    if config.kind == DbKind::Sqlite {
        config.ssh = None;
        config.tls = None;
    }
    if let Some(tls) = config.tls.as_mut() {
        for f in [&mut tls.ca_file, &mut tls.cert_file, &mut tls.key_file] {
            *f = blank(f.take());
        }
    }
    if config.tls.as_ref().is_some_and(|t| t.is_empty()) {
        config.tls = None;
    }
    if let Some(ssh) = config.ssh.as_mut() {
        for hop in std::iter::once(&mut ssh.server).chain(ssh.jumps.iter_mut()) {
            hop.host = hop.host.trim().to_owned();
            hop.user = hop.user.trim().to_owned();
            hop.key_file = blank(hop.key_file.take());
        }
    }
    let mut password = password;
    if let Some(uri) = config.uri.take() {
        let (stripped, in_uri) = mongodb::split_uri_password(&uri);
        config.uri = Some(stripped);
        if in_uri.is_some() {
            password = in_uri;
        }
    }
    (config, password)
}

fn validate(config: &ConnectionConfig) -> DbResult<()> {
    match config.kind {
        DbKind::Sqlite => {
            if config.file_path.as_deref().unwrap_or("").trim().is_empty() {
                return Err(DbError::config(trs!(COMMANDS_CHOOSE_SQLITE_DATABASE_FILE)));
            }
        }
        DbKind::Mongodb if config.uri.is_some() => {
            let uri = config.uri.as_deref().unwrap_or("");
            if !uri.starts_with("mongodb://") && !uri.starts_with("mongodb+srv://") {
                return Err(DbError::config(trs!(
                    COMMANDS_CONNECTION_STRING_SHOULD_START_MONGODB
                )));
            }
            if config.ssh_tunnel().is_some() {
                mongodb::tunnel_host(uri)?;
            }
        }
        DbKind::Redis if config.redis.is_some() => {
            let topo = config.redis.as_ref().expect("checked");
            topo.addresses().map_err(DbError::config)?;
            if topo.mode == crate::store::config::RedisMode::Sentinel && topo.master_name.is_none()
            {
                return Err(DbError::config(trs!(COMMANDS_FILL_PRIMARY_NAME_NAME_AFTER)));
            }
        }
        DbKind::Postgres | DbKind::Mysql | DbKind::Mongodb | DbKind::Redis => {
            if config.host.as_deref().unwrap_or("").trim().is_empty() {
                return Err(DbError::config(trs!(COMMANDS_FILL_HOST_ADDRESS)));
            }
        }
    }
    if let Some(ssh) = config.ssh_tunnel() {
        for hop in ssh.hops() {
            if hop.host.trim().is_empty() {
                return Err(DbError::config(trs!(COMMANDS_FILL_SSH_HOST_SSH_TAB)));
            }
            if hop.auth == SshAuth::Key && hop.key_file.as_deref().unwrap_or("").trim().is_empty() {
                return Err(DbError::config(tr!(
                    COMMANDS_CHOOSE_PRIVATE_KEY_FILE_SSH,
                    host = hop.host.trim()
                )));
            }
        }
    }
    if config.kind == DbKind::Redis {
        if let Some(db) = config.database.as_deref().filter(|d| !d.trim().is_empty()) {
            if crate::drivers::redis::parse_db(db).is_none() {
                return Err(DbError::config(trs!(COMMANDS_DEFAULT_DB_SHOULD_NUMBER_E)));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::config::Environment;

    fn mongo(uri: &str) -> ConnectionConfig {
        ConnectionConfig {
            id: String::new(),
            name: "m".into(),
            kind: DbKind::Mongodb,
            color: None,
            environment: Environment::Dev,
            host: None,
            port: None,
            user: None,
            database: None,
            ssl_mode: None,
            save_password: true,
            show_system_databases: false,
            file_path: None,
            uri: Some(uri.into()),
            auth_source: Some("  ".into()),
            key_separator: Some(":".into()),
            ssh: None,
            tls: None,
            connect_timeout_secs: None,
            manual_commit: None,
            transaction_pool: None,
            redis: None,
        }
    }

    #[test]
    fn unused_secret_slots_are_removed() {
        use crate::store::config::{SshConfig, SshHop, TlsFiles};
        let mut cfg = mongo("mongodb://h/");
        cfg.id = "c1".into();
        let hop = |auth| SshHop {
            host: "j".into(),
            port: None,
            user: String::new(),
            auth,
            key_file: None,
        };
        cfg.ssh = Some(SshConfig {
            enabled: true,
            server: hop(SshAuth::Password),
            jumps: vec![hop(SshAuth::Agent)],
            alias: None,
            keepalive_secs: None,
        });
        let stored = vec![
            "c1".to_string(),
            "c1#ssh".into(),
            "c1#jump0".into(),
            "c1#jump1".into(),
            "c1#tls".into(),
        ];
        let input = SecretInput {
            ssh: Some("new".into()),
            ..Default::default()
        };
        let mut changes = secret_changes(&cfg, &input, &stored);
        changes.sort();
        assert_eq!(
            changes,
            vec![
                ("c1#jump0".to_string(), None),
                ("c1#jump1".to_string(), None),
                ("c1#ssh".to_string(), Some("new".to_string())),
                ("c1#tls".to_string(), None),
            ]
        );
        // A client key keeps its passphrase slot; "" removes it.
        cfg.tls = Some(TlsFiles {
            ca_file: None,
            cert_file: Some("/c.pem".into()),
            key_file: Some("/k.pem".into()),
        });
        let input = SecretInput {
            tls_passphrase: Some(String::new()),
            ..Default::default()
        };
        let changes = secret_changes(&cfg, &input, &["c1#tls".into()]);
        assert_eq!(changes, vec![("c1#tls".to_string(), None)]);
        let changes = secret_changes(
            &cfg,
            &SecretInput::default(),
            &["c1#tls".into(), "c1#ssh".into()],
        );
        assert!(changes.is_empty(), "{changes:?}");
    }

    #[test]
    fn connection_string_password_never_stays_in_the_profile() {
        let (cfg, pw) = normalize(mongo(" mongodb://ann:p%40ss@h:27017/shop "), None);
        assert_eq!(cfg.uri.as_deref(), Some("mongodb://ann@h:27017/shop"));
        assert_eq!(pw.as_deref(), Some("p@ss"));
        assert_eq!(cfg.auth_source, None);
        assert_eq!(cfg.key_separator, None);
        let json = serde_json::to_string(&cfg).unwrap();
        assert!(!json.contains("p@ss") && !json.contains("p%40ss"), "{json}");
        validate(&cfg).unwrap();

        // No password in the string: the typed one is kept.
        let (cfg, pw) = normalize(mongo("mongodb://ann@h/"), Some("typed".into()));
        assert_eq!(cfg.uri.as_deref(), Some("mongodb://ann@h/"));
        assert_eq!(pw.as_deref(), Some("typed"));

        assert!(validate(&normalize(mongo("http://x"), None).0).is_err());
        // Empty string = host form, which needs a host.
        assert!(validate(&normalize(mongo(" "), None).0).is_err());
    }
}
