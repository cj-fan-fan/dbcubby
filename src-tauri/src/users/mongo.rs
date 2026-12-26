//! MongoDB users and roles: `usersInfo` (all databases), custom roles from `rolesInfo`, the
//! built-in roles as matrix columns, and the user / role commands (`createUser`,
//! `updateUser`, `grantRolesToUser`, `createRole`, `grantPrivilegesToRole`…). Commands are
//! shown in mongo shell form (`db.getSiblingDB("admin").runCommand({…})`) so `redact` masks
//! `pwd` the same way as in a query tab.

use std::time::Duration;

use mongodb::bson::{doc, Bson, Document};
use mongodb::Client;

use super::{
    group_effective, reachable, AclEntry, Attrs, Body, Caps, Change, DbObject, DropCheck,
    Effective, GrantOption, KindColumns, Membership, MongoPrivilege, Notice, ObjKind,
    ObjectCatalog, ObjectRef, Plan, Principal, PrincipalKey, PrincipalKind, Stmt, UserList, Via,
    ViaKind,
};
use crate::drivers::mongodb::{doc_text, map_err};
use crate::drivers::{AnyConnection, DbKind};
use crate::error::{DbError, DbResult};

const TIMEOUT: Duration = Duration::from_secs(15);

/// Built-in roles every database has.
pub const DB_ROLES: [&str; 5] = ["read", "readWrite", "dbAdmin", "dbOwner", "userAdmin"];
/// Built-in roles only in `admin` (cluster-wide).
pub const ADMIN_ROLES: [&str; 12] = [
    "readAnyDatabase",
    "readWriteAnyDatabase",
    "userAdminAnyDatabase",
    "dbAdminAnyDatabase",
    "clusterMonitor",
    "clusterManager",
    "clusterAdmin",
    "hostManager",
    "backup",
    "restore",
    "root",
    "enableSharding",
];

/// Actions offered for custom role privileges (the server accepts any it knows).
pub const ACTIONS: [&str; 28] = [
    "find",
    "insert",
    "update",
    "remove",
    "bypassDocumentValidation",
    "changeStream",
    "createCollection",
    "dropCollection",
    "createIndex",
    "dropIndex",
    "collMod",
    "renameCollectionSameDB",
    "listCollections",
    "listIndexes",
    "collStats",
    "dbStats",
    "dbHash",
    "killCursors",
    "convertToCapped",
    "compact",
    "reIndex",
    "enableProfiler",
    "createUser",
    "dropUser",
    "changePassword",
    "grantRole",
    "revokeRole",
    "viewUser",
];

fn view_hint() -> &'static str {
    trs!(USERS_NEEDS_VIEWUSER_VIEWROLE_BUILT_ROLE)
}

fn client(conn: &AnyConnection) -> DbResult<Client> {
    conn.document()?
        .mongo_client()
        .ok_or_else(|| DbError::unsupported(trs!(USERS_NOT_MONGODB_CONNECTION)))
}

pub(crate) async fn run(client: &Client, db: &str, cmd: Document) -> DbResult<Document> {
    tokio::time::timeout(TIMEOUT, client.database(db).run_command(cmd))
        .await
        .map_err(|_| DbError::query(trs!(USERS_SERVER_DIDNT_RESPOND_WITHIN_15_SECONDS)))?
        .map_err(map_err)
}

fn text(d: &Document, k: &str) -> String {
    d.get_str(k).map(str::to_owned).unwrap_or_default()
}

fn role_refs(d: &Document, k: &str) -> Vec<PrincipalKey> {
    d.get_array(k)
        .map(|a| {
            a.iter()
                .filter_map(|r| match r {
                    Bson::Document(r) => Some(PrincipalKey::in_db(text(r, "role"), text(r, "db"))),
                    Bson::String(s) => Some(PrincipalKey::in_db(s.clone(), "")),
                    _ => None,
                })
                .collect()
        })
        .unwrap_or_default()
}

