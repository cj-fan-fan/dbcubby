//! MySQL checks. The run's own connection gets a statement limit and a short lock wait; every
//! step reads in `START TRANSACTION READ ONLY … ROLLBACK`.

#![deny(clippy::indexing_slicing, clippy::string_slice, clippy::unwrap_used, clippy::expect_used)]

use super::model::{CheckResult, Finding, Level, Reason, Target};
use super::pg::{b, list, n, t};
use super::{sql_lit, Out, Session, MAX_TABLES, STATEMENT_TIMEOUT};
use crate::drivers::DbKind;
use crate::error::{DbError, DbResult};
use crate::value::Cell;

const SYSTEM_DBS: &[&str] = &["mysql", "information_schema", "performance_schema", "sys"];

async fn exec(s: &mut Session<'_>, sql: &str) -> DbResult<Vec<Vec<Cell>>> {
    let conn = s.conn().await?;
    let rel = conn.relational()?.clone();
    let mut sets = rel.execute(sql, 100_000).await?;
    Ok(if sets.is_empty() { Vec::new() } else { sets.swap_remove(0).rows })
}

/// One read as a prepared statement (`COM_STMT_PREPARE` takes a single statement, so a second
/// one in the text is refused by the server, whatever the client allows).
async fn exec_one(s: &mut Session<'_>, sql: &str) -> DbResult<Vec<Vec<Cell>>> {
    let conn = s.conn().await?;
    let rel = conn.relational()?.clone();
    let mut sets = rel.execute_params(sql, Vec::new(), 100_000).await?;
    Ok(if sets.is_empty() { Vec::new() } else { sets.swap_remove(0).rows })
}

/// Runs `stmts` in one read-only transaction.
pub async fn ro(s: &mut Session<'_>, stmts: &[String]) -> DbResult<Vec<Vec<Vec<Cell>>>> {
    // MySQL's READ ONLY transaction refuses writes to tables, but a DDL statement (CREATE,
    // ALTER, DROP…) commits it implicitly and runs anyway — so only reads are sent at all.
    if let Some(st) = stmts.iter().find(|st| !matches!(crate::drivers::leading_keyword(st).as_str(), "SELECT" | "SHOW" | "WITH")) {
        return Err(DbError::internal(format!("the health check is read-only and doesn't send {}", crate::drivers::leading_keyword(st))));
    }
    // One statement each — `SELECT 1; CREATE TABLE …` would get the DDL past the
    // check above. Refused here, and each read goes as a prepared statement, which the server
    // only takes one statement for.
    if stmts.iter().any(|st| crate::transaction::statement_count(DbKind::Mysql, st) != 1) {
        return Err(DbError::internal("the health check sends one statement at a time"));
    }
    exec(s, "START TRANSACTION READ ONLY").await?;
    let mut out = Vec::new();
    let mut err = None;
    for st in stmts {
        match exec_one(s, st).await {
            Ok(r) => out.push(r),
            Err(e) => {
                err = Some(e);
                break;
            }
        }
    }
    let _ = exec(s, "ROLLBACK").await;
    match err {
        Some(e) => Err(e),
        None => Ok(out),
    }
}

pub async fn ro1(s: &mut Session<'_>, stmt: String) -> DbResult<Vec<Vec<Cell>>> {
    Ok(ro(s, &[stmt]).await?.into_iter().next().unwrap_or_default())
}

