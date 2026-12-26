//! The SQL tools (PostgreSQL, MySQL, SQLite): structure, samples, read-only queries, plans.
//!
//! Every query an agent writes is checked twice: by [`check_read`] (one statement, a reading
//! keyword, no writing words, locks or side-effect functions) and by the database itself —
//! PostgreSQL and MySQL run it inside a `READ ONLY` transaction that is always rolled back,
//! with the statement timeout set; SQLite opens the file read-only with an authorizer.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value as Json};

use super::access::Sensitive;
use super::guard::sql::{
    called_functions, check_agent_read, check_mariadb_read, check_read, lex, mariadb_refused_call, mysql_system_readable, mysql_system_refs, refused_function,
    Backslash, Dialect, Token, PG_SECRET_RELATIONS, PG_SESSION_TEXT_FUNCTIONS,
};
use super::output::{cut_text, rows_json, DATA_NOTE};
use super::sensitive::{
    check_positions_for, hidden_columns, scrub_error, view_hidden, SensitiveSet, Source, TextRules,
    HIDDEN,
};
use super::{arg_int, arg_str, denied, deny, req_str, Ctx, Reply};
use crate::drivers::{quote_ident, AnyConnection, DbKind, RelationalConnection, TableRef};
use crate::edit::Param;
use crate::error::{DbError, DbResult};
use crate::value::{Cell, QueryResult};

use super::conns::Slot;
use std::sync::Arc;

pub fn dialect(kind: DbKind) -> Dialect {
    Dialect::of(kind).unwrap_or(Dialect::Sqlite)
}

fn q(kind: DbKind) -> char {
    if kind == DbKind::Mysql {
        '`'
    } else {
        '"'
    }
}

/// Placeholder number `n` (1-based) of a dialect.
fn ph(kind: DbKind, n: usize) -> String {
    match kind {
        DbKind::Postgres => format!("${n}"),
        DbKind::Sqlite => format!("?{n}"),
        _ => "?".to_owned(),
    }
}

/// `%text%` for LIKE with `\` escaping the wildcards.
fn like(s: &str) -> String {
    let mut out = String::from("%");
    for c in s.chars() {
        if matches!(c, '%' | '_' | '\\') {
            out.push('\\');
        }
        out.push(c);
    }
    out.push('%');
    out
}

fn like_escape(kind: DbKind) -> &'static str {
    if kind == DbKind::Sqlite {
        " ESCAPE '\\'"
    } else {
        ""
    }
}

pub(super) fn text(c: &Cell) -> Option<String> {
    match c {
        Cell::Text(s) => Some(s.clone()),
        _ => None,
    }
}

/// Runs an internal metadata query (never agent text) on the slot.
pub(super) async fn meta(
    rel: &dyn RelationalConnection,
    sql: &str,
    params: Vec<Param>,
    max: usize,
) -> DbResult<QueryResult> {
    let r = if params.is_empty() {
        rel.execute(sql, max).await?
    } else {
        rel.execute_params(sql, params, max).await?
    };
    Ok(r.into_iter().next().unwrap_or_default())
}

/// [`meta`] for a lookup a check decides by: more rows than `max` is an error, not a shorter
/// answer (what didn't come back would go unchecked).
pub(crate) async fn meta_all(
    rel: &dyn RelationalConnection,
    sql: &str,
    params: Vec<Param>,
    max: usize,
) -> DbResult<QueryResult> {
    let r = meta(rel, sql, params, max).await?;
    if r.has_more || r.rows.len() > max {
        return Err(too_big(max));
    }
    Ok(r)
}

/// A check that would have to look at more than `max` catalog rows: refused.
pub(crate) fn too_big(max: usize) -> DbError {
    deny(tra!(AGENT_MCP_CHECK_TOO_BIG, max), tras!(AGENT_MCP_CHECK_TOO_BIG_HINT))
}

/// Names looked up in one catalog query (each one a placeholder).
pub(crate) const LOOKUP_CHUNK: usize = 1000;

/// How many levels of views inside views a check follows; a statement that reaches deeper is
/// refused (what is past it would go unchecked).
pub(crate) const VIEW_DEPTH: usize = 64;

pub(super) fn rel(slot: &Slot) -> DbResult<&Arc<dyn RelationalConnection>> {
    match &slot.conn {
        AnyConnection::Relational(r) => Ok(r),
        _ => Err(DbError::internal(tras!(
            AGENT_MCP_NOT_RELATIONAL_CONNECTION
        ))),
    }
}

/// The database a call works in: the argument, else the connection's default.
pub fn database(ctx: &Ctx<'_>, args: &Json) -> Option<String> {
    match ctx.cfg.kind {
        DbKind::Sqlite => Some("main".to_owned()),
        _ => arg_str(args, "database")
            .or_else(|| ctx.cfg.database.clone().filter(|d| !d.trim().is_empty())),
    }
}

/// How long what the database derives from the sensitive marks is reused.
const DERIVED_TTL: Duration = Duration::from_secs(5);

/// PostgreSQL columns with other sessions' statement text, the statements and cursors a
/// backend keeps (another client's behind a transaction pool), or stored settings and options
/// that can hold a password: (table, column). Hidden in
/// every result, with any account and whether or not the owner marked anything; a statement
/// that names the table (or reads a view that does) can't use the column elsewhere.
const PG_STATEMENT_TEXT: &[(&str, &str)] = &[
    ("pg_stat_activity", "query"),
    ("pg_stat_statements", "query"),
    ("pg_prepared_statements", "statement"),
    ("pg_cursors", "statement"),
    ("pg_backend_memory_contexts", "ident"),
    // Settings stored for a database, a role or a function (`ALTER DATABASE … SET`,
    // `ALTER ROLE … SET`, `CREATE FUNCTION … SET`): custom settings with keys end up here, and
    // any account can read them. A foreign server's options can hold a password too.
    ("pg_db_role_setting", "setconfig"),
    ("pg_roles", "rolconfig"),
    ("pg_user", "useconfig"),
    ("pg_proc", "proconfig"),
    ("pg_foreign_server", "srvoptions"),
    // A standby's connection to its primary (the server masks the password; hidden all the same).
    ("pg_stat_wal_receiver", "conninfo"),
];

/// The same for MySQL / MariaDB: statement text in `PROCESSLIST`, `INNODB_TRX` and MariaDB's
/// `QUERY_CACHE_INFO` plugin, the key values of locked rows (`INNODB_LOCKS`), the words of a
/// full-text index. Text columns of the
/// `performance_schema` / `sys` relations on the lists that aren't listed are added per
/// statement ([`mysql_system_columns`]).
const MYSQL_STATEMENT_TEXT: &[(&str, &str)] = &[
    ("processlist", "info"),
    ("processlist", "info_binary"),
    ("innodb_trx", "trx_query"),
    ("innodb_locks", "lock_data"),
    ("innodb_ft_index_table", "word"),
    ("innodb_ft_index_cache", "word"),
    ("query_cache_info", "statement_text"),
];

/// Adds what the marks imply in the database (partitions, generated columns, FTS indexes,
/// see [`super::derive`]) to the call's sensitive set; for SQLite also to the authorizer of
/// the connection the call uses. Other sessions' statement text ([`PG_STATEMENT_TEXT`],
/// [`MYSQL_STATEMENT_TEXT`]) is hidden too.
pub(super) async fn expand_sensitive(ctx: &mut Ctx<'_>, args: &Json) -> DbResult<()> {
    let kind = ctx.cfg.kind;
    let marks = ctx.access.sensitive.clone();
    let db = database(ctx, args);
    let key = format!(
        "{}\0{}\0{}\0{}",
        ctx.cfg.id,
        db.as_deref().unwrap_or_default(),
        ctx.access.account.as_deref().unwrap_or_default(),
        serde_json::to_string(&marks).unwrap_or_default()
    );
    let cached = ctx
        .agent
        .derived
        .lock()
        .unwrap()
        .get(&key)
        .filter(|(at, _)| at.elapsed() < DERIVED_TTL)
        .map(|(_, d)| d.clone());
    let derived = match cached {
        Some(d) => d,
        None => {
            let d = match kind {
                DbKind::Sqlite => {
                    let path = ctx.cfg.file_path.clone().unwrap_or_default();
                    super::derive::sqlite_file(&path, &marks).await?
                }
                _ => {
                    let slot = ctx.slot(db.as_deref(), false).await?;
                    let rel = rel(&slot)?;
                    let _g = slot.gate.lock().await;
                    let dbn = match (kind, db.clone()) {
                        (_, Some(d)) => d,
                        (DbKind::Mysql, None) => mysql_db(rel.as_ref(), None).await?,
                        _ => meta(rel.as_ref(), "SELECT current_database()", vec![], 1)
                            .await?
                            .rows
                            .first()
                            .and_then(|r| r.first())
                            .and_then(text)
                            .unwrap_or_default(),
                    };
                    match kind {
                        // One connection reads every database: the marked ones count too.
                        DbKind::Mysql => {
                            let dbs = super::derive::marked_databases(&dbn, &marks);
                            super::derive::mysql_in(rel.as_ref(), &dbs, &marks).await?
                        }
                        _ => super::derive::sql(kind, rel.as_ref(), &dbn, &marks).await?,
                    }
                }
            };
            let d = Arc::new(d);
            let mut cache = ctx.agent.derived.lock().unwrap();
            cache.retain(|_, (at, _)| at.elapsed() < DERIVED_TTL);
            cache.insert(key, (Instant::now(), d.clone()));
            d
        }
    };
    ctx.sens = with_statement_text(kind, SensitiveSet::derived(&marks, &derived));
    ctx.access.sensitive = derived.expand(&marks);
    ctx.access.blocked = derived.blocked_names();
    Ok(())
}

/// `set` with the columns of other sessions' statement text ([`PG_STATEMENT_TEXT`],
/// [`MYSQL_STATEMENT_TEXT`]) as hidden-in-results columns: every call's set has them, marks or
/// not.
pub fn with_statement_text(kind: DbKind, mut set: SensitiveSet) -> SensitiveSet {
    let text_columns = match kind {
        DbKind::Postgres => PG_STATEMENT_TEXT,
        DbKind::Mysql => MYSQL_STATEMENT_TEXT,
        _ => &[],
    };
    for (table, name) in text_columns {
        set = set.with_display_only(Sensitive {
            database: None,
            schema: None,
            table: (*table).into(),
            name: (*name).into(),
        });
    }
    set
}

/// MySQL calls that need a schema to look in.
async fn mysql_db(rel: &dyn RelationalConnection, db: Option<String>) -> DbResult<String> {
    if let Some(d) = db {
        return Ok(d);
    }
    let r = meta(rel, "SELECT DATABASE()", vec![], 1).await?;
    r.rows
        .first()
        .and_then(|row| row.first())
        .and_then(text)
        .ok_or_else(|| {
            DbError::config(tras!(AGENT_MCP_CONNECTION_HAS_NO_DEFAULT_DATABASE))
                .with_hint(tras!(AGENT_MCP_GIVE_DATABASE_ARGUMENTS_SEE_LIST))
        })
}

// ---------------------------------------------------------------------------------------
// Structure
// ---------------------------------------------------------------------------------------

pub async fn list_schemas(ctx: &Ctx<'_>, args: &Json) -> DbResult<Reply> {
    let db = database(ctx, args);
    let slot = ctx.slot(db.as_deref(), false).await?;
    let rel = rel(&slot)?;
    let _g = slot.gate.lock().await;
    let r = meta(
        rel.as_ref(),
        "SELECT nspname FROM pg_namespace WHERE nspname NOT IN ('pg_catalog','information_schema') \
         AND nspname NOT LIKE 'pg\\_toast%' AND nspname NOT LIKE 'pg\\_temp%' ORDER BY nspname",
        vec![],
        10_000,
    )
    .await?;
    let schemas: Vec<String> = r
        .rows
        .iter()
        .filter_map(|row| row.first().and_then(text))
        .collect();
    let mut m = ctx.head(db.as_deref());
    m.insert("schemas".into(), json!(schemas));
    Ok(Reply::new(
        tra!(
            AGENT_MCP_SCHEMAS_COUNT_PLURAL_ONE_SCHEMA,
            schemas_count = schemas.len()
        ),
        Json::Object(m),
    )
    .rows(schemas.len()))
}

pub async fn list_tables(ctx: &Ctx<'_>, args: &Json) -> DbResult<Reply> {
    let db = database(ctx, args);
    let schema = arg_str(args, "schema");
    let filter = arg_str(args, "filter");
    let slot = ctx.slot(db.as_deref(), false).await?;
    let rel = rel(&slot)?;
    let _g = slot.gate.lock().await;
    let kind = ctx.cfg.kind;
    let mut params = Vec::new();
    const MAX: usize = 2000;
    let (sql, db_name) = match kind {
        DbKind::Postgres => {
            let mut sql = String::from(
                "SELECT n.nspname, c.relname, CASE WHEN c.relkind IN ('v','m') THEN 'view' ELSE 'table' END, \
                 CASE WHEN c.reltuples < 0 THEN NULL ELSE c.reltuples::bigint END, obj_description(c.oid, 'pg_class') \
                 FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
                 WHERE c.relkind IN ('r','p','v','m','f') AND NOT c.relispartition \
                 AND n.nspname NOT IN ('pg_catalog','information_schema') \
                 AND n.nspname NOT LIKE 'pg\\_toast%' AND n.nspname NOT LIKE 'pg\\_temp%'",
            );
            if let Some(s) = &schema {
                params.push(Param::Text(s.clone()));
                sql.push_str(&format!(" AND n.nspname = {}", ph(kind, params.len())));
            }
            if let Some(f) = &filter {
                params.push(Param::Text(like(f)));
                sql.push_str(&format!(" AND c.relname ILIKE {}", ph(kind, params.len())));
            }
            sql.push_str(" ORDER BY 1, 2");
            (sql, db.clone())
        }
        DbKind::Mysql => {
            let d = mysql_db(rel.as_ref(), db.clone()).await?;
            params.push(Param::Text(d.clone()));
            let mut sql = String::from(
                "SELECT TABLE_SCHEMA, TABLE_NAME, CASE WHEN TABLE_TYPE = 'VIEW' THEN 'view' ELSE 'table' END, \
                 TABLE_ROWS, NULLIF(TABLE_COMMENT, '') FROM information_schema.TABLES WHERE TABLE_SCHEMA = ?",
            );
            if let Some(f) = &filter {
                params.push(Param::Text(like(f)));
                sql.push_str(" AND TABLE_NAME LIKE ?");
            }
            sql.push_str(" ORDER BY TABLE_NAME");
            (sql, Some(d))
        }
        _ => {
            let mut sql = String::from(
                "SELECT NULL, name, type, NULL, NULL FROM sqlite_master \
                 WHERE type IN ('table','view') AND name NOT LIKE 'sqlite\\_%' ESCAPE '\\'",
            );
            if let Some(f) = &filter {
                params.push(Param::Text(like(f)));
                sql.push_str(&format!(
                    " AND name LIKE {}{}",
                    ph(kind, 1),
                    like_escape(kind)
                ));
            }
            sql.push_str(" ORDER BY name");
            (sql, db.clone())
        }
    };
    let r = meta(rel.as_ref(), &sql, params, MAX + 1).await?;
    let mut tables = Vec::new();
    for row in r.rows.iter().take(MAX) {
        let mut t = Map::new();
        if kind == DbKind::Postgres {
            t.insert("schema".into(), json!(row.first().and_then(text)));
        }
        t.insert("name".into(), json!(row.get(1).and_then(text)));
        t.insert("type".into(), json!(row.get(2).and_then(text)));
        if let Some(n) = row
            .get(3)
            .and_then(text)
            .and_then(|s| s.parse::<i64>().ok())
        {
            t.insert("rowsEstimate".into(), json!(n));
        }
        if let Some(c) = row.get(4).and_then(text) {
            t.insert("comment".into(), json!(c));
        }
        tables.push(Json::Object(t));
    }
    let truncated = r.rows.len() > MAX || r.has_more;
    let mut m = ctx.head(db_name.as_deref());
    m.insert("tables".into(), json!(tables));
    m.insert("truncated".into(), json!(truncated));
    let mut text = tra!(
        AGENT_MCP_TABLES_COUNT,
        tables_count = tables.len()
    );
    if truncated {
        text.push_str(&tra!(AGENT_MCP_ONLY_FIRST_MAX_LISTED_NARROW, MAX));
    }
    // Names and comments come from the database: an injected instruction often hides there.
    text.push_str(tras!(AGENT_MCP_FULL_STOP));
    text.push_str(DATA_NOTE);
    Ok(Reply::new(text, Json::Object(m)).rows(tables.len()))
}

pub async fn describe_table(ctx: &Ctx<'_>, args: &Json) -> DbResult<Reply> {
    let db = database(ctx, args);
    let table = req_str(args, "table")?;
    let kind = ctx.cfg.kind;
    let schema = match kind {
        DbKind::Postgres => Some(arg_str(args, "schema").unwrap_or_else(|| "public".to_owned())),
        _ => None,
    };
    let slot = ctx.slot(db.as_deref(), false).await?;
    let rel = rel(&slot)?;
    let _g = slot.gate.lock().await;
    let db_name = match kind {
        DbKind::Mysql => mysql_db(rel.as_ref(), db.clone()).await?,
        DbKind::Sqlite => "main".to_owned(),
        _ => db.clone().unwrap_or_default(),
    };
    let tref = TableRef {
        database: db_name.clone(),
        schema: schema.clone(),
        name: table.clone(),
    };
    let sens_db = Some(db_name.as_str()).filter(|d| !d.is_empty());
    let is_sensitive = |c: &str| ctx.sens.column(sens_db, schema.as_deref(), &table, c);
    let mut m = ctx.head(Some(&db_name).filter(|d| !d.is_empty()).map(|s| s.as_str()));
    if let Some(s) = &schema {
        m.insert("schema".into(), json!(s));
    }
    m.insert("table".into(), json!(table));
    let loaded = crate::design::read::load(rel.as_ref(), kind, &tref).await;
    let ncols;
    match loaded {
        Ok(l) => {
            let d = l.design;
            if d.columns.is_empty() {
                return Err(DbError::query(tra!(AGENT_MCP_TABLE_TABLE_NOT_FOUND, table))
                    .with_hint(tras!(AGENT_MCP_SEE_WHICH_TABLES_THERE_LIST)));
            }
            ncols = d.columns.len();
            let cols: Vec<Json> = d
                .columns
                .iter()
                .map(|c| {
                    let mut o = Map::new();
                    o.insert("name".into(), json!(c.name));
                    o.insert("type".into(), json!(crate::design::types::render(kind, c)));
                    o.insert("nullable".into(), json!(c.nullable));
                    if let Some(dv) = &c.default {
                        let v = match dv {
                            crate::design::model::DefaultValue::Value(v) => v.clone(),
                            crate::design::model::DefaultValue::Expression(e) => e.clone(),
                        };
                        o.insert("default".into(), json!(v));
                    }
                    if let Some(g) = &c.generated {
                        o.insert("generated".into(), json!(g.expression));
                    }
                    if let Some(cm) = &c.comment {
                        o.insert("comment".into(), json!(cm));
                    }
                    if is_sensitive(&c.name) {
                        o.insert("sensitive".into(), json!(true));
                    }
                    Json::Object(o)
                })
                .collect();
            m.insert("columns".into(), json!(cols));
            if let Some(c) = &d.comment {
                m.insert("comment".into(), json!(c));
            }
            // The design refers to columns by id.
            let col_name = |id: &str| {
                d.columns
                    .iter()
                    .find(|c| c.id == id || c.name == id)
                    .map(|c| c.name.clone())
                    .unwrap_or_else(|| id.to_owned())
            };
            if let Some(pk) = &d.primary_key {
                let names: Vec<String> = pk.columns.iter().map(|c| col_name(c)).collect();
                m.insert("primaryKey".into(), json!(names));
            }
            let idx: Vec<Json> = d
                .indexes
                .iter()
                .map(|i| {
                    let parts: Vec<String> = i
                        .parts
                        .iter()
                        .map(|p| {
                            p.column
                                .as_deref()
                                .map(col_name)
                                .or_else(|| p.expression.clone())
                                .unwrap_or_default()
                        })
                        .collect();
                    json!({"name": i.name, "columns": parts, "unique": i.unique})
                })
                .chain(d.uniques.iter().map(|u| {
                    let cols: Vec<String> = u.columns.iter().map(|c| col_name(c)).collect();
                    json!({"name": u.name, "columns": cols, "unique": true})
                }))
                .collect();
            m.insert("indexes".into(), json!(idx));
            let fks: Vec<Json> = d
                .foreign_keys
                .iter()
                .map(|f| {
                    let cols: Vec<String> = f.columns.iter().map(|c| col_name(c)).collect();
                    json!({"name": f.name, "columns": cols, "refSchema": f.ref_schema,
                           "refTable": f.ref_table, "refColumns": f.ref_columns})
                })
                .collect();
            m.insert("foreignKeys".into(), json!(fks));
        }
        Err(_) => {
            // Views and what the designer cannot read: the plain column list.
            let cols = rel.list_columns(&tref).await?;
            if cols.is_empty() {
                return Err(DbError::query(tra!(AGENT_MCP_TABLE_TABLE_NOT_FOUND, table))
                    .with_hint(tras!(AGENT_MCP_SEE_WHICH_TABLES_THERE_LIST)));
            }
            ncols = cols.len();
            let cols: Vec<Json> = cols
                .iter()
                .map(|c| {
                    let mut o =
                        json!({"name": c.name, "type": c.type_name, "nullable": c.nullable});
                    if let Some(d) = &c.default_value {
                        o["default"] = json!(d);
                    }
                    if is_sensitive(&c.name) {
                        o["sensitive"] = json!(true);
                    }
                    o
                })
                .collect();
            let pk: Vec<&str> = Vec::new();
            m.insert("columns".into(), json!(cols));
            m.insert("primaryKey".into(), json!(pk));
        }
    }
    if let Some(vr) = &ctx.relations {
        let set = vr.get(&ctx.cfg.id, &db_name);
        let same = |k: &crate::er::model::TableKey| {
            k.name.eq_ignore_ascii_case(&table)
                && (schema.is_none()
                    || k.schema.is_none()
                    || k.schema.as_deref() == schema.as_deref())
        };
        let virt: Vec<Json> = set
            .relations
            .iter()
            .filter(|r| same(&r.from) || same(&r.to))
            .map(|r| {
                json!({"from": {"schema": r.from.schema, "table": r.from.name, "columns": r.from_columns},
                       "to": {"schema": r.to.schema, "table": r.to.name, "columns": r.to_columns},
                       "note": r.note})
            })
            .collect();
        if !virt.is_empty() {
            m.insert("virtualRelations".into(), json!(virt));
        }
    }
    let notes_db = super::notetools::notes_database_of(ctx, Some(db_name.clone()));
    let mut text = tra!(
        AGENT_MCP_TABLE_NCOLS_PLURAL_ONE_COLUMN,
        table,
        ncols,
        DATA_NOTE
    );
    if let Ok(d) = notes_db {
        if super::notetools::describe_extra(ctx, &d, schema.as_deref(), &table, &mut m) {
            text.push_str(super::notetools::NOTES_NOTE);
        }
    }
    Ok(Reply::new(text, Json::Object(m)))
}

pub async fn search_schema(ctx: &Ctx<'_>, args: &Json) -> DbResult<Reply> {
    let db = database(ctx, args);
    let term = req_str(args, "query")?;
    let limit = arg_int(args, "limit").unwrap_or(50).clamp(1, 200) as usize;
    let kind = ctx.cfg.kind;
    let slot = ctx.slot(db.as_deref(), false).await?;
    let rel = rel(&slot)?;
    let _g = slot.gate.lock().await;
    let pat = like(&term);
    let (sql, params, db_name) = match kind {
        DbKind::Postgres => (
            "SELECT n.nspname, c.relname, a.attname, format_type(a.atttypid, a.atttypmod), \
             col_description(c.oid, a.attnum), obj_description(c.oid, 'pg_class') \
             FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
             JOIN pg_attribute a ON a.attrelid = c.oid AND a.attnum > 0 AND NOT a.attisdropped \
             WHERE c.relkind IN ('r','p','v','m','f') AND NOT c.relispartition \
             AND n.nspname NOT IN ('pg_catalog','information_schema') AND n.nspname NOT LIKE 'pg\\_toast%' \
             AND (c.relname ILIKE $1 OR a.attname ILIKE $1 OR col_description(c.oid, a.attnum) ILIKE $1 \
                  OR obj_description(c.oid, 'pg_class') ILIKE $1) \
             ORDER BY 1, 2, a.attnum"
                .to_owned(),
            vec![Param::Text(pat)],
            db.clone(),
        ),
        DbKind::Mysql => {
            let d = mysql_db(rel.as_ref(), db.clone()).await?;
            (
                "SELECT NULL, c.TABLE_NAME, c.COLUMN_NAME, c.COLUMN_TYPE, NULLIF(c.COLUMN_COMMENT, ''), NULLIF(t.TABLE_COMMENT, '') \
                 FROM information_schema.COLUMNS c JOIN information_schema.TABLES t \
                   ON t.TABLE_SCHEMA = c.TABLE_SCHEMA AND t.TABLE_NAME = c.TABLE_NAME \
                 WHERE c.TABLE_SCHEMA = ? AND (c.TABLE_NAME LIKE ? OR c.COLUMN_NAME LIKE ? \
                   OR c.COLUMN_COMMENT LIKE ? OR t.TABLE_COMMENT LIKE ?) \
                 ORDER BY c.TABLE_NAME, c.ORDINAL_POSITION"
                    .to_owned(),
                vec![
                    Param::Text(d.clone()),
                    Param::Text(pat.clone()),
                    Param::Text(pat.clone()),
                    Param::Text(pat.clone()),
                    Param::Text(pat),
                ],
                Some(d),
            )
        }
        _ => (
            "SELECT NULL, m.name, p.name, p.type, NULL, NULL FROM sqlite_master m \
             JOIN pragma_table_info(m.name) p \
             WHERE m.type IN ('table','view') AND m.name NOT LIKE 'sqlite\\_%' ESCAPE '\\' \
             AND (m.name LIKE ?1 ESCAPE '\\' OR p.name LIKE ?1 ESCAPE '\\') ORDER BY m.name, p.cid"
                .to_owned(),
            vec![Param::Text(pat)],
            db.clone(),
        ),
    };
    let r = meta(rel.as_ref(), &sql, params, 5000).await?;
    let lower = term.to_lowercase();
    // Group by table; a table matches by its name or comment, a column by its own.
    let mut order: Vec<(Option<String>, String)> = Vec::new();
    let mut by_table: HashMap<TableKey, TableHit> = HashMap::new();
    for row in &r.rows {
        let schema = row.first().and_then(text);
        let Some(table) = row.get(1).and_then(text) else {
            continue;
        };
        let column = row.get(2).and_then(text).unwrap_or_default();
        let ctype = row.get(3).and_then(text).unwrap_or_default();
        let ccomment = row.get(4).and_then(text);
        let tcomment = row.get(5).and_then(text);
        let key = (schema.clone(), table.clone());
        let entry = by_table.entry(key.clone()).or_insert_with(|| {
            order.push(key.clone());
            let hit = table.to_lowercase().contains(&lower)
                || tcomment
                    .as_deref()
                    .is_some_and(|c| c.to_lowercase().contains(&lower));
            (hit, tcomment.clone(), Vec::new())
        });
        let col_hit = column.to_lowercase().contains(&lower)
            || ccomment
                .as_deref()
                .is_some_and(|c| c.to_lowercase().contains(&lower));
        if col_hit {
            let mut o = json!({"name": column, "type": ctype});
            if let Some(c) = ccomment {
                o["comment"] = json!(c);
            }
            entry.2.push(o);
        }
    }
    // Exact names first.
    order.sort_by_key(|(_, t)| {
        let t = t.to_lowercase();
        let cols_exact = by_table.iter().any(|(k, v)| {
            k.1.to_lowercase() == t
                && v.2.iter().any(|c| {
                    c["name"]
                        .as_str()
                        .is_some_and(|n| n.to_lowercase() == lower)
                })
        });
        (!(t == lower || cols_exact), t)
    });
    let mut results = Vec::new();
    let mut count = 0;
    let mut truncated = false;
    for key in &order {
        if count >= limit {
            truncated = true;
            break;
        }
        let (hit, comment, cols) = &by_table[key];
        let mut o = Map::new();
        if let Some(s) = &key.0 {
            o.insert("schema".into(), json!(s));
        }
        o.insert("table".into(), json!(key.1));
        if let Some(c) = comment {
            o.insert("comment".into(), json!(c));
        }
        o.insert("tableMatches".into(), json!(hit));
        o.insert("matchingColumns".into(), json!(cols));
        count += 1 + cols.len();
        results.push(Json::Object(o));
    }
    let mut m = ctx.head(db_name.as_deref());
    // Notes that mention the term: their tables and columns, and terms.
    let notes_db = super::notetools::notes_database_of(ctx, db_name.clone()).ok();
    let mut from_notes = false;
    if let Some(d) = &notes_db {
        from_notes = super::notetools::search_extra(ctx, d, &term, &mut results, &mut m);
    }
    m.insert("query".into(), json!(term));
    m.insert("results".into(), json!(results));
    m.insert("truncated".into(), json!(truncated || r.has_more));
    let mut text = if results.is_empty() && !from_notes {
        tra!(AGENT_MCP_NO_TABLE_COLUMN_ABOUT_TERM, term)
    } else if results.is_empty() {
        tra!(AGENT_MCP_NO_TABLE_COLUMN_BUT_TERMS, term, DATA_NOTE)
    } else {
        tra!(
            AGENT_MCP_RESULTS_COUNT_PLURAL_ONE_TABLE,
            results_count = results.len(),
            term,
            DATA_NOTE
        )
    };
    if from_notes {
        text.push_str(super::notetools::NOTES_NOTE);
    }
    Ok(Reply::new(text, Json::Object(m)).rows(results.len()))
}