/// A privilege document (`{resource: {db, collection}, actions: […]}`).
pub fn parse_privilege(d: &Document) -> MongoPrivilege {
    let res = d.get_document("resource").ok();
    let actions = d
        .get_array("actions")
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    MongoPrivilege {
        db: res.and_then(|r| r.get_str("db").ok().map(str::to_owned)),
        collection: res.and_then(|r| r.get_str("collection").ok().map(str::to_owned)),
        cluster: res.is_some_and(|r| r.get_bool("cluster").unwrap_or(false)),
        any_resource: res.is_some_and(|r| r.get_bool("anyResource").unwrap_or(false)),
        actions,
    }
}

pub fn privilege_doc(p: &MongoPrivilege) -> Document {
    let resource = if p.cluster {
        doc! { "cluster": true }
    } else if p.any_resource {
        doc! { "anyResource": true }
    } else {
        doc! { "db": p.db.clone().unwrap_or_default(), "collection": p.collection.clone().unwrap_or_default() }
    };
    doc! { "resource": resource, "actions": p.actions.clone() }
}

fn role_doc(k: &PrincipalKey) -> Document {
    doc! { "role": k.name.clone(), "db": k.db.clone().unwrap_or_else(|| "admin".into()) }
}

// ---- List ---------------------------------------------------------------------------------

pub async fn list(conn: &AnyConnection) -> DbResult<UserList> {
    let c = client(conn)?;
    let mut out = UserList {
        caps: Caps {
            roles: true,
            ..Default::default()
        },
        ..Default::default()
    };
    out.databases = conn.base().list_databases().await.unwrap_or_default();
    let status = run(
        &c,
        "admin",
        doc! { "connectionStatus": 1, "showPrivileges": true },
    )
    .await?;
    let auth = status.get_document("authInfo").ok();
    let me = auth
        .and_then(|a| a.get_array("authenticatedUsers").ok())
        .and_then(|a| a.first())
        .and_then(|u| u.as_document())
        .map(|u| PrincipalKey::in_db(text(u, "user"), text(u, "db")));
    out.caps.current_user = me
        .as_ref()
        .map(|k| format!("{}@{}", k.name, k.db.as_deref().unwrap_or("")));
    let my_actions: Vec<String> = auth
        .and_then(|a| a.get_array("authenticatedUserPrivileges").ok())
        .map(|ps| {
            ps.iter()
                .filter_map(|p| p.as_document())
                .flat_map(|p| parse_privilege(p).actions)
                .collect()
        })
        .unwrap_or_default();
    let no_auth = me.is_none();
    match run(&c, "admin", doc! { "usersInfo": { "forAllDBs": true } }).await {
        Ok(d) => {
            out.caps.can_view_all = true;
            for u in d.get_array("users").into_iter().flatten() {
                let Some(u) = u.as_document() else { continue };
                push_user(&mut out, u);
            }
        }
        Err(e) if super::denied(&e) => {
            out.notices.push(Notice::new(
                "users",
                trs!(USERS_CANT_SEE_USERS_ALL_DATABASES),
                view_hint(),
            ));
            if let Some(k) = &me {
                if let Ok(d) = run(
                    &c,
                    k.db.as_deref().unwrap_or("admin"),
                    doc! { "usersInfo": { "user": k.name.clone(), "db": k.db.clone().unwrap_or_default() } },
                )
                .await
                {
                    for u in d.get_array("users").into_iter().flatten() {
                        if let Some(u) = u.as_document() {
                            push_user(&mut out, u);
                        }
                    }
                }
            }
        }
        Err(e) => return Err(e),
    }
    // Custom roles of every database.
    for db in out.databases.clone() {
        match run(&c, &db, doc! { "rolesInfo": 1, "showPrivileges": true }).await {
            Ok(d) => {
                for r in d.get_array("roles").into_iter().flatten() {
                    let Some(r) = r.as_document() else { continue };
                    if r.get_bool("isBuiltin").unwrap_or(false) {
                        continue;
                    }
                    push_role(&mut out, r);
                }
            }
            Err(e) if super::denied(&e) => {
                if !out.notices.iter().any(|n| n.scope == "roles") {
                    out.notices.push(Notice::new(
                        "roles",
                        trs!(USERS_CANT_READ_CUSTOM_ROLES_SOME),
                        view_hint(),
                    ));
                }
            }
            Err(_) => {}
        }
    }
    out.principals.sort_by(|a, b| a.id.cmp(&b.id));
    let can = |a: &str| no_auth || my_actions.iter().any(|x| x == a);
    out.caps.can_manage = can("createUser") && can("grantRole");
    if !out.caps.can_manage {
        let m = tr!(
            USERS_CURRENT_USER_CURRENT_USER_LACKS,
            current_user = out.caps.current_user.as_deref().unwrap_or("?")
        );
        out.notices.push(Notice::new(
            "manage",
            m,
            trs!(USERS_NEEDS_BUILT_ROLE_USERADMINANYDATABASE_ALL),
        ));
        out.caps.missing =
            Some(trs!(USERS_BUILT_ROLE_USERADMINANYDATABASE_USERADMIN_DATABA).into());
    }
    Ok(out)
}

