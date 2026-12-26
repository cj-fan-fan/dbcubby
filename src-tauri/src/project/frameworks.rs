//! Framework config files, read statically (1.11.0): Prisma `schema.prisma`, Drizzle
//! `drizzle.config.*`, Supabase `supabase/config.toml`, Knex `knexfile.*`, Django
//! `settings.py`, Rails `config/database.yml`. Nothing here runs project code: JS / TS /
//! Python go through [`super::staticlit`], ERB through a few fixed patterns, YAML / TOML
//! through small line readers. What can't be read becomes [`Val::Unknown`] with a line number.

// Input comes from project files and pasted text: no panics on any input.
#![deny(clippy::indexing_slicing, clippy::string_slice, clippy::unwrap_used, clippy::expect_used)]

use std::collections::BTreeMap;
use std::rc::Rc;
use std::path::{Path, PathBuf};

use serde::Serialize;

use super::budget::Budget;
use super::staticlit::{self, field, fields, resolve, Expr, Lang, Resolved};
use crate::drivers::DbKind;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, PartialOrd, Ord)]
#[serde(rename_all = "camelCase")]
pub enum Framework {
    Env,
    Prisma,
    Drizzle,
    Supabase,
    Knex,
    Django,
    Rails,
    Sqlite,
}

/// A value in a config file.
#[derive(Clone, PartialEq)]
pub enum Val {
    Lit(String),
    Env { name: String, default: Option<String> },
    /// Written in a way we don't read; the line to look at.
    Unknown { line: u32 },
}

/// Literal values may be passwords (or URLs holding one): `Debug` shows only their length,
/// so a debug print of a [`Hit`] never shows a secret.
impl std::fmt::Debug for Val {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Val::Lit(s) => write!(f, "Lit(<{} chars>)", s.chars().count()),
            Val::Env { name, default } => f
                .debug_struct("Env")
                .field("name", name)
                .field("default", &default.as_ref().map(|d| format!("<{} chars>", d.chars().count())))
                .finish(),
            Val::Unknown { line } => f.debug_struct("Unknown").field("line", line).finish(),
        }
    }
}

impl Val {
    fn from_resolved(r: Resolved, line: u32) -> Self {
        match r {
            Resolved::Lit(s) => Val::Lit(s),
            Resolved::Env { name, default } => Val::Env { name, default },
            Resolved::Unknown => Val::Unknown { line },
        }
    }
}

/// One database a config file describes.
#[derive(Debug, Clone)]
pub struct Hit {
    pub framework: Framework,
    pub file: PathBuf,
    pub line: u32,
    /// `datasource db`, `development`, `default`…
    pub section: Option<String>,
    pub kind: Option<DbKind>,
    /// A database type the app does not support (`sqlserver`, `turso`, `mssql`…).
    pub unsupported: Option<String>,
    /// CockroachDB (connected as PostgreSQL).
    pub cockroach: bool,
    pub url: Option<Val>,
    /// Prisma `directUrl`.
    pub direct_url: Option<Val>,
    /// host, port, user, password, database, filename, sslmode.
    pub fields: BTreeMap<&'static str, Val>,
    /// Where relative SQLite paths start.
    pub base_dir: PathBuf,
    /// Supabase local: the documented default credentials.
    pub local_default: bool,
}

impl Hit {
    fn new(framework: Framework, file: &Path, line: u32) -> Self {
        Hit {
            framework,
            file: file.to_owned(),
            line,
            section: None,
            kind: None,
            unsupported: None,
            cockroach: false,
            url: None,
            direct_url: None,
            fields: BTreeMap::new(),
            base_dir: file.parent().map(Path::to_owned).unwrap_or_default(),
            local_default: false,
        }
    }
}

/// 1-based line number of the `i`-th line.
fn line_of(i: usize) -> u32 {
    u32::try_from(i).unwrap_or(u32::MAX).saturating_add(1)
}

fn kind_from_name(name: &str) -> (Option<DbKind>, Option<String>, bool) {
    let n = name.to_ascii_lowercase();
    let n = n.trim();
    let kind = match n {
        "postgresql" | "postgres" | "pg" | "pgsql" | "postgis" | "pg-native" | "pglite" => DbKind::Postgres,
        "cockroachdb" | "cockroach" => return (Some(DbKind::Postgres), None, true),
        "mysql" | "mysql2" | "mariadb" | "trilogy" | "planetscale" => DbKind::Mysql,
        "sqlite" | "sqlite3" | "better-sqlite3" | "better-sqlite" => DbKind::Sqlite,
        "mongodb" | "mongo" => DbKind::Mongodb,
        "redis" => DbKind::Redis,
        "" => return (None, None, false),
        other => return (None, Some(other.to_owned()), false),
    };
    (Some(kind), None, false)
}

