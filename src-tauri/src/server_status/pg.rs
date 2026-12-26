//! PostgreSQL: `pg_stat_activity`, lock waits from `pg_blocking_pids` / `pg_locks`, sizes.

use super::{
    clip, denied, human_bytes, human_duration, query, Cols, Counter, KillMode, LockWait, Metric,
    Notice, SessionRow, SizeRow, Sizes, Snapshot, TOP_TABLES,
};
use crate::drivers::RelationalConnection;
use crate::error::{DbError, DbResult};
use crate::value::QueryResult;

/// Every backend but this one. `pg_blocking_pids` is only asked for sessions waiting on a
/// lock (it takes the lock manager's locks briefly).
pub const SESSIONS_SQL: &str = "SELECT pid::text AS pid, usename, datname, \
CASE WHEN client_addr IS NOT NULL THEN host(client_addr) || ':' || client_port WHEN client_port = -1 THEN 'local' END AS client, \
application_name, state, backend_type, wait_event_type, wait_event, \
(extract(epoch FROM clock_timestamp() - query_start) * 1000)::bigint AS query_ms, \
(extract(epoch FROM clock_timestamp() - xact_start) * 1000)::bigint AS xact_ms, \
(extract(epoch FROM clock_timestamp() - backend_start) * 1000)::bigint AS conn_ms, \
(extract(epoch FROM clock_timestamp() - state_change) * 1000)::bigint AS state_ms, \
left(query, 4000) AS query, \
CASE WHEN wait_event_type = 'Lock' THEN array_to_string(pg_blocking_pids(pid), ',') END AS blocked_by \
FROM pg_stat_activity WHERE pid <> pg_backend_pid()";

/// Locks not granted (asked only when a session waits on one).
pub const WAITING_LOCKS_SQL: &str = "SELECT pid::text AS pid, locktype, mode, \
CASE WHEN relation IS NOT NULL THEN relation::regclass::text END AS rel, transactionid::text AS xid \
FROM pg_locks WHERE NOT granted";

pub const METRICS_SQL: &str = "SELECT current_setting('max_connections') AS max_conn, \
(extract(epoch FROM now() - pg_postmaster_start_time()))::bigint AS uptime, \
(SELECT sum(xact_commit + xact_rollback) FROM pg_stat_database)::text AS xacts, \
(SELECT sum(blks_hit) FROM pg_stat_database)::text AS hits, \
(SELECT sum(blks_read) FROM pg_stat_database)::text AS reads, \
(SELECT sum(tup_inserted + tup_updated + tup_deleted) FROM pg_stat_database)::text AS writes";

pub const DATABASES_SQL: &str = "SELECT datname, \
CASE WHEN has_database_privilege(datname, 'CONNECT') THEN pg_database_size(datname) END AS size \
FROM pg_database WHERE NOT datistemplate ORDER BY 2 DESC NULLS LAST, 1";

/// The biggest tables of the current database: the 200 with the most pages, then exact sizes.
pub const TABLES_SQL: &str = "SELECT n.nspname, c.relname, \
CASE WHEN c.reltuples >= 0 THEN c.reltuples::bigint END AS est_rows, \
pg_table_size(c.oid) AS data, pg_indexes_size(c.oid) AS idx, pg_total_relation_size(c.oid) AS total \
FROM (SELECT c.oid FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
WHERE c.relkind IN ('r', 'm') AND n.nspname NOT IN ('pg_catalog', 'information_schema') AND n.nspname NOT LIKE 'pg_toast%' \
ORDER BY c.relpages DESC LIMIT 200) t \
JOIN pg_class c ON c.oid = t.oid JOIN pg_namespace n ON n.oid = c.relnamespace \
ORDER BY total DESC, 1, 2 LIMIT 20";

fn stats_hint() -> &'static str {
    trs!(SERVER_STATUS_SEE_OTHER_USERS_SESSION_STATEMENTS)
}

