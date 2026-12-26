//! A backup without data (a snapshot over the size limit, one made before `DROP INDEX`) never
//! takes rows away from a table that is there: every row, key, index and trigger of the whole
//! database is the same after restoring it, with the new rows kept or deleted, and again after
//! the undo (1.15.1; MySQL emptied tables since 1.12.0).
//! Needs the `TEST_*` variables of all five servers.

mod backup_common;

use std::collections::BTreeMap;

use backup_common::*;
use db_client_lib::backup::before::Choice;
use db_client_lib::backup::model::{Content, Entry};
use db_client_lib::backup::restore::{rows_to_delete, Method, Outcome, Request};
use db_client_lib::commands::backup::{backup_preview_in, backup_restore_in, backup_snapshot_now_in, backup_undo_in, backup_undo_preview_in};
use db_client_lib::drivers::DbKind;

type State = BTreeMap<String, Vec<String>>;

/// The smallest size limit for a snapshot is 1 MB: more than that in a table of its own.
async fn over_the_limit(t: &Tab<'_>, kind: DbKind) {
    let (ty, big) = match kind {
        DbKind::Mysql => ("LONGTEXT", "REPEAT('x', 3000000)"),
        DbKind::Postgres => ("TEXT", "repeat('x', 3000000)"),
        _ => ("TEXT", "printf('%.*c', 3000000, 'x')"),
    };
    t.ok(&format!("CREATE TABLE big (id INTEGER PRIMARY KEY, v {ty})")).await;
    t.ok(&format!("INSERT INTO big VALUES (1, {big})")).await;
    if kind == DbKind::Mysql {
        t.rows("ANALYZE TABLE big").await;
    }
}

/// Everything there is: rows of every table, and how every table, index, key and trigger is
/// defined.
async fn everything(t: &Tab<'_>, kind: DbKind) -> State {
    let (tables, defs): (&str, &[&str]) = match kind {
        DbKind::Mysql => (
            "SELECT TABLE_NAME FROM information_schema.TABLES WHERE TABLE_SCHEMA = DATABASE() AND TABLE_TYPE = 'BASE TABLE'",
            &["SELECT TRIGGER_NAME, EVENT_OBJECT_TABLE, ACTION_TIMING, EVENT_MANIPULATION, ACTION_STATEMENT FROM information_schema.TRIGGERS WHERE TRIGGER_SCHEMA = DATABASE()"],
        ),
        DbKind::Postgres => (
            "SELECT relname FROM pg_class WHERE relkind IN ('r', 'p') AND relnamespace = 'public'::regnamespace",
            &[
                "SELECT conrelid::regclass, conname, pg_get_constraintdef(oid) FROM pg_constraint WHERE connamespace = 'public'::regnamespace",
                "SELECT indexdef FROM pg_indexes WHERE schemaname = 'public'",
                "SELECT pg_get_triggerdef(oid), tgenabled FROM pg_trigger WHERE NOT tgisinternal",
                "SELECT c.relname, a.attnum, a.attname, format_type(a.atttypid, a.atttypmod), a.attnotnull FROM pg_attribute a JOIN pg_class c ON c.oid = a.attrelid WHERE c.relnamespace = 'public'::regnamespace AND a.attnum > 0",
            ],
        ),
        _ => ("SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%'", &["SELECT type, name, tbl_name, sql FROM sqlite_master"]),
    };
    let mut out = BTreeMap::new();
    let mut list = async |name: String, sql: &str| {
        let mut rows: Vec<String> = t.rows(sql).await.into_iter().map(|r| r.join("|")).collect();
        rows.sort();
        out.insert(name, rows);
    };
    for r in t.rows(tables).await {
        let name = if kind == DbKind::Mysql { format!("`{}`", r[0]) } else { format!("\"{}\"", r[0]) };
        list(format!("rows of {name}"), &format!("SELECT * FROM {name}")).await;
        if kind == DbKind::Mysql {
            list(format!("definition of {name}"), &format!("SHOW CREATE TABLE {name}")).await;
        }
    }
    for (i, sql) in defs.iter().enumerate() {
        list(format!("definitions {i}"), sql).await;
    }
    out
}

fn same(now: &State, was: &State, what: &str) {
    assert_eq!(now.keys().collect::<Vec<_>>(), was.keys().collect::<Vec<_>>(), "{what}");
    let cut = |v: &[String]| v.iter().map(|x| x.chars().take(300).collect::<String>()).collect::<Vec<_>>();
    let other: Vec<_> = was.iter().filter(|(k, v)| &now[*k] != *v).map(|(k, v)| format!("{k}: {:?} instead of {:?}", cut(&now[k]), cut(v))).collect();
    assert!(other.is_empty(), "{what}:\n{}", other.join("\n"));
}

