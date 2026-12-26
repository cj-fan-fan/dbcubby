//! Reading a table into a backup: its record (columns, key, DDL, designer model, what hangs
//! on it) and its rows. PostgreSQL, MySQL, SQLite. The caller owns the transaction (a
//! consistent read for snapshots, the statement's own transaction for rows about to change).

use std::sync::atomic::{AtomicBool, Ordering};

use super::format::{Attach, ColDef, InboundFk, LeftOut, Named, Relation, TableRec, Trigger, Writer};
use super::scope::{tokens, RowSel};
use crate::agent::guard::sql::Tok;
use crate::drivers::{DbKind, RelationalConnection, TableRef};
use crate::error::{DbError, DbResult};
use crate::transfer::dump::{get, query, strip_definer};
use crate::transfer::sqlgen::{quote, string_literal, table_name};
use crate::value::{RawValue, RowBatch};

type Row = Vec<Option<String>>;

/// The name SQLite rows carry their rowid under when the table has no INTEGER PRIMARY KEY.
pub const SQLITE_ROWID: &str = "rowid";

/// A table to read: database (MySQL / SQLite schema name; PostgreSQL the connection's
/// database), schema (PostgreSQL), name.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Tbl {
    pub database: String,
    pub schema: Option<String>,
    pub name: String,
}

impl Tbl {
    pub fn qualified(&self, kind: DbKind) -> String {
        match kind {
            DbKind::Postgres => table_name(kind, Some(self.schema.as_deref().unwrap_or("public")), &self.name),
            DbKind::Mysql | DbKind::Sqlite => {
                let db = if self.database.is_empty() && kind == DbKind::Sqlite {
                    "main"
                } else {
                    &self.database
                };
                if db.is_empty() {
                    quote(kind, &self.name)
                } else {
                    format!("{}.{}", quote(kind, db), quote(kind, &self.name))
                }
            }
            _ => quote(kind, &self.name),
        }
    }

    pub fn table_ref(&self) -> TableRef {
        TableRef {
            database: self.database.clone(),
            schema: self.schema.clone(),
            name: self.name.clone(),
        }
    }

    pub fn display(&self) -> String {
        match &self.schema {
            Some(s) => format!("{s}.{}", self.name),
            None => self.name.clone(),
        }
    }
}

fn lit(kind: DbKind, s: &str) -> String {
    string_literal(kind, s)
}

fn one(rows: &[Row]) -> Option<String> {
    rows.first().and_then(|r| r.first().cloned().flatten())
}

/// Reads everything about a table except its rows.
pub async fn table_rec(conn: &dyn RelationalConnection, kind: DbKind, t: &Tbl) -> DbResult<TableRec> {
    // Read anew each time (what the caller has asked ahead on `conn` itself counts).
    let conn = &crate::drivers::ahead::Ahead::new(conn);
    let back = crate::plain_strings::read(conn, kind).await?;
    let r = Box::pin(table_rec_in(conn, kind, t)).await;
    back.end(conn).await;
    r
}

async fn table_rec_in(conn: &dyn RelationalConnection, kind: DbKind, t: &Tbl) -> DbResult<TableRec> {
    ahead(conn, kind, std::slice::from_ref(t)).await;
    let mut rec = match kind {
        DbKind::Postgres => pg_rec(conn, t).await?,
        DbKind::Mysql => mysql_rec(conn, t).await?,
        DbKind::Sqlite => sqlite_rec(conn, t).await?,
        _ => return Err(DbError::unsupported(tr!(BACKUP_UNSUPPORTED, kind = kind.display_name()))),
    };
    // The designer's model, for structure differences on restore. Best effort: a table the
    // designer can't read still backs up.
    if let Ok(l) = crate::design::read::load(conn, kind, &t.table_ref()).await {
        rec.design = serde_json::to_value(&l.design).ok();
        // (Read as values whatever the server: see `restore::old_defaults`.)
        rec.defaults_as_values = kind == DbKind::Mysql;
    }
    // (What the server said last about the setting: [`table_rec`] has it read as on.)
    rec.standard_strings = kind == DbKind::Postgres && has_backslash(&rec) && conn.standard_strings();
    Ok(rec)
}

/// A definition in it has a backslash, so what it means depends on the setting it was written for.
pub fn has_backslash(rec: &TableRec) -> bool {
    // (JSON writes a backslash as two.)
    rec.ddl.contains('\\') || serde_json::to_string(&rec.attach).is_ok_and(|s| s.contains("\\\\"))
}

/// Asks what [`table_rec`] will ask about these tables, in as few round trips as it takes: the
/// tables themselves, then what hangs on them. `conn`: an [`crate::drivers::ahead::Ahead`] (else
/// this does nothing).
pub async fn ahead(conn: &dyn RelationalConnection, kind: DbKind, tables: &[Tbl]) {
    if !conn.one_trip() || tables.is_empty() {
        return;
    }
    conn.ahead(tables.iter().flat_map(|t| own_sql(kind, t)).collect()).await;
    let mut more = Vec::new();
    for t in tables {
        more.extend(hanging_sql(conn, kind, t).await);
    }
    conn.ahead(more).await;
}

