//! Find in Database (1.17.0) against real servers, through `find::run` (what the panel runs).
//! Every whole-database search runs in a database this test creates (`v117_find_*`) and drops
//! at the end, also when an assertion fails:
//! - PostgreSQL (`TEST_PG_URL`): odd names (Chinese, Chinese with digits, emoji, Russian,
//!   quotes, 63-byte names), each comparison (exact / contains, with and without case, `%`
//!   `_` `!` escaped, numbers, dates, UUID, enum, JSON), the counted rows equal the rows the
//!   table shows with the result's filter, a partitioned table counted once, a locked table
//!   and a table the account can't read are "not searched" (never "not found"), Stop cancels
//!   the statement on the server, the transaction refuses writes;
//! - MySQL 8, MariaDB, MySQL 5.7 (`TEST_MYSQL_ROOT_URL`, `TEST_MARIADB_URL`, `TEST_MYSQL57_URL`):
//!   latin1, gbk, utf8mb3, utf8mb4_bin and binary columns compared without errors, odd names,
//!   a locked table, Stop leaves no statement in the process list; NO_BACKSLASH_ESCAPES
//!   (`TEST_MYSQL_NBE_URL`): a value with a backslash;
//! - SQLite (a temporary file, and a copy of `examples/sample.sqlite`): Unicode case, Stop,
//!   the file unchanged;
//! - MongoDB (`TEST_MONGO_URL`): sampled field paths, nested and in arrays, numbers, ObjectId,
//!   regex characters, a field outside the sample not found (and said so);
//! - Redis (`TEST_REDIS_URL`, an empty database): key names with glob characters and without
//!   case, sampled values, nothing written.
//!
//! Without a variable the test prints `SKIPPED <test>: <variable> not set`.
#![allow(clippy::disallowed_methods)]

#[path = "backup_common/mod.rs"]
mod backup_common;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use backup_common::{config, pg_from, short, skipped, Env};
use db_client_lib::drivers::{DbKind, TableRef};
use db_client_lib::find::{self, Event, Hit, HitKind, Kind, Mode, Request, Sampled, SkippedColumn, Unsearched, Why};
use db_client_lib::store::config::ConnectionConfig;
use futures_util::FutureExt;

// ---- helpers ------------------------------------------------------------------------------

#[derive(Debug, Default)]
struct Found {
    total: usize,
    done: usize,
    hits: Vec<Hit>,
    unsearched: Vec<Unsearched>,
    skipped: Vec<SkippedColumn>,
    sampled: Option<Sampled>,
    stopped: bool,
    error: Option<String>,
    ended: bool,
}

impl Found {
    fn hit(&self, table: &str, column: &str) -> Option<&Hit> {
        self.hits.iter().find(|h| h.table == table && h.column == column)
    }

    fn count(&self, table: &str, column: &str) -> u64 {
        self.hit(table, column).map_or(0, |h| h.count)
    }

    fn why(&self, table: &str) -> Option<Why> {
        self.unsearched.iter().find(|u| u.table == table).map(|u| u.why)
    }
}

fn collect(events: Vec<Event>) -> Found {
    let mut f = Found::default();
    for e in events {
        match e {
            Event::Plan { total, skipped_columns, .. } => {
                f.total = total;
                f.skipped = skipped_columns;
            }
            Event::Checking { .. } => {}
            Event::Done { hits, unsearched, .. } => {
                f.done += 1;
                f.hits.extend(hits);
                f.unsearched.extend(unsearched);
            }
            Event::Sampled { sampled } => f.sampled = Some(sampled),
            Event::End { stopped, error } => {
                f.ended = true;
                f.stopped = stopped;
                f.error = error.map(|e| format!("{:?} {}", e.code, e.message));
            }
        }
    }
    f
}

fn req(conn_id: &str, database: Option<&str>, value: &str, mode: Mode, cs: bool) -> Request {
    Request {
        conn_id: conn_id.to_owned(),
        database: database.map(str::to_owned),
        schema: None,
        value: value.to_owned(),
        mode,
        case_sensitive: cs,
        only: String::new(),
        skip: String::new(),
        kinds: vec![Kind::Text, Kind::Number, Kind::Date, Kind::Id, Kind::Json],
    }
}

async fn search_with(env: &Env, r: Request, cancel: &AtomicBool) -> Found {
    let events = Arc::new(Mutex::new(Vec::new()));
    let ev = events.clone();
    let emit = move |e: Event| ev.lock().unwrap().push(e);
    find::run(&env.state, r, cancel, &emit).await;
    let v = std::mem::take(&mut *events.lock().unwrap());
    let f = collect(v);
    assert!(f.ended, "the last event is End");
    f
}

async fn search(env: &Env, r: Request) -> Found {
    let f = search_with(env, r, &AtomicBool::new(false)).await;
    assert!(f.error.is_none(), "{:?}", f.error);
    f
}

/// The rows the table tab shows with the hit's filter (the app's own connection and paging
/// code), which must be the rows counted.
async fn shown(env: &Env, conn_id: &str, database: &str, h: &Hit) -> u64 {
    let c = env.state.open_dedicated(conn_id, Some(database)).await.unwrap();
    let rel = c.relational().unwrap().clone();
    let t = TableRef { database: database.to_owned(), schema: h.schema.clone(), name: h.table.clone() };
    let n = rel.count_rows(&t, Some(&h.filter)).await.unwrap_or_else(|e| panic!("filter {} on {}: {e:?}", h.filter, h.table));
    let _ = c.base().close().await;
    n
}

async fn every_filter_shows_its_count(env: &Env, conn_id: &str, database: &str, f: &Found) {
    for h in &f.hits {
        assert_eq!(shown(env, conn_id, database, h).await, h.count, "{}.{}: {}", h.table, h.column, h.filter);
    }
}