pub async fn context(s: &mut Session<'_>) -> DbResult<Out> {
    // Session limits on the run's own connection (closed at the end of the run), before any
    // check reads. Without the time limit nothing is checked: a check must not run on without
    // one. Its name depends on the server.
    let version = exec(s, "SELECT VERSION()").await?.first().map(|r| t(r, 0)).unwrap_or_default();
    let mariadb = version.to_ascii_lowercase().contains("mariadb");
    if let Err(e) = exec(s, &super::mysql_statement_limit(mariadb, STATEMENT_TIMEOUT)).await {
        let why = e.message.lines().next().unwrap_or_default().to_owned();
        return Err(DbError::config(tr!(HEALTH_NO_STATEMENT_TIME_LIMIT, why)));
    }
    exec(s, "SET SESSION lock_wait_timeout = 2").await.ok();
    let rows = ro1(s, "SELECT VERSION(), CURRENT_USER(), DATABASE()".to_owned()).await?;
    let row = rows.first().cloned().unwrap_or_default();
    s.ctx.server_version = Some(t(&row, 0)).filter(|v| !v.is_empty());
    s.ctx.pg.user = t(&row, 1);
    if s.ctx.database.is_empty() {
        let cur = t(&row, 2);
        s.ctx.database = if cur.is_empty() {
            let list = format!(
                "SELECT SCHEMA_NAME FROM information_schema.SCHEMATA WHERE SCHEMA_NAME NOT IN ({}) ORDER BY 1 LIMIT 1",
                SYSTEM_DBS.iter().map(|d| format!("'{d}'")).collect::<Vec<_>>().join(",")
            );
            ro1(s, list).await?.first().map(|r| t(r, 0)).unwrap_or_default()
        } else {
            cur
        };
    }
    if let Ok(r) = exec(s, "SHOW SESSION STATUS LIKE 'Ssl_cipher'").await {
        s.ctx.tls_used = Some(r.first().map(|x| !t(x, 1).is_empty()).unwrap_or(false));
    }
    if let Ok(r) = exec(s, "SELECT @@bind_address").await {
        s.ctx.server_bind = r.first().map(|x| t(x, 0)).filter(|x| !x.is_empty());
    }
    Ok(Out::default())
}

fn local_host(h: &str) -> bool {
    matches!(h, "localhost" | "127.0.0.1" | "::1")
}

/// MariaDB 10.4 and later keep accounts in `mysql.global_priv` as JSON: `mysql.user` is a view
/// without the account lock, and lists roles. Locked accounts, roles and those requiring a
/// client certificate are left out; a `mysql_native_password` without a password counts also
/// as one of several ways in (`IDENTIFIED VIA unix_socket OR mysql_native_password`).
/// `JSON_VALUE` gives a JSON true as '1'.
const MARIADB_EMPTY_PASSWORD: &str = "SELECT User, Host FROM mysql.global_priv
   WHERE COALESCE(JSON_VALUE(Priv, '$.is_role'), '') NOT IN ('1', 'true')
     AND COALESCE(JSON_VALUE(Priv, '$.account_locked'), '') NOT IN ('1', 'true')
     AND COALESCE(JSON_VALUE(Priv, '$.ssl_type'), '0') NOT IN ('2', '3')
     AND ((COALESCE(JSON_VALUE(Priv, '$.plugin'), '') IN ('mysql_native_password', '')
           AND COALESCE(JSON_VALUE(Priv, '$.authentication_string'), '') = '')
       OR JSON_CONTAINS(COALESCE(JSON_EXTRACT(Priv, '$.auth_or'), '[]'), '{\"plugin\": \"mysql_native_password\", \"authentication_string\": \"\"}'))
   ORDER BY User, Host LIMIT 200";

/// empty_password_account (needs read access to `mysql.user`, on MariaDB `mysql.global_priv`;
/// only user and host are read). Accounts signing in with a client certificate or an outside
/// plugin (socket, PAM, LDAP) have no password by design and are left out, as are locked
/// accounts and MariaDB's roles.
pub async fn access(s: &mut Session<'_>) -> DbResult<Out> {
    let mut out = Out::default();
    let mariadb = s.ctx.server_version.as_deref().is_some_and(|v| v.to_ascii_lowercase().contains("mariadb"));
    let q = |locked: bool| {
        format!(
            "SELECT user, host FROM mysql.user WHERE (authentication_string = '' OR authentication_string IS NULL)
               AND plugin IN ('mysql_native_password', 'caching_sha2_password', 'sha256_password', '')
               AND ssl_type NOT IN ('X509', 'SPECIFIED'){} ORDER BY user, host LIMIT 200",
            if locked { " AND account_locked = 'N'" } else { "" }
        )
    };
    // MariaDB before 10.4 keeps the native password hash in `Password`, and lists roles.
    let old_mariadb = "SELECT user, host FROM mysql.user WHERE is_role = 'N'
       AND (authentication_string = '' OR authentication_string IS NULL) AND (Password = '' OR Password IS NULL)
       AND plugin IN ('mysql_native_password', '') AND ssl_type NOT IN ('X509', 'SPECIFIED') ORDER BY user, host LIMIT 200";
    let number = crate::drivers::mysql::error_number;
    let rows = if mariadb {
        match ro1(s, MARIADB_EMPTY_PASSWORD.to_owned()).await {
            // Before 10.4: no global_priv.
            Err(e) if number(&e) == Some(1146) => ro1(s, old_mariadb.to_owned()).await,
            r => r,
        }
    } else {
        match ro1(s, q(true)).await {
            // MySQL before 5.7.6: no account lock.
            Err(e) if number(&e) == Some(1054) => ro1(s, q(false)).await,
            r => r,
        }
    };
    match rows {
        Ok(rows) => {
            let found: Vec<Finding> = rows
                .iter()
                .map(|r| {
                    let (user, host) = (t(r, 0), t(r, 1));
                    let level = if local_host(&host) { Level::Warn } else { Level::Danger };
                    Finding::new("empty_password_account", level, Target { setting: Some(format!("'{user}'@'{host}'")), ..Default::default() }).fact("host", host)
                })
                .collect();
            out.found("empty_password_account", found, None, None);
        }
        Err(e) => out.failed("empty_password_account", &e),
    }
    Ok(out)
}

