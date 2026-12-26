//! Reading a whole database or schema for the ER diagram in a few catalog queries (not one
//! per table, so 300 tables take as long as 3): tables, columns, primary and unique keys,
//! foreign keys. Tables a foreign key reaches outside the database / schema shown come along,
//! marked `external` (PostgreSQL schemas, MySQL databases).

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::time::Instant;

use super::infer;
use super::model::{ErColumn, ErModel, ErTable, TableKey};
use super::relations::{self, RawForeignKey};
use crate::design::model::FkAction;
use crate::design::sqlite_parse;
use crate::drivers::{DbKind, RelationalConnection};
use crate::error::{DbError, DbResult};
use crate::transfer::dump::{get, query};
use crate::transfer::sqlgen::{quote, string_literal};

type Row = Vec<Option<String>>;

fn opt(row: &[Option<String>], i: usize) -> Option<String> {
    row.get(i).cloned().flatten().filter(|s| !s.is_empty())
}

fn truthy(s: &str) -> bool {
    matches!(s, "t" | "true" | "1" | "YES" | "yes" | "TRUE")
}

fn split1(s: &str) -> Vec<String> {
    s.split('\u{1}')
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect()
}

fn rows_estimate(s: &str) -> Option<u64> {
    s.parse::<i64>().ok().filter(|r| *r >= 0).map(|r| r as u64)
}

/// Reads the model. `schema`: PostgreSQL schema to show (`None` = every schema of the
/// database); ignored by MySQL and SQLite.
pub async fn load(
    conn: &dyn RelationalConnection,
    kind: DbKind,
    database: &str,
    schema: Option<&str>,
) -> DbResult<ErModel> {
    let started = Instant::now();
    let (mut tables, fks, notes) = match kind {
        DbKind::Postgres => postgres(conn, schema).await?,
        DbKind::Mysql => mysql(conn, database).await?,
        DbKind::Sqlite => sqlite(conn, database).await?,
        _ => {
            return Err(DbError::unsupported(trs!(
                ER_ONLY_MYSQL_POSTGRESQL_SQLITE_HAVE
            )))
        }
    };
    tables.sort_by(|a, b| (a.external, &a.key).cmp(&(b.external, &b.key)));
    let relations = relations::build(&mut tables, fks);
    let inferred = infer::infer(&tables, &relations);
    Ok(ErModel {
        kind,
        database: database.to_owned(),
        schema: if kind == DbKind::Postgres {
            schema.map(str::to_owned)
        } else {
            None
        },
        tables,
        relations,
        inferred,
        notes,
        elapsed_ms: started.elapsed().as_millis() as u64,
    })
}

/// Adds the PK / unique keys to tables by key; drops keys naming unknown columns.
fn add_keys(
    tables: &mut [ErTable],
    index: &HashMap<TableKey, usize>,
    key: &TableKey,
    primary: bool,
    columns: Vec<String>,
) {
    let Some(&i) = index.get(key) else { return };
    let t = &mut tables[i];
    if columns.is_empty() {
        return;
    }
    if primary {
        t.primary_key = columns;
    } else if !t.uniques.contains(&columns) {
        t.uniques.push(columns);
    }
}

// ---------------------------------------------------------------------------------------
// PostgreSQL
// ---------------------------------------------------------------------------------------

fn oid_array(oids: &[String]) -> String {
    format!("'{{{}}}'::oid[]", oids.join(","))
}

const PG_TABLE_COLS: &str = "c.oid, n.nspname, c.relname, obj_description(c.oid, 'pg_class'), c.reltuples::bigint, c.relkind, \
     coalesce((to_jsonb(c) ->> 'relispartition')::boolean, false)";

