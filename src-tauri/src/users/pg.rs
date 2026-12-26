//! PostgreSQL roles: `pg_roles`, `pg_auth_members`, the ACL columns of the catalogs
//! (`datacl`, `nspacl`, `relacl`, `attacl`, `proacl`, `pg_default_acl`), and the role DDL /
//! GRANT statements. ACLs are read as text (`{alice=arw*/owner,=r/owner}`) and parsed here;
//! a NULL ACL means the built-in defaults (owner: everything; PUBLIC: CONNECT and TEMPORARY
//! on databases, EXECUTE on functions).

use std::collections::{HashMap, HashSet};

use super::{
    group_effective, order_privs, reachable, AclEntry, Attrs, Body, Caps, Change, ColumnAcl,
    DbObject, DefaultAcl, DropCheck, Effective, GrantOption, KindColumns, Membership, Notice,
    ObjKind, ObjectCatalog, ObjectRef, Plan, Principal, PrincipalKey, PrincipalKind, Stmt,
    UnlistedRoutines, UserList, Via, ViaKind, MAX_OBJECTS,
};
use crate::drivers::{quote_ident, DbKind, RelationalConnection};
use crate::error::{DbError, DbResult};
use crate::server_status::{query, Cols};
use crate::transfer::sqlgen::string_literal;

const K: DbKind = DbKind::Postgres;

pub const DATABASE_PRIVS: [&str; 3] = ["CONNECT", "CREATE", "TEMPORARY"];
pub const SCHEMA_PRIVS: [&str; 2] = ["USAGE", "CREATE"];
pub const TABLE_PRIVS: [&str; 7] = [
    "SELECT",
    "INSERT",
    "UPDATE",
    "DELETE",
    "TRUNCATE",
    "REFERENCES",
    "TRIGGER",
];
pub const SEQUENCE_PRIVS: [&str; 3] = ["USAGE", "SELECT", "UPDATE"];
pub const FUNCTION_PRIVS: [&str; 1] = ["EXECUTE"];
pub const COLUMN_PRIVS: [&str; 4] = ["SELECT", "INSERT", "UPDATE", "REFERENCES"];

fn letter(c: char) -> Option<&'static str> {
    Some(match c {
        'r' => "SELECT",
        'w' => "UPDATE",
        'a' => "INSERT",
        'd' => "DELETE",
        'D' => "TRUNCATE",
        'x' => "REFERENCES",
        't' => "TRIGGER",
        'X' => "EXECUTE",
        'U' => "USAGE",
        'C' => "CREATE",
        'c' => "CONNECT",
        'T' => "TEMPORARY",
        'm' => "MAINTAIN",
        's' => "SET",
        'A' => "ALTER SYSTEM",
        _ => return None,
    })
}

/// One `aclitem`: grantee (`""` = PUBLIC), privileges, those with grant option.
pub fn parse_aclitem(item: &str) -> Option<AclEntry> {
    let (grantee, rest) = if let Some(r) = item.strip_prefix('"') {
        // "name with ""quotes"""=…
        let mut name = String::new();
        let mut chars = r.char_indices().peekable();
        let mut end = None;
        while let Some((i, c)) = chars.next() {
            if c == '"' {
                if chars.peek().map(|x| x.1) == Some('"') {
                    name.push('"');
                    chars.next();
                } else {
                    end = Some(i + 1);
                    break;
                }
            } else {
                name.push(c);
            }
        }
        (name, &r[end?..])
    } else {
        let eq = item.find('=')?;
        (item[..eq].to_owned(), &item[eq..])
    };
    let rest = rest.strip_prefix('=')?;
    let privs_text = rest.split('/').next().unwrap_or("");
    let mut privs = Vec::new();
    let mut grantable = Vec::new();
    let mut chars = privs_text.chars().peekable();
    while let Some(c) = chars.next() {
        let Some(p) = letter(c) else { continue };
        privs.push(p.to_owned());
        if chars.peek() == Some(&'*') {
            chars.next();
            grantable.push(p.to_owned());
        }
    }
    Some(AclEntry {
        grantee,
        privs,
        grantable,
    })
}

/// An `aclitem[]` in its text form (`{a=r/o,"b c"=w/o}`). Entries for the same grantee (from
/// different grantors) are merged.
pub fn parse_acl(text: &str) -> Vec<AclEntry> {
    let inner = text.trim().trim_start_matches('{').trim_end_matches('}');
    let mut items = Vec::new();
    let mut cur = String::new();
    let mut quoted = false;
    let mut chars = inner.chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => quoted = !quoted,
            '\\' if quoted => {
                if let Some(n) = chars.next() {
                    cur.push(n);
                }
            }
            ',' if !quoted => items.push(std::mem::take(&mut cur)),
            c => cur.push(c),
        }
    }
    if !cur.is_empty() {
        items.push(cur);
    }
    let mut out: Vec<AclEntry> = Vec::new();
    for it in items {
        let Some(e) = parse_aclitem(&it) else {
            continue;
        };
        match out.iter_mut().find(|x| x.grantee == e.grantee) {
            Some(x) => {
                for p in e.privs {
                    if !x.privs.contains(&p) {
                        x.privs.push(p);
                    }
                }
                for p in e.grantable {
                    if !x.grantable.contains(&p) {
                        x.grantable.push(p);
                    }
                }
            }
            None => out.push(e),
        }
    }
    out
}

/// Privileges of an object kind, in display order.
pub fn kind_privs(kind: ObjKind, version: i64) -> Vec<&'static str> {
    match kind {
        ObjKind::Database => DATABASE_PRIVS.to_vec(),
        ObjKind::Schema => SCHEMA_PRIVS.to_vec(),
        ObjKind::Table | ObjKind::View | ObjKind::AllTables => {
            let mut v = TABLE_PRIVS.to_vec();
            if version >= 170000 {
                v.push("MAINTAIN");
            }
            v
        }
        ObjKind::Sequence | ObjKind::AllSequences => SEQUENCE_PRIVS.to_vec(),
        ObjKind::Function | ObjKind::Procedure | ObjKind::AllFunctions | ObjKind::AllProcedures => {
            FUNCTION_PRIVS.to_vec()
        }
        ObjKind::Column => COLUMN_PRIVS.to_vec(),
        _ => Vec::new(),
    }
}

/// The ACL a NULL column stands for.
fn default_acl(kind: ObjKind, owner: &str, version: i64) -> Vec<AclEntry> {
    let all: Vec<String> = kind_privs(kind, version)
        .into_iter()
        .map(str::to_owned)
        .collect();
    let mut out = vec![AclEntry {
        grantee: owner.to_owned(),
        privs: all,
        grantable: Vec::new(),
    }];
    let public: &[&str] = match kind {
        ObjKind::Database => &["CONNECT", "TEMPORARY"],
        ObjKind::Function | ObjKind::Procedure => &["EXECUTE"],
        _ => &[],
    };
    if !public.is_empty() {
        out.push(AclEntry {
            grantee: String::new(),
            privs: public.iter().map(|s| (*s).to_owned()).collect(),
            grantable: Vec::new(),
        });
    }
    out
}

async fn version(conn: &dyn RelationalConnection) -> i64 {
    query(conn, "SHOW server_version_num")
        .await
        .ok()
        .and_then(|r| {
            let c = Cols::new(&r);
            r.rows
                .first()
                .and_then(|row| c.i64(row, "server_version_num"))
        })
        .unwrap_or(0)
}

// ---- List ---------------------------------------------------------------------------------

