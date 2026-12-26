//! Reading a table's structure into a [`TableDesign`], its size, and what the designer's
//! dropdowns offer ([`Catalog`]). Ids are given here (`c1`, `i1`…) and stay with the items
//! while the user edits them.

use serde::Serialize;

use super::model::*;
use super::sqlite_parse;
use super::types;
use crate::drivers::{DbKind, RelationalConnection, TableRef};
use crate::error::{DbError, DbResult};
use crate::transfer::dump::{get, query};
use crate::transfer::sqlgen::{quote, string_literal};

/// A table as read for the designer.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Loaded {
    pub design: TableDesign,
    pub stats: TableStats,
    /// What the designer shows but cannot change (exclusion constraints…), kept as is.
    pub notes: Vec<String>,
}

type Row = Vec<Option<String>>;

fn truthy(s: &str) -> bool {
    matches!(s, "t" | "true" | "1" | "YES" | "yes" | "TRUE")
}

fn opt(row: &[Option<String>], i: usize) -> Option<String> {
    row.get(i).cloned().flatten().filter(|s| !s.is_empty())
}

fn not_found(t: &TableRef) -> DbError {
    DbError::query(tr!(DESIGN_TABLE_NAME_NOT_FOUND, name = t.name))
        .with_hint(trs!(DESIGN_TABLE_MAY_HAVE_BEEN_DROPPED))
}

pub async fn load(
    conn: &dyn RelationalConnection,
    dialect: DbKind,
    t: &TableRef,
) -> DbResult<Loaded> {
    match dialect {
        DbKind::Postgres => postgres(conn, t).await,
        DbKind::Mysql => mysql(conn, t).await,
        DbKind::Sqlite => sqlite(conn, t).await,
        _ => Err(DbError::unsupported(trs!(
            DESIGN_KIND_DATABASE_HAS_NO_TABLE
        ))),
    }
}

pub async fn catalog(
    conn: &dyn RelationalConnection,
    dialect: DbKind,
    database: &str,
) -> DbResult<Catalog> {
    match dialect {
        DbKind::Postgres => postgres_catalog(conn).await,
        DbKind::Mysql => mysql_catalog(conn, database).await,
        DbKind::Sqlite => sqlite_catalog(conn, database).await,
        _ => Err(DbError::unsupported(trs!(
            DESIGN_KIND_DATABASE_HAS_NO_TABLE
        ))),
    }
}

// ---------------------------------------------------------------------------------------
// PostgreSQL
// ---------------------------------------------------------------------------------------

/// `'abc'::character varying` → `abc`; numbers and booleans as they are; anything else is an
/// expression.
fn pg_default(expr: &str) -> DefaultValue {
    let e = expr.trim();
    if let Some(rest) = e.strip_prefix('\'') {
        // 'text'::type, with '' inside the literal.
        let mut value = String::new();
        let mut chars = rest.char_indices().peekable();
        while let Some((i, c)) = chars.next() {
            if c == '\'' {
                if chars.peek().map(|p| p.1) == Some('\'') {
                    value.push('\'');
                    chars.next();
                    continue;
                }
                let tail = &rest[i + 1..];
                if tail.is_empty() || tail.strip_prefix("::").is_some_and(is_type_tail) {
                    return DefaultValue::Value(value);
                }
                return DefaultValue::Expression(e.to_owned());
            }
            value.push(c);
        }
        return DefaultValue::Expression(e.to_owned());
    }
    let bare = e.trim_start_matches('(').trim_end_matches(')');
    let is_num = |s: &str| {
        let s = s.strip_prefix('-').unwrap_or(s);
        !s.is_empty()
            && s.chars().all(|c| c.is_ascii_digit() || c == '.')
            && s.parse::<f64>().is_ok()
    };
    if is_num(e) {
        return DefaultValue::Value(e.to_owned());
    }
    if let Some((n, _)) = bare.split_once("::") {
        if is_num(n) && e.starts_with('(') == e.ends_with(')') {
            return DefaultValue::Value(n.to_owned());
        }
    }
    if e == "true" || e == "false" {
        return DefaultValue::Value(e.to_owned());
    }
    DefaultValue::Expression(e.to_owned())
}

/// `character varying(20)`, `timestamp(3) with time zone`, `"Mood"`, `text[]`: a type name
/// after `::` (no operators).
fn is_type_tail(s: &str) -> bool {
    let mut depth = 0;
    for c in s.chars() {
        match c {
            '(' => depth += 1,
            ')' => depth -= 1,
            '|' | '+' | '-' | '*' | '/' | ':' if depth == 0 => return false,
            _ => {}
        }
    }
    true
}

/// `character varying(20)[]` → (`varchar`, 20, None, array).
fn pg_type(formatted: &str) -> (String, Option<String>, Option<String>, bool) {
    let mut t = formatted.trim();
    let mut array = false;
    while let Some(s) = t.strip_suffix("[]") {
        t = s.trim_end();
        array = true;
    }
    let (name, len, scale) = types::split_args(t);
    (types::pg_alias(&name), len, scale, array)
}

/// Which tables a catalog read covers: one table (the designer) or every table of a
/// PostgreSQL schema / MySQL or SQLite database (the structure comparison).
#[derive(Debug, Clone, Copy)]
pub enum Scope<'a> {
    Table(&'a str),
    All,
}

