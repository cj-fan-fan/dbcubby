//! PostgreSQL: changing a column of a table changes it in every partition and child table below
//! it, with the values there. A restore that would do that to a table it doesn't back up first is
//! refused, and nothing changes (1.15.1; until 1.15.0 those values went, and the undo put the
//! column back without them). Needs `TEST_PG_URL`.

mod backup_common;

use std::collections::BTreeMap;

use backup_common::*;
use db_client_lib::backup::before::Choice;
use db_client_lib::backup::model::Entry;
use db_client_lib::backup::restore::{self, rows_to_delete, Method, Preview, Request};
use db_client_lib::commands::backup::{backup_restore_in, backup_snapshot_now_in, backup_undo_in, backup_undo_preview_in};
use db_client_lib::drivers::DbKind;
use db_client_lib::store::config::ConnectionConfig;

type State = BTreeMap<String, Vec<String>>;

/// Everything there is in the database: each table's own rows (by column name: a column put back
/// goes last), and how columns, indexes, keys, triggers and families are defined.
async fn everything(t: &Tab<'_>) -> State {
    const NS: &str = "c.relnamespace = 'public'::regnamespace";
    let mut out = BTreeMap::new();
    let mut list = async |name: String, sql: &str| {
        let mut rows: Vec<String> = t.rows(sql).await.into_iter().map(|r| r.join("|")).collect();
        rows.sort();
        out.insert(name, rows);
    };
    for r in t.rows(&format!("SELECT quote_ident(relname) FROM pg_class c WHERE relkind IN ('r', 'p') AND {NS}")).await {
        list(format!("rows of {}", r[0]), &format!("SELECT to_jsonb(x)::text FROM ONLY {} x", r[0])).await;
    }
    for (name, sql) in [
        ("columns", format!("SELECT c.relname, a.attname, format_type(a.atttypid, a.atttypmod), a.attnotnull, a.attidentity, a.attgenerated, a.attislocal, a.attinhcount, a.attcollation::regcollation, pg_get_expr(d.adbin, d.adrelid), col_description(c.oid, a.attnum) FROM pg_attribute a JOIN pg_class c ON c.oid = a.attrelid LEFT JOIN pg_attrdef d ON d.adrelid = c.oid AND d.adnum = a.attnum WHERE {NS} AND c.relkind IN ('r', 'p') AND a.attnum > 0 AND NOT a.attisdropped")),
        ("constraints", "SELECT conrelid::regclass, conname, pg_get_constraintdef(oid), conislocal, coninhcount FROM pg_constraint WHERE connamespace = 'public'::regnamespace".into()),
        ("indexes", "SELECT indexdef FROM pg_indexes WHERE schemaname = 'public'".into()),
        ("triggers", "SELECT pg_get_triggerdef(oid), tgenabled FROM pg_trigger WHERE NOT tgisinternal".into()),
        ("families", "SELECT inhrelid::regclass, inhparent::regclass, inhseqno FROM pg_inherits".into()),
    ] {
        list(name.into(), &sql).await;
    }
    out
}

fn differences(now: &State, was: &State) -> String {
    let mut out = Vec::new();
    for k in now.keys().chain(was.keys()).collect::<std::collections::BTreeSet<_>>() {
        let (a, b) = (now.get(k).cloned().unwrap_or_default(), was.get(k).cloned().unwrap_or_default());
        if a != b {
            let only = |x: &[String], y: &[String]| x.iter().filter(|v| !y.contains(v)).cloned().collect::<Vec<_>>().join("\n      ");
            out.push(format!("  {k}:\n    now\n      {}\n    was\n      {}", only(&a, &b), only(&b, &a)));
        }
    }
    out.join("\n")
}

async fn run(t: &Tab<'_>, sql: &str) {
    for s in sql.split(';').map(str::trim).filter(|s| !s.is_empty()) {
        t.run_backup(s, Choice::Skip).await.unwrap_or_else(|e| panic!("{s}: {e}"));
    }
}

