//! The agent's own database account (optional, per connection): a read-only user the app can
//! create in one step with the users page of 1.5.0 (the statements are shown first, the owner
//! confirms; production connections also ask for the database name in the window). The random
//! password never leaves the backend: it goes to the password store (`<id>#agent`).
//!
//! - PostgreSQL: `LOGIN` role with `CONNECT` on the database, `USAGE` on its schemas,
//!   `SELECT` on their tables and default privileges for tables created later.
//! - MySQL: `SELECT` on the connection's database only.
//! - MongoDB: the built-in `read` role on the database (`readAnyDatabase` without one).
//! - Redis: an ACL user allowed `@read` commands minus `@dangerous`.
//! - SQLite: no accounts; agents open the file read-only.
//!
//! With sensitive columns, PostgreSQL and MySQL accounts are granted the other columns only
//! (see [`diff`]); when the marks or the tables change, [`sync_check`] says so and
//! [`sync_plan`] brings the grants up to date (shown first, confirmed by the owner).

use std::collections::{HashMap, HashSet};

use serde::Serialize;
use tokio::sync::Mutex;

use crate::commands::users::{apply_in, close_in, open_with, plan_in, UserPages};
use crate::drivers::DbKind;
use crate::error::{DbError, DbResult};
use crate::state::{AppState, SavedPair};
use crate::store::config::ConnectionConfig;
use crate::users::{ApplyOutcome, Attrs, Change, ObjKind, ObjectRef, PlanView, PrincipalKey};

use super::access::Sensitive;
use super::sensitive::{SensitiveSet, TextRules};

/// A random password: 32 letters and digits.
pub fn random_password() -> String {
    const ALPHABET: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz23456789";
    let mut out = String::with_capacity(32);
    while out.len() < 32 {
        let mut buf = [0u8; 64];
        getrandom::fill(&mut buf).expect("system random source");
        for b in buf {
            // Rejection sampling keeps every character equally likely.
            let limit = 256 - (256 % ALPHABET.len());
            if (b as usize) < limit && out.len() < 32 {
                out.push(ALPHABET[b as usize % ALPHABET.len()] as char);
            }
        }
    }
    out
}

/// A suggested user name for a connection.
pub fn default_user(kind: DbKind) -> String {
    match kind {
        DbKind::Redis => "dbclient_agent".into(),
        _ => "dbclient_agent_ro".into(),
    }
}

pub fn valid_user(name: &str) -> DbResult<()> {
    if name.is_empty()
        || name.len() > 32
        || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        || name.starts_with(|c: char| c.is_ascii_digit())
    {
        return Err(DbError::config(trs!(AGENT_ACCOUNT_NAMES_CAN_USE_ONLY)));
    }
    Ok(())
}

/// The changes that create a read-only user.
pub fn changes(
    kind: DbKind,
    user: &str,
    password: &str,
    database: Option<&str>,
    schemas: &[String],
    creator: Option<&str>,
) -> DbResult<Vec<Change>> {
    valid_user(user)?;
    let create = |key: PrincipalKey, attrs: Attrs, roles: Vec<PrincipalKey>| Change::Create {
        key,
        role: false,
        attrs,
        password: Some(password.to_owned()),
        roles,
        privileges: vec![],
    };
    let grant = |key: &PrincipalKey, object: ObjectRef, p: &str| Change::Grant {
        key: key.clone(),
        object,
        privileges: vec![p.to_owned()],
        columns: vec![],
        grant_option: false,
    };
    Ok(match kind {
        DbKind::Postgres => {
            let db = database
                .ok_or_else(|| DbError::config(trs!(AGENT_CONNECTION_HAS_NO_DEFAULT_DATABASE)))?;
            let key = PrincipalKey::named(user);
            let mut v = vec![create(
                key.clone(),
                Attrs {
                    login: Some(true),
                    superuser: Some(false),
                    createdb: Some(false),
                    createrole: Some(false),
                    replication: Some(false),
                    bypassrls: Some(false),
                    inherit: Some(true),
                    ..Default::default()
                },
                vec![],
            )];
            v.push(grant(
                &key,
                ObjectRef {
                    kind: Some(ObjKind::Database),
                    database: Some(db.to_owned()),
                    name: Some(db.to_owned()),
                    ..Default::default()
                },
                "CONNECT",
            ));
            for s in schemas {
                v.push(grant(
                    &key,
                    ObjectRef {
                        kind: Some(ObjKind::Schema),
                        database: Some(db.to_owned()),
                        name: Some(s.clone()),
                        schema: Some(s.clone()),
                        ..Default::default()
                    },
                    "USAGE",
                ));
                v.push(grant(
                    &key,
                    ObjectRef {
                        kind: Some(ObjKind::AllTables),
                        database: Some(db.to_owned()),
                        schema: Some(s.clone()),
                        ..Default::default()
                    },
                    "SELECT",
                ));
                if let Some(c) = creator {
                    v.push(Change::DefaultPrivileges {
                        key: key.clone(),
                        grant: true,
                        database: Some(db.to_owned()),
                        creator: c.to_owned(),
                        schema: Some(s.clone()),
                        object_type: "tables".into(),
                        privileges: vec!["SELECT".into()],
                        grant_option: false,
                    });
                }
            }
            v
        }
        DbKind::Mysql => {
            let db = database.ok_or_else(|| {
                DbError::config(trs!(AGENT_CONNECTION_HAS_NO_DEFAULT_DATABASE))
                    .with_hint(trs!(AGENT_FILL_DEFAULT_DATABASE_CONNECTION_SETTINGS))
            })?;
            let key = PrincipalKey::at_host(user, "%");
            let whole_db = ObjectRef {
                kind: Some(ObjKind::Database),
                database: Some(db.to_owned()),
                name: Some(db.to_owned()),
                ..Default::default()
            };
            vec![
                create(key.clone(), Attrs::default(), vec![]),
                grant(&key, whole_db.clone(), "SELECT"),
                grant(&key, whole_db, "SHOW VIEW"),
            ]
        }
        DbKind::Mongodb => {
            let key = PrincipalKey {
                name: user.to_owned(),
                host: None,
                db: Some("admin".into()),
            };
            let role = match database {
                Some(d) => PrincipalKey {
                    name: "read".into(),
                    host: None,
                    db: Some(d.to_owned()),
                },
                None => PrincipalKey {
                    name: "readAnyDatabase".into(),
                    host: None,
                    db: Some("admin".into()),
                },
            };
            vec![create(key, Attrs::default(), vec![role])]
        }
        DbKind::Redis => vec![create(
            PrincipalKey::named(user),
            Attrs {
                enabled: Some(true),
                commands: Some(
                    [
                        "+@read",
                        "-@dangerous",
                        "+ping",
                        "+select",
                        "+hello",
                        "+auth",
                        "+info",
                        "+command",
                        "+client|setname",
                        "+client|setinfo",
                        "+client|id",
                        "+readonly",
                        "+memory|usage",
                    ]
                    .iter()
                    .map(|s| s.to_string())
                    .collect(),
                ),
                keys: Some(vec!["~*".into()]),
                channels: Some(vec![]),
                ..Default::default()
            },
            vec![],
        )],
        DbKind::Sqlite => {
            return Err(DbError::unsupported(trs!(
                AGENT_SQLITE_HAS_NO_ACCOUNTS_AGENT
            )));
        }
    })
}

struct Draft {
    /// The connection as it was when the statements were made.
    cfg: ConnectionConfig,
    page: String,
    user: String,
    password: String,
    changes: Vec<Change>,
    /// Only bringing an existing account's grants up to date.
    sync: bool,
    /// The database the optional statements run in, and the statements.
    database: Option<String>,
    optional: Vec<String>,
}

/// Plans waiting for the owner's confirmation.
#[derive(Default)]
pub struct Drafts(Mutex<HashMap<String, Draft>>);

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountPlan {
    pub token: String,
    pub user: String,
    pub database: Option<String>,
    pub plan: PlanView,
    /// Things the grants cannot fix, said in the preview.
    pub notes: Vec<String>,
    /// Tables and views the account is not granted in full (sensitive columns).
    pub narrowed: Vec<String>,
    /// Statements the owner may add (unticked by default): MySQL histograms on sensitive
    /// columns, which hold sample values the account can read.
    pub optional: Vec<OptionalStatement>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OptionalStatement {
    pub text: String,
    pub note: String,
}

/// Schemas of the connection's default database (PostgreSQL), without the system ones.
async fn schemas(state: &AppState, saved: &SavedPair, db: &str) -> DbResult<Vec<String>> {
    let conn = state.open_saved(saved, Some(db)).await?;
    let r = conn.relational()?.list_schemas(db).await;
    let _ = conn.base().close().await;
    let mut v = r?;
    v.retain(|s| !s.starts_with("pg_") && s != "information_schema");
    Ok(v)
}

pub async fn plan(
    state: &AppState,
    pages: &UserPages,
    drafts: &Drafts,
    conn_id: &str,
    user: &str,
    sensitive: &[Sensitive],
) -> DbResult<AccountPlan> {
    // One reading of the settings, from the look at the tables to the account's password: kept
    // with the draft.
    let saved = state.saved(conn_id).await?;
    let cfg = &saved.0;
    valid_user(user)?;
    let database = cfg.database.clone().filter(|d| !d.trim().is_empty());
    let database = match cfg.kind {
        DbKind::Postgres => Some(database.unwrap_or_else(|| "postgres".into())),
        _ => database,
    };
    let schemas = match (cfg.kind, &database) {
        (DbKind::Postgres, Some(db)) => schemas(state, &saved, db).await?,
        _ => vec![],
    };
    let password = random_password();
    let mut ch = changes(
        cfg.kind,
        user,
        &password,
        database.as_deref(),
        &schemas,
        cfg.user.as_deref(),
    )?;
    let mut narrowed = Vec::new();
    let mut optional = Vec::new();
    let mut view_notes = Vec::new();
    if let (DbKind::Postgres | DbKind::Mysql, Some(db)) = (cfg.kind, database.as_deref()) {
        let (rels, hist, unseen, grantable) = scope(state, &saved, db, &schemas, sensitive).await?;
        optional = hist;
        let show_view = grantable != Some(false);
        view_notes = mysql_view_notes(&unseen, show_view, || diff(cfg.kind, &PrincipalKey::named(user), db, &rels, &Have::default(), &schemas, true));
        narrowed = narrowed_names(&rels);
        // A schema with sensitive data gets no default privileges: a table created (or
        // dropped and created again) later would be readable in full. Such tables wait for a
        // sync (P4); unsure means unreadable.
        let narrowed_schemas = sensitive_schemas(&rels);
        ch.retain(|c| !matches!(c, Change::DefaultPrivileges { schema: Some(s), .. } if narrowed_schemas.contains(s)));
        let key = ch
            .first()
            .map(|c| c.key().clone())
            .unwrap_or_else(|| PrincipalKey::named(user));
        let have = if cfg.kind == DbKind::Postgres {
            // Right after the plan's own `GRANT SELECT ON ALL TABLES`: everything.
            Have {
                tables: rels
                    .iter()
                    .map(|r| (r.schema.clone(), r.name.clone()))
                    .collect(),
                usage: schemas.iter().cloned().collect(),
                ..Default::default()
            }
        } else {
            // MySQL: the database-level grant comes from `diff`, or per table.
            ch.truncate(1);
            Have::default()
        };
        ch.extend(diff(cfg.kind, &key, db, &rels, &have, &schemas, show_view));
    }
    let opened = open_with(state, pages, &saved).await?;
    let view = match plan_in(pages, &opened.id, &ch).await {
        Ok(v) => v,
        Err(e) => {
            close_in(pages, &opened.id).await;
            return Err(e);
        }
    };
    let notes: Vec<String> = show_view_note(&ch).into_iter().chain(view_notes).collect();
    let token = uuid::Uuid::new_v4().to_string();
    drafts.0.lock().await.insert(
        token.clone(),
        Draft {
            cfg: cfg.clone(),
            page: opened.id,
            user: user.to_owned(),
            password,
            changes: ch,
            sync: false,
            database: database.clone(),
            optional: optional.iter().map(|o| o.text.clone()).collect(),
        },
    );
    Ok(AccountPlan {
        token,
        user: user.to_owned(),
        database,
        plan: view,
        notes,
        narrowed,
        optional,
    })
}

/// The relations of the account's reach with what it may read of each; MySQL / MariaDB also
/// the views not granted because the owner's login can't see their definition, and whether
/// that login may grant SHOW VIEW ([`mysql_can_grant_show_view`]).
async fn scope(
    state: &AppState,
    saved: &SavedPair,
    db: &str,
    schemas: &[String],
    marks: &[Sensitive],
) -> DbResult<(Vec<Rel>, Vec<OptionalStatement>, Vec<String>, Option<bool>)> {
    let kind = saved.0.kind;
    let conn = state.open_saved(saved, Some(db)).await?;
    let rel = conn.relational()?.clone();
    let r = async {
        let sens = expanded(kind, rel.as_ref(), db, marks).await?;
        if kind == DbKind::Postgres {
            Ok((pg_scope(rel.as_ref(), db, schemas, &sens).await?, vec![], vec![], None))
        } else {
            let (rels, unseen) = mysql_scope(rel.as_ref(), db, &sens).await?;
            Ok((
                rels,
                mysql_histograms(rel.as_ref(), db, &sens).await?,
                unseen,
                mysql_can_grant_show_view(rel.as_ref(), db).await,
            ))
        }
    }
    .await;
    let _ = conn.base().close().await;
    r
}

/// The marks plus their other copies in the database (partitions and inheritance children,
/// generated columns): the account is granted none of them.
async fn expanded(
    kind: DbKind,
    rel: &dyn crate::drivers::RelationalConnection,
    db: &str,
    marks: &[Sensitive],
) -> DbResult<SensitiveSet> {
    let d = match kind {
        // A view here can read another database's tables: what the marks imply there counts.
        DbKind::Mysql => super::derive::mysql_in(rel, &super::derive::marked_databases(db, marks), marks).await?,
        _ => super::derive::sql(kind, rel, db, marks).await?,
    };
    Ok(SensitiveSet::derived(marks, &d))
}

/// MySQL histograms on sensitive columns: `information_schema.COLUMN_STATISTICS` shows them
/// (sample values included) to anyone who may read the column's table. Dropping them is the
/// owner's call (the optimizer uses them).
async fn mysql_histograms(
    rel: &dyn crate::drivers::RelationalConnection,
    db: &str,
    sens: &SensitiveSet,
) -> DbResult<Vec<OptionalStatement>> {
    let r = query(
        rel,
        "SELECT TABLE_NAME, COLUMN_NAME FROM information_schema.COLUMN_STATISTICS WHERE SCHEMA_NAME = ? ORDER BY 1, 2",
        vec![crate::edit::Param::Text(db.to_owned())],
    )
    .await
    .unwrap_or_default();
    let q = |s: &str| format!("`{}`", s.replace('`', "``"));
    Ok(r.into_iter()
        .filter(|row| sens.column(Some(db), None, &row[0], &row[1]))
        .map(|row| OptionalStatement {
            text: format!(
                "ANALYZE TABLE {}.{} DROP HISTOGRAM ON {}",
                q(db),
                q(&row[0]),
                q(&row[1])
            ),
            note: tr!(AGENT_SENSITIVE_COLUMN_TABLE_COLUMN_HAS, table = row[0], column = row[1]),
        })
        .collect())
}

/// Schemas (PostgreSQL) with a relation the account may not read in full.
fn sensitive_schemas(rels: &[Rel]) -> HashSet<String> {
    rels.iter()
        .filter(|r| r.want != Want::All)
        .map(|r| r.schema.clone())
        .collect()
}

/// The narrowed tables and views, schema-qualified when they span more than one schema (two
/// `customers` in different schemas would otherwise read the same).
fn narrowed_names(rels: &[Rel]) -> Vec<String> {
    let narrowed: Vec<&Rel> = rels.iter().filter(|r| r.want != Want::All).collect();
    let qualify = narrowed.iter().any(|r| r.schema != narrowed[0].schema);
    narrowed
        .into_iter()
        .map(|r| {
            let name = if qualify {
                format!("{}.{}", r.schema, r.name)
            } else {
                r.name.clone()
            };
            match &r.want {
                Want::Nothing => tr!(AGENT_NAME_NOT_GRANTED, name),
                _ => tr!(AGENT_NAME_ONLY_NON_SENSITIVE_COLUMNS, name),
            }
        })
        .collect()
}

/// Where an existing account's grants stand against the sensitive columns.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncInfo {
    /// Statements a sync would run (0: up to date).
    pub changes: usize,
    pub notes: Vec<String>,
    /// The sync changes nothing but SHOW VIEW: no table or mark changed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub show_view_only: Option<ShowViewOnly>,
}

