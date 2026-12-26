//! Hiding sensitive values from agents.
//!
//! SQL results: a column is hidden when the database says it comes from a sensitive column
//! (PostgreSQL: the table OID and column number in the row description; MySQL: `org_table` /
//! `org_name`; SQLite: the column's origin). Columns read through a view are traced through
//! the view's definition. A column the database cannot trace (an expression, a CTE, a whole-row
//! value) is hidden when its expression — or, when the select list cannot be matched to the
//! result, the whole query — names a sensitive column, a view column that is sensitive, or
//! reads a whole row of a table that has one (`row_to_json(u)`, `u.*`, `t::text`).
//!
//! MongoDB: field paths are replaced in every returned document; pipelines that copy a
//! sensitive field elsewhere are refused. Redis: replies about keys matching a sensitive
//! pattern are replaced.

use std::collections::{HashMap, HashSet};

use serde_json::Value as Json;

use super::access::Sensitive;
use super::guard::sql::{Tok, Token};

pub const HIDDEN: &str = "[已隐藏]";

/// The sensitive items of one connection, matched case-insensitively.
#[derive(Debug, Clone, Default)]
pub struct SensitiveSet {
    items: Vec<Sensitive>,
    /// Hidden in results, and counted by the statement rules only when the statement reads
    /// their table (`pg_stat_activity.query` with the connection's own account).
    display_only: Vec<Sensitive>,
    /// Tables agents may not read at all (SQLite FTS over sensitive data, lower case).
    pub blocked: HashSet<String>,
    /// SQLite indexes on sensitive columns (no `INDEXED BY`, lower case).
    pub indexes: HashSet<String>,
}

fn same(a: &str, b: &str) -> bool {
    a.eq_ignore_ascii_case(b) || a.to_lowercase() == b.to_lowercase()
}

impl SensitiveSet {
    pub fn new(items: &[Sensitive]) -> Self {
        Self {
            items: items.to_vec(),
            ..Default::default()
        }
    }

    /// The marks plus what the database derives from them ([`super::derive`]).
    pub fn derived(marks: &[Sensitive], d: &super::derive::Derived) -> Self {
        Self {
            items: d.expand(marks),
            blocked: d.blocked_names().into_iter().collect(),
            indexes: d.indexes.iter().cloned().collect(),
            ..Default::default()
        }
    }

    /// More items (问答: the health check's columns, names that look sensitive).
    pub fn with_items(mut self, extra: impl IntoIterator<Item = Sensitive>) -> Self {
        for i in extra {
            if !self.items.contains(&i) {
                self.items.push(i);
            }
        }
        self
    }

    pub fn with_display_only(mut self, item: Sensitive) -> Self {
        self.display_only.push(item);
        self
    }

