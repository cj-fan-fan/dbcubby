//! A tiny static reader for the literal parts of JS / TS / Python config files (1.11.0).
//!
//! Project code is never run. This only tokenises the text and understands object / dict
//! literals, strings, numbers and the common ways of reading an environment variable:
//! `process.env.X`, `process.env["X"]`, `os.environ["X"]`, `os.environ.get("X", "d")`,
//! `os.getenv("X")`, `env("X")`, `config("X", default=…)`, `X ?? "d"`, `X || "d"`, and
//! wrappers such as `Number(…)` / `int(…)`. Anything else resolves to [`Resolved::Unknown`]
//! with its line number, so the UI can say “couldn't read this automatically, see line N”.

// Input comes from project files and pasted text: no panics on any input.
#![deny(clippy::indexing_slicing, clippy::string_slice, clippy::unwrap_used, clippy::expect_used)]

use super::budget::Budget;

/// How deep an expression may nest, counting every link of a chain (`a || b || c`, `f()()`,
/// `a.b[c]`) as one level: deeper ones are not read.
pub const MAX_DEPTH: u32 = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lang {
    Js,
    Python,
}

#[derive(Debug, Clone, PartialEq)]
enum Tok {
    Str(String),
    /// A template / f-string with interpolation: not a literal.
    Template,
    Num(String),
    Ident(String),
    Punct(&'static str),
}

#[derive(Debug, Clone)]
struct T {
    tok: Tok,
    line: u32,
}

fn tokenize(src: &str, lang: Lang, budget: &Budget) -> Vec<T> {
    let c: Vec<char> = src.chars().collect();
    let at = |k: usize| c.get(k).copied();
    let text = |from: usize, to: usize| c.get(from..to).map(|s| s.iter().collect::<String>()).unwrap_or_default();
    let mut out = Vec::new();
    let mut i = 0;
    let mut line = 1u32;
    const PUNCT: [&str; 19] = [
        "??", "||", "=>", "**", "{", "}", "(", ")", "[", "]", ":", ",", ".", "=", "!", ";", "?", "+", "/",
    ];
    while let Some(ch) = at(i) {
        if !budget.ok() {
            break;
        }
        if ch == '\n' {
            line = line.saturating_add(1);
            i += 1;
            continue;
        }
        if ch.is_whitespace() {
            i += 1;
            continue;
        }
        // Comments.
        if lang == Lang::Js && ch == '/' && at(i + 1) == Some('/') || lang == Lang::Python && ch == '#' {
            while at(i).is_some_and(|x| x != '\n') {
                i += 1;
            }
            continue;
        }
        if lang == Lang::Js && ch == '/' && at(i + 1) == Some('*') {
            i += 2;
            while let Some(x) = at(i) {
                if x == '*' && at(i + 1) == Some('/') {
                    break;
                }
                if x == '\n' {
                    line = line.saturating_add(1);
                }
                i += 1;
            }
            i += 2;
            continue;
        }
        // Strings (Python prefixes r / b / f / u).
        let mut prefix_f = false;
        let mut prefix_r = false;
        let mut j = i;
        if lang == Lang::Python {
            while let Some(x) = at(j).filter(|x| "rRbBfFuU".contains(*x) && j - i < 2) {
                if "fF".contains(x) {
                    prefix_f = true;
                }
                if "rR".contains(x) {
                    prefix_r = true;
                }
                j += 1;
            }
            if j == i || !matches!(at(j), Some('\'' | '"')) {
                j = i;
                prefix_f = false;
                prefix_r = false;
            }
        }
        if let Some(q) = at(j).filter(|x| *x == '\'' || *x == '"' || (*x == '`' && lang == Lang::Js)) {
            let start_line = line;
            let triple = lang == Lang::Python && at(j + 1) == Some(q) && at(j + 2) == Some(q);
            let mut k = if triple { j + 3 } else { j + 1 };
            let mut s = String::new();
            let mut interp = false;
            while let Some(d) = at(k) {
                if d == '\n' {
                    line = line.saturating_add(1);
                    if !triple && q != '`' {
                        break;
                    }
                }
                if d == '\\' && !prefix_r {
                    if let Some(n) = at(k + 1) {
                        s.push(match n {
                            'n' => '\n',
                            't' => '\t',
                            other => other,
                        });
                        k += 2;
                        continue;
                    }
                }
                if triple {
                    if d == q && at(k + 1) == Some(q) && at(k + 2) == Some(q) {
                        k += 3;
                        break;
                    }
                } else if d == q {
                    k += 1;
                    break;
                }
                if q == '`' && d == '$' && at(k + 1) == Some('{') {
                    interp = true;
                }
                if prefix_f && d == '{' {
                    interp = true;
                }
                s.push(d);
                k += 1;
            }
            out.push(T {
                tok: if interp { Tok::Template } else { Tok::Str(s) },
                line: start_line,
            });
            i = k;
            continue;
        }
        if ch.is_ascii_digit() {
            let mut k = i;
            while at(k).is_some_and(|x| x.is_ascii_alphanumeric() || x == '.' || x == '_') {
                k += 1;
            }
            out.push(T {
                tok: Tok::Num(text(i, k).replace('_', "")),
                line,
            });
            i = k;
            continue;
        }
        if ch.is_alphabetic() || ch == '_' || ch == '$' {
            let mut k = i;
            while at(k).is_some_and(|x| x.is_alphanumeric() || x == '_' || x == '$') {
                k += 1;
            }
            out.push(T {
                tok: Tok::Ident(text(i, k)),
                line,
            });
            i = k;
            continue;
        }
        let rest = text(i, (i + 2).min(c.len()));
        if let Some(p) = PUNCT.iter().find(|p| rest.starts_with(**p)) {
            out.push(T {
                tok: Tok::Punct(p),
                line,
            });
            i += p.len();
            continue;
        }
        i += 1;
    }
    out
}

#[derive(Clone)]
pub enum Expr {
    Str(String),
    Num(String),
    Bool(bool),
    Null,
    Path(Vec<String>),
    Index(Box<Expr>, Box<Expr>),
    Call(Box<Expr>, Vec<(Option<String>, Expr)>),
    Obj(Vec<(String, Expr, u32)>),
    Arr(Vec<Expr>),
    Or(Box<Expr>, Box<Expr>),
    /// `BASE_DIR / "db.sqlite3"` (pathlib).
    Div(Box<Expr>, Box<Expr>),
    Unknown,
}

/// String literals may be passwords: `Debug` shows only their length.
impl std::fmt::Debug for Expr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Expr::Str(s) => write!(f, "Str(<{} chars>)", s.chars().count()),
            Expr::Num(n) => f.debug_tuple("Num").field(n).finish(),
            Expr::Bool(b) => f.debug_tuple("Bool").field(b).finish(),
            Expr::Null => f.write_str("Null"),
            Expr::Path(p) => f.debug_tuple("Path").field(p).finish(),
            Expr::Index(a, b) => f.debug_tuple("Index").field(a).field(b).finish(),
            Expr::Call(a, args) => f.debug_tuple("Call").field(a).field(args).finish(),
            Expr::Obj(fields) => f.debug_tuple("Obj").field(fields).finish(),
            Expr::Arr(items) => f.debug_tuple("Arr").field(items).finish(),
            Expr::Or(a, b) => f.debug_tuple("Or").field(a).field(b).finish(),
            Expr::Div(a, b) => f.debug_tuple("Div").field(a).field(b).finish(),
            Expr::Unknown => f.write_str("Unknown"),
        }
    }
}

