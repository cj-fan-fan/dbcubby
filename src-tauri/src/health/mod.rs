//! The database health check (1.13.0): read-only checks of security, structure and backups,
//! one by one, each result sent to the window as soon as it is known. See docs/health.md.
//!
//! Read-only is enforced by the database: PostgreSQL and MySQL checks run in read-only
//! transactions (PostgreSQL with `SET LOCAL` only, so transaction poolers are safe), SQLite
//! files are opened read-only, MongoDB and Redis commands go through [`guard`]. Every
//! statement, every step and the whole run have time limits and can be stopped. A check
//! that could not be done is "not checked" with a reason, never "OK".

#![deny(clippy::indexing_slicing, clippy::string_slice, clippy::unwrap_used, clippy::expect_used)]

pub mod classify;
pub mod fix;
pub mod guard;
pub mod model;
pub mod project;
mod common;
mod mongo;
mod mysql;
mod pg;
mod redis;
mod sample;
mod sqlite;

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use serde::Serialize;
use zeroize::Zeroizing;

use crate::drivers::{AnyConnection, DbKind};
use crate::error::{DbError, DbResult, ErrorKind};
use crate::state::AppState;
use crate::store::config::{ConnectionConfig, Environment};
use classify::Reach;
use model::{CheckResult, Finding, Level, Reason, Run, Status, MAX_FINDINGS};

/// Each statement (also sent to the server as its own limit).
pub const STATEMENT_TIMEOUT: Duration = Duration::from_secs(3);
/// Each step.
pub const STEP_TIMEOUT: Duration = Duration::from_secs(10);
/// The whole run.
pub const RUN_TIMEOUT: Duration = Duration::from_secs(60);
/// Values sampled per column at most, and their length.
pub const SAMPLE_VALUES: usize = 200;
pub const SAMPLE_CHARS: usize = 200;
/// Columns and tables sampled per run at most.
pub const MAX_SAMPLED_COLUMNS: usize = 100;
pub const MAX_SAMPLED_TABLES: usize = 60;
/// Tables looked at by catalog checks at most (MySQL); the rest are counted.
pub const MAX_TABLES: usize = 3000;

/// What a step found.
#[derive(Debug, Default, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Out {
    pub checks: Vec<CheckResult>,
    pub findings: Vec<Finding>,
}

impl Out {
    /// A check done: its findings (capped), or OK.
    pub fn found(&mut self, check: &str, mut findings: Vec<Finding>, checked: Option<u64>, total: Option<u64>) -> &mut CheckResult {
        let more = findings.len().saturating_sub(MAX_FINDINGS) as u64;
        findings.sort_by(|a, b| a.level.cmp(&b.level).then_with(|| a.target.cmp(&b.target)));
        findings.truncate(MAX_FINDINGS);
        let mut r = CheckResult::ok(check);
        if !findings.is_empty() {
            r.status = Status::Findings;
        }
        r.more = more;
        r.checked = checked;
        r.total = total;
        self.findings.extend(findings);
        self.push(r)
    }

    pub fn push(&mut self, r: CheckResult) -> &mut CheckResult {
        self.checks.retain(|c| c.check != r.check);
        self.checks.push(r);
        // Just pushed: never empty.
        let n = self.checks.len() - 1;
        #[allow(clippy::indexing_slicing)] // n < len
        &mut self.checks[n]
    }

    pub fn failed(&mut self, check: &str, e: &DbError) {
        let (reason, detail) = reason_of(e);
        self.push(CheckResult::not_checked(check, reason, detail));
    }

    pub fn not_checked(&mut self, check: &str, reason: Reason, detail: Option<&str>) {
        self.push(CheckResult::not_checked(check, reason, detail.map(str::to_owned)));
    }

    pub fn merge(&mut self, other: Out) {
        for c in other.checks {
            self.push(c);
        }
        self.findings.extend(other.findings);
    }
}