pub async fn list(conn: &dyn RelationalConnection) -> DbResult<UserList> {
    let v = version(conn).await;
    let roles = query(
        conn,
        "SELECT r.rolname, r.rolcanlogin, r.rolsuper, r.rolinherit, r.rolcreaterole, r.rolcreatedb, \
                r.rolreplication, r.rolbypassrls, r.rolconnlimit, r.rolvaliduntil::text AS valid_until, \
                shobj_description(r.oid, 'pg_authid') AS comment \
         FROM pg_roles r ORDER BY r.rolname",
    )
    .await?;
    let c = Cols::new(&roles);
    let principals: Vec<Principal> = roles
        .rows
        .iter()
        .map(|row| {
            let name = c.text(row, "rolname").unwrap_or_default();
            let login = c.bool(row, "rolcanlogin");
            let key = PrincipalKey::named(&name);
            Principal {
                id: key.id(),
                kind: if login {
                    PrincipalKind::User
                } else {
                    PrincipalKind::Role
                },
                system: name.starts_with("pg_"),
                key,
                attrs: Attrs {
                    login: Some(login),
                    superuser: Some(c.bool(row, "rolsuper")),
                    inherit: Some(c.bool(row, "rolinherit")),
                    createrole: Some(c.bool(row, "rolcreaterole")),
                    createdb: Some(c.bool(row, "rolcreatedb")),
                    replication: Some(c.bool(row, "rolreplication")),
                    bypassrls: Some(c.bool(row, "rolbypassrls")),
                    conn_limit: c.i64(row, "rolconnlimit"),
                    valid_until: c.some(row, "valid_until"),
                    ..Default::default()
                },
                comment: c.some(row, "comment"),
                privileges: Vec::new(),
            }
        })
        .collect();
    let opts = if v >= 160000 {
        "am.inherit_option, am.set_option"
    } else {
        "NULL::bool AS inherit_option, NULL::bool AS set_option"
    };
    let members = query(
        conn,
        &format!(
            "SELECT r.rolname AS role, m.rolname AS member, am.admin_option, {opts} \
             FROM pg_auth_members am JOIN pg_roles r ON r.oid = am.roleid JOIN pg_roles m ON m.oid = am.member \
             ORDER BY 1, 2"
        ),
    )
    .await?;
    let mc = Cols::new(&members);
    let inherit_attr: HashMap<String, bool> = principals
        .iter()
        .map(|p| (p.key.name.clone(), p.attrs.inherit.unwrap_or(true)))
        .collect();
    let memberships = members
        .rows
        .iter()
        .map(|row| {
            let member = mc.text(row, "member").unwrap_or_default();
            let inherit = if v >= 160000 {
                Some(mc.bool(row, "inherit_option"))
            } else {
                Some(*inherit_attr.get(&member).unwrap_or(&true))
            };
            Membership {
                role: mc.text(row, "role").unwrap_or_default(),
                member,
                admin: mc.bool(row, "admin_option"),
                inherit,
                set: (v >= 160000).then(|| mc.bool(row, "set_option")),
                default_role: None,
            }
        })
        .collect();
    let dbs = query(
        conn,
        "SELECT datname FROM pg_database WHERE datallowconn AND NOT datistemplate ORDER BY 1",
    )
    .await?;
    let databases = dbs
        .rows
        .iter()
        .filter_map(|r| Cols::new(&dbs).text(r, "datname"))
        .collect();
    let me = query(
        conn,
        "SELECT current_user AS u, rolsuper, rolcreaterole FROM pg_roles WHERE rolname = current_user",
    )
    .await?;
    let mec = Cols::new(&me);
    let (current, sup, createrole) = me
        .rows
        .first()
        .map(|r| {
            (
                mec.text(r, "u"),
                mec.bool(r, "rolsuper"),
                mec.bool(r, "rolcreaterole"),
            )
        })
        .unwrap_or((None, false, false));
    let mut notices = Vec::new();
    let can_manage = sup || createrole;
    let missing =
        (!can_manage).then(|| trs!(USERS_CREATEROLE_ATTRIBUTE_ALTER_ROLE_ACCOUNT).to_owned());
    if !can_manage {
        notices.push(Notice::new(
            "manage",
            tr!(
                USERS_CURRENT_ACCOUNT_CURRENT_ISNT_SUPERUSER,
                current = current.as_deref().unwrap_or("?")
            ),
            trs!(USERS_NEEDS_CREATEROLE_ATTRIBUTE_ALTER_ROLE),
        ));
    }
    Ok(UserList {
        principals,
        memberships,
        databases,
        caps: Caps {
            current_user: current,
            can_view_all: true,
            can_manage,
            roles: true,
            missing,
        },
        notices,
        redis: None,
        took_ms: 0.0,
    })
}

// ---- Objects ------------------------------------------------------------------------------

const USER_SCHEMAS: &str = "n.nspname NOT LIKE 'pg\\_%' AND n.nspname <> 'information_schema'";