/// The catalog queries of a PostgreSQL read, each row led by the table's oid. `filter` picks
/// the tables (`c` is their `pg_class` row, `n` its namespace).
pub fn pg_queries(filter: &str, stats: bool) -> [String; 4] {
    let size = if stats {
        "pg_total_relation_size(c.oid)"
    } else {
        "NULL"
    };
    let cond = format!("c.relkind IN ('r', 'p') AND {filter}");
    let join = |on: &str| {
        format!("JOIN pg_class c ON c.oid = {on} JOIN pg_namespace n ON n.oid = c.relnamespace")
    };
    [
        format!(
            "SELECT c.oid, c.relname, obj_description(c.oid, 'pg_class'), c.reltuples::bigint, {size} \
             FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace WHERE {cond} ORDER BY c.relname"
        ),
        format!(
            "SELECT a.attrelid, a.attnum, a.attname, format_type(a.atttypid, a.atttypmod), a.attnotnull, \
             pg_get_expr(ad.adbin, ad.adrelid), coalesce(to_jsonb(a) ->> 'attidentity', ''), \
             coalesce(to_jsonb(a) ->> 'attgenerated', ''), \
             CASE WHEN a.attcollation <> t.typcollation AND a.attcollation <> 0 THEN \
               (SELECT CASE WHEN cn.nspname = 'pg_catalog' THEN co.collname ELSE quote_ident(cn.nspname) || '.' || quote_ident(co.collname) END \
                FROM pg_collation co JOIN pg_namespace cn ON cn.oid = co.collnamespace WHERE co.oid = a.attcollation) END, \
             col_description(a.attrelid, a.attnum), \
             pg_get_serial_sequence(quote_ident(n.nspname) || '.' || quote_ident(c.relname), a.attname) \
             FROM pg_attribute a JOIN pg_type t ON t.oid = a.atttypid \
             LEFT JOIN pg_attrdef ad ON ad.adrelid = a.attrelid AND ad.adnum = a.attnum \
             {} WHERE {cond} AND a.attnum > 0 AND NOT a.attisdropped ORDER BY a.attrelid, a.attnum",
            join("a.attrelid")
        ),
        format!(
            "SELECT k.conrelid, k.conname, k.contype, pg_get_constraintdef(k.oid, true), array_to_string(k.conkey, ','), \
             rn.nspname, r.relname, \
             array_to_string(ARRAY(SELECT ra.attname FROM unnest(k.confkey) WITH ORDINALITY u(num, ord) \
               JOIN pg_attribute ra ON ra.attrelid = k.confrelid AND ra.attnum = u.num ORDER BY u.ord), E'\\x01'), \
             k.confupdtype, k.confdeltype \
             FROM pg_constraint k LEFT JOIN pg_class r ON r.oid = k.confrelid LEFT JOIN pg_namespace rn ON rn.oid = r.relnamespace \
             {} WHERE {cond} AND k.contype IN ('p', 'u', 'c', 'f', 'x') ORDER BY k.conrelid, k.contype, k.conname",
            join("k.conrelid")
        ),
        format!(
            "SELECT i.indrelid, ic.relname, i.indisunique, am.amname, coalesce((to_jsonb(i) ->> 'indnkeyatts')::int, i.indnatts), \
             array_to_string(i.indkey::int2[], ','), array_to_string(i.indoption::int2[], ','), \
             pg_get_expr(i.indpred, i.indrelid), \
             array_to_string(ARRAY(SELECT CASE WHEN o.opcdefault THEN '' ELSE o.opcname END \
               FROM unnest(i.indclass::oid[]) WITH ORDINALITY u(oc, ord) JOIN pg_opclass o ON o.oid = u.oc ORDER BY u.ord), E'\\x01'), \
             array_to_string(ARRAY(SELECT pg_get_indexdef(i.indexrelid, g, true) FROM generate_series(1, i.indnatts) g ORDER BY g), E'\\x01'), \
             obj_description(ic.oid, 'pg_class') \
             FROM pg_index i JOIN pg_class ic ON ic.oid = i.indexrelid JOIN pg_am am ON am.oid = ic.relam \
             {} WHERE {cond} AND NOT EXISTS (SELECT 1 FROM pg_constraint k WHERE k.conindid = i.indexrelid \
               AND k.conrelid = i.indrelid AND k.contype IN ('p', 'u', 'x')) ORDER BY i.indrelid, ic.relname",
            join("i.indrelid")
        ),
    ]
}

/// Rows grouped by their first column (the table), in order; the key column is dropped.
fn group_by_first(rows: Vec<Row>) -> std::collections::HashMap<String, Vec<Row>> {
    let mut out: std::collections::HashMap<String, Vec<Row>> = std::collections::HashMap::new();
    for mut r in rows {
        if r.is_empty() {
            continue;
        }
        let key = r.remove(0).unwrap_or_default();
        out.entry(key).or_default().push(r);
    }
    out
}

/// Builds the tables of a PostgreSQL read from the rows of [`pg_queries`] (in that order).
pub fn pg_build(schema: &str, sets: [Vec<Row>; 4]) -> Vec<Loaded> {
    let [heads, cols, cons, idx] = sets;
    let mut cols = group_by_first(cols);
    let mut cons = group_by_first(cons);
    let mut idx = group_by_first(idx);
    heads
        .into_iter()
        .map(|mut head| {
            let oid = if head.is_empty() {
                String::new()
            } else {
                head.remove(0).unwrap_or_default()
            };
            pg_table(
                schema,
                &head,
                &cols.remove(&oid).unwrap_or_default(),
                &cons.remove(&oid).unwrap_or_default(),
                &idx.remove(&oid).unwrap_or_default(),
            )
        })
        .collect()
}

/// The queries [`load`] asks about a table, in its order.
pub(crate) fn table_sql(kind: DbKind, t: &TableRef) -> Vec<String> {
    match kind {
        DbKind::Postgres => pg_table_sql(t).to_vec(),
        DbKind::Mysql => {
            let [heads, cols, stat, _, fks, checks] = mysql_tables_sql(&t.database, Scope::Table(&t.name));
            vec![MYSQL_FRESH_STATS.to_owned(), heads, cols, stat, fks, checks, mysql_create_sql(t)]
        }
        _ => Vec::new(),
    }
}

fn pg_table_sql(t: &TableRef) -> [String; 4] {
    let d = DbKind::Postgres;
    let (s, n) = (string_literal(d, t.schema.as_deref().unwrap_or("public")), string_literal(d, &t.name));
    pg_queries(&format!("n.nspname = {s} AND c.relname = {n}"), true)
}

async fn postgres(conn: &dyn RelationalConnection, t: &TableRef) -> DbResult<Loaded> {
    let schema = t.schema.clone().unwrap_or_else(|| "public".into());
    let [q0, q1, q2, q3] = pg_table_sql(t);
    let head = query(conn, &q0).await?;
    if head.is_empty() {
        return Err(not_found(t));
    }
    let sets = [
        head,
        query(conn, &q1).await?,
        query(conn, &q2).await?,
        query(conn, &q3).await?,
    ];
    pg_build(&schema, sets)
        .into_iter()
        .next()
        .ok_or_else(|| not_found(t))
}