fn setup(kind: DbKind) -> Vec<&'static str> {
    let mut v = vec![
        "CREATE TABLE keyed (id INTEGER PRIMARY KEY, v INTEGER)",
        "CREATE TABLE nokey (id INTEGER, v INTEGER)",
        "CREATE INDEX nokey_v ON nokey (v)",
        "CREATE TABLE parent (id INTEGER PRIMARY KEY, v INTEGER)",
        "CREATE TABLE child (id INTEGER PRIMARY KEY, p INTEGER, FOREIGN KEY (p) REFERENCES parent (id) ON DELETE CASCADE)",
        "CREATE TABLE setnull (id INTEGER PRIMARY KEY, p INTEGER, FOREIGN KEY (p) REFERENCES parent (id) ON DELETE SET NULL)",
        "CREATE TABLE trig (id INTEGER PRIMARY KEY, v INTEGER)",
        "CREATE TABLE trig_nokey (id INTEGER, v INTEGER)",
    ];
    match kind {
        DbKind::Mysql => v.extend([
            "CREATE TRIGGER t1 BEFORE INSERT ON trig FOR EACH ROW SET NEW.v = NEW.v + 1",
            "CREATE TRIGGER t2 BEFORE INSERT ON trig_nokey FOR EACH ROW SET NEW.v = NEW.v + 1",
            "CREATE TABLE myisam (id INT PRIMARY KEY, v INT) ENGINE = MyISAM",
            "CREATE TABLE myisam_nokey (id INT, v INT) ENGINE = MyISAM",
            "CREATE TABLE myisam_trig (id INT PRIMARY KEY, v INT) ENGINE = MyISAM",
            "CREATE TRIGGER t3 BEFORE INSERT ON myisam_trig FOR EACH ROW SET NEW.v = NEW.v + 1",
            "CREATE TABLE parts (id INT PRIMARY KEY, v INT) PARTITION BY RANGE (id) (PARTITION a VALUES LESS THAN (2), PARTITION b VALUES LESS THAN MAXVALUE)",
            "CREATE TABLE parts_nokey (id INT, v INT) PARTITION BY HASH (id) PARTITIONS 2",
            "CREATE TABLE uniq (id INT NOT NULL UNIQUE, v INT)",
            // (One that moves on is another structure: refused.)
            "CREATE TABLE gen (id INT AUTO_INCREMENT PRIMARY KEY, v INT, g INT GENERATED ALWAYS AS (v * 2) STORED) AUTO_INCREMENT = 100",
        ]),
        DbKind::Postgres => v.extend([
            "CREATE FUNCTION f() RETURNS trigger LANGUAGE plpgsql AS 'BEGIN NEW.v = NEW.v + 1; RETURN NEW; END'",
            "CREATE TRIGGER t1 BEFORE INSERT ON trig FOR EACH ROW EXECUTE FUNCTION f()",
            "CREATE TRIGGER t2 BEFORE INSERT ON trig_nokey FOR EACH ROW EXECUTE FUNCTION f()",
            "CREATE TABLE parts (id INT, v INT) PARTITION BY RANGE (id)",
            "CREATE TABLE parts_a PARTITION OF parts FOR VALUES FROM (0) TO (2)",
            "CREATE TABLE parts_b PARTITION OF parts DEFAULT",
            "CREATE TABLE base (id INT, v INT)",
            "CREATE TABLE heir (w INT) INHERITS (base)",
            "CREATE TABLE gen (id INT GENERATED ALWAYS AS IDENTITY PRIMARY KEY, v INT, g INT GENERATED ALWAYS AS (v * 2) STORED)",
        ]),
        _ => v.extend([
            "CREATE TRIGGER t1 AFTER INSERT ON trig BEGIN UPDATE trig SET v = v + 1 WHERE id = NEW.id; END",
            "CREATE TRIGGER t2 AFTER INSERT ON trig_nokey BEGIN UPDATE trig_nokey SET v = v + 1 WHERE id = NEW.id; END",
            "CREATE TABLE norowid (id INTEGER PRIMARY KEY, v INTEGER) WITHOUT ROWID",
        ]),
    }
    v
}

const PLAIN: &[&str] = &["keyed", "nokey", "parent", "trig", "trig_nokey"];

fn plain(kind: DbKind) -> Vec<&'static str> {
    let own: &[&str] = match kind {
        DbKind::Mysql => &["myisam", "myisam_nokey", "myisam_trig", "parts", "parts_nokey", "uniq", "gen"],
        DbKind::Postgres => &["parts", "base", "gen"],
        _ => &["norowid"],
    };
    PLAIN.iter().chain(own).copied().collect()
}