/// The first line of a server message with quoted parts (values, names) removed.
pub fn scrub_message(m: &str) -> String {
    let line = m.lines().next().unwrap_or_default();
    let mut out = String::new();
    let mut quote: Option<char> = None;
    for c in line.chars() {
        match quote {
            Some(q) if c == q => {
                out.push('…');
                out.push(c);
                quote = None;
            }
            Some(_) => {}
            None => {
                out.push(c);
                if c == '\'' || c == '"' {
                    quote = Some(c);
                }
            }
        }
    }
    out.chars().take(200).collect()
}

/// A MySQL session's time limit for each statement: MariaDB has `max_statement_time`
/// (seconds), MySQL `max_execution_time` (milliseconds); each server refuses the other's.
pub fn mysql_statement_limit(mariadb: bool, limit: Duration) -> String {
    if mariadb {
        format!("SET SESSION max_statement_time = {}", limit.as_secs_f64())
    } else {
        format!("SET SESSION max_execution_time = {}", limit.as_millis())
    }
}

/// Why a statement failed, as a reason code.
pub fn reason_of(e: &DbError) -> (Reason, Option<String>) {
    let code = e.code.as_deref().unwrap_or_default();
    let first = code.split_whitespace().next().unwrap_or_default();
    let msg = e.message.to_ascii_lowercase();
    let detail = Some(scrub_message(&e.message)).filter(|s| !s.is_empty());
    let reason = if matches!(first, "42501" | "1142" | "1143" | "1227" | "1044" | "1370" | "13" | "NOPERM" | "3530")
        || msg.contains("permission denied")
        || msg.contains("not authorized")
        || msg.contains("access denied")
        || msg.contains("noperm")
    {
        Reason::NoPermission
    } else if matches!(first, "55P03" | "1205") || msg.contains("lock timeout") {
        Reason::Locked
    } else if matches!(first, "57014" | "3024" | "1969" | "50" | "timeout")
        || msg.contains("statement timeout")
        || msg.contains("canceling statement")
        || msg.contains("maximum statement execution time")
        || msg.contains("max_statement_time exceeded")
        || msg.contains("time limit")
    {
        Reason::Timeout
    } else if msg.contains("unknown command") || msg.contains("unknown subcommand") || first == "59" || msg.contains("no such command") {
        Reason::DisabledCommand
    } else if matches!(first, "42P01" | "42883" | "42703") {
        Reason::UnsupportedVersion
    } else if e.kind == ErrorKind::Connection {
        Reason::Connection
    } else {
        Reason::Error
    };
    (reason, detail)
}

/// The project folder the connection was created from.
#[derive(Debug, Clone)]
pub struct ProjectCtx {
    pub root: PathBuf,
    /// `.env.production:DATABASE_URL`
    pub source: String,
    /// The scan judged it production, or the source is a production configuration.
    pub production: bool,
    pub migrations: Vec<String>,
}

#[derive(Debug, Clone, Default)]
pub struct BackupCtx {
    pub snapshot_on: bool,
    pub interval_ms: i64,
    /// The latest snapshot with the data (1.12.0 `Content::Full`).
    pub last_snapshot_ms: Option<i64>,
    /// The latest snapshot without (all) the data: structure only (a database over the size
    /// limit) or some tables only, when newer than the last full one. Not a data backup.
    pub last_partial_ms: Option<i64>,
    pub last_partial_structure_only: bool,
    pub last_run_failed: bool,
}

/// What every step may use, filled in as the run goes.
pub struct Ctx {
    pub cfg: ConnectionConfig,
    pub database: String,
    pub reach: Reach,
    pub provider: Option<crate::project::providers::ProviderInfo>,
    pub has_password: bool,
    pub default_password: bool,
    /// The connection actually uses TLS (`None`: not known).
    pub tls_used: Option<bool>,
    /// The server's own listening setting, for the evidence (`0.0.0.0`, `*`).
    pub server_bind: Option<String>,
    /// The server lets anyone in without a password (Redis nopass, MongoDB without auth).
    pub open_access: Option<bool>,
    pub project: Option<ProjectCtx>,
    pub backup: BackupCtx,
    /// PostgreSQL with `anon` and `authenticated` roles.
    pub supabase: bool,
    pub exposed: Vec<String>,
    pub exposed_default: bool,
    /// Tables the `anon` role can read (schema, table).
    pub anon_readable: HashSet<(String, String)>,
    pub pg: pg::Info,
    pub server_version: Option<String>,
    pub extra: Extra,
}