/// One table from its catalog rows (key columns already dropped): `head` is (name, comment,
/// row estimate, size).
fn pg_table(schema: &str, head: &Row, cols: &[Row], cons: &[Row], idx: &[Row]) -> Loaded {
    let rows = get(head, 2)
        .parse::<i64>()
        .ok()
        .filter(|r| *r >= 0)
        .map(|r| r as u64);
    let stats = TableStats {
        rows,
        exact: false,
        bytes: get(head, 3).parse().ok(),
    };
    let id_of = |attnum: &str| format!("c{attnum}");
    let mut design = TableDesign {
        name: get(head, 0),
        comment: opt(head, 1),
        ..Default::default()
    };
    for r in cols {
        let (data_type, length, scale, array) = pg_type(&get(r, 2));
        let default = opt(r, 4);
        let identity = get(r, 5);
        let generated = get(r, 6);
        let sequence = opt(r, 9);
        let mut c = Column {
            id: id_of(&get(r, 0)),
            name: get(r, 1),
            data_type,
            length,
            scale,
            array,
            nullable: !truthy(&get(r, 3)),
            collation: opt(r, 7),
            comment: opt(r, 8),
            ..Default::default()
        };
        match (identity.as_str(), generated.as_str()) {
            (_, "s" | "v") => {
                c.generated = Some(Generated {
                    expression: default.unwrap_or_default(),
                    stored: generated == "s",
                });
            }
            ("a", _) => c.auto = Some(AutoKind::IdentityAlways),
            ("d", _) => c.auto = Some(AutoKind::IdentityByDefault),
            _ => match (&default, &sequence) {
                (Some(dft), Some(seq))
                    if dft.starts_with("nextval(")
                        && matches!(c.data_type.as_str(), "integer" | "bigint" | "smallint") =>
                {
                    c.auto = Some(AutoKind::Serial);
                    c.sequence = Some(seq.clone());
                }
                (Some(dft), _) => c.default = Some(pg_default(dft)),
                _ => {}
            },
        }
        design.columns.push(c);
    }

    let key_ids = |r: &Row| -> Vec<String> {
        get(r, 3)
            .split(',')
            .filter(|s| !s.is_empty())
            .map(id_of)
            .collect()
    };
    let mut notes = Vec::new();
    for (i, r) in cons.iter().enumerate() {
        let name = get(r, 0);
        let def = get(r, 2);
        match get(r, 1).as_str() {
            "p" => {
                design.primary_key = Some(PrimaryKey {
                    name: Some(name),
                    columns: key_ids(r),
                    inline: false,
                })
            }
            "u" => design.uniques.push(Unique {
                id: format!("u{}", i + 1),
                name,
                columns: key_ids(r),
            }),
            "c" => {
                // `CHECK ((price > 0))` → `(price > 0)`; NOT VALID stays out.
                let body = def.trim();
                let body = body.strip_suffix(" NOT VALID").unwrap_or(body);
                let body = body.strip_prefix("CHECK ").unwrap_or(body);
                let body = body
                    .strip_prefix('(')
                    .and_then(|b| b.strip_suffix(')'))
                    .unwrap_or(body);
                design.checks.push(Check {
                    id: format!("k{}", i + 1),
                    name,
                    expression: body.trim().to_owned(),
                });
            }
            "f" => {
                let ref_schema = opt(r, 4).filter(|rs| rs != schema);
                design.foreign_keys.push(ForeignKey {
                    id: format!("f{}", i + 1),
                    name,
                    columns: key_ids(r),
                    ref_schema,
                    ref_table: get(r, 5),
                    ref_columns: get(r, 6)
                        .split('\u{1}')
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                        .collect(),
                    on_update: FkAction::parse(&get(r, 7)),
                    on_delete: FkAction::parse(&get(r, 8)),
                });
            }
            _ => notes.push(tr!(DESIGN_EXCLUSION_CONSTRAINT_NAME_DEF_ISNT, name, def)),
        }
    }

    for (n, r) in idx.iter().enumerate() {
        let nkey: usize = get(r, 3).parse().unwrap_or(0);
        let keys: Vec<String> = get(r, 4).split(',').map(str::to_owned).collect();
        let options: Vec<u32> = get(r, 5)
            .split(',')
            .map(|s| s.parse().unwrap_or(0))
            .collect();
        let opclasses: Vec<String> = get(r, 7).split('\u{1}').map(str::to_owned).collect();
        let defs: Vec<String> = get(r, 8).split('\u{1}').map(str::to_owned).collect();
        let mut ix = Index {
            id: format!("i{}", n + 1),
            name: get(r, 0),
            unique: truthy(&get(r, 1)),
            method: Some(get(r, 2)).filter(|m| m != "btree"),
            where_clause: opt(r, 6),
            comment: opt(r, 9),
            ..Default::default()
        };
        for (k, attnum) in keys.iter().enumerate() {
            let column = (attnum != "0").then(|| id_of(attnum));
            if k >= nkey {
                if let Some(c) = column {
                    ix.include.push(c);
                }
                continue;
            }
            ix.parts.push(IndexPart {
                expression: if column.is_none() {
                    defs.get(k).cloned()
                } else {
                    None
                },
                column,
                descending: options.get(k).is_some_and(|o| o & 1 == 1),
                opclass: opclasses.get(k).cloned().filter(|o| !o.is_empty()),
                ..Default::default()
            });
        }
        design.indexes.push(ix);
    }
    Loaded {
        design,
        stats,
        notes,
    }
}

async fn postgres_catalog(conn: &dyn RelationalConnection) -> DbResult<Catalog> {
    let mut types = types::options(DbKind::Postgres);
    let enums = query(
        conn,
        "SELECT format_type(t.oid, NULL), string_agg(e.enumlabel, E'\\x01' ORDER BY e.enumsortorder) \
         FROM pg_type t JOIN pg_namespace n ON n.oid = t.typnamespace JOIN pg_enum e ON e.enumtypid = t.oid \
         WHERE n.nspname NOT IN ('pg_catalog', 'information_schema') GROUP BY t.oid ORDER BY 1",
    )
    .await?;
    for r in &enums {
        types.push(TypeOption {
            name: get(r, 0),
            category: "enum",
            length: false,
            scale: false,
            default_length: None,
            values: get(r, 1).split('\u{1}').map(str::to_owned).collect(),
        });
    }
    let tables = query(
        conn,
        "SELECT n.nspname, c.relname FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
         WHERE c.relkind IN ('r', 'p') AND NOT c.relispartition AND n.nspname NOT IN ('pg_catalog', 'information_schema') \
         AND n.nspname NOT LIKE 'pg_toast%' ORDER BY 1, 2",
    )
    .await?;
    let collations = query(
        conn,
        "SELECT collname FROM pg_collation WHERE collencoding IN (-1, (SELECT encoding FROM pg_database WHERE datname = current_database())) \
         AND collname NOT LIKE '%.%' ORDER BY collname <> 'C', collname <> 'POSIX', collname",
    )
    .await?;
    Ok(Catalog {
        types,
        tables: tables
            .iter()
            .map(|r| (Some(get(r, 0)), get(r, 1)))
            .collect(),
        collations: collations
            .iter()
            .map(|r| (get(r, 0), String::new()))
            .collect(),
        ..Default::default()
    })
}

// ---------------------------------------------------------------------------------------
// MySQL
// ---------------------------------------------------------------------------------------

/// `enum('a','it''s')` → members.
fn mysql_members(column_type: &str) -> Vec<String> {
    let Some(open) = column_type.find('(') else {
        return Vec::new();
    };
    let body = &column_type[open + 1..column_type.rfind(')').unwrap_or(column_type.len())];
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut inside = false;
    let mut chars = body.chars().peekable();
    while let Some(c) = chars.next() {
        if inside {
            match c {
                '\'' if chars.peek() == Some(&'\'') => {
                    cur.push('\'');
                    chars.next();
                }
                '\'' => {
                    inside = false;
                    out.push(std::mem::take(&mut cur));
                }
                '\\' => {
                    if let Some(n) = chars.next() {
                        cur.push(n);
                    }
                }
                _ => cur.push(c),
            }
        } else if c == '\'' {
            inside = true;
        }
    }
    out
}

/// MySQL shows expressions (DEFAULT_GENERATED defaults, generated columns) escaped like the
/// inside of a string, `\'` and `\\`, and with charset introducers:
/// `concat(_utf8mb4\'it\\\'s\')` → `concat('it\'s')`.
fn mysql_expression(e: &str) -> String {
    let mut out = String::with_capacity(e.len());
    let mut chars = e.chars();
    while let Some(c) = chars.next() {
        out.push(if c == '\\' {
            chars.next().unwrap_or(c)
        } else {
            c
        });
    }
    for cs in [
        "_utf8mb4", "_utf8mb3", "_utf8", "_latin1", "_binary", "_ascii",
    ] {
        out = out.replace(&format!("{cs}'"), "'");
    }
    out
}

/// Fresh statistics instead of MySQL 8's 24-hour cache.
const MYSQL_FRESH_STATS: &str = "SET SESSION information_schema_stats_expiry = 0";

fn mysql_create_sql(t: &TableRef) -> String {
    format!(
        "SHOW CREATE TABLE {}.{}",
        crate::drivers::quote_ident(&t.database, '`'),
        crate::drivers::quote_ident(&t.name, '`')
    )
}

