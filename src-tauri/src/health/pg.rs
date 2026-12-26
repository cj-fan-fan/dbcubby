//! PostgreSQL checks: row-level security as Supabase / PostgREST use it, structure, access and
//! the account. Every read is one `BEGIN READ ONLY … ROLLBACK` with `SET LOCAL` limits only.

#![deny(clippy::indexing_slicing, clippy::string_slice, clippy::unwrap_used, clippy::expect_used)]

use super::classify;
use super::model::{CheckResult, Finding, Level, Reason, Target};
use super::{sql_lit, Ctx, Out, Session, STATEMENT_TIMEOUT};
use crate::drivers::{DbKind, RelationalConnection};
use crate::error::{DbError, DbResult};
use crate::value::Cell;

/// What the context step learned.
#[derive(Debug, Clone, Default)]
pub struct Info {
    pub version: i64,
    pub user: String,
    pub superuser: bool,
    pub bypassrls: bool,
    pub createrole: bool,
    pub auth_uid: bool,
    pub tables: u64,
    pub pooled: bool,
}

/// Schemas Supabase manages itself: left out of structure and data checks there.
pub const SUPABASE_MANAGED: &[&str] = &[
    "auth", "storage", "realtime", "_realtime", "extensions", "graphql", "graphql_public", "vault",
    "pgsodium", "pgsodium_masks", "net", "supabase_functions", "supabase_migrations", "cron",
    "pgbouncer", "_analytics", "pgtle", "_supavisor", "supabase_admin",
];

/// The WHERE part leaving out system schemas (and Supabase's own, on Supabase).
pub fn user_schemas(ctx: &Ctx, n: &str) -> String {
    let mut s = format!(
        "{n}.nspname NOT IN ('pg_catalog','information_schema') AND {n}.nspname NOT LIKE 'pg\\_toast%' AND {n}.nspname NOT LIKE 'pg\\_temp\\_%'"
    );
    if ctx.supabase {
        let list: Vec<String> = SUPABASE_MANAGED.iter().map(|x| format!("'{x}'")).collect();
        s.push_str(&format!(" AND {n}.nspname NOT IN ({})", list.join(",")));
    }
    s
}

fn not_extension(c: &str) -> String {
    format!("NOT EXISTS (SELECT 1 FROM pg_depend d WHERE d.classid = 'pg_class'::regclass AND d.objid = {c}.oid AND d.deptype = 'e')")
}

/// Runs `stmts` in one read-only transaction and returns each statement's rows. All of them
/// are SELECTs ending in a LIMIT below the row cap.
pub async fn ro(rel: &dyn RelationalConnection, stmts: &[String]) -> DbResult<Vec<Vec<Vec<Cell>>>> {
    let mut sql = String::from("BEGIN READ ONLY;\n");
    for l in crate::agent::conns::pg_read_locals(STATEMENT_TIMEOUT) {
        sql.push_str(&l);
        sql.push_str(";\n");
    }
    // Waiting for a lock (someone's ALTER TABLE) ends after 1 s.
    sql.push_str("SET LOCAL lock_timeout = 1000;\n");
    // The transaction says itself that it is read-only; checked before any result is used.
    sql.push_str("SELECT current_setting('transaction_read_only');\n");
    for s in stmts {
        sql.push_str(s);
        sql.push_str(";\n");
    }
    sql.push_str("ROLLBACK");
    match rel.execute(&sql, 100_000).await {
        Ok(sets) => {
            let mut rows: Vec<Vec<Vec<Cell>>> = sets.into_iter().filter(|s| s.is_query).map(|s| s.rows).collect();
            if rows.len() != stmts.len() + 1 {
                let _ = rel.execute("ROLLBACK", 0).await;
                return Err(DbError::internal(format!("expected {} results, got {}", stmts.len() + 1, rows.len())));
            }
            let mode = rows.remove(0);
            if mode.first().map(|r| t(r, 0)).as_deref() != Some("on") {
                let _ = rel.execute("ROLLBACK", 0).await;
                return Err(DbError::internal("the health check's transaction is not read-only"));
            }
            Ok(rows)
        }
        Err(e) => {
            let _ = rel.execute("ROLLBACK", 0).await;
            Err(e)
        }
    }
}

pub async fn ro1(s: &mut Session<'_>, stmt: String) -> DbResult<Vec<Vec<Cell>>> {
    let conn = s.conn().await?;
    let rel = conn.relational()?.clone();
    Ok(ro(rel.as_ref(), &[stmt]).await?.into_iter().next().unwrap_or_default())
}

pub fn t(row: &[Cell], i: usize) -> String {
    match row.get(i) {
        Some(Cell::Text(s)) => s.clone(),
        _ => String::new(),
    }
}

pub fn b(row: &[Cell], i: usize) -> bool {
    matches!(t(row, i).as_str(), "t" | "true" | "1" | "TRUE")
}

pub fn n(row: &[Cell], i: usize) -> i64 {
    t(row, i).trim().parse::<f64>().map(|f| f as i64).unwrap_or(0)
}

pub fn list(s: &str) -> Vec<String> {
    s.trim_matches(['{', '}']).split(',').map(|x| x.trim().trim_matches('"').to_owned()).filter(|x| !x.is_empty()).collect()
}

fn exposed_array(ctx: &Ctx) -> String {
    let items: Vec<String> = ctx.exposed.iter().map(|x| sql_lit(DbKind::Postgres, x)).collect();
    format!("ARRAY[{}]::text[]", items.join(","))
}

/// What `role` may do on a table, counting column grants (`GRANT SELECT (id, email) …`), grants
/// to PUBLIC and grants through roles it is a member of (the `has_*_privilege` functions do).
/// DELETE has no column form.
fn privs(role: &str, obj: &str) -> String {
    let parts: Vec<String> = ["SELECT", "INSERT", "UPDATE"]
        .iter()
        .map(|p| format!("CASE WHEN has_any_column_privilege('{role}', {obj}, '{p}') THEN '{p}' END"))
        .chain(std::iter::once(format!("CASE WHEN has_table_privilege('{role}', {obj}, 'DELETE') THEN 'DELETE' END")))
        .collect();
    format!("concat_ws(',', {})", parts.join(", "))
}

