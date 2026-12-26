//! Structure snapshots: saving one of a live database (by hand or automatically before a
//! structure sync / a designer save), the list (rename, delete, export, import), and
//! reading a `.sql` file as a side of a comparison (in a throwaway database, see
//! `schema_diff/sqlfile.rs`).

use std::path::Path;
use std::sync::Arc;

use tauri::State;

use super::schema_diff::read_live;
use crate::drivers::sqlite::SqliteConnection;
use crate::drivers::{
    quote_ident, AnyConnection, DatabaseConnection, DbKind, RelationalConnection,
};
use crate::error::{DbError, DbResult};
use crate::schema_diff::model::{Side, Snapshot};
use crate::schema_diff::read;
use crate::schema_diff::sqlfile::{self, Mode, Rewriter};
use crate::state::{AppState, SavedPair};
use crate::store::config::{ConnectionConfig, Environment};
use crate::store::history::now_ms;
use crate::store::schema_snapshots::SnapshotMeta;
use crate::transfer::dump::{get, query};
use crate::transfer::job::{self, Job};

// ---- Saving ---------------------------------------------------------------------------------

/// Reads the live side and saves it. `name` empty: shown as "连接名 · 库名 · 时间".
pub async fn save_live(
    state: &AppState,
    side: &Side,
    name: &str,
    auto: bool,
    reason: Option<String>,
) -> DbResult<SnapshotMeta> {
    if !side.is_live() {
        return Err(DbError::config(trs!(
            COMMANDS_SCHEMA_SNAPSHOTS_CAN_ONLY_SAVED
        )));
    }
    let cfg = state.store.get(&side.conn_id).await?;
    let (_, snap) = read_live(state, side).await?;
    // What was read is this connection's, not another place's it was pointed at meanwhile.
    state.still(&cfg).await?;
    let meta = SnapshotMeta {
        name: name.trim().to_owned(),
        conn_id: cfg.id.clone(),
        conn_name: cfg.name.clone(),
        kind: cfg.kind,
        created_at: now_ms(),
        auto,
        reason,
        ..Default::default()
    };
    Ok(state.snapshots.save(meta, snap)?.0)
}

/// Before a structure sync or a designer save: a snapshot of the database, when the setting
/// is on. Never stops the change: a failure is reported next to its result.
pub async fn auto_before(
    state: &AppState,
    cfg: &ConnectionConfig,
    side: &Side,
    reason: String,
) -> (Option<SnapshotMeta>, Option<String>) {
    if !state.settings.get().auto_snapshot {
        return (None, None);
    }
    let made = match state.still(cfg).await {
        Ok(_) => save_live(state, side, "", true, Some(reason)).await,
        Err(e) => Err(e),
    };
    match made {
        Ok(m) => (Some(m), None),
        Err(e) => (
            None,
            Some(tr!(
                COMMANDS_COULDNT_SAVE_SCHEMA_SNAPSHOT_AUTOMATICALLY,
                message = e.message
            )),
        ),
    }
}

#[tauri::command]
pub async fn schema_snapshot_save(
    state: State<'_, AppState>,
    side: Side,
    name: String,
) -> DbResult<SnapshotMeta> {
    save_live(&state, &side, &name, false, None).await
}

#[tauri::command]
pub async fn schema_snapshot_list(state: State<'_, AppState>) -> DbResult<Vec<SnapshotMeta>> {
    Ok(state.snapshots.list())
}

#[tauri::command]
pub async fn schema_snapshot_rename(
    state: State<'_, AppState>,
    id: String,
    name: String,
) -> DbResult<SnapshotMeta> {
    state.snapshots.rename(&id, &name)
}

#[tauri::command]
pub async fn schema_snapshot_delete(state: State<'_, AppState>, ids: Vec<String>) -> DbResult<()> {
    state.snapshots.delete(&ids)
}

#[tauri::command]
pub async fn schema_snapshot_export(
    state: State<'_, AppState>,
    id: String,
    path: String,
) -> DbResult<()> {
    state.snapshots.export(&id, Path::new(&path))
}

#[tauri::command]
pub async fn schema_snapshot_import(
    state: State<'_, AppState>,
    path: String,
) -> DbResult<SnapshotMeta> {
    state.snapshots.import(Path::new(&path))
}

