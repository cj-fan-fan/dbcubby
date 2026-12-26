//! MySQL accounts (`user@host`) and 8.0 roles, read from the grant tables of the `mysql`
//! schema (`user`, `global_grants`, `db`, `tables_priv`, `columns_priv`, `procs_priv`,
//! `role_edges`, `default_roles`). The password hash column is never selected. Without
//! SELECT on `mysql` only the current account is shown, with a notice that says so.

use std::collections::HashMap;

use super::{
    group_effective, order_privs, reachable, AclEntry, Attrs, Body, Caps, Change, ColumnAcl,
    DbObject, DropCheck, Effective, GrantOption, KindColumns, Membership, Notice, ObjKind,
    ObjectCatalog, ObjectRef, Plan, Principal, PrincipalKey, PrincipalKind, Stmt, UserList, Via,
    ViaKind, MAX_OBJECTS,
};
use crate::drivers::{quote_ident, DbKind, RelationalConnection};
use crate::error::{DbError, DbResult};
use crate::server_status::{query, Cols};
use crate::transfer::sqlgen::string_literal;
use crate::value::QueryResult;

const K: DbKind = DbKind::Mysql;

/// `mysql.user` / `mysql.db` column → privilege.
const PRIV_COLUMNS: [(&str, &str); 31] = [
    ("Select_priv", "SELECT"),
    ("Insert_priv", "INSERT"),
    ("Update_priv", "UPDATE"),
    ("Delete_priv", "DELETE"),
    ("Create_priv", "CREATE"),
    ("Drop_priv", "DROP"),
    ("Reload_priv", "RELOAD"),
    ("Shutdown_priv", "SHUTDOWN"),
    ("Process_priv", "PROCESS"),
    ("File_priv", "FILE"),
    ("Grant_priv", "GRANT OPTION"),
    ("References_priv", "REFERENCES"),
    ("Index_priv", "INDEX"),
    ("Alter_priv", "ALTER"),
    ("Show_db_priv", "SHOW DATABASES"),
    ("Super_priv", "SUPER"),
    ("Create_tmp_table_priv", "CREATE TEMPORARY TABLES"),
    ("Lock_tables_priv", "LOCK TABLES"),
    ("Execute_priv", "EXECUTE"),
    ("Repl_slave_priv", "REPLICATION SLAVE"),
    ("Repl_client_priv", "REPLICATION CLIENT"),
    ("Create_view_priv", "CREATE VIEW"),
    ("Show_view_priv", "SHOW VIEW"),
    ("Create_routine_priv", "CREATE ROUTINE"),
    ("Alter_routine_priv", "ALTER ROUTINE"),
    ("Create_user_priv", "CREATE USER"),
    ("Event_priv", "EVENT"),
    ("Trigger_priv", "TRIGGER"),
    ("Create_tablespace_priv", "CREATE TABLESPACE"),
    ("Create_role_priv", "CREATE ROLE"),
    ("Drop_role_priv", "DROP ROLE"),
];

pub const DATABASE_PRIVS: [&str; 19] = [
    "SELECT",
    "INSERT",
    "UPDATE",
    "DELETE",
    "CREATE",
    "DROP",
    "REFERENCES",
    "INDEX",
    "ALTER",
    "CREATE TEMPORARY TABLES",
    "LOCK TABLES",
    "EXECUTE",
    "CREATE VIEW",
    "SHOW VIEW",
    "CREATE ROUTINE",
    "ALTER ROUTINE",
    "EVENT",
    "TRIGGER",
    "GRANT OPTION",
];
pub const TABLE_PRIVS: [&str; 13] = [
    "SELECT",
    "INSERT",
    "UPDATE",
    "DELETE",
    "CREATE",
    "DROP",
    "REFERENCES",
    "INDEX",
    "ALTER",
    "CREATE VIEW",
    "SHOW VIEW",
    "TRIGGER",
    "GRANT OPTION",
];
pub const COLUMN_PRIVS: [&str; 4] = ["SELECT", "INSERT", "UPDATE", "REFERENCES"];
pub const ROUTINE_PRIVS: [&str; 3] = ["EXECUTE", "ALTER ROUTINE", "GRANT OPTION"];

fn mysql_hint() -> &'static str {
    trs!(USERS_NEEDS_SELECT_MYSQL_SYSTEM_DATABASE)
}

/// `'user'@'host'`.
pub fn account(k: &PrincipalKey) -> String {
    format!(
        "{}@{}",
        string_literal(K, &k.name),
        string_literal(K, k.host.as_deref().unwrap_or("%"))
    )
}

fn bq(s: &str) -> String {
    quote_ident(s, '`')
}

/// A SET column of the grant tables (`Select,Insert,Grant`) as privileges.
pub fn set_privs(set: &str) -> Vec<String> {
    set.split(',')
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .map(|p| {
            let up = p.to_ascii_uppercase();
            if up == "GRANT" {
                "GRANT OPTION".to_owned()
            } else {
                up
            }
        })
        .collect()
}

fn yes(c: &Cols, row: &[crate::value::Cell], name: &str) -> bool {
    matches!(c.text(row, name).as_deref(), Some("Y" | "y"))
}

/// The `*_priv` columns of a row that are `Y`.
fn priv_columns(r: &QueryResult, row: &[crate::value::Cell]) -> Vec<String> {
    let c = Cols::new(r);
    PRIV_COLUMNS
        .iter()
        .filter(|(col, _)| yes(&c, row, col))
        .map(|(_, p)| (*p).to_owned())
        .collect()
}

/// `GRANT OPTION` moved from the privileges to `grantable` (it applies to every privilege on
/// the object, and is shown as its own column).
fn entry(grantee: String, mut privs: Vec<String>) -> AclEntry {
    let grantable = if let Some(i) = privs.iter().position(|p| p == "GRANT OPTION") {
        privs.remove(i);
        privs.push("GRANT OPTION".into());
        privs.clone()
    } else {
        Vec::new()
    };
    AclEntry {
        grantee,
        privs,
        grantable,
    }
}

async fn version(conn: &dyn RelationalConnection) -> (i64, bool) {
    let v = conn.server_version().await.unwrap_or_default();
    let mariadb = v.to_ascii_lowercase().contains("mariadb");
    let mut parts = v
        .split(|c: char| !c.is_ascii_digit())
        .filter(|s| !s.is_empty());
    let n = |p: Option<&str>| p.and_then(|x| x.parse::<i64>().ok()).unwrap_or(0);
    let (a, b, c) = (n(parts.next()), n(parts.next()), n(parts.next()));
    (a * 10000 + b * 100 + c, mariadb)
}

fn id_of(user: &str, host: &str) -> String {
    format!("{user}@{host}")
}

// ---- List ---------------------------------------------------------------------------------

/// `CURRENT_USER()` (`name@host`).
pub async fn current_account(conn: &dyn RelationalConnection) -> Option<String> {
    let me = query(conn, "SELECT CURRENT_USER() AS u").await.ok()?;
    me.rows.first().and_then(|r| Cols::new(&me).text(r, "u"))
}

