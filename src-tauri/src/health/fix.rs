//! Fix statements for the findings that SQL can fix. They are only shown and, when the owner
//! says so, run through the query editor (dangerous-statement confirmation, production
//! confirmation and the backup before changes of 1.12.0). Nothing here runs anything.

#![deny(clippy::indexing_slicing, clippy::string_slice, clippy::unwrap_used, clippy::expect_used)]

use serde::Serialize;

use super::model::Finding;
use crate::sql_comment::{block, inline};
use crate::drivers::{quote_ident, DbKind};

/// What a fix does, for the confirmation's plain-language consequence.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Effect {
    /// Turning on RLS: without a policy the app's users read and write nothing.
    RlsEnable,
    /// Only a policy is added.
    PolicyAdd,
    /// security_invoker: the view reads with the caller's rights.
    Invoker,
    /// REVOKE EXECUTE: calling it from the app fails; PUBLIC's grant to authenticated goes too.
    Revoke,
    /// Building an index: CPU and disk while it builds.
    Index,
    /// Building an index that blocks writes (transaction pooler: no CONCURRENTLY).
    IndexLocking,
    /// Adding a primary key on an existing column (fails on duplicates / NULLs).
    PrimaryKey,
    /// Adding a key column rewrites the table and locks it.
    PrimaryKeyRewrite,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FixPlan {
    pub effect: Effect,
    /// Always run.
    pub statements: Vec<String>,
    /// Offered with a checkbox (a basic policy, a GRANT back to signed-in users).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub optional: Option<String>,
    /// The optional statement is a commented template to edit, not something to run as is.
    pub optional_is_template: bool,
}

fn fact<'a>(f: &'a Finding, k: &str) -> Option<&'a str> {
    f.facts.get(k).and_then(|v| v.as_str())
}

fn qualified(kind: DbKind, f: &Finding) -> Option<String> {
    let table = f.target.table.as_deref()?;
    let q = if kind == DbKind::Mysql { '`' } else { '"' };
    Some(match (kind, f.target.schema.as_deref()) {
        (DbKind::Sqlite, _) | (_, None) => quote_ident(table, q),
        (_, Some(s)) => format!("{}.{}", quote_ident(s, q), quote_ident(table, q)),
    })
}

/// A policy name not already on the table: "own rows", else "own rows 2", 3…
fn policy_name(f: &Finding) -> String {
    let taken: Vec<&str> = f.facts.get("policyNames").and_then(|v| v.as_array()).map(|a| a.iter().filter_map(|x| x.as_str()).collect()).unwrap_or_default();
    let mut name = "own rows".to_owned();
    let mut i = 2u32;
    while taken.contains(&name.as_str()) {
        name = format!("own rows {i}");
        i += 1;
    }
    quote_ident(&name, '"')
}

/// Lines of a template, each a comment whatever the names in it are.
fn template(lines: &[&str]) -> String {
    lines.iter().map(|l| block(&inline(l))).collect::<Vec<_>>().join("\n")
}

/// The basic policy for a table: rows of the signed-in user, by the owner column when there is
/// one and `auth.uid()` exists; otherwise a commented template.
fn policy(f: &Finding, table: &str) -> (String, bool) {
    let auth_uid = f.facts.get("authUid").and_then(|v| v.as_bool()).unwrap_or(false);
    let name = policy_name(f);
    match (fact(f, "ownerColumn"), auth_uid) {
        (Some(col), true) => (
            format!(
                "CREATE POLICY {name} ON {table} FOR ALL TO authenticated USING ((SELECT auth.uid()) = {c}) WITH CHECK ((SELECT auth.uid()) = {c})",
                c = quote_ident(col, '"')
            ),
            false,
        ),
        (None, true) => (
            template(&[&format!("CREATE POLICY {name} ON {table} FOR ALL TO authenticated"), "  USING ((SELECT auth.uid()) = <owner column>) WITH CHECK ((SELECT auth.uid()) = <owner column>);"]),
            true,
        ),
        (_, false) => (
            template(&[
                &format!("CREATE POLICY {name} ON {table} FOR ALL TO authenticated"),
                "  USING (<owner column> = (current_setting('request.jwt.claims', true)::json ->> 'sub')::uuid)",
                "  WITH CHECK (<owner column> = (current_setting('request.jwt.claims', true)::json ->> 'sub')::uuid);",
            ]),
            true,
        ),
    }
}