// ---- A .sql file as a side ------------------------------------------------------------------

/// How to read a `.sql` file.
#[derive(Debug, Clone, Default)]
pub struct SqlLoad {
    pub path: String,
    /// Connection whose server runs the file; `None`: SQLite in memory.
    pub runner: Option<String>,
    /// The file's own database (MySQL) when it does not say: the other side's.
    pub database_hint: Option<String>,
    /// The schema to read (PostgreSQL), and the file's own schema when it does not say.
    pub schema_hint: Option<String>,
    /// Name of the temporary database / schema (`sqlfile::temp_name()`).
    pub temp: String,
    /// PostgreSQL: use a temporary schema even when a database could be created (tests).
    pub force_schema: bool,
}

/// What was created on the server, so it is dropped whatever happens.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Created {
    Nothing,
    Database,
    Schema,
}

/// Runs the file in a throwaway database and reads its structure. The temporary database /
/// schema is dropped afterwards, also on errors and when cancelled.
pub async fn sql_snapshot(state: &AppState, load: &SqlLoad, job: &Arc<Job>) -> DbResult<Snapshot> {
    let started = std::time::Instant::now();
    let mut snap = sql_snapshot_in(state, load, job).await?;
    // Running the file counts as reading this side.
    snap.read_ms = started.elapsed().as_millis() as u64;
    Ok(snap)
}

async fn sql_snapshot_in(state: &AppState, load: &SqlLoad, job: &Arc<Job>) -> DbResult<Snapshot> {
    let path = Path::new(&load.path);
    if !path.is_file() {
        return Err(DbError::config(tr!(
            COMMANDS_FILE_NOT_FOUND_PATH,
            path = load.path
        )));
    }
    let Some(runner) = load.runner.as_deref() else {
        return sqlite_file(path, job).await;
    };
    let saved = state.saved(runner).await?;
    let cfg = &saved.0;
    if cfg.environment == Environment::Prod {
        return Err(DbError::config(tr!(
            COMMANDS_NAME_MARKED_PRODUCTION_CANT_USED,
            name = cfg.name
        ))
        .with_hint(trs!(COMMANDS_RUN_DEVELOPMENT_TEST_CONNECTION_INSTEAD)));
    }
    if !load.temp.starts_with(sqlfile::TEMP_PREFIX) {
        return Err(DbError::internal(trs!(
            COMMANDS_TEMPORARY_DATABASE_NAME_WRONG
        )));
    }
    match cfg.kind {
        DbKind::Postgres | DbKind::Mysql => {
            server_file(state, &saved, load, job).await
        }
        _ => Err(DbError::unsupported(trs!(
            COMMANDS_ONLY_MYSQL_POSTGRESQL_SQLITE_SCHEMAS
        ))),
    }
}

/// Waits for `f` unless the job is cancelled first.
async fn cancellable<T>(
    job: &Job,
    f: impl std::future::Future<Output = DbResult<T>>,
) -> DbResult<T> {
    tokio::select! {
        r = f => r,
        _ = job.cancelled() => Err(job::cancelled()),
    }
}

async fn sqlite_file(path: &Path, job: &Arc<Job>) -> DbResult<Snapshot> {
    let conn = SqliteConnection::open_memory().await?;
    let mut rw = Rewriter::new(Mode::Sqlite, None, &[]);
    let r = async {
        let counts = sqlfile::run(&conn, path, &mut rw, job).await?;
        let mut snap =
            cancellable(job, read::snapshot(&conn, DbKind::Sqlite, "main", None)).await?;
        snap.notes.insert(
            0,
            tr!(
                COMMANDS_TEMPORARY_MEMORY_SQLITE_DATABASE_COUNTS,
                counts = sqlfile::describe(&counts)
            ),
        );
        Ok(snap)
    }
    .await;
    let _ = conn.close().await;
    r
}