async fn mysql(conn: &dyn RelationalConnection, t: &TableRef) -> DbResult<Loaded> {
    let _ = query(conn, MYSQL_FRESH_STATS).await;
    let mut all = mysql_tables(conn, &t.database, Scope::Table(&t.name)).await?;
    match all.pop() {
        Some(Err(view)) => Err(DbError::unsupported(tr!(
            DESIGN_VIEW_VIEW_CANT_DESIGNED,
            view
        ))),
        Some(Ok(mut l)) => {
            mysql_extra_attributes(conn, t, &mut l.design).await;
            Ok(l)
        }
        None => Err(not_found(t)),
    }
}

/// SRID, COLUMN_FORMAT and STORAGE are only in `SHOW CREATE TABLE`: read them from there,
/// so a MODIFY COLUMN keeps them.
async fn mysql_extra_attributes(
    conn: &dyn RelationalConnection,
    t: &TableRef,
    design: &mut TableDesign,
) {
    let Ok(rows) = query(conn, &mysql_create_sql(t)).await else {
        return;
    };
    let Some(text) = rows.first().and_then(|r| r.get(1).cloned().flatten()) else {
        return;
    };
    let Ok(cols) = super::mysql_create::columns(&text) else {
        return;
    };
    for ct in cols {
        let Some(c) = design
            .columns
            .iter_mut()
            .find(|c| c.name.eq_ignore_ascii_case(&ct.name))
        else {
            continue;
        };
        let a = super::mysql_create::attributes(&ct.def);
        c.srid = a.srid;
        c.column_format = a.column_format;
        c.storage = a.storage;
        c.invisible |= a.invisible;
        c.zerofill |= a.zerofill;
    }
}

/// The queries of [`mysql_tables`], in its order; the fourth stands in for the third where that
/// one fails.
fn mysql_tables_sql(database: &str, scope: Scope<'_>) -> [String; 6] {
    let d = DbKind::Mysql;
    let db = string_literal(d, database);
    let only = match scope {
        Scope::Table(name) => format!(" AND TABLE_NAME = {}", string_literal(d, name)),
        Scope::All => String::new(),
    };
    let k_only = only.replace("TABLE_NAME", "k.TABLE_NAME");
    let t_only = only.replace("TABLE_NAME", "t.TABLE_NAME");
    // MySQL 5.7 has no STATISTICS.EXPRESSION.
    let stat_sql = |expression: &str| {
        format!(
            "SELECT TABLE_NAME, INDEX_NAME, NON_UNIQUE, SEQ_IN_INDEX, COLUMN_NAME, SUB_PART, COLLATION, INDEX_TYPE, INDEX_COMMENT, {expression} \
             FROM information_schema.STATISTICS WHERE TABLE_SCHEMA = {db}{only} \
             ORDER BY TABLE_NAME, INDEX_NAME = 'PRIMARY' DESC, INDEX_NAME, SEQ_IN_INDEX"
        )
    };
    [
        format!(
            "SELECT t.TABLE_NAME, t.ENGINE, t.TABLE_COLLATION, t.AUTO_INCREMENT, t.TABLE_COMMENT, t.TABLE_ROWS, \
             t.DATA_LENGTH + t.INDEX_LENGTH, c.CHARACTER_SET_NAME, t.TABLE_TYPE \
             FROM information_schema.TABLES t LEFT JOIN information_schema.COLLATION_CHARACTER_SET_APPLICABILITY c \
             ON c.COLLATION_NAME = t.TABLE_COLLATION \
             WHERE t.TABLE_SCHEMA = {db}{t_only} ORDER BY t.TABLE_NAME"
        ),
        format!(
            "SELECT TABLE_NAME, COLUMN_NAME, ORDINAL_POSITION, COLUMN_DEFAULT, IS_NULLABLE, DATA_TYPE, COLUMN_TYPE, \
             CHARACTER_SET_NAME, COLLATION_NAME, EXTRA, COLUMN_COMMENT, GENERATION_EXPRESSION \
             FROM information_schema.COLUMNS WHERE TABLE_SCHEMA = {db}{only} ORDER BY TABLE_NAME, ORDINAL_POSITION"
        ),
        stat_sql("EXPRESSION"),
        stat_sql("NULL"),
        format!(
            "SELECT k.TABLE_NAME, k.CONSTRAINT_NAME, k.COLUMN_NAME, k.REFERENCED_TABLE_SCHEMA, k.REFERENCED_TABLE_NAME, k.REFERENCED_COLUMN_NAME, \
             r.UPDATE_RULE, r.DELETE_RULE FROM information_schema.KEY_COLUMN_USAGE k \
             JOIN information_schema.REFERENTIAL_CONSTRAINTS r ON r.CONSTRAINT_SCHEMA = k.CONSTRAINT_SCHEMA AND r.CONSTRAINT_NAME = k.CONSTRAINT_NAME \
             AND r.TABLE_NAME = k.TABLE_NAME \
             WHERE k.TABLE_SCHEMA = {db}{k_only} AND k.REFERENCED_TABLE_NAME IS NOT NULL \
             ORDER BY k.TABLE_NAME, k.CONSTRAINT_NAME, k.ORDINAL_POSITION"
        ),
        // NATURAL JOIN: on MariaDB it joins on TABLE_NAME too. A column's own CHECK there (JSON's
        // `json_valid(…)`, `n INT CHECK (…)`) is named after the column, so two tables have
        // checks of the same name; joined on the name alone, each got the other's (1.17.0).
        // MySQL 8's CHECK_CONSTRAINTS has no TABLE_NAME, and its names are the schema's own.
        format!(
            "SELECT t.TABLE_NAME, c.CONSTRAINT_NAME, c.CHECK_CLAUSE FROM information_schema.TABLE_CONSTRAINTS t \
             NATURAL JOIN information_schema.CHECK_CONSTRAINTS c \
             WHERE t.TABLE_SCHEMA = {db}{t_only} AND t.CONSTRAINT_TYPE = 'CHECK' ORDER BY t.TABLE_NAME, c.CONSTRAINT_NAME"
        ),
    ]
}

/// Every table of a MySQL database (or one), in a fixed number of `information_schema`
/// queries. A view asked for by name comes back as `Err(name)`.
pub async fn mysql_tables(
    conn: &dyn RelationalConnection,
    database: &str,
    scope: Scope<'_>,
) -> DbResult<Vec<Result<Loaded, String>>> {
    let [heads_sql, cols_sql, stat_sql, stat_57_sql, fks_sql, checks_sql] = mysql_tables_sql(database, scope);
    let heads = query(conn, &heads_sql).await?;
    if heads.is_empty() {
        return Ok(Vec::new());
    }
    let mut cols = query(conn, &cols_sql).await?;
    let version = conn.server_version().await.unwrap_or_default();
    crate::drivers::mysql::same_defaults(&version, &mut cols, 3, Some(9));
    let stat = match query(conn, &stat_sql).await {
        Ok(rows) => rows,
        Err(_) => query(conn, &stat_57_sql).await?,
    };
    let fks = query(conn, &fks_sql).await?;
    // CHECK constraints (MySQL 8.0.16+).
    let checks = query(conn, &checks_sql).await.unwrap_or_default();
    let mut cols = group_by_first(cols);
    let mut stat = group_by_first(stat);
    let mut fks = group_by_first(fks);
    let mut checks = group_by_first(checks);
    Ok(heads
        .into_iter()
        .map(|mut head| {
            let name = head.remove(0).unwrap_or_default();
            if get(&head, 7) != "BASE TABLE" {
                return Err(name);
            }
            Ok(mysql_table(
                database,
                name.clone(),
                &head,
                &cols.remove(&name).unwrap_or_default(),
                &stat.remove(&name).unwrap_or_default(),
                &fks.remove(&name).unwrap_or_default(),
                &checks.remove(&name).unwrap_or_default(),
            ))
        })
        .collect())
}