pub async fn list(conn: &dyn RelationalConnection) -> DbResult<UserList> {
    let (v, _) = version(conn).await;
    let roles_supported = v >= 80000;
    let me = query(conn, "SELECT CURRENT_USER() AS u").await?;
    let current = me
        .rows
        .first()
        .and_then(|r| Cols::new(&me).text(r, "u"))
        .unwrap_or_default();
    let mut out = UserList {
        caps: Caps {
            current_user: Some(current.clone()),
            roles: roles_supported,
            ..Default::default()
        },
        ..Default::default()
    };
    let dbs = query(conn, "SHOW DATABASES").await?;
    out.databases = dbs
        .rows
        .iter()
        .filter_map(|r| match r.first() {
            Some(crate::value::Cell::Text(s)) => Some(s.clone()),
            _ => None,
        })
        .collect();

    let users = query(
        conn,
        "SELECT User, Host, plugin, account_locked, password_expired, password_lifetime, max_questions, \
                max_updates, max_connections, max_user_connections, CAST(password_last_changed AS CHAR) AS changed, \
                (authentication_string = '' OR authentication_string IS NULL) AS no_password \
         FROM mysql.user ORDER BY User, Host",
    )
    .await;
    let users = match users {
        Ok(u) => u,
        Err(e) if super::denied(&e) => {
            out.notices.push(Notice::new(
                "users",
                tr!(USERS_CURRENT_ACCOUNT_CURRENT_CANT_SEE, current),
                mysql_hint(),
            ));
            let (name, host) = split_account(&current);
            let key = PrincipalKey::at_host(&name, &host);
            out.principals.push(Principal {
                id: key.id(),
                key,
                kind: PrincipalKind::User,
                attrs: Attrs::default(),
                system: false,
                comment: None,
                privileges: Vec::new(),
            });
            out.caps.missing = Some(trs!(USERS_GLOBAL_CREATE_USER_PRIVILEGE_PLUS).into());
            return Ok(out);
        }
        Err(e) => return Err(e),
    };
    out.caps.can_view_all = true;
    let c = Cols::new(&users);
    let mut edges_from: std::collections::HashSet<String> = std::collections::HashSet::new();
    if roles_supported {
        if let Ok(edges) = query(
            conn,
            "SELECT FROM_USER, FROM_HOST, TO_USER, TO_HOST, WITH_ADMIN_OPTION FROM mysql.role_edges ORDER BY 1, 2, 3, 4",
        )
        .await
        {
            let defaults = query(
                conn,
                "SELECT USER, HOST, DEFAULT_ROLE_USER, DEFAULT_ROLE_HOST FROM mysql.default_roles",
            )
            .await
            .ok();
            let mut default_set = std::collections::HashSet::new();
            if let Some(d) = &defaults {
                let dc = Cols::new(d);
                for r in &d.rows {
                    default_set.insert((
                        id_of(&dc.text(r, "USER").unwrap_or_default(), &dc.text(r, "HOST").unwrap_or_default()),
                        id_of(
                            &dc.text(r, "DEFAULT_ROLE_USER").unwrap_or_default(),
                            &dc.text(r, "DEFAULT_ROLE_HOST").unwrap_or_default(),
                        ),
                    ));
                }
            }
            let ec = Cols::new(&edges);
            for r in &edges.rows {
                let role = id_of(
                    &ec.text(r, "FROM_USER").unwrap_or_default(),
                    &ec.text(r, "FROM_HOST").unwrap_or_default(),
                );
                let member = id_of(
                    &ec.text(r, "TO_USER").unwrap_or_default(),
                    &ec.text(r, "TO_HOST").unwrap_or_default(),
                );
                edges_from.insert(role.clone());
                out.memberships.push(Membership {
                    default_role: Some(default_set.contains(&(member.clone(), role.clone()))),
                    admin: matches!(ec.text(r, "WITH_ADMIN_OPTION").as_deref(), Some("Y")),
                    role,
                    member,
                    inherit: None,
                    set: None,
                });
            }
        }
    }
    for row in &users.rows {
        let name = c.text(row, "User").unwrap_or_default();
        let host = c.text(row, "Host").unwrap_or_default();
        let key = PrincipalKey::at_host(&name, &host);
        let locked = yes(&c, row, "account_locked");
        let no_password = c.bool(row, "no_password");
        let id = key.id();
        // A role is an account that is locked, has no password and is (or can be) granted.
        let is_role =
            roles_supported && locked && no_password && (edges_from.contains(&id) || host == "%");
        let system = name.starts_with("mysql.");
        out.principals.push(Principal {
            id,
            key,
            kind: if is_role {
                PrincipalKind::Role
            } else {
                PrincipalKind::User
            },
            attrs: Attrs {
                plugin: c.some(row, "plugin"),
                locked: Some(locked),
                password_expired: Some(yes(&c, row, "password_expired")),
                password_lifetime: Some(c.i64(row, "password_lifetime").unwrap_or(-1)),
                max_queries: c.i64(row, "max_questions"),
                max_updates: c.i64(row, "max_updates"),
                max_connections: c.i64(row, "max_connections"),
                max_user_connections: c.i64(row, "max_user_connections"),
                password_changed: c.some(row, "changed"),
                ..Default::default()
            },
            system,
            comment: system.then(|| trs!(USERS_MYSQL_INTERNAL_ACCOUNT).to_owned()),
            privileges: Vec::new(),
        });
    }
    // CREATE USER (global) is what creating, changing and dropping accounts needs.
    let privs = query(
        conn,
        "SELECT PRIVILEGE_TYPE FROM information_schema.USER_PRIVILEGES WHERE GRANTEE = CONCAT('''', SUBSTRING_INDEX(CURRENT_USER(), '@', 1), '''@''', SUBSTRING_INDEX(CURRENT_USER(), '@', -1), '''')",
    )
    .await
    .ok();
    out.caps.can_manage = privs.as_ref().is_some_and(|r| {
        r.rows
            .iter()
            .any(|row| Cols::new(r).text(row, "PRIVILEGE_TYPE").as_deref() == Some("CREATE USER"))
    });
    if !out.caps.can_manage {
        let m = tr!(USERS_CURRENT_ACCOUNT_CURRENT_LACKS_CREATE, current);
        out.notices.push(Notice::new(
            "manage",
            m,
            trs!(USERS_NEEDS_GLOBAL_CREATE_USER_PRIVILEGE),
        ));
        out.caps.missing = Some(trs!(USERS_GLOBAL_CREATE_USER_PRIVILEGE).into());
    }
    Ok(out)
}

fn split_account(s: &str) -> (String, String) {
    match s.rsplit_once('@') {
        Some((u, h)) => (u.to_owned(), h.to_owned()),
        None => (s.to_owned(), "%".to_owned()),
    }
}

// ---- Objects ------------------------------------------------------------------------------

struct Grants {
    global: HashMap<String, Vec<String>>,
    db: Vec<(String, String, Vec<String>)>,
    tables: Vec<(String, String, String, Vec<String>)>,
    columns: Vec<(String, String, String, String, Vec<String>)>,
    routines: Vec<(String, String, String, String, Vec<String>)>,
}

