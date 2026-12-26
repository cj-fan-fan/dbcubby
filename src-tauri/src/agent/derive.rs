//! Other copies of sensitive values the database keeps (since 1.7.0).
//!
//! The owner marks columns; the same values also live in:
//! - PostgreSQL partitions and inheritance children of a marked table (any depth): a query on
//!   the child reads them, and the database checks only the child's privileges;
//! - generated columns computed from a sensitive column (PostgreSQL `pg_attrdef` / `pg_depend`,
//!   MySQL `GENERATION_EXPRESSION`, SQLite the table's `CREATE` statement), any depth;
//! - SQLite full-text indexes (FTS3/4/5) over them: the index (`MATCH`, prefix queries) and its
//!   shadow tables hold the words.
//!
//! [`Derived`] lists them, worked out from the database each time it is needed (cached for a
//! few seconds). The derived columns count as sensitive everywhere a marked one does: the
//! statement rules, the SQLite authorizer (reads come back NULL) and the dedicated account's
//! column grants. FTS tables over sensitive data are refused outright (statement rules and
//! authorizer), shadow tables and `MATCH` included; SQLite indexes on sensitive columns may
//! not be named in `INDEXED BY` (it would give their order).

use std::collections::{HashMap, HashSet};

use serde::Serialize;

use super::access::Sensitive;
use super::guard::sql::{lex, Backslash, Dialect, Tok, Token};
use super::sensitive::SensitiveSet;
use crate::drivers::{DbKind, RelationalConnection};
use crate::error::{DbError, DbResult};

/// One column that holds sensitive values without being marked.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DerivedColumn {
    pub item: Sensitive,
    /// Why, for the settings page ("由敏感列 email 计算的生成列").
    pub reason: String,
    /// A generated column computed from a sensitive one (not a partition's copy).
    pub generated: bool,
}

/// A table agents may not read at all (SQLite FTS over sensitive data and its shadow tables).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BlockedTable {
    pub name: String,
    pub reason: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Derived {
    pub columns: Vec<DerivedColumn>,
    pub blocked: Vec<BlockedTable>,
    /// SQLite: indexes covering a sensitive column (lower case).
    pub indexes: Vec<String>,
}

impl Derived {
    pub fn is_empty(&self) -> bool {
        self.columns.is_empty() && self.blocked.is_empty() && self.indexes.is_empty()
    }

    /// The marks plus the derived columns.
    pub fn expand(&self, marks: &[Sensitive]) -> Vec<Sensitive> {
        let mut v = marks.to_vec();
        for c in &self.columns {
            if !v.contains(&c.item) {
                v.push(c.item.clone());
            }
        }
        v
    }

    pub fn blocked_names(&self) -> Vec<String> {
        let mut v: Vec<String> = self.blocked.iter().map(|b| b.name.to_lowercase()).collect();
        v.sort();
        v.dedup();
        v
    }
}

fn lower(s: &str) -> String {
    s.to_lowercase()
}

fn json_param(v: &impl Serialize) -> crate::edit::Param {
    crate::edit::Param::Text(serde_json::to_string(v).unwrap_or_else(|_| "[]".into()))
}

async fn rows(
    rel: &dyn RelationalConnection,
    sql: &str,
    params: Vec<crate::edit::Param>,
) -> DbResult<Vec<Vec<String>>> {
    // Every row or an error: what didn't come back would go unmarked.
    let r = super::sqltools::meta_all(rel, sql, params, 1_000_000).await?;
    Ok(r.rows
        .iter()
        .map(|row| {
            row.iter()
                .map(|c| super::sqltools::text(c).unwrap_or_default())
                .collect()
        })
        .collect())
}

/// What `marks` (the owner's) imply in database `db`. SQLite goes through [`sqlite`].
pub async fn sql(
    kind: DbKind,
    rel: &dyn RelationalConnection,
    db: &str,
    marks: &[Sensitive],
) -> DbResult<Derived> {
    let marks: Vec<&Sensitive> = marks
        .iter()
        .filter(|m| {
            !m.table.is_empty()
                && m.database
                    .as_deref()
                    .is_none_or(|d| d.eq_ignore_ascii_case(db))
        })
        .collect();
    if marks.is_empty() {
        return Ok(Derived::default());
    }
    match kind {
        DbKind::Postgres => postgres(rel, db, &marks).await,
        DbKind::Mysql => mysql(rel, db, &marks).await,
        _ => Ok(Derived::default()),
    }
}

