//! Checks that work the same for every kind: how the server is reached, passwords, TLS,
//! backups, and the project folder.

#![deny(clippy::indexing_slicing, clippy::string_slice, clippy::unwrap_used, clippy::expect_used)]

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use super::classify::{self, Reach, Side};
use super::model::{CheckResult, Finding, Level, Reason, Target};
use super::project::{self, KeyKind, Limits};
use super::{by_reach, Ctx, Out, Session};
use crate::drivers::DbKind;
use crate::store::config::{ConnectionConfig, Environment};

/// How the server is reached: from the address, or by resolving the name (the same lookup the
/// connection makes; nothing is sent to the server). Unresolvable: public (can't tell).
pub async fn reach(cfg: &ConnectionConfig) -> Reach {
    let host = if cfg.kind == DbKind::Mongodb {
        cfg.uri.as_deref().and_then(mongo_first_host).or_else(|| cfg.host.clone())
    } else {
        cfg.host.clone()
    }
    .unwrap_or_else(|| "localhost".to_owned());
    if let Some(r) = classify::host_reach(&host) {
        return r;
    }
    let port = cfg.port.unwrap_or(0);
    let lookup = tokio::time::timeout(Duration::from_secs(2), tokio::net::lookup_host((host.as_str(), port))).await;
    let ips: Option<Vec<std::net::IpAddr>> = match lookup {
        Ok(Ok(addrs)) => Some(addrs.map(|a| a.ip()).collect()),
        _ => None,
    };
    match ips {
        Some(ips) => classify::resolved_reach(&ips),
        None => Reach::Public,
    }
}

/// The first host of a MongoDB connection string.
fn mongo_first_host(uri: &str) -> Option<String> {
    let rest = uri.strip_prefix("mongodb+srv://").or_else(|| uri.strip_prefix("mongodb://"))?;
    let rest = rest.split(['/', '?']).next()?;
    let hosts = rest.rsplit_once('@').map(|(_, h)| h).unwrap_or(rest);
    let first = hosts.split(',').next()?;
    let host = if first.starts_with('[') {
        first.split(']').next().map(|h| h.trim_start_matches('['))?
    } else {
        first.rsplit_once(':').map(|(h, _)| h).unwrap_or(first)
    };
    Some(host.to_owned()).filter(|h| !h.is_empty())
}

/// Whether a MongoDB connection uses TLS (the setting, or the connection string).
pub fn mongo_tls(cfg: &ConnectionConfig) -> bool {
    if crate::connect::tls_in_use(cfg) {
        return true;
    }
    let Some(uri) = cfg.uri.as_deref() else { return false };
    let q = uri.split_once('?').map(|(_, q)| q.to_ascii_lowercase()).unwrap_or_default();
    let on = q.split('&').any(|p| p == "tls=true" || p == "ssl=true");
    let off = q.split('&').any(|p| p == "tls=false" || p == "ssl=false");
    on || (uri.starts_with("mongodb+srv://") && !off)
}

fn reach_code(r: Reach) -> &'static str {
    match r {
        Reach::Local => "local",
        Reach::Private => "private",
        Reach::Tunnel => "tunnel",
        Reach::Public => "public",
    }
}

fn provider_code(ctx: &Ctx) -> Option<String> {
    ctx.provider.as_ref().and_then(|p| serde_json::to_value(p.provider).ok()).and_then(|v| v.as_str().map(str::to_owned))
}

