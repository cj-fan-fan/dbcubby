//! Users and privileges (1.5.0): who exists, what each one is granted, what each one can
//! actually do (with where every privilege comes from), and the statements that change it.
//! Independent of Tauri: `commands::users` holds the page's connections, integration tests in
//! `tests/users.rs` call the same functions.
//!
//! ```text
//!  list()      ──► principals (users / roles), memberships, what the current account may do
//!  catalog()   ──► objects of one database with their ACLs (the privilege matrix)
//!  effective() ──► what a principal can do, each privilege with its sources
//!  plan()      ──► Changes ──► statements (display text masked with `store::redact`)
//!  apply()     ──► runs the plan, reports each statement (each node of a Redis cluster)
//! ```
//!
//! Passwords only exist inside a [`Change`] while it is planned and run: they are never stored,
//! the display text and the history go through `redact`, and error messages are scrubbed with
//! [`scrub_error`]. PostgreSQL gets a SCRAM verifier and Redis a SHA-256 hash instead of the
//! clear text, so not even the server's statement log sees it.

pub mod mongo;
pub mod mysql;
pub mod pg;
pub mod redis;

use serde::{Deserialize, Serialize};

use crate::drivers::{AnyConnection, DbKind};
use crate::error::{DbError, DbResult};
pub use crate::server_status::Notice;
use crate::store::redact;

/// Identifies a user or role. MySQL: `name@host`; MongoDB: `name` in database `db`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[serde(rename_all = "camelCase")]
pub struct PrincipalKey {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub db: Option<String>,
}

impl PrincipalKey {
    pub fn named(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            ..Default::default()
        }
    }

    pub fn at_host(name: impl Into<String>, host: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            host: Some(host.into()),
            db: None,
        }
    }

    pub fn in_db(name: impl Into<String>, db: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            host: None,
            db: Some(db.into()),
        }
    }

    /// The id the UI and the ACL entries use: `name`, `name@host`, `db.name`.
    pub fn id(&self) -> String {
        match (&self.host, &self.db) {
            (Some(h), _) => format!("{}@{}", self.name, h),
            (_, Some(d)) => format!("{}.{}", d, self.name),
            _ => self.name.clone(),
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum PrincipalKind {
    User,
    Role,
}

/// Attributes of a user or role. Each database fills in its own; `None` = not applicable or
/// unchanged (in [`Change::Alter`]).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Attrs {
    // PostgreSQL
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub login: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub superuser: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub createdb: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub createrole: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replication: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bypassrls: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inherit: Option<bool>,
    /// PostgreSQL `CONNECTION LIMIT` (-1 = none).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conn_limit: Option<i64>,
    /// PostgreSQL `VALID UNTIL` (`""` = never expires, sent as `'infinity'`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub valid_until: Option<String>,
    // MySQL
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plugin: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub locked: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub password_expired: Option<bool>,
    /// MySQL `PASSWORD EXPIRE INTERVAL n DAY`: -1 = the server default, 0 = never.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub password_lifetime: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_queries: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_updates: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_connections: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_user_connections: Option<i64>,
    /// MySQL `password_last_changed` (read only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub password_changed: Option<String>,
    // MongoDB
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mechanisms: Option<Vec<String>>,
    /// MongoDB `customData` as JSON text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom_data: Option<String>,
    // Redis
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nopass: Option<bool>,
    /// Redis: how many passwords the user has (read only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub passwords: Option<u32>,
    /// Redis command rules in order (`+@all`, `-@dangerous`, `+config|get`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commands: Option<Vec<String>>,
    /// Redis key patterns as rules (`~cache:*`, `%R~logs:*`, `allkeys`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keys: Option<Vec<String>>,
    /// Redis channel patterns (`&news.*`, `allchannels`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channels: Option<Vec<String>>,
    /// Redis 7 selectors (`(+get ~x)`), shown and kept as they are.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selectors: Option<Vec<String>>,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Principal {
    /// [`PrincipalKey::id`].
    pub id: String,
    pub key: PrincipalKey,
    pub kind: PrincipalKind,
    pub attrs: Attrs,
    /// Built in (PostgreSQL `pg_*`, MySQL `mysql.*`, MongoDB built-in roles): read only.
    pub system: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub comment: Option<String>,
    /// MongoDB roles: the role's own privileges (custom roles are edited in a matrix).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub privileges: Vec<MongoPrivilege>,
}

/// `member` is a member of `role` (PostgreSQL, MySQL 8 roles, MongoDB roles).
#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Membership {
    pub role: String,
    pub member: String,
    /// PostgreSQL `ADMIN OPTION`, MySQL `WITH ADMIN OPTION`.
    pub admin: bool,
    /// PostgreSQL 16+: the member inherits the role's privileges (before 16: the member's
    /// `INHERIT` attribute).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub inherit: Option<bool>,
    /// PostgreSQL 16+: `SET ROLE` to it is allowed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub set: Option<bool>,
    /// MySQL: a default role (active right after login).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_role: Option<bool>,
}