/// The grant tables, optionally only for some grantees and one database.
async fn grants(
    conn: &dyn RelationalConnection,
    v: i64,
    who: Option<&[String]>,
    database: Option<&str>,
) -> DbResult<Grants> {
    let users_filter = |user_col: &str, host_col: &str| match who {
        Some(list) if !list.is_empty() => format!(
            " AND CONCAT({user_col}, '@', {host_col}) IN ({})",
            list.iter()
                .map(|x| string_literal(K, x))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        Some(_) => " AND FALSE".into(),
        None => String::new(),
    };
    let db_filter = |col: &str| match database {
        Some(d) => format!(" AND {col} = {}", string_literal(K, d)),
        None => String::new(),
    };
    let cols: Vec<&str> = PRIV_COLUMNS
        .iter()
        .filter(|(c, _)| v >= 80000 || !c.contains("role"))
        .map(|(c, _)| *c)
        .collect();
    let mut g = Grants {
        global: HashMap::new(),
        db: Vec::new(),
        tables: Vec::new(),
        columns: Vec::new(),
        routines: Vec::new(),
    };
    let u = query(
        conn,
        &format!(
            "SELECT User, Host, {} FROM mysql.user WHERE TRUE{}",
            cols.join(", "),
            users_filter("User", "Host")
        ),
    )
    .await?;
    let c = Cols::new(&u);
    for row in &u.rows {
        let id = id_of(
            &c.text(row, "User").unwrap_or_default(),
            &c.text(row, "Host").unwrap_or_default(),
        );
        g.global.insert(id, priv_columns(&u, row));
    }
    if v >= 80000 {
        if let Ok(dynamic) = query(
            conn,
            &format!(
                "SELECT USER, HOST, PRIV, WITH_GRANT_OPTION FROM mysql.global_grants WHERE TRUE{}",
                users_filter("USER", "HOST")
            ),
        )
        .await
        {
            let c = Cols::new(&dynamic);
            for row in &dynamic.rows {
                let id = id_of(
                    &c.text(row, "USER").unwrap_or_default(),
                    &c.text(row, "HOST").unwrap_or_default(),
                );
                g.global
                    .entry(id)
                    .or_default()
                    .push(c.text(row, "PRIV").unwrap_or_default());
            }
        }
    }
    let d = query_all(
        conn,
        &format!(
            "SELECT * FROM mysql.db WHERE TRUE{}{}",
            users_filter("User", "Host"),
            db_filter("Db")
        ),
    )
    .await?;
    let c = Cols::new(&d);
    for row in &d.rows {
        g.db.push((
            id_of(
                &c.text(row, "User").unwrap_or_default(),
                &c.text(row, "Host").unwrap_or_default(),
            ),
            c.text(row, "Db").unwrap_or_default(),
            priv_columns(&d, row),
        ));
    }
    let t = query_all(
        conn,
        &format!(
            "SELECT User, Host, Db, Table_name, Table_priv FROM mysql.tables_priv WHERE TRUE{}{}",
            users_filter("User", "Host"),
            db_filter("Db")
        ),
    )
    .await?;
    let c = Cols::new(&t);
    for row in &t.rows {
        g.tables.push((
            id_of(
                &c.text(row, "User").unwrap_or_default(),
                &c.text(row, "Host").unwrap_or_default(),
            ),
            c.text(row, "Db").unwrap_or_default(),
            c.text(row, "Table_name").unwrap_or_default(),
            set_privs(&c.text(row, "Table_priv").unwrap_or_default()),
        ));
    }
    let col = query_all(
        conn,
        &format!(
            "SELECT User, Host, Db, Table_name, Column_name, Column_priv FROM mysql.columns_priv WHERE TRUE{}{}",
            users_filter("User", "Host"),
            db_filter("Db")
        ),
    )
    .await?;
    let c = Cols::new(&col);
    for row in &col.rows {
        g.columns.push((
            id_of(
                &c.text(row, "User").unwrap_or_default(),
                &c.text(row, "Host").unwrap_or_default(),
            ),
            c.text(row, "Db").unwrap_or_default(),
            c.text(row, "Table_name").unwrap_or_default(),
            c.text(row, "Column_name").unwrap_or_default(),
            set_privs(&c.text(row, "Column_priv").unwrap_or_default()),
        ));
    }
    let r = query_all(
        conn,
        &format!(
            "SELECT User, Host, Db, Routine_name, Routine_type, Proc_priv FROM mysql.procs_priv WHERE TRUE{}{}",
            users_filter("User", "Host"),
            db_filter("Db")
        ),
    )
    .await?;
    let c = Cols::new(&r);
    for row in &r.rows {
        g.routines.push((
            id_of(
                &c.text(row, "User").unwrap_or_default(),
                &c.text(row, "Host").unwrap_or_default(),
            ),
            c.text(row, "Db").unwrap_or_default(),
            c.text(row, "Routine_name").unwrap_or_default(),
            c.text(row, "Routine_type").unwrap_or_default(),
            set_privs(&c.text(row, "Proc_priv").unwrap_or_default()),
        ));
    }
    Ok(g)
}

async fn query_all(conn: &dyn RelationalConnection, sql: &str) -> DbResult<QueryResult> {
    let mut sets = conn.execute(sql, MAX_OBJECTS + 1).await?;
    if sets.is_empty() {
        return Err(DbError::internal(trs!(USERS_NO_RESULTS)));
    }
    Ok(sets.swap_remove(0))
}

/// Global privileges the server knows (`SHOW PRIVILEGES`, dynamic ones included).
async fn global_privs(conn: &dyn RelationalConnection) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    if let Ok(r) = query(conn, "SHOW PRIVILEGES").await {
        let c = Cols::new(&r);
        for row in &r.rows {
            let p = c
                .text(row, "Privilege")
                .unwrap_or_default()
                .to_ascii_uppercase();
            if p.is_empty() || p == "USAGE" || p == "PROXY" || p == "GRANT OPTION" {
                continue;
            }
            // `Create role` → `CREATE ROLE`; dynamic ones are upper case already.
            out.push(p);
        }
    }
    if out.is_empty() {
        out = PRIV_COLUMNS
            .iter()
            .map(|(_, p)| (*p).to_owned())
            .filter(|p| p != "GRANT OPTION")
            .collect();
    }
    out.push("GRANT OPTION".into());
    out
}