async fn fill(t: &Tab<'_>, kind: DbKind, from: i32) {
    for n in plain(kind) {
        if n == "gen" && kind == DbKind::Mysql {
            t.ok(&format!("INSERT INTO gen (id, v) VALUES ({from}, 1), ({}, 2)", from + 1)).await;
        } else if n == "gen" {
            t.ok(&format!("INSERT INTO gen (v) VALUES ({from}), ({from})")).await;
        } else {
            t.ok(&format!("INSERT INTO {n} VALUES ({from}, 1), ({}, 2)", from + 1)).await;
        }
    }
    for n in ["child", "setnull"] {
        t.ok(&format!("INSERT INTO {n} VALUES ({from}, {from}), ({}, {})", from + 1, from + 1)).await;
    }
    if kind == DbKind::Postgres {
        t.ok(&format!("INSERT INTO heir VALUES ({from}, 1, 1)")).await;
    }
}

async fn restore(env: &Env, req: &Request, what: &str) -> Outcome {
    let p = backup_preview_in(&env.state, req).await.unwrap();
    assert_eq!(p.refused, None, "{what}");
    for x in p.tables.iter().filter(|x| x.exists) {
        assert!(x.structure_only && x.method == Method::Structure, "{what}: {} {:?} {:?} {:?}", x.name, x.method, x.blocked, x.changes);
    }
    assert_eq!(rows_to_delete(&p), 0, "{what}");
    let req = Request { confirm: p.confirm_name.clone(), confirm_rows: Some(0), ..req.clone() };
    backup_restore_in(&env.state, &req).await.unwrap_or_else(|e| panic!("{what}: {e:?}"))
}

/// Restores `e` both ways and undoes it: nothing changes, and the result claims nothing.
async fn changes_nothing(env: &Env, t: &Tab<'_>, kind: DbKind, id: &str, e: &Entry, what: &str) {
    let was = everything(t, kind).await;
    for delete_new_rows in [false, true] {
        let what = format!("{kind:?}, {what}, delete {delete_new_rows}");
        let out = restore(env, &Request { delete_new_rows, ..env.request(id, e) }, &what).await;
        same(&everything(t, kind).await, &was, &what);
        assert_eq!(out.tables.len(), e.tables.len(), "{what}: {out:?}");
        for d in &out.tables {
            assert_eq!((d.method, d.updated, d.inserted, d.deleted, d.lost.len()), (Method::Structure, 0, 0, 0, 0), "{what}: {d:?}");
        }
        let before = out.before_id.unwrap();
        for del in [true, false] {
            let p = backup_undo_preview_in(&env.state, id, &before, del).await.unwrap();
            backup_undo_in(&env.state, id, &before, del, p.confirm_name.clone(), Some(rows_to_delete(&p)), true).await.unwrap_or_else(|x| panic!("{what}, undo: {x:?}"));
            same(&everything(t, kind).await, &was, &format!("{what}, undo with delete {del}"));
        }
    }
}

fn no_data_in_snapshots(env: &Env) {
    let mut s = env.state.settings.get();
    s.backup.max_snapshot_mb = 0;
    env.state.settings.set(s).unwrap();
}

async fn snapshot_over_the_limit(kind: DbKind) {
    own_db(kind, "snapshot_over_the_limit", async |env, id, _| {
        let t = env.tab(id).await;
        for s in setup(kind) {
            t.ok(s).await;
        }
        fill(&t, kind, 1).await;
        over_the_limit(&t, kind).await;
        no_data_in_snapshots(env);
        let e = backup_snapshot_now_in(&env.state, id).await.unwrap();
        assert!(e.tables.iter().all(|x| x.structure_only), "{e:?}");
        // Rows added since, so there is something to delete.
        fill(&t, kind, 11).await;
        changes_nothing(env, &t, kind, id, &e, "snapshot").await;

        // As new tables: the old ones stay as they are.
        let was = everything(&t, kind).await;
        let only = e.tables.iter().filter(|x| ["keyed", "nokey"].contains(&x.name.as_str()));
        let tables = only.map(|x| x.schema.as_ref().map_or(x.name.clone(), |s| format!("{s}.{}", x.name))).collect();
        let req = Request { as_new: true, tables, ..env.request(id, &e) };
        let p = backup_preview_in(&env.state, &req).await.unwrap();
        backup_restore_in(&env.state, &Request { confirm: p.confirm_name.clone(), ..req }).await.unwrap();
        let now = everything(&t, kind).await;
        assert!(was.iter().filter(|(k, _)| !k.starts_with("definitions")).all(|(k, v)| now.get(k) == Some(v)), "{kind:?}: as new");
    })
    .await;
}