/// The queries [`table_rec`] asks about a table whatever the answers are, in its order.
pub fn own_sql(kind: DbKind, t: &Tbl) -> Vec<String> {
    let mut out = match kind {
        DbKind::Postgres => {
            let schema = t.schema.as_deref().unwrap_or("public");
            let mut v = pg_sql(schema, &t.name).to_vec();
            v.splice(2..2, crate::transfer::dump::postgres_table_ddl_sql(schema, &t.name));
            v
        }
        DbKind::Mysql => mysql_sql(t).to_vec(),
        _ => return Vec::new(),
    };
    out.extend(crate::design::read::table_sql(kind, &t.table_ref()));
    out
}

/// The ones about its views, sequences and triggers, known from the answers to [`own_sql`].
async fn hanging_sql(conn: &dyn RelationalConnection, kind: DbKind, t: &Tbl) -> Vec<String> {
    let names = |rows: DbResult<Vec<Row>>, i: usize| rows.unwrap_or_default().iter().map(|r| get(r, i)).collect::<Vec<_>>();
    match kind {
        DbKind::Postgres => {
            let [.., views, seqs, _] = pg_sql(t.schema.as_deref().unwrap_or("public"), &t.name);
            let mut out: Vec<String> = names(query(conn, &views).await, 6).iter().map(|oid| pg_view_grants_sql(oid)).collect();
            out.extend(names(query(conn, &seqs).await, 1).iter().map(|s| pg_seq_value_sql(s)));
            out
        }
        DbKind::Mysql => {
            let [.., triggers, inbound, views, _, _] = mysql_sql(t);
            let mut out: Vec<String> = names(query(conn, &triggers).await, 0).iter().map(|n| mysql_trigger_sql(&t.database, n)).collect();
            out.extend(names(query(conn, &inbound).await, 0).into_iter().map(|name| mysql_create_sql(&Tbl { name, ..t.clone() })));
            out.extend(names(query(conn, &views).await, 0).iter().map(|v| mysql_view_sql(&t.database, v)));
            out
        }
        _ => Vec::new(),
    }
}

/// The queries about the table itself that [`pg_rec`] asks, in its order (the DDL's come after
/// the second).
fn pg_sql(schema: &str, name: &str) -> [String; 11] {
    let d = DbKind::Postgres;
    let qn = table_name(d, Some(schema), name);
    let rel = format!("{}::regclass", lit(d, &qn));
    [
        format!(
            "SELECT a.attname, format_type(a.atttypid, a.atttypmod), coalesce(to_jsonb(a) ->> 'attgenerated', ''), \
             coalesce(to_jsonb(a) ->> 'attidentity', '') FROM pg_attribute a WHERE a.attrelid = {rel} \
             AND a.attnum > 0 AND NOT a.attisdropped ORDER BY a.attnum"
        ),
        format!(
            "SELECT array_to_string(ARRAY(SELECT a.attname FROM unnest(i.indkey) WITH ORDINALITY k(n, o) \
             JOIN pg_attribute a ON a.attrelid = i.indrelid AND a.attnum = k.n ORDER BY k.o), E'\\x01'), \
             i.indisprimary, (SELECT bool_and(a.attnotnull) FROM pg_attribute a WHERE a.attrelid = i.indrelid AND a.attnum = ANY(i.indkey)) \
             FROM pg_index i WHERE i.indrelid = {rel} AND i.indisunique AND i.indisvalid AND i.indpred IS NULL AND i.indexprs IS NULL \
             AND 0 <> ALL(i.indkey) ORDER BY i.indisprimary DESC, i.indexrelid"
        ),
        format!(
            "SELECT CASE WHEN x.grantee = 0 THEN 'PUBLIC' ELSE quote_ident(pg_get_userbyid(x.grantee)) END, \
             x.privilege_type, x.is_grantable FROM pg_class c, aclexplode(c.relacl) x WHERE c.oid = {rel} \
             AND x.grantee <> c.relowner ORDER BY 1, 2"
        ),
        format!(
            "SELECT a.attname, CASE WHEN x.grantee = 0 THEN 'PUBLIC' ELSE quote_ident(pg_get_userbyid(x.grantee)) END, \
             x.privilege_type, x.is_grantable FROM pg_attribute a, aclexplode(a.attacl) x WHERE a.attrelid = {rel} \
             AND a.attnum > 0 AND NOT a.attisdropped ORDER BY 1, 2, 3"
        ),
        format!(
            "SELECT c.relrowsecurity, c.relforcerowsecurity, obj_description(c.oid, 'pg_class'), c.relkind, \
             (SELECT json_agg(n.nspname || '.' || p.relname ORDER BY i.inhseqno) FROM pg_inherits i JOIN pg_class p ON p.oid = i.inhparent \
              JOIN pg_namespace n ON n.oid = p.relnamespace WHERE i.inhrelid = c.oid)::text, \
             (SELECT json_agg(n.nspname || '.' || f.relname ORDER BY f.relname) FROM pg_inherits i JOIN pg_class f ON f.oid = i.inhrelid \
              JOIN pg_namespace n ON n.oid = f.relnamespace WHERE i.inhparent = c.oid AND f.relkind = 'f')::text \
             FROM pg_class c WHERE c.oid = {rel}"
        ),
        format!(
            "SELECT p.policyname, p.permissive, (SELECT string_agg(CASE WHEN x = 'public' THEN 'PUBLIC' ELSE quote_ident(x) END, ', ') \
             FROM unnest(p.roles) x), p.cmd, p.qual, p.with_check FROM pg_policies p WHERE p.schemaname = {} AND p.tablename = {} \
             ORDER BY p.policyname",
            lit(d, schema),
            lit(d, name)
        ),
        format!(
            "SELECT t.tgname, pg_get_triggerdef(t.oid), t.tgenabled <> 'D' FROM pg_trigger t \
             WHERE t.tgrelid = {rel} AND NOT t.tgisinternal ORDER BY t.tgname"
        ),
        format!(
            "SELECT n.nspname, c.relname, k.conname, pg_get_constraintdef(k.oid) FROM pg_constraint k \
             JOIN pg_class c ON c.oid = k.conrelid JOIN pg_namespace n ON n.oid = c.relnamespace \
             WHERE k.contype = 'f' AND k.confrelid = {rel} AND k.conrelid <> {rel} ORDER BY 1, 2, 3"
        ),
        format!(
            "WITH RECURSIVE v(oid, lvl) AS ( \
               SELECT DISTINCT r.ev_class, 1 FROM pg_depend dp JOIN pg_rewrite r ON r.oid = dp.objid \
               WHERE dp.refobjid = {rel} AND dp.classid = 'pg_rewrite'::regclass AND r.ev_class <> {rel} \
               UNION SELECT DISTINCT r.ev_class, v.lvl + 1 FROM v JOIN pg_depend dp ON dp.refobjid = v.oid \
               JOIN pg_rewrite r ON r.oid = dp.objid WHERE dp.classid = 'pg_rewrite'::regclass AND r.ev_class <> v.oid AND v.lvl < 20) \
             SELECT n.nspname, c.relname, c.relkind, pg_get_viewdef(c.oid), max(v.lvl), coalesce(array_to_string(c.reloptions, ', '), ''), c.oid \
             FROM v JOIN pg_class c ON c.oid = v.oid JOIN pg_namespace n ON n.oid = c.relnamespace \
             GROUP BY n.nspname, c.relname, c.relkind, c.oid, c.reloptions ORDER BY max(v.lvl), 1, 2"
        ),
        format!(
            "SELECT a.attname, pg_get_serial_sequence({}, a.attname) FROM pg_attribute a WHERE a.attrelid = {rel} \
             AND a.attnum > 0 AND NOT a.attisdropped AND pg_get_serial_sequence({}, a.attname) IS NOT NULL",
            lit(d, &qn),
            lit(d, &qn)
        ),
        format!(
            "SELECT pubname FROM pg_publication_tables WHERE schemaname = {} AND tablename = {} ORDER BY 1",
            lit(d, schema),
            lit(d, name)
        ),
    ]
}