type TableKey = (Option<String>, String);
/// Whether the table itself matched, its comment, its matching columns.
type TableHit = (bool, Option<String>, Vec<Json>);

// ---------------------------------------------------------------------------------------
// Reading rows
// ---------------------------------------------------------------------------------------

pub async fn sample_rows(ctx: &Ctx<'_>, args: &Json) -> DbResult<Reply> {
    let table = req_str(args, "table")?;
    let limit = arg_int(args, "limit").unwrap_or(10).clamp(1, 20);
    let kind = ctx.cfg.kind;
    let qc = q(kind);
    let name = match (kind, arg_str(args, "schema")) {
        (DbKind::Postgres, Some(s)) => {
            format!("{}.{}", quote_ident(&s, qc), quote_ident(&table, qc))
        }
        _ => quote_ident(&table, qc),
    };
    let list = match account_columns(ctx, args, &table).await? {
        Some(cols) => cols
            .iter()
            .map(|c| quote_ident(c, qc))
            .collect::<Vec<_>>()
            .join(", "),
        None => "*".to_owned(),
    };
    let sql = format!("SELECT {list} FROM {name} LIMIT {limit}");
    let mut args = args.clone();
    args["query"] = json!(sql);
    run_query(ctx, &args, Some(limit as usize)).await
}

/// With the agent's own account, a table that has sensitive columns is readable only column
/// by column (the account is granted its other columns): the columns that account can see,
/// for `SELECT *` would be refused. `None`: `*` is fine.
async fn account_columns(ctx: &Ctx<'_>, args: &Json, table: &str) -> DbResult<Option<Vec<String>>> {
    let kind = ctx.cfg.kind;
    let db = database(ctx, args);
    if ctx.access.account.is_none()
        || !matches!(kind, DbKind::Postgres | DbKind::Mysql)
        || !ctx
            .sens
            .tables(db.as_deref())
            .contains(&table.to_lowercase())
    {
        return Ok(None);
    }
    let slot = ctx.slot(db.as_deref(), false).await?;
    let rel = rel(&slot)?;
    let _g = slot.gate.lock().await;
    // information_schema shows an account only the columns it may read.
    let (sql, params) = match kind {
        DbKind::Postgres => (
            "SELECT column_name FROM information_schema.columns \
             WHERE table_schema = coalesce($1, current_schema()) AND table_name = $2 ORDER BY ordinal_position",
            vec![
                arg_str(args, "schema").map(Param::Text).unwrap_or(Param::Null),
                Param::Text(table.to_owned()),
            ],
        ),
        _ => (
            "SELECT COLUMN_NAME FROM information_schema.COLUMNS \
             WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = ? ORDER BY ORDINAL_POSITION",
            vec![Param::Text(table.to_owned())],
        ),
    };
    let r = meta(rel.as_ref(), sql, params, 10_000).await?;
    let cols: Vec<String> = r
        .rows
        .iter()
        .filter_map(|row| row.first().and_then(text))
        .collect();
    if cols.is_empty() {
        return Err(deny(
            tra!(AGENT_MCP_AGENT_ACCOUNT_CANT_SEE_ANY, table),
            tras!(AGENT_MCP_ASK_OWNER_SYNC_AGENT_ACCOUNTS),
        ));
    }
    Ok(Some(cols))
}

/// What one read-only statement produced, with sensitive columns already hidden.
struct ReadOut {
    result: QueryResult,
    hidden: Vec<bool>,
    elapsed_ms: f64,
    /// Said after the result (why columns were hidden).
    notes: Vec<String>,
}

pub(super) fn is_timeout(e: &DbError) -> bool {
    let m = format!("{} {}", e.message, e.detail.as_deref().unwrap_or(""));
    e.code.as_deref() == Some("57014")
        || e.code.as_deref() == Some("3024")
        || matches!(crate::drivers::mysql::error_number(e), Some(3024 | 1969))
        || m.contains("statement timeout")
        || m.contains("maximum statement execution time")
        || m.contains("interrupted")
}

/// Relations holding column statistics: their sample values (`most_common_vals`, histograms,
/// SQLite's `sqlite_stat4` samples) are values of the columns, sensitive ones included.
const STATS_RELATIONS: &[&str] = &[
    "pg_stats",
    "pg_statistic",
    "pg_stats_ext",
    "pg_stats_ext_exprs",
    "pg_statistic_ext_data",
    "column_statistics",
    "sqlite_stat1",
    "sqlite_stat2",
    "sqlite_stat3",
    "sqlite_stat4",
];

/// The statement an `EXPLAIN [options]` is about (`None` for statements without a plan:
/// SHOW, PRAGMA, DESCRIBE). `sql` starts at `tokens[0]`.
pub(super) fn explain_target<'s>(sql: &'s str, tokens: &[Token]) -> Option<&'s str> {
    let base = tokens.first()?.start;
    let first = super::guard::sql::first_keyword(tokens)?;
    match first.as_str() {
        "SHOW" | "PRAGMA" | "DESCRIBE" | "DESC" => None,
        "EXPLAIN" => {
            let mut i = tokens.iter().position(|t| t.is_word("EXPLAIN"))? + 1;
            let opens_statement = |t: Option<&Token>| {
                t.is_some_and(|t| {
                    t.is_punct("(")
                        || ["SELECT", "WITH", "VALUES", "TABLE"]
                            .iter()
                            .any(|k| t.is_word(k))
                })
            };
            if tokens.get(i).is_some_and(|t| t.is_punct("(")) && !opens_statement(tokens.get(i + 1))
            {
                let mut depth = 0;
                while let Some(t) = tokens.get(i) {
                    if t.is_punct("(") {
                        depth += 1;
                    } else if t.is_punct(")") {
                        depth -= 1;
                        if depth == 0 {
                            i += 1;
                            break;
                        }
                    }
                    i += 1;
                }
            }
            while tokens.get(i).is_some_and(|t| {
                t.is_word("ANALYZE") || t.is_word("ANALYSE") || t.is_word("VERBOSE")
            }) {
                i += 1;
            }
            let t = tokens.get(i)?;
            sql.get(t.start - base..)
        }
        _ => Some(sql),
    }
}

/// What `EXPLAIN (VERBOSE, FORMAT JSON)` shows about a statement once views, rules and SQL
/// functions are expanded: every function called, the relations read and written, and the
/// expressions as text.
#[derive(Default)]
pub(super) struct PlanFacts {
    pub functions: Vec<String>,
    pub relations: Vec<(String, String)>,
    pub exprs: Vec<String>,
    /// Types the expressions cast to (`x::s.kt`: `kt`), lower case.
    pub types: Vec<String>,
    /// `Plan Rows` of the top node (or of a ModifyTable's input).
    pub rows: Option<f64>,
    /// The plan as PostgreSQL gave it (问答 reads costs and scans from it).
    pub plan: Json,
}

/// Keys of plan nodes that hold names or labels, not expressions.
const PLAN_LABELS: &[&str] = &[
    "Node Type",
    "Strategy",
    "Partial Mode",
    "Parent Relationship",
    "Join Type",
    "Relation Name",
    "Schema",
    "Alias",
    "Index Name",
    "Subplan Name",
    "CTE Name",
    "Scan Direction",
    "Command",
    "Operation",
    "Sort Method",
    "Function Name",
    "Async Capable",
    "Inner Unique",
    "Parallel Aware",
    "Single Copy",
    "Conflict Resolution",
    "Conflict Arbiter Indexes",
    "Hash Agg Batches",
    "Sort Space Type",
];

fn plan_walk(v: &Json, key: Option<&str>, f: &mut PlanFacts) {
    match v {
        Json::Object(m) => {
            if let Some(Json::String(r)) = m.get("Relation Name") {
                let schema = m.get("Schema").and_then(Json::as_str).unwrap_or_default();
                f.relations.push((schema.to_lowercase(), r.to_lowercase()));
            }
            if let Some(Json::String(n)) = m.get("Function Name") {
                f.functions.push(n.to_lowercase());
            }
            for (k, x) in m {
                plan_walk(x, Some(k), f);
            }
        }
        Json::Array(a) => a.iter().for_each(|x| plan_walk(x, key, f)),
        Json::String(s) if !key.is_some_and(|k| PLAN_LABELS.contains(&k)) => {
            f.exprs.push(s.clone())
        }
        _ => {}
    }
}

/// What [`pg_plan`] puts in front of the statement.
const PG_PLAN: &str = "EXPLAIN (VERBOSE, FORMAT JSON) ";

/// Plans `stmt` (never runs it) and collects [`PlanFacts`]. Must run inside the caller's
/// transaction. Expressions the lexer cannot read are refused rather than skipped.
pub(super) async fn pg_plan(rel: &dyn RelationalConnection, stmt: &str) -> DbResult<PlanFacts> {
    // The extended protocol: one statement only, whatever standard_conforming_strings makes
    // of the quotes (the simple protocol would run `…; COMMIT; …` as several).
    let r = rel
        .execute_params(&format!("{PG_PLAN}{stmt}"), Vec::new(), 10)
        .await?
        .into_iter()
        .next()
        .unwrap_or_default();
    let raw = r
        .rows
        .first()
        .and_then(|row| row.first())
        .and_then(text)
        .unwrap_or_default();
    let plan: Json = serde_json::from_str(&raw).map_err(|_| {
        deny(
            tras!(AGENT_MCP_COULDNT_READ_STATEMENTS_PLAN_SO),
            tras!(AGENT_MCP_WRITE_ANOTHER_WAY_TRY_AGAIN),
        )
    })?;
    let mut f = PlanFacts::default();
    plan_walk(&plan, None, &mut f);
    f.plan = plan.clone();
    let top = plan.get(0).and_then(|p| p.get("Plan"));
    f.rows = top.and_then(|p| {
        if p.get("Node Type").and_then(Json::as_str) == Some("ModifyTable") {
            p.get("Plans")
                .and_then(|c| c.get(0))
                .and_then(|c| c.get("Plan Rows"))
                .and_then(Json::as_f64)
        } else {
            p.get("Plan Rows").and_then(Json::as_f64)
        }
    });
    for e in &f.exprs {
        let toks = lex(e, Dialect::Postgres, Backslash::Literal).map_err(|_| {
            deny(
                tras!(AGENT_MCP_COULDNT_CHECK_EXPRESSIONS_STATEMENT_EXPANDS),
                tras!(AGENT_MCP_WRITE_ANOTHER_WAY_TRY_AGAIN),
            )
        })?;
        f.functions.extend(called_functions(&toks));
        for (k, t) in toks.iter().enumerate() {
            if !t.is_punct("::") {
                continue;
            }
            // `::name` or `::schema.name`: the last part.
            let mut j = k + 1;
            let mut last = None;
            while let Some(n) = toks.get(j).and_then(Token::name) {
                last = Some(n);
                if toks.get(j + 1).is_some_and(|d| d.is_punct(".")) {
                    j += 2;
                } else {
                    break;
                }
            }
            f.types.extend(last);
        }
    }
    f.functions.sort();
    f.functions.dedup();
    f.types.sort();
    f.types.dedup();
    Ok(f)
}

/// One way a statement would run a user-defined function (outside `pg_catalog` /
/// `information_schema`).
pub(super) struct Call {
    /// `f` called by name, `o` an operator, `c` a cast, `d` a domain's constraint; for dry
    /// runs also `t` a trigger, `k` a CHECK constraint, `a` a column default, `i` an index
    /// expression.
    pub how: char,
    pub function: String,
    pub volatile: bool,
    /// The operator, the cast (`a → b`), the domain or the table.
    pub detail: String,
    /// The function belongs to an extension (问答 treats those like built-ins).
    pub extension: bool,
}

impl Call {
    /// What the call is, for messages.
    /// [`Self::describe`] for a reply to the agent: agent-facing text stays in Chinese
    /// whatever the UI language (the owner reads the translated one in the approval window).
    fn describe_for_agent(&self) -> String {
        crate::i18n::with_lang(crate::i18n::Lang::Zh, || self.describe())
    }

    fn describe(&self) -> String {
        let f = &self.function;
        let d = &self.detail;
        match self.how {
            'f' => tr!(AGENT_USER_DEFINED_FUNCTION_F, f),
            'o' => tr!(AGENT_OPERATOR_D_BACKED_USER_DEFINED, d, f),
            'c' => tr!(AGENT_TYPE_CAST_D_BACKED_USER, d, f),
            'd' => tr!(AGENT_CONSTRAINT_DOMAIN_D_CALLS_USER, d, f),
            't' => tr!(AGENT_TRIGGER_TABLE_D_RUNS_F, d, f),
            'k' => tr!(AGENT_CHECK_CONSTRAINT_TABLE_D_CALLS, d, f),
            'a' => tr!(AGENT_COLUMN_DEFAULT_TABLE_D_CALLS, d, f),
            _ => tr!(AGENT_INDEX_EXPRESSION_TABLE_D_CALLS, d, f),
        }
    }
}

/// User-defined functions a planned statement would run: called by name (`names`), behind an
/// operator that appears in the plan's expressions, behind a cast to or from a type the
/// statement uses (`types`, or a column type of the relations), in the constraints of a
/// domain it uses. With `dry`, also everything a write to `relations` sets off — reaching the
/// tables that foreign keys cascade to (ON DELETE / UPDATE CASCADE, SET NULL, SET DEFAULT) and
/// the partitions / child tables: triggers, CHECK constraints, column defaults, index
/// expressions. Functions behind constraints and defaults come from `pg_depend`.
pub(super) async fn pg_calls(
    rel: &dyn RelationalConnection,
    names: &[String],
    exprs: &[String],
    types: &[String],
    relations: &[(String, String)],
    dry: bool,
) -> DbResult<Vec<Call>> {
    // Every one (JSON arrays: no placeholder limit), none left out.
    let names: Vec<&String> = names.iter().collect();
    let types: Vec<&String> = types.iter().collect();
    let relations: Vec<[&String; 2]> = relations.iter().map(|(s, r)| [s, r]).collect();
    let user = "n.nspname NOT IN ('pg_catalog', 'information_schema')";
    let dry_parts = if dry {
        "UNION ALL SELECT 't', coalesce(u.name, lower(p.proname)), true, c.relname \
           FROM pg_trigger tg JOIN aff ON tg.tgrelid = aff.oid JOIN pg_class c ON c.oid = tg.tgrelid \
           JOIN pg_proc p ON p.oid = tg.tgfoid LEFT JOIN userfn u ON u.oid = p.oid WHERE NOT tg.tgisinternal \
         UNION ALL SELECT 'k', u.name, u.vol, c.relname FROM pg_constraint k JOIN aff ON k.conrelid = aff.oid \
           JOIN pg_class c ON c.oid = k.conrelid \
           JOIN pg_depend dp ON dp.classid = 'pg_constraint'::regclass AND dp.objid = k.oid AND dp.refclassid = 'pg_proc'::regclass \
           JOIN userfn u ON u.oid = dp.refobjid WHERE k.contype = 'c' \
         UNION ALL SELECT 'a', u.name, u.vol, c.relname FROM pg_attrdef ad JOIN aff ON ad.adrelid = aff.oid \
           JOIN pg_class c ON c.oid = ad.adrelid \
           JOIN pg_depend dp ON dp.classid = 'pg_attrdef'::regclass AND dp.objid = ad.oid AND dp.refclassid = 'pg_proc'::regclass \
           JOIN userfn u ON u.oid = dp.refobjid \
         UNION ALL SELECT 'i', u.name, u.vol, c.relname FROM pg_index ix JOIN aff ON ix.indrelid = aff.oid \
           JOIN pg_class c ON c.oid = ix.indrelid \
           JOIN pg_depend dp ON dp.classid = 'pg_class'::regclass AND dp.objid = ix.indexrelid AND dp.refclassid = 'pg_proc'::regclass \
           JOIN userfn u ON u.oid = dp.refobjid"
    } else {
        ""
    };
    let sql = format!(
        "WITH RECURSIVE \
         fn(n) AS (SELECT value FROM json_array_elements_text($1::json)), \
         ty(n) AS (SELECT value FROM json_array_elements_text($2::json)), \
         rl(oid) AS (SELECT c.oid FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
           JOIN json_array_elements($3::json) j ON lower(n.nspname) = j->>0 AND lower(c.relname) = j->>1), \
         aff(oid) AS (SELECT oid FROM rl UNION SELECT x.child FROM aff JOIN ( \
             SELECT k.conrelid AS child, k.confrelid AS parent FROM pg_constraint k \
             WHERE k.contype = 'f' AND (k.confdeltype IN ('c', 'n', 'd') OR k.confupdtype IN ('c', 'n', 'd')) \
             UNION ALL SELECT i.inhrelid, i.inhparent FROM pg_inherits i) x ON x.parent = aff.oid WHERE {dry}), \
         types(oid) AS (SELECT t.oid FROM pg_type t WHERE lower(t.typname) IN (SELECT n FROM ty) \
           UNION SELECT t.typelem FROM pg_type t WHERE lower(t.typname) IN (SELECT n FROM ty) AND t.typelem <> 0 \
           UNION SELECT a.atttypid FROM pg_attribute a JOIN aff ON a.attrelid = aff.oid \
             WHERE a.attnum > 0 AND NOT a.attisdropped), \
         doms(oid) AS (SELECT t.oid FROM pg_type t JOIN types x ON x.oid = t.oid WHERE t.typtype = 'd' \
           UNION SELECT b.oid FROM doms d JOIN pg_type t ON t.oid = d.oid JOIN pg_type b ON b.oid = t.typbasetype \
             WHERE b.typtype = 'd'), \
         userfn AS (SELECT p.oid, lower(p.proname) AS name, p.provolatile = 'v' AS vol FROM pg_proc p \
           JOIN pg_namespace n ON n.oid = p.pronamespace WHERE {user}) \
         SELECT x.*, NOT EXISTS (SELECT 1 FROM userfn u2 WHERE u2.name = x.name AND NOT EXISTS ( \
             SELECT 1 FROM pg_depend e2 WHERE e2.classid = 'pg_proc'::regclass AND e2.objid = u2.oid AND e2.deptype = 'e')) \
         FROM ( \
         SELECT 'f' AS how, u.name, u.vol, '' AS detail FROM userfn u WHERE u.name IN (SELECT n FROM fn) \
         UNION ALL SELECT 'o', u.name, u.vol, o.oprname FROM pg_operator o JOIN userfn u ON u.oid = o.oprcode \
         UNION ALL SELECT 'c', u.name, u.vol, format_type(c.castsource, NULL) || ' → ' || format_type(c.casttarget, NULL) \
           FROM pg_cast c JOIN userfn u ON u.oid = c.castfunc \
           WHERE c.casttarget IN (SELECT oid FROM types) OR c.castsource IN ( \
             SELECT t.oid FROM types x JOIN pg_type t ON t.oid = x.oid JOIN pg_namespace n ON n.oid = t.typnamespace \
             WHERE {user}) \
         UNION ALL SELECT 'd', u.name, u.vol, format_type(k.contypid, NULL) FROM doms d \
           JOIN pg_constraint k ON k.contypid = d.oid \
           JOIN pg_depend dp ON dp.classid = 'pg_constraint'::regclass AND dp.objid = k.oid AND dp.refclassid = 'pg_proc'::regclass \
           JOIN userfn u ON u.oid = dp.refobjid \
         {dry_parts}) x"
    );
    let params = vec![
        Param::Text(serde_json::to_string(&names).unwrap_or_else(|_| "[]".into())),
        Param::Text(serde_json::to_string(&types).unwrap_or_else(|_| "[]".into())),
        Param::Text(serde_json::to_string(&relations).unwrap_or_else(|_| "[]".into())),
    ];
    let r = meta_all(rel, &sql, params, 100_000).await?;
    let mut out = Vec::new();
    for row in r.rows {
        let g = |i: usize| row.get(i).and_then(text).unwrap_or_default();
        let how = g(0).chars().next().unwrap_or('f');
        let volatile = matches!(g(2).as_str(), "t" | "true");
        let call = Call {
            how,
            function: g(1),
            volatile,
            detail: g(3),
            extension: matches!(g(4).as_str(), "t" | "true"),
        };
        // An operator counts only where the plan uses it (`a ### b`, `OPERATOR(s.###)`).
        if how == 'o' && !exprs.iter().any(|e| e.contains(&call.detail)) {
            continue;
        }
        out.push(call);
    }
    Ok(out)
}

/// PostgreSQL: what the statement really calls, once views and SQL functions are expanded.
/// Refuses the side-effect functions (also when a view calls them), user-defined VOLATILE
/// functions and operators (a read-only transaction does not stop advisory locks, ending
/// sessions or `dblink`), and — on a connection with sensitive columns — any user-defined
/// function (it may read a sensitive column inside) and the statistics catalogs.
async fn pg_read_check(ctx: &Ctx<'_>, rel: &dyn RelationalConnection, stmt: &str) -> DbResult<()> {
    let sensitive = !ctx.sens.is_empty();
    let f = pg_plan(rel, stmt).await?;
    // Settings read by name anywhere in the plan (also inside views and SQL functions).
    let mut settings = Vec::new();
    for e in &f.exprs {
        // An expression that doesn't read: which settings it names can't be told.
        let t = lex(e, Dialect::Postgres, Backslash::Literal)
            .map_err(|_| deny(tras!(AGENT_MCP_PLAN_EXPRESSION_UNREADABLE), tras!(AGENT_MCP_CHECK_TOO_BIG_HINT)))?;
        settings.extend(super::guard::sql::pg_settings_read(e, &t).map_err(denied)?);
    }
    pg_settings_check(rel, &settings).await?;
    if f.functions.iter().any(|n| n == "pg_get_functiondef") {
        pg_functiondef_check(rel, &f.exprs).await?;
    }
    // Also behind a view of the database.
    if let Some(name) = f.functions.iter().chain(f.relations.iter().map(|(_, r)| r)).find(|n| super::guard::sql::pg_statement_extension(n)) {
        return Err(deny(tra!(AGENT_MCP_PG_STATEMENT_EXTENSION, name), tras!(AGENT_MCP_PG_STATEMENT_EXTENSION_HINT)));
    }
    if f.functions.iter().any(|n| n == "pg_show_all_file_settings") {
        return Err(deny(tras!(AGENT_MCP_PG_FILE_SETTINGS), tras!(AGENT_MCP_PG_SHOW_ALL_HINT)));
    }
    for name in &f.functions {
        if let Some(why) = refused_function(Dialect::Postgres, name) {
            return Err(deny(
                tra!(AGENT_MCP_NAME_ISNT_ALLOWED_WHY_CHECKED, name, why),
                tras!(AGENT_MCP_REMOVE_FUNCTION_USE_VIEW_DOESNT),
            ));
        }
        // Nothing but statement text comes out of it, and no view of PostgreSQL's own uses
        // it: through a view or a SQL function of the database, it is that text.
        if name == "pg_stat_get_backend_activity" {
            return Err(deny(
                tra!(AGENT_MCP_READS_SESSION_TEXT_THROUGH, name),
                tras!(AGENT_MCP_SESSION_TEXT_FUNCTION_HINT),
            ));
        }
    }
    for (_, r) in &f.relations {
        if PG_SECRET_RELATIONS.contains(&r.as_str()) {
            return Err(deny(
                tra!(AGENT_MCP_R_CANT_READ_HOLDS_ACCOUNT, r),
                tras!(AGENT_MCP_SYSTEM_TABLES_ABOUT_ACCOUNTS_PASSWORDS),
            ));
        }
        if sensitive && STATS_RELATIONS.contains(&r.as_str()) {
            return Err(deny(
                tra!(AGENT_MCP_CONNECTION_HAS_SENSITIVE_COLUMNS_SO_STATISTICS, r),
                tras!(AGENT_MCP_USE_COUNT_GROUPING_NON_SENSITIVE),
            ));
        }
    }
    let calls = pg_calls(rel, &f.functions, &f.exprs, &f.types, &f.relations, false).await?;
    if let Some(c) = calls.iter().find(|c| c.volatile) {
        return Err(deny(
            tra!(
                AGENT_MCP_GOING_THROUGH_CALLEE_ISNT_ALLOWED,
                callee = c.describe_for_agent()
            ),
            tras!(AGENT_MCP_IF_REALLY_ONLY_READS_ASK),
        ));
    }
    if sensitive {
        if let Some(c) = calls.iter().find(|c| c.how == 'f') {
            return Err(deny(
                tra!(
                    AGENT_MCP_CONNECTION_HAS_SENSITIVE_COLUMNS_SO_CALLEE,
                    callee = c.describe_for_agent()
                ),
                tras!(AGENT_MCP_WRITE_QUERY_DIRECTLY_WITHOUT_OWN),
            ));
        }
    }
    Ok(())
}