pub async fn snapshot(conn: &dyn RelationalConnection) -> DbResult<Snapshot> {
    let mut snap = Snapshot {
        lock_chain: true,
        ..Default::default()
    };
    let sessions = query(conn, SESSIONS_SQL).await?;
    let (rows, hidden) = parse_sessions(&sessions);
    snap.sessions = rows;
    if hidden > 0 {
        snap.notices.push(Notice::new(
            "sessions",
            tr!(SERVER_STATUS_HIDDEN_SESSIONS_BELONG_OTHER_USERS, hidden),
            stats_hint(),
        ));
    }
    if snap.sessions.iter().any(|s| s.lock_wait) {
        match query(conn, WAITING_LOCKS_SQL).await {
            Ok(r) => snap.locks = lock_waits(&snap.sessions, &r),
            Err(e) => {
                snap.locks = lock_waits(&snap.sessions, &QueryResult::default());
                snap.notices.push(Notice::new(
                    "locks",
                    tr!(
                        SERVER_STATUS_CANT_READ_PG_LOCKS_MESSAGE,
                        message = e.message
                    ),
                    stats_hint(),
                ));
            }
        }
    }
    match query(conn, METRICS_SQL).await {
        Ok(r) => {
            let (metrics, counters) = metrics(&r, &snap.sessions);
            snap.metrics = metrics;
            snap.counters = counters;
        }
        Err(e) => snap.notices.push(Notice::new(
            "metrics",
            tr!(
                SERVER_STATUS_CANT_READ_SERVER_STATISTICS_MESSAGE,
                message = e.message
            ),
            stats_hint(),
        )),
    }
    Ok(snap)
}