/// What the current account may do here.
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Caps {
    /// The account the page is connected as.
    pub current_user: Option<String>,
    /// Sees every user (not just itself).
    pub can_view_all: bool,
    /// May create, change and drop users.
    pub can_manage: bool,
    /// The database has roles (PostgreSQL, MySQL 8, MongoDB).
    pub roles: bool,
    /// Why `can_manage` is false.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub missing: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UserList {
    pub principals: Vec<Principal>,
    pub memberships: Vec<Membership>,
    /// Databases the object matrix can show.
    pub databases: Vec<String>,
    pub caps: Caps,
    pub notices: Vec<Notice>,
    /// Redis: the topology the changes go to.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub redis: Option<redis::RedisTarget>,
    pub took_ms: f64,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[serde(rename_all = "camelCase")]
pub enum ObjKind {
    /// MySQL `*.*`, MongoDB cluster-wide.
    Global,
    Database,
    Schema,
    Table,
    View,
    Sequence,
    Function,
    Procedure,
    Column,
    /// PostgreSQL bulk grants: `ALL TABLES / SEQUENCES / FUNCTIONS / PROCEDURES IN SCHEMA`.
    /// `ALL FUNCTIONS` covers plain, aggregate and window functions but not procedures
    /// (PostgreSQL 11+), the same split as the matrix's function and procedure rows.
    AllTables,
    AllSequences,
    AllFunctions,
    AllProcedures,
    /// MongoDB collection (custom role privileges).
    Collection,
}

/// What a grant is on.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[serde(rename_all = "camelCase")]
pub struct ObjectRef {
    pub kind: Option<ObjKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub database: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema: Option<String>,
    /// Table / function / sequence name (the table for a column).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// PostgreSQL function arguments (`integer, text`); a column's name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

impl ObjectRef {
    pub fn kind(&self) -> ObjKind {
        self.kind.unwrap_or(ObjKind::Global)
    }
}

/// One grantee's privileges on an object.
#[derive(Debug, Clone, Default, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct AclEntry {
    /// [`PrincipalKey::id`]; `""` = PUBLIC.
    pub grantee: String,
    pub privs: Vec<String>,
    /// The privileges granted WITH GRANT OPTION (MySQL: `GRANT OPTION` is a privilege).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub grantable: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DbObject {
    #[serde(flatten)]
    pub obj: ObjectRef,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
    pub acl: Vec<AclEntry>,
    /// PostgreSQL: no ACL stored, the built-in defaults apply.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub default_acl: bool,
    /// Columns with privileges of their own (tables).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub columns: Vec<ColumnAcl>,
}

#[derive(Debug, Clone, Default, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ColumnAcl {
    pub name: String,
    pub acl: Vec<AclEntry>,
}

/// How GRANT OPTION is set for a kind of object.
#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum GrantOption {
    /// PostgreSQL: per privilege (`WITH GRANT OPTION`).
    PerPrivilege,
    /// MySQL: one `GRANT OPTION` per object, a column of its own.
    Column,
    None,
}

/// The privilege columns of one kind of object.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct KindColumns {
    pub kind: ObjKind,
    pub privileges: Vec<String>,
    pub grant_option: GrantOption,
}

/// PostgreSQL `ALTER DEFAULT PRIVILEGES`: objects `creator` makes later (in `schema`) get
/// these privileges.
#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct DefaultAcl {
    pub creator: String,
    pub schema: Option<String>,
    /// `TABLES`, `SEQUENCES`, `FUNCTIONS`, `TYPES`, `SCHEMAS`.
    pub object_type: String,
    pub acl: Vec<AclEntry>,
}