const PARTS: &str = "CREATE TABLE p (id INT PRIMARY KEY, v INT, w TEXT) PARTITION BY RANGE (id); \
    CREATE TABLE p1 PARTITION OF p FOR VALUES FROM (0) TO (10); \
    CREATE TABLE p2 PARTITION OF p FOR VALUES FROM (10) TO (100) PARTITION BY RANGE (id); \
    CREATE TABLE p2a PARTITION OF p2 DEFAULT; \
    INSERT INTO p VALUES (1, 1, 'a'), (2, 2, 'b'), (11, 11, 'c')";
const HEIRS: &str = "CREATE TABLE p (id INT PRIMARY KEY, v INT, w TEXT); \
    CREATE TABLE p1 (own TEXT, PRIMARY KEY (id)) INHERITS (p); \
    CREATE TABLE p2 (PRIMARY KEY (id)) INHERITS (p1); \
    INSERT INTO p VALUES (1, 1, 'a'); INSERT INTO p1 VALUES (2, 2, 'b', 'o'); INSERT INTO p2 VALUES (3, 3, 'c', 'o')";


const CHANGES: &[(&str, &str, &str)] = &[
    // (what the restore has to do, before the backup, after it)
    ("drop", "", "ALTER TABLE p ADD COLUMN IF NOT EXISTS note TEXT; UPDATE p SET note = 'n' || id"),
    ("add", "", "ALTER TABLE p DROP COLUMN w"),
    ("type", "", "ALTER TABLE p ALTER v TYPE NUMERIC(8,2); UPDATE p SET v = v + 0.75"),
    ("no longer generated", "", "ALTER TABLE p DROP COLUMN v; ALTER TABLE p ADD COLUMN v INT GENERATED ALWAYS AS (id * 2) STORED"),
    ("generated again", "ALTER TABLE p ADD COLUMN g INT GENERATED ALWAYS AS (id * 2) STORED", "ALTER TABLE p ALTER g DROP EXPRESSION; UPDATE p SET g = 5"),
];

fn confirmed(req: &Request, p: &Preview) -> Request {
    Request { confirm: p.confirm_name.clone(), confirm_rows: Some(rows_to_delete(p)), confirm_uncounted: true, ..req.clone() }
}

/// The restore is refused in the preview and by the restore itself; nothing changes, and no
/// backup is left behind. Returns the reason.
async fn refused(env: &Env, t: &Tab<'_>, id: &str, req: &Request, table: &str, what: &str) -> String {
    let (was, entries) = (everything(t).await, env.list(id).len());
    let mut why = String::new();
    for delete_new_rows in [false, true] {
        let req = Request { delete_new_rows, ..req.clone() };
        let p = env.preview(&req).await;
        let x = p.tables.iter().find(|x| x.name == table).unwrap();
        assert_eq!(x.method, Method::Blocked, "{what}: {x:?}");
        assert!(x.dropped_columns.is_empty() && x.retyped_columns.is_empty(), "{what}: {x:?}");
        why = x.blocked.clone().unwrap();
        let e = backup_restore_in(&env.state, &confirmed(&req, &p)).await.unwrap_err();
        assert_eq!(e.code.as_deref(), Some("BACKUP_TABLE_BLOCKED"), "{what}: {e:?}");
        assert_eq!(differences(&everything(t).await, &was), "", "{what}");
        assert_eq!(env.list(id).len(), entries, "{what}");
    }
    why
}

/// Restores (new rows kept, then deleted) and undoes it: the undo gives every table back as it
/// was; `then`, if given, is how it must be after the restore.
async fn there_and_back(env: &Env, t: &Tab<'_>, id: &str, req: &Request, then: Option<&State>, what: &str) {
    let was = everything(t).await;
    for delete_new_rows in [true, false] {
        let req = Request { delete_new_rows, ..req.clone() };
        let p = env.preview(&req).await;
        let out = backup_restore_in(&env.state, &confirmed(&req, &p)).await.unwrap_or_else(|e| panic!("{what}: {e:?}"));
        if let Some(then) = then {
            assert_eq!(differences(&everything(t).await, then), "", "{what}, restored, delete {delete_new_rows}");
        }
        let before = out.before_id.unwrap();
        let p = backup_undo_preview_in(&env.state, id, &before, true).await.unwrap();
        backup_undo_in(&env.state, id, &before, true, p.confirm_name.clone(), Some(rows_to_delete(&p)), true).await.unwrap_or_else(|e| panic!("{what}, undo: {e:?}"));
        assert_eq!(differences(&everything(t).await, &was), "", "{what}, undone, delete {delete_new_rows}");
    }
}