async fn with_cleanup<F, C>(body: F, cleanup: C)
where
    F: std::future::Future<Output = ()>,
    C: std::future::Future<Output = ()>,
{
    let result = std::panic::AssertUnwindSafe(body).catch_unwind().await;
    cleanup.await;
    if let Err(p) = result {
        std::panic::resume_unwind(p);
    }
}

fn var(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

// ---- PostgreSQL ---------------------------------------------------------------------------

async fn pg(url: &str) -> tokio_postgres::Client {
    let (client, conn) = tokio_postgres::connect(url, tokio_postgres::NoTls).await.unwrap();
    tokio::spawn(conn);
    client
}

async fn pg_db(url: &str, db: &str) -> tokio_postgres::Client {
    let mut cfg: tokio_postgres::Config = url.parse().unwrap();
    cfg.dbname(db);
    let (client, conn) = cfg.connect(tokio_postgres::NoTls).await.unwrap();
    tokio::spawn(conn);
    client
}

const LONG_PG: &str = "长长长长长长长长长长长长长长长长长长长长长"; // 21 × 3 = 63 bytes

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn postgres_whole_database() {
    let Some(url) = var("TEST_PG_URL") else {
        return skipped("postgres_whole_database", "TEST_PG_URL not set");
    };
    let db = format!("v117_find_{}", short());
    let role = format!("v117_find_{}", short());
    let role_pw = uuid::Uuid::new_v4().simple().to_string();
    let admin = pg(&url).await;
    admin.batch_execute(&format!("CREATE DATABASE \"{db}\"")).await.unwrap();
    let env = Env::new();
    with_cleanup(
        async {
            let c = pg_db(&url, &db).await;
            c.batch_execute(&format!(
                r#"
                CREATE TYPE v117_status AS ENUM ('open', 'paid');
                CREATE TABLE "客户ID" (id int PRIMARY KEY, "名字" text, "邮箱" varchar(100), "金额" numeric(10,2), n int, f float8,
                    d date, t timestamptz, u uuid, j jsonb, s v117_status, b bytea, arr int[]);
                INSERT INTO "客户ID" VALUES
                    (1, '张三', 'a@b.com', 42.00, 42, 42.0, '2024-01-02', '2024-01-02 10:00+00', 'a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11', '{{"city": "深圳"}}', 'paid', '\x00', '{{1,2}}'),
                    (2, '李四', 'A@B.com', 3.14, 7, 0.1, '2024-01-03', '2024-01-01 23:00+00', NULL, '{{"city": "北京"}}', 'open', NULL, NULL),
                    (3, '50%_x!', 'x@y.com', 0, 0, 0, NULL, NULL, NULL, NULL, 'open', NULL, NULL),
                    (4, '50ab_x!', 'z@y.com', 0, 0, 0, NULL, NULL, NULL, NULL, 'open', NULL, NULL);
                CREATE TABLE "订单2" ("备注" text);
                INSERT INTO "订单2" VALUES (E'含 ''quote'' 和 \\ 反斜杠'), ('a;b'), ('😀 emoji'), ('abc');
                CREATE TABLE "😀表" ("列😀" text);
                INSERT INTO "😀表" VALUES ('😀');
                CREATE TABLE "Таблица" ("Колонка" text);
                INSERT INTO "Таблица" VALUES ('Привет');
                CREATE TABLE "a""b'c" ("x""y" text);
                INSERT INTO "a""b'c" VALUES ('O''Brien');
                CREATE TABLE "{LONG_PG}" ("{LONG_PG}" text);
                INSERT INTO "{LONG_PG}" VALUES ('长值');
                CREATE TABLE locked_t (v text);
                INSERT INTO locked_t VALUES ('a@b.com');
                CREATE TABLE secret_t (v text);
                INSERT INTO secret_t VALUES ('a@b.com');
                CREATE TABLE part_t (k int, v text) PARTITION BY RANGE (k);
                CREATE TABLE part_t_1 PARTITION OF part_t FOR VALUES FROM (0) TO (100);
                INSERT INTO part_t VALUES (1, 'a@b.com');
                "#
            ))
            .await
            .unwrap();
            let (mut cfg, pw) = pg_from(&url).unwrap();
            cfg.database = Some(db.clone());
            let id = env.add(cfg.clone(), pw).await;

            // Without case (the default): both spellings; partition counted once, on its parent.
            let f = search(&env, req(&id, Some(&db), "a@b.com", Mode::Exact, false)).await;
            assert_eq!(f.count("客户ID", "邮箱"), 2);
            // Opened from a connection not connected yet: no database sent, the
            // connection's own searched.
            let f = search(&env, req(&id, None, "a@b.com", Mode::Exact, false)).await;
            assert_eq!(f.count("客户ID", "邮箱"), 2);
            assert_eq!(f.count("locked_t", "v"), 1);
            assert_eq!(f.count("part_t", "v"), 1);
            assert!(f.hit("part_t_1", "v").is_none(), "a partition isn't searched on its own");
            assert!(f.unsearched.is_empty(), "{:?}", f.unsearched);
            assert_eq!(f.done, f.total);
            every_filter_shows_its_count(&env, &id, &db, &f).await;
            // Unsupported types are listed, not searched.
            let skipped: Vec<(&str, &str)> = f.skipped.iter().map(|s| (s.table.as_str(), s.column.as_str())).collect();
            assert!(skipped.contains(&("客户ID", "b")) && skipped.contains(&("客户ID", "arr")), "{skipped:?}");
            assert!(f.skipped.iter().any(|s| s.type_name == "integer[]"));

            // With case.
            let f = search(&env, req(&id, Some(&db), "a@b.com", Mode::Exact, true)).await;
            assert_eq!(f.count("客户ID", "邮箱"), 1);

            // `%`, `_` and `!` are themselves.
            let f = search(&env, req(&id, Some(&db), "50%_x!", Mode::Contains, false)).await;
            assert_eq!(f.count("客户ID", "名字"), 1);
            every_filter_shows_its_count(&env, &id, &db, &f).await;

            // Numbers: integer, numeric and float columns; a decimal: numeric only.
            let f = search(&env, req(&id, Some(&db), "42", Mode::Exact, false)).await;
            assert_eq!((f.count("客户ID", "金额"), f.count("客户ID", "n"), f.count("客户ID", "f")), (1, 1, 1));
            every_filter_shows_its_count(&env, &id, &db, &f).await;
            let f = search(&env, req(&id, Some(&db), "3.14", Mode::Exact, false)).await;
            assert_eq!(f.count("客户ID", "金额"), 1);
            assert!(f.hit("客户ID", "f").is_none() && f.hit("客户ID", "n").is_none());
            // Contains: never numbers.
            let f = search(&env, req(&id, Some(&db), "4", Mode::Contains, false)).await;
            assert!(f.hit("客户ID", "n").is_none());

            // Dates (a timestamp matches the whole day), UUID, enum, JSON as text.
            let f = search(&env, req(&id, Some(&db), "2024-01-02", Mode::Exact, false)).await;
            assert_eq!(f.count("客户ID", "d"), 1);
            every_filter_shows_its_count(&env, &id, &db, &f).await;
            let f = search(&env, req(&id, Some(&db), "A0EEBC99-9C0B-4EF8-BB6D-6BB9BD380A11", Mode::Exact, false)).await;
            assert_eq!(f.count("客户ID", "u"), 1);
            let f = search(&env, req(&id, Some(&db), "PAID", Mode::Exact, false)).await;
            assert_eq!(f.count("客户ID", "s"), 1);
            let f = search(&env, req(&id, Some(&db), "PAID", Mode::Exact, true)).await;
            assert!(f.hit("客户ID", "s").is_none());
            let f = search(&env, req(&id, Some(&db), "深圳", Mode::Contains, false)).await;
            assert_eq!(f.count("客户ID", "j"), 1);
            every_filter_shows_its_count(&env, &id, &db, &f).await;
            let f = search(&env, req(&id, Some(&db), "深圳", Mode::Exact, false)).await;
            assert!(f.hit("客户ID", "j").is_none(), "JSON only for contains");

            // Odd names and values.
            for (value, mode, table, column) in [
                ("😀", Mode::Contains, "😀表", "列😀"),
                ("😀", Mode::Contains, "订单2", "备注"),
                ("Привет", Mode::Exact, "Таблица", "Колонка"),
                ("o'brien", Mode::Exact, "a\"b'c", "x\"y"),
                ("a;b", Mode::Exact, "订单2", "备注"),
                ("\\ 反斜杠", Mode::Contains, "订单2", "备注"),
                ("长值", Mode::Exact, LONG_PG, LONG_PG),
            ] {
                let f = search(&env, req(&id, Some(&db), value, mode, false)).await;
                assert_eq!(f.count(table, column), 1, "{value} in {table}.{column}: {:?}", f.hits);
                every_filter_shows_its_count(&env, &id, &db, &f).await;
            }

            // Only / not: patterns over names.
            let mut r = req(&id, Some(&db), "a@b.com", Mode::Exact, false);
            r.only = "*_t".into();
            r.skip = "locked*".into();
            let f = search(&env, r).await;
            assert_eq!(f.total, 2, "secret_t and part_t");

            // A locked table: not searched (lock), never "not found"; the rest is.
            let locker = pg_db(&url, &db).await;
            locker.batch_execute("BEGIN; LOCK TABLE locked_t IN ACCESS EXCLUSIVE MODE").await.unwrap();
            let mut r = req(&id, Some(&db), "a@b.com", Mode::Exact, false);
            r.only = "locked_t, 客户id".into();
            let started = Instant::now();
            let f = search(&env, r).await;
            assert_eq!(f.why("locked_t"), Some(Why::Locked), "{:?}", f.unsearched);
            assert_eq!(f.count("客户ID", "邮箱"), 2);
            assert!(started.elapsed() < Duration::from_secs(10), "the lock wait ends after 3 s");

            // Stop while the statement waits for the lock: cancelled on the server, connection gone.
            let mut r = req(&id, Some(&db), "a@b.com", Mode::Exact, false);
            r.only = "locked_t".into();
            let cancel = Arc::new(AtomicBool::new(false));
            let c2 = cancel.clone();
            let stopper = tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(1000)).await;
                c2.store(true, Ordering::Relaxed);
                Instant::now()
            });
            let f = search_with(&env, r, &cancel).await;
            let stopped_at = stopper.await.unwrap();
            assert!(f.stopped && f.error.is_none());
            assert!(stopped_at.elapsed() < Duration::from_secs(4), "Stop ends the search soon");
            assert_eq!(f.done, 0, "the stopped table isn't reported as searched");
            let mut left = Vec::new();
            for _ in 0..20 {
                left = admin
                    .simple_query("SELECT pid::text FROM pg_stat_activity WHERE query LIKE '/* DBCubby find */%' AND pid <> pg_backend_pid()")
                    .await
                    .unwrap()
                    .into_iter()
                    .filter(|m| matches!(m, tokio_postgres::SimpleQueryMessage::Row(_)))
                    .collect();
                if left.is_empty() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            assert!(left.is_empty(), "no statement of the search is left on the server");
            locker.batch_execute("ROLLBACK").await.unwrap();

            // An account that can't read one table: that table is not searched (no permission).
            admin
                .batch_execute(&format!(
                    "CREATE ROLE \"{role}\" LOGIN PASSWORD '{role_pw}'; GRANT CONNECT ON DATABASE \"{db}\" TO \"{role}\";"
                ))
                .await
                .unwrap();
            c.batch_execute(&format!("GRANT USAGE ON SCHEMA public TO \"{role}\"; GRANT SELECT ON ALL TABLES IN SCHEMA public TO \"{role}\"; REVOKE SELECT ON secret_t FROM \"{role}\";"))
                .await
                .unwrap();
            let low = env.add(ConnectionConfig { user: Some(role.clone()), ..cfg.clone() }, Some(role_pw.clone())).await;
            let f = search(&env, req(&low, Some(&db), "a@b.com", Mode::Exact, false)).await;
            assert_eq!(f.why("secret_t"), Some(Why::NoPermission), "{:?}", f.unsearched);
            assert_eq!(f.count("客户ID", "邮箱"), 2);

            // The search's transaction refuses writes (the server says so, not the app).
            let conn = env.state.open_dedicated(&id, Some(&db)).await.unwrap();
            let rel = conn.relational().unwrap().clone();
            let e = find::relational::read_only(DbKind::Postgres, rel.as_ref(), &[("CREATE TABLE v117_no (a int)".into(), Vec::new())], None).await.unwrap_err();
            assert_eq!(e.code.as_deref().and_then(|c| c.split_whitespace().next()), Some("25006"), "{e:?}");
            let _ = conn.base().close().await;
            drop(c);
            drop(locker);
        },
        async {
            let _ = admin
                .batch_execute(&format!("SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE datname = '{db}' AND pid <> pg_backend_pid()"))
                .await;
            tokio::time::sleep(Duration::from_millis(300)).await;
            admin.batch_execute(&format!("DROP DATABASE IF EXISTS \"{db}\"")).await.unwrap();
            let _ = admin.batch_execute(&format!("DROP ROLE IF EXISTS \"{role}\"")).await;
        },
    )
    .await;
}