/// no_password (MongoDB / Redis), default_password, public_exposed, no_tls.
pub fn access(ctx: &Ctx) -> Out {
    let mut out = Out::default();
    let kind = ctx.kind();
    if kind == DbKind::Sqlite {
        return out;
    }
    let setting = || Target { setting: ctx.server_bind.as_ref().map(|_| "bind".to_owned()), ..Default::default() };
    let with_common = |f: Finding| {
        let mut f = f.fact("reach", reach_code(ctx.reach));
        if let Some(b) = &ctx.server_bind {
            f = f.fact("bind", b.clone());
        }
        if let Some(p) = provider_code(ctx) {
            f = f.fact("provider", p);
        }
        f
    };
    if matches!(kind, DbKind::Redis | DbKind::Mongodb) {
        match ctx.open_access {
            Some(true) => {
                let mut f = with_common(Finding::new("no_password", by_reach(ctx.reach), setting()));
                if let Some(u) = &ctx.extra.open_user {
                    f = f.fact("user", u.clone());
                }
                out.found("no_password", vec![f], None, None);
            }
            Some(false) => {
                out.found("no_password", Vec::new(), None, None);
            }
            None => out.not_checked("no_password", Reason::Unreadable, None),
        }
    }
    if ctx.default_password {
        let f = with_common(Finding::new("default_password", by_reach(ctx.reach), Target::default()));
        out.found("default_password", vec![f], None, None);
    } else {
        let r = out.found("default_password", Vec::new(), None, None);
        if !ctx.has_password {
            r.notes.push("no_saved_password".to_owned());
        }
    }
    // Exposed: public address and (no password, or no TLS).
    let open = ctx.open_access == Some(true);
    if ctx.reach == Reach::Public {
        match (open, ctx.tls_used) {
            (true, _) | (_, Some(false)) => {
                let why = if open { "no_password" } else { "no_tls" };
                let f = with_common(Finding::new("public_exposed", Level::Danger, setting())).fact("why", why);
                out.found("public_exposed", vec![f], None, None);
            }
            (false, Some(true)) => {
                out.found("public_exposed", Vec::new(), None, None).notes.push("public_protected".to_owned());
            }
            (false, None) => out.not_checked("public_exposed", Reason::Unreadable, None),
        }
    } else {
        out.found("public_exposed", Vec::new(), None, None).notes.push(reach_code(ctx.reach).to_owned());
    }
    match (ctx.reach, ctx.tls_used) {
        (Reach::Local | Reach::Tunnel, _) => {
            out.found("no_tls", Vec::new(), None, None).notes.push(reach_code(ctx.reach).to_owned());
        }
        (_, Some(false)) => {
            let f = with_common(Finding::new("no_tls", by_reach(ctx.reach), Target::default()));
            out.found("no_tls", vec![f], None, None);
        }
        (_, Some(true)) => {
            out.found("no_tls", Vec::new(), None, None);
        }
        (_, None) => out.not_checked("no_tls", Reason::Unreadable, None),
    }
    out
}

/// Local development database: on this computer (or a SQLite file), not production, and not a
/// SQLite file a project's production configuration points at.
pub fn local_dev(ctx: &Ctx) -> bool {
    let local = ctx.reach == Reach::Local || ctx.kind() == DbKind::Sqlite;
    let prod_file = ctx.kind() == DbKind::Sqlite && ctx.project.as_ref().is_some_and(|p| p.production);
    local && ctx.cfg.environment != Environment::Prod && !prod_file
}

/// no_local_snapshot, provider_backup.
pub fn backup(ctx: &Ctx) -> Out {
    let mut out = Out::default();
    let now = crate::schedule::engine::now_ms();
    let b = &ctx.backup;
    let within = |t: i64| now - t <= b.interval_ms.saturating_mul(2);
    // Only a snapshot with the data is a data backup (a structure-only one restores no rows).
    let recent = b.snapshot_on && b.last_snapshot_ms.is_some_and(within);
    let partial_recent = b.snapshot_on && b.last_partial_ms.is_some_and(within);
    if recent {
        out.found("no_local_snapshot", Vec::new(), None, None);
    } else if local_dev(ctx) {
        let mut r = CheckResult::ok("no_local_snapshot").note("local_dev");
        if partial_recent {
            r = r.note(if b.last_partial_structure_only { "structure_only" } else { "some_tables_only" });
        } else if b.snapshot_on {
            // On, but the latest one is old or the last try failed: say that, not "off".
            r = r.note("snapshot_stale");
            if let Some(t) = b.last_snapshot_ms.or(b.last_partial_ms) {
                r = r.fact("lastSnapshotMs", t);
            }
            if b.last_run_failed {
                r = r.fact("lastRunFailed", true);
            }
        }
        out.push(r);
    } else {
        let mut f = Finding::new("no_local_snapshot", Level::Warn, Target::default())
            .fact("snapshotOn", b.snapshot_on)
            .fact("intervalHours", b.interval_ms / 3_600_000);
        if let Some(t) = b.last_snapshot_ms {
            f = f.fact("lastSnapshotMs", t);
        }
        if partial_recent {
            f = f.fact(if b.last_partial_structure_only { "structureOnly" } else { "someTablesOnly" }, true);
            if let Some(t) = b.last_partial_ms {
                f = f.fact("lastPartialMs", t);
            }
        }
        if b.last_run_failed {
            f = f.fact("lastRunFailed", true);
        }
        if ctx.production() {
            f = f.fact("production", true);
        }
        out.found("no_local_snapshot", vec![f], None, None);
    }
    if let Some(p) = provider_code(ctx) {
        let f = Finding::new("provider_backup", Level::Warn, Target { setting: Some(p.clone()), ..Default::default() }).fact("provider", p);
        out.found("provider_backup", vec![f], None, None);
    }
    out
}

