//! Shared types: where a backup came from, what it holds, a catalog entry.
//!
//! Everything stored is structured (codes and names), never translated text: the UI
//! translates when it shows them.

use serde::{Deserialize, Serialize};

use crate::drivers::DbKind;
use crate::store::config::{ConnectionConfig, RedisMode, RedisTopology};

/// Which database a backup came from, without secrets. Restoring somewhere else than the
/// origin needs a typed confirmation.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "camelCase")]
pub struct Origin {
    pub conn_id: String,
    pub kind: Option<DbKind>,
    #[serde(default)]
    pub host: Option<String>,
    #[serde(default)]
    pub port: Option<u16>,
    #[serde(default)]
    pub database: Option<String>,
    #[serde(default)]
    pub file: Option<String>,
    /// What `host` and `port` don't say: the SSH servers on the way, then the servers of a
    /// MongoDB connection string, a Redis cluster or the sentinels ([`Via`]). Empty: straight to
    /// `host`. `None`: a backup made before this was recorded. Never a password.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub via: Option<Vec<Via>>,
    /// The account. On an address several projects share, it says which one ([`Self::by_user`]).
    /// `None`: not recorded (a backup of before), none, or in a MongoDB connection string, whose
    /// servers say enough.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
}

/// One step of the way to a database ([`Origin::via`]).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum Via {
    /// `user@host:port`.
    Ssh { server: String },
    /// Where the data is, instead of `host` and `port`, for people to read.
    Servers { at: String },
    /// An address that couldn't be read: the same as nothing, not even as itself. (Also what a
    /// later version may write.)
    #[serde(other)]
    Unknown,
}

/// The way to the database of `cfg`.
fn via(cfg: &ConnectionConfig) -> Vec<Via> {
    let mut out: Vec<Via> = crate::connect::ssh_way(cfg).into_iter().map(|server| Via::Ssh { server }).collect();
    let servers = match (cfg.kind, cfg.uri.as_deref().filter(|u| !u.trim().is_empty()), cfg.redis_topology()) {
        (DbKind::Mongodb, Some(uri), _) => Some(mongo_servers(uri)),
        (DbKind::Redis, _, Some(t)) => Some(redis_servers(t)),
        _ => None,
    };
    out.extend(servers.map(|s| s.map_or(Via::Unknown, |at| Via::Servers { at })));
    out
}

/// The scheme and the servers of a MongoDB connection string; nothing else of it. `None` for
/// anything that isn't plainly that: a password with an unescaped `/` or `?` in it would
/// otherwise pass for a server.
fn mongo_servers(uri: &str) -> Option<String> {
    let (scheme, rest) = uri.trim().split_once("://")?;
    let scheme = scheme.to_ascii_lowercase();
    let srv = scheme == "mongodb+srv";
    if !srv && scheme != "mongodb" {
        return None;
    }
    let end = rest.find(['/', '?']).unwrap_or(rest.len());
    let (authority, tail) = rest.split_at(end);
    if tail.contains('@') {
        return None;
    }
    let hosts = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    let port = (!srv).then_some(crate::drivers::mongodb::DEFAULT_PORT);
    Some(format!("{scheme}://{}", servers(hosts.split(','), port)?))
}

fn redis_servers(t: &RedisTopology) -> Option<String> {
    let nodes = t.nodes.iter().flat_map(|n| n.split([',', '\n', ' ']));
    let nodes = servers(nodes, Some(t.default_port()))?;
    Some(match t.mode {
        RedisMode::Cluster => format!("Redis Cluster {nodes}"),
        RedisMode::Sentinel => format!("Redis Sentinel {} {nodes}", t.master_name.as_deref().unwrap_or_default().trim()),
    })
}

/// The same servers are the same text, whatever their order and spelling.
fn servers<'a>(list: impl Iterator<Item = &'a str>, default_port: Option<u16>) -> Option<String> {
    let mut out = list
        .map(str::trim)
        .filter(|h| !h.is_empty())
        .map(|h| {
            let (host, port) = crate::store::config::parse_host_port(h, default_port.unwrap_or(0)).ok()?;
            let host = host.to_lowercase();
            // A Unix socket is written with `%2F` for `/`.
            let name = |c: char| c.is_alphanumeric() || matches!(c, '.' | '-' | '_') || (c == '%' && host.ends_with(".sock"));
            match host.parse::<std::net::Ipv6Addr>() {
                Ok(ip) => Some(format!("[{ip}]:{port}")),
                Err(_) if host.is_empty() || !host.chars().all(name) => None,
                Err(_) if default_port.is_none() || host.ends_with(".sock") => Some(host),
                Err(_) => Some(format!("{host}:{port}")),
            }
        })
        .collect::<Option<Vec<String>>>()?;
    out.sort();
    out.dedup();
    (!out.is_empty()).then(|| out.join(","))
}