// ---- MySQL / MariaDB ------------------------------------------------------------------------

fn mysql_cfg(url: &str) -> (ConnectionConfig, Option<String>) {
    let (base, _) = url.split_once('?').unwrap_or((url, ""));
    let o = mysql_async::Opts::from_url(base).unwrap();
    let mut cfg = config(DbKind::Mysql);
    cfg.host = Some(o.ip_or_hostname().to_owned());
    cfg.port = Some(o.tcp_port());
    cfg.user = o.user().map(str::to_owned);
    (cfg, o.pass().map(str::to_owned))
}

async fn my(url: &str, db: Option<&str>) -> mysql_async::Conn {
    let (base, _) = url.split_once('?').unwrap_or((url, ""));
    let o = mysql_async::OptsBuilder::from_opts(mysql_async::Opts::from_url(base).unwrap()).db_name(db);
    mysql_async::Conn::new(o).await.unwrap()
}

/// 64 characters, MySQL's longest name. A table's name is also a file name, where each Chinese
/// character takes 5 bytes (`@xxxx`) of 255: 40 of them and 24 ASCII.
const LONG_MY_TABLE: &str = "表表表表表表表表表表表表表表表表表表表表表表表表表表表表表表表表表表表表表表表表xxxxxxxxxxxxxxxxxxxxxxxx";
const LONG_MY_COLUMN: &str = "列列列列列列列列列列列列列列列列列列列列列列列列列列列列列列列列列列列列列列列列列列列列列列列列列列列列列列列列列列列列列列列列";