/// The fix of a finding, if SQL can do it. `pooled`: PostgreSQL behind a transaction pooler.
pub fn plan(kind: DbKind, f: &Finding, pg_version: i64, pooled: bool) -> Option<FixPlan> {
    let one = |effect, s: String| Some(FixPlan { effect, statements: vec![s], optional: None, optional_is_template: false });
    match (kind, f.check.as_str()) {
        // A foreign table can't have RLS: the fix is taking the API roles' rights away, which
        // depends on what the app needs (the AI text says so); no SQL here.
        (DbKind::Postgres, "rls_disabled") if f.facts.contains_key("foreign") => None,
        // The table belongs to anon / authenticated, whom RLS then doesn't apply to: FORCE makes
        // it apply to the owner too. RLS not on as well (or not known, a file
        // written before `rlsOn` was exact): both in one statement, so one run fixes it.
        (DbKind::Postgres, "rls_disabled") if f.facts.contains_key("ownerRole") => {
            let t = qualified(kind, f)?;
            let (p, template) = policy(f, &t);
            let on = f.facts.get("rlsOn").and_then(serde_json::Value::as_bool) == Some(true);
            let st = if on { format!("ALTER TABLE {t} FORCE ROW LEVEL SECURITY") } else { format!("ALTER TABLE {t} ENABLE ROW LEVEL SECURITY, FORCE ROW LEVEL SECURITY") };
            Some(FixPlan { effect: Effect::RlsEnable, statements: vec![st], optional: Some(p), optional_is_template: template })
        }
        (DbKind::Postgres, "rls_disabled") => {
            let t = qualified(kind, f)?;
            let (p, template) = policy(f, &t);
            Some(FixPlan { effect: Effect::RlsEnable, statements: vec![format!("ALTER TABLE {t} ENABLE ROW LEVEL SECURITY")], optional: Some(p), optional_is_template: template })
        }
        (DbKind::Postgres, "rls_no_policy") => {
            let t = qualified(kind, f)?;
            let (p, template) = policy(f, &t);
            if template {
                return None;
            }
            one(Effect::PolicyAdd, p)
        }
        (DbKind::Postgres, "rls_bypass_view") if pg_version >= 150000 && !f.facts.contains_key("materialized") => {
            let v = qualified(kind, f)?;
            one(Effect::Invoker, format!("ALTER VIEW {v} SET (security_invoker = true)"))
        }
        (DbKind::Postgres, "rls_bypass_function") => {
            let schema = f.target.schema.as_deref()?;
            let name = fact(f, "function")?;
            let args = fact(f, "args").unwrap_or_default();
            let func = format!("{}.{}({args})", quote_ident(schema, '"'), quote_ident(name, '"'));
            Some(FixPlan {
                effect: Effect::Revoke,
                statements: vec![format!("REVOKE EXECUTE ON FUNCTION {func} FROM anon, public")],
                optional: Some(format!("GRANT EXECUTE ON FUNCTION {func} TO authenticated")),
                optional_is_template: false,
            })
        }
        (DbKind::Postgres | DbKind::Sqlite, "fk_without_index") => {
            let t = qualified(kind, f)?;
            let cols: Vec<String> = f.facts.get("columns")?.as_array()?.iter().filter_map(|c| c.as_str().map(str::to_owned)).collect();
            if cols.is_empty() {
                return None;
            }
            let table = f.target.table.as_deref()?;
            let name: String = format!("{table}_{}_idx", cols.join("_")).chars().take(63).collect();
            let list = cols.iter().map(|c| quote_ident(c, '"')).collect::<Vec<_>>().join(", ");
            if kind == DbKind::Sqlite {
                return one(Effect::Index, format!("CREATE INDEX IF NOT EXISTS {} ON {t} ({list})", quote_ident(&name, '"')));
            }
            let (effect, how) = if pooled { (Effect::IndexLocking, "") } else { (Effect::Index, " CONCURRENTLY") };
            one(effect, format!("CREATE INDEX{how} IF NOT EXISTS {} ON {t} ({list})", quote_ident(&name, '"')))
        }
        (DbKind::Postgres | DbKind::Mysql, "no_primary_key") => {
            let t = qualified(kind, f)?;
            let q = if kind == DbKind::Mysql { '`' } else { '"' };
            if let Some(id) = fact(f, "idColumn") {
                return one(Effect::PrimaryKey, format!("ALTER TABLE {t} ADD PRIMARY KEY ({})", quote_ident(id, q)));
            }
            let s = if kind == DbKind::Mysql {
                format!("ALTER TABLE {t} ADD COLUMN `id` BIGINT NOT NULL AUTO_INCREMENT PRIMARY KEY FIRST")
            } else {
                format!("ALTER TABLE {t} ADD COLUMN \"id\" bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY")
            };
            one(Effect::PrimaryKeyRewrite, s)
        }
        _ => None,
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;
    use crate::health::model::{Level, Target};

    fn f(check: &str, table: &str) -> Finding {
        Finding::new(check, Level::Danger, Target { schema: Some("public".into()), table: Some(table.into()), ..Default::default() })
    }

    #[test]
    fn rls_fix_and_policy() {
        let p = plan(DbKind::Postgres, &f("rls_disabled", "orders").fact("ownerColumn", "user_id").fact("authUid", true), 170000, false).unwrap();
        assert_eq!(p.statements, vec!["ALTER TABLE \"public\".\"orders\" ENABLE ROW LEVEL SECURITY"]);
        assert!(p.optional.as_deref().unwrap().contains("(SELECT auth.uid()) = \"user_id\""));
        assert!(!p.optional_is_template);
        let p = plan(DbKind::Postgres, &f("rls_disabled", "x").fact("authUid", false), 170000, false).unwrap();
        assert!(p.optional_is_template);
        assert!(p.optional.unwrap().lines().all(|l| l.starts_with("--")));
    }

    /// A policy named "own rows" already on the table → the next free name.
    #[test]
    fn policy_name_not_taken() {
        let base = || f("rls_disabled", "orders").fact("ownerColumn", "user_id").fact("authUid", true);
        let p = plan(DbKind::Postgres, &base(), 170000, false).unwrap();
        assert!(p.optional.unwrap().starts_with("CREATE POLICY \"own rows\" ON"));
        let p = plan(DbKind::Postgres, &base().fact("policyNames", vec!["own rows", "own rows 2", "x"]), 170000, false).unwrap();
        assert!(p.optional.unwrap().starts_with("CREATE POLICY \"own rows 3\" ON"));
        let p = plan(DbKind::Postgres, &f("rls_no_policy", "orders").fact("ownerColumn", "user_id").fact("authUid", true).fact("policyNames", vec!["own rows"]), 170000, false).unwrap();
        assert!(p.statements[0].starts_with("CREATE POLICY \"own rows 2\" ON"));
    }

    /// Owned by anon with RLS off → ENABLE and FORCE in one statement; on → FORCE.
    #[test]
    fn owner_role_fix() {
        let base = || f("rls_disabled", "owned").fact("ownerRole", "anon");
        let off = plan(DbKind::Postgres, &base().fact("rlsOn", false), 170000, false).unwrap();
        assert_eq!(off.statements, vec!["ALTER TABLE \"public\".\"owned\" ENABLE ROW LEVEL SECURITY, FORCE ROW LEVEL SECURITY"]);
        let unknown = plan(DbKind::Postgres, &base(), 170000, false).unwrap();
        assert_eq!(unknown.statements, off.statements);
        let on = plan(DbKind::Postgres, &base().fact("rlsOn", true), 170000, false).unwrap();
        assert_eq!(on.statements, vec!["ALTER TABLE \"public\".\"owned\" FORCE ROW LEVEL SECURITY"]);
    }

    #[test]
    fn other_fixes() {
        let r = plan(DbKind::Postgres, &f("rls_bypass_function", "").fact("function", "get_all").fact("args", "p integer"), 170000, false).unwrap();
        assert_eq!(r.statements[0], "REVOKE EXECUTE ON FUNCTION \"public\".\"get_all\"(p integer) FROM anon, public");
        assert_eq!(r.optional.unwrap(), "GRANT EXECUTE ON FUNCTION \"public\".\"get_all\"(p integer) TO authenticated");
        let i = plan(DbKind::Postgres, &f("fk_without_index", "items").fact("columns", vec!["order_id"]), 170000, false).unwrap();
        assert_eq!(i.statements[0], "CREATE INDEX CONCURRENTLY IF NOT EXISTS \"items_order_id_idx\" ON \"public\".\"items\" (\"order_id\")");
        let i = plan(DbKind::Postgres, &f("fk_without_index", "items").fact("columns", vec!["order_id"]), 170000, true).unwrap();
        assert_eq!(i.effect, Effect::IndexLocking);
        assert!(!i.statements[0].contains("CONCURRENTLY"));
        assert!(plan(DbKind::Postgres, &f("rls_bypass_view", "v"), 140000, false).is_none());
        let k = plan(DbKind::Mysql, &f("no_primary_key", "logs"), 0, false).unwrap();
        assert_eq!(k.effect, Effect::PrimaryKeyRewrite);
        assert!(k.statements[0].starts_with("ALTER TABLE `public`.`logs` ADD COLUMN `id`"));
        assert!(plan(DbKind::Postgres, &f("plaintext_password", "users"), 170000, false).is_none());
    }
}