async fn postgres(
    conn: &dyn RelationalConnection,
    schema: Option<&str>,
) -> DbResult<(Vec<ErTable>, Vec<RawForeignKey>, Vec<String>)> {
    let d = DbKind::Postgres;
    let filter = match schema {
        Some(s) => format!("n.nspname = {}", string_literal(d, s)),
        None => "n.nspname <> 'information_schema' AND n.nspname NOT LIKE 'pg\\_%'".to_owned(),
    };
    let rows = query(
        conn,
        &format!(
            "SELECT {PG_TABLE_COLS} FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
             WHERE c.relkind IN ('r', 'p', 'v', 'm', 'f') AND {filter} ORDER BY n.nspname, c.relname"
        ),
    )
    .await?;
    let (mut views, mut partitions, mut foreign) = (0, 0, 0);
    let mut tables: Vec<ErTable> = Vec::new();
    let mut oid_key: HashMap<String, TableKey> = HashMap::new();
    let table_of = |r: &Row, external: bool| ErTable {
        key: TableKey::new(Some(&get(r, 1)), &get(r, 2)),
        comment: opt(r, 3),
        rows: rows_estimate(&get(r, 4)),
        external,
        ..Default::default()
    };
    for r in &rows {
        match get(r, 5).as_str() {
            "v" | "m" => views += 1,
            "f" => foreign += 1,
            _ if truthy(&get(r, 6)) => partitions += 1,
            _ => {
                let t = table_of(r, false);
                oid_key.insert(get(r, 0), t.key.clone());
                tables.push(t);
            }
        }
    }
    let scope: Vec<String> = oid_key.keys().cloned().collect();
    let mut notes = Vec::new();
    if views > 0 {
        notes.push(tr!(ER_VIEWS_MATVIEWS_NOT_SHOWN, n = views));
    }
    if partitions > 0 {
        notes.push(tr!(ER_PARTITIONS_NOT_DRAWN, n = partitions));
    }
    if foreign > 0 {
        notes.push(tr!(ER_FOREIGN_NOT_SHOWN, n = foreign));
    }
    if scope.is_empty() {
        return Ok((tables, Vec::new(), notes));
    }

    // Keys of the tables shown, and foreign keys pointing at them from elsewhere. Clones of a
    // partitioned table's key on its partitions (conparentid <> 0) are left out.
    let cons_sql = |where_: String| {
        format!(
            "SELECT k.conrelid, k.contype, k.conname, k.confrelid, \
             array_to_string(ARRAY(SELECT a.attname FROM unnest(k.conkey) WITH ORDINALITY u(num, ord) \
               JOIN pg_attribute a ON a.attrelid = k.conrelid AND a.attnum = u.num ORDER BY u.ord), E'\\x01'), \
             array_to_string(ARRAY(SELECT a.attname FROM unnest(k.confkey) WITH ORDINALITY u(num, ord) \
               JOIN pg_attribute a ON a.attrelid = k.confrelid AND a.attnum = u.num ORDER BY u.ord), E'\\x01'), \
             k.confupdtype, k.confdeltype \
             FROM pg_constraint k WHERE ({where_}) AND coalesce((to_jsonb(k) ->> 'conparentid')::oid, 0) = 0 \
             ORDER BY k.conrelid, k.contype, k.conname"
        )
    };
    let arr = oid_array(&scope);
    let mut cons = query(
        conn,
        &cons_sql(format!("(k.conrelid = ANY({arr}) AND k.contype IN ('p', 'u', 'f')) OR (k.contype = 'f' AND k.confrelid = ANY({arr}))")),
    )
    .await?;

    // Tables outside the schema that a foreign key reaches (either way).
    let mut outside: BTreeSet<String> = BTreeSet::new();
    for r in cons.iter().filter(|r| get(r, 1) == "f") {
        for oid in [get(r, 0), get(r, 3)] {
            if !oid_key.contains_key(&oid) {
                outside.insert(oid);
            }
        }
    }
    let outside: Vec<String> = outside.into_iter().collect();
    if !outside.is_empty() {
        let arr = oid_array(&outside);
        let rows = query(
            conn,
            &format!("SELECT {PG_TABLE_COLS} FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace WHERE c.oid = ANY({arr})"),
        )
        .await?;
        for r in &rows {
            let t = table_of(r, true);
            oid_key.insert(get(r, 0), t.key.clone());
            tables.push(t);
        }
        cons.extend(
            query(
                conn,
                &cons_sql(format!(
                    "k.conrelid = ANY({arr}) AND k.contype IN ('p', 'u')"
                )),
            )
            .await?,
        );
    }
    let all: Vec<String> = oid_key.keys().cloned().collect();
    let arr = oid_array(&all);
    let index: HashMap<TableKey, usize> = tables
        .iter()
        .enumerate()
        .map(|(i, t)| (t.key.clone(), i))
        .collect();

    let cols = query(
        conn,
        &format!(
            "SELECT a.attrelid, a.attname, format_type(a.atttypid, a.atttypmod), a.attnotnull, col_description(a.attrelid, a.attnum) \
             FROM pg_attribute a WHERE a.attrelid = ANY({arr}) AND a.attnum > 0 AND NOT a.attisdropped ORDER BY a.attrelid, a.attnum"
        ),
    )
    .await?;
    for r in &cols {
        let Some(&i) = oid_key.get(&get(r, 0)).and_then(|k| index.get(k)) else {
            continue;
        };
        tables[i].columns.push(ErColumn {
            name: get(r, 1),
            data_type: get(r, 2),
            nullable: !truthy(&get(r, 3)),
            comment: opt(r, 4),
            ..Default::default()
        });
    }

    let mut fks = Vec::new();
    for r in &cons {
        let Some(key) = oid_key.get(&get(r, 0)).cloned() else {
            continue;
        };
        let columns = split1(&get(r, 4));
        match get(r, 1).as_str() {
            "p" => add_keys(&mut tables, &index, &key, true, columns),
            "u" => add_keys(&mut tables, &index, &key, false, columns),
            "f" => {
                let Some(to) = oid_key.get(&get(r, 3)).cloned() else {
                    continue;
                };
                fks.push(RawForeignKey {
                    name: get(r, 2),
                    from: key,
                    from_columns: columns,
                    to,
                    to_columns: split1(&get(r, 5)),
                    on_update: FkAction::parse(&get(r, 6)),
                    on_delete: FkAction::parse(&get(r, 7)),
                });
            }
            _ => {}
        }
    }
    // Unique indexes that are not constraints (full ones only: no expression, no WHERE).
    let uix = query(
        conn,
        &format!(
            "SELECT i.indrelid, array_to_string(ARRAY(SELECT a.attname FROM unnest(i.indkey::int2[]) WITH ORDINALITY u(num, ord) \
               JOIN pg_attribute a ON a.attrelid = i.indrelid AND a.attnum = u.num \
               WHERE u.ord <= coalesce((to_jsonb(i) ->> 'indnkeyatts')::int, i.indnatts) ORDER BY u.ord), E'\\x01') \
             FROM pg_index i WHERE i.indrelid = ANY({arr}) AND i.indisunique AND NOT i.indisprimary \
             AND i.indpred IS NULL AND i.indexprs IS NULL"
        ),
    )
    .await?;
    for r in &uix {
        let Some(key) = oid_key.get(&get(r, 0)).cloned() else {
            continue;
        };
        add_keys(&mut tables, &index, &key, false, split1(&get(r, 1)));
    }
    for t in &mut tables {
        t.uniques.sort();
    }
    Ok((tables, fks, notes))
}