/// A sync whose statements are all SHOW VIEW grants or revokes. An account made before 2.0.0
/// (SELECT only) lacks it; nothing about tables or sensitive columns changed then, and the
/// reason says so.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum ShowViewOnly {
    /// Only SHOW VIEW to grant.
    Missing,
    /// SHOW VIEW to take back too.
    Changed,
}

/// [`ShowViewOnly`] of a sync's changes; `None` when anything else changes, or nothing.
pub fn show_view_only(changes: &[Change]) -> Option<ShowViewOnly> {
    let only = |p: &Vec<String>, c: &Vec<String>| !p.is_empty() && c.is_empty() && p.iter().all(|p| p == "SHOW VIEW");
    let sv = |c: &Change| match c {
        Change::Grant { privileges, columns, grant_option: false, .. } => only(privileges, columns).then_some(true),
        Change::Revoke { privileges, columns, grant_option_only: false, .. } => only(privileges, columns).then_some(false),
        _ => None,
    };
    let grants: Vec<bool> = changes.iter().map(sv).collect::<Option<_>>()?;
    match grants.is_empty() {
        true => None,
        false if grants.iter().all(|g| *g) => Some(ShowViewOnly::Missing),
        false => Some(ShowViewOnly::Changed),
    }
}

struct SyncNeed {
    saved: SavedPair,
    key: PrincipalKey,
    database: String,
    changes: Vec<Change>,
    notes: Vec<String>,
    optional: Vec<OptionalStatement>,
}

/// The grants the connection's agent account (PostgreSQL / MySQL) lacks or has too many of,
/// given the sensitive columns now. `None`: no account, or nothing to grant per column.
async fn sync_need(
    state: &AppState,
    agent: &super::Agent,
    conn_id: &str,
) -> DbResult<Option<SyncNeed>> {
    let saved = state.saved(conn_id).await?;
    let cfg = &saved.0;
    let access = agent.access.get(conn_id);
    let Some(user) = access.account.clone() else {
        return Ok(None);
    };
    if !matches!(cfg.kind, DbKind::Postgres | DbKind::Mysql) {
        return Ok(None);
    }
    let db = match (
        cfg.kind,
        cfg.database.clone().filter(|d| !d.trim().is_empty()),
    ) {
        (_, Some(d)) => d,
        (DbKind::Postgres, None) => "postgres".into(),
        _ => return Ok(None),
    };
    let conn = state.open_saved(&saved, Some(&db)).await?;
    let rel = conn.relational()?.clone();
    let out = async {
        let sens = expanded(cfg.kind, rel.as_ref(), &db, &access.sensitive).await?;
        let mut notes = Vec::new();
        let (key, schemas, have) = if cfg.kind == DbKind::Postgres {
            let mut schemas = rel.list_schemas(&db).await?;
            schemas.retain(|s| !s.starts_with("pg_") && s != "information_schema");
            let exists = query(
                rel.as_ref(),
                "SELECT 1 FROM pg_roles WHERE rolname = $1",
                vec![crate::edit::Param::Text(user.clone())],
            )
            .await?;
            if exists.is_empty() {
                return Err(DbError::config(tr!(
                    AGENT_ACCOUNT_USER_NOT_FOUND_DATABASE,
                    user
                )));
            }
            let have = pg_have(rel.as_ref(), &user, &schemas).await?;
            (PrincipalKey::named(&user), schemas, have)
        } else {
            let keys = mysql_accounts(rel.as_ref(), &user).await?;
            let Some(key) = keys
                .iter()
                .find(|k| k.host.as_deref() == Some("%"))
                .or(keys.first())
                .cloned()
            else {
                return Err(
                    DbError::config(tr!(AGENT_CONNECTIONS_OWN_ACCOUNT_CANT_SEE, user))
                        .with_hint(trs!(AGENT_CHECK_AGAIN_WHEN_CONNECTED_ADMIN)),
                );
            };
            if keys.len() > 1 {
                notes.push(tr!(
                    AGENT_THERE_KEYS_COUNT_ACCOUNTS_NAMED,
                    keys_count = keys.len(),
                    user,
                    key = key.id()
                ));
            }
            let have = mysql_have(rel.as_ref(), &key, &db).await?;
            if have.global {
                notes.push(tr!(AGENT_KEY_HAS_SELECT_ALL_DATABASES, key = key.id()));
            }
            (key, vec![], have)
        };
        let (rels, optional, unseen, show_view) = if cfg.kind == DbKind::Postgres {
            (pg_scope(rel.as_ref(), &db, &schemas, &sens).await?, vec![], vec![], true)
        } else {
            let (rels, unseen) = mysql_scope(rel.as_ref(), &db, &sens).await?;
            (
                rels,
                mysql_histograms(rel.as_ref(), &db, &sens).await?,
                unseen,
                mysql_can_grant_show_view(rel.as_ref(), &db).await != Some(false),
            )
        };
        let changes = diff(cfg.kind, &key, &db, &rels, &have, &schemas, show_view);
        notes.extend(show_view_note(&changes));
        notes.extend(mysql_view_notes(&unseen, show_view, || diff(cfg.kind, &key, &db, &rels, &have, &schemas, true)));
        Ok(SyncNeed {
            saved: saved.clone(),
            key,
            database: db.clone(),
            changes,
            notes,
            optional,
        })
    }
    .await;
    let _ = conn.base().close().await;
    out.map(Some)
}

/// Whether the agent account's grants need a sync (shown in the connection's agent tab).
/// Also remembered for the status bar ([`super::Agent::needs_sync`]).
pub async fn sync_check(
    state: &AppState,
    agent: &super::Agent,
    conn_id: &str,
) -> DbResult<Option<SyncInfo>> {
    let need = sync_need(state, agent, conn_id).await;
    // What the server gives the account beyond its grants, said here too (and not only to the
    // AI tools that are then refused).
    let beyond = match (&need, agent.access.get(conn_id)) {
        (Ok(Some(n)), a) => match &a.account {
            Some(user) => owner_note(state, &n.saved.0, user, &n.database, &a.sensitive).await,
            None => None,
        },
        _ => None,
    };
    let info = need.map(|n| {
        n.map(|n| SyncInfo {
            changes: n.changes.len(),
            show_view_only: show_view_only(&n.changes),
            notes: n.notes.into_iter().chain(beyond).collect(),
        })
    });
    let name = state
        .store
        .get(conn_id)
        .await
        .map(|c| c.name)
        .unwrap_or_default();
    {
        let mut m = agent.needs_sync.lock().unwrap();
        match &info {
            Ok(Some(i)) if i.changes > 0 => {
                m.insert(conn_id.to_owned(), (name, i.changes, i.show_view_only));
            }
            Ok(_) => {
                m.remove(conn_id);
            }
            // Could not check (server down, no rights): keep what was known.
            Err(_) => {}
        }
    }
    info
}

/// What the connection's marks imply in its database (MySQL / MariaDB: in the databases the
/// marks name too; see [`super::derive`]), looked up with the connection's own account, for the
/// settings page.
pub async fn derived_for(
    state: &AppState,
    agent: &super::Agent,
    conn_id: &str,
) -> DbResult<super::derive::Derived> {
    let saved = state.saved(conn_id).await?;
    let cfg = &saved.0;
    let marks = agent.access.get(conn_id).sensitive;
    if marks.is_empty() {
        return Ok(Default::default());
    }
    match cfg.kind {
        DbKind::Sqlite => {
            super::derive::sqlite_file(cfg.file_path.as_deref().unwrap_or_default(), &marks).await
        }
        DbKind::Postgres | DbKind::Mysql => {
            let db = match (
                cfg.kind,
                cfg.database.clone().filter(|d| !d.trim().is_empty()),
            ) {
                (_, Some(d)) => d,
                (DbKind::Postgres, None) => "postgres".into(),
                _ => return Ok(Default::default()),
            };
            let conn = state.open_saved(&saved, Some(&db)).await?;
            let rel = conn.relational()?.clone();
            let d = match cfg.kind {
                // Marks of other databases imply copies in theirs.
                DbKind::Mysql => super::derive::mysql_in(rel.as_ref(), &super::derive::marked_databases(&db, &marks), &marks).await,
                _ => super::derive::sql(cfg.kind, rel.as_ref(), &db, &marks).await,
            };
            let _ = conn.base().close().await;
            d
        }
        _ => Ok(Default::default()),
    }
}

/// [`sync_check`] for every connection whose agents use a dedicated PostgreSQL / MySQL
/// account (at app start, every few minutes, after the agent hits a permission error).
pub async fn sync_scan(state: &AppState, agent: &super::Agent) {
    let all = agent.access.all();
    for cfg in state.store.list().await {
        let open = all.get(&cfg.id).is_some_and(|a| {
            a.account.is_some() && super::access::effective(&cfg, a) > super::access::Level::None
        });
        if open && matches!(cfg.kind, DbKind::Postgres | DbKind::Mysql) {
            let _ = sync_check(state, agent, &cfg.id).await;
        } else {
            agent.needs_sync.lock().unwrap().remove(&cfg.id);
        }
    }
}

/// The statements that bring the agent account's grants up to date, for the owner to
/// confirm (like [`plan`]).
pub async fn sync_plan(
    state: &AppState,
    pages: &UserPages,
    drafts: &Drafts,
    agent: &super::Agent,
    conn_id: &str,
) -> DbResult<AccountPlan> {
    let need = sync_need(state, agent, conn_id)
        .await?
        .ok_or_else(|| DbError::config(trs!(AGENT_CONNECTION_HAS_NO_DEDICATED_AGENT)))?;
    if need.changes.is_empty() {
        return Err(DbError::config(trs!(
            AGENT_DEDICATED_ACCOUNTS_PRIVILEGES_ALREADY_UP
        )));
    }
    let opened = open_with(state, pages, &need.saved).await?;
    let view = match plan_in(pages, &opened.id, &need.changes).await {
        Ok(v) => v,
        Err(e) => {
            close_in(pages, &opened.id).await;
            return Err(e);
        }
    };
    let token = uuid::Uuid::new_v4().to_string();
    drafts.0.lock().await.insert(
        token.clone(),
        Draft {
            cfg: need.saved.0,
            page: opened.id,
            user: need.key.name.clone(),
            password: String::new(),
            changes: need.changes,
            sync: true,
            database: Some(need.database.clone()),
            optional: need.optional.iter().map(|o| o.text.clone()).collect(),
        },
    );
    Ok(AccountPlan {
        token,
        user: need.key.name,
        database: Some(need.database),
        plan: view,
        notes: need.notes,
        narrowed: vec![],
        optional: need.optional,
    })
}

/// What [`apply`] did. MySQL / MariaDB: the SHOW VIEW statements run last, each on its own,
/// once the rest went through; one that fails changes nothing else (the account is made or
/// synced all the same, and reads as without SHOW VIEW): they are counted apart.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountApplied {
    #[serde(flatten)]
    pub outcome: ApplyOutcome,
    /// SHOW VIEW statements that failed (shown as failed among the steps).
    pub show_view_failed: usize,
    /// The plan had nothing but SHOW VIEW: nothing else was to change.
    pub only_show_view: bool,
}

impl std::ops::Deref for AccountApplied {
    type Target = ApplyOutcome;
    fn deref(&self) -> &ApplyOutcome {
        &self.outcome
    }
}

/// A SHOW VIEW grant or revoke of [`diff`].
fn is_show_view(c: &Change) -> bool {
    matches!(c, Change::Grant { privileges, .. } | Change::Revoke { privileges, .. } if privileges.iter().any(|p| p == "SHOW VIEW"))
}

/// The statements of `views` as not run (or failed with `error`), to be listed with the rest.
async fn view_steps(pages: &UserPages, page: &str, views: &[Change], error: Option<DbError>) -> Vec<crate::users::StepResult> {
    let texts: Vec<String> = match plan_in(pages, page, views).await {
        Ok(p) => p.statements.into_iter().map(|s| s.text).collect(),
        Err(_) => vec![String::from("SHOW VIEW"); views.len()],
    };
    texts
        .into_iter()
        .map(|text| crate::users::StepResult {
            text,
            status: if error.is_some() { crate::users::StepStatus::Failed } else { crate::users::StepStatus::NotRun },
            database: None,
            node: None,
            error: error.clone(),
            elapsed_ms: 0.0,
        })
        .collect()
}

/// Runs a confirmed plan; on success the password is stored and the connection uses the account.
pub async fn apply(
    state: &AppState,
    pages: &UserPages,
    drafts: &Drafts,
    agent: &super::Agent,
    token: &str,
    optional: &[usize],
) -> DbResult<AccountApplied> {
    let d = drafts
        .0
        .lock()
        .await
        .remove(token)
        .ok_or_else(|| DbError::config(trs!(AGENT_PLAN_EXPIRED_GENERATE_AGAIN)))?;
    let (views, main): (Vec<Change>, Vec<Change>) = d.changes.iter().cloned().partition(is_show_view);
    let ran = async {
        let mut out = if main.is_empty() {
            ApplyOutcome { ok: true, ..Default::default() }
        } else {
            apply_in(state, pages, &d.page, &main).await?
        };
        let mut failed = 0;
        if !out.ok {
            out.steps.extend(view_steps(pages, &d.page, &views, None).await);
            return Ok((out, failed));
        }
        for c in &views {
            let one = std::slice::from_ref(c);
            match apply_in(state, pages, &d.page, one).await {
                Ok(o) => {
                    failed += usize::from(!o.ok);
                    out.elapsed_ms += o.elapsed_ms;
                    out.steps.extend(o.steps);
                }
                Err(e) => {
                    failed += 1;
                    out.steps.extend(view_steps(pages, &d.page, one, Some(e)).await);
                }
            }
        }
        Ok::<_, DbError>((out, failed))
    }
    .await;
    close_in(pages, &d.page).await;
    let (out, failed) = ran?;
    let mut out = AccountApplied { outcome: out, show_view_failed: failed, only_show_view: main.is_empty() && !views.is_empty() };
    if out.outcome.ok {
        // The account is there now (or its rights are). From here a connection that leads
        // elsewhere gets neither the optional statements nor the account, and that is said.
        let r = finish(state, agent, &d, optional, &mut out.outcome).await;
        if let Err(e) = r {
            if !crate::backup::before::is_changed(&e) {
                return Err(e);
            }
            let at = crate::backup::restore::place_of(&d.cfg);
            let text = if d.sync { tr!(AGENT_ACCOUNT_SYNCED_ELSEWHERE, user = d.user, at = at) } else { tr!(AGENT_ACCOUNT_MADE_ELSEWHERE, user = d.user, at = at) };
            return Err(DbError::config(text).with_code("CONNECTION_CHANGED"));
        }
    }
    // The agent's connections reopen with the new grants.
    agent.conns.forget(Some(&d.cfg.id)).await;
    Ok(out)
}

