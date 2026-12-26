//! What simple CHECK constraints say about single columns, so generated values satisfy them:
//! `col IN ('a', 'b')` (and PostgreSQL's `col = ANY (ARRAY[…])`), `col >= 0`, `0 < col`,
//! `col BETWEEN 1 AND 5`, `length(col) <= 10`, `col <> ''`. Conjunctions only: a check with
//! `OR` (outside an IN list) or anything else is left to the database; rows it rejects are
//! reported when inserting.

/// Bounds found for one column.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ColumnCheck {
    /// The column must be one of these.
    pub values: Option<Vec<String>>,
    /// Inclusive bounds; `*_open` when the check is strict (`>` / `<`).
    pub min: Option<(f64, bool)>,
    pub max: Option<(f64, bool)>,
    pub min_len: Option<u32>,
    pub max_len: Option<u32>,
}

#[derive(Debug, Clone, PartialEq)]
enum Tok {
    Word(String),
    Ident(String),
    Str(String),
    Num(f64),
    Op(String),
}

fn tokenize(s: &str) -> Vec<Tok> {
    let c: Vec<char> = s.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < c.len() {
        let ch = c[i];
        if ch.is_whitespace() {
            i += 1;
        } else if ch == '\'' {
            let mut v = String::new();
            i += 1;
            while i < c.len() {
                if c[i] == '\'' {
                    if c.get(i + 1) == Some(&'\'') {
                        v.push('\'');
                        i += 2;
                        continue;
                    }
                    i += 1;
                    break;
                }
                if c[i] == '\\' && i + 1 < c.len() {
                    v.push(c[i + 1]);
                    i += 2;
                    continue;
                }
                v.push(c[i]);
                i += 1;
            }
            out.push(Tok::Str(v));
        } else if ch == '"' || ch == '`' {
            let mut v = String::new();
            i += 1;
            while i < c.len() && c[i] != ch {
                v.push(c[i]);
                i += 1;
            }
            i += 1;
            out.push(Tok::Ident(v));
        } else if ch.is_ascii_digit()
            || (ch == '-'
                && c.get(i + 1).is_some_and(|d| d.is_ascii_digit())
                && !matches!(
                    out.last(),
                    Some(Tok::Num(_) | Tok::Ident(_) | Tok::Word(_) | Tok::Str(_))
                ))
            || (ch == '.' && c.get(i + 1).is_some_and(|d| d.is_ascii_digit()))
        {
            let start = i;
            i += 1;
            while i < c.len()
                && (c[i].is_ascii_digit() || c[i] == '.' || c[i] == 'e' || c[i] == 'E')
            {
                i += 1;
            }
            let text: String = c[start..i].iter().collect();
            out.push(text.parse().map_or(Tok::Word(text), Tok::Num));
        } else if ch.is_alphanumeric() || ch == '_' {
            let start = i;
            while i < c.len() && (c[i].is_alphanumeric() || c[i] == '_' || c[i] == '$') {
                i += 1;
            }
            out.push(Tok::Word(c[start..i].iter().collect()));
        } else {
            let two: String = c[i..(i + 2).min(c.len())].iter().collect();
            if matches!(two.as_str(), ">=" | "<=" | "<>" | "!=" | "::") {
                out.push(Tok::Op(two));
                i += 2;
            } else {
                out.push(Tok::Op(ch.to_string()));
                i += 1;
            }
        }
    }
    out
}

fn is_word(t: &Tok, w: &str) -> bool {
    matches!(t, Tok::Word(x) if x.eq_ignore_ascii_case(w))
}

fn is_op(t: &Tok, o: &str) -> bool {
    matches!(t, Tok::Op(x) if x == o)
}

/// Drops casts (`::text`, `::character varying(20)[]`), charset introducers (`_utf8mb4'a'`),
/// parentheses, brackets and `ARRAY`.
fn simplify(toks: Vec<Tok>) -> Vec<Tok> {
    const TYPE_WORDS: &[&str] = &["varying", "precision", "with", "without", "time", "zone"];
    let mut out = Vec::new();
    let mut i = 0;
    while i < toks.len() {
        let t = &toks[i];
        if is_op(t, "::") {
            i += 1;
            if matches!(toks.get(i), Some(Tok::Word(_) | Tok::Ident(_))) {
                i += 1;
            }
            while toks
                .get(i)
                .is_some_and(|t| TYPE_WORDS.iter().any(|w| is_word(t, w)))
            {
                i += 1;
            }
            if toks.get(i).is_some_and(|t| is_op(t, "(")) {
                while i < toks.len() && !is_op(&toks[i], ")") {
                    i += 1;
                }
                i += 1;
            }
            while toks.get(i).is_some_and(|t| is_op(t, "[") || is_op(t, "]")) {
                i += 1;
            }
            continue;
        }
        if let Tok::Word(w) = t {
            if w.starts_with('_') && matches!(toks.get(i + 1), Some(Tok::Str(_))) {
                i += 1;
                continue;
            }
            if w.eq_ignore_ascii_case("array") {
                i += 1;
                continue;
            }
        }
        if matches!(t, Tok::Op(o) if o == "(" || o == ")" || o == "[" || o == "]") {
            i += 1;
            continue;
        }
        out.push(t.clone());
        i += 1;
    }
    out
}