// ---------------------------------------------------------------------------------------
// MySQL
// ---------------------------------------------------------------------------------------

/// MySQL tables of the database shown have no schema; tables of other databases (reached by a
/// cross-database foreign key) carry their database as the schema.
fn my_key(database: &str, schema: &str, name: &str) -> TableKey {
    TableKey::new((schema != database).then_some(schema), name)
}

async fn mysql(
    conn: &dyn RelationalConnection,
    database: &str,
) -> DbResult<(Vec<ErTable>, Vec<RawForeignKey>, Vec<String>)> {
    let d = DbKind::Mysql;
    let db = string_literal(d, database);
    let rows = query(
        conn,
        &format!(
            "SELECT TABLE_SCHEMA, TABLE_NAME, TABLE_COMMENT, TABLE_ROWS, TABLE_TYPE FROM information_schema.TABLES \
             WHERE TABLE_SCHEMA = {db} ORDER BY TABLE_NAME"
        ),
    )
    .await?;
    let mut views = 0;
    let mut tables = Vec::new();
    for r in &rows {
        if get(r, 4) != "BASE TABLE" {
            views += 1;
            continue;
        }
        tables.push(ErTable {
            key: my_key(database, &get(r, 0), &get(r, 1)),
            comment: opt(r, 2),
            rows: rows_estimate(&get(r, 3)),
            ..Default::default()
        });
    }
    let mut notes = Vec::new();
    if views > 0 {
        notes.push(tr!(ER_VIEWS_NOT_SHOWN, n = views));
    }

    // Foreign keys of this database, and those of other databases that point into it.
    let fk_rows = query(
        conn,
        &format!(
            "SELECT k.TABLE_SCHEMA, k.TABLE_NAME, k.CONSTRAINT_NAME, k.COLUMN_NAME, k.REFERENCED_TABLE_SCHEMA, \
             k.REFERENCED_TABLE_NAME, k.REFERENCED_COLUMN_NAME, r.UPDATE_RULE, r.DELETE_RULE \
             FROM information_schema.KEY_COLUMN_USAGE k JOIN information_schema.REFERENTIAL_CONSTRAINTS r \
             ON r.CONSTRAINT_SCHEMA = k.CONSTRAINT_SCHEMA AND r.CONSTRAINT_NAME = k.CONSTRAINT_NAME AND r.TABLE_NAME = k.TABLE_NAME \
             WHERE k.REFERENCED_TABLE_NAME IS NOT NULL AND (k.TABLE_SCHEMA = {db} OR k.REFERENCED_TABLE_SCHEMA = {db}) \
             ORDER BY k.TABLE_SCHEMA, k.TABLE_NAME, k.CONSTRAINT_NAME, k.ORDINAL_POSITION"
        ),
    )
    .await?;
    let mut fks: Vec<RawForeignKey> = Vec::new();
    let mut outside: BTreeSet<(String, String)> = BTreeSet::new();
    for r in &fk_rows {
        let (schema, table, name) = (get(r, 0), get(r, 1), get(r, 2));
        let (rschema, rtable) = (get(r, 4), get(r, 5));
        for (s, t) in [(&schema, &table), (&rschema, &rtable)] {
            if s != database {
                outside.insert((s.clone(), t.clone()));
            }
        }
        let from = my_key(database, &schema, &table);
        if let Some(fk) = fks.last_mut().filter(|f| f.from == from && f.name == name) {
            fk.from_columns.push(get(r, 3));
            fk.to_columns.push(get(r, 6));
            continue;
        }
        fks.push(RawForeignKey {
            name,
            from,
            from_columns: vec![get(r, 3)],
            to: my_key(database, &rschema, &rtable),
            to_columns: vec![get(r, 6)],
            on_update: FkAction::parse(&get(r, 7)),
            on_delete: FkAction::parse(&get(r, 8)),
        });
    }
    let mut scope = format!("TABLE_SCHEMA = {db}");
    if !outside.is_empty() {
        let list: Vec<String> = outside
            .iter()
            .map(|(s, t)| format!("({}, {})", string_literal(d, s), string_literal(d, t)))
            .collect();
        let pairs = list.join(", ");
        let rows = query(
            conn,
            &format!(
                "SELECT TABLE_SCHEMA, TABLE_NAME, TABLE_COMMENT, TABLE_ROWS FROM information_schema.TABLES \
                 WHERE (TABLE_SCHEMA, TABLE_NAME) IN ({pairs})"
            ),
        )
        .await?;
        for r in &rows {
            tables.push(ErTable {
                key: my_key(database, &get(r, 0), &get(r, 1)),
                comment: opt(r, 2),
                rows: rows_estimate(&get(r, 3)),
                external: true,
                ..Default::default()
            });
        }
        scope = format!("{scope} OR (TABLE_SCHEMA, TABLE_NAME) IN ({pairs})");
    }
    let index: HashMap<TableKey, usize> = tables
        .iter()
        .enumerate()
        .map(|(i, t)| (t.key.clone(), i))
        .collect();

    let cols = query(
        conn,
        &format!(
            "SELECT TABLE_SCHEMA, TABLE_NAME, COLUMN_NAME, COLUMN_TYPE, IS_NULLABLE, COLUMN_COMMENT FROM information_schema.COLUMNS \
             WHERE {scope} ORDER BY TABLE_SCHEMA, TABLE_NAME, ORDINAL_POSITION"
        ),
    )
    .await?;
    for r in &cols {
        let Some(&i) = index.get(&my_key(database, &get(r, 0), &get(r, 1))) else {
            continue;
        };
        tables[i].columns.push(ErColumn {
            name: get(r, 2),
            data_type: get(r, 3),
            nullable: get(r, 4) == "YES",
            comment: opt(r, 5),
            ..Default::default()
        });
    }

    // Primary key and unique indexes (an expression part makes the index useless here).
    let keys = query(
        conn,
        &format!(
            "SELECT TABLE_SCHEMA, TABLE_NAME, INDEX_NAME, COLUMN_NAME FROM information_schema.STATISTICS \
             WHERE NON_UNIQUE = 0 AND ({scope}) ORDER BY TABLE_SCHEMA, TABLE_NAME, INDEX_NAME, SEQ_IN_INDEX"
        ),
    )
    .await?;
    let mut grouped: BTreeMap<(TableKey, String), Option<Vec<String>>> = BTreeMap::new();
    for r in &keys {
        let entry = grouped
            .entry((my_key(database, &get(r, 0), &get(r, 1)), get(r, 2)))
            .or_insert_with(|| Some(Vec::new()));
        match (entry.as_mut(), opt(r, 3)) {
            (Some(list), Some(c)) => list.push(c),
            _ => *entry = None,
        }
    }
    for ((key, index_name), columns) in grouped {
        if let Some(columns) = columns {
            add_keys(&mut tables, &index, &key, index_name == "PRIMARY", columns);
        }
    }
    for t in &mut tables {
        t.uniques.sort();
    }
    Ok((tables, fks, notes))
}

