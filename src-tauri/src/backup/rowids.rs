//! SQLite tables with a key of their own that isn't INTEGER PRIMARY KEY also have a hidden
//! rowid, and the backup keeps it. Their rows are told apart by the
//! key: a row goes back under its old rowid while that one is free, and under one SQLite picks
//! when another row has it by now. Full-text indexes that read the table by rowid are built
//! again after the restore.

use super::capture::{Tbl, SQLITE_ROWID};
use super::format::{Attach, TableRec};
use crate::drivers::{DbKind, RelationalConnection};
use crate::error::DbResult;
use crate::transfer::dump::{get, query};
use crate::transfer::sqlgen::{quote, string_literal};

/// The backup's rows carry a hidden rowid besides their key. Not so: no key (the rowid is the
/// key), an INTEGER PRIMARY KEY, WITHOUT ROWID, or a column that is really called `rowid`.
pub fn beside_key(kind: DbKind, rec: &TableRec) -> bool {
    kind == DbKind::Sqlite
        && !rec.key.is_empty()
        && !rec.key.iter().any(|k| k == SQLITE_ROWID)
        && rec.columns.iter().any(|c| c.name == SQLITE_ROWID)
        && crate::design::sqlite_parse::parse_table(&rec.ddl).is_some_and(|p| !p.columns.iter().any(|c| c.name.eq_ignore_ascii_case(SQLITE_ROWID)))
}

/// The places of the columns that say whether a row is as in the backup.
pub fn compared(kind: DbKind, rec: &TableRec) -> Vec<usize> {
    let skip = beside_key(kind, rec);
    rec.columns.iter().enumerate().filter(|(_, c)| !(skip && c.name == SQLITE_ROWID)).map(|(i, _)| i).collect()
}

/// Rowids lower than this leave no room to step aside.
const LOWEST: i64 = -(1 << 62);

/// Gives the rows of `target` that are in `tmp` (the same by `on`, aliases `d` and `s`) the
/// rowid they have there, unless a row that stays where it is has it. Rows that swapped
/// places, or wait for each other, all get theirs.
pub async fn settle(conn: &dyn RelationalConnection, target: &str, tmp: &str, on: &str, name: &str) -> DbResult<()> {
    let mv = format!("temp.{name}");
    conn.execute(&format!("CREATE TEMP TABLE {name} (want INTEGER UNIQUE, cur INTEGER UNIQUE)"), 0).await?;
    let r = settle_with(conn, target, tmp, on, &mv).await;
    if r.is_ok() {
        conn.execute(&format!("DROP TABLE {mv}"), 0).await?;
    }
    r
}

async fn settle_with(conn: &dyn RelationalConnection, target: &str, tmp: &str, on: &str, mv: &str) -> DbResult<()> {
    conn.execute(&format!("INSERT OR IGNORE INTO {mv} (want, cur) SELECT s.rowid, d.rowid FROM {tmp} AS s JOIN {target} AS d ON {on} WHERE d.rowid <> s.rowid"), 0).await?;
    // A rowid held by a row that doesn't move is taken; so is that of a row that can't move
    // for this reason.
    conn.execute(
        &format!(
            "WITH RECURSIVE held(cur) AS (\
             SELECT m.cur FROM {mv} AS m WHERE EXISTS (SELECT 1 FROM {target} AS d WHERE d.rowid = m.want) AND NOT EXISTS (SELECT 1 FROM {mv} AS o WHERE o.cur = m.want) \
             UNION SELECT m.cur FROM held JOIN {mv} AS m ON m.want = held.cur) \
             DELETE FROM {mv} WHERE cur IN (SELECT cur FROM held)"
        ),
        0,
    )
    .await?;
    let rows = query(conn, &format!("SELECT (SELECT count(*) FROM {mv}), min(0, coalesce((SELECT min(rowid) FROM {target}), 0), coalesce((SELECT min(want) FROM {mv}), 0))")).await?;
    let Some(row) = rows.first() else { return Ok(()) };
    let low: i64 = get(row, 1).parse().unwrap_or(LOWEST);
    if get(row, 0) == "0" || low <= LOWEST {
        return Ok(());
    }
    // Aside first (below every rowid there is), so that no row stands in another's way.
    conn.execute(&format!("UPDATE OR ABORT {target} AS d SET rowid = {low} - m.rowid FROM {mv} AS m WHERE d.rowid = m.cur"), 0).await?;
    conn.execute(&format!("UPDATE OR ABORT {target} AS d SET rowid = m.want FROM {mv} AS m WHERE d.rowid = {low} - m.rowid"), 0).await?;
    Ok(())
}