/// MySQL stored functions `src` calls under ANY quote reading, directly or through the views
/// it names (a 1.7.0 problem — `'a\'' OR f() -- '` hides `f` in a string while
/// backslashes don't escape, and the server with its default sql_mode runs it). The one
/// check the agent's reads, its write dry runs and 问答's reads share. `None`: a reading
/// can't be read — treat as calling one.
pub(super) async fn mysql_routines_every_reading(
    rel: &dyn RelationalConnection,
    src: &str,
) -> DbResult<Option<Vec<String>>> {
    let Some(readings) = super::guard::sql::mysql_readings(src) else {
        return Ok(None);
    };
    let mut out = Vec::new();
    for t in &readings {
        out.extend(mysql_routines(rel, t).await?);
    }
    out.sort();
    out.dedup();
    Ok(Some(out))
}

/// The first own routine [`mysql_routines_every_reading`] finds, or `?` when the text can't
/// be read under every reading.
pub(super) async fn mysql_first_routine(rel: &dyn RelationalConnection, src: &str) -> DbResult<Option<String>> {
    Ok(match mysql_routines_every_reading(rel, src).await? {
        None => Some("?".to_owned()),
        Some(v) => v.into_iter().next(),
    })
}

/// MySQL stored functions the statement calls, directly or through the views it names
/// (VIEW_ROUTINE_USAGE, from 8.0.13: a view's own calls). Every name looked up, in pieces. With
/// sensitive columns the views behind those are looked at too ([`mysql_view_functions`]).
pub(super) async fn mysql_routines(
    rel: &dyn RelationalConnection,
    tokens: &[Token],
) -> DbResult<Vec<String>> {
    let called = called_functions(tokens);
    let names = idents(tokens);
    // The server's own schemas (`sys.format_statement` behind `processlist`) are built in.
    let system = "('sys', 'performance_schema', 'mysql', 'information_schema')";
    let mut out: Vec<String> = Vec::new();
    for chunk in called.chunks(LOOKUP_CHUNK) {
        let list = vec!["?"; chunk.len()].join(", ");
        let r = meta(
            rel,
            &format!(
                "SELECT ROUTINE_NAME FROM information_schema.ROUTINES WHERE lower(ROUTINE_NAME) IN ({list}) \
                 AND lower(ROUTINE_SCHEMA) NOT IN {system}"
            ),
            chunk.iter().map(|n| Param::Text(n.clone())).collect(),
            1000,
        )
        .await?;
        out.extend(r.rows.iter().filter_map(|row| row.first().and_then(text)));
    }
    for chunk in names.chunks(LOOKUP_CHUNK) {
        let list = vec!["?"; chunk.len()].join(", ");
        let r = meta(
            rel,
            &format!(
                "SELECT SPECIFIC_NAME FROM information_schema.VIEW_ROUTINE_USAGE WHERE lower(TABLE_NAME) IN ({list}) \
                 AND lower(TABLE_SCHEMA) NOT IN {system} AND lower(SPECIFIC_SCHEMA) NOT IN {system}"
            ),
            chunk.iter().map(|n| Param::Text(n.clone())).collect(),
            1000,
        )
        .await;
        match r {
            Ok(r) => out.extend(r.rows.iter().filter_map(|row| row.first().and_then(text))),
            // Servers without VIEW_ROUTINE_USAGE (before 8.0.13): the definitions are read
            // when there are sensitive columns ([`mysql_view_functions`]).
            Err(_) => break,
        }
    }
    out.sort();
    out.dedup();
    Ok(out)
}

/// MySQL, on a connection with sensitive columns: the first view the statement reaches (views
/// inside views too, to the end) whose definition calls a function defined in the database,
/// and that function. Such a function may read a sensitive column inside, where the result
/// can't show it. Read from the definitions (every version; VIEW_ROUTINE_USAGE lists only a
/// view's own calls), under every quote reading; one that reads under none is `?`. A
/// definition this login doesn't see is left to the view rules (the whole view is hidden).
async fn mysql_view_functions(
    rel: &dyn RelationalConnection,
    defs: &[(String, ViewDef)],
) -> DbResult<Option<(String, String)>> {
    const SYSTEM: [&str; 4] = ["sys", "performance_schema", "mysql", "information_schema"];
    let mut calls: Vec<(String, String)> = Vec::new();
    for (name, v) in defs.iter().filter(|(_, v)| !SYSTEM.contains(&v.schema.as_str())) {
        let Some(def) = v.def.as_deref() else { continue };
        let Some(all) = mysql_definition_readings(def) else {
            return Ok(Some((name.clone(), "?".to_owned())));
        };
        for f in all.iter().flat_map(|t| called_functions(t)) {
            calls.push((f, name.clone()));
        }
    }
    let mut names: Vec<String> = calls.iter().map(|(f, _)| f.clone()).collect();
    names.sort();
    names.dedup();
    let system = SYSTEM.iter().map(|x| format!("'{x}'")).collect::<Vec<_>>().join(", ");
    for chunk in names.chunks(LOOKUP_CHUNK) {
        let list = vec!["?"; chunk.len()].join(", ");
        let r = meta(
            rel,
            &format!(
                "SELECT lower(ROUTINE_NAME) FROM information_schema.ROUTINES WHERE lower(ROUTINE_NAME) IN ({list}) \
                 AND lower(ROUTINE_SCHEMA) NOT IN ({system})"
            ),
            chunk.iter().map(|n| Param::Text(n.clone())).collect(),
            1000,
        )
        .await?;
        if let Some(f) = r.rows.iter().filter_map(|row| row.first().and_then(text)).next() {
            let view = calls.iter().find(|(c, _)| *c == f).map(|(_, v)| v.clone()).unwrap_or_default();
            return Ok(Some((view, f)));
        }
    }
    Ok(None)
}

// ---------------------------------------------------------------------------------------
// Before a write is tried (approval estimates)
// ---------------------------------------------------------------------------------------

/// Whether a write may be tried and rolled back before the owner approves it, and if not,
/// why; plus the planner's row estimate when one can be had without running anything.
pub(super) struct DryRunCheck {
    pub blocker: Option<String>,
    pub planned_rows: Option<f64>,
    /// MySQL: tables found that a rollback doesn't take back, whatever else blocked it.
    pub no_rollback: Vec<super::approval::NoRollback>,
}

impl DryRunCheck {
    fn blocked(why: String, planned_rows: Option<f64>) -> DbResult<Self> {
        Ok(Self {
            blocker: Some(why),
            planned_rows,
            no_rollback: Vec::new(),
        })
    }
}

/// PostgreSQL: every change is rolled back, but what user-defined code does is not
/// (advisory locks, `dblink`, …): no dry run when the statement — or a view, a default, a
/// trigger it sets off — calls a user-defined function. Runs inside the caller's
/// transaction; only plans, never executes.
pub(super) async fn pg_dry_run_check(
    rel: &dyn RelationalConnection,
    stmt: &str,
    tokens: &[Token],
) -> DbResult<DryRunCheck> {
    // Called right in the text: not even planned (planning runs IMMUTABLE functions).
    let direct = pg_calls(rel, &called_functions(tokens), &[], &[], &[], false).await?;
    if let Some(c) = direct.iter().find(|c| c.how == 'f') {
        return DryRunCheck::blocked(tr!(AGENT_STATEMENT_CALLS_CALLEE, callee = c.describe()), None);
    }
    let plan = match pg_plan(rel, stmt).await {
        Ok(p) => p,
        // (Planning waits for the table's locks too.)
        Err(e) if is_timeout(&e) => return DryRunCheck::blocked(trs!(AGENT_PLAN_CHECK_TIMED_OUT).to_owned(), None),
        Err(e) => {
            return DryRunCheck::blocked(
                tr!(AGENT_CANT_CHECK_EXECUTION_PLAN_MESSAGE, message = e.message),
                None,
            )
        }
    };
    for f in &plan.functions {
        if refused_function(Dialect::Postgres, f).is_some() {
            return DryRunCheck::blocked(tr!(AGENT_ONCE_EXPANDED_CALLS_F, f), plan.rows);
        }
    }
    let calls = pg_calls(
        rel,
        &plan.functions,
        &plan.exprs,
        &plan.types,
        &plan.relations,
        true,
    )
    .await?;
    // Triggers first: the most common way a write runs user code.
    if let Some(c) = calls
        .iter()
        .find(|c| c.how == 't')
        .or_else(|| calls.first())
    {
        let why = match c.how {
            // The table may be the statement's own, or one a cascade or a partition reaches.
            't' => tr!(AGENT_WRITING_FIRES_CALLEE_WHAT_USER, callee = c.describe()),
            'f' => tr!(AGENT_ONCE_EXPANDED_VIEWS_DEFAULTS_RULES, callee = c.describe()),
            _ => tr!(AGENT_GOES_THROUGH_CALLEE, callee = c.describe()),
        };
        return DryRunCheck::blocked(why, plan.rows);
    }
    Ok(DryRunCheck {
        blocker: None,
        planned_rows: plan.rows,
        no_rollback: Vec::new(),
    })
}

/// MySQL: a dry run is rolled back only where every table written — the statement's own,
/// those behind its views, those its triggers write — uses a transactional engine (InnoDB),
/// and no stored function or procedure runs. Anything that cannot be confirmed blocks it.
/// DDL and other statements that commit by themselves never get here (`dry_run_ok`).
///
/// Runs with the dry run's transaction begun and nothing done in it yet. When the write goes
/// through views, that transaction is ended for [`mysql_views_planned`] and begun again before
/// this returns.
pub(super) async fn mysql_dry_run_check(
    rel: &dyn RelationalConnection,
    db: Option<&str>,
    stmt: &str,
    tokens: &[Token],
    mariadb: bool,
    limit: Duration,
) -> DbResult<DryRunCheck> {
    if let Some(r) = mysql_first_routine(rel, stmt).await? {
        // Not even EXPLAINed: the optimizer may evaluate a function while planning. Under
        // every quote reading.
        return DryRunCheck::blocked(tr!(AGENT_STATEMENT_CALLS_USER_DEFINED_FUNCTION, r), None);
    }
    // Sequences (MariaDB): a rollback doesn't undo NEXTVAL / SETVAL, and the optimizer may
    // evaluate them while planning, so the statement is not even EXPLAINed. Under every
    // quote reading.
    let moves = super::guard::sql::mysql_readings(stmt)
        .and_then(|all| all.iter().find_map(|t| super::guard::sql::dry_run_sequence(Dialect::Mysql, t)));
    if let Some(what) = moves {
        return DryRunCheck::blocked(tr!(AGENT_STATEMENT_MOVES_SEQUENCE, what), None);
    }
    // Locks, sleeps, files: not undone by the rollback (as PostgreSQL's dry run).
    let refused = super::guard::sql::mysql_readings(stmt).and_then(|all| {
        all.iter()
            .flat_map(|t| called_functions(t))
            .find(|n| refused_function(Dialect::Mysql, n).is_some())
    });
    if let Some(f) = refused {
        return DryRunCheck::blocked(tr!(AGENT_STATEMENT_CALLS_CALLEE, callee = format!("{f}()")), None);
    }
    let db = match db {
        Some(d) => d.to_owned(),
        None => match mysql_db(rel, None).await {
            Ok(d) => d,
            Err(_) => {
                return DryRunCheck::blocked(
                    trs!(AGENT_UNKNOWN_WHICH_DATABASE_STATEMENT_RUNS).to_owned(),
                    None,
                )
            }
        },
    }
    .to_lowercase();
    // Candidate tables: every name, in the current schema and in the schema it is qualified with.
    let (want, targets) = match dry_run_names(stmt, tokens, &db) {
        Ok(v) => v,
        Err(why) => return DryRunCheck::blocked(why, None),
    };
    let version = mysql_version(rel).await?;
    let mut explain = false;
    let mut views = Vec::new();
    let mut no_rollback = Vec::new();
    let mut found = mysql_tables_check(rel, want, &targets, &mut explain, &mut views, &mut no_rollback, mariadb, version)
        .await?
        .map(|why| TablesBlock { why, explain });
    // Planned last, once everything else is known (planning the write plans its views too).
    if matches!(found, None | Some(TablesBlock { explain: true, .. })) && !views.is_empty() {
        let why = match mysql_view_calls(rel, &views, mariadb, version).await? {
            Some(why) => Some(why),
            None => mysql_views_planned(rel, &views, mariadb, limit).await?,
        };
        if let Some(why) = why {
            found = Some(TablesBlock { why, explain: false });
        }
    }
    // EXPLAIN plans the statement, and MariaDB's optimizer evaluates subqueries while planning
    // (a sequence behind a view moves). Only when every table is known and plain: none or
    // only non-transactional ones are in the way.
    let planned_rows = match &found {
        None | Some(TablesBlock { explain: true, .. }) => mysql_explain_rows(rel, stmt, &targets).await,
        Some(_) => None,
    };
    Ok(DryRunCheck {
        blocker: found.map(|b| b.why),
        planned_rows,
        no_rollback,
    })
}

/// Why the tables of a MySQL write block its dry run, and whether planning it (EXPLAIN) is
/// still safe: only when everything it reaches is known (a table that can't be rolled back
/// stops the dry run, not the plan).
struct TablesBlock {
    why: String,
    explain: bool,
}


/// The tables a MySQL write changes as named in it (INSERT [INTO], UPDATE, DELETE … FROM, at
/// the statement's own level), as (schema, table) in lower case. `None` when one of them isn't
/// a name, or none is found: the dry run is not tried on a table that wasn't checked.
fn write_targets(tokens: &[Token], db: &str) -> Option<Vec<(String, String)>> {
    named_writes(tokens, db, false).filter(|t| !t.is_empty())
}

/// Every (database, name) a write may reach, and the tables it writes.
type DryRunNames = (HashSet<(String, String)>, Vec<(String, String)>);

/// The tables a MySQL write may reach, for [`mysql_tables_check`]: every name, in the current
/// database and in the one it is qualified with, and the tables it writes. (The statement reads
/// the same under every quote reading, and `"…"` is a name in all of them.) Something the
/// tokens don't read (braces, a stray backslash, two names written together) may be a name
/// the server reads, a table the checks would never see: `Err` with why.
fn dry_run_names(stmt: &str, tokens: &[Token], db: &str) -> Result<DryRunNames, String> {
    if let Some(text) = dry_run_unread(stmt, tokens) {
        return Err(tr!(AGENT_CANT_READ_PART_OF_STATEMENT, text));
    }
    let mut want: HashSet<(String, String)> = HashSet::new();
    for (i, t) in tokens.iter().enumerate() {
        let Some(n) = t.name() else { continue };
        want.insert((db.to_owned(), n.clone()));
        if i >= 2 && tokens[i - 1].is_punct(".") {
            if let Some(q) = tokens[i - 2].name() {
                want.insert((q, n));
            }
        }
    }
    let targets = write_targets(tokens, db).ok_or_else(|| trs!(AGENT_CANT_TELL_TABLE_CHANGED).to_owned())?;
    Ok((want, targets))
}

/// MySQL punctuation and operators a write may use (`<=>`, `->>`, `<<`, `&&` come as two).
const MYSQL_PUNCT: &[&str] = &[
    "(", ")", ".", ",", "*", "=", "<", ">", "<=", ">=", "<>", "!=", "+", "-", "/", "%", "!", "~", "^", "&", "|", "||", "->", ":=",
];

/// The first part of a MySQL statement the dry run's checks don't read, as written: punctuation
/// not on [`MYSQL_PUNCT`] (ODBC braces, a backslash outside a string), a named parameter, or
/// two names / numbers written together. The server may read a name there.
fn dry_run_unread(stmt: &str, tokens: &[Token]) -> Option<String> {
    use super::guard::sql::Tok;
    let text = |t: &Token| stmt.get(t.start..t.end).unwrap_or_default().to_owned();
    let word = |t: &Token| matches!(t.tok, Tok::Word(_) | Tok::Quoted(_) | Tok::Number);
    for (i, t) in tokens.iter().enumerate() {
        match &t.tok {
            Tok::Punct(p) if !MYSQL_PUNCT.contains(&p.as_str()) => return Some(text(t)),
            Tok::Param if text(t) != "?" => return Some(text(t)),
            _ => {}
        }
        if let Some(next) = tokens.get(i + 1) {
            if word(t) && word(next) && t.end == next.start {
                return Some(stmt.get(t.start..next.end).unwrap_or_default().to_owned());
            }
        }
    }
    None
}

/// [`write_targets`] for any MySQL text, a trigger's body too (`AFTER INSERT ON t` is the
/// trigger's event, not a write): `None` when a table written isn't a name. `as_written`: the
/// names in the case they're written in (`db` too), not lower-cased.
fn named_writes(tokens: &[Token], db: &str, as_written: bool) -> Option<Vec<(String, String)>> {
    let name = |t: &Token| match &t.tok {
        super::guard::sql::Tok::Word(w) | super::guard::sql::Tok::Quoted(w) if as_written => Some(w.clone()),
        _ => t.name(),
    };
    let mut out = Vec::new();
    let mut depth = 0i32;
    let mut deleting = false;
    for (i, t) in tokens.iter().enumerate() {
        if t.is_punct("(") {
            depth += 1;
        } else if t.is_punct(")") {
            depth -= 1;
        } else if t.tok == super::guard::sql::Tok::Semi {
            deleting = false;
        }
        if depth != 0 {
            continue;
        }
        let prev = i.checked_sub(1).map(|p| &tokens[p]);
        let event = prev.is_some_and(|p| p.is_word("BEFORE") || p.is_word("AFTER"));
        if t.is_word("DELETE") && !event {
            deleting = true;
        }
        // `INSERT t …` (without INTO); with INTO the INTO is taken below.
        let insert = t.is_word("INSERT") && !event;
        // (`FOR UPDATE` locks; `ON DUPLICATE KEY UPDATE` changes the table INTO names.)
        let after = insert
            || t.is_word("INTO")
            || (t.is_word("UPDATE") && !event && prev.is_none_or(|p| !p.is_word("FOR") && !p.is_word("KEY")))
            || (t.is_word("FROM") && deleting);
        if !after {
            continue;
        }
        if t.is_word("FROM") {
            deleting = false;
        }
        let mut j = i + 1;
        while tokens.get(j).is_some_and(|x| {
            ["LOW_PRIORITY", "DELAYED", "HIGH_PRIORITY", "IGNORE", "QUICK"].iter().any(|w| x.is_word(w))
        }) {
            j += 1;
        }
        if insert && tokens.get(j).is_some_and(|x| x.is_word("INTO")) {
            continue;
        }
        let a = tokens.get(j).and_then(name)?;
        if tokens.get(j + 1).is_some_and(|x| x.is_punct(".")) {
            out.push((a, tokens.get(j + 2).and_then(name)?));
            continue;
        }
        out.push((db.to_owned(), a));
    }
    Some(out)
}

/// Whether table and database names are case-sensitive on the server (`lower_case_table_names`
/// = 0); true when it can't be told.
async fn mysql_case_sensitive_names(rel: &dyn RelationalConnection) -> DbResult<bool> {
    let v = meta(rel, "SELECT CAST(@@lower_case_table_names AS CHAR)", vec![], 1).await?;
    let v = v.rows.first().and_then(|r| r.first()).and_then(text).unwrap_or_default();
    Ok(!matches!(v.trim(), "1" | "2"))
}

/// The server's version as numbers (`8.4.13`, `10.11.20-MariaDB-…`); (0, 0, 0) when it can't
/// be read, which no list of built-in functions covers.
async fn mysql_version(rel: &dyn RelationalConnection) -> DbResult<(u32, u32, u32)> {
    let v = meta(rel, "SELECT VERSION()", vec![], 1).await?;
    let v = v.rows.first().and_then(|r| r.first()).and_then(text).unwrap_or_default();
    let mut n = v.split(|c: char| !c.is_ascii_digit()).map(|p| p.parse::<u32>().ok());
    Ok(match (n.next().flatten(), n.next().flatten(), n.next().flatten()) {
        (Some(a), Some(b), Some(c)) => (a, b, c),
        _ => (0, 0, 0),
    })
}

/// The owner's reason a call in a trigger body or a view definition stops a dry run.
fn dry_run_call_why(c: super::guard::sql::DryRunCall, trigger: Option<&str>, view: &str) -> String {
    use super::guard::sql::DryRunCall;
    match (c, trigger) {
        (DryRunCall::Unknown(f), Some(name)) => tr!(AGENT_TRIGGER_CALLS_UNKNOWN_FUNCTION, name, f),
        (DryRunCall::Refused(f), Some(name)) => tr!(AGENT_TRIGGER_CALLS_REFUSED_FUNCTION, name, f),
        (DryRunCall::Unknown(f), None) => tr!(AGENT_VIEW_CALLS_UNKNOWN_FUNCTION, view, f),
        (DryRunCall::Refused(f), None) => tr!(AGENT_VIEW_CALLS_REFUSED_FUNCTION, view, f),
    }
}

/// Whether the definitions of the views a write goes through (`views`: schema and name as
/// stored) call only built-in functions that don't stop a dry run ([`dry_run_call`]):
/// `Some(why)` when one doesn't, or can't be seen or read. information_schema lists only the
/// stored functions this login may run, so a view may call one it doesn't list.
///
/// [`dry_run_call`]: super::guard::sql::dry_run_call
async fn mysql_view_calls(
    rel: &dyn RelationalConnection,
    views: &[(String, String)],
    mariadb: bool,
    version: (u32, u32, u32),
) -> DbResult<Option<String>> {
    let bt = |s: &str| format!("`{}`", s.replace('`', "``"));
    let mut defs: HashMap<(String, String), String> = HashMap::new();
    for chunk in views.chunks(LOOKUP_CHUNK) {
        let ph = vec!["(?, ?)"; chunk.len()].join(", ");
        let r = meta_all(
            rel,
            &format!("SELECT TABLE_SCHEMA, TABLE_NAME, VIEW_DEFINITION FROM information_schema.VIEWS WHERE (TABLE_SCHEMA, TABLE_NAME) IN ({ph})"),
            chunk.iter().flat_map(|(a, b)| [Param::Text(a.clone()), Param::Text(b.clone())]).collect(),
            LOOKUP_CHUNK,
        )
        .await?;
        for row in &r.rows {
            let g = |i: usize| row.get(i).and_then(text).unwrap_or_default();
            defs.insert((g(0), g(1)), g(2));
        }
    }
    for (schema, name) in views {
        let view = format!("{}.{}", bt(schema), bt(name));
        let Some(def) = defs.get(&(schema.clone(), name.clone())).filter(|d| !d.trim().is_empty()) else {
            return Ok(Some(tr!(AGENT_CANT_SEE_VIEW_DEFINITION, view)));
        };
        let Some(all) = mysql_definition_readings(def) else {
            return Ok(Some(tr!(AGENT_CANT_READ_VIEW_DEFINITION, view)));
        };
        if let Some(c) = all.iter().find_map(|t| super::guard::sql::dry_run_call(t, mariadb, version)) {
            return Ok(Some(dry_run_call_why(c, None, &view)));
        }
    }
    Ok(None)
}

/// Whether the server plans a SELECT of each view the write goes through (`views`: schema and
/// name as stored) where nothing can be changed: `Some(why)` when one isn't.
///
/// The server plans one only for a login with SHOW VIEW and SELECT on every view behind it and
/// SELECT on every table, so this confirms the login sees all of what is behind (information_schema
/// lists only what it has privileges on). Planning may evaluate what is behind a view: a constant
/// subquery, a stored function, a derived table, a sequence (5.7 evaluates most of them, 8.x a
/// constant subquery, MariaDB moves a sequence), and a function may change a table that a
/// rollback doesn't undo (MyISAM). So the dry run's transaction is ended (nothing was done in
/// it), each view is planned in a read-only transaction with a time limit, where the server
/// refuses to open a table for writing, and the dry run's transaction is begun again.
async fn mysql_views_planned(
    rel: &dyn RelationalConnection,
    views: &[(String, String)],
    mariadb: bool,
    limit: Duration,
) -> DbResult<Option<String>> {
    let bt = |s: &str| format!("`{}`", s.replace('`', "``"));
    rel.execute("ROLLBACK", 0).await?;
    rel.execute("START TRANSACTION READ ONLY", 0).await?;
    let mut why = None;
    for (schema, name) in views {
        let view = format!("{}.{}", bt(schema), bt(name));
        // MariaDB's limit is in seconds and set for the statement; MySQL's is a hint.
        let sql = if mariadb {
            format!("SET STATEMENT max_statement_time = {} FOR EXPLAIN SELECT 1 FROM {view}", limit.as_secs_f64())
        } else {
            format!("EXPLAIN SELECT /*+ MAX_EXECUTION_TIME({}) */ 1 FROM {view}", limit.as_millis().max(1))
        };
        if let Err(e) = meta(rel, &sql, vec![], 1000).await {
            why = Some(tr!(AGENT_VIEW_NOT_PLANNED_READ_ONLY, view, error = e.message));
            break;
        }
    }
    rel.execute("ROLLBACK", 0).await?;
    rel.execute("START TRANSACTION", 0).await?;
    Ok(why)
}