/// The columns `role` may use with `privilege`, comma-separated.
fn cols_with(role: &str, obj: &str, privilege: &str) -> String {
    format!(
        "coalesce((SELECT string_agg(a.attname, ',' ORDER BY a.attnum) FROM pg_attribute a WHERE a.attrelid = {obj} AND a.attnum > 0 \
         AND NOT a.attisdropped AND has_column_privilege('{role}', {obj}, a.attnum, '{privilege}')), '')"
    )
}

/// The total row count a `count(*) OVER ()` column carries (the same in every row).
fn window_total(rows: &[Vec<Cell>], col: usize) -> u64 {
    rows.first().map(|r| n(r, col)).unwrap_or(0).max(0) as u64
}

/// A check over rows that were cut at a LIMIT: how many were looked at, of how many; when cut,
/// the `capped` note (the rest weren't looked at: never "OK", nothing there is "fixed").
fn counted(r: &mut CheckResult, checked: u64, total: u64) {
    r.checked = Some(checked);
    r.total = Some(total.max(checked));
    if total > checked {
        r.notes.push("capped".to_owned());
    }
}

pub async fn context(s: &mut Session<'_>) -> DbResult<Out> {
    let conn = s.conn().await?;
    let rel = conn.relational()?.clone();
    let pooled = rel.transaction_pooled();
    let sql = String::from(
        "SELECT current_setting('server_version_num')::int, current_user, r.rolsuper, r.rolbypassrls, r.rolcreaterole,
           EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'anon') AND EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'authenticated'),
           (SELECT string_agg(c, E'\\n') FROM pg_db_role_setting st JOIN pg_roles a ON a.oid = st.setrole, unnest(st.setconfig) c
              WHERE a.rolname = 'authenticator' AND c LIKE 'pgrst.db\\_schemas=%'
                AND st.setdatabase IN (0, (SELECT d.oid FROM pg_database d WHERE d.datname = current_database()))),
           EXISTS (SELECT 1 FROM pg_proc p JOIN pg_namespace pn ON pn.oid = p.pronamespace WHERE pn.nspname = 'auth' AND p.proname = 'uid' AND p.pronargs = 0),
           '',
           current_setting('server_version')
         FROM pg_roles r WHERE r.rolname = current_user LIMIT 1"
    );
    let rows = ro(rel.as_ref(), &[sql]).await?;
    let row = rows.first().and_then(|r| r.first()).cloned().unwrap_or_default();
    let ctx = &mut s.ctx;
    ctx.pg = Info {
        version: n(&row, 0),
        user: t(&row, 1),
        superuser: b(&row, 2),
        bypassrls: b(&row, 3),
        createrole: b(&row, 4),
        auth_uid: b(&row, 7),
        tables: 0,
        pooled,
    };
    ctx.server_version = Some(t(&row, 9)).filter(|v| !v.is_empty());
    ctx.supabase = b(&row, 5);
    // Whether this connection is encrypted, as its own handshake went. Not `pg_stat_ssl`: behind
    // a pooler (PgBouncer, Supavisor) that is the pooler's leg to the server, not ours.
    ctx.tls_used = rel.tls_negotiated();
    if ctx.supabase {
        let setting = t(&row, 6);
        let mut schemas: Vec<String> = setting
            .lines()
            .filter_map(|l| l.strip_prefix("pgrst.db_schemas="))
            .flat_map(|v| v.split(',').map(|x| x.trim().trim_matches('"').to_owned()).collect::<Vec<_>>())
            .filter(|x| !x.is_empty())
            .collect();
        ctx.exposed_default = schemas.is_empty();
        if let Some(p) = &ctx.project {
            if let Some(extra) = super::project::supabase_api_schemas(&p.root) {
                for x in extra {
                    if !schemas.contains(&x) {
                        schemas.push(x);
                    }
                }
            }
        }
        if schemas.is_empty() {
            schemas = vec!["public".to_owned(), "graphql_public".to_owned()];
        }
        schemas.truncate(32);
        ctx.exposed = schemas;
    }
    let count = format!(
        "SELECT count(*) FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
         WHERE c.relkind IN ('r','p') AND NOT c.relispartition AND {} AND {} LIMIT 1",
        user_schemas(&s.ctx, "n"),
        not_extension("c")
    );
    let conn = s.conn().await?;
    let rel = conn.relational()?.clone();
    if let Ok(r) = ro(rel.as_ref(), &[count]).await {
        s.ctx.pg.tables = r.first().and_then(|x| x.first()).map(|x| n(x, 0)).unwrap_or(0).max(0) as u64;
    }
    Ok(Out::default())
}

fn email_cols(cols: &str) -> Vec<String> {
    cols.split(',').filter(|c| classify::email_column(c)).map(str::to_owned).take(5).collect()
}

fn tbl(schema: &str, table: &str) -> Target {
    Target { schema: Some(schema.to_owned()), table: Some(table.to_owned()), ..Default::default() }
}

