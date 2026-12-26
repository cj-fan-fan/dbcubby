//! Just enough of SQLite's CREATE TABLE / CREATE INDEX grammar to read what the pragmas do
//! not report: column collations, generated-column expressions, AUTOINCREMENT, CHECK
//! constraints, constraint names and index expressions. Expressions are kept as the original
//! text, so writing them back changes nothing.

/// A token and where it is in the text.
#[derive(Debug, Clone, PartialEq)]
struct Tok {
    kind: Kind,
    start: usize,
    end: usize,
}

#[derive(Debug, Clone, PartialEq)]
enum Kind {
    /// Bare word or quoted identifier (unquoted text).
    Word(String),
    /// `'…'` (unescaped).
    Str(String),
    Num,
    Punct(char),
    Other,
}

fn tokenize(sql: &str) -> Vec<Tok> {
    let b = sql.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        let c = b[i] as char;
        let start = i;
        if c.is_whitespace() {
            i += 1;
            continue;
        }
        if c == '-' && b.get(i + 1) == Some(&b'-') {
            while i < b.len() && b[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if c == '/' && b.get(i + 1) == Some(&b'*') {
            i += 2;
            while i + 1 < b.len() && !(b[i] == b'*' && b[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(b.len());
            continue;
        }
        let quoted = |i: &mut usize, close: u8| -> String {
            let mut s = Vec::new();
            *i += 1;
            while *i < b.len() {
                if b[*i] == close {
                    if close != b']' && b.get(*i + 1) == Some(&close) {
                        s.push(close);
                        *i += 2;
                        continue;
                    }
                    *i += 1;
                    break;
                }
                s.push(b[*i]);
                *i += 1;
            }
            String::from_utf8_lossy(&s).into_owned()
        };
        let kind = match c {
            '\'' => Kind::Str(quoted(&mut i, b'\'')),
            '"' => Kind::Word(quoted(&mut i, b'"')),
            '`' => Kind::Word(quoted(&mut i, b'`')),
            '[' => Kind::Word(quoted(&mut i, b']')),
            '(' | ')' | ',' | ';' | '.' => {
                i += 1;
                Kind::Punct(c)
            }
            _ if c.is_ascii_digit() => {
                while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'.') {
                    i += 1;
                }
                Kind::Num
            }
            _ if c.is_alphanumeric() || c == '_' || !c.is_ascii() => {
                while i < b.len()
                    && ((b[i] as char).is_alphanumeric()
                        || b[i] == b'_'
                        || b[i] == b'$'
                        || !b[i].is_ascii())
                {
                    i += 1;
                }
                Kind::Word(sql[start..i].to_owned())
            }
            _ => {
                i += 1;
                Kind::Other
            }
        };
        out.push(Tok {
            kind,
            start,
            end: i,
        });
    }
    out
}

fn is_kw(t: &Tok, kw: &str) -> bool {
    matches!(&t.kind, Kind::Word(w) if w.eq_ignore_ascii_case(kw))
}

fn word(t: &Tok) -> Option<&str> {
    match &t.kind {
        Kind::Word(w) => Some(w),
        Kind::Str(s) => Some(s),
        _ => None,
    }
}

/// Index of the `)` matching the `(` at `open`.
fn matching(toks: &[Tok], open: usize) -> usize {
    let mut depth = 0;
    for (i, t) in toks.iter().enumerate().skip(open) {
        match t.kind {
            Kind::Punct('(') => depth += 1,
            Kind::Punct(')') => {
                depth -= 1;
                if depth == 0 {
                    return i;
                }
            }
            _ => {}
        }
    }
    toks.len().saturating_sub(1)
}

/// Splits `toks[from..to]` at top-level commas.
fn split_commas(toks: &[Tok], from: usize, to: usize) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let mut depth = 0;
    let mut start = from;
    for (i, t) in toks.iter().enumerate().take(to).skip(from) {
        match t.kind {
            Kind::Punct('(') => depth += 1,
            Kind::Punct(')') => depth -= 1,
            Kind::Punct(',') if depth == 0 => {
                out.push((start, i));
                start = i + 1;
            }
            _ => {}
        }
    }
    if start < to {
        out.push((start, to));
    }
    out
}

fn text(sql: &str, toks: &[Tok], from: usize, to: usize) -> String {
    if from >= to {
        return String::new();
    }
    sql[toks[from].start..toks[to - 1].end].trim().to_owned()
}

/// Names inside `( a, b )` starting at `open`.
fn name_list(toks: &[Tok], open: usize) -> (Vec<String>, usize) {
    let close = matching(toks, open);
    let names = split_commas(toks, open + 1, close)
        .into_iter()
        .filter_map(|(a, _)| toks.get(a).and_then(word).map(str::to_owned))
        .collect();
    (names, close)
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct ParsedColumn {
    pub name: String,
    /// Declared type as written (`VARCHAR(100)`), empty when none.
    pub declared: String,
    pub collation: Option<String>,
    pub autoincrement: bool,
    /// Generated: (expression, stored).
    pub generated: Option<(String, bool)>,
    /// Column-level CHECKs: (constraint name, expression).
    pub checks: Vec<(String, String)>,
    /// Column-level UNIQUE.
    pub unique: bool,
    /// Column-level REFERENCES: name of the constraint, if any.
    pub fk_name: Option<String>,
    /// Column-level PRIMARY KEY, and the name of its constraint, if any.
    pub primary_key: bool,
    pub pk_name: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct ParsedFk {
    pub name: String,
    pub columns: Vec<String>,
    pub table: String,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct ParsedTable {
    pub columns: Vec<ParsedColumn>,
    /// (name, expression), table- and column-level, in order.
    pub checks: Vec<(String, String)>,
    /// Table-level UNIQUE constraints: (name, columns).
    pub uniques: Vec<(String, Vec<String>)>,
    pub foreign_keys: Vec<ParsedFk>,
    pub pk_name: Option<String>,
    pub strict: bool,
    pub without_rowid: bool,
}

const COLUMN_CONSTRAINTS: &[&str] = &[
    "CONSTRAINT",
    "PRIMARY",
    "NOT",
    "NULL",
    "UNIQUE",
    "CHECK",
    "DEFAULT",
    "COLLATE",
    "REFERENCES",
    "GENERATED",
    "AS",
];

/// Parses `CREATE TABLE …`. Returns `None` when the text is not one.
pub fn parse_table(sql: &str) -> Option<ParsedTable> {
    let toks = tokenize(sql);
    let open = toks.iter().position(|t| t.kind == Kind::Punct('('))?;
    if !toks.iter().take(open).any(|t| is_kw(t, "TABLE")) {
        return None;
    }
    let close = matching(&toks, open);
    let mut out = ParsedTable::default();
    for w in toks[close + 1..].iter().filter_map(word) {
        if w.eq_ignore_ascii_case("STRICT") {
            out.strict = true;
        }
        if w.eq_ignore_ascii_case("ROWID") {
            out.without_rowid = true;
        }
    }
    for (a, b) in split_commas(&toks, open + 1, close) {
        if a >= b {
            continue;
        }
        // A quoted name (`"check" TEXT`) is a column even when it spells a keyword.
        let first = &toks[a];
        let quoted = sql[first.start..first.end].starts_with(['"', '`', '[']);
        let is_constraint = !quoted
            && ["CONSTRAINT", "PRIMARY", "UNIQUE", "CHECK", "FOREIGN"]
                .iter()
                .any(|k| is_kw(first, k));
        if is_constraint {
            table_constraint_into(sql, &toks, a, b, &mut out);
        } else {
            out.columns.push(column(sql, &toks, a, b, &mut out.checks));
        }
    }
    Some(out)
}

fn column(
    sql: &str,
    toks: &[Tok],
    a: usize,
    b: usize,
    checks: &mut Vec<(String, String)>,
) -> ParsedColumn {
    let mut c = ParsedColumn {
        name: word(&toks[a]).unwrap_or_default().to_owned(),
        ..Default::default()
    };
    let mut i = a + 1;
    let type_start = i;
    while i < b && !COLUMN_CONSTRAINTS.iter().any(|k| is_kw(&toks[i], k)) {
        if toks[i].kind == Kind::Punct('(') {
            i = matching(toks, i);
        }
        i += 1;
    }
    c.declared = text(sql, toks, type_start, i.min(b));
    let mut name: Option<String> = None;
    while i < b {
        let t = &toks[i];
        if is_kw(t, "CONSTRAINT") {
            name = toks.get(i + 1).and_then(word).map(str::to_owned);
            i += 2;
            continue;
        }
        if is_kw(t, "COLLATE") {
            c.collation = toks.get(i + 1).and_then(word).map(str::to_owned);
            i += 2;
            continue;
        }
        if is_kw(t, "AUTOINCREMENT") {
            c.autoincrement = true;
        }
        if is_kw(t, "PRIMARY") {
            c.primary_key = true;
            c.pk_name = name.take();
        }
        if is_kw(t, "UNIQUE") {
            c.unique = true;
        }
        if is_kw(t, "REFERENCES") {
            c.fk_name = name.take();
        }
        if is_kw(t, "CHECK") && toks.get(i + 1).is_some_and(|t| t.kind == Kind::Punct('(')) {
            let close = matching(toks, i + 1);
            let expr = text(sql, toks, i + 2, close);
            checks.push((name.take().unwrap_or_default(), expr.clone()));
            c.checks.push((String::new(), expr));
            i = close + 1;
            continue;
        }
        if is_kw(t, "AS") && toks.get(i + 1).is_some_and(|t| t.kind == Kind::Punct('(')) {
            let close = matching(toks, i + 1);
            let expr = text(sql, toks, i + 2, close);
            let stored = toks.get(close + 1).is_some_and(|t| is_kw(t, "STORED"));
            c.generated = Some((expr, stored));
            i = close + 1;
            continue;
        }
        if t.kind == Kind::Punct('(') {
            i = matching(toks, i);
        }
        i += 1;
    }
    c
}

fn table_constraint_into(sql: &str, toks: &[Tok], a: usize, b: usize, out: &mut ParsedTable) {
    let mut i = a;
    let mut name = String::new();
    if is_kw(&toks[i], "CONSTRAINT") {
        name = toks
            .get(i + 1)
            .and_then(word)
            .unwrap_or_default()
            .to_owned();
        i += 2;
    }
    let Some(t) = toks.get(i) else { return };
    if is_kw(t, "PRIMARY") {
        if !name.is_empty() {
            out.pk_name = Some(name);
        }
    } else if is_kw(t, "UNIQUE") {
        if let Some(open) = (i..b).find(|&j| toks[j].kind == Kind::Punct('(')) {
            let (cols, _) = name_list(toks, open);
            out.uniques.push((name, cols));
        }
    } else if is_kw(t, "CHECK") {
        if let Some(open) = (i..b).find(|&j| toks[j].kind == Kind::Punct('(')) {
            let close = matching(toks, open);
            out.checks.push((name, text(sql, toks, open + 1, close)));
        }
    } else if is_kw(t, "FOREIGN") {
        if let Some(open) = (i..b).find(|&j| toks[j].kind == Kind::Punct('(')) {
            let (cols, close) = name_list(toks, open);
            let table = (close..b)
                .find(|&j| is_kw(&toks[j], "REFERENCES"))
                .and_then(|j| {
                    // REFERENCES [schema.]table
                    let mut k = j + 1;
                    if toks.get(k + 1).is_some_and(|t| t.kind == Kind::Punct('.')) {
                        k += 2;
                    }
                    toks.get(k).and_then(word)
                })
                .unwrap_or_default()
                .to_owned();
            out.foreign_keys.push(ParsedFk {
                name,
                columns: cols,
                table,
            });
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct ParsedIndexPart {
    /// A column name, or the expression text.
    pub column: Option<String>,
    pub expression: Option<String>,
    pub collation: Option<String>,
    pub descending: bool,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct ParsedIndex {
    pub parts: Vec<ParsedIndexPart>,
    pub where_clause: Option<String>,
}

/// Parses `CREATE [UNIQUE] INDEX name ON t (…) [WHERE …]`.
pub fn parse_index(sql: &str) -> Option<ParsedIndex> {
    let toks = tokenize(sql);
    let on = toks.iter().position(|t| is_kw(t, "ON"))?;
    let open = (on..toks.len()).find(|&i| toks[i].kind == Kind::Punct('('))?;
    let close = matching(&toks, open);
    let mut out = ParsedIndex::default();
    for (a, b) in split_commas(&toks, open + 1, close) {
        let mut end = b;
        let mut part = ParsedIndexPart::default();
        if end > a && (is_kw(&toks[end - 1], "DESC") || is_kw(&toks[end - 1], "ASC")) {
            part.descending = is_kw(&toks[end - 1], "DESC");
            end -= 1;
        }
        if end >= a + 2 && is_kw(&toks[end - 2], "COLLATE") {
            part.collation = word(&toks[end - 1]).map(str::to_owned);
            end -= 2;
        }
        if end == a + 1 && matches!(toks[a].kind, Kind::Word(_)) {
            part.column = word(&toks[a]).map(str::to_owned);
        } else {
            part.expression = Some(text(sql, &toks, a, end));
        }
        out.parts.push(part);
    }
    if let Some(w) = toks.iter().skip(close).position(|t| is_kw(t, "WHERE")) {
        let w = close + w;
        let end = toks
            .iter()
            .rposition(|t| t.kind != Kind::Punct(';'))
            .map(|i| i + 1)
            .unwrap_or(toks.len());
        out.where_clause = Some(text(sql, &toks, w + 1, end));
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn table_details() {
        let t = parse_table(
            "CREATE TABLE \"t\" (\n  id INTEGER PRIMARY KEY AUTOINCREMENT,\n  \"na,me\" VARCHAR(40) NOT NULL COLLATE NOCASE CHECK (length(\"na,me\") > 0),\n  \
             price DECIMAL(10, 2) DEFAULT 0, -- comment\n  total REAL GENERATED ALWAYS AS (price * 2) STORED,\n  \
             v TEXT AS (upper(\"na,me\")),\n  cust INTEGER CONSTRAINT fk_c REFERENCES customers(id),\n  \
             CONSTRAINT pos CHECK (price >= 0),\n  UNIQUE (\"na,me\", price),\n  CONSTRAINT fk_x FOREIGN KEY (cust) REFERENCES main.\"customers\" (id) ON DELETE CASCADE\n) STRICT",
        )
        .unwrap();
        let names: Vec<&str> = t.columns.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["id", "na,me", "price", "total", "v", "cust"]);
        assert!(t.columns[0].autoincrement);
        assert_eq!(t.columns[0].declared, "INTEGER");
        assert_eq!(t.columns[1].declared, "VARCHAR(40)");
        assert_eq!(t.columns[1].collation.as_deref(), Some("NOCASE"));
        assert_eq!(t.columns[2].declared, "DECIMAL(10, 2)");
        assert_eq!(t.columns[3].generated, Some(("price * 2".into(), true)));
        assert_eq!(
            t.columns[4].generated,
            Some(("upper(\"na,me\")".into(), false))
        );
        assert_eq!(t.columns[5].fk_name.as_deref(), Some("fk_c"));
        assert_eq!(
            t.checks,
            [
                (String::new(), "length(\"na,me\") > 0".into()),
                ("pos".into(), "price >= 0".into())
            ]
        );
        assert_eq!(
            t.uniques,
            [(String::new(), vec!["na,me".to_owned(), "price".to_owned()])]
        );
        assert_eq!(
            t.foreign_keys,
            [ParsedFk {
                name: "fk_x".into(),
                columns: vec!["cust".into()],
                table: "customers".into()
            }]
        );
        assert!(t.strict && !t.without_rowid);
    }

    #[test]
    fn index_details() {
        let i = parse_index("CREATE UNIQUE INDEX \"ix\" ON t (lower(name) DESC, \"code\" COLLATE NOCASE, b ASC) WHERE b IS NOT NULL").unwrap();
        assert_eq!(i.parts[0].expression.as_deref(), Some("lower(name)"));
        assert!(i.parts[0].descending);
        assert_eq!(i.parts[1].column.as_deref(), Some("code"));
        assert_eq!(i.parts[1].collation.as_deref(), Some("NOCASE"));
        assert_eq!(i.parts[2].column.as_deref(), Some("b"));
        assert_eq!(i.where_clause.as_deref(), Some("b IS NOT NULL"));
    }
}