/// `explain` is set when the statement may still be planned: everything it reaches is known
/// and the only problem is a table that can't be rolled back. `views` gets the views it goes
/// through, schema and name as stored, for [`mysql_views_planned`]; `no_rollback` the tables
/// found that can't be rolled back, when that is what blocks the dry run.
#[allow(clippy::too_many_arguments)]
async fn mysql_tables_check(
    rel: &dyn RelationalConnection,
    mut want: HashSet<(String, String)>,
    targets: &[(String, String)],
    explain: &mut bool,
    views_out: &mut Vec<(String, String)>,
    no_rollback: &mut Vec<super::approval::NoRollback>,
    mariadb: bool,
    version: (u32, u32, u32),
) -> DbResult<Option<String>> {
    let mut seen = Seen::new();
    let mut asked: HashSet<(String, String)> = HashSet::new();
    // Base tables whose triggers were looked at, as the server has them.
    let mut triggers_done: HashSet<(String, String)> = HashSet::new();
    // (schema, table) a trigger writes -> the trigger; and as written in its body.
    let mut trigger_writes: Vec<((String, String), String)> = Vec::new();
    let mut trigger_writes_as_written: Vec<((String, String), String)> = Vec::new();
    for _round in 0..8 {
        want.retain(|k| !asked.contains(k));
        if want.is_empty() {
            break;
        }
        let list: Vec<(String, String)> = want.drain().collect();
        asked.extend(list.iter().cloned());
        let ph = vec!["(?, ?)"; list.len()].join(", ");
        let params: Vec<Param> = list
            .iter()
            .flat_map(|(a, b)| [Param::Text(a.clone()), Param::Text(b.clone())])
            .collect();
        let r = meta_all(
            rel,
            &format!(
                "SELECT lower(TABLE_SCHEMA), lower(TABLE_NAME), TABLE_TYPE, COALESCE(ENGINE, ''), TABLE_SCHEMA, TABLE_NAME \
                 FROM information_schema.TABLES WHERE (lower(TABLE_SCHEMA), lower(TABLE_NAME)) IN ({ph})"
            ),
            params,
            10_000,
        )
        .await?;
        let mut views: Vec<(String, String)> = Vec::new();
        // (name in lower case, the table as the server has it)
        let mut bases: Vec<((String, String), Found)> = Vec::new();
        for row in &r.rows {
            let g = |i: usize| row.get(i).and_then(text).unwrap_or_default();
            let key = (g(0), g(1));
            let found = Found { schema: g(4), table: g(5), ty: g(2), engine: g(3) };
            if found.is_view() {
                views_out.push((found.schema.clone(), found.table.clone()));
                if !views.contains(&key) {
                    views.push(key.clone());
                }
            } else if triggers_done.insert((found.schema.clone(), found.table.clone())) {
                bases.push((key.clone(), found.clone()));
            }
            // Every row: two relations whose names differ only in case are both kept.
            let all = seen.entry(key).or_default();
            if !all.iter().any(|f| f.schema == found.schema && f.table == found.table) {
                all.push(found);
            }
        }
        // Names that differ only in case (all the relations of a name come in the round it is
        // asked in): which of them the statement, a view or a trigger reaches isn't told by the
        // name. Unless each is an InnoDB table, nothing is tried or promised.
        let twins = case_twins(&seen);
        if !twins.is_empty() {
            return Ok(Some(tr!(AGENT_NAMES_DIFFER_ONLY_IN_CASE, list = twins_said(&twins))));
        }
        // Views: the tables (and functions) behind them.
        if !views.is_empty() {
            let ph = vec!["(?, ?)"; views.len()].join(", ");
            let params: Vec<Param> = views
                .iter()
                .flat_map(|(a, b)| [Param::Text(a.clone()), Param::Text(b.clone())])
                .collect();
            let used = meta_all(
                rel,
                &format!(
                    "SELECT 't', lower(TABLE_SCHEMA), lower(TABLE_NAME), lower(VIEW_SCHEMA), lower(VIEW_NAME) \
                     FROM information_schema.VIEW_TABLE_USAGE WHERE (lower(VIEW_SCHEMA), lower(VIEW_NAME)) IN ({ph}) \
                     UNION ALL SELECT 'r', SPECIFIC_SCHEMA, SPECIFIC_NAME, '', '' FROM information_schema.VIEW_ROUTINE_USAGE \
                     WHERE (lower(TABLE_SCHEMA), lower(TABLE_NAME)) IN ({ph})"
                ),
                params.iter().cloned().chain(params.iter().cloned()).collect(),
                10_000,
            )
            .await;
            let Ok(used) = used else {
                return Ok(Some(
                    trs!(AGENT_CANT_CONFIRM_WHICH_TABLES_BEHIND).to_owned(),
                ));
            };
            let mut behind: HashSet<(String, String)> = HashSet::new();
            for row in &used.rows {
                let g = |i: usize| row.get(i).and_then(text).unwrap_or_default();
                if g(0) == "r" {
                    return Ok(Some(tr!(AGENT_VIEW_CALLS_USER_DEFINED_FUNCTION, function = g(2))));
                }
                behind.insert((g(3), g(4)));
                want.insert((g(1), g(2)));
            }
            // A view a write goes through has a table behind it: none listed means this login
            // doesn't see how the view is written (no SHOW VIEW).
            if views.iter().any(|v| !behind.contains(v)) {
                return Ok(Some(trs!(AGENT_CANT_CONFIRM_WHICH_TABLES_BEHIND).to_owned()));
            }
        }
        // Triggers of base tables: the tables they write are checked the same way. Of two whose
        // names differ only in case, each by its own name.
        for (key, b) in &bases {
            let twins = seen.get(key).is_some_and(|all| all.len() > 1);
            if !mysql_sees_triggers(rel, key, twins.then_some(b)).await? {
                let t = if twins { format!("{}.{}", b.schema, b.table) } else { b.table.clone() };
                return Ok(Some(tr!(AGENT_ACCOUNT_LACKS_TRIGGER_TABLE_T, t)));
            }
        }
        if !bases.is_empty() {
            let mut keys: Vec<&(String, String)> = bases.iter().map(|(k, _)| k).collect();
            keys.sort();
            keys.dedup();
            let ph = vec!["(?, ?)"; keys.len()].join(", ");
            let params: Vec<Param> = keys
                .iter()
                .flat_map(|(a, b)| [Param::Text(a.clone()), Param::Text(b.clone())])
                .collect();
            let trg = meta_all(
                rel,
                &format!(
                    "SELECT lower(TRIGGER_SCHEMA), TRIGGER_NAME, TRIGGER_SCHEMA FROM information_schema.TRIGGERS \
                     WHERE (lower(EVENT_OBJECT_SCHEMA), lower(EVENT_OBJECT_TABLE)) IN ({ph})"
                ),
                params,
                10_000,
            )
            .await?;
            for row in &trg.rows {
                let g = |i: usize| row.get(i).and_then(text).unwrap_or_default();
                let (sch, name, raw_sch) = (g(0), g(1), g(2));
                // The text as written: `ACTION_STATEMENT` has string escapes
                // already taken out (`'a\''` is stored as `'a''`), so a call one reading hides
                // in a string can't be seen there. `SHOW CREATE TRIGGER` keeps the original.
                let bt = |s: &str| format!("`{}`", s.replace('`', "``"));
                let body = match meta(rel, &format!("SHOW CREATE TRIGGER {}.{}", bt(&raw_sch), bt(&name)), vec![], 1).await {
                    Ok(r) => r.rows.first().and_then(|row| row.get(2)).and_then(text).unwrap_or_default(),
                    Err(_) => String::new(),
                };
                if body.is_empty() || lex(&body, Dialect::Mysql, Backslash::Literal).is_err() {
                    return Ok(Some(tr!(AGENT_CANT_READ_BODY_TRIGGER_NAME, name)));
                }
                // Every quote reading: the trigger may have been made under any
                // sql_mode.
                let Some(all) = super::guard::sql::mysql_readings(&body) else {
                    return Ok(Some(tr!(AGENT_CANT_READ_BODY_TRIGGER_NAME, name)));
                };
                if all.iter().flatten().any(|t| t.is_word("CALL"))
                    || mysql_routines_every_reading(rel, &body).await?.is_none_or(|v| !v.is_empty())
                {
                    return Ok(Some(tr!(AGENT_TRIGGER_NAME_CALLS_STORED_PROCEDURE, name)));
                }
                // Every other call: built in, and none whose effect a rollback doesn't undo.
                // information_schema lists only the stored functions this login may run, and
                // a trigger runs one with its definer's rights.
                if let Some(c) = all.iter().find_map(|toks| super::guard::sql::dry_run_call(toks, mariadb, version)) {
                    return Ok(Some(dry_run_call_why(c, Some(&name), "")));
                }
                let mut writes = Vec::new();
                for toks in &all {
                    let (Some(w), Some(as_written)) = (named_writes(toks, &sch, false), named_writes(toks, &raw_sch, true)) else {
                        return Ok(Some(tr!(AGENT_CANT_TELL_TABLE_TRIGGER_CHANGES, name)));
                    };
                    writes.extend(w);
                    trigger_writes_as_written.extend(as_written.into_iter().map(|w| (w, name.clone())));
                }
                trigger_writes.extend(writes.into_iter().map(|w| (w, name.clone())));
                for toks in &all {
                    for (i, t) in toks.iter().enumerate() {
                        let Some(n) = t.name() else { continue };
                        want.insert((sch.clone(), n.clone()));
                        if i >= 2 && toks[i - 1].is_punct(".") {
                            if let Some(q) = toks[i - 2].name() {
                                want.insert((q, n));
                            }
                        }
                    }
                }
            }
        }
    }
    want.retain(|k| !asked.contains(k));
    if !want.is_empty() {
        return Ok(Some(
            trs!(AGENT_TRIGGERS_VIEWS_NESTED_TOO_DEEPLY).to_owned(),
        ));
    }
    for t in targets {
        if !seen.contains_key(t) {
            return Ok(Some(tr!(
                AGENT_CANT_FIND_TABLE_CHANGE_SCHEMA,
                schema = t.0,
                table = t.1
            )));
        }
    }
    // A table a trigger writes is checked as the statement's own (engine, its triggers, column
    // defaults): one this login doesn't see couldn't be.
    for ((schema, table), name) in &trigger_writes {
        if !seen.contains_key(&(schema.clone(), table.clone())) {
            return Ok(Some(tr!(AGENT_CANT_FIND_TABLE_TRIGGER_WRITES, name, schema, table)));
        }
    }
    // Where names are case-sensitive (`lower_case_table_names` = 0), the table is the one named
    // in that case: `LOG` isn't `log`, and one this login doesn't see may be the one written
    // while another it does see differs only in case.
    if !trigger_writes_as_written.is_empty() && mysql_case_sensitive_names(rel).await? {
        for ((schema, table), name) in &trigger_writes_as_written {
            let key = (schema.to_lowercase(), table.to_lowercase());
            if !seen.get(&key).is_some_and(|all| all.iter().any(|f| f.schema == *schema && f.table == *table)) {
                return Ok(Some(tr!(AGENT_CANT_FIND_TABLE_TRIGGER_WRITES, name, schema, table)));
            }
        }
    }
    // MariaDB sequences, named in the statement, behind a view or in a trigger: InnoDB, but
    // what NEXTVAL / SETVAL do to them is not rolled back.
    let mut sequences: Vec<&Found> = seen.values().flatten().filter(|f| f.is_sequence()).collect();
    sequences.sort_by(|a, b| (&a.schema, &a.table).cmp(&(&b.schema, &b.table)));
    if let Some(Found { schema: s, table: t, .. }) = sequences.first() {
        // Every name of the statement is looked up, an alias too (`UPDATE stock s …` with a
        // sequence `s`): a table a rollback can't undo is the reason to say first.
        let bad = non_transactional(&seen, true);
        if !bad.is_empty() {
            let why = tr!(AGENT_THESE_TABLES_DONT_USE_TRANSACTIONAL, bad = engines_said(&bad));
            *no_rollback = bad;
            return Ok(Some(why));
        }
        return Ok(Some(tr!(AGENT_USES_SEQUENCE_S_T, s, t)));
    }
    // A column default that takes a sequence's next value (`DEFAULT NEXT VALUE FOR s`) moves it
    // for every row inserted.
    let tables: Vec<&(String, String)> = seen
        .iter()
        .filter(|(_, all)| all.iter().any(|f| !f.is_view()))
        .map(|(k, _)| k)
        .collect();
    if !tables.is_empty() {
        let ph = vec!["(?, ?)"; tables.len()].join(", ");
        let params: Vec<Param> = tables
            .iter()
            .flat_map(|(a, b)| [Param::Text(a.clone()), Param::Text(b.clone())])
            .collect();
        let r = meta(
            rel,
            &format!(
                "SELECT TABLE_SCHEMA, TABLE_NAME, COLUMN_NAME FROM information_schema.COLUMNS \
                 WHERE (lower(TABLE_SCHEMA), lower(TABLE_NAME)) IN ({ph}) \
                 AND (lower(COLUMN_DEFAULT) LIKE '%nextval(%' OR lower(COLUMN_DEFAULT) LIKE '%setval(%' \
                 OR lower(COLUMN_DEFAULT) LIKE '%next value for%') ORDER BY 1, 2, 3 LIMIT 1"
            ),
            params,
            1,
        )
        .await?;
        if let Some(row) = r.rows.first() {
            let g = |i: usize| row.get(i).and_then(text).unwrap_or_default();
            return Ok(Some(tr!(AGENT_COLUMN_DEFAULT_TAKES_SEQUENCE, s = g(0), t = g(1), c = g(2))));
        }
    }
    // Everything is known from here on: the plan may be shown even when the dry run isn't.
    *explain = true;
    let bad = non_transactional(&seen, false);
    if !bad.is_empty() {
        let why = tr!(AGENT_THESE_TABLES_DONT_USE_TRANSACTIONAL, bad = engines_said(&bad));
        *no_rollback = bad;
        return Ok(Some(why));
    }
    Ok(None)
}

/// A relation a MySQL write's check found, as the server has it.
#[derive(Debug, Clone)]
struct Found {
    schema: String,
    table: String,
    /// `TABLE_TYPE`: `BASE TABLE`, `VIEW`, MariaDB's `SEQUENCE`…
    ty: String,
    engine: String,
}

impl Found {
    fn is_view(&self) -> bool {
        self.ty.eq_ignore_ascii_case("VIEW")
    }

    fn is_sequence(&self) -> bool {
        self.ty.eq_ignore_ascii_case("SEQUENCE")
    }

    /// A table whose changes a rollback takes back.
    fn rolls_back(&self) -> bool {
        !self.is_view() && !self.is_sequence() && self.engine.eq_ignore_ascii_case("InnoDB")
    }
}

/// What [`mysql_tables_check`] found, by (schema, name) in lower case: every relation of that
/// name, two or more where names differ only in case (`lower_case_table_names` = 0, the default
/// on Linux, lets `t` and `T` both exist, in one database or in two whose names differ so).
type Seen = HashMap<(String, String), Vec<Found>>;

/// The relations of `seen` whose names differ only in case, where not every one of them is an
/// InnoDB table, in order: which of them a statement reaches isn't told by the name, and one
/// may be a table a rollback doesn't take back.
fn case_twins(seen: &Seen) -> Vec<&Found> {
    let mut out: Vec<&Found> = seen
        .values()
        .filter(|all| all.len() > 1 && !all.iter().all(Found::rolls_back))
        .flatten()
        .collect();
    out.sort_by(|a, b| (&a.schema, &a.table).cmp(&(&b.schema, &b.table)));
    out
}

/// [`case_twins`] as the dry run's reason lists them: `s.t（MyISAM）`, `s.T（视图）`.
fn twins_said(twins: &[&Found]) -> String {
    let said: Vec<String> = twins
        .iter()
        .map(|f| {
            let (s, t) = (&f.schema, &f.table);
            if f.is_view() {
                tr!(AGENT_S_T_VIEW, s, t)
            } else if f.is_sequence() {
                tr!(AGENT_S_T_SEQUENCE, s, t)
            } else {
                let engine = if f.engine.is_empty() { trs!(AGENT_MCP_UNKNOWN_ENGINE) } else { f.engine.as_str() };
                tr!(AGENT_S_T_ENGINE, s, t, engine)
            }
        })
        .collect();
    said.join(trs!(AGENT_MCP_LIST_SEP))
}

/// The tables of `seen` a rollback doesn't undo (not InnoDB), as the server names them, with
/// their engine, in order; views left out, and sequences with `no_sequences`.
fn non_transactional(seen: &Seen, no_sequences: bool) -> Vec<super::approval::NoRollback> {
    let mut bad: Vec<super::approval::NoRollback> = seen
        .values()
        .flatten()
        .filter(|f| !f.is_view() && !(no_sequences && f.is_sequence()) && !f.engine.eq_ignore_ascii_case("InnoDB"))
        .map(|f| super::approval::NoRollback { schema: f.schema.clone(), table: f.table.clone(), engine: f.engine.clone() })
        .collect();
    bad.sort_by(|a, b| (&a.schema, &a.table).cmp(&(&b.schema, &b.table)));
    bad
}

/// The tables of [`non_transactional`] as the dry run's reason lists them: `s.t（MyISAM）`, in
/// the order of that text.
fn engines_said(bad: &[super::approval::NoRollback]) -> String {
    let mut said: Vec<String> = bad
        .iter()
        .map(|b| {
            let (s, t) = (&b.schema, &b.table);
            let engine = if b.engine.is_empty() { trs!(AGENT_MCP_UNKNOWN_ENGINE) } else { b.engine.as_str() };
            tr!(AGENT_S_T_ENGINE, s, t, engine)
        })
        .collect();
    said.sort();
    said.join(trs!(AGENT_MCP_LIST_SEP))
}

/// Whether the account can see the triggers of a table (TRIGGER privilege, globally, on the
/// schema or on the table); without it `information_schema.TRIGGERS` silently leaves them out.
/// `key`: the table's (schema, name) in lower case, compared with the grants in lower case: on
/// a server with `lower_case_table_names` = 2 (macOS) a grant may be written in another case
/// than the table. `twin`: the table as the server has it, when another one's name differs only
/// in case; then a grant counts only for the table it names, as the server applies it.
async fn mysql_sees_triggers(
    rel: &dyn RelationalConnection,
    key: &(String, String),
    twin: Option<&Found>,
) -> DbResult<bool> {
    let me = "CONCAT('''', SUBSTRING_INDEX(CURRENT_USER(), '@', 1), '''@''', SUBSTRING_INDEX(CURRENT_USER(), '@', -1), '''')";
    let (schema, table, on_schema, on_table) = match twin {
        None => (&key.0, &key.1, "? LIKE lower(TABLE_SCHEMA)", "lower(TABLE_SCHEMA) = ? AND lower(TABLE_NAME) = ?"),
        Some(f) => (
            &f.schema,
            &f.table,
            "CAST(? AS BINARY) LIKE CAST(TABLE_SCHEMA AS BINARY)",
            "CAST(TABLE_SCHEMA AS BINARY) = CAST(? AS BINARY) AND CAST(TABLE_NAME AS BINARY) = CAST(? AS BINARY)",
        ),
    };
    let r = meta(
        rel,
        &format!(
            "SELECT (SELECT COUNT(*) FROM information_schema.USER_PRIVILEGES WHERE PRIVILEGE_TYPE = 'TRIGGER' AND GRANTEE = {me}) \
             + (SELECT COUNT(*) FROM information_schema.SCHEMA_PRIVILEGES WHERE PRIVILEGE_TYPE = 'TRIGGER' AND GRANTEE = {me} \
                AND {on_schema}) \
             + (SELECT COUNT(*) FROM information_schema.TABLE_PRIVILEGES WHERE PRIVILEGE_TYPE = 'TRIGGER' AND GRANTEE = {me} \
                AND {on_table})"
        ),
        vec![
            Param::Text(schema.clone()),
            Param::Text(schema.clone()),
            Param::Text(table.clone()),
        ],
        1,
    )
    .await?;
    let n: i64 = r
        .rows
        .first()
        .and_then(|row| row.first())
        .and_then(text)
        .and_then(|t| t.parse().ok())
        .unwrap_or(0);
    Ok(n > 0)
}

/// The optimizer's estimate of the rows a MySQL write touches (EXPLAIN only plans it). MySQL
/// marks the row of the table written (`UPDATE`, `DELETE`…); MariaDB calls it `SIMPLE` or
/// `PRIMARY` like the others, so there it is the row of a table the statement writes
/// (`targets`, by name).
async fn mysql_explain_rows(rel: &dyn RelationalConnection, stmt: &str, targets: &[(String, String)]) -> Option<f64> {
    let r = meta(rel, &format!("EXPLAIN {stmt}"), vec![], 100)
        .await
        .ok()?;
    let col = |name: &str| {
        r.columns
            .iter()
            .position(|c| c.name.eq_ignore_ascii_case(name))
    };
    let (st, rows, filtered, table) = (col("select_type")?, col("rows")?, col("filtered"), col("table"));
    let estimate = |row: &Vec<Cell>| -> Option<f64> {
        let n: f64 = row.get(rows).and_then(text)?.parse().ok()?;
        let f: f64 = filtered
            .and_then(|i| row.get(i))
            .and_then(text)
            .and_then(|t| t.parse().ok())
            .unwrap_or(100.0);
        Some((n * f / 100.0).round())
    };
    let kind = |row: &Vec<Cell>| row.get(st).and_then(text).unwrap_or_default().to_ascii_uppercase();
    let marked = r.rows.iter().find_map(|row| {
        matches!(kind(row).as_str(), "DELETE" | "UPDATE" | "INSERT" | "REPLACE").then(|| estimate(row)).flatten()
    });
    if marked.is_some() || r.rows.iter().any(|row| matches!(kind(row).as_str(), "DELETE" | "UPDATE" | "INSERT" | "REPLACE")) {
        return marked;
    }
    let written = |row: &Vec<Cell>| {
        table
            .and_then(|i| row.get(i))
            .and_then(text)
            .is_some_and(|t| targets.iter().any(|(_, name)| name.eq_ignore_ascii_case(&t)))
    };
    r.rows
        .iter()
        .find_map(|row| (matches!(kind(row).as_str(), "SIMPLE" | "PRIMARY") && written(row)).then(|| estimate(row)).flatten())
}

/// Checks that need the database, before the statement runs (inside the read-only
/// transaction). Returns the sensitive-column rules, worked out once for this statement, and
/// the sensitive set they came from (MySQL: with this statement's `performance_schema` /
/// `sys` columns that aren't on the lists).
async fn before_read(
    ctx: &Ctx<'_>,
    rel: &dyn RelationalConnection,
    mariadb: bool,
    db: Option<&str>,
    sql: &str,
    tokens: &[Token],
) -> DbResult<Before> {
    let kind = ctx.cfg.kind;
    let sensitive = !ctx.sens.is_empty();
    if sensitive && kind == DbKind::Mysql && shows_warnings(tokens) {
        return Err(deny(tras!(AGENT_MCP_WARNINGS_WITH_MARKS), tras!(AGENT_MCP_WARNINGS_WITH_MARKS_HINT)));
    }
    if sensitive {
        // SQLite full-text indexes over sensitive data: the index (`MATCH`, prefixes) and its
        // shadow tables hold the words (the authorizer refuses them too).
        if let Some(n) = tokens
            .iter()
            .filter_map(Token::name)
            .find(|n| ctx.sens.blocked.contains(n))
        {
            return Err(deny(
                tra!(AGENT_MCP_N_FULL_TEXT_INDEX_SENSITIVE, n),
                tras!(AGENT_MCP_QUERY_NON_SENSITIVE_COLUMNS_ORIGINAL),
            ));
        }
        // `INDEXED BY` an index on a sensitive column gives the rows in that column's order.
        for (i, t) in tokens.iter().enumerate() {
            if t.is_word("INDEXED") && tokens.get(i + 1).is_some_and(|b| b.is_word("BY")) {
                if let Some(ix) = tokens
                    .get(i + 2)
                    .and_then(Token::name)
                    .filter(|n| ctx.sens.indexes.contains(n))
                {
                    return Err(deny(
                        tra!(AGENT_MCP_INDEX_IX_SENSITIVE_COLUMNS_SO, ix),
                        tras!(AGENT_MCP_REMOVE_INDEXED_NAME_ANOTHER_INDEX),
                    ));
                }
            }
        }
        if let Some(n) = tokens
            .iter()
            .filter_map(Token::name)
            .find(|n| STATS_RELATIONS.contains(&n.as_str()))
        {
            return Err(deny(
                tra!(AGENT_MCP_CONNECTION_HAS_SENSITIVE_COLUMNS_SO, n),
                tras!(AGENT_MCP_USE_COUNT_GROUPING_NON_SENSITIVE),
            ));
        }
    }
    match kind {
        DbKind::Postgres => {
            if let Some(target) = explain_target(sql, tokens) {
                pg_read_check(ctx, rel, target).await?;
            }
            // Lexed again from `sql`: the checked tokens carry offsets into the text the agent
            // sent, which may have had comments in front.
            let own = lex(sql, Dialect::Postgres, Backslash::Literal).map_err(denied)?;
            let names = super::guard::sql::pg_settings_read(sql, &own).map_err(denied)?;
            pg_settings_check(rel, &names).await?;
        }
        DbKind::Mysql => {
            if let Some(name) = mysql_first_routine(rel, sql).await? {
                return Err(deny(
                    tra!(AGENT_MCP_OWN_FUNCTION_NAME_CANT_CALLED, name),
                    tras!(AGENT_MCP_WRITE_QUERY_DIRECTLY_WITHOUT_OWN),
                ));
            }
        }
        _ => {}
    }
    // MariaDB has no VIEW_ROUTINE_USAGE: the views are looked at whether or not anything is
    // marked.
    let mut reached = None;
    let mut may_recurse = false;
    if mariadb {
        let defs = reached_views(kind, rel, db, tokens).await?;
        mariadb_views_check(&defs, ctx.access.account.is_some())?;
        mariadb_engines_check(rel, tokens, &defs).await?;
        may_recurse = tokens.iter().any(|t| t.is_word("RECURSIVE"))
            || defs.iter().any(|(_, v)| v.def.as_deref().is_none_or(|d| d.to_ascii_uppercase().contains("RECURSIVE")));
        reached = Some(defs);
    }
    if !sensitive && ctx.sens.display_only().is_empty() {
        return Ok(Before { rules: Rules::default(), sens: ctx.sens.clone(), notes: Vec::new(), may_recurse });
    }
    let mut defs = match reached {
        Some(d) => d,
        None => reached_views(kind, rel, db, tokens).await?,
    };
    let mut sens = ctx.sens.clone();
    let mut notes = Vec::new();
    if kind == DbKind::Mysql {
        let found = unseen_views(rel, &mut defs, sensitive).await?;
        notes.extend(unseen_notes(rel, &found, ctx.access.account.is_some()).await?);
    }
    // (MariaDB: every call in a view is on a list, checked above.)
    if sensitive && kind == DbKind::Mysql && !mariadb {
        if let Some((view, name)) = mysql_view_functions(rel, &defs).await? {
            return Err(deny(tra!(AGENT_MCP_VIEW_CALLS_OWN_FUNCTION, view, name), tras!(AGENT_MCP_QUERY_TABLES_BEHIND_VIEW)));
        }
    }
    if kind == DbKind::Mysql {
        sens = mysql_elsewhere(rel, sens, db, &mysql_read_databases(db, tokens, &defs).named).await?;
        mysql_views_check(&defs)?;
        for item in mysql_system_columns(rel, tokens, &defs).await? {
            sens = sens.with_display_only(item);
        }
        match withheld_definitions(rel, db, tokens, &defs, &sens).await? {
            Some(Withheld::Show(view, Some(column))) => {
                return Err(deny(tra!(AGENT_MCP_VIEW_DEFINITION_WITHHELD, view, column), tras!(AGENT_MCP_VIEW_DEFINITION_WITHHELD_HINT)));
            }
            Some(Withheld::Show(view, None)) => {
                return Err(deny(tra!(AGENT_MCP_VIEW_DEFINITION_UNREADABLE, view), tras!(AGENT_MCP_VIEW_DEFINITION_WITHHELD_HINT)));
            }
            Some(Withheld::ViewsColumn(views)) => {
                sens = sens.with_display_only(view_definition_column());
                notes.push(if views.is_empty() {
                    tra!(AGENT_MCP_VIEW_DEFINITIONS_TOO_MANY, max = VIEWS_LOOKED_AT)
                } else {
                    tra!(AGENT_MCP_VIEW_DEFINITIONS_WITHHELD, views = withheld_views_list(&views))
                });
            }
            None => {}
        }
    }
    if kind == DbKind::Postgres && names_reach(kind, tokens, &defs, "pg_settings") && pg_settings_risky(rel).await? {
        for name in ["setting", "reset_val", "boot_val"] {
            sens = sens.with_display_only(Sensitive { database: None, schema: None, table: "pg_settings".into(), name: name.into() });
        }
        notes.push(tras!(AGENT_MCP_PG_SETTINGS_VALUES_HIDDEN).to_owned());
    }
    let rules = rules_from(kind, &sens, db, tokens, &defs);
    check_positions_for(tokens, &rules.0, kind != DbKind::Sqlite).map_err(denied)?;
    if sensitive && kind == DbKind::Mysql && plans_statement(tokens) {
        plan_views_check(&defs, &rules.0)?;
    }
    Ok(Before { rules, sens, notes, may_recurse })
}