/// Per-kind facts the context step learned for the later steps.
#[derive(Debug, Clone, Default)]
pub struct Extra {
    pub mongo_users: usize,
    pub mongo_roles: Vec<String>,
    pub redis_user: String,
    pub redis_acl: Option<redis::Acl>,
    /// Redis before 6: no ACL, the default user can do everything.
    pub redis_no_acl: bool,
    /// Who gets in without a password (`default` while the connection signs in as another
    /// user), for the evidence of no_password.
    pub open_user: Option<String>,
}

impl Ctx {
    pub fn kind(&self) -> DbKind {
        self.cfg.kind
    }

    pub fn production(&self) -> bool {
        self.cfg.environment == Environment::Prod
    }
}

pub struct Session<'a> {
    pub state: &'a AppState,
    pub ctx: Ctx,
    conn: Option<AnyConnection>,
    pub cancel: &'a AtomicBool,
    tick: Option<Tick<'a>>,
}

/// The step running, to say how far inside it the run is (sampling: table n of m).
struct Tick<'a> {
    progress: &'a (dyn Fn(Progress) + Send + Sync),
    index: usize,
    total: usize,
    step: Step,
}

impl<'a> Session<'a> {
    /// Tells the window how far the current step is: `done` of `of` (tables to sample).
    pub fn part(&self, done: usize, of: usize) {
        if let Some(t) = &self.tick {
            (t.progress)(Progress { index: t.index, total: t.total, step: t.step, starting: true, out: Out::default(), part: Some([done, of]) });
        }
    }

    /// The run's own connection, opened on first use (and again after a step was cut off).
    pub async fn conn(&mut self) -> DbResult<&AnyConnection> {
        if self.conn.is_none() {
            let db = (self.ctx.kind() != DbKind::Sqlite).then_some(self.ctx.database.as_str());
            let c = self.state.open_dedicated(&self.ctx.cfg.id, db).await?;
            self.conn = Some(c);
        }
        self.conn.as_ref().ok_or_else(|| DbError::internal("no connection"))
    }

    async fn drop_conn(&mut self) {
        if let Some(c) = self.conn.take() {
            if let Ok(r) = c.relational() {
                let _ = tokio::time::timeout(Duration::from_secs(1), r.cancel()).await;
            }
            let _ = tokio::time::timeout(Duration::from_secs(2), c.base().close()).await;
        }
    }

    fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }
}

/// The steps of a run, in order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Step {
    PgContext,
    PgRls,
    PgPolicies,
    PgViews,
    PgFunctions,
    PgStructure,
    PgSeqScan,
    PgAccess,
    MyContext,
    MyAccess,
    MyStructure,
    MySeqScan,
    SqliteStructure,
    MongoContext,
    RedisContext,
    RedisPersistence,
    ProjectKeys,
    Sample,
    Access,
    Account,
    Backup,
}

impl Step {
    /// The checks this step answers (marked "not checked" when it is cut off).
    pub fn checks(self) -> &'static [&'static str] {
        match self {
            Step::PgContext | Step::MyContext | Step::MongoContext | Step::RedisContext => &[],
            Step::PgRls => &["rls_disabled", "rls_no_policy"],
            Step::PgPolicies => &["rls_policy_always_true", "rls_policy_public_read"],
            Step::PgViews => &["rls_bypass_view"],
            Step::PgFunctions => &["rls_bypass_function"],
            Step::PgStructure => &["no_primary_key", "fk_without_index"],
            Step::PgSeqScan | Step::MySeqScan => &["seq_scan_heavy"],
            Step::PgAccess => &["trust_auth"],
            Step::MyAccess => &["empty_password_account"],
            Step::MyStructure => &["no_primary_key"],
            Step::SqliteStructure => &["no_primary_key", "fk_without_index", "sqlite_foreign_keys_off", "sqlite_public_dir"],
            Step::RedisPersistence => &["redis_no_persistence"],
            Step::ProjectKeys => &["service_role_in_frontend"],
            Step::Sample => &["plaintext_password", "personal_data"],
            Step::Access => &["no_password", "default_password", "public_exposed", "no_tls"],
            Step::Account => &["superuser_account"],
            Step::Backup => &["no_local_snapshot", "provider_backup"],
        }
    }
}