fn push_user(out: &mut UserList, u: &Document) {
    let key = PrincipalKey::in_db(text(u, "user"), text(u, "db"));
    let id = key.id();
    for r in role_refs(u, "roles") {
        out.memberships.push(Membership {
            role: r.id(),
            member: id.clone(),
            admin: false,
            inherit: Some(true),
            set: None,
            default_role: None,
        });
    }
    let custom = u
        .get_document("customData")
        .ok()
        .filter(|d| !d.is_empty())
        .map(doc_text);
    out.principals.push(Principal {
        id,
        key,
        kind: PrincipalKind::User,
        attrs: Attrs {
            mechanisms: u.get_array("mechanisms").ok().map(|a| {
                a.iter()
                    .filter_map(|m| m.as_str().map(str::to_owned))
                    .collect()
            }),
            custom_data: custom,
            ..Default::default()
        },
        system: false,
        comment: None,
        privileges: Vec::new(),
    });
}

fn push_role(out: &mut UserList, r: &Document) {
    let key = PrincipalKey::in_db(text(r, "role"), text(r, "db"));
    let id = key.id();
    if out.principals.iter().any(|p| p.id == id) {
        return;
    }
    for parent in role_refs(r, "roles") {
        out.memberships.push(Membership {
            role: parent.id(),
            member: id.clone(),
            admin: false,
            inherit: Some(true),
            set: None,
            default_role: None,
        });
    }
    out.principals.push(Principal {
        id,
        key,
        kind: PrincipalKind::Role,
        attrs: Attrs::default(),
        system: false,
        comment: None,
        privileges: r
            .get_array("privileges")
            .map(|a| {
                a.iter()
                    .filter_map(|p| p.as_document())
                    .map(parse_privilege)
                    .collect()
            })
            .unwrap_or_default(),
    });
}

// ---- Matrix ---------------------------------------------------------------------------------