    pub fn display_only(&self) -> &[Sensitive] {
        &self.display_only
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    fn scope_ok(item: &Sensitive, database: Option<&str>, schema: Option<&str>) -> bool {
        let db_ok = match (&item.database, database) {
            (Some(want), Some(have)) => same(want, have),
            _ => true,
        };
        let schema_ok = match (&item.schema, schema) {
            (Some(want), Some(have)) => same(want, have),
            _ => true,
        };
        db_ok && schema_ok
    }

    /// A SQL table column.
    pub fn column(
        &self,
        database: Option<&str>,
        schema: Option<&str>,
        table: &str,
        column: &str,
    ) -> bool {
        self.items.iter().chain(&self.display_only).any(|i| {
            Self::scope_ok(i, database, schema) && same(&i.table, table) && same(&i.name, column)
        })
    }

    /// Sensitive column names of `database` (lower case), for finding them in query text.
    pub fn names(&self, database: Option<&str>) -> HashSet<String> {
        self.items
            .iter()
            .filter(|i| Self::scope_ok(i, database, None))
            .map(|i| i.name.to_lowercase())
            .collect()
    }

    /// Tables (lower case) that have a sensitive column in `database`.
    pub fn tables(&self, database: Option<&str>) -> HashSet<String> {
        self.items
            .iter()
            .filter(|i| Self::scope_ok(i, database, None))
            .map(|i| i.table.to_lowercase())
            .collect()
    }

    /// Whether `item` counts in one of `dbs` (lower case; `None`: every database).
    fn in_dbs(item: &Sensitive, dbs: Option<&HashSet<String>>) -> bool {
        match (&item.database, dbs) {
            (Some(d), Some(set)) => set.contains(&d.to_lowercase()),
            _ => true,
        }
    }

    /// [`Self::names`] for a statement that reads the databases `dbs` (MySQL / MariaDB, where
    /// one connection reads every database the account may; `None`: can't tell, all of them).
    pub fn names_in(&self, dbs: Option<&HashSet<String>>) -> HashSet<String> {
        self.items
            .iter()
            .filter(|i| Self::in_dbs(i, dbs))
            .map(|i| i.name.to_lowercase())
            .collect()
    }

    /// [`Self::tables`] for a statement that reads the databases `dbs` (see [`Self::names_in`]).
    pub fn tables_in(&self, dbs: Option<&HashSet<String>>) -> HashSet<String> {
        self.items
            .iter()
            .filter(|i| Self::in_dbs(i, dbs))
            .map(|i| i.table.to_lowercase())
            .collect()
    }

    /// The sensitive items (marks and what was derived from them).
    pub fn items(&self) -> &[Sensitive] {
        &self.items
    }

    /// MongoDB: sensitive field paths of a collection.
    pub fn fields(&self, database: Option<&str>, collection: &str) -> Vec<String> {
        self.items
            .iter()
            .filter(|i| Self::scope_ok(i, database, None) && same(&i.table, collection))
            .map(|i| i.name.clone())
            .collect()
    }

    /// Redis: whether a key matches a sensitive pattern of `db`.
    pub fn key(&self, db: u32, key: &[u8]) -> bool {
        let db = db.to_string();
        self.items
            .iter()
            .any(|i| Self::scope_ok(i, Some(&db), None) && glob(i.name.as_bytes(), key))
    }

    /// Redis: the sensitive key patterns of `db`.
    pub fn key_patterns(&self, db: u32) -> Vec<String> {
        let db = db.to_string();
        self.items
            .iter()
            .filter(|i| Self::scope_ok(i, Some(&db), None))
            .map(|i| i.name.clone())
            .collect()
    }

    /// SQLite: a table agents may not read at all (FTS over sensitive data).
    pub fn table_blocked(&self, table: &str) -> bool {
        self.blocked.contains(&table.to_lowercase())
    }
}

/// Redis-style glob: `*`, `?`, `[abc]`, `[^a]`, `[a-z]`, `\x`.
pub fn glob(pat: &[u8], s: &[u8]) -> bool {
    fn m(p: &[u8], s: &[u8]) -> bool {
        if p.is_empty() {
            return s.is_empty();
        }
        match p[0] {
            b'*' => (0..=s.len()).any(|k| m(&p[1..], &s[k..])),
            b'?' => !s.is_empty() && m(&p[1..], &s[1..]),
            b'[' => {
                if s.is_empty() {
                    return false;
                }
                let mut i = 1;
                let neg = p.get(1) == Some(&b'^');
                if neg {
                    i += 1;
                }
                let mut hit = false;
                while i < p.len() && p[i] != b']' {
                    if p[i] == b'\\' && i + 1 < p.len() {
                        hit |= p[i + 1] == s[0];
                        i += 2;
                    } else if i + 2 < p.len() && p[i + 1] == b'-' && p[i + 2] != b']' {
                        hit |= p[i] <= s[0] && s[0] <= p[i + 2];
                        i += 3;
                    } else {
                        hit |= p[i] == s[0];
                        i += 1;
                    }
                }
                if i >= p.len() {
                    return false;
                }
                hit != neg && m(&p[i + 1..], &s[1..])
            }
            b'\\' if p.len() > 1 => !s.is_empty() && p[1] == s[0] && m(&p[2..], &s[1..]),
            c => !s.is_empty() && c == s[0] && m(&p[1..], &s[1..]),
        }
    }
    // Patterns are short; guard against pathological backtracking anyway.
    pat.len() <= 256 && s.len() <= 4096 && m(pat, s)
}

// ---------------------------------------------------------------------------------------
// SQL text
// ---------------------------------------------------------------------------------------

/// What counts as "naming sensitive data" in query text.
#[derive(Debug, Clone, Default)]
pub struct TextRules {
    /// Sensitive column names (base tables, and sensitive view columns).
    pub names: HashSet<String>,
    /// Tables and views holding a sensitive column; a whole-row reference to them leaks it.
    pub tables: HashSet<String>,
    /// Of `names`, those hidden only because this login can't see the definition of a view
    /// that gives them (MySQL / MariaDB without SHOW VIEW), with that view: a refusal says
    /// so, not that the owner marked them.
    pub unseen: HashMap<String, String>,
}

impl TextRules {
    pub fn is_empty(&self) -> bool {
        self.names.is_empty() && self.tables.is_empty()
    }
}

const NOT_ALIAS: &[&str] = &[
    "WHERE",
    "JOIN",
    "INNER",
    "LEFT",
    "RIGHT",
    "FULL",
    "CROSS",
    "NATURAL",
    "ON",
    "USING",
    "GROUP",
    "ORDER",
    "LIMIT",
    "OFFSET",
    "HAVING",
    "WINDOW",
    "UNION",
    "EXCEPT",
    "INTERSECT",
    "FETCH",
    "FOR",
    "LATERAL",
    "TABLESAMPLE",
    "AS",
    "SELECT",
    "FROM",
    "WITH",
    "VALUES",
    "AND",
    "OR",
    "NOT",
    "IN",
    "IS",
    "BY",
    "RETURNING",
    "STRAIGHT_JOIN",
    "USE",
    "FORCE",
    "IGNORE",
    "PARTITION",
    "QUALIFY",
    "ONLY",
    // `SHOW COLUMNS IN users LIKE 'e%'`
    "LIKE",
];

/// Names a sensitive table goes by in this query: its own name and its aliases.
pub fn table_aliases(tokens: &[Token], rules: &TextRules) -> HashSet<String> {
    let mut out: HashSet<String> = rules.tables.clone();
    for (i, t) in tokens.iter().enumerate() {
        let Some(name) = t.name() else { continue };
        if !rules.tables.contains(&name) {
            continue;
        }
        // `schema.table`: the alias follows the last part.
        if tokens.get(i + 1).is_some_and(|n| n.is_punct(".")) {
            continue;
        }
        let mut j = i + 1;
        if tokens.get(j).is_some_and(|n| n.is_word("AS")) {
            j += 1;
        }
        if let Some(a) = tokens.get(j) {
            let alias = match &a.tok {
                Tok::Word(w) if !NOT_ALIAS.contains(&w.to_ascii_uppercase().as_str()) => {
                    Some(w.to_lowercase())
                }
                Tok::Quoted(q) => Some(q.to_lowercase()),
                _ => None,
            };
            if let Some(alias) = alias {
                out.insert(alias);
            }
        }
    }
    out
}

/// Whether tokens name a sensitive column, or take a whole row (`u`, `u.*`, `users`) of a
/// table that has one.
pub fn mentions(tokens: &[Token], rules: &TextRules, aliases: &HashSet<String>) -> bool {
    (0..tokens.len()).any(|i| {
        tokens[i].name().is_some_and(|n| rules.names.contains(&n))
            || whole_row_ref(tokens, i, aliases)
    })
}

/// Whether token `i` takes a whole row of a sensitive table as a value: `row_to_json(u)`,
/// `u.*`, `users::text` — not `FROM users u` (the table itself) or `u.col` (a column).
fn whole_row_ref(tokens: &[Token], i: usize, aliases: &HashSet<String>) -> bool {
    let Some(name) = tokens[i].name() else {
        return false;
    };
    if !aliases.contains(&name) {
        return false;
    }
    let next = tokens.get(i + 1);
    let prev = i.checked_sub(1).and_then(|p| tokens.get(p));
    let dotted_after = next.is_some_and(|n| n.is_punct("."));
    let star = dotted_after && tokens.get(i + 2).is_some_and(|n| n.is_punct("*"));
    let in_from = prev.and_then(Token::keyword).is_some_and(|k| {
        matches!(
            k.as_str(),
            "FROM" | "JOIN" | "UPDATE" | "INTO" | "TABLE" | "AS"
        )
    }) || prev.is_some_and(|p| p.is_punct(".") || p.is_punct(",")) && !dotted_after;
    star || (!dotted_after && !in_from_list(tokens, i) && !in_from && !structure_name(tokens, i))
}

/// Whether token `i` is the table of MySQL's `DESCRIBE t` / `DESC t` / `EXPLAIN t` (its
/// columns, like `SHOW COLUMNS FROM t`), written right after the word, with or without its
/// database. Followed by a statement (`DESCRIBE SELECT …`) the word is EXPLAIN.
fn described_table(tokens: &[Token], i: usize) -> bool {
    let Some(s) = tokens.iter().position(|t| !t.is_punct("(")) else {
        return false;
    };
    let lead = ["DESCRIBE", "DESC", "EXPLAIN"];
    if !lead.iter().any(|w| tokens[s].is_word(w)) {
        return false;
    }
    // EXPLAIN's own words and the statements it explains.
    let statement = [
        "SELECT", "WITH", "TABLE", "VALUES", "INSERT", "UPDATE", "DELETE", "REPLACE", "FORMAT", "ANALYZE",
        "EXTENDED", "PARTITIONS", "FOR",
    ];
    let first = s + 1;
    if tokens.get(first).is_none_or(|t| t.name().is_none() || statement.iter().any(|w| t.is_word(w))) {
        return false;
    }
    i == first || (i == first + 2 && tokens[first + 1].is_punct("."))
}

/// Where MySQL's `SHOW [EXTENDED] [FULL] COLUMNS|FIELDS {FROM|IN} t [{FROM|IN} db]` names its
/// table: the index of the token right after the first FROM / IN.
fn show_columns_table(tokens: &[Token]) -> Option<usize> {
    if !tokens.first()?.is_word("SHOW") {
        return None;
    }
    let mut i = 1;
    for w in ["EXTENDED", "FULL"] {
        if tokens.get(i).is_some_and(|t| t.is_word(w)) {
            i += 1;
        }
    }
    let lists = tokens.get(i).is_some_and(|t| t.is_word("COLUMNS") || t.is_word("FIELDS"));
    let from = tokens.get(i + 1).is_some_and(|t| t.is_word("FROM") || t.is_word("IN"));
    (lists && from).then_some(i + 2)
}

/// Whether token `i` is a name in `SHOW … COLUMNS FROM|IN t [FROM|IN db]` (the table, with or
/// without its database, or the database): the table whose columns are listed, not its rows.
fn shown_table(tokens: &[Token], i: usize) -> bool {
    let Some(t) = show_columns_table(tokens) else {
        return false;
    };
    let end = if tokens.get(t + 1).is_some_and(|n| n.is_punct(".")) { t + 2 } else { t };
    let db = tokens.get(end + 1).is_some_and(|n| n.is_word("FROM") || n.is_word("IN"));
    i == t || i == end || (db && i == end + 2)
}

/// Whether token `i` is the column of `DESCRIBE t col` (which of the table's columns to
/// describe: a name, never a value), the statement's last word.
fn described_column(tokens: &[Token], i: usize) -> bool {
    let Some(s) = tokens.iter().position(|t| !t.is_punct("(")) else {
        return false;
    };
    let first = s + 1;
    if !described_table(tokens, first) {
        return false;
    }
    let end = if tokens.get(first + 1).is_some_and(|n| n.is_punct(".")) { first + 2 } else { first };
    i == end + 1 && i + 1 == tokens.len()
}

/// Whether token `i` names the table (or its database, or the column of `DESCRIBE t col`)
/// whose structure a MySQL `SHOW … COLUMNS` / `DESCRIBE` lists: a name, not a value.
fn structure_name(tokens: &[Token], i: usize) -> bool {
    described_table(tokens, i) || described_column(tokens, i) || shown_table(tokens, i)
}

/// Whether a MySQL statement lists a table's columns: `SHOW [EXTENDED] [FULL] COLUMNS|FIELDS
/// FROM|IN t …` or `DESCRIBE|DESC|EXPLAIN t [col | 'pattern']`. Its rows are the table's
/// structure (names, types, defaults, comments: what `describe_table` gives), never its
/// data, whichever of them LIKE / WHERE keeps.
pub fn describes_structure(tokens: &[Token]) -> bool {
    show_columns_table(tokens).is_some()
        || tokens.iter().position(|t| !t.is_punct("(")).is_some_and(|s| described_table(tokens, s + 1))
}

/// Whether the query reads a table (or view) holding a sensitive column, or names one.
pub fn references(tokens: &[Token], rules: &TextRules) -> bool {
    tokens
        .iter()
        .filter_map(Token::name)
        .any(|n| rules.tables.contains(&n) || rules.names.contains(&n))
}

/// One SELECT of a query: its parenthesis depth (0: the statement's own select list), the
/// index of the SELECT keyword and the token ranges `[start, end)` of its select-list items.
struct SelectList {
    depth: i32,
    at: usize,
    items: Vec<(usize, usize)>,
}

fn select_lists(tokens: &[Token]) -> Vec<SelectList> {
    let mut out = Vec::new();
    let mut depth = 0i32;
    for (i, t) in tokens.iter().enumerate() {
        if t.is_punct("(") {
            depth += 1;
        } else if t.is_punct(")") {
            depth -= 1;
        } else if t.is_word("SELECT") {
            out.push(SelectList {
                depth,
                at: i,
                items: list_ranges(tokens, i + 1),
            });
        }
    }
    out
}

/// The tokens of the (sub)query starting at `at`, up to the parenthesis that closes it.
fn scope(tokens: &[Token], at: usize) -> &[Token] {
    let mut depth = 0i32;
    let mut end = at;
    while end < tokens.len() {
        if tokens[end].is_punct("(") {
            depth += 1;
        } else if tokens[end].is_punct(")") {
            depth -= 1;
            if depth < 0 {
                break;
            }
        }
        end += 1;
    }
    &tokens[at..end]
}

/// Words that can end a select item without being its alias.
const NOT_OUTPUT_ALIAS: &[&str] = &[
    "NULL", "TRUE", "FALSE", "END", "ASC", "DESC", "UNKNOWN", "DISTINCT", "ALL", "FIRST", "LAST",
];

/// The name a select item gives its column (`expr AS x`, `expr x`) and where that name is.
fn item_alias(tokens: &[Token], (s, e): (usize, usize)) -> Option<(usize, String)> {
    let n = e.checked_sub(s)?;
    if n >= 3 && tokens[e - 2].is_word("AS") {
        return tokens[e - 1].name().map(|a| (e - 1, a));
    }
    if n < 2 {
        return None;
    }
    let alias = match &tokens[e - 1].tok {
        Tok::Quoted(q) => q.to_lowercase(),
        Tok::Word(w) => {
            let up = w.to_ascii_uppercase();
            if NOT_ALIAS.contains(&up.as_str()) || NOT_OUTPUT_ALIAS.contains(&up.as_str()) {
                return None;
            }
            w.to_lowercase()
        }
        _ => return None,
    };
    // `t.col`, `x::type`, `a + b`: the last word belongs to the expression.
    let prev = &tokens[e - 2];
    let ends_expr = matches!(
        prev.tok,
        Tok::Word(_) | Tok::Quoted(_) | Tok::Str | Tok::Number | Tok::Param
    ) || prev.is_punct(")");
    ends_expr.then_some((e - 1, alias))
}

/// The query's text rules with the output names of sensitive expressions added
/// (`SELECT email AS e … ORDER BY e`: `e` is the e-mail address under another name), the
/// names its sensitive tables go by, and where those output names are defined (they are not
/// uses).
pub struct Expanded {
    pub rules: TextRules,
    pub aliases: HashSet<String>,
    alias_defs: HashSet<usize>,
}

pub fn expand(tokens: &[Token], rules: &TextRules) -> Expanded {
    let mut r = rules.clone();
    let mut alias_defs = HashSet::new();
    let mut named: Vec<(usize, usize, String)> = Vec::new();
    for list in select_lists(tokens) {
        for &(s, e) in &list.items {
            if let Some((at, a)) = item_alias(tokens, (s, e)) {
                alias_defs.insert(at);
                named.push((s, at, a));
            }
        }
    }
    loop {
        let aliases = table_aliases(tokens, &r);
        let mut changed = false;
        for (s, at, a) in &named {
            if !r.names.contains(a) && mentions(&tokens[*s..*at], &r, &aliases) {
                r.names.insert(a.clone());
                changed = true;
            }
        }
        if !changed {
            return Expanded {
                rules: r,
                aliases,
                alias_defs,
            };
        }
    }
}

/// A column alias list (`FROM t AS u(a, b)`, `FROM t u(a, b)`, `WITH c(a, b) AS (…)`): it
/// renames columns by position, so a sensitive column can come back under any name.
fn column_alias_list(tokens: &[Token]) -> bool {
    (0..tokens.len()).any(|i| {
        if tokens[i].name().is_none() || !tokens.get(i + 1).is_some_and(|t| t.is_punct("(")) {
            return false;
        }
        // Names only, separated by commas.
        let mut j = i + 2;
        loop {
            if !tokens.get(j).is_some_and(|t| t.name().is_some()) {
                return false;
            }
            j += 1;
            match tokens.get(j) {
                Some(t) if t.is_punct(",") => j += 1,
                Some(t) if t.is_punct(")") => break,
                _ => return false,
            }
        }
        let prev = i.checked_sub(1).map(|p| &tokens[p]);
        let after_as = prev.is_some_and(|p| p.is_word("AS"));
        let cte = tokens.get(j + 1).is_some_and(|t| t.is_word("AS"))
            && tokens
                .get(j + 2)
                .is_some_and(|t| t.is_punct("(") || t.is_word("MATERIALIZED") || t.is_word("NOT"));
        // `JOIN t USING (a)`, `t PARTITION (p0)`: the name is a keyword, not an alias.
        let alias_word = match &tokens[i].tok {
            Tok::Word(w) => !NOT_ALIAS.contains(&w.to_ascii_uppercase().as_str()),
            _ => true,
        };
        let relation_alias = alias_word
            && prev.is_some_and(|p| match &p.tok {
                Tok::Quoted(_) => true,
                Tok::Word(w) => !NOT_ALIAS.contains(&w.to_ascii_uppercase().as_str()),
                _ => p.is_punct(")"),
            })
            && in_from_list(tokens, i);
        after_as || cte || relation_alias
    })
}

/// Like [`one_list`], as index ranges.
fn list_ranges(tokens: &[Token], mut i: usize) -> Vec<(usize, usize)> {
    while let Some(k) = tokens.get(i).and_then(Token::keyword) {
        match k.as_str() {
            "DISTINCT"
            | "ALL"
            | "DISTINCTROW"
            | "HIGH_PRIORITY"
            | "STRAIGHT_JOIN"
            | "SQL_SMALL_RESULT"
            | "SQL_BIG_RESULT"
            | "SQL_BUFFER_RESULT"
            | "SQL_NO_CACHE"
            | "SQL_CALC_FOUND_ROWS" => {
                i += 1;
                if k == "DISTINCT" && tokens.get(i).is_some_and(|t| t.is_word("ON")) {
                    i += 1;
                    i = skip_parens(tokens, i);
                }
            }
            _ => break,
        }
    }
    let mut items = Vec::new();
    let mut start = i;
    let mut depth = 0i32;
    while i < tokens.len() {
        let t = &tokens[i];
        if t.is_punct("(") {
            depth += 1;
        } else if t.is_punct(")") {
            if depth == 0 {
                break;
            }
            depth -= 1;
        } else if depth == 0 {
            if t.is_punct(",") {
                items.push((start, i));
                start = i + 1;
            } else if t.keyword().is_some_and(|k| LIST_END.contains(&k.as_str())) {
                break;
            }
        }
        i += 1;
    }
    if i > start {
        items.push((start, i));
    }
    items
}

/// A select item that is `*` or `x.*`.
fn star_item(tokens: &[Token], (s, e): (usize, usize)) -> bool {
    let item = &tokens[s..e];
    item.last().is_some_and(|t| t.is_punct("*"))
        && (item.len() == 1 || item.len() >= 2 && item[item.len() - 2].is_punct("."))
}

/// Whether the item `[s, e)` is just a column reference (`col`, `t.col`, `s.t.col`, a whole-row
/// alias `u`), with or without an alias, and `i` is that reference.
fn plain_item(tokens: &[Token], (s, e): (usize, usize), i: usize) -> bool {
    let mut item = &tokens[s..e];
    let n = item.len();
    if n >= 3 && item[n - 2].is_word("AS") {
        item = &item[..n - 2];
    } else if n >= 2 && item[n - 1].name().is_some() && item[n - 2].name().is_some() {
        item = &item[..n - 1];
    }
    if item.is_empty() || s + item.len() - 1 != i {
        return false;
    }
    // name (. name)*
    item.iter().enumerate().all(|(k, t)| {
        if k % 2 == 0 {
            matches!(t.tok, Tok::Word(_) | Tok::Quoted(_))
        } else {
            t.is_punct(".")
        }
    }) && item.len() % 2 == 1
}

/// `x IS [NOT] NULL` where `x` (token `i`, possibly qualified) stands alone: only whether the
/// value is null comes out of it.
fn null_test(tokens: &[Token], i: usize) -> bool {
    let is = tokens.get(i + 1).is_some_and(|t| t.is_word("IS"));
    let null = match tokens.get(i + 2) {
        Some(t) if t.is_word("NULL") => true,
        Some(t) if t.is_word("NOT") => tokens.get(i + 3).is_some_and(|t| t.is_word("NULL")),
        _ => false,
    };
    if !(is && null) {
        return false;
    }
    // Walk back over the qualifier (`s.t.col`), then require a clause boundary: anything else
    // (`'{…}'::jsonb -> col IS NULL`) could turn the value into a null / not-null answer.
    let mut j = i;
    while j >= 2 && tokens[j - 1].is_punct(".") && tokens[j - 2].name().is_some() {
        j -= 2;
    }
    let Some(prev) = j.checked_sub(1).map(|p| &tokens[p]) else {
        return true;
    };
    prev.is_punct("(")
        || prev.is_punct(",")
        || prev.keyword().is_some_and(|k| {
            matches!(
                k.as_str(),
                "WHERE"
                    | "AND"
                    | "OR"
                    | "NOT"
                    | "ON"
                    | "WHEN"
                    | "THEN"
                    | "ELSE"
                    | "SELECT"
                    | "HAVING"
            )
        })
}

/// The deepest nesting of subqueries [`check_positions_for`] reads; deeper queries are refused.
const MAX_NESTING: usize = 32;

/// How deeply subqueries nest in `tokens`: the most parentheses around a SELECT that each have
/// a SELECT directly inside. Other parentheses (`REPLACE(REPLACE(…`, `((a + b))`) don't count:
/// they cost the checks nothing more. Unbalanced closers are ignored.
fn subquery_depth(tokens: &[Token]) -> usize {
    // Each open parenthesis, and whether a SELECT is directly inside it.
    let mut open: Vec<bool> = Vec::new();
    let (mut depth, mut max) = (0usize, 0usize);
    for t in tokens {
        if t.is_punct("(") {
            open.push(false);
        } else if t.is_punct(")") {
            if open.pop() == Some(true) {
                depth -= 1;
            }
        } else if t.is_word("SELECT") {
            if let Some(inner @ false) = open.last_mut() {
                *inner = true;
                depth += 1;
                max = max.max(depth);
            }
        }
    }
    max
}

/// Where sensitive data may appear in a query: a sensitive column (any column of that name,
/// whichever table it belongs to) or a whole row of a table that has one only as a plain item
/// of the statement's own select list — where it is hidden in the result — or in
/// `x IS [NOT] NULL`. Anywhere else (WHERE, JOIN, ORDER BY, GROUP BY, HAVING, a function's
/// argument, a subquery's select list) its value could be worked out from the rows that come
/// back, so the query is refused.
pub fn check_positions(tokens: &[Token], rules: &TextRules) -> Result<(), super::guard::Rejection> {
    check_positions_for(tokens, rules, true)
}

/// [`check_positions`], with `null_tests` false where `x IS [NOT] NULL` cannot answer: SQLite's
/// authorizer reads sensitive columns as NULL, so the test would silently be wrong (every row
/// "has no value") — refused there, and the hint does not suggest it.
pub fn check_positions_for(
    tokens: &[Token],
    rules: &TextRules,
    null_tests: bool,
) -> Result<(), super::guard::Rejection> {
    use super::guard::Rejection;
    if rules.is_empty() || !references(tokens, rules) {
        return Ok(());
    }
    // The position checks below rescan each nested SELECT to the end of the text, so subqueries
    // nested thousands of levels deep would take minutes. Nothing written by hand comes close to
    // this many levels of subqueries; such a query is refused instead of being checked.
    if subquery_depth(tokens) > MAX_NESTING {
        return Err(Rejection::new(tras!(AGENT_MCP_SENSITIVE_TOO_DEEP)));
    }
    let base = rules.names.clone();
    let rules_names_base = |t: &Token, _: &TextRules| t.name().is_some_and(|n| base.contains(&n));
    let Expanded {
        rules: expanded,
        aliases,
        alias_defs,
    } = expand(tokens, rules);
    let rules = &expanded;
    let lists = select_lists(tokens);
    let outer: Vec<(usize, usize)> = lists
        .iter()
        .filter(|l| l.depth == 0)
        .flat_map(|l| l.items.iter().copied())
        .collect();
    let hint = if null_tests {
        tras!(AGENT_MCP_OWNER_MARKED_THESE_COLUMNS_SENSITIVE_THEY)
    } else {
        tras!(AGENT_MCP_OWNER_MARKED_THESE_COLUMNS_SENSITIVE)
    };
    let sensitive_in = |toks: &[Token]| {
        toks.iter()
            .filter_map(Token::name)
            .any(|n| rules.tables.contains(&n))
    };
    // `SELECT *` / `x.*` / `TABLE t` inside a subquery or CTE over a table with sensitive
    // columns carries them into a place where the result cannot tell where they came from.
    for l in &lists {
        if l.depth > 0
            && l.items.iter().any(|r| star_item(tokens, *r))
            && sensitive_in(scope(tokens, l.at))
        {
            return Err(
                Rejection::new(tras!(AGENT_MCP_SUBQUERY_CTE_READS_TABLE_SENSITIVE))
                    .hint(tras!(AGENT_MCP_LIST_NON_SENSITIVE_COLUMNS_NEED)),
            );
        }
    }
    if column_alias_list(tokens) {
        return Err(
            Rejection::new(tras!(AGENT_MCP_QUERY_READS_TABLE_SENSITIVE_COLUMNS_SO_COLUMN))
                .hint(tras!(AGENT_MCP_NAME_NON_SENSITIVE_COLUMNS_NEED)),
        );
    }
    let mut depth = 0i32;
    for (i, t) in tokens.iter().enumerate() {
        if t.is_punct("(") {
            depth += 1;
        } else if t.is_punct(")") {
            depth -= 1;
        }
        if t.is_word("TABLE")
            && i > 0
            && depth > 0
            && sensitive_in(&tokens[i..(i + 4).min(tokens.len())])
        {
            return Err(
                Rejection::new(tras!(AGENT_MCP_QUERY_READS_TABLE_SENSITIVE_COLUMNS_SO_TABLE))
                    .hint(tras!(AGENT_MCP_LIST_NON_SENSITIVE_COLUMNS_NEED)),
            );
        }
        if t.is_word("NATURAL") {
            return Err(
                Rejection::new(tras!(AGENT_MCP_QUERY_READS_TABLE_SENSITIVE_COLUMNS_SO))
                    .hint(tras!(AGENT_MCP_USE_JOIN_NON_SENSITIVE_COLUMNS)),
            );
        }
        // `ORDER BY 2` / `GROUP BY 2`: by whatever the second column is, sensitive or not.
        if t.tok == Tok::Number
            && i >= 2
            && (tokens[i - 1].is_word("BY")
                && (tokens[i - 2].is_word("ORDER") || tokens[i - 2].is_word("GROUP"))
                || tokens[i - 1].is_punct(",") && after_order_or_group_by(tokens, i))
            && tokens.get(i + 1).is_none_or(|n| {
                n.is_punct(",")
                    || n.is_punct(")")
                    || n.keyword().is_some_and(|k| {
                        matches!(k.as_str(), "ASC" | "DESC" | "NULLS" | "WITH")
                            || LIST_END.contains(&k.as_str())
                    })
            })
        {
            return Err(
                Rejection::new(tras!(AGENT_MCP_QUERY_READS_TABLE_SENSITIVE_COLUMNS))
                    .hint(tras!(AGENT_MCP_WRITE_NAMES_NON_SENSITIVE_COLUMNS)),
            );
        }
        if alias_defs.contains(&i) {
            continue;
        }
        let is_name = t.name().is_some_and(|n| rules.names.contains(&n))
            && !(i > 0 && tokens[i - 1].is_word("AS"))
            && !structure_name(tokens, i);
        let is_row = !is_name && whole_row_ref(tokens, i, &aliases);
        if !is_name && !is_row {
            continue;
        }
        let what = t.name().unwrap_or_default();
        let in_outer_plain = outer
            .iter()
            .any(|&(s, e)| s <= i && i < e && plain_item(tokens, (s, e), i));
        let star_outer = is_row
            && tokens.get(i + 1).is_some_and(|n| n.is_punct("."))
            && outer
                .iter()
                .any(|&(s, e)| s <= i && i < e && star_item(tokens, (s, e)));
        if in_outer_plain || star_outer {
            continue;
        }
        if null_test(tokens, i) {
            if null_tests {
                continue;
            }
            return Err(
                Rejection::new(tra!(AGENT_MCP_SQLITE_NULL_NOT_NULL_CANT, what))
                    .hint(tras!(AGENT_MCP_CONNECTION_THERES_NO_WAY_TELL)),
            );
        }
        if !is_row && rules_names_base(&tokens[i], rules) {
            if let Some(view) = rules.unseen.get(&what.to_lowercase()) {
                return Err(Rejection::new(tra!(AGENT_MCP_VIEW_UNSEEN_COLUMN_ONLY_LISTED, view, what)));
            }
        }
        let msg = if is_row {
            tra!(AGENT_MCP_WHOLE_ROWS_TABLE_SENSITIVE_COLUMNS, what)
        } else if rules_names_base(&tokens[i], rules) {
            tra!(AGENT_MCP_SENSITIVE_COLUMN_WHAT_CAN_ONLY, what)
        } else {
            tra!(AGENT_MCP_WHAT_ALIAS_SENSITIVE_COLUMN_CAN, what)
        };
        return Err(Rejection::new(msg).hint(hint));
    }
    Ok(())
}

/// Whether token `i` is in the list of an ORDER BY / GROUP BY (same parenthesis depth).
fn after_order_or_group_by(tokens: &[Token], i: usize) -> bool {
    let mut depth = 0i32;
    let mut j = i;
    while j > 0 {
        j -= 1;
        let t = &tokens[j];
        if t.is_punct(")") {
            depth += 1;
        } else if t.is_punct("(") {
            if depth == 0 {
                return false;
            }
            depth -= 1;
        } else if depth == 0 && t.keyword().is_some() {
            if t.is_word("BY") {
                return j > 0 && (tokens[j - 1].is_word("ORDER") || tokens[j - 1].is_word("GROUP"));
            }
            if t.keyword().is_some_and(|k| {
                matches!(
                    k.as_str(),
                    "SELECT" | "FROM" | "WHERE" | "HAVING" | "LIMIT" | "ON"
                )
            }) {
                return false;
            }
        }
    }
    false
}

/// Whether token `i` sits in a FROM / JOIN list (a table reference, not a value).
fn in_from_list(tokens: &[Token], i: usize) -> bool {
    // Walk back at the same depth to the nearest clause keyword.
    let mut depth = 0i32;
    let mut j = i;
    while j > 0 {
        j -= 1;
        let t = &tokens[j];
        if t.is_punct(")") {
            depth += 1;
        } else if t.is_punct("(") {
            if depth == 0 {
                return false;
            }
            depth -= 1;
        } else if depth == 0 {
            if let Some(k) = t.keyword() {
                match k.as_str() {
                    "FROM" | "JOIN" => return true,
                    "SELECT" | "WHERE" | "ON" | "GROUP" | "ORDER" | "HAVING" | "USING" | "SET"
                    | "VALUES" | "RETURNING" => return false,
                    _ => {}
                }
            }
        }
    }
    false
}

/// The select list of each top-level SELECT (several for UNION / EXCEPT / INTERSECT), as one
/// token list per output column (the same position of every branch together). `None` when it
/// cannot be lined up with the result: a `*`, or branches of different widths.
pub fn select_items(tokens: &[Token]) -> Option<Vec<Vec<Token>>> {
    let mut lists: Vec<Vec<Vec<Token>>> = Vec::new();
    let mut depth = 0i32;
    let mut i = 0;
    while i < tokens.len() {
        let t = &tokens[i];
        if t.is_punct("(") {
            depth += 1;
        } else if t.is_punct(")") {
            depth -= 1;
        } else if depth == 0 && t.is_word("SELECT") {
            let (items, next) = one_list(tokens, i + 1);
            lists.push(items);
            i = next;
            continue;
        }
        i += 1;
    }
    let first = lists.first()?;
    let width = first.len();
    if lists.iter().any(|l| l.len() != width) {
        return None;
    }
    let mut out: Vec<Vec<Token>> = vec![Vec::new(); width];
    for l in &lists {
        for (k, item) in l.iter().enumerate() {
            // `*` or `x.*`: the list does not say which columns come out.
            let star = item.last().is_some_and(|t| t.is_punct("*"))
                && (item.len() == 1 || item.len() >= 2 && item[item.len() - 2].is_punct("."));
            if star {
                return None;
            }
            out[k].extend(item.iter().cloned());
        }
    }
    Some(out)
}

const LIST_END: &[&str] = &[
    "FROM",
    "INTO",
    "WHERE",
    "GROUP",
    "HAVING",
    "ORDER",
    "LIMIT",
    "OFFSET",
    "WINDOW",
    "UNION",
    "EXCEPT",
    "INTERSECT",
    "FETCH",
    "FOR",
];

fn one_list(tokens: &[Token], mut i: usize) -> (Vec<Vec<Token>>, usize) {
    // DISTINCT [ON (…)], ALL, MySQL modifiers.
    while let Some(k) = tokens.get(i).and_then(Token::keyword) {
        match k.as_str() {
            "DISTINCT"
            | "ALL"
            | "DISTINCTROW"
            | "HIGH_PRIORITY"
            | "STRAIGHT_JOIN"
            | "SQL_SMALL_RESULT"
            | "SQL_BIG_RESULT"
            | "SQL_BUFFER_RESULT"
            | "SQL_NO_CACHE"
            | "SQL_CALC_FOUND_ROWS" => {
                i += 1;
                if k == "DISTINCT" && tokens.get(i).is_some_and(|t| t.is_word("ON")) {
                    i += 1;
                    i = skip_parens(tokens, i);
                }
            }
            _ => break,
        }
    }
    let mut items = Vec::new();
    let mut cur = Vec::new();
    let mut depth = 0i32;
    while i < tokens.len() {
        let t = &tokens[i];
        if t.is_punct("(") {
            depth += 1;
        } else if t.is_punct(")") {
            if depth == 0 {
                break;
            }
            depth -= 1;
        } else if depth == 0 {
            if t.is_punct(",") {
                items.push(std::mem::take(&mut cur));
                i += 1;
                continue;
            }
            if t.keyword().is_some_and(|k| LIST_END.contains(&k.as_str())) {
                break;
            }
        }
        cur.push(t.clone());
        i += 1;
    }
    if !cur.is_empty() {
        items.push(cur);
    }
    (items, i)
}

fn skip_parens(tokens: &[Token], mut i: usize) -> usize {
    if !tokens.get(i).is_some_and(|t| t.is_punct("(")) {
        return i;
    }
    let mut depth = 0;
    while i < tokens.len() {
        if tokens[i].is_punct("(") {
            depth += 1;
        } else if tokens[i].is_punct(")") {
            depth -= 1;
            if depth == 0 {
                return i + 1;
            }
        }
        i += 1;
    }
    i
}

/// Where a result column comes from, as far as the database can tell.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    /// A table column: hidden when it is sensitive.
    Column { hidden: bool },
    /// Not traceable (expression, CTE, whole row…).
    Unknown,
}

