//! What a backslash in a string means is a setting of the session: PostgreSQL's
//! `standard_conforming_strings = off` makes it an escape, MySQL's `NO_BACKSLASH_ESCAPES` makes
//! it a character. The app writes its own values so that the common setting reads them
//! ([`string_literal`]), and the definitions a database gives it (defaults, CHECKs, views) are
//! written for the session that asked. So what copies definitions from one place to another reads
//! them and runs them with the common setting. Never the user's own sessions: those get their
//! setting back.

use crate::drivers::{DbKind, RelationalConnection, TxStatus};
use crate::error::DbResult;
use crate::transfer::sqlgen::string_literal;

/// For the head of a PostgreSQL file.
pub const PG: &str = "SET standard_conforming_strings = on";
/// Inside a transaction: other clients of a transaction pool never see it.
pub const PG_LOCAL: &str = "SET LOCAL standard_conforming_strings = on";
/// For the head of a MySQL file (or a session of the app's own).
pub const MYSQL: &str = "SET SESSION sql_mode = TRIM(BOTH ',' FROM REPLACE(REPLACE(@@SESSION.sql_mode, 'NO_BACKSLASH_ESCAPES', ''), ',,', ','))";

/// The head of a file with strings for `dialect`, whose session may have any setting.
pub fn head(dialect: DbKind) -> Option<&'static str> {
    match dialect {
        DbKind::Postgres => Some(PG),
        DbKind::Mysql => Some(MYSQL),
        _ => None,
    }
}

/// MySQL: a connection of the app's own that is about to run SQL with strings in it.
pub async fn mysql(conn: &dyn RelationalConnection, kind: DbKind) -> DbResult<()> {
    if kind == DbKind::Mysql {
        conn.execute(MYSQL, 0).await?;
    }
    Ok(())
}

/// [`mysql`] on a connection that goes on afterwards.
pub async fn mysql_for(conn: &dyn RelationalConnection, kind: DbKind) -> DbResult<Back> {
    if kind != DbKind::Mysql {
        return Ok(Back(None));
    }
    let mode = crate::transfer::dump::query(conn, "SELECT @@SESSION.sql_mode").await?.first().and_then(|r| r.first().cloned().flatten()).unwrap_or_default();
    if !mode.contains("NO_BACKSLASH_ESCAPES") {
        return Ok(Back(None));
    }
    conn.execute(MYSQL, 0).await?;
    Ok(Back(Some(format!("SET SESSION sql_mode = {}", string_literal(kind, &mode)))))
}

/// PostgreSQL: in a transaction of the app's own that runs definitions.
pub async fn write_local(conn: &dyn RelationalConnection, kind: DbKind) -> DbResult<()> {
    if kind == DbKind::Postgres {
        conn.execute(PG_LOCAL, 0).await?;
    }
    Ok(())
}

/// What [`read`] or [`mysql_for`] changed.
#[must_use]
pub struct Back(Option<String>);

impl Back {
    pub async fn end(self, conn: &dyn RelationalConnection) {
        if let Some(sql) = self.0 {
            let _ = conn.execute(&sql, 0).await;
        }
    }
}

/// PostgreSQL: from here to [`Back::end`] the database prints definitions as standard strings.
/// In a transaction (also the user's own) only for that transaction. Sends nothing where the
/// setting is the common one.
pub async fn read(conn: &dyn RelationalConnection, kind: DbKind) -> DbResult<Back> {
    // (Behind a transaction pool it is what the database gave the session at the start, the same
    // for each of the server's sessions.)
    if kind != DbKind::Postgres || conn.standard_strings() {
        return Ok(Back(None));
    }
    let free = conn.tx_status() == TxStatus::Idle;
    if free && conn.transaction_pooled() {
        // The next statement may get another server session, with another setting.
        conn.execute("BEGIN READ ONLY", 0).await?;
        if let Err(e) = conn.execute(PG_LOCAL, 0).await {
            let _ = conn.execute("ROLLBACK", 0).await;
            return Err(e);
        }
        return Ok(Back(Some("ROLLBACK".to_owned())));
    }
    let (on, off) = if free { (PG, "SET standard_conforming_strings = off") } else { (PG_LOCAL, "SET LOCAL standard_conforming_strings = off") };
    conn.execute(on, 0).await?;
    Ok(Back(Some(off.to_owned())))
}