fn only(env: &Env, id: &str, e: &Entry, tables: &[&str]) -> Request {
    Request { tables: tables.iter().map(|x| format!("public.{x}")).collect(), ..env.request(id, e) }
}

/// The parent's column changes and what is below it isn't in the restore.
#[tokio::test]
async fn parent_alone() {
    for (name, setup) in [("partitions", PARTS), ("children", HEIRS)] {
        for (what, first, change) in CHANGES {
            own_db(DbKind::Postgres, "parent_alone", async |env, id, _| {
                let t = env.tab(id).await;
                run(&t, setup).await;
                run(&t, first).await;
                let snap = backup_snapshot_now_in(&env.state, id).await.unwrap();
                // An automatic backup without data: only `p` is in it.
                let (one, rest) = change.split_once(';').unwrap_or((change, ""));
                t.run_backup(one, Choice::Auto).await.unwrap();
                let auto = env.last(id);
                run(&t, rest).await;
                let what = format!("{name}, {what}");
                let why = refused(env, &t, id, &only(env, id, &snap, &["p"]), "p", &what).await;
                assert!(why.contains("p1") && why.contains("p2"), "{why}");
                if one == "ALTER TABLE p ADD COLUMN IF NOT EXISTS note TEXT" {
                    assert!(auto.tables.len() == 1 && auto.tables[0].structure_only, "{auto:?}");
                    let why = refused(env, &t, id, &env.request(id, &auto), "p", &format!("{what}, automatic backup")).await;
                    assert!(!why.contains("勾上") && !why.contains("select them"), "they aren't in it: {why}");
                }
                // As a new table it can be restored.
                let req = Request { as_new: true, ..only(env, id, &snap, &["p1"]) };
                let p = env.preview(&req).await;
                assert!(p.tables.iter().all(|x| x.method != Method::Blocked || name == "partitions"), "{p:?}");
            })
            .await;
        }
    }
}

/// Every table below is restored too: the result is exactly the backup, the undo exactly what
/// was there, whatever the names' order; or the preview refuses it.
async fn together(name: &str, setup: &str, blocked: &[&str]) {
    for (what, first, change) in CHANGES {
        own_db(DbKind::Postgres, "together", async |env, id, _| {
            let t = env.tab(id).await;
            run(&t, setup).await;
            run(&t, first).await;
            let e = backup_snapshot_now_in(&env.state, id).await.unwrap();
            let then = everything(&t).await;
            run(&t, change).await;
            let name = format!("{name}, {what}");
            let req = env.request(id, &e);
            let p = env.preview(&req).await;
            if blocked.contains(what) {
                let x = p.tables.iter().find(|x| x.method == Method::Blocked).unwrap_or_else(|| panic!("{name}: {p:?}"));
                refused(env, &t, id, &req, &x.name, &name).await;
            } else {
                there_and_back(env, &t, id, &req, Some(&then), &name).await;
            }
        })
        .await;
    }
}

#[tokio::test]
async fn children_together() {
    together("children", HEIRS, &[]).await;
    let nokey = HEIRS.replace(" PRIMARY KEY,", ",").replace("(own TEXT, PRIMARY KEY (id))", "(own TEXT)").replace("(PRIMARY KEY (id))", "()");
    together("children, no key", &nokey, &[]).await;
    let two = format!("{HEIRS}; CREATE TABLE q (id INT, z INT); CREATE TABLE p3 (PRIMARY KEY (id)) INHERITS (p, q); INSERT INTO p3 VALUES (4, 4, 'd', 4)");
    together("another parent", &two, &[]).await;
}

/// The child's name comes first, so it comes first in the backup too.
#[tokio::test]
async fn parents_come_first() {
    together("child first", &HEIRS.replace("p1", "a2").replace("p2", "a1"), &[]).await;
}

