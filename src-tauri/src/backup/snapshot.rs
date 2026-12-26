//! Scheduled snapshots (only while the app runs, like scheduled tasks; no launchd).
//!
//! A loop wakes every minute (the first time a minute after start, so start-up isn't
//! slowed and a run missed while the Mac slept or the app was closed is caught up), and takes
//! the snapshots that are due, one connection at a time, in the background. A snapshot of a
//! database over the size limit (statistics) keeps the structure only.
//!
//! Consistency: PostgreSQL `REPEATABLE READ READ ONLY` transaction, MySQL `START TRANSACTION
//! WITH CONSISTENT SNAPSHOT` (InnoDB), SQLite the online backup API into a temporary copy that
//! is then read, MongoDB per collection, Redis per key (see docs/backup.md).

use std::collections::HashSet;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use super::before::Listed;
use super::capture::Tbl;
use super::model::{Entry, Source};
use crate::drivers::{DbKind, RelationalConnection};
use crate::connect::Credentials;
use crate::error::{DbError, DbResult};
use crate::state::AppState;
use crate::store::config::ConnectionConfig;

/// Databases MongoDB keeps for itself.
const MONGO_SYSTEM_DBS: &[&str] = &["admin", "local", "config"];
/// Redis: above this many keys a snapshot is skipped (it would be a full copy of memory).
const REDIS_MAX_KEYS: u64 = 1_000_000;

/// The snapshot was dropped: the connection leads somewhere else by now.
pub const CHANGED: &str = "SNAPSHOT_CONNECTION_CHANGED";

/// Takes a snapshot of a connection now. `cancel` stops it between batches.
///
/// The settings and passwords are read once, so a snapshot is of one server; when the
/// connection was pointed at another one meanwhile, it isn't kept ([`CHANGED`]): it would pass
/// for the new server's.
pub async fn take(state: &AppState, conn_id: &str, manual: bool, cancel: &AtomicBool) -> DbResult<Entry> {
    // Scheduled snapshots use saved secrets only (like scheduled tasks); "now" may use the
    // password typed in this run.
    let pair = state.saved_with(conn_id, manual).await?;
    let entry = read(state, &pair, manual, cancel).await?;
    if state.store.get(conn_id).await.is_ok_and(|now| !now.same_connection(&pair.0)) {
        let (b, conn, id) = (state.backups.clone(), conn_id.to_owned(), entry.id.clone());
        // (If its file can't be deleted: it says where it is from, and restoring it here asks
        // for the name, as any backup of another place.)
        let _ = crate::i18n::spawn_blocking(move || b.store.delete(&conn, &[id])).await;
        return Err(DbError::query(trs!(BACKUP_SNAPSHOT_CONNECTION_CHANGED)).with_code(CHANGED));
    }
    Ok(entry)
}