pub async fn catalog(
    conn: &dyn RelationalConnection,
    database: Option<&str>,
    all_databases: &[String],
) -> DbResult<ObjectCatalog> {
    let (v, _) = version(conn).await;
    let mut cat = ObjectCatalog {
        database: database.map(str::to_owned),
        ..Default::default()
    };
    let g = match grants(conn, v, None, database).await {
        Ok(g) => Some(g),
        Err(e) if super::denied(&e) => {
            cat.notices.push(Notice::new(
                "acl",
                trs!(USERS_CANT_READ_GRANT_TABLES_SO),
                mysql_hint(),
            ));
            None
        }
        Err(e) => return Err(e),
    };
    let global_acl: Vec<AclEntry> = g
        .as_ref()
        .map(|g| {
            let mut v: Vec<AclEntry> = g
                .global
                .iter()
                .filter(|(_, p)| !p.is_empty())
                .map(|(who, p)| entry(who.clone(), p.clone()))
                .collect();
            v.sort_by(|a, b| a.grantee.cmp(&b.grantee));
            v
        })
        .unwrap_or_default();
    cat.objects.push(DbObject {
        obj: ObjectRef {
            kind: Some(ObjKind::Global),
            name: Some("*.*".into()),
            ..Default::default()
        },
        acl: global_acl,
        ..Default::default()
    });
    // Databases: every existing one, plus patterns that only exist as grants (`app\_%`).
    let mut db_acl: HashMap<String, Vec<AclEntry>> = HashMap::new();
    if let Some(g) = &g {
        for (who, db, privs) in &g.db {
            if !privs.is_empty() {
                db_acl
                    .entry(db.clone())
                    .or_default()
                    .push(entry(who.clone(), privs.clone()));
            }
        }
    }
    let mut names: Vec<String> = all_databases.to_vec();
    for k in db_acl.keys() {
        if !names.contains(k) {
            names.push(k.clone());
        }
    }
    if let Some(d) = database {
        if !names.iter().any(|n| n == d) {
            names.push(d.to_owned());
        }
    }
    names.sort();
    for n in names {
        cat.objects.push(DbObject {
            obj: ObjectRef {
                kind: Some(ObjKind::Database),
                database: Some(n.clone()),
                name: Some(n.clone()),
                ..Default::default()
            },
            acl: db_acl.remove(&n).unwrap_or_default(),
            ..Default::default()
        });
    }
    if let Some(db) = database {
        let lit = string_literal(K, db);
        let tables = query_all(
            conn,
            &format!("SELECT TABLE_NAME, TABLE_TYPE FROM information_schema.TABLES WHERE TABLE_SCHEMA = {lit} ORDER BY TABLE_NAME"),
        )
        .await?;
        let c = Cols::new(&tables);
        let mut index: HashMap<String, usize> = HashMap::new();
        for row in &tables.rows {
            if cat.objects.len() >= MAX_OBJECTS {
                cat.truncated = true;
                break;
            }
            let name = c.text(row, "TABLE_NAME").unwrap_or_default();
            let kind = if c.text(row, "TABLE_TYPE").as_deref() == Some("VIEW") {
                ObjKind::View
            } else {
                ObjKind::Table
            };
            index.insert(name.clone(), cat.objects.len());
            cat.objects.push(DbObject {
                obj: ObjectRef {
                    kind: Some(kind),
                    database: Some(db.to_owned()),
                    name: Some(name),
                    ..Default::default()
                },
                ..Default::default()
            });
        }
        let routines = query_all(
            conn,
            &format!("SELECT ROUTINE_NAME, ROUTINE_TYPE FROM information_schema.ROUTINES WHERE ROUTINE_SCHEMA = {lit} ORDER BY ROUTINE_TYPE, ROUTINE_NAME"),
        )
        .await?;
        let c = Cols::new(&routines);
        let mut rindex: HashMap<(String, String), usize> = HashMap::new();
        for row in &routines.rows {
            let name = c.text(row, "ROUTINE_NAME").unwrap_or_default();
            let t = c.text(row, "ROUTINE_TYPE").unwrap_or_default();
            rindex.insert((t.clone(), name.clone()), cat.objects.len());
            cat.objects.push(DbObject {
                obj: ObjectRef {
                    kind: Some(if t == "PROCEDURE" {
                        ObjKind::Procedure
                    } else {
                        ObjKind::Function
                    }),
                    database: Some(db.to_owned()),
                    name: Some(name),
                    ..Default::default()
                },
                ..Default::default()
            });
        }
        if let Some(g) = &g {
            for (who, d, t, privs) in &g.tables {
                if d != db || privs.is_empty() {
                    continue;
                }
                let i = match index.get(t) {
                    Some(i) => *i,
                    None => {
                        // A grant on a table that does not exist (yet).
                        index.insert(t.clone(), cat.objects.len());
                        cat.objects.push(DbObject {
                            obj: ObjectRef {
                                kind: Some(ObjKind::Table),
                                database: Some(db.to_owned()),
                                name: Some(t.clone()),
                                ..Default::default()
                            },
                            ..Default::default()
                        });
                        cat.objects.len() - 1
                    }
                };
                cat.objects[i].acl.push(entry(who.clone(), privs.clone()));
            }
            for (who, d, t, column, privs) in &g.columns {
                if d != db {
                    continue;
                }
                if let Some(&i) = index.get(t) {
                    let cols = &mut cat.objects[i].columns;
                    let col = match cols.iter_mut().position(|c| &c.name == column) {
                        Some(p) => &mut cols[p],
                        None => {
                            cols.push(ColumnAcl {
                                name: column.clone(),
                                acl: Vec::new(),
                            });
                            cols.last_mut().unwrap()
                        }
                    };
                    col.acl.push(entry(who.clone(), privs.clone()));
                }
            }
            for (who, d, name, t, privs) in &g.routines {
                if d != db {
                    continue;
                }
                if let Some(&i) = rindex.get(&(t.clone(), name.clone())) {
                    cat.objects[i].acl.push(entry(who.clone(), privs.clone()));
                }
            }
        }
    }
    cat.columns = vec![
        KindColumns {
            kind: ObjKind::Global,
            privileges: global_privs(conn).await,
            grant_option: GrantOption::Column,
        },
        kind_cols(ObjKind::Database, &DATABASE_PRIVS),
        kind_cols(ObjKind::Table, &TABLE_PRIVS),
        kind_cols(ObjKind::View, &TABLE_PRIVS),
        kind_cols(ObjKind::Function, &ROUTINE_PRIVS),
        kind_cols(ObjKind::Procedure, &ROUTINE_PRIVS),
        KindColumns {
            kind: ObjKind::Column,
            privileges: COLUMN_PRIVS.iter().map(|s| (*s).to_owned()).collect(),
            grant_option: GrantOption::None,
        },
    ];
    Ok(cat)
}

fn kind_cols(kind: ObjKind, privs: &[&str]) -> KindColumns {
    KindColumns {
        kind,
        privileges: privs.iter().map(|s| (*s).to_owned()).collect(),
        grant_option: GrantOption::Column,
    }
}

pub async fn table_columns(
    conn: &dyn RelationalConnection,
    database: &str,
    table: &str,
) -> DbResult<Vec<String>> {
    let r = query(
        conn,
        &format!(
            "SELECT COLUMN_NAME FROM information_schema.COLUMNS WHERE TABLE_SCHEMA = {} AND TABLE_NAME = {} ORDER BY ORDINAL_POSITION",
            string_literal(K, database),
            string_literal(K, table)
        ),
    )
    .await?;
    let c = Cols::new(&r);
    Ok(r.rows
        .iter()
        .filter_map(|row| c.text(row, "COLUMN_NAME"))
        .collect())
}

// ---- Effective ----------------------------------------------------------------------------

