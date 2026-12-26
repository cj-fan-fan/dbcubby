//! MySQL: `PROCESSLIST`, InnoDB transactions and lock waits, `SHOW GLOBAL STATUS`, sizes.

use super::{
    clip, denied, human_duration, query, Cols, Counter, KillMode, LockWait, Metric, Notice,
    SessionRow, SizeRow, Sizes, Snapshot, TOP_TABLES,
};
use crate::drivers::RelationalConnection;
use crate::error::{DbError, DbResult};
use crate::value::QueryResult;

pub const SESSIONS_SQL: &str = "SELECT ID AS id, USER AS user, HOST AS host, DB AS db, COMMAND AS command, TIME AS time, \
STATE AS state, LEFT(INFO, 4000) AS info FROM information_schema.PROCESSLIST WHERE ID <> CONNECTION_ID()";

/// Open InnoDB transactions (needs PROCESS).
pub const TRX_SQL: &str = "SELECT trx_mysql_thread_id AS id, trx_state AS state, \
TIMESTAMPDIFF(MICROSECOND, trx_started, NOW(6)) DIV 1000 AS xact_ms FROM information_schema.INNODB_TRX";

/// Who holds the row lock each waiting transaction wants (MySQL 8).
pub const LOCK_WAITS_SQL: &str =
    "SELECT r.PROCESSLIST_ID AS waiting, b.PROCESSLIST_ID AS blocking, \
CONCAT_WS(' ', l.LOCK_TYPE, l.LOCK_MODE) AS lock_kind, \
CONCAT_WS('.', l.OBJECT_SCHEMA, l.OBJECT_NAME) AS object, l.INDEX_NAME AS index_name \
FROM performance_schema.data_lock_waits w \
JOIN performance_schema.threads r ON r.THREAD_ID = w.REQUESTING_THREAD_ID \
JOIN performance_schema.threads b ON b.THREAD_ID = w.BLOCKING_THREAD_ID \
LEFT JOIN performance_schema.data_locks l ON l.ENGINE_LOCK_ID = w.REQUESTING_ENGINE_LOCK_ID";

/// Metadata lock waits (an ALTER behind an open transaction…): pending against granted.
pub const MDL_WAITS_SQL: &str = "SELECT w.PROCESSLIST_ID AS waiting, h.PROCESSLIST_ID AS blocking, \
CONCAT('METADATA ', p.LOCK_TYPE) AS lock_kind, CONCAT_WS('.', p.OBJECT_SCHEMA, p.OBJECT_NAME) AS object, NULL AS index_name \
FROM performance_schema.metadata_locks p \
JOIN performance_schema.metadata_locks g ON g.OBJECT_TYPE = p.OBJECT_TYPE AND g.OBJECT_SCHEMA <=> p.OBJECT_SCHEMA \
AND g.OBJECT_NAME <=> p.OBJECT_NAME AND g.LOCK_STATUS = 'GRANTED' AND g.OWNER_THREAD_ID <> p.OWNER_THREAD_ID \
JOIN performance_schema.threads w ON w.THREAD_ID = p.OWNER_THREAD_ID \
JOIN performance_schema.threads h ON h.THREAD_ID = g.OWNER_THREAD_ID \
WHERE p.LOCK_STATUS = 'PENDING' AND p.OBJECT_TYPE = 'TABLE'";

/// MySQL 5.7.
pub const LOCK_WAITS_57_SQL: &str = "SELECT r.trx_mysql_thread_id AS waiting, b.trx_mysql_thread_id AS blocking, \
CONCAT_WS(' ', l.lock_type, l.lock_mode) AS lock_kind, l.lock_table AS object, l.lock_index AS index_name \
FROM information_schema.INNODB_LOCK_WAITS w \
JOIN information_schema.INNODB_TRX r ON r.trx_id = w.requesting_trx_id \
JOIN information_schema.INNODB_TRX b ON b.trx_id = w.blocking_trx_id \
LEFT JOIN information_schema.INNODB_LOCKS l ON l.lock_id = w.requested_lock_id";

pub const STATUS_SQL: &str = "SHOW GLOBAL STATUS WHERE Variable_name IN ('Threads_connected', 'Threads_running', \
'Questions', 'Uptime', 'Slow_queries', 'Innodb_buffer_pool_read_requests', 'Innodb_buffer_pool_reads', \
'Innodb_row_lock_current_waits', 'Com_commit', 'Com_rollback', 'Bytes_received', 'Bytes_sent')";