#[derive(Debug, Clone)]
pub struct Located {
    pub expr: Expr,
    pub line: u32,
    /// The key the object is the value of (`development: { … }`), if any.
    pub label: Option<String>,
}

struct P<'a> {
    t: &'a [T],
    i: usize,
    lang: Lang,
    /// Nesting of the expression being read, chain links included.
    depth: u32,
    budget: &'a Budget<'a>,
}

impl P<'_> {
    /// One more level; false (and the expression is skipped) past [`MAX_DEPTH`].
    fn deeper(&mut self) -> bool {
        self.depth += 1;
        self.depth <= MAX_DEPTH
    }

    /// Every pass of a list loop consumes something: when a pass stopped where it started
    /// (a stray closing bracket), step over one token. Found by a fuzz test.
    fn advanced_from(&mut self, start: usize) {
        if self.i <= start {
            self.i = start + 1;
        }
    }

    fn peek(&self) -> Option<&Tok> {
        self.t.get(self.i).map(|t| &t.tok)
    }
    fn line(&self) -> u32 {
        self.t.get(self.i).or(self.t.last()).map(|t| t.line).unwrap_or(1)
    }
    fn eat(&mut self, p: &str) -> bool {
        if matches!(self.peek(), Some(Tok::Punct(x)) if *x == p) {
            self.i += 1;
            true
        } else {
            false
        }
    }
    fn eat_ident(&mut self, name: &str) -> bool {
        if matches!(self.peek(), Some(Tok::Ident(x)) if x == name) {
            self.i += 1;
            true
        } else {
            false
        }
    }

    /// Skips one balanced expression (used after an Unknown).
    fn skip_expr(&mut self) {
        let mut depth = 0i32;
        while let Some(t) = self.peek() {
            if !self.budget.ok() {
                self.i = self.t.len();
                return;
            }
            match t {
                Tok::Punct("{" | "(" | "[") => depth += 1,
                Tok::Punct("}" | ")" | "]") => {
                    if depth == 0 {
                        return;
                    }
                    depth -= 1;
                }
                Tok::Punct(",") if depth == 0 => return,
                _ => {}
            }
            self.i += 1;
        }
    }

    fn expr(&mut self) -> Expr {
        let entry = self.depth;
        let e = self.expr_inner();
        self.depth = entry;
        e
    }

    fn expr_inner(&mut self) -> Expr {
        if !self.deeper() {
            self.skip_expr();
            return Expr::Unknown;
        }
        let mut left = self.postfix();
        loop {
            if self.eat("??") || self.eat("||") || (self.lang == Lang::Python && self.eat_ident("or")) {
                if !self.deeper() {
                    self.skip_expr();
                    return Expr::Unknown;
                }
                let right = self.postfix();
                left = Expr::Or(Box::new(left), Box::new(right));
                continue;
            }
            if self.eat("/") {
                if !self.deeper() {
                    self.skip_expr();
                    return Expr::Unknown;
                }
                let right = self.postfix();
                left = Expr::Div(Box::new(left), Box::new(right));
                continue;
            }
            // `as Type` / `satisfies Type` (TS), `!` non-null: ignore.
            if self.lang == Lang::Js && (self.eat_ident("as") || self.eat_ident("satisfies")) {
                let _ = self.postfix();
                continue;
            }
            // Anything else continuing the expression (+, ternary…): not a literal.
            if matches!(self.peek(), Some(Tok::Punct("+" | "?" | "**"))) {
                self.skip_expr();
                left = Expr::Unknown;
            }
            break;
        }
        left
    }

    fn postfix(&mut self) -> Expr {
        let entry = self.depth;
        let e = self.postfix_inner();
        self.depth = entry;
        e
    }

    fn postfix_inner(&mut self) -> Expr {
        let mut e = self.primary();
        loop {
            if matches!(self.peek(), Some(Tok::Punct("." | "[" | "("))) && !self.deeper() {
                self.skip_expr();
                return Expr::Unknown;
            }
            if self.eat(".") {
                if let Some(Tok::Ident(n)) = self.peek().cloned() {
                    self.i += 1;
                    e = match e {
                        Expr::Path(mut p) => {
                            p.push(n);
                            Expr::Path(p)
                        }
                        _ => Expr::Unknown,
                    };
                    continue;
                }
                return Expr::Unknown;
            }
            if self.eat("[") {
                let idx = self.expr();
                self.eat("]");
                e = Expr::Index(Box::new(e), Box::new(idx));
                continue;
            }
            if self.eat("(") {
                let mut args = Vec::new();
                while !self.eat(")") {
                    if self.peek().is_none() {
                        break;
                    }
                    let start = self.i;
                    // keyword argument `name=value` (Python).
                    let kw = match (self.t.get(self.i).map(|t| &t.tok), self.t.get(self.i + 1).map(|t| &t.tok)) {
                        (Some(Tok::Ident(n)), Some(Tok::Punct("="))) => {
                            let n = n.clone();
                            self.i += 2;
                            Some(n)
                        }
                        _ => None,
                    };
                    let v = self.expr();
                    args.push((kw, v));
                    if !self.eat(",") && !matches!(self.peek(), Some(Tok::Punct(")"))) {
                        self.skip_expr();
                        self.eat(",");
                    }
                    self.advanced_from(start);
                }
                e = Expr::Call(Box::new(e), args);
                continue;
            }
            if self.lang == Lang::Js && matches!(self.peek(), Some(Tok::Punct("!"))) {
                self.i += 1;
                continue;
            }
            break;
        }
        e
    }

    fn primary(&mut self) -> Expr {
        if !self.budget.ok() {
            self.i = self.t.len();
            return Expr::Unknown;
        }
        let Some(t) = self.peek().cloned() else {
            return Expr::Unknown;
        };
        self.i += 1;
        match t {
            Tok::Str(s) => {
                // Adjacent string literals (Python) join.
                let mut s = s;
                while let Some(Tok::Str(n)) = self.peek().cloned() {
                    if self.lang != Lang::Python {
                        break;
                    }
                    s.push_str(&n);
                    self.i += 1;
                }
                Expr::Str(s)
            }
            Tok::Template => Expr::Unknown,
            Tok::Num(n) => Expr::Num(n),
            Tok::Ident(n) => match n.as_str() {
                "true" | "True" => Expr::Bool(true),
                "false" | "False" => Expr::Bool(false),
                "null" | "None" | "undefined" => Expr::Null,
                _ => Expr::Path(vec![n]),
            },
            Tok::Punct("{") => self.object(),
            Tok::Punct("[") => {
                let mut items = Vec::new();
                while !self.eat("]") {
                    if self.peek().is_none() {
                        break;
                    }
                    let start = self.i;
                    items.push(self.expr());
                    if !self.eat(",") && !matches!(self.peek(), Some(Tok::Punct("]"))) {
                        self.skip_expr();
                        self.eat(",");
                    }
                    self.advanced_from(start);
                }
                Expr::Arr(items)
            }
            Tok::Punct("(") => {
                let e = self.expr();
                self.eat(")");
                e
            }
            _ => Expr::Unknown,
        }
    }

    fn object(&mut self) -> Expr {
        let mut fields = Vec::new();
        loop {
            if self.eat("}") || self.peek().is_none() {
                break;
            }
            let start = self.i;
            let line = self.line();
            if self.eat(".") {
                // `...spread`: unknown content.
                while self.eat(".") {}
                let _ = self.expr();
                fields.push(("...".to_owned(), Expr::Unknown, line));
                self.eat(",");
                continue;
            }
            let key = match self.peek().cloned() {
                Some(Tok::Str(s)) => s,
                Some(Tok::Ident(s)) => s,
                Some(Tok::Num(s)) => s,
                _ => {
                    self.skip_expr();
                    self.eat(",");
                    // A stray `)` / `]` stops skip_expr where it is: step over it.
                    self.advanced_from(start);
                    continue;
                }
            };
            self.i += 1;
            if self.eat(":") {
                let v = self.expr();
                fields.push((key, v, line));
            } else if self.eat("(") {
                // A method: `foo() { … }`.
                self.i = self.i.saturating_sub(1);
                self.skip_expr();
                fields.push((key, Expr::Unknown, line));
            } else {
                // Shorthand `{ url }`.
                fields.push((key.clone(), Expr::Path(vec![key]), line));
            }
            if !self.eat(",") && !matches!(self.peek(), Some(Tok::Punct("}"))) {
                self.skip_expr();
                self.eat(",");
            }
            self.advanced_from(start);
        }
        Expr::Obj(fields)
    }
}