/// Conjuncts: split at top-level AND (not the one of BETWEEN). `None` when there is an OR.
fn conjuncts(toks: Vec<Tok>) -> Option<Vec<Vec<Tok>>> {
    let mut out = vec![Vec::new()];
    let mut in_between = false;
    for t in toks {
        if is_word(&t, "or") || is_word(&t, "not") {
            return None;
        }
        if is_word(&t, "between") {
            in_between = true;
        }
        if is_word(&t, "and") {
            if in_between {
                in_between = false;
            } else {
                out.push(Vec::new());
                continue;
            }
        }
        out.last_mut()?.push(t);
    }
    Some(out)
}

/// Applies `expr` to the checks of the columns it names (`columns`: names, any case).
pub fn apply(expr: &str, columns: &[String], found: &mut [ColumnCheck]) {
    let Some(parts) = conjuncts(simplify(tokenize(expr))) else {
        return;
    };
    let col = |t: &Tok| -> Option<usize> {
        let name = match t {
            Tok::Word(w) | Tok::Ident(w) => w,
            _ => return None,
        };
        columns.iter().position(|c| c.eq_ignore_ascii_case(name))
    };
    for p in parts {
        match p.as_slice() {
            // col IN (v, …) / col = ANY (ARRAY[v, …])
            [c, kw, rest @ ..]
                if (is_word(kw, "in")
                    || (is_op(kw, "=") && rest.first().is_some_and(|t| is_word(t, "any"))))
                    && col(c).is_some() =>
            {
                let rest = if is_op(kw, "=") { &rest[1..] } else { rest };
                let mut values = Vec::new();
                for (i, t) in rest.iter().enumerate() {
                    match (i % 2, t) {
                        (0, Tok::Str(s)) => values.push(s.clone()),
                        (0, Tok::Num(n)) => values.push(num_text(*n)),
                        (1, t) if is_op(t, ",") => {}
                        _ => {
                            values.clear();
                            break;
                        }
                    }
                }
                if !values.is_empty() {
                    let f = &mut found[col(c).unwrap_or(0)];
                    f.values = Some(match f.values.take() {
                        Some(old) => old.into_iter().filter(|v| values.contains(v)).collect(),
                        None => values,
                    });
                }
            }
            [c, b, Tok::Num(lo), a, Tok::Num(hi)]
                if is_word(b, "between") && is_word(a, "and") && col(c).is_some() =>
            {
                let f = &mut found[col(c).unwrap_or(0)];
                tighten_min(f, *lo, false);
                tighten_max(f, *hi, false);
            }
            // length(col) op n
            [Tok::Word(func), c, Tok::Op(op), Tok::Num(n)]
                if is_length(func) && col(c).is_some() =>
            {
                length_bound(&mut found[col(c).unwrap_or(0)], op, *n);
            }
            [Tok::Num(n), Tok::Op(op), Tok::Word(func), c]
                if is_length(func) && col(c).is_some() =>
            {
                length_bound(&mut found[col(c).unwrap_or(0)], &flip(op), *n);
            }
            [c, Tok::Op(op), Tok::Num(n)] if col(c).is_some() => {
                bound(&mut found[col(c).unwrap_or(0)], op, *n);
            }
            [Tok::Num(n), Tok::Op(op), c] if col(c).is_some() => {
                bound(&mut found[col(c).unwrap_or(0)], &flip(op), *n);
            }
            [c, Tok::Op(op), Tok::Str(s)]
                if s.is_empty() && (op == "<>" || op == "!=") && col(c).is_some() =>
            {
                let f = &mut found[col(c).unwrap_or(0)];
                f.min_len = Some(f.min_len.unwrap_or(0).max(1));
            }
            _ => {}
        }
    }
}