/// rls_disabled, rls_no_policy.
pub async fn rls(s: &mut Session<'_>) -> DbResult<Out> {
    let mut out = Out::default();
    if !s.ctx.supabase {
        return Ok(out);
    }
    // A permissive policy someone on the API can use: without one, RLS lets nothing through.
    // USAGE, not MEMBER: a policy applies to the roles whose privileges a role has (Supabase's
    // anon and authenticated are NOINHERIT: a plain GRANT of another role gives them nothing).
    let usable = "EXISTS (SELECT 1 FROM unnest(p.polroles) r WHERE r = 0 OR pg_has_role('anon', r, 'USAGE') OR pg_has_role('authenticated', r, 'USAGE'))";
    let anon_write = format!("concat_ws(',', NULLIF({}, ''), NULLIF({}, ''))", cols_with("anon", "c.oid", "INSERT"), cols_with("anon", "c.oid", "UPDATE"));
    let sql = format!(
        "SELECT n.nspname, c.relname, c.relrowsecurity, c.relforcerowsecurity,
           (SELECT count(*) FROM pg_policy p WHERE p.polrelid = c.oid AND p.polpermissive AND {usable}),
           {anon}, {auth},
           EXISTS (SELECT 1 FROM pg_depend d WHERE d.classid = 'pg_class'::regclass AND d.objid = c.oid AND d.deptype = 'e'),
           {anon_read},
           coalesce((SELECT string_agg(a.attname, ',' ORDER BY a.attnum) FROM pg_attribute a WHERE a.attrelid = c.oid AND a.attnum > 0 AND NOT a.attisdropped AND a.atttypid = 'uuid'::regtype), ''),
           has_table_privilege('anon', c.oid, 'SELECT'),
           {anon_write},
           c.relkind::text,
           CASE WHEN pg_has_role('anon', c.relowner, 'USAGE') THEN 'anon' WHEN pg_has_role('authenticated', c.relowner, 'USAGE') THEN 'authenticated' ELSE '' END,
           (SELECT count(*) FROM pg_policy p WHERE p.polrelid = c.oid AND NOT p.polpermissive),
           has_table_privilege('anon', c.oid, 'INSERT') OR has_table_privilege('anon', c.oid, 'UPDATE'),
           count(*) OVER (),
           (SELECT count(*) FROM pg_policy p WHERE p.polrelid = c.oid AND p.polpermissive),
           coalesce((SELECT string_agg(p.polname, chr(31) ORDER BY p.polname) FROM pg_policy p WHERE p.polrelid = c.oid), '')
         FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
         WHERE c.relkind IN ('r','p','f') AND n.nspname = ANY({schemas})
         ORDER BY 1, 2 LIMIT 5000",
        anon = privs("anon", "c.oid"),
        auth = privs("authenticated", "c.oid"),
        anon_read = cols_with("anon", "c.oid", "SELECT"),
        anon_write = anon_write,
        schemas = exposed_array(&s.ctx)
    );
    let rows = ro1(s, sql).await?;
    let mut off = Vec::new();
    let mut none = Vec::new();
    for r in &rows {
        let (schema, table) = (t(r, 0), t(r, 1));
        let anon = list(&t(r, 5));
        let authd = list(&t(r, 6));
        // The table's owner skips its RLS (unless FORCE): owned by anon / authenticated (or a
        // role they belong to), it is as good as off for them.
        let owner_role = t(r, 13);
        let forced = b(r, 3);
        let owned = !owner_role.is_empty() && !forced;
        let rls_on = b(r, 2) && !owned;
        let anon_reads = anon.iter().any(|p| p == "SELECT");
        if anon_reads && !rls_on {
            s.ctx.anon_readable.insert((schema.clone(), table.clone()));
        }
        if anon.is_empty() && authd.is_empty() {
            continue;
        }
        let mut f = Finding::new("x", Level::Danger, tbl(&schema, &table))
            .fact("anon", anon.clone())
            .fact("authenticated", authd.clone());
        let uuid_cols = t(r, 9);
        if let Some(c) = owner_column(&uuid_cols) {
            f = f.fact("ownerColumn", c);
        }
        f = f.fact("authUid", s.ctx.pg.auth_uid);
        // The policies already on the table, so the suggested CREATE POLICY gets a
        // name that isn't taken (unit separator: a policy name can hold a comma).
        let policy_names: Vec<String> = t(r, 18).split('\u{1f}').filter(|x| !x.is_empty()).take(200).map(str::to_owned).collect();
        if !policy_names.is_empty() {
            f = f.fact("policyNames", policy_names.clone());
        }
        if !rls_on {
            // Policies there but RLS off: they do nothing yet (said on the card).
            if !b(r, 2) && !policy_names.is_empty() {
                f = f.fact("policies", policy_names.len() as u64);
            }
            f.check = "rls_disabled".into();
            if b(r, 7) {
                f.level = Level::Warn;
                f = f.fact("extension", true);
            }
            if t(r, 12) == "f" {
                f = f.fact("foreign", true);
            }
            if owned {
                // Whether RLS is on as it is; off, the fix turns it on as well.
                f = f.fact("ownerRole", owner_role.clone()).fact("rlsOn", b(r, 2));
            }
            // Only some columns granted: say which (that's what the frontend gets).
            let readable: Vec<String> = t(r, 8).split(',').filter(|c| !c.is_empty()).map(str::to_owned).collect();
            if anon_reads && !b(r, 10) {
                f = f.fact("anonColumns", readable.iter().take(20).cloned().collect::<Vec<_>>());
            }
            let writable: Vec<String> = {
                let mut v: Vec<String> = t(r, 11).split(',').filter(|c| !c.is_empty()).map(str::to_owned).collect();
                v.sort();
                v.dedup();
                v
            };
            if !writable.is_empty() && !b(r, 15) {
                f = f.fact("anonWriteColumns", writable.into_iter().take(20).collect::<Vec<_>>());
            }
            if anon_reads {
                let e = email_cols(&readable.join(","));
                if !e.is_empty() {
                    f = f.fact("emailColumns", e);
                }
            }
            if s.ctx.exposed_default {
                f = f.fact("defaultSchemas", true);
            }
            off.push(f);
        } else if n(r, 4) == 0 {
            f.check = "rls_no_policy".into();
            f.level = Level::Warn;
            if forced {
                f = f.fact("forced", true);
            }
            // Restrictive policies only, or permissive ones for other roles only
            // (service_role…): different reasons nothing gets through.
            if n(r, 14) > 0 && n(r, 17) == 0 {
                f = f.fact("restrictiveOnly", true);
            } else if n(r, 17) > 0 {
                f = f.fact("otherRolesOnly", true);
            }
            none.push(f);
        }
    }
    let (checked, total) = (rows.len() as u64, window_total(&rows, 16));
    counted(out.found("rls_disabled", off, None, None), checked, total);
    counted(out.found("rls_no_policy", none, None, None), checked, total);
    Ok(out)
}

/// A uuid column that names the row's owner (`user_id`, `owner_id`…), for the policy template.
pub fn owner_column(uuid_cols: &str) -> Option<String> {
    let cols: Vec<&str> = uuid_cols.split(',').filter(|c| !c.is_empty()).collect();
    for want in ["user_id", "owner_id", "profile_id", "author_id", "created_by", "account_id", "userid", "uid"] {
        if let Some(c) = cols.iter().find(|c| c.eq_ignore_ascii_case(want)) {
            return Some((*c).to_owned());
        }
    }
    None
}

fn cmd_name(c: &str) -> &'static str {
    match c {
        "r" => "SELECT",
        "a" => "INSERT",
        "w" => "UPDATE",
        "d" => "DELETE",
        _ => "ALL",
    }
}

