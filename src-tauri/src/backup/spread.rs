//! PostgreSQL: what changing a table's columns changes besides the table itself. Adding,
//! dropping or retyping a column does the same in every partition and child table below it, and
//! a table with a column of this table's row type loses the values in there. The "before
//! restore" backup reads each restored table on its own, so a restore that would reach further
//! is refused ([`refusal`]): in the preview, and again under the restore's own locks.

use std::collections::{HashMap, HashSet};

use super::capture::Tbl;
use super::follow::{pg_family, Member};
use crate::design::model::{Column, TableDesign};
use crate::drivers::{DbKind, RelationalConnection};
use crate::error::DbResult;
use crate::transfer::dump::{get, query};
use crate::transfer::sqlgen::string_literal;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum How {
    Add,
    Drop,
    Type,
    /// Becomes generated, stops being, or is computed another way.
    Generated,
}

/// A column the restore changes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
    pub column: String,
    pub how: How,
}

/// What going from `now` to `then` (ids aligned) changes in the columns themselves: not their
/// defaults, NOT NULL or comments.
pub fn changes(now: &TableDesign, then: &TableDesign) -> Vec<Change> {
    let change = |c: &Column, how| Change { column: c.name.clone(), how };
    let mut out: Vec<Change> = then.columns.iter().filter(|c| now.column(&c.id).is_none()).map(|c| change(c, How::Add)).collect();
    for c in &now.columns {
        match then.column(&c.id) {
            None => out.push(change(c, How::Drop)),
            Some(b) if c.generated != b.generated => out.push(change(c, How::Generated)),
            Some(b) if crate::design::ddl::type_changed(DbKind::Postgres, c, b) || c.collation != b.collation => out.push(change(c, How::Type)),
            _ => {}
        }
    }
    out
}

/// Why `t` can't get these column changes; `None`: it can. `restored`: the tables there that
/// this restore puts back, with their own changes (each is in the "before restore" backup
/// whole). `in_backup`: whether a table could be ticked too.
pub async fn refusal(
    conn: &dyn RelationalConnection,
    t: &Tbl,
    own: &[Change],
    restored: &[(Tbl, Vec<Change>)],
    in_backup: impl Fn(&Tbl) -> bool,
) -> DbResult<Option<String>> {
    if own.is_empty() {
        return Ok(None);
    }
    let names = |v: &[&Tbl]| {
        let mut v: Vec<String> = v.iter().map(|t| t.display()).collect();
        v.sort();
        v.dedup();
        let more = v.len() > 6;
        v.truncate(6);
        format!("{}{}", v.join(trs!(TRANSFER_LIST_SEP)), if more { "…" } else { "" })
    };
    let family = pg_family(conn, &t.database, t).await?;
    // Rows this account can't see change too, and the backup wouldn't have them.
    let unseen = |m: &&Member| if &m.t == t { m.rls } else { m.hidden() };
    let hidden: Vec<&Tbl> = family.iter().filter(unseen).map(|m| &m.t).collect();
    if !hidden.is_empty() {
        return Ok(Some(tr!(BACKUP_COLUMNS_HIDDEN, tables = names(&hidden))));
    }
    let there = |x: &Tbl| restored.iter().find(|(r, _)| r == x);
    let left: Vec<&Tbl> = family.iter().map(|m| &m.t).filter(|x| *x != t && there(x).is_none()).collect();
    if !left.is_empty() {
        let tables = names(&left);
        return Ok(Some(if left.iter().all(|x| in_backup(x)) { tr!(BACKUP_COLUMNS_BELOW_SELECT, tables) } else { tr!(BACKUP_COLUMNS_BELOW, tables) }));
    }
    let members: Vec<&Tbl> = family.iter().map(|m| &m.t).collect();
    let holders = row_type_holders(conn, &members).await?;
    if !holders.is_empty() {
        return Ok(Some(tr!(BACKUP_COLUMNS_ROW_TYPE, tables = names(&holders.iter().collect::<Vec<_>>()))));
    }
    let up = parents(conn, &members, own).await?;
    // A column that comes from a parent only changes there.
    let mut from: Vec<&Tbl> = Vec::new();
    for c in own {
        for p in up.iter().filter(|p| &p.child == t) {
            let inherited = p.column == c.column || (c.how == How::Add && p.partition);
            if inherited && !there(&p.parent).is_some_and(|(_, v)| v.iter().any(|x| x.column == c.column)) {
                from.push(&p.parent);
            }
        }
    }
    if !from.is_empty() {
        return Ok(Some(tr!(BACKUP_COLUMNS_FROM_PARENT, tables = names(&from))));
    }
    // Changed below in step with the table itself, or the database refuses: each table below has
    // the column from here alone, and (generated) doesn't have it of its own as well.
    let here = columns(conn, &members, own).await?;
    for c in own.iter().filter(|c| matches!(c.how, How::Type | How::Generated)) {
        let other = up.iter().filter(|p| &p.child != t && p.column == c.column && !members.contains(&&p.parent)).map(|p| &p.child);
        let generated = here.iter().find(|x| &x.t == t && x.name == c.column).map(|x| &x.generated);
        let itself = here.iter().filter(|x| c.how == How::Generated && &x.t != t && x.name == c.column && (x.local || Some(&x.generated) != generated)).map(|x| &x.t);
        let apart: Vec<&Tbl> = other.chain(itself).collect();
        if !apart.is_empty() {
            return Ok(Some(tr!(BACKUP_COLUMNS_APART, column = c.column, tables = names(&apart))));
        }
    }
    Ok(None)
}

