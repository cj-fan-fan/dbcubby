//! 外键显示关联的是什么 (1.15.0): next to `customer_id = 42` the grid shows 「张三」, the name
//! of the row the key points at. Display only — never stored, copied, exported, or sent to AI
//! or agents.
//!
//! - **Which column names a row**: the one the notes name (`labelColumn` in
//!   `notes/<id>.display.json`), else the first of [`GUESSES`] in the referenced table. It
//!   must be text and must not be sensitive by the same judgement as 1.14.0's 「让 AI 看结果」
//!   (the agent's marks with what the database derives from them, the health check's personal
//!   data columns, names that look sensitive) — a name the owner picks is refused just the
//!   same.
//! - **The query**: `SELECT <key>, <name> FROM <table> WHERE <key> IN ($1, …, $n)` — only
//!   identifiers in the text, taken from the table structure the database reported, checked to
//!   be columns of that table and quoted; every value is a bound parameter. At most
//!   [`MAX_VALUES`] values (the visible page's, de-duplicated), as many rows.
//! - **Where it runs**: [`super`]'s own pool of read-only connections (`commands::novice`),
//!   never a tab's session: PostgreSQL `BEGIN READ ONLY` + `SET LOCAL` timeouts, MySQL
//!   `START TRANSACTION READ ONLY` + `MAX_EXECUTION_TIME`, SQLite opened read-only with the
//!   agent authorizer; each rolled back.

use crate::ai::context::{SchemaColumn, SchemaTable};
use crate::drivers::{quote_ident, DbKind};
use crate::edit::Param;

/// Lookups run (one per referenced table and page): the tests count them.
pub static STATEMENTS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// The last lookup as it was sent: its SQL text and how many values went with it as bound
/// parameters. The tests check that the text never holds a value.
pub static LAST_SENT: std::sync::Mutex<Option<(String, usize)>> = std::sync::Mutex::new(None);

/// Most distinct values per request.
pub const MAX_VALUES: usize = 200;
/// Longer values are left out (no key is that long).
pub const MAX_VALUE_CHARS: usize = 256;
/// Names are cut to this many characters.
pub const MAX_LABEL_CHARS: usize = 80;
/// Statement timeout of a request.
pub const TIMEOUT_MS: u64 = 1500;

/// Column names tried, in order, when the notes don't name one.
pub const GUESSES: &[&str] = &[
    "name",
    "display_name",
    "full_name",
    "title",
    "username",
    "user_name",
    "nickname",
    "label",
    "email",
    "slug",
    "code",
];

/// Whether a column's declared type holds text.
pub fn texty(data_type: &str) -> bool {
    let t = data_type.to_ascii_lowercase();
    ["char", "text", "string", "clob", "citext", "enum"].iter().any(|w| t.contains(w)) || t == "name"
}

/// Why a column can't name rows (`None`: it can).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Refused {
    Missing,
    NotText,
    Sensitive,
    IsKey,
}

pub fn check_column(t: &SchemaTable, column: &str, key: &str, sensitive: &dyn Fn(&str) -> bool) -> Option<Refused> {
    let Some(c) = t.columns.iter().find(|c| c.name == column) else { return Some(Refused::Missing) };
    if c.name == key {
        return Some(Refused::IsKey);
    }
    if sensitive(&c.name) {
        return Some(Refused::Sensitive);
    }
    if !texty(&c.data_type) {
        return Some(Refused::NotText);
    }
    None
}

/// The column naming rows of `t`: `chosen` (from the notes) when allowed, else the first
/// allowed guess, else a single allowed `…_name` column. `None`: nothing to show.
pub fn label_column<'a>(
    t: &'a SchemaTable,
    key: &str,
    chosen: Option<&str>,
    sensitive: &dyn Fn(&str) -> bool,
) -> Option<&'a SchemaColumn> {
    let ok = |c: &SchemaColumn| check_column(t, &c.name, key, sensitive).is_none();
    if let Some(name) = chosen {
        // The owner's choice, or nothing (never a guess in its place: they picked it).
        return t.columns.iter().find(|c| c.name == name).filter(|c| ok(c));
    }
    for g in GUESSES {
        if let Some(c) = t.columns.iter().find(|c| c.name.eq_ignore_ascii_case(g)).filter(|c| ok(c)) {
            return Some(c);
        }
    }
    let mut named = t.columns.iter().filter(|c| c.name.to_ascii_lowercase().ends_with("_name") && ok(c));
    match (named.next(), named.next()) {
        (Some(c), None) => Some(c),
        _ => None,
    }
}

/// The statement for `n` values, identifiers quoted for `kind`.
pub fn statement(kind: DbKind, schema: Option<&str>, table: &str, key: &str, label: &str, n: usize) -> String {
    let q = |s: &str| quote_ident(s, if kind == DbKind::Mysql { '`' } else { '"' });
    let from = match (kind, schema) {
        (DbKind::Postgres, Some(s)) => format!("{}.{}", q(s), q(table)),
        _ => q(table),
    };
    let marks: Vec<String> = (1..=n).map(|i| if kind == DbKind::Postgres { format!("${i}") } else { "?".to_owned() }).collect();
    let hint = if kind == DbKind::Mysql { format!("/*+ MAX_EXECUTION_TIME({TIMEOUT_MS}) */ ") } else { String::new() };
    format!("SELECT {hint}{}, {} FROM {from} WHERE {} IN ({})", q(key), q(label), q(key), marks.join(", "))
}