async fn mysql_on(var_name: &str, test: &str, nbe: bool) {
    use mysql_async::prelude::Queryable;
    let Some(url) = var(var_name) else {
        return skipped(test, &format!("{var_name} not set"));
    };
    let db = format!("v117_find_{}", short());
    let mut admin = my(&url, None).await;
    admin.query_drop(format!("CREATE DATABASE `{db}` DEFAULT CHARSET utf8mb4")).await.unwrap();
    let env = Env::new();
    let admin = Arc::new(tokio::sync::Mutex::new(admin));
    let a2 = admin.clone();
    let db2 = db.clone();
    with_cleanup(
        async {
            let mut c = my(&url, Some(&db)).await;
            for s in [
                "CREATE TABLE `客户ID` (id INT PRIMARY KEY, \
                    l VARCHAR(50) CHARACTER SET latin1, g VARCHAR(50) CHARACTER SET gbk, u3 VARCHAR(50) CHARACTER SET utf8mb3, \
                    b VARCHAR(50) CHARACTER SET utf8mb4 COLLATE utf8mb4_bin, vb VARBINARY(50), e ENUM('open','paid'), \
                    n INT, p DECIMAL(10,2), d DATE, dt DATETIME, j JSON, bl BLOB) DEFAULT CHARSET utf8mb4".to_owned(),
                "INSERT INTO `客户ID` VALUES \
                    (1, 'Müller', '中文', 'abc', 'Case', 'bin:abc', 'paid', 42, 42.00, '2024-01-02', '2024-01-02 10:00:00', '{\"city\": \"深圳\"}', x'00'), \
                    (2, 'muller', '中文字', 'ABC', 'case', NULL, 'open', 7, 3.14, '2024-01-03', '2024-01-01 23:00:00', NULL, NULL), \
                    (3, '50%_x!', NULL, NULL, '😀 smile', NULL, 'open', 0, 0, NULL, NULL, NULL, NULL), \
                    (4, '50ab_x!', NULL, NULL, CONCAT('a', CHAR(92 USING utf8mb4), 'b'), NULL, 'open', 0, 0, NULL, NULL, NULL, NULL)".to_owned(),
                "CREATE TABLE `订单2` (`备注` TEXT)".to_owned(),
                "INSERT INTO `订单2` VALUES ('a;b'), ('O''Brien')".to_owned(),
                "CREATE TABLE `Таблица` (`Колонка` VARCHAR(20))".to_owned(),
                "INSERT INTO `Таблица` VALUES ('Привет')".to_owned(),
                "CREATE TABLE `a\"b'c` (`x\"y` TEXT)".to_owned(),
                "INSERT INTO `a\"b'c` VALUES ('quote')".to_owned(),
                format!("CREATE TABLE `{LONG_MY_TABLE}` (`{LONG_MY_COLUMN}` TEXT)"),
                format!("INSERT INTO `{LONG_MY_TABLE}` VALUES ('长值')"),
                "CREATE TABLE locked_t (v VARCHAR(20))".to_owned(),
                "INSERT INTO locked_t VALUES ('Müller')".to_owned(),
            ] {
                c.query_drop(&s).await.unwrap_or_else(|e| panic!("{s}: {e}"));
            }
            let (mut cfg, pw) = mysql_cfg(&url);
            cfg.database = Some(db.clone());
            let id = env.add(cfg, pw).await;

            // latin1 without case; gbk, utf8mb3 and binary columns don't fail on it.
            let f = search(&env, req(&id, Some(&db), "MÜLLER", Mode::Exact, false)).await;
            assert!(f.unsearched.is_empty(), "{test}: {:?}", f.unsearched);
            // Opened from a connection not connected yet: no database sent, the
            // connection's own searched.
            let none = search(&env, req(&id, None, "MÜLLER", Mode::Exact, false)).await;
            assert_eq!(none.hits.len(), f.hits.len(), "{test}: {:?}", none.hits);
            assert!(!none.hits.is_empty());
            assert_eq!(f.count("客户ID", "l"), 1, "{test}: {:?}", f.hits);
            assert_eq!(f.count("locked_t", "v"), 1);
            every_filter_shows_its_count(&env, &id, &db, &f).await;
            let f = search(&env, req(&id, Some(&db), "MÜLLER", Mode::Exact, true)).await;
            assert!(f.hit("客户ID", "l").is_none());
            // Chinese and emoji against latin1 / gbk / utf8mb3 columns: no "Illegal mix of collations".
            for v in ["中文", "😀", "€"] {
                let f = search(&env, req(&id, Some(&db), v, Mode::Contains, false)).await;
                assert!(f.unsearched.is_empty(), "{test} {v}: {:?}", f.unsearched);
                every_filter_shows_its_count(&env, &id, &db, &f).await;
            }
            let f = search(&env, req(&id, Some(&db), "中文", Mode::Contains, false)).await;
            assert_eq!(f.count("客户ID", "g"), 2);
            let f = search(&env, req(&id, Some(&db), "中文", Mode::Exact, false)).await;
            assert_eq!(f.count("客户ID", "g"), 1);
            let f = search(&env, req(&id, Some(&db), "😀", Mode::Contains, true)).await;
            assert_eq!(f.count("客户ID", "b"), 1);
            // utf8mb3 and a _bin column: case only when asked; binary compared as text.
            let f = search(&env, req(&id, Some(&db), "abc", Mode::Exact, false)).await;
            assert_eq!(f.count("客户ID", "u3"), 2);
            let f = search(&env, req(&id, Some(&db), "case", Mode::Exact, false)).await;
            assert_eq!(f.count("客户ID", "b"), 2, "a _bin column without case");
            let f = search(&env, req(&id, Some(&db), "case", Mode::Exact, true)).await;
            assert_eq!(f.count("客户ID", "b"), 1);
            let f = search(&env, req(&id, Some(&db), "bin:", Mode::Contains, false)).await;
            assert_eq!(f.count("客户ID", "vb"), 1);
            every_filter_shows_its_count(&env, &id, &db, &f).await;
            // Escapes, numbers, dates, enum, JSON.
            let f = search(&env, req(&id, Some(&db), "50%_x!", Mode::Contains, false)).await;
            assert_eq!(f.count("客户ID", "l"), 1);
            let f = search(&env, req(&id, Some(&db), "42", Mode::Exact, false)).await;
            assert_eq!((f.count("客户ID", "n"), f.count("客户ID", "p")), (1, 1));
            let f = search(&env, req(&id, Some(&db), "3.14", Mode::Exact, false)).await;
            assert_eq!(f.count("客户ID", "p"), 1);
            let f = search(&env, req(&id, Some(&db), "2024-01-02", Mode::Exact, false)).await;
            assert_eq!((f.count("客户ID", "d"), f.count("客户ID", "dt")), (1, 1));
            every_filter_shows_its_count(&env, &id, &db, &f).await;
            let f = search(&env, req(&id, Some(&db), "PAID", Mode::Exact, false)).await;
            assert_eq!(f.count("客户ID", "e"), 1);
            let f = search(&env, req(&id, Some(&db), "深圳", Mode::Contains, false)).await;
            assert_eq!(f.count("客户ID", "j"), 1, "{test}: JSON (MariaDB: text) as text");
            every_filter_shows_its_count(&env, &id, &db, &f).await;
            // A backslash: the same with and without NO_BACKSLASH_ESCAPES.
            let f = search(&env, req(&id, Some(&db), "a\\b", Mode::Exact, false)).await;
            assert_eq!(f.count("客户ID", "b"), 1, "{test} nbe={nbe}: {:?}", f.hits);
            every_filter_shows_its_count(&env, &id, &db, &f).await;
            // Odd names.
            for (value, table, column) in [("a;b", "订单2", "备注"), ("o'brien", "订单2", "备注"), ("Привет", "Таблица", "Колонка"), ("quote", "a\"b'c", "x\"y"), ("长值", LONG_MY_TABLE, LONG_MY_COLUMN)] {
                let f = search(&env, req(&id, Some(&db), value, Mode::Exact, false)).await;
                assert_eq!(f.count(table, column), 1, "{test} {value}");
                every_filter_shows_its_count(&env, &id, &db, &f).await;
            }
            assert!(f_skipped_has(&search(&env, req(&id, Some(&db), "x", Mode::Contains, false)).await, "客户ID", "bl"));

            // A locked table (another session's LOCK TABLES … WRITE): not searched, the rest is.
            let mut locker = my(&url, Some(&db)).await;
            locker.query_drop("LOCK TABLES locked_t WRITE").await.unwrap();
            let mut r = req(&id, Some(&db), "MÜLLER", Mode::Exact, false);
            r.only = "locked_t,客户ID".into();
            let f = search(&env, r).await;
            assert!(matches!(f.why("locked_t"), Some(Why::Locked | Why::Timeout)), "{test}: {:?}", f.unsearched);
            assert_eq!(f.count("客户ID", "l"), 1);

            // Stop while waiting for the lock: KILL QUERY, connection closed, nothing left.
            let mut r = req(&id, Some(&db), "x", Mode::Contains, false);
            r.only = "locked_t".into();
            let cancel = Arc::new(AtomicBool::new(false));
            let c2 = cancel.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(1000)).await;
                c2.store(true, Ordering::Relaxed);
            });
            let started = Instant::now();
            let f = search_with(&env, r, &cancel).await;
            assert!(f.stopped && f.done == 0);
            assert!(started.elapsed() < Duration::from_secs(5), "{test}: {:?}", started.elapsed());
            let mut left: Vec<(u64,)> = Vec::new();
            for _ in 0..20 {
                left = admin
                    .lock()
                    .await
                    .query(format!("SELECT ID FROM information_schema.PROCESSLIST WHERE DB = '{db}' AND INFO LIKE '/* DBCubby find */%'"))
                    .await
                    .unwrap();
                if left.is_empty() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            assert!(left.is_empty(), "{test}: statements left {left:?}");
            locker.query_drop("UNLOCK TABLES").await.unwrap();
            drop(locker);
            drop(c);
        },
        async move {
            let mut a = a2.lock().await;
            let ids: Vec<(u64,)> = a.query(format!("SELECT ID FROM information_schema.PROCESSLIST WHERE DB = '{db2}' AND ID <> CONNECTION_ID()")).await.unwrap_or_default();
            for (i,) in ids {
                let _ = a.query_drop(format!("KILL {i}")).await;
            }
            a.query_drop(format!("DROP DATABASE IF EXISTS `{db2}`")).await.unwrap();
        },
    )
    .await;
}