// ---------------------------------------------------------------------------------------
// Prisma
// ---------------------------------------------------------------------------------------

/// `datasource db { provider = "postgresql" url = env("DATABASE_URL") directUrl = env("DIRECT_URL") }`.
pub fn prisma(file: &Path, text: &str, budget: &Budget) -> Vec<Hit> {
    let mut out = Vec::new();
    let mut cur: Option<Hit> = None;
    for (i, raw) in text.lines().enumerate() {
        if !budget.ok() {
            break;
        }
        let line_no = line_of(i);
        let line = raw.split("//").next().unwrap_or("").trim();
        if cur.is_none() {
            let mut words = line.split_whitespace();
            if words.next() == Some("datasource") {
                let name = words.next().unwrap_or("db").trim_end_matches('{').to_owned();
                let mut h = Hit::new(Framework::Prisma, file, line_no);
                h.section = Some(name);
                cur = Some(h);
            }
            continue;
        }
        if line.starts_with('}') {
            out.extend(cur.take());
            continue;
        }
        let Some((key, value)) = line.split_once('=') else { continue };
        let key = key.trim();
        let value = value.trim();
        let Some(h) = cur.as_mut() else { continue };
        let val = prisma_value(value, line_no);
        match key {
            "provider" => {
                if let Val::Lit(p) = &val {
                    let (k, u, c) = kind_from_name(p);
                    h.kind = k;
                    h.unsupported = u;
                    h.cockroach = c;
                }
            }
            "url" => h.url = Some(val),
            "directUrl" => h.direct_url = Some(val),
            _ => {}
        }
    }
    out
}

fn prisma_value(v: &str, line: u32) -> Val {
    let v = v.trim();
    if let Some(s) = v.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
        return Val::Lit(s.to_owned());
    }
    if let Some(inner) = v.strip_prefix("env(").and_then(|s| s.strip_suffix(')')) {
        let name = inner.trim().trim_matches('"');
        if !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            return Val::Env { name: name.to_owned(), default: None };
        }
    }
    Val::Unknown { line }
}

// ---------------------------------------------------------------------------------------
// Drizzle
// ---------------------------------------------------------------------------------------

pub fn drizzle(file: &Path, text: &str, budget: &Budget) -> Vec<Hit> {
    let mut objs = staticlit::objects_with_key(text, Lang::Js, "dialect", budget);
    if objs.is_empty() {
        objs = staticlit::objects_with_key(text, Lang::Js, "dbCredentials", budget);
    }
    let mut out = Vec::new();
    for o in objs {
        let mut h = Hit::new(Framework::Drizzle, file, o.line);
        if let Some((d, line)) = field(&o.expr, "dialect") {
            match resolve(d) {
                Resolved::Lit(name) => {
                    let (k, u, c) = kind_from_name(&name);
                    h.kind = k;
                    h.unsupported = u;
                    h.cockroach = c;
                }
                _ => h.fields.insert("dialect", Val::Unknown { line }).map_or((), |_| ()),
            }
        }
        if let Some((drv, _)) = field(&o.expr, "driver") {
            if let Resolved::Lit(d) = resolve(drv) {
                if matches!(d.as_str(), "turso" | "d1-http" | "expo" | "durable-sqlite") {
                    h.unsupported = Some(d);
                }
            }
        }
        match field(&o.expr, "dbCredentials") {
            Some((creds @ Expr::Obj(_), _)) => {
                credential_fields(&mut h, creds, &[
                    ("url", "url"),
                    ("connectionString", "url"),
                    ("host", "host"),
                    ("port", "port"),
                    ("user", "user"),
                    ("password", "password"),
                    ("database", "database"),
                    ("ssl", "sslmode"),
                ]);
            }
            Some((e, line)) => h.url = Some(Val::from_resolved(resolve(e), line)),
            None => {}
        }
        out.push(h);
    }
    out
}