async fn read(state: &AppState, pair: &(ConnectionConfig, Credentials), manual: bool, cancel: &AtomicBool) -> DbResult<Entry> {
    let cfg = &pair.0;
    let source = Source::Snapshot { manual };
    let limit = state.settings.get().backup.max_snapshot_mb as u64 * 1024 * 1024;
    let b = state.backups.clone();
    match cfg.kind {
        DbKind::Postgres | DbKind::Mysql => {
            let db = cfg.database.clone().filter(|d| !d.is_empty());
            let (conn, secrets) = state.open_pair(pair, db.as_deref()).await?;
            let r = async {
                let rel = conn.relational()?.clone();
                let database = match (&db, cfg.kind) {
                    (Some(d), _) => d.clone(),
                    (None, DbKind::Postgres) => "postgres".to_owned(),
                    (None, _) => {
                        // MySQL without a default database: nothing to snapshot.
                        return Err(DbError::query(trs!(BACKUP_SNAPSHOT_NEEDS_DATABASE)));
                    }
                };
                let tables = super::capture::list_tables(&*rel, cfg.kind, &database, None).await?;
                let size = super::size::database(&*rel, cfg.kind, &database).await;
                let structure_only = size.is_none_or(|s| s > limit);
                let (list, mut known) = if cfg.kind == DbKind::Postgres {
                    with_partitions(&*rel, &database, tables, structure_only).await?
                } else {
                    (tables.into_iter().map(|t| (t, structure_only)).collect(), Listed::default())
                };
                // (Can't be read: the snapshot is made as before.)
                known.not_backed_up = super::capture::not_backed_up(&*rel, cfg.kind, &database).await.unwrap_or_default();
                let ctx = super::before::Ctx { cfg, database: Some(&database), source };
                super::before::capture_listed(&b, &ctx, &*rel, &list, &known, cancel).await
            }
            .await;
            let _ = conn.base().close().await;
            r.map_err(|e| scrub(e, &secrets))
        }
        DbKind::Sqlite => sqlite(state, cfg, limit, source, cancel).await,
        DbKind::Mongodb => {
            let (conn, secrets) = state.open_pair(pair, None).await?;
            let r = async {
                let client = conn
                    .document()?
                    .mongo_client()
                    .ok_or_else(|| DbError::unsupported(tr!(BACKUP_UNSUPPORTED, kind = "MongoDB")))?;
                let dbs: Vec<String> = match cfg.database.clone().filter(|d| !d.is_empty()) {
                    Some(d) => vec![d],
                    None => client
                        .list_database_names()
                        .await
                        .map_err(|e| DbError::query(e.to_string()))?
                        .into_iter()
                        .filter(|d| !MONGO_SYSTEM_DBS.contains(&d.as_str()))
                        .collect(),
                };
                let mut total = 0u64;
                for d in &dbs {
                    if let Ok(s) = client.database(d).run_command(mongodb::bson::doc! { "dbStats": 1 }).await {
                        total += s.get("dataSize").and_then(|v| v.as_f64().or_else(|| v.as_i64().map(|i| i as f64))).unwrap_or(0.0) as u64;
                    }
                }
                let structure_only = total > limit;
                // One file per snapshot: every database's collections, one after another.
                let ctx = super::before::Ctx { cfg, database: None, source: source.clone() };
                let h = super::before::head(&ctx, if structure_only { super::model::Content::Structure } else { super::model::Content::Full });
                let mut p = b.store.begin(&cfg.id)?;
                p.w()?.head(&h)?;
                for d in &dbs {
                    for c in super::nosql::list_colls(&client, d).await? {
                        let mut rec = super::nosql::coll_rec(&client, d, &c).await?;
                        rec.structure_only = structure_only;
                        p.w()?.coll(&rec)?;
                        if !structure_only {
                            write_docs(&client, d, &c, p.w()?, cancel).await?;
                        }
                    }
                }
                b.store.commit(p, &h, &cfg.name)
            }
            .await;
            let _ = conn.base().close().await;
            r.map_err(|e| scrub(e, &secrets))
        }
        DbKind::Redis => {
            let (conn, secrets) = state.open_pair(pair, None).await?;
            let r = async {
                let kv = conn.key_value()?.clone();
                let dbs = kv.databases().await?;
                let keys: u64 = dbs.iter().map(|d| d.keys).sum();
                if keys > REDIS_MAX_KEYS {
                    return Err(DbError::query(tr!(BACKUP_REDIS_TOO_MANY_KEYS, count = keys)));
                }
                let list: Vec<u32> = dbs.iter().filter(|d| d.keys > 0).map(|d| d.index).collect();
                let ctx = super::before::Ctx { cfg, database: None, source };
                super::nosql::capture_keys(&b, &ctx, &*kv, &list, None, cancel).await
            }
            .await;
            let _ = conn.base().close().await;
            r.map_err(|e| scrub(e, &secrets))
        }
    }
}

