//! Connection strings of every supported database, as people paste them from a hosting
//! dashboard or find them in a project's `.env` (1.11.0).
//!
//! Recognised forms:
//! - URLs: `postgres://` / `postgresql://`, `mysql://` / `mariadb://`, `mongodb://` /
//!   `mongodb+srv://`, `redis://` / `rediss://`, `sqlite:` / `file:`;
//! - JDBC: `jdbc:postgresql://…`, `jdbc:mysql://…` (also `jdbc:mariadb://`);
//! - SQLAlchemy driver suffixes: `postgresql+psycopg2://`, `mysql+pymysql://`,
//!   `sqlite+aiosqlite:///…` (the suffix is ignored);
//! - PostgreSQL key/value strings: `host=… port=… dbname=… user=… password=…`.
//!
//! The password never leaves this module except inside [`Parsed::password`], which is not
//! serialised: what goes to the UI is [`ParsedView`] (a "has a password" flag and a masked
//! display string). Parameters the app does not use are listed as ignored so the UI can say so.

// Input comes from project files and pasted text: no panics on any input.
#![deny(clippy::indexing_slicing, clippy::string_slice, clippy::unwrap_used, clippy::expect_used)]

use serde::Serialize;
use zeroize::Zeroizing;

use crate::drivers::DbKind;
use crate::store::config::SslMode;

/// What a parameter of the string did.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum ParamEffect {
    /// Applied to the connection settings (sslmode, connect_timeout, authSource…).
    Used,
    /// Understood but not used by a desktop client (pool sizes, application name…).
    Ignored,
    /// Not known.
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ParamNote {
    pub name: String,
    /// The value, except for secrets (`password`, `sslpassword`, tokens), which are `None`.
    pub value: Option<String>,
    pub effect: ParamEffect,
}

/// Something about the string the UI should point out (structured; translated in the UI).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum ParseNote {
    /// Several hosts: only the first is used (PostgreSQL / MySQL have no fail-over here).
    ExtraHostsIgnored,
    /// Prisma's `pgbouncer=true`: the address is a transaction pooler.
    PgBouncerFlag,
    /// `schema=` (Prisma): the default schema; the sidebar shows every schema anyway.
    PrismaSchema,
    /// The SQLite path is relative; it needs the project folder to resolve.
    RelativePath,
    /// The database is CockroachDB: connected as PostgreSQL.
    Cockroach,
    /// The password in the string is a placeholder (`[YOUR-PASSWORD]`, `<password>`, `****`).
    PlaceholderPassword,
    /// A unix socket instead of a TCP host.
    UnixSocket,
    /// JDBC form.
    Jdbc,
    /// A SQLAlchemy `+driver` suffix was dropped.
    DriverSuffix,
}

/// A parsed connection string. `password` stays in Rust.
#[derive(Clone, Default)]
pub struct Parsed {
    pub kind: Option<DbKind>,
    pub host: Option<String>,
    pub port: Option<u16>,
    /// Hosts after the first (`h1,h2:5433`), as `host:port`.
    pub extra_hosts: Vec<String>,
    pub user: Option<String>,
    pub password: Option<Zeroizing<String>>,
    pub database: Option<String>,
    pub ssl_mode: Option<SslMode>,
    pub file_path: Option<String>,
    /// MongoDB: the connection string without the password (what the profile stores).
    pub uri: Option<String>,
    pub auth_source: Option<String>,
    pub connect_timeout_secs: Option<u32>,
    pub ca_file: Option<String>,
    pub cert_file: Option<String>,
    pub key_file: Option<String>,
    /// Prisma `pgbouncer=true` (or `prepareThreshold=0`): a transaction pooler.
    pub pgbouncer: bool,
    pub params: Vec<ParamNote>,
    pub notes: Vec<ParseNote>,
    /// The original scheme (`postgresql`, `mysql`, `rediss`…), for the masked display.
    pub scheme: String,
    /// The string with the password replaced by `****`.
    pub masked: String,
}

impl std::fmt::Debug for Parsed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Never print the password.
        f.debug_struct("Parsed")
            .field("kind", &self.kind)
            .field("host", &self.host)
            .field("port", &self.port)
            .field("user", &self.user)
            .field("has_password", &self.password.is_some())
            .field("database", &self.database)
            .field("ssl_mode", &self.ssl_mode)
            .field("file_path", &self.file_path)
            .field("masked", &self.masked)
            .finish()
    }
}

/// What the UI gets: everything except the password.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ParsedView {
    pub kind: DbKind,
    pub host: Option<String>,
    pub port: Option<u16>,
    pub extra_hosts: Vec<String>,
    pub user: Option<String>,
    pub has_password: bool,
    pub database: Option<String>,
    pub ssl_mode: Option<SslMode>,
    pub file_path: Option<String>,
    pub uri: Option<String>,
    pub auth_source: Option<String>,
    pub connect_timeout_secs: Option<u32>,
    pub ca_file: Option<String>,
    pub cert_file: Option<String>,
    pub key_file: Option<String>,
    pub pgbouncer: bool,
    pub params: Vec<ParamNote>,
    pub notes: Vec<ParseNote>,
    pub masked: String,
}

/// Why a string is not a connection string we can use.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum ParseFailure {
    /// Not a connection string at all.
    NotRecognized,
    /// A scheme of a database the app does not support (SQL Server, libSQL, Firebase…).
    Unsupported,
    /// Recognised scheme, broken syntax (bad port, unclosed bracket…).
    Malformed,
    /// The userinfo can't be told apart from the rest: most likely a password with an
    /// unencoded `?`, `#` or `/`. Nothing is guessed.
    UnencodedChars,
}

impl Parsed {
    pub fn view(&self) -> Option<ParsedView> {
        Some(ParsedView {
            kind: self.kind?,
            host: self.host.clone(),
            port: self.port,
            extra_hosts: self.extra_hosts.clone(),
            user: self.user.clone(),
            has_password: self.password.as_ref().is_some_and(|p| !p.is_empty()),
            database: self.database.clone(),
            ssl_mode: self.ssl_mode,
            file_path: self.file_path.clone(),
            uri: self.uri.clone(),
            auth_source: self.auth_source.clone(),
            connect_timeout_secs: self.connect_timeout_secs,
            ca_file: self.ca_file.clone(),
            cert_file: self.cert_file.clone(),
            key_file: self.key_file.clone(),
            pgbouncer: self.pgbouncer,
            params: self.params.clone(),
            notes: self.notes.clone(),
            masked: self.masked.clone(),
        })
    }

    fn note(&mut self, n: ParseNote) {
        if !self.notes.contains(&n) {
            self.notes.push(n);
        }
    }

    /// Records a parameter. The value of a secret-looking one, and of any parameter we
    /// don't know, is not kept (shown as `****`).
    fn param(&mut self, name: &str, value: Option<&str>, effect: ParamEffect) {
        let hide = is_secret_param(name) || effect == ParamEffect::Unknown;
        self.params.push(ParamNote {
            name: name.to_owned(),
            value: if hide { None } else { value.map(str::to_owned) },
            effect,
        });
    }
}