/// The objects of one database and their ACLs.
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ObjectCatalog {
    pub database: Option<String>,
    pub objects: Vec<DbObject>,
    pub columns: Vec<KindColumns>,
    pub default_acls: Vec<DefaultAcl>,
    pub notices: Vec<Notice>,
    /// Stopped at [`MAX_OBJECTS`].
    pub truncated: bool,
    /// PostgreSQL: schemas holding functions / procedures the matrix does not list (members
    /// of an extension). `ALL FUNCTIONS IN SCHEMA` would reach them too, so the page does
    /// not merge into it there.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub unlisted_routines: Vec<UnlistedRoutines>,
    pub took_ms: f64,
}

#[derive(Debug, Clone, Default, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct UnlistedRoutines {
    pub schema: String,
    pub functions: u64,
    pub procedures: u64,
}

/// Objects read for one matrix (the rest is cut with a notice).
pub const MAX_OBJECTS: usize = 50_000;

/// MongoDB privilege: actions on a resource.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct MongoPrivilege {
    /// `{db, collection}`; `cluster` for cluster-wide actions; `any_resource` for anyResource.
    #[serde(default)]
    pub db: Option<String>,
    #[serde(default)]
    pub collection: Option<String>,
    #[serde(default)]
    pub cluster: bool,
    #[serde(default)]
    pub any_resource: bool,
    pub actions: Vec<String>,
}

// ---- Effective privileges -------------------------------------------------------------------

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "camelCase")]
pub enum ViaKind {
    Direct,
    Role,
    Public,
    Owner,
    /// A built-in role / predefined role that covers every object (`pg_read_all_data`).
    Predefined,
    /// Redis: the rule that allows the command.
    Rule,
}