fn pg_view_grants_sql(oid: &str) -> String {
    format!(
                "SELECT CASE WHEN x.grantee = 0 THEN 'PUBLIC' ELSE quote_ident(pg_get_userbyid(x.grantee)) END, x.privilege_type \
                 FROM pg_class c, aclexplode(c.relacl) x WHERE c.oid = {oid} AND x.grantee <> c.relowner")
}

fn pg_seq_value_sql(seq: &str) -> String {
    format!("SELECT last_value, is_called FROM {seq}")
}

async fn pg_rec(conn: &dyn RelationalConnection, t: &Tbl) -> DbResult<TableRec> {
    let d = DbKind::Postgres;
    let schema = t.schema.clone().unwrap_or_else(|| "public".into());
    let qn = table_name(d, Some(&schema), &t.name);
    let [cols_sql, keys_sql, grants_sql, col_grants_sql, flags_sql, policies_sql, triggers_sql, inbound_sql, views_sql, seq_sql, pubs_sql] = pg_sql(&schema, &t.name);
    let cols = query(conn, &cols_sql).await?;
    if cols.is_empty() {
        return Err(DbError::query(tr!(TRANSFER_TABLE_TABLE_NOT_FOUND, table = t.name)));
    }
    let columns: Vec<ColDef> = cols
        .iter()
        .filter(|r| get(r, 2).is_empty())
        .map(|r| ColDef {
            name: get(r, 0),
            type_name: get(r, 1),
            generated: false,
            identity_always: get(r, 3) == "a",
            exact: false,
        })
        .collect();
    let keys = query(conn, &keys_sql).await?;
    let key = keys
        .iter()
        .filter(|r| get(r, 1) == "t" || get(r, 2) == "t")
        .map(|r| get(r, 0).split('\u{1}').map(str::to_owned).collect::<Vec<String>>())
        // A generated column isn't in the rows: such a key can't match them.
        .find(|k| k.iter().all(|c| columns.iter().any(|d| &d.name == c)))
        .unwrap_or_default();
    let ddl = crate::transfer::dump::postgres_table_ddl(conn, &schema, &t.name).await?;
    let mut a = Attach::default();
    // Privileges (table and columns).
    for r in query(conn, &grants_sql).await?
    {
        a.grants.push(format!(
            "GRANT {} ON TABLE {qn} TO {}{}",
            get(&r, 1),
            get(&r, 0),
            if get(&r, 2) == "t" { " WITH GRANT OPTION" } else { "" }
        ));
    }
    for r in query(conn, &col_grants_sql).await?
    {
        a.grants.push(format!(
            "GRANT {} ({}) ON TABLE {qn} TO {}{}",
            get(&r, 2),
            quote(d, &get(&r, 0)),
            get(&r, 1),
            if get(&r, 3) == "t" { " WITH GRANT OPTION" } else { "" }
        ));
    }
    let mut relation = Relation::default();
    let flags = query(conn, &flags_sql).await?;
    if let Some(f) = flags.first() {
        a.rls = get(f, 0) == "t";
        a.rls_forced = get(f, 1) == "t";
        a.comment = f.get(2).cloned().flatten();
        let names = |i: usize| serde_json::from_str::<Vec<String>>(&get(f, i)).unwrap_or_default();
        relation = Relation { partitioned: get(f, 3) == "p", parents: names(4), left_out: Vec::new() };
        if !names(5).is_empty() {
            relation.left_out.push(LeftOut { why: "foreignTable".into(), tables: names(5) });
        }
    }
    for r in query(conn, &policies_sql).await?
    {
        let mut sql = format!(
            "CREATE POLICY {} ON {qn} AS {} FOR {} TO {}",
            quote(d, &get(&r, 0)),
            get(&r, 1),
            get(&r, 3),
            if get(&r, 2).is_empty() { "PUBLIC".to_owned() } else { get(&r, 2) }
        );
        if let Some(q) = r.get(4).cloned().flatten() {
            sql.push_str(&format!(" USING ({q})"));
        }
        if let Some(c) = r.get(5).cloned().flatten() {
            sql.push_str(&format!(" WITH CHECK ({c})"));
        }
        a.policies.push(Named { name: get(&r, 0), sql, extra: Vec::new() });
    }
    for r in query(conn, &triggers_sql).await?
    {
        a.triggers.push(Trigger { name: get(&r, 0), sql: get(&r, 1), enabled: get(&r, 2) == "t" });
    }
    for r in query(conn, &inbound_sql).await?
    {
        let child = table_name(d, Some(&get(&r, 0)), &get(&r, 1));
        a.inbound_fks.push(InboundFk {
            schema: Some(get(&r, 0)),
            table: get(&r, 1),
            name: get(&r, 2),
            sql: format!("ALTER TABLE {child} ADD CONSTRAINT {} {}", quote(d, &get(&r, 2)), get(&r, 3)),
        });
    }
    for r in query(conn, &views_sql).await?
    {
        let vq = table_name(d, Some(&get(&r, 0)), &get(&r, 1));
        let opts = get(&r, 5);
        let with = if opts.is_empty() { String::new() } else { format!(" WITH ({opts})") };
        let def = get(&r, 3);
        let def = def.trim().trim_end_matches(';');
        let sql = if get(&r, 2) == "m" {
            format!("CREATE MATERIALIZED VIEW {vq}{with} AS {def}")
        } else {
            format!("CREATE VIEW {vq}{with} AS {def}")
        };
        let mut extra = Vec::new();
        for g in query(conn, &pg_view_grants_sql(&get(&r, 6))).await?
        {
            extra.push(format!("GRANT {} ON TABLE {vq} TO {}", get(&g, 1), get(&g, 0)));
        }
        a.views.push(Named { name: format!("{}.{}", get(&r, 0), get(&r, 1)), sql, extra });
    }
    for r in query(conn, &seq_sql).await?
    {
        let seq = get(&r, 1);
        let v = query(conn, &pg_seq_value_sql(&seq)).await?;
        if let Some(row) = v.first() {
            let mut n: i64 = get(row, 0).parse().unwrap_or(0);
            if get(row, 1) != "t" {
                n -= 1;
            }
            a.sequences.push((seq, n));
        }
    }
    for r in query(conn, &pubs_sql).await
    .unwrap_or_default()
    {
        a.publications.push(get(&r, 0));
    }
    Ok(TableRec {
        standard_strings: false,
        defaults_as_values: false,
        relation: Some(relation),
        schema: Some(schema),
        name: t.name.clone(),
        columns,
        key,
        ddl,
        design: None,
        attach: a,
        partial: None,
        structure_only: false,
        bytes: 0,
        moved: Vec::new(),
        sets: None,
    })
}