/// Which result columns to hide. `sources` has one entry per result column; `tokens` is the
/// statement, which [`check_positions`] has passed: sensitive data can only be in the outer
/// select list. A column the database cannot trace (an expression, a UNION, a CTE) is hidden
/// when its own select item — in any branch of a UNION — names a sensitive column, an alias
/// of one or a whole row of a table that has one (`count(*)`, `id + 1`, `row_number()` are
/// shown). When the select list cannot be lined up with the result (`*` next to
/// expressions), every untraceable column is hidden. EXPLAIN output is a plan, not data.
pub fn hidden_columns(sources: &[Source], tokens: &[Token], rules: &TextRules) -> Vec<bool> {
    let traced = |s: &Source| matches!(s, Source::Column { hidden: true });
    if rules.is_empty() || !references(tokens, rules) {
        return sources.iter().map(traced).collect();
    }
    if super::guard::sql::first_keyword(tokens).as_deref() == Some("EXPLAIN") {
        return sources.iter().map(traced).collect();
    }
    // A statement the position rules refuse never runs; should one get here anyway, judge
    // nothing by its text.
    if check_positions(tokens, rules).is_err() {
        return sources
            .iter()
            .map(|s| traced(s) || *s == Source::Unknown)
            .collect();
    }
    let ex = expand(tokens, rules);
    let branches = select_lists(tokens).iter().filter(|l| l.depth == 0).count();
    match select_items(tokens).filter(|items| items.len() == sources.len()) {
        Some(items) => sources
            .iter()
            .zip(&items)
            .map(|(s, item)| {
                let named = mentions(item, &ex.rules, &ex.aliases);
                match s {
                    Source::Column { hidden } => *hidden || (branches > 1 && named),
                    Source::Unknown => named,
                }
            })
            .collect(),
        None => sources
            .iter()
            .map(|s| traced(s) || *s == Source::Unknown)
            .collect(),
    }
}