/// After the account's statements: the optional ones the owner ticked (MySQL histograms), then
/// the connection uses the account.
async fn finish(state: &AppState, agent: &super::Agent, d: &Draft, optional: &[usize], out: &mut ApplyOutcome) -> DbResult<()> {
    let picked: Vec<&String> = optional.iter().filter_map(|i| d.optional.get(*i)).collect();
    if !picked.is_empty() {
        let saved = state.saved_like(&d.cfg).await?;
        let conn = state.open_saved(&saved, d.database.as_deref()).await?;
        let rel = conn.relational()?.clone();
        crate::plain_strings::mysql(&*rel, d.cfg.kind).await?;
        for sql in picked {
            let started = std::time::Instant::now();
            let r = rel.execute(sql, 0).await;
            let failed = r.is_err();
            out.steps.push(crate::users::StepResult {
                text: sql.clone(),
                status: if failed {
                    crate::users::StepStatus::Failed
                } else {
                    crate::users::StepStatus::Done
                },
                database: d.database.clone(),
                node: None,
                error: r.err(),
                elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
            });
            if failed {
                out.ok = false;
                break;
            }
        }
        let _ = conn.base().close().await;
    }
    if out.ok && !d.sync {
        // Nobody saves the connection between the last look and the password stored for it.
        let reading = state.store.reading().await;
        state.still(&d.cfg).await?;
        let r = use_account(state, agent, &d.cfg.id, &d.user, &d.password).await;
        drop(reading);
        r?;
    }
    Ok(())
}

pub async fn cancel(pages: &UserPages, drafts: &Drafts, token: &str) {
    if let Some(d) = drafts.0.lock().await.remove(token) {
        close_in(pages, &d.page).await;
    }
}

/// Makes the connection's agent calls log in as `user` (password stored in `<id>#agent`).
pub async fn use_account(
    state: &AppState,
    agent: &super::Agent,
    conn_id: &str,
    user: &str,
    password: &str,
) -> DbResult<()> {
    let secrets = state.secrets.clone();
    let slot = super::access::account_slot(conn_id);
    let pw = password.to_owned();
    crate::i18n::spawn_blocking(move || secrets.set_password(&slot, &pw)).await??;
    let mut a = agent.access.get(conn_id);
    a.account = Some(user.to_owned());
    agent.access.set(conn_id, a)?;
    agent.conns.forget(Some(conn_id)).await;
    Ok(())
}

/// Back to the connection's own account (the stored password is deleted).
pub async fn clear_account(state: &AppState, agent: &super::Agent, conn_id: &str) -> DbResult<()> {
    let secrets = state.secrets.clone();
    let slot = super::access::account_slot(conn_id);
    crate::i18n::spawn_blocking(move || secrets.delete_password(&slot)).await??;
    let mut a = agent.access.get(conn_id);
    a.account = None;
    agent.access.set(conn_id, a)?;
    agent.conns.forget(Some(conn_id)).await;
    Ok(())
}

// ---------------------------------------------------------------------------------------
// Sensitive columns and the account's grants
// ---------------------------------------------------------------------------------------
//
// With sensitive columns, the account is not granted them: the database itself refuses
// every use of them, whatever the query text. PostgreSQL: the account's SELECT on a table
// with sensitive columns is replaced by SELECT on its other columns; MySQL: a database-level
// SELECT cannot leave columns out, so then every table is granted on its own (column by
// column where it has sensitive ones; tables created later need a sync). Views reading a
// sensitive column (or a whole row of its table) run with their owner's rights: they are
// not granted at all.

/// What the account should be able to read of one relation.
#[derive(Debug, Clone, PartialEq)]
pub enum Want {
    All,
    /// Only these columns (never empty).
    Columns(Vec<String>),
    Nothing,
}

/// A table or view in the account's reach.
#[derive(Debug, Clone)]
pub struct Rel {
    /// PostgreSQL schema / MySQL database.
    pub schema: String,
    pub name: String,
    pub view: bool,
    pub want: Want,
}

/// What the account can read now.
#[derive(Debug, Default)]
pub struct Have {
    /// MySQL: SELECT on the whole database.
    pub db_level: bool,
    /// MySQL: SELECT on every database (column grants cannot narrow it).
    pub global: bool,
    /// MySQL: SHOW VIEW on the whole database.
    pub db_show_view: bool,
    /// MySQL: views it has SHOW VIEW on.
    pub show_view: HashSet<(String, String)>,
    /// SELECT on the whole table.
    pub tables: HashSet<(String, String)>,
    /// Columns it may read (PostgreSQL: also through the table's SELECT; MySQL: column grants).
    pub columns: HashMap<(String, String), HashSet<String>>,
    /// PostgreSQL: schemas it has USAGE on.
    pub usage: HashSet<String>,
    /// PostgreSQL: default SELECT on new tables, as (schema, role whose new tables it covers).
    pub defaults: Vec<(String, String)>,
}

fn rows(r: crate::value::QueryResult) -> Vec<Vec<String>> {
    r.rows
        .into_iter()
        .map(|row| {
            row.iter()
                .map(|c| super::sqltools::text(c).unwrap_or_default())
                .collect()
        })
        .collect()
}

async fn query(
    rel: &dyn crate::drivers::RelationalConnection,
    sql: &str,
    params: Vec<crate::edit::Param>,
) -> DbResult<Vec<Vec<String>>> {
    // Every row or an error: what didn't come back would go unchecked.
    Ok(rows(
        super::sqltools::meta_all(rel, sql, params, 1_000_000).await?,
    ))
}

fn json_list<T: Serialize>(v: &T) -> crate::edit::Param {
    crate::edit::Param::Text(serde_json::to_string(v).unwrap_or_else(|_| "[]".into()))
}

/// MySQL rows of [`judge`]'s `list` (schema, name, kind, `''`, definition…) with their
/// columns (JSON) filled in, looked up apart: GROUP_CONCAT cuts a long list at
/// `group_concat_max_len`, and a table taken for one without columns would be granted whole.
async fn with_mysql_columns(rel: &dyn crate::drivers::RelationalConnection, mut list: Vec<Vec<String>>) -> DbResult<Vec<Vec<String>>> {
    let keys: Vec<(String, String)> = list.iter().map(|r| (r[0].clone(), r[1].clone())).collect();
    let cols = super::sqltools::mysql_columns(rel, &keys).await?;
    for r in &mut list {
        let c = super::sqltools::columns_for(&cols, &r[0], &r[1]);
        r[3] = serde_json::to_string(&c).unwrap_or_else(|_| "[]".into());
    }
    Ok(list)
}

/// Which relations of `schemas` (PostgreSQL) carry sensitive data and what the account may
/// read of each. Views are judged by the columns they depend on (`pg_depend`), by their
/// definition (a whole row of a table with sensitive columns) and, with marks, by the
/// SECURITY DEFINER functions they call (those read with their owner's rights); views of such
/// views too.
pub async fn pg_scope(
    rel: &dyn crate::drivers::RelationalConnection,
    db: &str,
    schemas: &[String],
    sens: &SensitiveSet,
) -> DbResult<Vec<Rel>> {
    pg_scope_of(rel, db, schemas, sens, None).await
}

/// [`pg_scope`]; with `tables` (lower case), only those tables and every view.
async fn pg_scope_of(
    rel: &dyn crate::drivers::RelationalConnection,
    db: &str,
    schemas: &[String],
    sens: &SensitiveSet,
    tables: Option<&HashSet<String>>,
) -> DbResult<Vec<Rel>> {
    let only: Vec<&String> = tables.map(|t| t.iter().collect()).unwrap_or_default();
    let list = query(
        rel,
        "SELECT n.nspname, c.relname, c.relkind::text, \
         coalesce((SELECT json_agg(a.attname ORDER BY a.attnum) FROM pg_attribute a \
           WHERE a.attrelid = c.oid AND a.attnum > 0 AND NOT a.attisdropped), '[]')::text, \
         CASE WHEN c.relkind IN ('v', 'm') THEN pg_get_viewdef(c.oid) ELSE '' END \
         FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
         WHERE c.relkind IN ('r', 'p', 'v', 'm', 'f') AND n.nspname IN (SELECT json_array_elements_text($1::json)) \
           AND ($2 = '' OR c.relkind IN ('v', 'm') OR lower(c.relname) IN (SELECT json_array_elements_text($3::json))) \
         ORDER BY 1, 2",
        vec![json_list(&schemas), crate::edit::Param::Text(if tables.is_some() { "y" } else { "" }.into()), json_list(&only)],
    )
    .await?;
    let deps = query(
        rel,
        "SELECT DISTINCT vn.nspname, v.relname, tn.nspname, t.relname, a.attname \
         FROM pg_depend d JOIN pg_rewrite r ON r.oid = d.objid JOIN pg_class v ON v.oid = r.ev_class \
         JOIN pg_namespace vn ON vn.oid = v.relnamespace JOIN pg_class t ON t.oid = d.refobjid \
         JOIN pg_namespace tn ON tn.oid = t.relnamespace \
         JOIN pg_attribute a ON a.attrelid = t.oid AND a.attnum = d.refobjsubid \
         WHERE d.classid = 'pg_rewrite'::regclass AND d.refclassid = 'pg_class'::regclass \
           AND d.refobjsubid > 0 AND v.oid <> t.oid AND v.relkind IN ('v', 'm')",
        vec![],
    )
    .await?;
    let definer: HashSet<(String, String)> = query(
        rel,
        "SELECT DISTINCT vn.nspname, v.relname \
         FROM pg_depend d JOIN pg_rewrite r ON r.oid = d.objid JOIN pg_class v ON v.oid = r.ev_class \
         JOIN pg_namespace vn ON vn.oid = v.relnamespace JOIN pg_proc p ON p.oid = d.refobjid \
         WHERE d.classid = 'pg_rewrite'::regclass AND d.refclassid = 'pg_proc'::regclass AND p.prosecdef \
           AND p.pronamespace NOT IN ('pg_catalog'::regnamespace, 'information_schema'::regnamespace) AND v.relkind IN ('v', 'm')",
        vec![],
    )
    .await?
    .into_iter()
    .map(|r| (r[0].clone(), r[1].clone()))
    .collect();
    Ok(judge(
        DbKind::Postgres,
        db,
        list,
        deps,
        sens,
        &HashSet::new(),
        &definer,
    ))
}

/// MySQL: the tables and views of `db` and what the account may read of each, and (with marks)
/// the views of `db` whose definition this login can't see: they may read anything, so they
/// aren't granted.
pub async fn mysql_scope(
    rel: &dyn crate::drivers::RelationalConnection,
    db: &str,
    sens: &SensitiveSet,
) -> DbResult<(Vec<Rel>, Vec<String>)> {
    let list = query(
        rel,
        "SELECT t.TABLE_SCHEMA, t.TABLE_NAME, IF(t.TABLE_TYPE = 'VIEW', 'v', 'r'), '', \
         COALESCE(v.VIEW_DEFINITION, '') \
         FROM information_schema.TABLES t LEFT JOIN information_schema.VIEWS v \
           ON v.TABLE_SCHEMA = t.TABLE_SCHEMA AND v.TABLE_NAME = t.TABLE_NAME \
         WHERE t.TABLE_SCHEMA = ? ORDER BY 2",
        vec![crate::edit::Param::Text(db.to_owned())],
    )
    .await?;
    let mut list = with_mysql_columns(rel, list).await?;
    let mut unseen = Vec::new();
    if !sens.is_empty() {
        for r in list.iter_mut().filter(|r| r[2] == "v" && r[4].trim().is_empty()) {
            r.push("unseen".into());
            unseen.push(r[1].clone());
        }
    }
    // Stored functions a view may call: with SQL SECURITY DEFINER they read anything, so a
    // view calling one is not granted.
    let routines: HashSet<String> = query(
        rel,
        "SELECT DISTINCT LOWER(ROUTINE_NAME) FROM information_schema.ROUTINES WHERE ROUTINE_TYPE = 'FUNCTION' \
         AND ROUTINE_SCHEMA NOT IN ('sys', 'mysql', 'performance_schema', 'information_schema')",
        vec![],
    )
    .await?
    .into_iter()
    .map(|r| r[0].clone())
    .collect();
    let qualified = |def: &str| -> HashSet<String> {
        super::sqltools::mysql_definition_readings(def)
            .map(|all| all.iter().flat_map(|t| super::sqltools::qualifiers(t)).collect())
            .unwrap_or_default()
    };
    // The views of other databases that the views here read (their definitions name them in
    // full), and the views those read, a few levels: judged with these, so a view here over one
    // elsewhere that reads a marked column is held back too. Only this database's are granted.
    let mut named: HashSet<String> = list.iter().flat_map(|r| qualified(&r[4])).collect();
    let mut seen: HashSet<String> = HashSet::from([db.to_lowercase()]);
    let mut frontier: Vec<String> = named.iter().cloned().collect();
    let mut elsewhere: Vec<Vec<String>> = Vec::new();
    // To the end (each database once); past VIEW_DEPTH levels the sync stops with an error.
    for level in 0.. {
        frontier.retain(|d| seen.insert(d.clone()));
        frontier.sort();
        if frontier.is_empty() || sens.is_empty() {
            break;
        }
        if level >= super::sqltools::VIEW_DEPTH {
            return Err(DbError::query(tr!(AGENT_ACCOUNT_VIEWS_TOO_DEEP, depth = super::sqltools::VIEW_DEPTH)));
        }
        let marks = vec!["?"; frontier.len()].join(", ");
        let found = query(
            rel,
            &format!(
                "SELECT v.TABLE_SCHEMA, v.TABLE_NAME, 'v', '', \
                 COALESCE(v.VIEW_DEFINITION, '') \
                 FROM information_schema.VIEWS v WHERE lower(v.TABLE_SCHEMA) IN ({marks}) ORDER BY 1, 2"
            ),
            frontier.iter().map(|d| crate::edit::Param::Text(d.clone())).collect(),
        )
        .await?;
        let found = with_mysql_columns(rel, found).await?;
        frontier = Vec::new();
        for mut r in found {
            let q = qualified(&r[4]);
            // A definition this login doesn't see: it may read anything (see `judge`).
            if r[4].trim().is_empty() {
                r.push("unseen".into());
            }
            frontier.extend(q.iter().cloned());
            named.extend(q);
            elsewhere.push(r);
        }
    }
    // Marks without a database count in the other databases the views read too.
    let sens = super::sqltools::mysql_elsewhere(rel, sens.clone(), Some(db), &named).await?;
    let here = list.len();
    let mut all = list;
    all.extend(elsewhere);
    // MySQL has no column usage of views (VIEW_COLUMN_USAGE is MariaDB's): views are judged
    // by their stored, fully qualified definition (see `judge`).
    let mut rels = judge(DbKind::Mysql, db, all, vec![], &sens, &routines, &HashSet::new());
    rels.truncate(here);
    Ok((rels, unseen))
}