/// One policy row of [`policies`].
struct Policy {
    schema: String,
    table: String,
    name: String,
    cmd: String,
    permissive: bool,
    roles: Vec<String>,
    qual: String,
    check: String,
}

impl Policy {
    /// The policy applies to `role` (named, through PUBLIC, or through a role it belongs to —
    /// the query lists those as `+anon` / `+authenticated`).
    fn applies(&self, role: &str) -> bool {
        self.roles.iter().any(|x| x == "public" || x == role || x.strip_prefix('+') == Some(role))
    }

    fn covers(&self, cmd: &str) -> bool {
        self.cmd == "*" || self.cmd == cmd
    }
}

/// rls_policy_always_true (writes anyone may do), rls_policy_public_read (reads anyone, or
/// anyone signed in, may do).
pub async fn policies(s: &mut Session<'_>) -> DbResult<Out> {
    let mut out = Out::default();
    if !s.ctx.supabase {
        return Ok(out);
    }
    let sql = format!(
        "SELECT n.nspname, c.relname, p.polname, p.polcmd::text, p.polpermissive,
           coalesce((SELECT string_agg(CASE WHEN r = 0 THEN 'public' WHEN pg_has_role('anon', r, 'USAGE') AND pg_get_userbyid(r) <> 'anon' THEN '+anon'
              WHEN pg_has_role('authenticated', r, 'USAGE') AND pg_get_userbyid(r) <> 'authenticated' THEN '+authenticated' ELSE pg_get_userbyid(r) END, ',') FROM unnest(p.polroles) r), ''),
           coalesce(pg_get_expr(p.polqual, p.polrelid), ''), coalesce(pg_get_expr(p.polwithcheck, p.polrelid), ''),
           c.relrowsecurity, {anon}, {auth},
           {anon_read},
           {auth_read},
           count(*) OVER ()
         FROM pg_policy p JOIN pg_class c ON c.oid = p.polrelid JOIN pg_namespace n ON n.oid = c.relnamespace
         WHERE n.nspname = ANY({schemas})
         ORDER BY 1, 2, 3 LIMIT 5000",
        anon = privs("anon", "c.oid"),
        auth = privs("authenticated", "c.oid"),
        anon_read = cols_with("anon", "c.oid", "SELECT"),
        auth_read = cols_with("authenticated", "c.oid", "SELECT"),
        schemas = exposed_array(&s.ctx)
    );
    let rows = ro1(s, sql).await?;
    let all: Vec<Policy> = rows
        .iter()
        .map(|r| Policy {
            schema: t(r, 0),
            table: t(r, 1),
            name: t(r, 2),
            cmd: t(r, 3),
            permissive: b(r, 4),
            roles: list(&t(r, 5)),
            qual: t(r, 6),
            check: t(r, 7),
        })
        .collect();
    let truthy = |e: &str| e.is_empty() || classify::always_true(e);
    // A restrictive policy on the same table, command and role that isn't always true closes
    // what a permissive `true` opens (both must pass).
    let restricted = |p: &Policy, role: &str, cmd: &str| {
        all.iter().any(|x| {
            !x.permissive
                && x.schema == p.schema
                && x.table == p.table
                && x.applies(role)
                && (x.cmd == "*" || x.cmd == cmd || cmd == "*")
                && match cmd {
                    "a" => !truthy(&x.check),
                    "r" | "w" | "d" => !truthy(&x.qual),
                    _ => !truthy(&x.qual) || (!x.check.is_empty() && !classify::always_true(&x.check)),
                }
        })
    };
    let mut writes = Vec::new();
    let mut reads = Vec::new();
    for (r, p) in rows.iter().zip(&all) {
        if !b(r, 8) || !p.permissive {
            continue; // RLS off (reported as rls_disabled) or a restrictive policy.
        }
        let (schema, table, cmd) = (&p.schema, &p.table, p.cmd.as_str());
        let anon_privs = list(&t(r, 9));
        let auth_privs = list(&t(r, 10));
        let write_true = match cmd {
            "a" => truthy(&p.check),
            "w" | "d" => truthy(&p.qual),
            "*" => truthy(&p.qual) || (!p.check.is_empty() && classify::always_true(&p.check)),
            _ => false,
        };
        let has = |privs: &[String], c: &str| match c {
            "*" => privs.iter().any(|x| x != "SELECT"),
            other => privs.iter().any(|x| x == cmd_name(other)),
        };
        let target = Target { object: Some(p.name.clone()), ..tbl(schema, table) };
        for (role, privs) in [("anon", &anon_privs), ("authenticated", &auth_privs)] {
            if !p.applies(role) || restricted(p, role, cmd) {
                continue;
            }
            if write_true && has(privs, cmd) {
                writes.push(Finding::new("rls_policy_always_true", Level::Danger, target.clone()).fact("role", role).fact("command", cmd_name(cmd)));
                break;
            }
            if role == "authenticated" && matches!(cmd, "a" | "w" | "d" | "*") && has(privs, cmd) {
                let e = if cmd == "a" { &p.check } else { &p.qual };
                if classify::signed_in_only(e) {
                    writes.push(Finding::new("rls_policy_always_true", Level::Warn, target.clone()).fact("role", role).fact("command", cmd_name(cmd)).fact("signedIn", true));
                }
            }
        }
        if !p.covers("r") {
            continue;
        }
        let reads_all = truthy(&p.qual);
        let anon_selects = anon_privs.iter().any(|x| x == "SELECT");
        let auth_selects = auth_privs.iter().any(|x| x == "SELECT");
        if reads_all && p.applies("anon") && anon_selects && !restricted(p, "anon", "r") {
            s.ctx.anon_readable.insert((schema.clone(), table.clone()));
            let mut f = Finding::new("rls_policy_public_read", Level::Warn, target.clone()).fact("role", "anon");
            let e = email_cols(&t(r, 11));
            if !e.is_empty() {
                f = f.fact("emailColumns", e);
            }
            reads.push(f);
        } else if (reads_all || classify::signed_in_only(&p.qual)) && p.applies("authenticated") && auth_selects && !restricted(p, "authenticated", "r") {
            // Signed in is enough to read every row: on Supabase anyone can sign up.
            let mut f = Finding::new("rls_policy_public_read", Level::Warn, target.clone()).fact("role", "authenticated").fact("signedIn", true);
            let e = email_cols(&t(r, 12));
            if !e.is_empty() {
                f = f.fact("emailColumns", e);
            }
            reads.push(f);
        }
    }
    let (checked, total) = (rows.len() as u64, window_total(&rows, 13));
    counted(out.found("rls_policy_always_true", writes, None, None), checked, total);
    counted(out.found("rls_policy_public_read", reads, None, None), checked, total);
    Ok(out)
}