/// Rows: one per database (plus the cluster-wide row); columns: roles. A cell is a role in
/// that database granted to the user / role.
pub fn catalog(list: &UserList) -> ObjectCatalog {
    let mut cat = ObjectCatalog::default();
    let mut dbs = list.databases.clone();
    for m in &list.memberships {
        if let Some((db, _)) = m.role.split_once('.') {
            if !db.is_empty() && !dbs.iter().any(|d| d == db) {
                dbs.push(db.to_owned());
            }
        }
    }
    if !dbs.iter().any(|d| d == "admin") {
        dbs.push("admin".into());
    }
    dbs.sort();
    let custom_in = |db: &str| -> Vec<String> {
        list.principals
            .iter()
            .filter(|p| p.kind == PrincipalKind::Role && p.key.db.as_deref() == Some(db))
            .map(|p| p.key.name.clone())
            .collect()
    };
    let acl_for = |db: &str, admin_only: bool| -> Vec<AclEntry> {
        let mut by: std::collections::BTreeMap<String, Vec<String>> = Default::default();
        for m in &list.memberships {
            let Some((rdb, role)) = m.role.split_once('.') else {
                continue;
            };
            if rdb != db {
                continue;
            }
            let is_admin_role = ADMIN_ROLES.contains(&role);
            if is_admin_role != admin_only {
                continue;
            }
            by.entry(m.member.clone())
                .or_default()
                .push(role.to_owned());
        }
        by.into_iter()
            .map(|(grantee, privs)| AclEntry {
                grantee,
                privs,
                grantable: Vec::new(),
            })
            .collect()
    };
    cat.objects.push(DbObject {
        obj: ObjectRef {
            kind: Some(ObjKind::Global),
            database: Some("admin".into()),
            name: Some("admin".into()),
            ..Default::default()
        },
        acl: acl_for("admin", true),
        ..Default::default()
    });
    let mut custom_all: Vec<String> = Vec::new();
    for db in &dbs {
        for r in custom_in(db) {
            if !custom_all.contains(&r) {
                custom_all.push(r);
            }
        }
        cat.objects.push(DbObject {
            obj: ObjectRef {
                kind: Some(ObjKind::Database),
                database: Some(db.clone()),
                name: Some(db.clone()),
                ..Default::default()
            },
            acl: acl_for(db, false),
            ..Default::default()
        });
    }
    let mut db_cols: Vec<String> = DB_ROLES.iter().map(|s| (*s).to_owned()).collect();
    db_cols.extend(custom_all);
    cat.columns = vec![
        KindColumns {
            kind: ObjKind::Global,
            privileges: ADMIN_ROLES.iter().map(|s| (*s).to_owned()).collect(),
            grant_option: GrantOption::None,
        },
        KindColumns {
            kind: ObjKind::Database,
            privileges: db_cols,
            grant_option: GrantOption::None,
        },
        KindColumns {
            kind: ObjKind::Collection,
            privileges: ACTIONS.iter().map(|s| (*s).to_owned()).collect(),
            grant_option: GrantOption::None,
        },
    ];
    cat
}

// ---- Effective ----------------------------------------------------------------------------

fn resource_ref(p: &MongoPrivilege) -> ObjectRef {
    if p.cluster || p.any_resource {
        return ObjectRef {
            kind: Some(ObjKind::Global),
            name: Some(if p.cluster { "cluster" } else { "anyResource" }.into()),
            ..Default::default()
        };
    }
    let db = p.db.clone().unwrap_or_default();
    let coll = p.collection.clone().unwrap_or_default();
    if coll.is_empty() {
        ObjectRef {
            kind: Some(ObjKind::Database),
            database: Some(db.clone()),
            name: Some(if db.is_empty() {
                trs!(USERS_ALL_DATABASES).into()
            } else {
                db
            }),
            ..Default::default()
        }
    } else {
        ObjectRef {
            kind: Some(ObjKind::Collection),
            database: Some(if db.is_empty() {
                trs!(USERS_ALL_DATABASES).into()
            } else {
                db
            }),
            name: Some(coll),
            ..Default::default()
        }
    }
}