/// Parses an expression starting at the token on `line` that follows `marker` (a regex-free
/// search: the first occurrence of the identifier sequence, e.g. `["DATABASES", "="]`).
pub fn expr_after(src: &str, lang: Lang, marker: &[&str], budget: &Budget) -> Option<Located> {
    let toks = tokenize(src, lang, budget);
    let n = marker.len();
    for start in 0..toks.len() {
        let Some(window) = toks.get(start..start + n) else { break };
        let ok = marker.iter().zip(window).all(|(m, t)| match &t.tok {
            Tok::Ident(x) => x == m,
            Tok::Punct(p) => p == m,
            _ => false,
        });
        if ok {
            let mut p = P {
                t: &toks,
                i: start + n,
                lang,
                depth: 0,
                budget,
            };
            let line = p.line();
            return Some(Located { expr: p.expr(), line, label: None });
        }
    }
    None
}

/// Every object literal in the file that has a field named `key` at its top level (outermost
/// first), with the line where it starts.
pub fn objects_with_key(src: &str, lang: Lang, key: &str, budget: &Budget) -> Vec<Located> {
    let toks = tokenize(src, lang, budget);
    let tok = |k: usize| toks.get(k).map(|t| &t.tok);
    let mut out = Vec::new();
    let mut i = 0;
    while let Some(t) = toks.get(i) {
        if !budget.ok() {
            break;
        }
        if t.tok == Tok::Punct("{") {
            let mut p = P {
                t: &toks,
                i: i + 1,
                lang,
                depth: 0,
                budget,
            };
            let line = t.line;
            let label = match (i.checked_sub(2).and_then(tok), i.checked_sub(1).and_then(tok)) {
                (Some(Tok::Ident(k) | Tok::Str(k)), Some(Tok::Punct(":"))) => Some(k.clone()),
                _ => None,
            };
            let obj = p.object();
            if let Expr::Obj(fields) = &obj {
                if fields.iter().any(|(k, _, _)| k == key) {
                    out.push(Located { expr: obj, line, label });
                    i = p.i.max(i + 1);
                    continue;
                }
            }
        }
        i += 1;
    }
    out
}