impl Origin {
    pub fn of(cfg: &ConnectionConfig, database: Option<&str>) -> Self {
        Origin {
            conn_id: cfg.id.clone(),
            kind: Some(cfg.kind),
            host: cfg.host.clone().filter(|h| !h.is_empty()),
            port: cfg.port,
            // A SQLite file is the database ("main" is just its name inside).
            database: database
                .map(str::to_owned)
                .filter(|d| !d.is_empty() && cfg.kind != DbKind::Sqlite),
            file: cfg.file_path.clone().filter(|f| !f.is_empty()),
            via: Some(via(cfg)),
            user: cfg
                .user
                .clone()
                .filter(|u| !u.is_empty() && cfg.kind != DbKind::Sqlite)
                .filter(|_| cfg.kind != DbKind::Mongodb || cfg.uri.as_deref().is_none_or(|u| u.trim().is_empty())),
        }
    }

    /// Whether the account is part of the address: a name with a dot, as poolers have them
    /// (`postgres.<project>`, also a Supavisor of one's own), or a provider's shared address.
    pub fn by_user(&self) -> bool {
        self.user.as_deref().is_some_and(|u| u.contains('.'))
            || self.host.as_deref().is_some_and(crate::project::providers::shared_by_projects)
    }

    /// What [`Self::same_place`] compares (without the database), as bytes to compare instead:
    /// equal for the same place, when the address is [`Self::readable`].
    pub fn place_parts(&self) -> Vec<u8> {
        let servers = self.via.iter().flatten().any(|v| matches!(v, Via::Servers { .. }));
        let user = self.user.as_ref().filter(|_| self.by_user());
        let address = match (&self.file, &self.host) {
            _ if servers => None,
            (Some(f), _) => Some((f.clone(), None)),
            (None, Some(h)) => Some((h.to_ascii_lowercase(), self.port)),
            (None, None) => Some((format!("connection {}", self.conn_id), None)),
        };
        serde_json::to_vec(&(self.kind, user, &self.via, self.file.is_some(), address)).unwrap_or_default()
    }

    /// Whether the whole address could be read ([`Via::Unknown`] is the same as nothing).
    pub fn readable(&self) -> bool {
        !self.via.iter().flatten().any(|v| matches!(v, Via::Unknown))
    }

    /// Same place: same connection and database, or the same server / file and database
    /// (a re-created connection).
    pub fn same_place(&self, other: &Origin) -> bool {
        if self.kind != other.kind || self.database != other.database {
            return false;
        }
        // Not recorded: which project it was isn't known, so not the same.
        if (self.by_user() || other.by_user()) && (self.user.is_none() || self.user != other.user) {
            return false;
        }
        if let (Some(then), Some(now)) = (&self.via, &other.via) {
            if then != now || then.contains(&Via::Unknown) {
                return false;
            }
            // Then `host` isn't used (it may hold an old value).
            if then.iter().any(|v| matches!(v, Via::Servers { .. })) {
                return true;
            }
        }
        // The address decides, also for the same connection: it may have been pointed
        // elsewhere since the backup (staging → production).
        if self.file.is_some() || other.file.is_some() {
            return self.file == other.file;
        }
        if self.host.is_some() || other.host.is_some() {
            return self.host.as_deref().map(str::to_ascii_lowercase) == other.host.as_deref().map(str::to_ascii_lowercase)
                && self.port == other.port;
        }
        // Nothing to compare (no address recorded): the connection is all there is.
        self.conn_id == other.conn_id
    }
}

