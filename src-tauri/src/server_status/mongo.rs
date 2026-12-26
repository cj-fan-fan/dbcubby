//! MongoDB: `currentOp`, a summary of `serverStatus`, database and collection sizes, `killOp`.

use std::time::Duration;

use futures_util::{StreamExt, TryStreamExt};
use mongodb::bson::{doc, Bson, Document};
use mongodb::Client;

use super::{
    clip, denied, human_bytes, human_duration, Counter, Metric, Notice, Own, OwnRole, SessionRow,
    SizeRow, Sizes, Snapshot, TOP_TABLES,
};
use crate::drivers::mongodb::{app_name, doc_text, map_err};
use crate::drivers::AnyConnection;
use crate::error::{DbError, DbResult};

const TIMEOUT: Duration = Duration::from_secs(10);
/// Collections whose sizes are read (each is one `$collStats`).
const MAX_COLLECTIONS: usize = 300;

fn inprog_hint() -> &'static str {
    trs!(SERVER_STATUS_SEE_ALL_USERS_OPERATIONS_NEED)
}

fn client(conn: &AnyConnection) -> DbResult<Client> {
    conn.document()?
        .mongo_client()
        .ok_or_else(|| DbError::unsupported(trs!(SERVER_STATUS_NOT_MONGODB_CONNECTION)))
}

async fn run(client: &Client, db: &str, cmd: Document) -> DbResult<Document> {
    tokio::time::timeout(TIMEOUT, client.database(db).run_command(cmd))
        .await
        .map_err(|_| DbError::query(trs!(SERVER_STATUS_SERVER_DIDNT_RESPOND_WITHIN_10_SECONDS)))?
        .map_err(map_err)
}

pub async fn snapshot(conn: &AnyConnection) -> DbResult<Snapshot> {
    let client = client(conn)?;
    let mut snap = Snapshot::default();
    let ops = match run(&client, "admin", doc! { "currentOp": 1 }).await {
        Ok(d) => d,
        Err(e) if denied(&e) => {
            snap.notices.push(Notice::new(
                "sessions",
                trs!(SERVER_STATUS_ONLY_OWN_OPERATIONS_VISIBLE),
                inprog_hint(),
            ));
            run(&client, "admin", doc! { "currentOp": 1, "$ownOps": true }).await?
        }
        Err(e) => return Err(e),
    };
    snap.sessions = parse_ops(&ops);
    match run(
        &client,
        "admin",
        // Not `metrics: 0`: MongoDB 8 then leaves out `mem` too (68 KB instead of 25 KB, still < 1 ms).
        doc! { "serverStatus": 1, "repl": 0, "locks": 0, "wiredTiger": 0, "tcmalloc": 0, "transportSecurity": 0, "opLatencies": 0, "storageEngine": 0 },
    )
    .await
    {
        Ok(d) => {
            let (m, c) = server_metrics(&d, &snap.sessions);
            snap.metrics = m;
            snap.counters = c;
        }
        Err(e) => snap.notices.push(Notice::new(
            "metrics",
            tr!(SERVER_STATUS_CANT_READ_SERVERSTATUS_MESSAGE, message = e.message),
            trs!(SERVER_STATUS_NEEDS_SERVERSTATUS_PRIVILEGE_BUILT_ROLE),
        )),
    }
    if snap.sessions.iter().any(|s| s.lock_wait) {
        snap.notices.push(Notice::new(
            "locks",
            trs!(SERVER_STATUS_MONGODB_REPORTS_ONLY_WHICH_OPERATIONS),
            trs!(SERVER_STATUS_OPERATIONS_WAITING_LOCKS_MARKED_SESSION),
        ));
    }
    Ok(snap)
}

fn num(b: Option<&Bson>) -> Option<f64> {
    match b? {
        Bson::Int32(i) => Some(f64::from(*i)),
        Bson::Int64(i) => Some(*i as f64),
        Bson::Double(d) => Some(*d),
        Bson::Decimal128(d) => d.to_string().parse().ok(),
        _ => None,
    }
}