pub async fn effective(
    conn: &dyn RelationalConnection,
    list: &UserList,
    principal: &str,
) -> DbResult<Effective> {
    let (v, _) = version(conn).await;
    let mut eff = Effective {
        principal: principal.to_owned(),
        ..Default::default()
    };
    let p = list.principals.iter().find(|p| p.id == principal);
    let key = p.map(|p| p.key.clone()).unwrap_or_else(|| {
        let (u, h) = split_account(principal);
        PrincipalKey::at_host(u, h)
    });
    let activate_all = query(conn, "SELECT @@activate_all_roles_on_login AS a")
        .await
        .ok()
        .and_then(|r| r.rows.first().and_then(|row| Cols::new(&r).text(row, "a")))
        .is_some_and(|a| a == "1");
    let edges: Vec<(String, String, bool)> = list
        .memberships
        .iter()
        .map(|m| {
            let inherits = if m.member == principal {
                activate_all || m.default_role == Some(true)
            } else {
                true
            };
            (m.member.clone(), m.role.clone(), inherits)
        })
        .collect();
    let roles = reachable(principal, &edges);
    if roles.iter().any(|r| !r.2) {
        eff.notes.push(if activate_all {
            String::new()
        } else {
            trs!(USERS_ROLES_ARENT_DEFAULT_ROLES_TAKE).into()
        });
        eff.notes.retain(|n| !n.is_empty());
    }
    let mut who: Vec<String> = vec![principal.to_owned()];
    who.extend(roles.iter().map(|r| r.0.clone()));
    let via_of = |grantee: &str| -> Option<Via> {
        if grantee == principal {
            return Some(Via {
                kind: ViaKind::Direct,
                role: None,
                path: vec![],
                active: true,
                grantable: false,
            });
        }
        roles
            .iter()
            .find(|r| r.0 == grantee)
            .map(|(r, path, active)| Via {
                kind: ViaKind::Role,
                role: Some(r.clone()),
                path: path.clone(),
                active: *active,
                grantable: false,
            })
    };
    let mut raw: Vec<(ObjectRef, String, Via)> = Vec::new();
    let mut push = |obj: ObjectRef, who: &str, privs: &[String]| {
        let Some(via) = via_of(who) else { return };
        let grant = privs.iter().any(|p| p == "GRANT OPTION");
        for p in privs {
            let mut v = via.clone();
            v.grantable = grant;
            raw.push((obj.clone(), p.clone(), v));
        }
    };
    match grants(conn, v, Some(&who), None).await {
        Ok(g) => {
            for (w, privs) in &g.global {
                push(
                    ObjectRef {
                        kind: Some(ObjKind::Global),
                        name: Some("*.*".into()),
                        ..Default::default()
                    },
                    w,
                    privs,
                );
            }
            for (w, db, privs) in &g.db {
                push(
                    ObjectRef {
                        kind: Some(ObjKind::Database),
                        database: Some(db.clone()),
                        name: Some(db.clone()),
                        ..Default::default()
                    },
                    w,
                    privs,
                );
            }
            for (w, db, t, privs) in &g.tables {
                push(
                    ObjectRef {
                        kind: Some(ObjKind::Table),
                        database: Some(db.clone()),
                        name: Some(t.clone()),
                        ..Default::default()
                    },
                    w,
                    privs,
                );
            }
            for (w, db, t, col, privs) in &g.columns {
                push(
                    ObjectRef {
                        kind: Some(ObjKind::Column),
                        database: Some(db.clone()),
                        name: Some(t.clone()),
                        detail: Some(col.clone()),
                        ..Default::default()
                    },
                    w,
                    privs,
                );
            }
            for (w, db, name, t, privs) in &g.routines {
                push(
                    ObjectRef {
                        kind: Some(if t == "PROCEDURE" {
                            ObjKind::Procedure
                        } else {
                            ObjKind::Function
                        }),
                        database: Some(db.clone()),
                        name: Some(name.clone()),
                        ..Default::default()
                    },
                    w,
                    privs,
                );
            }
        }
        Err(e) if super::denied(&e) => {
            eff.notices.push(Notice::new(
                "acl",
                trs!(USERS_CANT_READ_GRANT_TABLES_ONLY),
                mysql_hint(),
            ));
        }
        Err(e) => return Err(e),
    }
    eff.rows = group_effective(raw);
    if eff
        .rows
        .iter()
        .any(|r| r.object.kind() == ObjKind::Global && r.privilege != "USAGE")
    {
        eff.notes
            .push(trs!(USERS_GLOBAL_PRIVILEGES_APPLY_EVERY_DATABASE).into());
    }
    // The server's own words: SHOW GRANTS (with the roles that are active by default).
    let acct = account(&key);
    let mut raw_text = String::new();
    match query(conn, &format!("SHOW GRANTS FOR {acct}")).await {
        Ok(r) => {
            for row in &r.rows {
                if let Some(crate::value::Cell::Text(s)) = row.first() {
                    raw_text.push_str(s);
                    raw_text.push_str(";\n");
                }
            }
        }
        Err(e) => {
            eff.notices.push(Notice::new(
                "raw",
                tr!(USERS_SHOW_GRANTS_FAILED_MESSAGE, message = e.message),
                mysql_hint(),
            ));
        }
    }
    let active_roles: Vec<String> = roles
        .iter()
        .filter(|r| r.1.is_empty())
        .map(|r| {
            let (u, h) = split_account(&r.0);
            account(&PrincipalKey::at_host(u, h))
        })
        .collect();
    if !active_roles.is_empty() {
        if let Ok(r) = query(
            conn,
            &format!("SHOW GRANTS FOR {acct} USING {}", active_roles.join(", ")),
        )
        .await
        {
            raw_text.push_str(trs!(USERS_INCLUDING_ROLE_PRIVILEGES_USING));
            raw_text.push_str(&crate::sql_comment::inline(&active_roles.join(", ")));
            raw_text.push_str(trs!(USERS_PAREN_LINE_END));
            for row in &r.rows {
                if let Some(crate::value::Cell::Text(s)) = row.first() {
                    raw_text.push_str(s);
                    raw_text.push_str(";\n");
                }
            }
        }
    }
    if !raw_text.is_empty() {
        eff.raw = Some(raw_text.trim_end().to_owned());
        eff.raw_label = Some("SHOW GRANTS".into());
    }
    Ok(eff)
}

// ---- Statements -----------------------------------------------------------------------------

fn on_clause(o: &ObjectRef) -> DbResult<String> {
    let db = o.database.as_deref().unwrap_or("");
    let name = o.name.as_deref().unwrap_or("");
    Ok(match o.kind() {
        ObjKind::Global => "*.*".into(),
        ObjKind::Database => format!("{}.*", bq(if db.is_empty() { name } else { db })),
        ObjKind::Table | ObjKind::View | ObjKind::Column => format!("{}.{}", bq(db), bq(name)),
        ObjKind::Function => format!("FUNCTION {}.{}", bq(db), bq(name)),
        ObjKind::Procedure => format!("PROCEDURE {}.{}", bq(db), bq(name)),
        k => {
            return Err(DbError::config(tr!(
                USERS_MYSQL_CANT_GRANT_K,
                kind = format!("{:?}", k)
            )))
        }
    })
}

fn allowed(kind: ObjKind) -> Vec<&'static str> {
    match kind {
        ObjKind::Database => DATABASE_PRIVS.to_vec(),
        ObjKind::Table | ObjKind::View => TABLE_PRIVS.to_vec(),
        ObjKind::Column => COLUMN_PRIVS.to_vec(),
        ObjKind::Function | ObjKind::Procedure => ROUTINE_PRIVS.to_vec(),
        _ => Vec::new(),
    }
}

fn priv_list(kind: ObjKind, privs: &[String], columns: &[String]) -> DbResult<String> {
    let ok = allowed(kind);
    let mut out = Vec::new();
    for p in privs {
        let up = p.trim().to_ascii_uppercase();
        if up.is_empty()
            || up.contains(';')
            || up.contains('\'')
            || !up
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == ' ')
        {
            return Err(DbError::config(tr!(USERS_UNKNOWN_PRIVILEGE_P, p)));
        }
        if kind != ObjKind::Global && !ok.contains(&up.as_str()) {
            return Err(DbError::config(tr!(
                USERS_KIND_HAS_NO_UP_PRIVILEGE,
                kind = format!("{:?}", kind),
                up
            )));
        }
        out.push(up);
    }
    let out = order_privs(out, &ok);
    let cols = if columns.is_empty() {
        String::new()
    } else {
        format!(
            " ({})",
            columns.iter().map(|c| bq(c)).collect::<Vec<_>>().join(", ")
        )
    };
    Ok(out
        .iter()
        .map(|p| format!("{p}{cols}"))
        .collect::<Vec<_>>()
        .join(", "))
}