/// MySQL / MariaDB: what `marks` imply in each of `dbs` and in each database whose name differs
/// from one of theirs only in case (another database where the server tells them apart: each
/// is worked out by its own name). One connection reads every database the account may, so a
/// mark counts wherever its database is read, not only in the call's.
pub async fn mysql_in(
    rel: &dyn RelationalConnection,
    dbs: &[String],
    marks: &[Sensitive],
) -> DbResult<Derived> {
    let mut all = dbs.to_vec();
    let mut want: Vec<String> = dbs.iter().map(|d| lower(d)).collect();
    want.sort();
    want.dedup();
    if !want.is_empty() {
        let list = vec!["?"; want.len()].join(", ");
        let found = rows(
            rel,
            &format!("SELECT SCHEMA_NAME FROM information_schema.SCHEMATA WHERE lower(SCHEMA_NAME) IN ({list})"),
            want.into_iter().map(crate::edit::Param::Text).collect(),
        )
        .await?;
        all.extend(found.into_iter().filter_map(|r| r.into_iter().next()));
    }
    mysql_each(rel, &all, marks).await
}

/// MySQL / MariaDB: what `marks` imply in each of `dbs` (names as the server has them), each
/// database once.
pub(crate) async fn mysql_each(
    rel: &dyn RelationalConnection,
    dbs: &[String],
    marks: &[Sensitive],
) -> DbResult<Derived> {
    let mut out = Derived::default();
    let mut seen = HashSet::new();
    for d in dbs {
        if !seen.insert(d.as_str()) {
            continue;
        }
        for c in sql(DbKind::Mysql, rel, d, marks).await?.columns {
            if !out.columns.contains(&c) {
                out.columns.push(c);
            }
        }
    }
    Ok(out)
}

/// `db` and the databases `marks` name: where what they imply is worked out ahead of a call
/// (marks without a database also count in other databases a statement reads, see
/// `sqltools::mysql_elsewhere`).
pub fn marked_databases(db: &str, marks: &[Sensitive]) -> Vec<String> {
    let mut v = vec![db.to_owned()];
    for m in marks {
        if let Some(d) = &m.database {
            // By the name as written: one in another case may be another database.
            if !v.contains(d) {
                v.push(d.clone());
            }
        }
    }
    v
}

