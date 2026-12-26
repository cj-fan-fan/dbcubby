//! PostgreSQL snapshots have the rows of every partition (until 1.15.0 only the partitioned table
//! itself, which holds none, and said "complete"); rows they can't have are named. Restored and
//! undone, the whole database is compared row by row. Needs `TEST_PG_URL`.

mod backup_common;

use std::collections::BTreeMap;

use backup_common::*;
use db_client_lib::backup::before::Choice;
use db_client_lib::backup::format::Rec;
use db_client_lib::backup::model::{Content, Entry};
use db_client_lib::backup::restore::{rows_to_delete, Method, Outcome, Preview, Request};
use db_client_lib::commands::backup::{backup_restore_in, backup_snapshot_now_in, backup_undo_in, backup_undo_preview_in};
use db_client_lib::drivers::DbKind;
use db_client_lib::store::config::ConnectionConfig;

type State = BTreeMap<String, Vec<String>>;

async fn everything(t: &Tab<'_>) -> State {
    const NS: &str = "c.relnamespace = 'public'::regnamespace";
    let mut out = BTreeMap::new();
    let mut list = async |name: String, sql: &str| {
        let mut rows: Vec<String> = t.rows(sql).await.into_iter().map(|r| r.join("|")).collect();
        rows.sort();
        out.insert(name, rows);
    };
    // (By column name: a column put back goes last.)
    for r in t.rows(&format!("SELECT quote_ident(relname) FROM pg_class c WHERE relkind IN ('r', 'p') AND {NS}")).await {
        list(format!("rows of {}", r[0]), &format!("SELECT to_jsonb(x)::text FROM ONLY {} x", r[0])).await;
    }
    for (name, sql) in [
        ("columns", format!("SELECT c.relname, a.attname, format_type(a.atttypid, a.atttypmod), a.attnotnull, a.attislocal, a.attinhcount FROM pg_attribute a JOIN pg_class c ON c.oid = a.attrelid WHERE {NS} AND c.relkind IN ('r', 'p') AND a.attnum > 0 AND NOT a.attisdropped")),
        ("constraints", "SELECT conrelid::regclass, conname, pg_get_constraintdef(oid) FROM pg_constraint WHERE connamespace = 'public'::regnamespace".into()),
        ("indexes", "SELECT indexdef FROM pg_indexes WHERE schemaname = 'public'".into()),
        ("families", "SELECT inhrelid::regclass, inhparent::regclass FROM pg_inherits".into()),
    ] {
        list(name.into(), &sql).await;
    }
    out
}

fn same(now: &State, was: &State, what: &str) {
    let mut out = Vec::new();
    for k in now.keys().chain(was.keys()).collect::<std::collections::BTreeSet<_>>() {
        if now.get(k) != was.get(k) {
            out.push(format!("{k}: {:?} instead of {:?}", now.get(k), was.get(k)));
        }
    }
    assert!(out.is_empty(), "{what}:\n{}", out.join("\n").chars().take(3000).collect::<String>());
}

fn rows(s: &State) -> State {
    s.iter().filter(|(k, _)| k.starts_with("rows of")).map(|(k, v)| (k.clone(), v.clone())).collect()
}

async fn run(t: &Tab<'_>, sql: &str) {
    for s in sql.split(';').map(str::trim).filter(|s| !s.is_empty()) {
        t.run_backup(s, Choice::Skip).await.unwrap_or_else(|e| panic!("{s}: {e}"));
    }
}