fn f_skipped_has(f: &Found, table: &str, column: &str) -> bool {
    f.skipped.iter().any(|s| s.table == table && s.column == column)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mysql8_whole_database() {
    mysql_on("TEST_MYSQL_ROOT_URL", "mysql8_whole_database", false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mariadb_whole_database() {
    mysql_on("TEST_MARIADB_URL", "mariadb_whole_database", false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mysql57_whole_database() {
    mysql_on("TEST_MYSQL57_URL", "mysql57_whole_database", false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mysql_no_backslash_escapes() {
    mysql_on("TEST_MYSQL_NBE_URL", "mysql_no_backslash_escapes", true).await;
}

// ---- SQLite -------------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sqlite_whole_file() {
    let env = Env::new();
    let file = env.dir.join("v117_find.sqlite");
    let long = "长".repeat(200);
    {
        let c = rusqlite::Connection::open(&file).unwrap();
        c.execute_batch(&format!(
            r#"
            CREATE TABLE "客户ID" (id INTEGER PRIMARY KEY, "名字" TEXT, n INTEGER, p DECIMAL(10,2), f REAL, untyped, d DATETIME, b BLOB);
            INSERT INTO "客户ID" VALUES (1, 'ÄRGER', 42, 42.0, 0.5, 'x', '2024-01-02 10:00:00', x'00'), (2, 'ärger', 7, 3.14, 1.0, 42, NULL, NULL),
                (3, '50%_x!', 0, 0, 0, NULL, NULL, NULL), (4, 'a;b', 0, 0, 0, NULL, NULL, NULL);
            CREATE TABLE "😀表" ("列😀" TEXT COLLATE NOCASE);
            INSERT INTO "😀表" VALUES ('Case'), ('case');
            CREATE TABLE "{long}" ("{long}" TEXT);
            INSERT INTO "{long}" VALUES ('长值');
            CREATE TABLE big (v TEXT);
            WITH RECURSIVE s(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM s WHERE i < 600000) INSERT INTO big SELECT 'row ' || i || ' ' || hex(randomblob(16)) FROM s;
            "#
        ))
        .unwrap();
    }
    let before = std::fs::read(&file).unwrap();
    let mut cfg = config(DbKind::Sqlite);
    cfg.file_path = Some(file.to_string_lossy().into_owned());
    let id = env.add(cfg, None).await;
    let main = Some("main");

    // Unicode case (SQLite's own lower() only knows A–Z); the filter works in the table tab.
    let f = search(&env, req(&id, main, "ärger", Mode::Exact, false)).await;
    assert_eq!(f.count("客户ID", "名字"), 2, "{:?}", f.hits);
    // Opened from a connection not connected yet: no database sent, the file's.
    let f = search(&env, req(&id, None, "ärger", Mode::Exact, false)).await;
    assert_eq!(f.count("客户ID", "名字"), 2, "{:?}", f.hits);
    every_filter_shows_its_count(&env, &id, "main", &f).await;
    let f = search(&env, req(&id, main, "ärger", Mode::Exact, true)).await;
    assert_eq!(f.count("客户ID", "名字"), 1);
    // A NOCASE column still compares with case when asked.
    let f = search(&env, req(&id, main, "case", Mode::Exact, true)).await;
    assert_eq!(f.count("😀表", "列😀"), 1);
    every_filter_shows_its_count(&env, &id, "main", &f).await;
    let f = search(&env, req(&id, main, "50%_x!", Mode::Contains, false)).await;
    assert_eq!(f.count("客户ID", "名字"), 1);
    let f = search(&env, req(&id, main, "a;b", Mode::Exact, false)).await;
    assert_eq!(f.count("客户ID", "名字"), 1);
    every_filter_shows_its_count(&env, &id, "main", &f).await;
    let f = search(&env, req(&id, main, "42", Mode::Exact, false)).await;
    assert_eq!((f.count("客户ID", "n"), f.count("客户ID", "p"), f.count("客户ID", "untyped")), (1, 1, 1));
    every_filter_shows_its_count(&env, &id, "main", &f).await;
    let f = search(&env, req(&id, main, "2024-01-02 10:00:00", Mode::Exact, false)).await;
    assert_eq!(f.count("客户ID", "d"), 1);
    let f = search(&env, req(&id, main, "长值", Mode::Exact, false)).await;
    assert_eq!(f.count(&long, &long), 1);
    every_filter_shows_its_count(&env, &id, "main", &f).await;
    assert!(f_skipped_has(&f, "客户ID", "b"));

    // Stop in the middle of the big table: interrupted at once.
    let mut r = req(&id, main, "zzz-not-there", Mode::Contains, false);
    r.only = "big".into();
    let cancel = Arc::new(AtomicBool::new(false));
    let c2 = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(30)).await;
        c2.store(true, Ordering::Relaxed);
    });
    let started = Instant::now();
    let f = search_with(&env, r, &cancel).await;
    assert!(f.stopped && f.done == 0, "{f:?}");
    assert!(started.elapsed() < Duration::from_secs(2));

    assert_eq!(std::fs::read(&file).unwrap(), before, "the file is unchanged");

    // A copy of the sample database (the original is never touched).
    let sample = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../examples/sample.sqlite");
    let copy = env.dir.join("sample_copy.sqlite");
    std::fs::copy(&sample, &copy).unwrap();
    let mut cfg = config(DbKind::Sqlite);
    cfg.file_path = Some(copy.to_string_lossy().into_owned());
    let sid = env.add(cfg, None).await;
    let f = search(&env, req(&sid, main, "a", Mode::Contains, false)).await;
    assert!(f.total > 0 && f.done == f.total && f.unsearched.is_empty(), "{f:?}");
    every_filter_shows_its_count(&env, &sid, "main", &f).await;
}

// ---- MongoDB ------------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mongo_sampled_fields() {
    use mongodb::bson::{doc, oid::ObjectId, Document};
    let Some(url) = var("TEST_MONGO_URL") else {
        return skipped("mongo_sampled_fields", "TEST_MONGO_URL not set");
    };
    let (uri, password) = db_client_lib::drivers::mongodb::split_uri_password(&url);
    let dbname = format!("v117_find_{}", short());
    let client = mongodb::Client::with_uri_str(&url).await.unwrap();
    let db = client.database(&dbname);
    let env = Env::new();
    with_cleanup(
        async {
            let oid = ObjectId::parse_str("507f1f77bcf86cd799439011").unwrap();
            let c = db.collection::<Document>("客户");
            c.insert_many(vec![
                doc! { "_id": oid, "name": "张三", "addr": { "city": "北京" }, "tags": ["vip", "a.b(c)"], "items": [{ "sku": "S-42", "qty": 42 }], "n": 42_i64 },
                doc! { "name": "李四", "addr": { "city": "北京市" }, "n": 42.0 },
                doc! { "name": "王五", "code": "42" },
            ])
            .await
            .unwrap();
            // A field only in the middle of a big collection: outside the sample.
            let big = db.collection::<Document>("big");
            let docs: Vec<Document> = (0..400).map(|i| if i == 200 { doc! { "i": i, "rare": "只在中间" } } else { doc! { "i": i } }).collect();
            big.insert_many(docs).await.unwrap();
            let mut cfg = config(DbKind::Mongodb);
            cfg.uri = Some(uri.clone());
            cfg.database = Some(dbname.clone());
            let id = env.add(cfg, password.clone()).await;
            let d = Some(dbname.as_str());

            let f = search(&env, req(&id, d, "北京", Mode::Contains, false)).await;
            assert_eq!(f.count("客户", "addr.city"), 2);
            // Opened from a connection not connected yet: no database sent, the
            // connection's own searched.
            let f = search(&env, req(&id, None, "北京", Mode::Contains, false)).await;
            assert_eq!(f.count("客户", "addr.city"), 2);
            assert_eq!(f.hit("客户", "addr.city").unwrap().kind, HitKind::Field);
            let f = search(&env, req(&id, d, "北京", Mode::Exact, false)).await;
            assert_eq!(f.count("客户", "addr.city"), 1);
            // A number matches int, long and double, and the same text.
            let f = search(&env, req(&id, d, "42", Mode::Exact, false)).await;
            assert_eq!((f.count("客户", "n"), f.count("客户", "items.qty"), f.count("客户", "code")), (2, 1, 1));
            // In arrays, regex characters as themselves.
            let f = search(&env, req(&id, d, "A.B(C)", Mode::Exact, false)).await;
            assert_eq!(f.count("客户", "tags"), 1);
            let f = search(&env, req(&id, d, "a.b(", Mode::Contains, true)).await;
            assert_eq!(f.count("客户", "tags"), 1);
            let f = search(&env, req(&id, d, "s-42", Mode::Exact, false)).await;
            assert_eq!(f.count("客户", "items.sku"), 1);
            let f = search(&env, req(&id, d, "507F1F77BCF86CD799439011", Mode::Exact, false)).await;
            assert_eq!(f.count("客户", "_id"), 1);
            // Each hit's filter, run as the collection page runs it, finds the same documents.
            for h in &f.hits {
                let filter = db_client_lib::drivers::mongodb::shell::parse_document(&h.filter, "filter").unwrap();
                assert_eq!(db.collection::<Document>(&h.table).count_documents(filter).await.unwrap(), h.count);
            }
            // Outside the sample: not found, and the result says what was sampled.
            let f = search(&env, req(&id, d, "只在中间", Mode::Exact, false)).await;
            assert!(f.hits.is_empty());
            assert_eq!(f.sampled.as_ref().and_then(|s| s.docs_per_collection), Some(200));
            assert_eq!(f.done, f.total);
            assert_eq!(c.count_documents(doc! {}).await.unwrap(), 3, "nothing written");
        },
        async {
            let _ = db.drop().await;
        },
    )
    .await;
}

// ---- Redis --------------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn redis_names_and_values() {
    use redis::AsyncCommands;
    let Some(url) = var("TEST_REDIS_URL") else {
        return skipped("redis_names_and_values", "TEST_REDIS_URL not set");
    };
    use redis::IntoConnectionInfo;
    let info = url.as_str().into_connection_info().unwrap();
    let redis::ConnectionAddr::Tcp(host, port) = info.addr().clone() else { panic!("plain TCP expected") };
    let client = redis::Client::open(url.as_str()).unwrap();
    let mut c = client.get_multiplexed_async_connection().await.unwrap();
    // An empty database of its own (never searching or touching someone's keys).
    let mut db = None;
    for i in (8..16).rev() {
        redis::cmd("SELECT").arg(i).query_async::<()>(&mut c).await.unwrap();
        let n: u64 = redis::cmd("DBSIZE").query_async(&mut c).await.unwrap();
        if n == 0 {
            db = Some(i);
            break;
        }
    }
    let db = db.expect("an empty Redis database among 8–15");
    let keys = ["v117:user:ABC", "v117:会话:1", "v117:a*b?[c]", "v117:h", "v117:l", "v117:s", "v117:z", "v117:x"];
    let env = Env::new();
    with_cleanup(
        async {
            let _: () = c.set("v117:user:ABC", "1").await.unwrap();
            let _: () = c.set("v117:会话:1", "token-深圳").await.unwrap();
            let _: () = c.set("v117:a*b?[c]", "x").await.unwrap();
            let _: () = c.hset("v117:h", "city", "深圳").await.unwrap();
            let _: () = c.rpush("v117:l", "Ärger").await.unwrap();
            let _: () = c.sadd("v117:s", "member-1").await.unwrap();
            let _: () = c.zadd("v117:z", "zmember", 1).await.unwrap();
            let _: String = redis::cmd("XADD").arg("v117:x").arg("*").arg("f").arg("流值").query_async(&mut c).await.unwrap();
            let mut cfg = config(DbKind::Redis);
            cfg.host = Some(host.clone());
            cfg.port = Some(port);
            let id = env.add(cfg, info.redis_settings().password().map(str::to_owned)).await;
            let dbs = db.to_string();
            let d = Some(dbs.as_str());

            let f = search(&env, req(&id, d, "user:abc", Mode::Contains, false)).await;
            assert!(f.hits.iter().any(|h| h.kind == HitKind::KeyName && h.table == "v117:user:ABC"), "{:?}", f.hits);
            assert_eq!(f.sampled.as_ref().and_then(|s| s.names_complete), Some(true));
            let f = search(&env, req(&id, d, "user:abc", Mode::Contains, true)).await;
            assert!(!f.hits.iter().any(|h| h.kind == HitKind::KeyName));
            // Glob characters are themselves (exact with case: one TYPE).
            let f = search(&env, req(&id, d, "v117:a*b?[c]", Mode::Exact, true)).await;
            assert_eq!(f.hits.iter().filter(|h| h.kind == HitKind::KeyName).count(), 1);
            let f = search(&env, req(&id, d, "*B?[C]", Mode::Contains, false)).await;
            assert_eq!(f.hits.iter().filter(|h| h.kind == HitKind::KeyName).map(|h| h.table.as_str()).collect::<Vec<_>>(), vec!["v117:a*b?[c]"]);
            // Values of every type; letters outside A–Z without case.
            for (v, key) in [("深圳", "v117:h"), ("ärger", "v117:l"), ("member-1", "v117:s"), ("zmember", "v117:z"), ("流值", "v117:x"), ("token-深圳", "v117:会话:1")] {
                let f = search(&env, req(&id, d, v, Mode::Exact, false)).await;
                assert!(f.hits.iter().any(|h| h.kind == HitKind::KeyValue && h.table == key), "{v}: {:?}", f.hits);
            }
            let f = search(&env, req(&id, d, "深圳", Mode::Contains, false)).await;
            let s = f.sampled.clone().unwrap();
            assert_eq!((s.keys_sampled, s.keys_total, s.items_per_key), (Some(8), Some(8), Some(100)));
            // Nothing written.
            let n: u64 = redis::cmd("DBSIZE").query_async(&mut c).await.unwrap();
            assert_eq!(n, 8);
            let v: String = c.hget("v117:h", "city").await.unwrap();
            assert_eq!(v, "深圳");
            // Opened from a connection not connected yet (1.17.0 searched db 0 instead of the
            // connection's, "0 found"): no database sent, the connection's own searched.
            let mut own = config(DbKind::Redis);
            own.host = Some(host.clone());
            own.port = Some(port);
            own.database = Some(dbs.clone());
            let own_id = env.add(own, info.redis_settings().password().map(str::to_owned)).await;
            let f = search(&env, req(&own_id, None, "深圳", Mode::Exact, false)).await;
            assert!(f.hits.iter().any(|h| h.kind == HitKind::KeyValue && h.table == "v117:h"), "{:?}", f.hits);
            let f = search(&env, req(&own_id, Some(""), "token-深圳", Mode::Exact, false)).await;
            assert!(f.hits.iter().any(|h| h.kind == HitKind::KeyValue && h.table == "v117:会话:1"), "{:?}", f.hits);
            // A name that isn't a number: refused, never db 0.
            let f = search_with(&env, req(&own_id, Some("db7x"), "深圳", Mode::Exact, false), &AtomicBool::new(false)).await;
            assert!(f.error.as_deref().is_some_and(|e| e.contains("7x")), "{:?}", f.error);
        },
        async {
            let mut c = client.get_multiplexed_async_connection().await.unwrap();
            redis::cmd("SELECT").arg(db).query_async::<()>(&mut c).await.unwrap();
            let _: Result<(), _> = c.del(&keys[..]).await;
        },
    )
    .await;
}