fn limits(a: &Attrs) -> Vec<String> {
    let mut v = Vec::new();
    for (val, name) in [
        (a.max_queries, "MAX_QUERIES_PER_HOUR"),
        (a.max_updates, "MAX_UPDATES_PER_HOUR"),
        (a.max_connections, "MAX_CONNECTIONS_PER_HOUR"),
        (a.max_user_connections, "MAX_USER_CONNECTIONS"),
    ] {
        if let Some(n) = val {
            v.push(format!("{name} {}", n.max(0)));
        }
    }
    v
}

fn expire(a: &Attrs) -> Option<String> {
    match a.password_lifetime {
        Some(n) if n < 0 => Some("PASSWORD EXPIRE DEFAULT".into()),
        Some(0) => Some("PASSWORD EXPIRE NEVER".into()),
        Some(n) => Some(format!("PASSWORD EXPIRE INTERVAL {n} DAY")),
        None => None,
    }
}

fn plugin_ok(p: &str) -> DbResult<&str> {
    if p.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') && !p.is_empty() {
        Ok(p)
    } else {
        Err(DbError::config(tr!(
            USERS_INVALID_AUTHENTICATION_PLUGIN_NAME_P,
            p
        )))
    }
}

/// `current`: the account the page is logged in as (`CURRENT_USER()`, `name@host`).
pub fn plan(changes: &[Change], secrets: &[String], current: Option<&str>) -> Plan {
    let mut plan = Plan::default();
    let mk = |sql: String, danger: Option<String>| Stmt {
        text: super::masked(K, &sql, secrets),
        body: Body::Sql(sql),
        database: None,
        danger,
    };
    // A plugin change goes with the new password (`IDENTIFIED WITH plugin BY`).
    let plugin_for = |key: &PrincipalKey| {
        changes.iter().find_map(|c| match c {
            Change::Alter { key: k, attrs } if k == key => attrs.plugin.clone(),
            _ => None,
        })
    };
    let has_password = |key: &PrincipalKey| {
        changes
            .iter()
            .any(|c| matches!(c, Change::Password { key: k, password: Some(_) } if k == key))
    };
    let (mut first, mut grants, mut drops) = (Vec::new(), Vec::new(), Vec::new());
    // Renames run after everything else that names the account (before drops).
    let mut renames = Vec::new();
    for c in changes {
        let r: DbResult<()> = (|| {
            match c {
                Change::Create {
                    key,
                    role,
                    attrs,
                    password,
                    ..
                } => {
                    if key.name.trim().is_empty() {
                        return Err(DbError::config(trs!(USERS_NAME_CANT_EMPTY)));
                    }
                    if *role {
                        first.push(mk(format!("CREATE ROLE {}", account(key)), None));
                        return Ok(());
                    }
                    let mut sql = format!("CREATE USER {}", account(key));
                    let plugin = attrs.plugin.as_deref().filter(|p| !p.is_empty());
                    match (plugin, password.as_deref().filter(|p| !p.is_empty())) {
                        (Some(p), Some(pw)) => sql.push_str(&format!(
                            " IDENTIFIED WITH {} BY {}",
                            plugin_ok(p)?,
                            string_literal(K, pw)
                        )),
                        (None, Some(pw)) => {
                            sql.push_str(&format!(" IDENTIFIED BY {}", string_literal(K, pw)))
                        }
                        (Some(p), None) => {
                            sql.push_str(&format!(" IDENTIFIED WITH {}", plugin_ok(p)?))
                        }
                        (None, None) => {}
                    }
                    let l = limits(attrs);
                    if !l.is_empty() {
                        sql.push_str(&format!(" WITH {}", l.join(" ")));
                    }
                    if attrs.password_expired == Some(true) {
                        sql.push_str(" PASSWORD EXPIRE");
                    } else if let Some(e) = expire(attrs) {
                        sql.push(' ');
                        sql.push_str(&e);
                    }
                    if let Some(l) = attrs.locked {
                        sql.push_str(if l {
                            " ACCOUNT LOCK"
                        } else {
                            " ACCOUNT UNLOCK"
                        });
                    }
                    first.push(mk(sql, None));
                }
                Change::Alter { key, attrs } => {
                    let acct = account(key);
                    if let Some(p) = attrs.plugin.as_deref() {
                        if !has_password(key) {
                            return Err(DbError::config(tr!(
                                USERS_KEY_NEEDS_NEW_PASSWORD_WHEN,
                                key = key.id(),
                                p
                            )));
                        }
                    }
                    let l = limits(attrs);
                    if !l.is_empty() {
                        first.push(mk(format!("ALTER USER {acct} WITH {}", l.join(" ")), None));
                    }
                    if attrs.password_expired == Some(true) {
                        first.push(mk(format!("ALTER USER {acct} PASSWORD EXPIRE"), None));
                    }
                    if let Some(e) = expire(attrs) {
                        first.push(mk(format!("ALTER USER {acct} {e}"), None));
                    }
                    if let Some(l) = attrs.locked {
                        first.push(mk(
                            format!(
                                "ALTER USER {acct} ACCOUNT {}",
                                if l { "LOCK" } else { "UNLOCK" }
                            ),
                            None,
                        ));
                    }
                }
                Change::Password { key, password } => {
                    let Some(pw) = password.as_deref().filter(|p| !p.is_empty()) else {
                        return Err(DbError::config(trs!(USERS_MYSQL_ACCOUNTS_CANT_DROP_THEIR)));
                    };
                    let with = match plugin_for(key) {
                        Some(p) => format!(" WITH {}", plugin_ok(&p)?),
                        None => String::new(),
                    };
                    first.push(mk(
                        format!(
                            "ALTER USER {} IDENTIFIED{with} BY {}",
                            account(key),
                            string_literal(K, pw)
                        ),
                        None,
                    ));
                }
                Change::Rename { key, to } => {
                    if to.name.trim().is_empty() {
                        return Err(DbError::config(trs!(USERS_NEW_USER_NAME_CANT_EMPTY)));
                    }
                    let to = PrincipalKey {
                        name: to.name.trim().to_owned(),
                        host: Some(
                            to.host
                                .as_deref()
                                .map(str::trim)
                                .filter(|h| !h.is_empty())
                                .unwrap_or("%")
                                .to_owned(),
                        ),
                        db: None,
                    };
                    if &to == key {
                        return Ok(());
                    }
                    let mut danger = None;
                    if current == Some(key.id().as_str()) {
                        plan.notes.push(tr!(
                            USERS_KEY_ACCOUNT_YOURE_LOGGED_AFTER,
                            key = key.id(),
                            old_id = key.id(),
                            new_id = to.id()
                        ));
                        danger = Some(trs!(USERS_RENAMING_ACCOUNT_YOURE_LOGGED).to_owned());
                    }
                    plan.notes
                        .push(tr!(USERS_RENAME_USER_CARRIES_OVER_KEY, key = key.id()));
                    renames.push(mk(
                        format!("RENAME USER {} TO {}", account(key), account(&to)),
                        danger,
                    ));
                }
                Change::Drop { key, role, .. } => drops.push(mk(
                    format!(
                        "DROP {} {}",
                        if *role { "ROLE" } else { "USER" },
                        account(key)
                    ),
                    Some(tr!(
                        USERS_DELETE_KIND_KEY,
                        kind = if *role {
                            trs!(USERS_ROLE)
                        } else {
                            trs!(USERS_ACCOUNT)
                        },
                        key = key.id()
                    )),
                )),
                Change::Grant {
                    key,
                    object,
                    privileges,
                    columns,
                    grant_option,
                } => {
                    let mut privs: Vec<String> = privileges
                        .iter()
                        .filter(|p| !p.eq_ignore_ascii_case("GRANT OPTION"))
                        .cloned()
                        .collect();
                    let with_grant = *grant_option
                        || privileges
                            .iter()
                            .any(|p| p.eq_ignore_ascii_case("GRANT OPTION"));
                    if privs.is_empty() {
                        if !with_grant {
                            return Ok(());
                        }
                        privs.push("USAGE".into());
                    }
                    let kind = if !columns.is_empty() {
                        ObjKind::Column
                    } else {
                        object.kind()
                    };
                    let list = if privs == ["USAGE"] {
                        "USAGE".to_owned()
                    } else {
                        priv_list(kind, &privs, columns)?
                    };
                    let mut sql =
                        format!("GRANT {list} ON {} TO {}", on_clause(object)?, account(key));
                    if with_grant {
                        sql.push_str(" WITH GRANT OPTION");
                    }
                    grants.push(mk(sql, None));
                }
                Change::Revoke {
                    key,
                    object,
                    privileges,
                    columns,
                    ..
                } => {
                    if privileges.is_empty() {
                        return Ok(());
                    }
                    let kind = if !columns.is_empty() {
                        ObjKind::Column
                    } else {
                        object.kind()
                    };
                    let list = priv_list(kind, privileges, columns)?;
                    grants.push(mk(
                        format!(
                            "REVOKE {list} ON {} FROM {}",
                            on_clause(object)?,
                            account(key)
                        ),
                        None,
                    ));
                }
                Change::GrantRole {
                    key, role, admin, ..
                } => {
                    let with = if *admin { " WITH ADMIN OPTION" } else { "" };
                    first.push(mk(
                        format!("GRANT {} TO {}{with}", account(role), account(key)),
                        None,
                    ));
                }
                Change::RevokeRole { key, role, .. } => first.push(mk(
                    format!("REVOKE {} FROM {}", account(role), account(key)),
                    None,
                )),
                Change::DefaultRoles { key, roles } => {
                    let list = if roles.is_empty() {
                        "NONE".to_owned()
                    } else {
                        roles.iter().map(account).collect::<Vec<_>>().join(", ")
                    };
                    grants.push(mk(
                        format!("SET DEFAULT ROLE {list} TO {}", account(key)),
                        None,
                    ));
                }
                Change::DefaultPrivileges { .. } | Change::RolePrivileges { .. } => {
                    return Err(DbError::unsupported(trs!(USERS_MYSQL_HAS_NO_SUCH_CHANGE)))
                }
            }
            Ok(())
        })();
        if let Err(e) = r {
            plan.errors.push(e.message);
        }
    }
    plan.stmts = first;
    plan.stmts.extend(grants);
    plan.stmts.extend(renames);
    plan.stmts.extend(drops);
    if !plan.stmts.is_empty() {
        plan.warnings
            .push(trs!(USERS_MYSQL_ACCOUNT_GRANT_STATEMENTS_TAKE).into());
    }
    plan
}