/// Full-text tables a restore of `t` leaves behind, as its triggers don't run: those that read
/// their text from it by rowid (`content='t'`, also through views) are built again (first list).
/// Those with a text of their own, or none (`content=''`), which its triggers fill, can't be
/// (second list).
pub async fn search_tables(conn: &dyn RelationalConnection, t: &Tbl, bak: &Attach) -> DbResult<(Vec<String>, Vec<String>)> {
    let db = quote(DbKind::Sqlite, if t.database.is_empty() { "main" } else { &t.database });
    let rows = query(conn, &format!("SELECT type, lower(name), lower(sql), name, sql, lower(tbl_name) FROM {db}.sqlite_master WHERE sql IS NOT NULL AND type <> 'index' ORDER BY name")).await?;
    let table = t.name.to_lowercase();
    let mut reads = vec![table.clone()];
    while let Some(v) = rows.iter().find(|r| get(r, 0) == "view" && !reads.contains(&get(r, 1)) && reads.iter().any(|n| get(r, 2).contains(n))) {
        reads.push(get(v, 1));
    }
    let now = rows.iter().filter(|r| get(r, 0) == "trigger" && get(r, 5) == table).map(|r| get(r, 2));
    let triggers: Vec<String> = now.chain(bak.triggers.iter().map(|t| t.sql.to_lowercase())).collect();
    let (mut rebuild, mut stale) = (Vec::new(), Vec::new());
    for r in rows.iter().filter(|r| get(r, 0) == "table" && ["fts3", "fts4", "fts5"].iter().any(|m| using(&get(r, 2), m).is_some())) {
        if content_table(&get(r, 4)).is_some_and(|c| reads.contains(&c.to_lowercase())) {
            rebuild.push(get(r, 3));
        } else if triggers.iter().any(|s| s.split(|c: char| !c.is_alphanumeric() && c != '_').any(|w| w == get(r, 1)) || s.contains(&quote(DbKind::Sqlite, &get(r, 1)))) {
            stale.push(get(r, 3));
        }
    }
    Ok((rebuild, stale))
}

/// Builds the index of a full-text table again from the table it reads.
pub fn rebuild_search_sql(t: &Tbl, name: &str) -> String {
    let k = DbKind::Sqlite;
    let db = if t.database.is_empty() { "main" } else { &t.database };
    let n = quote(k, name);
    format!("INSERT INTO {}.{n}({n}) VALUES ({})", quote(k, db), string_literal(k, "rebuild"))
}

/// The `content` option of a `CREATE VIRTUAL TABLE … USING fts4/fts5(…)`. `None`: another kind
/// of table, or one that keeps its own text (or none: `content=''`).
fn content_table(sql: &str) -> Option<String> {
    let lower = sql.to_ascii_lowercase();
    let at = ["fts5", "fts4"].iter().filter_map(|m| using(&lower, m)).min()?;
    let args = sql.get(at..)?.split_once('(')?.1;
    let mut quote: Option<char> = None;
    let mut arg = String::new();
    let mut found = None;
    for c in args.chars() {
        match quote {
            Some(q) if c == q => quote = None,
            Some(_) => {}
            None if matches!(c, '\'' | '"' | '`') => quote = Some(c),
            None if c == '[' => quote = Some(']'),
            None if matches!(c, ',' | ')') => {
                found = found.or_else(|| content_option(&arg));
                arg.clear();
                if c == ')' {
                    break;
                }
                continue;
            }
            None => {}
        }
        arg.push(c);
    }
    found.filter(|f| !f.is_empty())
}

/// `USING` and the module's name with any white space between them.
fn using(lower: &str, module: &str) -> Option<usize> {
    lower.match_indices("using").find(|(i, u)| lower.get(i + u.len()..).is_some_and(|r| r.starts_with(char::is_whitespace) && r.trim_start().starts_with(module))).map(|(i, _)| i)
}

fn content_option(arg: &str) -> Option<String> {
    let (name, value) = arg.split_once('=')?;
    if !name.trim().eq_ignore_ascii_case("content") {
        return None;
    }
    let v = value.trim();
    let close = match v.chars().next()? {
        '[' => ']',
        q @ ('\'' | '"' | '`') => q,
        _ => return Some(v.to_owned()),
    };
    let inner = v.get(1..)?.strip_suffix(close)?;
    Some(if close == ']' { inner.to_owned() } else { inner.replace(&format!("{close}{close}"), &close.to_string()) })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_of_full_text_tables() {
        let c = |s: &str| content_table(s);
        assert_eq!(c("CREATE VIRTUAL TABLE f USING fts5(a, b, content='my ''t', content_rowid='id')").as_deref(), Some("my 't"));
        assert_eq!(c("create virtual table f using  FTS5(a, content = \"Docs\")").as_deref(), Some("Docs"));
        assert_eq!(c("CREATE VIRTUAL TABLE f USING\nfts4(content=docs, a)").as_deref(), Some("docs"));
        assert_eq!(c("CREATE VIRTUAL TABLE f USING fts5(a, content=[x,y])").as_deref(), Some("x,y"));
        assert_eq!(c("CREATE VIRTUAL TABLE f USING fts5(a, content='')"), None);
        assert_eq!(c("CREATE VIRTUAL TABLE f USING fts5(a, tokenize='porter, content=x')"), None);
        assert_eq!(c("CREATE VIRTUAL TABLE f USING fts5(content)"), None);
        assert_eq!(c("CREATE VIRTUAL TABLE f USING rtree(id, a, b)"), None);
        assert_eq!(c("CREATE VIRTUAL TABLE f USING fts5("), None);
    }
}