async fn before_drop_index(kind: DbKind) {
    own_db(kind, "before_drop_index", async |env, id, _| {
        let t = env.tab(id).await;
        for s in setup(kind) {
            t.ok(s).await;
        }
        fill(&t, kind, 1).await;
        let drop = if kind == DbKind::Mysql { "DROP INDEX nokey_v ON nokey" } else { "DROP INDEX nokey_v" };
        t.run_backup(drop, Choice::Auto).await.unwrap();
        let e = env.last(id);
        assert!(e.tables.iter().all(|x| x.structure_only), "{e:?}");
        // The index is there again: nothing to do.
        t.run_backup("CREATE INDEX nokey_v ON nokey (v)", Choice::Skip).await.unwrap();
        fill(&t, kind, 11).await;
        changes_nothing(env, &t, kind, id, &e, "before DROP INDEX").await;
        if kind == DbKind::Mysql {
            // The same for a MyISAM table, and one with a trigger.
            for n in ["myisam_nokey", "myisam", "trig_nokey", "parts_nokey"] {
                t.run_backup(&format!("CREATE INDEX i ON {n} (v)"), Choice::Skip).await.unwrap();
                t.run_backup(&format!("DROP INDEX i ON {n}"), Choice::Auto).await.unwrap();
                let e = env.last(id);
                assert!(e.tables.iter().all(|x| x.structure_only && x.name == n), "{e:?}");
                t.run_backup(&format!("CREATE INDEX i ON {n} (v)"), Choice::Skip).await.unwrap();
                changes_nothing(env, &t, kind, id, &e, n).await;
            }
        }
    })
    .await;
}

#[tokio::test]
async fn mysql_snapshot() {
    snapshot_over_the_limit(DbKind::Mysql).await;
}
#[tokio::test]
async fn postgres_snapshot() {
    snapshot_over_the_limit(DbKind::Postgres).await;
}
#[tokio::test]
async fn sqlite_snapshot() {
    snapshot_over_the_limit(DbKind::Sqlite).await;
}
#[tokio::test]
async fn mysql_drop_index() {
    before_drop_index(DbKind::Mysql).await;
}
#[tokio::test]
async fn postgres_drop_index() {
    before_drop_index(DbKind::Postgres).await;
}
/// SQLite makes no backup before `DROP INDEX`; before `ADD COLUMN` it makes one without data.
#[tokio::test]
async fn sqlite_add_column() {
    own_db(DbKind::Sqlite, "sqlite_add_column", async |env, id, _| {
        let t = env.tab(id).await;
        for s in setup(DbKind::Sqlite) {
            t.ok(s).await;
        }
        fill(&t, DbKind::Sqlite, 1).await;
        t.run_backup("DROP INDEX nokey_v", Choice::Auto).await.unwrap();
        assert_eq!(env.list(id).len(), 0);
        t.run_backup("ALTER TABLE nokey ADD COLUMN n INTEGER", Choice::Auto).await.unwrap();
        let e = env.last(id);
        assert!(e.tables.iter().all(|x| x.structure_only), "{e:?}");
        t.run_backup("UPDATE nokey SET n = 7", Choice::Skip).await.unwrap();
        let was = everything(&t, DbKind::Sqlite).await;
        let p = backup_preview_in(&env.state, &env.request(id, &e)).await.unwrap();
        assert_eq!(p.tables[0].method, Method::Blocked, "{p:?}");
        assert!(backup_restore_in(&env.state, &env.request(id, &e)).await.is_err());
        same(&everything(&t, DbKind::Sqlite).await, &was, "refused");
        t.run_backup("ALTER TABLE nokey DROP COLUMN n", Choice::Skip).await.unwrap();
        changes_nothing(env, &t, DbKind::Sqlite, id, &e, "column gone again").await;
    })
    .await;
}

#[tokio::test]
async fn mongodb_snapshot() {
    use futures_util::{FutureExt, TryStreamExt};
    use mongodb::bson::{doc, Document};
    let Some((cfg, pw, url)) = mongo_from_env() else { return skipped("mongodb_snapshot", "TEST_MONGO_URL not set") };
    let (env, db) = (Env::new(), format!("n115_so_{}", short()));
    let id = env.add(db_client_lib::store::config::ConnectionConfig { database: Some(db.clone()), ..cfg }, pw).await;
    let d = mongodb::Client::with_uri_str(&url).await.unwrap().database(&db);
    let work = async {
        for c in ["a", "b"] {
            d.collection::<Document>(c).insert_many([doc! { "_id": 1, "v": 1 }, doc! { "_id": 2, "v": 2 }]).await.unwrap();
            d.run_command(doc! { "createIndexes": c, "indexes": [{ "key": { "v": 1 }, "name": "by_v" }] }).await.unwrap();
        }
        d.collection::<Document>("a").insert_one(doc! { "_id": 0, "v": "x".repeat(2_000_000) }).await.unwrap();
        no_data_in_snapshots(&env);
        let e = backup_snapshot_now_in(&env.state, &id).await.unwrap();
        assert!(e.tables.len() == 2 && e.tables.iter().all(|x| x.structure_only), "{e:?}");
        d.collection::<Document>("a").insert_one(doc! { "_id": 3, "v": 3 }).await.unwrap();
        let all = async || {
            let mut out = Vec::new();
            let mut names = d.list_collection_names().await.unwrap();
            names.sort();
            for c in names {
                let c = d.collection::<Document>(&c);
                let docs: Vec<Document> = c.find(doc! {}).sort(doc! { "_id": 1 }).await.unwrap().try_collect().await.unwrap();
                out.push((c.name().to_owned(), docs, c.list_index_names().await.unwrap()));
            }
            out
        };
        let was = all().await;
        for delete_new_rows in [false, true] {
            let out = restore(&env, &Request { delete_new_rows, ..env.request(&id, &e) }, "MongoDB").await;
            assert_eq!(all().await, was, "delete {delete_new_rows}");
            assert!(out.tables.iter().all(|x| x.method == Method::Structure && x.inserted + x.updated + x.deleted == 0), "{out:?}");
            env.undo(&id, &out.before_id.unwrap()).await;
            assert_eq!(all().await, was, "undo, delete {delete_new_rows}");
        }
    };
    let r = std::panic::AssertUnwindSafe(work).catch_unwind().await;
    d.drop().await.unwrap();
    if let Err(p) = r {
        std::panic::resume_unwind(p);
    }
}