fn text(b: Option<&Bson>) -> Option<String> {
    match b? {
        Bson::String(s) if !s.is_empty() => Some(s.clone()),
        Bson::Int32(i) => Some(i.to_string()),
        Bson::Int64(i) => Some(i.to_string()),
        _ => None,
    }
}

/// `inprog` of `currentOp`, without the `currentOp` command itself.
pub fn parse_ops(d: &Document) -> Vec<SessionRow> {
    let Ok(list) = d.get_array("inprog") else {
        return Vec::new();
    };
    list.iter()
        .filter_map(|b| b.as_document())
        .filter(|op| {
            !op.get_document("command")
                .is_ok_and(|c| c.contains_key("currentOp"))
        })
        .filter(|op| op.get("opid").is_some())
        .map(|op| {
            // A driver's topology monitor parks an awaitable `hello` on the server for up to
            // `maxAwaitTimeMS`: "active", but it is waiting, not working.
            let parked = op.get_document("command").is_ok_and(|c| {
                ["hello", "isMaster", "ismaster"]
                    .iter()
                    .any(|k| c.contains_key(*k))
                    && c.contains_key("maxAwaitTimeMS")
            });
            let active = op.get_bool("active").unwrap_or(false) && !parked;
            let micros = num(op.get("microsecs_running"))
                .or_else(|| num(op.get("secs_running")).map(|s| s * 1e6));
            let desc = text(op.get("desc"));
            let client = text(op.get("client")).or_else(|| text(op.get("client_s")));
            let system =
                client.is_none() && !desc.as_deref().is_some_and(|d| d.starts_with("conn"));
            let ns = text(op.get("ns"));
            let user = op
                .get_array("effectiveUsers")
                .ok()
                .and_then(|u| u.first())
                .and_then(|u| u.as_document())
                .and_then(|u| {
                    Some(format!(
                        "{}@{}",
                        u.get_str("user").ok()?,
                        u.get_str("db").ok()?
                    ))
                });
            let waiting = op.get_bool("waitingForLock").unwrap_or(false);
            // Without the driver's session / routing fields, it can be run again as it is.
            let command = op.get_document("command").ok().map(|c| {
                let mut c = c.clone();
                for k in [
                    "lsid",
                    "$db",
                    "$clusterTime",
                    "$readPreference",
                    "txnNumber",
                    "$audit",
                    "$client",
                    "apiVersion",
                ] {
                    c.remove(k);
                }
                clip(doc_text(&c))
            });
            SessionRow {
                id: text(op.get("opid")).unwrap_or_default(),
                connection: num(op.get("connectionId"))
                    .map(|n| format!("{n:.0}"))
                    .or(desc.clone()),
                user,
                database: ns
                    .as_deref()
                    .map(|n| n.split('.').next().unwrap_or(n).to_owned())
                    .filter(|d| !d.is_empty()),
                client,
                app: text(op.get("appName")),
                state: Some(if active { "active" } else { "idle" }.to_owned()),
                idle: !active,
                wait: waiting.then(|| trs!(SERVER_STATUS_WAITING_LOCK).to_owned()),
                lock_wait: waiting,
                running_ms: if active {
                    micros.map(|m| m / 1000.0)
                } else {
                    None
                },
                query: command,
                command: text(op.get("op")).map(|o| match &ns {
                    Some(ns) if !ns.is_empty() => format!("{o} {ns}"),
                    _ => o,
                }),
                system,
                ..Default::default()
            }
        })
        .collect()
}

/// Operations from this process's clients (`appName`). Their connection is not known, so they
/// can be seen but not ended here (the tab's 停止 does that).
pub fn mark_own_with(rows: &mut [SessionRow], name: &str) {
    for r in rows {
        if r.app.as_deref() == Some(name) {
            r.own = Some(Own {
                role: OwnRole::App,
                session_id: None,
            });
        }
    }
}

pub fn mark_own(rows: &mut [SessionRow]) {
    mark_own_with(rows, app_name());
}