/// What a value is, statically.
#[derive(Clone, PartialEq)]
pub enum Resolved {
    Lit(String),
    /// Read from an environment variable at run time.
    Env { name: String, default: Option<String> },
    Unknown,
}

/// Like [`Expr`]: literals show only their length.
impl std::fmt::Debug for Resolved {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Resolved::Lit(s) => write!(f, "Lit(<{} chars>)", s.chars().count()),
            Resolved::Env { name, default } => f
                .debug_struct("Env")
                .field("name", name)
                .field("default", &default.as_ref().map(|d| format!("<{} chars>", d.chars().count())))
                .finish(),
            Resolved::Unknown => f.write_str("Unknown"),
        }
    }
}

fn path_is(e: &Expr, p: &[&str]) -> bool {
    matches!(e, Expr::Path(v) if v.len() == p.len() && v.iter().zip(p).all(|(a, b)| a == b))
}

fn lit_of(e: &Expr) -> Option<String> {
    match e {
        Expr::Str(s) | Expr::Num(s) => Some(s.clone()),
        Expr::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

pub fn resolve(e: &Expr) -> Resolved {
    match e {
        Expr::Str(s) | Expr::Num(s) => Resolved::Lit(s.clone()),
        Expr::Bool(b) => Resolved::Lit(b.to_string()),
        Expr::Path(p) => match p.as_slice() {
            [a, b, name] if a == "process" && b == "env" => Resolved::Env {
                name: name.clone(),
                default: None,
            },
            _ => Resolved::Unknown,
        },
        Expr::Index(base, idx)
            if path_is(base, &["process", "env"]) || path_is(base, &["os", "environ"]) || path_is(base, &["ENV"]) =>
        {
            match lit_of(idx) {
                Some(n) => Resolved::Env { name: n, default: None },
                None => Resolved::Unknown,
            }
        }
        Expr::Call(callee, args) => {
            let env_fn = ["os.environ.get", "os.getenv", "getenv", "env", "config", "env.str", "env.int", "env.get_value", "environ.get", "decouple.config"];
            let wrappers = ["String", "Number", "parseInt", "parseFloat", "int", "str", "float", "Boolean", "bool"];
            let name = match &**callee {
                Expr::Path(p) => p.join("."),
                _ => return Resolved::Unknown,
            };
            if env_fn.contains(&name.as_str()) {
                let Some(var) = args.first().and_then(|(k, v)| if k.is_none() { lit_of(v) } else { None }) else {
                    return Resolved::Unknown;
                };
                let default = args
                    .iter()
                    .skip(1)
                    .find(|(k, _)| k.is_none() || k.as_deref() == Some("default"))
                    .and_then(|(_, v)| lit_of(v));
                return Resolved::Env { name: var, default };
            }
            // `os.path.join(BASE_DIR, "db.sqlite3")`: the parts after the base.
            if name == "os.path.join" && args.len() >= 2 {
                let parts: Option<Vec<String>> = args.iter().skip(1).map(|(_, v)| lit_of(v)).collect();
                return parts.map(|p| Resolved::Lit(p.join("/"))).unwrap_or(Resolved::Unknown);
            }
            if wrappers.contains(&name.as_str()) {
                if let Some((_, first)) = args.first() {
                    return resolve(first);
                }
            }
            Resolved::Unknown
        }
        // `BASE_DIR / "db.sqlite3"`: a path under the project.
        Expr::Div(a, b) => match (&**a, lit_of(b)) {
            (Expr::Path(_) | Expr::Div(..), Some(tail)) => match resolve(a) {
                Resolved::Lit(head) => Resolved::Lit(format!("{head}/{tail}")),
                _ if matches!(&**a, Expr::Path(p) if p.len() == 1) => Resolved::Lit(tail),
                _ => Resolved::Unknown,
            },
            _ => Resolved::Unknown,
        },
        Expr::Or(a, b) => match (resolve(a), lit_of(b)) {
            (Resolved::Env { name, .. }, Some(d)) => Resolved::Env { name, default: Some(d) },
            (r @ Resolved::Env { .. }, None) => r,
            (Resolved::Lit(l), _) => Resolved::Lit(l),
            _ => Resolved::Unknown,
        },
        _ => Resolved::Unknown,
    }
}

/// A field of an object literal.
pub fn field<'a>(obj: &'a Expr, key: &str) -> Option<(&'a Expr, u32)> {
    match obj {
        Expr::Obj(f) => f.iter().rev().find(|(k, _, _)| k == key).map(|(_, v, l)| (v, *l)),
        _ => None,
    }
}

pub fn fields(obj: &Expr) -> &[(String, Expr, u32)] {
    match obj {
        Expr::Obj(f) => f,
        _ => &[],
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::string_slice, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn drizzle_like() {
        let src = r#"
import { defineConfig } from "drizzle-kit";
// comment with { braces }
export default defineConfig({
  schema: "./src/db/schema.ts",
  dialect: 'postgresql',
  dbCredentials: {
    url: process.env.DATABASE_URL!,
    port: Number(process.env.DB_PORT ?? "5432"),
    host: process.env["DB_HOST"] || "localhost",
    password: `${process.env.PW}`,
  },
} satisfies Config);
"#;
        let objs = objects_with_key(src, Lang::Js, "dialect", &Budget::standalone());
        assert_eq!(objs.len(), 1);
        let o = &objs[0].expr;
        assert_eq!(resolve(field(o, "dialect").unwrap().0), Resolved::Lit("postgresql".into()));
        let creds = field(o, "dbCredentials").unwrap().0;
        assert_eq!(resolve(field(creds, "url").unwrap().0), Resolved::Env { name: "DATABASE_URL".into(), default: None });
        assert_eq!(resolve(field(creds, "port").unwrap().0), Resolved::Env { name: "DB_PORT".into(), default: Some("5432".into()) });
        assert_eq!(resolve(field(creds, "host").unwrap().0), Resolved::Env { name: "DB_HOST".into(), default: Some("localhost".into()) });
        let (pw, line) = field(creds, "password").unwrap();
        assert_eq!(resolve(pw), Resolved::Unknown);
        assert_eq!(line, 11);
    }

    #[test]
    fn python_dict() {
        let src = r#"
import os
DATABASES = {
    'default': {
        'ENGINE': 'django.db.backends.postgresql',
        'NAME': os.environ.get('DB_NAME', 'app'),
        'USER': os.getenv("DB_USER"),
        'PASSWORD': os.environ['DB_PASSWORD'],
        'HOST': env("DB_HOST", default="localhost"),
        'PORT': int(os.environ.get("DB_PORT", 5432)),
        'OPTIONS': {'sslmode': 'require'},  # comment
    },
    "other": dj_database_url.config(default="postgres://u:p@h/db", conn_max_age=600),
}
"#;
        let d = expr_after(src, Lang::Python, &["DATABASES", "="], &Budget::standalone()).unwrap();
        let def = field(&d.expr, "default").unwrap().0;
        assert_eq!(resolve(field(def, "ENGINE").unwrap().0), Resolved::Lit("django.db.backends.postgresql".into()));
        assert_eq!(resolve(field(def, "NAME").unwrap().0), Resolved::Env { name: "DB_NAME".into(), default: Some("app".into()) });
        assert_eq!(resolve(field(def, "PASSWORD").unwrap().0), Resolved::Env { name: "DB_PASSWORD".into(), default: None });
        assert_eq!(resolve(field(def, "HOST").unwrap().0), Resolved::Env { name: "DB_HOST".into(), default: Some("localhost".into()) });
        assert_eq!(resolve(field(def, "PORT").unwrap().0), Resolved::Env { name: "DB_PORT".into(), default: Some("5432".into()) });
        let other = field(&d.expr, "other").unwrap().0;
        assert!(matches!(other, Expr::Call(..)));
    }
}