async fn server_file(
    state: &AppState,
    runner: &SavedPair,
    load: &SqlLoad,
    job: &Arc<Job>,
) -> DbResult<Snapshot> {
    let (kind, conn_name) = (runner.0.kind, runner.0.name.as_str());
    let admin_any = state.open_saved(runner, None).await?;
    let admin = admin_any.relational()?.clone();
    let mut created = Created::Nothing;
    let mut inner_conn: Option<AnyConnection> = None;
    let result = match kind {
        DbKind::Postgres => {
            pg_file(
                state,
                runner,
                admin.as_ref(),
                load,
                job,
                &mut created,
                &mut inner_conn,
            )
            .await
        }
        _ => mysql_file(admin.as_ref(), load, job, &mut created).await,
    };
    if let Some(c) = inner_conn.take() {
        let _ = c.base().close().await;
    }
    let dropped = drop_temp(state, runner, kind, admin.as_ref(), load, created).await;
    let _ = admin_any.base().close().await;
    let what = if created == Created::Schema {
        "schema"
    } else {
        trs!(COMMANDS_DATABASE)
    };
    match (result, dropped) {
        (Ok(mut snap), Ok(())) => {
            if created != Created::Nothing {
                if let Some(first) = snap.notes.first_mut() {
                    *first = tr!(
                        COMMANDS_TEMPORARY_WHAT_TEMP_CONN_NAME,
                        conn_name,
                        what,
                        temp = load.temp,
                        first
                    );
                }
            }
            Ok(snap)
        }
        (Ok(_), Err(e)) => Err(DbError::query(tr!(
            COMMANDS_TEMPORARY_WHAT_TEMP_COULDNT_DELETED_MESSAGE,
            what,
            temp = load.temp,
            message = e.message
        ))
        .with_hint(tr!(COMMANDS_DELETE_MANUALLY_CONN_NAME, conn_name))),
        (Err(e), Ok(())) => Err(e),
        (Err(e), Err(d)) => {
            let hint = tr!(
                COMMANDS_TEMPORARY_WHAT_TEMP_COULDNT_DELETED,
                what,
                temp = load.temp,
                message = d.message,
                conn_name
            );
            Err(DbError {
                hint: Some(match e.hint.clone() {
                    Some(h) => crate::i18n::join_sentences(&h, &hint),
                    None => hint,
                }),
                ..e
            })
        }
    }
}

fn permission_denied(e: &DbError) -> bool {
    let m = e.message.to_lowercase();
    e.code.as_deref() == Some("42501")
        || m.contains("permission denied")
        || m.contains("must be superuser")
        || m.contains("createdb")
}