pub async fn effective(
    conn: &AnyConnection,
    list: &UserList,
    principal: &str,
) -> DbResult<Effective> {
    let c = client(conn)?;
    let mut eff = Effective {
        principal: principal.to_owned(),
        ..Default::default()
    };
    let Some(p) = list.principals.iter().find(|p| p.id == principal) else {
        return Ok(eff);
    };
    let db = p.key.db.clone().unwrap_or_else(|| "admin".into());
    let info = if p.kind == PrincipalKind::User {
        run(
            &c,
            &db,
            doc! { "usersInfo": { "user": p.key.name.clone(), "db": db.clone() }, "showPrivileges": true },
        )
        .await
    } else {
        run(
            &c,
            &db,
            doc! { "rolesInfo": { "role": p.key.name.clone(), "db": db.clone() }, "showPrivileges": true },
        )
        .await
    };
    let info = match info {
        Ok(d) => d,
        Err(e) if super::denied(&e) => {
            eff.notices.push(Notice::new(
                "effective",
                trs!(USERS_CANT_READ_USERS_PRIVILEGES),
                view_hint(),
            ));
            return Ok(eff);
        }
        Err(e) => return Err(e),
    };
    let entry = info
        .get_array(if p.kind == PrincipalKind::User {
            "users"
        } else {
            "roles"
        })
        .ok()
        .and_then(|a| a.first())
        .and_then(|d| d.as_document())
        .cloned()
        .unwrap_or_default();
    let mut shown = entry.clone();
    shown.remove("credentials");
    eff.raw = Some(pretty(&shown));
    eff.raw_label = Some(
        if p.kind == PrincipalKind::User {
            "usersInfo"
        } else {
            "rolesInfo"
        }
        .into(),
    );
    let mut all_roles = role_refs(&entry, "inheritedRoles");
    if all_roles.is_empty() {
        all_roles = role_refs(&entry, "roles");
    }
    if all_roles.is_empty() && p.kind == PrincipalKind::User {
        eff.notes.push(trs!(USERS_NO_ROLES_ALL_CAN_DO).into());
        return Ok(eff);
    }
    let roles_arr: Vec<Bson> = all_roles
        .iter()
        .map(|r| Bson::Document(role_doc(r)))
        .collect();
    let detail = run(
        &c,
        "admin",
        doc! { "rolesInfo": roles_arr, "showPrivileges": true, "showBuiltinRoles": true },
    )
    .await?;
    // member → role edges among the roles (and from the principal itself).
    let mut edges: Vec<(String, String, bool)> = role_refs(&entry, "roles")
        .into_iter()
        .map(|r| (principal.to_owned(), r.id(), true))
        .collect();
    let mut own: Vec<(String, Vec<MongoPrivilege>)> = Vec::new();
    for r in detail.get_array("roles").into_iter().flatten() {
        let Some(r) = r.as_document() else { continue };
        let id = PrincipalKey::in_db(text(r, "role"), text(r, "db")).id();
        for parent in role_refs(r, "roles") {
            edges.push((id.clone(), parent.id(), true));
        }
        let privs = r
            .get_array("privileges")
            .map(|a| {
                a.iter()
                    .filter_map(|x| x.as_document())
                    .map(parse_privilege)
                    .collect()
            })
            .unwrap_or_default();
        own.push((id, privs));
    }
    let reach = reachable(principal, &edges);
    let mut raw: Vec<(ObjectRef, String, Via)> = Vec::new();
    if p.kind == PrincipalKind::Role {
        for priv_ in &p.privileges {
            for a in &priv_.actions {
                raw.push((
                    resource_ref(priv_),
                    a.clone(),
                    Via {
                        kind: ViaKind::Direct,
                        role: None,
                        path: vec![],
                        active: true,
                        grantable: false,
                    },
                ));
            }
        }
    }
    for (role, privs) in &own {
        let Some((_, path, _)) = reach.iter().find(|r| &r.0 == role) else {
            continue;
        };
        let builtin = {
            let name = role.split_once('.').map(|x| x.1).unwrap_or(role);
            DB_ROLES.contains(&name) || ADMIN_ROLES.contains(&name)
        };
        for priv_ in privs {
            for a in &priv_.actions {
                raw.push((
                    resource_ref(priv_),
                    a.clone(),
                    Via {
                        kind: if builtin {
                            ViaKind::Predefined
                        } else {
                            ViaKind::Role
                        },
                        role: Some(role.clone()),
                        path: path.clone(),
                        active: true,
                        grantable: false,
                    },
                ));
            }
        }
    }
    eff.rows = group_effective(raw);
    Ok(eff)
}

fn pretty(d: &Document) -> String {
    let v: serde_json::Value = serde_json::from_str(&doc_text(d)).unwrap_or_default();
    serde_json::to_string_pretty(&v).unwrap_or_default()
}

// ---- Commands -------------------------------------------------------------------------------

fn shell(db: &str, cmd: &Document) -> String {
    format!(
        "db.getSiblingDB({}).runCommand({})",
        serde_json::to_string(db).unwrap_or_default(),
        doc_text(cmd)
    )
}