pub fn server_metrics(d: &Document, sessions: &[SessionRow]) -> (Vec<Metric>, Vec<Counter>) {
    let mut m = Vec::new();
    if let Ok(c) = d.get_document("connections") {
        let cur = num(c.get("current")).unwrap_or(0.0);
        let avail = num(c.get("available")).unwrap_or(0.0);
        m.push(
            Metric::new(
                "connections",
                trs!(SERVER_STATUS_CONNECTIONS),
                format!("{cur:.0}"),
            )
            .detail(tr!(
                SERVER_STATUS_AVAIL_MORE_AVAILABLE,
                avail = format!("{:.0}", avail)
            ))
            .warn(avail > 0.0 && cur / (cur + avail) >= 0.8),
        );
    }
    let active = sessions.iter().filter(|s| !s.idle && !s.system).count();
    m.push(Metric::new(
        "active",
        trs!(SERVER_STATUS_RUNNING_OPERATIONS),
        active.to_string(),
    ));
    let waiting = sessions.iter().filter(|s| s.lock_wait).count();
    m.push(
        Metric::new(
            "lockWaits",
            trs!(SERVER_STATUS_WAITING_LOCKS),
            waiting.to_string(),
        )
        .warn(waiting > 0),
    );
    if let Ok(mem) = d.get_document("mem") {
        if let Some(res) = num(mem.get("resident")) {
            let mut x = Metric::new(
                "memory",
                trs!(SERVER_STATUS_MEMORY_RESIDENT),
                human_bytes(res * 1024.0 * 1024.0),
            );
            if let Some(v) = num(mem.get("virtual")) {
                x = x.detail(tr!(
                    SERVER_STATUS_VIRTUAL_SIZE,
                    size = human_bytes(v * 1024.0 * 1024.0)
                ));
            }
            m.push(x);
        }
    }
    if let Some(up) = num(d.get("uptime")) {
        m.push(Metric::new(
            "uptime",
            trs!(SERVER_STATUS_UPTIME),
            human_duration(up),
        ));
    }
    let mut counters = Vec::new();
    if let Ok(ops) = d.get_document("opcounters") {
        let total: f64 = ["insert", "query", "update", "delete", "getmore", "command"]
            .iter()
            .filter_map(|k| num(ops.get(*k)))
            .sum();
        counters.push(Counter::new("ops", trs!(SERVER_STATUS_OPERATIONS_S), total));
        for (k, label) in [
            ("query", trs!(SERVER_STATUS_QUERIES_S)),
            ("insert", trs!(SERVER_STATUS_INSERTS_S)),
            ("update", trs!(SERVER_STATUS_UPDATES_S)),
        ] {
            if let Some(v) = num(ops.get(k)) {
                counters.push(Counter::new(k, label, v));
            }
        }
    }
    (m, counters)
}

pub async fn sizes(conn: &AnyConnection, database: Option<&str>) -> DbResult<Sizes> {
    let client = client(conn)?;
    let mut out = Sizes::default();
    match run(
        &client,
        "admin",
        doc! { "listDatabases": 1, "nameOnly": false },
    )
    .await
    {
        Ok(d) => out.databases = parse_databases(&d),
        Err(e) => out.notices.push(Notice::new(
            "sizes",
            tr!(
                SERVER_STATUS_CANT_READ_DATABASE_LIST_MESSAGE,
                message = e.message
            ),
            trs!(SERVER_STATUS_NEEDS_LISTDATABASES_PRIVILEGE),
        )),
    }
    let db = database
        .filter(|d| !d.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            out.databases
                .iter()
                .find(|d| !crate::drivers::mongodb::SYSTEM_DATABASES.contains(&d.name.as_str()))
                .map(|d| d.name.clone())
        });
    let Some(db) = db else {
        return Ok(out);
    };
    let database = client.database(&db);
    let names = tokio::time::timeout(
        TIMEOUT,
        database
            .list_collection_names()
            .filter(doc! { "type": "collection" }),
    )
    .await
    .map_err(|_| DbError::query(trs!(SERVER_STATUS_SERVER_DIDNT_RESPOND_WITHIN_10_SECONDS)))?
    .map_err(map_err)?;
    let stats: Vec<Option<SizeRow>> =
        futures_util::stream::iter(names.into_iter().take(MAX_COLLECTIONS))
            .map(|name| {
                let coll = database.collection::<Document>(&name);
                async move {
                    let pipeline = vec![doc! { "$collStats": { "storageStats": {} } }];
                    let docs: Vec<Document> = tokio::time::timeout(TIMEOUT, async {
                        coll.aggregate(pipeline).await?.try_collect().await
                    })
                    .await
                    .ok()?
                    .ok()?;
                    docs.first().map(|d| coll_size(&name, d))
                }
            })
            .buffer_unordered(8)
            .collect()
            .await;
    let mut tables: Vec<SizeRow> = stats.into_iter().flatten().collect();
    tables.sort_by(|a, b| {
        b.total_bytes
            .cmp(&a.total_bytes)
            .then_with(|| a.name.cmp(&b.name))
    });
    tables.truncate(TOP_TABLES);
    out.tables = tables;
    out.database = Some(db);
    Ok(out)
}