/// PostgreSQL alone changes a table's structure back when there is no data in the backup. The
/// preview names the columns whose values go or may change, and the undo has them all again.
#[tokio::test]
async fn postgres_columns_changed_since() {
    own_db(DbKind::Postgres, "postgres_columns_changed_since", async |env, id, _| {
        let t = env.tab(id).await;
        t.ok("CREATE TABLE a (id INT PRIMARY KEY, v INT, w TEXT, r INT)").await;
        t.ok("INSERT INTO a VALUES (1, 1, 'x', 1)").await;
        no_data_in_snapshots(env);
        let snap = backup_snapshot_now_in(&env.state, id).await.unwrap();
        t.run_backup("ALTER TABLE a ADD COLUMN \"N, 1\" TEXT", Choice::Auto).await.unwrap();
        let add = env.last(id);
        // A backup of some rows, and one of all of them.
        t.run_backup("UPDATE a SET w = 'some' WHERE id = 1", Choice::Auto).await.unwrap();
        let some = env.last(id);
        assert!(some.tables[0].partial, "{some:?}");
        for s in [
            "ALTER TABLE a ALTER COLUMN v TYPE NUMERIC(8,2)",
            "ALTER TABLE a ADD COLUMN later INT DEFAULT 5",
            "ALTER TABLE a ALTER COLUMN w SET DEFAULT 'd'",
            "CREATE INDEX ON a (w)",
            "INSERT INTO a VALUES (2, 2.75, 'y', 2, 'kept', 6)",
        ] {
            t.ok(s).await;
        }
        let was = everything(&t, DbKind::Postgres).await;
        let rows = t.rows("SELECT * FROM a ORDER BY id").await;
        for (e, dropped, retyped) in [(&snap, vec!["N, 1", "later"], vec!["v"]), (&add, vec!["N, 1", "later"], vec!["v"]), (&some, vec!["later"], vec!["v"])] {
            for delete_new_rows in [false, true] {
                let req = Request { delete_new_rows, ..env.request(id, e) };
                let p = backup_preview_in(&env.state, &req).await.unwrap();
                assert_eq!((&p.tables[0].dropped_columns, &p.tables[0].retyped_columns), (&dropped.iter().map(|x| (*x).to_owned()).collect(), &retyped.iter().map(|x| (*x).to_owned()).collect()), "{p:?}");
                let req = Request { confirm: p.confirm_name.clone(), confirm_rows: Some(rows_to_delete(&p)), ..req };
                let out = backup_restore_in(&env.state, &req).await.unwrap();
                assert_eq!(t.rows("SELECT id FROM a").await.len(), 2);
                assert_ne!(t.rows("SELECT * FROM a ORDER BY id").await, rows);
                env.undo(id, &out.before_id.unwrap()).await;
                // (Columns put back go last: compared by name.)
                assert_eq!(t.rows("SELECT id, v, w, r, \"N, 1\", later FROM a ORDER BY id").await, rows, "{:?}", e.source);
                let types = "SELECT column_name, data_type, column_default FROM information_schema.columns WHERE table_name = 'a' ORDER BY 1";
                assert_eq!(t.rows(types).await.len(), 6);
            }
        }
        assert_eq!(everything(&t, DbKind::Postgres).await.keys().collect::<Vec<_>>(), was.keys().collect::<Vec<_>>());
        // Nothing about columns when only an index or a default differs.
        t.ok("ALTER TABLE a DROP COLUMN later").await;
        t.ok("ALTER TABLE a DROP COLUMN \"N, 1\"").await;
        t.ok("ALTER TABLE a ALTER COLUMN v TYPE INT").await;
        let p = backup_preview_in(&env.state, &env.request(id, &snap)).await.unwrap();
        assert!(!p.tables[0].changes.is_empty() && p.tables[0].dropped_columns.is_empty() && p.tables[0].retyped_columns.is_empty(), "{p:?}");
    })
    .await;
}