async fn pg_file(
    state: &AppState,
    runner: &SavedPair,
    admin: &dyn RelationalConnection,
    load: &SqlLoad,
    job: &Arc<Job>,
    created: &mut Created,
    inner: &mut Option<AnyConnection>,
) -> DbResult<Snapshot> {
    let d = DbKind::Postgres;
    let temp = &load.temp;
    let wanted = load.schema_hint.clone().filter(|s| !s.is_empty());
    let mut fallback_note = None;
    if !load.force_schema {
        match admin
            .execute(
                &format!(
                    "CREATE DATABASE {} TEMPLATE template0",
                    quote_ident(temp, '"')
                ),
                0,
            )
            .await
        {
            Ok(_) => {
                *created = Created::Database;
                let conn_any = state.open_saved(runner, Some(temp)).await?;
                let conn = conn_any.relational()?.clone();
                *inner = Some(conn_any);
                let mut rw = Rewriter::new(Mode::PgDatabase, wanted.as_deref(), &[]);
                // Behind a transaction pool the file's own SETs (search_path…) wouldn't reach
                // its next statement: all of it in one transaction.
                let pooled = conn.transaction_pooled();
                if pooled {
                    rw.in_transaction = true;
                    conn.execute("BEGIN", 0).await?;
                }
                let read = async {
                    let counts = sqlfile::run(conn.as_ref(), Path::new(&load.path), &mut rw, job)
                        .await
                        .map_err(not_in_transaction)?;
                    let (schema, note) = pick_schema(conn.as_ref(), wanted.as_deref()).await?;
                    let snap = cancellable(job, read::snapshot(conn.as_ref(), d, temp, Some(&schema)))
                        .await
                        .map_err(not_in_transaction)?;
                    Ok::<_, DbError>((counts, note, snap))
                }
                .await;
                if pooled {
                    let _ = conn.execute("ROLLBACK", 0).await;
                }
                let (counts, note, mut snap) = read?;
                snap.notes.insert(0, sqlfile::describe(&counts));
                if let Some(n) = note {
                    snap.notes.insert(1, n);
                }
                return Ok(snap);
            }
            Err(e) if permission_denied(&e) => {
                fallback_note =
                    Some(trs!(COMMANDS_ACCOUNT_CANT_CREATE_DATABASES_RUNNING).to_owned());
            }
            Err(e) => {
                return Err(DbError::query(tr!(
                    COMMANDS_CANT_CREATE_TEMPORARY_DATABASE_MESSAGE,
                    message = e.message
                ))
                .with_hint(trs!(COMMANDS_RUN_FILE_CONNECTION_CAN_CREATE)))
            }
        }
    }
    // A temporary schema in the connection's own database, created, filled and read in one
    // transaction that is then rolled back: nothing of the file stays in the database, and
    // nothing depends on session state a transaction pool would lose.
    admin.execute("BEGIN", 0).await?;
    *created = Created::Schema;
    let r = async {
        admin
            .execute(&format!("CREATE SCHEMA {}", quote_ident(temp, '"')), 0)
            .await
            .map_err(|e| {
                DbError::query(tr!(
                    COMMANDS_CANT_CREATE_TEMPORARY_SCHEMA_MESSAGE,
                    message = e.message
                ))
                .with_hint(trs!(COMMANDS_ACCOUNT_CAN_CREATE_NEITHER_DATABASES))
            })?;
        let existing: Vec<String> = query(admin, "SELECT nspname FROM pg_namespace")
            .await?
            .iter()
            .map(|r| get(r, 0))
            .collect();
        admin
            .execute(&format!("SET LOCAL search_path TO {}", quote_ident(temp, '"')), 0)
            .await?;
        let mut rw = Rewriter::new(
            Mode::PgSchema { temp: temp.clone() },
            Some(wanted.as_deref().unwrap_or("public")),
            &existing,
        );
        let counts = sqlfile::run(admin, Path::new(&load.path), &mut rw, job)
            .await
            .map_err(not_in_transaction)?;
        let db = query(admin, "SELECT current_database()")
            .await?
            .first()
            .map(|r| get(r, 0))
            .unwrap_or_default();
        let mut snap = cancellable(job, read::snapshot(admin, d, &db, Some(temp)))
            .await
            .map_err(not_in_transaction)?;
        snap.notes.insert(0, sqlfile::describe(&counts));
        if let Some(n) = fallback_note {
            snap.notes.insert(1, n);
        }
        Ok(snap)
    }
    .await;
    // Rolled back whatever happened; drop_temp still checks the schema is gone.
    let _ = admin.execute("ROLLBACK", 0).await;
    r
}

/// Errors of running the file inside one transaction, explained:
/// - 25001, a statement PostgreSQL won't run inside a transaction (the ones that can be made
///   to run, like `CREATE INDEX CONCURRENTLY`, already are);
/// - 53200 / out of shared memory: one transaction holds a lock on every object it creates,
///   so a file with very many objects runs out of the server's lock table. Not a fault of
///   the file.
fn not_in_transaction(e: DbError) -> DbError {
    if e.code.as_deref() == Some("25001") {
        e.with_hint(trs!(COMMANDS_SNAPSHOT_STATEMENT_NOT_IN_TRANSACTION))
    } else if e.code.as_deref() == Some("53200")
        || e.message.to_ascii_lowercase().contains("out of shared memory")
    {
        e.with_hint(trs!(COMMANDS_SNAPSHOT_OUT_OF_LOCKS))
    } else {
        e
    }
}

/// The schema to read in the temporary database: the one asked for when the file put
/// something there, else the only schema the file filled.
async fn pick_schema(
    conn: &dyn RelationalConnection,
    wanted: Option<&str>,
) -> DbResult<(String, Option<String>)> {
    let rows = query(
        conn,
        "SELECT n.nspname, (SELECT count(*) FROM pg_class c WHERE c.relnamespace = n.oid) \
         + (SELECT count(*) FROM pg_type t WHERE t.typnamespace = n.oid AND t.typtype = 'e') \
         + (SELECT count(*) FROM pg_proc p WHERE p.pronamespace = n.oid) \
         FROM pg_namespace n WHERE n.nspname NOT LIKE 'pg\\_%' AND n.nspname <> 'information_schema' ORDER BY 1",
    )
    .await?;
    let filled: Vec<String> = rows
        .iter()
        .filter(|r| get(r, 1) != "0")
        .map(|r| get(r, 0))
        .collect();
    let wanted = wanted.unwrap_or("public");
    if filled.iter().any(|s| s == wanted) || filled.is_empty() {
        return Ok((wanted.to_owned(), None));
    }
    if filled.len() == 1 {
        let s = filled[0].clone();
        return Ok((s.clone(), Some(tr!(COMMANDS_FILES_OBJECTS_SCHEMA_S_SO, s))));
    }
    Err(DbError::query(tr!(
        COMMANDS_FILE_CREATED_OBJECTS_FILLED_COUNT,
        filled_count = filled.len(),
        filled = filled.join(trs!(COMMANDS_LIST_SEP)),
        wanted
    ))
    .with_hint(trs!(COMMANDS_PICK_ONE_COMPARE_SCHEMA_PICKER)))
}