/// Every object of the database the connection is on, with ACLs (owner defaults filled in).
pub async fn catalog(conn: &dyn RelationalConnection, database: &str) -> DbResult<ObjectCatalog> {
    let v = version(conn).await;
    let mut cat = ObjectCatalog {
        database: Some(database.to_owned()),
        ..Default::default()
    };
    let push = |cat: &mut ObjectCatalog,
                kind: ObjKind,
                schema: Option<String>,
                name: String,
                detail: Option<String>,
                owner: String,
                acl: Option<String>| {
        if cat.objects.len() >= MAX_OBJECTS {
            cat.truncated = true;
            return;
        }
        let (acl, default) = match acl {
            Some(a) => (parse_acl(&a), false),
            None => (default_acl(kind, &owner, v), true),
        };
        cat.objects.push(DbObject {
            obj: ObjectRef {
                kind: Some(kind),
                database: Some(database.to_owned()),
                schema,
                name: Some(name),
                detail,
            },
            owner: Some(owner),
            acl,
            default_acl: default,
            columns: Vec::new(),
        });
    };

    let dbs = query(
        conn,
        "SELECT datname, pg_get_userbyid(datdba) AS owner, datacl::text AS acl FROM pg_database WHERE NOT datistemplate ORDER BY 1",
    )
    .await?;
    let c = Cols::new(&dbs);
    for r in &dbs.rows {
        let name = c.text(r, "datname").unwrap_or_default();
        push(
            &mut cat,
            ObjKind::Database,
            None,
            name.clone(),
            None,
            c.text(r, "owner").unwrap_or_default(),
            c.some(r, "acl"),
        );
        // The database's own object is the one the grants are about (CONNECT on another DB).
        if let Some(o) = cat.objects.last_mut() {
            o.obj.database = Some(name);
        }
    }
    let schemas = query(
        conn,
        &format!("SELECT n.nspname, pg_get_userbyid(n.nspowner) AS owner, n.nspacl::text AS acl FROM pg_namespace n WHERE {USER_SCHEMAS} ORDER BY 1"),
    )
    .await?;
    let c = Cols::new(&schemas);
    for r in &schemas.rows {
        let s = c.text(r, "nspname").unwrap_or_default();
        push(
            &mut cat,
            ObjKind::Schema,
            Some(s.clone()),
            s,
            None,
            c.text(r, "owner").unwrap_or_default(),
            c.some(r, "acl"),
        );
    }
    let partition = if v >= 100000 {
        "AND NOT c.relispartition"
    } else {
        ""
    };
    let rels = query_all(
        conn,
        &format!(
            "SELECT n.nspname, c.relname, c.relkind::text AS relkind, pg_get_userbyid(c.relowner) AS owner, c.relacl::text AS acl \
             FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
             WHERE c.relkind IN ('r','p','v','m','f','S') {partition} AND {USER_SCHEMAS} ORDER BY 1, 2"
        ),
    )
    .await?;
    let c = Cols::new(&rels);
    let mut table_index: HashMap<(String, String), usize> = HashMap::new();
    for r in &rels.rows {
        let kind = match c.text(r, "relkind").as_deref() {
            Some("v") | Some("m") => ObjKind::View,
            Some("S") => ObjKind::Sequence,
            _ => ObjKind::Table,
        };
        let schema = c.text(r, "nspname").unwrap_or_default();
        let name = c.text(r, "relname").unwrap_or_default();
        push(
            &mut cat,
            kind,
            Some(schema.clone()),
            name.clone(),
            None,
            c.text(r, "owner").unwrap_or_default(),
            c.some(r, "acl"),
        );
        if kind != ObjKind::Sequence && !cat.truncated {
            table_index.insert((schema, name), cat.objects.len() - 1);
        }
    }
    let cols = query_all(
        conn,
        &format!(
            "SELECT n.nspname, c.relname, a.attname, a.attacl::text AS acl FROM pg_attribute a \
             JOIN pg_class c ON c.oid = a.attrelid JOIN pg_namespace n ON n.oid = c.relnamespace \
             WHERE a.attacl IS NOT NULL AND a.attnum > 0 AND NOT a.attisdropped AND {USER_SCHEMAS} ORDER BY 1, 2, a.attnum"
        ),
    )
    .await?;
    let c = Cols::new(&cols);
    for r in &cols.rows {
        let key = (
            c.text(r, "nspname").unwrap_or_default(),
            c.text(r, "relname").unwrap_or_default(),
        );
        if let Some(&i) = table_index.get(&key) {
            cat.objects[i].columns.push(ColumnAcl {
                name: c.text(r, "attname").unwrap_or_default(),
                acl: parse_acl(&c.text(r, "acl").unwrap_or_default()),
            });
        }
    }
    let prokind = if v >= 110000 {
        "p.prokind::text"
    } else {
        "'f'::text"
    };
    let funcs = query_all(
        conn,
        &format!(
            "SELECT n.nspname, p.proname, pg_get_function_identity_arguments(p.oid) AS args, {prokind} AS prokind, \
                    pg_get_userbyid(p.proowner) AS owner, p.proacl::text AS acl \
             FROM pg_proc p JOIN pg_namespace n ON n.oid = p.pronamespace \
             WHERE {USER_SCHEMAS} AND NOT EXISTS (SELECT 1 FROM pg_depend d WHERE d.classid = 'pg_proc'::regclass AND d.objid = p.oid AND d.deptype = 'e') \
             ORDER BY 1, 2, 3"
        ),
    )
    .await?;
    let c = Cols::new(&funcs);
    for r in &funcs.rows {
        let kind = if c.text(r, "prokind").as_deref() == Some("p") {
            ObjKind::Procedure
        } else {
            ObjKind::Function
        };
        push(
            &mut cat,
            kind,
            c.text(r, "nspname"),
            c.text(r, "proname").unwrap_or_default(),
            Some(c.text(r, "args").unwrap_or_default()),
            c.text(r, "owner").unwrap_or_default(),
            c.some(r, "acl"),
        );
    }
    // Extension members are not listed above, but ALL FUNCTIONS / PROCEDURES IN SCHEMA
    // would grant on them too: the page needs to know where they are.
    let hidden = query(
        conn,
        &format!(
            "SELECT n.nspname, count(*) FILTER (WHERE {prokind} <> 'p') AS f, count(*) FILTER (WHERE {prokind} = 'p') AS p \
             FROM pg_proc p JOIN pg_namespace n ON n.oid = p.pronamespace \
             WHERE {USER_SCHEMAS} AND EXISTS (SELECT 1 FROM pg_depend d WHERE d.classid = 'pg_proc'::regclass AND d.objid = p.oid AND d.deptype = 'e') \
             GROUP BY 1 ORDER BY 1"
        ),
    )
    .await?;
    let c = Cols::new(&hidden);
    cat.unlisted_routines = hidden
        .rows
        .iter()
        .map(|r| UnlistedRoutines {
            schema: c.text(r, "nspname").unwrap_or_default(),
            functions: c.i64(r, "f").unwrap_or(0).max(0) as u64,
            procedures: c.i64(r, "p").unwrap_or(0).max(0) as u64,
        })
        .collect();
    let defaults = query(
        conn,
        "SELECT pg_get_userbyid(d.defaclrole) AS creator, n.nspname, d.defaclobjtype::text AS t, d.defaclacl::text AS acl \
         FROM pg_default_acl d LEFT JOIN pg_namespace n ON n.oid = d.defaclnamespace ORDER BY 1, 2",
    )
    .await?;
    let c = Cols::new(&defaults);
    for r in &defaults.rows {
        let object_type = match c.text(r, "t").as_deref() {
            Some("r") => "TABLES",
            Some("S") => "SEQUENCES",
            Some("f") => "FUNCTIONS",
            Some("T") => "TYPES",
            Some("n") => "SCHEMAS",
            _ => continue,
        };
        cat.default_acls.push(DefaultAcl {
            creator: c.text(r, "creator").unwrap_or_default(),
            schema: c.some(r, "nspname"),
            object_type: object_type.into(),
            acl: parse_acl(&c.text(r, "acl").unwrap_or_default()),
        });
    }
    cat.columns = [
        ObjKind::Database,
        ObjKind::Schema,
        ObjKind::Table,
        ObjKind::View,
        ObjKind::Sequence,
        ObjKind::Function,
        ObjKind::Procedure,
        ObjKind::Column,
    ]
    .into_iter()
    .map(|k| KindColumns {
        kind: k,
        privileges: kind_privs(k, v).into_iter().map(str::to_owned).collect(),
        grant_option: GrantOption::PerPrivilege,
    })
    .collect();
    if cat.truncated {
        cat.notices.push(Notice::new(
            "objects",
            tr!(USERS_TOO_MANY_OBJECTS_READ_ONLY, MAX_OBJECTS),
            trs!(USERS_NARROW_DOWN_SEARCH_ANOTHER_DATABASE),
        ));
    }
    Ok(cat)
}

/// Every row of a query (the catalog reads can be big).
async fn query_all(
    conn: &dyn RelationalConnection,
    sql: &str,
) -> DbResult<crate::value::QueryResult> {
    let mut sets = conn.execute(sql, MAX_OBJECTS + 1).await?;
    if sets.is_empty() {
        return Err(DbError::internal(trs!(USERS_NO_RESULTS)));
    }
    Ok(sets.swap_remove(0))
}

/// Names of a table's columns (for column privileges).
pub async fn table_columns(
    conn: &dyn RelationalConnection,
    schema: &str,
    table: &str,
) -> DbResult<Vec<String>> {
    let r = query(
        conn,
        &format!(
            "SELECT a.attname FROM pg_attribute a JOIN pg_class c ON c.oid = a.attrelid JOIN pg_namespace n ON n.oid = c.relnamespace \
             WHERE n.nspname = {} AND c.relname = {} AND a.attnum > 0 AND NOT a.attisdropped ORDER BY a.attnum",
            string_literal(K, schema),
            string_literal(K, table)
        ),
    )
    .await?;
    let c = Cols::new(&r);
    Ok(r.rows
        .iter()
        .filter_map(|row| c.text(row, "attname"))
        .collect())
}

// ---- Effective privileges -------------------------------------------------------------------