/// One MySQL table from its `information_schema` rows (table name columns dropped).
pub(crate) fn mysql_table(
    database: &str,
    name: String,
    head: &Row,
    cols: &[Row],
    stat: &[Row],
    fks: &[Row],
    checks: &[Row],
) -> Loaded {
    let table_charset = opt(head, 6);
    let table_collation = opt(head, 1);
    let mut design = TableDesign {
        name,
        comment: opt(head, 3),
        options: TableOptions {
            engine: opt(head, 0),
            charset: table_charset.clone(),
            collation: table_collation.clone(),
            auto_increment: None,
            ..Default::default()
        },
        ..Default::default()
    };
    let stats = TableStats {
        rows: get(head, 4).parse().ok(),
        exact: false,
        bytes: get(head, 5).parse().ok(),
    };
    let auto_increment_value = opt(head, 2);

    let mut ids: Vec<(String, String)> = Vec::new();
    for r in cols {
        let name = get(r, 0);
        let id = format!("c{}", get(r, 1));
        ids.push((name.clone(), id.clone()));
        let data_type = get(r, 4).to_ascii_lowercase();
        let column_type = get(r, 5);
        let lower = column_type.to_ascii_lowercase();
        let extra = get(r, 8);
        let extra_l = extra.to_ascii_lowercase();
        let mut c = Column {
            id,
            name,
            data_type: data_type.clone(),
            unsigned: lower.contains(" unsigned"),
            zerofill: lower.contains(" zerofill"),
            invisible: extra_l.split_whitespace().any(|w| w == "invisible"),
            nullable: get(r, 3) == "YES",
            comment: opt(r, 9),
            ..Default::default()
        };
        if matches!(data_type.as_str(), "enum" | "set") {
            c.values = mysql_members(&column_type);
        } else {
            let base = lower
                .split(" unsigned")
                .next()
                .unwrap_or(&lower)
                .split(" zerofill")
                .next()
                .unwrap_or("")
                .trim();
            let (_, len, scale) = types::split_args(base);
            c.length = len;
            c.scale = scale;
        }
        let charset = opt(r, 6);
        let collation = opt(r, 7);
        // Only what differs from the table's defaults (MODIFY without them keeps the table's).
        if collation.is_some() && collation != table_collation {
            c.charset = charset;
            c.collation = collation;
        }
        if extra_l.contains("auto_increment") {
            c.auto = Some(AutoKind::Increment);
        }
        if extra_l.contains("generated") && !extra_l.contains("default_generated") {
            c.generated = Some(Generated {
                expression: mysql_expression(&get(r, 10)),
                stored: extra_l.contains("stored"),
            });
        } else if let Some(dft) = r.get(2).cloned().flatten() {
            let expression = extra_l.contains("default_generated")
                || (dft.eq_ignore_ascii_case("CURRENT_TIMESTAMP")
                    || dft.to_ascii_uppercase().starts_with("CURRENT_TIMESTAMP("))
                    && matches!(data_type.as_str(), "timestamp" | "datetime")
                || dft.starts_with("b'") && data_type == "bit";
            c.default = Some(if expression {
                DefaultValue::Expression(mysql_expression(&dft))
            } else {
                DefaultValue::Value(dft)
            });
        }
        if let Some(i) = extra_l.find("on update ") {
            c.on_update = Some(extra[i + "on update ".len()..].trim().to_owned());
        }
        design.columns.push(c);
    }
    let id_of = |name: &str| {
        ids.iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, id)| id.clone())
            .unwrap_or_default()
    };
    if design.columns.iter().any(|c| c.auto.is_some()) {
        design.options.auto_increment = auto_increment_value.clone();
    }

    for r in stat {
        let name = get(r, 0);
        let part = IndexPart {
            column: opt(r, 3).map(|c| id_of(&c)),
            expression: opt(r, 8)
                .filter(|_| opt(r, 3).is_none())
                .map(|e| mysql_expression(&e)),
            descending: get(r, 5) == "D",
            prefix: get(r, 4).parse().ok(),
            ..Default::default()
        };
        if name == "PRIMARY" {
            design
                .primary_key
                .get_or_insert_with(|| PrimaryKey {
                    name: None,
                    columns: Vec::new(),
                    inline: false,
                })
                .columns
                .push(part.column.unwrap_or_default());
            continue;
        }
        if let Some(ix) = design.indexes.iter_mut().find(|i| i.name == name) {
            ix.parts.push(part);
            continue;
        }
        let kind = match get(r, 6).as_str() {
            "FULLTEXT" => IndexKind::Fulltext,
            "SPATIAL" => IndexKind::Spatial,
            _ => IndexKind::Normal,
        };
        let id = format!("i{}", design.indexes.len() + 1);
        design.indexes.push(Index {
            id,
            name,
            parts: vec![part],
            unique: get(r, 1) == "0",
            kind,
            method: (get(r, 6) == "HASH").then(|| "HASH".to_owned()),
            comment: opt(r, 7),
            ..Default::default()
        });
    }

    for r in fks {
        let name = get(r, 0);
        if let Some(fk) = design.foreign_keys.iter_mut().find(|f| f.name == name) {
            fk.columns.push(id_of(&get(r, 1)));
            fk.ref_columns.push(get(r, 4));
            continue;
        }
        let id = format!("f{}", design.foreign_keys.len() + 1);
        design.foreign_keys.push(ForeignKey {
            id,
            name,
            columns: vec![id_of(&get(r, 1))],
            ref_schema: opt(r, 2).filter(|s| s != database),
            ref_table: get(r, 3),
            ref_columns: vec![get(r, 4)],
            on_update: FkAction::parse(&get(r, 5)),
            on_delete: FkAction::parse(&get(r, 6)),
        });
    }

    for (i, r) in checks.iter().enumerate() {
        let clause = mysql_expression(&get(r, 1));
        let clause = clause.trim();
        let clause = if clause.starts_with('(')
            && clause.ends_with(')')
            && balanced(&clause[1..clause.len() - 1])
        {
            clause[1..clause.len() - 1].to_owned()
        } else {
            clause.to_owned()
        };
        design.checks.push(Check {
            id: format!("k{}", i + 1),
            name: get(r, 0),
            expression: clause,
        });
    }
    Loaded {
        design,
        stats,
        notes: Vec::new(),
    }
}

fn balanced(s: &str) -> bool {
    let mut depth = 0i32;
    for c in s.chars() {
        match c {
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth < 0 {
                    return false;
                }
            }
            _ => {}
        }
    }
    depth == 0
}