/// PostgreSQL: children (`pg_inherits`, partitions and inheritance, any depth) and generated
/// columns (`pg_attrdef` and its `pg_depend` entries), until nothing new turns up.
async fn postgres(
    rel: &dyn RelationalConnection,
    db: &str,
    marks: &[&Sensitive],
) -> DbResult<Derived> {
    #[derive(Serialize)]
    struct Mark<'a> {
        s: Option<&'a str>,
        t: &'a str,
        c: &'a str,
    }
    let m: Vec<Mark> = marks
        .iter()
        .map(|x| Mark {
            s: x.schema.as_deref(),
            t: &x.table,
            c: &x.name,
        })
        .collect();
    // (oid, schema, table, column)
    let start = rows(
        rel,
        "SELECT c.oid::bigint::text, n.nspname, c.relname, a.attname \
         FROM json_to_recordset($1::json) AS m(s text, t text, c text) \
         JOIN pg_class c ON lower(c.relname) = lower(m.t) AND c.relkind IN ('r', 'p', 'f', 'm') \
         JOIN pg_namespace n ON n.oid = c.relnamespace AND (m.s IS NULL OR lower(n.nspname) = lower(m.s)) \
         JOIN pg_attribute a ON a.attrelid = c.oid AND a.attnum > 0 AND NOT a.attisdropped AND lower(a.attname) = lower(m.c)",
        vec![json_param(&m)],
    )
    .await?;
    #[derive(Serialize, Clone, PartialEq, Eq, Hash)]
    struct Col {
        o: i64,
        c: String,
    }
    let mut seen: HashSet<Col> = HashSet::new();
    let mut names: HashMap<Col, (String, String)> = HashMap::new();
    let mut frontier: Vec<Col> = Vec::new();
    for r in start {
        let col = Col {
            o: r[0].parse().unwrap_or(0),
            c: r[3].clone(),
        };
        names.insert(col.clone(), (r[1].clone(), r[2].clone()));
        if seen.insert(col.clone()) {
            frontier.push(col);
        }
    }
    let mut out = Derived::default();
    // To the end: every column is looked at once (`seen`), so this stops.
    while !frontier.is_empty() {
        let found = rows(
            rel,
            "SELECT i.inhrelid::bigint::text, n.nspname, c.relname, f.c, 'p', pn.nspname, pc.relname \
             FROM json_to_recordset($1::json) AS f(o bigint, c text) \
             JOIN pg_inherits i ON i.inhparent = f.o::oid \
             JOIN pg_class c ON c.oid = i.inhrelid JOIN pg_namespace n ON n.oid = c.relnamespace \
             JOIN pg_class pc ON pc.oid = i.inhparent JOIN pg_namespace pn ON pn.oid = pc.relnamespace \
             UNION ALL \
             SELECT ad.adrelid::bigint::text, n.nspname, c.relname, ga.attname, 'g', f.c, '' \
             FROM json_to_recordset($1::json) AS f(o bigint, c text) \
             JOIN pg_attribute ra ON ra.attrelid = f.o::oid AND ra.attname = f.c \
             JOIN pg_depend d ON d.classid = 'pg_attrdef'::regclass AND d.refclassid = 'pg_class'::regclass \
               AND d.refobjid = ra.attrelid AND d.refobjsubid = ra.attnum \
             JOIN pg_attrdef ad ON ad.oid = d.objid \
             JOIN pg_attribute ga ON ga.attrelid = ad.adrelid AND ga.attnum = ad.adnum AND ga.attgenerated <> '' \
             JOIN pg_class c ON c.oid = ad.adrelid JOIN pg_namespace n ON n.oid = c.relnamespace",
            vec![json_param(&frontier)],
        )
        .await?;
        frontier = Vec::new();
        for r in found {
            let col = Col {
                o: r[0].parse().unwrap_or(0),
                c: r[3].clone(),
            };
            if !seen.insert(col.clone()) {
                continue;
            }
            let generated = r[4] != "p";
            let reason = if !generated {
                tr!(AGENT_PARTITION_CHILD_TABLE_SCHEMA_TABLE, schema = r[5], table = r[6])
            } else {
                tr!(
                    AGENT_GENERATED_COLUMN_COMPUTED_SENSITIVE_COLUMN_SOURCE,
                    source = r[5]
                )
            };
            out.columns.push(DerivedColumn {
                item: Sensitive {
                    database: Some(db.to_owned()),
                    schema: Some(r[1].clone()),
                    table: r[2].clone(),
                    name: r[3].clone(),
                },
                reason,
                generated,
            });
            names.insert(col.clone(), (r[1].clone(), r[2].clone()));
            frontier.push(col);
        }
    }
    Ok(out)
}

/// The column names an expression reads (lower case); MySQL / MariaDB as the server writes it
/// ([`mysql_expression_readings`]). One that doesn't read: every word in it (more than it
/// reads, never fewer).
fn expr_names(expr: &str, dialect: Dialect) -> HashSet<String> {
    let readings = match dialect {
        Dialect::Mysql => mysql_expression_readings(expr),
        _ => lex(expr, dialect, Backslash::Literal).ok().map(|t| vec![t]),
    };
    match readings {
        Some(all) => all.iter().flatten().filter_map(Token::name).collect(),
        None => expr
            .split(|c: char| !(c.is_alphanumeric() || c == '_' || c == '$'))
            .filter(|w| !w.is_empty())
            .map(str::to_lowercase)
            .collect(),
    }
}

/// MySQL / MariaDB: the tokens of a generated column's expression as the server writes it in
/// `information_schema.COLUMNS.GENERATION_EXPRESSION`, whatever the sql_mode it was made
/// under: strings with backslash escapes (MySQL 5.7, MariaDB), or that text escaped once more
/// (MySQL 8 and later: `_utf8mb4\'it\\\'s\'`). Escaped once more, a string never closes
/// under backslash escapes, so whichever of the two reads is the server's. Then the other
/// quote readings of it that read ([`super::sqltools::mysql_definition_readings`]). `None`:
/// neither reads.
fn mysql_expression_readings(expr: &str) -> Option<Vec<Vec<Token>>> {
    if lex(expr, Dialect::Mysql, Backslash::Escapes).is_ok() {
        return super::sqltools::mysql_definition_readings(expr);
    }
    let mut once = String::with_capacity(expr.len());
    let mut chars = expr.chars();
    while let Some(c) = chars.next() {
        once.push(if c == '\\' { chars.next().unwrap_or(c) } else { c });
    }
    super::sqltools::mysql_definition_readings(&once)
}