async fn mysql_file(
    admin: &dyn RelationalConnection,
    load: &SqlLoad,
    job: &Arc<Job>,
    created: &mut Created,
) -> DbResult<Snapshot> {
    let d = DbKind::Mysql;
    let temp = &load.temp;
    admin
        .execute(&format!("CREATE DATABASE {}", quote_ident(temp, '`')), 0)
        .await
        .map_err(|e| {
            DbError::query(tr!(
                COMMANDS_CANT_CREATE_TEMPORARY_DATABASE_MESSAGE,
                message = e.message
            ))
            .with_hint(trs!(COMMANDS_ACCOUNT_LACKS_PRIVILEGE_CREATE_DATABASES))
        })?;
    *created = Created::Database;
    let existing: Vec<String> = query(admin, "SHOW DATABASES")
        .await?
        .iter()
        .map(|r| get(r, 0))
        .collect();
    admin
        .execute(&format!("USE {}", quote_ident(temp, '`')), 0)
        .await?;
    let mut rw = Rewriter::new(
        Mode::Mysql { temp: temp.clone() },
        load.database_hint.as_deref(),
        &existing,
    );
    let counts = sqlfile::run(admin, Path::new(&load.path), &mut rw, job).await?;
    let mut snap = cancellable(job, read::snapshot(admin, d, temp, None)).await?;
    snap.notes.insert(0, sqlfile::describe(&counts));
    Ok(snap)
}

/// Drops what [`server_file`] created; on a broken connection, through a fresh one.
async fn drop_temp(
    state: &AppState,
    runner: &SavedPair,
    kind: DbKind,
    admin: &dyn RelationalConnection,
    load: &SqlLoad,
    created: Created,
) -> DbResult<()> {
    let sql: Vec<String> = match (kind, created) {
        (_, Created::Nothing) => return Ok(()),
        (DbKind::Postgres, Created::Database) => vec![
            format!(
                "DROP DATABASE IF EXISTS {} WITH (FORCE)",
                quote_ident(&load.temp, '"')
            ),
            format!("DROP DATABASE IF EXISTS {}", quote_ident(&load.temp, '"')),
        ],
        (DbKind::Postgres, Created::Schema) => vec![format!(
            "DROP SCHEMA IF EXISTS {} CASCADE",
            quote_ident(&load.temp, '"')
        )],
        _ => vec![format!(
            "DROP DATABASE IF EXISTS {}",
            quote_ident(&load.temp, '`')
        )],
    };
    match drop_with(admin, kind, &sql).await {
        Ok(()) => Ok(()),
        Err(_) => {
            // Where it was created, wherever the connection leads by now.
            let (fresh, _) = state.open_pair(runner, None).await?;
            let r = drop_with(fresh.relational()?.as_ref(), kind, &sql).await;
            let _ = fresh.base().close().await;
            r
        }
    }
}

async fn drop_with(conn: &dyn RelationalConnection, kind: DbKind, sql: &[String]) -> DbResult<()> {
    if kind == DbKind::Postgres {
        // A statement of the file may have left a failed transaction open.
        let _ = conn.execute("ROLLBACK", 0).await;
    }
    let mut last = None;
    for s in sql {
        match conn.execute(s, 0).await {
            Ok(_) => return Ok(()),
            Err(e) => last = Some(e),
        }
    }
    Err(last.unwrap_or_else(|| DbError::internal(trs!(COMMANDS_DELETE_FAILED))))
}