/// rls_bypass_view: exposed views (and materialized views) the API roles can read that hand
/// over rows those roles couldn't read themselves — tables in a schema the API doesn't expose,
/// tables they have no rights on, or tables whose RLS the view's owner skips. Views on views
/// are followed down to the tables (8 levels).
pub async fn views(s: &mut Session<'_>) -> DbResult<Out> {
    let mut out = Out::default();
    if !s.ctx.supabase {
        return Ok(out);
    }
    let invoker = if s.ctx.pg.version >= 150000 {
        "coalesce(array_to_string(v.reloptions, ','), '') ~* 'security_invoker=(true|on|yes|1)'"
    } else {
        "false"
    };
    let schemas = exposed_array(&s.ctx);
    let sql = format!(
        "WITH RECURSIVE views AS (
           SELECT v.oid, n.nspname, v.relname, v.relkind, v.relowner, {invoker} AS invoker,
                  has_any_column_privilege('anon', v.oid, 'SELECT') AS anon, has_any_column_privilege('authenticated', v.oid, 'SELECT') AS authd
           FROM pg_class v JOIN pg_namespace n ON n.oid = v.relnamespace
           WHERE v.relkind IN ('v','m') AND n.nspname = ANY({schemas})
         ), dep(view_oid, ref_oid, depth) AS (
           SELECT views.oid, d.refobjid, 1 FROM views
             JOIN pg_rewrite rw ON rw.ev_class = views.oid
             JOIN pg_depend d ON d.classid = 'pg_rewrite'::regclass AND d.objid = rw.oid AND d.refclassid = 'pg_class'::regclass AND d.refobjid <> views.oid
           UNION
           SELECT dep.view_oid, d.refobjid, dep.depth + 1 FROM dep
             JOIN pg_class rc ON rc.oid = dep.ref_oid AND rc.relkind = 'v'
             JOIN pg_rewrite rw ON rw.ev_class = dep.ref_oid
             JOIN pg_depend d ON d.classid = 'pg_rewrite'::regclass AND d.objid = rw.oid AND d.refclassid = 'pg_class'::regclass AND d.refobjid <> dep.ref_oid
           WHERE dep.depth < 8
         )
         SELECT views.nspname, views.relname, views.relkind::text, views.invoker, views.anon, views.authd,
           coalesce((SELECT string_agg(DISTINCT tn.nspname || '.' || tc.relname || chr(31) ||
               CASE WHEN NOT (tn.nspname = ANY({schemas})) THEN 'hidden'
                    WHEN NOT has_any_column_privilege({role}, tc.oid, 'SELECT') THEN 'noaccess'
                    -- A whole-row reference (`to_jsonb(t)`, `row_to_json(t)`, `f(t)`, `t::text`) is
                    -- a Var with varattno 0 typed as the table's row type; pg_depend only records the whole
                    -- table for it, so look for it in the rules and count every column the role may not read.
                    WHEN NOT has_table_privilege({role}, tc.oid, 'SELECT') AND wc.cols IS NOT NULL THEN 'whole' || chr(29) || wc.cols
                    WHEN NOT has_table_privilege({role}, tc.oid, 'SELECT') AND hc.cols IS NOT NULL THEN 'cols' || chr(29) || hc.cols
                    WHEN tc.relrowsecurity AND (o.rolsuper OR o.rolbypassrls OR (tc.relowner = views.relowner AND NOT tc.relforcerowsecurity)) THEN 'rls'
                      || chr(29) || CASE WHEN rp.restrictive THEN 'R' ELSE '' END || chr(29) || coalesce(rp.quals, '')
                    ELSE 'open' END, chr(30))
              FROM dep JOIN pg_class tc ON tc.oid = dep.ref_oid JOIN pg_namespace tn ON tn.oid = tc.relnamespace
              JOIN pg_roles o ON o.oid = views.relowner
              -- Columns of the table the view (or a view it reads) uses, in its
              -- output or in an expression, that the role may not read on the table itself.
              LEFT JOIN LATERAL (
                SELECT string_agg(DISTINCT a.attname, ',') AS cols
                FROM pg_rewrite rw2
                  JOIN pg_depend d2 ON d2.classid = 'pg_rewrite'::regclass AND d2.objid = rw2.oid
                  JOIN pg_attribute a ON a.attrelid = tc.oid AND a.attnum = d2.refobjsubid
                WHERE (rw2.ev_class = views.oid OR rw2.ev_class IN (SELECT dd.ref_oid FROM dep dd WHERE dd.view_oid = views.oid))
                  AND d2.refclassid = 'pg_class'::regclass AND d2.refobjid = tc.oid AND d2.refobjsubid > 0
                  AND NOT a.attisdropped AND NOT has_column_privilege({role}, tc.oid, a.attnum, 'SELECT')
              ) hc ON true
              LEFT JOIN LATERAL (
                SELECT string_agg(a.attname, ',' ORDER BY a.attnum) AS cols
                FROM pg_attribute a
                WHERE a.attrelid = tc.oid AND a.attnum > 0 AND NOT a.attisdropped
                  AND NOT has_column_privilege({role}, tc.oid, a.attnum, 'SELECT')
                  AND EXISTS (SELECT 1 FROM pg_rewrite rw3
                    WHERE (rw3.ev_class = views.oid OR rw3.ev_class IN (SELECT dd.ref_oid FROM dep dd WHERE dd.view_oid = views.oid))
                      AND rw3.ev_action::text ~ (':varattno 0 :vartype ' || tc.reltype::oid::text || '[ }}]'))
              ) wc ON NOT has_table_privilege({role}, tc.oid, 'SELECT')
              -- The table's own SELECT policies for the role (an always-true one
              -- lets the role read every row anyway) and whether a restrictive one applies.
              LEFT JOIN LATERAL (
                SELECT string_agg(coalesce(pg_get_expr(p.polqual, p.polrelid), 'false'), chr(28)) FILTER (WHERE p.polpermissive) AS quals,
                       bool_or(NOT p.polpermissive) AS restrictive
                FROM pg_policy p
                WHERE p.polrelid = tc.oid AND p.polcmd IN ('r', '*')
                  AND EXISTS (SELECT 1 FROM unnest(p.polroles) pr WHERE pr = 0 OR pg_has_role({role}, pr, 'USAGE'))
              ) rp ON true
              WHERE dep.view_oid = views.oid AND tc.relkind IN ('r','p','f','m')), ''),
           coalesce((SELECT string_agg(a.attname, ',' ORDER BY a.attnum) FROM pg_attribute a WHERE a.attrelid = views.oid AND a.attnum > 0 AND NOT a.attisdropped), ''),
           count(*) OVER ()
         FROM views WHERE views.anon OR views.authd
         ORDER BY 1, 2 LIMIT 2000",
        role = "CASE WHEN views.anon THEN 'anon' ELSE 'authenticated' END"
    );
    let rows = ro1(s, sql).await?;
    let mut found = Vec::new();
    for r in &rows {
        let (schema, name, kind) = (t(r, 0), t(r, 1), t(r, 2));
        let materialized = kind == "m";
        if b(r, 3) && !materialized {
            continue; // security_invoker: reads with the caller's rights.
        }
        let roles: Vec<&str> = [("anon", b(r, 4)), ("authenticated", b(r, 5))].iter().filter(|x| x.1).map(|x| x.0).collect();
        let (mut hidden, mut noaccess, mut rls) = (Vec::new(), Vec::new(), Vec::new());
        let (mut cols_hidden, mut col_tables, mut rls_open) = (Vec::new(), Vec::new(), Vec::new());
        let mut whole = Vec::new();
        for item in t(r, 6).split('\u{1e}').filter(|x| !x.is_empty()) {
            let (table, state) = item.split_once('\u{1f}').unwrap_or((item, ""));
            let mut parts = state.split('\u{1d}');
            match parts.next().unwrap_or_default() {
                "hidden" => hidden.push(table.to_owned()),
                "noaccess" => noaccess.push(table.to_owned()),
                "whole" => {
                    whole.push(table.to_owned());
                    col_tables.push(table.to_owned());
                    cols_hidden.extend(parts.next().unwrap_or_default().split(',').filter(|c| !c.is_empty()).map(|c| format!("{table}.{c}")));
                }
                "cols" => {
                    col_tables.push(table.to_owned());
                    cols_hidden.extend(parts.next().unwrap_or_default().split(',').filter(|c| !c.is_empty()).map(|c| format!("{table}.{c}")));
                }
                "rls" => {
                    // Its own policy lets the role read every row (and nothing restricts it):
                    // the view hands out no more than the table does.
                    let restrictive = parts.next() == Some("R");
                    let open = !restrictive && parts.next().unwrap_or_default().split('\u{1c}').any(|q| !q.is_empty() && classify::always_true(q));
                    if open {
                        rls_open.push(table.to_owned());
                    } else {
                        rls.push(table.to_owned());
                    }
                }
                _ => {}
            }
        }
        let bypass = !(hidden.is_empty() && noaccess.is_empty() && col_tables.is_empty() && rls.is_empty());
        if !bypass && rls_open.is_empty() {
            continue; // every table is one the role can read in full anyway
        }
        let mut tables: Vec<String> = hidden.iter().chain(&noaccess).chain(&col_tables).chain(&rls).chain(&rls_open).cloned().collect();
        tables.sort();
        tables.dedup();
        let columns: Vec<String> = t(r, 7).split(',').filter(|c| !c.is_empty()).map(str::to_owned).collect();
        let mut f = Finding::new("rls_bypass_view", Level::Danger, Target { object: Some(name.clone()), ..tbl(&schema, &name) })
            .fact("tables", tables.into_iter().take(20).collect::<Vec<_>>())
            .fact("roles", roles)
            .fact("columns", columns.iter().take(30).cloned().collect::<Vec<_>>());
        if !hidden.is_empty() {
            f = f.fact("hiddenTables", hidden.into_iter().take(20).collect::<Vec<_>>());
        }
        if !noaccess.is_empty() {
            f = f.fact("noAccessTables", noaccess.into_iter().take(20).collect::<Vec<_>>());
        }
        if !rls.is_empty() {
            f = f.fact("rlsTables", rls.into_iter().take(20).collect::<Vec<_>>());
        }
        if !cols_hidden.is_empty() {
            cols_hidden.sort();
            cols_hidden.dedup();
            f = f.fact("noAccessColumns", cols_hidden.into_iter().take(30).collect::<Vec<_>>());
        }
        if !whole.is_empty() {
            whole.sort();
            whole.dedup();
            f = f.fact("wholeRowTables", whole.into_iter().take(20).collect::<Vec<_>>());
        }
        if !bypass {
            // Only tables whose policies let the role read everything anyway — a
            // suggestion (make the view check the caller's rights), not a bypass.
            f.level = Level::Warn;
            f = f.fact("openRlsTables", rls_open.into_iter().take(20).collect::<Vec<_>>());
        }
        let e = email_cols(&columns.join(","));
        if !e.is_empty() {
            f = f.fact("emailColumns", e);
        }
        if materialized {
            f = f.fact("materialized", true);
        } else if s.ctx.pg.version < 150000 {
            f = f.fact("noInvokerOption", true);
        }
        found.push(f);
    }
    let (checked, total) = (rows.len() as u64, window_total(&rows, 8));
    counted(out.found("rls_bypass_view", found, None, None), checked, total);
    Ok(out)
}

