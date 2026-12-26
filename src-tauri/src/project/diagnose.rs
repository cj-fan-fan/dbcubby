//! Plain-language explanations of connection failures (1.11.0).
//!
//! [`diagnose`] sorts a failed connection into a category and adds what helps the owner act
//! on it: the provider, where its IP allowlist lives, a fixed host name for a typo, the
//! documentation link. Everything is structured; the window words it (zh / en). The raw
//! error goes along as "technical details" with every password masked.
//!
//! The error itself is not changed: what the agents (MCP) and the history see stays as in
//! 1.10.0. Only the window asks for a diagnosis.

use serde::Serialize;

use super::providers::{self, AllowListPlace, Endpoint, Provider, ProviderInfo};
use crate::drivers::DbKind;
use crate::error::DbError;
use crate::store::config::ConnectionConfig;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Category {
    /// Wrong user name or password.
    Auth,
    /// Supabase's pooler doesn't know the user (`postgres.<project-ref>` expected) or project.
    PoolerTenant,
    /// The host name doesn't resolve.
    HostNotFound,
    /// A Supabase project's host doesn't resolve: probably paused.
    SupabasePaused,
    /// Nothing listens on that port (local database not running, Docker off, wrong port).
    Refused,
    /// No answer in time (IP allowlist, firewall, VPN; a Neon compute waking up).
    Timeout,
    /// The address is IPv6 only and this network has no IPv6 (Supabase direct addresses).
    Ipv6Unreachable,
    /// The server only accepts encrypted connections.
    SslRequired,
    /// `no pg_hba.conf entry for host …, SSL off`: the server may want SSL, or this IP may not
    /// be on its allow list — the message is the same.
    SslOrAllowList,
    /// The database name doesn't exist.
    DatabaseNotFound,
    /// The server (or pooler) has no free connection slots.
    TooManyConnections,
    /// A provider's private-network address (Railway `*.railway.internal`, Render internal).
    InternalHost,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Diagnosis {
    pub category: Category,
    pub kind: DbKind,
    pub provider: Option<Provider>,
    pub endpoint: Option<Endpoint>,
    pub host: Option<String>,
    pub port: Option<u16>,
    /// localhost, 127.0.0.1, ::1, host.docker.internal.
    pub local: bool,
    /// The host name with a provider domain's typo fixed.
    pub suggestion: Option<String>,
    pub allow_list: Option<AllowListPlace>,
    /// [`Category::SslOrAllowList`]: SSL is the likelier cause (the provider requires it), so
    /// it is told first; otherwise the allow list is.
    pub ssl_first: bool,
    /// Official documentation for this case (also listed in docs/providers.md).
    pub docs: Option<&'static str>,
    /// Seconds the connection waited.
    pub timeout_secs: u64,
    /// The raw error (message, detail, code), passwords masked.
    pub technical: String,
}

/// The diagnosis of a failed connection to `cfg`, if the error is one of the known cases.
/// `secrets`: the passwords of this connection, masked in [`Diagnosis::technical`].
pub fn diagnose(cfg: &ConnectionConfig, e: &DbError, secrets: &[&str]) -> Option<Diagnosis> {
    let host = cfg.host.as_deref().map(str::trim).filter(|h| !h.is_empty());
    let info: Option<ProviderInfo> = host.and_then(|h| providers::detect(cfg.kind, h, cfg.port));
    let category = categorize(cfg, info, e)?;
    let provider = info.map(|i| i.provider);
    let docs = docs_for(category, provider);
    let suggestion = (category == Category::HostNotFound).then(|| host.and_then(providers::typo_fix)).flatten();
    Some(Diagnosis {
        category,
        kind: cfg.kind,
        provider,
        endpoint: info.map(|i| i.endpoint),
        host: host.map(str::to_owned),
        port: cfg.port,
        local: host.is_some_and(super::scan::is_local_host),
        suggestion,
        allow_list: matches!(category, Category::Timeout | Category::SslOrAllowList)
            .then(|| provider.and_then(providers::allow_list_place))
            .flatten(),
        ssl_first: info.is_some_and(|i| i.tls.is_some()),
        docs,
        timeout_secs: cfg.connect_timeout().as_secs(),
        technical: technical(e, secrets),
    })
}

fn categorize(cfg: &ConnectionConfig, info: Option<ProviderInfo>, e: &DbError) -> Option<Category> {
    if info.is_some_and(|i| i.endpoint == Endpoint::Internal) {
        return Some(Category::InternalHost);
    }
    let code = e.code.as_deref().unwrap_or("");
    let first = code.split(' ').next().unwrap_or("");
    let text = format!("{}\n{}", e.message, e.detail.as_deref().unwrap_or("")).to_lowercase();
    let has = |needles: &[&str]| needles.iter().any(|n| text.contains(n));
    // Server answers with a code first: they are exact.
    match (cfg.kind, first) {
        (DbKind::Postgres, "28P01") | (DbKind::Mysql, "1045") => return Some(Category::Auth),
        (DbKind::Postgres, "3D000") | (DbKind::Mysql, "1049") => return Some(Category::DatabaseNotFound),
        (DbKind::Postgres, "53300") | (DbKind::Mysql, "1040") => return Some(Category::TooManyConnections),
        (DbKind::Mysql, "3159") => return Some(Category::SslRequired),
        // MongoDB: AuthenticationFailed.
        (DbKind::Mongodb, "18") => return Some(Category::Auth),
        _ => {}
    }
    if has(&["tenant or user not found"]) {
        return Some(Category::PoolerTenant);
    }
    match cfg.kind {
        // pg_hba.conf refuses this host without SSL: no rule for unencrypted connections, or
        // none for this address at all. Both are told.
        DbKind::Postgres if first == "28000" && has(&["no pg_hba.conf entry"]) && has(&["no encryption", "ssl off"]) => {
            return Some(Category::SslOrAllowList)
        }
        DbKind::Postgres if first == "28000" && has(&["no encryption", "ssl off", "ssl required", "sslmode"]) => {
            return Some(Category::SslRequired)
        }
        DbKind::Postgres if has(&["password authentication failed", "sasl authentication failed"]) => return Some(Category::Auth),
        DbKind::Mongodb if has(&["authentication failed", "auth error", "scram failure"]) => return Some(Category::Auth),
        DbKind::Redis if has(&["wrongpass", "noauth", "invalid password", "invalid username-password"]) => return Some(Category::Auth),
        _ => {}
    }
    if has(&["too many connections", "too many clients", "max client connections", "no more connections allowed", "max number of clients", "remaining connection slots"]) {
        return Some(Category::TooManyConnections);
    }
    if has(&["ssl connection is required", "ssl is required", "requires ssl", "requires encryption", "secure transport required"]) {
        return Some(Category::SslRequired);
    }
    if has(&[
        "failed to lookup address",
        "nodename nor servname",
        "name or service not known",
        "no such host",
        "could not translate host name",
        "dns error",
        "no record found",
        "temporary failure in name resolution",
        "name resolution",
    ]) {
        return Some(match info {
            Some(i) if i.provider == Provider::Supabase && i.endpoint == Endpoint::Direct => Category::SupabasePaused,
            _ => Category::HostNotFound,
        });
    }
    if has(&["network is unreachable", "no route to host", "os error 51", "os error 65", "host is unreachable"]) {
        let v6 = info.is_some_and(|i| i.ipv6_only) || cfg.host.as_deref().is_some_and(|h| h.contains(':'));
        return Some(if v6 { Category::Ipv6Unreachable } else { Category::Timeout });
    }
    if has(&["connection refused", "os error 61", "os error 111", "actively refused"]) {
        return Some(Category::Refused);
    }
    // The drivers' own timeout message is in the window's language, as is this diagnosis.
    let ours = tr!(DRIVERS_CONNECTION_TIMED_OUT_TIMEOUT_S, timeout = cfg.connect_timeout().as_secs()).to_lowercase();
    if has(&["timed out", "timeout", "os error 60"]) || text.contains(&ours) {
        // An IPv6-only address on an IPv4 network may also just hang.
        return Some(Category::Timeout);
    }
    None
}

/// Every link [`diagnose`] may give (the only pages the window may ask to open).
pub const DOC_LINKS: [&str; 13] = [
    "https://supabase.com/docs/guides/platform/upgrading",
    "https://supabase.com/docs/guides/troubleshooting/tenant-or-user-not-found",
    "https://supabase.com/docs/guides/database/connecting-to-postgres",
    "https://supabase.com/docs/guides/platform/network-restrictions",
    "https://neon.com/docs/introduction/ip-allow",
    "https://www.mongodb.com/docs/atlas/security/ip-access-list/",
    "https://upstash.com/docs/redis/features/security",
    "https://render.com/docs/postgresql-creating-connecting",
    "https://planetscale.com/docs/vitess/connecting/secure-connections",
    "https://docs.railway.com/reference/private-networking",
    "https://render.com/docs/private-network",
    "https://neon.com/docs/connect/connection-pooling",
    "https://neon.com/docs/introduction/scale-to-zero",
];

fn docs_for(category: Category, provider: Option<Provider>) -> Option<&'static str> {
    use Category::*;
    use Provider::*;
    Some(match (category, provider?) {
        (SupabasePaused, _) => "https://supabase.com/docs/guides/platform/upgrading",
        (PoolerTenant, Supabase) => "https://supabase.com/docs/guides/troubleshooting/tenant-or-user-not-found",
        (Ipv6Unreachable, Supabase) => "https://supabase.com/docs/guides/database/connecting-to-postgres",
        (Timeout, Supabase) => "https://supabase.com/docs/guides/platform/network-restrictions",
        (Timeout, Neon) => "https://neon.com/docs/introduction/ip-allow",
        (Timeout, Atlas) => "https://www.mongodb.com/docs/atlas/security/ip-access-list/",
        (Timeout, Upstash) => "https://upstash.com/docs/redis/features/security",
        (Timeout, Render) => "https://render.com/docs/postgresql-creating-connecting",
        (Timeout, PlanetScale) => "https://planetscale.com/docs/vitess/connecting/secure-connections",
        (InternalHost, Railway) => "https://docs.railway.com/reference/private-networking",
        (InternalHost, Render) => "https://render.com/docs/private-network",
        (TooManyConnections, Supabase) => "https://supabase.com/docs/guides/database/connecting-to-postgres",
        (TooManyConnections, Neon) => "https://neon.com/docs/connect/connection-pooling",
        _ => return None,
    })
}