/// What `SHOW GRANTS` says about the account.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Grants {
    /// `GRANT ALL PRIVILEGES ON *.*`.
    pub all: bool,
    pub sup: bool,
    /// On every database: a write privilege together with one that reaches past the data
    /// (making accounts, handing out rights, files, shutting down, `*_ADMIN`): an admin
    /// account even without the words ALL or SUPER (MySQL 8 lists `GRANT ALL` as a list, and
    /// SUPER is going away).
    pub admin: bool,
    /// Those reaching privileges, for the evidence.
    pub powers: Vec<String>,
}

pub fn grants_superuser(grants: &[String]) -> Grants {
    let mut g = Grants::default();
    let mut write = false;
    for line in grants {
        let u = line.to_ascii_uppercase();
        if !u.contains(" ON *.* ") {
            continue;
        }
        if u.starts_with("GRANT ALL PRIVILEGES ON") || u.starts_with("GRANT ALL ON") {
            g.all = true;
        }
        if u.contains(" WITH GRANT OPTION") && !g.powers.iter().any(|p| p == "GRANT OPTION") {
            g.powers.push("GRANT OPTION".to_owned());
        }
        let privs = u.strip_prefix("GRANT ").and_then(|r| r.split(" ON ").next()).unwrap_or_default();
        for p in privs.split(',').map(str::trim).filter(|p| !p.is_empty()) {
            let p = p.trim_matches('`');
            if p == "SUPER" {
                g.sup = true;
            }
            if matches!(p, "INSERT" | "UPDATE" | "DELETE" | "CREATE" | "DROP" | "ALTER" | "ALL" | "ALL PRIVILEGES") {
                write = true;
            }
            let reaching = matches!(p, "SUPER" | "CREATE USER" | "FILE" | "SHUTDOWN" | "GRANT OPTION" | "RELOAD") || p.ends_with("_ADMIN");
            if reaching && g.powers.len() < 10 && !g.powers.iter().any(|x| x == p) {
                g.powers.push(p.to_owned());
            }
        }
    }
    g.admin = g.all || g.sup || (write && !g.powers.is_empty());
    g
}

pub async fn account(s: &mut Session<'_>) -> DbResult<Out> {
    let mut out = Out::default();
    match exec(s, "SHOW GRANTS").await {
        Ok(rows) => {
            let grants: Vec<String> = rows.iter().map(|r| t(r, 0)).collect();
            let g = grants_superuser(&grants);
            let user = s.ctx.pg.user.clone();
            let root = user.split('@').next().is_some_and(|u| u == "root" || u == "`root`" || u == "'root'");
            if g.admin || root {
                let mut f = Finding::new("superuser_account", Level::Warn, Target { setting: Some(user), ..Default::default() })
                    .fact("allPrivileges", g.all)
                    .fact("super", g.sup)
                    .fact("root", root);
                if !g.powers.is_empty() {
                    f = f.fact("privileges", g.powers.clone());
                }
                if let Some(p) = &s.ctx.project {
                    f = f.fact("projectSource", p.source.clone());
                }
                out.found("superuser_account", vec![f], None, None);
            } else {
                out.push(CheckResult::ok("superuser_account"));
            }
        }
        Err(e) => out.failed("superuser_account", &e),
    }
    Ok(out)
}

