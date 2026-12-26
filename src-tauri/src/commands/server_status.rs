//! Server status page: each open page has a connection of its own (never a tab's session or the
//! metadata connection), kept in [`Monitors`] until the page closes. The work is in
//! `crate::server_status`; the `*_in` functions are what integration tests call.

use std::collections::HashMap;

use serde::Serialize;
use tauri::State;
use tokio::sync::Mutex;

use crate::drivers::{AnyConnection, DbKind};
use crate::error::{DbError, DbResult, ErrorKind};
use crate::server_status::{
    self, sqlite::MaintenanceResult, KillMode, OwnConnections, Sizes, Snapshot, SqliteAction,
};
use crate::state::{AppState, By};
use crate::store::config::ConnectionConfig;

struct Monitor {
    conn_id: String,
    /// What it was opened with: a process is ended where it was listed, never on the server the
    /// connection was pointed at since.
    cfg: ConnectionConfig,
    kind: DbKind,
    conn: AnyConnection,
    /// What the connection is on (PostgreSQL: the database it connected to).
    database: Option<String>,
}

/// Open status pages, by id.
#[derive(Default)]
pub struct Monitors(Mutex<HashMap<String, Monitor>>);

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StatusOpened {
    pub id: String,
    pub kind: DbKind,
    pub database: Option<String>,
    pub server_version: Option<String>,
}

pub async fn open_in(
    state: &AppState,
    monitors: &Monitors,
    conn_id: &str,
) -> DbResult<StatusOpened> {
    let saved = state.saved(conn_id).await?;
    let conn = state.open_saved(&saved, None).await?;
    let cfg = saved.0;
    let server_version = conn.base().server_version().await.ok();
    let database = cfg
        .database
        .clone()
        .filter(|d| !d.trim().is_empty())
        .or_else(|| match cfg.kind {
            DbKind::Postgres => Some("postgres".into()),
            DbKind::Sqlite => Some("main".into()),
            _ => None,
        });
    let id = uuid::Uuid::new_v4().to_string();
    monitors.0.lock().await.insert(
        id.clone(),
        Monitor {
            conn_id: conn_id.to_owned(),
            cfg: cfg.clone(),
            kind: cfg.kind,
            conn,
            database: database.clone(),
        },
    );
    Ok(StatusOpened {
        id,
        kind: cfg.kind,
        database,
        server_version,
    })
}

async fn entry(
    monitors: &Monitors,
    id: &str,
) -> DbResult<(String, DbKind, AnyConnection, Option<String>)> {
    monitors
        .0
        .lock()
        .await
        .get(id)
        .map(|m| {
            (
                m.conn_id.clone(),
                m.kind,
                m.conn.clone(),
                m.database.clone(),
            )
        })
        .ok_or_else(|| {
            DbError::config(trs!(COMMANDS_STATUS_PAGE_CLOSED)).with_code("STATUS_CLOSED")
        })
}

async fn opened_with(monitors: &Monitors, id: &str) -> DbResult<ConnectionConfig> {
    let cfg = monitors.0.lock().await.get(id).map(|m| m.cfg.clone());
    cfg.ok_or_else(|| DbError::config(trs!(COMMANDS_STATUS_PAGE_CLOSED)).with_code("STATUS_CLOSED"))
}

/// After a connection-level error (server restarted, network): a new connection, once.
async fn reopen(state: &AppState, monitors: &Monitors, id: &str) -> DbResult<AnyConnection> {
    let cfg = opened_with(monitors, id).await?;
    let conn = By::Open(&cfg).open(state, None).await?;
    let old = {
        let mut map = monitors.0.lock().await;
        map.get_mut(id)
            .map(|m| std::mem::replace(&mut m.conn, conn.clone()))
    };
    if let Some(old) = old {
        let _ = old.base().close().await;
    }
    Ok(conn)
}

async fn own(state: &AppState, conn_id: &str, conn: &AnyConnection) -> OwnConnections {
    OwnConnections {
        list: state.own_connections(conn_id).await,
        status: conn.base().server_id(),
    }
}

