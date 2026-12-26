//! Just enough SQL reading for index hints: which columns a condition compares with a constant
//! (`(o.total > '100'::numeric)`, `` (`db`.`o`.`status` = 'paid') ``, `status=?`), the WHERE of
//! a statement, and its table aliases. Not a parser: anything unclear is left out, and a hint
//! is only ever "may help".

/// A column a condition narrows: by equality (`=`, `IN`, `IS NULL`) or by range (`<`, `>`,
/// `BETWEEN`, `LIKE 'abc%'`). Equality columns go first in a composite index.
#[derive(Debug, Clone, PartialEq)]
pub struct ColumnUse {
    pub column: String,
    pub equality: bool,
}

#[derive(Debug, Clone, PartialEq)]
enum Tok {
    /// Identifier (unquoted or quoted) with its parts: `db`.`t`.`c` → ["db", "t", "c"].
    Name(Vec<String>),
    /// Keyword-like bare word, upper-cased (AND, OR, IN, LIKE, ANY, NULL, IS, BETWEEN, NOT…).
    Word(String),
    /// A string literal's text (quotes removed, escapes kept).
    Str(String),
    Num,
    /// `$1`, `?`, `:name`.
    Param,
    Op(String),
    Open,
    Close,
    Comma,
    /// `::type` casts, dropped.
    Cast,
    Other,
}

const WORDS: &[&str] = &[
    "AND",
    "OR",
    "NOT",
    "IN",
    "IS",
    "NULL",
    "LIKE",
    "ILIKE",
    "BETWEEN",
    "ANY",
    "ALL",
    "SOME",
    "TRUE",
    "FALSE",
    "ESCAPE",
    "COLLATE",
    "CURRENT_DATE",
    "CURRENT_TIMESTAMP",
    "CURRENT_TIME",
    "LOCALTIMESTAMP",
    "INTERVAL",
    "DATE",
    "TIMESTAMP",
    "ARRAY",
    "SELECT",
    "EXISTS",
    "CASE",
    "WHEN",
    "THEN",
    "ELSE",
    "END",
    "SUBPLAN",
    "INITPLAN",
    "ROWS",
    "FROM",
    "WHERE",
    "GROUP",
    "ORDER",
    "BY",
    "LIMIT",
    "HAVING",
    "UNION",
    "RETURNING",
    "OFFSET",
    "FOR",
    "WINDOW",
    "JOIN",
    "ON",
    "AS",
    "INNER",
    "LEFT",
    "RIGHT",
    "FULL",
    "CROSS",
    "OUTER",
    "NATURAL",
    "USING",
    "SET",
    "UPDATE",
    "DELETE",
    "INSERT",
    "INTO",
    "VALUES",
    "WITH",
    "LATERAL",
    "STRAIGHT_JOIN",
    "FETCH",
    "INTERSECT",
    "EXCEPT",
    "QUALIFY",
    "MATCH",
    "AGAINST",
    "REGEXP",
    "RLIKE",
    "GLOB",
    "DISTINCT",
    "SIMILAR",
    "TO",
];