fn steps(ctx: &Ctx) -> Vec<Step> {
    use Step::*;
    let mut v = match ctx.kind() {
        DbKind::Postgres => vec![PgContext, PgRls, PgPolicies, PgViews, PgFunctions, PgStructure, PgSeqScan, PgAccess, Account, Access, ProjectKeys, Sample],
        DbKind::Mysql => vec![MyContext, MyAccess, Account, Access, MyStructure, MySeqScan, Sample],
        DbKind::Sqlite => vec![SqliteStructure, Sample],
        DbKind::Mongodb => vec![MongoContext, Account, Access, Sample],
        DbKind::Redis => vec![RedisContext, Account, Access, RedisPersistence],
    };
    v.push(Backup);
    v
}

async fn step(s: &mut Session<'_>, id: Step) -> DbResult<Out> {
    match id {
        Step::PgContext => pg::context(s).await,
        Step::PgRls => pg::rls(s).await,
        Step::PgPolicies => pg::policies(s).await,
        Step::PgViews => pg::views(s).await,
        Step::PgFunctions => pg::functions(s).await,
        Step::PgStructure => pg::structure(s).await,
        Step::PgSeqScan => pg::seq_scan(s).await,
        Step::PgAccess => pg::access(s).await,
        Step::MyContext => mysql::context(s).await,
        Step::MyAccess => mysql::access(s).await,
        Step::MyStructure => mysql::structure(s).await,
        Step::MySeqScan => mysql::seq_scan(s).await,
        Step::SqliteStructure => sqlite::structure(s).await,
        Step::MongoContext => mongo::context(s).await,
        Step::RedisContext => redis::context(s).await,
        Step::RedisPersistence => redis::persistence(s).await,
        Step::ProjectKeys => Ok(common::project_keys(s).await),
        Step::Sample => sample::run(s).await,
        Step::Access => Ok(common::access(&s.ctx)),
        Step::Account => match s.ctx.kind() {
            DbKind::Postgres => Ok(pg::account(&s.ctx)),
            DbKind::Mysql => mysql::account(s).await,
            DbKind::Mongodb => mongo::account(s).await,
            DbKind::Redis => redis::account(s).await,
            DbKind::Sqlite => Ok(Out::default()),
        },
        Step::Backup => Ok(common::backup(&s.ctx)),
    }
}

/// Progress of a run, as the window gets it.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Progress {
    pub index: usize,
    pub total: usize,
    pub step: Step,
    /// The step is starting (`false`: it ended, `out` has its results).
    pub starting: bool,
    pub out: Out,
    /// Inside a long step: `[done, of]` (sampling: the table being read, of how many).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub part: Option<[usize; 2]>,
}