/// PostgreSQL: the tables with every partition and child table below them, each read on its own
/// (as in a backup before a change); a partitioned table holds no rows itself.
async fn with_partitions(conn: &dyn RelationalConnection, database: &str, tables: Vec<Tbl>, structure_only: bool) -> DbResult<(Vec<(Tbl, bool)>, Listed)> {
    let conn = &crate::drivers::ahead::Ahead::new(conn);
    conn.ahead(tables.iter().map(super::follow::family_sql).collect()).await;
    let (mut list, mut known, mut seen) = (Vec::new(), Listed::default(), HashSet::new());
    for t in &tables {
        for m in super::follow::pg_family(conn, database, t).await? {
            if !seen.insert(m.t.clone()) {
                continue;
            }
            match m.relkind.as_str() {
                "p" => {
                    known.partitioned.push(m.t.clone());
                    list.push((m.t, true));
                }
                "r" => {
                    // Read now, it would miss rows without a word.
                    if m.rls && !structure_only {
                        known.hidden.push(m.t.clone());
                    }
                    list.push((m.t, structure_only || m.rls));
                }
                // A foreign table: its rows are somewhere else. Named in the record of the
                // table above it.
                _ => known.foreign = true,
            }
        }
    }
    Ok((list, known))
}

async fn write_docs(
    client: &mongodb::Client,
    database: &str,
    name: &str,
    w: &mut super::format::Writer,
    cancel: &AtomicBool,
) -> DbResult<u64> {
    use futures_util::TryStreamExt;
    let coll = client.database(database).collection::<mongodb::bson::RawDocumentBuf>(name);
    let mut cur = coll.find(mongodb::bson::doc! {}).await.map_err(|e| DbError::query(e.to_string()))?;
    let mut buf = Vec::new();
    let mut n = 0u64;
    while let Some(d) = cur.try_next().await.map_err(|e| DbError::query(e.to_string()))? {
        if cancel.load(std::sync::atomic::Ordering::Relaxed) {
            return Err(DbError::query(trs!(BACKUP_CANCELLED)).with_code("BACKUP_CANCELLED"));
        }
        buf.push(d.into_bytes());
        n += 1;
        if buf.len() >= 500 {
            w.docs(&buf)?;
            buf.clear();
        }
    }
    if !buf.is_empty() {
        w.docs(&buf)?;
    }
    Ok(n)
}

