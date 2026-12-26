//! `.env` files, database lines only (1.11.0).
//!
//! A line is kept only when its variable name is on the allow-list below ([`is_db_var`]); every
//! other line is skipped while reading — its value is never copied, stored, logged or sent to
//! the UI. `${VAR}` / `$VAR` references are expanded only between allow-listed variables; a
//! reference to any other variable leaves the value marked as partly unresolved.
//!
//! The same list is in `docs/providers.md` (“Which `.env` variables are read”).

// Input comes from project files and pasted text: no panics on any input.
#![deny(clippy::indexing_slicing, clippy::string_slice, clippy::unwrap_used, clippy::expect_used)]

use std::collections::HashMap;

use zeroize::Zeroizing;

use super::budget::Budget;

/// Names read exactly as written.
pub const EXACT: &[&str] = &[
    // Generic / Prisma / Drizzle / Laravel / Rails.
    "DATABASE_URL",
    "DIRECT_URL",
    "DIRECT_DATABASE_URL",
    "SHADOW_DATABASE_URL",
    "DATABASE_URL_UNPOOLED",
    "DATABASE_PUBLIC_URL",
    "DATABASE_PRIVATE_URL",
    "DATABASE_HOST",
    "DATABASE_PORT",
    "DATABASE_USER",
    "DATABASE_USERNAME",
    "DATABASE_PASSWORD",
    "DATABASE_NAME",
    "DATABASE_SSLMODE",
    "DB_URL",
    "DB_CONNECTION",
    "DB_HOST",
    "DB_PORT",
    "DB_USER",
    "DB_USERNAME",
    "DB_PASSWORD",
    "DB_PASS",
    "DB_NAME",
    "DB_DATABASE",
    "DB_SSLMODE",
    "DB_DIALECT",
    "DB_CLIENT",
    "DB_ENGINE",
    "DB_FILE",
    "DB_PATH",
    "SQLITE_PATH",
    "SQLITE_FILE",
    "SQLITE_DB",
    // libpq.
    "PGHOST",
    "PGHOSTADDR",
    "PGPORT",
    "PGUSER",
    "PGPASSWORD",
    "PGDATABASE",
    "PGSSLMODE",
    // MongoDB.
    "MONGODB_URI",
    "MONGODB_URL",
    "MONGO_URI",
    "MONGO_URL",
    "MONGO_PUBLIC_URL",
    "MONGODB_DB",
    "MONGODB_DATABASE",
    "MONGO_DB",
    // Redis / Vercel KV / Upstash.
    "REDIS_URL",
    "REDIS_TLS_URL",
    "REDIS_PUBLIC_URL",
    "REDIS_PRIVATE_URL",
    "REDIS_HOST",
    "REDIS_PORT",
    "REDIS_USER",
    "REDIS_USERNAME",
    "REDIS_PASSWORD",
    "REDIS_DB",
    "KV_URL",
    "UPSTASH_REDIS_URL",
    // Supabase (the project URL tells which project the app uses).
    "SUPABASE_URL",
    "NEXT_PUBLIC_SUPABASE_URL",
    "VITE_SUPABASE_URL",
    "SUPABASE_DB_URL",
    "SUPABASE_DB_PASSWORD",
    "SUPABASE_DATABASE_URL",
    // Vercel Postgres / Neon integration.
    "POSTGRES_URL",
    "POSTGRES_PRISMA_URL",
    "POSTGRES_URL_NON_POOLING",
    "POSTGRES_URL_NO_SSL",
    "POSTGRES_HOST",
    "POSTGRES_PORT",
    "POSTGRES_USER",
    "POSTGRES_PASSWORD",
    "POSTGRES_DATABASE",
    "POSTGRES_DB",
    "NEON_DATABASE_URL",
    "PGHOST_UNPOOLED",
    // MySQL / PlanetScale / Railway.
    "MYSQL_URL",
    "MYSQL_PUBLIC_URL",
    "MYSQL_PRIVATE_URL",
    "MYSQL_HOST",
    "MYSQL_PORT",
    "MYSQL_USER",
    "MYSQL_PASSWORD",
    "MYSQL_DATABASE",
    "MYSQL_ROOT_PASSWORD",
    "MYSQLHOST",
    "MYSQLPORT",
    "MYSQLUSER",
    "MYSQLPASSWORD",
    "MYSQLDATABASE",
    "PLANETSCALE_DATABASE_URL",
];