pub const PRIVS_SQL: &str = "SELECT CURRENT_USER() AS me, @@max_connections AS max_conn, \
(SELECT COUNT(*) FROM information_schema.USER_PRIVILEGES WHERE PRIVILEGE_TYPE IN ('PROCESS', 'SUPER')) AS process";

pub const DATABASES_SQL: &str = "SELECT TABLE_SCHEMA AS name, SUM(DATA_LENGTH) AS data, SUM(INDEX_LENGTH) AS idx, \
SUM(DATA_LENGTH + INDEX_LENGTH) AS total, SUM(TABLE_ROWS) AS est_rows FROM information_schema.TABLES \
WHERE TABLE_TYPE = 'BASE TABLE' GROUP BY TABLE_SCHEMA ORDER BY total DESC";

const SYSTEM_SCHEMAS: &str = "'mysql', 'sys', 'performance_schema', 'information_schema'";

pub fn tables_sql(database: Option<&str>) -> String {
    let filter = match database {
        Some(db) => format!(
            "TABLE_SCHEMA = '{}'",
            db.replace('\\', "\\\\").replace('\'', "''")
        ),
        None => format!("TABLE_SCHEMA NOT IN ({SYSTEM_SCHEMAS})"),
    };
    format!(
        "SELECT TABLE_SCHEMA AS db, TABLE_NAME AS name, TABLE_ROWS AS est_rows, DATA_LENGTH AS data, INDEX_LENGTH AS idx, \
DATA_LENGTH + INDEX_LENGTH AS total FROM information_schema.TABLES WHERE TABLE_TYPE = 'BASE TABLE' AND {filter} \
ORDER BY total DESC, db, name LIMIT {TOP_TABLES}"
    )
}

fn process_hint() -> &'static str {
    trs!(SERVER_STATUS_SEE_ALL_USERS_CONNECTIONS_NEED)
}
fn ps_hint() -> &'static str {
    trs!(SERVER_STATUS_LOCK_WAITS_COME_PERFORMANCE_SCHEMA)
}

pub async fn snapshot(conn: &dyn RelationalConnection) -> DbResult<Snapshot> {
    let mut snap = Snapshot {
        lock_chain: true,
        ..Default::default()
    };
    let r = query(conn, SESSIONS_SQL).await?;
    snap.sessions = parse_sessions(&r);

    let privs = query(conn, PRIVS_SQL).await.ok();
    let (me, max_conn, process) = privs
        .as_ref()
        .and_then(|r| {
            let c = Cols::new(r);
            r.rows.first().map(|row| {
                (
                    c.text(row, "me"),
                    c.i64(row, "max_conn"),
                    c.i64(row, "process").unwrap_or(0) > 0,
                )
            })
        })
        .unwrap_or((None, None, true));
    if !process {
        let who = me
            .as_deref()
            .and_then(|m| m.split('@').next())
            .unwrap_or(trs!(SERVER_STATUS_CURRENT_USER));
        snap.notices.push(Notice::new(
            "sessions",
            tr!(SERVER_STATUS_ONLY_WHO_S_OWN_CONNECTIONS, who),
            process_hint(),
        ));
    }

    match query(conn, TRX_SQL).await {
        Ok(t) => apply_trx(&mut snap.sessions, &t),
        Err(e) if denied(&e) => {
            if process {
                snap.notices.push(Notice::new(
                    "sessions",
                    trs!(SERVER_STATUS_INNODB_TRANSACTIONS_HOW_LONG_THEYVE),
                    process_hint(),
                ));
            }
        }
        Err(e) => snap.notices.push(Notice::new(
            "sessions",
            tr!(
                SERVER_STATUS_CANT_READ_INNODB_TRANSACTIONS_MESSAGE,
                message = e.message
            ),
            process_hint(),
        )),
    }

    if snap.sessions.iter().any(|s| s.lock_wait) {
        let mut edges = Vec::new();
        let mut failed = None;
        match query(conn, LOCK_WAITS_SQL).await {
            Ok(r) => edges.extend(parse_lock_waits(&r)),
            Err(e) => match query(conn, LOCK_WAITS_57_SQL).await {
                Ok(r) => edges.extend(parse_lock_waits(&r)),
                Err(_) => failed = Some(e),
            },
        }
        if let Ok(r) = query(conn, MDL_WAITS_SQL).await {
            edges.extend(parse_lock_waits(&r));
        }
        if let Some(e) = failed.filter(|_| edges.is_empty()) {
            snap.notices.push(Notice::new(
                "locks",
                tr!(
                    SERVER_STATUS_CANT_READ_LOCK_WAITS_MESSAGE,
                    message = e.message
                ),
                ps_hint(),
            ));
        }
        edges.retain(|e| e.waiting != e.blocking);
        edges.dedup_by(|a, b| a.waiting == b.waiting && a.blocking == b.blocking);
        for s in &mut snap.sessions {
            s.blocked_by = edges
                .iter()
                .filter(|e| e.waiting == s.id)
                .map(|e| e.blocking.clone())
                .collect();
            s.blocked_by.dedup();
        }
        snap.locks = edges;
    }

    match query(conn, STATUS_SQL).await {
        Ok(r) => {
            let (m, c) = metrics(&r, max_conn, &snap.sessions);
            snap.metrics = m;
            snap.counters = c;
        }
        Err(e) => snap.notices.push(Notice::new(
            "metrics",
            tr!(
                SERVER_STATUS_CANT_READ_SERVER_STATUS_MESSAGE,
                message = e.message
            ),
            "",
        )),
    }
    Ok(snap)
}