async fn mysql_catalog(conn: &dyn RelationalConnection, database: &str) -> DbResult<Catalog> {
    let d = DbKind::Mysql;
    let engines = query(conn, "SELECT ENGINE FROM information_schema.ENGINES WHERE SUPPORT IN ('YES', 'DEFAULT') ORDER BY SUPPORT = 'DEFAULT' DESC, ENGINE")
        .await
        .unwrap_or_default();
    let charsets = query(conn, "SELECT CHARACTER_SET_NAME FROM information_schema.CHARACTER_SETS ORDER BY CHARACTER_SET_NAME").await?;
    let collations = query(
        conn,
        "SELECT COLLATION_NAME, CHARACTER_SET_NAME FROM information_schema.COLLATIONS ORDER BY CHARACTER_SET_NAME, IS_DEFAULT DESC, COLLATION_NAME",
    )
    .await?;
    let defaults = query(
        conn,
        &format!(
            "SELECT DEFAULT_CHARACTER_SET_NAME, DEFAULT_COLLATION_NAME FROM information_schema.SCHEMATA WHERE SCHEMA_NAME = {}",
            string_literal(d, database)
        ),
    )
    .await?;
    let tables = query(
        conn,
        "SELECT TABLE_SCHEMA, TABLE_NAME FROM information_schema.TABLES WHERE TABLE_TYPE = 'BASE TABLE' \
         AND TABLE_SCHEMA NOT IN ('mysql', 'sys', 'performance_schema', 'information_schema') ORDER BY TABLE_SCHEMA <> DATABASE(), TABLE_SCHEMA, TABLE_NAME",
    )
    .await?;
    Ok(Catalog {
        types: types::options(d),
        engines: engines.iter().map(|r| get(r, 0)).collect(),
        charsets: charsets.iter().map(|r| get(r, 0)).collect(),
        collations: collations.iter().map(|r| (get(r, 0), get(r, 1))).collect(),
        tables: tables
            .iter()
            .map(|r| {
                let s = get(r, 0);
                ((s != database).then_some(s), get(r, 1))
            })
            .collect(),
        default_charset: defaults.first().and_then(|r| opt(r, 0)),
        default_collation: defaults.first().and_then(|r| opt(r, 1)),
        foreign_keys_enforced: true,
    })
}

// ---------------------------------------------------------------------------------------
// SQLite
// ---------------------------------------------------------------------------------------

fn sqlite_schema(database: &str) -> String {
    let db = if database.is_empty() {
        "main"
    } else {
        database
    };
    quote(DbKind::Sqlite, db)
}

/// `'it''s'` → value; numbers → value; the rest (`NULL` too: an explicit `DEFAULT NULL` stays)
/// is an expression. `column` is the column the default belongs to: a value it would write
/// back differently (`TEXT DEFAULT 0` as `'0'`, an untyped `DEFAULT '0'` as `0`) stays as
/// written, so a rebuild keeps every default as it was.
fn sqlite_default(column: &Column, text: &str) -> DefaultValue {
    let t = text.trim();
    match sqlite_literal(t) {
        Some(v) if super::ddl::default_sql(DbKind::Sqlite, column, &v) == t => v,
        _ => DefaultValue::Expression(t.to_owned()),
    }
}

fn sqlite_literal(t: &str) -> Option<DefaultValue> {
    if t.len() >= 2
        && t.starts_with('\'')
        && t.ends_with('\'')
        && !t[1..t.len() - 1].replace("''", "").contains('\'')
    {
        return Some(DefaultValue::Value(t[1..t.len() - 1].replace("''", "'")));
    }
    let n = t.strip_prefix(['-', '+']).unwrap_or(t);
    if !n.is_empty()
        && n.chars().all(|c| c.is_ascii_digit() || c == '.')
        && n.parse::<f64>().is_ok()
    {
        return Some(DefaultValue::Value(t.to_owned()));
    }
    None
}

pub async fn sqlite_fk_enforced(conn: &dyn RelationalConnection) -> bool {
    query(conn, "PRAGMA foreign_keys")
        .await
        .ok()
        .and_then(|r| r.first().map(|r| get(r, 0) == "1"))
        .unwrap_or(false)
}

/// Names of the triggers on a SQLite table.
pub async fn sqlite_triggers(
    conn: &dyn RelationalConnection,
    t: &TableRef,
) -> DbResult<Vec<String>> {
    let s = sqlite_schema(&t.database);
    let rows = query(
        conn,
        &format!("SELECT name FROM {s}.sqlite_master WHERE type = 'trigger' AND tbl_name = {} ORDER BY name", string_literal(DbKind::Sqlite, &t.name)),
    )
    .await?;
    Ok(rows.iter().map(|r| get(r, 0)).collect())
}

async fn sqlite(conn: &dyn RelationalConnection, t: &TableRef) -> DbResult<Loaded> {
    let mut all = sqlite_tables(conn, &t.database, Scope::Table(&t.name)).await?;
    let mut loaded = all.pop().ok_or_else(|| not_found(t))?;
    let s = sqlite_schema(&t.database);
    let n = string_literal(DbKind::Sqlite, &loaded.design.name);
    let qt = quote(DbKind::Sqlite, &loaded.design.name);
    let count = query(conn, &format!("SELECT count(*) FROM {s}.{qt}")).await?;
    let bytes = query(conn, &format!("SELECT sum(pgsize) FROM dbstat WHERE name = {n} OR name IN (SELECT name FROM {s}.sqlite_master WHERE tbl_name = {n} AND type = 'index')"))
        .await
        .ok()
        .and_then(|r| r.first().and_then(|r| get(r, 0).parse().ok()));
    loaded.stats = TableStats {
        rows: count.first().and_then(|r| get(r, 0).parse().ok()),
        exact: true,
        bytes,
    };
    Ok(loaded)
}

/// Every table of a SQLite database (or one) through the table-valued pragma functions: a
/// handful of queries, not a few per table. No sizes (`stats` stays empty).
pub async fn sqlite_tables(
    conn: &dyn RelationalConnection,
    database: &str,
    scope: Scope<'_>,
) -> DbResult<Vec<Loaded>> {
    let d = DbKind::Sqlite;
    let s = sqlite_schema(database);
    let schema_lit = string_literal(
        d,
        if database.is_empty() {
            "main"
        } else {
            database
        },
    );
    let only = match scope {
        Scope::Table(name) => format!(" AND m.name = {}", string_literal(d, name)),
        Scope::All => String::new(),
    };
    let cond = format!("m.type = 'table' AND m.name NOT LIKE 'sqlite\\_%' ESCAPE '\\'{only}");
    let tables = format!("{s}.sqlite_master m");
    let masters = query(
        conn,
        &format!("SELECT m.name, m.sql FROM {tables} WHERE {cond} ORDER BY m.name"),
    )
    .await?;
    if masters.is_empty() {
        return Ok(Vec::new());
    }
    let info = group_by_first(query(conn, &format!("SELECT m.name, p.* FROM {tables} JOIN pragma_table_xinfo(m.name, {schema_lit}) p WHERE {cond} ORDER BY m.name, p.cid")).await?);
    let lists = group_by_first(query(conn, &format!("SELECT m.name, p.* FROM {tables} JOIN pragma_index_list(m.name, {schema_lit}) p WHERE {cond} ORDER BY m.name, p.name")).await?);
    // Key column `index name`, then the pragma's columns.
    let index_cols = group_by_first(
        query(
            conn,
            &format!(
                "SELECT l.name, x.* FROM {tables} JOIN pragma_index_list(m.name, {schema_lit}) l \
                 JOIN pragma_index_xinfo(l.name, {schema_lit}) x WHERE {cond} ORDER BY m.name, l.name, x.seqno"
            ),
        )
        .await?,
    );
    let index_sql = query(
        conn,
        &format!("SELECT name, sql FROM {s}.sqlite_master WHERE type = 'index'"),
    )
    .await?;
    let fks = group_by_first(query(conn, &format!("SELECT m.name, p.* FROM {tables} JOIN pragma_foreign_key_list(m.name, {schema_lit}) p WHERE {cond} ORDER BY m.name, p.id DESC, p.seq")).await?);
    let mut out = Vec::new();
    for m in &masters {
        let name = get(m, 0);
        let parsed = sqlite_parse::parse_table(&get(m, 1)).unwrap_or_default();
        let no_rows: Vec<Row> = Vec::new();
        let design = sqlite_table(
            conn,
            &s,
            name.clone(),
            &parsed,
            info.get(&name).unwrap_or(&no_rows),
            lists.get(&name).unwrap_or(&no_rows),
            &index_cols,
            &index_sql,
            fks.get(&name).unwrap_or(&no_rows),
            &info,
        )
        .await?;
        out.push(Loaded {
            design,
            stats: TableStats::default(),
            notes: Vec::new(),
        });
    }
    Ok(out)
}