fn is_secret_param(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    n.contains("password")
        || n.contains("token")
        || n.contains("secret")
        || n.contains("key")
        || n.contains("auth")
        || n.contains("credential")
        || n == "pass"
        || n == "pwd"
}

/// Passwords that are clearly not real: dashboard templates and `.env.example` values.
pub fn is_placeholder(value: &str) -> bool {
    let v = value.trim();
    if v.is_empty() {
        return false;
    }
    let lower = v.to_ascii_lowercase();
    (v.starts_with('[') && v.ends_with(']'))
        || (v.starts_with('<') && v.ends_with('>'))
        || (v.starts_with("${") && v.ends_with('}'))
        || (v.starts_with('{') && v.ends_with('}'))
        || v.chars().all(|c| c == '*' || c == 'x' || c == 'X')
        || lower.starts_with("your")
        || lower.starts_with("your_")
        || lower.contains("your-password")
        || lower.contains("yourpassword")
        || lower.contains("your_password")
        || lower.contains("changeme")
        || lower.contains("change_me")
        || lower.contains("replace")
        || lower == "password"
        || lower == "secret"
        || lower == "pass"
        || lower == "xxx"
        || lower == "todo"
        || lower.contains("placeholder")
}

/// Is this text worth trying to parse as a connection string (paste detection)?
pub fn looks_like_connection_string(text: &str) -> bool {
    let t = text.trim();
    if t.is_empty() || t.len() > 4096 || t.contains('\n') {
        return false;
    }
    parse(t).is_ok()
}

/// Parses any supported connection string.
pub fn parse(input: &str) -> Result<Parsed, ParseFailure> {
    let s = unwrap_quotes(input.trim()).trim();
    if s.is_empty() {
        return Err(ParseFailure::NotRecognized);
    }
    let lower = s.to_ascii_lowercase();

    // Unsupported databases (said so instead of "not recognised").
    for p in [
        "sqlserver:",
        "mssql:",
        "jdbc:sqlserver:",
        "mssql+",
        "libsql:",
        "wss://",
        "firebase",
        "d1:",
        "oracle:",
        "jdbc:oracle:",
        "clickhouse:",
        "cassandra:",
    ] {
        if lower.starts_with(p) {
            return Err(ParseFailure::Unsupported);
        }
    }

    let mut out = Parsed::default();
    let mut rest = s;
    if lower.starts_with("jdbc:") {
        rest = s.get(5..).unwrap_or("");
        out.note(ParseNote::Jdbc);
    }
    if let Some((scheme, after)) = split_scheme(rest) {
        let (base, suffix) = match scheme.split_once('+') {
            // `mongodb+srv` is a real scheme, not a driver suffix.
            Some(_) if scheme.eq_ignore_ascii_case("mongodb+srv") => (scheme.to_owned(), None),
            Some((b, d)) => (b.to_owned(), Some(d.to_owned())),
            None => (scheme.to_owned(), None),
        };
        let base_l = base.to_ascii_lowercase();
        if suffix.is_some() {
            out.note(ParseNote::DriverSuffix);
        }
        let kind = match base_l.as_str() {
            "postgres" | "postgresql" | "pgsql" | "psql" => DbKind::Postgres,
            "cockroachdb" | "cockroach" => {
                out.note(ParseNote::Cockroach);
                DbKind::Postgres
            }
            "mysql" | "mariadb" | "mysqlx" => DbKind::Mysql,
            "mongodb" | "mongodb+srv" => DbKind::Mongodb,
            "redis" | "rediss" | "valkey" | "valkeys" => DbKind::Redis,
            "sqlite" | "sqlite3" | "file" => DbKind::Sqlite,
            "sqlserver" | "mssql" | "libsql" | "oracle" => return Err(ParseFailure::Unsupported),
            _ => return Err(ParseFailure::NotRecognized),
        };
        out.kind = Some(kind);
        out.scheme = base_l.clone();
        match kind {
            DbKind::Sqlite => parse_sqlite(&mut out, &base_l, after, s)?,
            DbKind::Mongodb => parse_mongo(&mut out, &base_l, after, s)?,
            _ => parse_url(&mut out, kind, &base_l, after)?,
        }
        if out.notes.contains(&ParseNote::Cockroach) {
            out.scheme = "postgresql".into();
        }
        return Ok(out);
    }
    if looks_like_keyvalue(s) {
        parse_keyvalue(&mut out, s)?;
        return Ok(out);
    }
    Err(ParseFailure::NotRecognized)
}

/// The text inside one pair of matching quotes around the whole string (`"postgres://…"`
/// copied with its quotes), else the text as it is. A value that only ends with a quote
/// (`… password='abc'`) is left alone.
fn unwrap_quotes(s: &str) -> &str {
    for q in ['"', '\'', '`'] {
        if let Some(inner) = s.strip_prefix(q).and_then(|x| x.strip_suffix(q)) {
            return inner;
        }
    }
    s
}

/// The type name of a database the app doesn't support, for the UI (never the value itself).
pub fn unsupported_name(input: &str) -> Option<&'static str> {
    let lower = unwrap_quotes(input.trim()).trim().to_ascii_lowercase();
    let lower = lower.strip_prefix("jdbc:").unwrap_or(&lower);
    let scheme = lower.split([':', '+']).next().unwrap_or("");
    Some(match scheme {
        "sqlserver" | "mssql" => "sqlserver",
        "libsql" | "wss" => "libsql",
        "d1" => "d1",
        "oracle" => "oracle",
        "clickhouse" => "clickhouse",
        "cassandra" => "cassandra",
        _ if lower.starts_with("firebase") => "firebase",
        _ => return None,
    })
}

/// `scheme:` at the start (letters, digits, `+`, `-`, `.`), and what follows the colon.
fn split_scheme(s: &str) -> Option<(&str, &str)> {
    let (scheme, rest) = s.split_once(':')?;
    if !scheme.chars().next()?.is_ascii_alphabetic()
        || !scheme
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '+' || c == '-' || c == '.')
    {
        return None;
    }
    Some((scheme, rest))
}