/// `SHOW WARNINGS` / `SHOW ERRORS` (MySQL, MariaDB): the messages of the session's last
/// statement, which quote the value a conversion failed on and, after EXPLAIN, the statement
/// as the optimizer rewrote it, with the values of rows it read while planning. Two calls of
/// the AI tools land on the same session. `SHOW COUNT(*) WARNINGS` only counts them.
fn shows_warnings(tokens: &[Token]) -> bool {
    let Some(i) = tokens.iter().position(|t| !t.is_punct("(")) else {
        return false;
    };
    tokens[i].is_word("SHOW") && tokens.get(i + 1).is_some_and(|t| t.is_word("WARNINGS") || t.is_word("ERRORS"))
}

/// An `EXPLAIN` / `DESCRIBE` of a statement, not of a table's columns (`DESCRIBE t`).
fn plans_statement(tokens: &[Token]) -> bool {
    matches!(super::guard::sql::first_keyword(tokens).as_deref(), Some("EXPLAIN" | "DESCRIBE" | "DESC"))
        && tokens.iter().skip(1).any(|t| t.is_punct("(") || ["SELECT", "WITH", "VALUES", "TABLE"].iter().any(|k| t.is_word(k)))
}

/// MySQL and MariaDB work the values of a row they read while planning (one found by its
/// primary or a unique key) into the plan they print: into a condition that joins it to another
/// table (`lookup on b using email (email='…')`, MariaDB's `const_condition`), and MySQL 5.7
/// into a subquery it ran once. The statement's own use of a marked column is held to the
/// select list and `IS [NOT] NULL` already, which planning doesn't print; a view the statement
/// goes through is held to the same here, and more: a marked column (or a view column carrying
/// one) only as a plain output column, nowhere else in the definition. A view whose definition
/// this login doesn't see, or that doesn't read, can't be judged and is refused too.
fn plan_views_check(defs: &[(String, ViewDef)], rules: &TextRules) -> DbResult<()> {
    if rules.is_empty() {
        return Ok(());
    }
    for (_, v) in defs {
        let view = format!("{}.{}", v.raw.0, v.raw.1);
        // Which column a view gives where: the server's reading.
        let lexed = v.def.as_deref().and_then(|d| definition_readings(DbKind::Mysql, d)).and_then(|r| r.into_iter().next());
        let Some(t) = lexed else {
            return Err(deny(tra!(AGENT_MCP_PLAN_VIEW_UNSEEN, view = view), tras!(AGENT_MCP_PLAN_VIEW_HINT)));
        };
        if check_positions_for(&t, rules, false).is_err() {
            let mut named: Vec<String> = t.iter().filter_map(Token::name).filter(|n| rules.names.contains(n) || rules.tables.contains(n)).collect();
            named.sort();
            named.dedup();
            return Err(deny(
                tra!(AGENT_MCP_PLAN_VIEW_USES_MARKED, view = view, column = named.join(tras!(AGENT_MCP_LIST_SEP))),
                tras!(AGENT_MCP_PLAN_VIEW_HINT),
            ));
        }
    }
    Ok(())
}

/// MySQL 8.3 and later can repeat the statement in a JSON plan (the `query` member of format
/// version 2, the default in 9.x), rewritten with the values of the rows read while planning
/// (`select '1' AS id, '…' AS email`): with marks it is left out. A plan cell that starts like
/// JSON but doesn't read, or comes as bytes, is hidden.
fn plan_without_statement(r: &mut QueryResult) {
    fn drop_member(v: &mut Json, key: &str) -> bool {
        match v {
            Json::Object(m) => {
                let mut any = m.remove(key).is_some();
                for x in m.values_mut() {
                    any |= drop_member(x, key);
                }
                any
            }
            Json::Array(a) => a.iter_mut().fold(false, |any, x| drop_member(x, key) | any),
            _ => false,
        }
    }
    for row in r.rows.iter_mut() {
        for c in row.iter_mut() {
            let json_like = matches!(c, Cell::Text(s) if s.trim_start().starts_with(['{', '[']));
            if json_like {
                let Cell::Text(s) = &*c else { continue };
                match serde_json::from_str::<Json>(s.trim()) {
                    Ok(mut v) => {
                        if drop_member(&mut v, "query") {
                            *c = Cell::text(serde_json::to_string_pretty(&v).unwrap_or_default());
                        }
                    }
                    Err(_) => *c = Cell::text(HIDDEN),
                }
            } else if matches!(c, Cell::Blob { .. }) {
                *c = Cell::text(HIDDEN);
            }
        }
    }
}

/// What [`before_read`] found: the rules for the result, the marks with the columns only hidden
/// in results, notes for the agent, and (MariaDB) whether a recursive CTE may be in it.
struct Before {
    rules: Rules,
    sens: SensitiveSet,
    notes: Vec<String>,
    may_recurse: bool,
}

/// MariaDB has no VIEW_ROUTINE_USAGE: the views a read reaches are checked by their definitions
/// instead, every call on the list ([`mariadb_refused_call`]; a stored function is written with
/// its database there). A view whose definition this login doesn't see: left to the account
/// plan when logged in as the agent's account (it grants no view that calls a stored function,
/// and what else the account reaches is checked when it logs in), refused otherwise.
fn mariadb_views_check(defs: &[(String, ViewDef)], account: bool) -> DbResult<()> {
    for (name, v) in defs.iter().filter(|(_, v)| v.schema != "sys") {
        let Some(def) = v.def.as_deref() else {
            if account {
                continue;
            }
            return Err(deny(
                tra!(AGENT_MCP_MARIADB_VIEW_UNSEEN, view = name),
                tras!(AGENT_MCP_MARIADB_VIEW_UNSEEN_HINT),
            ));
        };
        let Some(readings) = mysql_definition_readings(def) else {
            return Err(deny(
                tra!(AGENT_MCP_VIEW_DEFINITION_UNREADABLE, view = name),
                tras!(AGENT_MCP_QUERY_TABLES_BEHIND_VIEW),
            ));
        };
        if let Some(f) = readings.iter().find_map(|t| mariadb_refused_call(t)) {
            return Err(deny(
                tra!(AGENT_MCP_MARIADB_VIEW_CALLS, view = name, name = f),
                tras!(AGENT_MCP_QUERY_TABLES_BEHIND_VIEW),
            ));
        }
    }
    Ok(())
}

/// MariaDB storage engines whose tables reach outside the database when read: Spider and
/// FederatedX (another server), CONNECT (files, ODBC, other servers).
const MARIADB_REMOTE_ENGINES: &str = "('SPIDER', 'CONNECT', 'FEDERATED')";

/// MariaDB: a table of [`MARIADB_REMOTE_ENGINES`] named in the statement or in a view it
/// reaches is refused. Only looked up where one of them is installed: a look at the engine of
/// tables by name goes through every table of the server.
async fn mariadb_engines_check(rel: &dyn RelationalConnection, tokens: &[Token], defs: &[(String, ViewDef)]) -> DbResult<()> {
    let installed = meta(
        rel,
        &format!(
            "SELECT ENGINE FROM information_schema.ENGINES WHERE UPPER(ENGINE) IN {MARIADB_REMOTE_ENGINES} \
             AND SUPPORT IN ('YES', 'DEFAULT')"
        ),
        vec![],
        10,
    )
    .await?;
    if installed.rows.is_empty() {
        return Ok(());
    }
    let mut names = idents(tokens);
    for (name, v) in defs {
        let Some(d) = v.def.as_deref() else { continue };
        // (The views check has refused one that doesn't read.)
        let all = mysql_definition_readings(d)
            .ok_or_else(|| deny(tra!(AGENT_MCP_VIEW_DEFINITION_UNREADABLE, view = name), tras!(AGENT_MCP_QUERY_TABLES_BEHIND_VIEW)))?;
        for t in &all {
            names.extend(idents(t));
        }
    }
    names.sort();
    names.dedup();
    // Every name, in pieces.
    for chunk in names.chunks(LOOKUP_CHUNK) {
        let list = vec!["?"; chunk.len()].join(", ");
        let r = meta(
            rel,
            &format!(
                "SELECT TABLE_SCHEMA, TABLE_NAME, ENGINE FROM information_schema.TABLES WHERE lower(TABLE_NAME) IN ({list}) \
                 AND UPPER(ENGINE) IN {MARIADB_REMOTE_ENGINES} LIMIT 1"
            ),
            chunk.iter().cloned().map(Param::Text).collect(),
            1,
        )
        .await?;
        if let Some(row) = r.rows.first() {
            let get = |i: usize| row.get(i).and_then(text).unwrap_or_default();
            return Err(deny(
                tra!(AGENT_MCP_MARIADB_REMOTE_ENGINE, table = format!("{}.{}", get(0), get(1)), engine = get(2)),
                tras!(AGENT_MCP_MARIADB_REMOTE_ENGINE_HINT),
            ));
        }
    }
    Ok(())
}

/// MariaDB stops a recursive CTE at `max_recursive_iterations` without an error: the result
/// is cut short, with warning 1931. Right after the read: that warning, or a warning list too
/// full to tell when a recursive CTE may be in the read, is an error (the result isn't all).
async fn mariadb_cut_short(rel: &dyn RelationalConnection, may_recurse: bool) -> DbResult<()> {
    let listed = meta(rel, "SHOW WARNINGS", vec![], 100_000).await?;
    let codes: Vec<String> = listed.rows.iter().map(|r| r.get(1).and_then(text).unwrap_or_default()).collect();
    let mut cut = codes.iter().any(|c| c.trim() == "1931");
    if !cut && may_recurse {
        let count = meta(rel, "SHOW COUNT(*) WARNINGS", vec![], 1).await?;
        let n = count.rows.first().and_then(|r| r.first()).and_then(text).and_then(|t| t.trim().parse::<usize>().ok());
        cut = n.is_none_or(|n| n > codes.len());
    }
    if cut {
        return Err(DbError::query(tras!(AGENT_MCP_MARIADB_RESULT_INCOMPLETE))
            .with_hint(tras!(AGENT_MCP_MARIADB_RESULT_INCOMPLETE_HINT))
            .with_code(super::INCOMPLETE));
    }
    Ok(())
}


/// A view definition not given with marks on ([`withheld_definitions`]).
pub(crate) enum Withheld {
    /// `SHOW CREATE VIEW` / `SHOW CREATE TABLE` of such a view: the view and the marked column
    /// (`None`: the definition doesn't read).
    Show(String, Option<String>),
    /// `information_schema.VIEWS` read for its `VIEW_DEFINITION` (or `*`): the views written
    /// so (empty: too many views to look at).
    ViewsColumn(Vec<String>),
}

/// Views looked at for [`Withheld::ViewsColumn`]; past it, as if one were written so.
pub(crate) const VIEWS_LOOKED_AT: usize = 10_000;

/// The hidden-in-results column for [`Withheld::ViewsColumn`].
pub(crate) fn view_definition_column() -> Sensitive {
    Sensitive { database: None, schema: None, table: "views".into(), name: "view_definition".into() }
}

/// The tokens of a view definition from the server, its own reading first: MySQL / MariaDB
/// [`mysql_definition_readings`]; PostgreSQL writes standard strings, `E'…'` where a backslash
/// needs escaping, which its one reading reads.
pub(crate) fn definition_readings(kind: DbKind, def: &str) -> Option<Vec<Vec<Token>>> {
    match kind {
        DbKind::Mysql => mysql_definition_readings(def),
        _ => lex(def, dialect(kind), Backslash::Literal).ok().map(|t| vec![t]),
    }
}

/// MySQL / MariaDB: the tokens of a view definition as the server writes it in
/// `information_schema.VIEWS` (strings in single quotes with backslash escapes, names in
/// backquotes, whatever modes the view was made or is read under), then under the other quote
/// readings that read: their names count too, one that doesn't read is left out. `None`: the
/// server's own reading doesn't read.
pub(crate) fn mysql_definition_readings(def: &str) -> Option<Vec<Vec<Token>>> {
    let mut out = vec![lex(def, Dialect::Mysql, Backslash::Escapes).ok()?];
    for bs in [Backslash::Literal, Backslash::SingleEscapes, Backslash::DoubleEscapes] {
        if let Ok(t) = lex(def, Dialect::Mysql, bs) {
            out.push(t);
        }
    }
    Some(out)
}

/// MySQL / MariaDB: whether `def` (a view of `schema`) names a marked column and writes a
/// value: a non-empty string, a hex or bit value, a number other than 0 and 1. Such a value
/// may be one of the column's (`WHERE secret = '…'`). `Some(None)`: the definition doesn't read.
fn definition_with_value(def: &str, schema: &str, sens: &SensitiveSet) -> Option<Option<String>> {
    let Some(readings) = mysql_definition_readings(def) else {
        return Some(None);
    };
    let mut named = None;
    let mut value = false;
    for t in &readings {
        let mut dbs = qualifiers(t);
        dbs.insert(schema.to_lowercase());
        let names = sens.names_in(Some(&dbs));
        named = named.or_else(|| t.iter().filter_map(Token::name).find(|n| names.contains(n)));
        value = value
            || t.iter().any(|x| {
                let text = def.get(x.start..x.end).unwrap_or_default();
                match x.tok {
                    // `''` is empty; `x'…'`, `b'…'` and `_utf8mb4'…'` are the quotes after a word.
                    super::guard::sql::Tok::Str => text.len() > 2,
                    super::guard::sql::Tok::Number => text != "0" && text != "1",
                    _ => false,
                }
            });
    }
    named.filter(|_| value).map(Some)
}

/// MySQL / MariaDB with marks: view definitions that name a marked column and write a value
/// ([`definition_with_value`]) aren't given. `SHOW CREATE VIEW` / `SHOW CREATE TABLE` of such
/// a view (of the database written, else the call's); a read of `information_schema.VIEWS`
/// that uses `VIEW_DEFINITION` (or `*`) when any view this login sees is written so, or there
/// are too many to look at. A read that doesn't use the column isn't looked into. What the
/// rules already refuse (a view that gives a marked column) stays refused.
async fn withheld_definitions(
    rel: &dyn RelationalConnection,
    db: Option<&str>,
    tokens: &[Token],
    defs: &[(String, ViewDef)],
    sens: &SensitiveSet,
) -> DbResult<Option<Withheld>> {
    if sens.is_empty() {
        return Ok(None);
    }
    let word = |i: usize, w: &str| tokens.get(i).is_some_and(|t| t.is_word(w));
    if word(0, "SHOW") && word(1, "CREATE") && (word(2, "VIEW") || word(2, "TABLE")) {
        let (schema, name) = match (tokens.get(3).and_then(Token::name), tokens.get(4), tokens.get(5).and_then(Token::name)) {
            (Some(s), Some(dot), Some(n)) if dot.is_punct(".") => (Some(s), n),
            (Some(n), _, _) => (db.map(str::to_lowercase), n),
            _ => return Ok(None),
        };
        for (_, v) in defs {
            if !v.raw.1.eq_ignore_ascii_case(&name) || schema.as_deref().is_some_and(|s| v.schema != s) {
                continue;
            }
            if let Some(col) = v.def.as_deref().and_then(|d| definition_with_value(d, &v.schema, sens)) {
                return Ok(Some(Withheld::Show(v.raw.1.clone(), col)));
            }
        }
        return Ok(None);
    }
    let star = tokens.iter().any(|t| t.is_punct("*"));
    let reach = |name: &str| names_reach(DbKind::Mysql, tokens, defs, name);
    if !reach("views") || !(star || reach("view_definition")) {
        return Ok(None);
    }
    let r = meta(rel, "SELECT TABLE_SCHEMA, TABLE_NAME, VIEW_DEFINITION FROM information_schema.VIEWS", vec![], VIEWS_LOOKED_AT).await?;
    if r.has_more || r.rows.len() > VIEWS_LOOKED_AT {
        return Ok(Some(Withheld::ViewsColumn(Vec::new())));
    }
    let mut found = Vec::new();
    for row in &r.rows {
        let g = |i: usize| row.get(i).and_then(text).unwrap_or_default();
        let def = g(2);
        // Not shown to this login: not in the result either.
        if !def.trim().is_empty() && definition_with_value(&def, &g(0), sens).is_some() {
            found.push(format!("{}.{}", g(0), g(1)));
        }
    }
    Ok((!found.is_empty()).then_some(Withheld::ViewsColumn(found)))
}

/// [`withheld_definitions`] for Ask (which looks up the views itself).
pub(crate) async fn withheld_definitions_qa(
    rel: &dyn RelationalConnection,
    db: Option<&str>,
    tokens: &[Token],
    sens: &SensitiveSet,
) -> DbResult<Option<Withheld>> {
    if sens.is_empty() {
        return Ok(None);
    }
    let defs = reached_views(DbKind::Mysql, rel, db, tokens).await?;
    withheld_definitions(rel, db, tokens, &defs, sens).await
}

/// The views of [`Withheld::ViewsColumn`] for a message: a few, then "…".
pub(crate) fn withheld_views_list(views: &[String]) -> String {
    let sep = crate::i18n::text(&crate::i18n::msg::AGENT_MCP_LIST_SEP);
    let mut s = views.iter().take(5).cloned().collect::<Vec<_>>().join(sep);
    if views.len() > 5 {
        s.push('…');
    }
    s
}

/// Tables (lower case) the statement names as `information_schema.<name>` and by no other
/// name or alias anywhere in it.
fn information_schema_only(tokens: &[Token]) -> HashSet<String> {
    let (mut qualified, mut elsewhere) = (HashSet::new(), HashSet::new());
    for (i, t) in tokens.iter().enumerate() {
        let Some(n) = t.name() else { continue };
        let after = i >= 2
            && tokens[i - 1].is_punct(".")
            && tokens[i - 2].name().as_deref() == Some("information_schema");
        if after {
            qualified.insert(n);
        } else {
            elsewhere.insert(n);
        }
    }
    qualified.retain(|n| !elsewhere.contains(n));
    qualified
}

/// Whether the statement or a view it reaches names `name`.
fn names_reach(kind: DbKind, tokens: &[Token], defs: &[(String, ViewDef)], name: &str) -> bool {
    let named = |t: &[Token]| t.iter().filter_map(Token::name).any(|n| n == name);
    // A definition not seen, or one that doesn't read, may name it.
    named(tokens)
        || defs.iter().any(|(_, v)| {
            v.def.as_deref().and_then(|d| definition_readings(kind, d)).is_none_or(|all| all.iter().any(|t| named(t)))
        })
}

/// PostgreSQL: refuses reading settings that may hold a password ([`pg_settings_read`]'s
/// names): a custom one (a dot in the name, not an extension's on the list), a text one not
/// on [`PG_TEXT_SETTINGS`], one whose type this account can't see. Boolean, number and enum
/// settings are fine.
///
/// [`pg_settings_read`]: super::guard::sql::pg_settings_read
pub(super) async fn pg_settings_check(rel: &dyn RelationalConnection, names: &[String]) -> DbResult<()> {
    for name in names {
        if super::guard::sql::pg_custom_setting(name) {
            return Err(deny(tra!(AGENT_MCP_PG_CUSTOM_SETTING, name), tras!(AGENT_MCP_PG_SECRET_SETTING_HINT)));
        }
        if pg_secret_setting(rel, name).await? {
            return Err(deny(tra!(AGENT_MCP_PG_SECRET_SETTING, name), tras!(AGENT_MCP_PG_SECRET_SETTING_HINT)));
        }
    }
    Ok(())
}

/// PostgreSQL: whether AI tools may not see setting `name` (lower case): a custom one, a text one
/// off [`PG_TEXT_SETTINGS`], one whose type this account can't see.
///
/// [`PG_TEXT_SETTINGS`]: super::guard::sql::PG_TEXT_SETTINGS
async fn pg_secret_setting(rel: &dyn RelationalConnection, name: &str) -> DbResult<bool> {
    use super::guard::sql::{pg_custom_setting, PG_TEXT_SETTINGS};
    if pg_custom_setting(name) {
        return Ok(true);
    }
    if name.contains('.') || PG_TEXT_SETTINGS.contains(&name) {
        return Ok(false);
    }
    let r = meta(rel, "SELECT vartype FROM pg_catalog.pg_settings WHERE lower(name) = $1", vec![Param::Text(name.to_owned())], 1).await?;
    let ty = r.rows.first().and_then(|row| row.first()).and_then(text).unwrap_or_default();
    Ok(!matches!(ty.as_str(), "bool" | "integer" | "real" | "enum"))
}

/// PostgreSQL: `pg_get_functiondef()` writes out a function's `SET` clauses, where a custom
/// setting with a key can sit (`CREATE FUNCTION … SET app.key = '…'`). Fine for a function whose
/// settings AI tools may read ([`pg_settings_check`]'s rules) or that has none; refused for one
/// with another. A call that doesn't name one function by a constant ([`pg_functiondef_args`])
/// is refused while any function in the database has such a setting. `exprs`: the plan's.
///
/// [`pg_functiondef_args`]: super::guard::sql::pg_functiondef_args
pub(super) async fn pg_functiondef_check(rel: &dyn RelationalConnection, exprs: &[String]) -> DbResult<()> {
    let mut calls = Vec::new();
    for e in exprs {
        match lex(e, Dialect::Postgres, Backslash::Literal) {
            Ok(t) => calls.extend(super::guard::sql::pg_functiondef_args(e, &t)),
            // Which function it names can't be told: looked at as one that names none.
            Err(_) => calls.push(None),
        }
    }
    // One look over every function's settings covers a call that names none.
    let scopes: Vec<Option<String>> = if calls.iter().any(Option::is_none) { vec![None] } else { calls };
    for oid in scopes.iter().collect::<HashSet<_>>() {
        let (filter, params) = match oid {
            Some(o) => ("p.oid::text = $1", vec![Param::Text(o.clone())]),
            None => ("true", Vec::new()),
        };
        let r = meta_all(
            rel,
            &format!(
                "SELECT DISTINCT p.oid::regprocedure::text, lower(split_part(c.v, '=', 1)) \
                 FROM pg_catalog.pg_proc p, unnest(p.proconfig) c(v) WHERE {filter}"
            ),
            params,
            100_000,
        )
        .await?;
        for row in &r.rows {
            let (Some(name), Some(setting)) = (row.first().and_then(text), row.get(1).and_then(text)) else {
                continue;
            };
            if pg_secret_setting(rel, &setting).await? {
                let why = if oid.is_some() {
                    tra!(AGENT_MCP_PG_FUNCTIONDEF_SECRET, name, setting)
                } else {
                    tra!(AGENT_MCP_PG_FUNCTIONDEF_UNNAMED, name, setting)
                };
                return Err(deny(why, tras!(AGENT_MCP_PG_FUNCTIONDEF_HINT)));
            }
        }
    }
    Ok(())
}

/// PostgreSQL: whether `pg_settings` shows this account a value AI tools may not see: a custom
/// setting, or a text one off [`PG_TEXT_SETTINGS`], that isn't empty. Superusers and members of
/// `pg_read_all_settings` see `primary_conninfo` and the like; any account sees custom settings
/// set for its database or role. `(disabled)` is what the server shows for `archive_command`
/// while archiving is off, not the command.
///
/// [`PG_TEXT_SETTINGS`]: super::guard::sql::PG_TEXT_SETTINGS
pub(super) async fn pg_settings_risky(rel: &dyn RelationalConnection) -> DbResult<bool> {
    use super::guard::sql::{PG_EXTENSION_SETTINGS, PG_TEXT_SETTINGS};
    let r = meta(
        rel,
        "SELECT EXISTS (SELECT 1 FROM pg_catalog.pg_settings s \
           WHERE (coalesce(nullif(s.setting, '(disabled)'), '') <> '' OR coalesce(s.reset_val, '') <> '' OR coalesce(s.boot_val, '') <> '') \
             AND CASE WHEN s.name LIKE '%.%' THEN lower(s.name) NOT IN (SELECT json_array_elements_text($1::json)) \
                      ELSE s.vartype NOT IN ('bool', 'integer', 'real', 'enum') \
                           AND lower(s.name) NOT IN (SELECT json_array_elements_text($2::json)) END)::text",
        vec![
            Param::Text(serde_json::to_string(PG_EXTENSION_SETTINGS).unwrap_or_default()),
            Param::Text(serde_json::to_string(PG_TEXT_SETTINGS).unwrap_or_default()),
        ],
        1,
    )
    .await?;
    // Can't tell: treat as risky.
    Ok(r.rows.first().and_then(|row| row.first()).and_then(text).is_none_or(|v| v != "false"))
}

/// MySQL / MariaDB: the views a statement reaches may not read what the statement itself
/// couldn't: the `mysql` schema, or a `performance_schema` table / `sys` view or function off
/// the lists. Under every quote reading. The server's own `sys` views are not looked into
/// (only those on the list can be named); a view whose definition the account can't see is
/// judged by the sensitive-column rules alone.
fn mysql_views_check(defs: &[(String, ViewDef)]) -> DbResult<()> {
    for (name, v) in defs.iter().filter(|(_, v)| v.schema != "sys") {
        let Some(def) = v.def.as_deref() else { continue };
        let Some(readings) = mysql_definition_readings(def) else {
            return Err(deny(
                tra!(AGENT_MCP_VIEW_DEFINITION_UNREADABLE, view = name),
                tras!(AGENT_MCP_QUERY_TABLES_BEHIND_VIEW),
            ));
        };
        for t in &readings {
            if t.windows(2).any(|w| w[0].name().as_deref() == Some("mysql") && w[1].is_punct(".")) {
                return Err(deny(
                    tra!(AGENT_MCP_VIEW_READS_MYSQL_SYSTEM_DATABASE, view = name),
                    tras!(AGENT_MCP_SYSTEM_TABLES_ABOUT_ACCOUNTS_PASSWORDS),
                ));
            }
            if let Some((schema, obj, _)) = mysql_system_refs(t).into_iter().find(|(s, o, called)| match (s.as_str(), called) {
                ("sys", true) => !super::guard::sql::MYSQL_SYS_FUNCTIONS.contains(&o.as_str()),
                (_, true) => true,
                (s, false) => mysql_system_readable(s, o).is_none(),
            }) {
                return Err(deny(
                    tra!(AGENT_MCP_VIEW_READS_SYSTEM_OBJECT, view = name, schema = schema, name = obj),
                    tras!(AGENT_MCP_SYSTEM_OBJECTS_ON_LIST),
                ));
            }
        }
    }
    Ok(())
}