/// What `principal` can do on the objects of `cat`: direct grants, grants to roles it is a
/// member of (inherited or only after SET ROLE), PUBLIC, ownership, `pg_read_all_data` /
/// `pg_write_all_data`.
pub fn effective(list: &UserList, cat: &ObjectCatalog, principal: &str) -> Effective {
    let mut eff = Effective {
        principal: principal.to_owned(),
        ..Default::default()
    };
    let Some(p) = list.principals.iter().find(|p| p.id == principal) else {
        eff.notes.push(trs!(USERS_NO_SUCH_ROLE).into());
        return eff;
    };
    if p.attrs.superuser == Some(true) {
        eff.notes
            .push(trs!(USERS_SUPERUSER_ALL_PRIVILEGE_CHECKS_SKIPPED).into());
    }
    if p.attrs.login == Some(false) {
        eff.notes
            .push(trs!(USERS_ROLE_CANT_LOG_NOLOGIN_PRIVILEGES).into());
    }
    let edges: Vec<(String, String, bool)> = list
        .memberships
        .iter()
        .map(|m| (m.member.clone(), m.role.clone(), m.inherit.unwrap_or(true)))
        .collect();
    let roles = reachable(principal, &edges);
    let attrs_from_roles: Vec<String> = roles
        .iter()
        .filter_map(|(r, ..)| {
            let rp = list.principals.iter().find(|x| &x.id == r)?;
            (rp.attrs.superuser == Some(true)
                || rp.attrs.createdb == Some(true)
                || rp.attrs.createrole == Some(true))
            .then(|| r.clone())
        })
        .collect();
    if !attrs_from_roles.is_empty() {
        eff.notes.push(tr!(
            USERS_ATTRIBUTES_LIKE_SUPERUSER_CREATEDB_CREATEROLE,
            attrs_from_roles = attrs_from_roles.join(" / ")
        ));
    }
    let role_of = |grantee: &str| -> Option<Via> {
        if grantee == principal {
            return Some(Via {
                kind: ViaKind::Direct,
                role: None,
                path: Vec::new(),
                active: true,
                grantable: false,
            });
        }
        if grantee.is_empty() {
            return Some(Via {
                kind: ViaKind::Public,
                role: None,
                path: Vec::new(),
                active: true,
                grantable: false,
            });
        }
        roles
            .iter()
            .find(|(r, ..)| r == grantee)
            .map(|(r, path, active)| Via {
                kind: ViaKind::Role,
                role: Some(r.clone()),
                path: path.clone(),
                active: *active,
                grantable: false,
            })
    };
    let predefined = |name: &str| {
        roles
            .iter()
            .find(|(r, ..)| r == name)
            .map(|(_, path, active)| (path.clone(), *active))
    };
    let read_all = predefined("pg_read_all_data");
    let write_all = predefined("pg_write_all_data");
    let mut raw: Vec<(ObjectRef, String, Via)> = Vec::new();
    for o in &cat.objects {
        let kind = o.obj.kind();
        for e in &o.acl {
            let Some(via) = role_of(&e.grantee) else {
                continue;
            };
            for priv_ in &e.privs {
                let mut v = via.clone();
                v.grantable = e.grantable.contains(priv_);
                raw.push((o.obj.clone(), priv_.clone(), v));
            }
        }
        if let Some(owner) = &o.owner {
            let owner_via = if owner == principal {
                Some(Via {
                    kind: ViaKind::Owner,
                    role: None,
                    path: Vec::new(),
                    active: true,
                    grantable: true,
                })
            } else {
                roles
                    .iter()
                    .find(|(r, ..)| r == owner)
                    .map(|(r, path, active)| Via {
                        kind: ViaKind::Owner,
                        role: Some(r.clone()),
                        path: path.clone(),
                        active: *active,
                        grantable: true,
                    })
            };
            if let Some(v) = owner_via {
                // The owner may always grant itself anything again, even after revoking.
                for priv_ in kind_privs(kind, 0) {
                    raw.push((o.obj.clone(), priv_.to_owned(), v.clone()));
                }
            }
        }
        let mut predefined_rows =
            |role: &str, privs: &[&str], hit: &Option<(Vec<String>, bool)>| {
                if let Some((path, active)) = hit {
                    for p in privs {
                        raw.push((
                            o.obj.clone(),
                            (*p).to_owned(),
                            Via {
                                kind: ViaKind::Predefined,
                                role: Some(role.to_owned()),
                                path: path.clone(),
                                active: *active,
                                grantable: false,
                            },
                        ));
                    }
                }
            };
        match kind {
            ObjKind::Table | ObjKind::View => {
                predefined_rows("pg_read_all_data", &["SELECT"], &read_all);
                predefined_rows(
                    "pg_write_all_data",
                    &["INSERT", "UPDATE", "DELETE"],
                    &write_all,
                );
            }
            ObjKind::Sequence => {
                predefined_rows("pg_read_all_data", &["SELECT"], &read_all);
                predefined_rows("pg_write_all_data", &["UPDATE"], &write_all);
            }
            ObjKind::Schema => {
                predefined_rows("pg_read_all_data", &["USAGE"], &read_all);
                predefined_rows("pg_write_all_data", &["USAGE"], &write_all);
            }
            _ => {}
        }
        for col in &o.columns {
            let obj = ObjectRef {
                kind: Some(ObjKind::Column),
                detail: Some(col.name.clone()),
                ..o.obj.clone()
            };
            for e in &col.acl {
                let Some(via) = role_of(&e.grantee) else {
                    continue;
                };
                for priv_ in &e.privs {
                    let mut v = via.clone();
                    v.grantable = e.grantable.contains(priv_);
                    raw.push((obj.clone(), priv_.clone(), v));
                }
            }
        }
    }
    eff.rows = group_effective(raw);
    eff
}

// ---- Statements -----------------------------------------------------------------------------

fn q(s: &str) -> String {
    quote_ident(s, '"')
}

/// `"schema"."name"` or `"name"`.
fn qualified(o: &ObjectRef) -> String {
    let name = o.name.as_deref().unwrap_or("");
    match o.schema.as_deref() {
        Some(s) if !s.is_empty() => format!("{}.{}", q(s), q(name)),
        _ => q(name),
    }
}

fn grantee(key: &PrincipalKey) -> String {
    if key.name.is_empty() || key.name.eq_ignore_ascii_case("public") {
        "PUBLIC".into()
    } else {
        q(&key.name)
    }
}

/// `ON …` part of GRANT / REVOKE.
fn on_clause(o: &ObjectRef) -> DbResult<String> {
    Ok(match o.kind() {
        ObjKind::Database => format!("DATABASE {}", q(o.name.as_deref().unwrap_or(""))),
        ObjKind::Schema => format!(
            "SCHEMA {}",
            q(o.name.as_deref().or(o.schema.as_deref()).unwrap_or(""))
        ),
        ObjKind::Table | ObjKind::View | ObjKind::Column => format!("TABLE {}", qualified(o)),
        ObjKind::Sequence => format!("SEQUENCE {}", qualified(o)),
        ObjKind::Function => format!(
            "FUNCTION {}({})",
            qualified(o),
            o.detail.as_deref().unwrap_or("")
        ),
        ObjKind::Procedure => format!(
            "PROCEDURE {}({})",
            qualified(o),
            o.detail.as_deref().unwrap_or("")
        ),
        ObjKind::AllTables => format!(
            "ALL TABLES IN SCHEMA {}",
            q(o.schema.as_deref().unwrap_or(""))
        ),
        ObjKind::AllSequences => format!(
            "ALL SEQUENCES IN SCHEMA {}",
            q(o.schema.as_deref().unwrap_or(""))
        ),
        ObjKind::AllFunctions => format!(
            "ALL FUNCTIONS IN SCHEMA {}",
            q(o.schema.as_deref().unwrap_or(""))
        ),
        ObjKind::AllProcedures => format!(
            "ALL PROCEDURES IN SCHEMA {}",
            q(o.schema.as_deref().unwrap_or(""))
        ),
        k => {
            return Err(DbError::config(tr!(
                USERS_POSTGRESQL_CANT_GRANT_K,
                kind = format!("{:?}", k)
            )))
        }
    })
}

fn priv_list(kind: ObjKind, privs: &[String], columns: &[String]) -> DbResult<String> {
    let allowed = kind_privs(kind, i64::MAX);
    for p in privs {
        if !allowed.iter().any(|a| a.eq_ignore_ascii_case(p)) && !p.eq_ignore_ascii_case("ALL") {
            return Err(DbError::config(tr!(
                USERS_KIND_HAS_NO_P_PRIVILEGE,
                kind = format!("{:?}", kind),
                p
            )));
        }
    }
    let privs = order_privs(
        privs.iter().map(|p| p.to_ascii_uppercase()).collect(),
        &allowed,
    );
    let cols = if columns.is_empty() {
        String::new()
    } else {
        format!(
            " ({})",
            columns.iter().map(|c| q(c)).collect::<Vec<_>>().join(", ")
        )
    };
    Ok(privs
        .iter()
        .map(|p| format!("{p}{cols}"))
        .collect::<Vec<_>>()
        .join(", "))
}

/// The role options of CREATE / ALTER ROLE.
fn role_options(a: &Attrs) -> Vec<String> {
    let mut out = Vec::new();
    let flag = |out: &mut Vec<String>, v: Option<bool>, yes: &str| {
        if let Some(v) = v {
            out.push(if v {
                yes.to_owned()
            } else {
                format!("NO{yes}")
            });
        }
    };
    flag(&mut out, a.login, "LOGIN");
    flag(&mut out, a.superuser, "SUPERUSER");
    flag(&mut out, a.createdb, "CREATEDB");
    flag(&mut out, a.createrole, "CREATEROLE");
    flag(&mut out, a.inherit, "INHERIT");
    flag(&mut out, a.replication, "REPLICATION");
    flag(&mut out, a.bypassrls, "BYPASSRLS");
    if let Some(n) = a.conn_limit {
        out.push(format!("CONNECTION LIMIT {}", n.max(-1)));
    }
    if let Some(v) = &a.valid_until {
        let v = v.trim();
        out.push(format!(
            "VALID UNTIL {}",
            string_literal(K, if v.is_empty() { "infinity" } else { v })
        ));
    }
    out
}

/// The password as sent: a SCRAM-SHA-256 verifier (PostgreSQL 10+), so the clear text never
/// reaches the server or its statement log.
pub fn password_literal(pw: &str, version: i64) -> String {
    if version >= 100000 {
        string_literal(
            K,
            &postgres_protocol::password::scram_sha_256(pw.as_bytes()),
        )
    } else {
        string_literal(K, pw)
    }
}