/// Everything known before connecting.
pub async fn prepare(state: &AppState, cfg: ConnectionConfig, database: String, project: Option<ProjectCtx>) -> Ctx {
    let host = cfg.host.clone().unwrap_or_default();
    let reach = if cfg.kind == DbKind::Sqlite {
        Reach::Local
    } else if cfg.ssh_tunnel().is_some() {
        Reach::Tunnel
    } else {
        common::reach(&cfg).await
    };
    let provider = crate::project::providers::detect(cfg.kind, &host, cfg.port);
    let password: Option<Zeroizing<String>> = if cfg.kind == DbKind::Sqlite {
        None
    } else {
        state.credentials(&cfg, &[]).await.ok().and_then(|c| c.password).map(Zeroizing::new)
    };
    let user = cfg.user.clone();
    let has_password = password.as_ref().is_some_and(|p| !p.is_empty());
    let default_password = password.as_ref().is_some_and(|p| !p.is_empty() && classify::default_password(p, user.as_deref()));
    drop(password);
    let tls_used = match cfg.kind {
        DbKind::Mongodb => Some(common::mongo_tls(&cfg)),
        DbKind::Redis => Some(crate::connect::tls_in_use(&cfg)),
        _ => None,
    };
    let policy = state.backups.policy.get(&cfg.id);
    let (last_snapshot_ms, partial) = {
        use crate::backup::model::{Content, Source};
        let b = state.backups.clone();
        let id = cfg.id.clone();
        crate::i18n::spawn_blocking(move || {
            let list = b.store.list(&id).unwrap_or_default();
            let snaps: Vec<_> = list.into_iter().filter(|e| matches!(e.source, Source::Snapshot { .. }) && e.damaged.is_none()).collect();
            let full = snaps.iter().filter(|e| e.content == Content::Full).map(|e| e.created_ms).max();
            let partial = snaps
                .iter()
                .filter(|e| e.content != Content::Full && full.is_none_or(|f| e.created_ms > f))
                .max_by_key(|e| e.created_ms)
                .map(|e| (e.created_ms, e.content == Content::Structure));
            (full, partial)
        })
        .await
        .unwrap_or((None, None))
    };
    let backup = BackupCtx {
        snapshot_on: policy.snapshot,
        interval_ms: policy.interval_ms(),
        last_snapshot_ms,
        last_partial_ms: partial.map(|p| p.0),
        last_partial_structure_only: partial.is_some_and(|p| p.1),
        last_run_failed: policy.last_run_ms > 0 && !policy.last_ok,
    };
    Ctx {
        cfg,
        database,
        reach,
        provider,
        has_password,
        default_password,
        tls_used,
        server_bind: None,
        open_access: None,
        project,
        backup,
        supabase: false,
        exposed: Vec::new(),
        exposed_default: false,
        anon_readable: HashSet::new(),
        pg: pg::Info::default(),
        server_version: None,
        extra: Extra::default(),
    }
}