/// Column types that can't hold statement text: numbers, times, enums and sets.
const MYSQL_NOT_TEXT: &[&str] = &[
    "tinyint", "smallint", "mediumint", "int", "integer", "bigint", "decimal", "numeric", "float", "double",
    "real", "bit", "bool", "boolean", "date", "datetime", "timestamp", "time", "year", "enum", "set",
];

/// MySQL / MariaDB: the text columns of the `performance_schema` / `sys` relations a statement
/// reads (named in it, or in a view of the database it reaches) that aren't on their lists,
/// as hidden-in-results columns. Looked up, so a column a later server version adds is hidden
/// until it is listed.
async fn mysql_system_columns(
    rel: &dyn RelationalConnection,
    tokens: &[Token],
    defs: &[(String, ViewDef)],
) -> DbResult<Vec<Sensitive>> {
    let mut refs: Vec<(String, String)> = Vec::new();
    let mut add = |t: &[Token]| {
        refs.extend(mysql_system_refs(t).into_iter().filter(|(_, _, called)| !called).map(|(s, o, _)| (s, o)));
    };
    add(tokens);
    for (name, v) in defs.iter().filter(|(_, v)| v.schema != "sys") {
        // A definition this login sees but can't read could read anything.
        let Some(d) = v.def.as_deref() else { continue };
        let all = mysql_definition_readings(d)
            .ok_or_else(|| deny(tra!(AGENT_MCP_VIEW_DEFINITION_UNREADABLE, view = name), tras!(AGENT_MCP_QUERY_TABLES_BEHIND_VIEW)))?;
        for t in &all {
            add(t);
        }
    }
    refs.retain(|(s, o)| mysql_system_readable(s, o).is_some());
    refs.sort();
    refs.dedup();
    if refs.is_empty() {
        return Ok(Vec::new());
    }
    let ph = vec!["(?, ?)"; refs.len()].join(", ");
    let params: Vec<Param> = refs.iter().flat_map(|(s, o)| [Param::Text(s.clone()), Param::Text(o.clone())]).collect();
    let r = meta_all(
        rel,
        &format!(
            "SELECT lower(TABLE_SCHEMA), lower(TABLE_NAME), lower(COLUMN_NAME), lower(DATA_TYPE) \
             FROM information_schema.COLUMNS WHERE (lower(TABLE_SCHEMA), lower(TABLE_NAME)) IN ({ph})"
        ),
        params,
        100_000,
    )
    .await?;
    let mut out = Vec::new();
    for row in &r.rows {
        let g = |i: usize| row.get(i).and_then(text).unwrap_or_default();
        let (schema, table, column, ty) = (g(0), g(1), g(2), g(3));
        let listed = mysql_system_readable(&schema, &table).is_some_and(|cols| cols.contains(&column.as_str()));
        if !listed && !MYSQL_NOT_TEXT.contains(&ty.as_str()) {
            out.push(Sensitive { database: None, schema: None, table, name: column });
        }
    }
    Ok(out)
}

/// Column types (as the server reports them when a statement is prepared) that can't hold
/// text: numbers, times, years, bits and NULL.
fn prepared_not_text(ty: &str) -> bool {
    matches!(
        ty,
        "DECIMAL" | "NEWDECIMAL" | "TINY" | "SHORT" | "LONG" | "LONGLONG" | "INT24" | "FLOAT" | "DOUBLE" | "NULL"
            | "TIMESTAMP" | "TIMESTAMP2" | "DATE" | "NEWDATE" | "TIME" | "TIME2" | "DATETIME" | "DATETIME2" | "YEAR" | "BIT"
    )
}

/// The server's own schemas: their text (statements of other sessions, password hashes) doesn't
/// go out through a view whose definition can't be seen.
const MYSQL_SYSTEM_SCHEMAS: &[&str] = &["information_schema", "performance_schema", "mysql", "sys"];

/// Shorter plain text than this (characters) of a view column whose definition can't be seen
/// passes on MySQL 8.0 and later; the system columns with statement text or password hashes
/// are all longer, or TEXT / BLOB.
const UNSEEN_SHORT_TEXT: u64 = 1024;

/// Column names hidden through a view whose definition can't be seen even when short: columns of
/// the server's own tables with statement text, values of rows or passwords in short text
/// (`INNODB_TRX.trx_query` is 1 024 bytes, `mysql.servers.Password` CHAR(64), error messages
/// quote the statement), and the long ones a view could cut short (`CAST(INFO AS CHAR(500))`).
const UNSEEN_HIDDEN_NAMES: &[&str] = &[
    "info", "info_binary", "processlist_info", "sql_text", "digest_text", "query_sample_text", "current_statement",
    "last_statement", "statement_text", "trx_query", "waiting_query", "blocking_query", "message_text",
    "trx_last_foreign_key_error", "lock_data", "word", "password", "authentication_string", "user_password",
];

/// Whether a column of a view whose definition this login doesn't see is hidden, from what the
/// server says of it when `SELECT *` of the view is prepared. `origins`: the server says where a
/// column comes from (MySQL 5.x, MariaDB: the base column's database, nothing for an
/// expression), so text from the server's own schemas and computed text are hidden, the rest
/// passes. MySQL 8.0 and later give the view's own database for every column: there numbers and
/// times pass, short plain text of a column passes, and long text, TEXT / BLOB, JSON, binary
/// strings and computed text don't.
fn unseen_hidden(c: &crate::drivers::PreparedColumn, origins: bool) -> bool {
    if prepared_not_text(&c.type_name) {
        return false;
    }
    if origins {
        return c.schema.is_empty() || MYSQL_SYSTEM_SCHEMAS.contains(&c.schema.to_lowercase().as_str());
    }
    let short_text = matches!(c.type_name.as_str(), "VARCHAR" | "VAR_STRING" | "STRING") && !c.binary && c.chars < UNSEEN_SHORT_TEXT;
    let named = [&c.name, &c.org_name].iter().any(|n| UNSEEN_HIDDEN_NAMES.contains(&n.to_lowercase().as_str()));
    !(short_text && !c.schema.is_empty() && !named)
}

/// Whether the server says which database a view's column comes from when a statement is
/// prepared (MySQL 5.x, MariaDB); MySQL 8.0 and later (and what isn't recognised) don't.
async fn mysql_reports_origins(rel: &dyn RelationalConnection) -> DbResult<bool> {
    let v = meta(rel, "SELECT VERSION()", vec![], 1)
        .await?
        .rows
        .first()
        .and_then(|r| r.first())
        .and_then(text)
        .unwrap_or_default()
        .to_lowercase();
    Ok(v.contains("mariadb") || v.starts_with("5."))
}

/// Why [`unseen_views`] hid columns of a view.
pub(crate) enum UnseenWhy {
    /// The connection has marks: the view may read a marked column.
    Marked,
    /// By the columns' types ([`unseen_hidden`]).
    Typed,
    /// The server couldn't describe the view's columns (the message).
    Failed(String),
}

/// One view whose definition this login doesn't see, with columns hidden: `` `db`.`view` ``,
/// the hidden columns (none listed: every one) and why.
pub(crate) struct Unseen {
    pub view: String,
    pub hidden: Vec<String>,
    pub why: UnseenWhy,
}

/// MySQL / MariaDB: judges the views in `defs` whose definition this login doesn't see (it has
/// no SHOW VIEW on them) by their columns, as the server describes them when `SELECT *` of the
/// view is prepared (never run). With marks on the connection every column is hidden (the view
/// may read a marked one); without, by [`unseen_hidden`]. A view the server won't prepare, or
/// whose columns don't line up with its listed ones: every column. `sys` views are left out:
/// only those on the lists can be named, and their text columns are hidden by
/// [`mysql_system_columns`].
async fn unseen_views(rel: &dyn RelationalConnection, defs: &mut [(String, ViewDef)], marked: bool) -> DbResult<Vec<Unseen>> {
    let q = |n: &str| format!("`{}`", n.replace('`', "``"));
    let mut origins: Option<bool> = None;
    let mut out = Vec::new();
    for (_, v) in defs.iter_mut().filter(|(_, v)| v.def.is_none() && v.schema != "sys") {
        let (flags, why) = if marked {
            (vec![true; v.columns.len()], UnseenWhy::Marked)
        } else {
            let o = match origins {
                Some(o) => o,
                None => *origins.insert(mysql_reports_origins(rel).await?),
            };
            match rel.prepared_columns(&format!("SELECT * FROM {}.{}", q(&v.raw.0), q(&v.raw.1))).await {
                Ok(cols) if !cols.is_empty() && (v.columns.is_empty() || cols.len() == v.columns.len()) => {
                    if v.columns.is_empty() {
                        v.columns = cols.iter().map(|c| c.name.clone()).collect();
                    }
                    (cols.iter().map(|c| unseen_hidden(c, o)).collect(), UnseenWhy::Typed)
                }
                Ok(cols) => (
                    vec![true; v.columns.len()],
                    UnseenWhy::Failed(format!("{} / {}", cols.len(), v.columns.len())),
                ),
                Err(e) => (vec![true; v.columns.len()], UnseenWhy::Failed(e.message)),
            }
        };
        let hidden: Vec<String> = v.columns.iter().zip(&flags).filter(|(_, h)| **h).map(|(c, _)| c.clone()).collect();
        if !hidden.is_empty() || flags.is_empty() {
            out.push(Unseen {
                view: format!("{}.{}", q(&v.raw.0), q(&v.raw.1)),
                hidden,
                why,
            });
        }
        v.unseen = Some(flags);
    }
    Ok(out)
}

/// For each of `found`, the statement that gives this login SHOW VIEW on the view (so its
/// definition can be read).
pub(crate) async fn show_view_grants(rel: &dyn RelationalConnection, found: &[Unseen]) -> DbResult<Vec<String>> {
    if found.is_empty() {
        return Ok(Vec::new());
    }
    let me = meta(rel, "SELECT CURRENT_USER()", vec![], 1).await?.rows.first().and_then(|r| r.first()).and_then(text).unwrap_or_default();
    let (user, host) = me.rsplit_once('@').unwrap_or((me.as_str(), "%"));
    let lit = |s: &str| format!("'{}'", s.replace('\\', "\\\\").replace('\'', "''"));
    Ok(found.iter().map(|u| format!("GRANT SHOW VIEW ON {} TO {}@{}", u.view, lit(user), lit(host))).collect())
}

/// What the agent is told of [`unseen_views`]: per view, which columns weren't given and how
/// the owner can have the view judged by its definition (`account`: logged in as the agent's
/// account, which gets SHOW VIEW when it is synced).
async fn unseen_notes(rel: &dyn RelationalConnection, found: &[Unseen], account: bool) -> DbResult<Vec<String>> {
    let grants = if account { vec![String::new(); found.len()] } else { show_view_grants(rel, found).await? };
    Ok(found
        .iter()
        .zip(grants)
        .map(|(u, grant)| {
            let fix = if account {
                tras!(AGENT_MCP_VIEW_UNSEEN_FIX_SYNC).to_owned()
            } else {
                tra!(AGENT_MCP_VIEW_UNSEEN_FIX_GRANT, grant)
            };
            let view = &u.view;
            match &u.why {
                UnseenWhy::Marked => tra!(AGENT_MCP_VIEW_UNSEEN_MARKED, view, fix),
                UnseenWhy::Typed => tra!(AGENT_MCP_VIEW_UNSEEN_COLUMNS_HIDDEN, view, columns = u.hidden.join(tras!(AGENT_MCP_LIST_SEP)), fix),
                UnseenWhy::Failed(error) => tra!(AGENT_MCP_VIEW_UNSEEN_FAILED, view, error, fix),
            }
        })
        .collect())
}

/// Sensitive-column rules of one statement: the text rules, each view's hidden columns and
/// each view's columns.
pub(crate) type Rules = (
    TextRules,
    HashMap<String, Vec<bool>>,
    HashMap<String, Vec<String>>,
);

/// Runs one checked statement read-only and works out which columns to hide.
async fn read_statement(
    ctx: &Ctx<'_>,
    slot: &Slot,
    db: Option<&str>,
    sql: &str,
    tokens: &[Token],
    max_rows: usize,
) -> DbResult<ReadOut> {
    let rel = rel(slot)?;
    let kind = ctx.cfg.kind;
    let _g = slot.gate.lock().await;
    let _busy = slot.running();
    let in_tx = matches!(kind, DbKind::Postgres | DbKind::Mysql);
    // Behind a transaction pool: the session-level advisory locks this backend holds before
    // the read (another client's, left behind), so only the ones the read takes are let go
    // afterwards.
    let mut locks_before: Option<Vec<String>> = None;
    // Random suffix: a read's own SAVEPOINT can't be the same name.
    let savepoint = format!("{READ_SAVEPOINT}_{}", uuid::Uuid::new_v4().simple());
    if kind == DbKind::Postgres {
        rel.execute("BEGIN READ ONLY", 0).await?;
        for s in super::conns::pg_read_locals(ctx.timeout) {
            if let Err(e) = rel.execute(&s, 0).await {
                let _ = rel.execute("ROLLBACK", 0).await;
                return Err(e);
            }
        }
        if slot.pooled {
            let before = async {
                let held = advisory_locks(rel.as_ref()).await?;
                rel.execute(&format!("SAVEPOINT {savepoint}"), 0).await?;
                Ok::<_, DbError>(held)
            }
            .await;
            match before {
                Ok(held) => locks_before = Some(held),
                Err(e) => {
                    let _ = rel.execute("ROLLBACK", 0).await;
                    return Err(e);
                }
            }
        }
    } else if kind == DbKind::Mysql {
        rel.execute(&crate::health::mysql_statement_limit(slot.mariadb, ctx.timeout), 0)
            .await?;
        rel.execute("START TRANSACTION READ ONLY", 0).await?;
    }
    let work = async {
        let Before { rules, sens, notes, may_recurse } = before_read(ctx, rel.as_ref(), slot.mariadb, db, sql, tokens).await?;
        let started = Instant::now();
        let mut r = run_bounded(ctx, rel, sql, max_rows).await?;
        let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
        if kind == DbKind::Mysql && !ctx.sens.is_empty() && plans_statement(tokens) {
            plan_without_statement(&mut r);
        }
        if slot.mariadb {
            mariadb_cut_short(rel.as_ref(), may_recurse).await?;
        }
        let hidden = hidden_for(kind, &sens, rel.as_ref(), db, &r, tokens, rules).await?;
        Ok::<_, DbError>(ReadOut {
            result: r,
            hidden,
            elapsed_ms,
            notes,
        })
    };
    let out = work.await;
    let mut unlock_failed = None;
    if let Some(before) = &locks_before {
        // In the same transaction, so on the same backend: back to the savepoint (an error
        // leaves the transaction aborted; session locks survive it), then release the
        // session-level advisory locks the read took. Not pg_advisory_unlock_all(): that
        // would also free locks another client left on this backend.
        unlock_failed = async {
            if out.is_err() {
                rel.execute(&format!("ROLLBACK TO SAVEPOINT {savepoint}"), 0).await?;
            }
            release_new_advisory_locks(rel.as_ref(), before).await
        }
        .await
        .err();
    }
    if in_tx {
        // Always back out (an error leaves the transaction aborted), then undo what a
        // read-only transaction keeps: session advisory locks, settings.
        let mut failed = rel.execute("ROLLBACK", 0).await.err().or(unlock_failed);
        if failed.is_none() {
            if let Some(reset) = slot.reset.as_deref() {
                failed = rel.execute(reset, 0).await.err();
            }
        }
        if let Some(e) = failed {
            ctx.conns.forget(Some(&ctx.cfg.id)).await;
            if out.is_ok() {
                return Err(e);
            }
        }
    }
    out.map_err(|e| {
        // Stopped because the owner paused agents (or turned them off, or lowered the level):
        // the server's words are the same as for the time limit, so ask first.
        if let Err(stop) = ctx.still_open() {
            stop
        } else if is_timeout(&e) {
            DbError::query(tra!(
                AGENT_MCP_QUERY_RAN_OVER_TIMEOUT_S,
                timeout = ctx.timeout.as_secs()
            ))
            .with_hint(tras!(AGENT_MCP_ADD_CONDITIONS_LIMIT_LOOK_PLAN))
            .with_code(super::TIMEOUT)
        } else {
            e
        }
    })
}

/// The savepoint a pooled read runs under (see [`read_statement`]), before its random suffix.
pub(super) const READ_SAVEPOINT: &str = "dbclient_agent_read";

/// The advisory locks this backend holds (granted), one `classid:objid:objsubid:mode` each.
pub(super) async fn advisory_locks(rel: &dyn RelationalConnection) -> DbResult<Vec<String>> {
    let r = rel
        .execute(
            "SELECT coalesce(string_agg(classid::text || ':' || objid::text || ':' || objsubid::text \
             || ':' || mode, ',' ORDER BY classid, objid, objsubid, mode), '') FROM pg_catalog.pg_locks \
             WHERE locktype = 'advisory' AND granted AND pid = pg_catalog.pg_backend_pid()",
            1,
        )
        .await?;
    let s = r
        .first()
        .and_then(|q| q.rows.first())
        .and_then(|row| row.first())
        .and_then(text)
        .unwrap_or_default();
    Ok(s.split(',').filter(|x| !x.is_empty()).map(str::to_owned).collect())
}

/// Releases the advisory locks held now that weren't in `before`. A transaction-level one
/// can't be released this way (the call just says false) and goes with the ROLLBACK anyway.
/// A lock taken several times is released as many times, on the server in one round trip
/// (one call per release took minutes through a far pooler):
/// `pg_advisory_unlock` says true while the lock is still held, so the loop ends when it's
/// gone. A DO block runs in the read-only transaction.
///
/// Known gap: locks are told apart by key and mode, not by who took them. If another client
/// left a lock on this backend and the read takes the same key again, the backend holds it
/// twice, the key is in `before`, and the read's extra hold isn't released.
pub(super) async fn release_new_advisory_locks(rel: &dyn RelationalConnection, before: &[String]) -> DbResult<()> {
    let now = advisory_locks(rel).await?;
    let loops: String = now
        .iter()
        .filter(|lock| !before.contains(lock))
        .filter_map(|lock| advisory_unlock_call(lock))
        .map(|call| format!("WHILE {call} LOOP END LOOP; "))
        .collect();
    if loops.is_empty() {
        return Ok(());
    }
    rel.execute(&format!("DO $dbclient_unlock$ BEGIN {loops}END $dbclient_unlock$"), 0)
        .await?;
    Ok(())
}

/// `pg_advisory_unlock[_shared](key)` for one `classid:objid:objsubid:mode` of pg_locks: one
/// bigint key (objsubid 1: high and low halves) or two int keys (objsubid 2).
fn advisory_unlock_call(lock: &str) -> Option<String> {
    let mut p = lock.split(':');
    let classid: u32 = p.next()?.parse().ok()?;
    let objid: u32 = p.next()?.parse().ok()?;
    let objsubid = p.next()?;
    let f = match p.next()? {
        "ShareLock" => "pg_catalog.pg_advisory_unlock_shared",
        "ExclusiveLock" => "pg_catalog.pg_advisory_unlock",
        _ => return None,
    };
    match objsubid {
        "1" => Some(format!("{f}({}::bigint)", ((classid as u64) << 32 | objid as u64) as i64)),
        "2" => Some(format!("{f}({}, {})", classid as i32, objid as i32)),
        _ => None,
    }
}

/// Runs the statement; past the timeout (plus a margin: the database should stop it first)
/// the statement is cancelled while its future is still alive — so the driver still knows
/// it is running — and given a moment to end before it is dropped.
async fn run_bounded(
    ctx: &Ctx<'_>,
    rel: &Arc<dyn RelationalConnection>,
    sql: &str,
    max_rows: usize,
) -> DbResult<QueryResult> {
    let kind = ctx.cfg.kind;
    let backstop = ctx.timeout + Duration::from_secs(if kind == DbKind::Sqlite { 1 } else { 5 });
    let run = async {
        let r = match kind {
            DbKind::Sqlite => rel.execute(sql, max_rows + 1).await,
            DbKind::Mysql => match rel.execute_params(sql, vec![], max_rows + 1).await {
                // Statements the binary protocol does not take (some SHOW forms).
                Err(e) if crate::drivers::mysql::error_number(&e) == Some(1295) => rel.execute(sql, max_rows + 1).await,
                r => r,
            },
            _ => rel.execute_params(sql, vec![], max_rows + 1).await,
        };
        r.map(|v| v.into_iter().last().unwrap_or_default())
    };
    tokio::pin!(run);
    tokio::select! {
        r = &mut run => r,
        _ = tokio::time::sleep(backstop) => {
            let _ = rel.cancel().await;
            if tokio::time::timeout(Duration::from_secs(3), &mut run).await.is_err() {
                // Still not stopped: this connection is not usable any more.
                ctx.conns.forget(Some(&ctx.cfg.id)).await;
            }
            Err(DbError::query(tra!(AGENT_MCP_QUERY_RAN_OVER_TIMEOUT_S_WAS, timeout = ctx.timeout.as_secs())).with_code(super::TIMEOUT))
        }
    }
}

/// Error text safe to return when the connection has sensitive data: the error code and the
/// first line, quoted values removed; details dropped. The agent's own refusals and
/// timeouts keep their hints.
fn safe_error(ctx: &Ctx<'_>, e: DbError) -> DbError {
    if ctx.sens.is_empty()
        || matches!(
            e.code.as_deref(),
            Some(super::DENIED) | Some(super::TIMEOUT) | Some(super::INCOMPLETE)
        )
    {
        return e;
    }
    let hint = e.code.as_deref().and_then(denied_hint);
    let e = scrub_error(e);
    match hint {
        Some(h) if ctx.access.account.is_some() => e.with_hint(h),
        _ => e,
    }
}

/// The hint for the agent account refused by the database (error `code`). It isn't granted the
/// sensitive columns, so `SELECT *` and any use of them is refused by the database itself:
/// PostgreSQL `42501`; MySQL `1142 (42000)` (table) / `1143 (42000)` (column). MySQL and MariaDB
/// say 1142 for a table that isn't there too, to an account without privileges on it, so the name
/// may be wrong; whether it exists isn't said (describe_table tells, and nothing more is read).
fn denied_hint(code: &str) -> Option<String> {
    if code.starts_with("1142") {
        return Some(tras!(AGENT_MCP_AGENT_ACCOUNT_TABLE_DENIED).to_owned());
    }
    (code == "42501" || code.starts_with("1143")).then(|| tras!(AGENT_MCP_AGENT_ACCOUNT_HAS_NO_PRIVILEGES).to_owned())
}

/// [`safe_error`] for a read of `sent`: when the error says a name in it doesn't exist, the
/// name may stay ([`scrub_read_error`]). On MySQL / MariaDB, preparing the statement again
/// (which runs nothing) tells whether the server said so before reading any data.
async fn read_error(ctx: &Ctx<'_>, slot: &super::conns::Slot, db: Option<&str>, sent: &str, e: DbError) -> DbError {
    let kind = ctx.cfg.kind;
    if ctx.sens.is_empty() || !super::sensitive::missing_name_error(kind, &e) {
        return safe_error(ctx, e);
    }
    let mut resolved = false;
    if kind == DbKind::Mysql {
        if let Ok(rel) = rel(slot) {
            let _g = slot.gate.lock().await;
            resolved = matches!(rel.prepared_columns(sent).await, Err(p) if p.code == e.code && p.message == e.message);
        }
    }
    // PostgreSQL plans the statement first (pg_read_check), and a name it doesn't find stops it
    // there: the error's position is in the planned text.
    let planned = match kind {
        DbKind::Postgres => lex(sent, Dialect::Postgres, Backslash::Literal)
            .ok()
            .and_then(|t| explain_target(sent, &t).map(|target| format!("{PG_PLAN}{target}"))),
        _ => None,
    };
    let current = db.map(str::to_owned).or_else(|| ctx.cfg.database.clone());
    super::sensitive::scrub_read_error(e, kind, planned.as_deref().unwrap_or(sent), resolved, current.as_deref())
}

pub async fn run_query(ctx: &Ctx<'_>, args: &Json, cap: Option<usize>) -> DbResult<Reply> {
    let src = req_str(args, "query")?;
    let kind = ctx.cfg.kind;
    let checked = check_read(dialect(kind), &src).map_err(denied)?;
    check_agent_read(dialect(kind), &src).map_err(denied)?;
    let db = database(ctx, args);
    check_database(ctx, db.as_deref())?;
    let slot = ctx.slot(db.as_deref(), false).await?;
    if slot.mariadb {
        check_mariadb_read(&src).map_err(denied)?;
    }
    let max = cap.unwrap_or(ctx.limits.max_rows).min(ctx.limits.max_rows);
    let out = match read_statement(ctx, &slot, db.as_deref(), &checked.sql, &checked.tokens, max).await {
        Ok(out) => out,
        Err(e) => return Err(read_error(ctx, &slot, db.as_deref(), &checked.sql, e).await),
    };
    Ok(result_reply(ctx, db.as_deref(), out, max))
}

/// MySQL's `mysql` schema holds password hashes (`user`) and replication passwords: an agent
/// cannot work in it. Nor in `performance_schema` / `sys`, where a name without its schema
/// could be any of their tables: only `performance_schema.x` / `sys.x` written out is checked
/// against the lists.
fn check_database(ctx: &Ctx<'_>, db: Option<&str>) -> DbResult<()> {
    if ctx.cfg.kind != DbKind::Mysql {
        return Ok(());
    }
    if db.is_some_and(|d| d.eq_ignore_ascii_case("mysql")) {
        return Err(deny(
            tras!(AGENT_MCP_QUERIES_MYSQL_SYSTEM_DATABASE_ARENT),
            tras!(AGENT_MCP_USE_ANOTHER_DATABASE),
        ));
    }
    if let Some(d) = db.filter(|d| d.eq_ignore_ascii_case("performance_schema") || d.eq_ignore_ascii_case("sys")) {
        return Err(deny(
            tra!(AGENT_MCP_SYSTEM_SCHEMA_AS_DATABASE, db = d.to_ascii_lowercase()),
            tras!(AGENT_MCP_SYSTEM_OBJECTS_ON_LIST),
        ));
    }
    Ok(())
}