/// Name shapes: `*_DATABASE_URL`, `*_DB_URL`, and the families `POSTGRES_*`, `MYSQL_*`,
/// `MONGODB_*`, `MONGO_*`, `REDIS_*` (REST API tokens excluded: they are not database
/// credentials).
pub fn is_db_var(name: &str) -> bool {
    if EXACT.contains(&name) {
        return true;
    }
    if !name
        .chars()
        .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
    {
        return false;
    }
    if name.contains("REST") || name.contains("TOKEN") || name.contains("API_KEY") {
        return false;
    }
    name.ends_with("_DATABASE_URL")
        || name.ends_with("_DB_URL")
        || name.starts_with("POSTGRES_")
        || name.starts_with("MYSQL_")
        || name.starts_with("MONGODB_")
        || name.starts_with("MONGO_")
        || name.starts_with("REDIS_")
}

/// One expanded value may be at most this long; longer ones are marked partly unreadable.
pub const MAX_VALUE_BYTES: usize = 8 * 1024;
/// All expansions of one file together may produce at most this much text.
pub const MAX_FILE_EXPANSION: usize = 1024 * 1024;

/// One kept variable.
pub struct EnvVar {
    pub name: String,
    pub value: Zeroizing<String>,
    pub line: u32,
    /// Referenced variables that were not allow-listed or not defined (names only).
    pub unresolved: Vec<String>,
    /// The value was written with `${…}` references (resolved or not).
    pub interpolated: bool,
    /// Expanding the references went over [`MAX_VALUE_BYTES`] / [`MAX_FILE_EXPANSION`] (or
    /// referred to a value that did): the value is not usable.
    pub too_long: bool,
}

impl std::fmt::Debug for EnvVar {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EnvVar")
            .field("name", &self.name)
            .field("line", &self.line)
            .field("unresolved", &self.unresolved)
            .field("too_long", &self.too_long)
            .finish()
    }
}

/// Lines of the file that could not be read (unterminated quote…), allow-listed names only.
#[derive(Debug, Clone)]
pub struct EnvProblem {
    pub name: String,
    pub line: u32,
}

#[derive(Debug, Default)]
pub struct EnvFile {
    pub vars: Vec<EnvVar>,
    pub problems: Vec<EnvProblem>,
    /// The parse stopped early (cancelled, a limit): the file wasn't read through.
    pub gave_up: bool,
    /// It stopped on the wall-clock fallback (may pass on a retry).
    pub timed_out: bool,
}

impl EnvFile {
    pub fn get(&self, name: &str) -> Option<&EnvVar> {
        self.vars.iter().rev().find(|v| v.name == name)
    }
}

/// Reads the allow-listed variables of a `.env` file. `outer`: variables already known
/// (allow-listed, from files loaded before), for `${VAR}` references.
pub fn parse(text: &str, outer: &HashMap<String, Zeroizing<String>>) -> EnvFile {
    parse_with(text, outer, &Budget::standalone())
}