pub async fn snapshot_in(state: &AppState, monitors: &Monitors, id: &str) -> DbResult<Snapshot> {
    let (conn_id, kind, conn, _) = entry(monitors, id).await?;
    let own_list = own(state, &conn_id, &conn).await;
    match server_status::snapshot(&conn, kind, &own_list).await {
        Err(e) if e.kind == ErrorKind::Connection => {
            let conn = reopen(state, monitors, id).await?;
            let own_list = own(state, &conn_id, &conn).await;
            server_status::snapshot(&conn, kind, &own_list).await
        }
        r => r,
    }
}

pub async fn sizes_in(
    state: &AppState,
    monitors: &Monitors,
    id: &str,
    database: Option<&str>,
) -> DbResult<Sizes> {
    let (_, kind, conn, current) = entry(monitors, id).await?;
    let database = database.filter(|d| !d.is_empty());
    // PostgreSQL reads table sizes in the database it is connected to: another one gets a
    // short-lived connection.
    if kind == DbKind::Postgres && database.is_some() && database != current.as_deref() {
        let other = By::Open(&opened_with(monitors, id).await?).open(state, database).await?;
        let r = server_status::sizes(&other, kind, database).await;
        let _ = other.base().close().await;
        return r;
    }
    match server_status::sizes(&conn, kind, database).await {
        Err(e) if e.kind == ErrorKind::Connection => {
            let conn = reopen(state, monitors, id).await?;
            server_status::sizes(&conn, kind, database).await
        }
        r => r,
    }
}

pub async fn kill_in(
    state: &AppState,
    monitors: &Monitors,
    id: &str,
    target: &str,
    mode: KillMode,
) -> DbResult<()> {
    let (conn_id, kind, conn, _) = entry(monitors, id).await?;
    let own_list = own(state, &conn_id, &conn).await;
    server_status::kill(&conn, kind, &own_list, target, mode).await
}

pub async fn sqlite_in(
    monitors: &Monitors,
    id: &str,
    action: SqliteAction,
) -> DbResult<MaintenanceResult> {
    let (_, kind, conn, _) = entry(monitors, id).await?;
    if kind != DbKind::Sqlite {
        return Err(DbError::unsupported(trs!(
            COMMANDS_ONLY_SQLITE_HAS_THESE_OPERATIONS
        )));
    }
    server_status::sqlite::maintenance(conn.relational()?.as_ref(), action).await
}

pub async fn close_in(monitors: &Monitors, id: &str) {
    let m = monitors.0.lock().await.remove(id);
    if let Some(m) = m {
        let _ = m.conn.base().close().await;
    }
}

#[tauri::command]
pub async fn status_open(
    state: State<'_, AppState>,
    monitors: State<'_, Monitors>,
    conn_id: String,
) -> DbResult<StatusOpened> {
    open_in(&state, &monitors, &conn_id).await
}

#[tauri::command]
pub async fn status_snapshot(
    state: State<'_, AppState>,
    monitors: State<'_, Monitors>,
    id: String,
) -> DbResult<Snapshot> {
    snapshot_in(&state, &monitors, &id).await
}

#[tauri::command]
pub async fn status_sizes(
    state: State<'_, AppState>,
    monitors: State<'_, Monitors>,
    id: String,
    database: Option<String>,
) -> DbResult<Sizes> {
    sizes_in(&state, &monitors, &id, database.as_deref()).await
}

#[tauri::command]
pub async fn status_kill(
    state: State<'_, AppState>,
    monitors: State<'_, Monitors>,
    id: String,
    target: String,
    mode: KillMode,
) -> DbResult<()> {
    kill_in(&state, &monitors, &id, &target, mode).await
}

#[tauri::command]
pub async fn status_sqlite(
    monitors: State<'_, Monitors>,
    id: String,
    action: SqliteAction,
) -> DbResult<MaintenanceResult> {
    sqlite_in(&monitors, &id, action).await
}

#[tauri::command]
pub async fn status_close(monitors: State<'_, Monitors>, id: String) -> DbResult<()> {
    close_in(&monitors, &id).await;
    Ok(())
}
