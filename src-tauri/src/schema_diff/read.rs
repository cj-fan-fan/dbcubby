//! Reads one side of a comparison: every table (through the designer's readers, so the sync
//! script can reuse the designer's DDL), views, PostgreSQL sequences and enum types,
//! functions, procedures and triggers. A fixed number of catalog queries whatever the
//! number of tables:
//!
//! - PostgreSQL: one round trip. The queries go in a single simple-query message that starts
//!   with settings local to it (`search_path`, and definitions printed as standard strings): the message runs as one implicit transaction,
//!   so the setting holds for these queries only (the metadata connection keeps its own),
//!   and names in the schema print unqualified — defaults, checks and view text read the
//!   same in a schema of another name.
//! - MySQL: a few `information_schema` queries for the whole database.
//! - SQLite: the table-valued pragma functions over `sqlite_master`.

use std::time::Instant;

use crate::design::read::{self, Scope};
use crate::drivers::{DbKind, RelationalConnection};
use crate::error::{DbError, DbResult};
use crate::transfer::dump::{get, query};
use crate::transfer::sqlgen::string_literal;
use crate::value::Cell;

use super::model::*;

type Row = Vec<Option<String>>;

fn opt(row: &[Option<String>], i: usize) -> Option<String> {
    row.get(i).cloned().flatten().filter(|s| !s.is_empty())
}

/// Every result of a multi-statement message, as text rows.
async fn query_sets(conn: &dyn RelationalConnection, sql: &str) -> DbResult<Vec<Vec<Row>>> {
    let sets = conn.execute(sql, 10_000_000).await?;
    Ok(sets
        .into_iter()
        .map(|r| {
            r.rows
                .into_iter()
                .map(|row| {
                    row.into_iter()
                        .map(|c| if let Cell::Text(s) = c { Some(s) } else { None })
                        .collect()
                })
                .collect()
        })
        .collect())
}

pub async fn snapshot(
    conn: &dyn RelationalConnection,
    kind: DbKind,
    database: &str,
    schema: Option<&str>,
) -> DbResult<Snapshot> {
    let started = Instant::now();
    let mut snap = match kind {
        DbKind::Postgres => postgres(conn, schema.unwrap_or("public")).await?,
        DbKind::Mysql => mysql(conn, database).await?,
        DbKind::Sqlite => sqlite(conn, database).await?,
        _ => {
            return Err(DbError::unsupported(trs!(
                SCHEMA_DIFF_ONLY_MYSQL_POSTGRESQL_SQLITE_SCHEMAS
            )))
        }
    };
    snap.kind = Some(kind);
    snap.database = database.to_owned();
    snap.schema = if kind == DbKind::Postgres {
        Some(schema.unwrap_or("public").to_owned())
    } else {
        None
    };
    snap.tables.sort_by(|a, b| a.name.cmp(&b.name));
    snap.views.sort_by(|a, b| a.name.cmp(&b.name));
    snap.read_ms = started.elapsed().as_millis() as u64;
    Ok(snap)
}

// ---------------------------------------------------------------------------------------
// PostgreSQL
// ---------------------------------------------------------------------------------------