/// Which of these tables are below which others (partitions, child tables, at any depth):
/// (above, below).
pub async fn above(conn: &dyn RelationalConnection, tables: &[&Tbl]) -> DbResult<Vec<(Tbl, Tbl)>> {
    let Some(db) = tables.first().map(|t| &t.database) else { return Ok(Vec::new()) };
    let rows = query(
        conn,
        &format!(
            "WITH RECURSIVE f(top, oid) AS (SELECT o, o FROM unnest({}) o UNION SELECT f.top, i.inhrelid FROM pg_inherits i JOIN f ON i.inhparent = f.oid) \
             SELECT an.nspname, a.relname, bn.nspname, b.relname FROM f JOIN pg_class a ON a.oid = f.top JOIN pg_namespace an ON an.oid = a.relnamespace \
             JOIN pg_class b ON b.oid = f.oid JOIN pg_namespace bn ON bn.oid = b.relnamespace WHERE f.top <> f.oid AND f.oid = ANY({0})",
            oids(tables)
        ),
    )
    .await?;
    Ok(rows.iter().map(|r| (tbl(db, get(r, 0), get(r, 1)), tbl(db, get(r, 2), get(r, 3)))).collect())
}

/// The order with every table after the ones above it, the given order otherwise.
pub fn parents_first(list: &[Tbl], above: &[(Tbl, Tbl)]) -> Vec<usize> {
    let known: HashSet<&Tbl> = list.iter().collect();
    let mut wait: HashMap<&Tbl, Vec<&Tbl>> = HashMap::new();
    for (a, b) in above.iter().filter(|(a, _)| known.contains(a)) {
        wait.entry(b).or_default().push(a);
    }
    let mut out: Vec<usize> = Vec::new();
    let mut placed: HashSet<&Tbl> = HashSet::new();
    let mut left: Vec<(usize, &Tbl)> = list.iter().enumerate().collect();
    while !left.is_empty() {
        let before = left.len();
        left.retain(|(i, t)| {
            let free = wait.get(t).is_none_or(|v| v.iter().all(|a| placed.contains(a)));
            if free {
                out.push(*i);
                placed.insert(t);
            }
            !free
        });
        if left.len() == before {
            // (A circle, which the database doesn't allow.)
            out.extend(left.drain(..).map(|(i, _)| i));
        }
    }
    out
}

fn tbl(db: &str, schema: String, name: String) -> Tbl {
    Tbl { database: db.to_owned(), schema: Some(schema), name }
}

fn oids(tables: &[&Tbl]) -> String {
    let d = DbKind::Postgres;
    format!("ARRAY[{}]::oid[]", tables.iter().map(|t| format!("{}::regclass::oid", string_literal(d, &t.qualified(d)))).collect::<Vec<_>>().join(", "))
}

fn named(changes: &[Change]) -> String {
    format!("ARRAY[{}]::text[]", changes.iter().map(|c| string_literal(DbKind::Postgres, &c.column)).collect::<Vec<_>>().join(", "))
}