const SETUP: &str = "CREATE TABLE p (id INT PRIMARY KEY, v INT, w TEXT) PARTITION BY RANGE (id); \
    CREATE INDEX p_v ON p (v); \
    CREATE TABLE p1 PARTITION OF p FOR VALUES FROM (0) TO (100); \
    CREATE TABLE p2 PARTITION OF p FOR VALUES FROM (100) TO (1000) PARTITION BY RANGE (id); \
    CREATE TABLE p2a PARTITION OF p2 FOR VALUES FROM (100) TO (200); \
    CREATE TABLE p2b PARTITION OF p2 DEFAULT; \
    INSERT INTO p SELECT i, i * 2, 'w' || i FROM generate_series(1, 300) i; \
    CREATE TABLE n (id INT, v INT) PARTITION BY LIST (id); \
    CREATE TABLE n1 PARTITION OF n DEFAULT; INSERT INTO n VALUES (1, 1), (1, 1), (2, 2); \
    CREATE TABLE base (id INT PRIMARY KEY, v INT); CREATE TABLE heir (o TEXT, PRIMARY KEY (id)) INHERITS (base); \
    INSERT INTO base VALUES (1, 1); INSERT INTO heir VALUES (2, 2, 'o'); \
    CREATE TABLE plain (id INT PRIMARY KEY, v INT); INSERT INTO plain VALUES (1, 1); CREATE TABLE empty (id INT PRIMARY KEY)";

async fn snapshot(env: &Env, id: &str, scheduled: bool) -> Entry {
    if !scheduled {
        return backup_snapshot_now_in(&env.state, id).await.unwrap();
    }
    // A snapshot in the background takes saved passwords only.
    let cfg = env.state.store.get(id).await.unwrap();
    env.state.store.upsert(ConnectionConfig { save_password: true, ..cfg }).await.unwrap();
    if env.state.secrets.get_password(id).unwrap().is_none() {
        env.state.secrets.set_password(id, &pg_from_env().unwrap().1.unwrap()).unwrap();
    }
    env.state.backups.policy.set(id, db_client_lib::backup::policy::ConnPolicy::default()).unwrap();
    env.state.backups.touch_at(db_client_lib::store::history::now_ms() - db_client_lib::backup::IDLE_MS);
    assert_eq!(db_client_lib::backup::snapshot::run_due(&env.state).await, 1);
    let p = env.state.backups.policy.get(id);
    assert!(p.last_ok, "{:?}", p.last_error);
    env.last(id)
}

async fn restore(env: &Env, req: &Request, what: &str) -> Outcome {
    let p = env.preview(req).await;
    let req = Request { confirm: p.confirm_name.clone(), confirm_rows: Some(rows_to_delete(&p)), confirm_uncounted: true, ..req.clone() };
    backup_restore_in(&env.state, &req).await.unwrap_or_else(|e| panic!("{what}: {e:?} {p:?}"))
}

async fn undo(env: &Env, id: &str, before: &str, what: &str) {
    let p = backup_undo_preview_in(&env.state, id, before, true).await.unwrap();
    backup_undo_in(&env.state, id, before, true, p.confirm_name.clone(), Some(rows_to_delete(&p)), true).await.unwrap_or_else(|e| panic!("{what}, undo: {e:?}"));
}

/// The table's notices: code and tables.
fn notes(p: &Preview, table: &str) -> Vec<(&'static str, Vec<String>)> {
    p.tables.iter().find(|x| x.name == table).unwrap().notices.iter().map(|n| (n.code, n.tables.clone())).collect()
}