/// The child has the column itself as well: one that is or was generated can't be put back.
#[tokio::test]
async fn child_has_the_column_itself() {
    let own = HEIRS.replace("(own TEXT", "(own TEXT, v INT, w TEXT, note TEXT, g INT GENERATED ALWAYS AS (id * 2) STORED").replace("INSERT INTO p1 VALUES (2, 2, 'b', 'o')", "INSERT INTO p1 VALUES (2, 2, 'b', 'o', 'n')").replace("'c', 'o')", "'c', 'o', 'n')");
    together("own column", &own, &["no longer generated", "generated again"]).await;
}

/// Only the child is restored, and the column comes from the parent: said in the preview.
#[tokio::test]
async fn child_alone() {
    for (name, setup) in [("partitions", PARTS), ("children", HEIRS)] {
        for (what, first, change) in CHANGES.iter().filter(|c| name == "partitions" || c.0 != "add") {
            own_db(DbKind::Postgres, "child_alone", async |env, id, _| {
                let t = env.tab(id).await;
                run(&t, setup).await;
                run(&t, first).await;
                t.run_backup("DELETE FROM ONLY p1 WHERE id < 100", Choice::Auto).await.unwrap();
                let e = env.last(id);
                run(&t, change).await;
                let why = refused(env, &t, id, &only(env, id, &e, &["p1"]), "p1", &format!("{name}, {what}")).await;
                assert!(why.contains("public.p") || why.contains("p2"), "{why}");
            })
            .await;
        }
    }
}

/// An index, a constraint, a default or a comment differs: restored as before, the parent alone.
#[tokio::test]
async fn other_differences_are_fine() {
    for (name, setup) in [("partitions", PARTS), ("children", HEIRS)] {
        own_db(DbKind::Postgres, "other_differences_are_fine", async |env, id, _| {
            let t = env.tab(id).await;
            run(&t, setup).await;
            let before = everything(&t).await;
            t.run_backup("ALTER TABLE p ALTER w SET DEFAULT 'd'", Choice::Auto).await.unwrap();
            let e = env.last(id);
            run(&t, "ALTER TABLE p ADD CONSTRAINT chk CHECK (v > 0); COMMENT ON COLUMN p.w IS 'c'").await;
            assert_ne!(differences(&everything(&t).await, &before), "");
            let req = only(env, id, &e, &["p"]);
            let p = env.preview(&req).await;
            assert!(p.tables[0].method != Method::Blocked && !p.tables[0].changes.is_empty(), "{p:?}");
            there_and_back(env, &t, id, &req, None, name).await;
        })
        .await;
    }
}

/// A partition (or child) that comes after the preview: the restore looks again itself, with
/// the tables locked.
#[tokio::test]
async fn partition_added_after_the_preview() {
    for (setup, add) in [
        (format!("{PARTS}; ALTER TABLE p ADD COLUMN u INT"), "CREATE TABLE p9 PARTITION OF p FOR VALUES FROM (100) TO (200)"),
        ("CREATE TABLE p (id INT PRIMARY KEY, v INT)".to_owned(), "CREATE TABLE p9 (own INT) INHERITS (p)"),
        ("CREATE TABLE p (id INT PRIMARY KEY, v INT)".to_owned(), "CREATE TABLE p9 (id INT, c p)"),
    ] {
        own_db(DbKind::Postgres, "partition_added_after_the_preview", async |env, id, db| {
            let t = env.tab(id).await;
            run(&t, &setup).await;
            if setup.contains("PARTITION") {
                run(&t, "DROP TABLE p1, p2").await;
            }
            t.run_backup("ALTER TABLE p ADD COLUMN note TEXT", Choice::Auto).await.unwrap();
            let e = env.last(id);
            let cfg = env.state.store.get(id).await.unwrap();
            let conn = env.state.open_dedicated(id, Some(db)).await.unwrap();
            let rel = conn.relational().unwrap().clone();
            let target = restore::Target { cfg: &cfg, database: db };
            let req = env.request(id, &e);
            let p = restore::preview(&env.state.backups, &*rel, &target, &e, &req).await.unwrap();
            assert_ne!(p.tables[0].method, Method::Blocked, "{p:?}");
            run(&t, add).await;
            run(&t, if add.contains("c p") { "INSERT INTO p9 VALUES (1, ROW(1, 1, 'kept'))" } else { "INSERT INTO p9 (id, v, note) VALUES (150, 1, 'kept')" }).await;
            let (was, entries) = (everything(&t).await, env.list(id).len());
            let cancel = std::sync::atomic::AtomicBool::new(false);
            let x = restore::restore(&env.state.backups, &*rel, &target, &e, &confirmed(&req, &p), &p, &cancel).await.unwrap_err();
            assert_eq!(x.code.as_deref(), Some("BACKUP_TABLE_BLOCKED"), "{x:?}");
            assert!(x.message.contains("p9"), "{x:?}");
            assert_eq!(differences(&everything(&t).await, &was), "");
            assert_eq!(env.list(id).len(), entries);
            conn.base().close().await.unwrap();
        })
        .await;
    }
}