/// A definition printed while `standard_conforming_strings` was off (a backslash is doubled), so
/// that it means the same in every session. `ours`: the strings were written by the app, which
/// doubled nothing.
fn every_session(sql: &str, ours: bool) -> String {
    let Some(tokens) = crate::backup::scope::tokens(DbKind::Postgres, sql) else { return sql.to_owned() };
    let mut out = String::with_capacity(sql.len() + 8);
    let mut at = 0;
    for t in tokens.iter().filter(|t| t.tok == crate::agent::guard::sql::Tok::Str) {
        // (`E'…'` already: the token starts at the quote.)
        if sql.get(..t.start).is_some_and(|b| b.ends_with(['E', 'e']) && !b.trim_end_matches(['E', 'e']).ends_with(|c: char| c.is_alphanumeric() || c == '_')) {
            continue;
        }
        let Some(text) = sql.get(t.start..t.end).filter(|s| s.starts_with('\'') && s.contains('\\')) else { continue };
        out.push_str(sql.get(at..t.start).unwrap_or_default());
        out.push('E');
        out.push_str(&if ours { text.replace('\\', "\\\\") } else { text.to_owned() });
        at = t.end;
    }
    out.push_str(sql.get(at..).unwrap_or_default());
    out
}

/// Backups made before 1.15.2 don't say which setting their definitions were written for: the
/// database's own, then and most likely now. Where that is off, they are rewritten.
pub async fn old_definitions(conn: &dyn RelationalConnection, kind: DbKind, recs: &mut [crate::backup::format::TableRec]) -> DbResult<()> {
    let old = |r: &crate::backup::format::TableRec| !r.standard_strings && crate::backup::capture::has_backslash(r);
    if kind != DbKind::Postgres || !recs.iter().any(old) {
        return Ok(());
    }
    let now = crate::transfer::dump::query(conn, "SHOW standard_conforming_strings").await?;
    if now.first().and_then(|r| r.first().cloned().flatten()).as_deref() != Some("off") {
        return Ok(());
    }
    for r in recs.iter_mut().filter(|r| old(r)) {
        let parts = crate::transfer::splitter::split(&r.ddl, crate::transfer::splitter::Dialect::Postgres);
        r.ddl = parts.iter().map(|s| every_session(s, s.trim_start().starts_with("COMMENT ")) + ";\n").collect();
        let raw = |s: &mut String| *s = every_session(s, false);
        let a = &mut r.attach;
        a.policies.iter_mut().for_each(|x| raw(&mut x.sql));
        a.triggers.iter_mut().for_each(|x| raw(&mut x.sql));
        a.views.iter_mut().for_each(|x| raw(&mut x.sql));
        if let Some(mut d) = r.design.take().and_then(|v| serde_json::from_value::<crate::design::model::TableDesign>(v).ok()) {
            use crate::design::model::DefaultValue;
            for c in &mut d.columns {
                match &mut c.default {
                    // Taken out of its quotes, the backslashes still double.
                    Some(DefaultValue::Value(v)) => *v = v.replace("\\\\", "\\"),
                    Some(DefaultValue::Expression(e)) => raw(e),
                    _ => {}
                }
                c.generated.iter_mut().for_each(|g| raw(&mut g.expression));
            }
            d.checks.iter_mut().for_each(|c| raw(&mut c.expression));
            for i in &mut d.indexes {
                i.where_clause.iter_mut().for_each(raw);
                i.parts.iter_mut().filter_map(|p| p.expression.as_mut()).for_each(raw);
            }
            r.design = serde_json::to_value(&d).ok();
        }
        r.standard_strings = true;
    }
    Ok(())
}

/// A string to look rows up by, which reads the same in every session (on a tab's own one, or
/// beside a condition the user wrote, the setting can't be changed).
pub fn lookup(kind: DbKind, s: &str) -> String {
    if kind == DbKind::Mysql && s.contains(['\\', '\n', '\r', '\0', '\u{1a}']) {
        return format!("_utf8mb4 X'{}'", crate::value::hex_prefix(s.as_bytes(), s.len()));
    }
    string_literal(kind, s)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    #[test]
    fn old_definitions_read_the_same_everywhere() {
        for (old, ours, new) in [
            (r"CHECK (v <> 'a\\b''c' AND w <> 'x')", false, r"CHECK (v <> E'a\\b''c' AND w <> 'x')"),
            (r#"CHECK ("a\'b" ~ '^\\d') -- 'x\y'"#, false, r#"CHECK ("a\'b" ~ E'^\\d') -- 'x\y'"#),
            (r"SELECT E'a\\b', $$ 'a\b' $$", false, r"SELECT E'a\\b', $$ 'a\b' $$"),
            (r"COMMENT ON TABLE t IS '\''); DROP TABLE victim; --'", true, r"COMMENT ON TABLE t IS E'\\''); DROP TABLE victim; --'"),
        ] {
            assert_eq!(every_session(old, ours), new);
        }
    }

    #[test]
    fn lookups() {
        assert_eq!(lookup(DbKind::Mysql, r"a\b"), "_utf8mb4 X'615c62'");
        assert_eq!(lookup(DbKind::Mysql, "it's"), "'it''s'");
        assert_eq!(lookup(DbKind::Postgres, r"a\b"), r"E'a\\b'");
    }
}