/// Every change the tables may have seen since: the snapshot puts all of it back, the undo
/// gives it all back again.
async fn changes(scheduled: bool) {
    for (what, change) in [
        ("rows changed", "UPDATE p SET v = 0, w = NULL; UPDATE n SET v = 9; UPDATE base SET v = 7"),
        ("rows deleted", "DELETE FROM p WHERE id > 5; DELETE FROM n WHERE id = 1; DELETE FROM base"),
        ("rows added and moved", "DELETE FROM p WHERE id = 150; INSERT INTO p VALUES (0, 1, 'new'), (999, 2, 'new'); UPDATE p SET id = 450 WHERE id = 7; INSERT INTO heir VALUES (9, 9, 'n')"),
        ("emptied", "TRUNCATE p; TRUNCATE n; TRUNCATE base"),
        ("column added", "ALTER TABLE p ADD COLUMN note TEXT; UPDATE p SET note = 'n' || id; ALTER TABLE n ADD COLUMN note INT; UPDATE n SET note = 3; ALTER TABLE base ADD COLUMN note TEXT; UPDATE base SET note = 'x'"),
        ("column dropped", "ALTER TABLE p DROP COLUMN w; ALTER TABLE base DROP COLUMN v"),
        ("type changed", "ALTER TABLE p ALTER v TYPE NUMERIC(9,2); UPDATE p SET v = v + 0.75; ALTER TABLE n ALTER v TYPE TEXT; UPDATE n SET v = v || '9'; ALTER TABLE base ALTER v TYPE BIGINT"),
    ] {
        own_db(DbKind::Postgres, "changes", async |env, id, _| {
            let t = env.tab(id).await;
            run(&t, SETUP).await;
            let then = everything(&t).await;
            let e = snapshot(env, id, scheduled).await;
            assert_eq!(e.content, Content::Full, "{e:?}");
            let count = |n: &str| e.tables.iter().find(|x| x.name == n).map(|x| (x.rows, x.structure_only));
            assert_eq!(["p", "p1", "p2", "p2a", "p2b", "n", "n1", "heir", "empty"].map(count), [Some((0, true)), Some((99, false)), Some((0, true)), Some((100, false)), Some((101, false)), Some((0, true)), Some((3, false)), Some((1, false)), Some((0, false))]);
            assert_eq!(e.tables.len(), 11, "each once: {e:?}");
            run(&t, change).await;
            let was = everything(&t).await;
            for delete_new_rows in [true, false] {
                let what = format!("{what}, scheduled {scheduled}, delete {delete_new_rows}");
                let req = Request { delete_new_rows, ..env.request(id, &e) };
                let p = env.preview(&req).await;
                assert!(p.tables.iter().all(|x| x.method != Method::Blocked && x.notices.is_empty()), "{what}: {p:?}");
                let out = restore(env, &req, &what).await;
                if delete_new_rows {
                    same(&everything(&t).await, &then, &what);
                }
                undo(env, id, &out.before_id.unwrap(), &what).await;
                same(&everything(&t).await, &was, &format!("{what}, undone"));
            }
        })
        .await;
    }
}

#[tokio::test]
async fn by_hand() {
    changes(false).await;
}
#[tokio::test]
async fn scheduled() {
    changes(true).await;
}

