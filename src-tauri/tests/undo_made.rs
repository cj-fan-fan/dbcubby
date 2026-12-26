//! Undoing a restore that made tables, collections or keys. What is written into them afterwards
//! may be nowhere else: "keep" leaves all of them, "delete" lists each with its rows, backs all
//! of it up before anything changes, and that backup brings it back as it was. Needs the `TEST_*`
//! servers; SQLite always runs. When one table changed after that backup, or can't go, all stay.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing, clippy::panic)]

mod backup_common;

use std::collections::BTreeMap;

use backup_common::*;
use db_client_lib::backup::before::Choice;
use db_client_lib::backup::model::{Entry, Op, Source};
use db_client_lib::backup::restore::{rows_to_delete, set_undo_lock_not_sent, Method, Outcome};
use db_client_lib::commands::backup::{backup_undo_in, backup_undo_preview_in, set_before_undo_drop};
use db_client_lib::drivers::DbKind;
use db_client_lib::store::config::{ConnectionConfig, Environment};
use mongodb::bson::{doc, Document};

type State = BTreeMap<String, Vec<String>>;

/// Every table of the database: definition and rows.
async fn everything(t: &Tab<'_>, kind: DbKind) -> State {
    let tables = match kind {
        DbKind::Mysql => "SELECT TABLE_NAME FROM information_schema.TABLES WHERE TABLE_SCHEMA = DATABASE()",
        DbKind::Postgres => "SELECT relname FROM pg_class WHERE relkind IN ('r', 'p') AND relnamespace = 'public'::regnamespace",
        _ => "SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%'",
    };
    let mut out = State::new();
    for r in t.rows(tables).await {
        let name = &r[0];
        let mut rows: Vec<String> = t.rows(&format!("SELECT * FROM {name}")).await.into_iter().map(|r| r.join("|")).collect();
        rows.sort();
        out.insert(format!("rows of {name}"), rows);
        let def = match kind {
            DbKind::Mysql => format!("SHOW CREATE TABLE {name}"),
            DbKind::Postgres => format!(
                "SELECT a.attname, format_type(a.atttypid, a.atttypmod), a.attnotnull, (SELECT string_agg(pg_get_constraintdef(c.oid), ', ' ORDER BY conname) FROM pg_constraint c WHERE c.conrelid = a.attrelid) \
                 FROM pg_attribute a WHERE a.attrelid = '{name}'::regclass AND a.attnum > 0 AND NOT a.attisdropped ORDER BY a.attnum"
            ),
            _ => format!("SELECT type, name, sql FROM sqlite_master WHERE tbl_name = '{name}' ORDER BY 1, 2"),
        };
        out.insert(format!("definition of {name}"), t.rows(&def).await.into_iter().map(|r| r.join("|")).collect());
    }
    out
}

fn ids(env: &Env, id: &str) -> Vec<String> {
    env.list(id).into_iter().map(|e| e.id).collect()
}

fn find(env: &Env, id: &str, backup: &str) -> Entry {
    env.list(id).into_iter().find(|e| e.id == backup).expect("the backup is in the list")
}