pub fn parse_databases(d: &Document) -> Vec<SizeRow> {
    let mut v: Vec<SizeRow> = d
        .get_array("databases")
        .map(|a| {
            a.iter()
                .filter_map(|b| b.as_document())
                .map(|db| SizeRow {
                    name: db.get_str("name").unwrap_or_default().to_owned(),
                    total_bytes: num(db.get("sizeOnDisk")).map(|n| n as i64),
                    ..Default::default()
                })
                .collect()
        })
        .unwrap_or_default();
    v.sort_by(|a, b| {
        b.total_bytes
            .cmp(&a.total_bytes)
            .then_with(|| a.name.cmp(&b.name))
    });
    v
}

/// One `$collStats` result.
pub fn coll_size(name: &str, d: &Document) -> SizeRow {
    let s = d.get_document("storageStats").ok();
    let get = |k: &str| s.and_then(|s| num(s.get(k))).map(|n| n as i64);
    let data = get("storageSize");
    let index = get("totalIndexSize");
    SizeRow {
        schema: None,
        name: name.to_owned(),
        rows: get("count"),
        data_bytes: data,
        index_bytes: index,
        total_bytes: get("totalSize").or(match (data, index) {
            (Some(a), Some(b)) => Some(a + b),
            (a, b) => a.or(b),
        }),
    }
}