/// The columns of a view that may carry sensitive data, from its definition (`names` are the
/// view's columns in order). Each output column is judged by its own expression when the
/// definition is a plain select list over tables; with nested queries, every column is hidden
/// as soon as the definition names sensitive data.
pub fn view_hidden(def: &[Token], names: &[String], rules: &TextRules) -> Vec<bool> {
    if rules.is_empty() {
        return vec![false; names.len()];
    }
    let aliases = table_aliases(def, rules);
    if !mentions(def, rules, &aliases) {
        return vec![false; names.len()];
    }
    let nested = def.iter().filter(|t| t.is_word("SELECT")).count() > 1
        || def.iter().any(|t| t.is_word("WITH"));
    match select_items(def).filter(|items| items.len() == names.len() && !nested) {
        Some(items) => items
            .iter()
            .map(|item| mentions(item, rules, &aliases))
            .collect(),
        None => vec![true; names.len()],
    }
}

/// A database error as returned on a connection with sensitive data: the error code (in
/// the message, so the agent sees it) and the first line of the message with quoted parts
/// replaced. DETAIL, HINT and CONTEXT can carry a value unquoted (`xmlparse`'s detail shows
/// the input), so they are dropped.
pub fn scrub_error(mut e: crate::error::DbError) -> crate::error::DbError {
    let first = e.message.lines().next().unwrap_or("").to_owned();
    let mut msg = if raised_by_code(&e) { tras!(AGENT_MCP_RAISED_BY_DATABASE_CODE).to_owned() } else { scrub_quoted(&first) };
    if let Some(code) = e.code.as_deref().filter(|c| !c.is_empty()) {
        if !msg.contains(code) {
            msg = tra!(AGENT_MCP_MSG_ERROR_CODE_CODE, msg, code);
        }
    }
    e.message = msg;
    e.detail = None;
    e.hint = None;
    e.data = None;
    e.position = None;
    e
}

/// Whether a read's error says a name in it doesn't exist: MySQL / MariaDB 1146 (table), 1054
/// (column), 1049 (database); PostgreSQL 42P01 (table), 42703 (column), 3F000 (schema).
pub fn missing_name_error(kind: crate::drivers::DbKind, e: &crate::error::DbError) -> bool {
    let code = e.code.as_deref().unwrap_or("");
    match kind {
        crate::drivers::DbKind::Mysql => matches!(code.split(' ').next(), Some("1146" | "1054" | "1049")),
        crate::drivers::DbKind::Postgres => matches!(code, "42P01" | "42703" | "3F000"),
        _ => false,
    }
}

/// What MySQL (`field list`…) and MariaDB (`SELECT`…) write after "Unknown column 'x' in".
/// `x IN (SELECT …)` and `x = ANY (SELECT …)`: MySQL writes `IN/ALL/ANY subquery`, MariaDB
/// `IN/ALL/ANY`.
const MYSQL_CLAUSES: &[&str] = &[
    "field list", "where clause", "order clause", "group statement", "having clause", "on clause", "from clause",
    "window order by", "window partition by", "IN/ALL/ANY subquery", "SELECT", "WHERE", "ORDER BY", "GROUP BY",
    "HAVING", "ON", "FROM", "IN/ALL/ANY",
];

/// [`scrub_error`] for a read (`sent`: the statement as sent) whose error says a name doesn't
/// exist ([`missing_name_error`]). The name stays when the server said so while reading the
/// statement itself, before any data: on PostgreSQL the error points into `sent` (a position,
/// no context) at that very name; on MySQL / MariaDB `resolved` (preparing the statement, which
/// runs nothing, gives the same error). And each part of the name (split at dots) must be a
/// name `sent` writes — a string doesn't count; the database of MySQL's `Table 'db.t'` may be
/// `current_db` — and the clause of "Unknown column" one the server writes. Otherwise the error
/// is scrubbed as any other: a value can take a name's place with the same codes
/// (`'…'::regclass`, `has_column_privilege(t, v, …)`, an owner's `SIGNAL … MYSQL_ERRNO = 1146`).
pub fn scrub_read_error(
    mut e: crate::error::DbError,
    kind: crate::drivers::DbKind,
    sent: &str,
    resolved: bool,
    current_db: Option<&str>,
) -> crate::error::DbError {
    let Some(msg) = kept_name_error(&e, kind, sent, resolved, current_db) else {
        return scrub_error(e);
    };
    e.message = match e.code.as_deref().filter(|c| !c.is_empty() && !msg.contains(c)) {
        Some(code) => tra!(AGENT_MCP_MSG_ERROR_CODE_CODE, msg, code),
        None => msg,
    };
    e.detail = None;
    e.hint = None;
    e.data = None;
    e.position = None;
    e
}

fn kept_name_error(
    e: &crate::error::DbError,
    kind: crate::drivers::DbKind,
    sent: &str,
    resolved: bool,
    current_db: Option<&str>,
) -> Option<String> {
    use super::guard::sql::{lex, Backslash, Dialect};
    use crate::drivers::DbKind;
    if !missing_name_error(kind, e) || raised_by_code(e) {
        return None;
    }
    let first = e.message.lines().next()?.to_owned();
    let quoted = |head: &str, tail: &str, q: char| {
        first.strip_prefix(head)?.strip_suffix(tail).filter(|n| !n.is_empty() && !n.contains(q)).map(str::to_owned)
    };
    let (dialect, bs) = if kind == DbKind::Mysql { (Dialect::Mysql, Backslash::Escapes) } else { (Dialect::Postgres, Backslash::Literal) };
    let tokens = lex(sent, dialect, bs).ok()?;
    let written = |part: &str| tokens.iter().any(|t| t.name().is_some_and(|n| n == part.to_lowercase()));
    if kind == DbKind::Mysql {
        let code = e.code.as_deref()?.split(' ').next()?;
        let parts: Vec<String> = match code {
            "1146" => quoted("Table '", "' doesn't exist", '\'')?.split('.').map(str::to_owned).collect(),
            "1049" => vec![quoted("Unknown database '", "'", '\'')?],
            _ => {
                let inner = first.strip_prefix("Unknown column '")?.strip_suffix('\'')?;
                let (name, clause) = inner.split_once("' in '")?;
                if name.contains('\'') || !MYSQL_CLAUSES.contains(&clause) {
                    return None;
                }
                name.split('.').map(str::to_owned).collect()
            }
        };
        let db_ok = |p: &str| code == "1146" && current_db.is_some_and(|d| d.eq_ignore_ascii_case(p));
        let names_ok = match parts.as_slice() {
            [db, table] if code == "1146" => (written(db) || db_ok(db)) && written(table),
            _ if code == "1146" => false,
            ps => (1..=3).contains(&ps.len()) && ps.iter().all(|p| written(p)),
        };
        return (resolved && names_ok).then_some(first);
    }
    // PostgreSQL: raised inside a function (a context), or not pointing at the name: scrubbed.
    if e.data.as_ref().is_some_and(|d| d.get("context").is_some()) {
        return None;
    }
    let name = quoted("relation \"", "\" does not exist", '"')
        .or_else(|| quoted("missing FROM-clause entry for table \"", "\"", '"'))
        .or_else(|| quoted("column \"", "\" does not exist", '"'))
        .or_else(|| quoted("schema \"", "\" does not exist", '"'))?;
    let at = sent.char_indices().nth((e.position? as usize).checked_sub(1)?)?.0;
    let p = tokens.iter().position(|t| t.start == at)?;
    let points_at = name.split('.').enumerate().all(|(i, part)| {
        (i == 0 || tokens.get(p + 2 * i - 1).is_some_and(|t| t.is_punct(".")))
            && tokens.get(p + 2 * i).and_then(Token::name).is_some_and(|n| n == part.to_lowercase())
    });
    points_at.then_some(first)
}

/// A message the database's own code wrote — PL/pgSQL `RAISE` / `ASSERT` (SQLSTATE class P0, or
/// raised where the context says so, whatever code it was given), MySQL / MariaDB `SIGNAL`
/// (1644, SQLSTATE class 45) — can hold any value, quoted or not: [`scrub_error`] gives its code
/// only. (A `SIGNAL` that sets a server error's code and number can't be told from the server's
/// own error; its quoted parts are hidden like any other.)
fn raised_by_code(e: &crate::error::DbError) -> bool {
    let code = e.code.as_deref().unwrap_or("");
    let context = e.data.as_ref().and_then(|d| d.get("context")).and_then(|c| c.as_str()).unwrap_or("");
    code.starts_with("P0")
        || code.starts_with("1644")
        || code.contains("(45")
        || context.lines().any(|l| l.ends_with(" at RAISE") || l.ends_with(" at ASSERT"))
}

/// [`scrub_error`] for MongoDB. Its messages give values as they are, without escaping them:
/// documents and arrays with their field names and strings unchanged (`{memo: "x]}", email:
/// "…"}`), strings in double or single quotes, numbers on their own. Nothing in the text says
/// where such a value ends, so:
///
/// - from the first document, array or double-quoted value, the rest of the line is replaced;
/// - in single quotes only what `known` knows stays (operator, stage and parameter names, the
///   collections and views of the call); from any other quote the rest of the line is replaced,
///   and from the first one when they don't pair up;
/// - numbers standing on their own are replaced, but in a few whole sentences ([`kept_numbers`]);
/// - an apostrophe between letters (`can't`, `$convert's`) isn't a quote.
///
/// Only the first line is kept (a string with a line break in it goes on to the next one).
pub fn scrub_mongo_error(mut e: crate::error::DbError, known: &dyn Fn(&str) -> bool) -> crate::error::DbError {
    let first = e.message.lines().next().unwrap_or("").to_owned();
    let mut msg = scrub_mongo_line(&first, known);
    if let Some(code) = e.code.as_deref().filter(|c| !c.is_empty()) {
        if !msg.contains(code) {
            msg = tra!(AGENT_MCP_MSG_ERROR_CODE_CODE, msg, code);
        }
    }
    e.message = msg;
    e.detail = None;
    e.hint = None;
    e.data = None;
    e.position = None;
    e
}

fn scrub_mongo_line(text: &str, known: &dyn Fn(&str) -> bool) -> String {
    let chars: Vec<char> = text.chars().collect();
    let kept = kept_numbers(&chars);
    let letter = |k: Option<usize>| k.and_then(|k| chars.get(k)).is_some_and(|c| c.is_alphabetic());
    let apostrophe = |k: usize| letter(k.checked_sub(1)) && letter(Some(k + 1));
    // Quotes that don't pair up: the value in them can't be told apart, so all of it goes.
    let quotes = chars.iter().enumerate().filter(|(k, c)| **c == '\'' && !apostrophe(*k)).count();
    let paired = quotes % 2 == 0;
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while let Some(&c) = chars.get(i) {
        match c {
            '{' | '[' | '"' | '\u{201c}' | '\u{300c}' | '`' => {
                out.push_str(HIDDEN);
                return out;
            }
            '\'' if apostrophe(i) => {
                out.push(c);
                i += 1;
                continue;
            }
            '\'' => {
                let close = chars.iter().skip(i + 1).position(|&d| d == '\'').map(|n| i + 1 + n);
                let inner: Option<String> = close.map(|j| chars.get(i + 1..j).unwrap_or_default().iter().collect());
                // A closing quote right before a letter or digit may be part of a value.
                let ends = close.is_some_and(|j| !chars.get(j + 1).is_some_and(|d| d.is_alphanumeric()));
                match (close, inner) {
                    (Some(j), Some(w)) if paired && ends && (known(&w) || crate::agent::mongoexpr::known_parameter(&w)) => {
                        out.push('\'');
                        out.push_str(&w);
                        out.push('\'');
                        i = j + 1;
                    }
                    _ => {
                        out.push('\'');
                        out.push_str(HIDDEN);
                        return out;
                    }
                }
                continue;
            }
            _ => {}
        }
        let digit_at = |k: usize| chars.get(k).is_some_and(char::is_ascii_digit);
        let in_name = i > 0 && chars.get(i - 1).is_some_and(|p| p.is_alphanumeric() || matches!(p, '_' | '$' | '.'));
        if !in_name && (c.is_ascii_digit() || (c == '-' && digit_at(i + 1))) {
            let mut j = i + 1;
            while let Some(&d) = chars.get(j) {
                let exponent_sign = matches!(d, '+' | '-') && j > 0 && chars.get(j - 1).is_some_and(|p| matches!(p, 'e' | 'E'));
                if d.is_ascii_alphanumeric() || d == '.' || exponent_sign {
                    j += 1;
                } else {
                    break;
                }
            }
            // A sentence's full stop after the number stays.
            if j > i + 1 && chars.get(j - 1) == Some(&'.') {
                j -= 1;
            }
            if kept.contains(&(i, j)) {
                out.extend(chars.get(i..j).unwrap_or_default());
            } else {
                out.push_str(HIDDEN);
            }
            i = j;
            continue;
        }
        out.push(c);
        i += 1;
    }
    out
}

/// The numbers MongoDB's own sentences give about the query, not the data, as (start, end)
/// character ranges: `Expression $type takes exactly 1 arguments. 2 were passed in.`, `…; maximum
/// depth is 20` (views), `invalid argument to $limit stage: … in: $limit: -1` (and `$skip`),
/// `$sort key ordering must be 1 (for ascending) or -1 (for descending)` (what to write).
/// Matched as whole sentences: the same number anywhere else is replaced.
fn kept_numbers(chars: &[char]) -> Vec<(usize, usize)> {
    let text: String = chars.iter().collect();
    // Byte offsets to char offsets (the text may hold non-ASCII before the sentence).
    let at = |byte: usize| text.get(..byte).map_or(0, |t| t.chars().count());
    let number = |from: usize| -> Option<usize> {
        let mut j = from;
        if chars.get(j) == Some(&'-') {
            j += 1;
        }
        let digits = chars.iter().skip(j).take_while(|c| c.is_ascii_digit()).count();
        (digits > 0 && digits <= 12).then_some(j + digits)
    };
    let follows = |from: usize, s: &str| -> bool { s.chars().enumerate().all(|(k, c)| chars.get(from + k) == Some(&c)) };
    let mut out = Vec::new();
    // Expression $op takes exactly N argument(s). M were passed in.
    for (b, _) in text.match_indices(" takes exactly ") {
        let before = text.get(..b).unwrap_or("");
        let op_ok = before.rsplit_once("Expression $").is_some_and(|(_, op)| !op.is_empty() && op.chars().all(|c| c.is_ascii_alphanumeric()));
        let n0 = at(b) + " takes exactly ".chars().count();
        let Some(n1) = number(n0) else { continue };
        let mut k = n1;
        if !follows(k, " argument") {
            continue;
        }
        k += " argument".len();
        if chars.get(k) == Some(&'s') {
            k += 1;
        }
        if !follows(k, ". ") {
            continue;
        }
        let m0 = k + 2;
        let Some(m1) = number(m0) else { continue };
        let end = [" were passed in.", " was passed in."].iter().find(|s| follows(m1, s)).map(|s| m1 + s.len());
        if op_ok && end == Some(chars.len()) {
            out.push((n0, n1));
            out.push((m0, m1));
        }
    }
    // View depth too deep or view cycle detected; maximum depth is N
    for lead in ["view cycle detected; maximum depth is ", "View depth limit exceeded; maximum depth is "] {
        if let Some(b) = text.rfind(lead) {
            let n0 = at(b) + lead.chars().count();
            if let Some(n1) = number(n0) {
                if n1 == chars.len() {
                    out.push((n0, n1));
                }
            }
        }
    }
    // $sort key ordering must be 1 (for ascending) or -1 (for descending): numbers of the
    // sentence itself.
    let sort = "$sort key ordering must be 1 (for ascending) or -1 (for descending)";
    if text.ends_with(sort) {
        let s0 = chars.len() - sort.chars().count();
        let one = s0 + "$sort key ordering must be ".len();
        let minus = one + "1 (for ascending) or ".len();
        out.push((one, one + 1));
        out.push((minus, minus + 2));
    }
    // invalid argument to $limit stage: Expected a non-negative number in: $limit: N
    for stage in ["$limit", "$skip"] {
        let lead = format!("invalid argument to {stage} stage: ");
        let tail = format!(" in: {stage}: ");
        if let (Some(_), Some(b)) = (text.find(&lead), text.rfind(&tail)) {
            let n0 = at(b) + tail.chars().count();
            if let Some(n1) = number(n0) {
                if n1 == chars.len() {
                    out.push((n0, n1));
                }
            }
        }
    }
    out
}

