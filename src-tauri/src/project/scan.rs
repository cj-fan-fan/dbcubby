//! Reading a project folder for the databases it uses (1.11.0).
//!
//! Only known files are read (`.env*`, `schema.prisma`, `drizzle.config.*`,
//! `supabase/config.toml`, `knexfile.*`, Django `settings.py` / `settings/*.py`, Rails
//! `config/database.yml`, SQLite files checked by their header). Dependency, build and VCS
//! folders are skipped, depth and file sizes are capped, symbolic links that leave the
//! project are not followed, and the walk can be cancelled. Nothing is executed.
//!
//! Passwords found stay in [`Found::password`] (never serialised); the UI gets
//! [`FoundView`], whose `id` is an opaque handle the create command takes back.

// Input comes from project files and pasted text: no panics on any input.
#![deny(clippy::indexing_slicing, clippy::string_slice, clippy::unwrap_used, clippy::expect_used)]

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use serde::Serialize;
use zeroize::Zeroizing;

use super::budget::{self, Budget, Stop};
use super::connstr::{self, ParamNote, ParseNote, Parsed};
use super::envfile::{self, EnvFile, FileEnv};
use super::frameworks::{self, Framework, Hit, Val};
use super::providers::{self, ProviderInfo};
use crate::drivers::DbKind;
use crate::store::config::{Environment, SslMode};

/// `.env` and config files larger than this are skipped (not read at all).
pub const MAX_CONFIG_BYTES: u64 = 256 * 1024;
/// Folder depth below the project folder.
pub const MAX_DEPTH: usize = 8;
/// Directory entries looked at before the walk stops (and says so).
pub const MAX_ENTRIES: usize = 300_000;