pub fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let hex = |b: &u8| (*b as char).to_digit(16);
    let mut it = bytes.iter().enumerate();
    while let Some((i, &b)) = it.next() {
        if b == b'%' {
            if let (Some(h), Some(l)) = (bytes.get(i + 1).and_then(hex), bytes.get(i + 2).and_then(hex)) {
                out.push(u8::try_from(h * 16 + l).unwrap_or(b'?'));
                it.next();
                it.next();
                continue;
            }
        }
        out.push(b);
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn percent_encode_userinfo(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Splits `user:pass@hosts/path?query#frag` after `//`.
struct UrlParts<'a> {
    userinfo: Option<&'a str>,
    hosts: &'a str,
    path: &'a str,
    query: &'a str,
}

/// Splits the part after `//`. The userinfo ends at the last `@` before the query (so a
/// password may hold `@`, `:` and `/`). A `?` or `#` in the password can't be told apart from
/// the query: when an `@` after the first `?` / `#` could be the end of the userinfo, the
/// string is refused ([`ParseFailure::UnencodedChars`]) instead of guessing, so no part of a
/// password ends up in the host, port, parameters or the masked string.
fn split_url(after_slashes: &str) -> Result<UrlParts<'_>, ParseFailure> {
    let q0 = after_slashes.find(['?', '#']).unwrap_or(after_slashes.len());
    let (before_q, tail) = after_slashes.split_at(q0);
    // `?query#fragment`: a fragment means nothing to a database client, so text after a `#`
    // is most likely the rest of an unencoded password (`?password=a#b`, `u:a#b@h`): refused.
    let (query, fragment) = match tail.strip_prefix('?') {
        Some(t) => t.split_once('#').unwrap_or((t, "")),
        None => ("", tail.strip_prefix('#').unwrap_or("")),
    };
    let userinfo_end = before_q.rfind('@');
    let path_start = {
        let from = userinfo_end.map_or(0, |i| i + 1);
        before_q.get(from..).and_then(|r| r.find('/')).map(|i| i + from)
    };
    let (authority, path) = match path_start {
        Some(i) => (before_q.get(..i).unwrap_or(""), before_q.get(i + 1..).unwrap_or("")),
        None => (before_q, ""),
    };
    let (userinfo, hosts) = match authority.rfind('@') {
        Some(i) => (authority.get(..i), authority.get(i + 1..).unwrap_or("")),
        None => (None, authority),
    };
    if !fragment.is_empty() || query_at_is_ambiguous(query, path_start.is_some()) {
        return Err(ParseFailure::UnencodedChars);
    }
    Ok(UrlParts {
        userinfo,
        hosts,
        path,
        query,
    })
}

/// An `@` in the query is fine only as part of a `key=value` value (`application_name=a@b`)
/// after a complete `host/path`; anything else looks like the end of a userinfo whose password
/// had a `?` in it.
fn query_at_is_ambiguous(query: &str, has_path: bool) -> bool {
    // `?password=a&b`: an unencoded `&` in a secret leaves a bare `b` with no `=`.
    let secret = query.split('&').any(|p| p.split_once('=').is_some_and(|(k, _)| is_secret_param(&percent_decode(k))));
    if secret && query.split('&').any(|p| !p.is_empty() && !p.contains('=')) {
        return true;
    }
    query.split('&').any(|pair| {
        let Some(at) = pair.find('@') else { return false };
        let key_end = pair.find('=');
        !has_path || key_end.is_none_or(|e| e > at) || pair.get(at..).is_some_and(|after| after.contains('/'))
    })
}

fn parse_query(q: &str) -> Vec<(String, String)> {
    q.split('&')
        .filter(|p| !p.is_empty())
        .map(|p| match p.split_once('=') {
            Some((k, v)) => (percent_decode(k), percent_decode(&v.replace('+', "%2B"))),
            None => (percent_decode(p), String::new()),
        })
        .collect()
}

/// `host`, `host:port`, `[v6]`, `[v6]:port`, a percent-encoded socket path.
fn parse_host(h: &str, default_port: u16) -> Result<(String, u16), ParseFailure> {
    let h = h.trim();
    if let Some(rest) = h.strip_prefix('[') {
        let (host, after) = rest.split_once(']').ok_or(ParseFailure::Malformed)?;
        let port = match after.strip_prefix(':') {
            Some(p) if !p.is_empty() => p.parse().map_err(|_| ParseFailure::Malformed)?,
            _ if after.is_empty() || after == ":" => default_port,
            _ => return Err(ParseFailure::Malformed),
        };
        return Ok((host.to_owned(), port));
    }
    let decoded = percent_decode(h);
    if decoded.starts_with('/') {
        return Ok((decoded, default_port));
    }
    match h.rsplit_once(':') {
        Some((host, port)) if !host.contains(':') => {
            let port = if port.is_empty() {
                default_port
            } else {
                port.parse().map_err(|_| ParseFailure::Malformed)?
            };
            Ok((percent_decode(host), port))
        }
        // A bare IPv6 address without brackets.
        Some(_) => Ok((h.to_owned(), default_port)),
        None => Ok((decoded, default_port)),
    }
}

fn default_port(kind: DbKind) -> u16 {
    crate::connect::default_port(kind)
}

fn host_display(h: &str, p: u16) -> String {
    if h.contains(':') && !h.starts_with('/') {
        format!("[{h}]:{p}")
    } else {
        format!("{h}:{p}")
    }
}

/// PostgreSQL / MySQL / Redis URLs.
fn parse_url(out: &mut Parsed, kind: DbKind, scheme: &str, after: &str) -> Result<(), ParseFailure> {
    let Some(body) = after.strip_prefix("//") else {
        return Err(ParseFailure::Malformed);
    };
    let parts = split_url(body)?;
    let dport = default_port(kind);
    if let Some(ui) = parts.userinfo {
        let (u, p) = match ui.split_once(':') {
            Some((u, p)) => (u, Some(p)),
            None => (ui, None),
        };
        let u = percent_decode(u);
        if !u.is_empty() {
            out.user = Some(u);
        }
        // `user:@host`: an empty password is no password.
        if let Some(p) = p.filter(|p| !p.is_empty()) {
            out.password = Some(Zeroizing::new(percent_decode(p)));
        }
    }
    let mut path = parts.path;
    let mut host_list = parts.hosts;
    // MySQL `localhost:/tmp/mysql.sock/db` (the socket path written after an empty port).
    let mut socket: Option<String> = None;
    if kind == DbKind::Mysql {
        if let Some(h) = host_list.strip_suffix(':') {
            if let Some(i) = path.find(".sock") {
                let (sock, rest) = path.split_at(i + ".sock".len());
                socket = Some(format!("/{sock}"));
                path = rest.trim_start_matches('/');
                host_list = h;
            }
        }
    }
    let mut hosts = Vec::new();
    for h in host_list.split(',').filter(|h| !h.trim().is_empty()) {
        hosts.push(parse_host(h, dport)?);
    }
    if let Some((h, p)) = hosts.first() {
        out.host = Some(h.clone());
        out.port = Some(*p);
    }
    if hosts.len() > 1 {
        out.extra_hosts = hosts.iter().skip(1).map(|(h, p)| host_display(h, *p)).collect();
        out.note(ParseNote::ExtraHostsIgnored);
    }
    if let Some(sock) = socket {
        out.host = Some(sock);
    }
    let path = percent_decode(path.trim_end_matches('/'));
    if !path.is_empty() {
        out.database = Some(path);
    }
    if kind == DbKind::Redis {
        out.ssl_mode = Some(if scheme == "rediss" || scheme == "valkeys" {
            SslMode::VerifyFull
        } else {
            SslMode::Disable
        });
        // `redis://:password@host` and `redis://password@host` (no colon: some clients treat
        // a lone userinfo as the password; redis-py and ioredis do not, so keep it a user).
        if out.user.as_deref() == Some("") {
            out.user = None;
        }
        if let Some(db) = &out.database {
            if db.parse::<u32>().is_err() {
                return Err(ParseFailure::Malformed);
            }
        }
    }
    for (k, v) in parse_query(parts.query) {
        apply_param(out, kind, &k, &v);
    }
    finish(out);
    Ok(())
}