pub fn plan(changes: &[Change], secrets: &[String]) -> Plan {
    let mut plan = Plan::default();
    let mk = |db: String, cmd: Document, danger: Option<String>| Stmt {
        text: super::masked(DbKind::Mongodb, &shell(&db, &cmd), secrets),
        body: Body::Mongo { db, cmd },
        database: None,
        danger,
    };
    let db_of = |k: &PrincipalKey| {
        k.db.clone()
            .filter(|d| !d.is_empty())
            .unwrap_or_else(|| "admin".into())
    };
    let (mut first, mut grants, mut drops) = (Vec::new(), Vec::new(), Vec::new());
    for c in changes {
        let r: DbResult<()> = (|| {
            match c {
                Change::Create {
                    key,
                    role,
                    attrs,
                    password,
                    roles,
                    privileges,
                } => {
                    if key.name.trim().is_empty() {
                        return Err(DbError::config(trs!(USERS_NAME_CANT_EMPTY)));
                    }
                    let roles: Vec<Bson> =
                        roles.iter().map(|r| Bson::Document(role_doc(r))).collect();
                    if *role {
                        let privs: Vec<Bson> = privileges
                            .iter()
                            .map(|p| Bson::Document(privilege_doc(p)))
                            .collect();
                        first.push(mk(
                            db_of(key),
                            doc! { "createRole": key.name.clone(), "privileges": privs, "roles": roles },
                            None,
                        ));
                    } else {
                        let Some(pw) = password.as_deref().filter(|p| !p.is_empty()) else {
                            return Err(DbError::config(tr!(
                                USERS_NEW_USER_NAME_NEEDS_PASSWORD,
                                name = key.name
                            )));
                        };
                        let mut cmd =
                            doc! { "createUser": key.name.clone(), "pwd": pw, "roles": roles };
                        if let Some(m) = attrs.mechanisms.as_ref().filter(|m| !m.is_empty()) {
                            cmd.insert("mechanisms", m.clone());
                        }
                        if let Some(cd) = attrs
                            .custom_data
                            .as_deref()
                            .filter(|s| !s.trim().is_empty())
                        {
                            cmd.insert("customData", custom_data(cd)?);
                        }
                        first.push(mk(db_of(key), cmd, None));
                    }
                }
                Change::Alter { key, attrs } => {
                    let mut cmd = doc! { "updateUser": key.name.clone() };
                    if let Some(cd) = &attrs.custom_data {
                        cmd.insert(
                            "customData",
                            if cd.trim().is_empty() {
                                Document::new()
                            } else {
                                custom_data(cd)?
                            },
                        );
                    }
                    if attrs.mechanisms.is_some() {
                        return Err(DbError::config(trs!(
                            USERS_AUTHENTICATION_MECHANISM_CAN_ONLY_SET
                        )));
                    }
                    if cmd.len() > 1 {
                        first.push(mk(db_of(key), cmd, None));
                    }
                }
                Change::Password { key, password } => {
                    let Some(pw) = password.as_deref().filter(|p| !p.is_empty()) else {
                        return Err(DbError::config(trs!(USERS_MONGODB_USERS_CANT_DROP_THEIR)));
                    };
                    first.push(mk(
                        db_of(key),
                        doc! { "updateUser": key.name.clone(), "pwd": pw },
                        None,
                    ));
                }
                Change::Drop { key, role, .. } => {
                    let (cmd, what) = if *role {
                        (doc! { "dropRole": key.name.clone() }, trs!(USERS_ROLE))
                    } else {
                        (doc! { "dropUser": key.name.clone() }, trs!(USERS_USER))
                    };
                    drops.push(mk(
                        db_of(key),
                        cmd,
                        Some(tr!(USERS_DELETE_WHAT_KEY, what, key = key.id())),
                    ));
                }
                Change::GrantRole {
                    key, role, to_role, ..
                } => {
                    let verb = if *to_role {
                        "grantRolesToRole"
                    } else {
                        "grantRolesToUser"
                    };
                    grants.push(mk(
                        db_of(key),
                        verb_doc(
                            verb,
                            &key.name,
                            "roles",
                            vec![Bson::Document(role_doc(role))],
                        ),
                        None,
                    ));
                }
                Change::RevokeRole { key, role, to_role } => {
                    let verb = if *to_role {
                        "revokeRolesFromRole"
                    } else {
                        "revokeRolesFromUser"
                    };
                    grants.push(mk(
                        db_of(key),
                        verb_doc(
                            verb,
                            &key.name,
                            "roles",
                            vec![Bson::Document(role_doc(role))],
                        ),
                        None,
                    ));
                }
                Change::RolePrivileges {
                    key,
                    grant,
                    privileges,
                } => {
                    if privileges.is_empty() {
                        return Ok(());
                    }
                    let verb = if *grant {
                        "grantPrivilegesToRole"
                    } else {
                        "revokePrivilegesFromRole"
                    };
                    let privs: Vec<Bson> = privileges
                        .iter()
                        .map(|p| Bson::Document(privilege_doc(p)))
                        .collect();
                    grants.push(mk(
                        db_of(key),
                        verb_doc(verb, &key.name, "privileges", privs),
                        None,
                    ));
                }
                Change::Rename { .. } => {
                    return Err(DbError::unsupported(trs!(USERS_MONGODB_USERS_CANT_RENAMED)))
                }
                _ => return Err(DbError::unsupported(trs!(USERS_MONGODB_HAS_NO_SUCH_CHANGE))),
            }
            Ok(())
        })();
        if let Err(e) = r {
            plan.errors.push(e.message);
        }
    }
    plan.stmts = first;
    plan.stmts.extend(grants);
    plan.stmts.extend(drops);
    if !plan.stmts.is_empty() {
        plan.warnings
            .push(trs!(USERS_MONGODB_USER_COMMANDS_RUN_ONE).into());
    }
    plan
}