/// Error messages of queries touching sensitive data may quote a value
/// (`invalid input syntax for type integer: "bob@example.com"`, `Key (email)=(…)`,
/// `Duplicate entry '…' for key …`): the quoted parts are replaced. MySQL and MariaDB write a
/// value as it is, quotes inside it too (`'O'Brien'`), so a part runs from its opening quote to
/// the last closing one in the text, and whatever stands between two quoted parts is hidden
/// with them; a quote that is never closed hides the rest.
pub fn scrub_quoted(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        let close = match c {
            '"' => Some('"'),
            '\'' => Some('\''),
            '“' => Some('”'),
            '「' => Some('」'),
            '(' if out.ends_with('=') => Some(')'),
            _ => None,
        };
        let Some(end) = close else {
            out.push(c);
            i += 1;
            continue;
        };
        out.push(c);
        match chars[i + 1..].iter().rposition(|&d| d == end) {
            Some(p) => {
                if p > 0 {
                    out.push_str(HIDDEN);
                }
                out.push(end);
                i += p + 2;
            }
            None => {
                if i + 1 < chars.len() {
                    out.push_str(HIDDEN);
                }
                break;
            }
        }
    }
    out
}

// ---------------------------------------------------------------------------------------
// MongoDB
// ---------------------------------------------------------------------------------------

/// A sensitive field known by its name only: what a view carries of the fields marked on the
/// collections under it, wherever the view put them or left them out ([`super::mongoviews`]).
/// Given with the paths (`"\0.email"`), it hides every field of that name and its name can't be
/// filtered on…, like the collection's own marks; no field's name holds `\0`, so it is never a
/// path of its own.
pub fn by_name(mark: &str) -> String {
    format!("{ANYWHERE}.{mark}")
}

/// What [`by_name`] starts with.
pub const ANYWHERE: &str = "\u{0}";

/// A path as the AI is told about it: the name alone for one known [`by_name`], the path of one
/// hidden [`by_value`].
pub fn shown(path: &str) -> &str {
    path.strip_prefix(ANYWHERE)
        .or_else(|| path.strip_prefix(BY_VALUE))
        .and_then(|p| p.strip_prefix('.'))
        .unwrap_or(path)
}

/// What [`by_value`] starts with.
pub const BY_VALUE: &str = "\u{1}";

/// A field hidden by what it holds: text a view made with `$toString` / `$convert` (MongoDB 8 turns
/// whole objects and arrays into such text), used as it is or only joined with `$concat`. Text
/// with `{` or `[` in it, or anything but text, is hidden; other text is given as it is
/// ([`mask_doc`]). It can't be filtered, sorted or computed on like any sensitive field; its name
/// is no sensitive name elsewhere.
pub fn by_value(path: &str) -> String {
    format!("{BY_VALUE}.{path}")
}

/// The path of one [`by_value`], or `None`.
pub fn value_path(path: &str) -> Option<&str> {
    path.strip_prefix(BY_VALUE).and_then(|p| p.strip_prefix('.'))
}

/// Whether a value of a [`by_value`] field is hidden: text that may be a whole object or array.
fn whole_as_text(v: &Json) -> bool {
    match v {
        Json::Null => false,
        Json::String(s) => s != HIDDEN && (s.contains('{') || s.contains('[')),
        _ => true,
    }
}

/// The names fields of `paths` have, lower case: what hiding by name hides wherever it is, and
/// what a query may not make ([`super::mongoexpr::made_name`]).
pub fn mongo_names(paths: &[String]) -> HashSet<String> {
    leaf_names(paths)
}

/// Replaces the value at each dotted path (through arrays) with [`HIDDEN`], and the value of
/// every field, at any depth, named like the last part of a sensitive path (a pipeline can
/// move a document under another field: `{$facet: …}`, `{$group: {_id: null, d: {$push: …}}}`).
/// Returns whether anything was replaced.
pub fn mask_doc(doc: &mut Json, paths: &[String]) -> bool {
    let mut any = false;
    for p in paths {
        if let Some(v) = value_path(p) {
            let parts: Vec<&str> = v.split('.').collect();
            any |= mask_path_if(doc, &parts, &whole_as_text);
            continue;
        }
        let parts: Vec<&str> = p.split('.').collect();
        any |= mask_path(doc, &parts);
    }
    let leaves = leaf_names(paths);
    if !leaves.is_empty() {
        any |= mask_names(doc, &leaves, 0);
    }
    any
}

/// The names a field of each path may have, lower case: its last part, and the parts before
/// it joined to that (`profile.phone` → `phone`, and `profile.phone` for a field whose name has
/// a dot in it, MongoDB 5.0's).
fn leaf_names(paths: &[String]) -> HashSet<String> {
    let mut out = HashSet::new();
    for p in paths {
        if value_path(p).is_some() {
            continue;
        }
        let parts: Vec<&str> = p.split('.').collect();
        for i in 0..parts.len() {
            let name = parts.get(i..).unwrap_or_default().join(".").to_lowercase();
            if !name.is_empty() && !name.starts_with(ANYWHERE) {
                out.insert(name);
            }
        }
    }
    out
}

fn mask_names(v: &mut Json, names: &HashSet<String>, depth: usize) -> bool {
    if depth > 200 {
        return false;
    }
    let mut any = false;
    match v {
        Json::Object(map) => {
            for (k, child) in map.iter_mut() {
                if names.contains(&k.to_lowercase()) {
                    if *child != Json::String(HIDDEN.into()) && !child.is_null() {
                        *child = Json::String(HIDDEN.into());
                        any = true;
                    }
                } else {
                    any |= mask_names(child, names, depth + 1);
                }
            }
        }
        Json::Array(items) => {
            for c in items {
                any |= mask_names(c, names, depth + 1);
            }
        }
        _ => {}
    }
    any
}

fn mask_path(v: &mut Json, parts: &[&str]) -> bool {
    mask_path_if(v, parts, &|_| true)
}

/// [`mask_path`] for the values `hide` says.
fn mask_path_if(v: &mut Json, parts: &[&str], hide: &dyn Fn(&Json) -> bool) -> bool {
    let Some((head, rest)) = parts.split_first() else {
        return false;
    };
    match v {
        Json::Object(map) => {
            // A field whose name has dots in it (`"dot.ted"`, MongoDB 5.0+) is read by the same
            // path: each way of splitting it into names is tried.
            let mut any = false;
            for i in 1..=parts.len() {
                let key = parts.get(..i).unwrap_or_default().join(".");
                let rest = parts.get(i..).unwrap_or_default();
                if let Some(child) = map.get_mut(&key) {
                    if rest.is_empty() {
                        if hide(child) {
                            *child = Json::String(HIDDEN.into());
                            any = true;
                        }
                    } else {
                        any |= mask_path_if(child, rest, hide);
                    }
                }
            }
            any
        }
        Json::Array(items) => {
            // `tags.0.x` or a path through every element.
            if let Ok(idx) = head.parse::<usize>() {
                return items.get_mut(idx).is_some_and(|c| {
                    if rest.is_empty() {
                        let h = hide(c);
                        if h {
                            *c = Json::String(HIDDEN.into());
                        }
                        h
                    } else {
                        mask_path_if(c, rest, hide)
                    }
                });
            }
            let mut any = false;
            for c in items {
                any |= mask_path_if(c, parts, hide);
            }
            any
        }
        _ => false,
    }
}

/// Whether field path `k` touches sensitive data: it is a sensitive path, inside one, holds
/// one (`profile` holds `profile.phone`), or ends in a sensitive field's name (any field of
/// that name counts, wherever it is).
pub fn mongo_related(k: &str, paths: &[String]) -> bool {
    if paths.is_empty() {
        return false;
    }
    let k: String = k
        .split('.')
        .filter(|s| !s.is_empty() && !s.bytes().all(|b| b.is_ascii_digit()))
        .collect::<Vec<_>>()
        .join(".");
    if k.is_empty() {
        return false;
    }
    let lk = k.to_lowercase();
    let leaf = lk.rsplit('.').next().unwrap_or(&lk).to_owned();
    paths.iter().any(|p| {
        let p = value_path(p).unwrap_or(p).to_lowercase();
        lk == p || p.starts_with(&format!("{lk}.")) || lk.starts_with(&format!("{p}."))
    }) || leaf_names(paths).contains(&leaf)
}

/// A pipeline / projection that copies a sensitive field into another field (`"$email"`), or
/// takes the whole document (`$$ROOT`), cannot be masked by path: refused. Returns the
/// offending reference.
pub fn mongo_reference(v: &Json, paths: &[String]) -> Option<String> {
    if paths.is_empty() {
        return None;
    }
    match v {
        Json::String(s) => {
            let r = s.strip_prefix('$')?;
            if r.starts_with("$ROOT") || r.starts_with("$CURRENT") {
                return Some(s.clone());
            }
            let r = r.strip_prefix('$').unwrap_or(r);
            mongo_related(r, paths).then(|| s.clone())
        }
        Json::Object(map) => map.values().find_map(|x| mongo_reference(x, paths)),
        Json::Array(a) => a.iter().find_map(|x| mongo_reference(x, paths)),
        _ => None,
    }
}

/// Only whether the field has a value: `null`, `{$exists: …}`, `{$eq: null}`, `{$ne: null}`.
fn null_check(v: &Json) -> bool {
    match v {
        Json::Null => true,
        Json::Object(m) if m.len() == 1 => match m.iter().next() {
            Some((k, x)) if k == "$exists" => x.is_boolean() || x.is_number(),
            Some((k, x)) if k == "$eq" || k == "$ne" => x.is_null(),
            _ => false,
        },
        _ => false,
    }
}

/// Filters (`find`, `$match`, `count`, `distinct`): a sensitive field may only be tested for
/// having a value; `$text` and `$jsonSchema` (which can test any field) are refused too.
/// Returns what is refused.
pub fn mongo_filter_refs(v: &Json, paths: &[String]) -> Option<String> {
    if paths.is_empty() {
        return None;
    }
    match v {
        Json::Object(m) => {
            for (k, x) in m {
                if let Some(op) = k.strip_prefix('$') {
                    if matches!(op, "text" | "jsonSchema" | "where" | "function") {
                        return Some(k.clone());
                    }
                    if let Some(r) = mongo_filter_refs(x, paths) {
                        return Some(r);
                    }
                } else if mongo_related(k, paths) {
                    if !null_check(x) {
                        return Some(k.clone());
                    }
                } else if let Some(r) = mongo_filter_refs(x, paths) {
                    return Some(r);
                }
            }
            None
        }
        Json::Array(a) => a.iter().find_map(|x| mongo_filter_refs(x, paths)),
        _ => None,
    }
}

/// Sort keys: a sensitive field cannot be sorted on.
pub fn mongo_sort_refs(v: &Json, paths: &[String]) -> Option<String> {
    match v {
        Json::Object(m) => m.keys().find(|k| mongo_related(k, paths)).cloned(),
        _ => None,
    }
}

/// Projections (`find`'s): a sensitive field may be included or left out (`1` / `0`), not
/// sliced or matched.
pub fn mongo_projection_refs(v: &Json, paths: &[String]) -> Option<String> {
    let Json::Object(m) = v else { return None };
    for (k, x) in m {
        if k.starts_with('$') || !mongo_related(k, paths) {
            continue;
        }
        match x {
            Json::Number(_) | Json::Bool(_) => {}
            Json::Object(o) if o.keys().all(|s| !s.starts_with('$')) => {
                if let Some(r) = mongo_projection_refs(x, paths) {
                    return Some(r);
                }
            }
            _ => return Some(k.clone()),
        }
    }
    None
}

/// Pipelines: `$match` / `$sort` as above; `$facet` refused (it nests whole documents); join
/// fields (`localField`…) and any other stage's field names may not be sensitive. Copying a
/// value elsewhere (`"$email"`) is caught by [`mongo_reference`].
pub fn mongo_pipeline_refs(v: &Json, paths: &[String]) -> Option<String> {
    if paths.is_empty() {
        return None;
    }
    let Json::Array(stages) = v else { return None };
    for st in stages {
        let Json::Object(m) = st else { continue };
        for (op, body) in m {
            let r = match op.as_str() {
                "$match" => mongo_filter_refs(body, paths),
                "$sort" => mongo_sort_refs(body, paths),
                "$facet" => Some("$facet".to_owned()),
                // Setting or keeping fields; reading one needs `"$field"`, caught elsewhere.
                "$project" | "$addFields" | "$set" | "$unset" | "$limit" | "$skip" | "$count"
                | "$sample" | "$unwind" | "$replaceRoot" | "$replaceWith" | "$group"
                | "$bucket" | "$bucketAuto" | "$sortByCount" | "$documents" => None,
                "$lookup" | "$graphLookup" | "$unionWith" => match body {
                    Json::Object(o) => o.iter().find_map(|(k, x)| match (k.as_str(), x) {
                        ("pipeline", p) => mongo_pipeline_refs(p, paths),
                        ("restrictSearchWithMatch", f) => mongo_filter_refs(f, paths),
                        (_, Json::String(s)) if k.ends_with("Field") && mongo_related(s, paths) => {
                            Some(s.clone())
                        }
                        _ => None,
                    }),
                    _ => None,
                },
                "$setWindowFields" => match body {
                    Json::Object(o) => o.get("sortBy").and_then(|s| mongo_sort_refs(s, paths)),
                    _ => None,
                },
                _ => field_names(body, paths),
            };
            if r.is_some() {
                return r;
            }
        }
    }
    None
}