/// no_primary_key (InnoDB indexes foreign keys by itself, so no foreign key check here).
pub async fn structure(s: &mut Session<'_>) -> DbResult<Out> {
    let mut out = Out::default();
    let db = sql_lit(DbKind::Mysql, &s.ctx.database);
    if s.ctx.database.is_empty() {
        out.not_checked("no_primary_key", Reason::Error, Some("no database"));
        return Ok(out);
    }
    let count = format!("SELECT COUNT(*) FROM information_schema.TABLES WHERE TABLE_SCHEMA = {db} AND TABLE_TYPE = 'BASE TABLE'");
    let names = format!(
        "SELECT TABLE_NAME FROM information_schema.TABLES WHERE TABLE_SCHEMA = {db} AND TABLE_TYPE = 'BASE TABLE' ORDER BY TABLE_NAME LIMIT {MAX_TABLES}"
    );
    let sets = ro(s, &[count, names.clone()]).await?;
    let total = sets.first().and_then(|r| r.first()).map(|r| n(r, 0)).unwrap_or(0).max(0) as u64;
    let pk = format!(
        "SELECT t.TABLE_NAME, IFNULL(t.TABLE_ROWS, 0),
           EXISTS (SELECT 1 FROM information_schema.STATISTICS st WHERE st.TABLE_SCHEMA = t.TABLE_SCHEMA AND st.TABLE_NAME = t.TABLE_NAME AND st.NON_UNIQUE = 0
                   GROUP BY st.INDEX_NAME HAVING SUM(st.NULLABLE = 'YES') = 0 AND SUM(st.COLUMN_NAME IS NULL) = 0),
           IFNULL((SELECT GROUP_CONCAT(DISTINCT st.INDEX_NAME) FROM information_schema.STATISTICS st WHERE st.TABLE_SCHEMA = t.TABLE_SCHEMA AND st.TABLE_NAME = t.TABLE_NAME AND st.NON_UNIQUE = 0), ''),
           EXISTS (SELECT 1 FROM information_schema.COLUMNS c WHERE c.TABLE_SCHEMA = t.TABLE_SCHEMA AND c.TABLE_NAME = t.TABLE_NAME AND c.COLUMN_NAME = 'id')
         FROM information_schema.TABLES t
         WHERE t.TABLE_SCHEMA = {db} AND t.TABLE_TYPE = 'BASE TABLE' AND t.TABLE_NAME IN (SELECT * FROM ({names}) lim)
           AND NOT EXISTS (SELECT 1 FROM information_schema.TABLE_CONSTRAINTS k WHERE k.TABLE_SCHEMA = t.TABLE_SCHEMA AND k.TABLE_NAME = t.TABLE_NAME AND k.CONSTRAINT_TYPE = 'PRIMARY KEY')
         ORDER BY t.TABLE_NAME LIMIT 5000"
    );
    let rows = ro1(s, pk).await?;
    let mut found = Vec::new();
    for r in &rows {
        if b(r, 2) {
            continue;
        }
        let mut f = Finding::new("no_primary_key", Level::Warn, Target { schema: Some(s.ctx.database.clone()), table: Some(t(r, 0)), ..Default::default() }).fact("rows", n(r, 1));
        let u = t(r, 3);
        if !u.is_empty() {
            f = f.fact("nullableUnique", list(&u));
        }
        if b(r, 4) {
            f = f.fact("idColumn", "id");
        }
        found.push(f);
    }
    let checked = total.min(MAX_TABLES as u64);
    let r = out.found("no_primary_key", found, Some(checked), Some(total));
    if total > MAX_TABLES as u64 {
        r.notes.push("capped".to_owned());
    }
    Ok(out)
}