/// Folders never entered.
pub const SKIP_DIRS: &[&str] = &[
    "node_modules", ".git", ".hg", ".svn", "vendor", "venv", ".venv", "dist", "build", "target",
    ".next", ".nuxt", ".svelte-kit", ".output", ".turbo", ".cache", ".parcel-cache", "coverage",
    "__pycache__", ".mypy_cache", ".pytest_cache", ".tox", "bower_components", ".yarn",
    ".pnpm-store", "Pods", ".gradle", ".terraform", ".vercel", ".netlify", ".expo", ".idea",
    "DerivedData", "site-packages", ".bundle", "tmp", "log", "logs",
];

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SourceRef {
    pub framework: Framework,
    /// Relative to the project folder.
    pub file: String,
    pub line: Option<u32>,
    /// Variable name, datasource, environment section…
    pub key: Option<String>,
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum Status {
    /// Can be added as it is.
    Ready,
    /// From `.env.example` & co.: placeholders, shown but not added.
    Template,
    /// Something could not be read automatically: see `problems`.
    Unresolved,
    /// A database type the app does not support.
    Unsupported,
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum ProblemCode {
    /// A value written in a way we don't read (code, function call…): see the line.
    UnreadableValue,
    /// The config reads a variable that no `.env` file sets.
    VarNotSet,
    /// The config reads a variable that is not on the list of database variables.
    VarNotAllowed,
    /// The value refers to variables we did not read (`${OTHER}`).
    RefersToOtherVars,
    /// A quote is not closed.
    UnterminatedQuote,
    /// The value is not a connection string we understand.
    NotConnectionString,
    /// The database type can't be told.
    UnknownType,
    /// Only the Supabase project URL is there, not the database connection string.
    SupabaseProjectOnly,
    /// Host / file missing.
    MissingHost,
    /// The SQLite file the config names does not exist (yet).
    FileMissing,
    /// A private-network address of the provider (Railway `*.railway.internal`, Render's
    /// internal host names): not reachable from this computer.
    InternalOnly,
    /// Expanding the variable's `${…}` references made a value too long (`name`: the variable).
    ValueTooLong,
    /// The file is too complex to read automatically; reading it was stopped.
    FileTooComplex,
    /// Reading the file took too long (the machine was busy?); a retry may read it.
    FileTimedOut,
    /// The variable is set only in `.env` files of another environment (`name`: variable);
    /// a production section doesn't read `.env.development` / `.env.test`.
    VarNotSetForEnv,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Problem {
    pub code: ProblemCode,
    pub file: String,
    pub line: Option<u32>,
    /// A variable / field name or the Supabase project ref (never a value).
    pub name: Option<String>,
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum Signal {
    FileName,
    VarName,
    Section,
    LocalHost,
    SqliteInProject,
    RemoteHost,
    /// A one-word host that a Compose file of the project defines (service, container name,
    /// host name, alias). Counts as local only together with a development / test name.
    ServiceName,
    /// Named development, but nothing shows the host is on this computer: protected as
    /// production (`value`: the host).
    DevNameRemoteHost,
    /// The same with a test name.
    TestNameRemoteHost,
    Unclear,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Reason {
    pub signal: Signal,
    /// What it was about (file name, variable, section, host); never a secret.
    pub value: String,
    /// What the signal pointed to.
    pub points_to: Environment,
}

/// A database found in the project. `password` stays in Rust.
#[derive(Clone)]
pub struct Found {
    pub id: String,
    /// Stable across scans (`.env.production:DATABASE_URL`), for remembered projects.
    pub source_key: String,
    pub kind: Option<DbKind>,
    pub sources: Vec<SourceRef>,
    pub host: Option<String>,
    pub port: Option<u16>,
    pub user: Option<String>,
    pub database: Option<String>,
    pub file_path: Option<String>,
    pub uri: Option<String>,
    pub auth_source: Option<String>,
    pub ssl_asked: Option<SslMode>,
    pub connect_timeout_secs: Option<u32>,
    pub password: Option<Zeroizing<String>>,
    pub pgbouncer: bool,
    pub status: Status,
    pub problems: Vec<Problem>,
    pub params: Vec<ParamNote>,
    pub notes: Vec<ParseNote>,
    pub unsupported: Option<String>,
    pub cockroach: bool,
    pub masked: Option<String>,
    // Classification inputs.
    /// The host is a service, container or alias defined in one of the project's Compose
    /// files.
    pub compose_service: bool,
    file_envs: Vec<FileEnv>,
    var_names: Vec<String>,
    sections: Vec<String>,
}

impl std::fmt::Debug for Found {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Found")
            .field("source_key", &self.source_key)
            .field("kind", &self.kind)
            .field("host", &self.host)
            .field("port", &self.port)
            .field("user", &self.user)
            .field("database", &self.database)
            .field("file_path", &self.file_path)
            .field("has_password", &self.password.is_some())
            .field("status", &self.status)
            .finish()
    }
}

/// What the UI gets for one database.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FoundView {
    pub id: String,
    pub source_key: String,
    pub kind: Option<DbKind>,
    pub sources: Vec<SourceRef>,
    pub host: Option<String>,
    pub port: Option<u16>,
    pub user: Option<String>,
    pub database: Option<String>,
    pub file_path: Option<String>,
    pub has_password: bool,
    pub ssl_mode: Option<SslMode>,
    pub provider: Option<ProviderInfo>,
    pub transaction_pool: bool,
    pub environment: Environment,
    pub reasons: Vec<Reason>,
    pub status: Status,
    pub problems: Vec<Problem>,
    pub params: Vec<ParamNote>,
    pub notes: Vec<ParseNote>,
    pub unsupported: Option<String>,
    pub cockroach: bool,
    pub masked: Option<String>,
    /// A saved connection that already points here.
    pub existing: Option<ExistingRef>,
    /// Remembered project: the linked connection's address or password differs.
    pub change: Option<Change>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExistingRef {
    pub id: String,
    pub name: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Change {
    pub conn_id: String,
    pub conn_name: String,
    pub address_changed: bool,
    pub password_changed: bool,
    /// The saved connection's environment now.
    pub environment_from: Environment,
    /// Set when this scan judges stricter than `environment_from`: the update upgrades to it
    /// unless the owner keeps the old one. Never set when looser.
    pub environment_to: Option<Environment>,
    /// The owner changed the environment by hand since the scan last judged it.
    pub manual_environment: bool,
}

/// Dev < Test < Prod.
pub fn env_rank(e: Environment) -> u8 {
    match e {
        Environment::Dev => 0,
        Environment::Test => 1,
        Environment::Prod => 2,
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Skipped {
    pub file: String,
    pub reason: SkipReason,
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum SkipReason {
    TooLarge,
    LinkOutsideProject,
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ScanStats {
    pub entries: usize,
    pub files_read: usize,
    pub elapsed_ms: f64,
    pub truncated: bool,
}

pub struct ScanResult {
    pub root: PathBuf,
    pub found: Vec<Found>,
    pub skipped: Vec<Skipped>,
    pub stats: ScanStats,
}

#[derive(Debug)]
pub enum ScanError {
    Cancelled,
    NotADirectory,
    /// `/` or the home folder itself.
    TooBroad,
    Io(std::io::Error),
}

const LOCAL_HOSTS: [&str; 5] = ["localhost", "127.0.0.1", "::1", "host.docker.internal", "0.0.0.0"];

/// This computer: the names above, a unix socket path, or an IPv4 loopback literal
/// `127.x.x.x` (not a name that starts with `127.`).
pub fn is_local_host(h: &str) -> bool {
    let h = h.trim().trim_start_matches('[').trim_end_matches(']').to_ascii_lowercase();
    LOCAL_HOSTS.contains(&h.as_str()) || h.starts_with('/') || h.parse::<std::net::Ipv4Addr>().is_ok_and(|a| a.is_loopback())
}

/// The shape of a Compose service name: one label (`db`, `postgres`, `redis-cache`), not a
/// number. Only a name a Compose file of the project defines counts as local
/// ([`Found::compose_service`]); any other dotless host (`pgprod`, `corpdb`, Render's
/// internal `dpg-…-a`) may be a company host behind a DNS search domain, so can't tell.
pub fn is_service_name(h: &str) -> bool {
    let h = h.trim();
    !h.is_empty()
        && h.len() <= 63
        && h.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        && !h.chars().all(|c| c.is_ascii_digit())
        && !h.starts_with('-')
}

// ---------------------------------------------------------------------------------------
// Walk
// ---------------------------------------------------------------------------------------

#[derive(Default)]
struct Files {
    env: Vec<PathBuf>,
    prisma: Vec<PathBuf>,
    drizzle: Vec<PathBuf>,
    supabase: Vec<PathBuf>,
    knex: Vec<PathBuf>,
    django: Vec<PathBuf>,
    rails: Vec<PathBuf>,
    sqlite: Vec<PathBuf>,
    manage_py: Vec<PathBuf>,
    compose: Vec<PathBuf>,
}

enum Interest {
    Config(fn(&mut Files) -> &mut Vec<PathBuf>),
    Sqlite,
    ManagePy,
}

fn interest(path: &Path, name: &str) -> Option<Interest> {
    if envfile::file_env(name).is_some() {
        return Some(Interest::Config(|f| &mut f.env));
    }
    let lower = name.to_ascii_lowercase();
    if lower.ends_with(".prisma") {
        return Some(Interest::Config(|f| &mut f.prisma));
    }
    if let Some(ext) = lower.strip_prefix("drizzle.config.") {
        if ["ts", "js", "mjs", "cjs", "mts", "cts"].contains(&ext) {
            return Some(Interest::Config(|f| &mut f.drizzle));
        }
    }
    if let Some(ext) = lower.strip_prefix("knexfile.") {
        if ["ts", "js", "mjs", "cjs"].contains(&ext) {
            return Some(Interest::Config(|f| &mut f.knex));
        }
    }
    let parent = path.parent().and_then(Path::file_name).and_then(|s| s.to_str()).unwrap_or("");
    if lower == "config.toml" && parent == "supabase" {
        return Some(Interest::Config(|f| &mut f.supabase));
    }
    if lower == "database.yml" && parent == "config" {
        return Some(Interest::Config(|f| &mut f.rails));
    }
    if lower == "settings.py" || (parent == "settings" && lower.ends_with(".py") && lower != "__init__.py") {
        return Some(Interest::Config(|f| &mut f.django));
    }
    if lower == "manage.py" {
        return Some(Interest::ManagePy);
    }
    if is_compose_file(&lower) {
        return Some(Interest::Config(|f| &mut f.compose));
    }
    if lower.ends_with(".db") || lower.ends_with(".sqlite") || lower.ends_with(".sqlite3") {
        return Some(Interest::Sqlite);
    }
    None
}

/// `compose.yml`, `compose.<anything>.yml`, `docker-compose.yml`,
/// `docker-compose.<anything>.yml`, also `.yaml` (lower-cased name). Not `composer.yml` and
/// the like.
fn is_compose_file(lower: &str) -> bool {
    let Some(stem) = lower.strip_suffix(".yml").or_else(|| lower.strip_suffix(".yaml")) else {
        return false;
    };
    ["compose", "docker-compose"].iter().any(|base| {
        stem.strip_prefix(base).is_some_and(|rest| rest.is_empty() || (rest.starts_with('.') && rest.len() > 1))
    })
}

/// A Compose file for production by its name or folders (`docker-compose.prod.yml`,
/// `deploy/production/compose.yml`): the services it defines aren't evidence of a
/// development database. `rel` is the path inside the project.
fn is_prod_compose(rel: &str) -> bool {
    rel.to_ascii_lowercase()
        .split(|c: char| !c.is_ascii_alphanumeric())
        .any(|w| w == "prod" || w == "production")
}

/// What a dropped or chosen path is, before scanning it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum PathKind {
    /// A folder to scan.
    Folder,
    /// `/`, the home folder or a folder above it, `/Volumes` and each volume, system
    /// folders: refused ("pick the project's own folder").
    TooBroad,
    /// Documents, Downloads or Desktop themselves: scanned only after the owner confirms.
    Personal,
    /// A SQLite database (by its header, not its name): a new connection to it.
    Sqlite,
    /// Some other file, or nothing there.
    Other,
}

/// See [`PathKind`]. `home` is the owner's home folder.
pub fn path_kind(path: &Path, home: Option<&Path>) -> PathKind {
    let Ok(p) = crate::platform::canonicalize(path) else {
        return PathKind::Other;
    };
    if p.is_file() {
        return if is_sqlite_file(&p) { PathKind::Sqlite } else { PathKind::Other };
    }
    if !p.is_dir() {
        return PathKind::Other;
    }
    if p.parent().is_none() || is_system_folder(&p) {
        return PathKind::TooBroad;
    }
    let Some(home) = home.and_then(|h| crate::platform::canonicalize(h).ok()) else {
        return PathKind::Folder;
    };
    // The home folder and every folder above it (`/Users`): scanning one walks into home.
    if is_at_or_above(&p, &home) {
        return PathKind::TooBroad;
    }
    let personal = |above: &Path| ["Documents", "Downloads", "Desktop"].iter().any(|d| same_path(&p, &above.join(d)));
    // OneDrive moves these folders into its own on many PCs.
    if personal(&home) || crate::platform::one_drive().is_some_and(|d| same_path(&p, &d) || personal(&d)) {
        return PathKind::Personal;
    }
    PathKind::Folder
}

/// Case-insensitive path comparison (the default macOS volume ignores case).
fn same_path(a: &Path, b: &Path) -> bool {
    a.to_string_lossy().to_lowercase() == b.to_string_lossy().to_lowercase()
}

/// `p` is `home` or a folder above it, ignoring case.
fn is_at_or_above(p: &Path, home: &Path) -> bool {
    let p = p.to_string_lossy().to_lowercase();
    let sep = std::path::MAIN_SEPARATOR;
    let p = p.trim_end_matches(sep);
    let h = home.to_string_lossy().to_lowercase();
    let h = h.trim_end_matches(sep);
    h == p || h.strip_prefix(p).is_some_and(|rest| rest.starts_with(sep))
}

/// System folders, mount points and the like: never a project.
/// `/Volumes` and each volume under it, `/System` and below, the temporary folders of
/// [`is_temp_root`], and these folders themselves (not what is inside them, so
/// `/private/tmp/my-app` is still scanned).
fn is_system_folder(p: &Path) -> bool {
    if crate::platform::WINDOWS {
        return crate::platform::is_system_folder(p);
    }
    const EXACT: [&str; 17] = [
        "/applications", "/library", "/private", "/private/var", "/private/tmp", "/private/etc", "/usr", "/usr/local", "/bin", "/sbin",
        "/opt", "/opt/homebrew", "/cores", "/dev", "/etc", "/var", "/tmp",
    ];
    let lower = p.to_string_lossy().to_lowercase();
    let lower = lower.trim_end_matches('/');
    if EXACT.contains(&lower) || lower == "/system" || lower.starts_with("/system/") || lower == "/volumes" {
        return true;
    }
    if is_temp_root(lower) {
        return true;
    }
    // `/Volumes/<name>`: a mounted disk.
    lower.strip_prefix("/volumes/").is_some_and(|rest| !rest.is_empty() && !rest.contains('/'))
}

/// Every app's temporary files: `/var/folders`, the two levels
/// below it, the `T` (`$TMPDIR`) and `C` folders of each user there, and `$TMPDIR` itself
/// wherever it is. A project made inside one (`mktemp -d`) is still scanned. `lower`:
/// canonical, lower-cased, no trailing `/`.
fn is_temp_root(lower: &str) -> bool {
    let rest = ["/private/var/folders", "/var/folders"]
        .iter()
        .find_map(|base| lower.strip_prefix(base).filter(|r| r.is_empty() || r.starts_with('/')));
    if let Some(rest) = rest {
        let parts: Vec<&str> = rest.split('/').filter(|x| !x.is_empty()).collect();
        if parts.len() <= 2 || (parts.len() == 3 && matches!(parts.get(2), Some(&("t" | "c")))) {
            return true;
        }
    }
    std::env::var_os("TMPDIR")
        .and_then(|t| crate::platform::canonicalize(Path::new(&t)).ok())
        .is_some_and(|t| t.to_string_lossy().to_lowercase().trim_end_matches('/') == lower)
}

/// The first 16 bytes are `SQLite format 3\0`.
pub fn is_sqlite_file(path: &Path) -> bool {
    let mut head = [0u8; 16];
    std::fs::File::open(path)
        .and_then(|mut f| f.read_exact(&mut head))
        .map(|_| &head == b"SQLite format 3\0")
        .unwrap_or(false)
}

fn rel(root: &Path, p: &Path) -> String {
    crate::platform::paths::with_slashes(p.strip_prefix(root).unwrap_or(p))
}

fn walk(root: &Path, cancel: &AtomicBool, stats: &mut ScanStats, skipped: &mut Vec<Skipped>) -> Result<Files, ScanError> {
    let mut files = Files::default();
    let mut visited: HashSet<PathBuf> = HashSet::new();
    visited.insert(root.to_owned());
    let mut stack = vec![(root.to_owned(), 0usize)];
    while let Some((dir, depth)) = stack.pop() {
        if cancel.load(Ordering::Relaxed) {
            return Err(ScanError::Cancelled);
        }
        let Ok(rd) = std::fs::read_dir(&dir) else { continue };
        for entry in rd.flatten() {
            stats.entries += 1;
            if stats.entries >= MAX_ENTRIES {
                stats.truncated = true;
                return Ok(files);
            }
            if stats.entries.is_multiple_of(4096) && cancel.load(Ordering::Relaxed) {
                return Err(ScanError::Cancelled);
            }
            let name_os = entry.file_name();
            let Some(name) = name_os.to_str() else { continue };
            let Ok(ft) = entry.file_type() else { continue };
            let mut path = entry.path();
            let mut is_dir = ft.is_dir();
            let mut is_file = ft.is_file();
            if ft.is_symlink() {
                // Follow only links that stay inside the project.
                let Ok(target) = crate::platform::canonicalize(&path) else { continue };
                if !target.starts_with(root) {
                    let interesting = interest(&path, name).is_some();
                    let meta_dir = std::fs::metadata(&target).map(|m| m.is_dir()).unwrap_or(false);
                    if interesting || (meta_dir && !SKIP_DIRS.contains(&name)) {
                        skipped.push(Skipped {
                            file: rel(root, &path),
                            reason: SkipReason::LinkOutsideProject,
                        });
                    }
                    continue;
                }
                let Ok(meta) = std::fs::metadata(&target) else { continue };
                is_dir = meta.is_dir();
                is_file = meta.is_file();
                if is_dir {
                    path = target;
                }
            }
            if is_dir {
                if SKIP_DIRS.contains(&name) || depth + 1 > MAX_DEPTH {
                    continue;
                }
                // A Python virtualenv under any name.
                if path.join("pyvenv.cfg").exists() {
                    continue;
                }
                let canon = if ft.is_symlink() { path.clone() } else { crate::platform::canonicalize(&path).unwrap_or_else(|_| path.clone()) };
                if visited.insert(canon) {
                    stack.push((path, depth + 1));
                }
                continue;
            }
            if !is_file {
                continue;
            }
            match interest(&path, name) {
                Some(Interest::Config(list)) => {
                    let size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
                    if size > MAX_CONFIG_BYTES {
                        skipped.push(Skipped {
                            file: rel(root, &path),
                            reason: SkipReason::TooLarge,
                        });
                        continue;
                    }
                    list(&mut files).push(path);
                }
                Some(Interest::Sqlite) => {
                    if is_sqlite_file(&path) {
                        files.sqlite.push(path);
                    }
                }
                Some(Interest::ManagePy) => files.manage_py.push(path),
                None => {}
            }
        }
    }
    Ok(files)
}

// ---------------------------------------------------------------------------------------
// Assembling
// ---------------------------------------------------------------------------------------

struct EnvSet {
    path: PathBuf,
    env: FileEnv,
    file: EnvFile,
}

/// Parses one file under a fresh per-file [`Budget`]. `Err(Cancelled)` when the scan was
/// cancelled meanwhile; `Ok(Err(stop))` when the file hit a limit (it is reported as not read).
fn parse_file<T>(cancel: &AtomicBool, parse: impl FnOnce(&Budget) -> T) -> Result<Result<T, Stop>, ScanError> {
    if cancel.load(Ordering::Relaxed) {
        return Err(ScanError::Cancelled);
    }
    let b = Budget::new(cancel, budget::WALL_LIMIT);
    let out = parse(&b);
    match b.stopped() {
        Some(Stop::Cancelled) => Err(ScanError::Cancelled),
        Some(stop) => Ok(Err(stop)),
        None => Ok(Ok(out)),
    }
}

fn not_read_code(timed_out: bool) -> ProblemCode {
    if timed_out {
        ProblemCode::FileTimedOut
    } else {
        ProblemCode::FileTooComplex
    }
}

fn read_text(path: &Path, stats: &mut ScanStats) -> Option<String> {
    let bytes = std::fs::read(path).ok()?;
    if bytes.len() as u64 > MAX_CONFIG_BYTES {
        return None;
    }
    stats.files_read += 1;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

/// Loads `.env` files: per folder, `.env` and `.env.local` first (their values are what
/// `${VAR}` in the other files of the folder and below can refer to).
fn load_envs(root: &Path, paths: &[PathBuf], stats: &mut ScanStats, cancel: &AtomicBool) -> Result<Vec<EnvSet>, ScanError> {
    let mut by_dir: BTreeMap<PathBuf, Vec<&PathBuf>> = BTreeMap::new();
    for p in paths {
        by_dir.entry(p.parent().map(Path::to_owned).unwrap_or_default()).or_default().push(p);
    }
    let mut bases: HashMap<PathBuf, HashMap<String, Zeroizing<String>>> = HashMap::new();
    let mut out = Vec::new();
    for (dir, mut files) in by_dir {
        // Base values visible to this folder: the ancestors' base values, then its own.
        let mut outer: HashMap<String, Zeroizing<String>> = HashMap::new();
        let mut anc = dir.parent();
        let mut chain = Vec::new();
        while let Some(a) = anc {
            if !a.starts_with(root) {
                break;
            }
            chain.push(a.to_owned());
            anc = a.parent();
        }
        for a in chain.iter().rev() {
            if let Some(b) = bases.get(a) {
                for (k, v) in b {
                    outer.insert(k.clone(), v.clone());
                }
            }
        }
        let order = |p: &&PathBuf| {
            let n = p.file_name().and_then(|s| s.to_str()).unwrap_or("");
            match n {
                ".env" => 0,
                ".env.local" => 1,
                _ => 2,
            }
        };
        files.sort_by_key(|p| (order(p), p.to_path_buf()));
        let mut base = outer.clone();
        for p in files {
            let name = p.file_name().and_then(|s| s.to_str()).unwrap_or("");
            let env = envfile::file_env(name).unwrap_or(FileEnv::Unnamed);
            let Some(text) = read_text(p, stats) else { continue };
            let lookup = if env == FileEnv::Template { HashMap::new() } else { base.clone() };
            let file = parse_file(cancel, |b| envfile::parse_with(&text, &lookup, b))?.unwrap_or_else(|stop| EnvFile {
                gave_up: true,
                timed_out: stop == Stop::TimeUp,
                ..EnvFile::default()
            });
            if matches!(name, ".env" | ".env.local") {
                for v in &file.vars {
                    base.insert(v.name.clone(), v.value.clone());
                }
            }
            out.push(EnvSet {
                path: p.clone(),
                env,
                file,
            });
        }
        bases.insert(dir, base);
    }
    Ok(out)
}

fn new_found(kind: Option<DbKind>, source: SourceRef, source_key: String) -> Found {
    Found {
        id: uuid::Uuid::new_v4().to_string(),
        source_key,
        kind,
        sources: vec![source],
        host: None,
        port: None,
        user: None,
        database: None,
        file_path: None,
        uri: None,
        auth_source: None,
        ssl_asked: None,
        connect_timeout_secs: None,
        password: None,
        pgbouncer: false,
        status: Status::Ready,
        problems: Vec::new(),
        params: Vec::new(),
        notes: Vec::new(),
        unsupported: None,
        cockroach: false,
        masked: None,
        compose_service: false,
        file_envs: Vec::new(),
        var_names: Vec::new(),
        sections: Vec::new(),
    }
}

fn apply_parsed(f: &mut Found, p: Parsed, base_dir: &Path) {
    f.kind = p.kind.or(f.kind);
    f.host = p.host;
    f.port = p.port;
    f.user = p.user;
    f.database = p.database;
    f.uri = p.uri;
    f.auth_source = p.auth_source;
    f.ssl_asked = p.ssl_mode;
    f.connect_timeout_secs = p.connect_timeout_secs;
    f.pgbouncer = p.pgbouncer;
    f.params = p.params;
    f.notes = p.notes;
    f.masked = Some(p.masked);
    f.password = p.password.filter(|pw| !pw.is_empty());
    if f.notes.contains(&ParseNote::Cockroach) {
        f.cockroach = true;
    }
    if let Some(fp) = p.file_path {
        f.file_path = Some(resolve_path(base_dir, &fp));
    }
}

fn resolve_path(base: &Path, p: &str) -> String {
    let path = Path::new(p);
    let joined = if path.is_absolute() { path.to_owned() } else { base.join(path) };
    // Normalise `./` and `../` without touching the file system.
    let mut out = PathBuf::new();
    for c in joined.components() {
        match c {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out.to_string_lossy().into_owned()
}

/// Component variables of one family: `DB_HOST` / `DB_PORT` / …
struct Family {
    prefix: &'static str,
    kind: Option<DbKind>,
    host: &'static [&'static str],
    port: &'static [&'static str],
    user: &'static [&'static str],
    password: &'static [&'static str],
    database: &'static [&'static str],
}

const FAMILIES: &[Family] = &[
    Family { prefix: "PG", kind: Some(DbKind::Postgres), host: &["PGHOST", "PGHOSTADDR"], port: &["PGPORT"], user: &["PGUSER"], password: &["PGPASSWORD"], database: &["PGDATABASE"] },
    Family { prefix: "POSTGRES_", kind: Some(DbKind::Postgres), host: &["POSTGRES_HOST"], port: &["POSTGRES_PORT"], user: &["POSTGRES_USER"], password: &["POSTGRES_PASSWORD"], database: &["POSTGRES_DATABASE", "POSTGRES_DB"] },
    Family { prefix: "MYSQL_", kind: Some(DbKind::Mysql), host: &["MYSQL_HOST", "MYSQLHOST"], port: &["MYSQL_PORT", "MYSQLPORT"], user: &["MYSQL_USER", "MYSQLUSER"], password: &["MYSQL_PASSWORD", "MYSQLPASSWORD"], database: &["MYSQL_DATABASE", "MYSQLDATABASE"] },
    Family { prefix: "REDIS_", kind: Some(DbKind::Redis), host: &["REDIS_HOST"], port: &["REDIS_PORT"], user: &["REDIS_USER", "REDIS_USERNAME"], password: &["REDIS_PASSWORD"], database: &["REDIS_DB"] },
    Family { prefix: "DB_", kind: None, host: &["DB_HOST"], port: &["DB_PORT"], user: &["DB_USER", "DB_USERNAME"], password: &["DB_PASSWORD", "DB_PASS"], database: &["DB_NAME", "DB_DATABASE"] },
    Family { prefix: "DATABASE_", kind: None, host: &["DATABASE_HOST"], port: &["DATABASE_PORT"], user: &["DATABASE_USER", "DATABASE_USERNAME"], password: &["DATABASE_PASSWORD"], database: &["DATABASE_NAME"] },
];

fn kind_from_word(w: &str) -> Option<DbKind> {
    match w.trim().to_ascii_lowercase().as_str() {
        "pgsql" | "pg" | "postgres" | "postgresql" | "django.db.backends.postgresql" => Some(DbKind::Postgres),
        "mysql" | "mysql2" | "mariadb" | "django.db.backends.mysql" => Some(DbKind::Mysql),
        "sqlite" | "sqlite3" | "django.db.backends.sqlite3" => Some(DbKind::Sqlite),
        "mongodb" | "mongo" => Some(DbKind::Mongodb),
        "redis" => Some(DbKind::Redis),
        _ => None,
    }
}

fn kind_from_port(p: Option<u16>) -> Option<DbKind> {
    match p? {
        5432 | 6543 | 54322 | 26257 => Some(DbKind::Postgres),
        3306 | 3307 => Some(DbKind::Mysql),
        27017 => Some(DbKind::Mongodb),
        6379 | 6380 => Some(DbKind::Redis),
        _ => None,
    }
}

struct Ctx<'a> {
    root: &'a Path,
    envs: Vec<EnvSet>,
    found: Vec<Found>,
}

impl Ctx<'_> {
    fn src_env(&self, set: &EnvSet, name: &str, line: u32) -> SourceRef {
        SourceRef {
            framework: Framework::Env,
            file: rel(self.root, &set.path),
            line: Some(line),
            key: Some(name.to_owned()),
        }
    }

    /// Candidates straight from `.env` files.
    fn add_env_files(&mut self) {
        let mut new = Vec::new();
        for set in &self.envs {
            let file_rel = rel(self.root, &set.path);
            let dir = set.path.parent().unwrap_or(self.root).to_owned();
            if set.file.gave_up {
                let mut f = new_found(None, SourceRef { framework: Framework::Env, file: file_rel.clone(), line: None, key: None }, format!("{file_rel}:"));
                f.status = Status::Unresolved;
                f.problems.push(Problem { code: not_read_code(set.file.timed_out), file: file_rel.clone(), line: None, name: None });
                f.file_envs.push(set.env);
                new.push(f);
            }
            for p in &set.file.problems {
                let mut f = new_found(None, self.src_env(set, &p.name, p.line), format!("{file_rel}:{}", p.name));
                f.status = Status::Unresolved;
                f.problems.push(Problem { code: ProblemCode::UnterminatedQuote, file: file_rel.clone(), line: Some(p.line), name: Some(p.name.clone()) });
                f.file_envs.push(set.env);
                f.var_names.push(p.name.clone());
                new.push(f);
            }
            let mut used: HashSet<&str> = HashSet::new();
            // Values over the cap: one item per file (a file of thousands would otherwise list
            // thousands), naming the first few.
            let mut too_long_at: Option<usize> = None;
            for v in &set.file.vars {
                // The Supabase project URL is not a database connection string.
                if v.name.ends_with("SUPABASE_URL") {
                    continue;
                }
                let key = format!("{file_rel}:{}", v.name);
                if v.too_long {
                    let problem = Problem { code: ProblemCode::ValueTooLong, file: file_rel.clone(), line: Some(v.line), name: Some(v.name.clone()) };
                    match too_long_at.and_then(|i| new.get_mut(i)) {
                        Some(f) => {
                            if f.problems.len() < 5 {
                                f.problems.push(problem);
                            }
                        }
                        None => {
                            let mut f = new_found(None, self.src_env(set, &v.name, v.line), key);
                            f.status = Status::Unresolved;
                            f.problems.push(problem);
                            f.file_envs.push(set.env);
                            f.var_names.push(v.name.clone());
                            too_long_at = Some(new.len());
                            new.push(f);
                        }
                    }
                    continue;
                }
                if v.value.trim().is_empty() {
                    continue;
                }
                match connstr::parse(&v.value) {
                    Ok(p) => {
                        used.insert(v.name.as_str());
                        let mut f = new_found(p.kind, self.src_env(set, &v.name, v.line), key);
                        apply_parsed(&mut f, p, &dir);
                        f.file_envs.push(set.env);
                        f.var_names.push(v.name.clone());
                        if !v.unresolved.is_empty() {
                            f.status = Status::Unresolved;
                            f.problems.push(Problem { code: ProblemCode::RefersToOtherVars, file: file_rel.clone(), line: Some(v.line), name: Some(v.unresolved.join(", ")) });
                        }
                        new.push(f);
                    }
                    Err(connstr::ParseFailure::Unsupported) => {
                        used.insert(v.name.as_str());
                        let mut f = new_found(None, self.src_env(set, &v.name, v.line), key);
                        f.status = Status::Unsupported;
                        f.unsupported = connstr::unsupported_name(&v.value).map(str::to_owned);
                        f.file_envs.push(set.env);
                        new.push(f);
                    }
                    Err(_) => {
                        // A URL-named variable whose value is not a connection string.
                        if v.name.ends_with("_URL") || v.name.ends_with("_URI") {
                            used.insert(v.name.as_str());
                            let mut f = new_found(None, self.src_env(set, &v.name, v.line), key);
                            f.status = Status::Unresolved;
                            let code = if v.unresolved.is_empty() { ProblemCode::NotConnectionString } else { ProblemCode::RefersToOtherVars };
                            f.problems.push(Problem { code, file: file_rel.clone(), line: Some(v.line), name: Some(if v.unresolved.is_empty() { v.name.clone() } else { v.unresolved.join(", ") }) });
                            f.file_envs.push(set.env);
                            f.var_names.push(v.name.clone());
                            new.push(f);
                        }
                    }
                }
            }
            // Component families.
            for fam in FAMILIES {
                let get = |names: &[&str]| names.iter().find_map(|n| set.file.get(n));
                let host = get(fam.host);
                let fam_vars: Vec<&envfile::EnvVar> = set.file.vars.iter().filter(|v| {
                    [fam.host, fam.port, fam.user, fam.password, fam.database].iter().any(|l| l.contains(&v.name.as_str()))
                }).collect();
                if fam_vars.is_empty() {
                    continue;
                }
                // Docker Compose style (POSTGRES_USER / MYSQL_DATABASE without a host): the
                // container published on this machine.
                let compose_style = host.is_none() && matches!(fam.prefix, "POSTGRES_" | "MYSQL_") && (get(fam.user).is_some() || get(fam.database).is_some());
                if host.is_none() && !compose_style {
                    continue;
                }
                let first_line = fam_vars.iter().map(|v| v.line).min().unwrap_or(1);
                let key = format!("{file_rel}:{}*", fam.prefix);
                let mut f = new_found(fam.kind, SourceRef { framework: Framework::Env, file: file_rel.clone(), line: Some(first_line), key: Some(format!("{}*", fam.prefix)) }, key);
                f.host = Some(host.map(|h| h.value.as_str().to_owned()).unwrap_or_else(|| "localhost".into()));
                f.port = get(fam.port).and_then(|v| v.value.trim().parse().ok());
                f.user = get(fam.user).map(|v| v.value.as_str().to_owned());
                if fam.prefix == "MYSQL_" && f.user.is_none() && set.file.get("MYSQL_ROOT_PASSWORD").is_some() {
                    f.user = Some("root".into());
                }
                f.password = get(fam.password)
                    .or_else(|| if fam.prefix == "MYSQL_" && f.user.as_deref() == Some("root") { set.file.get("MYSQL_ROOT_PASSWORD") } else { None })
                    .map(|v| v.value.clone())
                    // Laravel writes `REDIS_PASSWORD=null` for "no password".
                    .filter(|p| !p.is_empty() && !p.eq_ignore_ascii_case("null"));
                f.database = get(fam.database).map(|v| v.value.as_str().to_owned());
                if fam.prefix == "DB_" {
                    f.kind = ["DB_CONNECTION", "DB_DIALECT", "DB_CLIENT", "DB_ENGINE"].iter().find_map(|n| set.file.get(n)).and_then(|v| kind_from_word(&v.value));
                }
                if f.kind.is_none() {
                    f.kind = kind_from_port(f.port);
                }
                if let Some(m) = ["PGSSLMODE", "DB_SSLMODE", "DATABASE_SSLMODE"].iter().find_map(|n| set.file.get(n)) {
                    f.ssl_asked = connstr::parse(&format!("postgres://h/?sslmode={}", m.value.as_str())).ok().and_then(|p| p.ssl_mode);
                }
                for v in &fam_vars {
                    f.var_names.push(v.name.clone());
                    if v.too_long {
                        f.status = Status::Unresolved;
                        f.problems.push(Problem { code: ProblemCode::ValueTooLong, file: file_rel.clone(), line: Some(v.line), name: Some(v.name.clone()) });
                    }
                    if !v.unresolved.is_empty() {
                        f.status = Status::Unresolved;
                        f.problems.push(Problem { code: ProblemCode::RefersToOtherVars, file: file_rel.clone(), line: Some(v.line), name: Some(v.unresolved.join(", ")) });
                    }
                }
                if f.kind.is_none() {
                    f.status = Status::Unresolved;
                    f.problems.push(Problem { code: ProblemCode::UnknownType, file: file_rel.clone(), line: Some(first_line), name: Some(format!("{}HOST", fam.prefix)) });
                }
                f.file_envs.push(set.env);
                // SQLite via DB_CONNECTION=sqlite: DB_DATABASE is the file.
                if f.kind == Some(DbKind::Sqlite) {
                    f.file_path = f.database.take().map(|d| resolve_path(&dir, &d));
                    f.host = None;
                }
                new.push(f);
            }
            // Supabase project URL without a database connection string.
            for v in &set.file.vars {
                if !v.name.ends_with("SUPABASE_URL") {
                    continue;
                }
                let val = v.value.as_str();
                let Some(project) = val.strip_prefix("https://").and_then(|r| r.split('/').next()).and_then(|h| h.strip_suffix(".supabase.co")) else { continue };
                if project.contains('.') || project.is_empty() {
                    continue;
                }
                let key = format!("{file_rel}:{}", v.name);
                let mut f = new_found(Some(DbKind::Postgres), self.src_env(set, &v.name, v.line), key);
                f.status = Status::Unresolved;
                f.problems.push(Problem { code: ProblemCode::SupabaseProjectOnly, file: file_rel.clone(), line: Some(v.line), name: Some(project.to_owned()) });
                f.file_envs.push(set.env);
                f.var_names.push(v.name.clone());
                new.push(f);
            }
            let _ = used;
        }
        self.found.extend(new);
    }

    /// `.env` files that apply to `dir` (the folder and its ancestors), nearest first.
    fn envs_for(&self, dir: &Path) -> Vec<usize> {
        let mut out: Vec<(usize, usize)> = Vec::new();
        for (i, set) in self.envs.iter().enumerate() {
            let d = set.path.parent().unwrap_or(self.root);
            if dir.starts_with(d) {
                out.push((dir.components().count() - d.components().count(), i));
            }
        }
        out.sort();
        out.into_iter().map(|(_, i)| i).collect()
    }

    /// The value of a variable for a section (`production` reads `.env.production*` first,
    /// then `.env` / `.env.local`; never `.env.development` / `.env.test`).
    fn lookup(&self, dir: &Path, name: &str, section_env: Option<FileEnv>) -> Lookup<'_> {
        let rank = |e: FileEnv| -> Option<u8> {
            match (section_env, e) {
                (_, FileEnv::Template) => None,
                (Some(want), got) if want == got => Some(0),
                (_, FileEnv::Unnamed) => Some(1),
                (None, FileEnv::Development) => Some(2),
                // A named environment reads only its own files and the unnamed ones.
                (Some(_), _) => None,
                (None, _) => Some(5),
            }
        };
        let mut best: Option<(u8, &EnvSet)> = None;
        let mut elsewhere = false;
        for i in self.envs_for(dir) {
            let Some(set) = self.envs.get(i) else { continue };
            if set.file.get(name).is_none() {
                continue;
            }
            match rank(set.env) {
                Some(r) if best.is_none_or(|(b, _)| r < b) => best = Some((r, set)),
                Some(_) => {}
                None => elsewhere |= set.env != FileEnv::Template,
            }
        }
        match best.and_then(|(_, set)| set.file.get(name).map(|v| (set, v))) {
            Some((set, v)) => Lookup::Found { set, value: v.value.clone(), unresolved: v.unresolved.clone(), too_long: v.too_long, line: v.line },
            None if elsewhere => Lookup::OtherEnvOnly,
            None => Lookup::Missing,
        }
    }

    fn hit_source(&self, h: &Hit) -> SourceRef {
        SourceRef {
            framework: h.framework,
            file: rel(self.root, &h.file),
            line: Some(h.line),
            key: h.section.clone(),
        }
    }

    fn add_hit(&mut self, h: Hit) {
        let file_rel = rel(self.root, &h.file);
        let dir = h.file.parent().unwrap_or(self.root).to_owned();
        let section_env = h.section.as_deref().and_then(section_file_env);
        let key = format!("{file_rel}:{}", h.section.clone().unwrap_or_default());
        if let Some(u) = &h.unsupported {
            let mut f = new_found(None, self.hit_source(&h), key);
            f.status = Status::Unsupported;
            f.unsupported = Some(u.clone());
            f.sections.extend(h.section.clone());
            self.found.push(f);
            return;
        }
        // URL form (Prisma url / directUrl, Drizzle url, Knex connection string, Rails url, dj-database-url).
        let urls: Vec<(&str, &Val)> = [("url", h.url.as_ref()), ("directUrl", h.direct_url.as_ref())]
            .into_iter()
            .filter_map(|(k, v)| v.map(|v| (k, v)))
            .collect();
        if !urls.is_empty() {
            // Fields next to a URL (Rails `url:` plus `password:` …): the URL wins; fields we
            // could not read are still pointed out.
            let unreadable: Vec<Problem> = h
                .fields
                .iter()
                .filter_map(|(k, v)| match v {
                    Val::Unknown { line } => Some(Problem { code: ProblemCode::UnreadableValue, file: file_rel.clone(), line: Some(*line), name: Some((*k).to_owned()) }),
                    _ => None,
                })
                .collect();
            let before = self.found.len();
            for (which, v) in urls {
                let key = format!("{key}:{which}");
                match v {
                    Val::Env { name, default } => {
                        if !envfile::is_db_var(name) {
                            match default {
                                Some(d) => self.push_url(&h, d, &dir, key, None),
                                None => {
                                    let mut f = new_found(h.kind, self.hit_source(&h), key);
                                    f.status = Status::Unresolved;
                                    f.problems.push(Problem { code: ProblemCode::VarNotAllowed, file: file_rel.clone(), line: Some(h.line), name: Some(name.clone()) });
                                    f.sections.extend(h.section.clone());
                                    self.found.push(f);
                                }
                            }
                            continue;
                        }
                        // The env candidates for this variable: tag them with the framework.
                        let mut tagged = false;
                        let src = self.hit_source(&h);
                        let section = h.section.clone();
                        for i in self.envs_for(&dir) {
                            let Some(set) = self.envs.get(i) else { continue };
                            let set_rel = rel(self.root, &set.path);
                            let k = format!("{set_rel}:{name}");
                            for f in self.found.iter_mut().filter(|f| f.source_key == k) {
                                if !f.sources.contains(&src) {
                                    f.sources.push(src.clone());
                                }
                                if f.kind.is_none() {
                                    f.kind = h.kind;
                                }
                                if h.cockroach {
                                    f.cockroach = true;
                                }
                                f.sections.extend(section.clone());
                                tagged = true;
                            }
                        }
                        if !tagged {
                            match default {
                                Some(d) => self.push_url(&h, d, &dir, key, None),
                                None => {
                                    let mut f = new_found(h.kind, self.hit_source(&h), key);
                                    f.status = Status::Unresolved;
                                    f.problems.push(Problem { code: ProblemCode::VarNotSet, file: file_rel.clone(), line: Some(h.line), name: Some(name.clone()) });
                                    f.sections.extend(h.section.clone());
                                    self.found.push(f);
                                }
                            }
                        }
                    }
                    Val::Lit(s) => {
                        let lit = s.clone();
                        self.push_url(&h, &lit, &dir, key, None);
                    }
                    Val::Unknown { line } => {
                        let mut f = new_found(h.kind, self.hit_source(&h), key);
                        f.status = Status::Unresolved;
                        f.problems.push(Problem { code: ProblemCode::UnreadableValue, file: file_rel.clone(), line: Some(*line), name: Some(which.to_owned()) });
                        f.sections.extend(h.section.clone());
                        self.found.push(f);
                    }
                }
            }
            if !unreadable.is_empty() {
                for f in self.found.iter_mut().skip(before) {
                    f.problems.extend(unreadable.iter().cloned());
                    if f.status == Status::Ready {
                        f.status = Status::Unresolved;
                    }
                }
            }
            return;
        }
        // Field form.
        let mut f = new_found(h.kind, self.hit_source(&h), key);
        f.sections.extend(h.section.clone());
        if h.cockroach {
            f.cockroach = true;
        }
        let get = |field: &str, f: &mut Found| -> Option<Zeroizing<String>> {
            match h.fields.get(field)? {
                Val::Lit(s) => Some(Zeroizing::new(s.clone())),
                Val::Env { name, default } => {
                    if !envfile::is_db_var(name) {
                        if let Some(d) = default {
                            return Some(Zeroizing::new(d.clone()));
                        }
                        f.problems.push(Problem { code: ProblemCode::VarNotAllowed, file: file_rel.clone(), line: Some(h.line), name: Some(name.clone()) });
                        return None;
                    }
                    match self.lookup(&dir, name, section_env) {
                        Lookup::Found { set, value, unresolved, too_long, line } => {
                            let set_rel = rel(self.root, &set.path);
                            let src = SourceRef { framework: Framework::Env, file: set_rel.clone(), line: Some(line), key: Some(name.clone()) };
                            if !f.sources.contains(&src) {
                                f.sources.push(src);
                            }
                            f.var_names.push(name.clone());
                            f.file_envs.push(set.env);
                            if too_long {
                                f.problems.push(Problem { code: ProblemCode::ValueTooLong, file: set_rel, line: Some(line), name: Some(name.clone()) });
                                return None;
                            }
                            if !unresolved.is_empty() {
                                f.problems.push(Problem { code: ProblemCode::RefersToOtherVars, file: set_rel, line: None, name: Some(unresolved.join(", ")) });
                            }
                            Some(value)
                        }
                        missing => match default {
                            Some(d) => Some(Zeroizing::new(d.clone())),
                            None => {
                                let code = if matches!(missing, Lookup::OtherEnvOnly) { ProblemCode::VarNotSetForEnv } else { ProblemCode::VarNotSet };
                                f.problems.push(Problem { code, file: file_rel.clone(), line: Some(h.line), name: Some(name.clone()) });
                                None
                            }
                        },
                    }
                }
                Val::Unknown { line } => {
                    f.problems.push(Problem { code: ProblemCode::UnreadableValue, file: file_rel.clone(), line: Some(*line), name: Some(field.to_owned()) });
                    None
                }
            }
        };
        let host = get("host", &mut f);
        let port = get("port", &mut f);
        let user = get("user", &mut f);
        let password = get("password", &mut f);
        let database = get("database", &mut f);
        let filename = get("filename", &mut f);
        let sslmode = get("sslmode", &mut f);
        if let Some(Val::Unknown { line }) = h.fields.get("spread") {
            f.problems.push(Problem { code: ProblemCode::UnreadableValue, file: file_rel.clone(), line: Some(*line), name: Some("...".into()) });
        }
        f.host = host.map(|s| s.as_str().to_owned()).filter(|s| !s.is_empty());
        f.port = port.and_then(|p| p.trim().parse().ok());
        f.user = user.map(|s| s.as_str().to_owned()).filter(|s| !s.is_empty());
        f.password = password.filter(|p| !p.is_empty());
        f.database = database.map(|s| s.as_str().to_owned()).filter(|s| !s.is_empty());
        if let Some(m) = sslmode {
            let m = m.as_str();
            f.ssl_asked = match m {
                "true" => Some(SslMode::Require),
                "false" => Some(SslMode::Disable),
                other => connstr::parse(&format!("postgres://h/?sslmode={other}")).ok().and_then(|p| p.ssl_mode),
            };
        }
        if f.kind == Some(DbKind::Sqlite) {
            f.host = None;
            match filename.or_else(|| f.database.take().map(Zeroizing::new)) {
                Some(p) => {
                    let p = p.as_str().trim_start_matches("file:").to_owned();
                    f.file_path = Some(resolve_path(&h.base_dir, &p));
                }
                None => f.problems.push(Problem { code: ProblemCode::MissingHost, file: file_rel.clone(), line: Some(h.line), name: None }),
            }
        } else if f.host.is_none() && h.fields.contains_key("host") {
            // Host given but unreadable / unset: already a problem above.
        } else if f.host.is_none() && f.kind.is_some() {
            // No host at all: the framework's default (local).
            f.host = Some("localhost".into());
        }
        if f.kind.is_none() {
            f.problems.push(Problem { code: ProblemCode::UnknownType, file: file_rel.clone(), line: Some(h.line), name: None });
        }
        if !f.problems.is_empty() {
            f.status = Status::Unresolved;
        }
        self.found.push(f);
    }

    fn push_url(&mut self, h: &Hit, url: &str, dir: &Path, key: String, _var: Option<&str>) {
        let file_rel = rel(self.root, &h.file);
        let mut f = new_found(h.kind, self.hit_source(h), key);
        f.sections.extend(h.section.clone());
        match connstr::parse(url) {
            Ok(p) => {
                let base = if h.framework == Framework::Prisma { dir.to_owned() } else { h.base_dir.clone() };
                apply_parsed(&mut f, p, &base);
                if h.cockroach {
                    f.cockroach = true;
                }
            }
            Err(connstr::ParseFailure::Unsupported) => {
                f.status = Status::Unsupported;
                f.unsupported = connstr::unsupported_name(url).map(str::to_owned);
            }
            Err(_) => {
                f.status = Status::Unresolved;
                f.problems.push(Problem { code: ProblemCode::NotConnectionString, file: file_rel, line: Some(h.line), name: None });
            }
        }
        self.found.push(f);
    }
}

/// A variable looked up for a config section.
enum Lookup<'a> {
    Found { set: &'a EnvSet, value: Zeroizing<String>, unresolved: Vec<String>, too_long: bool, line: u32 },
    /// Set, but only in `.env` files of another environment.
    OtherEnvOnly,
    Missing,
}

fn section_file_env(s: &str) -> Option<FileEnv> {
    let first = s.split('.').next().unwrap_or(s).to_ascii_lowercase();
    Some(match first.as_str() {
        "production" | "prod" | "live" => FileEnv::Production,
        "staging" | "stage" | "preview" => FileEnv::Staging,
        "development" | "dev" | "local" => FileEnv::Development,
        "test" | "testing" | "ci" => FileEnv::Test,
        _ => return None,
    })
}

fn word_env(name: &str) -> Option<Environment> {
    let words: Vec<String> = name.split(['_', '-', '.']).map(|w| w.to_ascii_uppercase()).collect();
    let has = |ws: &[&str]| words.iter().any(|w| ws.contains(&w.as_str()));
    if has(&["PROD", "PRODUCTION", "LIVE", "STAGING", "STAGE"]) {
        return Some(Environment::Prod);
    }
    if has(&["TEST", "TESTING", "CI"]) {
        return Some(Environment::Test);
    }
    if has(&["DEV", "DEVELOPMENT", "LOCAL"]) {
        return Some(Environment::Dev);
    }
    None
}

/// Development or production, with the reasons. When it can't be told: production.
pub fn classify(f: &Found) -> (Environment, Vec<Reason>) {
    let mut reasons: Vec<Reason> = Vec::new();
    fn add(reasons: &mut Vec<Reason>, signal: Signal, value: String, points_to: Environment) {
        let r = Reason { signal, value, points_to };
        if !reasons.contains(&r) {
            reasons.push(r);
        }
    }
    let mut push = |signal, value: String, points_to| add(&mut reasons, signal, value, points_to);
    for s in f.sources.iter().filter(|s| s.framework == Framework::Env) {
        let name = Path::new(&s.file).file_name().and_then(|n| n.to_str()).unwrap_or("").to_owned();
        match envfile::file_env(&name) {
            Some(FileEnv::Production | FileEnv::Staging) => push(Signal::FileName, name, Environment::Prod),
            Some(FileEnv::Development) => push(Signal::FileName, name, Environment::Dev),
            Some(FileEnv::Test) => push(Signal::FileName, name, Environment::Test),
            _ => {}
        }
    }
    for v in &f.var_names {
        if let Some(e) = word_env(v) {
            push(Signal::VarName, v.clone(), e);
        }
    }
    for s in &f.sections {
        match section_file_env(s) {
            Some(FileEnv::Production | FileEnv::Staging) => push(Signal::Section, s.clone(), Environment::Prod),
            Some(FileEnv::Development) => push(Signal::Section, s.clone(), Environment::Dev),
            Some(FileEnv::Test) => push(Signal::Section, s.clone(), Environment::Test),
            _ => {}
        }
    }
    // Where the database is. Only an address on this computer lets a development / test name
    // decide; a remote one with such a name is "can't tell", so production.
    #[derive(PartialEq)]
    enum Place {
        Local,
        Service,
        Remote,
        Unknown,
    }
    let place = match (&f.file_path, &f.host) {
        (Some(p), _) => {
            push(Signal::SqliteInProject, Path::new(p).file_name().and_then(|n| n.to_str()).unwrap_or("").to_owned(), Environment::Dev);
            Place::Local
        }
        (None, Some(h)) if is_local_host(h) => {
            push(Signal::LocalHost, h.clone(), Environment::Dev);
            Place::Local
        }
        (None, Some(h)) if f.compose_service && is_service_name(h) => {
            push(Signal::ServiceName, h.clone(), Environment::Dev);
            Place::Service
        }
        (None, Some(h)) => {
            push(Signal::RemoteHost, h.clone(), Environment::Prod);
            Place::Remote
        }
        (None, None) => Place::Unknown,
    };
    drop(push);
    let any = |e: Environment, sig: &[Signal]| reasons.iter().any(|r| r.points_to == e && sig.contains(&r.signal));
    let named = [Signal::FileName, Signal::VarName, Signal::Section];
    let named_prod = any(Environment::Prod, &named);
    let named_test = any(Environment::Test, &named);
    let named_dev = any(Environment::Dev, &named);
    let on_this_computer = matches!(place, Place::Local | Place::Service);
    let env = if named_prod {
        Environment::Prod
    } else if on_this_computer && named_test {
        Environment::Test
    } else if on_this_computer && named_dev || place == Place::Local {
        Environment::Dev
    } else {
        Environment::Prod
    };
    if env == Environment::Prod && !named_prod {
        if named_dev || named_test {
            let host = f.host.clone().unwrap_or_default();
            let signal = if named_dev { Signal::DevNameRemoteHost } else { Signal::TestNameRemoteHost };
            add(&mut reasons, signal, host, Environment::Prod);
            reasons.retain(|r| r.signal != Signal::RemoteHost);
        } else {
            add(&mut reasons, Signal::Unclear, String::new(), Environment::Prod);
        }
    }
    (env, reasons)
}

/// Same database (for merging and for "already added").
pub fn fingerprint(kind: Option<DbKind>, host: Option<&str>, port: Option<u16>, user: Option<&str>, database: Option<&str>, file: Option<&str>) -> String {
    let k = kind.map(|k| format!("{k:?}")).unwrap_or_default();
    if let Some(f) = file {
        return format!("{k}|file|{f}");
    }
    let port = port.or_else(|| kind.map(crate::connect::default_port)).unwrap_or(0);
    format!(
        "{k}|{}|{port}|{}|{}",
        host.unwrap_or("localhost").trim().to_ascii_lowercase(),
        user.unwrap_or("").trim(),
        database.unwrap_or("").trim()
    )
}

impl Found {
    pub fn fingerprint(&self) -> String {
        fingerprint(self.kind, self.host.as_deref(), self.port, self.user.as_deref(), self.database.as_deref(), self.file_path.as_deref())
    }

    pub fn provider(&self) -> Option<ProviderInfo> {
        providers::detect(self.kind?, self.host.as_deref()?, self.port)
    }

    /// The TLS level a new connection gets.
    pub fn ssl_mode(&self) -> Option<SslMode> {
        let kind = self.kind?;
        if kind == DbKind::Sqlite {
            return None;
        }
        match self.provider().and_then(|p| p.tls) {
            Some(policy) => Some(providers::ssl_for(policy, self.ssl_asked)),
            None => Some(self.ssl_asked.unwrap_or(match kind {
                DbKind::Postgres | DbKind::Mysql => SslMode::Prefer,
                _ => SslMode::Disable,
            })),
        }
    }

    pub fn view(&self) -> FoundView {
        let (environment, reasons) = classify(self);
        FoundView {
            id: self.id.clone(),
            source_key: self.source_key.clone(),
            kind: self.kind,
            sources: self.sources.clone(),
            host: self.host.clone(),
            port: self.port,
            user: self.user.clone(),
            database: self.database.clone(),
            file_path: self.file_path.clone(),
            has_password: self.password.is_some(),
            ssl_mode: self.ssl_mode(),
            provider: self.provider(),
            transaction_pool: self.kind.is_some_and(|k| providers::transaction_pooled(k, self.host.as_deref(), self.port, self.pgbouncer.then_some(true))),
            environment,
            reasons,
            status: self.status,
            problems: self.problems.clone(),
            params: self.params.clone(),
            notes: self.notes.clone(),
            unsupported: self.unsupported.clone(),
            cockroach: self.cockroach || self.provider().is_some_and(|p| p.provider == providers::Provider::Cockroach),
            masked: self.masked.clone(),
            existing: None,
            change: None,
        }
    }
}

/// Merges candidates that are the same database (same kind, host, port, user, database).
fn merge(found: Vec<Found>) -> Vec<Found> {
    let mut out: Vec<Found> = Vec::new();
    for f in found {
        let mergeable = f.status == Status::Ready && f.kind.is_some() && (f.host.is_some() || f.file_path.is_some());
        if mergeable {
            if let Some(o) = out.iter_mut().find(|o| o.status == Status::Ready && o.fingerprint() == f.fingerprint()) {
                for s in f.sources {
                    if !o.sources.contains(&s) {
                        o.sources.push(s);
                    }
                }
                o.var_names.extend(f.var_names);
                o.file_envs.extend(f.file_envs);
                o.sections.extend(f.sections);
                if o.password.is_none() {
                    o.password = f.password;
                }
                o.pgbouncer |= f.pgbouncer;
                continue;
            }
        }
        out.push(f);
    }
    out
}

/// Reads the project. Blocking (run it on a blocking thread); checks `cancel` as it goes.
pub fn scan(root: &Path, cancel: &AtomicBool) -> Result<ScanResult, ScanError> {
    let started = Instant::now();
    let meta = std::fs::metadata(root).map_err(ScanError::Io)?;
    if !meta.is_dir() {
        return Err(ScanError::NotADirectory);
    }
    let root = crate::platform::canonicalize(root).map_err(ScanError::Io)?;
    let home = Some(crate::platform::home());
    if path_kind(&root, home.as_deref()) == PathKind::TooBroad {
        return Err(ScanError::TooBroad);
    }
    let mut stats = ScanStats::default();
    let mut skipped = Vec::new();
    let files = walk(&root, cancel, &mut stats, &mut skipped)?;

    let envs = load_envs(&root, &files.env, &mut stats, cancel)?;
    let mut ctx = Ctx { root: &root, envs, found: Vec::new() };
    ctx.add_env_files();
    if cancel.load(Ordering::Relaxed) {
        return Err(ScanError::Cancelled);
    }

    let django_root = |p: &Path| -> PathBuf {
        // BASE_DIR: the folder with manage.py above the settings file, else its grandparent.
        files
            .manage_py
            .iter()
            .filter_map(|m| m.parent())
            .filter(|d| p.starts_with(d))
            .max_by_key(|d| d.components().count())
            .map(Path::to_owned)
            .unwrap_or_else(|| p.parent().and_then(Path::parent).unwrap_or(&root).to_owned())
    };
    let mut hits: Vec<Hit> = Vec::new();
    // Each config file under its own budget; one that takes too long is reported, not read.
    let mut too_complex: Vec<(Framework, &PathBuf, Stop)> = Vec::new();
    let lists: [(Framework, &Vec<PathBuf>); 6] = [
        (Framework::Prisma, &files.prisma),
        (Framework::Drizzle, &files.drizzle),
        (Framework::Supabase, &files.supabase),
        (Framework::Knex, &files.knex),
        (Framework::Django, &files.django),
        (Framework::Rails, &files.rails),
    ];
    for (fw, paths) in lists {
        for p in paths {
            let Some(t) = read_text(p, &mut stats) else { continue };
            let parsed = parse_file(cancel, |b| match fw {
                Framework::Prisma => frameworks::prisma(p, &t, b),
                Framework::Drizzle => frameworks::drizzle(p, &t, b),
                Framework::Supabase => frameworks::supabase_toml(p, &t, b),
                Framework::Knex => frameworks::knex(p, &t, b),
                Framework::Django => {
                    let mut hs = frameworks::django(p, &t, &django_root(p), b);
                    // `settings/production.py`: the module name is the environment.
                    if p.parent().and_then(Path::file_name).and_then(|s| s.to_str()) == Some("settings") {
                        let module = p.file_stem().and_then(|s| s.to_str()).unwrap_or("").to_owned();
                        for h in &mut hs {
                            h.section = Some(format!("{module}.{}", h.section.clone().unwrap_or_default()));
                        }
                    }
                    hs
                }
                _ => {
                    let project = p.parent().and_then(Path::parent).unwrap_or(&root).to_owned();
                    frameworks::rails(p, &t, &project, b)
                }
            })?;
            match parsed {
                Ok(hs) => hits.extend(hs),
                Err(stop) => too_complex.push((fw, p, stop)),
            }
        }
    }
    for (fw, p, stop) in too_complex {
        let file = rel(&root, p);
        let mut f = new_found(None, SourceRef { framework: fw, file: file.clone(), line: None, key: None }, format!("{file}:"));
        f.status = Status::Unresolved;
        f.problems.push(Problem { code: not_read_code(stop == Stop::TimeUp), file, line: None, name: None });
        ctx.found.push(f);
    }
    for h in hits {
        ctx.add_hit(h);
    }
    // SQLite files in the project.
    for p in &files.sqlite {
        let mut f = new_found(Some(DbKind::Sqlite), SourceRef { framework: Framework::Sqlite, file: rel(&root, p), line: None, key: None }, format!("{}:", rel(&root, p)));
        f.file_path = Some(p.to_string_lossy().into_owned());
        ctx.found.push(f);
    }
    // Compose services: only a dotless host one of these files defines counts as local.
    let mut compose: HashSet<String> = HashSet::new();
    for p in &files.compose {
        if is_prod_compose(&rel(&root, p)) {
            continue;
        }
        let Some(t) = read_text(p, &mut stats) else { continue };
        if let Ok(Some(names)) = parse_file(cancel, |b| frameworks::compose_hosts(&t, b))? {
            compose.extend(names);
        }
    }
    for f in &mut ctx.found {
        f.compose_service = f.host.as_deref().is_some_and(|h| is_service_name(h) && compose.contains(&h.trim().to_ascii_lowercase()));
    }
    let mut found = merge(ctx.found);
    // SQLite paths named by configs: does the file exist?
    for f in &mut found {
        if let (Some(DbKind::Sqlite), Some(path), Status::Ready) = (f.kind, f.file_path.as_deref(), f.status) {
            if !Path::new(path).exists() {
                f.status = Status::Unresolved;
                let first = f.sources.first().cloned();
                f.problems.push(Problem { code: ProblemCode::FileMissing, file: first.as_ref().map(|s| s.file.clone()).unwrap_or_default(), line: first.and_then(|s| s.line), name: Some(rel(&root, Path::new(path))) });
            }
        }
        // Private-network addresses can't be reached from here.
        if f.status == Status::Ready && f.provider().is_some_and(|p| p.endpoint == providers::Endpoint::Internal) {
            f.status = Status::Unresolved;
            let first = f.sources.first().cloned();
            f.problems.push(Problem { code: ProblemCode::InternalOnly, file: first.as_ref().map(|s| s.file.clone()).unwrap_or_default(), line: first.and_then(|s| s.line), name: f.host.clone() });
        }
        // Templates.
        if f.file_envs.contains(&FileEnv::Template) && f.file_envs.iter().all(|e| *e == FileEnv::Template) && f.status != Status::Unsupported {
            f.status = Status::Template;
        }
    }
    // Ready first, then by source file.
    found.sort_by(|a, b| {
        let rank = |s: Status| match s {
            Status::Ready => 0,
            Status::Unresolved => 1,
            Status::Template => 2,
            Status::Unsupported => 3,
        };
        let file = |f: &Found| f.sources.first().map(|s| s.file.clone()).unwrap_or_default();
        rank(a.status).cmp(&rank(b.status)).then_with(|| file(a).cmp(&file(b)))
    });
    stats.elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
    Ok(ScanResult { root, found, skipped, stats })
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::string_slice, clippy::expect_used)]
mod tests {
    use super::*;

    fn found(kind: DbKind, host: &str) -> Found {
        let mut f = new_found(Some(kind), SourceRef { framework: Framework::Env, file: ".env".into(), line: Some(1), key: Some("DATABASE_URL".into()) }, "k".into());
        f.host = Some(host.into());
        f
    }

    #[test]
    fn classification() {
        let f = found(DbKind::Postgres, "localhost");
        assert_eq!(classify(&f).0, Environment::Dev);
        let mut f = found(DbKind::Postgres, "db.abc.supabase.co");
        let (env, reasons) = classify(&f);
        assert_eq!(env, Environment::Prod);
        assert!(reasons.iter().any(|r| r.signal == Signal::Unclear));
        // A development name with a remote host: can't tell, so production.
        f.sources[0].file = ".env.development".into();
        let (env, reasons) = classify(&f);
        assert_eq!(env, Environment::Prod);
        assert!(reasons.iter().any(|r| r.signal == Signal::DevNameRemoteHost && r.value == "db.abc.supabase.co"));
        f.sources[0].file = ".env.production".into();
        assert_eq!(classify(&f).0, Environment::Prod);
        // A development name with a local address or a Compose service: development.
        let mut f = found(DbKind::Postgres, "localhost");
        f.sources[0].file = ".env.development".into();
        assert_eq!(classify(&f).0, Environment::Dev);
        let mut f = found(DbKind::Postgres, "db");
        assert_eq!(classify(&f).0, Environment::Prod, "a service name alone can't tell");
        f.sources[0].file = ".env.test".into();
        let (env, reasons) = classify(&f);
        assert_eq!(env, Environment::Prod, "a dotless host no Compose file defines can't tell");
        assert!(reasons.iter().any(|r| r.signal == Signal::TestNameRemoteHost && r.value == "db"));
        f.compose_service = true;
        assert_eq!(classify(&f).0, Environment::Test);
        // Only an IPv4 literal 127.x.x.x is loopback, not a name starting with 127.
        assert!(is_local_host("127.0.0.2") && is_local_host("127.1.2.3"));
        assert!(!is_local_host("127.db.example.com") && !is_local_host("127.0.0.1.example.com"));
        // A production name wins over a local host.
        let mut f = found(DbKind::Postgres, "127.0.0.1");
        f.var_names.push("PROD_DATABASE_URL".into());
        assert_eq!(classify(&f).0, Environment::Prod);
        let mut f = found(DbKind::Postgres, "remote.example.com");
        f.sections.push("test".into());
        assert_eq!(classify(&f).0, Environment::Prod);
        let mut f = found(DbKind::Postgres, "127.0.0.1");
        f.sections.push("test".into());
        assert_eq!(classify(&f).0, Environment::Test);
        for h in ["::1", "[::1]", "host.docker.internal", "127.0.0.1"] {
            assert!(is_local_host(h), "{h}");
        }
        assert!(!is_local_host("db"));
        assert!(is_service_name("db") && is_service_name("redis-cache") && !is_service_name("db.example.com") && !is_service_name("5432"));
    }
}