/// Tables with a column of one of these tables' row types: itself, an array, a domain or a range
/// of it, or a type or table that has one in it.
async fn row_type_holders(conn: &dyn RelationalConnection, tables: &[&Tbl]) -> DbResult<Vec<Tbl>> {
    let Some(db) = tables.first().map(|t| &t.database) else { return Ok(Vec::new()) };
    let rows = query(
        conn,
        &format!(
            "WITH RECURSIVE uses(part, whole) AS (\
                SELECT oid, typarray FROM pg_type WHERE typarray <> 0 \
                UNION ALL SELECT typbasetype, oid FROM pg_type WHERE typbasetype <> 0 \
                UNION ALL SELECT rngsubtype, rngtypid FROM pg_range \
                UNION ALL SELECT rngtypid, (to_jsonb(g) ->> 'rngmultitypid')::oid FROM pg_range g WHERE to_jsonb(g) ->> 'rngmultitypid' IS NOT NULL \
                UNION ALL SELECT a.atttypid, c.reltype FROM pg_attribute a JOIN pg_class c ON c.oid = a.attrelid \
                WHERE a.attnum > 0 AND NOT a.attisdropped AND c.reltype <> 0), \
             r(oid) AS (SELECT reltype FROM pg_class WHERE oid = ANY({}) AND reltype <> 0 UNION SELECT u.whole FROM uses u JOIN r ON u.part = r.oid) \
             SELECT DISTINCT n.nspname, c.relname FROM r JOIN pg_attribute a ON a.atttypid = r.oid AND a.attnum > 0 AND NOT a.attisdropped \
             JOIN pg_class c ON c.oid = a.attrelid AND c.relkind IN ('r', 'p', 'm') JOIN pg_namespace n ON n.oid = c.relnamespace",
            oids(tables)
        ),
    )
    .await?;
    Ok(rows.iter().map(|r| tbl(db, get(r, 0), get(r, 1))).collect())
}

/// A direct parent and one of the changed columns it has now (empty: it has none of them).
struct Parent {
    child: Tbl,
    parent: Tbl,
    partition: bool,
    column: String,
}

async fn parents(conn: &dyn RelationalConnection, tables: &[&Tbl], changes: &[Change]) -> DbResult<Vec<Parent>> {
    let Some(db) = tables.first().map(|t| &t.database) else { return Ok(Vec::new()) };
    let rows = query(
        conn,
        &format!(
            "SELECT cn.nspname, c.relname, pn.nspname, p.relname, coalesce(to_jsonb(c) ->> 'relispartition', ''), a.attname FROM pg_inherits i \
             JOIN pg_class c ON c.oid = i.inhrelid JOIN pg_namespace cn ON cn.oid = c.relnamespace \
             JOIN pg_class p ON p.oid = i.inhparent JOIN pg_namespace pn ON pn.oid = p.relnamespace \
             LEFT JOIN pg_attribute a ON a.attrelid = p.oid AND a.attnum > 0 AND NOT a.attisdropped AND a.attname::text = ANY({}) \
             WHERE i.inhrelid = ANY({})",
            named(changes),
            oids(tables)
        ),
    )
    .await?;
    Ok(rows
        .iter()
        .map(|r| Parent { child: tbl(db, get(r, 0), get(r, 1)), parent: tbl(db, get(r, 2), get(r, 3)), partition: get(r, 4).starts_with('t'), column: get(r, 5) })
        .collect())
}

struct Here {
    t: Tbl,
    name: String,
    /// Defined in the table itself, not only inherited.
    local: bool,
    generated: String,
}

async fn columns(conn: &dyn RelationalConnection, tables: &[&Tbl], changes: &[Change]) -> DbResult<Vec<Here>> {
    let Some(db) = tables.first().map(|t| &t.database) else { return Ok(Vec::new()) };
    let rows = query(
        conn,
        &format!(
            "SELECT n.nspname, c.relname, a.attname, a.attislocal, coalesce(to_jsonb(a) ->> 'attgenerated', '') FROM pg_attribute a \
             JOIN pg_class c ON c.oid = a.attrelid JOIN pg_namespace n ON n.oid = c.relnamespace \
             WHERE a.attrelid = ANY({}) AND a.attnum > 0 AND NOT a.attisdropped AND a.attname::text = ANY({})",
            oids(tables),
            named(changes)
        ),
    )
    .await?;
    Ok(rows.iter().map(|r| Here { t: tbl(db, get(r, 0), get(r, 1)), name: get(r, 2), local: get(r, 3) == "t", generated: get(r, 4) }).collect())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    #[test]
    fn tables_come_after_the_ones_above_them() {
        let t = |n: &str| tbl("d", "public".into(), n.into());
        let list: Vec<Tbl> = ["a", "b", "z", "p"].map(t).to_vec();
        // `p` is above `b`, `b` above `a`; `x` isn't restored.
        let above = [(t("p"), t("b")), (t("b"), t("a")), (t("p"), t("a")), (t("x"), t("z"))];
        assert_eq!(parents_first(&list, &above), [2, 3, 1, 0]);
        assert_eq!(parents_first(&list, &[]), [0, 1, 2, 3]);
        // (Can't happen: a circle still gives every table once.)
        assert_eq!(parents_first(&list[..2], &[(t("a"), t("b")), (t("b"), t("a"))]).len(), 2);
    }
}