/// Where a privilege comes from.
#[derive(Debug, Clone, Serialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "camelCase")]
pub struct Via {
    pub kind: ViaKind,
    /// The role (or the rule).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    /// Roles between the principal and `role` (`a → b → role`), when not direct.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub path: Vec<String>,
    /// `false`: only after `SET ROLE` (PostgreSQL NOINHERIT, MySQL non-default role).
    pub active: bool,
    pub grantable: bool,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct EffectiveRow {
    pub object: ObjectRef,
    pub privilege: String,
    pub via: Vec<Via>,
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Effective {
    pub principal: String,
    pub rows: Vec<EffectiveRow>,
    /// Facts above the list (superuser, attributes that are not inherited…).
    pub notes: Vec<String>,
    /// The server's own words: `SHOW GRANTS`, `ACL GETUSER`, `usersInfo`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub raw: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub raw_label: Option<String>,
    pub notices: Vec<Notice>,
    pub took_ms: f64,
}

// ---- Changes and plans ---------------------------------------------------------------------

/// One pending change, as the page collects it.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", tag = "op")]
pub enum Change {
    #[serde(rename_all = "camelCase")]
    Create {
        key: PrincipalKey,
        role: bool,
        #[serde(default)]
        attrs: Attrs,
        #[serde(default)]
        password: Option<String>,
        /// MongoDB: roles the new user / role gets right away.
        #[serde(default)]
        roles: Vec<PrincipalKey>,
        /// MongoDB custom role: its privileges.
        #[serde(default)]
        privileges: Vec<MongoPrivilege>,
    },
    /// Changed attributes only.
    #[serde(rename_all = "camelCase")]
    Alter { key: PrincipalKey, attrs: Attrs },
    /// Sets the password; `None` removes it (PostgreSQL `PASSWORD NULL`).
    #[serde(rename_all = "camelCase")]
    Password {
        key: PrincipalKey,
        password: Option<String>,
    },
    #[serde(rename_all = "camelCase")]
    Rename { key: PrincipalKey, to: PrincipalKey },
    #[serde(rename_all = "camelCase")]
    Drop {
        key: PrincipalKey,
        role: bool,
        /// PostgreSQL: `REASSIGN OWNED BY … TO` this role first, in every database.
        #[serde(default)]
        reassign_to: Option<String>,
        /// PostgreSQL: `DROP OWNED BY` (revokes its privileges, drops what it still owns).
        #[serde(default)]
        drop_owned: bool,
    },
    #[serde(rename_all = "camelCase")]
    Grant {
        key: PrincipalKey,
        object: ObjectRef,
        privileges: Vec<String>,
        #[serde(default)]
        columns: Vec<String>,
        #[serde(default)]
        grant_option: bool,
    },
    #[serde(rename_all = "camelCase")]
    Revoke {
        key: PrincipalKey,
        object: ObjectRef,
        privileges: Vec<String>,
        #[serde(default)]
        columns: Vec<String>,
        /// Only the grant option (`REVOKE GRANT OPTION FOR`).
        #[serde(default)]
        grant_option_only: bool,
    },
    #[serde(rename_all = "camelCase")]
    GrantRole {
        key: PrincipalKey,
        role: PrincipalKey,
        #[serde(default)]
        admin: bool,
        /// The principal is a role (MongoDB `grantRolesToRole`).
        #[serde(default)]
        to_role: bool,
    },
    #[serde(rename_all = "camelCase")]
    RevokeRole {
        key: PrincipalKey,
        role: PrincipalKey,
        #[serde(default)]
        to_role: bool,
    },
    /// MySQL `SET DEFAULT ROLE`.
    #[serde(rename_all = "camelCase")]
    DefaultRoles {
        key: PrincipalKey,
        roles: Vec<PrincipalKey>,
    },
    /// PostgreSQL `ALTER DEFAULT PRIVILEGES`.
    #[serde(rename_all = "camelCase")]
    DefaultPrivileges {
        key: PrincipalKey,
        grant: bool,
        database: Option<String>,
        creator: String,
        schema: Option<String>,
        object_type: String,
        privileges: Vec<String>,
        #[serde(default)]
        grant_option: bool,
    },
    /// MongoDB custom role privileges.
    #[serde(rename_all = "camelCase")]
    RolePrivileges {
        key: PrincipalKey,
        grant: bool,
        privileges: Vec<MongoPrivilege>,
    },
}

impl Change {
    pub fn key(&self) -> &PrincipalKey {
        match self {
            Change::Create { key, .. }
            | Change::Alter { key, .. }
            | Change::Password { key, .. }
            | Change::Rename { key, .. }
            | Change::Drop { key, .. }
            | Change::Grant { key, .. }
            | Change::Revoke { key, .. }
            | Change::GrantRole { key, .. }
            | Change::RevokeRole { key, .. }
            | Change::DefaultRoles { key, .. }
            | Change::DefaultPrivileges { key, .. }
            | Change::RolePrivileges { key, .. } => key,
        }
    }

    /// The clear-text password this change carries.
    pub fn password(&self) -> Option<&str> {
        match self {
            Change::Create {
                password: Some(p), ..
            }
            | Change::Password {
                password: Some(p), ..
            } => Some(p.as_str()),
            _ => None,
        }
    }
}

/// Every password in `changes` (to scrub them from texts and errors).
pub fn passwords(changes: &[Change]) -> Vec<String> {
    changes
        .iter()
        .filter_map(|c| c.password())
        .filter(|p| !p.is_empty())
        .map(str::to_owned)
        .collect()
}

/// What a statement is sent as.
#[derive(Debug, Clone)]
pub enum Body {
    Sql(String),
    Mongo {
        db: String,
        cmd: ::mongodb::bson::Document,
    },
    /// Redis command arguments.
    Redis(Vec<String>),
}

/// One statement of a plan.
#[derive(Debug, Clone)]
pub struct Stmt {
    pub body: Body,
    /// Shown and recorded: passwords already masked.
    pub text: String,
    /// PostgreSQL: the database it runs in (`None`: the page's connection).
    pub database: Option<String>,
    /// Destroys something (drop, revoke everything, drop owned objects).
    pub danger: Option<String>,
}

/// One statement as the preview shows it.
#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PlannedStatement {
    pub text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub database: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub danger: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PlanView {
    pub statements: Vec<PlannedStatement>,
    /// Facts about the statements (passwords, logins…).
    pub notes: Vec<String>,
    /// How the statements run when it can surprise: no transaction, one node at a time,
    /// nodes that are down. Shown after `notes`, highlighted.
    pub warnings: Vec<String>,
    /// Problems that stop the plan (missing password, unknown plugin…).
    pub errors: Vec<String>,
    pub dangerous: bool,
}

/// A plan with the real statements (only inside the backend).
#[derive(Debug, Clone, Default)]
pub struct Plan {
    pub stmts: Vec<Stmt>,
    pub notes: Vec<String>,
    /// See [`PlanView::warnings`].
    pub warnings: Vec<String>,
    pub errors: Vec<String>,
}

impl Plan {
    pub fn view(&self) -> PlanView {
        PlanView {
            statements: self
                .stmts
                .iter()
                .map(|s| PlannedStatement {
                    text: s.text.clone(),
                    database: s.database.clone(),
                    danger: s.danger.clone(),
                })
                .collect(),
            notes: self.notes.clone(),
            warnings: self.warnings.clone(),
            errors: self.errors.clone(),
            dangerous: self.stmts.iter().any(|s| s.danger.is_some()),
        }
    }
}

/// Display text of a statement: `redact` (the same as the query history) and then the known
/// passwords, in case a statement shape slipped through.
pub fn masked(kind: DbKind, text: &str, secrets: &[String]) -> String {
    let r = redact::redact(kind, text);
    let mut out = r.text;
    for s in secrets {
        if !s.is_empty() {
            out = out.replace(s.as_str(), redact::MASK);
        }
    }
    out
}

/// The error without any of the passwords in it.
pub fn scrub_error(mut e: DbError, secrets: &[String]) -> DbError {
    fn clean(s: &str, secrets: &[String]) -> String {
        let mut out = s.to_owned();
        for p in secrets {
            if !p.is_empty() {
                out = out.replace(p.as_str(), redact::MASK);
            }
        }
        out
    }
    e.message = clean(&e.message, secrets);
    e.detail = e.detail.as_deref().map(|d| clean(d, secrets));
    e.hint = e.hint.as_deref().map(|h| clean(h, secrets));
    e.data = None;
    e
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum StepStatus {
    Done,
    Failed,
    RolledBack,
    NotRun,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StepResult {
    pub text: String,
    pub status: StepStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub database: Option<String>,
    /// Redis cluster: the node.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub node: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<DbError>,
    pub elapsed_ms: f64,
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ApplyOutcome {
    pub ok: bool,
    pub steps: Vec<StepResult>,
    /// Redis: an ACL file is configured (offer `ACL SAVE`); `None` = could not tell.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub acl_file: Option<bool>,
    pub elapsed_ms: f64,
}

/// What dropping a user / role would do.
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DropCheck {
    /// One line per fact (`拥有 12 个对象（库 shop）`).
    pub facts: Vec<String>,
    /// PostgreSQL: databases where it owns objects or has privileges (need REASSIGN / DROP OWNED).
    pub owns_objects: bool,
    /// PostgreSQL: databases it owns (only REASSIGN OWNED moves them).
    pub owned_databases: Vec<String>,
    /// Sessions logged in as it now.
    pub sessions: u64,
    /// It is the account this page is connected as.
    pub is_current: bool,
    pub notices: Vec<Notice>,
}

/// Every role the page can read (`list`), dispatching on the database.
pub async fn list(conn: &AnyConnection, kind: DbKind, ctx: &Ctx) -> DbResult<UserList> {
    let started = std::time::Instant::now();
    let mut l = match kind {
        DbKind::Postgres => pg::list(conn.relational()?.as_ref()).await?,
        DbKind::Mysql => mysql::list(conn.relational()?.as_ref()).await?,
        DbKind::Mongodb => mongo::list(conn).await?,
        DbKind::Redis => redis::list(conn, ctx).await?,
        DbKind::Sqlite => return Err(no_users()),
    };
    l.took_ms = started.elapsed().as_secs_f64() * 1000.0;
    Ok(l)
}

pub fn no_users() -> DbError {
    DbError::unsupported(trs!(USERS_SQLITE_HAS_NO_USERS_PRIVILEGES))
}

/// What the page knows about its connection beyond the connection itself.
#[derive(Debug, Clone, Default)]
pub struct Ctx {
    /// Redis Sentinel: changes go to the master and every replica.
    pub sentinel: bool,
}

/// Whether the error is about a missing privilege.
pub fn denied(e: &DbError) -> bool {
    crate::server_status::denied(e)
        || e.code.as_deref().is_some_and(|c| c.starts_with("42501"))
        || e.message.to_ascii_lowercase().contains("no permissions")
}

/// Privileges sorted in the order of `order`, the rest after.
pub(crate) fn order_privs(mut v: Vec<String>, order: &[&str]) -> Vec<String> {
    v.sort_by_key(|p| {
        order
            .iter()
            .position(|o| o.eq_ignore_ascii_case(p))
            .unwrap_or(usize::MAX)
    });
    v.dedup();
    v
}

/// Effective rows grouped: one per object and privilege, its sources sorted.
pub(crate) fn group_effective(mut raw: Vec<(ObjectRef, String, Via)>) -> Vec<EffectiveRow> {
    raw.sort_by(|a, b| (&a.0, &a.1, &a.2).cmp(&(&b.0, &b.1, &b.2)));
    let mut out: Vec<EffectiveRow> = Vec::new();
    for (obj, privilege, via) in raw {
        match out.last_mut() {
            Some(last) if last.object == obj && last.privilege == privilege => {
                if !last.via.contains(&via) {
                    last.via.push(via);
                }
            }
            _ => out.push(EffectiveRow {
                object: obj,
                privilege,
                via: vec![via],
            }),
        }
    }
    out
}

/// Roles reachable from `start` through `edges` (member → role), breadth first, with the path
/// that reaches each and whether every step inherits. `edges`: (member, role, inherits).
pub(crate) fn reachable(
    start: &str,
    edges: &[(String, String, bool)],
) -> Vec<(String, Vec<String>, bool)> {
    let mut out: Vec<(String, Vec<String>, bool)> = Vec::new();
    let mut queue: std::collections::VecDeque<(String, Vec<String>, bool)> =
        std::collections::VecDeque::new();
    queue.push_back((start.to_owned(), Vec::new(), true));
    let mut seen = std::collections::HashSet::new();
    seen.insert(start.to_owned());
    while let Some((cur, path, active)) = queue.pop_front() {
        for (member, role, inherits) in edges {
            if member != &cur {
                continue;
            }
            let reach_active = active && *inherits;
            if let Some(existing) = out.iter_mut().find(|(r, ..)| r == role) {
                // A second way that inherits makes the role active.
                if reach_active && !existing.2 {
                    existing.2 = true;
                    queue.push_back((role.clone(), existing.1.clone(), true));
                }
                continue;
            }
            if !seen.insert(role.clone()) {
                continue;
            }
            let mut p = path.clone();
            if cur != start {
                p.push(cur.clone());
            }
            out.push((role.clone(), p.clone(), reach_active));
            queue.push_back((role.clone(), p, reach_active));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_have_stable_ids() {
        assert_eq!(PrincipalKey::named("app").id(), "app");
        assert_eq!(PrincipalKey::at_host("app", "%").id(), "app@%");
        assert_eq!(PrincipalKey::in_db("app", "admin").id(), "admin.app");
    }

    #[test]
    fn display_text_never_shows_passwords() {
        let pw = vec!["hunter2-xyz".to_owned()];
        assert_eq!(
            masked(DbKind::Postgres, "ALTER ROLE a PASSWORD 'hunter2-xyz'", &pw),
            "ALTER ROLE a PASSWORD '***'"
        );
        // A shape redact does not know: the known password is replaced anyway.
        assert_eq!(
            masked(DbKind::Mysql, "SELECT 'hunter2-xyz'", &pw),
            "SELECT '***'"
        );
        let e = scrub_error(
            DbError::query("bad 'hunter2-xyz'").with_detail("near hunter2-xyz"),
            &pw,
        );
        assert_eq!(e.message, "bad '***'");
        assert_eq!(e.detail.as_deref(), Some("near ***"));
    }

    #[test]
    fn changes_parse_from_the_page() {
        let c: Change = serde_json::from_str(
            r#"{"op":"grant","key":{"name":"app"},"object":{"kind":"table","schema":"public","name":"t"},"privileges":["SELECT"],"grantOption":true}"#,
        )
        .unwrap();
        match c {
            Change::Grant {
                grant_option,
                object,
                ..
            } => {
                assert!(grant_option);
                assert_eq!(object.kind(), ObjKind::Table);
            }
            _ => panic!(),
        }
        let c: Change = serde_json::from_str(
            r#"{"op":"create","key":{"name":"u","host":"%"},"role":false,"password":"pw1"}"#,
        )
        .unwrap();
        assert_eq!(passwords(&[c]), vec!["pw1".to_owned()]);
    }

    #[test]
    fn role_closure_with_paths_and_inheritance() {
        let e = |m: &str, r: &str, i: bool| (m.to_owned(), r.to_owned(), i);
        let edges = vec![
            e("alice", "dev", true),
            e("dev", "readers", true),
            e("alice", "admin", false),
            e("admin", "ops", true),
            // A cycle does not loop.
            e("readers", "dev", true),
        ];
        let r = reachable("alice", &edges);
        let find = |n: &str| r.iter().find(|x| x.0 == n).unwrap().clone();
        assert_eq!(find("dev"), ("dev".into(), vec![], true));
        assert_eq!(
            find("readers"),
            ("readers".into(), vec!["dev".into()], true)
        );
        assert!(!find("admin").2);
        assert_eq!(find("ops"), ("ops".into(), vec!["admin".into()], false));
        assert_eq!(r.len(), 4);
    }
}