/// The values as parameters: distinct, short, at most [`MAX_VALUES`]; integers as integers
/// when the key column is an integer.
pub fn params(values: &[serde_json::Value], int_key: bool) -> (Vec<String>, Vec<Param>) {
    let mut seen = std::collections::HashSet::new();
    let mut texts = Vec::new();
    let mut out = Vec::new();
    for v in values {
        let s = match v {
            serde_json::Value::String(s) => s.clone(),
            serde_json::Value::Number(n) => n.to_string(),
            _ => continue,
        };
        if s.is_empty() || s.chars().count() > MAX_VALUE_CHARS || !seen.insert(s.clone()) {
            continue;
        }
        let p = match (int_key, s.parse::<i64>()) {
            (true, Ok(i)) => Param::Int(i),
            (true, Err(_)) => continue,
            (false, _) => Param::Text(s.clone()),
        };
        texts.push(s);
        out.push(p);
        if out.len() >= MAX_VALUES {
            break;
        }
    }
    (texts, out)
}

pub fn int_type(data_type: &str) -> bool {
    let t = data_type.to_ascii_lowercase();
    t.contains("int") || t == "serial" || t == "bigserial" || t == "smallserial"
}

/// A name cut to [`MAX_LABEL_CHARS`], on one line.
pub fn clip(s: &str) -> String {
    let one: String = s.chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
    let one = one.trim();
    if one.chars().count() <= MAX_LABEL_CHARS {
        return one.to_owned();
    }
    let mut out: String = one.chars().take(MAX_LABEL_CHARS - 1).collect();
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]
    use super::*;

    fn col(name: &str, t: &str) -> SchemaColumn {
        SchemaColumn { name: name.into(), data_type: t.into(), nullable: true, pk: false, unique: false, comment: None }
    }

    fn table(cols: &[(&str, &str)]) -> SchemaTable {
        SchemaTable { name: "users".into(), columns: cols.iter().map(|(n, t)| col(n, t)).collect(), ..Default::default() }
    }

    #[test]
    fn guesses_skip_sensitive_and_non_text() {
        let sens = |n: &str| crate::agent::access::suggests_sensitive(n);
        let t = table(&[("id", "integer"), ("email", "text"), ("username", "varchar(40)"), ("phone", "text")]);
        // email looks sensitive: username instead.
        assert_eq!(label_column(&t, "id", None, &sens).unwrap().name, "username");
        let t = table(&[("id", "integer"), ("name", "integer"), ("title", "TEXT")]);
        assert_eq!(label_column(&t, "id", None, &sens).unwrap().name, "title");
        let t = table(&[("id", "integer"), ("password", "text"), ("token", "text"), ("mobile", "text")]);
        assert!(label_column(&t, "id", None, &sens).is_none());
        // One …_name column.
        let t = table(&[("id", "integer"), ("company_name", "text")]);
        assert_eq!(label_column(&t, "id", None, &sens).unwrap().name, "company_name");
        let t = table(&[("id", "integer"), ("first_name", "text"), ("last_name", "text")]);
        assert!(label_column(&t, "id", None, &sens).is_none());
    }

    #[test]
    fn chosen_sensitive_column_refused() {
        let marked = |n: &str| n == "nick" || crate::agent::access::suggests_sensitive(n);
        let t = table(&[("id", "integer"), ("name", "text"), ("nick", "text"), ("id_card_no", "text")]);
        assert!(label_column(&t, "id", Some("nick"), &marked).is_none());
        assert!(label_column(&t, "id", Some("id_card_no"), &marked).is_none());
        assert!(label_column(&t, "id", Some("id"), &marked).is_none());
        assert!(label_column(&t, "id", Some("nope"), &marked).is_none());
        assert_eq!(label_column(&t, "id", Some("name"), &marked).unwrap().name, "name");
        assert_eq!(check_column(&t, "nick", "id", &marked), Some(Refused::Sensitive));
    }

    #[test]
    fn statement_has_identifiers_only() {
        let s = statement(DbKind::Postgres, Some("app\"x"), "us\"ers", "id", "na\"me", 3);
        assert_eq!(s, r#"SELECT "id", "na""me" FROM "app""x"."us""ers" WHERE "id" IN ($1, $2, $3)"#);
        let s = statement(DbKind::Mysql, Some("shop"), "us`ers", "id", "name", 2);
        assert_eq!(s, "SELECT /*+ MAX_EXECUTION_TIME(1500) */ `id`, `name` FROM `us``ers` WHERE `id` IN (?, ?)");
        let s = statement(DbKind::Sqlite, None, "customers", "id", "name", 1);
        assert_eq!(s, r#"SELECT "id", "name" FROM "customers" WHERE "id" IN (?)"#);
    }

    #[test]
    fn params_distinct_and_bounded() {
        let vals: Vec<serde_json::Value> = vec!["1".into(), "1".into(), 2.into(), "x'); DROP TABLE t; --".into(), serde_json::Value::Null];
        let (texts, p) = params(&vals, true);
        assert_eq!(texts, vec!["1", "2"]);
        assert_eq!(p, vec![Param::Int(1), Param::Int(2)]);
        let (texts, p) = params(&vals, false);
        assert_eq!(texts.len(), 3);
        assert_eq!(p[2], Param::Text("x'); DROP TABLE t; --".into()));
        let many: Vec<serde_json::Value> = (0..1000).map(|i| i.to_string().into()).collect();
        assert_eq!(params(&many, true).1.len(), MAX_VALUES);
    }

    #[test]
    fn clip_long_names() {
        assert_eq!(clip("  张三\n"), "张三");
        let long = "a".repeat(200);
        assert_eq!(clip(&long).chars().count(), MAX_LABEL_CHARS);
    }
}