/// Applies one query parameter (URL `?k=v` or key/value pair).
fn apply_param(out: &mut Parsed, kind: DbKind, key: &str, value: &str) {
    let k = key.to_ascii_lowercase();
    let v = value.trim();
    let vl = v.to_ascii_lowercase();
    let truthy = matches!(vl.as_str(), "true" | "1" | "yes" | "on" | "required" | "require");
    use ParamEffect::*;
    let effect = match (kind, k.as_str()) {
        // Credentials passed as parameters (libpq URIs, JDBC).
        (_, "user" | "username") => {
            out.user = Some(v.to_owned());
            Used
        }
        (_, "password" | "pass" | "pwd") => {
            out.password = Some(Zeroizing::new(value.to_owned()));
            Used
        }
        (DbKind::Postgres, "dbname" | "database") | (DbKind::Mysql, "database" | "dbname") => {
            out.database = Some(v.to_owned());
            Used
        }
        (DbKind::Postgres, "host") => {
            // `postgresql:///db?host=/var/run/postgresql` (socket) or a host override.
            out.host = Some(v.to_owned());
            Used
        }
        (DbKind::Postgres | DbKind::Mysql, "port") => match v.parse() {
            Ok(p) => {
                out.port = Some(p);
                Used
            }
            Err(_) => Unknown,
        },
        (DbKind::Mysql, "socket" | "unix_socket") => {
            out.host = Some(v.to_owned());
            Used
        }
        // TLS.
        (DbKind::Postgres, "sslmode") => match pg_sslmode(&vl) {
            Some(m) => {
                out.ssl_mode = Some(m);
                Used
            }
            None => Unknown,
        },
        (DbKind::Mysql, "ssl-mode" | "sslmode" | "ssl_mode") => match mysql_sslmode(&vl) {
            Some(m) => {
                out.ssl_mode = Some(m);
                Used
            }
            None => Unknown,
        },
        (DbKind::Postgres | DbKind::Mysql, "ssl" | "usessl" | "tls") => {
            if v.starts_with('{') {
                // PlanetScale / mysql2: ssl={"rejectUnauthorized":true}
                let strict = !vl.replace(' ', "").contains("\"rejectunauthorized\":false");
                out.ssl_mode = Some(if strict { SslMode::VerifyFull } else { SslMode::Require });
                Used
            } else if vl == "skip-verify" || vl == "preferred" {
                out.ssl_mode = Some(if vl == "preferred" { SslMode::Prefer } else { SslMode::Require });
                Used
            } else if truthy {
                // Go's MySQL driver: tls=true verifies; elsewhere ssl=true only encrypts.
                out.ssl_mode = Some(if k == "tls" && kind == DbKind::Mysql {
                    SslMode::VerifyFull
                } else {
                    SslMode::Require
                });
                Used
            } else if matches!(vl.as_str(), "false" | "0" | "no" | "off" | "disable" | "disabled") {
                out.ssl_mode = Some(SslMode::Disable);
                Used
            } else {
                Unknown
            }
        }
        // Prisma: sslaccept=strict | accept_invalid_certs.
        (DbKind::Postgres | DbKind::Mysql, "sslaccept") => {
            match vl.as_str() {
                "strict" => out.ssl_mode = Some(SslMode::VerifyFull),
                "accept_invalid_certs" => {
                    if out.ssl_mode.is_none_or(|m| m == SslMode::Prefer) {
                        out.ssl_mode = Some(SslMode::Require)
                    }
                }
                _ => return out.param(key, Some(value), Unknown),
            }
            Used
        }
        (DbKind::Postgres | DbKind::Mysql, "sslrootcert" | "sslca" | "ssl-ca" | "ssl_ca") => {
            if vl != "system" {
                out.ca_file = Some(v.to_owned());
            }
            Used
        }
        (DbKind::Postgres | DbKind::Mysql, "sslcert" | "ssl-cert" | "ssl_cert") => {
            out.cert_file = Some(v.to_owned());
            Used
        }
        (DbKind::Postgres | DbKind::Mysql, "sslkey" | "ssl-key" | "ssl_key") => {
            out.key_file = Some(v.to_owned());
            Used
        }
        (DbKind::Redis, "ssl_cert_reqs") => {
            if matches!(vl.as_str(), "none" | "cert_none") && out.ssl_mode != Some(SslMode::Disable) {
                out.ssl_mode = Some(SslMode::Require);
            }
            Used
        }
        (DbKind::Redis, "db") => {
            if v.parse::<u32>().is_ok() {
                out.database = Some(v.to_owned());
                Used
            } else {
                Unknown
            }
        }
        // Timeouts.
        (_, "connect_timeout" | "connecttimeout" | "connect_timeout_secs" | "timeout") => {
            match v.trim_end_matches('s').parse::<f64>() {
                Ok(n) if n > 0.0 => {
                    // JDBC / MySQL connectTimeout is in milliseconds.
                    let secs = if k == "connecttimeout" && kind == DbKind::Mysql || n > 1000.0 {
                        (n / 1000.0).ceil()
                    } else {
                        n.ceil()
                    };
                    out.connect_timeout_secs = Some((secs as u32).clamp(1, 300));
                    Used
                }
                _ => Unknown,
            }
        }
        // Prisma.
        (DbKind::Postgres, "pgbouncer") => {
            if truthy {
                out.pgbouncer = true;
                out.note(ParseNote::PgBouncerFlag);
            }
            Used
        }
        (DbKind::Postgres, "preparethreshold") if v == "0" => {
            out.pgbouncer = true;
            Used
        }
        (DbKind::Postgres, "schema" | "currentschema" | "search_path") => {
            out.note(ParseNote::PrismaSchema);
            Ignored
        }
        // Understood, not needed by a desktop client.
        (
            _,
            "connection_limit" | "pool_timeout" | "socket_timeout" | "pool_max_idle_time"
            | "statement_cache_size" | "application_name" | "applicationname" | "channel_binding"
            | "target_session_attrs" | "options" | "keepalives" | "keepalives_idle"
            | "gssencmode" | "charset" | "collation" | "timezone" | "parsetime" | "loc"
            | "multistatements" | "allowpublickeyretrieval" | "servertimezone"
            | "characterencoding" | "useunicode" | "autoreconnect" | "max_connections"
            | "pool" | "pool_size" | "max_pool_size" | "min_pool_size" | "retrywrites"
            | "w" | "appname" | "family" | "protocol" | "client_encoding" | "prepare"
            | "sslnegotiation" | "connection_timeout" | "idle_timeout" | "max_lifetime"
            | "pooling" | "sslpassword" | "readtimeout" | "writetimeout" | "interpolateparams"
            | "allownativepasswords" | "sslcompression" | "replication",
        ) => Ignored,
        _ => Unknown,
    };
    out.param(key, Some(value), effect);
}