fn verb_doc(verb: &str, name: &str, field: &str, list: Vec<Bson>) -> Document {
    let mut d = Document::new();
    d.insert(verb, name);
    d.insert(field, list);
    d
}

fn custom_data(text: &str) -> DbResult<Document> {
    let v: serde_json::Value = serde_json::from_str(text)
        .map_err(|e| DbError::config(tr!(USERS_CUSTOMDATA_ISNT_JSON_E, e)))?;
    match Bson::try_from(v) {
        Ok(Bson::Document(d)) => Ok(d),
        _ => Err(DbError::config(trs!(USERS_CUSTOMDATA_MUST_JSON_OBJECT))),
    }
}

pub async fn exec(conn: &AnyConnection, db: &str, cmd: Document) -> DbResult<()> {
    let c = client(conn)?;
    run(&c, db, cmd).await.map(|_| ())
}

pub fn drop_check(list: &UserList, key: &PrincipalKey, role: bool) -> DropCheck {
    let mut check = DropCheck::default();
    let id = key.id();
    if role {
        let members: Vec<&str> = list
            .memberships
            .iter()
            .filter(|m| m.role == id)
            .map(|m| m.member.as_str())
            .collect();
        if members.is_empty() {
            check.facts.push(trs!(USERS_NO_USERS_ROLES_USE).into());
        } else {
            check.facts.push(tr!(
                USERS_MEMBERS_COUNT_ROLES_MEMBERS_WILL,
                members_count = members.len(),
                members = members.join(trs!(USERS_ENUM_SEP))
            ));
        }
    } else {
        check
            .facts
            .push(trs!(USERS_USER_DELETED_ALONG_ROLE_GRANTS).into());
    }
    let current = list.caps.current_user.as_deref();
    check.is_current =
        current == Some(&format!("{}@{}", key.name, key.db.as_deref().unwrap_or("")));
    check
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commands_are_masked_shell_text() {
        let changes = vec![
            Change::Create {
                key: PrincipalKey::in_db("app", "shop"),
                role: false,
                attrs: Attrs {
                    custom_data: Some(r#"{"team":"ops"}"#.into()),
                    ..Default::default()
                },
                password: Some("p@ss w0rd".into()),
                roles: vec![PrincipalKey::in_db("readWrite", "shop")],
                privileges: vec![],
            },
            Change::Create {
                key: PrincipalKey::in_db("reporting", "shop"),
                role: true,
                attrs: Attrs::default(),
                password: None,
                roles: vec![],
                privileges: vec![MongoPrivilege {
                    db: Some("shop".into()),
                    collection: Some("orders".into()),
                    actions: vec!["find".into()],
                    ..Default::default()
                }],
            },
            Change::GrantRole {
                key: PrincipalKey::in_db("app", "shop"),
                role: PrincipalKey::in_db("reporting", "shop"),
                admin: false,
                to_role: false,
            },
            Change::Password {
                key: PrincipalKey::in_db("app", "shop"),
                password: Some("second-pw".into()),
            },
            Change::Drop {
                key: PrincipalKey::in_db("old", "admin"),
                role: false,
                reassign_to: None,
                drop_owned: false,
            },
        ];
        let p = plan(&changes, &super::super::passwords(&changes));
        assert!(p.errors.is_empty(), "{:?}", p.errors);
        let t: Vec<&str> = p.stmts.iter().map(|s| s.text.as_str()).collect();
        assert_eq!(
            t[0],
            r#"db.getSiblingDB("shop").runCommand({"createUser":"app","pwd":"***","roles":[{"role":"readWrite","db":"shop"}],"customData":{"team":"ops"}})"#
        );
        assert!(t[1].starts_with(r#"db.getSiblingDB("shop").runCommand({"createRole":"reporting","privileges":[{"resource":{"db":"shop","collection":"orders"},"actions":["find"]}]"#));
        assert_eq!(
            t[2],
            r#"db.getSiblingDB("shop").runCommand({"updateUser":"app","pwd":"***"})"#
        );
        assert!(t[3].contains("grantRolesToUser"));
        assert!(t[4].contains("dropUser") && p.stmts[4].danger.is_some());
        for s in &p.stmts {
            assert!(!s.text.contains("p@ss") && !s.text.contains("second-pw"));
        }
        let Body::Mongo { cmd, .. } = &p.stmts[0].body else {
            panic!()
        };
        assert_eq!(cmd.get_str("pwd").unwrap(), "p@ss w0rd");
        // A new user needs a password.
        let p = plan(
            &[Change::Create {
                key: PrincipalKey::in_db("x", "admin"),
                role: false,
                attrs: Attrs::default(),
                password: None,
                roles: vec![],
                privileges: vec![],
            }],
            &[],
        );
        assert_eq!(p.errors.len(), 1);
    }

    #[test]
    fn matrix_rows_are_databases_and_columns_roles() {
        let user = |name: &str| Principal {
            id: PrincipalKey::in_db(name, "admin").id(),
            key: PrincipalKey::in_db(name, "admin"),
            kind: PrincipalKind::User,
            attrs: Attrs::default(),
            system: false,
            comment: None,
            privileges: vec![],
        };
        let mut role = user("reporting");
        role.key = PrincipalKey::in_db("reporting", "shop");
        role.id = role.key.id();
        role.kind = PrincipalKind::Role;
        let m = |role: &str, member: &str| Membership {
            role: role.into(),
            member: member.into(),
            admin: false,
            inherit: Some(true),
            set: None,
            default_role: None,
        };
        let list = UserList {
            principals: vec![user("app"), role],
            memberships: vec![
                m("shop.readWrite", "admin.app"),
                m("admin.clusterMonitor", "admin.app"),
                m("shop.reporting", "admin.app"),
            ],
            databases: vec!["shop".into()],
            ..Default::default()
        };
        let cat = catalog(&list);
        let names: Vec<_> = cat
            .objects
            .iter()
            .map(|o| (o.obj.kind(), o.obj.name.clone().unwrap()))
            .collect();
        assert_eq!(
            names,
            vec![
                (ObjKind::Global, "admin".to_owned()),
                (ObjKind::Database, "admin".to_owned()),
                (ObjKind::Database, "shop".to_owned())
            ]
        );
        assert_eq!(cat.objects[0].acl[0].privs, vec!["clusterMonitor"]);
        assert_eq!(cat.objects[2].acl[0].privs, vec!["readWrite", "reporting"]);
        assert!(cat.columns[1].privileges.contains(&"reporting".to_owned()));
    }
}