pub async fn kill(conn: &AnyConnection, id: &str) -> DbResult<()> {
    let client = client(conn)?;
    let op = match id.parse::<i64>() {
        Ok(n) => match i32::try_from(n) {
            Ok(n) => Bson::Int32(n),
            Err(_) => Bson::Int64(n),
        },
        // Sharded clusters: "shard0000:12345".
        Err(_) => Bson::String(id.to_owned()),
    };
    run(&client, "admin", doc! { "killOp": 1, "op": op })
        .await
        .map(|_| ())
        .map_err(|e| {
            if denied(&e) {
                DbError::query(tr!(SERVER_STATUS_NO_PERMISSION_KILL_OPERATION_ID, id))
                    .with_detail(e.message)
                    .with_hint(trs!(SERVER_STATUS_CAN_KILL_ONLY_OWN_OPERATIONS))
                    .with_code("PERMISSION")
            } else {
                e
            }
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn current_op_rows() {
        let d = doc! {
            "inprog": [
                { "opid": 12345, "active": true, "secs_running": 12_i64, "microsecs_running": 12_500_000_i64, "op": "command", "ns": "shop.orders",
                  "command": { "aggregate": "orders", "pipeline": [{ "$match": { "$where": "sleep(100)" } }], "lsid": { "id": 1 }, "$db": "shop" },
                  "client": "10.0.0.3:50000", "appName": "mongosh 2.3", "connectionId": 77, "desc": "conn77",
                  "effectiveUsers": [{ "user": "app", "db": "admin" }], "waitingForLock": false },
                { "opid": 2, "active": true, "op": "command", "ns": "admin.$cmd", "command": { "currentOp": 1 }, "client": "127.0.0.1:1", "desc": "conn5" },
                { "opid": 3, "active": true, "op": "none", "desc": "TTLMonitor", "microsecs_running": 5_i64 },
                { "opid": 4, "active": false, "op": "none", "desc": "conn9", "client": "10.0.0.4:1", "appName": "DBCubby abcd", "waitingForLock": true },
                { "active": true, "desc": "no opid" },
                { "opid": 5, "active": true, "op": "command", "ns": "admin.$cmd", "command": { "hello": 1, "topologyVersion": {}, "maxAwaitTimeMS": 10000 },
                  "client": "10.0.0.5:1", "desc": "conn12", "microsecs_running": 3_000_000_i64 }
            ],
            "ok": 1.0
        };
        let mut rows = parse_ops(&d);
        assert_eq!(
            rows.len(),
            4,
            "currentOp itself and ops without an id are left out"
        );
        assert!(
            rows[3].idle && rows[3].running_ms.is_none(),
            "a monitor's awaitable hello is waiting, not working"
        );
        assert_eq!(rows[0].id, "12345");
        assert_eq!(rows[0].running_ms, Some(12_500.0));
        assert_eq!(rows[0].database.as_deref(), Some("shop"));
        assert_eq!(rows[0].user.as_deref(), Some("app@admin"));
        assert_eq!(rows[0].connection.as_deref(), Some("77"));
        assert_eq!(rows[0].command.as_deref(), Some("command shop.orders"));
        assert!(rows[0].query.as_deref().unwrap().contains("sleep(100)"));
        assert!(!rows[0].query.as_deref().unwrap().contains("lsid"));
        assert!(!rows[0].query.as_deref().unwrap().contains("$db"));
        assert!(rows[1].system);
        assert!(rows[2].idle && rows[2].lock_wait);
        mark_own_with(&mut rows, "DBCubby abcd");
        assert_eq!(rows[2].own.as_ref().unwrap().role, OwnRole::App);
        assert!(rows[0].own.is_none());
        // Versions up to 1.15.0 ("DB Client 3fa9") and this one, on the same server: each
        // process knows only the name it gave itself.
        assert!(app_name().starts_with("DBCubby "));
        let mut old = rows.clone();
        old.iter_mut().for_each(|r| r.own = None);
        old[2].app = Some(app_name().replace("DBCubby", "DB Client"));
        mark_own(&mut old);
        assert!(old.iter().all(|r| r.own.is_none()));
        old[2].app = Some(app_name().to_owned());
        mark_own(&mut old);
        assert!(old[2].own.is_some());
    }

    #[test]
    fn server_status_summary() {
        let d = doc! {
            "uptime": 3700.0, "connections": { "current": 9, "available": 1 },
            "mem": { "resident": 120, "virtual": 2048 },
            "opcounters": { "insert": 10_i64, "query": 20_i64, "update": 5_i64, "delete": 1_i64, "getmore": 0_i64, "command": 100_i64 }
        };
        let (m, c) = server_metrics(&d, &[]);
        let get = |k: &str| m.iter().find(|m| m.key == k).unwrap();
        assert!(get("connections").warn);
        assert_eq!(get("memory").value, "120 MB");
        assert_eq!(get("memory").detail.as_deref(), Some("虚拟 2.0 GB"));
        assert_eq!(get("uptime").value, "1 小时 1 分");
        assert_eq!(c[0].value, 136.0);
    }

    #[test]
    fn database_and_collection_sizes() {
        let d = doc! { "databases": [{ "name": "a", "sizeOnDisk": 100_i64 }, { "name": "b", "sizeOnDisk": 300.0 }] };
        let dbs = parse_databases(&d);
        assert_eq!(dbs[0].name, "b");
        let s = coll_size(
            "orders",
            &doc! { "storageStats": { "count": 5000, "storageSize": 4096_i64, "totalIndexSize": 1024, "totalSize": 5120 } },
        );
        assert_eq!(
            (s.rows, s.data_bytes, s.index_bytes, s.total_bytes),
            (Some(5000), Some(4096), Some(1024), Some(5120))
        );
    }
}