/// Tokens with their byte offsets. `pg`: PostgreSQL's lexer also ends a `--` comment at a
/// lone `\r`; MySQL and SQLite only at `\n`.
fn tokens(s: &str, pg: bool) -> Vec<(usize, Tok)> {
    let b = s.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        let start = i;
        if c.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if c == b'-' && b.get(i + 1) == Some(&b'-') {
            while i < b.len() && b[i] != b'\n' && !(pg && b[i] == b'\r') {
                i += 1;
            }
            continue;
        }
        if c == b'/' && b.get(i + 1) == Some(&b'*') {
            i += 2;
            while i + 1 < b.len() && !(b[i] == b'*' && b[i + 1] == b'/') {
                i += 1;
            }
            i += 2;
            continue;
        }
        if c == b'\'' {
            i += 1;
            while i < b.len() {
                if b[i] == b'\\' {
                    i += 2;
                    continue;
                }
                if b[i] == b'\'' {
                    if b.get(i + 1) == Some(&b'\'') {
                        i += 2;
                        continue;
                    }
                    break;
                }
                i += 1;
            }
            i += 1;
            let body = s
                .get(start + 1..i.saturating_sub(1).max(start + 1))
                .unwrap_or("")
                .to_owned();
            out.push((start, Tok::Str(body)));
            continue;
        }
        if c == b'"' || c == b'`' || c.is_ascii_alphabetic() || c == b'_' || c >= 0x80 {
            // A name, possibly dotted: a.b, "a"."b", `a`.`b`.
            let mut parts = Vec::new();
            let mut quoted_any = false;
            loop {
                if i < b.len() && (b[i] == b'"' || b[i] == b'`') {
                    let q = b[i];
                    i += 1;
                    let mut name = String::new();
                    while i < b.len() {
                        if b[i] == q {
                            if b.get(i + 1) == Some(&q) {
                                name.push(q as char);
                                i += 2;
                                continue;
                            }
                            break;
                        }
                        let ch = s[i..].chars().next().unwrap();
                        name.push(ch);
                        i += ch.len_utf8();
                    }
                    i += 1;
                    parts.push(name);
                    quoted_any = true;
                } else {
                    let st = i;
                    while i < b.len()
                        && (b[i].is_ascii_alphanumeric()
                            || b[i] == b'_'
                            || b[i] == b'$'
                            || b[i] >= 0x80)
                    {
                        i += 1;
                    }
                    if st == i {
                        break;
                    }
                    parts.push(s[st..i].to_owned());
                }
                if i < b.len()
                    && b[i] == b'.'
                    && b.get(i + 1).is_some_and(|&n| {
                        n == b'"' || n == b'`' || n.is_ascii_alphabetic() || n == b'_'
                    })
                {
                    i += 1;
                    continue;
                }
                break;
            }
            if parts.is_empty() {
                i = start + 1;
                out.push((start, Tok::Other));
                continue;
            }
            let upper = parts[0].to_ascii_uppercase();
            if parts.len() == 1 && !quoted_any && WORDS.contains(&upper.as_str()) {
                out.push((start, Tok::Word(upper)));
            } else {
                out.push((start, Tok::Name(parts)));
            }
            continue;
        }
        if c.is_ascii_digit() || (c == b'.' && b.get(i + 1).is_some_and(u8::is_ascii_digit)) {
            while i < b.len()
                && (b[i].is_ascii_alphanumeric()
                    || b[i] == b'.'
                    || ((b[i] == b'-' || b[i] == b'+') && (b[i - 1] == b'e' || b[i - 1] == b'E')))
            {
                i += 1;
            }
            out.push((start, Tok::Num));
            continue;
        }
        if c == b'$' && b.get(i + 1).is_some_and(u8::is_ascii_digit)
            || c == b'?'
            || (c == b':' && b.get(i + 1).is_some_and(|n| n.is_ascii_alphabetic()))
        {
            i += 1;
            while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_') {
                i += 1;
            }
            out.push((start, Tok::Param));
            continue;
        }
        if c == b':' && b.get(i + 1) == Some(&b':') {
            // ::type, ::character varying, ::text[]
            i += 2;
            while i < b.len()
                && (b[i].is_ascii_alphanumeric()
                    || b[i] == b'_'
                    || b[i] == b'"'
                    || b[i] == b'['
                    || b[i] == b']'
                    || b[i] == b'.')
            {
                i += 1;
            }
            // Two-word types: character varying, double precision, timestamp with(out) time zone.
            for tail in [
                " varying",
                " precision",
                " without time zone",
                " with time zone",
            ] {
                if s[i..].starts_with(tail) {
                    i += tail.len();
                }
            }
            if s[i..].starts_with("[]") {
                i += 2;
            }
            out.push((start, Tok::Cast));
            continue;
        }
        match c {
            b'(' => out.push((start, Tok::Open)),
            b')' => out.push((start, Tok::Close)),
            b',' => out.push((start, Tok::Comma)),
            b'<' | b'>' | b'=' | b'!' | b'~' => {
                let mut j = i + 1;
                while j < b.len() && matches!(b[j], b'<' | b'>' | b'=' | b'!' | b'~' | b'*') {
                    j += 1;
                }
                out.push((start, Tok::Op(s[i..j].to_owned())));
                i = j;
                continue;
            }
            _ => out.push((start, Tok::Other)),
        }
        i += 1;
    }
    out
}