/// A column of another table has this table's row type: what that table holds goes with the column.
#[tokio::test]
async fn row_type_in_another_table() {
    for holder in [
        "CREATE TABLE x (id INT, c p); INSERT INTO x SELECT 1, p FROM p",
        "CREATE TABLE x (id INT, c p[]); INSERT INTO x SELECT 1, array_agg(p) FROM p",
        "CREATE DOMAIN dom AS p; CREATE TABLE x (id INT, c dom); INSERT INTO x SELECT 1, p FROM p",
        "CREATE TYPE comp AS (a INT, b p); CREATE TABLE x (id INT, c comp); INSERT INTO x SELECT 1, ROW(1, p)::comp FROM p",
        "CREATE TABLE x (id INT, c p) PARTITION BY RANGE (id); CREATE TABLE x1 PARTITION OF x DEFAULT; INSERT INTO x SELECT 1, p FROM p",
    ] {
        for (what, change) in [("drop", "ALTER TABLE p ADD COLUMN note TEXT; UPDATE p SET note = 'kept'"), ("add", "ALTER TABLE p DROP COLUMN w")] {
            own_db(DbKind::Postgres, "row_type_in_another_table", async |env, id, _| {
                let t = env.tab(id).await;
                run(&t, "CREATE TABLE p (id INT PRIMARY KEY, v INT, w TEXT); INSERT INTO p VALUES (1, 1, 'a')").await;
                let (one, rest) = change.split_once(';').unwrap_or((change, ""));
                t.run_backup(one, Choice::Auto).await.unwrap();
                let e = env.last(id);
                run(&t, rest).await;
                run(&t, holder).await;
                let what = format!("{what}: {holder}");
                let why = refused(env, &t, id, &env.request(id, &e), "p", &what).await;
                assert!(why.contains("public.x"), "{what}: {why}");
                // Nothing uses it any more: as before.
                run(&t, "DROP TABLE x").await;
                there_and_back(env, &t, id, &env.request(id, &e), None, &what).await;
            })
            .await;
        }
    }
}