/// service_role_in_frontend: the project folder the connection came from.
pub async fn project_keys(s: &mut Session<'_>) -> Out {
    let mut out = Out::default();
    let Some(p) = s.ctx.project.clone() else { return out };
    if !p.root.is_dir() {
        out.not_checked("service_role_in_frontend", Reason::ProjectMissing, None);
        return out;
    }
    let project_ref = s.ctx.cfg.host.as_deref().and_then(supabase_ref);
    let flag = Arc::new(AtomicBool::new(false));
    let f2 = flag.clone();
    let root = p.root.clone();
    let task = crate::i18n::spawn_blocking(move || project::scan(&root, project_ref.as_deref(), &f2, &Limits::default()));
    tokio::pin!(task);
    let res = loop {
        tokio::select! {
            r = &mut task => break r,
            _ = tokio::time::sleep(Duration::from_millis(100)) => {
                if s.cancel.load(Ordering::Relaxed) {
                    flag.store(true, Ordering::Relaxed);
                }
            }
        }
    };
    let Ok((hits, stats)) = res else {
        out.not_checked("service_role_in_frontend", Reason::Error, None);
        return out;
    };
    if stats.cancelled {
        out.not_checked("service_role_in_frontend", Reason::Stopped, None);
        return out;
    }
    let findings: Vec<Finding> = hits
        .into_iter()
        .map(|h| {
            let level = if h.side == Side::Frontend { Level::Danger } else { Level::Warn };
            let kind = match h.kind {
                KeyKind::JwtServiceRole => "jwt_service_role",
                KeyKind::SbSecret => "sb_secret",
                KeyKind::PublicEnvName => "public_env_name",
            };
            let mut f = Finding::new("service_role_in_frontend", level, Target { file: Some(h.file), line: Some(h.line), ..Default::default() })
                .fact("kind", kind)
                .fact("side", if h.side == Side::Frontend { "frontend" } else { "unsure" });
            if let Some(v) = h.var {
                f = f.fact("variable", v);
            }
            if h.same_project {
                f = f.fact("sameProject", true);
            }
            f
        })
        .collect();
    let r = out.found("service_role_in_frontend", findings, Some(stats.files as u64), None);
    if stats.capped {
        // Part of the project wasn't read: never a complete "OK", nothing there is "fixed".
        r.notes.push("capped".to_owned());
    }
    if stats.too_deep > 0 {
        r.facts.insert("tooDeep".to_owned(), stats.too_deep.into());
        r.facts.insert("maxDepth".to_owned(), project::MAX_DEPTH.into());
    }
    if stats.too_big > 0 {
        r.facts.insert("tooBig".to_owned(), stats.too_big.into());
    }
    out
}