pub fn parse_sessions(r: &QueryResult) -> Vec<SessionRow> {
    let c = Cols::new(r);
    r.rows
        .iter()
        .map(|row| {
            let command = c.some(row, "command");
            let user = c.some(row, "user");
            let state = c.some(row, "state");
            let secs = c.f64(row, "time");
            let cmd = command.as_deref().unwrap_or("");
            let system = matches!(user.as_deref(), Some("event_scheduler" | "system user"))
                || cmd == "Daemon"
                || cmd.starts_with("Binlog");
            let idle = cmd == "Sleep" || (system && cmd != "Query");
            let lock_wait = state.as_deref().is_some_and(|s| {
                let s = s.to_ascii_lowercase();
                s.contains("waiting for") && s.contains("lock")
            });
            SessionRow {
                id: c.text(row, "id").unwrap_or_default(),
                user,
                database: c.some(row, "db"),
                client: c.some(row, "host"),
                state: state.clone().or_else(|| command.clone()),
                idle,
                wait: state.filter(|_| lock_wait),
                lock_wait,
                running_ms: if idle { None } else { secs.map(|s| s * 1000.0) },
                idle_ms: if idle { secs.map(|s| s * 1000.0) } else { None },
                query: c.some(row, "info").map(clip),
                command,
                system,
                ..Default::default()
            }
        })
        .collect()
}

/// Transaction age and InnoDB lock waits from `INNODB_TRX`.
pub fn apply_trx(sessions: &mut [SessionRow], trx: &QueryResult) {
    let c = Cols::new(trx);
    for row in &trx.rows {
        let Some(id) = c.text(row, "id") else {
            continue;
        };
        if let Some(s) = sessions.iter_mut().find(|s| s.id == id) {
            s.xact_ms = c.f64(row, "xact_ms");
            if c.text(row, "state").as_deref() == Some("LOCK WAIT") {
                s.lock_wait = true;
                s.wait
                    .get_or_insert_with(|| trs!(SERVER_STATUS_WAITING_ROW_LOCK).into());
            }
        }
    }
}

pub fn parse_lock_waits(r: &QueryResult) -> Vec<LockWait> {
    let c = Cols::new(r);
    r.rows
        .iter()
        .filter_map(|row| {
            let object = c
                .some(row, "object")
                .map(|o| match c.some(row, "index_name") {
                    Some(i) => tr!(SERVER_STATUS_O_INDEX_I, o, i),
                    None => o,
                });
            Some(LockWait {
                waiting: c.some(row, "waiting")?,
                blocking: c.some(row, "blocking")?,
                lock: c.some(row, "lock_kind"),
                object,
            })
        })
        .collect()
}