// ---------------------------------------------------------------------------------------
// SQLite
// ---------------------------------------------------------------------------------------

async fn sqlite(
    conn: &dyn RelationalConnection,
    database: &str,
) -> DbResult<(Vec<ErTable>, Vec<RawForeignKey>, Vec<String>)> {
    let d = DbKind::Sqlite;
    let db = if database.is_empty() {
        "main"
    } else {
        database
    };
    let s = quote(d, db);
    let lit = string_literal(d, db);
    let user_tables = "m.type = 'table' AND m.name NOT LIKE 'sqlite\\_%' ESCAPE '\\'";
    let master = query(conn, &format!("SELECT m.name, m.type, m.sql FROM {s}.sqlite_master m WHERE m.type IN ('table', 'view') ORDER BY m.name")).await?;
    let mut views = 0;
    let mut tables: Vec<ErTable> = Vec::new();
    let mut parsed: HashMap<String, sqlite_parse::ParsedTable> = HashMap::new();
    for r in &master {
        let name = get(r, 0);
        if get(r, 1) == "view" {
            views += 1;
            continue;
        }
        if name.starts_with("sqlite_") {
            continue;
        }
        if let Some(p) = sqlite_parse::parse_table(&get(r, 2)) {
            parsed.insert(name.to_ascii_lowercase(), p);
        }
        tables.push(ErTable {
            key: TableKey::new(None, &name),
            ..Default::default()
        });
    }
    let mut notes = Vec::new();
    if views > 0 {
        notes.push(tr!(ER_VIEWS_NOT_SHOWN, n = views));
    }
    // Names as written in REFERENCES may differ in case from the table's.
    let by_lower: HashMap<String, usize> = tables
        .iter()
        .enumerate()
        .map(|(i, t)| (t.key.name.to_ascii_lowercase(), i))
        .collect();

    let cols = query(
        conn,
        &format!(
            "SELECT m.name, p.name, p.type, p.\"notnull\", p.pk FROM {s}.sqlite_master m JOIN pragma_table_info(m.name, {lit}) p \
             WHERE {user_tables} ORDER BY m.name, p.cid"
        ),
    )
    .await?;
    let mut pk: HashMap<usize, Vec<(u32, String)>> = HashMap::new();
    for r in &cols {
        let Some(&i) = by_lower.get(&get(r, 0).to_ascii_lowercase()) else {
            continue;
        };
        let name = get(r, 1);
        if let Some(k) = get(r, 4).parse::<u32>().ok().filter(|k| *k > 0) {
            pk.entry(i).or_default().push((k, name.clone()));
        }
        tables[i].columns.push(ErColumn {
            name,
            data_type: get(r, 2),
            nullable: get(r, 3) != "1",
            ..Default::default()
        });
    }
    for (i, mut k) in pk {
        k.sort();
        let t = &mut tables[i];
        t.primary_key = k.into_iter().map(|(_, n)| n).collect();
        // `id INTEGER PRIMARY KEY` is the rowid: never NULL even without NOT NULL.
        if let [only] = t.primary_key.as_slice() {
            let only = only.clone();
            if let Some(c) = t
                .columns
                .iter_mut()
                .find(|c| c.name == only && c.data_type.eq_ignore_ascii_case("integer"))
            {
                c.nullable = false;
            }
        }
    }

    let uix = query(
        conn,
        &format!(
            "SELECT m.name, il.name, ii.name FROM {s}.sqlite_master m JOIN pragma_index_list(m.name, {lit}) il \
             JOIN pragma_index_info(il.name, {lit}) ii WHERE {user_tables} AND il.\"unique\" = 1 AND il.partial = 0 AND il.origin <> 'pk' \
             ORDER BY m.name, il.name, ii.seqno"
        ),
    )
    .await?;
    let mut grouped: BTreeMap<(usize, String), Option<Vec<String>>> = BTreeMap::new();
    for r in &uix {
        let Some(&i) = by_lower.get(&get(r, 0).to_ascii_lowercase()) else {
            continue;
        };
        let entry = grouped
            .entry((i, get(r, 1)))
            .or_insert_with(|| Some(Vec::new()));
        match (entry.as_mut(), opt(r, 2)) {
            (Some(list), Some(c)) => list.push(c),
            _ => *entry = None,
        }
    }
    for ((i, _), columns) in grouped {
        if let Some(columns) = columns.filter(|c| !c.is_empty()) {
            if !tables[i].uniques.contains(&columns) {
                tables[i].uniques.push(columns);
            }
        }
    }
    for t in &mut tables {
        t.uniques.sort();
    }

    let fk_rows = query(
        conn,
        &format!(
            "SELECT m.name, f.id, f.\"table\", f.\"from\", f.\"to\", f.on_update, f.on_delete FROM {s}.sqlite_master m \
             JOIN pragma_foreign_key_list(m.name, {lit}) f WHERE {user_tables} ORDER BY m.name, f.id, f.seq"
        ),
    )
    .await?;
    let mut fks: Vec<RawForeignKey> = Vec::new();
    let mut last: Option<(String, String)> = None;
    for r in &fk_rows {
        let Some(&i) = by_lower.get(&get(r, 0).to_ascii_lowercase()) else {
            continue;
        };
        let from = tables[i].key.clone();
        let id = (from.name.clone(), get(r, 1));
        let to_written = get(r, 2);
        let to_index = by_lower.get(&to_written.to_ascii_lowercase()).copied();
        let to = to_index
            .map(|j| tables[j].key.clone())
            .unwrap_or_else(|| TableKey::new(None, &to_written));
        // Column names as the tables spell them.
        let spell = |t: Option<usize>, c: &str| -> String {
            t.and_then(|t| {
                tables[t]
                    .columns
                    .iter()
                    .find(|x| x.name.eq_ignore_ascii_case(c))
                    .map(|x| x.name.clone())
            })
            .unwrap_or_else(|| c.to_owned())
        };
        let from_col = spell(Some(i), &get(r, 3));
        let to_col = opt(r, 4).map(|c| spell(to_index, &c));
        if last.as_ref() == Some(&id) {
            if let Some(fk) = fks.last_mut() {
                fk.from_columns.push(from_col);
                if let Some(c) = to_col {
                    fk.to_columns.push(c);
                }
            }
            continue;
        }
        last = Some(id);
        fks.push(RawForeignKey {
            name: String::new(),
            from,
            from_columns: vec![from_col],
            to,
            to_columns: to_col.into_iter().collect(),
            on_update: FkAction::parse(&get(r, 5)),
            on_delete: FkAction::parse(&get(r, 6)),
        });
    }
    for fk in &mut fks {
        // `REFERENCES t` without columns: the referenced table's primary key.
        if fk.to_columns.is_empty() {
            if let Some(t) = tables.iter().find(|t| t.key == fk.to) {
                fk.to_columns = t.primary_key.clone();
            }
        }
        // Constraint names live only in the CREATE TABLE text.
        if let Some(p) = parsed.get(&fk.from.name.to_ascii_lowercase()) {
            let same = |a: &[String], b: &[String]| {
                a.len() == b.len() && a.iter().zip(b).all(|(x, y)| x.eq_ignore_ascii_case(y))
            };
            fk.name = p
                .foreign_keys
                .iter()
                .find(|f| {
                    f.table.eq_ignore_ascii_case(&fk.to.name) && same(&f.columns, &fk.from_columns)
                })
                .map(|f| f.name.clone())
                .or_else(|| {
                    (fk.from_columns.len() == 1)
                        .then(|| {
                            p.columns
                                .iter()
                                .find(|c| c.name.eq_ignore_ascii_case(&fk.from_columns[0]))
                                .and_then(|c| c.fk_name.clone())
                        })
                        .flatten()
                })
                .unwrap_or_default();
        }
    }
    // Keys to tables that do not exist (SQLite allows them): not drawn, mentioned.
    let missing: Vec<String> = fks
        .iter()
        .filter(|f| !tables.iter().any(|t| t.key == f.to))
        .map(|f| format!("{} → {}", f.from.name, f.to.name))
        .collect();
    if !missing.is_empty() {
        notes.push(tr!(
            ER_TABLES_REFERENCED_MISSING_COUNT_FOREIGN,
            missing_count = missing.len(),
            missing = missing.join(trs!(ER_LIST_SEP))
        ));
        fks.retain(|f| tables.iter().any(|t| t.key == f.to));
    }
    Ok((tables, fks, notes))
}