/// Columns `cond` narrows on the table known as one of `names` (table name, alias; empty =
/// any). Equality columns first.
pub fn columns(cond: &str, names: &[&str], pg: bool) -> Vec<ColumnUse> {
    let toks: Vec<Tok> = tokens(cond, pg)
        .into_iter()
        .map(|(_, t)| t)
        .filter(|t| *t != Tok::Cast)
        .collect();
    let mut out: Vec<ColumnUse> = Vec::new();
    conjuncts(&toks, names, &mut out);
    let mut eq: Vec<ColumnUse> = out.iter().filter(|c| c.equality).cloned().collect();
    for c in out {
        if !c.equality && !eq.iter().any(|e| e.column == c.column) {
            eq.push(c);
        }
    }
    eq
}

/// Splits on top-level AND; a top-level OR makes the part useless for an index.
fn conjuncts(toks: &[Tok], names: &[&str], out: &mut Vec<ColumnUse>) {
    let mut t = toks;
    // Strip parentheses around the whole.
    while t.len() >= 2 && t[0] == Tok::Open && matching(t, 0) == Some(t.len() - 1) {
        t = &t[1..t.len() - 1];
    }
    let mut depth = 0i32;
    let mut parts: Vec<&[Tok]> = Vec::new();
    let mut start = 0;
    let mut between = false;
    for (i, tok) in t.iter().enumerate() {
        match tok {
            Tok::Open => depth += 1,
            Tok::Close => depth -= 1,
            Tok::Word(w) if depth == 0 && w == "BETWEEN" => between = true,
            Tok::Word(w) if depth == 0 && w == "AND" => {
                if between {
                    between = false;
                } else {
                    parts.push(&t[start..i]);
                    start = i + 1;
                }
            }
            Tok::Word(w) if depth == 0 && w == "OR" => return,
            _ => {}
        }
    }
    parts.push(&t[start..]);
    if parts.len() > 1 {
        for p in parts {
            conjuncts(p, names, out);
        }
        return;
    }
    if let Some(c) = comparison(t, names) {
        if !out
            .iter()
            .any(|o| o.column == c.column && o.equality == c.equality)
        {
            out.push(c);
        }
    }
}

fn matching(t: &[Tok], open: usize) -> Option<usize> {
    let mut depth = 0;
    for (i, tok) in t.iter().enumerate().skip(open) {
        match tok {
            Tok::Open => depth += 1,
            Tok::Close => {
                depth -= 1;
                if depth == 0 {
                    return Some(i);
                }
            }
            _ => {}
        }
    }
    None
}

/// One side of a comparison: a column, a constant, or something else.
enum Side {
    Column(Vec<String>),
    Constant,
    Other,
}

fn side(t: &[Tok]) -> Side {
    let mut t = t;
    while t.len() >= 2 && t[0] == Tok::Open && matching(t, 0) == Some(t.len() - 1) {
        t = &t[1..t.len() - 1];
    }
    match t {
        [Tok::Name(p)] => Side::Column(p.clone()),
        [Tok::Str(_)] | [Tok::Num] | [Tok::Param] => Side::Constant,
        [Tok::Word(w)]
            if matches!(
                w.as_str(),
                "NULL"
                    | "TRUE"
                    | "FALSE"
                    | "CURRENT_DATE"
                    | "CURRENT_TIMESTAMP"
                    | "CURRENT_TIME"
                    | "LOCALTIMESTAMP"
            ) =>
        {
            Side::Constant
        }
        [Tok::Other, Tok::Num] => Side::Constant, // -1
        [Tok::Word(w), Tok::Str(_)] if matches!(w.as_str(), "DATE" | "TIMESTAMP" | "INTERVAL") => {
            Side::Constant
        }
        // ARRAY[...] / '{a,b}' handled by Str; (InitPlan 1).col1 / (SubPlan 1) / $0 are run-time constants.
        [Tok::Open, Tok::Word(w), ..] if w == "INITPLAN" => Side::Constant,
        // now(), CURRENT_DATE - 7, etc.: a function of no column.
        _ if !t.is_empty()
            && !t
                .iter()
                .any(|x| matches!(x, Tok::Name(_)) && !is_call(t, x)) =>
        {
            Side::Constant
        }
        _ => Side::Other,
    }
}