pub fn metrics(
    r: &QueryResult,
    max_conn: Option<i64>,
    sessions: &[SessionRow],
) -> (Vec<Metric>, Vec<Counter>) {
    let c = Cols::new(r);
    let get = |name: &str| -> Option<f64> {
        r.rows
            .iter()
            .find(|row| c.text(row, "Variable_name").as_deref() == Some(name))
            .and_then(|row| c.f64(row, "Value"))
    };
    let mut m = Vec::new();
    if let Some(n) = get("Threads_connected") {
        let mut x = Metric::new(
            "connections",
            trs!(SERVER_STATUS_CONNECTIONS),
            format!("{n:.0}"),
        );
        if let Some(max) = max_conn {
            x = x
                .detail(tr!(SERVER_STATUS_LIMIT_MAX, max))
                .warn(n >= max as f64 * 0.8);
        }
        m.push(x);
    }
    if let Some(n) = get("Threads_running") {
        m.push(Metric::new(
            "active",
            trs!(SERVER_STATUS_RUNNING),
            format!("{n:.0}"),
        ));
    }
    let waiting = sessions.iter().filter(|s| s.lock_wait).count();
    m.push(
        Metric::new(
            "lockWaits",
            trs!(SERVER_STATUS_WAITING_LOCKS),
            waiting.to_string(),
        )
        .warn(waiting > 0),
    );
    if let (Some(req), Some(disk)) = (
        get("Innodb_buffer_pool_read_requests"),
        get("Innodb_buffer_pool_reads"),
    ) {
        if req > 0.0 {
            let rate = (1.0 - disk / req) * 100.0;
            m.push(
                Metric::new(
                    "hitRate",
                    trs!(SERVER_STATUS_BUFFER_POOL_HIT_RATE),
                    format!("{rate:.1}%"),
                )
                .warn(rate < 90.0),
            );
        }
    }
    if let Some(n) = get("Slow_queries") {
        m.push(Metric::new(
            "slow",
            trs!(SERVER_STATUS_SLOW_QUERIES_TOTAL),
            format!("{n:.0}"),
        ));
    }
    if let Some(up) = get("Uptime") {
        m.push(Metric::new(
            "uptime",
            trs!(SERVER_STATUS_UPTIME),
            human_duration(up),
        ));
    }
    let mut counters = Vec::new();
    if let Some(q) = get("Questions") {
        counters.push(Counter::new("questions", trs!(SERVER_STATUS_QUERIES_S), q));
    }
    if let (Some(a), Some(b)) = (get("Com_commit"), get("Com_rollback")) {
        counters.push(Counter::new(
            "xacts",
            trs!(SERVER_STATUS_TRANSACTIONS_S),
            a + b,
        ));
    }
    if let Some(b) = get("Bytes_sent") {
        counters.push(Counter::new(
            "bytesSent",
            trs!(SERVER_STATUS_BYTES_SENT_S),
            b,
        ));
    }
    (m, counters)
}

pub async fn sizes(conn: &dyn RelationalConnection, database: Option<&str>) -> DbResult<Sizes> {
    let mut out = Sizes::default();
    let r = query(conn, DATABASES_SQL).await?;
    out.databases = parse_sizes(&r, "name", None);
    let database = database.filter(|d| !d.is_empty());
    let r = query(conn, &tables_sql(database)).await?;
    out.tables = parse_sizes(&r, "name", Some("db"));
    out.database = database.map(str::to_owned);
    Ok(out)
}

pub fn parse_sizes(r: &QueryResult, name: &str, schema: Option<&str>) -> Vec<SizeRow> {
    let c = Cols::new(r);
    r.rows
        .iter()
        .map(|row| SizeRow {
            schema: schema.and_then(|s| c.some(row, s)),
            name: c.text(row, name).unwrap_or_default(),
            rows: c.i64(row, "est_rows"),
            data_bytes: c.i64(row, "data"),
            index_bytes: c.i64(row, "idx"),
            total_bytes: c.i64(row, "total"),
        })
        .collect()
}