fn pg_sslmode(v: &str) -> Option<SslMode> {
    Some(match v {
        "disable" => SslMode::Disable,
        "allow" | "prefer" => SslMode::Prefer,
        "require" | "required" => SslMode::Require,
        "verify-ca" | "verify_ca" => SslMode::VerifyCa,
        "verify-full" | "verify_full" | "verify-identity" => SslMode::VerifyFull,
        "no-verify" => SslMode::Require,
        _ => return None,
    })
}

fn mysql_sslmode(v: &str) -> Option<SslMode> {
    Some(match v.replace('-', "_").as_str() {
        "disabled" | "disable" => SslMode::Disable,
        "preferred" | "prefer" => SslMode::Prefer,
        "required" | "require" => SslMode::Require,
        "verify_ca" => SslMode::VerifyCa,
        "verify_identity" | "verify_full" => SslMode::VerifyFull,
        _ => return None,
    })
}

/// Placeholder password note, empty strings dropped, masked display.
fn finish(out: &mut Parsed) {
    if out.password.as_ref().is_some_and(|p| is_placeholder(p)) {
        out.note(ParseNote::PlaceholderPassword);
    }
    if out.user.as_deref().is_some_and(str::is_empty) {
        out.user = None;
    }
    if out
        .host
        .as_deref()
        .is_some_and(|h| h.starts_with('/'))
    {
        out.note(ParseNote::UnixSocket);
    }
    out.masked = masked_url(out);
}

/// The string rebuilt with `****` for the password (and without password parameters).
fn masked_url(p: &Parsed) -> String {
    let Some(kind) = p.kind else {
        return String::new();
    };
    if kind == DbKind::Sqlite {
        return format!("sqlite:{}", p.file_path.as_deref().unwrap_or(""));
    }
    if kind == DbKind::Mongodb {
        let uri = p.uri.clone().unwrap_or_default();
        return match (p.password.as_ref().is_some_and(|pw| !pw.is_empty()), uri.split_once("://")) {
            (true, Some((scheme, rest))) => {
                // uri has `user@` (no password): put `:****` after the user.
                match rest.split_once('@') {
                    Some((u, h)) if !u.contains('/') => format!("{scheme}://{u}:****@{h}"),
                    _ => format!("{scheme}://:****@{rest}"),
                }
            }
            _ => uri,
        };
    }
    let mut s = format!("{}://", p.scheme);
    let user = p.user.as_deref().map(percent_encode_userinfo).unwrap_or_default();
    match (p.password.as_ref().filter(|pw| !pw.is_empty()), user.is_empty()) {
        (Some(_), _) => s.push_str(&format!("{user}:****@")),
        (None, false) => s.push_str(&format!("{user}@")),
        (None, true) => {}
    }
    if let Some(h) = &p.host {
        if h.starts_with('/') {
            s.push_str(&percent_encode_userinfo(h));
        } else if h.contains(':') {
            s.push_str(&format!("[{h}]"));
        } else {
            s.push_str(h);
        }
    }
    if let Some(port) = p.port {
        if port != default_port(kind) {
            s.push_str(&format!(":{port}"));
        }
    }
    for h in &p.extra_hosts {
        s.push(',');
        s.push_str(h);
    }
    if let Some(db) = &p.database {
        s.push('/');
        s.push_str(db);
    }
    let shown: Vec<String> = p
        .params
        .iter()
        .filter(|n| !is_secret_param(&n.name) && !matches!(n.name.to_ascii_lowercase().as_str(), "user" | "username" | "dbname" | "database" | "host" | "port"))
        .map(|n| format!("{}={}", n.name, n.value.as_deref().unwrap_or("****")))
        .collect();
    if !shown.is_empty() {
        s.push('?');
        s.push_str(&shown.join("&"));
    }
    s
}

/// `sqlite:./dev.db`, `sqlite:///rel.db` (SQLAlchemy: three slashes = relative, four =
/// absolute), `sqlite://abs`, `file:./dev.db` (Prisma, relative to the schema file).
fn parse_sqlite(out: &mut Parsed, scheme: &str, after: &str, _full: &str) -> Result<(), ParseFailure> {
    let no_query = after.split('?').next().unwrap_or("");
    let path = if let Some(rest) = no_query.strip_prefix("////") {
        format!("/{rest}")
    } else if let Some(rest) = no_query.strip_prefix("///") {
        if scheme == "file" {
            format!("/{rest}")
        } else {
            rest.to_owned()
        }
    } else if let Some(rest) = no_query.strip_prefix("//") {
        rest.to_owned()
    } else {
        no_query.to_owned()
    };
    let mut path = percent_decode(&path);
    // `file:///C:/x.db` and `sqlite:////C:/x.db` on Windows.
    let drive = |p: &str| crate::platform::WINDOWS && crate::platform::paths::is_drive(p);
    if let Some(p) = path.strip_prefix('/').filter(|p| drive(p)) {
        path = p.to_owned();
    }
    if path.is_empty() || path == ":memory:" {
        return Err(ParseFailure::Malformed);
    }
    let share = crate::platform::WINDOWS && path.starts_with(r"\\");
    if !path.starts_with('/') && !path.starts_with('~') && !drive(&path) && !share {
        out.note(ParseNote::RelativePath);
    }
    out.file_path = Some(path);
    if let Some((_, q)) = after.split_once('?') {
        for (k, v) in parse_query(q) {
            out.param(&k, Some(&v), ParamEffect::Ignored);
        }
    }
    finish(out);
    Ok(())
}