/// One SQLite table from the pragma rows (key columns dropped). `all_info`: the columns of
/// every table read, for a foreign key that names no columns (the referenced primary key).
#[allow(clippy::too_many_arguments)]
async fn sqlite_table(
    conn: &dyn RelationalConnection,
    s: &str,
    name: String,
    parsed: &sqlite_parse::ParsedTable,
    info: &[Row],
    list: &[Row],
    index_cols: &std::collections::HashMap<String, Vec<Row>>,
    index_sql: &[Row],
    fk: &[Row],
    all_info: &std::collections::HashMap<String, Vec<Row>>,
) -> DbResult<TableDesign> {
    let d = DbKind::Sqlite;
    let mut design = TableDesign {
        name,
        options: TableOptions {
            strict: parsed.strict,
            without_rowid: parsed.without_rowid,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut pk: Vec<(u32, String)> = Vec::new();
    for r in info {
        let hidden = get(r, 6);
        if hidden == "1" {
            continue;
        }
        let name = get(r, 1);
        let id = format!("c{}", design.columns.len() + 1);
        let p = parsed
            .columns
            .iter()
            .find(|c| c.name.eq_ignore_ascii_case(&name));
        let declared = p.map(|p| p.declared.clone()).unwrap_or_else(|| get(r, 2));
        let (data_type, length, scale) = types::split_args(&declared);
        let mut c = Column {
            id: id.clone(),
            name,
            data_type,
            length,
            scale,
            nullable: get(r, 3) != "1",
            collation: p.and_then(|p| p.collation.clone()),
            ..Default::default()
        };
        if let Some((expr, stored)) = p.and_then(|p| p.generated.clone()) {
            c.generated = Some(Generated {
                expression: expr,
                stored,
            });
        } else if let Some(dft) = opt(r, 4) {
            c.default = Some(sqlite_default(&c, &dft));
        }
        if p.is_some_and(|p| p.autoincrement) {
            c.auto = Some(AutoKind::Increment);
        }
        let k: u32 = get(r, 5).parse().unwrap_or(0);
        if k > 0 {
            pk.push((k, id));
        }
        design.columns.push(c);
    }
    pk.sort();
    if !pk.is_empty() {
        let columns: Vec<String> = pk.into_iter().map(|(_, id)| id).collect();
        // `id INTEGER PRIMARY KEY` stays on its column.
        let on_column = match columns.as_slice() {
            [id] => design
                .columns
                .iter()
                .find(|c| &c.id == id)
                .and_then(|c| {
                    parsed
                        .columns
                        .iter()
                        .find(|p| p.name.eq_ignore_ascii_case(&c.name))
                })
                .filter(|p| p.primary_key),
            _ => None,
        };
        design.primary_key = Some(PrimaryKey {
            name: parsed
                .pk_name
                .clone()
                .or_else(|| on_column.and_then(|p| p.pk_name.clone())),
            columns,
            inline: on_column.is_some(),
        });
    }
    let id_of = |design: &TableDesign, name: &str| {
        design
            .columns
            .iter()
            .find(|c| c.name.eq_ignore_ascii_case(name))
            .map(|c| c.id.clone())
            .unwrap_or_default()
    };

    // Indexes and unique constraints.
    let no_rows: Vec<Row> = Vec::new();
    let mut list: Vec<&Row> = list.iter().collect();
    list.sort_by_key(|r| get(r, 1));
    for r in list {
        let name = get(r, 1);
        let origin = get(r, 3);
        let cols = index_cols.get(&name).unwrap_or(&no_rows);
        let key_cols: Vec<&Row> = cols.iter().filter(|c| get(c, 5) == "1").collect();
        match origin.as_str() {
            "u" => {
                let names: Vec<String> = key_cols.iter().map(|c| get(c, 2)).collect();
                let cname = parsed
                    .uniques
                    .iter()
                    .find(|(_, cs)| {
                        cs.len() == names.len()
                            && cs
                                .iter()
                                .zip(&names)
                                .all(|(a, b)| a.eq_ignore_ascii_case(b))
                    })
                    .map(|(n, _)| n.clone())
                    .unwrap_or_default();
                let id = format!("u{}", design.uniques.len() + 1);
                let columns = names.iter().map(|c| id_of(&design, c)).collect();
                design.uniques.push(Unique {
                    id,
                    name: cname,
                    columns,
                });
            }
            "c" => {
                let sql = index_sql
                    .iter()
                    .find(|x| get(x, 0) == name)
                    .map(|x| get(x, 1))
                    .unwrap_or_default();
                let parsed_ix = sqlite_parse::parse_index(&sql).unwrap_or_default();
                let mut ix = Index {
                    id: format!("i{}", design.indexes.len() + 1),
                    name,
                    unique: get(r, 2) == "1",
                    where_clause: parsed_ix.where_clause.clone(),
                    ..Default::default()
                };
                for (k, c) in key_cols.iter().enumerate() {
                    let p = parsed_ix.parts.get(k).cloned().unwrap_or_default();
                    let cid: i64 = get(c, 1).parse().unwrap_or(-1);
                    ix.parts.push(IndexPart {
                        column: (cid >= 0).then(|| id_of(&design, &get(c, 2))),
                        expression: if cid < 0 { p.expression.clone() } else { None },
                        descending: get(c, 3) == "1",
                        collation: p.collation.clone(),
                        ..Default::default()
                    });
                }
                design.indexes.push(ix);
            }
            _ => {}
        }
    }

    for (i, (name, expr)) in parsed.checks.iter().enumerate() {
        design.checks.push(Check {
            id: format!("k{}", i + 1),
            name: name.clone(),
            expression: expr.clone(),
        });
    }

    // Foreign keys (the pragma lists them last-declared first; rows come ordered by id DESC).
    let mut ids: Vec<String> = fk.iter().map(|r| get(r, 0)).collect();
    ids.dedup();
    for fid in ids {
        let rows: Vec<&Row> = fk.iter().filter(|r| get(r, 0) == fid).collect();
        let Some(first) = rows.first() else { continue };
        let table = get(first, 2);
        let from: Vec<String> = rows.iter().map(|r| get(r, 3)).collect();
        let mut to: Vec<String> = rows.iter().map(|r| get(r, 4)).collect();
        if to.iter().all(|c| c.is_empty()) {
            // REFERENCES t without columns: the referenced table's primary key.
            let info = match all_info
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(&table))
            {
                Some((_, rows)) => rows.clone(),
                None => {
                    query(
                        conn,
                        &format!("PRAGMA {s}.table_info({})", string_literal(d, &table)),
                    )
                    .await?
                }
            };
            let mut k: Vec<(u32, String)> = info
                .iter()
                .filter_map(|r| {
                    get(r, 5)
                        .parse::<u32>()
                        .ok()
                        .filter(|k| *k > 0)
                        .map(|k| (k, get(r, 1)))
                })
                .collect();
            k.sort();
            to = k.into_iter().map(|(_, n)| n).collect();
        }
        let name = parsed
            .foreign_keys
            .iter()
            .find(|f| {
                f.table.eq_ignore_ascii_case(&table)
                    && f.columns.len() == from.len()
                    && f.columns
                        .iter()
                        .zip(&from)
                        .all(|(a, b)| a.eq_ignore_ascii_case(b))
            })
            .map(|f| f.name.clone())
            .or_else(|| {
                (from.len() == 1)
                    .then(|| {
                        parsed
                            .columns
                            .iter()
                            .find(|c| c.name.eq_ignore_ascii_case(&from[0]))
                            .and_then(|c| c.fk_name.clone())
                    })
                    .flatten()
            })
            .unwrap_or_default();
        let id = format!("f{}", design.foreign_keys.len() + 1);
        let columns = from.iter().map(|c| id_of(&design, c)).collect();
        design.foreign_keys.push(ForeignKey {
            id,
            name,
            columns,
            ref_schema: None,
            ref_table: table,
            ref_columns: to,
            on_update: FkAction::parse(&get(first, 5)),
            on_delete: FkAction::parse(&get(first, 6)),
        });
    }
    Ok(design)
}

async fn sqlite_catalog(conn: &dyn RelationalConnection, database: &str) -> DbResult<Catalog> {
    let s = sqlite_schema(database);
    let tables = query(conn, &format!("SELECT name FROM {s}.sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%' ORDER BY name")).await?;
    Ok(Catalog {
        types: types::options(DbKind::Sqlite),
        collations: ["BINARY", "NOCASE", "RTRIM"]
            .iter()
            .map(|c| (c.to_string(), String::new()))
            .collect(),
        tables: tables.iter().map(|r| (None, get(r, 0))).collect(),
        foreign_keys_enforced: sqlite_fk_enforced(conn).await,
        ..Default::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn postgres_defaults() {
        assert_eq!(
            pg_default("'abc'::character varying"),
            DefaultValue::Value("abc".into())
        );
        assert_eq!(pg_default("''::text"), DefaultValue::Value(String::new()));
        assert_eq!(
            pg_default("'it''s'::text"),
            DefaultValue::Value("it's".into())
        );
        assert_eq!(pg_default("0"), DefaultValue::Value("0".into()));
        assert_eq!(
            pg_default("'-1'::integer"),
            DefaultValue::Value("-1".into())
        );
        assert_eq!(pg_default("true"), DefaultValue::Value("true".into()));
        assert_eq!(
            pg_default("now()"),
            DefaultValue::Expression("now()".into())
        );
        assert_eq!(
            pg_default("CURRENT_TIMESTAMP"),
            DefaultValue::Expression("CURRENT_TIMESTAMP".into())
        );
        assert_eq!(
            pg_default("('a'::text || 'b'::text)"),
            DefaultValue::Expression("('a'::text || 'b'::text)".into())
        );
        assert_eq!(pg_default("'{}'::text[]"), DefaultValue::Value("{}".into()));
        assert_eq!(
            pg_default("'2020-01-01'::date"),
            DefaultValue::Value("2020-01-01".into())
        );
        assert_eq!(
            pg_type("character varying(20)[]"),
            ("varchar".into(), Some("20".into()), None, true)
        );
        assert_eq!(
            pg_type("timestamp(3) with time zone"),
            ("timestamptz".into(), Some("3".into()), None, false)
        );
        assert_eq!(
            pg_type("numeric(12,2)"),
            ("numeric".into(), Some("12".into()), Some("2".into()), false)
        );
    }

    #[test]
    fn mysql_details() {
        assert_eq!(
            mysql_members("enum('a','it''s','b\\\\c')"),
            ["a", "it's", "b\\c"]
        );
        assert_eq!(
            mysql_expression("concat(_utf8mb4\\'a\\',_utf8mb4\\'b\\')"),
            "concat('a','b')"
        );
        // As information_schema has them: a quote and a backslash inside a string.
        assert_eq!(mysql_expression(r"_utf8mb4\'it\\\'s\'"), r"'it\'s'");
        assert_eq!(
            mysql_expression(r"concat(`d`,_utf8mb4\'a\\\\b\')"),
            r"concat(`d`,'a\\b')"
        );
    }

    #[test]
    fn sqlite_defaults() {
        let typed = |t: &str| Column {
            data_type: t.into(),
            ..Default::default()
        };
        let (text, int, none, boolean) =
            (typed("TEXT"), typed("INTEGER"), typed(""), typed("BOOLEAN"));
        let value = |s: &str| DefaultValue::Value(s.into());
        let expr = |s: &str| DefaultValue::Expression(s.into());
        assert_eq!(sqlite_default(&text, "'it''s'"), value("it's"));
        assert_eq!(sqlite_default(&text, "''"), value(""));
        assert_eq!(sqlite_default(&int, "-1.5"), value("-1.5"));
        assert_eq!(sqlite_default(&int, "+5"), value("+5"));
        assert_eq!(sqlite_default(&boolean, "0"), value("0"));
        assert_eq!(
            sqlite_default(&text, "CURRENT_TIMESTAMP"),
            expr("CURRENT_TIMESTAMP")
        );
        assert_eq!(
            sqlite_default(&text, "(datetime('now'))"),
            expr("(datetime('now'))")
        );
        // Written back as they were, not as the column's type would write the value.
        assert_eq!(sqlite_default(&text, "0"), expr("0"));
        assert_eq!(sqlite_default(&int, "'7'"), expr("'7'"));
        assert_eq!(sqlite_default(&none, "'0'"), expr("'0'"));
        assert_eq!(sqlite_default(&none, "0"), value("0"));
        assert_eq!(sqlite_default(&int, "0x10"), expr("0x10"));
        assert_eq!(sqlite_default(&text, "NULL"), expr("NULL"));
        for (c, t) in [
            (&text, "0"),
            (&int, "'7'"),
            (&none, "'0'"),
            (&int, "0x10"),
            (&int, "1e3"),
            (&text, "NULL"),
            (&text, "abc"),
            (&text, "\"abc\""),
            (&text, "X'00ff'"),
        ] {
            assert_eq!(
                super::super::ddl::default_sql(DbKind::Sqlite, c, &sqlite_default(c, t)),
                t,
                "{t}"
            );
        }
    }
}