/// [`parse`] under a work budget (the scan's cancel flag and per-file time limit).
pub fn parse_with(text: &str, outer: &HashMap<String, Zeroizing<String>>, budget: &Budget) -> EnvFile {
    let mut out = EnvFile::default();
    let mut room = MAX_FILE_EXPANSION;
    let mut lines = text.lines().enumerate().peekable();
    while let Some((idx, raw)) = lines.next() {
        if !budget.ok() {
            out.gave_up = true;
            break;
        }
        let line_no = u32::try_from(idx).unwrap_or(u32::MAX).saturating_add(1);
        let line = raw.trim_start();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line = line.strip_prefix("export ").unwrap_or(line).trim_start();
        let Some((name, after)) = line.split_once('=') else { continue };
        let name = name.trim();
        let keep = is_db_var(name);
        let after_t = after.trim_start();
        // A double- or single-quoted value may continue over several lines.
        let mut chars = after_t.chars();
        let quote = chars.next().filter(|c| *c == '"' || *c == '\'' || *c == '`');
        if let Some(q) = quote {
            let body = chars.as_str();
            let mut collected: Option<Zeroizing<String>> = keep.then(|| Zeroizing::new(String::new()));
            let mut closed = find_close(body, q).map(|(head, _)| {
                if let Some(c) = collected.as_mut() {
                    c.push_str(head);
                }
            });
            if closed.is_none() {
                if let Some(c) = collected.as_mut() {
                    c.push_str(body);
                }
                for (_, next) in lines.by_ref() {
                    if !budget.ok() {
                        break;
                    }
                    if let Some(c) = collected.as_mut() {
                        c.push('\n');
                    }
                    if let Some((head, _)) = find_close(next, q) {
                        if let Some(c) = collected.as_mut() {
                            c.push_str(head);
                        }
                        closed = Some(());
                        break;
                    }
                    if let Some(c) = collected.as_mut() {
                        c.push_str(next);
                    }
                }
            }
            if !keep {
                continue;
            }
            if closed.is_none() {
                out.problems.push(EnvProblem {
                    name: name.to_owned(),
                    line: line_no,
                });
                continue;
            }
            let raw_value = collected.unwrap_or_default();
            if q == '\'' {
                out.vars.push(EnvVar {
                    name: name.to_owned(),
                    value: raw_value,
                    line: line_no,
                    unresolved: Vec::new(),
                    interpolated: false,
                    too_long: false,
                });
            } else {
                let unescaped = Zeroizing::new(unescape_double(&raw_value));
                push_expanded(&mut out, outer, name, &unescaped, line_no, &mut room, budget);
            }
            continue;
        }
        if !keep {
            continue;
        }
        // Unquoted: up to ` #` comment, trimmed.
        let v = after_t.split(" #").next().unwrap_or("");
        let v = v.split("\t#").next().unwrap_or("");
        let v = Zeroizing::new(v.trim().to_owned());
        push_expanded(&mut out, outer, name, &v, line_no, &mut room, budget);
    }
    if budget.stopped().is_some() {
        out.gave_up = true;
    }
    out
}

/// The text before the closing quote, and the rest after it.
fn find_close(s: &str, q: char) -> Option<(&str, &str)> {
    let mut escaped = false;
    for (i, c) in s.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if c == '\\' && q != '\'' {
            escaped = true;
            continue;
        }
        if c == q {
            let (head, tail) = s.split_at(i);
            return Some((head, tail.get(c.len_utf8()..).unwrap_or("")));
        }
    }
    None
}