/// MongoDB: the profile keeps the whole string minus the password (the driver parses it).
fn parse_mongo(out: &mut Parsed, scheme: &str, after: &str, _full: &str) -> Result<(), ParseFailure> {
    let Some(body) = after.strip_prefix("//") else {
        return Err(ParseFailure::Malformed);
    };
    let parts = split_url(body)?;
    let mut user_enc = String::new();
    if let Some(ui) = parts.userinfo {
        let (u, p) = match ui.split_once(':') {
            Some((u, p)) => (u, Some(p)),
            None => (ui, None),
        };
        user_enc = u.to_owned();
        let u = percent_decode(u);
        if !u.is_empty() {
            out.user = Some(u);
        }
        if let Some(p) = p.filter(|p| !p.is_empty()) {
            out.password = Some(Zeroizing::new(percent_decode(p)));
        }
    }
    let srv = scheme == "mongodb+srv";
    let hosts: Vec<&str> = parts.hosts.split(',').filter(|h| !h.trim().is_empty()).collect();
    // `mongodb://,` and `mongodb://u:p@,,/db`: no host at all.
    let Some((first, more)) = hosts.split_first() else {
        return Err(ParseFailure::Malformed);
    };
    let (h, p) = parse_host(first, 27017)?;
    if h.is_empty() {
        return Err(ParseFailure::Malformed);
    }
    out.host = Some(h);
    out.port = if srv { None } else { Some(p) };
    for h in more {
        parse_host(h, 27017)?;
        out.extra_hosts.push((*h).to_owned());
    }
    let db = percent_decode(parts.path.trim_end_matches('/'));
    if !db.is_empty() {
        out.database = Some(db);
    }
    let mut tls: Option<bool> = if srv { Some(true) } else { None };
    let mut insecure = false;
    let mut kept = Vec::new();
    for (k, v) in parse_query(parts.query) {
        let kl = k.to_ascii_lowercase();
        let vl = v.to_ascii_lowercase();
        let effect = match kl.as_str() {
            "authsource" => {
                out.auth_source = Some(v.clone());
                ParamEffect::Used
            }
            "tls" | "ssl" => {
                tls = Some(vl == "true");
                ParamEffect::Used
            }
            "tlsallowinvalidcertificates" | "tlsinsecure" | "tlsallowinvalidhostnames" => {
                insecure |= vl == "true";
                ParamEffect::Used
            }
            "tlscafile" => {
                out.ca_file = Some(v.clone());
                ParamEffect::Used
            }
            "connecttimeoutms" => {
                if let Ok(ms) = v.parse::<u64>() {
                    out.connect_timeout_secs = Some(u32::try_from(ms.div_ceil(1000)).unwrap_or(300).clamp(1, 300));
                }
                ParamEffect::Used
            }
            "password" => {
                out.password = Some(Zeroizing::new(v.clone()));
                out.param(&k, None, ParamEffect::Used);
                continue;
            }
            "retrywrites" | "w" | "appname" | "replicaset" | "readpreference" | "maxpoolsize"
            | "minpoolsize" | "authmechanism" | "directconnection" | "compressors"
            | "loadbalanced" | "maxidletimems" | "servertimeoutms" | "sockettimeoutms"
            | "journal" | "readconcernlevel" => ParamEffect::Used,
            _ => ParamEffect::Unknown,
        };
        out.param(&k, Some(&v), effect);
        kept.push(format!(
            "{}={}",
            k,
            v.replace('%', "%25").replace('&', "%26").replace('#', "%23")
        ));
    }
    out.ssl_mode = Some(match tls {
        Some(true) if insecure => SslMode::Require,
        Some(true) => SslMode::VerifyFull,
        _ => SslMode::Disable,
    });
    // The stored URI: same string, no password.
    let mut uri = format!("{scheme}://");
    if !user_enc.is_empty() {
        uri.push_str(&user_enc);
        uri.push('@');
    }
    uri.push_str(parts.hosts);
    uri.push('/');
    uri.push_str(parts.path);
    if !kept.is_empty() {
        uri.push('?');
        uri.push_str(&kept.join("&"));
    }
    out.uri = Some(uri);
    finish(out);
    Ok(())
}

fn looks_like_keyvalue(s: &str) -> bool {
    let words = tokenize_kv(s);
    let Some(words) = words else { return false };
    let known = ["host", "hostaddr", "port", "dbname", "user", "password", "sslmode"];
    words.iter().filter(|(k, _)| known.contains(&k.as_str())).count() >= 2
        && words.iter().any(|(k, _)| k == "host" || k == "dbname" || k == "hostaddr")
}

/// `k=v k='quoted \' value' …`; `None` when it is not that shape.
fn tokenize_kv(s: &str) -> Option<Vec<(String, String)>> {
    let mut out = Vec::new();
    let mut chars = s.chars().peekable();
    loop {
        while chars.peek().is_some_and(|c| c.is_whitespace()) {
            chars.next();
        }
        if chars.peek().is_none() {
            break;
        }
        let mut key = String::new();
        while let Some(&c) = chars.peek() {
            if c == '=' || c.is_whitespace() {
                break;
            }
            key.push(c);
            chars.next();
        }
        while chars.peek().is_some_and(|c| c.is_whitespace()) {
            chars.next();
        }
        if chars.next() != Some('=') || key.is_empty() {
            return None;
        }
        while chars.peek().is_some_and(|c| c.is_whitespace()) {
            chars.next();
        }
        let mut val = String::new();
        if chars.peek() == Some(&'\'') {
            chars.next();
            let mut closed = false;
            while let Some(c) = chars.next() {
                match c {
                    '\\' => {
                        if let Some(n) = chars.next() {
                            val.push(n);
                        }
                    }
                    '\'' => {
                        closed = true;
                        break;
                    }
                    _ => val.push(c),
                }
            }
            if !closed {
                return None;
            }
        } else {
            while let Some(&c) = chars.peek() {
                if c.is_whitespace() {
                    break;
                }
                if c == '\\' {
                    chars.next();
                    if let Some(n) = chars.next() {
                        val.push(n);
                    }
                    continue;
                }
                val.push(c);
                chars.next();
            }
        }
        out.push((key.to_ascii_lowercase(), val));
    }
    Some(out)
}

fn parse_keyvalue(out: &mut Parsed, s: &str) -> Result<(), ParseFailure> {
    let words = tokenize_kv(s).ok_or(ParseFailure::Malformed)?;
    out.kind = Some(DbKind::Postgres);
    out.scheme = "postgresql".into();
    for (k, v) in words {
        match k.as_str() {
            "host" | "hostaddr" => {
                let mut hosts = v.split(',');
                if let Some(first) = hosts.next() {
                    if out.host.is_none() || k == "host" {
                        out.host = Some(first.to_owned());
                    }
                }
                let extra: Vec<String> = hosts.map(str::to_owned).collect();
                if !extra.is_empty() {
                    out.extra_hosts = extra;
                    out.note(ParseNote::ExtraHostsIgnored);
                }
                out.param(&k, Some(&v), ParamEffect::Used);
            }
            "port" => {
                let first = v.split(',').next().unwrap_or("");
                out.port = Some(first.parse().map_err(|_| ParseFailure::Malformed)?);
                out.param(&k, Some(&v), ParamEffect::Used);
            }
            _ => apply_param(out, DbKind::Postgres, &k, &v),
        }
    }
    if out.port.is_none() {
        out.port = Some(5432);
    }
    finish(out);
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::string_slice, clippy::expect_used)]
mod tests {
    use super::*;

    fn p(s: &str) -> Parsed {
        parse(s).unwrap_or_else(|e| panic!("{s}: {e:?}"))
    }
    fn pw(x: &Parsed) -> Option<&str> {
        x.password.as_ref().map(|p| p.as_str())
    }