async fn postgres(conn: &dyn RelationalConnection, schema: &str) -> DbResult<Snapshot> {
    let d = DbKind::Postgres;
    let s = string_literal(d, schema);
    let [tables, cols, cons, idx] =
        read::pg_queries(&format!("n.nspname = {s} AND NOT c.relispartition"), false);
    let in_schema = format!("c.relnamespace = (SELECT oid FROM pg_namespace WHERE nspname = {s})");
    let not_extension =
        "NOT EXISTS (SELECT 1 FROM pg_depend dp WHERE dp.objid = {oid} AND dp.deptype = 'e')";
    let statements = [
        format!(
            "SELECT set_config('search_path', {}, true), set_config('standard_conforming_strings', 'on', true)",
            string_literal(d, &crate::drivers::quote_ident(schema, '"'))
        ),
        tables,
        cols,
        cons,
        idx,
        // 5: views and materialized views.
        format!(
            "SELECT c.relname, c.relkind, pg_get_viewdef(c.oid, true), obj_description(c.oid, 'pg_class') \
             FROM pg_class c WHERE {in_schema} AND c.relkind IN ('v', 'm') AND {} ORDER BY c.relname",
            not_extension.replace("{oid}", "c.oid")
        ),
        // 6: what each view reads (tables and views of the schema).
        format!(
            "SELECT DISTINCT c.relname, t.relname FROM pg_depend dp JOIN pg_rewrite r ON r.oid = dp.objid \
             JOIN pg_class c ON c.oid = r.ev_class JOIN pg_class t ON t.oid = dp.refobjid \
             WHERE dp.classid = 'pg_rewrite'::regclass AND dp.refclassid = 'pg_class'::regclass AND t.oid <> c.oid \
             AND {in_schema} AND t.relnamespace = c.relnamespace"
        ),
        // 7: sequences no column owns.
        format!(
            "SELECT c.relname, format_type(q.seqtypid, NULL), q.seqstart, q.seqincrement, q.seqmin, q.seqmax, q.seqcache, q.seqcycle \
             FROM pg_class c JOIN pg_sequence q ON q.seqrelid = c.oid WHERE {in_schema} AND c.relkind = 'S' \
             AND NOT EXISTS (SELECT 1 FROM pg_depend dp WHERE dp.objid = c.oid AND dp.classid = 'pg_class'::regclass \
               AND dp.deptype IN ('a', 'i', 'e')) ORDER BY c.relname"
        ),
        // 8: enum types.
        format!(
            "SELECT t.typname, string_agg(e.enumlabel, E'\\x01' ORDER BY e.enumsortorder) \
             FROM pg_type t JOIN pg_enum e ON e.enumtypid = t.oid \
             WHERE t.typnamespace = (SELECT oid FROM pg_namespace WHERE nspname = {s}) AND {} \
             GROUP BY t.typname ORDER BY t.typname",
            not_extension.replace("{oid}", "t.oid")
        ),
        // 9: functions and procedures (aggregates have no CREATE FUNCTION text).
        format!(
            "SELECT p.proname || '(' || pg_get_function_identity_arguments(p.oid) || ')', coalesce(to_jsonb(p) ->> 'prokind', 'f'), \
             pg_get_functiondef(p.oid) FROM pg_proc p WHERE p.pronamespace = (SELECT oid FROM pg_namespace WHERE nspname = {s}) \
             AND coalesce(to_jsonb(p) ->> 'prokind', 'f') IN ('f', 'p') AND {} ORDER BY 1",
            not_extension.replace("{oid}", "p.oid")
        ),
        // 10: triggers.
        format!(
            "SELECT c.relname, t.tgname, pg_get_triggerdef(t.oid, true) FROM pg_trigger t JOIN pg_class c ON c.oid = t.tgrelid \
             WHERE {in_schema} AND NOT t.tgisinternal ORDER BY c.relname, t.tgname"
        ),
        "SHOW server_version".to_owned(),
        // 12: row estimates.
        format!("SELECT c.relname, c.reltuples::bigint FROM pg_class c WHERE {in_schema} AND c.relkind IN ('r', 'p')"),
        // 13: partitions and foreign tables are not compared.
        format!("SELECT count(*) FILTER (WHERE c.relispartition), count(*) FILTER (WHERE c.relkind = 'f') FROM pg_class c WHERE {in_schema}"),
    ];
    let mut sets = query_sets(conn, &statements.join(";\n")).await?;
    if sets.len() < statements.len() {
        return Err(DbError::internal(tr!(
            SCHEMA_DIFF_CATALOG_QUERY_RETURNED_ONLY_SETS,
            sets_count = sets.len(),
            statements_count = statements.len()
        )));
    }
    let mut take = |i: usize| std::mem::take(&mut sets[i]);
    let table_sets = [take(1), take(2), take(3), take(4)];
    let mut snap = Snapshot::default();
    for loaded in read::pg_build(schema, table_sets) {
        snap.notes.extend(
            loaded
                .notes
                .iter()
                .map(|n| tr!(SCHEMA_DIFF_NAME_N, name = loaded.design.name, n)),
        );
        snap.tables.push(loaded.design);
    }
    for r in take(5) {
        snap.views.push(ViewDef {
            name: get(&r, 0),
            materialized: get(&r, 1) == "m",
            definition: get(&r, 2).trim().trim_end_matches(';').trim().to_owned(),
            check_option: None,
            comment: opt(&r, 3),
        });
    }
    snap.view_deps = take(6).iter().map(|r| (get(r, 0), get(r, 1))).collect();
    for r in take(7) {
        snap.sequences.push(SequenceDef {
            name: get(&r, 0),
            data_type: get(&r, 1),
            start: get(&r, 2),
            increment: get(&r, 3),
            min: get(&r, 4),
            max: get(&r, 5),
            cache: get(&r, 6),
            cycle: matches!(get(&r, 7).as_str(), "t" | "true"),
        });
    }
    for r in take(8) {
        snap.enums.push(EnumDef {
            name: get(&r, 0),
            labels: get(&r, 1).split('\u{1}').map(str::to_owned).collect(),
        });
    }
    for r in take(9) {
        snap.routines.push(RoutineDef {
            kind: Some(if get(&r, 1) == "p" {
                ObjectKind::Procedure
            } else {
                ObjectKind::Function
            }),
            name: get(&r, 0),
            table: None,
            definition: get(&r, 2).trim().to_owned(),
        });
    }
    for r in take(10) {
        snap.routines.push(RoutineDef {
            kind: Some(ObjectKind::Trigger),
            name: get(&r, 1),
            table: opt(&r, 0),
            definition: get(&r, 2),
        });
    }
    snap.server_version = take(11)
        .first()
        .map(|r| format!("PostgreSQL {}", get(r, 0)))
        .unwrap_or_default();
    snap.rows = take(12)
        .iter()
        .filter_map(|r| {
            get(r, 1)
                .parse::<i64>()
                .ok()
                .map(|n| (get(r, 0), n.max(0) as u64))
        })
        .collect();
    if let Some(r) = take(13).first() {
        let (parts, foreign) = (get(r, 0), get(r, 1));
        if parts != "0" && !parts.is_empty() {
            snap.notes.push(tr!(
                SCHEMA_DIFF_PARTS_PARTITIONS_WERENT_COMPARED_SEPARATELY,
                parts
            ));
        }
        if foreign != "0" && !foreign.is_empty() {
            snap.notes.push(tr!(
                SCHEMA_DIFF_FOREIGN_FOREIGN_TABLES_FOREIGN_TABLE,
                foreign
            ));
        }
    }
    Ok(snap)
}