/// The queries about the table itself that [`mysql_rec`] asks, in its order.
fn mysql_sql(t: &Tbl) -> [String; 9] {
    let d = DbKind::Mysql;
    let db = &t.database;
    let gq = |what: &str| {
        format!(
            "SELECT GRANTEE, PRIVILEGE_TYPE, IS_GRANTABLE{} FROM information_schema.{what} WHERE TABLE_SCHEMA = {} AND TABLE_NAME = {}",
            if what == "COLUMN_PRIVILEGES" { ", COLUMN_NAME" } else { "" },
            lit(d, db),
            lit(d, &t.name)
        )
    };
    [
        format!(
            "SELECT COLUMN_NAME, COLUMN_TYPE, EXTRA FROM information_schema.COLUMNS WHERE TABLE_SCHEMA = {} AND TABLE_NAME = {} ORDER BY ORDINAL_POSITION",
            lit(d, db),
            lit(d, &t.name)
        ),
        format!(
            "SELECT s.INDEX_NAME, s.COLUMN_NAME, s.SUB_PART IS NULL AND s.COLUMN_NAME IS NOT NULL AND c.IS_NULLABLE = 'NO' \
             FROM information_schema.STATISTICS s LEFT JOIN information_schema.COLUMNS c \
             ON c.TABLE_SCHEMA = s.TABLE_SCHEMA AND c.TABLE_NAME = s.TABLE_NAME AND c.COLUMN_NAME = s.COLUMN_NAME \
             WHERE s.TABLE_SCHEMA = {} AND s.TABLE_NAME = {} AND s.NON_UNIQUE = 0 \
             ORDER BY s.INDEX_NAME = 'PRIMARY' DESC, s.INDEX_NAME, s.SEQ_IN_INDEX",
            lit(d, db),
            lit(d, &t.name)
        ),
        mysql_create_sql(t),
        format!(
            "SELECT ENGINE, AUTO_INCREMENT, TABLE_COMMENT FROM information_schema.TABLES WHERE TABLE_SCHEMA = {} AND TABLE_NAME = {}",
            lit(d, db),
            lit(d, &t.name)
        ),
        format!(
            "SELECT TRIGGER_NAME FROM information_schema.TRIGGERS WHERE EVENT_OBJECT_SCHEMA = {} AND EVENT_OBJECT_TABLE = {} ORDER BY ACTION_ORDER",
            lit(d, db),
            lit(d, &t.name)
        ),
        format!(
            "SELECT TABLE_NAME, CONSTRAINT_NAME FROM information_schema.REFERENTIAL_CONSTRAINTS WHERE CONSTRAINT_SCHEMA = {} \
             AND REFERENCED_TABLE_NAME = {} AND TABLE_NAME <> {} ORDER BY 1, 2",
            lit(d, db),
            lit(d, &t.name),
            lit(d, &t.name)
        ),
        format!(
            "SELECT VIEW_NAME FROM information_schema.VIEW_TABLE_USAGE WHERE TABLE_SCHEMA = {} AND TABLE_NAME = {} AND VIEW_SCHEMA = {} ORDER BY 1",
            lit(d, db),
            lit(d, &t.name),
            lit(d, db)
        ),
        gq("TABLE_PRIVILEGES"),
        gq("COLUMN_PRIVILEGES"),
    ]
}