/// What the plan needs from the server.
#[derive(Debug, Clone, Default)]
pub struct PlanCtx {
    pub version: i64,
    /// The database the page's connection is on.
    pub main_db: String,
    /// For drops: databases where each role owns objects or has privileges.
    pub drop_dbs: HashMap<String, Vec<String>>,
    /// For renames: the role's password is stored as MD5 (`ALTER ROLE … RENAME` clears it).
    /// `None`: could not tell (`pg_authid` needs a superuser).
    pub md5: HashMap<String, Option<bool>>,
    /// The role the page is logged in as (it cannot be renamed).
    pub session_user: Option<String>,
}

pub async fn plan_ctx(
    conn: &dyn RelationalConnection,
    main_db: &str,
    changes: &[Change],
) -> DbResult<PlanCtx> {
    let mut ctx = PlanCtx {
        version: version(conn).await,
        main_db: main_db.to_owned(),
        ..Default::default()
    };
    for c in changes {
        match c {
            Change::Drop { key, .. } => {
                ctx.drop_dbs
                    .insert(key.name.clone(), dependent_dbs(conn, &key.name).await?);
            }
            Change::Rename { key, .. } => {
                if ctx.session_user.is_none() {
                    ctx.session_user = query(conn, "SELECT session_user AS u")
                        .await
                        .ok()
                        .and_then(|r| r.rows.first().and_then(|row| Cols::new(&r).text(row, "u")));
                }
                let md5 = query(
                    conn,
                    &format!(
                        "SELECT coalesce(rolpassword LIKE 'md5%', false) AS md5 FROM pg_authid WHERE rolname = {}",
                        string_literal(K, &key.name)
                    ),
                )
                .await
                .ok()
                .and_then(|r| r.rows.first().map(|row| Cols::new(&r).bool(row, "md5")));
                ctx.md5.insert(key.name.clone(), md5);
            }
            _ => {}
        }
    }
    Ok(ctx)
}

/// Databases holding objects owned by, or privileges granted to, `role`.
async fn dependent_dbs(conn: &dyn RelationalConnection, role: &str) -> DbResult<Vec<String>> {
    let r = query(
        conn,
        &format!(
            "SELECT DISTINCT d.datname FROM pg_shdepend s JOIN pg_database d ON d.oid = s.dbid \
             WHERE s.refclassid = 'pg_authid'::regclass AND s.refobjid = (SELECT oid FROM pg_roles WHERE rolname = {}) ORDER BY 1",
            string_literal(K, role)
        ),
    )
    .await?;
    let c = Cols::new(&r);
    Ok(r.rows
        .iter()
        .filter_map(|row| c.text(row, "datname"))
        .collect())
}

/// Statements for the changes, role statements first, then grants by database, drops last.
pub fn plan(changes: &[Change], ctx: &PlanCtx, secrets: &[String]) -> Plan {
    let mut plan = Plan::default();
    let mut roles: Vec<Stmt> = Vec::new();
    let mut grants: Vec<Stmt> = Vec::new();
    let mut drops: Vec<Stmt> = Vec::new();
    // Renames run after everything else that names the role (before drops).
    let mut renames: Vec<Stmt> = Vec::new();
    let mk = |sql: String, database: Option<String>, danger: Option<String>| Stmt {
        text: super::masked(K, &sql, secrets),
        body: Body::Sql(sql),
        database,
        danger,
    };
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
                    let mut a = attrs.clone();
                    if a.login.is_none() {
                        a.login = Some(!role);
                    }
                    let mut opts = role_options(&a);
                    if let Some(pw) = password.as_deref().filter(|p| !p.is_empty()) {
                        opts.push(format!("PASSWORD {}", password_literal(pw, ctx.version)));
                    }
                    let with = if opts.is_empty() {
                        String::new()
                    } else {
                        format!(" WITH {}", opts.join(" "))
                    };
                    roles.push(mk(
                        format!("CREATE ROLE {}{with}", q(&key.name)),
                        None,
                        None,
                    ));
                }
                Change::Alter { key, attrs } => {
                    let opts = role_options(attrs);
                    if !opts.is_empty() {
                        roles.push(mk(
                            format!("ALTER ROLE {} WITH {}", q(&key.name), opts.join(" ")),
                            None,
                            None,
                        ));
                    }
                }
                Change::Password { key, password } => {
                    let v = match password.as_deref() {
                        Some(pw) if !pw.is_empty() => password_literal(pw, ctx.version),
                        _ => "NULL".into(),
                    };
                    roles.push(mk(
                        format!("ALTER ROLE {} WITH PASSWORD {v}", q(&key.name)),
                        None,
                        None,
                    ));
                }
                Change::Rename { key, to } => {
                    let new_name = to.name.trim();
                    if new_name.is_empty() {
                        return Err(DbError::config(trs!(USERS_NEW_NAME_CANT_EMPTY)));
                    }
                    if new_name == key.name {
                        return Ok(());
                    }
                    if ctx.session_user.as_deref() == Some(key.name.as_str()) {
                        return Err(DbError::config(tr!(
                            USERS_NAME_ROLE_YOURE_LOGGED_POSTGRESQL,
                            name = key.name
                        )));
                    }
                    // A new password in the same run is sent as SCRAM before the rename.
                    let new_pw = ctx.version >= 100000
                        && changes.iter().any(|c| {
                            matches!(c, Change::Password { key: k, password: Some(p) } if k == key && !p.is_empty())
                        });
                    let danger = match ctx.md5.get(&key.name).copied().flatten() {
                        Some(true) if !new_pw => {
                            plan.notes.push(tr!(
                                USERS_NAME_S_PASSWORD_STORED_MD5,
                                name = key.name,
                                new_name
                            ));
                            Some(tr!(USERS_CLEAR_NAME_S_MD5_PASSWORD, name = key.name))
                        }
                        None if !new_pw => {
                            plan.notes
                                .push(tr!(USERS_CANT_TELL_HOW_NAME_S, name = key.name));
                            None
                        }
                        _ => None,
                    };
                    renames.push(mk(
                        format!("ALTER ROLE {} RENAME TO {}", q(&key.name), q(new_name)),
                        None,
                        danger,
                    ));
                }
                Change::Drop {
                    key,
                    reassign_to,
                    drop_owned,
                    ..
                } => {
                    let dbs = ctx.drop_dbs.get(&key.name).cloned().unwrap_or_default();
                    let mut dbs_main_first = dbs.clone();
                    dbs_main_first.sort_by_key(|d| d != &ctx.main_db);
                    if let Some(to) = reassign_to.as_deref().filter(|t| !t.is_empty()) {
                        // Owned databases are shared objects: REASSIGN in any one database moves them.
                        let targets = if dbs_main_first.is_empty() {
                            vec![ctx.main_db.clone()]
                        } else {
                            dbs_main_first.clone()
                        };
                        for d in &targets {
                            drops.push(mk(
                                format!("REASSIGN OWNED BY {} TO {}", q(&key.name), q(to)),
                                Some(d.clone()),
                                None,
                            ));
                        }
                    }
                    if *drop_owned {
                        let targets = if dbs_main_first.is_empty() {
                            vec![ctx.main_db.clone()]
                        } else {
                            dbs_main_first.clone()
                        };
                        let danger = if reassign_to.is_some() {
                            trs!(USERS_REVOKE_ALL_PRIVILEGES).to_owned()
                        } else {
                            trs!(USERS_DELETE_ALL_OBJECTS_OWNS_TABLES).to_owned()
                        };
                        for d in &targets {
                            drops.push(mk(
                                format!("DROP OWNED BY {}", q(&key.name)),
                                Some(d.clone()),
                                Some(danger.clone()),
                            ));
                        }
                    } else if !dbs.is_empty() {
                        plan.notes.push(tr!(
                            USERS_NAME_STILL_HAS_OBJECTS_PRIVILEGES,
                            name = key.name,
                            dbs = dbs.join(trs!(USERS_ENUM_SEP))
                        ));
                    }
                    drops.push(mk(
                        format!("DROP ROLE {}", q(&key.name)),
                        None,
                        Some(tr!(USERS_DELETE_ROLE_NAME, name = key.name)),
                    ));
                }
                Change::Grant {
                    key,
                    object,
                    privileges,
                    columns,
                    grant_option,
                } => {
                    if privileges.is_empty() {
                        return Ok(());
                    }
                    let list = priv_list(object.kind(), privileges, columns)?;
                    let with = if *grant_option {
                        " WITH GRANT OPTION"
                    } else {
                        ""
                    };
                    grants.push(mk(
                        format!(
                            "GRANT {list} ON {} TO {}{with}",
                            on_clause(object)?,
                            grantee(key)
                        ),
                        db_of(object, ctx),
                        None,
                    ));
                }
                Change::Revoke {
                    key,
                    object,
                    privileges,
                    columns,
                    grant_option_only,
                } => {
                    if privileges.is_empty() {
                        return Ok(());
                    }
                    let list = priv_list(object.kind(), privileges, columns)?;
                    let head = if *grant_option_only {
                        "REVOKE GRANT OPTION FOR"
                    } else {
                        "REVOKE"
                    };
                    grants.push(mk(
                        format!(
                            "{head} {list} ON {} FROM {}",
                            on_clause(object)?,
                            grantee(key)
                        ),
                        db_of(object, ctx),
                        None,
                    ));
                }
                Change::GrantRole {
                    key, role, admin, ..
                } => {
                    let with = if *admin { " WITH ADMIN OPTION" } else { "" };
                    roles.push(mk(
                        format!("GRANT {} TO {}{with}", q(&role.name), q(&key.name)),
                        None,
                        None,
                    ));
                }
                Change::RevokeRole { key, role, .. } => {
                    roles.push(mk(
                        format!("REVOKE {} FROM {}", q(&role.name), q(&key.name)),
                        None,
                        None,
                    ));
                }
                Change::DefaultPrivileges {
                    key,
                    grant,
                    database,
                    creator,
                    schema,
                    object_type,
                    privileges,
                    grant_option,
                } => {
                    let ot = object_type.to_ascii_uppercase();
                    let kind = match ot.as_str() {
                        "TABLES" => ObjKind::Table,
                        "SEQUENCES" => ObjKind::Sequence,
                        "FUNCTIONS" | "ROUTINES" => ObjKind::Function,
                        "SCHEMAS" => ObjKind::Schema,
                        "TYPES" => ObjKind::Global,
                        _ => {
                            return Err(DbError::config(tr!(
                                USERS_UNKNOWN_OBJECT_TYPE_OBJECT_TYPE,
                                object_type
                            )))
                        }
                    };
                    let list = if kind == ObjKind::Global {
                        "USAGE".to_owned()
                    } else {
                        priv_list(kind, privileges, &[])?
                    };
                    let mut sql = format!("ALTER DEFAULT PRIVILEGES FOR ROLE {}", q(creator));
                    if let Some(s) = schema.as_deref().filter(|s| !s.is_empty()) {
                        sql.push_str(&format!(" IN SCHEMA {}", q(s)));
                    }
                    if *grant {
                        sql.push_str(&format!(" GRANT {list} ON {ot} TO {}", grantee(key)));
                        if *grant_option {
                            sql.push_str(" WITH GRANT OPTION");
                        }
                    } else {
                        sql.push_str(&format!(" REVOKE {list} ON {ot} FROM {}", grantee(key)));
                    }
                    let db = database
                        .clone()
                        .filter(|d| !d.is_empty() && d != &ctx.main_db);
                    grants.push(mk(sql, db, None));
                }
                Change::DefaultRoles { .. } | Change::RolePrivileges { .. } => {
                    return Err(DbError::unsupported(trs!(
                        USERS_POSTGRESQL_HAS_NO_SUCH_CHANGE
                    )));
                }
            }
            Ok(())
        })();
        if let Err(e) = r {
            plan.errors.push(e.message);
        }
    }
    // Grants on the page's database first, then each other database together.
    grants.sort_by_key(|s| s.database.clone().unwrap_or_default());
    plan.stmts = roles;
    plan.stmts.extend(grants);
    plan.stmts.extend(renames);
    plan.stmts.extend(drops);
    let dbs: HashSet<String> = plan
        .stmts
        .iter()
        .map(|s| s.database.clone().unwrap_or_else(|| ctx.main_db.clone()))
        .collect();
    if dbs.len() > 1 {
        plan.notes.push(tr!(
            USERS_SPANS_DBS_COUNT_DATABASES_EACH,
            dbs_count = dbs.len()
        ));
    } else if !plan.stmts.is_empty() {
        plan.notes
            .push(trs!(USERS_ALL_STATEMENTS_RUN_ONE_TRANSACTION).into());
    }
    plan
}