// ---------------------------------------------------------------------------------------
// MySQL
// ---------------------------------------------------------------------------------------

/// Takes `` `db`. `` qualifiers of the view's own database out of its text (outside string
/// literals), so the definition means the same in another database.
pub fn strip_db_qualifier(text: &str, database: &str) -> String {
    let needle = format!("{}.", crate::drivers::quote_ident(database, '`'));
    let mut out = String::with_capacity(text.len());
    let b = text.as_bytes();
    let mut i = 0;
    let mut quote: Option<u8> = None;
    while i < b.len() {
        let c = b[i];
        match quote {
            Some(q) => {
                let len = if c == b'\\' && q != b'`' && i + 1 < b.len() {
                    1 + text[i + 1..]
                        .chars()
                        .next()
                        .map(char::len_utf8)
                        .unwrap_or(1)
                } else {
                    if c == q {
                        quote = None;
                    }
                    text[i..].chars().next().map(char::len_utf8).unwrap_or(1)
                };
                out.push_str(&text[i..i + len]);
                i += len;
            }
            None => {
                if text[i..].starts_with(&needle) {
                    i += needle.len();
                    continue;
                }
                if c == b'\'' || c == b'"' {
                    quote = Some(c);
                }
                // Copy a whole UTF-8 character.
                let len = text[i..].chars().next().map(char::len_utf8).unwrap_or(1);
                out.push_str(&text[i..i + len]);
                i += len;
            }
        }
    }
    out
}