    #[test]
    fn postgres_urls() {
        let x = p("postgres://n111_user:n111_pw@localhost:5433/app");
        assert_eq!(x.kind, Some(DbKind::Postgres));
        assert_eq!((x.host.as_deref(), x.port), (Some("localhost"), Some(5433)));
        assert_eq!(x.user.as_deref(), Some("n111_user"));
        assert_eq!(pw(&x), Some("n111_pw"));
        assert_eq!(x.database.as_deref(), Some("app"));
        assert_eq!(x.ssl_mode, None);
        assert_eq!(x.masked, "postgres://n111_user:****@localhost:5433/app");
        assert!(!x.masked.contains("n111_pw"));

        let x = p("postgresql://u@h/db?sslmode=verify-full&application_name=x");
        assert_eq!(x.ssl_mode, Some(SslMode::VerifyFull));
        assert_eq!(x.port, Some(5432));
        assert!(x.params.iter().any(|n| n.name == "application_name" && n.effect == ParamEffect::Ignored));
        assert!(pw(&x).is_none());
    }

    #[test]
    fn percent_encoded_credentials() {
        let x = p("postgresql://us%40er:p%40ss%3Aw%2Fo%23rd@db.example.com/my%20db");
        assert_eq!(x.user.as_deref(), Some("us@er"));
        assert_eq!(pw(&x), Some("p@ss:w/o#rd"));
        assert_eq!(x.database.as_deref(), Some("my db"));
        // A raw '@' in the password (not encoded) still splits at the last '@'.
        let x = p("mysql://root:a@b@127.0.0.1:3306/shop");
        assert_eq!(pw(&x), Some("a@b"));
        assert_eq!(x.host.as_deref(), Some("127.0.0.1"));
        assert!(!x.masked.contains("a@b"));
    }

    #[test]
    fn ipv6_multi_host_and_socket() {
        let x = p("postgresql://u:pw@[::1]:6543/db");
        assert_eq!((x.host.as_deref(), x.port), (Some("::1"), Some(6543)));
        assert_eq!(x.masked, "postgresql://u:****@[::1]:6543/db");
        let x = p("postgresql://u@h1:5432,h2:5433,[2001:db8::1]/db?target_session_attrs=read-write");
        assert_eq!(x.host.as_deref(), Some("h1"));
        assert_eq!(x.extra_hosts, ["h2:5433", "[2001:db8::1]:5432"]);
        assert!(x.notes.contains(&ParseNote::ExtraHostsIgnored));
        let x = p("postgresql://u@%2Fvar%2Frun%2Fpostgresql/db");
        assert_eq!(x.host.as_deref(), Some("/var/run/postgresql"));
        assert!(x.notes.contains(&ParseNote::UnixSocket));
        let x = p("postgresql:///db?host=/tmp");
        assert_eq!(x.host.as_deref(), Some("/tmp"));
        assert_eq!(x.database.as_deref(), Some("db"));
        let x = p("mysql://root@localhost/app?socket=/tmp/mysql.sock");
        assert_eq!(x.host.as_deref(), Some("/tmp/mysql.sock"));
    }

    #[test]
    fn jdbc_and_driver_suffix() {
        let x = p("jdbc:postgresql://db.local:5432/app?user=n111_u&password=n111_secret&ssl=true");
        assert_eq!(x.kind, Some(DbKind::Postgres));
        assert_eq!(x.user.as_deref(), Some("n111_u"));
        assert_eq!(pw(&x), Some("n111_secret"));
        assert_eq!(x.ssl_mode, Some(SslMode::Require));
        assert!(x.notes.contains(&ParseNote::Jdbc));
        assert!(!x.masked.contains("n111_secret"));
        assert!(x.params.iter().all(|n| n.value.as_deref() != Some("n111_secret")));
        let x = p("jdbc:mysql://h:3307/db?useSSL=true&serverTimezone=UTC&connectTimeout=5000");
        assert_eq!((x.kind, x.port), (Some(DbKind::Mysql), Some(3307)));
        assert_eq!(x.ssl_mode, Some(SslMode::Require));
        assert_eq!(x.connect_timeout_secs, Some(5));
        let x = p("postgresql+psycopg2://u:p@h/db");
        assert_eq!(x.kind, Some(DbKind::Postgres));
        assert!(x.notes.contains(&ParseNote::DriverSuffix));
        let x = p("mysql+pymysql://u:p@h/db?charset=utf8mb4");
        assert_eq!(x.kind, Some(DbKind::Mysql));
        let x = p("postgresql+asyncpg://u:p@h:5432/db");
        assert_eq!(x.scheme, "postgresql");
        assert!(!x.masked.contains("+asyncpg"));
    }

    #[test]
    fn keyvalue_form() {
        let x = p("host=localhost port=5433 dbname=app user=n111_u password='n111 pw\\'s' sslmode=require");
        assert_eq!(x.kind, Some(DbKind::Postgres));
        assert_eq!(x.port, Some(5433));
        assert_eq!(pw(&x), Some("n111 pw's"));
        assert_eq!(x.ssl_mode, Some(SslMode::Require));
        assert!(!x.masked.contains("n111 pw"));
        assert!(parse("hello world").is_err());
        assert!(parse("foo=bar").is_err());
    }