/// The whole tree is gone: every row comes back, in plain tables, which is said (the backup
/// has no partition bounds). One partition gone: it isn't attached to its parent, which is said.
#[tokio::test]
async fn dropped() {
    own_db(DbKind::Postgres, "dropped", async |env, id, _| {
        let t = env.tab(id).await;
        run(&t, SETUP).await;
        let then = everything(&t).await;
        let e = snapshot(env, id, false).await;
        t.run_backup("DROP TABLE p", Choice::Auto).await.unwrap();
        let before_drop = env.last(id);
        run(&t, "DROP TABLE base CASCADE; DROP TABLE empty").await;
        let was = everything(&t).await;
        let leaves = |v: &[&str]| v.iter().map(|x| format!("public.{x}")).collect::<Vec<_>>();
        for (e, snap) in [(&e, true), (&before_drop, false)] {
            let req = Request { delete_new_rows: true, ..env.request(id, e) };
            let p = env.preview(&req).await;
            let mut below = notes(&p, "p");
            below[0].1.sort();
            assert_eq!(below, [("partitionsApart", leaves(&["p1", "p2a", "p2b"]))]);
            let mut below = notes(&p, "p2");
            below[0].1.sort();
            assert_eq!(below, [("partitionsApart", leaves(&["p2a", "p2b"])), ("notAttached", leaves(&["p"]))]);
            assert_eq!(notes(&p, "p1"), [("notAttached", leaves(&["p"]))]);
            if snap {
                assert_eq!(notes(&p, "heir"), [("notAttached", leaves(&["base"]))]);
                assert_eq!((notes(&p, "base"), notes(&p, "empty"), notes(&p, "plain")), (vec![], vec![], vec![]));
            }
            let out = restore(env, &req, "dropped").await;
            let now = everything(&t).await;
            if snap {
                same(&rows(&now), &rows(&then), "dropped");
            }
            assert_eq!(out.tables.iter().find(|x| x.id == "public.p").unwrap().notices, p.tables.iter().find(|x| x.name == "p").unwrap().notices);
            undo(env, id, &out.before_id.unwrap(), "dropped").await;
            same(&everything(&t).await, &was, "dropped, undone");

            // As new tables: the same, with the new tables' names.
            let req = Request { as_new: true, ..env.request(id, e) };
            let p = env.preview(&req).await;
            let named = |n: &str| p.tables.iter().find(|x| x.name == n).unwrap().new_name.clone().unwrap();
            let mut below = notes(&p, "p").remove(0).1;
            below.sort();
            assert_eq!(below, [named("p1"), named("p2a"), named("p2b")]);
            let out = restore(env, &req, "as new").await;
            for d in &out.tables {
                let new = d.new_name.clone().unwrap();
                let name = d.id.trim_start_matches("public.");
                assert!(!d.notices.is_empty() || ["n1", "plain", "empty", "base"].contains(&name) || !snap, "{d:?}");
                assert_eq!(t.rows(&format!("SELECT to_jsonb(x) FROM ONLY \"{new}\" x")).await.len(), then[&format!("rows of {name}")].len(), "{name}");
                t.ok(&format!("DROP TABLE \"{new}\"")).await;
            }
        }
        // One partition only.
        let t2 = env.tab(id).await;
        run(&t2, "DROP TABLE n, plain").await;
        run(&t2, SETUP.split("CREATE TABLE n (").next().unwrap()).await;
        let e = snapshot(env, id, false).await;
        let then = everything(&t2).await;
        run(&t2, "DROP TABLE p1").await;
        let was = everything(&t2).await;
        let req = Request { delete_new_rows: true, ..env.request(id, &e) };
        let p = env.preview(&req).await;
        assert_eq!((notes(&p, "p1"), notes(&p, "p")), (vec![("notAttached", leaves(&["p"]))], vec![]));
        let out = restore(env, &req, "one partition").await;
        same(&rows(&everything(&t2).await), &rows(&then), "one partition");
        undo(env, id, &out.before_id.unwrap(), "one partition").await;
        same(&everything(&t2).await, &was, "one partition, undone");
    })
    .await;
}