/// What led to a backup.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "camelCase", rename_all_fields = "camelCase")]
pub enum Source {
    /// A scheduled snapshot (or "take a snapshot now").
    Snapshot {
        #[serde(default)]
        manual: bool,
    },
    /// Before a change made in DBCubby.
    BeforeChange {
        op: Op,
        /// Tables / collections / keys it was about (for the list's wording).
        #[serde(default)]
        targets: Vec<String>,
        /// The statement, shortened (no passwords: redacted like history).
        #[serde(default)]
        statement: Option<String>,
        /// The agent's client name, for agent writes.
        #[serde(default)]
        client: Option<String>,
        /// The scheduled task that ran the script (its backups: the newest 3 kept, not
        /// protected for 7 days).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        task: Option<String>,
    },
    /// The state just before a restore overwrote it (undoing the restore restores this).
    BeforeRestore {
        restore_of: String,
        /// Tables the restore created (not there before): undo drops them.
        #[serde(default)]
        created: Vec<String>,
    },
}

impl Source {
    pub fn is_snapshot(&self) -> bool {
        matches!(self, Source::Snapshot { .. })
    }
}

/// The operation a before-change backup was for.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum Op {
    Query,
    Update,
    Delete,
    Truncate,
    DropTable,
    AlterTable,
    Design,
    SchemaSync,
    GridEdit,
    GridDelete,
    Import,
    DataSync,
    Datagen,
    Agent,
    MongoWrite,
    DropCollection,
    RedisWrite,
    FlushDb,
    /// "Run SQL File" (or a scheduled script): one backup per run, each table added before the
    /// first statement that changes it; `statement` holds the file's name.
    SqlFile,
    #[serde(other)]
    Other,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "camelCase")]
pub enum Content {
    #[default]
    Full,
    /// Structure only (over the size limit, or a change that only adds things).
    Structure,
    /// Only the rows a statement was about to change.
    Rows,
    /// Some tables with data, some with structure only.
    Mixed,
}

/// One table / collection / Redis database in a catalog entry.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(rename_all = "camelCase")]
pub struct EntryTable {
    #[serde(default)]
    pub schema: Option<String>,
    pub name: String,
    pub rows: u64,
    #[serde(default)]
    pub structure_only: bool,
    #[serde(default)]
    pub partial: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relation: Option<super::format::Relation>,
}

/// A backup as the list shows it. The catalog is a cache of these; each can be rebuilt from
/// the backup file.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Entry {
    pub id: String,
    /// File name in `data/<connId>/` (an identical backup points at an earlier file).
    pub file: String,
    pub conn_id: String,
    #[serde(default)]
    pub conn_name: String,
    pub kind: DbKind,
    pub origin: Origin,
    #[serde(default)]
    pub database: Option<String>,
    #[serde(default)]
    pub schema: Option<String>,
    pub created_ms: i64,
    pub source: Source,
    pub content: Content,
    pub tables: Vec<EntryTable>,
    /// Bytes of the file on disk.
    pub size: u64,
    pub content_hash: String,
    #[serde(default)]
    pub damaged: Option<String>,
    /// What became of the change it was made for, when that's known later (list only; not
    /// in the file, so a catalog rebuilt from the files doesn't have it).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<ChangeOutcome>,
    /// What a snapshot of the whole database didn't back up (2.0.0; from the file's head).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub not_backed_up: Vec<super::format::NotBackedUp>,
}

/// A backup named in a result or an error the way the backup list names it: its time and where
/// it came from (the interface words it). Says where the old values of keys a Redis import or
/// restore didn't put back are.
#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct BackupName {
    pub created_ms: i64,
    pub kind: DbKind,
    pub source: Source,
    /// Its tables (Redis: databases, "db11"), by name: a backup without key names is named by them.
    pub tables: Vec<TableName>,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct TableName {
    pub name: String,
}

impl From<&Entry> for BackupName {
    fn from(e: &Entry) -> Self {
        Self { created_ms: e.created_ms, kind: e.kind, source: e.source.clone(), tables: e.tables.iter().map(|t| TableName { name: t.name.clone() }).collect() }
    }
}

/// What became of the change a backup was made for.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum ChangeOutcome {
    /// Rolled back (manual-commit mode, or the check before COMMIT): the data is as the
    /// backup has it. Kept anyway: harmless.
    RolledBack,
    /// COMMIT failed (the connection broke), or the app ended while the transaction was still
    /// open: the change may or may not have happened.
    Uncertain,
    /// Made inside a transaction that hasn't ended yet (manual commit). Shown as uncertain
    /// once the app has been restarted.
    Pending,
}