fn result_reply(ctx: &Ctx<'_>, db: Option<&str>, out: ReadOut, max: usize) -> Reply {
    let ReadOut {
        mut result,
        hidden,
        elapsed_ms,
        notes,
    } = out;
    // SQLite reads sensitive columns as NULL (the authorizer): shown as hidden all the same.
    let sqlite = ctx.cfg.kind == DbKind::Sqlite;
    for row in result.rows.iter_mut() {
        for (i, c) in row.iter_mut().enumerate() {
            if hidden.get(i).copied().unwrap_or(false) && (sqlite || *c != Cell::Null) {
                *c = Cell::text(HIDDEN);
            }
        }
    }
    let more = result.has_more || result.rows.len() > max;
    let limits = super::output::Limits {
        max_rows: max,
        max_bytes: ctx.limits.max_bytes,
    };
    let (rows, truncated) = rows_json(&result.rows, &limits, more);
    let columns: Vec<Json> = result
        .columns
        .iter()
        .enumerate()
        .map(|(i, c)| {
            let mut o = json!({"name": c.name, "type": c.type_name});
            if hidden.get(i).copied().unwrap_or(false) {
                o["hidden"] = json!(true);
            }
            o
        })
        .collect();
    let hidden_names: Vec<&str> = result
        .columns
        .iter()
        .zip(&hidden)
        .filter(|(_, h)| **h)
        .map(|(c, _)| c.name.as_str())
        .collect();
    let mut m = ctx.head(db);
    let n = rows.len();
    if result.is_query || !result.columns.is_empty() {
        m.insert("columns".into(), json!(columns));
        m.insert("rows".into(), json!(rows));
        m.insert("rowCount".into(), json!(n));
        m.insert("truncated".into(), json!(truncated));
    } else if let Some(a) = result.rows_affected {
        m.insert("rowsAffected".into(), json!(a));
    }
    if let Some(msg) = &result.message {
        m.insert("message".into(), json!(msg));
    }
    m.insert(
        "elapsedMs".into(),
        json!((elapsed_ms * 10.0).round() / 10.0),
    );
    if !hidden_names.is_empty() {
        m.insert("hiddenColumns".into(), json!(hidden_names));
    }
    let mut text = tra!(
        AGENT_MCP_N_PLURAL_ONE_ROW_OTHER,
        n,
        elapsed_ms = format!("{:.0}", elapsed_ms)
    );
    if truncated {
        text.push_str(&tra!(
            AGENT_MCP_RESULTS_WERE_CUT_MOST_MAX_ROWS,
            max,
            max_kb = ctx.limits.max_bytes / 1024
        ));
    }
    if !hidden_names.is_empty() {
        text.push_str(&tra!(
            AGENT_MCP_SENSITIVE_COLUMNS_HIDDEN_NAMES,
            hidden_names = hidden_names.join(tras!(AGENT_MCP_LIST_SEP))
        ));
    }
    text.push_str(tras!(AGENT_MCP_FULL_STOP));
    for note in &notes {
        text.push_str(note);
        text.push_str(tras!(AGENT_MCP_FULL_STOP));
    }
    if !notes.is_empty() {
        m.insert("notes".into(), json!(notes));
    }
    text.push_str(DATA_NOTE);
    Reply::new(text, Json::Object(m)).rows(n)
}

pub async fn explain_query(ctx: &Ctx<'_>, args: &Json) -> DbResult<Reply> {
    let src = req_str(args, "query")?;
    let kind = ctx.cfg.kind;
    let checked = check_read(dialect(kind), &src).map_err(denied)?;
    check_agent_read(dialect(kind), &src).map_err(denied)?;
    if !matches!(
        checked.first.as_str(),
        "SELECT" | "WITH" | "VALUES" | "TABLE"
    ) {
        return Err(denied(
            super::guard::Rejection::new(tras!(AGENT_MCP_EXPLAIN_QUERY_ONLY_TAKES_SELECT))
                .hint(tras!(AGENT_MCP_GIVE_QUERY_ITSELF_WITHOUT_EXPLAIN)),
        ));
    }
    let db = database(ctx, args);
    check_database(ctx, db.as_deref())?;
    let slot = ctx.slot(db.as_deref(), false).await?;
    if slot.mariadb {
        check_mariadb_read(&src).map_err(denied)?;
    }
    // MariaDB and MySQL 5.7 have no tree format (it came in 8.0.16).
    let tree = kind == DbKind::Mysql && !slot.mariadb && {
        let _g = slot.gate.lock().await;
        !mysql_reports_origins(rel(&slot)?.as_ref()).await?
    };
    let sql = match kind {
        DbKind::Postgres => format!("EXPLAIN {}", checked.sql),
        DbKind::Mysql if tree => format!("EXPLAIN FORMAT=TREE {}", checked.sql),
        DbKind::Mysql => format!("EXPLAIN FORMAT=JSON {}", checked.sql),
        _ => format!("EXPLAIN QUERY PLAN {}", checked.sql),
    };
    let tokens = lex(&sql, dialect(kind), Backslash::Literal).map_err(denied)?;
    let out = match read_statement(ctx, &slot, db.as_deref(), &sql, &tokens, 2000).await {
        Ok(out) => out,
        Err(e) => return Err(read_error(ctx, &slot, db.as_deref(), &sql, e).await),
    };
    let r = &out.result;
    let plan: String = match kind {
        DbKind::Sqlite => {
            // id, parent, notused, detail
            r.rows
                .iter()
                .map(|row| row.get(3).and_then(text).unwrap_or_default())
                .collect::<Vec<_>>()
                .join("\n")
        }
        _ => r
            .rows
            .iter()
            .map(|row| row.iter().filter_map(text).collect::<Vec<_>>().join(" | "))
            .collect::<Vec<_>>()
            .join("\n"),
    };
    let (plan, cut) = cut_text(&plan, ctx.limits.max_bytes);
    let mut m = ctx.head(db.as_deref());
    m.insert("plan".into(), json!(plan));
    m.insert("truncated".into(), json!(cut));
    // The plan once, in `plan` (the summary only says what it is).
    let note = if cut {
        tras!(AGENT_MCP_TOO_LONG_CUT)
    } else {
        ""
    };
    Ok(Reply::new(
        tra!(AGENT_MCP_PLAN_ESTIMATED_NOT_RUN_PLAN, note),
        Json::Object(m),
    ))
}

// ---------------------------------------------------------------------------------------
// Sensitive columns
// ---------------------------------------------------------------------------------------

struct ViewDef {
    /// The schema (MySQL: the database) the view is in, lower case.
    schema: String,
    def: Option<String>,
    columns: Vec<String>,
    /// The schema and name as the server writes them (a server on a case-sensitive file
    /// system doesn't find a view by its lower-case name).
    raw: (String, String),
    /// MySQL / MariaDB, a view whose definition this login doesn't see: which of its columns
    /// are hidden ([`unseen_views`]). Not looked at: every one.
    unseen: Option<Vec<bool>>,
    /// PostgreSQL: the view is the one its name finds on this session's search_path
    /// (`pg_table_is_visible`). Elsewhere: true.
    visible: bool,
}

/// Where a view a statement (or a view's definition) names may be, lower case.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Scope {
    /// Written with its database / schema, or (MySQL) the database the name is read in.
    In(String),
    /// PostgreSQL, a name without a schema: the relation the search_path finds.
    Visible,
    /// Can't tell (MySQL without a database, SQLite): any view of that name.
    Any,
}

/// The views `tokens` may name: every name, with the schema written before it, else where the
/// server looks for it — MySQL / MariaDB: `db` (in a definition, the view's own database; the
/// server writes table names there in full anyway), PostgreSQL: the search_path. Two views of
/// one name in different databases (one per customer, test and production side by side) are
/// then told apart; only one the statement may reach counts.
fn view_refs(kind: DbKind, db: Option<&str>, tokens: &[Token]) -> Vec<(Scope, String)> {
    let mut out: Vec<(Scope, String)> = tokens
        .iter()
        .enumerate()
        .filter_map(|(i, t)| {
            let n = t.name()?;
            let q = (i >= 2 && tokens[i - 1].is_punct(".")).then(|| tokens[i - 2].name()).flatten();
            let scope = match (kind, q, db) {
                (DbKind::Mysql | DbKind::Postgres, Some(q), _) => Scope::In(q),
                (DbKind::Mysql, None, Some(d)) => Scope::In(d.to_lowercase()),
                (DbKind::Postgres, None, _) => Scope::Visible,
                _ => Scope::Any,
            };
            Some((scope, n))
        })
        .collect();
    out.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| format!("{:?}", a.0).cmp(&format!("{:?}", b.0))));
    out.dedup();
    out
}

/// Names (lower case) in tokens that could be relations.
/// Every name in `tokens`, lower case, once each (none left out: a check looks them all up).
fn idents(tokens: &[Token]) -> Vec<String> {
    let mut v: Vec<String> = tokens.iter().filter_map(Token::name).collect();
    v.sort();
    v.dedup();
    v
}

/// `schema . name` for each relation, as tokens ([`view_refs`] reads them in that schema).
fn qualified_tokens(rels: &[(String, String)]) -> Vec<Token> {
    use super::guard::sql::Tok;
    let t = |tok: Tok| Token { tok, start: 0, end: 0 };
    rels.iter()
        .flat_map(|(s, n)| [t(Tok::Word(s.clone())), t(Tok::Punct(".".into())), t(Tok::Word(n.clone())), t(Tok::Punct(",".into()))])
        .collect()
}

/// Views of the database whose names are in `names` (case-insensitive), in every schema. MySQL /
/// MariaDB: not those of the `mysql` schema (MariaDB's `mysql.user` is one, so is any column
/// called `user`): no statement reaches them without naming the schema, and that is refused.
async fn lookup_views(
    kind: DbKind,
    rel: &dyn RelationalConnection,
    names: &[String],
) -> DbResult<Vec<(String, ViewDef)>> {
    let mut out = Vec::new();
    // In pieces (each name is a placeholder), every one looked up.
    for chunk in names.chunks(LOOKUP_CHUNK) {
        let params: Vec<Param> = chunk.iter().map(|n| Param::Text(n.clone())).collect();
        let list = (1..=chunk.len()).map(|i| ph(kind, i)).collect::<Vec<_>>().join(", ");
        let sql = match kind {
            DbKind::Postgres => format!(
                "SELECT c.relname, pg_get_viewdef(c.oid), \
                 (SELECT json_agg(a.attname ORDER BY a.attnum) FROM pg_attribute a \
                  WHERE a.attrelid = c.oid AND a.attnum > 0 AND NOT a.attisdropped)::text, \
                 (SELECT n.nspname FROM pg_namespace n WHERE n.oid = c.relnamespace), \
                 CASE WHEN pg_catalog.pg_table_is_visible(c.oid) THEN 't' ELSE '' END \
                 FROM pg_class c WHERE c.relkind IN ('v','m') AND lower(c.relname) IN ({list})"
            ),
            // The columns come separately ([`mysql_columns`]): GROUP_CONCAT cuts a long list.
            DbKind::Mysql => format!(
                "SELECT v.TABLE_NAME, v.VIEW_DEFINITION, '', v.TABLE_SCHEMA \
                 FROM information_schema.VIEWS v WHERE lower(v.TABLE_NAME) IN ({list}) AND v.TABLE_SCHEMA <> 'mysql'"
            ),
            _ => format!(
                "SELECT m.name, m.sql, (SELECT json_group_array(p.name) FROM pragma_table_info(m.name) p), 'main' \
                 FROM sqlite_master m WHERE m.type = 'view' AND lower(m.name) IN ({list})"
            ),
        };
        let r = meta_all(rel, &sql, params, 100_000).await?;
        let mut found = Vec::new();
        for row in r.rows {
            let Some(name) = row.first().and_then(text) else {
                continue;
            };
            let def = row.get(1).and_then(text).filter(|d| !d.trim().is_empty());
            let columns: Vec<String> = match row.get(2).and_then(text).filter(|j| !j.is_empty()) {
                // A list that doesn't read: refused, not taken as a view without columns.
                Some(j) => serde_json::from_str(&j).map_err(|_| {
                    deny(tra!(AGENT_MCP_VIEW_DEFINITION_UNREADABLE, view = name), tras!(AGENT_MCP_QUERY_TABLES_BEHIND_VIEW))
                })?,
                None => Vec::new(),
            };
            let schema = row.get(3).and_then(text).unwrap_or_default();
            let visible = kind != DbKind::Postgres || row.get(4).and_then(text).is_some_and(|v| v == "t");
            found.push((name, schema, def, columns, visible));
        }
        if kind == DbKind::Mysql {
            let keys: Vec<(String, String)> = found.iter().map(|(n, s, _, _, _)| (s.clone(), n.clone())).collect();
            let cols = mysql_columns(rel, &keys).await?;
            for (n, s, _, c, _) in &mut found {
                *c = columns_for(&cols, s, n);
            }
        }
        for (name, schema, def, columns, visible) in found {
            out.push((
                name.to_lowercase(),
                ViewDef { schema: schema.to_lowercase(), def, columns, raw: (schema, name), unseen: None, visible },
            ));
        }
    }
    Ok(out)
}

/// MySQL / MariaDB: the columns of each relation (schema, name), in order, keyed by the names as
/// the server has them: two whose names differ only in case (`lower_case_table_names` = 0) are
/// apart ([`columns_for`]). Not with GROUP_CONCAT, which cuts a long list at
/// `group_concat_max_len` (1 024 bytes on MySQL). Asked in rounds where no two names are the
/// same in lower case: given both in one list, MariaDB answers with the columns of only one.
pub(crate) async fn mysql_columns(
    rel: &dyn RelationalConnection,
    rels: &[(String, String)],
) -> DbResult<HashMap<(String, String), Vec<String>>> {
    let mut rounds: Vec<Vec<&(String, String)>> = Vec::new();
    let mut taken: HashMap<(String, String), usize> = HashMap::new();
    for r in rels {
        let n = taken.entry((r.0.to_lowercase(), r.1.to_lowercase())).or_insert(0);
        if rounds.len() <= *n {
            rounds.push(Vec::new());
        }
        if let Some(round) = rounds.get_mut(*n) {
            round.push(r);
        }
        *n += 1;
    }
    let mut out: HashMap<(String, String), Vec<String>> = HashMap::new();
    for round in rounds {
        // A relation answered in an earlier round isn't added to again.
        let mut got: HashMap<(String, String), Vec<String>> = HashMap::new();
        for chunk in round.chunks(LOOKUP_CHUNK / 2) {
            let list = vec!["(?, ?)"; chunk.len()].join(", ");
            let params: Vec<Param> = chunk.iter().flat_map(|(s, n)| [Param::Text(s.clone()), Param::Text(n.clone())]).collect();
            let r = meta_all(
                rel,
                &format!(
                    "SELECT TABLE_SCHEMA, TABLE_NAME, COLUMN_NAME FROM information_schema.COLUMNS \
                     WHERE (TABLE_SCHEMA, TABLE_NAME) IN ({list}) ORDER BY TABLE_SCHEMA, TABLE_NAME, ORDINAL_POSITION"
                ),
                params,
                1_000_000,
            )
            .await?;
            for row in r.rows {
                let g = |i: usize| row.get(i).and_then(text).unwrap_or_default();
                got.entry((g(0), g(1))).or_default().push(g(2));
            }
        }
        for (k, cols) in got {
            out.entry(k).or_insert(cols);
        }
    }
    Ok(out)
}

/// The columns of relation (schema, name) in [`mysql_columns`]' answer: those of the relation
/// of exactly that name; failing that (the server wrote the name in another case), those of
/// every relation of the same name in lower case, rather than none (a table without columns
/// would be granted whole).
pub(crate) fn columns_for(cols: &HashMap<(String, String), Vec<String>>, schema: &str, name: &str) -> Vec<String> {
    if let Some(c) = cols.get(&(schema.to_owned(), name.to_owned())) {
        return c.clone();
    }
    let (s, n) = (schema.to_lowercase(), name.to_lowercase());
    let mut keys: Vec<&(String, String)> = cols.keys().filter(|(a, b)| a.to_lowercase() == s && b.to_lowercase() == n).collect();
    keys.sort();
    keys.into_iter().filter_map(|k| cols.get(k)).flatten().cloned().collect()
}

/// Rules for query text: the sensitive base columns, plus the sensitive columns of views the
/// text (or the views it reads, recursively) reads from. Also returns each view's hidden
/// columns.
pub(crate) async fn rules_with(
    kind: DbKind,
    sens: &SensitiveSet,
    rel: &dyn RelationalConnection,
    db: Option<&str>,
    tokens: &[Token],
) -> DbResult<Rules> {
    Ok(rules_seen(kind, sens, rel, db, tokens).await?.0)
}

/// [`rules_with`], and (MySQL / MariaDB) the views whose definition this login doesn't see that
/// have columns hidden ([`unseen_views`]).
pub(crate) async fn rules_seen(
    kind: DbKind,
    sens: &SensitiveSet,
    rel: &dyn RelationalConnection,
    db: Option<&str>,
    tokens: &[Token],
) -> DbResult<(Rules, Vec<Unseen>)> {
    let mut defs = if sens.is_empty() && sens.display_only().is_empty() {
        Vec::new()
    } else {
        reached_views(kind, rel, db, tokens).await?
    };
    let unseen = if kind == DbKind::Mysql { unseen_views(rel, &mut defs, !sens.is_empty()).await? } else { Vec::new() };
    Ok((rules_from(kind, sens, db, tokens, &defs), unseen))
}

/// The views `tokens` name ([`view_refs`]), and the views those read, to the end: past
/// [`VIEW_DEPTH`] levels the statement is refused, not checked part of the way. A definition
/// that doesn't read stays in the list (its view is judged unreadable where it is used).
async fn reached_views(
    kind: DbKind,
    rel: &dyn RelationalConnection,
    db: Option<&str>,
    tokens: &[Token],
) -> DbResult<Vec<(String, ViewDef)>> {
    reached_from(kind, rel, view_refs(kind, db, tokens)).await
}

/// [`reached_views`] from the references themselves.
async fn reached_from(
    kind: DbKind,
    rel: &dyn RelationalConnection,
    mut frontier: Vec<(Scope, String)>,
) -> DbResult<Vec<(String, ViewDef)>> {
    let mut defs: Vec<(String, ViewDef)> = Vec::new();
    let mut seen: HashSet<(Scope, String)> = HashSet::new();
    let mut have: HashSet<(String, String)> = HashSet::new();
    let mut depth = 0;
    loop {
        frontier.retain(|r| !seen.contains(r));
        if frontier.is_empty() {
            return Ok(defs);
        }
        seen.extend(frontier.iter().cloned());
        let mut names: Vec<String> = frontier.iter().map(|(_, n)| n.clone()).collect();
        names.sort();
        names.dedup();
        // Looked up by name, kept where a reference may reach it.
        let found: Vec<(String, ViewDef)> = lookup_views(kind, rel, &names)
            .await?
            .into_iter()
            .filter(|(n, v)| {
                frontier.iter().any(|(scope, r)| {
                    r == n
                        && match scope {
                            Scope::In(s) => *s == v.schema,
                            Scope::Visible => v.visible,
                            Scope::Any => true,
                        }
                })
            })
            // Once each, by the names as the database has them: two views whose names differ
            // only in case are both judged, each by its own definition.
            .filter(|(_, v)| have.insert(v.raw.clone()))
            .collect();
        if found.is_empty() {
            return Ok(defs);
        }
        depth += 1;
        if depth > VIEW_DEPTH {
            return Err(deny(tra!(AGENT_MCP_VIEWS_TOO_DEEP, depth = VIEW_DEPTH), tras!(AGENT_MCP_VIEWS_TOO_DEEP_HINT)));
        }
        frontier = Vec::new();
        for (name, v) in found {
            if let Some(all) = v.def.as_deref().and_then(|d| definition_readings(kind, d)) {
                // A name without a database in a MySQL definition is read in the view's own.
                let own = (kind == DbKind::Mysql).then_some(v.schema.as_str());
                for t in &all {
                    frontier.extend(view_refs(kind, own, t));
                }
            }
            defs.push((name, v));
        }
        frontier.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| format!("{:?}", a.0).cmp(&format!("{:?}", b.0))));
        frontier.dedup();
    }
}

/// The names (lower case) written right before a `.`: databases, but also tables and aliases.
pub(crate) fn qualifiers(tokens: &[Token]) -> HashSet<String> {
    tokens
        .windows(2)
        .filter(|w| w[1].is_punct("."))
        .filter_map(|w| w[0].name())
        .collect()
}

/// The databases a MySQL / MariaDB statement reads, lower case: the marks of these count.
struct ReadDbs {
    named: HashSet<String>,
    /// Can't tell which: every database.
    every: bool,
}

impl ReadDbs {
    fn scope(&self) -> Option<&HashSet<String>> {
        (!self.every).then_some(&self.named)
    }
}

/// MySQL / MariaDB: one connection reads every database the account may, so the call's
/// database isn't the only one whose marks count. Also every name written before a `.` (a
/// database; a table or an alias too, more than needed), the database of each view the
/// statement reaches and the names its definition qualifies (the server keeps definitions
/// fully qualified). Every database when the call has none, or a reached view's definition
/// isn't visible to this login or doesn't read.
fn mysql_read_databases(db: Option<&str>, tokens: &[Token], defs: &[(String, ViewDef)]) -> ReadDbs {
    let mut named = qualifiers(tokens);
    let mut every = db.is_none();
    if let Some(d) = db {
        named.insert(d.to_lowercase());
    }
    for (_, v) in defs {
        named.insert(v.schema.clone());
        match v.def.as_deref().and_then(mysql_definition_readings) {
            Some(all) => named.extend(all.iter().flat_map(|t| qualifiers(t))),
            None => every = true,
        }
    }
    ReadDbs { named, every }
}

/// MySQL / MariaDB: `sens` with what marks without a database imply (generated columns) in the
/// other databases of `named` that exist. The call's database and those the marks name were
/// worked out beforehand ([`expand_sensitive`]), with every database whose name differs from
/// theirs only in case.
pub(crate) async fn mysql_elsewhere(rel: &dyn RelationalConnection, sens: SensitiveSet, db: Option<&str>, named: &HashSet<String>) -> DbResult<SensitiveSet> {
    let anywhere: Vec<Sensitive> = sens.items().iter().filter(|i| i.database.is_none() && !i.table.is_empty()).cloned().collect();
    let marked: HashSet<String> = sens.items().iter().filter_map(|i| i.database.as_deref().map(str::to_lowercase)).collect();
    let mut others: Vec<String> = named
        .iter()
        .filter(|d| db.is_none_or(|x| !x.eq_ignore_ascii_case(d)) && !marked.contains(*d))
        .cloned()
        .collect();
    if anywhere.is_empty() || others.is_empty() {
        return Ok(sens);
    }
    // Every one (most are tables or aliases, not databases): none is left out.
    others.sort();
    let list = vec!["?"; others.len()].join(", ");
    let real: Vec<String> = meta(
        rel,
        &format!("SELECT SCHEMA_NAME FROM information_schema.SCHEMATA WHERE lower(SCHEMA_NAME) IN ({list})"),
        others.iter().map(|d| Param::Text(d.clone())).collect(),
        100_000,
    )
    .await?
    .rows
    .iter()
    .filter_map(|r| r.first().and_then(text))
    .collect();
    let d = super::derive::mysql_each(rel, &real, &anywhere).await?;
    Ok(sens.with_items(d.columns.into_iter().map(|c| c.item)))
}

/// MySQL / MariaDB, 问答: the statement's sensitive set ([`mysql_elsewhere`]), the sensitive
/// names of the databases it reads ([`mysql_read_databases`]) and (MySQL) a view it reaches
/// that calls a function defined in the database ([`mysql_view_functions`]; nothing of such a
/// result goes to the AI).
pub(crate) async fn mysql_read_sens(
    sens: &SensitiveSet,
    rel: &dyn RelationalConnection,
    db: Option<&str>,
    tokens: &[Token],
) -> DbResult<(SensitiveSet, HashSet<String>, Option<(String, String)>)> {
    if sens.is_empty() {
        return Ok((sens.clone(), HashSet::new(), None));
    }
    let defs = reached_views(DbKind::Mysql, rel, db, tokens).await?;
    let calls = mysql_view_functions(rel, &defs).await?;
    let read = mysql_read_databases(db, tokens, &defs);
    let sens = mysql_elsewhere(rel, sens.clone(), db, &read.named).await?;
    let names = sens.names_in(read.scope());
    Ok((sens, names, calls))
}

/// [`rules_with`] once the views are known. Hidden-in-results-only columns (other sessions'
/// statement text) count when the statement or a view it reaches names their table. MySQL /
/// MariaDB: the marks of every database the statement reads ([`mysql_read_databases`]).
fn rules_from(
    kind: DbKind,
    sens: &SensitiveSet,
    db: Option<&str>,
    tokens: &[Token],
    defs: &[(String, ViewDef)],
) -> Rules {
    let mut rules = match kind {
        DbKind::Mysql => {
            let read = mysql_read_databases(db, tokens, defs);
            TextRules {
                names: sens.names_in(read.scope()),
                tables: sens.tables_in(read.scope()),
                ..Default::default()
            }
        }
        _ => TextRules {
            names: sens.names(db),
            tables: sens.tables(db),
            ..Default::default()
        },
    };
    let readings: Vec<Option<Vec<Vec<Token>>>> =
        defs.iter().map(|(_, v)| v.def.as_deref().and_then(|d| definition_readings(kind, d))).collect();
    let mut named: HashSet<String> = tokens.iter().filter_map(Token::name).collect();
    for t in readings.iter().flatten().flatten() {
        named.extend(t.iter().filter_map(Token::name));
    }
    // Which columns a view gives where: the server's reading.
    let lexed: Vec<Option<Vec<Token>>> = readings.into_iter().map(|r| r.and_then(|r| r.into_iter().next())).collect();
    for d in sens.display_only() {
        if named.contains(&d.table.to_lowercase()) {
            rules.names.insert(d.name.to_lowercase());
            rules.tables.insert(d.table.to_lowercase());
        }
    }
    // A view of the database over a function that returns other sessions' statement text
    // (`pg_stat_get_activity(NULL) s`) or every setting (`pg_show_all_settings()`): its output
    // can carry them in any form (`s::text`), so all of it is hidden.
    let over_text: HashSet<usize> = defs
        .iter()
        .zip(&lexed)
        .enumerate()
        .filter(|(_, ((_, v), t))| {
            kind == DbKind::Postgres
                && v.schema != "pg_catalog"
                && t.as_ref().is_some_and(|t| {
                    called_functions(t)
                        .iter()
                        .any(|f| PG_SESSION_TEXT_FUNCTIONS.contains(&f.as_str()) || f == "pg_show_all_settings")
                })
        })
        .map(|(i, ((n, v), _))| {
            rules.names.extend(v.columns.iter().map(|c| c.to_lowercase()));
            rules.tables.insert(n.clone());
            i
        })
        .collect();
    // Views whose definition this login doesn't see, judged by what the server says of their
    // columns ([`unseen_views`]): the hidden ones count with or without marks.
    let marks_only = defs.iter().any(|(_, v)| v.unseen.is_some()).then(|| rules.clone());
    let named_before = rules.names.clone();
    for (name, v) in defs {
        if let Some(flags) = v.unseen.as_ref().filter(|f| f.is_empty() || f.iter().any(|h| *h)) {
            for c in v.columns.iter().zip(flags).filter(|(_, h)| **h).map(|(c, _)| c.to_lowercase()) {
                if !named_before.contains(&c) {
                    rules.unseen.entry(c.clone()).or_insert_with(|| v.raw.1.clone());
                }
                rules.names.insert(c);
            }
            rules.tables.insert(name.clone());
        }
    }
    let mut views_hidden: HashMap<String, Vec<bool>> = HashMap::new();
    let mut views_cols: HashMap<String, Vec<String>> = HashMap::new();
    if rules.is_empty() {
        return (rules, views_hidden, views_cols);
    }
    // Innermost views first: repeat until nothing changes.
    for _ in 0..defs.len().max(1) {
        let mut changed = false;
        views_hidden.clear();
        views_cols.clear();
        for (i, ((name, v), toks)) in defs.iter().zip(&lexed).enumerate() {
            let hidden = match toks {
                _ if over_text.contains(&i) => vec![true; v.columns.len()],
                Some(t) => view_hidden(t, &v.columns, &rules),
                // No definition visible: as judged; one we cannot read: assume the worst.
                None => v.unseen.clone().filter(|f| f.len() == v.columns.len()).unwrap_or_else(|| vec![true; v.columns.len()]),
            };
            for (c, h) in v.columns.iter().zip(&hidden) {
                if *h && rules.names.insert(c.to_lowercase()) {
                    changed = true;
                }
            }
            if hidden.iter().any(|h| *h) && rules.tables.insert(name.clone()) {
                changed = true;
            }
            add_view_columns(&mut views_cols, &mut views_hidden, name, &v.columns, &hidden);
        }
        if !changed {
            break;
        }
    }
    // A name hidden only because a view's definition can't be seen is refused as that (adding
    // SHOW VIEW would change it). One that views whose definitions are seen hide by the marks
    // alone stays refused as a marked column, wherever it is used.
    if let Some(mut base) = marks_only.filter(|_| !rules.unseen.is_empty()) {
        let mut by_marks: HashSet<String> = HashSet::new();
        for _ in 0..defs.len().max(1) {
            let mut changed = false;
            for (i, ((name, v), toks)) in defs.iter().zip(&lexed).enumerate() {
                let hidden = match toks {
                    _ if v.unseen.is_some() => continue,
                    _ if over_text.contains(&i) => vec![true; v.columns.len()],
                    Some(t) => view_hidden(t, &v.columns, &base),
                    None => vec![true; v.columns.len()],
                };
                for (c, h) in v.columns.iter().zip(&hidden) {
                    if *h {
                        by_marks.insert(c.to_lowercase());
                        changed |= base.names.insert(c.to_lowercase());
                    }
                }
                if hidden.iter().any(|h| *h) {
                    changed |= base.tables.insert(name.clone());
                }
            }
            if !changed {
                break;
            }
        }
        rules.unseen.retain(|c, _| !by_marks.contains(c));
    }
    (rules, views_hidden, views_cols)
}