/// Rows that can't be in the snapshot: a foreign table as a partition, and rows the account
/// isn't shown. Both are said, and the rest is restored.
#[tokio::test]
async fn rows_left_out() {
    own_db(DbKind::Postgres, "rows_left_out", async |env, id, db| {
        let root = env.tab(id).await;
        run(&root, &format!("{SETUP}; CREATE EXTENSION postgres_fdw; CREATE SERVER far FOREIGN DATA WRAPPER postgres_fdw OPTIONS (host '127.0.0.1', port '1'); \
            CREATE TABLE q (id INT) PARTITION BY RANGE (id); CREATE TABLE q1 PARTITION OF q FOR VALUES FROM (0) TO (10); INSERT INTO q VALUES (1); \
            CREATE FOREIGN TABLE q2 PARTITION OF q FOR VALUES FROM (10) TO (20) SERVER far")).await;
        for scheduled in [false, true] {
            let e = snapshot(env, id, scheduled).await;
            assert_eq!(e.content, Content::Mixed, "{e:?}");
            let q = e.tables.iter().find(|x| x.name == "q").unwrap();
            assert_eq!(serde_json::to_value(&q.relation).unwrap(), serde_json::json!({ "partitioned": true, "leftOut": [{ "why": "foreignTable", "tables": ["public.q2"] }] }));
            let p = env.preview(&env.request(id, &e)).await;
            assert_eq!((notes(&p, "q"), notes(&p, "p")), (vec![("foreignRows", vec!["public.q2".into()])], vec![]));
        }
        // An account that owns the tables and sees some rows.
        let (role, pw) = (format!("{db}_o"), short());
        run(&root, &format!("DROP TABLE q; CREATE ROLE {role} LOGIN PASSWORD '{pw}'; GRANT ALL ON SCHEMA public TO {role}")).await;
        for n in ["p", "p1", "p2", "p2a", "p2b", "n", "n1", "base", "heir", "plain", "empty"] {
            run(&root, &format!("ALTER TABLE {n} OWNER TO {role}")).await;
        }
        let cfg = env.state.store.get(id).await.unwrap();
        let own = env.add(ConnectionConfig { id: String::new(), user: Some(role.clone()), ..cfg }, Some(pw.clone())).await;
        env.state.secrets.set_password(&own, &pw).unwrap();
        run(&root, "INSERT INTO plain SELECT i, i FROM generate_series(2, 10) i").await;
        for n in ["plain", "p1"] {
            run(&root, &format!("ALTER TABLE {n} ENABLE ROW LEVEL SECURITY; ALTER TABLE {n} FORCE ROW LEVEL SECURITY; CREATE POLICY pol ON {n} USING (id <= 3)")).await;
        }
        for scheduled in [false, true] {
            let e = snapshot(env, &own, scheduled).await;
            assert_eq!(e.content, Content::Mixed, "{e:?}");
            for n in ["plain", "p1"] {
                let x = e.tables.iter().find(|x| x.name == n).unwrap();
                assert_eq!((x.structure_only, x.rows), (true, 0), "{x:?}");
                assert_eq!(x.relation.as_ref().unwrap().left_out[0].why, "rowSecurity");
            }
            assert_eq!(e.tables.iter().find(|x| x.name == "p2a").map(|x| x.rows), Some(100));
            let p = env.preview(&env.request(&own, &e)).await;
            assert_eq!((notes(&p, "plain"), notes(&p, "p2a")), (vec![("hiddenRows", vec![])], vec![]));
            // Restoring leaves the rows nobody saved alone.
            run(&root, &format!("UPDATE p SET w = 'changed {scheduled}'; UPDATE base SET v = 5")).await;
            let was = everything(&root).await;
            let out = restore(env, &env.request(&own, &e), "hidden rows").await;
            let now = everything(&root).await;
            assert_eq!((&now["rows of plain"], &now["rows of p1"]), (&was["rows of plain"], &was["rows of p1"]));
            assert_ne!(now["rows of p2a"], was["rows of p2a"]);
            undo(env, &own, &out.before_id.unwrap(), "hidden rows").await;
            same(&everything(&root).await, &was, "hidden rows, undone");
        }
        run(&root, &format!("DROP OWNED BY {role} CASCADE; DROP ROLE {role}")).await;
    })
    .await;
}

/// The snapshot as 1.15.0 wrote it: without the partitions, nothing said.
fn as_before(env: &Env, e: &Entry) -> Entry {
    let store = &env.state.backups.store;
    let mut r = store.open(e).unwrap();
    let mut head = None;
    let mut p = store.begin(&e.conn_id).unwrap();
    let mut skip = false;
    while let Some(rec) = r.next().unwrap() {
        match rec {
            Rec::Head(h) => {
                p.w().unwrap().head(&h).unwrap();
                head = Some(h);
            }
            Rec::Table(mut t) => {
                skip = ["p1", "p2", "p2a", "p2b", "n1"].contains(&t.name.as_str());
                t.relation = None;
                t.structure_only = false;
                if !skip {
                    p.w().unwrap().table(&t, e.database.as_deref().unwrap()).unwrap();
                }
            }
            Rec::Rows(v) if !skip => p.w().unwrap().rows(&v).unwrap(),
            _ => {}
        }
    }
    store.commit(p, &head.unwrap(), &e.conn_name).unwrap()
}