// ---- Dropping -------------------------------------------------------------------------------

pub async fn drop_check(
    conn: &dyn RelationalConnection,
    list: &UserList,
    key: &PrincipalKey,
) -> DbResult<DropCheck> {
    let mut check = DropCheck::default();
    let definer = string_literal(
        K,
        &format!("{}@{}", key.name, key.host.as_deref().unwrap_or("%")),
    );
    let mut parts = Vec::new();
    for (sql, what) in [
        (
            format!("SELECT COUNT(*) AS n FROM information_schema.VIEWS WHERE DEFINER = {definer}"),
            trs!(USERS_VIEWS),
        ),
        (
            format!(
                "SELECT COUNT(*) AS n FROM information_schema.ROUTINES WHERE DEFINER = {definer}"
            ),
            trs!(USERS_PROCEDURES_FUNCTIONS),
        ),
        (
            format!(
                "SELECT COUNT(*) AS n FROM information_schema.TRIGGERS WHERE DEFINER = {definer}"
            ),
            trs!(USERS_TRIGGERS),
        ),
        (
            format!(
                "SELECT COUNT(*) AS n FROM information_schema.EVENTS WHERE DEFINER = {definer}"
            ),
            trs!(USERS_EVENTS),
        ),
    ] {
        if let Ok(r) = query(conn, &sql).await {
            let n = r
                .rows
                .first()
                .and_then(|row| Cols::new(&r).i64(row, "n"))
                .unwrap_or(0);
            if n > 0 {
                parts.push(tr!(USERS_N_WHAT, n, what));
            }
        }
    }
    if !parts.is_empty() {
        check.owns_objects = true;
        check.facts.push(tr!(
            USERS_DEFINER_PARTS_MYSQL_8_0,
            parts = parts.join(trs!(USERS_ENUM_SEP))
        ));
    }
    let id = key.id();
    let members: Vec<&str> = list
        .memberships
        .iter()
        .filter(|m| m.role == id)
        .map(|m| m.member.as_str())
        .collect();
    if !members.is_empty() {
        check.facts.push(tr!(
            USERS_GRANTED_MEMBERS_COUNT_MEMBERS_DELETING,
            members_count = members.len(),
            members = members.join(trs!(USERS_ENUM_SEP))
        ));
    }
    if let Ok(r) = query(
        conn,
        &format!(
            "SELECT COUNT(*) AS n FROM information_schema.PROCESSLIST WHERE USER = {}",
            string_literal(K, &key.name)
        ),
    )
    .await
    {
        check.sessions = r
            .rows
            .first()
            .and_then(|row| Cols::new(&r).i64(row, "n"))
            .unwrap_or(0) as u64;
        if check.sessions > 0 {
            check.facts.push(tr!(
                USERS_SESSIONS_CONNECTIONS_LOGGED_USER_NAME,
                sessions = check.sessions
            ));
        }
    }
    check.is_current = list.caps.current_user.as_deref() == Some(id.as_str());
    check.facts.push(trs!(USERS_ALL_GRANTS_DELETED).into());
    Ok(check)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn set_columns_become_privileges() {
        assert_eq!(
            set_privs("Select,Insert,Grant,Show view"),
            vec!["SELECT", "INSERT", "GRANT OPTION", "SHOW VIEW"]
        );
        assert!(set_privs("").is_empty());
        let e = entry("a@%".into(), vec!["GRANT OPTION".into(), "SELECT".into()]);
        assert_eq!(e.privs, vec!["SELECT", "GRANT OPTION"]);
        assert_eq!(e.grantable, e.privs);
    }

    fn k() -> PrincipalKey {
        PrincipalKey::at_host("app", "10.0.%")
    }

    fn texts(p: &Plan) -> Vec<String> {
        p.stmts.iter().map(|s| s.text.clone()).collect()
    }

    #[test]
    fn accounts_are_created_with_options_and_masked() {
        let changes = vec![
            Change::Create {
                key: k(),
                role: false,
                attrs: Attrs {
                    plugin: Some("caching_sha2_password".into()),
                    max_queries: Some(100),
                    max_user_connections: Some(3),
                    password_lifetime: Some(90),
                    locked: Some(false),
                    ..Default::default()
                },
                password: Some("it's s3cret".into()),
                roles: vec![],
                privileges: vec![],
            },
            Change::Create {
                key: PrincipalKey::at_host("readers", "%"),
                role: true,
                attrs: Attrs::default(),
                password: None,
                roles: vec![],
                privileges: vec![],
            },
        ];
        let p = plan(&changes, &super::super::passwords(&changes), None);
        assert!(p.errors.is_empty());
        assert_eq!(
            texts(&p),
            vec![
                "CREATE USER 'app'@'10.0.%' IDENTIFIED WITH caching_sha2_password BY '***' WITH MAX_QUERIES_PER_HOUR 100 MAX_USER_CONNECTIONS 3 PASSWORD EXPIRE INTERVAL 90 DAY ACCOUNT UNLOCK",
                "CREATE ROLE 'readers'@'%'",
            ]
        );
        let Body::Sql(sql) = &p.stmts[0].body else {
            panic!()
        };
        assert!(sql.contains("BY 'it''s s3cret'"));
    }

    #[test]
    fn grants_with_grant_option_columns_and_routines() {
        let obj = |kind, db: &str, name: &str| ObjectRef {
            kind: Some(kind),
            database: Some(db.into()),
            name: Some(name.into()),
            ..Default::default()
        };
        let changes = vec![
            Change::Grant {
                key: k(),
                object: obj(ObjKind::Database, "shop", "shop"),
                privileges: vec!["SELECT".into(), "GRANT OPTION".into(), "insert".into()],
                columns: vec![],
                grant_option: false,
            },
            Change::Grant {
                key: k(),
                object: obj(ObjKind::Table, "shop", "orders"),
                privileges: vec!["SELECT".into(), "UPDATE".into()],
                columns: vec!["total".into(), "status".into()],
                grant_option: false,
            },
            Change::Grant {
                key: k(),
                object: obj(ObjKind::Procedure, "shop", "refund"),
                privileges: vec!["GRANT OPTION".into()],
                columns: vec![],
                grant_option: false,
            },
            Change::Revoke {
                key: k(),
                object: ObjectRef {
                    kind: Some(ObjKind::Global),
                    ..Default::default()
                },
                privileges: vec!["PROCESS".into(), "GRANT OPTION".into()],
                columns: vec![],
                grant_option_only: false,
            },
            Change::GrantRole {
                key: k(),
                role: PrincipalKey::at_host("readers", "%"),
                admin: false,
                to_role: false,
            },
            Change::DefaultRoles {
                key: k(),
                roles: vec![PrincipalKey::at_host("readers", "%")],
            },
            Change::Drop {
                key: PrincipalKey::at_host("old", "%"),
                role: false,
                reassign_to: None,
                drop_owned: false,
            },
        ];
        let p = plan(&changes, &[], None);
        assert!(p.errors.is_empty(), "{:?}", p.errors);
        assert_eq!(
            texts(&p),
            vec![
                "GRANT 'readers'@'%' TO 'app'@'10.0.%'",
                "GRANT SELECT, INSERT ON `shop`.* TO 'app'@'10.0.%' WITH GRANT OPTION",
                "GRANT SELECT (`total`, `status`), UPDATE (`total`, `status`) ON `shop`.`orders` TO 'app'@'10.0.%'",
                "GRANT USAGE ON PROCEDURE `shop`.`refund` TO 'app'@'10.0.%' WITH GRANT OPTION",
                "REVOKE PROCESS, GRANT OPTION ON *.* FROM 'app'@'10.0.%'",
                "SET DEFAULT ROLE 'readers'@'%' TO 'app'@'10.0.%'",
                "DROP USER 'old'@'%'",
            ]
        );
        assert!(p.stmts[6].danger.is_some());
        // Bad input is refused, not spliced.
        let p = plan(
            &[Change::Grant {
                key: k(),
                object: obj(ObjKind::Table, "shop", "t"),
                privileges: vec!["SELECT; DROP TABLE x".into()],
                columns: vec![],
                grant_option: false,
            }],
            &[],
            None,
        );
        assert_eq!(p.errors.len(), 1);
    }

    #[test]
    fn alter_and_password() {
        let changes = vec![
            Change::Alter {
                key: k(),
                attrs: Attrs {
                    locked: Some(true),
                    password_lifetime: Some(0),
                    max_connections: Some(10),
                    plugin: Some("mysql_native_password".into()),
                    ..Default::default()
                },
            },
            Change::Password {
                key: k(),
                password: Some("n3w-pw".into()),
            },
        ];
        let p = plan(&changes, &super::super::passwords(&changes), None);
        assert_eq!(
            texts(&p),
            vec![
                "ALTER USER 'app'@'10.0.%' WITH MAX_CONNECTIONS_PER_HOUR 10",
                "ALTER USER 'app'@'10.0.%' PASSWORD EXPIRE NEVER",
                "ALTER USER 'app'@'10.0.%' ACCOUNT LOCK",
                "ALTER USER 'app'@'10.0.%' IDENTIFIED WITH mysql_native_password BY '***'",
            ]
        );
        // Plugin without a new password: refused.
        let p = plan(&changes[..1], &[], None);
        assert_eq!(p.errors.len(), 1);
        let p = plan(
            &[Change::Password {
                key: k(),
                password: None,
            }],
            &[],
            None,
        );
        assert_eq!(p.errors.len(), 1);
    }

    #[test]
    fn rename_user_and_host_runs_last() {
        let old = PrincipalKey::at_host("app", "localhost");
        let changes = vec![
            Change::Rename {
                key: old.clone(),
                to: PrincipalKey::at_host("app2", "10.0.0.%"),
            },
            Change::Grant {
                key: old.clone(),
                object: ObjectRef {
                    kind: Some(ObjKind::Table),
                    database: Some("shop".into()),
                    name: Some("t".into()),
                    ..Default::default()
                },
                privileges: vec!["SELECT".into()],
                columns: vec![],
                grant_option: false,
            },
        ];
        let p = plan(&changes, &[], None);
        assert!(p.errors.is_empty(), "{:?}", p.errors);
        assert_eq!(p.stmts.len(), 2);
        assert!(p.stmts[0].text.starts_with("GRANT SELECT"));
        assert_eq!(
            p.stmts[1].text,
            "RENAME USER 'app'@'localhost' TO 'app2'@'10.0.0.%'"
        );
        assert!(p.stmts[1].danger.is_none());
        assert!(p.notes.iter().any(|n| n.contains("DEFINER")));
        // The logged-in account: flagged, with what breaks.
        let p = plan(&changes[..1], &[], Some("app@localhost"));
        assert!(p.stmts[0].danger.is_some());
        assert!(p.notes.iter().any(|n| n.contains("登不上")));
        // An empty host means '%'; an empty name is refused.
        let p = plan(
            &[Change::Rename {
                key: old.clone(),
                to: PrincipalKey::at_host("b", ""),
            }],
            &[],
            None,
        );
        assert_eq!(p.stmts[0].text, "RENAME USER 'app'@'localhost' TO 'b'@'%'");
        let p = plan(
            &[Change::Rename {
                key: old,
                to: PrincipalKey::at_host("", "%"),
            }],
            &[],
            None,
        );
        assert_eq!(p.errors.len(), 1);
    }
}