/// Whether a name token in `t` is a function being called (`now()`), not a column.
fn is_call(t: &[Tok], x: &Tok) -> bool {
    let i = t.iter().position(|y| std::ptr::eq(y, x)).unwrap_or(0);
    matches!(t.get(i + 1), Some(Tok::Open))
}

fn comparison(t: &[Tok], names: &[&str]) -> Option<ColumnUse> {
    // The top-level operator.
    let mut depth = 0;
    let mut at = None;
    for (i, tok) in t.iter().enumerate() {
        match tok {
            Tok::Open => depth += 1,
            Tok::Close => depth -= 1,
            Tok::Op(_) if depth == 0 => {
                at = Some(i);
                break;
            }
            Tok::Word(w)
                if depth == 0
                    && matches!(
                        w.as_str(),
                        "IN" | "IS" | "LIKE" | "ILIKE" | "BETWEEN" | "NOT"
                    ) =>
            {
                at = Some(i);
                break;
            }
            _ => {}
        }
    }
    let at = at?;
    let (left, right) = (&t[..at], &t[at + 1..]);
    let kind: Option<bool> = match &t[at] {
        Tok::Op(o) => match o.as_str() {
            "=" | "==" | "<=>" => Some(true),
            "<" | ">" | "<=" | ">=" => Some(false),
            // PostgreSQL LIKE: usable as a range only with a fixed prefix.
            "~~" if prefix_pattern(right) => Some(false),
            _ => None,
        },
        Tok::Word(w) => match w.as_str() {
            "IN" => Some(true),
            "IS" => match right.first() {
                Some(Tok::Word(n)) if n == "NULL" => Some(true),
                _ => None,
            },
            "BETWEEN" => Some(false),
            "LIKE" if prefix_pattern(right) => Some(false),
            _ => None,
        },
        _ => None,
    };
    let equality = kind?;
    // `= ANY (…)`: an IN list.
    let right: &[Tok] = match right {
        [Tok::Word(w), rest @ ..] if matches!(w.as_str(), "ANY" | "SOME") => rest,
        r => r,
    };
    let (l, r) = (
        side(left),
        if matches!(&t[at], Tok::Word(w) if w == "IN" || w == "BETWEEN" || w == "IS") {
            Side::Constant
        } else {
            side(right)
        },
    );
    let col = match (l, r) {
        (Side::Column(c), Side::Constant) | (Side::Constant, Side::Column(c)) => c,
        // a.x = b.y: a join key; the column of the table asked about narrows it per outer row.
        (Side::Column(a), Side::Column(b)) => {
            let mine = |p: &Vec<String>| {
                p.len() > 1 && names.iter().any(|n| p[p.len() - 2].eq_ignore_ascii_case(n))
            };
            match (mine(&a), mine(&b)) {
                (true, false) => a,
                (false, true) => b,
                _ => return None,
            }
        }
        _ => return None,
    };
    if col.len() > 1
        && !names.is_empty()
        && !names
            .iter()
            .any(|n| col[col.len() - 2].eq_ignore_ascii_case(n))
    {
        return None;
    }
    let column = col.last()?.clone();
    Some(ColumnUse { column, equality })
}

/// `LIKE 'abc%'` can use an index as a range; `LIKE '%abc'` cannot.
fn prefix_pattern(right: &[Tok]) -> bool {
    match right.iter().find(|t| !matches!(t, Tok::Open | Tok::Close)) {
        Some(Tok::Str(s)) => !s.is_empty() && !s.starts_with(['%', '_']),
        _ => false,
    }
}