/// rls_bypass_function: SECURITY DEFINER functions the API roles may call.
pub async fn functions(s: &mut Session<'_>) -> DbResult<Out> {
    let mut out = Out::default();
    if !s.ctx.supabase {
        return Ok(out);
    }
    let sql = format!(
        "SELECT n.nspname, p.proname, pg_get_function_identity_arguments(p.oid),
           has_function_privilege('anon', p.oid, 'EXECUTE'), has_function_privilege('authenticated', p.oid, 'EXECUTE'),
           coalesce(array_to_string(p.proconfig, ','), '') ~ 'search_path=',
           count(*) OVER ()
         FROM pg_proc p JOIN pg_namespace n ON n.oid = p.pronamespace
         WHERE p.prosecdef AND p.prokind = 'f' AND n.nspname = ANY({schemas})
           AND p.prorettype NOT IN ('trigger'::regtype, 'event_trigger'::regtype)
           AND NOT EXISTS (SELECT 1 FROM pg_depend d WHERE d.classid = 'pg_proc'::regclass AND d.objid = p.oid AND d.deptype = 'e')
         ORDER BY 1, 2 LIMIT 2000",
        schemas = exposed_array(&s.ctx)
    );
    let rows = ro1(s, sql).await?;
    let mut found = Vec::new();
    for r in &rows {
        let (anon, authd) = (b(r, 3), b(r, 4));
        if !anon && !authd {
            continue;
        }
        let (schema, name, args) = (t(r, 0), t(r, 1), t(r, 2));
        let mut f = Finding::new(
            "rls_bypass_function",
            if anon { Level::Danger } else { Level::Warn },
            Target { schema: Some(schema), object: Some(format!("{name}({args})")), ..Default::default() },
        )
        .fact("roles", if anon { vec!["anon", "authenticated"] } else { vec!["authenticated"] })
        .fact("function", name.clone())
        .fact("args", args.clone());
        if !b(r, 5) {
            f = f.fact("noSearchPath", true);
        }
        found.push(f);
    }
    let (checked, total) = (rows.len() as u64, window_total(&rows, 6));
    counted(out.found("rls_bypass_function", found, None, None), checked, total);
    Ok(out)
}