/// Any field name (object key or plain string) in `v` that touches sensitive data.
fn field_names(v: &Json, paths: &[String]) -> Option<String> {
    match v {
        Json::Object(m) => m.iter().find_map(|(k, x)| {
            if !k.starts_with('$') && mongo_related(k, paths) {
                Some(k.clone())
            } else {
                field_names(x, paths)
            }
        }),
        Json::Array(a) => a.iter().find_map(|x| field_names(x, paths)),
        Json::String(s) if !s.starts_with('$') && mongo_related(s, paths) => Some(s.clone()),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::guard::sql::{lex, Backslash, Dialect};

    fn toks(sql: &str) -> Vec<Token> {
        lex(sql, Dialect::Postgres, Backslash::Literal).unwrap()
    }

    fn rules() -> TextRules {
        TextRules {
            names: ["email".to_string(), "phone".to_string()]
                .into_iter()
                .collect(),
            tables: ["users".to_string()].into_iter().collect(),
            ..Default::default()
        }
    }

    fn hide(sql: &str, sources: &[Source]) -> Vec<bool> {
        hidden_columns(sources, &toks(sql), &rules())
    }

    /// `DESCRIBE users` (MySQL; also `DESC`, `EXPLAIN users`) gives the table's columns, like
    /// `SHOW COLUMNS FROM users`: not a whole row. Followed by a statement it is EXPLAIN, and
    /// the statement's rules hold.
    #[test]
    fn describe_a_table_is_its_columns() {
        let my = |sql: &str| lex(sql, Dialect::Mysql, Backslash::Escapes).unwrap();
        for sql in ["DESCRIBE users", "DESC users", "describe `users`", "DESCRIBE shop.users", "DESC `shop`.`users`", "EXPLAIN users", "SHOW COLUMNS FROM users"] {
            assert!(check_positions(&my(sql), &rules()).is_ok(), "{sql}");
        }
        for q in [
            "SELECT email FROM users WHERE email = 'x'",
            "SELECT CONCAT(email) FROM users",
            "SELECT id FROM users ORDER BY email",
            "SELECT * FROM users",
            "SELECT email FROM users",
            "SELECT id FROM (SELECT * FROM users) u",
        ] {
            let explain = check_positions(&my(&format!("EXPLAIN {q}")), &rules()).is_ok();
            for w in ["DESCRIBE", "DESC", "EXPLAIN FORMAT=JSON", "DESCRIBE FORMAT=TREE"] {
                assert_eq!(check_positions(&my(&format!("{w} {q}")), &rules()).is_ok(), explain, "{w} {q}");
            }
        }
        // The row itself, not the table: still refused.
        assert!(check_positions(&my("SELECT id FROM users u WHERE CONCAT(u) LIKE 'x'"), &rules()).is_err());
    }

    /// MySQL's `SHOW [EXTENDED] [FULL] COLUMNS|FIELDS FROM|IN t` and `DESCRIBE t [col]` list the
    /// table's structure: the names in them are the table, its database and (for DESCRIBE) the
    /// column to describe, never a value. A sensitive column read in their WHERE is refused as
    /// anywhere else, and statements that read data aren't structure.
    #[test]
    fn listing_a_tables_columns_is_its_structure() {
        let my = |sql: &str| lex(sql, Dialect::Mysql, Backslash::Escapes).unwrap();
        let structure = [
            "SHOW COLUMNS FROM users",
            "SHOW COLUMNS IN users",
            "show full fields in users",
            "SHOW EXTENDED FULL COLUMNS FROM users",
            "SHOW FIELDS FROM shop.users",
            "SHOW COLUMNS IN `shop`.`users`",
            "SHOW COLUMNS FROM users FROM shop",
            "SHOW COLUMNS FROM users IN shop LIKE 'e%'",
            "SHOW COLUMNS IN users LIKE 'e%'",
            "SHOW FIELDS IN users LIKE 'e%'",
            "SHOW COLUMNS FROM users WHERE Field = 'email'",
            "DESCRIBE users",
            "DESC shop.users",
            "EXPLAIN users",
            "DESCRIBE users email",
            "DESC `shop`.`users` `email`",
            "EXPLAIN users phone",
            "DESCRIBE users 'e%'",
        ];
        for sql in structure {
            assert!(describes_structure(&my(sql)), "{sql}");
            assert!(check_positions(&my(sql), &rules()).is_ok(), "{sql}");
        }
        for sql in [
            "SELECT * FROM users",
            "SHOW TABLES",
            "SHOW INDEX FROM users",
            "SHOW CREATE TABLE users",
            "SHOW COLUMNS",
            "DESCRIBE SELECT email FROM users",
            "EXPLAIN FORMAT=JSON SELECT * FROM users",
            "EXPLAIN (SELECT email FROM users)",
            "SELECT 1 FROM users ORDER BY id DESC",
        ] {
            assert!(!describes_structure(&my(sql)), "{sql}");
        }
        for sql in [
            "SHOW COLUMNS FROM users WHERE Field IN (SELECT email FROM users)",
            "SHOW COLUMNS FROM users WHERE (SELECT email FROM users LIMIT 1) LIKE 'a%'",
            "DESCRIBE SELECT id FROM users WHERE email = 'x'",
            "SELECT id FROM users WHERE email IN (SELECT email FROM users)",
        ] {
            assert!(check_positions(&my(sql), &rules()).is_err(), "{sql}");
        }
    }

    const C: Source = Source::Column { hidden: false };
    const S: Source = Source::Column { hidden: true };
    const U: Source = Source::Unknown;

    #[test]
    fn traced_columns_follow_their_source() {
        assert_eq!(
            hide("SELECT id, email FROM users", &[C, S]),
            vec![false, true]
        );
        assert_eq!(
            hide("SELECT * FROM users", &[C, S, C]),
            vec![false, true, false]
        );
    }

    #[test]
    fn expressions_naming_sensitive_columns_are_hidden() {
        assert_eq!(
            hide("SELECT id, upper(email) FROM users", &[C, U]),
            vec![false, true]
        );
        // An expression that names no sensitive column is shown, even on that table.
        assert_eq!(
            hide("SELECT id, count(*) FROM users GROUP BY id", &[C, U]),
            vec![false, false]
        );
        assert_eq!(
            hide(
                "SELECT id, row_number() OVER (ORDER BY id) FROM users",
                &[C, U]
            ),
            vec![false, false]
        );
        assert_eq!(
            hide("SELECT id + 1, upper(name) FROM users", &[U, U]),
            vec![false, false]
        );
        // UNION: by position, any branch.
        assert_eq!(
            hide(
                "SELECT id, name FROM users UNION ALL SELECT id, note FROM orders",
                &[U, U]
            ),
            vec![false, false]
        );
        assert_eq!(
            hide(
                "SELECT id, note FROM orders UNION ALL SELECT id, email FROM users",
                &[U, U]
            ),
            vec![false, true]
        );
        // A traced column of a UNION that another branch fills with a sensitive one.
        assert_eq!(
            hide(
                "SELECT id, note FROM orders UNION ALL SELECT id, email FROM users",
                &[C, C]
            ),
            vec![false, true]
        );
        assert_eq!(
            hide("EXPLAIN SELECT id FROM users WHERE id = 1", &[U]),
            vec![false]
        );
        assert_eq!(
            hide("SELECT u.id, row_to_json(u) FROM users u", &[C, U]),
            vec![false, true]
        );
        assert_eq!(
            hide("SELECT to_jsonb(u.*) FROM users AS u", &[U]),
            vec![true]
        );
        assert_eq!(hide("SELECT users::text FROM users", &[U]), vec![true]);
        assert_eq!(hide("SELECT \"Email\" || 'x' FROM users", &[U]), vec![true]);
        assert_eq!(
            hide(
                "SELECT (SELECT string_agg(e, ',') FROM (SELECT email AS e FROM users) s)",
                &[U]
            ),
            vec![true]
        );
        // A CTE renames the column: still hidden, the query names email.
        assert_eq!(
            hide(
                "WITH c AS (SELECT email AS x FROM users) SELECT x FROM c",
                &[U]
            ),
            vec![true]
        );
        assert_eq!(
            hide("SELECT 1 UNION SELECT length(phone) FROM users", &[U]),
            vec![true]
        );
        assert_eq!(hide("SELECT count(*) FROM users", &[U]), vec![false]);
        assert_eq!(hide("SELECT count(*) FROM orders", &[U]), vec![false]);
        // UNION / subquery / CTE lose the origin (the review's leaks).
        assert_eq!(
            hide(
                "SELECT * FROM users UNION ALL SELECT * FROM users",
                &[U, U, U]
            ),
            vec![true, true, true]
        );
        assert_eq!(
            hide("SELECT 1, 2, 3 UNION ALL SELECT * FROM users", &[U, U, U]),
            vec![true, true, true]
        );
        assert_eq!(
            hide("SELECT x FROM (SELECT * FROM users) x", &[U]),
            vec![true]
        );
        // A traced column stays visible next to a hidden expression.
        assert_eq!(
            hide("SELECT id, md5(email) FROM users", &[C, U]),
            vec![false, true]
        );
    }

    #[test]
    fn views() {
        let names: Vec<String> = ["id", "contact", "p"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let def = toks("SELECT u.id, u.email AS contact, upper(u.name) AS p FROM users u");
        assert_eq!(
            view_hidden(&def, &names, &rules()),
            vec![false, true, false]
        );
        let def = toks("SELECT s.id, s.x AS contact, s.y AS p FROM (SELECT id, email AS x, name AS y FROM users) s");
        assert_eq!(view_hidden(&def, &names, &rules()), vec![true, true, true]);
        let def = toks("SELECT o.id, o.total AS contact, o.note AS p FROM orders o");
        assert_eq!(
            view_hidden(&def, &names, &rules()),
            vec![false, false, false]
        );
    }

    #[test]
    fn aliases() {
        let a = table_aliases(
            &toks("SELECT 1 FROM public.users u JOIN orders o ON o.uid = u.id"),
            &rules(),
        );
        assert!(a.contains("u") && a.contains("users") && !a.contains("o"));
    }

    #[test]
    fn scrubbing_errors() {
        assert_eq!(
            scrub_quoted("invalid input syntax for type integer: \"bob@example.com\""),
            "invalid input syntax for type integer: \"[已隐藏]\""
        );
        assert_eq!(
            scrub_quoted("Key (email)=(bob@example.com) already exists."),
            "Key (email)=([已隐藏]) already exists."
        );
        // MySQL and MariaDB write the value as it is: quotes, backslashes and all.
        assert_eq!(scrub_quoted("Duplicate entry 'dup'q-x' for key 'q.d'"), "Duplicate entry '[已隐藏]'");
        assert_eq!(scrub_quoted("Incorrect integer value: 'O'Brien-x' for column 'e' at row 1"), "Incorrect integer value: '[已隐藏]' at row 1");
        assert_eq!(
            scrub_quoted("Incorrect integer value: 'O'Brien-x' for column `d`.`q`.`g` at row 1"),
            "Incorrect integer value: '[已隐藏]' for column `d`.`q`.`g` at row 1"
        );
        assert_eq!(scrub_quoted(r"Truncated incorrect DOUBLE value: 'back\'slash'"), "Truncated incorrect DOUBLE value: '[已隐藏]'");
        // Cut at a line break (only the first line is kept): never closed, the rest goes.
        assert_eq!(scrub_quoted("Incorrect integer value: 'line one"), "Incorrect integer value: '[已隐藏]");
        assert_eq!(scrub_quoted("Data too long for column 'e' at row 1"), "Data too long for column '[已隐藏]' at row 1");
        assert_eq!(scrub_quoted("no quotes here"), "no quotes here");
        assert_eq!(scrub_quoted("empty '' stays"), "empty '' stays");
    }

    #[test]
    fn globs() {
        assert!(glob(b"session:*", b"session:abc"));
        assert!(!glob(b"session:*", b"user:1"));
        assert!(glob(b"u?er:[0-9]*", b"user:12"));
        assert!(glob(b"a[^b]c", b"axc") && !glob(b"a[^b]c", b"abc"));
        let set = SensitiveSet::new(&[Sensitive {
            database: Some("0".into()),
            name: "token:*".into(),
            ..Default::default()
        }]);
        assert!(set.key(0, b"token:1"));
        assert!(!set.key(1, b"token:1"));
    }

    #[test]
    fn mongo_paths() {
        let mut d =
            serde_json::json!({"a": 1, "profile": {"phone": "1"}, "tags": [{"x": 1}, {"x": 2}]});
        assert!(mask_doc(&mut d, &["profile.phone".into(), "tags.x".into()]));
        assert_eq!(d["profile"]["phone"], HIDDEN);
        assert_eq!(d["tags"][1]["x"], HIDDEN);
        assert_eq!(d["a"], 1);
        let paths = vec!["email".to_string()];
        assert!(
            mongo_reference(&serde_json::json!([{"$project": {"e": "$email"}}]), &paths).is_some()
        );
        assert!(mongo_reference(
            &serde_json::json!([{"$replaceRoot": {"newRoot": "$$ROOT"}}]),
            &paths
        )
        .is_some());
        assert!(
            mongo_reference(&serde_json::json!([{"$group": {"_id": "$city"}}]), &paths).is_none()
        );
    }

    /// MongoDB's error messages give documents, arrays and numbers without quote marks.
    #[test]
    fn mongo_errors_lose_unquoted_values() {
        let known = |w: &str| crate::agent::mongoexpr::known_word(w);
        let e = |m: &str| scrub_mongo_error(crate::error::DbError::query(m.to_owned()).with_code("40228 Location40228"), &known).message;
        let m = e("'newRoot' expression must evaluate to an object, but resulting value was: [{salary: 876543, year: 2020}]. Type of resulting value: 'array'. Input document: {history: [{salary: 876543, year: 2020}]}");
        assert_eq!(m, "'newRoot' expression must evaluate to an object, but resulting value was: [已隐藏]（错误码 40228 Location40228）");
        let m = e("$log's argument must be a positive number, but is -43217");
        assert_eq!(m, "$log's argument must be a positive number, but is [已隐藏]（错误码 40228 Location40228）");
        let m = e("$range requires a starting value that can be represented as a 32-bit integer, found value: -4.3217e+10.");
        assert!(!m.contains("4.3217") && !m.contains("43217") && m.contains("[已隐藏]-bit") && m.ends_with("（错误码 40228 Location40228）"), "{m}");
        let m = e("Unsupported conversion from object to string in $convert with no onError value");
        assert_eq!(m, "Unsupported conversion from object to string in $convert with no onError value（错误码 40228 Location40228）");
        let m = e("$toInt32 and int64 stay, as do E11000 and $arrayElemAt");
        assert!(m.starts_with("$toInt32 and int64 stay, as do E11000 and $arrayElemAt"), "{m}");
        let m = e("Executor error :: caused by :: can't parse {phone: \"555-9901\"} at ObjectId('6500a0a0a0a0a0a0a0a0a0a0') or Timestamp(1700000000, 1)");
        assert_eq!(m, "Executor error :: caused by :: can't parse [已隐藏]（错误码 40228 Location40228）");
    }

    /// The server prints strings inside documents and field names as they are, without escapes:
    /// a `]`, `}` or quote in a value can't be told from the end of it. Everything from the first
    /// document, array or double quote to the end of the line goes, and lines after the first.
    #[test]
    fn mongo_errors_with_brackets_in_strings() {
        let known = |w: &str| crate::agent::mongoexpr::known_word(w);
        let e = |m: &str| scrub_mongo_error(crate::error::DbError::query(m.to_owned()), &known).message;
        let secret = ["s3", "cr", "et"].concat();
        let values = [
            format!("x]}} , pin: 1}}{secret}"),
            format!("{{[ {secret}"),
            format!("\" {secret} \""),
            format!("' {secret} '"),
            format!("\\\" ]}} {secret}"),
            format!("a\n{secret}: \"b\"}}"),
            format!("\u{201d}{secret}"),
        ];
        for v in &values {
            for line in [
                format!("PlanExecutor error during aggregation :: caused by :: $add only supports numeric or date types, not string. Input document: {{_id: 1, note: \"{v}\", email: \"{secret}\"}}"),
                format!("Invalid $project :: caused by :: Unrecognized expression '$nope' at {{a: \"{v}\", email: \"{secret}\"}}"),
                format!("can't convert from BSON type string to Date in {{note: '{v}', email: '{secret}'}}"),
                format!("Failed to parse number '{v}' in $convert with no onError value: Did not consume whole string. email '{secret}'"),
                format!("Field names may not start with '$' {{{v}: 1, email: {secret}}}"),
            ] {
                let m = e(&line);
                assert!(!m.contains(&secret) && !m.contains("pin") && !m.contains("email"), "{line}\n=> {m}");
                assert!(m.contains(HIDDEN) || m.ends_with("Did not consume whole string."), "{line}\n=> {m}");
            }
        }
        // A string with a line break: only the first line stays, scrubbed.
        let m = e(&format!("bad value at {{note: \"a\nb\"}}\nemail: \"{secret}\""));
        assert_eq!(m, "bad value at [已隐藏]");
    }

    /// What stays: words MongoDB itself uses, the names of the call, the numbers of a few
    /// sentences about the query. Field names and values written in the query don't stay just
    /// because the query had them.
    #[test]
    fn mongo_errors_keep_the_servers_words() {
        let names = |w: &str| crate::agent::mongoexpr::known_word(w) || w == "people" || w == "shop.people";
        let e = |m: &str| scrub_mongo_error(crate::error::DbError::query(m.to_owned()), &names).message;
        assert_eq!(e("Unrecognized expression '$nope'"), "Unrecognized expression '[已隐藏]");
        assert_eq!(e("Unrecognized expression '$toUpper'"), "Unrecognized expression '$toUpper'");
        assert_eq!(e("Unrecognized pipeline stage name: '$lookup'"), "Unrecognized pipeline stage name: '$lookup'");
        assert_eq!(e("'newRoot' expression must evaluate to an object"), "'newRoot' expression must evaluate to an object");
        assert_eq!(e("Namespace 'shop.people' is a view, not a collection"), "Namespace 'shop.people' is a view, not a collection");
        assert_eq!(e("unknown field 'email' in 'people'"), "unknown field '[已隐藏]");
        assert_eq!(e("can't use '$' here, doesn't matter"), "can't use '$' here, doesn't matter");
        assert_eq!(
            e("Invalid $project :: caused by :: Expression $type takes exactly 1 arguments. 2 were passed in."),
            "Invalid $project :: caused by :: Expression $type takes exactly 1 arguments. 2 were passed in."
        );
        assert_eq!(
            e("View depth too deep or view cycle detected; maximum depth is 20"),
            "View depth too deep or view cycle detected; maximum depth is 20"
        );
        assert_eq!(
            e("invalid argument to $limit stage: Expected a non-negative number in: $limit: -1"),
            "invalid argument to $limit stage: Expected a non-negative number in: $limit: -1"
        );
        assert_eq!(e("invalid argument to $skip stage: Expected a non-negative number in: $skip: -7"), "invalid argument to $skip stage: Expected a non-negative number in: $skip: -7");
        // The same numbers anywhere else go.
        assert_eq!(e("value 1 exceeds 2 were passed in."), "value [已隐藏] exceeds [已隐藏] were passed in.");
        assert_eq!(e("maximum depth is 20 for 4417"), "maximum depth is [已隐藏] for [已隐藏]");
        assert_eq!(
            e("Expression $type takes exactly 1 arguments. 2 were passed in. salary 98765"),
            "Expression $type takes exactly [已隐藏] arguments. [已隐藏] were passed in. salary [已隐藏]"
        );
        assert_eq!(e("$limit: 5 and $limit: 6"), "$limit: [已隐藏] and $limit: [已隐藏]");
        // What to write instead, in the server's own words.
        assert_eq!(
            e("$sort key ordering must be 1 (for ascending) or -1 (for descending)"),
            "$sort key ordering must be 1 (for ascending) or -1 (for descending)"
        );
        assert_eq!(
            e("$sort key ordering must be 1 (for ascending) or -1 (for descending) 4417"),
            "$sort key ordering must be [已隐藏] (for ascending) or [已隐藏] (for descending) [已隐藏]"
        );
        // A stage's own parameter (MongoDB 8); a field path in the same place goes.
        assert_eq!(e("BSON field '$lookup.as' is missing but a required field"), "BSON field '$lookup.as' is missing but a required field");
        assert_eq!(e("BSON field '$lookup.email' is missing but a required field"), "BSON field '[已隐藏]");
        assert_eq!(e("BSON field 'lookup.as' is missing but a required field"), "BSON field '[已隐藏]");
        assert_eq!(e("BSON field '$nope.as' is missing but a required field"), "BSON field '[已隐藏]");
        assert_eq!(e("BSON field '$lookup.as.x' is missing but a required field"), "BSON field '[已隐藏]");
        // An apostrophe between letters isn't a quote; one that is goes on to the end.
        assert_eq!(e("can't parse the value, it isn't valid"), "can't parse the value, it isn't valid");
        assert_eq!(e("bad value 'x' then 'y"), "bad value '[已隐藏]");
    }

    /// A field whose name has a dot in it (MongoDB 5.0+): the mark's path reads it too.
    #[test]
    fn mongo_fields_named_with_dots() {
        let mut d = serde_json::json!({"dot.ted": "x", "a": {"b.c": "y", "b": {"c": "z"}}, "keep": 1, "o": {"dot.ted": "w"}});
        assert!(mask_doc(&mut d, &["dot.ted".into(), "a.b.c".into()]));
        assert_eq!(d["dot.ted"], HIDDEN);
        assert_eq!(d["a"]["b.c"], HIDDEN);
        assert_eq!(d["a"]["b"]["c"], HIDDEN);
        // By name, elsewhere too.
        assert_eq!(d["o"]["dot.ted"], HIDDEN);
        assert_eq!(d["keep"], 1);
        assert!(mongo_related("dot.ted", &["dot.ted".into()]));
    }

    /// A name alone ([`by_name`]): hidden wherever a field of that name is, never as a path.
    #[test]
    fn mongo_names_alone() {
        let paths = vec![by_name("email"), by_name("profile.phone")];
        let mut d = serde_json::json!({"Email": "a", "alt": {"email": "b"}, "contacts": [{"email": "c"}], "phone": "d", "profile": {"city": "Oslo"}, "x": {"profile.phone": "e"}});
        assert!(mask_doc(&mut d, &paths));
        assert_eq!(d["Email"], HIDDEN);
        assert_eq!(d["alt"]["email"], HIDDEN);
        assert_eq!(d["contacts"][0]["email"], HIDDEN);
        assert_eq!(d["phone"], HIDDEN);
        assert_eq!(d["x"]["profile.phone"], HIDDEN);
        assert_eq!(d["profile"]["city"], "Oslo");
        // Fields of those names aren't used; what holds them may be (nothing marked there).
        assert!(mongo_related("alt.email", &paths));
        assert!(mongo_related("Email", &paths));
        assert!(!mongo_related("profile", &paths));
        assert!(!mongo_related("alt", &paths));
        assert!(mongo_reference(&serde_json::json!({"x": "$$ROOT"}), &paths).is_some());
        assert_eq!(shown(&paths[0]), "email");
        assert_eq!(shown("profile.phone"), "profile.phone");
    }

    fn pos(sql: &str) -> Result<(), String> {
        check_positions(&toks(sql), &rules()).map_err(|r| r.message)
    }

    /// SQLite reads sensitive columns as NULL: `IS [NOT] NULL` would answer wrongly, so it is
    /// refused there, and the hint does not suggest it.
    #[test]
    fn null_tests_refused_where_they_cannot_answer() {
        for sql in [
            "SELECT id FROM users WHERE email IS NULL",
            "SELECT count(*) FROM users WHERE users.email IS NOT NULL",
        ] {
            assert!(check_positions(&toks(sql), &rules()).is_ok(), "{sql}");
            let r = check_positions_for(&toks(sql), &rules(), false).unwrap_err();
            assert!(
                r.message.contains("SQLite") && r.message.contains("IS NULL"),
                "{sql}: {}",
                r.message
            );
        }
        let r = check_positions_for(
            &toks("SELECT id FROM users WHERE email LIKE 'a%'"),
            &rules(),
            false,
        )
        .unwrap_err();
        assert!(
            !r.hint.as_deref().unwrap_or_default().contains("IS NULL"),
            "{:?}",
            r.hint
        );
        assert!(check_positions_for(&toks("SELECT id, email FROM users"), &rules(), false).is_ok());
    }

    /// The position checks rescan every nested SELECT, so subqueries nested thousands of levels
    /// deep took minutes. Past 32 levels of subqueries a query is refused when it touches a
    /// table or column with sensitive data; ordinary nesting, other parentheses however deep
    /// (`REPLACE(REPLACE(…` to clean a value), and deep queries on other tables, read as before.
    #[test]
    fn deeply_nested_queries_on_sensitive_tables_are_refused() {
        let nest = |n: usize, core: &str| format!("{}{core}{}", "SELECT (".repeat(n), ")".repeat(n));
        let quick = |f: &dyn Fn()| {
            let t = std::time::Instant::now();
            f();
            assert!(t.elapsed() < std::time::Duration::from_secs(10), "{:?}", t.elapsed());
        };
        // Ordinary nesting answers as before.
        assert!(pos(&nest(3, "SELECT id FROM users")).is_ok());
        assert!(pos(&nest(32, "SELECT id FROM users")).is_ok());
        assert!(pos(&nest(3, "SELECT 1 FROM users WHERE email = 'x'")).is_err());
        assert!(pos("SELECT id FROM users WHERE id IN (SELECT id FROM (SELECT ((SELECT 1))) x)").is_ok());
        // Deeper than that is refused with its own reason, even where the shallow form is fine.
        let deep = pos(&nest(33, "SELECT id FROM users")).unwrap_err();
        assert!(deep.contains("32"), "{deep}");
        quick(&|| assert!(pos(&nest(200_000, "SELECT id FROM users")).is_err()));
        // Parentheses that hold no SELECT directly don't count: a plain column of a table with
        // sensitive columns, cleaned in 40 nested REPLACEs, reads as in 1.18.0, and plain
        // parentheses nearly a megabyte deep are quick.
        let replaces = format!("SELECT {}name{} AS n FROM users", "REPLACE(".repeat(40), ", '-', '')".repeat(40));
        assert!(pos(&replaces).is_ok(), "{:?}", pos(&replaces));
        let n = 450_000;
        quick(&|| assert!(pos(&format!("SELECT id FROM users WHERE id = {}1{}", "(".repeat(n), ")".repeat(n))).is_ok()));
        quick(&|| assert!(pos(&format!("SELECT id FROM users WHERE {}email{} = 'x'", "(".repeat(n), ")".repeat(n))).is_err()));
        quick(&|| assert!(pos(&format!("{}SELECT id FROM users{}", "(".repeat(n), ")".repeat(n))).is_ok()));
        // Without a sensitive table or column there is nothing to check.
        assert!(pos(&nest(200, "SELECT id FROM orders")).is_ok());
    }

    #[test]
    fn sensitive_columns_only_as_plain_outer_items() {
        for ok in [
            "SELECT id, email FROM users",
            "SELECT u.id, u.email AS e FROM users u",
            "SELECT * FROM users",
            "SELECT u.* FROM users u",
            "TABLE users",
            "SELECT id FROM users WHERE email IS NULL",
            "SELECT id FROM users u WHERE u.email IS NOT NULL AND id > 3",
            "SELECT id, email FROM users UNION ALL SELECT id, email FROM users",
            "SELECT count(*) FROM orders WHERE total > 3 ORDER BY 1",
            "SELECT id FROM users ORDER BY id DESC",
            "SELECT DISTINCT email FROM users",
            "EXPLAIN SELECT id, email FROM users",
            // not touching the sensitive column (once refused by mistake)
            "SELECT x.note FROM (SELECT * FROM orders) x JOIN users u ON u.id = x.id",
            "SELECT * FROM (SELECT * FROM orders) x",
            "SELECT count(*) AS n FROM users",
            "SELECT name, count(*) c FROM users GROUP BY name ORDER BY c",
            "SELECT id, row_number() OVER (ORDER BY id) AS rn FROM users ORDER BY rn",
            "SELECT id, name FROM users UNION ALL SELECT id, note FROM orders",
            "SELECT CASE WHEN id > 1 THEN 'a' END FROM users",
            "SELECT id, email AS e FROM users",
            "SELECT id, email e FROM users",
            "WITH c AS (SELECT id, name FROM users) SELECT * FROM c",
            "SELECT * FROM generate_series(1, 3) g",
            "SELECT name, email FROM orders JOIN users USING (id)",
            "SELECT id FROM users PARTITION (p0)",
            "SELECT id FROM users u USE INDEX (pk) WHERE id > 1",
        ] {
            assert_eq!(pos(ok), Ok(()), "{ok}");
        }
        for no in [
            // WHERE inference (the review's I1)
            "SELECT id FROM users WHERE id = 7 AND email LIKE 'a%'",
            "SELECT id FROM users WHERE ascii(substr(email, 1, 1)) < 80",
            "SELECT id FROM users WHERE length(email) >= 3",
            "SELECT id FROM users u JOIN guesses g ON g.e = u.email",
            "SELECT id FROM users JOIN x USING (email)",
            "SELECT id FROM users ORDER BY email",
            "SELECT email, count(*) FROM users GROUP BY email",
            "SELECT id FROM users GROUP BY id HAVING max(email) > 'm'",
            "SELECT id, upper(email) FROM users",
            "SELECT id, email::text FROM users",
            "SELECT CASE WHEN email LIKE 'a%' THEN 1 END FROM users",
            "SELECT id FROM users WHERE '{\"a\":1}'::jsonb -> email IS NULL",
            "SELECT id FROM users WHERE email IS NOT DISTINCT FROM 'x'",
            // subquery select lists, stars, whole rows
            "SELECT (SELECT email FROM users LIMIT 1)",
            "SELECT * FROM (SELECT * FROM users) x",
            "WITH c AS (SELECT * FROM users) SELECT row_to_json(c) FROM c",
            "SELECT ARRAY(SELECT x::text FROM (TABLE users) x)",
            "SELECT to_jsonb(u) FROM users u",
            "SELECT id FROM users u WHERE u::text LIKE '%a%'",
            "SELECT id, email FROM users ORDER BY 2",
            "SELECT id FROM users NATURAL JOIN orders",
            // same name, other table: sensitive too
            "SELECT id FROM orders WHERE email = 'x'",
            "SELECT id FROM users WHERE row_number() OVER (ORDER BY email) = 1",
            // output aliases of sensitive columns
            "SELECT id, email AS e FROM users ORDER BY e",
            "SELECT id, email e FROM users ORDER BY e LIMIT 5",
            "SELECT DISTINCT ON (e) id, email AS e FROM users ORDER BY e",
            "SELECT count(*), email AS e FROM users GROUP BY e",
            "SELECT id, email AS e FROM users HAVING e LIKE 'ann%'",
            "SELECT id, email AS e FROM users WHERE e LIKE 'ann%'",
            "SELECT id, email AS e FROM users GROUP BY id HAVING e LIKE 'ann%'",
            "SELECT id, u.email AS \"E\" FROM users u ORDER BY \"E\"",
            "SELECT id, u AS r FROM users u ORDER BY r",
            // column alias lists
            "SELECT a FROM users AS u(a, b, z) WHERE z LIKE 'a%'",
            "SELECT a FROM users u(a, b, z)",
            "SELECT a, z FROM users AS u(a, b, z)",
            "SELECT a FROM (SELECT id, email FROM users) AS x(a, z) WHERE z LIKE 'a%'",
            "WITH c(a, b) AS (SELECT id, name FROM users) SELECT a FROM c",
            "SELECT * FROM (TABLE users) x",
        ] {
            assert!(pos(no).is_err(), "should refuse {no}");
        }
        assert!(pos("SELECT id FROM users WHERE email LIKE 'a%'")
            .unwrap_err()
            .contains("email"));
    }

    #[test]
    fn mongo_rules() {
        let p = vec!["email".to_string(), "profile.phone".to_string()];
        let j = |s: &str| serde_json::from_str::<Json>(s).unwrap();
        assert!(
            mongo_related("email", &p)
                && mongo_related("profile", &p)
                && mongo_related("profile.phone", &p)
        );
        assert!(
            mongo_related("other.phone", &p)
                && mongo_related("items.0.email", &p)
                && !mongo_related("name", &p)
        );
        assert_eq!(
            mongo_filter_refs(
                &j(r#"{"email": null, "profile": {"$exists": true}, "name": "x"}"#),
                &p
            ),
            None
        );
        assert!(mongo_filter_refs(&j(r#"{"email": {"$regex": "^a"}}"#), &p).is_some());
        assert!(mongo_filter_refs(
            &j(r#"{"$or": [{"name": "a"}, {"profile.phone": "1"}]}"#),
            &p
        )
        .is_some());
        assert!(
            mongo_filter_refs(&j(r#"{"items": {"$elemMatch": {"email": "x"}}}"#), &p).is_some()
        );
        assert!(mongo_filter_refs(&j(r#"{"$text": {"$search": "a"}}"#), &p).is_some());
        assert!(mongo_filter_refs(&j(r#"{"$jsonSchema": {"properties": {}}}"#), &p).is_some());
        assert!(mongo_sort_refs(&j(r#"{"email": 1}"#), &p).is_some());
        assert_eq!(
            mongo_projection_refs(&j(r#"{"email": 1, "profile": {"phone": 0}}"#), &p),
            None
        );
        assert!(mongo_projection_refs(&j(r#"{"email": {"$slice": 1}}"#), &p).is_some());
        assert!(mongo_pipeline_refs(&j(r#"[{"$facet": {"a": [{"$match": {}}]}}]"#), &p).is_some());
        assert!(mongo_pipeline_refs(&j(r#"[{"$match": {"email": "x"}}]"#), &p).is_some());
        assert!(mongo_pipeline_refs(&j(r#"[{"$lookup": {"from": "o", "localField": "email", "foreignField": "e", "as": "x"}}]"#), &p).is_some());
        assert_eq!(
            mongo_pipeline_refs(
                &j(r#"[{"$match": {"name": "a"}}, {"$project": {"email": 1}}]"#),
                &p
            ),
            None
        );
        // Masking reaches every depth (a $facet / $group moves documents under other fields).
        let mut d =
            j(r#"{"a": [{"x": {"email": "e@x", "profile": {"phone": "1"}}}], "phone": "2"}"#);
        assert!(mask_doc(&mut d, &p));
        assert_eq!(d["a"][0]["x"]["email"], HIDDEN);
        assert_eq!(d["a"][0]["x"]["profile"]["phone"], HIDDEN);
        assert_eq!(d["phone"], HIDDEN);
    }

    #[test]
    fn messages_the_database_code_wrote_are_replaced() {
        let raised = |e: crate::error::DbError| scrub_error(e).message;
        let pg = crate::error::DbError::query("refused next to bob-secret").with_code("P0001");
        assert!(!raised(pg).contains("bob-secret"));
        let mut custom = crate::error::DbError::query("duplicate bob-secret").with_code("23505");
        custom.data = Some(Box::new(serde_json::json!({"context": "PL/pgSQL function t() line 3 at RAISE"})));
        assert!(!raised(custom).contains("bob-secret"));
        let my = crate::error::DbError::query("bob-secret").with_code("1644 (45000)");
        assert!(!raised(my).contains("bob-secret"));
        let my = crate::error::DbError::query("bob-secret").with_code("1001 (45001)");
        assert!(!raised(my).contains("bob-secret"));
        // The server's own errors: quoted parts hidden, the rest kept.
        let e = crate::error::DbError::query("Duplicate entry 'bob-secret' for key 'u.e'").with_code("1062 (23000)");
        assert!(raised(e).starts_with("Duplicate entry '[已隐藏]'"));
        let mut e = crate::error::DbError::query("division by zero").with_code("22012");
        e.data = Some(Box::new(serde_json::json!({"context": "SQL statement \"SELECT 1/0\"\nPL/pgSQL function t() line 3 at PERFORM"})));
        assert!(raised(e).starts_with("division by zero"));
    }

    #[test]
    fn errors_keep_the_first_line_only() {
        let e = crate::error::DbError::query(
            "invalid XML document\nDETAIL: line 1: user1@secret.example",
        )
        .with_detail("user1@secret.example")
        .with_hint("x")
        .with_code("2200M");
        let e = scrub_error(e);
        assert_eq!(e.message, "invalid XML document（错误码 2200M）");
        assert!(e.detail.is_none() && e.hint.is_none());
    }

    /// A read's "doesn't exist" keeps the name when the server checked it in the statement
    /// (PostgreSQL: its position points at that name; MySQL: preparing gives the same error)
    /// and each part is a name the statement writes. Values in a name's place stay hidden.
    #[test]
    fn missing_names_stay_when_the_statement_wrote_them() {
        use crate::drivers::DbKind::{Mysql, Postgres};
        let pg = |msg: &str, code: &str, pos: Option<u32>| {
            let mut e = crate::error::DbError::query(msg).with_code(code).with_hint("Perhaps you meant \"name\".");
            e.position = pos;
            e
        };
        let read = |e, sent: &str| scrub_read_error(e, Postgres, sent, false, None).message;
        let shown = [
            ("column \"nmae\" does not exist", "42703", 8, "SELECT nmae FROM t"),
            ("column \"NoSuch\" does not exist", "42703", 8, "SELECT \"NoSuch\" FROM t"),
            ("relation \"s.usres\" does not exist", "42P01", 16, "SELECT id FROM s.usres"),
            ("missing FROM-clause entry for table \"x\"", "42P01", 8, "SELECT x.id FROM t"),
            ("schema \"nosuch\" does not exist", "3F000", 8, "SELECT nosuch.f()"),
            ("column \"nmae\" does not exist", "42703", 23, "EXPLAIN SELECT '甲', \n nmae FROM t"),
        ];
        for (msg, code, pos, sent) in shown {
            let out = read(pg(msg, code, Some(pos)), sent);
            assert!(out.starts_with(msg) && out.contains(code) && !out.contains("Perhaps"), "{sent}: {out}");
        }
        let hidden = [
            // No position: a value cast to a name, has_column_privilege(…).
            ("relation \"ann\" does not exist", "42P01", None, "SELECT name::regclass, 1 AS ann FROM t"),
            ("schema \"ann@mark\" does not exist", "3F000", None, "SELECT v::regnamespace FROM t"),
            // Pointing at a string, or not at the name.
            ("relation \"ann\" does not exist", "42P01", Some(8), "SELECT 'ann'::regclass"),
            ("column \"ann\" does not exist", "42703", Some(8), "SELECT nmae, ann FROM t"),
            ("relation \"s.ann\" does not exist", "42P01", Some(16), "SELECT id FROM s.usres, ann"),
            // Other codes and texts.
            ("column \"ann\" of relation \"t\" does not exist", "42703", Some(8), "SELECT ann FROM t"),
            ("value \"ann\" is out of range", "22003", Some(8), "SELECT ann FROM t"),
        ];
        for (msg, code, pos, sent) in hidden {
            let out = read(pg(msg, code, pos), sent);
            assert!(!out.contains("ann"), "{sent}: {out}");
        }
        // Raised inside a function: its context.
        let mut e = pg("relation \"ann\" does not exist", "42P01", Some(8));
        e.data = Some(Box::new(serde_json::json!({"context": "PL/pgSQL function f() line 1 at EXECUTE"})));
        assert!(!read(e, "SELECT ann FROM t").contains("ann"));

        let my = |msg: &str, code: &str| crate::error::DbError::query(msg).with_code(code);
        let mysql = |e, sent: &str, resolved| scrub_read_error(e, Mysql, sent, resolved, Some("shop")).message;
        let shown = [
            ("Table 'shop.usres' doesn't exist", "1146 (42S02)", "SELECT id FROM usres"),
            ("Table 'other.users' doesn't exist", "1146 (42S02)", "SELECT id FROM other.users"),
            ("Unknown column 'u.nmae' in 'field list'", "1054 (42S22)", "SELECT u.nmae FROM users u"),
            ("Unknown column 'nmae' in 'WHERE'", "1054 (42S22)", "SELECT id FROM users WHERE nmae = 1"),
            ("Unknown column 'nmae' in 'IN/ALL/ANY subquery'", "1054 (42S22)", "SELECT id FROM users WHERE nmae IN (SELECT id FROM users)"),
            ("Unknown column 'idd' in 'IN/ALL/ANY'", "1054 (42S22)", "SELECT id FROM users WHERE idd = ANY (SELECT id FROM users)"),
            ("Unknown database 'nosuch'", "1049 (42000)", "SELECT id FROM nosuch.users"),
        ];
        for (msg, code, sent) in shown {
            assert!(mysql(my(msg, code), sent, true).starts_with(msg), "{sent}");
            // Not given by preparing alone (an owner's SIGNAL … MYSQL_ERRNO = 1146): hidden.
            assert!(!mysql(my(msg, code), sent, false).starts_with(msg), "{sent}");
        }
        let hidden = [
            // Not written as names: a string, a database that isn't the current one.
            ("Table 'shop.ann' doesn't exist", "1146 (42S02)", "SELECT id FROM t WHERE v = 'ann'"),
            ("Table 'ann.t' doesn't exist", "1146 (42S02)", "SELECT id FROM t"),
            ("Unknown column 'ann' in 'field list'", "1054 (42S22)", "SELECT 'ann' FROM t"),
            // A clause the server doesn't write, a quote inside.
            ("Unknown column 'nmae' in 'ann'", "1054 (42S22)", "SELECT nmae, ann FROM t"),
            ("Unknown column 'nmae' in 'field list' 'ann'", "1054 (42S22)", "SELECT nmae, ann FROM t"),
            ("Table 'shop.ann' doesn't exist", "1146 (45000)", "SELECT id FROM ann"),
        ];
        for (msg, code, sent) in hidden {
            assert!(!mysql(my(msg, code), sent, true).contains("ann"), "{msg}");
        }
    }
}