/// SQLite: an online-backup copy into the backups' temporary folder (random name, deleted
/// right after; leftovers go at the next start), read like any database.
async fn sqlite(state: &AppState, cfg: &ConnectionConfig, limit: u64, source: Source, cancel: &AtomicBool) -> DbResult<Entry> {
    let src = cfg.file_path.clone().filter(|f| !f.is_empty()).ok_or_else(|| DbError::query(trs!(BACKUP_NOT_FOUND)))?;
    let size = std::fs::metadata(&src).map(|m| m.len()).unwrap_or(u64::MAX);
    if size > limit {
        // Over the limit: structure only, read from the database itself (a copy of the whole
        // file just for that would cost its size in time and disk).
        let (conn, _) = state.open_pair(&(cfg.clone(), Credentials::default()), None).await?;
        let r = async {
            let rel = conn.relational()?.clone();
            let tables = super::capture::list_tables(&*rel, DbKind::Sqlite, "main", None).await?;
            let list: Vec<(Tbl, bool)> = tables.into_iter().map(|t| (t, true)).collect();
            let ctx = super::before::Ctx { cfg, database: Some("main"), source };
            super::before::capture_tables(&state.backups, &ctx, &*rel, &list, cancel).await
        }
        .await;
        let _ = conn.base().close().await;
        return r;
    }
    let tmp_dir = state.backups.store.make_tmp_dir()?;
    let copy = tmp_dir.join(format!("{}.sqlite", uuid::Uuid::new_v4().simple()));
    let _hold = state.backups.store.hold_tmp(copy.clone());
    let copy_s = copy.to_string_lossy().into_owned();
    let r = async {
        {
            let (src, dst) = (src.clone(), copy.clone());
            crate::i18n::spawn_blocking(move || -> DbResult<()> {
                let from = crate::drivers::sqlite::open_connection(std::path::Path::new(&src), rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
                    .map_err(|e| DbError::query(e.to_string()))?;
                let mut to = rusqlite::Connection::open(&dst).map_err(|e| DbError::query(e.to_string()))?;
                let bk = rusqlite::backup::Backup::new(&from, &mut to).map_err(|e| DbError::query(e.to_string()))?;
                // Small steps with pauses: writers of the original are not held up.
                bk.run_to_completion(256, Duration::from_millis(5), None).map_err(|e| DbError::query(e.to_string()))?;
                Ok(())
            })
            .await
            .map_err(|e| DbError::internal(e.to_string()))??;
        }
        let mut copy_cfg = cfg.clone();
        copy_cfg.file_path = Some(copy_s.clone());
        let (conn, _) = state.open_pair(&(copy_cfg, Credentials::default()), None).await?;
        let r = async {
            let rel = conn.relational()?.clone();
            let tables = super::capture::list_tables(&*rel, DbKind::Sqlite, "main", None).await?;
            let list: Vec<(Tbl, bool)> = tables.into_iter().map(|t| (t, false)).collect();
            let ctx = super::before::Ctx { cfg, database: Some("main"), source };
            super::before::capture_tables(&state.backups, &ctx, &*rel, &list, cancel).await
        }
        .await;
        let _ = conn.base().close().await;
        r
    }
    .await;
    for suffix in ["", "-wal", "-shm", "-journal"] {
        let _ = crate::platform::remove_file(format!("{copy_s}{suffix}"));
    }
    r
}

fn scrub(mut e: DbError, secrets: &[String]) -> DbError {
    for s in secrets.iter().filter(|s| s.len() >= 4) {
        e.message = e.message.replace(s.as_str(), "••••");
        if let Some(d) = &mut e.detail {
            *d = d.replace(s.as_str(), "••••");
        }
    }
    e
}

/// Whether a connection's snapshot is due at `now`.
pub fn due(p: &super::policy::ConnPolicy, now: i64) -> bool {
    p.snapshot && now - p.last_run_ms >= p.interval_ms()
}

/// Takes the snapshots that are due, one after another; returns how many ran.
pub async fn run_due(state: &AppState) -> usize {
    let now = crate::store::history::now_ms();
    let policies = state.backups.policy.all();
    let mut n = 0;
    for cfg in state.store.list().await {
        let Some(p) = policies.get(&cfg.id) else { continue };
        if !due(p, now) {
            continue;
        }
        // Only while the user isn't running anything (checked before each one: a snapshot
        // takes a while, the user may have started again).
        if !state.backups.idle(crate::store::history::now_ms()) {
            break;
        }
        let Ok(cancel) = state.backups.begin_run(&cfg.id) else { continue };
        let r = take(state, &cfg.id, false, &cancel).await;
        state.backups.end_run(&cfg.id);
        let at = crate::store::history::now_ms();
        match r {
            // Still due: the next round takes one of the new server.
            Err(e) if e.code.as_deref() == Some(CHANGED) => {}
            Ok(_) => state.backups.policy.note_run(&cfg.id, at, true, None),
            Err(e) => state.backups.policy.note_run(&cfg.id, at, false, Some(crate::commands::backup::error_code(&e))),
        }
        n += 1;
        crate::commands::backup::after_backup(state);
    }
    n
}

/// Starts the loop (and clears temporary files left by a crash, off the start-up path).
pub fn start(handle: tauri::AppHandle) {
    // Called from Tauri's `setup`, which is not inside the runtime: hop onto Tauri's runtime
    // first (as the scheduled tasks do), then start the task there with its language scope.
    tauri::async_runtime::spawn(async move {
        let _ = run_loop(handle).await;
    });
}

fn run_loop(handle: tauri::AppHandle) -> tokio::task::JoinHandle<()> {
    use tauri::Manager;
    crate::i18n::spawn(async move {
        tokio::time::sleep(Duration::from_secs(60)).await;
        // Both run statements by themselves, some of them read from the data folder.
        while handle.state::<AppState>().folder.held() {
            tokio::time::sleep(Duration::from_secs(5)).await;
        }
        {
            let state = handle.state::<AppState>();
            let b = state.backups.clone();
            let _ = crate::i18n::spawn_blocking(move || b.store.clean_tmp()).await;
            // Intermediate tables a crashed MySQL restore left (recorded by name).
            crate::backup::restore::clean_leftovers(&state).await;
        }
        loop {
            {
                let state = handle.state::<AppState>();
                run_due(&state).await;
            }
            tokio::time::sleep(Duration::from_secs(60)).await;
        }
    })
}