/// Such a snapshot of a partitioned table is refused, in place or as a new table, where it can be
/// told; where it can't, the empty table is made and that is said. The other tables are restored.
#[tokio::test]
async fn snapshots_from_before() {
    own_db(DbKind::Postgres, "snapshots_from_before", async |env, id, _| {
        let t = env.tab(id).await;
        run(&t, SETUP).await;
        let old = as_before(env, &snapshot(env, id, false).await);
        assert!(old.tables.iter().all(|x| !x.structure_only && x.relation.is_none()) && old.tables.len() == 6, "{old:?}");
        run(&t, "DELETE FROM p WHERE id > 5; UPDATE plain SET v = 9; UPDATE base SET v = 9").await;
        let only = |v: &[&str]| v.iter().map(|x| format!("public.{x}")).collect::<Vec<_>>();
        let blocked = async |names: &[&str]| {
            let was = everything(&t).await;
            for as_new in [false, true] {
                let req = Request { as_new, ..env.request(id, &old) };
                let p = env.preview(&req).await;
                let b: Vec<&str> = p.tables.iter().filter(|x| x.method == Method::Blocked).map(|x| x.name.as_str()).collect();
                assert_eq!(b, names, "as new {as_new}");
                assert!(p.tables.iter().filter(|x| x.method == Method::Blocked).all(|x| x.blocked.as_ref().unwrap().contains("1.15.1")));
                let e = backup_restore_in(&env.state, &Request { confirm: p.confirm_name.clone(), confirm_rows: Some(rows_to_delete(&p)), ..req }).await.unwrap_err();
                assert_eq!(e.code.as_deref(), Some("BACKUP_TABLE_BLOCKED"));
                same(&everything(&t).await, &was, "refused");
            }
        };
        blocked(&["n", "p"]).await;
        let was = everything(&t).await;
        let req = Request { tables: only(&["plain", "base", "heir", "empty"]), ..env.request(id, &old) };
        let out = restore(env, &req, "the others").await;
        assert_eq!(t.rows("SELECT v FROM plain").await, [["1"]]);
        undo(env, id, &out.before_id.unwrap(), "the others").await;
        same(&everything(&t).await, &was, "the others, undone");

        // Gone: `p` has an index that says it, `n` doesn't; `empty` really was an empty table.
        run(&t, "DROP TABLE p, n, empty").await;
        blocked(&["p"]).await;
        let was = everything(&t).await;
        let req = Request { tables: only(&["n", "empty", "plain"]), ..env.request(id, &old) };
        let p = env.preview(&req).await;
        assert_eq!(["n", "empty", "plain"].map(|n| notes(&p, n)), [vec![("emptyInSnapshot", vec![])], vec![("emptyInSnapshot", vec![])], vec![]]);
        let out = restore(env, &req, "can't tell").await;
        assert_eq!(out.tables.iter().filter(|x| x.notices.iter().any(|n| n.code == "emptyInSnapshot")).count(), 2, "{out:?}");
        assert_eq!(t.rows("SELECT count(*) FROM n").await, [["0"]]);
        undo(env, id, &out.before_id.unwrap(), "can't tell").await;
        same(&everything(&t).await, &was, "can't tell, undone");
    })
    .await;
}

/// Only the structure is made for a table that is gone: the result says there are no rows.
#[tokio::test]
async fn structure_made() {
    for kind in [DbKind::Postgres, DbKind::Mysql, DbKind::Sqlite] {
        own_db(kind, "structure_made", async |env, id, _| {
            let t = env.tab(id).await;
            t.ok("CREATE TABLE a (id INTEGER PRIMARY KEY, v INTEGER)").await;
            t.ok("INSERT INTO a VALUES (1, 1)").await;
            t.run_backup("ALTER TABLE a ADD COLUMN n INTEGER", Choice::Auto).await.unwrap();
            let e = env.last(id);
            assert!(e.tables[0].structure_only);
            let p = env.preview(&Request { as_new: true, ..env.request(id, &e) }).await;
            assert_eq!(notes(&p, "a"), [("structureMade", vec![])]);
            t.run_backup("DROP TABLE a", Choice::Skip).await.unwrap();
            let out = restore(env, &env.request(id, &e), "structure").await;
            assert_eq!(out.tables[0].notices[0].code, "structureMade", "{out:?}");
        })
        .await;
    }
}
