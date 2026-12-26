//! MongoDB integration test.
//!
//! Runs only when `TEST_MONGO_URL` is set, e.g.
//!
//! ```sh
//! docker compose up -d mongodb
//! TEST_MONGO_URL='mongodb://dbclient:dbclient@localhost:27017/?authSource=admin' cargo test --test mongodb
//! ```
//!
//! Works in a throw-away database `dbclient_test_<random>` that is dropped at the end (also
//! when an assertion fails).
// Tests start their own tasks and threads, outside any agent call (no language scope to keep).
#![allow(clippy::disallowed_methods)]

#[path = "common/picky.rs"]
mod picky;

use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::time::{Duration, Instant};

use db_client_lib::drivers::document::{CollectionKind, DocResult, DocResultKind, FindRequest};
use db_client_lib::drivers::mongodb::split_uri_password;
use db_client_lib::drivers::{
    driver_for, AnyConnection, ConnectParams, DbKind, DocumentConnection,
};
use db_client_lib::error::ErrorKind;
use db_client_lib::store::config::{ConnectionConfig, Environment, SslMode};
use futures_util::FutureExt;
use picky::Picky;
use serde_json::Value as Json;

fn base_config() -> ConnectionConfig {
    ConnectionConfig {
        id: String::new(),
        name: "mongo test".into(),
        kind: DbKind::Mongodb,
        color: None,
        environment: Environment::Test,
        host: None,
        port: None,
        user: None,
        database: None,
        ssl_mode: Some(SslMode::Disable),
        save_password: false,
        show_system_databases: false,
        file_path: None,
        uri: None,
        auth_source: None,
        key_separator: None,
        ssh: None,
        tls: None,
        connect_timeout_secs: None,
        manual_commit: None,
        transaction_pool: None,
        redis: None,
    }
}

/// Profile in connection-string form from `TEST_MONGO_URL` (password split out, as the app
/// does on save); `None` skips the test.
fn config_from_env() -> Option<(ConnectionConfig, Option<String>)> {
    let url = std::env::var("TEST_MONGO_URL")
        .ok()
        .filter(|u| !u.is_empty())?;
    let (uri, password) = split_uri_password(&url);
    let mut cfg = base_config();
    cfg.uri = Some(uri);
    Some((cfg, password))
}

async fn connect(cfg: &ConnectionConfig, password: Option<&str>) -> Arc<dyn DocumentConnection> {
    match driver_for(DbKind::Mongodb)
        .connect(ConnectParams {
            config: cfg,
            password,
            database: None,
            endpoint: None,
            tls_passphrase: None,
            found_rows: false,
            sentinel_password: None,
        })
        .await
        .expect("connect")
    {
        AnyConnection::Document(c) => c,
        _ => panic!("not a document connection"),
    }
}

fn parse(text: &str) -> Json {
    serde_json::from_str(text).unwrap_or_else(|e| panic!("{e}: {text}"))
}

#[tokio::test]
async fn unreachable_server_gives_readable_connection_error() {
    let mut cfg = base_config();
    cfg.uri = Some("mongodb://127.0.0.1:1/?serverSelectionTimeoutMS=300".into());
    let err = driver_for(DbKind::Mongodb)
        .test_connection(ConnectParams {
            config: &cfg,
            password: None,
            database: None,
            endpoint: None,
            tls_passphrase: None,
            found_rows: false,
            sentinel_password: None,
        })
        .await
        .expect_err("port 1 should refuse");
    assert_eq!(err.kind, ErrorKind::Connection);
    assert!(err.message.contains("127.0.0.1:1"), "{}", err.message);
    assert!(err.detail.is_some());
}

#[tokio::test]
async fn wrong_password_is_a_connection_error() {
    let Some((cfg, _)) = config_from_env() else {
        return;
    };
    let err = driver_for(DbKind::Mongodb)
        .test_connection(ConnectParams {
            config: &cfg,
            password: Some("definitely wrong"),
            database: None,
            endpoint: None,
            tls_passphrase: None,
            found_rows: false,
            sentinel_password: None,
        })
        .await
        .expect_err("bad password");
    assert_eq!(err.kind, ErrorKind::Connection, "{err:?}");
}