impl Entry {
    pub fn has_table(&self, schema: Option<&str>, name: &str) -> bool {
        self.tables.iter().any(|t| {
            t.name == name
                && (schema.is_none() || t.schema.as_deref() == schema)
                && !t.structure_only
        })
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::super::restore::other_place;
    use super::*;

    fn at(via: Option<Vec<Via>>) -> Origin {
        Origin { conn_id: "c1".into(), kind: Some(DbKind::Postgres), host: Some("localhost".into()), port: Some(5432), database: Some("app".into()), file: None, via, user: None }
    }

    fn ssh(server: &str) -> Via {
        Via::Ssh { server: server.into() }
    }

    /// Backups of before are judged as they were: no new question.
    #[test]
    fn a_backup_without_the_way_is_judged_by_its_address() {
        let old: Origin = serde_json::from_str(r#"{"connId":"c1","kind":"postgres","host":"localhost","port":5432,"database":"app","file":null}"#).unwrap();
        assert_eq!(old, at(None));
        for now in [vec![], vec![ssh("deploy@a:22")], vec![Via::Unknown]] {
            assert!(old.same_place(&at(Some(now))));
        }
        assert!(!old.same_place(&Origin { port: Some(5433), ..at(Some(vec![])) }));
        assert!(!serde_json::to_string(&old).unwrap().contains("via"));
    }

    /// 1.15.1's struct (a copy) reads the new one, and the other way round.
    #[test]
    fn version_before_reads_it() {
        #[derive(Debug, PartialEq, Serialize, Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct OldOrigin {
            conn_id: String,
            kind: Option<DbKind>,
            #[serde(default)]
            host: Option<String>,
            #[serde(default)]
            port: Option<u16>,
            #[serde(default)]
            database: Option<String>,
            #[serde(default)]
            file: Option<String>,
        }
        let way = vec![ssh("deploy@a:22"), Via::Servers { at: "mongodb://h:27017".into() }, Via::Unknown];
        let new = Origin { user: Some("postgres.aaa".into()), ..at(Some(way)) };
        let text = serde_json::to_string(&new).unwrap();
        assert_eq!(serde_json::from_str::<Origin>(&text).unwrap(), new);
        let old: OldOrigin = serde_json::from_str(&text).unwrap();
        assert_eq!((old.host.as_deref(), old.port, old.database.as_deref()), (Some("localhost"), Some(5432), Some("app")));
        // It writes the catalog again without it: an old backup from then on.
        assert_eq!(serde_json::from_str::<Origin>(&serde_json::to_string(&old).unwrap()).unwrap(), at(None));
        // A kind of step a later version adds.
        let later: Vec<Via> = serde_json::from_str(r#"[{"type":"proxy","server":"x"}]"#).unwrap();
        assert_eq!(later, [Via::Unknown]);
    }

    #[test]
    fn the_question_shows_the_difference() {
        let away = || Origin { port: Some(1), ..at(None) };
        let from = |o: &Origin| other_place(("shop", o), ("x", &away())).unwrap().from;
        assert_eq!(from(&at(None)), "shop · localhost:5432 · app");
        assert_eq!(from(&at(Some(vec![]))), "shop · localhost:5432 · app");
        let two = from(&at(Some(vec![ssh("me@edge:22"), ssh("deploy@a:22")])));
        assert!(two.contains("me@edge:22 → deploy@a:22") && two.ends_with(" · localhost:5432 · app"), "{two}");
        let servers = from(&at(Some(vec![Via::Servers { at: "mongodb://h:27017".into() }])));
        assert_eq!(servers, "shop · mongodb://h:27017 · app", "not the host left from before");
        assert!(!from(&at(Some(vec![Via::Unknown]))).contains("localhost"));
        // The account only where it is part of the address, then on both sides.
        let by = |u: &str| Origin { user: Some(u.into()), ..at(Some(vec![])) };
        assert_eq!(from(&by("ann")), "shop · localhost:5432 · app");
        let p = other_place(("shop", &by("postgres.aaa")), ("shop", &by("ann"))).unwrap();
        assert!(p.from.contains("postgres.aaa") && p.to.contains("ann"), "{p:?}");
        let p = other_place(("shop", &at(None)), ("shop", &by("postgres.aaa"))).unwrap();
        assert!(p.from.len() > "shop · localhost:5432 · app".len() && p.to.contains("postgres.aaa"), "{p:?}");
    }
}