/// Both tables are dropped and come back with a restore that also puts a third one right; then
/// rows are written into them that no backup has. `p` ← `c` is a foreign key; `c`, made first, is
/// empty then (SQLite adds no row to it while `p` is missing).
async fn relational(kind: DbKind) {
    own_db(kind, "undo_made", async |env, id, _| {
        let t = env.tab(id).await;
        for s in [
            "CREATE TABLE kept (id INTEGER PRIMARY KEY, v VARCHAR(20))",
            "INSERT INTO kept VALUES (1, 'a'), (2, 'b')",
            "CREATE TABLE p (id INTEGER PRIMARY KEY, v VARCHAR(20))",
            "INSERT INTO p VALUES (1, 'old'), (2, 'old')",
            "CREATE TABLE c (id INTEGER PRIMARY KEY, p INTEGER, FOREIGN KEY (p) REFERENCES p (id))",
        ] {
            t.ok(s).await;
        }
        let snap = db_client_lib::commands::backup::backup_snapshot_now_in(&env.state, id).await.unwrap();
        for s in ["DROP TABLE c", "DROP TABLE p", "UPDATE kept SET v = 'changed'"] {
            t.run_backup(s, Choice::Skip).await.unwrap();
        }
        let was_before_restore = everything(&t, kind).await;
        let out = env.restore(&env.request(id, &snap)).await;
        let before = out.before_id.unwrap();
        for s in ["INSERT INTO p VALUES (3, 'new'), (4, 'new')", "INSERT INTO c VALUES (1, 1), (2, 3)"] {
            t.run_backup(s, Choice::Skip).await.unwrap();
        }
        let now = everything(&t, kind).await;

        // Keep: neither goes, and both the preview and the result say so.
        let p = backup_undo_preview_in(&env.state, id, &before, false).await.unwrap();
        let method = |p: &db_client_lib::backup::restore::Preview, n: &str| p.tables.iter().find(|t| t.name == n).map(|t| (t.method, t.new_rows)).unwrap();
        assert_eq!((method(&p, "p"), method(&p, "c")), ((Method::Leave, None), (Method::Leave, None)), "{kind:?}");
        assert_eq!(rows_to_delete(&p), 0, "{kind:?}");
        let out = backup_undo_in(&env.state, id, &before, false, None, Some(0), false).await.unwrap_or_else(|e| panic!("{kind:?}: {e}"));
        let left: Vec<_> = out.tables.iter().filter(|t| t.method == Method::Leave).collect();
        assert_eq!((left.len(), out.dropped_id), (2, None), "{kind:?}: {:?}", out.tables);
        let after = everything(&t, kind).await;
        for k in now.keys().filter(|k| !k.ends_with("kept")) {
            assert_eq!(after.get(k), now.get(k), "{kind:?}: {k}");
        }
        assert_eq!(after["rows of kept"], was_before_restore["rows of kept"], "{kind:?}");
        // (Back to before that undo.)
        t.run_backup("UPDATE kept SET v = 'a' WHERE id = 1", Choice::Skip).await.unwrap();
        t.run_backup("UPDATE kept SET v = 'b' WHERE id = 2", Choice::Skip).await.unwrap();
        assert_eq!(everything(&t, kind).await, now, "{kind:?}");

        // Delete: each is listed with its rows, and they are part of the number to confirm.
        let p = backup_undo_preview_in(&env.state, id, &before, true).await.unwrap();
        assert_eq!((method(&p, "p"), method(&p, "c")), ((Method::Drop, Some(4)), (Method::Drop, Some(2))), "{kind:?}");
        assert_eq!(rows_to_delete(&p), 6, "{kind:?}");
        // A row more since: nothing happens, and nothing is backed up either.
        t.run_backup("INSERT INTO c VALUES (3, 4)", Choice::Skip).await.unwrap();
        let (now, entries) = (everything(&t, kind).await, ids(env, id));
        for n in [None, Some(0), Some(6)] {
            let e = backup_undo_in(&env.state, id, &before, true, None, n, false).await.unwrap_err();
            assert_eq!(e.code.as_deref(), Some("BACKUP_CONFIRM_ROWS"), "{kind:?} {n:?}: {e}");
            assert_eq!((everything(&t, kind).await, ids(env, id)), (now.clone(), entries.clone()), "{kind:?} {n:?}");
        }
        // No backup, no undo: also what would only be put back isn't touched.
        env.break_backups(true);
        let e = backup_undo_in(&env.state, id, &before, true, None, Some(7), false).await.unwrap_err();
        env.break_backups(false);
        assert_eq!(everything(&t, kind).await, now, "{kind:?}: {e}");

        let out = backup_undo_in(&env.state, id, &before, true, None, Some(7), false).await.unwrap_or_else(|e| panic!("{kind:?}: {e} {:?}", e.detail));
        assert_eq!(everything(&t, kind).await, was_before_restore, "{kind:?}");
        let gone: BTreeMap<_, _> = out.tables.iter().filter(|t| t.method == Method::Drop).map(|t| (t.id.rsplit('.').next().unwrap().to_owned(), t.deleted)).collect();
        assert_eq!(gone, BTreeMap::from([("c".to_owned(), 3), ("p".to_owned(), 4)]), "{kind:?}");
        // The backup made first has what went; with the one of `kept` all is as before the undo.
        let saved = find(env, id, out.dropped_id.as_deref().unwrap());
        assert!(matches!(saved.source, Source::BeforeChange { op: Op::DropTable, .. }));
        let kept = find(env, id, out.before_id.as_deref().unwrap());
        assert!(saved.created_ms <= kept.created_ms, "{kind:?}: backed up before anything changed");
        for e in [&kept, &saved] {
            env.restore(&env.request(id, e)).await;
        }
        assert_eq!(everything(&t, kind).await, now, "{kind:?}: restored");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sqlite() {
    relational(DbKind::Sqlite).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn postgres() {
    relational(DbKind::Postgres).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mysql() {
    relational(DbKind::Mysql).await;
}

/// Only made tables, nothing to put back: the same questions as any restore are asked.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn nothing_to_put_back_still_asks() {
    let env = Env::new();
    let id = env.sqlite_conn().await;
    let t = env.tab(&id).await;
    for s in ["CREATE TABLE t (id INTEGER PRIMARY KEY)", "INSERT INTO t VALUES (1)"] {
        t.ok(s).await;
    }
    t.run_backup("DROP TABLE t", Choice::Auto).await.unwrap();
    let before = env.restore(&env.request(&id, &env.last(&id))).await.before_id.unwrap();
    assert!(find(&env, &id, &before).tables.is_empty());
    let cfg = env.state.store.get(&id).await.unwrap();
    let asks = async |what: &str| {
        for del in [true, false] {
            let p = backup_undo_preview_in(&env.state, &id, &before, del).await.unwrap();
            assert_eq!(p.confirm_name.as_deref(), Some(cfg.name.as_str()), "{what}");
            let n = Some(rows_to_delete(&p));
            let e = backup_undo_in(&env.state, &id, &before, del, None, n, false).await.unwrap_err();
            assert_eq!(e.code.as_deref(), Some("BACKUP_CONFIRM"), "{what}: {e}");
        }
    };
    env.add(ConnectionConfig { environment: Environment::Prod, ..cfg.clone() }, None).await;
    asks("production").await;
    // The connection leads to another file now, which has a table of that name.
    let other = env.dir.join("other.sqlite");
    rusqlite::Connection::open(&other).unwrap().execute_batch("CREATE TABLE t (id INTEGER PRIMARY KEY); INSERT INTO t VALUES (7)").unwrap();
    env.add(ConnectionConfig { file_path: Some(other.to_string_lossy().into_owned()), ..cfg.clone() }, None).await;
    asks("another place").await;
    assert_eq!(rusqlite::Connection::open(&other).unwrap().query_row("SELECT id FROM t", [], |r| r.get::<_, i64>(0)).unwrap(), 7);
}

/// What can't go stays, like dropping it by hand: a view (PostgreSQL) needs it, and all stay.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_view_on_it_stops_the_drop() {
    own_db(DbKind::Postgres, "a_view_on_it", async |env, id, _| {
        let t = env.tab(id).await;
        for s in ["CREATE TABLE t (id int PRIMARY KEY)", "INSERT INTO t VALUES (1)"] {
            t.ok(s).await;
        }
        t.run_backup("DROP TABLE t", Choice::Auto).await.unwrap();
        let before = env.restore(&env.request(id, &env.last(id))).await.before_id.unwrap();
        t.ok("CREATE VIEW v AS SELECT id FROM t").await;
        let out = backup_undo_in(&env.state, id, &before, true, None, Some(1), false).await.unwrap();
        let why = all_stay(&out, &["t"]);
        assert!(why.contains("有一张删不掉") && why.contains("所以恢复时建的表都留着，没有删（public.t）") && why.contains("别的也都没改"), "{why}");
        assert_eq!(t.rows("SELECT id FROM v").await, [["1"]]);
    })
    .await;
}

/// Partitions go with their table, also ones the restore didn't make: listed and backed up too.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn partitions_go_along() {
    own_db(DbKind::Postgres, "partitions_go_along", async |env, id, _| {
        let t = env.tab(id).await;
        for s in ["CREATE TABLE m (id int, at int, PRIMARY KEY (id, at)) PARTITION BY RANGE (at)", "CREATE TABLE m1 PARTITION OF m FOR VALUES FROM (0) TO (10)", "INSERT INTO m VALUES (1, 1)"] {
            t.ok(s).await;
        }
        t.run_backup("DROP TABLE m", Choice::Auto).await.unwrap();
        let before = env.restore(&env.request(id, &env.last(id))).await.before_id.unwrap();
        // (The restore makes ordinary tables; somebody partitioned it again.)
        for s in ["DROP TABLE IF EXISTS m1", "DROP TABLE m", "CREATE TABLE m (id int, at int, PRIMARY KEY (id, at)) PARTITION BY RANGE (at)", "CREATE TABLE m2 PARTITION OF m FOR VALUES FROM (10) TO (20)", "INSERT INTO m VALUES (2, 11), (3, 12)"] {
            t.ok(s).await;
        }
        let p = backup_undo_preview_in(&env.state, id, &before, true).await.unwrap();
        assert_eq!(p.tables.iter().find(|t| t.name == "m2").map(|t| (t.method, t.new_rows)), Some((Method::Drop, Some(2))), "{:?}", p.tables);
        let out = backup_undo_in(&env.state, id, &before, true, None, Some(rows_to_delete(&p)), false).await.unwrap();
        assert_eq!(t.rows("SELECT count(*) FROM pg_class WHERE relname IN ('m', 'm1', 'm2')").await, [["0"]]);
        let saved = find(env, id, out.dropped_id.as_deref().unwrap());
        assert_eq!(saved.tables.iter().find(|t| t.name == "m2").map(|t| t.rows), Some(2));
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mongo() {
    let Some((cfg, pw, url)) = mongo_from_env() else { return skipped("undo_made mongo", "TEST_MONGO_URL not set") };
    let env = Env::new();
    let id = env.add(cfg, pw).await;
    let client = mongodb::Client::with_uri_str(&url).await.unwrap();
    let name = format!("win_{}", short());
    let db = client.database(&name);
    let (made, kept) = (db.collection::<Document>("made"), db.collection::<Document>("kept"));
    let all = async || {
        let mut out = BTreeMap::new();
        for c in db.list_collection_names().await.unwrap() {
            use futures_util::TryStreamExt;
            let mut docs: Vec<String> = db.collection::<Document>(&c).find(doc! {}).await.unwrap().try_collect::<Vec<_>>().await.unwrap().iter().map(|d| d.to_string()).collect();
            docs.sort();
            out.insert(c, docs);
        }
        out
    };
    made.insert_many([doc! {"_id": 1, "v": "old"}]).await.unwrap();
    kept.insert_many([doc! {"_id": 1, "v": "old"}]).await.unwrap();
    let by = env.state.saved(&id).await.unwrap();
    db_client_lib::commands::backup::backup_colls(&env.state, db_client_lib::state::By::Saved(&by), &name, None, Op::DropCollection, None, Choice::Auto).await.unwrap().unwrap();
    let e = env.last(&id);
    made.drop().await.unwrap();
    kept.update_one(doc! {"_id": 1}, doc! {"$set": {"v": "changed"}}).await.unwrap();
    let was_before_restore = all().await;
    let before = env.restore(&env.request(&id, &e)).await.before_id.unwrap();
    made.insert_many([doc! {"_id": 2, "v": "new"}, doc! {"_id": 3, "v": "new"}]).await.unwrap();
    let now = all().await;

    let out = backup_undo_in(&env.state, &id, &before, false, None, Some(0), false).await.unwrap();
    assert!(out.tables.iter().any(|t| t.method == Method::Leave && t.id == format!("{name}.made")), "{:?}", out.tables);
    assert_eq!((&all().await["made"], &all().await["kept"]), (&now["made"], &was_before_restore["kept"]));
    kept.update_one(doc! {"_id": 1}, doc! {"$set": {"v": "old"}}).await.unwrap();
    assert_eq!(all().await, now);

    let p = backup_undo_preview_in(&env.state, &id, &before, true).await.unwrap();
    assert_eq!(p.tables.iter().find(|t| t.name == "made").map(|t| (t.method, t.new_rows)), Some((Method::Drop, Some(3))));
    let e = backup_undo_in(&env.state, &id, &before, true, None, Some(rows_to_delete(&p) - 1), false).await.unwrap_err();
    assert_eq!(e.code.as_deref(), Some("BACKUP_CONFIRM_ROWS"), "{e}");
    assert_eq!(all().await, now);
    let out = backup_undo_in(&env.state, &id, &before, true, None, Some(rows_to_delete(&p)), false).await.unwrap();
    assert_eq!(all().await, was_before_restore);
    for b in [out.before_id.unwrap(), out.dropped_id.unwrap()] {
        env.restore(&env.request(&id, &find(&env, &id, &b))).await;
    }
    assert_eq!(all().await, now);
    db.drop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn redis_keys() {
    let Some((cfg, pw, _)) = redis_from_env() else { return skipped("undo_made redis", "TEST_REDIS_URL not set") };
    let env = Env::new();
    let id = env.add(cfg, pw).await;
    let conn = env.state.open_dedicated(&id, None).await.unwrap();
    let kv = conn.key_value().unwrap().clone();
    let (db, k) = (13u32, format!("win_{}", short()));
    let run = async |line: String| format!("{:?}", kv.command(db, &line).await.unwrap().reply);
    let all = async || {
        let mut v = Vec::new();
        for (n, cmd) in [("list", "LRANGE"), ("kept", "GET")] {
            v.push(run(format!("{cmd} {k}:{n}{}", if cmd == "GET" { "" } else { " 0 -1" })).await);
        }
        v
    };
    run(format!("RPUSH {k}:list old")).await;
    run(format!("SET {k}:kept old")).await;
    let cfg = env.state.store.get(&id).await.unwrap();
    let keys = ["list", "kept"].map(|n| format!("{k}:{n}").into_bytes()).to_vec();
    db_client_lib::commands::backup::before_redis(&env.state, &cfg, &kv, db, Some(keys), false, Op::RedisWrite, None, Choice::Auto).await.unwrap().unwrap();
    let e = env.last(&id);
    run(format!("DEL {k}:list")).await;
    run(format!("SET {k}:kept changed")).await;
    let was_before_restore = all().await;
    let before = env.restore(&env.request(&id, &e)).await.before_id.unwrap();
    run(format!("RPUSH {k}:list new new")).await;
    let now = all().await;

    let out = backup_undo_in(&env.state, &id, &before, false, None, Some(0), false).await.unwrap();
    assert!(out.tables.iter().any(|t| t.method == Method::Leave && t.id == format!("db{db}:{k}:list")), "{:?}", out.tables);
    assert_eq!((&all().await[0], &all().await[1]), (&now[0], &was_before_restore[1]));
    run(format!("SET {k}:kept old")).await;
    assert_eq!(all().await, now);

    let p = backup_undo_preview_in(&env.state, &id, &before, true).await.unwrap();
    assert_eq!(p.tables.iter().find(|t| t.method == Method::Drop).map(|t| (t.name.clone(), t.new_rows)), Some((format!("{k}:list"), Some(3))));
    // One more since: not the number that was confirmed.
    run(format!("RPUSH {k}:list late")).await;
    let e = backup_undo_in(&env.state, &id, &before, true, None, Some(rows_to_delete(&p)), false).await.unwrap_err();
    assert_eq!(e.code.as_deref(), Some("BACKUP_CONFIRM_ROWS"), "{e}");
    let now = all().await;
    assert!(now[0].contains("late"), "{now:?}");
    let out = backup_undo_in(&env.state, &id, &before, true, None, Some(rows_to_delete(&p) + 1), false).await.unwrap();
    assert_eq!(all().await, was_before_restore);
    for b in [out.before_id.unwrap(), out.dropped_id.unwrap()] {
        env.restore(&env.request(&id, &find(&env, &id, &b))).await;
    }
    assert_eq!(all().await, now);
    for n in ["list", "kept"] {
        run(format!("DEL {k}:{n}")).await;
    }
    let _ = conn.base().close().await;
}

/// The address changes between the backup and the rest: neither database is touched, and the
/// backup that was made is of the first.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_connection_changes_while_it_is_backed_up() {
    let env = Env::new();
    let id = env.sqlite_conn().await;
    let t = env.tab(&id).await;
    t.ok("CREATE TABLE t (id INTEGER PRIMARY KEY, v TEXT)").await;
    t.run_backup("DROP TABLE t", Choice::Auto).await.unwrap();
    let before = env.restore(&env.request(&id, &env.last(&id))).await.before_id.unwrap();
    t.ok("WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 60000) INSERT INTO t SELECT i, hex(randomblob(400)) FROM n").await;
    let cfg = env.state.store.get(&id).await.unwrap();
    let a = cfg.file_path.clone().unwrap();
    let b = env.dir.join("b.sqlite");
    rusqlite::Connection::open(&b).unwrap().execute_batch("CREATE TABLE t (id INTEGER PRIMARY KEY, v TEXT); INSERT INTO t VALUES (1, 'b')").unwrap();
    let p = backup_undo_preview_in(&env.state, &id, &before, true).await.unwrap();
    let entries = env.list(&id).len();
    let undo = backup_undo_in(&env.state, &id, &before, true, None, Some(rows_to_delete(&p)), false);
    let tmp = env.state.backups.store.tmp_dir();
    // At the latest before the delete, which is held until the change is saved: on a busy machine
    // the backup can be done before its file is seen growing.
    let (there, mut arrived) = tokio::sync::mpsc::unbounded_channel::<()>();
    let go = std::sync::Arc::new(tokio::sync::Notify::new());
    let wait = go.clone();
    set_before_undo_drop(&id, Some(std::sync::Arc::new(move || {
        let (there, wait) = (there.clone(), wait.clone());
        Box::pin(async move {
            let _ = there.send(());
            wait.notified().await;
        })
    })));
    let change = async {
        // The backup is being written once its file has grown (the file's own size: on Windows
        // the directory listing says 0 while it is being written).
        for _ in 0..2000 {
            if arrived.try_recv().is_ok() || std::fs::read_dir(&tmp).is_ok_and(|d| d.flatten().any(|f| std::fs::metadata(f.path()).is_ok_and(|m| m.len() > 50_000))) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        }
        env.state.store.upsert(ConnectionConfig { file_path: Some(b.to_string_lossy().into_owned()), ..cfg.clone() }).await.unwrap();
        go.notify_one();
    };
    let (r, ()) = tokio::join!(undo, change);
    set_before_undo_drop(&id, None);
    let e = r.unwrap_err();
    assert_eq!(e.code.as_deref(), Some("CONNECTION_CHANGED"), "{e}");
    let count = |f: &str| rusqlite::Connection::open(f).unwrap().query_row("SELECT count(*) FROM t", [], |r| r.get::<_, i64>(0)).unwrap();
    assert_eq!((count(&a), count(&b.to_string_lossy())), (60000, 1));
    let list = env.list(&id);
    assert_eq!(list.len(), entries + 1);
    assert_eq!(list.iter().max_by_key(|e| e.created_ms).unwrap().origin.file.as_deref(), Some(a.as_str()));
}

/// Undoes with "delete", and lets somebody else change things right after the backup of what is to
/// go and before it goes.
async fn undo_until(env: &Env, id: &str, before: &str, change: impl std::future::Future<Output = ()>) -> db_client_lib::error::DbResult<Outcome> {
    let p = backup_undo_preview_in(&env.state, id, before, true).await.unwrap();
    let (there, mut arrived) = tokio::sync::mpsc::unbounded_channel::<()>();
    let go = std::sync::Arc::new(tokio::sync::Notify::new());
    let wait = go.clone();
    set_before_undo_drop(id, Some(std::sync::Arc::new(move || {
        let (there, wait) = (there.clone(), wait.clone());
        Box::pin(async move {
            let _ = there.send(());
            wait.notified().await;
        })
    })));
    let (out, ()) = tokio::join!(backup_undo_in(&env.state, id, before, true, None, Some(rows_to_delete(&p)), false), async {
        arrived.recv().await.unwrap();
        change.await;
        go.notify_one();
    });
    set_before_undo_drop(id, None);
    out
}

async fn undo_while(env: &Env, id: &str, before: &str, change: impl std::future::Future<Output = ()>) -> Outcome {
    undo_until(env, id, before, change).await.unwrap_or_else(|e| panic!("{e} {:?}", e.detail))
}

/// What became of each: the reason it was left, or `None` when it went.
fn fate(out: &Outcome) -> BTreeMap<String, Option<String>> {
    out.tables.iter().filter(|t| matches!(t.method, Method::Drop | Method::Leave)).map(|t| (t.id.rsplit('.').next().unwrap().to_owned(), t.why.clone())).collect()
}

/// None of them went: why it says so. `names`: all of them.
fn all_stay(out: &Outcome, names: &[&str]) -> String {
    let f = fate(out);
    assert_eq!(f, names.iter().map(|n| ((*n).to_owned(), None)).collect(), "{out:?}");
    assert!(out.tables.iter().all(|t| t.method != Method::Drop), "{out:?}");
    out.made_kept.clone().expect("it says why")
}

/// Puts `names` back after a backup of all and the drop of them, `kept` too; returns the backup
/// to undo that with.
async fn restored(env: &Env, id: &str, t: &Tab<'_>, names: &[&str]) -> String {
    let snap = db_client_lib::commands::backup::backup_snapshot_now_in(&env.state, id).await.unwrap();
    for n in names {
        t.run_backup(&format!("DROP TABLE {n}"), Choice::Skip).await.unwrap();
    }
    t.run_backup("UPDATE kept SET v = 'changed'", Choice::Skip).await.unwrap();
    env.restore(&env.request(id, &snap)).await.before_id.unwrap()
}

const KEPT: [&str; 2] = ["CREATE TABLE kept (id INTEGER PRIMARY KEY, v VARCHAR(20))", "INSERT INTO kept VALUES (1, 'a')"];

/// After the backup: a value changed in case only, a table without a key where one row is there
/// as often as another was, a column more. Each of these is named and all stay, also what nobody
/// touched, whatever is in it; `kept` is put back all the same. Changed by nobody, all go.
async fn changed_after_the_backup(kind: DbKind) {
    own_db(kind, "changed_after_the_backup", async |env, id, _| {
        let t = env.tab(id).await;
        let (types, values) = match kind {
            DbKind::Mysql => ("f FLOAT, d DOUBLE, n DECIMAL(20,10), b VARBINARY(9), j JSON, s TIMESTAMP(3) NULL, i BIT(7), g INT AS (id + 1)", "0.1, 1e-300, 1.10, x'00ff27', '{\"b\":1, \"a\":2}', '2024-03-31 01:30:00.5', b'1010101', DEFAULT"),
            DbKind::Postgres => ("f real, d float8, n numeric, b bytea, j jsonb, s timestamptz, i bit(7), g int[]", "0.1, 'NaN', 1.10, '\\x00ff27', '{\"b\":1, \"a\":2}', '2024-03-31 01:30:00.5+11', B'1010101', '{1,NULL}'"),
            _ => ("f REAL, d, n, b BLOB, j TEXT, s, i, g", "0.1, 1e-300, '1.10', x'00ff27', 'a' || char(0) || 'b', -0.0, 9223372036854775807, '1'"),
        };
        let made = [
            "CREATE TABLE cased (id INTEGER PRIMARY KEY, v VARCHAR(20))".to_owned(),
            "INSERT INTO cased VALUES (1, 'old'), (2, 'old')".into(),
            "CREATE TABLE twice (v VARCHAR(20))".into(),
            "INSERT INTO twice VALUES ('x'), ('x'), ('y'), (NULL)".into(),
            "CREATE TABLE wider (id INTEGER PRIMARY KEY)".into(),
            "INSERT INTO wider VALUES (1)".into(),
            format!("CREATE TABLE same (id INTEGER PRIMARY KEY, {types})"),
            format!("INSERT INTO same VALUES (1, {values})"),
            "INSERT INTO same (id) VALUES (2)".into(),
            "CREATE TABLE same_twice (v VARCHAR(20))".into(),
            "INSERT INTO same_twice VALUES ('x'), ('x'), (NULL), (NULL)".into(),
        ];
        for s in KEPT.into_iter().chain(made.iter().map(String::as_str)) {
            t.ok(s).await;
        }
        let names = ["cased", "twice", "wider", "same", "same_twice"];
        let before = restored(env, id, &t, &names).await;
        let changes = ["UPDATE cased SET v = 'OLD' WHERE id = 1", "DELETE FROM twice", "INSERT INTO twice VALUES ('x'), ('y'), ('y'), (NULL)", "ALTER TABLE wider ADD COLUMN more INTEGER", "UPDATE wider SET more = 7"];
        let out = undo_while(env, id, &before, async {
            for s in changes {
                t.run_backup(s, Choice::Skip).await.unwrap();
            }
        })
        .await;
        let why = all_stay(&out, &names);
        for n in names {
            let named = why.contains(&format!("{n} 在备份之后又变了"));
            assert_eq!(named, !n.starts_with("same"), "{kind:?} {n}: {why}");
        }
        assert!(why.contains("所以恢复时建的表都留着，没有删") && why.contains("已经回到恢复之前的样子"), "{kind:?}: {why}");
        let now = everything(&t, kind).await;
        assert_eq!(now["rows of cased"], ["1|OLD", "2|old"], "{kind:?}");
        assert_eq!(now["rows of twice"].len(), 4, "{kind:?}");
        assert_eq!(now["rows of wider"], ["1|7"], "{kind:?}");
        assert_eq!((now["rows of same"].len(), now["rows of same_twice"].len()), (2, 4), "{kind:?}");
        assert_eq!(now["rows of kept"], ["1|changed"], "{kind:?}");
        // Nobody writes this time: every value is found to be as it was backed up.
        let out = undo_while(env, id, &before, async {}).await;
        assert_eq!(fate(&out).into_values().flatten().count() + usize::from(out.made_kept.is_some()), 0, "{kind:?}: {out:?}");
        assert!(everything(&t, kind).await.keys().all(|k| k.ends_with(" of kept")), "{kind:?}");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn changed_after_the_backup_sqlite() {
    changed_after_the_backup(DbKind::Sqlite).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn changed_after_the_backup_postgres() {
    changed_after_the_backup(DbKind::Postgres).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn changed_after_the_backup_mysql() {
    changed_after_the_backup(DbKind::Mysql).await;
}

/// `c` refers to `p`, `x` to `c`, with foreign keys that clear or delete: `x` changed, or a table
/// made meanwhile holds `c`. No row of any table may change.
async fn nothing_changes(kind: DbKind, rule: &str, held: bool) {
    own_db(kind, "nothing_changes", async |env, id, _| {
        let t = env.tab(id).await;
        let what = format!("{kind:?} {rule} held: {held}");
        for s in KEPT.into_iter().chain([
            "CREATE TABLE p (id INTEGER PRIMARY KEY, v INTEGER)",
            &format!("CREATE TABLE c (id INTEGER PRIMARY KEY, p INTEGER, FOREIGN KEY (p) REFERENCES p (id) {rule})"),
            &format!("CREATE TABLE x (id INTEGER PRIMARY KEY, c INTEGER, v INTEGER, FOREIGN KEY (c) REFERENCES c (id) {rule})"),
            "CREATE TABLE other (id INTEGER PRIMARY KEY)",
        ]) {
            t.ok(s).await;
        }
        let names = ["x", "c", "p", "other"];
        let before = restored(env, id, &t, &names).await;
        for s in ["INSERT INTO p VALUES (1, 1), (2, 2)", "INSERT INTO c VALUES (1, 1), (2, 2)", "INSERT INTO x VALUES (1, 1, 1), (2, 2, 2)", "INSERT INTO other VALUES (1)"] {
            t.run_backup(s, Choice::Skip).await.unwrap();
        }
        let mut now = State::new();
        let out = undo_while(env, id, &before, async {
            let change = if held { ["CREATE TABLE late (id INTEGER PRIMARY KEY, c INTEGER, FOREIGN KEY (c) REFERENCES c (id))", "INSERT INTO late VALUES (1, 2)"] } else { ["UPDATE x SET v = 9 WHERE id = 2", "UPDATE x SET v = 8 WHERE id = 1"] };
            for s in change {
                t.run_backup(s, Choice::Skip).await.unwrap();
            }
            now = everything(&t, kind).await;
        })
        .await;
        // (`kept` was put back before that.)
        assert_eq!(now["rows of kept"], ["1|changed"], "{what}");
        assert_eq!(everything(&t, kind).await, now, "{what}");
        let why = all_stay(&out, &names);
        let says = match (held, kind) {
            (false, _) => "x 在备份之后又变了",
            (true, DbKind::Sqlite) => "有一张删不掉（",
            (true, _) => "late 的外键指着 ",
        };
        assert!(why.contains(says) && why.contains("所以恢复时建的表都留着，没有删"), "{what}: {why}");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn nothing_changes_when_one_changed() {
    for kind in [DbKind::Sqlite, DbKind::Postgres, DbKind::Mysql] {
        for rule in ["", "ON DELETE SET NULL", "ON DELETE CASCADE"] {
            nothing_changes(kind, rule, false).await;
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn nothing_changes_when_one_is_held() {
    for kind in [DbKind::Sqlite, DbKind::Postgres, DbKind::Mysql] {
        nothing_changes(kind, "ON DELETE SET NULL", true).await;
    }
}

/// SQLite: rows of a table the restore didn't make would change with the drop. The preview says
/// that they can't be deleted, and the undo stops before it backs up or changes anything.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_preview_says_it_would_change_others() {
    for kind in [DbKind::Sqlite, DbKind::Postgres, DbKind::Mysql] {
        own_db(kind, "would_change_others", async |env, id, _| {
            let t = env.tab(id).await;
            for s in KEPT.into_iter().chain(["CREATE TABLE a (id INTEGER PRIMARY KEY)", "INSERT INTO a VALUES (1)"]) {
                t.ok(s).await;
            }
            let before = restored(env, id, &t, &["a"]).await;
            for s in ["CREATE TABLE late (id INTEGER PRIMARY KEY, a INTEGER, FOREIGN KEY (a) REFERENCES a (id) ON DELETE SET NULL)", "INSERT INTO late VALUES (1, 1)"] {
                t.run_backup(s, Choice::Skip).await.unwrap();
            }
            refused(env, id, &t, kind, &before, "late").await;
        })
        .await;
    }
}

/// Deleting is refused, in the preview too and before anything is backed up or changed; keeping
/// works.
async fn refused(env: &Env, id: &str, t: &Tab<'_>, kind: DbKind, before: &str, says: &str) {
    let (now, entries) = (everything(t, kind).await, ids(env, id));
    let p = backup_undo_preview_in(&env.state, id, before, true).await.unwrap();
    let why = p.refused.clone().expect("the preview says why");
    assert!(why.contains("不能选“删掉”") && why.contains(says), "{kind:?}: {why}");
    let e = backup_undo_in(&env.state, id, before, true, None, Some(rows_to_delete(&p)), false).await.unwrap_err();
    assert_eq!((e.code.as_deref(), e.message), (Some("BACKUP_UNDO_REFUSED"), why), "{kind:?}");
    assert_eq!((everything(t, kind).await, ids(env, id)), (now, entries), "{kind:?}");
    let p = backup_undo_preview_in(&env.state, id, before, false).await.unwrap();
    assert_eq!(p.refused, None, "{kind:?}");
    backup_undo_in(&env.state, id, before, false, None, Some(0), false).await.unwrap();
    assert_eq!(t.rows("SELECT v FROM kept").await, [["changed"]], "{kind:?}");
}

/// Nobody writes: all of them go, also tables that refer to each other (with rows), to themselves,
/// and a partitioned one.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn all_go_when_nothing_changed() {
    for kind in [DbKind::Sqlite, DbKind::Postgres, DbKind::Mysql] {
        own_db(kind, "all_go", async |env, id, _| {
            let t = env.tab(id).await;
            if kind == DbKind::Mysql && !t.rows("SELECT VERSION()").await[0][0].starts_with('8') {
                return skipped("all_go", "before MySQL 8 and on MariaDB tables that refer to each other can't be dropped");
            }
            let names = ["a", "b", "m"];
            for n in names {
                t.ok(&format!("CREATE TABLE {n} (id INTEGER PRIMARY KEY, o INTEGER)")).await;
            }
            for s in KEPT {
                t.ok(s).await;
            }
            let before = restored(env, id, &t, &names).await;
            // (The restore makes no foreign keys between tables; somebody added them.)
            for n in names {
                t.ok(&format!("DROP TABLE {n}")).await;
            }
            let make: &[&str] = match kind {
                DbKind::Sqlite => &[
                    "CREATE TABLE a (id INTEGER PRIMARY KEY, o INTEGER REFERENCES b (id))",
                    "CREATE TABLE b (id INTEGER PRIMARY KEY, o INTEGER REFERENCES a (id))",
                    "CREATE TABLE m (id INTEGER PRIMARY KEY, o INTEGER REFERENCES m (id))",
                ],
                DbKind::Mysql => &[
                    "CREATE TABLE a (id INTEGER PRIMARY KEY, o INTEGER)",
                    "CREATE TABLE b (id INTEGER PRIMARY KEY, o INTEGER, FOREIGN KEY (o) REFERENCES a (id))",
                    "ALTER TABLE a ADD FOREIGN KEY (o) REFERENCES b (id)",
                    "CREATE TABLE m (id INTEGER PRIMARY KEY, o INTEGER) PARTITION BY RANGE (id) (PARTITION m1 VALUES LESS THAN (10), PARTITION m2 VALUES LESS THAN (20))",
                ],
                _ => &[
                    "CREATE TABLE a (id INTEGER PRIMARY KEY, o INTEGER)",
                    "CREATE TABLE b (id INTEGER PRIMARY KEY, o INTEGER, FOREIGN KEY (o) REFERENCES a (id))",
                    "ALTER TABLE a ADD FOREIGN KEY (o) REFERENCES b (id)",
                    "CREATE TABLE m (id INTEGER PRIMARY KEY, o INTEGER) PARTITION BY RANGE (id)",
                    "CREATE TABLE m1 PARTITION OF m FOR VALUES FROM (0) TO (10)",
                    "CREATE TABLE m2 PARTITION OF m FOR VALUES FROM (10) TO (20)",
                ],
            };
            for s in make.iter().chain(&["INSERT INTO a VALUES (1, NULL)", "INSERT INTO b VALUES (1, 1)", "UPDATE a SET o = 1", "INSERT INTO m VALUES (1, NULL), (11, NULL)"]) {
                t.ok(s).await;
            }
            let out = undo_while(env, id, &before, async {}).await;
            assert_eq!((out.made_kept.clone(), out.tables.iter().any(|t| t.method == Method::Leave)), (None, false), "{kind:?}: {out:?}");
            let now = everything(&t, kind).await;
            assert!(now.keys().all(|k| k.ends_with(" of kept")) && now["rows of kept"] == ["1|changed"], "{kind:?}: {now:?}");
        })
        .await;
    }
}

/// SQLite: two that refer to each other, and a table that stays refers to one of them.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_circle_held_from_outside_stays() {
    let env = Env::new();
    let id = env.sqlite_conn().await;
    let t = env.tab(&id).await;
    for s in KEPT.into_iter().chain(["CREATE TABLE a (id INTEGER PRIMARY KEY)", "CREATE TABLE b (id INTEGER PRIMARY KEY)"]) {
        t.ok(s).await;
    }
    let before = restored(&env, &id, &t, &["a", "b"]).await;
    for s in [
        "DROP TABLE a", "DROP TABLE b",
        "CREATE TABLE a (id INTEGER PRIMARY KEY, o INTEGER REFERENCES b (id))",
        "CREATE TABLE b (id INTEGER PRIMARY KEY, o INTEGER REFERENCES a (id))",
        "CREATE TABLE out1 (id INTEGER PRIMARY KEY, o INTEGER REFERENCES b (id))",
        "INSERT INTO a VALUES (1, NULL)", "INSERT INTO b VALUES (1, 1)", "UPDATE a SET o = 1", "INSERT INTO out1 VALUES (1, 1)",
    ] {
        t.ok(s).await;
    }
    let mut now = State::new();
    let out = undo_while(&env, &id, &before, async { now = everything(&t, DbKind::Sqlite).await }).await;
    all_stay(&out, &["a", "b"]);
    assert_eq!(everything(&t, DbKind::Sqlite).await, now);
}

/// One partition changed: the partitioned table stays, with all of its partitions.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_changed_partition_keeps_the_table() {
    own_db(DbKind::Postgres, "a_changed_partition", async |env, id, _| {
        let t = env.tab(id).await;
        for s in ["CREATE TABLE m (id int PRIMARY KEY, v int)", "INSERT INTO m VALUES (1, 1)"] {
            t.ok(s).await;
        }
        t.run_backup("DROP TABLE m", Choice::Auto).await.unwrap();
        let before = env.restore(&env.request(id, &env.last(id))).await.before_id.unwrap();
        for s in ["DROP TABLE m", "CREATE TABLE m (id int PRIMARY KEY, v int) PARTITION BY RANGE (id)", "CREATE TABLE m1 PARTITION OF m FOR VALUES FROM (0) TO (10)", "CREATE TABLE m2 PARTITION OF m FOR VALUES FROM (10) TO (20)", "INSERT INTO m VALUES (1, 1), (11, 1)"] {
            t.ok(s).await;
        }
        let out = undo_while(env, id, &before, async {
            t.ok("UPDATE m SET v = 2 WHERE id = 11").await;
        })
        .await;
        let why = all_stay(&out, &["m", "m1", "m2"]);
        assert!(why.contains("public.m2 在备份之后又变了"), "{why}");
        assert_eq!(t.rows("SELECT id, v FROM m ORDER BY 1").await, [["1", "1"], ["11", "2"]]);
    })
    .await;
}

/// Another account of the database, with its own connection.
async fn other_account(env: &Env, id: &str, db: &str, rights: &str) -> (String, String) {
    let t = env.tab(id).await;
    let user = format!("{db}_u");
    let cfg = env.state.store.get(id).await.unwrap();
    t.ok(&format!("CREATE USER '{user}'@'%' IDENTIFIED BY 'win-test-only'")).await;
    t.ok(&format!("GRANT SELECT, INSERT, UPDATE, DELETE, CREATE, DROP, ALTER, INDEX, REFERENCES, TRIGGER, SHOW VIEW, CREATE VIEW{rights} ON `{db}`.* TO '{user}'@'%'")).await;
    (env.add(ConnectionConfig { id: String::new(), user: Some(user.clone()), ..cfg }, Some("win-test-only".into())).await, user)
}

/// An account that may drop but not lock the table (MySQL): nothing is deleted, backed up or
/// changed, and the preview says so.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn without_the_right_to_lock_nothing_goes() {
    own_db(DbKind::Mysql, "no_right_to_lock", async |env, id, db| {
        let t = env.tab(id).await;
        for s in KEPT.into_iter().chain(["CREATE TABLE a (id INTEGER PRIMARY KEY, v INTEGER)", "INSERT INTO a VALUES (1, 1)"]) {
            t.ok(s).await;
        }
        let (low, user) = other_account(env, id, db, "").await;
        let lt = env.tab(&low).await;
        let before = restored(env, &low, &lt, &["a"]).await;
        refused(env, &low, &t, DbKind::Mysql, &before, "没有 LOCK TABLES 权限").await;
        t.ok(&format!("DROP USER '{user}'@'%'")).await;
    })
    .await;
}

/// A server that takes `LOCK TABLES` and locks nothing: it stops before anything is backed up or
/// changed, and also right before the drop.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn without_a_real_lock_nothing_goes() {
    own_db(DbKind::Mysql, "no_real_lock", async |env, id, _| {
        let t = env.tab(id).await;
        for s in KEPT.into_iter().chain(["CREATE TABLE a (id INTEGER PRIMARY KEY, v INTEGER)", "INSERT INTO a VALUES (1, 1)"]) {
            t.ok(s).await;
        }
        let before = restored(env, id, &t, &["a"]).await;
        let (now, entries) = (everything(&t, DbKind::Mysql).await, ids(env, id));
        set_undo_lock_not_sent(id, true);
        let e = backup_undo_in(&env.state, id, &before, true, None, Some(1), false).await.unwrap_err();
        assert!(e.code.as_deref() == Some("BACKUP_UNDO_REFUSED") && e.message.contains("这个服务器不支持锁表"), "{e}");
        assert_eq!((everything(&t, DbKind::Mysql).await, ids(env, id)), (now, entries));
        set_undo_lock_not_sent(id, false);
        let out = undo_while(env, id, &before, async { set_undo_lock_not_sent(id, true) }).await;
        set_undo_lock_not_sent(id, false);
        assert!(all_stay(&out, &["a"]).contains("这个服务器不支持锁表"));
        assert_eq!(t.rows("SELECT * FROM a").await, [["1", "1"]]);
        // Really locked: it goes.
        let out = undo_while(env, id, &before, async {}).await;
        let fate = fate(&out);
        assert_eq!((out.made_kept, fate.len()), (None, 1));
    })
    .await;
}

/// A foreign key this account can't see (in another database) holds one of them: the drop itself
/// fails. MySQL 8 then drops none; before 8 and on MariaDB some may be gone, and it says which.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn one_drop_that_is_refused_drops_none() {
    own_db(DbKind::Mysql, "refused_drop", async |env, id, db| {
        let t = env.tab(id).await;
        for s in KEPT.into_iter().chain(["CREATE TABLE a (id INTEGER PRIMARY KEY)", "CREATE TABLE b (id INTEGER PRIMARY KEY)", "CREATE TABLE c (id INTEGER PRIMARY KEY)", "INSERT INTO a VALUES (1)", "INSERT INTO b VALUES (1)", "INSERT INTO c VALUES (1)"]) {
            t.ok(s).await;
        }
        let (low, user) = other_account(env, id, db, ", LOCK TABLES").await;
        let lt = env.tab(&low).await;
        let names = ["a", "b", "c"];
        let before = restored(env, &low, &lt, &names).await;
        t.ok(&format!("CREATE TABLE {db}_2.child (id INTEGER PRIMARY KEY, b INTEGER, FOREIGN KEY (b) REFERENCES {db}.b (id))")).await;
        t.ok(&format!("INSERT INTO {db}_2.child VALUES (1, 1)")).await;
        let mut now = State::new();
        let out = undo_while(env, &low, &before, async { now = everything(&t, DbKind::Mysql).await }).await;
        let after = everything(&t, DbKind::Mysql).await;
        let why = out.made_kept.clone().expect("it says why");
        let gone: Vec<String> = out.tables.iter().filter(|t| t.method == Method::Drop).map(|t| t.id.clone()).collect();
        for n in names {
            let there = after.contains_key(&format!("rows of {n}"));
            assert_eq!(there, !gone.iter().any(|g| g == n), "{n}: {why}");
        }
        assert!(after.contains_key("rows of b") && after.iter().all(|(k, v)| now.get(k) == Some(v)), "{why}");
        if t.rows("SELECT VERSION()").await[0][0].starts_with('8') {
            assert_eq!((gone.len(), after), (0, now), "{why}");
            assert!(why.contains("所以恢复时建的表都留着"), "{why}");
        } else {
            assert!(gone.is_empty() || why.contains("已经删掉，删的时候和备份一样"), "{why}");
        }
        t.ok(&format!("DROP USER '{user}'@'%'")).await;
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn changed_after_the_backup_mongo() {
    let Some((cfg, pw, url)) = mongo_from_env() else { return skipped("undo_made mongo", "TEST_MONGO_URL not set") };
    let env = Env::new();
    let id = env.add(cfg, pw).await;
    let client = mongodb::Client::with_uri_str(&url).await.unwrap();
    let name = format!("win_{}", short());
    let db = client.database(&name);
    let mut before = String::new();
    for c in ["changed", "same"] {
        db.collection::<Document>(c).insert_many([doc! {"_id": 1, "v": 1, "f": 0.1}, doc! {"_id": 2, "v": [1, null]}]).await.unwrap();
    }
    let by = env.state.saved(&id).await.unwrap();
    db_client_lib::commands::backup::backup_colls(&env.state, db_client_lib::state::By::Saved(&by), &name, None, Op::DropCollection, None, Choice::Auto).await.unwrap().unwrap();
    let e = env.last(&id);
    db.drop().await.unwrap();
    before.push_str(&env.restore(&env.request(&id, &e)).await.before_id.unwrap());
    // Stopped before anything is dropped: both stay.
    let stopped = undo_until(&env, &id, &before, async { assert!(env.state.backups.cancel_run(&id)) }).await.map(|o| o.tables).map_err(|e| e.message);
    let still = db.list_collection_names().await.unwrap().len();
    let out = undo_while(&env, &id, &before, async {
        // The same number as another type: the same for a query, not the same document.
        db.collection::<Document>("changed").update_one(doc! {"_id": 1}, doc! {"$set": {"v": 1.0}}).await.unwrap();
    })
    .await;
    let names = db.list_collection_names().await.unwrap();
    let d = db.collection::<Document>("changed").find_one(doc! {"_id": 1}).await.unwrap();
    db.drop().await.unwrap();
    assert_eq!(fate(&out), BTreeMap::from([("changed".into(), Some(format!("{name}.changed 在备份之后又变了，留着没有删"))), ("same".into(), None)]));
    assert_eq!((names, d.unwrap().get_f64("v").unwrap()), (vec!["changed".to_owned()], 1.0));
    assert!(still == 2 && stopped.as_ref().is_err_and(|m| m.contains("你点了停止")), "{still} {stopped:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn changed_after_the_backup_redis() {
    let Some((cfg, pw, _)) = redis_from_env() else { return skipped("undo_made redis", "TEST_REDIS_URL not set") };
    let env = Env::new();
    let id = env.add(cfg, pw).await;
    let conn = env.state.open_dedicated(&id, None).await.unwrap();
    let kv = conn.key_value().unwrap().clone();
    let (db, k) = (13u32, format!("win_{}", short()));
    let run = async |line: String| format!("{:?}", kv.command(db, &line).await.unwrap().reply);
    let make = [("list", "RPUSH", "a b"), ("hash", "HSET", "f 1 g 2"), ("set", "SADD", "a b c d e f g h"), ("zset", "ZADD", "1 a 2 b"), ("ends", "SET", "v EX 5000"), ("stays", "SET", "v"), ("same_hash", "HSET", "f 1 g 2 h 3"), ("same_set", "SADD", "a b c d e f g h"), ("same_ends", "SET", "v EX 5000")];
    for (n, cmd, rest) in make {
        run(format!("{cmd} {k}:{n} {rest}")).await;
    }
    let cfg = env.state.store.get(&id).await.unwrap();
    let keys = make.iter().map(|(n, ..)| format!("{k}:{n}").into_bytes()).collect();
    db_client_lib::commands::backup::before_redis(&env.state, &cfg, &kv, db, Some(keys), false, Op::RedisWrite, None, Choice::Auto).await.unwrap().unwrap();
    let e = env.last(&id);
    for (n, ..) in make {
        run(format!("DEL {k}:{n}")).await;
    }
    let before = env.restore(&env.request(&id, &e)).await.before_id.unwrap();
    let out = undo_while(&env, &id, &before, async {
        // As many things in each as before.
        for c in [format!("LSET {k}:list 0 z"), format!("HSET {k}:hash f 9"), format!("SREM {k}:set a"), format!("SADD {k}:set z"), format!("ZADD {k}:zset 5 a"), format!("EXPIRE {k}:ends 50"), format!("EXPIRE {k}:stays 5000")] {
            run(c).await;
        }
    })
    .await;
    let there: Vec<String> = {
        let mut v = Vec::new();
        for (n, ..) in make {
            if run(format!("EXISTS {k}:{n}")).await.contains('1') {
                v.push(n.to_owned());
            }
            run(format!("DEL {k}:{n}")).await;
        }
        v
    };
    let _ = conn.base().close().await;
    assert_eq!(there, ["list", "hash", "set", "zset", "ends", "stays"]);
    for (n, ..) in make {
        let id = format!("db{db}:{k}:{n}");
        let t = out.tables.iter().find(|t| t.id == id).unwrap();
        assert_eq!(t.why, there.contains(&n.to_owned()).then(|| format!("{id} 在备份之后又变了，留着没有删")));
    }
}

/// A message read and not acknowledged only gets older: the stream goes. Read again or
/// acknowledged since, it stays.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn unacknowledged_messages_redis() {
    let Some((cfg, pw, _)) = redis_from_env() else { return skipped("undo_made redis", "TEST_REDIS_URL not set") };
    let env = Env::new();
    let id = env.add(cfg, pw).await;
    let conn = env.state.open_dedicated(&id, None).await.unwrap();
    let kv = conn.key_value().unwrap().clone();
    let (db, k) = (13u32, format!("win_{}", short()));
    let run = async |line: String| format!("{:?}", kv.command(db, &line).await.unwrap().reply);
    let names = ["nobody", "acked", "read", "again"];
    for n in names {
        for c in [format!("XADD {k}:{n} 1-1 f a"), format!("XADD {k}:{n} 2-1 f b"), format!("XGROUP CREATE {k}:{n} g 0"), format!("XREADGROUP GROUP g c1 COUNT 1 STREAMS {k}:{n} >")] {
            run(c).await;
        }
    }
    let cfg = env.state.store.get(&id).await.unwrap();
    let keys = names.iter().map(|n| format!("{k}:{n}").into_bytes()).collect();
    db_client_lib::commands::backup::before_redis(&env.state, &cfg, &kv, db, Some(keys), false, Op::RedisWrite, None, Choice::Auto).await.unwrap().unwrap();
    let e = env.last(&id);
    for n in names {
        run(format!("DEL {k}:{n}")).await;
    }
    let before = env.restore(&env.request(&id, &e)).await.before_id.unwrap();
    let out = undo_while(&env, &id, &before, async {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        for c in [format!("XACK {k}:acked g 1-1"), format!("XREADGROUP GROUP g c1 COUNT 1 STREAMS {k}:read >"), format!("XCLAIM {k}:again g c1 0 1-1")] {
            run(c).await;
        }
    })
    .await;
    let mut there = Vec::new();
    for n in names {
        if run(format!("EXISTS {k}:{n}")).await.contains('1') {
            there.push(n);
        }
        run(format!("DEL {k}:{n}")).await;
    }
    let _ = conn.base().close().await;
    assert_eq!(there, ["acked", "read", "again"], "{:?}", out.tables);
}

/// Stopped while the tables are compared: "stopped" is only answered when none is dropped, and
/// then it says so; `kept` is back all the same. Asked too late, it isn't answered, and all go.
async fn stopped_while_comparing(kind: DbKind) {
    own_db(kind, "stopped_while_comparing", async |env, id, _| {
        let t = env.tab(id).await;
        for s in KEPT.into_iter().chain(["CREATE TABLE big (id INTEGER PRIMARY KEY, v VARCHAR(200))", "CREATE TABLE small (id INTEGER PRIMARY KEY)"]) {
            t.ok(s).await;
        }
        let before = restored(env, id, &t, &["big", "small"]).await;
        t.ok("INSERT INTO small VALUES (1)").await;
        let pad = "x".repeat(150);
        for n in 0..40 {
            let rows: Vec<String> = (0..2500).map(|i| format!("({}, '{pad}')", n * 2500 + i)).collect();
            t.run_backup(&format!("INSERT INTO big VALUES {}", rows.join(", ")), Choice::Skip).await.unwrap();
        }
        let mut refused = 0;
        // (The last time nobody asks.)
        for wait in [Some(0u64), Some(10), Some(60), None] {
            let mut answer = env.state.backups.cancel_run(id);
            assert!(!answer, "nothing runs");
            let cancel = async {
                let Some(wait) = wait else { return };
                tokio::time::sleep(std::time::Duration::from_millis(wait)).await;
                answer = env.state.backups.cancel_run(id);
            };
            let out = if wait == Some(0) {
                undo_while(env, id, &before, cancel).await
            } else {
                let (there, mut arrived) = tokio::sync::mpsc::unbounded_channel::<()>();
                set_before_undo_drop(id, Some(std::sync::Arc::new(move || {
                    let _ = there.send(());
                    Box::pin(async {})
                })));
                let p = backup_undo_preview_in(&env.state, id, &before, true).await.unwrap();
                let (out, ()) = tokio::join!(backup_undo_in(&env.state, id, &before, true, None, Some(rows_to_delete(&p)), false), async {
                    arrived.recv().await.unwrap();
                    cancel.await;
                });
                set_before_undo_drop(id, None);
                out.unwrap()
            };
            let now = everything(&t, kind).await;
            assert_eq!(now["rows of kept"], ["1|changed"], "{kind:?} {wait:?}");
            if !answer {
                assert_eq!((out.made_kept, now.len()), (None, 2), "{kind:?} {wait:?}");
                break;
            }
            refused += 1;
            let why = all_stay(&out, &["big", "small"]);
            assert!(why.contains("你点了停止。所以恢复时建的表都留着") && why.contains("已经回到恢复之前的样子"), "{kind:?}: {why}");
            assert_eq!(t.rows("SELECT count(*), (SELECT count(*) FROM small) FROM big").await, [["100000", "1"]], "{kind:?} {wait:?}");
            // The locks are gone.
            t.run_backup("INSERT INTO small VALUES (7)", Choice::Skip).await.unwrap();
            t.run_backup("DELETE FROM small WHERE id = 7", Choice::Skip).await.unwrap();
        }
        assert!(refused > 0, "{kind:?}");
        assert!(!everything(&t, kind).await.contains_key("rows of big"), "{kind:?}");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stopped_while_comparing_sqlite() {
    stopped_while_comparing(DbKind::Sqlite).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stopped_while_comparing_postgres() {
    stopped_while_comparing(DbKind::Postgres).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stopped_while_comparing_mysql() {
    stopped_while_comparing(DbKind::Mysql).await;
}

/// Stopped while a restore runs: nothing is changed, and that is what it says; the undo too.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stopped_restore_changes_nothing() {
    for kind in [DbKind::Sqlite, DbKind::Postgres, DbKind::Mysql] {
        own_db(kind, "stopped_restore", async |env, id, _| {
            let t = env.tab(id).await;
            t.ok("CREATE TABLE big (id INTEGER PRIMARY KEY, v VARCHAR(200))").await;
            let pad = "x".repeat(150);
            for n in 0..20 {
                let rows: Vec<String> = (0..2500).map(|i| format!("({}, '{pad}')", n * 2500 + i)).collect();
                t.ok(&format!("INSERT INTO big VALUES {}", rows.join(", "))).await;
            }
            let snap = db_client_lib::commands::backup::backup_snapshot_now_in(&env.state, id).await.unwrap();
            t.run_backup("UPDATE big SET v = 'changed'", Choice::Skip).await.unwrap();
            let now = everything(&t, kind).await;
            let req = env.request(id, &snap);
            let (r, asked) = tokio::join!(db_client_lib::commands::backup::backup_restore_in(&env.state, &req), async {
                while !env.state.backups.is_running(id) {
                    tokio::time::sleep(std::time::Duration::from_millis(1)).await;
                }
                tokio::time::sleep(std::time::Duration::from_millis(30)).await;
                env.state.backups.cancel_run(id)
            });
            assert!(asked, "{kind:?}");
            let e = r.unwrap_err();
            assert_eq!((e.code.as_deref(), e.message.as_str()), (Some("BACKUP_CANCELLED"), "已经停下，什么都没改"), "{kind:?}");
            assert_eq!(everything(&t, kind).await, now, "{kind:?}");
            assert_eq!(t.rows("SELECT count(*) FROM big WHERE v = 'changed'").await, [["50000"]], "{kind:?}");
        })
        .await;
    }
}

/// MongoDB and Redis have nothing to roll back: what is there stays, and it says so.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stopped_while_comparing_redis() {
    let Some((cfg, pw, _)) = redis_from_env() else { return skipped("undo_made redis", "TEST_REDIS_URL not set") };
    let env = Env::new();
    let id = env.add(cfg, pw).await;
    let conn = env.state.open_dedicated(&id, None).await.unwrap();
    let kv = conn.key_value().unwrap().clone();
    let (db, k) = (13u32, format!("win_{}", short()));
    let run = async |line: String| format!("{:?}", kv.command(db, &line).await.unwrap().reply);
    run(format!("SET {k} v")).await;
    let cfg = env.state.store.get(&id).await.unwrap();
    db_client_lib::commands::backup::before_redis(&env.state, &cfg, &kv, db, Some(vec![k.clone().into_bytes()]), false, Op::RedisWrite, None, Choice::Auto).await.unwrap().unwrap();
    let e = env.last(&id);
    run(format!("DEL {k}")).await;
    let before = env.restore(&env.request(&id, &e)).await.before_id.unwrap();
    let e = undo_until(&env, &id, &before, async { assert!(env.state.backups.cancel_run(&id)) }).await.unwrap_err();
    let there = run(format!("GET {k}")).await;
    run(format!("DEL {k}")).await;
    let _ = conn.base().close().await;
    assert!(there.contains('v') && e.message.contains(&format!("{k} 没有删掉（你点了停止）")), "{there} {e}");
}

/// Parent rows deleted (the child's go with them, ON DELETE CASCADE) and the
/// child table dropped; a snapshot restored, then undone with "delete". Putting the parent back
/// deletes its rows again, and the child's go with them once more: the undo did that itself, so
/// the child still goes (everything that goes is in the backup made just before).
#[tokio::test]
async fn s5_a_made_child_goes_though_the_undo_cascaded_into_it() {
    for kind in [DbKind::Sqlite, DbKind::Postgres, DbKind::Mysql] {
        own_db(kind, "s5_undo_made_cascade", async |env, id, _| {
            let t = env.tab(id).await;
            if kind == DbKind::Sqlite {
                t.ok("PRAGMA foreign_keys = ON").await;
            }
            t.ok("CREATE TABLE p (id INTEGER PRIMARY KEY, v VARCHAR(20))").await;
            t.ok("CREATE TABLE c (id INTEGER PRIMARY KEY, p INTEGER, FOREIGN KEY (p) REFERENCES p (id) ON DELETE CASCADE)").await;
            t.ok(&format!("INSERT INTO p VALUES {}", (1..=10).map(|i| format!("({i}, 'v{i}')")).collect::<Vec<_>>().join(", "))).await;
            t.ok(&format!("INSERT INTO c VALUES {}", (1..=50).map(|i| format!("({i}, {})", i % 10 + 1)).collect::<Vec<_>>().join(", "))).await;
            let snap = db_client_lib::commands::backup::backup_snapshot_now_in(&env.state, id).await.unwrap();
            for s in ["DELETE FROM p WHERE id <= 2", "DROP TABLE c"] {
                t.run_backup(s, Choice::Skip).await.unwrap();
            }
            let was_before_restore = everything(&t, kind).await;
            let out = env.restore(&env.request(id, &snap)).await;
            let before = out.before_id.unwrap();
            assert_eq!(t.rows("SELECT count(*) FROM c").await, [["50"]], "{kind:?}");
            let p = backup_undo_preview_in(&env.state, id, &before, true).await.unwrap();
            let out = backup_undo_in(&env.state, id, &before, true, None, Some(rows_to_delete(&p)), false).await.unwrap_or_else(|e| panic!("{kind:?}: {e} {:?}", e.code));
            assert_eq!(out.made_kept, None, "{kind:?}: {out:?}");
            assert!(out.dropped_id.is_some(), "{kind:?}");
            assert_eq!(everything(&t, kind).await, was_before_restore, "{kind:?}");
        })
        .await;
    }
}