    #[test]
    fn mysql_ssl_variants() {
        // PlanetScale (Prisma / mysql2 / Go).
        assert_eq!(p("mysql://u:p@aws.connect.psdb.cloud/db?sslaccept=strict").ssl_mode, Some(SslMode::VerifyFull));
        assert_eq!(
            p(r#"mysql://u:p@aws.connect.psdb.cloud/db?ssl={"rejectUnauthorized":true}"#).ssl_mode,
            Some(SslMode::VerifyFull)
        );
        assert_eq!(p("mysql://u:p@h/db?ssl-mode=REQUIRED").ssl_mode, Some(SslMode::Require));
        assert_eq!(p("mysql://u:p@h/db?ssl-mode=VERIFY_IDENTITY").ssl_mode, Some(SslMode::VerifyFull));
        assert_eq!(p("mariadb://u:p@h/db").kind, Some(DbKind::Mysql));
        assert_eq!(p("mysql://u:p@h/db?tls=true").ssl_mode, Some(SslMode::VerifyFull));
    }

    #[test]
    fn prisma_params() {
        let x = p("postgresql://postgres.abc:n111_pw@aws-0-eu-central-1.pooler.supabase.com:6543/postgres?pgbouncer=true&connection_limit=1&schema=public");
        assert!(x.pgbouncer);
        assert!(x.notes.contains(&ParseNote::PgBouncerFlag));
        assert!(x.notes.contains(&ParseNote::PrismaSchema));
        assert!(x.params.iter().any(|n| n.name == "connection_limit" && n.effect == ParamEffect::Ignored));
    }

    #[test]
    fn redis_urls() {
        let x = p("rediss://default:n111_tok@eu1-cool-cat-12345.upstash.io:6379");
        assert_eq!(x.kind, Some(DbKind::Redis));
        assert_eq!(x.ssl_mode, Some(SslMode::VerifyFull));
        assert_eq!(x.user.as_deref(), Some("default"));
        assert_eq!(pw(&x), Some("n111_tok"));
        let x = p("redis://:n111_pw@localhost:6380/3");
        assert_eq!(x.user, None);
        assert_eq!(x.database.as_deref(), Some("3"));
        assert_eq!(x.ssl_mode, Some(SslMode::Disable));
        assert_eq!(x.masked, "redis://:****@localhost:6380/3");
        assert!(parse("redis://h/notanumber").is_err());
    }

    #[test]
    fn mongo_urls() {
        let x = p("mongodb+srv://n111_u:n111_p%40w@cluster0.ab1cd.mongodb.net/shop?retryWrites=true&w=majority&appName=Cluster0");
        assert_eq!(x.kind, Some(DbKind::Mongodb));
        assert_eq!(pw(&x), Some("n111_p@w"));
        assert_eq!(x.ssl_mode, Some(SslMode::VerifyFull));
        let uri = x.uri.as_deref().unwrap();
        assert!(uri.starts_with("mongodb+srv://n111_u@cluster0.ab1cd.mongodb.net/shop?"));
        assert!(!uri.contains("n111_p"));
        assert!(x.masked.contains(":****@"));
        let x = p("mongodb://h1:27017,h2:27018/?replicaSet=rs0&authSource=admin");
        assert_eq!(x.auth_source.as_deref(), Some("admin"));
        assert_eq!(x.extra_hosts, ["h2:27018"]);
        assert_eq!(x.ssl_mode, Some(SslMode::Disable));
    }

    #[test]
    fn sqlite_forms() {
        let x = p("file:./dev.db");
        assert_eq!(x.file_path.as_deref(), Some("./dev.db"));
        assert!(x.notes.contains(&ParseNote::RelativePath));
        assert_eq!(p("sqlite:///app.db").file_path.as_deref(), Some("app.db"));
        assert_eq!(p("sqlite:////var/data/app.db").file_path.as_deref(), Some("/var/data/app.db"));
        assert_eq!(p("sqlite+aiosqlite:///./x.sqlite3").file_path.as_deref(), Some("./x.sqlite3"));
        assert_eq!(p("file:///Users/me/a.db").file_path.as_deref(), Some("/Users/me/a.db"));
        assert!(parse("sqlite::memory:").is_err());
    }

    #[test]
    fn unsupported_and_garbage() {
        assert_eq!(parse("sqlserver://localhost:1433;database=x").unwrap_err(), ParseFailure::Unsupported);
        assert_eq!(parse("libsql://my-db.turso.io").unwrap_err(), ParseFailure::Unsupported);
        assert_eq!(parse("https://example.com").unwrap_err(), ParseFailure::NotRecognized);
        assert_eq!(parse("just text").unwrap_err(), ParseFailure::NotRecognized);
        assert_eq!(parse("postgres://u@h:notaport/db").unwrap_err(), ParseFailure::Malformed);
        assert_eq!(parse("postgres://u@[::1/db").unwrap_err(), ParseFailure::Malformed);
        let x = p("cockroachdb://u:p@free-tier.gcp-us-central1.cockroachlabs.cloud:26257/defaultdb?sslmode=verify-full");
        assert_eq!(x.kind, Some(DbKind::Postgres));
        assert!(x.notes.contains(&ParseNote::Cockroach));
    }

    #[test]
    fn placeholders() {
        let x = p("postgresql://postgres:[YOUR-PASSWORD]@db.abcdefghijklmnop.supabase.co:5432/postgres");
        assert!(x.notes.contains(&ParseNote::PlaceholderPassword));
        for v in ["<password>", "your-password", "****", "changeme", "${DB_PASSWORD}", "password"] {
            assert!(is_placeholder(v), "{v}");
        }
        for v in ["n111_real", "s3cr3t!", "hunter2x"] {
            assert!(!is_placeholder(v), "{v}");
        }
    }

    /// The string shapes each provider's docs show (docs/providers.md), with made-up values.
    #[test]
    fn provider_doc_examples() {
        // Supabase: direct, session pooler (5432), transaction pooler (6543).
        let x = p("postgresql://postgres:n111_pw@db.abcdefghijklmnopqrst.supabase.co:5432/postgres");
        assert_eq!((x.kind, x.port, x.user.as_deref()), (Some(DbKind::Postgres), Some(5432), Some("postgres")));
        let x = p("postgres://postgres.abcdefghijklmnopqrst:n111_pw@aws-0-us-east-1.pooler.supabase.com:5432/postgres");
        assert_eq!(x.user.as_deref(), Some("postgres.abcdefghijklmnopqrst"));
        let x = p("postgres://postgres.abcdefghijklmnopqrst:n111_pw@aws-0-us-east-1.pooler.supabase.com:6543/postgres");
        assert_eq!(x.port, Some(6543));
        // Neon: direct and -pooler, sslmode=require&channel_binding=require.
        let x = p("postgresql://alex:n111_pw@ep-cool-darkness-123456-pooler.us-east-2.aws.neon.tech/dbname?sslmode=require&channel_binding=require");
        assert_eq!(x.ssl_mode, Some(SslMode::Require));
        assert_eq!(x.host.as_deref(), Some("ep-cool-darkness-123456-pooler.us-east-2.aws.neon.tech"));
        assert!(!x.masked.contains("n111_pw"));
        // PlanetScale (MySQL), Prisma style.
        let x = p("mysql://n111_user:pscale_pw_n111@aws.connect.psdb.cloud/mydb?sslaccept=strict");
        assert_eq!((x.kind, x.port, x.ssl_mode), (Some(DbKind::Mysql), Some(3306), Some(SslMode::VerifyFull)));
        // Railway TCP proxy.
        let x = p("postgresql://postgres:n111_pw@monorail.proxy.rlwy.net:12345/railway");
        assert_eq!((x.port, x.database.as_deref()), (Some(12345), Some("railway")));
        // Render external URL (port left out).
        let x = p("postgresql://n111_user:n111_pw@dpg-abc123-a.oregon-postgres.render.com/mydb");
        assert_eq!(x.port, Some(5432));
        // Upstash Redis over TLS.
        let x = p("rediss://default:n111_tok@usw1-n111-31234.upstash.io:31234");
        assert_eq!((x.kind, x.ssl_mode), (Some(DbKind::Redis), Some(SslMode::VerifyFull)));
        // MongoDB Atlas SRV.
        let x = p("mongodb+srv://n111_user:n111_pw@cluster0.abcde.mongodb.net/?retryWrites=true&w=majority&appName=Cluster0");
        assert_eq!((x.kind, x.ssl_mode), (Some(DbKind::Mongodb), Some(SslMode::VerifyFull)));
        assert!(!x.uri.as_deref().unwrap().contains("n111_pw"));
    }

    #[test]
    fn looks_like() {
        assert!(looks_like_connection_string("  postgres://u:p@h/db \n".trim()));
        assert!(!looks_like_connection_string("SELECT 1"));
        assert!(!looks_like_connection_string("a\nb"));
        assert!(!looks_like_connection_string("http://example.com"));
    }
}