/// no_primary_key, fk_without_index.
pub async fn structure(s: &mut Session<'_>) -> DbResult<Out> {
    let mut out = Out::default();
    let us = user_schemas(&s.ctx, "n");
    let pk = format!(
        "SELECT n.nspname, c.relname, greatest(c.reltuples, 0)::bigint,
           EXISTS (SELECT 1 FROM pg_index i WHERE i.indrelid = c.oid AND i.indisunique AND i.indpred IS NULL AND i.indexprs IS NULL
              AND NOT EXISTS (SELECT 1 FROM unnest(i.indkey::int2[]) k JOIN pg_attribute a ON a.attrelid = c.oid AND a.attnum = k WHERE NOT a.attnotnull)),
           coalesce((SELECT string_agg(ic.relname, ',') FROM pg_index i JOIN pg_class ic ON ic.oid = i.indexrelid WHERE i.indrelid = c.oid AND i.indisunique), ''),
           coalesce((SELECT string_agg(a.attname, ',' ORDER BY a.attnum) FROM pg_attribute a WHERE a.attrelid = c.oid AND a.attnum > 0 AND NOT a.attisdropped AND a.attname IN ('id','uuid')), ''),
           count(*) OVER ()
         FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
         WHERE c.relkind IN ('r','p') AND NOT c.relispartition AND {us} AND {ext}
           AND NOT EXISTS (SELECT 1 FROM pg_constraint k WHERE k.conrelid = c.oid AND k.contype = 'p')
         ORDER BY 1, 2 LIMIT 5000",
        ext = not_extension("c")
    );
    let fk = format!(
        "SELECT n.nspname, c.relname, k.conname, greatest(c.reltuples, 0)::bigint,
           (SELECT string_agg(a.attname, ',' ORDER BY x.ord) FROM unnest(k.conkey) WITH ORDINALITY x(att, ord) JOIN pg_attribute a ON a.attrelid = k.conrelid AND a.attnum = x.att),
           rn.nspname || '.' || rc.relname,
           count(*) OVER ()
         FROM pg_constraint k JOIN pg_class c ON c.oid = k.conrelid JOIN pg_namespace n ON n.oid = c.relnamespace
           JOIN pg_class rc ON rc.oid = k.confrelid JOIN pg_namespace rn ON rn.oid = rc.relnamespace
         WHERE k.contype = 'f' AND NOT c.relispartition AND {us}
           AND NOT EXISTS (SELECT 1 FROM pg_index i WHERE i.indrelid = k.conrelid AND i.indpred IS NULL
             AND (SELECT array_agg(u.k2 ORDER BY u.o) FROM unnest(i.indkey::int2[]) WITH ORDINALITY u(k2, o) WHERE u.o <= array_length(k.conkey, 1)) @> k.conkey
             AND (SELECT array_agg(u.k2 ORDER BY u.o) FROM unnest(i.indkey::int2[]) WITH ORDINALITY u(k2, o) WHERE u.o <= array_length(k.conkey, 1)) <@ k.conkey)
         ORDER BY 1, 2, 3 LIMIT 5000"
    );
    let conn = s.conn().await?;
    let rel = conn.relational()?.clone();
    let sets = ro(rel.as_ref(), &[pk, fk]).await?;
    let mut it = sets.into_iter();
    let pk_rows = it.next().unwrap_or_default();
    let fk_rows = it.next().unwrap_or_default();
    let mut nopk = Vec::new();
    for r in &pk_rows {
        if b(r, 3) {
            continue; // a unique key over NOT NULL columns works as one
        }
        let mut f = Finding::new("no_primary_key", Level::Warn, tbl(&t(r, 0), &t(r, 1))).fact("rows", n(r, 2));
        let u = t(r, 4);
        if !u.is_empty() {
            f = f.fact("nullableUnique", list(&u));
        }
        let idc = t(r, 5);
        if !idc.is_empty() {
            f = f.fact("idColumn", idc.split(',').next().unwrap_or_default().to_owned());
        }
        nopk.push(f);
    }
    let tables = s.ctx.pg.tables;
    // Rows past the LIMIT weren't listed: counted in `more` (so nothing of them is "fixed").
    let unlisted = window_total(&pk_rows, 6).saturating_sub(pk_rows.len() as u64);
    out.found("no_primary_key", nopk, Some(tables), Some(tables)).more += unlisted;
    let mut nofk = Vec::new();
    let mut small = 0u64;
    for r in &fk_rows {
        if n(r, 3) < 1000 {
            small += 1;
            continue;
        }
        nofk.push(
            Finding::new("fk_without_index", Level::Warn, Target { object: Some(t(r, 2)), ..tbl(&t(r, 0), &t(r, 1)) })
                .fact("columns", t(r, 4).split(',').map(str::to_owned).collect::<Vec<_>>())
                .fact("references", t(r, 5))
                .fact("rows", n(r, 3)),
        );
    }
    let unlisted = window_total(&fk_rows, 6).saturating_sub(fk_rows.len() as u64);
    let r = out.found("fk_without_index", nofk, Some(tables), Some(tables));
    r.more += unlisted;
    if small > 0 {
        r.facts.insert("smallSkipped".into(), small.into());
    }
    Ok(out)
}