fn mysql_create_sql(t: &Tbl) -> String {
    format!("SHOW CREATE TABLE {}", t.qualified(DbKind::Mysql))
}

fn mysql_trigger_sql(db: &str, name: &str) -> String {
    let d = DbKind::Mysql;
    format!("SHOW CREATE TRIGGER {}.{}", quote(d, db), quote(d, name))
}

fn mysql_view_sql(db: &str, v: &str) -> String {
    let d = DbKind::Mysql;
    format!("SHOW CREATE VIEW {}.{}", quote(d, db), quote(d, v))
}

fn mysql_columns(cols: &[Row]) -> Vec<ColDef> {
    cols.iter()
        // Generated columns ("VIRTUAL GENERATED", "STORED GENERATED") are computed; a column
        // with an expression default ("DEFAULT_GENERATED", e.g. CURRENT_TIMESTAMP) holds data.
        .filter(|r| {
            let x = get(r, 2).to_ascii_uppercase();
            !(x.contains("VIRTUAL GENERATED") || x.contains("STORED GENERATED"))
        })
        .map(|r| ColDef {
            name: get(r, 0),
            type_name: get(r, 1),
            exact: get(r, 1).trim_start().to_ascii_lowercase().starts_with("float"),
            ..Default::default()
        })
        .collect()
}

/// The columns a backup of the table made now would have. (MySQL: asks for nothing else, as a
/// connection that has locked tables may not read the others.)
pub async fn columns_now(conn: &dyn RelationalConnection, kind: DbKind, t: &Tbl) -> DbResult<Vec<ColDef>> {
    if kind != DbKind::Mysql {
        return Ok(table_rec(conn, kind, t).await?.columns);
    }
    let [cols_sql, ..] = mysql_sql(t);
    Ok(mysql_columns(&query(conn, &cols_sql).await?))
}