fn unescape_double(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some('n') => out.push('\n'),
                Some('t') => out.push('\t'),
                Some('r') => out.push('\r'),
                Some('$') => out.push_str("\\$"),
                Some(o) => out.push(o),
                None => out.push('\\'),
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// A referenced variable's value, for expansion.
enum Ref {
    Value(String),
    /// Defined, but its own expansion was too long.
    TooLong,
    Missing,
}

fn push_expanded(
    out: &mut EnvFile,
    outer: &HashMap<String, Zeroizing<String>>,
    name: &str,
    value: &str,
    line: u32,
    room: &mut usize,
    budget: &Budget,
) {
    let mut unresolved = Vec::new();
    let interpolated = value.contains('$');
    let limit = MAX_VALUE_BYTES.min(*room);
    let expanded = if interpolated {
        expand(value, &mut unresolved, limit, budget, |n| {
            if !is_db_var(n) {
                return Ref::Missing;
            }
            match out.get(n) {
                Some(v) if v.too_long => Ref::TooLong,
                Some(v) => Ref::Value(v.value.as_str().to_owned()),
                None => outer.get(n).map_or(Ref::Missing, |v| Ref::Value(v.as_str().to_owned())),
            }
        })
    } else if value.len() > MAX_VALUE_BYTES {
        None
    } else {
        Some(value.to_owned())
    };
    let (value, too_long) = match expanded {
        Some(v) => {
            if interpolated {
                *room = room.saturating_sub(v.len());
            }
            (v, false)
        }
        None => {
            if interpolated {
                // What was spent before the stop counts too: later values can't grow it again.
                *room = room.saturating_sub(limit);
            }
            (String::new(), true)
        }
    };
    out.vars.push(EnvVar {
        name: name.to_owned(),
        value: Zeroizing::new(value),
        line,
        unresolved,
        interpolated,
        too_long,
    });
}

/// `${VAR}`, `${VAR:-default}`, `$VAR`; `\$` is a literal dollar. None when the result would be
/// longer than `limit` bytes, refers to a value that was too long, or the budget ran out.
fn expand(value: &str, unresolved: &mut Vec<String>, limit: usize, budget: &Budget, lookup: impl Fn(&str) -> Ref) -> Option<String> {
    let mut out = Zeroizing::new(String::new());
    let mut rest = value;
    let note = |name: String, unresolved: &mut Vec<String>| {
        if !unresolved.contains(&name) {
            unresolved.push(name);
        }
    };
    while let Some(c) = rest.chars().next() {
        if !budget.ok() {
            return None;
        }
        let after = rest.get(c.len_utf8()..).unwrap_or("");
        if c == '\\' && after.starts_with('$') {
            out.push('$');
            rest = after.get(1..).unwrap_or("");
            continue;
        }
        if c == '$' {
            if let Some(braced) = after.strip_prefix('{') {
                if let Some((inner, tail)) = braced.split_once('}') {
                    let (name, default) = match inner.split_once(":-").or_else(|| inner.split_once('-')) {
                        Some((n, d)) => (n, Some(d)),
                        None => (inner, None),
                    };
                    match lookup(name) {
                        Ref::TooLong => return None,
                        Ref::Value(v) if !v.is_empty() => out.push_str(&v),
                        _ => match default {
                            Some(d) => out.push_str(d),
                            None => note(name.to_owned(), unresolved),
                        },
                    }
                    if out.len() > limit {
                        return None;
                    }
                    rest = tail;
                    continue;
                }
            } else {
                let len = after
                    .char_indices()
                    .find(|(_, ch)| !(ch.is_ascii_alphanumeric() || *ch == '_'))
                    .map_or(after.len(), |(i, _)| i);
                let (name, tail) = after.split_at(len);
                if name.starts_with(|ch: char| ch.is_ascii_alphabetic() || ch == '_') {
                    match lookup(name) {
                        Ref::TooLong => return None,
                        Ref::Value(v) => out.push_str(&v),
                        Ref::Missing => note(name.to_owned(), unresolved),
                    }
                    if out.len() > limit {
                        return None;
                    }
                    rest = tail;
                    continue;
                }
            }
        }
        out.push(c);
        if out.len() > limit {
            return None;
        }
        rest = after;
    }
    Some(std::mem::take(&mut *out))
}

/// What the file name says about the environment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileEnv {
    /// `.env`, `.env.local`: no environment in the name.
    Unnamed,
    Development,
    Production,
    Test,
    Staging,
    /// `.env.example`, `.env.sample`, `.env.template`, `.env.dist`: placeholders.
    Template,
}