async fn mysql(conn: &dyn RelationalConnection, database: &str) -> DbResult<Snapshot> {
    let d = DbKind::Mysql;
    let db = string_literal(d, database);
    let mut snap = Snapshot::default();
    for l in read::mysql_tables(conn, database, Scope::All)
        .await?
        .into_iter()
        .flatten()
    {
        snap.rows
            .push((l.design.name.clone(), l.stats.rows.unwrap_or(0)));
        snap.tables.push(l.design);
    }
    for r in query(
        conn,
        &format!("SELECT TABLE_NAME, VIEW_DEFINITION, CHECK_OPTION FROM information_schema.VIEWS WHERE TABLE_SCHEMA = {db} ORDER BY TABLE_NAME"),
    )
    .await?
    {
        snap.views.push(ViewDef {
            name: get(&r, 0),
            definition: strip_db_qualifier(get(&r, 1).trim(), database),
            materialized: false,
            check_option: opt(&r, 2).filter(|c| c != "NONE"),
            comment: None,
        });
    }
    // MySQL 8.0.13+.
    snap.view_deps = match query(
        conn,
        &format!("SELECT VIEW_NAME, TABLE_NAME FROM information_schema.VIEW_TABLE_USAGE WHERE VIEW_SCHEMA = {db} AND TABLE_SCHEMA = {db}"),
    )
    .await
    {
        Ok(rows) => rows.iter().map(|r| (get(r, 0), get(r, 1))).collect(),
        Err(_) => guessed_deps(&snap),
    };
    let params = query(
        conn,
        &format!(
            "SELECT SPECIFIC_NAME, PARAMETER_MODE, PARAMETER_NAME, DTD_IDENTIFIER FROM information_schema.PARAMETERS \
             WHERE SPECIFIC_SCHEMA = {db} AND ORDINAL_POSITION > 0 ORDER BY SPECIFIC_NAME, ORDINAL_POSITION"
        ),
    )
    .await
    .unwrap_or_default();
    for r in query(
        conn,
        &format!(
            "SELECT ROUTINE_NAME, ROUTINE_TYPE, DTD_IDENTIFIER, ROUTINE_DEFINITION, IS_DETERMINISTIC, SQL_DATA_ACCESS \
             FROM information_schema.ROUTINES WHERE ROUTINE_SCHEMA = {db} ORDER BY ROUTINE_NAME"
        ),
    )
    .await?
    {
        let name = get(&r, 0);
        let procedure = get(&r, 1) == "PROCEDURE";
        let args: Vec<String> = params
            .iter()
            .filter(|p| get(p, 0) == name)
            .map(|p| [opt(p, 1).filter(|_| procedure), opt(p, 2).map(|n| format!("`{n}`")), opt(p, 3)].into_iter().flatten().collect::<Vec<_>>().join(" "))
            .collect();
        let mut text = format!("CREATE {} `{name}`({})", if procedure { "PROCEDURE" } else { "FUNCTION" }, args.join(", "));
        if !procedure {
            text.push_str(&format!(" RETURNS {}", get(&r, 2)));
        }
        if get(&r, 4) == "YES" {
            text.push_str(" DETERMINISTIC");
        }
        text.push_str(&format!(" {}\n{}", get(&r, 5), strip_db_qualifier(&get(&r, 3), database)));
        snap.routines.push(RoutineDef {
            kind: Some(if procedure { ObjectKind::Procedure } else { ObjectKind::Function }),
            name,
            table: None,
            definition: text,
        });
    }
    for r in query(
        conn,
        &format!(
            "SELECT TRIGGER_NAME, EVENT_OBJECT_TABLE, ACTION_TIMING, EVENT_MANIPULATION, ACTION_STATEMENT \
             FROM information_schema.TRIGGERS WHERE TRIGGER_SCHEMA = {db} ORDER BY EVENT_OBJECT_TABLE, TRIGGER_NAME"
        ),
    )
    .await?
    {
        snap.routines.push(RoutineDef {
            kind: Some(ObjectKind::Trigger),
            name: get(&r, 0),
            table: opt(&r, 1),
            definition: format!(
                "CREATE TRIGGER `{}` {} {} ON `{}` FOR EACH ROW {}",
                get(&r, 0),
                get(&r, 2),
                get(&r, 3),
                get(&r, 1),
                strip_db_qualifier(&get(&r, 4), database)
            ),
        });
    }
    snap.server_version = query(conn, "SELECT VERSION()")
        .await?
        .first()
        .map(|r| format!("MySQL {}", get(r, 0)))
        .unwrap_or_default();
    Ok(snap)
}