async fn mysql_rec(conn: &dyn RelationalConnection, t: &Tbl) -> DbResult<TableRec> {
    let d = DbKind::Mysql;
    let db = &t.database;
    let qn = t.qualified(d);
    let [cols_sql, stats_sql, create_sql, info_sql, triggers_sql, inbound_sql, views_sql, grants_sql, col_grants_sql] = mysql_sql(t);
    let cols = query(conn, &cols_sql).await?;
    if cols.is_empty() {
        return Err(DbError::query(tr!(TRANSFER_TABLE_TABLE_NOT_FOUND, table = t.name)));
    }
    let columns = mysql_columns(&cols);
    let stats = query(conn, &stats_sql).await?;
    let mut key: Vec<String> = Vec::new();
    let mut idx_names: Vec<String> = stats.iter().map(|r| get(r, 0)).collect();
    idx_names.dedup();
    for name in idx_names {
        let parts: Vec<&Row> = stats.iter().filter(|r| get(r, 0) == name).collect();
        // A part that is a prefix or an expression, or can be NULL: the other parts alone
        // don't tell rows apart.
        if parts.iter().all(|r| get(r, 2) == "1" && columns.iter().any(|c| c.name == get(r, 1))) {
            key = parts.iter().map(|r| get(r, 1)).collect();
            break;
        }
    }
    let create = query(conn, &create_sql).await?;
    let ddl = create.first().map(|r| get(r, 1)).unwrap_or_default();
    let mut a = Attach::default();
    let info = query(conn, &info_sql).await?;
    if let Some(r) = info.first() {
        a.engine = r.first().cloned().flatten();
        if let Ok(n) = get(r, 1).parse::<i64>() {
            a.sequences.push((String::new(), n - 1));
        }
        a.comment = r.get(2).cloned().flatten().filter(|c| !c.is_empty());
    }
    for r in query(conn, &triggers_sql).await?
    {
        let name = get(&r, 0);
        let sc = query(conn, &mysql_trigger_sql(db, &name)).await?;
        if let Some(s) = sc.first() {
            a.triggers.push(Trigger { name, sql: strip_definer(&get(s, 2)), enabled: true });
        }
    }
    for r in query(conn, &inbound_sql).await?
    {
        let child = Tbl { database: db.clone(), schema: None, name: get(&r, 0) };
        let cname = get(&r, 1);
        let sc = query(conn, &mysql_create_sql(&child)).await?;
        let text = sc.first().map(|x| get(x, 1)).unwrap_or_default();
        let needle = format!("CONSTRAINT {} FOREIGN KEY", quote(d, &cname));
        if let Some(line) = text.lines().find(|l| l.contains(&needle)) {
            a.inbound_fks.push(InboundFk {
                schema: None,
                table: child.name.clone(),
                name: cname,
                sql: format!("ALTER TABLE {} ADD {}", child.qualified(d), line.trim().trim_end_matches(',')),
            });
        }
    }
    if let Ok(views) = query(conn, &views_sql).await
    {
        for r in views {
            let v = get(&r, 0);
            if let Ok(sc) = query(conn, &mysql_view_sql(db, &v)).await {
                if let Some(s) = sc.first() {
                    a.views.push(Named { name: v, sql: strip_definer(&get(s, 1)), extra: Vec::new() });
                }
            }
        }
    }
    for r in query(conn, &grants_sql).await.unwrap_or_default() {
        a.grants.push(format!(
            "GRANT {} ON {qn} TO {}{}",
            get(&r, 1),
            get(&r, 0),
            if get(&r, 2) == "YES" { " WITH GRANT OPTION" } else { "" }
        ));
    }
    for r in query(conn, &col_grants_sql).await.unwrap_or_default() {
        a.grants.push(format!("GRANT {} ({}) ON {qn} TO {}", get(&r, 1), quote(d, &get(&r, 3)), get(&r, 0)));
    }
    Ok(TableRec {
        standard_strings: false,
        defaults_as_values: false,
        relation: None,
        schema: None,
        name: t.name.clone(),
        columns,
        key,
        ddl,
        design: None,
        attach: a,
        partial: None,
        structure_only: false,
        bytes: 0,
        moved: Vec::new(),
        sets: None,
    })
}

async fn sqlite_rec(conn: &dyn RelationalConnection, t: &Tbl) -> DbResult<TableRec> {
    let d = DbKind::Sqlite;
    let db = if t.database.is_empty() { "main".to_owned() } else { t.database.clone() };
    let qdb = quote(d, &db);
    let master = query(
        conn,
        &format!("SELECT type, name, sql FROM {qdb}.sqlite_master WHERE tbl_name = {} AND sql IS NOT NULL ORDER BY type = 'table' DESC, rowid", lit(d, &t.name)),
    )
    .await?;
    let Some(create) = master.iter().find(|r| get(r, 0) == "table").map(|r| get(r, 2)) else {
        return Err(DbError::query(tr!(TRANSFER_TABLE_TABLE_NOT_FOUND, table = t.name)));
    };
    let cols = query(conn, &format!("PRAGMA {qdb}.table_xinfo({})", lit(d, &t.name))).await?;
    // cid, name, type, notnull, dflt, pk, hidden (2 / 3 = generated)
    let mut columns: Vec<ColDef> = cols
        .iter()
        .filter(|r| !matches!(get(r, 6).as_str(), "2" | "3"))
        .filter(|r| get(r, 6) != "1")
        .map(|r| ColDef { name: get(r, 1), type_name: get(r, 2), ..Default::default() })
        .collect();
    let mut pk: Vec<(i64, String, String)> = cols
        .iter()
        .filter(|r| get(r, 5) != "0" && !get(r, 5).is_empty())
        .map(|r| (get(r, 5).parse().unwrap_or(0), get(r, 1), get(r, 2)))
        .collect();
    pk.sort();
    let without_rowid = crate::design::sqlite_parse::parse_table(&create).is_some_and(|p| p.without_rowid);
    let integer_pk = pk.len() == 1 && pk.first().is_some_and(|p| p.2.eq_ignore_ascii_case("INTEGER"));
    let mut key: Vec<String> = pk.into_iter().map(|p| p.1).collect();
    // A primary key that isn't the rowid may hold NULL here, in any number of rows: the rows
    // are then told apart by their rowid.
    if !key.is_empty() && !without_rowid && !integer_pk {
        let null: Vec<String> = key.iter().map(|k| format!("{} IS NULL", quote(d, k))).collect();
        let sql = format!("SELECT EXISTS (SELECT 1 FROM {} WHERE {})", t.qualified(d), null.join(" OR "));
        if one(&query(conn, &sql).await?).as_deref() != Some("0") {
            key.clear();
        }
    }
    if !without_rowid && !integer_pk && !columns.iter().any(|c| c.name.eq_ignore_ascii_case(SQLITE_ROWID)) {
        // Keep the rowid itself: other rows (and apps) may point at it.
        columns.insert(0, ColDef { name: SQLITE_ROWID.into(), type_name: "INTEGER".into(), ..Default::default() });
        if key.is_empty() {
            key = vec![SQLITE_ROWID.into()];
        }
    }
    let mut ddl = format!("{create};\n");
    let mut a = Attach::default();
    for r in &master {
        match get(r, 0).as_str() {
            "index" => ddl.push_str(&format!("{};\n", get(r, 2))),
            "trigger" => a.triggers.push(Trigger { name: get(r, 1), sql: get(r, 2), enabled: true }),
            _ => {}
        }
    }
    a.views_left_out = sqlite_views(conn, &qdb, &t.name).await;
    if let Ok(seq) = query(
        conn,
        &format!("SELECT seq FROM {qdb}.sqlite_sequence WHERE name = {}", lit(d, &t.name)),
    )
    .await
    {
        if let Some(n) = one(&seq).and_then(|s| s.parse::<i64>().ok()) {
            a.sequences.push((String::new(), n));
        }
    }
    Ok(TableRec {
        standard_strings: false,
        defaults_as_values: false,
        relation: None,
        schema: None,
        name: t.name.clone(),
        columns,
        key,
        ddl,
        design: None,
        attach: a,
        partial: None,
        structure_only: false,
        bytes: 0,
        moved: Vec::new(),
        sets: None,
    })
}