/// The WHERE condition of a statement's outer query (up to GROUP BY / ORDER BY / LIMIT…).
pub fn where_clause(sql: &str, pg: bool) -> Option<&str> {
    let toks = tokens(sql, pg);
    let mut depth = 0;
    let mut start = None;
    for (pos, tok) in &toks {
        match tok {
            Tok::Open => depth += 1,
            Tok::Close => depth -= 1,
            Tok::Word(w) if depth == 0 => {
                if start.is_none() && w == "WHERE" {
                    start = Some(pos + "WHERE".len());
                } else if start.is_some()
                    && matches!(
                        w.as_str(),
                        "GROUP"
                            | "ORDER"
                            | "LIMIT"
                            | "HAVING"
                            | "WINDOW"
                            | "UNION"
                            | "RETURNING"
                            | "OFFSET"
                            | "FOR"
                            | "INTERSECT"
                            | "EXCEPT"
                            | "FETCH"
                            | "QUALIFY"
                    )
                {
                    return start.map(|s| sql[s..*pos].trim());
                }
            }
            Tok::Other if depth == 0 && start.is_some() && sql[*pos..].starts_with(';') => {
                return start.map(|s| sql[s..*pos].trim());
            }
            _ => {}
        }
    }
    start.map(|s| sql[s..].trim())
}