/// `<ref>` of `db.<ref>.supabase.co`.
fn supabase_ref(host: &str) -> Option<String> {
    let h = host.to_ascii_lowercase();
    let mid = h.strip_prefix("db.")?.strip_suffix(".supabase.co")?;
    (!mid.contains('.')).then(|| mid.to_owned())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;
    use crate::health::model::Status;
    use crate::health::BackupCtx;

    #[test]
    fn mongo_hosts_and_tls() {
        assert_eq!(mongo_first_host("mongodb://u@h1:27017,h2/db?x=1").as_deref(), Some("h1"));
        assert_eq!(mongo_first_host("mongodb+srv://cluster0.abc.mongodb.net/").as_deref(), Some("cluster0.abc.mongodb.net"));
        assert_eq!(mongo_first_host("mongodb://[::1]:27017").as_deref(), Some("::1"));
        let mut cfg: ConnectionConfig = serde_json::from_str(r#"{"id":"x","name":"x","kind":"mongodb"}"#).unwrap();
        cfg.uri = Some("mongodb+srv://c.mongodb.net/".into());
        assert!(mongo_tls(&cfg));
        cfg.uri = Some("mongodb://h/?tls=true".into());
        assert!(mongo_tls(&cfg));
        cfg.uri = Some("mongodb://h/".into());
        assert!(!mongo_tls(&cfg));
        assert_eq!(supabase_ref("db.abcd.supabase.co").as_deref(), Some("abcd"));
    }

    fn ctx(environment: Environment, reach: Reach, backup: BackupCtx) -> Ctx {
        let mut cfg: ConnectionConfig = serde_json::from_str(r#"{"id":"x","name":"x","kind":"postgres"}"#).unwrap();
        cfg.environment = environment;
        Ctx {
            cfg,
            database: "app".into(),
            reach,
            provider: None,
            has_password: true,
            default_password: false,
            tls_used: Some(true),
            server_bind: None,
            open_access: None,
            project: None,
            backup,
            supabase: false,
            exposed: Vec::new(),
            exposed_default: false,
            anon_readable: Default::default(),
            pg: Default::default(),
            server_version: None,
            extra: Default::default(),
        }
    }

    fn snapshot_result(c: &Ctx) -> (Option<CheckResult>, Vec<Finding>) {
        let out = backup(c);
        let r = out.checks.iter().find(|r| r.check == "no_local_snapshot").cloned();
        let f = out.findings.into_iter().filter(|f| f.check == "no_local_snapshot").collect();
        (r, f)
    }

    /// Only a snapshot with the data counts; a structure-only one
    /// (a database over the size limit) or an old / failed one is said as it is.
    #[test]
    fn only_full_snapshots_count() {
        let now = crate::schedule::engine::now_ms();
        let day = 86_400_000;
        let b = |full: Option<i64>, partial: Option<i64>, structure_only: bool, failed: bool| BackupCtx {
            snapshot_on: true,
            interval_ms: day,
            last_snapshot_ms: full,
            last_partial_ms: partial,
            last_partial_structure_only: structure_only,
            last_run_failed: failed,
        };
        // A recent full one: OK, nothing to say.
        let (r, f) = snapshot_result(&ctx(Environment::Prod, Reach::Public, b(Some(now - 1000), None, false, false)));
        assert!(f.is_empty() && r.unwrap().status == Status::Ok);
        // Production, structure only: a suggestion that says so, never OK.
        let (_, f) = snapshot_result(&ctx(Environment::Prod, Reach::Public, b(None, Some(now - 1000), true, false)));
        assert_eq!(f.len(), 1);
        assert_eq!(f[0].facts.get("structureOnly"), Some(&serde_json::json!(true)));
        assert_eq!(f[0].level, Level::Warn);
        // Some tables only, with an old full one.
        let (_, f) = snapshot_result(&ctx(Environment::Dev, Reach::Public, b(Some(now - 30 * day), Some(now - 1000), false, false)));
        assert_eq!(f[0].facts.get("someTablesOnly"), Some(&serde_json::json!(true)));
        // Local development database: OK with a note that tells the truth.
        let (r, f) = snapshot_result(&ctx(Environment::Dev, Reach::Local, b(None, Some(now - 1000), true, false)));
        assert!(f.is_empty());
        assert!(r.unwrap().notes.contains(&"structure_only".to_owned()));
        let (r, _) = snapshot_result(&ctx(Environment::Dev, Reach::Local, b(Some(now - 30 * day), None, false, true)));
        let r = r.unwrap();
        assert!(r.notes.contains(&"snapshot_stale".to_owned()), "{:?}", r.notes);
        assert_eq!(r.facts.get("lastRunFailed"), Some(&serde_json::json!(true)));
        assert!(!r.notes.contains(&"structure_only".to_owned()));
    }
}