/// SQLite's views that read table `name`, and the views that read those, in the order they
/// were made. SQLite keeps no dependencies: a view counts when its text names one of them.
async fn sqlite_views(conn: &dyn RelationalConnection, qdb: &str, name: &str) -> Vec<Named> {
    let Ok(all) = query(conn, &format!("SELECT name, sql FROM {qdb}.sqlite_master WHERE type = 'view' AND sql IS NOT NULL ORDER BY rowid")).await else {
        return Vec::new();
    };
    let mut reached = vec![name.to_lowercase()];
    let mut views: Vec<Named> = Vec::new();
    loop {
        let before = views.len();
        for r in &all {
            let (v, sql) = (get(r, 0), get(r, 1));
            if views.iter().any(|x| x.name == v) {
                continue;
            }
            let names = tokens(DbKind::Sqlite, &sql).unwrap_or_default();
            let reads = names.iter().any(|t| match &t.tok {
                Tok::Word(w) | Tok::Quoted(w) => reached.contains(&w.to_lowercase()),
                _ => false,
            });
            if reads {
                reached.push(v.to_lowercase());
                views.push(Named { name: v, sql, extra: Vec::new() });
            }
        }
        if views.len() == before {
            break;
        }
    }
    // As made: one that reads another comes after it.
    views.sort_by_key(|v| all.iter().position(|r| get(r, 0) == v.name));
    views
}

/// The SELECT that reads the backed-up columns, optionally only `sel`'s rows, optionally
/// locking them (`FOR UPDATE`, PostgreSQL / MySQL).
pub fn select_sql(kind: DbKind, t: &Tbl, rec: &TableRec, sel: Option<&RowSel>, lock: bool) -> String {
    let cols: Vec<String> = rec
        .columns
        .iter()
        .map(|c| {
            if kind == DbKind::Sqlite && c.name == SQLITE_ROWID {
                "rowid".to_owned()
            } else if c.exact {
                format!("({0} + 0e0) AS {0}", quote(kind, &c.name))
            } else {
                quote(kind, &c.name)
            }
        })
        .collect();
    // PostgreSQL: ONLY this table's own rows; inheritance children and partitions are backed
    // up (and restored) as tables of their own.
    let only = if kind == DbKind::Postgres { "ONLY " } else { "" };
    let mut sql = format!("SELECT {} FROM {only}{}", cols.join(", "), t.qualified(kind));
    if let Some(s) = sel {
        if let Some(a) = &s.alias {
            sql.push_str(&format!(" AS {}", quote(kind, a)));
        }
        sql.push_str(&format!(" WHERE (\n{}\n)", s.where_sql));
        if let Some(tail) = &s.tail {
            sql.push_str(&format!("\n{tail}"));
        }
    } else if !rec.key.is_empty() {
        let k: Vec<String> = rec
            .key
            .iter()
            .map(|c| if kind == DbKind::Sqlite && c == SQLITE_ROWID { "rowid".into() } else { quote(kind, c) })
            .collect();
        sql.push_str(&format!(" ORDER BY {}", k.join(", ")));
    }
    if lock && matches!(kind, DbKind::Postgres | DbKind::Mysql) {
        sql.push_str(" FOR UPDATE");
    }
    sql
}

/// Streams the rows of `sql` into the writer (the current table). Returns the rows written.
pub async fn write_rows(
    conn: &dyn RelationalConnection,
    sql: &str,
    w: &mut Writer,
    cancel: &AtomicBool,
) -> DbResult<u64> {
    write_rows_capped(conn, sql, w, cancel, None).await.map(|(n, _)| n)
}

/// Bytes of a row's values (what the backup holds before compression).
pub fn row_bytes(row: &[RawValue]) -> u64 {
    row.iter()
        .map(|v| match v {
            RawValue::Null => 1,
            RawValue::Text(t) => t.len() as u64 + 2,
            RawValue::Bytes(b) => b.len() as u64 + 2,
            RawValue::Int(_) | RawValue::Real(_) => 8,
        })
        .sum()
}