/// Rows of [`SESSIONS_SQL`], and how many of them belong to users whose details are hidden.
pub fn parse_sessions(r: &QueryResult) -> (Vec<SessionRow>, usize) {
    let c = Cols::new(r);
    let mut hidden = 0;
    let rows = r
        .rows
        .iter()
        .map(|row| {
            let state = c.some(row, "state");
            let backend = c.some(row, "backend_type");
            let wait_type = c.some(row, "wait_event_type");
            let wait = match (&wait_type, c.some(row, "wait_event")) {
                (Some(t), Some(e)) => Some(format!("{t}: {e}")),
                (Some(t), None) => Some(t.clone()),
                (None, e) => e,
            };
            let mut query = c.some(row, "query");
            if query.as_deref() == Some("<insufficient privilege>") {
                hidden += 1;
                query = None;
            }
            let system = backend.as_deref().is_some_and(|b| b != "client backend");
            let active = state.as_deref() == Some("active");
            let idle = match state.as_deref() {
                Some("idle") => true,
                Some(_) => false,
                // System processes and hidden sessions have no state.
                None => system,
            };
            let blocked_by: Vec<String> = c
                .some(row, "blocked_by")
                .map(|s| {
                    s.split(',')
                        .map(str::trim)
                        .filter(|p| !p.is_empty())
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default();
            SessionRow {
                id: c.text(row, "pid").unwrap_or_default(),
                connection: None,
                user: c.some(row, "usename"),
                database: c.some(row, "datname"),
                client: c.some(row, "client"),
                app: c.some(row, "application_name"),
                lock_wait: wait_type.as_deref() == Some("Lock"),
                state: state.clone().or_else(|| backend.clone().filter(|_| system)),
                idle,
                wait,
                running_ms: if active { c.f64(row, "query_ms") } else { None },
                xact_ms: c.f64(row, "xact_ms"),
                conn_ms: c.f64(row, "conn_ms"),
                idle_ms: if active { None } else { c.f64(row, "state_ms") },
                query: query.map(clip),
                command: None,
                blocked_by,
                system,
                own: None,
            }
        })
        .collect();
    (rows, hidden)
}

/// One edge per (waiting session, blocker), with the lock it waits for when `pg_locks` says.
pub fn lock_waits(sessions: &[SessionRow], locks: &QueryResult) -> Vec<LockWait> {
    let c = Cols::new(locks);
    let mut out = Vec::new();
    for s in sessions.iter().filter(|s| !s.blocked_by.is_empty()) {
        let lock = locks
            .rows
            .iter()
            .find(|r| c.text(r, "pid").as_deref() == Some(s.id.as_str()));
        let (kind, object) = match lock {
            Some(r) => (
                match (c.some(r, "locktype"), c.some(r, "mode")) {
                    (Some(t), Some(m)) => Some(format!("{t} {m}")),
                    (t, m) => t.or(m),
                },
                c.some(r, "rel").or_else(|| {
                    c.some(r, "xid")
                        .map(|x| tr!(SERVER_STATUS_TRANSACTION_X, x))
                }),
            ),
            None => (None, None),
        };
        for b in &s.blocked_by {
            out.push(LockWait {
                waiting: s.id.clone(),
                blocking: b.clone(),
                lock: kind.clone(),
                object: object.clone(),
            });
        }
    }
    out
}

pub fn metrics(r: &QueryResult, sessions: &[SessionRow]) -> (Vec<Metric>, Vec<Counter>) {
    let c = Cols::new(r);
    let Some(row) = r.rows.first() else {
        return (Vec::new(), Vec::new());
    };
    let clients: Vec<&SessionRow> = sessions.iter().filter(|s| !s.system).collect();
    // The status connection itself is not in `sessions`.
    let total = clients.len() + 1;
    let max = c.i64(row, "max_conn").unwrap_or(0);
    let active = clients
        .iter()
        .filter(|s| s.state.as_deref() == Some("active"))
        .count()
        + 1;
    let idle_tx = clients
        .iter()
        .filter(|s| {
            s.state
                .as_deref()
                .is_some_and(|s| s.starts_with("idle in transaction"))
        })
        .count();
    let waiting = clients.iter().filter(|s| s.lock_wait).count();
    let hits = c.f64(row, "hits").unwrap_or(0.0);
    let reads = c.f64(row, "reads").unwrap_or(0.0);
    let mut m = vec![
        Metric::new(
            "connections",
            trs!(SERVER_STATUS_CONNECTIONS),
            total.to_string(),
        )
        .detail(tr!(SERVER_STATUS_LIMIT_MAX, max))
        .warn(max > 0 && total as f64 >= max as f64 * 0.8),
        Metric::new("active", trs!(SERVER_STATUS_RUNNING), active.to_string()),
        Metric::new(
            "idleInTx",
            trs!(SERVER_STATUS_IDLE_TRANSACTION),
            idle_tx.to_string(),
        )
        .warn(idle_tx > 0),
        Metric::new(
            "lockWaits",
            trs!(SERVER_STATUS_WAITING_LOCKS),
            waiting.to_string(),
        )
        .warn(waiting > 0),
    ];
    if hits + reads > 0.0 {
        let rate = hits / (hits + reads) * 100.0;
        m.push(
            Metric::new(
                "hitRate",
                trs!(SERVER_STATUS_CACHE_HIT_RATE),
                format!("{rate:.1}%"),
            )
            .warn(rate < 90.0),
        );
    }
    if let Some(up) = c.f64(row, "uptime") {
        m.push(Metric::new(
            "uptime",
            trs!(SERVER_STATUS_UPTIME),
            human_duration(up),
        ));
    }
    let mut counters = Vec::new();
    if let Some(x) = c.f64(row, "xacts") {
        counters.push(Counter::new("xacts", trs!(SERVER_STATUS_TRANSACTIONS_S), x));
    }
    if let Some(x) = c.f64(row, "writes") {
        counters.push(Counter::new(
            "writes",
            trs!(SERVER_STATUS_ROWS_WRITTEN_S),
            x,
        ));
    }
    (m, counters)
}

pub async fn sizes(conn: &dyn RelationalConnection) -> DbResult<Sizes> {
    let mut out = Sizes::default();
    match query(conn, DATABASES_SQL).await {
        Ok(r) => {
            let c = Cols::new(&r);
            out.databases = r
                .rows
                .iter()
                .map(|row| SizeRow {
                    name: c.text(row, "datname").unwrap_or_default(),
                    total_bytes: c.i64(row, "size"),
                    ..Default::default()
                })
                .collect();
        }
        Err(e) => out.notices.push(Notice::new(
            "sizes",
            tr!(
                SERVER_STATUS_CANT_READ_DATABASE_SIZES_MESSAGE,
                message = e.message
            ),
            trs!(SERVER_STATUS_NEEDS_CONNECT_DATABASE),
        )),
    }
    let r = query(conn, TABLES_SQL).await?;
    out.tables = parse_tables(&r);
    out.database = query(conn, "SELECT current_database()")
        .await
        .ok()
        .and_then(|r| {
            r.rows
                .first()
                .and_then(|row| Cols::new(&r).text(row, "current_database"))
        });
    Ok(out)
}

pub fn parse_tables(r: &QueryResult) -> Vec<SizeRow> {
    let c = Cols::new(r);
    let mut v: Vec<SizeRow> = r
        .rows
        .iter()
        .map(|row| SizeRow {
            schema: c.some(row, "nspname"),
            name: c.text(row, "relname").unwrap_or_default(),
            rows: c.i64(row, "est_rows"),
            data_bytes: c.i64(row, "data"),
            index_bytes: c.i64(row, "idx"),
            total_bytes: c.i64(row, "total"),
        })
        .collect();
    v.truncate(TOP_TABLES);
    v
}

pub async fn kill(conn: &dyn RelationalConnection, id: &str, mode: KillMode) -> DbResult<()> {
    let pid: i32 = id
        .parse()
        .map_err(|_| DbError::config(tr!(SERVER_STATUS_NOT_POSTGRESQL_PROCESS_ID_ID, id)))?;
    let f = match mode {
        KillMode::Query => "pg_cancel_backend",
        KillMode::Session => "pg_terminate_backend",
    };
    let r = query(conn, &format!("SELECT {f}({pid}) AS ok"))
        .await
        .map_err(|e| {
            if denied(&e) {
                DbError::query(tr!(SERVER_STATUS_NO_PERMISSION_END_PROCESS_PID, pid))
                    .with_detail(e.message)
                    .with_hint(trs!(SERVER_STATUS_CAN_END_ONLY_OWN_USERS))
                    .with_code("PERMISSION")
            } else {
                e
            }
        })?;
    let ok = r
        .rows
        .first()
        .is_some_and(|row| Cols::new(&r).bool(row, "ok"));
    if ok {
        Ok(())
    } else {
        Err(DbError::query(tr!(
            SERVER_STATUS_PROCESS_PID_NOT_FOUND_MAY,
            pid
        )))
    }
}

/// Bytes as the size column shows them (`None` → empty).
pub fn size_text(n: Option<i64>) -> String {
    n.map(|n| human_bytes(n as f64)).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server_status::test_result as result;

    const COLS: &[&str] = &[
        "pid",
        "usename",
        "datname",
        "client",
        "application_name",
        "state",
        "backend_type",
        "wait_event_type",
        "wait_event",
        "query_ms",
        "xact_ms",
        "conn_ms",
        "state_ms",
        "query",
        "blocked_by",
    ];

    #[test]
    fn sessions_states_and_waits() {
        let r = result(
            COLS,
            vec![
                vec![
                    Some("101"),
                    Some("app"),
                    Some("shop"),
                    Some("10.0.0.5:51234"),
                    Some("psql"),
                    Some("active"),
                    Some("client backend"),
                    None,
                    None,
                    Some("12500"),
                    Some("12600"),
                    Some("90000"),
                    Some("12500"),
                    Some("select pg_sleep(60)"),
                    None,
                ],
                vec![
                    Some("102"),
                    Some("app"),
                    Some("shop"),
                    Some("local"),
                    Some(""),
                    Some("idle"),
                    Some("client backend"),
                    Some("Client"),
                    Some("ClientRead"),
                    Some("5000"),
                    None,
                    Some("6000"),
                    Some("5000"),
                    Some("select 1"),
                    None,
                ],
                vec![
                    Some("103"),
                    Some("app"),
                    Some("shop"),
                    None,
                    None,
                    Some("active"),
                    Some("client backend"),
                    Some("Lock"),
                    Some("transactionid"),
                    Some("3000"),
                    Some("4000"),
                    Some("5000"),
                    Some("3000"),
                    Some("update t set a = 2 where id = 1"),
                    Some("104"),
                ],
                vec![
                    Some("104"),
                    Some("app"),
                    Some("shop"),
                    None,
                    None,
                    Some("idle in transaction"),
                    Some("client backend"),
                    Some("Client"),
                    Some("ClientRead"),
                    Some("8000"),
                    Some("9000"),
                    Some("10000"),
                    Some("7000"),
                    Some("update t set a = 1 where id = 1"),
                    None,
                ],
                vec![
                    Some("50"),
                    None,
                    None,
                    None,
                    None,
                    None,
                    Some("autovacuum launcher"),
                    Some("Activity"),
                    Some("AutoVacuumMain"),
                    None,
                    None,
                    Some("1"),
                    None,
                    Some(""),
                    None,
                ],
                vec![
                    Some("105"),
                    Some("other"),
                    Some("shop"),
                    None,
                    None,
                    Some("active"),
                    Some("client backend"),
                    None,
                    None,
                    Some("10"),
                    None,
                    None,
                    None,
                    Some("<insufficient privilege>"),
                    None,
                ],
            ],
        );
        let (rows, hidden) = parse_sessions(&r);
        assert_eq!(hidden, 1);
        assert_eq!(rows[0].running_ms, Some(12500.0));
        assert_eq!(rows[0].client.as_deref(), Some("10.0.0.5:51234"));
        assert!(!rows[0].idle);
        assert!(rows[1].idle && rows[1].running_ms.is_none());
        assert_eq!(rows[1].idle_ms, Some(5000.0));
        assert_eq!(rows[1].app, None);
        assert!(rows[2].lock_wait);
        assert_eq!(rows[2].blocked_by, ["104"]);
        assert_eq!(rows[2].wait.as_deref(), Some("Lock: transactionid"));
        assert!(!rows[3].idle, "idle in transaction is worth seeing");
        assert!(rows[4].system && rows[4].idle);
        assert_eq!(rows[4].state.as_deref(), Some("autovacuum launcher"));
        assert_eq!(rows[5].query, None);

        let locks = result(
            &["pid", "locktype", "mode", "rel", "xid"],
            vec![vec![
                Some("103"),
                Some("transactionid"),
                Some("ShareLock"),
                None,
                Some("777"),
            ]],
        );
        let edges = lock_waits(&rows, &locks);
        assert_eq!(
            edges,
            vec![LockWait {
                waiting: "103".into(),
                blocking: "104".into(),
                lock: Some("transactionid ShareLock".into()),
                object: Some("事务 777".into())
            }]
        );

        let m = result(
            &["max_conn", "uptime", "xacts", "hits", "reads", "writes"],
            vec![vec![
                Some("100"),
                Some("90061"),
                Some("12345"),
                Some("990"),
                Some("10"),
                Some("7"),
            ]],
        );
        let (metrics, counters) = metrics(&m, &rows);
        let get = |k: &str| metrics.iter().find(|m| m.key == k).unwrap();
        assert_eq!(
            get("connections").value,
            "6",
            "five clients plus the status connection"
        );
        assert_eq!(get("active").value, "4");
        assert_eq!(get("idleInTx").value, "1");
        assert!(get("idleInTx").warn);
        assert_eq!(get("lockWaits").value, "1");
        assert_eq!(get("hitRate").value, "99.0%");
        assert_eq!(get("uptime").value, "1 天 1 小时");
        assert_eq!(counters[0], Counter::new("xacts", "事务 / 秒", 12345.0));
    }

    #[test]
    fn table_sizes() {
        let r = result(
            &["nspname", "relname", "est_rows", "data", "idx", "total"],
            vec![
                vec![
                    Some("public"),
                    Some("orders"),
                    Some("5000"),
                    Some("409600"),
                    Some("114688"),
                    Some("524288"),
                ],
                vec![
                    Some("public"),
                    Some("fresh"),
                    None,
                    Some("0"),
                    Some("8192"),
                    Some("8192"),
                ],
            ],
        );
        let t = parse_tables(&r);
        assert_eq!(t[0].schema.as_deref(), Some("public"));
        assert_eq!(t[0].total_bytes, Some(524_288));
        assert_eq!(t[1].rows, None);
        assert_eq!(size_text(t[0].total_bytes), "512 KB");
    }
}