fn credential_fields(h: &mut Hit, obj: &Expr, map: &[(&str, &'static str)]) {
    for (k, v, line) in fields(obj) {
        let Some((_, target)) = map.iter().find(|(src, _)| src == k) else {
            if k == "..." {
                h.fields.insert("spread", Val::Unknown { line: *line });
            }
            continue;
        };
        let val = Val::from_resolved(resolve(v), *line);
        if *target == "url" {
            h.url = Some(val);
        } else {
            h.fields.insert(target, val);
        }
    }
}

// ---------------------------------------------------------------------------------------
// Supabase local development
// ---------------------------------------------------------------------------------------

/// `supabase/config.toml`, `[db] port` (default 54322): the local stack's database. Its
/// credentials are Supabase's documented defaults (`postgres` / `postgres`).
pub fn supabase_toml(file: &Path, text: &str, budget: &Budget) -> Vec<Hit> {
    let mut section = String::new();
    let mut port: Option<(String, u32)> = None;
    let mut db_line = 1;
    for (i, raw) in text.lines().enumerate() {
        if !budget.ok() {
            break;
        }
        let line = raw.split('#').next().unwrap_or("").trim();
        if let Some(s) = line.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
            section = s.trim().to_owned();
            if section == "db" {
                db_line = line_of(i);
            }
            continue;
        }
        if section == "db" {
            if let Some((k, v)) = line.split_once('=') {
                if k.trim() == "port" {
                    port = Some((v.trim().to_owned(), line_of(i)));
                }
            }
        }
    }
    let mut h = Hit::new(Framework::Supabase, file, db_line);
    h.section = Some("db".into());
    h.kind = Some(DbKind::Postgres);
    h.local_default = true;
    h.fields.insert("host", Val::Lit("127.0.0.1".into()));
    match port {
        Some((p, line)) => {
            h.fields.insert("port", if p.parse::<u16>().is_ok() { Val::Lit(p) } else { Val::Unknown { line } });
        }
        None => {
            h.fields.insert("port", Val::Lit("54322".into()));
        }
    }
    h.fields.insert("user", Val::Lit("postgres".into()));
    h.fields.insert("password", Val::Lit("postgres".into()));
    h.fields.insert("database", Val::Lit("postgres".into()));
    // The project folder is the one that holds `supabase/`.
    h.base_dir = file.parent().and_then(Path::parent).map(Path::to_owned).unwrap_or_default();
    vec![h]
}

// ---------------------------------------------------------------------------------------
// Knex
// ---------------------------------------------------------------------------------------

pub fn knex(file: &Path, text: &str, budget: &Budget) -> Vec<Hit> {
    let mut out = Vec::new();
    for o in staticlit::objects_with_key(text, Lang::Js, "client", budget) {
        let mut h = Hit::new(Framework::Knex, file, o.line);
        h.section = o.label.clone();
        if let Some((c, line)) = field(&o.expr, "client") {
            match resolve(c) {
                Resolved::Lit(name) => {
                    let (k, u, cr) = kind_from_name(&name);
                    h.kind = k;
                    h.unsupported = u;
                    h.cockroach = cr;
                }
                _ => {
                    h.fields.insert("client", Val::Unknown { line });
                }
            }
        }
        match field(&o.expr, "connection") {
            Some((conn @ Expr::Obj(_), _)) => {
                credential_fields(&mut h, conn, &[
                    ("connectionString", "url"),
                    ("host", "host"),
                    ("port", "port"),
                    ("user", "user"),
                    ("password", "password"),
                    ("database", "database"),
                    ("filename", "filename"),
                    ("ssl", "sslmode"),
                ]);
            }
            Some((e, line)) => h.url = Some(Val::from_resolved(resolve(e), line)),
            None => {}
        }
        out.push(h);
    }
    out
}

// ---------------------------------------------------------------------------------------
// Django
// ---------------------------------------------------------------------------------------

/// `DATABASES = {…}` in a settings module. `section_hint`: the settings file's own name
/// (`production.py` → production) when it is in a `settings/` package.
pub fn django(file: &Path, text: &str, project_root: &Path, budget: &Budget) -> Vec<Hit> {
    let Some(d) = staticlit::expr_after(text, Lang::Python, &["DATABASES", "="], budget) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let Expr::Obj(aliases) = &d.expr else {
        let mut h = Hit::new(Framework::Django, file, d.line);
        h.url = Some(Val::Unknown { line: d.line });
        return vec![h];
    };
    for (alias, v, line) in aliases {
        let mut h = Hit::new(Framework::Django, file, *line);
        h.section = Some(alias.clone());
        h.base_dir = project_root.to_owned();
        match v {
            Expr::Obj(_) => {
                if let Some((e, l)) = field(v, "ENGINE") {
                    match resolve(e) {
                        Resolved::Lit(engine) => {
                            let last = engine.rsplit('.').next().unwrap_or("");
                            let name = match last {
                                "postgresql" | "postgresql_psycopg2" | "postgis" => "postgresql",
                                "mysql" => "mysql",
                                "sqlite3" | "spatialite" => "sqlite",
                                _ if engine.contains("mongodb") || engine.contains("djongo") => "mongodb",
                                _ if engine.contains("cockroach") => "cockroachdb",
                                other => other,
                            };
                            let (k, u, c) = kind_from_name(name);
                            h.kind = k;
                            h.unsupported = u;
                            h.cockroach = c;
                        }
                        _ => {
                            h.fields.insert("engine", Val::Unknown { line: l });
                        }
                    }
                }
                for (src, dst) in [("NAME", "database"), ("USER", "user"), ("PASSWORD", "password"), ("HOST", "host"), ("PORT", "port")] {
                    if let Some((e, l)) = field(v, src) {
                        let val = Val::from_resolved(resolve(e), l);
                        h.fields.insert(dst, val);
                    }
                }
                if let Some((opts, _)) = field(v, "OPTIONS") {
                    if let Some((m, l)) = field(opts, "sslmode") {
                        h.fields.insert("sslmode", Val::from_resolved(resolve(m), l));
                    }
                }
                if h.kind == Some(DbKind::Sqlite) {
                    if let Some(v) = h.fields.remove("database") {
                        h.fields.insert("filename", v);
                    }
                }
            }
            Expr::Call(callee, args) => {
                let name = match &**callee {
                    Expr::Path(p) => p.join("."),
                    _ => String::new(),
                };
                let kw = |k: &str| args.iter().find(|(n, _)| n.as_deref() == Some(k)).map(|(_, e)| e);
                match name.as_str() {
                    // dj_database_url.config(default=…, env="X"); env.db("X", default=…).
                    "dj_database_url.config" | "env.db" | "env.db_url" | "environ.Env.db" => {
                        let var = if name == "dj_database_url.config" {
                            kw("env").and_then(lit)
                        } else {
                            args.first().filter(|(n, _)| n.is_none()).and_then(|(_, e)| lit(e))
                        }
                        .unwrap_or_else(|| "DATABASE_URL".to_owned());
                        let default = kw("default").and_then(lit);
                        h.url = Some(Val::Env { name: var, default });
                    }
                    "dj_database_url.parse" => {
                        h.url = Some(match args.first() {
                            Some((_, e)) => Val::from_resolved(resolve(e), *line),
                            None => Val::Unknown { line: *line },
                        });
                    }
                    _ => h.url = Some(Val::Unknown { line: *line }),
                }
            }
            _ => h.url = Some(Val::Unknown { line: *line }),
        }
        out.push(h);
    }
    out
}

fn lit(e: &Expr) -> Option<String> {
    match resolve(e) {
        Resolved::Lit(s) => Some(s),
        _ => None,
    }
}

// ---------------------------------------------------------------------------------------
// Rails
// ---------------------------------------------------------------------------------------

/// A tiny YAML subset: nested maps of scalars, `&anchor`, `*alias` and the `<<: *anchor`
/// merge Rails uses. Enough for `config/database.yml`. An alias shares the anchored node
/// ([`Rc`]) instead of copying it, and the nodes made (merged entries included) are counted:
/// past [`MAX_YAML_NODES`] the file is not read (a “YAML bomb” of nested aliases).
#[derive(Debug, Clone)]
enum Y {
    Scalar(String, u32),
    Map(Rc<Vec<(String, Y)>>, u32),
}

/// Nodes one `database.yml` may make.
pub const MAX_YAML_NODES: usize = 100_000;

/// The parsed document, or None when it was over the limits.
fn yaml(text: &str, budget: &Budget) -> Option<Y> {
    // (indent, key, value-or-None, line)
    let mut items: Vec<(usize, String, Option<String>, u32)> = Vec::new();
    for (i, raw) in text.lines().enumerate() {
        if !budget.ok() {
            return None;
        }
        let t = raw.trim_end();
        let content = t.trim_start();
        if content.is_empty() || content.starts_with('#') || content == "---" {
            continue;
        }
        let indent = t.len() - content.len();
        // Strip a trailing comment outside ERB / quotes (good enough).
        let content = match content.split_once(" #") {
            Some((head, _)) if !head.contains("<%") || head.contains("%>") => head,
            _ => content,
        };
        let Some((key, rest)) = split_key(content) else { continue };
        let key = key.trim().trim_matches('"').trim_matches('\'').to_owned();
        let rest = rest.trim();
        items.push((indent, key, (!rest.is_empty()).then(|| rest.to_owned()), line_of(i)));
    }
    let mut anchors: BTreeMap<String, Y> = BTreeMap::new();
    let mut pos = 0;
    let mut nodes = 0usize;
    let children = yaml_block(&items, &mut pos, 0, &mut anchors, &mut nodes, budget)?;
    Some(Y::Map(Rc::new(children), 1))
}

/// `key: rest` at the first colon outside quotes that ends the line or is followed by a space.
fn split_key(s: &str) -> Option<(&str, &str)> {
    let mut in_q: Option<char> = None;
    let mut it = s.char_indices().peekable();
    while let Some((i, c)) = it.next() {
        match in_q {
            Some(q) if c == q => in_q = None,
            Some(_) => {}
            None if c == '"' || c == '\'' => in_q = Some(c),
            None if c == ':' && it.peek().is_none_or(|(_, n)| *n == ' ') => {
                let (key, rest) = s.split_at(i);
                return Some((key, rest.get(1..).unwrap_or("")));
            }
            None => {}
        }
    }
    None
}

fn yaml_block(
    items: &[(usize, String, Option<String>, u32)],
    pos: &mut usize,
    min_indent: usize,
    anchors: &mut BTreeMap<String, Y>,
    nodes: &mut usize,
    budget: &Budget,
) -> Option<Vec<(String, Y)>> {
    let mut out: Vec<(String, Y)> = Vec::new();
    let Some(first) = items.get(*pos) else { return Some(out) };
    let indent = first.0;
    if indent < min_indent {
        return Some(out);
    }
    while let Some((ind, key, val, line)) = items.get(*pos).cloned() {
        if !budget.ok() {
            return None;
        }
        if ind < indent {
            break;
        }
        if ind > indent {
            *pos += 1;
            continue;
        }
        *pos += 1;
        *nodes += 1;
        if *nodes > MAX_YAML_NODES {
            return None;
        }
        let (anchor, scalar) = match val.as_deref().and_then(|v| v.strip_prefix('&')) {
            Some(v) => {
                let (a, rest) = v.split_once(' ').unwrap_or((v, ""));
                let rest = rest.trim();
                (Some(a.to_owned()), (!rest.is_empty()).then(|| rest.to_owned()))
            }
            None => (None, val.clone()),
        };
        let alias = scalar.as_deref().and_then(|s| s.strip_prefix('*'));
        let node = match (alias, scalar.as_deref()) {
            (Some(a), _) if key == "<<" => {
                // The merge: the anchored map's entries, unless the block sets them itself.
                if let Some(Y::Map(m, _)) = anchors.get(a) {
                    *nodes += m.len();
                    if *nodes > MAX_YAML_NODES {
                        return None;
                    }
                    for (k, v) in m.iter() {
                        if !out.iter().any(|(ok, _)| ok == k) {
                            out.push((k.clone(), v.clone()));
                        }
                    }
                }
                continue;
            }
            (Some(a), _) => anchors.get(a).cloned().unwrap_or(Y::Scalar(String::new(), line)),
            (None, Some(s)) => Y::Scalar(unquote_yaml(s), line),
            (None, None) => Y::Map(Rc::new(yaml_block(items, pos, ind + 1, anchors, nodes, budget)?), line),
        };
        if let Some(a) = anchor {
            anchors.insert(a, node.clone());
        }
        // Later keys win (after a merge).
        out.retain(|(k, _)| *k != key);
        out.push((key, node));
    }
    Some(out)
}

fn unquote_yaml(s: &str) -> String {
    let s = s.trim();
    for q in ['"', '\''] {
        if let Some(inner) = s.strip_prefix(q).and_then(|x| x.strip_suffix(q)) {
            return inner.to_owned();
        }
    }
    s.to_owned()
}

/// `<%= ENV['X'] %>`, `<%= ENV.fetch("X") { "d" } %>`, `<%= ENV.fetch('X', 'd') %>`,
/// `<%= ENV['X'] || 'd' %>`; plain text as a literal; anything else unknown.
/// A quoted string at the start of `s`: its text and what follows it.
fn quoted(s: &str) -> Option<(String, &str)> {
    let s2 = s.trim_start();
    let q = s2.chars().next().filter(|c| *c == '"' || *c == '\'')?;
    let body = s2.get(1..)?;
    let (text, rest) = body.split_once(q)?;
    Some((text.to_owned(), rest))
}

fn erb_value(s: &str, line: u32) -> Val {
    let t = s.trim();
    if !t.contains("<%") {
        return Val::Lit(t.to_owned());
    }
    let Some(inner) = t.strip_prefix("<%=").and_then(|x| x.strip_suffix("%>")) else {
        return Val::Unknown { line };
    };
    let inner = inner.trim();
    let (name, rest) = if let Some(r) = inner.strip_prefix("ENV[") {
        let Some((n, after)) = quoted(r) else { return Val::Unknown { line } };
        let Some(after) = after.trim_start().strip_prefix(']') else { return Val::Unknown { line } };
        (n, after.trim().to_owned())
    } else if let Some(r) = inner.strip_prefix("ENV.fetch(") {
        let Some((n, after)) = quoted(r) else { return Val::Unknown { line } };
        let after = after.trim_start();
        if let Some(a) = after.strip_prefix(',') {
            let a = a.trim();
            let (d, rest) = match quoted(a) {
                Some((d, rest)) => (Some(d), rest.trim().to_owned()),
                None if a.starts_with("nil") => (None, a.get(3..).unwrap_or("").trim().to_owned()),
                None => {
                    let len = a.find(|c: char| !c.is_ascii_digit()).unwrap_or(a.len());
                    let (digits, rest) = a.split_at(len);
                    if digits.is_empty() {
                        return Val::Unknown { line };
                    }
                    (Some(digits.to_owned()), rest.trim().to_owned())
                }
            };
            let rest = rest.strip_prefix(')').map(str::trim).unwrap_or("?");
            if !rest.is_empty() {
                return Val::Unknown { line };
            }
            return Val::Env { name: n, default: d };
        }
        let Some(after) = after.strip_prefix(')') else { return Val::Unknown { line } };
        (n, after.trim().to_owned())
    } else {
        return Val::Unknown { line };
    };
    if rest.is_empty() {
        return Val::Env { name, default: None };
    }
    // `{ "d" }` block or `|| "d"`.
    let d = rest
        .strip_prefix('{')
        .and_then(|x| x.strip_suffix('}'))
        .or_else(|| rest.strip_prefix("||"))
        .map(str::trim)
        .and_then(|x| quoted(x).filter(|(_, after)| after.is_empty()).map(|(d, _)| d).or_else(|| x.parse::<u32>().ok().map(|n| n.to_string())));
    match d {
        Some(d) => Val::Env { name, default: Some(d) },
        None => Val::Unknown { line },
    }
}

// ---------------------------------------------------------------------------------------
// Docker Compose
// ---------------------------------------------------------------------------------------

/// The host names a Compose file gives its services: the keys
/// under the top-level `services:`, and each service's `container_name`, `hostname` and
/// network `aliases` (block or flow lists). Only these dotless names count as services on
/// this computer. Lines read count against the same node limit as `database.yml`, and the
/// budget (steps, cancel) applies. None when a limit stopped it: no names, so nothing is
/// taken for local.
pub fn compose_hosts(text: &str, budget: &Budget) -> Option<Vec<String>> {
    // (indent, key) of the open keys above the current line.
    let mut path: Vec<(usize, String)> = Vec::new();
    let mut names: Vec<String> = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut add = |n: &str| {
        let n = unquote_yaml(n).trim().to_ascii_lowercase();
        if !n.is_empty() && !n.contains(['$', '{', ' ']) && seen.insert(n.clone()) {
            names.push(n);
        }
    };
    let flow = |v: &str, add: &mut dyn FnMut(&str)| {
        if let Some(inner) = v.trim().strip_prefix('[').and_then(|x| x.strip_suffix(']')) {
            for part in inner.split(',') {
                add(part);
            }
        }
    };
    for (i, raw) in text.lines().enumerate() {
        if !budget.ok() || i >= MAX_YAML_NODES {
            budget.give_up();
            return None;
        }
        let t = raw.trim_end();
        let content = t.trim_start();
        if content.is_empty() || content.starts_with('#') || content == "---" {
            continue;
        }
        let content = content.split_once(" #").map(|(h, _)| h.trim_end()).unwrap_or(content);
        let indent = t.len() - t.trim_start().len();
        if let Some(item) = content.strip_prefix("- ").or_else(|| (content == "-").then_some("")) {
            // A list item belongs to the nearest key above with a smaller indent.
            while path.last().is_some_and(|(ind, _)| *ind >= indent) {
                path.pop();
            }
            let keys: Vec<&str> = path.iter().map(|(_, k)| k.as_str()).collect();
            if let ["services", _, "networks", _, "aliases"] = keys.as_slice() {
                if split_key(item).is_none() {
                    add(item);
                }
            }
            continue;
        }
        let Some((key, rest)) = split_key(content) else { continue };
        let key = unquote_yaml(key);
        while path.last().is_some_and(|(ind, _)| *ind >= indent) {
            path.pop();
        }
        let keys: Vec<&str> = path.iter().map(|(_, k)| k.as_str()).collect();
        let rest = rest.trim();
        match keys.as_slice() {
            ["services"] => add(&key),
            ["services", _] if key == "container_name" || key == "hostname" => add(rest),
            ["services", _, "networks", _] if key == "aliases" => flow(rest, &mut add),
            _ => {}
        }
        // Only the top-level `services:` counts.
        if path.is_empty() && indent > 0 {
            continue;
        }
        path.push((indent, key));
    }
    Some(names)
}

/// One database of a Rails environment: its name (multi-database), keys, line.
type RailsConfig<'a> = (Option<String>, &'a [(String, Y)], u32);