/// seq_scan_heavy, from `pg_stat_user_tables` (read before any sampling of this run).
pub async fn seq_scan(s: &mut Session<'_>) -> DbResult<Out> {
    let mut out = Out::default();
    let us = user_schemas(&s.ctx, "n");
    let sql = format!(
        "SELECT st.schemaname, st.relname, st.seq_scan, coalesce(st.idx_scan, 0), st.seq_tup_read,
           greatest(c.reltuples::bigint, st.n_live_tup),
           coalesce((SELECT extract(epoch FROM stats_reset)::bigint FROM pg_stat_database WHERE datname = current_database()), 0),
           count(*) OVER ()
         FROM pg_stat_user_tables st JOIN pg_class c ON c.oid = st.relid JOIN pg_namespace n ON n.oid = c.relnamespace
         WHERE {us} AND greatest(c.reltuples::bigint, st.n_live_tup) >= 100000 AND st.seq_scan >= 1000
           AND st.seq_scan > 10 * (coalesce(st.idx_scan, 0) + 1) AND st.seq_tup_read / greatest(st.seq_scan, 1) >= 10000
         ORDER BY st.seq_tup_read DESC LIMIT 500"
    );
    let rows = ro1(s, sql).await?;
    let found: Vec<Finding> = rows
        .iter()
        .map(|r| {
            let mut f = Finding::new("seq_scan_heavy", Level::Warn, tbl(&t(r, 0), &t(r, 1)))
                .fact("seqScan", n(r, 2))
                .fact("idxScan", n(r, 3))
                .fact("rows", n(r, 5))
                .fact("avgRowsPerScan", n(r, 4) / n(r, 2).max(1));
            if n(r, 6) > 0 {
                f = f.fact("statsSince", n(r, 6) * 1000);
            }
            f
        })
        .collect();
    let tables = s.ctx.pg.tables;
    let unlisted = window_total(&rows, 7).saturating_sub(rows.len() as u64);
    out.found("seq_scan_heavy", found, Some(tables), Some(tables)).more += unlisted;
    Ok(out)
}

/// trust_auth (needs a superuser to read `pg_hba_file_rules`), and the listen setting.
pub async fn access(s: &mut Session<'_>) -> DbResult<Out> {
    let mut out = Out::default();
    // The listen setting is only evidence; not being able to read it changes nothing.
    if let Ok(r) = ro1(s, "SELECT current_setting('listen_addresses', true) LIMIT 1".to_owned()).await {
        s.ctx.server_bind = r.first().map(|x| t(x, 0)).filter(|x| !x.is_empty());
    }
    if s.ctx.pg.version > 0 && s.ctx.pg.version < 100000 {
        out.not_checked("trust_auth", Reason::UnsupportedVersion, Some("PostgreSQL 10"));
        return Ok(out);
    }
    let sql = "SELECT line_number, type, coalesce(array_to_string(database, ','), ''), coalesce(array_to_string(user_name, ','), ''),
                 coalesce(address, ''), coalesce(netmask, ''), count(*) OVER ()
               FROM pg_hba_file_rules WHERE auth_method = 'trust' ORDER BY line_number LIMIT 200";
    match ro1(s, sql.to_owned()).await {
        Ok(rows) => {
            let mut found = Vec::new();
            let mut local = 0u64;
            for r in &rows {
                let (kind, addr) = (t(r, 1), t(r, 4));
                let loopback = matches!(addr.as_str(), "127.0.0.1" | "::1" | "localhost" | "samehost") || addr.starts_with("127.");
                if kind == "local" || loopback {
                    local += 1;
                    continue;
                }
                found.push(
                    Finding::new("trust_auth", Level::Danger, Target { setting: Some("pg_hba.conf".into()), line: u32::try_from(n(r, 0)).ok(), ..Default::default() })
                        .fact("address", if addr.is_empty() { "all".to_owned() } else { addr })
                        .fact("databases", t(r, 2))
                        .fact("users", t(r, 3)),
                );
            }
            let unlisted = window_total(&rows, 6).saturating_sub(rows.len() as u64);
            let r = out.found("trust_auth", found, Some(rows.len() as u64), None);
            r.more += unlisted;
            if local > 0 {
                r.facts.insert("localTrust".into(), local.into());
            }
        }
        Err(e) => out.failed("trust_auth", &e),
    }
    Ok(out)
}

/// superuser_account, from the context step.
pub fn account(ctx: &Ctx) -> Out {
    let mut out = Out::default();
    if ctx.pg.user.is_empty() {
        out.not_checked("superuser_account", Reason::Unreadable, None);
        return out;
    }
    // Not a superuser but BYPASSRLS (Supabase's own `postgres` role is like this): every RLS
    // policy is skipped for it all the same. CREATEROLE alone: it can make accounts, change
    // other accounts' passwords and (before PostgreSQL 16) join any non-superuser role,
    // including the ones that own the tables — more than an app needs.
    if ctx.pg.superuser || ctx.pg.bypassrls || ctx.pg.createrole {
        let mut f = Finding::new("superuser_account", Level::Warn, Target { setting: Some(ctx.pg.user.clone()), ..Default::default() })
            .fact("superuser", ctx.pg.superuser)
            .fact("bypassrls", ctx.pg.bypassrls)
            .fact("createrole", ctx.pg.createrole);
        if let Some(p) = &ctx.project {
            f = f.fact("projectSource", p.source.clone());
        }
        if ctx.supabase {
            f = f.fact("supabase", true);
        }
        out.found("superuser_account", vec![f], None, None);
    } else {
        out.push(CheckResult::ok("superuser_account"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arrays_and_owner() {
        assert_eq!(list("{anon,authenticated}"), vec!["anon", "authenticated"]);
        assert_eq!(list("SELECT,INSERT"), vec!["SELECT", "INSERT"]);
        assert!(list("").is_empty());
        assert_eq!(owner_column("id,user_id").as_deref(), Some("user_id"));
        assert_eq!(owner_column("id"), None);
    }
}