/// Runs every step of `ctx`'s kind; `progress` gets each step as it starts and ends.
pub async fn run(state: &AppState, ctx: Ctx, cancel: &AtomicBool, progress: &(dyn Fn(Progress) + Send + Sync)) -> Run {
    let started = Instant::now();
    let at = crate::schedule::engine::now_ms();
    let list = steps(&ctx);
    let total = list.len();
    let mut run = Run {
        at,
        app_version: crate::VERSION.to_owned(),
        kind: Some(ctx.kind()),
        database: Some(ctx.database.clone()).filter(|d| !d.is_empty()),
        migrations: ctx.project.as_ref().map(|p| p.migrations.clone()).unwrap_or_default(),
        project_source: ctx.project.as_ref().map(|p| p.source.clone()),
        ..Default::default()
    };
    let mut s = Session { state, ctx, conn: None, cancel, tick: None };
    let mut complete = true;
    // A failure to connect at all: every database step is "not checked" with that reason.
    let mut connect_error: Option<DbError> = None;
    for (index, id) in list.into_iter().enumerate() {
        progress(Progress { index, total, step: id, starting: true, out: Out::default(), part: None });
        s.tick = Some(Tick { progress, index, total, step: id });
        let mut out = Out::default();
        let remaining = RUN_TIMEOUT.saturating_sub(started.elapsed());
        let needs_db = !matches!(id, Step::ProjectKeys | Step::Access | Step::Backup)
            && !(id == Step::Account && s.ctx.kind() == DbKind::Postgres);
        if s.cancelled() {
            complete = false;
            for c in id.checks() {
                out.not_checked(c, Reason::Stopped, None);
            }
        } else if remaining.is_zero() {
            complete = false;
            for c in id.checks() {
                out.not_checked(c, Reason::OverallTimeout, None);
            }
        } else if let (true, Some(e)) = (needs_db, &connect_error) {
            for c in id.checks() {
                out.failed(c, e);
            }
        } else {
            let limit = STEP_TIMEOUT.min(remaining);
            let r = {
                let fut = step(&mut s, id);
                tokio::pin!(fut);
                let stop = async {
                    while !cancel.load(Ordering::Relaxed) {
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                };
                tokio::select! {
                    r = tokio::time::timeout(limit, &mut fut) => r.map_err(|_| Reason::Timeout),
                    _ = stop => Err(Reason::Stopped),
                }
            };
            match r {
                Ok(Ok(o)) => out = o,
                Ok(Err(e)) => {
                    // A context step failing to connect stops every database step.
                    if e.kind == ErrorKind::Connection || id.checks().is_empty() {
                        connect_error = Some(e.clone());
                        // Context failed: say so on the checks that depend on it, later.
                    }
                    for c in id.checks() {
                        out.failed(c, &e);
                    }
                }
                Err(reason) => {
                    if reason == Reason::Stopped {
                        complete = false;
                    }
                    let reason = if reason == Reason::Timeout && limit < STEP_TIMEOUT { Reason::OverallTimeout } else { reason };
                    if reason == Reason::OverallTimeout {
                        complete = false;
                    }
                    for c in id.checks() {
                        out.not_checked(c, reason, None);
                    }
                    // The connection may be in the middle of a statement or a transaction.
                    s.drop_conn().await;
                }
            }
        }
        progress(Progress { index, total, step: id, starting: false, out: out.clone(), part: None });
        for c in out.checks {
            run.checks.retain(|x| x.check != c.check);
            run.checks.push(c);
        }
        run.findings.extend(out.findings);
    }
    s.drop_conn().await;
    run.server_version = s.ctx.server_version.clone();
    run.version_num = (s.ctx.kind() == DbKind::Postgres && s.ctx.pg.version > 0).then_some(s.ctx.pg.version);
    run.database = Some(s.ctx.database.clone()).filter(|d| !d.is_empty());
    run.duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    run.complete = complete && !cancel.load(Ordering::Relaxed);
    run
}

/// Runs `stmt` the way every PostgreSQL / MySQL check reads (the run's own connection, set up
/// as for a run, and the same read-only transaction) and returns its rows. For tests: a write
/// sent here must be refused by the server, which proves the transaction really is read-only;
/// the session's time limit shows here.
pub async fn probe_read_only(state: &AppState, conn_id: &str, stmt: &str) -> DbResult<Vec<Vec<crate::value::Cell>>> {
    let cfg = state.store.get(conn_id).await?;
    let database = cfg.database.clone().unwrap_or_default();
    let ctx = prepare(state, cfg, database, None).await;
    let cancel = AtomicBool::new(false);
    let mut s = Session { state, ctx, conn: None, cancel: &cancel, tick: None };
    let r = match s.ctx.kind() {
        DbKind::Postgres => match pg::context(&mut s).await {
            Ok(_) => pg::ro1(&mut s, stmt.to_owned()).await,
            Err(e) => Err(e),
        },
        DbKind::Mysql => match mysql::context(&mut s).await {
            Ok(_) => mysql::ro1(&mut s, stmt.to_owned()).await,
            Err(e) => Err(e),
        },
        _ => Err(DbError::internal("not an SQL server")),
    };
    s.drop_conn().await;
    r
}

/// Runs the connection step of a run (`pg::context` / `mysql::context`, which read how the
/// connection was really made) and then the access checks, as if the server were reached at
/// `reach`. For tests: the docker servers are on this computer, where `no_tls`
/// isn't judged; this checks the run takes TLS from the connection's own handshake.
pub async fn probe_access(state: &AppState, conn_id: &str, reach: Reach) -> DbResult<Out> {
    let cfg = state.store.get(conn_id).await?;
    let database = cfg.database.clone().unwrap_or_default();
    let mut ctx = prepare(state, cfg, database, None).await;
    ctx.reach = reach;
    let cancel = AtomicBool::new(false);
    let mut s = Session { state, ctx, conn: None, cancel: &cancel, tick: None };
    let r = match s.ctx.kind() {
        DbKind::Postgres => pg::context(&mut s).await,
        DbKind::Mysql => mysql::context(&mut s).await,
        _ => Ok(Out::default()),
    };
    s.drop_conn().await;
    r.map(|_| common::access(&s.ctx))
}

/// A finding's level from a reach: public → danger, else warn.
pub fn by_reach(reach: Reach) -> Level {
    if reach == Reach::Public {
        Level::Danger
    } else {
        Level::Warn
    }
}

/// Quotes a SQL string literal (PostgreSQL `E'…'` / MySQL / SQLite): quotes and backslashes
/// doubled, NULs dropped.
pub fn sql_lit(kind: DbKind, s: &str) -> String {
    let clean: String = s.chars().filter(|c| *c != '\0').collect();
    match kind {
        DbKind::Postgres => format!("E'{}'", clean.replace('\\', "\\\\").replace('\'', "''")),
        DbKind::Mysql => format!("'{}'", clean.replace('\\', "\\\\").replace('\'', "''")),
        _ => format!("'{}'", clean.replace('\'', "''")),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    #[test]
    fn reasons() {
        let e = |code: &str, msg: &str| DbError::query(msg).with_code(code);
        assert_eq!(reason_of(&e("42501", "permission denied for view pg_hba_file_rules")).0, Reason::NoPermission);
        assert_eq!(reason_of(&e("57014", "canceling statement due to statement timeout")).0, Reason::Timeout);
        // MariaDB 10.6 to 11.8; 12.3 and later say "time limit".
        assert_eq!(reason_of(&e("1969 (70100)", "Query execution was interrupted (max_statement_time exceeded)")).0, Reason::Timeout);
        assert_eq!(reason_of(&e("55P03", "canceling statement due to lock timeout")).0, Reason::Locked);
        assert_eq!(reason_of(&e("1142", "SELECT command denied to user 'x'@'%' for table 'user'")).0, Reason::NoPermission);
        assert_eq!(reason_of(&e("ERR", "ERR unknown command 'CONFIG'")).0, Reason::DisabledCommand);
        assert_eq!(reason_of(&e("NOPERM", "this user has no permissions")).0, Reason::NoPermission);
        assert_eq!(reason_of(&e("13 Unauthorized", "not authorized on admin")).0, Reason::NoPermission);
        assert_eq!(reason_of(&DbError::connection("refused")).0, Reason::Connection);
        let (_, d) = reason_of(&e("1142", "SELECT command denied to user 'app'@'10.0.0.1' for table 'user'\nmore"));
        assert_eq!(d.unwrap(), "SELECT command denied to user '…'@'…' for table '…'");
    }

    #[test]
    fn literals() {
        assert_eq!(sql_lit(DbKind::Postgres, "a'b\\c"), "E'a''b\\\\c'");
        assert_eq!(sql_lit(DbKind::Mysql, "a'b"), "'a''b'");
        assert_eq!(sql_lit(DbKind::Sqlite, "a'b\\"), "'a''b\\'");
    }

    #[test]
    fn out_caps_findings() {
        let mut o = Out::default();
        let many: Vec<Finding> = (0..250).map(|i| Finding::new("x", Level::Warn, model::Target { table: Some(format!("t{i:03}")), ..Default::default() })).collect();
        let r = o.found("x", many, Some(250), None).clone();
        assert_eq!(r.status, Status::Findings);
        assert_eq!(r.more, 50);
        assert_eq!(o.findings.len(), MAX_FINDINGS);
        o.found("y", Vec::new(), None, None);
        assert_eq!(o.checks[1].status, Status::Ok);
    }
}