/// The error when a capture goes over `cap` bytes (the estimate was too low).
pub fn over_cap() -> DbError {
    DbError::query(trs!(BACKUP_DECISION_NEEDED)).with_code("BACKUP_TOO_BIG")
}

/// [`write_rows`] that stops with [`over_cap`] once the values pass `cap` bytes (`*used` counts
/// across tables). Returns rows and bytes.
pub async fn write_rows_capped(
    conn: &dyn RelationalConnection,
    sql: &str,
    w: &mut Writer,
    cancel: &AtomicBool,
    cap: Option<(u64, u64)>,
) -> DbResult<(u64, u64)> {
    let (cap, mut used) = match cap {
        Some((c, u)) => (Some(c), u),
        None => (None, 0),
    };
    let (tx, mut rx) = tokio::sync::mpsc::channel::<RowBatch>(4);
    let produce = conn.stream_rows(sql, tx);
    let consume = async {
        let mut n = 0u64;
        let mut err: Option<DbError> = None;
        while let Some(b) = rx.recv().await {
            if err.is_some() {
                continue;
            }
            if cancel.load(Ordering::Relaxed) {
                err = Some(DbError::query(trs!(BACKUP_CANCELLED)).with_code("BACKUP_CANCELLED"));
                rx.close();
                continue;
            }
            if let RowBatch::Rows(rows) = b {
                n += rows.len() as u64;
                used += rows.iter().map(|r| row_bytes(r)).sum::<u64>();
                if cap.is_some_and(|c| used > c) {
                    err = Some(over_cap());
                    rx.close();
                    continue;
                }
                if let Err(e) = w.rows(&rows) {
                    err = Some(e);
                    rx.close();
                }
            }
        }
        match err {
            Some(e) => Err(e),
            None => Ok((n, used)),
        }
    };
    let (p, c) = tokio::join!(produce, consume);
    let n = c?;
    p?;
    Ok(n)
}

/// MariaDB: the system-versioned tables and sequences of `database`, which a backup doesn't
/// hold yet ([`list_tables`] lists `BASE TABLE`s only), by kind, each list sorted. None on
/// MySQL or other servers. `Err`: they couldn't be read; the snapshot is made as before, a
/// `DROP DATABASE` isn't run (taken for none, they went without a question).
pub async fn not_backed_up(conn: &dyn RelationalConnection, kind: DbKind, database: &str) -> DbResult<Vec<super::format::NotBackedUp>> {
    if kind != DbKind::Mysql {
        return Ok(Vec::new());
    }
    let sql = format!(
        "SELECT TABLE_NAME, TABLE_TYPE FROM information_schema.TABLES WHERE TABLE_SCHEMA = {} AND TABLE_TYPE IN ('SYSTEM VERSIONED', 'SEQUENCE') ORDER BY 1",
        lit(kind, database)
    );
    let rows = query(conn, &sql).await?;
    Ok([("SYSTEM VERSIONED", "systemVersioned"), ("SEQUENCE", "sequence")]
        .into_iter()
        .filter_map(|(ty, what)| {
            let names: Vec<String> = rows.iter().filter(|r| get(r, 1) == ty).map(|r| get(r, 0)).collect();
            (!names.is_empty()).then(|| super::format::NotBackedUp { what: what.into(), names })
        })
        .collect())
}

/// Names of the tables of a database / schema (base tables only).
pub async fn list_tables(conn: &dyn RelationalConnection, kind: DbKind, database: &str, schema: Option<&str>) -> DbResult<Vec<Tbl>> {
    let rows = match kind {
        DbKind::Postgres => query(
            conn,
            &format!(
                "SELECT n.nspname, c.relname FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
                 WHERE c.relkind IN ('r', 'p') AND NOT c.relispartition AND n.nspname NOT IN ('pg_catalog', 'information_schema') \
                 AND n.nspname NOT LIKE 'pg\\_%' {} ORDER BY 1, 2",
                match schema {
                    Some(s) => format!("AND n.nspname = {}", lit(kind, s)),
                    None => String::new(),
                }
            ),
        )
        .await?
        .into_iter()
        .map(|r| (Some(get(&r, 0)), get(&r, 1)))
        .collect::<Vec<_>>(),
        DbKind::Mysql => query(
            conn,
            &format!(
                "SELECT TABLE_NAME FROM information_schema.TABLES WHERE TABLE_SCHEMA = {} AND TABLE_TYPE = 'BASE TABLE' ORDER BY 1",
                lit(kind, database)
            ),
        )
        .await?
        .into_iter()
        .map(|r| (None, get(&r, 0)))
        .collect(),
        DbKind::Sqlite => {
            let db = if database.is_empty() { "main" } else { database };
            query(
                conn,
                &format!(
                    "SELECT name FROM {}.sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite\\_%' ESCAPE '\\' ORDER BY name",
                    quote(kind, db)
                ),
            )
            .await?
            .into_iter()
            .map(|r| (None, get(&r, 0)))
            .collect()
        }
        _ => Vec::new(),
    };
    Ok(rows
        .into_iter()
        .map(|(schema, name)| Tbl { database: database.to_owned(), schema, name })
        .collect())
}