/// The host / port / user / authSource form reaches the same server.
#[tokio::test]
async fn host_form_connects() {
    let Some((cfg, password)) = config_from_env() else {
        return;
    };
    let opts = mongodb::options::ClientOptions::parse(cfg.uri.as_deref().unwrap())
        .await
        .unwrap();
    let mut host_cfg = base_config();
    if let Some(mongodb::options::ServerAddress::Tcp { host, port }) = opts.hosts.first() {
        host_cfg.host = Some(host.clone());
        host_cfg.port = *port;
    }
    if let Some(c) = &opts.credential {
        host_cfg.user = c.username.clone();
        host_cfg.auth_source = c.source.clone();
    }
    let conn = connect(&host_cfg, password.as_deref()).await;
    assert!(conn.server_version().await.unwrap().starts_with("MongoDB "));
    assert!(conn
        .list_databases()
        .await
        .unwrap()
        .contains(&"admin".to_owned()));
    conn.close().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn mongodb_end_to_end() {
    let Some((cfg, password)) = config_from_env() else {
        return;
    };
    let conn = connect(&cfg, password.as_deref()).await;
    let db = format!(
        "dbclient_test_{}",
        &uuid::Uuid::new_v4().simple().to_string()[..8]
    );
    let result = AssertUnwindSafe(scenario(conn.clone(), &db))
        .catch_unwind()
        .await;
    let dropped = conn
        .execute(&db, "db.dropDatabase()", 10)
        .await
        .expect("drop test database");
    assert_eq!(dropped.kind, DocResultKind::Message);
    assert!(
        !conn.list_databases().await.unwrap().contains(&db),
        "test database left behind"
    );
    conn.close().await.unwrap();
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}

async fn run(conn: &Arc<dyn DocumentConnection>, db: &str, stmt: &str) -> DocResult {
    conn.execute(db, stmt, 100)
        .await
        .unwrap_or_else(|e| panic!("{stmt}: {e:?}"))
}

async fn scenario(conn: Arc<dyn DocumentConnection>, db: &str) {
    // --- Shell statements: every BSON type the UI cares about ---
    let r = run(
        &conn,
        db,
        r#"db.items.insertMany([
            {_id: ObjectId("64b7f0c2a1b2c3d4e5f60718"), name: 'Ann', at: ISODate("2024-05-01T08:30:00Z"),
             price: NumberDecimal("19.99"), big: NumberLong("9007199254740993"), small: 7, ratio: 10.0,
             bin: BinData(0, "AQID"), tags: ["a", "b"], address: {city: "Paris", geo: [2.35, 48.85]}, gone: null},
            {name: "Bob", n: 2}
        ])"#,
    )
    .await;
    assert_eq!(r.kind, DocResultKind::Write);
    assert_eq!(r.message.as_deref(), Some("插入 2 份文档"));
    let r = run(&conn, db, "db.items.findOne({name: 'Ann'})").await;
    let ann = parse(&r.docs[0]);
    assert_eq!(ann["_id"]["$oid"], "64b7f0c2a1b2c3d4e5f60718");
    assert_eq!(ann["at"]["$date"], "2024-05-01T08:30:00Z");
    assert_eq!(ann["price"]["$numberDecimal"], "19.99");
    assert_eq!(ann["big"]["$numberLong"], "9007199254740993");
    assert_eq!(ann["small"], 7);
    assert!(
        r.docs[0].contains(r#""ratio":10.0"#),
        "double stays a double: {}",
        r.docs[0]
    );
    assert_eq!(ann["bin"]["$binary"]["base64"], "AQID");
    assert_eq!(ann["address"]["city"], "Paris");
    assert!(ann["gone"].is_null());
    // Field order as stored.
    let keys: Vec<&String> = ann.as_object().unwrap().keys().collect();
    assert_eq!(keys[..3], ["_id", "name", "at"]);

    // Paging through a cursor.
    let docs: Vec<String> = (0..250)
        .map(|i| format!("{{i: {i}, even: {}}}", i % 2 == 0))
        .collect();
    run(
        &conn,
        db,
        &format!("db.many.insertMany([{}])", docs.join(",")),
    )
    .await;
    let first = run(&conn, db, "db.many.find({}, {_id: 0}).sort({i: 1})").await;
    assert_eq!((first.docs.len(), first.has_more), (100, true));
    assert_eq!(parse(&first.docs[0])["i"], 0);
    let second = conn.fetch_more(100).await.unwrap();
    assert_eq!((second.docs.len(), second.has_more), (100, true));
    assert_eq!(parse(&second.docs[0])["i"], 100);
    let last = conn.fetch_more(100).await.unwrap();
    assert_eq!((last.docs.len(), last.has_more), (50, false));
    assert!(conn.fetch_more(100).await.is_err(), "nothing left to read");

    let r = run(
        &conn,
        db,
        "db.many.find({even: true}).sort({i: -1}).skip(1).limit(3)",
    )
    .await;
    let is: Vec<i64> = r
        .docs
        .iter()
        .map(|d| parse(d)["i"].as_i64().unwrap())
        .collect();
    assert_eq!((is, r.has_more), (vec![246, 244, 242], false));
    let r = run(&conn, db, "db.many.find({i: {$gte: 200}}).count()").await;
    assert_eq!((r.kind, r.docs[0].as_str()), (DocResultKind::Value, "50"));
    let r = run(&conn, db, "db.many.countDocuments({even: false})").await;
    assert_eq!(r.docs[0], "125");
    let r = run(&conn, db, "db.many.estimatedDocumentCount()").await;
    assert_eq!(r.docs[0], "250");
    let r = run(&conn, db, "db.items.distinct('name')").await;
    assert_eq!(parse(&r.docs[0]), serde_json::json!(["Ann", "Bob"]));
    let r = run(
        &conn,
        db,
        "db.many.aggregate([{$group: {_id: '$even', n: {$sum: 1}, top: {$max: '$i'}}}, {$sort: {_id: 1}}])",
    )
    .await;
    assert_eq!(r.docs.len(), 2);
    assert_eq!(parse(&r.docs[1])["top"], 248);
    let r = run(&conn, db, "db.many.find({}).explain()").await;
    assert_eq!(r.kind, DocResultKind::Value);
    assert!(r.docs[0].contains("queryPlanner"));

    // Writes.
    let r = run(
        &conn,
        db,
        "db.items.updateOne({name: 'Bob'}, {$set: {n: NumberLong(3)}, $push: {tags: 'x'}})",
    )
    .await;
    assert_eq!(r.message.as_deref(), Some("匹配 1 条，修改 1 条"));
    let r = run(
        &conn,
        db,
        "db.many.updateMany({i: {$lt: 10}}, [{$set: {small: true}}])",
    )
    .await;
    assert_eq!(parse(&r.docs[0])["modifiedCount"]["$numberLong"], "10");
    let r = run(
        &conn,
        db,
        "db.items.updateOne({name: 'Cy'}, {$set: {n: 1}}, {upsert: true})",
    )
    .await;
    assert!(parse(&r.docs[0])["upsertedId"]["$oid"].is_string());
    let r = run(
        &conn,
        db,
        "db.items.replaceOne({name: 'Cy'}, {name: 'Cy', replaced: true})",
    )
    .await;
    assert_eq!(r.message.as_deref(), Some("匹配 1 条，修改 1 条"));
    let r = run(&conn, db, "db.many.deleteMany({i: {$gte: 240}})").await;
    assert_eq!(r.message.as_deref(), Some("删除 10 份文档"));
    let r = run(&conn, db, "db.items.deleteOne({name: 'Cy'})").await;
    assert_eq!(r.message.as_deref(), Some("删除 1 份文档"));
    let r = run(&conn, db, "db.many.createIndex({i: -1}, {name: 'by_i'})").await;
    assert_eq!(r.message.as_deref(), Some("已创建索引 by_i"));
    let r = run(&conn, db, "db.many.getIndexes()").await;
    assert_eq!(r.docs.len(), 2);

    // Server errors keep their code; parse errors point into the statement.
    let err = conn
        .execute(
            db,
            r#"db.items.insertOne({_id: ObjectId("64b7f0c2a1b2c3d4e5f60718")})"#,
            10,
        )
        .await
        .expect_err("duplicate key");
    assert_eq!(err.kind, ErrorKind::Query);
    assert!(
        err.code.as_deref().unwrap_or("").starts_with("11000"),
        "{err:?}"
    );
    let err = conn
        .execute(db, "db.items.find({name: })", 10)
        .await
        .expect_err("parse");
    assert_eq!(err.position, Some(22));
    let err = conn
        .execute(db, "db.items.frobnicate()", 10)
        .await
        .expect_err("unknown method");
    assert_eq!(err.kind, ErrorKind::Unsupported);

    // `use` and `show`.
    let r = run(&conn, db, "use other").await;
    assert_eq!(r.database.as_deref(), Some("other"));
    run(
        &conn,
        db,
        "db.runCommand({create: 'item_names', viewOn: 'items', pipeline: [{$project: {name: 1}}]})",
    )
    .await;
    let r = run(&conn, db, "show collections").await;
    let names: Vec<String> = r
        .docs
        .iter()
        .map(|d| parse(d)["name"].as_str().unwrap().to_owned())
        .collect();
    assert!(
        names.contains(&"item_names".to_owned()) && names.contains(&"many".to_owned()),
        "{names:?}"
    );

    // --- Tree: collections and views with counts ---
    let list = conn.list_collections(db, true).await.unwrap();
    let many = list.iter().find(|c| c.name == "many").unwrap();
    assert_eq!(
        (many.kind, many.count),
        (CollectionKind::Collection, Some(240))
    );
    let view = list.iter().find(|c| c.name == "item_names").unwrap();
    assert_eq!((view.kind, view.count), (CollectionKind::View, None));
    assert_eq!(
        list.last().unwrap().kind,
        CollectionKind::View,
        "views after collections"
    );

    // --- Collection page: filter / sort / projection in shell syntax ---
    let page = conn
        .find(&FindRequest {
            database: db.into(),
            collection: "many".into(),
            filter: Some("{even: true, i: {$lt: NumberLong(20)}}".into()),
            sort: Some("{i: -1}".into()),
            projection: Some("{_id: 0, i: 1}".into()),
            skip: 2,
            limit: 3,
        })
        .await
        .unwrap();
    assert_eq!(page.docs, vec![r#"{"i":14}"#, r#"{"i":12}"#, r#"{"i":10}"#]);
    assert!(page.has_more);
    assert_eq!(
        conn.count(db, "many", Some("{even: true}")).await.unwrap(),
        120
    );
    assert_eq!(conn.count(db, "many", None).await.unwrap(), 240);
    assert_eq!(
        conn.count(db, "item_names", None).await.unwrap(),
        2,
        "views count too"
    );
    let err = conn
        .find(&FindRequest {
            database: db.into(),
            collection: "many".into(),
            filter: Some("{i: }".into()),
            limit: 10,
            ..Default::default()
        })
        .await
        .expect_err("bad filter");
    assert_eq!(err.position, Some(5));

    // --- Edit a document in its Extended JSON text and replace it by _id ---
    let page = conn
        .find(&FindRequest {
            database: db.into(),
            collection: "items".into(),
            filter: Some(r#"{name: "Ann"}"#.into()),
            limit: 1,
            ..Default::default()
        })
        .await
        .unwrap();
    let text = page.docs[0].replace(r#""name":"Ann""#, r#""name":"Ann B.""#);
    let id = r#"{"$oid":"64b7f0c2a1b2c3d4e5f60718"}"#;
    assert_eq!(conn.replace(db, "items", id, &text).await.unwrap(), 1);
    let r = run(&conn, db, r#"db.items.aggregate([{$match: {name: "Ann B."}}, {$project: {t: {$map: {input: {$objectToArray: "$$ROOT"}, in: {k: "$$this.k", t: {$type: "$$this.v"}}}}}}])"#).await;
    let types: std::collections::HashMap<String, String> = parse(&r.docs[0])["t"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| {
            (
                e["k"].as_str().unwrap().to_owned(),
                e["t"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    assert_eq!(types["_id"], "objectId");
    assert_eq!(types["at"], "date");
    assert_eq!(types["price"], "decimal");
    assert_eq!(types["big"], "long");
    assert_eq!(types["small"], "int");
    assert_eq!(
        types["ratio"], "double",
        "10.0 stays a double after the edit"
    );
    assert_eq!(types["bin"], "binData");
    assert_eq!(types["gone"], "null");
    let err = conn
        .replace(
            db,
            "items",
            r#"{"$oid":"000000000000000000000000"}"#,
            "{x: 1}",
        )
        .await
        .expect_err("missing document");
    assert!(err.message.contains("没有找到"), "{}", err.message);

    let new_id = conn
        .insert(db, "items", "{name: 'Dee', at: new Date(0)}")
        .await
        .unwrap();
    assert!(parse(&new_id)["$oid"].is_string());
    assert_eq!(conn.delete(db, "items", &new_id).await.unwrap(), 1);
    assert_eq!(conn.delete(db, "items", &new_id).await.unwrap(), 0);

    // --- Stop a slow statement: locally and on the server ---
    let slow = {
        let conn = conn.clone();
        let db = db.to_owned();
        tokio::spawn(async move {
            conn.execute(&db, "db.many.find({$where: 'sleep(100) || true'})", 100)
                .await
        })
    };
    tokio::time::sleep(Duration::from_millis(500)).await;
    let started = Instant::now();
    assert!(conn.cancel().await.unwrap());
    let err = slow.await.unwrap().expect_err("stopped");
    assert_eq!(err.code.as_deref(), Some("CANCELLED"));
    assert!(started.elapsed() < Duration::from_secs(2));
    // killOp reached the server: the operation disappears from $currentOp.
    let mut gone = false;
    for _ in 0..30 {
        let r = conn
            .execute(
                "admin",
                r#"db.runCommand({currentOp: 1, "command.filter.$where": {$exists: true}})"#,
                10,
            )
            .await
            .unwrap();
        if parse(&r.docs[0])["inprog"]
            .as_array()
            .is_some_and(|a| a.is_empty())
        {
            gone = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(gone, "the stopped query is still running on the server");
    // The connection keeps working after a stop.
    assert_eq!(
        run(&conn, db, "db.items.countDocuments()").await.docs[0],
        "2"
    );
}

/// `mongodb` 3.10.2 has `send().unwrap()` in `cmap/connection_requester.rs`: it panics in the
/// background when the pool's worker is gone, and a release build ends on a panic. The worker
/// only goes before its users when the tokio runtime itself is taken down (a test's, at its
/// end); the app's runtime lives as long as the process. Here: connections closed, dropped and
/// cancelled while busy, on a runtime that goes on.
#[tokio::test(flavor = "multi_thread")]
async fn closing_a_busy_connection_does_not_panic() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static PANICS: AtomicUsize = AtomicUsize::new(0);
    let Some((cfg, password)) = config_from_env() else {
        eprintln!("SKIPPED closing_a_busy_connection_does_not_panic: TEST_MONGO_URL not set");
        return;
    };
    let before = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |p| {
        // Other tests of this file end their runtimes meanwhile: only panics of this one's.
        if std::thread::current().name() == Some("n1151b-mongo") {
            PANICS.fetch_add(1, Ordering::SeqCst);
        }
        before(p);
    }));
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(4).thread_name("n1151b-mongo").enable_all().build().unwrap();
    let work = rt.spawn(async move {
        let mut answered = 0usize;
        for round in 0..60u64 {
            let conn = connect(&cfg, password.as_deref()).await;
            let busy: Vec<_> = (0..24)
                .map(|_| {
                    let c = conn.clone();
                    tokio::spawn(async move {
                        let mut n = 0;
                        for _ in 0..5 {
                            n += usize::from(c.list_databases().await.is_ok());
                        }
                        n
                    })
                })
                .collect();
            tokio::time::sleep(std::time::Duration::from_millis(round % 12)).await;
            match round % 3 {
                // Closed the way the app does, with everything still running.
                0 => drop(conn.close().await),
                // Every user of it cancelled (Stop, a closed tab), then closed.
                1 => {
                    busy.iter().for_each(|b| b.abort());
                    drop(conn.close().await);
                }
                // Dropped without a word.
                _ => drop(conn),
            }
            for b in busy {
                answered += b.await.unwrap_or(0);
            }
        }
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        answered
    });
    let answered = work.await.unwrap();
    // Like the app's: not taken down before the process ends.
    std::mem::forget(rt);
    assert!(answered > 100, "{answered}: nothing was really running");
    assert_eq!(PANICS.load(Ordering::SeqCst), 0);
}

/// A connection of the app's to a server that doesn't know `comment` on writes, one of its own
/// for looking, and a database that is dropped by [`Refusing::done`].
struct Refusing {
    picky: Picky,
    cfg: ConnectionConfig,
    password: Option<String>,
    direct: Arc<dyn DocumentConnection>,
    db: String,
}

impl Refusing {
    async fn new() -> Option<Refusing> {
        let (own, password) = config_from_env()?;
        let (picky, here) = Picky::before(own.uri.as_deref().unwrap()).await;
        let mut cfg = own.clone();
        cfg.uri = Some(here);
        let direct = connect(&own, password.as_deref()).await;
        let db = format!("v118_comment_{}", &uuid::Uuid::new_v4().simple().to_string()[..8]);
        Some(Refusing { picky, cfg, password, direct, db })
    }

    async fn conn(&self) -> Arc<dyn DocumentConnection> {
        connect(&self.cfg, self.password.as_deref()).await
    }

    /// The documents of `c`, in order.
    async fn docs(&self) -> String {
        run(&self.direct, &self.db, "db.c.find({}).sort({_id: 1})").await.docs.join(" ")
    }

    async fn reset(&self) {
        run(&self.direct, &self.db, "db.c.deleteMany({})").await;
        run(&self.direct, &self.db, "db.c.insertMany([{_id: 1, n: 0}, {_id: 2, n: 0}])").await;
    }

    async fn done(self) {
        run(&self.direct, &self.db, "db.dropDatabase()").await;
    }
}

/// Only 1.18.0 marks writes with a `comment`. A server that doesn't know it refuses the command
/// before it does any of it: the write goes once more, without, and this connection doesn't mark
/// writes any more. What 1.17.0 could write there, 1.18.0 can too.
#[tokio::test(flavor = "multi_thread")]
async fn writes_go_without_a_comment_where_it_is_not_known() {
    let Some(r) = Refusing::new().await else { return };
    let writes = [
        ("insert", "db.c.insertOne({_id: 3, n: 0})", "_id\":3"),
        ("insert", "db.c.insertMany([{_id: 3, n: 0}, {n: 7}])", "n\":7"),
        ("insert", "db.c.insert([{_id: 3, n: 8}])", "n\":8"),
        ("update", "db.c.updateOne({_id: 1}, {$inc: {n: 1}})", "n\":1"),
        ("update", "db.c.updateMany({}, {$inc: {n: 1}})", "n\":1"),
        ("update", "db.c.updateMany({}, {$set: {'a.$[x]': 1}}, {arrayFilters: [{x: 0}]})", "n\":0"),
        ("update", "db.c.replaceOne({_id: 1}, {n: 9})", "n\":9"),
        ("delete", "db.c.deleteOne({_id: 1})", "_id\":2"),
        ("delete", "db.c.deleteMany({_id: 1})", "_id\":2"),
        ("createIndexes", "db.c.createIndex({n: 1})", "n\":0"),
        ("update", "db.runCommand({update: 'c', updates: [{q: {}, u: {$inc: {n: 1}}, multi: true}]})", "n\":1"),
        ("bulkWrite", "db.adminCommand({bulkWrite: 1, ops: [{update: 0, filter: {_id: 1}, updateMods: {$inc: {n: 1}}}], nsInfo: [{ns: 'DB.c'}]})", "n\":1"),
        ("mapReduce", "db.runCommand({mapReduce: 'c', map: 'function() { emit(1, 1) }', reduce: 'function(k, v) { return 1 }', out: 'c2'})", "n\":0"),
        ("aggregate", "db.runCommand({aggregate: 'c', pipeline: [{$merge: {into: 'c', whenMatched: [{$set: {n: {$add: ['$n', 1]}}}]}}], cursor: {}})", "n\":1"),
    ];
    // `bulkWrite` came with MongoDB 8.0.
    let version = r.direct.server_version().await.unwrap();
    let bulk = version.trim_start_matches("MongoDB ").split('.').next().and_then(|m| m.parse::<u32>().ok()).unwrap_or(0) >= 8;
    for (name, write, then) in writes.into_iter().filter(|w| bulk || w.0 != "bulkWrite") {
        r.reset().await;
        let write = write.replace("DB", &r.db);
        let conn = r.conn().await;
        // An array for the filter to look at.
        if write.contains("arrayFilters") {
            run(&r.direct, &r.db, "db.c.updateMany({}, {$set: {a: [0]}})").await;
        }
        r.picky.plan().pipelines = name == "aggregate";
        run(&conn, &r.db, &write).await;
        r.picky.plan().pipelines = false;
        // Where a part could be done, the server is asked once more, with the same command only reading.
        let asked = [("mapReduce".to_owned(), true), ("aggregate".to_owned(), true)].into_iter().filter(|a| a.0 == name);
        let sent: Vec<_> = [(name.to_owned(), true)].into_iter().chain(asked).chain([(name.to_owned(), false)]).collect();
        assert_eq!(r.picky.seen(), sent, "{write}");
        let docs = r.docs().await;
        assert!(docs.contains(then) && !docs.contains("n\":2"), "{write}: {docs}");
        // From then on without.
        run(&conn, &r.db, "db.c.updateOne({_id: 2}, {$set: {n: 5}})").await;
        assert_eq!(r.picky.seen(), [("update".to_owned(), false)], "after {write}");
        // Reading is asked as ever.
        assert_eq!(run(&conn, &r.db, "db.c.find({_id: 2})").await.docs.len(), 1);
    }

    // The words of other servers for the same.
    for says in [
        "Field 'comment' is currently not supported",
        "{}: support for field \"comment\" is not implemented yet",
        "Invalid field specified for {} command: comment",
        "unknown field `comment`",
    ] {
        r.picky.plan().says = Some((303, says));
        r.reset().await;
        run(&r.conn().await, &r.db, "db.c.updateMany({}, {$inc: {n: 1}})").await;
        assert_eq!(r.picky.seen(), [("update".to_owned(), true), ("update".to_owned(), false)], "{says}");
    }

    // A server that knows it: every write is marked.
    r.picky.plan().says = None;
    r.reset().await;
    let conn = r.conn().await;
    for write in ["db.c.updateMany({}, {$inc: {n: 1}})", "db.c.updateMany({}, {$inc: {n: 1}})"] {
        run(&conn, &r.db, write).await;
        assert_eq!(r.picky.seen(), [("update".to_owned(), true)]);
    }
    r.done().await;
}

/// Everything else that goes wrong with a write is said as it is; nothing is sent twice.
#[tokio::test(flavor = "multi_thread")]
async fn no_other_error_sends_a_write_again() {
    let Some(r) = Refusing::new().await else { return };
    r.reset().await;
    let add = "db.c.updateMany({}, {$inc: {n: 1}})";
    for says in [
        // Another field, a field of a document, of an update, or no field at all.
        (40415, "BSON field '{}.commentary' is an unknown field."),
        (40415, "BSON field '{}.updates.comment' is an unknown field."),
        (40415, "BSON field '$comment' is an unknown field."),
        (2, "comment must be a string"),
        (26, "ns v118.comment does not exist"),
        (40324, "Unrecognized pipeline stage name: 'comment'"),
        (13, "not authorized to set comment"),
        (11601, "operation was interrupted"),
        (50, "operation exceeded time limit"),
        // From the middle of the work, with the owner's data.
        (11000, "E11000 duplicate key error collection: v118.c index: x dup key: { comment: \"unknown field\" }"),
        (241, "PlanExecutor error during aggregation :: caused by :: Failed to parse number 'comment is an unknown field' in $convert"),
    ] {
        r.picky.plan().says = Some(says);
        let conn = r.conn().await;
        let e = conn.execute(&r.db, add, 5).await.expect_err(says.1);
        assert!(!e.was_not_done(), "{e:?}");
        assert_eq!(r.picky.seen(), [("update".to_owned(), true)], "{says:?}");
        // Nor is it taken for a server that doesn't know it.
        let _ = conn.execute(&r.db, add, 5).await;
        assert_eq!(r.picky.seen(), [("update".to_owned(), true)], "{says:?}");
    }
    assert!(!r.docs().await.contains("n\":1"));

    // The owner's own comment stays, and what the server says of it is theirs to read.
    r.picky.plan().says = Some((40415, picky::UNKNOWN));
    let e = r.conn().await.execute(&r.db, "db.runCommand({delete: 'c', deletes: [{q: {}, limit: 0}], comment: 'mine'})", 5).await.unwrap_err();
    assert!(e.message.contains("delete.comment"), "{e:?}");
    let seen = std::mem::take(&mut r.picky.plan().seen);
    assert_eq!(seen, [("delete".to_owned(), Some("\"mine\"".to_owned()))]);
    r.picky.plan().says = None;
    run(&r.conn().await, &r.db, "db.runCommand({delete: 'c', deletes: [{q: {}, limit: 0}], comment: 'mine'})").await;
    let seen = std::mem::take(&mut r.picky.plan().seen);
    assert_eq!(seen, [("delete".to_owned(), Some("\"mine\"".to_owned()))]);
    r.done().await;
}

/// A pipeline that writes, sent as a command, fails when a part is done, and the error quotes a
/// document that says what a server says of a field it doesn't know: it isn't sent again, what
/// was done is done once, and this connection goes on marking its writes.
#[tokio::test(flavor = "multi_thread")]
async fn a_pipeline_that_failed_halfway_is_not_sent_again() {
    let Some(r) = Refusing::new().await else { return };
    r.picky.plan().says = None;
    r.picky.plan().pipelines = true;
    run(&r.direct, &r.db, "db.src.insertMany([{_id: 1, text: '1'}, {_id: 2, text: '2'}, {_id: 3, text: 'comment: unknown field'}, {_id: 4}])").await;
    run(&r.direct, &r.db, "db.c.createIndex({comment: 1}, {unique: true, sparse: true})").await;
    let add = "$set: {n: {$add: ['$n', 1]}";
    let duplicate = format!("{{$set: {{comment: {{$cond: [{{$gt: ['$_id', 2]}}, 'Unknown field', '$text']}}}}}}, {{$merge: {{into: 'c', whenMatched: [{{{add}}}}}]}}}}");
    let no_number = format!("{{$match: {{text: {{$exists: true}}}}}}, {{$set: {{_id: {{$min: ['$_id', 2]}}}}}}, {{$merge: {{into: 'c', let: {{text: '$text'}}, whenMatched: [{{{add}, x: {{$toInt: '$$text'}}}}}}]}}}}");
    let command = |stages: &str| format!("db.runCommand({{aggregate: 'src', pipeline: [{{$sort: {{_id: 1}}}}, {stages}], cursor: {{}}}})");
    let sent = |name: &str, marked: bool| (name.to_owned(), marked);
    let marks = |conn: Arc<dyn DocumentConnection>| {
        let r = &r;
        async move {
            r.picky.seen();
            run(&conn, &r.db, "db.c.updateOne({_id: 9}, {$set: {n: 5}})").await;
            assert_eq!(r.picky.seen(), [sent("update", true)]);
        }
    };
    for (stages, code) in [(&duplicate, "11000 "), (&no_number, "241 ")] {
        r.reset().await;
        let conn = r.conn().await;
        let e = conn.execute(&r.db, &command(stages), 5).await.expect_err(stages);
        let said = e.message.to_lowercase();
        assert!(["comment", "unknown", "field"].iter().all(|w| said.contains(w)) && e.code.as_deref().is_some_and(|c| c.starts_with(code)), "{e:?}");
        assert!(!e.was_not_done(), "{e:?}");
        assert!(!r.picky.seen().contains(&sent("aggregate", false)), "{stages}");
        assert_eq!(run(&r.direct, &r.db, "db.c.distinct('n')").await.docs, ["[1]"], "{stages}");
        marks(conn).await;
    }

    // MongoDB 4.4 says nothing but what went wrong. Asked with the same command, only reading, it
    // turns out to know the field.
    r.reset().await;
    let plan = r.picky.plan.clone();
    r.picky.plan().says = Some((241, "Failed to parse number 'comment: unknown field' in $convert with no onError value"));
    r.picky.plan().before = Some(Box::new(move || {
        let plan = plan.clone();
        Box::pin(async move { plan.lock().unwrap().says = None })
    }));
    let conn = r.conn().await;
    let e = conn.execute(&r.db, &command(&no_number), 5).await.unwrap_err();
    assert!(e.message.contains("Failed to parse number") && !e.was_not_done(), "{e:?}");
    assert_eq!(r.picky.seen(), [sent("aggregate", true), sent("aggregate", true)]);
    assert_eq!(run(&r.direct, &r.db, "db.c.distinct('n')").await.docs, ["[0]"]);
    marks(conn).await;
    r.done().await;
}

/// MongoDB 4.4: the pipeline reads a view whose first document fails the same way as the write
/// did, quoting the same words. Asked about the view, the server would say the same again and the
/// write would go twice; it is asked about a collection with a random name that isn't there.
#[tokio::test(flavor = "multi_thread")]
async fn the_question_is_about_a_collection_that_is_not_there() {
    let Some(r) = Refusing::new().await else { return };
    r.picky.plan().says = None;
    r.picky.plan().pipelines = true;
    let value = "comment is an unknown field";
    let src = (1..=60).map(|i| format!("{{_id: {i}, k: {i}}}")).collect::<Vec<_>>().join(", ");
    run(&r.direct, &r.db, &format!("db.src.insertMany([{{_id: 0, k: 0, msg: '{value}'}}, {src}])")).await;
    let dst = (1..=60).map(|i| if i == 40 { format!("{{_id: 40, n: 0, s: '{value}'}}") } else { format!("{{_id: {i}, n: 0}}") }).collect::<Vec<_>>().join(", ");
    run(&r.direct, &r.db, &format!("db.dst.insertMany([{dst}])")).await;
    run(&r.direct, &r.db, "db.runCommand({create: 'v', viewOn: 'src', pipeline: [{$addFields: {z: {$toInt: '$msg'}}}]})").await;
    let conn = r.conn().await;
    let merge = "db.runCommand({aggregate: 'v', pipeline: [{$match: {k: {$gt: 0}}}, {$project: {_id: '$k'}}, {$merge: {into: 'dst', on: '_id', whenMatched: [{$set: {n: {$add: ['$n', 1]}, t: {$toInt: '$s'}}}], whenNotMatched: 'discard'}}], cursor: {}})";
    r.picky.seen();
    std::mem::take(&mut r.picky.plan().targets);
    let e = conn.execute(&r.db, merge, 5).await.unwrap_err();
    assert!(e.message.contains(value) && !e.was_not_done(), "{e:?}");
    let count = |n: i32| {
        let r = &r;
        async move { run(&r.direct, &r.db, &format!("db.dst.countDocuments({{n: {n}}})")).await.docs.join("") }
    };
    assert_eq!((count(1).await, count(2).await), ("59".to_owned(), "0".to_owned()));
    // 4.4 is asked (no `:: caused by ::`), 5.0 and later aren't. Never about `v`.
    let seen = r.picky.seen();
    let targets = std::mem::take(&mut r.picky.plan().targets);
    assert!(!seen.contains(&("aggregate".to_owned(), false)), "{seen:?}");
    assert_eq!(targets[0], "v");
    for t in &targets[1..] {
        assert!(t.starts_with("__dbc_comment_") && t.len() > 30, "{targets:?}");
    }
    assert!(!run(&r.direct, &r.db, "db.getCollectionNames()").await.docs.join("").contains("__dbc_"));
    // Still marked afterwards.
    run(&conn, &r.db, "db.dst.updateOne({_id: 1}, {$set: {n: 5}})").await;
    assert_eq!(r.picky.seen(), [("update".to_owned(), true)]);

    // What the question rests on: a field a server doesn't know is refused for a collection that
    // isn't there too, and a server that knows `comment` takes it. `kommentar` stands for a field
    // this server doesn't know.
    let nowhere = format!("__dbc_comment_{}", uuid::Uuid::new_v4().simple());
    let mr = |field: &str| format!("db.runCommand({{mapReduce: '{nowhere}', map: 'function() {{ emit(1, 1) }}', reduce: 'function(k, v) {{ return 1 }}', query: {{_id: {{$in: []}}}}, out: {{inline: 1}}, {field}: '?'}})");
    let agg = |field: &str| format!("db.runCommand({{aggregate: '{nowhere}', pipeline: [{{$limit: 1}}], cursor: {{}}, {field}: '?'}})");
    for (command, what) in [(agg("comment"), "aggregate"), (mr("comment"), "mapReduce")] {
        run(&r.direct, &r.db, &command).await;
        let e = r.direct.execute(&r.db, &command.replace("comment:", "kommentar:"), 5).await.unwrap_err();
        // 4.4 says "unrecognized field 'kommentar'" of mapReduce.
        let m = e.message.to_lowercase();
        assert!(m.contains("kommentar") && (m.contains("unknown field") || m.contains("unrecognized field")), "{what}: {e:?}");
    }
    // In front of a server that doesn't know it (the fake one): refused there as well, and the
    // write goes once more without it.
    r.picky.plan().says = Some((40415, picky::UNKNOWN));
    for command in [agg("comment"), mr("comment")] {
        let e = r.conn().await.execute(&r.db, &command, 5).await.unwrap_err();
        assert!(e.message.contains("comment' is an unknown field"), "{e:?}");
    }
    r.picky.plan().says = None;
    r.done().await;
}

/// `findAndModify` fails on the document it found, and MongoDB 4.4 quotes the document with no
/// `:: caused by ::` before it: here one whose `_id` says "unknown" and whose field `comment` can't
/// be added to. The error's words aren't trusted: the server is asked the same command, changing
/// nothing, about a collection that isn't there. It takes the field, so the error is said as it
/// is, nothing is sent again and this connection goes on marking its writes. Until 1.18.0 it was
/// taken for a server that doesn't know `comment`: sent again, and never marked after.
#[tokio::test(flavor = "multi_thread")]
async fn a_find_and_modify_that_failed_on_a_document_is_not_sent_again() {
    let Some(r) = Refusing::new().await else { return };
    r.picky.plan().says = None;
    run(&r.direct, &r.db, "db.c.insertMany([{_id: 'unknown', comment: 'x'}, {_id: 1, n: 0}])").await;
    let conn = r.conn().await;
    let fam = |marked: bool| ("findAndModify".to_owned(), marked);
    r.picky.seen();
    std::mem::take(&mut r.picky.plan().targets);
    let e = conn.execute(&r.db, "db.runCommand({findAndModify: 'c', query: {_id: 'unknown'}, update: {$inc: {comment: 1}}})", 5).await.unwrap_err();
    assert!(e.message.contains("has the field 'comment'") && !e.was_not_done(), "{e:?}");
    // 4.4 is asked (no `:: caused by ::`), 5.0 and later aren't.
    let seen = r.picky.seen();
    let targets = std::mem::take(&mut r.picky.plan().targets);
    assert!(seen.iter().all(|s| *s == fam(true)) && !seen.is_empty() && seen.len() == targets.len(), "{seen:?}");
    assert_eq!(targets[0], "c");
    for t in &targets[1..] {
        assert!(t.starts_with("__dbc_comment_") && t.len() > 30, "{targets:?}");
    }
    assert!(!run(&r.direct, &r.db, "db.getCollectionNames()").await.docs.join("").contains("__dbc_"));
    assert_eq!(run(&r.direct, &r.db, "db.c.find({_id: 'unknown'})").await.docs.join("").matches("\"x\"").count(), 1);
    // Still marked afterwards.
    run(&conn, &r.db, "db.c.updateOne({_id: 1}, {$set: {n: 5}})").await;
    assert_eq!(r.picky.seen(), [("update".to_owned(), true)]);

    // A server that doesn't know it refuses the question too: the write goes once more, without.
    r.picky.plan().says = Some((40415, picky::UNKNOWN));
    let conn = r.conn().await;
    run(&conn, &r.db, "db.runCommand({findAndModify: 'c', query: {_id: 1}, update: {$inc: {n: 1}}})").await;
    assert_eq!(r.picky.seen(), [fam(true), fam(true), fam(false)]);
    assert_eq!(run(&r.direct, &r.db, "db.c.distinct('n')").await.docs, ["[6]"]);
    r.picky.plan().says = None;
    r.done().await;
}

/// Many documents go in several commands. Refused at the first, nothing is in and all of them go
/// once more; refused later (which no server does by itself), some are in and nothing goes again.
#[tokio::test(flavor = "multi_thread")]
async fn a_refused_insert_goes_again_only_when_nothing_is_in() {
    let Some(r) = Refusing::new().await else { return };
    r.picky.plan().batch = Some(2);
    for ids in [true, false] {
        run(&r.direct, &r.db, "db.c.deleteMany({})").await;
        let five = (1..=5).map(|i| if ids { format!("{{_id: {i}, n: {i}}}") } else { format!("{{n: {i}}}") }).collect::<Vec<_>>().join(", ");
        let five = format!("db.c.insertMany([{five}])");
        let insert = |marked: bool| ("insert".to_owned(), marked);
        let done = run(&r.conn().await, &r.db, &five).await;
        assert!(done.message.unwrap().contains('5'));
        assert_eq!(r.picky.seen(), [insert(true), insert(false), insert(false), insert(false)]);
        let docs = run(&r.direct, &r.db, "db.c.distinct('n')").await.docs.join("");
        assert_eq!(docs.matches(char::is_numeric).count(), 5, "{docs}");

        run(&r.direct, &r.db, "db.c.deleteMany({})").await;
        r.picky.plan().lets = 1;
        let conn = r.conn().await;
        let e = conn.execute(&r.db, &five, 5).await.unwrap_err();
        assert!(e.message.contains("insert.comment") && !e.was_not_done(), "{e:?}");
        assert_eq!(r.picky.seen(), [insert(true), insert(true)]);
        assert_eq!(run(&r.direct, &r.db, "db.c.countDocuments({})").await.docs, ["2"]);
        // What is there stays there; the next one goes without.
        run(&conn, &r.db, "db.c.insertOne({n: 6})").await;
        assert_eq!(r.picky.seen(), [insert(false)]);
    }
    r.done().await;
}

/// Stopped before the write went out a second time: it doesn't, and nothing was done.
#[tokio::test(flavor = "multi_thread")]
async fn a_write_stopped_at_the_refusal_is_not_sent_again() {
    let Some(r) = Refusing::new().await else { return };
    r.reset().await;
    for by in ["the stop button", "a pause"] {
        let conn = r.conn().await;
        let stopped = conn.clone();
        r.picky.plan().before = Some(Box::new(move || {
            let conn = stopped.clone();
            Box::pin(async move {
                match by {
                    "a pause" => conn.halt(),
                    _ => assert!(conn.cancel().await.unwrap()),
                }
            })
        }));
        let e = conn.execute(&r.db, "db.c.updateMany({}, {$inc: {n: 1}})", 5).await.expect_err(by);
        assert!(e.was_not_done() && e.code.as_deref() == Some("CANCELLED"), "{by}: {e:?}");
        assert_eq!(r.picky.seen(), [("update".to_owned(), true)], "{by}");
        assert!(!r.docs().await.contains("n\":1"), "{by}");
        // The button is for that one statement.
        let again = conn.execute(&r.db, "db.c.updateMany({}, {$inc: {n: 1}})", 5).await;
        assert_eq!(again.is_ok(), by == "the stop button", "{again:?}");
        assert_eq!(r.docs().await.contains("n\":1"), by == "the stop button");
        r.picky.seen();
        r.reset().await;
    }
    r.done().await;
}
