//! Hosting providers recognised by host name (1.11.0): Supabase, Neon, PlanetScale, Railway,
//! Render, Upstash, MongoDB Atlas. Every rule here comes from the provider's own documentation;
//! the links are in `docs/providers.md`.
//!
//! What it decides:
//! - the TLS level a new connection gets ([`TlsPolicy`]): full verification when the provider's
//!   certificates come from a public CA, `require` when they do not (Supabase's own CA, Railway's
//!   and Render's self-signed / provider-managed certificates). Never weaker than what the string
//!   asked for, and hosts of no provider are left exactly as in 1.10.0;
//! - which endpoint it is (direct, session pooler, transaction pooler, private-network only);
//! - near misses of the providers' domains (`supabse.co`), for "host not found".

use serde::Serialize;

use crate::drivers::DbKind;
use crate::store::config::SslMode;

/// The providers' own pages about their built-in backups (1.12.0, checked 2026-12-13; the
/// facts are in `docs/providers.md`). The backup tab links to these, and only these are opened.
pub const BACKUP_DOC_LINKS: [&str; 7] = [
    "https://supabase.com/docs/guides/platform/backups",
    "https://neon.com/docs/introduction/branch-restore",
    "https://planetscale.com/docs/postgres/backups",
    "https://docs.railway.com/reference/backups",
    "https://render.com/docs/postgresql-backups",
    "https://upstash.com/docs/redis/features/backup",
    "https://www.mongodb.com/docs/atlas/backup-restore-cluster/",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Provider {
    Supabase,
    Neon,
    PlanetScale,
    Railway,
    Render,
    Upstash,
    Atlas,
    /// CockroachDB Cloud: connected as PostgreSQL (noted in the UI), no TLS rule of its own.
    Cockroach,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Endpoint {
    /// Straight to the database server.
    Direct,
    /// Supabase shared pooler (Supavisor), session mode (port 5432).
    SessionPooler,
    /// Transaction pooling: Supabase shared pooler 6543, Supabase dedicated pooler 6543,
    /// Neon `-pooler`. No session state, no named prepared statements between transactions.
    TransactionPooler,
    /// The provider's public TCP proxy (Railway `*.proxy.rlwy.net`).
    PublicProxy,
    /// Only reachable from inside the provider's private network (Railway
    /// `*.railway.internal`, Render's internal host names without a domain).
    Internal,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum TlsPolicy {
    /// Certificates from a public CA: verify chain and host name.
    VerifyFull,
    /// Certificates not from a public CA: encrypt (`require`); verifying needs the provider's
    /// CA file.
    RequireOnly,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderInfo {
    pub provider: Provider,
    pub endpoint: Endpoint,
    /// `None`: the provider has no TLS rule for this kind (behaves as 1.10.0).
    pub tls: Option<TlsPolicy>,
    /// Supabase direct connection: IPv6 only unless the project has the IPv4 add-on.
    pub ipv6_only: bool,
}

fn ends_with_domain(host: &str, domain: &str) -> bool {
    host == domain || host.ends_with(&format!(".{domain}"))
}

/// Addresses that several projects or clusters share: the account says which one it is.
/// - Supabase's shared pooler, `postgres.<project>`:
///   <https://supabase.com/docs/guides/database/connecting-to-postgres>
/// - PlanetScale, whose passwords are each for one branch (MySQL: an account made with it;
///   PostgreSQL: `<role>.<branch>`): <https://planetscale.com/docs/vitess/connecting/connection-strings>,
///   <https://planetscale.com/docs/postgres/connecting>
/// - TiDB Cloud's shared gateways, `<prefix>.<account>`:
///   <https://docs.pingcap.com/tidbcloud/select-cluster-tier/#user-name-prefix>
/// - Prisma Postgres (`db.prisma.io`, `pooled.db.prisma.io`), whose account is the same in every
///   credential of a database, so another one is another database:
///   <https://www.prisma.io/docs/postgres/database/direct-connections>
const SHARED_BY_PROJECTS: [&str; 4] = ["pooler.supabase.com", "psdb.cloud", "tidbcloud.com", "db.prisma.io"];

pub fn shared_by_projects(host: &str) -> bool {
    let h = host.trim().trim_end_matches('.').to_ascii_lowercase();
    SHARED_BY_PROJECTS.iter().any(|d| ends_with_domain(&h, d))
}

/// The provider of `host`, if any.
pub fn detect(kind: DbKind, host: &str, port: Option<u16>) -> Option<ProviderInfo> {
    let h = host.trim().trim_end_matches('.').to_ascii_lowercase();
    if h.is_empty() || h.starts_with('/') {
        return None;
    }
    let info = |provider, endpoint, tls| {
        Some(ProviderInfo {
            provider,
            endpoint,
            tls,
            ipv6_only: false,
        })
    };
    let pg = kind == DbKind::Postgres;
    if ends_with_domain(&h, "pooler.supabase.com") {
        // Port 5432 = session mode, 6543 = transaction mode.
        let ep = if port == Some(6543) {
            Endpoint::TransactionPooler
        } else {
            Endpoint::SessionPooler
        };
        return info(Provider::Supabase, ep, pg.then_some(TlsPolicy::RequireOnly));
    }
    if ends_with_domain(&h, "supabase.co") {
        // db.<ref>.supabase.co: 5432 direct (IPv6 on Free / Pro without the add-on),
        // 6543 the dedicated pooler (transaction mode).
        let dedicated = port == Some(6543);
        return Some(ProviderInfo {
            provider: Provider::Supabase,
            endpoint: if dedicated {
                Endpoint::TransactionPooler
            } else {
                Endpoint::Direct
            },
            tls: pg.then_some(TlsPolicy::RequireOnly),
            ipv6_only: h.starts_with("db."),
        });
    }
    if ends_with_domain(&h, "neon.tech") || ends_with_domain(&h, "neon.build") {
        let first = h.split('.').next().unwrap_or("");
        let ep = if first.ends_with("-pooler") {
            Endpoint::TransactionPooler
        } else {
            Endpoint::Direct
        };
        return info(Provider::Neon, ep, pg.then_some(TlsPolicy::VerifyFull));
    }
    if ends_with_domain(&h, "psdb.cloud") {
        let tls = matches!(kind, DbKind::Mysql | DbKind::Postgres).then_some(TlsPolicy::VerifyFull);
        return info(Provider::PlanetScale, Endpoint::Direct, tls);
    }
    if ends_with_domain(&h, "railway.internal") {
        return info(Provider::Railway, Endpoint::Internal, None);
    }
    if ends_with_domain(&h, "rlwy.net") || ends_with_domain(&h, "railway.app") {
        // Railway's Postgres image makes its own CA (railwayapp-templates/postgres-ssl).
        return info(Provider::Railway, Endpoint::PublicProxy, pg.then_some(TlsPolicy::RequireOnly));
    }
    if ends_with_domain(&h, "render.com") {
        // External connections always use TLS with Render-managed certificates; Render
        // documents sslmode=require.
        let tls = matches!(kind, DbKind::Postgres | DbKind::Redis).then_some(TlsPolicy::RequireOnly);
        return info(Provider::Render, Endpoint::Direct, tls);
    }
    if is_render_internal(&h) {
        return info(Provider::Render, Endpoint::Internal, None);
    }
    if ends_with_domain(&h, "upstash.io") {
        let tls = (kind == DbKind::Redis).then_some(TlsPolicy::VerifyFull);
        return info(Provider::Upstash, Endpoint::Direct, tls);
    }
    if ends_with_domain(&h, "mongodb.net") {
        let tls = (kind == DbKind::Mongodb).then_some(TlsPolicy::VerifyFull);
        return info(Provider::Atlas, Endpoint::Direct, tls);
    }
    if ends_with_domain(&h, "cockroachlabs.cloud") {
        return info(Provider::Cockroach, Endpoint::Direct, None);
    }
    None
}

/// Render's internal host names: `dpg-<id>-a` (Postgres), `red-<id>` (Key Value), no domain.
fn is_render_internal(h: &str) -> bool {
    if h.contains('.') {
        return false;
    }
    let id = h
        .strip_prefix("dpg-")
        .or_else(|| h.strip_prefix("red-"));
    id.is_some_and(|rest| {
        rest.len() >= 10 && rest.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
    })
}

fn strength(m: SslMode) -> u8 {
    match m {
        SslMode::Disable => 0,
        SslMode::Prefer => 1,
        SslMode::Require => 2,
        SslMode::VerifyCa => 3,
        SslMode::VerifyFull => 4,
    }
}

/// The TLS level for a new connection to this provider. `asked`: what the connection
/// string (or the user) chose. Never weaker than `asked`.
pub fn ssl_for(policy: TlsPolicy, asked: Option<SslMode>) -> SslMode {
    let wanted = match policy {
        TlsPolicy::VerifyFull => SslMode::VerifyFull,
        TlsPolicy::RequireOnly => SslMode::Require,
    };
    match asked {
        Some(a) if strength(a) >= strength(wanted) => a,
        _ => wanted,
    }
}

/// Is this profile's PostgreSQL address a transaction pooler? The explicit setting wins;
/// otherwise Supabase 6543 and Neon `-pooler` hosts.
pub fn transaction_pooled(kind: DbKind, host: Option<&str>, port: Option<u16>, explicit: Option<bool>) -> bool {
    if kind != DbKind::Postgres {
        return false;
    }
    if let Some(e) = explicit {
        return e;
    }
    host.and_then(|h| detect(kind, h, port))
        .is_some_and(|i| i.endpoint == Endpoint::TransactionPooler)
}

/// Neon computes scale to zero after 5 minutes idle and wake on the next connection; the
/// default connect timeout is raised for them (when the user has not set one).
pub fn wakes_on_connect(kind: DbKind, host: Option<&str>) -> bool {
    host.and_then(|h| detect(kind, h, None))
        .is_some_and(|i| i.provider == Provider::Neon)
}

/// Default connect timeout for a host that may need waking up (seconds).
pub const WAKE_TIMEOUT_SECS: u32 = 30;

/// Provider domains, for spotting typos in a host name that does not resolve.
const DOMAINS: [&str; 10] = [
    "pooler.supabase.com",
    "supabase.co",
    "neon.tech",
    "psdb.cloud",
    "proxy.rlwy.net",
    "render.com",
    "upstash.io",
    "mongodb.net",
    "railway.app",
    "cockroachlabs.cloud",
];

fn edit_distance(a: &str, b: &str) -> usize {
    // Optimal string alignment (Levenshtein plus adjacent swaps).
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let mut d = vec![vec![0usize; b.len() + 1]; a.len() + 1];
    for (i, row) in d.iter_mut().enumerate() {
        row[0] = i;
    }
    for (j, cell) in d[0].iter_mut().enumerate() {
        *cell = j;
    }
    for i in 1..=a.len() {
        for j in 1..=b.len() {
            let cost = usize::from(a[i - 1] != b[j - 1]);
            d[i][j] = (d[i - 1][j] + 1).min(d[i][j - 1] + 1).min(d[i - 1][j - 1] + cost);
            if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                d[i][j] = d[i][j].min(d[i - 2][j - 2] + 1);
            }
        }
    }
    d[a.len()][b.len()]
}

/// `host` with a near-miss provider domain corrected (`db.x.supabse.co` → `db.x.supabase.co`),
/// when it looks like a typo of one. `None` for hosts that already end in a provider domain.
pub fn typo_fix(host: &str) -> Option<String> {
    let h = host.trim().trim_end_matches('.').to_ascii_lowercase();
    if DOMAINS.iter().any(|d| ends_with_domain(&h, d)) {
        return None;
    }
    let labels: Vec<&str> = h.split('.').collect();
    let mut best: Option<(usize, String)> = None;
    for d in DOMAINS {
        let n = d.split('.').count();
        if labels.len() < n {
            continue;
        }
        let tail = labels[labels.len() - n..].join(".");
        let dist = edit_distance(&tail, d);
        // Short domains allow one edit, longer ones two.
        let limit = if d.len() <= 10 { 1 } else { 2 };
        if dist > 0 && dist <= limit && best.as_ref().is_none_or(|(b, _)| dist < *b) {
            let head = labels[..labels.len() - n].join(".");
            let fixed = if head.is_empty() { d.to_owned() } else { format!("{head}.{d}") };
            best = Some((dist, fixed));
        }
    }
    best.map(|(_, f)| f)
}

/// Where in the provider's dashboard to allow this computer's IP address.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum AllowListPlace {
    /// Supabase: Database Settings › Network Restrictions.
    SupabaseNetworkRestrictions,
    /// Neon: project Settings › Network security (IP Allow).
    NeonIpAllow,
    /// PlanetScale: the password's IP restrictions.
    PlanetScalePassword,
    /// Render: the database's Info / Networking › Access Control.
    RenderAccessControl,
    /// Upstash: database Details › Configuration › IP Allowlist.
    UpstashAllowlist,
    /// Atlas: Security › Network Access › IP Access List.
    AtlasNetworkAccess,
}

pub fn allow_list_place(p: Provider) -> Option<AllowListPlace> {
    Some(match p {
        Provider::Supabase => AllowListPlace::SupabaseNetworkRestrictions,
        Provider::Neon => AllowListPlace::NeonIpAllow,
        Provider::PlanetScale => AllowListPlace::PlanetScalePassword,
        Provider::Render => AllowListPlace::RenderAccessControl,
        Provider::Upstash => AllowListPlace::UpstashAllowlist,
        Provider::Atlas => AllowListPlace::AtlasNetworkAccess,
        Provider::Railway | Provider::Cockroach => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn supabase_endpoints() {
        let d = detect(DbKind::Postgres, "db.abcdefghijklmnopqrst.supabase.co", Some(5432)).unwrap();
        assert_eq!((d.provider, d.endpoint), (Provider::Supabase, Endpoint::Direct));
        assert!(d.ipv6_only);
        assert_eq!(d.tls, Some(TlsPolicy::RequireOnly));
        let d = detect(DbKind::Postgres, "aws-0-eu-central-1.pooler.supabase.com", Some(5432)).unwrap();
        assert_eq!(d.endpoint, Endpoint::SessionPooler);
        assert!(!d.ipv6_only);
        let d = detect(DbKind::Postgres, "aws-1-us-east-1.pooler.supabase.com", Some(6543)).unwrap();
        assert_eq!(d.endpoint, Endpoint::TransactionPooler);
        let d = detect(DbKind::Postgres, "db.abcdefghijklmnopqrst.supabase.co", Some(6543)).unwrap();
        assert_eq!(d.endpoint, Endpoint::TransactionPooler);
    }

    #[test]
    fn others() {
        let n = detect(DbKind::Postgres, "ep-cool-darkness-123456-pooler.us-east-2.aws.neon.tech", None).unwrap();
        assert_eq!((n.provider, n.endpoint, n.tls), (Provider::Neon, Endpoint::TransactionPooler, Some(TlsPolicy::VerifyFull)));
        let n = detect(DbKind::Postgres, "ep-cool-darkness-123456.us-east-2.aws.neon.tech", None).unwrap();
        assert_eq!(n.endpoint, Endpoint::Direct);
        assert_eq!(detect(DbKind::Mysql, "aws.connect.psdb.cloud", None).unwrap().tls, Some(TlsPolicy::VerifyFull));
        assert_eq!(detect(DbKind::Postgres, "postgres.railway.internal", None).unwrap().endpoint, Endpoint::Internal);
        let r = detect(DbKind::Postgres, "shuttle.proxy.rlwy.net", Some(15140)).unwrap();
        assert_eq!((r.endpoint, r.tls), (Endpoint::PublicProxy, Some(TlsPolicy::RequireOnly)));
        // Railway Redis behind the proxy: no TLS rule (the template has no TLS).
        assert_eq!(detect(DbKind::Redis, "shuttle.proxy.rlwy.net", None).unwrap().tls, None);
        assert_eq!(detect(DbKind::Postgres, "dpg-abc123def456ghi-a.oregon-postgres.render.com", None).unwrap().tls, Some(TlsPolicy::RequireOnly));
        assert_eq!(detect(DbKind::Postgres, "dpg-abc123def456ghi-a", None).unwrap().endpoint, Endpoint::Internal);
        assert_eq!(detect(DbKind::Redis, "red-abc123def456ghij", None).unwrap().endpoint, Endpoint::Internal);
        assert_eq!(detect(DbKind::Redis, "eu1-cool-cat-12345.upstash.io", None).unwrap().tls, Some(TlsPolicy::VerifyFull));
        assert_eq!(detect(DbKind::Mongodb, "cluster0.ab1cd.mongodb.net", None).unwrap().tls, Some(TlsPolicy::VerifyFull));
        assert!(detect(DbKind::Postgres, "localhost", None).is_none());
        assert!(detect(DbKind::Postgres, "db.example.com", None).is_none());
        assert!(detect(DbKind::Postgres, "evil-supabase.co.example.com", None).is_none());
        assert!(detect(DbKind::Postgres, "notsupabase.co", None).is_none());
    }

    #[test]
    fn tls_never_weaker() {
        assert_eq!(ssl_for(TlsPolicy::VerifyFull, None), SslMode::VerifyFull);
        assert_eq!(ssl_for(TlsPolicy::VerifyFull, Some(SslMode::Require)), SslMode::VerifyFull);
        assert_eq!(ssl_for(TlsPolicy::RequireOnly, Some(SslMode::Prefer)), SslMode::Require);
        assert_eq!(ssl_for(TlsPolicy::RequireOnly, Some(SslMode::Disable)), SslMode::Require);
        // The string asked for more: kept.
        assert_eq!(ssl_for(TlsPolicy::RequireOnly, Some(SslMode::VerifyFull)), SslMode::VerifyFull);
    }

    #[test]
    fn pooled_and_waking() {
        assert!(transaction_pooled(DbKind::Postgres, Some("aws-0-x.pooler.supabase.com"), Some(6543), None));
        assert!(!transaction_pooled(DbKind::Postgres, Some("aws-0-x.pooler.supabase.com"), Some(5432), None));
        assert!(transaction_pooled(DbKind::Postgres, Some("localhost"), Some(6432), Some(true)));
        assert!(!transaction_pooled(DbKind::Postgres, Some("ep-x-pooler.a.neon.tech"), None, Some(false)));
        assert!(wakes_on_connect(DbKind::Postgres, Some("ep-x.us-east-2.aws.neon.tech")));
        assert!(!wakes_on_connect(DbKind::Postgres, Some("localhost")));
    }

    #[test]
    fn typos() {
        assert_eq!(typo_fix("db.abc.supabse.co").as_deref(), Some("db.abc.supabase.co"));
        assert_eq!(typo_fix("aws-0-eu.pooler.supabase.cmo").as_deref(), Some("aws-0-eu.pooler.supabase.com"));
        assert_eq!(typo_fix("ep-x.us-east-2.aws.neon.tehc").as_deref(), Some("ep-x.us-east-2.aws.neon.tech"));
        assert_eq!(typo_fix("cluster0.ab1cd.mongdb.net").as_deref(), Some("cluster0.ab1cd.mongodb.net"));
        assert_eq!(typo_fix("db.abc.supabase.co"), None);
        assert_eq!(typo_fix("db.example.com"), None);
        assert_eq!(typo_fix("localhost"), None);
    }
}