/// An account that row level security keeps from seeing every row, of the table itself or of one below
/// it, owns the tables all the same: changing the column changes the rows it can't see.
#[tokio::test]
async fn rows_the_account_cannot_see() {
    own_db(DbKind::Postgres, "rows_the_account_cannot_see", async |env, id, db| {
        let root = env.tab(id).await;
        let (role, pw) = (format!("{db}_o"), short());
        run(&root, &format!("CREATE ROLE {role} LOGIN PASSWORD '{pw}'; GRANT ALL ON SCHEMA public TO {role}")).await;
        let cfg = env.state.store.get(id).await.unwrap();
        let own = env.add(ConnectionConfig { id: String::new(), user: Some(role.clone()), ..cfg }, Some(pw)).await;
        for (hidden, setup) in [("p", "CREATE TABLE p (id INT PRIMARY KEY, v INT, w TEXT); INSERT INTO p VALUES (1, 1, 'a'), (2, 2, 'b')"), ("p1", PARTS), ("p1", HEIRS)] {
            {
                let t = env.tab(&own).await;
                run(&t, setup).await;
                t.run_backup("ALTER TABLE p ALTER w SET DEFAULT 'q'", Choice::Auto).await.unwrap();
                let single = env.last(&own);
                t.run_backup("DELETE FROM p WHERE id < 100", Choice::Auto).await.unwrap();
                let all = env.last(&own);
                run(&t, "ALTER TABLE p ADD COLUMN note TEXT; UPDATE p SET note = 'n' || id").await;
                run(&t, &format!("ALTER TABLE {hidden} ENABLE ROW LEVEL SECURITY; ALTER TABLE {hidden} FORCE ROW LEVEL SECURITY; CREATE POLICY pol ON {hidden} USING (id = 2)")).await;
                // (What `all` has of them depends on the statement: every table it has is asked for.)
                for (e, what) in [(&single, "single"), (&all, "all")] {
                    let (was, entries) = (everything(&root).await, env.list(&own).len());
                    let req = env.request(&own, e);
                    let p = env.preview(&req).await;
                    let Some(x) = p.tables.iter().find(|x| x.name == "p") else { continue };
                    assert_eq!(x.method, Method::Blocked, "{hidden}, {what}: {x:?}");
                    assert!(what != "single" && hidden != "p" || x.blocked.as_ref().unwrap().contains(hidden), "{x:?}");
                    backup_restore_in(&env.state, &confirmed(&req, &p)).await.unwrap_err();
                    assert_eq!(differences(&everything(&root).await, &was), "", "{hidden}, {what}");
                    assert_eq!(env.list(&own).len(), entries);
                }
            }
            run(&root, "DROP TABLE p CASCADE").await;
        }
        run(&root, &format!("DROP OWNED BY {role}; DROP ROLE {role}")).await;
    })
    .await;
}

/// A partitioned table with a foreign table among its partitions (a level down): a change
/// through it isn't backed up, since the rows of that partition are on another server, and the
/// user decides as before. The reason names the foreign partition as one (until 2.0.0 it was
/// called a view). The local partition on its own is backed up as before.
#[tokio::test]
async fn foreign_partition_is_named_as_one() {
    use db_client_lib::backup::before::{Mode, Why};
    own_db(DbKind::Postgres, "foreign_partition_why", async |env, id, _db| {
        let t = env.tab(id).await;
        if let Err(e) = t.run_backup("CREATE EXTENSION IF NOT EXISTS postgres_fdw", Choice::Skip).await {
            return skipped("foreign_partition_is_named_as_one", &format!("postgres_fdw: {}", e.message));
        }
        for s in [
            // Never connected to: the plan reads the catalog only.
            "CREATE SERVER nowhere FOREIGN DATA WRAPPER postgres_fdw OPTIONS (host '127.0.0.1', dbname 'nowhere')",
            "CREATE TABLE m (id int, k int, v text) PARTITION BY RANGE (id)",
            "CREATE TABLE m_a PARTITION OF m FOR VALUES FROM (0) TO (100) PARTITION BY LIST (k)",
            "CREATE TABLE m_a_1 PARTITION OF m_a FOR VALUES IN (1)",
            "CREATE FOREIGN TABLE m_a_3 PARTITION OF m_a FOR VALUES IN (3) SERVER nowhere",
            "INSERT INTO m_a_1 VALUES (1, 1, 'a')",
        ] {
            t.ok(s).await;
        }
        env.set_before_change(id, true);
        for sql in ["DELETE FROM m WHERE id = 1", "UPDATE m SET v = 'b'", "TRUNCATE m", "DELETE FROM m_a"] {
            let plan = &env.plan(&t, &[sql.to_string()]).await[0];
            assert_eq!((plan.mode, &plan.why), (Mode::Unknown, &Some(Why::ForeignPartition { table: "public.m_a_3".into() })), "{sql}");
            assert_eq!(t.run_backup(sql, Choice::Auto).await.unwrap_err().code.as_deref(), Some("BACKUP_DECISION"), "{sql}");
        }
        assert_eq!(t.rows("SELECT count(*) FROM m_a_1").await, [["1"]]);
        let had = env.list(id).len();
        t.run_backup("DELETE FROM m_a_1 WHERE id = 1", Choice::Auto).await.unwrap();
        assert_eq!(env.list(id).len(), had + 1);
    })
    .await;
}