pub async fn kill(conn: &dyn RelationalConnection, id: &str, mode: KillMode) -> DbResult<()> {
    let n: u64 = id
        .parse()
        .map_err(|_| DbError::config(tr!(SERVER_STATUS_NOT_MYSQL_CONNECTION_ID_ID, id)))?;
    let sql = match mode {
        KillMode::Query => format!("KILL QUERY {n}"),
        KillMode::Session => format!("KILL {n}"),
    };
    conn.execute(&sql, 1).await.map(|_| ()).map_err(|e| {
        if denied(&e) {
            DbError::query(tr!(SERVER_STATUS_NO_PERMISSION_KILL_CONNECTION_N, n))
                .with_detail(e.message)
                .with_hint(trs!(SERVER_STATUS_CAN_KILL_ONLY_OWN_USERS))
                .with_code("PERMISSION")
        } else if e.code.as_deref().is_some_and(|c| c.starts_with("1094")) {
            DbError::query(tr!(SERVER_STATUS_CONNECTION_N_NOT_FOUND_MAY, n))
        } else {
            e
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server_status::test_result as result;

    #[test]
    fn processlist_and_transactions() {
        let r = result(
            &[
                "id", "user", "host", "db", "command", "time", "state", "info",
            ],
            vec![
                vec![
                    Some("8"),
                    Some("app"),
                    Some("10.0.0.2:55012"),
                    Some("shop"),
                    Some("Query"),
                    Some("15"),
                    Some("User sleep"),
                    Some("SELECT SLEEP(60)"),
                ],
                vec![
                    Some("9"),
                    Some("app"),
                    Some("10.0.0.2:55013"),
                    None,
                    Some("Sleep"),
                    Some("120"),
                    Some(""),
                    None,
                ],
                vec![
                    Some("5"),
                    Some("event_scheduler"),
                    Some("localhost"),
                    None,
                    Some("Daemon"),
                    Some("9000"),
                    Some("Waiting on empty queue"),
                    None,
                ],
                vec![
                    Some("10"),
                    Some("app"),
                    Some("10.0.0.2:55014"),
                    Some("shop"),
                    Some("Query"),
                    Some("3"),
                    Some("updating"),
                    Some("UPDATE t SET a = 2 WHERE id = 1"),
                ],
                vec![
                    Some("11"),
                    Some("app"),
                    Some("10.0.0.2:55015"),
                    Some("shop"),
                    Some("Query"),
                    Some("2"),
                    Some("Waiting for table metadata lock"),
                    Some("ALTER TABLE t ADD c INT"),
                ],
            ],
        );
        let mut rows = parse_sessions(&r);
        assert_eq!(rows[0].running_ms, Some(15_000.0));
        assert_eq!(rows[0].state.as_deref(), Some("User sleep"));
        assert!(rows[1].idle && rows[1].idle_ms == Some(120_000.0));
        assert_eq!(rows[1].state.as_deref(), Some("Sleep"));
        assert!(rows[2].system && rows[2].idle);
        assert!(!rows[3].lock_wait);
        assert!(rows[4].lock_wait);

        let trx = result(
            &["id", "state", "xact_ms"],
            vec![
                vec![Some("10"), Some("LOCK WAIT"), Some("3500")],
                vec![Some("9"), Some("RUNNING"), Some("60000")],
            ],
        );
        apply_trx(&mut rows, &trx);
        assert!(rows[3].lock_wait);
        assert_eq!(rows[3].wait.as_deref(), Some("等待行锁"));
        assert_eq!(rows[1].xact_ms, Some(60_000.0));

        let w = result(
            &["waiting", "blocking", "lock_kind", "object", "index_name"],
            vec![
                vec![
                    Some("10"),
                    Some("9"),
                    Some("RECORD X,REC_NOT_GAP"),
                    Some("shop.t"),
                    Some("PRIMARY"),
                ],
                vec![Some("11"), None, None, None, None],
            ],
        );
        let edges = parse_lock_waits(&w);
        assert_eq!(edges.len(), 1);
        assert_eq!(edges[0].object.as_deref(), Some("shop.t（索引 PRIMARY）"));
    }

    #[test]
    fn status_metrics() {
        let r = result(
            &["Variable_name", "Value"],
            vec![
                vec![Some("Threads_connected"), Some("90")],
                vec![Some("Threads_running"), Some("3")],
                vec![Some("Questions"), Some("1000")],
                vec![Some("Uptime"), Some("61")],
                vec![Some("Innodb_buffer_pool_read_requests"), Some("1000")],
                vec![Some("Innodb_buffer_pool_reads"), Some("200")],
                vec![Some("Com_commit"), Some("5")],
                vec![Some("Com_rollback"), Some("1")],
            ],
        );
        let (m, c) = metrics(&r, Some(100), &[]);
        let get = |k: &str| m.iter().find(|m| m.key == k).unwrap();
        assert!(get("connections").warn);
        assert_eq!(get("hitRate").value, "80.0%");
        assert!(get("hitRate").warn);
        assert_eq!(get("uptime").value, "1 分 1 秒");
        assert_eq!(c.iter().find(|c| c.key == "xacts").unwrap().value, 6.0);
    }

    #[test]
    fn table_filter_is_quoted() {
        assert!(tables_sql(Some("we'ird")).contains("TABLE_SCHEMA = 'we''ird'"));
        assert!(tables_sql(None).contains("NOT IN ('mysql'"));
    }
}