/// `(table, alias)` for every table named after FROM / JOIN / UPDATE / INTO / USING (alias =
/// table when there is none). Tables are unqualified.
pub fn aliases(sql: &str, pg: bool) -> Vec<(String, String)> {
    let toks: Vec<Tok> = tokens(sql, pg).into_iter().map(|(_, t)| t).collect();
    let mut out: Vec<(String, String)> = Vec::new();
    let mut in_from = false;
    let mut i = 0;
    while i < toks.len() {
        let mut into = false;
        let after_kw = match &toks[i] {
            Tok::Word(w)
                if matches!(
                    w.as_str(),
                    "FROM" | "JOIN" | "UPDATE" | "INTO" | "STRAIGHT_JOIN"
                ) =>
            {
                in_from = w == "FROM" || w == "JOIN" || w == "UPDATE";
                into = w == "INTO";
                true
            }
            Tok::Word(w)
                if matches!(
                    w.as_str(),
                    "WHERE"
                        | "GROUP"
                        | "ORDER"
                        | "LIMIT"
                        | "HAVING"
                        | "SET"
                        | "ON"
                        | "UNION"
                        | "VALUES"
                        | "SELECT"
                ) =>
            {
                in_from = false;
                false
            }
            Tok::Comma if in_from => true,
            _ => false,
        };
        i += 1;
        if !after_kw {
            continue;
        }
        let Some(Tok::Name(parts)) = toks.get(i) else {
            continue;
        };
        if !into && matches!(toks.get(i + 1), Some(Tok::Open)) {
            continue; // a function
        }
        let table = parts.last().cloned().unwrap_or_default();
        i += 1;
        if matches!(toks.get(i), Some(Tok::Word(w)) if w == "AS") {
            i += 1;
        }
        let alias = match toks.get(i) {
            Some(Tok::Name(a)) if a.len() == 1 => {
                i += 1;
                a[0].clone()
            }
            _ => table.clone(),
        };
        if !out.contains(&(table.clone(), alias.clone())) {
            out.push((table, alias));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cols(cond: &str, names: &[&str]) -> Vec<(String, bool)> {
        columns(cond, names, true)
            .into_iter()
            .map(|c| (c.column, c.equality))
            .collect()
    }

    fn v(list: &[(&str, bool)]) -> Vec<(String, bool)> {
        list.iter().map(|(c, e)| (c.to_string(), *e)).collect()
    }

    #[test]
    fn postgres_conditions() {
        assert_eq!(
            cols("((status)::text = 'paid'::text)", &[]),
            v(&[("status", true)])
        );
        assert_eq!(
            cols("(total > '100'::numeric)", &[]),
            v(&[("total", false)])
        );
        assert_eq!(
            cols(
                "((o.total > '100'::numeric) AND ((o.status)::text = 'paid'::text))",
                &["o", "orders"]
            ),
            v(&[("status", true), ("total", false)])
        );
        assert_eq!(
            cols("((status)::text = ANY ('{paid,sent}'::text[]))", &[]),
            v(&[("status", true)])
        );
        assert_eq!(cols("(customer_id = $1)", &[]), v(&[("customer_id", true)]));
        assert_eq!(
            cols("(created_at >= (CURRENT_DATE - 7))", &[]),
            v(&[("created_at", false)])
        );
        assert_eq!(cols("(id = (InitPlan 1).col1)", &[]), v(&[("id", true)]));
        // OR, functions of the column, <>: no index from these.
        assert!(cols("((a = 1) OR (b = 2))", &[]).is_empty());
        assert!(cols("(lower(email) = 'x'::text)", &[]).is_empty());
        assert!(cols("(status <> 'x'::text)", &[]).is_empty());
        assert_eq!(
            cols("((a = 1) AND ((b = 2) OR (c = 3)))", &[]),
            v(&[("a", true)])
        );
        // Join keys: the side of this table.
        assert_eq!(
            cols("(o.customer_id = c.id)", &["o"]),
            v(&[("customer_id", true)])
        );
        assert_eq!(cols("(o.customer_id = c.id)", &["c"]), v(&[("id", true)]));
        // Another table's column compared to a constant.
        assert!(cols("(c.city = 'Oslo'::text)", &["o"]).is_empty());
        assert_eq!(
            cols("(total BETWEEN 1 AND 5) AND (x IS NULL)", &[]),
            v(&[("x", true), ("total", false)])
        );
        assert_eq!(
            cols("((name)::text ~~ 'Ab%'::text)", &[]),
            v(&[("name", false)])
        );
        assert!(cols("((name)::text ~~ '%b'::text)", &[]).is_empty());
        assert_eq!(cols("name LIKE 'it''s%'", &[]), v(&[("name", false)]));
    }

    #[test]
    fn mysql_conditions() {
        assert_eq!(
            cols(
                "((`dbclient`.`o`.`status` = 'paid') and (`dbclient`.`o`.`total` > 100.00))",
                &["o"]
            ),
            v(&[("status", true), ("total", false)])
        );
        assert_eq!(
            cols("(o.total > 100.00)", &["o", "orders"]),
            v(&[("total", false)])
        );
        assert_eq!(cols("(`d`.`t`.`k` in (1,2,3))", &["t"]), v(&[("k", true)]));
        assert_eq!(
            cols("(order_items.quantity > 3)", &["order_items"]),
            v(&[("quantity", false)])
        );
    }

    #[test]
    fn where_and_aliases() {
        let sql = "select c.city, count(*) from orders o join customers as c on c.id = o.customer_id where o.status = 'paid' and o.total > 10 group by c.city";
        assert_eq!(
            where_clause(sql, false),
            Some("o.status = 'paid' and o.total > 10")
        );
        assert_eq!(
            aliases(sql, false),
            vec![
                ("orders".into(), "o".into()),
                ("customers".into(), "c".into())
            ]
        );
        assert_eq!(
            where_clause("select * from t where (select 1 where x) = 1;", false),
            Some("(select 1 where x) = 1")
        );
        assert_eq!(where_clause("select * from t", false), None);
        assert_eq!(
            aliases("update main.orders set total = 1 where id = 2", false),
            vec![("orders".into(), "orders".into())]
        );
        assert_eq!(
            aliases("select * from a, \"B\" b2 where a.x = b2.y", false),
            vec![("a".into(), "a".into()), ("B".into(), "b2".into())]
        );
        assert_eq!(aliases("select * from generate_series(1, 3) g", false), vec![]);
        assert_eq!(
            aliases("insert into t (a, b) select a, b from s", false),
            vec![("t".into(), "t".into()), ("s".into(), "s".into())]
        );
        assert_eq!(
            cols(where_clause(sql, false).unwrap(), &["o"]),
            v(&[("status", true), ("total", false)])
        );
    }

    /// A lone `\r` ends a `--` comment in PostgreSQL only.
    #[test]
    fn n114_carriage_return_ends_comment_in_postgres() {
        let sql = "select * from a -- c\rjoin b on b.id = a.id where a.x = 1";
        assert_eq!(aliases(sql, true), vec![("a".into(), "a".into()), ("b".into(), "b".into())]);
        assert_eq!(aliases(sql, false), vec![("a".into(), "a".into())]);
        assert_eq!(where_clause(sql, true), Some("a.x = 1"));
        assert_eq!(where_clause(sql, false), None);
        assert_eq!(columns("(x = 1) -- c\rAND (y = 2)", &[], true).len(), 2);
        assert_eq!(columns("(x = 1) -- c\rAND (y = 2)", &[], false).len(), 1);
    }
}