fn is_length(f: &str) -> bool {
    ["length", "char_length", "character_length", "octet_length"]
        .iter()
        .any(|x| f.eq_ignore_ascii_case(x))
}

fn flip(op: &str) -> String {
    match op {
        ">" => "<",
        "<" => ">",
        ">=" => "<=",
        "<=" => ">=",
        o => o,
    }
    .to_owned()
}

fn num_text(n: f64) -> String {
    if n.fract() == 0.0 && n.abs() < 1e15 {
        format!("{}", n as i64)
    } else {
        n.to_string()
    }
}

fn tighten_min(f: &mut ColumnCheck, v: f64, open: bool) {
    if f.min.is_none_or(|(m, _)| v > m) {
        f.min = Some((v, open));
    }
}

fn tighten_max(f: &mut ColumnCheck, v: f64, open: bool) {
    if f.max.is_none_or(|(m, _)| v < m) {
        f.max = Some((v, open));
    }
}

fn bound(f: &mut ColumnCheck, op: &str, n: f64) {
    match op {
        ">" => tighten_min(f, n, true),
        ">=" => tighten_min(f, n, false),
        "<" => tighten_max(f, n, true),
        "<=" => tighten_max(f, n, false),
        "=" => {
            tighten_min(f, n, false);
            tighten_max(f, n, false);
        }
        _ => {}
    }
}

fn length_bound(f: &mut ColumnCheck, op: &str, n: f64) {
    let n = n.max(0.0) as u32;
    match op {
        ">" => f.min_len = Some(f.min_len.unwrap_or(0).max(n + 1)),
        ">=" => f.min_len = Some(f.min_len.unwrap_or(0).max(n)),
        "<" => {
            f.max_len = Some(
                f.max_len
                    .map_or(n.saturating_sub(1), |m| m.min(n.saturating_sub(1))),
            )
        }
        "<=" => f.max_len = Some(f.max_len.map_or(n, |m| m.min(n))),
        "=" => {
            f.min_len = Some(n);
            f.max_len = Some(n);
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(exprs: &[&str]) -> Vec<ColumnCheck> {
        let cols: Vec<String> = ["status", "age", "price", "code", "Mood"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let mut found = vec![ColumnCheck::default(); cols.len()];
        for e in exprs {
            apply(e, &cols, &mut found);
        }
        found
    }

    #[test]
    fn in_lists_in_every_dialect() {
        let f = run(&["status IN ('a', 'b', 'it''s')"]);
        assert_eq!(
            f[0].values.as_deref(),
            Some(&["a".to_string(), "b".into(), "it's".into()][..])
        );
        // PostgreSQL's rendering of IN on varchar.
        let f = run(&["((status)::text = ANY ((ARRAY['new'::character varying, 'paid'::character varying])::text[]))"]);
        assert_eq!(
            f[0].values.as_deref(),
            Some(&["new".to_string(), "paid".into()][..])
        );
        // MySQL with charset introducers and backquotes.
        let f = run(&["(`status` in (_utf8mb4'x',_utf8mb4'y'))"]);
        assert_eq!(
            f[0].values.as_deref(),
            Some(&["x".to_string(), "y".into()][..])
        );
        let f = run(&["\"Mood\" IN (1, 2, 3)"]);
        assert_eq!(
            f[4].values.as_deref(),
            Some(&["1".to_string(), "2".into(), "3".into()][..])
        );
    }

    #[test]
    fn ranges_and_lengths() {
        let f = run(&[
            "(age >= 18) AND (age < 65)",
            "price > 0",
            "price BETWEEN 0 AND 999.5",
            "char_length(code) <= 8",
            "length(code) >= 2",
            "code <> ''",
        ]);
        assert_eq!(f[1].min, Some((18.0, false)));
        assert_eq!(f[1].max, Some((65.0, true)));
        assert_eq!(f[2].min, Some((0.0, true)));
        assert_eq!(f[2].max, Some((999.5, false)));
        assert_eq!(f[3].max_len, Some(8));
        assert_eq!(f[3].min_len, Some(2));
        let f = run(&["0 <= age", "-5 < price"]);
        assert_eq!(f[1].min, Some((0.0, false)));
        assert_eq!(f[2].min, Some((-5.0, true)));
    }

    #[test]
    fn or_and_unknown_shapes_are_left_alone() {
        let f = run(&[
            "age > 0 OR age IS NULL",
            "price * 2 < 100",
            "lower(code) = code",
        ]);
        assert!(f.iter().all(|c| *c == ColumnCheck::default()), "{f:?}");
    }
}