/// `list`: schema, name, relkind (`r` / `v` …), columns (JSON), view definition, and
/// `unseen` after a view whose definition the login can't see (held back when there are
/// marks). `deps`: view schema, view name, schema, table, column it reads.
/// `definer`: views (schema, name) that call a SECURITY DEFINER function, held back when there
/// are marks.
fn judge(
    kind: DbKind,
    db: &str,
    list: Vec<Vec<String>>,
    deps: Vec<Vec<String>>,
    sens: &SensitiveSet,
    routines: &HashSet<String>,
    definer: &HashSet<(String, String)>,
) -> Vec<Rel> {
    let key = |s: &str, t: &str| (s.to_owned(), t.to_owned());
    let col_sensitive = |s: &str, t: &str, c: &str| match kind {
        DbKind::Postgres => sens.column(Some(db), Some(s), t, c),
        _ => sens.column(Some(db), None, t, c),
    };
    // Relations whose data is sensitive (all of a view's columns count).
    let mut tainted: HashSet<(String, String)> = HashSet::new();
    let mut tainted_names: HashSet<String> = HashSet::new();
    let mut rules = TextRules {
        names: sens.names(Some(db)),
        tables: sens.tables(Some(db)),
        ..Default::default()
    };
    let is_view = |r: &Vec<String>| matches!(r[2].as_str(), "v" | "m");
    let marked = !rules.is_empty();
    // Until nothing changes (each round holds back at least one more view, or it stops): a
    // chain of views of any length is followed to its end.
    for _ in 0..=list.len() {
        let mut changed = false;
        for r in list.iter().filter(|r| is_view(r)) {
            let k = key(&r[0], &r[1]);
            if tainted.contains(&k) {
                continue;
            }
            // A tainted view's columns all count for views built on it (column dependencies
            // say which columns are used, not how).
            let by_column = deps.iter().any(|d| {
                d[0] == r[0]
                    && d[1] == r[1]
                    && (col_sensitive(&d[2], &d[3], &d[4]) || tainted.contains(&key(&d[2], &d[3])))
            });
            let names: Vec<String> = serde_json::from_str(&r[3]).unwrap_or_default();
            // The server's reading of the definition first, then the other quote readings
            // that read (their names count too).
            let (hidden, mentions) = match super::sqltools::definition_readings(kind, &r[4]) {
                Some(all) => {
                    // MySQL: a view can read other databases' tables (its definition names them
                    // in full): their marks count too.
                    let mut here = rules.clone();
                    if kind == DbKind::Mysql {
                        let mut dbs: HashSet<String> = all.iter().flat_map(|t| super::sqltools::qualifiers(t)).collect();
                        dbs.insert(db.to_lowercase());
                        here.names.extend(sens.names_in(Some(&dbs)));
                        here.tables.extend(sens.tables_in(Some(&dbs)));
                    }
                    (
                        super::sensitive::view_hidden(&all[0], &names, &here),
                        // MySQL (no column dependencies): naming a sensitive column anywhere in the
                        // definition (a filter, a join…), or a view held back, holds it back too.
                        kind == DbKind::Mysql
                            && all.iter().any(|t| {
                                t.iter().filter_map(|x| x.name()).any(|n| here.names.contains(&n) || tainted_names.contains(&n))
                                    // A stored function call (`f(…)`, `` `db`.`f`(…) ``).
                                    || t.windows(2).any(|w| w[1].is_punct("(") && w[0].name().is_some_and(|n| routines.contains(&n)))
                            }),
                    )
                }
                None => (vec![!rules.is_empty() || (kind == DbKind::Mysql && !sens.is_empty()); names.len()], false),
            };
            let unseen = r.get(5).is_some_and(|x| x == "unseen") && !sens.is_empty();
            if by_column || mentions || unseen || hidden.iter().any(|h| *h) || (marked && definer.contains(&k)) {
                tainted.insert(k);
                tainted_names.insert(r[1].to_lowercase());
                rules.tables.insert(r[1].to_lowercase());
                // For the text of other views: only the columns that carry the values (the
                // view's `id` must not make every `id` sensitive).
                rules.names.extend(
                    names
                        .iter()
                        .zip(&hidden)
                        .filter(|(_, h)| **h)
                        .map(|(n, _)| n.to_lowercase()),
                );
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    list.into_iter()
        .map(|r| {
            let view = is_view(&r);
            // A column list that doesn't read: nothing is granted (never the whole table).
            let parsed: Option<Vec<String>> = serde_json::from_str(&r[3]).ok();
            let cols = parsed.clone().unwrap_or_default();
            let want = if parsed.is_none() {
                Want::Nothing
            } else if view {
                if tainted.contains(&key(&r[0], &r[1])) {
                    Want::Nothing
                } else {
                    Want::All
                }
            } else {
                let keep: Vec<String> = cols
                    .iter()
                    .filter(|c| !col_sensitive(&r[0], &r[1], c))
                    .cloned()
                    .collect();
                if keep.len() == cols.len() {
                    Want::All
                } else if keep.is_empty() {
                    Want::Nothing
                } else {
                    Want::Columns(keep)
                }
            };
            Rel {
                schema: r[0].clone(),
                name: r[1].clone(),
                view,
                want,
            }
        })
        .collect()
}

/// What a PostgreSQL role has been granted itself in `schemas` (what a sync can change).
/// SELECT through PUBLIC or a role it inherits doesn't count: revoking it from the account
/// would do nothing (that is said apart, see [`check_session`]). Schemas count as they are
/// used, by any way.
pub async fn pg_have(
    rel: &dyn crate::drivers::RelationalConnection,
    role: &str,
    schemas: &[String],
) -> DbResult<Have> {
    let r = query(
        rel,
        "WITH me AS (SELECT oid FROM pg_roles WHERE rolname = $1), \
         t AS (SELECT c.oid, n.oid AS nsp, n.nspname, c.relname, \
           EXISTS (SELECT 1 FROM aclexplode(c.relacl) x WHERE x.grantee = (SELECT oid FROM me) AND x.privilege_type = 'SELECT') AS whole \
           FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
           WHERE c.relkind IN ('r', 'p', 'v', 'm', 'f') AND n.nspname IN (SELECT json_array_elements_text($2::json))) \
         SELECT t.nspname, t.relname, t.whole::text, \
         coalesce((SELECT json_agg(a.attname ORDER BY a.attnum) FROM pg_attribute a \
           WHERE a.attrelid = t.oid AND a.attnum > 0 AND NOT a.attisdropped \
             AND (t.whole OR EXISTS (SELECT 1 FROM aclexplode(a.attacl) x WHERE x.grantee = (SELECT oid FROM me) AND x.privilege_type = 'SELECT'))), '[]')::text, \
         has_schema_privilege($1, t.nsp, 'USAGE')::text \
         FROM t",
        vec![crate::edit::Param::Text(role.to_owned()), json_list(&schemas)],
    )
    .await?;
    let mut h = Have::default();
    for row in r {
        let k = (row[0].clone(), row[1].clone());
        if row[2] == "true" {
            h.tables.insert(k.clone());
        }
        let cols: Vec<String> = serde_json::from_str(&row[3]).unwrap_or_default();
        h.columns.insert(k, cols.into_iter().collect());
        if row[4] == "true" {
            h.usage.insert(row[0].clone());
        }
    }
    let usage = query(
        rel,
        "SELECT n.nspname FROM pg_namespace n WHERE n.nspname IN (SELECT json_array_elements_text($2::json)) \
         AND has_schema_privilege($1, n.oid, 'USAGE')",
        vec![crate::edit::Param::Text(role.to_owned()), json_list(&schemas)],
    )
    .await?;
    h.usage.extend(usage.into_iter().map(|r| r[0].clone()));
    let defaults = query(
        rel,
        "SELECT n.nspname, pg_get_userbyid(d.defaclrole) FROM pg_default_acl d \
         JOIN pg_namespace n ON n.oid = d.defaclnamespace, aclexplode(d.defaclacl) a \
         WHERE d.defaclobjtype = 'r' AND a.privilege_type = 'SELECT' \
           AND a.grantee = (SELECT oid FROM pg_roles WHERE rolname = $1) \
           AND n.nspname IN (SELECT json_array_elements_text($2::json))",
        vec![
            crate::edit::Param::Text(role.to_owned()),
            json_list(&schemas),
        ],
    )
    .await?;
    h.defaults = defaults
        .into_iter()
        .map(|r| (r[0].clone(), r[1].clone()))
        .collect();
    Ok(h)
}

/// The MySQL accounts named `user` the connection's own account can see (`'user'@'host'`).
async fn mysql_accounts(
    rel: &dyn crate::drivers::RelationalConnection,
    user: &str,
) -> DbResult<Vec<PrincipalKey>> {
    let r = query(
        rel,
        "SELECT DISTINCT GRANTEE FROM information_schema.USER_PRIVILEGES WHERE GRANTEE LIKE ?",
        vec![crate::edit::Param::Text(format!("'{user}'@%"))],
    )
    .await?;
    Ok(r.into_iter()
        .filter_map(|row| {
            let g = row[0].clone();
            let (u, h) = g.split_once("'@'")?;
            let u = u.strip_prefix('\'')?;
            let h = h.strip_suffix('\'')?;
            (u == user).then(|| PrincipalKey::at_host(u, h))
        })
        .collect())
}

/// What a MySQL account can read in `db` now.
pub async fn mysql_have(
    rel: &dyn crate::drivers::RelationalConnection,
    key: &PrincipalKey,
    db: &str,
) -> DbResult<Have> {
    let grantee = format!("'{}'@'{}'", key.name, key.host.as_deref().unwrap_or("%"));
    let p = |s: &str| crate::edit::Param::Text(s.to_owned());
    let r = query(
        rel,
        "SELECT 'g', '', '', '' FROM information_schema.USER_PRIVILEGES WHERE GRANTEE = ? AND PRIVILEGE_TYPE = 'SELECT' \
         UNION ALL SELECT 's', TABLE_SCHEMA, '', '' FROM information_schema.SCHEMA_PRIVILEGES \
           WHERE GRANTEE = ? AND PRIVILEGE_TYPE = 'SELECT' \
         UNION ALL SELECT 't', TABLE_SCHEMA, TABLE_NAME, '' FROM information_schema.TABLE_PRIVILEGES \
           WHERE GRANTEE = ? AND PRIVILEGE_TYPE = 'SELECT' AND TABLE_SCHEMA = ? \
         UNION ALL SELECT 'c', TABLE_SCHEMA, TABLE_NAME, COLUMN_NAME FROM information_schema.COLUMN_PRIVILEGES \
           WHERE GRANTEE = ? AND PRIVILEGE_TYPE = 'SELECT' AND TABLE_SCHEMA = ? \
         UNION ALL SELECT 'sv', TABLE_SCHEMA, '', '' FROM information_schema.SCHEMA_PRIVILEGES \
           WHERE GRANTEE = ? AND PRIVILEGE_TYPE = 'SHOW VIEW' \
         UNION ALL SELECT 'tv', TABLE_SCHEMA, TABLE_NAME, '' FROM information_schema.TABLE_PRIVILEGES \
           WHERE GRANTEE = ? AND PRIVILEGE_TYPE = 'SHOW VIEW' AND TABLE_SCHEMA = ?",
        vec![p(&grantee), p(&grantee), p(&grantee), p(db), p(&grantee), p(db), p(&grantee), p(&grantee), p(db)],
    )
    .await?;
    let mut h = Have::default();
    // Database grants are patterns (`my\_db`).
    let this_db = |pattern: &str| pattern.replace("\\_", "_").replace("\\%", "%").eq_ignore_ascii_case(db);
    for row in r {
        match row[0].as_str() {
            "g" => h.global = true,
            "s" => h.db_level |= this_db(&row[1]),
            "sv" => h.db_show_view |= this_db(&row[1]),
            "t" => {
                h.tables.insert((row[1].clone(), row[2].clone()));
            }
            "tv" => {
                h.show_view.insert((row[1].clone(), row[2].clone()));
            }
            _ => {
                h.columns
                    .entry((row[1].clone(), row[2].clone()))
                    .or_default()
                    .insert(row[3].clone());
            }
        }
    }
    Ok(h)
}

// ---- What the account reaches beyond its own grants ------------------------------------
//
// The account's own grants are the plan's (and the sync's to put right). The server can give
// it more without a word to DBCubby: grants to PUBLIC, roles it has on by default or as
// mandatory roles (MySQL / MariaDB), roles it inherits (PostgreSQL), owning a table, grants
// to every account (MySQL's anonymous user). Each reading connection it logs in on is
// checked, and again when the marks change: what it reaches that way must not be a sensitive
// column (marked or derived) or a view that may read one, else nothing is read. Without marks
// nothing is checked: the account may read the whole database anyway.

/// The longest the check may take; past it nothing is read, and the check is said unfinished.
const CHECK_LIMIT: std::time::Duration = std::time::Duration::from_secs(15);

/// At most this many objects are looked for (the message names a few).
const CHECK_FIRST: usize = 9;

/// Something the account reaches beyond its own grants that it must not.
#[derive(Debug, Clone, PartialEq)]
pub enum Reach {
    /// `table.column` (PostgreSQL: `schema.table.column` outside `public`).
    Column(String),
    View(String),
}

/// Where the account's further privileges come from.
#[derive(Debug, Clone, PartialEq)]
pub enum Source {
    MandatoryRole(String),
    DefaultRole(String),
    Role(String),
    /// MariaDB: the grants to PUBLIC, as `SHOW GRANTS FOR PUBLIC` gives them.
    PublicGrants(Vec<String>),
    Public,
    /// PostgreSQL: owning the table (or being a member of its owner).
    Owner(String),
    InheritedRole(String),
    /// None of these: other grants on the server (the account this sign-in became).
    Elsewhere(String),
}

/// What the account reaches beyond its own grants that it must not, and where from.
#[derive(Debug, Default, PartialEq)]
pub struct Beyond {
    pub objects: Vec<Reach>,
    pub sources: Vec<Source>,
    /// MySQL: tables (`db.table`) its own grants give whole although they have marked columns,
    /// as syncs before 2.0.0 left them for a table whose column list was too long for
    /// `group_concat_max_len` (taken for one without columns). A sync narrows them.
    pub wide: Vec<String>,
}

impl Beyond {
    /// Nothing to refuse.
    pub fn is_clear(&self) -> bool {
        self.objects.is_empty() && self.wide.is_empty()
    }

    /// Why nothing is read when [`Beyond::wide`] has tables.
    fn wide_text(&self, user: &str, owner: bool) -> String {
        let sep = say(owner, &crate::i18n::msg::AGENT_MCP_LIST_SEP, &[]);
        say(owner, &crate::i18n::msg::AGENT_MCP_ACCOUNT_WIDE_TABLES, &[("user", &user), ("tables", &self.wide.join(&sep))])
    }
}

/// A message for the agent (always Chinese), or for the owner in the UI language.
fn say(owner: bool, m: &crate::i18n::Msg, args: &[(&str, &dyn std::fmt::Display)]) -> String {
    if owner {
        crate::i18n::for_owner(|| crate::i18n::fill(m, args))
    } else {
        crate::i18n::agent_fill(m, args)
    }
}

impl Beyond {
    /// Why nothing is read, naming the account `user`.
    pub fn text(&self, user: &str, owner: bool) -> String {
        use crate::i18n::msg;
        let sep = say(owner, &msg::AGENT_MCP_LIST_SEP, &[]);
        let mut what: Vec<String> = self
            .objects
            .iter()
            .take(CHECK_FIRST - 1)
            .map(|o| match o {
                Reach::Column(c) => c.clone(),
                Reach::View(v) => say(owner, &msg::AGENT_MCP_ACCOUNT_VIEW, &[("name", v)]),
            })
            .collect();
        if self.objects.len() >= CHECK_FIRST {
            what.push(say(owner, &msg::AGENT_MCP_ACCOUNT_REACHES_MORE_ETC, &[]));
        }
        let sources: Vec<String> = self
            .sources
            .iter()
            .map(|s| match s {
                Source::MandatoryRole(r) => say(owner, &msg::AGENT_MCP_ACCOUNT_FROM_MANDATORY_ROLE, &[("role", r)]),
                Source::DefaultRole(r) => say(owner, &msg::AGENT_MCP_ACCOUNT_FROM_DEFAULT_ROLE, &[("role", r)]),
                Source::Role(r) => say(owner, &msg::AGENT_MCP_ACCOUNT_FROM_ROLE, &[("role", r)]),
                Source::PublicGrants(g) => say(owner, &msg::AGENT_MCP_ACCOUNT_FROM_PUBLIC_GRANTS, &[("grants", &g.join("; "))]),
                Source::Public => say(owner, &msg::AGENT_MCP_ACCOUNT_FROM_PUBLIC, &[]),
                Source::Owner(t) => say(owner, &msg::AGENT_MCP_ACCOUNT_FROM_OWNER, &[("table", t)]),
                Source::InheritedRole(r) => say(owner, &msg::AGENT_MCP_ACCOUNT_FROM_INHERITED_ROLE, &[("role", r)]),
                Source::Elsewhere(a) => say(owner, &msg::AGENT_MCP_ACCOUNT_FROM_ELSEWHERE, &[("account", a)]),
            })
            .collect();
        say(owner, &msg::AGENT_MCP_ACCOUNT_REACHES_MORE, &[("user", &user), ("what", &what.join(&sep)), ("sources", &sources.join(&sep))])
    }
}

/// [`Beyond`] for the account logged in on `rel`, within [`CHECK_LIMIT`]. `Err`: why the
/// check couldn't be done (an error's first line, or the time limit).
pub async fn beyond(
    rel: &dyn crate::drivers::RelationalConnection,
    kind: DbKind,
    db: Option<&str>,
    marks: &[Sensitive],
) -> Result<Beyond, String> {
    if marks.is_empty() || !matches!(kind, DbKind::Postgres | DbKind::Mysql) {
        return Ok(Beyond::default());
    }
    let work = async {
        match kind {
            DbKind::Postgres => pg_beyond(rel, db.unwrap_or("postgres"), marks).await,
            _ => mysql_beyond(rel, marks).await,
        }
    };
    match tokio::time::timeout(CHECK_LIMIT, work).await {
        Ok(Ok(b)) => Ok(b),
        Ok(Err(e)) => Err(e.message.lines().next().unwrap_or_default().to_owned()),
        Err(_) => Err(tras!(AGENT_MCP_ACCOUNT_CHECK_TOOK_TOO_LONG).to_owned()),
    }
}

/// A reading connection the agent's account `user` logged in on: refused when [`beyond`]
/// finds something, or couldn't look.
pub async fn check_session(
    rel: &dyn crate::drivers::RelationalConnection,
    kind: DbKind,
    db: Option<&str>,
    user: &str,
    marks: &[Sensitive],
) -> DbResult<()> {
    match beyond(rel, kind, db, marks).await {
        Ok(b) if b.is_clear() => Ok(()),
        Ok(b) if b.objects.is_empty() => Err(DbError::config(b.wide_text(user, false)).with_hint(tras!(AGENT_MCP_ACCOUNT_WIDE_TABLES_HINT))),
        Ok(b) => Err(DbError::config(b.text(user, false)).with_hint(tras!(AGENT_MCP_ACCOUNT_REACHES_MORE_HINT))),
        Err(why) => Err(DbError::config(tra!(AGENT_MCP_ACCOUNT_CHECK_UNFINISHED, user, why)).with_hint(tras!(AGENT_MCP_ACCOUNT_CHECK_UNFINISHED_HINT))),
    }
}

/// For the owner, on the connection's agent page: what [`check_session`] would refuse, looked at
/// on a connection of the account's own. `None`: nothing to say.
async fn owner_note(state: &AppState, cfg: &ConnectionConfig, user: &str, db: &str, marks: &[Sensitive]) -> Option<String> {
    if marks.is_empty() {
        return None;
    }
    let conn = match super::conns::open_as_account(state, cfg, user, Some(db)).await {
        Ok(c) => c,
        Err(e) => {
            // Its login refused: where to set it up again (the connection's own account is fine).
            let hint = e.hint.as_deref().filter(|_| super::conns::account_login_refused(cfg.kind, &e));
            return Some(unopened_note(user, e.message.lines().next().unwrap_or_default(), hint));
        }
    };
    let found = match conn.relational() {
        Ok(rel) => beyond(rel.as_ref(), cfg.kind, Some(db), marks).await,
        Err(_) => Ok(Beyond::default()),
    };
    let _ = conn.base().close().await;
    found_note(found, user)
}

/// [`owner_note`] when the account's own connection didn't open: why, and with `hint` (its
/// login refused) what to do next.
fn unopened_note(user: &str, why: &str, hint: Option<&str>) -> String {
    let said = tr!(AGENT_ACCOUNT_CHECK_UNFINISHED, user, why);
    match hint {
        Some(hint) => then_say(said, hint),
        None => said,
    }
}

/// [`owner_note`] for what [`beyond`] found.
fn found_note(found: Result<Beyond, String>, user: &str) -> Option<String> {
    match found {
        Ok(b) if b.is_clear() => None,
        Ok(b) if b.objects.is_empty() => Some(then_say(b.wide_text(user, true), trs!(AGENT_ACCOUNT_WIDE_TABLES_HINT))),
        Ok(b) => Some(then_say(b.text(user, true), trs!(AGENT_ACCOUNT_REACHES_MORE_HINT))),
        Err(why) => Some(tr!(AGENT_ACCOUNT_CHECK_UNFINISHED, user, why)),
    }
}

/// `said`, then `next` as a sentence of its own: a full stop after `said` unless it ends one
/// already (the texts before a hint here end without one).
fn then_say(said: String, next: &str) -> String {
    crate::i18n::join_sentences(&crate::i18n::as_sentence(said, trs!(AGENT_MCP_FULL_STOP)), next)
}

/// MySQL / MariaDB, on the account's own connection. `information_schema.COLUMNS` shows every
/// column it has some privilege on, by any way, with them (`PRIVILEGES`); the privilege tables
/// show it only its own grants. The sensitive columns of every database it sees, and its views,
/// that it may SELECT but not by its own grants are too much (a view's definition the account
/// can't see, so any view counts).
async fn mysql_beyond(rel: &dyn crate::drivers::RelationalConnection, marks: &[Sensitive]) -> DbResult<Beyond> {
    let p = |s: &str| crate::edit::Param::Text(s.to_owned());
    let me = query(rel, "SELECT CURRENT_USER()", vec![]).await?.first().and_then(|r| r.first()).cloned().unwrap_or_default();
    let grantee = match me.rsplit_once('@') {
        Some((u, h)) => format!("'{u}'@'{h}'"),
        None => format!("'{me}'"),
    };
    let own = query(
        rel,
        "SELECT 'g', '', '', '' FROM information_schema.USER_PRIVILEGES WHERE GRANTEE = ? AND PRIVILEGE_TYPE = 'SELECT' \
         UNION ALL SELECT 's', TABLE_SCHEMA, '', '' FROM information_schema.SCHEMA_PRIVILEGES WHERE GRANTEE = ? AND PRIVILEGE_TYPE = 'SELECT' \
         UNION ALL SELECT 't', TABLE_SCHEMA, TABLE_NAME, '' FROM information_schema.TABLE_PRIVILEGES WHERE GRANTEE = ? AND PRIVILEGE_TYPE = 'SELECT' \
         UNION ALL SELECT 'c', TABLE_SCHEMA, TABLE_NAME, COLUMN_NAME FROM information_schema.COLUMN_PRIVILEGES WHERE GRANTEE = ? AND PRIVILEGE_TYPE = 'SELECT'",
        vec![p(&grantee), p(&grantee), p(&grantee), p(&grantee)],
    )
    .await?;
    if own.iter().any(|r| r[0] == "g") {
        // SELECT on everything, its own: the sync says so.
        return Ok(Beyond::default());
    }
    let lower = |s: &str| s.to_lowercase();
    let selects = |privileges: &str| privileges.split(',').any(|x| x.trim().eq_ignore_ascii_case("select"));
    // The databases it sees, by any way (the system ones aside).
    let dbs: Vec<String> = query(rel, "SHOW DATABASES", vec![])
        .await?
        .into_iter()
        .filter_map(|r| r.into_iter().next())
        .filter(|d| !matches!(lower(d).as_str(), "mysql" | "sys" | "performance_schema" | "information_schema"))
        .collect();
    // A grant's names count in another case too (with lower_case_table_names 2 they may be kept
    // in another case than the table's), unless two databases, or two tables or views of one,
    // have names that differ only in case: then a grant stands only for the one it names.
    let same = |exact: bool, a: &str, b: &str| if exact { a == b } else { lower(a) == lower(b) };
    let twin_db = |d: &str| dbs.iter().filter(|x| lower(x) == lower(d)).count() > 1;
    let own_schemas: Vec<&str> = own.iter().filter(|r| r[0] == "s").map(|r| r[1].as_str()).collect();
    let own_tables: Vec<(&str, &str)> = own.iter().filter(|r| r[0] == "t").map(|r| (r[1].as_str(), r[2].as_str())).collect();
    let own_columns: Vec<(&str, &str, &str)> = own.iter().filter(|r| r[0] == "c").map(|r| (r[1].as_str(), r[2].as_str(), r[3].as_str())).collect();
    let own_table = |d: &str, t: &str, exact: bool| {
        let exact_d = twin_db(d);
        own_schemas.iter().any(|pat| mysql_db_pattern(pat, d, exact_d)) || own_tables.iter().any(|(od, ot)| same(exact_d, od, d) && same(exact, ot, t))
    };
    let own_column = |d: &str, t: &str, c: &str, exact: bool| {
        let exact_d = twin_db(d);
        own_columns.iter().any(|(od, ot, oc)| same(exact_d, od, d) && same(exact, ot, t) && lower(oc) == lower(c))
    };
    let base = SensitiveSet::new(marks);
    let mut out = Beyond::default();
    // Syncs before 2.0.0 read a table's columns with GROUP_CONCAT: past this a table looked
    // like one without columns and was granted whole.
    let cut_at: usize = query(rel, "SELECT @@group_concat_max_len", vec![])
        .await?
        .first()
        .and_then(|r| r.first())
        .and_then(|v| v.parse().ok())
        .unwrap_or(1024);
    'dbs: for d in &dbs {
        // The tables and views it sees here, by their names in the database (grouped by the
        // bytes: DISTINCT would keep one of two whose names differ only in case, MariaDB's
        // information_schema compares without case).
        let names: Vec<String> = query(
            rel,
            "SELECT MIN(TABLE_NAME) FROM information_schema.COLUMNS WHERE TABLE_SCHEMA = ? GROUP BY CAST(TABLE_NAME AS BINARY)",
            vec![p(d)],
        )
            .await?
            .into_iter()
            .filter_map(|r| r.into_iter().next())
            .collect();
        let twin = |t: &str| names.iter().filter(|x| lower(x) == lower(t)).count() > 1;
        // A lookup of one by name: only that one where another's name differs only in case.
        let of = |t: &str, exact: bool| {
            let mut params = vec![p(d), p(t)];
            if exact {
                params.push(p(t));
            }
            (if exact { " AND CAST(TABLE_NAME AS BINARY) = CAST(? AS BINARY)" } else { "" }, params)
        };
        if !base.tables(Some(d)).is_empty() {
            let items = super::derive::sql(DbKind::Mysql, rel, d, marks).await?.expand(marks);
            let sens = SensitiveSet::new(&items);
            let marked: HashSet<String> = items.iter().filter(|i| i.database.as_deref().is_none_or(|x| x.eq_ignore_ascii_case(d))).map(|i| lower(&i.table)).collect();
            // Each it sees by a marked name, in any case (two whose names differ only in case: both).
            for t in names.iter().filter(|n| marked.contains(&lower(n))) {
                let exact = twin(t);
                let (only, params) = of(t, exact);
                if own_table(d, t, exact) {
                    let cols: Vec<String> = query(
                        rel,
                        &format!("SELECT COLUMN_NAME FROM information_schema.COLUMNS WHERE TABLE_SCHEMA = ? AND TABLE_NAME = ?{only} ORDER BY ORDINAL_POSITION"),
                        params,
                    )
                    .await?
                    .into_iter()
                    .filter_map(|r| r.into_iter().next())
                    .collect();
                    // `"a","b",…` as GROUP_CONCAT(JSON_QUOTE(…)) wrote it.
                    let listed: usize = cols.iter().map(|c| serde_json::to_string(c).map_or(0, |q| q.len())).sum::<usize>() + cols.len().saturating_sub(1);
                    if listed > cut_at && cols.iter().any(|c| sens.column(Some(d), None, t, c)) {
                        out.wide.push(format!("{d}.{t}"));
                    }
                    continue;
                }
                let cols = query(
                    rel,
                    &format!("SELECT COLUMN_NAME, PRIVILEGES FROM information_schema.COLUMNS WHERE TABLE_SCHEMA = ? AND TABLE_NAME = ?{only}"),
                    params,
                )
                .await?;
                for c in cols {
                    if selects(&c[1]) && sens.column(Some(d), None, t, &c[0]) && !own_column(d, t, &c[0], exact) {
                        out.objects.push(Reach::Column(format!("{t}.{}", c[0])));
                        if out.objects.len() >= CHECK_FIRST {
                            break 'dbs;
                        }
                    }
                }
            }
        }
        let views = query(rel, "SELECT TABLE_NAME FROM information_schema.VIEWS WHERE TABLE_SCHEMA = ?", vec![p(d)]).await?;
        for v in views.into_iter().filter_map(|r| r.into_iter().next()) {
            let exact = twin(&v);
            if own_table(d, &v, exact) {
                continue;
            }
            let (only, params) = of(&v, exact);
            let readable = query(
                rel,
                &format!("SELECT 1 FROM information_schema.COLUMNS WHERE TABLE_SCHEMA = ? AND TABLE_NAME = ?{only} AND FIND_IN_SET('select', PRIVILEGES) > 0 LIMIT 1"),
                params,
            )
            .await?;
            if !readable.is_empty() {
                out.objects.push(Reach::View(v));
                if out.objects.len() >= CHECK_FIRST {
                    break 'dbs;
                }
            }
        }
    }
    if out.objects.is_empty() {
        // (Only the tables granted whole by its own grants, if any: no other source to look for.)
        return Ok(out);
    }
    // Where from: the roles on in this session, grants to PUBLIC (MariaDB 10.11 and later).
    let mariadb = query(rel, "SELECT VERSION()", vec![]).await?.first().and_then(|r| r.first()).is_some_and(|v| lower(v).contains("mariadb"));
    let roles = if mariadb {
        query(
            rel,
            "SELECT e.ROLE_NAME, COALESCE(MAX(a.IS_DEFAULT), 'NO'), 'NO' FROM information_schema.ENABLED_ROLES e \
             LEFT JOIN information_schema.APPLICABLE_ROLES a ON a.ROLE_NAME = e.ROLE_NAME WHERE e.ROLE_NAME IS NOT NULL GROUP BY e.ROLE_NAME",
            vec![],
        )
        .await
    } else {
        query(rel, "SELECT ROLE_NAME, IS_DEFAULT, IS_MANDATORY FROM information_schema.ENABLED_ROLES ORDER BY ROLE_NAME", vec![]).await
    };
    // An error: MySQL 5.7, which has no roles.
    for r in roles.unwrap_or_default() {
        out.sources.push(match (r[1].as_str(), r[2].as_str()) {
            (_, "YES") => Source::MandatoryRole(r[0].clone()),
            ("YES", _) => Source::DefaultRole(r[0].clone()),
            _ => Source::Role(r[0].clone()),
        });
    }
    if mariadb {
        // An error: no grants to PUBLIC, or a version without them.
        let grants: Vec<String> = query(rel, "SHOW GRANTS FOR PUBLIC", vec![]).await.unwrap_or_default().into_iter().filter_map(|r| r.into_iter().next()).collect();
        if !grants.is_empty() {
            out.sources.push(Source::PublicGrants(grants));
        }
    }
    if out.sources.is_empty() {
        out.sources.push(Source::Elsewhere(me));
    }
    Ok(out)
}

/// A MySQL database grant's name pattern (`my\_db`, `app%`) matching database `db`; `exact`: in
/// the same case only.
fn mysql_db_pattern(pattern: &str, db: &str, exact: bool) -> bool {
    fn at(p: &[char], d: &[char], exact: bool) -> bool {
        match p.split_first() {
            None => d.is_empty(),
            Some(('%', rest)) => (0..=d.len()).any(|i| at(rest, &d[i..], exact)),
            Some(('_', rest)) => !d.is_empty() && at(rest, &d[1..], exact),
            Some(('\\', rest)) if !rest.is_empty() => d.first() == Some(&rest[0]) && at(&rest[1..], &d[1..], exact),
            Some((c, rest)) => d.first().is_some_and(|x| if exact { x == c } else { x.eq_ignore_ascii_case(c) }) && at(rest, &d[1..], exact),
        }
    }
    let (p, d): (Vec<char>, Vec<char>) = (pattern.chars().collect(), db.chars().collect());
    at(&p, &d, exact)
}

/// PostgreSQL, on the account's own connection (one database). First what it may read
/// (`has_column_privilege` counts PUBLIC and the roles it inherits, `has_schema_privilege`
/// whether it gets to the schema at all) of the sensitive tables and the views, beyond its own
/// grants; then which of those are too much: a sensitive column, or a view judged as for the
/// plan ([`pg_scope`]: only when there is such a view, it reads every view's definition).
async fn pg_beyond(rel: &dyn crate::drivers::RelationalConnection, db: &str, marks: &[Sensitive]) -> DbResult<Beyond> {
    let mut schemas = rel.list_schemas(db).await?;
    schemas.retain(|s| !s.starts_with("pg_") && s != "information_schema");
    let sens = expanded(DbKind::Postgres, rel, db, marks).await?;
    let names: HashSet<String> = sens.tables(Some(db));
    let only: Vec<&String> = names.iter().collect();
    // Schema, name, view?, readable columns beyond its own grants (JSON).
    let rows = query(
        rel,
        "WITH me AS (SELECT oid FROM pg_roles WHERE rolname = current_user) \
         SELECT n.nspname, c.relname, (c.relkind IN ('v', 'm'))::text, \
           coalesce((SELECT json_agg(a.attname ORDER BY a.attnum) FROM pg_attribute a WHERE a.attrelid = c.oid AND a.attnum > 0 \
             AND NOT a.attisdropped AND has_column_privilege(c.oid, a.attnum, 'SELECT') \
             AND NOT EXISTS (SELECT 1 FROM aclexplode(a.attacl) x WHERE x.grantee = (SELECT oid FROM me) AND x.privilege_type = 'SELECT')), '[]')::text \
         FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
         WHERE n.nspname IN (SELECT json_array_elements_text($1::json)) AND has_schema_privilege(n.oid, 'USAGE') \
           AND (c.relkind IN ('v', 'm') OR (c.relkind IN ('r', 'p', 'f') AND lower(c.relname) IN (SELECT json_array_elements_text($2::json)))) \
           AND NOT EXISTS (SELECT 1 FROM aclexplode(c.relacl) x WHERE x.grantee = (SELECT oid FROM me) AND x.privilege_type = 'SELECT') \
         ORDER BY 1, 2",
        vec![json_list(&schemas), json_list(&only)],
    )
    .await?;
    let rows: Vec<(String, String, bool, Vec<String>)> = rows
        .into_iter()
        .map(|r| (r[0].clone(), r[1].clone(), r[2] == "true", serde_json::from_str::<Vec<String>>(&r[3]).unwrap_or_default()))
        .filter(|r| !r.3.is_empty())
        .collect();
    let held: HashSet<(String, String)> = if rows.iter().any(|r| r.2) {
        pg_scope_of(rel, db, &schemas, &sens, Some(&names))
            .await?
            .into_iter()
            .filter(|r| r.view && r.want != Want::All)
            .map(|r| (r.schema, r.name))
            .collect()
    } else {
        HashSet::new()
    };
    let mut out = Beyond::default();
    let mut reached: Vec<serde_json::Value> = Vec::new();
    for (schema, name, view, readable) in rows {
        let cols: Vec<String> = if view {
            if held.contains(&(schema.clone(), name.clone())) { readable } else { vec![] }
        } else {
            readable.into_iter().filter(|c| sens.column(Some(db), Some(&schema), &name, c)).collect()
        };
        if cols.is_empty() {
            continue;
        }
        let shown = if schema == "public" { name.clone() } else { format!("{schema}.{name}") };
        if view {
            out.objects.push(Reach::View(shown));
        } else {
            out.objects.extend(cols.iter().map(|c| Reach::Column(format!("{shown}.{c}"))));
        }
        reached.extend(cols.iter().map(|c| serde_json::json!({"s": schema, "t": name, "c": c})));
        if out.objects.len() >= CHECK_FIRST {
            break;
        }
    }
    if reached.is_empty() {
        return Ok(out);
    }
    // Where from.
    reached.truncate(20);
    let why = query(
        rel,
        "WITH v AS (SELECT c.oid AS rel, c.relname, c.relowner, a.attnum FROM json_to_recordset($1::json) w(s text, t text, c text) \
           JOIN pg_namespace n ON n.nspname = w.s JOIN pg_class c ON c.relnamespace = n.oid AND c.relname = w.t \
           JOIN pg_attribute a ON a.attrelid = c.oid AND a.attname = w.c) \
         SELECT 'public', '' FROM v WHERE has_column_privilege('public', v.rel, v.attnum, 'SELECT') \
         UNION SELECT 'owner', v.relname FROM v WHERE pg_has_role(current_user, v.relowner, 'USAGE') \
         UNION SELECT 'role', r.rolname FROM pg_roles r, v WHERE r.rolname <> current_user AND pg_has_role(current_user, r.oid, 'USAGE') \
           AND NOT pg_has_role(r.oid, v.relowner, 'USAGE') AND has_column_privilege(r.oid, v.rel, v.attnum, 'SELECT') \
         ORDER BY 1, 2",
        vec![crate::edit::Param::Text(serde_json::Value::Array(reached).to_string())],
    )
    .await?;
    for w in why {
        out.sources.push(match w[0].as_str() {
            "public" => Source::Public,
            "owner" => Source::Owner(w[1].clone()),
            _ => Source::InheritedRole(w[1].clone()),
        });
    }
    if out.sources.is_empty() {
        let me = query(rel, "SELECT current_user", vec![]).await?.first().and_then(|r| r.first()).cloned().unwrap_or_default();
        out.sources.push(Source::Elsewhere(me));
    }
    Ok(out)
}

fn table_ref(kind: DbKind, db: &str, r: &Rel, columns: bool) -> ObjectRef {
    let obj = if columns {
        ObjKind::Column
    } else if r.view {
        ObjKind::View
    } else {
        ObjKind::Table
    };
    ObjectRef {
        kind: Some(obj),
        database: Some(if kind == DbKind::Postgres {
            db.to_owned()
        } else {
            r.schema.clone()
        }),
        schema: (kind == DbKind::Postgres).then(|| r.schema.clone()),
        name: Some(r.name.clone()),
        detail: None,
    }
}

/// The note for a plan that grants SHOW VIEW (MySQL / MariaDB).
fn show_view_note(changes: &[Change]) -> Option<String> {
    changes
        .iter()
        .any(|c| matches!(c, Change::Grant { privileges, .. } if privileges.iter().any(|p| p == "SHOW VIEW")))
        .then(|| trs!(AGENT_ACCOUNT_SHOW_VIEW_NOTE).to_owned())
}

/// The changes that bring `have` to what `rels` want (revokes first: a failure part-way
/// leaves the account reading less, never more). MySQL / MariaDB: SHOW VIEW comes after all
/// of SELECT, and only with `show_view` (the owner's login may grant it).
pub fn diff(
    kind: DbKind,
    key: &PrincipalKey,
    db: &str,
    rels: &[Rel],
    have: &Have,
    schemas: &[String],
    show_view: bool,
) -> Vec<Change> {
    let mut revokes = Vec::new();
    let mut grants = Vec::new();
    // MySQL / MariaDB: SHOW VIEW, last (see `apply`).
    let mut views = Vec::new();
    let revoke = |r: &Rel, cols: Vec<String>| Change::Revoke {
        key: key.clone(),
        object: table_ref(kind, db, r, !cols.is_empty()),
        privileges: vec!["SELECT".into()],
        columns: cols,
        grant_option_only: false,
    };
    let grant = |r: &Rel, cols: Vec<String>| Change::Grant {
        key: key.clone(),
        object: table_ref(kind, db, r, !cols.is_empty()),
        privileges: vec!["SELECT".into()],
        columns: cols,
        grant_option: false,
    };
    let sensitive = rels.iter().any(|r| r.want != Want::All);
    if kind == DbKind::Mysql {
        let whole_db = ObjectRef {
            kind: Some(ObjKind::Database),
            database: Some(db.to_owned()),
            name: Some(db.to_owned()),
            ..Default::default()
        };
        let on_db = |p: &str| Change::Grant {
            key: key.clone(),
            object: whole_db.clone(),
            privileges: vec![p.into()],
            columns: vec![],
            grant_option: false,
        };
        let off_db = |p: &str| Change::Revoke {
            key: key.clone(),
            object: whole_db.clone(),
            privileges: vec![p.into()],
            columns: vec![],
            grant_option_only: false,
        };
        // SHOW VIEW goes with SELECT, on the database or on each view granted whole: DBCubby
        // then judges a view by its definition (without it, by what the server says of each
        // column). It lets the account see how views are written, nothing more.
        if !sensitive {
            if !have.db_level {
                grants.push(on_db("SELECT"));
            }
            if show_view && !have.db_show_view {
                grants.push(on_db("SHOW VIEW"));
            }
            return grants;
        }
        if have.db_level {
            revokes.push(off_db("SELECT"));
        }
        if show_view && have.db_show_view {
            views.push(off_db("SHOW VIEW"));
        }
        let mut view_grants = Vec::new();
        for r in rels.iter().filter(|r| r.view && show_view) {
            let has = have.show_view.contains(&(r.schema.clone(), r.name.clone()));
            let change = |grant: bool| {
                let object = table_ref(kind, db, r, false);
                let privileges = vec!["SHOW VIEW".into()];
                if grant {
                    Change::Grant { key: key.clone(), object, privileges, columns: vec![], grant_option: false }
                } else {
                    Change::Revoke { key: key.clone(), object, privileges, columns: vec![], grant_option_only: false }
                }
            };
            match (r.want == Want::All, has) {
                (true, false) => view_grants.push(change(true)),
                (false, true) => views.push(change(false)),
                _ => {}
            }
        }
        views.extend(view_grants);
    } else {
        let narrowed = sensitive_schemas(rels);
        for (schema, creator) in have.defaults.iter().filter(|(s, _)| narrowed.contains(s)) {
            revokes.push(Change::DefaultPrivileges {
                key: key.clone(),
                grant: false,
                database: Some(db.to_owned()),
                creator: creator.clone(),
                schema: Some(schema.clone()),
                object_type: "tables".into(),
                privileges: vec!["SELECT".into()],
                grant_option: false,
            });
        }
        for s in schemas.iter().filter(|s| !have.usage.contains(*s)) {
            grants.push(Change::Grant {
                key: key.clone(),
                object: ObjectRef {
                    kind: Some(ObjKind::Schema),
                    database: Some(db.to_owned()),
                    name: Some(s.clone()),
                    schema: Some(s.clone()),
                    ..Default::default()
                },
                privileges: vec!["USAGE".into()],
                columns: vec![],
                grant_option: false,
            });
        }
    }
    let none = HashSet::new();
    for r in rels {
        let k = (r.schema.clone(), r.name.clone());
        let table = have.tables.contains(&k);
        let readable = have.columns.get(&k).unwrap_or(&none);
        match (&r.want, kind) {
            (Want::All, _) => {
                if !table {
                    grants.push(grant(r, vec![]));
                }
            }
            (Want::Columns(cols), DbKind::Postgres) => {
                // A table-wide SELECT, or a column it must not read: start from nothing (a
                // table REVOKE takes the column grants with it).
                if table || readable.iter().any(|c| !cols.contains(c)) {
                    revokes.push(revoke(r, vec![]));
                    grants.push(grant(r, cols.clone()));
                } else {
                    let missing: Vec<String> = cols
                        .iter()
                        .filter(|c| !readable.contains(*c))
                        .cloned()
                        .collect();
                    if !missing.is_empty() {
                        grants.push(grant(r, missing));
                    }
                }
            }
            // MySQL / MariaDB: a table REVOKE takes the column grants with it too, so the
            // columns are granted again after it.
            (Want::Columns(cols), _) if table => {
                revokes.push(revoke(r, vec![]));
                grants.push(grant(r, cols.clone()));
            }
            (Want::Columns(cols), _) => {
                let extra: Vec<String> = readable
                    .iter()
                    .filter(|c| !cols.contains(*c))
                    .cloned()
                    .collect();
                if !extra.is_empty() {
                    let mut extra = extra;
                    extra.sort();
                    revokes.push(revoke(r, extra));
                }
                let missing: Vec<String> = cols
                    .iter()
                    .filter(|c| !readable.contains(*c))
                    .cloned()
                    .collect();
                if !missing.is_empty() {
                    grants.push(grant(r, missing));
                }
            }
            (Want::Nothing, DbKind::Postgres) => {
                if table || !readable.is_empty() {
                    revokes.push(revoke(r, vec![]));
                }
            }
            (Want::Nothing, _) => {
                if table {
                    revokes.push(revoke(r, vec![]));
                } else if !readable.is_empty() {
                    let mut cols: Vec<String> = readable.iter().cloned().collect();
                    cols.sort();
                    revokes.push(revoke(r, cols));
                }
            }
        }
    }
    revokes.extend(grants);
    revokes.extend(views);
    revokes
}

/// MySQL / MariaDB notes for a plan or a sync: the views not granted because the owner's login
/// can't see their definition, and SHOW VIEW left out because that login can't grant it
/// (`with_show_view`: the changes as they would be with SHOW VIEW; said only when it was
/// wanted).
fn mysql_view_notes(unseen: &[String], show_view: bool, with_show_view: impl FnOnce() -> Vec<Change>) -> Vec<String> {
    let mut notes = Vec::new();
    if !unseen.is_empty() {
        notes.push(tr!(AGENT_ACCOUNT_VIEWS_UNSEEN_NOT_GRANTED, views = unseen.join(trs!(AGENT_LIST_SEP))));
    }
    if !show_view && with_show_view().iter().any(is_show_view) {
        notes.push(trs!(AGENT_ACCOUNT_SHOW_VIEW_CANT_GRANT).to_owned());
    }
    notes
}

/// MySQL / MariaDB: whether the connection's own login (the owner's) may grant SHOW VIEW in
/// `db`: SHOW VIEW and GRANT OPTION there, from its grants at any level (`*.*`, the database or
/// a pattern matching it), the roles on in this session included (a cloud server's admin
/// account often has its privileges through a role). `None`: can't tell; SHOW VIEW is then
/// planned all the same (it runs last, and a failure changes nothing else).
pub async fn mysql_can_grant_show_view(rel: &dyn crate::drivers::RelationalConnection, db: &str) -> Option<bool> {
    let firsts = |r: Vec<Vec<String>>| -> Vec<String> { r.into_iter().filter_map(|r| r.into_iter().next()).collect() };
    let version = query(rel, "SELECT VERSION()", vec![]).await.ok()?.first()?.first()?.to_lowercase();
    // MySQL 8 and MariaDB give the privileges of the roles on in this session with the login's
    // own (MariaDB: as grants to the role).
    let mut lines = firsts(query(rel, "SHOW GRANTS", vec![]).await.ok()?);
    if version.contains("mariadb") {
        // Grants to every account (10.11 and later); an error: none, or no such grants.
        lines.extend(firsts(query(rel, "SHOW GRANTS FOR PUBLIC", vec![]).await.unwrap_or_default()));
    }
    let can = show_view_grantable(&lines, db);
    if can == Some(false) && !version.contains("mariadb") {
        // MySQL 8: the roles on in this session, written out (an error: 5.7, no roles).
        let roles = query(rel, "SELECT CURRENT_ROLE()", vec![]).await.ok().and_then(|r| r.into_iter().next()?.into_iter().next());
        if let Some(roles) = roles.filter(|r| !r.is_empty() && r != "NONE") {
            let more = firsts(query(rel, &format!("SHOW GRANTS FOR CURRENT_USER() USING {roles}"), vec![]).await.ok()?);
            return show_view_grantable(&[lines, more].concat(), db);
        }
    }
    can
}

/// [`mysql_can_grant_show_view`] from the lines of `SHOW GRANTS`.
fn show_view_grantable(lines: &[String], db: &str) -> Option<bool> {
    // Where `pat` (upper case, spaces around) is in `s` outside quotes and backticks. ASCII
    // upper case keeps every byte where it was: a name with ı (two bytes, I one) doesn't move
    // what follows it.
    let find = |s: &str, pat: &str, from: usize| -> Option<usize> {
        let up = s.to_ascii_uppercase();
        let (mut q, mut i) = (None::<char>, 0);
        for (at, c) in s.char_indices() {
            if at < i {
                continue;
            }
            match q {
                Some(open) if c == open => q = None,
                Some(_) => {}
                None if c == '`' || c == '\'' || c == '"' => q = Some(c),
                None if at >= from && up.get(at..).is_some_and(|r| r.starts_with(pat)) => return Some(at),
                None => {}
            }
            i = at;
        }
        None
    };
    let unquote = |n: &str| -> String {
        let n = n.trim();
        match n.strip_prefix('`').and_then(|x| x.strip_suffix('`')) {
            Some(inner) => inner.replace("``", "`"),
            None => n.trim_matches(|c| c == '\'' || c == '"').to_owned(),
        }
    };
    let (mut show, mut option, mut unsure) = (false, false, false);
    for line in lines {
        let up = line.trim_start().to_ascii_uppercase();
        if up.starts_with("REVOKE ") {
            // Partial revokes: what is left can't be worked out here.
            return None;
        }
        // Not a grant of privileges (a role, SET DEFAULT ROLE …).
        let Some(rest) = line.trim_start().get(6..).filter(|_| up.starts_with("GRANT ")) else { continue };
        let (Some(on), Some(to)) = (find(rest, " ON ", 0), find(rest, " TO ", 0)) else { continue };
        if to < on {
            continue;
        }
        let object = rest[on + 4..to].trim();
        let upper_object = object.to_ascii_uppercase();
        if ["FUNCTION ", "PROCEDURE ", "PACKAGE "].iter().any(|w| upper_object.starts_with(w)) || up.starts_with("GRANT PROXY ") {
            continue;
        }
        let mut privileges = Vec::new();
        let (mut depth, mut start) = (0, 0);
        let list = &rest[..on];
        for (at, c) in list.char_indices() {
            match c {
                '(' => depth += 1,
                ')' => depth -= 1,
                ',' if depth == 0 => {
                    privileges.push(list[start..at].trim().to_ascii_uppercase());
                    start = at + 1;
                }
                _ => {}
            }
        }
        privileges.push(list[start..].trim().to_ascii_uppercase());
        let all = privileges.iter().any(|p| p == "ALL" || p == "ALL PRIVILEGES");
        let has_show = all || privileges.iter().any(|p| p == "SHOW VIEW");
        // MySQL 8 writes dynamic privileges (`BACKUP_ADMIN`…: an underscore, no space) on a line
        // of their own, and a WITH GRANT OPTION there is for them only. MariaDB has none
        // (`READ_ONLY ADMIN` has a space); `USAGE` alone is how a GRANT OPTION by itself shows.
        let fixed = |p: &String| {
            let name = p.split('(').next().unwrap_or_default().trim();
            !(name.contains('_') && !name.contains(' '))
        };
        let has_option = privileges.iter().any(|p| p == "GRANT OPTION")
            || privileges.iter().any(fixed) && find(rest, " WITH GRANT OPTION", to).is_some();
        let applies = if object == "*.*" {
            true
        } else if let Some(d) = object.strip_suffix(".*") {
            mysql_db_pattern(&unquote(d), db, false)
        } else {
            // One table or view (with marks, SHOW VIEW is granted on each view): these may be
            // enough for some views.
            unsure |= has_show || has_option;
            false
        };
        if applies {
            show |= has_show;
            option |= has_option;
        }
    }
    if show && option {
        Some(true)
    } else if unsure {
        None
    } else {
        Some(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The owner's note on the agent page reads as sentences: what was found or why the check
    /// didn't finish, a full stop, then what to do.
    #[test]
    fn owner_notes_put_a_full_stop_before_what_to_do() {
        use crate::i18n::{with_lang, Lang};
        let refused = "password authentication failed";
        let zh = with_lang(Lang::Zh, || unopened_note("agent_ro", refused, Some(trs!(AGENT_ACCOUNT_LOGIN_REFUSED_HINT))));
        assert!(zh.contains("下次读的时候会再核对。这是 agent 专用账号的登录"), "{zh}");
        let en = with_lang(Lang::En, || unopened_note("agent_ro", refused, Some(trs!(AGENT_ACCOUNT_LOGIN_REFUSED_HINT))));
        assert!(en.contains("it’s checked again the next time they read. This is the agent account’s login"), "{en}");
        // Without a hint, the one sentence as before.
        let alone = with_lang(Lang::Zh, || unopened_note("agent_ro", refused, None));
        assert!(alone.ends_with("下次读的时候会再核对"), "{alone}");

        // Owner texts are made in the UI language (Chinese in tests).
        let wide = Beyond { wide: vec!["shop.customers".into()], ..Beyond::default() };
        let said = with_lang(Lang::Zh, || found_note(Ok(wide), "agent_ro")).unwrap();
        assert!(said.contains("在同步以前，AI 工具先不读这个连接。需要同步：在这一页同步一次"), "{said}");
        let reaches = Beyond { objects: vec![Reach::Column("customers.email".into())], sources: vec![Source::Public], wide: vec![] };
        let said = with_lang(Lang::Zh, || found_note(Ok(reaches), "agent_ro")).unwrap();
        assert!(said.contains("这些权限来自：给 PUBLIC（所有账号）的授权。请在服务器上收回这些权限"), "{said}");
        assert_eq!(with_lang(Lang::Zh, || found_note(Ok(Beyond::default()), "agent_ro")), None);
        // The same joining in English.
        let said = with_lang(Lang::En, || {
            let found = crate::i18n::fill(&crate::i18n::msg::AGENT_MCP_ACCOUNT_REACHES_MORE, &[("user", &"agent_ro"), ("what", &"customers.email"), ("sources", &"role analyst")]);
            then_say(found, trs!(AGENT_ACCOUNT_REACHES_MORE_HINT))
        });
        assert!(said.ends_with("They come from: role analyst. Take these privileges back on the server (or keep those roles from taking effect for the agent account), or use another account."), "{said}");
        let said = with_lang(Lang::En, || then_say("It ends one already.".into(), "Next."));
        assert_eq!(said, "It ends one already. Next.");
    }

    #[test]
    fn db_pattern_in_the_same_case_when_asked() {
        assert!(mysql_db_pattern("Shop", "shop", false));
        assert!(!mysql_db_pattern("Shop", "shop", true));
        assert!(mysql_db_pattern("Shop", "Shop", true));
        assert!(mysql_db_pattern("app%", "app_one", true));
        assert!(!mysql_db_pattern("APP%", "app_one", true));
        assert!(mysql_db_pattern("my\\_db", "my_db", true));
        assert!(!mysql_db_pattern("my\\_db", "myxdb", false));
    }

    #[test]
    fn narrowed_names_qualify_across_schemas() {
        let rel = |schema: &str, name: &str, want: Want| Rel {
            schema: schema.into(),
            name: name.into(),
            view: false,
            want,
        };
        let one = [
            rel("a", "customers", Want::Columns(vec!["id".into()])),
            rel("a", "v", Want::Nothing),
            rel("a", "o", Want::All),
        ];
        assert_eq!(
            narrowed_names(&one),
            ["customers（只授权非敏感列）", "v（不授权）"]
        );
        let two = [
            rel("a", "customers", Want::Columns(vec!["id".into()])),
            rel("public", "customers", Want::Nothing),
        ];
        assert_eq!(
            narrowed_names(&two),
            [
                "a.customers（只授权非敏感列）",
                "public.customers（不授权）"
            ]
        );
        assert!(narrowed_names(&[]).is_empty());
    }

    #[test]
    fn views_and_tables_with_sensitive_columns() {
        let sens = SensitiveSet::new(&[Sensitive {
            database: Some("shop".into()),
            schema: Some("s".into()),
            table: "users".into(),
            name: "email".into(),
        }]);
        let row = |n: &str, kind: &str, cols: &str, def: &str| {
            vec![
                "s".to_owned(),
                n.to_owned(),
                kind.to_owned(),
                cols.to_owned(),
                def.to_owned(),
            ]
        };
        let list = vec![
            row("users", "r", r#"["id","name","email"]"#, ""),
            row("orders", "r", r#"["id","note"]"#, ""),
            row(
                "v_ren",
                "v",
                r#"["id","contact"]"#,
                " SELECT users.id, users.email AS contact FROM s.users;",
            ),
            row(
                "v_ok",
                "v",
                r#"["id","name"]"#,
                " SELECT users.id, users.name FROM s.users;",
            ),
            row("v_on", "v", r#"["id"]"#, " SELECT v_ren.id FROM s.v_ren;"),
            row(
                "v_where",
                "v",
                r#"["id"]"#,
                " SELECT users.id FROM s.users WHERE users.email LIKE 'a%';",
            ),
            row(
                "v_definer",
                "v",
                r#"["id","n"]"#,
                " SELECT orders.id, s.f(orders.id) AS n FROM s.orders;",
            ),
        ];
        let dep = |v: &str, t: &str, c: &str| {
            vec![
                "s".to_owned(),
                v.to_owned(),
                "s".to_owned(),
                t.to_owned(),
                c.to_owned(),
            ]
        };
        let deps = vec![
            dep("v_ren", "users", "id"),
            dep("v_ren", "users", "email"),
            dep("v_ok", "users", "id"),
            dep("v_ok", "users", "name"),
            dep("v_on", "v_ren", "id"),
            dep("v_where", "users", "id"),
            dep("v_where", "users", "email"),
        ];
        let definer: HashSet<(String, String)> = [("s".to_owned(), "v_definer".to_owned())].into_iter().collect();
        let rels = judge(DbKind::Postgres, "shop", list.clone(), deps.clone(), &sens, &HashSet::new(), &definer);
        let want = |n: &str| rels.iter().find(|r| r.name == n).unwrap().want.clone();
        assert_eq!(
            want("users"),
            Want::Columns(vec!["id".into(), "name".into()])
        );
        assert_eq!(want("orders"), Want::All);
        assert_eq!(want("v_ren"), Want::Nothing);
        // A view on another view's id: held back too (conservative); a view of plain columns is not.
        assert_eq!(want("v_on"), Want::Nothing);
        assert_eq!(want("v_ok"), Want::All);
        assert_eq!(want("v_where"), Want::Nothing);
        // A view calling a SECURITY DEFINER function reads with its owner's rights: held back
        // while anything is marked, like a MySQL view calling a stored function.
        assert_eq!(want("v_definer"), Want::Nothing);
        let unmarked = judge(DbKind::Postgres, "shop", list, deps, &SensitiveSet::new(&[]), &HashSet::new(), &definer);
        assert!(unmarked.iter().all(|r| r.want == Want::All), "{unmarked:?}");

        // PostgreSQL: revoke the table, grant its other columns; nothing on the views held back.
        let key = PrincipalKey::named("ro");
        let have = Have {
            tables: [
                ("s".to_owned(), "users".to_owned()),
                ("s".to_owned(), "v_ren".to_owned()),
            ]
            .into_iter()
            .collect(),
            ..Default::default()
        };
        let ch = diff(DbKind::Postgres, &key, "shop", &rels, &have, &["s".into()], true);
        let text = format!("{ch:?}");
        assert!(
            matches!(ch.first(), Some(Change::Revoke { .. })),
            "revokes first: {text}"
        );
        assert!(
            text.contains("users") && text.contains("\"id\", \"name\""),
            "{text}"
        );

        // MySQL: no column dependencies; the stored definition decides.
        let sens = SensitiveSet::new(&[Sensitive {
            database: Some("shop".into()),
            schema: None,
            table: "u".into(),
            name: "email".into(),
        }]);
        let row = |n: &str, kind: &str, cols: &str, def: &str| {
            vec![
                "shop".to_owned(),
                n.to_owned(),
                kind.to_owned(),
                cols.to_owned(),
                def.to_owned(),
            ]
        };
        let list = vec![
            row("u", "r", r#"["id","name","email"]"#, ""),
            row("v_ren", "v", r#"["id","contact"]"#, "select `shop`.`u`.`id` AS `id`,`shop`.`u`.`email` AS `contact` from `shop`.`u`"),
            row("v_ok", "v", r#"["id","name"]"#, "select `shop`.`u`.`id` AS `id`,`shop`.`u`.`name` AS `name` from `shop`.`u`"),
            row("v_where", "v", r#"["id"]"#, "select `shop`.`u`.`id` AS `id` from `shop`.`u` where (`shop`.`u`.`email` like 'a%')"),
            row("v_on", "v", r#"["id"]"#, "select `shop`.`v_where`.`id` AS `id` from `shop`.`v_where`"),
            row("v_fn", "v", r#"["id","c"]"#, "select `shop`.`o`.`id` AS `id`,`shop`.`f`(`shop`.`o`.`id`) AS `c` from `shop`.`o`"),
            row("v_plain_fn", "v", r#"["id","n"]"#, "select `shop`.`u`.`id` AS `id`,lower(`shop`.`u`.`name`) AS `n` from `shop`.`u`"),
        ];
        let rels = judge(
            DbKind::Mysql,
            "shop",
            list,
            vec![],
            &sens,
            &["f".to_owned()].into_iter().collect(),
            &HashSet::new(),
        );
        let want = |n: &str| rels.iter().find(|r| r.name == n).unwrap().want.clone();
        assert_eq!(want("u"), Want::Columns(vec!["id".into(), "name".into()]));
        assert_eq!(want("v_ren"), Want::Nothing);
        assert_eq!(want("v_ok"), Want::All);
        assert_eq!(want("v_where"), Want::Nothing);
        assert_eq!(want("v_on"), Want::Nothing);
        // A view calling a stored function (it may read anything): held back; built-ins are fine.
        assert_eq!(want("v_fn"), Want::Nothing);
        assert_eq!(want("v_plain_fn"), Want::All);
    }

    #[test]
    fn passwords_are_random_and_long() {
        let a = random_password();
        let b = random_password();
        assert_eq!(a.len(), 32);
        assert_ne!(a, b);
        assert!(a.chars().all(|c| c.is_ascii_alphanumeric()));
    }

    /// MySQL: SHOW VIEW goes with SELECT, on the database without marks, else on each view
    /// granted whole; a SHOW VIEW the account shouldn't have is taken back. It comes after all
    /// of SELECT, and not at all when the owner's login can't grant it.
    #[test]
    fn mysql_show_view_goes_with_select() {
        let key = PrincipalKey::at_host("ro", "%");
        let rel = |name: &str, view: bool, want: Want| Rel { schema: "shop".into(), name: name.into(), view, want };
        let said = |ch: &[Change]| -> Vec<String> {
            ch.iter()
                .map(|c| match c {
                    Change::Grant { object, privileges, .. } => format!("+{} {}", privileges.join(","), object.name.as_deref().unwrap_or("")),
                    Change::Revoke { object, privileges, .. } => format!("-{} {}", privileges.join(","), object.name.as_deref().unwrap_or("")),
                    _ => "?".into(),
                })
                .collect()
        };
        let plain = [rel("t", false, Want::All), rel("v", true, Want::All)];
        assert_eq!(said(&diff(DbKind::Mysql, &key, "shop", &plain, &Have::default(), &[], true)), ["+SELECT shop", "+SHOW VIEW shop"]);
        assert_eq!(said(&diff(DbKind::Mysql, &key, "shop", &plain, &Have::default(), &[], false)), ["+SELECT shop"]);
        let have = Have { db_level: true, db_show_view: true, ..Default::default() };
        assert!(diff(DbKind::Mysql, &key, "shop", &plain, &have, &[], true).is_empty());
        let old = Have { db_level: true, ..Default::default() };
        assert!(diff(DbKind::Mysql, &key, "shop", &plain, &old, &[], false).is_empty());
        let marked = [
            rel("t", false, Want::Columns(vec!["id".into()])),
            rel("v_ok", true, Want::All),
            rel("v_bad", true, Want::Nothing),
            rel("v_had", true, Want::Nothing),
        ];
        let have = Have {
            db_level: true,
            db_show_view: true,
            show_view: HashSet::from([("shop".to_owned(), "v_had".to_owned())]),
            ..Default::default()
        };
        assert_eq!(
            said(&diff(DbKind::Mysql, &key, "shop", &marked, &have, &[], true)),
            ["-SELECT shop", "+SELECT t", "+SELECT v_ok", "-SHOW VIEW shop", "-SHOW VIEW v_had", "+SHOW VIEW v_ok"]
        );
        assert_eq!(said(&diff(DbKind::Mysql, &key, "shop", &marked, &have, &[], false)), ["-SELECT shop", "+SELECT t", "+SELECT v_ok"]);
    }

    /// A sync that only grants SHOW VIEW (an account made before 2.0.0) or only changes SHOW
    /// VIEW is said apart; any other change, or none, isn't.
    #[test]
    fn syncs_of_show_view_only() {
        let key = PrincipalKey::at_host("ro", "%");
        let rel = |name: &str, view: bool, want: Want| Rel { schema: "shop".into(), name: name.into(), view, want };
        let plain = [rel("t", false, Want::All), rel("v", true, Want::All)];
        let made_before = Have { db_level: true, ..Default::default() };
        let d = |rels: &[Rel], have: &Have| diff(DbKind::Mysql, &key, "shop", rels, have, &[], true);
        assert_eq!(show_view_only(&d(&plain, &made_before)), Some(ShowViewOnly::Missing));
        // Marks too: SELECT changes as well.
        let marked = [rel("t", false, Want::Columns(vec!["id".into()])), rel("v_ok", true, Want::All)];
        assert_eq!(show_view_only(&d(&marked, &made_before)), None);
        // Synced with marks before 2.0.0: SHOW VIEW on the views granted whole only.
        let per_table = Have {
            tables: HashSet::from([("shop".to_owned(), "v_ok".to_owned())]),
            columns: HashMap::from([(("shop".to_owned(), "t".to_owned()), HashSet::from(["id".to_owned()]))]),
            ..Default::default()
        };
        assert_eq!(show_view_only(&d(&marked, &per_table)), Some(ShowViewOnly::Missing));
        // SHOW VIEW on a view it may not read: taken back.
        let with_hidden = [rel("t", false, Want::Columns(vec!["id".into()])), rel("v_ok", true, Want::All), rel("v_no", true, Want::Nothing)];
        let extra = Have { show_view: HashSet::from([("shop".to_owned(), "v_ok".to_owned()), ("shop".to_owned(), "v_no".to_owned())]), ..per_table };
        assert_eq!(show_view_only(&d(&with_hidden, &extra)), Some(ShowViewOnly::Changed));
        assert_eq!(show_view_only(&[]), None);
        let up_to_date = Have { db_level: true, db_show_view: true, ..Default::default() };
        assert_eq!(show_view_only(&d(&plain, &up_to_date)), None);
        // SHOW VIEW with another privilege, or on columns, or the grant option alone: not only.
        let object = crate::users::ObjectRef { kind: Some(crate::users::ObjKind::Database), database: Some("shop".into()), ..Default::default() };
        let grant = |privileges: &[&str], grant_option: bool| Change::Grant { key: key.clone(), object: object.clone(), privileges: privileges.iter().map(|p| p.to_string()).collect(), columns: vec![], grant_option };
        assert_eq!(show_view_only(&[grant(&["SHOW VIEW"], false)]), Some(ShowViewOnly::Missing));
        assert_eq!(show_view_only(&[grant(&["SELECT", "SHOW VIEW"], false)]), None);
        assert_eq!(show_view_only(&[grant(&["SHOW VIEW"], true)]), None);
    }

    /// Whether the owner's login may grant SHOW VIEW, from its `SHOW GRANTS`: SHOW VIEW and
    /// GRANT OPTION where the database is, from any level and any role; can't tell with
    /// partial revokes or grants on single views.
    #[test]
    fn show_view_grantable_from_show_grants() {
        let can = |lines: &[&str]| show_view_grantable(&lines.iter().map(|l| l.to_string()).collect::<Vec<_>>(), "shop");
        // As made for a schema's admin: no SHOW VIEW.
        assert_eq!(
            can(&[
                "GRANT CREATE USER ON *.* TO 'own'@'%'",
                "GRANT SELECT, INSERT, UPDATE, DELETE ON `shop`.* TO 'own'@'%' WITH GRANT OPTION",
            ]),
            Some(false)
        );
        // SHOW VIEW without GRANT OPTION, and the other way round.
        assert_eq!(can(&["GRANT SELECT, SHOW VIEW ON `shop`.* TO `own`@`%`"]), Some(false));
        assert_eq!(can(&["GRANT SELECT ON `shop`.* TO `own`@`%` WITH GRANT OPTION", "GRANT SHOW VIEW ON `other`.* TO `own`@`%` WITH GRANT OPTION"]), Some(false));
        // Each from another level: they add up.
        assert_eq!(can(&["GRANT SHOW VIEW ON *.* TO 'own'@'%'", "GRANT SELECT ON `shop`.* TO 'own'@'%' WITH GRANT OPTION"]), Some(true));
        assert_eq!(can(&["GRANT ALL PRIVILEGES ON *.* TO 'root'@'%' WITH GRANT OPTION"]), Some(true));
        assert_eq!(can(&["GRANT ALL PRIVILEGES ON `sh\\_p`.* TO 'own'@'%' WITH GRANT OPTION"]), Some(false));
        assert_eq!(can(&["GRANT ALL PRIVILEGES ON `sh%`.* TO 'own'@'%' WITH GRANT OPTION"]), Some(true));
        // MariaDB: the role on in this session, and the roles granted to it, as grants to them.
        assert_eq!(
            can(&[
                "GRANT `admin` TO `own`@`%`",
                "GRANT SELECT ON `shop`.* TO `own`@`%` WITH GRANT OPTION",
                "GRANT USAGE ON *.* TO `admin`",
                "GRANT SELECT, SHOW VIEW ON `shop`.* TO `admin` WITH GRANT OPTION",
                "SET DEFAULT ROLE `admin` FOR `own`@`%`",
            ]),
            Some(true)
        );
        // Column grants, routines and names with the words in them.
        assert_eq!(
            can(&[
                "GRANT SELECT (`id`, `name`), SHOW VIEW ON `shop`.`t` TO 'own'@'%'",
                "GRANT EXECUTE ON FUNCTION `shop`.`f` TO 'own'@'%' WITH GRANT OPTION",
                "GRANT SHOW VIEW ON `a ON b TO c`.* TO 'own'@'%' WITH GRANT OPTION",
            ]),
            None
        );
        assert_eq!(can(&["GRANT SHOW VIEW ON `a ON b TO c`.* TO 'own'@'%' WITH GRANT OPTION"]), Some(false));
        // Partial revokes: can't tell.
        assert_eq!(can(&["GRANT SELECT, SHOW VIEW ON *.* TO `own`@`%` WITH GRANT OPTION", "REVOKE SHOW VIEW ON `shop`.* FROM `own`@`%`"]), None);
        assert_eq!(can(&[]), Some(false));
    }

    /// Database names with a letter whose upper case is shorter (the dotless ı is two bytes,
    /// its upper case I one): the grants are read where they are, as for any other name.
    #[test]
    fn show_view_grantable_in_databases_named_with_a_dotless_i() {
        let can = |db: &str, lines: &[&str]| show_view_grantable(&lines.iter().map(|l| l.to_string()).collect::<Vec<_>>(), db);
        assert_eq!(can("raıııd", &["GRANT ALL PRIVILEGES ON `raıııd`.* TO `own`@`%` WITH GRANT OPTION"]), Some(true));
        assert_eq!(can("ıd", &["GRANT USAGE ON *.* TO `own`@`%`", "GRANT SELECT, SHOW VIEW ON `ıd`.* TO `own`@`%`"]), Some(false));
        assert_eq!(can("ııd", &["GRANT SELECT, SHOW VIEW ON `ııd`.`v` TO `own`@`%` WITH GRANT OPTION"]), None);
    }

    /// MySQL 8 writes dynamic privileges on a line of their own: a WITH GRANT OPTION there lets
    /// the login grant those only, not SHOW VIEW.
    #[test]
    fn show_view_grantable_not_from_a_dynamic_privileges_grant_option() {
        let can = |lines: &[&str]| show_view_grantable(&lines.iter().map(|l| l.to_string()).collect::<Vec<_>>(), "shop");
        assert_eq!(can(&["GRANT SELECT, SHOW VIEW ON *.* TO `dy`@`%`", "GRANT BACKUP_ADMIN ON *.* TO `dy`@`%` WITH GRANT OPTION"]), Some(false));
        assert_eq!(can(&["GRANT SELECT, SHOW VIEW ON *.* TO `dz`@`%`"]), Some(false));
        assert_eq!(
            can(&["GRANT SELECT, SHOW VIEW ON *.* TO `dy`@`%`", "GRANT BACKUP_ADMIN,SYSTEM_VARIABLES_ADMIN ON *.* TO `dy`@`%` WITH GRANT OPTION"]),
            Some(false)
        );
        // A GRANT OPTION of its own shows as USAGE; MariaDB's privileges are all of the other kind.
        assert_eq!(can(&["GRANT USAGE ON *.* TO `own`@`%` WITH GRANT OPTION", "GRANT SELECT, SHOW VIEW ON `shop`.* TO `own`@`%`"]), Some(true));
        assert_eq!(can(&["GRANT READ_ONLY ADMIN ON *.* TO `own`@`%` WITH GRANT OPTION", "GRANT SELECT, SHOW VIEW ON `shop`.* TO `own`@`%`"]), Some(true));
        assert_eq!(can(&["GRANT SELECT, SHOW VIEW ON *.* TO `own`@`%` WITH GRANT OPTION", "GRANT BACKUP_ADMIN ON *.* TO `own`@`%`"]), Some(true));
        // The words in the login's own name aren't a GRANT OPTION.
        assert_eq!(can(&["GRANT SELECT, SHOW VIEW ON *.* TO `a WITH GRANT OPTION`@`%`"]), Some(false));
    }

    #[test]
    fn read_only_changes() {
        let pg = changes(
            DbKind::Postgres,
            "ro",
            "pw",
            Some("shop"),
            &["public".into()],
            Some("owner"),
        )
        .unwrap();
        let privs: Vec<String> = pg
            .iter()
            .filter_map(|c| match c {
                Change::Grant { privileges, .. } => Some(privileges.join(",")),
                Change::DefaultPrivileges { privileges, .. } => {
                    Some(format!("default:{}", privileges.join(",")))
                }
                _ => None,
            })
            .collect();
        assert_eq!(privs, ["CONNECT", "USAGE", "SELECT", "default:SELECT"]);
        let my = changes(DbKind::Mysql, "ro", "pw", Some("shop"), &[], None).unwrap();
        assert!(matches!(&my[1], Change::Grant { privileges, .. } if privileges == &["SELECT"]));
        assert!(matches!(&my[2], Change::Grant { privileges, .. } if privileges == &["SHOW VIEW"]));
        assert!(changes(DbKind::Mysql, "ro", "pw", None, &[], None).is_err());
        assert!(changes(DbKind::Sqlite, "ro", "pw", None, &[], None).is_err());
        assert!(changes(DbKind::Postgres, "bad name", "pw", Some("x"), &[], None).is_err());
        let mg = changes(DbKind::Mongodb, "ro", "pw", Some("shop"), &[], None).unwrap();
        assert!(matches!(&mg[0], Change::Create { roles, .. } if roles[0].name == "read"));
    }
}