pub fn rails(file: &Path, text: &str, project_root: &Path, budget: &Budget) -> Vec<Hit> {
    let Some(doc) = yaml(text, budget) else {
        // Over the limits (or stopped): one item saying the file wasn't read.
        let mut h = Hit::new(Framework::Rails, file, 1);
        h.url = Some(Val::Unknown { line: 1 });
        return vec![h];
    };
    let Y::Map(envs, _) = doc else { return Vec::new() };
    let mut out = Vec::new();
    for (env, node) in envs.iter() {
        let Y::Map(entries, line) = &node else { continue };
        // Rails 6 multi-database: `development: { primary: {…}, animals: {…} }`.
        let nested: Vec<&(String, Y)> = entries
            .iter()
            .filter(|(_, v)| matches!(v, Y::Map(m, _) if m.iter().any(|(k, _)| k == "adapter" || k == "url" || k == "database")))
            .collect();
        let configs: Vec<RailsConfig> = if !nested.is_empty() && !entries.iter().any(|(k, _)| k == "adapter") {
            nested
                .into_iter()
                .filter_map(|(k, v)| match v {
                    Y::Map(m, l) => Some((Some(k.clone()), m.as_slice(), *l)),
                    _ => None,
                })
                .collect()
        } else {
            vec![(None, entries.as_slice(), *line)]
        };
        for (sub, map, line) in configs {
            // Skip anchors-only blocks like `default: &default` (no database / url).
            if env == "default" && sub.is_none() {
                continue;
            }
            let mut h = Hit::new(Framework::Rails, file, line);
            h.section = Some(match &sub {
                Some(s) => format!("{env}.{s}"),
                None => env.clone(),
            });
            h.base_dir = project_root.to_owned();
            for (k, v) in map {
                let Y::Scalar(s, l) = v else { continue };
                let val = erb_value(s, *l);
                match k.as_str() {
                    "adapter" => match &val {
                        Val::Lit(a) => {
                            let (kk, u, c) = kind_from_name(a);
                            h.kind = kk;
                            h.unsupported = u;
                            h.cockroach = c;
                        }
                        _ => {
                            h.fields.insert("adapter", Val::Unknown { line: *l });
                        }
                    },
                    "url" => h.url = Some(val),
                    "host" => drop(h.fields.insert("host", val)),
                    "port" => drop(h.fields.insert("port", val)),
                    "username" => drop(h.fields.insert("user", val)),
                    "password" => drop(h.fields.insert("password", val)),
                    "database" => drop(h.fields.insert("database", val)),
                    "sslmode" => drop(h.fields.insert("sslmode", val)),
                    "socket" => drop(h.fields.insert("host", val)),
                    _ => {}
                }
            }
            if h.kind == Some(DbKind::Sqlite) {
                if let Some(v) = h.fields.remove("database") {
                    h.fields.insert("filename", v);
                }
            }
            if h.kind.is_none() && h.unsupported.is_none() && h.url.is_none() && h.fields.is_empty() {
                continue;
            }
            out.push(h);
        }
    }
    out
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::string_slice, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn prisma_datasource() {
        let src = "generator client {\n provider = \"prisma-client-js\"\n}\n\ndatasource db {\n  provider  = \"postgresql\" // comment\n  url       = env(\"DATABASE_URL\")\n  directUrl = env(\"DIRECT_URL\")\n}\n";
        let h = prisma(Path::new("/p/prisma/schema.prisma"), src, &Budget::standalone());
        assert_eq!(h.len(), 1);
        assert_eq!(h[0].kind, Some(DbKind::Postgres));
        assert_eq!(h[0].url, Some(Val::Env { name: "DATABASE_URL".into(), default: None }));
        assert_eq!(h[0].direct_url, Some(Val::Env { name: "DIRECT_URL".into(), default: None }));
        let h = prisma(Path::new("/p/schema.prisma"), "datasource db {\n provider = \"sqlserver\"\n url = env(\"X\")\n}", &Budget::standalone());
        assert_eq!(h[0].unsupported.as_deref(), Some("sqlserver"));
        let h = prisma(Path::new("/p/schema.prisma"), "datasource db {\n provider = \"sqlite\"\n url = \"file:./dev.db\"\n}", &Budget::standalone());
        assert_eq!(h[0].url, Some(Val::Lit("file:./dev.db".into())));
    }

    #[test]
    fn knex_envs() {
        let src = "module.exports = {\n  development: {\n    client: 'pg',\n    connection: { host: '127.0.0.1', user: 'app', password: process.env.DB_PASSWORD, database: 'app_dev' },\n  },\n  production: {\n    client: 'postgresql',\n    connection: process.env.DATABASE_URL,\n  },\n  test: { client: 'sqlite3', connection: { filename: './test.sqlite3' } },\n};\n";
        let h = knex(Path::new("/p/knexfile.js"), src, &Budget::standalone());
        assert_eq!(h.len(), 3);
        assert_eq!(h[0].section.as_deref(), Some("development"));
        assert_eq!(h[0].fields["host"], Val::Lit("127.0.0.1".into()));
        assert_eq!(h[0].fields["password"], Val::Env { name: "DB_PASSWORD".into(), default: None });
        assert_eq!(h[1].url, Some(Val::Env { name: "DATABASE_URL".into(), default: None }));
        assert_eq!(h[2].kind, Some(DbKind::Sqlite));
        assert_eq!(h[2].fields["filename"], Val::Lit("./test.sqlite3".into()));
    }

    #[test]
    fn rails_yaml() {
        let src = "default: &default\n  adapter: postgresql\n  encoding: unicode\n  pool: <%= ENV.fetch(\"RAILS_MAX_THREADS\") { 5 } %>\n  host: <%= ENV.fetch(\"DB_HOST\") { \"localhost\" } %>\n\ndevelopment:\n  <<: *default\n  database: shop_development\n\ntest:\n  <<: *default\n  database: shop_test\n\nproduction:\n  <<: *default\n  url: <%= ENV['DATABASE_URL'] %>\n  password: <%= Rails.application.credentials.db_password %>\n";
        let h = rails(Path::new("/p/config/database.yml"), src, Path::new("/p"), &Budget::standalone());
        let names: Vec<_> = h.iter().map(|x| x.section.clone().unwrap()).collect();
        assert_eq!(names, ["development", "test", "production"]);
        assert_eq!(h[0].kind, Some(DbKind::Postgres));
        assert_eq!(h[0].fields["host"], Val::Env { name: "DB_HOST".into(), default: Some("localhost".into()) });
        assert_eq!(h[0].fields["database"], Val::Lit("shop_development".into()));
        assert_eq!(h[2].url, Some(Val::Env { name: "DATABASE_URL".into(), default: None }));
        assert_eq!(h[2].fields["password"], Val::Unknown { line: 18 });
        assert_eq!(erb_value("<%= ENV.fetch('X', 'd') %>", 1), Val::Env { name: "X".into(), default: Some("d".into()) });
        assert_eq!(erb_value("<%= ENV['X'] || 'd' %>", 1), Val::Env { name: "X".into(), default: Some("d".into()) });
        assert_eq!(erb_value("app_<%= Rails.env %>", 4), Val::Unknown { line: 4 });
    }

    #[test]
    fn django_settings() {
        let src = "import dj_database_url\nDATABASES = {\n  'default': dj_database_url.config(default='postgres://u:p@localhost/app'),\n  'legacy': {'ENGINE': 'django.db.backends.sqlite3', 'NAME': BASE_DIR / 'db.sqlite3'},\n  'warehouse': {'ENGINE': 'mssql', 'NAME': 'x'},\n}\n";
        let h = django(Path::new("/p/app/settings.py"), src, Path::new("/p"), &Budget::standalone());
        assert_eq!(h.len(), 3);
        assert_eq!(h[0].url, Some(Val::Env { name: "DATABASE_URL".into(), default: Some("postgres://u:p@localhost/app".into()) }));
        assert_eq!(h[1].kind, Some(DbKind::Sqlite));
        assert_eq!(h[1].fields["filename"], Val::Lit("db.sqlite3".into()));
        assert_eq!(h[2].unsupported.as_deref(), Some("mssql"));
    }

    #[test]
    fn drizzle_and_supabase() {
        let h = drizzle(Path::new("/p/drizzle.config.ts"), "export default { dialect: 'turso', dbCredentials: { url: process.env.TURSO_URL } }", &Budget::standalone());
        assert_eq!(h[0].unsupported.as_deref(), Some("turso"));
        let h = supabase_toml(Path::new("/p/supabase/config.toml"), "project_id = \"x\"\n[api]\nport = 54321\n[db]\nport = 54329\nmajor_version = 15\n", &Budget::standalone());
        assert_eq!(h[0].fields["port"], Val::Lit("54329".into()));
        assert_eq!(h[0].base_dir, Path::new("/p"));
    }
}