/// Generated columns whose expression (`table`, `column`, expression) reads a sensitive
/// column of the same table, until nothing new turns up.
fn generated(
    gen: &[(String, String, String)],
    dialect: Dialect,
    is_sensitive: &dyn Fn(&str, &str) -> bool,
    found: &mut Vec<(String, String, String)>,
) {
    let mut extra: HashSet<(String, String)> = HashSet::new();
    // Until nothing changes (each round marks at least one more, or it stops).
    for _ in 0..=gen.len() {
        let mut changed = false;
        for (t, c, expr) in gen {
            let key = (lower(t), lower(c));
            if extra.contains(&key) || is_sensitive(t, c) {
                continue;
            }
            let by = expr_names(expr, dialect)
                .into_iter()
                .find(|n| is_sensitive(t, n) || extra.contains(&(lower(t), n.clone())));
            if let Some(by) = by {
                extra.insert(key);
                found.push((t.clone(), c.clone(), by));
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
}

/// MySQL: generated columns (`information_schema.COLUMNS.GENERATION_EXPRESSION`).
async fn mysql(
    rel: &dyn RelationalConnection,
    db: &str,
    marks: &[&Sensitive],
) -> DbResult<Derived> {
    let gen: Vec<(String, String, String)> = rows(
        rel,
        "SELECT TABLE_NAME, COLUMN_NAME, GENERATION_EXPRESSION FROM information_schema.COLUMNS \
         WHERE TABLE_SCHEMA = ? AND GENERATION_EXPRESSION IS NOT NULL AND GENERATION_EXPRESSION <> ''",
        vec![crate::edit::Param::Text(db.to_owned())],
    )
    .await?
    .into_iter()
    .map(|r| (r[0].clone(), r[1].clone(), r[2].clone()))
    .collect();
    let owned: Vec<Sensitive> = marks.iter().map(|m| (*m).clone()).collect();
    let set = SensitiveSet::new(&owned);
    let mut found = Vec::new();
    generated(
        &gen,
        Dialect::Mysql,
        &|t, c| set.column(Some(db), None, t, c),
        &mut found,
    );
    Ok(Derived {
        columns: found
            .into_iter()
            .map(|(t, c, by)| DerivedColumn {
                item: Sensitive {
                    database: Some(db.to_owned()),
                    schema: None,
                    table: t,
                    name: c,
                },
                reason: tr!(AGENT_GENERATED_COLUMN_COMPUTED_SENSITIVE_COLUMN, by),
                generated: true,
            })
            .collect(),
        ..Default::default()
    })
}

/// The items of a parenthesised list (`CREATE TABLE t (…)`, `fts5(…)`): token ranges split
/// at top-level commas, starting after the first `(` at or after `from`.
fn paren_items(tokens: &[Token], from: usize) -> Vec<(usize, usize)> {
    let Some(open) = (from..tokens.len()).find(|&i| tokens[i].is_punct("(")) else {
        return vec![];
    };
    let mut items = Vec::new();
    let mut depth = 0i32;
    let mut start = open + 1;
    for (i, t) in tokens.iter().enumerate().skip(open + 1) {
        if t.is_punct("(") {
            depth += 1;
        } else if t.is_punct(")") {
            if depth == 0 {
                if start < i {
                    items.push((start, i));
                }
                break;
            }
            depth -= 1;
        } else if t.is_punct(",") && depth == 0 {
            items.push((start, i));
            start = i + 1;
        }
    }
    items
}

/// A string literal's or name's text as written (`'users'`, `"users"`, `users`).
fn literal_text(src: &str, t: &Token) -> String {
    let raw = src.get(t.start..t.end).unwrap_or_default();
    match &t.tok {
        Tok::Quoted(q) => q.clone(),
        Tok::Str => raw
            .trim_matches(|c| c == '\'' || c == '"')
            .replace("''", "'"),
        _ => raw.to_owned(),
    }
}

const FTS_SHADOW: &[&str] = &[
    "data", "idx", "content", "docsize", "config", "segments", "segdir", "stat",
];

/// SQLite, from `sqlite_master` and `PRAGMA table_xinfo` / `index_xinfo`: generated columns,
/// FTS tables over sensitive data (with their shadow tables), indexes on sensitive columns.
pub fn sqlite(conn: &rusqlite::Connection, marks: &[Sensitive]) -> DbResult<Derived> {
    let map = |e: rusqlite::Error| DbError::query(e.to_string());
    if marks.iter().all(|m| m.table.is_empty()) {
        return Ok(Derived::default());
    }
    let mut stmt = conn
        .prepare("SELECT type, name, tbl_name, coalesce(sql, '') FROM sqlite_master")
        .map_err(map)?;
    let master: Vec<(String, String, String, String)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .map_err(map)?
        .collect::<Result<_, _>>()
        .map_err(map)?;
    // Generated columns: `PRAGMA table_xinfo` says which (hidden 2 / 3), the CREATE statement
    // has the expression (`name … AS (expr)`).
    let mut gen: Vec<(String, String, String)> = Vec::new();
    for (ty, name, _, sql) in &master {
        if ty != "table" || sql.is_empty() {
            continue;
        }
        let mut x = conn
            .prepare("SELECT name, hidden FROM pragma_table_xinfo(?1)")
            .map_err(map)?;
        let generated_cols: HashSet<String> = x
            .query_map([name], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
            })
            .map_err(map)?
            .filter_map(Result::ok)
            .filter(|(_, h)| *h == 2 || *h == 3)
            .map(|(n, _)| lower(&n))
            .collect();
        if generated_cols.is_empty() {
            continue;
        }
        let Ok(tokens) = lex(sql, Dialect::Sqlite, Backslash::Literal) else {
            // Which expression is whose can't be told: each generated column is taken to read
            // every column the statement names.
            for col in &generated_cols {
                gen.push((name.clone(), col.clone(), sql.clone()));
            }
            continue;
        };
        for (s, e) in paren_items(&tokens, 0) {
            let Some(col) = tokens[s].name().filter(|n| generated_cols.contains(n)) else {
                continue;
            };
            let Some(as_at) = (s + 1..e).find(|&i| {
                tokens[i].is_word("AS") && tokens.get(i + 1).is_some_and(|t| t.is_punct("("))
            }) else {
                continue;
            };
            let from = tokens[as_at + 1].start;
            let to = tokens[e - 1].end;
            gen.push((
                name.clone(),
                col,
                sql.get(from..to).unwrap_or_default().to_owned(),
            ));
        }
    }
    let set = SensitiveSet::new(marks);
    let mut found = Vec::new();
    generated(
        &gen,
        Dialect::Sqlite,
        &|t, c| set.column(None, None, t, c),
        &mut found,
    );
    let mut out = Derived {
        columns: found
            .into_iter()
            .map(|(t, c, by)| DerivedColumn {
                item: Sensitive {
                    database: None,
                    schema: None,
                    table: t,
                    name: c,
                },
                reason: tr!(AGENT_GENERATED_COLUMN_COMPUTED_SENSITIVE_COLUMN, by),
                generated: true,
            })
            .collect(),
        ..Default::default()
    };
    let all = SensitiveSet::new(&out.expand(marks));
    let names = all.names(None);
    let tables = all.tables(None);
    // FTS tables whose external content is a table with sensitive columns, or with a column
    // named like a sensitive one (the same-name rule).
    for (ty, name, _, sql) in &master {
        if ty != "table" || !sql.to_ascii_lowercase().contains("virtual") {
            continue;
        }
        let Ok(tokens) = lex(sql, Dialect::Sqlite, Backslash::Literal) else {
            // A full-text table whose definition doesn't read: where its content comes from
            // can't be told.
            if sql.to_ascii_lowercase().contains("fts") {
                out.blocked.push(BlockedTable { name: name.clone(), reason: trs!(AGENT_FULL_TEXT_INDEX_UNREADABLE).to_owned() });
            }
            continue;
        };
        let Some(using) = tokens.iter().position(|t| t.is_word("USING")) else {
            continue;
        };
        let module = tokens
            .get(using + 1)
            .and_then(Token::name)
            .unwrap_or_default();
        if !module.starts_with("fts") {
            continue;
        }
        let mut why = None;
        for (s, e) in paren_items(&tokens, using + 1) {
            let eq = (s..e).find(|&i| tokens[i].is_punct("="));
            match eq {
                Some(eq) => {
                    let opt = tokens[s].name().unwrap_or_default();
                    if opt == "content" {
                        if let Some(v) = tokens.get(eq + 1).filter(|_| eq + 1 < e) {
                            let target = lower(&literal_text(sql, v));
                            if tables.contains(&target) {
                                why = Some(tr!(AGENT_FULL_TEXT_INDEX_CONTENT_COMES, target));
                            }
                        }
                    }
                }
                None => {
                    if let Some(col) = tokens[s].name().filter(|c| names.contains(c)) {
                        why.get_or_insert(tr!(AGENT_FULL_TEXT_INDEX_HAS_COLUMN, col));
                    }
                }
            }
        }
        let Some(why) = why else { continue };
        out.blocked.push(BlockedTable {
            name: name.clone(),
            reason: why.clone(),
        });
        for (ty2, other, _, _) in &master {
            if ty2 != "table" {
                continue;
            }
            if let Some(suffix) = lower(other).strip_prefix(&format!("{}_", lower(name))) {
                if FTS_SHADOW.contains(&suffix) {
                    out.blocked.push(BlockedTable {
                        name: other.clone(),
                        reason: tr!(AGENT_INTERNAL_TABLE_FULL_TEXT_INDEX, name),
                    });
                }
            }
        }
    }
    // Indexes on sensitive columns (or expressions reading them).
    for (ty, name, table, sql) in &master {
        if ty != "index" || !tables.contains(&lower(table)) {
            continue;
        }
        let mut x = conn
            .prepare("SELECT cid, name FROM pragma_index_xinfo(?1) WHERE key = 1")
            .map_err(map)?;
        let cols: Vec<(i64, Option<String>)> = x
            .query_map([name], |r| Ok((r.get(0)?, r.get(1)?)))
            .map_err(map)?
            .filter_map(Result::ok)
            .collect();
        let direct = cols.iter().any(|(_, c)| {
            c.as_deref()
                .is_some_and(|c| all.column(None, None, table, c))
        });
        let expr = cols.iter().any(|(cid, _)| *cid == -2)
            && expr_names(sql, Dialect::Sqlite)
                .iter()
                .any(|n| names.contains(n));
        if direct || expr {
            out.indexes.push(lower(name));
        }
    }
    Ok(out)
}

/// SQLite: [`sqlite`] on a read-only handle of the file (no authorizer, catalog only).
pub async fn sqlite_file(path: &str, marks: &[Sensitive]) -> DbResult<Derived> {
    let path = path.to_owned();
    let marks = marks.to_vec();
    crate::i18n::spawn_blocking(move || {
        let flags =
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let conn = crate::drivers::sqlite::open_connection(std::path::Path::new(&path), flags).map_err(|e| {
            DbError::connection(tr!(AGENT_CANT_OPEN_DATABASE_FILE_PATH, path))
                .with_detail(e.to_string())
        })?;
        sqlite(&conn, &marks)
    })
    .await?
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mark(t: &str, c: &str) -> Sensitive {
        Sensitive {
            database: None,
            schema: None,
            table: t.into(),
            name: c.into(),
        }
    }

    #[test]
    fn sqlite_copies() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE users(id INTEGER PRIMARY KEY, name TEXT, email TEXT,
               email_lc TEXT GENERATED ALWAYS AS (lower(email)) VIRTUAL,
               domain TEXT AS (substr(email_lc, instr(email_lc, '@') + 1)) STORED,
               name_lc TEXT AS (lower(name)));
             CREATE INDEX users_email ON users(email);
             CREATE INDEX users_name ON users(name);
             CREATE INDEX users_lower ON users(lower(email));
             CREATE VIRTUAL TABLE users_fts USING fts5(email, content='users', content_rowid='id');
             CREATE VIRTUAL TABLE notes_fts USING fts5(body);
             CREATE VIRTUAL TABLE copy_fts USING fts4(email, tokenize=simple);
             CREATE VIRTUAL TABLE names_fts USING fts5(name, content=\"users\");",
        )
        .unwrap();
        let d = sqlite(&conn, &[mark("users", "email")]).unwrap();
        let cols: Vec<String> = d
            .columns
            .iter()
            .map(|c| format!("{}.{}", c.item.table, c.item.name))
            .collect();
        assert_eq!(cols, ["users.email_lc", "users.domain"], "{d:?}");
        let blocked = d.blocked_names();
        for b in [
            "users_fts",
            "users_fts_data",
            "users_fts_idx",
            "users_fts_docsize",
            "users_fts_config",
            "copy_fts",
            "copy_fts_content",
            "names_fts",
        ] {
            assert!(blocked.contains(&b.to_owned()), "{b}: {blocked:?}");
        }
        assert!(
            !blocked.iter().any(|b| b.starts_with("notes_fts")),
            "{blocked:?}"
        );
        assert_eq!(d.indexes, ["users_email", "users_lower"]);
        assert_eq!(sqlite(&conn, &[]).unwrap(), Derived::default());
    }

    /// MySQL / MariaDB write a generated column's strings with backslash escapes (MySQL 8 then
    /// escapes the whole expression once more): a column between two strings with `\'` is
    /// read, whatever the sql_mode the column was made under.
    #[test]
    fn mysql_generation_expressions_as_the_server_writes_them() {
        for e in [
            // MySQL 5.7, MariaDB.
            r"concat('it\'s ',`secret`,' ok\'')",
            r"concat('a\\',`secret`,'it\'s')",
            // MySQL 8 and later.
            r"concat(_utf8mb4\'it\\\'s \',`secret`,_utf8mb4\' ok\\\'\')",
            r"concat(_latin1\'a\\\'\',`secret`,_latin1\'\\\'b\')",
        ] {
            assert!(expr_names(e, Dialect::Mysql).contains("secret"), "{e}");
        }
        // Without strings, and on PostgreSQL / SQLite, as before.
        assert_eq!(expr_names("(`a` + `b`)", Dialect::Mysql), HashSet::from(["a".to_owned(), "b".to_owned()]));
        assert!(expr_names("lower(email)", Dialect::Sqlite).contains("email"));
    }

    /// A definition SQLite takes and the statement lexer doesn't (a name with a no-break space):
    /// up to 1.18.0 its generated columns and full-text tables were passed over.
    #[test]
    fn sqlite_definitions_that_dont_lex() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE users(id INTEGER PRIMARY KEY, email TEXT, lc\u{a0}x TEXT AS (lower(email)), name TEXT);
             CREATE VIRTUAL TABLE f\u{a0}ts USING fts5(email);",
        )
        .unwrap();
        let d = sqlite(&conn, &[mark("users", "email")]).unwrap();
        let cols: Vec<String> = d.columns.iter().map(|c| format!("{}.{}", c.item.table, c.item.name)).collect();
        assert_eq!(cols, ["users.lc\u{a0}x"], "{d:?}");
        assert!(d.blocked_names().contains(&"f\u{a0}ts".to_owned()), "{d:?}");
    }

    /// A chain of generated columns longer than 16, listed last to first (each round finds one
    /// more), and an expression that doesn't lex: every column of the chain is found.
    #[test]
    fn generated_chains_to_the_end() {
        let mut gen: Vec<(String, String, String)> = (1..=20).rev().map(|i| ("t".to_owned(), format!("c{i}"), format!("concat(`c{}`, 'x')", i - 1))).collect();
        gen.push(("t".to_owned(), "c0".to_owned(), "lower(`a`)".to_owned()));
        gen.push(("t".to_owned(), "odd".to_owned(), "concat(`a`, '\\".to_owned()));
        let mut found = Vec::new();
        generated(&gen, Dialect::Mysql, &|t, c| t == "t" && c == "a", &mut found);
        let mut names: Vec<String> = found.iter().map(|(_, c, _)| c.clone()).collect();
        names.sort();
        let mut want: Vec<String> = (0..=20).map(|i| format!("c{i}")).chain(["odd".to_owned()]).collect();
        want.sort();
        assert_eq!(names, want);
    }

    #[test]
    fn generated_chains() {
        let gen = vec![
            ("t".to_owned(), "b".to_owned(), "lower(`a`)".to_owned()),
            (
                "t".to_owned(),
                "c".to_owned(),
                "concat(`b`, 'x')".to_owned(),
            ),
            ("t".to_owned(), "d".to_owned(), "`id` + 1".to_owned()),
            ("u".to_owned(), "e".to_owned(), "lower(`a`)".to_owned()),
        ];
        let mut found = Vec::new();
        generated(
            &gen,
            Dialect::Mysql,
            &|t, c| t == "t" && c == "a",
            &mut found,
        );
        assert_eq!(
            found,
            [
                ("t".into(), "b".into(), "a".into()),
                ("t".into(), "c".into(), "b".into())
            ]
        );
    }
}