/// A column going back to its old type changes the values of rows the backup doesn't have: said
/// unless the backup has the table whole and no row was certainly added since.
#[tokio::test]
async fn postgres_retyped_since_a_backup_with_rows() {
    own_db(DbKind::Postgres, "postgres_retyped_since_a_backup_with_rows", async |env, id, _| {
        let t = env.tab(id).await;
        for s in ["CREATE TABLE a (id INT PRIMARY KEY, v INT, d DATE, w TEXT)", "CREATE TABLE b (id INT, v INT, d DATE, w TEXT)"] {
            t.ok(s).await;
        }
        for n in ["a", "b"] {
            t.ok(&format!("INSERT INTO {n} VALUES (1, 1, '2026-01-01', 'x'), (2, 2, '2026-01-02', 'y'), (3, 3, '2026-01-03', 'z')")).await;
        }
        let whole = backup_snapshot_now_in(&env.state, id).await.unwrap();
        t.run_backup("UPDATE a SET w = 'some' WHERE id = 1", Choice::Auto).await.unwrap();
        let some = env.last(id);
        for n in ["a", "b"] {
            t.ok(&format!("ALTER TABLE {n} ALTER v TYPE NUMERIC(8,2), ALTER d TYPE TIMESTAMP")).await;
            t.ok(&format!("UPDATE {n} SET v = v + 0.75, d = d + interval '5 hours'")).await;
        }
        let both = async |e: &Entry, tables: &[&str], warned: bool, what: &str| {
            let was = everything(&t, DbKind::Postgres).await;
            for delete_new_rows in [false, true] {
                let req = Request { delete_new_rows, tables: tables.iter().map(|x| (*x).to_owned()).collect(), ..env.request(id, e) };
                let p = backup_preview_in(&env.state, &req).await.unwrap();
                for x in p.tables.iter().filter(|x| x.selected) {
                    let want: &[&str] = if warned { &["v", "d"] } else { &[] };
                    assert_eq!(x.retyped_columns, want, "{what}, delete {delete_new_rows}: {x:?}");
                }
                let req = Request { confirm: p.confirm_name.clone(), confirm_rows: Some(rows_to_delete(&p)), confirm_uncounted: true, ..req };
                let out = backup_restore_in(&env.state, &req).await.unwrap();
                assert_ne!(everything(&t, DbKind::Postgres).await, was);
                let before = out.before_id.unwrap();
                let p = backup_undo_preview_in(&env.state, id, &before, true).await.unwrap();
                backup_undo_in(&env.state, id, &before, true, p.confirm_name.clone(), Some(rows_to_delete(&p)), true).await.unwrap();
                same(&everything(&t, DbKind::Postgres).await, &was, &format!("{what}, undone"));
            }
        };
        both(&whole, &["public.a"], false, "no row added").await;
        // (Without a key nothing tells which rows were added.)
        both(&whole, &["public.b"], true, "no key").await;
        both(&some, &["public.a"], true, "some rows").await;
        // As many rows as before, but one of them is another.
        t.ok("DELETE FROM a WHERE id = 3").await;
        both(&whole, &["public.a"], false, "a row gone").await;
        t.ok("INSERT INTO a VALUES (4, 2.75, '2026-01-04 13:14:15', 'new')").await;
        both(&whole, &["public.a"], true, "a row added").await;
        // The key itself has another type now: not compared.
        t.ok("DELETE FROM a WHERE id = 4").await;
        t.ok("ALTER TABLE a ALTER id TYPE BIGINT").await;
        let p = backup_preview_in(&env.state, &Request { tables: vec!["public.a".into()], ..env.request(id, &whole) }).await.unwrap();
        assert_eq!(p.tables[0].retyped_columns, ["id", "v", "d"], "{p:?}");
    })
    .await;
}