/// Is this a `.env` file name we read, and what environment does it name?
pub fn file_env(name: &str) -> Option<FileEnv> {
    let lower = name.to_ascii_lowercase();
    if lower == ".env" || lower == ".env.local" {
        return Some(FileEnv::Unnamed);
    }
    let rest = lower.strip_prefix(".env.")?;
    let parts: Vec<&str> = rest.split('.').collect();
    let env = match parts.as_slice() {
        [e] | [e, "local"] => *e,
        _ => return None,
    };
    Some(match env {
        "development" | "dev" => FileEnv::Development,
        "production" | "prod" => FileEnv::Production,
        "test" | "testing" => FileEnv::Test,
        "staging" | "stage" | "preview" => FileEnv::Staging,
        "example" | "sample" | "template" | "dist" | "defaults" | "default" => FileEnv::Template,
        _ => return None,
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::string_slice, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn allow_list() {
        for n in ["DATABASE_URL", "DIRECT_URL", "STAGING_DATABASE_URL", "DB_PASSWORD", "POSTGRES_PRISMA_URL", "PGPASSWORD", "MONGODB_URI", "REDIS_URL", "KV_URL", "MYSQL_ROOT_PASSWORD", "SUPABASE_URL"] {
            assert!(is_db_var(n), "{n}");
        }
        for n in ["STRIPE_SECRET_KEY", "OPENAI_API_KEY", "NEXTAUTH_SECRET", "KV_REST_API_TOKEN", "UPSTASH_REDIS_REST_TOKEN", "REDIS_REST_TOKEN", "PGP_KEY", "SUPABASE_SERVICE_ROLE_KEY", "SUPABASE_ANON_KEY", "AWS_SECRET_ACCESS_KEY", "database_url"] {
            assert!(!is_db_var(n), "{n}");
        }
    }

    #[test]
    fn parse_lines_and_drop_others() {
        let text = "# c\nSTRIPE_SECRET_KEY=n111_canary_stripe\nexport DATABASE_URL=\"postgres://u:n111_pw@localhost:5432/app\" # comment\nDB_PASSWORD='n111 $literal'\nDB_HOST=localhost   # inline\nOPENAI_API_KEY=\"n111_canary_ai\nsecond line\"\nDB_USER=me\n";
        let f = parse(text, &HashMap::new());
        let names: Vec<&str> = f.vars.iter().map(|v| v.name.as_str()).collect();
        assert_eq!(names, ["DATABASE_URL", "DB_PASSWORD", "DB_HOST", "DB_USER"]);
        assert_eq!(f.get("DATABASE_URL").unwrap().value.as_str(), "postgres://u:n111_pw@localhost:5432/app");
        assert_eq!(f.get("DB_PASSWORD").unwrap().value.as_str(), "n111 $literal");
        assert_eq!(f.get("DB_HOST").unwrap().value.as_str(), "localhost");
        assert_eq!(f.get("DB_USER").unwrap().line, 8);
        // Nothing of the other lines is kept anywhere.
        let dump = format!("{f:?}");
        assert!(!dump.contains("canary"));
        assert!(!dump.contains("n111_pw"));
    }

    #[test]
    fn interpolation_only_between_allowed() {
        let text = "DB_PASSWORD=n111_pw\nSECRET=n111_canary_x\nDATABASE_URL=postgres://u:${DB_PASSWORD}@h/db\nOTHER_URL_DATABASE_URL=postgres://u:${SECRET}@h/db\nREDIS_URL=redis://${REDIS_HOST:-localhost}:6379\n";
        let f = parse(text, &HashMap::new());
        let d = f.get("DATABASE_URL").unwrap();
        assert_eq!(d.value.as_str(), "postgres://u:n111_pw@h/db");
        assert!(d.unresolved.is_empty());
        let o = f.get("OTHER_URL_DATABASE_URL").unwrap();
        assert_eq!(o.unresolved, ["SECRET"]);
        assert!(!o.value.contains("canary"));
        assert_eq!(f.get("REDIS_URL").unwrap().value.as_str(), "redis://localhost:6379");
        // From an earlier file.
        let mut outer = HashMap::new();
        outer.insert("DB_PASSWORD".to_owned(), Zeroizing::new("n111_outer".to_owned()));
        let f = parse("DATABASE_URL=postgres://u:$DB_PASSWORD@h/db\n", &outer);
        assert_eq!(f.get("DATABASE_URL").unwrap().value.as_str(), "postgres://u:n111_outer@h/db");
    }

    #[test]
    fn unterminated_quote() {
        let f = parse("DATABASE_URL=\"postgres://x\nDB_HOST=a\n", &HashMap::new());
        assert!(f.vars.is_empty());
        assert_eq!(f.problems[0].name, "DATABASE_URL");
    }

    #[test]
    fn file_names() {
        assert_eq!(file_env(".env"), Some(FileEnv::Unnamed));
        assert_eq!(file_env(".env.local"), Some(FileEnv::Unnamed));
        assert_eq!(file_env(".env.production.local"), Some(FileEnv::Production));
        assert_eq!(file_env(".env.development"), Some(FileEnv::Development));
        assert_eq!(file_env(".env.test"), Some(FileEnv::Test));
        assert_eq!(file_env(".env.example"), Some(FileEnv::Template));
        assert_eq!(file_env(".env.sample"), Some(FileEnv::Template));
        assert_eq!(file_env(".envrc"), None);
        assert_eq!(file_env(".env.vault"), None);
        assert_eq!(file_env("env"), None);
    }
}