/// seq_scan_heavy, from performance_schema (off or not readable: not checked).
pub async fn seq_scan(s: &mut Session<'_>) -> DbResult<Out> {
    let mut out = Out::default();
    let on = exec(s, "SELECT @@performance_schema").await.ok().and_then(|r| r.first().map(|x| t(x, 0)));
    if on.as_deref() == Some("0") {
        out.not_checked("seq_scan_heavy", Reason::FeatureOff, Some("performance_schema"));
        return Ok(out);
    }
    let db = sql_lit(DbKind::Mysql, &s.ctx.database);
    let sql = format!(
        "SELECT p.OBJECT_NAME,
           SUM(CASE WHEN p.INDEX_NAME IS NULL THEN p.COUNT_READ ELSE 0 END) AS full_rows,
           SUM(CASE WHEN p.INDEX_NAME IS NOT NULL THEN p.COUNT_READ ELSE 0 END) AS idx_rows,
           MAX(IFNULL(t.TABLE_ROWS, 0)) AS table_rows
         FROM performance_schema.table_io_waits_summary_by_index_usage p
         JOIN information_schema.TABLES t ON t.TABLE_SCHEMA = p.OBJECT_SCHEMA AND t.TABLE_NAME = p.OBJECT_NAME
         WHERE p.OBJECT_SCHEMA = {db}
         GROUP BY p.OBJECT_NAME
         HAVING table_rows >= 100000 AND full_rows >= 10 * table_rows AND full_rows > 10 * (idx_rows + 1)
         ORDER BY full_rows DESC LIMIT 500"
    );
    match ro1(s, sql).await {
        Ok(rows) => {
            let found: Vec<Finding> = rows
                .iter()
                .map(|r| {
                    Finding::new("seq_scan_heavy", Level::Warn, Target { schema: Some(s.ctx.database.clone()), table: Some(t(r, 0)), ..Default::default() })
                        .fact("fullScanRows", n(r, 1))
                        .fact("indexRows", n(r, 2))
                        .fact("rows", n(r, 3))
                })
                .collect();
            out.found("seq_scan_heavy", found, None, None);
        }
        Err(e) => out.failed("seq_scan_heavy", &e),
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grants() {
        let g = |v: &[&str]| grants_superuser(&v.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>());
        let ab = |v: &[&str]| { let x = g(v); (x.all, x.sup, x.admin) };
        assert_eq!(ab(&["GRANT ALL PRIVILEGES ON *.* TO `root`@`%` WITH GRANT OPTION"]), (true, false, true));
        assert_eq!(ab(&["GRANT SELECT, SUPER ON *.* TO `a`@`%`"]), (false, true, true));
        assert_eq!(ab(&["GRANT USAGE ON *.* TO `app`@`%`", "GRANT ALL PRIVILEGES ON `shop`.* TO `app`@`%`"]), (false, false, false));
        assert_eq!(ab(&["GRANT SELECT ON *.* TO `ro`@`%`"]), (false, false, false));
        // Admin without the words ALL or SUPER.
        let x = g(&[
            "GRANT SELECT, INSERT, UPDATE, DELETE, CREATE, DROP, RELOAD, SHUTDOWN, PROCESS, FILE, ALTER, CREATE USER ON *.* TO `ns`@`%` WITH GRANT OPTION",
            "GRANT CONNECTION_ADMIN,SYSTEM_VARIABLES_ADMIN ON *.* TO `ns`@`%`",
        ]);
        assert!(x.admin && !x.all && !x.sup);
        assert!(x.powers.contains(&"CREATE USER".to_owned()) && x.powers.contains(&"GRANT OPTION".to_owned()) && x.powers.contains(&"CONNECTION_ADMIN".to_owned()));
        // MySQL 8's GRANT ALL, as a list without SUPER (a later version).
        assert!(g(&["GRANT SELECT, INSERT, UPDATE, DELETE, CREATE, DROP, RELOAD, SHUTDOWN, FILE, CREATE USER ON *.* TO `a`@`%`"]).admin);
        // Read-only with a reaching privilege, or writes on one database only: not admin.
        assert!(!g(&["GRANT SELECT, PROCESS ON *.* TO `mon`@`%`"]).admin);
        assert!(!g(&["GRANT SELECT, REPLICATION_SLAVE_ADMIN ON *.* TO `r`@`%`"]).admin);
        assert!(!g(&["GRANT USAGE ON *.* TO `a`@`%`", "GRANT ALL PRIVILEGES ON `app`.* TO `a`@`%` WITH GRANT OPTION"]).admin);
    }
}
