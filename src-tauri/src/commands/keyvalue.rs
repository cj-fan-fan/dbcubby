//! Redis: databases and key lists in the tree (metadata connection); the key viewer and
//! the console (per-tab sessions).

use tauri::State;

use super::meta_read;
use super::query::with_session;
use crate::drivers::keyvalue::Resp;
use crate::drivers::keyvalue::{
    CommandCheck, CommandReply, KeyInfo, KeyPage, KvBytes, KvDatabase, ReadRequest, ScanRequest,
    ValuePage, WriteOp,
};
use crate::error::DbResult;
use crate::state::AppState;
use crate::store::history::{now_ms, NewEntry};

#[tauri::command]
pub async fn redis_databases(state: State<'_, AppState>, id: String) -> DbResult<Vec<KvDatabase>> {
    meta_read!(state, id, None, |c| c.key_value()?.databases())
}

/// Cluster / sentinel nodes with their role, slots, memory and state (empty for one server).
#[tauri::command]
pub async fn redis_nodes(
    state: State<'_, AppState>,
    id: String,
) -> DbResult<Vec<crate::drivers::redis::RedisNode>> {
    meta_read!(state, id, None, |c| c.key_value()?.nodes())
}

#[tauri::command]
pub async fn redis_scan(
    state: State<'_, AppState>,
    id: String,
    request: ScanRequest,
) -> DbResult<KeyPage> {
    meta_read!(state, id, None, |c| c.key_value()?.scan(&request))
}

#[tauri::command]
pub async fn redis_key_info(
    state: State<'_, AppState>,
    session_id: String,
    db: u32,
    key: KvBytes,
) -> DbResult<KeyInfo> {
    with_session(&state, &session_id, async |c| {
        c.key_value()?.key_info(db, &key).await
    })
    .await
}

#[tauri::command]
pub async fn redis_read(
    state: State<'_, AppState>,
    session_id: String,
    db: u32,
    key: KvBytes,
    request: ReadRequest,
) -> DbResult<ValuePage> {
    with_session(&state, &session_id, async |c| {
        c.key_value()?.read(db, &key, &request).await
    })
    .await
}

#[tauri::command]
pub async fn redis_write(
    state: State<'_, AppState>,
    session_id: String,
    db: u32,
    op: WriteOp,
    backup: Option<crate::backup::before::Choice>,
    from: crate::place::Seen,
) -> DbResult<()> {
    state.session_at(&session_id, &from).await?;
    // The key(s) the edit changes, backed up first (1.12.0).
    // (Skipped or not: the hook notes the change for the outside-changes check.)
    let choice = backup.unwrap_or_default();
    {
        let (conn, info) = state.session_entry(&session_id).await?;
        let kv = conn.key_value()?.clone();
        let keys = super::backup::redis_op_keys(&op);
        super::backup::before_redis(&state, &state.still(&info.cfg).await?, &kv, db, Some(keys), false, crate::backup::model::Op::RedisWrite, None, choice).await?;
    }
    with_session(&state, &session_id, async |c| {
        c.key_value()?.write(db, &op).await
    })
    .await
}

#[tauri::command]
pub async fn redis_check(
    state: State<'_, AppState>,
    session_id: String,
    line: String,
) -> DbResult<CommandCheck> {
    with_session(&state, &session_id, async |c| {
        c.key_value()?.check_command(&line).await
    })
    .await
}

#[tauri::command]
pub async fn redis_command(
    state: State<'_, AppState>,
    session_id: String,
    db: u32,
    line: String,
    backup: Option<crate::backup::before::Choice>,
    from: crate::place::Seen,
) -> DbResult<CommandReply> {
    let place = crate::place::statement(&state, &session_id, &from, None).await?;
    let (conn, info) = state.session_entry(&session_id).await?;
    // Writes (FLUSHDB included): the keys / database are backed up first (1.12.0).
    {
        let kv = conn.key_value()?.clone();
        super::backup::before_redis_line(&state, &state.still(&info.cfg).await?, &kv, db, &line, backup.unwrap_or_default()).await?;
    }
    let at = now_ms();
    let started = std::time::Instant::now();
    let result = with_session(&state, &session_id, async |c| {
        c.key_value()?.command(db, &line).await
    })
    .await;
    // Error replies (`-ERR …`) are answers, not failures of the console; record them as errors.
    let error = match &result {
        Ok(r) => match &r.reply {
            Resp::Error { v } => Some(v.clone()),
            _ => None,
        },
        Err(e) => Some(e.message.clone()),
    };
    let rows = match &result {
        Ok(r) => match &r.reply {
            Resp::Array { items, omitted } | Resp::Set { items, omitted } => {
                Some((items.len() + omitted) as u64)
            }
            Resp::Map { entries, omitted } => Some((entries.len() + omitted) as u64),
            _ => None,
        },
        Err(_) => None,
    };
    state.history.record(NewEntry {
        conn_id: info.conn_id.clone(),
        conn_name: info.conn_name.clone(),
        kind: info.kind,
        database: Some(format!("db{db}")),
        statement: line.clone(),
        executed_at: at,
        elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
        rows,
        has_more: false,
        affected: None,
        error,
    });
    result.map(|r| CommandReply { place: Some(place), ..r })
}