/// MySQL builds the table again with its old columns and carries the rows over that the backup
/// doesn't have: what doesn't fit there is changed without an error.
#[tokio::test]
async fn mysql_columns_changed_since() {
    own_db(DbKind::Mysql, "mysql_columns_changed_since", async |env, id, _| {
        let t = env.tab(id).await;
        t.ok("CREATE TABLE a (id INT PRIMARY KEY, u3 VARCHAR(20) CHARACTER SET utf8mb3, short VARCHAR(5), tiny TINYINT, pos INT UNSIGNED, e ENUM('x','y'), filled INT NOT NULL, whole INT, d DATE, \
              ordered VARCHAR(20) CHARACTER SET utf8mb4 COLLATE utf8mb4_bin, free INT NULL, same INT DEFAULT 1) DEFAULT CHARSET utf8mb4").await;
        // The table's default only: its columns go by it.
        t.ok("CREATE TABLE b (id INT PRIMARY KEY, n VARCHAR(20), i INT) DEFAULT CHARSET utf8mb3").await;
        t.ok("CREATE TABLE nokey (id INT, n VARCHAR(20))").await;
        t.ok("INSERT INTO a VALUES (1, 'x', 'abc', 1, 1, 'x', 1, 1, '2026-01-01', 'o', 1, 1), (2, 'x', 'abc', 1, 1, 'y', 1, 1, '2026-01-01', 'o', 1, 1)").await;
        t.ok("INSERT INTO b VALUES (1, 'x', 1)").await;
        t.ok("INSERT INTO nokey VALUES (1, 'x')").await;
        let whole = backup_snapshot_now_in(&env.state, id).await.unwrap();
        t.run_backup("UPDATE a SET same = 2 WHERE id = 1", Choice::Auto).await.unwrap();
        let some = env.last(id);
        t.ok("ALTER TABLE a MODIFY u3 VARCHAR(20) CHARACTER SET utf8mb4, MODIFY short VARCHAR(50), MODIFY tiny INT, MODIFY pos INT, MODIFY e ENUM('x','y','z'), MODIFY filled INT NULL, \
              MODIFY whole DECIMAL(8,2), MODIFY d DATETIME, MODIFY ordered VARCHAR(20) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_ai_ci, MODIFY free INT NOT NULL DEFAULT 0, MODIFY same INT DEFAULT 5, \
              ADD COLUMN later TEXT").await;
        t.ok("ALTER TABLE b CONVERT TO CHARACTER SET utf8mb4").await;
        t.ok("ALTER TABLE nokey MODIFY n VARCHAR(40)").await;
        let gone: &[&str] = &["later"];
        let changed: &[&str] = &["u3", "short", "tiny", "pos", "e", "filled", "whole", "d"];
        let said = async |e: &Entry, table: &str| {
            let req = Request { tables: vec![table.to_owned()], ..env.request(id, e) };
            let p = backup_preview_in(&env.state, &req).await.unwrap();
            let x = p.tables.iter().find(|x| x.name == table).unwrap().clone();
            assert!(x.blocked.is_none(), "{x:?}");
            (x.dropped_columns, x.retyped_columns)
        };
        let want = |d: &[&str], r: &[&str]| (d.iter().map(|x| (*x).to_owned()).collect::<Vec<_>>(), r.iter().map(|x| (*x).to_owned()).collect::<Vec<_>>());
        // Whole, and no row added: the values in the backup go back as they were.
        assert_eq!(said(&whole, "a").await, want(gone, &[]));
        assert_eq!(said(&whole, "b").await, want(&[], &[]));
        assert_eq!(said(&whole, "nokey").await, want(&[], &["n"]), "nothing tells which rows were added");
        assert_eq!(said(&some, "a").await, want(gone, changed));
        // A row added, with values that don't fit.
        t.ok("INSERT INTO a VALUES (9, 'x😀', 'much longer', 70000, -5, 'z', NULL, 2.75, '2026-01-04 13:14:15', 'o', 3, 1, 'late')").await;
        t.ok("INSERT INTO b VALUES (9, 'x😀', 1)").await;
        assert_eq!(said(&whole, "a").await, want(gone, changed));
        assert_eq!(said(&whole, "b").await, want(&[], &["n"]));

        let was = everything(&t, DbKind::Mysql).await;
        let req = Request { tables: vec!["a".into(), "b".into()], ..env.request(id, &whole) };
        let out = env.restore(&req).await;
        let row = t.rows("SELECT HEX(u3), short, tiny, pos, e, filled, whole, d FROM a WHERE id = 9").await;
        assert_eq!(row[0], ["783F", "much ", "127", "0", "", "0", "3", "2026-01-04"], "the values the reminder is about");
        let before = out.before_id.unwrap();
        let p = backup_undo_preview_in(&env.state, id, &before, true).await.unwrap();
        backup_undo_in(&env.state, id, &before, true, p.confirm_name.clone(), Some(rows_to_delete(&p)), true).await.unwrap();
        same(&everything(&t, DbKind::Mysql).await, &was, "undone");
    })
    .await;
}