/// The raw error for "technical details": message, detail and code, with the connection's
/// passwords and any `scheme://user:secret@` or `password=secret` masked.
pub fn technical(e: &DbError, secrets: &[&str]) -> String {
    let mut parts = vec![e.message.clone()];
    if let Some(d) = e.detail.as_deref().filter(|d| !d.is_empty() && *d != e.message) {
        parts.push(d.to_owned());
    }
    if let Some(c) = e.code.as_deref().filter(|c| !c.is_empty()) {
        parts.push(format!("code {c}"));
    }
    let mut text = mask_urls(&parts.join("\n"));
    for s in secrets {
        if !s.is_empty() {
            text = text.replace(s, "****");
            // Percent-encoded forms of the same password, as in a URL.
            let enc = percent_encode(s);
            if enc != *s {
                text = text.replace(&enc, "****");
            }
        }
    }
    text
}

fn percent_encode(s: &str) -> String {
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

/// `scheme://user:secret@host` → `scheme://user:****@host`; `password=secret` → `password=****`.
pub fn mask_urls(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(i) = rest.find("://") {
        let (head, tail) = rest.split_at(i + 3);
        out.push_str(head);
        let end = tail.find(|c: char| c.is_whitespace() || c == '"' || c == '\'').unwrap_or(tail.len());
        let auth_end = tail[..end].rfind('@');
        match auth_end {
            Some(at) if tail[..at].contains(':') => {
                let colon = tail[..at].find(':').unwrap_or(at);
                out.push_str(&tail[..colon]);
                out.push_str(":****");
                rest = &tail[at..];
            }
            _ => rest = tail,
        }
    }
    out.push_str(rest);
    // libpq / ODBC style `password=…` (up to a space, `;` or quote).
    let lower = out.to_ascii_lowercase();
    let mut res = String::with_capacity(out.len());
    let mut i = 0;
    let bytes = out.as_bytes();
    while i < out.len() {
        let hit = ["password=", "pwd="].iter().find(|k| lower[i..].starts_with(**k)).copied();
        match hit {
            Some(k) => {
                res.push_str(&out[i..i + k.len()]);
                let mut j = i + k.len();
                while j < out.len() && !matches!(bytes[j], b' ' | b';' | b'&' | b'"' | b'\'' | b'\n') {
                    j += 1;
                }
                if j > i + k.len() {
                    res.push_str("****");
                }
                i = j;
            }
            None => {
                let ch = out[i..].chars().next().unwrap_or(' ');
                res.push(ch);
                i += ch.len_utf8();
            }
        }
    }
    res
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::config::Environment;

    fn cfg(kind: DbKind, host: &str, port: Option<u16>) -> ConnectionConfig {
        ConnectionConfig {
            id: String::new(),
            name: "t".into(),
            kind,
            color: None,
            environment: Environment::Dev,
            host: Some(host.into()),
            port,
            user: None,
            database: None,
            ssl_mode: None,
            save_password: true,
            show_system_databases: false,
            file_path: None,
            uri: None,
            auth_source: None,
            key_separator: None,
            ssh: None,
            tls: None,
            connect_timeout_secs: None,
            manual_commit: None,
            transaction_pool: None,
            redis: None,
        }
    }

    fn err(message: &str, detail: Option<&str>, code: Option<&str>) -> DbError {
        let mut e = DbError::connection(message);
        e.detail = detail.map(str::to_owned);
        e.code = code.map(str::to_owned);
        e
    }

    fn cat(c: &ConnectionConfig, e: &DbError) -> Option<Category> {
        diagnose(c, e, &[]).map(|d| d.category)
    }

    #[test]
    fn categories() {
        let pg = cfg(DbKind::Postgres, "localhost", Some(5432));
        assert_eq!(cat(&pg, &err("Wrong database password", Some("password authentication failed for user \"x\""), Some("28P01"))), Some(Category::Auth));
        assert_eq!(cat(&pg, &err("x", None, Some("3D000"))), Some(Category::DatabaseNotFound));
        assert_eq!(cat(&pg, &err("x", None, Some("53300"))), Some(Category::TooManyConnections));
        let refused = err("Can’t connect to PostgreSQL localhost:5432", Some("error connecting to server: Connection refused (os error 61)"), None);
        let d = diagnose(&pg, &refused, &[]).unwrap();
        assert_eq!((d.category, d.local), (Category::Refused, true));
        let my = cfg(DbKind::Mysql, "127.0.0.1", None);
        assert_eq!(cat(&my, &err("x", None, Some("1045 (28000)"))), Some(Category::Auth));
        assert_eq!(cat(&my, &err("x", None, Some("1049"))), Some(Category::DatabaseNotFound));
        assert_eq!(cat(&my, &err("x", None, Some("1040"))), Some(Category::TooManyConnections));
        assert_eq!(cat(&my, &err("x", None, Some("3159"))), Some(Category::SslRequired));
        let redis = cfg(DbKind::Redis, "localhost", None);
        assert_eq!(cat(&redis, &err("WRONGPASS invalid username-password pair or user is disabled.", None, None)), Some(Category::Auth));
        assert_eq!(cat(&redis, &err("NOAUTH Authentication required.", None, None)), Some(Category::Auth));
        let mongo = cfg(DbKind::Mongodb, "localhost", None);
        assert_eq!(cat(&mongo, &err("Authentication failed.", None, Some("18"))), Some(Category::Auth));

        // Host typo on a provider domain.
        let neon = cfg(DbKind::Postgres, "ep-cool-123.us-east-2.aws.neon.tehc", None);
        let d = diagnose(&neon, &err("x", Some("failed to lookup address information: nodename nor servname provided, or not known"), None), &[]).unwrap();
        assert_eq!(d.category, Category::HostNotFound);
        assert_eq!(d.suggestion.as_deref(), Some("ep-cool-123.us-east-2.aws.neon.tech"));
        // Supabase direct address that doesn't resolve: paused.
        let sb = cfg(DbKind::Postgres, "db.abcdefghijklmnopqrst.supabase.co", None);
        assert_eq!(cat(&sb, &err("x", Some("failed to lookup address information"), None)), Some(Category::SupabasePaused));
        assert_eq!(cat(&sb, &err("x", Some("Network is unreachable (os error 51)"), None)), Some(Category::Ipv6Unreachable));
        // Timeouts point to the allowlist.
        let atlas = cfg(DbKind::Mongodb, "cluster0.ab1cd.mongodb.net", None);
        let d = diagnose(&atlas, &err("Server selection timeout: No available servers", None, None), &[]).unwrap();
        assert_eq!((d.category, d.allow_list), (Category::Timeout, Some(AllowListPlace::AtlasNetworkAccess)));
        assert!(d.docs.unwrap().contains("ip-access-list"));
        let neon = cfg(DbKind::Postgres, "ep-cool-123.us-east-2.aws.neon.tech", None);
        let d = diagnose(&neon, &err("x", Some(&tr!(DRIVERS_CONNECTION_TIMED_OUT_TIMEOUT_S, timeout = 30)), None), &[]).unwrap();
        assert_eq!((d.category, d.timeout_secs), (Category::Timeout, 30));
        // pg_hba.conf refusing an unencrypted connection: SSL or the allow list.
        let hba = err("x", Some("FATAL: no pg_hba.conf entry for host \"203.0.113.9\", user \"app\", database \"app\", SSL off"), Some("28000"));
        let d = diagnose(&neon, &hba, &[]).unwrap();
        assert_eq!((d.category, d.ssl_first, d.allow_list), (Category::SslOrAllowList, true, Some(AllowListPlace::NeonIpAllow)));
        let own = cfg(DbKind::Postgres, "db.example.org", None);
        let d = diagnose(&own, &hba, &[]).unwrap();
        assert_eq!((d.category, d.ssl_first), (Category::SslOrAllowList, false));
        let plain = err("x", Some("FATAL: connection requires encryption, SSL off"), Some("28000"));
        assert_eq!(cat(&own, &plain), Some(Category::SslRequired));
        // Pooler user name.
        let pool = cfg(DbKind::Postgres, "aws-0-eu-central-1.pooler.supabase.com", Some(5432));
        assert_eq!(cat(&pool, &err("db error: FATAL: Tenant or user not found", None, Some("XX000"))), Some(Category::PoolerTenant));
        // Private network.
        let rw = cfg(DbKind::Postgres, "postgres.railway.internal", None);
        assert_eq!(cat(&rw, &err("anything", None, None)), Some(Category::InternalHost));
        // Unknown errors: no diagnosis.
        assert_eq!(cat(&pg, &err("syntax error", None, Some("42601"))), None);
    }

    #[test]
    fn every_docs_link_is_listed() {
        use Category::*;
        let cats = [Auth, PoolerTenant, HostNotFound, SupabasePaused, Refused, Timeout, Ipv6Unreachable, SslRequired, DatabaseNotFound, TooManyConnections, InternalHost];
        let provs = [Provider::Supabase, Provider::Neon, Provider::PlanetScale, Provider::Railway, Provider::Render, Provider::Upstash, Provider::Atlas, Provider::Cockroach];
        for c in cats {
            for p in provs {
                if let Some(l) = docs_for(c, Some(p)) {
                    assert!(DOC_LINKS.contains(&l), "{l}");
                }
            }
        }
    }

    #[test]
    fn technical_details_mask_passwords() {
        let e = err(
            "can't connect",
            Some("postgres://ann:n111_secret%40x@db/app failed; password=n111_kv host=x; pwd=n111_odbc"),
            Some("08001"),
        );
        let t = technical(&e, &["n111_secret@x", "n111_plain"]);
        assert!(!t.contains("n111_secret") && !t.contains("n111_kv") && !t.contains("n111_odbc"), "{t}");
        assert!(t.contains("postgres://ann:****@db/app") && t.contains("code 08001"), "{t}");
        let e = err("auth failed for n111_plain", None, None);
        assert_eq!(technical(&e, &["n111_plain"]), "auth failed for ****");
    }
}