/// The database a grant runs in (`None`: the page's connection).
fn db_of(o: &ObjectRef, ctx: &PlanCtx) -> Option<String> {
    match o.kind() {
        ObjKind::Database | ObjKind::Global => None,
        _ => o
            .database
            .clone()
            .filter(|d| !d.is_empty() && d != &ctx.main_db),
    }
}

// ---- Dropping -------------------------------------------------------------------------------

pub async fn drop_check(conn: &dyn RelationalConnection, role: &str) -> DbResult<DropCheck> {
    let lit = string_literal(K, role);
    let mut check = DropCheck::default();
    let r = query(
        conn,
        &format!(
            "SELECT coalesce(d.datname, '') AS db, s.deptype::text AS t, count(*) AS n FROM pg_shdepend s \
             LEFT JOIN pg_database d ON d.oid = s.dbid \
             WHERE s.refclassid = 'pg_authid'::regclass AND s.refobjid = (SELECT oid FROM pg_roles WHERE rolname = {lit}) \
             GROUP BY 1, 2 ORDER BY 1, 2"
        ),
    )
    .await?;
    let c = Cols::new(&r);
    for row in &r.rows {
        let db = c.text(row, "db").unwrap_or_default();
        let n = c.i64(row, "n").unwrap_or(0);
        let place = if db.is_empty() {
            trs!(USERS_GLOBAL_OBJECTS_DATABASES_TABLESPACES).to_owned()
        } else {
            tr!(USERS_DATABASE_DB, db)
        };
        match c.text(row, "t").as_deref() {
            Some("o") => {
                check.owns_objects = true;
                check.facts.push(tr!(USERS_OWNS_N_OBJECTS_PLACE, place, n));
            }
            Some("a") => {
                check.owns_objects = true;
                check.facts.push(tr!(USERS_HAS_N_GRANTS_PLACE, place, n));
            }
            Some("r") | Some("i") => {
                check
                    .facts
                    .push(tr!(USERS_REFERENCED_N_POLICIES_OBJECTS_PLACE, place, n));
            }
            _ => {}
        }
    }
    let owned = query(
        conn,
        &format!("SELECT datname FROM pg_database WHERE datdba = (SELECT oid FROM pg_roles WHERE rolname = {lit}) ORDER BY 1"),
    )
    .await?;
    let c = Cols::new(&owned);
    check.owned_databases = owned
        .rows
        .iter()
        .filter_map(|r| c.text(r, "datname"))
        .collect();
    if !check.owned_databases.is_empty() {
        check.facts.push(tr!(
            USERS_OWNS_DATABASE_OWNED_DATABASES_CAN,
            owned_databases = check.owned_databases.join(trs!(USERS_ENUM_SEP))
        ));
    }
    let members = query(
        conn,
        &format!(
            "SELECT m.rolname FROM pg_auth_members am JOIN pg_roles m ON m.oid = am.member \
             WHERE am.roleid = (SELECT oid FROM pg_roles WHERE rolname = {lit}) ORDER BY 1"
        ),
    )
    .await?;
    let c = Cols::new(&members);
    let names: Vec<String> = members
        .rows
        .iter()
        .filter_map(|r| c.text(r, "rolname"))
        .collect();
    if !names.is_empty() {
        check.facts.push(tr!(
            USERS_NAMES_COUNT_NAMES_WILL_LOSE,
            names_count = names.len(),
            names = names.join(trs!(USERS_ENUM_SEP))
        ));
    }
    if let Ok(s) = query(
        conn,
        &format!("SELECT count(*) AS n FROM pg_stat_activity WHERE usename = {lit}"),
    )
    .await
    {
        check.sessions = s
            .rows
            .first()
            .and_then(|r| Cols::new(&s).i64(r, "n"))
            .unwrap_or(0) as u64;
        if check.sessions > 0 {
            check.facts.push(tr!(
                USERS_SESSIONS_SESSIONS_LOGGED_NOW_THEY,
                sessions = check.sessions
            ));
        }
    }
    if let Ok(me) = query(conn, "SELECT current_user AS u").await {
        check.is_current = me
            .rows
            .first()
            .and_then(|r| Cols::new(&me).text(r, "u"))
            .as_deref()
            == Some(role);
    }
    if check.facts.is_empty() {
        check.facts.push(trs!(USERS_OWNS_NO_OBJECTS_HAS_NO).into());
    }
    Ok(check)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn acl_text_is_parsed() {
        // As PostgreSQL prints it: elements with quotes or spaces are quoted again by the array.
        let acl = parse_acl(
            r#"{dbclient=arwdDxtm/dbclient,=r/dbclient,"\"we ird\"=r*w/dbclient","\"q\"\"x\"=X/o"}"#,
        );
        assert_eq!(acl.len(), 4);
        assert_eq!(acl[0].grantee, "dbclient");
        assert_eq!(acl[0].privs.len(), 8);
        assert!(acl[0].privs.contains(&"MAINTAIN".to_owned()));
        assert_eq!(acl[1].grantee, "");
        assert_eq!(acl[1].privs, vec!["SELECT"]);
        assert_eq!(acl[2].grantee, "we ird");
        assert_eq!(acl[2].privs, vec!["SELECT", "UPDATE"]);
        assert_eq!(acl[2].grantable, vec!["SELECT"]);
        assert_eq!(acl[3].grantee, "q\"x");
        assert_eq!(acl[3].privs, vec!["EXECUTE"]);
        // Two grantors for the same grantee: merged.
        let acl = parse_acl("{a=r/x,a=w*/y}");
        assert_eq!(acl.len(), 1);
        assert_eq!(acl[0].privs, vec!["SELECT", "UPDATE"]);
        assert_eq!(acl[0].grantable, vec!["UPDATE"]);
        assert!(parse_acl("{}").is_empty());
    }

    #[test]
    fn null_acls_mean_the_defaults() {
        let d = default_acl(ObjKind::Database, "o", 170000);
        assert_eq!(d[0].privs, vec!["CONNECT", "CREATE", "TEMPORARY"]);
        assert_eq!(d[1].grantee, "");
        assert_eq!(d[1].privs, vec!["CONNECT", "TEMPORARY"]);
        let f = default_acl(ObjKind::Function, "o", 170000);
        assert_eq!(f[1].privs, vec!["EXECUTE"]);
        assert_eq!(default_acl(ObjKind::Table, "o", 160000).len(), 1);
        assert!(default_acl(ObjKind::Table, "o", 170000)[0]
            .privs
            .contains(&"MAINTAIN".to_owned()));
    }

    fn ctx() -> PlanCtx {
        PlanCtx {
            version: 170000,
            main_db: "app".into(),
            ..Default::default()
        }
    }

    fn texts(p: &Plan) -> Vec<String> {
        p.stmts.iter().map(|s| s.text.clone()).collect()
    }

    #[test]
    fn roles_are_created_with_attributes_and_hidden_passwords() {
        let changes = vec![Change::Create {
            key: PrincipalKey::named("app user"),
            role: false,
            attrs: Attrs {
                createdb: Some(true),
                conn_limit: Some(5),
                valid_until: Some("2030-01-01".into()),
                ..Default::default()
            },
            password: Some("S3cret-pw".into()),
            roles: vec![],
            privileges: vec![],
        }];
        let p = plan(&changes, &ctx(), &super::super::passwords(&changes));
        assert!(p.errors.is_empty());
        assert_eq!(
            texts(&p),
            vec![
                r#"CREATE ROLE "app user" WITH LOGIN CREATEDB CONNECTION LIMIT 5 VALID UNTIL '2030-01-01' PASSWORD '***'"#
            ]
        );
        let Body::Sql(sql) = &p.stmts[0].body else {
            panic!()
        };
        assert!(sql.contains("PASSWORD 'SCRAM-SHA-256$4096:"), "{sql}");
        assert!(!sql.contains("S3cret-pw"));
        // Before PostgreSQL 10 the clear text is sent (still masked in the text).
        let mut old = ctx();
        old.version = 90600;
        let p = plan(&changes, &old, &super::super::passwords(&changes));
        let Body::Sql(sql) = &p.stmts[0].body else {
            panic!()
        };
        assert!(sql.contains("'S3cret-pw'"));
        assert!(!p.stmts[0].text.contains("S3cret"));
    }

    #[test]
    fn grants_revokes_and_order() {
        let k = PrincipalKey::named("app");
        let t = |kind: ObjKind, schema: &str, name: &str, db: &str| ObjectRef {
            kind: Some(kind),
            database: Some(db.into()),
            schema: Some(schema.into()),
            name: Some(name.into()),
            detail: None,
        };
        let changes = vec![
            Change::Grant {
                key: k.clone(),
                object: t(ObjKind::Table, "public", "orders", "app"),
                privileges: vec!["UPDATE".into(), "SELECT".into()],
                columns: vec![],
                grant_option: true,
            },
            Change::Grant {
                key: k.clone(),
                object: t(ObjKind::Column, "public", "orders", "other"),
                privileges: vec!["SELECT".into()],
                columns: vec!["id".into(), "total".into()],
                grant_option: false,
            },
            Change::Revoke {
                key: k.clone(),
                object: t(ObjKind::AllTables, "s", "", "app"),
                privileges: vec!["DELETE".into()],
                columns: vec![],
                grant_option_only: true,
            },
            Change::GrantRole {
                key: k.clone(),
                role: PrincipalKey::named("readers"),
                admin: true,
                to_role: false,
            },
            Change::Grant {
                key: PrincipalKey::named(""),
                object: ObjectRef {
                    kind: Some(ObjKind::Database),
                    name: Some("app".into()),
                    ..Default::default()
                },
                privileges: vec!["CONNECT".into()],
                columns: vec![],
                grant_option: false,
            },
            Change::Grant {
                key: k.clone(),
                object: ObjectRef {
                    kind: Some(ObjKind::Function),
                    database: Some("app".into()),
                    schema: Some("public".into()),
                    name: Some("f".into()),
                    detail: Some("integer, text".into()),
                },
                privileges: vec!["EXECUTE".into()],
                columns: vec![],
                grant_option: false,
            },
        ];
        let p = plan(&changes, &ctx(), &[]);
        assert!(p.errors.is_empty(), "{:?}", p.errors);
        assert_eq!(
            texts(&p),
            vec![
                r#"GRANT "readers" TO "app" WITH ADMIN OPTION"#,
                r#"GRANT SELECT, UPDATE ON TABLE "public"."orders" TO "app" WITH GRANT OPTION"#,
                r#"REVOKE GRANT OPTION FOR DELETE ON ALL TABLES IN SCHEMA "s" FROM "app""#,
                r#"GRANT CONNECT ON DATABASE "app" TO PUBLIC"#,
                r#"GRANT EXECUTE ON FUNCTION "public"."f"(integer, text) TO "app""#,
                r#"GRANT SELECT ("id", "total") ON TABLE "public"."orders" TO "app""#,
            ]
        );
        assert_eq!(p.stmts[5].database.as_deref(), Some("other"));
        assert!(p.notes[0].contains("2 个库"));
        // Unknown privilege for the kind.
        let bad = vec![Change::Grant {
            key: k,
            object: t(ObjKind::Sequence, "public", "s", "app"),
            privileges: vec!["DELETE".into()],
            columns: vec![],
            grant_option: false,
        }];
        assert_eq!(plan(&bad, &ctx(), &[]).errors.len(), 1);
    }

    #[test]
    fn drops_reassign_and_drop_owned_in_each_database() {
        let mut c = ctx();
        c.drop_dbs
            .insert("old".into(), vec!["shop".into(), "app".into()]);
        let changes = vec![Change::Drop {
            key: PrincipalKey::named("old"),
            role: false,
            reassign_to: Some("postgres".into()),
            drop_owned: true,
        }];
        let p = plan(&changes, &c, &[]);
        let got: Vec<(String, Option<String>)> = p
            .stmts
            .iter()
            .map(|s| (s.text.clone(), s.database.clone()))
            .collect();
        assert_eq!(
            got,
            vec![
                (
                    r#"REASSIGN OWNED BY "old" TO "postgres""#.into(),
                    Some("app".into())
                ),
                (
                    r#"REASSIGN OWNED BY "old" TO "postgres""#.into(),
                    Some("shop".into())
                ),
                (r#"DROP OWNED BY "old""#.into(), Some("app".into())),
                (r#"DROP OWNED BY "old""#.into(), Some("shop".into())),
                (r#"DROP ROLE "old""#.into(), None),
            ]
        );
        assert!(p.stmts[4].danger.is_some());
        assert_eq!(p.stmts[2].danger.as_deref(), Some("收回它的全部权限"));
        // Dropping without moving anything: a note that it will fail.
        let p = plan(
            &[Change::Drop {
                key: PrincipalKey::named("old"),
                role: false,
                reassign_to: None,
                drop_owned: false,
            }],
            &c,
            &[],
        );
        assert_eq!(texts(&p), vec![r#"DROP ROLE "old""#]);
        assert!(p.notes.iter().any(|n| n.contains("会失败")));
    }

    #[test]
    fn default_privileges_and_attributes() {
        let p = plan(
            &[
                Change::DefaultPrivileges {
                    key: PrincipalKey::named("app"),
                    grant: true,
                    database: Some("app".into()),
                    creator: "owner".into(),
                    schema: Some("public".into()),
                    object_type: "tables".into(),
                    privileges: vec!["SELECT".into()],
                    grant_option: false,
                },
                Change::Alter {
                    key: PrincipalKey::named("app"),
                    attrs: Attrs {
                        login: Some(false),
                        valid_until: Some(String::new()),
                        ..Default::default()
                    },
                },
                Change::Password {
                    key: PrincipalKey::named("app"),
                    password: None,
                },
            ],
            &ctx(),
            &[],
        );
        assert_eq!(
            texts(&p),
            vec![
                r#"ALTER ROLE "app" WITH NOLOGIN VALID UNTIL 'infinity'"#,
                r#"ALTER ROLE "app" WITH PASSWORD NULL"#,
                r#"ALTER DEFAULT PRIVILEGES FOR ROLE "owner" IN SCHEMA "public" GRANT SELECT ON TABLES TO "app""#,
            ]
        );
    }

    fn principal(name: &str, login: bool, sup: bool) -> Principal {
        let key = PrincipalKey::named(name);
        Principal {
            id: key.id(),
            key,
            kind: if login {
                PrincipalKind::User
            } else {
                PrincipalKind::Role
            },
            attrs: Attrs {
                login: Some(login),
                superuser: Some(sup),
                ..Default::default()
            },
            system: false,
            comment: None,
            privileges: vec![],
        }
    }

    #[test]
    fn effective_privileges_name_their_sources() {
        let list = UserList {
            principals: vec![
                principal("alice", true, false),
                principal("dev", false, false),
                principal("readers", false, false),
                principal("ops", false, false),
                principal("pg_read_all_data", false, false),
            ],
            memberships: vec![
                Membership {
                    role: "dev".into(),
                    member: "alice".into(),
                    admin: false,
                    inherit: Some(true),
                    set: Some(true),
                    default_role: None,
                },
                Membership {
                    role: "readers".into(),
                    member: "dev".into(),
                    admin: false,
                    inherit: Some(true),
                    set: Some(true),
                    default_role: None,
                },
                Membership {
                    role: "ops".into(),
                    member: "alice".into(),
                    admin: false,
                    inherit: Some(false),
                    set: Some(true),
                    default_role: None,
                },
                Membership {
                    role: "pg_read_all_data".into(),
                    member: "ops".into(),
                    admin: false,
                    inherit: Some(true),
                    set: Some(true),
                    default_role: None,
                },
            ],
            ..Default::default()
        };
        let obj = |kind, name: &str, owner: &str, acl: &str| DbObject {
            obj: ObjectRef {
                kind: Some(kind),
                database: Some("app".into()),
                schema: Some("public".into()),
                name: Some(name.into()),
                detail: None,
            },
            owner: Some(owner.into()),
            acl: parse_acl(acl),
            default_acl: false,
            columns: vec![],
        };
        let mut t = obj(
            ObjKind::Table,
            "orders",
            "owner",
            "{owner=arwdDxt/owner,alice=w*/owner,readers=r/owner}",
        );
        t.columns.push(ColumnAcl {
            name: "total".into(),
            acl: parse_acl("{dev=w/owner}"),
        });
        let cat = ObjectCatalog {
            objects: vec![
                t,
                obj(ObjKind::Table, "mine", "dev", "{dev=arwdDxt/dev}"),
                obj(ObjKind::Function, "f", "owner", "{=X/owner}"),
            ],
            ..Default::default()
        };
        let e = effective(&list, &cat, "alice");
        let row = |name: &str, privilege: &str| {
            e.rows
                .iter()
                .find(|r| {
                    r.object.name.as_deref() == Some(name)
                        && r.privilege == privilege
                        && r.object.kind() != ObjKind::Column
                })
                .unwrap_or_else(|| panic!("{name} {privilege}: {:#?}", e.rows))
                .clone()
        };
        let upd = row("orders", "UPDATE");
        assert_eq!(upd.via[0].kind, ViaKind::Direct);
        assert!(upd.via[0].grantable);
        let sel = row("orders", "SELECT");
        assert_eq!(sel.via.len(), 2, "{sel:#?}");
        let from_readers = sel.via.iter().find(|v| v.kind == ViaKind::Role).unwrap();
        assert_eq!(from_readers.role.as_deref(), Some("readers"));
        assert_eq!(from_readers.path, vec!["dev".to_owned()]);
        assert!(from_readers.active);
        // pg_read_all_data through ops, which alice does not inherit.
        let predefined = sel
            .via
            .iter()
            .find(|v| v.kind == ViaKind::Predefined)
            .unwrap();
        assert!(!predefined.active);
        // Owner through a role.
        let mine = row("mine", "DELETE");
        assert!(mine
            .via
            .iter()
            .any(|v| v.kind == ViaKind::Owner && v.role.as_deref() == Some("dev")));
        assert_eq!(row("f", "EXECUTE").via[0].kind, ViaKind::Public);
        assert!(e
            .rows
            .iter()
            .any(|r| r.object.kind() == ObjKind::Column
                && r.object.detail.as_deref() == Some("total")));
        assert!(!e
            .rows
            .iter()
            .any(|r| r.object.name.as_deref() == Some("orders") && r.privilege == "TRUNCATE"));
    }

    #[test]
    fn rename_runs_last_and_warns_about_md5() {
        let old = PrincipalKey::named("app");
        let to = PrincipalKey::named("app2");
        let grant = Change::Grant {
            key: old.clone(),
            object: ObjectRef {
                kind: Some(ObjKind::Table),
                database: Some("app".into()),
                schema: Some("public".into()),
                name: Some("t".into()),
                detail: None,
            },
            privileges: vec!["SELECT".into()],
            columns: vec![],
            grant_option: false,
        };
        let rename = Change::Rename {
            key: old.clone(),
            to: to.clone(),
        };
        // Rename first in the list, still run after the grant that names the old role.
        let mut c = ctx();
        c.md5.insert("app".into(), Some(false));
        let p = plan(&[rename.clone(), grant.clone()], &c, &[]);
        assert!(p.errors.is_empty(), "{:?}", p.errors);
        assert_eq!(
            texts(&p),
            vec![
                r#"GRANT SELECT ON TABLE "public"."t" TO "app""#,
                r#"ALTER ROLE "app" RENAME TO "app2""#
            ]
        );
        assert!(p.stmts[1].danger.is_none());
        assert!(!p.notes.iter().any(|n| n.contains("MD5")));
        // MD5: marked as dangerous and explained.
        c.md5.insert("app".into(), Some(true));
        let p = plan(std::slice::from_ref(&rename), &c, &[]);
        assert!(p.stmts[0].danger.as_deref().unwrap().contains("MD5"));
        assert!(p.notes.iter().any(|n| n.contains("清掉这个密码")));
        // A new (SCRAM) password in the same run: nothing is lost.
        let pw = Change::Password {
            key: old.clone(),
            password: Some("x-pw-1".into()),
        };
        let p = plan(&[rename.clone(), pw], &c, &[]);
        assert!(p.stmts.iter().all(|s| s.danger.is_none()));
        // Unknown (no superuser): a note, not a claim.
        c.md5.insert("app".into(), None);
        let p = plan(std::slice::from_ref(&rename), &c, &[]);
        assert!(p.stmts[0].danger.is_none());
        assert!(p.notes.iter().any(|n| n.contains("读不到")));
        // The logged-in role cannot be renamed; empty names are refused.
        c.session_user = Some("app".into());
        let p = plan(std::slice::from_ref(&rename), &c, &[]);
        assert_eq!(p.errors.len(), 1);
        assert!(p.stmts.is_empty());
        let p = plan(
            &[Change::Rename {
                key: to,
                to: PrincipalKey::named(" "),
            }],
            &ctx(),
            &[],
        );
        assert_eq!(p.errors.len(), 1);
    }
}