/// SQLite builds the table again too.
#[tokio::test]
async fn sqlite_columns_changed_since() {
    own_db(DbKind::Sqlite, "sqlite_columns_changed_since", async |env, id, _| {
        let t = env.tab(id).await;
        t.ok("CREATE TABLE a (id INTEGER PRIMARY KEY, v INTEGER, w TEXT)").await;
        t.ok("INSERT INTO a VALUES (1, 1, 'x'), (2, 2, 'y')").await;
        let whole = backup_snapshot_now_in(&env.state, id).await.unwrap();
        for s in ["DROP TABLE a", "CREATE TABLE a (id INTEGER PRIMARY KEY, v TEXT, w TEXT, later TEXT)", "INSERT INTO a VALUES (1, '1', 'x', NULL), (2, '2', 'y', NULL)"] {
            t.ok(s).await;
        }
        let said = async || {
            let p = backup_preview_in(&env.state, &env.request(id, &whole)).await.unwrap();
            (p.tables[0].dropped_columns.clone(), p.tables[0].retyped_columns.clone())
        };
        assert_eq!(said().await, (vec!["later".to_owned()], vec![]));
        t.ok("INSERT INTO a VALUES (9, '007', 'z', 'late')").await;
        assert_eq!(said().await, (vec!["later".to_owned()], vec!["v".to_owned()]));
        let was = everything(&t, DbKind::Sqlite).await;
        let out = env.restore(&env.request(id, &whole)).await;
        assert_eq!(t.rows("SELECT typeof(v), CAST(v AS TEXT) FROM a WHERE id = 9").await[0], ["integer", "7"], "the value the reminder is about");
        let before = out.before_id.unwrap();
        let p = backup_undo_preview_in(&env.state, id, &before, true).await.unwrap();
        backup_undo_in(&env.state, id, &before, true, p.confirm_name.clone(), Some(rows_to_delete(&p)), true).await.unwrap();
        same(&everything(&t, DbKind::Sqlite).await, &was, "undone");
    })
    .await;
}

/// Redis has no structure: a snapshot always has the values (too many keys: none is made).
#[tokio::test]
async fn redis_snapshot() {
    let Some((cfg, pw, url)) = redis_from_env() else { return skipped("redis_snapshot", "TEST_REDIS_URL not set") };
    let env = Env::new();
    let id = env.add(cfg, pw).await;
    let mut c = redis::Client::open(url.as_str()).unwrap().get_multiplexed_async_connection().await.unwrap();
    let _: () = redis::cmd("SELECT").arg(13).query_async(&mut c).await.unwrap();
    let key = format!("n115_so:{}", short());
    let _: () = redis::cmd("SET").arg(&key).arg("v").query_async(&mut c).await.unwrap();
    no_data_in_snapshots(&env);
    let e = backup_snapshot_now_in(&env.state, &id).await;
    let _: () = redis::cmd("DEL").arg(&key).query_async(&mut c).await.unwrap();
    let e = e.unwrap();
    assert!(e.content == Content::Full && e.tables.iter().all(|x| !x.structure_only && x.rows > 0), "{e:?}");
}

/// MySQL / MariaDB `ALTER TABLE t ENGINE=…`: to an engine that may not keep the rows (BLACKHOLE
/// keeps none; MEMORY, used on MariaDB where BLACKHOLE is a plugin not loaded by default, loses
/// them on restart) the whole table is backed up first and restoring brings the rows back; to
/// InnoDB, as before, only the structure.
#[tokio::test]
async fn mysql_engines_that_may_not_keep_rows() {
    for (var, engine) in [("TEST_MYSQL84_URL", "BLACKHOLE"), ("TEST_MYSQL57_URL", "BLACKHOLE"), ("TEST_MARIADB_URL", "MEMORY")] {
        own_db_on(var, "engine_rows", async |env, id, _| {
            let t = env.tab(id).await;
            t.ok("CREATE TABLE e (id INT PRIMARY KEY, v VARCHAR(10)) ENGINE=InnoDB").await;
            t.ok("INSERT INTO e VALUES (1, 'a'), (2, 'b'), (3, 'c')").await;
            let rows = [["1", "a"], ["2", "b"], ["3", "c"]];
            let last = |what: &str| {
                let list = env.list(id);
                let e = list.last().unwrap_or_else(|| panic!("{var} {what}: no backup")).clone();
                let tables: Vec<(String, u64, bool)> = e.tables.iter().map(|t| (t.name.clone(), t.rows, t.structure_only)).collect();
                (list.len(), e, tables)
            };
            t.run_backup("ALTER TABLE e ENGINE=InnoDB", Choice::Auto).await.unwrap();
            let (n, _, tables) = last("InnoDB");
            assert_eq!(tables, [("e".to_owned(), 0, true)], "{var}: structure only, as before");
            t.run_backup(&format!("ALTER TABLE e ENGINE={engine}"), Choice::Auto).await.unwrap();
            let (m, entry, tables) = last(engine);
            assert_eq!((m, tables), (n + 1, vec![("e".to_owned(), 3, false)]), "{var}: the rows");
            if engine == "BLACKHOLE" {
                assert!(t.rows("SELECT * FROM e").await.is_empty(), "{var}: BLACKHOLE kept nothing");
            }
            env.restore(&env.request(id, &entry)).await;
            assert_eq!(t.rows("SELECT id, v FROM e ORDER BY id").await, rows, "{var}: restored");
        })
        .await;
    }
}