/// Views and tables a view's text names (SQLite, old MySQL): every identifier token that is
/// the name of a table or view of the snapshot.
fn guessed_deps(snap: &Snapshot) -> Vec<(String, String)> {
    let names: Vec<&str> = snap
        .tables
        .iter()
        .map(|t| t.name.as_str())
        .chain(snap.views.iter().map(|v| v.name.as_str()))
        .collect();
    let mut out = Vec::new();
    for v in &snap.views {
        let words = super::normalize::identifiers(&v.definition);
        for n in &names {
            if !n.eq_ignore_ascii_case(&v.name) && words.iter().any(|w| w.eq_ignore_ascii_case(n)) {
                out.push((v.name.clone(), (*n).to_owned()));
            }
        }
    }
    out
}

// ---------------------------------------------------------------------------------------
// SQLite
// ---------------------------------------------------------------------------------------

/// `CREATE VIEW [IF NOT EXISTS] name [(columns)] AS select` → `select`.
pub fn sqlite_view_body(sql: &str) -> String {
    // The first AS at depth 0 after the name: views' column lists have parentheses.
    let toks = super::normalize::tokens(sql);
    let mut depth = 0i32;
    for t in &toks {
        match t.text.as_str() {
            "(" => depth += 1,
            ")" => depth -= 1,
            w if depth == 0 && t.word && w.eq_ignore_ascii_case("AS") => {
                return sql[t.end..].trim().trim_end_matches(';').trim().to_owned()
            }
            _ => {}
        }
    }
    sql.to_owned()
}

async fn sqlite(conn: &dyn RelationalConnection, database: &str) -> DbResult<Snapshot> {
    let d = DbKind::Sqlite;
    let mut snap = Snapshot::default();
    for l in read::sqlite_tables(conn, database, Scope::All).await? {
        snap.tables.push(l.design);
    }
    let s = crate::transfer::sqlgen::quote(
        d,
        if database.is_empty() {
            "main"
        } else {
            database
        },
    );
    for r in query(conn, &format!("SELECT type, name, tbl_name, sql FROM {s}.sqlite_master WHERE type IN ('view', 'trigger') AND sql IS NOT NULL ORDER BY name")).await? {
        if get(&r, 0) == "view" {
            snap.views.push(ViewDef { name: get(&r, 1), definition: sqlite_view_body(&get(&r, 3)), ..Default::default() });
        } else {
            snap.routines.push(RoutineDef { kind: Some(ObjectKind::Trigger), name: get(&r, 1), table: opt(&r, 2), definition: get(&r, 3) });
        }
    }
    let virtual_tables = query(conn, &format!("SELECT count(*) FROM {s}.sqlite_master WHERE type = 'table' AND sql LIKE 'CREATE VIRTUAL%'")).await?;
    if let Some(n) = virtual_tables
        .first()
        .map(|r| get(r, 0))
        .filter(|n| n != "0")
    {
        snap.notes
            .push(tr!(SCHEMA_DIFF_N_VIRTUAL_TABLES_FTS_ETC, n));
    }
    snap.view_deps = guessed_deps(&snap);
    snap.server_version = query(conn, "SELECT sqlite_version()")
        .await?
        .first()
        .map(|r| format!("SQLite {}", get(r, 0)))
        .unwrap_or_default();
    Ok(snap)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mysql_qualifiers_are_removed() {
        let v = "select `shop`.`t`.`id` AS `id`,'`shop`.x' AS `s` from `shop`.`t`";
        assert_eq!(
            strip_db_qualifier(v, "shop"),
            "select `t`.`id` AS `id`,'`shop`.x' AS `s` from `t`"
        );
        assert_eq!(
            strip_db_qualifier("select 'é' from `a`.`b`", "a"),
            "select 'é' from `b`"
        );
    }

    #[test]
    fn sqlite_view_text() {
        assert_eq!(sqlite_view_body("CREATE VIEW v AS SELECT 1"), "SELECT 1");
        assert_eq!(
            sqlite_view_body("CREATE VIEW IF NOT EXISTS \"v\" (a, b) AS\n  SELECT 1, 2;"),
            "SELECT 1, 2"
        );
    }
}