/// Adds one view's columns to the columns known of views by its name. Results and statements
/// name a view without its database or schema, so views of one name in different ones (a
/// database per customer, a database's own `version` and `sys.version`) are taken together,
/// each judged by its own definition: the columns of all of them, and a column hidden when it
/// is hidden in any of them.
fn add_view_columns(
    cols: &mut HashMap<String, Vec<String>>,
    hidden: &mut HashMap<String, Vec<bool>>,
    name: &str,
    columns: &[String],
    flags: &[bool],
) {
    let known = cols.entry(name.to_owned()).or_default();
    let known_hidden = hidden.entry(name.to_owned()).or_default();
    for (i, c) in columns.iter().enumerate() {
        let h = flags.get(i).copied().unwrap_or(true);
        match known.iter().position(|k| k.eq_ignore_ascii_case(c)) {
            Some(at) => known_hidden[at] |= h,
            None => {
                known.push(c.clone());
                known_hidden.push(h);
            }
        }
    }
}

async fn hidden_for(
    kind: DbKind,
    sens: &SensitiveSet,
    rel: &dyn RelationalConnection,
    db: Option<&str>,
    r: &QueryResult,
    tokens: &[Token],
    rules: Rules,
) -> DbResult<Vec<bool>> {
    if rules.0.is_empty() {
        return Ok(vec![false; r.columns.len()]);
    }
    let text_rules = rules.0.clone();
    let sources = column_sources(kind, sens, rel, db, r, tokens, rules).await?;
    Ok(hidden_columns(&sources, tokens, &text_rules))
}

/// Where each result column comes from, and whether that column is sensitive (views by the
/// view rules); `Unknown` for what the database cannot trace. Shared with 问答.
pub(crate) async fn column_sources(
    kind: DbKind,
    sens: &SensitiveSet,
    rel: &dyn RelationalConnection,
    db: Option<&str>,
    r: &QueryResult,
    tokens: &[Token],
    rules: Rules,
) -> DbResult<Vec<Source>> {
    let (rules, views_hidden, views_cols) = rules;
    if rules.is_empty() {
        return Ok(r.columns.iter().map(|_| Source::Column { hidden: false }).collect());
    }
    let view_col = |view: &str, col: &str| -> Option<bool> {
        let cols = views_cols.get(&view.to_lowercase())?;
        let hid = views_hidden.get(&view.to_lowercase())?;
        let i = cols.iter().position(|c| c.eq_ignore_ascii_case(col))?;
        hid.get(i).copied()
    };
    let mut sources = Vec::with_capacity(r.columns.len());
    match kind {
        DbKind::Postgres => {
            let oids: Vec<u32> = r
                .columns
                .iter()
                .filter_map(|c| c.origin.as_ref().and_then(|o| o.table_oid))
                .collect::<HashSet<_>>()
                .into_iter()
                .collect();
            let mut names: HashMap<(u32, i16), (String, String, String, String)> = HashMap::new();
            if !oids.is_empty() {
                let list = oids
                    .iter()
                    .map(|o| o.to_string())
                    .collect::<Vec<_>>()
                    .join(",");
                let sql = format!(
                    "SELECT c.oid::text, a.attnum::text, n.nspname, c.relname, c.relkind::text, a.attname \
                     FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
                     JOIN pg_attribute a ON a.attrelid = c.oid AND a.attnum > 0 \
                     WHERE c.oid IN ({list})"
                );
                let res = meta_all(rel, &sql, vec![], 100_000).await?;
                for row in res.rows {
                    let get = |i: usize| row.get(i).and_then(text).unwrap_or_default();
                    let (Ok(oid), Ok(att)) = (get(0).parse::<u32>(), get(1).parse::<i16>()) else {
                        continue;
                    };
                    names.insert((oid, att), (get(2), get(3), get(4), get(5)));
                }
            }
            let mut missing_views = Vec::new();
            for c in &r.columns {
                if let Some((schema, rel_name, relkind, _)) = c
                    .origin
                    .as_ref()
                    .and_then(|o| Some((o.table_oid?, o.attnum?)))
                    .and_then(|k| names.get(&k))
                {
                    if matches!(relkind.as_str(), "v" | "m")
                        && !views_cols.contains_key(&rel_name.to_lowercase())
                    {
                        missing_views.push((schema.to_lowercase(), rel_name.to_lowercase()));
                    }
                }
            }
            missing_views.sort();
            missing_views.dedup();
            // Views the text did not name (`SELECT … FROM (TABLE v)`): add them.
            let (views_hidden2, views_cols2) = if missing_views.is_empty() {
                (HashMap::new(), HashMap::new())
            } else {
                let toks = qualified_tokens(&missing_views);
                let (_, h, c) = rules_with(kind, sens, rel, db, &toks).await?;
                (h, c)
            };
            for c in &r.columns {
                let key = c
                    .origin
                    .as_ref()
                    .and_then(|o| Some((o.table_oid?, o.attnum?)));
                let src = match key.and_then(|k| names.get(&k)) {
                    Some((schema, rel_name, relkind, att)) => {
                        if matches!(relkind.as_str(), "v" | "m") {
                            let lname = rel_name.to_lowercase();
                            let hid = view_col(rel_name, att).or_else(|| {
                                let cols = views_cols2.get(&lname)?;
                                let i = cols.iter().position(|x| x.eq_ignore_ascii_case(att))?;
                                views_hidden2.get(&lname)?.get(i).copied()
                            });
                            Source::Column {
                                hidden: hid.unwrap_or(true),
                            }
                        } else {
                            Source::Column {
                                hidden: sens.column(db, Some(schema), rel_name, att),
                            }
                        }
                    }
                    None => Source::Unknown,
                };
                sources.push(src);
            }
        }
        DbKind::Mysql if super::sensitive::describes_structure(tokens) => {
            // `SHOW COLUMNS` / `DESCRIBE t`: the table's structure, what describe_table gives.
            // MySQL 8.x reads it from its data dictionary and gives no source for its columns.
            sources.extend(r.columns.iter().map(|_| Source::Column { hidden: false }));
        }
        DbKind::Mysql => {
            // MySQL 8 gives the computed columns of its own information_schema views
            // (`VIEWS.VIEW_DEFINITION`, `SECURITY_TYPE`) without a database: they are that
            // table's when the statement names it only as `information_schema.<name>` and
            // reaches no view of that name.
            let system: HashSet<String> =
                information_schema_only(tokens).into_iter().filter(|t| !views_cols.contains_key(t)).collect();
            let origin_db = |o: &crate::value::ColumnOrigin| -> Option<String> {
                o.database.clone().filter(|d| !d.is_empty()).or_else(|| {
                    o.table.as_ref().filter(|t| system.contains(&t.to_lowercase())).map(|_| "information_schema".to_owned())
                })
            };
            // (In the database the server gives: a view of that name elsewhere isn't this one.)
            let mut unknown_views: Vec<(String, String)> = r
                .columns
                .iter()
                .filter_map(|c| {
                    let o = c.origin.as_ref()?;
                    Some((origin_db(o)?.to_lowercase(), o.table.clone()?.to_lowercase()))
                })
                .filter(|(_, t)| !views_cols.contains_key(t))
                .collect();
            unknown_views.sort();
            unknown_views.dedup();
            let (views_hidden2, views_cols2) = if unknown_views.is_empty() {
                (HashMap::new(), HashMap::new())
            } else {
                let toks = qualified_tokens(&unknown_views);
                let (_, h, c) = rules_with(kind, sens, rel, db, &toks).await?;
                (h, c)
            };
            // Derived tables and CTEs come back under their own name: only columns that
            // really exist count as traced.
            // By relation, then column: MySQL 5.7 finds nothing in information_schema.COLUMNS
            // for `(TABLE_SCHEMA, TABLE_NAME, COLUMN_NAME) IN` with more than one row.
            // A column without a database (MySQL 5.7 / MariaDB through a TEMPTABLE view, a
            // derived table: the name of the table behind it, of whichever database) isn't
            // traced: judged by the text.
            let mut pairs: Vec<(String, String)> = Vec::new();
            for c in &r.columns {
                if let Some(o) = &c.origin {
                    if let (Some(d), Some(t), Some(_)) = (origin_db(o), &o.table, &o.column) {
                        pairs.push((d, t.clone()));
                    }
                }
            }
            pairs.sort();
            pairs.dedup();
            let real: HashSet<(String, String, String)> = if pairs.is_empty() {
                HashSet::new()
            } else {
                mysql_columns(rel, &pairs)
                    .await?
                    .into_iter()
                    // In lower case, relations whose names differ only in case together: a
                    // column of either counts as real (and is judged as one).
                    .flat_map(|((s, t), cols)| {
                        let (s, t) = (s.to_lowercase(), t.to_lowercase());
                        cols.into_iter().map(move |c| (s.clone(), t.clone(), c.to_lowercase()))
                    })
                    .collect()
            };
            for c in &r.columns {
                let o = c.origin.as_ref();
                let dbn = o.and_then(origin_db).unwrap_or_default();
                let table = o.and_then(|o| o.table.clone()).filter(|t| !t.is_empty() && !dbn.is_empty());
                let column = o.and_then(|o| o.column.clone()).filter(|t| !t.is_empty());
                let exists = |t: &str, col: &str| {
                    real.contains(&(dbn.to_lowercase(), t.to_lowercase(), col.to_lowercase()))
                };
                // MySQL 5.7 / MariaDB give a view's column with the database of the column
                // behind it: a column of a view the statement reaches counts as that view's.
                let of_view = |t: &str, col: &str| {
                    views_cols.get(&t.to_lowercase()).is_some_and(|cols| cols.iter().any(|c| c.eq_ignore_ascii_case(col)))
                };
                let src = match (table, column) {
                    (Some(t), Some(col)) if exists(&t, &col) || of_view(&t, &col) => {
                        let lt = t.to_lowercase();
                        // A view's own column can be hidden-in-results too (a `sys` view's
                        // text column not on its list).
                        let own = sens.column(Some(&dbn), None, &t, &col);
                        if views_cols.contains_key(&lt) {
                            Source::Column {
                                hidden: own || view_col(&t, &col).unwrap_or(true),
                            }
                        } else if let Some(cols) = views_cols2.get(&lt) {
                            let hid = cols
                                .iter()
                                .position(|x| x.eq_ignore_ascii_case(&col))
                                .and_then(|i| views_hidden2.get(&lt)?.get(i).copied());
                            Source::Column {
                                hidden: own || hid.unwrap_or(true),
                            }
                        } else {
                            // MySQL 8 and later give a column read through a view, when the rows
                            // are put together first (a sorted join, DISTINCT, GROUP BY, a window,
                            // a derived table, a view over the view), as the view's database with
                            // the name of the table behind it, which may be in another database.
                            // With a view reached, a column of that name counts as marked where
                            // the databases read mark it in a table of that name.
                            let behind_a_view = !views_cols.is_empty()
                                && rules.tables.contains(&lt)
                                && rules.names.contains(&col.to_lowercase());
                            Source::Column {
                                hidden: behind_a_view || sens.column(Some(&dbn), None, &t, &col),
                            }
                        }
                    }
                    _ => Source::Unknown,
                };
                sources.push(src);
            }
        }
        _ => {
            for c in &r.columns {
                let o = c.origin.as_ref();
                let src = match (
                    o.and_then(|o| o.table.clone()),
                    o.and_then(|o| o.column.clone()),
                ) {
                    (Some(t), Some(col)) => Source::Column {
                        hidden: sens.column(db, None, &t, &col),
                    },
                    _ => Source::Unknown,
                };
                sources.push(src);
            }
        }
    }
    let _ = &rules;
    Ok(sources)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn case_twins_only_where_not_every_one_rolls_back() {
        let f = |s: &str, t: &str, ty: &str, engine: &str| Found { schema: s.into(), table: t.into(), ty: ty.into(), engine: engine.into() };
        let mut seen = Seen::new();
        seen.insert(("d".into(), "ii".into()), vec![f("d", "ii", "BASE TABLE", "InnoDB"), f("d", "II", "BASE TABLE", "InnoDB")]);
        seen.insert(("d".into(), "m".into()), vec![f("d", "m", "BASE TABLE", "MyISAM")]);
        assert!(case_twins(&seen).is_empty());
        seen.insert(("d".into(), "tw".into()), vec![f("d", "tw", "BASE TABLE", "InnoDB"), f("d", "TW", "BASE TABLE", "MyISAM")]);
        seen.insert(("d".into(), "tv".into()), vec![f("d", "tv", "BASE TABLE", "InnoDB"), f("d", "TV", "VIEW", "")]);
        seen.insert(("x".into(), "sq".into()), vec![f("x", "sq", "SEQUENCE", "InnoDB"), f("X", "SQ", "BASE TABLE", "InnoDB")]);
        let names: Vec<(&str, &str)> = case_twins(&seen).iter().map(|f| (f.schema.as_str(), f.table.as_str())).collect();
        assert_eq!(names, [("X", "SQ"), ("d", "TV"), ("d", "TW"), ("d", "tv"), ("d", "tw"), ("x", "sq")]);
    }

    #[test]
    fn columns_for_keeps_case_twins_apart() {
        let mut cols = HashMap::new();
        cols.insert(("d".to_owned(), "people".to_owned()), vec!["id".to_owned(), "name".to_owned()]);
        cols.insert(("d".to_owned(), "PEOPLE".to_owned()), vec!["id".to_owned(), "title".to_owned()]);
        assert_eq!(columns_for(&cols, "d", "people"), ["id", "name"]);
        assert_eq!(columns_for(&cols, "d", "PEOPLE"), ["id", "title"]);
        // Named in another case than the server has it: all of them, rather than none.
        assert_eq!(columns_for(&cols, "D", "People"), ["id", "title", "id", "name"]);
        assert!(columns_for(&cols, "d", "other").is_empty());
    }

    #[test]
    fn denied_hints() {
        let name_first = "也可能是表名写错了：用 list_tables 或 describe_table 看一下名字。名字没错的话：agent 的专用账号没有敏感列的权限";
        assert!(denied_hint("1142 (42000)").is_some_and(|h| h.starts_with(name_first) && h.ends_with("请主人在连接的「AI agent」页同步")));
        for code in ["1143 (42000)", "42501"] {
            assert_eq!(denied_hint(code).as_deref(), Some(tras!(AGENT_MCP_AGENT_ACCOUNT_HAS_NO_PRIVILEGES)), "{code}");
        }
        assert_eq!(denied_hint("42P01"), None);
        assert_eq!(denied_hint("1146 (42S02)"), None);
        // As the activity log shows it in English.
        let en = crate::i18n::with_lang(crate::i18n::Lang::En, || trs!(AGENT_MCP_AGENT_ACCOUNT_TABLE_DENIED));
        assert!(en.starts_with("The table name may also be misspelled: check it with list_tables or describe_table. If the name is right: The agent account has no privileges on sensitive columns"), "{en}");
    }

    #[test]
    fn advisory_unlock_calls() {
        assert_eq!(advisory_unlock_call("0:111901:1:ExclusiveLock").as_deref(), Some("pg_catalog.pg_advisory_unlock(111901::bigint)"));
        assert_eq!(advisory_unlock_call("4294967295:4294855393:1:ExclusiveLock").as_deref(), Some("pg_catalog.pg_advisory_unlock(-111903::bigint)"));
        assert_eq!(advisory_unlock_call("1:2:1:ShareLock").as_deref(), Some("pg_catalog.pg_advisory_unlock_shared(4294967298::bigint)"));
        assert_eq!(advisory_unlock_call("111902:4294967291:2:ShareLock").as_deref(), Some("pg_catalog.pg_advisory_unlock_shared(111902, -5)"));
        assert_eq!(advisory_unlock_call("1:2:3:ExclusiveLock"), None);
        assert_eq!(advisory_unlock_call("x"), None);
    }

    /// The names a MySQL dry run checks (`"mlog"` is a table under ANSI_QUOTES); the table an
    /// upsert writes is the one after INTO, not the column after `KEY UPDATE`; and a statement
    /// with a part that isn't read isn't tried out.
    #[test]
    fn dry_run_reads_every_name() {
        let d = |t: &str| ("d".to_owned(), t.to_owned());
        let dry_run_names = |s: &str, db: &str| dry_run_names(s, &lex(s, Dialect::Mysql, Backslash::Escapes).unwrap(), db);
        let (want, targets) = dry_run_names(r#"DELETE inn, "mlog" FROM inn JOIN "mlog" ON inn.id = "mlog".id"#, "d").unwrap();
        assert!(want.contains(&d("mlog")), "{want:?}");
        assert_eq!(targets, vec![d("inn")]);
        let (want, _) = dry_run_names(r#"UPDATE inn SET v = (SELECT COUNT(*) FROM "1v")"#, "d").unwrap();
        assert!(want.contains(&d("1v")), "{want:?}");
        for s in [
            "INSERT INTO inn VALUES (1, 0) ON DUPLICATE KEY UPDATE v = v + 1",
            "INSERT INTO inn (id, v) VALUES (1, 5) ON DUPLICATE KEY UPDATE v = VALUES(v)",
            "INSERT INTO inn (id, v) VALUES (1, 7) AS new ON DUPLICATE KEY UPDATE v = new.v",
        ] {
            assert_eq!(dry_run_names(s, "d").map(|r| r.1), Ok(vec![d("inn")]), "{s}");
        }
        for (s, part) in [
            ("INSERT INTO t VALUES (1, {d '2024-01-01'})", "{"),
            ("DELETE t FROM {oj t LEFT OUTER JOIN u ON t.id = u.id}", "{"),
            ("UPDATE t SET v = \\N WHERE id = 1", "\\"),
            ("UPDATE t SET v = :v WHERE id = 1", ":v"),
            ("UPDATE t SET v = 1 WHERE `x`y = 1", "`x`y"),
            ("UPDATE t SET v = 1 WHERE x`y` = 1", "x`y`"),
            ("UPDATE t SET v = 1 WHERE id = .5e", ".5e"),
            ("UPDATE t SET v = N\"y\"", "N\"y\""),
            ("UPDATE t SET v = [1]", "["),
        ] {
            match dry_run_names(s, "d") {
                Err(why) => assert!(why.contains(part), "{s}: {why}"),
                Ok(r) => panic!("{s}: read as {r:?}"),
            }
        }
        for s in [
            "INSERT INTO inn VALUES (5, 0)",
            "INSERT IGNORE INTO inn SET id = 8, v = 3",
            "INSERT INTO inn SELECT id + 100, v FROM inn WHERE id < 3",
            "UPDATE inn SET v = CASE WHEN id % 2 = 0 THEN 1 ELSE 0 END ORDER BY id LIMIT 1",
            "UPDATE inn SET v = (v | 4) & ~1 ^ 2 WHERE id <=> 1 AND NOT (id != 2) AND id <> 3 AND id >= 0 AND !(id = 5) && id < 9 || id > 10",
            "UPDATE inn SET v = v << 1 >> 1, v = v DIV 2, v = v MOD 3 WHERE id IN (1, 2) OR id BETWEEN 3 AND 4",
            "UPDATE inn JOIN inn2 ON inn.id = inn2.id SET inn.v = 1, `inn2`.`s` = 'b'",
            "UPDATE inn /* c */ SET v = 1 -- c\nWHERE id = 1 # c\n AND v = 1",
            "DELETE inn FROM inn JOIN inn2 ON inn.id = inn2.id WHERE inn2.id = 99",
            "INSERT INTO inn2 VALUES (6, DATE '2024-01-01' + INTERVAL 1 DAY, _utf8mb4'x', X'0F', x'0f', b'01', 0b01, 0x1F, N'y')",
            "UPDATE inn SET v = 1e3 - 1.5 + .5 - 2E-3 WHERE id = 1",
            "UPDATE j SET doc = JSON_SET(doc, '$.b', 1) WHERE doc->>'$.a' = '1' AND doc->'$.a' = 1",
            "UPDATE t SET @x := 1, v = @x + @@session.sql_auto_is_null",
            "UPDATE 1log SET v = 1 WHERE $id = 1 AND t.1e5 = 2",
            "INSERT INTO inn VALUES (12, 0) RETURNING id",
        ] {
            assert!(dry_run_names(s, "d").is_ok(), "{s}: {:?}", dry_run_names(s, "d"));
        }
    }

    /// `information_schema.VIEWS` writes a definition's strings with backslash escapes,
    /// whatever the sql_mode: read that way first, then also the other quote readings that read.
    #[test]
    fn definitions_read_as_the_server_writes_them() {
        let names = |d: &str| -> Option<HashSet<String>> {
            mysql_definition_readings(d).map(|all| all.iter().flatten().filter_map(Token::name).collect())
        };
        let d = r"select concat('a\'',`db`.`t`.`secret`,'\'b') AS `s` from `db`.`t`";
        let all = mysql_definition_readings(d).unwrap();
        assert!(all[0].iter().filter_map(Token::name).any(|n| n == "secret"), "the server's reading first");
        // One `\'` (a quote left open when backslashes don't escape): reads.
        assert!(names(r"select concat('Owner\'s: ',`db`.`t`.`bio`) AS `label` from `db`.`t`").unwrap().contains("bio"));
        assert!(names(r"select 'a\\' AS `x`,`db`.`t`.`secret` AS `y` from `db`.`t`").unwrap().contains("secret"));
        // The server's own reading doesn't read: not read at all.
        assert!(mysql_definition_readings("select 'open").is_none());
        // A value next to a marked column, with the quotes the server writes.
        let sens = SensitiveSet::new(&[Sensitive { database: None, schema: None, table: "t".into(), name: "secret".into() }]);
        assert_eq!(definition_with_value(r"select `db`.`t`.`id` AS `id` from `db`.`t` where (`db`.`t`.`secret` <> 'it\'s')", "db", &sens), Some(Some("secret".into())));
        assert_eq!(definition_with_value(r"select concat('Owner\'s: ',`db`.`t`.`bio`) AS `label` from `db`.`t`", "db", &sens), None);
    }

    #[test]
    fn unseen_view_columns() {
        let col = |schema: &str, ty: &str, chars: u64, binary: bool| crate::drivers::PreparedColumn {
            name: "c".into(),
            schema: schema.into(),
            org_table: "v".into(),
            org_name: "c".into(),
            type_name: ty.into(),
            chars,
            binary,
        };
        // Where the server says where a column comes from (5.x, MariaDB).
        assert!(!unseen_hidden(&col("shop", "BLOB", 65_535, false), true));
        assert!(!unseen_hidden(&col("shop", "VAR_STRING", 40, false), true));
        assert!(unseen_hidden(&col("information_schema", "VAR_STRING", 32, false), true));
        assert!(unseen_hidden(&col("performance_schema", "BLOB", 1 << 30, false), true));
        assert!(unseen_hidden(&col("MySQL", "STRING", 64, false), true));
        assert!(unseen_hidden(&col("", "VAR_STRING", 8, false), true));
        assert!(!unseen_hidden(&col("information_schema", "LONGLONG", 21, false), true));
        assert!(!unseen_hidden(&col("", "DATETIME", 19, false), true));
        // MySQL 8.0 and later: the view's own database for every column.
        assert!(!unseen_hidden(&col("shop", "VAR_STRING", 1023, false), false));
        assert!(unseen_hidden(&col("shop", "VAR_STRING", 1024, false), false));
        assert!(!unseen_hidden(&col("shop", "STRING", 1, false), false));
        assert!(unseen_hidden(&col("shop", "VAR_STRING", 16, true), false));
        assert!(unseen_hidden(&col("shop", "BLOB", 65_535, false), false));
        assert!(unseen_hidden(&col("shop", "JSON", 1 << 30, true), false));
        assert!(unseen_hidden(&col("shop", "GEOMETRY", 0, true), false));
        assert!(unseen_hidden(&col("", "VAR_STRING", 8, false), false));
        assert!(!unseen_hidden(&col("", "NEWDECIMAL", 10, false), false));
        assert!(!unseen_hidden(&col("shop", "TIMESTAMP", 19, false), false));
        // Short system columns with statement text, row values or passwords: by name.
        for name in ["trx_query", "MESSAGE_TEXT", "word", "Password", "INFO", "trx_last_foreign_key_error"] {
            let c = crate::drivers::PreparedColumn { name: name.into(), org_name: name.into(), ..col("shop", "VAR_STRING", 341, false) };
            assert!(unseen_hidden(&c, false), "{name}");
            assert!(!unseen_hidden(&c, true), "{name}: a table's own column where origins are told");
        }
    }

    #[test]
    fn like_escapes_wildcards() {
        assert_eq!(like("a_b%"), "%a\\_b\\%%");
    }
}
